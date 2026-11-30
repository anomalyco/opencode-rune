//! `ui.capture.image`: the runtime's frame rendered offscreen and read back as a PNG.

use base64::Engine as _;
use rune::Runtime;
use rune::render::{Gpu, OFFSCREEN_FORMAT, Offscreen, Renderer};
use serde_json::{Value, json};

/// The GPU, made on the first capture: a run that never captures never opens one.
pub(crate) struct Pixels {
    gpu: Gpu,
    renderer: Renderer,
    target: Option<Offscreen>,
}

impl Pixels {
    pub(crate) fn new() -> Pixels {
        let gpu = Gpu::headless();
        let renderer = Renderer::new(&gpu.device, OFFSCREEN_FORMAT);
        Pixels { gpu, renderer, target: None }
    }

    /// The current frame as `Frontend.CapturedImageFrame`.
    pub(crate) fn capture<S: 'static>(&mut self, rt: &mut Runtime<S>, size: (f32, f32), scale: f32) -> Result<Value, String> {
        let (width, height) = ((size.0 * scale).round().max(1.0) as u32, (size.1 * scale).round().max(1.0) as u32);
        if self.target.as_ref().is_none_or(|t| (t.width, t.height) != (width, height)) {
            self.target = Some(Offscreen::new(&self.gpu.device, width, height));
        }
        let Some(target) = self.target.as_ref() else { return Err("no offscreen target".into()) };
        self.renderer.render_runtime_to_offscreen(&self.gpu.device, &self.gpu.queue, target, rt);
        let rgba = target.read(&self.gpu.device);
        let png = encode(width, height, &rgba)?;
        Ok(json!({
            "format": "png",
            "width": width,
            "height": height,
            "scale": scale,
            "data": base64::engine::general_purpose::STANDARD.encode(png),
        }))
    }
}

fn encode(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}
