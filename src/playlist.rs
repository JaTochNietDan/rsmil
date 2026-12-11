use crate::timing::{Tick, Time, clock};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use roxmltree::{Document, Node};
use url::Url;

pub struct Item {
    pub refresh_seconds: Option<u32>,
    pub begin: Time,
    pub end: Option<Time>,
    pub dur: Option<Tick>,
    pub repetitions: Option<u32>, // None means indefinite.
    pub kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Audio,
    Video,
    Image,
}

pub enum Kind {
    Prefetch(Url),
    Seq(Vec<Item>),
    Par(Vec<Item>),
    Priority(crate::priority::Schedule),
    Media {
        src: Url,
        clip: Tick,
        clip_end: Option<Tick>,
        media_type: MediaType,
    },
}

fn attributes(node: Node, allowed: &[&str]) -> Result<()> {
    for a in node.attributes() {
        if a.name() == "id"
            && matches!(
                a.namespace(),
                None | Some("http://www.w3.org/XML/1998/namespace")
            )
        {
            continue;
        }
        ensure!(
            a.namespace().is_none() && allowed.contains(&a.name()),
            "unsupported attribute '{}' on <{}>",
            a.name(),
            node.tag_name().name()
        );
    }
    ensure!(
        node.children()
            .filter(|n| n.is_text())
            .filter_map(|n| n.text())
            .all(|t| t.trim().is_empty()),
        "unexpected text in <{}>",
        node.tag_name().name()
    );
    Ok(())
}

pub fn parse(xml: &str, base: &Url, epoch: DateTime<Utc>) -> Result<Item> {
    let doc = Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 100_000,
            ..Default::default()
        },
    )?;
    let root = doc.root_element();
    ensure!(
        root.tag_name().name() == "smil"
            && matches!(
                root.tag_name().namespace(),
                None | Some("http://www.w3.org/ns/SMIL")
                    | Some("http://www.w3.org/2001/SMIL20/Language")
            ),
        "expected SMIL document"
    );
    attributes(root, &[])?;
    let mut body = None;
    let mut refresh_seconds = None;
    let mut saw_head = false;
    let mut saw_layout = false;
    for n in root.children().filter(Node::is_element) {
        ensure!(
            n.tag_name().namespace() == root.tag_name().namespace(),
            "unexpected namespace"
        );
        match n.tag_name().name() {
            "head" if !saw_head && body.is_none() => {
                saw_head = true;
                attributes(n, &[])?;
                for meta in n.children().filter(Node::is_element) {
                    ensure!(
                        meta.tag_name().namespace() == root.tag_name().namespace(),
                        "unexpected head namespace"
                    );
                    if meta.tag_name().name() == "layout" {
                        ensure!(!saw_layout, "duplicate layout");
                        single_region(meta, root)?;
                        saw_layout = true;
                        continue;
                    }
                    ensure!(
                        meta.tag_name().name() == "meta"
                            && !meta.children().any(|c| c.is_element()),
                        "unsupported head element <{}>",
                        meta.tag_name().name()
                    );
                    if !meta
                        .attribute("http-equiv")
                        .is_some_and(|s| s.eq_ignore_ascii_case("refresh"))
                    {
                        continue;
                    }
                    ensure!(
                        refresh_seconds.is_none() && !meta.children().any(|c| c.is_element()),
                        "invalid or duplicate Refresh meta"
                    );
                    refresh_seconds = Some(
                        meta.attribute("content")
                            .context("Refresh requires content in seconds")?
                            .trim()
                            .parse::<u32>()
                            .context("invalid Refresh seconds")?,
                    );
                }
            }
            "body" if body.is_none() => body = Some(n),
            name => bail!("unsupported or duplicate <{name}>"),
        }
    }
    ensure!(
        saw_layout || !root.descendants().any(|n| n.attribute("region").is_some()),
        "media region requires a declared layout"
    );
    let mut root = item(body.context("missing body")?, base, epoch, false, 0)?;
    root.refresh_seconds = refresh_seconds;
    Ok(root)
}

fn single_region(layout: Node, root: Node) -> Result<()> {
    let elements: Vec<_> = layout.children().filter(Node::is_element).collect();
    let [canvas, region] = elements.as_slice() else {
        bail!("only one full-canvas region is supported")
    };
    ensure!(
        canvas.has_tag_name("root-layout")
            && region.has_tag_name("region")
            && canvas.attribute("width").is_some()
            && canvas.attribute("height").is_some()
            && ["width", "height"]
                .iter()
                .all(|k| canvas.attribute(*k) == region.attribute(*k))
            && ["left", "top"]
                .iter()
                .all(|k| region.attribute(*k).unwrap_or("0") == "0"),
        "expected one full-canvas region"
    );
    let name = region
        .attribute("regionName")
        .or_else(|| region.attribute("id"))
        .context("missing region name")?;
    ensure!(
        root.descendants()
            .filter_map(|n| n.attribute("region"))
            .all(|r| r == name),
        "unknown media region"
    );
    Ok(())
}

fn priority_schedule(n: Node, base: &Url, epoch: DateTime<Utc>, depth: usize) -> Result<Kind> {
    use crate::priority::{Class, Schedule, Window};
    let mut classes = Vec::new();
    let mut fallback = false;
    for class in n.children().filter(Node::is_element) {
        ensure!(
            class.has_tag_name("priorityClass") && !fallback,
            "expected ordered priority classes with fallback last"
        );
        attributes(class, &["higher", "lower", "peers"])?;
        for (key, value) in [("higher", "stop"), ("lower", "defer"), ("peers", "stop")] {
            ensure!(
                class.attribute(key).is_none_or(|v| v == value),
                "unsupported priority policy {key}"
            );
        }
        let sequences: Vec<_> = class.children().filter(Node::is_element).collect();
        let [seq] = sequences.as_slice() else {
            bail!("expected one sequence per priority class")
        };
        attributes(*seq, &["begin", "end", "repeatCount"])?;
        ensure!(
            seq.has_tag_name("seq") && seq.attribute("repeatCount") == Some("indefinite"),
            "expected a looping priority sequence"
        );
        let window = match (seq.attribute("begin"), seq.attribute("end")) {
            (None, None) => {
                fallback = true;
                None
            }
            (Some(begin), Some(end)) => Some(Window::parse(begin, end)?),
            _ => bail!("expected both begin and end for a daily window"),
        };
        let mut children = Vec::new();
        for child in seq.children().filter(Node::is_element) {
            ensure!(
                child.tag_name().namespace() == n.tag_name().namespace(),
                "unexpected priority child namespace"
            );
            children.push(item(child, base, epoch, true, depth + 3)?);
        }
        ensure!(!children.is_empty(), "empty looping priority sequence");
        classes.push(Class {
            window,
            sequence: Item {
                begin: Time::Offset(0),
                end: None,
                dur: None,
                repetitions: Some(1),
                refresh_seconds: None,
                kind: Kind::Seq(children),
            },
        });
    }
    ensure!(!classes.is_empty(), "empty exclusive schedule");
    Ok(Kind::Priority(Schedule { epoch, classes }))
}

fn media_url(n: Node, base: &Url) -> Result<Url> {
    let source = n
        .attribute("src")
        .filter(|s| !s.trim().is_empty())
        .context("missing media src")?;
    let src = base.join(source)?;
    ensure!(
        base.scheme() == "file" || src.scheme() != "file",
        "network playlists cannot open local files"
    );
    ensure!(
        matches!(src.scheme(), "file" | "http" | "https"),
        "unsupported media URI scheme"
    );
    Ok(src)
}

fn item(n: Node, base: &Url, epoch: DateTime<Utc>, sequential: bool, depth: usize) -> Result<Item> {
    let name = n.tag_name().name();
    ensure!(depth < 64, "timing tree exceeds 64 levels");
    let timing = |key| {
        n.attribute(key)
            .map(|s| Time::parse(s, epoch).with_context(|| format!("<{name}> {key}={s:?}")))
            .transpose()
    };
    let begin = timing("begin")?.unwrap_or(Time::Offset(0));
    ensure!(
        !sequential || matches!(begin, Time::Offset(v) if v >= 0),
        "a seq child needs a nonnegative offset begin; use par for wallclock begins"
    );
    let end = timing("end")?;
    let dur = n
        .attribute("dur")
        .map(|v| {
            if v == "indefinite" && name == "par" {
                Ok(Tick::MAX)
            } else {
                clock(v)
            }
        })
        .transpose()
        .context("invalid dur")?;
    let repetitions = match n.attribute("repeatCount").map(str::trim) {
        None => Some(1),
        Some(value) => {
            ensure!(
                dur.is_some_and(|d| d > 0),
                "repeatCount requires an explicit positive dur in this profile"
            );
            if value == "indefinite" {
                None
            } else {
                let count = value
                    .parse::<u32>()
                    .context("repeatCount must be a positive integer or indefinite")?;
                ensure!(count > 0, "repeatCount must be positive");
                Some(count)
            }
        }
    };
    let media = matches!(name, "audio" | "video" | "img");
    let kind = if name == "prefetch" {
        attributes(
            n,
            &[
                "src",
                "begin",
                "end",
                "dur",
                "mediaSize",
                "mediaTime",
                "bandwidth",
            ],
        )?;
        ensure!(
            !n.children().any(|c| c.is_element()),
            "unsupported prefetch child"
        );
        // Honor whole-resource hints; partial and bandwidth-limited hints can
        // be declined by the user agent rather than exceeding the requested amount.
        let whole = ["mediaSize", "mediaTime", "bandwidth"].iter().all(|key| {
            n.attribute(*key)
                .is_none_or(|v| matches!(v.trim(), "100%" | "0%"))
        });
        let src = media_url(n, base)?;
        if whole {
            Kind::Prefetch(src)
        } else {
            Kind::Seq(Vec::new())
        }
    } else if media {
        attributes(
            n,
            &[
                "begin",
                "end",
                "dur",
                "repeatCount",
                "src",
                "clipBegin",
                "clipEnd",
                "region",
                "popName",
                "popFileName",
                "popTags",
            ],
        )?;
        ensure!(
            n.children().all(|c| !c.is_element()),
            "nested media content is unsupported"
        );
        let src = media_url(n, base)?;
        let clip_time = |key| {
            n.attribute(key)
                .map(|s| clock(s.strip_prefix("npt=").unwrap_or(s)))
                .transpose()
        };
        ensure!(
            name != "img"
                || (n.attribute("clipBegin").is_none() && n.attribute("clipEnd").is_none()),
            "clipping a still image is unsupported"
        );
        let clip = clip_time("clipBegin")?.unwrap_or(0);
        let clip_end = clip_time("clipEnd")?;
        ensure!(
            clip_end.is_none_or(|v| v > clip),
            "clipEnd must follow clipBegin"
        );
        Kind::Media {
            src,
            clip,
            clip_end,
            media_type: match name {
                "audio" => MediaType::Audio,
                "img" => MediaType::Image,
                _ => MediaType::Video,
            },
        }
    } else if name == "excl" {
        attributes(n, &["begin", "end", "dur"])?;
        priority_schedule(n, base, epoch, depth)?
    } else {
        ensure!(
            matches!(name, "body" | "seq" | "par"),
            "unsupported element <{name}>"
        );
        attributes(n, &["begin", "end", "dur", "repeatCount"])?;
        let mut children = Vec::new();
        for c in n.children().filter(Node::is_element) {
            ensure!(
                c.tag_name().namespace() == n.tag_name().namespace()
                    && c.tag_name().name() != "body",
                "unexpected child of <{name}>"
            );
            children.push(item(c, base, epoch, name != "par", depth + 1)?);
        }
        if name == "par" {
            Kind::Par(children)
        } else {
            Kind::Seq(children)
        }
    };
    Ok(Item {
        refresh_seconds: None,
        begin,
        end,
        dur,
        repetitions,
        kind,
    })
}

impl Item {
    pub fn first_resource(&self) -> Option<&Url> {
        match &self.kind {
            Kind::Priority(_) => None,
            Kind::Media { src, .. } | Kind::Prefetch(src) => Some(src),
            Kind::Seq(children) | Kind::Par(children) => {
                children.iter().find_map(Item::first_resource)
            }
        }
    }
}
