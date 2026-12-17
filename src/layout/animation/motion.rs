//! Media sub-region animation. Resolve lengths against the parent once, then
//! recompute automatic edges from the animated constraints at presentation time.
use super::{Animation, SampleTime};
use super::{Source, Track};
use crate::{
    layout::{Region, pixels, placement::AXES},
    timing::Tick,
};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{Color32, Rect, Vec2, vec2};
use std::sync::Arc;
use svgtypes::{PathParser, PathSegment::*};

const STEPS: usize = 64;
struct Curve {
    c1: Vec2,
    c2: Vec2,
    distances: [f32; STEPS + 1],
}

impl Curve {
    fn at(&self, a: Vec2, b: Vec2, t: f32) -> Vec2 {
        let u = 1. - t;
        a * (u * u * u) + self.c1 * (3. * u * u * t) + self.c2 * (3. * u * t * t) + b * (t * t * t)
    }

    fn parameter(&self, fraction: f32) -> f32 {
        let target = fraction * self.distances[STEPS];
        let hi = self.distances.partition_point(|&d| d <= target).min(STEPS);
        let start = self.distances[hi - 1];
        let span = self.distances[hi] - start;
        if span <= 0. {
            return fraction;
        }
        ((hi - 1) as f32 + (target - start) / span) / STEPS as f32
    }
}

struct Point {
    pos: Vec2,
    jump: bool,
    curve: Option<Box<Curve>>,
}

impl Point {
    fn line(pos: Vec2) -> Self {
        Self {
            pos,
            jump: false,
            curve: None,
        }
    }
    fn position(&self, from: Vec2, t: f32, paced: bool) -> Vec2 {
        if self.jump {
            return from;
        }
        if let Some(c) = &self.curve {
            c.at(from, self.pos, if paced { c.parameter(t) } else { t })
        } else {
            from + (self.pos - from) * t
        }
    }
}

fn pair(s: &str, size: Vec2) -> Result<Vec2> {
    let raw = s.trim();
    let raw = raw
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(raw)
        .trim();
    let (x, y) = raw
        .split_once(',')
        .or_else(|| raw.split_once(char::is_whitespace))
        .context("expected motion coordinate pair")?;
    let length = |s: &str, extent: f32| -> Result<f32> {
        let v = s.trim();
        if let Some(p) = v.strip_suffix('%') {
            Ok(pixels(p)? * extent / 100.)
        } else {
            pixels(v)
        }
    };
    Ok(vec2(length(x, size.x)?, length(y, size.y)?))
}

fn path(s: &str) -> Result<Vec<Point>> {
    let mut points = Vec::new();
    let mut current = Vec2::ZERO;
    let mut origin = current;
    for segment in PathParser::from(s) {
        ensure!(points.len() < 8192, "motion path too long");
        let resolve = |abs: bool, x: f64, y: f64| -> Result<Vec2> {
            let pos = vec2(x as f32, y as f32) + if abs { Vec2::ZERO } else { current };
            ensure!(
                pos.abs().max_elem() <= 1_000_000. && pos.is_finite(),
                "invalid path coordinate"
            );
            Ok(pos)
        };
        let p = match segment? {
            MoveTo { abs, x, y } => {
                origin = resolve(abs, x, y)?;
                Point {
                    jump: true,
                    ..Point::line(origin)
                }
            }
            LineTo { abs, x, y } => Point::line(resolve(abs, x, y)?),
            HorizontalLineTo { abs, x } => Point::line(vec2(resolve(abs, x, 0.)?.x, current.y)),
            VerticalLineTo { abs, y } => Point::line(vec2(current.x, resolve(abs, 0., y)?.y)),
            ClosePath { .. } => Point::line(origin),
            CurveTo {
                abs,
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => {
                let pos = resolve(abs, x, y)?;
                let mut c = Curve {
                    c1: resolve(abs, x1, y1)?,
                    c2: resolve(abs, x2, y2)?,
                    distances: [0.; STEPS + 1],
                };
                let mut prev = current;
                for i in 1..=STEPS {
                    let next = c.at(current, pos, i as f32 / STEPS as f32);
                    c.distances[i] = c.distances[i - 1] + (next - prev).length();
                    prev = next;
                }
                Point {
                    pos,
                    jump: false,
                    curve: Some(Box::new(c)),
                }
            }
            _ => bail!("unsupported SMIL motion path command"),
        };
        current = p.pos;
        points.push(p);
    }
    ensure!(
        points.first().is_some_and(|p| p.jump),
        "path must begin with moveto"
    );
    Ok(points)
}

struct Route {
    track: Track<f32>,
    points: Vec<Point>,
    paced: bool,
}

impl Route {
    fn parse(n: Animation, size: Vec2) -> Result<Self> {
        let points = if let Some(v) = n.attribute("path") {
            path(v)?
        } else if let Some(values) = n.attribute("values") {
            let list = values.trim();
            let list = list.strip_suffix(';').unwrap_or(list);
            ensure!(
                list.split(';').count() <= 8192,
                "too many motion coordinates"
            );
            list.split(';')
                .map(|v| pair(v, size).map(Point::line))
                .collect::<Result<Vec<_>>>()?
        } else {
            let start = n.attribute("from").map(|v| pair(v, size)).transpose()?;
            let from = start.unwrap_or_default();
            let to = if let Some(to) = n.attribute("to") {
                pair(to, size)?
            } else {
                from + pair(
                    n.attribute("by")
                        .context("motion requires path, values, to or by")?,
                    size,
                )?
            };
            if start.is_none()
                && n.has_attribute("to")
                && n.attribute("calcMode") == Some("discrete")
            {
                vec![Point::line(to)]
            } else {
                vec![Point::line(from), Point::line(to)]
            }
        };
        let paced = n.attribute("calcMode").unwrap_or("paced") == "paced";
        let times = paced.then(|| {
            let mut lengths = vec![0.];
            let mut total = 0.;
            for segment in points.windows(2) {
                let p = &segment[1];
                if !p.jump {
                    total += p
                        .curve
                        .as_ref()
                        .map_or_else(|| (p.pos - segment[0].pos).length(), |c| c.distances[STEPS])
                        as f64;
                }
                lengths.push(total);
            }
            if total > 0. {
                for d in &mut lengths {
                    *d /= total;
                }
            }
            lengths
        });
        let frames = (0..points.len()).map(|i| Some(i as f32)).collect();
        let track = Track::parse_inner(n, |_| unreachable!(), Source::Motion { frames, times })?;
        Ok(Self {
            track,
            points,
            paced,
        })
    }

    #[cfg(test)]
    fn sample(&self, time: Tick, base: Vec2) -> (Vec2, Option<Tick>) {
        self.sample_at(
            super::Sample {
                at: time,
                count: self.track.count,
                dur: self.track.dur,
            },
            base,
        )
    }

    fn sample_at(&self, time: super::Sample, base: Vec2) -> (Vec2, Option<Tick>) {
        let ([phase], wake) = self.track.sample(time, [-1.], |p| [p]);
        if phase < 0. {
            return (base, wake);
        }
        let i = phase as usize;
        let from = if self.track.to_only && i == 0 {
            base
        } else {
            self.points[i].pos
        };
        let mut pos = self
            .points
            .get(i + 1)
            .map_or(from, |p| p.position(from, phase.fract(), self.paced));
        if self.track.cumulative {
            pos += self.points.last().unwrap().pos * self.track.iteration(time);
        }
        (if self.track.additive { base + pos } else { pos }, wake)
    }
}

// Each coordinate participates in its own animation stack. A path contributes
// to both left and top, but the two stacks share its arc-length tables.
enum Coordinate {
    Length(Track<f32>),
    Path(Arc<Route>),
}
impl Coordinate {
    fn track(&self) -> &Track<f32> {
        match self {
            Self::Length(t) => t,
            Self::Path(route) => &route.track,
        }
    }
}

#[derive(Default)]
struct Axis {
    tracks: [Vec<Coordinate>; 3],
}

impl Axis {
    fn sample(
        &self,
        axis: usize,
        time: SampleTime,
        size: f32,
        start: f32,
        extent: f32,
        mut defined: [bool; 3],
    ) -> (f32, f32, Option<Tick>) {
        let mut values = [start, extent, size - start - extent];
        let mut wake = None;
        for (i, tracks) in self.tracks.iter().enumerate() {
            if tracks.is_empty() {
                continue;
            }
            let (value, next) = Track::compose(
                tracks,
                time,
                values[i],
                Coordinate::track,
                |coord, t, base| {
                    defined[i] = true;
                    match coord {
                        Coordinate::Length(track) => {
                            let ([v], delay) = track.evaluate(t, [base], |v| [v]);
                            (v, delay)
                        }
                        Coordinate::Path(route) => {
                            let (v, delay) = route.sample_at(t, Vec2::splat(base));
                            (v[axis], delay)
                        }
                    }
                },
            );
            values[i] = value;
            wake = wake.into_iter().chain(next).min();
        }
        let [start, extent, end] = std::array::from_fn(|i| defined[i].then_some(values[i]));
        let (left, width) = crate::layout::resolve_axis(size, start, extent, end);
        (left, width.max(0.), wake)
    }
}

pub(in crate::layout) struct Motion {
    axes: [Axis; 2],
    frame: Rect,
    clip: Rect,
    colors: Vec<Track<Color32>>,
    depth: Vec<Track<f32>>,
}

impl Motion {
    pub(in crate::layout) fn target(name: &str) -> bool {
        AXES.iter().any(|keys| keys.contains(&name))
            || matches!(name, "backgroundColor" | "z-index")
    }

    pub(in crate::layout) fn parse(
        children: &[Animation],
        frame: Rect,
        clip: Rect,
        motion_points: &mut usize,
    ) -> Result<Self> {
        let mut axes: [Axis; 2] = Default::default();
        let mut colors = Vec::new();
        let mut depth = Vec::new();
        for &child in children {
            if child.has_tag_name("animateMotion") {
                let route = Arc::new(Route::parse(child, frame.size())?);
                *motion_points += route.points.len();
                ensure!(
                    *motion_points <= 65_536,
                    "playlist exceeds motion point budget"
                );
                for axis in &mut axes {
                    axis.tracks[0].push(Coordinate::Path(route.clone()));
                }
                continue;
            }
            let Some(name) = child.attribute("attributeName").filter(|s| Self::target(s)) else {
                continue;
            };
            ensure!(
                matches!(child.tag_name().name(), "animate" | "set")
                    || (child.has_tag_name("animateColor") && name == "backgroundColor"),
                "invalid layout animation"
            );
            match name {
                "backgroundColor" => colors.push(Track::parse(child, super::color)?),
                "z-index" => depth.push(Track::parse(child, |v| Ok(v.parse::<i32>()? as f32))?),
                _ => {
                    for (i, keys) in AXES.iter().enumerate() {
                        if let Some(j) = keys.iter().position(|&k| k == name) {
                            let track =
                                Track::parse(child, |s| crate::layout::length(s, frame.size()[i]))?;
                            axes[i].tracks[j].push(Coordinate::Length(track));
                        }
                    }
                }
            }
        }
        for axis in &mut axes {
            for tracks in &mut axis.tracks {
                tracks.sort_unstable_by_key(|t| t.track().key());
            }
        }
        Track::sort(&mut colors);
        Track::sort(&mut depth);
        Ok(Self {
            axes,
            frame,
            clip,
            colors,
            depth,
        })
    }

    pub(in crate::layout) fn stack_level(
        &self,
        time: SampleTime,
        region: &mut Region,
    ) -> Option<Tick> {
        if self.depth.is_empty() {
            return None;
        }
        let ([z], wake) = Track::stack(&self.depth, time, [region.z as f32], |v| [v]);
        region.z = (f64::from(z) + 0.5).floor() as i32;
        wake
    }

    pub(in crate::layout) fn apply(
        &self,
        time: SampleTime,
        region: &mut Region,
    ) -> (Option<Color32>, Option<Tick>) {
        let bounds = region.bounds.unwrap();
        let mut pos = bounds.min - self.frame.min;
        let mut size = bounds.size();
        let mut wake = None;
        for (i, axis) in self.axes.iter().enumerate() {
            let (start, extent, next) = axis.sample(
                i,
                time,
                self.frame.size()[i],
                pos[i],
                size[i],
                region.specified[i],
            );
            pos[i] = start;
            size[i] = extent;
            wake = wake.into_iter().chain(next).min();
        }
        let bounds = Rect::from_min_size(self.frame.min + pos, size);
        region.bounds = Some(bounds);
        region.clip = Some(self.clip.intersect(bounds));
        let mut color = region.backdrop;
        if !self.colors.is_empty() {
            let (sample, next) =
                super::sample_color(&self.colors, time, color.unwrap_or(Color32::TRANSPARENT));
            color = Some(sample);
            wake = wake.into_iter().chain(next).min();
        }
        (color.map(|c| c.gamma_multiply(region.backdrop_alpha)), wake)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn route(attrs: &str) -> Route {
        let xml = format!("<img><animateMotion dur='1s' {attrs}/></img>");
        let doc = roxmltree::Document::parse(&xml).unwrap();
        Route::parse(
            Animation {
                node: doc.root_element().first_element_child().unwrap(),
                window: None,
            },
            vec2(400., 200.),
        )
        .unwrap()
    }

    #[test]
    fn paced_is_distance_weighted_and_linear_is_time_weighted() {
        let paced = route("values='(0,0);(25%,0);(100%,0)' keyTimes='0;0.8;1'");
        let linear = route("values='(0 0);(25%,0);(100%,0)' calcMode='linear'");
        assert_eq!(paced.sample(250, Vec2::ZERO).0, vec2(100., 0.));
        assert!((paced.sample(500, Vec2::ZERO).0.x - 200.).abs() < 0.01);
        assert_eq!(linear.sample(500, Vec2::ZERO).0, vec2(100., 0.));
    }

    #[test]
    fn path_overrides_values_and_closes_relative_subpaths() {
        let r = route("path='m10,20 100,0 v100 H10 z' values='ignored' fill='freeze'");
        for (ms, point) in [
            (0, (10., 20.)),
            (250, (110., 20.)),
            (500, (110., 120.)),
            (750, (10., 120.)),
            (1000, (10., 20.)),
        ] {
            assert_eq!(r.sample(ms, Vec2::ZERO).0, vec2(point.0, point.1));
        }
        let jump = route("path='M0 0 l50 0 m50 20 L150 20'");
        assert_eq!(jump.sample(500, Vec2::ZERO).0, vec2(100., 20.));
    }

    #[test]
    fn paced_cubic_uses_arc_length_and_freezes_on_fractional_repeat() {
        let r = route("path='M10 10 c0 100 100 100 100 0' repeatCount='1.5' fill='freeze'");
        let (half, w) = r.sample(1500, Vec2::ZERO);
        assert!((half - vec2(60., 85.)).length() < 0.01);
        assert_eq!(w, None);
        let quarter = r.sample(250, Vec2::ZERO).0;
        assert!((quarter - vec2(20.59, 58.35)).length() < 0.1, "{quarter:?}");
        assert_eq!(r.sample(1000, Vec2::ZERO).0, vec2(10., 10.));
    }

    #[test]
    fn to_and_by_use_the_underlying_layout_and_discrete_sleeps() {
        let base = vec2(10., 20.);
        assert_eq!(
            route("by='(50px,30px)'").sample(500, base).0,
            vec2(35., 35.)
        );
        assert_eq!(
            route("to='(50px,30px)'").sample(500, base).0,
            vec2(30., 25.)
        );
        let r = route("begin='1s' calcMode='discrete' values='(0,0);(50,40)'");
        assert_eq!(r.sample(0, base), (base, Some(1000)));
        assert_eq!(r.sample(1250, base), (Vec2::ZERO, Some(250)));
        assert_eq!(r.sample(1500, base), (vec2(50., 40.), Some(500)));
        assert_eq!(r.sample(2000, base), (base, None));
    }

    #[test]
    fn motion_accumulates_final_coordinates_and_adds_to_base_once() {
        let r =
            route("path='M20 0 h10' additive='sum' accumulate='sum' repeatCount='4' fill='freeze'");
        for (ms, x) in [(0, 30.), (500, 35.), (1000, 60.), (2500, 95.), (4000, 130.)] {
            assert_eq!(r.sample(ms, vec2(10., 5.)).0, vec2(x, 5.));
        }
        let r = route("by='(0,20)' additive='replace' accumulate='sum' repeatCount='indefinite'");
        assert_eq!(r.sample(2500, vec2(20., 5.)).0, vec2(20., 55.));
        let r = route("to='(30,20)' calcMode='discrete' additive='sum'");
        assert_eq!(r.sample(0, vec2(5., 5.)).0, vec2(30., 20.));
    }
}
