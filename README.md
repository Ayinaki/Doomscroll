# Doomscroll

A native Windows desktop client that watches TikTok's For You feed as a vertical short-video pager. Rust only: no Electron, no WebView2.

## How it works

The window is a single vertical pager built with egui (eframe 0.38, wgpu backend). Every feed item is one page. Two decoder slots run at once: the active slot plays the current video while the other preloads the next one paused, so a swipe lands on a frame that is already there.

Each slot drives `ffmpeg` child processes. Video is scaled and padded to 540x960 and piped out as raw RGBA frames at 30 fps into a small queue of ten frames. Audio is decoded by a second `ffmpeg` process and pushed by a reader thread into a lock-free ring buffer of about two seconds; the `cpal` output callback drains it without taking a lock, so a busy moment elsewhere cannot stall the output. Clips loop in-process (`-stream_loop -1`), so the loop boundary never restarts a child process, and only the audio child is paced (`-re`) because video decodes as fast as the queue accepts.

Picture is timed against sound: the output callback publishes how many samples it has actually played, and a frame is released only when its slot on the 30 fps grid is due at that count. Frames that fall more than two behind are skipped instead of shown in a burst. The callback waits for 150 ms of audio before it starts, holds and fades the last sample across an underrun instead of stepping to zero, and keeps its position through pause and mute so playback resumes at the same spot. With no output device, or when audio fails or delivers nothing, a timer clock advances the same timeline and video plays silently. Child processes are torn down with their whole process tree (`taskkill /T /F`), because the Chocolatey `ffmpeg` shim launches the real decoder as a grandchild.

Over the active page the UI draws the author, caption, music title and stats, plus a page counter, a PAUSED pill, a right-hand rail of Like, Comments and Save buttons stacked like the mobile app (vector icon on top, count or label underneath), and a speaker button at the top right. The rail icons are drawn straight over the video with a small offset shadow and nothing behind them: no disc or backdrop. Each one is an outline while idle and fills with its own colour when active (red heart, light blue comment bubble, yellow bookmark). Caption, stats and rail labels use a dark shadow per line, with no background fade at the bottom of the video. Caption and stats wrap to a narrower column when the rail is visible. Text uses egui's bundled fonts plus its monochrome Noto Emoji fonts, with Windows' Segoe UI Symbol (`seguisym.ttf`) as a last fallback, so emoji and stylised display names draw a glyph instead of an empty box. Hovering the speaker expands the pill leftwards into a volume slider and leaving collapses it; clicking the speaker toggles mute. The icon shows a cross when muted and otherwise sound waves that follow the volume level. The volume level is saved to `%APPDATA%\Doomscroll\settings.json` when you release the slider and restored on the next launch. Mute is not saved.

## Requirements

Windows 10 or 11, Rust with the MSVC toolchain, and `ffmpeg` on `PATH`. An audio output device is optional.

## Run

```
cargo run --release
```

`cargo build` leaves a debug binary at `target\debug\doomscroll.exe`.

## Logging in

On first launch, or when no saved session exists, the app opens a welcome screen with "Log in with QR", "Continue without logging in" and a hint to scan the code in the TikTok app. Continuing without logging in opens an anonymous feed; restart the app to return to the welcome screen.

If a saved session exists, startup verifies it with the account endpoint on a worker thread and opens the feed when it answers. When verification fails, the welcome screen appears with a note that the session could not be verified; the session file is left on disk.

"Log in with QR" requests a code and shows it with a countdown. Scan it with the scan icon in the TikTok mobile app and confirm on the phone. No password ever enters the app. A code lives about 60 seconds; when it expires the app requests a new one automatically, and the expired state also has a "Show a new code" button. TikTok rate-limits QR polling per IP (`error_code` 7); the app keeps the code on screen, waits 10 seconds, and polls the same code again until it expires. Other polling errors stop polling and show the message with a "Try again" button. "Cancel" returns to the welcome screen and removes any session a confirmation raced in with.

On confirmation the app saves the session cookies, username, nickname and user id to `%APPDATA%\Doomscroll\session.json` (falling back to the temp directory when `APPDATA` is unset). The file is plain JSON, not encrypted, written through a temp file and rename. The next launch skips the welcome screen once the session verifies.

While logged in, the feed shows an account chip (`@handle`, or the saved handle, or "Logged in") at the top left with a "Log out" pill. Log out clears the feed and deletes `session.json` locally; it does not revoke the session on TikTok's servers. TikTok can also expire a session server-side at any time (its cookie policy lists 60 days for the session cookie). When TikTok rejects the session (account check error code 13, or HTTP 401/403 on the feed), refilling stops, the current feed keeps playing, and a banner says "Session expired. Log in again to keep your feed going." with a "Log in again" button. Throttles, empty bodies and network errors are not treated as expiry; they keep the long retry wait and the feed playing. That button returns to the welcome screen with a note; the old session file stays until the next QR login overwrites it.

## Interactions

Likes, favourites and comments are off by default in every session. While logged in, a "Turn on interactions" pill sits under the account chip. Clicking it opens a notice that says likes, favourites and comments are sent to TikTok as your account and suggests trying them on a spare account first. Only "Turn on" enables the right-hand rail; until then its cells are dimmed and clicks pass through to the video. "Turn off interactions" switches them back off and closes any open comments sheet. Logging out or restarting returns them to off.

With interactions on:

- Like (heart) calls `POST /api/commit/item/digg/` with `aweme_id` and `type` (1 to like, 0 to unlike). The heart and count change at once and roll back with a short error line if the request fails. The reply's `is_digg` field is checked because `status_code: 0` alone does not mean the like stuck: `is_digg` mirrors the resulting state (0 after a saved like, 1 after a saved unlike). On a mismatch the error says "TikTok did not accept the like (is_digg 1). TikTok refused the change from this app, nothing was changed. Try again later." instead of showing a false "Liked".
- Save (bookmark) calls `POST /api/item/collect/` with `itemId`, `secUid` and `action` (1 to save, 2 to unsave). It uses the same optimistic update and rollback. The label under the bookmark reads "Save" or "Saved".
- Comments opens a bottom sheet that lists top-level comments from `GET /api/comment/list/` (`aid=1988`, `aweme_id`, `count=20`, `cursor`), with Load more while `has_more` is true. Scroll the list with the wheel. The Post box sends `POST /api/comment/publish/` with `aweme_id`, `text` and `text_extra=[]`; on success the new comment appears at the top of the sheet and the Comments count goes up by one. The sheet reads comments with the saved session when there is one. While the sheet is open it takes the pointer and keyboard: the wheel scrolls the list, typed keys go to the text box, and a click outside the sheet closes it. A click on Comments or Close closes it too.

Every write is a signed POST in the shape the web client sends: the full browser query parameter set (base fields plus the endpoint slots `type`, `action`, `aweme_id`, `itemId`, `secUid`, `text`, `text_extra` in their fixed positions) in the signed query string, an empty form body, `content-type: application/x-www-form-urlencoded`, `tt-csrf-token`, `x-secsdk-csrf-token`, and a fresh five-header `tt-ticket-guard-*` set. The ticket guard signs `ticket=&path=<path>&timestamp=<sec>` with a new P-256 key per request (ECDSA-SHA256, DER, base64) and sends the matching uncompressed public key. If TikTok rejects the saved session while interacting, the same "Session expired" banner as the feed uses appears. Read-only browsing and the feed itself never send write requests.

Live checks from a developer account: in earlier sessions a like and a later unlike on one video were confirmed on the video page (`digged: true`, then `digged: false`); one comment was published from the app and deleted by the account owner afterwards; a save and unsave were confirmed on the video page (`collected` true, then false). Later on, with the same request code unchanged, like attempts from the app were answered with HTTP 200, `status_code: 0`, `is_digg: 1` and the video page stayed `digged: false`, while likes from a normal browser session on the same account still worked. On 2026-12-20 the developer logged out and logged in again through the QR screen; the first like on that fresh login was refused the same way. The variants tried against the fresh login were all refused: the app's normal like request, the same without `x-secsdk-csrf-token`, and one with a generated `s_v_web_id` cookie and `verifyFp` query field (that field was removed again; the reference web client always sends it, the app never receives one at QR login). A save on the fresh login was answered with `status_code: 0` but the video page stayed `collected: false`, so the state-changing writes are being accepted and dropped server-side. Earlier the reference web client's exact like request had also been refused. Since the identical request shape had persisted likes and saves before, and the browser on the same account still succeeds, the refusal comes from TikTok's server-side risk check on the app's requests, not from the account and not from a request field that was changed here. The app reports the refusal instead of retrying, since repeated attempts may deepen the limit. The request builders, the ticket-guard signature and the reply classification are covered by unit tests.

## Feed

TikTok has no public For You API. Logged out, the app starts from the `https://www.tiktok.com/foryou` page, whose `__UNIVERSAL_DATA_FOR_REHYDRATION__` JSON embeds two seed videos. Logged in, it skips that page and opens with the first pull from `/api/recommend/item_list/` using the saved session, so the first videos are the personalized recommend batch rather than the two generic anonymous seeds. The recommend endpoint is called with the current request signatures (`X-Gnarly`, `X-Dynosaur`, `X-Bogus=1`, `msToken`), implemented in plain Rust in `crates/signer`. No browser, exported cookies or outside signing service is involved. A refill starts in the background once you reach the last loaded video, and again whenever you reach the end of the list.

Logged in, the opening pull and later refills reuse the saved session and follow the web client's load-more shape. The first pull sends `pullType=1` with no feeder id and an empty `itemID`; later pulls send `pullType=2` with `itemID` and `fypFeederItemId` set to the anchor item id. Recommend has no `cursor` query parameter: every call is a fresh batch. The signer returns an opaque token of the form `pull2:<item id>` (from `fypFeederItemId` in the response, else the first item's id); the app stores it and hands it back unmodified on the next pull. Logged-in pulls also send the cookie's `msToken` in the signed query and mark the request as personalized.

Logged out, each request returns only one or two fresh items and always uses the first-pull shape (no feeder id, no page token). Refill rules: one request in flight at a time, up to two pages per logged-in pull (`count=20`, stopping once 10 items are collected), one page per anonymous pull (`count=10`), dedupe by video id, a 1.5 s wait after a batch with nothing new, a 15 s wait after a failure or an empty page that still reports more, and a stop at 500 items per session or when the response says `hasMore=false`. Network calls time out after 15 seconds (5 seconds to connect).

To use the signer directly:

```
cargo run --manifest-path crates/signer/Cargo.toml -- --count 10
cargo run --manifest-path crates/signer/Cargo.toml -- login
cargo run --manifest-path crates/signer/Cargo.toml -- whoami
cargo run --manifest-path crates/signer/Cargo.toml -- logout
```

`--count 10` prints the response status, headers and item count. `login` prints the QR in the terminal, writes the PNG to the temp directory and polls until confirmed, expired or 210 seconds pass. `whoami` prints the saved account and `logout` deletes the saved session. `crates/signer/FINDINGS.md` has the protocol notes; `docs/login-notes.md` has the login and paging research.

## Controls

| Input | Action |
| --- | --- |
| Up or K | Previous video |
| Down or J | Next video |
| Home or End | First or last video |
| Space | Pause or resume |
| M | Mute or unmute (same as clicking the speaker) |
| Mouse wheel or trackpad scroll | Move between videos |
| Click the video | Pause or resume |
| Click the speaker (top right) | Mute or unmute |
| Hover the speaker (top right) | Expand the volume slider; it collapses when the pointer leaves |
| Volume slider | Set output volume from silent to full; click or drag the track; saved on release |
| Click-drag | Page follows the pointer; drag past a quarter of the page or flick to change video |
| Click Like, Comments or Save | Acts on the active video once interactions are turned on |
| Type in the comments box | Keys go to the text box, not the feed shortcuts |

The window opens at 450x800 and can be resized down to 360x640. While you resize it, the window stays locked at 9:16: dragging the bottom edge makes the width follow the height, dragging a side edge makes the height follow the width, and dragging a corner follows the height. Maximized and full-screen windows are left to the OS. Mute (M or the speaker) and the volume slider are separate: a muted video stays silent until you unmute it, and the volume slider keeps its level while muted.

## Tests

`cargo test` covers the feed parser against a saved For You page, recommend response parsing and photo-post skipping, the `secUid`, `digged` and `collected` fields, the player pipeline against a short clip that `ffmpeg` generates on the fly (decode size, looping past the clip end, pause and resume, stop and drop), UI helpers such as text compaction, merge and dedupe, cursor advance and exhaustion, the account chip label, cover crop, the 9:16 window fit, wheel-to-page conversion, capped text layout, the speaker pill geometry, QR PNG decoding, volume settings save/load with clamping of corrupt values, and the optimistic Like/Save rollback and expired-session classification. Unit tests in the player cover the audio ring wrap and free space, volume gain scaling with the played-sample clock, the prebuffer gate with underrun fade, silence with the ring kept when paused, muted or stopped, flushing on a new load, and the timer clock used when there is no audio stream. URL query redaction is tested too. `cargo test -p tiktok-signer` covers signing, session save/load/delete and cookie redaction, QR poll status and throttle classification, account payload parsing, first-pull/load-more query shape, the full like/save/comment action query fields and order, the ticket-guard headers with the ECDSA signature verified against the sent public key, comment page parsing, comment publish reply parsing, the `is_digg` like/unlike classification, and the success, error and expired-session reply classification. The live tests `live_recommend_batch_returns_items` and `live_qr_start_returns_png` are ignored by default and hit TikTok when run with `--ignored`. No test checks audio output, and the window's input and painting are not covered.

## Limitations and risks

- Undocumented API. The endpoints, signatures and login flow are not public and change over time. The app can break without warning, and using them is likely against TikTok's terms of service.
- Account risk. The feed only reads, but with interactions turned on the app likes, unlikes, saves, unsaves and posts comments as the signed-in account on request. It sends the saved session cookies and the request signatures described above to TikTok's API hosts and media CDN. Nothing is followed, shared or uploaded, and nothing is written unless you turn interactions on and click. It presents itself as a non-browser client, and authenticated requests can trigger captcha challenges, throttling or session invalidation on the account. Nothing here can guarantee an account will never be affected, so try interactions on a spare account first.
- QR polling is rate limited per IP. `check_qrconnect` can answer with `error_code` 7 ("Maximum number of attempts reached"); the app then polls the same code every 10 seconds until it expires, so a scan may land while the code is on screen but confirmation may only register once the throttle lifts.
- Session expiry. TikTok can end a session server-side at any time, and its cookie policy lists 60 days for the session cookie. The saved cookies sit in plain text in `session.json` under the user profile.
- Unverified live. The automated tests do not exercise QR scan and confirmation (polling is throttled from this machine), though the developer has logged in through the app's QR screen. Reading the comment list was exercised live and returned comments, cursor and `has_more`. The write actions were exercised live from the developer's account: a comment was published and deleted again, a save and unsave persisted, and a like and unlike persisted and were read back from the video page. Later like attempts from the app were answered with `is_digg: 1` and did not persist (the app shows that error), and a fresh QR login on 2026-12-20 did not clear that; a save on the fresh login also did not persist. On the rail, the outlined idle icons and the filled yellow bookmark were seen live; the filled red heart could not be seen because likes are refused, and the filled comment bubble was not captured while the comments sheet was open, so both are checked only in the code and by the same drawing path as the bookmark. The read paths that were not live-tested are covered by unit tests and their shape comes from TikTok's web bundles.
- Like refusal. TikTok can answer a like request with HTTP 200, `status_code: 0` and `is_digg: 1`. The app treats that as a refusal, rolls the heart back and shows the reason; it does not retry automatically, because repeated attempts may deepen the limit. The same refusal hit a fresh QR login, a request without `x-secsdk-csrf-token`, a request with a generated `s_v_web_id` and `verifyFp`, and the reference web client's like shape, while the unchanged request had persisted likes earlier and browser likes on the same account kept working. A save on the fresh login was answered with `status_code: 0` and still did not appear on the video page. The cause is therefore TikTok's server-side risk check dropping or refusing writes from this app, not the account or the request fields. The Save button cannot detect this from the reply, which carries no state field, so it shows "Saved" although the video page did not change. Whether a wait clears the refusal was not tested.
- Interaction scope. Only likes, favourites, top-level comments and comment posting are supported. Replies, comment likes, deletion, sharing, following, uploading and search are not. Top-level comments only are listed; replies are not fetched. One Like and one Save may be in flight at a time, and comment text is plain text (`text_extra=[]`) with no mentions or hashtags attached. Photo posts are skipped.
- H.264 preferred. Playback uses the highest bitrate H.264 entry and falls back to `video.playAddr`.
- Short-lived URLs. Video URLs expire; items already in the feed are not refreshed when a new batch is fetched.
- Media requests carry credentials. Video and audio `ffmpeg` requests send `Referer: https://www.tiktok.com/` and the `tt_chain_token` cookie of the session that received the URL; the video CDN answers 403 to requests missing either. Signed URLs from rejected requests can appear in `ffmpeg` stderr; query strings are stripped before an error is shown.
- Slow anonymous growth. A signed anonymous request yields one or two items, so the feed grows in small steps while logged out.
- `ffmpeg` is not bundled. The app runs whatever `ffmpeg` is on `PATH`.
- Audio is best effort. If no output device or stream can be opened, video still plays and the page shows the audio error. The crackle and drift fixes (prebuffer, lock-free ring, fade on underrun, frames timed to played samples, in-process looping, tree teardown) are covered by tests and process checks, but no automated test hears the output. Whether crackle is gone on a given sound device, and how tight lip sync feels on real videos, was not judged by ear.

## Project layout

- `src/app.rs`: window, welcome and QR screens, feed input, refill and cursor state, pager animation, overlays.
- `src/feed.rs`: page and endpoint fetching, paged recommend pulls, parsing, play URL choice.
- `src/qr.rs`: QR PNG decoding to RGBA for display.
- `src/player.rs`: `ffmpeg` processes, frame queue timed to the audio clock, lock-free audio ring, `cpal` output, child tree teardown.
- `src/model.rs`: `FeedItem` and `Frame`.
- `src/settings.rs`: `settings.json` volume load and save.
- `crates/signer`: request signing, recommend and paged fetches, its own CLI; `src/auth.rs` holds QR login, saved session and account checks, `FINDINGS.md` the protocol notes.
- `docs/login-notes.md`: research notes on TikTok web QR login and logged-in recommend paging.
- `tests`: parser tests with a saved page fixture, player tests with a generated clip.
