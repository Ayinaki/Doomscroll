use crate::model::FeedItem;
use serde_json::Value;

/// Logged-out For You page. Its embedded JSON carries the seed items.
pub const FORYOU_URL: &str = "https://www.tiktok.com/foryou";

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36";

/// Id of the JSON script block that carries the server-rendered page state.
const REHYDRATION_ID: &str = "__UNIVERSAL_DATA_FOR_REHYDRATION__";

/// Upper bound for the page download. The live page is roughly 480 KB.
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// Whole-request budget, including redirects and reading the body.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Extract feed items from the raw HTML of tiktok.com/foryou.
/// Pure function so it can be tested against a saved page.
pub fn parse_foryou(html: &str) -> Vec<FeedItem> {
    let Some(json) = extract_rehydration_json(html) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let Some(list) = root
        .get("__DEFAULT_SCOPE__")
        .and_then(|scope| scope.get("webapp.foryou.video"))
        .and_then(|foryou| foryou.get("itemList"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    parse_items(list)
}

/// Extract feed items from one `itemList` (shared by the SSR page and the
/// signed recommend endpoint).
fn parse_items(list: &[Value]) -> Vec<FeedItem> {
    list.iter().filter_map(parse_item).collect()
}

/// Extract feed items from a decoded `/api/recommend/item_list/` response.
/// Pure function so it can be tested against a saved response.
pub fn parse_recommend(response: &Value) -> Vec<FeedItem> {
    response
        .get("itemList")
        .and_then(Value::as_array)
        .map(|list| parse_items(list))
        .unwrap_or_default()
}

/// Blocking network call. Returns the items embedded in the logged-out For You page.
pub fn fetch_foryou() -> anyhow::Result<Vec<FeedItem>> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build();
    let agent = ureq::Agent::new_with_config(config);

    // Non-2xx responses come back as an error from `call()`.
    let mut response = agent
        .get(FORYOU_URL)
        .header("User-Agent", BROWSER_UA)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .call()?;

    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()?;

    let items = parse_foryou(&body);
    if items.is_empty() {
        anyhow::bail!(
            "tiktok foryou page contained no feed items (HTTP {}, {} bytes)",
            status,
            body.len()
        );
    }
    Ok(items)
}

/// One batch from the signed recommend endpoint. Blocking; call off the UI thread.
///
/// The signer bootstraps a fresh session and signs the request itself, so every
/// call costs a few HTTP round trips and returns only 1 to 2 items.
pub fn fetch_recommend_batch() -> anyhow::Result<Vec<FeedItem>> {
    let response = tiktok_signer::fetch_recommend(10)?;
    let status_code = response
        .get("status_code")
        .map(Value::to_string)
        .unwrap_or_else(|| "absent".to_owned());
    let Some(list) = response.get("itemList").and_then(Value::as_array) else {
        anyhow::bail!("recommend response carried no itemList (status_code {status_code})");
    };
    if list.is_empty() {
        anyhow::bail!("recommend response carried an empty itemList (status_code {status_code})");
    }
    Ok(parse_items(list))
}

/// One paged pull from the signed recommend endpoint, with the opaque cursor
/// for the next pull. Blocking; call off the UI thread.
pub struct RecommendPage {
    pub items: Vec<FeedItem>,
    /// Opaque page token to hand back unmodified on the next pull. `None` when exhausted.
    pub cursor: Option<String>,
    /// `false` means the feed is exhausted for now: stop refilling.
    pub has_more: bool,
}

/// Fetches up to `max_pages` recommend pages starting at `cursor` (`None` for a
/// fresh feed) until at least `min_items` were collected. Uses the saved login
/// session when one exists. Blocking.
pub fn fetch_recommend_page(
    cursor: Option<&str>,
    count: u32,
    max_pages: usize,
    min_items: usize,
) -> anyhow::Result<RecommendPage> {
    let batch = tiktok_signer::fetch_recommend_batch_paged(cursor, count, max_pages, min_items)?;
    // The media URLs are issued to the requesting session; ffmpeg needs its chain cookie.
    let token = batch.tt_chain_token.unwrap_or_default();
    let items = parse_items(&batch.items)
        .into_iter()
        .map(|item| FeedItem { tt_chain_token: token.clone(), ..item })
        .collect();
    Ok(RecommendPage {
        items,
        cursor: batch.cursor,
        has_more: batch.has_more,
    })
}

pub use tiktok_signer::{CommentItem, CommentPage};

/// Likes (`on = true`) or unlikes the video. Blocking; call off the UI thread.
pub fn set_digg(item_id: &str, author: &str, on: bool) -> anyhow::Result<()> {
    tiktok_signer::set_digg(item_id, author, on)
}

/// Saves (`on = true`) or removes the video from Favourites. Blocking; call off the UI thread.
pub fn set_collect(item_id: &str, sec_uid: &str, author: &str, on: bool) -> anyhow::Result<()> {
    tiktok_signer::set_collect(item_id, sec_uid, author, on)
}

/// Reads one page of comments for a video. Blocking; call off the UI thread.
pub fn fetch_comments(item_id: &str, author: &str, cursor: &str) -> anyhow::Result<CommentPage> {
    tiktok_signer::fetch_comments(item_id, author, cursor)
}

/// Posts a comment and returns its id. Blocking; call off the UI thread.
pub fn publish_comment(item_id: &str, author: &str, text: &str) -> anyhow::Result<String> {
    tiktok_signer::publish_comment(item_id, author, text)
}

/// Find the rehydration `<script>` block and return its trimmed JSON text.
fn extract_rehydration_json(html: &str) -> Option<&str> {
    let bytes = html.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = html[search_from..].find("<script") {
        let tag_start = search_from + rel;
        let after_name = tag_start + "<script".len();

        // Reject things like `<scripting`; a real tag ends the name with space, `/` or `>`.
        let valid_boundary = matches!(
            bytes.get(after_name),
            Some(b) if b.is_ascii_whitespace() || *b == b'>' || *b == b'/'
        );
        if !valid_boundary {
            search_from = after_name;
            continue;
        }

        let gt = find_tag_end(html, after_name)?;
        if script_tag_has_id(&html[tag_start..=gt], REHYDRATION_ID) {
            let rest = &html[gt + 1..];
            let lower = rest.to_ascii_lowercase();
            let end = lower.find("</script")?;
            return Some(rest[..end].trim());
        }
        search_from = gt + 1;
    }
    None
}

/// Index of the `>` closing an opening tag, skipping `>` inside quoted attribute values.
fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote: Option<u8> = None;
    for (offset, &b) in bytes[start..].iter().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    return Some(start + offset);
                }
            }
        }
    }
    None
}

/// True when the opening tag carries `id="<wanted>"` (any quote style, any spacing,
/// any attribute order).
fn script_tag_has_id(tag: &str, wanted: &str) -> bool {
    let bytes = tag.as_bytes();
    let mut i = "<script".len();
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &tag[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = "";
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let value_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = &tag[value_start..i];
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = &tag[value_start..i];
            }
        }
        if name.eq_ignore_ascii_case("id") && value == wanted {
            return true;
        }
        // Stray `=` or other junk: make sure we always advance.
        if name_start == i && i < bytes.len() {
            i += 1;
        }
    }
    false
}

fn parse_item(item: &Value) -> Option<FeedItem> {
    // Photo posts carry `imagePost`; some leave `video` null. Neither has a playable MP4.
    if item.get("imagePost").is_some_and(|post| !post.is_null()) {
        return None;
    }
    let video = item.get("video").filter(|v| v.is_object())?;
    let play_url = pick_play_url(video)?;
    let author = item.get("author");
    let stats = item.get("stats");

    Some(FeedItem {
        id: string_or_number(item.get("id")),
        desc: get_str(Some(item), "desc").to_string(),
        author: get_str(author, "uniqueId")
            .trim_start_matches('@')
            .to_string(),
        nickname: get_str(author, "nickname").to_string(),
        likes: number_u64(get(stats, "diggCount")),
        comments: number_u64(get(stats, "commentCount")),
        shares: number_u64(get(stats, "shareCount")),
        plays: number_u64(get(stats, "playCount")),
        duration_secs: number_f64(video.get("duration"))
            .map(|d| d.max(0.0))
            .unwrap_or(0.0),
        play_url,
        music_title: get_str(item.get("music"), "title").to_string(),
        // Filled in by `fetch_recommend_page` from the session that requested the batch.
        tt_chain_token: String::new(),
        sec_uid: get_str(author, "secUid").to_string(),
        digged: item.get("digged").and_then(Value::as_bool).unwrap_or(false),
        collected: item.get("collected").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// Pick a playable URL, preferring H.264 (broadest decoder support).
///
/// Among H.264 bitrate entries the highest `Bitrate` wins, with the resolution
/// number in `GearName` as tie-breaker. Falls back to `video.playAddr`.
fn pick_play_url(video: &Value) -> Option<String> {
    let mut best: Option<(f64, u64, String)> = None;

    if let Some(entries) = video.get("bitrateInfo").and_then(Value::as_array) {
        for entry in entries {
            let codec = entry.get("CodecType").and_then(Value::as_str).unwrap_or("");
            if !codec.to_ascii_lowercase().contains("h264") {
                continue;
            }
            let Some(url) = entry
                .get("PlayAddr")
                .and_then(|play| play.get("UrlList"))
                .and_then(Value::as_array)
                .and_then(|urls| urls.iter().filter_map(Value::as_str).find(|u| is_http_url(u)))
            else {
                continue;
            };
            let bitrate = number_f64(entry.get("Bitrate")).unwrap_or(0.0);
            let gear = entry
                .get("GearName")
                .and_then(Value::as_str)
                .and_then(first_integer)
                .unwrap_or(0);
            let better = match &best {
                None => true,
                Some((best_bitrate, best_gear, _)) => {
                    bitrate > *best_bitrate || (bitrate == *best_bitrate && gear > *best_gear)
                }
            };
            if better {
                best = Some((bitrate, gear, url.to_string()));
            }
        }
    }

    if let Some((_, _, url)) = best {
        return Some(url);
    }

    video
        .get("playAddr")
        .and_then(Value::as_str)
        .filter(|u| is_http_url(u))
        .map(str::to_string)
}

fn is_http_url(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        || url
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
}

fn first_integer(text: &str) -> Option<u64> {
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn get<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    value?.get(key)
}

fn get_str<'a>(value: Option<&'a Value>, key: &str) -> &'a str {
    get(value, key).and_then(Value::as_str).unwrap_or("")
}

fn string_or_number(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn number_f64(value: Option<&Value>) -> Option<f64> {
    let parsed = match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    parsed.filter(|f| f.is_finite())
}

fn number_u64(value: Option<&Value>) -> u64 {
    if let Some(Value::Number(n)) = value {
        if let Some(v) = n.as_u64() {
            return v;
        }
    }
    number_f64(value)
        .map(|f| f.max(0.0).min(u64::MAX as f64) as u64)
        .unwrap_or(0)
}
