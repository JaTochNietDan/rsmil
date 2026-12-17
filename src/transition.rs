//! SMIL transition classes and presentation-time sampling. No frame timers run
//! outside the active effect, including for indefinitely displayed stills.
mod matrix;
mod sweep;
use crate::{
    layout::Region,
    timing::{Tick, clock},
};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{Color32, Rect, vec2};
use roxmltree::Node;
use std::{collections::HashMap, time::Instant};
pub use sweep::{Edge, Window};

#[derive(Clone, Copy, Debug)]
enum Effect {
    Fade(Option<Color32>),
    AudioFade,
    AudioVisualFade(Option<Color32>),
    Bar { vertical: bool },
    Box { anchor: [f32; 2] },
    FourBox { inward: bool },
    Barn { vertical: bool },
    Iris,
    Matrix(&'static matrix::Matrix),
    Sweep(sweep::Sweep),
}

#[derive(Clone, Copy, Debug)]
pub struct Transition {
    effect: Effect,
    reverse: bool,
    grid: [u16; 2],
    pub duration: Tick,
    from: f32,
    to: f32,
}

#[derive(Default)]
pub struct Classes(HashMap<String, Option<Transition>>);

impl Transition {
    pub fn parse(n: Node) -> Result<Option<Self>> {
        let kind = n.attribute("type").context("transition requires a type")?;
        let subtype = n.attribute("subtype").unwrap_or("");
        let reverse = match n.attribute("direction").unwrap_or("forward") {
            "forward" => false,
            "reverse" => true,
            _ => bail!("invalid transition direction"),
        };
        let effect = match (kind, subtype) {
            ("audioFade", "" | "fade") => Some(Effect::AudioFade),
            ("fade" | "audioVisualFade", "" | "crossfade" | "fadeFromColor" | "fadeToColor") => {
                let color = if matches!(subtype, "fadeFromColor" | "fadeToColor") {
                    Some(
                        crate::layout::parse_color(n.attribute("fadeColor").unwrap_or("black"))?
                            .context("invalid fade color")?,
                    )
                } else {
                    None
                };
                Some(if kind == "fade" {
                    Effect::Fade(color)
                } else {
                    Effect::AudioVisualFade(color)
                })
            }
            ("barWipe", "" | "leftToRight" | "topToBottom") => Some(Effect::Bar {
                vertical: subtype == "topToBottom",
            }),
            ("boxWipe", side) => {
                let anchor = match side {
                    "" | "topLeft" => Some([0., 0.]),
                    "topRight" => Some([1., 0.]),
                    "bottomLeft" => Some([0., 1.]),
                    "bottomRight" => Some([1., 1.]),
                    "topCenter" => Some([0.5, 0.]),
                    "bottomCenter" => Some([0.5, 1.]),
                    "leftCenter" => Some([0., 0.5]),
                    "rightCenter" => Some([1., 0.5]),
                    _ => None,
                };
                anchor.map(|anchor| Effect::Box { anchor })
            }
            ("fourBoxWipe", "" | "cornersIn" | "cornersOut") => Some(Effect::FourBox {
                inward: subtype != "cornersOut",
            }),
            ("barnDoorWipe", "" | "vertical" | "horizontal") => Some(Effect::Barn {
                vertical: subtype != "horizontal",
            }),
            ("irisWipe", "" | "rectangle") => Some(Effect::Iris),
            _ => matrix::Matrix::find(kind, subtype)
                .map(Effect::Matrix)
                .or_else(|| sweep::Sweep::parse(kind, subtype).map(Effect::Sweep)),
        };
        let duration = clock(n.attribute("dur").unwrap_or("1s"))?;
        let from = n.attribute("startProgress").unwrap_or("0").parse::<f32>()?;
        let to = n.attribute("endProgress").unwrap_or("1").parse::<f32>()?;
        ensure!(
            from >= 0. && to <= 1. && from <= to,
            "invalid transition progress range"
        );
        // Collapse equivalent stripes before bounding the per-frame clip count.
        // Excessive repetition leaves the next transIn/transOut choice available.
        let count = |key| {
            n.attribute(key)
                .unwrap_or("1")
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|&n| n > 0)
        };
        Ok(effect.and_then(|effect| {
            let mut grid = [count("horzRepeat")?, count("vertRepeat")?];
            match effect {
                Effect::Fade(_) | Effect::AudioFade | Effect::AudioVisualFade(_) => grid = [1, 1],
                Effect::Bar { vertical } => grid[usize::from(!vertical)] = 1,
                Effect::Barn { vertical } => grid[usize::from(vertical)] = 1,
                _ => {}
            }
            if grid[0].saturating_mul(grid[1]) > 64 {
                return None;
            }
            Some(Transition {
                grid,
                effect,
                reverse,
                duration,
                from,
                to,
            })
        }))
    }
}

impl Classes {
    pub fn declare(&mut self, n: Node) -> Result<()> {
        let id = n
            .attribute("id")
            .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
            .context("transition requires an id")?;
        let class = Transition::parse(n)?;
        ensure!(
            self.0.insert(id.to_owned(), class).is_none(),
            "duplicate transition {id}"
        );
        Ok(())
    }

    pub fn resolve(&self, n: Node) -> Effects {
        let choose = |key| {
            n.attribute(key)?
                .split(';')
                .find_map(|id| self.0.get(id.trim()).copied().flatten())
        };
        Effects {
            inline_enter: None,
            enter: choose("transIn"),
            exit: choose("transOut"),
        }
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Effects {
    pub inline_enter: Option<Tick>,
    pub enter: Option<Transition>,
    pub exit: Option<Transition>,
}

#[derive(Clone, Copy)]
pub struct Visual {
    pub paused: Option<(crate::player::exclusive::Pause, Instant)>,
    pub node: roxmltree::NodeId,
    pub region: Region,
    pub effects: Effects,
    pub started: Instant,
    pub offset: Tick,
    pub duration: Tick,
    pub natural_end: bool,
    pub active_duration: Tick,
    pub minimum_duration: Tick,
    pub natural_active_end: bool,
    pub link_offset: Tick,
    pub simple_start: Tick,
    pub simple_offset: Tick,
    pub frozen_time: Option<Tick>,
}

pub struct Draw {
    clip: Rect,
    grid: [u16; 2],
    four_box: Option<bool>,
    matrix: Option<u64>,
    sector: Option<sweep::Sector>,
    outside: bool,
    pub opacity: f32,
    pub color: Option<Color32>,
    pub wake_ms: Option<Tick>,
}

impl Default for Draw {
    fn default() -> Self {
        Self {
            clip: Rect::from_min_max(eframe::egui::Pos2::ZERO, eframe::egui::pos2(1., 1.)),
            grid: [1, 1],
            four_box: None,
            matrix: None,
            sector: None,
            outside: false,
            opacity: 1.,
            color: None,
            wake_ms: None,
        }
    }
}

impl Draw {
    pub fn windows(&self, bounds: Rect) -> impl Iterator<Item = Window> {
        self.visible_rects(bounds).flat_map(move |tile| {
            let count = self.sector.map_or(1, sweep::Sector::count);
            (0..count).filter_map(move |i| match self.sector {
                Some(sector) => sector.window(tile, i),
                None => Some(Window {
                    bounds: tile,
                    edge: None,
                }),
            })
        })
    }

    pub(crate) fn visible_rects(&self, bounds: Rect) -> impl Iterator<Item = Rect> {
        let [cols, rows] = self.grid;
        let quadrants = if self.four_box.is_some() { 2 } else { 1 };
        let (cols, rows) = (cols * quadrants, rows * quadrants);
        (0..cols * rows).flat_map(move |index| {
            let (col, row) = (index % cols, index / cols);
            let point =
                |x, y| bounds.lerp_inside(vec2(x as f32 / cols as f32, y as f32 / rows as f32));
            let cell = Rect::from_min_max(point(col, row), point(col + 1, row + 1));
            let mut mask = self.clip;
            if self.four_box == Some(true) {
                // Grow from the outer corner of each quadrant.
                let anchor = vec2((col % 2) as f32, (row % 2) as f32);
                let min = anchor * (vec2(1., 1.) - mask.size());
                mask = Rect::from_min_size(min.to_pos2(), mask.size());
            }
            let hole = Rect::from_min_max(
                cell.min + cell.size() * mask.min.to_vec2(),
                cell.min + cell.size() * mask.max.to_vec2(),
            )
            .intersect(cell);
            self.pieces(cell, hole)
                .take(if self.matrix.is_some() { 0 } else { 4 })
                .chain(matrix::blocks(self.matrix.unwrap_or_default(), cell))
        })
    }

    fn pieces(&self, bounds: Rect, hole: Rect) -> impl Iterator<Item = Rect> {
        let mut pieces = [Rect::NOTHING; 4];
        if self.outside {
            pieces[0] = Rect::from_x_y_ranges(bounds.x_range(), bounds.top()..=hole.top());
            pieces[1] = Rect::from_x_y_ranges(bounds.x_range(), hole.bottom()..=bounds.bottom());
            pieces[2] = Rect::from_x_y_ranges(bounds.left()..=hole.left(), hole.y_range());
            pieces[3] = Rect::from_x_y_ranges(hole.right()..=bounds.right(), hole.y_range());
        } else {
            pieces[0] = hole;
        }
        pieces.into_iter().filter(Rect::is_positive)
    }
}

impl Visual {
    // A held picture may outlive the media's actual active interval.
    pub fn measure_duration(&mut self, duration: Tick) {
        if self.natural_active_end {
            self.active_duration = self
                .active_duration
                .min(duration.max(self.minimum_duration));
        }
        if self.natural_end {
            self.duration = self.duration.min(duration);
        }
    }

    pub fn simple_time(self) -> Tick {
        self.frozen_time
            .unwrap_or_else(|| self.simple_offset.saturating_add(self.elapsed()))
    }

    pub fn elapsed(self) -> Tick {
        self.paused
            .map_or_else(Instant::now, |(_, at)| at)
            .saturating_duration_since(self.started)
            .as_millis() as Tick
    }

    pub fn sample(self, inline: Option<Draw>) -> Draw {
        let elapsed = self.offset.saturating_add(self.elapsed());
        let mut draw = inline.unwrap_or_else(|| self.effects.at(elapsed, self.duration));
        if let Some((mode, _)) = self.paused {
            draw.wake_ms = None;
            if mode == crate::player::exclusive::Pause::Disable {
                draw.opacity *= 0.45;
            }
        }
        draw
    }
}

impl Effects {
    pub fn has_audio(self) -> bool {
        self.enter.is_some_and(Transition::audio) || self.exit.is_some_and(Transition::audio)
    }

    pub fn audio_gain(self, t: Tick, duration: Tick) -> f64 {
        let entrance = self.enter.filter(|e| e.audio() && e.duration <= duration);
        if let Some(e) = entrance
            && t < e.duration
        {
            return f64::from(e.progress(t));
        }
        if let Some(e) = self
            .exit
            .filter(|e| e.audio() && e.duration > 0 && e.duration <= duration)
            && duration != Tick::MAX
        {
            let start = duration - e.duration;
            if start >= entrance.map_or(0, |e| e.duration) && t >= start {
                return 1. - f64::from(e.progress(t - start));
            }
        }
        1.
    }

    pub fn entrance_duration(self) -> Option<Tick> {
        self.inline_enter
            .or_else(|| self.enter.filter(|t| t.visual()).map(|t| t.duration))
    }

    pub fn at(self, elapsed: Tick, duration: Tick) -> Draw {
        let mut draw = Draw::default();
        // SMIL §11.6.4 discards an effect longer than its media interval.
        let entrance = self.enter.filter(|t| t.visual() && t.duration <= duration);
        let enter_end = entrance.map_or(0, |t| t.duration);
        if let Some(enter) = entrance
            && elapsed < enter.duration
        {
            enter.apply(&mut draw, elapsed, false);
            return draw;
        }
        if let Some(exit) = self.exit.filter(|t| t.visual())
            && duration != Tick::MAX
            && exit.duration > 0
            && exit.duration <= duration
        {
            let start = duration.saturating_sub(exit.duration);
            if entrance.is_some() && start < enter_end {
                return draw;
            }
            if elapsed < start {
                draw.wake_ms = Some(start - elapsed);
            } else {
                exit.apply(&mut draw, elapsed - start, true);
            }
        }
        draw
    }
}

impl Transition {
    pub fn audio(self) -> bool {
        matches!(self.effect, Effect::AudioFade | Effect::AudioVisualFade(_))
    }
    pub fn visual(self) -> bool {
        !matches!(self.effect, Effect::AudioFade)
    }

    fn progress(self, elapsed: Tick) -> f32 {
        let fraction = (elapsed as f32 / self.duration as f32).clamp(0., 1.);
        self.from + fraction * (self.to - self.from)
    }

    fn apply(self, draw: &mut Draw, elapsed: Tick, out: bool) {
        let p = self.progress(elapsed);
        if elapsed < self.duration {
            draw.wake_ms = Some(if self.from == self.to {
                self.duration - elapsed
            } else if let Effect::Matrix(matrix) = self.effect {
                // Matrix patterns only change when another step is exposed.
                let steps = f64::from(matrix.steps);
                let next = (f64::from(p * f32::from(matrix.steps)).round() + 0.5) / steps;
                let fraction = (next - f64::from(self.from)) / f64::from(self.to - self.from);
                let at = (fraction * self.duration as f64).ceil() as Tick;
                (at.min(self.duration) - elapsed).max(1)
            } else {
                0
            });
        }
        self.render(draw, p, out);
    }

    pub fn render(self, draw: &mut Draw, p: f32, out: bool) {
        draw.grid = self.grid;
        let bounds = draw.clip;
        // Reversing a geometric wipe exchanges inside and outside while the
        // aperture contracts. At exit the background is the destination.
        draw.outside = self.reverse != out;
        let extent = if self.reverse { 1. - p } else { p };
        match self.effect {
            Effect::Sweep(pattern) => {
                if extent <= 0. || extent >= 1. {
                    draw.grid = [1, 1];
                    draw.outside ^= extent <= 0.;
                } else {
                    draw.sector = Some(pattern.sample(extent, draw.outside));
                    draw.outside = false;
                }
            }
            Effect::Matrix(matrix) => {
                let mask = matrix.mask(p, self.reverse, out);
                if mask == 0 || mask == u64::MAX {
                    draw.grid = [1, 1];
                }
                draw.matrix = Some(mask);
            }
            Effect::AudioFade => {}
            Effect::Fade(color) | Effect::AudioVisualFade(color) => {
                draw.outside = false;
                draw.opacity = if out { 1. - p } else { p };
                draw.color = color;
            }
            Effect::Bar { vertical } => {
                let axis = usize::from(vertical);
                draw.clip.max[axis] = bounds.min[axis] + bounds.size()[axis] * extent;
            }
            Effect::Box { anchor } => {
                let origin = bounds.min + vec2(anchor[0], anchor[1]) * (1. - extent);
                draw.clip = Rect::from_min_size(origin, bounds.size() * extent);
            }
            Effect::Barn { vertical } => {
                let mut size = bounds.size();
                size[usize::from(!vertical)] *= extent;
                draw.clip = Rect::from_center_size(bounds.center(), size);
            }
            Effect::Iris | Effect::FourBox { .. } => {
                if let Effect::FourBox { inward } = self.effect {
                    draw.four_box = Some(inward);
                }
                let size = bounds.size() * extent;
                draw.clip = Rect::from_center_size(bounds.center(), size);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2};
    fn effects(xml: &str) -> Effects {
        let doc = roxmltree::Document::parse(xml).unwrap();
        let mut classes = Classes::default();
        for n in doc.root_element().children().filter(Node::is_element) {
            classes.declare(n).unwrap();
        }
        classes.resolve(doc.root_element())
    }

    #[test]
    fn overlapping_exit_is_suppressed_and_shorter_exit_waits() {
        let e = effects(
            r#"<img transIn="a" transOut="b">
            <transition id="a" type="fade" dur="2s"/>
            <transition id="b" type="fade" subtype="fadeToColor" fadeColor="blue" dur="2s"/>
        </img>"#,
        );
        assert_eq!(e.at(1000, 3000).opacity, 0.5);
        assert_eq!(e.at(2500, 3000).opacity, 1.);
        assert_eq!(e.at(2000, 6000).wake_ms, Some(2000));
        let exit = e.at(5000, 6000);
        assert_eq!(exit.opacity, 0.5);
        assert_eq!(exit.color, Some(Color32::BLUE));
    }

    #[test]
    fn bar_wipes_clip_in_region_coordinates_and_use_progress_limits() {
        let e = effects(
            r#"<img transIn="a" transOut="b">
          <transition id="a" type="barWipe" startProgress="0.2" endProgress="0.6" direction="reverse"/>
          <transition id="b" type="barWipe" subtype="topToBottom"/>
        </img>"#,
        );
        let bounds = Rect::from_min_size(pos2(100., 50.), vec2(200., 100.));
        let halfway = e.at(500, 4000);
        let visible = halfway.visible_rects(bounds).next().unwrap();
        assert_eq!(visible.min, pos2(220., 50.));
        assert_eq!(visible.max, bounds.max);
        assert_eq!(
            e.at(3500, 4000).visible_rects(bounds).next().unwrap().min,
            pos2(100., 100.)
        );
    }

    #[test]
    fn edge_centers_and_four_box_quadrants() {
        let bounds = Rect::from_min_size(pos2(8., 16.), vec2(80., 40.));
        for (kind, side, origins, size) in [
            ("boxWipe", "topCenter", vec![(28., 16.)], vec2(40., 20.)),
            ("boxWipe", "bottomCenter", vec![(28., 36.)], vec2(40., 20.)),
            ("boxWipe", "leftCenter", vec![(8., 26.)], vec2(40., 20.)),
            ("boxWipe", "rightCenter", vec![(48., 26.)], vec2(40., 20.)),
            (
                "fourBoxWipe",
                "cornersIn",
                vec![(8., 16.), (68., 16.), (8., 46.), (68., 46.)],
                vec2(20., 10.),
            ),
            (
                "fourBoxWipe",
                "cornersOut",
                vec![(18., 21.), (58., 21.), (18., 41.), (58., 41.)],
                vec2(20., 10.),
            ),
        ] {
            let e = effects(&format!(
                r#"<img transIn="a"><transition id="a" type="{kind}" subtype="{side}"/></img>"#
            ));
            let parts = e.at(500, 3000).visible_rects(bounds).collect::<Vec<_>>();
            assert_eq!(
                parts,
                origins
                    .into_iter()
                    .map(|(x, y)| Rect::from_min_size(pos2(x, y), size))
                    .collect::<Vec<_>>(),
                "{side}"
            );
        }
    }

    #[test]
    fn repeated_masks_partition_the_region_on_entry_and_exit() {
        let bounds = Rect::from_min_size(pos2(10., 50.), vec2(240., 120.));
        for kind in [
            "boxWipe",
            "fourBoxWipe",
            "irisWipe",
            "barnDoorWipe",
            "barWipe",
        ] {
            for direction in ["forward", "reverse"] {
                let e = effects(&format!(
                    r#"<img transIn="t" transOut="t"><transition id="t" type="{kind}" direction="{direction}" horzRepeat="3" vertRepeat="2"/></img>"#
                ));
                let enter = e.at(250, 3000);
                let exit = e.at(2250, 3000);
                let mut parts = enter.visible_rects(bounds).collect::<Vec<_>>();
                let expected = match kind {
                    "barWipe" | "barnDoorWipe" => 3,
                    "fourBoxWipe" => 24,
                    _ => 6,
                };
                if direction == "forward" {
                    assert_eq!(parts.len(), expected);
                }
                parts.extend(exit.visible_rects(bounds));
                for (i, r) in parts.iter().enumerate() {
                    assert!(bounds.contains_rect(*r));
                    assert!(
                        parts[..i]
                            .iter()
                            .all(|other| !r.intersect(*other).is_positive())
                    );
                }
                assert_eq!(parts.iter().map(Rect::area).sum::<f32>(), bounds.area());
                assert_eq!(
                    e.at(1500, 3000).visible_rects(bounds).collect::<Vec<_>>(),
                    [bounds]
                );
            }
        }
    }

    #[test]
    fn excessive_wipe_repetition_uses_the_next_supported_class() {
        let e = effects(
            r#"<img transIn="huge;invalid;ok">
        <transition id="huge" type="irisWipe" horzRepeat="65535" vertRepeat="65535"/>
        <transition id="invalid" type="boxWipe" vertRepeat="0"/>
        <transition id="ok" type="fade" horzRepeat="500" vertRepeat="500"/>
        </img>"#,
        );
        let sample = e.at(500, 2000);
        assert_eq!(sample.opacity, 0.5);
        assert_eq!(sample.grid, [1, 1]);
    }

    #[test]
    fn repeated_matrix_tiles_move_in_sync_and_sleep_between_steps() {
        let e = effects(
            r#"<img transIn="bad;t" transOut="t">
        <transition id="bad" type="snakeWipe" subtype="unknown"/>
        <transition id="t" type="snakeWipe" horzRepeat="2" vertRepeat="2" dur="6400ms"/>
        </img>"#,
        );
        let bounds = Rect::from_min_max(pos2(0., 0.), pos2(160., 160.));
        let sample = e.at(1000, 20000);
        assert_eq!(sample.wake_ms, Some(50));
        let parts = sample.visible_rects(bounds).collect::<Vec<_>>();
        assert_eq!(parts.len(), 8);
        assert_eq!(parts[0], Rect::from_min_max(pos2(0., 0.), pos2(80., 10.)));
        assert_eq!(parts[1], Rect::from_min_max(pos2(60., 10.), pos2(80., 20.)));
        assert_eq!(parts[7], parts[1].translate(vec2(80., 80.)));
        let exit = e.at(14600, 20000);
        assert_eq!(
            exit.visible_rects(bounds).map(|r| r.area()).sum::<f32>(),
            21600.
        );
        assert_eq!(e.at(0, 20000).visible_rects(bounds).count(), 0);
        assert_eq!(e.at(20000, 20000).visible_rects(bounds).count(), 0);
    }

    #[test]
    fn skip_only_effects_that_outlive_the_media() {
        let e = effects(
            r#"<img transIn="long" transOut="short">
          <transition id="long" type="snakeWipe" dur="4s"/>
          <transition id="short" type="fade" dur="1s"/>
        </img>"#,
        );
        assert_eq!(e.at(0, 2000).wake_ms, Some(1000));
        assert_eq!(e.at(1500, 2000).opacity, 0.5);
        assert_eq!(e.at(0, 500).wake_ms, None);
    }

    #[test]
    fn fixed_progress_sleeps_until_the_transition_boundary() {
        let e = effects(
            r#"<img transIn="a" transOut="a">
            <transition id="a" type="fourBoxWipe" horzRepeat="3" vertRepeat="2" startProgress="0.5" endProgress="0.5"/>
        </img>"#,
        );
        assert_eq!(e.at(250, 4000).wake_ms, Some(750));
        assert_eq!(e.at(1000, 4000).wake_ms, Some(2000));
        assert_eq!(e.at(3250, 4000).wake_ms, Some(750));
    }
}
