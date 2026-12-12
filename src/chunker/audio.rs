use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::chunker::text::{decode_text_bytes, parse_lrc_cues};
use crate::chunker::{
    ChunkOutcome, ChunkerConfig, DryRunEstimate, MAX_INLINE_BYTES, SkipReason, compute_chunk_hash,
    compute_media_windows, format_mmss,
};
use crate::config::{MAX_AUDIO_CHUNK_SECS, find_in_path};
use crate::error::{GemseekError, Result};
use crate::types::{ChunkDraft, ChunkPayload, FileKind, TokenEstimate};

const PASSTHROUGH_AUDIO_BYTES: u64 = 8 * 1024 * 1024;
const AUDIO_OVERLAP_SECS: usize = 5;
const MAX_SIDECAR_LRC_BYTES: u64 = 512 * 1024;
const MAX_TIMED_LYRICS_CHARS: usize = 12_000;
const MAX_UNSYNCED_LYRICS_CHARS: usize = 16_000;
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
    pub embedded_lyrics: Option<String>,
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
    #[serde(default)]
    tags: Option<serde_json::Map<String, serde_json::Value>>,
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

    parse_probe_json(&out.stdout)
}

fn parse_probe_json(json_bytes: &[u8]) -> std::result::Result<MediaProbe, SkipReason> {
    let parsed: FfprobeOutput = serde_json::from_slice(json_bytes)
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
    let mut embedded_lyrics: Option<String> = None;

    let mut collect_tags = |tags: &serde_json::Map<String, serde_json::Value>| {
        for (k, v) in tags {
            let Some(s) = v.as_str() else {
                continue;
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                continue;
            }
            let kl = k.to_ascii_lowercase();
            if matches!(
                kl.as_str(),
                "title"
                    | "artist"
                    | "album"
                    | "album_artist"
                    | "genre"
                    | "date"
                    | "comment"
                    | "description"
            ) {
                tag_parts.push(format!("{kl}: {trimmed}"));
            } else if is_lyrics_tag_key(&kl) {
                let replace = embedded_lyrics
                    .as_ref()
                    .is_none_or(|prev| trimmed.len() > prev.len());
                if replace {
                    embedded_lyrics = Some(trimmed.to_string());
                }
            }
        }
    };

    if let Some(tags) = parsed.format.as_ref().and_then(|f| f.tags.as_ref()) {
        collect_tags(tags);
    }
    for stream in &parsed.streams {
        if let Some(tags) = stream.tags.as_ref() {
            collect_tags(tags);
        }
    }
    tag_parts.sort();
    tag_parts.dedup();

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
        embedded_lyrics,
    })
}

fn is_lyrics_tag_key(kl: &str) -> bool {
    matches!(
        kl,
        "lyrics"
            | "unsyncedlyrics"
            | "unsynced lyrics"
            | "uslt"
            | "syncedlyrics"
            | "synced lyrics"
            | "sylt"
    ) || kl.starts_with("lyrics-")
        || kl.starts_with("lyrics_")
}

fn load_sidecar_lrc(audio_path: &Path) -> Option<String> {
    for ext in ["lrc", "LRC"] {
        let candidate = audio_path.with_extension(ext);
        if candidate == audio_path {
            continue;
        }
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SIDECAR_LRC_BYTES {
            continue;
        }
        if let Ok(bytes) = fs::read(&candidate)
            && let Some(text) = decode_text_bytes(&bytes)
            && !text.trim().is_empty()
        {
            return Some(text);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_audio_fts(
    ext: &str,
    range: &str,
    tags_summary: &str,
    timed_lyrics: &[(u64, u64, String)],
    unsynced_lyrics: Option<&str>,
    start: u64,
    end: u64,
    is_first_chunk: bool,
) -> String {
    let mut fts_parts = vec![format!("audio {ext} {range}")];
    if !tags_summary.is_empty() {
        fts_parts.push(tags_summary.to_string());
    }
    if !timed_lyrics.is_empty() {
        let mut lines = String::new();
        for (cs, ce, text) in timed_lyrics {
            if *cs <= end && *ce >= start {
                if !lines.is_empty() {
                    lines.push(' ');
                }
                lines.push_str(text);
                if lines.chars().count() >= MAX_TIMED_LYRICS_CHARS {
                    break;
                }
            }
        }
        if !lines.is_empty() {
            let capped: String = lines.chars().take(MAX_TIMED_LYRICS_CHARS).collect();
            fts_parts.push(capped);
        }
    } else if is_first_chunk && let Some(raw) = unsynced_lyrics {
        let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if !normalized.is_empty() {
            let capped: String = normalized.chars().take(MAX_UNSYNCED_LYRICS_CHARS).collect();
            fts_parts.push(capped);
        }
    }
    fts_parts.join(" | ")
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
    let can_passthrough =
        windows.len() == 1 && matches!(ext, "mp3" | "wav") && file_size <= PASSTHROUGH_AUDIO_BYTES;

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

    let sidecar_lrc = load_sidecar_lrc(path);
    let timed_lyrics = sidecar_lrc
        .as_deref()
        .map(parse_lrc_cues)
        .filter(|c| !c.is_empty())
        .or_else(|| {
            probe
                .embedded_lyrics
                .as_deref()
                .map(parse_lrc_cues)
                .filter(|c| !c.is_empty())
        })
        .unwrap_or_default();
    let unsynced_lyrics: Option<&str> = if timed_lyrics.is_empty() {
        probe.embedded_lyrics.as_deref().or(sidecar_lrc.as_deref())
    } else {
        None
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
        let fts_content = build_audio_fts(
            ext,
            &range,
            &probe.tags_summary,
            &timed_lyrics,
            unsynced_lyrics,
            start,
            end,
            chunks.is_empty(),
        );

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
        GemseekError::InvalidConfig("ffmpeg is required to transcode query audio files".to_string())
    })?;
    let dur = (probe.duration_secs.ceil() as u64).min(MAX_AUDIO_CHUNK_SECS as u64);
    let (mime, data) =
        encode_audio_segment(&ffmpeg, path, 0, dur.max(1)).map_err(GemseekError::InvalidConfig)?;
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

    #[test]
    fn parses_embedded_lyrics_tags_and_lrc_windows_offline() {
        // ID3v2 USLT (format.tags["lyrics-eng"])
        let mp3_json = serde_json::json!({
            "format": {
                "duration": "180.0",
                "tags": {
                    "title": "Night Train",
                    "artist": "Solo",
                    "lyrics-eng": "Meet me by the midnight train"
                }
            },
            "streams": [{ "codec_type": "audio", "codec_name": "mp3" }]
        })
        .to_string();
        let probe_mp3 = parse_probe_json(mp3_json.as_bytes()).unwrap();
        assert_eq!(
            probe_mp3.embedded_lyrics.as_deref(),
            Some("Meet me by the midnight train")
        );
        assert!(probe_mp3.tags_summary.contains("title: Night Train"));

        // Vorbis/Opus stream-level tags (streams[0].tags["LYRICS"])
        let ogg_json = serde_json::json!({
            "format": { "duration": "90.0" },
            "streams": [{
                "codec_type": "audio",
                "codec_name": "vorbis",
                "tags": {
                    "TITLE": "Ocean Song",
                    "LYRICS": "[00:05.00]Golden sunlight\n[01:10.00]Silver moon"
                }
            }]
        })
        .to_string();
        let probe_ogg = parse_probe_json(ogg_json.as_bytes()).unwrap();
        assert!(probe_ogg.tags_summary.contains("title: Ocean Song"));
        let cues = parse_lrc_cues(probe_ogg.embedded_lyrics.as_deref().unwrap());
        let fts_win1 = build_audio_fts(
            "ogg",
            "00:00-01:00",
            &probe_ogg.tags_summary,
            &cues,
            None,
            0,
            60,
            true,
        );
        let fts_win2 = build_audio_fts(
            "ogg",
            "00:55-01:30",
            &probe_ogg.tags_summary,
            &cues,
            None,
            55,
            90,
            false,
        );
        assert!(fts_win1.contains("Golden sunlight"));
        assert!(!fts_win1.contains("Silver moon"));
        assert!(fts_win2.contains("Silver moon"));

        // Unsynced lyrics attached only to first chunk
        let u1 = build_audio_fts(
            "mp3",
            "00:00-02:00",
            "",
            &[],
            Some("Meet me by the midnight train"),
            0,
            120,
            true,
        );
        let u2 = build_audio_fts(
            "mp3",
            "01:55-03:00",
            "",
            &[],
            Some("Meet me by the midnight train"),
            115,
            180,
            false,
        );
        assert!(u1.contains("Meet me by the midnight train"));
        assert!(!u2.contains("Meet me by the midnight train"));
    }

    #[test]
    fn extracts_embedded_lyrics_and_sidecar_lrc_into_audio_fts() {
        let Some(ffmpeg) = find_in_path("ffmpeg") else {
            return;
        };
        if find_in_path("ffprobe").is_none() {
            return;
        }

        let dir = TempDir::new().unwrap();
        let flac_embedded = dir.path().join("embedded.flac");
        let ok1 = Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-metadata",
                "title=Midnight Test",
                "-metadata",
                "lyrics=Golden sunlight on the ocean waves",
                "-y",
            ])
            .arg(&flac_embedded)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok1);

        let cfg = ChunkerConfig::new("gemini-embedding-2", 768);
        let ChunkOutcome::Chunks { chunks, .. } = chunk_audio(&flac_embedded, "flac", &cfg) else {
            panic!("expected embedded lyrics chunks");
        };
        assert!(
            chunks[0]
                .fts_content
                .contains("Golden sunlight on the ocean waves")
        );

        let flac_sidecar = dir.path().join("sidecar.flac");
        let ok2 = Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=523:duration=2",
                "-y",
            ])
            .arg(&flac_sidecar)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok2);
        fs::write(
            dir.path().join("sidecar.lrc"),
            "[00:00.50]First verse line\n[00:01.50]Second chorus line\n",
        )
        .unwrap();

        let ChunkOutcome::Chunks {
            chunks: sc_chunks, ..
        } = chunk_audio(&flac_sidecar, "flac", &cfg)
        else {
            panic!("expected sidecar lrc chunks");
        };
        assert!(sc_chunks[0].fts_content.contains("First verse line"));
        assert!(sc_chunks[0].fts_content.contains("Second chorus line"));
    }
}
