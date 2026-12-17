//! SMIL 3 AlignmentLayout, section 7.8.
use super::{Fit, pixels};
use anyhow::{Context, Result, ensure};
use eframe::egui::{Rect, Vec2, vec2};
use roxmltree::Node;
use std::collections::HashMap;

fn preset(name: &str) -> Option<Vec2> {
    Some(match name {
        "topLeft" => Vec2::ZERO,
        "topMid" => vec2(0.5, 0.),
        "topRight" => vec2(1., 0.),
        "midLeft" => vec2(0., 0.5),
        "center" => Vec2::splat(0.5),
        "midRight" => vec2(1., 0.5),
        "bottomLeft" => vec2(0., 1.),
        "bottomMid" => vec2(0.5, 1.),
        "bottomRight" => Vec2::splat(1.),
        _ => return None,
    })
}

fn anchor(n: Node, key: &str) -> Result<Option<Vec2>> {
    n.attribute(key)
        .map(|v| preset(v).with_context(|| format!("invalid {key} {v}")))
        .transpose()
}

#[derive(Clone, Copy, Default, Debug)]
struct Point {
    fraction: Vec2,
    offset: Vec2,
    default_align: Option<Vec2>,
}

fn coordinate(n: Node, start: &str, end: &str) -> Result<(f32, f32)> {
    let value = |k| n.attribute(k).filter(|v| *v != "auto");
    let (base, sign, v) = match (value(start), value(end)) {
        (Some(v), _) => (0., 1., v),
        (_, Some(v)) => (1., -1., v),
        _ => return Ok((0., 0.)),
    };
    if let Some(p) = v.strip_suffix('%') {
        let p = p.parse::<f32>()?;
        ensure!(
            (0.0..=1_000_000.).contains(&p),
            "invalid registration percentage"
        );
        Ok((base + sign * p / 100., 0.))
    } else {
        Ok((base, sign * pixels(v)?))
    }
}

#[derive(Default)]
pub(super) struct Points(HashMap<String, Point>);

impl Points {
    pub fn declare(&mut self, n: Node) -> Result<()> {
        let id = n
            .attribute("id")
            .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
            .context("regPoint requires id")?;
        ensure!(
            !id.is_empty() && preset(id).is_none() && !self.0.contains_key(id),
            "reserved or duplicate regPoint {id}"
        );
        ensure!(
            !n.children().any(|c| crate::metadata::element(&c)),
            "regPoint must be empty"
        );
        let (x, dx) = coordinate(n, "left", "right")?;
        let (y, dy) = coordinate(n, "top", "bottom")?;
        self.0.insert(
            id.into(),
            Point {
                fraction: vec2(x, y),
                offset: vec2(dx, dy),
                default_align: anchor(n, "regAlign")?,
            },
        );
        Ok(())
    }

    pub fn resolve(&self, n: Node, inherited: Option<Alignment>) -> Result<Option<Alignment>> {
        let both = anchor(n, "mediaAlign")?;
        let align = anchor(n, "regAlign")?.or(both);
        let reference = n.attribute("regPoint");
        if reference.is_none() && align.is_none() {
            return Ok(inherited);
        }
        let point = if let Some(name) = reference {
            self.0.get(name).copied().unwrap_or_else(|| Point {
                fraction: preset(name).unwrap_or_default(),
                ..Default::default()
            })
        } else {
            Point {
                fraction: both.unwrap_or_default(),
                ..Default::default()
            }
        };
        Ok(Some(Alignment {
            point,
            align: align
                .or(point.default_align)
                .or(inherited.map(|a| a.align))
                .unwrap_or_default(),
        }))
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Alignment {
    point: Point,
    align: Vec2,
}

impl Alignment {
    pub fn centered() -> Self {
        let center = Vec2::splat(0.5);
        Self {
            point: Point {
                fraction: center,
                ..Default::default()
            },
            align: center,
        }
    }

    pub fn place(self, fit: Fit, bounds: Rect, scale: f32, size: Vec2) -> Rect {
        let offset = bounds.size() * self.point.fraction + self.point.offset * scale;
        // A midpoint can reach two opposing edges. Slice must reach the
        // farther edge, while meet and fill stop at the nearer edge.
        let span = |before: f32, total: f32, anchor: f32| {
            let after = total - before;
            let extent = if anchor == 0. {
                after
            } else if anchor == 1. {
                before
            } else if fit == Fit::Slice {
                2. * before.max(after)
            } else {
                2. * before.min(after)
            };
            extent.max(0.)
        };
        let available = vec2(
            span(offset.x, bounds.width(), self.align.x),
            span(offset.y, bounds.height(), self.align.y),
        );
        let ratio = available / size;
        let extent = match fit {
            Fit::Fill => available,
            Fit::Hidden => size * scale,
            Fit::Meet => size * ratio.x.min(ratio.y),
            Fit::MeetBest => size * ratio.x.min(ratio.y).min(scale),
            Fit::Slice => size * ratio.x.max(ratio.y),
        };
        Rect::from_min_size(bounds.min + offset - extent * self.align, extent)
    }
}
