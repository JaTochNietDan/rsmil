use crate::playlist::{Item, Kind, MediaType};
use crate::timing::Tick;
use anyhow::{Context, Result};
use url::Url;
pub trait Decoder {
    fn lookahead(&self, _url: &Url) {}
    fn prefetch(&self, url: &Url) -> Result<Box<dyn Playback>>;
    fn failed(&self, err: anyhow::Error);
    fn start(
        &self,
        src: &Url,
        seek: Tick,
        stop: Option<Tick>,
        media_type: MediaType,
        region: crate::layout::Region,
    ) -> Result<Box<dyn Playback>>;
}

pub trait Playback {
    fn finished(&mut self) -> Result<bool>;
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
    iteration: u64,
    start: Tick,
    limit: Tick,
    state: State<'a>,
}

enum State<'a> {
    New,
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
        let active_end = parent_limit
            .min(end.max(start))
            .min(count_end)
            .min(repeat_end);
        let limit = active_end.min(item.dur.map_or(Tick::MAX, |d| start.saturating_add(d)));
        Self {
            item,
            anchor: start,
            iteration: 0,
            active_end,
            start,
            limit,
            state: State::New,
        }
    }

    pub fn step(&mut self, now: Tick, decoder: &dyn Decoder) -> Result<Step> {
        match self.advance(now, decoder) {
            Err(err) if matches!(self.item.kind, Kind::Media { .. } | Kind::Prefetch(_)) => {
                decoder.failed(err);
                Ok(self.complete(now))
            }
            result => result,
        }
    }

    fn advance(&mut self, now: Tick, decoder: &dyn Decoder) -> Result<Step> {
        if self.item.repetitions != Some(1.)
            && let Some(period) = self.item.dur
            && period > 0
            && now >= self.limit
        {
            if now >= self.active_end {
                self.state = State::Done(self.active_end);
                return Ok(Step::Done(self.active_end));
            }
            // Compute the current iteration directly, including on a late join or resume.
            let phase = (i128::from(now) - i128::from(self.anchor)) % i128::from(period);
            self.start = now - phase as Tick;
            self.limit = self.active_end.min(self.start.saturating_add(period));
            self.state = State::New;
        }
        if let State::Done(t) = self.state {
            return Ok(Step::Done(t));
        }
        if now >= self.limit {
            self.state = State::Done(self.limit);
            return Ok(Step::Done(self.limit));
        }
        if now < self.start {
            return Ok(Step::Wake(self.start.min(self.limit)));
        }
        if matches!(self.state, State::New) {
            self.state = match &self.item.kind {
                Kind::Prefetch(src) => State::Media(decoder.prefetch(src)?),
                Kind::Media {
                    src,
                    clip,
                    clip_end,
                    media_type,
                    region,
                } => {
                    if *media_type == MediaType::Image
                        && self.item.dur.is_none()
                        && self.item.end.is_none()
                    {
                        return Ok(self.complete(self.start));
                    }
                    let late = now.saturating_sub(self.start);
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
                            .start(src, seek, *clip_end, *media_type, *region)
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
                    match active.step(now, decoder)? {
                        Step::Wake(t) => {
                            if entering
                                && let Some(url) =
                                    items.get(*index + 1).and_then(Item::first_resource)
                            {
                                decoder.lookahead(url);
                            }
                            return Ok(Step::Wake(t));
                        }
                        Step::Done(t) => {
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
                for child in children {
                    match child.step(now, decoder)? {
                        Step::Wake(t) => wake = Some(wake.map_or(t, |v| v.min(t))),
                        Step::Done(t) => last = last.max(t),
                    }
                }
                if let Some(t) = wake {
                    return Ok(Step::Wake(t));
                }
                last
            }
            State::Holding | State::Frozen { .. } => return Ok(Step::Wake(self.limit)),
            State::Done(_) | State::New => unreachable!(),
        };
        Ok(self.complete(natural_end))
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
                self.state = State::New;
                return Step::Wake(natural_end);
            }
            self.state = State::Done(natural_end);
            return Step::Done(natural_end);
        }

        if self.item.dur.is_some() || self.item.end.is_some() {
            self.state = State::Holding;
            Step::Wake(self.limit)
        } else {
            self.state = State::Done(natural_end);
            Step::Done(natural_end)
        }
    }
}
