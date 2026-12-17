//! Event-sensitive links. Plans are immutable. Each iteration
//! owns only its current interval and outstanding begin/end instances.
use crate::{
    playlist::Restart,
    timing::{DurationSpec, Input, Tick, Time},
};
use anyhow::{Result, bail, ensure};
use roxmltree::{Node, NodeId};
use std::collections::BTreeSet;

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
}

impl Plan {
    pub fn parse(n: Node, mut parse: impl FnMut(&str) -> Result<Time>) -> Result<Self> {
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
        };
        for (end, key, default) in [(false, "begin", "0"), (true, "end", "indefinite")] {
            for value in crate::timing::values(n.attribute(key).unwrap_or(default)) {
                ensure!(
                    plan.fixed.len() + plan.triggers.len() < super::MAX_INSTANCES,
                    "too many link timing instances"
                );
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
}

impl<'a> Clock<'a> {
    pub fn new(plan: &'a Plan, origin: Tick) -> Self {
        let mut clock = Self {
            plan,
            origin,
            starts: BTreeSet::new(),
            ends: BTreeSet::new(),
            last: None,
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
        self.starts
            .first()
            .map(|at| self.origin.saturating_add(*at))
    }

    pub fn advance(&mut self, now: Tick) -> (bool, Option<Span>) {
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
            self.last = Some(Span {
                parent: plan.parent,
                origin,
                begin,
                end,
            });
            started = true;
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
