mod cache;
mod display;
mod downloads;
mod gui;
mod media;
mod player;
mod playlist;
mod priority;
mod source;
mod timing;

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

const USAGE: &str = "Usage: rsmil [--check | --headless] [--refresh-seconds N] [--stream-media] [--cache-size-mib N] [--cache-dir PATH] [PLAYLIST.smil | URL]\n  With no arguments, open the playlist window.\n  --check      Validate the SMIL profile without opening media\n  --headless   Decode with synchronized headless sinks\n  --refresh-seconds N   Recheck the playlist periodically (0 disables)\n  --stream-media        Bypass media caching and prefetch\n  --cache-size-mib N    Target disk cache size in MiB (default 1024)\n  --cache-dir PATH      Use this cache directory (overrides RSMIL_CACHE_DIR)";

fn main() -> Result<()> {
    if std::env::args_os().len() == 1 {
        return gui::open();
    }
    #[cfg(target_os = "macos")]
    {
        gstreamer::macos_main(run)
    }
    #[cfg(not(target_os = "macos"))]
    {
        run()
    }
}

fn run() -> Result<()> {
    let mut check = false;
    let mut headless = false;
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
            Some("--headless") => headless = true,
            Some("--") => options = false,
            Some(opt) if opt.starts_with('-') => bail!("unknown option {opt}\n{USAGE}"),
            _ => ensure!(path.replace(PathBuf::from(arg)).is_none(), "{USAGE}"),
        }
    }
    ensure!(!(check && headless), "{USAGE}");
    let path = path.context(USAGE)?;
    let cache = cache::Cache::open(cache_dir, cache_size)?;
    let mut document = source::load(path.as_os_str(), &cache, false)?;
    if check {
        playlist::parse(&document.0, &document.1, Utc::now())?;
        println!("Valid rsmil playlist");
        return Ok(());
    }
    let (tx, rx) = mpsc::sync_channel(1);
    let decoder = media::Engine::new(headless, tx.clone(), (!stream).then(|| cache.clone()))?;
    let stopped = Arc::new(AtomicBool::new(false));
    let interrupted = stopped.clone();
    let interrupt_wake = tx.clone();
    ctrlc::set_handler(move || {
        interrupted.store(true, Ordering::Relaxed);
        let _ = interrupt_wake.try_send(());
    })?;
    if std::env::var_os("RSMIL_CONTROLLER").is_some() {
        eprintln!("RSMIL_READY");
    }
    let (updates, updated) = mpsc::channel();
    'document: loop {
        let origin = Instant::now();
        let playlist = playlist::parse(&document.0, &document.1, Utc::now())?;
        let interval = refresh_override
            .or(playlist.refresh_seconds)
            .filter(|s| *s > 0)
            .map(|s| Duration::from_secs(u64::from(s)));
        let mut refresh_at = interval.map(|d| origin + d);
        let mut active = Active::new(&playlist, 0, i64::MAX);
        loop {
            if stopped.load(Ordering::Relaxed) {
                break 'document;
            }
            if let Ok(update) = updated.try_recv() {
                match update {
                    Ok(new_document) if new_document != document => {
                        document = new_document;
                        eprintln!("Loaded updated playlist");
                        continue 'document;
                    }
                    Err(err) => {
                        eprintln!("Playlist refresh failed; continuing previous schedule: {err:#}")
                    }
                    _ => {}
                }
                refresh_at = interval.map(|d| Instant::now() + d);
            }
            if refresh_at.is_some_and(|t| Instant::now() >= t) {
                refresh_at = None;
                let (path, cache, updates, wake) =
                    (path.clone(), cache.clone(), updates.clone(), tx.clone());
                std::thread::spawn(move || {
                    let result = source::load(path.as_os_str(), &cache, true).and_then(|doc| {
                        playlist::parse(&doc.0, &doc.1, Utc::now())?;
                        Ok(doc)
                    });
                    let _ = updates.send(result);
                    let _ = wake.try_send(());
                });
            }
            let next = active.step(origin.elapsed().as_millis() as i64, &decoder)?;
            decoder.displays.close_unused();
            let media_wait = match next {
                Step::Done(_) if interval.is_none() => break 'document,
                Step::Done(_) | Step::Wake(i64::MAX) => None,
                Step::Wake(t) => {
                    Some(Duration::from_millis(t.max(0) as u64).saturating_sub(origin.elapsed()))
                }
            };
            let wait = media_wait
                .into_iter()
                .chain(refresh_at.map(|t| t.saturating_duration_since(Instant::now())))
                .min();
            if let Some(wait) = wait {
                let _ = rx.recv_timeout(wait);
            } else {
                let _ = rx.recv();
            }
        }
    }
    ensure!(
        decoder.failures.get() == 0,
        "{} media item(s) failed",
        decoder.failures.get()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
