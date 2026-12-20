use doomscroll::model::Frame;
use doomscroll::player::{Player, FRAME_HEIGHT, FRAME_WIDTH};
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

const FRAME_BYTES: usize = (FRAME_WIDTH * FRAME_HEIGHT * 4) as usize;

/// 2 second, 30 fps test clip. 404x720 keeps libx264 with yuv420p happy (even width)
/// while still being narrower than 9:16 so the scale+pad path is exercised. A silent
/// stereo track keeps the audio pipeline on its normal path.
fn clip() -> &'static PathBuf {
    static CLIP: OnceLock<PathBuf> = OnceLock::new();
    CLIP.get_or_init(|| {
        let path = std::env::temp_dir().join(format!("doomscroll-player-test-{}.mp4", std::process::id()));
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=404x720:rate=30:duration=2",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&path)
            .status()
            .expect("ffmpeg must be on PATH to build the test clip");
        assert!(status.success(), "ffmpeg failed to build the test clip");
        path
    })
}

fn clip_url() -> String {
    clip().to_string_lossy().into_owned()
}

fn poll_frame(player: &Player, deadline: Instant) -> Option<Frame> {
    loop {
        if let Some(frame) = player.take_frame() {
            return Some(frame);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Any error surfaced by a working video pipeline may only come from audio setup.
fn assert_no_video_error(player: &Player) {
    let err = player.last_error();
    assert!(
        err.as_deref().map_or(true, |e| e.starts_with("audio:")),
        "unexpected non-audio player error: {err:?}"
    );
}

#[test]
fn decodes_frames_at_delivery_size() {
    let player = Player::new(true).expect("player must construct");
    player.load(&clip_url(), "");
    assert!(player.is_playing(), "loaded player should report playing");

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut count = 0;
    let mut last_seq = 0u64;
    while count < 3 {
        let Some(frame) = poll_frame(&player, deadline) else { break };
        assert!(frame.seq > last_seq, "seq must increase: {} after {}", frame.seq, last_seq);
        last_seq = frame.seq;
        assert_eq!((frame.width, frame.height), (FRAME_WIDTH, FRAME_HEIGHT));
        assert_eq!(frame.rgba.len(), FRAME_BYTES);
        count += 1;
    }
    // Strictly increasing seq across every take proves no frame is handed out twice;
    // an immediate `take_frame() == None` would race with the next 30 fps frame.
    assert!(count >= 3, "expected at least 3 frames within 8s, got {count}");
    assert_no_video_error(&player);
}

#[test]
fn loops_the_clip_after_it_ends() {
    let player = Player::new(true).expect("player must construct");
    let start = Instant::now();
    player.load(&clip_url(), "");

    // The clip is 2s long; collect everything that arrives before it would have ended.
    let mut last_seq = 0u64;
    let mut early = 0u32;
    while start.elapsed() < Duration::from_millis(2500) {
        match player.take_frame() {
            Some(frame) => {
                assert!(frame.seq > last_seq);
                last_seq = frame.seq;
                early += 1;
            }
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(early >= 10, "expected steady frames in the first 2.5s, got {early}");

    // Playback must continue past the end of the clip.
    let deadline = Instant::now() + Duration::from_millis(3000);
    let mut later = 0u32;
    while later < 3 {
        match poll_frame(&player, deadline) {
            Some(frame) => {
                assert!(frame.seq > last_seq);
                last_seq = frame.seq;
                later += 1;
            }
            None => break,
        }
    }
    assert!(later >= 3, "expected frames after the 2s clip ended, got {later}");
    assert!(last_seq > 60, "loop should pass the 2s mark (60 frames), last seq was {last_seq}");
    assert_no_video_error(&player);
}

#[test]
fn pause_holds_frames_and_resume_continues() {
    let player = Player::new(true).expect("player must construct");
    player.load(&clip_url(), "");
    let deadline = Instant::now() + Duration::from_secs(8);
    assert!(poll_frame(&player, deadline).is_some(), "no frame before pause");

    player.pause(true);
    assert!(!player.is_playing(), "paused player must not report playing");
    // A frame stored just before pause may still be pending; everything after the
    // paused flag is visible must stay out of the slot.
    let mut held = player.take_frame();
    let until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < until {
        if let Some(frame) = player.take_frame() {
            if held.is_some() {
                panic!("frames kept arriving while paused (seq {})", frame.seq);
            }
            held = Some(frame);
        }
        thread::sleep(Duration::from_millis(10));
    }

    player.pause(false);
    assert!(player.is_playing(), "resumed player must report playing");
    let deadline = Instant::now() + Duration::from_secs(3);
    assert!(poll_frame(&player, deadline).is_some(), "no frames after resume");
}

#[test]
fn stop_halts_frames_and_drop_returns_promptly() {
    let player = Player::new(true).expect("player must construct");
    player.load(&clip_url(), "");
    let deadline = Instant::now() + Duration::from_secs(8);
    assert!(poll_frame(&player, deadline).is_some(), "no frame before stop");

    player.stop();
    assert!(!player.is_playing(), "stopped player must not report playing");
    assert!(player.take_frame().is_none(), "frame available right after stop()");
    let until = Instant::now() + Duration::from_millis(700);
    while Instant::now() < until {
        assert!(player.take_frame().is_none(), "frame arrived after stop()");
        thread::sleep(Duration::from_millis(10));
    }

    let dropped = Instant::now();
    drop(player);
    assert!(dropped.elapsed() < Duration::from_secs(2), "drop took {:?}", dropped.elapsed());
}

#[test]
fn unmuted_construction_is_non_fatal_without_audio() {
    let player = match Player::new(false) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("skipping unmuted construction: {e}");
            return;
        }
    };
    player.load(&clip_url(), "");
    assert!(player.is_playing());
    let deadline = Instant::now() + Duration::from_secs(8);
    assert!(poll_frame(&player, deadline).is_some(), "no frame with audio enabled");
    player.set_muted(true);
    player.set_muted(false);
    assert_no_video_error(&player);
}
