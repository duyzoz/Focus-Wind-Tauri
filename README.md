# Focus Wind — Rust + Tauri 2 port

Real port of [Twilight-Stargazing/Focus-Wind](https://github.com/Twilight-Stargazing/Focus-Wind)
(v1.5.0, commit `fb82e8b`) from Python + pywebview to Rust + Tauri 2.
The author's UI (`frontend/index.html`, vanilla HTML/CSS/JS, ~2,022 lines) is reused
as-is; only the JS bridge (`pywebview.js_api`) is replaced by Tauri `invoke()` calls.
The author explicitly blessed reusing the UI, and the repo has no LICENSE file
(all rights reserved by default) — this port is for personal use; ask the author
before redistributing it publicly.

## Status: P4 done — all 54 commands implemented for real, no stubs remain. Audio + media session + tray RAM trick (2026-12-02, cargo check exit 0, zero warnings; node --check pass)

What works in P0:
- Main window (1100×720, min 820×560, title "Focus Wind") serving the author's UI.
- `state.json` / `music.json` / `music_now.json` load-save in the **exact Python
  formats** (same files, same folder `%APPDATA%\Focus Wind`, atomic `.tmp` + rename).
  Existing users keep their notes, Pomodoro history, hotkeys, mood and widgets.
- Core `Api` commands implemented for real: `load`, `save`, `state_ver`, `app_ver`,
  `mode`, `title`, `mp_load`, `mp_save`, `mp_now`, `media` (in-app rodio player
  first, then WinRT SMTC session on Windows — UNVERIFIED), `key` (media keys:
  rodio, then WinRT, then `keybd_event` — UNVERIFIED), `bg_pick` (file dialog),
  `bg_save`, `bg_load`, `bg_clear`, `notify`, `front`,
  `chrome` (theme only), `hotkeys_get` (read-only), `autostart_get`/`autostart_set`,
  `open_url` (whitelisted: GitHub repo + Discord invite), `wd_dirty`/`wd_close_ok`.
- Tray icon (Show / Quit), single-instance (second launch wakes the running
  window), autostart, dialogs, notifications.
- **Tray RAM trick (P4):** with `gk` on, X DESTROYS the main WebView2 window
  entirely (was: hide) — only the Rust core keeps running (tray, Glint,
  hotkeys, rodio audio). Tray Show / left-click / second launch re-creates it
  with the saved geometry. Dirty Widget still blocks the close (`fw:close-ask`).
- **Rodio audio (P4):** music + the 6 ambient sounds play in the Rust backend
  and keep playing with the window closed; the frontend's `MA` player and
  ambient engine are proxies over 15 `audio_*` commands. See PORTING-NOTES §6.

What does NOT work yet (see `PORTING-NOTES.md` for the full map):
- Updater (P3) and CI (GitHub Actions windows-latest) — no Windows build has
  been attempted yet, so all `#[cfg(windows)]` code (WinRT media session,
  DWM colours, Glint rendering) is UNVERIFIED.

## Layout

```
focus-wind-tauri/
├── README.md                  this file
├── PORTING-NOTES.md           Python Api method -> Tauri command map + deltas
├── frontend/
│   ├── index.html             author's ui/index.html, bridge shim applied (P0)
│   └── sounds/                the 6 SFX mp3s (city, fire, lofi, rain, typing, wind)
├── src-tauri/
│   ├── Cargo.toml             tauri 2.13 + autostart/single-instance/dialog/
│   │                          notification/opener plugins, serde, base64
│   ├── tauri.conf.json        productName "Focus Wind", frontendDist ../frontend,
│   │                          withGlobalTauri: true, NSIS + MSI bundle targets
│   ├── build.rs               tauri_build::build()
│   ├── icons/icon.png         placeholder icon (generated, NOT the author's icon.ico)
│   └── src/main.rs            backend: state, all 54 commands, tray, destroy/recreate-on-tray, rodio audio
├── scripts/
│   └── cargo-check.sh         Linux: cargo check with the sysroot env (see below)
└── .sysroot/                  Linux build sysroot (generated, gitignored, see below)
```

## Build

### Windows (release target — via GitHub Actions, not yet wired)

```powershell
cargo install tauri-cli --version "^2"
cargo tauri build
```

Produces an NSIS installer + portable exe (~5–8 MB expected, vs ~26–28 MB for the
Python/PyInstaller build). WebView2 runtime is required on the machine (as with
the Python build). No Windows build has been attempted yet — CI comes with P3.

### Linux (development / verification only)

`cargo check` needs the Tauri Linux system libraries (GTK3, WebKitGTK 4.1,
ayatana-appindicator, librsvg). This machine's base image pins a custom
`libzstd1` (`1.5.5+dfsg2-2build1.1+hatch2`) whose binary differs substantially
from stock, so the stock `-dev` packages cannot be installed via apt without
downgrading that core library — **we do not downgrade it**. Instead the dev
packages are extracted into a local sysroot (no system files touched):

```sh
# (re)generate the sysroot from the apt package lists:
scripts/make-sysroot.sh        # downloads the -dev closure, extracts to .sysroot/
# then check with the sysroot env:
scripts/cargo-check.sh         # PKG_CONFIG_SYSROOT_DIR=.sysroot cargo check
```

`cargo check` passes on this machine with that script. Plain `cargo check`
without the sysroot env fails at `gdk-sys` (missing `gdk-3.0.pc`) — expected.

## Phases

- **P0 (done):** scaffold, main window, state, core commands, tray, single-instance.
- **P1 (done 2026-12-02, cargo check exit 0, zero warnings):** Notes/Pomodoro/Mood —
  `export_notes`, `todo_toggle`, `mood_set`, `mp_pick`, `note_add`, `pomo_*` (via
  `fw:*` events), `amb_cmd` (state side), Widget close guard (`fw:close-ask` →
  `wdCloseAsk`), window geometry persistence (`window.json`), `chrome` DWM colours
  (Windows-only, UNVERIFIED). State safety: validated reads (H1), single-writer
  lock (M1), no false success (M4), pure-Rust todo toggle (H2). Frontend bugs
  B1–B6 all fixed (`node --check` pass); event glue for the `fw:*` events added.
- **P2:** Glint window — second frameless/transparent/always-on-top window,
  `Island` morph/region/drag via window API + CSS, Widget sidebar 6×7,
  `island`/`glint_*`/`drag_*`/`pomo_*`/`note_add`/`run_shortcut` commands,
  Glint<->main communication via Tauri events (replacing Python `evaluate_js`).
- **P3:** global hotkeys (`tauri-plugin-global-shortcut`, 17 actions, validation +
  duplicate detection + rollback), updater (keep the `latest.json` + sha256 flow),
  `make_shortcut`, `uninstall` (NSIS uninstaller), CI (GitHub Actions windows-latest).
- **P4 (done 2026-12-02, cargo check exit 0, zero warnings; node --check pass):**
  rodio music + 6 SFX in the Rust backend (music keeps playing when the UI
  window is closed — guardian thread owns the `!Send` OutputStream), WinRT
  media session via the `windows` crate (Spotify/YouTube now-playing,
  `key()` media keys — UNVERIFIED, no Windows build yet), RAM trick: the
  WebView2 window is destroyed entirely on X-to-tray and re-created on Show.

## Honest limits (from the author's own verdict)

- When the window is open, WebView2 eats 70–100 MB+ in **both** the Python and
  the Tauri builds — Tauri is not 10–20 MB with the window open. The real wins
  are faster startup, a few MB when running in the tray, and a smaller installer.
- `rust-anything` (partial Rust) was evaluated and rejected for this app: it only
  speeds up heavy computation, and Focus Wind is UI + Windows API calls.
- P4 limits: mp3s without a Xing header report 0 duration (seek bar shows 0:00
  total, position still tracks); the Pomodoro chime is WebAudio in the frontend,
  so it is silent while the window is destroyed (tray mode); destroying the
  window mid sleep-timer fade leaves ambient sounds at the faded volume;
  browser SMTC sessions report `src` as "Chrome"/"Edge" (no window-title site
  guessing); volume hotkeys with no window and no in-app track are no-ops.
  All WinRT behaviour is UNVERIFIED until a Windows build + live test.
