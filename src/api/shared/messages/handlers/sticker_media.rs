use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::api::shared::messages::models::MediaData;
use crate::error::ApiError;

use super::common::get_media_data;
use super::sticker_exif::apply_sticker_watermark;

const MAX_STICKER_BYTES: usize = 500 * 1024;
const DEFAULT_MAX_DURATION_SECS: u32 = 8;
const COMPACT_MAX_DURATION_SECS: u32 = 5;

struct TempFileGuard(PathBuf);

impl TempFileGuard {
    fn new(ext: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("waxum-sticker-{}.{ext}", uuid::Uuid::new_v4()));
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) fn is_video_or_gif(data: &[u8], mimetype: &str) -> bool {
    let mime = mimetype
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("video/") || mime == "image/gif" {
        return true;
    }

    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return true;
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        return true;
    }
    if data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return true;
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"AVI " {
        return true;
    }
    if data.starts_with(b"FLV") {
        return true;
    }
    false
}

pub(crate) fn has_webp_anim_chunk(webp: &[u8]) -> bool {
    if webp.len() < 12 || &webp[0..4] != b"RIFF" || &webp[8..12] != b"WEBP" {
        return false;
    }
    let mut pos = 12;
    while pos + 8 <= webp.len() {
        let fourcc = &webp[pos..pos + 4];
        let size = u32::from_le_bytes(webp[pos + 4..pos + 8].try_into().unwrap_or([0; 4])) as usize;
        if fourcc == b"ANIM" {
            return true;
        }
        pos += 8;
        if pos + size > webp.len() {
            break;
        }
        pos += size + (size % 2);
    }
    false
}

/// Converts a video or animated GIF into a 512x512 animated WebP (under 500 KB)
/// and extracts an Ogg/Opus audio track matching its duration if an audio stream exists.
pub(crate) async fn video_to_sticker_and_audio(
    input_bytes: &[u8],
    extract_audio: bool,
) -> Result<(Vec<u8>, Option<Vec<u8>>), ApiError> {
    let input_file = TempFileGuard::new("bin");
    tokio::fs::write(input_file.path(), input_bytes)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to write temp sticker input: {e}")))?;

    let mut used_secs = DEFAULT_MAX_DURATION_SECS;
    let mut webp =
        encode_animated_webp(input_file.path(), DEFAULT_MAX_DURATION_SECS, 15, 50).await?;

    if webp.len() > MAX_STICKER_BYTES {
        used_secs = COMPACT_MAX_DURATION_SECS;
        webp = encode_animated_webp(input_file.path(), COMPACT_MAX_DURATION_SECS, 10, 25).await?;
    }

    let audio = if extract_audio {
        extract_ogg_opus(input_file.path(), used_secs).await?
    } else {
        None
    };

    Ok((webp, audio))
}

/// Ensures an explicit audio payload is Ogg/Opus, transcoding via `ffmpeg` if needed.
pub(crate) async fn ensure_ogg_opus(data: Vec<u8>, mimetype: &str) -> Result<Vec<u8>, ApiError> {
    let mime = mimetype
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime == "audio/ogg" || data.starts_with(b"OggS") {
        return Ok(data);
    }

    let input_file = TempFileGuard::new("aud");
    tokio::fs::write(input_file.path(), &data)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to write temp audio input: {e}")))?;

    extract_ogg_opus(input_file.path(), DEFAULT_MAX_DURATION_SECS)
        .await?
        .ok_or_else(|| {
            ApiError::BadRequest("Provided audio contains no decodable audio stream".to_string())
        })
}

async fn encode_animated_webp(
    input_path: &Path,
    max_secs: u32,
    fps: u32,
    quality: u32,
) -> Result<Vec<u8>, ApiError> {
    let output_file = TempFileGuard::new("webp");
    let vf = format!(
        "fps={fps},scale=512:512:force_original_aspect_ratio=decrease,format=rgba,pad=512:512:(ow-iw)/2:(oh-ih)/2:color=0x00000000"
    );

    let out = Command::new("ffmpeg")
        .args(["-y", "-i"])
        .arg(input_path)
        .args(["-t", &max_secs.to_string(), "-vf", &vf])
        .args([
            "-c:v",
            "libwebp",
            "-lossless",
            "0",
            "-q:v",
            &quality.to_string(),
            "-loop",
            "0",
            "-preset",
            "default",
            "-an",
        ])
        .arg(output_file.path())
        .output()
        .await
        .map_err(|e| {
            ApiError::Internal(format!(
                "ffmpeg not available to convert video sticker: {e}"
            ))
        })?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(ApiError::BadRequest(format!(
            "Failed to convert video to WebP sticker: {stderr}"
        )));
    }

    tokio::fs::read(output_file.path())
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to read generated WebP sticker: {e}")))
}

async fn extract_ogg_opus(input_path: &Path, max_secs: u32) -> Result<Option<Vec<u8>>, ApiError> {
    let output_file = TempFileGuard::new("ogg");

    let out = Command::new("ffmpeg")
        .args(["-y", "-i"])
        .arg(input_path)
        .args([
            "-t",
            &max_secs.to_string(),
            "-map",
            "0:a:0",
            "-vn",
            "-c:a",
            "libopus",
            "-b:a",
            "32k",
            "-ac",
            "1",
            "-ar",
            "48000",
            "-f",
            "ogg",
        ])
        .arg(output_file.path())
        .output()
        .await
        .map_err(|e| ApiError::Internal(format!("ffmpeg not available to extract audio: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("matches no streams")
            || stderr.contains("does not contain any stream")
            || stderr.contains("Stream specifier ':a:0' in filtergraph")
        {
            return Ok(None);
        }
        return Ok(None);
    }

    let bytes = tokio::fs::read(output_file.path())
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to read extracted Ogg audio: {e}")))?;

    if bytes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(bytes))
    }
}

/// Estimates duration in whole seconds from the last `OggS` page granule position
/// (Opus always ticks at 48,000 Hz).
pub(crate) fn ogg_opus_duration_secs(ogg: &[u8]) -> Option<u32> {
    let mut last_granule: Option<u64> = None;
    let mut pos = 0;
    while pos + 27 <= ogg.len() {
        if &ogg[pos..pos + 4] != b"OggS" {
            pos += 1;
            continue;
        }
        let granule = u64::from_le_bytes(ogg[pos + 6..pos + 14].try_into().ok()?);
        if granule != u64::MAX {
            last_granule = Some(granule);
        }
        let page_segments = ogg[pos + 26] as usize;
        if pos + 27 + page_segments > ogg.len() {
            break;
        }
        let body_len: usize = ogg[pos + 27..pos + 27 + page_segments]
            .iter()
            .map(|&b| b as usize)
            .sum();
        pos += 27 + page_segments + body_len;
    }

    last_granule.map(|g| ((g / 48_000) as u32).max(1))
}

/// Downloads/decodes sticker media (converting video/GIF via `ffmpeg` and
/// extracting Ogg/Opus audio when present), applies EXIF watermark metadata,
/// uploads sticker and optional audio to WhatsApp, and returns a populated
/// `StickerMessage` (with protobuf field 26 `audio` when audio is attached).
pub(crate) async fn prepare_sticker_message(
    client: &whatsapp_rust::Client,
    sticker: &MediaData,
    audio: Option<&MediaData>,
    pack: Option<&str>,
    author: Option<&str>,
    pack_id: Option<&str>,
    emojis: Option<&[String]>,
) -> Result<waproto::whatsapp::message::StickerMessage, ApiError> {
    let (raw_data, raw_mimetype) = get_media_data(sticker).await?;

    let (sticker_bytes, extracted_audio) = if is_video_or_gif(&raw_data, &raw_mimetype) {
        video_to_sticker_and_audio(&raw_data, audio.is_none()).await?
    } else {
        (raw_data, None)
    };

    let webp_data = apply_sticker_watermark(sticker_bytes, pack, author, pack_id, emojis)?;
    let is_animated = has_webp_anim_chunk(&webp_data);

    let audio_ogg = match audio {
        Some(audio_media) => {
            let (audio_bytes, audio_mime) = get_media_data(audio_media).await?;
            Some(ensure_ogg_opus(audio_bytes, &audio_mime).await?)
        }
        None => extracted_audio,
    };

    let sticker_upload = client
        .upload(
            webp_data.clone(),
            wacore::download::MediaType::Sticker,
            Default::default(),
        )
        .await
        .map_err(|e| ApiError::MediaUploadFailed(e.to_string()))?;

    let audio_msg = if let Some(ogg_bytes) = audio_ogg {
        let seconds = ogg_opus_duration_secs(&ogg_bytes);
        let audio_upload = client
            .upload(
                ogg_bytes.clone(),
                wacore::download::MediaType::Audio,
                Default::default(),
            )
            .await
            .map_err(|e| ApiError::MediaUploadFailed(e.to_string()))?;

        Some(nx!(waproto::whatsapp::message::AudioMessage {
            url: Some(audio_upload.url),
            direct_path: Some(audio_upload.direct_path),
            media_key: Some(audio_upload.media_key.to_vec()),
            file_sha256: Some(audio_upload.file_sha256.to_vec()),
            file_enc_sha256: Some(audio_upload.file_enc_sha256.to_vec()),
            file_length: Some(ogg_bytes.len() as u64),
            mimetype: Some("audio/ogg; codecs=opus".to_string()),
            seconds,
            ..Default::default()
        }))
    } else {
        None
    };

    Ok(nx!(waproto::whatsapp::message::StickerMessage {
        url: Some(sticker_upload.url),
        direct_path: Some(sticker_upload.direct_path),
        media_key: Some(sticker_upload.media_key.to_vec()),
        file_sha256: Some(sticker_upload.file_sha256.to_vec()),
        file_enc_sha256: Some(sticker_upload.file_enc_sha256.to_vec()),
        file_length: Some(webp_data.len() as u64),
        mimetype: Some("image/webp".to_string()),
        is_animated: is_animated.then_some(true),
        audio: audio_msg.map(|m| {
            waproto::whatsapp::message::sticker_message::Audio::AudioMessage(Box::new(m))
        }),
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_video_and_gif_inputs() {
        assert!(is_video_or_gif(&[], "video/mp4"));
        assert!(is_video_or_gif(&[], "image/gif; charset=utf-8"));
        assert!(is_video_or_gif(b"GIF89a...", "application/octet-stream"));
        assert!(is_video_or_gif(
            b"\x00\x00\x00\x18ftypmp42",
            "application/octet-stream"
        ));
        assert!(is_video_or_gif(
            &[0x1A, 0x45, 0xDF, 0xA3, 0x9F],
            "application/octet-stream"
        ));
        assert!(!is_video_or_gif(b"RIFF\x00\x00\x00\x00WEBP", "image/webp"));
    }

    #[test]
    fn parses_ogg_granule_duration() {
        let mut page = vec![0u8; 28];
        page[0..4].copy_from_slice(b"OggS");
        page[6..14].copy_from_slice(&(96_000u64).to_le_bytes());
        page[26] = 1;
        page[27] = 0;
        assert_eq!(ogg_opus_duration_secs(&page), Some(2));
    }

    #[tokio::test]
    async fn converts_synthetic_video_with_audio_when_ffmpeg_present() {
        if Command::new("ffmpeg")
            .arg("-version")
            .output()
            .await
            .is_err()
        {
            return;
        }

        let video_file = TempFileGuard::new("mp4");
        let gen = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(video_file.path())
            .output()
            .await
            .unwrap();
        if !gen.status.success() {
            return;
        }

        let mp4 = tokio::fs::read(video_file.path()).await.unwrap();
        let (webp, audio) = video_to_sticker_and_audio(&mp4, true).await.unwrap();
        assert!(webp.len() >= 12 && &webp[0..4] == b"RIFF" && &webp[8..12] == b"WEBP");
        assert!(webp.len() <= MAX_STICKER_BYTES);
        assert!(has_webp_anim_chunk(&webp));

        let ogg = audio.expect("expected extracted Ogg/Opus audio");
        assert!(ogg.starts_with(b"OggS"));
        assert!(ogg_opus_duration_secs(&ogg).is_some());
    }
}
