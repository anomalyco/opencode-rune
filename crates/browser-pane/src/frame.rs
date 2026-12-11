//! A tab keeps one frame handle for its lifetime. The socket reader and the retained Rune
//! element share it, including when a reconnect paints before the UI has read the tab list.
//!
//! On hardware/GPU Rune renderers, frames present through [`rune::NativeSurface`] (shared
//! textures on Windows/macOS/Linux or GPU-uploaded `ByteFrame` fallback). On settled pure Rune
//! CPU (`RenderTier::SoftwareCpu`), where `El::native_surface` would trigger `NeedsGpu`, BGRA
//! software frames convert premultiplied BGRA to straight sRGB RGBA8 once and stream into a
//! retained [`rune::Pixels`] handle drawn via `El::pixels_fit` with identical anchor and 1:1
//! unscaled device-pixel placement. Only one backing retains bytes at a time.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use rune::{El, NativeSurface, Pixels, SurfaceFit, Waker};

const CPU_BACKING_NONE: u8 = 0;
const CPU_BACKING_NATIVE: u8 = 1;
const CPU_BACKING_PIXELS: u8 = 2;

/// Per-tab surface handle wrapping [`rune::NativeSurface`] and a lazy [`rune::Pixels`] handle
/// for pure Rune CPU rendering, with lock-free tracking of the last retained CPU frame
/// `(frame_id, vec_capacity, backing_kind)`.
///
/// Storing the counters per surface instance eliminates any process-global map, avoids pointer
/// ABA reuse, drops automatically on tab close, and incurs zero locks on the paint path.
#[derive(Clone)]
pub struct TabSurface {
    surface: NativeSurface,
    cpu_pixels: Pixels,
    cpu_frame: Arc<(AtomicU64, AtomicUsize, AtomicU8)>,
    cpu_pixels_mode: Arc<AtomicBool>,
}

impl Default for TabSurface {
    fn default() -> Self {
        Self::with_cpu_pixels_mode(Arc::new(AtomicBool::new(false)))
    }
}

impl TabSurface {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_cpu_pixels_mode(cpu_pixels_mode: Arc<AtomicBool>) -> Self {
        Self {
            surface: NativeSurface::new(),
            cpu_pixels: Pixels::new(),
            cpu_frame: Arc::new((AtomicU64::new(0), AtomicUsize::new(0), AtomicU8::new(CPU_BACKING_NONE))),
            cpu_pixels_mode,
        }
    }

    pub(crate) fn bind_cpu_pixels_mode(&mut self, cpu_pixels_mode: Arc<AtomicBool>) {
        self.cpu_pixels_mode = cpu_pixels_mode;
    }

    fn record_cpu_frame(&self, frame_id: u64, capacity: usize, backing: u8) {
        self.cpu_frame.1.store(capacity, Ordering::Relaxed);
        self.cpu_frame.0.store(frame_id, Ordering::Relaxed);
        self.cpu_frame.2.store(backing, Ordering::Release);
    }

    /// Clears both the GPU/native surface and any retained CPU `Pixels` frame.
    pub fn clear(&self) {
        self.surface.clear();
        if self.cpu_pixels.size() != (0, 0) {
            self.cpu_pixels.set(0, 0, Vec::new());
        }
        self.cpu_frame.1.store(0, Ordering::Relaxed);
        self.cpu_frame.0.store(0, Ordering::Relaxed);
        self.cpu_frame.2.store(CPU_BACKING_NONE, Ordering::Release);
    }

    /// Releases whichever frame backing became inactive when the window's settled `RenderTier`
    /// switched between pure CPU (`Pixels`) and GPU (`NativeSurface`) presentation.
    pub(crate) fn clear_inactive_backing(&self, cpu_pixels_active: bool) {
        let cur = self.cpu_frame.2.load(Ordering::Acquire);
        if cpu_pixels_active {
            self.surface.clear();
            if cur == CPU_BACKING_NATIVE {
                self.cpu_frame.1.store(0, Ordering::Relaxed);
                self.cpu_frame.0.store(0, Ordering::Relaxed);
                self.cpu_frame.2.store(CPU_BACKING_NONE, Ordering::Release);
            }
        } else {
            if self.cpu_pixels.size() != (0, 0) {
                self.cpu_pixels.set(0, 0, Vec::new());
            }
            if cur == CPU_BACKING_PIXELS {
                self.cpu_frame.1.store(0, Ordering::Relaxed);
                self.cpu_frame.0.store(0, Ordering::Relaxed);
                self.cpu_frame.2.store(CPU_BACKING_NONE, Ordering::Release);
            }
        }
    }

    /// Drops any retained CPU `Pixels` buffer before pushing an accelerated GPU frame so a tab
    /// never retains dual CPU+GPU full frames.
    #[cfg(feature = "engine")]
    pub(crate) fn note_gpu_frame(&self) {
        if self.cpu_frame.2.load(Ordering::Acquire) == CPU_BACKING_PIXELS {
            if self.cpu_pixels.size() != (0, 0) {
                self.cpu_pixels.set(0, 0, Vec::new());
            }
            self.cpu_frame.1.store(0, Ordering::Relaxed);
            self.cpu_frame.0.store(0, Ordering::Relaxed);
            self.cpu_frame.2.store(CPU_BACKING_NONE, Ordering::Release);
        }
    }

    /// Draws this tab's latest frame onto `page`, choosing retained `Pixels` on pure Rune CPU
    /// (avoiding `NeedsGpu::NativeSurface`) and `NativeSurface` on GPU renderers.
    pub fn draw(&self, page: El) -> El {
        if self.cpu_pixels_mode.load(Ordering::Acquire) {
            page.pixels_fit(&self.cpu_pixels, SurfaceFit::Fill)
        } else {
            page.native_surface(&self.surface, SurfaceFit::Fill)
        }
    }

    /// Retained CPU frame heap capacity (`ByteFrame` or `Pixels` RGBA) when the surface's current
    /// latest frame is a software-fallback frame; returns `0` for GPU-backed surfaces
    /// (`SharedTexture`, `IOSurface`, `dmabuf`) and cleared surfaces.
    pub(crate) fn cpu_frame_bytes(&self) -> usize {
        match self.cpu_frame.2.load(Ordering::Acquire) {
            CPU_BACKING_NATIVE => {
                let Some(latest) = self.surface.latest() else {
                    return 0;
                };
                let rec_id = self.cpu_frame.0.load(Ordering::Acquire);
                if rec_id != 0 && rec_id == latest.id {
                    self.cpu_frame.1.load(Ordering::Relaxed)
                } else {
                    0
                }
            }
            CPU_BACKING_PIXELS => {
                if self.cpu_pixels.size() == (0, 0) {
                    0
                } else {
                    self.cpu_frame.1.load(Ordering::Relaxed)
                }
            }
            _ => 0,
        }
    }
}

impl Deref for TabSurface {
    type Target = NativeSurface;

    fn deref(&self) -> &Self::Target {
        &self.surface
    }
}

impl fmt::Debug for TabSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.surface.fmt(f)
    }
}

/// Converts top-down premultiplied sRGB BGRA8 (CEF `OnPaint`) to straight-alpha sRGB RGBA8
/// (Rune `Pixels::set`) in place in one pass.
fn bgra_premul_to_straight_rgba_in_place(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        let a = px[3];
        if a == 255 {
            px.swap(0, 2);
        } else if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else {
            let b = px[0];
            let g = px[1];
            let r = px[2];
            let alpha = u32::from(a);
            let half = alpha >> 1;
            px[0] = ((u32::from(r) * 255 + half) / alpha).min(255) as u8;
            px[1] = ((u32::from(g) * 255 + half) / alpha).min(255) as u8;
            px[2] = ((u32::from(b) * 255 + half) / alpha).min(255) as u8;
        }
    }
}

/// Crops the top-left `out_w × out_h` region of a tightly packed `width × height` BGRA frame
/// when a software OSR frame exceeds Rune's image atlas side limit (`rune::image::pixels::max_side`),
/// preserving 1:1 top-left device-pixel alignment under `surface_unscaled(true)`.
fn crop_top_left_bgra(bgra: &[u8], width: u32, out_w: u32, out_h: u32) -> Vec<u8> {
    let src_stride = (width as usize) * 4;
    let dst_stride = (out_w as usize) * 4;
    let mut out = Vec::with_capacity(dst_stride.saturating_mul(out_h as usize));
    for row in 0..(out_h as usize) {
        let off = row * src_stride;
        out.extend_from_slice(&bgra[off..off + dst_stride]);
    }
    out
}

fn push_bgra_inner(surface: &TabSurface, width: u32, height: u32, bgra: Vec<u8>, frame_id: u64) {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if width == 0 || height == 0 || bgra.len() != expected {
        return;
    }
    if surface.cpu_pixels_mode.load(Ordering::Acquire) {
        if surface.cpu_frame.2.load(Ordering::Acquire) == CPU_BACKING_NATIVE {
            surface.surface.clear();
        }
        let limit = rune::image::pixels::max_side().max(1);
        let (out_w, out_h, mut rgba) = if width <= limit && height <= limit {
            (width, height, bgra)
        } else {
            let cw = width.min(limit);
            let ch = height.min(limit);
            (cw, ch, crop_top_left_bgra(&bgra, width, cw, ch))
        };
        bgra_premul_to_straight_rgba_in_place(&mut rgba);
        let cap = rgba.capacity();
        surface.record_cpu_frame(frame_id, cap, CPU_BACKING_PIXELS);
        surface.cpu_pixels.set(out_w, out_h, rgba);
        return;
    }
    if surface.cpu_frame.2.load(Ordering::Acquire) == CPU_BACKING_PIXELS
        && surface.cpu_pixels.size() != (0, 0)
    {
        surface.cpu_pixels.set(0, 0, Vec::new());
    }
    use rune::native_surface::{ByteFrame, ColorInfo, Format};
    let cap = bgra.capacity();
    let frame = ByteFrame { width, height, format: Format::Bgra, color: ColorInfo::default(), planes: [bgra, Vec::new()] };
    surface.record_cpu_frame(frame_id, cap, CPU_BACKING_NATIVE);
    surface.push_bytes(frame, frame_id).ok();
}

pub(crate) fn preview_with_mode(cpu_pixels_mode: Arc<AtomicBool>) -> TabSurface {
    let surface = TabSurface::with_cpu_pixels_mode(cpu_pixels_mode);
    if surface.cpu_pixels_mode.load(Ordering::Acquire) {
        // `rune::native_surface::synthetic` emits NV12; build a compact opaque BGRA frame for pure-CPU `Pixels`.
        const W: u32 = 640;
        const H: u32 = 360;
        let mut bgra = vec![0u8; (W as usize) * (H as usize) * 4];
        for (y, row) in bgra.chunks_exact_mut((W as usize) * 4).enumerate() {
            let luma = (24 + (y * 180) / (H as usize)) as u8;
            for px in row.chunks_exact_mut(4) {
                px[0] = luma;
                px[1] = luma;
                px[2] = luma;
                px[3] = 255;
            }
        }
        push_bgra_inner(&surface, W, H, bgra, 1);
    } else {
        let frame = rune::native_surface::synthetic(640, 360, 0);
        let cap = frame.planes[0].capacity().saturating_add(frame.planes[1].capacity());
        surface.record_cpu_frame(1, cap, CPU_BACKING_NATIVE);
        surface.push_bytes(frame, 1).ok();
    }
    surface
}

pub(crate) fn wake_window(surface: &TabSurface, waker: &Waker) {
    surface.set_waker(waker.clone());
}

pub(crate) fn draw(page: El, surface: &TabSurface) -> El {
    surface.draw(page)
}

#[cfg(feature = "engine")]
pub(crate) fn push_bgra(surface: &TabSurface, width: u32, height: u32, bgra: Vec<u8>, frame_id: u64) {
    push_bgra_inner(surface, width, height, bgra, frame_id);
}
