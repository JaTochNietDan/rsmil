use crate::playlist::{EndSync, Fill, Item, Kind, MediaType};
use crate::timing::Tick;
use anyhow::{Context, Result};
use url::Url;
pub trait Decoder {
    fn continuous(&self) -> bool {
        false
    }
    fn lookahead(&self, _url: &Url) {}
    fn prefetch(&self, url: &Url) -> Result<Box<dyn Playback>>;
    fn text(
        &self,
        text: std::sync::Arc<crate::smil_text::Text>,
        visual: crate::transition::Visual,
        offset: Tick,
    ) -> Box<dyn Playback>;
    fn failed(&self, err: anyhow::Error);
    fn start(
        &self,
        src: &Url,
        seek: Tick,
        stop: Option<Tick>,
        media_type: MediaType,
        visual: crate::transition::Visual,
    ) -> Result<Box<dyn Playback>>;
}

pub trait Playback {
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

/// One interval, with offsets resolved into document time when its syncbase is known.
pub struct Active<'a> {
    item: &'a Item,
    anchor: Tick,
    active_end: Tick,
    earliest_end: Tick,
    visual_end: Tick,
    transition_end: Option<Tick>,
    iteration: u64,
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
        child: Option<Box<Active<'a>>>,
    },
    Priority(crate::priority::Running<'a>),
    Par(Vec<Active<'a>>),
    Done(Tick),
}

impl<'a> Active<'a> {
    pub fn new(item: &'a Item, base: Tick, parent_limit: Tick) -> Self {
        let start = item.begin.resolve(base);
        let end = item.end.map_or(Tick::MAX, |end| end.resolve(base));
        let count_end = match (item.dur, item.repetitions) {
            (Some(d), Some(count)) if d != Tick::MAX => {
                start.saturating_add((d as f64 * count) as Tick)
            }
            _ => Tick::MAX,
        };
        let repeat_end = item
            .repeat_dur
            .map_or(Tick::MAX, |d| start.saturating_add(d));
        let earliest_end = start.saturating_add(item.min).min(parent_limit);
        let latest_end = if item.max == Tick::MAX {
            parent_limit
        } else {
            parent_limit.min(start.saturating_add(item.max))
        };
        let active_end = latest_end
            .min(end.max(earliest_end))
            .min(count_end)
            .min(repeat_end);
        let limit = active_end.min(item.dur.map_or(Tick::MAX, |d| start.saturating_add(d)));
        Self {
            item,
            anchor: start,
            iteration: 0,
            active_end,
            earliest_end,
            visual_end: match item.fill {
                Fill::Hold | Fill::Freeze => parent_limit,
                _ => active_end.max(earliest_end),
            },
            transition_end: None,
            start,
            limit,
            state: State::New,
            held: Vec::new(),
            gap: Vec::new(),
        }
    }

    pub fn step(&mut self, now: Tick, decoder: &dyn Decoder) -> Result<Step> {
        for frames in [&mut self.held, &mut self.gap] {
            frames.retain_mut(|frame| match frame.finished() {
                Ok(done) => !done,
                Err(err) => {
                    decoder.failed(err);
                    false
                }
            });
        }
        let step = match self.advance(now, decoder) {
            Err(err) if matches!(self.item.kind, Kind::Media { .. } | Kind::Prefetch(_)) => {
                decoder.failed(err);
                // Preserve scheduled boundaries. An indefinite failed source has
                // no next boundary, so reopen it in signage mode instead of
                // leaving a permanent blank screen.
                if self.item.dur == Some(Tick::MAX) && decoder.continuous() {
                    let retry = now.saturating_add(5000).min(self.limit);
                    self.state = State::Retry(retry);
                    Ok(Step::Wake(retry))
                } else if self.limit != Tick::MAX
                    && (self.item.dur.is_some() || self.item.end.is_some())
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
        Ok(match step {
            Step::Done(t) if now < t => Step::Wake(t),
            other => other,
        })
    }

    fn visual(
        &self,
        now: Tick,
        region: crate::layout::Region,
        effects: crate::transition::Effects,
    ) -> crate::transition::Visual {
        crate::transition::Visual {
            region,
            effects,
            started: std::time::Instant::now(),
            offset: now.saturating_sub(self.anchor),
            duration: if self.visual_end == Tick::MAX {
                Tick::MAX
            } else {
                self.visual_end.saturating_sub(self.anchor)
            },
            natural_end: self.item.dur.is_none()
                && self.item.end.is_none()
                && self.item.repetitions == Some(1.)
                && self.visual_end == self.active_end,
        }
    }

    fn advance(&mut self, now: Tick, decoder: &dyn Decoder) -> Result<Step> {
        if let State::Done(t) = self.state {
            return Ok(Step::Done(t));
        }
        if self.item.repetitions != Some(1.)
            && let Some(period) = self.item.dur
            && period > 0
            && now >= self.limit
        {
            if now >= self.active_end {
                return Ok(self.finish(self.active_end));
            }
            // Compute the current iteration directly, including on a late join or resume.
            let phase = (i128::from(now) - i128::from(self.anchor)) % i128::from(period);
            self.start = now - phase as Tick;
            self.limit = self.active_end.min(self.start.saturating_add(period));
            self.gap.clear();
            self.transition_end = None;
            self.held.clear();
            self.state = State::New;
        }
        if now >= self.limit {
            return Ok(self.finish(self.limit));
        }
        if now < self.start {
            return Ok(Step::Wake(self.start.min(self.limit)));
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
            self.state = match &self.item.kind {
                Kind::Text {
                    text,
                    region,
                    effects,
                } => {
                    let player = decoder.text(
                        text.clone(),
                        self.visual(now, *region, *effects),
                        now.saturating_sub(self.start),
                    );
                    if self.item.dur.is_none() && self.item.end.is_none() {
                        self.state = State::Media(player);
                        return Ok(self.complete(self.start));
                    }
                    State::Media(player)
                }
                Kind::Prefetch(src) => State::Media(decoder.prefetch(src)?),
                Kind::Media {
                    src,
                    clip,
                    clip_end,
                    media_type,
                    region,
                    effects,
                } => {
                    let visual = self.visual(now, *region, *effects);
                    if *media_type == MediaType::Image
                        && self.item.dur.is_none()
                        && self.item.end.is_none()
                    {
                        if self.item.fill != Fill::Remove {
                            self.state =
                                State::Media(decoder.start(src, 0, None, *media_type, visual)?);
                        }
                        return Ok(self.complete(self.start));
                    }
                    let late = if retrying {
                        0
                    } else {
                        now.saturating_sub(self.start)
                    };
                    // Avoid turning normal wake-up jitter into a range request on streaming sources.
                    let seek = if *clip == 0 && late < 40 {
                        0
                    } else {
                        clip.saturating_add(late)
                    };
                    if let Some(stop) = clip_end
                        && seek >= *stop
                    {
                        return Ok(self.complete(self.start.saturating_add(stop - clip)));
                    }
                    State::Media(
                        decoder
                            .start(src, seek, *clip_end, *media_type, visual)
                            .with_context(|| format!("opening {src}"))?,
                    )
                }
                Kind::Seq(_) => State::Seq {
                    index: 0,
                    cursor: self.start,
                    child: None,
                },
                Kind::Priority(_) => State::Priority(Default::default()),
                Kind::Par(items) => State::Par(
                    items
                        .iter()
                        .map(|i| Self::new(i, self.start, self.limit))
                        .collect(),
                ),
            };
        }
        let natural_end = match &mut self.state {
            State::Media(player) => {
                if !player.finished()? {
                    return Ok(Step::Wake(self.limit));
                }
                if self.item.dur.is_some()
                    || (self.item.end.is_some() && self.item.repetitions == Some(1.))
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
                child,
            } => {
                let Kind::Seq(items) = &self.item.kind else {
                    unreachable!()
                };
                while let Some(item) = items.get(*index) {
                    let entering = child.is_none();
                    let active =
                        child.get_or_insert_with(|| Box::new(Self::new(item, *cursor, self.limit)));
                    if entering
                        && item.fill == Fill::Freeze
                        && let Some(next) = items.get(*index + 1)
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
                    match active.step(now, decoder)? {
                        Step::Wake(t) => {
                            if entering
                                && let Some(url) =
                                    items.get(*index + 1).and_then(Item::first_resource)
                            {
                                decoder.lookahead(url);
                            }
                            let next = if self.gap.is_empty() {
                                t
                            } else {
                                t.min(release)
                            };
                            return Ok(Step::Wake(next));
                        }
                        Step::Done(t) => {
                            match item.fill {
                                Fill::Transition => {
                                    self.gap.append(&mut active.held);
                                    self.transition_end = items.get(*index + 1).and_then(|next| {
                                        let (Kind::Media { effects, .. }
                                        | Kind::Text { effects, .. }) = &next.kind
                                        else {
                                            return None;
                                        };
                                        Some(
                                            next.begin
                                                .resolve(t)
                                                .saturating_add(effects.enter?.duration)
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
                        }
                    }
                }
                *cursor
            }
            State::Priority(running) => {
                let Kind::Priority(schedule) = &self.item.kind else {
                    unreachable!()
                };
                return running.step(schedule, now, self.limit, decoder);
            }
            State::Par(children) => {
                let mut wake: Option<Tick> = None;
                let mut last = self.start;
                let sync = if self.item.dur.is_some() || self.item.end.is_some() {
                    EndSync::Last
                } else {
                    self.item.end_sync
                };
                let mut cutoff: Option<Tick> = None;
                for (index, child) in children.iter_mut().enumerate() {
                    match child.step(now, decoder)? {
                        Step::Wake(t) => wake = Some(wake.map_or(t, |v| v.min(t))),
                        Step::Done(t) => {
                            last = last.max(t);
                            if sync == EndSync::First || sync == EndSync::Child(index) {
                                cutoff = Some(cutoff.map_or(t, |v| v.min(t)));
                            }
                        }
                    }
                }
                if let Some(end) = cutoff {
                    return Ok(self.complete(end.max(self.start)));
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
            State::Par(children) => {
                for mut child in children {
                    child.collect_frames();
                    self.held.append(&mut child.held);
                }
            }
            _ => {}
        }
    }

    fn complete(&mut self, natural_end: Tick) -> Step {
        // A sequence or stream may only reveal its duration at EOF. Advance from
        // that boundary and allow the next iteration to have its own duration.
        if self.item.dur.is_none() && self.item.repetitions != Some(1.) {
            let elapsed = natural_end.saturating_sub(self.start);
            self.iteration += 1;
            let remaining = self.item.repetitions.unwrap_or(f64::INFINITY) - self.iteration as f64;
            if remaining > 0. && elapsed > 0 && natural_end < self.active_end {
                self.start = natural_end;
                if remaining < 1. {
                    self.limit = self
                        .active_end
                        .min(natural_end.saturating_add((elapsed as f64 * remaining) as Tick));
                }
                self.gap.clear();
                self.transition_end = None;
                self.held.clear();
                self.state = State::New;
                return Step::Wake(natural_end);
            }
            return self.finish(natural_end);
        }

        if self.item.dur.is_some() || self.item.end.is_some() {
            self.collect_frames();
            Step::Wake(self.limit)
        } else {
            self.finish(natural_end)
        }
    }
}
