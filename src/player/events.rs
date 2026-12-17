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
    calendar: Option<Box<Calendar>>,
}

// Only calendar deadlines move on the local timeline after a pause.
// Keep relative instances independent, even when they initially coincide.
#[derive(Default)]
struct Calendar {
    begins: BTreeSet<Tick>,
    ends: BTreeSet<Tick>,
    // A future start may already have a child for syncbase prediction.
    reserved: Option<(Tick, bool, bool)>,
}

struct Reference {
    end: bool,
    source: usize,
    point: Point,
    offset: Tick,
    published: Option<Projection>,
}

struct Projection {
    anchor: Tick,
    at: Tick,
    shared: bool,
}

impl Instances {
    fn insert(&mut self, end: bool, at: Tick) {
        let queue = if end {
            &mut self.ends
        } else {
            &mut self.begins
        };
        if !queue.insert(at) {
            for link in &mut self.references {
                if link.end == end
                    && let Some(p) = &mut link.published
                    && p.at == at
                {
                    p.shared = true;
                }
            }
        }
    }

    fn next_begin(&self) -> Option<Tick> {
        self.begins
            .first()
            .into_iter()
            .chain(self.calendar.as_ref().and_then(|c| c.begins.first()))
            .copied()
            .min()
    }

    fn pop_begin(&mut self, at: Tick, reserve: bool) {
        let relative = self.begins.remove(&at);
        if let Some(c) = &mut self.calendar {
            let absolute = c.begins.remove(&at);
            c.reserved = reserve.then_some((at, relative, absolute));
        }
    }

    fn restore(&mut self, at: Tick) {
        if let Some(c) = &mut self.calendar
            && let Some((reserved, relative, absolute)) = c.reserved.take()
            && reserved == at
        {
            if relative {
                self.begins.insert(at);
            }
            if absolute {
                c.begins.insert(at);
            }
        } else {
            self.begins.insert(at);
        }
    }

    fn clear_begins(&mut self) {
        self.begins.clear();
        if let Some(c) = &mut self.calendar {
            c.begins.clear();
        }
    }

    fn discard_ends_before(&mut self, start: Tick) {
        while self.ends.first().is_some_and(|&t| t < start) {
            self.ends.pop_first();
        }
        if let Some(c) = &mut self.calendar {
            while c.ends.first().is_some_and(|&t| t < start) {
                c.ends.pop_first();
            }
        }
    }

    fn resolve(&mut self, children: &[Option<Active>]) {
        for link in &mut self.references {
            let Some(source) = &children[link.source] else {
                continue;
            };
            if link
                .published
                .as_ref()
                .is_some_and(|p| p.anchor == source.anchor)
            {
                continue;
            }
            if let Some(at) = source.boundary(matches!(link.point, Point::End), link.offset < 0) {
                let at = at.saturating_add(link.offset);
                let times = if link.end {
                    &mut self.ends
                } else {
                    &mut self.begins
                };
                link.published = Some(Projection {
                    anchor: source.anchor,
                    at,
                    shared: !times.insert(at),
                });
            }
        }
    }

    fn deadline(&self, start: Tick) -> Option<Tick> {
        self.ends
            .range(start..)
            .next()
            .into_iter()
            .chain(
                self.calendar
                    .as_ref()
                    .and_then(|c| c.ends.range(start..).next()),
            )
            .copied()
            .min()
    }
}

pub(super) struct Events {
    // Keep the original interval only when a restart displaces it. The
    // whole table is discarded when this parent iteration ends.
    first: HashMap<usize, Tick>,
    sources: HashMap<usize, Observer>,
    inputs: HashMap<Input, Vec<(usize, bool, Tick)>>,
    times: Vec<Instances>,
    dirty: bool,
    next: Option<Tick>,
    limit: Tick,
    delay: Tick,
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
                    Time::Document { at, .. } => {
                        let calendar = instances.calendar.get_or_insert_with(Default::default);
                        if end {
                            calendar.ends.insert(at);
                        } else {
                            calendar.begins.insert(at);
                        }
                    }
                    _ => instances.insert(end, time.resolve(base)),
                }
            }
            times.push(instances);
        }
        Self {
            first: HashMap::new(),
            sources,
            inputs,
            times,
            dirty: true,
            next: None,
            limit,
            delay: 0,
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

    pub fn realign_exclusive(&mut self, delay: Tick, waiting: impl Iterator<Item = (usize, Tick)>) {
        if delay == self.delay {
            return;
        }
        let shift = delay.saturating_sub(self.delay);
        // A deadline that passed during an outer pause may now precede
        // the interval it ends. Preserve it at the earliest valid instant
        // so end() won't discard it as belonging to a previous interval.
        for (index, start) in waiting {
            let times = &mut self.times[index];
            if let Some(c) = &times.calendar
                && let Some(end) = c.ends.range(start..).next()
                && end.saturating_sub(shift) < start
            {
                times.ends.insert(start);
            }
        }
        self.realign(delay, None);
    }

    pub fn realign(&mut self, delay: Tick, mut children: Option<&mut [Option<Active>]>) -> bool {
        if delay == self.delay {
            return false;
        }
        let shift = delay.saturating_sub(self.delay);
        self.delay = delay;
        for (index, times) in self.times.iter_mut().enumerate() {
            if times.calendar.is_none() && times.references.is_empty() {
                continue;
            }
            let slot = children.as_deref_mut().map(|slots| &mut slots[index]);
            if let Some(slot) = slot
                && let Some(child) = slot
            {
                if matches!(child.state, State::New) && child.iteration == 0 {
                    times.restore(child.anchor);
                    *slot = None;
                } else if !matches!(child.state, State::Done(_))
                    && let Some(calendar) = &times.calendar
                    && let Some(end) = calendar.ends.range(child.anchor..).next()
                {
                    child.set_end(end.saturating_sub(shift));
                }
            }
            // Withdraw pending projections, then bind again in dependency
            // order. Already consumed references must never fire twice.
            // Invalidate shared projections first, while the common
            // instance is still present. Only its owner may remove it.
            for shared in [true, false] {
                for link in &mut times.references {
                    let Some(p) = &link.published else { continue };
                    if p.shared != shared {
                        continue;
                    }
                    let queue = if link.end {
                        &mut times.ends
                    } else {
                        &mut times.begins
                    };
                    if queue.contains(&p.at) {
                        if !shared {
                            queue.remove(&p.at);
                        }
                        link.published = None;
                    }
                }
            }
            let Some(calendar) = &mut times.calendar else {
                continue;
            };
            for list in [&mut calendar.begins, &mut calendar.ends] {
                *list = list.iter().map(|t| t.saturating_sub(shift)).collect();
            }
        }
        self.dirty = true;
        true
    }

    pub fn request(&self) -> Option<(Tick, usize)> {
        self.times
            .iter()
            .enumerate()
            .filter_map(|(i, t)| Some((t.next_begin()?, i)))
            .min()
    }
    pub fn due(&mut self, now: Tick) -> Vec<(Tick, usize)> {
        self.dirty = false;
        let mut result = Vec::new();
        for (i, times) in self.times.iter_mut().enumerate() {
            while let Some(at) = times.next_begin()
                && at <= now
            {
                times.pop_begin(at, false);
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
        times.discard_ends_before(start);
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
            || self
                .times
                .iter()
                .any(|t| t.calendar.as_ref().is_some_and(|c| !c.begins.is_empty()))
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

    pub fn first_start(&self, index: usize, child: Option<&Active>) -> Option<Tick> {
        self.first
            .get(&index)
            .copied()
            .or_else(|| child.map(|c| c.anchor))
    }

    pub fn remember(
        &self,
        parent: Tick,
        children: &[Option<Active>],
        history: &mut crate::state::links::SeekHistory,
    ) {
        for (index, child) in children.iter().enumerate() {
            let Some(child) = child else { continue };
            // Numeric starts and calendars are already in the document.
            if child.rejected
                || !child.item.times().any(|(end, time)| {
                    !end && matches!(
                        time,
                        Time::Input(..)
                            | Time::Sync {
                                point: Point::Event(_),
                                ..
                            }
                    )
                })
            {
                continue;
            }
            let ended = match child.state {
                State::Done(t) => Some(t),
                _ => None,
            };
            history.starts.insert(
                child.item.node,
                crate::state::links::SavedStarts {
                    parent,
                    first: self.first.get(&index).copied().unwrap_or(child.anchor),
                    latest: child.anchor,
                    ended,
                    pending: self.times[index].begins.iter().copied().collect(),
                },
            );
        }
    }

    pub fn restore_starts(
        &mut self,
        parent: Tick,
        items: &[Item],
        history: &crate::state::links::SeekHistory,
    ) {
        if !history.starts.is_empty() {
            for (index, item) in items.iter().enumerate() {
                let Some(saved) = history
                    .starts
                    .get(&item.node)
                    .filter(|s| s.parent == parent)
                else {
                    continue;
                };
                self.first.insert(index, saved.first);
                let times = &mut self.times[index];
                times.begins.extend([saved.first, saved.latest]);
                times.begins.extend(saved.pending.iter().copied());
                if let Some(end) = saved.ended {
                    times.ends.insert(end);
                }
            }
        }
        if let Some(landing) = history.landing
            && items
                .get(landing.slot)
                .is_some_and(|i| i.node == landing.node)
        {
            self.restore_link(landing);
        }
    }

    fn restore_link(&mut self, landing: crate::state::links::Landing) {
        self.first.insert(landing.slot, landing.first);
        self.times[landing.slot].insert(false, landing.at);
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
            // A backward seek does not reset a previously resolved
            // restart="never" interval, even before its original start.
            if item.restart == Restart::Never
                && let Some(first) = self.first.get(&i)
            {
                while let Some(at) = times.next_begin().filter(|at| at < first) {
                    times.pop_begin(at, false);
                }
            }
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
                    && times.next_begin().is_some_and(|t| t < child.anchor)
                {
                    times.restore(child.anchor);
                    *slot = None;
                }
            }
            while let Some(at) = times.next_begin() {
                // A clock-only end list cannot create intervals after its
                // last end. Do not keep the parent alive for invalid starts.
                // A future calendar cue can move inside the container
                // after a pause. Keep it pending without arming a wake.
                if at >= self.limit {
                    break;
                }
                if item.end.is_some() && !times.open_end && times.deadline(at).is_none() {
                    if times.calendar.is_some() {
                        break;
                    }
                    times.clear_begins();
                    break;
                }
                if let Some(current) = slot.as_mut() {
                    if at <= current.anchor {
                        times.pop_begin(at, false);
                        continue;
                    }
                    if item.restart == Restart::Never {
                        if current.anchor <= now {
                            times.clear_begins();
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
                        times.pop_begin(at, false);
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
                        if let Some(calendar) = &mut times.calendar {
                            calendar.ends.remove(&at);
                        }
                    }
                }
                times.pop_begin(at, at > now);
                if at <= now {
                    times.discard_ends_before(at);
                }
                let end = times.deadline(at);
                if end.is_none() && item.end.is_some() && !times.open_end {
                    continue;
                }
                let mut child = Active::interval(item, at, end.unwrap_or(Tick::MAX), self.limit);
                child.waiting_end = end.is_none() && item.end.is_some();
                if let Some(previous) = slot {
                    self.first.entry(i).or_insert(previous.anchor);
                }
                if let Some(first) = self.first.get_mut(&i) {
                    *first = (*first).min(at);
                }
                *slot = Some(child);
                if let Some(observer) = self.sources.get_mut(&i) {
                    observer.iteration = None;
                    observer.ended = false;
                }
                changed = true;
            }
            // Past end events cannot terminate a future start. The current
            // interval already owns its resolved cutoff.
            times.discard_ends_before(now);
        }
        changed
    }
}
