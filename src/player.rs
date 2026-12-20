use crate::model::Frame;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, OutputCallbackInfo, SampleFormat, SizedSample, StreamConfig};
use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// ffmpeg executable. Resolved through PATH; change this to point at a bundled copy.
pub const FFMPEG_BIN: &str = "ffmpeg";

pub const FRAME_WIDTH: u32 = 540;
pub const FRAME_HEIGHT: u32 = 960;
const FRAME_BYTES: usize = (FRAME_WIDTH * FRAME_HEIGHT * 4) as usize;
/// Frame rate every video is converted to, and the clock the frame queue is timed against.
const VIDEO_FPS: u64 = 30;
const VIDEO_FILTER: &str =
    "scale=540:960:force_original_aspect_ratio=decrease,pad=540:960:(ow-iw)/2:(oh-ih)/2";
/// Decoded frames buffered ahead of the display clock (about a third of a second).
const VIDEO_QUEUE_FRAMES: usize = 10;
/// The ring holds this many seconds of audio; the reader blocks when it is full.
const RING_BUFFER_SECS: usize = 2;
/// The callback waits for this much audio before it starts playing, so a jittery start
/// or a slow network read never reaches the speakers as a gap.
const AUDIO_PREBUFFER_SECS: f32 = 0.15;
/// How long `Drop` waits for the worker to kill its children.
const SHUTDOWN_WAIT: Duration = Duration::from_millis(1500);

/// Referer the media CDN expects on video and audio requests.
const MEDIA_REFERER: &str = "https://www.tiktok.com/";

enum Cmd {
    /// URL plus the `tt_chain_token` cookie of the session the URL was issued to.
    Load(String, String),
    /// Coordinated restart requested by a reader thread for `gen` after EOF/error.
    Restart(u64, String, String),
    Stop,
    Shutdown,
}

/// Lock-free single-producer single-consumer ring of `f32` samples. The audio reader
/// fills it and the output callback drains it without ever blocking each other.
struct SpscRing {
    slots: Box<[AtomicU32]>,
    mask: usize,
    /// Next write position. Written only by the producer.
    head: AtomicUsize,
    /// Next read position. Written only by the consumer.
    tail: AtomicUsize,
}

impl SpscRing {
    fn new(capacity: usize) -> Self {
        let cap = capacity.next_power_of_two().max(2);
        let mut slots = Vec::with_capacity(cap);
        for _ in 0..cap {
            slots.push(AtomicU32::new(0));
        }
        SpscRing {
            slots: slots.into_boxed_slice(),
            mask: cap - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// Samples ready to pop.
    fn len(&self) -> usize {
        let head = self.head.load(Acquire);
        let tail = self.tail.load(Acquire);
        head.wrapping_sub(tail)
    }

    /// Producer only. Writes as many samples as fit and returns how many were taken.
    fn push(&self, samples: &[f32]) -> usize {
        let tail = self.tail.load(Acquire);
        let head = self.head.load(Relaxed);
        let room = self.slots.len() - head.wrapping_sub(tail);
        let n = samples.len().min(room);
        for (i, s) in samples[..n].iter().enumerate() {
            self.slots[head.wrapping_add(i) & self.mask].store(s.to_bits(), Relaxed);
        }
        self.head.store(head.wrapping_add(n), Release);
        n
    }

    /// Consumer only. The sample `index` positions after the tail.
    fn peek(&self, index: usize) -> f32 {
        let tail = self.tail.load(Relaxed);
        let bits = self.slots[tail.wrapping_add(index) & self.mask].load(Relaxed);
        f32::from_bits(bits)
    }

    /// Consumer only. Releases the first `n` samples.
    fn consume(&self, n: usize) {
        let tail = self.tail.load(Relaxed);
        self.tail.store(tail.wrapping_add(n), Release);
    }

    /// Consumer only. Drops everything queued so far.
    fn clear(&self) {
        let head = self.head.load(Acquire);
        self.tail.store(head, Release);
    }
}

struct AudioShared {
    ring: SpscRing,
    channels: usize,
    rate: u32,
    /// A URL is loaded and not stopped.
    active: AtomicBool,
    /// Readers pause by waiting instead of decoding and discarding, so a paused video
    /// resumes exactly where it stopped.
    paused: AtomicBool,
    muted: AtomicBool,
    /// Output gain as `f32` bits, 0.0 (silent) to 1.0 (full scale).
    volume: AtomicU32,
    /// Samples the output has played, interleaved across all channels. This is the
    /// media clock video frames are timed against. When there is no output stream,
    /// a timer thread advances it instead.
    played: AtomicU64,
    /// No audio for the current video (no device, or the audio stream failed). The
    /// clock keeps running in real time and the output stays silent.
    bypass: AtomicBool,
    /// Last sample handed to the output; held and faded out on an underrun so a gap
    /// never becomes a hard step to zero.
    last: AtomicU32,
    /// Set once the current stream has decoded at least one video frame, so audio
    /// waits at t=0 instead of racing ahead during a delayed video start.
    video_ready: AtomicBool,
    /// Set when a new video loads: the callback drops whatever is queued and waits for
    /// the prebuffer before playing again.
    flush: AtomicBool,
}

impl AudioShared {
    fn new(channels: usize, rate: u32, muted: bool, bypass: bool) -> Self {
        let cap = RING_BUFFER_SECS.max(1) * rate as usize * channels;
        AudioShared {
            ring: SpscRing::new(cap),
            channels,
            rate,
            active: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            muted: AtomicBool::new(muted),
            volume: AtomicU32::new(1.0f32.to_bits()),
            played: AtomicU64::new(0),
            bypass: AtomicBool::new(bypass),
            last: AtomicU32::new(0),
            video_ready: AtomicBool::new(false),
            flush: AtomicBool::new(false),
        }
    }

    fn is_active(&self) -> bool {
        self.active.load(SeqCst)
    }

    fn is_paused(&self) -> bool {
        self.paused.load(SeqCst)
    }

    /// Samples the callback wants queued before it starts playing.
    fn prebuffer(&self) -> usize {
        (self.rate as f32 * self.channels as f32 * AUDIO_PREBUFFER_SECS) as usize
    }
}

/// One decoded frame from the queue; `index` is its position on the 30 fps media grid.
struct QueuedFrame {
    index: u64,
    frame: Frame,
}

struct Shared {
    frames: Mutex<VecDeque<QueuedFrame>>,
    /// Bumped whenever the current stream must be abandoned. Reader threads compare
    /// against the value they captured at spawn and stop once it moves.
    gen: AtomicU64,
    error: Mutex<Option<String>>,
    audio: Arc<AudioShared>,
    /// False when no output stream could be opened; no audio child is spawned then.
    has_stream: bool,
}

impl Shared {
    fn set_error(&self, msg: String) {
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
    }

    fn clear_error(&self) {
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn is_current(&self, gen: u64) -> bool {
        self.gen.load(SeqCst) == gen
    }

    /// Makes every running reader stale and drops buffered frames and audio.
    fn invalidate(&self) {
        self.gen.fetch_add(1, SeqCst);
        self.frames.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.audio.flush.store(true, SeqCst);
    }

    /// Restarts the media clock from zero for a new load.
    fn reset_clock(&self) {
        self.audio.flush.store(true, SeqCst);
        self.audio.played.store(0, SeqCst);
        self.audio.last.store(0, SeqCst);
        self.audio.video_ready.store(false, SeqCst);
        self.audio.bypass.store(!self.has_stream, SeqCst);
        self.audio.ring.clear();
    }

    /// Waits while paused; returns false if the reader went stale meanwhile.
    fn wait_while_paused(&self, gen: u64) -> bool {
        loop {
            if !self.is_current(gen) {
                return false;
            }
            if !self.audio.is_paused() {
                return true;
            }
            thread::sleep(Duration::from_millis(4));
        }
    }
}

/// Decodes one video at a time via ffmpeg child processes on a worker thread
/// and plays its audio through cpal. Cheap to keep one `Player` per feed slot.
pub struct Player {
    shared: Arc<Shared>,
    tx: Sender<Cmd>,
    done: Mutex<Option<Receiver<()>>>,
    /// Kept alive for as long as the player exists; dropping it stops the callback.
    _stream: Option<cpal::Stream>,
}

impl Player {
    /// Spawns the worker thread. Audio device problems are reported through
    /// `last_error` and never fail construction: video then plays on a timer clock.
    pub fn new(muted: bool) -> anyhow::Result<Player> {
        let (stream, audio, audio_err) = init_audio(muted);
        let has_stream = stream.is_some();

        let shared = Arc::new(Shared {
            frames: Mutex::new(VecDeque::with_capacity(VIDEO_QUEUE_FRAMES)),
            gen: AtomicU64::new(0),
            error: Mutex::new(audio_err),
            audio,
            has_stream,
        });

        if !has_stream {
            // No audio device: advance the media clock in real time so video still plays.
            let weak = Arc::downgrade(&shared);
            thread::Builder::new()
                .name("player-clock".into())
                .spawn(move || silent_clock(weak))
                .map_err(|e| anyhow::anyhow!("failed to spawn player clock thread: {e}"))?;
        }

        let (tx, rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker_shared = shared.clone();
        let restart_tx = tx.clone();
        thread::Builder::new()
            .name("player-worker".into())
            .spawn(move || worker_loop(worker_shared, rx, restart_tx, done_tx))
            .map_err(|e| anyhow::anyhow!("failed to spawn player worker thread: {e}"))?;

        Ok(Player { shared, tx, done: Mutex::new(Some(done_rx)), _stream: stream })
    }

    /// Loads `url`, starts decoding from the first frame, loops until replaced.
    /// `tt_chain_token` is the session cookie the URL was issued to; the media host
    /// rejects requests without it (`""` for local files and anonymous seed URLs).
    pub fn load(&self, url: &str, tt_chain_token: &str) {
        if url.is_empty() {
            self.stop();
            return;
        }
        // Take effect for the UI immediately; the worker only cleans up and spawns.
        self.shared.audio.active.store(true, SeqCst);
        self.shared.audio.paused.store(false, SeqCst);
        self.shared.invalidate();
        let _ = self.tx.send(Cmd::Load(url.to_string(), tt_chain_token.to_string()));
    }

    /// Stops playback and releases the decoder.
    pub fn stop(&self) {
        self.shared.audio.active.store(false, SeqCst);
        self.shared.audio.paused.store(false, SeqCst);
        self.shared.invalidate();
        let _ = self.tx.send(Cmd::Stop);
    }

    /// Pauses or resumes decoding and audio in place: the readers wait while paused,
    /// so the picture and sound continue exactly where they stopped.
    pub fn pause(&self, paused: bool) {
        self.shared.audio.paused.store(paused, SeqCst);
    }

    /// Mutes or unmutes audio without restarting playback.
    pub fn set_muted(&self, muted: bool) {
        self.shared.audio.muted.store(muted, SeqCst);
    }

    /// Sets output gain, clamped to 0.0 (silent) through 1.0 (full scale).
    /// Applied by the audio callback, so it takes effect without a restart.
    pub fn set_volume(&self, volume: f32) {
        self.shared
            .audio
            .volume
            .store(volume.clamp(0.0, 1.0).to_bits(), SeqCst);
    }

    /// Next frame that is due at the current media clock, if one has been decoded.
    /// Frames are timed against the audio the output has actually played, so picture
    /// and sound stay together; intermediate stale frames are skipped, while the
    /// newest frame already due is still shown so a UI stall never freezes video.
    pub fn take_frame(&self) -> Option<Frame> {
        let audio = &self.shared.audio;
        let played = audio.played.load(SeqCst);
        // Media frame due now: samples / channels = sample frames, times fps / rate.
        let due = played * VIDEO_FPS / (audio.channels as u64 * audio.rate as u64);
        let mut queue = self.shared.frames.lock().unwrap_or_else(|p| p.into_inner());
        pick_due_frame(&mut queue, due)
    }

    /// Latest human-readable error, cleared when a new `load` starts.
    pub fn last_error(&self) -> Option<String> {
        self.shared.error.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// True while a video has been loaded and is not paused.
    pub fn is_playing(&self) -> bool {
        self.shared.audio.is_active() && !self.shared.audio.is_paused()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.audio.active.store(false, SeqCst);
        // Bump the generation first: reader threads stop storing and exit even if
        // the worker takes a moment to pick up the shutdown command.
        self.shared.invalidate();
        let _ = self.tx.send(Cmd::Shutdown);
        let rx = self.done.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(rx) = rx {
            let _ = rx.recv_timeout(SHUTDOWN_WAIT);
        }
    }
}

/// Advances the media clock for a player that has no audio device.
fn silent_clock(shared: std::sync::Weak<Shared>) {
    let mut last = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(10));
        let Some(shared) = shared.upgrade() else { return; };
        let now = Instant::now();
        let elapsed = now - last;
        last = now;
        let audio = &shared.audio;
        if audio.is_active() && !audio.is_paused() && !shared.has_stream {
            let ns = elapsed.as_nanos() as u64;
            let samples = ns * audio.rate as u64 * audio.channels as u64 / 1_000_000_000;
            audio.played.fetch_add(samples, SeqCst);
        }
    }
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

struct Pipeline {
    video: Arc<Mutex<Option<Child>>>,
    audio: Option<Arc<Mutex<Option<Child>>>>,
    handles: Vec<JoinHandle<()>>,
}

fn lock_child(slot: &Mutex<Option<Child>>) -> std::sync::MutexGuard<'_, Option<Child>> {
    slot.lock().unwrap_or_else(|p| p.into_inner())
}

/// Kills and reaps the child held in `slot`, including its whole process tree.
/// ffmpeg may be a shim that launches the real decoder as a grandchild; killing
/// only the shim would leave that decoder running.
fn kill_child(slot: &Mutex<Option<Child>>) {
    let child = lock_child(slot).take();
    if let Some(mut child) = child {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ = Command::new("taskkill")
                .args(["/PID", &child.id().to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn pick_due_frame(queue: &mut VecDeque<QueuedFrame>, due: u64) -> Option<Frame> {
    let mut picked = None;
    while queue.front().is_some_and(|q| q.index <= due) {
        picked = queue.pop_front().map(|q| q.frame);
    }
    picked
}

fn audio_ready_to_start(played: u64, video_ready: bool, ring_len: usize, prebuffer: usize) -> bool {
    played > 0 || (video_ready && ring_len >= prebuffer)
}

fn should_restart_for_gen(current_gen: u64, request_gen: u64) -> bool {
    current_gen == request_gen
}

fn worker_loop(
    shared: Arc<Shared>,
    rx: Receiver<Cmd>,
    restart_tx: Sender<Cmd>,
    done: Sender<()>,
) {
    let mut current: Option<Pipeline> = None;
    let mut retired: Vec<JoinHandle<()>> = Vec::new();

    loop {
        let cmd = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(c) => c,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                retired.retain(|h| !h.is_finished());
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Cmd::Shutdown,
        };

        match cmd {
            Cmd::Load(url, tt_chain_token) => {
                teardown(&shared, &mut current, &mut retired);
                shared.reset_clock();
                if url.is_empty() {
                    continue;
                }
                current = start_pipeline(&shared, &restart_tx, &url, &tt_chain_token);
            }
            Cmd::Restart(gen, url, tt_chain_token) => {
                if !should_restart_for_gen(shared.gen.load(SeqCst), gen) {
                    continue;
                }
                teardown(&shared, &mut current, &mut retired);
                shared.reset_clock();
                current = start_pipeline(&shared, &restart_tx, &url, &tt_chain_token);
            }
            Cmd::Stop => teardown(&shared, &mut current, &mut retired),
            Cmd::Shutdown => {
                teardown(&shared, &mut current, &mut retired);
                let deadline = Instant::now() + SHUTDOWN_WAIT;
                while Instant::now() < deadline {
                    retired.retain(|h| !h.is_finished());
                    if retired.is_empty() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                let _ = done.send(());
                return;
            }
        }
    }
}

/// Abandons the running pipeline: bumps the generation so readers go stale, then
/// kills and reaps both child trees. Reader threads are left to finish on their own
/// and are reaped lazily in `retired`.
fn teardown(shared: &Shared, current: &mut Option<Pipeline>, retired: &mut Vec<JoinHandle<()>>) {
    shared.invalidate();
    if let Some(p) = current.take() {
        // Kill the audio child first so sound stops at once; video then goes dark.
        if let Some(audio) = &p.audio {
            kill_child(audio);
        }
        kill_child(&p.video);
        retired.extend(p.handles);
    }
}

fn start_pipeline(
    shared: &Arc<Shared>,
    restart_tx: &Sender<Cmd>,
    url: &str,
    tt_chain_token: &str,
) -> Option<Pipeline> {
    let child = match spawn_video(url, tt_chain_token) {
        Ok(c) => c,
        Err(e) => {
            shared.set_error(format!("ffmpeg failed to start: {e}"));
            return None;
        }
    };
    shared.clear_error();

    let video_slot = Arc::new(Mutex::new(Some(child)));
    let mut handles = Vec::new();
    {
        let (s, sl, tx, u, tk) = (
            shared.clone(),
            video_slot.clone(),
            restart_tx.clone(),
            url.to_string(),
            tt_chain_token.to_string(),
        );
        match thread::Builder::new()
            .name("player-video".into())
            .spawn(move || video_thread(u, tk, s, sl, tx))
        {
            Ok(h) => handles.push(h),
            Err(e) => {
                shared.set_error(format!("video reader thread failed to start: {e}"));
                kill_child(&video_slot);
                return None;
            }
        }
    }

    let mut audio_slot = None;
    if shared.has_stream {
        let audio = shared.audio.clone();
        match spawn_audio(url, tt_chain_token, audio.channels, audio.rate) {
            Ok(achild) => {
                let aslot = Arc::new(Mutex::new(Some(achild)));
                let (s, sl, tx, u, tk, a) = (
                    shared.clone(),
                    aslot.clone(),
                    restart_tx.clone(),
                    url.to_string(),
                    tt_chain_token.to_string(),
                    audio,
                );
                match thread::Builder::new()
                    .name("player-audio".into())
                    .spawn(move || audio_thread(u, tk, s, a, sl, tx))
                {
                    Ok(h) => {
                        handles.push(h);
                        audio_slot = Some(aslot);
                    }
                    Err(e) => {
                        shared.set_error(format!("audio reader thread failed to start: {e}"));
                        shared.audio.bypass.store(true, SeqCst);
                        kill_child(&aslot);
                    }
                }
            }
            Err(e) => {
                // Video keeps playing on the timer clock without sound.
                shared.set_error(format!("ffmpeg audio failed to start: {e}"));
                shared.audio.bypass.store(true, SeqCst);
            }
        }
    }

    Some(Pipeline { video: video_slot, audio: audio_slot, handles })
}

// ---------------------------------------------------------------------------
// ffmpeg children
// ---------------------------------------------------------------------------

fn ffmpeg_path() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let bundled = dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
            if bundled.is_file() {
                return bundled;
            }
        }
    }
    std::path::PathBuf::from(FFMPEG_BIN)
}

fn ffmpeg_command() -> Command {
    let mut cmd = Command::new(ffmpeg_path());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

/// Appends the media input: HTTP reconnect flags, referer, and (when known) the session
/// cookie. Without referer and cookie the CDN answers 403 to URLs from the signed recommend
/// feed. Reconnect flags let ffmpeg resume mid-stream after a dropped connection instead of
/// exiting and forcing a restart from t=0. All of these belong to ffmpeg's HTTP protocol, so
/// local paths get none (ffmpeg rejects them there).
fn media_input(cmd: &mut Command, url: &str, tt_chain_token: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        cmd.args([
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_on_network_error",
            "1",
            "-reconnect_delay_max",
            "2",
            "-referer",
            MEDIA_REFERER,
        ]);
        if !tt_chain_token.is_empty() {
            cmd.args(["-cookies", &format!("tt_chain_token={tt_chain_token}")]);
        }
    }
    cmd.args(["-i", url]);
}

/// Video: loops in-process (`-stream_loop -1`) and decodes as fast as the frame queue
/// takes frames. The queue is timed by the media clock, not by a wallclock pacer, so
/// a slow moment upstream never turns into missing frames.
fn spawn_video(url: &str, tt_chain_token: &str) -> std::io::Result<Child> {
    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-stream_loop", "-1"]);
    media_input(&mut cmd, url, tt_chain_token);
    cmd.args([
        "-an",
        "-vf",
        VIDEO_FILTER,
        "-r",
        "30",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "pipe:1",
    ])
    .spawn()
}

/// Audio: loops in-process and reads at realtime (`-re`), which fills the ring at
/// exactly playback speed and keeps the stream going across loop boundaries without
/// restarting the process.
fn spawn_audio(url: &str, tt_chain_token: &str, channels: usize, rate: u32) -> std::io::Result<Child> {
    let channels = channels.max(1).to_string();
    let rate = rate.to_string();
    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-stream_loop", "-1", "-re"]);
    media_input(&mut cmd, url, tt_chain_token);
    cmd.args([
        "-vn",
        "-f",
        "f32le",
        "-ac",
        channels.as_str(),
        "-ar",
        rate.as_str(),
        "pipe:1",
    ])
    .spawn()
}

fn take_stdio(slot: &Mutex<Option<Child>>) -> (Option<std::process::ChildStdout>, Option<ChildStderr>) {
    let mut g = lock_child(slot);
    match g.as_mut() {
        Some(c) => (c.stdout.take(), c.stderr.take()),
        None => (None, None),
    }
}

/// Drains up to 4 KiB of the child's stderr once its stdout has hit EOF.
/// The child has exited by then, so the read returns promptly.
fn read_stderr_snippet(stderr: Option<ChildStderr>) -> String {
    let Some(stderr) = stderr else { return String::new(); };
    let mut raw = Vec::new();
    let _ = stderr.take(4096).read_to_end(&mut raw);
    let lossy = String::from_utf8_lossy(&raw);
    let text = strip_url_queries(lossy.trim());
    tail_chars(&text, 400)
}

/// Replaces URL query strings with `<redacted>` so signed tokens never reach the screen.
fn strip_url_queries(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("http") {
        let (head, tail) = rest.split_at(start);
        out.push_str(head);
        let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let token = &tail[..end];
        let is_url = token.starts_with("http://") || token.starts_with("https://");
        match token.find('?') {
            Some(q) if is_url => {
                out.push_str(&token[..q]);
                out.push_str("?<redacted>");
            }
            _ => out.push_str(token),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn tail_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        text.to_string()
    } else {
        text.chars().skip(count - max).collect()
    }
}

fn describe_exit(status: &ExitStatus, stderr: &str) -> String {
    if stderr.is_empty() {
        format!("exited with {status}")
    } else {
        format!("exited with {status}: {stderr}")
    }
}

/// Sleeps up to `dur`, waking early if the generation moves on. Returns false if stale.
fn sleep_while_current(shared: &Shared, gen: u64, dur: Duration) -> bool {
    let deadline = Instant::now() + dur;
    loop {
        if !shared.is_current(gen) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(20)));
    }
}

// ---------------------------------------------------------------------------
// Video reader
// ---------------------------------------------------------------------------

fn video_thread(
    url: String,
    tt_chain_token: String,
    shared: Arc<Shared>,
    slot: Arc<Mutex<Option<Child>>>,
    restart_tx: Sender<Cmd>,
) {
    let gen = shared.gen.load(SeqCst);
    let (stdout, stderr) = take_stdio(&slot);
    let mut buf = vec![0u8; FRAME_BYTES];
    // Position of the next stored frame on the 30 fps media grid. One-based so 0
    // stays "nothing shown yet".
    let mut next_index: u64 = 1;

    let Some(mut out) = stdout else { return; };
    loop {
        if !shared.is_current(gen) {
            return;
        }
        // Back-pressure: ffmpeg blocks on the pipe while the queue is full.
        while shared.frames.lock().unwrap_or_else(|p| p.into_inner()).len() >= VIDEO_QUEUE_FRAMES {
            if !sleep_while_current(&shared, gen, Duration::from_millis(3)) {
                return;
            }
        }
        if shared.audio.is_paused() {
            if !shared.wait_while_paused(gen) {
                return;
            }
            continue;
        }
        if out.read_exact(&mut buf).is_err() {
            break; // EOF or a short read; either way the stream is done
        }
        if !shared.is_current(gen) {
            return;
        }
        let index = next_index;
        next_index += 1;
        let data = std::mem::replace(&mut buf, vec![0u8; FRAME_BYTES]);
        let frame = Frame {
            width: FRAME_WIDTH,
            height: FRAME_HEIGHT,
            rgba: Arc::new(data),
            seq: index,
        };
        let mut queue = shared.frames.lock().unwrap_or_else(|p| p.into_inner());
        if queue.len() < VIDEO_QUEUE_FRAMES {
            queue.push_back(QueuedFrame { index, frame });
            shared.audio.video_ready.store(true, SeqCst);
        }
    }
    drop(out);

    let msg = read_stderr_snippet(stderr);

    // The child has closed stdout. Take it out of the slot so the worker can never
    // block on a lock we hold while waiting. If the generation moved, the worker
    // has taken (or will take) care of the child and this thread is done.
    let mut guard = lock_child(&slot);
    if !shared.is_current(gen) {
        return;
    }
    let Some(mut child) = guard.take() else { return; };
    drop(guard);

    let status = child.wait();
    let failed = match &status {
        Ok(st) if st.success() => false,
        Ok(st) => {
            shared.set_error(format!("ffmpeg video: {}", describe_exit(st, &msg)));
            true
        }
        Err(e) => {
            shared.set_error(format!("ffmpeg video: could not reap process: {e}"));
            true
        }
    };

    // Restart both video and audio together from t=0 so neither stream drifts out of sync.
    let backoff = if failed { Duration::from_millis(250) } else { Duration::ZERO };
    if !sleep_while_current(&shared, gen, backoff) {
        return;
    }
    let _ = restart_tx.send(Cmd::Restart(gen, url, tt_chain_token));
}

// ---------------------------------------------------------------------------
// Audio reader
// ---------------------------------------------------------------------------

/// Blocks until all `samples` are in the ring, sleeping briefly while it is full or
/// the player is paused. Returns false if the generation moved (stream abandoned).
fn push_samples(samples: &[f32], shared: &Shared, audio: &AudioShared, gen: u64) -> bool {
    let mut offset = 0;
    while offset < samples.len() {
        if !shared.is_current(gen) {
            return false;
        }
        if audio.is_paused() {
            if !shared.wait_while_paused(gen) {
                return false;
            }
            continue;
        }
        let n = audio.ring.push(&samples[offset..]);
        offset += n;
        if n == 0 {
            thread::sleep(Duration::from_millis(3));
        }
    }
    true
}

fn audio_thread(
    url: String,
    tt_chain_token: String,
    shared: Arc<Shared>,
    audio: Arc<AudioShared>,
    slot: Arc<Mutex<Option<Child>>>,
    restart_tx: Sender<Cmd>,
) {
    let gen = shared.gen.load(SeqCst);
    let (stdout, stderr) = take_stdio(&slot);
    let mut raw = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::with_capacity(8192);
    let mut samples: Vec<f32> = Vec::with_capacity(2048);

    let Some(mut out) = stdout else { return; };
    let mut delivered = 0usize;
    loop {
        if shared.audio.is_paused() {
            if !shared.wait_while_paused(gen) {
                return;
            }
            continue;
        }
        if !shared.is_current(gen) {
            return;
        }
        let n = match out.read(&mut raw) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if !shared.is_current(gen) {
            return;
        }
        pending.extend_from_slice(&raw[..n]);
        // A read can split a sample; keep the remainder for the next chunk.
        let usable = pending.len() & !3;
        if usable == 0 {
            continue;
        }
        samples.clear();
        for b in pending[..usable].chunks_exact(4) {
            samples.push(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        }
        pending.drain(..usable);
        if !push_samples(&samples, &shared, &audio, gen) {
            return;
        }
        delivered += samples.len();
    }
    drop(out);

    let msg = read_stderr_snippet(stderr);

    let mut guard = lock_child(&slot);
    if !shared.is_current(gen) {
        return;
    }
    let Some(mut child) = guard.take() else { return; };
    drop(guard);

    let status = child.wait();
    let failed = match &status {
        Ok(st) if st.success() => false,
        Ok(st) => {
            shared.set_error(format!("ffmpeg audio: {}", describe_exit(st, &msg)));
            true
        }
        Err(e) => {
            shared.set_error(format!("ffmpeg audio: could not reap process: {e}"));
            true
        }
    };

    if delivered == 0 {
        // The audio input gave nothing: keep the video playing on the timer clock
        // and stay silent instead of restarting a broken stream in a loop.
        audio.bypass.store(true, SeqCst);
        return;
    }

    // Restart both audio and video together from t=0 so neither stream drifts out of sync.
    let backoff = if failed { Duration::from_millis(250) } else { Duration::ZERO };
    if !sleep_while_current(&shared, gen, backoff) {
        return;
    }
    let _ = restart_tx.send(Cmd::Restart(gen, url, tt_chain_token));
}

// ---------------------------------------------------------------------------
// cpal output
// ---------------------------------------------------------------------------

/// Builds the output stream once. Any failure is returned as a message for
/// `last_error`; the caller keeps video running on a timer clock without audio.
fn init_audio(muted: bool) -> (Option<cpal::Stream>, Arc<AudioShared>, Option<String>) {
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return (
            None,
            Arc::new(AudioShared::new(2, 48_000, muted, true)),
            Some("audio: no output device, playing silently".into()),
        );
    };
    let supported = match device.default_output_config() {
        Ok(c) => c,
        Err(e) => {
            return (
                None,
                Arc::new(AudioShared::new(2, 48_000, muted, true)),
                Some(format!("audio: no default output config: {e}")),
            );
        }
    };
    let format = supported.sample_format();
    let config: StreamConfig = supported.config();
    let channels = (config.channels as usize).max(1);
    let rate = config.sample_rate;
    let audio = Arc::new(AudioShared::new(channels, rate, muted, false));

    let built = match format {
        SampleFormat::F32 => build_stream::<f32>(&device, &config, &audio),
        SampleFormat::F64 => build_stream::<f64>(&device, &config, &audio),
        SampleFormat::I16 => build_stream::<i16>(&device, &config, &audio),
        SampleFormat::U16 => build_stream::<u16>(&device, &config, &audio),
        SampleFormat::I8 => build_stream::<i8>(&device, &config, &audio),
        SampleFormat::U8 => build_stream::<u8>(&device, &config, &audio),
        SampleFormat::I32 => build_stream::<i32>(&device, &config, &audio),
        SampleFormat::U32 => build_stream::<u32>(&device, &config, &audio),
        SampleFormat::I64 => build_stream::<i64>(&device, &config, &audio),
        SampleFormat::U64 => build_stream::<u64>(&device, &config, &audio),
        SampleFormat::I24 => build_stream::<cpal::I24>(&device, &config, &audio),
        other => Err(format!("unsupported output sample format {other}")),
    };

    let quiet = || Arc::new(AudioShared::new(channels, rate, muted, true));
    match built {
        Ok(stream) => match stream.play() {
            Ok(()) => (Some(stream), audio, None),
            Err(e) => (None, quiet(), Some(format!("audio: could not start output stream: {e}"))),
        },
        Err(e) => (None, quiet(), Some(format!("audio: could not open output stream: {e}"))),
    }
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    audio: &Arc<AudioShared>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let audio = audio.clone();
    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _: &OutputCallbackInfo| fill_output(data, &audio),
            |_err| {},
            None,
        )
        .map_err(|e| e.to_string())
}

/// Real-time callback. Never waits for a lock: the ring is lock-free, so a busy
/// moment elsewhere cannot turn into a silent buffer.
///
/// `flush` is only ever raised between a `stop`/`load` and the callback noticing it,
/// when the producer for the old stream is already stale, so clearing the ring here
/// cannot race a push.
fn fill_output<T>(data: &mut [T], audio: &AudioShared)
where
    T: SizedSample + FromSample<f32>,
{
    let zero = T::from_sample(0.0f32);
    if audio.flush.swap(false, SeqCst) {
        audio.ring.clear();
        audio.last.store(0, SeqCst);
    }
    if !audio.is_active() || audio.is_paused() {
        // Idle, stopped or paused: stay silent. The ring keeps what it has so resuming
        // continues from the same spot.
        data.fill(zero);
        return;
    }

    if audio.bypass.load(SeqCst) {
        audio.played.fetch_add(data.len() as u64, SeqCst);
        data.fill(zero);
        return;
    }

    let muted = audio.muted.load(SeqCst);
    let gain = f32::from_bits(audio.volume.load(SeqCst));
    // Before playback starts, wait for the first video frame and the audio prebuffer
    // so a slow start never lets sound run ahead of picture or crackle.
    let ready = audio_ready_to_start(
        audio.played.load(SeqCst),
        audio.video_ready.load(SeqCst),
        audio.ring.len(),
        audio.prebuffer(),
    );

    let mut last = f32::from_bits(audio.last.load(SeqCst));
    let mut popped = 0usize;
    let available = audio.ring.len();
    for (i, slot) in data.iter_mut().enumerate() {
        let sample = if !ready {
            0.0
        } else if i < available {
            popped += 1;
            last = audio.ring.peek(i);
            last
        } else {
            // Underrun: hold the last sample and fade it out over a few dozen samples.
            // A hard jump to zero is what an underrun sounds like; a short fade is not.
            last *= 0.98;
            last
        };
        *slot = if muted { zero } else { T::from_sample(sample * gain) };
    }
    if popped > 0 {
        audio.ring.consume(popped);
        audio.played.fetch_add(popped as u64, SeqCst);
    }
    audio.last.store(last.to_bits(), SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_url_queries_redacts_signed_tokens() {
        let raw = "Error opening input file https://v16-webapp-prime.tiktok.com/video/tos/x/?a=1&signature=secret&mime_type=video_mp4.\nError opening input files: Server returned 403 Forbidden";
        let clean = strip_url_queries(raw);
        assert!(!clean.contains("signature"), "{clean}");
        assert!(!clean.contains("secret"), "{clean}");
        assert!(clean.contains("https://v16-webapp-prime.tiktok.com/video/tos/x/?<redacted>"), "{clean}");
        assert!(clean.contains("Server returned 403 Forbidden"), "{clean}");
        // Text without a URL, and URLs without a query, pass through unchanged.
        assert_eq!(strip_url_queries("plain error ? still plain"), "plain error ? still plain");
        assert_eq!(strip_url_queries("see http://example.test/a.mp4 now"), "see http://example.test/a.mp4 now");
    }

    #[test]
    fn pick_due_frame_returns_newest_due_frame_even_after_stall() {
        let make = |seq: u64| QueuedFrame {
            index: seq,
            frame: Frame {
                width: 1,
                height: 1,
                rgba: Arc::new(vec![seq as u8, 0, 0, 255]),
                seq,
            },
        };
        let mut q = VecDeque::from([make(10), make(11), make(12), make(15)]);
        // UI stalled until due=100: still returns frame 12 (and drains 10..=15).
        let got = pick_due_frame(&mut q, 100).expect("must return newest frame due");
        assert_eq!(got.seq, 15);
        assert!(q.is_empty());

        // Future frame stays queued.
        let mut q = VecDeque::from([make(20), make(21)]);
        assert!(pick_due_frame(&mut q, 19).is_none());
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn audio_ready_waits_for_video_and_prebuffer() {
        assert!(!audio_ready_to_start(0, false, 10, 3));
        assert!(!audio_ready_to_start(0, true, 2, 3));
        assert!(audio_ready_to_start(0, true, 3, 3));
        // Once playback has started, audio continues without re-checking video_ready.
        assert!(audio_ready_to_start(1, false, 0, 3));
    }

    #[test]
    fn restart_only_matches_current_generation() {
        assert!(should_restart_for_gen(4, 4));
        assert!(!should_restart_for_gen(5, 4));
    }

    /// 20 Hz, one channel: prebuffer is 20 * 0.15 = 3 samples, so tiny rings exercise
    /// the prebuffer gate without needing thousands of samples.
    fn test_audio() -> Arc<AudioShared> {
        let audio = Arc::new(AudioShared::new(1, 20, false, false));
        audio.active.store(true, SeqCst);
        audio.video_ready.store(true, SeqCst);
        audio
    }

    fn push_all(audio: &AudioShared, samples: &[f32]) {
        assert_eq!(audio.ring.push(samples), samples.len());
    }

    #[test]
    fn fill_output_scales_samples_by_volume_and_advances_the_clock() {
        let audio = test_audio();
        audio.volume.store(0.5f32.to_bits(), SeqCst);
        push_all(&audio, &[0.5, -0.5, 1.0, -1.0]);

        let mut out = [1.0f32; 4];
        fill_output(&mut out, &audio);
        assert_eq!(out, [0.25, -0.25, 0.5, -0.5]);
        assert_eq!(audio.played.load(SeqCst), 4);
        assert_eq!(audio.ring.len(), 0);

        audio.volume.store(0.0f32.to_bits(), SeqCst);
        push_all(&audio, &[0.5, -0.5, 0.5, -0.5]);
        let mut out = [1.0f32; 4];
        fill_output(&mut out, &audio);
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn fill_output_waits_for_the_prebuffer_before_playing() {
        let audio = test_audio();
        // Two samples is below the 3-sample prebuffer: silence, nothing consumed.
        push_all(&audio, &[0.5, -0.5]);
        let mut out = [1.0f32; 4];
        fill_output(&mut out, &audio);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(audio.played.load(SeqCst), 0);
        assert_eq!(audio.ring.len(), 2);

        // One more sample reaches the prebuffer: playback starts, and the rest of the
        // buffer is a faded tail rather than a hard zero.
        push_all(&audio, &[0.25]);
        fill_output(&mut out, &audio);
        assert_eq!(out[0], 0.5);
        assert_eq!(out[1], -0.5);
        assert_eq!(out[2], 0.25);
        assert!(out[3] != 0.0 && out[3].abs() < 0.25, "expected fade, got {}", out[3]);
        assert_eq!(audio.played.load(SeqCst), 3);
    }

    #[test]
    fn fill_output_is_silent_when_paused_muted_or_flushed_but_keeps_the_ring() {
        let audio = test_audio();
        push_all(&audio, &[0.5, -0.5, 1.0, -1.0]);

        // Paused: zeros, ring untouched, clock frozen.
        audio.paused.store(true, SeqCst);
        let mut out = [1.0f32; 4];
        fill_output(&mut out, &audio);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(audio.ring.len(), 4);
        assert_eq!(audio.played.load(SeqCst), 0);
        audio.paused.store(false, SeqCst);

        // Muted: zeros, but samples are still consumed so the clock keeps moving.
        audio.muted.store(true, SeqCst);
        fill_output(&mut out, &audio);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(audio.ring.len(), 0);
        assert_eq!(audio.played.load(SeqCst), 4);
        audio.muted.store(false, SeqCst);

        // Stopped: silence, ring kept.
        push_all(&audio, &[0.5, -0.5, 0.5, -0.5]);
        audio.active.store(false, SeqCst);
        fill_output(&mut out, &audio);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(audio.ring.len(), 4);
        audio.active.store(true, SeqCst);

        // Flush (new video loaded): queued audio is dropped and the clock restarts silent.
        audio.flush.store(true, SeqCst);
        fill_output(&mut out, &audio);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(audio.ring.len(), 0);
        assert!(!audio.flush.load(SeqCst));
    }

    #[test]
    fn bypass_keeps_the_video_clock_running_without_audio() {
        let audio = test_audio();
        audio.bypass.store(true, SeqCst);
        let mut out = [1.0f32; 8];
        fill_output(&mut out, &audio);
        assert_eq!(out, [0.0; 8]);
        assert_eq!(audio.played.load(SeqCst), 8);
    }

    #[test]
    fn ring_wraps_and_reports_free_space() {
        let ring = SpscRing::new(4);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0]), 4);
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.push(&[6.0]), 0);
        assert_eq!(ring.peek(0), 1.0);
        assert_eq!(ring.peek(3), 4.0);
        ring.consume(3);
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.push(&[6.0, 7.0, 8.0]), 3);
        assert_eq!(ring.peek(0), 4.0);
        assert_eq!(ring.peek(1), 6.0);
        assert_eq!(ring.peek(2), 7.0);
        ring.clear();
        assert_eq!(ring.len(), 0);
    }
}
