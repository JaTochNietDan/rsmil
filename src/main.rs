mod area;
mod cache;
mod clock_watch;
mod content;
mod display;
mod downloads;
mod gui;
mod layout;
mod media;
mod metadata;
mod player;
mod playlist;
mod priority;
mod smil_text;
mod source;
mod state;
mod timing;
mod transition;

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use player::{Active, Step};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
#[cfg(test)]
use url::Url;

const USAGE: &str = "Usage: rsmil [--check | --fullscreen | --headless [--once] | --once] [--blank-idle] [--refresh-seconds N] [--stream-media] [--cache-size-mib N] [--cache-dir PATH] [PLAYLIST.smil | URL]\n  With no arguments, open the playlist window.\n  --fullscreen         Take over the screen until Esc or Stop\n  --blank-idle         Hide the waiting message during gaps\n  --once               Exit after one presentation in windowed or headless mode\n  --check      Validate the SMIL profile without opening media\n  --headless   Decode with synchronized headless sinks\n  --refresh-seconds N   Recheck the playlist periodically (0 disables)\n  --stream-media        Bypass media caching and prefetch\n  --cache-size-mib N    Target disk cache size in MiB (default 1024)\n  --cache-dir PATH      Use this cache directory (overrides RSMIL_CACHE_DIR)";

// F5 in the presentation and the launcher's private stdin pipe share one
// pending check. Decoder wakes can neither lose the request nor cause one.
struct Reload {
    pending: AtomicBool,
    wake: mpsc::SyncSender<()>,
}

impl Reload {
    fn request(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.wake.try_send(());
        }
    }

    fn listen(&self, mut pipe: impl std::io::Read) {
        let mut bytes = [0u8; 64];
        loop {
            match pipe.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) if bytes[..n].contains(&b'R') => self.request(),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
}

fn main() -> Result<()> {
    if std::env::args_os().len() == 1 {
        return gui::open();
    }
    let mut check = false;
    let mut headless = false;
    let mut fullscreen = false;
    let mut once = false;
    let mut blank_idle = false;
    let mut path = None;
    let mut options = true;
    let mut refresh_override = None;
    let mut cache_size = cache::DEFAULT_CACHE_MIB;
    let mut cache_dir = None;
    let mut stream = false;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str().filter(|_| options) {
            Some("--help" | "-h") => {
                println!("{USAGE}");
                return Ok(());
            }
            Some("--stream-media") => stream = true,
            Some("--refresh-seconds") => {
                refresh_override = Some(
                    args.next()
                        .and_then(|v| v.to_str()?.parse::<u32>().ok())
                        .context("--refresh-seconds requires a nonnegative integer")?,
                )
            }
            Some("--cache-size-mib") => {
                cache_size = args
                    .next()
                    .and_then(|v| v.to_str()?.parse::<std::num::NonZeroU32>().ok())
                    .context("--cache-size-mib requires a positive integer")?
                    .get();
            }
            Some("--cache-dir") => {
                cache_dir = Some(PathBuf::from(
                    args.next()
                        .filter(|p| !p.is_empty())
                        .context("--cache-dir requires a path")?,
                ));
            }
            Some("--check") => check = true,
            Some("--fullscreen") => fullscreen = true,
            Some("--blank-idle") => blank_idle = true,
            Some("--once") => once = true,
            Some("--headless") => headless = true,
            Some("--") => options = false,
            Some(opt) if opt.starts_with('-') => bail!("unknown option {opt}\n{USAGE}"),
            _ => ensure!(path.replace(PathBuf::from(arg)).is_none(), "{USAGE}"),
        }
    }
    ensure!(
        !(fullscreen && once),
        "Full-screen takeover stays open until you stop it. Remove --once for takeover or remove --fullscreen to play once in a window."
    );
    ensure!(
        !(check && headless || fullscreen && (check || headless)),
        "{USAGE}"
    );
    let path = path.context(USAGE)?;
    if check {
        let cache = cache::Cache::open(cache_dir, cache_size)?;
        let document = source::load(path.as_os_str(), &cache, source::Mode::Start)?;
        let (_, scene) = document.parse(Utc::now())?;
        println!("Valid rsmil playlist");
        let summary = scene.info.summary();
        if !summary.is_empty() {
            println!("{summary}");
        }
        return Ok(());
    }
    let continuous = !headless && !once;
    let (tx, rx) = mpsc::sync_channel(1);
    let reload = Arc::new(Reload {
        pending: AtomicBool::new(false),
        wake: tx.clone(),
    });
    let shortcut = continuous.then(|| reload.clone());
    let play = move |display: Option<display::Display>| -> Result<()> {
        if continuous
            && std::env::var_os("RSMIL_CONTROLLER").as_deref() == Some(std::ffi::OsStr::new("pipe"))
        {
            let reader = reload.clone();
            std::thread::spawn(move || reader.listen(std::io::stdin().lock()));
        }
        let stopped = Arc::new(AtomicBool::new(false));
        let interrupted = stopped.clone();
        let interrupt_wake = tx.clone();
        ctrlc::set_handler(move || {
            interrupted.store(true, Ordering::Relaxed);
            let _ = interrupt_wake.try_send(());
        })?;
        let mut announced = metadata::Info::default();
        let delay = Duration::from_secs(5);
        supervise(continuous, &stopped, &rx, &reload.pending, delay, |retry| {
            let cache = cache::Cache::open(cache_dir.clone(), cache_size)?;
            let decoder = media::Engine::new(
                display.clone(),
                tx.clone(),
                cache.clone(),
                stream,
                continuous,
            )?;
            let mut document = source::load(
                path.as_os_str(),
                &cache,
                if retry {
                    source::Mode::Retry
                } else {
                    source::Mode::Start
                },
            )?;
            let (updates, updated) = mpsc::channel::<Result<source::Document>>();
            let mut refresh_at = None;
            let mut refreshing = false;
            let controller = std::env::var_os("RSMIL_CONTROLLER").is_some();
            let mut ready = false;
            let mut refresh_failed = false;
            let mut report_update = false;
            // Relative presentations can replay the same immutable timing tree
            // and scene. Calendar schedules must resolve against the new epoch.
            let mut replay = None;
            'document: loop {
                let failures_at_start = decoder.failures.get();
                let origin = Instant::now();
                let epoch = Utc::now();
                let (playlist, scene) = if let Some(parsed) = replay.take() {
                    parsed
                } else {
                    let (item, scene) = document.parse(epoch)?;
                    (item, Arc::new(scene))
                };
                let mut watch = clock_watch::Watch::new(&playlist, continuous, origin, epoch);
                let inputs = display
                    .as_ref()
                    .map(|view| view.install(scene.clone(), &playlist, tx.clone()));
                if controller && announced != scene.info {
                    eprintln!("RSMIL_INFO {}", serde_json::to_string(&scene.info)?);
                    announced = scene.info.clone();
                }
                let seconds = refresh_override
                    .or(playlist.refresh_seconds)
                    .unwrap_or_default();
                if controller && (!ready || report_update) {
                    eprintln!("RSMIL_POLL {seconds}");
                }
                if report_update && controller {
                    eprintln!("RSMIL_UPDATED");
                    report_update = false;
                }
                if !ready && controller {
                    eprintln!("RSMIL_READY");
                    if document.fallback {
                        eprintln!("RSMIL_STATE_FALLBACK");
                    }
                    ready = true;
                }
                let interval = (seconds > 0).then(|| Duration::from_secs(u64::from(seconds)));
                if refresh_at.is_none() && !refreshing {
                    refresh_at = interval.map(|d| origin + d);
                }
                let mut active = Active::new(&playlist, 0, i64::MAX);
                loop {
                    if stopped.load(Ordering::Relaxed) {
                        break 'document;
                    }
                    if let Ok(update) = updated.try_recv() {
                        refreshing = false;
                        if controller && (refresh_failed || document.fallback) && update.is_ok() {
                            eprintln!("RSMIL_READY");
                        }
                        refresh_failed = update.is_err();
                        match update {
                            Ok(new_document) if new_document != document => {
                                document = new_document;
                                report_update = true;
                                eprintln!("Loaded updated playlist");
                                continue 'document;
                            }
                            Err(err) => {
                                if controller {
                                    eprintln!("RSMIL_STALE");
                                }
                                eprintln!(
                                    "Playlist refresh failed; continuing previous schedule: {err:#}"
                                )
                            }
                            _ if controller => eprintln!("RSMIL_UNCHANGED"),
                            _ => {}
                        }
                        refresh_at = interval.map(|d| Instant::now() + d);
                    }
                    if !refreshing
                        && (reload.pending.swap(false, Ordering::AcqRel)
                            || refresh_at.is_some_and(|t| Instant::now() >= t))
                    {
                        if controller {
                            eprintln!("RSMIL_CHECKING");
                        }
                        refreshing = true;
                        refresh_at = None;
                        let (path, cache, updates, wake) =
                            (path.clone(), cache.clone(), updates.clone(), tx.clone());
                        std::thread::spawn(move || {
                            let result =
                                source::load(path.as_os_str(), &cache, source::Mode::Refresh);
                            let _ = updates.send(result);
                            let _ = wake.try_send(());
                        });
                    }
                    if let Some(inputs) = &inputs {
                        for (input, at) in inputs.try_iter().take(128) {
                            active.input(
                                input,
                                at.saturating_duration_since(origin).as_millis() as i64,
                            );
                        }
                    }
                    decoder.deadline.set(None);
                    let failures = decoder.failures.get();
                    let next = active.step(origin.elapsed().as_millis() as i64, &decoder)?;

                    if controller && failures != decoder.failures.get() {
                        eprintln!("RSMIL_MEDIA_ERROR");
                    }
                    let media_wait = match next {
                        Step::Done(end) if continuous => {
                            let elapsed = origin.elapsed();
                            let failed = decoder.failures.get() != failures_at_start;
                            match replay_wait(end, elapsed, failed) {
                                None => {
                                    // Keep servicing refresh, decoder and stop messages.
                                    if let Some(watch) = &mut watch {
                                        watch.park();
                                    }
                                    None
                                }
                                Some(delay) if delay.is_zero() => {
                                    if watch.is_none() {
                                        drop(active);
                                        replay = Some((playlist, scene));
                                    }
                                    continue 'document;
                                }
                                Some(delay) => Some(delay),
                            }
                        }
                        Step::Done(_) if once || interval.is_none() => break 'document,
                        Step::Done(_) | Step::Wake(i64::MAX) => None,
                        Step::Wake(t) => Some(
                            Duration::from_millis(t.max(0) as u64).saturating_sub(origin.elapsed()),
                        ),
                    };
                    let wait = media_wait
                        .into_iter()
                        .chain(
                            decoder
                                .deadline
                                .get()
                                .map(|t| t.saturating_duration_since(Instant::now())),
                        )
                        .chain(refresh_at.map(|t| t.saturating_duration_since(Instant::now())))
                        .min();
                    if clock_watch::wait(&rx, wait, watch.as_mut()) {
                        // Rejoin the validated in-memory document. Preserve the
                        // window, cache, in-flight refresh and polling deadline.
                        if controller {
                            eprintln!("RSMIL_REALIGNED");
                        }
                        continue 'document;
                    }
                }
            }
            ensure!(
                continuous || decoder.failures.get() == 0,
                "{} media item(s) failed",
                decoder.failures.get()
            );
            Ok(())
        })
    };
    if headless {
        play(None)
    } else {
        display::run(fullscreen, blank_idle, shortcut, move |display| {
            play(Some(display))
        })
    }
}

// A successful empty or already-expired document has no advancing timeline.
// A zero-duration still can leave a frozen frame, including a pending download.
// Let its wake signal complete the frame instead of continuously reopening it.
fn replay_wait(end: timing::Tick, elapsed: Duration, failed: bool) -> Option<Duration> {
    let minimum = if failed && end < 100 {
        Duration::from_secs(5)
    } else if end <= 0 {
        return None;
    } else {
        Duration::from_millis(100)
    };
    Some(minimum.saturating_sub(elapsed))
}

// The native presentation outlives each scheduler attempt. Old decoder wakes
// must not shorten a retry delay, but a stop signal must interrupt it.
fn supervise(
    continuous: bool,
    stopped: &AtomicBool,
    wake: &mpsc::Receiver<()>,
    requested: &AtomicBool,
    delay: Duration,
    mut attempt: impl FnMut(bool) -> Result<()>,
) -> Result<()> {
    let mut retry = false;
    while !stopped.load(Ordering::Relaxed) {
        if retry && std::env::var_os("RSMIL_CONTROLLER").is_some() {
            eprintln!("RSMIL_CHECKING");
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| attempt(retry)))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("playback worker panicked")));
        let Err(err) = result else { return Ok(()) };
        if !continuous {
            return Err(err);
        }
        eprintln!("RSMIL_RETRY {err:#}");
        retry = true;
        let deadline = Instant::now() + delay;
        while !stopped.load(Ordering::Relaxed) && Instant::now() < deadline {
            if requested.swap(false, Ordering::AcqRel) {
                break;
            }
            if wake
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_err()
            {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
