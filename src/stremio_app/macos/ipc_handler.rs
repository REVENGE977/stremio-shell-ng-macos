use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use libmpv2::Mpv;
use tao::event_loop::EventLoopProxy;

use crate::stremio_app::{
    discord::DiscordRpc,
    enhanced::{shaders, EnhancedAction, EnhancedManager},
    ipc::{CacheDirectoryRequest, RPCRequest, RPCResponse},
    macos::app::UserEvent,
    open_media::OpenRequest,
    stremio_player::{
        get_chapters, get_playback_stats, set_glsl_shaders,
        thumbnailer::{ThumbnailCmd, DEFAULT_THUMB_MAX_WIDTH},
        CmdVal, InMsg, InMsgArgs, InMsgFn,
    },
    stremio_server,
};

/// Shared channels and state needed by the WebView JS -> Rust IPC worker thread.
pub struct IpcContext {
    pub proxy: EventLoopProxy<UserEvent>,
    pub enhanced: Arc<Mutex<EnhancedManager>>,
    pub player_tx: flume::Sender<String>,
    pub player_mpv: Option<Arc<Mpv>>,
    pub thumbnail_tx: flume::Sender<ThumbnailCmd>,
    pub active_stream_url: Arc<Mutex<Option<String>>>,
    pub open_sender: flume::Sender<OpenRequest>,
    pub web_out_tx: flume::Sender<String>,
    pub local_server_url: Arc<Mutex<Option<String>>>,
    pub discord_rpc: DiscordRpc,
}

enum MpvAuxRequest {
    GetChapters,
    GetPlaybackStats {
        id: String,
    },
    ApplyInstalledShaders {
        id: String,
        preset: String,
        paths: Vec<PathBuf>,
    },
}

/// Spawns the background thread that receives JSON messages posted from WKWebView.
pub fn spawn_ipc_listener(ipc_in_rx: flume::Receiver<String>, ctx: IpcContext) {
    let (mpv_aux_tx, mpv_aux_rx) = flume::bounded::<MpvAuxRequest>(32);
    let aux_proxy = ctx.proxy.clone();
    let aux_mpv = ctx.player_mpv.clone();
    let aux_enhanced = ctx.enhanced.clone();
    thread::Builder::new()
        .name("mpv-aux".to_string())
        .spawn(move || {
            while let Ok(req) = mpv_aux_rx.recv() {
                match req {
                    MpvAuxRequest::GetChapters => {
                        let chapters = aux_mpv
                            .as_ref()
                            .map(|mpv| get_chapters(mpv))
                            .unwrap_or_default();
                        if let Ok(json) = serde_json::to_string(&chapters) {
                            let js = format!(
                                "window.__receiveChapters && window.__receiveChapters({json});"
                            );
                            aux_proxy.send_event(UserEvent::ExecuteScript(js)).ok();
                        }
                    }
                    MpvAuxRequest::GetPlaybackStats { id } => {
                        if let Some(ref mpv) = aux_mpv {
                            let stats = get_playback_stats(mpv);
                            if let (Ok(id_json), Ok(stats_json)) =
                                (serde_json::to_string(&id), serde_json::to_string(&stats))
                            {
                                let js = format!(
                                    "window.__receivePlaybackStats && window.__receivePlaybackStats({id_json}, {stats_json});"
                                );
                                aux_proxy.send_event(UserEvent::ExecuteScript(js)).ok();
                            }
                        }
                    }
                    MpvAuxRequest::ApplyInstalledShaders { id, preset, paths } => {
                        if let Some(ref mpv) = aux_mpv {
                            set_glsl_shaders(mpv, &paths);
                        }
                        let mut mgr = aux_enhanced.lock().unwrap();
                        mgr.set_shader_preset(&preset);

                        let id_json =
                            serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".to_string());
                        let preset_json = serde_json::to_string(&preset)
                            .unwrap_or_else(|_| "\"off\"".to_string());
                        let js = format!(
                            "window.__receiveShaderPresetResult && window.__receiveShaderPresetResult({id_json}, true, {preset_json}, null);"
                        );
                        aux_proxy.send_event(UserEvent::ExecuteScript(js)).ok();
                        push_enhanced_data(&mgr, &aux_proxy);
                    }
                }
            }
        })
        .expect("failed to start mpv-aux worker");

    thread::spawn(move || {
        while let Ok(raw) = ipc_in_rx.recv() {
            if let Ok(action) = serde_json::from_str::<EnhancedAction>(&raw) {
                handle_enhanced_action(action, &ctx, &mpv_aux_tx);
                continue;
            }

            if let Ok(msg) = serde_json::from_str::<RPCRequest>(&raw) {
                handle_rpc_request(msg, &ctx);
            }
        }
    });
}

fn push_enhanced_data(mgr: &EnhancedManager, proxy: &EventLoopProxy<UserEvent>) {
    let running = stremio_server::is_streaming_server_online();
    let data = mgr.ui_data(running);
    if let Ok(json) = serde_json::to_string(&data) {
        let script =
            format!("window.__receiveEnhancedData && window.__receiveEnhancedData({json});");
        proxy.send_event(UserEvent::ExecuteScript(script)).ok();
    }
}

fn push_theme_css(css: Option<&str>, proxy: &EventLoopProxy<UserEvent>) {
    let css_json =
        serde_json::to_string(css.unwrap_or_default()).unwrap_or_else(|_| "\"\"".to_string());
    let theme_script = format!(
        r##"
        (function() {{
            try {{
                var s = document.getElementById('activeTheme') || document.createElement('style');
                s.id = 'activeTheme';
                s.textContent = {css_json};
                (document.head || document.documentElement).appendChild(s);
            }} catch(e) {{}}
        }})();
        "##
    );
    proxy
        .send_event(UserEvent::ExecuteScript(theme_script))
        .ok();
}

fn handle_enhanced_action(
    action: EnhancedAction,
    ctx: &IpcContext,
    mpv_aux_tx: &flume::Sender<MpvAuxRequest>,
) {
    match action {
        EnhancedAction::GetData => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            mgr.reload();
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::OpenThemesFolder => {
            ctx.enhanced.lock().unwrap().open_themes_folder();
        }
        EnhancedAction::OpenPluginsFolder => {
            ctx.enhanced.lock().unwrap().open_plugins_folder();
        }
        EnhancedAction::OpenStreamingServerFolder => {
            ctx.enhanced.lock().unwrap().open_streaming_server_folder();
        }
        EnhancedAction::GetServerStatus { id } => {
            let running = stremio_server::is_streaming_server_online();
            let status = ctx.enhanced.lock().unwrap().get_server_status(running);
            if let Ok(json) = serde_json::to_string(&status) {
                let script = format!(
                    "window.__receiveServerStatus && window.__receiveServerStatus({id:?}, {json});"
                );
                ctx.proxy.send_event(UserEvent::ExecuteScript(script)).ok();
            }
        }
        EnhancedAction::StartStreamingServer { id } => {
            if stremio_server::is_streaming_server_online() {
                let script = format!(
                    "window.__receiveServerStartResult && window.__receiveServerStartResult({id:?}, true);"
                );
                ctx.proxy.send_event(UserEvent::ExecuteScript(script)).ok();
                return;
            }
            ctx.proxy.send_event(UserEvent::RestartServer).ok();
            let proxy_cb = ctx.proxy.clone();
            thread::spawn(move || {
                let mut running = false;
                for _ in 0..40 {
                    thread::sleep(Duration::from_millis(250));
                    if stremio_server::is_streaming_server_online() {
                        running = true;
                        break;
                    }
                }
                let script = format!(
                    "window.__receiveServerStartResult && window.__receiveServerStartResult({id:?}, {running});"
                );
                proxy_cb.send_event(UserEvent::ExecuteScript(script)).ok();
            });
        }
        EnhancedAction::LoadUrl { url } => {
            ctx.proxy.send_event(UserEvent::Navigate(url)).ok();
        }
        EnhancedAction::TogglePlugin { file_name, enabled } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            mgr.toggle_plugin(&file_name, enabled);
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::ApplyTheme { file_name } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            let new_theme = (file_name != "Default").then_some(file_name.as_str());
            let css = mgr.set_active_theme(new_theme);
            push_theme_css(css.as_deref(), &ctx.proxy);
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::Log { level, message } => match level.as_str() {
            "error" => eprintln!("[Enhanced ERROR] {message}"),
            "warn" => eprintln!("[Enhanced WARN] {message}"),
            _ => println!("[Enhanced INFO] {message}"),
        },
        EnhancedAction::HttpGet { id, url } => {
            let proxy = ctx.proxy.clone();
            thread::spawn(move || {
                let (status, payload) = match crate::stremio_app::enhanced::http_get(&url) {
                    Ok((status, body)) => (status, body),
                    Err(err) => (500, err),
                };
                let payload_json =
                    serde_json::to_string(&payload).unwrap_or_else(|_| "\"\"".to_string());
                let script = format!(
                    "window.__receiveHttpResponse && window.__receiveHttpResponse({id:?}, {status}, {payload_json});"
                );
                proxy.send_event(UserEvent::ExecuteScript(script)).ok();
            });
        }
        EnhancedAction::InstallMod {
            mod_type,
            file_name,
            content,
        } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            if let Err(e) = mgr.install_mod(&mod_type, &file_name, &content) {
                eprintln!("Failed to install mod {file_name}: {e}");
            }
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::DeleteMod {
            mod_type,
            file_name,
        } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            if let Err(e) = mgr.delete_mod(&mod_type, &file_name) {
                eprintln!("Failed to delete mod {file_name}: {e}");
            }
            let css = mgr.active_theme().map(|t| t.content.clone());
            push_theme_css(css.as_deref(), &ctx.proxy);
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::PrepareServerUpdate { version } => {
            ctx.proxy.send_event(UserEvent::StopServer).ok();
            if let Err(e) = ctx.enhanced.lock().unwrap().prepare_server_update(&version) {
                eprintln!("Failed to prepare server update: {e}");
            }
        }
        EnhancedAction::SkipServerVersion { version } => {
            if let Err(e) = ctx.enhanced.lock().unwrap().skip_server_version(&version) {
                eprintln!("Failed to skip server version: {e}");
            }
        }
        EnhancedAction::SkipClientVersion { version } => {
            if let Err(e) = ctx.enhanced.lock().unwrap().skip_client_version(&version) {
                eprintln!("Failed to skip client version: {e}");
            }
        }
        EnhancedAction::DownloadFfmpeg { id } => {
            let proxy = ctx.proxy.clone();
            thread::spawn(move || {
                let success = stremio_server::download_and_extract_ffmpeg().is_ok();
                let script = format!(
                    "window.__receiveFfmpegResult && window.__receiveFfmpegResult({id:?}, {success});"
                );
                proxy.send_event(UserEvent::ExecuteScript(script)).ok();
            });
        }
        EnhancedAction::RequestThumbnail { time, max_width } => {
            let _ = ctx.thumbnail_tx.send(ThumbnailCmd::Request {
                time_sec: time,
                max_width: max_width.unwrap_or(DEFAULT_THUMB_MAX_WIDTH),
            });
        }
        EnhancedAction::SetThumbnailPreview { enabled } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            mgr.set_thumbnail_preview(enabled);
            let _ = ctx.thumbnail_tx.send(ThumbnailCmd::SetEnabled(enabled));
            if enabled {
                if let Some(url) = ctx.active_stream_url.lock().unwrap().clone() {
                    let _ = ctx.thumbnail_tx.send(ThumbnailCmd::SetSource(Some(url)));
                }
            }
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::SetThumbnailPrecache { enabled } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            mgr.set_thumbnail_precache(enabled);
            let _ = ctx.thumbnail_tx.send(ThumbnailCmd::SetPrecache(enabled));
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::SetThumbnailPreviewSize { size } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            mgr.set_thumbnail_preview_size(size);
            let _ = ctx.thumbnail_tx.send(ThumbnailCmd::SetPreviewSize(size));
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::SetDiscordRpc { enabled } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            mgr.set_discord_rpc(enabled);
            if !enabled {
                if let Err(e) = ctx.discord_rpc.clear_activity() {
                    eprintln!("Discord clear activity error: {e}");
                }
                if let Err(e) = ctx.discord_rpc.disconnect() {
                    eprintln!("Discord disconnect error: {e}");
                }
                ctx.web_out_tx.send(RPCResponse::discord_status(false)).ok();
            } else if let Err(e) = ctx.discord_rpc.connect() {
                eprintln!("Discord connect error: {e}");
            }
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::ExportSettings {
            id,
            plugin_settings,
        } => {
            let export_res = ctx
                .enhanced
                .lock()
                .unwrap()
                .build_export_json(plugin_settings.as_ref());
            let proxy = ctx.proxy.clone();
            thread::spawn(move || {
                let payload = match export_res {
                    Ok(json_str) => {
                        let script = r#"POSIX path of (choose file name with prompt "Export Stremio Enhanced Settings" default name "stremio-enhanced-settings.json")"#;
                        match Command::new("osascript").args(["-e", script]).output() {
                            Ok(o) if o.status.success() => {
                                let raw_path = String::from_utf8_lossy(&o.stdout).trim().to_string();
                                if raw_path.is_empty() {
                                    serde_json::json!({ "ok": false, "cancelled": true })
                                } else {
                                    match fs::write(&raw_path, json_str) {
                                        Ok(()) => serde_json::json!({ "ok": true, "path": raw_path }),
                                        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                                    }
                                }
                            }
                            _ => serde_json::json!({ "ok": false, "cancelled": true }),
                        }
                    }
                    Err(e) => serde_json::json!({ "ok": false, "error": e }),
                };
                if let (Ok(id_json), Ok(payload_json)) =
                    (serde_json::to_string(&id), serde_json::to_string(&payload))
                {
                    let js = format!(
                        "window.__receiveExportSettingsResult && window.__receiveExportSettingsResult({id_json}, {payload_json});"
                    );
                    proxy.send_event(UserEvent::ExecuteScript(js)).ok();
                }
            });
        }
        EnhancedAction::ImportSettings { id } => {
            let enhanced = ctx.enhanced.clone();
            let proxy = ctx.proxy.clone();
            let mpv_opt = ctx.player_mpv.clone();
            let thumb_tx = ctx.thumbnail_tx.clone();
            let active_url = ctx.active_stream_url.clone();
            let discord = ctx.discord_rpc.clone();
            let web_out = ctx.web_out_tx.clone();
            thread::spawn(move || {
                let script = r#"POSIX path of (choose file of type {"public.json", "json"} with prompt "Import Stremio Enhanced Settings")"#;
                let payload = match Command::new("osascript").args(["-e", script]).output() {
                    Ok(o) if o.status.success() => {
                        let raw_path = String::from_utf8_lossy(&o.stdout).trim().to_string();
                        if raw_path.is_empty() {
                            serde_json::json!({ "ok": false, "cancelled": true })
                        } else {
                            match fs::read_to_string(&raw_path) {
                                Ok(raw_json) => {
                                    let mut mgr = enhanced.lock().unwrap();
                                    match mgr.import_settings_json(&raw_json) {
                                        Ok(plugin_settings) => {
                                            let css =
                                                mgr.active_theme().map(|t| t.content.clone());
                                            push_theme_css(css.as_deref(), &proxy);
                                            push_enhanced_data(&mgr, &proxy);

                                            let thumb_enabled = mgr.settings.thumbnail_preview;
                                            let thumb_precache = mgr.settings.thumbnail_precache;
                                            let thumb_size = mgr.settings.thumbnail_preview_size;
                                            let discord_enabled = mgr.settings.discord_rpc;
                                            let shader_paths = if mgr.settings.shader_preset != "off" {
                                                shaders::resolve_preset_paths(
                                                    &mgr.shaders_dir,
                                                    &mgr.settings.shader_preset,
                                                )
                                            } else {
                                                Vec::new()
                                            };
                                            drop(mgr);

                                            if let Some(ref mpv) = mpv_opt {
                                                set_glsl_shaders(mpv, &shader_paths);
                                            }
                                            let _ =
                                                thumb_tx.send(ThumbnailCmd::SetPreviewSize(thumb_size));
                                            let _ =
                                                thumb_tx.send(ThumbnailCmd::SetPrecache(thumb_precache));
                                            let _ =
                                                thumb_tx.send(ThumbnailCmd::SetEnabled(thumb_enabled));
                                            if thumb_enabled {
                                                if let Some(url) = active_url.lock().unwrap().clone() {
                                                    let _ = thumb_tx.send(ThumbnailCmd::SetSource(Some(url)));
                                                }
                                            }
                                            if !discord_enabled {
                                                let _ = discord.clear_activity();
                                                let _ = discord.disconnect();
                                                web_out.send(RPCResponse::discord_status(false)).ok();
                                            } else {
                                                let _ = discord.connect();
                                            }

                                            serde_json::json!({
                                                "ok": true,
                                                "pluginSettings": plugin_settings,
                                            })
                                        }
                                        Err(e) => serde_json::json!({ "ok": false, "error": e }),
                                    }
                                }
                                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                            }
                        }
                    }
                    _ => serde_json::json!({ "ok": false, "cancelled": true }),
                };
                if let (Ok(id_json), Ok(payload_json)) =
                    (serde_json::to_string(&id), serde_json::to_string(&payload))
                {
                    let js = format!(
                        "window.__receiveImportSettingsResult && window.__receiveImportSettingsResult({id_json}, {payload_json});"
                    );
                    proxy.send_event(UserEvent::ExecuteScript(js)).ok();
                }
            });
        }
        EnhancedAction::OpenShadersFolder => {
            ctx.enhanced.lock().unwrap().open_shaders_folder();
        }
        EnhancedAction::SetShaderPreset { id, preset } => {
            let shaders_dir = ctx.enhanced.lock().unwrap().shaders_dir.clone();
            let preset_def = shaders::find_preset(&preset);
            let is_off_or_installed = preset == "off"
                || preset_def.is_some_and(|def| shaders::is_preset_installed(&shaders_dir, def));

            if is_off_or_installed {
                let paths = shaders::resolve_preset_paths(&shaders_dir, &preset);
                if let Err(err) = mpv_aux_tx.try_send(MpvAuxRequest::ApplyInstalledShaders {
                    id: id.clone(),
                    preset: preset.clone(),
                    paths,
                }) {
                    eprintln!("[Shaders] Failed to queue shader preset {preset}: {err}");
                    let id_json = serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".to_string());
                    let preset_json =
                        serde_json::to_string(&preset).unwrap_or_else(|_| "\"off\"".to_string());
                    let err_json = serde_json::to_string("Player is busy; please try again.")
                        .unwrap_or_else(|_| "\"Busy\"".to_string());
                    let js = format!(
                        "window.__receiveShaderPresetResult && window.__receiveShaderPresetResult({id_json}, false, {preset_json}, {err_json});"
                    );
                    ctx.proxy.send_event(UserEvent::ExecuteScript(js)).ok();
                }
            } else {
                let proxy = ctx.proxy.clone();
                let mpv = ctx.player_mpv.clone();
                let enhanced = ctx.enhanced.clone();
                thread::spawn(move || {
                    let result = shaders::ensure_preset_downloaded(&shaders_dir, &preset);
                    let id_json = serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".to_string());
                    let preset_json =
                        serde_json::to_string(&preset).unwrap_or_else(|_| "\"off\"".to_string());

                    match result {
                        Ok(paths) => {
                            if let Some(ref mpv) = mpv {
                                set_glsl_shaders(mpv, &paths);
                            }
                            let mut mgr = enhanced.lock().unwrap();
                            mgr.set_shader_preset(&preset);
                            let js = format!(
                                "window.__receiveShaderPresetResult && window.__receiveShaderPresetResult({id_json}, true, {preset_json}, null);"
                            );
                            proxy.send_event(UserEvent::ExecuteScript(js)).ok();
                            push_enhanced_data(&mgr, &proxy);
                        }
                        Err(err) => {
                            eprintln!("[Shaders] Failed to apply preset {preset}: {err}");
                            let err_json = serde_json::to_string(&err)
                                .unwrap_or_else(|_| "\"Error\"".to_string());
                            let js = format!(
                                "window.__receiveShaderPresetResult && window.__receiveShaderPresetResult({id_json}, false, {preset_json}, {err_json});"
                            );
                            proxy.send_event(UserEvent::ExecuteScript(js)).ok();
                        }
                    }
                });
            }
        }
        EnhancedAction::GetPlaybackStats { id } => {
            let _ = mpv_aux_tx.try_send(MpvAuxRequest::GetPlaybackStats { id });
        }
        EnhancedAction::GetChapters => {
            let _ = mpv_aux_tx.try_send(MpvAuxRequest::GetChapters);
        }
        EnhancedAction::SetChapterMarkers { enabled } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            mgr.set_chapter_markers(enabled);
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::SetMpvConfigLocation { path } => {
            let mut mgr = ctx.enhanced.lock().unwrap();
            mgr.set_mpv_config_location(&path);
            push_enhanced_data(&mgr, &ctx.proxy);
        }
        EnhancedAction::BrowseMpvConfigFile => {
            let enhanced = ctx.enhanced.clone();
            let proxy = ctx.proxy.clone();
            thread::spawn(move || {
                let script = r#"POSIX path of (choose file with prompt "Choose MPV Configuration File")"#;
                if let Ok(o) = Command::new("osascript").args(["-e", script]).output() {
                    if o.status.success() {
                        let raw_path = String::from_utf8_lossy(&o.stdout).trim().to_string();
                        if !raw_path.is_empty() {
                            let mut mgr = enhanced.lock().unwrap();
                            mgr.set_mpv_config_location(&raw_path);
                            push_enhanced_data(&mgr, &proxy);
                        }
                    }
                }
            });
        }
        EnhancedAction::ToggleDevtools => {
            ctx.proxy.send_event(UserEvent::ToggleDevtools).ok();
        }
        EnhancedAction::ReloadWebview { bypass_cache } => {
            ctx.proxy
                .send_event(UserEvent::ReloadWebview { bypass_cache })
                .ok();
        }
    }
}

fn handle_rpc_request(msg: RPCRequest, ctx: &IpcContext) {
    let local_server = ctx.local_server_url.lock().unwrap().clone();
    match msg.get_method() {
        None if msg.is_handshake() => {
            ctx.web_out_tx
                .send(RPCResponse::get_handshake(local_server.as_deref()))
                .ok();
        }
        Some("app-ready") => {
            println!("[macOS Shell] Web UI reported app-ready.");
            let is_fs =
                crate::stremio_app::stremio_player::macos_gl::is_window_fullscreen_cached();
            let visibility = if is_fs { 3 } else { 1 };
            ctx.web_out_tx
                .send(RPCResponse::visibility_change(true, visibility, is_fs))
                .ok();
            ctx.open_sender.send(OpenRequest::Ready).ok();
        }
        Some("pick-cache-directory") => {
            let Some(request) = msg.get_params().and_then(|params| {
                serde_json::from_value::<CacheDirectoryRequest>(params.clone()).ok()
            }) else {
                return;
            };
            if local_server.as_deref() != Some(request.server_url.as_str()) {
                ctx.web_out_tx
                    .send(RPCResponse::cache_directory_selected(
                        request.request_id,
                        Err(
                            "The folder picker is only available for the shell's local server"
                                .to_owned(),
                        ),
                    ))
                    .ok();
                return;
            }
            pick_cache_directory(request, ctx.web_out_tx.clone());
        }
        Some("win-set-interface-scale") => {
            if let Some(scale) = msg
                .get_params()
                .and_then(|params| params.get("scale"))
                .and_then(|value| value.as_u64())
                .filter(|scale| (75..=175).contains(scale))
            {
                ctx.proxy
                    .send_event(UserEvent::SetInterfaceScale(scale))
                    .ok();
            }
        }
        Some("win-set-visibility") => {
            if let Some(fullscreen) = msg
                .get_params()
                .and_then(|params| params.get("fullscreen"))
                .and_then(|v| v.as_bool())
            {
                ctx.proxy
                    .send_event(UserEvent::SetFullscreen(fullscreen))
                    .ok();
            }
        }
        Some("win-focus") => {
            ctx.proxy.send_event(UserEvent::FocusWindow).ok();
        }
        Some("screensaver-toggle") => {
            if let Some(disabled) = msg
                .get_params()
                .and_then(|params| params.get("disabled"))
                .and_then(|v| v.as_bool())
            {
                crate::stremio_app::stremio_player::macos_gl::set_webui_sleep_inhibited(disabled);
            }
        }
        Some("set-window-mode") => {
            if let Some(mode) = msg.get_params().and_then(|v| v.as_str()) {
                crate::stremio_app::stremio_player::macos_gl::set_webui_sleep_inhibited(
                    mode == "player",
                );
            }
        }
        Some("quit") => {
            ctx.proxy.send_event(UserEvent::Quit).ok();
        }
        Some("open-external") => {
            if let Some(url) = msg
                .get_params()
                .and_then(|v| v.as_str())
                .and_then(crate::stremio_app::constants::safe_url)
            {
                if let Err(e) = open::that(&url) {
                    eprintln!("[macOS Shell] Failed to open external URL {url}: {e}");
                }
            }
        }
        Some("play-external") => {
            if let Some(arg) = msg.get_params().and_then(|v| v.as_str()) {
                let _ = crate::stremio_app::external_player::play(arg);
            }
        }
        Some("discord-connect") => {
            if !ctx.enhanced.lock().unwrap().settings.discord_rpc {
                return;
            }
            if let Err(e) = ctx.discord_rpc.connect() {
                eprintln!("Discord connect error: {e}");
                ctx.web_out_tx.send(RPCResponse::discord_status(false)).ok();
            }
        }
        Some("discord-disconnect") => {
            let _ = ctx.discord_rpc.disconnect();
            ctx.web_out_tx.send(RPCResponse::discord_status(false)).ok();
        }
        Some("discord-set-activity") => {
            if !ctx.enhanced.lock().unwrap().settings.discord_rpc {
                return;
            }
            if let Some(params) = msg.get_params() {
                let state = params.get("state").and_then(|v| v.as_str()).unwrap_or("");
                let details = params.get("details").and_then(|v| v.as_str()).unwrap_or("");
                let image = params.get("image").and_then(|v| v.as_str());
                let start_ts = params.get("startTimestamp").and_then(|v| v.as_i64());
                let end_ts = params.get("endTimestamp").and_then(|v| v.as_i64());
                let _ = ctx
                    .discord_rpc
                    .set_activity(state, details, image, start_ts, end_ts);
            }
        }
        Some("discord-clear-activity") => {
            let _ = ctx.discord_rpc.clear_activity();
        }
        Some(player_cmd) if player_cmd.starts_with("mpv-") => {
            if let Some(args) = msg.args {
                if let Ok(resp_json) = serde_json::to_string(&args) {
                    if let Ok(InMsg(InMsgFn::MpvCommand, InMsgArgs::Cmd(cmd))) =
                        serde_json::from_str::<InMsg>(&resp_json)
                    {
                        match &cmd {
                            CmdVal::Loadfile(url) | CmdVal::LoadfileAt(url, _) => {
                                *ctx.active_stream_url.lock().unwrap() = Some(url.clone());
                                let _ = ctx.thumbnail_tx.send(ThumbnailCmd::SetSource(None));
                            }
                            CmdVal::Stop => {
                                *ctx.active_stream_url.lock().unwrap() = None;
                                let _ = ctx.thumbnail_tx.send(ThumbnailCmd::SetSource(None));
                            }
                            _ => {}
                        }
                    }
                    ctx.player_tx.send(resp_json).ok();
                }
            }
        }
        _ => {}
    }
}

fn pick_cache_directory(request: CacheDirectoryRequest, out_tx: flume::Sender<String>) {
    thread::spawn(move || {
        let script = match request
            .directory
            .filter(|d| Path::new(d).is_dir())
        {
            Some(dir) => format!(
                "POSIX path of (choose folder with prompt \"Select Stremio Cache Folder\" default location (POSIX file {:?}))",
                dir
            ),
            None => "POSIX path of (choose folder with prompt \"Select Stremio Cache Folder\")"
                .to_string(),
        };
        let res = match Command::new("osascript").args(["-e", &script]).output() {
            Ok(o) if o.status.success() => {
                let path = String::from_utf8_lossy(&o.stdout).trim().to_string();
                Ok((!path.is_empty()).then_some(path))
            }
            _ => Ok(None),
        };
        out_tx
            .send(RPCResponse::cache_directory_selected(
                request.request_id,
                res,
            ))
            .ok();
    });
}
