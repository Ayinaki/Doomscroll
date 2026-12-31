//! QR login, saved sessions and account info for the TikTok web client.
//!
//! QR flow (2026-12-20, see docs/login-notes.md sections A1-A4):
//! 1. `GET /login/qrcode` sets `tt_csrf_token` (HttpOnly) and `ttwid`.
//! 2. `POST /passport/web/get_qrcode/?next=https%3A%2F%2Fwww.tiktok.com&aid=1459` returns the QR
//!    PNG (base64 in `data.qrcode`), the poll `token`, `ttwid_migration_ticket` and `expire_time`.
//!    The QR lives 60 seconds (`expire_time - now`). Its payload is `data.qrcode_index_url`.
//! 3. `GET https://www.tiktok.com/passport/web/check_qrconnect/?next=...&token=<enc>&aid=1459`
//!    with cookies `tt_csrf_token`, `ttwid`, `msToken` and headers
//!    `x-tt-passport-ttwid-ticket` (migration ticket or `ttwid`) and `x-tt-passport-csrf-token`.
//!    `data.status` is `new` (waiting), `scanned`, `confirmed` or `expired`.
//!    `error_code: 7` ("Maximum number of attempts reached") is a per-IP throttle, not an
//!    expired QR: it is surfaced as a throttled `QrStatus::Error` and the QR is kept.
//! 4. On `confirmed` the session arrives as `Set-Cookie` headers; `sessionid` must be present.

use crate::{ORIGIN, UA, absorb_set_cookies, cookie_header, cookie_names, make_client, now_secs, parse_default_scope};
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use wreq::Client;

/// TikTok rejected the saved session (error code 13 or HTTP 401/403 on an authenticated call).
/// The session file is kept; the user logs in again with QR.
#[derive(Debug)]
pub struct SessionExpired(pub String);

impl fmt::Display for SessionExpired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SessionExpired {}

/// Bumped by `logout()`. A refill worker that captured an older epoch must not write the
/// session file back after the user logged out.
static LOGOUT_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn logout_epoch() -> u64 {
    LOGOUT_EPOCH.load(Ordering::SeqCst)
}

const LOGIN_PAGE_URL: &str = "https://www.tiktok.com/login/qrcode";
const GET_QRCODE_URL: &str = "https://www.tiktok.com/passport/web/get_qrcode/?next=https%3A%2F%2Fwww.tiktok.com&aid=1459";
const ACCOUNT_INFO_URL: &str = "https://www.tiktok.com/passport/web/account/info/?aid=1988&app_language=en&app_name=tiktok_web";
/// Regional login hosts, as listed in the login page's `ttpConfig.syncSeverList`. Only the region
/// holding the account learns about the scan, so all are asked until one reports it.
const POLL_HOSTS: [&str; 3] = ["web-sg.tiktok.com", "login-us.www.tiktok.com", "login-eu.www.tiktok.com"];
const LOGIN_AID: &str = "1459";

// ---- session persistence ----

/// A logged-in TikTok session loaded from disk.
///
/// `Debug` and `Display` never print cookie values.
#[derive(Clone)]
pub struct SavedSession {
    pub username: String,
    pub nickname: String,
    pub(crate) user_id: String,
    pub(crate) cookies: HashMap<String, String>,
    pub(crate) saved_at: u64,
}

impl SavedSession {
    pub(crate) fn cookies_snapshot(&self) -> HashMap<String, String> {
        self.cookies.clone()
    }
}

impl fmt::Debug for SavedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedSession")
            .field("username", &self.username)
            .field("nickname", &self.nickname)
            .field("user_id", &self.user_id)
            .field("saved_at", &self.saved_at)
            .field("cookies", &format_args!("<redacted: {} cookies [{}]>", self.cookies.len(), cookie_names(&self.cookies).join(", ")))
            .finish()
    }
}

impl fmt::Display for SavedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{} ({})", self.username, self.nickname)
    }
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A cookie jar is usable as a login when it carries a non-empty `sessionid`.
fn has_session_cookie(cookies: &HashMap<String, String>) -> bool {
    cookies.get("sessionid").is_some_and(|v| !v.trim().is_empty())
}

/// `%APPDATA%\Doomscroll\session.json` on Windows; falls back to the temp dir when APPDATA is unset.
pub fn session_file_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Doomscroll").join("session.json")
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {
    // The file lives under the user's own profile directory, which is user-private.
}

fn save_session_to(path: &Path, session: &SavedSession) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let cookies: serde_json::Map<String, Value> = session
        .cookies
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    let doc = json!({
        "username": session.username,
        "nickname": session.nickname,
        "user_id": session.user_id,
        "saved_at": session.saved_at,
        "cookies": cookies,
    });
    let bytes = serde_json::to_vec_pretty(&doc)?;
    // Unique temp name so two writers (QR confirm, refill cookie rotation) cannot interleave.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytes).with_context(|| format!("writing {}", tmp.display()))?;
    restrict_permissions(&tmp);
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!("replacing {}: {err}", path.display()));
    }
    restrict_permissions(path);
    Ok(())
}

fn parse_session_json(raw: &str) -> Option<SavedSession> {
    let doc: Value = serde_json::from_str(raw).ok()?;
    let mut cookies = HashMap::new();
    for (name, value) in doc.get("cookies")?.as_object()? {
        if let Some(text) = value.as_str().filter(|s| !s.is_empty()) {
            cookies.insert(name.clone(), text.to_string());
        }
    }
    if !has_session_cookie(&cookies) {
        return None;
    }
    let text = |key: &str| doc.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    Some(SavedSession {
        username: text("username"),
        nickname: text("nickname"),
        user_id: text("user_id"),
        cookies,
        saved_at: doc.get("saved_at").and_then(Value::as_u64).unwrap_or(0),
    })
}

fn load_session_from(path: &Path) -> Option<SavedSession> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse_session_json(&raw)
}

fn delete_session_at(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow!("removing {}: {e}", path.display())),
    }
}

/// Writes the current cookie jar back into the saved session file after TikTok rotated `msToken`
/// on a feed response. Does nothing when there is no saved session, it belongs to another login,
/// or `logout()` ran since `epoch` was captured (so an in-flight refill cannot resurrect the file).
pub(crate) fn persist_rotated_cookies(cookies: &HashMap<String, String>, epoch: u64) -> Result<()> {
    let path = session_file_path();
    if logout_epoch() != epoch {
        return Ok(());
    }
    let Some(mut saved) = load_session_from(&path) else {
        return Ok(());
    };
    if saved.cookies.get("sessionid") != cookies.get("sessionid") {
        return Ok(());
    }
    if logout_epoch() != epoch {
        return Ok(());
    }
    saved.cookies = cookies.clone();
    save_session_to(&path, &saved)
}

/// None when the file is missing, unreadable, corrupt, or lacks session cookies. Never panics.
pub fn load_saved_session() -> Option<SavedSession> {
    load_session_from(&session_file_path())
}

/// True when a usable saved session exists.
pub fn has_saved_session() -> bool {
    load_saved_session().is_some()
}

/// Deletes the saved session file (logout). Ok if it was already gone. Also stops any in-flight
/// feed worker from writing rotated cookies back into the file.
pub fn logout() -> Result<()> {
    LOGOUT_EPOCH.fetch_add(1, Ordering::SeqCst);
    delete_session_at(&session_file_path())
}

// ---- account ----

#[derive(Clone, Debug, Default)]
pub struct AccountInfo {
    pub username: String,
    pub nickname: String,
    pub user_id: String,
}

impl AccountInfo {
    fn is_empty(&self) -> bool {
        self.username.is_empty() && self.nickname.is_empty() && self.user_id.is_empty()
    }

    fn is_named(&self) -> bool {
        !self.username.is_empty() || !self.nickname.is_empty()
    }
}

fn html_headers(cookie: &str) -> Vec<(String, String)> {
    let mut headers = vec![
        ("User-Agent".to_string(), UA.to_string()),
        (
            "Accept".to_string(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
        ),
        ("Accept-Language".to_string(), "en-US,en;q=0.9".to_string()),
        ("Referer".to_string(), format!("{ORIGIN}/")),
    ];
    if !cookie.is_empty() {
        headers.push(("Cookie".to_string(), cookie.to_string()));
    }
    headers
}

/// Success shape: `data.username` (handle), `data.screen_name` (display name), `data.user_id_str`.
fn parse_account_json(json: &Value) -> Option<AccountInfo> {
    let data = json.get("data").filter(|d| d.is_object())?;
    let info = AccountInfo {
        username: non_empty(data.get("username"))
            .or_else(|| non_empty(data.get("unique_id")))
            .or_else(|| non_empty(data.get("uniqueId")))
            .unwrap_or_default(),
        nickname: non_empty(data.get("screen_name"))
            .or_else(|| non_empty(data.get("nickname")))
            .unwrap_or_default(),
        user_id: non_empty(data.get("user_id_str"))
            .or_else(|| non_empty(data.get("user_id")))
            .or_else(|| non_empty(data.get("uid")))
            .or_else(|| non_empty(data.get("id")))
            .unwrap_or_default(),
    };
    (!info.is_empty()).then_some(info)
}

/// Reads `webapp.user-detail` from the SSR scope of a logged-in page.
fn parse_user_detail(scope: &Value) -> Option<AccountInfo> {
    let detail = scope.get("webapp.user-detail").filter(|d| d.is_object())?;
    let user = detail.pointer("/userInfo/user").filter(|u| u.is_object()).unwrap_or(detail);
    let info = AccountInfo {
        username: non_empty(user.get("uniqueId"))
            .or_else(|| non_empty(user.get("unique_id")))
            .or_else(|| non_empty(detail.get("uniqueId")))
            .unwrap_or_default(),
        nickname: non_empty(user.get("nickname"))
            .or_else(|| non_empty(detail.get("nickname")))
            .unwrap_or_default(),
        user_id: non_empty(detail.get("userId"))
            .or_else(|| non_empty(user.get("id")))
            .unwrap_or_default(),
    };
    info.is_named().then_some(info)
}

/// Why a session check failed. `Expired` means TikTok itself rejected the session (error code 13
/// or a related auth error); `Other` covers network failures and unexpected replies.
pub(crate) enum AccountError {
    Expired(String),
    Other(String),
}

fn classify_api_error(json: &Value, status: u16) -> AccountError {
    if json.get("message").and_then(Value::as_str) == Some("success") {
        return AccountError::Other("account info response had no profile fields".into());
    }
    let data = &json["data"];
    let description = data
        .get("description")
        .and_then(Value::as_str)
        .or_else(|| json.get("status_msg").and_then(Value::as_str))
        .unwrap_or("request rejected");
    let code = data.get("error_code").and_then(Value::as_i64).unwrap_or(0);
    let name = data.get("name").and_then(Value::as_str).unwrap_or("");
    let expired = code == 13 || name.contains("expired") || description.to_ascii_lowercase().contains("expired");
    let text = format!("{description} (error_code {code})");
    if expired {
        AccountError::Expired(text)
    } else if code == 0 && !(200..300).contains(&status) {
        AccountError::Other(format!("HTTP {status}: {text}"))
    } else {
        AccountError::Other(text)
    }
}

/// Calls `/passport/web/account/info/` and classifies the reply. Absorbs Set-Cookie into `jar`.
pub(crate) async fn check_account(client: &Client, jar: &mut HashMap<String, String>) -> std::result::Result<AccountInfo, AccountError> {
    let headers = vec![
        ("User-Agent".to_string(), UA.to_string()),
        ("Accept".to_string(), "application/json, text/plain, */*".to_string()),
        ("Accept-Language".to_string(), "en-US,en;q=0.9".to_string()),
        ("Referer".to_string(), format!("{ORIGIN}/foryou")),
        ("Cookie".to_string(), cookie_header(jar)),
    ];
    let resp = match crate::apply_headers(client.get(ACCOUNT_INFO_URL), &headers).send().await {
        Ok(resp) => resp,
        Err(e) => return Err(AccountError::Other(format!("account info request failed: {e}"))),
    };
    let status = resp.status().as_u16();
    absorb_set_cookies(resp.headers(), jar);
    let body = resp.text().await.unwrap_or_default();
    if status == 401 || status == 403 {
        return Err(AccountError::Expired(format!("HTTP {status} from account info")));
    }
    match serde_json::from_str::<Value>(&body) {
        Ok(json) => {
            if json.get("message").and_then(Value::as_str) == Some("success") {
                if let Some(info) = parse_account_json(&json) {
                    return Ok(info);
                }
            }
            Err(classify_api_error(&json, status))
        }
        Err(_) => Err(AccountError::Other(format!("account info returned non-JSON (HTTP {status})"))),
    }
}

async fn account_info_async(cookies: &HashMap<String, String>) -> Result<AccountInfo> {
    let client = make_client()?;
    let mut jar = cookies.clone();
    let api_error = match check_account(&client, &mut jar).await {
        Ok(info) => return Ok(info),
        Err(e) => match e {
            AccountError::Expired(m) => return Err(anyhow!("saved session expired: {m}; log in again with QR login")),
            AccountError::Other(m) => m,
        },
    };

    // Fallback: logged-in SSR pages carry webapp.user-detail.
    for path in ["/foryou", "/explore"] {
        let headers = html_headers(&cookie_header(&jar));
        let Ok(resp) = crate::apply_headers(client.get(format!("{ORIGIN}{path}")), &headers).send().await else {
            continue;
        };
        absorb_set_cookies(resp.headers(), &mut jar);
        let html = resp.text().await.unwrap_or_default();
        if let Some(info) = parse_default_scope(&html).as_ref().and_then(parse_user_detail) {
            return Ok(info);
        }
    }

    Err(anyhow!("could not fetch account info for the saved session: {api_error}"))
}

/// Blocking. Fetches the logged-in account for the saved session. Err when not logged in or expired.
pub fn account_info() -> Result<AccountInfo> {
    let saved = load_saved_session().ok_or_else(|| anyhow!("not logged in: no saved session"))?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(account_info_async(&saved.cookies))
}

// ---- QR login ----

pub struct QrCode {
    /// Raw PNG bytes decoded from the base64 in TikTok's `get_qrcode` response.
    pub png: Vec<u8>,
    pub expires_in_secs: u64,
}

#[derive(Clone, Debug)]
pub enum QrStatus {
    Waiting,
    Scanned,
    /// The scan and confirm succeeded, but TikTok wants a second-factor code (error_code 2135)
    /// before the session is handed out. Call `send_two_factor_code`, show the prompt, then
    /// `verify_two_factor_code` and poll again.
    TwoFactorRequired,
    Confirmed(AccountInfo),
    Expired,
    Error(String),
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

/// Standard base64 decoder. Whitespace is skipped; `=` ends the stream.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        if byte.is_ascii_whitespace() {
            continue;
        }
        let value = base64_value(byte)? as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// Decodes a QR image from raw base64 or from a `data:image/...;base64,` URL.
fn decode_qr_image(text: &str) -> Result<Vec<u8>> {
    let trimmed = text.trim();
    let payload = match trimmed.find("base64,") {
        Some(at) => &trimmed[at + "base64,".len()..],
        None => trimmed,
    };
    let bytes = base64_decode(payload).context("qrcode is not valid base64")?;
    if bytes.is_empty() {
        return Err(anyhow!("qrcode image is empty"));
    }
    Ok(bytes)
}

/// Poll query: `next`, `token`, `aid=1459`, signed with the same signer the feed uses.
/// msToken stays empty; the signature tail still covers it. After 2FA the verified
/// `passport_ticket` goes along: without it TikTok answers `expired`.
fn poll_query(token: &str, passport_ticket: Option<&str>) -> String {
    let mut pairs: Vec<(String, String)> = [
        ("next", "https://www.tiktok.com".to_string()),
        ("token", token.to_string()),
        ("aid", LOGIN_AID.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    if let Some(ticket) = passport_ticket {
        pairs.push(("passport_ticket".to_string(), ticket.to_string()));
    }
    let (query, _params) = crate::signer::sign_request(&pairs, &crate::signer::SignOptions::new("", UA));
    query
}

/// How much a region's answer says about this login; lower wins. A region without the account
/// may report `expired` or an error while another one is still waiting for the scan.
fn poll_rank(json: &Value) -> u8 {
    let data = &json["data"];
    if json.get("message").and_then(Value::as_str) != Some("success") {
        return if data.get("error_code").and_then(Value::as_i64) == Some(2135) { 1 } else { 4 };
    }
    match data.get("status").and_then(Value::as_str) {
        Some("confirmed") => 0,
        Some("scanned") => 2,
        Some("new") => 3,
        _ => 5,
    }
}

/// `redirect_url` of a confirmed poll, limited to HTTPS TikTok hosts since cookies are sent there.
fn tiktok_redirect(url: &str) -> Option<wreq::Url> {
    let url = wreq::Url::parse(url).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https" && (host == "tiktok.com" || host.ends_with(".tiktok.com"))).then_some(url)
}

/// Interprets a `check_qrconnect` JSON body. Kept separate from the network code so the
/// status mapping and throttle handling can be unit tested.
fn classify_poll_json(json: &Value, status: u16) -> PollOutcome {
    let data = &json["data"];
    if json.get("message").and_then(Value::as_str) != Some("success") {
        let code = data.get("error_code").and_then(Value::as_i64).unwrap_or(0);
        let description = data
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("poll rejected");
        return PollOutcome::Error(match code {
            7 => format!(
                "throttled: TikTok rate-limited QR polling ({description}, error_code 7); wait about 60 seconds and poll again with the same QR"
            ),
            2135 => return PollOutcome::TwoFactor,
            _ => format!("QR poll error {code}: {description} (HTTP {status})"),
        });
    }
    match data.get("status").and_then(Value::as_str).unwrap_or("") {
        "new" => PollOutcome::Status(QrStatus::Waiting),
        "scanned" => PollOutcome::Status(QrStatus::Scanned),
        "expired" => PollOutcome::Status(QrStatus::Expired),
        "confirmed" => PollOutcome::Confirmed,
        other => PollOutcome::Error(format!("unknown QR status {other:?} (HTTP {status})")),
    }
}

enum PollOutcome {
    Status(QrStatus),
    TwoFactor,
    Confirmed,
    Error(String),
}

/// Verification ticket and factor details from the `x-tt-verify-idv-decision-conf` response
/// header (a JSON object) sent alongside error_code 2135. The web IDV SDK reads the same header:
/// `passport_ticket`, the `extra` factor list (`pseudo_id`, `type`, `is_default`), and the API
/// origin from the `url` query's `api_domain` (falling back to the page origin).
#[derive(Debug, Clone, PartialEq)]
struct TwoFactorConf {
    ticket: String,
    pseudo_id: String,
    challenge_type: i64,
    api_origin: String,
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Pulls a query parameter out of a URL or URL-encoded query string.
fn query_value(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or(url);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                let decoded = percent_decode(v);
                if !decoded.is_empty() {
                    return Some(decoded);
                }
            }
        }
    }
    None
}

fn parse_two_factor_conf(header: &str) -> Option<TwoFactorConf> {
    let json: Value = serde_json::from_str(header).ok()?;
    let ticket = json
        .get("passport_ticket")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let factors = json.get("extra").and_then(Value::as_array);
    let factor = factors.and_then(|list| {
        // OK: the decision header often lists every factor with is_default=false, in which case
        // the email code factor (type 2) is the one this UI can satisfy.
        list.iter()
            .find(|f| f.get("is_default").and_then(Value::as_bool) == Some(true))
            .or_else(|| list.iter().find(|f| f.get("type").and_then(Value::as_i64) == Some(2)))
            .or_else(|| list.first())
    });
    let pseudo_id = factor
        .and_then(|f| f.get("pseudo_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("PID00000000000000000")
        .to_string();
    let challenge_type = factor
        .and_then(|f| f.get("type"))
        .and_then(|t| t.as_i64().or_else(|| t.as_str().and_then(|s| s.trim().parse().ok())))
        .unwrap_or(2);
    // The header's `url` is an in-app webview link (aweme://webview?...&url=<encoded>) whose
    // encoded target carries api_domain=<host>. Unwrap one level to reach it.
    let api_domain = json
        .get("url")
        .and_then(Value::as_str)
        .and_then(|u| {
            query_value(u, "api_domain").or_else(|| query_value(u, "url").and_then(|inner| query_value(&inner, "api_domain")))
        })
        .or_else(|| json.get("api_domain").and_then(Value::as_str).map(str::to_string))
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    let api_origin = match api_domain {
        Some(domain) if domain.starts_with("http://") || domain.starts_with("https://") => domain,
        Some(domain) => format!("https://{domain}"),
        None => "https://www.tiktok.com".to_string(),
    };
    Some(TwoFactorConf {
        ticket,
        pseudo_id,
        challenge_type,
        api_origin,
    })
}

/// Verification code bytes XOR 0x05, lower-case hex, as the in-app IDV page encodes `code`
/// before sending it with mix_mode=1.
fn encode_two_factor_code(code: &str) -> String {
    let mut out = String::new();
    for b in code.bytes() {
        out.push_str(&format!("{:x}", b ^ 0x05));
    }
    out
}

fn authenticate_url(origin: &str, query: &str) -> String {
    format!("{origin}/passport/aaas/authenticate/?{query}")
}

fn two_factor_url(conf: &TwoFactorConf, query: &str) -> String {
    authenticate_url(&conf.api_origin, query)
}

/// Query string and JSON body for `/passport/aaas/authenticate/`. The in-app IDV page sends the
/// same field set in both the query and the body; TikTok answers error_code 4 ("Incorrect
/// parameters") when these fields are only in the body. `code = None` asks TikTok to send the
/// code (action=3); `code = Some(..)` submits the typed code (action=4, XOR-encoded).
fn two_factor_request(conf: &TwoFactorConf, code: Option<&str>) -> (String, String) {
    let action = if code.is_some() { 4 } else { 3 };
    let mix_mode = if code.is_some() { 1 } else { 0 };
    let encoded_code = code.map(encode_two_factor_code);
    // The in-app IDV page goes through the native bridge with `needCommonParams: true`, which
    // adds `aid` (among other device params) to the query. Without `aid` TikTok answers
    // error_code 4 ("Incorrect parameters") even when the body is correct; with it, a bad or
    // expired ticket gets ticket-level errors (1066/2136) instead.
    let mut pairs = vec![
        ("aid".to_string(), LOGIN_AID.to_string()),
        ("passport_ticket".to_string(), conf.ticket.clone()),
        ("pseudo_id".to_string(), conf.pseudo_id.clone()),
        ("challenge_type".to_string(), conf.challenge_type.to_string()),
        ("action".to_string(), action.to_string()),
    ];
    if let Some(code) = &encoded_code {
        pairs.push(("code".to_string(), code.clone()));
    }
    pairs.push(("skip_handler".to_string(), "error_handler".to_string()));
    pairs.push(("mix_mode".to_string(), mix_mode.to_string()));
    pairs.push(("fixed_mix_mode".to_string(), mix_mode.to_string()));
    let query = crate::signer::encode_query(&pairs);

    let mut body = json!({
        "passport_ticket": conf.ticket,
        "pseudo_id": conf.pseudo_id,
        "challenge_type": conf.challenge_type,
        "action": action,
        "skip_handler": "error_handler",
        "mix_mode": mix_mode,
        "fixed_mix_mode": mix_mode,
    });
    if let Some(code) = encoded_code {
        body["code"] = Value::String(code);
    }
    (query, body.to_string())
}

/// Debug builds save the 2135 decision header (ticket redacted) so a failed live 2FA can be
/// diagnosed without a console.
fn dump_two_factor_conf_debug(header: &str) {
    #[cfg(debug_assertions)]
    {
        let line = match serde_json::from_str::<Value>(header) {
            Ok(mut v) => {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("passport_ticket".into(), Value::String("<redacted>".into()));
                }
                v.to_string()
            }
            Err(_) => "<unparseable x-tt-verify-idv-decision-conf header>".to_string(),
        };
        let _ = std::fs::write(std::env::temp_dir().join("doomscroll-2fa-conf.log"), line);
    }
    #[cfg(not(debug_assertions))]
    let _ = header;
}

/// Debug builds leave the 2FA authenticate request/response trace in the temp folder so a
/// failed live login can be diagnosed without a console.
fn dump_two_factor_debug(lines: &[String]) {
    #[cfg(debug_assertions)]
    {
        let path = std::env::temp_dir().join("doomscroll-2fa-debug.log");
        let _ = std::fs::write(path, lines.join("\n"));
    }
    #[cfg(not(debug_assertions))]
    let _ = lines;
}

fn classify_authenticate_json(json: &Value) -> std::result::Result<(), String> {
    if json.get("message").and_then(Value::as_str) == Some("success") {
        return Ok(());
    }
    let data = &json["data"];
    let description = data
        .get("description")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("TikTok rejected the verification code");
    let code = data.get("error_code").and_then(Value::as_i64).unwrap_or(0);
    Err(format!("{description} (error_code {code})"))
}

struct PollReply {
    host: &'static str,
    status: u16,
    headers: wreq::header::HeaderMap,
    json: Value,
}

/// One `check_qrconnect` call. A failed connection is tried once more, since the region holding
/// the login has no substitute.
async fn poll_host(
    client: &Client,
    host: &'static str,
    query: &str,
    headers: &[(String, String)],
) -> std::result::Result<PollReply, String> {
    let url = format!("https://{host}/passport/web/check_qrconnect/?{query}");
    let mut sent = crate::apply_headers(client.get(url.as_str()), headers).send().await;
    if sent.is_err() {
        sent = crate::apply_headers(client.get(url.as_str()), headers).send().await;
    }
    let resp = sent.map_err(|e| format!("{host}: {}", e.without_url()))?;
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp.text().await.unwrap_or_default();
    let json = serde_json::from_str(&body).map_err(|_| {
        format!("{host}: non-JSON poll response (HTTP {status}): {}", body.chars().take(120).collect::<String>())
    })?;
    Ok(PollReply { host, status, headers, json })
}

pub struct QrLogin {
    qr: QrCode,
    token: String,
    /// `ttwid_migration_ticket` from `get_qrcode`, sent as `x-tt-passport-ttwid-ticket`.
    ttwid_ticket: String,
    /// Cookies collected during the login flow (ttwid, tt_csrf_token, msToken, ...).
    cookies: HashMap<String, String>,
    expires_at: u64,
    /// The region that reported the scan. Later polls, and the one after 2FA, go only there.
    host: Option<&'static str>,
    /// Verification ticket and factor details from error_code 2135, needed by the 2FA calls.
    two_factor: Option<TwoFactorConf>,
    /// TikTok accepted the 2FA code; polls now carry the ticket.
    two_factor_verified: bool,
}

impl fmt::Debug for QrLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrLogin")
            .field("png_bytes", &self.qr.png.len())
            .field("expires_in_secs", &self.qr.expires_in_secs)
            .field("cookies", &format_args!("<redacted: {} cookies [{}]>", self.cookies.len(), cookie_names(&self.cookies).join(", ")))
            .finish()
    }
}

impl QrLogin {
    /// Blocking. Requests a fresh QR code from TikTok and keeps the state polling needs.
    pub fn start() -> Result<QrLogin> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(Self::start_async())
    }

    async fn start_async() -> Result<QrLogin> {
        let client = make_client()?;
        let mut cookies = HashMap::new();

        // 1. Login page: sets ttwid and tt_csrf_token (HttpOnly).
        let resp = crate::apply_headers(client.get(LOGIN_PAGE_URL), &html_headers(""))
            .send()
            .await
            .context("GET /login/qrcode")?;
        absorb_set_cookies(resp.headers(), &mut cookies);
        let _ = resp.text().await;

        // 2. QR code. `next` is percent-encoded, matching the current login page bundle.
        let qr_headers = vec![
            ("User-Agent".to_string(), UA.to_string()),
            ("Accept".to_string(), "application/json, text/javascript".to_string()),
            ("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string()),
            ("Referer".to_string(), LOGIN_PAGE_URL.to_string()),
            ("Origin".to_string(), ORIGIN.to_string()),
            ("Cookie".to_string(), cookie_header(&cookies)),
        ];
        let resp = crate::apply_headers(client.post(GET_QRCODE_URL), &qr_headers)
            .send()
            .await
            .context("POST /passport/web/get_qrcode/")?;
        let status = resp.status().as_u16();
        absorb_set_cookies(resp.headers(), &mut cookies);
        let body = resp.text().await.unwrap_or_default();
        let json: Value = serde_json::from_str(&body)
            .with_context(|| format!("get_qrcode returned non-JSON (HTTP {status}): {}", body.chars().take(160).collect::<String>()))?;
        let data = &json["data"];
        let qr_text = data
            .get("qrcode")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("get_qrcode response has no qrcode")?;
        let token = data
            .get("token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("get_qrcode response has no token")?
            .to_string();
        let ttwid_ticket = data
            .get("ttwid_migration_ticket")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| cookies.get("ttwid").cloned())
            .unwrap_or_default();
        let png = decode_qr_image(qr_text)?;

        let now = now_secs() as u64;
        let expire_time = data.get("expire_time").and_then(Value::as_u64).unwrap_or(0);
        // The QR lives 60 seconds; fall back to 60 when expire_time is missing.
        let expires_in_secs = if expire_time > now {
            expire_time - now
        } else if expire_time > 0 {
            1
        } else {
            60
        };

        Ok(QrLogin {
            qr: QrCode { png, expires_in_secs },
            token,
            ttwid_ticket,
            cookies,
            expires_at: now + expires_in_secs,
            host: None,
            two_factor: None,
            two_factor_verified: false,
        })
    }

    /// The PNG to display (decode in the UI).
    pub fn qr(&self) -> &QrCode {
        &self.qr
    }

    /// Blocking, one poll step. On `Confirmed` the session has been saved to `session_file_path()`.
    ///
    /// `QrStatus::Error` covers network failures and TikTok's poll throttle (`error_code: 7`,
    /// the message starts with `throttled:`). A throttled or failed poll does not expire the QR:
    /// wait (about 60 seconds when throttled) and poll again with the same `QrLogin`.
    pub fn poll(&mut self) -> QrStatus {
        let never = AtomicBool::new(false);
        self.poll_cancellable(&never)
    }

    /// Like `poll`, but if `cancel` is set before the confirmed session is saved (or right after),
    /// no session is left on disk and `QrStatus::Error("login cancelled")` is returned. The UI
    /// worker passes its cancel flag here so a cancelled QR screen cannot log in on the next launch.
    pub fn poll_cancellable(&mut self, cancel: &AtomicBool) -> QrStatus {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => return QrStatus::Error(format!("building runtime: {e}")),
        };
        rt.block_on(self.poll_async(cancel))
    }

    async fn poll_async(&mut self, cancel: &AtomicBool) -> QrStatus {
        if cancel.load(Ordering::SeqCst) {
            return QrStatus::Error("login cancelled".into());
        }
        // Once 2FA is pending the 60-second QR clock no longer applies; let TikTok decide
        // whether the scan is still valid after the code is entered.
        if self.two_factor.is_none() && now_secs() as u64 >= self.expires_at {
            return QrStatus::Expired;
        }
        let client = match make_client() {
            Ok(client) => client,
            Err(e) => return QrStatus::Error(format!("{e:#}")),
        };
        let ticket = self.two_factor.as_ref().filter(|_| self.two_factor_verified).map(|conf| conf.ticket.clone());
        let query = poll_query(&self.token, ticket.as_deref());
        let mut headers = vec![
            ("User-Agent".to_string(), UA.to_string()),
            ("Accept".to_string(), "application/json, text/javascript".to_string()),
            ("Referer".to_string(), LOGIN_PAGE_URL.to_string()),
            ("Cookie".to_string(), cookie_header(&self.cookies)),
            ("x-tt-passport-ttwid-ticket".to_string(), self.ttwid_ticket.clone()),
            ("x-tt-passport-csrf-token".to_string(), self.cookies.get("tt_csrf_token").cloned().unwrap_or_default()),
        ];
        // The web SDK repeats the poll with the ticket in this header as well as in the query.
        if let Some(ticket) = &ticket {
            headers.push(("x-tt-passport-ticket".to_string(), ticket.clone()));
        }

        let replies = match self.host {
            Some(host) => vec![poll_host(&client, host, &query, &headers).await],
            None => {
                let [a, b, c] = POLL_HOSTS.map(|host| poll_host(&client, host, &query, &headers));
                let (a, b, c) = tokio::join!(a, b, c);
                vec![a, b, c]
            }
        };
        let mut last_error = String::new();
        let mut best: Option<PollReply> = None;
        for reply in replies {
            match reply {
                Ok(reply) if best.as_ref().is_none_or(|b| poll_rank(&reply.json) < poll_rank(&b.json)) => best = Some(reply),
                Ok(_) => {}
                Err(e) => last_error = e,
            }
        }
        let Some(PollReply { host, status, headers, json }) = best else {
            return QrStatus::Error(format!("QR poll failed: {last_error}"));
        };
        if poll_rank(&json) <= 2 {
            self.host = Some(host);
        }
        absorb_set_cookies(&headers, &mut self.cookies);
        let verify_header = headers.get("x-tt-verify-idv-decision-conf").and_then(|v| v.to_str().ok());

        if let Some(ticket) = json["data"].get("ttwid_migration_ticket").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.ttwid_ticket = ticket.to_string();
        }
        match classify_poll_json(&json, status) {
            // Not `Expired` or another prompt: either would start over and spend one more of the
            // few codes TikTok sends before it locks the account out for a while.
            outcome @ (PollOutcome::Status(QrStatus::Expired) | PollOutcome::TwoFactor) if ticket.is_some() => {
                let answer = if matches!(outcome, PollOutcome::TwoFactor) { "error_code 2135" } else { "expired" };
                QrStatus::Error(format!(
                    "TikTok accepted the code but did not finish the login ({host}: {answer}). Wait a while before trying again; TikTok limits how many codes it sends"
                ))
            }
            PollOutcome::Status(status) => status,
            PollOutcome::Error(msg) => QrStatus::Error(msg),
            PollOutcome::TwoFactor => {
                if let Some(header) = verify_header {
                    dump_two_factor_conf_debug(header);
                }
                match verify_header.and_then(parse_two_factor_conf) {
                    Some(conf) => {
                        self.two_factor = Some(conf);
                        QrStatus::TwoFactorRequired
                    }
                    None => QrStatus::Error(
                        "two-factor authentication required (error_code 2135) but TikTok sent no verification ticket; finish verification in the TikTok app or scan again".into(),
                    ),
                }
            }
            PollOutcome::Confirmed => {
                if !has_session_cookie(&self.cookies) {
                    if let Some(url) = json["data"].get("redirect_url").and_then(Value::as_str).and_then(tiktok_redirect) {
                        self.follow_confirm_redirect(&client, url).await;
                    }
                }
                self.confirm(&client, cancel).await
            }
        }
    }

    /// Some confirmed polls set the session on `redirect_url` instead of on the poll response.
    /// Failures surface as the missing `sessionid` error in `confirm`.
    async fn follow_confirm_redirect(&mut self, client: &Client, mut url: wreq::Url) {
        for _ in 0..5 {
            let headers = html_headers(&cookie_header(&self.cookies));
            let Ok(resp) = crate::apply_headers(client.get(url.as_str()), &headers).send().await else {
                return;
            };
            absorb_set_cookies(resp.headers(), &mut self.cookies);
            let next = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .and_then(|location| url.join(location).ok())
                .and_then(|next| tiktok_redirect(next.as_str()));
            match next {
                Some(next) if !has_session_cookie(&self.cookies) => url = next,
                _ => return,
            }
        }
    }

    /// Blocking. Asks TikTok to send the 2FA verification code for the pending ticket.
    /// Call after `poll` returned `QrStatus::TwoFactorRequired`.
    pub fn send_two_factor_code(&mut self) -> Result<()> {
        self.authenticate_two_factor(None)
    }

    /// Blocking. Submits the code from the email or phone. On `Ok` poll again; the next polls
    /// finish the login once TikTok accepts the verification.
    pub fn verify_two_factor_code(&mut self, code: &str) -> Result<()> {
        let code = code.trim();
        if code.is_empty() {
            return Err(anyhow!("verification code is empty"));
        }
        self.authenticate_two_factor(Some(code))?;
        self.two_factor_verified = true;
        Ok(())
    }

    fn authenticate_two_factor(&mut self, code: Option<&str>) -> Result<()> {
        let conf = self
            .two_factor
            .clone()
            .context("no two-factor verification ticket; scan the QR code again")?;
        let (query, body) = two_factor_request(&conf, code);
        let url = two_factor_url(&conf, &query);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(self.authenticate_two_factor_async(url, query, body))
    }

    async fn authenticate_two_factor_async(&mut self, start_url: String, query: String, body: String) -> Result<()> {
        let client = make_client()?;
        // wreq does not follow redirects by default, and TikTok may answer the POST with a 307
        // to the region's login host. Follow 307/308 ourselves so the POST body, cookies, and
        // CSRF header are kept on the next hop (the HTTP client would drop Cookie across hosts).
        let mut url = start_url;
        let mut log: Vec<String> = Vec::new();
        for _ in 0..=4 {
            // The in-app IDV adapter reads `x-tt-passport-csrf-token` from the passport CSRF
            // cookie, falling back to an empty string, not from `tt_csrf_token`.
            let csrf = self
                .cookies
                .get("passport_csrf_token")
                .or_else(|| self.cookies.get("passport_csrf_token_default"))
                .cloned()
                .unwrap_or_default();
            log.push(format!(
                "REQ url={url} cookie_names=[{}] csrf_len={} body_len={}",
                cookie_names(&self.cookies).join(","),
                csrf.len(),
                body.len()
            ));
            let headers = vec![
                ("User-Agent".to_string(), UA.to_string()),
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Referer".to_string(), LOGIN_PAGE_URL.to_string()),
                ("Accept".to_string(), "application/json, text/javascript".to_string()),
                ("x-tt-passport-csrf-token".to_string(), csrf),
                ("Cookie".to_string(), cookie_header(&self.cookies)),
            ];
            let resp = crate::apply_headers(client.post(url.as_str()), &headers)
                .body(body.clone())
                .send()
                .await
                .with_context(|| format!("POST {url}"))?;
            let status = resp.status().as_u16();
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let set_names = absorb_set_cookies(resp.headers(), &mut self.cookies);
            let resp_url = resp.url().clone();
            let header_names = resp
                .headers()
                .keys()
                .map(|k| k.as_str().to_string())
                .collect::<Vec<_>>()
                .join(",");
            let text = resp.text().await.unwrap_or_default();
            log.push(format!(
                "RESP status={status} location={location:?} set_cookie_names=[{}] headers=[{header_names}] body={:?}",
                set_names.join(","),
                text.chars().take(240).collect::<String>()
            ));
            if matches!(status, 307 | 308) {
                let Some(location) = location else {
                    dump_two_factor_debug(&log);
                    return Err(anyhow!("authenticate redirected (HTTP {status}) without a Location header"));
                };
                let next = resp_url.join(&location).with_context(|| format!("resolving redirect Location {location:?}"))?;
                // The Location carries TikTok's region-routing envelope (rrb/rre/rrt/rrv) in the
                // query. Call the target host directly with the same auth query instead;
                // the regional host validates those query params (missing fields yield error_code 4).
                url = authenticate_url(&next.origin().ascii_serialization(), &query);
                continue;
            }
            dump_two_factor_debug(&log);
            let json: Value = serde_json::from_str(&text).with_context(|| {
                format!("authenticate returned non-JSON (HTTP {status}): {}", text.chars().take(160).collect::<String>())
            })?;
            return classify_authenticate_json(&json).map_err(|err| anyhow!("{err}"));
        }
        dump_two_factor_debug(&log);
        Err(anyhow!("authenticate redirected too many times"))
    }

    async fn confirm(&mut self, client: &Client, cancel: &AtomicBool) -> QrStatus {
        // The confirmed response (already absorbed into `self.cookies`) carries the session.
        if !has_session_cookie(&self.cookies) {
            return QrStatus::Error("login was confirmed but TikTok sent no sessionid cookie; start a new login".into());
        }
        if cancel.load(Ordering::SeqCst) {
            return QrStatus::Error("login cancelled".into());
        }
        // Pull the logged-in SSR cookies and profile before saving. Never fails the login.
        let (cookies, info) = finalize_login_async(client, self.cookies.clone()).await;
        let saved = SavedSession {
            username: info.username.clone(),
            nickname: info.nickname.clone(),
            user_id: info.user_id.clone(),
            cookies,
            saved_at: now_secs() as u64,
        };
        let path = session_file_path();
        if cancel.load(Ordering::SeqCst) {
            return QrStatus::Error("login cancelled".into());
        }
        if let Err(e) = save_session_to(&path, &saved) {
            return QrStatus::Error(format!("login confirmed but the session could not be saved: {e:#}"));
        }
        self.cookies = saved.cookies.clone();
        // Cancelled while the file was being written: remove it again so the next launch stays logged out.
        if cancel.load(Ordering::SeqCst) {
            let _ = delete_session_at(&path);
            return QrStatus::Error("login cancelled".into());
        }
        QrStatus::Confirmed(if info.is_empty() { AccountInfo::default() } else { info })
    }
}

/// Loads a logged-in SSR page with the fresh cookies, then asks the account endpoint for the
/// profile. Any failure falls back to the data collected so far; the caller still saves.
async fn finalize_login_async(client: &Client, mut jar: HashMap<String, String>) -> (HashMap<String, String>, AccountInfo) {
    let mut info: Option<AccountInfo> = None;
    for path in ["/foryou", "/explore"] {
        let headers = html_headers(&cookie_header(&jar));
        let Ok(resp) = crate::apply_headers(client.get(format!("{ORIGIN}{path}")), &headers).send().await else {
            continue;
        };
        absorb_set_cookies(resp.headers(), &mut jar);
        let html = resp.text().await.unwrap_or_default();
        if let Some(found) = parse_default_scope(&html).as_ref().and_then(parse_user_detail) {
            info = Some(found);
            break;
        }
    }
    if let Ok(api_info) = check_account(client, &mut jar).await {
        info = Some(api_info);
    }
    (jar, info.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_page_meta;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_session_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        std::env::temp_dir().join(format!("doomscroll-session-test-{}-{nanos}-{tag}.json", std::process::id()))
    }

    fn sample_session() -> SavedSession {
        let mut cookies = HashMap::new();
        cookies.insert("sessionid".to_string(), "secret-sessionid-value".to_string());
        cookies.insert("sessionid_ss".to_string(), "secret-sessionid-ss-value".to_string());
        cookies.insert("sid_tt".to_string(), "secret-sid-tt-value".to_string());
        cookies.insert("ttwid".to_string(), "1%7Csecret-ttwid-value".to_string());
        cookies.insert("msToken".to_string(), "secret-ms-token-value==".to_string());
        cookies.insert("tt_csrf_token".to_string(), "secret-csrf-value".to_string());
        SavedSession {
            username: "someuser".to_string(),
            nickname: "Some User".to_string(),
            user_id: "1234567890".to_string(),
            cookies,
            saved_at: 1_797_737_000,
        }
    }

    #[test]
    fn parse_feed_token_accepts_opaque_and_bare_ids() {
        assert_eq!(crate::parse_feed_token("pull2:7718635397160455432").as_deref(), Some("7718635397160455432"));
        assert_eq!(crate::parse_feed_token(" 7718635397160455432 ").as_deref(), Some("7718635397160455432"));
        assert_eq!(crate::parse_feed_token("pull2:"), None);
        assert_eq!(crate::parse_feed_token("   "), None);
        assert_eq!(crate::make_feed_token("123"), "pull2:123");
    }

    #[test]
    fn session_file_path_is_under_appdata_or_temp() {
        let path = session_file_path();
        assert!(path.ends_with(Path::new("Doomscroll").join("session.json")));
    }

    #[test]
    fn session_save_load_delete_roundtrip() {
        let path = temp_session_path("roundtrip");
        assert!(load_session_from(&path).is_none());
        let session = sample_session();
        save_session_to(&path, &session).expect("save");
        assert!(path.exists());

        let loaded = load_session_from(&path).expect("load");
        assert_eq!(loaded.username, "someuser");
        assert_eq!(loaded.nickname, "Some User");
        assert_eq!(loaded.user_id, "1234567890");
        assert_eq!(loaded.saved_at, 1_797_737_000);
        for (k, v) in &session.cookies {
            assert_eq!(loaded.cookies.get(k), Some(v), "cookie {k}");
        }

        delete_session_at(&path).expect("delete");
        assert!(!path.exists());
        delete_session_at(&path).expect("delete is idempotent");
        assert!(load_session_from(&path).is_none());
    }

    #[test]
    fn session_rejects_corrupt_or_anonymous_files() {
        let path = temp_session_path("corrupt");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(load_session_from(&path).is_none());
        // Valid JSON, cookies present, but no session cookie.
        std::fs::write(
            &path,
            r#"{"username":"x","nickname":"y","cookies":{"ttwid":"abc","msToken":"m"}}"#,
        )
        .unwrap();
        assert!(load_session_from(&path).is_none());
        // Missing cookies object.
        std::fs::write(&path, r#"{"username":"x","nickname":"y"}"#).unwrap();
        assert!(load_session_from(&path).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn session_debug_and_display_redact_cookie_values() {
        let session = sample_session();
        let debug = format!("{session:?}");
        let display = format!("{session}");
        for secret in session.cookies.values() {
            assert!(!debug.contains(secret.as_str()), "debug leaked a cookie value");
            assert!(!display.contains(secret.as_str()), "display leaked a cookie value");
        }
        assert!(debug.contains("someuser"));
        assert!(display.contains("@someuser"));
        assert!(!debug.contains("secret"));
    }

    #[test]
    fn base64_strips_data_url_prefix_and_decodes_png_magic() {
        let png_prefix = "iVBORw0KGgo="; // PNG signature 89 50 4E 47 0D 0A 1A 0A
        for input in [
            png_prefix.to_string(),
            format!("data:image/png;base64,{png_prefix}"),
            format!("data:image/png;base64,{png_prefix}\n"),
            format!("  {png_prefix}  "),
        ] {
            let bytes = decode_qr_image(&input).expect("decode");
            assert_eq!(&bytes[..4], b"\x89PNG");
        }
        assert!(decode_qr_image("").is_err());
        assert!(decode_qr_image("data:image/png;base64,").is_err());
        assert!(decode_qr_image("not base64 @@").is_err());
    }

    #[test]
    fn parse_page_meta_handles_has_more_and_anchor_variations() {
        // Logged-out shape: hasMore true, one item, no feeder id. Next anchor is the first item id.
        let meta = parse_page_meta(&json!({"hasMore": true, "itemList": [{"id": "7718635397160455432"}]}));
        assert!(meta.has_more);
        assert_eq!(meta.next_id.as_deref(), Some("7718635397160455432"));

        // A real cursor field is ignored on recommend; it is not a paging token.
        let meta = parse_page_meta(&json!({"hasMore": true, "cursor": "0", "itemList": [{"id": "42"}]}));
        assert_eq!(meta.next_id.as_deref(), Some("42"));

        // Top-level or extra.fypFeederItemId wins over the item list.
        let meta = parse_page_meta(&json!({"hasMore": true, "fypFeederItemId": "777", "itemList": [{"id": "42"}]}));
        assert_eq!(meta.next_id.as_deref(), Some("777"));
        let meta = parse_page_meta(&json!({"hasMore": true, "extra": {"fypFeederItemId": "888"}, "itemList": [{"id": "42"}]}));
        assert_eq!(meta.next_id.as_deref(), Some("888"));

        // Numeric ids become strings; blank ones are not usable.
        let meta = parse_page_meta(&json!({"hasMore": true, "itemList": [{"id": 42i64}]}));
        assert_eq!(meta.next_id.as_deref(), Some("42"));
        let meta = parse_page_meta(&json!({"hasMore": true, "fypFeederItemId": "  ", "itemList": [{"id": ""}]}));
        assert!(meta.has_more);
        assert_eq!(meta.next_id, None);

        // hasMore false, snake case, and absent fields.
        let meta = parse_page_meta(&json!({"hasMore": false, "itemList": [{"id": "42"}]}));
        assert!(!meta.has_more);
        let meta = parse_page_meta(&json!({"has_more": true, "itemList": [{"id": "abc"}]}));
        assert!(meta.has_more);
        assert_eq!(meta.next_id.as_deref(), Some("abc"));
        let meta = parse_page_meta(&json!({}));
        assert!(!meta.has_more);
        assert_eq!(meta.next_id, None);
    }

    #[test]
    fn classifies_poll_responses_and_treats_code_7_as_throttled() {
        let status_of = |json: Value| match classify_poll_json(&json, 200) {
            PollOutcome::Status(QrStatus::Waiting) => "waiting".to_string(),
            PollOutcome::Status(QrStatus::Scanned) => "scanned".to_string(),
            PollOutcome::Status(QrStatus::Expired) => "expired".to_string(),
            PollOutcome::Status(other) => format!("{other:?}"),
            PollOutcome::Confirmed => "confirmed".to_string(),
            PollOutcome::TwoFactor => "two-factor".to_string(),
            PollOutcome::Error(msg) => format!("error: {msg}"),
        };
        assert_eq!(status_of(json!({"data": {"status": "new"}, "message": "success"})), "waiting");
        assert_eq!(status_of(json!({"data": {"status": "scanned"}, "message": "success"})), "scanned");
        assert_eq!(status_of(json!({"data": {"status": "expired"}, "message": "success"})), "expired");
        assert_eq!(status_of(json!({"data": {"status": "confirmed"}, "message": "success"})), "confirmed");
        assert!(status_of(json!({"data": {"status": "weird"}, "message": "success"})).starts_with("error: unknown QR status"));

        // Code 7 is a throttle: an error message, never Expired and never Confirmed.
        let throttled = status_of(json!({
            "data": {"captcha": "", "desc_url": "", "description": "Maximum number of attempts reached. Try again later.", "error_code": 7},
            "message": "error"
        }));
        assert!(throttled.starts_with("error: throttled:"), "{throttled}");
        assert!(throttled.contains("error_code 7"));

        // Code 2135 is not a dead end: the worker moves to the 2FA code prompt.
        let two_factor = classify_poll_json(
            &json!({
                "data": {"description": "two-factor authentication required", "error_code": 2135},
                "message": "error"
            }),
            200,
        );
        assert!(matches!(two_factor, PollOutcome::TwoFactor));

        // Account check classification: error 13 is expired, anything else is not.
        let expired = classify_api_error(
            &json!({"data": {"description": "session expired, please sign in again", "error_code": 13, "name": "session_expired"}, "message": "error"}),
            200,
        );
        assert!(matches!(expired, AccountError::Expired(_)));
        let other = classify_api_error(&json!({"data": {"description": "busy", "error_code": 99}, "message": "error"}), 200);
        assert!(matches!(other, AccountError::Other(_)));
    }

    #[test]
    fn parses_two_factor_conf_from_verify_header() {
        // Shape observed live: in-app webview link with an encoded inner target.
        let header = r#"{"code":0,"extra":[{"info":"s***1@icloud.com","is_default":false,"pseudo_id":"PIDEMAIL","type":2},{"info":"","is_default":false,"pseudo_id":"PIDPASS","type":3}],"passport_ticket":"ticket+value/1","url":"aweme://webview?hide_nav_bar=1&url=https%3A%2F%2Finapp.tiktokv.com%2Fucenter_web%2Fidv_core%2Fverification%3Fapi_domain%3Dlogin-eu.www.tiktok.com%26passport_ticket%3DT%26aid%3D1459","version":"v2.0.0"}"#;
        let conf = parse_two_factor_conf(header).expect("conf");
        assert_eq!(conf.ticket, "ticket+value/1");
        assert_eq!(conf.pseudo_id, "PIDEMAIL");
        assert_eq!(conf.challenge_type, 2);
        assert_eq!(conf.api_origin, "https://login-eu.www.tiktok.com");

        let scheme = parse_two_factor_conf(
            r#"{"passport_ticket":"t","extra":[{"type":3,"pseudo_id":"P3"}],"url":"https://www.tiktok.com/login?api_domain=https%3A%2F%2Flogin-eu.www.tiktok.com"}"#,
        )
        .expect("scheme conf");
        assert_eq!(scheme.pseudo_id, "P3");
        assert_eq!(scheme.challenge_type, 3);
        assert_eq!(scheme.api_origin, "https://login-eu.www.tiktok.com");

        let defaults = parse_two_factor_conf(r#"{"passport_ticket":"t"}"#).expect("defaults");
        assert_eq!(defaults.pseudo_id, "PID00000000000000000");
        assert_eq!(defaults.challenge_type, 2);
        assert_eq!(defaults.api_origin, "https://www.tiktok.com");

        assert_eq!(parse_two_factor_conf(r#"{"passport_ticket":"  "}"#), None);
        assert_eq!(parse_two_factor_conf("not json"), None);
        assert_eq!(parse_two_factor_conf(""), None);
    }

    #[test]
    fn replays_the_poll_with_the_verified_ticket() {
        assert!(!poll_query("tok", None).contains("passport_ticket"));
        assert!(poll_query("tok", Some("ticket/1")).contains("&passport_ticket=ticket%2F1"));

        // The region that knows about the login wins over regions reporting expired or errors.
        let ok = |status: &str| json!({"data": {"status": status}, "message": "success"});
        let err = |code: i64| json!({"data": {"error_code": code}, "message": "error"});
        let ranked = [ok("confirmed"), err(2135), ok("scanned"), ok("new"), err(7), ok("expired")];
        assert!(ranked.iter().map(poll_rank).is_sorted_by(|a, b| a < b));

        assert!(tiktok_redirect("https://www.tiktok.com/login").is_some());
        assert!(tiktok_redirect("http://www.tiktok.com/login").is_none());
        assert!(tiktok_redirect("https://eviltiktok.com/").is_none());
    }

    #[test]
    fn builds_two_factor_authenticate_requests() {
        let conf = parse_two_factor_conf(
            r#"{"passport_ticket":"ticket/1","extra":[{"type":2,"pseudo_id":"PID42","is_default":true}]}"#,
        )
        .expect("conf");
        let (query, body) = two_factor_request(&conf, None);
        assert_eq!(
            two_factor_url(&conf, &query),
            "https://www.tiktok.com/passport/aaas/authenticate/?aid=1459&passport_ticket=ticket%2F1&pseudo_id=PID42&challenge_type=2&action=3&skip_handler=error_handler&mix_mode=0&fixed_mix_mode=0"
        );
        // A regional redirect keeps the path once and drops TikTok's routing query.
        let location = "https://login-eu.www.tiktok.com/passport/aaas/authenticate/?rrb=1";
        let next = wreq::Url::parse(location).expect("location");
        assert_eq!(
            authenticate_url(&next.origin().ascii_serialization(), "aid=1459"),
            "https://login-eu.www.tiktok.com/passport/aaas/authenticate/?aid=1459"
        );
        let send: Value = serde_json::from_str(&body).expect("send json");
        assert_eq!(
            send,
            json!({
                "passport_ticket": "ticket/1",
                "pseudo_id": "PID42",
                "challenge_type": 2,
                "action": 3,
                "skip_handler": "error_handler",
                "mix_mode": 0,
                "fixed_mix_mode": 0,
            })
        );

        let (query, body) = two_factor_request(&conf, Some("012345"));
        assert_eq!(encode_two_factor_code("012345"), "353437363130");
        assert!(query.contains("&action=4&"), "{query}");
        assert!(query.contains("&code=353437363130&"), "{query}");
        assert!(query.contains("&mix_mode=1&fixed_mix_mode=1"), "{query}");
        let verify: Value = serde_json::from_str(&body).expect("verify json");
        assert_eq!(verify["action"], 4);
        assert_eq!(verify["code"], "353437363130");
        assert_eq!(verify["mix_mode"], 1);
        assert_eq!(verify["fixed_mix_mode"], 1);
        assert_eq!(verify["skip_handler"], "error_handler");

        assert!(classify_authenticate_json(&json!({"message": "success"})).is_ok());
        let wrong = classify_authenticate_json(&json!({"message": "error", "data": {"description": "wrong code", "error_code": 1234}}));
        let wrong = wrong.expect_err("non-success is an error");
        assert!(wrong.contains("wrong code"), "{wrong}");
    }

    #[test]
    fn parses_account_payloads() {
        let api = json!({"message": "success", "data": {"username": "someuser", "screen_name": "Some User", "user_id_str": "42", "sec_user_id": "MS4wLjABAAAA"}});
        let info = parse_account_json(&api).expect("api info");
        assert_eq!(info.username, "someuser");
        assert_eq!(info.nickname, "Some User");
        assert_eq!(info.user_id, "42");
        let expired = json!({"data": {"description": "session expired, please sign in again", "error_code": 13, "name": "session_expired"}, "message": "error"});
        assert!(parse_account_json(&expired).is_none());
        assert!(matches!(classify_api_error(&expired, 200), AccountError::Expired(_)));

        let scope = json!({
            "__DEFAULT_SCOPE_KEY": "x",
            "webapp.user-detail": {
                "userId": "1234567890",
                "userInfo": {"user": {"id": "1234567890", "uniqueId": "someuser", "nickname": "Some User"}}
            }
        });
        let info = parse_user_detail(&scope).expect("ssr info");
        assert_eq!(info.username, "someuser");
        assert_eq!(info.nickname, "Some User");
        assert_eq!(info.user_id, "1234567890");

        // A detail object without a name is not a logged-in profile.
        assert!(parse_user_detail(&json!({"webapp.user-detail": {"userId": "0"}})).is_none());
    }

    #[test]
    #[ignore = "network: requests a live QR code from TikTok"]
    fn live_qr_start_returns_png() {
        let login = QrLogin::start().expect("QR login start");
        let qr = login.qr();
        assert!(qr.png.starts_with(b"\x89PNG\r\n\x1a\n"), "png magic bytes");
        assert!(qr.expires_in_secs > 0, "expires_in_secs");
        assert!(login.cookies.contains_key("ttwid"), "ttwid collected");
    }

    #[test]
    #[ignore = "network: polls every regional login host once"]
    fn live_poll_hosts_know_a_fresh_qr() {
        let login = QrLogin::start().expect("QR login start");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        let client = make_client().expect("client");
        let query = poll_query(&login.token, None);
        let headers = vec![
            ("User-Agent".to_string(), UA.to_string()),
            ("Referer".to_string(), LOGIN_PAGE_URL.to_string()),
            ("Cookie".to_string(), cookie_header(&login.cookies)),
            ("x-tt-passport-ttwid-ticket".to_string(), login.ttwid_ticket.clone()),
        ];
        for host in POLL_HOSTS {
            let reply = rt.block_on(poll_host(&client, host, &query, &headers)).expect("poll");
            println!("{host}: HTTP {} status={} error_code={}", reply.status, reply.json["data"]["status"], reply.json["data"]["error_code"]);
        }
    }
}
