//! Rejoin calendar schedules after clock corrections or suspension. Ordinary
//! media and decoder deadlines remain on the monotonic clock.
use crate::{
    playlist::{Item, Kind},
    timing::TimeBase as Clock,
};
use chrono::{DateTime, FixedOffset, Local, Utc};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

const PROBE: Duration = Duration::from_secs(1);
const DRIFT_MS: i128 = 500;
const OVERSLEEP: Duration = Duration::from_secs(2);

fn clock(item: &Item) -> Clock {
    let links = item.event_links.iter().chain(
        item.sequence_link
            .as_ref()
            .and_then(|link| link.events.as_deref()),
    );
    let own = item
        .times()
        .map(|(_, time)| time.base())
        .chain(links.map(|plan| plan.time_base()))
        .max()
        .unwrap_or(Clock::Relative);
    match &item.kind {
        Kind::Priority(_) => Clock::Local,
        Kind::Choice(items)
        | Kind::Par(items, _)
        | Kind::Seq(items)
        | Kind::Exclusive(items, _) => items.iter().map(clock).fold(own, Clock::max),
        _ => own,
    }
}

pub struct Watch {
    epoch: DateTime<Utc>,
    origin: Instant,
    next: Instant,
    local: Option<FixedOffset>,
    parked: bool,
}

impl Watch {
    pub fn new(
        item: &Item,
        continuous: bool,
        origin: Instant,
        epoch: DateTime<Utc>,
    ) -> Option<Self> {
        if !continuous {
            return None;
        }
        let local = match clock(item) {
            Clock::Relative => return None,
            Clock::Absolute => None,
            Clock::Local => Some(*epoch.with_timezone(&Local).offset()),
        };
        Some(Self {
            epoch,
            origin,
            next: origin + PROBE,
            local,
            parked: false,
        })
    }

    pub fn park(&mut self) {
        self.parked = true;
    }

    fn changed(&self, now: Instant, utc: DateTime<Utc>, offset: Option<FixedOffset>) -> bool {
        let expected = now.saturating_duration_since(self.origin).as_millis() as i128;
        let actual = i128::from((utc - self.epoch).num_milliseconds());
        (actual - expected).abs() >= DRIFT_MS || offset != self.local
            // A new presentation resolves undated wall times against the
            // new local date. Don't interrupt a running overnight interval.
            || (self.parked && self.local.is_some()
                && utc.with_timezone(&Local).date_naive() != self.epoch.with_timezone(&Local).date_naive())
    }

    fn check(&mut self, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        self.next = now + PROBE;
        // Compare the same date in both zones. A normal DST transition
        // already accounted for by the calendar is not itself a correction.
        let offset = self
            .local
            .map(|_| *self.epoch.with_timezone(&Local).offset());
        self.changed(now, Utc::now(), offset)
    }
}

// Return true only when the caller must rebuild the schedule. A probe alone
// doesn't poll the decoders, rebuild the scene, or postpone the real deadline.
pub fn wait(rx: &mpsc::Receiver<()>, delay: Option<Duration>, watch: Option<&mut Watch>) -> bool {
    let Some(watch) = watch else {
        if let Some(delay) = delay {
            let _ = rx.recv_timeout(delay);
        } else {
            let _ = rx.recv();
        }
        return false;
    };
    let start = Instant::now();
    let deadline = delay.and_then(|d| start.checked_add(d));
    loop {
        let now = Instant::now();
        if watch.check(now) {
            return true;
        }
        let wake = deadline.map_or(watch.next, |due| due.min(watch.next));
        let result = rx.recv_timeout(wake.saturating_duration_since(now));
        let resumed = Instant::now();
        // Some platforms advance both clocks during sleep. A missed timer
        // still requires seeking the decoder to the current scheduled frame.
        if resumed.saturating_duration_since(wake) >= OVERSLEEP || watch.check(resumed) {
            return true;
        }
        if !matches!(result, Err(mpsc::RecvTimeoutError::Timeout))
            || deadline.is_some_and(|due| resumed >= due)
        {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use url::Url;

    fn document(body: &str) -> Item {
        crate::playlist::parse(
            &format!("<smil><body>{body}</body></smil>"),
            &Url::parse("file:///sign.smil").unwrap(),
            Utc::now(),
        )
        .unwrap()
    }

    #[test]
    fn selected_clock_sources_include_end_lists_and_priority_windows() {
        let relative = document(
            r#"<par><brush begin="0;1s" dur="1s"/><switch><img systemRequired="missing" src="no" end="wallclock(12:00)"/><brush dur="3s"/></switch></par>"#,
        );
        assert!(Watch::new(&relative, true, Instant::now(), Utc::now()).is_none());
        let fixed = document(
            r#"<par><seq><brush end="2s;wallclock(2026-01-01T12:00+05:30)"/></seq></par>"#,
        );
        assert_eq!(clock(&fixed), Clock::Absolute);
        assert!(Watch::new(&fixed, false, Instant::now(), Utc::now()).is_none());
        for body in [
            r#"<par><brush begin="wallclock(10:00Z)"/></par>"#,
            r#"<excl><brush begin="wallclock(2027-01-02T12:00)"/></excl>"#,
            r#"<excl><priorityClass><seq begin="wallclock(R/2026-01-01T09:00/P1D)" end="wallclock(R/2026-01-01T17:00/P1D)" repeatCount="indefinite"><brush dur="10s"/></seq></priorityClass></excl>"#,
        ] {
            assert_eq!(clock(&document(body)), Clock::Local);
        }
    }

    #[test]
    fn link_only_calendars_rejoin_on_clock_changes() {
        for (link, expected) in [
            (
                r#"<brush dur="3s"><anchor begin="wallclock(2000-01-01T00:00Z)"/></brush>"#,
                Clock::Absolute,
            ),
            (
                r##"<seq><a href="#offer" begin="wallclock(08:00Z)"><brush dur="3s"/></a></seq>"##,
                Clock::Local,
            ),
            (
                r##"<a href="#offer" begin="accesskey(k)" end="wallclock(2026-01-01T08:00+05:30)"><brush dur="2s"/></a>"##,
                Clock::Absolute,
            ),
            (
                r#"<brush dur="3s"><area begin="accesskey(k)"/></brush>"#,
                Clock::Relative,
            ),
        ] {
            let xml =
                format!(r#"<par>{link}<brush id="offer" begin="indefinite" dur="1s"/></par>"#);
            assert_eq!(clock(&document(&xml)), expected, "{link}");
        }
    }

    #[test]
    fn correction_is_measured_against_document_start_in_both_directions() {
        let item = document(r#"<par><brush begin="wallclock(2026-01-01T00:00Z)"/></par>"#);
        let start = Instant::now();
        let epoch = Utc::now();
        let watch = Watch::new(&item, true, start, epoch).unwrap();
        let later = start + Duration::from_secs(3600);
        let expected = epoch + TimeDelta::hours(1);
        for skew in [-499, 0, 499] {
            assert!(!watch.changed(later, expected + TimeDelta::milliseconds(skew), None));
        }
        for skew in [-3600000, -500, 500, 7200000] {
            assert!(watch.changed(later, expected + TimeDelta::milliseconds(skew), None));
        }
        let local = document(r#"<par><brush begin="wallclock(12:00)"/></par>"#);
        let watch = Watch::new(&local, true, start, epoch).unwrap();
        assert!(!watch.changed(later, expected, watch.local));
        let offset = watch.local.unwrap().local_minus_utc();
        let other = FixedOffset::east_opt(if offset == 0 { 3600 } else { 0 });
        assert!(watch.changed(later, expected, other));
    }

    #[test]
    fn only_exhausted_local_calendars_rejoin_on_a_new_date() {
        let origin = Instant::now();
        let epoch = Utc::now();
        let elapsed = Duration::from_secs(36 * 3600);
        let tomorrow = epoch + TimeDelta::hours(36);
        for (xml, rejoin) in [
            (
                r#"<par><brush begin="wallclock(12:00Z)" dur="10s"/></par>"#,
                true,
            ),
            (
                r#"<par><brush begin="wallclock(2000-01-01T12:00Z)" dur="10s"/></par>"#,
                false,
            ),
        ] {
            let mut watch = Watch::new(&document(xml), true, origin, epoch).unwrap();
            assert!(!watch.changed(origin + elapsed, tomorrow, watch.local));
            watch.park();
            assert!(!watch.changed(origin, epoch, watch.local));
            assert_eq!(
                watch.changed(origin + elapsed, tomorrow, watch.local),
                rejoin
            );
        }
    }

    #[test]
    fn monitor_honors_early_wakes_and_rechecks_an_idle_document() {
        let item = document(r#"<par><brush begin="wallclock(2026-01-01T00:00Z)"/></par>"#);
        let (tx, rx) = mpsc::sync_channel(1);
        let mut watch = Watch::new(&item, true, Instant::now(), Utc::now()).unwrap();
        tx.send(()).unwrap();
        assert!(!wait(&rx, None, Some(&mut watch)));
        assert!(rx.try_recv().is_err());
        watch.epoch -= TimeDelta::minutes(15);
        watch.next = Instant::now();
        assert!(wait(&rx, Some(Duration::ZERO), Some(&mut watch)));
    }
}
