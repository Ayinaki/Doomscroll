//! Decoding of the QR code PNG that TikTok returns from `get_qrcode`.

use std::io::Cursor;

/// Largest accepted QR PNG side. TikTok's code is a few hundred pixels wide.
const MAX_QR_SIDE: u32 = 2048;

/// Decoded QR image, top-down RGBA8 rows.
pub struct DecodedQr {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decodes a PNG into RGBA8. Palette, 1/2/4/8/16-bit and gray inputs are
/// expanded to 8-bit RGBA; interlaced images are handled by the `png` crate.
pub fn decode_qr_png(bytes: &[u8]) -> anyhow::Result<DecodedQr> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info()?;
    // The image comes from the network: cap the header dimensions before allocating.
    let (w, h) = (reader.info().width, reader.info().height);
    if w == 0 || h == 0 || w > MAX_QR_SIDE || h > MAX_QR_SIDE {
        anyhow::bail!("QR PNG dimensions {w}x{h} are out of range (max {MAX_QR_SIDE} per side)");
    }
    let size = reader.output_buffer_size().unwrap_or(0);
    if size == 0 || size > (MAX_QR_SIDE as usize) * (MAX_QR_SIDE as usize) * 4 {
        anyhow::bail!("QR PNG buffer size {size} is out of range");
    }
    let mut buf = vec![0u8; size];
    let info = reader.next_frame(&mut buf)?;
    let width = info.width;
    let height = info.height;

    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        png::ColorType::Rgb => {
            let src = &buf[..info.buffer_size()];
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for pixel in src.chunks_exact(3) {
                out.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let src = &buf[..info.buffer_size()];
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for pixel in src.chunks_exact(2) {
                out.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let src = &buf[..info.buffer_size()];
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for &gray in src {
                out.extend_from_slice(&[gray, gray, gray, 255]);
            }
            out
        }
        other => anyhow::bail!("unsupported QR PNG color type {other:?}"),
    };

    let expected = (width as usize) * (height as usize) * 4;
    if width == 0 || height == 0 || rgba.len() != expected {
        anyhow::bail!(
            "QR PNG decoded to {}x{} with {} bytes, expected {}",
            width,
            height,
            rgba.len(),
            expected
        );
    }
    Ok(DecodedQr { width, height, rgba })
}

#[cfg(test)]
mod tests {
    use super::decode_qr_png;

    fn encode(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(data).expect("png data");
        }
        out
    }

    #[test]
    fn decodes_rgb_png_to_rgba() {
        let png = encode(2, 1, png::ColorType::Rgb, &[255, 0, 0, 0, 128, 255]);
        let qr = decode_qr_png(&png).expect("decode");
        assert_eq!((qr.width, qr.height), (2, 1));
        assert_eq!(qr.rgba, vec![255, 0, 0, 255, 0, 128, 255, 255]);
    }

    #[test]
    fn decodes_rgba_png_with_alpha_preserved() {
        let png = encode(
            2,
            1,
            png::ColorType::Rgba,
            &[10, 20, 30, 255, 40, 50, 60, 128],
        );
        let qr = decode_qr_png(&png).expect("decode");
        assert_eq!((qr.width, qr.height), (2, 1));
        assert_eq!(qr.rgba, vec![10, 20, 30, 255, 40, 50, 60, 128]);
    }

    #[test]
    fn decodes_grayscale_png_to_rgba() {
        let png = encode(2, 2, png::ColorType::Grayscale, &[0, 255, 128, 64]);
        let qr = decode_qr_png(&png).expect("decode");
        assert_eq!((qr.width, qr.height), (2, 2));
        let expected: Vec<u8> = [0u8, 255, 128, 64]
            .iter()
            .flat_map(|&g| [g, g, g, 255])
            .collect();
        assert_eq!(qr.rgba, expected);
    }

    #[test]
    fn rejects_garbage_bytes() {
        assert!(decode_qr_png(b"").is_err());
        assert!(decode_qr_png(b"not a png at all").is_err());
    }
}
