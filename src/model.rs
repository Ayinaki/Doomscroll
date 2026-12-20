use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// One video in the feed, normalised from TikTok's page data.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FeedItem {
    pub id: String,
    pub desc: String,
    /// Author handle without the leading `@`.
    pub author: String,
    pub nickname: String,
    pub likes: u64,
    pub comments: u64,
    pub shares: u64,
    pub plays: u64,
    pub duration_secs: f64,
    /// Direct, unwatermarked, H.264 MP4 URL. Short lived; fetch fresh.
    pub play_url: String,
    pub music_title: String,
    /// `tt_chain_token` cookie from the session that received `play_url`. The video CDN
    /// answers 403 to ffmpeg unless the request carries this cookie and a tiktok.com
    /// Referer. Empty for the anonymous For You seed items, whose URLs need neither.
    pub tt_chain_token: String,
    /// Author `secUid`, required when saving or removing a favourite.
    pub sec_uid: String,
    /// Whether the signed-in session has liked the item (`digged` in TikTok's item data).
    pub digged: bool,
    /// Whether the signed-in session has saved the item (`collected` in TikTok's item data).
    pub collected: bool,
}

/// A decoded video frame in RGBA8, top-down rows.
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
    /// Monotonic per-player counter. The UI uploads a frame only when `seq` changes.
    pub seq: u64,
}
