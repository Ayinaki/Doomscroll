<p align="center">
  <img src="assets/icon.png" alt="Doomscroll icon" width="112" height="112">
</p>

<h1 align="center">Doomscroll</h1>

<p align="center">
  A native Windows TikTok client in Rust. No Electron, no WebView2, no console window.
</p>

<p align="center">
  <a href="https://github.com/Ayinaki/Doomscroll/releases/latest">Download installer</a> ·
  <a href="#controls">Controls</a> ·
  <a href="#build-from-source">Build from source</a> ·
  <a href="#limitations">Limitations</a>
</p>

---

Doomscroll renders TikTok's For You feed as a 9:16 vertical video pager with `egui` (`eframe` 0.38, `wgpu`), decodes video and audio through `ffmpeg` child processes, and plays sound through `cpal`. The Inno Setup installer bundles `ffmpeg.exe` and opens straight into the window without a command prompt behind it.

## Install

Download `Doomscroll-Setup-*.exe` from the [latest release](https://github.com/Ayinaki/Doomscroll/releases/latest) and run it.

The installer bundles `ffmpeg.exe` (and its license as `FFMPEG-LICENSE.txt`), so there is nothing else to install. It installs per-user by default (no admin prompt), adds a Start Menu shortcut, and includes an optional Desktop shortcut and uninstaller. An audio output device is optional; without one, video plays silently on a timer clock.

## What it does

- **Dual-slot vertical pager.** One decoder plays the active video while a second preloads the next one paused, so scrolling lands on a frame that is already decoded.
- **Audio-clocked playback.** Video is scaled to 540x960 raw RGBA at 30 fps and released against the exact sample count `cpal` has played. Audio runs through a lock-free ring buffer with a 150 ms prebuffer and sample-hold fade on underruns.
- **Reconnect and looping.** Clips loop in-process (`-stream_loop -1`), and HTTP streams pass `-reconnect` flags so mid-stream CDN drops resume instead of restarting from `t=0`.
- **QR login.** Scan the code in the TikTok mobile app; no password enters the app. Sessions are saved to `%APPDATA%\Doomscroll\session.json` and verified on startup. You can also browse anonymously.
- **Local Share button.** The bottom rail button copies a `https://www.tnktok.com/@author/video/id` link to the clipboard and flashes `Copied` for 1.5 seconds. Works even when logged out or with interactions off.
- **Opt-in interactions.** Like, Save, and Comments stay dimmed and inert until you turn them on for the current session. See [Limitations](#limitations) for the current server-side write status.
- **Volume and layout.** Hover the top-right speaker pill to expand the volume slider (saved in `%APPDATA%\Doomscroll\settings.json`); click or press `M` to mute. The window locks to 9:16 while resizing (450x800 default, 360x640 minimum).

## Controls

| Input | Action |
| --- | --- |
| `Up` / `K` | Previous video |
| `Down` / `J` | Next video |
| `Home` / `End` | First or last video |
| `Space` / Click video | Pause or resume |
| `M` / Click speaker | Mute or unmute |
| Hover speaker | Expand volume slider |
| Mouse wheel / Trackpad | Scroll between videos |
| Click-drag | Drag the page; release past a quarter height or flick to switch |
| Rail buttons | Like, Comments, Save (when interactions are on), Share (always) |

While the comments sheet is open, it owns the pointer and keyboard: wheel scrolls the list, typing goes to the post box, and clicking outside closes it.

## How login and the feed work

TikTok has no public For You API.

- **Logged out:** starts from `https://www.tiktok.com/foryou` (two seed videos embedded in `__UNIVERSAL_DATA_FOR_REHYDRATION__`), then fetches signed anonymous batches from `/api/recommend/item_list/` (one or two items per request).
- **Logged in:** skips the HTML page and pulls personalized batches straight from `/api/recommend/item_list/` using `pullType=1` for the opening call and `pullType=2` with `fypFeederItemId` for refills.
- **Signing:** `X-Gnarly`, `X-Dynosaur`, `X-Bogus=1`, and `msToken` are computed in plain Rust inside `crates/signer`. No browser, exported cookies, or external signing service.
- **Refill rules:** one request in flight at a time, deduped by video ID, stops at 500 items per session or `hasMore=false`, 1.5 s cooldown after an empty-new batch, 15 s after failures, 15 s request timeout (5 s connect).
- **Session expiry:** if TikTok rejects the session (code 13 or HTTP 401/403), refilling stops while the loaded feed keeps playing and a banner offers **Log in again**.

The signer crate also ships a small CLI:

```powershell
cargo run --manifest-path crates/signer/Cargo.toml -- --count 10
cargo run --manifest-path crates/signer/Cargo.toml -- login
cargo run --manifest-path crates/signer/Cargo.toml -- whoami
cargo run --manifest-path crates/signer/Cargo.toml -- logout
```

Protocol and paging notes live in [`crates/signer/FINDINGS.md`](crates/signer/FINDINGS.md) and [`docs/login-notes.md`](docs/login-notes.md).

## Build from source

Requirements: Windows 10 or 11, Rust (MSVC toolchain), and `ffmpeg` on `PATH`.

```powershell
# Run in release mode (no console window)
cargo run --release

# Build debug binary (keeps console output)
cargo build

# Run unit and integration tests
cargo test
```

The test suite covers the feed parser, recommend paging, request signing, ECDSA ticket-guard headers, QR PNG decoding, volume persistence, player decoding/looping/pause/clock logic against a generated `ffmpeg` clip, and UI helpers. Two live tests (`live_recommend_batch_returns_items`, `live_qr_start_returns_png`) are ignored by default and run with `--ignored`.

### Release pipeline

Pushing a `v*` tag triggers [`.github/workflows/release.yml`](.github/workflows/release.yml) on `windows-latest`:

1. Compiles `target\release\doomscroll.exe` with `cargo build --release --locked` and the embedded icon from `assets/icon.ico` (`build.rs`).
2. Packages it with Inno Setup using [`installer/doomscroll.iss`](installer/doomscroll.iss).
3. Creates or updates the GitHub Release and uploads `Doomscroll-Setup-<version>.exe`.

## Limitations

- **Server-side write refusals.** TikTok accepts Like (`POST /api/commit/item/digg/`) and Save (`POST /api/item/collect/`) with HTTP 200 and `status_code: 0` from this app, then drops or refuses the change server-side (`is_digg: 1` for likes; `collected` stays `false` for saves), even after a fresh QR login. The Like button checks `is_digg`, rolls back, and shows the refusal instead of faking success. Save has no state field in its reply, so it cannot detect a silent drop.
- **Undocumented API and account risk.** The endpoints, signatures, and login flow are unofficial and can break without notice. Authenticated writes can trigger captchas, throttling, or session invalidation. Interactions default to off in every session; if you test them, use a spare account.
- **Plain-text session storage.** Cookies live unencrypted in `%APPDATA%\Doomscroll\session.json` (written atomically via temp file and rename). Log out deletes the local file; it does not revoke the session on TikTok's servers.
- **QR polling throttle.** `check_qrconnect` can return `error_code` 7 per IP. When that happens, the app holds the code on screen and retries every 10 seconds until it expires.
- **Credentials on media requests.** `ffmpeg` sends `Referer: https://www.tiktok.com/` and `tt_chain_token` because the CDN returns 403 without them. Query strings are stripped from stderr before showing errors.
- **Scope.** Top-level comments only (no replies, comment likes, or deletion). No following, uploading, or search. Photo posts are skipped. H.264 is preferred, falling back to `video.playAddr`. Video URLs expire and are not refreshed for items already in memory.
- **Bundled `ffmpeg` only in the installer.** The release installer includes `ffmpeg.exe` next to `doomscroll.exe`; building from source falls back to `ffmpeg` on `PATH`.

## Layout

| Path | What lives there |
| --- | --- |
| `src/app.rs` | Window, welcome/QR screens, pager animation, overlays, rail, clipboard share |
| `src/feed.rs` | Page parsing, recommend paging, play URL selection |
| `src/player.rs` | `ffmpeg` child management, audio-clocked frame queue, lock-free ring, `cpal` output |
| `src/qr.rs` | PNG-to-RGBA decoder (reused for the window icon) |
| `src/settings.rs` | `%APPDATA%\Doomscroll\settings.json` load/save |
| `src/model.rs` | `FeedItem` and `Frame` |
| `crates/signer` | Request signing, paged recommend pulls, QR login/session, CLI |
| `assets/` | App icon (`icon.svg`, `icon.png`, `icon.ico`) |
| `installer/` | Inno Setup script (`doomscroll.iss`) |
| `.github/workflows/` | Automated Windows installer release workflow |
| `tests/` | Parser fixture tests and generated-clip player tests |
