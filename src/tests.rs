use super::*;
use player::{Decoder, Playback};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use timing::{Tick, Time};

#[derive(Default)]
struct Fake {
    starts: RefCell<Vec<(String, Tick)>>,
    eof: Rc<Cell<bool>>,
}
struct Handle(Rc<Cell<bool>>);
impl Playback for Handle {
    fn finished(&mut self) -> Result<bool> {
        Ok(self.0.get())
    }
}
impl Decoder for Fake {
    fn prefetch(&self, _: &Url) -> Result<Box<dyn Playback>> {
        Ok(Box::new(Handle(self.eof.clone())))
    }
    fn failed(&self, err: anyhow::Error) {
        panic!("{err:#}");
    }
    fn start(
        &self,
        src: &Url,
        seek: Tick,
        _: Option<Tick>,
        _: playlist::MediaType,
        _: crate::layout::Region,
    ) -> Result<Box<dyn Playback>> {
        self.starts.borrow_mut().push((src.to_string(), seek));
        Ok(Box::new(Handle(self.eof.clone())))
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
    let (xml, base) = source::load(OsStr::new(&format!("{origin}/start")), &cache, false).unwrap();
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
      <body><par><img region="left" dur="5s" src="a"/><video region="right" src="b"/></par></body>
    </smil>"#;
    let base = Url::parse("file:///show.smil").unwrap();
    let root = playlist::parse(xml, &base, epoch()).unwrap();
    let playlist::Kind::Seq(body) = root.kind else {
        panic!()
    };
    let playlist::Kind::Par(children) = &body[0].kind else {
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
    assert_eq!(right.left(), left.right());
    assert_eq!(cropped.size(), vec2(800., 400.));
    assert!(region(1).z > region(0).z);
    assert!(
        playlist::parse(
            &xml.replace("region=\"right\"", "region=\"missing\""),
            &base,
            epoch()
        )
        .is_err()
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
