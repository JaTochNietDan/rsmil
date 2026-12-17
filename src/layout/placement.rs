//! In-line media placement. The named parent's frame stays fixed. Resolve
//! constraints in canvas units before animation, clipping and hit testing.
use super::{Region, length, parse_color, parse_opacity, resolve_axis};
use crate::state::{
    Model, Schema,
    template::{Template, dynamic},
};
use anyhow::{Context, Result, ensure};
use eframe::egui::Rect;
use roxmltree::Node;

pub(super) const AXES: [[&str; 3]; 2] = [["left", "width", "right"], ["top", "height", "bottom"]];
const STYLE: [&str; 3] = ["z-index", "backgroundColor", "backgroundOpacity"];

pub(super) fn names() -> impl Iterator<Item = &'static str> {
    AXES.into_iter().flatten().chain(STYLE)
}

pub(super) fn deferred(n: Node) -> bool {
    names().any(|name| n.attribute(name).is_some_and(dynamic))
}

pub struct Placement {
    frame: Rect,
    clip: Rect,
    fields: Vec<(&'static str, Template)>,
}

impl super::Layout {
    pub fn placement(&self, n: Node, schema: &Schema) -> Result<Option<Box<Placement>>> {
        let Some(&index) = n.attribute("region").and_then(|id| self.regions.get(id)) else {
            return Ok(None);
        };
        if !deferred(n) {
            return Ok(None);
        }
        let parent = self.scene.region(index);
        let frame = parent.bounds.context("missing parent region bounds")?;
        let fields = names()
            .filter_map(|name| n.attribute(name).map(|s| (name, s)))
            .map(|(key, value)| Ok((key, Template::parse(value, schema)?)))
            .collect::<Result<_>>()?;
        Ok(Some(Box::new(Placement {
            frame,
            clip: parent.clip.unwrap_or(frame),
            fields,
        })))
    }
}

impl Placement {
    pub fn apply(&self, model: &Model, region: &mut Region) -> Result<()> {
        let get = |key: &str| {
            self.fields
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, template)| template.render(model))
                .transpose()
        };
        let (bounds, specified) = geometry(self.frame, |key, size| {
            coordinate(get(key)?.as_deref(), size)
        })?;
        region.specified = specified;
        region.bounds = Some(bounds);
        region.clip = Some(self.clip.intersect(bounds));
        region.z = match get("z-index")?.as_deref().map(str::trim) {
            Some("auto") | None => 0,
            Some(v) => v.parse().context("invalid region z-index")?,
        };
        region.backdrop = get("backgroundColor")?
            .as_deref()
            .map(parse_color)
            .transpose()?
            .flatten();
        region.backdrop_alpha = get("backgroundOpacity")?
            .map(|s| parse_opacity(s.trim()))
            .transpose()?
            .unwrap_or(1.);
        Ok(())
    }
}

pub(super) fn coordinate(value: Option<&str>, size: f32) -> Result<Option<f32>> {
    value
        .map(str::trim)
        .filter(|s| *s != "auto")
        .map(|s| length(s, size))
        .transpose()
}

pub(super) fn geometry(
    frame: Rect,
    get: impl Fn(&str, f32) -> Result<Option<f32>>,
) -> Result<(Rect, [[bool; 3]; 2])> {
    let mut pos = frame.min;
    let mut size = frame.size();
    let mut specified = [[false; 3]; 2];
    for (i, &[start, extent, end]) in AXES.iter().enumerate() {
        let [start, width, end] = [
            get(start, size[i])?,
            get(extent, size[i])?,
            get(end, size[i])?,
        ];
        specified[i] = [start, width, end].map(|v| v.is_some());
        let (offset, width) = resolve_axis(size[i], start, width, end);
        ensure!(width >= 0. && width.is_finite(), "invalid region {extent}");
        pos[i] += offset;
        size[i] = width;
    }
    let bounds = Rect::from_min_size(pos, size);
    ensure!(bounds.is_finite(), "invalid region geometry");
    Ok((bounds, specified))
}
