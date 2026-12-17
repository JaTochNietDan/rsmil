//! Daily signage schedules with one looping sequence per priority class.
use crate::{
    player::{Active, Decoder, Step},
    playlist::Item,
    timing::Tick,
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
            Ok(NaiveDateTime::parse_from_str(
                local,
                "%Y-%m-%dT%H:%M:%S%.f",
            )?)
        }
        let first = instant(begin)?;
        let end = instant(end)?;
        ensure!(
            first.date() == end.date() && first < end,
            "expected a same-day window with end after begin"
        );
        Ok(Self { first, end })
    }

    // Return today's active interval or the next valid local-calendar occurrence.
    fn interval(&self, now: DateTime<Utc>) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
        let mut date = now
            .with_timezone(&Local)
            .date_naive()
            .max(self.first.date());
        loop {
            let local = |time| {
                Local
                    .from_local_datetime(&date.and_time(time))
                    .earliest()
                    .map(|t| t.to_utc())
            };
            if let (Some(start), Some(end)) = (local(self.first.time()), local(self.end.time()))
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
    child: Option<Box<Active<'a>>>,
}
impl<'a> Running<'a> {
    pub fn pause(&mut self, mode: Option<crate::player::exclusive::Pause>) -> Result<()> {
        if let Some(child) = &mut self.child {
            child.pause(mode)?;
        }
        Ok(())
    }
    pub fn input(&mut self, input: crate::timing::Input, now: Tick) {
        if let Some(child) = &mut self.child {
            child.input(input, now);
        }
    }

    pub fn step(
        &mut self,
        schedule: &'a Schedule,
        now: Tick,
        limit: Tick,
        decoder: &dyn Decoder,
    ) -> Result<Step> {
        let instant = schedule
            .epoch
            .checked_add_signed(TimeDelta::milliseconds(now))
            .context("schedule instant overflow")?;
        let mut boundary = limit;
        let mut selected = None;
        for (index, class) in schedule.classes.iter().enumerate() {
            if let Some(window) = &class.window {
                let (start, end) = window.interval(instant)?;
                if instant < start {
                    boundary = boundary.min((start - schedule.epoch).num_milliseconds());
                    continue;
                }
                boundary = boundary.min((end - schedule.epoch).num_milliseconds());
            }
            selected = Some(index);
            break;
        }
        if selected != self.selected {
            self.child = None;
            self.selected = selected;
        }
        if let Some(index) = selected {
            let child = self.child.get_or_insert_with(|| {
                self.iteration_start = now;
                Box::new(Active::new(&schedule.classes[index].sequence, now, limit))
            });
            match child.step(now, decoder)? {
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
