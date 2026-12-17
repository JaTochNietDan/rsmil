//! SMIL transition classes and presentation-time sampling. No frame timers run
//! outside the active effect, including for indefinitely displayed stills.
use crate::{
    layout::Region,
    timing::{Tick, clock},
};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{Color32, Rect};
use roxmltree::Node;
use std::{collections::HashMap, time::Instant};

#[derive(Clone, Copy, Debug)]
enum Effect {
    Fade(Option<Color32>),
    Bar { vertical: bool },
    Box { right: bool, bottom: bool },
    Barn { vertical: bool },
    Iris,
}

#[derive(Clone, Copy, Debug)]
pub struct Transition {
    effect: Effect,
    reverse: bool,
    pub duration: Tick,
    from: f32,
    to: f32,
}

#[derive(Default)]
pub struct Classes(HashMap<String, Option<Transition>>);

impl Classes {
    pub fn declare(&mut self, n: Node) -> Result<()> {
        let id = n
            .attribute("id")
            .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
            .context("transition requires an id")?;
        let kind = n.attribute("type").context("transition requires a type")?;
        let subtype = n.attribute("subtype").unwrap_or("");
        let reverse = match n.attribute("direction").unwrap_or("forward") {
            "forward" => false,
            "reverse" => true,
            _ => bail!("invalid transition direction"),
        };
        let effect = match (kind, subtype) {
            ("fade", "" | "crossfade") => Some(Effect::Fade(None)),
            ("fade", "fadeFromColor" | "fadeToColor") => Some(Effect::Fade(Some(
                crate::layout::parse_color(n.attribute("fadeColor").unwrap_or("black"))?
                    .context("invalid fade color")?,
            ))),
            ("barWipe", "" | "leftToRight" | "topToBottom") => Some(Effect::Bar {
                vertical: subtype == "topToBottom",
            }),
            ("boxWipe", "" | "topLeft" | "topRight" | "bottomLeft" | "bottomRight") => {
                Some(Effect::Box {
                    right: subtype.ends_with("Right"),
                    bottom: subtype.starts_with("bottom"),
                })
            }
            ("barnDoorWipe", "" | "vertical" | "horizontal") => Some(Effect::Barn {
                vertical: subtype != "horizontal",
            }),
            ("irisWipe", "" | "rectangle") => Some(Effect::Iris),
            _ => None,
        };
        let duration = clock(n.attribute("dur").unwrap_or("1s"))?;
        let from = n.attribute("startProgress").unwrap_or("0").parse::<f32>()?;
        let to = n.attribute("endProgress").unwrap_or("1").parse::<f32>()?;
        ensure!(
            from >= 0. && to <= 1. && from <= to,
            "invalid transition progress range"
        );
        let class = effect.map(|effect| Transition {
            effect,
            reverse,
            duration,
            from,
            to,
        });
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
            enter: choose("transIn"),
            exit: choose("transOut"),
        }
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Effects {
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
    pub simple_offset: Tick,
    pub frozen_time: Option<Tick>,
}

pub struct Draw {
    pub clip: Rect,
    pub outside: bool,
    pub opacity: f32,
    pub color: Option<Color32>,
    pub wake_ms: Option<Tick>,
}

impl Draw {
    pub fn visible_rects(&self, bounds: Rect) -> impl Iterator<Item = Rect> {
        let hole = self.clip;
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

    pub fn sample(self, clip: Rect) -> Draw {
        let elapsed = self.offset.saturating_add(self.elapsed());
        let mut draw = self.effects.at(clip, elapsed, self.duration);
        draw.opacity *= self.region.media_opacity.unwrap_or(1.);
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
    pub fn at(self, clip: Rect, elapsed: Tick, duration: Tick) -> Draw {
        let mut draw = Draw {
            clip,
            outside: false,
            opacity: 1.,
            color: None,
            wake_ms: None,
        };
        let enter_end = self.enter.map_or(0, |t| t.duration);
        if let Some(enter) = self.enter
            && elapsed < enter.duration
        {
            enter.apply(&mut draw, elapsed, false);
            return draw;
        }
        if let Some(exit) = self.exit
            && duration != Tick::MAX
            && exit.duration > 0
        {
            let start = duration.saturating_sub(exit.duration);
            if self.enter.is_some() && start < enter_end {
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
    fn apply(self, draw: &mut Draw, elapsed: Tick, out: bool) {
        let fraction = (elapsed as f32 / self.duration as f32).clamp(0., 1.);
        let p = self.from + fraction * (self.to - self.from);
        if elapsed < self.duration {
            draw.wake_ms = Some(0);
        }
        let bounds = draw.clip;
        // Reversing a geometric wipe exchanges inside and outside while the
        // aperture contracts. At exit the background is the destination.
        draw.outside = self.reverse != out;
        let extent = if self.reverse { 1. - p } else { p };
        match self.effect {
            Effect::Fade(color) => {
                draw.outside = false;
                draw.opacity = if out { 1. - p } else { p };
                draw.color = color;
            }
            Effect::Bar { vertical } => {
                let axis = usize::from(vertical);
                draw.clip.max[axis] = bounds.min[axis] + bounds.size()[axis] * extent;
            }
            Effect::Box { right, bottom } => {
                let size = bounds.size() * extent;
                let mut origin = bounds.min;
                if right {
                    origin.x = bounds.max.x - size.x;
                }
                if bottom {
                    origin.y = bounds.max.y - size.y;
                }
                draw.clip = Rect::from_min_size(origin, size);
            }
            Effect::Barn { vertical } => {
                let mut size = bounds.size();
                size[usize::from(!vertical)] *= extent;
                draw.clip = Rect::from_center_size(bounds.center(), size);
            }
            Effect::Iris => {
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
        assert_eq!(e.at(Rect::ZERO, 1000, 3000).opacity, 0.5);
        assert_eq!(e.at(Rect::ZERO, 2500, 3000).opacity, 1.);
        assert_eq!(e.at(Rect::ZERO, 2000, 6000).wake_ms, Some(2000));
        let exit = e.at(Rect::ZERO, 5000, 6000);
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
        let halfway = e.at(bounds, 500, 4000);
        let visible = halfway.visible_rects(bounds).next().unwrap();
        assert_eq!(visible.min, pos2(220., 50.));
        assert_eq!(visible.max, bounds.max);
        assert_eq!(
            e.at(bounds, 3500, 4000)
                .visible_rects(bounds)
                .next()
                .unwrap()
                .min,
            pos2(100., 100.)
        );
    }
}
