use crate::cache::{Cache, Resource, SharedAsset};
use anyhow::{Result, anyhow};
use std::{
    sync::{Arc, mpsc},
    thread,
};
use url::Url;

pub type Ticket = mpsc::Receiver<Result<SharedAsset>>;
type Job = (Url, Option<mpsc::Sender<Result<SharedAsset>>>);

/// Speculative work has its own bounded queue so an upcoming clip cannot starve
/// active playback. The disk cache serializes requests for the same resource.
#[derive(Clone)]
pub struct Downloads {
    active: mpsc::Sender<Job>,
    upcoming: mpsc::SyncSender<Job>,
}

impl Downloads {
    pub fn new(cache: Cache, wake: mpsc::SyncSender<()>) -> Self {
        let (active, requests) = mpsc::channel::<Job>();
        let (upcoming, hints) = mpsc::sync_channel(4);
        for input in [requests, hints] {
            let cache = cache.clone();
            let wake = wake.clone();
            thread::spawn(move || {
                for (url, reply) in input {
                    let result = cache.fetch(&url, Resource::Media, false).map(Arc::new);
                    if let Some(reply) = reply {
                        let _ = reply.send(result);
                        let _ = wake.try_send(());
                    }
                }
            });
        }
        Self { active, upcoming }
    }
    pub fn request(&self, url: &Url) -> Result<Ticket> {
        let (reply, ticket) = mpsc::channel();
        self.active
            .send((url.clone(), Some(reply)))
            .map_err(|_| anyhow!("download worker stopped"))?;
        Ok(ticket)
    }
    pub fn prefetch(&self, url: &Url) -> Option<Ticket> {
        let (reply, ticket) = mpsc::channel();
        self.upcoming.try_send((url.clone(), Some(reply))).ok()?;
        Some(ticket)
    }

    pub fn warm(&self, url: &Url) {
        if url.scheme() != "file" {
            let _ = self.upcoming.try_send((url.clone(), None));
        }
    }
}
