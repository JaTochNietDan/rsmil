//! Event-sensitive links. Plans are immutable. Each iteration
//! owns only its current interval and outstanding begin/end instances.
use crate::{
    playlist::Restart,
    timing::{DurationSpec, Event, Input, Point, Tick, Time, TimeBase},
};
use anyhow::{Result, bail, ensure};
use roxmltree::{Node, NodeId};
use std::collections::{BTreeSet, HashMap, HashSet};

pub fn uses(n: Node) -> bool {
    ["begin", "end"]
        .into_iter()
        .filter_map(|key| n.attribute(key))
        .flat_map(crate::timing::values)
        .any(|s| {
            let reference = matches!(crate::timing::reference_value(s.trim()),
                Ok(Some((_,point,_))) if n.has_tag_name("a") || matches!(point,Point::Event(_)));
            s.starts_with("accesskey(")
                || s.starts_with("wallclock(")
                || reference
                || s.contains(".stateChange(")
                || [
                    "activateEvent",
                    "inBoundsEvent",
                    "outOfBoundsEvent",
                    "focusInEvent",
                    "focusOutEvent",
                ]
                .iter()
                .any(|e| {
                    s.rsplit_once(e).is_some_and(|(prefix, tail)| {
                        (prefix.is_empty() || prefix.ends_with('.'))
                            && (tail.trim().is_empty() || tail.trim_start().starts_with(['+', '-']))
                    })
                })
        })
}

struct Follower {
    // Relative to the slice immediately after the source clock.
    target: usize,
    end: bool,
    point: Point,
    offset: Tick,
}

enum Source {
    Fixed(super::Windows, Option<usize>),
    Live(usize),
}

#[derive(Default)]
pub struct Siblings<'a> {
    observed: HashSet<String>,
    earlier: HashMap<&'a str, Source>,
    plans: Vec<Plan>,
    upstream: Vec<Vec<(usize, bool)>>,
}

impl<'a> Siblings<'a> {
    pub fn new(parent: Node) -> Self {
        let observed = parent
            .children()
            .filter(|&n| super::is_area(n))
            .flat_map(|n| {
                ["begin", "end"]
                    .into_iter()
                    .filter_map(move |key| n.attribute(key))
            })
            .flat_map(crate::timing::values)
            .filter_map(|value| match crate::timing::reference_value(value.trim()) {
                Ok(Some((id, Point::Event(_), _))) => Some(id),
                _ => None,
            })
            .collect();
        Self {
            observed,
            ..Self::default()
        }
    }

    pub fn add(
        &mut self,
        n: Node<'a, '_>,
        area: &super::Area,
        parse: impl FnMut(&str) -> Result<Time>,
    ) -> Result<()> {
        let id = n
            .attribute("id")
            .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")));
        let source = if area.event_timed {
            let index = self.plans.len();
            self.upstream.push(vec![]);
            let plan = Plan::parse(n, Some(self), parse)?;
            self.plans.push(plan);
            Source::Live(index)
        } else {
            // Static geometry and automatic cues keep their compiled windows.
            // Only a referenced event source needs an observation clock.
            let observer = if id.is_some_and(|name| self.observed.contains(name)) {
                let index = self.plans.len();
                self.upstream.push(vec![]);
                let mut plan = Plan::base(n)?;
                plan.manual = false;
                plan.cue = false;
                plan.indefinite_end = true;
                if crate::timing::legacy_repeat(n)?.is_some() {
                    plan.duration.dur = area.windows.first().map(|w| w.cycle);
                    plan.duration.repetitions = None;
                    plan.duration.max = Tick::MAX;
                }
                for window in area.windows.iter() {
                    plan.fixed.push((false, window.begin));
                    if window.end != Tick::MAX {
                        plan.fixed.push((true, window.end));
                    }
                }
                self.plans.push(plan);
                Some(index)
            } else {
                None
            };
            Source::Fixed(area.windows.clone(), observer)
        };
        if let Some(id) = id {
            self.earlier.insert(id, source);
        }
        Ok(())
    }

    fn resolve(&mut self, plan: &mut Plan, value: &str, end: bool) -> Result<bool> {
        let Some((id, point, offset)) = crate::timing::reference_value(value.trim())? else {
            return Ok(false);
        };
        let Some(source) = self.earlier.get(id.as_str()) else {
            return Ok(false);
        };
        match source {
            Source::Fixed(windows, _) if !matches!(point, Point::Event(_)) => {
                for window in windows.iter() {
                    let at = match point {
                        Point::Begin => window.begin,
                        _ => window.end,
                    };
                    if at != Tick::MAX {
                        plan.fixed.push((end, at.saturating_add(offset)));
                    }
                }
            }
            Source::Fixed(_, None) => anyhow::bail!("missing hotspot event clock"),
            Source::Live(i) | Source::Fixed(_, Some(i)) => {
                let target = self.plans.len() - i - 1;
                let source = &mut self.plans[*i];
                let list = if matches!(point, Point::Event(Event::Repeat(_))) {
                    &mut source.repeats
                } else {
                    &mut source.followers
                };
                list.push(Follower {
                    target,
                    end,
                    point,
                    offset,
                });
                self.upstream.last_mut().unwrap().push((*i, end));
                plan.indefinite_end |= end;
            }
        }
        Ok(true)
    }

    pub fn finish(mut self, sources: &mut HashSet<(NodeId, NodeId)>) -> Result<Vec<Plan>> {
        // A traversal triggered through a chain must not relaunch any
        // media source of that chain, including via a computed href.
        let mut dependencies: Vec<HashSet<NodeId>> = Vec::new();
        let mut count = 0;
        for (plan, parents) in self.plans.iter_mut().zip(self.upstream) {
            let mut ids = HashSet::new();
            for &(trigger, end, _) in &plan.triggers {
                if let Input::Boundary(id, _) = trigger {
                    ids.insert(id);
                    if !end && !plan.manual {
                        sources.insert((plan.node, id));
                    }
                }
            }
            for (parent, end) in parents {
                for &id in &dependencies[parent] {
                    ids.insert(id);
                    if !end && !plan.manual {
                        sources.insert((plan.node, id));
                    }
                }
            }
            count += ids.len();
            ensure!(count <= 65536, "too many automatic link dependencies");
            dependencies.push(ids);
            plan.followers
                .sort_unstable_by_key(Follower::deadline_offset);
        }
        Ok(self.plans)
    }
}

impl Follower {
    fn deadline_offset(&self) -> Tick {
        match self.point {
            Point::Begin | Point::Event(Event::Begin) => Tick::MIN,
            Point::End => self.offset.min(0),
            _ => 0,
        }
    }
}

// Calendar deadlines stay in document time. A suspended media clock
// changes the conversion to local time on resume, never the deadline.
struct Calendar {
    base: TimeBase,
    begins: Vec<Tick>,
    ends: Vec<Tick>,
}

pub struct Plan {
    pub node: NodeId,
    parent: bool,
    pub manual: bool,
    pub cue: bool,
    pub triggers: Vec<(Input, bool, Tick)>,
    pub(crate) fixed: Vec<(bool, Tick)>,
    calendar: Option<Box<Calendar>>,
    duration: DurationSpec,
    restart: Restart,
    indefinite_end: bool,
    followers: Vec<Follower>,
    repeats: Vec<Follower>,
}

impl Plan {
    pub fn time_base(&self) -> TimeBase {
        self.calendar
            .as_ref()
            .map_or(TimeBase::Relative, |c| c.base)
    }

    fn base(n: Node) -> Result<Self> {
        let manual = n.attribute("actuate") != Some("onLoad");
        Ok(Self {
            node: n.id(),
            parent: n.has_tag_name("a"),
            manual,
            cue: !manual || super::dynamic(n),
            triggers: vec![],
            fixed: vec![],
            calendar: None,
            duration: DurationSpec::parse(n)?,
            restart: crate::playlist::restart(n)?,
            indefinite_end: false,
            followers: vec![],
            repeats: vec![],
        })
    }

    pub fn parse(
        n: Node,
        mut siblings: Option<&mut Siblings>,
        mut parse: impl FnMut(&str) -> Result<Time>,
    ) -> Result<Self> {
        ensure!(
            crate::timing::legacy_repeat(n)?.is_none(),
            "event timing needs repeatCount or repeatDur"
        );
        let mut plan = Self::base(n)?;
        for (end, key, default) in [(false, "begin", "0"), (true, "end", "indefinite")] {
            for value in crate::timing::values(n.attribute(key).unwrap_or(default)) {
                ensure!(
                    plan.fixed.len()
                        + plan.triggers.len()
                        + plan
                            .calendar
                            .as_ref()
                            .map_or(0, |c| c.begins.len() + c.ends.len())
                        < super::MAX_INSTANCES,
                    "too many link timing instances"
                );
                if let Some(local) = siblings.as_deref_mut()
                    && local.resolve(&mut plan, value, end)?
                {
                    continue;
                }
                let time = parse(value)?;
                match time {
                    Time::Offset(at) => plan.fixed.push((end, at)),
                    Time::Document { at, .. } => {
                        let calendar = plan.calendar.get_or_insert_with(|| {
                            Box::new(Calendar {
                                base: time.base(),
                                begins: vec![],
                                ends: vec![],
                            })
                        });
                        calendar.base = calendar.base.max(time.base());
                        if end {
                            calendar.ends.push(at);
                        } else {
                            calendar.begins.push(at);
                        }
                    }
                    Time::Indefinite => plan.indefinite_end |= end,
                    Time::Input(input, offset) => {
                        plan.triggers.push((input, end, offset));
                    }
                    _ => bail!("unsupported event-based area time {value}"),
                }
            }
        }
        if let Some(calendar) = &mut plan.calendar {
            calendar.begins.sort_unstable();
            calendar.ends.sort_unstable();
        }
        Ok(plan)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    parent: bool,
    pub origin: Tick,
    pub begin: Tick,
    pub end: Tick,
}

impl Span {
    pub fn sample(self, visual: crate::transition::Visual) -> (Option<Tick>, Option<Tick>) {
        let (origin, time) = super::clock_for(visual, self.parent);
        if self.origin != origin || time < self.begin || time >= self.end {
            return (None, None);
        }
        (
            Some(self.origin.saturating_add(self.begin)),
            (self.end < Tick::MAX && (self.parent || visual.frozen_time.is_none()))
                .then(|| self.end.saturating_sub(time)),
        )
    }
}

pub struct Clock<'a> {
    pub plan: &'a Plan,
    pub origin: Tick,
    starts: BTreeSet<Tick>,
    ends: BTreeSet<Tick>,
    last: Option<Span>,
    delivered: usize,
    iteration: u64,
    document_origin: Tick,
    calendar_begin: usize,
    calendar_end: usize,
}

impl<'a> Clock<'a> {
    pub fn new(plan: &'a Plan, origin: Tick) -> Self {
        let mut clock = Self {
            plan,
            origin,
            starts: BTreeSet::new(),
            ends: BTreeSet::new(),
            last: None,
            delivered: 0,
            iteration: 0,
            document_origin: origin,
            calendar_begin: 0,
            calendar_end: 0,
        };
        for &(end, at) in &plan.fixed {
            clock.insert(end, at);
        }
        clock
    }
    pub fn insert(&mut self, end: bool, at: Tick) {
        let times = if end {
            &mut self.ends
        } else {
            &mut self.starts
        };
        // Keep imminent instances under sustained input and discard the most
        // distant deadline first. Duplicate events share an instance.
        times.insert(at);
        if times.len() > super::MAX_INSTANCES {
            times.pop_last();
        }
    }
    fn repetition(&self, span: Span) -> Option<(Tick, Tick)> {
        if self.plan.repeats.is_empty() {
            return None;
        }
        let duration = &self.plan.duration;
        let period = duration.dur?;
        if period == 0 || period == Tick::MAX {
            return None;
        }
        let limit = duration.repeating_span();
        let end = if limit == Tick::MAX {
            span.end
        } else {
            span.end.min(span.begin.saturating_add(limit))
        };
        Some((period, end))
    }

    // A numbered subscription can skip directly to its requested iteration,
    // even for a millisecond period running indefinitely.
    fn next_repeat(&self, span: Span) -> Option<Tick> {
        let (period, end) = self.repetition(span)?;
        let index = self
            .plan
            .repeats
            .iter()
            .filter_map(|f| match f.point {
                Point::Event(Event::Repeat(None)) => self.iteration.checked_add(1),
                Point::Event(Event::Repeat(Some(n))) if n > self.iteration => Some(n),
                _ => None,
            })
            .min()?;
        let at =
            Tick::try_from(i128::from(span.begin) + i128::from(period) * i128::from(index)).ok()?;
        (at < end).then_some(at)
    }

    fn repeat(&mut self, span: Span, time: Tick, later: &mut [Clock], joined: bool) {
        let Some((period, end)) = self.repetition(span) else {
            return;
        };
        let elapsed = i128::from(time) - i128::from(span.begin);
        let iteration = (elapsed / i128::from(period)) as u64;
        if iteration <= self.iteration {
            return;
        }
        self.iteration = iteration;
        if joined || time >= end {
            return;
        }
        let at = time - (elapsed % i128::from(period)) as Tick;
        for f in &self.plan.repeats {
            if let Point::Event(Event::Repeat(Some(n))) = f.point
                && n != iteration
            {
                continue;
            }
            later[f.target].insert(f.end, at.saturating_add(f.offset));
        }
    }

    pub fn next(&self) -> Option<Tick> {
        let boundary = self.last.and_then(|span| {
            let next = self.plan.followers.get(self.delivered)?;
            (span.end != Tick::MAX).then(|| span.end.saturating_add(next.deadline_offset()))
        });
        let calendar = self
            .plan
            .calendar
            .as_ref()
            .and_then(|c| c.begins.get(self.calendar_begin))
            .map(|at| at.saturating_sub(self.document_origin));
        self.starts
            .first()
            .copied()
            .into_iter()
            .chain(calendar)
            .chain(boundary)
            .chain(self.last.and_then(|span| self.next_repeat(span)))
            .min()
            .map(|at| self.origin.saturating_add(at))
    }

    // Only publish a projected end when its offset becomes due. An early
    // end or restart therefore cannot leave a stale instance in a follower.
    fn notify(&mut self, span: Span, time: Tick, later: &mut [Clock], joined: bool) {
        for follower in &self.plan.followers[self.delivered..] {
            let base = match follower.point {
                Point::Begin | Point::Event(Event::Begin) => span.begin,
                _ => {
                    if span.end == Tick::MAX
                        || span.end.saturating_add(follower.deadline_offset()) > time
                    {
                        break;
                    }
                    span.end
                }
            };
            // Seeking over an entire interval resolves its syncbase times
            // but does not raise lifecycle events for the missed interval.
            if !(joined && span.end < time && matches!(follower.point, Point::Event(_))) {
                later[follower.target].insert(follower.end, base.saturating_add(follower.offset));
            }
            self.delivered += 1;
        }
    }

    pub fn advance(
        &mut self,
        now: Tick,
        document_now: Tick,
        later: &mut [Clock],
    ) -> (bool, Option<Span>) {
        let previous = self.last;
        let plan = self.plan;
        let origin = self.origin;
        let time = now.saturating_sub(origin);
        // Only materialize elapsed instances. Future wall times can
        // move earlier on the local timeline after an exclusive pause.
        let mut future_end = None;
        if let Some(calendar) = &plan.calendar {
            let previous_origin = self.document_origin;
            self.document_origin = origin.saturating_add(document_now.saturating_sub(now));
            while let Some(&at) = calendar.begins.get(self.calendar_begin)
                && at <= document_now
            {
                self.insert(false, at.saturating_sub(self.document_origin));
                self.calendar_begin += 1;
            }
            while let Some(&at) = calendar.ends.get(self.calendar_end) {
                let local = at.saturating_sub(self.document_origin);
                if at > document_now {
                    future_end = Some(local);
                    break;
                }
                // A deadline crossed during a pause may map to before
                // the active interval's begin after rebasing. Close the
                // interval on resume instead of losing that deadline.
                if let Some(last) = &mut self.last
                    && local < last.begin
                    && at.saturating_sub(previous_origin) >= last.begin
                {
                    last.end = last
                        .end
                        .min(time.max(last.begin.saturating_add(plan.duration.min)));
                }
                self.insert(true, local);
                self.calendar_end += 1;
            }
        }
        let deadline = |ends: &BTreeSet<Tick>, start: Tick| {
            ends.range(start..)
                .next()
                .copied()
                .into_iter()
                .chain(future_end)
                .min()
        };
        if let Some(last) = &mut self.last
            && let Some(end) = deadline(&self.ends, last.begin)
        {
            last.end = last
                .end
                .min(end.max(last.begin.saturating_add(plan.duration.min)));
        }
        let mut started = false;
        while let Some(&begin) = self.starts.first()
            && begin <= time
        {
            self.starts.pop_first();
            if let Some(last) = self.last {
                if begin <= last.begin
                    || plan.restart == Restart::Never
                    || (plan.restart == Restart::WhenNotActive && begin < last.end)
                {
                    continue;
                }
                if last.end == begin {
                    self.ends.remove(&begin);
                }
            }
            let available = match deadline(&self.ends, begin) {
                Some(end) => end.saturating_sub(begin),
                None if plan.indefinite_end || plan.triggers.iter().any(|&(_, end, _)| end) => {
                    Tick::MAX
                }
                None => continue,
            };
            let duration = plan.duration.link_span(available);
            let end = if duration == Tick::MAX {
                Tick::MAX
            } else {
                begin.saturating_add(duration)
            };
            if let Some(mut previous) = self.last {
                previous.end = previous.end.min(begin);
                self.notify(previous, time, later, started);
            }
            self.delivered = 0;
            self.iteration = 0;
            self.last = Some(Span {
                parent: plan.parent,
                origin,
                begin,
                end,
            });
            started = true;
        }
        if let Some(span) = self.last {
            self.notify(span, time, later, started);
            self.repeat(span, time, later, started);
        }
        while self.ends.first().is_some_and(|&at| at <= time) {
            self.ends.pop_first();
        }
        let changed = if previous != self.last {
            self.last
        } else {
            None
        };
        (started && self.last.is_some_and(|s| s.end > time), changed)
    }
}
