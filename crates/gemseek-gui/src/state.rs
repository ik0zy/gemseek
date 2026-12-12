//! Re-exports of shared non-GPUI backend operations from [`gemseek::desktop`],
//! plus GUI-specific process spawning (`launch_full_app`).

use std::path::Path;
use std::process::{Command, Stdio};

pub use gemseek::desktop::{
    AppSnapshot, AppTab, DaemonControl, MediaAttachment, PacingUpdate, add_watch_folder,
    clear_api_key, ensure_visual_thumbnail, format_eta_long, format_relative_age,
    invalidate_progress_cache, is_previewable_image_path, key_source_label, load_snapshot,
    load_snapshot_light, open_existing_parent_folder, open_existing_path, preview_text_for_hit,
    remove_watch_folder, run_daemon_control, save_api_key, save_pacing_settings, trigger_rescan,
};

pub fn launch_full_app(db_path: &Path, req_model: Option<&str>, req_dim: Option<usize>) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--db").arg(db_path);
    if let Some(m) = req_model {
        cmd.arg("--model").arg(m);
    }
    if let Some(d) = req_dim {
        cmd.arg("--dim").arg(d.to_string());
    }
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
