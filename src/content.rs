//! Evaluate content choices once per presentation, before timing and lookahead.
use anyhow::{Context, Result, ensure};
use roxmltree::Node;
use std::{collections::HashMap, env, sync::OnceLock};

pub static SCREEN: OnceLock<[u32; 2]> = OnceLock::new();

pub struct Tests {
    languages: Vec<String>,
    screen: Option<[u32; 2]>,
    bitrate: Option<u64>,
    custom: HashMap<String, bool>,
}

pub fn test_attribute(name: &str) -> bool {
    matches!(
        name,
        "systemLanguage"
            | "system-language"
            | "systemBitrate"
            | "system-bitrate"
            | "systemScreenDepth"
            | "system-screen-depth"
            | "systemScreenSize"
            | "system-screen-size"
            | "systemComponent"
            | "systemCaptions"
            | "system-captions"
            | "systemAudioDesc"
            | "systemCPU"
            | "systemOperatingSystem"
            | "systemOverdubOrSubtitle"
            | "systemBaseProfile"
            | "systemVersion"
            | "systemRequired"
            | "system-required"
            | "customTest"
    )
}

fn screen_size(value: &str) -> Option<[u32; 2]> {
    let (h, w) = value.split_once(['X', 'x'])?;
    let width = w.trim().parse().ok()?;
    let height = h.trim().parse().ok()?;
    (width > 0 && height > 0).then_some([width, height])
}

impl Tests {
    pub fn device() -> Self {
        let languages = match env::var("RSMIL_LANGUAGES") {
            Ok(values) => values
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .collect(),
            Err(_) => sys_locale::get_locales()
                .map(|s| s.to_ascii_lowercase())
                .collect(),
        };
        Self {
            languages,
            screen: env::var("RSMIL_SCREEN_SIZE")
                .ok()
                .and_then(|v| screen_size(&v))
                .or_else(|| SCREEN.get().copied()),
            bitrate: env::var("RSMIL_BITRATE").ok().and_then(|s| s.parse().ok()),
            custom: HashMap::new(),
        }
    }

    pub fn declare(&mut self, node: Node) -> Result<()> {
        for test in node.children().filter(crate::metadata::element) {
            ensure!(
                test.tag_name().name() == "customTest"
                    && test.tag_name().namespace() == node.tag_name().namespace(),
                "expected customTest"
            );
            let id = test
                .attribute("id")
                .or_else(|| test.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
                .context("customTest requires an identifier")?;
            let enabled = test
                .attribute("defaultState")
                .unwrap_or("false")
                .to_ascii_lowercase()
                .parse::<bool>()?;
            ensure!(
                self.custom.insert(id.to_owned(), enabled).is_none(),
                "duplicate custom test {id}"
            );
        }
        Ok(())
    }

    fn language_rank(&self, value: &str) -> Option<usize> {
        value
            .split(',')
            .filter_map(|tag| {
                let tag = tag.trim().to_ascii_lowercase();
                if tag.is_empty() {
                    return None;
                }
                self.languages.iter().position(|lang| {
                    lang == &tag
                        || lang
                            .strip_prefix(&tag)
                            .is_some_and(|suffix| suffix.starts_with('-'))
                })
            })
            .min()
    }

    fn matches(&self, key: &str, value: &str) -> bool {
        match key {
            "systemLanguage" | "system-language" => self.language_rank(value).is_some(),
            "systemBitrate" | "system-bitrate" => value
                .parse::<u64>()
                .is_ok_and(|required| required > 0 && self.bitrate.is_some_and(|n| n >= required)),
            "systemScreenSize" | "system-screen-size" => self
                .screen
                .zip(screen_size(value))
                .is_some_and(|([w, h], [rw, rh])| w >= rw && h >= rh),
            "systemScreenDepth" | "system-screen-depth" => {
                value.parse::<u32>().is_ok_and(|n| (1..=24).contains(&n))
            }
            "systemCPU" => {
                value
                    == env::var("RSMIL_CPU")
                        .as_deref()
                        .unwrap_or(env::consts::ARCH)
            }
            "systemOperatingSystem" => {
                value == env::var("RSMIL_OS").as_deref().unwrap_or(env::consts::OS)
            }
            "systemCaptions" | "system-captions" => {
                value == env::var("RSMIL_CAPTIONS").as_deref().unwrap_or("off")
            }
            "systemAudioDesc" => value == env::var("RSMIL_AUDIO_DESC").as_deref().unwrap_or("off"),
            "systemOverdubOrSubtitle" => {
                value == env::var("RSMIL_AUDIO_MODE").as_deref().unwrap_or("overdub")
            }
            "systemComponent" => {
                !value.is_empty()
                    && value.split_whitespace().all(|uri| {
                        uri.strip_prefix("urn:gstreamer:element:")
                            .is_some_and(|name| {
                                gstreamer::init().is_ok()
                                    && gstreamer::ElementFactory::find(name).is_some()
                            })
                    })
            }
            "customTest" => value
                .split('+')
                .all(|key| self.custom.get(key.trim()) == Some(&true)),
            // No complete W3C profile, language version or extension namespace is claimed.
            _ => false,
        }
    }

    pub fn function(&self, name: &str, argument: Option<&str>) -> Option<oxml::xpath::Value> {
        use oxml::xpath::Value::{Boolean, Number, String};
        let [w, h] = self.screen.unwrap_or_default();
        Some(match (name, argument) {
            ("smil-audioDesc", None) => Boolean(self.matches("systemAudioDesc", "on")),
            ("smil-captions", None) => Boolean(self.matches("systemCaptions", "on")),
            ("smil-bitrate", None) => Number(self.bitrate.unwrap_or(0) as f64),
            ("smil-screenDepth", None) => Number(24.),
            ("smil-screenWidth", None) => Number(w as f64),
            ("smil-screenHeight", None) => Number(h as f64),
            ("smil-language" | "smil-systemLanguage", Some(tag)) => Number(
                self.language_rank(tag)
                    .map_or(0, |rank| self.languages.len() - rank) as f64,
            ),
            ("smil-customTest", Some(id)) => Boolean(self.custom.get(id) == Some(&true)),
            ("smil-component", Some(uri)) => Boolean(self.matches("systemComponent", uri)),
            ("smil-required", Some(uri)) => Boolean(self.matches("systemRequired", uri)),
            ("smil-CPU", None) => {
                String(env::var("RSMIL_CPU").unwrap_or_else(|_| env::consts::ARCH.into()))
            }
            ("smil-operatingSystem", None) => {
                String(env::var("RSMIL_OS").unwrap_or_else(|_| env::consts::OS.into()))
            }
            ("smil-overdubOrSubtitle", None) => {
                String(env::var("RSMIL_AUDIO_MODE").unwrap_or_else(|_| "overdub".into()))
            }
            _ => return None,
        })
    }

    pub fn accepts(&self, node: Node) -> bool {
        node.attributes()
            .filter(|a| a.namespace().is_none() && test_attribute(a.name()))
            .all(|a| self.matches(a.name(), a.value().trim()))
    }

    fn basic_layout(node: Node) -> bool {
        node.attribute("type").is_none_or(|mime| {
            mime.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("text/smil-basic-layout")
        })
    }

    pub fn layout<'a, 'i>(&self, node: Node<'a, 'i>) -> Result<Option<Node<'a, 'i>>> {
        if !self.accepts(node) {
            return Ok(None);
        }
        if node.has_tag_name("layout") {
            return Ok(Self::basic_layout(node).then_some(node));
        }
        self.choice(node, true)
    }

    fn choice<'a, 'i>(&self, switch: Node<'a, 'i>, layouts: bool) -> Result<Option<Node<'a, 'i>>> {
        crate::playlist::attributes(switch, &["allowReorder"])?;
        let order = switch.attribute("allowReorder").unwrap_or("no").trim();
        ensure!(matches!(order, "yes" | "no"), "invalid allowReorder");
        let mut best = None;
        let mut rank = usize::MAX;
        for child in switch.children().filter(crate::metadata::element) {
            if layouts {
                ensure!(
                    child.has_tag_name("layout")
                        && child.tag_name().namespace() == switch.tag_name().namespace(),
                    "head switch requires layout alternatives"
                );
                if !Self::basic_layout(child) {
                    continue;
                }
            }
            if !self.accepts(child) {
                continue;
            }
            if order == "no" {
                return Ok(Some(child));
            }
            // Preserve author order for ties, with an untagged fallback last.
            let priority = child
                .attribute("systemLanguage")
                .or_else(|| child.attribute("system-language"))
                .and_then(|tags| self.language_rank(tags))
                .unwrap_or(usize::MAX);
            if best.is_none() || priority < rank {
                best = Some(child);
                rank = priority;
                if rank == 0 {
                    break;
                }
            }
        }
        Ok(best)
    }

    pub fn alternatives<'a, 'i>(&self, switch: Node<'a, 'i>) -> Result<Vec<Node<'a, 'i>>> {
        let order = switch.attribute("allowReorder").unwrap_or("no").trim();
        ensure!(matches!(order, "yes" | "no"), "invalid allowReorder");
        let mut choices: Vec<_> = switch
            .children()
            .filter(crate::metadata::element)
            .filter(|n| self.accepts(*n))
            .collect();
        if order == "yes" {
            choices.sort_by_key(|n| {
                n.attribute("systemLanguage")
                    .or_else(|| n.attribute("system-language"))
                    .and_then(|tags| self.language_rank(tags))
                    .unwrap_or(usize::MAX)
            });
        }
        Ok(choices)
    }

    pub fn children<'a, 'input>(&self, parent: Node<'a, 'input>) -> Result<Vec<Node<'a, 'input>>> {
        let mut nodes = Vec::new();
        for mut node in parent.children().filter(crate::metadata::element) {
            if !self.accepts(node) {
                continue;
            }
            while node.tag_name().name() == "switch"
                && node.tag_name().namespace() == parent.tag_name().namespace()
            {
                if dynamic_switch(node) {
                    nodes.push(node);
                    break;
                }
                let Some(choice) = self.choice(node, false)? else {
                    break;
                };
                node = choice;
            }
            if node.has_tag_name("a")
                && node.tag_name().namespace() == parent.tag_name().namespace()
            {
                // A link is transparent to seq, par, excl and sibling syncbases.
                // Check ancestry before descending, even across timing containers.
                if conditional_link(node) {
                    nodes.push(node);
                } else {
                    crate::area::validate_link(node)?;
                    nodes.extend(self.children(node)?);
                }
            } else if node.tag_name().name() != "switch" {
                nodes.push(node);
            }
        }
        Ok(nodes)
    }
}

pub(crate) fn timing_parent<'a, 'i>(link: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    link.ancestors()
        .skip(1)
        .find(|a| !a.has_tag_name("switch") || dynamic_switch(*a))
}

pub(crate) fn conditional_link(link: Node) -> bool {
    link.has_attribute("expr")
        || timing_parent(link).is_some_and(|parent| parent.has_tag_name("switch"))
}

fn dynamic_switch(node: Node) -> bool {
    node.has_attribute("expr") || node.children().any(|c| c.has_attribute("expr"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_ranges_and_display_thresholds() {
        let device = Tests {
            languages: vec!["en-us".to_owned(), "fr-ca".to_owned()],
            screen: Some([1920, 1080]),
            bitrate: Some(4_000_000),
            custom: HashMap::new(),
        };
        assert!(device.matches("systemLanguage", "de, FR"));
        assert!(!device.matches("systemLanguage", "en-GB"));
        assert!(!device.matches("systemLanguage", "e"));
        assert!(device.matches("systemScreenSize", "1080X1920"));
        assert!(!device.matches("systemScreenSize", "1920X1080"));
        assert!(device.matches("systemBitrate", "4000000"));
        assert!(!device.matches("systemBitrate", "4000001"));
    }

    #[test]
    fn language_preference_requires_opt_in_and_preserves_ties() {
        let mut device = Tests::device();
        device.languages = vec!["fr-ca".into(), "en-us".into()];
        for (order, expected) in [
            ("", "first"),
            ("allowReorder='no'", "first"),
            ("allowReorder='yes'", "best"),
        ] {
            let xml = format!(
                r#"<body><switch {order}>
              <img systemLanguage="en" id="first"/>
              <img systemLanguage="fr" systemScreenDepth="48" id="ineligible"/>
              <img system-language="de, FR" id="best"/>
              <img systemLanguage="fr-CA" id="tied"/>
              <img id="fallback"/>
            </switch></body>"#
            );
            let document = roxmltree::Document::parse(&xml).unwrap();
            let selected = |tests: &Tests| {
                tests.children(document.root_element()).unwrap()[0]
                    .attribute("id")
                    .unwrap()
            };
            assert_eq!(selected(&device), expected);
            let mut other = Tests::device();
            other.languages = vec!["es".into()];
            assert_eq!(selected(&other), "fallback");
        }
    }
}
