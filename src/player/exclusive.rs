//! SMIL exclusive timing. A suspended child keeps its local clock and decoder.
//! The enclosing exclusive timeline continues to advance while it waits.
use super::{Active, Decoder, Step, Traversals, events::Events};
use crate::{
    playlist::{EndSync, Item, Kind, Restart},
    timing::Tick,
};
use anyhow::{Result, bail};
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pause {
    Show,
    Hide,
    Disable,
}
#[derive(Clone, Copy)]
enum Action {
    Stop,
    Pause,
    Defer,
    Never,
}
#[derive(Clone, Copy)]
pub struct Policy {
    rank: usize,
    peers: Action,
    higher: Action,
    lower: Action,
    display: Pause,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            rank: 0,
            peers: Action::Stop,
            higher: Action::Pause,
            lower: Action::Defer,
            display: Pause::Show,
        }
    }
}
impl Policy {
    pub fn parse(node: roxmltree::Node, rank: usize) -> Result<Self> {
        let mut policy = Self {
            rank,
            ..Default::default()
        };
        for (key, target) in [
            ("peers", &mut policy.peers),
            ("higher", &mut policy.higher),
            ("lower", &mut policy.lower),
        ] {
            if let Some(value) = node.attribute(key) {
                *target = match value {
                    "stop" if key != "lower" => Action::Stop,
                    "pause" if key != "lower" => Action::Pause,
                    "defer" if key != "higher" => Action::Defer,
                    "never" if key != "higher" => Action::Never,
                    _ => bail!("invalid priorityClass {key}={value}"),
                };
            }
        }
        policy.display = match node.attribute("pauseDisplay").unwrap_or("show") {
            "hide" => Pause::Hide,
            "show" => Pause::Show,
            "disable" => Pause::Disable,
            other => bail!("invalid pauseDisplay {other}"),
        };
        Ok(policy)
    }
    fn interrupt(self, other: Self) -> Action {
        match other.rank.cmp(&self.rank) {
            std::cmp::Ordering::Less => self.higher,
            std::cmp::Ordering::Equal => self.peers,
            std::cmp::Ordering::Greater => self.lower,
        }
    }
}

struct Playing<'a> {
    index: usize,
    child: Active<'a>,
    delay: Tick,
}
impl Playing<'_> {
    fn deadline(&mut self, events: &mut Events) -> Tick {
        let item = self.child.item;
        if item.legacy_repeat {
            if self.child.waiting_end
                && let Some(end) = events.end(self.index, self.child.anchor)
            {
                self.child.bind_legacy_end(end.saturating_sub(self.delay));
            }
            return Tick::MAX;
        }
        events
            .end(self.index, self.child.anchor)
            .unwrap_or(Tick::MAX)
    }
}

struct Waiting<'a> {
    index: usize,
    since: Tick,
    suspended: Option<Box<Playing<'a>>>,
}
pub struct Running<'a> {
    items: &'a [Item],
    policies: &'a [Policy],
    events: Events,
    current: Option<Box<Playing<'a>>>,
    queue: VecDeque<Waiting<'a>>,
    track_ends: bool,
    started: Vec<bool>,
    ended: Vec<bool>,
    last: Tick,
    limit: Tick,
}

impl<'a> Running<'a> {
    pub fn new(items: &'a [Item], policies: &'a [Policy], base: Tick, limit: Tick) -> Self {
        Self {
            items,
            policies,
            events: Events::exclusive(items, base, limit),
            current: None,
            queue: VecDeque::new(),
            track_ends: items.iter().any(|item| {
                item.publish
                    .as_ref()
                    .is_some_and(|p| !p.forecast.is_empty())
            }),
            started: vec![false; items.len()],
            ended: vec![false; items.len()],
            last: base,
            limit,
        }
    }
    pub fn input(&mut self, input: super::Signal, now: Tick) {
        self.events.input(input, now);
        if let Some(p) = &mut self.current {
            p.child.dispatch(input, now.saturating_sub(p.delay));
        }
    }
    pub fn pause(&mut self, mode: Option<Pause>) -> Result<()> {
        if let Some(p) = &mut self.current {
            p.child.pause(mode)?;
        }
        Ok(())
    }
    fn play(&mut self, index: usize, at: Tick) {
        self.started[index] = true;
        self.ended[index] = false;
        self.events.reset(index);
        let item = &self.items[index];
        let mut child = Active::interval(item, at, Tick::MAX, Tick::MAX);
        child.waiting_end = item.legacy_repeat && item.end.is_some();
        self.current = Some(Box::new(Playing {
            index,
            delay: 0,
            child,
        }));
    }
    fn enqueue(&mut self, entry: Waiting<'a>) {
        let rank = self.policies[entry.index].rank;
        self.queue.retain(|e| e.index != entry.index);
        let pos = self.queue.partition_point(|e| {
            let other = self.policies[e.index].rank;
            other < rank || (other == rank && entry.suspended.is_none())
        });
        self.queue.insert(pos, entry);
    }
    pub(super) fn interrupt(
        &mut self,
        at: Tick,
        now: Tick,
        delay: Option<Tick>,
        pending: &mut Traversals,
    ) {
        if let Some(p) = &mut self.current {
            p.child
                .interrupt(at, now, delay.map(|d| d.saturating_add(p.delay)), pending);
        }
        for entry in &mut self.queue {
            if let Some(p) = &mut entry.suspended {
                p.child.interrupt(at, now, None, pending);
            }
        }
    }

    fn close(
        &mut self,
        mut current: Playing<'a>,
        at: Tick,
        now: Tick,
        paused: bool,
        pending: &mut Traversals,
    ) {
        self.ended[current.index] = true;
        self.last = self.last.max(at);
        self.events.observe(
            current.index,
            &current.child,
            &Step::Done(at),
            now,
            current.delay,
        );
        // Arbitration and expiration can end a child without stepping it.
        // Publish the boundary in the same clock as the enclosing excl.
        current
            .child
            .end_children(at, now, (!paused).then_some(current.delay), pending);
        if current.child.item.publish.is_some() {
            current.child.publish(&Step::Done(at), now, pending);
        }
    }
    fn finish(&mut self, at: Tick, now: Tick, pending: &mut Traversals) {
        let current = self.current.take().unwrap();
        self.close(*current, at, now, false, pending);
    }
    fn request(
        &mut self,
        index: usize,
        at: Tick,
        now: Tick,
        pending: &mut Traversals,
    ) -> Result<()> {
        let item = &self.items[index];
        if self.started[index] && item.restart == Restart::Never {
            return Ok(());
        }
        if let Some(p) = &self.current {
            let policy = self.policies[p.index];
            let action = if index == p.index {
                if item.restart != Restart::Always {
                    return Ok(());
                }
                Action::Stop
            } else {
                policy.interrupt(self.policies[index])
            };
            match action {
                Action::Stop => self.finish(at, now, pending),
                Action::Never => return Ok(()),
                Action::Defer => {
                    self.enqueue(Waiting {
                        index,
                        since: at,
                        suspended: None,
                    });
                    return Ok(());
                }
                Action::Pause => {
                    let mut old = self.current.take().unwrap();
                    old.child.pause(Some(policy.display))?;
                    self.enqueue(Waiting {
                        index: old.index,
                        since: at,
                        suspended: Some(old),
                    });
                }
            }
        }
        self.queue.retain(|e| e.index != index);
        self.play(index, at);
        Ok(())
    }
    fn resume(&mut self, at: Tick) -> Result<()> {
        if let Some(entry) = self.queue.pop_front() {
            if let Some(mut p) = entry.suspended {
                p.delay = p.delay.saturating_add(at.saturating_sub(entry.since));
                p.child.pause(None)?;
                self.current = Some(p);
            } else {
                self.play(entry.index, at);
            }
        }
        Ok(())
    }
    fn expire(&mut self, cutoff: Tick, now: Tick, pending: &mut Traversals) -> Tick {
        let mut wake = self.limit;
        // Explicit end times remain in the parent clock while a child waits.
        let mut i = 0;
        while i < self.queue.len() {
            let entry = &self.queue[i];
            if !(self.items[entry.index].legacy_repeat && entry.suspended.is_some())
                && let Some(end) = self.events.end(entry.index, entry.since)
            {
                if end <= cutoff {
                    let entry = self.queue.remove(i).unwrap();
                    if let Some(p) = entry.suspended {
                        self.close(*p, end, now, true, pending);
                    }
                    continue;
                }
                wake = wake.min(end);
            }
            i += 1;
        }
        wake
    }

    // Project suspended intervals in priority order. A duration stops
    // advancing while paused, whereas an explicit end stays on the parent
    // clock, even if the interrupting item's duration is unknown.
    fn project_ends(&mut self, now: Tick, pending: &mut Traversals) -> Tick {
        let Some(current) = &mut self.current else {
            return Tick::MAX;
        };
        let mut cursor = current
            .child
            .boundary(true, true)
            .map_or(Tick::MAX, |at| at.saturating_add(current.delay))
            .min(current.deadline(&mut self.events));
        let mut wake = current.child.project_end(cursor, now, pending);
        for entry in &mut self.queue {
            let item = &self.items[entry.index];
            let deadline = self
                .events
                .end(entry.index, entry.since)
                .unwrap_or(Tick::MAX);
            if let Some(p) = &mut entry.suspended {
                let mut end = if cursor == Tick::MAX {
                    Tick::MAX
                } else {
                    let delay = p.delay.saturating_add(cursor.saturating_sub(entry.since));
                    p.child
                        .boundary(true, true)
                        .map_or(Tick::MAX, |at| at.saturating_add(delay))
                };
                if !item.legacy_repeat {
                    end = end.min(deadline);
                }
                wake = wake.min(p.child.project_end(end, now, pending));
                cursor = cursor.max(end);
            } else if cursor != Tick::MAX && (deadline > cursor || item.legacy_repeat) {
                cursor =
                    Active::resolved_end(item, cursor, deadline, Tick::MAX).unwrap_or(Tick::MAX);
            }
        }
        wake
    }

    pub fn step(
        &mut self,
        now: Tick,
        decoder: &dyn Decoder,
        pending: &mut super::Traversals,
        sync: EndSync,
    ) -> Result<Step> {
        let mut wake = self.limit;
        let playing = self.current.iter().map(|p| (p.index, p.child.anchor));
        let waiting = self.queue.iter().map(|entry| (entry.index, entry.since));
        self.events.realign_exclusive(
            pending.document_now.saturating_sub(now),
            playing.chain(waiting),
        );
        // An interval ending at the requested start no longer arbitrates
        // against that request, including after a late join.
        'requests: for (at, index) in self.events.due(now) {
            if let Some(p) = &mut self.current {
                let scheduled = p.deadline(&mut self.events);
                let end = p
                    .child
                    .active_end
                    .max(p.child.earliest_end)
                    .saturating_add(p.delay)
                    .min(scheduled);
                if end <= at {
                    self.finish(end, now, pending);
                    self.expire(end, now, pending);
                    self.resume(end)?;
                }
            }
            // Reject an inactive branch before it can stop, pause, or
            // displace the currently playing peer.
            let mut candidate = &self.items[index];
            if !pending.accepts(candidate) {
                continue;
            }
            while let Kind::Choice(branches) = &candidate.kind {
                let Some(selected) = branches.iter().find(|branch| pending.accepts(branch)) else {
                    continue 'requests;
                };
                candidate = selected;
            }
            self.request(index, at, now, pending)?;
        }
        wake = wake.min(self.expire(now, now, pending));
        if self.current.is_none() {
            self.resume(self.last)?;
        }
        if let Some(p) = &mut self.current {
            let end = p.deadline(&mut self.events);
            let step = if now >= end {
                Step::Done(end)
            } else {
                match p
                    .child
                    .step_inner(now.saturating_sub(p.delay), decoder, pending)?
                {
                    Step::Wake(t) => Step::Wake(t.saturating_add(p.delay).min(end)),
                    Step::Done(t) => Step::Done(t.saturating_add(p.delay)),
                }
            };
            match step {
                Step::Wake(t) => {
                    self.events.observe(p.index, &p.child, &step, now, p.delay);
                    wake = wake.min(t);
                }
                Step::Done(t) => {
                    self.finish(t, now, pending);
                }
            }
        }
        if (sync == EndSync::First && self.ended.contains(&true))
            || matches!(sync,EndSync::Child(i) if self.ended[i])
        {
            return Ok(Step::Done(self.last));
        }
        if self.track_ends {
            wake = wake.min(self.project_ends(now, pending));
        }
        if self.events.awaits(pending)
            || self.events.changed()
            || (self.current.is_none() && !self.queue.is_empty())
        {
            return Ok(Step::Wake(now));
        }
        if let Some((at, _)) = self.events.request() {
            wake = wake.min(at.max(now));
        }
        if self.current.is_some()
            || wake < self.limit
            || (sync == EndSync::All && self.ended.contains(&false))
            || matches!(sync, EndSync::First | EndSync::Child(_))
        {
            Ok(Step::Wake(wake))
        } else {
            Ok(Step::Done(self.last))
        }
    }
}
