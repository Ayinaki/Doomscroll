use anyhow::{Context, Result, anyhow};
use std::io::Write;
use std::time::{Duration, Instant};
use tiktok_signer::{
    AccountInfo, FetchOptions, QrLogin, QrStatus, account_info, fetch_recommend, fetch_recommend_batch_paged,
    fetch_recommend_verbose, load_saved_session, logout, replay_capture,
};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("login") => return cmd_login(),
        Some("whoami") => return cmd_whoami(),
        Some("logout") => return cmd_logout(),
        Some("--simple") => return cmd_simple(&args),
        _ => {}
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(run_async(args))
}

/// Blocking one-page fetch. Runs before the async runtime exists because `fetch_recommend` builds its own.
fn cmd_simple(args: &[String]) -> Result<()> {
    let count = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let value = fetch_recommend(count)?;
    let items = value["itemList"].as_array().cloned().unwrap_or_default();
    println!(
        "fetch_recommend({count}): items {}, first {:?}, hasMore {:?}",
        items.len(),
        items.first().and_then(|item| item["id"].as_str()),
        value["hasMore"]
    );
    Ok(())
}

async fn run_async(args: Vec<String>) -> Result<()> {
    if args.first().map(String::as_str) == Some("--replay") {
        let result = replay_capture(args.get(1).map(String::as_str).unwrap_or("capture.json")).await?;
        println!("HTTP status: {}", result.status);
        for (k, v) in &result.headers {
            println!("header {k}: {v}");
        }
        println!("body bytes: {}", result.body.len());
        println!("body snippet: {:?}", result.body.chars().take(400).collect::<String>());
        println!("itemList count: {}", result.item_count);
        println!("first item id: {:?}", result.first_item_id);
        return Ok(());
    }
    let mut opts = FetchOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--count" => {
                i += 1;
                opts.count = args.get(i).map(|s| s.parse().unwrap_or(10)).unwrap_or(10);
            }
            "--no-ms-token" => opts.send_ms_token = false,
            "--ms-token" => opts.send_ms_token = true,
            "--unsigned" => opts.sign = false,
            other => eprintln!("ignoring unknown argument {other}"),
        }
        i += 1;
    }

    let result = fetch_recommend_verbose(opts).await?;
    println!("steps:");
    for step in &result.steps {
        println!("  {step}");
    }
    println!("bootstrap msToken cookie: {}", result.bootstrap_ms_token);
    println!("HTTP status: {}", result.status);
    for (k, v) in &result.headers {
        println!("header {k}: {v}");
    }
    println!("body bytes: {}", result.body.len());
    println!("body snippet: {:?}", result.body.chars().take(400).collect::<String>());
    println!("itemList count: {}", result.item_count);
    println!("first item id: {:?}", result.first_item_id);
    // Tail only, so findings can show the signature parameter order without dumping the query.
    let tail: Vec<&str> = result
        .signed_query
        .rsplit('&')
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let names: Vec<String> = tail
        .iter()
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            format!("{k}=<{} chars>", v.len())
        })
        .collect();
    println!("signed query tail: {}", names.join("&"));
    Ok(())
}

fn cmd_whoami() -> Result<()> {
    match load_saved_session() {
        Some(saved) if !saved.username.is_empty() => {
            println!("logged in as @{} ({})", saved.username, saved.nickname);
        }
        Some(saved) => {
            // Saved without a profile: ask the API for the account name.
            match account_info() {
                Ok(info) => println!(
                    "logged in as @{} ({})",
                    if info.username.is_empty() { "?" } else { &info.username },
                    info.nickname
                ),
                Err(e) => println!("saved session for @{} ({}) but the profile lookup failed: {e:#}", saved.username, saved.nickname),
            }
        }
        None => println!("not logged in"),
    }
    Ok(())
}

fn cmd_logout() -> Result<()> {
    logout()?;
    println!("logged out: saved session removed");
    Ok(())
}

/// Decodes a 1/8-bit PNG into a matrix of dark modules plus the bbox/quiet-zone geometry.
fn png_to_modules(png: &[u8]) -> Result<(usize, Vec<bool>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().context("reading QR PNG header")?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).context("decoding QR PNG")?;
    let data = &buf[..info.buffer_size()];
    let (w, h) = (info.width as usize, info.height as usize);
    let channels = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => return Err(anyhow!("unsupported QR PNG color type {other:?}")),
    };
    let mut dark = vec![false; w * h];
    for (i, px) in data.chunks_exact(channels).enumerate() {
        let luma = match channels {
            1 | 2 => px[0] as u32,
            3 | 4 => (px[0] as u32 * 299 + px[1] as u32 * 587 + px[2] as u32 * 114) / 1000,
            _ => unreachable!(),
        };
        dark[i] = luma < 128;
    }

    // Crop to the dark bounding box; the quiet zone is white and carries no modules.
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (w, 0usize, h, 0usize);
    for y in 0..h {
        for x in 0..w {
            if dark[y * w + x] {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x > max_x || min_y > max_y {
        return Err(anyhow!("QR PNG has no dark pixels"));
    }
    // The top edge of a finder pattern is a solid run of 7 modules.
    let mut run = 0usize;
    while min_x + run <= max_x && dark[min_y * w + min_x + run] {
        run += 1;
    }
    let module_px = (run as f32 / 7.0).round().max(1.0) as usize;
    let cols = ((max_x - min_x + 1) as f32 / module_px as f32).round().max(1.0) as usize;
    let rows = ((max_y - min_y + 1) as f32 / module_px as f32).round().max(1.0) as usize;
    if cols < 21 || rows < 21 || cols > 200 || rows > 200 {
        return Err(anyhow!("unexpected QR module grid {cols}x{rows} (run {run} px, module {module_px} px)"));
    }
    let mut modules = vec![false; cols * rows];
    for r in 0..rows {
        for c in 0..cols {
            let x = min_x + c * module_px + module_px / 2;
            let y = min_y + r * module_px + module_px / 2;
            if x < w && y < h {
                modules[r * cols + c] = dark[y * w + x];
            }
        }
    }
    Ok((cols, modules))
}

/// Prints the QR as unicode half blocks with a bright-white foreground, so light modules are
/// drawn and dark modules stay the (dark) terminal background. 2-module quiet zone included.
fn print_qr(png: &[u8]) -> Result<()> {
    let (cols, modules) = png_to_modules(png)?;
    let rows = modules.len() / cols;
    let border = 2usize;
    let size = cols + border * 2;
    let is_dark = |r: usize, c: usize| -> bool {
        if r < border || c < border || r >= rows + border || c >= cols + border {
            false
        } else {
            modules[(r - border) * cols + (c - border)]
        }
    };
    let mut out = String::new();
    for top in (0..size).step_by(2) {
        out.push_str("\x1b[97m");
        for c in 0..size {
            let upper_light = !is_dark(top, c);
            let lower_light = top + 1 < size && !is_dark(top + 1, c);
            out.push(match (upper_light, lower_light) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str("\x1b[0m\n");
    }
    print!("{out}");
    std::io::stdout().flush().ok();
    Ok(())
}

fn cmd_login() -> Result<()> {
    let mut login = QrLogin::start()?;
    let (qr_png, expires_in_secs) = {
        let qr = login.qr();
        (qr.png.clone(), qr.expires_in_secs)
    };
    println!("Scan this QR code with the TikTok app. It expires in {} seconds.", expires_in_secs);
    if let Err(e) = print_qr(&qr_png) {
        eprintln!("could not render the QR in this terminal ({e:#}); use the PNG file instead");
    }
    let png_path = std::env::temp_dir().join("doomscroll-qr.png");
    std::fs::write(&png_path, &qr_png).with_context(|| format!("writing {}", png_path.display()))?;
    println!("QR image: {}", png_path.display());

    const POLL_INTERVAL: Duration = Duration::from_secs(2);
    const THROTTLE_BACKOFF: Duration = Duration::from_secs(60);
    const MAX_WAIT: Duration = Duration::from_secs(210);
    let started = Instant::now();
    let mut last_status: Option<&'static str> = None;
    let mut confirmed: Option<AccountInfo> = None;
    loop {
        if started.elapsed() > MAX_WAIT {
            println!("Expired (gave up after {}s)", MAX_WAIT.as_secs());
            break;
        }
        match login.poll() {
            QrStatus::Waiting => {
                if last_status != Some("waiting") {
                    println!("Waiting for scan...");
                    last_status = Some("waiting");
                }
            }
            QrStatus::Scanned => {
                if last_status != Some("scanned") {
                    println!("Scanned. Confirm the login in the TikTok app...");
                    last_status = Some("scanned");
                }
            }
            QrStatus::TwoFactorRequired => {
                if let Err(e) = login.send_two_factor_code() {
                    eprintln!("could not send the 2FA code: {e:#}");
                    break;
                }
                print!("Verification code sent. Enter the code: ");
                use std::io::Write;
                let _ = std::io::stdout().flush();
                let mut code = String::new();
                std::io::stdin().read_line(&mut code).ok();
                if let Err(e) = login.verify_two_factor_code(&code) {
                    eprintln!("2FA verification failed: {e:#}");
                    break;
                }
            }
            QrStatus::Confirmed(info) => {
                println!(
                    "Confirmed @{} ({})",
                    if info.username.is_empty() { "?" } else { &info.username },
                    info.nickname
                );
                confirmed = Some(info);
                break;
            }
            QrStatus::Expired => {
                println!("Expired");
                break;
            }
            QrStatus::Error(msg) if msg.starts_with("throttled:") => {
                // TikTok throttles check_qrconnect per IP. Do not spin: wait out the window.
                eprintln!("{msg}");
                println!("Throttled by TikTok; waiting 60 seconds before the next poll...");
                std::thread::sleep(THROTTLE_BACKOFF);
            }
            QrStatus::Error(msg) => eprintln!("poll error: {msg}"),
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    if confirmed.is_none() {
        return Ok(());
    }

    match account_info() {
        Ok(info) => println!(
            "account_info: username={:?} nickname={:?} user_id={:?}",
            info.username, info.nickname, info.user_id
        ),
        Err(e) => println!("account_info failed: {e:#}"),
    }

    match fetch_recommend_batch_paged(None, 20, 3, 10) {
        Ok(batch) => {
            let ids: Vec<String> = batch
                .items
                .iter()
                .take(5)
                .map(|item| item["id"].as_str().unwrap_or("?").to_string())
                .collect();
            println!(
                "paged feed: pages {}, items {}, has_more {}, cursor {:?}",
                batch.pages,
                batch.items.len(),
                batch.has_more,
                batch.cursor
            );
            println!("first item ids: {}", ids.join(", "));
        }
        Err(e) => println!("paged feed failed: {e:#}"),
    }
    Ok(())
}
