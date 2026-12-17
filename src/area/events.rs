//! Event-sensitive links. Plans are immutable. Each iteration
//! owns only its current interval and outstanding begin/end instances.
use crate::{
    playlist::Restart,
    timing::{DurationSpec, Event, Input, Point, Tick, Time},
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
            s.starts_with("accesskey(")
                || matches!(crate::timing::reference_value(s.trim()),Ok(Some((_,point,_))) if n.has_tag_name("a") || matches!(point,crate::timing::Point::Event(_)))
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
    Fixed(super::Windows),
    Live(usize),
}

#[derive(Default)]
pub struct Siblings<'a> {
    earlier: HashMap<&'a str, Source>,
    plans: Vec<Plan>,
    upstream: Vec<Vec<(usize, bool)>>,
}

impl<'a> Siblings<'a> {
    pub fn add(
        &mut self,
        n: Node<'a, '_>,
        area: &super::Area,
        parse: impl FnMut(&str) -> Result<Time>,
    ) -> Result<()> {
        let source = if area.event_timed {
            let index = self.plans.len();
            self.upstream.push(vec![]);
            let plan = Plan::parse(n, Some(self), parse)?;
            self.plans.push(plan);
            Source::Live(index)
        } else {
            Source::Fixed(area.windows.clone())
        };
        if let Some(id) = n
            .attribute("id")
            .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
        {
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
        ensure!(
            !matches!(point, Point::Event(Event::Repeat(_))),
            "hotspot repeat events are unsupported"
        );
        match source {
            Source::Fixed(windows) => {
                for window in windows.iter() {
                    let at = match point {
                        Point::Begin | Point::Event(Event::Begin) => window.begin,
                        _ => window.end,
                    };
                    if at != Tick::MAX {
                        plan.fixed.push((end, at.saturating_add(offset)));
                    }
                }
            }
            Source::Live(i) => {
                let target = self.plans.len() - i - 1;
                self.plans[*i].followers.push(Follower {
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

pub struct Plan {
    pub node: NodeId,
    parent: bool,
    pub manual: bool,
    pub cue: bool,
    pub triggers: Vec<(Input, bool, Tick)>,
    pub(crate) fixed: Vec<(bool, Tick)>,
    duration: DurationSpec,
    restart: Restart,
    indefinite_end: bool,
    followers: Vec<Follower>,
}

impl Plan {
    pub fn parse(
        n: Node,
        mut siblings: Option<&mut Siblings>,
        mut parse: impl FnMut(&str) -> Result<Time>,
    ) -> Result<Self> {
        ensure!(
            crate::timing::legacy_repeat(n)?.is_none(),
            "event timing needs repeatCount or repeatDur"
        );
        let manual = n.attribute("actuate") != Some("onLoad");
        let mut plan = Self {
            node: n.id(),
            parent: n.has_tag_name("a"),
            manual,
            cue: !manual || super::dynamic(n),
            triggers: vec![],
            fixed: vec![],
            duration: DurationSpec::parse(n)?,
            restart: crate::playlist::restart(n)?,
            indefinite_end: false,
            followers: vec![],
        };
        for (end, key, default) in [(false, "begin", "0"), (true, "end", "indefinite")] {
            for value in crate::timing::values(n.attribute(key).unwrap_or(default)) {
                ensure!(
                    plan.fixed.len() + plan.triggers.len() < super::MAX_INSTANCES,
                    "too many link timing instances"
                );
                if let Some(local) = siblings.as_deref_mut()
                    && local.resolve(&mut plan, value, end)?
                {
                    continue;
                }
                match parse(value)? {
                    Time::Offset(at) => plan.fixed.push((end, at)),
                    Time::Indefinite => plan.indefinite_end |= end,
                    Time::Input(input, offset) => {
                        plan.triggers.push((input, end, offset));
                    }
                    _ => bail!("unsupported event-based area time {value}"),
                }
            }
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
    pub fn next(&self) -> Option<Tick> {
        let boundary = self.last.and_then(|span| {
            let next = self.plan.followers.get(self.delivered)?;
            (span.end != Tick::MAX).then(|| span.end.saturating_add(next.deadline_offset()))
        });
        self.starts
            .first()
            .copied()
            .into_iter()
            .chain(boundary)
            .min()
            .map(|at| self.origin.saturating_add(at))
    }

    // Only publish a projected end when its offset becomes due. An early
    // end or restart therefore cannot leave a stale instance in a follower.
    fn notify(&mut self, span: Span, time: Tick, later: &mut [Clock]) {
        for follower in &self.plan.followers[self.delivered..] {
            let base = match follower.point {
                Point::Begin => span.begin,
                Point::Event(Event::Begin) => time,
                _ => {
                    if span.end == Tick::MAX
                        || span.end.saturating_add(follower.deadline_offset()) > time
                    {
                        break;
                    }
                    if follower.point == Point::End {
                        span.end
                    } else {
                        time
                    }
                }
            };
            later[follower.target].insert(follower.end, base.saturating_add(follower.offset));
            self.delivered += 1;
        }
    }

    pub fn advance(&mut self, now: Tick, later: &mut [Clock]) -> (bool, Option<Span>) {
        let previous = self.last;
        let plan = self.plan;
        let origin = self.origin;
        let time = now.saturating_sub(origin);
        if let Some(last) = &mut self.last
            && let Some(&end) = self.ends.range(last.begin..).next()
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
            let available = match self.ends.range(begin..).next() {
                Some(&end) => end.saturating_sub(begin),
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
                self.notify(previous, time, later);
            }
            self.delivered = 0;
            self.last = Some(Span {
                parent: plan.parent,
                origin,
                begin,
                end,
            });
            started = true;
        }
        if let Some(span) = self.last {
            self.notify(span, time, later);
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
