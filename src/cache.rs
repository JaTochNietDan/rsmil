//! Private HTTP cache. A small atomic index points at an immutable, complete body.
//! Shared file locks pin media while GStreamer is using it, including across processes.
use anyhow::{Context, Result, bail, ensure};
use http_cache_semantics::{AfterResponse, BeforeRequest, CacheOptions, CachePolicy};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tempfile::{Builder, NamedTempFile};
use url::Url;

const MEDIA_LIMIT: u64 = 256 << 20;
pub const DEFAULT_CACHE_MIB: u32 = 1024;
pub const XML_LIMIT: u64 = 8 << 20;

#[derive(Clone)]
pub struct Cache {
    root: PathBuf,
    budget: u64,
    agent: ureq::Agent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    Playlist,
    Media,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    #[serde(default)]
    media_type: Option<crate::playlist::MediaType>,
    body: String,
    size: u64,
    base: String,
    policy: CachePolicy,
    allow_offline: bool,
}

pub struct Asset {
    pub media_type: Option<crate::playlist::MediaType>,
    pub base: Url,
    pub body: Body,
}

pub enum Body {
    Disk { path: PathBuf, _pin: File },
    Xml(String),
    Stream,
}

impl Asset {
    pub fn playback_url(&self) -> Result<Url> {
        match &self.body {
            Body::Disk { path, .. } => {
                Url::from_file_path(path).map_err(|_| anyhow::anyhow!("invalid cache path"))
            }
            _ => Ok(self.base.clone()),
        }
    }
    pub fn document(self) -> Result<(String, Url)> {
        let xml = match self.body {
            Body::Disk { path, _pin } => fs::read_to_string(path)?,
            Body::Xml(xml) => xml,
            Body::Stream => bail!("expected a playlist body"),
        };
        Ok((xml, self.base))
    }
}

impl Cache {
    pub fn open(directory: Option<PathBuf>, size_mib: u32) -> Result<Self> {
        let root = directory
            .or_else(|| std::env::var_os("RSMIL_CACHE_DIR").map(PathBuf::from))
            .map(|p| p.join("http-v1"))
            .or_else(|| dirs::cache_dir().map(|d| d.join("rsmil").join("http-v1")))
            .context("no application cache directory")?;
        Self::at(root, size_mib)
    }
    pub fn at(root: PathBuf, size_mib: u32) -> Result<Self> {
        let cache = Self {
            root: std::path::absolute(root)?,
            budget: u64::from(size_mib) << 20,
            agent: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(4))
                .timeout(Duration::from_secs(90))
                .build(),
        };
        cache.trim();
        Ok(cache)
    }

    fn pin(&self, entry: &Entry) -> Result<Asset> {
        ensure!(
            Path::new(&entry.body).components().count() == 1 && entry.body.ends_with(".blob"),
            "invalid cache index"
        );
        let path = self.root.join(&entry.body);
        let file = File::open(&path)?;
        file.lock_shared()?;
        ensure!(
            file.metadata()?.len() == entry.size,
            "incomplete cached body"
        );
        let _ = file.set_modified(SystemTime::now());
        Ok(Asset {
            media_type: entry.media_type,
            base: Url::parse(&entry.base)?,
            body: Body::Disk { path, _pin: file },
        })
    }

    pub fn fetch(&self, url: &Url, kind: Resource, force: bool) -> Result<Asset> {
        fs::create_dir_all(&self.root)?;
        let prefix = if kind == Resource::Playlist {
            "xml"
        } else {
            "media"
        };
        let key = format!("{:x}", Sha256::digest(format!("{prefix}:{url}").as_bytes()));
        let guard = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join(format!("{}.lock", &key[..2])))?;
        guard.lock()?;
        let index = self.root.join(format!("{key}.json"));
        let mut stored = fs::read(&index)
            .ok()
            .and_then(|b| serde_json::from_slice::<Entry>(&b).ok())
            .and_then(|entry| self.pin(&entry).ok().map(|asset| (entry, asset)));
        let mut current = url.clone();
        let mut permit_storage = true;
        for _ in 0..10 {
            let mut request = http::Request::get(current.as_str())
                .header("accept-encoding", "identity")
                .body(())?;
            let same = stored.as_ref().filter(|(e, _)| e.base == current.as_str());
            if force {
                request
                    .headers_mut()
                    .insert("cache-control", "no-cache".parse()?);
            }
            if let Some((entry, _)) = same {
                match entry.policy.before_request(&request, SystemTime::now()) {
                    BeforeRequest::Fresh(_) if !force && permit_storage => {
                        return Ok(stored.unwrap().1);
                    }
                    BeforeRequest::Stale { request: parts, .. } => {
                        *request.headers_mut() = parts.headers
                    }
                    _ => {}
                }
            }
            let mut get = self.agent.get(current.as_str());
            for (name, value) in request.headers() {
                get = get.set(name.as_str(), value.to_str()?);
            }
            let response = match get.call() {
                Ok(r) => r,
                Err(err) => {
                    let unavailable = matches!(
                        &err,
                        ureq::Error::Transport(_) | ureq::Error::Status(500..=599, _)
                    );
                    if unavailable
                        && let Some((e, _)) = &stored
                        && e.allow_offline
                        && !force
                    {
                        return Ok(stored.unwrap().1);
                    }
                    return Err(err.into());
                }
            };
            let now = SystemTime::now();
            let mut headers = http::Response::builder().status(response.status());
            for name in response.headers_names() {
                for v in response.all(&name) {
                    headers = headers.header(&name, v);
                }
            }
            let mut headers = headers.body(())?;
            let directives = response.all("cache-control").join(",").to_ascii_lowercase();
            let directive = |name: &str| {
                directives
                    .split(',')
                    .any(|v| v.trim().split('=').next() == Some(name))
            };
            permit_storage &= !directive("no-store");
            if !permit_storage {
                let _ = fs::remove_file(&index);
            }
            if matches!(response.status(), 301 | 302 | 303 | 307 | 308) {
                current = crate::source::network_url(
                    current
                        .join(
                            response
                                .header("location")
                                .context("redirect without Location")?,
                        )?
                        .as_str(),
                )?;
                continue;
            }
            if response.status() == 304 {
                let (mut entry, mut asset) = stored.take().context("304 without a cached body")?;
                ensure!(entry.base == current.as_str(), "304 from a different URL");
                // A 304 can omit validators already supplied in the conditional request.
                if !headers.headers().contains_key("etag")
                    && !headers.headers().contains_key("last-modified")
                {
                    for (key, value) in [
                        ("etag", "if-none-match"),
                        ("last-modified", "if-modified-since"),
                    ] {
                        if let Some(v) = request.headers().get(value) {
                            headers.headers_mut().insert(key, v.clone());
                        }
                    }
                }
                let AfterResponse::NotModified(_, mut merged) =
                    entry.policy.after_response(&request, &headers, now)
                else {
                    // A conflicting validator needs a new full GET.
                    continue;
                };
                for key in [
                    "cache-control",
                    "expires",
                    "date",
                    "age",
                    "vary",
                    "etag",
                    "last-modified",
                ] {
                    if headers.headers().contains_key(key) {
                        merged.headers.remove(key);
                        for v in headers.headers().get_all(key) {
                            merged.headers.append(key, v.clone());
                        }
                    }
                }
                if let Some(ty) = response.header("content-type") {
                    entry.media_type = crate::playlist::MediaType::from_mime(ty);
                    asset.media_type = entry.media_type;
                }
                entry.allow_offline = offline_allowed(&merged.headers);
                entry.policy = CachePolicy::new_options(
                    &request,
                    &merged,
                    now,
                    CacheOptions {
                        shared: false,
                        ..Default::default()
                    },
                );
                if permit_storage
                    && entry.policy.is_storable()
                    && merged.headers.get("vary").is_none_or(|v| v != "*")
                {
                    save(&index, &entry)?;
                } else {
                    let _ = fs::remove_file(&index);
                }
                return Ok(asset);
            }
            ensure!(
                response.status() == 200,
                "unexpected HTTP status {}",
                response.status()
            );
            let media_type = response
                .header("content-type")
                .and_then(crate::playlist::MediaType::from_mime);
            let policy = CachePolicy::new_options(
                &request,
                &headers,
                now,
                CacheOptions {
                    shared: false,
                    ..Default::default()
                },
            );
            let cacheable = permit_storage
                && policy.is_storable()
                && response.header("vary").is_none_or(|v| v != "*");
            let length = response
                .header("content-length")
                .and_then(|v| v.parse::<u64>().ok());
            if !cacheable {
                let _ = fs::remove_file(&index);
            }
            if kind == Resource::Media
                && (!cacheable
                    || !finite_media(&current, &response)
                    || length.is_none_or(|n| n > MEDIA_LIMIT.min(self.budget)))
            {
                let _ = fs::remove_file(&index);
                return Ok(Asset {
                    media_type,
                    base: url.clone(),
                    body: Body::Stream,
                });
            }
            let limit = if kind == Resource::Playlist {
                XML_LIMIT
            } else {
                MEDIA_LIMIT
            };
            let mut reader = response.into_reader().take(limit + 1);
            if !cacheable && kind == Resource::Playlist {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 <= limit && length.is_none_or(|n| n == bytes.len() as u64),
                    "incomplete or oversized playlist"
                );
                let xml = String::from_utf8(bytes)?;
                crate::playlist::parse(&xml, &current, chrono::Utc::now())?;
                return Ok(Asset {
                    media_type,
                    base: current,
                    body: Body::Xml(xml),
                });
            }
            let mut temp = partial(&self.root, &key)?;
            let size = io::copy(&mut reader, temp.as_file_mut())?;
            ensure!(
                size <= limit && length.is_none_or(|n| n == size),
                "incomplete or oversized HTTP body"
            );
            if kind == Resource::Playlist {
                let xml = fs::read_to_string(temp.path())?;
                crate::playlist::parse(&xml, &current, chrono::Utc::now())
                    .context("validating downloaded playlist")?;
            }
            let name = temp
                .path()
                .with_extension("blob")
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            temp.persist(self.root.join(&name))?;
            let entry = Entry {
                media_type,
                body: name,
                size,
                base: current.to_string(),
                policy,
                allow_offline: offline_allowed(headers.headers()),
            };
            let asset = self.pin(&entry)?;
            save(&index, &entry)?;
            if let Some((old, old_asset)) = stored {
                drop(old_asset);
                self.remove_unpinned(&old.body);
            }
            drop(guard);
            self.trim();
            return Ok(asset);
        }
        bail!("too many redirects")
    }

    fn remove_unpinned(&self, name: &str) -> bool {
        let path = self.root.join(name);
        if let Ok(f) = File::open(&path)
            && f.try_lock().is_ok()
        {
            return fs::remove_file(path).is_ok();
        }
        false
    }
    fn trim(&self) {
        let Ok(files) = fs::read_dir(&self.root) else {
            return;
        };
        let mut bodies = Vec::new();
        let mut total = 0;
        for f in files.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let Some((key, _)) = name.split_once('-') else {
                continue;
            };
            if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if name.ends_with(".part") {
                // A writer holds the shard lock throughout a transfer. Recover leftovers
                // from a killed player only after that lock becomes available.
                if let Ok(lock) = File::open(self.root.join(format!("{}.lock", &key[..2])))
                    && lock.try_lock().is_ok()
                {
                    let _ = fs::remove_file(f.path());
                }
            }
            if name.ends_with(".blob")
                && let Ok(m) = f.metadata()
            {
                bodies.push((
                    m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    name,
                    m.len(),
                ));
                total += m.len();
            }
        }
        if total <= self.budget {
            return;
        }
        bodies.sort_unstable();
        for (_, name, size) in bodies {
            if total <= self.budget {
                break;
            }
            if let Some(shard) = name.get(..2)
                && let Ok(lock) = File::open(self.root.join(format!("{shard}.lock")))
                && lock.try_lock().is_ok()
                && self.remove_unpinned(&name)
            {
                total -= size;
                let index = self.root.join(format!("{}.json", &name[..64]));
                if fs::read(&index)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Entry>(&b).ok())
                    .is_some_and(|e| e.body == name)
                {
                    let _ = fs::remove_file(index);
                }
            }
        }
    }
}

fn partial(root: &Path, key: &str) -> Result<NamedTempFile> {
    Ok(Builder::new()
        .prefix(&format!("{key}-"))
        .suffix(".part")
        .tempfile_in(root)?)
}

fn save(path: &Path, entry: &Entry) -> Result<()> {
    let mut f = partial(
        path.parent().unwrap(),
        path.file_stem().unwrap().to_str().unwrap(),
    )?;
    serde_json::to_writer(&mut f, entry)?;
    f.flush()?;
    f.persist(path)?;
    Ok(())
}
fn offline_allowed(headers: &http::HeaderMap) -> bool {
    !headers
        .get_all("cache-control")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|d| {
            matches!(
                d.trim()
                    .split('=')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .as_str(),
                "no-cache" | "must-revalidate" | "no-store"
            )
        })
}
fn finite_media(url: &Url, r: &ureq::Response) -> bool {
    let ty = r.content_type();
    let ext = url
        .path()
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    !matches!(ext.as_str(), "m3u8" | "m3u" | "mpd" | "pls")
        && (ty.starts_with("image/")
            || ty.starts_with("video/")
            || ty.starts_with("audio/")
            || ty == "application/ogg"
            || (ty == "application/octet-stream"
                && matches!(
                    ext.as_str(),
                    "mp4" | "webm" | "ogg" | "mov" | "mp3" | "wav" | "jpg" | "jpeg" | "png"
                )))
        && !ty.to_ascii_lowercase().contains("mpegurl")
}

pub type SharedAsset = Arc<Asset>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        thread,
    };

    fn serve(responses: Vec<String>) -> (Url, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!(
            "http://{}/clip.webm",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let worker = thread::spawn(move || {
            let mut seen = Vec::new();
            for response in responses {
                let (mut tcp, _) = listener.accept().unwrap();
                let req = BufReader::new(&tcp)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                seen.push(req.to_ascii_lowercase());
                tcp.write_all(response.as_bytes()).unwrap();
            }
            seen
        });
        (url, worker)
    }
    fn ok(control: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/webm\r\nETag: \"v1\"\r\nCache-Control: {control}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }
    #[test]
    fn media_type_survives_disk_cache_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = serve(vec![
            ok("max-age=3600", "image").replace("video/webm", "image/png"),
        ]);
        for _ in 0..2 {
            let cache = Cache::at(dir.path().into(), 1).unwrap();
            let asset = cache.fetch(&url, Resource::Media, false).unwrap();
            assert_eq!(asset.media_type, Some(crate::playlist::MediaType::Image));
        }
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn fresh_disk_hits_then_conditional_refresh_and_offline_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), DEFAULT_CACHE_MIB).unwrap();
        let (url,server)=serve(vec![ok("max-age=3600","video"),"HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nCache-Control: max-age=0\r\nConnection: close\r\n\r\n".into()]);
        let first = cache
            .fetch(&url, Resource::Media, false)
            .unwrap()
            .playback_url()
            .unwrap();
        assert_eq!(first.scheme(), "file");
        assert_eq!(
            cache
                .fetch(&url, Resource::Media, false)
                .unwrap()
                .playback_url()
                .unwrap(),
            first
        );
        assert_eq!(
            cache
                .fetch(&url, Resource::Media, true)
                .unwrap()
                .playback_url()
                .unwrap(),
            first
        );
        let requests = server.join().unwrap();
        assert!(requests[1].contains("if-none-match: \"v1\""));
        let reopened = Cache::at(dir.path().into(), DEFAULT_CACHE_MIB).unwrap();
        assert_eq!(
            reopened
                .fetch(&url, Resource::Media, false)
                .unwrap()
                .playback_url()
                .unwrap(),
            first
        );
    }

    #[test]
    fn invalid_playlist_update_preserves_offline_copy() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), DEFAULT_CACHE_MIB).unwrap();
        let xml = "<smil><body><img src='menu.png' dur='5s'/></body></smil>";
        let (url, server) = serve(vec![ok("max-age=0", xml), ok("max-age=0", "broken XML")]);
        assert_eq!(
            cache
                .fetch(&url, Resource::Playlist, false)
                .unwrap()
                .document()
                .unwrap()
                .0,
            xml
        );
        assert!(cache.fetch(&url, Resource::Playlist, true).is_err());
        server.join().unwrap();
        assert_eq!(
            cache
                .fetch(&url, Resource::Playlist, false)
                .unwrap()
                .document()
                .unwrap()
                .0,
            xml
        );
    }

    #[test]
    fn honors_no_store_and_mandatory_validation() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), DEFAULT_CACHE_MIB).unwrap();
        let (url, server) = serve(vec![ok("no-store", "video"), ok("no-cache", "video")]);
        assert!(matches!(
            cache.fetch(&url, Resource::Media, false).unwrap().body,
            Body::Stream
        ));
        assert!(
            dir.path()
                .read_dir()
                .unwrap()
                .all(|f| f.unwrap().path().extension().unwrap() == "lock")
        );
        cache.fetch(&url, Resource::Media, false).unwrap();
        server.join().unwrap();
        assert!(cache.fetch(&url, Resource::Media, false).is_err());
    }
}
