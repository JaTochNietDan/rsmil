use crate::cache::{Cache, Resource, SharedAsset};
use anyhow::{Result, anyhow};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar, Mutex, OnceLock, mpsc},
    thread,
};
use url::Url;

type Reply = Arc<OnceLock<Result<SharedAsset, String>>>;

/// A queued playback job is wanted only while a decoder holds a ticket.
pub struct Ticket(Reply);

impl Ticket {
    pub fn poll(&self) -> Result<Option<SharedAsset>> {
        match self.0.get() {
            None => Ok(None),
            Some(Ok(asset)) => Ok(Some(asset.clone())),
            Some(Err(message)) => Err(anyhow!("{message}")),
        }
    }
}

struct Job {
    kind: Resource,
    url: Url,
    reply: Reply,
}

const ACTIVE_LIMIT: usize = 64;
const HINT_LIMIT: usize = 4;

#[derive(Default)]
struct Queue {
    active: VecDeque<Job>,
    hints: VecDeque<Job>,
    running: HashMap<(Url, Resource), Reply>,
    stopped: bool,
}

impl Queue {
    fn enqueue(&mut self, url: &Url, hint: bool) -> Option<Ticket> {
        self.enqueue_as(url, hint, Resource::Media)
    }

    fn enqueue_as(&mut self, url: &Url, hint: bool, kind: Resource) -> Option<Ticket> {
        if let Some(reply) = self.running.get(&(url.clone(), kind)) {
            return Some(Ticket(reply.clone()));
        }
        // Prune on submission as well as on dequeue. Even if all network
        // workers stall, completed schedules cannot leave a growing backlog.
        self.active.retain(|job| Arc::strong_count(&job.reply) > 1);
        if let Some(job) = self.active.iter().find(|j| j.url == *url && j.kind == kind) {
            return Some(Ticket(job.reply.clone()));
        }
        if let Some(index) = self
            .hints
            .iter()
            .position(|j| j.url == *url && j.kind == kind)
        {
            let ticket = Ticket(self.hints[index].reply.clone());
            if !hint && self.active.len() < ACTIVE_LIMIT {
                self.active.push_back(self.hints.remove(index).unwrap());
            }
            return Some(ticket);
        }
        let queue = if hint {
            if self.hints.len() >= HINT_LIMIT {
                return None;
            }
            &mut self.hints
        } else {
            if self.active.len() >= ACTIVE_LIMIT {
                return None;
            }
            &mut self.active
        };
        let reply = Reply::default();
        queue.push_back(Job {
            kind,
            url: url.clone(),
            reply: reply.clone(),
        });
        Some(Ticket(reply))
    }

    fn take(&mut self, hint: bool) -> Option<Job> {
        let job = if hint {
            self.hints.pop_front()?
        } else {
            loop {
                let job = self.active.pop_front()?;
                if Arc::strong_count(&job.reply) > 1 {
                    break job;
                }
            }
        };
        self.running
            .insert((job.url.clone(), job.kind), job.reply.clone());
        Some(job)
    }
}

#[derive(Default)]
struct Workers {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Workers {
    fn run(&self, cache: Cache, wake: mpsc::SyncSender<()>, hint: bool) {
        loop {
            let job = {
                let mut queue = self.queue.lock().unwrap();
                loop {
                    if queue.stopped {
                        return;
                    }
                    if let Some(job) = queue.take(hint) {
                        break job;
                    }
                    queue = self.changed.wait(queue).unwrap();
                }
            };
            // No queue lock is held across network or disk I/O.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cache
                    .fetch(&job.url, job.kind, false)
                    .map(Arc::new)
                    .map_err(|e| format!("{e:#}"))
            }))
            .unwrap_or_else(|_| Err("media download panicked".into()));
            // Publish before removing the in-flight entry. Every joined ticket
            // must observe a completed result even if a worker fails.
            let _ = job.reply.set(result);
            self.queue
                .lock()
                .unwrap()
                .running
                .remove(&(job.url, job.kind));
            if Arc::strong_count(&job.reply) > 1 {
                let _ = wake.try_send(());
            }
        }
    }
}

// Worker threads hold the shared state, never the owner's shutdown handle.
struct Owner(Arc<Workers>);
impl Drop for Owner {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock().unwrap();
        queue.stopped = true;
        queue.active.clear();
        queue.hints.clear();
        self.0.changed.notify_all();
    }
}

/// Two independent playback workers and one reserved for speculative work.
#[derive(Clone)]
pub struct Downloads {
    owner: Arc<Owner>,
}

impl Downloads {
    pub fn new(cache: Cache, wake: mpsc::SyncSender<()>) -> Self {
        let workers = Arc::new(Workers::default());
        let owner = Arc::new(Owner(workers.clone()));
        for hint in [false, false, true] {
            let workers = workers.clone();
            let cache = cache.clone();
            let wake = wake.clone();
            thread::spawn(move || workers.run(cache, wake, hint));
        }
        Self { owner }
    }

    fn enqueue(&self, url: &Url, hint: bool) -> Option<Ticket> {
        let workers = &self.owner.0;
        let ticket = workers.queue.lock().unwrap().enqueue(url, hint)?;
        workers.changed.notify_all();
        Some(ticket)
    }

    pub fn text(&self, url: &Url, hint: bool, stream: bool) -> Option<Ticket> {
        let workers = &self.owner.0;
        let kind = if stream {
            Resource::UncachedText
        } else {
            Resource::Text
        };
        let ticket = workers.queue.lock().unwrap().enqueue_as(url, hint, kind)?;
        workers.changed.notify_all();
        Some(ticket)
    }

    pub fn request(&self, url: &Url) -> Result<Ticket> {
        self.enqueue(url, false)
            .ok_or_else(|| anyhow!("too many simultaneous media downloads"))
    }

    pub fn prefetch(&self, url: &Url) -> Option<Ticket> {
        self.enqueue(url, true)
    }

    pub fn warm(&self, url: &Url) {
        if url.scheme() != "file" {
            let _ = self.prefetch(url);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        time::Duration,
    };

    fn url(i: usize) -> Url {
        Url::parse(&format!("https://example.org/{i}.png")).unwrap()
    }

    #[test]
    fn expired_requests_do_not_accumulate_or_start_after_a_stall() {
        let mut queue = Queue::default();
        for i in 0..10000 {
            drop(queue.enqueue(&url(i), false).unwrap());
            assert_eq!(queue.active.len(), 1);
        }
        assert!(queue.take(false).is_none());
        let first = queue.enqueue(&url(1), false).unwrap();
        let _live = queue.enqueue(&url(2), false).unwrap();
        drop(first);
        assert_eq!(queue.take(false).unwrap().url, url(2));
    }

    #[test]
    fn active_and_hint_limits_are_independent_and_duplicates_can_join() {
        let mut queue = Queue::default();
        let mut pending: Vec<_> = (0..ACTIVE_LIMIT)
            .map(|i| queue.enqueue(&url(i), false).unwrap())
            .collect();
        assert!(queue.enqueue(&url(100), false).is_none());
        let duplicate = queue.enqueue(&url(0), false).unwrap();
        assert!(Arc::ptr_eq(&duplicate.0, &pending[0].0));
        for i in 100..100 + HINT_LIMIT {
            assert!(queue.enqueue(&url(i), true).is_some());
        }
        assert!(queue.enqueue(&url(200), true).is_none());
        pending.pop();
        let _current = queue.enqueue(&url(201), false).unwrap();
        assert_eq!(queue.active.len(), ACTIVE_LIMIT);
        assert_eq!(queue.hints.len(), HINT_LIMIT);
    }

    #[test]
    fn text_downloads_share_only_matching_resource_and_storage_modes() {
        let mut q = Queue::default();
        let media = q.enqueue(&url(1), false).unwrap();
        let text = q.enqueue_as(&url(1), true, Resource::Text).unwrap();
        let joined = q.enqueue_as(&url(1), false, Resource::Text).unwrap();
        assert!(Arc::ptr_eq(&text.0, &joined.0));
        assert!(!Arc::ptr_eq(&text.0, &media.0));
        assert!(q.take(true).is_none());
        q.take(false).unwrap();
        q.take(false).unwrap();
        assert!(Arc::ptr_eq(
            &text.0,
            &q.enqueue_as(&url(1), false, Resource::Text).unwrap().0
        ));
        assert!(!Arc::ptr_eq(
            &text.0,
            &q.enqueue_as(&url(1), false, Resource::UncachedText)
                .unwrap()
                .0
        ));
    }

    #[test]
    fn promotion_and_inflight_join_share_one_error() {
        let mut queue = Queue::default();
        let hint = queue.enqueue(&url(0), true).unwrap();
        let first = queue.enqueue(&url(0), false).unwrap();
        assert!(queue.take(true).is_none());
        let job = queue.take(false).unwrap();
        let second = queue.enqueue(&url(0), false).unwrap();
        assert!(queue.take(false).is_none());
        assert!(first.poll().unwrap().is_none());
        assert!(job.reply.set(Err("offline".into())).is_ok());
        for ticket in [hint, first, second] {
            assert_eq!(ticket.poll().err().unwrap().to_string(), "offline");
        }
    }

    #[test]
    fn owner_shutdown_discards_both_queues() {
        let workers = Arc::new(Workers::default());
        let owner = Owner(workers.clone());
        let _live = workers
            .queue
            .lock()
            .unwrap()
            .enqueue(&url(0), false)
            .unwrap();
        workers.queue.lock().unwrap().enqueue(&url(1), true);
        drop(owner);
        let mut q = workers.queue.lock().unwrap();
        assert!(q.stopped && q.take(false).is_none() && q.take(true).is_none());
    }

    #[test]
    fn concurrent_consumers_share_a_real_http_response_and_scheduler_wake() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let src = Url::parse(&format!(
            "http://{}/test.png",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let (wake, rx) = mpsc::sync_channel(1);
        let downloads = Downloads::new(cache, wake);
        let (connected, started) = mpsc::channel();
        let (release, go) = mpsc::channel();
        let limit = Duration::from_secs(5);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(limit)).unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            connected.send(()).unwrap();
            go.recv_timeout(limit).unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nCache-Control: max-age=600\r\nConnection: close\r\n\r\ntest").unwrap();
        });
        downloads.warm(&src);
        started.recv_timeout(limit).unwrap();
        let a = downloads.request(&src).unwrap();
        let b = downloads.request(&src).unwrap();
        release.send(()).unwrap();
        rx.recv_timeout(limit).unwrap();
        let first = a.poll().unwrap().unwrap();
        let second = b.poll().unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        server.join().unwrap();
    }

    #[test]
    fn two_stalled_transfers_skip_retired_slots_when_one_worker_returns() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        // Distinct cache lock shards ensure the test only stalls on HTTP.
        let mut shards = std::collections::HashSet::new();
        let urls: Vec<_> = (0..)
            .map(|i| base.join(&format!("{i}.png")).unwrap())
            .filter(|url| {
                use sha2::{Digest, Sha256};
                shards.insert(Sha256::digest(format!("media:{url}"))[0])
            })
            .take(3)
            .collect();
        let (wake, rx) = mpsc::sync_channel(1);
        let downloads = Downloads::new(cache, wake);
        let limit = Duration::from_secs(5);
        let (send, connections) = mpsc::channel();
        let handler = thread::spawn(move || {
            for _ in 0..3 {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(limit)).unwrap();
                let mut lines = BufReader::new(&stream).lines();
                let request = lines.next().unwrap().unwrap();
                for line in lines {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                send.send((request, stream)).unwrap();
            }
        });
        let a = downloads.request(&urls[0]).unwrap();
        let b = downloads.request(&urls[1]).unwrap();
        let (_, mut first) = connections.recv_timeout(limit).unwrap();
        let (_, mut second) = connections.recv_timeout(limit).unwrap();
        drop((a, b));
        for i in 0..100 {
            drop(
                downloads
                    .request(&base.join(&format!("expired-{i}.png")).unwrap())
                    .unwrap(),
            );
        }
        let current = downloads.request(&urls[2]).unwrap();
        let response=b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nCache-Control: max-age=600\r\nConnection: close\r\n\r\ntest";
        first.write_all(response).unwrap();
        let (request, mut third) = connections.recv_timeout(limit).unwrap();
        assert_eq!(request.split_whitespace().nth(1), Some(urls[2].path()));
        third.write_all(response).unwrap();
        second.write_all(response).unwrap();
        rx.recv_timeout(limit).unwrap();
        assert!(current.poll().unwrap().is_some());
        handler.join().unwrap();
    }
}
