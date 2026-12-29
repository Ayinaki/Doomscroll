//! Desktop UI for the Doomscroll client (egui/eframe).
//!
//! One full-window vertical pager: every feed item is a page, the active page is
//! played by one of two `Player` slots while the other slot preloads the next item.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, FontId, Galley, Pos2, Rect, TextureOptions, Vec2,
};

use crate::feed::{
    fetch_comments, fetch_foryou, fetch_recommend_page, publish_comment, set_collect, set_digg,
    CommentItem, CommentPage, RecommendPage,
};
use crate::model::FeedItem;
use crate::player::Player;
use crate::qr::decode_qr_png;
use crate::settings::{load_settings, save_settings, Settings};
use tiktok_signer::{AccountInfo, QrLogin, QrStatus};

/// Exponential smoothing rate of `scroll_pos` toward the active page.
const SCROLL_SMOOTHING: f32 = 10.0;
/// Rubber-band factor when dragging past the first or last page.
const EDGE_RESISTANCE: f32 = 0.3;
/// Fraction of a page a drag must cover (or a flick must be fast enough) to change item.
const DRAG_COMMIT_PAGES: f32 = 0.25;
/// Pointer speed in points per second that counts as a flick.
const FLICK_VELOCITY: f32 = 600.0;
/// Pixel scroll delta (trackpads) that adds up to one page. Mouse wheel
/// notches arrive in lines and do not use this.
const WHEEL_POINTS_PER_PAGE: f32 = 80.0;
const REPAINT_FRAME: Duration = Duration::from_millis(16);

/// Width over height the window content area is kept at.
const ASPECT_RATIO: f32 = 9.0 / 16.0;
/// Deviation from 9:16, in points of width, tolerated before the window is resized.
/// Larger than any pixel rounding of the OS so a snapped window does not oscillate.
const ASPECT_TOLERANCE: f32 = 2.0;
/// Smallest window content size, itself 9:16 so the minimum never fights the lock.
const MIN_INNER_W: f32 = 360.0;
const MIN_INNER_H: f32 = 640.0;
/// Volume slider track size, in points.
const VOLUME_SLIDER_W: f32 = 84.0;
const VOLUME_SLIDER_H: f32 = 18.0;
/// Speaker button at the top right. On hover the pill grows leftwards from it to
/// reveal the slider, then collapses back when the pointer leaves.
const SPEAKER_W: f32 = 34.0;
const SPEAKER_H: f32 = 26.0;
/// Padding left of the slider and gap between slider and speaker inside the pill.
const VOLUME_PAD_L: f32 = 12.0;
const VOLUME_GAP: f32 = 6.0;
/// Seconds the volume pill takes to fully expand or collapse.
const VOLUME_EXPAND_SECS: f32 = 0.14;
/// Right-hand rail: Like, Comments, Save and Share stacked like the mobile app.
/// Cell size, the gap from the page's right edge, and the gap from the page
/// bottom to the bottom of the lowest cell.
const INTERACT_CELL_W: f32 = 62.0;
const INTERACT_CELL_H: f32 = 66.0;
const INTERACT_EDGE: f32 = 8.0;
const INTERACT_BOTTOM: f32 = 104.0;
/// Seconds the Share button shows "Copied" after copying a tnktok link.
const COPIED_SHOW_SECS: f64 = 1.5;
/// Width the rail takes from the caption block so text never runs under it.
const INTERACT_RAIL_INSET: f32 = INTERACT_CELL_W + INTERACT_EDGE + 4.0;

/// The four stacked cell rects of the rail on `page`: like, comments, save, share.
fn interact_rail_cells(page: Rect) -> [Rect; 4] {
    let left = page.right() - INTERACT_EDGE - INTERACT_CELL_W;
    let bottom = page.bottom() - INTERACT_BOTTOM;
    std::array::from_fn(|i| {
        let top = bottom - INTERACT_CELL_H * (4 - i) as f32;
        Rect::from_min_size(pos2(left, top), vec2(INTERACT_CELL_W, INTERACT_CELL_H))
    })
}

/// Builds the fxTikTok (`tnktok`) share URL for a feed item.
fn tnktok_share_url(author: &str, id: &str) -> String {
    let url = if author.is_empty() {
        format!("https://www.tiktok.com/video/{id}")
    } else {
        format!("https://www.tiktok.com/@{author}/video/{id}")
    };
    url.replacen("tiktok", "tnktok", 1)
}

const HINT_FADE_IN: f64 = 0.15;
const HINT_HOLD: f64 = 1.5;
const HINT_TOTAL: f64 = 2.3;

/// Seconds to wait before another refill after a batch brought nothing new.
const REFILL_EMPTY_COOLDOWN: f64 = 1.5;
/// Seconds to wait before another refill after a failed request.
const REFILL_ERROR_COOLDOWN: f64 = 15.0;
/// Repaint interval while waiting on a refill at the end of the feed.
const REFILL_WAIT_REPAINT: Duration = Duration::from_millis(100);
// shortcut: fixed in-memory feed cap, make it configurable if history or persistence is added
const MAX_FEED_ITEMS: usize = 500;

/// Shape of one refill request: item count per page, page cap, and the number
/// of items from which paging may stop early.
#[derive(Clone, Copy)]
struct RefillShape {
    count: u32,
    max_pages: usize,
    min_items: usize,
}

/// Logged out, the anonymous recommend endpoint returns only a few items per call.
const ANON_REFILL: RefillShape = RefillShape {
    count: 10,
    max_pages: 1,
    min_items: 0,
};
/// Logged in, one refill may pull up to two pages and lands somewhere around 10 to 40 items.
const LOGGED_IN_REFILL: RefillShape = RefillShape {
    count: 20,
    max_pages: 2,
    min_items: 10,
};

/// Delay between QR poll steps on the login worker.
const QR_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Wait after a rate-limited poll (`error_code: 7`) before polling the same code again.
const QR_THROTTLE_BACKOFF: Duration = Duration::from_secs(10);
// shortcut: one QR worker polls for at most 10 minutes, raise or make configurable if codes should live longer
const QR_WORKER_MAX_LIFETIME: Duration = Duration::from_secs(600);
/// Edge of the QR image drawn inside its white plate, in points.
const QR_IMAGE_SIDE: f32 = 280.0;
/// Side of the white plate behind the QR image.
const QR_PLATE_SIDE: f32 = 304.0;

const SAVED_SESSION_UNVERIFIED: &str =
    "Your saved session could not be verified and may have expired. Log in again, or continue without logging in.";
const SESSION_EXPIRED_NOTE: &str =
    "Your session expired. Log in again with QR to keep your feed going.";

const ACCENT: Color32 = Color32::from_rgb(254, 44, 85);
const ACCENT_HOVER: Color32 = Color32::from_rgb(255, 84, 116);
const SECONDARY_BG: Color32 = Color32::from_rgb(30, 30, 36);
const SECONDARY_HOVER: Color32 = Color32::from_rgb(46, 46, 54);

/// Starts the desktop app.
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

fn load_app_icon() -> Option<egui::IconData> {
    let decoded = crate::qr::decode_qr_png(APP_ICON_PNG).ok()?;
    Some(egui::IconData {
        rgba: decoded.rgba,
        width: decoded.width,
        height: decoded.height,
    })
}

pub fn run() -> anyhow::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Doomscroll")
        .with_inner_size(vec2(450.0, 800.0))
        .with_min_inner_size(vec2(MIN_INNER_W, MIN_INNER_H))
        .with_resizable(true);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Doomscroll",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
    .map_err(|err| anyhow::anyhow!("could not open the Doomscroll window: {err}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Loading,
    Ready,
    Error,
}

#[derive(Default)]
struct Failure {
    message: String,
    /// `true` when the feed fetch failed, `false` when the players could not start.
    is_feed: bool,
}

/// Which full-window screen is showing. The feed screen covers the loading,
/// playing and error states of the feed itself.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    /// Verifying a saved session before deciding between welcome and feed.
    Checking,
    Welcome,
    Qr,
    Feed,
}

/// One step of the QR login UI.
#[derive(Clone, PartialEq, Eq)]
enum QrStage {
    Starting,
    Waiting,
    Scanned,
    /// TikTok asked for a second-factor code (error_code 2135) after the scan.
    TwoFactor,
    Finishing,
    Expired,
    Error(String),
}

/// What the QR screen shows besides the image itself.
struct QrUi {
    stage: QrStage,
    expires_in_secs: u64,
    started_at: Option<Instant>,
    /// Verification code typed on the `TwoFactor` stage.
    code: String,
    /// Inline error under the code field after a rejected code.
    code_error: Option<String>,
    /// A code was sent to the worker and its verification is in flight.
    verifying_code: bool,
}

impl QrUi {
    fn new() -> Self {
        Self {
            stage: QrStage::Starting,
            expires_in_secs: 0,
            started_at: None,
            code: String::new(),
            code_error: None,
            verifying_code: false,
        }
    }

    /// Whole seconds left before the code expires, counted from when its
    /// `Started` message reached the UI.
    fn remaining_secs(&self) -> u64 {
        let elapsed = self
            .started_at
            .map(|start| start.elapsed().as_secs())
            .unwrap_or(0);
        self.expires_in_secs.saturating_sub(elapsed)
    }
}

/// What the QR worker thread reports back to the UI.
enum QrEvent {
    Started { png: Vec<u8>, expires_in_secs: u64 },
    StartFailed(String),
    /// TikTok sent the 2FA code; the code field is ready.
    TwoFactorPrompt,
    /// The typed 2FA code was rejected; the worker is waiting for another try.
    TwoFactorError(String),
    /// The code was accepted; the worker is polling for the session again.
    TwoFactorVerifying,
    Status(QrStatus),
}

/// Channel message tagged with the attempt that produced it; stale generations are ignored.
struct QrMsg {
    generation: u64,
    event: QrEvent,
}

/// What an interaction worker reports back. `outcome` fields carry the clean error text;
/// `auth_expired` is true only when the error wraps the signer's typed `SessionExpired`.
enum InteractionEvent {
    Like {
        item_id: String,
        on: bool,
        outcome: Result<(), String>,
        auth_expired: bool,
    },
    Collect {
        item_id: String,
        on: bool,
        outcome: Result<(), String>,
        auth_expired: bool,
    },
    Comments {
        item_id: String,
        append: bool,
        page: Result<CommentPage, String>,
        auth_expired: bool,
    },
    CommentPosted {
        item_id: String,
        text: String,
        cid: Result<String, String>,
        auth_expired: bool,
    },
}

/// Open comments sheet for one item. The item is remembered so a sheet left open across
/// a feed change is ignored and late worker replies for another item are dropped.
struct CommentsUi {
    item_id: String,
    comments: Vec<CommentItem>,
    cursor: String,
    has_more: bool,
    total: u64,
    loading: bool,
    error: Option<String>,
    draft: String,
    sending: bool,
    send_error: Option<String>,
    /// Screen rect of the sheet as painted last frame, so pager gestures start elsewhere.
    panel_rect: Rect,
}

impl CommentsUi {
    fn new(item_id: String) -> Self {
        Self {
            item_id,
            comments: Vec::new(),
            cursor: "0".to_owned(),
            has_more: false,
            total: 0,
            loading: false,
            error: None,
            draft: String::new(),
            sending: false,
            send_error: None,
            panel_rect: Rect::NOTHING,
        }
    }
}

/// Clicks collected from the top chrome and the interaction row during one frame.
#[derive(Default)]
struct ChromeAction {
    logout: bool,
    open_interact_confirm: bool,
    turn_interact_off: bool,
    like: bool,
    comments: bool,
    save: bool,
    share: bool,
}

/// What the refill worker sends back.
struct RefillResult {
    page: anyhow::Result<RecommendPage>,
    /// The pull failed while logged in and the saved session no longer verifies.
    auth_expired: bool,
}

/// Refill bookkeeping that outlives a single request, kept apart from `App` so
/// the cursor and exhaustion rules can be tested without the UI.
#[derive(Default)]
struct RefillState {
    /// Opaque cursor for the next pull; `None` starts a fresh feed.
    cursor: Option<String>,
    /// The endpoint reported `has_more == false`: stop refilling.
    exhausted: bool,
}

/// One of the two decoder slots. Remembers which feed item the player holds and
/// which item the uploaded texture belongs to, so a slot can be reassigned
/// without showing the wrong frame or reloading an item it already has.
struct Slot {
    player: Player,
    index: Option<usize>,
    /// Last uploaded frame: `(feed index it was decoded from, texture)`.
    texture: Option<(usize, egui::TextureHandle)>,
    last_seq: u64,
}

impl Slot {
    fn new(player: Player) -> Self {
        Self {
            player,
            index: None,
            texture: None,
            last_seq: u64::MAX,
        }
    }

    fn assign(&mut self, item: &FeedItem, index: usize) {
        self.index = Some(index);
        // No frame accepted yet for this load, so the first one always uploads.
        self.last_seq = u64::MAX;
        self.player.load(&item.play_url, &item.tt_chain_token);
    }
}

#[derive(Clone, Copy)]
enum Action {
    Next,
    Prev,
    First,
    Last,
    TogglePause,
    ToggleMute,
}

/// Pointer state sampled once per frame for the drag gesture.
struct PointerFrame {
    pressed: bool,
    down: bool,
    released: bool,
    pos: Option<Pos2>,
    velocity_y: f32,
}

struct App {
    screen: Screen,
    /// Shown on the welcome screen when arriving there from an expired or
    /// unverifiable session.
    welcome_note: Option<String>,
    /// In-flight startup check of the saved session.
    check_rx: Option<Receiver<anyhow::Result<AccountInfo>>>,
    /// Chip label (`@handle`) while logged in, `None` when browsing anonymously.
    account: Option<String>,

    qr: Option<QrUi>,
    /// Uploaded QR texture plus the decoded size the image was built from.
    qr_texture: Option<(egui::TextureHandle, [usize; 2])>,
    /// Channel of the current QR worker, with the generation it was spawned under.
    qr_rx: Option<(u64, Receiver<QrMsg>)>,
    /// Account lookup after a confirmed QR that came back without a username.
    resolve_rx: Option<Receiver<String>>,
    qr_gen: u64,
    /// Cancel flag of the current QR worker; set on cancel, regenerate, or leaving the screen.
    qr_cancel: Option<Arc<AtomicBool>>,
    /// Sends a typed 2FA code to the current QR worker while it waits on the `TwoFactor` stage.
    qr_code_tx: Option<mpsc::Sender<String>>,

    status: Status,
    failure: Failure,
    /// In-flight first feed load (anonymous seeds or the logged-in recommend feed).
    feed_rx: Option<Receiver<RefillResult>>,
    /// In-flight recommend refill, at most one at a time.
    refill_rx: Option<Receiver<RefillResult>>,
    /// Time before which no new refill may start.
    refill_ready_at: Option<f64>,
    feed_state: RefillState,
    /// A logged-in refill failed and the saved session no longer verifies.
    reauth_needed: bool,

    items: Vec<FeedItem>,
    slots: Vec<Slot>,
    active: usize,
    paused: bool,
    muted: bool,
    /// Output volume, 0.0 to 1.0. Independent of `muted`.
    volume: f32,
    /// A new volume is waiting to be written once the slider is released.
    volume_dirty: bool,
    /// Content size seen on the previous frame, used to tell which side of the
    /// window the user is dragging while keeping it at 9:16.
    last_inner_size: Option<Vec2>,

    /// Interactions stay off until the user confirms the opt-in notice for this session.
    interact_on: bool,
    /// The opt-in notice is on screen; interactions remain off until "Turn on".
    interact_confirm: bool,
    interact_tx: mpsc::Sender<InteractionEvent>,
    interact_rx: Receiver<InteractionEvent>,
    like_pending: Option<String>,
    collect_pending: Option<String>,
    /// Last Like/Save failure shown under the top row.
    interact_error: Option<String>,
    /// Screen rects of the interaction chrome and rail cells, excluded from pager gestures.
    interact_controls_rects: Vec<Rect>,
    /// Last item id whose share link was copied and the egui time it happened.
    copied_at: Option<(String, f64)>,
    comments: Option<CommentsUi>,

    /// Expansion of the volume pill, 0.0 (speaker only) to 1.0 (slider shown).
    volume_expand: f32,
    /// Screen rect of the volume control from the last painted frame; presses
    /// there belong to the control and must not start a pager drag.
    volume_control_rect: Rect,

    /// Background GitHub Releases update check and optional installer download.
    update_check_rx: Option<Receiver<Option<crate::updater::AvailableUpdate>>>,
    update_download_rx: Option<Receiver<anyhow::Result<std::path::PathBuf>>>,
    available_update: Option<crate::updater::AvailableUpdate>,
    update_downloading: bool,
    update_error: Option<String>,
    update_banner_rect: Rect,

    /// Animated pager position in pages; `active as f32` is the resting target.
    scroll_pos: f32,
    wheel_accum: f32,
    dragging: bool,
    drag_origin_y: f32,
    drag_offset_px: f32,
    drag_vel: f32,
    /// Start time of the "You're all caught up" pill, while it is showing.
    caught_up_at: Option<f64>,
}

/// Adds Windows' Segoe UI Symbol behind egui's bundled fonts so stylised display
/// names (mathematical letters, rare symbols) draw a glyph instead of a box.
/// Emoji stay with the bundled Noto Emoji fonts, which come earlier in the list.
fn install_symbol_fallback(ctx: &egui::Context) {
    let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\seguisym.ttf") else {
        return;
    };
    const NAME: &str = "segoe-ui-symbol";
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        NAME.to_owned(),
        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(list) = fonts.families.get_mut(&family) {
            list.push(NAME.to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        ctx.set_theme(egui::ThemePreference::Dark);
        ctx.set_visuals(egui::Visuals::dark());
        install_symbol_fallback(&ctx);
        let (interact_tx, interact_rx) = mpsc::channel();
        let mut app = Self {
            screen: Screen::Welcome,
            welcome_note: None,
            check_rx: None,
            account: None,
            qr: None,
            qr_texture: None,
            qr_rx: None,
            resolve_rx: None,
            qr_gen: 0,
            qr_cancel: None,
            qr_code_tx: None,
            status: Status::Loading,
            failure: Failure::default(),
            feed_rx: None,
            refill_rx: None,
            refill_ready_at: None,
            feed_state: RefillState::default(),
            reauth_needed: false,
            items: Vec::new(),
            slots: Vec::new(),
            active: 0,
            paused: false,
            muted: false,
            volume: load_settings().volume,
            volume_dirty: false,
            last_inner_size: None,
            interact_on: false,
            interact_confirm: false,
            interact_tx,
            interact_rx,
            like_pending: None,
            collect_pending: None,
            interact_error: None,
            interact_controls_rects: Vec::new(),
            copied_at: None,
            comments: None,
            volume_expand: 0.0,
            volume_control_rect: Rect::NOTHING,
            update_check_rx: None,
            update_download_rx: None,
            available_update: None,
            update_downloading: false,
            update_error: None,
            update_banner_rect: Rect::NOTHING,
            scroll_pos: 0.0,
            wheel_accum: 0.0,
            dragging: false,
            drag_origin_y: 0.0,
            drag_offset_px: 0.0,
            drag_vel: 0.0,
            caught_up_at: None,
        };
        // A saved session opens straight into the feed once verified; without
        // one the welcome screen shows immediately, with no network call at all.
        if tiktok_signer::has_saved_session() {
            app.start_session_check(&ctx);
        }
        app.start_update_check(&ctx);
        app
    }

    // ----- startup session check ---------------------------------------------

    /// Verifies the saved session off the UI thread. Ok opens the feed, Err
    /// shows the welcome screen with a note and leaves the session file alone.
    fn start_session_check(&mut self, ctx: &egui::Context) {
        self.screen = Screen::Checking;
        self.welcome_note = None;
        let (tx, rx) = mpsc::channel();
        self.check_rx = Some(rx);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("session-check".to_owned())
            .spawn(move || {
                let result = tiktok_signer::account_info();
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        if spawned.is_err() {
            self.check_rx = None;
            self.welcome_note = Some(SAVED_SESSION_UNVERIFIED.to_owned());
            self.screen = Screen::Welcome;
        }
    }

    fn poll_session_check(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.check_rx else {
            return;
        };
        let received = match rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!(
                "The session check stopped before returning anything."
            ))),
        };
        self.check_rx = None;
        match received {
            Some(Ok(info)) => {
                let saved = tiktok_signer::load_saved_session().map(|session| session.username);
                let label = account_label(&info, saved.as_deref());
                self.enter_feed(Some(label), ctx);
            }
            _ => {
                self.welcome_note = Some(SAVED_SESSION_UNVERIFIED.to_owned());
                self.screen = Screen::Welcome;
            }
        }
    }

    // ----- screens -----------------------------------------------------------

    /// Stops all feed activity and clears the feed, cursor, refill and banner
    /// state so the next login or anonymous start begins from scratch.
    fn reset_feed(&mut self) {
        self.status = Status::Loading;
        self.failure = Failure::default();
        self.feed_rx = None;
        self.refill_rx = None;
        self.refill_ready_at = None;
        self.feed_state = RefillState::default();
        self.reauth_needed = false;
        self.items.clear();
        // Dropping the slots stops both players and their decoders.
        self.slots.clear();
        self.active = 0;
        self.paused = false;
        self.scroll_pos = 0.0;
        self.wheel_accum = 0.0;
        self.dragging = false;
        self.drag_offset_px = 0.0;
        self.drag_vel = 0.0;
        self.caught_up_at = None;
        self.volume_control_rect = Rect::NOTHING;
        self.volume_dirty = false;
        self.interact_on = false;
        self.interact_confirm = false;
        self.like_pending = None;
        self.collect_pending = None;
        self.interact_error = None;
        self.interact_controls_rects.clear();
        self.copied_at = None;
        self.comments = None;
    }

    /// Opens the feed screen. `account` is the chip label for a logged-in
    /// session, `None` for anonymous browsing.
    fn enter_feed(&mut self, account: Option<String>, ctx: &egui::Context) {
        self.discard_qr();
        self.resolve_rx = None;
        self.check_rx = None;
        self.reset_feed();
        self.account = account;
        self.welcome_note = None;
        self.screen = Screen::Feed;
        self.start_fetch(ctx);
    }

    fn show_welcome(&mut self, note: Option<String>) {
        self.discard_qr();
        self.resolve_rx = None;
        self.check_rx = None;
        self.reset_feed();
        self.account = None;
        self.welcome_note = note;
        self.screen = Screen::Welcome;
    }

    /// Log out: stop the players, clear the feed, remove the saved session and
    /// go back to the welcome screen. Nothing logs in again without a new QR scan.
    fn logout(&mut self) {
        // shortcut: the session is one small local file, removed inline rather than on a worker;
        // move it to a thread if logout ever needs a network call
        let note = tiktok_signer::logout()
            .err()
            .map(|err| format!("Could not remove the saved session file: {err:#}"));
        self.show_welcome(note);
    }

    // ----- QR login ----------------------------------------------------------

    fn start_qr_login(&mut self, ctx: &egui::Context) {
        self.screen = Screen::Qr;
        self.spawn_qr_worker(ctx);
    }

    /// Cancels the current QR worker and drops its image and stage.
    fn discard_qr(&mut self) {
        if let Some(flag) = self.qr_cancel.take() {
            flag.store(true, Ordering::SeqCst);
        }
        self.qr = None;
        self.qr_rx = None;
        self.qr_texture = None;
        self.qr_code_tx = None;
    }

    /// Stops the previous QR worker (if any) and starts a fresh one under a new
    /// generation. The worker owns the `QrLogin`; the UI only sees channel messages.
    fn spawn_qr_worker(&mut self, ctx: &egui::Context) {
        if let Some(flag) = self.qr_cancel.take() {
            flag.store(true, Ordering::SeqCst);
        }
        self.qr_gen += 1;
        let generation = self.qr_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        self.qr_cancel = Some(cancel.clone());
        let (tx, rx) = mpsc::channel();
        let (code_tx, code_rx) = mpsc::channel();
        self.qr = Some(QrUi::new());
        self.qr_rx = Some((generation, rx));
        self.qr_code_tx = Some(code_tx);
        self.qr_texture = None;
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("qr-login".to_owned())
            .spawn(move || qr_worker(tx, code_rx, cancel, generation, ctx));
        if let Err(err) = spawned {
            self.qr_rx = None;
            self.qr_code_tx = None;
            if let Some(qr) = self.qr.as_mut() {
                qr.stage = QrStage::Error(format!("Could not start the login thread: {err}"));
            }
        }
    }

    fn cancel_qr(&mut self) {
        // The worker sees the flag before it saves a confirmed session (or deletes it right after).
        // A confirmation that reached the channel just before Cancel still saved the file, so a
        // pending or resolving confirmation is cleaned up here as a backstop.
        if let Some(flag) = self.qr_cancel.as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
        let mut confirmed = self.resolve_rx.is_some();
        if let Some((_, rx)) = self.qr_rx.take() {
            while let Ok(msg) = rx.try_recv() {
                if matches!(msg.event, QrEvent::Status(QrStatus::Confirmed(_))) {
                    confirmed = true;
                }
            }
        }
        self.discard_qr();
        self.resolve_rx = None;
        if confirmed {
            let _ = tiktok_signer::logout();
        }
        self.screen = Screen::Welcome;
    }

    fn poll_qr(&mut self, ctx: &egui::Context) {
        // Account lookup that follows a confirmed login without a username.
        if self.resolve_rx.is_some() {
            let received = match self.resolve_rx.as_ref().map(Receiver::try_recv) {
                Some(Ok(label)) => Some(Ok(label)),
                Some(Err(TryRecvError::Empty)) => None,
                Some(Err(TryRecvError::Disconnected)) | None => Some(Err(())),
            };
            if let Some(resolved) = received {
                self.resolve_rx = None;
                let saved = tiktok_signer::load_saved_session().map(|session| session.username);
                let label = match resolved {
                    Ok(label) if !label.is_empty() => label,
                    _ => fallback_account_label(saved.as_deref()),
                };
                self.enter_feed(Some(label), ctx);
            }
            return;
        }

        let Some((generation, rx)) = self.qr_rx.take() else {
            return;
        };
        let mut regenerate = false;
        let mut disconnected = false;
        let mut restore = false;
        loop {
            match rx.try_recv() {
                // Messages from an older attempt are dropped.
                Ok(msg) if msg.generation != generation => continue,
                Ok(msg) => {
                    if self.on_qr_msg(msg.event, ctx) {
                        regenerate = true;
                        break;
                    }
                    if self.qr_rx.is_some() || self.resolve_rx.is_some() || self.qr.is_none() {
                        // The attempt ended or handed over to another channel.
                        break;
                    }
                }
                Err(TryRecvError::Empty) => {
                    restore = true;
                    break;
                }
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }

        if regenerate {
            // The code expired: one automatic regeneration per expiry event, so an
            // unattended window keeps polling. "Show a new code" forces another.
            self.spawn_qr_worker(ctx);
        } else if restore {
            self.qr_rx = Some((generation, rx));
        } else if disconnected {
            // The worker stopped without a verdict the UI could show (crash, or
            // the lifetime cap hit between polls): offer a manual retry.
            if let Some(qr) = self.qr.as_mut() {
                if matches!(qr.stage, QrStage::Starting | QrStage::Waiting | QrStage::Scanned | QrStage::TwoFactor) {
                    qr.stage = QrStage::Error("The login helper stopped before finishing.".to_owned());
                }
            }
        }
    }

    /// Applies one worker event to the QR UI. Returns `true` when the code
    /// expired and a fresh worker should be started automatically.
    fn on_qr_msg(&mut self, event: QrEvent, ctx: &egui::Context) -> bool {
        if self.qr.is_none() {
            return false;
        }
        match event {
            QrEvent::Started { png, expires_in_secs } => {
                match build_qr_texture(&png, ctx) {
                    Ok((texture, size)) => {
                        self.qr_texture = Some((texture, size));
                        if let Some(qr) = self.qr.as_mut() {
                            qr.stage = QrStage::Waiting;
                            qr.expires_in_secs = expires_in_secs;
                            qr.started_at = Some(Instant::now());
                        }
                    }
                    Err(err) => {
                        if let Some(qr) = self.qr.as_mut() {
                            qr.stage = QrStage::Error(format!("The QR code image could not be read: {err:#}"));
                        }
                    }
                }
                false
            }
            QrEvent::StartFailed(message) => {
                if let Some(qr) = self.qr.as_mut() {
                    qr.stage = QrStage::Error(clean_error_text(&message));
                }
                false
            }
            QrEvent::Status(QrStatus::Waiting) => {
                // Still waiting; nothing to change once the code is up.
                false
            }
            QrEvent::Status(QrStatus::Scanned) => {
                if let Some(qr) = self.qr.as_mut() {
                    if !matches!(qr.stage, QrStage::Finishing) {
                        qr.stage = QrStage::Scanned;
                    }
                }
                false
            }
            QrEvent::Status(QrStatus::TwoFactorRequired) => {
                if let Some(qr) = self.qr.as_mut() {
                    qr.stage = QrStage::TwoFactor;
                    qr.code_error = None;
                    qr.verifying_code = false;
                }
                focus_two_factor_code(ctx);
                false
            }
            QrEvent::TwoFactorPrompt => {
                if let Some(qr) = self.qr.as_mut() {
                    qr.stage = QrStage::TwoFactor;
                    qr.code_error = None;
                    qr.verifying_code = false;
                }
                focus_two_factor_code(ctx);
                false
            }
            QrEvent::TwoFactorError(message) => {
                if let Some(qr) = self.qr.as_mut() {
                    qr.stage = QrStage::TwoFactor;
                    qr.code_error = Some(clean_error_text(&message));
                    qr.verifying_code = false;
                }
                focus_two_factor_code(ctx);
                false
            }
            QrEvent::TwoFactorVerifying => {
                if let Some(qr) = self.qr.as_mut() {
                    qr.stage = QrStage::Finishing;
                    qr.code_error = None;
                    qr.verifying_code = false;
                }
                false
            }
            QrEvent::Status(QrStatus::Confirmed(info)) => {
                self.confirm_login(info, ctx);
                false
            }
            QrEvent::Status(QrStatus::Expired) => {
                match self.qr.as_mut() {
                    Some(qr) if !matches!(qr.stage, QrStage::Error(_)) => qr.stage = QrStage::Expired,
                    _ => return false,
                }
                true
            }
            QrEvent::Status(QrStatus::Error(message)) => {
                // Errors, including TikTok's poll throttle, stop polling until the user acts.
                if let Some(qr) = self.qr.as_mut() {
                    qr.stage = QrStage::Error(clean_error_text(&message));
                }
                false
            }
        }
    }

    /// The QR flow confirmed and saved the session. Without a username in the
    /// reply, one `account_info()` lookup runs on a worker before entering the
    /// feed; a failed lookup still logs in, under the saved or generic label.
    fn confirm_login(&mut self, info: AccountInfo, ctx: &egui::Context) {
        let saved = tiktok_signer::load_saved_session().map(|session| session.username);
        if !info.username.trim().is_empty() {
            let label = account_label(&info, saved.as_deref());
            self.enter_feed(Some(label), ctx);
            return;
        }
        if let Some(flag) = self.qr_cancel.take() {
            flag.store(true, Ordering::SeqCst);
        }
        self.qr_rx = None;
        self.qr_code_tx = None;
        if let Some(qr) = self.qr.as_mut() {
            qr.stage = QrStage::Finishing;
        }
        let (tx, rx) = mpsc::channel();
        self.resolve_rx = Some(rx);
        let worker_saved = saved.clone();
        let worker_ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("account-info".to_owned())
            .spawn(move || {
                let label = match tiktok_signer::account_info() {
                    Ok(info) => account_label(&info, worker_saved.as_deref()),
                    Err(_) => fallback_account_label(worker_saved.as_deref()),
                };
                let _ = tx.send(label);
                worker_ctx.request_repaint();
            });
        if spawned.is_err() {
            self.resolve_rx = None;
            self.enter_feed(Some(fallback_account_label(saved.as_deref())), ctx);
        }
    }

    // ----- feed loading -----------------------------------------------------

    /// Spawns the blocking first feed load on a worker thread; the result
    /// comes back over a channel that `poll_feed` checks once per frame.
    /// Logged in, the feed starts from the signed recommend endpoint: the
    /// anonymous For You page only carries the same two generic seed videos.
    /// Logged out, those SSR seeds are the only starting point.
    fn start_fetch(&mut self, ctx: &egui::Context) {
        self.status = Status::Loading;
        self.failure = Failure::default();
        let logged_in = self.account.is_some();
        let (tx, rx) = mpsc::channel();
        self.feed_rx = Some(rx);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("feed-loader".to_owned())
            .spawn(move || {
                let result = if logged_in {
                    run_refill(None, true)
                } else {
                    RefillResult {
                        page: fetch_foryou().map(|items| RecommendPage {
                            items,
                            cursor: None,
                            has_more: true,
                        }),
                        auth_expired: false,
                    }
                };
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        if let Err(err) = spawned {
            self.feed_rx = None;
            self.set_failure(format!("Could not start the feed loader thread: {err}"), true);
        }
    }

    fn poll_feed(&mut self, ctx: &egui::Context, now: f64) {
        let Some(rx) = &self.feed_rx else {
            return;
        };
        let received = match rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(RefillResult {
                page: Err(anyhow::anyhow!(
                    "The feed loader stopped before returning anything."
                )),
                auth_expired: false,
            }),
        };
        if let Some(result) = received {
            self.feed_rx = None;
            self.on_feed(result, ctx, now);
        }
    }

    fn on_feed(&mut self, result: RefillResult, ctx: &egui::Context, now: f64) {
        // An expired session on the very first load has no playing feed to keep,
        // so it is shown as a plain feed error with Retry like any other failure.
        let RefillResult { page, auth_expired: _ } = result;
        match page {
            Ok(RecommendPage { items, .. }) if items.is_empty() => {
                self.set_failure(
                    "The feed came back empty. Try again in a moment.".to_owned(),
                    true,
                );
            }
            Ok(RecommendPage { items, cursor, has_more }) => {
                let logged_in = self.account.is_some();
                self.items = items;
                self.refill_rx = None;
                self.refill_ready_at = None;
                self.feed_state = RefillState::default();
                if logged_in {
                    // Keep the recommend feed's own page token so reaching the
                    // end of this batch continues from where it left off.
                    advance_cursor(&mut self.feed_state, cursor, has_more);
                }
                self.start_players();
                if self.status == Status::Ready && !logged_in {
                    // Grow the anonymous seed feed past its two items right away,
                    // off the UI thread.
                    self.start_refill(ctx, now);
                }
            }
            Err(err) => self.set_failure(format!("{err:#}"), true),
        }
    }

    /// Spawns one blocking paged recommend pull on a worker thread, continuing
    /// from `feed_state.cursor`. The worker wakes the UI when it finishes;
    /// `poll_refill` collects it.
    fn start_refill(&mut self, ctx: &egui::Context, now: f64) {
        if self.refill_rx.is_some()
            || self.feed_state.exhausted
            || self.reauth_needed
            || self.items.len() >= MAX_FEED_ITEMS
        {
            return;
        }
        let cursor = self.feed_state.cursor.clone();
        let logged_in = self.account.is_some();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("feed-refill".to_owned())
            .spawn(move || {
                let result = run_refill(cursor, logged_in);
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => self.refill_rx = Some(rx),
            // Retry after the error cooldown; the existing feed keeps playing.
            Err(_) => self.refill_ready_at = Some(now + REFILL_ERROR_COOLDOWN),
        }
    }

    /// Starts a refill when the user sits on the last item, none is in flight
    /// and the cooldown has elapsed.
    fn maybe_start_refill(&mut self, ctx: &egui::Context, now: f64) {
        if self.status != Status::Ready
            || self.items.is_empty()
            || self.refill_rx.is_some()
            || self.feed_state.exhausted
            || self.reauth_needed
            || self.items.len() >= MAX_FEED_ITEMS
            || self.active + 1 < self.items.len()
            || self.refill_ready_at.is_some_and(|ready| now < ready)
        {
            return;
        }
        self.start_refill(ctx, now);
    }

    /// Collects a finished refill. New items are appended and the preload slot
    /// is refreshed; the cursor advances, `has_more == false` stops refilling,
    /// and an auth failure raises the re-login banner instead of retrying.
    fn poll_refill(&mut self, now: f64) {
        let Some(rx) = &self.refill_rx else {
            return;
        };
        let received = match rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(RefillResult {
                page: Err(anyhow::anyhow!(
                    "The refill loader stopped before returning anything."
                )),
                auth_expired: false,
            }),
        };
        let Some(result) = received else {
            return;
        };
        self.refill_rx = None;

        let RefillResult { page, auth_expired } = result;
        if auth_expired {
            // Keep the current feed playing, stop refilling, and offer a new login.
            self.refill_ready_at = None;
            if self.account.is_some() {
                self.reauth_needed = true;
            }
            return;
        }

        let at_last = self.active + 1 >= self.items.len();
        match page {
            Ok(RecommendPage { items, cursor, has_more }) => {
                let page_was_empty = items.is_empty();
                let more = advance_cursor(&mut self.feed_state, cursor, has_more);
                if merge_new(&mut self.items, items) > 0 {
                    self.refill_ready_at = None;
                    self.caught_up_at = None;
                    self.assign_slots();
                    // assign_slots resumes the active player, so restore a user pause.
                    if self.paused {
                        if let Some(slot) = self.slots.get(self.active % 2) {
                            slot.player.pause(true);
                        }
                    }
                } else if !more {
                    // Nothing new and the feed said `has_more == false`: stop here.
                    self.refill_ready_at = None;
                    if at_last {
                        self.caught_up_at = Some(now);
                    }
                } else if page_was_empty {
                    // `has_more` stayed true but the page carried nothing: back off
                    // like a failure instead of spinning on an empty feed.
                    self.refill_ready_at = Some(now + REFILL_ERROR_COOLDOWN);
                } else {
                    self.refill_ready_at = Some(now + REFILL_EMPTY_COOLDOWN);
                    if at_last {
                        self.caught_up_at = Some(now);
                    }
                }
            }
            // Keep the current feed; the next attempt waits for the longer cooldown.
            Err(_) => self.refill_ready_at = Some(now + REFILL_ERROR_COOLDOWN),
        }
    }

    fn set_failure(&mut self, message: String, is_feed: bool) {
        self.failure = Failure { message, is_feed };
        self.status = Status::Error;
        self.dragging = false;
        self.drag_offset_px = 0.0;
        self.wheel_accum = 0.0;
    }

    fn retry(&mut self, ctx: &egui::Context) {
        if self.status != Status::Error {
            return;
        }
        if self.failure.is_feed {
            self.items.clear();
            self.slots.clear();
            self.refill_rx = None;
            self.refill_ready_at = None;
            self.feed_state = RefillState::default();
            self.reauth_needed = false;
            self.start_fetch(ctx);
        } else if !self.items.is_empty() {
            self.start_players();
        }
    }

    /// Creates both players. `Player::new` can fail (audio device, ffmpeg), in
    /// which case the error is shown with a Retry button instead of panicking.
    fn start_players(&mut self) {
        let mut slots = Vec::with_capacity(2);
        for _ in 0..2 {
            match Player::new(self.muted) {
                Ok(player) => {
                    player.set_volume(self.volume);
                    slots.push(Slot::new(player));
                }
                Err(err) => {
                    self.slots.clear();
                    self.set_failure(
                        format!("The video player could not start.\n{err:#}"),
                        false,
                    );
                    return;
                }
            }
        }
        self.slots = slots;
        self.active = 0;
        self.paused = false;
        self.scroll_pos = 0.0;
        self.wheel_accum = 0.0;
        self.dragging = false;
        self.drag_offset_px = 0.0;
        self.drag_vel = 0.0;
        self.caught_up_at = None;
        self.volume_control_rect = Rect::NOTHING;
        self.status = Status::Ready;
        self.assign_slots();
    }

    // ----- player slots and paging ------------------------------------------

    /// Makes the players match `active`: the active slot plays `items[active]`
    /// (resuming it), the other slot preloads `items[active + 1]` paused, or is
    /// stopped when there is no next item.
    fn assign_slots(&mut self) {
        if self.slots.len() != 2 || self.items.is_empty() {
            return;
        }
        let active = self.active;
        let active_slot = active % 2;
        let other_slot = 1 - active_slot;

        let muted = self.muted;

        let item = &self.items[active];
        let slot = &mut self.slots[active_slot];
        if slot.index != Some(active) || slot.player.last_error().is_some() {
            slot.assign(item, active);
        }
        slot.player.set_muted(muted);
        slot.player.pause(false);

        let next = active + 1;
        let next_item = self.items.get(next);
        let slot = &mut self.slots[other_slot];
        slot.player.set_muted(muted);
        match next_item {
            Some(item) => {
                if slot.index != Some(next) {
                    slot.assign(item, next);
                }
                slot.player.pause(true);
            }
            None => {
                if slot.index.is_some() || slot.texture.is_some() {
                    slot.player.stop();
                    slot.index = None;
                    slot.texture = None;
                    slot.last_seq = u64::MAX;
                }
            }
        }
    }

    fn set_active(&mut self, index: usize, now: f64) {
        let index = index.min(self.items.len().saturating_sub(1));
        if index == self.active {
            return;
        }
        self.active = index;
        self.paused = false;
        self.wheel_accum = 0.0;
        self.caught_up_at = None;
        self.assign_slots();
        // Landing on the last item of an exhausted feed shows the caught-up pill.
        if self.feed_state.exhausted && self.active + 1 >= self.items.len() {
            self.caught_up_at = Some(now);
        }
    }

    /// Moves `step` items from the active one. Moving past the last item stays
    /// put and shows the "caught up" pill.
    fn request_move(&mut self, step: i32, now: f64) {
        let last = self.items.len().saturating_sub(1) as i64;
        let raw = self.active as i64 + i64::from(step);
        if raw < 0 {
            return;
        }
        if raw > last {
            if self.caught_up_at.map_or(true, |t| now - t > 0.6) {
                self.caught_up_at = Some(now);
            }
            return;
        }
        self.set_active(raw as usize, now);
    }

    fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        for slot in &self.slots {
            slot.player.set_muted(self.muted);
        }
    }

    /// Sets the output volume (clamped to 0.0 through 1.0) on both players.
    fn set_volume(&mut self, volume: f32) {
        let volume = volume.clamp(0.0, 1.0);
        if (volume - self.volume).abs() > f32::EPSILON {
            self.volume_dirty = true;
        }
        self.volume = volume;
        for slot in &self.slots {
            slot.player.set_volume(self.volume);
        }
    }

    fn toggle_paused(&mut self) {
        self.paused = !self.paused;
        if let Some(slot) = self.slots.get(self.active % 2) {
            slot.player.pause(self.paused);
        }
    }

    /// Keeps the window content at 9:16 while the user resizes it, so videos
    /// stay uncropped. Sends a resize only when the size drifts off the ratio;
    /// maximized, full-screen and minimized windows belong to the OS.
    fn enforce_aspect(&mut self, ctx: &egui::Context, size: Vec2) {
        let (maximized, fullscreen, minimized) = ctx.input(|i| {
            let vp = i.viewport();
            (
                vp.maximized.unwrap_or(false),
                vp.fullscreen.unwrap_or(false),
                vp.minimized.unwrap_or(false),
            )
        });
        let prev = self.last_inner_size.replace(size);
        if maximized || fullscreen || minimized {
            return;
        }
        if let Some(target) = fitted_aspect_size(size, prev) {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(target));
        }
    }

    // ----- per-frame input and animation -------------------------------------

    /// Applies keyboard, drag, wheel and click input for the feed. Returns
    /// `true` when a gesture paged the feed this frame, so the same release is
    /// not also treated as a click on the video.
    fn handle_input(&mut self, ctx: &egui::Context, rect: Rect, dt: f32, now: f64) -> bool {
        let page_h = rect.height().max(1.0);
        let mut paged = false;

        // The comments sheet owns the pointer and the keyboard while it is open,
        // and a focused text box must receive every key the user types.
        let sheet_open = self.comments.is_some();
        let typing = ctx.memory(|m| m.focused().is_some());
        let block_keys = sheet_open || typing;
        let panel = self.comments.as_ref().map_or(Rect::NOTHING, |c| c.panel_rect);
        let volume_rect = self.volume_control_rect;

        let (actions, wheel_pages, pointer) = ctx.input(|i| {
            let mut actions = Vec::new();
            let mut wheel_pages = 0.0f32;
            for event in &i.events {
                // Only fresh key presses: key repeat would skip through the feed.
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    ..
                } = event
                {
                    if block_keys {
                        continue;
                    }
                    let action = match key {
                        egui::Key::ArrowDown | egui::Key::J => Some(Action::Next),
                        egui::Key::ArrowUp | egui::Key::K => Some(Action::Prev),
                        egui::Key::Home => Some(Action::First),
                        egui::Key::End => Some(Action::Last),
                        egui::Key::Space => Some(Action::TogglePause),
                        egui::Key::M => Some(Action::ToggleMute),
                        _ => None,
                    };
                    if let Some(action) = action {
                        actions.push(action);
                    }
                } else if let egui::Event::MouseWheel { unit, delta, .. } = event {
                    // Raw events, not egui's smoothed scroll delta: smoothing
                    // spreads one notch thin enough to fall under any sane
                    // per-page threshold. While the comments sheet is open the
                    // wheel scrolls its list instead of the feed.
                    if sheet_open {
                        continue;
                    }
                    wheel_pages += wheel_delta_pages(*unit, delta.y);
                }
            }
            let pointer = PointerFrame {
                pressed: i.pointer.primary_pressed(),
                down: i.pointer.primary_down(),
                released: i.pointer.primary_released(),
                pos: i.pointer.latest_pos(),
                velocity_y: i.pointer.velocity().y,
            };
            (actions, wheel_pages, pointer)
        });

        let pointer_in_ui = pointer.pos.is_some_and(|p| {
            volume_rect.contains(p)
                || self.update_banner_rect.contains(p)
                || rects_contain(&self.interact_controls_rects, p)
                || panel.contains(p)
        });

        for action in actions {
            match action {
                Action::Next => self.request_move(1, now),
                Action::Prev => self.request_move(-1, now),
                Action::First => self.set_active(0, now),
                Action::Last => self.set_active(self.items.len().saturating_sub(1), now),
                Action::TogglePause => self.toggle_paused(),
                Action::ToggleMute => self.toggle_mute(),
            }
        }

        // Pointer drag: the page follows the pointer while held, and snaps to
        // the neighbouring item on release if dragged far enough or flicked.
        if pointer.pressed {
            self.dragging = false;
            self.drag_offset_px = 0.0;
            self.drag_vel = 0.0;
            // A press on the volume control, the interaction controls or the
            // comments sheet drives those, not the pager.
            if let Some(pos) = pointer.pos.filter(|_| !sheet_open && !pointer_in_ui) {
                self.dragging = true;
                self.drag_origin_y = pos.y;
            }
        }
        if self.dragging {
            if pointer.down {
                if let Some(pos) = pointer.pos {
                    self.drag_offset_px = pos.y - self.drag_origin_y;
                }
                // Ignore pre-click pointer speed: a click on its own is never a flick.
                self.drag_vel = if self.drag_offset_px.abs() > 6.0 {
                    pointer.velocity_y
                } else {
                    0.0
                };
            } else if pointer.released {
                if let Some(pos) = pointer.pos {
                    self.drag_offset_px = pos.y - self.drag_origin_y;
                }
                let vel = self.drag_vel;
                // Dragging up (negative offset) moves forward to the next item.
                let moved_pages = -self.drag_offset_px / page_h;
                let step = if moved_pages > DRAG_COMMIT_PAGES || vel < -FLICK_VELOCITY {
                    1
                } else if moved_pages < -DRAG_COMMIT_PAGES || vel > FLICK_VELOCITY {
                    -1
                } else {
                    0
                };
                self.dragging = false;
                self.drag_offset_px = 0.0;
                self.drag_vel = 0.0;
                if step != 0 {
                    paged = true;
                    self.request_move(step, now);
                }
            } else {
                // The release happened outside the window; cancel the drag.
                self.dragging = false;
                self.drag_offset_px = 0.0;
                self.drag_vel = 0.0;
            }
        }

        // Mouse wheel / trackpad scroll, accumulated in pages until a whole page
        // is reached: one wheel notch moves one video. Leftover fractions decay
        // between gestures so they never add up to a surprise page later.
        if wheel_pages != 0.0 {
            if !self.dragging {
                // Scrolling down (negative delta) moves to the next item.
                self.wheel_accum += -wheel_pages;
            }
        } else if self.wheel_accum != 0.0 {
            self.wheel_accum *= (-dt * 12.0).exp();
            if self.wheel_accum.abs() < 0.005 {
                self.wheel_accum = 0.0;
            }
        }
        if !self.dragging && self.wheel_accum.abs() >= 1.0 {
            let step = self.wheel_accum.trunc() as i32;
            self.wheel_accum = 0.0;
            paged = true;
            self.request_move(step, now);
        }
        paged
    }

    /// Moves `scroll_pos` toward the active page, or follows the drag gesture.
    fn update_scroll(&mut self, dt: f32, page_h: f32) {
        let target = self.active as f32;
        if self.dragging {
            let last = self.items.len().saturating_sub(1) as f32;
            let raw = target - self.drag_offset_px / page_h.max(1.0);
            self.scroll_pos = if raw < 0.0 {
                raw * EDGE_RESISTANCE
            } else if raw > last {
                last + (raw - last) * EDGE_RESISTANCE
            } else {
                raw
            };
        } else {
            let k = 1.0 - (-dt * SCROLL_SMOOTHING).exp();
            self.scroll_pos += (target - self.scroll_pos) * k;
            if (target - self.scroll_pos).abs() < 0.0005 {
                self.scroll_pos = target;
            }
        }
    }

    /// Pulls new frames from both players. The active player is polled every
    /// frame; the preloaded player is polled only while pages are moving, where
    /// its frame can become visible. `take_frame` is the only non-blocking call.
    fn upload_frames(&mut self, ctx: &egui::Context, moving: bool) {
        const OPTIONS: TextureOptions = TextureOptions::LINEAR;
        let active_slot = self.active % 2;
        for (slot_i, slot) in self.slots.iter_mut().enumerate() {
            if slot_i != active_slot && !moving {
                continue;
            }
            let Some(index) = slot.index else {
                continue;
            };
            let Some(frame) = slot.player.take_frame() else {
                continue;
            };
            let w = frame.width as usize;
            let h = frame.height as usize;
            if w == 0 || h == 0 || frame.rgba.len() != w * h * 4 {
                continue;
            }
            let holds_current = slot.texture.as_ref().is_some_and(|(ti, _)| *ti == index);
            if holds_current && frame.seq == slot.last_seq {
                continue;
            }
            let image = egui::ColorImage::from_rgba_unmultiplied([w, h], frame.rgba.as_slice());
            if holds_current {
                if let Some((_, handle)) = slot.texture.as_mut() {
                    handle.set(image, OPTIONS);
                }
            } else {
                let handle = ctx.load_texture(format!("video-{slot_i}-{index}"), image, OPTIONS);
                slot.texture = Some((index, handle));
            }
            slot.last_seq = frame.seq;
        }
    }

    // ----- painting ----------------------------------------------------------

    /// Paints the pager. Returns `true` when the bare video area was clicked
    /// (not a drag, a scroll, or the chrome on top of it).
    fn paint_ready(&self, ui: &egui::Ui, rect: Rect, now: f64) -> (bool, ChromeAction) {
        // Registered before the chrome and banner widgets so those sit on top in
        // egui's hit test and take their own clicks.
        let click = ui.interact(rect, egui::Id::unique("feed-click-surface"), egui::Sense::click());
        let painter = ui.painter().clone();
        painter.rect_filled(rect, 0.0, Color32::BLACK);
        let mut action = ChromeAction::default();
        if self.items.is_empty() || self.slots.is_empty() {
            return (false, action);
        }

        let page_h = rect.height();
        let scroll = self.scroll_pos;
        let first = ((scroll - 1.0).floor().max(0.0)) as usize;
        let last_visible = ((scroll + 1.0).ceil().max(0.0) as usize).min(self.items.len() - 1);

        for index in first..=last_visible {
            let top = rect.top() + (index as f32 - scroll) * page_h;
            let page = Rect::from_min_size(pos2(rect.left(), top), vec2(rect.width(), page_h));
            if page.bottom() <= rect.top() + 0.5 || page.top() >= rect.bottom() - 0.5 {
                continue;
            }
            let page_painter = painter.with_clip_rect(page.intersect(rect));
            let slot = self.slots.get(index % 2);
            let texture = slot
                .and_then(|s| s.texture.as_ref())
                .filter(|(tex_index, _)| *tex_index == index);
            match texture {
                Some((_, handle)) => paint_cover(&page_painter, handle, page),
                None => {
                    page_painter.rect_filled(page, 0.0, Color32::from_rgb(9, 9, 12));
                }
            }
            if index == self.active {
                self.paint_page_overlay(ui, &page_painter, page, &self.items[index], slot);
                self.paint_interaction_row(ui, &page_painter, page, &self.items[index], now, &mut action);
            }
        }

        self.paint_caught_up(&painter, rect, now);
        // A click that landed on the interaction chrome belongs to those widgets,
        // even on the frame before their rect was refreshed.
        let over_ui = |p: Pos2| {
            self.update_banner_rect.contains(p)
                || rects_contain(&self.interact_controls_rects, p)
                || self.comments.as_ref().is_some_and(|c| c.panel_rect.contains(p))
        };
        let clicked = click.clicked() && !click.interact_pointer_pos().is_some_and(over_ui);
        (clicked, action)
    }

    /// Like, Comments, Save and Share for the active page, stacked on a right-hand
    /// rail like the mobile app. Like/Comments/Save are dimmed and inert until
    /// interactions are turned on, and hidden while browsing without a session.
    /// Share only copies a `tnktok` link locally, so it is always enabled.
    #[allow(clippy::too_many_arguments)]
    fn paint_interaction_row(
        &self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        page: Rect,
        item: &FeedItem,
        now: f64,
        action: &mut ChromeAction,
    ) {
        let cells = interact_rail_cells(page);
        if self.account.is_some() {
            let enabled = self.interact_on;

            let like_label = if item.digged { "Liked" } else { "Like" };
            if paint_rail_button(
                ui,
                painter,
                egui::Id::unique(("interact-like", &item.id)),
                cells[0],
                RowIcon::Heart,
                like_label,
                Some(item.likes),
                item.digged,
                enabled,
                self.like_pending.is_some(),
            ) {
                action.like = true;
            }

            if paint_rail_button(
                ui,
                painter,
                egui::Id::unique(("interact-comments", &item.id)),
                cells[1],
                RowIcon::Comment,
                "Comments",
                Some(item.comments),
                self.comments.as_ref().is_some_and(|c| c.item_id == item.id),
                enabled,
                false,
            ) {
                action.comments = true;
            }

            let save_label = if item.collected { "Saved" } else { "Save" };
            if paint_rail_button(
                ui,
                painter,
                egui::Id::unique(("interact-save", &item.id)),
                cells[2],
                RowIcon::Bookmark,
                save_label,
                None,
                item.collected,
                enabled,
                self.collect_pending.is_some(),
            ) {
                action.save = true;
            }
        }

        let just_copied = self
            .copied_at
            .as_ref()
            .is_some_and(|(id, t)| *id == item.id && now - *t < COPIED_SHOW_SECS);
        let (share_label, share_count) = if just_copied {
            ("Copied", None)
        } else if item.shares > 0 {
            ("Share", Some(item.shares))
        } else {
            ("Share", None)
        };
        if paint_rail_button(
            ui,
            painter,
            egui::Id::unique(("interact-share", &item.id)),
            cells[3],
            RowIcon::Share,
            share_label,
            share_count,
            just_copied,
            true,
            false,
        ) {
            action.share = true;
        }
    }

    /// Top-left pills over the feed: the account chip and its "Log out" pill
    /// when logged in, plus the interactions toggle and its opt-in notice. The
    /// volume control (speaker icon that expands into a slider on hover, click
    /// to mute) sits at the top right, under the page counter.
    fn paint_feed_chrome(&mut self, ui: &egui::Ui, rect: Rect) -> ChromeAction {
        let top_y = rect.top() + 14.0;
        let mut x = rect.left() + 12.0;
        let pill_fg = Color32::from_gray(238);
        let pill_bg = Color32::from_black_alpha(120);
        let mut action = ChromeAction::default();
        let mut controls: Vec<Rect> = Vec::new();
        let mut top_controls_bottom = top_y;

        if let Some(label) = self.account.clone() {
            let chip = paint_pill(
                ui.painter(),
                pos2(x, top_y),
                Align2::LEFT_TOP,
                &label,
                FontId::proportional(12.0),
                pill_fg,
                pill_bg,
            );
            x = chip.right() + 6.0;
            let (logout_rect, clicked) = paint_button(
                ui,
                egui::Id::unique("feed-logout"),
                pos2(x, top_y),
                Align2::LEFT_TOP,
                0.0,
                0.0,
                vec2(9.0, 4.0),
                "Log out",
                FontId::proportional(12.0),
                pill_fg,
                pill_bg,
                Color32::from_black_alpha(200),
            );
            action.logout = clicked;
            controls.push(logout_rect);
            top_controls_bottom = top_controls_bottom.max(logout_rect.bottom());

            // Interactions toggle under the account row. Off is the default for
            // every session, and turning on goes through the notice below.
            let toggle_label = if self.interact_on {
                "Turn off interactions"
            } else {
                "Turn on interactions"
            };
            let (toggle_rect, toggled) = paint_button(
                ui,
                egui::Id::unique("feed-interact-toggle"),
                pos2(rect.left() + 12.0, top_y + 30.0),
                Align2::LEFT_TOP,
                0.0,
                0.0,
                vec2(9.0, 4.0),
                toggle_label,
                FontId::proportional(12.0),
                if self.interact_on {
                    Color32::from_rgb(255, 200, 210)
                } else {
                    pill_fg
                },
                pill_bg,
                Color32::from_black_alpha(200),
            );
            controls.push(toggle_rect);
            top_controls_bottom = top_controls_bottom.max(toggle_rect.bottom());
            if toggled {
                if self.interact_on {
                    action.turn_interact_off = true;
                } else {
                    action.open_interact_confirm = true;
                }
            }

            if self.interact_confirm && !self.interact_on {
                let text_color = Color32::from_rgb(244, 236, 224);
                let wrap = (rect.width() - 24.0 - 24.0).max(160.0);
                let msg = layout_capped(
                    ui.painter(),
                    "Likes, favourites and comments are sent to TikTok as your account. Try them on a spare account first.",
                    &FontId::proportional(12.5),
                    text_color,
                    wrap,
                    5,
                );
                let pad = vec2(12.0, 10.0);
                let gap = 8.0;
                let btn_pad = vec2(12.0, 5.0);
                let btn_font = FontId::proportional(12.5);
                let on_w = 84.0;
                let on_h = 28.0;
                let card_w = (msg.size().x.max(on_w * 2.0 + 8.0) + pad.x * 2.0)
                    .min(rect.width() - 24.0);
                let card_h = pad.y * 2.0 + msg.size().y + gap + on_h;
                let card = Rect::from_min_size(
                    pos2(rect.left() + 12.0, toggle_rect.bottom() + 8.0),
                    vec2(card_w, card_h),
                );
                let painter = ui.painter();
                painter.rect_filled(
                    card,
                    CornerRadius::same(12),
                    Color32::from_rgba_unmultiplied(30, 30, 36, 244),
                );
                painter.rect_stroke(
                    card,
                    CornerRadius::same(12),
                    egui::Stroke::new(1.0, Color32::from_gray(72)),
                    egui::StrokeKind::Inside,
                );
                painter.galley(
                    pos2(card.left() + pad.x, card.top() + pad.y),
                    msg.clone(),
                    text_color,
                );
                let btn_y = card.top() + pad.y + msg.size().y + gap;
                let (on_rect, on_clicked) = paint_button(
                    ui,
                    egui::Id::unique("interact-confirm-on"),
                    pos2(card.left() + pad.x, btn_y),
                    Align2::LEFT_TOP,
                    on_w,
                    on_h,
                    btn_pad,
                    "Turn on",
                    btn_font.clone(),
                    Color32::WHITE,
                    ACCENT,
                    ACCENT_HOVER,
                );
                let (cancel_rect, cancel_clicked) = paint_button(
                    ui,
                    egui::Id::unique("interact-confirm-cancel"),
                    pos2(on_rect.right() + 8.0, btn_y),
                    Align2::LEFT_TOP,
                    on_w,
                    on_h,
                    btn_pad,
                    "Cancel",
                    btn_font,
                    Color32::from_gray(230),
                    SECONDARY_BG,
                    SECONDARY_HOVER,
                );
                controls.push(card);
                controls.push(on_rect);
                controls.push(cancel_rect);
                top_controls_bottom = top_controls_bottom.max(card.bottom());
                if on_clicked {
                    self.interact_on = true;
                    self.interact_confirm = false;
                    self.interact_error = None;
                } else if cancel_clicked {
                    self.interact_confirm = false;
                }
            }

            if self.interact_on && self.interact_confirm {
                self.interact_confirm = false;
            }

            if let Some(err) = self.interact_error.clone() {
                let wrap = (rect.width() - 24.0).max(120.0);
                let galley = layout_capped(
                    ui.painter(),
                    &err,
                    &FontId::proportional(12.0),
                    Color32::from_rgb(236, 150, 150),
                    wrap,
                    2,
                );
                let y = top_controls_bottom + 6.0;
                ui.painter().galley(
                    pos2(rect.left() + 12.0, y),
                    galley.clone(),
                    Color32::from_rgb(236, 150, 150),
                );
                let err_rect = Rect::from_min_size(pos2(rect.left() + 12.0, y), galley.size());
                controls.push(err_rect);
            }

            // Live rail cells take their own clicks and drags, like the old row did.
            if self.interact_on {
                for cell in &interact_rail_cells(rect)[..3] {
                    controls.push(*cell);
                }
            }
        }

        // The Share cell is always active (copies a tnktok link locally).
        controls.push(interact_rail_cells(rect)[3]);

        self.interact_controls_rects = controls;
        self.paint_volume_control(ui, rect, top_y);
        action
    }

    /// Speaker icon under the page counter. Hovering it expands the pill
    /// leftwards to show the volume slider; leaving collapses it back. Clicking
    /// the speaker (or pressing M) toggles mute. The slider rect never moves, so
    /// dragging keeps working while the pill is open.
    fn paint_volume_control(&mut self, ui: &egui::Ui, rect: Rect, top_y: f32) {
        let ctx = ui.ctx();
        let dt = ctx.input(|i| i.stable_dt).clamp(0.001, 0.1);
        let anchor = pos2(rect.right() - 12.0, top_y + 32.0);

        // Hover is tested against last frame's painted control so the pill stays
        // open while the pointer crosses from the speaker onto the slider, and
        // collapses as soon as it leaves the open pill.
        let hovered = ctx
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|p| self.volume_control_rect.contains(p));

        // The slider only takes input once the pill is fully open, so its hidden
        // area over the video never swallows a click meant to pause.
        let (open_pill, speaker, slider) = volume_layout(anchor, 1.0);
        let slider_resp = (self.volume_expand >= 0.999).then(|| {
            let hit = Rect::from_min_max(open_pill.min, pos2(speaker.left(), open_pill.bottom()));
            ui.interact(hit, egui::Id::unique("feed-volume"), egui::Sense::click_and_drag())
        });
        let slider_active = slider_resp
            .as_ref()
            .is_some_and(|r| r.dragged() || r.is_pointer_button_down_on());
        let new_volume = slider_resp
            .as_ref()
            .filter(|r| slider_active || r.clicked())
            .and_then(|r| r.interact_pointer_pos())
            .map(|p| ((p.x - slider.left()) / slider.width()).clamp(0.0, 1.0));

        let target = if hovered || slider_active { 1.0 } else { 0.0 };
        let before = self.volume_expand;
        let step = dt / VOLUME_EXPAND_SECS;
        self.volume_expand = if self.volume_expand < target {
            (self.volume_expand + step).min(target)
        } else {
            (self.volume_expand - step).max(target)
        };
        if self.volume_expand != before {
            ctx.request_repaint_after(REPAINT_FRAME);
        }

        let (pill, speaker_now, _) = volume_layout(anchor, self.volume_expand);
        self.volume_control_rect = pill;
        let speaker_resp = ui.interact(speaker_now, egui::Id::unique("feed-speaker"), egui::Sense::click());

        let painter = ui.painter();
        let radius = (SPEAKER_H * 0.5).round() as u8;
        let pill_bg = if hovered || slider_active {
            Color32::from_black_alpha(170)
        } else {
            Color32::from_black_alpha(120)
        };
        painter.rect_filled(pill, CornerRadius::same(radius), pill_bg);

        // Slider track, revealed as the pill grows leftwards; clipped so the
        // track never spills onto the video while collapsed.
        let shown = new_volume.unwrap_or(self.volume).clamp(0.0, 1.0);
        let active = slider_active || slider_resp.as_ref().is_some_and(|r| r.hovered());
        paint_volume_slider(&painter.with_clip_rect(pill), slider, shown, active);

        let waves = if self.volume > 0.66 {
            2
        } else if self.volume > 0.001 {
            1
        } else {
            0
        };
        paint_speaker_icon(painter, speaker_now.center(), Color32::from_gray(240), self.muted, waves);

        if let Some(volume) = new_volume {
            self.set_volume(volume);
        }
        // Save once the drag ends (or right after a click on the track), not every frame.
        if self.volume_dirty && !slider_active {
            self.volume_dirty = false;
            if let Err(err) = save_settings(&Settings { volume: self.volume }) {
                eprintln!("doomscroll: could not save settings: {err:#}");
            }
        }
        if speaker_resp.clicked() {
            self.toggle_mute();
        }
        if speaker_resp.hovered() || active || (hovered && self.volume_expand > 0.0) {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }

    /// Non-modal banner over the feed when the saved session stopped verifying.
    /// Returns `true` when "Log in again" was clicked.
    fn paint_reauth_banner(&self, ui: &egui::Ui, rect: Rect) -> bool {
        let painter = ui.painter();
        let pad = vec2(16.0, 12.0);
        let gap = 10.0;
        let wrap = (rect.width() - 24.0 - pad.x * 2.0).max(160.0);
        let text_color = Color32::from_rgb(250, 232, 214);
        let msg = layout_capped(
            painter,
            "Session expired. Log in again to keep your feed going.",
            &FontId::proportional(13.5),
            text_color,
            wrap,
            3,
        );
        let button_font = FontId::proportional(13.0);
        let button_pad = vec2(14.0, 7.0);
        let button_text = "Log in again";
        let button_galley = painter.layout_no_wrap(button_text.to_owned(), button_font.clone(), Color32::WHITE);
        let button_w = (button_galley.size().x + button_pad.x * 2.0).max(132.0);
        let button_h = (button_galley.size().y + button_pad.y * 2.0).max(32.0);
        let card_w = (msg.size().x.max(button_w) + pad.x * 2.0).min(rect.width() - 24.0);
        let card_h = pad.y * 2.0 + msg.size().y + gap + button_h;
        let card = Rect::from_min_size(
            pos2(rect.center().x - card_w * 0.5, rect.top() + 52.0),
            vec2(card_w, card_h),
        );

        painter.rect_filled(card, CornerRadius::same(14), Color32::from_rgba_unmultiplied(44, 30, 24, 238));
        painter.rect_stroke(
            card,
            CornerRadius::same(14),
            egui::Stroke::new(1.0, Color32::from_rgb(140, 92, 62)),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            pos2(card.center().x - msg.size().x * 0.5, card.top() + pad.y),
            msg.clone(),
            text_color,
        );
        let (_, clicked) = paint_button(
            ui,
            egui::Id::unique("reauth-login-again"),
            pos2(card.center().x, card.top() + pad.y + msg.size().y + gap),
            Align2::CENTER_TOP,
            132.0,
            button_h,
            button_pad,
            button_text,
            button_font,
            Color32::WHITE,
            ACCENT,
            ACCENT_HOVER,
        );
        clicked
    }

    /// Text and status pills for the active page, drawn straight over the video
    /// with a per-line shadow and no background fade.
    fn paint_page_overlay(
        &self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        page: Rect,
        item: &FeedItem,
        slot: Option<&Slot>,
    ) {
        let frame_index = self.active;
        let has_frame = slot
            .and_then(|s| s.texture.as_ref())
            .is_some_and(|(tex_index, _)| *tex_index == frame_index);

        if !has_frame {
            let center = page.center();
            let spinner_rect =
                Rect::from_center_size(pos2(center.x, center.y - 14.0), Vec2::splat(30.0));
            egui::Spinner::new()
                .size(30.0)
                .color(Color32::from_gray(220))
                .paint_at(ui, spinner_rect);
            painter.text(
                pos2(center.x, center.y + 16.0),
                Align2::CENTER_CENTER,
                "Loading video…",
                FontId::proportional(14.0),
                Color32::from_gray(200),
            );
        }

        // Playback errors are reported in the text block and never stop the app.
        let error = slot
            .filter(|s| s.index == Some(frame_index))
            .and_then(|s| s.player.last_error())
            .filter(|msg| !msg.trim().is_empty());

        let pad_x = 16.0;
        let left = page.left() + pad_x;
        // Caption and stats stop short of the right-hand interaction rail.
        let rail_inset = if self.account.is_some() { INTERACT_RAIL_INSET } else { 0.0 };
        let wrap = (page.width() - pad_x * 2.0 - rail_inset).max(40.0);
        let white = Color32::from_rgb(246, 246, 248);

        let author_text = match (item.author.trim(), item.nickname.trim()) {
            ("", "") => String::new(),
            ("", nick) => nick.to_owned(),
            (author, "") => format!("@{author}"),
            (author, nick) => format!("@{author} · {nick}"),
        };
        let author = (!author_text.is_empty()).then(|| {
            layout_capped(
                painter,
                &author_text,
                &FontId::proportional(17.0),
                white,
                wrap,
                1,
            )
        });
        let caption_text = item.desc.trim();
        let caption = (!caption_text.is_empty()).then(|| {
            layout_capped(
                painter,
                caption_text,
                &FontId::proportional(14.5),
                Color32::from_gray(236),
                wrap,
                4,
            )
        });
        let music_text = item.music_title.trim();
        // Plain ASCII labels: guaranteed glyphs in egui's bundled fonts.
        let music = (!music_text.is_empty()).then(|| {
            layout_capped(
                painter,
                &format!("Music: {music_text}"),
                &FontId::proportional(13.0),
                Color32::from_gray(176),
                wrap,
                1,
            )
        });
        let stats_text = format!(
            "Likes {}   Comments {}   Shares {}   Plays {}",
            compact(item.likes),
            compact(item.comments),
            compact(item.shares),
            compact(item.plays)
        );
        let stats = layout_capped(
            painter,
            &stats_text,
            &FontId::proportional(12.5),
            Color32::from_gray(208),
            wrap,
            2,
        );
        let error_color = Color32::from_rgb(228, 140, 140);
        let error_galley = error.as_deref().map(|msg| {
            layout_capped(
                painter,
                &format!("Playback problem: {}", msg.trim()),
                &FontId::proportional(12.5),
                error_color,
                wrap,
                2,
            )
        });

        // Reading order, top to bottom, with the gap that follows each line.
        let mut lines: Vec<(Arc<Galley>, Color32, f32)> = Vec::with_capacity(5);
        if let Some(galley) = author {
            lines.push((galley, Color32::from_black_alpha(170), 6.0));
        }
        if let Some(galley) = caption {
            lines.push((galley, Color32::from_black_alpha(150), 6.0));
        }
        if let Some(galley) = music {
            lines.push((galley, Color32::from_black_alpha(140), 8.0));
        }
        lines.push((stats, Color32::from_black_alpha(140), 6.0));
        if let Some(galley) = error_galley {
            lines.push((galley, error_color, 0.0));
        }

        let bottom_pad = 22.0;
        let content_h: f32 = lines.iter().map(|(g, _, gap)| g.size().y + gap).sum();
        let content_top = page.bottom() - bottom_pad - content_h;

        let mut y = content_top;
        for (galley, shadow, gap) in &lines {
            painter.galley_with_override_text_color(
                pos2(left + 0.6, y + 1.6),
                galley.clone(),
                *shadow,
            );
            painter.galley(pos2(left, y), galley.clone(), white);
            y += galley.size().y + gap;
        }

        // Top pills: page counter on the right, pause state in the centre. The
        // account chip and "Log out" on the left, and the speaker under the
        // counter, are painted by `paint_feed_chrome` so they can take clicks.
        let top_y = page.top() + 14.0;
        let pill_fg = Color32::from_gray(238);
        let pill_bg = Color32::from_black_alpha(120);
        paint_pill(
            painter,
            pos2(page.right() - 12.0, top_y),
            Align2::RIGHT_TOP,
            &format!("{} / {}", self.active + 1, self.items.len()),
            FontId::proportional(12.0),
            pill_fg,
            pill_bg,
        );
        if self.paused {
            paint_pill(
                painter,
                pos2(page.center().x, top_y),
                Align2::CENTER_TOP,
                "PAUSED",
                FontId::proportional(11.0),
                pill_fg,
                pill_bg,
            );
        }
    }

    fn paint_caught_up(&self, painter: &egui::Painter, rect: Rect, now: f64) {
        let Some(start) = self.caught_up_at else {
            return;
        };
        let age = (now - start).max(0.0);
        let fade = if age < HINT_FADE_IN {
            (age / HINT_FADE_IN) as f32
        } else if age <= HINT_HOLD {
            1.0
        } else {
            ((HINT_TOTAL - age) / (HINT_TOTAL - HINT_HOLD)).clamp(0.0, 1.0) as f32
        };
        if fade <= 0.0 {
            return;
        }
        paint_pill(
            painter,
            pos2(rect.center().x, rect.bottom() - 28.0),
            Align2::CENTER_BOTTOM,
            "You're all caught up",
            FontId::proportional(13.0),
            Color32::from_white_alpha((242.0 * fade) as u8),
            Color32::from_black_alpha((200.0 * fade) as u8),
        );
    }
}

impl App {
    // ----- interactions: likes, favourites, comments --------------------------

    /// Runs one interaction request on a named worker thread. Returns `false`
    /// when the thread could not be started, so the caller can clear its
    /// pending flags instead of waiting forever.
    fn spawn_interaction<F>(&self, ctx: &egui::Context, name: &'static str, work: F) -> bool
    where
        F: FnOnce() -> InteractionEvent + Send + 'static,
    {
        let tx = self.interact_tx.clone();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let event = work();
                let _ = tx.send(event);
                ctx.request_repaint();
            })
            .is_ok()
    }

    fn toggle_like(&mut self, ctx: &egui::Context) {
        if !self.interact_on || self.like_pending.is_some() {
            return;
        }
        let Some(item) = self.items.get_mut(self.active) else {
            return;
        };
        if item.id.is_empty() {
            self.interact_error = Some("This item has no id, so it cannot be liked.".to_owned());
            return;
        }
        // Optimistic: show the new state at once; roll back if TikTok says no.
        let on = !item.digged;
        item.digged = on;
        item.likes = if on {
            item.likes.saturating_add(1)
        } else {
            item.likes.saturating_sub(1)
        };
        let item_id = item.id.clone();
        let author = item.author.clone();
        let worker_id = item_id.clone();
        self.like_pending = Some(item_id.clone());
        self.interact_error = None;
        let started = self.spawn_interaction(ctx, "like", move || {
            let (outcome, auth_expired) = action_result(set_digg(&worker_id, &author, on));
            InteractionEvent::Like {
                item_id: worker_id,
                on,
                outcome,
                auth_expired,
            }
        });
        if !started {
            self.like_pending = None;
            rollback_like(&mut self.items, &item_id, on);
            self.interact_error = Some("Could not start the like request.".to_owned());
        }
    }

    fn toggle_save(&mut self, ctx: &egui::Context) {
        if !self.interact_on || self.collect_pending.is_some() {
            return;
        }
        let Some(item) = self.items.get_mut(self.active) else {
            return;
        };
        if item.id.is_empty() {
            self.interact_error = Some("This item has no id, so it cannot be saved.".to_owned());
            return;
        }
        if item.sec_uid.is_empty() {
            self.interact_error =
                Some("This item has no author id, so it cannot be saved.".to_owned());
            return;
        }
        let on = !item.collected;
        item.collected = on;
        let item_id = item.id.clone();
        let sec_uid = item.sec_uid.clone();
        let author = item.author.clone();
        let worker_id = item_id.clone();
        self.collect_pending = Some(item_id.clone());
        self.interact_error = None;
        let started = self.spawn_interaction(ctx, "save", move || {
            let (outcome, auth_expired) = action_result(set_collect(&worker_id, &sec_uid, &author, on));
            InteractionEvent::Collect {
                item_id: worker_id,
                on,
                outcome,
                auth_expired,
            }
        });
        if !started {
            self.collect_pending = None;
            rollback_save(&mut self.items, &item_id, on);
            self.interact_error = Some("Could not start the save request.".to_owned());
        }
    }

    fn toggle_comments(&mut self, ctx: &egui::Context) {
        if let Some(open) = &self.comments {
            if self.items.get(self.active).is_some_and(|i| i.id == open.item_id) {
                self.comments = None;
                return;
            }
        }
        let Some(item) = self.items.get(self.active) else {
            return;
        };
        if item.id.is_empty() {
            self.interact_error =
                Some("This item has no id, so its comments cannot be opened.".to_owned());
            return;
        }
        self.comments = Some(CommentsUi::new(item.id.clone()));
        self.request_comments(ctx, false);
    }

    /// Fetches one page of comments for the open sheet: the first page when
    /// `append` is false, or the next page using the saved cursor.
    fn request_comments(&mut self, ctx: &egui::Context, append: bool) {
        let Some(comments) = self.comments.as_mut() else {
            return;
        };
        if comments.loading {
            return;
        }
        if append && (!comments.has_more || comments.cursor.is_empty()) {
            return;
        }
        let Some(item) = self.items.get(self.active).filter(|i| i.id == comments.item_id) else {
            return;
        };
        let item_id = item.id.clone();
        let author = item.author.clone();
        let cursor = if append {
            comments.cursor.clone()
        } else {
            "0".to_owned()
        };
        comments.loading = true;
        comments.error = None;
        let started = self.spawn_interaction(ctx, "comments", move || {
            let (page, auth_expired) = match fetch_comments(&item_id, &author, &cursor) {
                Ok(page) => (Ok(page), false),
                Err(err) => {
                    let auth_expired =
                        err.downcast_ref::<tiktok_signer::SessionExpired>().is_some();
                    (Err(format!("{err:#}")), auth_expired)
                }
            };
            InteractionEvent::Comments {
                item_id,
                append,
                page,
                auth_expired,
            }
        });
        if !started {
            if let Some(state) = self.comments.as_mut() {
                state.loading = false;
                state.error = Some("Could not start the comments request.".to_owned());
            }
        }
    }

    fn post_comment(&mut self, ctx: &egui::Context) {
        let Some(comments) = self.comments.as_mut() else {
            return;
        };
        if comments.sending {
            return;
        }
        let text = comments.draft.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let Some(item) = self.items.get(self.active).filter(|i| i.id == comments.item_id) else {
            return;
        };
        let item_id = item.id.clone();
        let author = item.author.clone();
        comments.sending = true;
        comments.send_error = None;
        let started = self.spawn_interaction(ctx, "comment-post", move || {
            let (cid, auth_expired) = match publish_comment(&item_id, &author, &text) {
                Ok(cid) => (Ok(cid), false),
                Err(err) => {
                    let auth_expired =
                        err.downcast_ref::<tiktok_signer::SessionExpired>().is_some();
                    (Err(format!("{err:#}")), auth_expired)
                }
            };
            InteractionEvent::CommentPosted {
                item_id,
                text,
                cid,
                auth_expired,
            }
        });
        if !started {
            if let Some(state) = self.comments.as_mut() {
                state.sending = false;
                state.send_error = Some("Could not start the comment request.".to_owned());
            }
        }
    }

    fn poll_interactions(&mut self) {
        while let Ok(event) = self.interact_rx.try_recv() {
            self.apply_interaction(event);
        }
    }

    fn apply_interaction(&mut self, event: InteractionEvent) {
        match event {
            InteractionEvent::Like {
                item_id,
                on,
                outcome,
                auth_expired,
            } => {
                if self.like_pending.as_deref() == Some(item_id.as_str()) {
                    self.like_pending = None;
                }
                if let Err(msg) = outcome {
                    rollback_like(&mut self.items, &item_id, on);
                    self.interact_error = Some(format!("Could not like: {}", short_text(&msg, 160)));
                    if auth_expired {
                        self.reauth_needed = true;
                    }
                }
            }
            InteractionEvent::Collect {
                item_id,
                on,
                outcome,
                auth_expired,
            } => {
                if self.collect_pending.as_deref() == Some(item_id.as_str()) {
                    self.collect_pending = None;
                }
                if let Err(msg) = outcome {
                    rollback_save(&mut self.items, &item_id, on);
                    self.interact_error = Some(format!("Could not save: {}", short_text(&msg, 160)));
                    if auth_expired {
                        self.reauth_needed = true;
                    }
                }
            }
            InteractionEvent::Comments {
                item_id,
                append,
                page,
                auth_expired,
            } => {
                if let Some(state) = self.comments.as_mut().filter(|c| c.item_id == item_id) {
                    state.loading = false;
                    match page {
                        Ok(page) => {
                            if !append {
                                state.comments.clear();
                            }
                            for comment in page.comments {
                                if !state.comments.iter().any(|c| c.cid == comment.cid) {
                                    state.comments.push(comment);
                                }
                            }
                            if !page.cursor.is_empty() {
                                state.cursor = page.cursor;
                            }
                            state.has_more = page.has_more;
                            if page.total > 0 {
                                state.total = page.total;
                            }
                            state.error = None;
                        }
                        Err(msg) => state.error = Some(short_text(&msg, 220)),
                    }
                }
                if auth_expired {
                    self.reauth_needed = true;
                }
            }
            InteractionEvent::CommentPosted {
                item_id,
                text,
                cid,
                auth_expired,
            } => {
                let mut posted = false;
                if let Some(state) = self.comments.as_mut().filter(|c| c.item_id == item_id) {
                    state.sending = false;
                    match cid {
                        Ok(cid) => {
                            let handle = self
                                .account
                                .as_deref()
                                .unwrap_or("")
                                .trim_start_matches('@')
                                .to_owned();
                            state.comments.insert(
                                0,
                                CommentItem {
                                    cid,
                                    author: handle,
                                    nickname: String::new(),
                                    text,
                                    likes: 0,
                                    created_at: 0,
                                },
                            );
                            state.total = state.total.saturating_add(1);
                            state.draft.clear();
                            state.send_error = None;
                            posted = true;
                        }
                        Err(msg) => {
                            state.send_error = Some(format!("Could not post: {}", short_text(&msg, 180)));
                        }
                    }
                }
                if posted {
                    if let Some(item) = self.items.iter_mut().find(|i| i.id == item_id) {
                        item.comments = item.comments.saturating_add(1);
                    }
                    self.interact_error = None;
                }
                if auth_expired {
                    self.reauth_needed = true;
                }
            }
        }
    }

    /// Turns clicks collected from the chrome and the interaction row into
    /// state changes and worker requests. The logout flag is handled by the caller.
    fn apply_chrome_action(&mut self, ctx: &egui::Context, action: ChromeAction) {
        if action.turn_interact_off {
            self.interact_on = false;
            self.interact_confirm = false;
            self.comments = None;
            self.interact_error = None;
            return;
        }
        if action.open_interact_confirm {
            self.interact_confirm = true;
        }
        if action.like {
            self.toggle_like(ctx);
        }
        if action.comments {
            self.toggle_comments(ctx);
        }
        if action.save {
            self.toggle_save(ctx);
        }
        if action.share {
            if let Some(item) = self.items.get(self.active) {
                ctx.copy_text(tnktok_share_url(&item.author, &item.id));
                let now = ctx.input(|i| i.time);
                self.copied_at = Some((item.id.clone(), now));
                ctx.request_repaint_after(Duration::from_secs_f64(COPIED_SHOW_SECS + 0.05));
            }
        }
    }

    /// Bottom sheet with the comment list, a Load more button and the post box.
    /// It sits in the foreground layer over the feed and owns the pointer while open.
    fn paint_comments_sheet(&mut self, ctx: &egui::Context, rect: Rect) {
        let Some(comments) = self.comments.as_mut() else {
            return;
        };
        let sheet_h = (rect.height() * 0.72).min(580.0);
        let panel = Rect::from_min_max(pos2(rect.left(), rect.bottom() - sheet_h), rect.max);
        comments.panel_rect = panel;
        let mut close_clicked = false;
        let mut load_more_clicked = false;
        let mut post_clicked = false;
        let inner_w = (panel.width() - 28.0).max(120.0);
        let inner_h = (panel.height() - 28.0).max(120.0);

        egui::Area::new(egui::Id::unique("comments-sheet"))
            .order(egui::Order::Foreground)
            .fixed_pos(panel.min)
            .show(ctx, |ui| {
                ui.set_clip_rect(panel);
                // A click or drag anywhere on the sheet belongs to the sheet, not
                // to the video click surface or the pager underneath.
                let _ = ui.interact(
                    panel,
                    egui::Id::unique("comments-sheet-surface"),
                    egui::Sense::click_and_drag(),
                );
                egui::Frame::new()
                    .fill(Color32::from_rgb(20, 20, 25))
                    .corner_radius(CornerRadius {
                        nw: 18,
                        ne: 18,
                        sw: 0,
                        se: 0,
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(inner_w);
                        ui.set_height(inner_h);
                        ui.set_clip_rect(panel.shrink(14.0));
                        ui.horizontal(|ui| {
                            let title = if comments.total > 0 {
                                format!("Comments {}", compact(comments.total))
                            } else {
                                "Comments".to_owned()
                            };
                            ui.label(
                                egui::RichText::new(title)
                                    .size(16.0)
                                    .color(Color32::from_gray(244))
                                    .strong(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let close = egui::Button::new(
                                        egui::RichText::new("Close")
                                            .size(12.5)
                                            .color(Color32::from_gray(235)),
                                    )
                                    .fill(SECONDARY_BG);
                                    if ui.add(close).clicked() {
                                        close_clicked = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        let list_h = (inner_h - 34.0 - 46.0).max(80.0);
                        egui::ScrollArea::vertical()
                            .id_salt("comments-scroll")
                            .max_height(list_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if comments.comments.is_empty()
                                    && !comments.loading
                                    && comments.error.is_none()
                                    && !comments.has_more
                                {
                                    ui.add_space(10.0);
                                    ui.label(
                                        egui::RichText::new("No comments yet.")
                                            .size(13.0)
                                            .color(Color32::from_gray(190)),
                                    );
                                }
                                if comments.loading && comments.comments.is_empty() {
                                    ui.add_space(10.0);
                                    ui.label(
                                        egui::RichText::new("Loading comments…")
                                            .size(13.0)
                                            .color(Color32::from_gray(190)),
                                    );
                                }
                                for comment in &comments.comments {
                                    let who = match (
                                        comment.author.as_str(),
                                        comment.nickname.as_str(),
                                    ) {
                                        ("", "") => "Someone".to_owned(),
                                        ("", nick) => nick.to_owned(),
                                        (author, "") => format!("@{author}"),
                                        (author, nick) => format!("@{author} · {nick}"),
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(who)
                                                .size(12.0)
                                                .color(Color32::from_gray(168)),
                                        )
                                        .wrap(),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&comment.text)
                                                .size(13.5)
                                                .color(Color32::from_gray(240)),
                                        )
                                        .wrap(),
                                    );
                                    if comment.likes > 0 {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{} likes",
                                                compact(comment.likes)
                                            ))
                                            .size(11.0)
                                            .color(Color32::from_gray(142)),
                                        );
                                    }
                                    ui.add_space(8.0);
                                }
                                if let Some(err) = &comments.error {
                                    ui.add_space(4.0);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(err)
                                                .size(12.5)
                                                .color(Color32::from_rgb(236, 150, 150)),
                                        )
                                        .wrap(),
                                    );
                                    ui.add_space(4.0);
                                }
                                if comments.loading && !comments.comments.is_empty() {
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new("Loading more…")
                                            .size(12.0)
                                            .color(Color32::from_gray(170)),
                                    );
                                }
                                if comments.has_more && !comments.loading {
                                    let more = egui::Button::new(
                                        egui::RichText::new("Load more")
                                            .size(12.5)
                                            .color(Color32::from_gray(235)),
                                    )
                                    .fill(SECONDARY_BG);
                                    if ui.add(more).clicked() {
                                        load_more_clicked = true;
                                    }
                                }
                            });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let edit_w = (inner_w - 74.0).max(100.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut comments.draft)
                                    .hint_text("Add a comment")
                                    .desired_width(edit_w),
                            );
                            let can_post =
                                !comments.sending && !comments.draft.trim().is_empty();
                            let post = egui::Button::new(
                                egui::RichText::new(if comments.sending {
                                    "Posting…"
                                } else {
                                    "Post"
                                })
                                .size(13.0)
                                .color(if can_post {
                                    Color32::WHITE
                                } else {
                                    Color32::from_gray(140)
                                }),
                            )
                            .fill(if can_post { ACCENT } else { SECONDARY_BG });
                            if ui.add_enabled(can_post, post).clicked() {
                                post_clicked = true;
                            }
                        });
                        if let Some(err) = &comments.send_error {
                            ui.add_space(4.0);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(err)
                                        .size(12.0)
                                        .color(Color32::from_rgb(236, 150, 150)),
                                )
                                .wrap(),
                            );
                        }
                    });
            });

        if close_clicked {
            self.comments = None;
            return;
        }
        if load_more_clicked {
            self.request_comments(ctx, true);
        }
        if post_clicked {
            self.post_comment(ctx);
        }
    }

    /// One frame of the feed screen: loading, playing, or the feed/player error.
    fn ui_feed(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: Rect, now: f64) {
        self.poll_feed(ctx, now);
        self.poll_refill(now);
        self.poll_interactions();

        let dt = ctx.input(|i| i.stable_dt).clamp(0.001, 0.1);
        let page_h = rect.height().max(1.0);
        let mut moving = false;
        let mut retry_clicked = false;
        let mut logout_clicked = false;
        let mut relogin_clicked = false;
        let mut video_clicked = false;

        match self.status {
            Status::Loading => paint_loading(ui, rect),
            Status::Error => {
                retry_clicked = paint_error(ui, rect, &self.failure.message, self.failure.is_feed);
            }
            Status::Ready => {
                if self.caught_up_at.is_some_and(|t| now - t >= HINT_TOTAL) {
                    self.caught_up_at = None;
                }
                // A sheet left open for an item that is no longer active (feed
                // reset, refill replacing items) is closed rather than left stale.
                if self
                    .comments
                    .as_ref()
                    .is_some_and(|c| self.items.get(self.active).is_none_or(|i| i.id != c.item_id))
                {
                    self.comments = None;
                }
                let paged = self.handle_input(ctx, rect, dt, now);
                self.update_scroll(dt, page_h);
                moving = (self.active as f32 - self.scroll_pos).abs() > 0.0005;
                self.upload_frames(ctx, moving);
                let (surface_clicked, row_action) = self.paint_ready(ui, rect, now);
                let chrome = self.paint_feed_chrome(ui, rect);
                logout_clicked = chrome.logout;
                if self.reauth_needed {
                    relogin_clicked = self.paint_reauth_banner(ui, rect);
                }
                if surface_clicked && !paged {
                    // With the sheet open a click on the video closes it; otherwise
                    // a bare click on the video pauses or resumes playback.
                    if self.comments.is_some() {
                        self.comments = None;
                    } else {
                        video_clicked = true;
                    }
                }
                self.apply_chrome_action(ctx, row_action);
                self.apply_chrome_action(ctx, chrome);
                if self.comments.is_some() {
                    self.paint_comments_sheet(ctx, rect);
                }
                self.maybe_start_refill(ctx, now);
            }
        }

        if retry_clicked {
            self.retry(ctx);
        } else if logout_clicked {
            self.logout();
        } else if relogin_clicked {
            // The session file stays on disk until the next QR scan overwrites it.
            self.show_welcome(Some(SESSION_EXPIRED_NOTE.to_owned()));
        } else if video_clicked {
            self.toggle_paused();
        }

        if self.screen != Screen::Feed {
            return;
        }

        // Keep frames coming while a video plays or the pager is animating.
        let playing = self.status == Status::Ready
            && !self.paused
            && self
                .slots
                .get(self.active % 2)
                .is_some_and(|slot| slot.player.is_playing());
        if playing || moving || self.caught_up_at.is_some() {
            ctx.request_repaint_after(REPAINT_FRAME);
        } else if self.status == Status::Ready
            && self.refill_rx.is_some()
            && self.active + 1 >= self.items.len()
        {
            // While paused at the end, keep polling until the refill lands.
            ctx.request_repaint_after(REFILL_WAIT_REPAINT);
        }
    }
    // ----- app updates -------------------------------------------------------

    fn start_update_check(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.update_check_rx = Some(rx);
        std::thread::spawn(move || {
            let found = crate::updater::check_latest();
            let _ = tx.send(found);
            ctx.request_repaint();
        });
    }

    fn start_update_download(&mut self, ctx: &egui::Context) {
        let Some(update) = self.available_update.clone() else {
            return;
        };
        if self.update_downloading {
            return;
        }
        self.update_downloading = true;
        self.update_error = None;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.update_download_rx = Some(rx);
        std::thread::spawn(move || {
            let result = crate::updater::download_and_launch(&update);
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    fn poll_update(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.update_check_rx {
            match rx.try_recv() {
                Ok(found) => {
                    self.update_check_rx = None;
                    if found.is_some() {
                        self.available_update = found;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.update_check_rx = None;
                }
            }
        }
        if let Some(rx) = &self.update_download_rx {
            match rx.try_recv() {
                Ok(Ok(_)) => {
                    self.update_download_rx = None;
                    self.update_downloading = false;
                    // Close so the spawned Inno Setup installer can replace the exe.
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Ok(Err(err)) => {
                    self.update_download_rx = None;
                    self.update_downloading = false;
                    self.update_error = Some(short_text(&err.to_string(), 96));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.update_download_rx = None;
                    self.update_downloading = false;
                    self.update_error = Some("Update download stopped unexpectedly.".to_owned());
                }
            }
        }
    }

    fn paint_update_banner(&mut self, ui: &egui::Ui, ctx: &egui::Context, rect: Rect) {
        self.update_banner_rect = Rect::NOTHING;
        let Some(update) = self.available_update.clone() else {
            return;
        };
        if self.reauth_needed {
            return;
        }
        let painter = ui.painter();
        let pad = vec2(12.0, 9.0);
        let gap = 8.0;
        let text_color = Color32::from_rgb(236, 240, 248);
        let label = if self.update_downloading {
            format!("Downloading v{}...", update.version)
        } else if let Some(err) = &self.update_error {
            format!("Update failed: {err}")
        } else {
            format!("Update v{} available", update.version)
        };
        let wrap = (rect.width() - 24.0 - pad.x * 2.0).max(150.0);
        let msg = layout_capped(painter, &label, &FontId::proportional(13.0), text_color, wrap, 2);
        let btn_font = FontId::proportional(12.5);
        let btn_pad = vec2(12.0, 5.0);
        let btn_h = 26.0;
        let buttons_w = if self.update_downloading {
            0.0
        } else {
            76.0 + gap + 58.0
        };
        let card_w = (msg.size().x.max(buttons_w) + pad.x * 2.0).min(rect.width() - 24.0);
        let card_h = if self.update_downloading {
            pad.y * 2.0 + msg.size().y
        } else {
            pad.y * 2.0 + msg.size().y + gap + btn_h
        };
        let card = Rect::from_min_size(
            pos2(rect.center().x - card_w * 0.5, rect.top() + 52.0),
            vec2(card_w, card_h),
        );
        self.update_banner_rect = card;

        painter.rect_filled(
            card,
            CornerRadius::same(12),
            Color32::from_rgba_unmultiplied(24, 26, 34, 238),
        );
        painter.rect_stroke(
            card,
            CornerRadius::same(12),
            egui::Stroke::new(1.0, Color32::from_rgb(70, 96, 128)),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            pos2(card.center().x - msg.size().x * 0.5, card.top() + pad.y),
            msg.clone(),
            text_color,
        );

        if self.update_downloading {
            return;
        }
        let row_y = card.top() + pad.y + msg.size().y + gap;
        let total_w = 76.0 + gap + 58.0;
        let left_x = card.center().x - total_w * 0.5;
        let (_, install_clicked) = paint_button(
            ui,
            egui::Id::unique("update-install"),
            pos2(left_x, row_y),
            Align2::LEFT_TOP,
            76.0,
            btn_h,
            btn_pad,
            "Update",
            btn_font.clone(),
            Color32::WHITE,
            ACCENT,
            ACCENT_HOVER,
        );
        let (_, later_clicked) = paint_button(
            ui,
            egui::Id::unique("update-later"),
            pos2(left_x + 76.0 + gap, row_y),
            Align2::LEFT_TOP,
            58.0,
            btn_h,
            btn_pad,
            "Later",
            btn_font,
            Color32::from_rgb(220, 224, 232),
            SECONDARY_BG,
            Color32::from_rgb(46, 48, 58),
        );
        if install_clicked {
            self.start_update_download(ctx);
        } else if later_clicked {
            self.available_update = None;
            self.update_error = None;
            self.update_banner_rect = Rect::NOTHING;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        let now = ctx.input(|i| i.time);
        self.enforce_aspect(&ctx, rect.size());
        self.poll_update(&ctx);

        match self.screen {
            Screen::Checking => {
                self.poll_session_check(&ctx);
                if self.screen == Screen::Checking {
                    paint_loading_message(ui, rect, "Checking your saved session…");
                    ctx.request_repaint_after(REPAINT_FRAME);
                }
            }
            Screen::Welcome => match paint_welcome(ui, rect, self.welcome_note.as_deref()) {
                WelcomeAction::None => {}
                WelcomeAction::Login => self.start_qr_login(&ctx),
                WelcomeAction::Continue => self.enter_feed(None, &ctx),
            },
            Screen::Qr => {
                self.poll_qr(&ctx);
                if self.screen == Screen::Qr {
                    let action = paint_qr(ui, rect, self.qr.as_mut(), self.qr_texture.as_ref());
                    match action {
                        QrAction::None => {}
                        // "Try again" after an error, or "Show a new code" after expiry:
                        // both start a fresh worker with a fresh QR.
                        QrAction::Retry | QrAction::NewCode => self.spawn_qr_worker(&ctx),
                        QrAction::Cancel => self.cancel_qr(),
                        QrAction::SubmitCode => {
                            let code = self.qr.as_ref().map(|qr| qr.code.trim().to_owned()).unwrap_or_default();
                            if !code.is_empty() && !self.qr.as_ref().is_some_and(|qr| qr.verifying_code) {
                                if let Some(tx) = self.qr_code_tx.as_ref() {
                                    let _ = tx.send(code);
                                }
                                if let Some(qr) = self.qr.as_mut() {
                                    qr.verifying_code = true;
                                    qr.code_error = None;
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                    let stage = self.qr.as_ref().map(|qr| &qr.stage);
                    let wait = match stage {
                        Some(QrStage::Waiting | QrStage::Scanned | QrStage::TwoFactor) => Duration::from_millis(500),
                        _ => REPAINT_FRAME,
                    };
                    ctx.request_repaint_after(wait);
                }
            }
            Screen::Feed => {
                self.ui_feed(ui, &ctx, rect, now);
            }
        }
        self.paint_update_banner(ui, &ctx, rect);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 1.0]
    }
}

// ----- free helpers ----------------------------------------------------------

/// Appends items from `batch` whose id is not already in `existing`, in order,
/// stopping at `MAX_FEED_ITEMS`. An empty id never counts as a duplicate.
/// Returns how many items were added.
fn merge_new(existing: &mut Vec<FeedItem>, batch: Vec<FeedItem>) -> usize {
    let mut added = 0;
    for item in batch {
        if existing.len() >= MAX_FEED_ITEMS {
            break;
        }
        let duplicate = !item.id.is_empty() && existing.iter().any(|known| known.id == item.id);
        if !duplicate {
            existing.push(item);
            added += 1;
        }
    }
    added
}

fn paint_loading(ui: &egui::Ui, rect: Rect) {
    paint_loading_message(ui, rect, "Loading your feed…");
}

/// Full-window dark screen with a spinner and a centred message.
fn paint_loading_message(ui: &egui::Ui, rect: Rect, message: &str) {
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, Color32::BLACK);
    let center = rect.center();
    let spinner_rect = Rect::from_center_size(pos2(center.x, center.y - 26.0), Vec2::splat(28.0));
    egui::Spinner::new()
        .size(28.0)
        .color(Color32::from_gray(205))
        .paint_at(ui, spinner_rect);
    painter.text(
        pos2(center.x, center.y + 12.0),
        Align2::CENTER_CENTER,
        message,
        FontId::proportional(18.0),
        Color32::from_gray(222),
    );
}

/// What a click on the welcome screen asked for.
enum WelcomeAction {
    None,
    Login,
    Continue,
}

/// Full-window welcome screen: title, one-line description, optional note
/// about an unverified session, the two entry buttons and the QR hint.
fn paint_welcome(ui: &egui::Ui, rect: Rect, note: Option<&str>) -> WelcomeAction {
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, Color32::BLACK);
    let cx = rect.center().x;
    let wrap = (rect.width() - 64.0).max(200.0);

    let title_color = Color32::from_gray(244);
    let title = layout_capped(
        painter,
        "Doomscroll",
        &FontId::proportional(34.0),
        title_color,
        wrap,
        1,
    );
    let tagline_color = Color32::from_gray(198);
    let tagline = layout_capped(
        painter,
        "It plays TikTok's For You feed natively, one swipeable video at a time.",
        &FontId::proportional(14.5),
        tagline_color,
        wrap,
        3,
    );
    let note_color = Color32::from_rgb(236, 196, 128);
    let note_galley = note.map(|text| {
        layout_capped(painter, text, &FontId::proportional(13.0), note_color, wrap, 5)
    });
    let hint_color = Color32::from_gray(152);
    let hint = layout_capped(
        painter,
        "Open TikTok on your phone, tap the QR scan icon, then confirm the sign-in.",
        &FontId::proportional(12.5),
        hint_color,
        wrap,
        3,
    );

    let primary_size = vec2(248.0, 46.0);
    let secondary_size = vec2(248.0, 40.0);
    let gap_title = 10.0;
    let gap_tagline = 16.0;
    let gap_note = 18.0;
    let gap_buttons = 10.0;
    let gap_hint = 24.0;

    let mut total = title.size().y + gap_title + tagline.size().y + 22.0 + primary_size.y
        + gap_buttons
        + secondary_size.y
        + gap_hint
        + hint.size().y;
    if let Some(galley) = &note_galley {
        total += galley.size().y + 12.0;
    }
    let mut y = (rect.center().y - total * 0.5).max(rect.top() + 24.0);

    painter.galley(pos2(cx - title.size().x * 0.5, y), title.clone(), title_color);
    y += title.size().y + gap_title;
    painter.galley(pos2(cx - tagline.size().x * 0.5, y), tagline.clone(), tagline_color);
    y += tagline.size().y + gap_tagline;
    if let Some(galley) = &note_galley {
        painter.galley(pos2(cx - galley.size().x * 0.5, y), galley.clone(), note_color);
        y += galley.size().y + gap_note;
    } else {
        y += 6.0;
    }

    let (_, login_clicked) = paint_button(
        ui,
        egui::Id::unique("welcome-login"),
        pos2(cx, y),
        Align2::CENTER_TOP,
        primary_size.x,
        primary_size.y,
        vec2(24.0, 10.0),
        "Log in with QR",
        FontId::proportional(15.5),
        Color32::WHITE,
        ACCENT,
        ACCENT_HOVER,
    );
    y += primary_size.y + gap_buttons;
    let (_, continue_clicked) = paint_button(
        ui,
        egui::Id::unique("welcome-continue"),
        pos2(cx, y),
        Align2::CENTER_TOP,
        secondary_size.x,
        secondary_size.y,
        vec2(24.0, 8.0),
        "Continue without logging in",
        FontId::proportional(14.5),
        Color32::from_gray(232),
        SECONDARY_BG,
        SECONDARY_HOVER,
    );
    y += secondary_size.y + gap_hint;
    painter.galley(pos2(cx - hint.size().x * 0.5, y), hint.clone(), hint_color);

    if login_clicked {
        WelcomeAction::Login
    } else if continue_clicked {
        WelcomeAction::Continue
    } else {
        WelcomeAction::None
    }
}

/// What a click on the QR screen asked for.
enum QrAction {
    None,
    Retry,
    NewCode,
    SubmitCode,
    Cancel,
}

/// Puts keyboard focus on the 2FA code field so the user can type right away.
fn focus_two_factor_code(ctx: &egui::Context) {
    ctx.memory_mut(|memory| memory.request_focus(egui::Id::unique("qr-2fa-code")));
}

/// Full-window QR login screen. Shows a spinner, the QR code with its hint and
/// countdown, or the current error, depending on the stage.
fn paint_qr(
    ui: &mut egui::Ui,
    rect: Rect,
    qr: Option<&mut QrUi>,
    texture: Option<&(egui::TextureHandle, [usize; 2])>,
) -> QrAction {
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 0.0, Color32::BLACK);
    let Some(qr) = qr else {
        return QrAction::None;
    };
    let stage = qr.stage.clone();
    let cx = rect.center().x;
    let wrap = (rect.width() - 64.0).max(200.0);

    let title_color = Color32::from_gray(240);
    let title_text = if stage == QrStage::TwoFactor {
        "Verify your login"
    } else {
        "Log in with QR"
    };
    let title = layout_capped(
        &painter,
        title_text,
        &FontId::proportional(22.0),
        title_color,
        wrap,
        1,
    );
    let title_y = rect.top() + 34.0;
    painter.galley(pos2(cx - title.size().x * 0.5, title_y), title.clone(), title_color);
    let content_top = title_y + title.size().y + 28.0;
    let cancel_top = rect.bottom() - 62.0;

    let mut action = QrAction::None;

    match &stage {
        QrStage::Starting | QrStage::Finishing => {
            let message = if stage == QrStage::Starting {
                "Requesting a QR code..."
            } else {
                "Signing you in..."
            };
            spinner_centered(ui, pos2(cx, content_top + 70.0));
            painter.text(
                pos2(cx, content_top + 120.0),
                Align2::CENTER_CENTER,
                message,
                FontId::proportional(15.0),
                Color32::from_gray(212),
            );
        }
        QrStage::Waiting | QrStage::Scanned => {
            let scanned = stage == QrStage::Scanned;
            let plate_center = pos2(cx, content_top + QR_PLATE_SIDE * 0.5);
            let plate = Rect::from_center_size(plate_center, Vec2::splat(QR_PLATE_SIDE));
            painter.rect_filled(plate, CornerRadius::same(16), Color32::from_rgb(250, 250, 250));
            match texture {
                Some((handle, _)) => {
                    // Dim the code once it has been scanned; it stays readable for a retry.
                    let tint = if scanned {
                        Color32::from_rgba_unmultiplied(150, 150, 150, 110)
                    } else {
                        Color32::WHITE
                    };
                    paint_qr_image(&painter, handle, plate_center, QR_IMAGE_SIDE, tint);
                }
                None => {
                    painter.text(
                        plate_center,
                        Align2::CENTER_CENTER,
                        "QR code unavailable",
                        FontId::proportional(13.0),
                        Color32::from_gray(90),
                    );
                }
            }
            let mut y = content_top + QR_PLATE_SIDE + 26.0;
            if scanned {
                let text = "Scanned. Confirm the sign-in on your phone.";
                let galley = layout_capped(
                    &painter,
                    text,
                    &FontId::proportional(15.5),
                    Color32::from_gray(242),
                    wrap,
                    3,
                );
                painter.galley(pos2(cx - galley.size().x * 0.5, y), galley.clone(), Color32::from_gray(242));
            } else {
                let text = "Open TikTok on your phone, go to Settings > QR code, or tap the scan icon, then scan this code.";
                let color = Color32::from_gray(220);
                let galley = layout_capped(&painter, text, &FontId::proportional(14.5), color, wrap, 4);
                painter.galley(pos2(cx - galley.size().x * 0.5, y), galley.clone(), color);
                y += galley.size().y + 14.0;
                let remaining = qr.remaining_secs();
                let countdown = if remaining > 0 {
                    format!("Code expires in {remaining}s")
                } else {
                    "Code expiring...".to_owned()
                };
                painter.text(
                    pos2(cx, y),
                    Align2::CENTER_TOP,
                    countdown,
                    FontId::proportional(12.5),
                    Color32::from_gray(156),
                );
            }
        }
        QrStage::TwoFactor => {
            let heading_color = Color32::from_gray(242);
            painter.text(
                pos2(cx, content_top + 22.0),
                Align2::CENTER_CENTER,
                "Enter the verification code",
                FontId::proportional(17.5),
                heading_color,
            );
            let hint = if qr.verifying_code {
                "Checking the code..."
            } else {
                "TikTok sent a verification code to your email or phone. Enter it here to finish signing in."
            };
            let hint_color = Color32::from_gray(212);
            let hint_galley = layout_capped(&painter, hint, &FontId::proportional(13.5), hint_color, wrap, 4);
            let hint_y = content_top + 44.0;
            painter.galley(pos2(cx - hint_galley.size().x * 0.5, hint_y), hint_galley.clone(), hint_color);

            let input_w = (rect.width() - 128.0).clamp(180.0, 240.0);
            let input_top = hint_y + hint_galley.size().y + 18.0;
            let input_rect = Rect::from_min_size(pos2(cx - input_w * 0.5, input_top), vec2(input_w, 42.0));
            let input_id = egui::Id::unique("qr-2fa-code");
            let response = ui.put(
                input_rect,
                egui::TextEdit::singleline(&mut qr.code)
                    .id(input_id)
                    .hint_text("Verification code")
                    .font(FontId::proportional(17.0))
                    .align(Align2::CENTER_CENTER)
                    .char_limit(16)
                    .desired_width(input_w)
                    .interactive(!qr.verifying_code),
            );
            if !qr.verifying_code
                && response.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                && !qr.code.trim().is_empty()
            {
                action = QrAction::SubmitCode;
            }

            let mut y = input_rect.bottom() + 12.0;
            if let Some(err) = qr.code_error.clone() {
                let error_color = Color32::from_rgb(232, 150, 150);
                let galley = layout_capped(&painter, &err, &FontId::proportional(12.5), error_color, wrap, 4);
                painter.galley(pos2(cx - galley.size().x * 0.5, y), galley.clone(), error_color);
                y += galley.size().y + 12.0;
            }
            let can_submit = !qr.verifying_code && !qr.code.trim().is_empty();
            let (_, clicked) = paint_button(
                ui,
                egui::Id::unique("qr-2fa-verify"),
                pos2(cx, y + 21.0),
                Align2::CENTER_CENTER,
                168.0,
                42.0,
                vec2(20.0, 8.0),
                if qr.verifying_code { "Verifying..." } else { "Verify" },
                FontId::proportional(14.5),
                if can_submit { Color32::WHITE } else { Color32::from_gray(180) },
                if can_submit { ACCENT } else { SECONDARY_BG },
                if can_submit { ACCENT_HOVER } else { SECONDARY_BG },
            );
            if clicked && can_submit {
                action = QrAction::SubmitCode;
            }
        }
        QrStage::Expired => {
            let text_color = Color32::from_gray(242);
            painter.text(
                pos2(cx, content_top + 30.0),
                Align2::CENTER_CENTER,
                "This code expired.",
                FontId::proportional(18.0),
                text_color,
            );
            spinner_centered(ui, pos2(cx, content_top + 78.0));
            painter.text(
                pos2(cx, content_top + 116.0),
                Align2::CENTER_CENTER,
                "Requesting a new code...",
                FontId::proportional(13.5),
                Color32::from_gray(180),
            );
            let (_, clicked) = paint_button(
                ui,
                egui::Id::unique("qr-new-code"),
                pos2(cx, content_top + 150.0),
                Align2::CENTER_TOP,
                196.0,
                42.0,
                vec2(20.0, 8.0),
                "Show a new code",
                FontId::proportional(14.5),
                Color32::WHITE,
                ACCENT,
                ACCENT_HOVER,
            );
            if clicked {
                action = QrAction::NewCode;
            }
        }
        QrStage::Error(message) => {
            let error_color = Color32::from_rgb(232, 150, 150);
            let heading_color = Color32::from_gray(238);
            painter.text(
                pos2(cx, content_top + 22.0),
                Align2::CENTER_CENTER,
                "Could not log in",
                FontId::proportional(18.0),
                heading_color,
            );
            let msg = layout_capped(
                &painter,
                message,
                &FontId::proportional(13.5),
                error_color,
                wrap,
                8,
            );
            let msg_y = content_top + 50.0;
            painter.galley(pos2(cx - msg.size().x * 0.5, msg_y), msg.clone(), error_color);
            let (_, clicked) = paint_button(
                ui,
                egui::Id::unique("qr-retry"),
                pos2(cx, msg_y + msg.size().y + 24.0),
                Align2::CENTER_TOP,
                168.0,
                42.0,
                vec2(20.0, 8.0),
                "Try again",
                FontId::proportional(14.5),
                Color32::WHITE,
                ACCENT,
                ACCENT_HOVER,
            );
            if clicked {
                action = QrAction::Retry;
            }
        }
    }

    if stage != QrStage::Finishing {
        let cancel_top = cancel_top.max(content_top);
        let (_, clicked) = paint_button(
            ui,
            egui::Id::unique("qr-cancel"),
            pos2(cx, cancel_top),
            Align2::CENTER_TOP,
            132.0,
            38.0,
            vec2(16.0, 8.0),
            "Cancel",
            FontId::proportional(14.0),
            Color32::from_gray(226),
            SECONDARY_BG,
            SECONDARY_HOVER,
        );
        if clicked {
            action = QrAction::Cancel;
        }
    }
    action
}

fn spinner_centered(ui: &egui::Ui, center: Pos2) {
    let rect = Rect::from_center_size(center, Vec2::splat(30.0));
    egui::Spinner::new()
        .size(30.0)
        .color(Color32::from_gray(214))
        .paint_at(ui, rect);
}

/// Draws `texture` centred on `center`, scaled to fit a `max_side` square
/// without changing its aspect, with nearest filtering pixels (crisp QR modules).
fn paint_qr_image(painter: &egui::Painter, texture: &egui::TextureHandle, center: Pos2, max_side: f32, tint: Color32) {
    let [tw, th] = texture.resolution();
    if tw == 0 || th == 0 {
        return;
    }
    let scale = max_side / tw.max(th) as f32;
    let size = vec2(tw as f32 * scale, th as f32 * scale);
    let dest = Rect::from_center_size(center, size);
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    painter.image(texture.id(), dest, uv, tint);
}

/// Draws the error state and returns `true` when Retry was clicked.
fn paint_error(ui: &mut egui::Ui, rect: Rect, message: &str, is_feed: bool) -> bool {
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 0.0, Color32::BLACK);

    let wrap = (rect.width() - 80.0).max(140.0);
    let title_color = Color32::from_gray(238);
    let msg_color = Color32::from_rgb(224, 160, 160);
    let title_text = if is_feed {
        "Couldn't load your feed"
    } else {
        "Couldn't start the video player"
    };
    let title = layout_capped(
        &painter,
        title_text,
        &FontId::proportional(19.0),
        title_color,
        wrap,
        2,
    );
    let msg = layout_capped(
        &painter,
        message,
        &FontId::proportional(13.5),
        msg_color,
        wrap,
        8,
    );

    let gap = 12.0;
    let button_size = vec2(116.0, 36.0);
    let total = title.size().y + gap + msg.size().y + 24.0 + button_size.y;
    let mut y = (rect.center().y - total * 0.5).max(rect.top() + 24.0);

    painter.galley(
        pos2(rect.center().x - title.size().x * 0.5, y),
        title.clone(),
        title_color,
    );
    y += title.size().y + gap;
    painter.galley(
        pos2(rect.center().x - msg.size().x * 0.5, y),
        msg.clone(),
        msg_color,
    );
    y += msg.size().y + 24.0;

    let button_rect = Rect::from_min_size(pos2(rect.center().x - button_size.x * 0.5, y), button_size);
    ui.put(button_rect, egui::Button::new("Retry")).clicked()
}

/// Paints `texture` over `dest` with "cover" fit: aspect ratio is preserved and
/// the overflow is cropped through the UV rectangle instead of stretching.
fn paint_cover(painter: &egui::Painter, texture: &egui::TextureHandle, dest: Rect) {
    let [tw, th] = texture.resolution();
    if tw == 0 || th == 0 || dest.width() <= 0.0 || dest.height() <= 0.0 {
        return;
    }
    let (crop_u, crop_v) = cover_crop(tw as f32, th as f32, dest.width(), dest.height());
    let u0 = (1.0 - crop_u) * 0.5;
    let v0 = (1.0 - crop_v) * 0.5;
    let uv = Rect::from_min_max(pos2(u0, v0), pos2(u0 + crop_u, v0 + crop_v));
    painter.image(texture.id(), dest, uv, Color32::WHITE);
}

/// Fraction of the texture kept visible on each axis when it is scaled to cover
/// a `rect_w` x `rect_h` box. The tighter axis keeps its full extent.
fn cover_crop(tex_w: f32, tex_h: f32, rect_w: f32, rect_h: f32) -> (f32, f32) {
    let tex_aspect = tex_w / tex_h;
    let rect_aspect = rect_w / rect_h;
    if rect_aspect > tex_aspect {
        (1.0, tex_aspect / rect_aspect)
    } else {
        (rect_aspect / tex_aspect, 1.0)
    }
}

/// Formats a count as `13.7K`, `3.2M`, `1.4B`, or a plain number below 1000.
fn compact(n: u64) -> String {
    let v = n as f64;
    // The thresholds sit just below each unit so rounding cannot produce "1000.0K".
    if v >= 999_950_000.0 {
        format!("{:.1}B", v / 1e9)
    } else if v >= 999_950.0 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 999.95 {
        format!("{:.1}K", v / 1e3)
    } else {
        n.to_string()
    }
}

/// Lays out `text` wrapped at `wrap_width`. If it needs more than `max_lines`
/// rows, it is cut at a character boundary and ends with an ellipsis.
fn layout_capped(
    painter: &egui::Painter,
    text: &str,
    font: &FontId,
    color: Color32,
    wrap_width: f32,
    max_lines: usize,
) -> Arc<Galley> {
    let wrap_width = wrap_width.max(24.0);
    let max_lines = max_lines.max(1);
    let full = painter.layout(text.to_owned(), font.clone(), color, wrap_width);
    if full.rows.len() <= max_lines {
        return full;
    }

    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        let mut candidate = trim_end_ws(chars[..mid].iter().collect());
        candidate.push('…');
        let galley = painter.layout(candidate, font.clone(), color, wrap_width);
        if galley.rows.len() <= max_lines {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out = trim_end_ws(chars[..lo].iter().collect());
    out.push('…');
    painter.layout(out, font.clone(), color, wrap_width)
}

fn trim_end_ws(mut s: String) -> String {
    while matches!(s.chars().last(), Some(c) if c.is_whitespace()) {
        s.pop();
    }
    s
}

/// Paints a rounded, padded label anchored at `anchor_pos` and returns its rect.
fn paint_pill(
    painter: &egui::Painter,
    anchor_pos: Pos2,
    anchor: Align2,
    text: &str,
    font: FontId,
    fg: Color32,
    bg: Color32,
) -> Rect {
    let galley = painter.layout_no_wrap(text.to_owned(), font, fg);
    let pad = vec2(9.0, 4.0);
    let pill = anchor.anchor_size(anchor_pos, galley.size() + pad * 2.0);
    painter.rect_filled(pill, CornerRadius::same(12), bg);
    painter.galley(pill.min + pad, galley, fg);
    pill
}

/// Paints a rounded, interactive button (a pill when the corner radius works
/// out round) anchored at `anchor_pos`, with a hover fill. Returns its rect and
/// whether it was clicked this frame.
#[allow(clippy::too_many_arguments)]
fn paint_button(
    ui: &egui::Ui,
    id: egui::Id,
    anchor_pos: Pos2,
    anchor: Align2,
    min_width: f32,
    min_height: f32,
    pad: Vec2,
    text: &str,
    font: FontId,
    fg: Color32,
    bg: Color32,
    hover_bg: Color32,
) -> (Rect, bool) {
    let painter = ui.painter();
    let galley = painter.layout_no_wrap(text.to_owned(), font, fg);
    let size = vec2(
        (galley.size().x + pad.x * 2.0).max(min_width),
        (galley.size().y + pad.y * 2.0).max(min_height),
    );
    let rect = anchor.anchor_size(anchor_pos, size);
    let response = ui.interact(rect, id, egui::Sense::click());
    let fill = if response.hovered() || response.is_pointer_button_down_on() {
        hover_bg
    } else {
        bg
    };
    let radius = (size.y * 0.5).min(23.0).round() as u8;
    painter.rect_filled(rect, CornerRadius::same(radius), fill);
    let text_pos = pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, fg);
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    (rect, response.clicked())
}

/// Classifies an interaction request result for the UI: a plain error text and
/// whether the error is the signer's typed `SessionExpired`.
fn action_result(result: anyhow::Result<()>) -> (Result<(), String>, bool) {
    match result {
        Ok(()) => (Ok(()), false),
        Err(err) => {
            let auth_expired = err.downcast_ref::<tiktok_signer::SessionExpired>().is_some();
            (Err(format!("{err:#}")), auth_expired)
        }
    }
}

/// Reverts the optimistic like (`on` was the requested new state) after a failure.
fn rollback_like(items: &mut [FeedItem], item_id: &str, on: bool) {
    if let Some(item) = items.iter_mut().find(|i| i.id == item_id) {
        item.digged = !on;
        item.likes = if on {
            item.likes.saturating_sub(1)
        } else {
            item.likes.saturating_add(1)
        };
    }
}

/// Reverts the optimistic favourite (`on` was the requested new state) after a failure.
fn rollback_save(items: &mut [FeedItem], item_id: &str, on: bool) {
    if let Some(item) = items.iter_mut().find(|i| i.id == item_id) {
        item.collected = !on;
    }
}

/// Collapses whitespace and cuts long API errors to one short line.
fn short_text(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowIcon {
    Heart,
    Comment,
    Bookmark,
    Share,
}

/// One cell of the right-hand rail: a vector icon over the video, with the
/// count underneath (or the state label when there is no count). While
/// `enabled` is false the cell is painted dimmed and takes no clicks, so the
/// video underneath still receives them. Returns whether it was clicked.
#[allow(clippy::too_many_arguments)]
fn paint_rail_button(
    ui: &egui::Ui,
    painter: &egui::Painter,
    id: egui::Id,
    rect: Rect,
    icon: RowIcon,
    label: &str,
    count: Option<u64>,
    active: bool,
    enabled: bool,
    pending: bool,
) -> bool {
    let response = enabled.then(|| ui.interact(rect, id, egui::Sense::click()));
    let hovered = response.as_ref().is_some_and(|r| r.hovered());

    let mut fg = if !enabled {
        Color32::from_gray(190)
    } else if active {
        match icon {
            RowIcon::Heart => Color32::from_rgb(255, 74, 108),
            RowIcon::Comment => Color32::from_rgb(126, 204, 255),
            RowIcon::Bookmark => Color32::from_rgb(255, 208, 106),
            RowIcon::Share => Color32::from_rgb(142, 232, 178),
        }
    } else {
        Color32::from_gray(246)
    };
    if pending {
        fg = fg.gamma_multiply(0.5);
    }
    let cx = rect.center().x;
    let icon_center = pos2(cx, rect.top() + 23.0);
    let icon_size = match icon {
        RowIcon::Heart => 11.5,
        RowIcon::Comment => 11.0,
        RowIcon::Bookmark => 10.5,
        RowIcon::Share => 11.0,
    };
    // A small hard shadow instead of a backdrop disc, so the icon stays
    // readable on bright frames without a circle around it.
    if enabled {
        paint_row_icon(
            painter,
            icon,
            icon_center + vec2(0.7, 1.3),
            icon_size,
            Color32::from_black_alpha(150),
            active,
        );
    }
    paint_row_icon(painter, icon, icon_center, icon_size, fg, active);

    let text = match count {
        Some(n) => compact(n),
        None => label.to_string(),
    };
    let text_color = if enabled {
        Color32::from_gray(240)
    } else {
        Color32::from_gray(176)
    };
    let text_pos = pos2(cx, rect.top() + 56.0);
    painter.text(
        pos2(text_pos.x + 0.6, text_pos.y + 1.2),
        Align2::CENTER_CENTER,
        &text,
        FontId::proportional(12.0),
        Color32::from_black_alpha(160),
    );
    painter.text(
        text_pos,
        Align2::CENTER_CENTER,
        &text,
        FontId::proportional(12.0),
        text_color,
    );
    if hovered && enabled {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.is_some_and(|r| r.clicked()) && !pending
}

const ICON_STROKE: f32 = 1.6;

fn paint_row_icon(
    painter: &egui::Painter,
    icon: RowIcon,
    c: Pos2,
    s: f32,
    color: Color32,
    filled: bool,
) {
    match icon {
        RowIcon::Heart => paint_heart_icon(painter, c, s, color, filled),
        RowIcon::Comment => paint_comment_icon(painter, c, s, color, filled),
        RowIcon::Bookmark => paint_bookmark_icon(painter, c, s, color, filled),
        RowIcon::Share => paint_share_icon(painter, c, s, color, filled),
    }
}

/// Forward curved share arrow matching the mobile rail style.
fn paint_share_icon(painter: &egui::Painter, c: Pos2, s: f32, color: Color32, filled: bool) {
    let to_screen = |x: f32, y: f32| pos2(c.x + x * s, c.y - y * s);
    let points = vec![
        to_screen(-0.95, -0.78),
        to_screen(-0.72, -0.18),
        to_screen(-0.30, 0.14),
        to_screen(0.18, 0.22),
        to_screen(0.18, 0.72),
        to_screen(1.02, -0.08),
        to_screen(0.18, -0.84),
        to_screen(0.18, -0.34),
        to_screen(-0.28, -0.34),
        to_screen(-0.68, -0.48),
    ];
    if filled {
        painter.add(egui::Shape::closed_line(
            points.clone(),
            egui::Stroke::new(ICON_STROKE, color),
        ));
        // Simple filled arrowhead on top of the outline for the "Copied" flash.
        painter.add(egui::Shape::convex_polygon(
            vec![
                to_screen(0.18, 0.72),
                to_screen(1.02, -0.08),
                to_screen(0.18, -0.84),
            ],
            color,
            egui::Stroke::NONE,
        ));
        return;
    }
    stroke_icon_outline(painter, points, color);
}

fn stroke_icon_outline(painter: &egui::Painter, points: Vec<Pos2>, color: Color32) {
    painter.add(egui::Shape::closed_line(
        points,
        egui::Stroke::new(ICON_STROKE, color),
    ));
}

/// Appends a circular arc, skipping its first point so it joins the previous
/// point with a plain line. Screen angles: 0 is right, +90 degrees is down.
fn push_arc(points: &mut Vec<Pos2>, center: Pos2, radius: f32, from: f32, to: f32, steps: usize) {
    for i in 1..=steps {
        let a = from + (to - from) * i as f32 / steps as f32;
        points.push(pos2(
            center.x + radius * a.cos(),
            center.y + radius * a.sin(),
        ));
    }
}

/// Heart built from two tangent lobes and a point. The outline and the solid
/// version share the same circles and tangent lines, so they line up.
fn paint_heart_icon(painter: &egui::Painter, c: Pos2, s: f32, color: Color32, filled: bool) {
    use std::f32::consts::PI;
    // Local units (y up): lobes are radius 0.5 centred at x = +/-0.5, meeting at
    // the origin to form the cleft; the bottom point sits at y = -1.25. The
    // 2.0 x 1.75 bounding box is centred on `c` by `to_screen`.
    let lobe = 0.5f32;
    let tip_y = -1.25f32;
    let to_screen = |x: f32, y: f32| pos2(c.x + x * s, c.y - (y + 0.375) * s);
    // Angle on the right lobe where the line from the bottom point touches it.
    let reach = (0.25f32 + tip_y * tip_y).sqrt();
    let tangent = tip_y.atan2(-0.5f32) + (lobe / reach).acos();
    let right_tangent = to_screen(0.5 + lobe * tangent.cos(), lobe * tangent.sin());
    let left_tangent = to_screen(-(0.5 + lobe * tangent.cos()), lobe * tangent.sin());
    let tip = to_screen(0.0, tip_y);
    if filled {
        painter.circle_filled(to_screen(0.5, 0.0), lobe * s, color);
        painter.circle_filled(to_screen(-0.5, 0.0), lobe * s, color);
        painter.add(egui::Shape::convex_polygon(
            vec![tip, right_tangent, left_tangent],
            color,
            egui::Stroke::NONE,
        ));
        return;
    }
    let mut points = Vec::with_capacity(42);
    points.push(tip);
    points.push(right_tangent);
    for i in 1..=18 {
        let a = tangent + (PI - tangent) * i as f32 / 18.0;
        points.push(to_screen(0.5 + lobe * a.cos(), lobe * a.sin()));
    }
    for i in (1..18).rev() {
        let a = tangent + (PI - tangent) * i as f32 / 18.0;
        points.push(to_screen(-(0.5 + lobe * a.cos()), lobe * a.sin()));
    }
    points.push(left_tangent);
    stroke_icon_outline(painter, points, color);
}

/// Rounded speech bubble with a tail and three dots. Outlined when inactive;
/// when active the bubble is solid with the dots drawn in a dark tone.
fn paint_comment_icon(painter: &egui::Painter, c: Pos2, s: f32, color: Color32, filled: bool) {
    use std::f32::consts::{FRAC_PI_2, PI};
    let left = c.x - s;
    let right = c.x + s;
    let top = c.y - s * 0.9;
    let bottom = c.y + s * 0.55;
    let r = s * 0.45;
    // Tail: leaves the bottom edge left of centre, dips below it, returns.
    let tail_a = pos2(c.x - s * 0.42, bottom);
    let tail_tip = pos2(c.x - s * 0.7, c.y + s * 1.1);
    let tail_b = pos2(c.x + s * 0.1, bottom);
    if filled {
        let bubble = Rect::from_min_max(pos2(left, top), pos2(right, bottom));
        painter.rect_filled(bubble, CornerRadius::same(r.round() as u8), color);
        painter.add(egui::Shape::convex_polygon(
            vec![tail_a, tail_tip, tail_b],
            color,
            egui::Stroke::NONE,
        ));
    } else {
        let mut points = Vec::with_capacity(44);
        points.push(pos2(left + r, top));
        points.push(pos2(right - r, top));
        push_arc(&mut points, pos2(right - r, top + r), r, -FRAC_PI_2, 0.0, 6);
        points.push(pos2(right, bottom - r));
        push_arc(&mut points, pos2(right - r, bottom - r), r, 0.0, FRAC_PI_2, 6);
        points.push(tail_b);
        points.push(tail_tip);
        points.push(tail_a);
        points.push(pos2(left + r, bottom));
        push_arc(&mut points, pos2(left + r, bottom - r), r, FRAC_PI_2, PI, 6);
        points.push(pos2(left, top + r));
        push_arc(&mut points, pos2(left + r, top + r), r, PI, PI + FRAC_PI_2, 6);
        points.pop(); // the arc ends on the first point; the outline closes itself
        stroke_icon_outline(painter, points, color);
    }
    let dots = if filled {
        Color32::from_rgb(16, 22, 34)
    } else {
        color
    };
    let dots_y = (top + bottom) * 0.5;
    for dx in [-s * 0.46, 0.0, s * 0.46] {
        painter.circle_filled(pos2(c.x + dx, dots_y), s * 0.15, dots);
    }
}

/// Ribbon bookmark with rounded top corners and a V notch cut into the
/// bottom. Unfilled is outlined; filled is solid with the notch left open.
fn paint_bookmark_icon(painter: &egui::Painter, c: Pos2, s: f32, color: Color32, filled: bool) {
    use std::f32::consts::{FRAC_PI_2, PI};
    let w = s * 0.78;
    let top = c.y - s;
    let bottom = c.y + s;
    let notch = c.y + s * 0.36;
    let r = s * 0.22;
    if filled {
        let body = Rect::from_min_max(pos2(c.x - w, top), pos2(c.x + w, notch));
        let corners = CornerRadius {
            nw: r.round() as u8,
            ne: r.round() as u8,
            sw: 0,
            se: 0,
        };
        painter.rect_filled(body, corners, color);
        for side in [-1.0f32, 1.0] {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    pos2(c.x + side * w, notch),
                    pos2(c.x + side * w, bottom),
                    pos2(c.x, notch),
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        return;
    }
    let mut points = Vec::with_capacity(28);
    points.push(pos2(c.x - w + r, top));
    points.push(pos2(c.x + w - r, top));
    push_arc(&mut points, pos2(c.x + w - r, top + r), r, -FRAC_PI_2, 0.0, 4);
    points.push(pos2(c.x + w, bottom));
    points.push(pos2(c.x, notch));
    points.push(pos2(c.x - w, bottom));
    points.push(pos2(c.x - w, top + r));
    push_arc(&mut points, pos2(c.x - w + r, top + r), r, PI, PI + FRAC_PI_2, 4);
    points.pop();
    stroke_icon_outline(painter, points, color);
}

/// Converts one wheel event delta to pages: a line is one mouse wheel notch
/// (one video), a page event is already in pages, and pixel deltas from
/// trackpads are divided into `WHEEL_POINTS_PER_PAGE`.
fn wheel_delta_pages(unit: egui::MouseWheelUnit, delta_y: f32) -> f32 {
    match unit {
        egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => delta_y,
        egui::MouseWheelUnit::Point => delta_y / WHEEL_POINTS_PER_PAGE,
    }
}

/// Window content size to resize to so it is 9:16, or `None` when `size` is
/// already within `ASPECT_TOLERANCE` of that ratio. `prev` is the previous
/// frame's size: a width-only change keeps the width and derives the height,
/// any other change keeps the height and derives the width. The result never
/// goes below the minimum inner size.
fn fitted_aspect_size(size: Vec2, prev: Option<Vec2>) -> Option<Vec2> {
    if size.x <= 0.0 || size.y <= 0.0 {
        return None;
    }
    if (size.x - size.y * ASPECT_RATIO).abs() <= ASPECT_TOLERANCE {
        return None;
    }
    let width_only = prev.is_some_and(|p| {
        let dw = (size.x - p.x).abs();
        let dh = (size.y - p.y).abs();
        dw > 0.0 && dh == 0.0
    });
    Some(if width_only {
        let w = size.x.max(MIN_INNER_W);
        vec2(w, (w / ASPECT_RATIO).max(MIN_INNER_H))
    } else {
        let h = size.y.max(MIN_INNER_H);
        vec2((h * ASPECT_RATIO).max(MIN_INNER_W), h)
    })
}

/// Geometry of the volume control for an expansion of `expand` (0.0 speaker
/// only, 1.0 fully open), right-aligned at `anchor` (the top right corner of the
/// speaker button). Returns the pill background, the speaker button, and the
/// slider track. The slider rect does not move with `expand`: the pill simply
/// clips more or less of it.
fn volume_layout(anchor: Pos2, expand: f32) -> (Rect, Rect, Rect) {
    let expand = expand.clamp(0.0, 1.0);
    let speaker = Rect::from_min_size(
        pos2(anchor.x - SPEAKER_W, anchor.y),
        vec2(SPEAKER_W, SPEAKER_H),
    );
    let slider = Rect::from_min_size(
        pos2(
            speaker.left() - VOLUME_GAP - VOLUME_SLIDER_W,
            speaker.center().y - VOLUME_SLIDER_H * 0.5,
        ),
        vec2(VOLUME_SLIDER_W, VOLUME_SLIDER_H),
    );
    let hidden_w = VOLUME_PAD_L + VOLUME_SLIDER_W + VOLUME_GAP;
    let pill = Rect::from_min_max(
        pos2(speaker.right() - SPEAKER_W - hidden_w * expand, speaker.top()),
        speaker.max,
    );
    (pill, speaker, slider)
}

/// Paints the volume slider track inside `rect`, already clipped by the caller
/// to the pill. `shown` is the volume to display (0.0 to 1.0); `active`
/// enlarges the knob while the slider is hovered or dragged.
fn paint_volume_slider(painter: &egui::Painter, rect: Rect, shown: f32, active: bool) {
    let shown = shown.clamp(0.0, 1.0);
    let mid_y = rect.center().y;
    let track = Rect::from_min_max(
        pos2(rect.left(), mid_y - 2.0),
        pos2(rect.right(), mid_y + 2.0),
    );
    painter.rect_filled(track, CornerRadius::same(2), Color32::from_white_alpha(64));
    let knob_x = track.left() + track.width() * shown;
    if knob_x > track.left() {
        let fill = Rect::from_min_max(track.min, pos2(knob_x, track.bottom()));
        painter.rect_filled(fill, CornerRadius::same(2), Color32::from_gray(238));
    }
    painter.circle_filled(
        pos2(knob_x, mid_y),
        if active { 6.0 } else { 5.0 },
        Color32::from_gray(246),
    );
}

/// Paints a speaker glyph centred at `center`: a small box with a cone, sound
/// waves to the right for `waves` (0, 1 or 2, following the volume), and a
/// cross instead of waves when `muted`.
fn paint_speaker_icon(painter: &egui::Painter, center: Pos2, color: Color32, muted: bool, waves: u8) {
    let ox = if muted { -1.5 } else { 0.0 };
    let at = |x: f32, y: f32| pos2(center.x + x + ox, center.y + y);

    // Back box of the speaker.
    let box_rect = Rect::from_min_max(at(-8.0, -3.2), at(-3.8, 3.2));
    painter.rect_filled(box_rect, CornerRadius::same(1), color);
    // Cone.
    painter.add(egui::Shape::convex_polygon(
        vec![at(-3.8, -3.2), at(1.5, -8.0), at(1.5, 8.0), at(-3.8, 3.2)],
        color,
        egui::Stroke::NONE,
    ));

    if muted {
        let stroke = egui::Stroke::new(1.6, color);
        painter.add(egui::Shape::line(vec![at(5.0, -3.5), at(10.5, 3.5)], stroke));
        painter.add(egui::Shape::line(vec![at(10.5, -3.5), at(5.0, 3.5)], stroke));
        return;
    }

    // Sound waves: short arcs opening to the right of the cone.
    let radii: &[f32] = match waves {
        0 => &[],
        1 => &[6.0],
        _ => &[5.0, 9.0],
    };
    for &r in radii {
        let steps = 6;
        let points: Vec<Pos2> = (0..=steps)
            .map(|i| {
                let a = (-42.0 + 84.0 * i as f32 / steps as f32).to_radians();
                at(1.5 + r * a.cos(), r * a.sin())
            })
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.6, color)));
    }
}

/// Chip text for a logged-in account: `@handle`, falling back to the saved
/// handle or "Logged in" when the account endpoint had no username.
fn account_label(info: &AccountInfo, saved_username: Option<&str>) -> String {
    let handle = info.username.trim().trim_start_matches('@');
    if !handle.is_empty() {
        return format!("@{handle}");
    }
    fallback_account_label(saved_username)
}

fn fallback_account_label(saved_username: Option<&str>) -> String {
    match saved_username
        .map(|name| name.trim().trim_start_matches('@'))
        .filter(|name| !name.is_empty())
    {
        Some(name) => format!("@{name}"),
        None => "Logged in".to_owned(),
    }
}

/// First line of an error as shown on the QR screen (anyhow chains joined).
fn clean_error_text(message: &str) -> String {
    let text = message.trim();
    if text.is_empty() {
        "Something went wrong. Try again.".to_owned()
    } else {
        text.to_owned()
    }
}

/// Decodes the QR PNG and uploads it as a texture named "qr" with nearest
/// filtering so the modules stay crisp at any scale.
fn build_qr_texture(
    png: &[u8],
    ctx: &egui::Context,
) -> anyhow::Result<(egui::TextureHandle, [usize; 2])> {
    let decoded = decode_qr_png(png)?;
    let size = [decoded.width as usize, decoded.height as usize];
    let image = egui::ColorImage::from_rgba_unmultiplied(size, &decoded.rgba);
    let texture = ctx.load_texture("qr", image, TextureOptions::NEAREST);
    Ok((texture, size))
}

/// QR login worker: owns the `QrLogin`, starts it, reports the PNG, then polls
/// every `QR_POLL_INTERVAL` until a verdict or the cancel flag. Every message
/// carries `generation` so the UI can drop output from a replaced worker.
fn qr_worker(
    tx: mpsc::Sender<QrMsg>,
    code_rx: Receiver<String>,
    cancel: Arc<AtomicBool>,
    generation: u64,
    ctx: egui::Context,
) {
    let send = |event: QrEvent| {
        let _ = tx.send(QrMsg { generation, event });
        ctx.request_repaint();
    };

    let mut login = match QrLogin::start() {
        Ok(login) => login,
        Err(err) => {
            send(QrEvent::StartFailed(format!("{err:#}")));
            return;
        }
    };
    {
        let qr = login.qr();
        send(QrEvent::Started {
            png: qr.png.clone(),
            expires_in_secs: qr.expires_in_secs,
        });
    }

    let deadline = Instant::now() + QR_WORKER_MAX_LIFETIME;
    let mut last: Option<QrStatus> = None;
    while !cancel.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(QR_POLL_INTERVAL);
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let status = login.poll_cancellable(&cancel);
        // TikTok rate-limits QR polling per IP (error_code 7). The code stays on screen: wait out
        // the throttle and poll the same QR again; once it expires the signer reports Expired and
        // the UI shows a fresh code. Other errors are terminal until the user retries.
        if let QrStatus::Error(ref message) = status {
            if message.starts_with("throttled:") && Instant::now() < deadline {
                std::thread::sleep(QR_THROTTLE_BACKOFF);
                continue;
            }
        }
        if matches!(status, QrStatus::Error(ref message) if message == "login cancelled") {
            break;
        }
        if matches!(status, QrStatus::TwoFactorRequired) {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            if let Err(err) = login.send_two_factor_code() {
                send(QrEvent::Status(QrStatus::Error(format!(
                    "two-factor authentication is required, but the verification code could not be sent: {err:#}"
                ))));
                break;
            }
            send(QrEvent::TwoFactorPrompt);
            let mut verified = false;
            let mut stopped = false;
            while !verified && !stopped {
                if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                    stopped = true;
                    break;
                }
                let code = match code_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(code) => code,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        stopped = true;
                        break;
                    }
                };
                if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                    stopped = true;
                    break;
                }
                match login.verify_two_factor_code(&code) {
                    Ok(()) => {
                        send(QrEvent::TwoFactorVerifying);
                        verified = true;
                    }
                    Err(err) => send(QrEvent::TwoFactorError(format!("{err:#}"))),
                }
            }
            if stopped {
                break;
            }
            // Poll again; the next confirmed response carries the session.
            last = None;
            continue;
        }
        let terminal = matches!(
            status,
            QrStatus::Confirmed(_) | QrStatus::Expired | QrStatus::Error(_)
        );
        // Send every non-Waiting status; a repeat "waiting" would only wake the UI for nothing.
        let changed = !matches!(status, QrStatus::Waiting)
            || !matches!(last, Some(QrStatus::Waiting));
        if changed {
            last = Some(status.clone());
            send(QrEvent::Status(status));
        }
        if terminal {
            // Cancel raced with a confirmation that was already saved: remove the session file so
            // the next launch stays logged out.
            if matches!(last, Some(QrStatus::Confirmed(_))) && cancel.load(Ordering::SeqCst) {
                let _ = tiktok_signer::logout();
            }
            break;
        }
    }
}

/// Refill worker body: one paged pull with the shape that fits the login
/// state. Only a typed `SessionExpired` from the signer (TikTok rejected the
/// session: error code 13 or HTTP 401/403) raises the re-login banner; network
/// failures, throttles and empty bodies stay plain errors with the long cooldown.
fn run_refill(cursor: Option<String>, logged_in: bool) -> RefillResult {
    let shape = if logged_in { LOGGED_IN_REFILL } else { ANON_REFILL };
    let page = fetch_recommend_page(cursor.as_deref(), shape.count, shape.max_pages, shape.min_items);
    let auth_expired = page
        .as_ref()
        .err()
        .is_some_and(|err| err.downcast_ref::<tiktok_signer::SessionExpired>().is_some());
    RefillResult { page, auth_expired }
}

/// Applies the paging half of a successful refill: advances to the page's
/// cursor when there is more to pull, or marks the feed exhausted on
/// `has_more == false` (or a lapsed cursor). Returns whether more pages remain.
fn advance_cursor(state: &mut RefillState, page_cursor: Option<String>, has_more: bool) -> bool {
    if !has_more {
        state.exhausted = true;
        state.cursor = None;
        return false;
    }
    if page_cursor.is_some() {
        state.cursor = page_cursor;
    }
    true
}

fn rects_contain(rects: &[Rect], p: Pos2) -> bool {
    rects.iter().any(|r| r.contains(p))
}

#[cfg(test)]
mod tests {
    use super::{
        account_label, action_result, advance_cursor, compact, cover_crop, fitted_aspect_size,
        interact_rail_cells, load_app_icon, merge_new, rects_contain, rollback_like, rollback_save,
        short_text, tnktok_share_url, volume_layout, wheel_delta_pages, RefillState,
        ASPECT_TOLERANCE, MAX_FEED_ITEMS, MIN_INNER_H, MIN_INNER_W, SPEAKER_H, SPEAKER_W,
        VOLUME_GAP, VOLUME_PAD_L, VOLUME_SLIDER_W, WHEEL_POINTS_PER_PAGE,
    };
    use crate::model::FeedItem;
    use eframe::egui::{pos2, vec2, MouseWheelUnit, Rect};
    use tiktok_signer::AccountInfo;

    #[test]
    fn load_app_icon_decodes_embedded_png() {
        let icon = load_app_icon().expect("embedded icon.png should decode");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn tnktok_share_url_replaces_domain_and_handles_missing_author() {
        assert_eq!(
            tnktok_share_url("someuser", "1234567890"),
            "https://www.tnktok.com/@someuser/video/1234567890"
        );
        assert_eq!(
            tnktok_share_url("", "1234567890"),
            "https://www.tnktok.com/video/1234567890"
        );
    }

    #[test]
    fn interact_rail_cells_stacks_four_non_overlapping_cells() {
        let page = Rect::from_min_size(pos2(0.0, 0.0), vec2(540.0, 960.0));
        let cells = interact_rail_cells(page);
        for w in cells.windows(2) {
            assert_eq!(w[0].bottom(), w[1].top());
            assert_eq!(w[0].left(), w[1].left());
        }
    }

    #[test]
    fn separate_interact_rects_leave_center_video_open() {
        let toggle = Rect::from_min_size(pos2(12.0, 44.0), vec2(140.0, 24.0));
        let rail = Rect::from_min_size(pos2(380.0, 420.0), vec2(48.0, 56.0));
        let rects = [toggle, rail];
        assert!(rects_contain(&rects, toggle.center()));
        assert!(rects_contain(&rects, rail.center()));
        assert!(!rects_contain(&rects, pos2(200.0, 300.0)));
    }

    #[test]
    fn volume_pill_grows_left_from_the_speaker_and_keeps_the_slider_in_place() {
        let anchor = pos2(438.0, 60.0);
        let (pill, speaker, slider) = volume_layout(anchor, 0.0);
        // Collapsed: the pill is exactly the speaker button.
        assert_eq!(pill, speaker);
        assert_eq!(speaker.right(), anchor.x);
        assert_eq!(speaker.top(), anchor.y);
        assert_eq!((speaker.width(), speaker.height()), (SPEAKER_W, SPEAKER_H));

        // Open: the pill reaches past the slider with its left padding.
        let (open, speaker_open, slider_open) = volume_layout(anchor, 1.0);
        assert_eq!(speaker_open, speaker);
        assert_eq!(slider_open, slider);
        assert_eq!(open.right(), speaker.right());
        assert_eq!(open.left(), slider.left() - VOLUME_PAD_L);
        // The slider sits between the pill's left edge and the speaker.
        assert_eq!(slider.right(), speaker.left() - VOLUME_GAP);
        assert_eq!(slider.width(), VOLUME_SLIDER_W);
        assert!(open.width() > pill.width());

        // Halfway: the pill grows monotonically between the two, speaker fixed.
        let (half, _, _) = volume_layout(anchor, 0.5);
        assert!(half.left() < pill.left() && half.left() > open.left());
        assert_eq!(half.right(), speaker.right());
    }

    #[test]
    fn fitted_aspect_size_snaps_to_9_by_16_and_follows_the_dragged_side() {
        // Already 9:16, and anything within the tolerance, is left alone.
        assert!(fitted_aspect_size(vec2(450.0, 800.0), None).is_none());
        assert!(fitted_aspect_size(vec2(450.0 + ASPECT_TOLERANCE - 0.01, 800.0), None).is_none());
        assert!(fitted_aspect_size(vec2(0.0, 800.0), None).is_none());

        // No previous size: keep the height and derive the width.
        let out = fitted_aspect_size(vec2(600.0, 800.0), None).expect("off ratio");
        assert!((out.x - 450.0).abs() < 0.01 && (out.y - 800.0).abs() < 0.01, "{out:?}");

        // Height-only drag (bottom edge): the width follows the new height.
        let out = fitted_aspect_size(vec2(450.0, 900.0), Some(vec2(450.0, 800.0))).expect("off ratio");
        assert!((out.x - 506.25).abs() < 0.01 && (out.y - 900.0).abs() < 0.01, "{out:?}");

        // Width-only drag (side edge): the height follows the new width.
        let out = fitted_aspect_size(vec2(500.0, 800.0), Some(vec2(450.0, 800.0))).expect("off ratio");
        assert!((out.x - 500.0).abs() < 0.01 && (out.y - 888.89).abs() < 0.01, "{out:?}");

        // Corner drag (both sides move): height wins, width snaps back in line.
        let out = fitted_aspect_size(vec2(520.0, 860.0), Some(vec2(450.0, 800.0))).expect("off ratio");
        assert!((out.x - 483.75).abs() < 0.01 && (out.y - 860.0).abs() < 0.01, "{out:?}");

        // The snapped size is accepted on the next frame, so the lock cannot oscillate.
        assert!(fitted_aspect_size(out, Some(vec2(520.0, 860.0))).is_none());

        // Below the minimum, the result stays at the minimum, which is 9:16 itself.
        let out = fitted_aspect_size(vec2(300.0, 500.0), None).expect("off ratio");
        assert_eq!((out.x, out.y), (MIN_INNER_W, MIN_INNER_H));
        let out = fitted_aspect_size(vec2(300.0, 900.0), Some(vec2(300.0, 800.0))).expect("off ratio");
        assert!((out.y - 900.0).abs() < 0.01 && out.x >= MIN_INNER_W, "{out:?}");
    }

    #[test]
    fn one_wheel_notch_is_one_page_and_pixel_deltas_accumulate() {
        // A mouse wheel notch arrives as one line and must be a whole page.
        assert_eq!(wheel_delta_pages(MouseWheelUnit::Line, -1.0), -1.0);
        assert_eq!(wheel_delta_pages(MouseWheelUnit::Line, 3.0), 3.0);
        // Page events are already in pages.
        assert_eq!(wheel_delta_pages(MouseWheelUnit::Page, -1.0), -1.0);
        // Trackpad pixels: a full threshold is one page, half is half.
        assert_eq!(
            wheel_delta_pages(MouseWheelUnit::Point, -WHEEL_POINTS_PER_PAGE),
            -1.0
        );
        assert_eq!(
            wheel_delta_pages(MouseWheelUnit::Point, -WHEEL_POINTS_PER_PAGE / 2.0),
            -0.5
        );
    }

    #[test]
    fn refill_cursor_advances_and_exhausts_on_has_more_false() {
        // First pull: no cursor in, advanced to the page's token.
        let mut state = RefillState::default();
        assert!(state.cursor.is_none() && !state.exhausted);
        assert!(advance_cursor(&mut state, Some("page-2".to_owned()), true));
        assert_eq!(state.cursor.as_deref(), Some("page-2"));
        assert!(!state.exhausted);

        // Second pull: token passed back unmodified and replaced by the next one.
        assert!(advance_cursor(&mut state, Some("page-3".to_owned()), true));
        assert_eq!(state.cursor.as_deref(), Some("page-3"));
        assert!(!state.exhausted);

        // `has_more == false` marks the feed exhausted and drops the token.
        assert!(!advance_cursor(&mut state, Some("ignored".to_owned()), false));
        assert!(state.exhausted);
        assert!(state.cursor.is_none());
    }

    #[test]
    fn refill_keeps_the_old_cursor_when_a_page_has_more_but_no_token() {
        let mut state = RefillState::default();
        assert!(advance_cursor(&mut state, Some("page-2".to_owned()), true));
        // Anonymous-style reply: hasMore true, no cursor. Keep polling from the last token.
        assert!(advance_cursor(&mut state, None, true));
        assert_eq!(state.cursor.as_deref(), Some("page-2"));
        assert!(!state.exhausted);

        // Same on a fresh feed: no token yet stays None and the feed is not exhausted.
        let mut fresh = RefillState::default();
        assert!(advance_cursor(&mut fresh, None, true));
        assert!(fresh.cursor.is_none());
        assert!(!fresh.exhausted);
    }

    #[test]
    fn account_label_prefers_the_live_handle_then_the_saved_one() {
        let info = AccountInfo {
            username: "alice".to_owned(),
            nickname: "Alice".to_owned(),
            user_id: "1".to_owned(),
        };
        assert_eq!(account_label(&info, Some("old")), "@alice");
        assert_eq!(account_label(&info, None), "@alice");

        let at_handle = AccountInfo {
            username: "@bob".to_owned(),
            ..Default::default()
        };
        assert_eq!(account_label(&at_handle, None), "@bob");

        let empty = AccountInfo::default();
        assert_eq!(account_label(&empty, Some("saved_user")), "@saved_user");
        assert_eq!(account_label(&empty, Some("  ")), "Logged in");
        assert_eq!(account_label(&empty, None), "Logged in");
    }

    fn item(id: &str) -> FeedItem {
        FeedItem {
            id: id.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn merge_new_dedupes_by_id_and_keeps_order() {
        let mut existing = vec![item("a"), item("b")];
        let batch = vec![item("b"), item("c"), item("a"), item("d"), item("c")];
        assert_eq!(merge_new(&mut existing, batch), 2);
        let ids: Vec<&str> = existing.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "c", "d"]);

        assert_eq!(merge_new(&mut existing, vec![item("a"), item("d")]), 0);
        assert_eq!(existing.len(), 4);
    }

    #[test]
    fn merge_new_keeps_repeated_empty_ids() {
        let mut existing = vec![item("")];
        let batch = vec![item(""), item("x"), item("")];
        assert_eq!(merge_new(&mut existing, batch), 3);
        assert_eq!(existing.len(), 4);
    }

    #[test]
    fn merge_new_stops_at_the_feed_cap() {
        let mut existing: Vec<FeedItem> = (0..MAX_FEED_ITEMS - 1)
            .map(|i| item(&i.to_string()))
            .collect();
        let batch: Vec<FeedItem> = (0..10).map(|i| item(&format!("new-{i}"))).collect();
        assert_eq!(merge_new(&mut existing, batch), 1);
        assert_eq!(existing.len(), MAX_FEED_ITEMS);
        assert_eq!(existing.last().map(|i| i.id.as_str()), Some("new-0"));
    }

    #[test]
    fn compact_formats_k_m_b() {
        assert_eq!(compact(0), "0");
        assert_eq!(compact(22), "22");
        assert_eq!(compact(999), "999");
        assert_eq!(compact(1_000), "1.0K");
        assert_eq!(compact(13_700), "13.7K");
        assert_eq!(compact(377_100), "377.1K");
        assert_eq!(compact(999_949), "999.9K");
        assert_eq!(compact(999_950), "1.0M");
        assert_eq!(compact(3_200_000), "3.2M");
        assert_eq!(compact(2_400_000_000), "2.4B");
    }

    #[test]
    fn cover_crop_keeps_the_short_axis_full() {
        // 9:16 video in a slightly wider window: crop a sliver of the sides.
        let (u, v) = cover_crop(540.0, 960.0, 460.0, 820.0);
        let expected_u = (460.0 / 820.0) / (540.0 / 960.0);
        assert!((u - expected_u).abs() < 1e-6);
        assert_eq!(v, 1.0);

        // 16:9 video in a tall window: scale to the height, crop most of the width.
        let (u, v) = cover_crop(1920.0, 1080.0, 460.0, 820.0);
        let expected_u = (460.0 / 820.0) / (1920.0 / 1080.0);
        assert!((u - expected_u).abs() < 1e-6);
        assert_eq!(v, 1.0);

        // Same video in a wide window: full width, crop top and bottom.
        let (u, v) = cover_crop(1920.0, 1080.0, 1600.0, 820.0);
        assert_eq!(u, 1.0);
        let expected_v = (1920.0 / 1080.0) / (1600.0 / 820.0);
        assert!((v - expected_v).abs() < 1e-6);

        // Identical aspect ratios keep everything.
        let (u, v) = cover_crop(540.0, 960.0, 270.0, 480.0);
        assert!((u - 1.0).abs() < 1e-6 && (v - 1.0).abs() < 1e-6);
    }

    #[test]
    fn layout_capped_limits_rows_without_panicking() {
        use super::layout_capped;
        use eframe::egui;
        use egui::{Color32, FontId};

        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 400.0),
            )),
            ..Default::default()
        };
        let mut checked = false;
        let output = ctx.run_ui(input, |ui| {
            let painter = ui.painter();
            let font = FontId::proportional(14.0);

            let short = layout_capped(painter, "short caption", &font, Color32::WHITE, 200.0, 4);
            assert_eq!(short.rows.len(), 1);

            let long_text = "a long caption that keeps going and going ".repeat(8);
            let capped = layout_capped(painter, &long_text, &font, Color32::WHITE, 200.0, 4);
            assert_eq!(capped.rows.len(), 4);
            assert!(capped.size().x <= 200.0 + 0.5);

            // A single unbroken word still has to be cut at a character boundary.
            let unbroken = "x".repeat(400);
            let capped = layout_capped(painter, &unbroken, &font, Color32::WHITE, 160.0, 3);
            assert!(capped.rows.len() <= 3);
            checked = true;
        });
        output.drop_without_applying_deltas();
        assert!(checked, "the egui pass did not run");
    }

    #[test]
    fn like_and_save_rollbacks_undo_the_optimistic_change() {
        let mut items = vec![FeedItem {
            id: "a".to_owned(),
            likes: 10,
            ..Default::default()
        }];
        // Optimistic like: count went 10 -> 11, flag true, then the request failed.
        items[0].digged = true;
        items[0].likes = 11;
        rollback_like(&mut items, "a", true);
        assert!(!items[0].digged);
        assert_eq!(items[0].likes, 10);

        // Optimistic unlike from zero never goes negative on rollback.
        items[0].likes = 0;
        rollback_like(&mut items, "a", false);
        assert!(items[0].digged);
        assert_eq!(items[0].likes, 1, "rollback adds the like back");

        // Rollback for an id that left the feed is a no-op.
        rollback_like(&mut items, "missing", true);
        assert_eq!(items[0].likes, 1);

        items[0].collected = true;
        rollback_save(&mut items, "a", true);
        assert!(!items[0].collected);
        items[0].collected = false;
        rollback_save(&mut items, "a", false);
        assert!(items[0].collected);
    }

    #[test]
    fn interaction_errors_are_shortened_and_expiry_is_detected() {
        assert_eq!(short_text("  a\n b\tc  ", 20), "a b c");
        assert_eq!(short_text("abcdefghij", 5), "abcd…");

        let (outcome, expired) = action_result(Ok(()));
        assert!(outcome.is_ok() && !expired);

        let plain = anyhow::anyhow!("TikTok API error (status_code 10201)");
        let (outcome, expired) = action_result(Err(plain));
        assert_eq!(outcome.unwrap_err(), "TikTok API error (status_code 10201)");
        assert!(!expired);

        let typed: anyhow::Error =
            anyhow::Error::new(tiktok_signer::SessionExpired("rejected".to_owned()));
        let (outcome, expired) = action_result(Err(typed));
        assert!(outcome.unwrap_err().contains("rejected"));
        assert!(expired);
    }
}
