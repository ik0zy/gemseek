use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::chunker::{
    ChunkOutcome, ChunkerConfig, DryRunEstimate, MAX_INLINE_BYTES, SkipReason, compute_chunk_hash,
    compute_media_windows, format_mmss,
};
use crate::config::{MAX_AUDIO_CHUNK_SECS, find_in_path};
use crate::error::{GemseekError, Result};
use crate::types::{ChunkDraft, ChunkPayload, FileKind, TokenEstimate};

const PASSTHROUGH_AUDIO_BYTES: u64 = 8 * 1024 * 1024;
const AUDIO_OVERLAP_SECS: usize = 5;
pub const AUDIO_TOKENS_PER_SEC: u64 = 25;

/// Parsed `ffprobe` metadata shared by audio and video chunkers.
#[derive(Debug, Clone)]
pub struct MediaProbe {
    pub duration_secs: f64,
    pub has_video: bool,
    pub has_audio: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub video_width: Option<u32>,
    pub video_height: Option<u32>,
    pub subtitle_stream_idx: Option<usize>,
    pub tags_summary: String,
}

#[derive(Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    #[serde(default)]
    format: Option<FfprobeFormat>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    codec_name: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    disposition: Option<FfprobeDisposition>,
}

#[derive(Deserialize)]
struct FfprobeDisposition {
    #[serde(default)]
    attached_pic: i32,
}

#[derive(Deserialize)]
struct FfprobeFormat {
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    tags: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Probes duration, streams, and metadata tags via `ffprobe`.
pub fn probe_media(path: &Path) -> std::result::Result<MediaProbe, SkipReason> {
    let ffprobe = find_in_path("ffprobe").ok_or_else(|| {
        SkipReason::MissingTool(
            "ffprobe (from ffmpeg) is required to inspect audio and video files".to_string(),
        )
    })?;

    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| SkipReason::ParseError(format!("ffprobe failed to execute: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(SkipReason::ParseError(format!(
            "ffprobe error: {}",
            stderr.trim()
        )));
    }

    let parsed: FfprobeOutput = serde_json::from_slice(&out.stdout)
        .map_err(|e| SkipReason::ParseError(format!("ffprobe JSON parse error: {e}")))?;

    let mut duration_secs = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(0.0);

    let mut has_video = false;
    let mut has_audio = false;
    let mut video_codec = None;
    let mut audio_codec = None;
    let mut video_width = None;
    let mut video_height = None;
    let mut subtitle_stream_idx = None;
    let mut sub_counter = 0usize;

    for stream in &parsed.streams {
        if let Some(d) = stream
            .duration
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > duration_secs)
        {
            duration_secs = d;
        }
        let ctype = stream.codec_type.as_deref().unwrap_or_default();
        let cname = stream
            .codec_name
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        match ctype {
            "video" => {
                // Ignore embedded album cover art (`attached_pic == 1`) on audio files!
                let is_cover = stream
                    .disposition
                    .as_ref()
                    .is_some_and(|d| d.attached_pic == 1);
                if !is_cover && !has_video {
                    has_video = true;
                    video_codec = Some(cname);
                    video_width = stream.width;
                    video_height = stream.height;
                }
            }
            "audio" => {
                if !has_audio {
                    has_audio = true;
                    audio_codec = Some(cname);
                }
            }
            "subtitle" => {
                if subtitle_stream_idx.is_none()
                    && matches!(
                        cname.as_str(),
                        "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text"
                    )
                {
                    subtitle_stream_idx = Some(sub_counter);
                }
                sub_counter += 1;
            }
            _ => {}
        }
    }

    let mut tag_parts = Vec::new();
    if let Some(tags) = parsed.format.as_ref().and_then(|f| f.tags.as_ref()) {
        for (k, v) in tags {
            let kl = k.to_ascii_lowercase();
            if matches!(
                kl.as_str(),
                "title" | "artist" | "album" | "album_artist" | "genre" | "date" | "comment"
                    | "description"
            ) && let Some(s) = v.as_str()
            {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    tag_parts.push(format!("{kl}: {trimmed}"));
                }
            }
        }
    }
    tag_parts.sort();

    Ok(MediaProbe {
        duration_secs,
        has_video,
        has_audio,
        video_codec,
        audio_codec,
        video_width,
        video_height,
        subtitle_stream_idx,
        tags_summary: tag_parts.join(" | "),
    })
}

/// Fast `ffprobe`-only dry-run estimate for audio files (zero transcoding).
pub fn dry_run_estimate_audio(path: &Path, cfg: &ChunkerConfig) -> DryRunEstimate {
    let probe = match probe_media(path) {
        Ok(p) => p,
        Err(reason) => return DryRunEstimate::Skipped(reason),
    };
    if !probe.has_audio || probe.duration_secs <= 0.0 {
        return DryRunEstimate::Skipped(SkipReason::Empty);
    }
    let chunk_secs = cfg.audio_chunk_secs.clamp(10, MAX_AUDIO_CHUNK_SECS);
    let windows = compute_media_windows(probe.duration_secs, chunk_secs, AUDIO_OVERLAP_SECS);
    let tokens: u64 = windows
        .iter()
        .map(|(s, e)| (e.saturating_sub(*s)).max(1) * AUDIO_TOKENS_PER_SEC)
        .sum();
    DryRunEstimate::Estimated {
        chunk_count: windows.len(),
        tokens: TokenEstimate::audio_only(tokens),
        warnings: Vec::new(),
    }
}

/// Transcodes/slices any audio format (`mp3`, `flac`, `wav`, `ogg`, `m4a`, `opus`, etc.) into MP3/WAV chunks.
pub fn chunk_audio(path: &Path, ext: &str, cfg: &ChunkerConfig) -> ChunkOutcome {
    let probe = match probe_media(path) {
        Ok(p) => p,
        Err(reason) => return ChunkOutcome::Skipped(reason),
    };
    if !probe.has_audio || probe.duration_secs <= 0.0 {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let chunk_secs = cfg.audio_chunk_secs.clamp(10, MAX_AUDIO_CHUNK_SECS);
    let windows = compute_media_windows(probe.duration_secs, chunk_secs, AUDIO_OVERLAP_SECS);
    if windows.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let file_size = fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
    let can_passthrough = windows.len() == 1
        && matches!(ext, "mp3" | "wav")
        && file_size <= PASSTHROUGH_AUDIO_BYTES;

    let ffmpeg = if can_passthrough {
        None
    } else {
        match find_in_path("ffmpeg") {
            Some(f) => Some(f),
            None => {
                return ChunkOutcome::Skipped(SkipReason::MissingTool(
                    "ffmpeg is required to transcode or slice audio files".to_string(),
                ));
            }
        }
    };

    let mut chunks = Vec::new();
    let mut warnings = Vec::new();

    for (start, end) in windows {
        let dur = end.saturating_sub(start).max(1);
        let range = format!("{}-{}", format_mmss(start), format_mmss(end));

        let (mime_type, data) = if can_passthrough {
            let bytes = match fs::read(path) {
                Ok(b) => b,
                Err(e) => {
                    return ChunkOutcome::Skipped(SkipReason::ParseError(format!(
                        "read failed: {e}"
                    )));
                }
            };
            let mime = if ext == "wav" {
                "audio/wav"
            } else {
                "audio/mpeg"
            };
            (mime.to_string(), bytes)
        } else {
            let ff = ffmpeg.as_deref().expect("ffmpeg checked above");
            match encode_audio_segment(ff, path, start, dur) {
                Ok(pair) => pair,
                Err(msg) => {
                    warnings.push(format!("{range}: {msg}"));
                    continue;
                }
            }
        };

        if data.is_empty() {
            warnings.push(format!("{range}: empty audio segment"));
            continue;
        }
        if data.len() > MAX_INLINE_BYTES {
            warnings.push(format!(
                "{range}: encoded audio ({} bytes) exceeds 14 MB inline cap; skipped",
                data.len()
            ));
            continue;
        }

        let est_tokens = dur * AUDIO_TOKENS_PER_SEC;
        let mut fts_parts = vec![format!("audio {ext} {range}")];
        if !probe.tags_summary.is_empty() {
            fts_parts.push(probe.tags_summary.clone());
        }
        let fts_content = fts_parts.join(" | ");

        let payload = ChunkPayload::InlineData { mime_type, data };
        let chunk_hash = compute_chunk_hash(&cfg.model, cfg.dimensions, FileKind::Audio, &payload);

        chunks.push(ChunkDraft {
            chunk_index: chunks.len(),
            chunk_hash,
            locator: range,
            line_start: None,
            line_end: None,
            page_start: None,
            page_end: None,
            time_start_secs: Some(start),
            time_end_secs: Some(end),
            fts_content,
            payload,
            estimated_tokens: est_tokens,
            token_estimate: TokenEstimate::audio_only(est_tokens),
        });
    }

    if chunks.is_empty() {
        let msg = if warnings.is_empty() {
            "no audio chunks produced".to_string()
        } else {
            warnings.join("; ")
        };
        return ChunkOutcome::Skipped(SkipReason::ParseError(msg));
    }

    ChunkOutcome::Chunks { chunks, warnings }
}

/// Encodes a `[start, start + dur]` audio slice via `ffmpeg` to 64kbps mono MP3 (or WAV fallback).
pub fn encode_audio_segment(
    ffmpeg: &Path,
    path: &Path,
    start_secs: u64,
    dur_secs: u64,
) -> std::result::Result<(String, Vec<u8>), String> {
    let mp3 = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-ss"])
        .arg(start_secs.to_string())
        .arg("-t")
        .arg(dur_secs.to_string())
        .arg("-i")
        .arg(path)
        .args([
            "-vn",
            "-ac",
            "1",
            "-ar",
            "24000",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "64k",
            "-f",
            "mp3",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .output();

    if let Ok(out) = mp3
        && out.status.success()
        && !out.stdout.is_empty()
    {
        return Ok(("audio/mpeg".to_string(), out.stdout));
    }

    // Fallback to WAV PCM if libmp3lame is unavailable in this ffmpeg build.
    let wav = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-ss"])
        .arg(start_secs.to_string())
        .arg("-t")
        .arg(dur_secs.to_string())
        .arg("-i")
        .arg(path)
        .args([
            "-vn",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("ffmpeg audio encode failed: {e}"))?;

    if wav.status.success() && !wav.stdout.is_empty() {
        return Ok(("audio/wav".to_string(), wav.stdout));
    }

    let stderr = String::from_utf8_lossy(&wav.stderr);
    Err(format!("ffmpeg audio encode error: {}", stderr.trim()))
}

/// Prepares up to 180s of an audio file for cross-modal `gemseek search --audio <PATH>`.
pub fn prepare_audio_bytes(path: &Path) -> Result<(String, Vec<u8>)> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let probe = probe_media(path).map_err(|r| GemseekError::InvalidConfig(r.to_string()))?;
    if !probe.has_audio || probe.duration_secs <= 0.0 {
        return Err(GemseekError::InvalidConfig(format!(
            "`{}` contains no audio stream",
            path.display()
        )));
    }
    let file_size = fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
    if matches!(ext.as_str(), "mp3" | "wav")
        && probe.duration_secs <= MAX_AUDIO_CHUNK_SECS as f64
        && file_size <= PASSTHROUGH_AUDIO_BYTES
    {
        let mime = if ext == "wav" {
            "audio/wav"
        } else {
            "audio/mpeg"
        };
        return Ok((mime.to_string(), fs::read(path)?));
    }
    let ffmpeg = find_in_path("ffmpeg").ok_or_else(|| {
        GemseekError::InvalidConfig(
            "ffmpeg is required to transcode query audio files".to_string(),
        )
    })?;
    let dur = (probe.duration_secs.ceil() as u64).min(MAX_AUDIO_CHUNK_SECS as u64);
    let (mime, data) = encode_audio_segment(&ffmpeg, path, 0, dur.max(1))
        .map_err(GemseekError::InvalidConfig)?;
    if data.len() > MAX_INLINE_BYTES {
        return Err(GemseekError::InvalidConfig(
            "Query audio clip exceeds 14 MB inline cap".to_string(),
        ));
    }
    Ok((mime, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn transcodes_synthetic_flac_when_ffmpeg_installed() {
        let Some(ffmpeg) = find_in_path("ffmpeg") else {
            return;
        };
        if find_in_path("ffprobe").is_none() {
            return;
        }

        let dir = TempDir::new().unwrap();
        let flac_path = dir.path().join("tone.flac");
        let ok = Command::new(ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-metadata",
                "title=Test Tone",
                "-y",
            ])
            .arg(&flac_path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "failed to synthesize test flac");

        let cfg = ChunkerConfig::new("gemini-embedding-2", 768);
        let est = dry_run_estimate_audio(&flac_path, &cfg);
        assert!(matches!(
            est,
            DryRunEstimate::Estimated { chunk_count: 1, .. }
        ));

        let ChunkOutcome::Chunks { chunks, warnings } = chunk_audio(&flac_path, "flac", &cfg)
        else {
            panic!("expected audio chunks");
        };
        assert!(warnings.is_empty());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].time_start_secs, Some(0));
        assert!(chunks[0].fts_content.contains("title: Test Tone"));
        match &chunks[0].payload {
            ChunkPayload::InlineData { mime_type, data } => {
                assert!(mime_type == "audio/mpeg" || mime_type == "audio/wav");
                assert!(!data.is_empty());
            }
            _ => panic!("expected inline audio data"),
        }
    }
}
