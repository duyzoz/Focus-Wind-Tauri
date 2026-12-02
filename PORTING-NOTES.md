# Porting notes — Focus Wind Python → Rust + Tauri 2

Source: Twilight-Stargazing/Focus-Wind, HEAD `fb82e8b`, v1.5.0.
Python side: `main.py` (~3,812 lines) + `ui/index.html` (~2,022 lines, vanilla).
Author's own map: `PROJECT_MAP.md` (read via GitHub API; the on-disk clone was
never touched, per the port's rules).

## 1. Api method → Tauri command map

Command names are identical to the Python `Api` methods so the frontend shim
needs no per-method rename. Status: **real** (implemented, phase in brackets).
No stubs remain — P4 closed the last one (`key`).

| Python `Api` method | Tauri command | P0 status | Notes |
|---|---|---|---|
| `mode()` | `mode` | real | returns `"app"` (P0 has one process/window) |
| `app_ver()` | `app_ver` | real | `"1.5.0"` (mirrors `version.py`) |
| `load()` | `load` | real | state.json as text, `"{}"` if missing |
| `save(data)` | `save` | real | atomic `.tmp` + rename |
| `state_ver()` | `state_ver` | real | `"{mtime_ns}-{size}"` (Glint poll key) |
| `title(text)` | `title` | real | `window.set_title` |
| `wd_dirty(d)` | `wd_dirty` | real | flag in `AppState`; P1 enforces the close guard |
| `wd_close_ok()` | `wd_close_ok` | real | clears flag, sets `quitting`, closes window |
| `media()` | `media` | **real (P4)** | in-app rodio report wins when playing (or paused < 600 s); else WinRT SMTC session (Windows, UNVERIFIED); guarded `.get()` reads only (L2) |
| `key(name)` | `key` | **real (P4)** | in-app rodio wins by `mp_active`; else WinRT `TryTogglePlayPause/SkipNext/SkipPreviousAsync` (Windows, UNVERIFIED); else `keybd_event` media VKs; non-Windows without a track → honest error |
| `mp_now(d)` | `mp_now` | real | truncates title 200 / artist 80, stamps `t`, writes music_now.json |
| `todo_toggle(id, line, checked)` | `todo_toggle` | **real (P1)** | validated RMW, pure-Rust marker toggle (H2 fix), `Ok(false)` on no-write (M4), emits `fw:todo-toggle` → `sbTodoSync` |
| `amb_cmd(cmd, key, val)` | `amb_cmd` | **real (P1, state side)** | updates `state.json amb.*`, emits `fw:amb-cmd` → `sbAmbSync`; rodio playback is P4 (done — `audio_amb*`) |
| `mood_set(e, n, t)` | `mood_set` | **real (P1)** | validated RMW, `Ok(false)` on no-write (M4), emits `fw:mood-set` → `sbMoodSync` |
| `mp_pick(room)` | `mp_pick` | **real (P1)** | multi-select audio dialog, `mp_expand` recursive dir expand, room cap (default 500), cancel → `[]` |
| `mp_load()` | `mp_load` | real | music.json as text |
| `mp_save(data)` | `mp_save` | real | atomic write |
| `bg_pick()` | `bg_pick` | real | dialog plugin; 40 MB cap; returns data-URI |
| `bg_save(data)` | `bg_save` | real | `data:image/*`, b64 ≤ 30 MB → `background.jpg` |
| `bg_load()` | `bg_load` | real | `data:image/jpeg;base64,...` or `""` |
| `bg_clear()` | `bg_clear` | real | deletes `background.jpg` |
| `notify(title, body)` | `notify` | real | notification plugin (was PowerShell + WinRT toast) |
| `front()` | `front` | real | unminimize + show + focus |
| `chrome(dark, bg, fg)` | `chrome` | real (partial) | `set_theme` only; DWM titlebar colours = P1 (Windows) |
| `island(on)` | `island` | **real (P2)** | lazy 2nd window; `isl` via validated RMW; hide keeps window alive |
| `glint_quit()` | `glint_quit` | **real (P2)** | `isl=false` + destroy owned window (M2: no title search / kill) |
| `drag_start(seq)` / `drag_to(dx,dy)` / `drag_end(seq)` | same | **real (P2)** | native `start_dragging`; `drag_to` stays a no-op (Python too) |
| `pomo_toggle/skip/reset()` | same | **real (P1)** | emit `fw:pomo-toggle/skip/reset` → frontend `pomoToggle/Skip/Reset()` (JS Pomodoro stays frontend-side) |
| `note_add()` | `note_add` | **real (P1)** | emits `fw:note-add` → frontend `noteAdd()` |
| `go_home()` | `go_home` | **real (P2)** | dock <-> float (top-centre / 48 px below top), grace-guarded |
| `glint_cfg()` | `glint_cfg` | **real (P2)** | `{pin, dock, collapsed, gs, gh}`; reconciles native size with `gs` |
| `pick_shortcut_file()` | `pick_shortcut_file` | **real (P2)** | exe/lnk/bat/cmd filter + all-files filter; cancel -> ok:false |
| `run_shortcut(action, target)` | `run_shortcut` | **real (P2)** | app via opener, web arbitrary (Python parity), cmd via fw:* events |
| `glint_pin(on)` / `glint_collapse()` / `glint_reveal()` / `glint_preview()` | same | **real (P2)** | pin in island.json; collapse shrinks window to peek tab; preview 3 s |
| `hotkeys_get()` | `hotkeys_get` | real | `hks` overrides over the 17 `HK_ACTIONS` defaults |
| `hotkeys_suspend(on)` | `hotkeys_suspend` | **real (P3)** | suspends/resumes all 17 global hotkeys |
| `hotkeys_reset()` | `hotkeys_reset` | **real (P3)** | resets `hks` overrides to defaults |
| `hotkey_set(action, key_str)` | `hotkey_set` | **real (P3)** | validation + dup check + rollback on Windows refusal |
| `autostart_get()` / `autostart_set(on)` | same | real | autostart plugin |
| `make_shortcut()` | `make_shortcut` | **real (P3)** | `.lnk` creation (IShellLink, Windows-only) |
| `update_auto_get()` / `update_auto_set(on)` | same | **real (P3)** | update preference (`update.json`) |
| `update_install()` | `update_install` | **real (P3)** | download installer + run it (keep latest.json flow, mandatory sha256) |
| `uninstall()` | `uninstall` | **real (P3)** | NSIS uninstaller instead of Inno `unins000.exe` |
| `export_notes(ids)` | `export_notes` | **real (P1)** | exact Python `.md` format, starred first, save dialog, cancel → `{"ok": false}` |
| `open_url(url)` | `open_url` | real | whitelist: GitHub repo + Discord invite only |

54 commands registered in total.

## 2. State — keep the exact Python format

- Single JSON file, `%APPDATA%\Focus Wind\state.json` on Windows
  (Tauri `app_data_dir` on Linux dev). Atomic writes via `.tmp` + rename.
- The backend treats state as an **opaque string** — the schema lives in the
  frontend (`mig()` / `DEF` / `DEF2` in `index.html`). No new fields invented.
- `KEYS` (40, saved by the frontend): notes, acc, bg1, bg2, ib1, ib2, isl, fx,
  seen, tour, pt, nt, pomo, hk, font, mood, gp, presets, sm, sp, lnk, hks, hkv,
  ap, amb, stats, task, pq, pa, ram, ro, ra, bgi, gh, gk, gs, sb, sbp, sbp_idx.
- Defaults (frontend `DEF`/`DEF2`): accent `#0078d4`, bg `#202020`, Pomodoro
  focus 2700s / short 300s / long 900s, `gk: true` (minimize-to-tray), Glint
  style `island`, `gh: {on: true, delay: 3, open: 'hover'}`.
- `music.json`: playlist + position (separate file so Glint need not reload state).
- `music_now.json`: now-playing shared between app and Glint, **2h TTL**
  (`t` = unix seconds; stale entries are ignored).
- `background.jpg`: custom background, stored shrunk by the frontend.
- Old data folder `%APPDATA%\RWindUI` is migrated by the Python app on first run;
  the Tauri port does NOT re-implement that migration yet (TODO P1 — anyone who
  ran Python 1.5.0 already has the new folder).

## 3. Frontend adaptation (P0)

Only two edits to the author's `ui/index.html` (259,175 B → 260,735 B):

1. The bridge helper (was line 686) is replaced by a Tauri shim. All calls go
   through the single helper `api(n, ...a)`, so no other call site is touched:
   the shim maps positional args to named args per method (`__TAURI_ARGS` table)
   and calls `window.__TAURI__.core.invoke(n, {...})`. It also defines
   `window.pywebview = {api: Proxy...}` for any direct `pywebview.api.X()` use.
2. After the `pywebviewready` listener registration, a 50 ms timer dispatches
   `new Event('pywebviewready')` when `window.__TAURI__` exists — that is the
   event the app's `init()` waits for. The shim defines `window.pywebview`, so
   the 2500 ms fallback does not double-init.
3. `tauri.conf.json` sets `app.withGlobalTauri: true` (needed for vanilla JS,
   no npm build) and a CSP allowing the file's inline `<script>`/`<style>`
   (`'unsafe-inline'`) plus `connect-src ipc: http://ipc.localhost`.

Everything else — CSS, layout, Vietnamese strings, all 7 pages — is byte-identical
to the author's file. The 6 SFX mp3s are copied to `frontend/sounds/` so the
frontend's `new Audio(...)` references resolve.

4. P4 frontend transport rewire (2026-12-02): the music player and the ambient
   engine no longer use HTML5 `<audio>` — only their sound-producing layer moved
   to the Rust rodio engine, via 15 new `audio_*` commands (see §6). `MA` is now
   a proxy object with the same surface (`paused`, `currentTime`, `duration`,
   `volume`, `muted`, `loop`, `src`, `play()`, `pause()`, `onplay/onpause/
   ontimeupdate/onloadedmetadata/onplaying/onended/onerror`) that polls
   `audio_status` every 300 ms; `mpUrl()` is kept but unused (rodio takes the
   raw file path, which also dodges the B4 `%` bug entirely). Ambient `apply()` /
   `ambToggle()` / the sleep-timer fade now call `audio_amb*` instead of
   touching `<audio>` elements; `mpInit` restores the playing track + ambient
   state from `audio_status`/`audio_amb_status` after a window re-create. All
   UI behaviour, state shapes (`S`, `music.json`, `amb` settings) and
   user-facing strings are unchanged; `node --check` passes on the extracted
   script. The Pomodoro chime still uses WebAudio (`ctx()`/`AC`) — it stays
   frontend-side, so it does NOT sound while the window is destroyed (tray mode).

## 4. Architecture deltas (Python → Tauri)

| Python (v1.5.0) | Tauri port |
|---|---|
| 3 processes: main, `--glint`, `--keeper` + file/socket IPC | 1 process, 2 windows (main + Glint in P2); IPC gone |
| `RegisterHotKey` (Win32) + worker thread, 17 actions | `tauri-plugin-global-shortcut` 2.5.0 (P3) |
| Tray hand-rolled Win32 (`Shell_NotifyIconW`, ~140 lines) | Tauri core tray-icon (Show / Quit) |
| File dialogs via Win32 API | `tauri-plugin-dialog` |
| Autostart via registry Run key / `.lnk` | `tauri-plugin-autostart` |
| Toast via PowerShell + WinRT | `tauri-plugin-notification` |
| Updater: `latest.json` + sha256 + direct exe | keep the same flow (P3), not the plugin updater |
| RAM: WebView2 flags + `MemoryUsageTargetLevel` + `EmptyWorkingSet` | mostly unnecessary; keep the `fx` (reduce effects) toggle |
| Music: frontend HTML5 audio | P4 rodio in Rust backend (plays with window closed) |
| Media session: `winrt` (Spotify/YouTube now-playing) | P4: `windows` crate, `#[cfg(windows)]`, UNVERIFIED (no Tauri plugin exists) |
| `Island` class ~900 lines Win32 (region/morph/easing) | P2: 2nd window (frameless/transparent/always-on-top) + CSS |
| Python `evaluate_js` → JS (`sbTodoSync`, `sbMoodSync`, `sbAmbSync`, `HK_JS`, `nav`, …) | P1/P2: Tauri events (`emit`/`listen`) |
| Single-instance: mutex + `wake_app` | `tauri-plugin-single-instance` |
| Build: PyInstaller onedir + Inno Setup, ~26–28 MB installer | `cargo tauri build` → NSIS + portable, ~5–8 MB expected |

## 5. Known gaps / TODOs (P0)

- `chrome()`: DWM titlebar colours implemented in P1 with the `windows` crate,
  `#[cfg(windows)]` — UNVERIFIED (no Windows target in this sandbox).
- Close guard: done in P1 — dirty + X → `prevent_close` + `fw:close-ask` event,
  frontend shows its existing `wdCloseAsk`; `wd_close_ok` closes.
- Window size/position: done in P1 — mirrors Python `window.json` (`{"r":[l,t,r,b],"max"}`),
  restore on start, save on close/move/resize (throttled 500 ms).
- State safety (H1/M1/M4/H2): done in P1 — `read_state_validated` (3 retries, refuse
  on unreadable file), `update_state` (validated RMW), in-process `state_lock`
  serializing all state writes; no false success in `todo_toggle`/`mood_set`.
- Frontend event glue: done in P1 — `frontend/index.html` listens for
  `fw:pomo-toggle/skip/reset`, `fw:note-add`, `fw:close-ask`, `fw:todo-toggle`,
  `fw:mood-set`, `fw:amb-cmd` and calls the existing JS handlers.
- Glint auto-restore on startup: done (coordinator follow-up to P2) — when `isl` is
  true in state.json, `setup()` calls `glint_show()`; a bad/missing state file
  simply skips the restore. P2's "no restore" gap is closed.
- `media()` (P4): in-app rodio report wins when playing; external now-playing
  via WinRT SMTC (Windows-only, UNVERIFIED).
- Tray RAM trick (P4): X with `gk` on DESTROYS the main window (was: hide) —
  see §6. Dirty guard + geometry save unchanged.
- `hotkeys_get` returns defaults + `hks` overrides; the legacy single `hk`
  string field is not consulted (Python's `hk_string` migrates it in `mig()`).
- Tray icon is a code-generated placeholder (blue rounded square); the author's
  `icon.ico` is NOT bundled (no license to redistribute it); replace with a
  proper icon before any public release.
- Glint (P2, done): 2nd window `index.html#island`, frameless / transparent /
  always-on-top, created lazily on first `island(true)`, destroyed by
  `glint_quit`. Pin + pill position persist in `island.json` (Python's
  format, NOT state.json — `gh` is only the auto-collapse prefs). No GDI
  region morphs: pill shape is CSS border-radius in a transparent window,
  collapse/reveal are instant, and a collapsed window is RESIZED to the
  peek tab (144x12, sidebar 8x120) so the invisible area stops eating
  clicks. The 90 ms auto-hide tick lives in the Glint window's JS
  (Python's `watch_glint` interval). M2 is NOT reproduced: every Glint op
  goes through the owned `get_webview_window("glint")` handle. Deliberate
  gaps: Glint does NOT auto-restore on app restart (no window is created
  at startup — first `island(true)` only, so after a restart the user must
  toggle Glint once); `show()` may take focus (Tauri has no
  show-without-focus); the tick only sees activity inside the Glint window
  (no system-wide idle); media shortcut keys now use P4 `key` (rodio, then
  WinRT SMTC on Windows). All Windows-only behaviour
  (transparent/frameless rendering, always-on-top, native drag) is
  UNVERIFIED — needs Ethan's Windows run.
- No Windows build attempted yet; `tauri build` on Windows goes through
  GitHub Actions (P3). `cargo check` on Linux needs the `.sysroot/` env
  (see README) because the base image cannot install the stock `-dev` packages.

## 6. P4 — rodio audio + WinRT media session + tray RAM trick (done 2026-12-02)

`cargo check` exit 0, zero warnings; `node --check` passes on the extracted
frontend script. No stubs remain: all 54 commands are implemented for real.

### Rodio engine (`AudioState` in `main.rs`, rodio 0.20.1)

- One `OutputStream` shared by one music `Sink` and one `Sink` per ambient key
  (rain/lofi/fire/wind/typing/city), all looping via `Source::repeat_infinite()`.
- **`OutputStream` is `!Send` on EVERY platform** — cpal deliberately marks its
  `Stream` so for consistent behaviour — so it can never live in `AppState`
  (Tauri requires managed state to be `Send + Sync`). A dedicated guardian
  thread creates the stream, hands the (Send) `OutputStreamHandle` back over a
  channel, and parks forever holding the stream alive. Only the handle lives in
  `AppState`; a guardian that exited (only on error) is retried on the next call.
  No `unsafe impl Send` anywhere.
- Music sink is created lazily (first play); ambient sinks are created per key
  on `audio_amb(on=true)` and dropped on `off` — mirroring the old `<audio>`
  lifecycle. Volume-only changes never restart a loop.
- A 250 ms background watcher thread advances the queue itself when the window
  is destroyed (repeat modes 0/1/2), and refreshes `music_now.json` from backend
  state on backend-initiated changes; while the window is alive it only latches
  `ended` and the frontend advances (its `onended` handler).
- Ambient files are resolved in order: bundled resources dir (`sounds/` or
  `frontend/sounds/`), exe dir / `../frontend/sounds`, cwd
  `frontend/sounds` or `sounds`. `tauri.conf.json` bundles
  `../frontend/sounds/*.mp3` as resources.
- New commands (15): `audio_play(path, queue, index, rp)`, `audio_pause`,
  `audio_resume`, `audio_next`, `audio_prev`, `audio_vol(vol)`,
  `audio_mute(muted)`, `audio_seek(secs)`, `audio_repeat(rp)`, `audio_stop`,
  `audio_status`, `audio_amb(key, on, vol)`, `audio_amb_vol(key, vol)`,
  `audio_amb_pause(paused)`, `audio_amb_status`.

### `key()` / `media()` — WinRT (Windows, `#[cfg(windows)]`, UNVERIFIED)

- `media()`: Python priority — in-app rodio report wins when playing (or paused
  < 600 s with no external session playing); otherwise the external SMTC
  session's now-playing (`title`/`artist`/`playing`/`src`/`t`, 2h TTL). All
  optional fields read via guarded `.get()` (L2) — never indexed unguarded.
- `key(name)`: in-app wins by `mp_active` (playing, or paused < 600 s with no
  external playing); else WinRT `TryTogglePlayPauseAsync` /
  `TrySkipNextAsync` / `TrySkipPreviousAsync` on the picked session; else
  `keybd_event` media VKs (prev `0xB1`, play `0xB3`, next `0xB0`). Session pick
  mirrors Python: current session if not own, else first with
  `PlaybackStatus == Playing (4)`, else first non-own session. `IAsyncOperation`
  is awaited via `windows_future::Async::join()` (no blocking `get()` exists).
- Deliberate gaps vs Python: no window-title site guessing, so browser sessions
  report `src` as "Chrome"/"Edge", not "YouTube"/"YouTube Music"; no
  `keybd_event` fallback for volume keys (rodio has no system-volume control) —
  volume hotkeys with no window and no in-app track are no-ops. None of the
  WinRT code has been compiled or run anywhere — CI is the first Windows compile.

### Tray RAM trick (replaces the P0 hide-on-X)

- No `windows` array in `tauri.conf.json`: the main window is created at
  runtime by `create_main_window(app)` (label `"main"`, 1100×720, min 820×560,
  resizable, `win_restore` geometry, close handler installed), shared by
  `setup()` and every re-create path.
- X with `gk` on and the Widget not dirty: the close proceeds and the WebView2
  window is DESTROYED — only the Rust core keeps running (tray, Glint, hotkeys,
  rodio). Dirty → `prevent_close` + `fw:close-ask`, never destroyed. Geometry
  is saved on close. `gk` off → really close: exit unless the Glint window is
  open (then the process stays alive and the tray can re-create main).
- `show_main_window(app)` re-creates on tray Show / left-click /
  single-instance wake / `front()` / `main_toggle`; a failed re-create is
  surfaced via notification, never silently lost. `emit_to_main_recreate`
  re-creates + delays the emit 1 s (fresh page needs listeners) for Pomodoro
  toggle/skip/reset, `note_add`, nav. Music/vol/ambient hotkeys use routes
  instead: window alive → `fw:mp-key` / `fw:mp-vol` / `fw:amb-toggle` events;
  window gone → `press_media` direct / rodio vol ±5/mute / backend ambient
  pause flip.
- Risks: window re-create is a fresh page load (1 s emit delay is best-effort);
  the sleep-timer fade is frontend-driven, so destroying the window mid-fade
  leaves ambient sounds at the faded volume; `audio_repeat` mid-track reloads
  the track from its current position (brief re-decode gap).

### Honest limits (P4)

- mp3 duration comes from `Decoder::total_duration()` — mp3s without a Xing
  header report 0, so the seek bar shows 0:00 total for those files (position
  still tracks). Seek on such files is best-effort.
- Pomodoro chime is WebAudio in the frontend — silent while the window is
  destroyed (tray mode).
- All WinRT behaviour (now-playing, media keys, session pick) is UNVERIFIED
  until a Windows build + Ethan's live test.
