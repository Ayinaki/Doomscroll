//! Signed TikTok web recommend feed from a native Rust client, plus QR login and paged feed fetches.

pub mod auth;
pub mod signer;

pub use auth::{
    AccountInfo, QrCode, QrLogin, QrStatus, SavedSession, SessionExpired, account_info, has_saved_session,
    load_saved_session, logout, session_file_path,
};

use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use wreq::Client;
use wreq_util::Emulation;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36";
const BROWSER_VERSION: &str = "5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36";
const ORIGIN: &str = "https://www.tiktok.com";
const API: &str = "https://www.tiktok.com/api/recommend/item_list/";

#[derive(Debug, Clone, Default)]
pub struct RecommendResult {
    pub status: u16,
    pub body: String,
    pub item_count: usize,
    pub first_item_id: Option<String>,
    pub headers: Vec<(String, String)>,
    pub signed_query: String,
    pub bootstrap_ms_token: bool,
    pub steps: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AppContext {
    pub wid: Option<String>,
    pub odin_id: Option<String>,
    pub region: Option<String>,
    pub csrf_token: Option<String>,
    pub web_id_created_time: Option<String>,
    pub ab_test_versions: Option<String>,
}

pub struct Session {
    pub client: Client,
    pub cookies: HashMap<String, String>,
    pub app: AppContext,
    pub steps: Vec<String>,
    /// True when the cookie jar came from a saved login session.
    pub logged_in: bool,
}

pub(crate) fn make_client() -> Result<Client> {
    // Bounded timeouts so a stalled TikTok response cannot hang the QR worker or a feed refill.
    Client::builder()
        .emulation(Emulation::Chrome137)
        .timeout(std::time::Duration::from_secs(15))
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()
        .context("building wreq client")
}

pub(crate) fn now_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

pub(crate) fn cookie_header(cookies: &HashMap<String, String>) -> String {
    let mut pairs: Vec<_> = cookies.iter().collect();
    pairs.sort_by_key(|(k, _)| *k);
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

pub(crate) fn absorb_set_cookies(headers: &wreq::header::HeaderMap, jar: &mut HashMap<String, String>) -> Vec<String> {
    let mut names = Vec::new();
    for value in headers.get_all("set-cookie") {
        let Ok(text) = value.to_str() else { continue };
        let first = text.split(';').next().unwrap_or("");
        if let Some((name, val)) = first.split_once('=') {
            let name = name.trim();
            let val = val.trim();
            if !name.is_empty() && !val.is_empty() {
                jar.insert(name.to_string(), val.to_string());
                names.push(name.to_string());
            }
        }
    }
    names
}

/// Returns the `__DEFAULT_SCOPE__` object from the SSR rehydration script.
pub(crate) fn parse_default_scope(html: &str) -> Option<Value> {
    let marker = "__UNIVERSAL_DATA_FOR_REHYDRATION__";
    let at = html.find(marker)?;
    let open = html[at..].find('>')? + at;
    let close = html[open..].find("</script>")? + open;
    let json: Value = serde_json::from_str(html[open + 1..close].trim()).ok()?;
    let scope = json.get("__DEFAULT_SCOPE__")?.clone();
    scope.is_object().then_some(scope)
}

fn parse_app_context(html: &str) -> Option<AppContext> {
    let scope = parse_default_scope(html)?;
    let ctx = &scope["webapp.app-context"];
    if !ctx.is_object() {
        return None;
    }
    let s = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    Some(AppContext {
        wid: s(&ctx["wid"]),
        odin_id: s(&ctx["odinId"]),
        region: s(&ctx["region"]),
        csrf_token: s(&ctx["csrfToken"]),
        web_id_created_time: s(&ctx["webIdCreatedTime"]),
        ab_test_versions: s(&ctx["abTestVersion"]["versionName"]),
    })
}

pub(crate) fn cookie_names(cookies: &HashMap<String, String>) -> Vec<String> {
    let mut names: Vec<String> = cookies.keys().cloned().collect();
    names.sort();
    names
}

fn api_headers(cookie: &str, csrf: Option<&str>, referer: &str) -> Vec<(String, String)> {
    let mut h = vec![
        ("User-Agent".into(), UA.into()),
        ("Accept".into(), "application/json, text/plain, */*".into()),
        ("Accept-Language".into(), "en-US,en;q=0.9".into()),
        ("Referer".into(), referer.into()),
        ("Origin".into(), ORIGIN.into()),
        ("sec-ch-ua".into(), "\"Chromium\";v=\"137\", \"Not/A)Brand\";v=\"24\", \"Google Chrome\";v=\"137\"".into()),
        ("sec-ch-ua-mobile".into(), "?0".into()),
        ("sec-ch-ua-platform".into(), "\"Windows\"".into()),
        ("sec-fetch-dest".into(), "empty".into()),
        ("sec-fetch-mode".into(), "cors".into()),
        ("sec-fetch-site".into(), "same-origin".into()),
        ("priority".into(), "u=1, i".into()),
        ("Cookie".into(), cookie.into()),
    ];
    if let Some(token) = csrf {
        h.push(("x-secsdk-csrf-token".into(), token.into()));
    }
    h
}

fn apply_headers(mut req: wreq::RequestBuilder, headers: &[(String, String)]) -> wreq::RequestBuilder {
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req
}

/// Loads a saved login session when one exists, otherwise starts an anonymous identity.
async fn bootstrap() -> Result<Session> {
    let saved = crate::auth::load_saved_session();
    bootstrap_with_saved(saved.as_ref()).await
}

async fn bootstrap_with_saved(saved: Option<&crate::auth::SavedSession>) -> Result<Session> {
    let client = make_client()?;
    let mut cookies = HashMap::new();
    let mut steps = Vec::new();
    let logged_in = saved.is_some();

    if let Some(session) = saved {
        cookies = session.cookies_snapshot();
        steps.push(format!(
            "session: reusing saved session for @{} (cookies: {})",
            session.username,
            cookie_names(&cookies).join(", ")
        ));
    }

    // 1. Anonymous device registration; this usually sets ttwid. A saved session already has one.
    if cookies.contains_key("ttwid") {
        steps.push("register: skipped (ttwid present in saved session)".into());
    } else {
        let reg_body = format!(
            "{{\"region\":\"GB\",\"aid\":1988,\"needFid\":false,\"service\":\"www.tiktok.com\",\"migrate_info\":{{\"ticket\":\"\",\"source\":\"node\"}},\"cbUrlProtocol\":\"https\",\"union\":true}}"
        );
        let resp = client
            .post(format!("{ORIGIN}/ttwid/union/register/"))
            .header("User-Agent", UA)
            .header("Content-Type", "application/json")
            .header("Accept", "*/*")
            .body(reg_body)
            .send()
            .await
            .context("POST /ttwid/union/register/")?;
        let status = resp.status().as_u16();
        let names = absorb_set_cookies(resp.headers(), &mut cookies);
        let body = resp.text().await.unwrap_or_default();
        steps.push(format!(
            "register: HTTP {status}, set-cookie [{names:?}], body {:?}",
            body.chars().take(120).collect::<String>()
        ));
    }

    // 2. Load SSR pages until app-context (wid) appears.
    let mut app = AppContext::default();
    let ssr_paths: [&str; 3] = if logged_in {
        ["/foryou", "/explore", "/"]
    } else {
        ["/explore", "/", "/foryou"]
    };
    for path in ssr_paths {
        let mut headers = vec![
            ("User-Agent".to_string(), UA.to_string()),
            (
                "Accept".to_string(),
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
            ),
            ("Accept-Language".to_string(), "en-US,en;q=0.9".to_string()),
            ("Referer".to_string(), format!("{ORIGIN}/")),
        ];
        if !cookies.is_empty() {
            headers.push(("Cookie".to_string(), cookie_header(&cookies)));
        }
        let resp = apply_headers(client.get(format!("{ORIGIN}{path}")), &headers)
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        let status = resp.status().as_u16();
        let names = absorb_set_cookies(resp.headers(), &mut cookies);
        let html = resp.text().await.unwrap_or_default();
        let parsed = parse_app_context(&html);
        let has_wid = parsed.as_ref().and_then(|a| a.wid.clone());
        steps.push(format!(
            "identity {path}: HTTP {status}, {} bytes, set-cookie [{names:?}], wid={:?}",
            html.len(),
            has_wid
        ));
        if let Some(a) = parsed {
            if a.wid.is_some() {
                app = a;
                break;
            }
        }
    }

    // 3. Bootstrap call; collect msToken issued in Set-Cookie.
    if let Some(wid) = app.wid.clone() {
        let region = app.region.clone().unwrap_or_else(|| "US".into());
        let url = format!(
            "{API}?aid=1988&count=10&app_name=tiktok_web&device_platform=web_pc&device_id={wid}&region={region}&priority_region={region}"
        );
        let headers = api_headers(&cookie_header(&cookies), app.csrf_token.as_deref(), &format!("{ORIGIN}/"));
        let resp = apply_headers(client.get(url), &headers)
            .send()
            .await
            .context("msToken bootstrap GET")?;
        let status = resp.status().as_u16();
        let names = absorb_set_cookies(resp.headers(), &mut cookies);
        let body = resp.text().await.unwrap_or_default();
        steps.push(format!(
            "mstoken bootstrap: HTTP {status}, set-cookie [{names:?}], body {} bytes {:?}",
            body.len(),
            body.chars().take(120).collect::<String>()
        ));
    } else {
        steps.push("mstoken bootstrap skipped: no wid from app-context".into());
    }

    Ok(Session {
        client,
        cookies,
        app,
        steps,
        logged_in,
    })
}

/// Query pairs for one recommend call.
///
/// `feed_id` is the caller's opaque page token (the item id from the previous call). `None` means
/// a first pull (`pullType=1`, `itemID` empty, the verified logged-out shape). `Some(id)` means a
/// load-more pull: `pullType=2` with `itemID` and `fypFeederItemId` set to that id. The real web
/// client never sends a `cursor` parameter to recommend; every call is a fresh batch.
fn build_pairs(session: &Session, count: u32, feed_id: Option<&str>) -> Vec<(String, String)> {
    let region = session.app.region.clone().unwrap_or_else(|| "US".into());
    let load_more = feed_id.is_some();
    let feed_id = feed_id.unwrap_or("");
    let tz = std::env::var("TIKTOK_TZ").unwrap_or_else(|_| {
        if region == "GB" { "Europe/London".into() } else { "America/New_York".into() }
    });
    let lang = if region == "GB" { "en-GB".to_string() } else { "en-US".to_string() };
    let now = now_secs();
    let day_of_week = (now / 86_400 + 4) % 7; // 1970-01-01 was a Thursday
    let time_of_day = (now % 86_400) / 3600;
    // Order mirrors a live logged-out Chrome request to /foryou (captured 2026-12-20).
    // `fypFeederItemId` is only sent on load-more (pullType=2) with the current feed item id.
    let mut pairs: Vec<(String, String)> = [
        ("WebIdLastTime", now.to_string()),
        ("aid", "1988".to_string()),
        ("app_language", lang.clone()),
        ("app_name", "tiktok_web".into()),
        ("browser_language", lang.clone()),
        ("browser_name", "Mozilla".into()),
        ("browser_online", "true".into()),
        ("browser_platform", "Win32".into()),
        ("browser_version", BROWSER_VERSION.into()),
        ("channel", "tiktok_web".into()),
        ("clientABVersions", session.app.ab_test_versions.clone().unwrap_or_default()),
        ("cookie_enabled", "true".into()),
        ("count", count.to_string()),
        ("coverFormat", "2".into()),
        ("cpu_core_number", "16".into()),
        ("dark_mode", "false".into()),
        ("data_collection_enabled", "false".into()),
        ("day_of_week", day_of_week.to_string()),
        ("device_id", session.app.wid.clone().unwrap_or_default()),
        ("device_platform", "web_pc".into()),
        ("device_score", "8.71".into()),
        ("device_type", "web_h264".into()),
        ("enable_cache", "false".into()),
        ("focus_state", "true".into()),
        ("from_page", "fyp".into()),
        ("fypFeederItemId", feed_id.to_string()),
        ("history_len", "2".into()),
        ("isNonPersonalized", if session.logged_in { "false".into() } else { "true".into() }),
        ("is_fullscreen", "false".into()),
        ("is_new_user", if session.logged_in { "false".into() } else { "true".into() }),
        ("is_page_visible", "true".into()),
        ("itemID", feed_id.to_string()),
        ("language", "en".into()),
        ("launch_mode", "direct".into()),
        ("network", "10".into()),
        ("odinId", session.app.odin_id.clone().unwrap_or_default()),
        ("os", "windows".into()),
        ("priority_region", String::new()),
        ("pullType", if load_more { "2".into() } else { "1".into() }),
        ("referer", String::new()),
        ("region", region.clone()),
        ("root_referer", String::new()),
        ("screen_height", "1080".into()),
        ("screen_width", "1920".into()),
        ("showAboutThisAd", "true".into()),
        ("showAds", "false".into()),
        ("store_region", region),
        ("time_of_day", time_of_day.to_string()),
        ("tz_name", tz),
        ("video_encoding", "dash_2".into()),
        ("vv_count", "0".into()),
        ("vv_count_fyp", "0".into()),
        ("watchLiveLastTime", String::new()),
        ("webcast_language", lang),
        ("window_height", "1080".into()),
        ("window_width", "1920".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    if !load_more {
        // First pull: no feeder id, matching the logged-out capture.
        pairs.retain(|(k, _)| k != "fypFeederItemId");
    }
    pairs
}

pub struct FetchOptions {
    pub count: u32,
    pub send_ms_token: bool,
    pub sign: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            count: 10,
            send_ms_token: false,
            sign: true,
        }
    }
}

/// Runs the whole flow and returns the unparsed response plus metadata.
pub async fn fetch_recommend_verbose(opts: FetchOptions) -> Result<RecommendResult> {
    let session = bootstrap().await?;
    let pairs = build_pairs(&session, opts.count, None);
    let ms_token = if opts.send_ms_token {
        session.cookies.get("msToken").cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let (query, _params) = if opts.sign {
        signer::sign_request(&pairs, &signer::SignOptions::new(ms_token, UA))
    } else {
        (signer::encode_query(&pairs), Default::default())
    };
    let url = format!("{API}?{query}");
    let cookie = cookie_header(&session.cookies);
    let headers = api_headers(&cookie, session.app.csrf_token.as_deref(), &format!("{ORIGIN}/foryou"));
    let resp = apply_headers(session.client.get(url), &headers)
        .send()
        .await
        .context("GET /api/recommend/item_list/")?;
    let status = resp.status().as_u16();
    let mut interesting = Vec::new();
    for name in [
        "content-type",
        "tt-ticket-guard-result",
        "x-tt-logid",
        "tt_orcas_res",
        "server-timing",
        "set-cookie",
    ] {
        for value in resp.headers().get_all(name) {
            if let Ok(text) = value.to_str() {
                if name == "set-cookie" {
                    let short = text.split('=').next().unwrap_or("").to_string();
                    interesting.push((name.to_string(), format!("{short}=<redacted>")));
                } else {
                    interesting.push((name.to_string(), text.to_string()));
                }
            }
        }
    }
    let body = resp.text().await.unwrap_or_default();
    let json: Option<Value> = serde_json::from_str(&body).ok();
    let item_count = json
        .as_ref()
        .and_then(|j| j["itemList"].as_array())
        .map(Vec::len)
        .unwrap_or(0);
    let first_item_id = json
        .as_ref()
        .and_then(|j| j["itemList"][0]["id"].as_str())
        .map(str::to_string);

    Ok(RecommendResult {
        status,
        body,
        item_count,
        first_item_id,
        headers: interesting,
        signed_query: query,
        bootstrap_ms_token: session.cookies.contains_key("msToken"),
        steps: session.steps,
    })
}

/// Replays a request captured from a real browser (capture2.json) through wreq.
pub async fn replay_capture(path: &str) -> Result<RecommendResult> {
    let raw = std::fs::read_to_string(path)?;
    let capture: Value = serde_json::from_str(&raw)?;
    let hit = &capture["hits"][0];
    let url = hit["url"].as_str().context("capture has no url")?.to_string();
    let client = Client::builder().emulation(Emulation::Chrome137).build()?;
    let mut req = client.get(&url);
    if let Some(headers) = hit["requestHeaders"].as_object() {
        for (k, v) in headers {
            let lower = k.to_ascii_lowercase();
            if lower.starts_with(':')
                || matches!(lower.as_str(), "host" | "content-length" | "accept-encoding" | "connection" | "cookie2")
            {
                continue;
            }
            if let Some(text) = v.as_str() {
                // Header names arrive lower-case; HTTP/2 requires them lower-case on the wire.
                req = req.header(lower.as_str(), text);
            }
        }
    }
    let resp = req.send().await.context("replay GET")?;
    let status = resp.status().as_u16();
    let mut interesting = Vec::new();
    for name in ["content-type", "tt-ticket-guard-result", "x-tt-logid", "tt_orcas_res", "set-cookie"] {
        for value in resp.headers().get_all(name) {
            if let Ok(text) = value.to_str() {
                interesting.push((name.to_string(), text.to_string()));
            }
        }
    }
    let body = resp.text().await.unwrap_or_default();
    let json: Option<Value> = serde_json::from_str(&body).ok();
    Ok(RecommendResult {
        status,
        item_count: json.as_ref().and_then(|j| j["itemList"].as_array()).map(Vec::len).unwrap_or(0),
        first_item_id: json.as_ref().and_then(|j| j["itemList"][0]["id"].as_str()).map(str::to_string),
        headers: interesting,
        body,
        ..Default::default()
    })
}

/// Blocking entry point for a sync app: fetch one signed recommend page.
/// Do not call it from inside a Tokio runtime; use `fetch_recommend_verbose` there.
pub fn fetch_recommend(count: u32) -> Result<Value> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let result = rt.block_on(fetch_recommend_verbose(FetchOptions {
        count,
        ..Default::default()
    }))?;
    serde_json::from_str(&result.body).map_err(|e| anyhow!("response is not JSON: {e}: {}", result.body.chars().take(200).collect::<String>()))
}

// ---- paged recommend ----

const TOKEN_PREFIX: &str = "pull2:";

#[derive(Clone, Debug, Default)]
pub struct RecommendBatch {
    /// Raw item objects from `itemList` (video, author, stats, ...).
    pub items: Vec<Value>,
    /// Opaque page token for the next load-more call. Pass it back unmodified as `cursor`.
    /// `None` means there is no next call: start a new first pull with `cursor = None` if needed.
    pub cursor: Option<String>,
    /// `hasMore` from the last response.
    pub has_more: bool,
    /// Number of HTTP pages actually fetched.
    pub pages: usize,
    /// `tt_chain_token` cookie from the session that requested these items. The video CDN
    /// answers 403 to native players unless they send `Referer: https://www.tiktok.com/` and
    /// this cookie value with the media request.
    pub tt_chain_token: Option<String>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct PageMeta {
    pub has_more: bool,
    /// Feed item id the next load-more call should reference, from the first item of the page.
    pub next_id: Option<String>,
}

/// Turns a caller-supplied opaque token into the feed item id for `itemID`/`fypFeederItemId`.
/// Accepts the token this crate returns (`pull2:<item id>`), a bare item id, or a `pull1:`/`pull2:` prefix.
pub(crate) fn parse_feed_token(token: &str) -> Option<String> {
    let trimmed = token.trim();
    let inner = trimmed.strip_prefix(TOKEN_PREFIX).unwrap_or(trimmed).trim();
    (!inner.is_empty()).then(|| inner.to_string())
}

/// Builds the opaque token returned to callers from a feed item id.
pub(crate) fn make_feed_token(item_id: &str) -> String {
    format!("{TOKEN_PREFIX}{item_id}")
}

fn item_id(item: &Value) -> Option<String> {
    match item.get("id")? {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Extracts `hasMore` and the load-more anchor id from a recommend response.
/// `fypFeederItemId` (top level or under `extra`) wins when present; otherwise the first item's id.
pub(crate) fn parse_page_meta(json: &Value) -> PageMeta {
    let has_more = match json.get("hasMore").or_else(|| json.get("has_more")) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => s == "true" || s == "1",
        _ => false,
    };
    let anchor = |v: Option<&Value>| match v? {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let items = json.get("itemList").and_then(Value::as_array);
    let next_id = anchor(json.get("fypFeederItemId"))
        .or_else(|| anchor(json.pointer("/extra/fypFeederItemId")))
        .or_else(|| items.and_then(|list| list.first()).and_then(item_id));
    PageMeta { has_more, next_id }
}

enum PageFailure {
    /// TikTok rejected the session itself (auth error / expired). Always returned as Err.
    Expired(String),
    /// HTTP/network/parse failure for one page.
    Other(anyhow::Error),
}

struct PageOutcome {
    items: Vec<Value>,
    has_more: bool,
    next_id: Option<String>,
}

async fn fetch_recommend_page(session: &mut Session, count: u32, feed_id: Option<&str>) -> std::result::Result<PageOutcome, PageFailure> {
    let pairs = build_pairs(session, count, feed_id);
    // Logged-in calls put the cookie's msToken in the query as well; the anonymous shape keeps it
    // empty, as verified against the live logged-out feed.
    let ms_token = if session.logged_in {
        session.cookies.get("msToken").cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let (query, _params) = signer::sign_request(&pairs, &signer::SignOptions::new(ms_token, UA));
    let url = format!("{API}?{query}");
    let cookie = cookie_header(&session.cookies);
    let headers = api_headers(&cookie, session.app.csrf_token.as_deref(), &format!("{ORIGIN}/foryou"));
    let resp = apply_headers(session.client.get(url), &headers)
        .send()
        .await
        .map_err(|e| PageFailure::Other(anyhow!("GET /api/recommend/item_list/: {e}")))?;
    let status = resp.status().as_u16();
    let names = absorb_set_cookies(resp.headers(), &mut session.cookies);
    if !names.is_empty() {
        session.steps.push(format!("recommend page: set-cookie [{names:?}]"));
    }
    let body = resp.text().await.unwrap_or_default();
    let login_hint = if session.logged_in {
        " The saved session may have expired or been rejected; log in again with QR login."
    } else {
        ""
    };
    // Only an auth rejection counts as an expired session. HTTP 429, empty bodies and API errors
    // are throttles or transient failures; the caller retries later instead of asking for a login.
    if (status == 401 || status == 403) && session.logged_in {
        let msg = format!("TikTok answered HTTP {status} on the recommend feed.{login_hint}");
        return Err(PageFailure::Expired(msg));
    }
    if !(200..300).contains(&status) {
        return Err(PageFailure::Other(anyhow!(
            "recommend API returned HTTP {status}: {}",
            body.chars().take(160).collect::<String>()
        )));
    }
    // An empty or HTML body on HTTP 200 is TikTok's captcha gate / silent throttle.
    let json: Value = serde_json::from_str(&body).map_err(|_| {
        let what = if body.trim().is_empty() { "empty body (captcha gate or throttle)" } else { "non-JSON body" };
        PageFailure::Other(anyhow!("recommend feed returned {what} (HTTP {status}, {} bytes).", body.len()))
    })?;
    let code = json
        .get("status_code")
        .or_else(|| json.get("statusCode"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if code != 0 {
        let msg = json
            .get("status_msg")
            .or_else(|| json.get("statusMsg"))
            .or_else(|| json.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return Err(PageFailure::Other(anyhow!("TikTok recommend API error status_code {code} {msg:?}.")));
    }
    let has_feed_shape = json.get("itemList").is_some_and(Value::is_array)
        || json.get("hasMore").is_some()
        || json.get("has_more").is_some();
    if !has_feed_shape {
        return Err(PageFailure::Other(anyhow!(
            "recommend response has no itemList or hasMore (status_code {code}, {} bytes).",
            body.len()
        )));
    }
    let items: Vec<Value> = json.get("itemList").and_then(Value::as_array).cloned().unwrap_or_default();
    let meta = parse_page_meta(&json);
    Ok(PageOutcome {
        items,
        has_more: meta.has_more,
        next_id: meta.next_id,
    })
}

/// Blocking feed fetch with load-more support. Uses the saved session when present (personalized
/// feed, `isNonPersonalized=false`), otherwise an anonymous bootstrap (unchanged logged-out flow).
///
/// `cursor` is an OPAQUE page token and must be passed back unmodified from `RecommendBatch.cursor`:
/// - `None` starts a first pull (`pullType=1`, no feeder id).
/// - `Some(token)` is a load-more pull (`pullType=2`) that sends the token's item id as `itemID` and
///   `fypFeederItemId`. The recommend endpoint has no numeric cursor; every call returns a fresh batch.
///
/// One bootstrap, then up to `max_pages` HTTP pages (`pages` in the result). Paging stops when
/// `max_pages` pages were fetched (at least one is always attempted), `min_items` items were
/// collected after the first page, a response says `hasMore=false`, an `itemList` comes back empty,
/// or a page request fails. A first-page failure returns Err; a later-page failure returns the
/// items collected so far with `has_more: true` and the last good token so the caller can retry.
/// Anonymous calls always use the first-pull shape and return `cursor: None`.
/// When a saved session is rejected by TikTok (account check error 13, or HTTP 401/403 on the
/// feed) the call returns an `Err` whose source is `SessionExpired`, so the UI can offer QR login
/// again; throttles, empty bodies and network errors are plain errors and the saved file is kept.
///
/// Do not call it from inside a Tokio runtime.
pub fn fetch_recommend_batch_paged(cursor: Option<&str>, count: u32, max_pages: usize, min_items: usize) -> Result<RecommendBatch> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(fetch_recommend_batch_paged_async(cursor, count, max_pages, min_items))
}

async fn fetch_recommend_batch_paged_async(
    cursor: Option<&str>,
    count: u32,
    max_pages: usize,
    min_items: usize,
) -> Result<RecommendBatch> {
    // Captured before any request so a logout during this fetch stops cookie rotation writes.
    let epoch = crate::auth::logout_epoch();
    let mut session = bootstrap().await?;

    // Cookie presence is not proof of a live session: ask account/info before paging when logged in.
    // Only a typed rejection (error code 13, HTTP 401/403) is reported as an expired session.
    if session.logged_in {
        match crate::auth::check_account(&session.client, &mut session.cookies).await {
            Ok(_) => {}
            Err(crate::auth::AccountError::Expired(msg)) => {
                return Err(anyhow::Error::new(SessionExpired(format!(
                    "saved session expired: {msg}. Log in again with QR login (the saved session file was kept)."
                ))));
            }
            // Network hiccup on the probe: let the feed request itself decide.
            Err(crate::auth::AccountError::Other(_)) => {}
        }
    }

    let page_limit = max_pages.max(1);
    let mut items: Vec<Value> = Vec::new();
    let mut pages = 0usize;
    let mut feed_id: Option<String> = cursor.and_then(parse_feed_token);
    let mut token: Option<String> = feed_id.as_deref().map(make_feed_token);
    let mut has_more = false;

    loop {
        if pages >= page_limit {
            break;
        }
        if pages > 0 && (items.len() >= min_items || feed_id.is_none()) {
            break;
        }
        let ms_before = session.cookies.get("msToken").cloned();
        match fetch_recommend_page(&mut session, count, feed_id.as_deref()).await {
            Ok(page) => {
                pages += 1;
                // Persist the rotated msToken so the next call signs with the same value.
                let ms_after = session.cookies.get("msToken").cloned();
                if session.logged_in && ms_after.is_some() && ms_after != ms_before {
                    if let Err(e) = crate::auth::persist_rotated_cookies(&session.cookies, epoch) {
                        session.steps.push(format!("msToken rotation not persisted: {e}"));
                    }
                }
                let got = page.items.len();
                items.extend(page.items);
                has_more = page.has_more;
                if !has_more || got == 0 {
                    // No more items, or an empty batch with hasMore=true: never spin.
                    token = None;
                    break;
                }
                if !session.logged_in {
                    // Logged out, the only verified shape is pullType=1 with no feeder id. No token
                    // is returned, so the next fetch is another fresh first pull.
                    token = None;
                    break;
                }
                // The next load-more call references the anchor item of the batch just received.
                feed_id = page.next_id.filter(|id| !id.is_empty());
                token = feed_id.as_deref().map(make_feed_token);
                if token.is_none() {
                    break;
                }
            }
            Err(PageFailure::Expired(msg)) => {
                return Err(anyhow::Error::new(SessionExpired(format!(
                    "{msg}. Log in again with QR login (the saved session file was kept)."
                ))));
            }
            Err(PageFailure::Other(err)) if pages == 0 => return Err(err),
            Err(PageFailure::Other(_)) => {
                // Keep the token that produced the failed page so the caller can retry it.
                return Ok(RecommendBatch {
                    items,
                    cursor: token,
                    has_more: true,
                    pages,
                    tt_chain_token: session.cookies.get("tt_chain_token").cloned(),
                });
            }
        }
    }

    Ok(RecommendBatch {
        items,
        cursor: if has_more { token } else { None },
        has_more,
        pages,
        tt_chain_token: session.cookies.get("tt_chain_token").cloned(),
    })
}

// ---- interactions (likes, favourites, comments) ----

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommentItem {
    pub cid: String,
    pub author: String,
    pub nickname: String,
    pub text: String,
    pub likes: u64,
    pub created_at: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommentPage {
    pub comments: Vec<CommentItem>,
    /// Opaque cursor to pass back for the next page.
    pub cursor: String,
    pub has_more: bool,
    pub total: u64,
}

fn api_status(json: &Value) -> i64 {
    match json.get("status_code").or_else(|| json.get("statusCode")) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn api_message(json: &Value) -> String {
    for key in ["status_msg", "statusMsg", "message", "msg"] {
        if let Some(text) = json.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return text.to_string();
        }
    }
    String::new()
}

fn session_rejected(detail: impl AsRef<str>) -> anyhow::Error {
    anyhow::Error::new(SessionExpired(format!(
        "TikTok rejected the saved session ({}). Log in again with QR login (the saved session file was kept).",
        detail.as_ref()
    )))
}

/// Turns one API reply into JSON, or a typed error. `status_code` 8/2483 and HTTP 401/403
/// while logged in mean TikTok rejected the session; everything else is a plain error.
fn parse_api_reply(status: u16, body: &str, logged_in: bool) -> Result<Value> {
    if logged_in && (status == 401 || status == 403) {
        return Err(session_rejected(format!("HTTP {status}")));
    }
    if !(200..300).contains(&status) {
        // Some write endpoints answer 4xx with a JSON status code (e.g. 10201 invalid parameters).
        if let Ok(json) = serde_json::from_str::<Value>(body) {
            let code = api_status(&json);
            if code != 0 {
                return api_error(code, &api_message(&json), logged_in);
            }
        }
        anyhow::bail!(
            "TikTok answered HTTP {status}: {}",
            body.chars().take(160).collect::<String>()
        );
    }
    let json: Value = serde_json::from_str(body).map_err(|_| {
        if body.trim().is_empty() {
            anyhow!("TikTok returned an empty body (captcha gate or throttle)")
        } else {
            anyhow!(
                "TikTok returned a non-JSON body: {}",
                body.chars().take(120).collect::<String>()
            )
        }
    })?;
    let code = api_status(&json);
    if code == 0 {
        return Ok(json);
    }
    api_error(code, &api_message(&json), logged_in)
}

fn api_error(code: i64, msg: &str, logged_in: bool) -> Result<Value> {
    let detail = if msg.is_empty() {
        format!("status_code {code}")
    } else {
        format!("status_code {code}: {msg}")
    };
    if logged_in && (code == 8 || code == 2483) {
        return Err(session_rejected(detail));
    }
    if code == 10201 {
        anyhow::bail!("TikTok rejected the request parameters (status_code 10201)");
    }
    anyhow::bail!("TikTok API error ({detail})")
}

/// `status_code: 0` alone does not mean the like stuck. In the digg reply `is_digg` is the
/// inverse of the resulting state: 0 after a saved like, 1 after a saved unlike, and 1 (not 0)
/// when a like was refused. Compare it with the state the caller asked for.
fn check_digg_reply(json: &Value, on: bool) -> Result<()> {
    let Some(value) = json.get("is_digg").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let digged_now = !value_bool(Some(value));
    if digged_now != on {
        anyhow::bail!(
            "TikTok did not accept the {} (is_digg {}). TikTok refused the change from this app, nothing was changed. Try again later.",
            if on { "like" } else { "unlike" },
            if value_bool(Some(value)) { 1 } else { 0 }
        );
    }
    Ok(())
}

/// Fresh P-256 keypair and the five `tt-ticket-guard-*` headers TikTok expects on web writes.
/// The web SDK signs `ticket=&path=<path>&timestamp=<secs>` with a device key and sends the
/// public key alongside; a fresh key with an empty ticket is accepted the same way.
pub(crate) struct TicketGuard {
    key: p256::ecdsa::SigningKey,
    public_key: String,
}

impl TicketGuard {
    pub(crate) fn generate() -> Self {
        use p256::elliptic_curve::rand_core::OsRng;
        let key = p256::ecdsa::SigningKey::random(&mut OsRng);
        let point = key.verifying_key().to_encoded_point(false);
        Self {
            key,
            public_key: b64(point.as_bytes()),
        }
    }

    fn client_data(&self, path: &str, now: u64) -> String {
        use p256::ecdsa::signature::Signer;
        let payload = format!("ticket=&path={path}&timestamp={now}");
        let signature: p256::ecdsa::Signature = self.key.sign(payload.as_bytes());
        let req_sign = b64(signature.to_der().as_bytes());
        let json = format!(
            "{{\"ts_sign\":\"\",\"req_content\":\"ticket,path,timestamp\",\"req_sign\":\"{req_sign}\",\"timestamp\":{now}}}"
        );
        b64(json.as_bytes())
    }

    pub(crate) fn headers(&self, path: &str, now: u64) -> Vec<(String, String)> {
        vec![
            ("tt-ticket-guard-client-data".into(), self.client_data(path, now)),
            ("tt-ticket-guard-web-version".into(), "1".into()),
            ("tt-ticket-guard-version".into(), "2".into()),
            ("tt-ticket-guard-public-key".into(), self.public_key.clone()),
            ("tt-ticket-guard-iteration-version".into(), "0".into()),
        ]
    }
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[derive(Clone, Copy)]
enum ActionKind {
    Digg,
    Collect,
    Comment,
}

/// Ordered query for a web write: the full 5.3.x browser parameter set (`_current_params`) plus
/// the endpoint-specific slots the web client uses. Parameter order is part of the signature.
fn action_params(
    session: &Session,
    kind: ActionKind,
    item_id: &str,
    sec_uid: &str,
    referer: &str,
    on: bool,
    text: &str,
) -> Vec<(String, String)> {
    let region = session.app.region.clone().unwrap_or_else(|| "US".into());
    let (tz, lang) = match region.as_str() {
        "GB" => ("Europe/London", "en-GB"),
        "DE" => ("Europe/Berlin", "de-DE"),
        "FR" => ("Europe/Paris", "fr-FR"),
        "BR" => ("America/Sao_Paulo", "pt-BR"),
        "JP" => ("Asia/Tokyo", "ja-JP"),
        _ => ("America/New_York", "en-US"),
    };
    let now = now_secs().to_string();
    let mut p: Vec<(String, String)> = Vec::new();
    let mut add = |k: &str, v: &str| p.push((k.to_string(), v.to_string()));
    add("WebIdLastTime", session.app.web_id_created_time.as_deref().unwrap_or(&now));
    if matches!(kind, ActionKind::Collect) {
        add("action", if on { "1" } else { "2" });
    }
    add("aid", "1988");
    add("app_language", lang);
    add("app_name", "tiktok_web");
    if matches!(kind, ActionKind::Digg | ActionKind::Comment) {
        add("aweme_id", item_id);
    }
    add("browser_language", lang);
    add("browser_name", "Mozilla");
    add("browser_online", "true");
    add("browser_platform", "Win32");
    add("browser_version", BROWSER_VERSION);
    add("channel", "tiktok_web");
    add("cookie_enabled", "true");
    add("data_collection_enabled", "true");
    add("device_id", session.app.wid.as_deref().unwrap_or(""));
    add("device_platform", "web_pc");
    add("focus_state", "true");
    add("from_page", "video");
    add("history_len", "3");
    add("is_fullscreen", "false");
    add("is_page_visible", "true");
    if matches!(kind, ActionKind::Collect) {
        add("itemId", item_id);
    }
    add("odinId", session.app.odin_id.as_deref().unwrap_or(""));
    add("os", "windows");
    add("priority_region", "");
    add("referer", referer);
    add("region", &region);
    add("root_referer", "https://www.tiktok.com/");
    add("screen_height", "1080");
    add("screen_width", "1920");
    if matches!(kind, ActionKind::Digg) {
        add("type", if on { "1" } else { "0" });
    }
    if matches!(kind, ActionKind::Collect) {
        add("secUid", sec_uid);
    }
    if matches!(kind, ActionKind::Comment) {
        add("text", text);
        add("text_extra", "[]");
    }
    add("tz_name", tz);
    add("user_is_login", "true");
    add("webcast_language", lang);
    p
}

fn comment_list_pairs(item_id: &str, cursor: &str) -> Vec<(String, String)> {
    vec![
        ("aid".into(), "1988".into()),
        ("aweme_id".into(), item_id.to_string()),
        ("count".into(), "20".into()),
        ("cursor".into(), cursor.to_string()),
    ]
}

fn value_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn value_u64(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn value_bool(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => s == "true" || s == "1",
        _ => false,
    }
}

fn parse_comment(value: &Value) -> Option<CommentItem> {
    let cid = value_text(value.get("cid"))?;
    let user = value.get("user");
    let field = |keys: &[&str]| keys.iter().find_map(|k| user.and_then(|u| u.get(*k)).and_then(Value::as_str));
    Some(CommentItem {
        cid,
        author: field(&["unique_id", "uniqueId"])
            .unwrap_or("")
            .trim_start_matches('@')
            .to_string(),
        nickname: field(&["nickname"]).unwrap_or("").to_string(),
        text: value.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
        likes: value_u64(value.get("digg_count")),
        created_at: value_u64(value.get("create_time")),
    })
}

fn parse_comment_page(json: &Value) -> CommentPage {
    let comments = json
        .get("comments")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(parse_comment).collect())
        .unwrap_or_default();
    CommentPage {
        comments,
        cursor: value_text(json.get("cursor")).unwrap_or_default(),
        has_more: value_bool(json.get("has_more")),
        total: value_u64(json.get("total")),
    }
}

fn parse_comment_cid(json: &Value) -> Option<String> {
    value_text(json.pointer("/comment/cid")).or_else(|| value_text(json.get("cid")))
}

fn action_referer(item_id: &str, author: &str) -> String {
    let author = author.trim().trim_start_matches('@');
    if author.is_empty() {
        format!("{ORIGIN}/foryou")
    } else {
        format!("{ORIGIN}/@{author}/video/{item_id}")
    }
}

/// Bootstraps a saved session and confirms TikTok still accepts it. Err carries `SessionExpired`
/// when the account check reports an expired session, and a plain error when logged out.
async fn logged_in_session() -> Result<(Session, u64)> {
    let epoch = crate::auth::logout_epoch();
    let mut session = bootstrap().await?;
    if !session.logged_in {
        anyhow::bail!("log in with QR first: no saved session");
    }
    match crate::auth::check_account(&session.client, &mut session.cookies).await {
        Ok(_) => Ok((session, epoch)),
        Err(crate::auth::AccountError::Expired(msg)) => Err(session_rejected(msg)),
        // A probe hiccup leaves the action request to decide.
        Err(crate::auth::AccountError::Other(_)) => Ok((session, epoch)),
    }
}

/// Headers for a signed web write: the normal API headers plus `tt-csrf-token` (from the page
/// context), `content-type: application/x-www-form-urlencoded` for the empty body, and the five
/// `tt-ticket-guard-*` fields signed for this path. `secsdk_csrf` adds `x-secsdk-csrf-token`.
fn write_headers(cookie: &str, csrf: &str, secsdk: Option<&str>, referer: &str, path: &str, guard: &TicketGuard) -> Vec<(String, String)> {
    let mut headers = api_headers(cookie, secsdk, referer);
    headers.push(("content-type".into(), "application/x-www-form-urlencoded".into()));
    headers.push(("tt-csrf-token".into(), csrf.to_string()));
    headers.extend(guard.headers(path, now_secs() as u64));
    headers
}

/// POST with the parameters in the signed query string and an empty form body, as the web
/// client does for actions.
async fn post_action(session: &mut Session, path: &str, pairs: Vec<(String, String)>, referer: &str, secsdk_csrf: bool) -> Result<Value> {
    let csrf = session
        .app
        .csrf_token
        .clone()
        .filter(|t| !t.is_empty())
        .context("TikTok page context carried no CSRF token")?;
    let ms_token = if session.logged_in {
        session.cookies.get("msToken").cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let (query, _) = signer::sign_request(&pairs, &signer::SignOptions::new(ms_token, UA));
    let url = format!("{ORIGIN}{path}?{query}");
    let cookie = cookie_header(&session.cookies);
    let guard = TicketGuard::generate();
    let headers = write_headers(&cookie, &csrf, secsdk_csrf.then_some(csrf.as_str()), referer, path, &guard);
    let resp = apply_headers(session.client.post(url), &headers)
        .body("")
        .send()
        .await
        .with_context(|| format!("POST {path}"))?;
    let status = resp.status().as_u16();
    absorb_set_cookies(resp.headers(), &mut session.cookies);
    let body = resp.text().await.unwrap_or_default();
    parse_api_reply(status, &body, session.logged_in)
}

fn block_on<F: std::future::Future>(fut: F) -> Result<F::Output> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    Ok(rt.block_on(fut))
}

async fn set_digg_async(item_id: &str, author: &str, on: bool) -> Result<()> {
    if item_id.trim().is_empty() {
        anyhow::bail!("item id is empty");
    }
    let (mut session, epoch) = logged_in_session().await?;
    let referer = action_referer(item_id, author);
    let pairs = action_params(&session, ActionKind::Digg, item_id, "", &referer, on, "");
    let result = post_action(&mut session, "/api/commit/item/digg/", pairs, &referer, true).await;
    let _ = crate::auth::persist_rotated_cookies(&session.cookies, epoch);
    let json = result?;
    check_digg_reply(&json, on)
}

async fn set_collect_async(item_id: &str, sec_uid: &str, author: &str, on: bool) -> Result<()> {
    if item_id.trim().is_empty() || sec_uid.trim().is_empty() {
        anyhow::bail!("item id or author secUid is empty");
    }
    let (mut session, epoch) = logged_in_session().await?;
    let referer = action_referer(item_id, author);
    let pairs = action_params(&session, ActionKind::Collect, item_id, sec_uid, &referer, on, "");
    let result = post_action(&mut session, "/api/item/collect/", pairs, &referer, true).await;
    let _ = crate::auth::persist_rotated_cookies(&session.cookies, epoch);
    result.map(|_| ())
}

async fn fetch_comments_async(item_id: &str, author: &str, cursor: &str) -> Result<CommentPage> {
    if item_id.trim().is_empty() {
        anyhow::bail!("item id is empty");
    }
    let epoch = crate::auth::logout_epoch();
    let mut session = bootstrap().await?;
    let ms_token = if session.logged_in {
        session.cookies.get("msToken").cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let pairs = comment_list_pairs(item_id, if cursor.trim().is_empty() { "0" } else { cursor });
    let (query, _) = signer::sign_request(&pairs, &signer::SignOptions::new(ms_token, UA));
    let url = format!("{ORIGIN}/api/comment/list/?{query}");
    let cookie = cookie_header(&session.cookies);
    let headers = api_headers(&cookie, session.app.csrf_token.as_deref(), &action_referer(item_id, author));
    let resp = apply_headers(session.client.get(url), &headers)
        .send()
        .await
        .context("GET /api/comment/list/")?;
    let status = resp.status().as_u16();
    absorb_set_cookies(resp.headers(), &mut session.cookies);
    let body = resp.text().await.unwrap_or_default();
    if session.logged_in {
        let _ = crate::auth::persist_rotated_cookies(&session.cookies, epoch);
    }
    let json = parse_api_reply(status, &body, session.logged_in)?;
    Ok(parse_comment_page(&json))
}

async fn publish_comment_async(item_id: &str, author: &str, text: &str) -> Result<String> {
    let text = text.trim();
    if item_id.trim().is_empty() {
        anyhow::bail!("item id is empty");
    }
    if text.is_empty() {
        anyhow::bail!("comment text is empty");
    }
    let (mut session, epoch) = logged_in_session().await?;
    let referer = action_referer(item_id, author);
    let pairs = action_params(&session, ActionKind::Comment, item_id, "", &referer, true, text);
    let result = post_action(&mut session, "/api/comment/publish/", pairs, &referer, true).await;
    let _ = crate::auth::persist_rotated_cookies(&session.cookies, epoch);
    let json = result?;
    parse_comment_cid(&json).context("TikTok accepted the comment but the reply carried no comment id")
}

/// Likes (`on = true`) or unlikes a video. Blocking; call from a worker thread.
pub fn set_digg(item_id: &str, author: &str, on: bool) -> Result<()> {
    block_on(set_digg_async(item_id, author, on))?
}

/// Saves (`on = true`) or removes a video from Favourites. Blocking; call from a worker thread.
pub fn set_collect(item_id: &str, sec_uid: &str, author: &str, on: bool) -> Result<()> {
    block_on(set_collect_async(item_id, sec_uid, author, on))?
}

/// Reads one page of top-level comments. Blocking; call from a worker thread.
pub fn fetch_comments(item_id: &str, author: &str, cursor: &str) -> Result<CommentPage> {
    block_on(fetch_comments_async(item_id, author, cursor))?
}

/// Posts a comment and returns its id. Blocking; call from a worker thread.
pub fn publish_comment(item_id: &str, author: &str, text: &str) -> Result<String> {
    block_on(publish_comment_async(item_id, author, text))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_session(logged_in: bool) -> Session {
        let mut cookies = HashMap::new();
        cookies.insert("msToken".to_string(), "tok".to_string());
        if logged_in {
            cookies.insert("sessionid".to_string(), "sid".to_string());
        }
        let mut app = AppContext::default();
        app.wid = Some("123".into());
        app.region = Some("GB".into());
        app.odin_id = Some("odin".into());
        Session {
            client: make_client().expect("client"),
            cookies,
            app,
            steps: Vec::new(),
            logged_in,
        }
    }

    fn value_of<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
        pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn first_pull_keeps_verified_logged_out_shape() {
        let session = test_session(false);
        let pairs = build_pairs(&session, 10, None);
        assert_eq!(value_of(&pairs, "pullType"), Some("1"));
        assert_eq!(value_of(&pairs, "itemID"), Some(""));
        assert_eq!(value_of(&pairs, "isNonPersonalized"), Some("true"));
        assert_eq!(value_of(&pairs, "fypFeederItemId"), None, "feeder id is only sent on load-more");
        assert_eq!(value_of(&pairs, "cursor"), None, "recommend never gets a cursor param");
        // Original capture order: itemID sits between is_page_visible and language.
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        let item_at = keys.iter().position(|k| *k == "itemID").unwrap();
        assert_eq!(keys[item_at - 1], "is_page_visible");
        assert_eq!(keys[item_at + 1], "language");
    }

    #[test]
    fn load_more_uses_pull_type_2_with_feeder_id() {
        let session = test_session(true);
        let pairs = build_pairs(&session, 20, Some("7718635397160455432"));
        assert_eq!(value_of(&pairs, "pullType"), Some("2"));
        assert_eq!(value_of(&pairs, "itemID"), Some("7718635397160455432"));
        assert_eq!(value_of(&pairs, "fypFeederItemId"), Some("7718635397160455432"));
        assert_eq!(value_of(&pairs, "isNonPersonalized"), Some("false"));
        assert_eq!(value_of(&pairs, "is_new_user"), Some("false"));
        assert_eq!(value_of(&pairs, "count"), Some("20"));
        // Sorted slot for fypFeederItemId matches URLSearchParams order.
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        let feeder_at = keys.iter().position(|k| *k == "fypFeederItemId").unwrap();
        assert_eq!(keys[feeder_at - 1], "from_page");
        assert_eq!(keys[feeder_at + 1], "history_len");
        // First pull when logged in also flips isNonPersonalized, with pullType=1.
        let first = build_pairs(&session, 20, None);
        assert_eq!(value_of(&first, "isNonPersonalized"), Some("false"));
        assert_eq!(value_of(&first, "pullType"), Some("1"));
    }

    #[test]
    fn action_pairs_match_the_web_client_parameter_names() {
        let mut session = test_session(true);
        session.app.region = Some("GB".into());
        session.app.wid = Some("wid-1".into());
        session.app.odin_id = Some("odin-1".into());
        session.app.web_id_created_time = Some("1700000000".into());
        let referer = "https://www.tiktok.com/@a/video/123";
        let like = action_params(&session, ActionKind::Digg, "123", "", referer, true, "");
        assert_eq!(value_of(&like, "aweme_id"), Some("123"));
        assert_eq!(value_of(&like, "type"), Some("1"));
        assert_eq!(value_of(&like, "aid"), Some("1988"));
        assert_eq!(value_of(&like, "device_id"), Some("wid-1"));
        assert_eq!(value_of(&like, "odinId"), Some("odin-1"));
        assert_eq!(value_of(&like, "WebIdLastTime"), Some("1700000000"));
        assert_eq!(value_of(&like, "region"), Some("GB"));
        assert_eq!(value_of(&like, "tz_name"), Some("Europe/London"));
        assert_eq!(value_of(&like, "referer"), Some(referer));
        assert_eq!(value_of(&like, "from_page"), Some("video"));
        assert_eq!(value_of(&action_params(&session, ActionKind::Digg, "123", "", referer, false, ""), "type"), Some("0"));

        let save = action_params(&session, ActionKind::Collect, "123", "MS4wLjAB", referer, true, "");
        assert_eq!(value_of(&save, "itemId"), Some("123"));
        assert_eq!(value_of(&save, "secUid"), Some("MS4wLjAB"));
        assert_eq!(value_of(&save, "action"), Some("1"));
        assert_eq!(value_of(&save, "aweme_id"), None);
        assert_eq!(value_of(&action_params(&session, ActionKind::Collect, "123", "MS4wLjAB", referer, false, ""), "action"), Some("2"));

        let comment = action_params(&session, ActionKind::Comment, "123", "", referer, true, "hello");
        assert_eq!(value_of(&comment, "aweme_id"), Some("123"));
        assert_eq!(value_of(&comment, "text"), Some("hello"));
        assert_eq!(value_of(&comment, "text_extra"), Some("[]"));
        assert_eq!(value_of(&comment, "type"), None);

        let list = comment_list_pairs("123", "20");
        assert_eq!(value_of(&list, "aid"), Some("1988"));
        assert_eq!(value_of(&list, "aweme_id"), Some("123"));
        assert_eq!(value_of(&list, "count"), Some("20"));
        assert_eq!(value_of(&list, "cursor"), Some("20"));
    }

    #[test]
    fn comment_page_parses_items_cursor_and_total() {
        let json = serde_json::json!({
            "status_code": 0,
            "comments": [
                {"cid": "c1", "text": "nice", "digg_count": 4, "create_time": 1700000000,
                 "user": {"unique_id": "@alice", "nickname": "Alice"}},
                {"cid": "c2", "text": "second", "digg_count": "7",
                 "user": {"uniqueId": "bob", "nickname": "Bob"}}
            ],
            "cursor": 20,
            "has_more": 1,
            "total": 42
        });
        let page = parse_comment_page(&json);
        assert_eq!(page.comments.len(), 2);
        assert_eq!(page.comments[0].cid, "c1");
        assert_eq!(page.comments[0].author, "alice");
        assert_eq!(page.comments[0].nickname, "Alice");
        assert_eq!(page.comments[0].text, "nice");
        assert_eq!(page.comments[0].likes, 4);
        assert_eq!(page.comments[0].created_at, 1_700_000_000);
        assert_eq!(page.comments[1].author, "bob");
        assert_eq!(page.comments[1].likes, 7);
        assert_eq!(page.cursor, "20");
        assert!(page.has_more);
        assert_eq!(page.total, 42);
    }

    #[test]
    fn api_reply_separates_success_errors_and_expired_sessions() {
        assert!(parse_api_reply(200, r#"{"status_code":0}"#, true).is_ok());
        assert!(parse_api_reply(200, r#"{"status_code":10201,"status_msg":"bad"}"#, true)
            .unwrap_err()
            .to_string()
            .contains("10201"));
        assert!(parse_api_reply(200, "", true).unwrap_err().to_string().contains("empty body"));

        let expired = parse_api_reply(200, r#"{"status_code":8,"status_msg":"not login"}"#, true).unwrap_err();
        assert!(expired.downcast_ref::<SessionExpired>().is_some());
        assert!(parse_api_reply(403, "{}", true).unwrap_err().downcast_ref::<SessionExpired>().is_some());
        // Guest calls never raise SessionExpired.
        let guest = parse_api_reply(200, r#"{"status_code":8}"#, false).unwrap_err();
        assert!(guest.downcast_ref::<SessionExpired>().is_none());
    }


    #[test]
    fn ticket_guard_headers_carry_a_verifiable_ecdsa_signature() {
        use base64::Engine;
        use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};
        let guard = TicketGuard::generate();
        let headers = guard.headers("/api/commit/item/digg/", 1_797_000_000);
        let get = |k: &str| headers.iter().find(|(name, _)| name == k).map(|(_, v)| v.as_str());
        assert_eq!(get("tt-ticket-guard-web-version"), Some("1"));
        assert_eq!(get("tt-ticket-guard-version"), Some("2"));
        assert_eq!(get("tt-ticket-guard-iteration-version"), Some("0"));
        let public = base64::engine::general_purpose::STANDARD.decode(get("tt-ticket-guard-public-key").unwrap()).unwrap();
        assert_eq!(public.len(), 65);
        assert_eq!(public[0], 4);
        let data = serde_json::from_slice::<Value>(
            &base64::engine::general_purpose::STANDARD.decode(get("tt-ticket-guard-client-data").unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(data["ts_sign"], "");
        assert_eq!(data["req_content"], "ticket,path,timestamp");
        assert_eq!(data["timestamp"], 1_797_000_000u64);
        assert_eq!(data.as_object().unwrap().len(), 4);
        let sig = base64::engine::general_purpose::STANDARD.decode(data["req_sign"].as_str().unwrap()).unwrap();
        let key = VerifyingKey::from_sec1_bytes(&public).unwrap();
        let sig = Signature::from_der(&sig).unwrap();
        assert!(key.verify(b"ticket=&path=/api/commit/item/digg/&timestamp=1797000000", &sig).is_ok());
        assert!(key.verify(b"ticket=&path=/api/item/collect/&timestamp=1797000000", &sig).is_err());
    }

    #[test]
    fn digg_and_http_400_replies_are_classified() {
        // is_digg is the inverse of the resulting state.
        let saved_like = serde_json::json!({"is_digg": 0, "status_code": 0});
        let refused_like = serde_json::json!({"is_digg": 1, "status_code": 0});
        assert!(check_digg_reply(&saved_like, true).is_ok());
        assert!(check_digg_reply(&refused_like, true).unwrap_err().to_string().contains("is_digg 1"));
        assert!(check_digg_reply(&refused_like, false).is_ok());
        assert!(check_digg_reply(&saved_like, false).is_err());
        assert!(check_digg_reply(&serde_json::json!({"status_code": 0}), true).is_ok());
        let err = parse_api_reply(400, r#"{"statusCode":10201,"statusMsg":"Invalid parameters"}"#, true).unwrap_err();
        assert!(err.to_string().contains("10201"), "{err}");
        assert!(parse_api_reply(400, "bad request", true).unwrap_err().to_string().contains("HTTP 400"));
        assert!(parse_api_reply(400, r#"{"status_code":8}"#, true).unwrap_err().downcast_ref::<SessionExpired>().is_some());
    }

    #[test]
    fn comment_publish_reads_the_comment_id() {
        let json = serde_json::json!({"status_code": 0, "comment": {"cid": "7712345"}});
        assert_eq!(parse_comment_cid(&json).as_deref(), Some("7712345"));
        let numeric = serde_json::json!({"comment": {"cid": 7712345}});
        assert_eq!(parse_comment_cid(&numeric).as_deref(), Some("7712345"));
        assert_eq!(parse_comment_cid(&serde_json::json!({"status_code": 0})), None);
    }
}
