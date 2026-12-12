use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::chunker::audio::{
    AUDIO_TOKENS_PER_SEC, chunk_audio, dry_run_estimate_audio, encode_audio_segment, probe_media,
};
use crate::chunker::text::parse_srt_cues;
use crate::chunker::{
    ChunkOutcome, ChunkerConfig, DryRunEstimate, MAX_INLINE_BYTES, SkipReason, TempDirGuard,
    compute_chunk_hash, compute_media_windows, format_mmss,
};
use crate::config::{MAX_AUDIO_CHUNK_SECS, MAX_VIDEO_CHUNK_SECS, find_in_path};
use crate::error::{GemseekError, Result};
use crate::types::{ChunkDraft, ChunkPayload, FileKind, TokenEstimate};

const PASSTHROUGH_VIDEO_BYTES: u64 = 8 * 1024 * 1024;
const VIDEO_OVERLAP_SECS: usize = 5;
const AUDIO_OVERLAP_SECS: usize = 5;
const VIDEO_TOKENS_PER_FRAME: u64 = 66;
const MAX_VIDEO_FRAMES: u64 = 32;

/// Fast `ffprobe`-only dry-run estimate for video files (visual clips + optional audio track).
pub fn dry_run_estimate_video(path: &Path, cfg: &ChunkerConfig) -> DryRunEstimate {
    let probe = match probe_media(path) {
        Ok(p) => p,
        Err(reason) => return DryRunEstimate::Skipped(reason),
    };
    if !probe.has_video {
        if probe.has_audio {
            return dry_run_estimate_audio(path, cfg);
        }
        return DryRunEstimate::Skipped(SkipReason::Empty);
    }
    if probe.duration_secs <= 0.0 {
        return DryRunEstimate::Skipped(SkipReason::Empty);
    }

    let video_secs = cfg.video_chunk_secs.clamp(10, MAX_VIDEO_CHUNK_SECS);
    let v_windows = compute_media_windows(probe.duration_secs, video_secs, VIDEO_OVERLAP_SECS);
    let video_tokens: u64 = v_windows
        .iter()
        .map(|(s, e)| (e.saturating_sub(*s)).clamp(1, MAX_VIDEO_FRAMES) * VIDEO_TOKENS_PER_FRAME)
        .sum();

    let mut total_chunks = v_windows.len();
    let mut audio_tokens = 0u64;

    if cfg.video_audio && probe.has_audio {
        let audio_secs = cfg.audio_chunk_secs.clamp(10, MAX_AUDIO_CHUNK_SECS);
        let a_windows = compute_media_windows(probe.duration_secs, audio_secs, AUDIO_OVERLAP_SECS);
        total_chunks += a_windows.len();
        audio_tokens = a_windows
            .iter()
            .map(|(s, e)| (e.saturating_sub(*s)).max(1) * AUDIO_TOKENS_PER_SEC)
            .sum();
    }

    DryRunEstimate::Estimated {
        chunk_count: total_chunks,
        tokens: TokenEstimate {
            text: 0,
            image: 0,
            audio: audio_tokens,
            video: video_tokens,
        },
        warnings: Vec::new(),
    }
}

/// Transcodes/slices any video format (`mkv`, `mp4`, `mov`, `webm`, `avi`, etc.) into compact H.264 MP4
/// visual clips, optionally extracts spoken audio track chunks (since Gemini ignores audio inside video),
/// and attaches embedded subtitle text to FTS5 for hybrid keyword search.
pub fn chunk_video(path: &Path, ext: &str, cfg: &ChunkerConfig) -> ChunkOutcome {
    let probe = match probe_media(path) {
        Ok(p) => p,
        Err(reason) => return ChunkOutcome::Skipped(reason),
    };
    if !probe.has_video {
        if probe.has_audio {
            return chunk_audio(path, ext, cfg);
        }
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }
    if probe.duration_secs <= 0.0 {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let video_secs = cfg.video_chunk_secs.clamp(10, MAX_VIDEO_CHUNK_SECS);
    let v_windows = compute_media_windows(probe.duration_secs, video_secs, VIDEO_OVERLAP_SECS);
    if v_windows.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let include_audio = cfg.video_audio && probe.has_audio;
    let file_size = fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
    let native_codec = probe
        .video_codec
        .as_deref()
        .is_some_and(|c| matches!(c, "h264" | "hevc" | "av1" | "vp9"));
    let can_passthrough_video = v_windows.len() == 1
        && matches!(ext, "mp4" | "mov")
        && native_codec
        && file_size <= PASSTHROUGH_VIDEO_BYTES;

    let ffmpeg = find_in_path("ffmpeg");
    if (!can_passthrough_video || include_audio) && ffmpeg.is_none() {
        return ChunkOutcome::Skipped(SkipReason::MissingTool(
            "ffmpeg is required to transcode or slice video files".to_string(),
        ));
    }

    // Best-effort extraction of embedded text subtitles for FTS5 hybrid search (zero API cost).
    let subtitles: Vec<(u64, u64, String)> = match (probe.subtitle_stream_idx, ffmpeg.as_deref()) {
        (Some(sub_idx), Some(ff)) => extract_embedded_subtitles(ff, path, sub_idx),
        _ => Vec::new(),
    };

    let mut chunks = Vec::new();
    let mut warnings = Vec::new();

    for (start, end) in v_windows {
        let dur = end.saturating_sub(start).max(1);
        let range = format!("{}-{}", format_mmss(start), format_mmss(end));
        let locator = if include_audio {
            format!("{range} (video)")
        } else {
            range.clone()
        };

        let (mime_type, data) = if can_passthrough_video {
            let bytes = match fs::read(path) {
                Ok(b) => b,
                Err(e) => {
                    return ChunkOutcome::Skipped(SkipReason::ParseError(format!(
                        "read failed: {e}"
                    )));
                }
            };
            let mime = if ext == "mov" {
                "video/quicktime"
            } else {
                "video/mp4"
            };
            (mime.to_string(), bytes)
        } else {
            let ff = ffmpeg.as_deref().expect("ffmpeg checked above");
            match encode_video_segment(ff, path, start, dur) {
                Ok(bytes) => ("video/mp4".to_string(), bytes),
                Err(msg) => {
                    warnings.push(format!("{locator}: {msg}"));
                    continue;
                }
            }
        };

        if data.is_empty() {
            warnings.push(format!("{locator}: empty video segment"));
            continue;
        }
        if data.len() > MAX_INLINE_BYTES {
            warnings.push(format!(
                "{locator}: encoded video ({} bytes) exceeds 14 MB inline cap; skipped",
                data.len()
            ));
            continue;
        }

        let est_tokens = dur.clamp(1, MAX_VIDEO_FRAMES) * VIDEO_TOKENS_PER_FRAME;
        let fts_content =
            build_video_fts(ext, &locator, &probe.tags_summary, &subtitles, start, end);

        let payload = ChunkPayload::InlineData { mime_type, data };
        let chunk_hash = compute_chunk_hash(&cfg.model, cfg.dimensions, FileKind::Video, &payload);

        chunks.push(ChunkDraft {
            chunk_index: chunks.len(),
            chunk_hash,
            locator,
            line_start: None,
            line_end: None,
            page_start: None,
            page_end: None,
            time_start_secs: Some(start),
            time_end_secs: Some(end),
            fts_content,
            payload,
            estimated_tokens: est_tokens,
            token_estimate: TokenEstimate::video_only(est_tokens),
        });
    }

    if include_audio {
        let ff = ffmpeg.as_deref().expect("ffmpeg checked above");
        let audio_secs = cfg.audio_chunk_secs.clamp(10, MAX_AUDIO_CHUNK_SECS);
        let a_windows = compute_media_windows(probe.duration_secs, audio_secs, AUDIO_OVERLAP_SECS);
        for (start, end) in a_windows {
            let dur = end.saturating_sub(start).max(1);
            let range = format!("{}-{}", format_mmss(start), format_mmss(end));
            let locator = format!("{range} (audio)");
            match encode_audio_segment(ff, path, start, dur) {
                Ok((mime_type, data)) if !data.is_empty() && data.len() <= MAX_INLINE_BYTES => {
                    let est_tokens = dur * AUDIO_TOKENS_PER_SEC;
                    let fts_content =
                        build_video_fts(ext, &locator, &probe.tags_summary, &subtitles, start, end);
                    let payload = ChunkPayload::InlineData { mime_type, data };
                    let chunk_hash =
                        compute_chunk_hash(&cfg.model, cfg.dimensions, FileKind::Video, &payload);
                    chunks.push(ChunkDraft {
                        chunk_index: chunks.len(),
                        chunk_hash,
                        locator,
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
                Ok(_) => warnings.push(format!("{locator}: audio track segment empty or > 14 MB")),
                Err(msg) => warnings.push(format!("{locator}: {msg}")),
            }
        }
    }

    if chunks.is_empty() {
        let msg = if warnings.is_empty() {
            "no video chunks produced".to_string()
        } else {
            warnings.join("; ")
        };
        return ChunkOutcome::Skipped(SkipReason::ParseError(msg));
    }

    ChunkOutcome::Chunks { chunks, warnings }
}

fn build_video_fts(
    ext: &str,
    locator: &str,
    tags_summary: &str,
    subtitles: &[(u64, u64, String)],
    start: u64,
    end: u64,
) -> String {
    let mut parts = vec![format!("video {ext} {locator}")];
    if !tags_summary.is_empty() {
        parts.push(tags_summary.to_string());
    }
    let sub_lines: Vec<&str> = subtitles
        .iter()
        .filter(|(s, e, _)| *e >= start && *s <= end)
        .map(|(_, _, txt)| txt.as_str())
        .collect();
    if !sub_lines.is_empty() {
        let joined = sub_lines.join(" ");
        let truncated: String = joined.chars().take(4_000).collect();
        parts.push(truncated);
    }
    parts.join(" | ")
}

fn extract_embedded_subtitles(
    ffmpeg: &Path,
    path: &Path,
    sub_idx: usize,
) -> Vec<(u64, u64, String)> {
    let map_arg = format!("0:s:{sub_idx}");
    let Ok(out) = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", &map_arg, "-f", "srt", "pipe:1"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() || out.stdout.is_empty() {
        return Vec::new();
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    parse_srt_cues(&raw)
}

fn encode_video_segment(
    ffmpeg: &Path,
    path: &Path,
    start_secs: u64,
    dur_secs: u64,
) -> std::result::Result<Vec<u8>, String> {
    let tmp = TempDirGuard::new("gemseek-vid").map_err(|e| format!("temp dir error: {e}"))?;
    let out_mp4 = tmp.path().join("seg.mp4");

    // Gemini samples at most 32 frames per clip; sampling near that cap shrinks uploads dramatically.
    let target_fps = (MAX_VIDEO_FRAMES as f64 / dur_secs.max(1) as f64).clamp(0.28, 1.0);

    for (max_w, crf) in [(720u32, "30"), (480u32, "35")] {
        let vf = format!("fps={target_fps:.3},scale='min({max_w},iw)':-2");
        let out = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-ss"])
            .arg(start_secs.to_string())
            .arg("-t")
            .arg(dur_secs.to_string())
            .arg("-i")
            .arg(path)
            .args([
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &vf,
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                crf,
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "-y",
            ])
            .arg(&out_mp4)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("ffmpeg video encode failed: {e}"))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("ffmpeg video encode error: {}", stderr.trim()));
        }

        let bytes = fs::read(&out_mp4).map_err(|e| format!("read mp4 failed: {e}"))?;
        if bytes.len() <= MAX_INLINE_BYTES {
            return Ok(bytes);
        }
    }

    Err("encoded video segment exceeds 14 MB inline cap".to_string())
}

/// Prepares up to 120s of a video file as `video/mp4` for `gemseek search --video <PATH>`.
pub fn prepare_video_bytes(path: &Path) -> Result<(String, Vec<u8>)> {
    let probe = probe_media(path).map_err(|r| GemseekError::InvalidConfig(r.to_string()))?;
    if !probe.has_video || probe.duration_secs <= 0.0 {
        return Err(GemseekError::InvalidConfig(format!(
            "`{}` contains no video stream",
            path.display()
        )));
    }
    let ffmpeg = find_in_path("ffmpeg").ok_or_else(|| {
        GemseekError::InvalidConfig("ffmpeg is required to prepare query video files".to_string())
    })?;
    let dur = (probe.duration_secs.ceil() as u64).min(MAX_VIDEO_CHUNK_SECS as u64);
    let data =
        encode_video_segment(&ffmpeg, path, 0, dur.max(1)).map_err(GemseekError::InvalidConfig)?;
    Ok(("video/mp4".to_string(), data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn chunks_synthetic_mkv_with_video_and_audio_when_ffmpeg_installed() {
        let Some(ffmpeg) = find_in_path("ffmpeg") else {
            return;
        };
        if find_in_path("ffprobe").is_none() {
            return;
        }

        let dir = TempDir::new().unwrap();
        let mkv_path = dir.path().join("lecture.mkv");
        let ok = Command::new(ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=320x240:rate=5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
                "-shortest",
                "-y",
            ])
            .arg(&mkv_path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "failed to synthesize test mkv");

        let cfg = ChunkerConfig::new("gemini-embedding-2", 768);
        let est = dry_run_estimate_video(&mkv_path, &cfg);
        assert!(matches!(
            est,
            DryRunEstimate::Estimated { chunk_count: 2, .. }
        ));

        let ChunkOutcome::Chunks { chunks, warnings } = chunk_video(&mkv_path, "mkv", &cfg) else {
            panic!("expected video + audio chunks");
        };
        assert!(warnings.is_empty());
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].locator.contains("(video)"));
        assert!(chunks[1].locator.contains("(audio)"));
    }
}
