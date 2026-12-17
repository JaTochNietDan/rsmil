//! Daily signage schedules with one looping sequence per priority class.
use crate::{
    player::{Active, Decoder, Step, Traversals},
    playlist::Item,
    timing::{Tick, deadline, local_datetime},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Days, Local, NaiveDateTime, TimeDelta, TimeZone, Utc};

pub struct Schedule {
    pub epoch: DateTime<Utc>,
    pub classes: Vec<Class>,
}
pub struct Class {
    pub window: Option<Window>,
    pub sequence: Item,
}
pub struct Window {
    first: NaiveDateTime,
    end: NaiveDateTime,
}

impl Window {
    pub fn parse(begin: &str, end: &str) -> Result<Self> {
        fn instant(value: &str) -> Result<NaiveDateTime> {
            let local = value
                .strip_prefix("wallclock(R/")
                .and_then(|v| v.strip_suffix("/P1D)"))
                .context("expected a recurring daily local wallclock window")?;
            local_datetime(local)
        }
        let first = instant(begin)?;
        let end = instant(end)?;
        ensure!(
            first < end && end - first <= TimeDelta::days(1),
            "daily window must end after begin and within one calendar day"
        );
        Ok(Self { first, end })
    }

    // A window spanning midnight may still be active from yesterday.
    // Resolve each boundary separately so a DST change preserves local times.
    fn interval(&self, now: DateTime<Utc>) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
        let span = Days::new(u64::from(self.first.date() != self.end.date()));
        let today = now.with_timezone(&Local).date_naive();
        let mut date = today
            .checked_sub_days(span)
            .unwrap_or(today)
            .max(self.first.date());
        loop {
            let end_date = date
                .checked_add_days(span)
                .context("daily end date overflow")?;
            let local = |instant| {
                Local
                    .from_local_datetime(&instant)
                    .earliest()
                    .map(|t| t.to_utc())
            };
            if let (Some(start), Some(end)) = (
                local(date.and_time(self.first.time())),
                local(end_date.and_time(self.end.time())),
            ) && start < end
                && now < end
            {
                return Ok((start, end));
            }
            date = date
                .checked_add_days(Days::new(1))
                .context("daily schedule date overflow")?;
        }
    }
}

#[derive(Default)]
pub struct Running<'a> {
    selected: Option<usize>,
    iteration_start: Tick,
    selected_until: Tick,
    delay: Tick,
    child: Option<Box<Active<'a>>>,
}
impl<'a> Running<'a> {
    pub fn pause(&mut self, mode: Option<crate::player::exclusive::Pause>) -> Result<()> {
        if let Some(child) = &mut self.child {
            child.pause(mode)?;
        }
        Ok(())
    }
    pub fn input(&mut self, input: crate::player::Signal, now: Tick) {
        if let Some(child) = &mut self.child {
            child.dispatch(input, now);
        }
    }

    pub(crate) fn interrupt(
        &mut self,
        at: Tick,
        now: Tick,
        delay: Option<Tick>,
        pending: &mut Traversals,
    ) {
        if let Some(child) = &mut self.child {
            child.interrupt(at, now, delay, pending);
        }
    }

    pub fn step(
        &mut self,
        schedule: &'a Schedule,
        now: Tick,
        limit: Tick,
        decoder: &dyn Decoder,
        pending: &mut crate::player::Traversals,
    ) -> Result<Step> {
        let delay = pending.document_now.saturating_sub(now);
        let to_local = |at| deadline(at - schedule.epoch).saturating_sub(delay);
        let instant = schedule
            .epoch
            .checked_add_signed(TimeDelta::milliseconds(pending.document_now))
            .context("schedule instant overflow")?;
        let mut boundary = Tick::MAX;
        let mut selected = None;
        let mut origin = now;
        for (index, class) in schedule.classes.iter().enumerate() {
            if let Some(window) = &class.window {
                let (start, end) = window.interval(instant)?;
                if instant < start {
                    boundary = boundary.min(to_local(start));
                    continue;
                }
                boundary = boundary.min(to_local(end));
                if class.sequence.dur.is_some() {
                    origin = to_local(start);
                }
            }
            selected = Some(index);
            break;
        }
        let previous_end = self.selected_until.saturating_sub(delay);
        if selected != self.selected || now >= previous_end {
            self.interrupt(previous_end.min(now), now, Some(0), pending);
            self.child = None;
            self.selected = selected;
        } else if self.delay != delay
            && selected.is_some_and(|i| {
                schedule.classes[i].window.is_some() && schedule.classes[i].sequence.dur.is_some()
            })
        {
            // Realign the current fixed loop without replaying missed
            // windows. An unscheduled fallback retains its paused decoder.
            self.child = None;
        }
        self.delay = delay;
        self.selected_until = boundary.saturating_add(delay);
        boundary = boundary.min(limit);
        if let Some(index) = selected {
            let child = self.child.get_or_insert_with(|| {
                self.iteration_start = origin;
                Box::new(Active::new(
                    &schedule.classes[index].sequence,
                    origin,
                    boundary,
                ))
            });
            match child.step_inner(now, decoder, pending)? {
                Step::Wake(t) => boundary = boundary.min(t),
                Step::Done(_) => {
                    self.child = None;
                    // Pace empty or repeatedly failing iterations. Successful iterations restart immediately.
                    boundary = boundary.min(now.max(self.iteration_start.saturating_add(100)));
                }
            }
        }
        Ok(Step::Wake(boundary))
    }
}
