//! Inline and external SMIL text is laid out directly in the presentation viewport.
//! Store each timed fragment once, even for long running caption tracks.
mod bidi;
use crate::{
    layout::parse_color,
    timing::{Tick, clock},
};
use anyhow::{Context, Result, bail, ensure};
pub(crate) use bidi::Cache;
use eframe::egui::{self, Align, Color32, FontId, Painter, Rect, TextFormat, text::LayoutJob};
use roxmltree::Node;
use std::{collections::HashMap, time::Duration};

#[derive(Default)]
pub struct Styles<'a, 'input> {
    named: HashMap<String, Node<'a, 'input>>,
    regions: HashMap<String, Node<'a, 'input>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Append,
    Replace,
    Crawl,
    Scroll,
    Jump,
}

impl Mode {
    fn moving(self) -> bool {
        matches!(self, Self::Crawl | Self::Scroll)
    }
}

#[derive(Clone, Copy, Default)]
struct Conceal {
    initial: bool,
    trailing: bool,
}

struct Travel {
    start: f32,
    distance: f32,
}

impl Travel {
    fn new(view: f32, size: f32, align: Align, conceal: Conceal) -> Self {
        let start = if conceal.initial {
            view
        } else {
            (view - size) * align.to_factor()
        };
        let end = if conceal.trailing {
            -size
        } else {
            (view - size).min(0.)
        };
        Self {
            start,
            distance: (start - end).max(0.),
        }
    }
    fn position(
        &self,
        elapsed: Tick,
        duration: Tick,
        rate: Option<u32>,
        scale: f32,
    ) -> (f32, bool) {
        let displacement = match rate {
            Some(px) => px as f32 * scale * (elapsed.max(0) as f32 / 1000.),
            None => self.distance * (elapsed.max(0) as f32 / duration.max(1) as f32),
        };
        (
            self.start - displacement.min(self.distance),
            displacement < self.distance && rate != Some(0),
        )
    }
}

// Lay text out in reading order. The first coordinate follows the line,
// the second follows successive lines (columns for vertical writing).
#[derive(Clone, Copy, PartialEq)]
enum Writing {
    LrTb,
    RlTb,
    TbLr,
    TbRl,
}

impl Writing {
    fn vertical(self) -> bool {
        matches!(self, Self::TbLr | Self::TbRl)
    }

    fn axes(self, size: egui::Vec2) -> egui::Vec2 {
        if self.vertical() {
            egui::vec2(size.y, size.x)
        } else {
            size
        }
    }

    fn column(self, extent: f32, offset: f32, thickness: f32) -> f32 {
        if self == Self::TbRl {
            extent - offset - thickness
        } else {
            offset
        }
    }
}

#[derive(Clone, Copy)]
struct Style {
    size: f32,
    fg: Color32,
    bg: Color32,
    italic: bool,
    family: cosmic_text::Family<'static>,
    bold: bool,
    preserve: bool,
    writing: Writing,
    relative: bool,
    direction: Option<char>,
    align: Align,
    place: Align,
    wrap: bool,
    mode: Mode,
    conceal: Conceal,
    rate: Option<u32>,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            size: 20.,
            fg: Color32::WHITE,
            bg: Color32::TRANSPARENT,
            italic: false,
            family: cosmic_text::Family::SansSerif,
            bold: false,
            preserve: false,
            writing: Writing::LrTb,
            relative: true,
            direction: None,
            align: Align::LEFT,
            place: Align::TOP,
            wrap: true,
            mode: Mode::Append,
            conceal: Conceal::default(),
            rate: None,
        }
    }
}

impl Style {
    fn alignment(self, logical: bool) -> Align {
        if self.writing == Writing::RlTb && self.relative != logical {
            match self.align {
                Align::Min => Align::Max,
                Align::Max => Align::Min,
                Align::Center => Align::Center,
            }
        } else {
            self.align
        }
    }
}

fn font_size(value: &str, inherited: f32) -> Result<f32> {
    const STEP: f32 = 1.2;
    let absolute = |i: i32| Style::default().size * STEP.powi(i);
    let value = value.trim();
    let size = match value {
        "xx-small" => absolute(-3),
        "x-small" => absolute(-2),
        "small" => absolute(-1),
        "medium" => absolute(0),
        "large" => absolute(1),
        "x-large" => absolute(2),
        "xx-large" => absolute(3),
        "larger" => (inherited * STEP).clamp(absolute(-3), absolute(3)),
        "smaller" => (inherited / STEP).clamp(absolute(-3), absolute(3)),
        _ => {
            let units = [
                ("%", inherited / 100.),
                ("em", inherited),
                ("px", 1.),
                ("pt", 96. / 72.),
                ("pc", 16.),
                ("in", 96.),
                ("cm", 96. / 2.54),
                ("mm", 96. / 25.4),
            ];
            let (number, unit) = units
                .into_iter()
                .find_map(|(suffix, factor)| value.strip_suffix(suffix).map(|n| (n, factor)))
                .unwrap_or((value, 1.));
            number.parse::<f32>()? * unit
        }
    };
    ensure!(size > 0. && size <= 4096., "invalid text font size");
    Ok(size)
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
    pub fn regions(&mut self, layout: Node<'a, 'input>) {
        for n in crate::metadata::elements(layout).filter(|n| n.has_tag_name("region")) {
            for key in [
                n.attribute("id"),
                n.attribute(("http://www.w3.org/XML/1998/namespace", "id")),
                n.attribute("regionName"),
            ]
            .into_iter()
            .flatten()
            {
                self.regions.insert(key.into(), n);
            }
        }
    }

    pub fn read(&mut self, root: Node<'a, 'input>) -> Result<()> {
        for n in root.children().filter(crate::metadata::element) {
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
                self.named.insert(id.to_owned(), n).is_none(),
                "duplicate text style {id}"
            );
        }
        Ok(())
    }

    fn resolve(&self, n: Node, mut style: Style, depth: usize) -> Result<Style> {
        ensure!(depth < 32, "cyclic or excessively nested text styles");
        if let Some(id) = n.attribute("textStyle") {
            let reference = self
                .named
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
                "textFontSize" => style.size = font_size(v, style.size)?,
                "textFontFamily" => style.family = bidi::family(v),
                "textFontWeight" => {
                    style.bold = match v {
                        "bold" => true,
                        "normal" => false,
                        _ => bail!("invalid textFontWeight {v}"),
                    }
                }
                "textFontStyle" => {
                    style.italic = match v {
                        "italic" | "oblique" => true,
                        "normal" | "reverseOblique" => false,
                        _ => bail!("invalid textFontStyle {v}"),
                    }
                }
                "textAlign" => {
                    style.align = align(v)?;
                    style.relative = matches!(v, "start" | "end");
                }
                "textPlace" => style.place = align(v)?,
                "textWrapOption" => style.wrap = v != "noWrap",
                "textMode" => {
                    style.mode = match v {
                        "append" => Mode::Append,
                        "replace" => Mode::Replace,
                        "crawl" => Mode::Crawl,
                        "scroll" => Mode::Scroll,
                        "jump" => Mode::Jump,
                        _ => bail!("unsupported text mode {v}"),
                    }
                }
                "textWritingMode" => {
                    style.writing = match v {
                        "rl-tb" | "rl" => Writing::RlTb,
                        "lr-tb" | "lr" => Writing::LrTb,
                        "tb-lr" => Writing::TbLr,
                        "tb-rl" => Writing::TbRl,
                        _ => bail!("unsupported textWritingMode {v}"),
                    }
                }
                "textDirection" => {
                    style.direction = Some(match v {
                        "rtl" => '\u{202b}',
                        "ltr" => '\u{202a}',
                        "rtlo" => '\u{202e}',
                        "ltro" => '\u{202d}',
                        _ => bail!("invalid textDirection {v}"),
                    })
                }
                "textRate" => {
                    style.rate = if v == "auto" {
                        None
                    } else {
                        Some(
                            v.strip_suffix("px")
                                .unwrap_or(v)
                                .parse()
                                .context("invalid textRate")?,
                        )
                    }
                }
                "textConceal" => {
                    ensure!(
                        matches!(v, "none" | "initial" | "final" | "both"),
                        "invalid textConceal {v}"
                    );
                    style.conceal = Conceal {
                        initial: matches!(v, "initial" | "both"),
                        trailing: matches!(v, "final" | "both"),
                    };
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
    shaped: bool,
    at_space: bool,
    duration: Tick,
}

fn extension(src: &url::Url) -> String {
    src.path()
        .rsplit_once('.')
        .map_or_else(String::new, |(_, ext)| ext.to_ascii_lowercase())
}

pub fn text_path(src: &url::Url) -> bool {
    matches!(extension(src).as_str(), "txt" | "smiltext" | "st")
}

#[derive(Clone)]
pub struct External {
    style: Style,
    timed: bool,
    duration: Option<Tick>,
}

impl External {
    pub fn for_url(&self, src: &url::Url) -> Self {
        Self {
            timed: matches!(extension(src).as_str(), "smil" | "smiltext" | "st"),
            ..self.clone()
        }
    }

    pub fn new(n: Node, styles: &Styles, duration: Option<Tick>, src: &url::Url) -> Result<Self> {
        let mime = n
            .attribute("type")
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap()
            .trim()
            .to_ascii_lowercase();
        let timed = match mime.as_str() {
            "text/plain" => false,
            "application/smil+xml" | "application/smiltext+xml" | "text/smil" => true,
            _ => {
                n.has_tag_name("textstream")
                    || matches!(extension(src).as_str(), "smil" | "smiltext" | "st")
            }
        };
        Ok(Self {
            style: Text::style(n, styles)?,
            timed,
            duration,
        })
    }

    pub fn decode(&self, data: &str, view: egui::Vec2) -> Result<(Text, Tick)> {
        let data = data.strip_prefix('\u{feff}').unwrap_or(data);
        let (mut text, intrinsic) = if self.timed {
            let doc = roxmltree::Document::parse_with_options(
                data,
                roxmltree::ParsingOptions {
                    nodes_limit: 16_384,
                    ..Default::default()
                },
            )?;
            let root = doc.root_element();
            ensure!(
                root.tag_name().name() == "smilText"
                    && matches!(
                        root.tag_name().namespace(),
                        None | Some("http://www.w3.org/ns/SMIL" | "http://www.w3.org/ns/smil")
                    ),
                "expected standalone smilText"
            );
            let styles = Styles::default();
            let style = styles.resolve(root, self.style, 0)?;
            let mut text = Text::empty(style);
            text.visit(root, &styles, style, 0)?;
            let intrinsic = match root.attribute("dur") {
                Some("indefinite") => Tick::MAX,
                Some(value) => clock(value)?,
                None => 0,
            };
            (text, intrinsic)
        } else {
            let style = Style {
                preserve: true,
                ..self.style
            };
            let mut text = Text::empty(style);
            text.push(&data.replace("\r\n", "\n").replace('\r', "\n"), style);
            (text, 0)
        };
        let duration = self.duration.unwrap_or(intrinsic);
        text.duration = duration;
        text.set_duration(Some(duration), view);
        // The playlist controls the active interval. clipBegin only trims
        // the source timeline, never the host's explicitly authored dur.
        let source_end = if intrinsic == 0 && self.duration.is_some() {
            Tick::MAX
        } else {
            intrinsic
        };
        Ok((text, source_end))
    }
}

impl Text {
    fn style(n: Node, styles: &Styles) -> Result<Style> {
        let base = match n
            .attribute("region")
            .and_then(|key| styles.regions.get(key))
        {
            Some(node) => styles.resolve(*node, Style::default(), 0)?,
            None => Style::default(),
        };
        styles.resolve(n, base, 0)
    }

    fn empty(style: Style) -> Self {
        Self {
            style,
            fragments: vec![Fragment::default()],
            shaped: style.writing != Writing::LrTb,
            at_space: true,
            duration: 0,
        }
    }

    pub fn parse(n: Node, styles: &Styles) -> Result<Self> {
        let style = Self::style(n, styles)?;
        let mut text = Self::empty(style);
        text.visit(n, styles, style, 0)?;
        text.duration = text.fragments.last().unwrap().at;
        Ok(text)
    }

    pub fn duration(&self) -> Tick {
        self.duration
    }

    fn travel(&self, view: egui::Vec2, size: egui::Vec2) -> Travel {
        if self.style.mode == Mode::Crawl {
            Travel::new(
                view.x,
                size.x,
                self.style.alignment(true),
                self.style.conceal,
            )
        } else {
            Travel::new(view.y, size.y, self.style.place, self.style.conceal)
        }
    }

    pub fn set_duration(&mut self, dur: Option<Tick>, view: egui::Vec2) {
        if self.style.mode == Mode::Jump {
            self.duration = dur.unwrap_or(self.duration);
        }
        if !self.style.mode.moving() {
            return;
        }
        if let Some(d) = dur {
            self.duration = d;
            if d == Tick::MAX {
                self.style.rate.get_or_insert(40);
            }
            return;
        }
        // Without a finite simple duration, measure once in canvas coordinates.
        // The scheduler and renderer then share a deadline independent of resizes.
        self.style.rate.get_or_insert(40);
        self.duration = self.motion_duration(view);
    }

    // An interpolated panel has no final extent until activation. With an
    // explicit pixel rate the renderer only needs elapsed time, so every
    // activation can share the parsed text and its timed fragments.
    pub fn defer_motion(&mut self) -> bool {
        if !self.style.mode.moving() {
            return false;
        }
        self.style.rate.get_or_insert(40);
        true
    }

    pub fn motion_duration(&self, view: egui::Vec2) -> Tick {
        let view = self.style.writing.axes(view);
        let rate = self.style.rate.unwrap_or(40);
        if rate == 0 {
            return Tick::MAX;
        }
        thread_local! {static MEASURE: egui::Context = egui::Context::default();}
        let size = if self.shaped {
            bidi::measure(self, view.x)
        } else {
            let (job, _) = self.job(Tick::MAX, view.x, 1.);
            MEASURE.with(|ctx| {
                ctx.begin_pass(Default::default());
                let size = ctx.fonts(|f| f.layout_job(job)).size();
                let _ = ctx.end_pass();
                size
            })
        };
        let ms = (self.travel(view, size).distance * 1000. / rate as f32).ceil() as Tick;
        let last = self.fragments.last().unwrap();
        last.at
            .max(self.fragments[last.first].at.saturating_add(ms))
    }

    fn visit(&mut self, n: Node, styles: &Styles, style: Style, depth: usize) -> Result<()> {
        ensure!(depth < 64, "text nesting exceeds 64 levels");
        for child in n.children() {
            if child.is_text() {
                let value = child.text().unwrap_or_default();
                self.push(value, style);
                continue;
            }
            if !crate::metadata::element(&child) {
                continue;
            }
            ensure!(
                child.tag_name().namespace() == n.tag_name().namespace(),
                "unexpected text namespace"
            );
            match child.tag_name().name() {
                "area" | "anchor" | "animate" | "animateColor" | "set" | "transitionFilter"
                | "animateMotion"
                    if depth == 0 =>
                {
                    continue;
                }
                "br" => self.push(
                    "\n",
                    Style {
                        preserve: true,
                        ..style
                    },
                ),
                "tev" | "clear" => {
                    if self.style.mode.moving() && self.style.rate.is_none() {
                        continue;
                    }
                    let previous = self.fragments.last().unwrap();
                    let at = if let Some(begin) = child.attribute("begin") {
                        clock(begin)?
                    } else {
                        previous
                            .at
                            .saturating_add(clock(child.attribute("next").unwrap_or("0s"))?)
                    };
                    let first =
                        if self.style.mode == Mode::Replace || child.tag_name().name() == "clear" {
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
        if self.style.mode == Mode::Crawl && text.contains(['\n', '\r']) {
            text = text.replace(['\n', '\r'], " ");
        }
        if !text.is_empty() {
            self.at_space = text.ends_with(char::is_whitespace);
            self.shaped |= style.bold
                || matches!(
                    style.family,
                    cosmic_text::Family::Name(_) | cosmic_text::Family::Serif
                )
                || style.writing == Writing::RlTb
                || style.direction.is_some()
                || bidi::needed(&text);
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
        if self.style.wrap && self.style.mode != Mode::Crawl {
            job.wrap.max_width = width;
        }
        for run in self.fragments[first..end].iter().flat_map(|f| &f.runs) {
            let style = run.style;
            let size = (style.size * scale).clamp(1., 512.);
            let font_id = if style.family == cosmic_text::Family::Monospace {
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

    fn styled_job(
        &self,
        elapsed: Tick,
        width: f32,
        scale: f32,
        region: crate::layout::Region,
    ) -> (LayoutJob, Option<Tick>) {
        let (mut job, wake) = self.job(elapsed, width, scale);
        for section in &mut job.sections {
            let style = &mut section.format;
            style.color = style
                .color
                .gamma_multiply(region.media_opacity.unwrap_or(1.));
            style.background = style
                .background
                .gamma_multiply(region.media_background_opacity.unwrap_or(1.));
        }
        (job, wake)
    }

    pub fn prepare(
        &self,
        painter: &Painter,
        bounds: Rect,
        scale: f32,
        clock: (Tick, bool),
        cache: &mut Cache,
        region: crate::layout::Region,
    ) -> (Rect, egui::Shape) {
        let (elapsed, running) = clock;
        let end = self.fragments.partition_point(|f| f.at <= elapsed.max(0));
        let wake = self.fragments.get(end).map(|f| f.at - elapsed);
        if running && let Some(ms) = wake {
            painter
                .ctx()
                .request_repaint_after(Duration::from_millis(ms as u64));
        }
        let writing = self.style.writing;
        let view = writing.axes(bounds.size());
        let galley = (!self.shaped)
            .then(|| painter.layout_job(self.styled_job(elapsed, view.x, scale, region).0));
        let size = match &galley {
            Some(g) => g.size(),
            None => cache.layout(self, end, view.x, scale, painter.ctx()),
        };
        let align = self.style.alignment(false).to_factor();
        let mut x = align * view.x;
        let mut y = self.style.place.to_factor() * (view.y - size.y);
        if self.style.mode.moving() {
            let origin = self.fragments[self.fragments[end - 1].first].at;
            let (position, moving) = self.travel(view, size).position(
                elapsed.saturating_sub(origin),
                self.duration,
                self.style.rate,
                scale,
            );
            if self.style.mode == Mode::Crawl {
                let position = if self.style.writing == Writing::RlTb {
                    view.x - size.x - position
                } else {
                    position
                };
                x = position + align * size.x;
            } else {
                y = position;
            }
            if running && moving {
                painter.ctx().request_repaint();
            }
        } else if self.style.mode == Mode::Jump {
            let step = self.style.rate.unwrap_or(1) as usize;
            if self.style.conceal.initial {
                y = view.y - size.y;
            }
            if step > 0 {
                let overflow = size.y + y - view.y;
                if overflow > 0. {
                    let skip = |n: usize, len: usize| {
                        n.div_ceil(step)
                            .saturating_mul(step)
                            .min(len.saturating_sub(1))
                    };
                    y -= match &galley {
                        Some(g) => g
                            .rows
                            .get(skip(
                                g.rows.partition_point(|r| r.rect.top() < overflow),
                                g.rows.len(),
                            ))
                            .map_or(size.y, |r| r.rect.top()),
                        None => {
                            let rows = cache.rows();
                            rows.get(skip(rows.partition_point(|y| *y < overflow), rows.len()))
                                .copied()
                                .unwrap_or(size.y)
                        }
                    };
                }
            }
            if self.style.conceal.trailing && elapsed >= self.duration && self.duration > 0 {
                y = -size.y;
            }
        }
        let Some(galley) = galley else {
            let offset = egui::vec2(x - align * size.x, writing.column(view.y, y, size.y));
            let rect = Rect::from_min_size(bounds.min + writing.axes(offset), writing.axes(size));
            return (rect, cache.paint(rect.min, bounds, region));
        };
        let origin = bounds.min + egui::vec2(x, y);
        let painted = galley.rect.translate(origin.to_vec2());
        (painted, egui::Shape::galley(origin, galley, self.style.fg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roxmltree::Document;

    #[test]
    fn named_sizes_and_lengths_share_the_same_canvas_scale() {
        let mut prev = 0.;
        for word in [
            "xx-small", "x-small", "small", "medium", "large", "x-large", "xx-large",
        ] {
            let size = font_size(word, 90.).unwrap();
            assert!(size > prev);
            if prev > 0. {
                assert!((size / prev - 1.2).abs() < 0.001);
            }
            prev = size;
        }
        assert_eq!(font_size("larger", prev).unwrap(), prev);
        let min = font_size("xx-small", 20.).unwrap();
        assert_eq!(font_size("smaller", min).unwrap(), min);
        for length in [
            "1in", "2.54cm", "25.4mm", "6pc", "72pt", "96px", "4em", "400%",
        ] {
            assert!(
                (font_size(length, 24.).unwrap() - 96.).abs() < 0.001,
                "{length}"
            );
        }
        for bad in ["NaN", "0px", "-1mm", "2pxpx", "4097", "xx-largeer"] {
            assert!(font_size(bad, 20.).is_err());
        }
    }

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
    fn external_plain_text_preserves_lines_and_inherits_region_style() {
        let doc=Document::parse(r#"<root><layout><region id="menu" textColor="red" textFontSize="28px"/></layout><text region="menu" textFontSize="150%"/></root>"#).unwrap();
        let root = doc.root_element();
        let mut styles = Styles::default();
        styles.regions(root.first_element_child().unwrap());
        let external = External::new(
            root.last_element_child().unwrap(),
            &styles,
            Some(5000),
            &url::Url::parse("file:///menu.txt").unwrap(),
        )
        .unwrap();
        let (text, _) = external
            .decode(
                "\u{feff}Soup  $4\r\n<salad> & tea\rLunch",
                egui::vec2(800., 450.),
            )
            .unwrap();
        let (job, wake) = text.job(0, 800., 1.);
        assert_eq!(job.text, "Soup  $4\n<salad> & tea\nLunch");
        assert_eq!(job.sections[0].format.font_id.size, 42.);
        assert_eq!(job.sections[0].format.color, Color32::RED);
        assert_eq!(wake, None);
    }

    #[test]
    fn external_timed_text_preserves_intrinsic_time_and_nested_cues() {
        let doc = Document::parse("<textstream/>").unwrap();
        let external = External::new(
            doc.root_element(),
            &Styles::default(),
            Some(8000),
            &url::Url::parse("file:///track.smil").unwrap(),
        )
        .unwrap();
        let view = egui::vec2(800., 450.);
        let (text,end)=external.decode(r#"<smilText xmlns="http://www.w3.org/ns/SMIL" version="3.0" baseProfile="smilText" dur="4s" textMode="replace">Tea<tev next="1s"/><span textColor="blue">Soda</span><clear begin="2s"/>Water</smilText>"#,view).unwrap();
        assert_eq!(end, 4000);
        assert_eq!(text.job(999, 800., 1.).0.text, "Tea");
        let (job, next) = text.job(1000, 800., 1.);
        assert_eq!(job.text, "Soda");
        assert_eq!(job.sections[0].format.color, Color32::BLUE);
        assert_eq!(next, Some(1000));
        assert_eq!(text.job(2000, 800., 1.).0.text, "Water");
        for invalid in [
            "<smil/>",
            "<smilText xmlns='urn:other'/>",
            "<smilText dur='oops'/>",
            "<smilText><script/></smilText>",
        ] {
            assert!(external.decode(invalid, view).is_err());
        }
    }

    #[test]
    fn metadata_does_not_add_text_cues_or_override_region_styles() {
        let doc=Document::parse(r#"<root><layout><region id="strip" textColor="red"/><metadata><region id="strip" textColor="blue"/></metadata></layout>
        <smilText region="strip">Tea<metadata><clear begin="9s"/>Hidden</metadata><br/><span><meta name="title" content="Hidden"/>Coffee</span></smilText></root>"#).unwrap();
        let root = doc.root_element();
        let mut styles = Styles::default();
        styles.regions(root.first_element_child().unwrap());
        let text = Text::parse(root.last_element_child().unwrap(), &styles).unwrap();
        let (job, next) = text.job(0, 300., 1.);
        assert_eq!(job.text, "Tea\nCoffee");
        assert_eq!(job.sections[0].format.color, Color32::RED);
        assert_eq!(next, None);
    }

    #[test]
    fn replacement_mode_and_preserved_whitespace() {
        let doc=Document::parse(r#"<smilText textMode="replace">one<tev next="1s"/><span xml:space="preserve">  two  </span></smilText>"#).unwrap();
        let text = Text::parse(doc.root_element(), &Styles::default()).unwrap();
        assert_eq!(text.job(1000, 300., 1.).0.text, "  two  ");
    }

    #[test]
    fn automatic_crawl_uses_all_text_and_region_defaults() {
        let doc=Document::parse(r#"<root xmlns="http://www.w3.org/ns/SMIL"><layout><region xml:id="strip" textMode="crawl" textRate="50px" textConceal="both"/></layout><smilText region="strip" textRate="auto">A<br/>B<clear begin="2s"/>C<tev next="1s"/>D</smilText></root>"#).unwrap();
        let root = doc.root_element();
        let mut styles = Styles::default();
        styles.regions(root.first_element_child().unwrap());
        let mut text = Text::parse(root.last_element_child().unwrap(), &styles).unwrap();
        let view = egui::vec2(200., 100.);
        text.set_duration(Some(4000), view);
        let (job, wake) = text.job(0, 20., 1.);
        assert_eq!(job.text, "A BCD");
        assert!(job.wrap.max_width.is_infinite());
        assert_eq!(wake, None);
        let travel = text.travel(view, egui::vec2(80., 20.));
        let at = |t| travel.position(t, text.duration(), text.style.rate, 1.);
        assert_eq!(at(0), (200., true));
        assert_eq!(at(2000), (60., true));
        assert_eq!(at(4000), (-80., false));
    }

    #[test]
    fn explicit_scroll_keeps_cues_and_scales_rate() {
        let doc=Document::parse(r#"<smilText textMode="scroll" textRate="30px" textConceal="initial">A<br/>B<tev next="1s"/>C</smilText>"#).unwrap();
        let text = Text::parse(doc.root_element(), &Styles::default()).unwrap();
        assert_eq!(text.job(0, 200., 1.).0.text, "A\nB");
        assert_eq!(text.job(1000, 200., 1.).0.text, "A\nBC");
        let travel = text.travel(egui::vec2(500., 200.), egui::vec2(80., 40.));
        assert_eq!(
            travel.position(1000, 5000, text.style.rate, 2.),
            (140., true)
        );
        assert_eq!(
            travel.position(5000, 5000, text.style.rate, 2.),
            (0., false)
        );
        assert_eq!(travel.position(5000, 5000, Some(0), 2.), (200., false));
    }

    #[test]
    fn unspecified_duration_measures_the_logical_canvas() {
        let doc = Document::parse(
            r#"<smilText textMode="crawl" textRate="100" textConceal="both">News</smilText>"#,
        )
        .unwrap();
        let mut text = Text::parse(doc.root_element(), &Styles::default()).unwrap();
        text.set_duration(None, egui::vec2(500., 100.));
        let first = text.duration();
        assert!(first > 5000);
        text.set_duration(None, egui::vec2(700., 100.));
        assert_eq!(text.duration(), first + 2000);
        text.set_duration(None, egui::vec2(300., 100.));
        assert_eq!(text.duration(), first - 2000);
    }

    #[test]
    fn reject_invalid_motion_values() {
        for attribute in [
            r#"textRate="-1""#,
            r#"textRate="3.5px""#,
            r#"textConceal="always""#,
        ] {
            let xml = format!("<smilText {attribute}/>");
            let doc = Document::parse(&xml).unwrap();
            assert!(Text::parse(doc.root_element(), &Styles::default()).is_err());
        }
    }

    #[test]
    fn jump_moves_by_whole_rendered_rows_after_a_cue() {
        let doc = Document::parse(
            r#"<smilText textMode="jump" textRate="2">A<br/>B<tev begin="1s"/><br/>C</smilText>"#,
        )
        .unwrap();
        let text = Text::parse(doc.root_element(), &Styles::default()).unwrap();
        let ctx = egui::Context::default();
        let render = |ms| {
            let output = ctx.run(Default::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let bounds = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200., 50.));
                painter.add(
                    text.prepare(
                        &painter,
                        bounds,
                        1.,
                        (ms, true),
                        &mut Cache::default(),
                        Default::default(),
                    )
                    .1,
                );
            });
            output
                .shapes
                .into_iter()
                .find_map(|shape| match shape.shape {
                    egui::Shape::Text(t) => Some(t),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(render(999).pos.y, 0.);
        let jumped = render(1000);
        assert_eq!(jumped.pos.y, -jumped.galley.rows[2].rect.top());
    }

    #[test]
    fn caption_background_is_independent_of_glyph_opacity() {
        let doc=Document::parse(r#"<smilText textBackgroundColor="blue" textColor="red" mediaOpacity="0%" mediaBackgroundOpacity="50%">Lunch<span textBackgroundColor="lime"> menu</span></smilText>"#).unwrap();
        let n = doc.root_element();
        let text = Text::parse(n, &Styles::default()).unwrap();
        let region = crate::layout::Layout::default().resolve(n).unwrap();
        let (job, _) = text.styled_job(0, 640., 1., region);
        assert_eq!(job.sections.len(), 2);
        for (section, color) in job.sections.iter().zip([Color32::BLUE, Color32::GREEN]) {
            assert_eq!(section.format.background, color.gamma_multiply(0.5));
            assert_eq!(section.format.color, Color32::TRANSPARENT);
        }
    }
}
