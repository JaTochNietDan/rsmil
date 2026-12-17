use crate::cache::{Cache, Resource, XML_LIMIT};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use std::sync::Arc;
use std::{ffi::OsStr, fs::File, io::Read, path::Path};
use url::Url;

pub fn network_url(text: &str) -> Result<Url> {
    let url = Url::parse(text.trim()).context("enter a complete HTTP or HTTPS playlist URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host().is_some(),
        "enter a complete HTTP or HTTPS playlist URL"
    );
    Ok(url)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Start,
    Retry,
    Refresh,
}

// The SMIL and the state bytes form a single presentation snapshot. Polling
// replaces them together, including when only the data has changed.
#[derive(PartialEq, Eq)]
pub struct Document {
    pub xml: String,
    pub base: Url,
    state: Option<Arc<str>>,
    pub fallback: bool,
}

impl Document {
    pub fn parse(
        &self,
        epoch: DateTime<Utc>,
    ) -> Result<(crate::playlist::Item, crate::layout::Scene)> {
        crate::playlist::parse_with_state(&self.xml, &self.base, epoch, |_| Ok(self.state.clone()))
    }
}

#[derive(Default)]
struct Data {
    xml: Option<Arc<str>>,
    fallback: bool,
}

fn validate(xml: &str, base: &Url, cache: &Cache, mode: Mode) -> Result<Data> {
    let mut data = Data::default();
    crate::playlist::parse_with_state(xml, base, Utc::now(), |url| {
        let result = cache
            .fetch(url, Resource::State, mode != Mode::Start)
            .and_then(|asset| asset.document());
        match result {
            Ok((text, _)) => data.xml = Some(Arc::from(text)),
            Err(err) if mode != Mode::Refresh => {
                eprintln!("External state unavailable, using inline data: {err:#}");
                data.fallback = true;
            }
            Err(err) => return Err(err.context("refreshing external state")),
        }
        Ok(data.xml.clone())
    })?;
    Ok(data)
}

pub fn load(source: &OsStr, cache: &Cache, mode: Mode) -> Result<Document> {
    let mut checked = None;
    let (xml, base) = if let Some(text) = source.to_str()
        && text.contains("://")
    {
        cache
            .playlist(
                &network_url(text)?,
                mode != Mode::Start,
                &mut |xml, base| {
                    checked = Some(validate(xml, base, cache, mode)?);
                    Ok(())
                },
            )?
            .document()?
    } else {
        local(Path::new(source))?
    };
    // A 304, a fresh cache hit or a local file does not pass through
    // validation of a downloaded response. Recheck the dependent XML.
    let state = match checked {
        Some(data) => data,
        None if mode == Mode::Refresh || xml.contains("<state") || xml.contains(":state") => {
            validate(&xml, &base, cache, mode)?
        }
        None => Data::default(),
    };
    Ok(Document {
        xml,
        base,
        state: state.xml,
        fallback: state.fallback,
    })
}

fn local(path: &Path) -> Result<(String, Url)> {
    let mut xml = String::new();
    File::open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .take(XML_LIMIT + 1)
        .read_to_string(&mut xml)?;
    ensure!(xml.len() as u64 <= XML_LIMIT, "playlist exceeds 8 MiB");
    let base = Url::from_file_path(std::path::absolute(path)?)
        .map_err(|_| anyhow::anyhow!("invalid playlist path"))?;
    Ok((xml, base))
}
