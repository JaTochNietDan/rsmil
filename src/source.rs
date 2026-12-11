use crate::cache::{Cache, Resource, XML_LIMIT};
use anyhow::{Context, Result, ensure};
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

pub fn load(source: &OsStr, cache: &Cache, force: bool) -> Result<(String, Url)> {
    if let Some(text) = source.to_str()
        && text.contains("://")
    {
        return cache
            .fetch(&network_url(text)?, Resource::Playlist, force)?
            .document();
    }
    let path = Path::new(source);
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
