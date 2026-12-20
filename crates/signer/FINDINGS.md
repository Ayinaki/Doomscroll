# TikTok web recommend feed spike

Verdict: viable. A native Rust client fetches signed `https://www.tiktok.com/api/recommend/item_list/` responses containing `itemList` items from this Windows machine, with no browser, exported cookies, or external signing service.

## Result

`cargo run -p tiktok-signer -- --count 10` from the repo root returned:

- Run after the final signer fix: HTTP 200, 48642 bytes, `itemList` count 2, first item id `7716816508428520711`.
- Next run: HTTP 200, 26573 bytes, `itemList` count 1, first item id `7719127731190975751`.
- `cargo run -- --simple 10` (calls `fetch_recommend(10)`): 2 items, first item id `7719293677121703174`, `hasMore: true`.

All successful responses carried `content-type: application/json; charset=utf-8`, `tt-ticket-guard-result: 0`, and `hasMore: true`. The body starts with `{"extra":{"fatal_item_ids":[],"logid":...,"now":...},"hasMore":true,"itemList":[...`.

Before the fixes below, the same endpoint returned HTTP 200 with an 18-byte body `{"status_code": 0}` and zero items. `tt-ticket-guard-result: 0` appeared on both accepted and rejected responses, so that header does not distinguish them.

Build environment: `rustc 1.96.0 (ac68faa20 2026-05-25)`, `cargo 1.96.0`. `cargo build` passes and `cargo test` passes 17 tests, with 1 live QR test ignored.

Crate dependencies (from `cargo tree --depth 1`):

| Crate | Version |
| --- | --- |
| anyhow | 1.0.105 |
| md-5 | 0.10.6 |
| rand | 0.8.8 |
| serde_json | 1.0.157 |
| tokio | 1.54.2 |
| wreq | 0.15.3 |
| wreq-util | 0.1.0 |

The crate is named `tiktok-signer` (path `crates/signer`), edition 2024, and is a path dependency of the main `doomscroll` package.

## Public API

`src/lib.rs` exposes:

```rust
pub fn fetch_recommend(count: u32) -> anyhow::Result<serde_json::Value>
```

It is blocking and must be called outside a Tokio runtime; `fetch_recommend_verbose(FetchOptions)` is the async equivalent and returns the raw body plus response metadata (status, headers, item count, signed query, bootstrap steps).

Login, account, and paged feed API (all re-exported from `src/lib.rs`):

```rust
pub struct SavedSession { pub username: String, pub nickname: String /* private */ }
pub fn session_file_path() -> PathBuf
pub fn load_saved_session() -> Option<SavedSession>
pub fn has_saved_session() -> bool
pub fn logout() -> anyhow::Result<()>

pub struct AccountInfo { pub username: String, pub nickname: String, pub user_id: String }
pub fn account_info() -> anyhow::Result<AccountInfo>

pub struct QrCode { pub png: Vec<u8>, pub expires_in_secs: u64 }
pub enum QrStatus { Waiting, Scanned, Confirmed(AccountInfo), Expired, Error(String) }
impl QrLogin { pub fn start() -> Result<QrLogin>; pub fn qr(&self) -> &QrCode; pub fn poll(&mut self) -> QrStatus }

pub struct RecommendBatch { pub items: Vec<Value>, pub cursor: Option<String>, pub has_more: bool, pub pages: usize }
pub fn fetch_recommend_batch_paged(cursor: Option<&str>, count: u32, max_pages: usize, min_items: usize) -> anyhow::Result<RecommendBatch>
```

CLI flags in `src/main.rs`: `--count N`, `--ms-token` / `--no-ms-token`, `--unsigned`, `--simple N`, `--replay <capture.json>`, plus subcommands `login`, `whoami`, and `logout`.

## Flow

1. `POST https://www.tiktok.com/ttwid/union/register/` with an anonymous JSON registration body. Response is HTTP 200 and sets `ttwid`.
2. `GET https://www.tiktok.com/explore` with the collected cookies. The SSR page contains `__UNIVERSAL_DATA_FOR_REHYDRATION__` with `webapp.app-context`: `wid`, `odinId`, `region`, `csrfToken`, `abTestVersion.versionName`. Response also sets `tt_csrf_token` and `tt_chain_token`.
3. Unsigned `GET /api/recommend/item_list/` bootstrap call using the new `wid`. It returns `{"status_code": 0}` and sets an `msToken` cookie, which is then stored in the session.
4. Signed `GET /api/recommend/item_list/` with the query and headers below. `msToken` in the query is sent empty.

Session cookies present at the signed request: `ttwid`, `tt_csrf_token`, `tt_chain_token`, `msToken`. Only `ttwid`, `tt_csrf_token`, and `tt_chain_token` were present in the browser capture used for comparison; sending the bootstrap `msToken` cookie did not block the request.

## Request sent

Target: `GET https://www.tiktok.com/api/recommend/item_list/?<query>`

Query, with volatile and session values marked:

```text
WebIdLastTime=<unix seconds>&aid=1988&app_language=en-GB&app_name=tiktok_web&browser_language=en-GB&browser_name=Mozilla&browser_online=true&browser_platform=Win32&browser_version=<Chrome 137 UA string, percent-encoded>&channel=tiktok_web&clientABVersions=<app-context abTestVersion.versionName>&cookie_enabled=true&count=10&coverFormat=2&cpu_core_number=16&dark_mode=false&data_collection_enabled=false&day_of_week=<0-6>&device_id=<session wid>&device_platform=web_pc&device_score=8.71&device_type=web_h264&enable_cache=false&focus_state=true&from_page=fyp&history_len=2&isNonPersonalized=true&is_fullscreen=false&is_new_user=true&is_page_visible=true&itemID=&language=en&launch_mode=direct&network=10&odinId=<session odinId>&os=windows&priority_region=&pullType=1&referer=&region=GB&root_referer=&screen_height=1080&screen_width=1920&showAboutThisAd=true&showAds=false&store_region=GB&time_of_day=<hour 0-23>&tz_name=Europe%2FLondon&video_encoding=dash_2&vv_count=0&vv_count_fyp=0&watchLiveLastTime=&webcast_language=en-GB&window_height=1080&window_width=1920&X-Dynosaur=<416 chars>&msToken=&X-Bogus=1&X-Gnarly=<332 chars>
```

Parameter order and names mirror a logged-out Edge `/foryou` request captured on 2026-12-20. `X-Dynosaur`, `msToken`, `X-Bogus=1`, `X-Gnarly` are the four-parameter tail in that order. Values are percent-encoded like the site's `URLSearchParams` output: everything except `A-Z a-z 0-9 - _ . ~` is encoded, with uppercase hex.

Headers sent (Chrome 137 user agent, matching the `wreq` emulation profile):

```text
User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36
Accept: application/json, text/plain, */*
Accept-Language: en-US,en;q=0.9
Referer: https://www.tiktok.com/foryou
Origin: https://www.tiktok.com
sec-ch-ua: "Chromium";v="137", "Not/A)Brand";v="24", "Google Chrome";v="137"
sec-ch-ua-mobile: ?0
sec-ch-ua-platform: "Windows"
sec-fetch-dest: empty
sec-fetch-mode: cors
sec-fetch-site: same-origin
priority: u=1, i
Cookie: <session cookies>
x-secsdk-csrf-token: <app-context csrfToken>
```

HTTP client: `wreq 0.15.3` with `wreq_util::Emulation::Chrome137`. `rquest` was skipped because it is yanked on crates.io. Newer `wreq-util` releases require `wreq 6.0.0-rc`, so the older `wreq 0.15.3` + `wreq-util 0.1.0` pair was pinned; it built cleanly on this machine with the boring2 TLS backend.

## Signer

Ported `sangzun-han/Tiktok-Api` `src/signer/tiktok-sign.ts` (written for webmssdk 5.3.2 / 2.0.0.561) into `src/signer.rs`. The live site served `webmssdk/1.0.0.422/webmssdk.js` with `sdkVersion "5.3.3"` and `scmVersion "1.0.0.422"`, so the version strings in the tokens are `5.3.3` and `1.0.0.422` (overridable through `TIKTOK_SIGNER_SDK_VERSION` and `TIKTOK_SIGNER_SCM_VERSION`).

The TS reference and the Python reference (`JoeanAmier/TikTokDownloader`) were close but not identical to what the live 1.0.0.422 bundle emits. Two fresh-profile Edge captures were decoded field by field and compared. Corrections required:

- UB code is `14`, not `8`.
- Page field is `www.tiktok.com/foryou`, not `www.tiktok.com/`.
- Canvas value is `1555365874`, not `-1`: Dynosaur field `0x2c` is the decimal string, X-Gnarly field `0x07` is the same value as `u32` big-endian. It was identical in both captures.
- Dynosaur `0x38` VM state hash is `0x811c9dc4` (same as `hashState("")`), not `0xc46ce353`.
- Sequence counters: Dynosaur `0x25` is `1`, `0x2f` is `5` (captures showed 5 and 6). X-Gnarly `0x0b` is `1`, `0x0c` equals the sequence (5 or 6), `0x0d` equals sequence + 1 (6 or 7). The crate uses 5, 5, 6.
- X-Gnarly has 17 fields (`0x00` through `0x10`). The TS reference omits `0x07`; real tokens include it.
- X-Gnarly `0x04` body hash for an empty body is `"f"` repeated 32 times, not `MD5("")`.
- Both X-Gnarly checksums XOR a constant `0xa34b000d` after folding. First checksum is `fold(covered) ^ 0xa34b000d`. Second checksum uses the same list with string entries zeroed and the first checksum substituted into the leading slot, then `^ 0xa34b000d`. Verified against both captures (four checksum values matched exactly).
- Dynosaur checksum XOR includes the second byte of the placeholder `0x20` field encoded as `"0"` with encoder B, then field `0x20` is replaced with that checksum encoded the same way. Verified against both captures (252 and 124).
- Nonces are independent random 32-bit values in each token: Dynosaur `0x34`, X-Gnarly `0x08`, and X-Gnarly `0x0f` do not derive from each other in captures. Each token's mix state (`0x24` / `0x0e`) uses its own nonce and the timestamp in seconds. The TS clock-derived nonce did not match captured values, so `sign_request` uses `rand::random::<u32>()` for each nonce.
- The base query is percent-encoded as described above. Decoding the captured base query and re-encoding it with this rule reproduces the captured 1893-character string exactly.
- The custom base64 encoder must emit `=` padding for partial 3-byte groups and only the needed symbols for the tail (1 remaining byte gives 2 symbols plus `==`, 2 remaining bytes give 3 symbols plus `=`). The first port emitted 4 symbols for partial groups, which added two junk bytes to every token and made Dynosaur 418 characters long instead of 416. This was the last bug fixed before live requests started returning items.

Verified formulas: `hashState` uses seed `2166136260`, then per byte `step = (value ^ byte) * 16777619`, `value = step * 33` (mod 2^32). `hashState("") = 0x811c9dc4`. It matched Dynosaur `0x2e` (FNV-style hash of the base query without the signature tail), `0x30` (hash of the User-Agent string), and X-Gnarly's checksum inputs.

## What mattered

- TLS and HTTP/2 fingerprint were not the problem. Replaying a browser-captured signed URL through `wreq` with `Emulation::Chrome137` returned HTTP 200, 58090 bytes, 2 items. The same `wreq` build also produced the eventual accepted requests. No Edge/Chrome process, cookie export, or `curl_cffi`-style runtime is needed.
- The signature had to match the live bundle exactly. Before the base64 padding fix the tokens decoded to 25 fields with valid values but carried two trailing junk bytes; the server still answered HTTP 200 with `{"status_code": 0}`. After padding, sequence, canvas, salt, and encoding fixes, tokens are 416 and 332 characters and decode to the same field set as browser tokens.
- Cookies and bootstrap are sufficient. A cross test sent the captured browser URL and headers with cookies from a fresh Rust session and got 2 items. The reverse test (fresh signed URL from the Rust signer with captured headers and cookies) returned the empty 18-byte body until the signer fixes landed. So the bootstrap flow (`ttwid` registration, `/explore` app-context, `tt_csrf_token`, `tt_chain_token`) does not need browser values or the JS-set `x-web-secsdk-uid` cookie.
- The browser capture's merged request headers showed `POST` with a JSON body, but replaying the same signed URL as `GET` through `wreq` returned items, and the crate's `GET` flow works. Method and body are not required for this endpoint.
- `tt-ticket-guard-result: 0` is not a rejection signal. It was 0 on failed and successful requests, including the replayed browser URL.

## Login and pagination

Research notes are in `docs/login-notes.md`. This section records what the crate implements and what was checked against live TikTok.

### Session storage

- File path: `%APPDATA%\Doomscroll\session.json`, falling back to the temp directory when `APPDATA` is unset.
- JSON keys: `username`, `nickname`, `user_id`, `saved_at`, `cookies`. Cookies include `sessionid`, `sessionid_ss`, `msToken`, `ttwid`, `tt_csrf_token`, and anything else the login flow set.
- Writes go to a sibling `.tmp` file and are renamed over the existing file, so a crash cannot leave a half-written session. On unix the file is set to mode 0600.
- `Debug` and `Display` on `SavedSession` print the username and nickname only, never cookie values. Error strings and `steps` log cookie names, not values.
- A session counts as saved only when it carries a non-empty `sessionid`. Corrupt JSON, anonymous files, and missing files all make `load_saved_session()` return `None` instead of panicking.
- `logout()` deletes the file through `session_file_path()`.

### QR login

1. `GET https://www.tiktok.com/login/qrcode` to collect cookies. Sets `ttwid` and `tt_csrf_token`.
2. `POST https://www.tiktok.com/passport/web/get_qrcode/?next=https%3A%2F%2Fwww.tiktok.com&aid=1459`. Response JSON has `data.qrcode` (base64 PNG, optionally as a `data:image/png;base64,` URL), `data.token`, and `data.expire_time` (about 60 seconds). It also returns a `ttwid_migration_ticket` in the body or a cookie. The crate also tries the raw response for `Set-Cookie: msToken`.
3. Poll `GET https://<host>/passport/web/check_qrconnect/?<next, token, aid=1459, then the signed tail>`. Hosts tried in order: `www.tiktok.com`, `web-va.tiktok.com`, `web-sg.tiktok.com`. The request sends the signed query, a `Cookie` header with `msToken` only, `x-tt-passport-ttwid-ticket` (the migration ticket when present, else `ttwid`), `x-tt-passport-csrf-token` (`tt_csrf_token`), and `Referer: https://www.tiktok.com/login/qrcode`.
4. Status mapping from the poll JSON:
   - `data.status == "new"`: `Waiting`.
   - `"scanned"`: `Scanned`.
   - `"expired"` or the local expiry time passing: `Expired`. The local check runs before any network call.
   - `"confirmed"`: the response or the follow-up account call carries cookies. The crate absorbs them, calls account info, saves the session, and returns `Confirmed(AccountInfo)`.
   - `error_code 7`: `Error("throttled: ...")`. This is a per-IP throttle on `check_qrconnect`, not an expired code. It never maps to `Expired` and never regenerates the QR. Callers should wait about 60 seconds and poll the same QR again.
   - Any other unknown status or error: `Error(msg)` with the server description.
5. The CLI prints the PNG as ANSI half-block rows, writes the same PNG to `doomscroll-qr.png` in the temp directory, polls every 2 seconds, sleeps 60 seconds after a `throttled:` error, and stops after 210 seconds. On confirmation it prints the account and calls `fetch_recommend_batch_paged(None, 20, 3, 10)` and reports pages, item count, `has_more`, cursor, and the first item ids.
6. Passwords are never requested or stored.

Live checks from this machine: `get_qrcode` works unsigned and returns a PNG (the ignored test `live_qr_start_returns_png` passes). An unsigned `check_qrconnect`, even with the full parameter set, returned `error_code 7`. A signed poll returned `{"data":{"status":"new"},"message":"success"}` on all three hosts. The reworked poll with the minimal parameter set and the ticket/CSRF headers has not been checked against a scanned or confirmed QR from this IP because polling is throttled here.

### Account info

- `GET https://www.tiktok.com/passport/web/account/info/?aid=1988&app_language=en&app_name=tiktok_web` is checked first. It sends the saved cookies and a `/foryou` referer, no signature. A `message: "success"` reply is parsed for `username`, `screen_name`, and `user_id_str` (with `nickname` / `user_id` accepted as fallbacks). HTTP 401/403, error code 13, or a description containing "expired" classifies the session as expired.
- If the API call fails for a non-expiry reason, the crate falls back to the SSR `webapp.user-detail` object from the `/foryou` page.
- `account_info()` uses the saved session and errors when none is stored. A successful exchange may rotate `msToken`; the saved file is rewritten when the `sessionid` still matches.
- In the feed path, a saved session is verified through the same account check before paging. An expired session returns an error that says the saved session expired and asks for QR login, and the saved file is left on disk so the user can inspect it or log out.

### Pagination

- The recommend endpoint has no cursor. The web client sends `pullType=1` for the first pull and `pullType=2` for load more, with the current feed item id in `itemID` and `fypFeederItemId`. All earlier captures that sent a `cursor` parameter were noise from an internal default of `"0"`.
- First pull (`cursor = None`): `pullType=1`, `itemID=""`, no `fypFeederItemId`, matching the verified logged-out capture. `isNonPersonalized` is `true` and `is_new_user` is `true` when anonymous, `false` for both when logged in.
- Load more (`cursor = Some(token)`): `pullType=2`, `itemID` and `fypFeederItemId` set to the token's item id. Logged-in calls also send the cookie's `msToken` in the signed query; anonymous calls keep the query `msToken` empty.
- `RecommendBatch.cursor` is an opaque token of the form `pull2:<item id>`. Pass it back unmodified. `parse_feed_token` also accepts a bare item id. Tokens are checked for empty and trimmed; nothing else about them should be relied on.
- Next anchor id comes from top-level `fypFeederItemId`, then `extra.fypFeederItemId`, then the first item's `id`. A `cursor` field in the response is ignored.
- Stop conditions: `max_pages` reached (at least one page is always attempted), `min_items` reached after at least one page, `hasMore=false`, an empty `itemList`, or a missing anchor id. An empty page with `hasMore=true` stops instead of looping.
- Failures: a first-page network or parse failure returns an error. A later-page non-auth failure returns the items collected so far with `has_more: true` and the token that produced the failed page, so the caller can retry. When logged in, an HTTP 401/403/429, an empty or non-JSON body (captcha gate or throttle), a nonzero `status_code`, or a response with no `itemList`/`hasMore` is treated as an expired or rejected session and returns an error; the saved file is kept.
- After each logged-in page, a rotated `msToken` is written back to the saved session file.
- Anonymous responses return 1 or 2 items per page even with `count=20`, with `hasMore: true`, so multi-page anonymous fetches take several requests to reach `min_items`.

## Not verified and next steps

- Anonymous fetch returns only 1 or 2 items per request even with `count=10` and `hasMore: true`. The paged function handles this by requesting more pages (see Login and pagination), but logged-in `pullType=2` behavior, how many items a logged-in page returns, and whether `fypFeederItemId` actually reduces repeats were not verified live because no QR was scanned from this machine.
- Region was GB for every run and all live requests happened within a few minutes. Long-run rate limits, token expiry windows, and other regions are untested.
- Sequence constants 5 and 6 come from two captures. If TikTok ships a new webmssdk version or changes call-sequence behavior, recapture and re-decode tokens before assuming the constants still hold.
- The blocking `fetch_recommend` wrapper was exercised live through `cargo run -- --simple 10`; it creates its own Tokio runtime and panics if called from inside an existing runtime (documented on the function).
- Unit tests cover hashing, MD5, field layout, seal roundtrip, token lengths, tail order, session save/load/delete, redaction, QR status classification, account parsing, and paging tokens. They do not call the network; live behavior depends on TikTok's endpoint.
