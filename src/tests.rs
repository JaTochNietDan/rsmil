use super::*;
use player::{Decoder, Playback, exclusive::Pause};
type Pauses = Rc<RefCell<Vec<Option<Pause>>>>;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use timing::{Tick, Time};

#[derive(Default)]
struct Fake {
    simulate_failure: Cell<bool>,
    failures: Cell<usize>,
    signage: bool,
    forecast: Option<Tick>,
    starts: RefCell<Vec<(String, Tick)>>,
    prefetches: RefCell<Vec<Url>>,
    last_inline: Cell<Option<crate::transition::Visual>>,
    last_visual: Cell<Option<crate::transition::Visual>>,
    event_span: Cell<Option<crate::area::events::Span>>,
    last_sound: RefCell<Option<std::sync::Arc<crate::layout::Sound>>>,
    media: RefCell<Vec<(playlist::MediaType, timing::Clip, bool)>>,
    eof: Rc<Cell<bool>>,
    pauses: Pauses,
}
struct Handle(Rc<Cell<bool>>, Option<Tick>, Pauses);
impl Playback for Handle {
    fn pause(&mut self, mode: Option<Pause>) -> Result<()> {
        self.2.borrow_mut().push(mode);
        Ok(())
    }
    fn remaining(&self) -> Option<Tick> {
        self.1
    }
    fn freeze(self: Box<Self>) -> Option<Box<dyn Playback>> {
        Some(self)
    }
    fn finished(&mut self) -> Result<bool> {
        Ok(self.0.get())
    }
}
impl Decoder for Fake {
    fn area_changed(&self, _node: roxmltree::NodeId, span: crate::area::events::Span) {
        self.event_span.set(Some(span));
    }
    fn continuous(&self) -> bool {
        self.signage
    }
    fn prefetch(&self, url: &Url) -> Result<Box<dyn Playback>> {
        self.prefetches.borrow_mut().push(url.clone());
        Ok(Box::new(Handle(
            self.eof.clone(),
            self.forecast,
            self.pauses.clone(),
        )))
    }
    fn inline(
        &self,
        _: crate::playlist::Inline,
        visual: crate::transition::Visual,
        _: Tick,
    ) -> Box<dyn Playback> {
        self.last_inline.set(Some(visual));
        Box::new(Handle(self.eof.clone(), self.forecast, self.pauses.clone()))
    }
    fn failed(&self, err: anyhow::Error) {
        if !self.signage {
            panic!("{err:#}");
        }
        self.failures.set(self.failures.get() + 1);
    }
    fn start(
        &self,
        src: &Url,
        clip: timing::Clip,
        kind: playlist::MediaType,
        text: Option<std::sync::Arc<crate::smil_text::External>>,
        sound: Option<std::sync::Arc<crate::layout::Sound>>,
        visual: crate::transition::Visual,
    ) -> Result<Box<dyn Playback>> {
        self.last_visual.set(Some(visual));
        self.last_sound.replace(sound);
        self.media.borrow_mut().push((kind, clip, text.is_some()));
        self.starts
            .borrow_mut()
            .push((src.to_string(), clip.start_ms()));
        if self.simulate_failure.replace(false) {
            bail!("test decoder unavailable");
        }
        Ok(Box::new(Handle(
            self.eof.clone(),
            self.forecast,
            self.pauses.clone(),
        )))
    }
}
fn epoch() -> chrono::DateTime<Utc> {
    "2025-03-02T13:00:00Z".parse().unwrap()
}
fn parse(body: &str) -> Result<playlist::Item> {
    playlist::parse(
        &format!("<smil><body>{body}</body></smil>"),
        &Url::parse("file:///demo/test.smil")?,
        epoch(),
    )
}

#[test]
fn clock_forms() {
    for (s, n) in [
        ("0.5h", 1800000),
        ("1.25min", 75000),
        ("01:00:01.5", 3601500),
        ("59:59", 3599000),
        ("1.2", 1200),
        ("22ms", 22),
    ] {
        assert_eq!(timing::clock(s).unwrap(), n);
    }
    for s in [
        "1e6",
        "NaN",
        "01:63",
        "1.2:00:00",
        "4.",
        "-1s",
        "99:99:99",
        "999999999999999999h",
    ] {
        assert!(timing::clock(s).is_err(), "{s}");
    }
}
#[test]
fn wallclock_equivalent_instants() {
    for s in [
        "2025-03-02T13:00Z",
        "2025-03-02T07:00:00-06:00",
        "2025-03-02T14:00+01:00",
    ] {
        assert_eq!(
            Time::parse(&format!("wallclock({s})"), epoch())
                .unwrap()
                .resolve(555),
            0
        );
    }
}
#[test]
fn late_start_skips_expired_and_seeks_active_clip() {
    let item = parse(r#"<par><video begin="wallclock(2025-03-02T12:59:50Z)" dur="2s" src="old"/><video begin="wallclock(2025-03-02T12:59:58Z)" dur="5s" clipBegin="1s" src="current"/></par>"#).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    assert_eq!(a.step(100, &d).unwrap(), Step::Wake(3000));
    assert_eq!(
        &*d.starts.borrow(),
        &[("file:///demo/current".into(), 3100)]
    );
    assert_eq!(a.step(3001, &d).unwrap(), Step::Done(3000));
}
#[test]
fn sequence_tracks_natural_eof_and_holds_explicit_duration() {
    let item = parse(r#"<audio src="a"/><video src="b" begin="1s" dur="2s"/>"#).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    a.step(0, &d).unwrap();
    d.eof.set(true);
    assert_eq!(a.step(250, &d).unwrap(), Step::Wake(1250));
    assert_eq!(a.step(1250, &d).unwrap(), Step::Wake(3250));
    assert_eq!(a.step(3251, &d).unwrap(), Step::Done(3250));
    assert_eq!(d.starts.borrow().len(), 2);
}
#[test]
fn parent_deadline_cancels_future_and_active_children() {
    let item=parse(r#"<par dur="1s"><video src="a"/><video begin="3s" src="b"/></par><audio src="c" dur="3s"/>"#).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    a.step(0, &d).unwrap();
    a.step(1500, &d).unwrap();
    assert_eq!(
        &*d.starts.borrow(),
        &[("file:///demo/a".into(), 0), ("file:///demo/c".into(), 500)]
    );
}
#[test]
fn rejects_unimplemented_timing() {
    for s in [
        r#"<video src="a" repeatCount="0"/>"#,
        r#"<video src="a" begin="wallclock(09:00)"/>"#,
        r#"<video src="a" end="other.end"/>"#,
    ] {
        assert!(parse(s).is_err(), "{s}");
    }
}

#[test]
fn redirected_network_playlist_resolves_relative_media_at_destination() {
    use std::{
        ffi::OsStr,
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", server.local_addr().unwrap());
    let worker = thread::spawn(move || {
        for (path, response) in [
            (
                "/start",
                "HTTP/1.1 302 Found\r\nLocation: /show/main.smil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
            (
                "/show/main.smil",
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n<smil><body><video src='clips/demo.webm'/></body></smil>",
            ),
        ] {
            let (mut stream, _) = server.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            assert!(request.starts_with(&format!("GET {path} ")));
            for line in reader.lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let cache = cache::Cache::at(dir.path().into(), cache::DEFAULT_CACHE_MIB).unwrap();
    let source::Document { xml, base, .. } = source::load(
        OsStr::new(&format!("{origin}/start")),
        &cache,
        source::Mode::Start,
    )
    .unwrap();
    worker.join().unwrap();
    let parsed = playlist::parse(&xml, &base, epoch()).unwrap();
    let playlist::Kind::Seq(children) = parsed.kind else {
        panic!("expected body sequence")
    };
    let playlist::Kind::Media { src, .. } = &children[0].kind else {
        panic!("expected media")
    };
    assert_eq!(src.as_str(), format!("{origin}/show/clips/demo.webm"));
    assert!(
        playlist::parse(
            "<smil><body><video src='file:///private.mp4'/></body></smil>",
            &base,
            epoch()
        )
        .is_err()
    );
}

#[test]
fn repeated_schedule_joins_current_iteration_and_changes_on_clock_boundaries() {
    let item = parse(
        r#"<par><seq begin="wallclock(2025-03-01T13:00:00Z)" dur="3min" repeatCount="indefinite">
            <seq dur="15s" repeatCount="4">
                <video src="a" dur="8s"/><video src="b" dur="7s"/>
            </seq>
            <img src="c" dur="1min"/>
            <video src="d" dur="7.5s" repeatCount="8"/>
        </seq></par>"#,
    )
    .unwrap();
    let mut active = Active::new(&item, 0, Tick::MAX);
    let decoder = Fake::default();
    for (now, wake, file, offset) in [
        (54_000, 60_000, "b", 1_000),
        (60_000, 120_000, "c", 0),
        (120_000, 127_500, "d", 0),
        (179_000, 180_000, "d", 6_500),
        (180_000, 188_000, "a", 0),
        (86_400_000, 86_408_000, "a", 0),
    ] {
        assert_eq!(active.step(now, &decoder).unwrap(), Step::Wake(wake));
        assert_eq!(
            decoder.starts.borrow().last(),
            Some(&(format!("file:///demo/{file}"), offset))
        );
    }
}

#[test]
fn legacy_repeat_copies_delay_and_end_across_containers() {
    for tag in ["seq", "par", "excl"] {
        let item=parse(&format!(r#"<{tag}><video src="a" begin="200ms" end="1s" repeat="3"/></{tag}><img src="done" dur="1s"/>"#)).unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        for (now, wake, starts) in [
            (0, 200, 0),
            (200, 1000, 1),
            (1000, 1200, 1),
            (1200, 2000, 2),
            (2000, 2200, 2),
            (2200, 3000, 3),
            (3000, 4000, 4),
        ] {
            assert_eq!(settle(&mut a, &d, now), Step::Wake(wake), "{tag} at {now}");
            assert_eq!(d.starts.borrow().len(), starts);
        }
        assert!(d.starts.borrow().last().unwrap().0.ends_with("done"));
        assert_eq!(settle(&mut a, &d, 4000), Step::Done(4000));
    }
}

#[test]
fn legacy_repeat_late_join_skips_copies_and_seeks_within_the_current_clip() {
    let item = parse(
        r#"<video src="spot" begin="200ms" dur="800ms" clipBegin="3s" repeat="indefinite"/>"#,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    assert_eq!(settle(&mut a, &d, 86_400_100), Step::Wake(86_400_200));
    assert!(d.starts.borrow().is_empty());
    assert_eq!(settle(&mut a, &d, 86_400_450), Step::Wake(86_401_000));
    assert_eq!(d.starts.borrow()[0].1, 3250);
    let visual = d.last_visual.get().unwrap();
    assert_eq!((visual.offset, visual.duration), (250, 800));
}

#[test]
fn legacy_syncbases_expose_the_end_of_all_copies() {
    let item = parse(
        r#"<par>
        <video src="spot" id="ad" begin="id(lead)(250ms)" end="id(lead)(end)" repeat="2"/>
        <img src="final" begin="id(ad)(end)" dur="100ms"/>
        <brush id="lead" dur="1s"/>
    </par>"#,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (now, next) in [(0, 250), (250, 1000), (1000, 1750), (1750, 1850)] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next));
    }
    assert_eq!(d.starts.borrow().len(), 3);
    assert!(d.starts.borrow()[2].0.ends_with("final"));
}

#[test]
fn legacy_repeat_can_bind_a_simple_duration_at_another_clips_eof() {
    let item = parse(
        r#"<par>
      <img src="slide" end="id(sound)(end)" repeat="3"/>
      <audio id="sound" src="music"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(Tick::MAX));
    d.eof.set(true);
    assert_eq!(settle(&mut a, &d, 600), Step::Wake(1200));
    assert_eq!(settle(&mut a, &d, 1200), Step::Wake(1800));
    assert_eq!(settle(&mut a, &d, 1800), Step::Done(1800));
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .filter(|(s, _)| s.ends_with("slide"))
            .count(),
        3
    );
}

#[test]
fn legacy_repeat_reinitializes_container_state_and_dynamic_sources() {
    let xml = r#"<smil><head><state><data><number>0</number></data></state></head>
      <body><par dur="2400ms">
        <seq begin="100ms" dur="900ms" repeat="2">
          <setvalue ref="number" value="number+1"/>
          <brush dur="900ms"/>
        </seq>
        <img src="card-{number}" begin="200ms" dur="800ms" repeat="2"/>
      </par></body></smil>"#;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for now in [0, 100, 200, 1000, 1100, 1200, 2000] {
        settle(&mut a, &d, now);
    }
    assert_eq!(
        &*d.starts.borrow(),
        &[("file:///card-1".into(), 0), ("file:///card-2".into(), 0)]
    );
}

#[test]
fn legacy_repeat_is_clipped_by_parent_even_inside_the_copy_delay() {
    let item = parse(r#"<par dur="1100ms"><video src="clip" begin="200ms" dur="800ms" repeat="indefinite"/></par>"#).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 200), Step::Wake(1000));
    assert_eq!(settle(&mut a, &d, 1000), Step::Wake(1100));
    assert_eq!(settle(&mut a, &d, 1100), Step::Done(1100));
    assert_eq!(d.starts.borrow().len(), 1);
}

#[test]
fn legacy_repeat_natural_eof_waits_before_reopening() {
    let item = parse(r#"<video src="spot" begin="100ms" repeat="2"/>"#).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    assert_eq!(settle(&mut a, &d, 100), Step::Wake(Tick::MAX));
    d.eof.set(true);
    assert_eq!(settle(&mut a, &d, 500), Step::Wake(600));
    d.eof.set(false);
    assert_eq!(settle(&mut a, &d, 600), Step::Wake(Tick::MAX));
    d.eof.set(true);
    assert_eq!(settle(&mut a, &d, 1200), Step::Done(1200));
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn legacy_repeat_is_ignored_when_modern_timing_wins() {
    for (attrs, end) in [
        (r#"repeatCount="1.5""#, 1500),
        (r#"repeatDur="1.7s""#, 1700),
        (r#"end="3s;5s""#, 1000),
        (r#"end="indefinite""#, 1000),
    ] {
        let item = parse(&format!(
            r#"<par><brush dur="1s" repeat="invalid" {attrs}/></par>"#
        ))
        .unwrap();
        assert_eq!(
            settle(
                &mut Active::new(&item, 0, Tick::MAX),
                &Fake::default(),
                2000
            ),
            Step::Done(end)
        );
    }
    for count in ["0", "1.5", "-2", "NaN", ""] {
        assert!(parse(&format!(r#"<brush dur="1s" repeat="{count}"/>"#)).is_err());
    }
}

#[test]
fn end_truncates_a_repeated_interval() {
    let item = parse(r#"<par><video src="a" dur="5s" repeatCount="indefinite" end="12s"/></par>"#)
        .unwrap();
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    assert_eq!(active.step(11_000, &decoder).unwrap(), Step::Wake(12_000));
    assert_eq!(decoder.starts.borrow()[0].1, 1000);
    assert_eq!(active.step(12_000, &decoder).unwrap(), Step::Done(12_000));
}

#[test]
fn old_wallclock_sequence_joins_nested_iteration_in_one_step() {
    let item=parse(r#"<par><seq begin="wallclock(2000-03-02T13:00:00Z)" repeatCount="indefinite">
        <img src="first" dur="1s"/>
        <par><video src="movie" begin="500ms" dur="1s" repeatCount="2"/><img src="background" dur="3s"/></par>
    </seq></par>"#).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(2750, &d).unwrap(), Step::Wake(3500));
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/movie".into(), 250),
            ("file:///demo/background".into(), 1750)
        ]
    );
    assert_eq!(a.step(4000, &d).unwrap(), Step::Wake(5000));
    assert!(d.starts.borrow().last().unwrap().0.ends_with("first"));
}

#[test]
fn repeated_group_uses_controlling_child_and_honors_fractional_final_play() {
    let item = parse(
        r#"<par endsync="short" repeatCount="2.5">
        <video id="short" src="movie" dur="2s"/>
        <img src="background" dur="9s"/>
    </par><img src="done" dur="1s"/>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(4550, &d).unwrap(), Step::Wake(5000));
    assert_eq!(d.starts.borrow()[0].1, 550);
    assert_eq!(a.step(5000, &d).unwrap(), Step::Wake(6000));
    assert!(d.starts.borrow().last().unwrap().0.ends_with("done"));
}

#[test]
fn daily_fixed_playlist_joins_the_same_phase_after_reload_and_after_a_late_wake() {
    use chrono::{Local, TimeDelta, TimeZone};
    let xml = r#"<smil><body><excl>
        <priorityClass><seq begin="wallclock(R/2026-01-01T12:00/P1D)" end="wallclock(R/2026-01-01T13:00/P1D)" repeatCount="indefinite">
            <img src="first" dur="1s"/><video src="menu" begin="500ms" dur="2.5s" clipBegin="3s"/>
        </seq></priorityClass>
        <priorityClass><seq repeatCount="indefinite"><video src="fallback" dur="1s"/></seq></priorityClass>
    </excl></body></smil>"#;
    let start = Local
        .with_ymd_and_hms(2026, 12, 10, 12, 0, 0)
        .single()
        .unwrap()
        .to_utc();
    for (epoch_ms, now) in [(-1000, 7750), (6750, 0), (4000, 2750), (3_598_750, 0)] {
        let item = playlist::parse(
            xml,
            &Url::parse("file:///show.smil").unwrap(),
            start + TimeDelta::milliseconds(epoch_ms),
        )
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        if epoch_ms < 0 {
            assert_eq!(a.step(0, &d).unwrap(), Step::Wake(1000));
        }
        assert_eq!(a.step(now, &d).unwrap(), Step::Wake(now + 1250));
        assert_eq!(
            d.starts.borrow().last().unwrap(),
            &("file:///menu".into(), 4250)
        );
        assert!(
            !d.starts
                .borrow()
                .iter()
                .any(|(url, _)| url.ends_with("first"))
        );
        a.step(now + 1250, &d).unwrap();
        let next = if epoch_ms == 3_598_750 {
            "fallback"
        } else {
            "first"
        };
        assert!(d.starts.borrow().last().unwrap().0.ends_with(next));
    }
}

#[test]
fn daily_known_window_rejoins_after_higher_priority_interrupt_and_rearms_links() {
    use chrono::{Local, TimeZone};
    let xml = r##"<smil><body><excl>
      <priorityClass><seq begin="wallclock(R/2026-01-01T12:00:01/P1D)" end="wallclock(R/2026-01-01T12:00:03/P1D)" repeatCount="indefinite"><brush dur="1s"/></seq></priorityClass>
      <priorityClass><seq begin="wallclock(R/2026-01-01T12:00/P1D)" end="wallclock(R/2026-01-01T13:00/P1D)" repeatCount="indefinite">
        <par dur="4s"><video src="menu" dur="4s"><area begin="500ms" dur="100ms" actuate="onLoad" href="#offer"/></video>
        <img id="offer" begin="indefinite" src="offer" dur="100ms"/></par>
      </seq></priorityClass>
    </excl></body></smil>"##;
    let epoch = Local
        .with_ymd_and_hms(2026, 12, 10, 12, 0, 0)
        .single()
        .unwrap()
        .to_utc();
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for t in [0, 500, 600, 1000, 2000, 3000, 4000, 4500] {
        settle(&mut a, &d, t);
    }
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .map(|(url, t)| (url.rsplit('/').next().unwrap(), *t))
            .collect::<Vec<_>>(),
        [
            ("menu", 0),
            ("offer", 0),
            ("menu", 3000),
            ("menu", 0),
            ("offer", 0)
        ]
    );
}

#[test]
fn daily_unknown_duration_uses_entry_time_instead_of_seeking_past_media() {
    use chrono::{Local, TimeZone};
    let xml = r#"<smil><body><excl><priorityClass>
        <seq begin="wallclock(R/2026-01-01T12:00/P1D)" end="wallclock(R/2026-01-01T13:00/P1D)" repeatCount="indefinite">
            <video src="live"/><img src="card" dur="1s"/>
        </seq></priorityClass></excl></body></smil>"#;
    let epoch = Local
        .with_ymd_and_hms(2026, 12, 10, 12, 30, 0)
        .single()
        .unwrap()
        .to_utc();
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(1800000));
    assert_eq!(*d.starts.borrow(), [("file:///live".into(), 0)]);
}

#[test]
fn daily_priority_windows_interrupt_and_release_the_fallback() {
    use chrono::{Local, TimeZone};
    let epoch = Local
        .with_ymd_and_hms(2026, 12, 10, 14, 42, 59)
        .single()
        .unwrap()
        .to_utc();
    let xml = r#"<smil><head><meta name="title" content="Test"/><meta http-equiv="Refresh" content="60" timeOut="5000"/></head>
      <body><par dur="indefinite"><excl>
      <priorityClass higher="stop" lower="defer" peers="stop">
      <seq begin="wallclock(R/2026-01-01T14:43:00/P1D)" end="wallclock(R/2026-01-01T14:44:00/P1D)" repeatCount="indefinite"><video src="menu"/></seq></priorityClass>
      <priorityClass><seq repeatCount="indefinite"><video src="ad"/></seq></priorityClass>
      </excl></par></body></smil>"#;
    let base = Url::parse("https://example.org/show").unwrap();
    let item = playlist::parse(xml, &base, epoch).unwrap();
    assert_eq!(item.refresh_seconds, Some(60));
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    for (t, next, name) in [
        (0, 1000, "ad"),
        (1000, 61000, "menu"),
        (61000, 86401000, "ad"),
        (86401000, 86461000, "menu"),
    ] {
        assert_eq!(active.step(t, &decoder).unwrap(), Step::Wake(next));
        assert_eq!(
            decoder.starts.borrow().last().unwrap().0,
            base.join(name).unwrap().as_str()
        );
    }
    decoder.eof.set(true);
    assert_eq!(
        active.step(86409000, &decoder).unwrap(),
        Step::Wake(86409000)
    );
    decoder.eof.set(false);
    active.step(86409000, &decoder).unwrap();
    assert_eq!(decoder.starts.borrow().len(), 5);
}

#[test]
fn parallel_regions_scale_inside_a_stable_window() {
    use eframe::egui::{Rect, pos2, vec2};
    let xml = r#"<smil xmlns="http://www.w3.org/ns/SMIL">
      <head><layout><root-layout width="1000px" height="500"/>
        <region xml:id="left" width="50%" fit="meet"/>
        <region id="right" right="0" width="500px" z-index="2" fit="slice"/>
      </layout></head>
      <body><par><img region="left" dur="5s" src="a"/><video region="right" src="b" mediaAlign="midRight"/></par></body>
    </smil>"#;
    let base = Url::parse("file:///show.smil").unwrap();
    let root = playlist::parse(xml, &base, epoch()).unwrap();
    let playlist::Kind::Seq(body) = root.kind else {
        panic!()
    };
    let playlist::Kind::Par(children, _) = &body[0].kind else {
        panic!()
    };
    let screen = Rect::from_min_size(pos2(0., 0.), vec2(800., 800.));
    let media = vec2(800., 400.);
    let region = |index: usize| {
        let playlist::Kind::Media { region, .. } = children[index].kind else {
            panic!()
        };
        region
    };
    let (left, content) = region(0).rects(screen, media);
    assert_eq!(left, Rect::from_min_max(pos2(0., 200.), pos2(400., 600.)));
    assert_eq!(content.size(), vec2(400., 200.));
    let (right, cropped) = region(1).rects(screen, media);
    assert_eq!(content.min, left.min);
    assert_eq!(cropped.right(), right.right());
    assert_eq!(right.left(), left.right());
    assert_eq!(cropped.size(), vec2(800., 400.));
    assert!(region(1).z > region(0).z);
    let fallback = playlist::parse(
        &xml.replace(r#"region="right""#, r#"region="missing""#),
        &base,
        epoch(),
    )
    .unwrap();
    let playlist::Kind::Seq(body) = fallback.kind else {
        panic!()
    };
    let playlist::Kind::Par(children, _) = &body[0].kind else {
        panic!()
    };
    let playlist::Kind::Media { region, .. } = children[1].kind else {
        panic!()
    };
    assert_eq!(
        region.rects(screen, media).0,
        Rect::from_min_max(pos2(0., 200.), pos2(800., 600.))
    );
}

#[test]
fn fractional_repeats_and_repeat_duration_bound_the_final_iteration() {
    for attr in [
        r#"repeatCount="2.5""#,
        r#"repeatCount="5" repeatDur="5s""#,
        r#"repeatDur="5s""#,
    ] {
        let item = parse(&format!(r#"<video src="a" dur="2s" {attr}/>"#)).unwrap();
        let decoder = Fake::default();
        let mut active = Active::new(&item, 0, Tick::MAX);
        assert_eq!(active.step(4500, &decoder).unwrap(), Step::Wake(5000));
        assert_eq!(decoder.starts.borrow()[0].1, 500);
        assert_eq!(active.step(5000, &decoder).unwrap(), Step::Done(5000));
    }
}

#[test]
fn implicit_sequence_repeats_after_natural_eof() {
    let item =
        parse(r#"<seq repeatCount="2"><video src="a"/><img src="b" dur="1s"/></seq>"#).unwrap();
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    active.step(0, &decoder).unwrap();
    decoder.eof.set(true);
    assert_eq!(active.step(2000, &decoder).unwrap(), Step::Wake(3000));
    decoder.eof.set(false);
    assert_eq!(active.step(3000, &decoder).unwrap(), Step::Wake(3000));
    active.step(3000, &decoder).unwrap();
    decoder.eof.set(true);
    assert_eq!(active.step(6000, &decoder).unwrap(), Step::Wake(7000));
    assert_eq!(active.step(7000, &decoder).unwrap(), Step::Done(7000));
    assert_eq!(decoder.starts.borrow().len(), 4);
}

#[test]
fn parallel_group_end_rules_respect_the_selected_child_and_explicit_duration() {
    for (rule, end) in [
        ("first", 1000),
        ("middle", 2000),
        ("id(middle)", 2000),
        ("last", 3000),
        ("all", 3000),
    ] {
        let item = parse(&format!(
            r#"<par endsync="{rule}">
          <video src="long" dur="3s"/>
          <img src="mid" xml:id="middle" dur="2s"/>
          <audio src="short" dur="1s"/>
        </par><video src="next" dur="5s"/>"#
        ))
        .unwrap();
        let mut active = Active::new(&item, 0, Tick::MAX);
        let decoder = Fake::default();
        assert_eq!(active.step(0, &decoder).unwrap(), Step::Wake(1000));
        assert_eq!(active.step(end, &decoder).unwrap(), Step::Wake(end + 5000));
        assert_eq!(
            decoder.starts.borrow().last().unwrap().0,
            "file:///demo/next"
        );
    }
    let item = parse(
        r#"<par endsync="first" dur="4s"><img src="a" dur="1s"/><img src="b" dur="3s"/></par>"#,
    )
    .unwrap();
    let mut active = Active::new(&item, 0, Tick::MAX);
    let decoder = Fake::default();
    assert_eq!(active.step(1000, &decoder).unwrap(), Step::Wake(3000));
    assert_eq!(active.step(3000, &decoder).unwrap(), Step::Wake(4000));
    assert!(parse(r#"<par endsync="missing"><img src="a"/></par>"#).is_err());
}

#[test]
fn freeze_bridges_a_sequence_gap_and_hold_survives_the_next_start() {
    for (fill, gap_count, next_count) in [("remove", 0, 1), ("freeze", 1, 1), ("hold", 1, 2)] {
        let item = parse(&format!(
            r#"<seq fillDefault="{fill}">
            <img src="a" dur="1s"/><video src="b" begin="1s" dur="2s"/>
        </seq>"#
        ))
        .unwrap();
        let decoder = Fake::default();
        let mut active = Active::new(&item, 0, Tick::MAX);
        let count = || Rc::strong_count(&decoder.eof) - 1;
        active.step(0, &decoder).unwrap();
        assert_eq!(count(), 1);
        assert_eq!(active.step(1000, &decoder).unwrap(), Step::Wake(2000));
        assert_eq!(count(), gap_count);
        active.step(2000, &decoder).unwrap();
        assert_eq!(count(), next_count);
        assert_eq!(active.step(4000, &decoder).unwrap(), Step::Done(4000));
        drop(active);
        assert_eq!(count(), 0);
    }
}

#[test]
fn discrete_background_fills_its_parallel_container() {
    let item =
        parse(r#"<par><img src="background"/><video src="motion" dur="3s"/></par>"#).unwrap();
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    assert_eq!(active.step(0, &decoder).unwrap(), Step::Wake(3000));
    assert_eq!(Rc::strong_count(&decoder.eof), 3);
    assert_eq!(active.step(2000, &decoder).unwrap(), Step::Wake(3000));
    assert_eq!(Rc::strong_count(&decoder.eof), 3);
}

#[test]
fn active_duration_bounds_respect_repeats_and_parent_deadlines() {
    for (attrs, boundary) in [
        ("dur='1s' min='3s'", 3000),
        ("dur='5s' end='1s' min='3s'", 3000),
        ("dur='2s' repeatCount='indefinite' max='5s'", 5000),
        ("dur='2s' min='9s' max='1s'", 2000),
        ("dur='1s' min='20s'", 6000),
    ] {
        let item = parse(&format!(
            "<par dur='6s'><seq><video src='a' {attrs}/><video src='b'/></seq></par>"
        ))
        .unwrap();
        let decoder = Fake::default();
        let mut active = Active::new(&item, 0, Tick::MAX);
        active.step(0, &decoder).unwrap();
        active.step(boundary - 1, &decoder).unwrap();
        assert!(
            decoder
                .starts
                .borrow()
                .iter()
                .all(|(url, _)| url.ends_with("/a"))
        );
        active.step(boundary, &decoder).unwrap();
        assert_eq!(
            decoder.starts.borrow().last().unwrap().0.ends_with("/b"),
            boundary < 6000
        );
    }
}

#[test]
fn switch_and_inline_conditions_filter_before_timing_and_lookahead() {
    let xml = r#"<smil><head><customAttributes>
        <customTest xml:id="store" defaultState="true"/>
        <customTest id="closed"/>
    </customAttributes></head><body>
        <img src="omitted" dur="20s" customTest="store + closed"/>
        <par endsync="chosen">
          <video systemScreenDepth="48" src="omitted"/>
          <switch>
            <video systemComponent="urn:gstreamer:element:no-such-factory-for-rsmil" src="unavailable"/>
            <img id="chosen" src="visible" customTest="store" dur="1s"/>
            <video src="fallback"/>
          </switch>
          <video src="background" dur="10s"/>
        </par>
        <switch><audio src="omitted" customTest="closed"/></switch>
    </body></smil>"#;
    let base = Url::parse("https://example.org/show.smil").unwrap();
    let item = playlist::parse(xml, &base, epoch()).unwrap();
    assert_eq!(item.first_resource().unwrap().path(), "/visible");
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    assert_eq!(active.step(0, &decoder).unwrap(), Step::Wake(1000));
    assert_eq!(active.step(1000, &decoder).unwrap(), Step::Done(1000));
    assert_eq!(decoder.starts.borrow().len(), 2);
}

#[test]
fn selected_media_obey_network_source_restrictions() {
    let base = Url::parse("https://example.org/show.smil").unwrap();
    let xml = r#"<smil><body><switch><video src="file:///private.mp4"/></switch></body></smil>"#;
    assert!(playlist::parse(xml, &base, epoch()).is_err());
}

#[test]
fn sequential_transition_retains_exactly_one_previous_layer_until_the_wipe_ends() {
    let xml = r#"<smil><head>
      <transition xml:id="unused" type="unknown"/>
      <transition id="wipe" type="barWipe" dur="600ms" direction="reverse"/>
    </head><body>
      <img src="a" dur="1s" fill="transition"/>
      <img src="b" dur="2s" transIn="unused; wipe"/>
    </body></smil>"#;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    assert_eq!(active.step(0, &decoder).unwrap(), Step::Wake(1000));
    assert_eq!(active.step(1000, &decoder).unwrap(), Step::Wake(1600));
    assert_eq!(Rc::strong_count(&decoder.eof), 3);
    assert_eq!(active.step(1600, &decoder).unwrap(), Step::Wake(3000));
    assert_eq!(Rc::strong_count(&decoder.eof), 2);
    assert_eq!(active.step(3000, &decoder).unwrap(), Step::Done(3000));
}

#[test]
fn text_markers_determine_implicit_duration_and_parent_holds_last_fragment() {
    let item = parse(
        r#"<par><smilText>Opening<clear next="1s"/>Open</smilText><video src="a" dur="2s"/></par>"#,
    )
    .unwrap();
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    assert_eq!(active.step(0, &decoder).unwrap(), Step::Wake(1000));
    assert_eq!(active.step(1000, &decoder).unwrap(), Step::Wake(2000));
    assert_eq!(Rc::strong_count(&decoder.eof), 3);
    assert_eq!(active.step(2000, &decoder).unwrap(), Step::Done(2000));
}

#[test]
fn failed_indefinite_media_reopens_without_restarting_siblings_or_seeking_past_live_content() {
    let item=parse(r#"<par dur="12s"><video src="live" clipBegin="1s" dur="indefinite"/><img src="logo" dur="12s"/></par>"#).unwrap();
    let d = Fake {
        signage: true,
        simulate_failure: Cell::new(true),
        ..Default::default()
    };
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(5000));
    assert_eq!(a.step(4999, &d).unwrap(), Step::Wake(5000));
    assert_eq!(d.starts.borrow().len(), 2);
    assert_eq!(a.step(5000, &d).unwrap(), Step::Wake(12000));
    assert_eq!(
        d.starts.borrow()[2],
        ("file:///demo/live".to_string(), 1000)
    );
    assert_eq!(d.failures.get(), 1);
    assert_eq!(a.step(12000, &d).unwrap(), Step::Done(12000));
}

#[test]
fn failed_timed_media_preserves_slot_and_natural_failure_skips_repeats() {
    for (attrs, boundary) in [(r#"dur="2s""#, 2000), (r#"repeatCount="indefinite""#, 0)] {
        let item = parse(&format!(
            r#"<video src="bad" {attrs}/><img src="ok" dur="1s"/>"#
        ))
        .unwrap();
        let d = Fake {
            signage: true,
            simulate_failure: Cell::new(true),
            ..Default::default()
        };
        let mut a = Active::new(&item, 0, Tick::MAX);
        if boundary > 0 {
            assert_eq!(a.step(0, &d).unwrap(), Step::Wake(boundary));
        }
        assert_eq!(a.step(boundary, &d).unwrap(), Step::Wake(boundary + 1000));
        assert_eq!(d.starts.borrow()[1], ("file:///demo/ok".into(), 0));
    }
}

#[test]
fn supervision_recovers_from_worker_errors_and_propagates_once_errors() {
    let (_tx, rx) = mpsc::sync_channel(1);
    let stop = AtomicBool::new(false);
    let mut calls = 0;
    supervise(
        true,
        &stop,
        &rx,
        &AtomicBool::new(false),
        Duration::ZERO,
        |retry| {
            calls += 1;
            assert_eq!(retry, calls != 1);
            match calls {
                1 => bail!("startup failure"),
                2 => panic!("test worker fault"),
                _ => Ok(()),
            }
        },
    )
    .unwrap();
    assert_eq!(calls, 3);
    let error = supervise(
        false,
        &stop,
        &rx,
        &AtomicBool::new(false),
        Duration::ZERO,
        |_| bail!("invalid playlist"),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "invalid playlist");
}

#[test]
fn stop_during_failed_startup_prevents_retry() {
    let (tx, rx) = mpsc::sync_channel(1);
    let stop = AtomicBool::new(false);
    let mut calls = 0;
    supervise(
        true,
        &stop,
        &rx,
        &AtomicBool::new(false),
        Duration::from_secs(5),
        |_| {
            calls += 1;
            stop.store(true, Ordering::Relaxed);
            tx.try_send(()).unwrap();
            bail!("unavailable")
        },
    )
    .unwrap();
    assert_eq!(calls, 1);
}

#[test]
fn syncbase_forward_references_follow_repeated_active_end_in_parent_time() {
    let item = parse(
        r#"<par begin="2s">
      <video src="last" begin="banner.end + 250ms" dur="1s"/>
      <img id="banner" src="middle" begin="ad.end - 500ms" end="ad.end+1s"/>
      <video xml:id="ad" src="first" begin="1s" dur="2s" repeatCount="2.5"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(2000, &d).unwrap(), Step::Wake(3000));
    assert_eq!(a.step(3000, &d).unwrap(), Step::Wake(5000));
    assert_eq!(a.step(7000, &d).unwrap(), Step::Wake(7500));
    assert_eq!(a.step(7500, &d).unwrap(), Step::Wake(8000));
    assert_eq!(a.step(8000, &d).unwrap(), Step::Wake(9000));
    assert_eq!(a.step(9000, &d).unwrap(), Step::Wake(9250));
    assert_eq!(a.step(9500, &d).unwrap(), Step::Wake(10250));
    assert_eq!(
        d.starts.borrow().last().unwrap(),
        &("file:///demo/last".into(), 250)
    );
    assert_eq!(a.step(10250, &d).unwrap(), Step::Done(10250));
}

#[test]
fn syncbase_natural_eof_resolves_pending_start_and_end_without_restart() {
    let item = parse(
        r#"<par>
      <img src="next" begin="movie.end+300ms" dur="1s"/>
      <img src="overlay" end="movie.end"/>
      <video id="movie" src="intro"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(Tick::MAX));
    assert_eq!(d.starts.borrow().len(), 2);
    d.eof.set(true);
    assert_eq!(a.step(1400, &d).unwrap(), Step::Wake(1400));
    d.eof.set(false);
    assert_eq!(a.step(1400, &d).unwrap(), Step::Wake(1700));
    assert_eq!(a.step(1700, &d).unwrap(), Step::Wake(2700));
    assert_eq!(d.starts.borrow().len(), 3);
    assert_eq!(a.step(2700, &d).unwrap(), Step::Done(2700));
}

#[test]
fn syncbase_min_and_clipped_max_do_not_depend_on_freeze() {
    let item = parse(
        r#"<par>
      <video id="a" src="first" min="3s" fill="freeze"/>
      <video id="b" src="second" begin="a.end" dur="10s" max="2s"/>
      <img src="last" begin="b.end" dur="1s"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    a.step(0, &d).unwrap();
    d.eof.set(true);
    assert_eq!(a.step(1000, &d).unwrap(), Step::Wake(1000));
    d.eof.set(false);
    assert_eq!(a.step(1000, &d).unwrap(), Step::Wake(3000));
    assert_eq!(a.step(3000, &d).unwrap(), Step::Wake(5000));
    assert_eq!(a.step(5000, &d).unwrap(), Step::Wake(6000));
    assert_eq!(a.step(6000, &d).unwrap(), Step::Done(6000));
}

#[test]
fn syncbase_same_start_retains_document_order_and_resets_on_parent_repeat() {
    let item = parse(
        r#"<par dur="3s" repeatCount="2">
      <video src="one" begin="spot\.1.begin" dur="1s"/>
      <video src="two" id="spot.1" begin="1s" dur="1s"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for base in [0, 3000] {
        assert_eq!(a.step(base, &d).unwrap(), Step::Wake(base + 1000));
        assert_eq!(a.step(base + 1000, &d).unwrap(), Step::Wake(base + 2000));
    }
    let starts = d.starts.borrow();
    assert_eq!(starts.len(), 4);
    assert!(starts[0].0.ends_with("one") && starts[1].0.ends_with("two"));
    assert_eq!(starts[..2], starts[2..]);
}

#[test]
fn unsupported_syncbase_graphs_report_errors() {
    for nodes in [
        r#"<img src="a" begin="missing.end"/>"#,
        r#"<img src="a" id="a" begin="a.end"/>"#,
        r#"<img src="a" id="a" begin="b.end"/><img src="b" id="b" begin="a.begin"/>"#,
        r#"<img src="a" id="a"/><img src="b" id="a"/>"#,
        r#"<img src="a" id="a"/><img src="b" begin="a.end+"/> "#,
    ] {
        assert!(parse(&format!("<par>{nodes}</par>")).is_err(), "{nodes}");
    }
}

#[test]
fn syncbase_forecast_is_only_used_for_negative_offsets() {
    let item = parse(
        r#"<par>
      <video src="intro" id="clip"/>
      <img src="before" begin="clip.end-1s" dur="1s"/>
      <img src="after" begin="clip.end" dur="1s"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake {
        forecast: Some(4000),
        ..Default::default()
    };
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(0));
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(3000));
    assert_eq!(a.step(3000, &d).unwrap(), Step::Wake(4000));
    assert_eq!(a.step(4000, &d).unwrap(), Step::Wake(Tick::MAX));
    assert_eq!(d.starts.borrow().len(), 2);
    d.eof.set(true);
    assert_eq!(a.step(4500, &d).unwrap(), Step::Wake(4500));
    d.eof.set(false);
    assert_eq!(a.step(4500, &d).unwrap(), Step::Wake(5500));
    assert_eq!(d.starts.borrow()[2], ("file:///demo/after".into(), 0));
}

// Deliver same-timestamp event chains as the scheduler would, with a guard
// against an accidental zero-delay wake loop.
fn settle(active: &mut Active<'_>, d: &Fake, now: Tick) -> Step {
    for _ in 0..16 {
        match active.step(now, d).unwrap() {
            Step::Wake(at) if at <= now => continue,
            other => return other,
        }
    }
    panic!("event chain did not settle at {now}");
}

#[test]
fn late_dispatch_preserves_begin_and_end_timestamps() {
    let item = parse(
        r#"<par>
        <img src="before" begin="movie.beginEvent - 0.25s" end="movie.endEvent + 250ms"/>
        <video src="movie" id="movie" begin="1s" dur="2s"/>
        <img src="after" begin="movie.endEvent+500ms" dur="1s"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(1000));
    assert_eq!(settle(&mut a, &d, 1100), Step::Wake(3000));
    assert_eq!(d.starts.borrow()[1], ("file:///demo/before".into(), 350));
    assert_eq!(settle(&mut a, &d, 3010), Step::Wake(3250));
    assert_eq!(settle(&mut a, &d, 3250), Step::Wake(3500));
    assert_eq!(settle(&mut a, &d, 3500), Step::Wake(4500));
    assert_eq!(settle(&mut a, &d, 4500), Step::Done(4500));
}

#[test]
fn restart_delivers_end_and_begin_to_siblings_and_nested_listeners() {
    let item = parse(
        r#"<par dur="4s">
        <video id="ad" src="movie" begin="0;accesskey(r)" dur="2s"/>
        <img src="sibling" begin="ad.endEvent+100ms" dur="50ms"/>
        <par dur="4s"><img src="nested" begin="ad.endEvent+200ms" dur="50ms"/>
        <img src="start" begin="ad.beginEvent+300ms" dur="50ms"/></par>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for now in [0, 300, 350] {
        settle(&mut a, &d, now);
    }
    a.input(timing::Input::Key('r'), 500);
    assert_eq!(settle(&mut a, &d, 550), Step::Wake(600));
    for t in [600, 650, 700, 750, 800, 850, 2500, 2600, 2650, 2700] {
        settle(&mut a, &d, t);
    }
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .map(|(url, _)| url.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        [
            "movie", "start", "movie", "sibling", "nested", "start", "sibling", "nested"
        ]
    );
}

#[test]
fn nested_cutoff_only_ends_observed_children_once() {
    for group in [
        r#"<excl><seq begin="0"><par>{items}</par></seq><brush begin="1s" dur="1s"/></excl>"#,
        r#"<seq dur="1s"><par>{items}</par></seq>"#,
        r#"<par endsync="first"><brush dur="1s"/><par>{items}</par></par>"#,
        r#"<par dur="1s"><excl><priorityClass peers="pause"><par begin="0">{items}</par><brush begin="500ms" dur="2s"/></priorityClass></excl></par>"#,
    ] {
        let group = group.replace(
            "{items}",
            r#"<video id="running" src="live" dur="5s"/>
            <brush id="done" dur="200ms" fill="freeze"/>
            <brush id="future" begin="2s" dur="1s"/>
            <brush id="guarded" expr="false()" dur="5s"/>"#,
        );
        let item = parse(&format!(
            r#"<par dur="4s">{group}
            <img src="finished" begin="done.endEvent+50ms" dur="50ms"/>
            <img src="alert" begin="running.endEvent+100ms" dur="50ms"/>
            <img src="next" begin="running.end+200ms" dur="50ms"/>
            <img src="unexpected" begin="future.endEvent;guarded.endEvent" dur="100ms"/>
        </par>"#
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        for t in [0, 200, 250, 300, 500] {
            settle(&mut a, &d, t);
        }
        assert_eq!(settle(&mut a, &d, 1050), Step::Wake(1100), "{group}");
        for t in [1100, 1150, 1200, 2000, 3000] {
            settle(&mut a, &d, t);
        }
        assert_eq!(
            d.starts
                .borrow()
                .iter()
                .map(|(url, _)| url.rsplit('/').next().unwrap())
                .collect::<Vec<_>>(),
            ["live", "finished", "alert", "next"],
            "{group}"
        );
    }
}

#[test]
fn controlling_child_clips_nested_media_and_negative_offsets() {
    for sync in ["first", "stop"] {
        let item = parse(&format!(
            r#"<par dur="5s">
            <par endsync="{sync}"><seq><video src="movie" id="clip" dur="8s"/></seq>
              <brush id="stop" dur="1s"/>
            </par>
            <img src="countdown" begin="clip.end-250ms" dur="100ms"/>
            <img src="after" begin="clip.end+250ms" dur="100ms"/>
        </par>"#
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        for (at, next) in [
            (0, 750),
            (750, 850),
            (850, 1000),
            (1000, 1250),
            (1250, 1350),
        ] {
            assert_eq!(settle(&mut a, &d, at), Step::Wake(next), "{sync} {at}");
        }
        assert_eq!(d.starts.borrow().len(), 3);
    }
}

#[test]
fn keypress_ending_a_sequence_updates_its_nested_syncbase() {
    let item = parse(
        r#"<par dur="5s">
        <seq end="accesskey(x)"><video src="movie" id="clip" dur="4s"/></seq>
        <img src="after" begin="clip.end+250ms" dur="100ms"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    a.input(timing::Input::Key('x'), 1000);
    assert_eq!(settle(&mut a, &d, 1030), Step::Wake(1250));
    assert_eq!(settle(&mut a, &d, 1250), Step::Wake(1350));
    assert_eq!(settle(&mut a, &d, 1350), Step::Wake(5000));
}

#[test]
fn restarting_a_group_and_repeating_it_end_each_child_iteration() {
    for (attrs, key) in [
        (r#"begin="0;accesskey(r)" dur="2s""#, true),
        (r#"dur="1s" repeatCount="3""#, false),
    ] {
        let item = parse(&format!(
            r#"<par dur="4s"><seq {attrs}>
          <video id="movie" src="movie" dur="6s"/>
        </seq><img src="caption" begin="movie.endEvent+100ms" dur="50ms"/></par>"#
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        settle(&mut a, &d, 0);
        if key {
            a.input(timing::Input::Key('r'), 1000);
        }
        for t in [1050, 1100, 1150, 2000, 2100, 2150, 3000, 3100, 3150] {
            settle(&mut a, &d, t);
        }
        assert_eq!(
            d.starts
                .borrow()
                .iter()
                .filter(|(url, _)| url.ends_with("caption"))
                .count(),
            if key { 2 } else { 3 },
            "{attrs}"
        );
    }
}

#[test]
fn suspended_sequence_expires_on_parent_clock_and_releases_nested_cues() {
    let item = parse(
        r#"<par dur="5s"><excl><priorityClass peers="pause">
        <seq begin="0" end="2s"><video id="movie" src="movie" dur="1s"/></seq>
        <brush begin="500ms" dur="3s"/>
    </priorityClass></excl>
    <img src="caption" begin="movie.endEvent+100ms" dur="50ms"/>
    <img src="overlay" begin="movie.end+200ms" dur="50ms"/></par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 500),
        (500, 2000),
        (2050, 2100),
        (2100, 2150),
        (2150, 2200),
        (2200, 2250),
        (2250, 3500),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "{now}");
    }
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn daily_window_clips_fallback_cues_to_the_scheduled_flip() {
    use chrono::{Local, TimeZone};
    let epoch = Local
        .with_ymd_and_hms(2026, 12, 10, 14, 42, 59)
        .single()
        .unwrap()
        .to_utc();
    let xml = r#"<smil><body><par dur="65s"><excl>
      <priorityClass><seq begin="wallclock(R/2026-01-01T14:43:00/P1D)" end="wallclock(R/2026-01-01T14:44:00/P1D)" repeatCount="indefinite"><video src="menu" id="menu" dur="90s"/></seq></priorityClass>
      <priorityClass><seq repeatCount="indefinite"><video id="ad" src="ad" dur="30s"/></seq></priorityClass>
      </excl><img src="early" begin="ad.end-200ms" dur="50ms"/>
      <img src="caption" begin="ad.endEvent+100ms;menu.endEvent+100ms" dur="50ms"/></par></body></smil>"#;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (t, next) in [
        (0, 800),
        (800, 850),
        (850, 1000),
        (1050, 1100),
        (1100, 1150),
        (1150, 61000),
        (61040, 61100),
        (61100, 61150),
    ] {
        assert_eq!(settle(&mut a, &d, t), Step::Wake(next), "{t}");
    }
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .map(|(url, _)| url.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        ["ad", "early", "menu", "caption", "ad", "caption"]
    );
}

#[test]
fn exclusive_interruptions_and_paused_expiry_publish_end_to_other_containers() {
    for (policy, deadline) in [("stop", 1000), ("pause", 1500)] {
        let item = parse(&format!(
            r#"<par dur="5s"><excl><priorityClass peers="{policy}">
            <video id="clip" begin="0" end="1500ms" src="movie"/>
            <video begin="1s" dur="2s" src="alert"/>
        </priorityClass></excl>
        <img begin="clip.endEvent+100ms" src="done" dur="100ms"/></par>"#
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        settle(&mut a, &d, 0);
        settle(&mut a, &d, 1000);
        assert_eq!(
            settle(&mut a, &d, deadline + 40),
            Step::Wake(deadline + 100)
        );
        settle(&mut a, &d, deadline + 100);
        settle(&mut a, &d, deadline + 200);
        settle(&mut a, &d, 3000);
        assert_eq!(
            d.starts
                .borrow()
                .iter()
                .filter(|(url, _)| url.ends_with("done"))
                .count(),
            1
        );
    }
}

#[test]
fn exclusive_repeat_after_resume_keeps_parent_clock_timestamp() {
    let item = parse(
        r#"<excl><priorityClass peers="pause">
        <video id="loop" begin="0" dur="1s" repeatCount="3" src="movie"/>
        <video begin="500ms" dur="1s" src="alert"/>
        <img begin="loop.repeat(1)+200ms" dur="100ms" src="offer"/>
    </priorityClass></excl>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for t in [0, 500, 1500] {
        settle(&mut a, &d, t);
    }
    assert_eq!(settle(&mut a, &d, 2070), Step::Wake(2200));
    settle(&mut a, &d, 2200);
    assert!(d.starts.borrow().last().unwrap().0.ends_with("offer"));
}

#[test]
fn repeat_number_counts_boundaries_and_includes_a_partial_final_iteration() {
    let item = parse(
        r#"<par>
        <img src="caption" begin="loop.repeat(2)+100ms" dur="200ms"/>
        <img src="absent" begin="loop.repeat(3)" dur="5s"/>
        <video id="loop" src="ad" dur="1s" repeatCount="2.5"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 1000),
        (1000, 2000),
        (2000, 2100),
        (2100, 2300),
        (2300, 2500),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next));
    }
    assert_eq!(settle(&mut a, &d, 2500), Step::Done(2500));
    assert_eq!(d.starts.borrow().len(), 4);
    assert!(d.starts.borrow()[3].0.ends_with("caption"));
}

#[test]
fn repeated_events_respect_inherited_restart_and_parent_reset() {
    for (policy, count) in [("always", 6), ("whenNotActive", 4), ("never", 2)] {
        let item = parse(&format!(
            r#"<par restartDefault="{policy}" dur="4s" repeatCount="2">
          <video id="a" src="ad" dur="1s" repeatCount="4"/>
          <img src="label" begin="a.repeatEvent" dur="1.5s"/>
        </par>"#
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        for t in 0..=16 {
            settle(&mut a, &d, t * 500);
        }
        assert_eq!(
            d.starts
                .borrow()
                .iter()
                .filter(|(url, _)| url.ends_with("label"))
                .count(),
            count,
            "{policy}"
        );
    }
}

#[test]
fn delayed_repeats_do_not_overwrite_each_other() {
    let item = parse(
        r#"<par><video id="a" src="ad" dur="1s" repeatCount="3"/>
        <img src="label" begin="a.repeat + 1.5s" dur="2s"/></par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for t in 0..=10 {
        settle(&mut a, &d, t * 500);
    }
    assert_eq!(settle(&mut a, &d, 5500), Step::Done(5500));
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .filter(|(url, _)| url.ends_with("label"))
            .count(),
        2
    );
}

#[test]
fn natural_repeat_events_wait_for_the_next_iteration() {
    let item = parse(
        r#"<par><video id="clip" src="ad" repeatCount="2"/>
        <img src="label" begin="clip.repeat(1)" dur="1s"/></par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(Tick::MAX));
    d.eof.set(true);
    assert_eq!(a.step(1700, &d).unwrap(), Step::Wake(1700));
    d.eof.set(false);
    assert_eq!(settle(&mut a, &d, 1700), Step::Wake(2700));
    assert_eq!(d.starts.borrow().len(), 3);
    assert_eq!(settle(&mut a, &d, 2700), Step::Wake(Tick::MAX));
    d.eof.set(true);
    assert_eq!(settle(&mut a, &d, 4200), Step::Done(4200));
}

#[test]
fn late_join_skips_unobserved_repeats_and_endsync_distinguishes_unresolved_children() {
    for (rule, result) in [
        ("last", Step::Done(3000)),
        ("all", Step::Wake(Tick::MAX)),
        ("pending", Step::Wake(Tick::MAX)),
    ] {
        let item = parse(&format!(
            r#"<par endsync="{rule}"><video id="a" src="ad" dur="1s" repeatCount="3"/>
            <img id="pending" src="missed" begin="a.repeat(1)" dur="1s"/>
            <img begin="indefinite" src="never" dur="1s"/></par>"#
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        assert_eq!(settle(&mut a, &d, 2200), Step::Wake(3000));
        assert_eq!(settle(&mut a, &d, 3000), result);
        assert_eq!(d.starts.borrow().len(), 1);
    }
}

#[test]
fn malformed_event_and_restart_values_are_rejected() {
    for attr in [
        r#"begin="a.repeat(-1)""#,
        r#"begin="a.repeat(2.5)""#,
        r#"begin="a.repeat()""#,
        r#"begin="a.repeat(1)+""#,
        r#"restart="sometimes""#,
        r#"restartDefault="default""#,
    ] {
        assert!(
            parse(&format!(
                r#"<par><img id="a" src="a"/><img src="b" {attr}/></par>"#
            ))
            .is_err(),
            "{attr}"
        );
    }
}

#[test]
fn one_event_can_schedule_both_boundaries_and_never_suppresses_future_delays() {
    let item = parse(
        r#"<par><video id="ad" src="ad" dur="1s" repeatCount="3"/>
        <img src="label" restart="never" begin="ad.repeat+1.5s" end="ad.repeat+1.75s"/></par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for t in [0, 1000, 2000] {
        settle(&mut a, &d, t);
    }
    assert_eq!(settle(&mut a, &d, 2500), Step::Wake(2750));
    assert_eq!(settle(&mut a, &d, 2750), Step::Wake(3000));
    assert_eq!(settle(&mut a, &d, 3000), Step::Done(3000));
}

#[test]
fn timing_lists_sort_deduplicate_and_pair_eligible_ends() {
    let item =
        parse(r#"<par><video src="ad" begin="6s; 2s; 0s; 2000ms; 4s" end="5s;1s;3s"/></par>"#)
            .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for now in [0, 1000, 2000, 3000, 4000] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(now + 1000));
    }
    assert_eq!(settle(&mut a, &d, 5000), Step::Done(5000));
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn timing_lists_preserve_a_shared_boundary_and_reinitialize_on_loop() {
    let item =
        parse(r#"<par dur="4s" repeatCount="2"><video src="ad" begin="0;2" end="2;4"/></par>"#)
            .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for now in [0, 2000, 4000, 6000] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(now + 2000));
    }
    assert_eq!(settle(&mut a, &d, 8000), Step::Done(8000));
    assert_eq!(d.starts.borrow().len(), 4);
}

#[test]
fn scheduled_restarts_apply_policy_and_seek_into_latest_valid_interval() {
    for (policy, expected) in [("always", 500), ("whenNotActive", 1500), ("never", 1500)] {
        let item = parse(&format!(
            r#"<par><video src="ad" begin="0s;1s;3s" dur="2s" restart="{policy}"/></par>"#
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        settle(&mut a, &d, 1500);
        assert_eq!(*d.starts.borrow(), [("file:///demo/ad".into(), expected)]);
        settle(&mut a, &d, 3000);
        assert_eq!(
            d.starts.borrow().len(),
            if policy == "never" { 1 } else { 2 }
        );
    }
}

#[test]
fn event_can_precede_a_wallclock_and_syncbase_start() {
    let item=parse(r#"<par>
        <img src="banner" begin="wallclock(2025-03-02T13:00:04Z); ad.repeat(1)+250ms; ad.end+500ms" dur="0.5s"/>
        <video src="ad" id="ad" dur="1s" repeatCount="2"/>
    </par>"#).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 1000),
        (1000, 1250),
        (1250, 1750),
        (1750, 2000),
        (2000, 2500),
        (2500, 3000),
        (3000, 4000),
        (4000, 4500),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "{now}");
    }
    assert_eq!(settle(&mut a, &d, 4500), Step::Done(4500));
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .filter(|(u, _)| u.ends_with("banner"))
            .count(),
        3
    );
}

#[test]
fn mixed_end_list_chooses_earliest_observed_or_scheduled_end() {
    let item = parse(
        r#"<par><img src="label" begin="0;3s" end="5s;clip.repeat(1)+250ms;2s"/>
        <video src="movie" id="clip" dur="1s" repeatCount="2"/></par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 1000),
        (1000, 1250),
        (1250, 2000),
        (2000, 3000),
        (3000, 5000),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next));
    }
    assert_eq!(settle(&mut a, &d, 5000), Step::Done(5000));
}

#[test]
fn lists_validate_each_entry_and_keep_sequence_starts_single() {
    for xml in [
        r#"<par><img src="a" begin="1s;;2s"/></par>"#,
        r#"<par><img src="a" end="1s;missing.begin"/></par>"#,
        r#"<img src="a" begin="1s;2s"/>"#,
        r#"<par><img src="a" id="a" begin="0;a.begin"/></par>"#,
    ] {
        assert!(parse(xml).is_err(), "{xml}");
    }
    let item = parse(r#"<img src="a" begin="1s" end="3s;0.5s;2s"/>"#).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 1000), Step::Wake(2000));
}

#[test]
fn access_keys_wake_idle_group_and_restart_after_a_gap() {
    use timing::Input;
    let item=parse(r#"<par dur="10s"><img src="special" begin="accesskey(é) + 250ms;accesskey(1)" dur="1s"/></par>"#).unwrap();
    let d = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut active, &d, 0), Step::Wake(10000));
    active.input(Input::Key('x'), 100);
    assert_eq!(settle(&mut active, &d, 100), Step::Wake(10000));
    active.input(Input::Key('é'), 500);
    assert_eq!(settle(&mut active, &d, 500), Step::Wake(750));
    assert_eq!(settle(&mut active, &d, 750), Step::Wake(1750));
    assert_eq!(settle(&mut active, &d, 1750), Step::Wake(10000));
    active.input(Input::Key('1'), 3000);
    assert_eq!(settle(&mut active, &d, 3000), Step::Wake(4000));
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn activation_can_advance_a_sequence_and_trigger_a_sibling() {
    use timing::Input;
    let item=parse(r#"<par><seq><img src="button" xml:id="cta" end="activateEvent"/><video src="next" dur="3s"/></seq>
        <img src="info" begin="cta.activateEvent+100ms" dur="1s"/></par>"#).unwrap();
    let mut triggers = std::collections::HashSet::new();
    item.inputs(&mut triggers);
    assert_eq!(triggers.len(), 1);
    let trigger = *triggers.iter().next().unwrap();
    assert!(matches!(trigger, Input::Activate(_)));
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(Tick::MAX));
    a.input(trigger, 1500);
    assert_eq!(settle(&mut a, &d, 1500), Step::Wake(1600));
    assert_eq!(settle(&mut a, &d, 1600), Step::Wake(2600));
    assert_eq!(d.starts.borrow().len(), 3);
    assert_eq!(settle(&mut a, &d, 2600), Step::Wake(4500));
}

#[test]
fn input_requires_valid_targets_and_single_character_keys() {
    for value in [
        "missing.activateEvent",
        "accesskey()",
        "accesskey(ab)",
        "accesskey(x)junk",
        "accesskey(x)+",
    ] {
        assert!(
            parse(&format!(r#"<par><img src="a" begin="{value}"/></par>"#)).is_err(),
            "{value}"
        );
    }
}

#[test]
fn literal_separator_access_key_and_ambiguous_id_validation() {
    let item = parse(r#"<par><img src="a" begin="accesskey(;) ; accesskey( )"/></par>"#).unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    assert_eq!(
        inputs,
        std::collections::HashSet::from([timing::Input::Key(';'), timing::Input::Key(' ')])
    );
    assert!(parse(r#"<seq><img src="one" id="a"/><img src="two" id="a"/></seq><par><img src="third" begin="a.activateEvent"/></par>"#).is_err());
}

#[test]
fn exclusive_peers_stop_and_missing_begin_waits_for_a_trigger() {
    let item = parse(
        r#"<excl><img src="unused" dur="20s"/><video src="a" begin="0" dur="10s"/>
       <img src="b" begin="2s" dur="1s"/></excl>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(2000));
    assert_eq!(settle(&mut a, &d, 2000), Step::Wake(3000));
    assert_eq!(settle(&mut a, &d, 3000), Step::Done(3000));
    assert_eq!(d.starts.borrow().len(), 2);
    assert_eq!(Rc::strong_count(&d.eof), 1);
}

#[test]
fn paused_source_moves_unfired_offsets_and_preserves_fired_ones() {
    let item = parse(
        r#"<par dur="10s">
        <excl><priorityClass peers="pause">
            <video id="movie" begin="0" src="movie" dur="4s"/>
            <video begin="2s" src="alert" dur="3s"/>
        </priorityClass></excl>
        <img src="first" begin="movie.end-3s" dur="100ms"/>
        <img src="second" begin="movie.end-2.5s" dur="100ms"/>
        <img src="during" begin="movie.end-2s" dur="100ms"/>
        <img src="after" begin="movie.end-500ms" dur="100ms"/>
        <img src="duplicate" begin="movie.end-500ms" dur="100ms"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (at, next) in [
        (0, 1000),
        (1000, 1100),
        (1100, 1500),
        (1500, 1600),
        (1600, 2000),
        (2000, 5000),
        (5000, 5100),
        (5100, 6500),
        (6500, 6600),
        (6600, 7000),
    ] {
        assert_eq!(settle(&mut a, &d, at), Step::Wake(next), "{at}");
    }
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .map(|(url, _)| url.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        [
            "movie",
            "first",
            "second",
            "alert",
            "during",
            "after",
            "duplicate"
        ]
    );
}

#[test]
fn paused_duration_waits_for_unknown_resume_but_parent_deadline_does_not() {
    for (attrs, expected) in [(r#"dur="4s""#, 6000), (r#"end="4s""#, 3000)] {
        let item = parse(&format!(
            r#"<par dur="9s"><excl><priorityClass peers="pause">
            <video id="movie" src="movie" begin="0" {attrs}/>
            <video src="alert" begin="2s" end="accesskey(x)"/>
        </priorityClass></excl>
        <img src="caption" begin="movie.end-1s" dur="100ms"/></par>"#
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        assert_eq!(settle(&mut a, &d, 0), Step::Wake(2000));
        let next = settle(&mut a, &d, 2000);
        if expected == 3000 {
            assert_eq!(next, Step::Wake(3000));
            assert_eq!(settle(&mut a, &d, 3000), Step::Wake(3100));
            settle(&mut a, &d, 3100);
            settle(&mut a, &d, 4000);
        } else {
            assert_eq!(next, Step::Wake(9000));
            assert_eq!(settle(&mut a, &d, 3000), Step::Wake(9000));
            assert_eq!(d.starts.borrow().len(), 2);
        }
        a.input(timing::Input::Key('x'), 5000);
        let next = settle(&mut a, &d, 5000);
        if expected == 6000 {
            assert_eq!(next, Step::Wake(6000));
            settle(&mut a, &d, expected);
        }
        assert_eq!(d.starts.borrow().len(), 3);
        assert!(d.starts.borrow().last().unwrap().0.ends_with("caption"));
    }
}

#[test]
fn two_successive_interruptions_move_link_and_end_offsets_together() {
    let item=parse(r##"<par dur="9s"><excl><priorityClass peers="pause">
        <video id="movie" src="movie" begin="0" dur="4s"/>
        <video src="alert" begin="1s" dur="2s"/>
        <video src="urgent" begin="2s" dur="1s"/>
    </priorityClass></excl>
    <brush dur="9s"><area begin="movie.end-1s" href="#caption" dur="100ms" actuate="onLoad"/></brush>
    <img id="caption" src="caption" begin="indefinite" dur="200ms"/>
    <img src="background" end="movie.end-500ms"/></par>"##).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (at, next) in [
        (0, 1000),
        (1000, 2000),
        (2000, 3000),
        (3000, 4000),
        (4000, 6000),
        (6000, 6200),
        (6200, 6500),
        (6500, 7000),
    ] {
        assert_eq!(settle(&mut a, &d, at), Step::Wake(next), "{at}");
    }
    assert_eq!(d.starts.borrow().len(), 5);
    assert!(d.starts.borrow().last().unwrap().0.ends_with("caption"));
}

#[test]
fn exclusive_sibling_negative_end_interrupts_before_completion() {
    let item = parse(
        r#"<excl>
        <video id="movie" src="movie" begin="0" dur="3s"/>
        <img src="alert" begin="movie.end-500ms" dur="1s"/>
    </excl>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(2500));
    assert_eq!(settle(&mut a, &d, 2500), Step::Wake(3500));
    assert_eq!(settle(&mut a, &d, 3500), Step::Done(3500));
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn exclusive_pause_resumes_decoder_and_preserves_nested_sequence_clock() {
    for (attr, mode) in [
        ("", Pause::Show),
        ("pauseDisplay=\"hide\"", Pause::Hide),
        ("pauseDisplay=\"disable\"", Pause::Disable),
    ] {
        let item=parse(&format!(r#"<excl><priorityClass><img src="alert" begin="1s" dur="2s"/></priorityClass>
            <priorityClass {attr}><seq begin="0"><video src="a" dur="4s"/><video src="b" dur="1s"/></seq></priorityClass></excl>"#)).unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        for (now, next) in [(0, 1000), (1000, 3000), (3000, 6000), (6000, 7000)] {
            assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "{now}");
        }
        assert_eq!(settle(&mut a, &d, 7000), Step::Done(7000));
        assert_eq!(*d.pauses.borrow(), [Some(mode), None]);
        assert_eq!(d.starts.borrow().len(), 3);
        assert_eq!(d.starts.borrow()[2], ("file:///demo/b".into(), 0));
    }
}

#[test]
fn exclusive_deferred_queue_orders_by_priority_then_arrival_and_deduplicates() {
    let item=parse(r#"<excl><priorityClass><video begin="0" src="intro" dur="5s"/></priorityClass>
        <priorityClass peers="never"><img begin="2s;4s" src="b" dur="1s"/><img begin="3s" src="a" dur="1s"/></priorityClass>
        <priorityClass><img begin="1s" src="last" dur="1s"/></priorityClass></excl>"#).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for t in 0..=7 {
        settle(&mut a, &d, t * 1000);
    }
    assert_eq!(settle(&mut a, &d, 8000), Step::Done(8000));
    let starts = d.starts.borrow();
    assert_eq!(
        starts
            .iter()
            .map(|(s, _)| s.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        ["intro", "a", "b", "last"]
    );
    assert!(starts.iter().all(|(_, seek)| *seek == 0));
}

#[test]
fn exclusive_paused_item_expires_against_parent_even_while_hidden() {
    let item = parse(
        r#"<excl><priorityClass peers="pause" pauseDisplay="hide">
        <img begin="0s" end="3s" src="first"/><img begin="1s" dur="4s" src="second"/>
    </priorityClass></excl>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [(0, 1000), (1000, 3000), (3000, 5000)] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next));
    }
    assert_eq!(settle(&mut a, &d, 5000), Step::Done(5000));
    assert_eq!(*d.pauses.borrow(), [Some(Pause::Hide)]);
}

#[test]
fn exclusive_input_interrupt_and_lower_never_preserve_only_selected_items() {
    let item=parse(r#"<excl dur="10s"><priorityClass lower="never"><img begin="accesskey(a)" dur="3s" src="alert"/></priorityClass>
      <priorityClass higher="stop"><video src="base" begin="0" dur="6s"/><video src="blocked" begin="2s" dur="1s"/></priorityClass></excl>"#).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    a.input(timing::Input::Key('a'), 1000);
    for now in [1000, 2000, 4000, 6000] {
        settle(&mut a, &d, now);
    }
    assert_eq!(d.starts.borrow().len(), 2);
    assert!(d.pauses.borrow().is_empty());
    assert_eq!(settle(&mut a, &d, 10000), Step::Done(10000));
}

#[test]
fn exclusive_validation_rejects_mixed_content_and_illegal_policies() {
    for body in [
        r#"<priorityClass/><img src="a"/>"#,
        r#"<priorityClass higher="never"/>"#,
        r#"<priorityClass lower="pause"/>"#,
        r#"<priorityClass peers="start"/>"#,
        r#"<priorityClass pauseDisplay="none"/>"#,
    ] {
        assert!(parse(&format!("<excl>{body}</excl>")).is_err());
    }
}

#[test]
fn exclusive_deferred_request_expires_before_resume_and_does_not_displace_successor() {
    let item=parse(r#"<excl><priorityClass><video begin="0" dur="5s" src="program"/></priorityClass>
        <priorityClass><img begin="1s" end="3s" src="expired"/><img begin="5s" dur="1s" src="next"/></priorityClass></excl>"#).unwrap();
    for times in [&[0, 1000, 3000, 5000][..], &[0, 5100][..]] {
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        for &t in times {
            settle(&mut a, &d, t);
        }
        assert_eq!(d.starts.borrow().len(), 2);
        assert!(d.starts.borrow()[1].0.ends_with("next"));
        assert_eq!(settle(&mut a, &d, 6000), Step::Done(6000));
    }
}

#[test]
fn exclusive_paused_end_event_removes_waiting_item() {
    let item = parse(
        r#"<excl><priorityClass peers="pause">
        <img src="base" begin="0" end="ad.beginEvent+1s"/>
        <video id="ad" src="ad" begin="1s" dur="3s"/>
    </priorityClass></excl>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(1000));
    assert_eq!(settle(&mut a, &d, 1000), Step::Wake(2000));
    assert_eq!(settle(&mut a, &d, 2000), Step::Wake(4000));
    assert_eq!(settle(&mut a, &d, 4000), Step::Done(4000));
    assert_eq!(*d.pauses.borrow(), [Some(Pause::Show)]);
}

#[test]
fn brush_repeats_then_starts_sibling_without_a_resource() {
    let item=parse(r#"<par><brush id="panel" color="rgb(100%,0%,20%)" dur="1s" repeatCount="2"/><brush begin="panel.end" color="blue" dur="1s"/></par>"#).unwrap();
    assert!(item.first_resource().is_none());
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    for time in [0, 1000, 2000] {
        assert_eq!(
            active.step(time, &decoder).unwrap(),
            Step::Wake(time + 1000)
        );
        assert_eq!(Rc::strong_count(&decoder.eof), 2);
    }
    assert_eq!(active.step(3000, &decoder).unwrap(), Step::Done(3000));
    assert!(decoder.starts.borrow().is_empty());
}

#[test]
fn implicit_brush_freezes_under_parallel_media() {
    let item = parse(r#"<par><brush color="red"/><img src="slide" dur="1s"/></par>"#).unwrap();
    let decoder = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    assert_eq!(active.step(0, &decoder).unwrap(), Step::Wake(1000));
    assert_eq!(Rc::strong_count(&decoder.eof), 3);
    assert_eq!(active.step(1000, &decoder).unwrap(), Step::Done(1000));
}

#[test]
fn brush_colors_and_validation() {
    use eframe::egui::Color32;
    for (value, expected) in [
        ("rgb(300, -10, 0)", Color32::RED),
        ("RGB(0%, 50%, 100%)", Color32::from_rgb(0, 128, 255)),
        ("#0F0", Color32::GREEN),
        ("transparent", Color32::TRANSPARENT),
    ] {
        let body = parse(&format!(r#"<brush color="{value}"/>"#)).unwrap();
        let playlist::Kind::Seq(v) = body.kind else {
            panic!()
        };
        let playlist::Kind::Inline {
            content: playlist::Inline::Brush(c),
            ..
        } = v[0].kind
        else {
            panic!()
        };
        assert_eq!(c, expected);
    }
    for bad in [
        r#"<brush color="inherit"/>"#,
        r#"<brush color="rgb(0,20%,0)"/>"#,
        r#"<brush src="bad"/>"#,
        r#"<brush mediaOpacity="NaN"/>"#,
        r#"<brush mediaOpacity="101%"/>"#,
        r#"<brush><img src="x"/></brush>"#,
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn pan_zoom_uses_region_defaults_and_per_item_overrides() {
    use eframe::egui::{Rect, pos2, vec2};
    let xml = r#"<smil><head><layout><root-layout width="800" height="400"/>
    <region id="wall" panZoom="0,0,50%,100%" mediaAlign="midRight"/></layout></head>
    <body><img src="a" region="wall"/><video src="b" region="wall" panZoom="0,0,100%,100%">
    <animate attributeName="panZoom" dur="1s" to="50%,0,50%,100%"/></video></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let playlist::Kind::Seq(items) = root.kind else {
        panic!()
    };
    let draw = |i: usize, ms| {
        let item = &items[i];
        let playlist::Kind::Media {
            region, effects, ..
        } = item.kind
        else {
            panic!()
        };
        let visual = transition::Visual {
            paused: None,
            node: item.node,
            region,
            effects,
            started: std::time::Instant::now(),
            offset: 0,
            duration: 1000,
            natural_end: false,
            active_duration: Tick::MAX,
            natural_active_end: false,
            minimum_duration: 0,
            link_offset: 0,
            simple_start: 0,
            simple_offset: 0,
            frozen_time: Some(ms),
        };
        scene.project(
            visual,
            Rect::from_min_size(pos2(0., 0.), vec2(800., 400.)),
            vec2(400., 200.),
        )
    };
    assert_eq!(draw(0, 0).bounds.min, pos2(400., 0.));
    assert_eq!(draw(0, 0).uv.max, pos2(0.5, 1.));
    assert_eq!(draw(1, 0).bounds.min, pos2(0., 0.));
    assert_eq!(draw(1, 500).bounds.min, pos2(200., 0.));
    assert_eq!(draw(1, 500).uv.min, pos2(0.25, 0.));
    assert_eq!(draw(1, 1000).bounds.min, pos2(0., 0.));
}

#[test]
fn nested_animation_targets_are_validated_in_context() {
    parse(r#"<par><video src="v"><set attributeName="panZoom" to="0,0,50%,50%"/><animate attributeName="mediaOpacity" from="0" to="100%" dur="1s"/></video><smilText>Text<set attributeName="mediaOpacity" to="25%"/></smilText></par>"#).unwrap();
    for body in [
        r#"<img src="a"><animateColor attributeName="mediaOpacity" to="1" dur="1s"/></img>"#,
        r#"<brush><animate attributeName="color" dur="1s" to="unknown"/></brush>"#,
        r#"<brush><set attributeName="color" from="blue" to="red"/></brush>"#,
        r#"<brush><animate attributeName="mediaOpacity" to="150%" dur="1s"/></brush>"#,
        r#"<brush><animate attributeName="mediaOpacity" to="0" dur="1s" calcMode="spline" keySplines="0 1 2 3"/></brush>"#,
        r#"<brush><set attributeName="mediaOpacity" to="1" begin="2s" end="1s"/></brush>"#,
    ] {
        assert!(parse(body).is_err(), "{body}");
    }
}

#[test]
fn nested_sound_levels_accumulate_once_including_media_subregions() {
    let xml = r#"<smil><head><layout><region soundLevel="50%"><region id="music" soundLevel="-6dB"/></region></layout></head>
    <body><audio src="music" region="music"/><video src="spot" region="music" width="50%" soundLevel="200%"/></body></smil>"#;
    let root = playlist::parse(xml, &Url::parse("file:///audio.smil").unwrap(), epoch()).unwrap();
    let playlist::Kind::Seq(items) = root.kind else {
        panic!()
    };
    for (item, expected) in items.iter().zip([0.2505936, 0.5011872]) {
        let playlist::Kind::Media {
            sound: Some(level), ..
        } = &item.kind
        else {
            panic!()
        };
        assert!((level.gain(0) - expected).abs() < 0.000001);
    }
}

#[test]
fn sound_envelopes_use_their_declared_units() {
    for (values, expected) in [
        ("0%;100%", 0.5),
        ("-20dB;+0dB", 0.31622777),
        ("0%;0%", 0.),
        ("100%;5000%", 10.),
    ] {
        let root=parse(&format!(r#"<video src="v"><animate attributeName="soundLevel" values="{values}" dur="2s"/></video>"#)).unwrap();
        let playlist::Kind::Seq(items) = root.kind else {
            panic!()
        };
        let playlist::Kind::Media {
            sound: Some(level), ..
        } = &items[0].kind
        else {
            panic!()
        };
        assert!((level.gain(1000) - expected).abs() < 0.000001);
        assert_eq!(level.gain(2000), 1.);
    }
}

#[test]
fn sound_validation_rejects_invalid_units_and_unrelated_audio_children() {
    for level in ["-1%", "100", "NaNdB", "inf%", "1e4%", "1 dB", "%"] {
        assert!(parse(&format!(r#"<audio src="a" soundLevel="{level}"/>"#)).is_err());
    }
    assert!(
        parse(r#"<audio src="a"><animate attributeName="mediaOpacity" dur="1s" to="0"/></audio>"#)
            .is_err()
    );
    assert!(parse(r#"<img src="a" soundLevel="100%"/>"#).is_err());
}

#[test]
fn region_sound_alignment_is_inherited_and_overridden_by_media() {
    let xml = r#"<smil><head><layout><region id="r" soundAlign="right"/></layout></head>
    <body><audio src="a" region="r"/><video src="b" region="r" width="50%" soundAlign="left"/>
    <audio src="c" region="r" soundAlign="both"/>
    <audio src="d" region="r"><animate attributeName="soundAlign" values="both;left;right" calcMode="discrete" dur="3s"/></audio>
    </body></smil>"#;
    let root = playlist::parse(xml, &Url::parse("file:///audio.smil").unwrap(), epoch()).unwrap();
    let playlist::Kind::Seq(items) = root.kind else {
        panic!()
    };
    let sound = |i: usize| {
        let playlist::Kind::Media { sound, .. } = &items[i].kind else {
            panic!()
        };
        sound.as_ref()
    };
    assert_eq!(sound(0).unwrap().position(0), 1.);
    assert_eq!(sound(1).unwrap().position(0), -1.);
    assert!(sound(2).is_none());
    let track = sound(3).unwrap();
    assert_eq!(track.position(0), 0.);
    assert_eq!(track.position(1000), -1.);
    assert_eq!(track.position(2000), 1.);
    assert_eq!(track.position(3000), 1.);
}

#[test]
fn sound_alignment_rejects_unknown_channels_and_interpolation() {
    for body in [
        r#"<audio src="v" soundAlign="center"/>"#,
        r#"<img src="v" soundAlign="left"/>"#,
        r#"<video src="v"><set attributeName="soundAlign" to="surround"/></video>"#,
        r#"<audio src="v"><animate attributeName="soundAlign" dur="1s" from="left" to="right"/></audio>"#,
    ] {
        assert!(parse(body).is_err(), "{body}");
    }
}

#[test]
fn media_clip_aliases_and_precedence_are_applied_before_timing() {
    let root = parse(
        r#"<video src="one" clip-begin="smpte-25=0:00:00:12" clip-end="1s"/>
        <audio src="two" clip-begin="bogus" clipBegin="npt=1.1s" clip-end="0s" clipEnd="2s"/>"#,
    )
    .unwrap();
    let playlist::Kind::Seq(items) = root.kind else {
        panic!()
    };
    for (item, (start, end)) in items
        .iter()
        .zip([(480_000_000, 1_000_000_000), (1_100_000_000, 2_000_000_000)])
    {
        let playlist::Kind::Media { clip, .. } = item.kind else {
            panic!()
        };
        assert_eq!((clip.start_ns, clip.end_ns), (start, Some(end)));
    }
    assert!(parse(r#"<img src="i" clip-begin="0"/>"#).is_err());
    assert!(parse(r#"<video src="v" clipBegin="smpte=0:00:01:00" clip-end="1s"/>"#).is_err());
}

#[test]
fn expired_frame_clip_advances_sequence_at_source_boundary() {
    let root=parse(r#"<video src="one" clipBegin="smpte-25=0:00:00:05" clipEnd="smpte-25=0:00:00:15"/><video src="two" dur="1s"/>"#).unwrap();
    let decoder = Fake::default();
    let mut active = Active::new(&root, 0, Tick::MAX);
    assert_eq!(active.step(600, &decoder).unwrap(), Step::Wake(1400));
    assert_eq!(
        *decoder.starts.borrow(),
        vec![("file:///demo/two".to_string(), 200)]
    );
}

#[test]
fn nested_xml_bases_follow_selected_wrappers_without_leaking_to_siblings() {
    let base = Url::parse("https://example.org/show/latest/main.smil").unwrap();
    let xml = r#"<smil xml:base="../assets/"><body xml:base="daily/">
        <prefetch xml:base="clips/" src="ad.webm"/>
        <switch xml:base="clips/">
          <ref systemScreenDepth="48" xml:base="file:///private/" src="no"/>
          <ref src="ad.webm"/>
        </switch>
        <seq xml:base="//cdn.example.org/menu/"><ref xml:base="fr/" src="café board.PNG?rev=2"/></seq>
        <audio xml:base="" src="music.wav"/>
        <excl xml:base="alerts/"><priorityClass xml:base="day/"><ref begin="0" src="alarm.wav"/></priorityClass></excl>
    </body></smil>"#;
    let item = playlist::parse(xml, &base, epoch()).unwrap();
    let playlist::Kind::Seq(v) = item.kind else {
        panic!()
    };
    assert_eq!(v[0].first_resource(), v[1].first_resource());
    assert_eq!(
        v[0].first_resource().unwrap().as_str(),
        "https://example.org/show/assets/daily/clips/ad.webm"
    );
    assert_eq!(
        v[2].first_resource().unwrap().as_str(),
        "https://cdn.example.org/menu/fr/caf%C3%A9%20board.PNG?rev=2"
    );
    assert_eq!(
        v[3].first_resource().unwrap().as_str(),
        "https://example.org/show/assets/daily/music.wav"
    );
    let playlist::Kind::Exclusive(children, _) = &v[4].kind else {
        panic!()
    };
    assert_eq!(
        children[0].first_resource().unwrap().path(),
        "/show/assets/daily/alerts/day/alarm.wav"
    );
}

#[test]
fn network_documents_cannot_rebase_to_files_or_unsupported_schemes() {
    let base = Url::parse("https://example.org/show/main.smil").unwrap();
    for prefix in [
        "file:///tmp/",
        "data:,test",
        "ftp://example.org/",
        "http://[",
    ] {
        for tag in ["ref", "prefetch", "img"] {
            let xml = format!(
                r#"<smil><body><seq xml:base="{prefix}"><{tag} src="ad.png"/></seq></body></smil>"#
            );
            assert!(playlist::parse(&xml, &base, epoch()).is_err());
        }
    }
    let local = parse(r#"<seq xml:base="../assets/"><ref src="ad.png"/></seq>"#).unwrap();
    assert_eq!(
        local.first_resource().unwrap().as_str(),
        "file:///assets/ad.png"
    );
}

#[test]
fn ref_dispatch_uses_mime_hints_then_suffix_and_supports_media_features() {
    use playlist::MediaType::*;
    let item = parse(
        r#"<ref src="one" type="IMAGE/png; version=1" panZoom="0,0,25%,25%" dur="2s"/>
        <ref src="two" type="audio/wav" soundAlign="left"/>
        <ref src="three.PNG" type="video/webm" clipBegin="1s"/>
        <ref src="four.JPEG?x=1"/><ref src="five.wav"/><ref src="six.webm"/>"#,
    )
    .unwrap();
    let playlist::Kind::Seq(v) = item.kind else {
        panic!()
    };
    let types = v
        .iter()
        .map(|i| match i.kind {
            playlist::Kind::Media { media_type, .. } => media_type,
            _ => panic!(),
        })
        .collect::<Vec<_>>();
    assert_eq!(types, [Image, Audio, Video, Image, Audio, Video]);
    assert!(parse(r#"<ref src="x.png" clipBegin="2s"/>"#).is_err());
    assert!(parse(r#"<ref src="x" type="invalid"/>"#).is_err());
}

#[test]
fn absent_source_participates_in_timing_without_fetching() {
    let root=parse(r#"<ref/><video dur="1s"/><par><ref id="gap" dur="2s"/><ref src="next.webm" begin="gap.end" dur="3s"/></par>"#).unwrap();
    let decoder = Fake::default();
    let mut active = Active::new(&root, 0, Tick::MAX);
    assert_eq!(active.step(0, &decoder).unwrap(), Step::Wake(1000));
    assert_eq!(active.step(1000, &decoder).unwrap(), Step::Wake(3000));
    assert!(decoder.starts.borrow().is_empty());
    assert_eq!(active.step(3000, &decoder).unwrap(), Step::Wake(6000));
    assert_eq!(decoder.starts.borrow().len(), 1);
    assert_eq!(root.first_resource().unwrap().path(), "/demo/next.webm");
    assert!(parse(r#"<ref src=""/>"#).is_err());
}

#[test]
fn wallclock_fields_and_fractional_deadlines() {
    for value in [
        "2025-3-02",
        "2025-02-29",
        "13:0",
        "1:00",
        "13:00:60",
        "13:00:00.",
        "24:00",
        "13:00+24:00",
        "2025-03-02T 13:00",
    ] {
        assert!(
            Time::parse(&format!("wallclock({value})"), epoch()).is_err(),
            "{value}"
        );
    }
    for (value, tick) in [
        ("13:00:00.0001", 1),
        ("13:00:00.001", 1),
        ("12:59:59.9988", -1),
    ] {
        assert_eq!(
            Time::parse(&format!("wallclock( 2025-03-02T{value}Z )"), epoch())
                .unwrap()
                .resolve(800),
            tick
        );
    }
    let today = epoch().with_timezone(&chrono::Local).date_naive();
    for (value, full) in [
        ("00:15+09:00", format!("{today}T00:15+09:00")),
        ("00:00", today.to_string()),
    ] {
        let resolve = |s: &str| {
            Time::parse(&format!("wallclock({s})"), epoch())
                .unwrap()
                .resolve(0)
        };
        assert_eq!(resolve(value), resolve(&full));
    }
}

#[test]
fn wallclock_hotspots_fire_in_the_correct_media_iteration() {
    let item=parse(r##"<par dur="4s"><brush begin="250ms" dur="1s" repeatCount="3">
        <area id="slot" begin="wallclock(2025-03-02T07:00:01.5001-06:00)" end="wallclock(2025-03-02T13:00:01.75Z)" href="#one" actuate="onLoad"/>
        <anchor begin="slot.end+100ms" href="#two" dur="50ms" actuate="onLoad"/>
    </brush><img id="one" begin="indefinite" dur="50ms" src="one"/>
    <img id="two" begin="indefinite" dur="50ms" src="two"/></par>"##).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (now, next) in [
        (0, 250),
        (250, 1250),
        (1250, 1501),
        (1501, 1551),
        (1551, 1750),
        (1750, 1850),
        (1850, 1900),
        (1900, 2250),
        (2250, 3250),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "{now}");
    }
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/one".into(), 0),
            ("file:///demo/two".into(), 0)
        ]
    );
}

#[test]
fn sequence_wallclock_link_mixes_absolute_and_relative_begins_without_drift() {
    let item=parse(r##"<par dur="6s"><seq dur="3s" repeatCount="2">
      <brush dur="500ms"/><a href="#offer" actuate="onLoad" begin="100ms; wallclock(2025-03-02T13:00:04Z)" dur="100ms">
        <brush begin="1s" dur="1s"/>
      </a></seq><img id="offer" begin="indefinite" src="offer" dur="50ms"/></par>"##).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (now, next) in [
        (0, 500),
        (500, 600),
        (600, 650),
        (650, 1500),
        (1500, 2500),
        (2500, 3000),
        (3000, 3500),
        (3500, 3600),
        (3600, 3650),
        (3650, 4000),
        (4000, 4050),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "{now}");
    }
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn manual_wallclock_link_uses_document_date_across_midnight() {
    use chrono::{Local, TimeZone};
    let epoch = Local
        .with_ymd_and_hms(2025, 3, 2, 23, 59, 58)
        .single()
        .unwrap()
        .to_utc();
    let xml = r##"<smil><body><par dur="5s"><brush begin="500ms" dur="4s">
        <area begin="accesskey(k);wallclock(23:59:59)" end="wallclock(2025-03-03)" href="#offer"/>
    </brush><img id="offer" begin="indefinite" src="offer" dur="50ms"/></par></body></smil>"##;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    settle(&mut a, &d, 0);
    assert_eq!(settle(&mut a, &d, 500), Step::Wake(1000));
    a.input(timing::Input::Key('k'), 750);
    settle(&mut a, &d, 750);
    let span = d.event_span.get().unwrap();
    assert_eq!((span.origin, span.begin, span.end), (500, 250, 1500));
    settle(&mut a, &d, 1000);
    let span = d.event_span.get().unwrap();
    assert_eq!((span.origin, span.begin, span.end), (500, 500, 1500));
    a.input(timing::Input::Key('k'), 2500);
    settle(&mut a, &d, 2500);
    assert_eq!(d.event_span.get(), Some(span));
}

#[test]
fn paused_parallel_wallclock_media_expire_seek_and_preserve_coincident_relative_start() {
    let item = parse(
        r#"<excl><priorityClass peers="pause">
      <par begin="0" dur="8s">
        <video src="expired" begin="wallclock(2025-03-02T13:00:01Z)" dur="1s"/>
        <video src="current" begin="wallclock(2025-03-02T13:00:03Z)" dur="1500ms" clipBegin="2s"/>
        <img src="later" begin="wallclock(2025-03-02T13:00:04Z);4s" dur="100ms"/>
      </par>
      <brush begin="500ms" dur="3s"/>
    </priorityClass></excl>"#,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (at, next) in [
        (0, 500),
        (500, 3500),
        (3500, 4000),
        (4000, 4100),
        (4100, 4500),
        (4500, 7000),
        (7000, 7100),
        (7100, 11000),
    ] {
        assert_eq!(settle(&mut a, &d, at), Step::Wake(next), "{at}");
    }
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/current".into(), 2500),
            ("file:///demo/later".into(), 0),
            ("file:///demo/later".into(), 0)
        ]
    );
}

#[test]
fn paused_sequential_and_parallel_ends_use_document_time() {
    for tag in ["seq", "par"] {
        let item = parse(&format!(
            r#"<excl><priorityClass peers="pause">
            <{tag} begin="0"><video src="movie" end="wallclock(2025-03-02T13:00:04Z)"/></{tag}>
            <brush begin="500ms" dur="3s"/>
        </priorityClass></excl>"#
        ))
        .unwrap();
        let mut a = Active::new(&item, 0, Tick::MAX);
        let d = Fake::default();
        settle(&mut a, &d, 0);
        settle(&mut a, &d, 500);
        assert_eq!(settle(&mut a, &d, 3500), Step::Wake(4000), "{tag}");
        assert_eq!(settle(&mut a, &d, 4000), Step::Done(4000), "{tag}");
        assert_eq!(d.starts.borrow().len(), 1);
    }
}

#[test]
fn paused_sibling_predictions_follow_the_calendar_after_resume() {
    let item = parse(
        r#"<excl><priorityClass peers="pause">
        <par begin="0" dur="8s">
            <video id="ad" src="ad" begin="wallclock(2025-03-02T13:00:05Z)" dur="1s"/>
            <img src="before" begin="ad.begin-500ms;4500ms" dur="100ms"/>
            <img src="after" begin="ad.end+200ms" dur="100ms"/>
        </par><brush begin="500ms" dur="3s"/>
    </priorityClass></excl>"#,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (at, next) in [
        (0, 500),
        (500, 3500),
        (3500, 4500),
        (4500, 4600),
        (4600, 5000),
        (5000, 6000),
        (6000, 6200),
        (6200, 6300),
        (6300, 7500),
        (7500, 7600),
        (7600, 11000),
    ] {
        assert_eq!(settle(&mut a, &d, at), Step::Wake(next), "{at}");
    }
    assert_eq!(d.starts.borrow().len(), 4);
}

#[test]
fn nested_exclusive_drops_video_that_expired_during_alert() {
    let item = parse(
        r#"<excl><priorityClass peers="pause">
        <excl begin="0" dur="6s">
            <video begin="0" end="wallclock(2025-03-02T13:00:02Z)" src="inside"/>
            <img begin="wallclock(2025-03-02T13:00:04Z)" src="next" dur="500ms"/>
        </excl>
        <brush begin="500ms" dur="3s"/>
    </priorityClass></excl>"#,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    settle(&mut a, &d, 0);
    assert_eq!(Rc::strong_count(&d.eof), 2);
    settle(&mut a, &d, 500);
    assert_eq!(settle(&mut a, &d, 3500), Step::Wake(4000));
    assert_eq!(Rc::strong_count(&d.eof), 1);
}

#[test]
fn suspended_container_retains_wallclock_cues_beyond_its_original_end() {
    let item=parse(r#"<excl><priorityClass peers="pause">
        <par begin="0" dur="2s"><img src="inside" begin="wallclock(2025-03-02T13:00:04Z)" dur="500ms"/></par>
        <brush begin="500ms" dur="3s"/>
    </priorityClass></excl>"#).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (at, next) in [
        (0, 500),
        (500, 3500),
        (3500, 4000),
        (4000, 4500),
        (4500, 5000),
    ] {
        assert_eq!(settle(&mut a, &d, at), Step::Wake(next), "{at}");
    }
    assert_eq!(*d.starts.borrow(), [("file:///demo/inside".into(), 0)]);
}

#[test]
fn nested_daily_schedule_rejoins_current_window_after_alert() {
    use chrono::{Local, TimeZone};
    let epoch = Local
        .with_ymd_and_hms(2026, 12, 10, 12, 0, 0)
        .single()
        .unwrap()
        .to_utc();
    let xml = r#"<smil><body><excl><priorityClass peers="pause">
        <excl begin="0" dur="10s">
            <priorityClass><seq begin="wallclock(R/2026-01-01T12:00:02/P1D)" end="wallclock(R/2026-01-01T12:00:06/P1D)" repeatCount="indefinite">
                <video src="menu" dur="4s"/>
            </seq></priorityClass>
            <priorityClass><seq repeatCount="indefinite"><video src="ad" dur="8s"/></seq></priorityClass>
        </excl>
        <brush begin="500ms" dur="3s"/>
    </priorityClass></excl></body></smil>"#;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (at, next) in [(0, 500), (500, 3500), (3500, 6000), (6000, 13000)] {
        assert_eq!(settle(&mut a, &d, at), Step::Wake(next), "{at}");
    }
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///ad".into(), 0),
            ("file:///menu".into(), 1500),
            ("file:///ad".into(), 0)
        ]
    );
}

#[test]
fn paused_hotspots_skip_expired_offers_and_keep_future_wallclock_deadlines() {
    let item = parse(
        r##"<par dur="8s"><excl><priorityClass peers="pause">
        <brush begin="0" dur="4s">
          <area href="#offer" begin="wallclock(2025-03-02T13:00:01Z)" dur="2s" actuate="onLoad"/>
          <area href="#later" begin="wallclock(2025-03-02T13:00:04Z)" dur="100ms" actuate="onLoad"/>
          <area href="#later" begin="100ms" end="wallclock(2025-03-02T13:00:02Z)"/>
        </brush>
        <brush begin="500ms" dur="3s"/>
    </priorityClass></excl>
    <img id="offer" src="expired" begin="indefinite" dur="100ms"/>
    <img id="later" src="later" begin="indefinite" dur="100ms"/></par>"##,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (at, next) in [(0, 100), (100, 500), (500, 3500), (3500, 4000)] {
        assert_eq!(settle(&mut a, &d, at), Step::Wake(next), "{at}");
    }
    assert!(d.event_span.get().unwrap().end <= 500);
    assert!(d.starts.borrow().is_empty());
    assert_eq!(settle(&mut a, &d, 4000), Step::Wake(4100));
    assert_eq!(settle(&mut a, &d, 4100), Step::Wake(7000));
    assert_eq!(*d.starts.borrow(), [("file:///demo/later".into(), 0)]);
}

#[test]
fn invalid_wallclock_link_times_are_rejected_on_load() {
    for value in [
        "wallclock(24:00)",
        "wallclock(2025-02-29)",
        "wallclock(12:00+25:00)",
        "wallclock()",
    ] {
        assert!(
            parse(&format!(
                r#"<brush dur="1s"><area begin="{value}"/></brush>"#
            ))
            .is_err(),
            "{value}"
        );
    }
}

#[test]
fn overnight_window_joins_yesterday_and_releases_at_local_end() {
    use chrono::{Local, TimeDelta, TimeZone};
    let xml = r#"<smil><body><excl><priorityClass>
        <seq begin="wallclock(R/2026-12-31T23:00/P1D)" end="wallclock(R/2027-01-01T01:00/P1D)" repeatCount="indefinite"><video src="night"/></seq></priorityClass>
        <priorityClass><seq repeatCount="indefinite"><video src="day"/></seq></priorityClass></excl></body></smil>"#;
    let base = Url::parse("https://example.org/show").unwrap();
    for (year, month, day, name, next) in [
        (2026, 12, 31, "day", 81000000),
        (2027, 1, 1, "night", 1800000),
        (2027, 1, 2, "night", 1800000),
    ] {
        let epoch = Local
            .with_ymd_and_hms(year, month, day, 0, 30, 0)
            .single()
            .unwrap()
            .to_utc()
            + TimeDelta::microseconds(500);
        let item = playlist::parse(xml, &base, epoch).unwrap();
        let mut active = Active::new(&item, 0, Tick::MAX);
        let decoder = Fake::default();
        for now in [0, next - 1] {
            assert_eq!(active.step(now, &decoder).unwrap(), Step::Wake(next));
        }
        assert_eq!(
            decoder.starts.borrow()[0].0,
            base.join(name).unwrap().as_str()
        );
        assert!(matches!(active.step(next,&decoder).unwrap(),Step::Wake(t) if t > next));
        assert_eq!(decoder.starts.borrow().len(), 2);
    }
    for end in ["2026-12-31T22:00", "2027-01-01T23:01"] {
        assert!(playlist::parse(&xml.replace("2027-01-01T01:00", end), &base, epoch()).is_err());
    }
}

#[test]
fn inline_filter_holds_previous_frame_until_its_last_repeat() {
    let item=parse(r#"<img src="a" dur="1s" fill="transition"/>
        <img src="b" dur="2s"><transitionFilter type="barWipe" dur="400ms" repeatCount="2"/></img>"#).unwrap();
    let d = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    for (t, wake, count) in [
        (0, 1000, 2),
        (1000, 1800, 3),
        (1799, 1800, 3),
        (1800, 3000, 2),
    ] {
        assert_eq!(active.step(t, &d).unwrap(), Step::Wake(wake));
        assert_eq!(Rc::strong_count(&d.eof), count);
    }
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn inline_filter_validates_targets_modes_and_progress() {
    for tag in [
        "brush",
        "smilText",
        "img src='a'",
        "video src='b'",
        "ref src='a.jpg'",
    ] {
        let name = tag.split_whitespace().next().unwrap();
        parse(&format!(
            r#"<{tag} dur="3s"><transitionFilter type="irisWipe" mode="out" begin="2s"/></{name}>"#
        ))
        .unwrap();
    }
    for attr in [
        "mode='reverse'",
        "from='NaN'",
        "to='1.1'",
        "by='-0.2'",
        "values='0;2'",
        "dur='0s'",
        "targetElement='other'",
        "attributeName='color'",
    ] {
        assert!(
            parse(&format!(
                r#"<brush><transitionFilter type="fade" {attr}/></brush>"#
            ))
            .is_err(),
            "{attr}"
        );
    }
    assert!(parse(r#"<audio src="a"><transitionFilter type="fade"/></audio>"#).is_err());
}

#[test]
fn entrance_cannot_retain_an_older_layer_past_the_incoming_item() {
    let item = parse(
        r#"<img src="a" dur="1s" fill="transition"/>
        <img src="b" dur="1s"><transitionFilter type="barWipe" repeatCount="indefinite"/></img>
        <img src="c" dur="3s"/>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    active.step(0, &d).unwrap();
    active.step(1000, &d).unwrap();
    assert_eq!(Rc::strong_count(&d.eof), 3);
    assert_eq!(active.step(2000, &d).unwrap(), Step::Wake(5000));
    assert_eq!(Rc::strong_count(&d.eof), 2);
}

#[test]
fn moving_subregion_tracks_clipped_parent_at_each_scale() {
    use eframe::egui::{Color32, Rect, pos2, vec2};
    let xml = r#"<smil><head><layout><root-layout width="800" height="400"/>
    <region id="outer" left="100" width="400"><region id="slot" left="100" width="400" top="50"/></region>
    </layout></head><body><img src="logo.png" region="slot" width="120" height="80" backgroundColor="red">
    <animateMotion from="(-50,10)" to="(250,10)" dur="1s" fill="freeze"/></img></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let playlist::Kind::Seq(items) = root.kind else {
        panic!()
    };
    let item = &items[0];
    let playlist::Kind::Media {
        region, effects, ..
    } = item.kind
    else {
        panic!()
    };
    for (time, left, visible_left, right) in [
        (0, 150., 200., 270.),
        (500, 300., 300., 420.),
        (1000, 450., 450., 500.),
    ] {
        let mut visual = transition::Visual {
            paused: None,
            node: item.node,
            region,
            effects,
            started: std::time::Instant::now(),
            offset: 0,
            duration: 2000,
            natural_end: false,
            active_duration: Tick::MAX,
            natural_active_end: false,
            minimum_duration: 0,
            link_offset: 0,
            simple_start: 0,
            simple_offset: 0,
            frozen_time: Some(time),
        };
        assert_eq!(scene.move_media(&mut visual).0, Some(Color32::RED));
        let screen = Rect::from_min_size(pos2(5., 10.), vec2(1600., 800.));
        assert_eq!(
            visual.region.bounds(screen).0.min,
            pos2(5. + 2. * left, 130.)
        );
        assert_eq!(
            visual.region.clip(screen),
            Rect::from_min_max(
                pos2(5. + 2. * visible_left, 130.),
                pos2(5. + 2. * right, 290.)
            )
        );
    }
}

#[test]
fn motion_targets_and_invalid_paths() {
    parse(
        r#"<par><video src="v"><animateMotion dur="2s" path="M0 0 h200"/></video>
        <brush color="red"><animateMotion dur="2s" by="(30,10)"/></brush>
        <smilText>Menu<animateMotion dur="2s" to="(100,0)"/></smilText></par>"#,
    )
    .unwrap();
    for bad in [
        "path='M0,0 C10 20'",
        "path='L0 0'",
        "path='M0 0 Q 1 1 2 2'",
        "path='M1e22,1'",
        "values='(0,0);(1,NaN)'",
        "from='(0,0)'",
        "to='(10,20,30)'",
    ] {
        assert!(
            parse(&format!(
                "<img src='a'><animateMotion dur='1s' {bad}/></img>"
            ))
            .is_err(),
            "{bad}"
        );
    }
    assert!(parse("<audio src='a'><animateMotion dur='1s' by='(1,2)'/></audio>").is_err());
}

#[test]
fn motion_budget_is_shared_across_media() {
    let route = format!(
        "<img src='a'><animateMotion dur='1s' path='M0 0 {}'/></img>",
        "h1".repeat(8191)
    );
    parse(&route).unwrap();
    let excessive = parse(&route.repeat(9)).err().unwrap();
    assert!(format!("{excessive:#}").contains("motion point budget"));
}

#[test]
fn sound_offsets_keep_their_units_across_overlapping_envelopes() {
    let root=parse(r#"<audio src="a">
        <animate attributeName="soundLevel" from="-20dB" to="0dB" dur="2s"/>
        <animate attributeName="soundLevel" by="25%" begin="2s" dur="1s" repeatCount="2" accumulate="sum" fill="freeze"/>
        <animate attributeName="soundLevel" by="-20dB" begin="4s" dur="1s" fill="freeze"/>
    </audio>"#).unwrap();
    let playlist::Kind::Seq(items) = root.kind else {
        panic!()
    };
    let playlist::Kind::Media {
        sound: Some(level), ..
    } = &items[0].kind
    else {
        panic!()
    };
    for (t, expected) in [
        (1000, 0.31622777),
        (2500, 1.125),
        (3500, 1.375),
        (4000, 1.5),
        (5000, 0.15),
    ] {
        assert!(
            (level.gain(t) - expected).abs() < 0.00001,
            "{t} {}",
            level.gain(t)
        );
    }
}

#[test]
fn animated_layout_validates_targets_and_units() {
    let xml = |effect: &str| {
        format!(
            r#"<smil><head><layout><region id="panel"/></layout></head>
      <body><img src="logo.png" region="panel">{effect}</img></body></smil>"#
        )
    };
    let base = Url::parse("file:///show.smil").unwrap();
    for bad in [
        r#"<animateColor attributeName="width" to="100" dur="1s"/>"#,
        r#"<set attributeName="z-index" to="1.5"/>"#,
        r#"<set attributeName="top" to="NaN"/>"#,
        r#"<set attributeName="height" to="12em"/>"#,
        r#"<animate attributeName="backgroundColor" to="none" dur="1s"/>"#,
    ] {
        assert!(playlist::parse(&xml(bad), &base, epoch()).is_err(), "{bad}");
    }
}

#[test]
fn media_key_validation_and_defaults() {
    for bad in [
        "chromaKey='transparent'",
        "chromaKeyTolerance='5%'",
        "chromaKeyOpacity='1.1'",
        "mediaBackgroundOpacity='-5%'",
    ] {
        assert!(parse(&format!("<video src='v' {bad}/>")).is_err(), "{bad}");
    }
    let item =
        parse("<img src='a' chromaKey='rgb(0,255,0)'/><brush color='blue' chromaKey='blue'/>")
            .unwrap();
    let playlist::Kind::Seq(items) = item.kind else {
        panic!()
    };
    let playlist::Kind::Media { region, .. } = items[0].kind else {
        panic!()
    };
    assert_eq!(region.chroma.factor([0, 255, 0]), 0.);
    assert_eq!(region.chroma.factor([0, 254, 0]), 1.);
}

#[test]
fn sensitivity_is_a_percentage_or_keyword() {
    parse(r#"<img src="a" sensitivity="0%"/><video src="v" sensitivity="transparent"/><brush sensitivity="12.5%"/><smilText sensitivity="opaque">Menu</smilText>"#).unwrap();
    for bad in ["0.5", "-1%", "NaN%", "invalid", "%"] {
        assert!(parse(&format!("<img src='a' sensitivity='{bad}'/>")).is_err());
    }
}

#[test]
fn manual_area_link_seeks_to_resolved_interval_without_requesting_restart() {
    let xml = r##"<smil><body><par dur="10s">
    <video src="main" dur="10s"><area shape="circle" coords="50%,50%,25%" href="#offer" accesskey="x"/></video>
    <img xml:id="offer" src="offer" dur="1s" begin="indefinite" restart="whenNotActive"/>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let input = timing::Input::Activate(scene.areas.values().next().unwrap()[0].node);
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    assert!(inputs.contains(&input));
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    a.step(0, &d).unwrap();
    assert_eq!(d.starts.borrow().len(), 1);
    for ms in [300, 1000, 1800] {
        a.input(input, ms);
        assert_eq!(settle(&mut a, &d, ms), Step::Wake(ms + 1000));
    }
    // The original interval is still the destination even when a new
    // begin instance would be ignored by restart="whenNotActive".
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///main".into(), 0),
            ("file:///offer".into(), 0),
            ("file:///main".into(), 300),
            ("file:///offer".into(), 0),
            ("file:///main".into(), 300),
            ("file:///offer".into(), 0),
        ]
    );
}

#[test]
fn hotspot_events_are_resolvable_and_links_validate_their_destination() {
    parse(
        r#"<par><img src="a"><area id="badge" coords="1,1,200,200"/></img>
       <img src="b" begin="badge.activateEvent" end="badge.outOfBoundsEvent"/></par>"#,
    )
    .unwrap();
    for body in [
        r##"<par><img src="a"><area href="#next"/></img><img src="b" id="next" begin="indefinite"/><img src="c" xml:id="next" begin="indefinite"/></par>"##,
        r##"<par><img src="a"><area href="#missing"/></img></par>"##,
        r##"<par><img src="a"><area href="#next"/></img><img src="b" id="next" begin="missing.begin"/></par>"##,
    ] {
        assert!(parse(body).is_err());
    }
}

#[test]
fn local_seek_repositions_parallel_tracks_and_preserves_elapsed_deadlines() {
    let xml = r##"<smil><body><par dur="15s">
      <video src="background" dur="15s" clipBegin="1s"/>
      <seq begin="1s">
        <a href="#second"><img id="first" src="intro" dur="4s"/></a>
        <brush dur="2s"/>
        <video xml:id="second" src="menu" begin="500ms" dur="3s"><area href="#first"/></video>
      </seq>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    let mut links: Vec<_> = scene.areas.values().flatten().map(|a| a.node).collect();
    links.sort_by_key(|n| n.get());
    let [forward, back] = [0, 1].map(|i| timing::Input::Activate(links[i]));
    assert!(inputs.contains(&forward) && inputs.contains(&back));
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 1000), Step::Wake(5000));
    a.input(forward, 1500);
    assert_eq!(settle(&mut a, &d, 1500), Step::Wake(4500));
    assert_eq!(
        &d.starts.borrow()[2..],
        &[
            ("file:///background".into(), 8500),
            ("file:///menu".into(), 0)
        ]
    );
    a.input(back, 2200);
    assert_eq!(settle(&mut a, &d, 2200), Step::Wake(6200));
    assert_eq!(
        &d.starts.borrow()[4..],
        &[
            ("file:///background".into(), 2000),
            ("file:///intro".into(), 0)
        ]
    );
    assert_eq!(settle(&mut a, &d, 16200), Step::Done(16200));
}

#[test]
fn navigation_uses_enclosing_iterations_and_the_active_interval() {
    for (body, now, target) in [
        // Jump ahead in an implicit sequence cycle. The target doesn't have a live child yet.
        (
            r#"<seq begin="1s" repeatCount="3"><brush dur="2s"/><img id="dest" src="menu" dur="1s"/></seq>"#,
            7500,
            9000,
        ),
        // Both ancestors have repeated. Rewind inside the current inner cycle.
        (
            r#"<par begin="1s" dur="8s" repeatCount="3"><seq begin="1s" dur="3s" repeatCount="2"><img id="dest" src="menu" begin="500ms" dur="1s"/></seq></par>"#,
            14000,
            13500,
        ),
        // A target's own repeat is part of a single active interval.
        (
            r#"<img id="dest" src="menu" begin="1s" dur="2s" repeatCount="4"/>"#,
            6500,
            1000,
        ),
        // A new start creates a separate interval. After it ends, choose the first.
        (
            r#"<img id="dest" src="menu" begin="6s;1s" dur="2s"/>"#,
            6500,
            6000,
        ),
        (
            r#"<img id="dest" src="menu" begin="6s;1s" dur="2s"/>"#,
            8500,
            1000,
        ),
        // An ignored restart cannot create another interval.
        (
            r#"<img id="dest" src="menu" begin="1s;2s" restart="whenNotActive" dur="3s"/>"#,
            2500,
            1000,
        ),
    ] {
        let item = parse(&format!(r##"<par dur="30s"><video src="base" dur="30s"><area href="#dest"/></video>{body}</par>"##)).unwrap();
        let mut inputs = std::collections::HashSet::new();
        item.inputs(&mut inputs);
        let input = *inputs.iter().next().unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        settle(&mut a, &d, 0);
        settle(&mut a, &d, now);
        d.starts.borrow_mut().clear();
        a.input(input, now);
        settle(&mut a, &d, now);
        assert_eq!(
            *d.starts.borrow(),
            [
                ("file:///demo/base".into(), target),
                ("file:///demo/menu".into(), 0)
            ],
            "{body}"
        );
    }
}

#[test]
fn seek_clamps_to_live_and_future_parent_boundaries() {
    for (body, now, at) in [
        // The target starts before its parent. Join it already in progress.
        (
            r#"<par begin="2s" dur="3s"><video id="menu" begin="-1s" src="menu" dur="4s"/></par>"#,
            500,
            2000,
        ),
        // The nested parent does not exist yet when this link fires.
        (
            r#"<seq><brush dur="3s"/><par dur="2s"><img id="menu" begin="4s" src="menu" dur="1s"/></par></seq>"#,
            500,
            5000,
        ),
        (
            r#"<seq><brush dur="3s"/><par begin="1s" end="2s"><img id="menu" begin="4s" src="menu" dur="1s"/></par></seq>"#,
            500,
            5000,
        ),
        // The final fractional iteration cuts off before the child's start.
        (
            r#"<par dur="2s" repeatCount="2.5"><img id="menu" begin="1500ms" src="menu" dur="500ms"/></par>"#,
            4250,
            5000,
        ),
    ] {
        let item=parse(&format!(r##"<par dur="10s"><video src="base" dur="10s"><area href="#menu"/></video>{body}</par>"##)).unwrap();
        let mut inputs = std::collections::HashSet::new();
        item.inputs(&mut inputs);
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        settle(&mut a, &d, now);
        d.starts.borrow_mut().clear();
        a.input(*inputs.iter().next().unwrap(), now);
        settle(&mut a, &d, now);
        let mut expected = vec![("file:///demo/base".into(), at)];
        if at == 2000 {
            expected.push(("file:///demo/menu".into(), 1000));
        }
        assert_eq!(*d.starts.borrow(), expected, "{body}");
    }
}

#[test]
fn forward_seek_resolves_unbounded_sequence_and_notifies_only_the_interrupted_item() {
    let item = parse(
        r##"<par dur="20s">
      <video src="base" dur="20s"/>
      <seq>
        <video src="stream" id="live"><area href="#menu"/></video>
        <brush id="gap" dur="2s"/>
        <audio src="skipped" begin="300ms" id="skip"/>
        <par begin="200ms"><img src="menu" id="menu" dur="1s"/></par>
      </seq>
      <img src="cut" begin="live.endEvent+2500ms" dur="500ms"/>
      <img src="wrong" begin="skip.beginEvent;skip.endEvent;gap.endEvent" dur="5s"/>
    </par>"##,
    )
    .unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    d.starts.borrow_mut().clear();
    a.input(*inputs.iter().next().unwrap(), 1200);
    assert_eq!(settle(&mut a, &d, 1200), Step::Wake(1700));
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/base".into(), 3700),
            ("file:///demo/menu".into(), 0),
            ("file:///demo/cut".into(), 0)
        ]
    );
    assert_eq!(settle(&mut a, &d, 1700), Step::Wake(2200));
}

#[test]
fn later_navigation_uses_a_completed_streams_observed_end() {
    let item = parse(
        r##"<seq><video src="stream"/><img src="ad" dur="4s"><area href="#menu"/></img>
      <img src="menu" id="menu" dur="1s"/></seq>"##,
    )
    .unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    d.eof.set(true);
    assert_eq!(settle(&mut a, &d, 1800), Step::Wake(5800));
    d.eof.set(false);
    a.input(*inputs.iter().next().unwrap(), 2100);
    assert_eq!(settle(&mut a, &d, 2100), Step::Wake(3100));
    assert_eq!(settle(&mut a, &d, 3100), Step::Done(3100));
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/stream".into(), 0),
            ("file:///demo/ad".into(), 0),
            ("file:///demo/menu".into(), 0)
        ]
    );
}

#[test]
fn backward_jump_reopens_interrupted_sequence_and_recomputes_next_cut() {
    let item = parse(
        r##"<par dur="15s"><video src="base" dur="15s"/>
       <seq><video id="opening" src="stream" dur="indefinite"><area href="#next"/></video>
       <img id="next" src="after" dur="1s"><area href="#opening"/></img></seq></par>"##,
    )
    .unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    let mut buttons: Vec<_> = inputs
        .into_iter()
        .filter_map(|i| match i {
            timing::Input::Activate(node) => Some(node),
            _ => None,
        })
        .collect();
    buttons.sort_by_key(|n| n.get());
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    for (index, now, offset, source) in [
        (0, 500, 500, "after"),
        (1, 900, 0, "stream"),
        (0, 3100, 2200, "after"),
    ] {
        d.starts.borrow_mut().clear();
        a.input(timing::Input::Activate(buttons[index]), now);
        settle(&mut a, &d, now);
        assert_eq!(
            *d.starts.borrow(),
            [
                ("file:///demo/base".into(), offset),
                (format!("file:///demo/{source}"), 0)
            ]
        );
    }
}

#[test]
fn repeated_sequence_seek_does_not_replay_skipped_events_at_the_landing_time() {
    let item = parse(
        r##"<par dur="7s">
        <seq dur="3s" repeatCount="2">
            <video src="live"><area href="#menu" begin="500ms" actuate="onLoad"/></video>
            <video id="skipped" src="unused"/>
            <img id="menu" src="menu" dur="1s"/>
        </seq>
        <img src="wrong" begin="skipped.beginEvent;skipped.endEvent" dur="200ms"/>
        <img src="sync" begin="skipped.end+100ms" dur="200ms"/>
    </par>"##,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for base in [0, 3000] {
        d.starts.borrow_mut().clear();
        for (now, next) in [(0, 500), (500, 600), (600, 800), (800, 1500), (1500, 3000)] {
            assert_eq!(
                settle(&mut a, &d, base + now),
                Step::Wake(base + next),
                "{base} + {now}"
            );
        }
        assert_eq!(
            *d.starts.borrow(),
            [
                ("file:///demo/live".into(), 0),
                ("file:///demo/menu".into(), 0),
                ("file:///demo/sync".into(), 0)
            ]
        );
    }
}

#[test]
fn event_destination_uses_current_then_first_accepted_start() {
    let item = parse(
        r##"<par dur="15s">
        <video src="background" dur="15s"><area href="#menu"/></video>
        <img src="menu" id="menu" begin="accesskey(m)+200ms" dur="1s"/>
    </par>"##,
    )
    .unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    let click = inputs
        .into_iter()
        .find(|input| matches!(input, timing::Input::Activate(_)))
        .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    // The initial traversal resolves an otherwise waiting target immediately.
    a.input(click, 400);
    assert_eq!(settle(&mut a, &d, 400), Step::Wake(1400));
    assert_eq!(d.starts.borrow().len(), 2);
    settle(&mut a, &d, 1400);
    a.input(timing::Input::Key('m'), 2000);
    assert_eq!(settle(&mut a, &d, 2000), Step::Wake(2200));
    settle(&mut a, &d, 2200);
    for (ms, expected) in [(2400, 2200), (3600, 400)] {
        settle(&mut a, &d, ms);
        d.starts.borrow_mut().clear();
        a.input(click, ms);
        assert_eq!(settle(&mut a, &d, ms), Step::Wake(ms + 1000));
        assert_eq!(
            *d.starts.borrow(),
            [
                ("file:///demo/background".into(), expected),
                ("file:///demo/menu".into(), 0)
            ]
        );
    }
}

#[test]
fn timed_link_seeks_to_resolved_syncbase_without_starting_the_source_early() {
    let item=parse(r##"<par dur="12s">
        <video src="base" dur="12s"><area href="#menu" begin="500ms" dur="100ms" actuate="onLoad"/></video>
        <video src="scheduled" id="ad" begin="2s" dur="3s"/>
        <img src="menu" id="menu" begin="ad.end+250ms" dur="1s"/>
    </par>"##).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(500));
    assert_eq!(settle(&mut a, &d, 500), Step::Wake(1500));
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/base".into(), 0),
            ("file:///demo/base".into(), 5250),
            ("file:///demo/menu".into(), 0)
        ]
    );
}

#[test]
fn backward_seek_preserves_independent_event_starts_and_resets_with_parent() {
    let item = parse(
        r##"<par dur="6s" repeatCount="2">
        <video src="base" dur="6s"><area href="#intro"/></video>
        <img id="intro" src="intro" begin="1s" dur="500ms"/>
        <video src="offer" begin="accesskey(o)" dur="2s" restart="never"/>
        <img src="other" begin="accesskey(o)+2s" dur="200ms"/>
    </par>"##,
    )
    .unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    let click = inputs
        .into_iter()
        .find(|i| matches!(i, timing::Input::Activate(_)))
        .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    a.input(timing::Input::Key('o'), 2000);
    settle(&mut a, &d, 2000);
    a.input(click, 2500);
    assert_eq!(settle(&mut a, &d, 2500), Step::Wake(3000));
    d.starts.borrow_mut().clear();
    assert_eq!(settle(&mut a, &d, 3000), Step::Wake(3500));
    // A new key press before the restored start cannot move restart="never".
    a.input(timing::Input::Key('o'), 3100);
    assert_eq!(settle(&mut a, &d, 3100), Step::Wake(3500));
    assert!(d.starts.borrow().is_empty());
    settle(&mut a, &d, 3500);
    settle(&mut a, &d, 5100);
    settle(&mut a, &d, 5500);
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/offer".into(), 0),
            ("file:///demo/other".into(), 0),
            ("file:///demo/other".into(), 0)
        ]
    );
    settle(&mut a, &d, 7500);
    assert_eq!(settle(&mut a, &d, 9000), Step::Wake(13500));
}

#[test]
fn pointer_target_rewinds_to_its_start_and_forgets_the_later_exit() {
    let item=parse(r##"<par dur="10s">
        <video src="base" id="card" dur="10s"><area href="#menu"/></video>
        <img id="menu" src="menu" begin="card.inBoundsEvent+100ms" end="card.outOfBoundsEvent" dur="2s"/>
    </par>"##).unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    let input =
        |matches: fn(timing::Input) -> bool| inputs.iter().copied().find(|i| matches(*i)).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    a.input(input(|i| matches!(i, timing::Input::Enter(_))), 200);
    assert_eq!(settle(&mut a, &d, 200), Step::Wake(300));
    settle(&mut a, &d, 300);
    a.input(input(|i| matches!(i, timing::Input::Leave(_))), 600);
    assert_eq!(settle(&mut a, &d, 600), Step::Wake(10000));
    d.starts.borrow_mut().clear();
    a.input(input(|i| matches!(i, timing::Input::Activate(_))), 1000);
    assert_eq!(settle(&mut a, &d, 1000), Step::Wake(3000));
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/base".into(), 300),
            ("file:///demo/menu".into(), 0)
        ]
    );
}

#[test]
fn activating_unresolved_event_target_does_not_back_propagate_to_its_source() {
    let item = parse(
        r##"<par dur="10s">
        <video src="playing" id="ad"><area href="#menu" begin="500ms" actuate="onLoad"/></video>
        <img src="menu" id="menu" begin="ad.end" dur="1s"/>
    </par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(500));
    assert_eq!(settle(&mut a, &d, 500), Step::Wake(1500));
    assert_eq!(Rc::strong_count(&d.eof), 3);
    assert_eq!(settle(&mut a, &d, 1500), Step::Wake(10000));
    assert_eq!(Rc::strong_count(&d.eof), 2);
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn automatic_seek_skips_intervening_media_and_cannot_loop_during_reconstruction() {
    let item = parse(
        r##"<par dur="12s">
        <video src="base" dur="12s"><area begin="500ms" href="#menu" actuate="onLoad"/></video>
        <img src="skip" begin="2s" dur="2s"/>
        <img src="menu" id="menu" begin="6s" dur="1s"/>
    </par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(500));
    assert_eq!(settle(&mut a, &d, 500), Step::Wake(1500));
    assert_eq!(
        *d.starts.borrow(),
        [
            ("file:///demo/base".into(), 0),
            ("file:///demo/base".into(), 6000),
            ("file:///demo/menu".into(), 0)
        ]
    );
}

#[test]
fn computed_seek_keeps_absolute_dates_and_adjusts_completion() {
    let xml = r##"<smil><head><state id="db"><data><pick>menu</pick></data></state></head>
    <body><par dur="15s">
        <brush dur="1s"><area begin="500ms" href="#{pick}" actuate="onLoad"/></brush>
        <img src="menu" id="menu" begin="6s" dur="4s"/>
        <img src="clock" begin="wallclock(2025-03-02T13:00:02Z)" dur="500ms"/>
    </par></body></smil>"##;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 500),
        (500, 2000),
        (2000, 2500),
        (2500, 4500),
        (4500, 9500),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next));
    }
    assert_eq!(
        *d.starts.borrow(),
        [("file:///menu".into(), 0), ("file:///clock".into(), 0)]
    );
    assert_eq!(settle(&mut a, &d, 9500), Step::Done(9500));
}

#[test]
fn automatic_navigation_rearms_after_the_timeline_advances() {
    let item = parse(
        r##"<par dur="4s"><img src="again" id="opening" dur="1s"/>
        <brush begin="1s" dur="1s"><area href="#opening" actuate="onLoad"/></brush>
    </par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for now in [0, 1000, 2000, 3000] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(now + 1000));
    }
    assert_eq!(d.starts.borrow().len(), 4);
}

#[test]
fn enclosing_link_keeps_parallel_sync_and_shares_one_activation() {
    let xml = r##"<smil><body><par dur="5s">
      <switch><a href="#missing" systemRequired="unsupported"><img src="hidden"/></a>
      <a id="link" title="Show offer" alt="Offer" href="#offer" tabindex="2" accesskey="x" actuate="onRequest">
        <img id="first" src="first" dur="1s"><area nohref="nohref" coords="0,0,10,10"/></img>
        <seq begin="first.end"><video src="second" dur="1s"/></seq>
      </a></switch>
      <img src="offer" id="offer" begin="indefinite" dur="0.2s"/>
      <img src="hint" begin="link.focusInEvent" dur="0.1s"/>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    assert_eq!(scene.areas.len(), 2);
    assert_eq!(scene.link_labels.values().next().unwrap(), "Show offer");
    let link = scene.areas.values().next().unwrap().last().unwrap().node;
    assert!(
        scene
            .areas
            .values()
            .any(|areas| areas.len() == 2 && areas[0].nohref)
    );
    for areas in scene.areas.values() {
        let area = areas.last().unwrap();
        assert_eq!((area.node, area.key, area.tab), (link, Some('x'), 2));
    }
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    assert_eq!(d.starts.borrow().len(), 1);
    a.input(timing::Input::Focus(link), 100);
    settle(&mut a, &d, 100);
    settle(&mut a, &d, 200);
    settle(&mut a, &d, 1000);
    a.input(timing::Input::Activate(link), 1200);
    settle(&mut a, &d, 1200);
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .map(|v| v.0.as_str())
            .collect::<Vec<_>>(),
        [
            "file:///first",
            "file:///hint",
            "file:///second",
            "file:///offer"
        ]
    );
}

#[test]
fn enclosing_link_preserves_sequential_order_and_xml_base() {
    let item = parse(
        r##"<par dur="4s"><seq>
    <a href="#offer" xml:base="assets/"><img src="one" dur="1s"/><img src="two" dur="1s"/></a>
    <img src="three" dur="1s"/></seq>
    <brush id="offer" begin="indefinite" dur="1s"/></par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (i, suffix) in ["assets/one", "assets/two", "/three"].iter().enumerate() {
        settle(&mut a, &d, i as Tick * 1000);
        assert_eq!(d.starts.borrow().len(), i + 1);
        assert!(d.starts.borrow()[i].0.ends_with(suffix));
    }
}

#[test]
fn enclosing_link_validates_nesting_and_destination() {
    for body in [
        r#"<a><img src="a"/></a>"#,
        r##"<a href="#missing"><img src="a"/></a>"##,
        r##"<a href="#x"><seq><a href="#x"><img src="a"/></a></seq></a>"##,
        r#"<a href="https://example.org/"><img src="a"/></a>"#,
        r##"<a href="#x" actuate="unknown"><img src="a"/></a>"##,
    ] {
        assert!(
            parse(&format!(
                r#"<par>{body}<brush id="x" begin="indefinite"/></par>"#
            ))
            .is_err(),
            "{body}"
        );
    }
}

#[test]
fn automatic_area_uses_media_time_rearms_per_repeat_and_needs_no_ui() {
    let item = parse(
        r##"<par>
        <img id="target" begin="indefinite" dur="200ms" src="offer"/>
        <audio src="song" dur="1s" repeatCount="2">
          <area id="intro" begin="0" dur="300ms" actuate="onLoad" href="#target"/>
          <area begin="intro.end+100ms" actuate="onLoad" href="#target"/>
        </audio></par>"##,
    )
    .unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    assert!(inputs.is_empty());
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 200),
        (100, 200),
        (200, 400),
        (400, 600),
        (600, 1000),
        (1000, 1200),
        (1200, 1400),
        (1400, 1600),
        (1600, 2000),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "at {now}");
    }
    assert_eq!(settle(&mut a, &d, 2000), Step::Done(2000));
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .filter(|(url, _)| url.ends_with("offer"))
            .count(),
        4
    );
}

#[test]
fn automatic_area_skips_expired_intervals_and_does_not_replay_on_poll() {
    let item = parse(
        r##"<par><img src="board" dur="5s">
      <area begin="1s" end="2s" actuate="onLoad" href="#old"/>
      <area begin="2s" end="4s" actuate="onLoad" href="#current"/>
      </img>
      <img id="old" begin="indefinite" src="old" dur="1s"/>
      <img id="current" begin="indefinite" src="current" dur="1s"/>
    </par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for now in [2300, 2500, 3100] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(3300));
    }
    assert_eq!(settle(&mut a, &d, 3300), Step::Wake(5000));
    assert_eq!(d.starts.borrow().len(), 2);
    assert!(d.starts.borrow()[1].0.ends_with("current"));
}

#[test]
fn automatic_link_uses_suspended_exclusive_clock() {
    let item=parse(r##"<par><excl><priorityClass peers="pause">
      <video begin="0" src="base" dur="3s"><area begin="1.5s" actuate="onLoad" href="#offer"/></video>
      <img begin="1s" src="ad" dur="2s"/>
    </priorityClass></excl>
    <img id="offer" begin="indefinite" src="offer" dur="1s"/></par>"##).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 1000),
        (1000, 3000),
        (1500, 3000),
        (3000, 3500),
        (3500, 4500),
        (4500, 5000),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "at {now}");
    }
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn automatic_wrapper_fires_once_across_children_and_chains_to_another_link() {
    let item=parse(r##"<par>
      <a href="#first" actuate="onLoad"><brush dur="500ms" repeatCount="2"/><brush begin="200ms" dur="1s"/></a>
      <img id="first" src="first" begin="indefinite" dur="300ms"><area actuate="onLoad" href="#second"/></img>
      <img id="second" src="second" begin="indefinite" dur="100ms"/>
    </par>"##).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for now in [0, 100, 200, 300, 500, 1000, 1200] {
        settle(&mut a, &d, now);
    }
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn audio_areas_and_wrappers_bind_keyboard_links_without_a_video() {
    let xml = r##"<smil><body><par dur="5s">
      <a href="#next" accesskey="n" title="Next track" begin="500ms">
        <audio src="song.wav" dur="2s" repeatCount="2">
          <area href="#info" begin="1s" dur="500ms" accesskey="i" tabindex="1" alt="Track info"/>
        </audio>
      </a>
      <img id="info" begin="indefinite" src="info" dur="100ms"/>
      <img id="next" begin="indefinite" src="next" dur="100ms"/>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 1000);
    let mut v = d.last_visual.get().unwrap();
    v.paused = Some((Pause::Show, v.started));
    let links = &scene.areas[&v.node];
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].sample(v), (Some(1000), Some(500)));
    assert_eq!(links[1].sample(v), (Some(500), None));
    assert_eq!(links[0].tab, 1);
    for (i, key, label, destination) in [
        (0, 'i', "Track info", "info"),
        (1, 'n', "Next track", "next"),
    ] {
        let link = &links[i];
        assert!(link.temporal());
        assert_eq!(link.key, Some(key));
        assert_eq!(scene.link_labels[&link.node], label);
        a.input(timing::Input::Activate(link.node), 1000);
        settle(&mut a, &d, 1000);
        assert!(d.starts.borrow().last().unwrap().0.ends_with(destination));
    }
    settle(&mut a, &d, 2000);
    let mut repeated = d.last_visual.get().unwrap();
    repeated.paused = Some((Pause::Show, repeated.started));
    assert_eq!(links[0].sample(repeated), (None, Some(1000)));
    assert_eq!(links[1].sample(repeated), (Some(500), None));
}

#[test]
fn automatic_links_reject_cycles_missing_destinations_and_spatial_audio() {
    for xml in [
        r##"<par><img src="a" id="x" begin="indefinite"><area href="#x" actuate="onLoad"/></img></par>"##,
        r##"<par><seq id="x" begin="indefinite"><a href="#y" actuate="onLoad"><img src="a"/></a></seq>
        <video src="b" id="y" begin="indefinite"><area href="#x" actuate="onLoad"/></video></par>"##,
        r##"<audio src="a"><area actuate="onLoad"/></audio>"##,
        r##"<par><audio src="a"><area coords="0,0,20,20" href="#x" accesskey="x"/></audio><brush id="x" begin="indefinite"/></par>"##,
        r##"<par><audio src="a"><area coords="0,0,20,20" href="#x" actuate="onLoad"/></audio><brush id="x" begin="indefinite"/></par>"##,
    ] {
        assert!(parse(xml).is_err(), "{xml}");
    }
}

#[test]
fn automatic_parallel_wrapper_begins_independently_of_child_delay() {
    let item = parse(
        r##"<par><a href="#offer" actuate="onLoad"><brush begin="1s" dur="1s"/></a>
       <img id="offer" src="offer" begin="indefinite" dur="0.5s"/></par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(500));
    assert_eq!(d.starts.borrow().len(), 1);
    assert_eq!(settle(&mut a, &d, 500), Step::Wake(1000));
    assert_eq!(settle(&mut a, &d, 1000), Step::Wake(2000));
}

#[test]
fn timed_wrapper_uses_parent_time_across_media_repeats_and_freeze() {
    let xml = r##"<smil><body><par dur="4s" repeatCount="2">
        <a href="#offer" begin="1s" dur="2s" end="2.5s">
          <seq begin="500ms"><img src="photo" dur="1s" repeatCount="3">
            <area nohref="nohref" begin="500ms"/>
          </img></seq>
        </a>
        <brush id="offer" begin="indefinite" dur="200ms"/>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, parent, active, next) in [
        (500, 500, false, Some(500)),
        (1500, 1500, true, Some(1000)),
        (2500, 2500, false, None),
        (4500, 500, false, Some(500)),
    ] {
        settle(&mut a, &d, now);
        let mut visual = d.last_visual.get().unwrap();
        assert_eq!(visual.link_offset, parent);
        assert_eq!(visual.simple_offset, 0);
        visual.frozen_time = Some(0);
        visual.paused = Some((Pause::Show, visual.started));
        let areas = &scene.areas[&visual.node];
        assert_eq!(areas[0].sample(visual), (None, None));
        assert_eq!(areas[1].sample(visual), (active.then_some(1000), next));
    }
}

#[test]
fn timed_automatic_wrapper_rearms_with_par_and_skips_expired_joins() {
    let item = parse(
        r##"<par dur="2s" repeatCount="2">
        <a href="#offer" actuate="onLoad" begin="400ms" dur="600ms">
          <brush begin="1200ms" dur="600ms"/>
        </a>
        <img id="offer" src="offer" begin="indefinite" dur="200ms"/>
    </par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(400));
    assert_eq!(settle(&mut a, &d, 400), Step::Wake(600));
    assert_eq!(settle(&mut a, &d, 2000), Step::Wake(2400));
    assert_eq!(settle(&mut a, &d, 2400), Step::Wake(2600));
    assert_eq!(d.starts.borrow().len(), 2);
    let mut late = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut late, &d, 1000), Step::Wake(1200));
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn scheduled_link_restarts_fire_once_per_interval_across_late_joins() {
    for source in [
        r##"<a href="#offer" actuate="onLoad" begin="0;1s;2s;2s" dur="200ms" repeatCount="3"><brush dur="3s"/></a>"##,
        r##"<brush dur="3s"><area href="#offer" actuate="onLoad" begin="0;1s;2s;2s" dur="200ms" repeatCount="3"/></brush>"##,
    ] {
        let item = parse(&format!(r#"<par dur="3s">{source}<img src="offer" id="offer" begin="indefinite" dur="100ms"/></par>"#)).unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        for (now, next, count) in [
            (0, 100, 1),
            (100, 1000, 1),
            (400, 1000, 1),
            (1000, 1100, 2),
            (1100, 2000, 2),
            (2000, 2100, 3),
            (2100, 3000, 3),
        ] {
            assert_eq!(
                settle(&mut a, &d, now),
                Step::Wake(next),
                "{source} at {now}"
            );
            assert_eq!(d.starts.borrow().len(), count);
        }
        let mut late = Active::new(&item, 0, Tick::MAX);
        settle(&mut late, &d, 1450);
        assert_eq!(d.starts.borrow().len(), 4);
        let mut gap = Active::new(&item, 0, Tick::MAX);
        assert_eq!(settle(&mut gap, &d, 1600), Step::Wake(2000));
        assert_eq!(d.starts.borrow().len(), 4);
    }
}

#[test]
fn legacy_link_copies_merge_with_one_shot_cues_and_reset_with_parent() {
    let item = parse(
        r##"<par dur="1500ms" repeatCount="2">
      <brush dur="1500ms">
        <area href="#a" begin="100ms" end="400ms" repeat="indefinite" actuate="onLoad"/>
        <area href="#b" begin="200ms" dur="300ms" repeat="2" actuate="onLoad"/>
        <area href="#c" begin="600ms" actuate="onLoad"/>
      </brush>
      <img id="a" src="a" begin="indefinite" dur="20ms"/>
      <img id="b" src="b" begin="indefinite" dur="20ms"/>
      <img id="c" src="c" begin="indefinite" dur="20ms"/>
    </par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for base in [0, 1500] {
        assert_eq!(settle(&mut a, &d, base), Step::Wake(base + 100));
        for (time, file, next) in [
            (100, "a", 200),
            (200, "b", 500),
            (500, "a", 600),
            (600, "c", 700),
            (700, "b", 900),
            (900, "a", 1300),
            (1300, "a", 1500),
        ] {
            assert_eq!(
                settle(&mut a, &d, base + time),
                Step::Wake(base + time + 20)
            );
            assert!(d.starts.borrow().last().unwrap().0.ends_with(file));
            assert_eq!(
                settle(&mut a, &d, base + time + 20),
                Step::Wake(base + next)
            );
        }
    }
    assert_eq!(settle(&mut a, &d, 3000), Step::Done(3000));
    assert_eq!(d.starts.borrow().len(), 14);
}

#[test]
fn legacy_wrapper_skips_missed_copies_and_rebinds_on_the_next_start() {
    let xml = r##"<smil><head><state><data><pick>a</pick></data></state></head>
      <body><par dur="indefinite">
        <a href="#{pick}" begin="200ms" dur="800ms" repeat="indefinite" actuate="onLoad">
          <brush dur="indefinite"/><brush dur="indefinite"/>
        </a>
        <setvalue ref="pick" value="'b'" begin="86400.7s"/>
        <img id="a" src="first" begin="indefinite" dur="50ms"/>
        <img id="b" src="second" begin="indefinite" dur="50ms"/>
      </par></body></smil>"##;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 86_400_100), Step::Wake(86_400_200));
    assert!(d.starts.borrow().is_empty());
    assert_eq!(settle(&mut a, &d, 86_400_300), Step::Wake(86_400_350));
    assert_eq!(settle(&mut a, &d, 86_400_700), Step::Wake(86_401_200));
    assert_eq!(settle(&mut a, &d, 86_401_200), Step::Wake(86_401_250));
    assert_eq!(
        &*d.starts.borrow(),
        &[("file:///first".into(), 0), ("file:///second".into(), 0)]
    );
}

#[test]
fn link_lifecycle_events_use_boundary_time_and_only_observed_repeats() {
    let item=parse(r##"<par dur="4s">
        <brush dur="4s"><area begin="clip.beginEvent+100ms;clip.repeat(2)+100ms;clip.endEvent+100ms" dur="50ms" actuate="onLoad" href="#offer"/></brush>
        <brush id="clip" begin="200ms" dur="1s" repeatCount="2.5"/>
        <img id="offer" src="offer" begin="indefinite" dur="30ms"/>
    </par>"##).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 200),
        (250, 300),
        (300, 330),
        (330, 1200),
        (1200, 2200),
        (2230, 2300),
        (2300, 2330),
        (2330, 2700),
        (2710, 2800),
        (2800, 2830),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "{now}");
    }
    assert_eq!(d.starts.borrow().len(), 3);
    let mut late = Active::new(&item, 0, Tick::MAX);
    settle(&mut late, &d, 3000);
    settle(&mut late, &d, 3100);
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn scheduled_link_offsets_use_local_origins_and_can_precede_the_boundary() {
    let item=parse(r##"<par dur="4s">
      <seq><brush dur="200ms"/><a href="#offer" actuate="onLoad" begin="clip.begin-300ms" dur="100ms"><brush begin="500ms" dur="2s"/></a></seq>
      <brush begin="300ms" dur="3s"><area begin="clip.end-250ms;accesskey(x)" href="#offer" actuate="onLoad" dur="100ms"/></brush>
      <brush id="clip" begin="900ms" dur="1s"/>
      <img id="offer" src="offer" begin="indefinite" dur="50ms"/>
    </par>"##).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, next) in [
        (0, 200),
        (200, 300),
        (300, 600),
        (600, 650),
        (650, 700),
        (700, 900),
        (900, 1650),
        (1650, 1700),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "{now}");
    }
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn repeated_wrapper_rearms_and_end_event_closes_the_clickable_interval() {
    let item = parse(
        r##"<par dur="3s">
        <brush id="clip" dur="500ms" repeatCount="3"/>
        <a href="#offer" begin="clip.repeatEvent" end="clip.endEvent"><brush dur="3s"/></a>
        <img id="offer" begin="indefinite" src="offer" dur="1s"/>
    </par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    assert!(d.event_span.get().is_none());
    for now in [500, 1000] {
        settle(&mut a, &d, now);
        assert_eq!(d.event_span.get().unwrap().begin, now);
    }
    settle(&mut a, &d, 1520);
    assert_eq!(d.event_span.get().unwrap().end, 1500);
}

#[test]
fn natural_eof_forecasts_can_start_a_link_before_observed_end() {
    let item=parse(r##"<par dur="6s">
        <video src="movie" id="clip"/>
        <a begin="clip.end-500ms;clip.endEvent+250ms" dur="100ms" href="#offer" actuate="onLoad"><brush dur="6s"/></a>
        <img id="offer" src="offer" begin="indefinite" dur="50ms"/>
    </par>"##).unwrap();
    let d = Fake {
        forecast: Some(4000),
        ..Default::default()
    };
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(3500));
    assert_eq!(settle(&mut a, &d, 3500), Step::Wake(3550));
    d.eof.set(true);
    assert_eq!(settle(&mut a, &d, 4070), Step::Wake(4320));
    d.eof.set(false);
    assert_eq!(settle(&mut a, &d, 4320), Step::Wake(4370));
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn event_links_reject_inactive_or_cyclic_sources_and_ignore_failed_guards() {
    for source in [
        r##"<a begin="offer.beginEvent" actuate="onLoad" href="#offer"><brush dur="2s"/></a>"##,
        r##"<brush dur="2s"><area id="live" begin="offer.beginEvent"/><area begin="live.begin" href="#offer" actuate="onLoad"/></brush>"##,
        r##"<brush id="relay" begin="offer.beginEvent" dur="1s"/><a begin="relay.beginEvent" actuate="onLoad" href="#offer"><brush dur="2s"/></a>"##,
        r##"<brush dur="2s"><area begin="missing.endEvent" actuate="onLoad" href="#offer"/></brush>"##,
        r##"<brush id="skip" systemRequired="unsupported"/><a begin="skip.beginEvent" href="#offer"><brush dur="1s"/></a>"##,
    ] {
        assert!(
            parse(&format!(
                r#"<par>{source}<brush id="offer" begin="indefinite" dur="1s"/></par>"#
            ))
            .is_err(),
            "{source}"
        );
    }
    let item=parse(r##"<par dur="3s"><brush id="skip" expr="false()" dur="1s"/>
        <img src="unreachable" begin="skip.beginEvent;skip.endEvent" dur="1s"/>
        <a begin="skip.beginEvent;skip.endEvent" href="#offer" actuate="onLoad"><brush dur="3s"/></a>
        <img id="offer" src="offer" begin="indefinite" dur="100ms"/>
    </par>"##).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    settle(&mut a, &d, 0);
    assert!(d.starts.borrow().is_empty());
}

#[test]
fn interpolated_lifecycle_link_cannot_restart_its_own_source_through_a_relay() {
    let xml = r##"<smil><head><state><data><pick>offer</pick></data></state></head>
    <body><par dur="3s">
        <brush dur="3s">
          <area begin="100ms" href="#offer" actuate="onLoad"/>
          <area begin="relay.beginEvent+100ms" href="#{pick}" actuate="onLoad"/>
        </brush>
        <img id="offer" begin="indefinite" src="offer" dur="1s"/>
        <brush id="relay" begin="offer.beginEvent" dur="1s"/>
    </par></body></smil>"##;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for now in [0, 100, 200, 300, 400] {
        settle(&mut a, &d, now);
    }
    assert_eq!(d.starts.borrow().len(), 1);
}

#[test]
fn invalid_event_link_inputs_fail_before_playback() {
    for start in [
        "missing.activateEvent",
        "accesskey(abc)",
        "unknown.stateChange(meal)",
        "accesskey(q);oops",
    ] {
        let xml = format!(r#"<brush dur="1s"><area begin="{start}"/></brush>"#);
        assert!(parse(&xml).is_err(), "{xml}");
    }
    for begin in ["live.repeat(-1)", "missing.end", "later.begin"] {
        let xml = format!(
            r#"<brush dur="2s"><area id="live" begin="accesskey(k)"/><area begin="{begin}"/><area id="later"/></brush>"#
        );
        assert!(parse(&xml).is_err(), "{xml}");
    }
}

#[test]
fn hotspot_repeat_events_observe_fractional_limits_and_skip_minimum_holds() {
    for attrs in [
        r#"repeatCount="2.5" min="800ms""#,
        r#"repeatDur="201ms""#,
        r#"repeatCount="indefinite" max="300ms""#,
    ] {
        let item = parse(&format!(
            r##"<par dur="2s"><brush dur="2s">
          <area id="loop" begin="0;1s" dur="100ms" {attrs}/>
          <area begin="loop.repeatEvent+50ms" dur="20ms" href="#each" actuate="onLoad"/>
          <area begin="loop.repeat(0);loop.repeat(2)" dur="20ms" href="#second" actuate="onLoad"/>
        </brush><img id="each" src="each" begin="indefinite" dur="10ms"/>
        <img id="second" src="second" begin="indefinite" dur="10ms"/></par>"##
        ))
        .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        for base in [0, 1000] {
            assert_eq!(settle(&mut a, &d, base), Step::Wake(base + 100));
            assert_eq!(settle(&mut a, &d, base + 120), Step::Wake(base + 150));
            for t in [150, 160, 200, 210, 250, 260, 300, 350, 400, 450, 800] {
                settle(&mut a, &d, base + t);
            }
        }
        let starts = d.starts.borrow();
        assert_eq!(
            starts
                .iter()
                .map(|(url, _)| url.rsplit('/').next().unwrap())
                .collect::<Vec<_>>(),
            ["each", "second", "each", "each", "second", "each"],
            "{attrs}"
        );
    }
}

#[test]
fn live_hotspot_repeats_reset_on_restart_and_end_other_hotspots() {
    let item=parse(r##"<par dur="3s"><brush dur="3s">
        <area id="live" begin="accesskey(k)" end="accesskey(x)" dur="100ms" repeatCount="indefinite"/>
        <area id="relay" begin="live.begin" end="live.repeat(2)"/>
        <area begin="relay.endEvent" href="#offer" actuate="onLoad" dur="20ms"/>
    </brush><img id="offer" src="offer" begin="indefinite" dur="10ms"/></par>"##).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    for (at, key, wake) in [
        (100, 'k', 300),
        (240, 'k', 250),
        (500, 'k', 700),
        (700, 'x', 3000),
    ] {
        a.input(timing::Input::Key(key), at);
        assert_eq!(settle(&mut a, &d, at), Step::Wake(wake));
        if at == 240 {
            assert_eq!(settle(&mut a, &d, 250), Step::Wake(440));
            settle(&mut a, &d, 440);
            settle(&mut a, &d, 450);
        }
    }
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn numbered_hotspot_repeat_sleeps_until_requested_iteration() {
    let item = parse(
        r##"<par dur="indefinite"><brush dur="indefinite">
        <area id="spin" dur="1ms" repeatCount="indefinite"/>
        <area begin="spin.repeat(5000000000)" href="#offer" actuate="onLoad" dur="100ms"/>
    </brush><img id="offer" src="offer" begin="indefinite" dur="20ms"/></par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(5_000_000_000));
    settle(&mut a, &d, 5_000_000_000);
    assert_eq!(d.starts.borrow().len(), 1);
}

#[test]
fn late_join_skips_missed_hotspot_repeats() {
    let item = parse(
        r##"<par dur="2s"><brush dur="2s">
        <area id="spin" dur="100ms" repeatCount="indefinite"/>
        <area id="missed" dur="100ms"/>
        <area begin="spin.repeatEvent;missed.endEvent+420ms;missed.beginEvent+520ms" href="#offer" actuate="onLoad" dur="80ms"/>
    </brush><img id="offer" src="offer" begin="indefinite" dur="20ms"/></par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 530), Step::Wake(600));
    assert!(d.starts.borrow().is_empty());
    settle(&mut a, &d, 620);
    settle(&mut a, &d, 670);
    assert_eq!(d.starts.borrow().len(), 1);
}

#[test]
fn hotspot_chain_tracks_restarts_and_early_end_without_stale_wakes() {
    let item = parse(
        r##"<par dur="4s"><brush dur="4s">
        <area id="live" begin="accesskey(k)" end="accesskey(x)" dur="1s"/>
        <area id="next" begin="live.end+100ms" dur="200ms"/>
        <area begin="next.beginEvent+50ms" href="#offer" actuate="onLoad" dur="40ms"/>
        <area begin="next.end" href="#final" actuate="onLoad" dur="40ms"/>
    </brush><img id="offer" src="offer" begin="indefinite" dur="20ms"/>
    <img id="final" src="final" begin="indefinite" dur="20ms"/></par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    for (at, key, wake) in [(100, 'k', 1100), (400, 'k', 500), (900, 'x', 1000)] {
        a.input(timing::Input::Key(key), at);
        assert_eq!(settle(&mut a, &d, at), Step::Wake(wake));
        if key == 'k' && at == 100 {
            continue;
        }
        assert_eq!(settle(&mut a, &d, wake), Step::Wake(wake + 50));
        settle(&mut a, &d, wake + 50);
        settle(&mut a, &d, wake + 70);
        settle(&mut a, &d, wake + 200);
        settle(&mut a, &d, wake + 220);
    }
    for t in [1400, 1500, 1550, 1700] {
        settle(&mut a, &d, t);
    }
    let starts = d.starts.borrow();
    assert_eq!(
        starts
            .iter()
            .map(|(url, _)| url.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        ["offer", "final", "offer", "final"]
    );
}

#[test]
fn hotspot_deadlines_keep_end_timestamp_when_dispatch_is_late() {
    let item = parse(
        r##"<par dur="4s"><brush dur="4s">
        <area id="live" begin="accesskey(k)" dur="1s"/>
        <area begin="live.end-200ms;live.endEvent+50ms" href="#offer" actuate="onLoad" dur="50ms"/>
    </brush><img id="offer" src="offer" begin="indefinite" dur="20ms"/></par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    a.input(timing::Input::Key('k'), 100);
    assert_eq!(settle(&mut a, &d, 100), Step::Wake(900));
    settle(&mut a, &d, 900);
    assert_eq!(settle(&mut a, &d, 920), Step::Wake(1100));
    assert_eq!(settle(&mut a, &d, 1130), Step::Wake(1150));
    settle(&mut a, &d, 1150);
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn hotspot_end_accepts_local_begin_and_mixed_clock_sources() {
    let item = parse(
        r##"<par dur="3s"><brush dur="3s">
        <area id="fixed" begin="100ms;1s" dur="100ms"/>
        <area id="live" begin="fixed.end;accesskey(k)" dur="200ms"/>
        <area id="relay" begin="0;800ms;1500ms" end="live.begin+50ms"/>
        <area begin="relay.end" href="#offer" actuate="onLoad" dur="50ms"/>
    </brush><img id="offer" src="offer" begin="indefinite" dur="20ms"/></par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for t in [0, 200, 250, 270, 800, 1100, 1150, 1170, 1500, 1700, 1750] {
        if t == 1700 {
            a.input(timing::Input::Key('k'), t);
        }
        settle(&mut a, &d, t);
    }
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn event_areas_rearm_after_end_and_discard_pending_instances_on_repeat() {
    let item=parse(r##"<par dur="3s"><brush dur="1s" repeatCount="2">
        <area begin="accesskey(m)+100ms" end="accesskey(x)" dur="500ms" restart="whenNotActive" actuate="onLoad" href="#offer"/>
    </brush><img id="offer" begin="indefinite" dur="50ms" src="offer"/></par>"##).unwrap();
    let mut triggers = std::collections::HashSet::new();
    item.inputs(&mut triggers);
    assert!(triggers.contains(&timing::Input::Key('m')));
    assert!(triggers.contains(&timing::Input::Key('x')));
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    for (key, at) in [
        ('m', 100),
        ('m', 190),
        ('x', 300),
        ('m', 310),
        ('m', 950),
        ('m', 1250),
        ('m', 1950),
    ] {
        a.input(timing::Input::Key(key), at);
        settle(&mut a, &d, at);
        if key == 'm' && at != 100 {
            if at == 190 {
                settle(&mut a, &d, 200);
            }
            settle(&mut a, &d, at + 100);
        }
    }
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn event_areas_mix_fixed_starts_and_input_with_delays_and_skip_expired_joins() {
    let item = parse(
        r##"<par dur="3s"><audio src="song" dur="3s">
        <area begin="100ms;accesskey(;)+200ms;2s" dur="100ms" actuate="onLoad" href="#offer"/>
    </audio><img id="offer" src="offer" begin="indefinite" dur="50ms"/></par>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 500), Step::Wake(2000));
    a.input(timing::Input::Key(';'), 510);
    assert_eq!(settle(&mut a, &d, 510), Step::Wake(710));
    assert_eq!(settle(&mut a, &d, 710), Step::Wake(760));
    assert_eq!(settle(&mut a, &d, 760), Step::Wake(2000));
    assert_eq!(settle(&mut a, &d, 2000), Step::Wake(2050));
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn pointer_and_focus_events_update_the_visible_hotspot_in_media_time() {
    let item=parse(r##"<par><brush id="card" begin="500ms" dur="2s">
        <area begin="card.inBoundsEvent+200ms;card.focusInEvent" end="card.outOfBoundsEvent;card.focusOutEvent" min="300ms" max="1s" href="#offer"/>
    </brush><img id="offer" src="offer" begin="indefinite" dur="50ms"/></par>"##).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    settle(&mut a, &d, 500);
    let mut v = d.last_inline.get().unwrap();
    let mut triggers = std::collections::HashSet::new();
    item.inputs(&mut triggers);
    assert!(triggers.contains(&timing::Input::Focus(v.node)));
    a.input(timing::Input::Enter(v.node), 600);
    assert_eq!(settle(&mut a, &d, 600), Step::Wake(800));
    assert!(d.event_span.get().is_none());
    settle(&mut a, &d, 800);
    v.paused = Some((Pause::Show, v.started));
    v.simple_offset = 300;
    assert_eq!(
        d.event_span.get().unwrap().sample(v),
        (Some(800), Some(1000))
    );
    a.input(timing::Input::Leave(v.node), 850);
    settle(&mut a, &d, 850);
    v.simple_offset = 350;
    assert_eq!(
        d.event_span.get().unwrap().sample(v),
        (Some(800), Some(250))
    );
    v.simple_offset = 600;
    assert_eq!(d.event_span.get().unwrap().sample(v), (None, None));
    a.input(timing::Input::Focus(v.node), 1300);
    settle(&mut a, &d, 1300);
    v.simple_offset = 800;
    assert_eq!(
        d.event_span.get().unwrap().sample(v),
        (Some(1300), Some(1000))
    );
    v.simple_start = 2500;
    assert_eq!(d.event_span.get().unwrap().sample(v), (None, None));
}

#[test]
fn area_state_change_resolves_dynamic_destination_at_activation() {
    let xml = r##"<smil><head><state id="db"><data><meal>menu</meal></data></state></head><body><par dur="2s">
        <brush dur="2s"><area begin="db.stateChange(meal)+150ms" href="#{meal}" actuate="onLoad" dur="1s" restart="never"/></brush>
        <setvalue ref="meal" value="'special'" begin="200ms"/>
        <setvalue ref="meal" value="'menu'" begin="600ms"/>
        <img id="special" src="special" begin="indefinite" dur="100ms"/>
        <img id="menu" src="menu" begin="indefinite" dur="100ms"/>
    </par></body></smil>"##;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(200));
    assert_eq!(settle(&mut a, &d, 200), Step::Wake(350));
    for at in [350, 450, 600, 750] {
        settle(&mut a, &d, at);
    }
    assert_eq!(
        d.starts.borrow().as_slice(),
        &[("file:///special".into(), 0)]
    );
}

#[test]
fn event_wrappers_resolve_once_across_children_and_rearm_on_parent_repeat() {
    for source in [
        r##"<a begin="accesskey(g)+100ms" href="#offer" actuate="onLoad"><brush begin="500ms" dur="500ms"/><brush dur="1s"/></a>"##,
        r##"<seq><a begin="accesskey(g)+100ms" href="#offer" actuate="onLoad"><brush dur="400ms"/><brush dur="600ms"/></a></seq>"##,
        r##"<switch><a expr="true()" begin="accesskey(g)+100ms" href="#offer" actuate="onLoad"><brush dur="1s"/></a></switch>"##,
        r##"<excl dur="1s"><a begin="accesskey(g)+100ms" href="#offer" actuate="onLoad"><brush begin="0" dur="1s"/></a></excl>"##,
    ] {
        let item=parse(&format!(r#"<par dur="1s" repeatCount="2">{source}<img id="offer" src="offer" begin="indefinite" dur="50ms"/></par>"#)).unwrap();
        let mut inputs = std::collections::HashSet::new();
        item.inputs(&mut inputs);
        assert!(inputs.contains(&timing::Input::Key('g')));
        let mut a = Active::new(&item, 0, Tick::MAX);
        let d = Fake::default();
        for base in [0, 1000] {
            settle(&mut a, &d, base);
            a.input(timing::Input::Key('g'), base + 100);
            assert_eq!(
                settle(&mut a, &d, base + 100),
                Step::Wake(base + 200),
                "{source}"
            );
            assert_eq!(settle(&mut a, &d, base + 200), Step::Wake(base + 250));
            settle(&mut a, &d, base + 600);
        }
        assert_eq!(d.starts.borrow().len(), 2);
    }
}

#[test]
fn sequence_hotspot_event_time_is_shared_after_the_first_child() {
    let item=parse(r##"<par dur="2s"><seq><brush dur="300ms"/>
        <a href="#offer" begin="accesskey(x)+100ms" dur="600ms"><brush dur="300ms"/><brush dur="500ms"/></a>
        </seq><brush id="offer" begin="indefinite" dur="1s"/></par>"##).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    settle(&mut a, &d, 0);
    a.input(timing::Input::Key('x'), 100);
    settle(&mut a, &d, 300);
    assert!(d.event_span.get().is_none());
    a.input(timing::Input::Key('x'), 400);
    assert_eq!(settle(&mut a, &d, 400), Step::Wake(500));
    settle(&mut a, &d, 500);
    settle(&mut a, &d, 600);
    let mut visual = d.last_inline.get().unwrap();
    visual.paused = Some((Pause::Show, visual.started));
    assert_eq!(
        d.event_span.get().unwrap().sample(visual),
        (Some(500), Some(500))
    );
}

#[test]
fn conditional_links_select_one_schedule_per_iteration_and_keep_child_durations() {
    let xml = r##"<smil><head><state><data><count>0</count></data></state></head>
        <body><par dur="3s"><seq repeatCount="2">
          <setvalue ref="count" value="count + 1"/>
          <switch>
            <a expr="count=1" href="#first" actuate="onLoad" begin="100ms;700ms" dur="50ms">
              <brush begin="200ms" dur="400ms"/><brush dur="400ms"/>
            </a>
            <a href="#second" actuate="onLoad" begin="300ms" dur="100ms"><brush dur="1s"/></a>
            <a href="#bad" actuate="onLoad"><img src="bad" dur="9s"/></a>
          </switch>
        </seq>
        <img id="first" begin="indefinite" dur="50ms" src="first"/>
        <img id="second" begin="indefinite" dur="50ms" src="second"/>
        <img id="bad" begin="indefinite" dur="50ms" src="bad"/>
        </par></body></smil>"##;
    let item = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let mut active = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (now, next) in [
        (0, 100),
        (100, 150),
        (150, 200),
        (200, 600),
        (600, 700),
        (700, 750),
        (750, 1000),
        (1000, 1300),
        (1300, 1350),
        (1350, 2000),
    ] {
        assert_eq!(settle(&mut active, &d, now), Step::Wake(next), "at {now}");
    }
    assert_eq!(
        d.starts.borrow().as_slice(),
        &[
            ("file:///first".into(), 0),
            ("file:///first".into(), 0),
            ("file:///second".into(), 0)
        ]
    );
}

#[test]
fn conditional_link_keeps_parallel_media_and_local_syncbases_on_one_clock() {
    let xml = r##"<smil><body><par dur="3s">
        <switch>
          <brush expr="false()" dur="2s"/>
          <a href="#offer" begin="200ms" dur="700ms" accesskey="x">
            <img src="first" id="first" dur="400ms"/>
            <img src="second" begin="first.end" dur="600ms"/>
            <brush begin="100ms" dur="1s"/>
          </a>
        </switch>
        <img id="offer" begin="indefinite" dur="200ms" src="offer"/>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(100));
    let link = scene.areas[&d.last_visual.get().unwrap().node][0].node;
    assert_eq!(settle(&mut a, &d, 100), Step::Wake(400));
    assert_eq!(d.last_inline.get().unwrap().link_offset, 100);
    assert_eq!(settle(&mut a, &d, 400), Step::Wake(1000));
    let mut visual = d.last_visual.get().unwrap();
    visual.paused = Some((Pause::Show, visual.started));
    let area = &scene.areas[&visual.node][0];
    assert_eq!(area.node, link);
    assert_eq!(area.sample(visual), (Some(200), Some(500)));
    a.input(timing::Input::Activate(link), 400);
    assert_eq!(settle(&mut a, &d, 400), Step::Wake(600));
    assert_eq!(d.starts.borrow()[2].0, "file:///offer");
}

#[test]
fn excluded_link_branches_do_not_interrupt_exclusive_playback() {
    for branch in [
        r##"<switch><a expr="false()" href="#offer" begin="100ms" actuate="onLoad"><brush begin="0" dur="1s"/></a></switch>"##,
        r##"<a expr="false()" href="#offer" begin="100ms" actuate="onLoad"><brush begin="0" dur="1s"/></a>"##,
    ] {
        let item=parse(&format!(r#"<par dur="3s"><excl><video begin="0" src="main" dur="2s"/>{branch}</excl><img id="offer" begin="indefinite" src="offer" dur="1s"/></par>"#)).unwrap();
        let d = Fake::default();
        let mut active = Active::new(&item, 0, Tick::MAX);
        assert_eq!(settle(&mut active, &d, 0), Step::Wake(2000));
        assert_eq!(
            d.starts.borrow().as_slice(),
            &[("file:///demo/main".into(), 0)]
        );
    }
}

#[test]
fn conditional_links_validate_wrappers_and_do_not_activate_hidden_children() {
    for source in [
        r##"<a href="#offer" expr="false()" actuate="onLoad"><img src="hidden" dur="1s"/></a>"##,
        r##"<switch><a href="#offer" expr="false()" actuate="onLoad"><img src="hidden" dur="1s"/></a></switch>"##,
        r##"<switch><a expr="true()" systemRequired="bogus" href="#missing" actuate="onLoad"><img src="hidden" dur="1s"/></a><brush dur="1s"/></switch>"##,
    ] {
        let item=parse(&format!(r#"<par dur="2s">{source}<img id="offer" src="offer" begin="indefinite" dur="300ms"/></par>"#)).unwrap();
        let mut active = Active::new(&item, 0, Tick::MAX);
        let d = Fake::default();
        settle(&mut active, &d, 0);
        assert!(d.starts.borrow().is_empty());
    }
    for source in [
        r#"<a expr="true()"><brush/></a>"#,
        r##"<a href="#offer" expr="true()" begin="bad"><brush/></a>"##,
        r##"<a href="#offer" expr="true()"><a href="#offer"><brush/></a></a>"##,
        r##"<a href="#offer" expr="true()" actuate="invalid"><brush/></a>"##,
    ] {
        assert!(
            parse(&format!(
                r#"<par><switch>{source}</switch><brush id="offer" begin="indefinite"/></par>"#
            ))
            .is_err()
        );
    }
}

#[test]
fn timed_sequence_link_shares_one_cursor_across_delays_repeats_and_switches() {
    let xml = r##"<smil><body><par dur="6s">
      <seq dur="3s" repeatCount="2"><brush dur="500ms"/>
        <switch><a href="#offer" begin="400ms" dur="1s">
            <switch><img src="first" begin="200ms" dur="400ms" repeatCount="2"/></switch>
            <img src="second" dur="1s"/>
        </a></switch>
      </seq>
      <brush id="offer" begin="indefinite" dur="100ms"/>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for (now, offset, active, wake) in [
        (700, 200, None, Some(200)),
        (1100, 600, Some(900), Some(800)),
        (1500, 1000, Some(900), Some(400)),
        (3700, 200, None, Some(200)),
    ] {
        settle(&mut a, &d, now);
        let mut visual = d.last_visual.get().unwrap();
        visual.paused = Some((Pause::Show, visual.started));
        assert_eq!(visual.link_offset, offset, "{now}");
        assert_eq!(scene.areas[&visual.node][0].sample(visual), (active, wake));
    }
}

#[test]
fn sequence_link_wakes_before_delayed_child_and_across_siblings() {
    let item = parse(
        r##"<par dur="6s"><seq dur="3s" repeatCount="2">
        <brush dur="500ms"/>
        <a href="#offer" actuate="onLoad" begin="100ms;1100ms;2s" dur="100ms">
            <brush begin="500ms" dur="400ms"/><brush dur="500ms"/>
        </a><brush dur="1s"/>
    </seq><img id="offer" src="offer" begin="indefinite" dur="50ms"/></par>"##,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (now, next, count) in [
        (0, 500, 0),
        (500, 600, 0),
        (600, 650, 1),
        (650, 1000, 1),
        (1000, 1400, 1),
        (1400, 1600, 1),
        (1600, 1650, 2),
        (1900, 2500, 2),
        (2500, 2550, 3),
        (3000, 3500, 3),
        (3500, 3600, 3),
        (3600, 3650, 4),
    ] {
        assert_eq!(settle(&mut a, &d, now), Step::Wake(next), "at {now}");
        assert_eq!(d.starts.borrow().len(), count, "at {now}");
    }
    let mut late = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut late, &d, 1750), Step::Wake(1900));
    assert_eq!(d.starts.borrow().len(), 4);
}

#[test]
fn sequence_link_resolves_cursor_at_natural_eof_and_schedules_legacy_copies() {
    let item=parse(r##"<par dur="4s"><seq>
      <video src="video"/><a href="#offer" actuate="onLoad" begin="200ms" dur="300ms" repeat="indefinite"><brush dur="2s"/></a>
    </seq><img id="offer" src="offer" begin="indefinite" dur="50ms"/></par>"##).unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    settle(&mut a, &d, 0);
    d.eof.set(true);
    assert_eq!(settle(&mut a, &d, 730), Step::Wake(930));
    d.eof.set(false);
    assert_eq!(settle(&mut a, &d, 930), Step::Wake(980));
    assert_eq!(settle(&mut a, &d, 980), Step::Wake(1430));
    assert_eq!(settle(&mut a, &d, 1930), Step::Wake(1980));
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn body_and_exclusive_wrappers_use_their_container_clock() {
    for body in [
        r##"<a href="#offer" begin="250ms" actuate="onLoad" dur="100ms"><par dur="1s"><img id="offer" src="offer" begin="indefinite" dur="100ms"/></par></a>"##,
        r##"<par dur="1s"><excl dur="1s"><a href="#offer" begin="250ms" actuate="onLoad" dur="100ms"><brush begin="500ms" dur="500ms"/></a></excl><img id="offer" src="offer" begin="indefinite" dur="100ms"/></par>"##,
        r##"<par dur="1s"><excl dur="1s"><priorityClass><a href="#offer" begin="250ms" actuate="onLoad" dur="100ms"><brush begin="500ms" dur="500ms"/></a></priorityClass></excl><img id="offer" src="offer" begin="indefinite" dur="100ms"/></par>"##,
    ] {
        let item = parse(body).unwrap();
        let mut a = Active::new(&item, 0, Tick::MAX);
        let d = Fake::default();
        assert_eq!(settle(&mut a, &d, 0), Step::Wake(250));
        assert_eq!(settle(&mut a, &d, 250), Step::Wake(350));
        assert_eq!(d.starts.borrow().len(), 1);
    }
}

#[test]
fn timed_wrapper_rejects_unsupported_clocks() {
    for body in [
        r##"<a href="#x" begin="bad"><brush/></a>"##,
        r##"<par><a href="#x" end="bad"><brush/></a></par>"##,
        r##"<par><a href="#x" dur="bad"><brush/></a></par>"##,
    ] {
        assert!(
            parse(&format!(
                r#"{body}<par><brush id="x" begin="indefinite"/></par>"#
            ))
            .is_err()
        );
    }
}

#[test]
fn automatic_links_can_interrupt_exclusive_playback() {
    let item = parse(
        r##"<excl>
      <img begin="0" src="a" dur="10s"><area actuate="onLoad" href="#b" begin="1s"/></img>
      <img id="b" src="b" dur="500ms"/>
    </excl>"##,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(1000));
    assert_eq!(settle(&mut a, &d, 1000), Step::Wake(1500));
    assert_eq!(settle(&mut a, &d, 1500), Step::Done(1500));
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn external_text_sources_use_text_decoder_and_preserve_clip_bounds() {
    let root=parse(r#"<text src="menu.txt" dur="1s"/><textstream src="track.smil" clipBegin="0.5s" clipEnd="2s"/>
        <ref src="menu" type="text/plain; charset=utf-8"/><ref src="menu.TXT?v=5"/>"#).unwrap();
    assert!(root.first_source().unwrap().1);
    let playlist::Kind::Seq(items) = root.kind else {
        panic!()
    };
    for (i, item) in items.iter().enumerate() {
        let playlist::Kind::Media {
            media_type: playlist::MediaType::Text,
            text: Some(_),
            clip,
            ..
        } = item.kind
        else {
            panic!()
        };
        if i == 1 {
            assert_eq!(clip.duration_ms(), Some(1500));
        }
    }
    assert!(parse(r#"<text src="menu" type="text/html"/>"#).is_err());
    assert!(parse(r#"<text src="menu" soundLevel="50%"/>"#).is_err());
    assert!(parse(r#"<text src="menu" panZoom="0,0,20,20"/>"#).is_err());
    assert!(parse(r#"<text src="menu" textColor="invalid"/>"#).is_err());
    assert!(playlist::parse(r#"<smil xmlns="http://www.w3.org/ns/SMIL" version="3.0" baseProfile="Language"><body><text src="file:///local.txt"/></body></smil>"#,&Url::parse("https://example.org/list.smil").unwrap(),epoch()).is_err());
}

#[test]
fn rejoining_after_clock_correction_selects_current_clip_and_phase() {
    let xml = r#"<smil><body><par><seq begin="wallclock(2025-03-02T13:00:00Z)" dur="60s" repeatCount="indefinite">
        <video src="ad" dur="40s" clipBegin="3s"/><video src="menu" dur="20s"/>
    </seq></par></body></smil>"#;
    let url = Url::parse("file:///show.smil").unwrap();
    let decoder = Fake::default();
    for (seconds, clip, seek, wake) in [
        (10, "ad", 13000, 30000),
        (3653, "menu", 13000, 7000),
        (2, "ad", 5000, 38000),
    ] {
        let item =
            playlist::parse(xml, &url, epoch() + chrono::TimeDelta::seconds(seconds)).unwrap();
        let mut active = Active::new(&item, 0, Tick::MAX);
        assert_eq!(settle(&mut active, &decoder, 0), Step::Wake(wake));
        assert_eq!(
            decoder.starts.borrow().last(),
            Some(&(format!("file:///{clip}"), seek))
        );
    }
    assert_eq!(decoder.starts.borrow().len(), 3);
}

#[test]
fn exhausted_documents_wait_while_future_cues_and_relative_loops_keep_deadlines() {
    let d = Fake::default();
    for xml in [
        "",
        r#"<par><video src="ad" begin="wallclock(2021-01-01T00:00Z)" dur="60s"/></par>"#,
        r#"<par><brush begin="indefinite" dur="1s"/></par>"#,
        r#"<img src="poster"/>"#,
    ] {
        let root = parse(xml).unwrap();
        let mut active = Active::new(&root, 0, Tick::MAX);
        for now in [0, 1000, 60000] {
            let Step::Done(end) = settle(&mut active, &d, now) else {
                panic!("{xml}");
            };
            assert_eq!(
                replay_wait(end, Duration::from_millis(now as u64), false),
                None
            );
        }
    }
    assert_eq!(&*d.starts.borrow(), &[("file:///demo/poster".into(), 0)]);
    let future =
        parse(r#"<par><brush begin="wallclock(2025-03-02T14:00Z)" dur="1s"/></par>"#).unwrap();
    let mut active = Active::new(&future, 0, Tick::MAX);
    assert_eq!(settle(&mut active, &d, 0), Step::Wake(3600000));
    let root=parse(r#"<par><brush begin="wallclock(2021-01-01T00:00Z)" dur="60s"/><video src="ad" dur="1s"/></par>"#).unwrap();
    let mut active = Active::new(&root, 0, Tick::MAX);
    assert_eq!(settle(&mut active, &d, 0), Step::Wake(1000));
    assert_eq!(settle(&mut active, &d, 1000), Step::Done(1000));
    assert_eq!(
        replay_wait(1000, Duration::from_secs(1), false),
        Some(Duration::ZERO)
    );
}

#[test]
fn replay_pacing_keeps_immediate_failures_recoverable() {
    let ms = Duration::from_millis;
    assert_eq!(replay_wait(0, ms(0), true), Some(ms(5000)));
    assert_eq!(replay_wait(0, ms(3000), true), Some(ms(2000)));
    assert_eq!(replay_wait(0, ms(5000), true), Some(Duration::ZERO));
    assert_eq!(replay_wait(20, ms(30), false), Some(ms(70)));
    assert_eq!(replay_wait(20, ms(100), false), Some(Duration::ZERO));
    assert_eq!(replay_wait(1200, ms(1200), true), Some(Duration::ZERO));
}

#[test]
fn metadata_payloads_never_become_playable_content_or_link_targets() {
    let xml = r##"<smil xmlns="http://www.w3.org/ns/SMIL" version="3.0" xml:lang="en" title="Lobby">
    <metadata><body><img src="not-media"/></body></metadata>
    <head><layout><metadata><region id="ticker"/></metadata>
        <region id="ticker"><metadata><img/></metadata></region>
    </layout></head>
    <body class="sign"><par dur="3s">
      <metadata><video id="offer" src="file:///never"/><img id="hot"/><meta name="title"/></metadata>
      <switch><meta name="title" content="Switch"/>
        <img id="hot" title="Menu" alt="Today's menu" label="menu-detail.smil" longdesc="description.txt" region="ticker" src="menu.png" dur="3s">
          <metadata attributeName="soundLevel"><animate attributeName="left"/></metadata>
          <area href="#offer"><metadata><area href="#bad"/></metadata></area>
          <set attributeName="mediaOpacity" to="50%" dur="1s"><meta name="title" content="Fade"/></set>
        </img>
      </switch>
      <img id="offer" begin="indefinite" src="offer.png" dur="1s"/>
      <brush begin="hot.activateEvent" dur="1s"/>
    </par></body></smil>"##;
    let (root, scene) = playlist::parse_scene(
        xml,
        &Url::parse("https://example.org/main.smil").unwrap(),
        epoch(),
    )
    .unwrap();
    assert_eq!(scene.info.title, "Lobby");
    assert_eq!(
        root.first_resource().unwrap().as_str(),
        "https://example.org/menu.png"
    );
    assert_eq!(scene.areas.len(), 1);
    let d = Fake::default();
    let mut a = Active::new(&root, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(3000));
    assert_eq!(d.starts.borrow().len(), 1);
    a.input(
        timing::Input::Activate(scene.areas.values().next().unwrap()[0].node),
        400,
    );
    assert_eq!(settle(&mut a, &d, 400), Step::Wake(1400));
    assert_eq!(d.starts.borrow()[1].0, "https://example.org/offer.png");
    assert!(parse(r#"<par><metadata><img id="ghost"/></metadata><img src="x" begin="ghost.activateEvent"/></par>"#).is_err());
    assert!(parse(r#"<x:metadata xmlns:x="urn:not-smil"/>"#).is_err());
}

#[test]
fn alternate_layouts_select_only_supported_matching_regions() {
    let base = Url::parse("file:///show.smil").unwrap();
    let xml = r#"<smil xmlns="http://www.w3.org/ns/SMIL"><head>
      <switch>
        <layout type="text/css">#content { width: 30%; }</layout>
        <layout systemScreenDepth="48"><root-layout width="bad"/></layout>
        <layout type="Text/SMIL-Basic-Layout" customTest="menu">
          <root-layout width="640" height="360"/><region id="content" width="50%"/>
        </layout>
        <layout><root-layout width="1080" height="1920"/><region id="content"/></layout>
      </switch>
      <customAttributes><customTest id="menu" defaultState="true"/></customAttributes>
    </head><body><img src="a" region="content"/></body></smil>"#;
    for (enabled, width, height) in [("true", 320., 360.), ("false", 1080., 1920.)] {
        let (_, scene) =
            playlist::parse_scene(&xml.replace("true", enabled), &base, epoch()).unwrap();
        assert_eq!(
            scene.region(1).logical_size(),
            eframe::egui::vec2(width, height)
        );
    }
    assert!(playlist::parse(&xml.replace("640", "bad"), &base, epoch()).is_err());
}

#[test]
fn unsupported_and_unmatched_layouts_use_the_default_canvas() {
    let base = Url::parse("file:///show.smil").unwrap();
    for head in [
        r#"<layout type="text/css">.item { color: blue; }</layout>"#,
        r#"<switch><layout systemScreenDepth="48"><bogus/></layout></switch>"#,
        r#"<layout systemScreenDepth="48"><bogus/></layout>"#,
    ] {
        let xml = format!(
            r#"<smil><head>{head}</head><body><brush region="missing" dur="1s"/></body></smil>"#
        );
        let (_, scene) = playlist::parse_scene(&xml, &base, epoch()).unwrap();
        let screen = eframe::egui::Rect::from_min_size(
            eframe::egui::Pos2::ZERO,
            eframe::egui::vec2(800., 600.),
        );
        assert_eq!(scene.region(0).canvas(screen), screen);
    }
    for head in [
        "<switch><video/></switch>",
        "<layout/><switch/>",
        "<switch allowReorder='maybe'/>",
    ] {
        assert!(
            playlist::parse(
                &format!("<smil><head>{head}</head><body/></smil>"),
                &base,
                epoch()
            )
            .is_err()
        );
    }
}

#[test]
fn nested_syncbase_projects_sequence_offsets_and_repeats_into_target_time() {
    let item = parse(
        r#"<par begin="1s" dur="10s" repeatCount="2">
        <par begin="3s"><video src="caption" begin="clip.end-1s" dur="2s"/></par>
        <seq begin="1s"><img src="lead" dur="2s"/>
          <video xml:id="clip" src="movie" begin="0.5s" dur="1s" repeatCount="2.5"/>
        </seq></par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for base in [1000, 11000] {
        assert_eq!(a.step(base + 4500, &d).unwrap(), Step::Wake(base + 5000));
        a.step(base + 5250, &d).unwrap();
        assert_eq!(
            d.starts
                .borrow()
                .iter()
                .rfind(|(s, _)| s.ends_with("caption"))
                .unwrap()
                .1,
            250
        );
    }
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .filter(|(s, _)| s.ends_with("caption"))
            .count(),
        2
    );
}

#[test]
fn nested_syncbase_clips_a_cue_before_the_target_parent_starts() {
    let item = parse(
        r#"<par>
      <seq><video src="movie" id="clip" dur="1s"/></seq>
      <par begin="2s"><img src="caption" begin="clip.begin+500ms" end="clip.end+2s"/></par>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(2000, &d).unwrap(), Step::Wake(3000));
    assert_eq!(
        d.starts.borrow().as_slice(),
        &[("file:///demo/caption".to_string(), 1500)]
    );
    assert_eq!(a.step(3000, &d).unwrap(), Step::Done(3000));
}

#[test]
fn nested_natural_end_drives_parallel_start_and_stop_in_either_order() {
    for first in [true, false] {
        let source = r#"<seq><video src="movie" id="clip"/></seq>"#;
        let target =
            r#"<img src="badge" end="clip.end"/><img src="next" begin="clip.end+300ms" dur="1s"/>"#;
        let nodes = if first {
            format!("{source}{target}")
        } else {
            format!("{target}{source}")
        };
        let item = parse(&format!("<par>{nodes}</par>")).unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        assert_eq!(a.step(0, &d).unwrap(), Step::Wake(Tick::MAX));
        d.eof.set(true);
        assert_eq!(a.step(1234, &d).unwrap(), Step::Wake(1234));
        d.eof.set(false);
        assert_eq!(a.step(1234, &d).unwrap(), Step::Wake(1234));
        assert_eq!(a.step(1234, &d).unwrap(), Step::Wake(1534));
        assert_eq!(a.step(1534, &d).unwrap(), Step::Wake(2534));
        assert!(d.starts.borrow().last().unwrap().0.ends_with("next"));
        assert_eq!(a.step(2534, &d).unwrap(), Step::Done(2534));
    }
}

#[test]
fn nested_events_use_boundary_time_and_numbered_repeats() {
    let item = parse(
        r#"<par>
        <seq><video id="clip" src="movie" dur="1s" repeatCount="3"/></seq>
        <par dur="5s">
          <img begin="clip.beginEvent" src="start" dur="300ms"/>
          <img begin="clip.repeat(2)" src="second" dur="300ms"/>
          <img begin="clip.endEvent" src="end" dur="300ms"/>
        </par></par>"#,
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for at in [100, 1005, 2050, 3070] {
        for _ in 0..5 {
            if a.step(at, &d).unwrap() != Step::Wake(at) {
                break;
            }
        }
    }
    let starts = d.starts.borrow();
    assert_eq!(
        starts
            .iter()
            .filter(|(s, _)| !s.ends_with("movie"))
            .map(|(s, t)| (s.rsplit('/').next().unwrap(), *t))
            .collect::<Vec<_>>(),
        [("start", 100), ("second", 50), ("end", 70)]
    );
}

#[test]
fn cross_container_sources_must_be_unique_selected_and_acyclic() {
    for nodes in [
        r#"<seq><img id="a" src="x" systemScreenDepth="48"/></seq><img src="y" begin="a.end"/>"#,
        r#"<seq><img id="a" src="x"/><img id="a" src="y"/></seq><img src="z" begin="a.end"/>"#,
        r#"<par><img id="a" src="x" begin="b.end"/></par><par><img id="b" src="y" begin="a.end"/></par>"#,
        r#"<par><img id="a" src="x" begin="b.end"/><img id="b" src="y" begin="c.end"/></par><img id="c" src="z" begin="a.end"/>"#,
    ] {
        assert!(parse(&format!("<par>{nodes}</par>")).is_err(), "{nodes}");
    }
}

#[test]
fn nested_forecast_schedules_only_negative_offsets_and_eof_fires_once() {
    let item = parse(
        r#"<par>
        <seq><video id="clip" src="movie"/></seq>
        <img begin="clip.end-1s" dur="2s" src="early"/>
        <img begin="clip.end+100ms" dur="1s" src="late"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake {
        forecast: Some(4000),
        ..Default::default()
    };
    let mut a = Active::new(&item, 0, Tick::MAX);
    let mut advance = |now| {
        for _ in 0..5 {
            let step = a.step(now, &d).unwrap();
            if step != Step::Wake(now) {
                return step;
            }
        }
        panic!("timing failed to settle");
    };
    assert_eq!(advance(0), Step::Wake(3000));
    assert_eq!(advance(3000), Step::Wake(5000));
    d.eof.set(true);
    assert_eq!(advance(4350), Step::Wake(4450));
    d.eof.set(false);
    assert_eq!(advance(4450), Step::Wake(5000));
    assert_eq!(advance(5000), Step::Wake(5450));
    assert_eq!(advance(5450), Step::Done(5450));
    assert_eq!(d.starts.borrow().len(), 3);
}

#[test]
fn daily_fallback_republishes_clip_end_on_each_loop() {
    let item=parse(r#"<par>
      <excl>
        <priorityClass><seq begin="wallclock(R/2030-01-01T13:00:00/P1D)" end="wallclock(R/2030-01-01T13:10:00/P1D)" repeatCount="indefinite"><video src="menu" dur="2s"/></seq></priorityClass>
        <priorityClass><seq repeatCount="indefinite"><video id="ad" src="ad" dur="1s"/></seq></priorityClass>
      </excl>
      <img src="overlay" begin="ad.end" dur="300ms"/>
    </par>"#).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for at in [0, 1000, 1300, 2000] {
        for _ in 0..5 {
            if a.step(at, &d).unwrap() != Step::Wake(at) {
                break;
            }
        }
    }
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .filter(|(s, _)| s.ends_with("overlay"))
            .count(),
        2
    );
}

#[test]
fn timed_xpath_model_is_private_to_each_run_and_switch_chooses_again_on_repeat() {
    let xml = r#"<smil xmlns="http://www.w3.org/ns/SMIL"><head>
       <state><data xmlns=""><count>0</count><meta/><video src="file:///hidden"/></data></state>
    </head><body><seq repeatCount="3">
      <setvalue ref="count" value="count + 1"/>
      <switch>
        <img expr="count = 1" src="first" dur="1s"/>
        <img expr="/data/count = 2" src="second" dur="1s"/>
        <img src="last" dur="1s"/>
      </switch>
    </seq></body></smil>"#;
    let item = playlist::parse(
        xml,
        &Url::parse("https://demo.local/menu.smil").unwrap(),
        epoch(),
    )
    .unwrap();
    assert!(item.first_resource().is_none());
    let mut first = Active::new(&item, 0, Tick::MAX);
    let mut second = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for (run, at) in [(&mut first, 0), (&mut second, 0)] {
        assert_eq!(run.step(at, &d).unwrap(), Step::Wake(at + 1000));
    }
    for at in [1000, 2000, 3000] {
        for _ in 0..4 {
            if first.step(at, &d).unwrap() != Step::Wake(at) {
                break;
            }
        }
    }
    assert_eq!(first.step(3000, &d).unwrap(), Step::Done(3000));
    assert_eq!(second.step(1000, &d).unwrap(), Step::Wake(1000));
    assert_eq!(second.step(1000, &d).unwrap(), Step::Wake(2000));
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .map(|(s, _)| s.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        ["first", "first", "second", "last", "second"]
    );
}

#[test]
fn state_actions_edit_attributes_siblings_and_namespaced_data() {
    let xml = r#"<smil xmlns:m="urn:menu"><head><state><data><m:menu open="no"><dish>Soup</dish></m:menu></data></state></head>
    <body>
      <newvalue ref="m:menu/dish" where="before" name="dish" value="'Salad'"/>
      <newvalue ref="m:menu/dish[2]" where="after" name="dish" value="'Pizza'"/>
      <setvalue ref="m:menu/@open" value="'yes'"/>
      <delvalue ref="m:menu/dish[2]"/>
      <newvalue ref="m:menu" name="special" value="concat(m:menu/dish[1], ' and ', m:menu/dish[2])"/>
      <img expr="m:menu/@open = 'yes' and m:menu/special='Salad and Pizza'" src="menu" dur="1s"/>
      <par expr="count(m:menu/dish) != 2"><img src="wrong" dur="4s"/></par>
    </body></smil>"#;
    let item =
        playlist::parse(xml, &Url::parse("file:///demo/menu.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(1000));
    assert_eq!(a.step(1000, &d).unwrap(), Step::Done(1000));
    assert_eq!(
        d.starts.borrow().as_slice(),
        &[("file:///demo/menu".into(), 0)]
    );
}

#[test]
fn empty_state_and_failed_actions_preserve_the_timeline() {
    let item = parse(
        r#"<newvalue name="counter" ref="." value="1"/>
    <setvalue ref="missing" value="42" dur="500ms"/>
    <img expr="false()" dur="10s" src="bad"/>
    <img expr="counter = 1" dur="1s" src="good"/>
    <img expr="unknown()" dur="1s" src="fallback"/>"#,
    )
    .unwrap();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(500));
    assert_eq!(a.step(500, &d).unwrap(), Step::Wake(1500));
    assert_eq!(a.step(1500, &d).unwrap(), Step::Wake(2500));
    assert_eq!(a.step(2500, &d).unwrap(), Step::Done(2500));
    assert_eq!(d.starts.borrow().len(), 2);
}

#[test]
fn state_change_selectors_observe_insert_replace_and_delete_once() {
    let xml = r#"<smil><head><state xml:id="db"><data/></state></head><body>
    <par dur="5s">
      <img src="match" begin="db.stateChange(item[. = 'tea;milk'])+100ms" dur="200ms"/>
      <img src="any" begin="db.stateChange(item)" dur="200ms"/>
      <img src="other" begin="db.stateChange(unrelated)" dur="200ms"/>
      <newvalue begin="1s" ref="." name="item" value="'tea;milk'"/>
      <setvalue begin="2s" ref="item" value="'tea;milk'"/>
      <setvalue begin="3s" ref="item" value="'coffee'"/>
      <delvalue begin="4s" ref="item"/>
    </par></body></smil>"#;
    let item =
        playlist::parse(xml, &Url::parse("file:///demo/menu.smil").unwrap(), epoch()).unwrap();
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    assert!(inputs.is_empty());
    let mut a = Active::new(&item, 0, Tick::MAX);
    let d = Fake::default();
    for at in (0..=5000).step_by(100) {
        let mut settled = false;
        for _ in 0..5 {
            if a.step(at, &d).unwrap() != Step::Wake(at) {
                settled = true;
                break;
            }
        }
        assert!(settled);
    }
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .map(|(url, _)| url.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        ["any", "match", "any", "match", "any"]
    );
}

#[test]
fn invalid_or_oversized_state_does_not_install() {
    let base = Url::parse("https://example.org/show.smil").unwrap();
    for state in [
        "<state/><state/>",
        "<state><a/><b/></state>",
        "<state language='javascript'/>",
        "<state src='file:///etc/example'/>",
        &format!("<state><a>{}</a></state>", "x".repeat(256 * 1024)),
    ] {
        assert!(
            playlist::parse(
                &format!("<smil><head>{state}</head><body/></smil>"),
                &base,
                epoch()
            )
            .is_err()
        );
    }
    for child in [
        r#"<setvalue ref="x"/>"#,
        r#"<delvalue ref="("/>"#,
        r#"<par><img src="x" begin="missing.stateChange(x)"/></par>"#,
        r#"<newvalue where="bad" ref="." name="x" value="1"/>"#,
    ] {
        assert!(parse(child).is_err(), "{child}");
    }
}

#[test]
fn state_tests_use_device_and_custom_preferences_without_interpolating_strings() {
    let xml = r#"<smil><head><state><data><key>store</key></data></state>
        <customAttributes><customTest id="store" defaultState="true"/></customAttributes>
        </head><body><switch>
        <img expr="not(smil-customTest(string(key))) or smil-screenDepth() != 24" src="bad" dur="1s"/>
        <img expr="smil-customTest(concat('st', 'ore')) and 'smil-CPU()' != smil-CPU()" src="good" dur="1s"/>
        <img src="fallback" dur="1s"/>
        </switch></body></smil>"#;
    let item = playlist::parse(xml, &Url::parse("file:///menu.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    assert_eq!(
        Active::new(&item, 0, Tick::MAX).step(0, &d).unwrap(),
        Step::Wake(1000)
    );
    assert_eq!(
        d.starts.borrow().as_slice(),
        &[("file:///good".to_string(), 0)]
    );
    let item = parse(r#"<img expr="smil-screenDepth() &lt; 16" src="skip" dur="10s"/>"#).unwrap();
    assert_eq!(
        Active::new(&item, 0, Tick::MAX).step(0, &d).unwrap(),
        Step::Done(0)
    );
    assert_eq!(
        timing::values("accesskey(');accesskey(;)").collect::<Vec<_>>(),
        ["accesskey(')", "accesskey(;)"]
    );
}

#[test]
fn guarded_media_is_excluded_from_sequence_lookahead() {
    let item = parse(
        r#"<seq><img src="hidden" expr="false()" dur="5s"/><img src="visible" dur="1s"/></seq>"#,
    )
    .unwrap();
    assert_eq!(item.first_resource().unwrap().path(), "/demo/visible");
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(1000));
    assert_eq!(
        d.starts.borrow().as_slice(),
        &[("file:///demo/visible".into(), 0)]
    );
}

#[test]
fn external_state_uses_xml_base_and_snapshots_data_for_replay() {
    use source::Mode;
    let dir = tempfile::tempdir().unwrap();
    let cache = cache::Cache::at(dir.path().join("cache"), 1).unwrap();
    let file = dir.path().join("playlist.smil");
    std::fs::write(
        &file,
        r#"<smil xmlns="http://www.w3.org/ns/SMIL" xml:base="assets/">
        <head xml:base="data/"><state id="db" xml:base="../daily/" src="menu.xml">
        <data xmlns=""><meal>breakfast</meal></data></state></head>
        <body><switch><img expr="meal='lunch'" src="lunch" dur="1s"/>
        <img expr="meal='dinner'" src="dinner" dur="1s"/>
        <img src="breakfast" dur="1s"/></switch></body></smil>"#,
    )
    .unwrap();
    let meal = |snapshot: &source::Document| {
        let (item, _) = snapshot.parse(epoch()).unwrap();
        let d = Fake::default();
        assert_eq!(
            Active::new(&item, 0, Tick::MAX).step(0, &d).unwrap(),
            Step::Wake(1000)
        );
        let url = d.starts.borrow()[0].0.clone();
        url.rsplit('/').next().unwrap().to_string()
    };
    let initial = source::load(file.as_os_str(), &cache, Mode::Start).unwrap();
    assert!(initial.fallback);
    assert_eq!(meal(&initial), "breakfast");
    let data = dir.path().join("assets/daily/menu.xml");
    std::fs::create_dir_all(data.parent().unwrap()).unwrap();
    std::fs::write(&data, "<data><meal>lunch</meal></data>").unwrap();
    let lunch = source::load(file.as_os_str(), &cache, Mode::Refresh).unwrap();
    assert!(!lunch.fallback);
    assert_eq!(meal(&lunch), "lunch");
    assert!(lunch == source::load(file.as_os_str(), &cache, Mode::Refresh).unwrap());
    std::fs::write(&data, "<data><meal>dinner</meal></data>").unwrap();
    let dinner = source::load(file.as_os_str(), &cache, Mode::Refresh).unwrap();
    assert!(lunch != dinner);
    assert_eq!(meal(&lunch), "lunch");
    assert_eq!(meal(&dinner), "dinner");
    for bad in [
        "<broken>".into(),
        "x".repeat(262145),
        "<!DOCTYPE foo [<!ENTITY x 'y'>]><foo>&x;</foo>".into(),
    ] {
        std::fs::write(&data, bad).unwrap();
        assert!(source::load(file.as_os_str(), &cache, Mode::Refresh).is_err());
        assert_eq!(
            meal(&source::load(file.as_os_str(), &cache, Mode::Start).unwrap()),
            "breakfast"
        );
        assert_eq!(meal(&dinner), "dinner");
    }
}

#[test]
fn remote_state_rejects_unsafe_sources_before_io_and_ignores_payload_metadata() {
    let base = Url::parse("https://example.org/playlist.smil").unwrap();
    for attrs in [
        r#"src="file:///private.xml""#,
        r#"xml:base="file:///" src="a.xml""#,
        r#"src="data:text/xml,hidden""#,
        r#"src="a.xml#fragment""#,
    ] {
        let doc = format!(r#"<smil><head><state {attrs}><data/></state></head><body/></smil>"#);
        assert!(
            playlist::parse_with_state(&doc, &base, epoch(), |_| panic!("unexpected I/O")).is_err()
        );
    }
    let doc = r#"<smil><head><state src="data.xml"/></head><body>
        <setvalue ref="m:price" value="2"/>
        <img expr="m:price=2" src="display" dur="1s"/></body></smil>"#;
    let (item, scene) = playlist::parse_with_state(doc, &base, epoch(), |url| {
        assert_eq!(url.as_str(), "https://example.org/data.xml");
        Ok(Some(
            r#"<data xmlns:m="urn:menu"><m:price>1</m:price>
            <meta http-equiv="Refresh" content="10"/><img src="file:///private"/></data>"#
                .into(),
        ))
    })
    .unwrap();
    assert!(item.refresh_seconds.is_none() && scene.info.title.is_empty());
    let d = Fake::default();
    assert_eq!(
        Active::new(&item, 0, Tick::MAX).step(0, &d).unwrap(),
        Step::Wake(1000)
    );
    assert_eq!(d.starts.borrow().len(), 1);
}

#[test]
fn activation_resolves_sources_clips_and_prefetch_after_state_edits() {
    let xml = r#"<smil xml:base="media/"><head><state><data><slot>0</slot></data></state></head><body>
    <seq repeatCount="2" xml:base="today/">
      <setvalue ref="slot" value="slot+1"/>
      <par>
        <prefetch src="ad-{slot}.webm" dur="100ms"/>
        <video src="ad-{slot}.webm" clipBegin="npt={slot}.25s" clipEnd="{slot+1}.5s" dur="1s"/>
      </par>
    </seq></body></smil>"#;
    let item = playlist::parse(
        xml,
        &Url::parse("https://example.org/show.smil").unwrap(),
        epoch(),
    )
    .unwrap();
    assert!(item.first_resource().is_none());
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for at in [0, 100, 1000, 1100, 2000] {
        for _ in 0..5 {
            if a.step(at, &d).unwrap() != Step::Wake(at) {
                break;
            }
        }
    }
    assert_eq!(d.starts.borrow().len(), 2);
    for (index, (url, clip)) in d.starts.borrow().iter().enumerate() {
        let slot = index + 1;
        assert_eq!(
            url,
            &format!("https://example.org/media/today/ad-{slot}.webm")
        );
        assert_eq!(url, d.prefetches.borrow()[index].as_str());
        assert_eq!(*clip, (slot as Tick) * 1000 + 250);
        assert_eq!(d.media.borrow()[index].1.duration_ms(), Some(1250));
    }
}

#[test]
fn interpolated_refs_infer_media_type_after_expansion_and_respect_explicit_types() {
    use playlist::MediaType::*;
    let item = parse(
        r#"<par>
       <ref src="{'photo.PNG'}" dur="1s"/>
       <ref src="{'notice.st'}" dur="1s"/>
       <ref src="{'audio.wav'}" dur="1s"/>
       <ref src="{'photo.PNG'}" type="video/webm" dur="1s"/>
       <text src="daily-{smil-screenDepth()}.txt" dur="1s"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake::default();
    Active::new(&item, 0, Tick::MAX).step(0, &d).unwrap();
    assert_eq!(
        d.media
            .borrow()
            .iter()
            .map(|(ty, _, text)| (*ty, *text))
            .collect::<Vec<_>>(),
        [
            (Image, false),
            (Text, true),
            (Audio, false),
            (Video, false),
            (Text, true)
        ]
    );
    assert_eq!(
        d.starts.borrow().last().unwrap().0,
        "file:///demo/daily-24.txt"
    );
}

#[test]
fn templates_cannot_switch_remote_data_to_local_files_or_unsupported_schemes() {
    for base in ["file:///display/show.smil", "https://example.org/show.smil"] {
        for value in ["file:///private", "javascript:alert(1)", ""] {
            let (item, _) = playlist::parse_with_state(
                r#"<smil><head><state src="https://example.org/menu.xml"/></head>
                <body><par><img src="{image}" dur="1s"/><prefetch src="{image}" dur="1s"/></par>
                <img src="safe.png" dur="1s"/></body></smil>"#,
                &Url::parse(base).unwrap(),
                epoch(),
                |_| Ok(Some(format!("<data><image>{value}</image></data>").into())),
            )
            .unwrap();
            let d = Fake {
                signage: true,
                ..Default::default()
            };
            let mut a = Active::new(&item, 0, Tick::MAX);
            assert_eq!(a.step(0, &d).unwrap(), Step::Wake(1000));
            assert_eq!(d.failures.get(), 2);
            assert!(d.starts.borrow().is_empty() && d.prefetches.borrow().is_empty());
            assert_eq!(a.step(1000, &d).unwrap(), Step::Wake(2000));
            assert!(d.starts.borrow()[0].0.ends_with("safe.png"));
        }
    }
}

#[test]
fn animation_samples_interpolated_brush_color_and_opacity() {
    let xml = r#"<smil><head><state><data><color>red</color><opacity>50</opacity></data></state></head>
        <body><brush color="{color}" mediaOpacity="{opacity}%" dur="2s">
        <animateColor attributeName="color" to="blue" dur="2s"/>
        <animate attributeName="mediaOpacity" to="1" dur="2s"/>
        </brush></body></smil>"#;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///menu.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    Active::new(&item, 0, Tick::MAX).step(0, &d).unwrap();
    let mut visual = d.last_inline.get().unwrap();
    visual.frozen_time = Some(1000);
    assert_eq!(
        scene.animate(&mut visual).0,
        Some(eframe::egui::Color32::from_rgb(128, 0, 128))
    );
    assert_eq!(visual.region.media_opacity, Some(0.75));
}

#[test]
fn attribute_templates_do_not_change_smil_timing_syntax() {
    for key in ["begin", "dur", "end", "repeatCount"] {
        assert!(parse(&format!(r#"<video src="movie" {key}="{{number}}"/>"#)).is_err());
    }
}

#[test]
fn attribute_values_stay_bound_until_the_next_activation() {
    let xml = r#"<smil><head><state><data><name>first</name></data></state></head>
    <body><par dur="5s">
      <img src="{name}.png" begin="0s;3s" dur="1s" repeatCount="2"/>
      <setvalue ref="name" value="'second'" begin="0.5s"/>
    </par></body></smil>"#;
    let item = playlist::parse(
        xml,
        &Url::parse("https://example.org/menu.smil").unwrap(),
        epoch(),
    )
    .unwrap();
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for at in [0, 500, 1000, 2000, 3000, 4000] {
        for _ in 0..5 {
            if a.step(at, &d).unwrap() != Step::Wake(at) {
                break;
            }
        }
    }
    assert_eq!(
        d.starts
            .borrow()
            .iter()
            .map(|(s, _)| s.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        ["first.png", "first.png", "second.png", "second.png"]
    );
}

#[test]
fn invalid_expanded_clip_keeps_the_next_slot_on_time() {
    let item = parse(
        r#"<video src="clip.webm" clipBegin="{4}s" clipEnd="2s" dur="1s"/>
        <img src="next.png" dur="500ms"/>"#,
    )
    .unwrap();
    let d = Fake {
        signage: true,
        ..Default::default()
    };
    let mut a = Active::new(&item, 0, Tick::MAX);
    assert_eq!(a.step(0, &d).unwrap(), Step::Wake(1000));
    assert_eq!(d.failures.get(), 1);
    assert_eq!(a.step(1000, &d).unwrap(), Step::Wake(1500));
    assert_eq!(
        d.starts.borrow().as_slice(),
        &[("file:///demo/next.png".into(), 0)]
    );
}

#[test]
fn dynamic_link_snapshots_at_area_begin_and_clears_invalid_rebindings() {
    let xml = r##"<smil><head><state><data><pick>#a</pick></data></state></head>
    <body><par dur="4s">
      <brush dur="1s" repeatCount="4"><area begin="200ms" href="{pick}" accesskey="x"/></brush>
      <setvalue begin="500ms" ref="pick" value="'#b'"/>
      <setvalue begin="2100ms" ref="pick" value="'https://example.org/#a'"/>
      <setvalue begin="3100ms" ref="pick" value="'#missing'"/>
      <img id="a" src="a" begin="indefinite" dur="100ms"/>
      <img xml:id="b" src="b" begin="indefinite" dur="100ms"/>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let input = timing::Input::Activate(scene.areas.values().next().unwrap()[0].node);
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    assert_eq!(inputs, [input].into());
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for at in [
        0, 200, 500, 600, 700, 1000, 1200, 1600, 1700, 2000, 2100, 2200, 2600, 3000, 3100, 3200,
        3600,
    ] {
        settle(&mut a, &d, at);
        if at % 1000 == 600 {
            a.input(input, at);
            settle(&mut a, &d, at);
        }
    }
    let starts = d.starts.borrow();
    assert_eq!(
        starts
            .iter()
            .filter(|(s, _)| s.starts_with("file:"))
            .map(|(s, _)| s.as_str())
            .collect::<Vec<_>>(),
        ["file:///a", "file:///b"]
    );
}

#[test]
fn dynamic_link_wrapper_rebinds_only_on_new_starts() {
    let xml = r##"<smil><head><state><data><pick>a</pick></data></state></head>
    <body><par dur="4s">
      <a href="#{pick}" begin="0;3s" dur="1s" repeatCount="3"><brush begin="1s" dur="3s"/><brush begin="2s" dur="2s"/></a>
      <setvalue begin="500ms" ref="pick" value="'b'"/>
      <img id="a" src="a" begin="indefinite" dur="100ms"/>
      <img id="b" src="b" begin="indefinite" dur="100ms"/>
    </par></body></smil>"##;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let input = timing::Input::Activate(scene.areas.values().next().unwrap()[0].node);
    let mut inputs = std::collections::HashSet::new();
    item.inputs(&mut inputs);
    assert_eq!(inputs, [input].into());
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    for at in [0, 500, 1000, 2000] {
        settle(&mut a, &d, at);
    }
    a.input(input, 2100);
    settle(&mut a, &d, 2100);
    assert_eq!(d.starts.borrow().last().unwrap().0, "file:///a");
    settle(&mut a, &d, 3000);
    a.input(input, 3100);
    settle(&mut a, &d, 3100);
    assert_eq!(d.starts.borrow().last().unwrap().0, "file:///b");
}

#[test]
fn dynamic_link_onload_blocks_mixed_and_dynamic_cycles() {
    for href in ["#b", "#{'b'}"] {
        let item=parse(&format!(r##"<par dur="4s">
          <a href="#{{'a'}}" actuate="onLoad"><brush dur="4s"/></a>
          <img id="a" begin="indefinite" src="a" dur="2s"><area href="{href}" actuate="onLoad" begin="1s"/></img>
          <img id="b" begin="indefinite" src="b" dur="2s"><area href="#{{'a'}}" actuate="onLoad"/></img>
        </par>"##)).unwrap();
        let d = Fake::default();
        let mut a = Active::new(&item, 0, Tick::MAX);
        settle(&mut a, &d, 0);
        assert_eq!(d.starts.borrow().last().unwrap().0, "file:///demo/a");
        settle(&mut a, &d, 1000);
        assert_eq!(d.starts.borrow().last().unwrap().0, "file:///demo/b");
    }
    assert!(parse(r##"<par><brush><area href="#{'a'}"/><area actuate="onLoad" href="#missing"/></brush></par>"##).is_err());
}

#[test]
fn interpolated_crop_and_gain_rebind_on_restart() {
    use eframe::egui::{Rect, pos2, vec2};
    let xml = r#"<smil><head>
    <state><data><x>0</x><gain>-20</gain></data></state>
    <layout><region id="wall" panZoom="25%,0,50%,100%"/></layout>
    </head><body><par dur="5s">
    <video src="spot" region="wall" panZoom="{x}%,0,200px,100%" soundLevel="{gain}dB" dur="2s" begin="0;3s">
    <animate attributeName="panZoom" to="50%,0,50%,100%" dur="2s"/>
    </video>
    <setvalue ref="x" value="50" begin="500ms"/>
    <setvalue ref="gain" value="0" begin="500ms"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///wall.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&root, 0, Tick::MAX);
    let uv = |time| {
        let mut visual = d.last_visual.get().unwrap();
        visual.frozen_time = Some(time);
        scene
            .project(
                visual,
                Rect::from_min_size(pos2(0., 0.), vec2(800., 400.)),
                vec2(400., 200.),
            )
            .uv
    };
    settle(&mut a, &d, 0);
    assert_eq!(uv(0).max, pos2(0.5, 1.));
    settle(&mut a, &d, 500);
    assert_eq!(uv(1000).min, pos2(0.25, 0.));
    assert!((d.last_sound.borrow().as_ref().unwrap().gain(1000) - 0.1).abs() < 1e-6);
    settle(&mut a, &d, 2000);
    settle(&mut a, &d, 3000);
    assert_eq!(uv(0).min, pos2(0.5, 0.));
    assert!(
        d.last_sound.borrow().is_none(),
        "unity gain needs no filter"
    );
}

#[test]
fn interpolated_layout_errors_do_not_interrupt_other_media() {
    let root = parse(
        r#"<par dur="1s">
    <video src="v" dur="1s" soundLevel="{-1}%"/>
    <audio src="a" dur="1s" soundAlign="{'middle'}"/>
    <img src="pic" dur="1s" panZoom="0,0,{-2},100%"/>
    <img src="safe" dur="1s" panZoom="{'0,0,100%,100%'}"/>
    </par>"#,
    )
    .unwrap();
    let d = Fake {
        signage: true,
        ..Default::default()
    };
    let mut a = Active::new(&root, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    assert_eq!(d.failures.get(), 3);
    assert_eq!(d.starts.borrow().len(), 1);
    assert_eq!(d.starts.borrow()[0].0, "file:///demo/safe");
}

#[test]
fn state_placement_rebinds_background_clipping_and_hotspots_together() {
    use eframe::egui::{Color32, Rect, pos2, vec2};
    let xml = r#"<smil><head>
      <state><data><x>0</x><shade>red</shade></data></state>
      <layout><root-layout width="800" height="400"/>
      <region left="100" top="50" width="400" height="200"><region id="card" width="125%"/></region>
      </layout></head><body><par dur="4s">
      <brush region="card" color="white" left="{x}%" width="40%" top="{10}%" bottom="{20}%"
        z-index="{x - 1}" backgroundColor="{shade}" backgroundOpacity="{50}%" begin="0;2s" dur="1s">
        <area coords="0,0,50%,100%"/>
      </brush>
      <setvalue ref="x" value="60" begin="500ms"/>
      <setvalue ref="shade" value="'blue'" begin="500ms"/>
      </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///menu.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&root, 0, Tick::MAX);
    let screen = Rect::from_min_size(pos2(0., 0.), vec2(1600., 800.));
    let check = |x: f32, z: i32, color: Color32| {
        let mut visual = d.last_inline.get().unwrap();
        assert_eq!(
            scene.move_media(&mut visual).0,
            Some(color.gamma_multiply(0.5))
        );
        assert_eq!(visual.region.z, z);
        let (bounds, scale) = visual.region.bounds(screen);
        assert_eq!(bounds, Rect::from_min_size(pos2(x, 140.), vec2(400., 280.)));
        assert_eq!(visual.region.clip(screen).right(), (x + 400.).min(1000.));
        assert_eq!(visual.region.canvas(screen), screen);
        let area = &scene.areas[&visual.node][0];
        assert!(area.geometry(bounds, scale, Some(pos2(x + 100., 200.))).1);
        assert!(!area.geometry(bounds, scale, Some(pos2(x + 205., 200.))).1);
        if x > 200. {
            assert!(!area.geometry(bounds, scale, Some(pos2(300., 200.))).1);
        }
    };
    settle(&mut a, &d, 0);
    settle(&mut a, &d, 500);
    check(200., -1, Color32::RED);
    settle(&mut a, &d, 1000);
    settle(&mut a, &d, 2000);
    check(800., 59, Color32::BLUE);
}

#[test]
fn layout_animation_uses_resolved_auto_edges_color_and_depth() {
    use eframe::egui::{Color32, Rect, pos2, vec2};
    let xml = r#"<smil><head><layout><root-layout width="800" height="400"/>
    <region id="r" left="100" width="400"/></layout></head><body>
    <img src="a" region="r" left="{'auto'}" width="{25}%" right="{10}%" height="{50}%"
      bottom="{10}px" backgroundColor="{'blue'}" backgroundOpacity="{0.5}" z-index="{4}" dur="3s">
      <animate attributeName="width" to="75%" dur="2s"/>
      <animateColor attributeName="backgroundColor" to="red" dur="2s"/>
      <animate attributeName="z-index" to="10" dur="2s"/>
    </img></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///menu.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    settle(&mut Active::new(&root, 0, Tick::MAX), &d, 0);
    let mut v = d.last_visual.get().unwrap();
    v.frozen_time = Some(1000);
    scene.stack_level(&mut v);
    assert_eq!(v.region.z, 7);
    let (background, _) = scene.move_media(&mut v);
    assert_eq!(
        background,
        Some(Color32::from_rgb(128, 0, 128).gamma_multiply(0.5))
    );
    let screen = Rect::from_min_size(pos2(0., 0.), vec2(800., 400.));
    assert_eq!(
        v.region.bounds(screen).0,
        Rect::from_min_size(pos2(260., 190.), vec2(200., 200.))
    );
}

#[test]
fn invalid_dynamic_layout_is_isolated_and_unbound_placement_ignored() {
    let xml = r#"<smil><head><layout><region id="r"/></layout></head><body><par dur="2s">
    <img region="r" src="bad" width="{-2}%"/>
    <img region="r" src="bad" backgroundOpacity="{200}%"/>
    <img region="r" src="bad" z-index="{'bad'}"/>
    <img region="r" src="bad" backgroundColor="{'bogus'}"/>
    <img region="absent" src="safe" width="{-2}%" z-index="{'bad'}"/>
    </par></body></smil>"#;
    let root = playlist::parse(xml, &Url::parse("file:///menu.smil").unwrap(), epoch()).unwrap();
    let d = Fake {
        signage: true,
        ..Default::default()
    };
    settle(&mut Active::new(&root, 0, Tick::MAX), &d, 0);
    assert_eq!(d.failures.get(), 4);
    assert_eq!(d.starts.borrow().len(), 1);
    assert_eq!(d.starts.borrow()[0].0, "file:///safe");
}

fn ticker_playlist(attributes: &str, body: &str) -> playlist::Item {
    let xml = format!(r#"<smil><head>
    <layout><root-layout width="800" height="400"/><region id="panel"/></layout>
    <state><data><span>25</span></data></state></head>
    <body>{}</body></smil>"#,body.replace("$ticker",&format!(r#"<smilText id="crawl" region="panel" textConceal="both" textRate="100" {attributes}>News</smilText>"#)));
    playlist::parse(&xml, &Url::parse("file:///sign.smil").unwrap(), epoch()).unwrap()
}

fn ticker_duration(attributes: &str) -> Tick {
    let item = ticker_playlist(attributes, "$ticker");
    let d = Fake::default();
    let mut a = Active::new(&item, 0, Tick::MAX);
    let Step::Wake(end) = settle(&mut a, &d, 0) else {
        panic!()
    };
    assert_eq!(settle(&mut a, &d, end), Step::Done(end));
    end
}

#[test]
fn moving_caption_duration_matches_the_resolved_panel() {
    for (mode, axis) in [("crawl", "width"), ("scroll", "height")] {
        let static_size = ticker_duration(&format!(r#"textMode="{mode}" {axis}="25%""#));
        assert_eq!(
            ticker_duration(&format!(r#"textMode="{mode}" {axis}="{{span}}%""#)),
            static_size
        );
        assert_eq!(
            ticker_duration(&format!(r#"textMode="{mode}" {axis}="{{span}}%" dur="3s""#)),
            3000
        );
        assert_eq!(
            ticker_duration(&format!(
                r#"textMode="{mode}" {axis}="{{span}}%" max="500ms""#
            )),
            500
        );
    }
}

#[test]
fn measured_crawl_repeats_keep_their_extent_and_restarts_remeasure() {
    let period = ticker_duration(r#"textMode="crawl" width="25%""#);
    assert!((2000..4000).contains(&period));
    let root = ticker_playlist(
        r#"textMode="crawl" width="{span}%" begin="0;10s" repeatCount="1.5""#,
        r#"<par>$ticker<setvalue begin="100ms" ref="span" value="50"/></par>"#,
    );
    let d = Fake::default();
    let mut a = Active::new(&root, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(100));
    assert_eq!(settle(&mut a, &d, 100), Step::Wake(period));
    let first_end = period * 3 / 2;
    assert_eq!(settle(&mut a, &d, period), Step::Wake(first_end));
    assert_eq!(d.last_inline.get().unwrap().region.logical_size().x, 200.);
    assert_eq!(settle(&mut a, &d, first_end), Step::Wake(10000));
    let longer = period + 2000;
    assert_eq!(settle(&mut a, &d, 10000), Step::Wake(10000 + longer));
    assert_eq!(d.last_inline.get().unwrap().region.logical_size().x, 400.);
    let last = 10000 + longer * 3 / 2;
    assert_eq!(settle(&mut a, &d, last), Step::Done(last));
}

#[test]
fn measured_crawl_late_join_and_syncbase_use_actual_deadline() {
    let period = ticker_duration(r#"textMode="crawl" width="25%""#);
    let root = ticker_playlist(
        r#"textMode="crawl" width="{span}%" repeatCount="3""#,
        r#"<par><img src="early" begin="crawl.end-250ms" dur="1s"/>$ticker</par>"#,
    );
    let d = Fake::default();
    let mut a = Active::new(&root, 0, Tick::MAX);
    let join = period * 2 + 123;
    let early = period * 3 - 250;
    assert_eq!(settle(&mut a, &d, join), Step::Wake(early));
    let v = d.last_inline.get().unwrap();
    assert_eq!(v.simple_offset, 123);
    assert_eq!(v.duration, period * 3);
    assert_eq!(settle(&mut a, &d, early), Step::Wake(period * 3));
    assert_eq!(d.starts.borrow()[0], ("file:///early".into(), 0));
    let seq = ticker_playlist(
        r#"textMode="crawl" width="{span}%""#,
        r#"$ticker<img src="next" dur="2s"/>"#,
    );
    let d = Fake::default();
    let mut a = Active::new(&seq, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, period + 150), Step::Wake(period + 2000));
    assert!(d.last_inline.get().is_none());
    assert_eq!(d.starts.borrow()[0], ("file:///next".into(), 150));
}

#[test]
fn audio_fades_cross_on_the_active_clock_without_extending_frozen_sound() {
    let xml = r#"<smil><head>
    <transition id="fade" type="audioFade" subtype="fade" dur="1s"/>
    <transition id="both" type="audioVisualFade" subtype="fadeFromColor" fadeColor="red" dur="1s"/>
    </head><body><par dur="7s">
    <video id="a" src="a" dur="2s" repeatCount="1.5" fill="freeze" transIn="fade" transOut="fade"/>
    <video src="b" begin="a.end-1s" dur="3s" transIn="both"/>
    </par></body></smil>"#;
    let root = playlist::parse(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&root, 0, Tick::MAX);
    settle(&mut a, &d, 500);
    let first = d.last_visual.get().unwrap();
    let outgoing = d.last_sound.borrow().clone().unwrap();
    assert_eq!(first.duration, 7000);
    assert_eq!(first.active_duration, 3000);
    assert_eq!(first.effects.entrance_duration(), None);
    assert_eq!(first.effects.at(500, 7000).opacity, 1.);
    assert_eq!(outgoing.level_at(500, 0, first.active_duration), 0.5);
    settle(&mut a, &d, 2000);
    let incoming = d.last_sound.borrow().clone().unwrap();
    let second = d.last_visual.get().unwrap();
    assert_eq!(d.starts.borrow().last().unwrap().0, "file:///b");
    for t in [0, 125, 500, 750, 999] {
        let out = outgoing.level_at(t, 2000, first.active_duration);
        let level = incoming.level_at(t, 0, second.active_duration);
        let draw = second.effects.at(t, second.duration);
        assert!((out + level - 1.).abs() < 1e-6);
        assert!((level - t as f64 / 1000.).abs() < 1e-6);
        assert_eq!(level, f64::from(draw.opacity));
        assert_eq!(draw.color, Some(eframe::egui::Color32::RED));
    }
}

#[test]
fn inline_audio_visual_fade_overrides_shorthand_and_releases_to_animated_volume() {
    let xml = r#"<smil><head><transition id="fade" type="audioVisualFade" dur="2s"/></head>
    <body><video src="movie" dur="3s" soundLevel="50%" transIn="fade">
    <set attributeName="soundLevel" begin="500ms" dur="1s" to="25%"/>
    <transitionFilter type="audioVisualFade" begin="500ms" dur="1s" mode="out" values="0;0.25;1"/>
    </video></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    settle(&mut Active::new(&root, 0, Tick::MAX), &d, 0);
    let sound = d.last_sound.borrow().clone().unwrap();
    for (time, opacity, level) in [
        (250, 0.125, 0.5),
        (500, 1., 0.25),
        (1000, 0.75, 0.25),
        (1500, 0.75, 0.5),
    ] {
        let mut visual = d.last_visual.get().unwrap();
        visual.frozen_time = Some(time);
        visual.offset = time;
        visual.paused = Some((Pause::Show, visual.started));
        assert_eq!(scene.animate(&mut visual).2.opacity, opacity);
        assert!((sound.level_at(time, 0, 3000) - f64::from(opacity) * level).abs() < 1e-6);
    }
    assert!(parse(r#"<brush dur="1s"><transitionFilter type="audioFade"/></brush>"#).is_err());
}

#[test]
fn targeted_tracks_use_parent_time_and_publish_their_own_end() {
    let xml = r#"<smil><body><par>
        <animateColor id="tint" targetElement="tile" attributeName="color"
          from="red" to="blue" dur="2s" fill="freeze"/>
        <brush xml:id="tile" begin="1s" dur="2s" color="white">
           <set targetElement="tile" attributeName="mediaOpacity" to="50%" dur="1s"/>
        </brush>
        <set targetElement="tile" attributeName="mediaOpacity" begin="1s" dur="500ms" to="25%"/>
        <img src="next" begin="tint.end" dur="1s"/>
    </par></body></smil>"#;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    settle(&mut active, &d, 0);
    assert!(d.last_inline.get().is_none());
    settle(&mut active, &d, 1000);
    use eframe::egui::Color32;
    for (time, color, opacity) in [
        (0, Color32::from_rgb(128, 0, 128), 0.25),
        (500, Color32::from_rgb(64, 0, 191), 0.5),
        (1100, Color32::BLUE, 1.),
    ] {
        let mut v = d.last_inline.get().unwrap();
        v.frozen_time = Some(time);
        assert_eq!(scene.animate(&mut v).0, Some(color));
        assert_eq!(v.region.media_opacity.unwrap_or(1.), opacity);
    }
    settle(&mut active, &d, 1999);
    assert!(d.starts.borrow().is_empty());
    settle(&mut active, &d, 2000);
    assert_eq!(d.starts.borrow().len(), 1);
    assert!(matches!(settle(&mut active, &d, 3000), Step::Done(3000)));
}

#[test]
fn legacy_animation_tracks_follow_a_measured_end_and_continue_on_held_frames() {
    let xml = r#"<smil><body><par>
      <video id="clip" src="movie" fill="freeze"/>
      <animate targetElement="clip" attributeName="mediaOpacity" from="0" to="1"
          begin="200ms" end="id(clip)(end)" dur="5s" repeat="2"/>
    </par></body></smil>"#;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    settle(&mut Active::new(&item, 0, Tick::MAX), &d, 0);
    for (now, opacity) in [
        (600, Some(0.5)),
        (1100, Some(1.)),
        (1600, Some(0.5)),
        (2000, Some(1.)),
    ] {
        let mut v = d.last_visual.get().unwrap();
        v.measure_duration(1000);
        v.paused = Some((
            Pause::Show,
            v.started + std::time::Duration::from_millis(now),
        ));
        if now >= 1000 {
            v.frozen_time = Some(1000);
        }
        scene.animate(&mut v);
        assert_eq!(v.region.media_opacity, opacity, "at {now}");
    }
}

#[test]
fn legacy_sibling_effects_use_parent_delay_and_per_copy_end() {
    let xml = r#"<smil><body><par>
      <video id="ad" src="clip" begin="100ms" dur="3s"/>
      <transitionFilter id="fade" targetElement="ad" type="audioVisualFade" begin="200ms" dur="1s" end="1s" repeat="2"/>
      <animateMotion targetElement="ad" begin="200ms" end="1s" dur="1s" path="M0 0 h200" repeat="2"/>
      <set targetElement="ad" attributeName="soundLevel" to="50%" begin="200ms" end="1s" repeat="2"/>
      <brush begin="fade.end" dur="200ms"/>
    </par></body></smil>"#;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    for (now, alpha, gain, left) in [
        (600, 0.5, 0.25, 100.),
        (1100, 1., 1., 0.),
        (1200, 0., 0., 0.),
        (1600, 0.5, 0.25, 100.),
        (2000, 1., 1., 0.),
    ] {
        let d = Fake::default();
        settle(&mut Active::new(&item, 0, Tick::MAX), &d, now);
        let mut visual = d.last_visual.get().unwrap();
        visual.paused = Some((Pause::Show, visual.started));
        scene.move_media(&mut visual);
        let rect = eframe::egui::Rect::from_min_size(
            eframe::egui::Pos2::ZERO,
            eframe::egui::vec2(960., 540.),
        );
        assert_eq!(visual.region.bounds(rect).0.left(), left, "motion at {now}");
        assert_eq!(scene.animate(&mut visual).2.opacity, alpha, "fade at {now}");
        let sound = d.last_sound.borrow().clone().unwrap();
        assert!(
            (sound.level_at(now - 100, 0, 3000) - gain).abs() < 1e-6,
            "level at {now}"
        );
        assert_eq!(d.last_inline.get().is_some(), now == 2000);
    }
}

#[test]
fn targeted_filter_motion_and_volume_share_the_parallel_clock() {
    let xml = r#"<smil><body><par>
      <transitionFilter type="audioVisualFade" targetElement="ad" begin="500ms" dur="2s"/>
      <video id="ad" src="clip" begin="1s" dur="3s"/>
      <animateMotion targetElement="ad" path="M0 0 h200" dur="3s"/>
      <set targetElement="ad" attributeName="soundLevel" to="50%" begin="1500ms" dur="1s"/>
    </par></body></smil>"#;
    let (item, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    settle(&mut Active::new(&item, 0, Tick::MAX), &d, 1000);
    let mut v = d.last_visual.get().unwrap();
    v.frozen_time = Some(500);
    scene.move_media(&mut v);
    assert_eq!(
        v.region
            .bounds(eframe::egui::Rect::from_min_size(
                eframe::egui::Pos2::ZERO,
                eframe::egui::vec2(960., 540.)
            ))
            .0
            .left(),
        100.
    );
    assert_eq!(scene.animate(&mut v).2.opacity, 0.5);
    let sound = d.last_sound.borrow().clone().unwrap();
    assert!((sound.level_at(500, 0, 3000) - 0.25).abs() < 1e-6);
    assert!((sound.level_at(1500, 0, 3000) - 1.).abs() < 1e-6);
}

#[test]
fn targeted_animation_end_is_visible_to_nested_groups() {
    let item=parse(r#"<par>
        <brush id="b" color="black" dur="500ms"/>
        <set id="flash" targetElement="b" attributeName="color" to="red" dur="200ms" repeatCount="3"/>
        <par><img src="follow" begin="flash.end" dur="1s"/></par>
    </par>"#).unwrap();
    let d = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    for t in [0, 200, 400, 500, 599] {
        settle(&mut active, &d, t);
        assert!(d.starts.borrow().is_empty());
    }
    settle(&mut active, &d, 600);
    assert_eq!(d.starts.borrow().len(), 1);
    assert!(matches!(settle(&mut active, &d, 1600), Step::Done(1600)));
}

#[test]
fn targeted_animation_checks_clocks_and_does_not_retarget_missing_ids() {
    let effect = r#"<set targetElement="b" attributeName="color" to="red" dur="1s"/>"#;
    for target in [
        r#"<par><brush id="b"/></par>"#,
        r#"<brush id="b" begin="indefinite"/>"#,
    ] {
        assert!(parse(&format!("<par>{target}{effect}</par>")).is_err());
    }
    let item = parse(&format!("<par>{effect}<audio src='ad' dur='500ms'/></par>")).unwrap();
    let d = Fake::default();
    let mut active = Active::new(&item, 0, Tick::MAX);
    settle(&mut active, &d, 0);
    assert!(matches!(settle(&mut active, &d, 500), Step::Wake(1000)));
    assert!(matches!(settle(&mut active, &d, 1000), Step::Done(1000)));
}

#[test]
fn parallel_and_nested_tracks_merge_by_actual_start_on_each_iteration() {
    let xml = r#"<smil><body><par>
      <set targetElement="b" attributeName="mediaOpacity" begin="250ms" dur="4s" to="10%"/>
      <brush id="b" begin="250ms" dur="1s" repeatCount="2.5">
        <set attributeName="mediaOpacity" dur="400ms" to="25%"/>
        <animate attributeName="mediaOpacity" begin="50ms" dur="100ms" by="10%"/>
      </brush>
      <set targetElement="b" attributeName="mediaOpacity" begin="500ms" dur="2s" to="50%"/>
      <set targetElement="b" attributeName="mediaOpacity" begin="2250ms" dur="250ms" to="75%"/>
      <animateColor targetElement="b" attributeName="color" from="black" to="white" dur="4s"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    for (ms, expected) in [
        (250, 0.25),
        (350, 0.30),
        (500, 0.50),
        (1250, 0.25),
        (1350, 0.3),
        (1650, 0.5),
        (2250, 0.75),
        (2350, 0.8),
        (2500, 0.25),
        (2650, 0.1),
    ] {
        let d = Fake::default();
        settle(&mut Active::new(&root, 0, Tick::MAX), &d, ms);
        let mut v = d.last_inline.get().unwrap();
        v.paused = Some((Pause::Show, v.started));
        assert_eq!(v.simple_time(), (ms - 250) % 1000);
        let (color, _, _) = scene.animate(&mut v);
        assert_eq!(
            color.unwrap().r(),
            (255. * ms as f32 / 4000.).round() as u8,
            "{ms}"
        );
        assert!(
            (v.region.media_opacity.unwrap() - expected).abs() < 1e-5,
            "{ms}"
        );
    }
}

#[test]
fn natural_loops_keep_sibling_filters_and_audio_on_parent_time() {
    let xml = r#"<smil><body><par>
      <video id="ad" src="a" repeatCount="3">
        <transitionFilter type="audioVisualFade" dur="250ms"/>
      </video>
      <transitionFilter targetElement="ad" type="audioVisualFade" begin="500ms" dur="2s" repeatCount="2"/>
      <set targetElement="ad" attributeName="soundLevel" to="50%" begin="1s" dur="3s"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    let mut a = Active::new(&root, 0, Tick::MAX);
    settle(&mut a, &d, 0);
    for (start, p) in [(1500, 0.75), (2750, 0.375)] {
        d.eof.set(true);
        assert_eq!(a.step(start, &d).unwrap(), Step::Wake(start));
        d.eof.set(false);
        settle(&mut a, &d, start);
        let sound = d.last_sound.borrow().clone().unwrap();
        for (ms, alpha) in [(125, 0.5), (500, p)] {
            let mut v = d.last_visual.get().unwrap();
            assert_eq!(v.offset, start);
            v.paused = Some((
                Pause::Show,
                v.started + std::time::Duration::from_millis(ms),
            ));
            assert_eq!(scene.animate(&mut v).2.opacity, alpha);
            assert!(
                (sound.level_at(ms as i64, start, Tick::MAX) - 0.5 * f64::from(alpha)).abs() < 1e-6
            );
        }
    }
}

#[test]
fn held_brush_keeps_group_motion_and_freezes_nested_effects() {
    let xml = r#"<smil><body><par>
      <brush id="tile" dur="1s" fill="freeze">
        <animate attributeName="mediaOpacity" from="0" to="1" dur="2s"/>
      </brush>
      <animateColor targetElement="tile" attributeName="color" begin="1500ms" from="red" to="blue" dur="1s"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    settle(&mut Active::new(&root, 0, Tick::MAX), &d, 0);
    for (ms, red, wake) in [
        (1000, Some(0), Some(500)),
        (2000, Some(128), Some(0)),
        (2600, Some(0), None),
    ] {
        let mut v = d.last_inline.get().unwrap();
        v.frozen_time = Some(1000);
        v.paused = Some((
            Pause::Show,
            v.started + std::time::Duration::from_millis(ms),
        ));
        let (color, next, _) = scene.animate(&mut v);
        assert_eq!(color.map(|c| c.r()), red);
        assert_eq!(v.region.media_opacity, Some(0.5));
        assert_eq!(next, wake);
    }
}

#[test]
fn animation_syncbases_resolve_forward_chains_active_end_and_early_cutoff() {
    let xml = r#"<smil><body><par>
      <animate id="fade" targetElement="ad" attributeName="mediaOpacity" from="1" to="0"
               begin="ad.end-1s" end="ad.end-250ms" dur="1s" fill="freeze"/>
      <set targetElement="ad" attributeName="mediaOpacity" begin="fade.end" dur="100ms" to="10%"/>
      <img id="ad" src="card" begin="lead.end+250ms" dur="2s" repeatCount="1.5" max="2500ms"/>
      <brush id="lead" dur="500ms" min="750ms"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    for (ms, expected) in [
        (1000, 1.),
        (2500, 1.),
        (3000, 0.5),
        (3250, 0.1),
        (3350, 0.25),
    ] {
        let d = Fake::default();
        settle(&mut Active::new(&root, 0, Tick::MAX), &d, ms);
        let mut v = d.last_visual.get().unwrap();
        v.paused = Some((Pause::Show, v.started));
        assert_eq!(v.offset, ms - 1000);
        scene.animate(&mut v);
        assert_eq!(v.region.media_opacity, Some(expected), "{ms}");
    }
}

#[test]
fn parallel_effects_follow_wallclock_and_retriggered_targets() {
    for start in ["wallclock(2025-03-02T13:00:01Z)", "accesskey(x)", "1s;4s"] {
        let xml = format!(
            r#"<smil><body><par dur="10s">
          <transitionFilter targetElement="ad" type="audioVisualFade" begin="ad.begin+250ms" dur="1s"/>
          <video id="ad" src="clip" begin="{start}" dur="1500ms"/>
          <set targetElement="ad" attributeName="soundLevel" begin="ad.begin" end="ad.end-500ms" to="50%"/>
        </par></body></smil>"#
        );
        let (root, scene) =
            playlist::parse_scene(&xml, &Url::parse("file:///show.smil").unwrap(), epoch())
                .unwrap();
        let d = Fake::default();
        let mut a = Active::new(&root, 0, Tick::MAX);
        settle(&mut a, &d, 0);
        for at in [1000, 4000] {
            if start == "accesskey(x)" {
                a.input(timing::Input::Key('x'), at);
            } else if at > 1000 && start.starts_with("wallclock") {
                break;
            }
            settle(&mut a, &d, at);
            let mut v = d.last_visual.take().unwrap();
            v.paused = Some((
                Pause::Show,
                v.started + std::time::Duration::from_millis(750),
            ));
            assert_eq!(scene.animate(&mut v).2.opacity, 0.5);
            let sound = d.last_sound.borrow().clone().unwrap();
            assert!((sound.level_at(750, 0, 1500) - 0.25).abs() < 1e-6);
            assert_eq!(sound.level_at(1250, 0, 1500), 1.);
            settle(&mut a, &d, at + 1500);
        }
    }
}

#[test]
fn dependent_animation_wins_ties_and_uses_parent_cutoff() {
    let xml = r#"<smil><body><par dur="2s">
       <brush id="b" dur="10s"/>
       <set targetElement="b" attributeName="color" begin="base.begin" dur="500ms" to="red"/>
       <set id="base" targetElement="b" attributeName="color" begin="b.end-1s" dur="1s" to="blue"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    settle(&mut Active::new(&root, 0, Tick::MAX), &d, 0);
    use eframe::egui::Color32;
    for (t, color) in [
        (999, Color32::TRANSPARENT),
        (1000, Color32::RED),
        (1500, Color32::BLUE),
    ] {
        let mut v = d.last_inline.get().unwrap();
        v.paused = Some((Pause::Show, v.started + std::time::Duration::from_millis(t)));
        assert_eq!(scene.animate(&mut v).0, Some(color));
    }
}

#[test]
fn independent_wallclock_effect_and_target_share_document_time_on_late_join() {
    let xml = r#"<smil><body><par begin="500ms">
        <animate targetElement="b" attributeName="mediaOpacity" from="0" to="1"
            begin="wallclock(2025-03-02T07:00:01.250-06:00)" dur="1s"/>
        <brush id="b" begin="wallclock(2025-03-02T13:00:01Z)" dur="2s"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    settle(&mut Active::new(&root, 0, Tick::MAX), &d, 1750);
    let mut v = d.last_inline.get().unwrap();
    v.paused = Some((Pause::Show, v.started));
    scene.animate(&mut v);
    assert_eq!(v.region.media_opacity, Some(0.5));
}

#[test]
fn unrelated_effect_clocks_and_multiple_starts_are_not_guessed() {
    for timing in [r#"begin="accesskey(k)""#, r#"begin="a.begin;a.begin+1s""#] {
        let body = format!(
            r#"<par><audio id="a" src="music"/>
            <set targetElement="a" attributeName="soundLevel" to="50%" {timing}/></par>"#
        );
        assert!(parse(&body).is_err(), "{timing}");
    }
}

#[test]
fn measured_exit_merges_nested_and_parallel_tracks_and_keeps_fill_separate() {
    let xml = r#"<smil><body><par dur="8s">
      <video id="clip" src="movie" fill="freeze">
        <set attributeName="mediaOpacity" begin="2200ms" dur="200ms" to="25%"/>
      </video>
      <animate id="dim" targetElement="clip" attributeName="mediaOpacity" begin="clip.end-1s" end="clip.end" dur="1s" from="1" to="0" fill="freeze"/>
      <set targetElement="clip" attributeName="mediaOpacity" begin="clip.begin+2500ms" dur="250ms" to="75%"/>
      <transitionFilter targetElement="clip" type="fade" mode="out" begin="dim.begin+500ms" dur="500ms" fill="freeze"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake {
        forecast: Some(3000),
        ..Default::default()
    };
    let mut a = Active::new(&root, 0, Tick::MAX);
    assert_eq!(settle(&mut a, &d, 0), Step::Wake(2000));
    let mut v = d.last_visual.get().unwrap();
    v.measure_duration(3000);
    assert_eq!((v.active_duration, v.duration), (3000, 8000));
    for (ms, expected, fade) in [
        (2100, 0.9, 1.),
        (2300, 0.25, 1.),
        (2400, 0.6, 1.),
        (2600, 0.75, 0.8),
        (2875, 0.125, 0.25),
        (3500, 0., 0.),
    ] {
        let mut frame = v;
        frame.paused = Some((
            Pause::Show,
            v.started + std::time::Duration::from_millis(ms),
        ));
        if ms > 3000 {
            frame.frozen_time = Some(3000);
        }
        let (_, _, draw) = scene.animate(&mut frame);
        assert!(
            (frame.region.media_opacity.unwrap() - expected).abs() < 1e-5,
            "{ms}"
        );
        assert!((draw.opacity - fade).abs() < 1e-5, "{ms}");
    }
}

#[test]
fn unknown_media_end_waits_for_measurement_and_freezes_at_fractional_progress() {
    let xml = r#"<smil><body><par>
      <video id="clip" src="movie" min="2s"/>
      <animate targetElement="clip" attributeName="mediaOpacity" begin="clip.begin" end="clip.end-500ms" dur="4s" from="0" to="1" fill="freeze"/>
      <transitionFilter targetElement="clip" type="fade" begin="clip.end-1s" dur="1s"/>
    </par></body></smil>"#;
    let (root, scene) =
        playlist::parse_scene(xml, &Url::parse("file:///show.smil").unwrap(), epoch()).unwrap();
    let d = Fake::default();
    settle(&mut Active::new(&root, 0, Tick::MAX), &d, 0);
    let v = d.last_visual.get().unwrap();
    for (duration, ms, opacity, fade) in [
        (None, 1750, 0.4375, 1.),
        (Some(1800), 1750, 0.375, 0.75),
        (Some(3000), 2750, 0.625, 0.75),
    ] {
        let mut frame = v;
        if let Some(duration) = duration {
            frame.measure_duration(duration);
        }
        frame.paused = Some((
            Pause::Show,
            v.started + std::time::Duration::from_millis(ms),
        ));
        let (_, _, draw) = scene.animate(&mut frame);
        assert_eq!(frame.region.media_opacity, Some(opacity));
        assert_eq!(draw.opacity, fade);
    }
}

#[test]
fn manual_checks_coalesce_and_wake_a_waiting_scheduler() {
    let (wake, rx) = std::sync::mpsc::sync_channel(1);
    let reload = Reload {
        pending: AtomicBool::new(false),
        wake,
    };
    reload.listen(&b"ignored"[..]);
    assert!(rx.try_recv().is_err());
    reload.listen(&b"RRR"[..]);
    reload.request();
    assert_eq!(rx.try_iter().count(), 1);
    assert!(reload.pending.swap(false, Ordering::AcqRel));
    reload.wake.try_send(()).unwrap();
    reload.request();
    assert!(reload.pending.load(Ordering::Acquire));
}
