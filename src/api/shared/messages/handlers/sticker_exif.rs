use std::io::Cursor;

use serde::Serialize;

use crate::error::ApiError;

const VP8X_FLAG_EXIF: u8 = 0x08;
const VP8X_FLAG_ALPHA: u8 = 0x10;

#[derive(Serialize)]
struct StickerExifPayload<'a> {
    #[serde(rename = "sticker-pack-id")]
    sticker_pack_id: &'a str,
    #[serde(rename = "sticker-pack-name")]
    sticker_pack_name: &'a str,
    #[serde(rename = "sticker-pack-publisher")]
    sticker_pack_publisher: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    emojis: Option<&'a [String]>,
}

/// Applies WhatsApp sticker pack metadata (`EXIF` chunk) to a WebP image.
/// Non-WebP images are converted to WebP before embedding the metadata.
pub(crate) fn apply_sticker_watermark(
    data: Vec<u8>,
    pack: Option<&str>,
    author: Option<&str>,
    pack_id: Option<&str>,
    emojis: Option<&[String]>,
) -> Result<Vec<u8>, ApiError> {
    let has_emojis = emojis.is_some_and(|e| !e.is_empty());
    if pack.is_none() && author.is_none() && pack_id.is_none() && !has_emojis {
        return Ok(data);
    }

    let webp = if is_webp(&data) {
        data
    } else {
        convert_to_webp(&data)?
    };

    let generated_id;
    let resolved_pack_id = match pack_id {
        Some(id) if !id.is_empty() => id,
        _ => {
            generated_id = uuid::Uuid::new_v4().to_string();
            &generated_id
        }
    };

    let exif = build_whatsapp_exif(
        resolved_pack_id,
        pack.unwrap_or_default(),
        author.unwrap_or_default(),
        emojis.filter(|e| !e.is_empty()),
    )?;

    inject_webp_exif(&webp, &exif)
}

fn is_webp(data: &[u8]) -> bool {
    data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP"
}

fn convert_to_webp(data: &[u8]) -> Result<Vec<u8>, ApiError> {
    let img = image::load_from_memory(data)
        .map_err(|e| ApiError::BadRequest(format!("Invalid sticker image: {e}")))?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::WebP)
        .map_err(|e| ApiError::Internal(format!("Failed to encode sticker as WebP: {e}")))?;
    Ok(out.into_inner())
}

fn build_whatsapp_exif(
    pack_id: &str,
    pack_name: &str,
    publisher: &str,
    emojis: Option<&[String]>,
) -> Result<Vec<u8>, ApiError> {
    let payload = StickerExifPayload {
        sticker_pack_id: pack_id,
        sticker_pack_name: pack_name,
        sticker_pack_publisher: publisher,
        emojis,
    };
    let json_bytes = serde_json::to_vec(&payload)
        .map_err(|e| ApiError::Internal(format!("Failed to serialize sticker EXIF: {e}")))?;

    let mut exif = Vec::with_capacity(22 + json_bytes.len());
    exif.extend_from_slice(&[
        0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x41, 0x57, 0x07, 0x00,
    ]);
    exif.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    exif.extend_from_slice(&0x16u32.to_le_bytes());
    exif.extend_from_slice(&json_bytes);
    Ok(exif)
}

fn inject_webp_exif(webp: &[u8], exif: &[u8]) -> Result<Vec<u8>, ApiError> {
    if !is_webp(webp) {
        return Err(ApiError::BadRequest("Invalid WebP sticker".to_string()));
    }

    let mut chunks = parse_riff_chunks(webp)?;
    chunks.retain(|(fourcc, _)| fourcc != b"EXIF");

    let has_vp8x = chunks.first().is_some_and(|(fourcc, _)| fourcc == b"VP8X");
    if has_vp8x {
        let (_, payload) = &mut chunks[0];
        if payload.len() < 10 {
            return Err(ApiError::BadRequest("Malformed VP8X chunk".to_string()));
        }
        payload[0] |= VP8X_FLAG_EXIF;
    } else {
        let (width, height, has_alpha) = infer_canvas_info(webp, &chunks)?;
        let vp8x = build_vp8x_chunk(width, height, has_alpha);
        chunks.insert(0, (*b"VP8X", vp8x));
    }

    chunks.push((*b"EXIF", exif.to_vec()));
    Ok(serialize_riff_webp(&chunks))
}

fn parse_riff_chunks(webp: &[u8]) -> Result<Vec<([u8; 4], Vec<u8>)>, ApiError> {
    let mut chunks = Vec::new();
    let mut pos = 12;
    while pos + 8 <= webp.len() {
        let fourcc: [u8; 4] = webp[pos..pos + 4]
            .try_into()
            .map_err(|_| ApiError::BadRequest("Malformed WebP chunk header".to_string()))?;
        let size = u32::from_le_bytes(
            webp[pos + 4..pos + 8]
                .try_into()
                .map_err(|_| ApiError::BadRequest("Malformed WebP chunk size".to_string()))?,
        ) as usize;
        pos += 8;
        if pos + size > webp.len() {
            return Err(ApiError::BadRequest("Truncated WebP chunk".to_string()));
        }
        chunks.push((fourcc, webp[pos..pos + size].to_vec()));
        pos += size + (size % 2);
    }
    Ok(chunks)
}

fn infer_canvas_info(
    webp: &[u8],
    chunks: &[([u8; 4], Vec<u8>)],
) -> Result<(u32, u32, bool), ApiError> {
    let has_alph_chunk = chunks.iter().any(|(fourcc, _)| fourcc == b"ALPH");

    for (fourcc, payload) in chunks {
        if fourcc == b"VP8L" && payload.len() >= 5 && payload[0] == 0x2F {
            let bits = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            let has_alpha = ((bits >> 28) & 1) != 0;
            return Ok((width, height, has_alpha));
        }
        if fourcc == b"VP8 "
            && payload.len() >= 10
            && payload[3] == 0x9D
            && payload[4] == 0x01
            && payload[5] == 0x2A
        {
            let width = u32::from(u16::from_le_bytes([payload[6], payload[7]]) & 0x3FFF);
            let height = u32::from(u16::from_le_bytes([payload[8], payload[9]]) & 0x3FFF);
            return Ok((width, height, has_alph_chunk));
        }
    }

    let reader = image::ImageReader::with_format(Cursor::new(webp), image::ImageFormat::WebP);
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| ApiError::BadRequest(format!("Unable to read WebP dimensions: {e}")))?;
    Ok((width, height, has_alph_chunk))
}

fn build_vp8x_chunk(width: u32, height: u32, has_alpha: bool) -> Vec<u8> {
    let w = width.saturating_sub(1).to_le_bytes();
    let h = height.saturating_sub(1).to_le_bytes();
    let flags = VP8X_FLAG_EXIF | if has_alpha { VP8X_FLAG_ALPHA } else { 0 };
    vec![flags, 0x00, 0x00, 0x00, w[0], w[1], w[2], h[0], h[1], h[2]]
}

fn serialize_riff_webp(chunks: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        12 + chunks
            .iter()
            .map(|(_, p)| 8 + p.len() + (p.len() % 2))
            .sum::<usize>(),
    );
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(b"WEBP");

    for (fourcc, payload) in chunks {
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(0x00);
        }
    }

    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]));
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    fn sample_webp() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(8, 6, image::Rgba([0, 255, 0, 128]));
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::WebP)
            .unwrap();
        buf.into_inner()
    }

    #[test]
    fn no_watermark_returns_input_unchanged() {
        let input = vec![1, 2, 3, 4];
        let out = apply_sticker_watermark(input.clone(), None, None, None, None).unwrap();
        assert_eq!(out, input);

        let empty_emojis: Vec<String> = vec![];
        let out2 =
            apply_sticker_watermark(input.clone(), None, None, None, Some(&empty_emojis)).unwrap();
        assert_eq!(out2, input);
    }

    #[test]
    fn injects_exif_into_webp_and_sets_vp8x() {
        let webp = sample_webp();
        let emojis = vec!["\u{1F525}".to_string()];
        let out = apply_sticker_watermark(
            webp,
            Some("My Pack"),
            Some("My Author"),
            Some("pack-123"),
            Some(&emojis),
        )
        .unwrap();

        assert!(is_webp(&out));
        let chunks = parse_riff_chunks(&out).unwrap();
        assert_eq!(&chunks[0].0, b"VP8X");
        assert_ne!(chunks[0].1[0] & VP8X_FLAG_EXIF, 0);

        let exif = chunks
            .iter()
            .find(|(fourcc, _)| fourcc == b"EXIF")
            .map(|(_, data)| data)
            .expect("EXIF chunk missing");

        assert_eq!(&exif[0..4], &[0x49, 0x49, 0x2A, 0x00]);
        assert_eq!(&exif[10..12], &[0x41, 0x57]);
        let json_len = u32::from_le_bytes(exif[14..18].try_into().unwrap()) as usize;
        assert_eq!(exif.len(), 22 + json_len);

        let parsed: serde_json::Value = serde_json::from_slice(&exif[22..]).unwrap();
        assert_eq!(parsed["sticker-pack-id"], "pack-123");
        assert_eq!(parsed["sticker-pack-name"], "My Pack");
        assert_eq!(parsed["sticker-pack-publisher"], "My Author");
        assert_eq!(parsed["emojis"], serde_json::json!(["\u{1F525}"]));
    }

    #[test]
    fn replaces_existing_exif_and_preserves_animation_chunks() {
        let vp8x = vec![0x02, 0, 0, 0, 10, 0, 0, 10, 0, 0];
        let anim = vec![0, 0, 0, 0, 0, 0];
        let old_exif = vec![1, 2, 3];
        let animated = serialize_riff_webp(&[
            (*b"VP8X", vp8x),
            (*b"ANIM", anim.clone()),
            (*b"EXIF", old_exif),
        ]);

        let out = apply_sticker_watermark(animated, Some("New"), None, Some("id-1"), None).unwrap();
        let chunks = parse_riff_chunks(&out).unwrap();
        assert_eq!(chunks.iter().filter(|(f, _)| f == b"EXIF").count(), 1);
        assert_eq!(
            chunks[0].1[0] & (VP8X_FLAG_EXIF | 0x02),
            VP8X_FLAG_EXIF | 0x02
        );
        assert!(chunks.iter().any(|(f, d)| f == b"ANIM" && d == &anim));
    }

    #[test]
    fn converts_png_to_webp_with_exif() {
        let png = sample_png();
        let out = apply_sticker_watermark(png, Some("PNG Pack"), Some("Bot"), None, None).unwrap();
        assert!(is_webp(&out));
        let chunks = parse_riff_chunks(&out).unwrap();
        let exif = chunks
            .iter()
            .find(|(fourcc, _)| fourcc == b"EXIF")
            .map(|(_, data)| data)
            .expect("EXIF chunk missing");
        let parsed: serde_json::Value = serde_json::from_slice(&exif[22..]).unwrap();
        assert_eq!(parsed["sticker-pack-name"], "PNG Pack");
        assert_eq!(parsed["sticker-pack-publisher"], "Bot");
        assert!(!parsed["sticker-pack-id"]
            .as_str()
            .unwrap_or_default()
            .is_empty());
    }
}
