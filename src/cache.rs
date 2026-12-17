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
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tempfile::{Builder, NamedTempFile};
use url::Url;

const MEDIA_LIMIT: u64 = 256 << 20;
pub const DEFAULT_CACHE_MIB: u32 = 1024;
const TEXT_LIMIT: u64 = 256 << 10;
pub const XML_LIMIT: u64 = 8 << 20;

#[derive(Clone)]
pub struct Cache {
    root: PathBuf,
    budget: u64,
    agent: ureq::Agent,
    last_warning: Arc<Mutex<Option<Instant>>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Resource {
    Text,
    UncachedText,
    State,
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
    Text(String),
    Image(Arc<[u8]>),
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
            Body::Text(xml) => xml,
            Body::Stream | Body::Image(_) => bail!("expected a playlist body"),
        };
        Ok((xml, self.base))
    }
}

type Validate<'a> = dyn FnMut(&str, &Url) -> Result<()> + 'a;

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
            last_warning: Default::default(),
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
        file.try_lock_shared()?;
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

    fn warn(&self, err: &dyn std::fmt::Display) {
        let mut last = self.last_warning.lock().unwrap();
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(30)) {
            return;
        }
        *last = Some(Instant::now());
        if std::env::var_os("RSMIL_CONTROLLER").is_some() {
            eprintln!("RSMIL_CACHE_BYPASS");
        }
        eprintln!("Disk cache unavailable, continuing online: {err}");
    }

    fn lock(&self, key: &str) -> Result<File> {
        fs::create_dir_all(&self.root)?;
        let guard = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join(format!("{}.lock", &key[..2])))?;
        // A stalled transfer in another process (or an unrelated URL on
        // this shard) must never hold the presentation hostage.
        guard.try_lock()?;
        Ok(guard)
    }

    pub fn fetch(&self, url: &Url, kind: Resource, force: bool) -> Result<Asset> {
        if matches!(
            kind,
            Resource::Text | Resource::UncachedText | Resource::State
        ) {
            let mut asset = if url.scheme() == "file" {
                let path = url
                    .to_file_path()
                    .map_err(|_| anyhow::anyhow!("invalid text path"))?;
                ensure!(path.metadata()?.is_file(), "expected a regular text file");
                let file = File::open(&path).context("opening external text")?;
                Asset {
                    media_type: None,
                    base: url.clone(),
                    body: Body::Disk { path, _pin: file },
                }
            } else {
                self.fetch_http(url, kind, force, None)?
            };
            // Read on the download worker. Release the pin before rendering.
            if let Body::Disk { _pin, .. } = &asset.body {
                let mut text = String::new();
                _pin.take(TEXT_LIMIT + 1).read_to_string(&mut text)?;
                ensure!(
                    text.len() as u64 <= TEXT_LIMIT,
                    "external text exceeds 256 KiB"
                );
                if kind == Resource::State && url.scheme() == "file" {
                    crate::state::Schema::default()
                        .external(&text)
                        .context("validating local state")?;
                }
                asset.body = Body::Text(text);
            }
            return Ok(asset);
        }
        self.fetch_http(url, kind, force, None)
    }

    // Validate a new playlist with its external state before publishing
    // the cache index. A cache hit still needs a separate state check.
    pub fn playlist(&self, url: &Url, force: bool, validate: &mut Validate<'_>) -> Result<Asset> {
        self.fetch_http(url, Resource::Playlist, force, Some(validate))
    }

    fn fetch_http(
        &self,
        url: &Url,
        kind: Resource,
        force: bool,
        validate: Option<&mut Validate<'_>>,
    ) -> Result<Asset> {
        let prefix = match kind {
            Resource::Playlist => "xml",
            Resource::State => "state",
            Resource::Media => "media",
            Resource::Text | Resource::UncachedText => "text",
        };
        let key = format!("{:x}", Sha256::digest(format!("{prefix}:{url}").as_bytes()));
        let guard = (kind != Resource::UncachedText)
            .then(|| self.lock(&key).map_err(|err| self.warn(&err)).ok())
            .flatten();
        let index = self.root.join(format!("{key}.json"));
        // Index replacements are atomic and the pinned blobs are immutable.
        // A fresh hit can be used even when another writer holds the shard.
        let mut stored = (kind != Resource::UncachedText)
            .then(|| fs::read(&index).ok())
            .flatten()
            .and_then(|b| serde_json::from_slice::<Entry>(&b).ok())
            .and_then(|entry| self.pin(&entry).ok().map(|asset| (entry, asset)));
        if guard.is_none() && kind == Resource::Media && stored.is_none() {
            return Ok(Asset {
                media_type: None,
                base: url.clone(),
                body: Body::Stream,
            });
        }
        // Optional menu data must not hold the idle screen for the full
        // video transfer timeout. Share the allowance across redirects.
        let state_deadline =
            (kind == Resource::State).then(|| Instant::now() + Duration::from_secs(8));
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
            if let Some(deadline) = state_deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                ensure!(!left.is_zero(), "state request timed out");
                get = get.timeout(left);
            }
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
            if !permit_storage && guard.is_some() {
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
                if guard.is_some()
                    && permit_storage
                    && entry.policy.is_storable()
                    && merged.headers.get("vary").is_none_or(|v| v != "*")
                {
                    if let Err(err) = save(&index, &entry) {
                        // Never keep an older, less restrictive revalidation policy.
                        let _ = fs::remove_file(&index);
                        self.warn(&err);
                    }
                } else if guard.is_some() {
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
            let cacheable = guard.is_some()
                && permit_storage
                && policy.is_storable()
                && response.header("vary").is_none_or(|v| v != "*");
            let length = response
                .header("content-length")
                .and_then(|v| v.parse::<u64>().ok());
            if kind == Resource::Media
                && (!cacheable
                    || !finite_media(&current, &response)
                    || length.is_none_or(|n| n > MEDIA_LIMIT.min(self.budget)))
            {
                if guard.is_some() {
                    let _ = fs::remove_file(&index);
                }
                // Use the current response once, without retaining it on disk or
                // making playbin reopen the URL. Larger resources still stream.
                if !cacheable
                    && media_type == Some(crate::playlist::MediaType::Image)
                    && let Some(size @ 1..=2_097_152) = length
                {
                    let mut data = vec![0; size as usize];
                    response.into_reader().read_exact(&mut data)?;
                    return Ok(Asset {
                        media_type,
                        base: current,
                        body: Body::Image(data.into()),
                    });
                }
                return Ok(Asset {
                    media_type,
                    base: url.clone(),
                    body: Body::Stream,
                });
            }
            let limit = match kind {
                Resource::Playlist => XML_LIMIT,
                Resource::State => crate::state::MAX_BYTES as u64,
                Resource::Media => MEDIA_LIMIT,
                Resource::Text | Resource::UncachedText => TEXT_LIMIT,
            };
            let mut reader = response.into_reader().take(limit + 1);
            // Keep the validated XML available if a cache write fails. Video
            // bodies stay bounded to one transfer buffer, even with no space left.
            let xml = if kind != Resource::Media {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 <= limit && length.is_none_or(|n| n == bytes.len() as u64),
                    "incomplete or oversized text document"
                );
                let xml = String::from_utf8(bytes)?;
                if kind == Resource::State {
                    crate::state::Schema::default()
                        .external(&xml)
                        .context("validating downloaded state")?;
                } else if let Some(validate) = validate {
                    validate(&xml, &current).context("validating downloaded playlist")?;
                } else if kind == Resource::Playlist {
                    crate::playlist::parse(&xml, &current, chrono::Utc::now())
                        .context("validating downloaded playlist")?;
                }
                Some(xml)
            } else {
                None
            };
            let fallback = |xml| match xml {
                Some(xml) => Asset {
                    media_type,
                    base: current.clone(),
                    body: Body::Text(xml),
                },
                None => Asset {
                    media_type,
                    base: url.clone(),
                    body: Body::Stream,
                },
            };
            if !cacheable {
                if guard.is_some() {
                    let _ = fs::remove_file(&index);
                }
                return Ok(fallback(xml));
            }
            let Some((temp, size)) = self.stage(&key, xml.as_deref(), reader, length)? else {
                return Ok(fallback(xml));
            };
            let entry = Entry {
                media_type,
                body: temp
                    .path()
                    .with_extension("blob")
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                size,
                base: current.to_string(),
                policy,
                allow_offline: offline_allowed(headers.headers()),
            };
            let asset = match self.commit(temp, &index, &entry) {
                Ok(asset) => asset,
                Err(err) => {
                    self.warn(&err);
                    return Ok(fallback(xml));
                }
            };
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

    // Storage errors permit streaming. A network read error or a short body
    // must still fail the download rather than publishing a partial file.
    fn stage(
        &self,
        key: &str,
        xml: Option<&str>,
        mut reader: impl Read,
        length: Option<u64>,
    ) -> Result<Option<(NamedTempFile, u64)>> {
        let mut temp = match partial(&self.root, key) {
            Ok(temp) => temp,
            Err(err) => {
                self.warn(&err);
                return Ok(None);
            }
        };
        if let Some(text) = xml {
            if let Err(err) = temp.write_all(text.as_bytes()) {
                self.warn(&err);
                return Ok(None);
            }
            return Ok(Some((temp, text.len() as u64)));
        }
        let mut buffer = vec![0u8; 64 * 1024];
        let mut size = 0u64;
        loop {
            let count = match reader.read(&mut buffer) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                break;
            }
            if let Err(err) = temp.write_all(&buffer[..count]) {
                self.warn(&err);
                return Ok(None);
            }
            size += count as u64;
        }
        ensure!(
            size <= MEDIA_LIMIT && length == Some(size),
            "incomplete or oversized HTTP body"
        );
        Ok(Some((temp, size)))
    }

    fn commit(&self, temp: NamedTempFile, index: &Path, entry: &Entry) -> Result<Asset> {
        temp.persist(self.root.join(&entry.body))?;
        self.pin(entry)
            .and_then(|asset| {
                save(index, entry)?;
                Ok(asset)
            })
            .inspect_err(|_| {
                self.remove_unpinned(&entry.body);
            })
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
    const SHOW: &str = "<smil><body><img src='menu.png' dur='5s'/></body></smil>";

    #[test]
    fn unavailable_storage_bypasses_disk_then_recovers_without_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("occupied");
        fs::write(&path, b"keep").unwrap();
        let cache = Cache::at(path.clone(), 1).unwrap();
        let (url, server) = serve(vec![
            ok("max-age=60", SHOW),
            ok("max-age=60", "invalid"),
            ok("max-age=60", SHOW),
            ok("max-age=60", "video"),
        ]);
        let playlist = cache.fetch(&url, Resource::Playlist, false).unwrap();
        assert!(matches!(playlist.body, Body::Text(_)));
        assert_eq!(playlist.document().unwrap(), (SHOW.into(), url.clone()));
        assert!(cache.fetch(&url, Resource::Playlist, true).is_err());
        let stream = cache.fetch(&url, Resource::Media, false).unwrap();
        assert!(matches!(stream.body, Body::Stream));
        assert_eq!(stream.playback_url().unwrap(), url);
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        fs::remove_file(&path).unwrap();
        for kind in [Resource::Playlist, Resource::Media] {
            assert!(matches!(
                cache.fetch(&url, kind, false).unwrap().body,
                Body::Disk { .. }
            ));
        }
        assert_eq!(server.join().unwrap().len(), 4);
    }

    #[test]
    fn failed_index_commit_keeps_valid_xml_and_leaves_no_partial_assets() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let (url, server) = serve(vec![ok("max-age=60", SHOW), ok("max-age=60", "video")]);
        for prefix in ["xml", "media"] {
            let key = format!("{:x}", Sha256::digest(format!("{prefix}:{url}").as_bytes()));
            fs::create_dir(dir.path().join(format!("{key}.json"))).unwrap();
        }
        let asset = cache.fetch(&url, Resource::Playlist, false).unwrap();
        assert_eq!(asset.document().unwrap().0, SHOW);
        assert!(matches!(
            cache.fetch(&url, Resource::Media, false).unwrap().body,
            Body::Stream
        ));
        assert_eq!(server.join().unwrap().len(), 2);
        assert!(dir.path().read_dir().unwrap().all(|e| !matches!(
            e.unwrap().path().extension().and_then(|v| v.to_str()),
            Some("part" | "blob")
        )));
    }

    #[test]
    fn busy_shard_serves_fresh_data_without_waiting_or_replacing_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let (url, server) = serve(vec![
            ok("max-age=3600", SHOW),
            ok("max-age=60", "<smil><body><brush dur='1s'/></body></smil>"),
        ]);
        cache.fetch(&url, Resource::Playlist, false).unwrap();
        let key = format!("{:x}", Sha256::digest(format!("xml:{url}").as_bytes()));
        let held = cache.lock(&key).unwrap();
        assert_eq!(
            cache
                .fetch(&url, Resource::Playlist, false)
                .unwrap()
                .document()
                .unwrap()
                .0,
            SHOW
        );
        let asset = cache.fetch(&url, Resource::Playlist, true).unwrap();
        assert!(matches!(asset.body, Body::Text(_)));
        assert!(asset.document().unwrap().0.contains("brush"));
        drop(held);
        assert_eq!(server.join().unwrap().len(), 2);
        assert_eq!(
            cache
                .fetch(&url, Resource::Playlist, false)
                .unwrap()
                .document()
                .unwrap()
                .0,
            SHOW
        );
    }

    #[test]
    fn truncated_network_body_still_fails_without_publishing_a_blob() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let (url, server) = serve(vec![
            ok("max-age=60", "video").replace("Length: 5", "Length: 50"),
        ]);
        assert!(cache.fetch(&url, Resource::Media, false).is_err());
        server.join().unwrap();
        assert!(
            dir.path()
                .read_dir()
                .unwrap()
                .all(|e| e.unwrap().path().extension().unwrap() == "lock")
        );
    }

    #[test]
    fn external_text_obeys_storage_mode_and_http_cache_policy() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let (url, server) = serve(vec![
            ok("max-age=3600", "Lunch"),
            ok("max-age=3600", "Live"),
        ]);
        for (kind, expected) in [
            (Resource::Text, "Lunch"),
            (Resource::UncachedText, "Live"),
            (Resource::Text, "Lunch"),
        ] {
            let asset = cache.fetch(&url, kind, false).unwrap();
            assert!(matches!(asset.body,Body::Text(ref value) if value==expected));
        }
        assert_eq!(server.join().unwrap().len(), 2);
        let (url, server) = serve(vec![ok("no-store", "One"), ok("no-store", "Two")]);
        for expected in ["One", "Two"] {
            let asset = cache.fetch(&url, Resource::Text, false).unwrap();
            assert!(matches!(asset.body,Body::Text(ref value) if value==expected));
        }
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn external_text_rejects_oversized_and_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let path = dir.path().join("menu.txt");
        let url = Url::from_file_path(&path).unwrap();
        for bytes in [vec![b'x'; TEXT_LIMIT as usize + 1], vec![255]] {
            fs::write(&path, bytes).unwrap();
            assert!(cache.fetch(&url, Resource::Text, false).is_err());
        }
        let (url, server) = serve(vec![ok(
            "max-age=3600",
            &"x".repeat(TEXT_LIMIT as usize + 1),
        )]);
        assert!(cache.fetch(&url, Resource::Text, false).is_err());
        server.join().unwrap();
        assert!(
            !dir.path().read_dir().unwrap().any(|e| e
                .unwrap()
                .path()
                .extension()
                .is_some_and(|s| s == "blob"))
        );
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
    fn unchanged_playlist_still_loads_a_changed_state_source() {
        use crate::source::{Mode, load};
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let xml = r#"<smil><head><state xml:base="data/" src="menu.xml"/></head><body/></smil>"#;
        let unchanged = "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nCache-Control: max-age=3600\r\nConnection: close\r\n\r\n";
        let (url, server) = serve(vec![
            ok("max-age=3600", xml),
            ok("no-store", "<data>lunch</data>"),
            unchanged.into(),
            ok("no-store", "<data>dinner</data>"),
        ]);
        let source = std::ffi::OsStr::new(url.as_str());
        let first = load(source, &cache, Mode::Start).unwrap();
        let next = load(source, &cache, Mode::Refresh).unwrap();
        assert!(first != next && first.xml == next.xml);
        let requests = server.join().unwrap();
        assert!(requests[2].contains("if-none-match: \"v1\""));
        assert!(requests[1].starts_with("get /data/menu.xml "));
        assert!(requests[3].starts_with("get /data/menu.xml "));
        assert!(requests[3].contains("cache-control: no-cache"));
    }

    #[test]
    fn state_revalidates_and_preserves_last_valid_offline_copy() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), 1).unwrap();
        let original = "<data><price>42</price></data>";
        let (url, server) = serve(vec![ok("max-age=0", original), ok("max-age=0", "<broken>")]);
        assert_eq!(
            cache
                .fetch(&url, Resource::State, false)
                .unwrap()
                .document()
                .unwrap()
                .0,
            original
        );
        assert!(cache.fetch(&url, Resource::State, true).is_err());
        assert!(server.join().unwrap()[1].contains("if-none-match: \"v1\""));
        let reopened = Cache::at(dir.path().into(), 1).unwrap();
        assert_eq!(
            reopened
                .fetch(&url, Resource::State, false)
                .unwrap()
                .document()
                .unwrap()
                .0,
            original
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
    fn no_store_images_use_the_current_response_and_leave_no_cache_body() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::at(dir.path().into(), DEFAULT_CACHE_MIB).unwrap();
        let (url, server) = serve(vec![
            ok("no-store", "bytes").replace("video/webm", "image/png"),
        ]);
        let asset = cache.fetch(&url, Resource::Media, false).unwrap();
        assert!(matches!(asset.body,Body::Image(b) if &*b==b"bytes"));
        assert!(
            dir.path()
                .read_dir()
                .unwrap()
                .all(|f| f.unwrap().path().extension().unwrap() == "lock")
        );
        server.join().unwrap();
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
