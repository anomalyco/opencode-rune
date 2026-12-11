//! Host-owned bounded shared-memory ring slots for software CEF OSR frames (Wave C5.2).
//!
//! Allocates process-bound anonymous shared memory (`memfd_create` / unlinked `shm_open` over
//! `SCM_RIGHTS` on Unix; unnamed pagefile sections duplicated into the trusted engine PID via
//! `DuplicateHandle` on Windows), enforces strict per-slot / per-tab / global byte quotas,
//! converts only dirty premultiplied BGRA sub-rectangles into a single per-tab staging buffer,
//! and feeds full straight-alpha sRGB RGBA8 + dirty rects into `rune::Pixels::update_rects`.

use std::collections::HashMap;
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};

use super::Surfaces;
use crate::frame;
use crate::protocol::{CPU_SHM_PROTOCOL_VERSION, CpuPixelFormat, HostMsg};

/// Maximum dirty sub-rectangles accepted per `CpuShmFrame`.
const CPU_SHM_MAX_DIRTY_RECTS: usize = 64;
/// Maximum pixel side accepted for shared-memory frames (matches Rune `MAX_SIDE`).
const CPU_SHM_MAX_SIDE: u32 = 8192;
/// Hard byte cap per single frame slot (64 MiB; covers 4K and 5K RGBA/BGRA).
const CPU_SHM_MAX_SLOT_BYTES: usize = 64 * 1024 * 1024;
/// Hard total byte cap across all slots of one tab (128 MiB).
const CPU_SHM_MAX_TAB_BYTES: usize = 128 * 1024 * 1024;
/// Hard global byte cap across all tabs on one engine connection (256 MiB).
const CPU_SHM_MAX_TOTAL_BYTES: usize = 256 * 1024 * 1024;

/// Pending `SCM_RIGHTS` descriptors staged for `rune-browser-tx`, keyed by `(tab_id, generation)`.
#[cfg(unix)]
pub(super) type PendingGrantFds = Arc<Mutex<HashMap<(u64, u64), Vec<OwnedFd>>>>;

/// Writes `line` to `stream` with `fds` attached to byte 0 via `SCM_RIGHTS`.
#[cfg(unix)]
#[allow(unsafe_code)]
pub(super) fn write_with_fds(
    stream: &super::UnixStream,
    line: &[u8],
    fds: &[OwnedFd],
) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::fd::AsRawFd;
    if fds.is_empty() || line.is_empty() {
        return (&*stream).write_all(line);
    }
    let raw: Vec<i32> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    let bytes = std::mem::size_of_val(raw.as_slice());
    // SAFETY: `CMSG_SPACE` is a pure size calculation; `u64` storage satisfies `cmsghdr` alignment.
    let space = unsafe { libc::CMSG_SPACE(bytes as u32) } as usize;
    let mut control = vec![0u64; space.div_ceil(8)];
    let mut iov = libc::iovec { iov_base: line.as_ptr() as *mut _, iov_len: line.len() };
    // SAFETY: zeroed `msghdr` is valid before setting its pointers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    // SAFETY: `control` holds `CMSG_SPACE(bytes)`, so the first header and `bytes` payload fit.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&msg);
        if header.is_null() {
            return Err(std::io::Error::other("null cmsghdr"));
        }
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(bytes as u32) as _;
        std::ptr::copy_nonoverlapping(raw.as_ptr().cast::<u8>(), libc::CMSG_DATA(header), bytes);
    }
    let sent = loop {
        // SAFETY: `iov` and `control` remain live for the duration of `sendmsg`.
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, flags) };
        if n >= 0 {
            break n as usize;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    if sent == 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "sendmsg wrote 0 bytes"));
    }
    (&*stream).write_all(&line[sent..])
}

#[cfg(unix)]
fn ftruncate_all(fd: i32, len: usize) -> bool {
    let Ok(size) = libc::off_t::try_from(len) else { return false };
    loop {
        // SAFETY: `fd` is a valid owned shared-memory descriptor.
        #[allow(unsafe_code)]
        let rc = unsafe { libc::ftruncate(fd, size) };
        if rc == 0 {
            return true;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn create_unlinked_posix_shm(len: usize) -> Option<OwnedFd> {
    use ring::rand::{SecureRandom, SystemRandom};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SHM_SEQ: AtomicU64 = AtomicU64::new(1);
    let rng = SystemRandom::new();
    let pid = std::process::id();
    for _ in 0..4 {
        let mut rand_bytes = [0u8; 4];
        rng.fill(&mut rand_bytes).ok()?;
        let seq = (SHM_SEQ.fetch_add(1, Ordering::Relaxed) & 0xFFFF) as u16;
        // 24 ASCII bytes + NUL (25 bytes total), strictly below macOS 31-byte POSIX shm name limit.
        let name = format!("/ocb{pid:08x}{:08x}{seq:04x}\0", u32::from_le_bytes(rand_bytes));
        #[cfg(target_os = "macos")]
        // SAFETY: `name` is NUL-terminated; variadic `mode` promoted to `c_uint` per macOS ABI.
        let raw = unsafe {
            libc::shm_open(
                name.as_ptr().cast(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600 as libc::c_uint,
            )
        };
        #[cfg(not(target_os = "macos"))]
        // SAFETY: `name` is NUL-terminated; `mode` matches `libc::mode_t`.
        let raw = unsafe {
            libc::shm_open(
                name.as_ptr().cast(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600 as libc::mode_t,
            )
        };
        if raw < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return None;
        }
        // Unlink immediately so no path/name remains visible in the namespace; backing memory
        // stays alive strictly via open FDs and is reclaimed automatically on close or crash.
        // SAFETY: `name` is NUL-terminated and was just created above.
        unsafe {
            libc::shm_unlink(name.as_ptr().cast());
            libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        // SAFETY: `raw >= 0` is a freshly opened descriptor owned by this caller.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if !ftruncate_all(fd.as_raw_fd(), len) {
            return None;
        }
        return Some(fd);
    }
    None
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn create_unix_shm_fd(len: usize) -> Option<OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: NUL-terminated name and valid `MFD_CLOEXEC` flag.
    let raw = unsafe { libc::memfd_create(c"oc-browser-cpu".as_ptr(), libc::MFD_CLOEXEC) };
    if raw >= 0 {
        // SAFETY: `raw` is a freshly created anonymous memfd owned by this caller.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        return ftruncate_all(fd.as_raw_fd(), len).then_some(fd);
    }
    if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS) {
        return create_unlinked_posix_shm(len);
    }
    None
}

#[cfg(all(unix, not(target_os = "linux")))]
fn create_unix_shm_fd(len: usize) -> Option<OwnedFd> {
    create_unlinked_posix_shm(len)
}

#[cfg(unix)]
struct HostShmSlot {
    fd: OwnedFd,
    ptr: *const u8,
    len: usize,
}

#[cfg(windows)]
struct WinOwnedHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: Win32 section handles are process-wide kernel objects safe to move across threads.
unsafe impl Send for WinOwnedHandle {}

#[cfg(windows)]
impl Drop for WinOwnedHandle {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned Win32 handle from `CreateFileMappingW` or `OpenProcess`.
        unsafe {
            windows::Win32::Foundation::CloseHandle(self.0).ok();
        }
    }
}

#[cfg(windows)]
struct HostShmSlot {
    handle: WinOwnedHandle,
    ptr: *const u8,
    len: usize,
}

// SAFETY: accessed only under `Mutex<CpuSlotsState>`; mapped views are process-wide.
unsafe impl Send for HostShmSlot {}

impl HostShmSlot {
    #[cfg(unix)]
    #[allow(unsafe_code)]
    fn alloc(len: usize) -> Option<Self> {
        use std::os::fd::AsRawFd;
        let fd = create_unix_shm_fd(len)?;
        // SAFETY: `fd` was sized to `len` via `ftruncate_all`; mapped read-only on the host and
        // unmapped in `Drop`.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED || raw.is_null() {
            return None;
        }
        Some(Self { fd, ptr: raw.cast::<u8>(), len })
    }

    #[cfg(windows)]
    #[allow(unsafe_code)]
    fn alloc(len: usize) -> Option<Self> {
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READWRITE,
        };
        use windows::core::PCWSTR;
        let size_u64 = u64::try_from(len).ok()?;
        let high = (size_u64 >> 32) as u32;
        let low = size_u64 as u32;
        // Unnamed pagefile-backed section: inaccessible by name from any other process.
        // SAFETY: anonymous mapping (`PCWSTR::null()`) with validated non-zero size.
        let raw_handle = unsafe {
            CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, high, low, PCWSTR::null())
        }
        .ok()?;
        let handle = WinOwnedHandle(raw_handle);
        // SAFETY: `handle.0` is a live section of `len` bytes; mapped read-only on the host and
        // unmapped in `Drop`.
        let view = unsafe { MapViewOfFile(handle.0, FILE_MAP_READ, 0, 0, len) };
        if view.Value.is_null() {
            return None;
        }
        Some(Self { handle, ptr: view.Value.cast::<u8>(), len })
    }

    #[allow(unsafe_code)]
    fn as_slice(&self) -> &[u8] {
        // SAFETY: slot is exclusively readable by the host after `CpuShmFrame` and before
        // `CpuShmAck`; `self.ptr` points to a live read-only mapping of length `self.len`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for HostShmSlot {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: `self.ptr` and `self.len` came from `libc::mmap` in `alloc`.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
        #[cfg(windows)]
        // SAFETY: `self.ptr` came from `MapViewOfFile` in `alloc`.
        unsafe {
            use windows::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr as *mut std::ffi::c_void }).ok();
        }
    }
}

/// Duplicates local Windows section handles specifically into the trusted `engine_pid` process.
/// On partial failure, closes any handles already duplicated into the target process.
#[cfg(windows)]
#[allow(unsafe_code)]
fn duplicate_handles_for_engine(engine_pid: u32, slots: &[HostShmSlot]) -> Option<Vec<u64>> {
    use windows::Win32::Foundation::{
        DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, HANDLE,
    };
    use windows::Win32::System::Memory::{FILE_MAP_READ, FILE_MAP_WRITE};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE};

    if engine_pid == 0 {
        return None;
    }
    // SAFETY: opens the trusted sidecar engine PID with minimal `PROCESS_DUP_HANDLE` right;
    // wrapped immediately in `WinOwnedHandle`.
    let target = WinOwnedHandle(unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, engine_pid) }.ok()?);
    // SAFETY: pseudo-handle of the current process.
    let current = unsafe { GetCurrentProcess() };
    let access = (FILE_MAP_READ | FILE_MAP_WRITE).0;
    let mut remote_handles: Vec<HANDLE> = Vec::with_capacity(slots.len());
    for slot in slots {
        let mut remote = HANDLE::default();
        // SAFETY: `slot.handle.0` is an owned section handle and `target.0` is the live engine process.
        if unsafe {
            DuplicateHandle(
                current,
                slot.handle.0,
                target.0,
                &mut remote,
                access,
                false,
                DUPLICATE_HANDLE_OPTIONS(0),
            )
        }
        .is_err()
            || remote.is_invalid()
        {
            for prev in remote_handles {
                // SAFETY: closes already-duplicated handle in `target.0` on partial failure.
                unsafe {
                    DuplicateHandle(
                        target.0,
                        prev,
                        HANDLE::default(),
                        std::ptr::null_mut(),
                        0,
                        false,
                        DUPLICATE_CLOSE_SOURCE,
                    )
                    .ok();
                }
            }
            return None;
        }
        remote_handles.push(remote);
    }
    Some(remote_handles.into_iter().map(|h| h.0 as usize as u64).collect())
}

/// Strictly single-mode per-tab staging buffer (never retains both RGBA and BGRA copies).
enum StagingBuffer {
    None,
    Rgba(Vec<u8>),
    Bgra(Vec<u8>),
}

struct TabCpuSlots {
    generation: u64,
    width: u32,
    height: u32,
    stride: u32,
    format: CpuPixelFormat,
    slot_bytes: usize,
    slots: Vec<HostShmSlot>,
    applied_seq: u64,
    staging: StagingBuffer,
}

impl TabCpuSlots {
    fn total_shm_bytes(&self) -> usize {
        self.slot_bytes.saturating_mul(self.slots.len())
    }
}

/// Iterates checked row spans across `rects` (`[x, y, w, h]`) from `src` into `dst`.
fn for_each_dirty_row(
    dst: &mut [u8],
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: u32,
    rects: &[[u32; 4]],
    mut f: impl FnMut(&[u8], &mut [u8]),
) -> bool {
    let Some(dst_stride) = (width as usize).checked_mul(4) else { return false };
    let Some(dst_total) = dst_stride.checked_mul(height as usize) else { return false };
    let s_stride = src_stride as usize;
    let Some(src_total) = s_stride.checked_mul(height as usize) else { return false };
    if dst.len() != dst_total || src.len() < src_total || s_stride < dst_stride {
        return false;
    }
    for &[rx, ry, rw, rh] in rects {
        let Some(x1) = rx.checked_add(rw) else { return false };
        let Some(y1) = ry.checked_add(rh) else { return false };
        if rw == 0 || rh == 0 || x1 > width || y1 > height {
            return false;
        }
        let Some(x_bytes) = (rx as usize).checked_mul(4) else { return false };
        let Some(row_bytes) = (rw as usize).checked_mul(4) else { return false };
        for row in 0..(rh as usize) {
            let y = ry as usize + row;
            let Some(s_off) = y.checked_mul(s_stride).and_then(|o| o.checked_add(x_bytes)) else { return false };
            let Some(d_off) = y.checked_mul(dst_stride).and_then(|o| o.checked_add(x_bytes)) else { return false };
            let Some(s_end) = s_off.checked_add(row_bytes) else { return false };
            let Some(d_end) = d_off.checked_add(row_bytes) else { return false };
            if s_end > src_total || d_end > dst_total {
                return false;
            }
            f(&src[s_off..s_end], &mut dst[d_off..d_end]);
        }
    }
    true
}

/// Converts only `rects` from premultiplied BGRA8 in `src` into straight sRGB RGBA8 in `dst`.
fn bgra_premul_to_straight_rgba_rects(
    dst: &mut [u8],
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: u32,
    rects: &[[u32; 4]],
) -> bool {
    for_each_dirty_row(dst, src, width, height, src_stride, rects, |s_row, d_row| {
        for (sp, dp) in s_row.chunks_exact(4).zip(d_row.chunks_exact_mut(4)) {
            let a = sp[3];
            if a == 255 {
                dp.copy_from_slice(&[sp[2], sp[1], sp[0], 255]);
            } else if a == 0 {
                dp.copy_from_slice(&[0, 0, 0, 0]);
            } else {
                let alpha = u32::from(a);
                let half = alpha >> 1;
                dp[0] = ((u32::from(sp[2]) * 255 + half) / alpha).min(255) as u8;
                dp[1] = ((u32::from(sp[1]) * 255 + half) / alpha).min(255) as u8;
                dp[2] = ((u32::from(sp[0]) * 255 + half) / alpha).min(255) as u8;
                dp[3] = a;
            }
        }
    })
}

/// Copies only `rects` from `src` into tightly packed BGRA `dst`.
fn copy_bgra_rects(
    dst: &mut [u8],
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: u32,
    rects: &[[u32; 4]],
) -> bool {
    for_each_dirty_row(dst, src, width, height, src_stride, rects, |s_row, d_row| {
        d_row.copy_from_slice(s_row);
    })
}

struct CpuSlotsState {
    enabled: bool,
    #[cfg(windows)]
    engine_pid: u32,
    next_generation: u64,
    total_bytes: usize,
    tabs: HashMap<u64, TabCpuSlots>,
    tx: Sender<HostMsg>,
    #[cfg(unix)]
    pending_grant_fds: PendingGrantFds,
}

impl CpuSlotsState {
    fn remove_tab(&mut self, tab_id: u64) -> Option<TabCpuSlots> {
        let removed = self.tabs.remove(&tab_id)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.total_shm_bytes());
        #[cfg(unix)]
        {
            self.pending_grant_fds
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&(tab_id, removed.generation));
        }
        Some(removed)
    }

    fn deny(&self, tab_id: u64, request_id: u64, reason: &str) {
        self.tx
            .send(HostMsg::CpuShmDeny { tab_id, request_id, reason: reason.to_owned() })
            .ok();
    }

}

fn send_ack(
    tx: &Sender<HostMsg>,
    tab_id: u64,
    generation: u64,
    slot: u32,
    seq: u64,
    accepted: bool,
    need_keyframe: bool,
) {
    tx.send(HostMsg::CpuShmAck { tab_id, generation, slot, seq, accepted, need_keyframe }).ok();
}

/// Per-connection host shared-memory ring manager shared between `rune-browser-rx` and UI cleanup.
pub(crate) struct SharedCpuSlots {
    state: Mutex<CpuSlotsState>,
}

impl SharedCpuSlots {
    pub(super) fn new(
        tx: Sender<HostMsg>,
        #[cfg(unix)] pending_grant_fds: PendingGrantFds,
    ) -> Self {
        Self {
            state: Mutex::new(CpuSlotsState {
                enabled: false,
                #[cfg(windows)]
                engine_pid: 0,
                next_generation: 0,
                total_bytes: 0,
                tabs: HashMap::new(),
                tx,
                #[cfg(unix)]
                pending_grant_fds,
            }),
        }
    }

    pub(super) fn on_ready(&self, engine_pid: u32, cpu_shm_version: u32) {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(windows)]
        {
            s.engine_pid = engine_pid;
        }
        #[cfg(not(windows))]
        let _ = engine_pid;
        s.enabled = cpu_shm_version >= CPU_SHM_PROTOCOL_VERSION;
    }

    /// Handles `EngineMsg::CpuShmRequest`: validates geometry and byte quotas, allocates `2..=3`
    /// anonymous/process-bound slots, and replies with `CpuShmGrant` or `CpuShmDeny`.
    pub(super) fn on_request(
        &self,
        tab_id: u64,
        request_id: u64,
        width: u32,
        height: u32,
        format: CpuPixelFormat,
    ) {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let old = s.remove_tab(tab_id);
        drop(old);
        if !s.enabled {
            return s.deny(tab_id, request_id, "disabled");
        }
        if width == 0 || height == 0 || width > CPU_SHM_MAX_SIDE || height > CPU_SHM_MAX_SIDE {
            return s.deny(tab_id, request_id, "invalid_dimensions");
        }
        let Some(stride) = width.checked_mul(4) else {
            return s.deny(tab_id, request_id, "stride_overflow");
        };
        let Some(slot_bytes) = (stride as usize).checked_mul(height as usize) else {
            return s.deny(tab_id, request_id, "size_overflow");
        };
        if slot_bytes == 0 || slot_bytes > CPU_SHM_MAX_SLOT_BYTES {
            return s.deny(tab_id, request_id, "slot_quota_exceeded");
        }
        let slot_count: u32 = if slot_bytes
            .checked_mul(3)
            .is_some_and(|b| b <= CPU_SHM_MAX_TAB_BYTES && s.total_bytes.checked_add(b) <= Some(CPU_SHM_MAX_TOTAL_BYTES))
        {
            3
        } else if slot_bytes
            .checked_mul(2)
            .is_some_and(|b| b <= CPU_SHM_MAX_TAB_BYTES && s.total_bytes.checked_add(b) <= Some(CPU_SHM_MAX_TOTAL_BYTES))
        {
            2
        } else {
            return s.deny(tab_id, request_id, "quota_exceeded");
        };
        let mut slots = Vec::with_capacity(slot_count as usize);
        for _ in 0..slot_count {
            let Some(slot) = HostShmSlot::alloc(slot_bytes) else {
                return s.deny(tab_id, request_id, "alloc_failed");
            };
            slots.push(slot);
        }
        s.next_generation = s.next_generation.saturating_add(1);
        let generation = s.next_generation;
        #[cfg(unix)]
        let handles: Vec<u64> = {
            let mut dup_fds = Vec::with_capacity(slots.len());
            for slot in &slots {
                let Ok(fd) = slot.fd.try_clone() else {
                    return s.deny(tab_id, request_id, "dup_fd_failed");
                };
                dup_fds.push(fd);
            }
            s.pending_grant_fds
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert((tab_id, generation), dup_fds);
            Vec::new()
        };
        #[cfg(windows)]
        let handles = match duplicate_handles_for_engine(s.engine_pid, &slots) {
            Some(h) => h,
            None => return s.deny(tab_id, request_id, "dup_handle_failed"),
        };
        let added_bytes = slot_bytes.saturating_mul(slots.len());
        s.total_bytes = s.total_bytes.saturating_add(added_bytes);
        s.tabs.insert(
            tab_id,
            TabCpuSlots {
                generation,
                width,
                height,
                stride,
                format,
                slot_bytes,
                slots,
                applied_seq: 0,
                staging: StagingBuffer::None,
            },
        );
        s.tx.send(HostMsg::CpuShmGrant {
            tab_id,
            request_id,
            generation,
            width,
            height,
            stride,
            slots: slot_count,
            format,
            handles,
        })
        .ok();
    }

    /// Processes `EngineMsg::CpuShmFrame`: validates generation/slot/predecessor/rects, updates
    /// only dirty sub-rectangles into the tab's single staging buffer, pushes to `TabSurface`,
    /// and immediately emits `HostMsg::CpuShmAck`. Returns `true` when accepted onto `surface`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_frame(
        &self,
        surfaces: &Surfaces,
        tab_id: u64,
        generation: u64,
        slot_idx: u32,
        seq: u64,
        predecessor: u64,
        width: u32,
        height: u32,
        stride: u32,
        format: CpuPixelFormat,
        full: bool,
        dirty_rects: &[[u32; 4]],
    ) -> bool {
        let surface = surfaces.lock().unwrap_or_else(PoisonError::into_inner).get(&tab_id).cloned();
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let tx = s.tx.clone();
        let Some(tab) = s.tabs.get_mut(&tab_id) else {
            return false;
        };
        if tab.generation != generation {
            return false;
        }
        let Some(surface) = surface else {
            send_ack(&tx, tab_id, generation, slot_idx, seq, false, false);
            return false;
        };
        if (slot_idx as usize) >= tab.slots.len()
            || tab.width != width
            || tab.height != height
            || tab.stride != stride
            || tab.format != format
            || seq == 0
            || seq <= tab.applied_seq
        {
            send_ack(&tx, tab_id, generation, slot_idx, seq, false, false);
            return false;
        }
        if !full {
            let valid_delta = tab.applied_seq > 0
                && predecessor > 0
                && predecessor <= tab.applied_seq
                && !dirty_rects.is_empty()
                && dirty_rects.len() <= CPU_SHM_MAX_DIRTY_RECTS
                && dirty_rects.iter().all(|&[rx, ry, rw, rh]| {
                    rw > 0
                        && rh > 0
                        && rx.checked_add(rw).is_some_and(|e| e <= width)
                        && ry.checked_add(rh).is_some_and(|e| e <= height)
                });
            if !valid_delta {
                send_ack(&tx, tab_id, generation, slot_idx, seq, false, true);
                return false;
            }
        }
        let full_rect = [[0, 0, width, height]];
        let rects: &[[u32; 4]] = if full { &full_rect } else { dirty_rects };
        let Some(frame_bytes) = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4)) else {
            send_ack(&tx, tab_id, generation, slot_idx, seq, false, false);
            return false;
        };
        let src = tab.slots[slot_idx as usize].as_slice();
        let pixels_mode = surface.is_cpu_pixels_mode();
        let accepted = if pixels_mode {
            let has_rgba = matches!(&tab.staging, StagingBuffer::Rgba(buf) if buf.len() == frame_bytes);
            if !has_rgba {
                if !full {
                    send_ack(&tx, tab_id, generation, slot_idx, seq, false, true);
                    return false;
                }
                tab.staging = StagingBuffer::Rgba(vec![0u8; frame_bytes]);
            }
            let StagingBuffer::Rgba(rgba) = &mut tab.staging else {
                send_ack(&tx, tab_id, generation, slot_idx, seq, false, true);
                return false;
            };
            if !bgra_premul_to_straight_rgba_rects(rgba, src, width, height, stride, rects) {
                send_ack(&tx, tab_id, generation, slot_idx, seq, false, true);
                return false;
            }
            frame::push_shm_rgba(&surface, width, height, rgba, rects, seq, full)
        } else {
            let has_bgra = matches!(&tab.staging, StagingBuffer::Bgra(buf) if buf.len() == frame_bytes);
            if !has_bgra {
                if !full {
                    send_ack(&tx, tab_id, generation, slot_idx, seq, false, true);
                    return false;
                }
                tab.staging = StagingBuffer::Bgra(vec![0u8; frame_bytes]);
            }
            let StagingBuffer::Bgra(bgra) = &mut tab.staging else {
                send_ack(&tx, tab_id, generation, slot_idx, seq, false, true);
                return false;
            };
            if !copy_bgra_rects(bgra, src, width, height, stride, rects) {
                send_ack(&tx, tab_id, generation, slot_idx, seq, false, true);
                return false;
            }
            frame::push_bgra(&surface, width, height, bgra.clone(), seq, false)
        };
        if accepted {
            tab.applied_seq = seq;
            send_ack(&tx, tab_id, generation, slot_idx, seq, true, false);
            true
        } else {
            send_ack(&tx, tab_id, generation, slot_idx, seq, false, true);
            false
        }
    }

    pub(super) fn on_release(&self, tab_id: u64, generation: u64) {
        let removed = {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if s.tabs.get(&tab_id).is_some_and(|t| t.generation == generation) {
                s.remove_tab(tab_id)
            } else {
                None
            }
        };
        drop(removed);
    }

    pub(crate) fn release_tab(&self, tab_id: u64) {
        let removed = self.state.lock().unwrap_or_else(PoisonError::into_inner).remove_tab(tab_id);
        drop(removed);
    }

    pub(super) fn clear_all(&self) {
        let drained: Vec<TabCpuSlots> = {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            s.total_bytes = 0;
            #[cfg(unix)]
            {
                s.pending_grant_fds
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
            s.tabs.drain().map(|(_, t)| t).collect()
        };
        drop(drained);
    }
}