#![windows_subsystem = "windows"]

mod audio;
mod lyrics;
mod player;
mod state;

use serde_json::{json, Value};
use state::{load_user_config, save_user_config, AppState, SharedState};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Icon, WindowBuilder};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongW, GetWindowRect, SendMessageW, SetWindowLongW, SetWindowPos,
    SystemParametersInfoW, GWL_EXSTYLE, HTCAPTION, HWND_TOPMOST, SPI_GETWORKAREA,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_NCLBUTTONDOWN, WS_EX_LAYERED, WS_EX_TRANSPARENT,
};
use wry::WebViewBuilder;

const INDEX_HTML: &str = include_str!("../../index.html");
const ICON_BYTES: &[u8] = include_bytes!("../../icon.ico");

const PYWEBVIEW_SHIM: &str = r#"
(function() {
  const pending = new Map();
  let nextId = 1;
  window.__ezResolve = function(id, payload) {
    const entry = pending.get(id);
    if (entry) {
      pending.delete(id);
      entry.resolve(payload);
    }
  };
  const apiProxy = new Proxy({}, {
    get(_target, prop) {
      if (typeof prop !== 'string') return undefined;
      return function(...args) {
        return new Promise((resolve) => {
          const id = nextId++;
          pending.set(id, { resolve });
          window.ipc.postMessage(JSON.stringify({ id, method: prop, args }));
        });
      };
    }
  });
  window.pywebview = { api: apiProxy };
  window.addEventListener('DOMContentLoaded', () => {
    window.dispatchEvent(new Event('pywebviewready'));
  });
})();
"#;

#[derive(Debug)]
enum UserEvent {
    IpcCall {
        id: u64,
        method: String,
        args: Vec<Value>,
    },
    ResolveIpc {
        id: u64,
        result: Value,
    },
}

fn load_window_icon() -> Option<Icon> {
    let img = image::load_from_memory(ICON_BYTES).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).ok()
}

fn get_work_area() -> (i32, i32, i32, i32) {
    unsafe {
        let mut rect = RECT::default();
        if SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rect as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
        {
            return (rect.left, rect.top, rect.right, rect.bottom);
        }
    }
    (0, 0, 1920, 1040)
}

fn get_win_rect(hwnd: isize) -> (i32, i32, i32, i32) {
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(HWND(hwnd as *mut _), &mut r).is_ok() {
            return (r.left, r.top, r.right - r.left, r.bottom - r.top);
        }
    }
    (120, 120, 960, 580)
}

fn ease_out_back(x: f64) -> f64 {
    let c1 = 1.45;
    let c3 = c1 + 1.0;
    1.0 + c3 * (x - 1.0).powi(3) + c1 * (x - 1.0).powi(2)
}

fn animate_window(hwnd_raw: isize, tw: i32, th: i32, tx_opt: Option<i32>, ty_opt: Option<i32>, dur_ms: u64) {
    std::thread::spawn(move || {
        let (cx, cy, cw, ch) = get_win_rect(hwnd_raw);
        let (sl, st, sr, sb) = get_work_area();
        let tx = tx_opt.unwrap_or_else(|| (cx + cw / 2 - tw / 2).clamp(sl + 10, (sr - tw - 10).max(sl + 10)));
        let ty = ty_opt.unwrap_or_else(|| (cy + ch / 2 - th / 2).clamp(st + 10, (sb - th - 10).max(st + 10)));
        let steps = 26;
        let step_ms = (dur_ms / steps).max(6);
        let hwnd = HWND(hwnd_raw as *mut _);
        for i in 1..=steps {
            let p = i as f64 / steps as f64;
            let e = ease_out_back(p);
            let nx = (cx as f64 + (tx - cx) as f64 * e) as i32;
            let ny = (cy as f64 + (ty - cy) as f64 * e) as i32;
            let nw = ((cw as f64 + (tw - cw) as f64 * e) as i32).max(340);
            let nh = ((ch as f64 + (th - ch) as f64 * e) as i32).max(130);
            unsafe {
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, nx, ny, nw, nh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            }
            std::thread::sleep(Duration::from_millis(step_ms));
        }
        unsafe {
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, tx, ty, tw, th, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    });
}

fn set_click_through_hwnd(hwnd_raw: isize, enable: bool) {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let new_ex = if enable {
            ex | (WS_EX_LAYERED.0 as i32) | (WS_EX_TRANSPARENT.0 as i32)
        } else {
            ex & !(WS_EX_TRANSPARENT.0 as i32)
        };
        let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, new_ex);
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

fn handle_sync_ipc(
    method: &str,
    args: &[Value],
    state: &SharedState,
    hwnd_raw: isize,
    window: &tao::window::Window,
) -> Option<Value> {
    match method {
        "get_telemetry" => {
            let st = state.lock().unwrap();
            Some(json!({
                "version": st.version,
                "pos": st.base_pos,
                "dur": st.duration,
                "is_playing": st.is_playing,
                "peak": st.audio_peak,
                "fft": st.fft_bands,
                "loop": st.is_loop,
                "shuffle": st.is_shuffle,
                "audio_norm": st.audio_norm,
                "click_through": st.click_through,
                "discord_rpc": st.discord_rpc,
                "discord_connected": st.discord_connected,
                "bpm": st.bpm,
                "musical_key": st.musical_key
            }))
        }
        "get_track_details" => {
            let st = state.lock().unwrap();
            Some(json!({
                "version": st.version,
                "title": st.current_track,
                "artist": st.current_artist,
                "track_id": st.current_track_id,
                "cover": st.album_cover,
                "dominant_color": st.dominant_color,
                "lyrics": st.lyrics,
                "duration": st.duration,
                "is_loop": st.is_loop,
                "bpm": st.bpm,
                "musical_key": st.musical_key,
                "recent_songs": st.recent_songs
            }))
        }
        "get_state" => {
            let st = state.lock().unwrap();
            Some(json!({
                "version": st.version,
                "title": st.current_track,
                "artist": st.current_artist,
                "cover": st.album_cover,
                "dominant_color": st.dominant_color,
                "lyrics": st.lyrics,
                "pos": st.base_pos,
                "duration": st.duration,
                "is_playing": st.is_playing
            }))
        }
        "update_standalone_pos" => {
            let cur = args.first().and_then(|v| v.as_f64()).unwrap_or(0.0);
            let dur = args.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0);
            let playing = args.get(2).and_then(|v| v.as_bool()).unwrap_or(false);
            let mut st = state.lock().unwrap();
            st.is_standalone_active = true;
            st.base_pos = cur;
            if dur > 1.0 {
                st.duration = dur;
            }
            st.is_playing = playing;
            Some(json!(true))
        }
        "get_user_playlists" => Some(player::get_user_playlists_json()),
        "get_playlist_items" => {
            let uri = args.first().and_then(|v| v.as_str()).unwrap_or("");
            Some(player::get_playlist_items_json(uri))
        }
        "get_ui_state" => {
            let cfg = load_user_config();
            Some(cfg.get("ui_state").cloned().unwrap_or_else(|| json!({})))
        }
        "save_ui_state" => {
            if let Some(obj) = args.first() {
                let mut cfg = load_user_config();
                if let Some(map) = cfg.as_object_mut() {
                    map.insert("ui_state".to_string(), obj.clone());
                }
                save_user_config(&cfg);
            }
            Some(json!(true))
        }
        "get_spicy_api_key" => {
            let cfg = load_user_config();
            let k = cfg.get("spicy_api_key").and_then(|v| v.as_str()).unwrap_or("").trim();
            let masked = if k.len() > 8 {
                format!("{}••••{}", &k[..4], &k[k.len() - 4..])
            } else if !k.is_empty() {
                "••••".to_string()
            } else {
                String::new()
            };
            Some(json!({ "has_key": !k.is_empty(), "masked": masked }))
        }
        "set_spicy_api_key" => {
            let key = args.first().and_then(|v| v.as_str()).unwrap_or("").trim();
            let mut cfg = load_user_config();
            if let Some(map) = cfg.as_object_mut() {
                map.insert("spicy_api_key".to_string(), json!(key));
            }
            save_user_config(&cfg);
            Some(json!(true))
        }
        "toggle_audio_norm" | "toggle_audio_normalization" => {
            let mut st = state.lock().unwrap();
            st.audio_norm = !st.audio_norm;
            Some(json!(st.audio_norm))
        }
        "toggle_click_through" => {
            let mut st = state.lock().unwrap();
            let next = args.first().and_then(|v| v.as_bool()).unwrap_or(!st.click_through);
            st.click_through = next;
            set_click_through_hwnd(hwnd_raw, next);
            Some(json!(next))
        }
        "toggle_discord_rpc" => {
            let mut st = state.lock().unwrap();
            st.discord_rpc = !st.discord_rpc;
            Some(json!(st.discord_rpc))
        }
        "toggle_loop" => {
            let mut st = state.lock().unwrap();
            st.is_loop = !st.is_loop;
            Some(json!(st.is_loop))
        }
        "toggle_shuffle" => {
            let mut st = state.lock().unwrap();
            st.is_shuffle = !st.is_shuffle;
            Some(json!(st.is_shuffle))
        }
        "get_recent_songs" => Some(json!(state.lock().unwrap().recent_songs)),
        "get_playlists" => Some(player::get_user_playlists_json()),
        "start_drag" => {
            unsafe {
                let _ = ReleaseCapture();
                let _ = SendMessageW(HWND(hwnd_raw as *mut _), WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
            }
            Some(json!(true))
        }
        "move_window" => {
            let dx = args.first().and_then(|v| v.as_f64()).unwrap_or(0.0) as i32;
            let dy = args.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0) as i32;
            let (cx, cy, _, _) = get_win_rect(hwnd_raw);
            unsafe {
                let _ = SetWindowPos(HWND(hwnd_raw as *mut _), HWND_TOPMOST, cx + dx, cy + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            Some(json!(true))
        }
        "resize_window" => {
            let w = (args.first().and_then(|v| v.as_f64()).unwrap_or(960.0) as i32).max(340);
            let h = (args.get(1).and_then(|v| v.as_f64()).unwrap_or(580.0) as i32).max(130);
            unsafe {
                let _ = SetWindowPos(HWND(hwnd_raw as *mut _), HWND_TOPMOST, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            Some(json!(true))
        }
        "minimize_window" => {
            window.set_minimized(true);
            Some(json!(true))
        }
        "close_window" => {
            let (x, y, w, h) = get_win_rect(hwnd_raw);
            let mut cfg = load_user_config();
            if let Some(map) = cfg.as_object_mut() {
                map.insert("window_pos".to_string(), json!({ "x": x, "y": y, "w": w, "h": h }));
            }
            save_user_config(&cfg);
            std::process::exit(0);
        }
        "set_mode" => {
            let mode = args.first().and_then(|v| v.as_str()).unwrap_or("expanded");
            let mut st = state.lock().unwrap();
            match mode {
                "mini" => {
                    if st.current_mode != "mini" {
                        st.saved_rect = Some(get_win_rect(hwnd_raw));
                        st.current_mode = "mini".to_string();
                        let (sl, _, _, sb) = get_work_area();
                        animate_window(hwnd_raw, 360, 136, Some(sl + 24), Some(sb - 160), 300);
                    }
                    Some(json!("mini"))
                }
                "restore" => {
                    let has_lyrics = !st.lyrics.is_empty();
                    let target = if has_lyrics { "expanded" } else { "compact" };
                    st.current_mode = target.to_string();
                    let (tw, th) = if has_lyrics { (960, 580) } else { (380, 620) };
                    let (tx, ty) = if let Some((sx, sy, _, _)) = st.saved_rect {
                        let (sl, st_y, sr, sb) = get_work_area();
                        (
                            Some(sx.clamp(sl + 10, (sr - tw - 10).max(sl + 10))),
                            Some(sy.clamp(st_y + 10, (sb - th - 10).max(st_y + 10))),
                        )
                    } else {
                        (None, None)
                    };
                    animate_window(hwnd_raw, tw, th, tx, ty, 300);
                    Some(json!(target))
                }
                "compact" => {
                    if st.current_mode != "mini" {
                        st.current_mode = "compact".to_string();
                        animate_window(hwnd_raw, 380, 620, None, None, 260);
                    }
                    Some(json!("compact"))
                }
                "expanded" => {
                    if st.current_mode != "mini" {
                        st.current_mode = "expanded".to_string();
                        animate_window(hwnd_raw, 960, 580, None, None, 260);
                    }
                    Some(json!("expanded"))
                }
                _ => Some(json!(st.current_mode)),
            }
        }
        // Async methods return None so main loop dispatches them onto Tokio
        "play_standalone_song"
        | "prefetch_track"
        | "search_songs"
        | "get_recommended_songs"
        | "import_spotify_playlist" => None,
        _ => Some(json!(null)),
    }
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to create Tokio runtime");

    let state: SharedState = Arc::new(Mutex::new(AppState::default()));

    // Start native WASAPI Loopback + real 512-point FFT audio spectrum thread
    audio::spawn_audio_thread(state.clone());

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy: EventLoopProxy<UserEvent> = event_loop.create_proxy();

    let cfg = load_user_config();
    let (init_w, init_h) = cfg
        .get("window_pos")
        .and_then(|wp| {
            let w = wp.get("w")?.as_f64()?.max(340.0);
            let h = wp.get("h")?.as_f64()?.max(130.0);
            Some((w, h))
        })
        .unwrap_or((960.0, 580.0));

    let mut wb = WindowBuilder::new()
        .with_title("EZ Lyrics Player")
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_inner_size(LogicalSize::new(init_w, init_h));

    if let Some(icon) = load_window_icon() {
        wb = wb.with_window_icon(Some(icon));
    }

    if let Some(wp) = cfg.get("window_pos") {
        if let (Some(x), Some(y)) = (wp.get("x").and_then(|v| v.as_f64()), wp.get("y").and_then(|v| v.as_f64())) {
            wb = wb.with_position(LogicalPosition::new(x, y));
        }
    }

    let window = wb.build(&event_loop).expect("Failed to create window");
    let hwnd_raw = window.hwnd();

    let ipc_proxy = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_transparent(true)
        .with_initialization_script(PYWEBVIEW_SHIM)
        .with_html(INDEX_HTML)
        .with_ipc_handler(move |req| {
            if let Ok(v) = serde_json::from_str::<Value>(req.body()) {
                let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
                let method = v.get("method").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let args = v.get("args").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                let _ = ipc_proxy.send_event(UserEvent::IpcCall { id, method, args });
            }
        })
        .build(&window)
        .expect("Failed to create WebView2");

    let rt_handle = rt.handle().clone();
    let async_proxy = proxy.clone();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::IpcCall { id, method, args }) => {
                if let Some(res) = handle_sync_ipc(&method, &args, &state, hwnd_raw, &window) {
                    let res_json = serde_json::to_string(&res).unwrap_or_else(|_| "null".to_string());
                    let _ = webview.evaluate_script(&format!("window.__ezResolve({}, {});", id, res_json));
                } else {
                    // Dispatch async network/yt-dlp task onto Tokio without blocking UI!
                    let st = state.clone();
                    let px = async_proxy.clone();
                    rt_handle.spawn(async move {
                        let result = match method.as_str() {
                            "play_standalone_song" => {
                                let title = args.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let artist = args.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let dur = args.get(2).and_then(|v| v.as_f64()).unwrap_or(0.0);
                                let album = args.get(3).and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let uri = args.get(4).and_then(|v| v.as_str()).unwrap_or("").to_string();
                                player::play_standalone_song(st, title, artist, dur, album, uri).await
                            }
                            "prefetch_track" => {
                                let title = args.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let artist = args.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let dur = args.get(2).and_then(|v| v.as_f64()).unwrap_or(0.0);
                                let album = args.get(3).and_then(|v| v.as_str()).unwrap_or("").to_string();
                                player::prefetch_track(st, title, artist, dur, album).await;
                                json!(true)
                            }
                            "search_songs" => {
                                let q = args.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
                                player::search_songs(q).await
                            }
                            "get_recommended_songs" => {
                                let title = args.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let artist = args.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                                player::get_recommended_songs(title, artist).await
                            }
                            "import_spotify_playlist" => {
                                let url = args.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
                                player::import_spotify_playlist(url).await
                            }
                            _ => json!(null),
                        };
                        let _ = px.send_event(UserEvent::ResolveIpc { id, result });
                    });
                }
            }
            Event::UserEvent(UserEvent::ResolveIpc { id, result }) => {
                let res_json = serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string());
                let _ = webview.evaluate_script(&format!("window.__ezResolve({}, {});", id, res_json));
            }
            _ => {}
        }
    });
}
