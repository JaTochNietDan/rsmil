//! Resolve media and prefetch references from the final document URL and
//! the actual XML tree, including wrappers flattened by content selection.
use super::MediaType;
use anyhow::{Context, Result, bail, ensure};
use roxmltree::{Node, NodeId};
use std::collections::HashMap;
use url::Url;

pub(super) const XML_BASE: (&str, &str) = ("http://www.w3.org/XML/1998/namespace", "base");

pub(super) struct Resources<'a> {
    document: &'a Url,
    bases: HashMap<NodeId, Url>,
    remaining: usize,
}

impl<'a> Resources<'a> {
    pub fn new(document: &'a Url) -> Self {
        // A long inherited prefix can expand a small document into gigabytes
        // of owned URLs. Bound the expanded representation as well as the XML.
        Self {
            document,
            bases: HashMap::new(),
            remaining: 32 << 20,
        }
    }

    fn resolve(&mut self, base: Option<NodeId>, value: &str) -> Result<Url> {
        let parent = base.map_or(self.document, |id| &self.bases[&id]);
        let url = join(parent, value, self.document.scheme() == "file")?;
        self.reserve(url)
    }

    fn reserve(&mut self, url: Url) -> Result<Url> {
        self.remaining = self
            .remaining
            .checked_sub(url.as_str().len())
            .context("expanded media URLs exceed 32 MiB")?;
        Ok(url)
    }

    pub fn media_url(&mut self, n: Node) -> Result<Url> {
        let source = n
            .attribute("src")
            .filter(|s| !s.trim().is_empty())
            .context("missing media src")?;
        let base = self.base(n)?;
        self.resolve(base, source)
    }

    pub fn template_base(&mut self, n: Node) -> Result<Url> {
        let base = self.base(n)?;
        self.reserve(base.map_or(self.document, |id| &self.bases[&id]).clone())
    }

    fn base(&mut self, n: Node) -> Result<Option<NodeId>> {
        let mut path = Vec::new();
        let mut base = None;
        for ancestor in n.ancestors().filter(Node::is_element) {
            if let Some(value) = ancestor.attribute(XML_BASE) {
                if self.bases.contains_key(&ancestor.id()) {
                    base = Some(ancestor.id());
                    break;
                }
                path.push((ancestor, value));
            }
        }
        for (ancestor, value) in path.into_iter().rev() {
            let resolved = self
                .resolve(base, value)
                .with_context(|| format!("invalid xml:base on <{}>", ancestor.tag_name().name()))?;
            self.bases.insert(ancestor.id(), resolved);
            base = Some(ancestor.id());
        }
        Ok(base)
    }
}

pub(super) fn join(parent: &Url, value: &str, allow_local: bool) -> Result<Url> {
    let url = parent.join(value)?;
    ensure!(
        allow_local || url.scheme() != "file",
        "network playlists cannot open local files"
    );
    ensure!(
        matches!(url.scheme(), "file" | "http" | "https"),
        "unsupported media URI scheme"
    );
    Ok(url)
}

impl MediaType {
    pub fn from_mime(value: &str) -> Option<Self> {
        let (kind, subtype) = value.split(';').next()?.trim().split_once('/')?;
        if subtype.is_empty() || subtype.contains('/') || subtype.contains(char::is_whitespace) {
            return None;
        }
        match kind.to_ascii_lowercase().as_str() {
            "audio" => Some(Self::Audio),
            "video" => Some(Self::Video),
            "image" => Some(Self::Image),
            _ => None,
        }
    }
}

pub(super) fn media_type(n: Node, src: &Url) -> Result<MediaType> {
    let name = n.tag_name().name();
    if let Some(value) = n.attribute("type") {
        let mime = value.split(';').next().unwrap_or_default().trim();
        let (kind, subtype) = mime.split_once('/').context("invalid media type")?;
        ensure!(
            !subtype.is_empty() && !subtype.contains('/') && !mime.contains(char::is_whitespace),
            "invalid media type"
        );
        if matches!(
            mime.to_ascii_lowercase().as_str(),
            "text/plain" | "application/smil+xml" | "application/smiltext+xml" | "text/smil"
        ) {
            return Ok(MediaType::Text);
        }
        if let Some(ty) = MediaType::from_mime(mime) {
            return Ok(ty);
        }
        if !kind.eq_ignore_ascii_case("application") {
            bail!("unsupported media type {mime}")
        }
    }
    Ok(match name {
        "text" | "textstream" => MediaType::Text,
        "img" => MediaType::Image,
        "audio" => MediaType::Audio,
        "ref" => infer(src),
        _ => MediaType::Video,
    })
}

pub(super) fn infer(src: &Url) -> MediaType {
    if crate::smil_text::text_path(src) {
        return MediaType::Text;
    }
    match src
        .path()
        .rsplit_once('.')
        .map(|p| p.1.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg" | "png" | "bmp" | "webp" | "gif" | "tiff" | "tif" | "avif") => {
            MediaType::Image
        }
        Some("wav" | "mp3" | "flac" | "aac" | "m4a" | "oga" | "opus") => MediaType::Audio,
        _ => MediaType::Video,
    }
}
