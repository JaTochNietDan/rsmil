//! Event times exist only after an interval is observed. Keep listeners
//! and delayed instances local to one iteration of the parallel container.
use super::{Active, State, Step};
use crate::{
    playlist::{Item, Restart},
    timing::{Event, Point, Tick, Time},
};
use std::collections::{BTreeSet, HashMap};

struct Listener {
    event: Event,
    target: usize,
    end: bool,
    offset: Tick,
    once: bool,
    consumed: bool,
}

#[derive(Default)]
struct Observer {
    listeners: Vec<Listener>,
    iteration: Option<u64>,
    ended: bool,
}

#[derive(Default)]
pub(super) struct Events {
    sources: HashMap<usize, Observer>,
    pending: BTreeSet<(Tick, usize)>,
    ends: Vec<(Tick, usize)>,
    pending_ends: HashMap<usize, Tick>,
}

impl Events {
    pub fn new(items: &[Item]) -> Self {
        let mut events = Self::default();
        for (target, item) in items.iter().enumerate() {
            for (end, time) in [(false, Some(item.begin)), (true, item.end)] {
                if let Some(Time::Sync {
                    sibling,
                    point: Point::Event(event),
                    offset,
                }) = time
                {
                    events
                        .sources
                        .entry(sibling)
                        .or_default()
                        .listeners
                        .push(Listener {
                            target,
                            event,
                            end,
                            offset,
                            once: !end && item.restart == Restart::Never,
                            consumed: false,
                        });
                }
            }
        }
        events
    }

    pub fn observe(&mut self, index: usize, child: &Active, step: &Step, now: Tick) {
        let Some(source) = self.sources.get_mut(&index) else {
            return;
        };
        if now < child.anchor || source.ended {
            return;
        }
        let done = matches!(step, Step::Done(_));
        // Joining an already expired interval must not replay missed events.
        if source.iteration.is_none() && done && now > child.limit {
            source.ended = true;
            return;
        }
        let begin = source.iteration.is_none();
        // Natural EOF prepares the next iteration before the player enters it.
        let repeat = !begin
            && !matches!(child.state, State::New | State::Done(_))
            && source.iteration != Some(child.iteration);
        if begin || repeat {
            source.iteration = Some(child.iteration);
        }
        source.ended = done;
        for l in &mut source.listeners {
            let fire = match l.event {
                Event::Begin => begin,
                Event::End => done,
                Event::Repeat(n) => repeat && n.is_none_or(|n| n == child.iteration),
            };
            if fire && !l.consumed {
                l.consumed = l.once;
                let at = now.saturating_add(l.offset);
                if l.end {
                    self.ends.push((at, l.target));
                } else {
                    self.pending.insert((at, l.target));
                }
            }
        }
    }

    // An end event can shorten an active interval. A late end event for an
    // already finished item must never extend the parent container.
    pub fn apply_ends(&mut self, children: &mut [Option<Active>]) -> bool {
        let mut changed = false;
        for (at, index) in self.ends.drain(..) {
            if children[index].is_none()
                && self
                    .pending
                    .iter()
                    .any(|&(start, target)| target == index && start <= at)
            {
                self.pending_ends
                    .entry(index)
                    .and_modify(|old| *old = (*old).min(at))
                    .or_insert(at);
            }
            if let Some(child) = &mut children[index]
                && at >= child.anchor
                && !matches!(child.state, State::Done(_))
            {
                child.set_end(at);
                changed = true;
            }
        }
        changed
    }

    pub fn next(&self) -> Option<Tick> {
        self.pending.first().map(|v| v.0)
    }

    pub fn deliver<'a>(
        &mut self,
        children: &mut [Option<Active<'a>>],
        items: &'a [Item],
        base: Tick,
        limit: Tick,
        now: Tick,
    ) -> bool {
        let mut changed = false;
        while self.next().is_some_and(|at| at <= now) {
            let (at, index) = self.pending.pop_first().unwrap();
            let item = &items[index];
            if let Some(current) = &children[index] {
                let active = at
                    < current
                        .boundary(true, false)
                        .unwrap_or(current.active_end.max(current.earliest_end));
                if item.restart == Restart::Never
                    || (item.restart == Restart::WhenNotActive && active)
                {
                    continue;
                }
            }
            let deadline = match item.end {
                Some(t) => Active::sync_time(t, base, children),
                None => Some(Tick::MAX),
            };
            let mut child = Active::interval(item, at, deadline.unwrap_or(Tick::MAX), limit);
            child.waiting_end = deadline.is_none();
            if let Some(end) = self.pending_ends.remove(&index) {
                child.set_end(end);
            }
            children[index] = Some(child);
            if let Some(observer) = self.sources.get_mut(&index) {
                observer.ended = false;
                observer.iteration = None;
            }
            changed = true;
        }
        changed
    }
}
