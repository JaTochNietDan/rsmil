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

    fn matches(&self, key: &str, value: &str) -> bool {
        match key {
            "systemLanguage" | "system-language" => value.split(',').any(|tag| {
                let tag = tag.trim().to_ascii_lowercase();
                !tag.is_empty()
                    && self.languages.iter().any(|lang| {
                        lang == &tag
                            || lang
                                .strip_prefix(&tag)
                                .is_some_and(|suffix| suffix.starts_with('-'))
                    })
            }),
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

    pub fn accepts(&self, node: Node) -> bool {
        node.attributes()
            .filter(|a| a.namespace().is_none() && test_attribute(a.name()))
            .all(|a| self.matches(a.name(), a.value().trim()))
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
                crate::playlist::attributes(node, &["allowReorder"])?;
                let Some(choice) = node
                    .children()
                    .filter(crate::metadata::element)
                    .find(|n| self.accepts(*n))
                else {
                    break;
                };
                node = choice;
            }
            if node.has_tag_name("a")
                && node.tag_name().namespace() == parent.tag_name().namespace()
            {
                // A link is transparent to seq, par, excl and sibling syncbases.
                // Check ancestry before descending, even across timing containers.
                crate::area::validate_link(node)?;
                nodes.extend(self.children(node)?);
            } else if node.tag_name().name() != "switch" {
                nodes.push(node);
            }
        }
        Ok(nodes)
    }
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
}
