//! Damage-aware shared-memory local IPC transport for software CEF OSR frames (Wave C5.2).
//!
//! Host owns bounded per-tab shared-memory slot rings (`2..=3` slots, strict byte quotas) and
//! grants them over the trusted control socket (`SCM_RIGHTS` on Unix, duplicated anonymous
//! section handles on Windows). The engine writes only dirty rectangles into a free slot,
//! accumulates damage against the host's last acknowledged sequence (`predecessor`), emits a
//! full keyframe whenever no baseline is acknowledged, and falls back cleanly to the bounded
//! base64 `CpuFrame` path when SHM is unavailable, denied, or fails to map.

use std::time::{Duration, Instant};

use crate::output::Output;
use crate::wire::{CpuPixelFormat, EngineMsg};

/// Maximum dirty sub-rectangles emitted per frame before collapsing to a full keyframe.
pub(crate) const CPU_SHM_MAX_DIRTY_RECTS: usize = 64;
/// Maximum number of shared-memory slots accepted per tab.
pub(crate) const CPU_SHM_MAX_SLOTS: u32 = 3;
/// Maximum pixel side accepted for shared-memory frames (matches Rune `MAX_SIDE`).
pub(crate) const CPU_SHM_MAX_SIDE: u32 = 8192;
/// Hard byte cap per single shared-memory frame slot (64 MiB; covers 4K and 5K RGBA/BGRA).
pub(crate) const CPU_SHM_MAX_SLOT_BYTES: usize = 64 * 1024 * 1024;
/// Hard total byte cap across all slots of one tab (128 MiB).
pub(crate) const CPU_SHM_MAX_TAB_BYTES: usize = 128 * 1024 * 1024;
/// Wait bound for a host `CpuShmGrant` reply before falling back to base64 `CpuFrame`.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
/// Damage coverage percentage (`>= 85%`) above which incremental updates collapse to a keyframe.
const FULL_FRAME_COVERAGE_PCT: u64 = 85;

/// Owned Win32 section handle received from the trusted host, always closed on drop.
#[cfg(windows)]
pub struct WinHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: Win32 section handles are process-table kernel objects safe to move across threads.
unsafe impl Send for WinHandle {}

#[cfg(windows)]
impl WinHandle {
    pub fn from_raw(raw: u64) -> Option<Self> {
        let ptr = usize::try_from(raw).ok()?;
        if ptr == 0 || ptr == usize::MAX {
            return None;
        }
        Some(Self(windows::Win32::Foundation::HANDLE(ptr as *mut std::ffi::c_void)))
    }
}

#[cfg(windows)]
impl Drop for WinHandle {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned non-null handle received from the trusted host.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Host grant payload routed from `engine-sock-rx` to `EngineManager` with owned OS handles/FDs.
pub struct ShmGrantPayload {
    pub tab_id: u64,
    pub request_id: u64,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub slots: u32,
    pub format: CpuPixelFormat,
    #[cfg(windows)]
    pub handles: Vec<WinHandle>,
    #[cfg(unix)]
    pub fds: Vec<std::os::fd::OwnedFd>,
}

/// Bounded set of clipped `[x, y, width, height]` damage rectangles in device pixels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum DirtySet {
    #[default]
    Empty,
    Rects(Vec<[u32; 4]>),
    Full,
}

fn rect_contains(outer: [u32; 4], inner: [u32; 4]) -> bool {
    let Some(ox1) = outer[0].checked_add(outer[2]) else { return false };
    let Some(oy1) = outer[1].checked_add(outer[3]) else { return false };
    let Some(ix1) = inner[0].checked_add(inner[2]) else { return false };
    let Some(iy1) = inner[1].checked_add(inner[3]) else { return false };
    inner[0] >= outer[0] && inner[1] >= outer[1] && ix1 <= ox1 && iy1 <= oy1
}

impl DirtySet {
    pub(crate) fn full() -> Self {
        Self::Full
    }

    pub(crate) fn single(rect: [u32; 4], frame_w: u32, frame_h: u32) -> Self {
        let mut set = Self::Empty;
        set.push_rect(rect, frame_w, frame_h);
        set
    }

    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::Empty;
    }

    pub(crate) fn push_rect(&mut self, rect: [u32; 4], frame_w: u32, frame_h: u32) {
        if frame_w == 0 || frame_h == 0 || matches!(self, Self::Full) {
            return;
        }
        let [x, y, rw, rh] = rect;
        if x >= frame_w || y >= frame_h || rw == 0 || rh == 0 {
            return;
        }
        let clipped = [x, y, rw.min(frame_w - x), rh.min(frame_h - y)];
        if clipped == [0, 0, frame_w, frame_h] {
            *self = Self::Full;
            return;
        }
        if matches!(self, Self::Empty) {
            *self = Self::Rects(vec![clipped]);
            return;
        }
        let Self::Rects(rects) = self else { return };
        if rects.iter().any(|&o| rect_contains(o, clipped)) {
            return;
        }
        rects.retain(|&o| !rect_contains(clipped, o));
        if rects.len() >= CPU_SHM_MAX_DIRTY_RECTS {
            *self = Self::Full;
            return;
        }
        rects.push(clipped);
        let full_area = u64::from(frame_w) * u64::from(frame_h);
        let dirty_area: u64 = rects.iter().map(|r| u64::from(r[2]) * u64::from(r[3])).sum();
        if dirty_area.saturating_mul(100) >= full_area.saturating_mul(FULL_FRAME_COVERAGE_PCT) {
            *self = Self::Full;
        }
    }

    pub(crate) fn merge(&mut self, other: &Self, frame_w: u32, frame_h: u32) {
        match other {
            Self::Empty => {}
            Self::Full => *self = Self::Full,
            Self::Rects(list) => {
                for &r in list {
                    self.push_rect(r, frame_w, frame_h);
                    if matches!(self, Self::Full) {
                        break;
                    }
                }
            }
        }
    }
}

/// Clips CEF's `OnPaint` dirty rects against `(width, height)` with non-wrapping `i64` math.
/// Returns `Some(DirtySet::Full)` when `dirty` is absent/empty, and `None` when a non-empty
/// dirty list lies entirely outside `(width, height)`.
pub(crate) fn clip_cef_dirty_rects(
    width: u32,
    height: u32,
    dirty: Option<&[cef::Rect]>,
) -> Option<DirtySet> {
    if width == 0 || height == 0 {
        return None;
    }
    let Some(list) = dirty.filter(|d| !d.is_empty()) else {
        return Some(DirtySet::Full);
    };
    let mut set = DirtySet::Empty;
    let (fw, fh) = (i64::from(width), i64::from(height));
    for r in list {
        if r.width <= 0 || r.height <= 0 {
            continue;
        }
        let x0 = i64::from(r.x).max(0);
        let y0 = i64::from(r.y).max(0);
        let x1 = (i64::from(r.x) + i64::from(r.width)).min(fw);
        let y1 = (i64::from(r.y) + i64::from(r.height)).min(fh);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        set.push_rect(
            [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32],
            width,
            height,
        );
    }
    (!set.is_empty()).then_some(set)
}

#[cfg(unix)]
struct EngineShmSlot {
    _fd: std::os::fd::OwnedFd,
    ptr: *mut u8,
    len: usize,
}

#[cfg(windows)]
struct EngineShmSlot {
    _handle: WinHandle,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: only accessed while holding `Mutex<TabCpuShm>`, and mapped views are process-wide.
unsafe impl Send for EngineShmSlot {}

impl EngineShmSlot {
    #[cfg(unix)]
    #[allow(unsafe_code)]
    fn map_fd(fd: std::os::fd::OwnedFd, expected_len: usize) -> Result<Self, ()> {
        use std::os::fd::AsRawFd;
        if expected_len == 0 || expected_len > CPU_SHM_MAX_SLOT_BYTES {
            return Err(());
        }
        // SAFETY: `libc::stat` is plain C data; `fd` is a valid owned file descriptor.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is owned and live; `st` is valid writable storage.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(());
        }
        if st.st_size < 0 || (st.st_size as u64) < (expected_len as u64) {
            return Err(());
        }
        // SAFETY: `fd` is verified to have at least `expected_len` bytes; mapping is unmapped in Drop.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                expected_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED || raw.is_null() {
            return Err(());
        }
        Ok(Self { _fd: fd, ptr: raw.cast::<u8>(), len: expected_len })
    }

    #[cfg(windows)]
    #[allow(unsafe_code)]
    fn map_handle(handle: WinHandle, expected_len: usize) -> Result<Self, ()> {
        use windows::Win32::System::Memory::{
            FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_BASIC_INFORMATION, MapViewOfFile,
            UnmapViewOfFile, VirtualQuery,
        };
        if expected_len == 0 || expected_len > CPU_SHM_MAX_SLOT_BYTES {
            return Err(());
        }
        // SAFETY: `handle.0` is an owned section handle received from the trusted host.
        let view = unsafe { MapViewOfFile(handle.0, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, expected_len) };
        if view.Value.is_null() {
            return Err(());
        }
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `view.Value` is a live mapped view address.
        let queried = unsafe {
            VirtualQuery(
                Some(view.Value),
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried == 0 || mbi.RegionSize < expected_len {
            // SAFETY: `view` was mapped above and is not stored.
            unsafe {
                let _ = UnmapViewOfFile(view);
            }
            return Err(());
        }
        Ok(Self { _handle: handle, ptr: view.Value.cast::<u8>(), len: expected_len })
    }

    #[allow(unsafe_code)]
    fn write_dirty(
        &mut self,
        src: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        full: bool,
        dirty_rects: &[[u32; 4]],
    ) -> bool {
        let Some(src_row_bytes) = (width as usize).checked_mul(4) else { return false };
        let Some(src_total) = src_row_bytes.checked_mul(height as usize) else { return false };
        let dst_stride = stride as usize;
        if src.len() != src_total || dst_stride < src_row_bytes {
            return false;
        }
        let Some(dst_total) = dst_stride.checked_mul(height as usize) else { return false };
        if dst_total > self.len {
            return false;
        }
        // SAFETY: this slot is exclusively owned by the engine (`SlotStatus::Free`) and `self.ptr`
        // points to a live writable mapping of length `self.len >= dst_total`.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.ptr, dst_total) };
        if full {
            if dst_stride == src_row_bytes {
                dst[..src_total].copy_from_slice(src);
            } else {
                for y in 0..(height as usize) {
                    let s_off = y * src_row_bytes;
                    let d_off = y * dst_stride;
                    dst[d_off..d_off + src_row_bytes].copy_from_slice(&src[s_off..s_off + src_row_bytes]);
                }
            }
            return true;
        }
        for &[rx, ry, rw, rh] in dirty_rects {
            let Some(x1) = rx.checked_add(rw) else { return false };
            let Some(y1) = ry.checked_add(rh) else { return false };
            if rw == 0 || rh == 0 || x1 > width || y1 > height {
                return false;
            }
            let Some(x_bytes) = (rx as usize).checked_mul(4) else { return false };
            let Some(row_bytes) = (rw as usize).checked_mul(4) else { return false };
            if rx == 0 && rw == width && dst_stride == src_row_bytes {
                let Some(start) = (ry as usize).checked_mul(src_row_bytes) else { return false };
                let Some(len) = (rh as usize).checked_mul(src_row_bytes) else { return false };
                let Some(end) = start.checked_add(len) else { return false };
                if end > src_total || end > dst_total {
                    return false;
                }
                dst[start..end].copy_from_slice(&src[start..end]);
                continue;
            }
            for row in 0..(rh as usize) {
                let y = ry as usize + row;
                let Some(s_off) = y.checked_mul(src_row_bytes).and_then(|o| o.checked_add(x_bytes)) else { return false };
                let Some(d_off) = y.checked_mul(dst_stride).and_then(|o| o.checked_add(x_bytes)) else { return false };
                let Some(s_end) = s_off.checked_add(row_bytes) else { return false };
                let Some(d_end) = d_off.checked_add(row_bytes) else { return false };
                if s_end > src_total || d_end > dst_total {
                    return false;
                }
                dst[d_off..d_end].copy_from_slice(&src[s_off..s_end]);
            }
        }
        true
    }
}

impl Drop for EngineShmSlot {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: `self.ptr` and `self.len` came from `libc::mmap` in `map_fd`.
        unsafe {
            let _ = libc::munmap(self.ptr.cast::<libc::c_void>(), self.len);
        }
        #[cfg(windows)]
        // SAFETY: `self.ptr` came from `MapViewOfFile` in `map_handle`.
        unsafe {
            use windows::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr.cast() });
        }
    }
}

enum SlotStatus {
    Free,
    InFlight { seq: u64, own_delta: DirtySet },
}

struct SlotEntry {
    mapping: EngineShmSlot,
    status: SlotStatus,
}

enum ShmState {
    Idle,
    PendingGrant {
        request_id: u64,
        width: u32,
        height: u32,
        format: CpuPixelFormat,
        requested_at: Instant,
    },
    Active {
        generation: u64,
        width: u32,
        height: u32,
        stride: u32,
        format: CpuPixelFormat,
        slots: Vec<SlotEntry>,
        next_seq: u64,
        acked_seq: u64,
        dropped_dirty: DirtySet,
        dropped_max_seq: u64,
        repaint_needed: bool,
    },
    Fallback {
        width: u32,
        height: u32,
    },
}

/// Outcome of attempting to deliver a software paint through a tab's SHM ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaintAction {
    /// Delivered via SHM, queued a slot request, or coalesced while all slots were in flight.
    Consumed,
    /// Caller should deliver this frame via the bounded base64 `CpuFrame` fallback path.
    FallbackBase64,
}

/// Per-tab software OSR shared-memory ring state machine.
pub(crate) struct TabCpuShm {
    tab_id: u64,
    negotiated: bool,
    next_request_id: u64,
    state: ShmState,
}

impl TabCpuShm {
    pub(crate) fn new(tab_id: u64, negotiated: bool) -> Self {
        Self { tab_id, negotiated, next_request_id: 0, state: ShmState::Idle }
    }

    pub(crate) fn reset_for_hello(&mut self, negotiated: bool) {
        self.negotiated = negotiated;
        self.state = ShmState::Idle;
    }

    pub(crate) fn reset_for_disconnect(&mut self) {
        self.negotiated = false;
        self.state = ShmState::Idle;
    }

    /// Unmaps any active generation immediately and notifies the host so it frees quota bytes.
    pub(crate) fn release(&mut self, out_tx: &Output) {
        if let ShmState::Active { generation, .. } = std::mem::replace(&mut self.state, ShmState::Idle) {
            let _ = out_tx.send(EngineMsg::CpuShmRelease { tab_id: self.tab_id, generation });
        }
    }

    pub(crate) fn wake_at(&self) -> Option<Instant> {
        match self.state {
            ShmState::PendingGrant { requested_at, .. } => Some(requested_at + REQUEST_TIMEOUT),
            _ => None,
        }
    }

    /// Falls back to base64 if a host fails to answer `CpuShmRequest` within `REQUEST_TIMEOUT`.
    pub(crate) fn poll_timeout(&mut self, now: Instant) -> bool {
        if let ShmState::PendingGrant { width, height, requested_at, .. } = self.state
            && now >= requested_at + REQUEST_TIMEOUT
        {
            self.state = ShmState::Fallback { width, height };
            return true;
        }
        false
    }

    /// Installs a host-granted SHM generation after validating dimensions, stride, quota, and
    /// mapping every slot. Returns `true` when the caller should invalidate CEF `PET_VIEW`.
    pub(crate) fn on_grant(&mut self, grant: ShmGrantPayload, out_tx: &Output) -> bool {
        if !self.negotiated || grant.tab_id != self.tab_id {
            return false;
        }
        let ShmState::PendingGrant { request_id, width, height, format, .. } = self.state else {
            // Stale grant for a superseded resize/close; drop owned handles/FDs and notify host.
            let _ = out_tx.send(EngineMsg::CpuShmRelease {
                tab_id: self.tab_id,
                generation: grant.generation,
            });
            return false;
        };
        let grant_gen = grant.generation;
        let reject = |this: &mut Self| {
            let _ = out_tx.send(EngineMsg::CpuShmRelease {
                tab_id: this.tab_id,
                generation: grant_gen,
            });
            this.state = ShmState::Fallback { width, height };
            true
        };
        if grant.request_id != request_id
            || grant.width != width
            || grant.height != height
            || grant.format != format
            || grant.slots == 0
            || grant.slots > CPU_SHM_MAX_SLOTS
            || width == 0
            || height == 0
            || width > CPU_SHM_MAX_SIDE
            || height > CPU_SHM_MAX_SIDE
        {
            return reject(self);
        }
        let Some(min_stride) = width.checked_mul(4) else { return reject(self) };
        if grant.stride < min_stride {
            return reject(self);
        }
        let Some(slot_bytes) = (grant.stride as usize).checked_mul(height as usize) else {
            return reject(self);
        };
        let Some(total_bytes) = slot_bytes.checked_mul(grant.slots as usize) else {
            return reject(self);
        };
        if slot_bytes == 0 || slot_bytes > CPU_SHM_MAX_SLOT_BYTES || total_bytes > CPU_SHM_MAX_TAB_BYTES {
            return reject(self);
        }
        #[cfg(unix)]
        let mapped = {
            if grant.fds.len() != grant.slots as usize {
                return reject(self);
            }
            let mut out = Vec::with_capacity(grant.fds.len());
            for fd in grant.fds {
                let Ok(slot) = EngineShmSlot::map_fd(fd, slot_bytes) else {
                    return reject(self);
                };
                out.push(SlotEntry { mapping: slot, status: SlotStatus::Free });
            }
            out
        };
        #[cfg(windows)]
        let mapped = {
            if grant.handles.len() != grant.slots as usize {
                return reject(self);
            }
            let mut out = Vec::with_capacity(grant.handles.len());
            for handle in grant.handles {
                let Ok(slot) = EngineShmSlot::map_handle(handle, slot_bytes) else {
                    return reject(self);
                };
                out.push(SlotEntry { mapping: slot, status: SlotStatus::Free });
            }
            out
        };
        self.state = ShmState::Active {
            generation: grant_gen,
            width,
            height,
            stride: grant.stride,
            format,
            slots: mapped,
            next_seq: 0,
            acked_seq: 0,
            dropped_dirty: DirtySet::Empty,
            dropped_max_seq: 0,
            repaint_needed: false,
        };
        true
    }

    pub(crate) fn on_deny(&mut self, request_id: u64) -> bool {
        if let ShmState::PendingGrant { request_id: pending, width, height, .. } = self.state
            && pending == request_id
        {
            self.state = ShmState::Fallback { width, height };
            return true;
        }
        false
    }

    /// Processes a host `CpuShmAck`, releasing the slot, updating the acknowledged baseline,
    /// preserving any rejected frame's delta, and returning `true` when CEF must repaint.
    pub(crate) fn on_ack(
        &mut self,
        generation: u64,
        slot_idx: u32,
        seq: u64,
        accepted: bool,
        need_keyframe: bool,
    ) -> bool {
        let ShmState::Active {
            generation: active_gen,
            width,
            height,
            slots,
            acked_seq,
            dropped_dirty,
            dropped_max_seq,
            repaint_needed,
            ..
        } = &mut self.state
        else {
            return false;
        };
        if *active_gen != generation {
            return false;
        }
        let (w, h) = (*width, *height);
        if let Some(entry) = slots.get_mut(slot_idx as usize)
            && matches!(entry.status, SlotStatus::InFlight { seq: s, .. } if s == seq)
        {
            let prev = std::mem::replace(&mut entry.status, SlotStatus::Free);
            if !accepted && let SlotStatus::InFlight { own_delta, .. } = prev {
                dropped_dirty.merge(&own_delta, w, h);
                *dropped_max_seq = (*dropped_max_seq).max(seq);
            }
        }
        if need_keyframe {
            *acked_seq = 0;
            dropped_dirty.clear();
            *dropped_max_seq = 0;
            *repaint_needed = false;
            return true;
        }
        if accepted && seq > *acked_seq {
            *acked_seq = seq;
            if *acked_seq >= *dropped_max_seq {
                dropped_dirty.clear();
                *dropped_max_seq = 0;
            }
        }
        if *repaint_needed && slots.iter().any(|s| matches!(s.status, SlotStatus::Free)) {
            *repaint_needed = false;
            return true;
        }
        false
    }

    /// Attempts to deliver a BGRA `OnPaint` frame with `dirty` damage over shared memory.
    pub(crate) fn paint(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        dirty: DirtySet,
        out_tx: &Output,
    ) -> PaintAction {
        if !self.negotiated {
            return PaintAction::FallbackBase64;
        }
        let Some(expected) = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4)) else {
            self.release(out_tx);
            return PaintAction::FallbackBase64;
        };
        if width == 0 || height == 0 || bgra.len() != expected {
            return PaintAction::Consumed;
        }
        if width > CPU_SHM_MAX_SIDE || height > CPU_SHM_MAX_SIDE || expected > CPU_SHM_MAX_SLOT_BYTES {
            self.release(out_tx);
            return PaintAction::FallbackBase64;
        }
        let mut write_failed_gen: Option<u64> = None;
        match &mut self.state {
            ShmState::Fallback { width: fw, height: fh } if *fw == width && *fh == height => {
                return PaintAction::FallbackBase64;
            }
            ShmState::PendingGrant { width: pw, height: ph, .. } if *pw == width && *ph == height => {
                return PaintAction::Consumed;
            }
            ShmState::Active {
                generation,
                width: aw,
                height: ah,
                stride,
                format,
                slots,
                next_seq,
                acked_seq,
                dropped_dirty,
                dropped_max_seq,
                repaint_needed,
            } if *aw == width && *ah == height => {
                if dirty.is_empty() && *acked_seq > 0 {
                    return PaintAction::Consumed;
                }
                let Some(slot_idx) = slots.iter().position(|s| matches!(s.status, SlotStatus::Free)) else {
                    dropped_dirty.merge(&dirty, width, height);
                    *dropped_max_seq = (*next_seq).saturating_add(1);
                    *repaint_needed = true;
                    return PaintAction::Consumed;
                };
                let (send_full, predecessor, send_rects) = if *acked_seq == 0 {
                    (true, 0u64, vec![[0, 0, width, height]])
                } else {
                    let mut combined = DirtySet::Empty;
                    for s in slots.iter() {
                        if let SlotStatus::InFlight { seq, own_delta } = &s.status
                            && *seq > *acked_seq
                        {
                            combined.merge(own_delta, width, height);
                        }
                    }
                    combined.merge(dropped_dirty, width, height);
                    combined.merge(&dirty, width, height);
                    match combined {
                        DirtySet::Empty => return PaintAction::Consumed,
                        DirtySet::Full => (true, 0u64, vec![[0, 0, width, height]]),
                        DirtySet::Rects(rects) => (false, *acked_seq, rects),
                    }
                };
                if !slots[slot_idx].mapping.write_dirty(bgra, width, height, *stride, send_full, &send_rects) {
                    write_failed_gen = Some(*generation);
                } else {
                *next_seq = next_seq.saturating_add(1);
                let seq = *next_seq;
                slots[slot_idx].status = SlotStatus::InFlight { seq, own_delta: dirty };
                *repaint_needed = false;
                let _ = out_tx.send(EngineMsg::CpuShmFrame {
                    tab_id: self.tab_id,
                    generation: *generation,
                    slot: slot_idx as u32,
                    seq,
                    predecessor,
                    width,
                    height,
                    stride: *stride,
                    format: *format,
                    full: send_full,
                    dirty_rects: send_rects,
                });
                return PaintAction::Consumed;
                }
            }
            _ => {}
        }
        if let Some(released_gen) = write_failed_gen {
            self.state = ShmState::Fallback { width, height };
            let _ = out_tx.send(EngineMsg::CpuShmRelease { tab_id: self.tab_id, generation: released_gen });
            return PaintAction::FallbackBase64;
        }
        // First frame, resize, or generation change: release any prior generation and request new slots.
        self.release(out_tx);
        self.next_request_id = self.next_request_id.saturating_add(1);
        let request_id = self.next_request_id;
        let format = CpuPixelFormat::Bgra8Premul;
        self.state = ShmState::PendingGrant {
            request_id,
            width,
            height,
            format,
            requested_at: Instant::now(),
        };
        let _ = out_tx.send(EngineMsg::CpuShmRequest {
            tab_id: self.tab_id,
            request_id,
            width,
            height,
            format,
        });
        PaintAction::Consumed
    }
}
