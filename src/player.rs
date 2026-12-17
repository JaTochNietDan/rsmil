use crate::playlist::{EndSync, Fill, Item, Kind, MediaType};
mod events;
pub mod exclusive;
use crate::timing::{Input, Tick};
use anyhow::{Context, Result};
use std::{cmp::Reverse, collections::BinaryHeap};
use url::Url;
pub(crate) struct Traversals {
    pub(crate) document_now: Tick,
    link_offset: Tick,
    signals: std::collections::HashMap<Input, Tick>,
    model: Option<Box<crate::state::Model>>,
}
impl Traversals {
    fn model(&mut self) -> &mut crate::state::Model {
        self.model
            .get_or_insert_with(|| Box::new(crate::state::Model::empty()))
    }
    fn traverse(&mut self, node: roxmltree::NodeId) {
        let target = match self.model.as_mut() {
            Some(model) => model.cue_link(node),
            None => Some(node),
        };
        if let Some(target) = target {
            self.signals.insert(Input::Traverse(target), 0);
        }
    }

    fn accepts(&mut self, item: &Item) -> bool {
        item.guard.as_ref().is_none_or(|x| self.model().accepts(x))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Signal<'a> {
    User(Input),
    Automatic(&'a Traversals),
}

pub trait Decoder {
    fn area_changed(&self, _node: roxmltree::NodeId, _span: crate::area::events::Span) {}
    fn continuous(&self) -> bool {
        false
    }
    fn lookahead(&self, _url: &Url, _text: bool) {}
    fn prefetch(&self, url: &Url) -> Result<Box<dyn Playback>>;
    fn inline(
        &self,
        text: crate::playlist::Inline,
        visual: crate::transition::Visual,
        offset: Tick,
    ) -> Box<dyn Playback>;
    fn failed(&self, err: anyhow::Error);
    fn start(
        &self,
        src: &Url,
        clip: crate::timing::Clip,
        media_type: MediaType,
        text: Option<std::sync::Arc<crate::smil_text::External>>,
        sound: Option<std::sync::Arc<crate::layout::Sound>>,
        visual: crate::transition::Visual,
    ) -> Result<Box<dyn Playback>>;
}

pub trait Playback {
    fn pause(&mut self, _mode: Option<exclusive::Pause>) -> Result<()> {
        Ok(())
    }
    // A forecast is only useful for offsets that must fire before natural EOF.
    fn remaining(&self) -> Option<Tick> {
        None
    }
    fn discrete(&self) -> bool {
        false
    }
    fn finished(&mut self) -> Result<bool>;
    // Release decoding and audio resources while keeping the last visual layer.
    fn freeze(self: Box<Self>) -> Option<Box<dyn Playback>> {
        None
    }
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Done(Tick),
    Wake(Tick),
}

// Original cue starts stay sorted on the immutable playlist. Allocate
// a queue only for links which actually schedule additional copies.
type Repeats = BinaryHeap<Reverse<(Tick, usize)>>;

// Resolve wrapper offsets only as a sequence reaches each syncbase. A
// preceding video may have an unknown duration until the decoder reaches EOF.
// Keep one upcoming activation per wrapper, even for indefinite legacy copies.
#[derive(Default)]
struct SequenceCues {
    // Absolute deadline, child index, window index, sequence cursor.
    due: BinaryHeap<Reverse<(Tick, usize, usize, Tick)>>,
}

impl SequenceCues {
    fn schedule(
        &mut self,
        items: &[Item],
        child: usize,
        mut index: usize,
        base: Tick,
        now: Tick,
        pending: &mut Traversals,
    ) {
        let link = items[child].sequence_link.as_ref().unwrap();
        let elapsed = now.saturating_sub(base);
        while let Some(window) = link.windows.get(index) {
            let (active, next) = window.starts(elapsed);
            if active.is_some() {
                pending.traverse(link.node);
            }
            if let Some(next) = next {
                self.due
                    .push(Reverse((base.saturating_add(next), child, index, base)));
                break;
            }
            index += 1;
        }
    }
    fn fire(&mut self, items: &[Item], now: Tick, pending: &mut Traversals) {
        while let Some(&Reverse((at, child, index, base))) = self.due.peek() {
            if at > now {
                break;
            }
            self.due.pop();
            self.schedule(items, child, index, base, now, pending);
        }
    }
}

/// One interval, with offsets resolved into document time when its syncbase is known.
pub struct Active<'a> {
    item: &'a Item,
    resolved: Option<Box<Kind>>,
    model: Option<Box<crate::state::Model>>,
    anchor: Tick,
    period: Option<Tick>,
    active_end: Tick,
    calendar_end: Tick,
    waiting_end: bool,
    forecast: Option<Tick>,
    earliest_end: Tick,
    visual_end: Tick,
    transition_end: Option<Tick>,
    iteration: u64,
    sequence_cues: Option<Box<SequenceCues>>,
    area_clocks: Vec<crate::area::events::Clock<'a>>,
    next_cue: usize,
    cue_repeats: Option<Box<Repeats>>,
    observed: Option<u64>,
    predicted: usize,
    rejected: bool,
    start: Tick,
    limit: Tick,
    state: State<'a>,
    held: Vec<Box<dyn Playback>>,
    gap: Vec<Box<dyn Playback>>,
}

enum State<'a> {
    New,
    Retry(Tick),
    Holding,
    Frozen {
        _player: Box<dyn Playback>,
    },
    Media(Box<dyn Playback>),
    Seq {
        index: usize,
        cursor: Tick,
        link_start: Option<Tick>,
        child: Option<Box<Active<'a>>>,
    },
    Priority(crate::priority::Running<'a>),
    Exclusive(Box<exclusive::Running<'a>>),
    Par {
        children: Vec<Option<Active<'a>>>,
        events: Option<Box<events::Events>>,
    },
    Done(Tick),
}

impl<'a> Active<'a> {
    pub fn new(item: &'a Item, base: Tick, parent_limit: Tick) -> Self {
        Self::new_at(item, base, parent_limit, 0)
    }

    fn new_at(item: &'a Item, base: Tick, parent_limit: Tick, delay: Tick) -> Self {
        let start = item.begin.resolve(base);
        let mut calendar_end = Tick::MAX;
        let mut end = None;
        for (_, time) in item.times().filter(|(is_end, _)| *is_end) {
            let at = match time {
                crate::timing::Time::Document { at, .. } => {
                    let local = at.saturating_sub(delay);
                    if local >= start {
                        calendar_end = calendar_end.min(at);
                    }
                    local
                }
                _ => time.resolve(base),
            };
            if at >= start {
                end = Some(end.unwrap_or(Tick::MAX).min(at));
            }
        }
        let end = end.unwrap_or(if item.end.is_some() { start } else { Tick::MAX });
        let mut child = Self::interval(item, start, end, parent_limit);
        child.calendar_end = calendar_end;
        child
    }

    pub(crate) fn scheduled_end(item: &'a Item, base: Tick, limit: Tick) -> Option<Tick> {
        Self::new(item, base, limit).boundary(true, false)
    }

    // A future branch has no live interval yet. Use the same simple
    // duration and active cutoff as playback, including fractional counts.
    pub(crate) fn first_limit(item: &'a Item, base: Tick, start: Tick) -> Tick {
        let end = item
            .times()
            .filter_map(|(end, time)| match (end, time) {
                (true, crate::timing::Time::Offset(value)) => base.checked_add(value),
                _ => None,
            })
            .filter(|at| *at >= start)
            .min()
            .unwrap_or(Tick::MAX);
        Self::interval(item, start, end, Tick::MAX).limit
    }

    pub(crate) fn resolved_end(
        item: &'a Item,
        start: Tick,
        end: Tick,
        limit: Tick,
    ) -> Option<Tick> {
        Self::interval(item, start, end, limit).boundary(true, false)
    }

    fn interval(item: &'a Item, start: Tick, end: Tick, parent_limit: Tick) -> Self {
        let repeat_end = item
            .repeat_dur
            .map_or(Tick::MAX, |d| start.saturating_add(d));
        let earliest_end = start.saturating_add(item.min).min(parent_limit);
        let latest_end = if item.max == Tick::MAX {
            parent_limit
        } else {
            parent_limit.min(start.saturating_add(item.max))
        };
        // A SMIL 1.0 end limits each copy. Modern end values instead
        // constrain the complete active interval.
        let active_end = if item.legacy_repeat {
            latest_end
        } else {
            latest_end.min(end.max(earliest_end)).min(repeat_end)
        };
        let mut active = Self {
            item,
            resolved: None,
            model: None,
            anchor: start,
            period: None,
            iteration: 0,
            sequence_cues: None,
            area_clocks: Vec::new(),
            next_cue: 0,
            cue_repeats: None,
            observed: None,
            predicted: 0,
            rejected: false,
            active_end,
            calendar_end: Tick::MAX,
            waiting_end: false,
            forecast: None,
            earliest_end,
            visual_end: match item.fill {
                Fill::Hold | Fill::Freeze => parent_limit,
                _ => active_end.max(earliest_end),
            },
            transition_end: None,
            start,
            limit: active_end,
            state: State::New,
            held: Vec::new(),
            gap: Vec::new(),
        };
        if item.legacy_repeat && end != Tick::MAX {
            active.bind_legacy_end(end);
        } else if let Some(period) = item.dur {
            active.bind_period(period);
        }
        active
    }

    fn bind_legacy_end(&mut self, end: Tick) {
        self.waiting_end = false;
        let span = end.saturating_sub(self.anchor).max(0);
        self.bind_period(self.item.dur.unwrap_or(Tick::MAX).min(span));
    }

    // A measured simple duration has the same repeat, min/max and parent
    // constraints as one known when the playlist was parsed.
    fn bind_period(&mut self, period: Tick) {
        self.period = Some(period);
        if period != Tick::MAX
            && let Some(count) = self.item.repetitions
        {
            let span = if self.item.legacy_repeat {
                crate::timing::legacy_span(period, self.item.repeat_delay(), count)
            } else {
                (period as f64 * count) as Tick
            };
            let count_end = self.anchor.saturating_add(span);
            self.active_end = self.active_end.min(count_end);
        }
        self.limit = self.active_end.min(self.start.saturating_add(period));
        if !matches!(self.item.fill, Fill::Freeze | Fill::Hold) {
            self.visual_end = self.active_end.max(self.earliest_end);
        }
    }

    // A known end is the active boundary, not an iteration's simple end
    // or the time at which a frozen visual is finally removed.
    fn boundary(&self, end: bool, anticipate: bool) -> Option<Tick> {
        if !end {
            return Some(self.anchor);
        }
        if let State::Done(t) = self.state {
            return Some(t);
        }
        if self.waiting_end {
            return None;
        }
        if self.period.is_some() || self.item.end.is_some() {
            let end = self.active_end.max(self.earliest_end);
            return (end != Tick::MAX).then_some(end);
        }
        if anticipate { self.forecast } else { None }
    }

    fn set_end(&mut self, end: Tick) {
        self.waiting_end = false;
        self.active_end = self.active_end.min(end.max(self.earliest_end));
        self.limit = self.limit.min(self.active_end);
        if !matches!(self.item.fill, Fill::Freeze | Fill::Hold) {
            self.visual_end = self.active_end.max(self.earliest_end);
        }
    }

    pub fn pause(&mut self, mode: Option<exclusive::Pause>) -> Result<()> {
        for frame in self.held.iter_mut().chain(&mut self.gap) {
            frame.pause(mode)?;
        }
        match &mut self.state {
            State::Media(p) | State::Frozen { _player: p } => p.pause(mode)?,
            State::Seq { child: Some(c), .. } => c.pause(mode)?,
            State::Par { children, .. } => {
                for c in children.iter_mut().flatten() {
                    c.pause(mode)?;
                }
            }
            State::Exclusive(r) => r.pause(mode)?,
            State::Priority(r) => r.pause(mode)?,
            _ => {}
        }
        Ok(())
    }

    fn shift(&self) -> Tick {
        self.model
            .as_ref()
            .and_then(|m| m.links.as_ref())
            .map_or(0, |r| r.shift)
    }

    fn destination_time(
        &self,
        route: &crate::state::links::Destination,
        now: Tick,
        history: &mut crate::state::links::SeekHistory,
    ) -> Option<Tick> {
        let mut item = self.item;
        history.interrupted = None;
        let mut resolved = None;
        let mut live = Some(self);
        let mut shift: Tick = 0;
        let (mut lower, mut upper) = (0, Tick::MAX);
        for (depth, parent) in route.path.iter().enumerate() {
            // A live parent's start already includes all outer repetitions.
            // For future sequence branches, use the compiled schedule.
            let (start, end) = if let Some(active) = live {
                shift = active.start.saturating_sub(parent.first);
                (active.start, active.limit)
            } else {
                let start = parent.first.saturating_add(shift);
                let end = if parent.limit == Tick::MAX {
                    Tick::MAX
                } else {
                    parent.limit.saturating_add(shift)
                };
                (start, end)
            };
            lower = start.clamp(lower, upper);
            upper = end.clamp(lower, upper);
            let (Kind::Seq(items) | Kind::Par(items, _)) = &item.kind else {
                unreachable!("only sequence and parallel branches have scheduled paths")
            };
            if parent.unresolved {
                let playing = live.and_then(|active| match &active.state {
                    State::Seq {
                        index,
                        child: Some(child),
                        ..
                    } if child.anchor <= now
                        && !matches!(child.state, State::New | State::Done(_)) =>
                    {
                        Some(*index)
                    }
                    _ => None,
                });
                let delta = history.resolve(&items[..parent.slot], playing, start, upper, now);
                shift = shift.saturating_add(delta);
            }
            item = &items[parent.slot];
            if route.first.is_none()
                && depth + 1 == route.path.len()
                && let Some(Self {
                    state:
                        State::Par {
                            children,
                            events: Some(events),
                        },
                    ..
                }) = live
            {
                // Without an interval, ordinary activation starts this child
                // in place. Do not rebuild unrelated playing media.
                resolved = Some(events.first_start(parent.slot, children[parent.slot].as_ref())?);
            }
            live = live.and_then(|active| match &active.state {
                State::Seq { index, child, .. } if *index == parent.slot => child.as_deref(),
                State::Par { children, .. } => children.get(parent.slot).and_then(Option::as_ref),
                _ => None,
            });
        }
        // A repeat changes start but leaves the interval anchor intact.
        let first = route
            .first
            .map(|t| t.saturating_add(shift))
            .or(resolved)
            .unwrap_or_else(|| now.clamp(lower, upper));
        let at = match live {
            Some(active)
                if active.anchor <= now
                    && now < active.active_end.max(active.earliest_end)
                    && !matches!(active.state, State::Done(_)) =>
            {
                active.anchor
            }
            _ => first,
        };
        history.landing = if route.first.is_none() {
            Some(crate::state::links::Landing {
                node: item.node,
                slot: route.path.last()?.slot,
                first,
                at,
            })
        } else {
            None
        };
        Some(at.clamp(lower, upper))
    }

    fn remember_starts(&self, history: &mut crate::state::links::SeekHistory) {
        match &self.state {
            State::Seq {
                child: Some(child), ..
            } => child.remember_starts(history),
            State::Par { children, events } => {
                if let Some(events) = events {
                    events.remember(self.start, children, history);
                }
                for child in children.iter().flatten() {
                    child.remember_starts(history);
                }
            }
            _ => {}
        }
    }

    fn seek(&mut self, input: Input, elapsed: Tick, automatic: bool) -> bool {
        let Some(mut model) = self.model.take() else {
            return false;
        };
        let sought = model.links.as_mut().is_some_and(|routes| {
            let now = elapsed.saturating_add(routes.shift);
            let Some(target) = routes.seek(input, automatic) else {
                return false;
            };
            let Some(at) = self.destination_time(&target, now, &mut routes.history) else {
                return false;
            };
            self.remember_starts(&mut routes.history);
            routes.history.rewind(at);
            routes.shift = at.saturating_sub(elapsed);
            // Release decoders before sampling the new position. Keep state
            // and the presentation surface across the jump.
            *self = Self::new(self.item, 0, Tick::MAX);
            true
        });
        self.model = Some(model);
        sought
    }

    pub fn input(&mut self, input: Input, elapsed: Tick) {
        let now = elapsed.saturating_add(self.shift());
        if let Input::Activate(node) = input {
            if self.seek(input, elapsed, false) {
                return;
            }
            if let Some(target) = self
                .model
                .as_ref()
                .and_then(|m| m.links.as_ref())
                .and_then(|links| links.destination(node))
            {
                if self.seek(Input::Traverse(target), elapsed, false) {
                    return;
                }
                self.dispatch(Signal::User(Input::Traverse(target)), now);
            }
        }
        self.dispatch(Signal::User(input), now)
    }

    pub(crate) fn dispatch(&mut self, input: Signal, now: Tick) {
        if now < self.start || now >= self.limit || matches!(self.state, State::Done(_)) {
            return;
        }
        for clock in &mut self.area_clocks {
            for &(trigger, end, offset) in &clock.plan.triggers {
                let delta = match input {
                    Signal::User(event) => (trigger == event).then_some(0),
                    Signal::Automatic(batch) => batch.signals.get(&trigger).copied(),
                };
                if let Some(delta) = delta {
                    clock.insert(
                        end,
                        now.saturating_sub(clock.origin)
                            .saturating_add(delta)
                            .saturating_add(offset),
                    );
                }
            }
        }
        for (end, t) in self.item.times() {
            if end
                && let crate::timing::Time::Input(trigger, offset) = t
                && match input {
                    Signal::User(value) => trigger == value,
                    Signal::Automatic(batch) => {
                        matches!(trigger, Input::StateChange(_))
                            && batch.signals.contains_key(&trigger)
                    }
                }
            {
                self.set_end(now.saturating_add(offset));
            }
        }
        match &mut self.state {
            State::Seq {
                child: Some(child), ..
            } => child.dispatch(input, now),
            State::Priority(running) => running.input(input, now),
            State::Exclusive(running) => running.input(input, now),
            State::Par { children, events } => {
                if let Some(events) = events {
                    events.input(input, now);
                }
                for child in children.iter_mut().flatten() {
                    child.dispatch(input, now);
                }
            }
            _ => {}
        }
    }

    pub fn step(&mut self, elapsed: Tick, decoder: &dyn Decoder) -> Result<Step> {
        let shift = self.shift();
        let now = elapsed.saturating_add(shift);
        // Deliver only after the full tree has advanced. A target that precedes
        // its source in document order must see the same activation as one after it.
        // Move this run's model through one complete scheduling pass. Sibling
        // updates are visible in document order without shared mutable state.
        let mut pending = Traversals {
            document_now: elapsed,
            link_offset: 0,
            signals: Default::default(),
            model: self.model.take().or_else(|| self.item.initial.clone()),
        };
        let step = self.step_inner(now, decoder, &mut pending)?;
        self.model = pending.model.take();
        if !pending.signals.is_empty() && !matches!(step, Step::Done(_)) {
            let mut links: Vec<_> = pending
                .signals
                .keys()
                .filter_map(|k| match k {
                    Input::Traverse(id) => Some(*id),
                    _ => None,
                })
                .collect();
            links.sort_unstable_by_key(|id| id.get());
            if !links
                .into_iter()
                .any(|id| self.seek(Input::Traverse(id), elapsed, true))
            {
                self.dispatch(Signal::Automatic(&pending), now);
            }
            return Ok(Step::Wake(elapsed));
        }
        // Re-arm automatic navigation once the seek has settled. A later
        // repetition can legitimately cross the same link again.
        if matches!(step, Step::Wake(t) if t > now)
            && let Some(routes) = self.model.as_mut().and_then(|m| m.links.as_mut())
        {
            routes.settled();
        }
        Ok(match step {
            Step::Wake(Tick::MAX) => step,
            Step::Wake(at) => Step::Wake(at.saturating_sub(shift)),
            Step::Done(at) => Step::Done(at.saturating_sub(shift)),
        })
    }

    pub(crate) fn step_inner(
        &mut self,
        now: Tick,
        decoder: &dyn Decoder,
        pending: &mut Traversals,
    ) -> Result<Step> {
        for frames in [&mut self.held, &mut self.gap] {
            frames.retain_mut(|frame| match frame.finished() {
                Ok(done) => !done,
                Err(err) => {
                    decoder.failed(err);
                    false
                }
            });
        }
        let outer_clock = pending.link_offset;
        let result = self.advance(now, decoder, pending);
        pending.link_offset = outer_clock;
        let step = match result {
            Err(err)
                if self.item.templates.is_some()
                    || matches!(self.item.kind, Kind::Media { .. } | Kind::Prefetch(_)) =>
            {
                decoder.failed(err);
                // Preserve scheduled boundaries. An indefinite failed source has
                // no next boundary, so reopen it in signage mode instead of
                // leaving a permanent blank screen.
                if self.period == Some(Tick::MAX) && decoder.continuous() {
                    let retry = now.saturating_add(5000).min(self.limit);
                    self.state = State::Retry(retry);
                    Ok(Step::Wake(retry))
                } else if self.limit != Tick::MAX
                    && (self.period.is_some() || self.item.end.is_some())
                {
                    self.state = State::Holding;
                    Ok(Step::Wake(self.limit))
                } else {
                    self.state = State::Holding;
                    Ok(self.finish(now))
                }
            }
            result => result,
        }?;
        // min may extend an interval after its last iteration. Already-frozen
        // frames are retained until the extended end, without restarting media.
        let mut step = match step {
            Step::Done(t) if now < t => Step::Wake(t),
            Step::Wake(t) if !matches!(self.state, State::New | State::Done(_)) => {
                let next = self
                    .cue_deadline()
                    .map_or(t, |(at, _)| self.start.saturating_add(at).min(t));
                let sequence = self
                    .sequence_cues
                    .as_ref()
                    .and_then(|q| q.due.peek())
                    .map(|entry| entry.0.0);
                let next = sequence.map_or(next, |t| t.min(next));
                Step::Wake(
                    self.area_clocks
                        .iter()
                        .filter_map(|clock| clock.next())
                        .fold(next, Tick::min),
                )
            }
            other => other,
        };
        if self.item.publish.is_some() && now >= self.anchor {
            if let Step::Wake(wake) = &mut step
                && let Some(end) = self.boundary(true, true)
            {
                *wake = (*wake).min(self.project_end(end, now, pending));
            }
            self.publish(&step, now, pending);
        }
        Ok(step)
    }

    // A container can stop or repeat without stepping its children at
    // the cutoff. Notify external dependents before releasing the subtree.
    // The deadline is in the caller's clock. A suspended child has no
    // running local clock with which to shorten that deadline.
    pub(crate) fn interrupt(
        &mut self,
        at: Tick,
        now: Tick,
        delay: Option<Tick>,
        pending: &mut Traversals,
    ) {
        if self.rejected || matches!(self.state, State::Done(_)) {
            return;
        }
        let at = match delay {
            Some(shift) => self
                .boundary(true, false)
                .map_or(at, |end| at.min(end.saturating_add(shift))),
            None => at,
        };
        self.end_children(at, now, delay, pending);
        if self.observed.is_some() {
            self.publish(&Step::Done(at), now, pending);
        }
    }

    fn end_children(&mut self, at: Tick, now: Tick, delay: Option<Tick>, pending: &mut Traversals) {
        match &mut self.state {
            State::Seq {
                child: Some(child), ..
            } => child.interrupt(at, now, delay, pending),
            State::Par { children, .. } => {
                for child in children.iter_mut().flatten() {
                    child.interrupt(at, now, delay, pending);
                }
            }
            State::Exclusive(group) => group.interrupt(at, now, delay, pending),
            State::Priority(group) => group.interrupt(at, now, delay, pending),
            _ => {}
        }
    }

    // Keep predictions with the source until a particular offset falls
    // due. A pause, restart or early end can move all remaining deadlines
    // without leaving stale start or end instances in other containers.
    fn project_end(&mut self, end: Tick, now: Tick, pending: &mut Traversals) -> Tick {
        let Some(plan) = &self.item.publish else {
            return Tick::MAX;
        };
        if self.rejected || end == Tick::MAX {
            return Tick::MAX;
        }
        for &offset in &plan.forecast[self.predicted..] {
            let due = end.saturating_add(offset);
            if due > now {
                return due;
            }
            pending.signals.insert(
                Input::Forecast(self.item.node, offset),
                end.saturating_sub(now),
            );
            self.predicted += 1;
        }
        Tick::MAX
    }

    fn publish(&mut self, step: &Step, now: Tick, pending: &mut Traversals) {
        use crate::timing::{Event, Point};
        let flags = self.item.publish.as_ref().unwrap();
        if self.rejected || self.observed == Some(u64::MAX) {
            return;
        }
        if let Step::Done(at) = *step {
            self.project_end(at, now, pending);
        }
        // Traversing an entire interval during a seek resolves syncbases,
        // but must not synthesize playback events for the skipped media.
        let skipped = matches!(step, Step::Done(_))
            && self.observed.is_none()
            && pending
                .model
                .as_ref()
                .and_then(|m| m.links.as_ref())
                .is_some_and(|r| r.history.rebuilding);
        let mut send = |point, at: Tick| {
            pending.signals.insert(
                Input::Boundary(self.item.node, point),
                at.saturating_sub(now),
            );
        };
        let first = self.observed.is_none();
        if first {
            self.observed = Some(self.iteration);
            if flags.begin {
                send(Point::Begin, self.anchor);
            }
            if flags.begin_event && !skipped && !matches!(step,Step::Done(t) if *t<now) {
                send(Point::Event(Event::Begin), self.anchor);
            }
        } else if self.observed != Some(self.iteration)
            && !matches!(self.state, State::New | State::Done(_))
        {
            self.observed = Some(self.iteration);
            if flags.repeat {
                send(
                    Point::Event(Event::Repeat(Some(self.iteration))),
                    self.start,
                );
                send(Point::Event(Event::Repeat(None)), self.start);
            }
        }
        if let Step::Done(at) = *step {
            self.observed = Some(u64::MAX);
            if flags.end {
                send(Point::End, at);
            }
            if flags.end_event && !skipped && (!first || at == now) {
                send(Point::Event(Event::End), at);
            }
        }
    }

    fn visual(
        &self,
        now: Tick,
        region: crate::layout::Region,
        effects: crate::transition::Effects,
        link_offset: Tick,
    ) -> crate::transition::Visual {
        let copy = self.item.legacy_repeat;
        let natural_active_end = self.period.is_none()
            && self.item.end.is_none()
            && (copy || self.item.repetitions == Some(1.));
        let anchor = if copy { self.start } else { self.anchor };
        let end = if copy { self.limit } else { self.active_end };
        let visual_end = if copy { self.limit } else { self.visual_end };
        crate::transition::Visual {
            natural_active_end,
            paused: None,
            link_offset,
            simple_start: self.start,
            simple_offset: now.saturating_sub(self.start),
            frozen_time: None,
            node: self.item.node,
            region,
            effects,
            started: std::time::Instant::now(),
            offset: now.saturating_sub(anchor),
            duration: if visual_end == Tick::MAX {
                Tick::MAX
            } else {
                visual_end.saturating_sub(anchor)
            },
            active_duration: if end == Tick::MAX {
                Tick::MAX
            } else {
                end.saturating_sub(anchor)
            },
            minimum_duration: self.earliest_end.saturating_sub(anchor).max(0),
            natural_end: natural_active_end
                && visual_end == end
                && (visual_end == Tick::MAX
                    || !matches!(self.item.fill, Fill::Freeze | Fill::Hold)),
        }
    }

    fn cue_deadline(&self) -> Option<(Tick, usize)> {
        let first = self
            .item
            .cues
            .get(self.next_cue)
            .map(|cue| (cue.window.begin, self.next_cue));
        let repeat = self
            .cue_repeats
            .as_ref()
            .and_then(|queue| queue.peek())
            .map(|entry| entry.0);
        first.into_iter().chain(repeat).min()
    }

    fn advance_link(
        clock: &mut crate::area::events::Clock,
        later: &mut [crate::area::events::Clock],
        now: Tick,
        decoder: &dyn Decoder,
        pending: &mut Traversals,
    ) {
        let (activated, changed) = clock.advance(now, pending.document_now, later);
        let plan = clock.plan;
        if activated && plan.cue {
            pending.traverse(plan.node);
        }
        if plan.manual
            && let Some(span) = changed
        {
            decoder.area_changed(plan.node, span);
        }
    }

    fn fire_cues(&mut self, elapsed: Tick, pending: &mut Traversals) {
        while let Some((at, index)) = self.cue_deadline() {
            if at > elapsed {
                break;
            }
            if index == self.next_cue {
                self.next_cue += 1;
            } else if let Some(queue) = &mut self.cue_repeats {
                queue.pop();
            }
            let cue = &self.item.cues[index];
            if cue.wrapper && self.iteration != 0 {
                continue;
            }
            let (active, next) = cue.window.starts(elapsed);
            if let Some(next) = next {
                self.cue_repeats
                    .get_or_insert_with(Default::default)
                    .push(Reverse((next, index)));
            }
            if active.is_none() {
                continue;
            }
            pending.traverse(cue.node);
        }
    }

    fn advance(
        &mut self,
        now: Tick,
        decoder: &dyn Decoder,
        pending: &mut Traversals,
    ) -> Result<Step> {
        if let State::Done(t) = self.state {
            return Ok(Step::Done(t));
        }
        if now >= self.limit {
            self.end_children(self.limit, now, Some(0), pending);
        }
        // Resolve before late-join arithmetic so progress, repeats and
        // syncbase listeners all use the measured panel, even on frame one.
        let mut guard_checked = false;
        if self.resolved.is_none()
            && self.start <= now
            && now < self.limit
            && let Some(attrs) = self.item.templates.as_ref().filter(|t| t.measure_text)
        {
            if !pending.accepts(self.item) {
                self.rejected = true;
                self.earliest_end = self.start;
                return Ok(self.finish(self.start));
            }
            guard_checked = true;
            let kind = attrs.render(&self.item.kind, pending.model())?;
            let Kind::Inline {
                content: crate::playlist::Inline::Text(text),
                region,
                ..
            } = kind.as_ref()
            else {
                unreachable!("only moving inline text needs activation-time measurement")
            };
            let period = text.motion_duration(region.logical_size());
            if period > 0 {
                self.bind_period(period);
            }
            self.resolved = Some(kind);
        }
        if self.item.repetitions != Some(1.)
            && let Some(period) = self.period
            && (period > 0 || self.item.repeat_delay() > 0)
            && now >= self.limit
        {
            if now >= self.active_end {
                return Ok(self.finish(self.active_end));
            }
            // Compute the current iteration directly, including on a late join or resume.
            let elapsed = i128::from(now) - i128::from(self.anchor);
            let delay = i128::from(self.item.repeat_delay());
            let cycle = i128::from(period) + delay;
            // During the gap, select the upcoming copy and wait for its start.
            let index = (elapsed + delay) / cycle;
            let start =
                (i128::from(self.anchor) + index * cycle).min(i128::from(Tick::MAX)) as Tick;
            self.prepare_repeat(index as u64, start, now);
            self.limit = self.active_end.min(self.start.saturating_add(period));
        }
        if now >= self.limit {
            return Ok(self.finish(self.limit));
        }
        if now < self.start {
            return Ok(Step::Wake(self.start.min(self.limit)));
        }
        if self.item.legacy_repeat && matches!(self.state, State::New) {
            self.held.clear();
        }
        if matches!(self.state, State::New) && !guard_checked && !pending.accepts(self.item) {
            self.rejected = true;
            self.earliest_end = self.start;
            return Ok(self.finish(self.start));
        }
        // A timed link belongs to its container iteration, even when the linked
        // media start later, repeat independently or sit inside a sequence.
        if self.item.link_clock {
            pending.link_offset = now.saturating_sub(self.start);
        }
        // Exclusive pause subtracts suspended time before reaching this point.
        // Late joins skip expired areas. Retrying a decoder never rewinds cues.
        let elapsed = now.saturating_sub(self.start);
        if self.area_clocks.is_empty() {
            self.area_clocks.extend(
                self.item
                    .event_links
                    .iter()
                    .map(|plan| crate::area::events::Clock::new(plan, self.start)),
            );
        }
        let mut remaining = self.area_clocks.as_mut_slice();
        while let Some((clock, later)) = remaining.split_first_mut() {
            Self::advance_link(clock, later, now, decoder, pending);
            remaining = later;
        }
        self.fire_cues(elapsed, pending);
        if let Some(queue) = &mut self.sequence_cues
            && let Kind::Seq(items) = &self.item.kind
        {
            queue.fire(items, now, pending);
        }
        let retrying = if let State::Retry(at) = self.state {
            if now < at {
                return Ok(Step::Wake(at));
            }
            self.state = State::New;
            true
        } else {
            false
        };
        if matches!(self.state, State::New) {
            // Interpolate on activation. A decoder retry or simple repeat keeps
            // the same values. An interval restart gets a fresh Active.
            if self.resolved.is_none()
                && let Some(attrs) = &self.item.templates
            {
                self.resolved = Some(attrs.render(&self.item.kind, pending.model())?);
            }
            self.state = match self.resolved.as_deref().unwrap_or(&self.item.kind) {
                Kind::Inline {
                    content,
                    region,
                    effects,
                } => {
                    let player = decoder.inline(
                        content.clone(),
                        self.visual(now, *region, *effects, pending.link_offset),
                        now.saturating_sub(self.start),
                    );
                    if self.period.is_none() && self.item.end.is_none() {
                        self.state = State::Media(player);
                        return Ok(self.complete(self.start));
                    }
                    State::Media(player)
                }
                Kind::Prefetch(src) => State::Media(decoder.prefetch(src)?),
                Kind::Media {
                    src,
                    clip,
                    media_type,
                    text,
                    sound,
                    region,
                    effects,
                } => {
                    let visual = self.visual(now, *region, *effects, pending.link_offset);
                    if *media_type == MediaType::Image
                        && self.period.is_none()
                        && self.item.end.is_none()
                    {
                        if self.item.fill != Fill::Remove {
                            self.state = State::Media(decoder.start(
                                src,
                                *clip,
                                *media_type,
                                None,
                                None,
                                visual,
                            )?);
                        }
                        return Ok(self.complete(self.start));
                    }
                    let late = if retrying {
                        0
                    } else {
                        now.saturating_sub(self.start)
                    };
                    let range = if text.is_some() {
                        *clip
                    } else {
                        clip.late(late)
                    };
                    if range.expired() {
                        return Ok(
                            self.complete(self.start.saturating_add(clip.duration_ms().unwrap()))
                        );
                    }
                    State::Media(
                        decoder
                            .start(src, range, *media_type, text.clone(), sound.clone(), visual)
                            .with_context(|| format!("opening {src}"))?,
                    )
                }
                Kind::Edit(edit) => {
                    // Invalid data references have no effect on timing.
                    match pending.model().apply(edit) {
                        Ok(mut mask) => {
                            while mask != 0 {
                                let index = mask.trailing_zeros() as usize;
                                pending.signals.insert(Input::StateChange(index), 0);
                                mask &= mask - 1;
                            }
                        }
                        Err(error) => eprintln!("SMIL state: {error}"),
                    }
                    self.state = State::Holding;
                    return Ok(self.complete(self.start));
                }
                Kind::Choice(items) => State::Seq {
                    index: items
                        .iter()
                        .position(|i| pending.accepts(i))
                        .unwrap_or(items.len()),
                    cursor: self.start,
                    link_start: None,
                    child: None,
                },
                Kind::Seq(_) => State::Seq {
                    index: 0,
                    cursor: self.start,
                    link_start: None,
                    child: None,
                },
                Kind::Priority(_) => State::Priority(Default::default()),
                Kind::Exclusive(..) => {
                    let Kind::Exclusive(items, policies) = &self.item.kind else {
                        unreachable!()
                    };
                    State::Exclusive(Box::new(exclusive::Running::new(
                        items, policies, self.start, self.limit,
                    )))
                }
                Kind::Par(..) => {
                    let Kind::Par(items, order) = &self.item.kind else {
                        unreachable!()
                    };
                    let child_limit = self.item.parallel_limit(items, self.start, self.limit);
                    if order.is_empty() {
                        State::Par {
                            children: items
                                .iter()
                                .map(|i| Some(Self::new(i, self.start, child_limit)))
                                .collect(),
                            events: None,
                        }
                    } else {
                        let mut children: Vec<_> = items.iter().map(|_| None).collect();
                        let mut events =
                            Box::new(events::Events::new(items, self.start, child_limit));
                        events.realign(pending.document_now.saturating_sub(now), None);
                        if let Some(routes) = pending.model.as_ref().and_then(|m| m.links.as_ref())
                        {
                            events.restore_starts(self.start, items, &routes.history);
                        }
                        events.bind(&mut children, items, order, now, true, pending);
                        State::Par {
                            children,
                            events: Some(events),
                        }
                    }
                }
            };
        }
        let natural_end = match &mut self.state {
            State::Media(player) => {
                if !player.finished()? {
                    if player.discrete() && self.period.is_none() && self.item.end.is_none() {
                        return Ok(self.complete(self.start));
                    }
                    if self.forecast.is_none()
                        && self.period.is_none()
                        && self.item.end.is_none()
                        && self.item.repetitions == Some(1.)
                        && let Some(remaining) = player.remaining()
                    {
                        self.forecast = Some(
                            now.saturating_add(remaining)
                                .min(self.active_end)
                                .max(self.earliest_end),
                        );
                    }
                    return Ok(Step::Wake(self.limit));
                }
                if self.period.is_some()
                    || (self.item.end.is_some()
                        && (self.item.repetitions == Some(1.) || self.item.legacy_repeat))
                {
                    if let State::Media(player) = std::mem::replace(&mut self.state, State::Holding)
                    {
                        self.state = State::Frozen { _player: player };
                    }
                    return Ok(Step::Wake(self.limit));
                }
                now
            }
            State::Seq {
                index,
                cursor,
                link_start,
                child,
            } => {
                let choice = matches!(self.item.kind, Kind::Choice(_));
                let (Kind::Seq(items) | Kind::Choice(items)) = &self.item.kind else {
                    unreachable!()
                };
                while let Some(item) = items.get(*index) {
                    let next = if choice { None } else { items.get(*index + 1) };
                    let entering = child.is_none();
                    if entering && let Some(link) = &item.sequence_link {
                        *link_start = Some(*cursor);
                        if let Some(plan) = link.events.as_deref() {
                            let mut clock = crate::area::events::Clock::new(plan, *cursor);
                            Self::advance_link(&mut clock, &mut [], now, decoder, pending);
                            self.area_clocks.push(clock);
                        }
                        if !link.windows.is_empty() {
                            self.sequence_cues
                                .get_or_insert_with(Default::default)
                                .schedule(items, *index, 0, *cursor, now, pending);
                        }
                    }
                    if let Some(start) = *link_start {
                        pending.link_offset = now.saturating_sub(start);
                    }
                    let delay = pending.document_now.saturating_sub(now);
                    let active = child.get_or_insert_with(|| {
                        Box::new(Self::new_at(item, *cursor, self.limit, delay))
                    });
                    if entering
                        && let Some(routes) = pending.model.as_ref().and_then(|m| m.links.as_ref())
                        && routes.history.rebuilding
                        && let Some(end) = routes.history.end(item.node, active.anchor)
                    {
                        active.set_end(end);
                        if routes.history.interrupted == Some(item.node) {
                            active.observed = Some(0);
                        }
                    }
                    if !entering && active.calendar_end != Tick::MAX {
                        let end = active.calendar_end.saturating_sub(delay);
                        if end < active.active_end {
                            active.set_end(end);
                        }
                    }
                    if entering
                        && item.fill == Fill::Freeze
                        && let Some(next) = next
                    {
                        active.visual_end = next
                            .begin
                            .resolve(active.active_end.max(active.earliest_end))
                            .min(self.limit);
                    }
                    let release = self.transition_end.unwrap_or(active.start);
                    if now >= release {
                        self.gap.clear();
                        self.transition_end = None;
                    }
                    match active.step_inner(now, decoder, pending)? {
                        Step::Wake(t) => {
                            if entering && let Some((url, text)) = next.and_then(Item::first_source)
                            {
                                decoder.lookahead(url, text);
                            }
                            let next = if self.gap.is_empty() {
                                t
                            } else {
                                t.min(release)
                            };
                            return Ok(Step::Wake(next));
                        }
                        Step::Done(t) => {
                            if !choice
                                && item.unresolved_media()
                                && let Some(routes) =
                                    pending.model.as_mut().and_then(|m| m.links.as_mut())
                            {
                                routes.history.record(item.node, active.anchor, t);
                            }
                            // An entrance cannot outlive its target, even if the filter
                            // repeats indefinitely or natural EOF arrives early.
                            if self.transition_end.take().is_some() {
                                self.gap.clear();
                            }
                            match item.fill {
                                Fill::Transition => {
                                    self.gap.append(&mut active.held);
                                    self.transition_end = next.and_then(|next| {
                                        let (Kind::Media { effects, .. }
                                        | Kind::Inline { effects, .. }) = &next.kind
                                        else {
                                            return None;
                                        };
                                        Some(
                                            next.begin
                                                .resolve(t)
                                                .saturating_add(effects.entrance_duration()?)
                                                .min(self.limit),
                                        )
                                    });
                                }
                                Fill::Hold => self.held.append(&mut active.held),
                                Fill::Freeze => self.gap.append(&mut active.held),
                                Fill::Remove => {}
                            }
                            *cursor = t;
                            *index += 1;
                            *child = None;
                            if choice {
                                break;
                            }
                        }
                    }
                }
                *cursor
            }
            State::Exclusive(running) => {
                let fixed = self.period.is_some() || self.item.end.is_some();
                match running.step(
                    now,
                    decoder,
                    pending,
                    if fixed {
                        EndSync::Last
                    } else {
                        self.item.end_sync
                    },
                )? {
                    Step::Wake(t) => return Ok(Step::Wake(t.min(self.limit))),
                    Step::Done(_) if fixed => return Ok(Step::Wake(self.limit)),
                    Step::Done(t) => {
                        running.interrupt(t, now, Some(0), pending);
                        t
                    }
                }
            }
            State::Priority(running) => {
                let Kind::Priority(schedule) = &self.item.kind else {
                    unreachable!()
                };
                return running.step(schedule, now, self.limit, decoder, pending);
            }
            State::Par { children, events } => {
                let Kind::Par(items, order) = &self.item.kind else {
                    unreachable!()
                };
                let mut wake: Option<Tick> = None;
                let mut last = self.start;
                let sync = if self.period.is_some() || self.item.end.is_some() {
                    EndSync::Last
                } else {
                    self.item.end_sync
                };
                let mut cutoff: Option<Tick> = None;
                if let Some(events) = events
                    && events.realign(pending.document_now.saturating_sub(now), Some(children))
                {
                    events.bind(children, items, order, now, true, pending);
                }
                let mut boundaries_changed = false;
                for (index, slot) in children.iter_mut().enumerate() {
                    let Some(child) = slot else {
                        if sync == EndSync::All
                            || sync == EndSync::First
                            || sync == EndSync::Child(index)
                        {
                            wake.get_or_insert(self.limit);
                        }
                        continue;
                    };
                    let done = matches!(child.state, State::Done(_));
                    let timing = (child.forecast, child.period);
                    let step = child.step_inner(now, decoder, pending)?;
                    if let Some(events) = events {
                        events.observe(index, child, &step, now, 0);
                    }
                    match step {
                        Step::Wake(t) => wake = Some(wake.map_or(t, |v| v.min(t))),
                        Step::Done(t) => {
                            last = last.max(t);
                            if sync == EndSync::First || sync == EndSync::Child(index) {
                                cutoff = Some(cutoff.map_or(t, |v| v.min(t)));
                            }
                        }
                    }
                    boundaries_changed |= timing != (child.forecast, child.period)
                        || (!done && matches!(child.state, State::Done(_)));
                }
                if let Some(end) = cutoff {
                    self.end_children(end, now, Some(0), pending);
                    return Ok(self.complete(end.max(self.start)));
                }
                if let Some(events) = events
                    && (events.bind(children, items, order, now, boundaries_changed, pending)
                        || events.awaits(pending))
                {
                    return Ok(Step::Wake(now));
                }
                if let Some(at) = events.as_ref().and_then(|e| e.next()) {
                    let t = at.max(now).min(self.limit);
                    wake = Some(wake.map_or(t, |v| v.min(t)));
                }
                if wake.is_none()
                    && (self.period.is_some() || self.item.end.is_some())
                    && events.as_ref().is_some_and(|e| e.interactive())
                {
                    return Ok(Step::Wake(self.limit));
                }
                if let Some(t) = wake {
                    return Ok(Step::Wake(t));
                }
                last
            }
            State::Holding | State::Frozen { .. } => return Ok(Step::Wake(self.limit)),
            State::Done(_) | State::New | State::Retry(_) => unreachable!(),
        };
        Ok(self.complete(natural_end))
    }

    fn finish(&mut self, end: Tick) -> Step {
        let end = end.max(self.earliest_end);
        if self.item.fill == Fill::Remove {
            self.held.clear();
        } else {
            self.collect_frames();
        }
        self.gap.clear();
        self.state = State::Done(end);
        Step::Done(end)
    }

    fn collect_frames(&mut self) {
        self.held.append(&mut self.gap);
        match std::mem::replace(&mut self.state, State::Holding) {
            State::Media(player) | State::Frozen { _player: player } => {
                self.held.extend(player.freeze());
            }
            State::Seq {
                child: Some(mut child),
                ..
            } => {
                child.collect_frames();
                self.held.append(&mut child.held);
            }
            State::Par { children, .. } => {
                for mut child in children.into_iter().flatten() {
                    child.collect_frames();
                    self.held.append(&mut child.held);
                }
            }
            _ => {}
        }
    }

    fn prepare_repeat(&mut self, iteration: u64, start: Tick, now: Tick) {
        self.gap.clear();
        self.transition_end = None;
        self.held.clear();
        if self.item.legacy_repeat {
            if now < start && matches!(self.item.fill, Fill::Freeze | Fill::Hold) {
                self.collect_frames();
            }
            // Each copy gets its own state interpolation and visual timeline.
            self.resolved = None;
        }
        self.iteration = iteration;
        self.sequence_cues = None;
        self.area_clocks.clear();
        self.next_cue = 0;
        if let Some(queue) = &mut self.cue_repeats {
            queue.clear();
        }
        self.start = start;
        self.state = State::New;
    }

    fn complete(&mut self, natural_end: Tick) -> Step {
        // A sequence or stream may only reveal its duration at EOF. Advance from
        // that boundary and allow the next iteration to have its own duration.
        if self.period.is_none()
            && self.item.repetitions != Some(1.)
            && !(self.item.legacy_repeat && self.waiting_end)
        {
            let elapsed = natural_end.saturating_sub(self.start);
            let iteration = self.iteration + 1;
            let remaining = self.item.repetitions.unwrap_or(f64::INFINITY) - iteration as f64;
            let delay = self.item.repeat_delay();
            if remaining > 0. && (elapsed > 0 || delay > 0) && natural_end < self.active_end {
                let next = natural_end.saturating_add(delay);
                self.prepare_repeat(iteration, next, natural_end);
                if remaining < 1. {
                    self.limit = self
                        .active_end
                        .min(next.saturating_add((elapsed as f64 * remaining) as Tick));
                }
                return Step::Wake(next.min(self.limit));
            }
            return self.finish(natural_end);
        }

        if self.period.is_some() || self.item.end.is_some() {
            self.collect_frames();
            Step::Wake(self.limit)
        } else {
            self.finish(natural_end)
        }
    }
}
