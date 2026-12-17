//! Timed spatial anchors in the media's scaled, uncropped display coordinates.
use crate::timing::{Tick, clock};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{Pos2, Rect, Vec2, vec2};
use roxmltree::{Node, NodeId};
use std::collections::HashMap;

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
    pub begin: Tick,
    pub end: Tick,
    parent_clock: bool,
    shape: Shape,
    coords: Vec<Length>,
}

pub fn is_area(n: Node) -> bool {
    n.has_tag_name("area") || n.has_tag_name("anchor")
}

type Intervals<'a> = HashMap<&'a str, (Tick, Tick)>;
fn offset(value: &str, intervals: &Intervals) -> Result<Tick> {
    let v = value.trim();
    if v == "indefinite" {
        return Ok(Tick::MAX);
    }
    for marker in [".begin", ".end"] {
        if let Some((id, tail)) = v.rsplit_once(marker) {
            let &(begin, end) = intervals
                .get(id)
                .context("area timing needs an earlier sibling")?;
            let base = if marker == ".begin" { begin } else { end };
            let tail = tail.trim();
            if tail.is_empty() {
                return Ok(base);
            }
            ensure!(tail.starts_with(['+', '-']), "invalid area timing offset");
            let delta = clock(tail[1..].trim())?;
            return Ok(if tail.starts_with('-') {
                base.saturating_sub(delta)
            } else {
                base.saturating_add(delta)
            });
        }
    }
    clock(v)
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
    ["begin", "dur", "end"]
        .iter()
        .any(|key| n.has_attribute(*key))
}

fn interval(n: Node, intervals: &Intervals) -> Result<(Tick, Tick)> {
    let begin = offset(n.attribute("begin").unwrap_or("0"), intervals)?;
    let mut end = offset(n.attribute("end").unwrap_or("indefinite"), intervals)?;
    if let Some(v) = n.attribute("dur").filter(|s| *s != "indefinite") {
        end = end.min(begin.saturating_add(clock(v)?));
    }
    Ok((begin, end))
}

pub fn wrapper_interval(n: Node) -> Result<(Tick, Tick)> {
    interval(n, &Intervals::new())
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
        wrapper_interval(n)?;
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

    pub fn enclosing(media: Node) -> Result<Option<Self>> {
        let Some(n) = media.ancestors().find(|a| a.has_tag_name("a")) else {
            return Ok(None);
        };
        if automatic(n)? {
            return Ok(None);
        }
        let (key, tab) = controls(n)?;
        let (begin, end) = wrapper_interval(n)?;
        Ok(Some(Self {
            automatic: false,
            node: n.id(),
            nohref: false,
            key,
            tab,
            begin,
            end,
            parent_clock: timed(n),
            shape: Shape::All,
            coords: Vec::new(),
        }))
    }

    pub fn parse(parent: Node) -> Result<Vec<Self>> {
        let mut intervals = Intervals::new();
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
            let (begin, end) = interval(n, &intervals)?;
            if let Some(id) = n
                .attribute("id")
                .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
            {
                ensure!(
                    !id.is_empty() && intervals.insert(id, (begin, end)).is_none(),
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
                begin,
                end,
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

    // Compare logical starts, so rendering or decoder startup jitter cannot
    // change the winner of two simultaneous shortcuts between frames.
    pub fn activation(&self, visual: crate::transition::Visual) -> Tick {
        let mut start = visual.simple_start;
        if self.parent_clock {
            start = start
                .saturating_add(visual.simple_offset)
                .saturating_sub(visual.link_offset);
        }
        start.saturating_add(self.begin)
    }

    pub fn sample(&self, visual: crate::transition::Visual) -> (bool, Option<Tick>) {
        if self.parent_clock {
            self.timing(visual.link_offset.saturating_add(visual.elapsed()))
        } else {
            let (active, wake) = self.timing(visual.simple_time());
            (active, wake.filter(|_| visual.frozen_time.is_none()))
        }
    }

    pub fn timing(&self, time: Tick) -> (bool, Option<Tick>) {
        if time >= self.end {
            return (false, None);
        }
        let active = time >= self.begin;
        let next = if active { self.end } else { self.begin };
        (active, (next != Tick::MAX).then_some(next - time))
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
        assert_eq!(list[0].timing(0), (false, Some(500)));
        assert_eq!(list[0].timing(500), (true, Some(1000)));
        assert_eq!(list[0].timing(1500), (false, None));
        assert_eq!(list[1].timing(1500), (true, Some(1000)));
        assert_eq!(list[1].timing(2500), (false, None));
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
        ] {
            assert!(
                areas(&format!("<img><area {attrs}/></img>")).is_err(),
                "{attrs}"
            );
        }
    }
}
