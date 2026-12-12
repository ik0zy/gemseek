//! Entrypoint for `gemseek-gui` (dual-mode native GPUI desktop app & Raycast quick launcher).

mod launcher;
mod state;
mod text_input;
mod theme;
mod workspace;

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use gemseek::config::{default_config_path, default_db_path};
use gpui::{
    App, AppContext, Bounds, QuitMode, TitlebarOptions, WindowBounds, WindowDecorations,
    WindowKind, WindowOptions, px, size,
};

use crate::launcher::LauncherView;
use crate::workspace::WorkspaceView;

#[derive(Debug, Parser)]
#[command(
    name = "gemseek-gui",
    version,
    about = "Lightweight native GPUI desktop app and Raycast-style quick launcher for gemseek"
)]
struct GuiCli {
    /// Open in compact floating Raycast command-bar mode (exits on Esc or file open)
    #[arg(long)]
    launcher: bool,

    /// Path to the local SQLite index database
    #[arg(long, env = "GEMSEEK_DB", value_name = "PATH")]
    db: Option<PathBuf>,

    /// Gemini embedding model override
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Output embedding dimensions override
    #[arg(long, value_name = "USIZE")]
    dim: Option<usize>,
}

fn main() {
    let args = GuiCli::parse();
    let db_path = args.db.unwrap_or_else(default_db_path);
    let config_path = default_config_path();
    let req_model = args.model;
    let req_dim = args.dim;
    let launcher_mode = args.launcher;

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to initialize tokio runtime"),
    );

    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            if launcher_mode {
                let bounds = Bounds::centered(None, size(px(780.0), px(500.0)), cx);
                let opts = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Gemseek Quick Search".into()),
                        appears_transparent: true,
                        traffic_light_position: None,
                    }),
                    focus: true,
                    show: true,
                    kind: WindowKind::Normal,
                    is_movable: true,
                    is_resizable: false,
                    is_minimizable: false,
                    window_decorations: Some(WindowDecorations::Client),
                    app_id: Some("gemseek-launcher".to_string()),
                    ..Default::default()
                };
                cx.open_window(opts, move |window, cx| {
                    cx.new(|cx| {
                        LauncherView::new(
                            db_path,
                            config_path,
                            req_model,
                            req_dim,
                            rt,
                            window,
                            cx,
                        )
                    })
                })
                .detach();
            } else {
                let bounds = Bounds::centered(None, size(px(1120.0), px(720.0)), cx);
                let opts = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(860.0), px(540.0))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Gemseek".into()),
                        appears_transparent: true,
                        traffic_light_position: None,
                    }),
                    focus: true,
                    show: true,
                    kind: WindowKind::Normal,
                    is_movable: true,
                    is_resizable: true,
                    is_minimizable: true,
                    window_decorations: Some(WindowDecorations::Client),
                    app_id: Some("gemseek".to_string()),
                    ..Default::default()
                };
                cx.open_window(opts, move |window, cx| {
                    cx.new(|cx| {
                        WorkspaceView::new(
                            db_path,
                            config_path,
                            req_model,
                            req_dim,
                            rt,
                            window,
                            cx,
                        )
                    })
                })
                .detach();
            }
        });
}
