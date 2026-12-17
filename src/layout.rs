//! Resolve SMIL layout coordinates independently of the native window size.
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{Color32, Rect, Vec2, pos2, vec2};
use roxmltree::Node;
use std::collections::HashMap;

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub enum Fit {
    #[default]
    Meet,
    Slice,
    Fill,
    Hidden,
    MeetBest,
}

fn fit(value: &str) -> Result<Fit> {
    Ok(match value {
        "meet" => Fit::Meet,
        "slice" => Fit::Slice,
        "fill" => Fit::Fill,
        "hidden" => Fit::Hidden,
        "meetBest" => Fit::MeetBest,
        _ => bail!("unsupported fit {value}"),
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Region {
    canvas: Option<Vec2>,
    bounds: Option<Rect>,
    pub z: i32,
    pub fit: Fit,
    pub background: Option<Color32>,
    pub backdrop: Option<Color32>,
}

pub fn contain(screen: Rect, size: Vec2) -> Rect {
    let scale = (screen.width() / size.x).min(screen.height() / size.y);
    Rect::from_center_size(screen.center(), size * scale)
}

impl Region {
    pub fn logical_size(self) -> Vec2 {
        self.bounds
            .map(|b| b.size())
            .or(self.canvas)
            .unwrap_or(vec2(960., 540.))
    }

    pub fn canvas(self, screen: Rect) -> Rect {
        self.canvas.map_or(screen, |size| contain(screen, size))
    }

    pub fn bounds(self, screen: Rect) -> (Rect, f32) {
        let canvas = self.canvas(screen);
        let scale = self.canvas.map_or(1., |size| canvas.width() / size.x);
        let bounds = self.bounds.map_or(canvas, |r| {
            Rect::from_min_size(canvas.min + r.min.to_vec2() * scale, r.size() * scale)
        });
        (bounds, scale)
    }

    pub fn rects(self, screen: Rect, size: Vec2) -> (Rect, Rect) {
        let canvas = self.canvas(screen);
        let (bounds, scale) = self.bounds(screen);
        let ratio = bounds.size() / size;
        let content = match self.fit {
            Fit::Fill => bounds,
            Fit::Hidden => Rect::from_min_size(bounds.min, size * scale),
            Fit::Meet => contain(bounds, size),
            Fit::MeetBest => {
                Rect::from_center_size(bounds.center(), size * ratio.x.min(ratio.y).min(scale))
            }
            Fit::Slice => Rect::from_center_size(bounds.center(), size * ratio.x.max(ratio.y)),
        };
        (bounds.intersect(canvas), content)
    }
}

#[derive(Default)]
pub struct Layout {
    root: Region,
    regions: HashMap<String, Region>,
}

fn color(node: Node) -> Result<Option<Color32>> {
    let Some(value) = node
        .attribute("backgroundColor")
        .or_else(|| node.attribute("background-color"))
    else {
        return Ok(None);
    };
    parse_color(value)
}

pub fn parse_color(value: &str) -> Result<Option<Color32>> {
    Ok(Some(match value.to_ascii_lowercase().as_str() {
        "transparent" => return Ok(None),
        "black" => Color32::BLACK,
        "white" => Color32::WHITE,
        "red" => Color32::RED,
        "green" => Color32::from_rgb(0, 128, 0),
        "blue" => Color32::BLUE,
        "silver" => Color32::from_gray(192),
        "gray" | "grey" => Color32::from_gray(128),
        "maroon" => Color32::from_rgb(128, 0, 0),
        "purple" => Color32::from_rgb(128, 0, 128),
        "fuchsia" | "magenta" => Color32::from_rgb(255, 0, 255),
        "lime" => Color32::from_rgb(0, 255, 0),
        "olive" => Color32::from_rgb(128, 128, 0),
        "yellow" => Color32::YELLOW,
        "navy" => Color32::from_rgb(0, 0, 128),
        "teal" => Color32::from_rgb(0, 128, 128),
        "aqua" | "cyan" => Color32::from_rgb(0, 255, 255),
        _ => Color32::from_hex(value)
            .map_err(|_| anyhow::anyhow!("unsupported background color {value}"))?,
    }))
}

fn pixels(value: &str) -> Result<f32> {
    let n = value.trim_end_matches("px").parse::<f32>()?;
    ensure!(
        n.is_finite() && n.abs() <= 1_000_000.,
        "invalid layout length"
    );
    Ok(n)
}

fn axis(n: Node, size: f32, start: &str, end: &str, extent: &str) -> Result<(f32, f32)> {
    let length = |key| {
        n.attribute(key)
            .filter(|s| *s != "auto")
            .map(|v| {
                if let Some(percent) = v.strip_suffix('%') {
                    Ok(pixels(percent)? * size / 100.)
                } else {
                    pixels(v)
                }
            })
            .transpose()
    };
    let a = length(start)?;
    let b = length(end)?;
    let width = length(extent)?.unwrap_or(size - a.unwrap_or(0.) - b.unwrap_or(0.));
    ensure!(width > 0., "nonpositive region {extent}");
    Ok((
        a.unwrap_or_else(|| b.map_or(0., |gap| size - gap - width)),
        width,
    ))
}

impl Layout {
    pub fn parse(node: Node) -> Result<Self> {
        let mut roots = node
            .children()
            .filter(|c| c.is_element() && c.tag_name().name() == "root-layout");
        let root = roots.next().context("layout requires root-layout")?;
        ensure!(roots.next().is_none(), "duplicate root-layout");
        let size = vec2(
            pixels(root.attribute("width").context("missing canvas width")?)?,
            pixels(root.attribute("height").context("missing canvas height")?)?,
        );
        ensure!(size.x > 0. && size.y > 0., "invalid canvas dimensions");
        let mut result = Self {
            root: Region {
                canvas: Some(size),
                backdrop: color(root)?,
                ..Default::default()
            },
            ..Default::default()
        };
        for region in node
            .children()
            .filter(Node::is_element)
            .filter(|n| *n != root)
        {
            ensure!(
                region.tag_name().name() == "region" && !region.children().any(|n| n.is_element()),
                "expected a flat layout region"
            );
            let (x, w) = axis(region, size.x, "left", "right", "width")?;
            let (y, h) = axis(region, size.y, "top", "bottom", "height")?;
            let placement = Region {
                bounds: Some(Rect::from_min_size(pos2(x, y), vec2(w, h))),
                z: region.attribute("z-index").unwrap_or("0").parse()?,
                fit: fit(region.attribute("fit").unwrap_or("meet"))?,
                background: color(region)?,
                ..result.root
            };
            let id = region
                .attribute("id")
                .or_else(|| region.attribute(("http://www.w3.org/XML/1998/namespace", "id")));
            let name = region.attribute("regionName");
            ensure!(id.or(name).is_some(), "missing region identifier");
            for key in [id, name.filter(|v| Some(*v) != id)].into_iter().flatten() {
                ensure!(
                    result.regions.insert(key.into(), placement).is_none(),
                    "duplicate region {key}"
                );
            }
        }
        Ok(result)
    }
    pub fn resolve(&self, n: Node) -> Result<Region> {
        let mut region = match n.attribute("region") {
            Some(name) => *self
                .regions
                .get(name)
                .with_context(|| format!("unknown region {name}"))?,
            None => self.root,
        };
        if let Some(value) = n.attribute("fit") {
            region.fit = fit(value)?;
        }
        Ok(region)
    }
}
