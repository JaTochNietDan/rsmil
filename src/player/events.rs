//! Event times exist only after an interval is observed. Keep listeners
//! and delayed instances local to one iteration of the parallel container.
use super::{Active, State, Step};
use crate::{
    playlist::{Item, Restart},
    timing::{Event, Input, Point, Tick, Time},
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

// Only unconsumed instances survive. Ordered sets also coalesce equivalent
// clock values and simultaneous triggers from different sources.
#[derive(Default)]
struct Instances {
    begins: BTreeSet<Tick>,
    ends: BTreeSet<Tick>,
    open_end: bool,
    references: Vec<Reference>,
}

struct Reference {
    end: bool,
    source: usize,
    point: Point,
    offset: Tick,
    published: Option<Tick>,
}

impl Instances {
    fn insert(&mut self, end: bool, at: Tick) {
        if end {
            self.ends.insert(at);
        } else {
            self.begins.insert(at);
        }
    }

    fn resolve(&mut self, children: &[Option<Active>]) {
        for link in &mut self.references {
            let Some(source) = &children[link.source] else {
                continue;
            };
            if link.published == Some(source.anchor) {
                continue;
            }
            if let Some(at) = source.boundary(matches!(link.point, Point::End), link.offset < 0) {
                link.published = Some(source.anchor);
                let times = if link.end {
                    &mut self.ends
                } else {
                    &mut self.begins
                };
                times.insert(at.saturating_add(link.offset));
            }
        }
    }

    fn deadline(&self, start: Tick) -> Option<Tick> {
        self.ends.range(start..).next().copied()
    }
}

pub(super) struct Events {
    sources: HashMap<usize, Observer>,
    inputs: HashMap<Input, Vec<(usize, bool, Tick)>>,
    times: Vec<Instances>,
    dirty: bool,
    next: Option<Tick>,
    limit: Tick,
}

impl Events {
    pub fn new(items: &[Item], base: Tick, limit: Tick) -> Self {
        let mut sources = HashMap::<usize, Observer>::new();
        let mut inputs = HashMap::<Input, Vec<_>>::new();
        let mut times = Vec::with_capacity(items.len());
        for (target, item) in items.iter().enumerate() {
            let mut instances = Instances::default();
            for (end, time) in item.times() {
                match time {
                    Time::Input(input, offset) => {
                        inputs.entry(input).or_default().push((target, end, offset));
                        instances.open_end |= end;
                    }
                    Time::Sync {
                        sibling,
                        point: Point::Event(event),
                        offset,
                    } => {
                        sources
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
                        instances.open_end |= end;
                    }
                    Time::Sync {
                        sibling,
                        point,
                        offset,
                    } => {
                        instances.references.push(Reference {
                            source: sibling,
                            point,
                            end,
                            offset,
                            published: None,
                        });
                        instances.open_end |= end;
                    }
                    Time::Indefinite => instances.open_end |= end,
                    _ => instances.insert(end, time.resolve(base)),
                }
            }
            times.push(instances);
        }
        Self {
            sources,
            inputs,
            times,
            dirty: true,
            next: None,
            limit,
        }
    }

    // Exclusive starts and ends are determined by arbitration. Publish
    // references when the interval actually begins or finishes.
    pub fn exclusive(items: &[Item], base: Tick, limit: Tick) -> Self {
        let mut result = Self::new(items, base, limit);
        for (target, times) in result.times.iter_mut().enumerate() {
            for link in times.references.drain(..) {
                result
                    .sources
                    .entry(link.source)
                    .or_default()
                    .listeners
                    .push(Listener {
                        target,
                        end: link.end,
                        offset: link.offset,
                        once: false,
                        consumed: false,
                        event: if matches!(link.point, Point::Begin) {
                            Event::Begin
                        } else {
                            Event::End
                        },
                    });
            }
        }
        result
    }

    pub fn request(&self) -> Option<(Tick, usize)> {
        self.times
            .iter()
            .enumerate()
            .filter_map(|(i, t)| Some((*t.begins.first()?, i)))
            .min()
    }
    pub fn due(&mut self, now: Tick) -> Vec<(Tick, usize)> {
        self.dirty = false;
        let mut result = Vec::new();
        for (i, times) in self.times.iter_mut().enumerate() {
            while let Some(&at) = times.begins.first()
                && at <= now
            {
                times.begins.pop_first();
                result.push((at, i));
            }
        }
        result.sort_unstable();
        result
    }
    pub fn changed(&self) -> bool {
        self.dirty
    }
    pub fn end(&mut self, index: usize, start: Tick) -> Option<Tick> {
        let times = &mut self.times[index];
        while times.ends.first().is_some_and(|t| *t < start) {
            times.ends.pop_first();
        }
        times.deadline(start)
    }
    pub fn reset(&mut self, index: usize) {
        if let Some(obs) = self.sources.get_mut(&index) {
            obs.ended = false;
            obs.iteration = None;
        }
    }

    pub fn interactive(&self) -> bool {
        !self.inputs.is_empty()
    }

    pub fn awaits(&self, links: &super::Traversals) -> bool {
        !links.signals.is_empty()
            && self
                .inputs
                .keys()
                .any(|input| links.signals.contains_key(input))
    }

    pub fn input(&mut self, signal: super::Signal, now: Tick) {
        let mut notify = |listeners: &Vec<(usize, bool, Tick)>, at: Tick| {
            for &(index, end, offset) in listeners {
                self.times[index].insert(end, at.saturating_add(offset));
            }
            self.dirty = true;
        };
        match signal {
            super::Signal::User(input) => {
                if let Some(listeners) = self.inputs.get(&input) {
                    notify(listeners, now);
                }
            }
            super::Signal::Automatic(links) => {
                for (input, listeners) in &self.inputs {
                    if let Some(delta) = links.signals.get(input) {
                        notify(listeners, now.saturating_add(*delta));
                    }
                }
            }
        }
    }

    pub fn observe(&mut self, index: usize, child: &Active, step: &Step, now: Tick, delay: Tick) {
        let Some(source) = self.sources.get_mut(&index) else {
            return;
        };
        if now < child.anchor || source.ended || child.rejected {
            return;
        }
        let done = matches!(step, Step::Done(_));
        // Joining an already expired interval must not replay missed events.
        if source.iteration.is_none() && matches!(*step,Step::Done(at) if at<now) {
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
            // The scheduling pass can be late. Use the boundary in the
            // parent clock, including any time suspended by an excl.
            let at = match (l.event, step) {
                (Event::Begin, _) if begin => child.anchor,
                (Event::End, Step::Done(at)) => *at,
                (Event::Repeat(n), _) if repeat && n.is_none_or(|n| n == child.iteration) => {
                    child.start.saturating_add(delay)
                }
                _ => continue,
            };
            if !l.consumed {
                l.consumed = l.once;
                let at = at.saturating_add(l.offset);
                self.times[l.target].insert(l.end, at);
                self.dirty = true;
            }
        }
    }

    pub fn next(&self) -> Option<Tick> {
        self.next
    }

    // Re-evaluate in dependency order after an observed event, a scheduled
    // restart, or a newly discovered media boundary.
    pub fn bind<'a>(
        &mut self,
        children: &mut [Option<Active<'a>>],
        items: &'a [Item],
        order: &[usize],
        now: Tick,
        boundaries_changed: bool,
        pending: &mut super::Traversals,
    ) -> bool {
        if !boundaries_changed && !self.dirty && self.next.is_none_or(|t| t > now) {
            return false;
        }
        self.dirty = false;
        self.next = None;
        let mut changed = false;
        for &i in order {
            let times = &mut self.times[i];
            times.resolve(children);
            let slot = &mut children[i];
            let item = &items[i];
            if let Some(child) = slot {
                if let Some(end) = times.deadline(child.anchor)
                    && (child.waiting_end
                        || (!item.legacy_repeat && end.max(child.earliest_end) < child.active_end))
                    && !matches!(child.state, State::Done(_))
                {
                    if item.legacy_repeat {
                        child.bind_legacy_end(end);
                    } else {
                        child.set_end(end);
                    }
                    changed = true;
                }
                // An event may precede a previously scheduled first start.
                if matches!(child.state, State::New)
                    && child.anchor > now
                    && times.begins.first().is_some_and(|t| *t < child.anchor)
                {
                    times.begins.insert(child.anchor);
                    *slot = None;
                }
            }
            while let Some(&at) = times.begins.first() {
                // A clock-only end list cannot create intervals after its
                // last end. Do not keep the parent alive for invalid starts.
                if at >= self.limit
                    || (item.end.is_some() && !times.open_end && times.deadline(at).is_none())
                {
                    times.begins.clear();
                    break;
                }
                if let Some(current) = slot.as_mut() {
                    if at <= current.anchor {
                        times.begins.pop_first();
                        continue;
                    }
                    if item.restart == Restart::Never {
                        if current.anchor <= now {
                            times.begins.clear();
                        }
                        break;
                    }
                    if at > now {
                        if item.restart == Restart::Always
                            && let Some(current) = slot.as_mut()
                            && at < current.active_end
                            && !matches!(current.state, State::Done(_))
                        {
                            current.set_end(at);
                            changed = true;
                        }
                        self.next = Some(self.next.map_or(at, |v| v.min(at)));
                        break;
                    }
                    let active = at
                        < current
                            .boundary(true, false)
                            .unwrap_or(current.active_end.max(current.earliest_end));
                    if item.restart == Restart::WhenNotActive && active {
                        times.begins.pop_first();
                        continue;
                    }
                    // An immediate restart still owes listeners the previous
                    // interval's end. Drain it before swapping in the new child.
                    if active
                        && item.restart == Restart::Always
                        && !matches!(current.state, State::Done(_))
                        && (current.iteration > 0 || !matches!(current.state, State::New))
                    {
                        current.end_children(at, now, Some(0), pending);
                        if self.sources.contains_key(&i) || item.publish.is_some() {
                            current.earliest_end = current.earliest_end.min(at);
                            current.finish(at);
                            changed = true;
                            self.dirty = true;
                            break;
                        }
                    }
                    if current.boundary(true, false) == Some(at) {
                        times.ends.remove(&at);
                    }
                }
                times.begins.pop_first();
                while times.ends.first().is_some_and(|t| *t < at) {
                    times.ends.pop_first();
                }
                let end = times.deadline(at);
                if end.is_none() && item.end.is_some() && !times.open_end {
                    continue;
                }
                let mut child = Active::interval(item, at, end.unwrap_or(Tick::MAX), self.limit);
                child.waiting_end = end.is_none() && item.end.is_some();
                *slot = Some(child);
                if let Some(observer) = self.sources.get_mut(&i) {
                    observer.iteration = None;
                    observer.ended = false;
                }
                changed = true;
            }
            // Past end events cannot terminate a future start. The current
            // interval already owns its resolved cutoff.
            while times.ends.first().is_some_and(|&end| end < now) {
                times.ends.pop_first();
            }
        }
        changed
    }
}
