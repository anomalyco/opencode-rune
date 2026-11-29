//! Headless Vello rasterizer: renders a `vello::Scene` at the requested device-pixel dimensions
//! into tightly packed `Rgba8Unorm` pixels ready for upload on the host GPU.
//!
//! Lazily initializes `wgpu` on the first render so `--version` and document parsing never touch a
//! GPU driver. Prefers a hardware adapter and falls back to a software adapter (`WARP` / `llvmpipe`)
//! and `use_cpu: true` compute paths when needed.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use office_protocol::{GridMeta, HyperlinkRegion, Response};
use vello::kurbo::Affine;
use vello::peniko::Color;
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene, wgpu};

/// Hard pixel ceiling per rendered page/frame (same 4K-doubled cap as the host compositor).
const MAX_PIXELS: f64 = 4096.0 * 4096.0;

/// A rasterization job submitted by a document worker thread.
pub enum RasterJob {
    Page {
        doc_id: u64,
        page: usize,
        ticket: u64,
        scene: Arc<Scene>,
        css_width: f64,
        css_height: f64,
        pixel_width: u32,
        pixel_height: u32,
    },
    Frame {
        doc_id: u64,
        sheet: usize,
        ticket: u64,
        scene: Arc<Scene>,
        css_width: f64,
        css_height: f64,
        pixel_width: u32,
        pixel_height: u32,
        grid: GridMeta,
        links: Vec<HyperlinkRegion>,
        viewport: [f64; 4],
    },
}

/// Starts the single dedicated rasterizer thread, forwarding completed bitmaps to `out`.
pub fn start(out: Sender<(Response, Vec<u8>)>) -> Option<Sender<RasterJob>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("office-raster".into())
        .spawn(move || run(&rx, &out))
        .ok()?;
    Some(tx)
}

fn run(jobs: &Receiver<RasterJob>, out: &Sender<(Response, Vec<u8>)>) {
    let mut gpu: Option<Result<Gpu, String>> = None;
    while let Ok(first) = jobs.recv() {
        // Coalesce queued renders: keep only the newest ticket for each (doc_id, page) or sheet.
        let mut batch = vec![first];
        batch.extend(jobs.try_iter());
        let batch = coalesce(batch);
        for job in batch {
            let state = gpu.get_or_insert_with(Gpu::init);
            match job {
                RasterJob::Page { doc_id, page, ticket, scene, css_width, css_height, pixel_width, pixel_height } => {
                    let reply = match state.as_mut() {
                        Ok(g) => match g.render(&scene, css_width, css_height, pixel_width, pixel_height) {
                            Ok((w, h, rgba)) => (
                                Response::Page { doc_id, page, ticket, css_width, css_height, pixel_width: w, pixel_height: h },
                                rgba,
                            ),
                            Err(error) => (Response::PageFailed { doc_id, page, ticket, error }, Vec::new()),
                        },
                        Err(reason) => (Response::PageFailed { doc_id, page, ticket, error: reason.clone() }, Vec::new()),
                    };
                    if out.send(reply).is_err() {
                        return;
                    }
                }
                RasterJob::Frame { doc_id, sheet, ticket, scene, css_width, css_height, pixel_width, pixel_height, grid, links, viewport } => {
                    let reply = match state.as_mut() {
                        Ok(g) => match g.render(&scene, css_width, css_height, pixel_width, pixel_height) {
                            Ok((w, h, rgba)) => (
                                Response::Frame {
                                    doc_id,
                                    sheet,
                                    ticket,
                                    css_width,
                                    css_height,
                                    pixel_width: w,
                                    pixel_height: h,
                                    grid,
                                    links,
                                    viewport,
                                },
                                rgba,
                            ),
                            Err(error) => (Response::FrameFailed { doc_id, sheet, ticket, error }, Vec::new()),
                        },
                        Err(reason) => (Response::FrameFailed { doc_id, sheet, ticket, error: reason.clone() }, Vec::new()),
                    };
                    if out.send(reply).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn coalesce(batch: Vec<RasterJob>) -> Vec<RasterJob> {
    if batch.len() <= 1 {
        return batch;
    }
    let mut keep = vec![true; batch.len()];
    for i in 0..batch.len() {
        let superseded = batch[i + 1..].iter().any(|later| match (&batch[i], later) {
            (RasterJob::Page { doc_id: d1, page: p1, .. }, RasterJob::Page { doc_id: d2, page: p2, .. }) => d1 == d2 && p1 == p2,
            (RasterJob::Frame { doc_id: d1, .. }, RasterJob::Frame { doc_id: d2, .. }) => d1 == d2,
            _ => false,
        });
        if superseded {
            keep[i] = false;
        }
    }
    batch.into_iter().zip(keep).filter_map(|(job, k)| k.then_some(job)).collect()
}

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: Renderer,
    target: Option<Target>,
    staging: Option<Staging>,
}

struct Target {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: [u32; 2],
}

struct Staging {
    buffer: wgpu::Buffer,
    size: u64,
}

impl Gpu {
    fn init() -> Result<Self, String> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(request_adapter(&instance, false))
            .or_else(|| pollster::block_on(request_adapter(&instance, true)))
            .ok_or_else(|| "no compatible GPU or software rasterizer adapter was found".to_owned())?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("office-engine"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| format!("could not create GPU device: {e}"))?;

        let force_cpu = force_cpu_env();
        let make_renderer = |use_cpu: bool| {
            Renderer::new(
                &device,
                RendererOptions {
                    use_cpu,
                    antialiasing_support: AaSupport::area_only(),
                    num_init_threads: NonZeroUsize::new(2),
                    pipeline_cache: None,
                },
            )
            .map_err(|e| e.to_string())
        };
        let renderer = if force_cpu {
            make_renderer(true)?
        } else {
            make_renderer(false).or_else(|_| make_renderer(true))?
        };
        Ok(Self { device, queue, renderer, target: None, staging: None })
    }

    fn render(&mut self, page_scene: &Scene, css_width: f64, css_height: f64, req_w: u32, req_h: u32) -> Result<(u32, u32, Vec<u8>), String> {
        let max_dim = f64::from(self.device.limits().max_texture_dimension_2d);
        let (w, h) = (f64::from(req_w.max(1)), f64::from(req_h.max(1)));
        let fit = (MAX_PIXELS / (w * h)).sqrt().min(max_dim / w.max(h)).min(1.0);
        let width = (w * fit).round().max(1.0) as u32;
        let height = (h * fit).round().max(1.0) as u32;

        if !self.target.as_ref().is_some_and(|t| t.size == [width, height]) {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("office-engine-target"),
                size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.target = Some(Target { texture, view, size: [width, height] });
        }

        let Some(target) = self.target.as_ref() else {
            return Err("render target unavailable".to_owned());
        };

        let mut scaled = Scene::new();
        let transform = Affine::scale_non_uniform(f64::from(width) / css_width.max(1.0), f64::from(height) / css_height.max(1.0));
        scaled.append(page_scene, Some(transform));

        let params = RenderParams {
            base_color: Color::TRANSPARENT,
            width,
            height,
            antialiasing_method: AaConfig::Area,
        };
        self.renderer
            .render_to_texture(&self.device, &self.queue, &scaled, &target.view, &params)
            .map_err(|e| format!("vello render failed: {e}"))?;

        let unpadded_row = width.checked_mul(4).ok_or_else(|| "bitmap row overflow".to_owned())?;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_row = unpadded_row.div_ceil(align) * align;
        let total_bytes = u64::from(padded_row) * u64::from(height);

        if !self.staging.as_ref().is_some_and(|s| s.size >= total_bytes) {
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("office-engine-readback"),
                size: total_bytes,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            self.staging = Some(Staging { buffer, size: total_bytes });
        }
        let Some(staging) = self.staging.as_ref() else {
            return Err("readback buffer unavailable".to_owned());
        };

        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("office-engine-copy") });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &staging.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        self.queue.submit(Some(encoder.finish()));

        let slice = staging.buffer.slice(0..total_bytes);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            tx.send(res).ok();
        });
        self.device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| format!("GPU poll failed: {e}"))?;
        rx.recv()
            .map_err(|_| "GPU readback channel closed".to_owned())?
            .map_err(|e| format!("GPU buffer map failed: {e}"))?;

        let mapped = slice.get_mapped_range().map_err(|e| format!("GPU mapped range failed: {e}"))?;
        let mut rgba = Vec::with_capacity((unpadded_row as usize) * (height as usize));
        for row in 0..height as usize {
            let start = row * padded_row as usize;
            rgba.extend_from_slice(&mapped[start..start + unpadded_row as usize]);
        }
        drop(mapped);
        staging.buffer.unmap();
        Ok((width, height, rgba))
    }
}

#[allow(clippy::disallowed_methods)]
fn force_cpu_env() -> bool {
    std::env::var("OPENCODE_OFFICE_USE_CPU").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

async fn request_adapter(instance: &wgpu::Instance, fallback: bool) -> Option<wgpu::Adapter> {
    instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: fallback,
            compatible_surface: None,
            ..Default::default()
        })
        .await
        .ok()
}
