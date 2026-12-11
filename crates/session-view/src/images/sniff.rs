//! Image magic-byte format allow-listing and header-only upright dimension sniffing.
//!
//! Native targets delegate to `image::ImageReader` / `image::guess_format`. Browser (`wasm32`)
//! builds omit the pure-Rust `image` codecs (the browser decodes rasters natively via
//! `createImageBitmap`) and parse PNG/JPEG/GIF/WebP/BMP/ICO headers directly.

/// Upright header dimensions `(width, height)` without decoding pixels.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn dimensions(bytes: &[u8]) -> Option<[u32; 2]> {
    use image::ImageDecoder;
    use image::metadata::Orientation::{Rotate90, Rotate90FlipH, Rotate270, Rotate270FlipH};
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let (w, h) = decoder.dimensions();
    let turned = matches!(
        decoder.orientation(),
        Ok(Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH)
    );
    (w > 0 && h > 0).then_some(if turned { [h, w] } else { [w, h] })
}

/// Upright header dimensions `(width, height)` without decoding pixels.
#[cfg(target_arch = "wasm32")]
pub(super) fn dimensions(bytes: &[u8]) -> Option<[u32; 2]> {
    wasm::dimensions(bytes)
}

/// Sniffs `bytes` against an explicit allow-list of safe raster image formats. Never trusts a
/// URL or attachment extension.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn image_ext(bytes: &[u8]) -> Option<&'static str> {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::Png) => Some("png"),
        Ok(image::ImageFormat::Jpeg) => Some("jpg"),
        Ok(image::ImageFormat::Gif) => Some("gif"),
        Ok(image::ImageFormat::WebP) => Some("webp"),
        Ok(image::ImageFormat::Bmp) => Some("bmp"),
        Ok(image::ImageFormat::Ico) => Some("ico"),
        _ => avif_ext(bytes),
    }
}

/// Sniffs `bytes` against an explicit allow-list of safe raster image formats. Never trusts a
/// URL or attachment extension.
#[cfg(target_arch = "wasm32")]
pub(super) fn image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        Some("ico")
    } else {
        avif_ext(bytes)
    }
}

fn avif_ext(bytes: &[u8]) -> Option<&'static str> {
    (bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && matches!(&bytes[8..12], b"avif" | b"avis"))
        .then_some("avif")
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    fn be16(b: &[u8], at: usize) -> Option<u16> {
        let s = b.get(at..at.checked_add(2)?)?;
        Some(u16::from_be_bytes([s[0], s[1]]))
    }

    fn le16(b: &[u8], at: usize) -> Option<u16> {
        let s = b.get(at..at.checked_add(2)?)?;
        Some(u16::from_le_bytes([s[0], s[1]]))
    }

    fn be32(b: &[u8], at: usize) -> Option<u32> {
        let s = b.get(at..at.checked_add(4)?)?;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn le32(b: &[u8], at: usize) -> Option<u32> {
        let s = b.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    pub(super) fn dimensions(bytes: &[u8]) -> Option<[u32; 2]> {
        let [w, h] = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            png_dims(bytes)?
        } else if bytes.starts_with(&[0xFF, 0xD8]) {
            jpeg_dims(bytes)?
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            gif_dims(bytes)?
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            webp_dims(bytes)?
        } else if bytes.starts_with(b"BM") {
            bmp_dims(bytes)?
        } else if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
            ico_dims(bytes)?
        } else {
            return None;
        };
        (w > 0 && h > 0).then_some([w, h])
    }

    fn png_dims(b: &[u8]) -> Option<[u32; 2]> {
        if b.get(12..16) != Some(b"IHDR".as_slice()) {
            return None;
        }
        Some([be32(b, 16)?, be32(b, 20)?])
    }

    fn gif_dims(b: &[u8]) -> Option<[u32; 2]> {
        Some([u32::from(le16(b, 6)?), u32::from(le16(b, 8)?)])
    }

    fn webp_dims(b: &[u8]) -> Option<[u32; 2]> {
        match b.get(12..16)? {
            b"VP8X" => {
                let s = b.get(24..30)?;
                let w = (u32::from(s[0]) | (u32::from(s[1]) << 8) | (u32::from(s[2]) << 16)) + 1;
                let h = (u32::from(s[3]) | (u32::from(s[4]) << 8) | (u32::from(s[5]) << 16)) + 1;
                Some([w, h])
            }
            b"VP8 " => {
                if (*b.get(20)? & 1) != 0 || b.get(23..26) != Some(&[0x9d, 0x01, 0x2a][..]) {
                    return None;
                }
                let w = u32::from(le16(b, 26)? & 0x3fff);
                let h = u32::from(le16(b, 28)? & 0x3fff);
                Some([w, h])
            }
            b"VP8L" => {
                if *b.get(20)? != 0x2f {
                    return None;
                }
                let bits = le32(b, 21)?;
                let w = (bits & 0x3fff) + 1;
                let h = ((bits >> 14) & 0x3fff) + 1;
                Some([w, h])
            }
            _ => None,
        }
    }

    fn bmp_dims(b: &[u8]) -> Option<[u32; 2]> {
        let dib = le32(b, 14)?;
        if dib == 12 {
            Some([u32::from(le16(b, 18)?), u32::from(le16(b, 20)?)])
        } else if dib >= 40 {
            let w_bytes = b.get(18..22)?;
            let h_bytes = b.get(22..26)?;
            let raw_w = i32::from_le_bytes([w_bytes[0], w_bytes[1], w_bytes[2], w_bytes[3]]);
            let raw_h = i32::from_le_bytes([h_bytes[0], h_bytes[1], h_bytes[2], h_bytes[3]]);
            (raw_w > 0 && raw_h != 0).then(|| [raw_w as u32, raw_h.unsigned_abs()])
        } else {
            None
        }
    }

    fn ico_dims(b: &[u8]) -> Option<[u32; 2]> {
        let count = usize::from(le16(b, 4)?).min(32);
        let mut best: Option<[u32; 2]> = None;
        for idx in 0..count {
            let off = 6usize.checked_add(idx.checked_mul(16)?)?;
            let entry = b.get(off..off.checked_add(2)?)?;
            let w = if entry[0] == 0 {
                256
            } else {
                u32::from(entry[0])
            };
            let h = if entry[1] == 0 {
                256
            } else {
                u32::from(entry[1])
            };
            if best
                .is_none_or(|[bw, bh]| u64::from(w) * u64::from(h) > u64::from(bw) * u64::from(bh))
            {
                best = Some([w, h]);
            }
        }
        best
    }

    fn jpeg_dims(b: &[u8]) -> Option<[u32; 2]> {
        let mut pos = 2usize;
        let mut turned = false;
        let mut dims: Option<[u32; 2]> = None;
        while pos < b.len() {
            while pos < b.len() && b[pos] != 0xFF {
                pos += 1;
            }
            while pos < b.len() && b[pos] == 0xFF {
                pos += 1;
            }
            let Some(&marker) = b.get(pos) else { break };
            pos += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
                continue;
            }
            let seg_len = usize::from(be16(b, pos)?);
            if seg_len < 2 {
                break;
            }
            let seg_end = pos.checked_add(seg_len)?;
            if seg_end > b.len() {
                break;
            }
            let payload = &b[pos + 2..seg_end];
            if marker == 0xE1
                && let Some(tiff) = payload.strip_prefix(b"Exif\0\0")
            {
                turned |= exif_is_turned(tiff);
            } else if matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            ) {
                let h = u32::from(be16(payload, 1)?);
                let w = u32::from(be16(payload, 3)?);
                if w > 0 && h > 0 {
                    dims = Some([w, h]);
                    break;
                }
            }
            pos = seg_end;
        }
        dims.map(|[w, h]| if turned { [h, w] } else { [w, h] })
    }

    fn exif_is_turned(tiff: &[u8]) -> bool {
        let le = match tiff.get(0..2) {
            Some(b"II") => true,
            Some(b"MM") => false,
            _ => return false,
        };
        let r16 = |at: usize| if le { le16(tiff, at) } else { be16(tiff, at) };
        let r32 = |at: usize| if le { le32(tiff, at) } else { be32(tiff, at) };
        if r16(2) != Some(42) {
            return false;
        }
        let Some(ifd0) = r32(4).map(|o| o as usize) else {
            return false;
        };
        let Some(count) = r16(ifd0).map(|c| usize::from(c).min(64)) else {
            return false;
        };
        for idx in 0..count {
            let Some(entry) = ifd0.checked_add(2).and_then(|o| o.checked_add(idx * 12)) else {
                break;
            };
            if entry.checked_add(12).is_none_or(|end| end > tiff.len()) {
                break;
            }
            if r16(entry) == Some(0x0112) && r16(entry + 2) == Some(3) && r32(entry + 4) == Some(1)
            {
                return r16(entry + 8).is_some_and(|o| (5..=8).contains(&o));
            }
        }
        false
    }
}
