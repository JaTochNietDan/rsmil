//! Descriptive metadata is outside the timing tree. Never interpret its
//! payload as media, styles, link targets, conditionals or refresh directives.
use anyhow::{Context, Result, ensure};
use roxmltree::Node;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub title: String,
    pub creator: String,
    pub description: String,
}

fn annotation(n: Node) -> bool {
    matches!(n.tag_name().name(), "meta" | "metadata")
        && n.parent_element()
            .is_some_and(|p| p.tag_name().namespace() == n.tag_name().namespace())
}

pub fn element(n: &Node) -> bool {
    n.is_element() && !annotation(*n)
}

// roxmltree yields a contiguous preorder traversal, including the node itself.
// Skip entire payloads in linear time, without walking every node's ancestors.
fn nodes<'a, 'i>(root: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    let mut skip = 0;
    root.descendants().filter(move |n| {
        if skip > 0 {
            skip -= 1;
            return false;
        }
        if annotation(*n)
            || (n.has_tag_name("state")
                && n.parent_element().is_some_and(|p| p.has_tag_name("head")))
        {
            skip = n.descendants().len() - 1;
        }
        true
    })
}

pub fn elements<'a, 'i>(root: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    nodes(root).filter(element)
}

fn clean(value: &str) -> String {
    let mut text = String::new();
    let mut space = false;
    for ch in value.chars().take(512) {
        if ch.is_whitespace() {
            space = !text.is_empty();
        } else if !ch.is_control()
            && !matches!(ch,'\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            if space {
                text.push(' ');
            }
            text.push(ch);
            space = false;
        }
    }
    text
}

impl Info {
    pub fn byline(&self) -> String {
        match (self.title.is_empty(), self.creator.is_empty()) {
            (false, false) => format!("{} · {}", self.title, self.creator),
            (false, true) => self.title.clone(),
            (true, false) => self.creator.clone(),
            (true, true) => String::new(),
        }
    }

    pub fn summary(&self) -> String {
        [self.byline(), self.description.clone()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn window_title(&self) -> String {
        if self.title.is_empty() {
            "RSMIL Presentation".to_owned()
        } else {
            format!("{} — RSMIL", self.title)
        }
    }

    fn record(&mut self, name: &str, value: &str) {
        let field = match name.trim().to_ascii_lowercase().as_str() {
            "title" | "dc.title" => &mut self.title,
            "author" | "creator" | "dc.creator" => &mut self.creator,
            "description" | "abstract" | "dc.description" => &mut self.description,
            _ => return,
        };
        if field.is_empty() {
            *field = clean(value);
        }
    }

    pub fn read(root: Node) -> Result<(Self, Option<u32>)> {
        let mut info = Self::default();
        let mut dc = Self::default();
        let mut refresh = None;
        for n in nodes(root).filter(|n| annotation(*n)) {
            let owner = n.parent_element().unwrap();
            let head = owner.has_tag_name("head") && owner.parent_element() == Some(root);
            let document = head || owner == root;
            if n.has_tag_name("metadata") {
                if document {
                    for field in n.descendants().filter(|c| {
                        matches!(
                            c.tag_name().namespace(),
                            Some("http://purl.org/dc/elements/1.1/" | "http://purl.org/dc/terms/")
                        )
                    }) {
                        if let Some(value) = field.text() {
                            dc.record(field.tag_name().name(), value);
                        }
                    }
                }
                continue;
            }
            ensure!(
                !n.children().any(|c| c.is_element()
                    || (c.is_text() && !c.text().unwrap_or_default().trim().is_empty())),
                "meta must be empty"
            );
            let content = n.attribute("content").context("meta requires content")?;
            if let Some(header) = n.attribute("http-equiv") {
                if head && header.trim().eq_ignore_ascii_case("refresh") {
                    ensure!(refresh.is_none(), "duplicate Refresh meta");
                    refresh = Some(
                        content
                            .trim()
                            .parse::<u32>()
                            .context("invalid Refresh seconds")?,
                    );
                }
            } else {
                let name = n
                    .attribute("name")
                    .filter(|s| !s.trim().is_empty())
                    .context("meta requires name")?;
                if document {
                    info.record(name, content);
                }
            }
        }
        for key in ["title", "author", "abstract"] {
            if let Some(value) = root.attribute(key) {
                info.record(key, value);
            }
        }
        info.record("title", &dc.title);
        info.record("creator", &dc.creator);
        info.record("description", &dc.description);
        Ok((info, refresh))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roxmltree::Document;

    #[test]
    fn document_properties_take_precedence_and_locals_stay_local() {
        let doc = Document::parse(
            r#"<smil title="Fallback" author="Staff">
        <head><meta name="Title" content="  Soup &amp; Salad  "/>
        <meta name="DC.Title" content="Second"/>
        <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
            <dc:title>Ignored</dc:title><dc:description>Today's specials</dc:description>
            <meta http-equiv="Refresh" content="1"/>
        </metadata>
        <meta http-equiv="Refresh" content="45"/></head>
        <body><meta name="title" content="Body"/>
        <img src="menu"><meta name="creator" content="Local"/>
        <meta http-equiv="Refresh" content="3"/></img></body></smil>"#,
        )
        .unwrap();
        let (info, refresh) = Info::read(doc.root_element()).unwrap();
        assert_eq!(info.summary(), "Soup & Salad · Staff\nToday's specials");
        assert_eq!(info.window_title(), "Soup & Salad — RSMIL");
        assert_eq!(refresh, Some(45));
    }

    #[test]
    fn dublin_core_literals_and_safe_single_line_labels() {
        let doc=Document::parse(r#"<smil><head><metadata>
        <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:dc="http://purl.org/dc/terms/">
            <rdf:Description><dc:title>Lunch&#10;  menu&#x202e;</dc:title><dc:creator>Kitchen</dc:creator></rdf:Description>
        </rdf:RDF></metadata></head><body/></smil>"#).unwrap();
        let (info, _) = Info::read(doc.root_element()).unwrap();
        assert_eq!(info.byline(), "Lunch menu · Kitchen");
        assert_eq!(clean(&"🍋".repeat(1000)).chars().count(), 512);
        assert_eq!(Info::default().window_title(), "RSMIL Presentation");
    }

    #[test]
    fn invalid_meta_and_duplicate_refresh_are_rejected() {
        for meta in [
            r#"<meta content="x"/>"#,
            r#"<meta name="title"/>"#,
            r#"<meta name="title" content="x"><img/></meta>"#,
            r#"<meta http-equiv="refresh" content="2"/><meta http-equiv="REFRESH" content="3"/>"#,
        ] {
            let xml = format!("<smil><head>{meta}</head><body/></smil>");
            let doc = Document::parse(&xml).unwrap();
            assert!(Info::read(doc.root_element()).is_err(), "{meta}");
        }
    }
}
