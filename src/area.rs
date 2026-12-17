//! Timed spatial anchors in the media's scaled, uncropped display coordinates.
use crate::playlist::Restart;
use crate::timing::{DurationSpec, Tick, clock};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{Pos2, Rect, Vec2, vec2};
use roxmltree::{Node, NodeId};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Length {
    Px(f32),
    Percent(f32),
}
impl Length {
    fn parse(s: &str) -> Result<Self> {
        let raw = s.trim();
        let percent = raw.strip_suffix('%');
        let v = percent
            .or_else(|| raw.strip_suffix("px"))
            .unwrap_or(raw)
            .parse::<f32>()?;
        ensure!(
            v.is_finite() && v.abs() <= 1_000_000.,
            "invalid area coordinate"
        );
        Ok(if percent.is_some() {
            Self::Percent(v / 100.)
        } else {
            Self::Px(v)
        })
    }
    fn resolve(self, size: f32, scale: f32) -> f32 {
        match self {
            Self::Px(v) => v * scale,
            Self::Percent(v) => size * v,
        }
    }
}

enum Shape {
    All,
    Rect,
    Circle,
    Polygon,
}

pub struct Area {
    pub node: NodeId,
    pub nohref: bool,
    pub key: Option<char>,
    pub tab: u16,
    pub automatic: bool,
    pub windows: Windows,
    parent_clock: bool,
    shape: Shape,
    coords: Vec<Length>,
}

pub fn is_area(n: Node) -> bool {
    n.has_tag_name("area") || n.has_tag_name("anchor")
}

pub type Windows = Arc<[(Tick, Tick)]>;
type Intervals<'a> = HashMap<&'a str, Windows>;
const MAX_INSTANCES: usize = 8192;

fn offsets(value: &str, intervals: &Intervals, budget: &mut usize) -> Result<Vec<Tick>> {
    let mut times = Vec::new();
    let mut insert = |time| -> Result<()> {
        *budget = budget
            .checked_sub(1)
            .context("too many link timing instances")?;
        times.push(time);
        Ok(())
    };
    'values: for v in crate::timing::values(value).map(str::trim) {
        for marker in [".begin", ".end"] {
            let Some((id, tail)) = v.rsplit_once(marker) else {
                continue;
            };
            let source = intervals
                .get(id)
                .context("area timing needs an earlier sibling")?;
            let tail = tail.trim();
            let delta = if tail.is_empty() {
                0
            } else {
                ensure!(tail.starts_with(['+', '-']), "invalid area timing offset");
                let amount = clock(tail[1..].trim())?;
                if tail.starts_with('-') {
                    -amount
                } else {
                    amount
                }
            };
            for &(begin, end) in source.iter() {
                let base = if marker == ".begin" { begin } else { end };
                if base != Tick::MAX {
                    insert(base.saturating_add(delta))?;
                }
            }
            continue 'values;
        }
        insert(if v == "indefinite" {
            Tick::MAX
        } else {
            clock(v)?
        })?;
    }
    times.sort_unstable();
    times.dedup();
    Ok(times)
}

pub fn dynamic(n: Node) -> bool {
    n.attribute("href")
        .is_some_and(crate::state::template::dynamic)
}

pub fn destination<'a>(n: Node<'a, '_>) -> Result<Option<&'a str>> {
    n.attribute("href")
        .filter(|_| !dynamic(n))
        .map(|value| {
            value
                .strip_prefix('#')
                .filter(|id| !id.is_empty())
                .context("links require a local #target")
        })
        .transpose()
}

fn controls(n: Node) -> Result<(Option<char>, u16)> {
    let key = n
        .attribute("accesskey")
        .map(|s| {
            let mut chars = s.chars();
            let key = chars.next().context("empty link accesskey")?;
            ensure!(
                chars.next().is_none(),
                "link accesskey requires one character"
            );
            Ok::<_, anyhow::Error>(key)
        })
        .transpose()?;
    let tab = n.attribute("tabindex").unwrap_or("0").parse()?;

    Ok((key, tab))
}

fn automatic(n: Node) -> Result<bool> {
    match n.attribute("actuate").unwrap_or("onRequest") {
        "onRequest" => Ok(false),
        "onLoad" if n.has_attribute("href") => Ok(true),
        _ => bail!("expected onRequest or onLoad with a destination"),
    }
}

pub fn timed(n: Node) -> bool {
    [
        "begin",
        "dur",
        "end",
        "min",
        "max",
        "repeatCount",
        "repeatDur",
    ]
    .iter()
    .any(|key| n.has_attribute(*key))
}

// Compile scheduled intervals once. Repeat iterations extend one activation,
// whereas a new begin can restart it and re-evaluate a dynamic destination.
fn windows(n: Node, intervals: &Intervals, budget: &mut usize) -> Result<Windows> {
    let starts = offsets(n.attribute("begin").unwrap_or("0"), intervals, budget)?;
    let ends = offsets(
        n.attribute("end").unwrap_or("indefinite"),
        intervals,
        budget,
    )?;
    let duration = DurationSpec::parse(n)?;
    let restart = crate::playlist::restart(n)?;
    let mut result: Vec<(Tick, Tick)> = Vec::new();
    let mut ends = ends.into_iter().peekable();
    for begin in starts.into_iter().take_while(|&t| t < Tick::MAX) {
        if let Some((_, previous)) = result.last_mut() {
            match restart {
                Restart::Never => break,
                Restart::WhenNotActive if begin < *previous => continue,
                _ => {}
            }
            if *previous == begin && ends.peek() == Some(&begin) {
                ends.next();
            }
            *previous = (*previous).min(begin);
        }
        while ends.peek().is_some_and(|&end| end < begin) {
            ends.next();
        }
        let Some(&end) = ends.peek() else { break };
        let available = if end == Tick::MAX {
            Tick::MAX
        } else {
            end.saturating_sub(begin)
        };
        let span = duration.link_span(available);
        result.push((
            begin,
            if span == Tick::MAX {
                Tick::MAX
            } else {
                begin.saturating_add(span)
            },
        ));
    }
    Ok(result.into())
}

pub fn wrapper_windows(n: Node) -> Result<Windows> {
    let mut budget = MAX_INSTANCES;
    windows(n, &Intervals::new(), &mut budget)
}

pub fn validate_link(n: Node) -> Result<()> {
    crate::playlist::attributes(
        n,
        &[
            "href",
            "accesskey",
            "tabindex",
            "alt",
            "title",
            "actuate",
            "begin",
            "dur",
            "repeatCount",
            "repeatDur",
            "end",
            "fill",
        ],
    )?;
    ensure!(
        !n.ancestors().skip(1).any(|a| a.has_tag_name("a")),
        "nested links are invalid"
    );
    ensure!(n.has_attribute("href"), "a link requires href");
    destination(n)?;
    controls(n)?;
    automatic(n)?;
    if timed(n) {
        ensure!(
            n.parent_element().is_some_and(|p| p.has_tag_name("par")),
            "timed links require a direct par parent"
        );
        wrapper_windows(n)?;
    }
    ensure!(
        n.attribute("fill").unwrap_or("auto") == "auto",
        "link fill must be auto"
    );
    Ok(())
}

impl Area {
    pub fn temporal(&self) -> bool {
        self.coords.is_empty()
    }

    pub fn enclosing(media: Node, cache: &mut HashMap<NodeId, Windows>) -> Result<Option<Self>> {
        let Some(n) = media.ancestors().find(|a| a.has_tag_name("a")) else {
            return Ok(None);
        };
        if automatic(n)? {
            return Ok(None);
        }
        let (key, tab) = controls(n)?;
        let windows = match cache.entry(n.id()) {
            std::collections::hash_map::Entry::Occupied(e) => e.get().clone(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(wrapper_windows(n)?).clone(),
        };
        Ok(Some(Self {
            automatic: false,
            node: n.id(),
            nohref: false,
            key,
            tab,
            windows,
            parent_clock: timed(n),
            shape: Shape::All,
            coords: Vec::new(),
        }))
    }

    pub fn parse(parent: Node) -> Result<Vec<Self>> {
        let mut intervals = Intervals::new();
        let mut budget = MAX_INSTANCES;
        let mut areas = Vec::new();
        for n in parent.children().filter(|&n| is_area(n)) {
            ensure!(
                n.tag_name().namespace() == parent.tag_name().namespace()
                    && !n.children().any(|c| crate::metadata::element(&c)),
                "expected empty SMIL area"
            );
            crate::playlist::attributes(
                n,
                &[
                    "begin",
                    "end",
                    "dur",
                    "repeatCount",
                    "repeatDur",
                    "shape",
                    "coords",
                    "alt",
                    "title",
                    "href",
                    "nohref",
                    "actuate",
                    "accesskey",
                    "tabindex",
                ],
            )?;
            let windows = windows(n, &intervals, &mut budget)?;
            if let Some(id) = n
                .attribute("id")
                .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
            {
                ensure!(
                    !id.is_empty() && intervals.insert(id, windows.clone()).is_none(),
                    "duplicate or empty area id"
                );
            }
            let coords = if let Some(s) = n.attribute("coords") {
                ensure!(
                    s.split(',').count() <= 8192,
                    "area has too many coordinates"
                );
                s.split(',')
                    .map(Length::parse)
                    .collect::<Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            let shape = match (n.attribute("shape").unwrap_or("rect"), coords.len()) {
                ("default" | "rect", 0) => Shape::All,
                ("rect", 4) => Shape::Rect,
                ("circle", 3) if coords[2].resolve(1., 1.) > 0. => Shape::Circle,
                ("poly", count) if count >= 6 && count % 2 == 0 => Shape::Polygon,
                _ => bail!("invalid area shape or coordinate count"),
            };
            let nohref = n.has_attribute("nohref");
            ensure!(
                !nohref || !n.has_attribute("href"),
                "area cannot have both href and nohref"
            );
            destination(n)?;
            let (key, tab) = controls(n)?;
            let automatic = automatic(n)?;
            areas.push(Self {
                automatic,
                node: n.id(),
                windows,
                parent_clock: false,
                shape,
                coords,
                nohref,
                key,
                tab,
            });
        }
        Ok(areas)
    }

    // Use the logical start for keyboard priority, independent of decoder jitter.
    pub fn sample(&self, visual: crate::transition::Visual) -> (Option<Tick>, Option<Tick>) {
        let (start, time) = if self.parent_clock {
            (
                visual
                    .simple_start
                    .saturating_add(visual.simple_offset)
                    .saturating_sub(visual.link_offset),
                visual.link_offset.saturating_add(visual.elapsed()),
            )
        } else {
            (visual.simple_start, visual.simple_time())
        };
        let (active, wake) = self.timing(time);
        (
            active.map(|begin| start.saturating_add(begin)),
            wake.filter(|_| self.parent_clock || visual.frozen_time.is_none()),
        )
    }

    fn timing(&self, time: Tick) -> (Option<Tick>, Option<Tick>) {
        let index = self.windows.partition_point(|&(_, end)| end <= time);
        let Some(&(begin, end)) = self.windows.get(index) else {
            return (None, None);
        };
        let active = time >= begin;
        let next = if active { end } else { begin };
        (
            active.then_some(begin),
            (next != Tick::MAX).then(|| next.saturating_sub(time)),
        )
    }

    pub fn geometry(&self, media: Rect, scale: f32, pointer: Option<Pos2>) -> (Rect, bool) {
        let point = |xy: &[Length]| {
            media.min
                + vec2(
                    xy[0].resolve(media.width(), scale),
                    xy[1].resolve(media.height(), scale),
                )
        };
        let p = pointer.unwrap_or(media.min);
        let (bounds, inside) = match self.shape {
            Shape::All => (media, true),
            Shape::Rect => {
                let rect = Rect::from_two_pos(point(&self.coords), point(&self.coords[2..]));
                (rect, rect.contains(p))
            }
            Shape::Circle => {
                let center = point(&self.coords);
                let radius = self.coords[2].resolve(media.size().min_elem(), scale);
                (
                    Rect::from_center_size(center, Vec2::splat(radius * 2.)),
                    center.distance_sq(p) <= radius * radius,
                )
            }
            Shape::Polygon => {
                let mut bounds = Rect::NOTHING;
                let mut inside = false;
                let mut boundary = false;
                let mut a = point(&self.coords[self.coords.len() - 2..]);
                for pair in self.coords.as_chunks::<2>().0 {
                    let b = point(pair);
                    bounds.extend_with(b);
                    let edge = b - a;
                    let delta = p - a;
                    if edge.x * delta.y == edge.y * delta.x && Rect::from_two_pos(a, b).contains(p)
                    {
                        boundary = true;
                    }
                    if (a.y > p.y) != (b.y > p.y) && p.x < a.x + edge.x * delta.y / edge.y {
                        inside = !inside;
                    }
                    a = b;
                }
                (bounds, boundary || inside)
            }
        };
        (
            bounds.intersect(media),
            inside && pointer.is_some() && media.contains(p),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::pos2;

    fn areas(xml: &str) -> Result<Vec<Area>> {
        Area::parse(roxmltree::Document::parse(xml)?.root_element())
    }

    #[test]
    fn mixed_coordinates_scale_from_uncropped_media_origin() {
        let list = areas(r#"<img><area shape="rect" coords="10px,10%,75%,80"/></img>"#).unwrap();
        let frame = Rect::from_min_size(pos2(-100., 50.), vec2(400., 200.));
        let (bounds, inside) = list[0].geometry(frame, 2., Some(pos2(195., 90.)));
        assert!(inside);
        assert_eq!(
            bounds,
            Rect::from_min_max(pos2(-80., 70.), pos2(200., 210.))
        );
        assert!(!list[0].geometry(frame, 2., Some(pos2(201., 90.))).1);
    }

    #[test]
    fn hotspots_reject_points_outside_the_actual_shape() {
        let list = areas(
            r#"<img><area shape="circle" coords="50%,50%,50%"/>
          <area shape="poly" coords="0,0,100%,0,100%,100%"/></img>"#,
        )
        .unwrap();
        let frame = Rect::from_min_size(pos2(10., 10.), vec2(200., 100.));
        let hit = |i: usize, x, y| list[i].geometry(frame, 1., Some(pos2(x, y))).1;
        assert!(hit(0, 110., 10.));
        assert!(!hit(0, 62., 12.));
        assert!(hit(1, 110., 60.));
        assert!(!hit(1, 110., 61.));
        assert!(hit(1, 209., 11.));
    }

    #[test]
    fn timed_areas_activate_on_exact_boundaries() {
        let list = areas(
            r#"<video><area xml:id="intro" begin="0.5s" dur="1s"/>
          <anchor begin="intro.end" dur="10s" end="intro.begin+2s"/></video>"#,
        )
        .unwrap();
        assert_eq!(list[0].timing(0), (None, Some(500)));
        assert_eq!(list[0].timing(500), (Some(500), Some(1000)));
        assert_eq!(list[0].timing(1500), (None, None));
        assert_eq!(list[1].timing(1500), (Some(1500), Some(1000)));
        assert_eq!(list[1].timing(2500), (None, None));
    }

    #[test]
    fn repeated_link_lengths_are_clipped_before_applying_min_max() {
        let links = areas(
            r#"<video>
            <area begin="1s" dur="2s" repeatCount="1.25"/>
            <area begin="1s" dur="2s" repeatCount="indefinite" repeatDur="3s" end="3.5s"/>
            <area dur="1s" repeatDur="2.3s" max="2s"/>
            <area dur="1s" repeatCount="2" end="1.5s" min="3s"/>
            <area dur="1s" repeatCount="2" min="4s" max="1s"/>
            <area dur="0s" repeatCount="indefinite"/>
            <area dur="indefinite" repeatDur="3s"/>
        </video>"#,
        )
        .unwrap();
        for (link, span) in links.iter().zip([
            (1000, 3500),
            (1000, 3500),
            (0, 2000),
            (0, 3000),
            (0, 2000),
            (0, 0),
            (0, 3000),
        ]) {
            assert_eq!(&*link.windows, &[span]);
        }
    }

    #[test]
    fn link_lists_follow_earlier_sibling_restarts_and_schedule_the_next_wake() {
        let links = areas(
            r#"<video>
            <area id="a" begin="3s; 1s;1s; 2s" end="2s;4s" dur="2s"/>
            <area id="b" begin="a.end-100ms" dur="50ms"/>
            <area begin="b.begin+20ms" end="b.end"/>
            <area begin="a.begin" dur="1500ms" restart="whenNotActive"/>
            <area begin="a.begin" dur="1500ms" restart="never"/>
        </video>"#,
        )
        .unwrap();
        assert_eq!(
            &*links[0].windows,
            &[(1000, 2000), (2000, 3000), (3000, 4000)]
        );
        assert_eq!(links[0].timing(2000), (Some(2000), Some(1000)));
        assert_eq!(
            &*links[1].windows,
            &[(1900, 1950), (2900, 2950), (3900, 3950)]
        );
        assert_eq!(links[1].timing(1950), (None, Some(950)));
        assert_eq!(
            &*links[2].windows,
            &[(1920, 1950), (2920, 2950), (3920, 3950)]
        );
        assert_eq!(&*links[3].windows, &[(1000, 2500), (3000, 4500)]);
        assert_eq!(&*links[4].windows, &[(1000, 2500)]);
    }

    #[test]
    fn link_timing_expansion_is_bounded_before_deduplication() {
        let starts = (0..100)
            .map(|i| format!("{i}ms"))
            .collect::<Vec<_>>()
            .join(";");
        let refs = vec!["a.begin"; 100].join(";");
        let xml =
            format!(r#"<audio><area id="a" begin="{starts}"/><area begin="{refs}"/></audio>"#);
        assert!(areas(&xml).is_err());
    }

    #[test]
    fn malformed_areas_do_not_expand_into_full_surface_actions() {
        for attrs in [
            "coords='0,1,2'",
            "shape='poly' coords='0,0,0,0'",
            "coords='1,2,3,NaN'",
            "shape='circle' coords='20,30,-10'",
            "accesskey='ab'",
            "href='https://example.com'",
            "href='#missing' nohref='nohref'",
            "begin='other.end'",
            "begin='1s;bad'",
            "repeatCount='0'",
            "repeatCount='NaN'",
            "repeatDur='-2s'",
        ] {
            assert!(
                areas(&format!("<img><area {attrs}/></img>")).is_err(),
                "{attrs}"
            );
        }
    }
}
