//! Simple-time keyframes shared by source cropping, media opacity and solid colors.
mod motion;
use crate::playlist::MediaType;
use crate::timing::{Tick, clock};
use crate::transition::{Draw, Transition};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::Color32;
pub(super) use motion::Motion;
use roxmltree::Node;

struct Spline([f32; 4]);

impl Spline {
    fn parse(input: &str) -> Result<Self> {
        let mut parts = input
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|v| !v.is_empty());
        let mut points = [0.; 4];
        for point in &mut points {
            *point = parts.next().context("missing spline coordinate")?.parse()?;
            ensure!((0.0..=1.0).contains(point), "invalid spline control point");
        }
        ensure!(parts.next().is_none(), "extra spline coordinate");
        Ok(Self(points))
    }

    fn ease(&self, x: f32) -> f32 {
        if x <= 0. || x >= 1. {
            return x;
        }
        let [x1, y1, x2, y2] = self.0;
        let cubic = |t: f32, a: f32, b: f32| {
            let u = 1. - t;
            3. * u * u * t * a + 3. * u * t * t * b + t * t * t
        };
        // Invert monotonic x(t) with a fixed work bound even for flat tangents.
        let (mut lo, mut hi) = (0., 1.);
        for _ in 0..20 {
            let mid = (lo + hi) * 0.5;
            if cubic(mid, x1, x2) < x {
                lo = mid
            } else {
                hi = mid
            }
        }
        cubic((lo + hi) * 0.5, y1, y2)
    }
}

pub(super) struct Track<T> {
    begin: Tick,
    dur: Tick,
    count: f64,
    freeze: bool,
    discrete: bool,
    splines: Vec<Spline>,
    frames: Vec<(f64, Option<T>)>,
}

enum Source<T> {
    Attribute,
    Filter(T, T),
    Motion {
        frames: Vec<Option<T>>,
        times: Option<Vec<f64>>,
    },
}

impl<T: Copy> Track<T> {
    pub fn parse(n: Node, parse: impl Fn(&str) -> Result<T>) -> Result<Self> {
        Self::parse_inner(n, parse, Source::Attribute)
    }

    fn parse_inner(n: Node, parse: impl Fn(&str) -> Result<T>, source: Source<T>) -> Result<Self> {
        let filter = matches!(source, Source::Filter(..));
        let motion = matches!(source, Source::Motion { .. });
        let set = n.has_tag_name("set");
        ensure!(
            (motion || filter || matches!(n.tag_name().name(), "animate" | "animateColor" | "set"))
                && n.tag_name().namespace() == n.parent_element().unwrap().tag_name().namespace()
                && !n.children().any(|c| c.is_element()
                    || c.is_text() && !c.text().unwrap_or_default().trim().is_empty()),
            "expected an empty animation element"
        );
        if set {
            ensure!(
                !["values", "from", "keyTimes", "calcMode", "keySplines"]
                    .iter()
                    .any(|key| n.has_attribute(*key)),
                "set only supports to"
            );
        }
        crate::playlist::attributes(
            n,
            if motion {
                &[
                    "values",
                    "from",
                    "to",
                    "by",
                    "path",
                    "begin",
                    "dur",
                    "repeatCount",
                    "fill",
                    "calcMode",
                    "keyTimes",
                    "keySplines",
                    "end",
                    "repeatDur",
                ]
            } else if filter {
                &[
                    "values",
                    "from",
                    "to",
                    "by",
                    "begin",
                    "dur",
                    "repeatCount",
                    "fill",
                    "calcMode",
                    "keyTimes",
                    "keySplines",
                    "end",
                    "repeatDur",
                    "type",
                    "subtype",
                    "mode",
                    "direction",
                    "fadeColor",
                    "horzRepeat",
                    "vertRepeat",
                ]
            } else {
                &[
                    "attributeName",
                    "values",
                    "from",
                    "to",
                    "begin",
                    "dur",
                    "repeatCount",
                    "fill",
                    "calcMode",
                    "keyTimes",
                    "keySplines",
                    "end",
                    "repeatDur",
                ]
            },
        )?;
        for attr in ["min", "max", "fillDefault", "restart", "restartDefault"] {
            ensure!(
                !n.has_attribute(attr),
                "unsupported animation attribute {attr}"
            );
        }
        let begin = clock(n.attribute("begin").unwrap_or("0"))?;
        let dur = match n.attribute("dur") {
            None | Some("indefinite") if set => Tick::MAX,
            Some(v) => clock(v)?,
            None if filter => 1000,
            None => bail!("animation requires dur"),
        };
        ensure!(dur > 0, "invalid animation duration");
        let repeat_dur = n.attribute("repeatDur");
        let mut count = match n
            .attribute("repeatCount")
            .unwrap_or(if repeat_dur.is_some() {
                "indefinite"
            } else {
                "1"
            }) {
            "indefinite" => f64::INFINITY,
            v => {
                let c = v.parse::<f64>()?;
                ensure!(c.is_finite() && c > 0., "invalid animation repeatCount");
                c
            }
        };
        for (value, origin) in [(repeat_dur, 0), (n.attribute("end"), begin)] {
            if let Some(v) = value.filter(|v| *v != "indefinite") {
                let span = clock(v)? - origin;
                ensure!(span > 0, "animation end must follow begin");
                count = count.min(span as f64 / dur as f64);
            }
        }
        let mode = n
            .attribute("calcMode")
            .unwrap_or(if motion { "paced" } else { "linear" });
        let discrete = match mode {
            "paced" if motion || filter => false,
            "linear" | "spline" => false,
            "discrete" => true,
            v => bail!("unsupported animation calcMode {v}"),
        };
        let freeze = match n.attribute("fill").unwrap_or("remove") {
            "remove" => false,
            "freeze" | "hold" => true,
            v => bail!("unsupported animation fill {v}"),
        };
        let mut paced_times = None;
        let values = if let Source::Motion { frames, times } = source {
            paced_times = times;
            frames
        } else if let Some(list) = n.attribute("values") {
            list.trim()
                .strip_suffix(';')
                .unwrap_or(list.trim())
                .split(';')
                .map(|s| parse(s.trim()).map(Some))
                .collect::<Result<Vec<_>>>()?
        } else if let Source::Filter(from, to) = source {
            vec![Some(from), Some(to)]
        } else {
            let to = parse(
                n.attribute("to")
                    .context("animation requires values or to")?
                    .trim(),
            )?;
            if set {
                vec![Some(to)]
            } else {
                vec![
                    n.attribute("from").map(|s| parse(s.trim())).transpose()?,
                    Some(to),
                ]
            }
        };
        let times = if let Some(times) = paced_times {
            times
        } else if let Some(keys) = n.attribute("keyTimes") {
            let times = keys
                .trim()
                .trim_end_matches(';')
                .split(';')
                .map(|s| s.trim().parse::<f64>())
                .collect::<Result<Vec<_>, _>>()?;
            ensure!(
                times.len() == values.len()
                    && times.first() == Some(&0.)
                    && times.windows(2).all(|w| w[0] <= w[1] && w[1] <= 1.)
                    && (discrete || times.last() == Some(&1.)),
                "invalid animation keyTimes"
            );
            times
        } else {
            let segments = if discrete {
                values.len()
            } else {
                (values.len() - 1).max(1)
            };
            (0..values.len())
                .map(|i| i as f64 / segments as f64)
                .collect()
        };
        let splines = if mode == "spline" {
            let list = n
                .attribute("keySplines")
                .context("spline interpolation requires keySplines")?
                .trim();
            let curves = list
                .strip_suffix(';')
                .unwrap_or(list)
                .split(';')
                .map(Spline::parse)
                .collect::<Result<Vec<_>>>()?;
            ensure!(
                curves.len() + 1 == values.len(),
                "expected one keySpline per interval"
            );
            curves
        } else {
            Vec::new()
        };
        Ok(Self {
            splines,
            begin,
            dur,
            count,
            freeze,
            discrete,
            frames: times.into_iter().zip(values).collect(),
        })
    }

    pub fn sort(tracks: &mut [Self]) {
        tracks.sort_by_key(|t| t.begin);
    }

    // Evaluate the SMIL sandwich from the most recent replacement upward.
    // A fully masked animation must not keep a static overlay repainting.
    pub fn stack<const N: usize>(
        tracks: &[Self],
        time: Tick,
        mut base: [f32; N],
        resolve: impl Fn(T) -> [f32; N],
    ) -> ([f32; N], Option<Tick>) {
        let end = tracks.partition_point(|t| t.begin <= time);
        let mut wake = tracks.get(end).map(|t| t.begin - time);
        let started = &tracks[..end];
        let first = started
            .iter()
            .rposition(|t| {
                t.frames[0].1.is_some()
                    && (t.freeze || ((time - t.begin) as f64 / t.dur as f64) < t.count)
            })
            .unwrap_or(0);
        for track in &started[first..] {
            let (value, next) = track.sample(time, base, &resolve);
            base = value;
            if let Some(ms) = next {
                wake = Some(wake.map_or(ms, |old| old.min(ms)));
            }
        }
        (base, wake)
    }

    fn sample<const N: usize>(
        &self,
        time: Tick,
        base: [f32; N],
        resolve: impl Fn(T) -> [f32; N],
    ) -> ([f32; N], Option<Tick>) {
        let value = |v: Option<T>| v.map_or(base, &resolve);
        if time < self.begin {
            return (base, Some(self.begin - time));
        }
        let elapsed = time - self.begin;
        let cycles = elapsed as f64 / self.dur as f64;
        let done = cycles >= self.count;
        if done && !self.freeze {
            return (base, None);
        }
        if self.frames.len() == 1 {
            let wake = if done
                || self.freeze
                || self.count.is_infinite()
                || (self.dur == Tick::MAX && self.count >= 1.)
            {
                None
            } else {
                Some(((self.count - cycles) * self.dur as f64).ceil().max(1.) as Tick)
            };
            return (value(self.frames[0].1), wake);
        }
        let phase = if done {
            if self.count.fract() == 0. {
                1.
            } else {
                self.count.fract()
            }
        } else {
            (elapsed % self.dur) as f64 / self.dur as f64
        };
        let next = self.frames.partition_point(|(t, _)| *t <= phase);
        let (start, a) = self.frames[next - 1];
        let mut result = value(a);
        let mut wake = None;
        if !done {
            let until = self.frames.get(next).map_or(1., |p| p.0) - phase;
            wake = Some(
                (until.min(self.count - cycles) * self.dur as f64)
                    .ceil()
                    .max(1.) as Tick,
            );
        }
        if !self.discrete
            && let Some((end, b)) = self.frames.get(next)
        {
            let progress = ((phase - start) / (end - start)) as f32;
            let progress = self
                .splines
                .get(next - 1)
                .map_or(progress, |curve| curve.ease(progress));
            let target = value(*b);
            let changing = result != target;
            for (x, y) in result.iter_mut().zip(target) {
                *x += (y - *x) * progress;
            }
            if !done && changing {
                wake = Some(0);
            }
        }
        (result, wake)
    }
}

struct Filter {
    transition: Transition,
    out: bool,
    progress: Track<f32>,
}

impl Filter {
    fn parse(n: Node) -> Result<Self> {
        let transition = Transition::parse(n)?.context("unsupported inline transition pattern")?;
        let out = match n.attribute("mode").unwrap_or("in") {
            "in" => false,
            "out" => true,
            _ => bail!("invalid transitionFilter mode"),
        };
        let progress = |v: &str| -> Result<f32> {
            let p = v.trim().parse()?;
            ensure!((0.0..=1.0).contains(&p), "invalid filter progress");
            Ok(p)
        };
        let pair = if n.has_attribute("values") {
            (0., 1.)
        } else {
            let from = progress(n.attribute("from").unwrap_or("0"))?;
            let to = if let Some(to) = n.attribute("to") {
                progress(to)?
            } else if let Some(by) = n.attribute("by") {
                from + progress(by)?
            } else {
                1.
            };
            (from, to)
        };
        let progress = Track::parse_inner(n, progress, Source::Filter(pair.0, pair.1))?;
        Ok(Self {
            transition,
            out,
            progress,
        })
    }
}

#[derive(Default)]
pub(super) struct Styles {
    filters: Vec<Filter>,
    opacity: Vec<Track<f32>>,
    color: Vec<Track<Color32>>,
    base: Color32,
}

fn color(v: &str) -> Result<Color32> {
    Ok(super::parse_color(v)?.unwrap_or(Color32::TRANSPARENT))
}

impl Styles {
    pub fn parse(n: Node, media: Option<MediaType>) -> Result<Option<Self>> {
        let mut styles = Self::default();
        for child in n.children().filter(Node::is_element) {
            let tag = child.tag_name().name();
            if tag == "animateMotion" {
                continue;
            }
            if tag == "transitionFilter" {
                ensure!(
                    media != Some(MediaType::Audio),
                    "visual filter requires visual media"
                );
                styles.filters.push(Filter::parse(child)?);
                continue;
            }
            if n.has_tag_name("smilText") && !matches!(tag, "animate" | "animateColor" | "set") {
                continue;
            }
            let target = child
                .attribute("attributeName")
                .context("missing animation attributeName")?;
            ensure!(
                tag != "animateColor" || target == "color",
                "animateColor requires a color target"
            );
            match target {
                "panZoom" if matches!(media, Some(MediaType::Video | MediaType::Image)) => continue,
                "soundLevel" | "soundAlign"
                    if matches!(media, Some(MediaType::Video | MediaType::Audio)) =>
                {
                    continue;
                }
                "mediaOpacity" if media != Some(MediaType::Audio) => styles
                    .opacity
                    .push(Track::parse(child, super::parse_opacity)?),
                "color" if n.has_tag_name("brush") => {
                    styles.color.push(Track::parse(child, color)?)
                }
                _ => bail!(
                    "unsupported animation target {target} on {}",
                    n.tag_name().name()
                ),
            }
        }
        if styles.filters.is_empty() && styles.opacity.is_empty() && styles.color.is_empty() {
            return Ok(None);
        }
        if !styles.color.is_empty() {
            styles.base = color(n.attribute("color").unwrap_or("transparent"))?;
        }
        // Later starts take precedence. For simultaneous starts, keep document order.
        styles.filters.sort_by_key(|f| f.progress.begin);
        Track::sort(&mut styles.opacity);
        Track::sort(&mut styles.color);
        Ok(Some(styles))
    }

    pub fn entrance(&self) -> Option<Tick> {
        let filter = self.filters.iter().rev().find(|f| f.progress.begin == 0)?;
        let track = &filter.progress;
        (!filter.out).then(|| (track.dur as f64 * track.count).ceil() as Tick)
    }

    // Later starts win, with document order breaking ties. Schedule the next
    // start even when the current filter is frozen or between discrete steps.
    pub fn filter(&self, time: Tick) -> (Option<Draw>, Option<Tick>) {
        let end = self.filters.partition_point(|f| f.progress.begin <= time);
        let wake = self.filters.get(end).map(|f| f.progress.begin - time);
        for f in self.filters[..end].iter().rev() {
            let track = &f.progress;
            if !track.freeze && (time - track.begin) as f64 / track.dur as f64 >= track.count {
                continue;
            }
            let ([p], next) = track.sample(time, [0.], |p| [p]);
            let mut draw = Draw::default();
            f.transition.render(&mut draw, p.clamp(0., 1.), f.out);
            return (Some(draw), wake.into_iter().chain(next).min());
        }
        (None, wake)
    }

    pub fn sample(&self, time: Tick, opacity: &mut Option<f32>) -> (Option<Color32>, Option<Tick>) {
        let ([level], mut wake) =
            Track::stack(&self.opacity, time, [opacity.unwrap_or(1.)], |v| [v]);
        *opacity = Some(level);
        let brush = if self.color.is_empty() {
            None
        } else {
            let rgba = |c: Color32| c.to_srgba_unmultiplied().map(f32::from);
            let (channels, next) = Track::stack(&self.color, time, rgba(self.base), rgba);
            if let Some(ms) = next {
                wake = Some(wake.map_or(ms, |old| old.min(ms)));
            }
            let [r, g, b, a] = channels.map(|x| x.round() as u8);
            Some(Color32::from_rgba_unmultiplied(r, g, b, a))
        };
        (brush, wake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn styles(s: &str) -> Styles {
        let doc = roxmltree::Document::parse(s).unwrap();
        Styles::parse(doc.root_element(), None).unwrap().unwrap()
    }

    #[test]
    fn set_temporarily_masks_concurrent_color_and_opacity() {
        let s = styles(
            r#"<brush color="red">
            <set attributeName="color" to="lime" begin="1s" end="1.25s"/>
            <animateColor attributeName="color" to="blue" dur="2s" fill="freeze"/>
            <animate attributeName="mediaOpacity" from="0%" to="1" dur="2s"/>
            <set attributeName="mediaOpacity" to="25%" begin="1s" dur="250ms"/>
            </brush>"#,
        );
        let sample = |time| {
            let mut opacity = Some(0.7);
            let (color, wake) = s.sample(time, &mut opacity);
            (color.unwrap(), opacity.unwrap(), wake)
        };
        assert_eq!(sample(500), (Color32::from_rgb(191, 0, 64), 0.25, Some(0)));
        assert_eq!(sample(1100).0, Color32::GREEN);
        assert_eq!(sample(1100).1, 0.25);
        assert_eq!(sample(1100).2, Some(150));
        assert_eq!(sample(1500), (Color32::from_rgb(64, 0, 191), 0.75, Some(0)));
        assert_eq!(sample(2000), (Color32::BLUE, 0.7, None));
    }

    #[test]
    fn same_begin_uses_document_order_and_to_uses_live_underlying_value() {
        let s = styles(
            r#"<img>
            <animate attributeName="mediaOpacity" from="0" to="100%" dur="2s"/>
            <animate attributeName="mediaOpacity" to="0" dur="2s"/>
            </img>"#,
        );
        let mut opacity = None;
        s.sample(1000, &mut opacity);
        assert_eq!(opacity, Some(0.25));
    }

    #[test]
    fn delayed_set_uses_deadlines_without_continuous_repaint() {
        let s = styles(
            r#"<video><set attributeName="mediaOpacity" to="0.2" begin="2s" end="4s"/></video>"#,
        );
        let sample = |t| {
            let mut opacity = Some(0.9);
            let (_, wake) = s.sample(t, &mut opacity);
            (opacity.unwrap(), wake)
        };
        assert_eq!(sample(0), (0.9, Some(2000)));
        assert_eq!(sample(3000), (0.2, Some(1000)));
        assert_eq!(sample(4000), (0.9, None));
    }

    #[test]
    fn multiple_splines_and_repeat_duration_freeze() {
        let s = styles(
            r#"<img><animate attributeName="mediaOpacity" calcMode="spline" values="0;1;0" keyTimes="0;0.5;1" keySplines="0,0,1,0;0 1 1 1" dur="2s" repeatDur="2500ms" fill="freeze"/></img>"#,
        );
        for (time, expected) in [
            (500, 0.125),
            (1000, 1.),
            (1500, 0.125),
            (2000, 0.),
            (3000, 0.125),
        ] {
            let mut opacity = None;
            let (_, wake) = s.sample(time, &mut opacity);
            assert!((opacity.unwrap() - expected).abs() < 0.00001);
            assert_eq!(wake.is_none(), time >= 2500);
        }
    }

    #[test]
    fn filter_defaults_repeats_and_freeze_follow_simple_time() {
        let s = styles(
            r#"<brush><transitionFilter type="fade" begin="1s" mode="out"
            from="0.25" by="0.5" calcMode="paced" repeatCount="1.5" fill="freeze"/></brush>"#,
        );
        assert_eq!(s.entrance(), None);
        assert_eq!(s.filter(0).1, Some(1000));
        assert!(s.filter(999).0.is_none());
        for (t, opacity, wake) in [
            (1000, 0.75, Some(0)),
            (1500, 0.5, Some(0)),
            (2000, 0.75, Some(0)),
            (2500, 0.5, None),
            (9000, 0.5, None),
        ] {
            let (draw, next) = s.filter(t);
            assert_eq!(draw.unwrap().opacity, opacity);
            assert_eq!(next, wake);
        }
    }

    #[test]
    fn inline_filter_overrides_and_resumes_discrete_track() {
        let s = styles(
            r#"<img><transitionFilter type="fade" values="0;0.5;1" from="ignored" by="ignored" dur="3s" calcMode="discrete"/>
        <transitionFilter type="fade" begin="500ms" dur="1s" from="1" to="0"/></img>"#,
        );
        assert_eq!(s.entrance(), Some(3000));
        let (d, w) = s.filter(0);
        assert_eq!(d.unwrap().opacity, 0.);
        assert_eq!(w, Some(500));
        assert_eq!(s.filter(750).0.unwrap().opacity, 0.75);
        assert_eq!(s.filter(1500).0.unwrap().opacity, 0.5);
        assert_eq!(s.filter(2000).0.unwrap().opacity, 1.);
        assert!(s.filter(3000).0.is_none());
    }

    #[test]
    fn inline_wipe_uses_animated_progress_and_repeated_geometry() {
        use eframe::egui::{Rect, pos2};
        let s = styles(
            r#"<brush><transitionFilter type="barWipe" horzRepeat="2"
        values="0;0.75;1" keyTimes="0;0.25;1"/></brush>"#,
        );
        let rect = Rect::from_min_max(pos2(0., 0.), pos2(200., 100.));
        let draw = s.filter(250).0.unwrap();
        let clips = draw.visible_rects(rect).collect::<Vec<_>>();
        assert_eq!(clips.len(), 2);
        assert_eq!(clips[0].width(), 75.);
        assert_eq!(clips[1].right(), 175.);
    }
}
