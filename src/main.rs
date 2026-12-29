mod bookmarks;
mod keyring;
mod logger;
mod models;
mod protocols;
mod state;

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::WindowBuilder,
};
use wry::{
    http::{header::CONTENT_TYPE, Response, StatusCode},
    DragDropEvent, WebViewBuilder,
};

use crate::bookmarks::{export_duck_file, import_duck_file, parse_quick_connect};
use crate::models::{ConnectionProfile, EntryKind};
use crate::state::{AppCore, EventEmitter};

const INDEX_HTML: &[u8] = include_bytes!("../ui/index.html");
const STYLES_CSS: &[u8] = include_bytes!("../ui/styles.css");
const APP_JS: &[u8] = include_bytes!("../ui/app.js");

#[derive(Debug)]
enum UiMessage {
    EvalJs(String),
}

#[derive(Debug, Deserialize)]
struct RpcRequest {
    id: u64,
    cmd: String,
    #[serde(default)]
    args: Value,
}

fn send_to_ui(proxy: &EventLoopProxy<UiMessage>, payload: &Value) {
    if let Ok(serialized) = serde_json::to_string(payload) {
        let safe = serialized
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        let script = format!("window.__fromRust && window.__fromRust({safe});");
        let _ = proxy.send_event(UiMessage::EvalJs(script));
    }
}

async fn dispatch_rpc(core: &Arc<AppCore>, cmd: &str, args: Value) -> Result<Value> {
    match cmd {
        "init_state" => {
            let bms = core.bookmarks.read().await.clone();
            let sess = core.snapshot().await;
            let txs = core.transfers.read().await.clone();
            let edits = core.live_edits.read().await.clone();
            let logs = core.logger.entries();
            let log_file = core.logger.log_file_path().to_string_lossy().to_string();
            Ok(json!({
                "bookmarks": bms,
                "session": sess,
                "transfers": txs,
                "live_edits": edits,
                "logs": logs,
                "log_file": log_file,
            }))
        }

        "clear_logs" => {
            core.logger.clear_session();
            Ok(json!([]))
        }

        "open_log_file" => {
            let path = core.logger.log_file_path();
            if !path.exists() {
                core.logger.log("INFO", "APP", "Opened activity log file");
            }
            open::that_detached(&path)
                .map_err(|e| anyhow!("Failed to open log file '{}': {e}", path.display()))?;
            Ok(Value::String(path.to_string_lossy().to_string()))
        }

        "open_github" => {
            const REPO_URL: &str = "https://github.com/carloaugx/duckling";
            open::that_detached(REPO_URL)
                .map_err(|e| anyhow!("Failed to open GitHub repository: {e}"))?;
            Ok(Value::String(REPO_URL.to_string()))
        }

        "connect" => {
            let profile: ConnectionProfile =
                serde_json::from_value(args.get("profile").cloned().unwrap_or(Value::Null))?;
            let save_bm = args
                .get("save_bookmark")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let snap = core.connect(profile, save_bm).await?;
            let bms = core.bookmarks.read().await.clone();
            Ok(json!({
                "session": snap,
                "bookmarks": bms,
            }))
        }

        "test_connection" => {
            let profile: ConnectionProfile =
                serde_json::from_value(args.get("profile").cloned().unwrap_or(Value::Null))?;
            let count = core.test_connection(profile).await?;
            Ok(json!({ "ok": true, "items": count }))
        }

        "quick_connect" => {
            let raw_url = args
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let profile = parse_quick_connect(raw_url)?;
            let snap = core.connect(profile, false).await?;
            Ok(json!({ "session": snap }))
        }

        "disconnect" => {
            let snap = core.disconnect().await;
            Ok(serde_json::to_value(snap)?)
        }

        "navigate" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("/");
            let snap = core.navigate(path).await?;
            Ok(serde_json::to_value(snap)?)
        }

        "refresh" => {
            let snap = core.refresh().await?;
            Ok(serde_json::to_value(snap)?)
        }

        "create_folder" => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let snap = core.create_folder(name).await?;
            Ok(serde_json::to_value(snap)?)
        }

        "delete_entry" => {
            let remote_path = args
                .get("remote_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing remote path"))?;
            let kind: EntryKind =
                serde_json::from_value(args.get("kind").cloned().unwrap_or_else(|| json!("file")))?;
            let snap = core.delete_entry(remote_path, kind).await?;
            Ok(serde_json::to_value(snap)?)
        }

        "rename_entry" => {
            let remote_path = args
                .get("remote_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing remote path"))?;
            let new_name = args
                .get("new_name")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing new name"))?;
            let snap = core.rename_entry(remote_path, new_name).await?;
            Ok(serde_json::to_value(snap)?)
        }

        "chmod_entry" => {
            let remote_path = args
                .get("remote_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing remote path"))?;
            let octal = args
                .get("octal")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing octal mode"))?;
            let snap = core.chmod_entry(remote_path, octal).await?;
            Ok(serde_json::to_value(snap)?)
        }

        "share_url" => {
            let remote_path = args
                .get("remote_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing remote path"))?;
            let url = core.share_entry_url(remote_path).await?;
            Ok(Value::String(url))
        }

        "save_bookmark" => {
            let profile: ConnectionProfile =
                serde_json::from_value(args.get("profile").cloned().unwrap_or(Value::Null))?;
            let list = core.upsert_bookmark(profile).await?;
            Ok(serde_json::to_value(list)?)
        }

        "delete_bookmark" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
            let list = core.delete_bookmark(id).await?;
            Ok(serde_json::to_value(list)?)
        }

        "import_duck" => {
            let picked = tokio::task::spawn_blocking(|| {
                rfd::FileDialog::new()
                    .set_title("Import Cyberduck Bookmark (.duck)")
                    .add_filter("Cyberduck Bookmark", &["duck"])
                    .pick_file()
            })
            .await?;

            let Some(path) = picked else {
                return Ok(Value::Null);
            };
            let profile = import_duck_file(&path)?;
            let list = core.upsert_bookmark(profile).await?;
            Ok(serde_json::to_value(list)?)
        }

        "export_duck" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
            let profile = {
                let bms = core.bookmarks.read().await;
                bms.iter()
                    .find(|b| b.id == id)
                    .cloned()
                    .ok_or_else(|| anyhow!("Bookmark not found"))?
            };
            let default_name = format!(
                "{}.duck",
                profile
                    .display_label()
                    .replace(['/', '\\', ':', '*'], "_")
            );
            let target = tokio::task::spawn_blocking(move || {
                rfd::FileDialog::new()
                    .set_title("Export .duck Bookmark")
                    .set_file_name(default_name)
                    .add_filter("Cyberduck Bookmark", &["duck"])
                    .save_file()
            })
            .await?;

            let Some(save_path) = target else {
                return Ok(Value::Null);
            };
            export_duck_file(&profile, &save_path)?;
            Ok(Value::String(save_path.to_string_lossy().to_string()))
        }

        "pick_ssh_key" => {
            let ssh_dir = dirs::home_dir().map(|h| h.join(".ssh"));
            let picked = tokio::task::spawn_blocking(move || {
                let mut dlg = rfd::FileDialog::new().set_title("Select SSH Private Key");
                if let Some(dir) = ssh_dir.filter(|d| d.is_dir()) {
                    dlg = dlg.set_directory(dir);
                }
                dlg.pick_file()
            })
            .await?;
            Ok(picked
                .map(|p| Value::String(p.to_string_lossy().to_string()))
                .unwrap_or(Value::Null))
        }

        "download_entry" => {
            let remote_path = args
                .get("remote_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing remote path"))?
                .to_string();
            let kind: EntryKind =
                serde_json::from_value(args.get("kind").cloned().unwrap_or_else(|| json!("file")))?;
            let size = args.get("size").and_then(Value::as_u64).unwrap_or(0);
            let choose_folder = args
                .get("choose_folder")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let default_dl = dirs::download_dir()
                .or_else(dirs::home_dir)
                .unwrap_or_else(|| PathBuf::from("/tmp"));

            let dest_dir = if choose_folder {
                let picked = tokio::task::spawn_blocking(move || {
                    rfd::FileDialog::new()
                        .set_title("Choose Destination Folder")
                        .set_directory(default_dl)
                        .pick_folder()
                })
                .await?;
                match picked {
                    Some(dir) => dir,
                    None => return Ok(Value::Null),
                }
            } else {
                default_dl
            };

            core.enqueue_download(remote_path, kind, size, dest_dir)
                .await?;
            Ok(json!({ "queued": true }))
        }

        "pick_and_upload" => {
            let is_dir = args
                .get("directory")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let paths: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
                let dlg = rfd::FileDialog::new();
                if is_dir {
                    dlg.set_title("Select Local Folder to Upload")
                        .pick_folders()
                        .unwrap_or_default()
                } else {
                    dlg.set_title("Select Local Files to Upload")
                        .pick_files()
                        .unwrap_or_default()
                }
            })
            .await?;

            let count = paths.len();
            if count > 0 {
                core.enqueue_upload_paths(paths).await?;
            }
            Ok(json!(count))
        }

        "upload_paths" => {
            let raw_paths: Vec<String> =
                serde_json::from_value(args.get("paths").cloned().unwrap_or_else(|| json!([])))?;
            let paths: Vec<PathBuf> = raw_paths.into_iter().map(PathBuf::from).collect();
            let count = paths.len();
            if count > 0 {
                core.enqueue_upload_paths(paths).await?;
            }
            Ok(json!(count))
        }

        "cancel_transfer" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
            let list = core.cancel_transfer(id).await;
            Ok(serde_json::to_value(list)?)
        }

        "clear_transfers" => {
            let list = core.clear_finished_transfers().await;
            Ok(serde_json::to_value(list)?)
        }

        "start_live_edit" => {
            let remote_path = args
                .get("remote_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing file path"))?
                .to_string();
            let size = args.get("size").and_then(Value::as_u64).unwrap_or(0);
            let item = core.start_live_edit(remote_path, size).await?;
            Ok(serde_json::to_value(item)?)
        }

        "stop_live_edit" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
            let list = core.stop_live_edit(id).await;
            Ok(serde_json::to_value(list)?)
        }

        other => Err(anyhow!("Unknown RPC command: '{other}'")),
    }
}

fn serve_embedded_asset(uri_path: &str) -> Response<Cow<'static, [u8]>> {
    let clean = uri_path.trim_start_matches('/');
    let (mime, body): (&str, &'static [u8]) = match clean {
        "" | "index.html" => ("text/html; charset=utf-8", INDEX_HTML),
        "styles.css" => ("text/css; charset=utf-8", STYLES_CSS),
        "app.js" => ("text/javascript; charset=utf-8", APP_JS),
        _ => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(Cow::Borrowed(b"Not Found" as &[u8]))
                .unwrap();
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, mime)
        .header(
            "Content-Security-Policy",
            "default-src 'none'; script-src 'self' app://localhost; style-src 'self' 'unsafe-inline' app://localhost; img-src 'self' data: app://localhost; connect-src 'none'",
        )
        .body(Cow::Borrowed(body))
        .unwrap()
}

fn main() -> Result<()> {
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    if cli_args.iter().any(|a| a == "--version" || a == "-V") {
        println!("duckling {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if cli_args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Duckling {} — Fast, lightweight FTP, FTPS, SFTP & S3 client for Linux\n\nUsage:\n  duckling [options]\n\nOptions:\n  -h, --help       Show this help message\n  -V, --version    Show version",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?,
    );

    let event_loop = EventLoopBuilder::<UiMessage>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("Duckling")
        .with_inner_size(LogicalSize::new(1060.0, 680.0))
        .with_min_inner_size(LogicalSize::new(760.0, 480.0))
        .build(&event_loop)
        .map_err(|e| anyhow!("Failed to create window: {e}"))?;

    let emitter_proxy = proxy.clone();
    let emitter: EventEmitter = Arc::new(move |event, data| {
        send_to_ui(
            &emitter_proxy,
            &json!({
                "type": "event",
                "event": event,
                "data": data,
            }),
        );
    });

    let core = AppCore::new(emitter);

    let ipc_core = core.clone();
    let ipc_rt = rt.clone();
    let ipc_proxy = proxy.clone();

    let drop_proxy = proxy.clone();

    let builder = WebViewBuilder::new()
        .with_custom_protocol("app".to_string(), move |_id, request| {
            serve_embedded_asset(request.uri().path())
        })
        .with_url("app://localhost/index.html")
        .with_clipboard(true)
        .with_navigation_handler(|url| url.starts_with("app://localhost/"))
        .with_new_window_req_handler(|_| false)
        .with_ipc_handler(move |req| {
            let Ok(rpc_req) = serde_json::from_str::<RpcRequest>(req.body()) else {
                return;
            };
            let core_clone = ipc_core.clone();
            let proxy_clone = ipc_proxy.clone();
            ipc_rt.spawn(async move {
                let response = match dispatch_rpc(&core_clone, &rpc_req.cmd, rpc_req.args).await {
                    Ok(data) => json!({
                        "type": "response",
                        "id": rpc_req.id,
                        "ok": true,
                        "data": data,
                    }),
                    Err(err) => json!({
                        "type": "response",
                        "id": rpc_req.id,
                        "ok": false,
                        "error": format!("{err:#}"),
                    }),
                };
                send_to_ui(&proxy_clone, &response);
            });
        })
        .with_drag_drop_handler(move |event| {
            if let DragDropEvent::Drop { paths, .. } = event {
                let list: Vec<String> = paths
                    .into_iter()
                    .map(|p| p.to_string_lossy().to_string())
                    .collect();
                if !list.is_empty() {
                    send_to_ui(
                        &drop_proxy,
                        &json!({
                            "type": "event",
                            "event": "files_dropped",
                            "data": list,
                        }),
                    );
                }
            }
            true
        });

    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window
            .default_vbox()
            .ok_or_else(|| anyhow!("GTK VBox unavailable"))?;
        builder
            .build_gtk(vbox)
            .map_err(|e| anyhow!("Failed to initialize WebKitGTK: {e}"))?
    };

    #[cfg(not(target_os = "linux"))]
    let webview = builder
        .build(&window)
        .map_err(|e| anyhow!("Failed to initialize WebView: {e}"))?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UiMessage::EvalJs(script)) => {
                let _ = webview.evaluate_script(&script);
            }
            _ => {}
        }
    });
}
