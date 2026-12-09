//! A tab keeps one frame handle for its lifetime. The socket reader and the retained Rune
//! element share it, including when a reconnect paints before the UI has read the tab list.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use rune::{El, NativeSurface, SurfaceFit, Waker};

pub use rune::NativeSurface as TabSurface;

/// Tracks the last CPU `ByteFrame` `(frame_id, vec_capacity)` pushed into a `TabSurface` by
/// software-paint fallback (`push_bgra` / `preview`) so `BrowserHost::estimated_bytes` accounts
/// for retained CPU frame buffers accurately while reporting `0` for GPU-backed surfaces
/// (`SharedTexture`, `PixelBuffer`, `Dmabuf`) and cleared surfaces.
static CPU_FRAMES: OnceLock<Mutex<HashMap<usize, (u64, usize)>>> = OnceLock::new();

fn record_cpu_frame(surface: &TabSurface, frame_id: u64, capacity: usize) {
    let mut map = CPU_FRAMES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    map.insert(surface.key(), (frame_id, capacity));
}

pub(crate) fn cpu_frame_bytes(surface: &TabSurface) -> usize {
    let Some(lock) = CPU_FRAMES.get() else {
        return 0;
    };
    let latest_id = surface.latest().map(|f| f.id);
    let mut map = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let key = surface.key();
    match (latest_id, map.get(&key).copied()) {
        (Some(cur_id), Some((rec_id, cap))) if cur_id == rec_id => cap,
        (_, Some(_)) => {
            map.remove(&key);
            0
        }
        (_, None) => 0,
    }
}

pub(crate) fn preview() -> TabSurface {
    let surface = NativeSurface::new();
    let frame = rune::native_surface::synthetic(640, 360, 0);
    let cap = frame.planes[0].capacity().saturating_add(frame.planes[1].capacity());
    if surface.push_bytes(frame, 1).is_ok() {
        record_cpu_frame(&surface, 1, cap);
    }
    surface
}

pub(crate) fn wake_window(surface: &TabSurface, waker: &Waker) {
    surface.set_waker(waker.clone());
}

pub(crate) fn draw(page: El, surface: &TabSurface) -> El {
    page.native_surface(surface, SurfaceFit::Fill)
}

#[cfg(feature = "engine")]
pub(crate) fn push_bgra(surface: &TabSurface, width: u32, height: u32, bgra: Vec<u8>, frame_id: u64) {
    use rune::native_surface::{ByteFrame, ColorInfo, Format};
    let cap = bgra.capacity();
    let frame = ByteFrame { width, height, format: Format::Bgra, color: ColorInfo::default(), planes: [bgra, Vec::new()] };
    if surface.push_bytes(frame, frame_id).is_ok() {
        record_cpu_frame(surface, frame_id, cap);
    }
}