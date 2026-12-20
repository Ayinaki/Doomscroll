# TikTok web login and logged-in For You notes

Research date: 2026-12-20. Scope: TikTok web QR login flow and logged-in `/api/recommend/item_list/` behavior, for a native Rust client that already signs with `X-Dynosaur`, `msToken`, `X-Bogus=1`, `X-Gnarly` and uses a Chrome 137 TLS profile.

Confidence labels used on every section:

- **Verified live**: observed directly from this machine on 2026-12-20 with `curl.exe` or Node `fetch`, desktop UA Chrome/137, no cookies at start.
- **From source**: read from TikTok's own JavaScript bundles currently served by `www.tiktok.com`.
- **Reported**: from third-party code, docs or issues; not reproduced here.
- **Unresolved**: not established by any of the above.

No account credentials were used. No logged-in request was made from this machine. Polling `check_qrconnect` hit a rate limit (see A2) and was stopped after 4 calls.

---

## A. Web QR login

### A1. Getting a QR code

**Answer (verified live + from source)**

1. `GET https://www.tiktok.com/login/qrcode` (HTML page). Sets:
   - `tt_csrf_token=<36 chars>; path=/; domain=.tiktok.com; samesite=lax; secure; httponly`
   - `ttwid=1|<...>|<ts>|<hash>; Domain=.tiktok.com; Path=/; Expires=+1 year; HttpOnly; Secure; SameSite=None`
2. `POST https://www.tiktok.com/passport/web/get_qrcode/?next=https%3A%2F%2Fwww.tiktok.com&aid=1459`
   - No request body. The unsigned request returned HTTP 200 JSON, so signing is optional for this endpoint from a clean IP.
   - Headers sent: UA, `accept: application/json, text/javascript`, `content-type: application/x-www-form-urlencoded`, `referer: https://www.tiktok.com/login/qrcode`, `origin: https://www.tiktok.com`, plus the cookie jar from step 1.
   - Response `data` fields: `app_name` ("TikTok PWA"), `expire_time` (unix seconds), `qrcode` (base64 PNG, no `data:` prefix), `qrcode_index_url`, `token` (44 chars ending `_useast2b`), `web_name`. With the cookie jar, `ttwid_migration_ticket` (base64) was also present. `message: "success"`.
   - `expire_time - now = 60` seconds on two separate calls. The QR TTL is 60 s, not 5 minutes.
   - Response `Set-Cookie`: `reg-store-region=; Max-Age=0`, `store-idc=; Max-Age=0`, and `msToken=<112 chars>; Path=/; Domain=tiktok.com; Expires=+10 days; Secure; SameSite=None` (not HttpOnly). The `x-ms-token` response header mirrors `msToken`.
   - `passport_csrf_token` is **not** set by this flow today. Older gists that read it are stale on that point. The CSRF cookie of the current login page is `tt_csrf_token`.

**QR payload (from source, `biz-login-init.d72bd3e5.js`)**

- Raw `qrcode_index_url` is a valid QR target by itself:
  `https://www.tiktok.com/passport/web/scan_index/?aid=1459&append_common_params=1&hide_nav_bar=1&next_url=https%3A%2F%2Fwww.tiktok.com%2Fpassport%2Fweb%2Fscan_qrcode%2F&qr_source_aid=1459&token=<urlencoded token>`
- The official page enriches it:
  1. Generate an 8-char `client_secret` from `0-9A-Z`.
  2. `next_url` becomes `<original next_url>?client_secret=<client_secret>` (that is `https://www.tiktok.com/passport/web/scan_qrcode/?client_secret=XXXXXXXX`).
  3. Build `https://www.tiktok.com/passport/web/scan_index/?<original params>&app_type=<appType>&next_url=<urlencoded scan_qrcode URL>`.
  4. Try to shorten via `POST https://www.tiktok.com/shorten/?safe_token=true` (form: `belong=tiktok-webapp-qrcode&persist=0&expired_time=3600&targets=<url>`, response `data[0].short_url`; the shorten part is from the community scripts, the `safe_token=true` flag is in the bundle). On failure it falls back to the long URL.
- That `client_secret` is what the poller compares against (`entry.client_secret === clientSecret`). A client that skips the shortening and the `client_secret` still gets a scan-able payload if it uses `qrcode_index_url` verbatim (reported working in the libresoda-style flow; not verified live here).

**Sources**

- Live probes: `POST /passport/web/get_qrcode/?next=https%3A%2F%2Fwww.tiktok.com&aid=1459` and `GET /login/qrcode`, 2026-12-20.
- Login page bundle: https://sf16-website-login.neutral.tiktokcdn-eu.com/obj/tiktok_web_login_static_eu/tiktok/webapp/login/experimental/webapp-login-page/static/js/biz-login-init.d72bd3e5.js (functions `getQrCodeUrl`, `shortenQrUrl`)
- https://github.com/Hexer-7/Tiktok-export-sessionid-from-url/blob/main/get_sessionid.py (stale: expects `passport_csrf_token`)
- https://github.com/khanhnekj/relttk-tiktok-client-bot/blob/main/qrlogin.py (`app_type=m`, `client_secret`, signed variant)

---

### A2. Polling and status values

**Endpoint and host**

- `GET https://www.tiktok.com/passport/web/check_qrconnect/?next=https%3A%2F%2Fwww.tiktok.com&token=<urlencoded token>&aid=1459`
- The official account SDK sends this to the region domain: `web-va.tiktok.com` for the VA region and `web-sg.tiktok.com` for SG (from source: captcha/region host mapping in `biz-login-init`). Community scripts use `web-va.tiktok.com`, `web-sg.tiktok.com` and `www.tiktok.com`; all three are seen in the wild.

**Parameters and headers**

- Minimal form observed live, and used by Hexer-7: query `next`, `token`, `aid=1459`.
- Current web SDK (khanhnekj, signed with X-Gnarly) sends: `next`, `multi_login=1`, `did=<19-digit>`, `locale`, `app_language`, `aid=1459`, `account_sdk_source=web`, `sdk_version=2.1.12-tiktok`, `language`, `verifyFp`, `target_aid`, `standalone_aid`, `shark_extra=<urlencoded JSON>`, then `token`. The bundle builds the same set from: `generalParams` (`aid:1459`, `host`, `region`, `captchaHost`), `params` (`multi_login:1`, `did:wid`, `locale`, `app_language`), extra params (`is_sso:false`, `account_sdk_source:"web"`, `language`, `locale`, `did`), and `shark_extra` as JSON with `app_name:"TikTok_Login"`, `aid:1459`.
- Headers (bundle): `x-tt-passport-ttwid-ticket: <ttwid>`, `x-tt-passport-csrf-token: <tt_csrf_token>`.
  - Note: the bundle passes `ttwid_migration_ticket` from `get_qrcode` into `ttWid` when present, otherwise `""`. Hexer-7 uses the `ttwid` cookie value instead.
- Cookies: `tt_csrf_token`, `ttwid`, `msToken`.
- Referer used in probes: `https://www.tiktok.com/login/qrcode`.

**Response shape**

`{"data":{"status":"new|scanned|confirmed|expired","client_secret":"...","error_code":0,"description":"..."},"message":"..."}`

- `new`: not scanned yet.
- `scanned`: scanned on the phone, waiting for the confirm tap.
- `confirmed`: login approved. The session is delivered as `Set-Cookie` headers, not in the body.
- `expired`: QR no longer valid. Call `get_qrcode` again (TTL is 60 s, see A1).
- Invalid or stale token also comes back as `expired` in community clients (`qsmusic`, `relttk-tiktok-client-bot`).
- On success the status field is checked as a plain string; there is no numeric login-state field.

**Error codes seen or reported**

| Code | Meaning | Evidence |
| --- | --- | --- |
| `7` | `"Maximum number of attempts reached. Try again later."` | **Verified live**: 4 of 4 calls on 2026-12-20 returned `{"data":{"captcha":"","desc_url":"","description":"Maximum number of attempts reached. Try again later.","error_code":7},"message":"error"}`, on both `www.tiktok.com` and `web-va.tiktok.com`, with a fresh token and with a bogus token. Response `Set-Cookie` only refreshed `reg-store-region=`, `store-idc=`, `msToken`. |
| `2135` | Identity verification / 2FA required at confirm time | Reported (`relttk-tiktok-client-bot`): reads `passport_ticket` from the `x-tt-verify-idv-decision-conf` response header, then `POST https://web-sg.tiktok.com/passport/aaas/authenticate/` (`challenge_type=2&action=3` to send a code, `action=4&mix_mode=1&fixed_mix_mode=1&code=<hex>` to submit). |
| `-213` | Captcha SDK closed; bundle treats it as a no-op, not an error | From source: `AccountSdkCloseCaptcha = -213` in `biz-common-lib` and the mapper in `biz-login-init`. |

`error_code: 7` is a throttle, not a protocol failure. libresoda (Douyin, same passport family) treats code 7 as temporary throttling: cool down about 5 s, retry after 60 s, do not treat as failure. `DouYin_Spider` issue #106 (Nov 2026) shows code 7 persisting for over 2 minutes even with longer poll intervals, with proxy/IP blamed in comments, unresolved. Since this IP already had several earlier polls from other work, 4 consecutive 7s here does not prove the request shape is wrong.

**Session cookies on `confirmed` (reported, not verified live)**

- khanhnekj collects **all** non-empty `Set-Cookie` headers from the confirmed response and requires `sessionid` to be present, then verifies with own-user and profile calls.
- Community cookie lists for a live TikTok web session: `sessionid`, `sessionid_ss`, `sid_tt`, `uid_tt`, `uid_tt_ss`, `sid_guard`, `passport_auth_status`, `passport_auth_status_ss`, `multi_sids`, `odin_tt`, `ttwid`, `tt_csrf_token`, `msToken`, `store-idc`, `store-country-code`. Core set per creatorhub: `sessionid`, `sessionid_ss`, `sid_tt`, `sid_guard`, `uid_tt`.
- Treat the full `Set-Cookie` jar from the `confirmed` response plus the existing jar as the session. Do not cherry-pick names that were never observed from TikTok itself here.

**Poll cadence**

- Official bundle: on `new`/`scanned` (or unchanged status) it retries after 800 ms (`800` literal in `checkQrconnect` flow), batch call timeout 5 s (`first:5e3`). Only one retry timer is active.
- Community: `relttk` waits 2 s between polls, retries 3 s after an error; Hexer-7 sleeps 0.7 s.
- Given code 7, use 1.5 to 2 s between polls, back off on code 7 (e.g. 5 s, then 60 s), and do not run parallel pollers. Stop polling once `expired` (regenerate) or `confirmed`.

**Sources**

- Live probes 2026-12-20 (`check_qrconnect` on `www` and `web-va`).
- `biz-login-init.d72bd3e5.js` (URL above): `checkQrConnectBatch`, `checkQrcodeRequest`, `checkQrConnect`, account SDK request config.
- `biz-common-lib.f934f2f4.js`: error enum, endpoint list.
- https://github.com/khanhnekj/relttk-tiktok-client-bot/blob/main/qrlogin.py
- https://github.com/Hexer-7/Tiktok-export-sessionid-from-url/blob/main/get_sessionid.py
- https://docs.rs/libresoda-fork/latest/libresoda/soda/qr_login/index.html (Douyin/Qishui, same passport flow)
- https://github.com/cv-cat/DouYin_Spider/issues/106
- https://github.com/xvanyiyi/qsmusic

---

### A3. What the reference implementations do

| Project | Flow | Notable details |
| --- | --- | --- |
| Hexer-7 `get_sessionid.py` | `get_qrcode` (no `/login/qrcode` page) then poll | Reads `passport_csrf_token` from cookie (stale), gets `ttwid` from `/login/qrcode`, shortens via `/shorten/?aid=1988` with form `targets=<url>&belong=tiktok-webapp-qrcode`, polls `web-va` with `x-tt-passport-csrf-token` and cookies `ttwid`, `passport_csrf_token`; matches `"scanned"`, `"confirmed"`, `"expired"` substrings; on confirmed reads `sessionid` from response cookies; regenerates QR on expired. |
| khanhnekj `qrlogin.py` | Loads `/login/qrcode`, signed `get_qrcode` with full `shark_extra` params, signed poll on `web-sg` | Handles `new`, `scanned`, `expired`, `confirmed`; collects all response cookies, requires `sessionid`; handles code 2135 2FA via `/passport/aaas/authenticate/`; 2 s poll interval, 3 s after error; then derives username from own-user and profile calls. |
| libresoda `soda::qr_login` (Douyin/Qishui) | `POST /passport/web/check_qrconnect/` | Treats `error_code=7` as throttling (5 s cooldown, suggest retry after 60 s); `2`/`expired` as expired; `2046` as second verification; login state comes from the cookie jar (`sessionid`, `sessionid_ss`, `sid_guard`, `sid_tt`), not the body; QR content must be the server's `qrcode_index_url` verbatim. |
| xvanyiyi `qsmusic` | GET `check_qrconnect` | `data.status` in `new`, `scanned`, `confirmed`, `expired`; sets `sessionid` on confirmed. |
| Official login page bundle | `get_qrcode` then batch `checkQrconnect` on region domains | 800 ms retry, `client_secret` matching, `ttwid_migration_ticket`, error `-213` no-op, `/shorten/?safe_token=true`, logout on region domain. |

---

### A4. Checking whether a session is alive

**Answer**

- Reliable probe (used by TikTok web itself on load, and by opentok, verified live there):
  `GET https://www.tiktok.com/passport/web/account/info/?aid=1988&app_language=en&app_name=tiktok_web`
- **Expired / anonymous (verified live here 2026-12-20):** HTTP 200,
  `{"data":{"description":"session expired, please sign in again","error_code":13,"name":"session_expired"},"message":"error"}`
- **Valid (reported by opentok, verified live on their side):** `message: "success"` with `data.user_id_str`, `data.sec_user_id`, `data.username` (the @handle) and `data.screen_name`. The login bundle calls the same path with `aid=1459`, `locale`, `app_language` and `credentials: "include"`; the webapp uses `aid=1988`.
- The `sessionid` cookie alone is **not** proof of a live session. opentok observed the cookie persisting while the server session was expired. Always check `account/info` `message == "success"`.
- The login flow marks the session expired on the client when any passport call returns `error_code: 13` / `name: "session_expired"`. Treat code 13 (and `-10000` ones seen in older guides) as "request a new QR login".
- Field-name caveat: `data.username` is reported as the @handle and `data.screen_name` as the display name, but this was not confirmed against a real response here. For nickname and profile stats, read the SSR `webapp.user-detail` block or the profile page, not `/api/user/detail/` (that endpoint returns HTTP 200 with an empty body even for logged-in users; reported by opentok and MyDouyin #19).

**Confidence:** expired shape verified live; success shape reported; exact meaning of `username` vs `screen_name` unresolved.

**Sources**

- Live probe: `GET /passport/web/account/info/?aid=1988&app_language=en&app_name=tiktok_web` (anonymous), 2026-12-20.
- https://github.com/caixax/opentok/blob/main/docs/TIKTOK-API.md
- `biz-shared-init.6b464225.js` (login bundle, `account/info` call with `aid:1459`).
- https://github.com/margbug01/MyDouyin/issues/19

---

### A5. Logout

**Answer**

- Server logout used by the official login SDK (`removeAccount` in `biz-login-init`):
  `POST https://<region domain>/passport/web/logout/` with params `aid=1459` (or the account's `aid`) and `account_sdk_source=web`. The region domain comes from the account's IDC (`web-va.tiktok.com` / `web-sg.tiktok.com`).
- Expect passport POSTs under `/passport/web/` to want the `tt_csrf_token` cookie echoed in `x-tt-passport-csrf-token` (bundle sends both headers on account SDK requests).
- For a local client, deleting the stored cookie jar is enough to log out locally. Calling the server endpoint is optional, and it invalidates the session server-side.
- **Unresolved:** whether `www.tiktok.com` and `aid=1988` are accepted for logout, and whether the endpoint answers without the CSRF header. Not probed live (would need a session).

**Sources**

- `biz-login-init.d72bd3e5.js` (`removeAccount`, `getDomainFromIDC`).

---

## B. Logged-in For You (`/api/recommend/item_list/`)

Baseline from this project: logged-out recommend returns only 1 to 2 items per call with `hasMore: true` and no cursor in the request. The sections below state what changes when a session is present.

### B6. What changes in the request when logged in

**Answer**

1. **Cookies.** Send the session jar (`sessionid`, `sessionid_ss`, `sid_tt`, `uid_tt`, `sid_guard`, plus `ttwid`, `msToken`, `tt_csrf_token`). `msToken` rotates; take the fresh value from `Set-Cookie` on each response. `sessionid` is sent as a cookie only, never as a query param.
2. **No CSRF header on feed GETs.** CSRF is for POST actions (like/save/follow via `/api/commit/item/digg/`, `/api/item/collect/` with `tt-csrf-token` from `webapp.app-context.csrfToken`). Captured GETs for recommend and following carry no CSRF header. (reported, cv-cat Chrome capture)
3. **Signed query unchanged in shape.** The Chrome 153 capture in cv-cat's `tiktok_web.py` (`_current_params`) lays recommend fields into fixed slots of the signed query. Signature hashes the order, so keep the parent's existing logged-out param order and only change values/add the FYP-specific fields listed below.
4. **`isNonPersonalized`.** Official bundle for a fresh page: `false` for a normal logged-in user (`getRecommendList({itemId, isNonPersonalized: l})` where `l` comes from user + AB value; `isNonPersonalized: !(isInApp) && isNonPersonalizedSetting` for Following). opentok: `isNonPersonalized=false` when not in non-personalized mode. Captured logged-out request had `isNonPersonalized=true`, so flip it.
5. **`pullType`.** Official bundle: `1` for the first pull, `2` for load-more (`cinemaInnerFeedFirstPullCount` / `cinemaInnerFeedLoadMoreCount` chosen on `pullType === 1` / `=== 2`; the model defaults missing `pullType` to `2` per the urlscan snippet). cv-cat's logged-in capture used `pullType=1` for the homepage follow-up GET. `go-tiktok` sends `pull_type=0`, which is older.
6. **`count`.** Bundle dummy call uses `count: 6`; cv-cat capture `6`; oyetomi `6`; urlscan snippet `6` when `pullType=1`, otherwise a default constant (shown as 30). The current first pull can override `count` from AB `firstPullCount`; load-more uses AB `cinemaInnerFeedLoadMoreCount`. `count=20` (oyetomi docs) and `count=30` (kp7742) both work; whether a logged-in call returns the full requested count was not verified here.
7. **FYP-specific fields the real web client sends** (from the live For You bundle, `foryou.islands.8b07eced.js`):
   - First pull: `{ itemId, pullType: 1, ttamParams, fypFeederItemId, watchLiveLastTime, device_type, fromPage, enableCDNCache, enableDummyRequest, count? }`
   - Load more: `{ itemId, pullType: 2, fromPage, device_type, ttamParams, playModeForTea, fetchCount, fypFeederItemId, watchLiveLastTime, feedType, count? }`
   - `itemId` is the first/current feed item id (from SSR `fypFeederItemId`); the urlscan snippet also shows `insertedItemID` and `itemID` set to it (reported, not in the chunks fetched here).
   - `watchLiveLastTime` is a ms timestamp; `ttamParams` is the telemetry param object from the page.
   - cv-cat's Chrome capture additionally contains: `from_page="fyp"`, `history_len=2`, `is_new_user=true`, `coverFormat=2`, `cpu_core_number=20`, `dark_mode=false`, `day_of_week`, `time_of_day`, `enable_cache=false`, `language`, `pullType=1`, `showAboutThisAd=true`, `showAds=true`, `video_encoding=dash`, `vv_count=0`, `vv_count_fyp=0`, `launch_mode=direct`, `device_score`, `network=<downlink>`, `window_height`, `window_width`, `device_type`, `clientABVersions`. **No `cursor`.** `user_is_login` is emitted as `false` in that captured GET; the service still had the session through cookies.
   - `is_new_user` in the official snippet is derived from `webIdCreatedTime` (device identity age, from `webapp.app-context`), not account age. With an older device id it is `false`.
8. **Device identity must be real.** `device_id` = `webapp.app-context.wid`, `odinId` = `app.odinId`, `WebIdLastTime` = `app.webIdCreatedTime`, `tt-csrf-token` = `app.csrfToken` for POSTs. Do not invent these. Logged-out captures had no real session; for logged-in calls the SSR `webapp.app-context.user` also carries `uid`/`secUid` and should be sent in the signed `user_is_login`-style fields if the parent's signer already emits them.
9. **POST telemetry variant.** The current web client's primary FYP fetch can be `POST /api/recommend/item_list/` with `content-encoding: gzip`, `content-type: application/json`, body `{"realTimeClientInfo":{...}}`; the GET is used when no telemetry payload exists. Implement GET first; POST is optional and not required for basic paging.
10. **Visible effect in the response.** With a real session, `itemStruct.digged` and `itemStruct.collected` reflect the account's likes/saves (both `false` in guest mode; opentok verified the flip live). This is a cheap extra sanity check that the session is active.

**Confidence:** official bundle fields (itemId, pullType 1/2, fypFeederItemId, no cursor) from source, verified against live chunk files; cookie/CSRF/session behavior reported + consistent with opentok's verified-live notes; exact signed-query order for logged-in GET from reported Chrome capture; `insertedItemID`/`itemID` naming reported.

**Sources**

- Live chunks (2026-12-20), base `https://sf16-website-login.neutral.tiktokcdn-eu.com/obj/tiktok_web_login_static_eu/tiktok/webapp/main/react-compiler/webapp-desktop/static/js/async/`:
  - `foryou.islands.8b07eced.js` (`useFYPRecommendListFirstPull`, `getRecommendList` call sites, `enableDummyRequest` with `aid:1988, count:6`)
  - `3725.78dee793.js` (`pullType === 1` / `=== 2` count selection, load-more param object)
  - `8375.4f198469.js` (`getFollowingList` service call)
- https://github.com/cv-cat/tiktokapis/blob/master/api/tiktok_web.py (`_current_params`, `get_recommend_feed`, `post_recommend_feed`)
- https://github.com/caixax/opentok/blob/main/docs/TIKTOK-API.md
- https://github.com/oyetomi/tiktok-web-api (`tiktokrapi/mixins/feed.py`, README)
- https://github.com/go-tiktok/tiktok/blob/v0.4.0/tiktok.go
- https://urlscan.io/responses/7e5c03620c109a8057ca4c20386b17b8b2a1d86c30fbef7fffbe6791d7e0e1c6/ (reported via search snippet; urlscan now returns 403 to direct fetch)

---

### B7. Does recommend paginate with a cursor?

**Answer: no, not on For You. Every call is a fresh batch.**

- opentok (verified live by running the real browser app): `/api/recommend/item_list/` "Does not paginate with a cursor: every call is a fresh batch." By contrast `/api/post/item_list/` (profiles), `/api/comment/list/` and `/api/following/item_list/` do paginate with a real cursor.
- Official web client (from source): the For You atom keeps `cursor: "0"` as an unused default, and load-more calls `getRecommendList` with `pullType: 2` and the current `fypFeederItemId`; no cursor value from the previous response is ever sent. First pull is `pullType: 1`.
- captapi (third-party API, reported): For You `nextCursor` is always null.
- cv-cat logged-in Chrome capture and oyetomi both send recommend without a `cursor` parameter.
- Response fields still exist and look like cursor paging: `itemList` (items), `hasMore` (boolean; some older Go clients tolerate number/string encodings, and the atom defaults `hasMore: true`), `cursor` (string, default `"0"`), `statusCode` (`0` = Ok), `extra.logid`. `hasMore: false` with an empty or short `itemList` means the feed batch is exhausted or the call was throttled; it is not a reliable "end of TikTok" signal.
- Older projects that pass a cursor to recommend exist (`go-tiktok` `Recommend(count, cursor)` and `pull_type=0`), but no current implementation or capture shows the server honoring it for FYP. Do not rely on it.
- If a cursor is ever sent to an endpoint that takes one, it goes inside the query before the signature tail, at the fixed slot for that endpoint (Following places it right after `coverFormat`; capture position for recommend is unknown because it is never sent there).

**Confidence:** no-cursor behavior verified by opentok's live testing and confirmed by today's official bundle; response field types from source (`go-tiktok`, atom defaults, opentok); cursor slot positions from reported Chrome captures.

**Sources**

- https://github.com/caixax/opentok/blob/main/docs/TIKTOK-API.md
- `foryou.islands.8b07eced.js`, `3725.78dee793.js` (live chunks, URLs above)
- https://captapi.com/apis/tiktok-trending-feed
- https://github.com/go-tiktok/tiktok/blob/v0.4.0/tiktok.go
- https://github.com/cv-cat/tiktokapis/blob/master/api/tiktok_web.py

---

### B8. How the real web client keeps the For You feed going

**Answer**

1. **First load.** Page HTML already embeds a preloaded `itemList` and `webapp.app-context` (`wid`, `odinId`, `webIdCreatedTime`, `csrfToken`, `user`). Then the first pull fires with `pullType: 1`, the SSR `fypFeederItemId` as `itemId`/`fypFeederItemId`, `watchLiveLastTime` (ms), `device_type`, `ttamParams`, `fromPage`, and `count` from AB (`firstPullCount`, fallback bundle value 6).
2. **Prefetch / load more.** When remaining unseen items drop to the prefetch threshold (`preloadThreshold`), it calls `getRecommendList({ key: ForYou, routeName, user, abTestVersion, language, fromPage, watchLiveLastTime, device_type, ttamParams, playModeForTea, fypFeederItemId, fetchCount })`. The model defaults missing `pullType` to `2` and requests `count: 30` (reported snippet), or AB `cinemaInnerFeedLoadMoreCount`. The first/current item id is sent back (`itemId` / `fypFeederItemId` / `insertedItemID`), which is the client's de-dup hint to the recommender. The list is appended; nothing is removed server-side by cursor.
3. **Optional endpoints in the same family.**
   - `GET /api/preload/item_list/` with `count=3`, `coverFormat=2`, `video_encoding=dash`, `from_page=fyp`: prefetch seed (oyetomi, verified live 2026-05-07).
   - `GET /api/related/item_list/` with `itemID=<aweme_id>`, `count`, `coverFormat`, `from_page=video`.
   - `GET /api/following/item_list/` (Following feed, not For You): requires a live session; query `from_page=following`, `count=9`, `coverFormat=2`, `cursor=<state.cursor ?? "">`, `isNonPersonalized=false`, `isResetCounterUsed=true`, `level=1`, `pullType=1`, `language`, `aid`, `clientABVersions` (bundle `getFollowingList` + cv-cat capture). This one **does** have a real cursor. Missing `pullType`/`level`/`isResetCounterUsed` gives HTTP 400 `statusCode 10201 "missing required fields"` (MyDouyin #19, Dec 2026, fixed by matching the web params).
   - `GET /api/preload/item_list/` + `POST /api/recommend/item_list/` gzip telemetry variant: what the live page actually issues; the GET is the simpler equivalent.
4. **Recommended native-client loop.** Call `recommend/item_list` once with `pullType=1` (short count is fine, but expect only a couple of items logged-out; with a session use `count=6` to `20`). Append results, remember the first/current item id as `itemID`/`insertedItemID`/`fypFeederItemId`, then call again with `pullType=2` when the queue runs low. Filter duplicates locally by `itemStruct.id` (the recommender uses the feeder id to reduce repeats but does not guarantee none). Stop or back off on empty `itemList`, missing `itemList`, or `hasMore: false`.

**Confidence:** from source for the prefetch call shape, pullType 1/2 split and count AB keys; reported for default `count=30`, `insertedItemID` rename and `preloadThreshold` numeric value; endpoint details for preload/related/following reported from live-tested community clients.

**Sources**

- Live chunks `foryou.islands.8b07eced.js`, `3725.78dee793.js`, `8375.4f198469.js` (URLs in B6).
- https://github.com/oyetomi/tiktok-web-api (`tiktokrapi/mixins/feed.py`)
- https://github.com/cv-cat/tiktokapis/blob/master/api/tiktok_web.py (`get_following_item_list`)
- https://github.com/caixax/opentok/blob/main/docs/TIKTOK-API.md
- https://github.com/margbug01/MyDouyin/issues/19
- https://urlscan.io/responses/7e5c03620c109a8057ca4c20386b17b8b2a1d86c30fbef7fffbe6791d7e0e1c6/ (reported snippet)

---

### B9. Risks and operating guidance

**Rate limits and blocking**

- `check_qrconnect` `error_code: 7` ("Maximum number of attempts reached") appeared on every call from this IP on 2026-12-20, including bogus tokens, on two hosts. It is a per-IP throttle window, not a bad-token error. Back off (5 s, then 60 s), do not burst polls, and regenerate the QR only when it actually expires. A persistent 7 for minutes while polling every ~1 s is documented (DouYin_Spider #106).
- Empty HTTP 200 body (or `{}`) from `/api/...` on TikTok web = captcha gate / silent throttle, not a signing failure (opentok, verified live). opentok caps at 3 concurrent requests and adds exponential backoff with jitter; a separate project using the same endpoints in-app still got `verification required (empty, http=200)` on profile calls (MyDouyin #19).
- Community reports point to unstable proxies/IP mismatch, missing or inconsistent device headers, and high request rates as triggers for code 7 and feed throttling. Not verified for TikTok here; treat as hypotheses.

**Session lifetime**

- TikTok cookie policy lists `sid_tt` retained for 2 months. `sid_guard` values seen in the wild look like `<...>|<issued_ts>|5184000|<date>`, and 5184000 s = 60 days. oyetomi's README says `sessionid` stays valid about 6 months. No single authoritative server-side TTL is established here; **unresolved**, plan for roughly 60 days and re-check periodically.
- `sessionid` can persist in the jar after the server session is dead. Validate with `/passport/web/account/info/?aid=1988&app_language=en&app_name=tiktok_web` (`message: "success"`), never by cookie presence.
- `msToken` from `get_qrcode` lives 10 days; feed calls return a fresh `msToken` via `Set-Cookie`. Persist the rotated value and use the same value in the query and cookie.
- On the login page `tt_csrf_token` is HttpOnly and short-lived (session cookie); `ttwid` lasts 1 year. Keep both in the jar from `/login/qrcode`.

**Hygiene**

- One UA/ClientHello/IP per session. Do not mix Chrome 137 TLS with a Firefox UA (Hexer-7 uses Firefox 129 and gets different cookie behavior); the parent's Chrome 137 wreq profile should send the matching Chrome UA and `sec-ch-ua*` headers.
- Sequential feed calls, 800 ms to 2 s apart, with exponential backoff plus jitter on empty body, HTTP 429, or captcha HTML. Stay at or below 3 in-flight requests.
- The QR expires 60 s after `get_qrcode`; start the first poll after the user has had time to open TikTok on the phone (the official page shows the QR and polls immediately with an 800 ms retry, so 1 to 2 s polling is safe if not throttled).
- Do not attempt live polling from this IP again today; the rate-limit window is already hit. Re-test from a clean IP or after a cooldown with one poll per 2 s.
- Logout does not need the server call for a local client; clearing the jar is sufficient. Call `/passport/web/logout/` only if server-side invalidation is wanted.

**Sources**

- Live probes 2026-12-20 (A1, A2, A4).
- https://github.com/caixax/opentok/blob/main/docs/TIKTOK-API.md (sections "Empty bodies: it is a captcha", "Silent throttling: the empty 200")
- https://www.tiktok.com/legal/page/eea/cookies/en (cookie retention table)
- https://github.com/oyetomi/tiktok-web-api (README session notes)
- https://github.com/margbug01/MyDouyin/issues/19
- https://github.com/cv-cat/DouYin_Spider/issues/106
- https://docs.rs/libresoda-fork/latest/libresoda/soda/qr_login/index.html
