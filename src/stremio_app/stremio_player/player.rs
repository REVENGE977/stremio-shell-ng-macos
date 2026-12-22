use std::{
    ffi::{c_void, CStr, CString},
    os::raw::{c_char, c_int},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use flume::{Receiver, Sender};
use libmpv2::{events::PropertyData, mpv_end_file_reason, Format, Mpv, SetData};
use serde::{Deserialize, Serialize};
use url::Url;

const REMOTE_STREAM_LAVF_OPTS: &str = "reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_on_http_error=%23%408,429,500,502,503,504,reconnect_delay_max=10";
const LOCAL_STREAM_LAVF_OPTS: &str =
    "reconnect=1,reconnect_on_network_error=1,reconnect_delay_max=5";

pub(crate) fn stream_lavf_options_for_url(url: &str) -> &'static str {
    let trimmed = url.trim();
    let Ok(parsed) = Url::parse(trimmed) else {
        return "";
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return "";
    }

    let path_lower = parsed.path().to_ascii_lowercase();
    let query_lower = parsed.query().unwrap_or("").to_ascii_lowercase();
    let is_playlist_or_hls = path_lower.ends_with(".m3u8")
        || path_lower.ends_with(".m3u")
        || path_lower.ends_with(".pls")
        || path_lower.contains("/hls/")
        || path_lower.contains("/hlsv2/")
        || query_lower.contains(".m3u8");
    if is_playlist_or_hls {
        return "";
    }

    let host = parsed.host_str().unwrap_or("");
    if matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1") {
        LOCAL_STREAM_LAVF_OPTS
    } else {
        REMOTE_STREAM_LAVF_OPTS
    }
}

use crate::stremio_app::{
    ipc,
    stremio_player::{
        communication::StrProp,
        macos_gl,
        subtitle_worker::{create_subtitle_thread, SubtitleCommand, SubtitleWorkerRequest},
        video_ready::{send_video_ready, SharedVideoReadyState, VideoReadyState},
        CmdVal, InMsg, InMsgArgs, InMsgFn, PlayerEnded, PlayerEvent, PlayerProprChange,
        PlayerResponse, PropKey, PropVal,
    },
    RPCResponse,
};

struct ObserveProperty {
    name: String,
    format: Format,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DisplayOutputMode {
    Auto,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct DisplayOutputState {
    mode: DisplayOutputMode,
}

#[derive(Default)]
pub struct Player {
    pub channel: ipc::Channel,
    pub mpv: Option<Arc<Mpv>>,
}

impl Player {
    pub fn init(&mut self, window_handle: i64) {
        let (in_msg_sender, in_msg_receiver) = flume::unbounded();
        let (rpc_response_sender, rpc_response_receiver) = flume::unbounded();
        let (observe_property_sender, observe_property_receiver) = flume::unbounded();
        self.channel = ipc::Channel::new(Some((in_msg_sender, rpc_response_receiver)));
        let video_ready_state = Arc::new(Mutex::new(VideoReadyState::default()));

        let mpv = Arc::new(create_mpv(window_handle));
        self.mpv = Some(Arc::clone(&mpv));
        if let Err(error) = mpv.disable_all_events() {
            eprintln!("mpv: failed to disable primary handle events: {error:?}");
        }
        let mpv_event_client = Arc::new(
            mpv.create_client(None)
                .expect("cannot create MPV event client"),
        );
        let _event_thread = create_event_thread(
            Arc::clone(&mpv_event_client),
            observe_property_receiver,
            rpc_response_sender.clone(),
            Arc::clone(&video_ready_state),
        );
        let gpu_video_processing = Arc::new(AtomicBool::new(false));
        let _display_thread = create_display_output_thread(
            Arc::clone(&mpv),
            window_handle as isize,
            Arc::clone(&gpu_video_processing),
        );
        let _message_thread = create_message_thread(
            mpv,
            mpv_event_client,
            window_handle as isize,
            gpu_video_processing,
            observe_property_sender,
            in_msg_receiver,
            rpc_response_sender,
            video_ready_state,
        );
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        macos_gl::detach_mpv_handle();
    }
}

fn create_mpv(window_handle: i64) -> Mpv {
    // libmpv requires LC_NUMERIC="C" (matching Qt/stremio-shell) so decimal parsing
    // never breaks on non-English macOS system locales.
    unsafe {
        libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr());
    }

    // Initialize the shared CGLContext on the main thread first so we know
    // whether we are running on a hardware GPU or Apple's Software Renderer
    // before setting libmpv decoder and shader options.
    macos_gl::ensure_cgl_context();
    let is_software_gl = macos_gl::is_software_renderer();

    let mpv = Mpv::with_initializer(|initializer| {
        macro_rules! set_opt {
            ($name:literal, $value:expr) => {
                if let Err(error) = initializer.set_property($name, $value) {
                    eprintln!("mpv: cannot set {}={:?}: {error:?}", $name, $value);
                }
            };
        }

        set_opt!("title", crate::stremio_app::constants::APP_NAME);
        set_opt!("audio-client-name", crate::stremio_app::constants::APP_NAME);
        set_opt!("terminal", "yes");
        #[cfg(debug_assertions)]
        set_opt!("msg-level", "all=warn,cplayer=info");
        #[cfg(not(debug_assertions))]
        set_opt!("msg-level", "all=no");
        set_opt!("quiet", "yes");

        // Embedded CoreAnimation OpenGL render loop (`vo=libmpv`).
        set_opt!("vo", "libmpv");
        set_opt!(
            "gpu-hwdec-interop",
            if is_software_gl { "no" } else { "auto" }
        );
        set_opt!("audio-fallback-to-null", "yes");
        set_opt!("video-timing-offset", "0");
        set_opt!("video-sync", "audio");
        set_opt!("hr-seek-framedrop", "yes");

        // Network & demuxer streaming resilience (overridden per URL before `loadfile`
        // so HLS playlists never receive `reconnect_streamed=1` and EngineFS isn't killed early).
        set_opt!("stream-lavf-o", REMOTE_STREAM_LAVF_OPTS);
        set_opt!("cache", "yes");
        set_opt!("cache-pause", "yes");
        set_opt!("cache-pause-initial", "no");
        set_opt!("cache-pause-wait", "1");
        set_opt!(
            "demuxer-max-bytes",
            if is_software_gl {
                "157286400"
            } else {
                "209715200"
            }
        );
        set_opt!("demuxer-max-back-bytes", "52428800");
        set_opt!("demuxer-readahead-secs", "20");
        set_opt!("network-timeout", "60");
        set_opt!("hls-bitrate", "max");

        let mut options: Vec<(&str, &str)> = Vec::new();
        if is_software_gl {
            // macOS VM without GPU acceleration:
            // Avoid VideoToolbox IOSurface probing and OpenGL direct-rendering PBOs,
            // and keep shaders minimal so software OpenGL does not freeze the main thread.
            set_opt!("hwdec", "no");
            options.extend([
                ("vd-lavc-dr", "no"),
                ("profile", "fast"),
                ("scale", "bilinear"),
                ("cscale", "bilinear"),
                ("dscale", "bilinear"),
                ("deband", "no"),
                ("dither", "no"),
                ("correct-downscaling", "no"),
                ("linear-downscaling", "no"),
                ("sigmoid-upscaling", "no"),
                ("hdr-compute-peak", "no"),
                ("vd-lavc-threads", "0"),
            ]);
        } else {
            // Hardware macOS GPU (Apple Silicon / Intel / AMD):
            // `auto-safe` selects zero-copy VideoToolbox (`CVPixelBuffer` -> `IOSurface`
            // -> `CGLTexImageIOSurface2D`) for hardware-supported streams and falls back
            // to multi-threaded direct-rendered CPU decoding for unsupported profiles (e.g. AV1 on M1/M2).
            set_opt!("hwdec", "auto-safe");
            set_opt!("hwdec-codecs", "all");
            options.extend([
                ("vd-lavc-dr", "auto"),
                ("vd-lavc-threads", "0"),
                ("profile", "fast"),
                ("scale", "bilinear"),
                ("cscale", "bilinear"),
                ("dscale", "bilinear"),
                ("deband", "no"),
                // macOS OpenGL 3.2/4.1 lacks GL 4.3 compute shaders; disable compute peak
                // detection and match the 8-bit CAOpenGLLayer framebuffer for smooth HDR->SDR.
                ("hdr-compute-peak", "no"),
                ("tone-mapping", "bt.2390"),
                ("dither-depth", "8"),
                ("temporal-dither", "no"),
            ]);
        }

        for (name, value) in options {
            if let Err(error) = initializer.set_property(name, value) {
                eprintln!("mpv: cannot set {name}={value}: {error:?}");
            }
        }
        if let Some(config_path) = crate::stremio_app::enhanced::load_mpv_config_location() {
            if config_path.is_file() {
                let path_str = config_path.to_string_lossy().into_owned();
                if let Err(error) = initializer.set_property("include", path_str.as_str()) {
                    eprintln!("mpv: failed to load custom config '{path_str}': {error:?}");
                } else {
                    println!("mpv: loaded custom config '{path_str}'");
                }
                // Keep embedded CoreAnimation OpenGL render output intact even if mpv.conf sets vo.
                set_opt!("vo", "libmpv");
            } else {
                eprintln!(
                    "mpv: custom config file not found: '{}'",
                    config_path.display()
                );
            }
        }
        Ok(())
    })
    .expect("cannot build MPV");

    macos_gl::attach_mpv_handle(mpv.ctx.as_ptr(), window_handle);

    mpv
}

fn create_display_output_thread(
    mpv: Arc<Mpv>,
    window_handle: isize,
    gpu_video_processing: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut last_state = None;

        loop {
            let state = current_display_output_state(&mpv, window_handle);
            let gpu = gpu_video_processing.load(Ordering::Relaxed);
            if last_state != Some((state, gpu)) {
                apply_display_output_mode(&mpv, state, gpu);
                last_state = Some((state, gpu));
            }
            thread::sleep(Duration::from_millis(500));
        }
    })
}

fn apply_display_output_mode(mpv: &Mpv, _state: DisplayOutputState, gpu_video_processing: bool) {
    if macos_gl::is_software_renderer() {
        return;
    }

    let options: [(&str, &str); 3] = if gpu_video_processing {
        [
            ("scale", "spline36"),
            ("cscale", "spline36"),
            ("deband", "yes"),
        ]
    } else {
        [
            ("scale", "bilinear"),
            ("cscale", "bilinear"),
            ("deband", "no"),
        ]
    };

    for (name, value) in options {
        if let Err(error) = mpv.set_property(name, value) {
            eprintln!("mpv: cannot set {name}={value}: {error:?}");
        }
    }
}

unsafe fn mpv_error_message(code: c_int) -> String {
    let ptr = libmpv2_sys::mpv_error_string(code);
    if ptr.is_null() {
        return format!("MPV error ({code})");
    }
    CStr::from_ptr(ptr).to_string_lossy().into_owned()
}

unsafe fn extract_playlist_entry_id(data: *mut c_void) -> Option<i64> {
    if data.is_null() {
        return None;
    }
    let cmd = &*(data as *const libmpv2_sys::mpv_event_command);
    if cmd.result.format != libmpv2_sys::mpv_format_MPV_FORMAT_NODE_MAP
        || cmd.result.u.list.is_null()
    {
        return None;
    }
    let list = &*cmd.result.u.list;
    if list.num <= 0 || list.keys.is_null() || list.values.is_null() {
        return None;
    }
    for i in 0..(list.num as usize) {
        let key_ptr = *list.keys.add(i);
        if key_ptr.is_null() {
            continue;
        }
        if CStr::from_ptr(key_ptr).to_bytes() == b"playlist_entry_id" {
            let value = &*list.values.add(i);
            if value.format == libmpv2_sys::mpv_format_MPV_FORMAT_INT64 {
                return Some(value.u.int64);
            }
        }
    }
    None
}

unsafe fn raw_property_data<'a>(
    format: libmpv2_sys::mpv_format,
    data: *mut c_void,
) -> Option<PropertyData<'a>> {
    if data.is_null() {
        return None;
    }
    match format {
        libmpv2_sys::mpv_format_MPV_FORMAT_FLAG => {
            Some(PropertyData::Flag(*(data as *const c_int) != 0))
        }
        libmpv2_sys::mpv_format_MPV_FORMAT_INT64 => {
            Some(PropertyData::Int64(*(data as *const i64)))
        }
        libmpv2_sys::mpv_format_MPV_FORMAT_DOUBLE => {
            Some(PropertyData::Double(*(data as *const f64)))
        }
        libmpv2_sys::mpv_format_MPV_FORMAT_STRING => {
            let char_ptr = *(data as *const *const c_char);
            if char_ptr.is_null() {
                return None;
            }
            CStr::from_ptr(char_ptr)
                .to_str()
                .ok()
                .map(PropertyData::Str)
        }
        libmpv2_sys::mpv_format_MPV_FORMAT_OSD_STRING => {
            let char_ptr = *(data as *const *const c_char);
            if char_ptr.is_null() {
                return None;
            }
            CStr::from_ptr(char_ptr)
                .to_str()
                .ok()
                .map(PropertyData::OsdStr)
        }
        _ => None,
    }
}

fn create_event_thread(
    mpv_event_client: Arc<Mpv>,
    observe_property_receiver: Receiver<ObserveProperty>,
    rpc_response_sender: Sender<String>,
    video_ready_state: SharedVideoReadyState,
) -> JoinHandle<()> {
    thread::spawn(move || {
        if let Err(error) = mpv_event_client.disable_deprecated_events() {
            eprintln!("mpv: failed to disable deprecated events: {error:?}");
        }

        let mut last_paused = false;

        loop {
            for ObserveProperty { name, format } in observe_property_receiver.drain() {
                if let Err(error) = mpv_event_client.observe_property(&name, format, 0) {
                    eprintln!("mpv: failed to observe property '{name}': {error:?}");
                }
            }

            let raw_event =
                unsafe { *libmpv2_sys::mpv_wait_event(mpv_event_client.ctx.as_ptr(), 0.1) };

            let player_response = match raw_event.event_id {
                libmpv2_sys::mpv_event_id_MPV_EVENT_NONE => continue,
                libmpv2_sys::mpv_event_id_MPV_EVENT_SHUTDOWN => {
                    macos_gl::set_playback_sleep_inhibited(false);
                    macos_gl::set_layer_visible(false);
                    break;
                }
                libmpv2_sys::mpv_event_id_MPV_EVENT_COMMAND_REPLY => {
                    if raw_event.reply_userdata == 0 {
                        continue;
                    }
                    let succeeded = raw_event.error >= 0;
                    let entry_id = if succeeded {
                        unsafe { extract_playlist_entry_id(raw_event.data) }
                    } else {
                        None
                    };
                    let report_error = video_ready_state
                        .lock()
                        .expect("cannot lock video readiness state")
                        .command_replied(raw_event.reply_userdata, entry_id, succeeded);
                    if !report_error {
                        continue;
                    }
                    let err_msg = unsafe { mpv_error_message(raw_event.error) };
                    eprintln!("[MPV] loadfile command failed: {err_msg}");
                    macos_gl::set_playback_sleep_inhibited(false);
                    macos_gl::set_layer_visible(false);
                    PlayerResponse(
                        "mpv-event-ended",
                        PlayerEvent::End(PlayerEnded::from_end_reason_with_error(
                            mpv_end_file_reason::Error,
                            Some(err_msg),
                        )),
                    )
                }
                libmpv2_sys::mpv_event_id_MPV_EVENT_START_FILE => {
                    let entry_id = if !raw_event.data.is_null() {
                        let start_file = unsafe {
                            &*(raw_event.data as *const libmpv2_sys::mpv_event_start_file)
                        };
                        Some(start_file.playlist_entry_id)
                    } else {
                        None
                    };
                    macos_gl::set_layer_visible(true);
                    video_ready_state
                        .lock()
                        .expect("cannot lock video readiness state")
                        .start_file(entry_id);
                    continue;
                }
                libmpv2_sys::mpv_event_id_MPV_EVENT_FILE_LOADED => {
                    video_ready_state
                        .lock()
                        .expect("cannot lock video readiness state")
                        .file_loaded();
                    continue;
                }
                libmpv2_sys::mpv_event_id_MPV_EVENT_PLAYBACK_RESTART => {
                    macos_gl::set_layer_visible(true);
                    macos_gl::set_playback_sleep_inhibited(!last_paused);
                    let load_id = video_ready_state
                        .lock()
                        .expect("cannot lock video readiness state")
                        .playback_restarted();
                    if let Some(load_id) = load_id {
                        send_video_ready(&rpc_response_sender, load_id, true);
                    }
                    continue;
                }
                libmpv2_sys::mpv_event_id_MPV_EVENT_END_FILE => {
                    if raw_event.data.is_null() {
                        continue;
                    }
                    let end_file =
                        unsafe { &*(raw_event.data as *const libmpv2_sys::mpv_event_end_file) };
                    let reason = end_file.reason;
                    let is_redirect = reason == mpv_end_file_reason::Redirect;
                    let is_error = reason == mpv_end_file_reason::Error;
                    let is_current = video_ready_state
                        .lock()
                        .expect("cannot lock video readiness state")
                        .end_file(
                            is_redirect,
                            Some(end_file.playlist_entry_id),
                            end_file.playlist_insert_id,
                            end_file.playlist_insert_num_entries,
                        );
                    if !is_redirect && is_current {
                        macos_gl::set_playback_sleep_inhibited(false);
                        macos_gl::set_layer_visible(false);
                    }
                    if is_error {
                        let err_msg = unsafe { mpv_error_message(end_file.error) };
                        eprintln!(
                            "[MPV] EndFile error (entry={}, current={is_current}): {err_msg}",
                            end_file.playlist_entry_id
                        );
                        if !is_current {
                            continue;
                        }
                        PlayerResponse(
                            "mpv-event-ended",
                            PlayerEvent::End(PlayerEnded::from_end_reason_with_error(
                                reason,
                                Some(err_msg),
                            )),
                        )
                    } else {
                        PlayerResponse(
                            "mpv-event-ended",
                            PlayerEvent::End(PlayerEnded::from_end_reason(reason)),
                        )
                    }
                }
                libmpv2_sys::mpv_event_id_MPV_EVENT_PROPERTY_CHANGE => {
                    if raw_event.data.is_null() {
                        continue;
                    }
                    let prop =
                        unsafe { &*(raw_event.data as *const libmpv2_sys::mpv_event_property) };
                    if prop.format == libmpv2_sys::mpv_format_MPV_FORMAT_NONE
                        || prop.name.is_null()
                        || prop.data.is_null()
                    {
                        continue;
                    }
                    let Ok(name) = (unsafe { CStr::from_ptr(prop.name) }).to_str() else {
                        continue;
                    };
                    let Some(change) = (unsafe { raw_property_data(prop.format, prop.data) })
                    else {
                        continue;
                    };
                    if name == "pause" {
                        if let PropertyData::Flag(paused) = change {
                            last_paused = paused;
                            macos_gl::set_playback_sleep_inhibited(!paused);
                        }
                    }
                    PlayerResponse(
                        "mpv-prop-change",
                        PlayerEvent::PropChange(PlayerProprChange::from_name_value(
                            name.to_string(),
                            change,
                        )),
                    )
                }
                libmpv2_sys::mpv_event_id_MPV_EVENT_QUEUE_OVERFLOW => {
                    eprintln!("[MPV] Event queue overflowed");
                    continue;
                }
                _ => continue,
            };

            if let Err(error) =
                rpc_response_sender.send(RPCResponse::response_message(player_response.to_value()))
            {
                eprintln!("failed to send RPCResponse: {error}");
                break;
            }
        }
    })
}

fn run_mpv_command_async(
    mpv: &Mpv,
    reply_userdata: u64,
    name: &str,
    args: &[&str],
) -> Result<(), i32> {
    let mut c_strings = Vec::with_capacity(args.len() + 1);
    let Ok(cmd_cstr) = CString::new(name) else {
        return Err(-1);
    };
    c_strings.push(cmd_cstr);
    for arg in args {
        let Ok(arg_cstr) = CString::new(*arg) else {
            return Err(-1);
        };
        c_strings.push(arg_cstr);
    }
    let mut ptrs: Vec<*const c_char> = c_strings.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(std::ptr::null());

    let rc = unsafe {
        libmpv2_sys::mpv_command_async(mpv.ctx.as_ptr(), reply_userdata, ptrs.as_mut_ptr())
    };
    if rc < 0 {
        Err(rc)
    } else {
        Ok(())
    }
}

fn set_mpv_property(name: &str, value: impl SetData, mpv: &Mpv) {
    if let Err(error) = mpv.set_property(name, value) {
        eprintln!("cannot set MPV property '{name}': '{error:#}'");
    }
}

#[allow(clippy::too_many_arguments)]
fn create_message_thread(
    mpv: Arc<Mpv>,
    mpv_event_client: Arc<Mpv>,
    window_handle: isize,
    gpu_video_processing: Arc<AtomicBool>,
    observe_property_sender: Sender<ObserveProperty>,
    in_msg_receiver: Receiver<String>,
    rpc_response_sender: Sender<String>,
    video_ready_state: SharedVideoReadyState,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let subtitle_mpv = mpv
            .create_client(None)
            .expect("cannot create MPV subtitle client");
        let (subtitle_request_sender, subtitle_request_receiver) = flume::unbounded();
        let _subtitle_thread = create_subtitle_thread(subtitle_mpv, subtitle_request_receiver);

        let observe_property = |name: String, format: Format| {
            if let Err(error) = observe_property_sender.send(ObserveProperty { name, format }) {
                eprintln!("cannot send ObserveProperty: {error}");
            }
        };

        let send_command = |cmd: CmdVal| {
            let cmd = match SubtitleCommand::try_from(cmd) {
                Ok(command) => {
                    if subtitle_request_sender
                        .send(SubtitleWorkerRequest::Command(command))
                        .is_err()
                    {
                        eprintln!("mpv: subtitle worker stopped");
                    }
                    return;
                }
                Err(command) => command,
            };
            let media_transition = cmd.media_transition();
            if media_transition.is_some() {
                let (acknowledge, acknowledged) = flume::bounded(1);
                if subtitle_request_sender
                    .send(SubtitleWorkerRequest::BeginMediaChange(acknowledge))
                    .is_ok()
                {
                    let _ = acknowledged.recv_timeout(Duration::from_millis(250));
                }
            }
            if let Some(url) = cmd.loadfile_url() {
                set_mpv_property("stream-lavf-o", stream_lavf_options_for_url(url), &mpv);
            }
            let parts: Vec<String> = cmd.into();
            if let Some((name, args)) = parts.split_first() {
                let load_id = media_transition.map(|loads_file| {
                    let id = video_ready_state
                        .lock()
                        .expect("cannot lock video readiness state")
                        .begin_transition(loads_file);
                    send_video_ready(&rpc_response_sender, id, false);
                    id
                });
                let reply_userdata = match (media_transition, load_id) {
                    (Some(true), Some(id)) => id,
                    _ => 0,
                };
                let args = args.iter().map(String::as_str).collect::<Vec<_>>();
                if let Err(rc) =
                    run_mpv_command_async(&mpv_event_client, reply_userdata, name, &args)
                {
                    eprintln!(
                        "failed to execute async MPV command '{name}' (rc={rc}), falling back to sync"
                    );
                    match mpv.command(name, &args) {
                        Ok(()) => {
                            if reply_userdata != 0 {
                                video_ready_state
                                    .lock()
                                    .expect("cannot lock video readiness state")
                                    .command_replied(reply_userdata, None, true);
                            }
                        }
                        Err(error) => {
                            eprintln!("failed to execute MPV command: '{error:#}'");
                            if reply_userdata != 0 {
                                let report_error = video_ready_state
                                    .lock()
                                    .expect("cannot lock video readiness state")
                                    .command_replied(reply_userdata, None, false);
                                if report_error {
                                    let resp = PlayerResponse(
                                        "mpv-event-ended",
                                        PlayerEvent::End(PlayerEnded::from_end_reason_with_error(
                                            mpv_end_file_reason::Error,
                                            Some(error.to_string()),
                                        )),
                                    );
                                    let _ = rpc_response_sender
                                        .send(RPCResponse::response_message(resp.to_value()));
                                }
                            }
                        }
                    }
                }
            }
            if media_transition.is_some() {
                let _ = subtitle_request_sender.send(SubtitleWorkerRequest::EndMediaChange);
            }
        };

        for msg in in_msg_receiver.iter() {
            let in_msg: InMsg = match serde_json::from_str(&msg) {
                Ok(in_msg) => in_msg,
                Err(error) => {
                    eprintln!("cannot parse InMsg:{:?} {error:#}", msg);
                    continue;
                }
            };

            match in_msg {
                InMsg(InMsgFn::MpvObserveProp, InMsgArgs::ObProp(PropKey::Bool(prop))) => {
                    observe_property(prop.to_string(), Format::Flag);
                }
                InMsg(InMsgFn::MpvObserveProp, InMsgArgs::ObProp(PropKey::Int(prop))) => {
                    observe_property(prop.to_string(), Format::Int64);
                }
                InMsg(InMsgFn::MpvObserveProp, InMsgArgs::ObProp(PropKey::Fp(prop))) => {
                    observe_property(prop.to_string(), Format::Double);
                }
                InMsg(InMsgFn::MpvObserveProp, InMsgArgs::ObProp(PropKey::Str(prop))) => {
                    observe_property(prop.to_string(), Format::String);
                }
                InMsg(InMsgFn::MpvSetProp, InMsgArgs::StProp(name, PropVal::Bool(value))) => {
                    set_mpv_property(&name.to_string(), value, &mpv);
                }
                InMsg(InMsgFn::MpvSetProp, InMsgArgs::StProp(name, PropVal::Num(value))) => {
                    let prop_name = name.to_string();
                    if matches!(name, PropKey::Int(_)) && value.is_finite() && value.fract() == 0.0
                    {
                        set_mpv_property(&prop_name, value as i64, &mpv);
                    } else {
                        set_mpv_property(&prop_name, value, &mpv);
                    }
                }
                InMsg(InMsgFn::MpvSetProp, InMsgArgs::StProp(name, PropVal::Str(value))) => {
                    match name {
                        PropKey::Str(StrProp::Vo) => {
                            // Never allow the WebUI to override `vo=libmpv`, and re-assert our
                            // active shader scaling options.
                            let state = current_display_output_state(&mpv, window_handle);
                            apply_display_output_mode(
                                &mpv,
                                state,
                                gpu_video_processing.load(Ordering::Relaxed),
                            );
                        }
                        PropKey::Str(StrProp::Hwdec) => {
                            if macos_gl::is_software_renderer() {
                                // Keep hwdec disabled inside non-GPU VMs even if WebUI settings
                                // request `auto`.
                                continue;
                            }
                            let normalized = if value == "auto" {
                                "auto-safe"
                            } else {
                                value.as_str()
                            };
                            set_mpv_property("hwdec", normalized, &mpv);
                        }
                        _ => set_mpv_property(&name.to_string(), value, &mpv),
                    }
                }
                InMsg(InMsgFn::MpvSetGpuVideoProcessing, InMsgArgs::Flag(enabled)) => {
                    gpu_video_processing.store(enabled, Ordering::Relaxed);
                    let state = current_display_output_state(&mpv, window_handle);
                    apply_display_output_mode(&mpv, state, enabled);
                }
                InMsg(InMsgFn::MpvCommand, InMsgArgs::Cmd(cmd)) => {
                    send_command(cmd);
                }
                msg => {
                    eprintln!("MPV unsupported message: '{msg:?}'");
                }
            }
        }
    })
}

fn current_display_output_state(_mpv: &Mpv, _window_handle: isize) -> DisplayOutputState {
    DisplayOutputState {
        mode: DisplayOutputMode::Auto,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterInfo {
    pub title: String,
    pub time: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackStats {
    pub media_title: Option<String>,
    pub path: Option<String>,
    pub video_codec: Option<String>,
    pub video_format: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub dwidth: Option<i64>,
    pub dheight: Option<i64>,
    pub output_width: Option<i64>,
    pub output_height: Option<i64>,
    pub container_fps: Option<f64>,
    pub estimated_vf_fps: Option<f64>,
    pub display_fps: Option<f64>,
    pub hwdec_current: Option<String>,
    pub video_bitrate: Option<f64>,
    pub color_primaries: Option<String>,
    pub color_gamma: Option<String>,
    pub color_matrix: Option<String>,
    pub sig_peak: Option<f64>,
    pub pixel_format: Option<String>,
    pub audio_codec: Option<String>,
    pub audio_channels: Option<String>,
    pub audio_sample_rate: Option<i64>,
    pub audio_bitrate: Option<f64>,
    pub dropped_frames: Option<i64>,
    pub decoder_dropped_frames: Option<i64>,
    pub mistimed_frames: Option<i64>,
    pub avsync: Option<f64>,
    pub cache_duration: Option<f64>,
    pub cache_speed: Option<f64>,
    pub paused_for_cache: bool,
    pub speed: Option<f64>,
    pub volume: Option<f64>,
    pub time_pos: Option<f64>,
    pub duration: Option<f64>,
    pub active_shaders: Vec<String>,
}

const SHADER_LIST_SEP: &str = ":";

pub fn set_glsl_shaders(mpv: &Mpv, paths: &[PathBuf]) {
    if paths.is_empty() {
        if let Err(e) = mpv.command("change-list", &["glsl-shaders", "clr", ""]) {
            if let Err(e2) = mpv.set_property("glsl-shaders", String::new()) {
                eprintln!("[Shaders] Failed to clear glsl-shaders: {e}; fallback error: {e2}");
            }
        }
        macos_gl::request_redraw();
        return;
    }

    let joined = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(SHADER_LIST_SEP);

    if let Err(e) = mpv.command("change-list", &["glsl-shaders", "set", &joined]) {
        if let Err(e2) = mpv.set_property("glsl-shaders", joined) {
            eprintln!("[Shaders] Failed to set glsl-shaders: {e}; fallback error: {e2}");
        }
    }
    macos_gl::request_redraw();
}

pub fn get_chapters(mpv: &Mpv) -> Vec<ChapterInfo> {
    let Ok(raw) = mpv.get_property::<String>("chapter-list") else {
        return Vec::new();
    };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(&raw)
    else {
        return Vec::new();
    };

    let mut chapters = items
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let time = item.get("time")?.as_f64()?;
            if !time.is_finite() || time < 0.0 {
                return None;
            }
            let title = item
                .get("title")
                .and_then(|t| t.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Chapter {}", idx + 1));
            Some(ChapterInfo { title, time })
        })
        .collect::<Vec<_>>();

    chapters.sort_by(|a, b| a.time.total_cmp(&b.time));
    chapters
}

pub fn get_playback_stats(mpv: &Mpv) -> PlaybackStats {
    let get_str = |prop: &str| {
        mpv.get_property::<String>(prop)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let get_i64 = |prop: &str| mpv.get_property::<i64>(prop).ok();
    let get_f64 = |prop: &str| mpv.get_property::<f64>(prop).ok().filter(|v| v.is_finite());
    let get_bool = |prop: &str| mpv.get_property::<bool>(prop).unwrap_or(false);

    let active_shaders = match mpv.get_property::<String>("glsl-shaders") {
        Ok(raw) => parse_shader_list(&raw),
        Err(_) => Vec::new(),
    };

    PlaybackStats {
        media_title: get_str("media-title"),
        path: get_str("path"),
        video_codec: get_str("video-codec"),
        video_format: get_str("video-format"),
        width: get_i64("width"),
        height: get_i64("height"),
        dwidth: get_i64("dwidth"),
        dheight: get_i64("dheight"),
        output_width: get_i64("osd-width").filter(|&v| v > 0),
        output_height: get_i64("osd-height").filter(|&v| v > 0),
        container_fps: get_f64("container-fps"),
        estimated_vf_fps: get_f64("estimated-vf-fps"),
        display_fps: get_f64("display-fps"),
        hwdec_current: get_str("hwdec-current"),
        video_bitrate: get_f64("video-bitrate"),
        color_primaries: get_str("video-params/primaries"),
        color_gamma: get_str("video-params/gamma"),
        color_matrix: get_str("video-params/colormatrix"),
        sig_peak: get_f64("video-params/sig-peak"),
        pixel_format: get_str("video-params/pixelformat"),
        audio_codec: get_str("audio-codec-name"),
        audio_channels: get_str("audio-params/hr-channels")
            .or_else(|| get_str("audio-params/channels")),
        audio_sample_rate: get_i64("audio-params/samplerate"),
        audio_bitrate: get_f64("audio-bitrate"),
        dropped_frames: get_i64("frame-drop-count"),
        decoder_dropped_frames: get_i64("decoder-frame-drop-count"),
        mistimed_frames: get_i64("mistimed-frame-count"),
        avsync: get_f64("avsync"),
        cache_duration: get_f64("demuxer-cache-duration"),
        cache_speed: get_f64("cache-speed"),
        paused_for_cache: get_bool("paused-for-cache"),
        speed: get_f64("speed"),
        volume: get_f64("volume"),
        time_pos: get_f64("time-pos"),
        duration: get_f64("duration"),
        active_shaders,
    }
}

fn parse_shader_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let raw_paths: Vec<String> = if let Ok(serde_json::Value::Array(arr)) =
        serde_json::from_str::<serde_json::Value>(trimmed)
    {
        arr.into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    } else {
        trimmed
            .split(SHADER_LIST_SEP)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };

    raw_paths
        .into_iter()
        .filter_map(|p| {
            Path::new(&p)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .or(Some(p))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_lavf_options_disable_reconnect_streamed_for_hls_and_local_streams() {
        assert_eq!(
            stream_lavf_options_for_url("https://example.com/live/master.m3u8"),
            ""
        );
        assert_eq!(
            stream_lavf_options_for_url("http://127.0.0.1:11470/hlsv2/abc/master.m3u8"),
            ""
        );
        assert_eq!(
            stream_lavf_options_for_url("http://127.0.0.1:11470/proxy/hls/stream?token=1"),
            ""
        );
        assert_eq!(
            stream_lavf_options_for_url("http://127.0.0.1:11470/infohash/0"),
            LOCAL_STREAM_LAVF_OPTS
        );
        assert_eq!(
            stream_lavf_options_for_url("https://cdn.example.com/movie.mkv"),
            REMOTE_STREAM_LAVF_OPTS
        );
        assert_eq!(stream_lavf_options_for_url("file:///tmp/movie.mkv"), "");
        assert_eq!(stream_lavf_options_for_url("/tmp/movie.mkv"), "");
    }
}
