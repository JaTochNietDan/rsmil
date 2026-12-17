//! Simple-time keyframes shared by source cropping, media opacity and solid colors.
mod motion;
use crate::playlist::MediaType;
use crate::timing::{Tick, clock};
use crate::transition::{Draw, Transition};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::Color32;
pub(super) use motion::Motion;
use roxmltree::Node;

/// A sibling animation projected onto its target's active timeline.
#[derive(Clone, Copy)]
pub(crate) struct Window {
    pub begin: Tick,
    pub span: Option<Tick>,
    pub copy_delay: Tick,
    pub from_end: bool,
    pub end_offset: Option<Tick>,
    pub order: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct Animation<'a, 'i> {
    pub node: Node<'a, 'i>,
    pub window: Option<Window>,
}

impl<'a, 'i> std::ops::Deref for Animation<'a, 'i> {
    type Target = Node<'a, 'i>;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

pub(crate) fn children<'a, 'i>(
    n: Node<'a, 'i>,
    mut extra: Vec<Animation<'a, 'i>>,
) -> Result<Vec<Animation<'a, 'i>>> {
    for node in n.children().filter(crate::metadata::element) {
        if let Some(id) = node.attribute("targetElement") {
            ensure!(
                n.attribute("id")
                    .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
                    == Some(id),
                "nested animation must target its parent"
            );
        }
        extra.push(Animation { node, window: None });
    }

    Ok(extra)
}

#[derive(Clone)]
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

#[derive(Clone)]
pub(super) struct Track<T> {
    begin: Tick,
    anchor: Anchor,
    end_offset: Option<Tick>,
    order: u64,
    dur: Tick,
    copy_delay: Option<Tick>,
    count: f64,
    freeze: bool,
    discrete: bool,
    additive: bool,
    cumulative: bool,
    to_only: bool,
    from_by: bool,
    splines: Vec<Spline>,
    frames: Vec<(f64, Option<T>)>,
}

/// Nested tracks restart each iteration. Sibling tracks run on the
/// enclosing parallel group's clock, even for a late join or a natural loop.
#[derive(Clone, Copy)]
pub(crate) struct SampleTime {
    simple: Tick,
    iteration: Tick,
    held: Option<Tick>,
    duration: Tick,
}

impl SampleTime {
    pub fn new(simple: Tick, iteration: Tick) -> Self {
        Self {
            simple,
            iteration,
            held: None,
            duration: Tick::MAX,
        }
    }
    pub fn with_duration(mut self, duration: Tick) -> Self {
        self.duration = duration;
        self
    }

    pub(super) fn visual(v: crate::transition::Visual) -> Self {
        let mut time = Self::new(v.simple_time(), v.offset.saturating_sub(v.simple_offset));
        time.duration = v.active_duration;
        // Fill pins the media's own clock. A sibling can keep animating its
        // last frame until the parallel container releases the layer.
        if v.frozen_time.is_some() {
            time.held = Some(v.offset.saturating_add(v.elapsed()).max(time.active()));
        }
        time
    }

    fn active(self) -> Tick {
        self.held
            .unwrap_or_else(|| self.simple.saturating_add(self.iteration))
    }
}

impl From<Tick> for SampleTime {
    fn from(simple: Tick) -> Self {
        Self::new(simple, 0)
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Anchor {
    Iteration,
    Start,
    End,
}

#[derive(Clone, Copy)]
pub(super) struct Sample {
    at: Tick,
    dur: Tick,
    count: f64,
}

// Each anchor has a sorted run. Merge only visible tracks, without
// rebuilding the stack when a loop starts or a decoder reports its end.
#[derive(Clone)]
struct Layers {
    runs: [std::ops::Range<usize>; 3],
    order: Vec<usize>,
}

impl Layers {
    fn pop(&mut self, key: impl Fn(usize) -> (Tick, u64), reverse: bool) -> Option<usize> {
        let mut best = None;
        for (i, r) in self.runs.iter().enumerate() {
            if r.is_empty() {
                continue;
            }
            let index = if reverse { r.end - 1 } else { r.start };
            if best.is_none_or(|(_, prev)| {
                if reverse {
                    key(index) > key(prev)
                } else {
                    key(index) < key(prev)
                }
            }) {
                best = Some((i, index));
            }
        }
        let r = &mut self.runs[best?.0];
        let slot = if reverse { r.next_back() } else { r.next() }?;
        Some(self.order.get(slot).copied().unwrap_or(slot))
    }
}

enum Source<T> {
    Attribute(Option<T>),
    Filter(T, T),
    Motion {
        frames: Vec<Option<T>>,
        times: Option<Vec<f64>>,
    },
}

impl<T: Copy> Track<T> {
    pub fn parse(n: Animation, parse: impl Fn(&str) -> Result<T>) -> Result<Self> {
        Self::parse_inner(n, parse, Source::Attribute(None))
    }

    pub(super) fn parse_delta(
        n: Animation,
        parse: impl Fn(&str) -> Result<T>,
        delta: impl Fn(&str) -> Result<T>,
    ) -> Result<Self> {
        let offset = if !n.has_attribute("values") && !n.has_attribute("to") {
            n.attribute("by").map(|s| delta(s.trim())).transpose()?
        } else {
            None
        };
        Self::parse_inner(n, parse, Source::Attribute(offset))
    }

    fn parse_inner(
        n: Animation,
        parse: impl Fn(&str) -> Result<T>,
        source: Source<T>,
    ) -> Result<Self> {
        let filter = matches!(source, Source::Filter(..));
        let motion = matches!(source, Source::Motion { .. });
        let set = n.has_tag_name("set");
        ensure!(
            (motion || filter || matches!(n.tag_name().name(), "animate" | "animateColor" | "set"))
                && n.tag_name().namespace() == n.parent_element().unwrap().tag_name().namespace()
                && !n.children().any(|c| crate::metadata::element(&c)
                    || c.is_text() && !c.text().unwrap_or_default().trim().is_empty()),
            "expected an empty animation element"
        );
        if set {
            ensure!(
                !["values", "from", "by", "keyTimes", "calcMode", "keySplines"]
                    .iter()
                    .any(|key| n.has_attribute(*key)),
                "set only supports to"
            );
        }
        crate::playlist::attributes(
            n.node,
            if motion {
                &[
                    "targetElement",
                    "values",
                    "from",
                    "to",
                    "by",
                    "path",
                    "additive",
                    "accumulate",
                    "begin",
                    "dur",
                    "repeat",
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
                    "targetElement",
                    "values",
                    "from",
                    "to",
                    "by",
                    "begin",
                    "dur",
                    "repeat",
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
                    "targetElement",
                    "attributeName",
                    "by",
                    "additive",
                    "accumulate",
                    "values",
                    "from",
                    "to",
                    "begin",
                    "dur",
                    "repeat",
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
        let begin = match n.window {
            Some(w) => w.begin,
            None => clock(n.attribute("begin").unwrap_or("0"))?,
        };
        let mut dur = match n.attribute("dur") {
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
        let mut end_span = if let Some(w) = n.window {
            w.span
        } else {
            n.attribute("end")
                .filter(|v| *v != "indefinite")
                .map(clock)
                .transpose()?
                .map(|end| end - begin)
        };
        let mut copy_delay = None;
        if let Some(copies) = crate::timing::legacy_repeat(n.node)? {
            if let Some(span) = end_span.take() {
                ensure!(span > 0, "animation end must follow begin");
                dur = dur.min(span);
            }
            count = copies.unwrap_or(f64::INFINITY);
            if (count > 1. && dur != Tick::MAX) || n.window.is_some_and(|w| w.end_offset.is_some())
            {
                // A sibling's projected begin is relative to the target, not
                // the delay between copies in the enclosing time container.
                copy_delay = Some(n.window.map_or(begin, |w| w.copy_delay));
            }
        }
        let repeat_span = repeat_dur
            .filter(|v| *v != "indefinite")
            .map(clock)
            .transpose()?;
        for span in [repeat_span, end_span].into_iter().flatten() {
            ensure!(span > 0, "animation end must follow begin");
            count = count.min(span as f64 / dur as f64);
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
        let pair = !filter && !set && !n.has_attribute("path") && !n.has_attribute("values");
        let by = pair && !n.has_attribute("to") && n.has_attribute("by");
        let to_only = pair && !n.has_attribute("from") && n.has_attribute("to");
        let numeric = !set && !filter && n.attribute("attributeName") != Some("soundAlign");
        ensure!(!by || numeric, "by requires a numeric target");
        let additive = numeric
            && !to_only
            && match n.attribute("additive").unwrap_or("replace") {
                "sum" => true,
                "replace" => by && !n.has_attribute("from"),
                _ => bail!("invalid additive mode"),
            };
        let cumulative = numeric
            && !to_only
            && match n.attribute("accumulate").unwrap_or("none") {
                "sum" => true,
                "none" => false,
                _ => bail!("invalid accumulate mode"),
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
            let to = if let Source::Attribute(Some(value)) = source {
                value
            } else {
                parse(
                    n.attribute("to")
                        .or_else(|| n.attribute("by"))
                        .context("animation requires values, to or by")?
                        .trim(),
                )?
            };
            if set || (to_only && discrete) {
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
            anchor: match n.window {
                None => Anchor::Iteration,
                Some(w) if w.from_end => Anchor::End,
                Some(_) => Anchor::Start,
            },
            end_offset: n.window.and_then(|w| w.end_offset),
            order: n.window.map_or(u64::from(n.id().get()) << 32, |w| w.order),
            dur,
            copy_delay,
            count,
            freeze,
            discrete,
            additive,
            cumulative,
            to_only: to_only && !discrete,
            from_by: by && !motion,
            frames: times.into_iter().zip(values).collect(),
        })
    }

    pub fn sort(tracks: &mut [Self]) {
        tracks.sort_unstable_by_key(Self::key);
    }

    pub(super) fn key(&self) -> (bool, Anchor, Tick, u64) {
        (
            self.copy_delay.is_none(),
            self.anchor,
            self.begin,
            self.order,
        )
    }

    fn layers<R>(
        items: &[R],
        time: SampleTime,
        track: impl Fn(&R) -> &Self,
    ) -> (Layers, Option<Tick>) {
        // A new legacy copy can overtake other effects in the same
        // stack. Only these stacks need to recompute their order.
        if items.first().is_some_and(|r| track(r).copy_delay.is_some()) {
            let mut order = Vec::new();
            let mut wake = None;
            // Small stacks can merge one track per run without allocating
            // an index buffer on each audio or visual sample.
            let mut runs = [0..0, 0..0, 0..0];
            for (i, item) in items.iter().enumerate() {
                let t = track(item);
                if t.anchor == Anchor::End && time.duration == Tick::MAX {
                    continue;
                }
                let at = t.local_time(time.active(), time);
                let elapsed = at.saturating_sub(t.begin);
                if elapsed >= 0 {
                    if items.len() <= runs.len() {
                        runs[i] = i..i + 1;
                    } else {
                        order.push(i);
                    }
                }
                if t.anchor == Anchor::Iteration && time.held.is_some() {
                    continue;
                }
                let next = if elapsed < 0 {
                    Some(elapsed.saturating_neg())
                } else {
                    t.copy_at(elapsed, time).1
                };
                wake = wake.into_iter().chain(next).min();
            }
            if !order.is_empty() {
                order.sort_unstable_by_key(|&i| track(&items[i]).priority(time));
                runs[0] = 0..order.len();
            }
            return (Layers { runs, order }, wake);
        }
        let split = items.partition_point(|r| track(r).anchor == Anchor::Iteration);
        let exit = if items.last().is_some_and(|r| track(r).anchor == Anchor::End) {
            items.partition_point(|r| track(r).anchor != Anchor::End)
        } else {
            items.len()
        };
        let mut wake = None;
        let mut run = |range: std::ops::Range<usize>, now: Tick, running: bool| {
            let group = &items[range.clone()];
            let count = group.partition_point(|r| track(r).begin <= now);
            if running && let Some(next) = group.get(count) {
                wake = wake
                    .into_iter()
                    .chain(Some(track(next).begin.saturating_sub(now)))
                    .min();
            }
            range.start..range.start + count
        };
        let runs = [
            run(0..split, time.simple, time.held.is_none()),
            run(split..exit, time.active(), true),
            if time.duration == Tick::MAX {
                0..0
            } else {
                run(
                    exit..items.len(),
                    time.active().saturating_sub(time.duration),
                    true,
                )
            },
        ];
        (
            Layers {
                runs,
                order: Vec::new(),
            },
            wake,
        )
    }

    fn priority(&self, time: SampleTime) -> (Tick, u64) {
        let origin = match self.anchor {
            Anchor::Iteration => time.iteration,
            Anchor::Start => 0,
            Anchor::End => time.duration,
        };
        let elapsed = self
            .local_time(time.active(), time)
            .saturating_sub(self.begin);
        (
            origin
                .saturating_add(self.begin)
                .saturating_add(self.copy_at(elapsed, time).0),
            self.order,
        )
    }

    // Return the current copy's start and the time until the next start.
    // No expansion, including for an indefinite repeat or a late join.
    fn copy_at(&self, elapsed: Tick, time: SampleTime) -> (Tick, Option<Tick>) {
        let Some(delay) = self.copy_delay else {
            return (0, None);
        };
        let period = self.dur.min(self.measured_span(time).unwrap_or(Tick::MAX));
        if period <= 0 || period == Tick::MAX {
            return (0, None);
        }
        let cycle = period.saturating_add(delay);
        let index = (elapsed.max(0) / cycle).min((self.count as Tick) - 1);
        let start = index * cycle;
        let wake = (index + 1 < self.count as Tick).then(|| cycle - (elapsed - start));
        (start, wake)
    }

    fn measured_span(&self, time: SampleTime) -> Option<Tick> {
        let offset = self.end_offset?;
        (time.duration != Tick::MAX).then(|| {
            time.duration
                .saturating_add(offset)
                .saturating_sub(self.begin)
        })
    }

    fn local_time(&self, active: Tick, time: SampleTime) -> Tick {
        match self.anchor {
            Anchor::Iteration => active.saturating_sub(time.iteration).min(time.simple),
            Anchor::Start => active,
            Anchor::End => active.saturating_sub(time.duration),
        }
    }

    fn moment(&self, active: Tick, time: SampleTime) -> Option<Sample> {
        let mut at = self.local_time(active, time);
        if at < self.begin {
            return None;
        }
        let mut dur = self.dur;
        let mut count = self.count;
        if let Some(span) = self.measured_span(time) {
            if span <= 0 {
                return None;
            }
            if self.copy_delay.is_some() {
                dur = dur.min(span);
            } else {
                count = count.min(span as f64 / dur as f64);
            }
        }
        if self.copy_delay.is_some() {
            at -= self.copy_at(at.saturating_sub(self.begin), time).0;
            count = 1.;
        }
        (self.freeze || (at.saturating_sub(self.begin) as f64 / dur as f64) < count)
            .then_some(Sample { at, dur, count })
    }

    fn iteration(&self, sample: Sample) -> f32 {
        if !self.cumulative {
            return 0.;
        }
        let completed = sample.at.saturating_sub(self.begin) / sample.dur;
        (completed as f64).min(sample.count.ceil() - 1.) as f32
    }

    // First find the last replacement. Frozen to-animations capture their
    // underlying stack at the freeze instant, including on a late join.
    pub(super) fn compose<R, V>(
        tracks: &[R],
        time: SampleTime,
        mut base: V,
        track: impl Fn(&R) -> &Self,
        mut sample: impl FnMut(&R, Sample, V) -> (V, Option<Tick>),
    ) -> (V, Option<Tick>) {
        let (mut layers, mut wake) = Self::layers(tracks, time, &track);
        let key = |i: usize| track(&tracks[i]).priority(time);
        let mut remaining = layers.clone();
        let mut at = time.active();
        let mut snapshots = Vec::new();
        while let Some(i) = remaining.pop(key, true) {
            let t = track(&tracks[i]);
            let Some(local) = t.moment(at, time) else {
                continue;
            };
            let done = local.at.saturating_sub(t.begin) as f64 / local.dur as f64 >= local.count;
            if t.to_only && done && local.count.fract() != 0. {
                snapshots.push((i, at));
                at = t
                    .priority(time)
                    .0
                    .saturating_add((local.dur as f64 * local.count).round() as Tick);
            } else if !t.additive && (!t.to_only || done) {
                for (run, left) in layers.runs.iter_mut().zip(remaining.runs.iter()) {
                    run.start = left.end;
                }
                break;
            }
        }
        while let Some(i) = layers.pop(key, false) {
            if snapshots.last().is_some_and(|&(index, _)| index == i) {
                at = snapshots.pop().unwrap().1;
            }
            let r = &tracks[i];
            let t = track(r);
            let Some(local) = t.moment(at, time) else {
                continue;
            };
            let (value, next) = sample(r, local, base);
            base = value;
            if snapshots.is_empty() && (t.anchor != Anchor::Iteration || time.held.is_none()) {
                wake = wake.into_iter().chain(next).min();
            }
        }
        (base, wake)
    }

    pub fn stack<const N: usize>(
        tracks: &[Self],
        time: impl Into<SampleTime>,
        base: [f32; N],
        resolve: impl Fn(T) -> [f32; N],
    ) -> ([f32; N], Option<Tick>) {
        Self::compose(
            tracks,
            time.into(),
            base,
            |t| t,
            |t, at, underlying| t.evaluate(at, underlying, &resolve),
        )
    }

    pub(super) fn evaluate<const N: usize>(
        &self,
        at: Sample,
        underlying: [f32; N],
        resolve: impl Fn(T) -> [f32; N],
    ) -> ([f32; N], Option<Tick>) {
        let (mut value, wake) = self.sample(at, underlying, &resolve);
        if self.cumulative {
            let endpoint = self.frame(self.frames.len() - 1, underlying, &resolve);
            let repeats = self.iteration(at);
            for (v, last) in value.iter_mut().zip(endpoint) {
                *v += last * repeats;
            }
        }
        if self.additive {
            for (v, lower) in value.iter_mut().zip(underlying) {
                *v += lower;
            }
        }
        (value, wake)
    }

    fn frame<const N: usize>(
        &self,
        i: usize,
        base: [f32; N],
        resolve: impl Fn(T) -> [f32; N],
    ) -> [f32; N] {
        let mut value = self.frames[i]
            .1
            .map_or(if self.from_by { [0.; N] } else { base }, &resolve);
        // Keep relative lengths unresolved until source dimensions are known.
        if self.from_by
            && i == 1
            && let Some(from) = self.frames[0].1
        {
            for (v, start) in value.iter_mut().zip(resolve(from)) {
                *v += start;
            }
        }
        value
    }

    fn sample<const N: usize>(
        &self,
        Sample {
            at: time,
            dur,
            count,
        }: Sample,
        base: [f32; N],
        resolve: impl Fn(T) -> [f32; N],
    ) -> ([f32; N], Option<Tick>) {
        let value = |i| self.frame(i, base, &resolve);
        if time < self.begin {
            return (base, Some(self.begin - time));
        }
        let elapsed = time.saturating_sub(self.begin);
        let cycles = elapsed as f64 / dur as f64;
        let done = cycles >= count;
        if done && !self.freeze {
            return (base, None);
        }
        if self.frames.len() == 1 {
            let wake = if self.cumulative && !done && cycles.floor() + 1. < count {
                Some(dur - elapsed % dur)
            } else if done
                || self.freeze
                || count.is_infinite()
                || (dur == Tick::MAX && count >= 1.)
            {
                None
            } else {
                Some(((count - cycles) * dur as f64).ceil().max(1.) as Tick)
            };
            return (value(0), wake);
        }
        let phase = if done {
            if count.fract() == 0. {
                1.
            } else {
                count.fract()
            }
        } else {
            (elapsed % dur) as f64 / dur as f64
        };
        let next = self.frames.partition_point(|(t, _)| *t <= phase);
        let start = self.frames[next - 1].0;
        let mut result = value(next - 1);
        let mut wake = None;
        if !done {
            let until = self.frames.get(next).map_or(1., |p| p.0) - phase;
            wake = Some((until.min(count - cycles) * dur as f64).ceil().max(1.) as Tick);
        }
        if !self.discrete
            && let Some((end, _)) = self.frames.get(next)
        {
            let progress = ((phase - start) / (end - start)) as f32;
            let progress = self
                .splines
                .get(next - 1)
                .map_or(progress, |curve| curve.ease(progress));
            let target = value(next);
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

pub(super) struct Filter {
    transition: Transition,
    out: bool,
    progress: Track<f32>,
}

impl Filter {
    pub(super) fn audio(children: &[Animation]) -> Result<Vec<Self>> {
        let mut filters = children
            .iter()
            .copied()
            .filter(|c| {
                c.has_tag_name("transitionFilter")
                    && matches!(c.attribute("type"), Some("audioFade" | "audioVisualFade"))
            })
            .map(Self::parse)
            .collect::<Result<Vec<_>>>()?;
        filters.sort_unstable_by_key(|f| f.progress.key());
        Ok(filters)
    }

    fn active(filters: &[Self], time: SampleTime) -> (Option<(&Self, f32)>, Option<Tick>) {
        let (mut layers, wake) = Track::layers(filters, time, |f| &f.progress);
        while let Some(i) = layers.pop(|i| filters[i].progress.priority(time), true) {
            let f = &filters[i];
            if let Some(local) = f.progress.moment(time.active(), time) {
                let ([p], next) = f.progress.sample(local, [0.], |p| [p]);
                let p = p.clamp(0., 1.);
                let next =
                    next.filter(|_| f.progress.anchor != Anchor::Iteration || time.held.is_none());
                return (Some((f, p)), wake.into_iter().chain(next).min());
            }
        }
        (None, wake)
    }

    pub(super) fn gain(filters: &[Self], time: SampleTime) -> Option<f64> {
        let (f, p) = Self::active(filters, time).0?;
        Some(f64::from(if f.out { 1. - p } else { p }))
    }

    fn parse(n: Animation) -> Result<Self> {
        let transition =
            Transition::parse(n.node)?.context("unsupported inline transition pattern")?;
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

fn sample_color(
    tracks: &[Track<Color32>],
    time: SampleTime,
    base: Color32,
) -> (Color32, Option<Tick>) {
    let rgba = |c: Color32| c.to_srgba_unmultiplied().map(f32::from);
    let (channels, wake) = Track::stack(tracks, time, rgba(base), rgba);
    let [r, g, b, a] = channels.map(|x| x.round() as u8);
    (Color32::from_rgba_unmultiplied(r, g, b, a), wake)
}

impl Styles {
    pub fn parse(
        n: Node,
        media: Option<MediaType>,
        children: &[Animation],
    ) -> Result<Option<Self>> {
        let mut styles = Self::default();
        for &child in children {
            let tag = child.tag_name().name();
            if tag == "animateMotion" || crate::area::is_area(child.node) {
                continue;
            }
            if tag == "transitionFilter" {
                let filter = Filter::parse(child)?;
                if media == Some(MediaType::Audio) {
                    ensure!(
                        filter.transition.audio(),
                        "visual filter requires visual media"
                    );
                } else if filter.transition.visual() {
                    styles.filters.push(filter);
                } else {
                    ensure!(
                        media == Some(MediaType::Video),
                        "audio filter requires audio or video"
                    );
                }
                continue;
            }
            if n.has_tag_name("smilText") && !matches!(tag, "animate" | "animateColor" | "set") {
                continue;
            }
            let target = child
                .attribute("attributeName")
                .context("missing animation attributeName")?;
            if Motion::target(target) {
                continue;
            }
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
                "mediaOpacity" if media != Some(MediaType::Audio) => styles.opacity.push(
                    Track::parse_delta(child, super::parse_opacity, |v| {
                        match v.strip_prefix('-') {
                            Some(x) => Ok(-super::parse_opacity(x)?),
                            None => super::parse_opacity(v),
                        }
                    })?,
                ),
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
            styles.base = color(
                n.attribute("color")
                    .filter(|v| !crate::state::template::dynamic(v))
                    .unwrap_or("transparent"),
            )?;
        }
        // Later starts take precedence. For simultaneous starts, keep document order.
        styles.filters.sort_unstable_by_key(|f| f.progress.key());
        Track::sort(&mut styles.opacity);
        Track::sort(&mut styles.color);
        Ok(Some(styles))
    }

    pub fn entrance(&self) -> Option<Tick> {
        let filter = self
            .filters
            .iter()
            .filter(|f| f.progress.begin == 0 && f.progress.anchor != Anchor::End)
            .max_by_key(|f| f.progress.order)?;
        let track = &filter.progress;
        (!filter.out).then(|| (track.dur as f64 * track.count).ceil() as Tick)
    }

    // Later starts win, with document order breaking ties. Schedule the next
    // start even when the current filter is frozen or between discrete steps.
    pub fn filter(&self, time: impl Into<SampleTime>) -> (Option<Draw>, Option<Tick>) {
        let (active, wake) = Filter::active(&self.filters, time.into());
        (
            active.map(|(f, p)| {
                let mut draw = Draw::default();
                f.transition.render(&mut draw, p, f.out);
                draw
            }),
            wake,
        )
    }

    #[cfg(test)]
    pub fn sample(&self, time: Tick, opacity: &mut Option<f32>) -> (Option<Color32>, Option<Tick>) {
        self.sample_with_base(time.into(), opacity, None)
    }
    pub fn sample_with_base(
        &self,
        time: SampleTime,
        opacity: &mut Option<f32>,
        brush_base: Option<Color32>,
    ) -> (Option<Color32>, Option<Tick>) {
        let ([level], mut wake) =
            Track::stack(&self.opacity, time, [opacity.unwrap_or(1.)], |v| [v]);
        *opacity = Some(level.clamp(0., 1.));
        let brush = if self.color.is_empty() {
            None
        } else {
            let (color, next) = sample_color(&self.color, time, brush_base.unwrap_or(self.base));
            if let Some(ms) = next {
                wake = Some(wake.map_or(ms, |old| old.min(ms)));
            }
            Some(color)
        };
        (brush, wake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn styles(s: &str) -> Styles {
        let doc = roxmltree::Document::parse(s).unwrap();
        Styles::parse(
            doc.root_element(),
            None,
            &children(doc.root_element(), vec![]).unwrap(),
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn legacy_set_restarts_above_a_later_effect_and_wakes_through_gaps() {
        let s = styles(
            r#"<img>
            <set attributeName="mediaOpacity" begin="200ms" end="500ms" repeat="3" to="0.25"/>
            <set attributeName="mediaOpacity" begin="400ms" dur="800ms" to="0.5"/>
        </img>"#,
        );
        for (t, expected, next) in [
            (0, 1., Some(200)),
            (200, 0.25, Some(200)),
            (400, 0.5, Some(300)),
            (700, 0.25, Some(300)),
            (1000, 0.5, Some(200)),
            (1200, 0.25, Some(300)),
            (1500, 1., None),
        ] {
            let mut opacity = Some(1.);
            let (_, wake) = s.sample(t, &mut opacity);
            assert_eq!((opacity, wake), (Some(expected), next), "at {t}");
        }
    }

    #[test]
    fn legacy_copies_reset_accumulation_and_freeze_between_iterations() {
        let s = styles(
            r#"<img>
            <animate attributeName="mediaOpacity" from="0" to="0.5" dur="800ms" begin="200ms"
                repeat="indefinite" accumulate="sum" fill="freeze"/>
        </img>"#,
        );
        for (t, expected, next) in [
            (600, 0.25, 0),
            (1000, 0.5, 200),
            (1200, 0., 0),
            (86_400_150, 0.5, 50),
            (86_400_600, 0.25, 0),
        ] {
            let mut opacity = Some(1.);
            let (_, wake) = s.sample(t, &mut opacity);
            assert_eq!((opacity, wake), (Some(expected), Some(next)), "at {t}");
        }
    }

    #[test]
    fn legacy_restarts_reorder_large_mixed_stacks() {
        let s = styles(
            r#"<img>
            <set attributeName="mediaOpacity" begin="100ms" dur="400ms" repeat="3" to="0.1"/>
            <set attributeName="mediaOpacity" begin="200ms" dur="2s" to="0.2"/>
            <set attributeName="mediaOpacity" begin="300ms" dur="2s" to="0.3"/>
            <set attributeName="mediaOpacity" begin="400ms" dur="2s" to="0.4"/>
            <set attributeName="mediaOpacity" begin="750ms" dur="100ms" to="0.5"/>
        </img>"#,
        );
        for (time, expected) in [
            (450, 0.4),
            (600, 0.1),
            (750, 0.5),
            (900, 0.1),
            (1000, 0.4),
            (1100, 0.1),
            (1500, 0.4),
        ] {
            let mut opacity = None;
            s.sample(time, &mut opacity);
            assert_eq!(opacity, Some(expected), "at {time}");
        }
    }

    #[test]
    fn modern_animation_repeats_override_legacy_attributes() {
        let s = styles(
            r#"<img>
            <set attributeName="mediaOpacity" begin="200ms" dur="300ms" repeat="bad" repeatCount="2" to="0.25"/>
        </img>"#,
        );
        for (t, expected) in [(500, 0.25), (799, 0.25), (800, 1.)] {
            let mut opacity = Some(1.);
            s.sample(t, &mut opacity);
            assert_eq!(opacity, Some(expected));
        }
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
    fn frozen_inline_matrix_filter_preserves_reversed_exit() {
        use eframe::egui::{Rect, pos2};
        let s = styles(
            r#"<brush><transitionFilter type="snakeWipe" subtype="topLeftVertical"
        direction="reverse" mode="out" dur="1s" from="0" to="0.25" fill="freeze"/></brush>"#,
        );
        let rect = Rect::from_min_max(pos2(0., 0.), pos2(80., 80.));
        let draw = s.filter(1500).0.unwrap();
        assert_eq!(
            draw.visible_rects(rect).collect::<Vec<_>>(),
            [Rect::from_min_max(pos2(0., 0.), pos2(60., 80.))]
        );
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

    #[test]
    fn sum_combines_live_tracks_and_clamps_after_composition() {
        let s = styles(
            r#"<brush color="red">
            <animate attributeName="mediaOpacity" from="0.5" to="1" dur="2s"/>
            <animate attributeName="mediaOpacity" values="0.5" additive="sum" dur="2s"/>
            <animate attributeName="mediaOpacity" by="-75%" dur="2s" additive="replace"/>
            <animateColor attributeName="color" from="black" by="lime" dur="2s" additive="sum"/>
        </brush>"#,
        );
        let mut opacity = Some(0.2);
        let (c, w) = s.sample(1000, &mut opacity);
        assert_eq!(opacity, Some(0.875));
        assert_eq!(c, Some(Color32::from_rgb(255, 128, 0)));
        assert_eq!(w, Some(0));
        let mut opacity = Some(0.2);
        s.sample(2000, &mut opacity);
        assert_eq!(opacity, Some(0.2));
    }

    #[test]
    fn frozen_to_snapshots_underlying_timeline_even_on_late_join() {
        let s = styles(
            r#"<img>
            <animate attributeName="mediaOpacity" from="0" to="1" dur="4s"/>
            <animate attributeName="mediaOpacity" to="1" dur="2s" repeatCount="0.5" fill="freeze" additive="sum" accumulate="sum"/>
            <animate attributeName="mediaOpacity" by="0.25" begin="2s" dur="1s"/>
        </img>"#,
        );
        for (t, v, w) in [
            (3500, 0.625, None),
            (1000, 0.625, Some(1000)),
            (2500, 0.75, Some(0)),
        ] {
            let mut opacity = None;
            let (_, wake) = s.sample(t, &mut opacity);
            assert_eq!((opacity, wake), (Some(v), w));
        }
    }

    #[test]
    fn cumulative_relative_envelope_and_discrete_to() {
        let s = styles(
            r#"<img>
            <animate attributeName="mediaOpacity" from="0.125" by="0.125" dur="1s" repeatCount="2.5" fill="freeze" accumulate="sum"/>
            <animate attributeName="mediaOpacity" to="0.25" calcMode="discrete" begin="3s" dur="1s"/>
        </img>"#,
        );
        for (t, v) in [
            (0, 0.125),
            (1000, 0.375),
            (1500, 0.4375),
            (2500, 0.6875),
            (3000, 0.25),
            (4000, 0.6875),
        ] {
            let mut opacity = None;
            s.sample(t, &mut opacity);
            assert_eq!(opacity, Some(v));
        }
    }

    #[test]
    fn constant_cumulative_values_wake_only_on_iteration_boundaries() {
        let s = styles(
            r#"<img><animate attributeName="mediaOpacity" values="0.25" accumulate="sum" dur="1s" repeatCount="3" fill="freeze"/></img>"#,
        );
        for (t, v, w) in [
            (500, 0.25, Some(500)),
            (1000, 0.5, Some(1000)),
            (2000, 0.75, None),
            (3000, 0.75, None),
        ] {
            let mut opacity = None;
            let (_, wake) = s.sample(t, &mut opacity);
            assert_eq!((opacity, wake), (Some(v), w));
        }
    }
}
