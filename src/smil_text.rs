//! Inline SMIL text is laid out directly in the presentation viewport.
//! Store each timed fragment once, even for long running caption tracks.
use crate::{
    layout::parse_color,
    timing::{Tick, clock},
};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{self, Align, Color32, FontId, Painter, Rect, TextFormat, text::LayoutJob};
use roxmltree::Node;
use std::{collections::HashMap, time::Duration};

#[derive(Default)]
pub struct Styles<'a, 'input>(HashMap<String, Node<'a, 'input>>);

#[derive(Clone, Copy)]
struct Style {
    size: f32,
    fg: Color32,
    bg: Color32,
    italic: bool,
    mono: bool,
    preserve: bool,
    align: Align,
    place: Align,
    wrap: bool,
    replace: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            size: 20.,
            fg: Color32::WHITE,
            bg: Color32::TRANSPARENT,
            italic: false,
            mono: false,
            preserve: false,
            align: Align::LEFT,
            place: Align::TOP,
            wrap: true,
            replace: false,
        }
    }
}

fn align(s: &str) -> Result<Align> {
    Ok(match s {
        "start" | "left" => Align::Min,
        "center" => Align::Center,
        "end" | "right" => Align::Max,
        _ => bail!("unsupported text alignment {s}"),
    })
}

impl<'a, 'input> Styles<'a, 'input> {
    pub fn read(&mut self, root: Node<'a, 'input>) -> Result<()> {
        for n in root.children().filter(Node::is_element) {
            ensure!(
                n.tag_name().name() == "textStyle"
                    && n.tag_name().namespace() == root.tag_name().namespace(),
                "expected a textStyle"
            );
            let id = n
                .attribute("id")
                .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
                .context("missing text style identifier")?;
            ensure!(
                self.0.insert(id.to_owned(), n).is_none(),
                "duplicate text style {id}"
            );
        }
        Ok(())
    }

    fn resolve(&self, n: Node, mut style: Style, depth: usize) -> Result<Style> {
        ensure!(depth < 32, "cyclic or excessively nested text styles");
        if let Some(id) = n.attribute("textStyle") {
            let reference = self
                .0
                .get(id)
                .with_context(|| format!("unknown text style {id}"))?;
            style = self.resolve(*reference, style, depth + 1)?;
        }
        for a in n.attributes() {
            let v = a.value();
            if v == "inherit" {
                continue;
            }
            match a.name() {
                "textColor" => style.fg = parse_color(v)?.unwrap_or(Color32::TRANSPARENT),
                "textBackgroundColor" => style.bg = parse_color(v)?.unwrap_or(Color32::TRANSPARENT),
                "textFontSize" => {
                    style.size = if let Some(percent) = v.strip_suffix('%') {
                        style.size * percent.parse::<f32>()? / 100.
                    } else {
                        v.trim_end_matches("px").parse()?
                    };
                    ensure!(
                        style.size > 0. && style.size <= 4096.,
                        "invalid text font size"
                    );
                }
                "textFontFamily" => style.mono = v == "monospace",
                "textFontStyle" => style.italic = matches!(v, "italic" | "oblique"),
                "textAlign" => style.align = align(v)?,
                "textPlace" => style.place = align(v)?,
                "textWrapOption" => style.wrap = v != "noWrap",
                "textMode" => {
                    style.replace = match v {
                        "append" => false,
                        "replace" => true,
                        _ => bail!("unsupported text mode {v}"),
                    }
                }
                "space" if a.namespace() == Some("http://www.w3.org/XML/1998/namespace") => {
                    style.preserve = v == "preserve"
                }
                "textStyle" | "id" => {}
                _ if a.name().starts_with("text") => {
                    bail!("unsupported text attribute {}", a.name())
                }
                _ => {}
            }
        }
        Ok(style)
    }
}

struct Run {
    value: String,
    style: Style,
}
#[derive(Default)]
struct Fragment {
    at: Tick,
    first: usize,
    runs: Vec<Run>,
}

pub struct Text {
    style: Style,
    fragments: Vec<Fragment>,
    at_space: bool,
}

impl Text {
    pub fn parse(n: Node, styles: &Styles) -> Result<Self> {
        let style = styles.resolve(n, Style::default(), 0)?;
        let mut text = Self {
            style,
            fragments: vec![Fragment::default()],
            at_space: true,
        };
        text.visit(n, styles, style, 0)?;
        Ok(text)
    }

    pub fn duration(&self) -> Tick {
        self.fragments.last().unwrap().at
    }

    fn visit(&mut self, n: Node, styles: &Styles, style: Style, depth: usize) -> Result<()> {
        ensure!(depth < 64, "text nesting exceeds 64 levels");
        for child in n.children() {
            if child.is_text() {
                let value = child.text().unwrap_or_default();
                self.push(value, style);
                continue;
            }
            if !child.is_element() {
                continue;
            }
            ensure!(
                child.tag_name().namespace() == n.tag_name().namespace(),
                "unexpected text namespace"
            );
            match child.tag_name().name() {
                "br" => self.push(
                    "\n",
                    Style {
                        preserve: true,
                        ..style
                    },
                ),
                "tev" | "clear" => {
                    let previous = self.fragments.last().unwrap();
                    let at = if let Some(begin) = child.attribute("begin") {
                        clock(begin)?
                    } else {
                        previous
                            .at
                            .saturating_add(clock(child.attribute("next").unwrap_or("0s"))?)
                    };
                    let first = if style.replace || child.tag_name().name() == "clear" {
                        self.at_space = true;
                        self.fragments.len()
                    } else {
                        previous.first
                    };
                    self.fragments.push(Fragment {
                        at: at.max(previous.at),
                        first,
                        runs: Vec::new(),
                    });
                }
                "span" | "p" | "div" => {
                    let block = child.tag_name().name() != "span";
                    if block {
                        self.break_line(style);
                    }
                    self.visit(child, styles, styles.resolve(child, style, 0)?, depth + 1)?;
                    if block {
                        self.break_line(style);
                    }
                }
                name => bail!("unsupported smilText child {name}"),
            }
        }
        Ok(())
    }

    fn break_line(&mut self, style: Style) {
        if let Some(last) = self.fragments.last().unwrap().runs.last()
            && !last.value.ends_with('\n')
        {
            self.push(
                "\n",
                Style {
                    preserve: true,
                    ..style
                },
            );
        }
    }

    fn push(&mut self, value: &str, style: Style) {
        let fragment = self.fragments.last_mut().unwrap();

        let mut text = String::new();
        if style.preserve {
            text.push_str(value);
        } else {
            let mut space = self.at_space;
            for c in value.chars() {
                if matches!(c, ' ' | '\t' | '\n' | '\r') {
                    if !space {
                        text.push(' ');
                    }
                    space = true;
                } else {
                    text.push(c);
                    space = false;
                }
            }
        }
        if !text.is_empty() {
            self.at_space = text.ends_with(char::is_whitespace);
            fragment.runs.push(Run { value: text, style });
        }
    }

    fn job(&self, elapsed: Tick, width: f32, scale: f32) -> (LayoutJob, Option<Tick>) {
        let end = self.fragments.partition_point(|f| f.at <= elapsed.max(0));
        let first = self.fragments[end - 1].first;
        let mut job = LayoutJob {
            halign: self.style.align,
            ..Default::default()
        };
        if self.style.wrap {
            job.wrap.max_width = width;
        }
        for run in self.fragments[first..end].iter().flat_map(|f| &f.runs) {
            let style = run.style;
            let size = (style.size * scale).clamp(1., 512.);
            let font_id = if style.mono {
                FontId::monospace(size)
            } else {
                FontId::proportional(size)
            };
            job.append(
                &run.value,
                0.,
                TextFormat {
                    font_id,
                    color: style.fg,
                    background: style.bg,
                    italics: style.italic,
                    ..Default::default()
                },
            );
        }
        (job, self.fragments.get(end).map(|f| f.at - elapsed))
    }

    pub fn paint(&self, painter: &Painter, bounds: Rect, scale: f32, elapsed: Tick) {
        let (job, wake) = self.job(elapsed, bounds.width(), scale);
        if let Some(ms) = wake {
            painter
                .ctx()
                .request_repaint_after(Duration::from_millis(ms as u64));
        }
        let galley = painter.layout_job(job);
        let x = bounds.left() + self.style.align.to_factor() * bounds.width();
        let y = bounds.top() + self.style.place.to_factor() * (bounds.height() - galley.size().y);
        painter.galley(egui::pos2(x, y), galley, self.style.fg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roxmltree::Document;

    #[test]
    fn timed_fragments_append_replace_and_inherit_styles() {
        let xml = r#"<body>
          <textStyling><textStyle xml:id="base" textFontSize="32px" textColor="yellow"/>
            <textStyle id="large" textStyle="base" textFontSize="150%"/></textStyling>
          <smilText textStyle="large">Open<tev next="1s"/> now<clear begin="3s" next="9s"/><span textColor="red">Closed</span><br/>See you<tev next="500ms"/> tomorrow</smilText>
        </body>"#;
        let doc = Document::parse(xml).unwrap();
        let root = doc.root_element();
        let mut styles = Styles::default();
        styles.read(root.first_element_child().unwrap()).unwrap();
        let text = Text::parse(root.last_element_child().unwrap(), &styles).unwrap();
        let at = |t| text.job(t, 640., 0.5);
        assert_eq!(text.duration(), 3500);
        assert_eq!(at(0).0.text, "Open");
        assert_eq!(at(999).1, Some(1));
        assert_eq!(at(1000).0.text, "Open now");
        let (job, next) = at(3000);
        assert_eq!(job.text, "Closed\nSee you");
        assert_eq!(job.sections[0].format.color, Color32::RED);
        assert_eq!(job.sections[0].format.font_id.size, 24.);
        assert_eq!(job.sections[1].format.color, Color32::YELLOW);
        assert_eq!(next, Some(500));
        assert_eq!(at(3500).0.text, "Closed\nSee you tomorrow");
        assert_eq!(at(3500).1, None);
    }

    #[test]
    fn replacement_mode_and_preserved_whitespace() {
        let doc=Document::parse(r#"<smilText textMode="replace">one<tev next="1s"/><span xml:space="preserve">  two  </span></smilText>"#).unwrap();
        let text = Text::parse(doc.root_element(), &Styles::default()).unwrap();
        assert_eq!(text.job(1000, 300., 1.).0.text, "  two  ");
    }
}
