//! Focus Wind — Tauri 2 port (P0 scaffold).
//!
//! Real port of Twilight-Stargazing/Focus-Wind v1.5.0 (Python + pywebview).
//! The author's UI (`frontend/index.html`, vanilla HTML/CSS/JS) is reused as-is;
//! only the JS bridge (`pywebview.js_api`) is replaced by Tauri `invoke()` calls.
//!
//! P0 scope (this file):
//!   * main window (1100x720, min 820x560, title "Focus Wind") — same as Python
//!   * state.json / music.json / music_now.json load-save, exact Python formats
//!   * core `Api` commands implemented for real (see PORTING-NOTES.md)
//!   * all 54 commands implemented for real (P4 closed the last stub, `key`)
//!   * tray icon (Show / Quit), close-to-tray when `gk` is on (P0 hid the
//!     window; P4 destroys it — see the tray RAM trick below),
//!     single-instance, autostart, file dialogs, notifications, opener
//!
//! P1 scope (also in this file): Notes/Pomodoro/Mood — `todo_toggle`,
//! `mood_set`, `export_notes`, `note_add`, `pomo_*`, `amb_cmd` (state side
//! only; rodio playback is P4), `mp_pick`, the validated state read-modify-
//! write path (fixes H1/M1/M4/H2), the close guard, window geometry
//! persistence, and Windows-only DWM titlebar colours in `chrome()`.
//!
//! P2 scope (also in this file): the Glint window — lazy 2nd WebviewWindow
//! (`index.html#island`, frameless/transparent/always-on-top), `island`,
//! `glint_quit`, `glint_cfg`, `glint_pin/collapse/reveal/preview`,
//! `drag_start/drag_to/drag_end`, `go_home`, `pick_shortcut_file`,
//! `run_shortcut`, `mode` returning "island" for the Glint window, and the
//! `island.json` pin/position file. The 90 ms auto-hide tick lives in the
//! Glint window's JS (Python's `watch_glint` interval, not faster); the
//! M2 title-search kill is NOT reproduced — all Glint ops go through the
//! owned `get_webview_window("glint")` handle.
//!
//! P3 scope (also in this file): global hotkeys via
//! `tauri-plugin-global-shortcut` (supervised register-all — the M3 fix:
//! one bad binding never kills the other 16), the `latest.json` updater
//! with a MANDATORY sha256 check (the H3 fix) + download size cap, the
//! atomic `update.json` preference (the L7 fix), `make_shortcut` via
//! IShellLink COM (Windows-only), and `uninstall` via the NSIS
//! `uninst.exe` (Windows-only, UNVERIFIED — no Windows run exists here).
//!
//! P4 scope (also in this file): the rodio audio engine (music Sink +
//! one Sink per ambient key sharing one OutputStream owned by a guardian
//! thread — cpal's Stream is !Send, so it can never live in AppState —
//! so sound keeps playing with the main window destroyed), the frontend MA/A
//! transport rewire to `audio_*` commands, `key()` / `media()` via the
//! Windows SMTC session (`windows` crate, UNVERIFIED — no Windows build
//! here), and the tray RAM trick: X with `gk` on DESTROYS the main
//! WebView2 window instead of hiding it; tray Show / left-click /
//! single-instance wake re-create it (see `create_main_window`).
//!
//! Later phases: none planned — P4 closes the 54-command map (`key` was
//! the last stub). See PORTING-NOTES.md.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::Engine as _;
use rodio::Source;
use serde_json::{json, Value};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, Theme, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Window};
use tauri_plugin_global_shortcut::{Code, Modifiers, Shortcut};

/// App version — mirrors `version.py: APP_VERSION` in the Python source.
const APP_VERSION: &str = "1.5.0";

/// Upstream update manifest — mirrors `version.py: UPDATE_URL` (P3 updater).
#[allow(dead_code)]
const UPDATE_URL: &str =
    "https://raw.githubusercontent.com/Twilight-Stargazing/Focus-Wind/main/latest.json";

/// `music_now.json` freshness window, seconds — mirrors Python `_get_mp_now` (2h).
const MP_NOW_TTL_SECS: u64 = 7200;

/// Shared mutable app state (in-memory only; files on disk are the source of truth).
struct AppState {
    /// Widget page has unsaved changes (`Api.wd_dirty`). P1 enforces the close guard.
    widget_dirty: Mutex<bool>,
    /// Set by `wd_close_ok` / tray quit so the close handler lets the window die.
    quitting: Mutex<bool>,
    /// Last in-app now-playing report (`Api.mp_now`), mirrored to music_now.json.
    mp_now: Mutex<Value>,
    /// Serializes every state.json read-modify-write (see `update_state`).
    /// This is the M1 cross-process-guard replacement for the single-process port.
    state_lock: Mutex<()>,
    /// Last known un-maximized window rect (l, t, r, b, physical px), for
    /// `win_save` when the window is maximized (Python stored rcNormal).
    win_normal: Mutex<Option<(i32, i32, i32, i32)>>,
    /// Throttle for geometry saves during move/resize drags (one write / 500 ms).
    win_last_save: Mutex<Instant>,
    /// Live Glint (Dynamic Island) state — P2. The window handle itself is
    /// NOT stored here: it is always re-fetched from the AppHandle
    /// (`get_webview_window("glint")`), so a destroyed window can never
    /// leave a dangling handle behind (M2).
    glint: GlintState,
    /// P3 hotkeys: true while the Settings grid is recording a new binding
    /// (Python `_hk_suspended`) — register-all registers nothing then.
    hotkeys_suspended: Mutex<bool>,
    /// P3 hotkeys: per-action outcome of the last register-all attempt —
    /// Some(true) registered, Some(false) refused by the OS, None unbound
    /// (empty binding) or suspended. Read by `hotkey_set` for its rollback
    /// decision; a failure here is never silent (see `hotkey_register_all`).
    hotkeys_ok: Mutex<HashMap<String, Option<bool>>>,
    /// P3 hotkeys: the shortcuts currently registered, as
    /// (Shortcut, action) pairs — the plugin handler looks the pressed
    /// shortcut up here to find which action to dispatch.
    hotkeys_map: Mutex<Vec<(Shortcut, String)>>,
    /// P4 audio engine (rodio): the OutputStream + music/ambient sinks.
    /// Lives here — NOT in any window — so sound survives the main
    /// window being destroyed (tray RAM trick) and keeps its state
    /// across a re-create.
    audio: AudioState,
}

/// P4 — rodio audio engine state.
///
/// One `OutputStream` shared by one music Sink and one Sink per ambient
/// key. The stream MUST be kept alive for the life of the process:
/// dropping it silences every sink. It cannot live in AppState itself —
/// cpal's Stream is !Send on every platform — so a guardian thread owns
/// it (see audio_handle()); only the Send handle lives here. The music
/// sink is created lazily (first play); ambient sinks are created per
/// key on first `audio_amb(on=true)` and dropped again on
/// `audio_amb(on=false)` — mirroring the frontend's old `<audio>`
/// lifecycle (off = unload the element entirely).
struct AudioState {
    /// Guardian thread owning the OutputStream — see audio_handle().
    stream_guard: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Serializes the lazy first-use init (two commands racing the first
    /// play must not spawn two guardians).
    stream_init: Mutex<()>,
    /// Handle to the stream's mixer — cloned wherever a Sink is made.
    handle: Mutex<Option<rodio::OutputStreamHandle>>,
    /// In-app music player (the frontend's MA/MP, backend half).
    music: Mutex<MusicState>,
    /// Looping ambient sinks by key (rain/lofi/fire/wind/typing/city).
    amb: Mutex<HashMap<String, rodio::Sink>>,
    /// Ambient pause flag (frontend `apaused`): sinks are paused, not
    /// destroyed, so resume continues where it stopped.
    amb_paused: Mutex<bool>,
}

impl AudioState {
    fn new() -> Self {
        Self {
            stream_guard: Mutex::new(None),
            stream_init: Mutex::new(()),
            handle: Mutex::new(None),
            music: Mutex::new(MusicState {
                sink: None,
                queue: Vec::new(),
                index: 0,
                repeat: 0,
                vol: 80.0,
                muted: false,
                path: None,
                dur: Duration::ZERO,
                ended: false,
                paused_since: None,
            }),
            amb: Mutex::new(HashMap::new()),
            amb_paused: Mutex::new(false),
        }
    }
}

/// In-app music player state — the rodio side of the frontend's MA/MP.
/// The frontend owns playlists (music.json) and the track index; the
/// backend mirrors the CURRENT queue + index (sent with every audio_play)
/// so it can advance on its own while the window is destroyed (tray
/// mode), when there is no frontend to run onended -> mpNext.
struct MusicState {
    sink: Option<rodio::Sink>,
    /// Current queue (paths) + index, mirrored from the frontend.
    queue: Vec<String>,
    index: usize,
    /// Repeat mode (frontend MP.rp): 0 stop at end of list, 1 repeat all,
    /// 2 repeat one.
    repeat: u8,
    /// Frontend MP.vol (0..=100); the sink volume is vol/100 (0 when muted).
    vol: f32,
    muted: bool,
    /// Current track path, or None when nothing is loaded.
    path: Option<String>,
    /// Current track duration; ZERO when the decoder cannot tell (mp3s
    /// without a Xing header report None — the seek bar then shows 0:00
    /// total, the same as an <audio> element with no metadata yet).
    dur: Duration,
    /// Latched when the current track finished naturally; cleared by the
    /// next load/play. The frontend poller turns it into onended.
    ended: bool,
    /// When the player was last paused (for press_media's 10-minute rule);
    /// None while playing or when nothing is loaded.
    paused_since: Option<std::time::SystemTime>,
}

/// Runtime Glint state (P2). Mirrors the fields Python's `Island` object
/// kept in memory (`pinned`, `dock`, `collapsed`, `style`, `dragging`,
/// `ended`, `grace_until`, `preview_until`, `_pv`); the persistable half
/// (pin + pill position) lives in `island.json`, exactly like Python.
struct GlintState {
    /// Pinned: never auto-collapse (Python `Island.pinned`, island.json).
    pinned: Mutex<bool>,
    /// Docked to the top edge, pill-with-ears shape (Python `Island.dock`).
    dock: Mutex<bool>,
    /// Collapsed to the peek tab / sidebar strip (Python `Island.collapsed`).
    collapsed: Mutex<bool>,
    /// "island" (pill) or "sidebar" (Widget bar) — mirrors state.json `gs`.
    style: Mutex<String>,
    /// Last `drag_end` seq watermark; a `drag_start` with seq <= this is
    /// stale (Python `Island.ended`).
    drag_ended: Mutex<i64>,
    /// A drag is in progress (Python `Island.dragging`).
    dragging: Mutex<bool>,
    /// Do not dock-toggle / auto-collapse before this instant (Python
    /// `Island.grace_until`, 1.0–1.2 s after show/reveal/collapse).
    grace_until: Mutex<Option<Instant>>,
    /// Generation counter for preview timers; a newer preview invalidates
    /// an older timer's `preview_end`.
    preview_gen: Mutex<u64>,
    /// Pill position saved before a preview docked it (Python `Island._pv`).
    preview_pos: Mutex<Option<(i32, i32)>>,
    /// Do not auto-collapse before this instant (Python `preview_until`).
    preview_until: Mutex<Option<Instant>>,
    /// Full-size pill position while collapsed (the window itself is shrunk
    /// to the peek tab then, so its rect is not the pill's spot).
    full_pos: Mutex<Option<(i32, i32)>>,
}

// ---------------------------------------------------------------------------
// Data paths — keep the Python app's exact layout so existing users keep data.
//   Windows: %APPDATA%\Focus Wind\state.json  (NOT Tauri's default app_data_dir)
//   Other OS (Linux dev): Tauri app_data_dir.
//   Files: state.json, music.json, music_now.json, background.jpg
// ---------------------------------------------------------------------------

fn data_dir(app: &AppHandle) -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("Focus Wind");
        }
    }
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("Focus Wind"))
}

fn state_path(app: &AppHandle) -> PathBuf {
    data_dir(app).join("state.json")
}

fn music_path(app: &AppHandle) -> PathBuf {
    data_dir(app).join("music.json")
}

fn mp_now_path(app: &AppHandle) -> PathBuf {
    data_dir(app).join("music_now.json")
}

fn bg_path(app: &AppHandle) -> PathBuf {
    data_dir(app).join("background.jpg")
}

/// Atomic write via `.tmp` + rename — mirrors Python's `tmp.write_text + os.replace`.
fn atomic_write(path: &PathBuf, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

fn read_text_or(path: &PathBuf, fallback: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|_| fallback.to_string())
}

// ---------------------------------------------------------------------------
// Validated state access (P1 — fixes H1/M1/M4).
//
// Python's `read_state()` returned {} on ANY read error, and five call sites
// (`set_glint_state`, `todo_toggle`, `mood_set`, `hotkeys_reset`,
// `hotkey_set`) wrote that {} straight back over the whole file — total data
// loss if state.json was momentarily unreadable. Only `set_glint_style` was
// guarded (3 retries + `isinstance(st, dict)`). The port applies that guard
// to EVERY read-modify-write path instead.
// ---------------------------------------------------------------------------

/// Read state.json with the author's `set_glint_style` retry discipline:
/// up to 3 attempts, 50 ms apart (a torn mid-write read retries instead of
/// wiping). Missing file -> Ok(empty map) — fresh install. An existing file
/// that is empty, invalid JSON, or not a JSON object -> Err after 3 attempts.
/// NEVER returns {} for an existing-but-bad file (that is H1: the caller
/// would write the empty map back and destroy all user data).
fn read_state_validated(app: &AppHandle) -> Result<serde_json::Map<String, Value>, String> {
    let path = state_path(app);
    let mut last_err = String::new();
    for attempt in 0..3 {
        match fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(serde_json::Map::new());
            }
            Err(e) => last_err = e.to_string(),
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(map)) => return Ok(map),
                Ok(_) => last_err = "state.json is not a JSON object".to_string(),
                Err(e) => last_err = e.to_string(),
            },
        }
        if attempt < 2 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Err(format!(
        "state.json unreadable after 3 attempts: {}",
        last_err
    ))
}

/// Read-modify-write of state.json through one guard.
///
/// Cross-process guard (M1): the Python app needed a named Windows mutex
/// (`FocusWind_State`) because THREE processes (app, --glint, --keeper) all
/// wrote state.json. This port is a SINGLE process and the single-instance
/// plugin refuses a second one, so there is no cross-process writer left to
/// guard against — an in-process `Mutex<()>` serializing every validated
/// read + atomic write is the complete guard. No Windows named mutex is
/// needed (and none is created).
///
/// `mutate` returns Ok(true) when it changed something (the file is then
/// written atomically and the updated value returned), Ok(false) when
/// nothing changed (no write — the file's mtime is left alone), or Err
/// (no write). A validated-read failure also means no write: the file is
/// never overwritten with a possibly-empty map (H1).
fn update_state(
    app: &AppHandle,
    mutate: impl FnOnce(&mut serde_json::Map<String, Value>) -> Result<bool, String>,
) -> Result<Value, String> {
    let state: State<AppState> = app.state();
    let _guard = state.state_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = read_state_validated(app)?;
    let changed = mutate(&mut map)?;
    let value = Value::Object(map);
    if changed {
        let text = serde_json::to_string(&value).map_err(|e| e.to_string())?;
        atomic_write(&state_path(app), text.as_bytes())?;
    }
    Ok(value)
}

/// Emit a Tauri event to the main window — the single-process replacement for
/// Python's `MAIN_WIN.evaluate_js(...)` calls. Err when the window is gone.
fn emit_to_main(app: &AppHandle, event: &str, payload: Value) -> Result<(), String> {
    let Some(window) = app.get_webview_window("main") else {
        return Err("main window not found".to_string());
    };
    window.emit(event, payload).map_err(|e| e.to_string())
}

/// Compare two note ids numerically when both are JSON numbers (Python ids
/// are ints; serde may hold them as u64/i64/f64 across reads), falling back
/// to plain Value equality (covers string ids).
fn value_id_matches(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    match (a.as_i64(), b.as_i64()) {
        (Some(x), Some(y)) => x == y,
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
    }
}

/// Toggle a to-do checkbox marker on ONE line, mirroring Python's
/// `re.sub(r"\[( |x|X)\]", "[x]" if checked else "[ ]", line, count=1)`.
/// Pure string work — no regex crate, and (unlike the Python file-fallback,
/// H2) no reference to any helper that does not exist. Returns the new line,
/// or None when the line has no `[ ]`/`[x]`/`[X]` marker to replace.
fn toggle_todo_line(line: &str, checked: bool) -> Option<String> {
    const MARKERS: [&str; 3] = ["[ ]", "[x]", "[X]"];
    let mut earliest: Option<(usize, usize)> = None;
    for m in MARKERS {
        if let Some(idx) = line.find(m) {
            if earliest.map_or(true, |(_, e)| idx < e) {
                earliest = Some((idx, m.len()));
            }
        }
    }
    let (idx, len) = earliest?;
    let replacement = if checked { "[x]" } else { "[ ]" };
    let mut out = String::with_capacity(line.len());
    out.push_str(&line[..idx]);
    out.push_str(replacement);
    out.push_str(&line[idx + len..]);
    Some(out)
}

// ---------------------------------------------------------------------------
// Window geometry — mirrors Python win_save/win_restore (DATA/window.json:
// {"r": [left, top, right, bottom], "max": bool}), NOT state.json.
// ---------------------------------------------------------------------------

fn win_rc_path(app: &AppHandle) -> PathBuf {
    data_dir(app).join("window.json")
}

fn win_save_rect(app: &AppHandle, rect: (i32, i32, i32, i32), max: bool) {
    let (l, t, r, b) = rect;
    let text = serde_json::to_string(&json!({"r": [l, t, r, b], "max": max})).unwrap_or_default();
    let _ = atomic_write(&win_rc_path(app), text.as_bytes());
}

/// Save the current geometry, mirroring Python's win_save: the normal
/// (un-maximized) rect is stored, with `max` recording the maximized state.
/// A maximized window has no meaningful current rect, so the last known
/// normal rect (tracked on move/resize) is used instead; garbage rects
/// (<400x300, Python's threshold) are never saved.
fn win_save_current(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let maximized = window.is_maximized().unwrap_or(false);
    if maximized {
        let state: State<AppState> = app.state();
        if let Some(rect) = *state.win_normal.lock().unwrap() {
            win_save_rect(app, rect, true);
        }
        return;
    }
    if let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) {
        if size.width >= 400 && size.height >= 300 {
            win_save_rect(
                app,
                (
                    pos.x,
                    pos.y,
                    pos.x + size.width as i32,
                    pos.y + size.height as i32,
                ),
                false,
            );
        }
    }
}

/// Restore geometry on startup, mirroring Python's win_restore: rects smaller
/// than the window minimum (820x560) are expanded, and a rect on a monitor
/// that no longer exists is moved to (0,0) keeping its size.
fn win_restore(window: &WebviewWindow, app: &AppHandle) {
    let Ok(text) = fs::read_to_string(win_rc_path(app)) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    let Some(r) = v.get("r").and_then(|r| r.as_array()) else {
        return;
    };
    if r.len() != 4 {
        return;
    }
    let mut rect = [0i32; 4];
    for (i, n) in r.iter().enumerate() {
        rect[i] = n.as_i64().unwrap_or(0) as i32;
    }
    let (mut l, mut t, mut rr, mut b) = (rect[0], rect[1], rect[2], rect[3]);
    if rr - l < 820 || b - t < 560 {
        rr = l + 820;
        b = t + 560;
    }
    let max = v.get("max").and_then(|m| m.as_bool()).unwrap_or(false);
    // Off-screen check (Python: MonitorFromRect with MONITOR_DEFAULTTONULL).
    if let Ok(monitors) = app.available_monitors() {
        if !monitors.is_empty() {
            let (w, h) = (rr - l, b - t);
            let on_screen = monitors.iter().any(|m| {
                let p = m.position();
                let s = m.size();
                let (ml, mt, mr, mb) = (p.x, p.y, p.x + s.width as i32, p.y + s.height as i32);
                rr > ml && l < mr && b > mt && t < mb
            });
            if !on_screen {
                l = 0;
                t = 0;
                rr = w;
                b = h;
            }
        }
    }
    let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition {
        x: l,
        y: t,
    }));
    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize {
        width: (rr - l).max(0) as u32,
        height: (b - t).max(0) as u32,
    }));
    if max {
        let _ = window.maximize();
    } else {
        let state: State<AppState> = app.state();
        *state.win_normal.lock().unwrap() = Some((l, t, rr, b));
    }
}

/// Track the normal (un-maximized) rect and persist it, throttled to one
/// disk write per 500 ms so a drag-resize does not hammer window.json.
fn note_window_geometry(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if window.is_maximized().unwrap_or(false) {
        return;
    }
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else {
        return;
    };
    if size.width < 400 || size.height < 300 {
        return;
    }
    let rect = (
        pos.x,
        pos.y,
        pos.x + size.width as i32,
        pos.y + size.height as i32,
    );
    let state: State<AppState> = app.state();
    *state.win_normal.lock().unwrap() = Some(rect);
    let mut last = state.win_last_save.lock().unwrap();
    let now = Instant::now();
    if now.duration_since(*last) >= Duration::from_millis(500) {
        *last = now;
        drop(last);
        win_save_rect(app, rect, false);
    }
}

// ---------------------------------------------------------------------------
// Music picking — mirrors Python MP_EXT / MP_MAX / mp_expand.
// ---------------------------------------------------------------------------

/// Audio extensions the in-app player can play — mirrors Python MP_EXT
/// (WebView2 plays these; .wma does not).
const MP_EXTS: [&str; 7] = ["mp3", "m4a", "aac", "flac", "wav", "ogg", "opus"];

/// Max tracks per playlist — mirrors Python MP_MAX.
const MP_MAX: usize = 500;

fn mp_is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| MP_EXTS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Expand picked paths like Python's mp_expand: directories are walked
/// recursively (subdirectories and files each sorted, a directory's own
/// files before its subdirectories), non-audio files are dropped, and the
/// result stops at `room` entries so a giant folder cannot stall the app.
fn mp_expand(paths: &[PathBuf], room: usize) -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<String>, room: usize) {
        if out.len() >= room {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = Vec::new();
        let mut dirs: Vec<PathBuf> = Vec::new();
        for entry in rd.flatten() {
            let p = entry.path();
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                dirs.push(p);
            } else {
                files.push(p);
            }
        }
        files.sort();
        dirs.sort();
        for f in files {
            if out.len() >= room {
                return;
            }
            if mp_is_audio(&f) {
                out.push(f.to_string_lossy().into_owned());
            }
        }
        for d in dirs {
            if out.len() >= room {
                return;
            }
            walk(&d, out, room);
        }
    }
    let mut out: Vec<String> = Vec::new();
    for p in paths {
        if out.len() >= room {
            break;
        }
        if p.is_dir() {
            walk(p, &mut out, room);
        } else if p.is_file() && mp_is_audio(p) {
            out.push(p.to_string_lossy().into_owned());
        }
    }
    out.truncate(room);
    out
}

/// Windows-only DWM titlebar painting — mirrors Python `paint_titlebar`
/// (dark-mode attrs 20/19, Win11 caption/border/text colours 35/34/36, then a
/// FRAMECHANGED reposition so Windows repaints the frame).
///
/// UNVERIFIED: there is no Windows build in this sandbox, so this has never
/// compiled or run on Windows — it is best-effort only (every DWM failure is
/// ignored, exactly like Python's `attempt()` wrapper) and gated with
/// #[cfg(windows)] so Linux `cargo check` never sees it.
#[cfg(windows)]
fn paint_titlebar_dwm(window: &Window, dark: bool, bg: &str, fg: &str) {
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
        DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    };

    /// '#rrggbb' -> COLORREF (0x00BBGGRR); None if invalid (Python `colorref`).
    fn colorref(hex: &str) -> Option<u32> {
        let s = hex.strip_prefix('#').unwrap_or(hex);
        if s.len() != 6 {
            return None;
        }
        let r = u32::from_str_radix(&s[0..2], 16).ok()?;
        let g = u32::from_str_radix(&s[2..4], 16).ok()?;
        let b = u32::from_str_radix(&s[4..6], 16).ok()?;
        Some(r | (g << 8) | (b << 16))
    }

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    let dark_v: u32 = u32::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_v as *const u32 as *const _,
            4,
        );
        // Older Windows 10 builds used attribute 19; Python tried both.
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(19),
            &dark_v as *const u32 as *const _,
            4,
        );
        if let Some(cb) = colorref(bg) {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                &cb as *const u32 as *const _,
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &cb as *const u32 as *const _,
                4,
            );
        }
        if let Some(cf) = colorref(fg) {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR,
                &cf as *const u32 as *const _,
                4,
            );
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// `gk` flag from state.json ("Thu nhỏ xuống khay khi bấm X"). Default true (DEF2).
fn read_gk(app: &AppHandle) -> bool {
    let text = read_text_or(&state_path(app), "{}");
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("gk").and_then(|g| g.as_bool()))
        .unwrap_or(true)
}

// ---------------------------------------------------------------------------
// Glint window — P2.
//
// Python ran Glint as a SEPARATE process (`--glint`) with its own pywebview
// window ("Glint", ui/index.html#island, 376x76, frameless / on-top / no
// focus) driven by the ~900-line Win32 `Island` class (GDI region morphs,
// a 90 ms `watch_glint` tick, auto-collapse on idle, a drag-follow thread).
// This port is ONE process: the same `index.html#island` loads in a second
// Tauri WebviewWindow ("glint"), created LAZILY on the first `island(true)`
// — never at startup, so a user who never turns Glint on pays for no
// second WebView2 at all.
//
// What could not be ported 1:1, and what replaces it:
//   * GDI region morphs (pill <-> tab, ears, enter/exit "shrink then grow"
//     effects) have no Tauri equivalent. The pill shape comes from CSS
//     `border-radius` in a transparent window, and collapse/reveal are
//     instant instead of 260/280 ms morphs. The frontend's existing
//     `glintCfg` / `glintPeek` / `glintOut` / `glintPop` hooks are still
//     driven, so the JS side animates what it can.
//   * The 90 ms `watch_glint` tick (hover tab to reveal, idle to collapse)
//     lives in the Glint window's own JS (`island()` in index.html), which
//     calls `glint_collapse` / `glint_reveal` here. Rust cannot poll the
//     system-wide idle time without Windows-only APIs, and the JS tick
//     reads the same `gh` prefs at the same 90 ms interval Python used —
//     no faster, no extra timer. One deliberate difference: JS only sees
//     activity INSIDE the Glint window, so Glint still collapses after
//     `delay` while the user works in another app (Python would not, while
//     system-wide input kept arriving).
//   * Python clipped the window to the pill/tab region with SetWindowRgn,
//     so only the visible shape received mouse input. Tauri cannot do
//     that, so a collapsed window is instead RESIZED to the peek tab
//     (144x12, or the 8x120 strip for the sidebar) — same visible result,
//     and the invisible area stops swallowing clicks. The expanded pill's
//     rounded corners remain a small hit-test quirk (transparent corners
//     still catch clicks); the collapsed state is the one that matters,
//     and it is exact.
//   * `show()` does not activate the window in Python (NOACTIVATE). Tauri
//     has no show-without-focus, so `window.show()` may take focus when
//     Glint appears — verify on Windows.
//
// RAM: the Glint window is created lazily and DESTROYED by `glint_quit`;
// `island(false)` only hides it. A hidden WebView2 still holds memory,
// exactly like Python's Glint process sitting idle — the tradeoff is
// deliberate (instant re-show, no reload), and the same one Python made
// by keeping the process alive between hide/show.
// ---------------------------------------------------------------------------

/// Glint window sizes in logical px — Python `ISL_W/ISL_H`, `SB_W/SB_H`,
/// `PEEK_W/PEEK_H`, `SB_PEEK_W/SB_PEEK_H` (main.py:3384–3393). `ISL_W` must
/// match `#isl`'s `max-width: 376px` in index.html.
const GLINT_W: i32 = 376;
const GLINT_H: i32 = 76;
const GLINT_SB_W: i32 = 450;
const GLINT_SB_H: i32 = 584;
const GLINT_PEEK_W: i32 = 144;
const GLINT_PEEK_H: i32 = 12;
const GLINT_SB_PEEK_W: i32 = 8;
const GLINT_SB_PEEK_H: i32 = 120;

/// M2 FIX (backend review, finding M2): Python's `glint_stop` fallback
/// killed ANY window titled exactly "Glint" (`FindWindowW` + `WM_CLOSE` +
/// `TerminateProcess` after 0.5 s) — a folder named "Glint" open in
/// Explorer, or any other app with a "Glint"-titled window, could have its
/// process terminated. NEVER reproduce that here. This single-process port
/// has no Glint process to kill and performs NO window search by title and
/// NO terminate by pid: EVERY Glint operation below goes through the owned
/// WebviewWindow handle from `app.get_webview_window("glint")`. If that
/// handle is missing, the operation is an error / no-op — never a reason
/// to search for, message, or kill anything else.
fn glint_window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("glint")
}

/// Emit a Tauri event to one named window — the single-process replacement
/// for Python's `ISL_WEB.evaluate_js(...)` / `MAIN_WIN.evaluate_js(...)`.
/// Err when the window is gone.
fn emit_to_window(app: &AppHandle, label: &str, event: &str, payload: Value) -> Result<(), String> {
    let Some(window) = app.get_webview_window(label) else {
        return Err(format!("{} window not found", label));
    };
    window.emit(event, payload).map_err(|e| e.to_string())
}

/// `island.json` in the data dir — Python's `Island.file` (main.py:3450).
/// Same shape: {"x", "y", "dock", "pin", "v": 2}. Pin + pill position are
/// the only Glint facts that survive a restart; `collapsed` is runtime-only.
fn island_file(app: &AppHandle) -> PathBuf {
    data_dir(app).join("island.json")
}

/// Read pin + saved pill position from island.json. Pin is read
/// unconditionally (Python `Island.read_prefs`); x/y/dock only when `v`
/// is 2 — an older file may hold a stale sidebar position, which Python's
/// `spot()` ignores exactly once this way.
fn read_island_file(app: &AppHandle) -> (bool, Option<(i32, i32, bool)>) {
    let (mut pin, mut pos) = (false, None);
    if let Ok(text) = fs::read_to_string(island_file(app)) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            pin = v.get("pin").and_then(|p| p.as_bool()).unwrap_or(false);
            if v.get("v").and_then(|x| x.as_i64()) == Some(2) {
                if let (Some(x), Some(y)) = (
                    v.get("x").and_then(|n| n.as_i64()),
                    v.get("y").and_then(|n| n.as_i64()),
                ) {
                    pos = Some((
                        x as i32,
                        y as i32,
                        v.get("dock").and_then(|d| d.as_bool()).unwrap_or(false),
                    ));
                }
            }
        }
    }
    (pin, pos)
}

/// Persist the pill's spot + pin to island.json (Python `Island.save_pos`).
/// When collapsed, the window is shrunk to the peek tab, so the saved
/// full-size spot is written — never the tab rect. In sidebar mode only
/// the pin is written: the sidebar is always anchored to the right edge,
/// so it must not overwrite the pill's saved spot.
fn glint_save_pos(app: &AppHandle, window: &WebviewWindow) {
    let state: State<AppState> = app.state();
    let g = &state.glint;
    let style = g.style.lock().unwrap().clone();
    let pin = *g.pinned.lock().unwrap();
    if style == "sidebar" {
        let mut map = fs::read_to_string(island_file(app))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        map.insert("pin".to_string(), Value::Bool(pin));
        if !map.contains_key("v") {
            map.insert("v".to_string(), json!(2));
        }
        let text = serde_json::to_string(&Value::Object(map)).unwrap_or_default();
        let _ = atomic_write(&island_file(app), text.as_bytes());
        return;
    }
    let pos = *g.full_pos.lock().unwrap();
    let pos = pos.or_else(|| glint_pos(window));
    let Some((x, y)) = pos else {
        return;
    };
    let dock = *g.dock.lock().unwrap();
    let text =
        serde_json::to_string(&json!({"x": x, "y": y, "dock": dock, "pin": pin, "v": 2}))
            .unwrap_or_default();
    let _ = atomic_write(&island_file(app), text.as_bytes());
}

/// Monitor rect (l, t, r, b, physical px) containing (x, y); the first
/// available monitor when no monitor contains the point; None when there
/// is no monitor info at all.
fn monitor_rect_for(app: &AppHandle, x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
    let Ok(monitors) = app.available_monitors() else {
        return None;
    };
    let rect = |m: &tauri::Monitor| {
        let p = m.position();
        let s = m.size();
        (p.x, p.y, p.x + s.width as i32, p.y + s.height as i32)
    };
    monitors
        .iter()
        .find(|m| {
            let (l, t, r, b) = rect(m);
            x >= l && x < r && y >= t && y < b
        })
        .map(rect)
        .or_else(|| monitors.first().map(rect))
}

/// Default Glint spot (Python `Island.home` / `Island.spot`): the pill
/// starts centred horizontally, 30% of its own height below the top edge;
/// the sidebar is anchored to the right edge, vertically centred.
fn glint_home_pos(app: &AppHandle, style: &str) -> (i32, i32) {
    let (w, h) = if style == "sidebar" {
        (GLINT_SB_W, GLINT_SB_H)
    } else {
        (GLINT_W, GLINT_H)
    };
    let Some((l, t, r, b)) = monitor_rect_for(app, 0, 0) else {
        return (0, 0);
    };
    if style == "sidebar" {
        (r - w, t + (b - t - h) / 2)
    } else {
        (l + (r - l - w) / 2, t + (h * 30 / 100).max(12))
    }
}

/// Glint style from state.json (Python `glint_style`): "sidebar" only when
/// `gs` is exactly that, anything else (including a missing key) is the pill.
fn glint_style(app: &AppHandle) -> String {
    let text = read_text_or(&state_path(app), "{}");
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if v.get("gs").and_then(|g| g.as_str()) == Some("sidebar") {
        "sidebar".to_string()
    } else {
        "island".to_string()
    }
}

/// Auto-collapse prefs from state.json `gh` (Python `glint_prefs`,
/// main.py:648–670): `on` defaults true and is only false when explicitly
/// `false`; `delay` defaults 3 s and clamps to 0–120; `open` is "click"
/// only when exactly "click", anything else is "hover".
fn glint_prefs(app: &AppHandle) -> Value {
    let text = read_text_or(&state_path(app), "{}");
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let gh = v.get("gh").cloned().unwrap_or(Value::Null);
    let delay = gh
        .get("delay")
        .and_then(|d| d.as_f64())
        .or_else(|| {
            gh.get("delay")
                .and_then(|d| d.as_str())
                .and_then(|s| s.parse::<f64>().ok())
        })
        .unwrap_or(3.0)
        .clamp(0.0, 120.0);
    let on = !matches!(gh.get("on"), Some(Value::Bool(false)));
    let open = if gh.get("open").and_then(|o| o.as_str()) == Some("click") {
        "click"
    } else {
        "hover"
    };
    json!({"on": on, "delay": delay, "open": open})
}

/// Live Glint config (Python `Api.glint_cfg`): pin/dock/collapsed from the
/// runtime state, `gs` from state.json, `gh` from `glint_prefs()`.
fn glint_cfg_value(app: &AppHandle) -> Value {
    let state: State<AppState> = app.state();
    let g = &state.glint;
    json!({
        "pin": *g.pinned.lock().unwrap(),
        "dock": *g.dock.lock().unwrap(),
        "collapsed": *g.collapsed.lock().unwrap(),
        "gs": glint_style(app),
        "gh": glint_prefs(app),
    })
}

/// Push the live Glint state to the Glint window's JS (Python
/// `Island.push_state` -> `window.glintCfg`). `sw` is true when the style
/// just changed, so the frontend plays the swap animation. Best-effort:
/// a missing Glint window is not an error.
fn emit_glint_cfg(app: &AppHandle, sw: bool) {
    let mut payload = glint_cfg_value(app);
    if let Value::Object(ref mut map) = payload {
        map.insert("sw".to_string(), Value::Bool(sw));
    }
    let _ = emit_to_window(app, "glint", "fw:glint-cfg", payload);
}

/// Current Glint window position (physical px), if the window exists.
fn glint_pos(window: &WebviewWindow) -> Option<(i32, i32)> {
    window.outer_position().ok().map(|p| (p.x, p.y))
}

/// Set a Glint window rect (physical px), ignoring failures exactly like
/// Python's `attempt()`-wrapped Win32 calls.
fn glint_set_rect(window: &WebviewWindow, x: i32, y: i32, w: i32, h: i32) {
    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize {
        width: w.max(0) as u32,
        height: h.max(0) as u32,
    }));
    let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition { x, y }));
}

/// Place the Glint window for the style currently in state.json (Python
/// `Island.show`'s style sync / `set_style`): pill 376x76 at the saved
/// spot (or home), sidebar 450x584 anchored to the right edge with
/// `dock` forced true. Resets `collapsed`, refreshes the grace period.
/// Returns true when the style actually changed.
fn glint_place_for_style(app: &AppHandle, window: &WebviewWindow) -> bool {
    let style = glint_style(app);
    let state: State<AppState> = app.state();
    let g = &state.glint;
    let changed = *g.style.lock().unwrap() != style;
    let (pin, saved) = read_island_file(app);
    let (mut dock, mut pos) = match saved {
        Some((x, y, d)) => (d, (x, y)),
        None => (false, glint_home_pos(app, &style)),
    };
    if style == "sidebar" {
        dock = true;
        pos = glint_home_pos(app, "sidebar");
    }
    *g.style.lock().unwrap() = style.clone();
    *g.pinned.lock().unwrap() = pin;
    *g.dock.lock().unwrap() = dock;
    *g.collapsed.lock().unwrap() = false;
    *g.full_pos.lock().unwrap() = Some(pos);
    *g.grace_until.lock().unwrap() = Some(Instant::now() + Duration::from_millis(1200));
    let (w, h) = if style == "sidebar" {
        (GLINT_SB_W, GLINT_SB_H)
    } else {
        (GLINT_W, GLINT_H)
    };
    glint_set_rect(window, pos.0, pos.1, w, h);
    changed
}

/// Lazily create the Glint window (Python `make_island`, main.py:7008):
/// same `index.html` with the `#island` hash — the frontend already
/// branches on that hash (`ISL_VIEW` / `MODE`), so the Glint window runs
/// only the island/Widget UI and skips the main-window init — title
/// "Glint", 376x76 (min 300x56), frameless, transparent, always-on-top,
/// not resizable, not focused, hidden until the caller shows it. The
/// runtime state starts from island.json (pin + saved spot), like Python's
/// `Island.setup` + `read_prefs`. Returns the existing window when there
/// already is one.
fn ensure_glint_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    if let Some(w) = glint_window(app) {
        return Ok(w);
    }
    let style = glint_style(app);
    let (w, h) = if style == "sidebar" {
        (GLINT_SB_W, GLINT_SB_H)
    } else {
        (GLINT_W, GLINT_H)
    };
    let window = WebviewWindowBuilder::new(app, "glint", WebviewUrl::App("index.html#island".into()))
        .title("Glint")
        .inner_size(w as f64, h as f64)
        .min_inner_size(300.0, 56.0)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .visible(false)
        .build()
        .map_err(|e| e.to_string())?;
    glint_place_for_style(app, &window);
    Ok(window)
}

/// Show the Glint window (Python `ISL.show`, minus the 420 ms grow
/// morph): place for the current style, then show and push the state.
fn glint_show(app: &AppHandle) -> Result<(), String> {
    let window = ensure_glint_window(app)?;
    let changed = glint_place_for_style(app, &window);
    {
        let state: State<AppState> = app.state();
        let g = &state.glint;
        *g.preview_until.lock().unwrap() = None;
        *g.preview_pos.lock().unwrap() = None;
    }
    let _ = window.show();
    emit_glint_cfg(app, changed);
    Ok(())
}

/// Hide the Glint window, keeping it alive (Python `ISL.hide`): persist
/// the pill spot first, reset `collapsed`, push the state. A hidden
/// WebView2 still holds memory — the deliberate RAM tradeoff documented
/// at the top of this section (same as Python keeping the process alive).
fn glint_hide(app: &AppHandle) {
    let Some(window) = glint_window(app) else {
        return;
    };
    glint_save_pos(app, &window);
    {
        let state: State<AppState> = app.state();
        *state.glint.collapsed.lock().unwrap() = false;
    }
    let _ = window.hide();
    emit_glint_cfg(app, false);
}

/// Reconcile the native window with the style in state.json (Python
/// `ISL.tick`'s style-drift fix): a `gs` change in Settings resizes and
/// re-anchors the window. No-op when there is no Glint window yet or the
/// style already matches. Returns true when the style changed.
fn glint_sync_style(app: &AppHandle) -> bool {
    let Some(window) = glint_window(app) else {
        return false;
    };
    glint_place_for_style(app, &window)
}

/// Peek-tab rect for a collapsed window (Python `peek_region` /
/// sidebar strip): the pill's tab is 144x12, centred horizontally in the
/// pill at its top edge; the sidebar strip is 8x120 at the right edge,
/// vertically centred in the sidebar.
fn glint_peek_rect(app: &AppHandle, window: &WebviewWindow, style: &str) -> (i32, i32, i32, i32) {
    let (x, y) = glint_pos(window).unwrap_or_else(|| glint_home_pos(app, style));
    if style == "sidebar" {
        (
            x + GLINT_SB_W - GLINT_SB_PEEK_W,
            y + (GLINT_SB_H - GLINT_SB_PEEK_H) / 2,
            GLINT_SB_PEEK_W,
            GLINT_SB_PEEK_H,
        )
    } else {
        (
            x + (GLINT_W - GLINT_PEEK_W) / 2,
            y,
            GLINT_PEEK_W,
            GLINT_PEEK_H,
        )
    }
}

/// Collapse to the peek tab (Python `ISL.collapse`, minus the 260 ms
/// morph): requires a visible, docked, unpinned, not-yet-collapsed window
/// with auto-collapse enabled (`gh.on`, `delay > 0`). Shrinks the native
/// window to the tab rect (see the region-clip note at the top of this
/// section) and pushes the state. Returns true when it collapsed.
fn glint_collapse_inner(app: &AppHandle) -> bool {
    let Some(window) = glint_window(app) else {
        return false;
    };
    if !window.is_visible().unwrap_or(false) {
        return false;
    }
    let state: State<AppState> = app.state();
    let g = &state.glint;
    if !*g.dock.lock().unwrap() || *g.collapsed.lock().unwrap() || *g.pinned.lock().unwrap() {
        return false;
    }
    if let Some(until) = *g.preview_until.lock().unwrap() {
        if Instant::now() < until {
            return false; // a preview is still showing
        }
    }
    let prefs = glint_prefs(app);
    if prefs.get("on").and_then(|v| v.as_bool()) != Some(true) {
        return false;
    }
    if prefs.get("delay").and_then(|v| v.as_f64()).unwrap_or(0.0) <= 0.0 {
        return false;
    }
    let style = g.style.lock().unwrap().clone();
    if let Some(p) = glint_pos(&window) {
        *g.full_pos.lock().unwrap() = Some(p);
    }
    *g.collapsed.lock().unwrap() = true;
    let (x, y, w, h) = glint_peek_rect(app, &window, &style);
    glint_set_rect(&window, x, y, w, h);
    emit_glint_cfg(app, false);
    true
}

/// Reveal the collapsed tab back to the full pill/sidebar (Python
/// `ISL.reveal`, minus the 280 ms morph): requires a visible, docked,
/// collapsed window. Restores the saved full-size spot and refreshes the
/// 1 s grace period. Returns true when it revealed.
fn glint_reveal_inner(app: &AppHandle) -> bool {
    let Some(window) = glint_window(app) else {
        return false;
    };
    if !window.is_visible().unwrap_or(false) {
        return false;
    }
    let state: State<AppState> = app.state();
    let g = &state.glint;
    if !*g.dock.lock().unwrap() || !*g.collapsed.lock().unwrap() {
        return false;
    }
    let style = g.style.lock().unwrap().clone();
    let pos = g
        .full_pos
        .lock()
        .unwrap()
        .unwrap_or_else(|| glint_home_pos(app, &style));
    *g.collapsed.lock().unwrap() = false;
    *g.grace_until.lock().unwrap() = Some(Instant::now() + Duration::from_millis(1000));
    let (w, h) = if style == "sidebar" {
        (GLINT_SB_W, GLINT_SB_H)
    } else {
        (GLINT_W, GLINT_H)
    };
    glint_set_rect(&window, pos.0, pos.1, w, h);
    emit_glint_cfg(app, false);
    true
}

/// Dock the floating pill to the centre of the top edge (Python
/// `ISL.dock_top`, minus the enter effect): sets `dock`, clears
/// `collapsed`, persists the spot, pushes the state.
fn glint_dock_top(app: &AppHandle) -> bool {
    let Some(window) = glint_window(app) else {
        return false;
    };
    let state: State<AppState> = app.state();
    let g = &state.glint;
    if g.style.lock().unwrap().as_str() == "sidebar" {
        return false; // the sidebar is always docked
    }
    let (cx, cy) = glint_pos(&window)
        .map(|(x, y)| (x + GLINT_W / 2, y + GLINT_H / 2))
        .unwrap_or((0, 0));
    let Some((l, t, r, _b)) = monitor_rect_for(app, cx, cy) else {
        return false;
    };
    let x = l + (r - l - GLINT_W) / 2;
    *g.dock.lock().unwrap() = true;
    *g.collapsed.lock().unwrap() = false;
    *g.full_pos.lock().unwrap() = Some((x, t));
    *g.grace_until.lock().unwrap() = Some(Instant::now() + Duration::from_millis(1200));
    glint_set_rect(&window, x, t, GLINT_W, GLINT_H);
    glint_save_pos(app, &window);
    emit_glint_cfg(app, false);
    true
}

/// Undock the pill back to a floating pill (Python `ISL.undock`, minus the
/// exit effect): 48 px below the top edge, same horizontal spot. The port
/// window is exactly the pill (no GDI ears), so there is no +18 px ear
/// offset — the pill simply stays where it is horizontally.
fn glint_undock(app: &AppHandle) -> bool {
    let Some(window) = glint_window(app) else {
        return false;
    };
    let state: State<AppState> = app.state();
    let g = &state.glint;
    if g.style.lock().unwrap().as_str() == "sidebar" {
        return false;
    }
    let (x, y) = glint_pos(&window).unwrap_or((0, 0));
    let top = monitor_rect_for(app, x + GLINT_W / 2, y + GLINT_H / 2)
        .map(|(_, t, _, _)| t)
        .unwrap_or(0);
    let (nx, ny) = (x, top + 48);
    *g.dock.lock().unwrap() = false;
    *g.collapsed.lock().unwrap() = false;
    *g.full_pos.lock().unwrap() = Some((nx, ny));
    *g.grace_until.lock().unwrap() = Some(Instant::now() + Duration::from_millis(1200));
    glint_set_rect(&window, nx, ny, GLINT_W, GLINT_H);
    glint_save_pos(app, &window);
    emit_glint_cfg(app, false);
    true
}

/// Double-click dock toggle (Python `ISL.toggle_dock`): docked -> float,
/// floating -> dock to the top centre. No-op for the sidebar, while
/// dragging, inside the grace period, or with no visible window.
fn glint_toggle_dock(app: &AppHandle) {
    let Some(window) = glint_window(app) else {
        return;
    };
    let state: State<AppState> = app.state();
    let g = &state.glint;
    if g.style.lock().unwrap().as_str() == "sidebar" {
        return;
    }
    if *g.dragging.lock().unwrap() {
        return;
    }
    if let Some(until) = *g.grace_until.lock().unwrap() {
        if Instant::now() < until {
            return; // just opened/collapsed: wait, so a double-click cannot flip twice
        }
    }
    if !window.is_visible().unwrap_or(false) {
        return;
    }
    if *g.dock.lock().unwrap() {
        glint_undock(app);
    } else {
        glint_dock_top(app);
    }
}

/// End of a preview (Python `ISL.preview_end`, runs 3.2 s after
/// `glint_preview`): pinned -> just forget the saved spot; otherwise
/// collapse, then restore the floating spot the preview docked away from.
/// A newer preview (generation bump) cancels this timer.
fn glint_preview_end(app: AppHandle, gen: u64) {
    std::thread::sleep(Duration::from_millis(3200));
    {
        let state: State<AppState> = app.state();
        if *state.glint.preview_gen.lock().unwrap() != gen {
            return;
        }
        if *state.glint.pinned.lock().unwrap() {
            *state.glint.preview_pos.lock().unwrap() = None;
            *state.glint.preview_until.lock().unwrap() = None;
            return;
        }
        *state.glint.preview_until.lock().unwrap() = None;
    }
    glint_collapse_inner(&app);
    let pos = {
        let state: State<AppState> = app.state();
        let v = state.glint.preview_pos.lock().unwrap().take();
        v
    };
    if let Some((x, y)) = pos {
        let Some(window) = glint_window(&app) else {
            return;
        };
        if window.is_visible().unwrap_or(false) {
            let state: State<AppState> = app.state();
            let g = &state.glint;
            *g.dock.lock().unwrap() = false;
            *g.collapsed.lock().unwrap() = false;
            *g.full_pos.lock().unwrap() = Some((x, y));
            *g.grace_until.lock().unwrap() = Some(Instant::now() + Duration::from_millis(1200));
            glint_set_rect(&window, x, y, GLINT_W, GLINT_H);
            glint_save_pos(&app, &window);
            emit_glint_cfg(&app, false);
        }
    }
}

/// Show the main window and bring it forward (Python `Api.front`).
/// P4: re-creates the window when it was destroyed (tray RAM trick).
fn front_main(app: &AppHandle) {
    show_main_window(app);
}

// ---------------------------------------------------------------------------
// P3 — global hotkeys (tauri-plugin-global-shortcut) + updater.
//
// Python ran hotkeys on a dedicated Win32 worker thread (`hotkey_worker`)
// with NO supervisor (review finding M3): any exception in
// `hk_register_all()` killed the thread and ALL 17 hotkeys died silently
// until restart. This port is the opposite shape on purpose:
//   * registration is a plain function (`hotkey_register_all`) called from
//     setup and from the hotkey commands — there is no worker thread to
//     die, and every single shortcut is attempted inside its own
//     error-isolated step (a `match` per shortcut, never `?` across the
//     loop), so one bad binding can never take the other 16 down;
//   * every attempt's outcome is recorded in `AppState.hotkeys_ok` and
//     returned to the caller as a per-action report, and any failure is
//     also emitted as `fw:hotkey-failed` — a refused binding is visible,
//     never a silent no-op;
//   * a failed re-register never leaves a stale registration behind:
//     register-all always starts with `unregister_all()`, and
//     `hotkey_set` rolls back to the previous binding on Windows refusal
//     (like Python), instead of leaving the action unbound.
// The plugin owns the OS registration; this file only decides WHAT to
// register (the effective bindings) and WHAT each press does (dispatch).
// ---------------------------------------------------------------------------

/// The 17 hotkey actions and their defaults — mirrors Python `HK_ACTIONS`
/// (main.py:446–484). Shared by `hotkeys_get`, the effective bindings, and
/// `hotkeys_reset`; the frontend renders its grid from `hotkeys_get`.
const HK_ACTIONS: [(&str, &str); 17] = [
    ("glint", "ctrl+shift+i"),
    ("music_play", "ctrl+alt+space"),
    ("music_next", "ctrl+alt+right"),
    ("music_prev", "ctrl+alt+left"),
    ("pomo_toggle", "ctrl+alt+p"),
    ("pomo_skip", "ctrl+alt+s"),
    ("pomo_reset", "ctrl+alt+r"),
    ("note_add", "ctrl+alt+n"),
    ("amb_toggle", "ctrl+alt+m"),
    ("vol_up", ""),
    ("vol_down", ""),
    ("vol_mute", ""),
    ("glint_next", ""),
    ("glint_prev", ""),
    ("glint_dock", ""),
    ("main_toggle", ""),
    ("glint_style", "ctrl+alt+g"),
];

/// A parsed hotkey string: the plugin `Modifiers` + `Code` to register,
/// plus whether the key is an F-key (Python's `hotkey_set` allows a bare
/// F1–F24 with no modifier; anything else needs Ctrl/Alt/Shift/Win).
struct ParsedHotkey {
    mods: Modifiers,
    code: Code,
    is_f: bool,
}

/// Key name (lowercase, no spaces) -> plugin `Code`. Mirrors Python
/// `_vk_name_map` (main.py:1536–1544): a–z, 0–9, space, the named keys,
/// F1–F24. Unknown names return None (Python ignored them the same way —
/// a part that is neither a modifier nor a known key leaves `vk` unset).
fn code_from_name(name: &str) -> Option<Code> {
    Some(match name {
        "a" => Code::KeyA,
        "b" => Code::KeyB,
        "c" => Code::KeyC,
        "d" => Code::KeyD,
        "e" => Code::KeyE,
        "f" => Code::KeyF,
        "g" => Code::KeyG,
        "h" => Code::KeyH,
        "i" => Code::KeyI,
        "j" => Code::KeyJ,
        "k" => Code::KeyK,
        "l" => Code::KeyL,
        "m" => Code::KeyM,
        "n" => Code::KeyN,
        "o" => Code::KeyO,
        "p" => Code::KeyP,
        "q" => Code::KeyQ,
        "r" => Code::KeyR,
        "s" => Code::KeyS,
        "t" => Code::KeyT,
        "u" => Code::KeyU,
        "v" => Code::KeyV,
        "w" => Code::KeyW,
        "x" => Code::KeyX,
        "y" => Code::KeyY,
        "z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "space" => Code::Space,
        "left" => Code::ArrowLeft,
        "up" => Code::ArrowUp,
        "right" => Code::ArrowRight,
        "down" => Code::ArrowDown,
        "home" => Code::Home,
        "end" => Code::End,
        "pageup" => Code::PageUp,
        "pagedown" => Code::PageDown,
        "insert" => Code::Insert,
        "delete" => Code::Delete,
        "enter" => Code::Enter,
        "tab" => Code::Tab,
        "backspace" => Code::Backspace,
        "f1" => Code::F1,
        "f2" => Code::F2,
        "f3" => Code::F3,
        "f4" => Code::F4,
        "f5" => Code::F5,
        "f6" => Code::F6,
        "f7" => Code::F7,
        "f8" => Code::F8,
        "f9" => Code::F9,
        "f10" => Code::F10,
        "f11" => Code::F11,
        "f12" => Code::F12,
        "f13" => Code::F13,
        "f14" => Code::F14,
        "f15" => Code::F15,
        "f16" => Code::F16,
        "f17" => Code::F17,
        "f18" => Code::F18,
        "f19" => Code::F19,
        "f20" => Code::F20,
        "f21" => Code::F21,
        "f22" => Code::F22,
        "f23" => Code::F23,
        "f24" => Code::F24,
        _ => return None,
    })
}

/// Plugin `Code` -> display name, mirroring Python `hotkey_to_string`'s
/// key rendering (main.py:1570–1576): letters/digits upper-case, "Space",
/// "PageUp"/"PageDown", the named keys capitalised ("Left", "Enter"...).
fn code_to_name(code: Code) -> &'static str {
    match code {
        Code::KeyA => "A",
        Code::KeyB => "B",
        Code::KeyC => "C",
        Code::KeyD => "D",
        Code::KeyE => "E",
        Code::KeyF => "F",
        Code::KeyG => "G",
        Code::KeyH => "H",
        Code::KeyI => "I",
        Code::KeyJ => "J",
        Code::KeyK => "K",
        Code::KeyL => "L",
        Code::KeyM => "M",
        Code::KeyN => "N",
        Code::KeyO => "O",
        Code::KeyP => "P",
        Code::KeyQ => "Q",
        Code::KeyR => "R",
        Code::KeyS => "S",
        Code::KeyT => "T",
        Code::KeyU => "U",
        Code::KeyV => "V",
        Code::KeyW => "W",
        Code::KeyX => "X",
        Code::KeyY => "Y",
        Code::KeyZ => "Z",
        Code::Digit0 => "0",
        Code::Digit1 => "1",
        Code::Digit2 => "2",
        Code::Digit3 => "3",
        Code::Digit4 => "4",
        Code::Digit5 => "5",
        Code::Digit6 => "6",
        Code::Digit7 => "7",
        Code::Digit8 => "8",
        Code::Digit9 => "9",
        Code::Space => "Space",
        Code::ArrowLeft => "Left",
        Code::ArrowUp => "Up",
        Code::ArrowRight => "Right",
        Code::ArrowDown => "Down",
        Code::Home => "Home",
        Code::End => "End",
        Code::PageUp => "PageUp",
        Code::PageDown => "PageDown",
        Code::Insert => "Insert",
        Code::Delete => "Delete",
        Code::Enter => "Enter",
        Code::Tab => "Tab",
        Code::Backspace => "Backspace",
        Code::F1 => "F1",
        Code::F2 => "F2",
        Code::F3 => "F3",
        Code::F4 => "F4",
        Code::F5 => "F5",
        Code::F6 => "F6",
        Code::F7 => "F7",
        Code::F8 => "F8",
        Code::F9 => "F9",
        Code::F10 => "F10",
        Code::F11 => "F11",
        Code::F12 => "F12",
        Code::F13 => "F13",
        Code::F14 => "F14",
        Code::F15 => "F15",
        Code::F16 => "F16",
        Code::F17 => "F17",
        Code::F18 => "F18",
        Code::F19 => "F19",
        Code::F20 => "F20",
        Code::F21 => "F21",
        Code::F22 => "F22",
        Code::F23 => "F23",
        Code::F24 => "F24",
        _ => "?",
    }
}

/// Parse a hotkey string like "ctrl+shift+i" — mirrors Python
/// `parse_hotkey` (main.py:1484–1522): lower-cased, spaces stripped,
/// modifiers OR-ed, the last known key part wins, None when no key part
/// resolves. A part that is neither a modifier nor a known key is ignored,
/// exactly like Python (it leaves `vk` untouched).
fn parse_hotkey_str(s: &str) -> Option<ParsedHotkey> {
    let lower = s.to_lowercase().replace(' ', "");
    if lower.is_empty() {
        return None;
    }
    let mut mods = Modifiers::empty();
    let mut code: Option<Code> = None;
    for part in lower.split('+') {
        match part {
            "ctrl" | "control" => mods |= Modifiers::CONTROL,
            "alt" => mods |= Modifiers::ALT,
            "shift" => mods |= Modifiers::SHIFT,
            "win" | "windows" | "meta" | "cmd" => mods |= Modifiers::SUPER,
            _ => {
                if let Some(c) = code_from_name(part) {
                    code = Some(c);
                }
            }
        }
    }
    let code = code?;
    let is_f = matches!(
        code,
        Code::F1
            | Code::F2
            | Code::F3
            | Code::F4
            | Code::F5
            | Code::F6
            | Code::F7
            | Code::F8
            | Code::F9
            | Code::F10
            | Code::F11
            | Code::F12
            | Code::F13
            | Code::F14
            | Code::F15
            | Code::F16
            | Code::F17
            | Code::F18
            | Code::F19
            | Code::F20
            | Code::F21
            | Code::F22
            | Code::F23
            | Code::F24
    );
    Some(ParsedHotkey { mods, code, is_f })
}

/// Canonical display string — mirrors Python `hotkey_to_string`
/// (main.py:1548–1578): modifiers in Ctrl, Shift, Alt, Win order, then the
/// key. "ctrl+shift+i" and "Shift+Ctrl+I" both become "Ctrl+Shift+I", so
/// duplicate checks compare equal strings.
fn hotkey_to_string(mods: Modifiers, code: Code) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if mods.contains(Modifiers::CONTROL) {
        parts.push("Ctrl");
    }
    if mods.contains(Modifiers::SHIFT) {
        parts.push("Shift");
    }
    if mods.contains(Modifiers::ALT) {
        parts.push("Alt");
    }
    if mods.contains(Modifiers::SUPER) {
        parts.push("Win");
    }
    parts.push(code_to_name(code));
    parts.join("+")
}

/// Tolerant state read for hotkey purposes: the state file parsed as a JSON
/// object, or None when it is missing/unreadable/not an object. Unlike
/// `read_state_validated` this never errors — the hotkey path must keep
/// working (with defaults) on a torn file instead of dying like Python's
/// worker did on a non-dict state (M3's most plausible trigger).
fn read_state_map_tolerant(app: &AppHandle) -> Option<serde_json::Map<String, Value>> {
    let text = fs::read_to_string(state_path(app)).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .as_object()
        .cloned()
}

/// The effective binding for one action — mirrors Python `hk_string`
/// (main.py:1582–1602): the user's `hks` entry wins, then the legacy
/// single `hk` string for the Glint action only, then the default. The
/// result is canonicalised (`hotkey_to_string`) so the frontend grid and
/// the registered bindings always agree; an unparseable value means
/// "unbound" (""), never a crash.
fn hk_effective(action: &str, map: &Option<serde_json::Map<String, Value>>) -> String {
    let raw: Option<String> = map
        .as_ref()
        .and_then(|m| m.get("hks"))
        .and_then(|v| v.as_object())
        .and_then(|h| h.get(action))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            if action == "glint" {
                map.as_ref()
                    .and_then(|m| m.get("hk"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            } else {
                None
            }
        })
        .or_else(|| {
            HK_ACTIONS
                .iter()
                .find(|(a, _)| *a == action)
                .map(|(_, d)| d.to_string())
        });
    raw.as_deref()
        .and_then(parse_hotkey_str)
        .map(|p| hotkey_to_string(p.mods, p.code))
        .unwrap_or_default()
}

/// Effective bindings for all 17 actions, in `HK_ACTIONS` order.
fn effective_bindings(app: &AppHandle) -> Vec<(String, String)> {
    let map = read_state_map_tolerant(app);
    HK_ACTIONS
        .iter()
        .map(|(action, _)| (action.to_string(), hk_effective(action, &map)))
        .collect()
}

/// Whether Glint is on in state.json (Python `isl_on`). Missing/unreadable
/// state means off.
fn isl_on(app: &AppHandle) -> bool {
    read_state_map_tolerant(app)
        .and_then(|m| m.get("isl").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

/// Outcome of one supervised register-all pass.
struct RegisterReport {
    /// True when every non-empty binding registered.
    ok: bool,
    failed: Vec<Value>,
    /// Set when state.json itself was unreadable — the bindings then fell
    /// back to defaults, so registration still ran instead of dying (M3).
    state_error: Option<String>,
}

/// M3 SUPERVISION — the supervised register-all.
///
/// Every shortcut is attempted in its own error-isolated step: the loop
/// body never uses `?`, so a failure (unparseable string, OS refusal
/// because another app owns the combo, plugin error) only records that
/// action in `failed` and moves on to the next one. It always starts by
/// unregistering everything, so a failed re-register can never leave a
/// stale/dead registration behind. While suspended it registers nothing
/// (all actions report None). Results land in `AppState.hotkeys_ok` /
/// `hotkeys_map` (the handler's lookup table) and are returned to the
/// caller; any failure is additionally emitted as `fw:hotkey-failed` so
/// it is visible even to callers that ignore the return value.
fn hotkey_register_all(app: &AppHandle) -> RegisterReport {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    let state_error = match read_state_validated(app) {
        Ok(_) => None,
        Err(e) => Some(e),
    };
    let suspended = {
        let state: State<AppState> = app.state();
        let suspended = *state.hotkeys_suspended.lock().unwrap();
        suspended
    };
    let bindings = effective_bindings(app);
    let gs = app.global_shortcut();
    // Start clean: no stale registration survives a re-register, failed or not.
    let _ = gs.unregister_all();
    let mut failed: Vec<Value> = Vec::new();
    let mut ok_map: HashMap<String, Option<bool>> = HashMap::new();
    let mut live: Vec<(Shortcut, String)> = Vec::new();
    if !suspended {
        for (action, text) in &bindings {
            if text.is_empty() {
                ok_map.insert(action.clone(), None);
                continue;
            }
            let Some(parsed) = parse_hotkey_str(text) else {
                ok_map.insert(action.clone(), Some(false));
                failed.push(json!({"action": action, "key": text, "msg": "Không phân tích được phím tắt"}));
                continue;
            };
            let shortcut = Shortcut::new(
                if parsed.mods.is_empty() {
                    None
                } else {
                    Some(parsed.mods)
                },
                parsed.code,
            );
            match gs.register(shortcut) {
                Ok(()) => {
                    ok_map.insert(action.clone(), Some(true));
                    live.push((shortcut, action.clone()));
                }
                Err(e) => {
                    ok_map.insert(action.clone(), Some(false));
                    failed.push(
                        json!({"action": action, "key": text, "msg": e.to_string()}),
                    );
                }
            }
        }
    } else {
        for (action, _) in &bindings {
            ok_map.insert(action.clone(), None);
        }
    }
    {
        let state: State<AppState> = app.state();
        *state.hotkeys_ok.lock().unwrap() = ok_map;
        *state.hotkeys_map.lock().unwrap() = live;
    }
    if !failed.is_empty() {
        let _ = app.emit("fw:hotkey-failed", json!({"failed": failed}));
    }
    RegisterReport {
        ok: failed.is_empty(),
        failed,
        state_error,
    }
}

/// Toggle the main window (Python `toggle_main_window`, main.py:1662–1690):
/// visible + focused + not minimised -> minimise; otherwise show/restore
/// and bring to front. P4: a destroyed window is re-created and shown.
fn toggle_main_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        show_main_window(app);
        return;
    };
    let visible = window.is_visible().unwrap_or(false);
    let minimised = window.is_minimized().unwrap_or(false);
    let focused = window.is_focused().unwrap_or(false);
    if visible && !minimised && focused {
        let _ = window.minimize();
    } else {
        front_main(app);
    }
}

/// Cycle the Glint style (Python `run_hotkey` "glint_style",
/// main.py:1781–1809): island <-> sidebar, turning Glint on first when it
/// is currently off so the result is visible. The style write is the
/// validated RMW (H1-safe); the frontend's Settings switch is kept in sync
/// via `fw:set-glint-style` (its existing `window.setGlintStyle`).
fn glint_style_cycle(app: &AppHandle) {
    let current = glint_style(app);
    let new = if current == "sidebar" { "island" } else { "sidebar" };
    let turn_on = !isl_on(app);
    let wrote = update_state(app, |map| {
        map.insert("gs".to_string(), Value::String(new.to_string()));
        if turn_on {
            map.insert("isl".to_string(), Value::Bool(true));
        }
        Ok(true)
    });
    if wrote.is_err() {
        return;
    }
    let _ = emit_to_main(app, "fw:set-glint-style", json!([new, turn_on]));
    if turn_on {
        let _ = glint_show(app);
    } else if glint_window(app).is_some() {
        glint_sync_style(app);
        emit_glint_cfg(app, true);
    }
}

/// Dispatch a pressed global hotkey — the single-process equivalent of
/// Python `run_hotkey` (main.py:1710–1836). Every action reuses an existing
/// behaviour: Glint ops go through the P2 window functions, Pomodoro /
/// notes go through `emit_to_main_recreate` (P4: the window may have been
/// destroyed — Python opened the app for these too), music / volume /
/// ambient go through the P4 routes (frontend-owned while the window is
/// alive, rodio-backend-owned once it is destroyed — no silent no-op
/// either way).
fn dispatch_hotkey(app: &AppHandle, action: &str) {
    match action {
        "glint" => {
            let on = !isl_on(app);
            let _ = island(app.clone(), on);
        }
        "music_play" => {
            mp_key_route(app, "play");
        }
        "music_next" => {
            mp_key_route(app, "next");
        }
        "music_prev" => {
            mp_key_route(app, "prev");
        }
        "pomo_toggle" => {
            emit_to_main_recreate(app, "fw:pomo-toggle", Value::Null);
        }
        "pomo_skip" => {
            emit_to_main_recreate(app, "fw:pomo-skip", Value::Null);
        }
        "pomo_reset" => {
            emit_to_main_recreate(app, "fw:pomo-reset", Value::Null);
        }
        "note_add" => {
            emit_to_main_recreate(app, "fw:note-add", Value::Null);
        }
        "amb_toggle" => {
            amb_toggle_route(app);
        }
        "vol_up" => {
            vol_route(app, "up");
        }
        "vol_down" => {
            vol_route(app, "down");
        }
        "vol_mute" => {
            vol_route(app, "mute");
        }
        "glint_next" | "glint_prev" => {
            // Python only navigates when Glint is visible.
            let visible = glint_window(app)
                .map(|w| w.is_visible().unwrap_or(false))
                .unwrap_or(false);
            if visible {
                let dir = if action == "glint_next" { 1 } else { -1 };
                let _ = emit_to_window(app, "glint", "fw:glint-go", json!(dir));
            }
        }
        "glint_dock" => {
            glint_toggle_dock(app);
        }
        "main_toggle" => {
            toggle_main_window(app);
        }
        "glint_style" => {
            glint_style_cycle(app);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// P3 — updater (latest.json flow, NOT the Tauri plugin updater: its
// minisign format is incompatible with the author's manifest).
//
// H3 FIX (mandatory): the manifest's `sha256` is REQUIRED. Python ran the
// downloaded exe with no check at all when the field was missing
// (`if info["sha256"] and ...`); here a missing, malformed, or mismatched
// hash refuses to run anything. The download is also size-capped (a
// truncated/absurd download is refused, not executed), the version string
// is sanitised before it touches a filename, and the hash is verified over
// the exact bytes downloaded before anything executes.
// ---------------------------------------------------------------------------

/// Max installer download, bytes — the Python installer is ~26–28 MB, so
/// 200 MB leaves ample headroom while refusing absurd downloads outright.
const UPDATE_MAX_BYTES: u64 = 200 * 1024 * 1024;

/// `"1.2"` -> (1, 2, 0) — mirrors Python `_ver` (main.py:5547–5559).
fn ver_tuple(s: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = s.trim().trim_start_matches(['v', 'V']).split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut nums = [0u64; 3];
    for (i, p) in parts.iter().enumerate() {
        nums[i] = p.parse::<u64>().ok()?;
    }
    Some((nums[0], nums[1], nums[2]))
}

/// Lowercase hex SHA-256 of `bytes` (no `hex` crate needed for 32 bytes).
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in hash {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Fetch `UPDATE_URL`, parse the manifest, download the installer, and
/// verify its SHA-256 — returning (version, verified temp path) on success.
///
/// Runs on a plain `std::thread` (see `update_install`): reqwest's
/// blocking client builds its own runtime, which must never be created
/// inside Tauri's async runtime.
fn update_fetch_and_verify() -> Result<(String, PathBuf), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(format!("FocusWind/{}", APP_VERSION))
        .build()
        .map_err(|e| e.to_string())?;
    let manifest_text = client
        .get(UPDATE_URL)
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .map_err(|e| e.to_string())?;
    let manifest: Value = serde_json::from_str(&manifest_text)
        .map_err(|e| format!("latest.json không đọc được: {}", e))?;
    let version = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let new = ver_tuple(&version).ok_or("latest.json thiếu version hợp lệ")?;
    let cur = ver_tuple(APP_VERSION).unwrap_or((0, 0, 0));
    if new <= cur {
        return Err("Đã là bản mới nhất".to_string());
    }
    let url = manifest
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !url.to_lowercase().starts_with("https://") {
        return Err("Link tải phải bắt đầu bằng https://".to_string());
    }
    // H3 — sha256 is MANDATORY: missing / malformed / mismatched all refuse.
    let sha = manifest
        .get("sha256")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if sha.is_empty() {
        return Err("Bản cập nhật thiếu mã kiểm tra sha256 — từ chối cài đặt".to_string());
    }
    if !is_hex64(&sha) {
        return Err("Mã sha256 trong latest.json không hợp lệ — từ chối cài đặt".to_string());
    }
    // Safe filename: Python interpolated `version` into the temp name
    // unsanitised; refuse anything that is not a plain version string.
    let safe_ver: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .collect();
    if safe_ver.is_empty() || safe_ver != version {
        return Err("Số phiên bản trong latest.json không hợp lệ".to_string());
    }
    let dest = std::env::temp_dir().join(format!("FocusWind-Setup-{}.exe", safe_ver));
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    if let Some(len) = resp.content_length() {
        if len > UPDATE_MAX_BYTES {
            return Err(format!("Bộ cài quá lớn ({} byte) — từ chối tải", len));
        }
    }
    use std::io::Read;
    let mut buf: Vec<u8> = Vec::new();
    resp.take(UPDATE_MAX_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() as u64 > UPDATE_MAX_BYTES {
        return Err("Bộ cài quá lớn — từ chối tải".to_string());
    }
    // Verify over the EXACT downloaded bytes, before anything executes.
    if sha256_hex(&buf) != sha {
        let _ = fs::remove_file(&dest);
        return Err("File tải về bị sai mã kiểm tra (sha256)".to_string());
    }
    fs::write(&dest, &buf).map_err(|e| e.to_string())?;
    Ok((version, dest))
}

/// Windows-only .lnk creation via IShellLink (COM) — the no-new-crate
/// replacement for Python's WScript.Shell PowerShell helper (`create_lnk`,
/// main.py:1244–1268). Target = the running exe (Python `launch_target`:
/// the frozen exe, no args), working dir = the exe's folder, icon =
/// exe,0, description "Focus Wind".
///
/// UNVERIFIED: there is no Windows build/run in this sandbox, so this
/// COM code has never compiled or run on Windows — it is gated with
/// #[cfg(windows)] so Linux `cargo check` never sees it. CI + Ethan's
/// live test are the only verification route.
#[cfg(windows)]
fn create_lnk_windows(exe: &Path, dest: &Path) -> Result<(), String> {
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
        IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let exe_s = exe.to_string_lossy().into_owned();
    let dir_s = exe
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dest_s = dest.to_string_lossy().into_owned();
    let exe_w = wide(&exe_s);
    let dir_w = wide(&dir_s);
    let dest_w = wide(&dest_s);
    let desc_w = wide("Focus Wind");
    unsafe {
        // S_FALSE (already initialised on this thread) is fine — ignore.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        link.SetPath(PCWSTR::from_raw(exe_w.as_ptr()))
            .map_err(|e| e.to_string())?;
        link.SetWorkingDirectory(PCWSTR::from_raw(dir_w.as_ptr()))
            .map_err(|e| e.to_string())?;
        link.SetIconLocation(PCWSTR::from_raw(exe_w.as_ptr()), 0)
            .map_err(|e| e.to_string())?;
        link.SetDescription(PCWSTR::from_raw(desc_w.as_ptr()))
            .map_err(|e| e.to_string())?;
        let persist: IPersistFile = link.cast().map_err(|e| e.to_string())?;
        persist
            .Save(PCWSTR::from_raw(dest_w.as_ptr()), true.into())
            .map_err(|e| e.to_string())?;
    }
    if !dest.is_file() {
        return Err("Không tạo được shortcut".to_string());
    }
    Ok(())
}



// ---------------------------------------------------------------------------
// P4 — rodio audio engine + WinRT media session.
//
// Python played music and ambient sounds with HTML5 <audio> in the main
// WebView2 window, so closing the window killed the sound; the media
// session (Spotify/YouTube now-playing + media keys) came from `winrt`.
// This port moves ALL sound production into the Rust backend (rodio):
//   * one music Sink + one Sink per ambient key, sharing a single
//     OutputStream held in AppState — the stream (and the sinks) live in
//     the Rust process, NOT in any window, so music and ambient sounds
//     keep playing after the main WebView2 window is destroyed (tray
//     mode) and keep their state across a window re-create;
//   * the frontend's MA (music player) and A (ambient engine) keep every
//     UI behaviour, state shape and string, but their transport is now
//     Tauri commands (audio_*): the <audio> elements are gone, there is
//     exactly one live audio path, and the frontend still reports mp_now
//     (music_now.json) exactly as before;
//   * media()/key() keep Python's priority (press_media/mp_active): the
//     in-app (rodio) player wins when it is playing, or when it was
//     paused <10 min ago and no external session is playing; otherwise
//     the external SMTC session wins (Windows-only WinRT, UNVERIFIED);
//     the keybd_event media-key fallback is the last resort (Windows).
// ---------------------------------------------------------------------------

/// The 6 ambient keys, exactly the frontend's `A` table (index.html).
/// The frontend only ever sends the KEY (never a path — no string
/// interpolation into anything, L4); the backend resolves the file.
const AMB_KEYS: [&str; 6] = ["city", "typing", "fire", "wind", "rain", "lofi"];

/// Lazily create (and keep) the single OutputStream + handle.
///
/// cpal's `Stream` — inside rodio's `OutputStream` — is deliberately
/// `!Send`/`!Sync` on EVERY platform (cpal marks it so for consistent
/// behaviour), so the stream can never live in AppState (Tauri requires
/// managed state to be Send + Sync). Instead a dedicated guardian thread
/// creates the stream, hands the (Send) handle back over a channel, and
/// then parks forever holding the stream alive for the life of the
/// process. The handle alone is enough to create Sinks on any thread;
/// only the stream itself is thread-bound. A machine with no audio device
/// fails here, honestly, instead of at startup — and a guardian that
/// exited (it only exits on error) is retried on the next call.
fn audio_handle(app: &AppHandle) -> Result<rodio::OutputStreamHandle, String> {
    let state: State<AppState> = app.state();
    if let Some(handle) = state.audio.handle.lock().unwrap().as_ref() {
        return Ok(handle.clone());
    }
    let init_guard = state.audio.stream_init.lock().unwrap();
    // Re-check after acquiring the init lock (another thread may have
    // finished while we waited).
    if let Some(handle) = state.audio.handle.lock().unwrap().as_ref() {
        return Ok(handle.clone());
    }
    {
        // A previous guardian exited (it only exits on error): drop it so
        // this call retries instead of reporting a stale failure forever.
        // A guardian that is still starting up belongs to another thread
        // racing this one — wait for its handle instead of spawning a
        // second stream.
        let mut guard = state.audio.stream_guard.lock().unwrap();
        if let Some(jh) = guard.as_ref() {
            if jh.is_finished() {
                *guard = None;
            } else {
                drop(guard);
                drop(init_guard);
                for _ in 0..500 {
                    if let Some(handle) = state.audio.handle.lock().unwrap().as_ref() {
                        return Ok(handle.clone());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                return Err("Âm thanh chưa sẵn sàng, thử lại".to_string());
            }
        }
    }
    let (tx, rx) = std::sync::mpsc::channel::<Result<rodio::OutputStreamHandle, String>>();
    let jh = std::thread::spawn(move || {
        match rodio::OutputStream::try_default() {
            Ok((_stream, handle)) => {
                let _ = tx.send(Ok(handle));
                // Keep `_stream` alive for the life of the process: park
                // forever on the thread that created it.
                loop {
                    std::thread::park();
                }
            }
            Err(e) => {
                let _ = tx.send(Err(e.to_string()));
            }
        }
    });
    *state.audio.stream_guard.lock().unwrap() = Some(jh);
    drop(init_guard);
    let handle = rx
        .recv()
        .map_err(|_| "Không nhận được audio stream".to_string())??;
    *state.audio.handle.lock().unwrap() = Some(handle.clone());
    Ok(handle)
}

/// File stem without extension — the frontend's mpName() (basename minus
/// extension), used for the now-playing title when the backend reports a
/// track on its own (tray mode).
fn track_title(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Decode one audio file. The File must stay open for the decoder's
/// lifetime, so the decoder owns the BufReader<File>.
fn music_decoder(
    path: &str,
) -> Result<(rodio::Decoder<std::io::BufReader<std::fs::File>>, Duration), String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let reader = std::io::BufReader::new(file);
    let decoder = rodio::Decoder::new(reader).map_err(|e| e.to_string())?;
    let dur = decoder.total_duration().unwrap_or_default();
    Ok((decoder, dur))
}

/// Snapshot of the music player for `audio_status` and the frontend MA
/// proxy poller: {path, title, playing, pos, dur, vol, muted, rp, ended}.
/// pos/dur are seconds (float); dur is 0 when unknown. For repeat-one
/// the position wraps at the track length so the seek bar does not run
/// past 100%.
fn music_status_value(app: &AppHandle) -> Value {
    let state: State<AppState> = app.state();
    let music = state.audio.music.lock().unwrap();
    let (playing, mut pos) = match music.sink.as_ref() {
        Some(sink) => {
            let playing = !sink.is_paused() && !sink.empty();
            (playing, sink.get_pos().as_secs_f64())
        }
        None => (false, 0.0),
    };
    let dur = music.dur.as_secs_f64();
    if music.repeat == 2 && dur > 0.0 {
        pos %= dur;
    } else if dur > 0.0 {
        pos = pos.min(dur);
    }
    json!({
        "path": music.path,
        "title": music.path.as_deref().map(track_title).unwrap_or_default(),
        "playing": playing,
        "pos": pos,
        "dur": dur,
        "vol": music.vol,
        "muted": music.muted,
        "rp": music.repeat,
        "ended": music.ended,
    })
}

/// Apply the stored music volume/mute to the sink (effective volume =
/// 0 when muted, else vol/100). Called after any vol/mute change.
fn music_apply_volume(app: &AppHandle) {
    let state: State<AppState> = app.state();
    let music = state.audio.music.lock().unwrap();
    let vol = if music.muted { 0.0 } else { music.vol / 100.0 };
    if let Some(sink) = music.sink.as_ref() {
        sink.set_volume(vol);
    }
}

/// Load `path` into the music sink and start playing. `queue`/`index`
/// mirror the frontend's current playlist so the backend can advance on
/// its own in tray mode; `rp` is the frontend's repeat mode. Replaces
/// any current track (clear + append on the one session sink — clear()
/// also pauses, so play() is called explicitly after).
fn music_play_track(
    app: &AppHandle,
    path: &str,
    queue: Vec<String>,
    index: usize,
    rp: u8,
) -> Result<Value, String> {
    let handle = audio_handle(app)?;
    let (decoder, dur) = music_decoder(path)?;
    let state: State<AppState> = app.state();
    let mut music = state.audio.music.lock().unwrap();
    if music.sink.is_none() {
        music.sink = Some(rodio::Sink::try_new(&handle).map_err(|e| e.to_string())?);
    }
    {
        let sink = music.sink.as_ref().unwrap();
        sink.clear();
        if rp == 2 {
            sink.append(decoder.repeat_infinite());
        } else {
            sink.append(decoder);
        }
        let vol = if music.muted { 0.0 } else { music.vol / 100.0 };
        sink.set_volume(vol);
        sink.play();
    }
    music.path = Some(path.to_string());
    music.queue = queue;
    music.index = index;
    music.repeat = rp.min(2);
    music.dur = dur;
    music.ended = false;
    music.paused_since = None;
    drop(music);
    Ok(music_status_value(app))
}

/// Advance the backend queue (next: +1, prev: -1) with the frontend's
/// mpNext/mpPrev semantics: prev seeks to 0 when >3 s into the track,
/// otherwise steps back with wrap-around; next wraps around (except
/// repeat 0 at the end of the list, which stops instead of wrapping).
/// Called by audio_next/audio_prev and by the watcher thread (tray mode
/// only). Returns false when there is nothing to advance to.
fn music_advance(app: &AppHandle, dir: i32) -> Result<bool, String> {
    let (queue, index, repeat, path, pos) = {
        let state: State<AppState> = app.state();
        let music = state.audio.music.lock().unwrap();
        let pos = music
            .sink
            .as_ref()
            .map(|s| s.get_pos())
            .unwrap_or_default();
        (
            music.queue.clone(),
            music.index,
            music.repeat,
            music.path.clone(),
            pos,
        )
    };
    if queue.is_empty() || path.is_none() {
        return Ok(false);
    }
    if dir < 0 && pos > Duration::from_secs(3) {
        // mpPrev: >3 s in -> restart the current track.
        let state: State<AppState> = app.state();
        if let Some(sink) = state.audio.music.lock().unwrap().sink.as_ref() {
            let _ = sink.try_seek(Duration::ZERO);
        }
        return Ok(true);
    }
    let len = queue.len();
    let next = if dir < 0 {
        (index + len - 1) % len
    } else {
        (index + 1) % len
    };
    if dir > 0 && repeat == 0 && next == 0 {
        // Repeat off and the last track finished: stop, do not wrap.
        return Ok(false);
    }
    let next_path = queue[next].clone();
    music_play_track(app, &next_path, queue, next, repeat)?;
    Ok(true)
}

/// Refresh music_now.json from the backend's own player state (title =
/// file stem, artist = the playlist name from the last frontend mp_now
/// report, playing = live sink state, t = now). Used when the backend
/// changes the track or the playing state on its own (tray-mode
/// next/prev/auto-advance, media-key fallback) — while the window is
/// alive the frontend's mpNow() does this instead, so this never fights
/// it. Also mirrors the value into AppState.mp_now for media().
fn music_sync_mp_now(app: &AppHandle) {
    let state: State<AppState> = app.state();
    let (path, playing) = {
        let music = state.audio.music.lock().unwrap();
        let playing = music
            .sink
            .as_ref()
            .map(|s| !s.is_paused() && !s.empty())
            .unwrap_or(false);
        (music.path.clone(), playing)
    };
    let stored = match &path {
        Some(p) => {
            let title = track_title(p);
            // Artist = playlist name from the last frontend report; the
            // queue came from that same playlist, so it stays right
            // across a backend-only advance.
            let artist = state
                .mp_now
                .lock()
                .unwrap()
                .get("artist")
                .and_then(|a| a.as_str())
                .unwrap_or("")
                .to_string();
            let now = std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            json!({"title": title, "artist": artist, "src": "Focus Wind", "playing": playing, "t": now})
        }
        None => Value::Object(Default::default()),
    };
    *state.mp_now.lock().unwrap() = stored.clone();
    if let Ok(text) = serde_json::to_string(&stored) {
        let _ = atomic_write(&mp_now_path(app), text.as_bytes());
    }
}

/// Background auto-advance: rodio has no on-ended callback, so a thread
/// polls the music sink every 250 ms. When the current track ends
/// naturally (sink empty, not paused, track loaded):
///   * main window alive -> only latch `ended`; the frontend poller turns
///     it into onended and advances itself (mpNext) — the backend must
///     NOT advance too, or a track would be skipped;
///   * main window destroyed (tray mode) -> advance here, per the repeat
///     mode, and refresh music_now.json so Glint stays correct.
/// The thread is spawned once in setup(); it never touches the frontend
/// except through the shared music state and music_now.json.
fn audio_watch_loop(app: AppHandle) {
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let finished = {
            let state: State<AppState> = app.state();
            let music = state.audio.music.lock().unwrap();
            match music.sink.as_ref() {
                Some(sink) => {
                    music.path.is_some() && !music.ended && !sink.is_paused() && sink.empty()
                }
                None => false,
            }
        };
        if !finished {
            continue;
        }
        if app.get_webview_window("main").is_some() {
            // Frontend owns advancement: latch `ended` for its poller.
            let state: State<AppState> = app.state();
            state.audio.music.lock().unwrap().ended = true;
            continue;
        }
        // Tray mode: advance here. Repeat-one never empties (the source
        // loops forever), so this only fires for repeat 0/1.
        match music_advance(&app, 1) {
            Ok(true) => {
                music_sync_mp_now(&app);
            }
            _ => {
                // End of list (repeat 0) or nothing to play: latch ended
                // and report stopped so Glint/media() stop showing play.
                let state: State<AppState> = app.state();
                state.audio.music.lock().unwrap().ended = true;
                music_sync_mp_now(&app);
            }
        }
    }
}

/// Resolve an ambient mp3 to a real file. The frontend only ever sends
/// the KEY, and the backend finds the file:
///   1. the bundled resources dir (tauri.conf `bundle.resources` copies
///      frontend/sounds/*.mp3 into the installed app's resources — the
///      layout there may be sounds/ or frontend/sounds/ or
///      _up_/frontend/sounds/ depending on the bundler, so all are tried);
///   2. next to the running exe / its frontend dir (dev layout:
///      target/debug/focus-wind -> ../../frontend/sounds);
///   3. the working directory's frontend/sounds (cargo-run layout).
/// The first existing file wins; None when the install is missing the
/// sounds (the caller then reports it instead of playing silence).
fn amb_file(app: &AppHandle, key: &str) -> Option<PathBuf> {
    if !AMB_KEYS.contains(&key) {
        return None;
    }
    let file = format!("{}.mp3", key);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(res) = app.path().resource_dir() {
        candidates.push(res.join("sounds").join(&file));
        candidates.push(res.join("frontend").join("sounds").join(&file));
        candidates.push(
            res.join("_up_")
                .join("frontend")
                .join("sounds")
                .join(&file),
        );
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("sounds").join(&file));
            candidates.push(dir.join("..").join("frontend").join("sounds").join(&file));
            candidates.push(
                dir.join("..")
                    .join("..")
                    .join("frontend")
                    .join("sounds")
                    .join(&file),
            );
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("frontend").join("sounds").join(&file));
        candidates.push(cwd.join("sounds").join(&file));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Pause/resume ALL ambient sinks (the backend half of the frontend's
/// ambToggle / ambResume). The sinks are paused, not destroyed, so
/// resume continues where it stopped — exactly like the old <audio>
/// pause. Shared by the audio_amb_pause command and the hotkey route.
fn audio_amb_pause_inner(app: &AppHandle, paused: bool) -> Result<(), String> {
    let state: State<AppState> = app.state();
    *state.audio.amb_paused.lock().unwrap() = paused;
    let amb = state.audio.amb.lock().unwrap();
    for sink in amb.values() {
        if paused {
            sink.pause();
        } else {
            sink.play();
        }
    }
    Ok(())
}

/// The in-app player report for media(): the live rodio state when a
/// track is loaded, else the music_now.json file (Python _get_mp_now
/// reads the file too — a previous session's track stays visible for
/// 2h). All optional fields are read with .get()/.and_then() — never
/// indexed directly (backend review L2).
fn audio_in_app_report(app: &AppHandle) -> Option<Value> {
    let state: State<AppState> = app.state();
    let has_track = state.audio.music.lock().unwrap().path.is_some();
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if has_track {
        let status = music_status_value(app);
        let title = status
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        if title.is_empty() {
            return None;
        }
        let artist = state
            .mp_now
            .lock()
            .unwrap()
            .get("artist")
            .and_then(|a| a.as_str())
            .unwrap_or("")
            .to_string();
        let playing = status
            .get("playing")
            .and_then(|p| p.as_bool())
            .unwrap_or(false);
        return Some(
            json!({"title": title, "artist": artist, "src": "Focus Wind", "playing": playing, "t": now}),
        );
    }
    // No live track: the file, with the 2h TTL (Python _get_mp_now).
    let text = read_text_or(&mp_now_path(app), "{}");
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let title = v
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    if title.is_empty() {
        return None;
    }
    let t = v.get("t").and_then(|t| t.as_f64()).unwrap_or(0.0);
    if now - t > MP_NOW_TTL_SECS as f64 {
        return None;
    }
    Some(v)
}

/// External now-playing (Windows SMTC) or None. Non-Windows: always None
/// — the in-app player is then the only source, exactly like P0 media().
#[cfg(windows)]
fn external_now_playing() -> Option<Value> {
    smtc_now_playing()
}
#[cfg(not(windows))]
fn external_now_playing() -> Option<Value> {
    None
}

/// Toggle play/pause on the rodio player (the backend half of the
/// frontend's mpToggle). Err when nothing is loaded.
fn audio_toggle(app: &AppHandle) -> Result<(), String> {
    let state: State<AppState> = app.state();
    let mut music = state.audio.music.lock().unwrap();
    if music.path.is_none() {
        return Err("Chưa có bài hát nào đang phát".to_string());
    }
    let Some(sink) = music.sink.as_ref() else {
        return Err("Chưa có bài hát nào đang phát".to_string());
    };
    if sink.is_paused() {
        sink.play();
        music.paused_since = None;
    } else {
        sink.pause();
        music.paused_since = Some(std::time::SystemTime::now());
    }
    Ok(())
}

/// Python press_media (main.py:1606-1630), adapted: the "main window"
/// condition is gone — the in-app player is now the rodio backend, which
/// plays with the window destroyed, so "in-app" means "the rodio player
/// has a track". In-app wins when playing, or when paused <10 min ago
/// and no external session is playing; else the external SMTC session
/// (Windows); else the media-key fallback (Windows). On Linux the
/// fallbacks do not exist, so a press with no in-app track is an error.
/// No name is ever interpolated into JS (the L4 hole is closed by
/// construction — control goes through rodio / WinRT, never eval).
fn press_media(app: &AppHandle, name: &str) -> Result<(), String> {
    if mp_active(app) {
        let r = match name {
            "play" => audio_toggle(app),
            "next" => music_advance(app, 1).map(|_| ()),
            "prev" => music_advance(app, -1).map(|_| ()),
            _ => return Err(format!("Phím media không hợp lệ: {}", name)),
        };
        // The backend changed the playing state on its own: refresh
        // music_now.json so Glint/media() stay correct in tray mode.
        if r.is_ok() {
            music_sync_mp_now(app);
        }
        return r;
    }
    #[cfg(windows)]
    {
        if smtc_media_control(name) {
            return Ok(());
        }
        smtc_keybd_media(name);
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err("Không có trình phát nào đang chạy để điều khiển".to_string())
    }
}

/// Python mp_active (main.py:1632-1638): the in-app player is the current
/// music source when it has a track and is playing, or was paused less
/// than 10 minutes ago while no external session is playing. The 10-min
/// clock runs from the last play/pause/load (the backend's own record —
/// the frontend cannot stamp mp_now while the window is destroyed).
fn mp_active(app: &AppHandle) -> bool {
    let state: State<AppState> = app.state();
    let music = state.audio.music.lock().unwrap();
    if music.path.is_none() {
        return false;
    }
    let playing = music
        .sink
        .as_ref()
        .map(|s| !s.is_paused() && !s.empty())
        .unwrap_or(false);
    if playing {
        return true;
    }
    let Some(since) = music.paused_since else {
        return false;
    };
    let recent = std::time::SystemTime::now()
        .duration_since(since)
        .map(|d| d.as_secs() < 600)
        .unwrap_or(false);
    if !recent {
        return false;
    }
    drop(music);
    // External playing? (Windows SMTC; None elsewhere.)
    !external_now_playing()
        .and_then(|m| m.get("playing").and_then(|p| p.as_bool()))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Windows-only SMTC (System Media Transport Controls) via the `windows`
// crate — mirrors Python's now_playing()/media_control()/pick_session()
// (main.py:5153-5375).
//
// UNVERIFIED: there is no Windows build or run in this sandbox, so this
// has never compiled or run on Windows — it is written carefully against
// the windows 0.62 API surface (GlobalSystemMediaTransportControlsSession-
// Manager::RequestAsync + windows_future::Async::join() to block on the
// IAsyncOperation), gated with #[cfg(windows)] so Linux `cargo check`
// never sees it. CI + Ethan's live test (Spotify/YouTube now-playing,
// media keys) are the only verification route.
//
// Deliberate gaps vs Python:
//   * no window-title site guessing (Python's media_source enumerated
//     visible windows to tell YouTube from Chrome): a browser session
//     reports "Chrome"/"Edge"/... as its source instead of the site
//     name. The AUMID -> app-name table below is kept.
//   * no keybd_event fallback for volume keys (press_volume's VK_VOL):
//     rodio has no system-volume control, so volume hotkeys only move
//     the in-app player when the window is gone.
// ---------------------------------------------------------------------------

/// Python is_own (main.py:5253-5261): a session of Focus Wind itself
/// (its WebView2, or the running exe) is not "external music".
#[cfg(windows)]
fn smtc_is_own(aumid: &str) -> bool {
    let a = aumid.to_lowercase();
    if a.is_empty() {
        return false;
    }
    if a.contains("webview2")
        || a.contains("rwindui")
        || a.contains("focuswind")
        || a.contains("focus wind")
    {
        return true;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) {
            let stem = stem.to_lowercase();
            if stem.len() >= 3 && a.contains(&stem) {
                return true;
            }
        }
    }
    false
}

/// Python media_source's APPS table (main.py:5155-5159): AUMID substring
/// -> display name. Falls back to the AUMID's last `!` segment with
/// ".exe" stripped, or None.
#[cfg(windows)]
fn smtc_app_name(aumid: &str) -> Option<String> {
    const APPS: [(&str, &str); 12] = [
        ("spotify", "Spotify"),
        ("brave", "Brave"),
        ("chrome", "Chrome"),
        ("msedge", "Edge"),
        ("edge", "Edge"),
        ("firefox", "Firefox"),
        ("opera", "Opera"),
        ("vivaldi", "Vivaldi"),
        ("coccoc", "Cốc Cốc"),
        ("applemusic", "Apple Music"),
        ("zune", "Media Player"),
        ("vlc", "VLC"),
    ];
    let a = aumid.to_lowercase();
    for (k, n) in APPS {
        if a.contains(k) {
            return Some(n.to_string());
        }
    }
    let last = aumid
        .split('!')
        .last()
        .unwrap_or("")
        .replace(".exe", "")
        .trim()
        .to_string();
    if last.is_empty() {
        None
    } else {
        Some(last)
    }
}

/// Python pick_session (main.py:5265-5293): the current session when it
/// is not our own, else the first playing non-own session, else the first
/// non-own session.
#[cfg(windows)]
fn smtc_pick_session(
    manager: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager,
) -> Option<windows::Media::Control::GlobalSystemMediaTransportControlsSession> {
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus;
    if let Ok(cur) = manager.GetCurrentSession() {
        let aumid = cur
            .SourceAppUserModelId()
            .ok()
            .map(|a| a.to_string())
            .unwrap_or_default();
        if !smtc_is_own(&aumid) {
            return Some(cur);
        }
    }
    let sessions = manager.GetSessions().ok()?;
    let n = sessions.Size().ok()?;
    let mut first: Option<windows::Media::Control::GlobalSystemMediaTransportControlsSession> =
        None;
    for i in 0..n {
        let Ok(s) = sessions.GetAt(i) else {
            continue;
        };
        let aumid = s
            .SourceAppUserModelId()
            .ok()
            .map(|a| a.to_string())
            .unwrap_or_default();
        if smtc_is_own(&aumid) {
            continue;
        }
        if first.is_none() {
            first = Some(s.clone());
        }
        let playing = s
            .GetPlaybackInfo()
            .and_then(|info| info.PlaybackStatus())
            .map(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
            .unwrap_or(false);
        if playing {
            return Some(s);
        }
    }
    first
}

/// Python now_playing (main.py:5297-5339): {title, artist, playing, src,
/// t} for the picked external session, or None. WinRT calls need an
/// initialised apartment on this thread; the Tauri invoke pool does not
/// guarantee one, so MTA is initialised best-effort here (an already
/// initialised thread just reports it and we proceed).
#[cfg(windows)]
fn smtc_now_playing() -> Option<Value> {
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus,
    };
    use windows_future::Async;
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
        );
    }
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .ok()?
        .join()
        .ok()?;
    let session = smtc_pick_session(&manager)?;
    let props = session.TryGetMediaPropertiesAsync().ok()?.join().ok()?;
    let title = props.Title().ok().map(|t| t.to_string()).unwrap_or_default();
    if title.is_empty() {
        return None;
    }
    let artist = props
        .Artist()
        .ok()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let playing = session
        .GetPlaybackInfo()
        .and_then(|info| info.PlaybackStatus())
        .map(|s| s == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
        .unwrap_or(false);
    let aumid = session
        .SourceAppUserModelId()
        .ok()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let src = smtc_app_name(&aumid);
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    Some(json!({"title": title, "artist": artist, "playing": playing, "src": src, "t": now}))
}

/// Python media_control (main.py:5343-5375): TryTogglePlayPauseAsync /
/// TrySkipNextAsync / TrySkipPreviousAsync on the picked session.
/// Returns false when there is no session or the call refuses.
#[cfg(windows)]
fn smtc_media_control(name: &str) -> bool {
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
    use windows_future::Async;
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
        );
    }
    let Ok(manager) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .and_then(|op| op.join())
    else {
        return false;
    };
    let Some(session) = smtc_pick_session(&manager) else {
        return false;
    };
    let op = match name {
        "prev" => session.TrySkipPreviousAsync(),
        "next" => session.TrySkipNextAsync(),
        "play" => session.TryTogglePlayPauseAsync(),
        _ => return false,
    };
    op.and_then(|op| op.join()).unwrap_or(false)
}

/// Last-resort media keys (Python press_media's keybd_event fallback,
/// main.py:1622-1628): VK_MEDIA_PREV_TRACK 0xB1 / PLAY_PAUSE 0xB3 /
/// NEXT_TRACK 0xB0. Sends a bare key press (down + up) so Windows does
/// NOT pop the volume overlay.
#[cfg(windows)]
fn smtc_keybd_media(name: &str) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_MEDIA_NEXT_TRACK,
        VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK,
    };
    let vk: u8 = match name {
        "prev" => VK_MEDIA_PREV_TRACK.0 as u8,
        "next" => VK_MEDIA_NEXT_TRACK.0 as u8,
        _ => VK_MEDIA_PLAY_PAUSE.0 as u8,
    };
    unsafe {
        keybd_event(vk, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(vk, 0, KEYEVENTF_KEYUP, 0);
    }
}

// ---------------------------------------------------------------------------
// P4 — main-window lifecycle (the tray RAM trick) + no-window routing.
//
// P0 created the window from tauri.conf.json and HID it on X (close-to-
// tray). P4 removes the window from tauri.conf.json and builds it here
// instead, so setup() and every re-create path (tray Show / left-click /
// single-instance wake / front()) share ONE helper: same label ("main"),
// same size (1100x720, min 820x560), same geometry restore, same close/
// move/resize handlers. Destroying the WebView2 window on X drops its
// 70-100 MB+ renderer; only the Rust core (tray, Glint, hotkeys, rodio)
// keeps running.
// ---------------------------------------------------------------------------

/// Build the main window on demand (same config as the old tauri.conf
/// windows[0]): title "Focus Wind", 1100x720, min 820x560, resizable.
/// Restores the saved geometry and installs the close/move/resize
/// handlers, so a re-created window behaves exactly like the first one.
fn create_main_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("Focus Wind")
        .inner_size(1100.0, 720.0)
        .min_inner_size(820.0, 560.0)
        .resizable(true)
        .build()
        .map_err(|e| e.to_string())?;
    win_restore(&window, app);
    install_main_handlers(app, &window);
    Ok(window)
}

/// Close/move/resize handlers for the main window, installed by
/// create_main_window so a re-created window gets them too (a fresh
/// window has none).
fn install_main_handlers(app: &AppHandle, window: &WebviewWindow) {
    let app_handle = app.clone();
    window.on_window_event(move |event| match event {
        tauri::WindowEvent::CloseRequested { api, .. } => {
            let state: State<AppState> = app_handle.state();
            let dirty = *state.widget_dirty.lock().unwrap();
            let quitting = *state.quitting.lock().unwrap();
            if dirty && !quitting {
                // Unsaved Widget changes: block the close and ask the
                // frontend, which shows its existing wdCloseAsk dialog;
                // wd_close_ok() sets quitting and closes. Geometry is
                // NOT saved here (Python's win_save runs only for closes
                // that pass the dirty check). NEVER destroy while dirty.
                api.prevent_close();
                let _ = app_handle.emit("fw:close-ask", ());
                return;
            }
            // Python saves geometry for every close that passes the
            // dirty check — including a minimize-to-tray hide/destroy.
            win_save_current(&app_handle);
            if quitting {
                return; // wd_close_ok / tray quit: let it die.
            }
            if read_gk(&app_handle) {
                // P4 RAM TRICK: do NOT prevent_close — letting the close
                // proceed DESTROYS the WebView2 window entirely instead
                // of hiding it. Only the Rust core keeps running (tray,
                // Glint, hotkeys, rodio keep playing). Tray Show /
                // left-click / a second launch re-creates the window
                // via create_main_window().
                return;
            }
            // gk off: really close. Python kept its separate Glint
            // process alive in this case; here the Glint window is in
            // the same process, so the process stays alive while Glint
            // is open (tray can re-create the main window) and exits
            // when nothing is left.
            if glint_window(&app_handle).is_some() {
                return;
            }
            app_handle.exit(0);
        }
        tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
            note_window_geometry(&app_handle);
        }
        _ => {}
    });
}

/// Bring the main window forward, re-creating it when it was destroyed
/// (P4 tray RAM trick). Used by the tray (Show / left-click), the
/// single-instance wake, front(), and the main_toggle hotkey — every path
/// that used to assume the window always exists.
/// A failed re-create is surfaced with a notification (and never
/// swallowed): losing the window silently would strand the user in the
/// tray with no way back in. Returns true when the window was re-created.
fn show_main_window(app: &AppHandle) -> bool {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return false;
    }
    match create_main_window(app) {
        Ok(w) => {
            let _ = w.show();
            let _ = w.set_focus();
            true
        }
        Err(e) => {
            use tauri_plugin_notification::NotificationExt;
            let _ = app
                .notification()
                .builder()
                .title("Focus Wind")
                .body(format!("Không mở lại được cửa sổ chính: {}", e))
                .show();
            false
        }
    }
}

/// Emit to the main window, re-creating it first when it was destroyed
/// (tray RAM trick) and delaying the emit until the fresh page has loaded
/// its listeners (~1 s). Used for actions that NEED the UI (Pomodoro
/// toggle/skip/reset, new note, nav) — Python opened the app for these
/// too (open_app_to). Returns immediately; the delayed emit is
/// best-effort (a window closed again in the meantime just drops it).
fn emit_to_main_recreate(app: &AppHandle, event: &str, payload: Value) {
    if app.get_webview_window("main").is_some() {
        let _ = emit_to_main(app, event, payload);
        return;
    }
    show_main_window(app);
    let app2 = app.clone();
    let event = event.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1000));
        let _ = emit_to_window(&app2, "main", &event, payload);
    });
}

/// Route a music key: with the main window alive the frontend owns the
/// playlist/index, so emit fw:mp-key (window.mpKey -> mpToggle/mpNext/
/// mpPrev -> rodio via audio_*); with the window destroyed the backend
/// owns the queue, so drive the rodio player directly (press_media's
/// in-app branch — the same priority Python's press_media used).
fn mp_key_route(app: &AppHandle, name: &str) {
    if app.get_webview_window("main").is_some() {
        let _ = emit_to_main(app, "fw:mp-key", json!(name));
    } else {
        let _ = press_media(app, name);
    }
}

/// Volume keys with no main window: the frontend's mpVol is gone, so move
/// the in-app (rodio) volume directly when a track is loaded. Python
/// fell back to the system volume keys here; rodio has no system-volume
/// control, so with no in-app track the key is a no-op (documented).
fn vol_route(app: &AppHandle, kind: &str) {
    if app.get_webview_window("main").is_some() {
        let _ = emit_to_main(app, "fw:mp-vol", json!(kind));
        return;
    }
    let state: State<AppState> = app.state();
    let mut music = state.audio.music.lock().unwrap();
    if music.path.is_none() {
        return;
    }
    match kind {
        "mute" => {
            music.muted = !music.muted;
        }
        "up" | "down" => {
            music.muted = false;
            music.vol = (music.vol + if kind == "up" { 5.0 } else { -5.0 }).clamp(0.0, 100.0);
        }
        _ => return,
    }
    let vol = if music.muted { 0.0 } else { music.vol / 100.0 };
    if let Some(sink) = music.sink.as_ref() {
        sink.set_volume(vol);
    }
}

/// Ambient pause/resume with no main window: flip the backend's apaused
/// flag (the frontend's window.ambToggle is gone with it). With the
/// window alive the frontend keeps owning the toggle (it also toasts).
fn amb_toggle_route(app: &AppHandle) {
    if app.get_webview_window("main").is_some() {
        let _ = emit_to_main(app, "fw:amb-toggle", Value::Null);
        return;
    }
    let state: State<AppState> = app.state();
    let paused = !*state.audio.amb_paused.lock().unwrap();
    drop(state);
    let _ = audio_amb_pause_inner(app, paused);
}

// ---------------------------------------------------------------------------
// P4 — audio Tauri commands (the frontend MA/A transport).
// ---------------------------------------------------------------------------

#[tauri::command]
fn audio_play(
    app: AppHandle,
    path: String,
    queue: Option<Vec<String>>,
    index: Option<i64>,
    rp: Option<i64>,
) -> Result<Value, String> {
    // The frontend always sends its current playlist; a missing/empty
    // queue degrades to a one-track queue so next/prev still work.
    let mut queue = queue.unwrap_or_default();
    if queue.is_empty() {
        queue = vec![path.clone()];
    }
    let index = index.unwrap_or(0).max(0) as usize;
    let index = index.min(queue.len().saturating_sub(1));
    let rp = rp.unwrap_or(0).clamp(0, 2) as u8;
    music_play_track(&app, &path, queue, index, rp)
}

#[tauri::command]
fn audio_pause(app: AppHandle) -> Result<(), String> {
    let state: State<AppState> = app.state();
    let mut music = state.audio.music.lock().unwrap();
    if music.path.is_none() {
        return Ok(()); // idempotent: nothing loaded, nothing to pause
    }
    if let Some(sink) = music.sink.as_ref() {
        sink.pause();
        music.paused_since = Some(std::time::SystemTime::now());
    }
    Ok(())
}

#[tauri::command]
fn audio_resume(app: AppHandle) -> Result<Value, String> {
    // After a natural end the sink is empty: resume replays the track
    // (like <audio>.play() after ended), it does not resume thin air.
    let (path, queue, index, rp, empty) = {
        let state: State<AppState> = app.state();
        let music = state.audio.music.lock().unwrap();
        let empty = music
            .sink
            .as_ref()
            .map(|s| s.empty())
            .unwrap_or(true);
        (
            music.path.clone(),
            music.queue.clone(),
            music.index,
            music.repeat,
            empty,
        )
    };
    let Some(path) = path else {
        return Err("Chưa có bài hát nào đang phát".to_string());
    };
    if empty {
        return music_play_track(&app, &path, queue, index, rp);
    }
    let state: State<AppState> = app.state();
    let mut music = state.audio.music.lock().unwrap();
    if let Some(sink) = music.sink.as_ref() {
        sink.play();
        music.paused_since = None;
    }
    drop(music);
    Ok(music_status_value(&app))
}

#[tauri::command]
fn audio_next(app: AppHandle) -> Result<Value, String> {
    // Backend-only entry point (hotkeys/Glint with the window destroyed):
    // the frontend advances through mpNext -> mpPlay -> audio_play.
    music_advance(&app, 1)?;
    music_sync_mp_now(&app);
    Ok(music_status_value(&app))
}

#[tauri::command]
fn audio_prev(app: AppHandle) -> Result<Value, String> {
    music_advance(&app, -1)?;
    music_sync_mp_now(&app);
    Ok(music_status_value(&app))
}

#[tauri::command]
fn audio_vol(app: AppHandle, vol: f64) -> Result<Value, String> {
    {
        let state: State<AppState> = app.state();
        state.audio.music.lock().unwrap().vol = vol.clamp(0.0, 100.0) as f32;
    }
    music_apply_volume(&app);
    Ok(music_status_value(&app))
}

#[tauri::command]
fn audio_mute(app: AppHandle, muted: bool) -> Result<Value, String> {
    {
        let state: State<AppState> = app.state();
        state.audio.music.lock().unwrap().muted = muted;
    }
    music_apply_volume(&app);
    Ok(music_status_value(&app))
}

#[tauri::command]
fn audio_seek(app: AppHandle, secs: f64) -> Result<Value, String> {
    let target = {
        let state: State<AppState> = app.state();
        let music = state.audio.music.lock().unwrap();
        if music.path.is_none() {
            return Err("Chưa có bài hát nào đang phát".to_string());
        }
        let mut target = secs.max(0.0);
        if music.dur.as_secs_f64() > 0.0 {
            target = target.min(music.dur.as_secs_f64());
        }
        Duration::from_secs_f64(target)
    };
    let state: State<AppState> = app.state();
    if let Some(sink) = state.audio.music.lock().unwrap().sink.as_ref() {
        sink.try_seek(target).map_err(|e| e.to_string())?;
    }
    Ok(music_status_value(&app))
}

#[tauri::command]
fn audio_repeat(app: AppHandle, rp: i64) -> Result<Value, String> {
    let rp = rp.clamp(0, 2) as u8;
    let current = {
        let state: State<AppState> = app.state();
        let music = state.audio.music.lock().unwrap();
        match music.path.clone() {
            Some(path) => Some((
                path,
                music.queue.clone(),
                music.index,
                music.repeat,
                music.sink.as_ref().map(|s| s.get_pos()).unwrap_or_default(),
                music
                    .sink
                    .as_ref()
                    .map(|s| s.is_paused())
                    .unwrap_or(false),
            )),
            None => None,
        }
    };
    match current {
        // Nothing loaded: just remember the mode for the next play.
        None => {
            let state: State<AppState> = app.state();
            state.audio.music.lock().unwrap().repeat = rp;
        }
        Some((path, queue, index, old_rp, pos, was_paused)) => {
            if old_rp == rp {
                return Ok(music_status_value(&app));
            }
            // The repeat mode is a property of the CURRENT source (like
            // <audio>.loop): reload the track as looped/unlooped from
            // its current position so the change takes effect now,
            // not only on the next track.
            music_play_track(&app, &path, queue, index, rp)?;
            {
                let state: State<AppState> = app.state();
                let mut music = state.audio.music.lock().unwrap();
                if let Some(sink) = music.sink.as_ref() {
                    if pos > Duration::ZERO {
                        let _ = sink.try_seek(pos);
                    }
                    if was_paused {
                        sink.pause();
                        music.paused_since = Some(std::time::SystemTime::now());
                    }
                }
            }
        }
    }
    Ok(music_status_value(&app))
}

#[tauri::command]
fn audio_stop(app: AppHandle) -> Result<(), String> {
    // The current track left the playlist (deleted / list cleared):
    // stop the sink and forget the track so media() stops reporting it.
    // The frontend calls mpNow() right after, which clears the file too.
    let state: State<AppState> = app.state();
    let mut music = state.audio.music.lock().unwrap();
    if let Some(sink) = music.sink.as_ref() {
        sink.clear();
    }
    music.path = None;
    music.queue = Vec::new();
    music.index = 0;
    music.dur = Duration::ZERO;
    music.ended = false;
    music.paused_since = None;
    drop(music);
    music_sync_mp_now(&app);
    Ok(())
}

#[tauri::command]
fn audio_status(app: AppHandle) -> Value {
    music_status_value(&app)
}

#[tauri::command]
fn audio_amb(app: AppHandle, key: String, on: bool, vol: Option<i64>) -> Result<(), String> {
    let vol = vol.unwrap_or(50).clamp(0, 100) as f32;
    if !AMB_KEYS.contains(&key.as_str()) {
        return Err(format!("Sound effect không hợp lệ: {}", key));
    }
    if !on {
        // Off = unload entirely (the old <audio> lifecycle): drop the
        // sink so the file is released; turning it on re-decodes.
        let state: State<AppState> = app.state();
        if let Some(sink) = state.audio.amb.lock().unwrap().remove(&key) {
            sink.stop();
        }
        return Ok(());
    }
    // Volume-only change on a running sink: never restart the loop.
    {
        let state: State<AppState> = app.state();
        let amb = state.audio.amb.lock().unwrap();
        if let Some(sink) = amb.get(&key) {
            sink.set_volume(vol / 100.0);
            return Ok(());
        }
    }
    let Some(path) = amb_file(&app, &key) else {
        return Err(format!("Thiếu file âm thanh: sounds/{}.mp3", key));
    };
    let handle = audio_handle(&app)?;
    let (decoder, _) = music_decoder(&path.to_string_lossy())?;
    let sink = rodio::Sink::try_new(&handle).map_err(|e| e.to_string())?;
    sink.append(decoder.repeat_infinite());
    sink.set_volume(vol / 100.0);
    let paused = *app.state::<AppState>().audio.amb_paused.lock().unwrap();
    if paused {
        sink.pause();
    } else {
        sink.play();
    }
    app.state::<AppState>()
        .audio
        .amb
        .lock()
        .unwrap()
        .insert(key, sink);
    Ok(())
}

#[tauri::command]
fn audio_amb_vol(app: AppHandle, key: String, vol: i64) -> Result<(), String> {
    // Fade override (the sleep-timer fade): moves the sink volume only,
    // never the stored A[k].v — the next apply() restores the set volume.
    let vol = vol.clamp(0, 100) as f32 / 100.0;
    let state: State<AppState> = app.state();
    let amb = state.audio.amb.lock().unwrap();
    if let Some(sink) = amb.get(&key) {
        sink.set_volume(vol);
    }
    Ok(())
}

#[tauri::command]
fn audio_amb_pause(app: AppHandle, paused: bool) -> Result<(), String> {
    audio_amb_pause_inner(&app, paused)
}

#[tauri::command]
fn audio_amb_status(app: AppHandle) -> Value {
    // For the window re-create sync: which ambient keys are on (a sink
    // exists) at which volume, and whether they are paused (apaused).
    let state: State<AppState> = app.state();
    let mut keys = serde_json::Map::new();
    for (k, sink) in state.audio.amb.lock().unwrap().iter() {
        keys.insert(
            k.clone(),
            json!({"on": true, "v": (sink.volume() * 100.0).round() as i64}),
        );
    }
    json!({"paused": *state.audio.amb_paused.lock().unwrap(), "keys": keys})
}

// ---------------------------------------------------------------------------
// Core Api commands — implemented for real in P0.
// Naming matches the Python `Api` methods 1:1 so the frontend shim needs no map.
// ---------------------------------------------------------------------------

#[tauri::command]
fn mode(window: Window) -> String {
    // Python Api.mode returns the process kind ("main" / "island" /
    // "keeper"). One process here, so the WINDOW decides: the Glint window
    // is the island, everything else is the app. (The frontend usually does
    // not even call this for Glint — the `#island` hash already tells it —
    // but the answer stays correct if the hash is ever lost.)
    if window.label() == "glint" {
        "island".to_string()
    } else {
        "app".to_string()
    }
}

#[tauri::command]
fn app_ver() -> String {
    APP_VERSION.to_string()
}

#[tauri::command]
fn load(app: AppHandle) -> String {
    read_text_or(&state_path(&app), "{}")
}

#[tauri::command]
fn save(app: AppHandle, state: State<AppState>, data: String) -> Result<(), String> {
    // Hold the state lock across the atomic write so a P1 toggle cannot
    // interleave mid-write (M1). This serializes writes only — it does NOT
    // fix the stale-read race (the frontend read the file long before this
    // write), which is inherent to the frontend's full-file save.
    let _guard = state.state_lock.lock().unwrap_or_else(|e| e.into_inner());
    atomic_write(&state_path(&app), data.as_bytes())
}

#[tauri::command]
fn state_ver(app: AppHandle) -> String {
    // Python: f"{st_mtime_ns}-{st_size}" — Glint polls this to detect state changes.
    match fs::metadata(state_path(&app)) {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{}-{}", mtime, m.len())
        }
        Err(_) => String::new(),
    }
}

#[tauri::command]
fn title(window: Window, text: String) {
    let _ = window.set_title(&text);
}

#[tauri::command]
fn wd_dirty(state: State<AppState>, d: bool) {
    *state.widget_dirty.lock().unwrap() = d;
}

#[tauri::command]
fn wd_close_ok(app: AppHandle, state: State<AppState>, window: Window) {
    *state.widget_dirty.lock().unwrap() = false;
    *state.quitting.lock().unwrap() = true;
    let _ = app; // kept for symmetry with the Python signature (self._w.destroy()).
    let _ = window.close();
}

/// Now-playing info. P4: Python Api.media (main.py:5772-5776) — the
/// in-app (rodio) player wins when it has a title AND (playing OR the
/// external session is not playing); otherwise the external SMTC session
/// (Windows-only; None elsewhere, so the in-app report always wins on
/// Linux). All optional fields are read guarded (backend review L2) —
/// a music_now.json without `playing` must never KeyError here.
#[tauri::command]
fn media(app: AppHandle) -> Option<Value> {
    let p = audio_in_app_report(&app);
    let m = external_now_playing();
    let p_title = p
        .as_ref()
        .and_then(|v| v.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let p_playing = p
        .as_ref()
        .and_then(|v| v.get("playing"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let m_playing = m
        .as_ref()
        .and_then(|v| v.get("playing"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !p_title.is_empty() && (p_playing || !m_playing) {
        p
    } else {
        m
    }
}

#[tauri::command]
fn mp_now(app: AppHandle, state: State<AppState>, d: Value) -> Result<(), String> {
    // Mirrors Python `_set_mp_now`: {title (max 200), artist (max 80),
    // src: "Focus Wind", playing, t: now} written atomically to music_now.json.
    let stored = match d.get("title").and_then(|t| t.as_str()) {
        Some(title) if !title.is_empty() => {
            let title: String = title.chars().take(200).collect();
            let artist: String = d
                .get("artist")
                .and_then(|a| a.as_str())
                .unwrap_or("")
                .chars()
                .take(80)
                .collect();
            let playing = d
                .get("playing")
                .and_then(|p| p.as_bool())
                .unwrap_or(false);
            let now = std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            json!({"title": title, "artist": artist, "src": "Focus Wind", "playing": playing, "t": now})
        }
        _ => Value::Object(Default::default()),
    };
    *state.mp_now.lock().unwrap() = stored.clone();
    let text = serde_json::to_string(&stored).map_err(|e| e.to_string())?;
    atomic_write(&mp_now_path(&app), text.as_bytes())
}

#[tauri::command]
fn mp_load(app: AppHandle) -> String {
    read_text_or(&music_path(&app), "{}")
}

#[tauri::command]
fn mp_save(app: AppHandle, data: String) -> Result<(), String> {
    atomic_write(&music_path(&app), data.as_bytes())
}

#[tauri::command]
fn bg_pick(app: AppHandle) -> Value {
    // Mirrors Python `bg_pick`: {"ok", "data": data-URI of the original image}
    // or {"ok": false, "msg"} or null when cancelled. 40 MB cap.
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .add_filter("Images", &["png", "jpg", "jpeg", "webp", "bmp", "gif"])
        .blocking_pick_file();
    let Some(path) = picked else {
        return Value::Null;
    };
    let Some(fs_path) = path.as_path() else {
        return json!({"ok": false, "msg": "Không đọc được đường dẫn file"});
    };
    let bytes = match fs::read(fs_path) {
        Ok(b) => b,
        Err(e) => return json!({"ok": false, "msg": e.to_string()}),
    };
    if bytes.len() > 40 * 1024 * 1024 {
        return json!({"ok": false, "msg": "Ảnh quá lớn (tối đa 40 MB)"});
    }
    let mime = match fs_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("gif") => "image/gif",
        _ => "image/jpeg",
    };
    json!({"ok": true, "data": format!("data:{};base64,{}", mime, base64::engine::general_purpose::STANDARD.encode(&bytes))})
}

#[tauri::command]
fn bg_save(app: AppHandle, data: String) -> bool {
    // Mirrors Python `bg_save`: data-URI, head must be data:image/, b64 <= 30 MB.
    let Some((head, b64)) = data.split_once(',') else {
        return false;
    };
    if !head.starts_with("data:image/") || b64.len() > 30 * 1024 * 1024 {
        return false;
    }
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return false;
    };
    atomic_write(&bg_path(&app), &raw).is_ok()
}

#[tauri::command]
fn bg_load(app: AppHandle) -> String {
    // Mirrors Python `bg_load`: always "data:image/jpeg;base64,..." or "".
    match fs::read(bg_path(&app)) {
        Ok(bytes) => format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ),
        Err(_) => String::new(),
    }
}

#[tauri::command]
fn bg_clear(app: AppHandle) -> bool {
    let _ = fs::remove_file(bg_path(&app));
    true
}

#[tauri::command]
fn notify(app: AppHandle, title: String, body: String) -> Result<(), String> {
    use tauri_plugin_notification::NotificationExt;
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn front(app: AppHandle) {
    // P4: the invoking window may be Glint while main was destroyed —
    // always bring MAIN forward, re-creating it when needed.
    show_main_window(&app);
}

#[tauri::command]
fn chrome(window: Window, dark: bool, bg: Option<String>, fg: Option<String>) {
    // Python paints the Win32 titlebar (DWM) with dark/bg/fg. The theme is
    // applied on every platform; the DWM colours are Windows-only (P1,
    // UNVERIFIED — no Windows build exists in this sandbox).
    let _ = window.set_theme(Some(if dark { Theme::Dark } else { Theme::Light }));
    #[cfg(windows)]
    paint_titlebar_dwm(&window, dark, bg.as_deref().unwrap_or(""), fg.as_deref().unwrap_or(""));
    #[cfg(not(windows))]
    let _ = (bg, fg);
}

#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<bool, String> {
    // Python only ever opens the two official links; keep that whitelist.
    const ALLOWED: [&str; 2] = [
        "https://github.com/Twilight-Stargazing/Focus-Wind",
        "https://discord.gg/7pWeXW7cns",
    ];
    if !ALLOWED.contains(&url.as_str()) {
        return Ok(false);
    }
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(url, None::<&str>)
        .map(|_| true)
        .map_err(|e| e.to_string())
}

/// `hotkeys_get` — read-only: the effective bindings (P3). Mirrors Python
/// `hotkeys_get` / `hk_string`: `hks` overrides, then the legacy single
/// `hk` for Glint, then the defaults — all canonicalised, so the frontend
/// grid and the registered bindings agree.
#[tauri::command]
fn hotkeys_get(app: AppHandle) -> Value {
    let mut map = serde_json::Map::new();
    for (action, text) in effective_bindings(&app) {
        map.insert(action, Value::String(text));
    }
    Value::Object(map)
}

#[tauri::command]
fn autostart_get(app: AppHandle) -> bool {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
fn autostart_set(app: AppHandle, on: bool) -> bool {
    use tauri_plugin_autostart::ManagerExt;
    let manager = app.autolaunch();
    let r = if on { manager.enable() } else { manager.disable() };
    r.is_ok()
}

// ---------------------------------------------------------------------------
// Media keys — P4 closed the last stub (key). No stubs remain: all 54
// commands are implemented for real. See PORTING-NOTES.md.
// ---------------------------------------------------------------------------

/// Media keys (P4, real — the last stub). Python Api.key (main.py:5779-
/// 5789) -> press_media: the in-app (rodio) player wins by mp_active,
/// else the external SMTC session (Windows), else the keybd_event media
/// keys (Windows). On non-Windows a press with no in-app track is an
/// honest error, never a panic. `name` is matched, never interpolated
/// into JS (L4).
#[tauri::command]
fn key(app: AppHandle, name: String) -> Result<(), String> {
    match name.as_str() {
        "play" | "next" | "prev" => press_media(&app, &name),
        _ => Err(format!("Phím media không hợp lệ: {}", name)),
    }
}

/// Toggle a to-do line in the named note in state.json (P1, real).
/// H2 fix: the line edit is pure Rust string work (`toggle_todo_line`) —
/// there is no regex helper to forget importing, unlike the Python
/// file-fallback that called `re.sub` with no `import re`.
/// M4 fix: Ok(false) whenever nothing was written (note/line not found, no
/// `[ ]`/`[x]` marker on the line, or state.json unreadable) — never true.
#[tauri::command]
fn todo_toggle(app: AppHandle, note_id: Value, line_idx: i64, checked: bool) -> Result<bool, String> {
    if line_idx < 0 {
        return Ok(false);
    }
    let line_idx = line_idx as usize;
    let mut wrote = false;
    let result = update_state(&app, |map| {
        let Some(notes) = map.get_mut("notes").and_then(|v| v.as_array_mut()) else {
            return Ok(false);
        };
        for note in notes.iter_mut() {
            if !note.get("id").map_or(false, |id| value_id_matches(id, &note_id)) {
                continue;
            }
            let body = note
                .get("b")
                .and_then(|b| b.as_str())
                .unwrap_or("")
                .to_string();
            let mut lines: Vec<String> = body.split('\n').map(|s| s.to_string()).collect();
            if line_idx >= lines.len() {
                return Ok(false);
            }
            let Some(new_line) = toggle_todo_line(&lines[line_idx], checked) else {
                return Ok(false);
            };
            lines[line_idx] = new_line;
            note["b"] = Value::String(lines.join("\n"));
            wrote = true;
            return Ok(true);
        }
        Ok(false)
    });
    match result {
        Ok(_) if wrote => {
            // Mirror Python's MAIN_WIN path (sbTodoSync): tell the frontend so
            // its in-memory notes stay in sync and its next full-file save
            // cannot clobber this toggle. The handler is idempotent (it sets
            // [x]/[ ] absolutely, it never re-toggles), so a frontend that
            // already updated its own copy is unharmed.
            let _ = emit_to_main(
                &app,
                "fw:todo-toggle",
                json!({"id": note_id, "line": line_idx, "done": checked}),
            );
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Ambient-sound control, state side only (P1). The audio engine itself is
/// P4 (rodio) — this updates state.json's `amb` settings and emits
/// "fw:amb-cmd" with Python's payload so the frontend's current HTML5-audio
/// path (sbAmbSync) keeps working. No rodio playback is pretended here.
#[tauri::command]
fn amb_cmd(app: AppHandle, cmd: String, key: String, val: Option<i64>) -> Result<bool, String> {
    // State shape mirrors the frontend's S.amb: {<key>: {on, v}} with
    // defaults {on: false, v: 50}; "vol" clamps 0..=100 and turns it on.
    let val_i = val.unwrap_or(0);
    let known = cmd == "toggle" || cmd == "vol";
    let persisted = if known {
        update_state(&app, |map| {
            let amb = map
                .entry("amb".to_string())
                .or_insert_with(|| Value::Object(Default::default()));
            if !amb.is_object() {
                *amb = Value::Object(Default::default());
            }
            let amb = amb.as_object_mut().unwrap();
            let entry = amb
                .entry(key.clone())
                .or_insert_with(|| json!({"on": false, "v": 50}));
            if !entry.is_object() {
                *entry = json!({"on": false, "v": 50});
            }
            let entry = entry.as_object_mut().unwrap();
            if cmd == "toggle" {
                let on = entry.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                entry.insert("on".to_string(), Value::Bool(!on));
            } else {
                entry.insert("v".to_string(), Value::Number(val_i.clamp(0, 100).into()));
                entry.insert("on".to_string(), Value::Bool(true));
            }
            Ok(true)
        })
        .is_ok()
    } else {
        true // unknown cmd: nothing to persist; the event below is the whole action
    };
    // Forward to the live frontend unconditionally, like Python did.
    let _ = emit_to_main(
        &app,
        "fw:amb-cmd",
        json!({"cmd": cmd, "key": key, "val": val_i}),
    );
    Ok(persisted)
}

/// Set the quick mood from the Widget (P1, real).
/// M4 fix: Ok(false) when nothing was written (state.json unreadable).
/// Mirrors Python: only non-empty e/n overwrite, t is always set.
#[tauri::command]
fn mood_set(app: AppHandle, e: String, n: String, t: Option<String>) -> Result<bool, String> {
    let t = t.unwrap_or_default();
    let result = update_state(&app, |map| {
        let mood = map
            .entry("mood".to_string())
            .or_insert_with(|| Value::Object(Default::default()));
        if !mood.is_object() {
            *mood = Value::Object(Default::default());
        }
        let mood = mood.as_object_mut().unwrap();
        if !e.is_empty() {
            mood.insert("e".to_string(), Value::String(e.clone()));
        }
        if !n.is_empty() {
            mood.insert("n".to_string(), Value::String(n.clone()));
        }
        mood.insert("t".to_string(), Value::String(t.clone()));
        Ok(true)
    });
    match result {
        Ok(_) => {
            // Mirror Python's MAIN_WIN path (sbMoodSync) — see todo_toggle.
            let _ = emit_to_main(&app, "fw:mood-set", json!({"e": e, "n": n, "t": t}));
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// Pick music files (P1, real). Multi-select dialog, directories expanded
/// like Python's mp_expand, room cap enforced. Cancel -> empty vec, exactly
/// like Python's `mp_pick` returning [] when the dialog is cancelled.
#[tauri::command]
fn mp_pick(app: AppHandle, room: Option<i64>) -> Result<Vec<String>, String> {
    let room = room.unwrap_or(MP_MAX as i64).max(0) as usize;
    if room == 0 {
        return Ok(Vec::new());
    }
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .add_filter("Nhạc", &["mp3", "m4a", "aac", "flac", "wav", "ogg", "opus"])
        .blocking_pick_files();
    let Some(paths) = picked else {
        return Ok(Vec::new());
    };
    let paths: Vec<PathBuf> = paths
        .iter()
        .filter_map(|p| p.as_path().map(|p| p.to_path_buf()))
        .collect();
    Ok(mp_expand(&paths, room))
}

#[tauri::command]
fn island(app: AppHandle, on: bool) -> Result<(), String> {
    // Python Api.island: set_glint_state(on) + glint_sync(on) (spawn/stop
    // the --glint process). Port: validated RMW of state.json `isl` — the
    // H1-safe write Python's set_glint_state lacked — then show or hide
    // the owned Glint window. Hiding keeps the window alive (see the RAM
    // note in the Glint section); only glint_quit destroys it.
    update_state(&app, |map| {
        map.insert("isl".to_string(), Value::Bool(on));
        Ok(true)
    })?;
    // Keep the main window's Glint switch in sync (Python set_glint_state
    // -> window.setGlint(...)); the frontend handler is idempotent.
    let _ = emit_to_window(&app, "main", "fw:set-glint", json!(on));
    if on {
        glint_show(&app)
    } else {
        glint_hide(&app);
        Ok(())
    }
}

#[tauri::command]
fn glint_quit(app: AppHandle) -> Result<Value, String> {
    // Python Api.glint_quit: set_glint_state(False) + glint_stop() (or a
    // self-destroy in --glint mode). Port: persist isl=false, then close /
    // destroy the owned Glint window — the next island(true) lazily
    // re-creates it. No title search, no process terminate (M2 — see the
    // Glint section header).
    update_state(&app, |map| {
        map.insert("isl".to_string(), Value::Bool(false));
        Ok(true)
    })?;
    let _ = emit_to_window(&app, "main", "fw:set-glint", json!(false));
    if let Some(window) = glint_window(&app) {
        glint_save_pos(&app, &window);
        let _ = window.close();
    }
    Ok(json!({"ok": true}))
}

#[tauri::command]
fn drag_start(app: AppHandle, seq: Option<i64>) -> Result<(), String> {
    // Python Api.drag_start -> ISL.drag_start: sidebar never drags; a stale
    // seq (<= the last drag_end) is ignored; a first drag on the collapsed
    // tab only reveals it; otherwise a follow thread eased the window after
    // the cursor. Port: same guards, then a native OS drag
    // (Window::start_dragging) — the OS moves the window until the button
    // is released, with no easing and no clamp, so a docked pill is snapped
    // back to the top edge afterwards (Python's _follow dock clamp), and
    // the spot is persisted (Python's _follow saved on drag end).
    let Some(window) = glint_window(&app) else {
        return Ok(());
    };
    let state: State<AppState> = app.state();
    let g = &state.glint;
    if g.style.lock().unwrap().as_str() == "sidebar" {
        return Ok(());
    }
    let seq = seq.unwrap_or(0);
    if seq <= *g.drag_ended.lock().unwrap() {
        return Ok(()); // the pointerup arrived before the drag began
    }
    if !window.is_visible().unwrap_or(false) {
        return Ok(());
    }
    if *g.collapsed.lock().unwrap() {
        glint_reveal_inner(&app);
        return Ok(());
    }
    {
        let state: State<AppState> = app.state();
        *state.glint.dragging.lock().unwrap() = true;
        *state.glint.preview_until.lock().unwrap() = None;
    }
    let _ = window.start_dragging();
    {
        let state: State<AppState> = app.state();
        *state.glint.dragging.lock().unwrap() = false;
    }
    if *g.dock.lock().unwrap() {
        if let Some((x, y)) = glint_pos(&window) {
            let top = monitor_rect_for(&app, x + GLINT_W / 2, y + GLINT_H / 2)
                .map(|(_, t, _, _)| t)
                .unwrap_or(y);
            if y != top {
                glint_set_rect(&window, x, top, GLINT_W, GLINT_H);
            }
        }
    }
    glint_save_pos(&app, &window);
    Ok(())
}

#[tauri::command]
fn drag_to(dx: i64, dy: i64) -> Result<(), String> {
    // Legacy no-op — in Python too (main.py:6067): "giữ lại cho tương thích
    // bản cũ; việc kéo giờ do Python tự bám chuột". The frontend never
    // calls it (it only sends drag_start / drag_end); the drag itself is
    // the native OS drag in drag_start.
    let _ = (dx, dy);
    Ok(())
}

#[tauri::command]
fn drag_end(app: AppHandle, seq: Option<i64>) -> Result<(), String> {
    // Python ISL.drag_end: record the seq watermark (a later drag_start
    // with seq <= this is stale) and clear the dragging flag.
    let seq = seq.unwrap_or(0);
    let state: State<AppState> = app.state();
    let mut ended = state.glint.drag_ended.lock().unwrap();
    *ended = (*ended).max(seq);
    *state.glint.dragging.lock().unwrap() = false;
    Ok(())
}

/// Pomodoro start/pause from the Glint Widget (P1, real). The Pomodoro timer
/// is JS-side, so this emits an event to the main window — the single-process
/// replacement for Python's `evaluate_js(HK_JS["pomo_toggle"])`. P4: the
/// window may have been destroyed (tray RAM trick) — it is re-created first
/// and the emit delayed until the fresh page listens (Python opened the
/// app for these too).
#[tauri::command]
fn pomo_toggle(app: AppHandle) -> Result<(), String> {
    emit_to_main_recreate(&app, "fw:pomo-toggle", Value::Null);
    Ok(())
}

#[tauri::command]
fn pomo_skip(app: AppHandle) -> Result<(), String> {
    emit_to_main_recreate(&app, "fw:pomo-skip", Value::Null);
    Ok(())
}

#[tauri::command]
fn pomo_reset(app: AppHandle) -> Result<(), String> {
    emit_to_main_recreate(&app, "fw:pomo-reset", Value::Null);
    Ok(())
}

/// New note from the Glint Widget (P1, real). Emits "fw:note-add" to the main
/// window so the frontend runs its existing noteAdd() JS. P4: re-creates
/// the window first when it was destroyed (see pomo_toggle).
#[tauri::command]
fn note_add(app: AppHandle) -> Result<(), String> {
    emit_to_main_recreate(&app, "fw:note-add", Value::Null);
    Ok(())
}

#[tauri::command]
fn go_home(app: AppHandle) -> Result<(), String> {
    // Python Api.go_home (double-click the pill): "đang dí mép trên thì
    // thoát ra; đang nổi thì dí lên giữa mép trên" — ISL.toggle_dock.
    glint_toggle_dock(&app);
    Ok(())
}

#[tauri::command]
fn glint_cfg(app: AppHandle) -> Result<Value, String> {
    // Python Api.glint_cfg: {pin, dock, collapsed, gs, gh}. The native
    // window is reconciled with the style in state.json first (Python
    // tick's style-drift fix), so the returned dock/collapsed match the
    // window the user actually sees.
    glint_sync_style(&app);
    Ok(glint_cfg_value(&app))
}

#[tauri::command]
fn pick_shortcut_file(app: AppHandle) -> Result<Value, String> {
    // Python Api.pick_shortcut_file: "Chọn tệp hoặc ứng dụng" — first
    // filter apps & shortcuts (*.exe;*.lnk;*.bat;*.cmd), second filter all
    // files. Cancel -> {"ok": false, "msg": ""} (the dialog plugin has no
    // "another dialog is open" state, so Python's "Đang mở hộp thoại khác"
    // case cannot occur here).
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .add_filter("Ứng dụng & Shortcut", &["exe", "lnk", "bat", "cmd"])
        .add_filter("Tất cả tệp", &["*"])
        .blocking_pick_file();
    let Some(path) = picked else {
        return Ok(json!({"ok": false, "msg": ""}));
    };
    let Some(fs_path) = path.as_path() else {
        return Ok(json!({"ok": false, "msg": "Không đọc được đường dẫn file"}));
    };
    Ok(json!({"ok": true, "path": fs_path.to_string_lossy()}))
}

#[tauri::command]
fn run_shortcut(app: AppHandle, action: String, target: Option<String>) -> Result<Value, String> {
    // Python Api.run_shortcut (main.py:6143): run a Widget shortcut button.
    //   app: os.startfile(target) — any file the user picked (exe/lnk/bat
    //     or anything else); the port opens it with the OS shell via the
    //     opener plugin, same trust boundary (the target is the user's own
    //     Widget config, not remote input).
    //   web: os.startfile(url), "https://" prepended when the target has no
    //     scheme — Python allows ANY URL here (not the two-link whitelist
    //     of open_url); the port keeps that, because the URL is the user's
    //     own shortcut.
    //   cmd: Focus Wind actions. Python ran them in-process (MAIN_WIN) or
    //     over IPC; the port emits events to the main window, which runs
    //     its existing JS handlers (nav / pomoToggle / noteAdd / mpKey /
    //     ambToggle). P4: actions that need the UI re-create the window
    //     first when it was destroyed (tray RAM trick) and delay the emit
    //     until the fresh page listens; media keys route through
    //     mp_key_route / amb_toggle_route instead (frontend-owned while
    //     the window is alive, rodio-backend-owned once it is destroyed —
    //     Python's press_media preferred the in-app player too, and the
    //     external SMTC session is reached through the P4 `key` command).
    //   cmd with an unknown target returns {"ok": true} in Python (it falls
    //     through every branch); unknown actions return ok:false.
    let act = action.trim().to_string();
    let tgt = target.unwrap_or_default().trim().to_string();
    use tauri_plugin_opener::OpenerExt;
    if act == "app" {
        if tgt.is_empty() {
            return Ok(json!({"ok": false, "msg": "Chưa chọn tệp"}));
        }
        return match app.opener().open_path(&tgt, None::<&str>) {
            Ok(()) => Ok(json!({"ok": true})),
            Err(e) => Ok(json!({"ok": false, "msg": e.to_string()})),
        };
    }
    if act == "web" {
        if tgt.is_empty() {
            return Ok(json!({"ok": false, "msg": "Chưa nhập địa chỉ web"}));
        }
        let url = if tgt.contains("://") {
            tgt
        } else {
            format!("https://{}", tgt)
        };
        return match app.opener().open_url(url, None::<&str>) {
            Ok(()) => Ok(json!({"ok": true})),
            Err(e) => Ok(json!({"ok": false, "msg": e.to_string()})),
        };
    }
    if act == "cmd" {
        match tgt.as_str() {
            "pomo_open" => {
                emit_to_main_recreate(&app, "fw:nav", json!("pomo"));
                show_main_window(&app);
            }
            "pomo_toggle" => {
                emit_to_main_recreate(&app, "fw:pomo-toggle", Value::Null);
            }
            "pomo_skip" => {
                emit_to_main_recreate(&app, "fw:pomo-skip", Value::Null);
            }
            "pomo_reset" => {
                emit_to_main_recreate(&app, "fw:pomo-reset", Value::Null);
            }
            "note_add" => {
                emit_to_main_recreate(&app, "fw:note-add", Value::Null);
            }
            "amb_toggle" => {
                amb_toggle_route(&app);
            }
            "music_play" => {
                mp_key_route(&app, "play");
            }
            "music_next" => {
                mp_key_route(&app, "next");
            }
            "music_prev" => {
                mp_key_route(&app, "prev");
            }
            "main_toggle" => {
                front_main(&app);
            }
            "glint_edit" => {
                emit_to_main_recreate(&app, "fw:nav", json!("widget"));
                show_main_window(&app);
            }
            _ => {}
        }
        return Ok(json!({"ok": true}));
    }
    Ok(json!({"ok": false, "msg": "Loại shortcut không hợp lệ"}))
}

#[tauri::command]
fn glint_pin(app: AppHandle, on: bool) -> Result<bool, String> {
    // Python Api.glint_pin -> ISL.set_pin: pin lives in island.json, NOT
    // in state.json — `gh` is the auto-collapse prefs {on, delay, open},
    // and Python never writes the pin there. The port follows Python.
    // Pinning reveals a collapsed pill; unpinning starts the 1 s grace
    // period before the next auto-collapse. Returns the pin state.
    {
        let state: State<AppState> = app.state();
        *state.glint.pinned.lock().unwrap() = on;
    }
    if let Some(window) = glint_window(&app) {
        glint_save_pos(&app, &window);
        if on {
            glint_reveal_inner(&app);
        } else {
            let state: State<AppState> = app.state();
            *state.glint.grace_until.lock().unwrap() =
                Some(Instant::now() + Duration::from_millis(1000));
        }
    }
    emit_glint_cfg(&app, false);
    Ok(on)
}

#[tauri::command]
fn glint_collapse(app: AppHandle) -> Result<(), String> {
    // Python Api.glint_collapse only collapses when gh.open == "click" —
    // but that gate lives in the FRONTEND's pointerup handler (a click on
    // the pill body), not here: this is ISL.collapse() itself, which
    // Python's tick and preview_end also call ungated.
    glint_collapse_inner(&app);
    Ok(())
}

#[tauri::command]
fn glint_reveal(app: AppHandle) -> Result<(), String> {
    // Python Api.glint_reveal -> ISL.reveal: open the tab back to the full
    // pill / sidebar.
    glint_reveal_inner(&app);
    Ok(())
}

#[tauri::command]
fn glint_preview(app: AppHandle) -> Result<(), String> {
    // Python Api.glint_preview -> ISL.preview (the "Thử" button in
    // Settings): show if hidden; if floating, dock to the top edge
    // (remembering the old spot); if collapsed, reveal; then auto-collapse
    // back after 3 s (preview_end runs after 3.2 s).
    let window = ensure_glint_window(&app)?;
    if !window.is_visible().unwrap_or(false) {
        glint_show(&app)?;
    }
    {
        let state: State<AppState> = app.state();
        let g = &state.glint;
        if !*g.dock.lock().unwrap() {
            if let Some(p) = glint_pos(&window) {
                *g.preview_pos.lock().unwrap() = Some(p);
            }
        }
    }
    let docked = {
        let state: State<AppState> = app.state();
        let v = *state.glint.dock.lock().unwrap();
        v
    };
    let collapsed = {
        let state: State<AppState> = app.state();
        let v = *state.glint.collapsed.lock().unwrap();
        v
    };
    if !docked {
        glint_dock_top(&app);
    } else if collapsed {
        glint_reveal_inner(&app);
    }
    let gen = {
        let state: State<AppState> = app.state();
        let g = &state.glint;
        *g.preview_until.lock().unwrap() = Some(Instant::now() + Duration::from_millis(3000));
        let mut gen = g.preview_gen.lock().unwrap();
        *gen += 1;
        let v = *gen;
        v
    };
    let app2 = app.clone();
    std::thread::spawn(move || glint_preview_end(app2, gen));
    Ok(())
}

#[tauri::command]
fn hotkeys_suspend(app: AppHandle, on: bool) -> Result<(), String> {
    // Python `hotkeys_suspend` / `hk_suspend` (main.py:1870–1880, 6265–6275):
    // while the Settings grid records a new binding, unregister everything
    // so pressing the combo being recorded cannot fire its action; on
    // resume, re-register through the same supervised register-all path.
    // A resume with refused bindings is an Err naming them (visible to the
    // caller); the working bindings stay registered either way (M3).
    {
        let state: State<AppState> = app.state();
        *state.hotkeys_suspended.lock().unwrap() = on;
    }
    let report = hotkey_register_all(&app);
    if !on && (!report.ok || report.state_error.is_some()) {
        let mut msg = String::new();
        if !report.failed.is_empty() {
            let names: Vec<String> = report
                .failed
                .iter()
                .filter_map(|f| {
                    f.get("action")
                        .and_then(|a| a.as_str())
                        .map(|s| s.to_string())
                })
                .collect();
            msg.push_str(&format!("Không đăng ký được phím tắt: {}", names.join(", ")));
        }
        if let Some(e) = report.state_error {
            if !msg.is_empty() {
                msg.push_str("; ");
            }
            msg.push_str(&format!("state.json lỗi, đã dùng phím mặc định ({})", e));
        }
        return Err(msg);
    }
    Ok(())
}

#[tauri::command]
fn hotkeys_reset(app: AppHandle) -> Result<Value, String> {
    // Python `hotkeys_reset` (main.py:6278–6316): `hks` becomes just
    // {"glint": <default>} — the other actions fall back to their defaults
    // through `hk_string`, and writing Glint explicitly stops a legacy
    // `hk` value from overriding it again. The write is the validated RMW
    // (H1-safe — never a possibly-empty map written back), then the
    // supervised re-register. Returns Python's shape: {ok, hks, keys}.
    {
        let state: State<AppState> = app.state();
        *state.hotkeys_suspended.lock().unwrap() = false;
    }
    let value = update_state(&app, |map| {
        let mut hks = serde_json::Map::new();
        hks.insert(
            "glint".to_string(),
            Value::String(HK_ACTIONS[0].1.to_string()),
        );
        map.insert("hks".to_string(), Value::Object(hks));
        Ok(true)
    })?;
    let _report = hotkey_register_all(&app);
    let hks = value.get("hks").cloned().unwrap_or(json!({}));
    let keys = hotkeys_get(app);
    Ok(json!({"ok": true, "hks": hks, "keys": keys}))
}

#[tauri::command]
fn hotkey_set(app: AppHandle, action: String, key_str: Option<String>) -> Result<Value, String> {
    // Python `hotkey_set` (main.py:6319–6419): unknown action -> error;
    // empty string clears the binding; otherwise the combo must have a
    // modifier or be an F-key, and must not already belong to another
    // action. The write is the validated RMW (H1-safe). On Windows refusal
    // (the combo is owned by another app) the previous binding is written
    // back — rollback, never left unbound.
    if !HK_ACTIONS.iter().any(|(a, _)| *a == action) {
        return Ok(json!({"ok": false, "msg": "Chức năng không tồn tại"}));
    }
    let key_str = key_str.unwrap_or_default();
    let key_str = key_str.trim().to_string();
    let mut txt = String::new();
    if !key_str.is_empty() {
        let Some(parsed) = parse_hotkey_str(&key_str) else {
            return Ok(json!({
                "ok": false,
                "msg": "Cần kèm Ctrl, Alt, Shift hoặc Win (hoặc dùng phím F1-F24)",
            }));
        };
        if parsed.mods.is_empty() && !parsed.is_f {
            return Ok(json!({
                "ok": false,
                "msg": "Cần kèm Ctrl, Alt, Shift hoặc Win (hoặc dùng phím F1-F24)",
            }));
        }
        txt = hotkey_to_string(parsed.mods, parsed.code);
        for (other, other_txt) in effective_bindings(&app) {
            if other != action
                && !other_txt.is_empty()
                && other_txt.to_lowercase() == txt.to_lowercase()
            {
                return Ok(json!({
                    "ok": false,
                    "msg": "Phím này đã dùng cho chức năng khác",
                }));
            }
        }
    }
    // Previous raw `hks` value (None = no entry) for the rollback.
    let old_raw: Option<String> = read_state_map_tolerant(&app)
        .and_then(|m| {
            m.get("hks")
                .and_then(|v| v.as_object())
                .and_then(|h| h.get(&action))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    // Validated RMW of the one entry (Python's `write()`, H1-safe here).
    // Python stores "" for a cleared binding rather than popping the key.
    let write_binding = |val: Option<&str>| -> Result<Value, String> {
        let action = action.clone();
        update_state(&app, |map| {
            let hks = map
                .entry("hks".to_string())
                .or_insert_with(|| Value::Object(Default::default()));
            if !hks.is_object() {
                *hks = Value::Object(Default::default());
            }
            let hks = hks.as_object_mut().unwrap();
            match val {
                Some(v) => {
                    hks.insert(action.clone(), Value::String(v.to_string()));
                }
                None => {
                    hks.remove(&action);
                }
            }
            Ok(true)
        })
    };
    {
        let state: State<AppState> = app.state();
        *state.hotkeys_suspended.lock().unwrap() = false;
    }
    let written = write_binding(Some(txt.as_str()))?;
    let _report = hotkey_register_all(&app);
    // Windows refused the new combo: roll back to the previous binding.
    let registered_ok = {
        let state: State<AppState> = app.state();
        let registered_ok = state
            .hotkeys_ok
            .lock()
            .unwrap()
            .get(&action)
            .copied()
            .flatten()
            .unwrap_or(false);
        registered_ok
    };
    if !txt.is_empty() && !registered_ok {
        let rolled = write_binding(old_raw.as_deref())?;
        let _ = hotkey_register_all(&app);
        let hks = rolled.get("hks").cloned().unwrap_or(json!({}));
        return Ok(json!({
            "ok": false,
            "msg": "Phím này đang bị ứng dụng khác dùng, hãy chọn tổ hợp khác",
            "hks": hks,
        }));
    }
    let hks = written.get("hks").cloned().unwrap_or(json!({}));
    Ok(json!({"ok": true, "text": txt, "hks": hks}))
}

#[tauri::command]
fn make_shortcut(app: AppHandle) -> Result<Value, String> {
    // Python `Api.make_shortcut` (main.py:6452–6482): a save dialog
    // ("Focus Wind.lnk", default folder Desktop) then `create_lnk` at the
    // chosen path; cancel -> {"ok": false, "msg": "Đã hủy"}. The frontend
    // stores the returned path in state.json `lnk` itself. Windows-only:
    // the dialog + COM creation live behind #[cfg(windows)]; elsewhere the
    // command honestly reports that instead of pretending.
    #[cfg(not(windows))]
    {
        let _ = &app;
        return Ok(json!({"ok": false, "msg": "Chỉ tạo được shortcut trên Windows"}));
    }
    #[cfg(windows)]
    {
        use tauri_plugin_dialog::DialogExt;
        let mut dlg = app
            .dialog()
            .file()
            .add_filter("Shortcut", &["lnk"])
            .set_file_name("Focus Wind.lnk")
            .set_title("Tạo shortcut Focus Wind");
        if let Ok(desktop) = app.path().desktop_dir() {
            dlg = dlg.set_directory(desktop);
        }
        let picked = dlg.blocking_save_file();
        let Some(path) = picked else {
            return Ok(json!({"ok": false, "msg": "Đã hủy"}));
        };
        let Some(fs_path) = path.as_path() else {
            return Ok(json!({"ok": false, "msg": "Không đọc được đường dẫn file"}));
        };
        let mut path_str = fs_path.to_string_lossy().into_owned();
        if !path_str.to_lowercase().ends_with(".lnk") {
            path_str.push_str(".lnk");
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        create_lnk_windows(&exe, Path::new(&path_str))?;
        Ok(json!({"ok": true, "path": path_str}))
    }
}

/// `update.json` in the data dir — Python's `UPD_PREF` (main.py:5437):
/// {"auto": true/false}. Missing/torn file -> auto-checks on (true).
fn update_pref_path(app: &AppHandle) -> PathBuf {
    data_dir(app).join("update.json")
}

#[tauri::command]
fn update_auto_get(app: AppHandle) -> Result<bool, String> {
    // Python `update_auto_get` (main.py:5563–5571): any read/parse failure
    // defaults to true.
    let Ok(text) = fs::read_to_string(update_pref_path(&app)) else {
        return Ok(true);
    };
    Ok(serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("auto").and_then(|a| a.as_bool()))
        .unwrap_or(true))
}

#[tauri::command]
fn update_auto_set(app: AppHandle, on: bool) -> Result<bool, String> {
    // L7 FIX: Python's `update_auto_set` (main.py:6492–6496) wrote
    // update.json with a direct `write_text` — a crash mid-write leaves a
    // torn file. This port writes atomically (`.tmp` + rename) like every
    // other preference file; a torn read still defaults to true.
    let text = serde_json::to_string(&json!({"auto": on})).map_err(|e| e.to_string())?;
    atomic_write(&update_pref_path(&app), text.as_bytes())?;
    Ok(true)
}

#[tauri::command]
fn update_install(app: AppHandle) -> Result<Value, String> {
    // Python `Api.update_install` (main.py:6499–6521) ran the installer
    // from the cached `_upd` info and then destroyed the main window. The
    // port fetches the manifest itself (there is no background update
    // worker yet) and enforces the H3 mandatory-sha256 rule inside
    // `update_fetch_and_verify` — no verified hash, no execution, ever.
    // The fetch runs on a plain thread so reqwest's blocking client never
    // builds a runtime inside Tauri's async runtime.
    let fetched = std::thread::spawn(update_fetch_and_verify).join();
    let (version, dest) = match fetched {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Ok(json!({"ok": false, "msg": e})),
        Err(_) => return Ok(json!({"ok": false, "msg": "Luồng cập nhật bị lỗi"})),
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP, like Python's 0x208.
        match std::process::Command::new(&dest)
            .args(["/SILENT", "/NOCANCEL"])
            .creation_flags(0x208)
            .spawn()
        {
            Ok(_) => {
                // The installer overwrites the running app: exit now, like
                // Python destroying MAIN_WIN after launching it.
                app.exit(0);
                Ok(json!({"ok": true, "version": version}))
            }
            Err(e) => Ok(json!({"ok": false, "msg": e.to_string()})),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (&version, &dest, &app);
        Ok(json!({
            "ok": false,
            "msg": "Đã tải và kiểm tra sha256 xong, nhưng bộ cài .exe chỉ chạy được trên Windows",
        }))
    }
}

#[tauri::command]
fn uninstall(app: AppHandle) -> Result<Value, String> {
    // Python `Api.uninstall` (main.py:6524–6558) ran Inno Setup's
    // `unins000.exe` next to the exe. The Tauri NSIS bundle ships
    // `uninst.exe` in the same folder instead, so this locates that.
    // L11 FIX: Python waited a blind ~2 s (`ping -n 3`) for the app to
    // exit before running the uninstaller — if the app was slower, the
    // uninstaller ran while the exe was still locked. This port instead
    // spawns a detached PowerShell waiter that polls for OUR pid to exit
    // and only then runs `uninst.exe /SILENT`, then exits the app.
    //
    // UNVERIFIED: no Windows build/run exists in this sandbox — the
    // uninstaller path, the PowerShell waiter, and the exit-then-uninstall
    // sequence have never run. CI + Ethan's live test only.
    #[cfg(not(windows))]
    {
        let _ = &app;
        return Ok(json!({"ok": false, "msg": "Chỉ gỡ được trên Windows"}));
    }
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let unins = exe.with_file_name("uninst.exe");
        if !unins.is_file() {
            return Ok(json!({"ok": false, "msg": "Chỉ gỡ được bản đã cài bằng bộ cài"}));
        }
        // Best-effort cleanup (Python did the same, ignoring failures):
        // turn autostart off, delete the last user-created shortcut, and
        // delete the Start Menu shortcut. User data in AppData is kept.
        {
            use tauri_plugin_autostart::ManagerExt;
            let _ = app.autolaunch().disable();
        }
        if let Some(lnk) = read_state_map_tolerant(&app)
            .and_then(|m| {
                m.get("lnk")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
        {
            if lnk.to_lowercase().ends_with(".lnk") {
                let _ = fs::remove_file(&lnk);
            }
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            let start_menu = PathBuf::from(appdata)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join("Focus Wind.lnk");
            let _ = fs::remove_file(start_menu);
        }
        let pid = std::process::id();
        let unins_s = unins.to_string_lossy().into_owned();
        let ps = format!(
            "while (Get-Process -Id {} -ErrorAction SilentlyContinue) {{ Start-Sleep -Milliseconds 250 }}; Start-Process '{}' -ArgumentList '/SILENT'",
            pid,
            unins_s.replace('\'', "''")
        );
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &ps,
            ])
            .creation_flags(0x208)
            .spawn();
        app.exit(0);
        Ok(json!({"ok": true}))
    }
}

/// Export the selected notes to a .md file (P1, real). Mirrors Python
/// `export_notes` exactly: starred notes first (stable sort), "# Ghi chú
/// Focus Wind" header, "## [⭐ ]<title>", body, "---" per note; ids=None
/// exports all notes. Read-only on state.json, so a corrupt file can only
/// fail the export, never wipe data.
#[tauri::command]
fn export_notes(app: AppHandle, ids: Option<Value>) -> Result<Value, String> {
    let map = match read_state_validated(&app) {
        Ok(m) => m,
        Err(e) => return Ok(json!({"ok": false, "msg": e})),
    };
    let mut notes: Vec<&Value> = map
        .get("notes")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    if let Some(ids) = ids {
        let Some(list) = ids.as_array() else {
            return Ok(json!({"ok": false, "msg": "ids phải là danh sách"}));
        };
        let mut want = std::collections::HashSet::new();
        for i in list {
            if let Some(n) = i.as_i64() {
                want.insert(n);
            } else if let Some(f) = i.as_f64() {
                want.insert(f as i64);
            }
        }
        notes.retain(|n| {
            n.get("id")
                .and_then(|id| id.as_i64().or_else(|| id.as_f64().map(|f| f as i64)))
                .map(|id| want.contains(&id))
                .unwrap_or(false)
        });
    }
    if notes.is_empty() {
        return Ok(json!({"ok": false, "msg": "Không có ghi chú"}));
    }
    // Stable sort, starred first — Python: sorted(key=lambda x: 1 if x.get("s") else 0, reverse=True).
    notes.sort_by(|a, b| {
        let sa = a.get("s").and_then(|v| v.as_bool()).unwrap_or(false);
        let sb = b.get("s").and_then(|v| v.as_bool()).unwrap_or(false);
        sb.cmp(&sa)
    });
    let mut lines: Vec<String> = vec!["# Ghi chú Focus Wind\n".to_string()];
    for n in notes {
        let star = if n.get("s").and_then(|v| v.as_bool()).unwrap_or(false) {
            "⭐ "
        } else {
            ""
        };
        let title = n
            .get("t")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Không tiêu đề");
        let body = n.get("b").and_then(|v| v.as_str()).unwrap_or("");
        lines.push(format!("## {}{}\n", star, title));
        if !body.is_empty() {
            lines.push(format!("{}\n", body));
        }
        lines.push("---\n".to_string());
    }
    let md = lines.join("\n");
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .add_filter("Markdown", &["md"])
        .set_file_name("FocusWind_Notes.md")
        .set_title("Xuất ghi chú ra Markdown")
        .blocking_save_file();
    let Some(path) = picked else {
        return Ok(json!({"ok": false, "msg": "Đã hủy"}));
    };
    let Some(fs_path) = path.as_path() else {
        return Ok(json!({"ok": false, "msg": "Không đọc được đường dẫn file"}));
    };
    // Python appends ".md" when the chosen name does not end with it
    // (it does NOT replace an existing extension: "notes.txt" -> "notes.txt.md").
    let mut path_str = fs_path.to_string_lossy().into_owned();
    if !path_str.to_lowercase().ends_with(".md") {
        path_str.push_str(".md");
    }
    match fs::write(&path_str, md.as_bytes()) {
        Ok(()) => Ok(json!({"ok": true, "path": path_str})),
        Err(e) => Ok(json!({"ok": false, "msg": e.to_string()})),
    }
}

// ---------------------------------------------------------------------------
// Tray icon — code-generated 32x32 rounded square in the app accent (#0078d4).
// Placeholder art for P0; the author's icon.ico is NOT bundled (see README).
// ---------------------------------------------------------------------------

fn tray_icon_image() -> Image<'static> {
    const S: u32 = 32;
    const R: i32 = 8; // corner radius
    let mut rgba = vec![0u8; (S * S * 4) as usize];
    for y in 0..S {
        for x in 0..S {
            let (cx, cy) = (x as i32, y as i32);
            let nx = cx.clamp(R, S as i32 - 1 - R);
            let ny = cy.clamp(R, S as i32 - 1 - R);
            let dx = cx - nx;
            let dy = cy - ny;
            if dx * dx + dy * dy <= R * R {
                let i = ((y * S + x) * 4) as usize;
                rgba[i] = 0x00;
                rgba[i + 1] = 0x78;
                rgba[i + 2] = 0xD4;
                rgba[i + 3] = 0xFF;
            }
        }
    }
    Image::new_owned(rgba, S, S)
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // A second launch wakes the running instance instead of opening a dupe.
            // P4: re-creates the window when it was destroyed (tray RAM trick).
            show_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        // P3 hotkeys: the plugin owns OS registration; the handler looks
        // the pressed shortcut up in AppState.hotkeys_map and dispatches
        // it. Only Pressed events fire an action (no double-fire on release).
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() != tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        return;
                    }
                    let action = {
                        let state: State<AppState> = app.state();
                        let action = state
                            .hotkeys_map
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|(sc, _)| sc == shortcut)
                            .map(|(_, a)| a.clone());
                        action
                    };
                    if let Some(action) = action {
                        dispatch_hotkey(app, &action);
                    }
                })
                .build(),
        )
        .manage(AppState {
            widget_dirty: Mutex::new(false),
            quitting: Mutex::new(false),
            mp_now: Mutex::new(Value::Null),
            state_lock: Mutex::new(()),
            win_normal: Mutex::new(None),
            win_last_save: Mutex::new(Instant::now()),
            glint: GlintState {
                pinned: Mutex::new(false),
                dock: Mutex::new(false),
                collapsed: Mutex::new(false),
                style: Mutex::new("island".to_string()),
                drag_ended: Mutex::new(0),
                dragging: Mutex::new(false),
                grace_until: Mutex::new(None),
                preview_gen: Mutex::new(0),
                preview_pos: Mutex::new(None),
                preview_until: Mutex::new(None),
                full_pos: Mutex::new(None),
            },
            hotkeys_suspended: Mutex::new(false),
            hotkeys_ok: Mutex::new(HashMap::new()),
            hotkeys_map: Mutex::new(Vec::new()),
            audio: AudioState::new(),
        })
        .invoke_handler(tauri::generate_handler![
            mode,
            app_ver,
            load,
            save,
            state_ver,
            title,
            wd_dirty,
            wd_close_ok,
            media,
            key,
            mp_now,
            todo_toggle,
            amb_cmd,
            mood_set,
            mp_pick,
            mp_load,
            mp_save,
            bg_pick,
            bg_save,
            bg_load,
            bg_clear,
            notify,
            front,
            chrome,
            island,
            glint_quit,
            drag_start,
            drag_to,
            drag_end,
            pomo_toggle,
            pomo_skip,
            pomo_reset,
            note_add,
            go_home,
            glint_cfg,
            pick_shortcut_file,
            run_shortcut,
            glint_pin,
            glint_collapse,
            glint_reveal,
            glint_preview,
            hotkeys_get,
            hotkeys_suspend,
            hotkeys_reset,
            hotkey_set,
            autostart_get,
            autostart_set,
            make_shortcut,
            update_auto_get,
            update_auto_set,
            update_install,
            uninstall,
            export_notes,
            open_url,
            audio_play,
            audio_pause,
            audio_resume,
            audio_next,
            audio_prev,
            audio_vol,
            audio_mute,
            audio_seek,
            audio_repeat,
            audio_stop,
            audio_status,
            audio_amb,
            audio_amb_vol,
            audio_amb_pause,
            audio_amb_status
        ])
        .setup(|app| {
            // Tray icon: minimal menu (Show / Quit), like the Python 1.5.0 tray.
            let show = MenuItem::with_id(app, "show", "Mở Focus Wind", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Thoát hẳn", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let _tray = TrayIconBuilder::with_id("main")
                .icon(tray_icon_image())
                .tooltip("Focus Wind")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        // P4: re-creates the window when it was destroyed.
                        show_main_window(app);
                    }
                    "quit" => {
                        win_save_current(app);
                        app.exit(0)
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        // P4: re-creates the window when it was destroyed.
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;

            // P4: the main window is built in code now (create_main_window),
            // not from tauri.conf.json — setup() and every re-create path
            // share the one helper. A failed first build is surfaced with
            // a notification instead of failing startup: the tray stays
            // alive and Show retries the build.
            if let Err(e) = create_main_window(app.handle()) {
                use tauri_plugin_notification::NotificationExt;
                let _ = app
                    .notification()
                    .builder()
                    .title("Focus Wind")
                    .body(format!("Không mở được cửa sổ chính: {}", e))
                    .show();
            }

            // P4: the rodio auto-advance watcher (one thread, 250 ms poll).
            {
                let app2 = app.handle().clone();
                std::thread::spawn(move || audio_watch_loop(app2));
            }

            // Restore Glint on startup when it was on (Python starts the
            // --glint process with the app when `isl` is true). A bad or
            // missing state file simply means "don't restore" — never fail
            // startup over it. This is the same 2nd-WebView2 cost Python
            // paid; it is only created when `isl` is true.
            if serde_json::from_str::<Value>(&read_text_or(&state_path(app.handle()), "{}"))
                .ok()
                .and_then(|v| v.get("isl").and_then(|g| g.as_bool()))
                .unwrap_or(false)
            {
                let _ = glint_show(app.handle());
            }

            // P3: register the global hotkeys (supervised — one refused
            // binding never kills the others; failures are recorded in
            // AppState.hotkeys_ok and emitted as fw:hotkey-failed).
            let _ = hotkey_register_all(app.handle());

            // P4: the close/move/resize handlers now live in
            // install_main_handlers(), installed by create_main_window()
            // — including on every re-create. The close behaviour itself:
            // dirty -> prevent_close + fw:close-ask (P1 guard, unchanged);
            // gk on -> DESTROY the window (tray RAM trick, was hide in
            // P0); gk off -> really close (exit unless Glint is open).
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Focus Wind");
}
