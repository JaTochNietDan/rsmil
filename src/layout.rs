//! Resolve SMIL layout coordinates independently of the native window size.
mod alignment;
mod sound;
pub use sound::Sound;
mod animation;
pub(crate) use animation::{
    Animation, SampleTime, Window as AnimationWindow, children as animation_children,
};
mod pan_zoom;
mod placement;
use alignment::{Alignment, Points};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{Color32, Rect, Vec2, pos2, vec2};
pub use placement::Placement;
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
pub struct Chroma {
    pub key: Option<[u8; 3]>,
    pub tolerance: [u8; 3],
    pub opacity: f32,
}

impl Chroma {
    fn resolve(mut self, n: Node) -> Result<Self> {
        let rgb = |s: &str| -> Result<[u8; 3]> {
            let color = parse_color(s)?.context("chroma colors must be opaque")?;
            ensure!(color.a() == 255, "chroma colors must be opaque");
            Ok([color.r(), color.g(), color.b()])
        };
        if let Some(key) = n.attribute("chromaKey") {
            self.key = Some(rgb(key)?);
        }
        if let Some(t) = n.attribute("chromaKeyTolerance") {
            self.tolerance = rgb(t)?;
        }
        if let Some(alpha) = opacity(n, "chromaKeyOpacity")? {
            self.opacity = alpha;
        }
        Ok(self)
    }

    pub fn factor(self, rgb: [u8; 3]) -> f32 {
        if let Some(key) = self.key
            && (0..3).all(|i| rgb[i].abs_diff(key[i]) <= self.tolerance[i])
        {
            self.opacity
        } else {
            1.
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Sensitivity {
    #[default]
    Opaque,
    Transparent,
    Threshold(f32),
}

impl Sensitivity {
    fn resolve(self, n: Node) -> Result<Self> {
        Ok(match n.attribute("sensitivity").map(str::trim) {
            None => self,
            Some("opaque") => Self::Opaque,
            Some("transparent") => Self::Transparent,
            Some(v) => {
                let pct = v
                    .strip_suffix('%')
                    .context("expected opaque, transparent or a sensitivity percentage")?
                    .parse::<f32>()?;
                ensure!(pct.is_finite() && pct >= 0., "invalid sensitivity");
                Self::Threshold(pct / 100.)
            }
        })
    }

    pub fn captures(self, alpha: impl FnOnce() -> f32) -> bool {
        match self {
            Self::Opaque => true,
            Self::Transparent => false,
            Self::Threshold(v) => v == 0. || (v <= 1. && alpha() >= v),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Region {
    canvas: Option<Vec2>,
    bounds: Option<Rect>,
    pub z: i32,
    pub fit: Fit,
    sound_db: f64,
    channel: sound::Channel,
    pub media_opacity: Option<f32>,
    pub brush_base: Option<Color32>,
    crop_base: Option<pan_zoom::Area>,
    specified: [[bool; 3]; 2],
    backdrop: Option<Color32>,
    backdrop_alpha: f32,
    pub media_background_opacity: Option<f32>,
    pub chroma: Chroma,
    pub sensitivity: Sensitivity,
    pub index: usize,
    clip: Option<Rect>,
    alignment: Option<Alignment>,
}

pub fn contain(screen: Rect, size: Vec2) -> Rect {
    let scale = (screen.width() / size.x).min(screen.height() / size.y);
    Rect::from_center_size(screen.center(), size * scale)
}

impl Region {
    pub fn set_pan_zoom(&mut self, value: &str) -> Result<()> {
        self.crop_base = Some(pan_zoom::Area::parse(value)?);
        Ok(())
    }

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

    pub fn clip(self, screen: Rect) -> Rect {
        let canvas = self.canvas(screen);
        let Some(clip) = self.clip else { return canvas };
        let scale = canvas.width() / self.canvas.unwrap().x;
        Rect::from_min_max(
            canvas.min + clip.min.to_vec2() * scale,
            canvas.min + clip.max.to_vec2() * scale,
        )
        .intersect(canvas)
    }

    #[cfg(test)]
    pub fn rects(self, screen: Rect, size: Vec2) -> (Rect, Rect) {
        (self.clip(screen), self.content_rect(screen, size))
    }

    fn content_rect(self, screen: Rect, size: Vec2) -> Rect {
        let (bounds, scale) = self.bounds(screen);
        let alignment = self.alignment.unwrap_or_else(|| {
            if self.fit == Fit::Hidden {
                Alignment::default()
            } else {
                Alignment::centered()
            }
        });
        alignment.place(self.fit, bounds, scale, size)
    }
}

#[derive(Default)]
struct Plane {
    crop: Option<pan_zoom::Area>,
    region: Region,
    background: Option<Color32>,
    when_active: bool,
    children: Vec<usize>,
}

pub struct Scene {
    pub info: crate::metadata::Info,
    pub link_labels: HashMap<roxmltree::NodeId, String>,
    pub areas: HashMap<roxmltree::NodeId, Vec<crate::area::Area>>,
    planes: Vec<Plane>,
    motions: HashMap<roxmltree::NodeId, animation::Motion>,
    animations: HashMap<roxmltree::NodeId, animation::Styles>,
    crops: HashMap<roxmltree::NodeId, pan_zoom::PanZoom>,
}

impl Default for Scene {
    fn default() -> Self {
        Self {
            planes: vec![Plane::default()],
            info: Default::default(),
            areas: HashMap::new(),
            link_labels: HashMap::new(),
            crops: HashMap::new(),
            motions: HashMap::new(),
            animations: HashMap::new(),
        }
    }
}

#[derive(Default)]
pub struct Layout {
    pub scene: Scene,
    link_windows: HashMap<roxmltree::NodeId, crate::area::Windows>,
    motion_points: usize,
    points: Points,
    regions: HashMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Paint {
    Background(usize, Color32),
    Media(usize),
}

impl Scene {
    pub fn entrance(&self, n: Node) -> Option<crate::timing::Tick> {
        self.animations.get(&n.id())?.entrance()
    }

    pub fn stack_level(
        &self,
        visual: &mut crate::transition::Visual,
    ) -> Option<crate::timing::Tick> {
        self.motions
            .get(&visual.node)?
            .stack_level(SampleTime::visual(*visual), &mut visual.region)
    }

    pub fn move_media(
        &self,
        visual: &mut crate::transition::Visual,
    ) -> (Option<Color32>, Option<crate::timing::Tick>) {
        let Some(motion) = self.motions.get(&visual.node) else {
            let r = &visual.region;
            return (r.backdrop.map(|c| c.gamma_multiply(r.backdrop_alpha)), None);
        };
        motion.apply(SampleTime::visual(*visual), &mut visual.region)
    }

    pub fn animate(
        &self,
        visual: &mut crate::transition::Visual,
    ) -> (
        Option<Color32>,
        Option<crate::timing::Tick>,
        crate::transition::Draw,
    ) {
        if let Some(styles) = self.animations.get(&visual.node) {
            let time = SampleTime::visual(*visual);
            let (brush, wake) = styles.sample_with_base(
                time,
                &mut visual.region.media_opacity,
                visual.region.brush_base,
            );
            let (filter, next) = styles.filter(time);
            (
                brush,
                wake.into_iter().chain(next).min(),
                visual.sample(filter),
            )
        } else {
            (None, None, visual.sample(None))
        }
    }

    pub fn project(
        &self,
        visual: crate::transition::Visual,
        screen: Rect,
        size: Vec2,
    ) -> pan_zoom::Projection {
        let crop = self.crops.get(&visual.node);
        pan_zoom::project(
            crop,
            visual.region,
            screen,
            size,
            crop.map_or(0.into(), |_| SampleTime::visual(visual)),
        )
    }

    pub fn region(&self, index: usize) -> Region {
        self.planes[index].region
    }

    // Rebuild when active layers or their depth change. Keep activation order even
    // when individual media retire inside a still-active parent group.
    #[cfg(test)]
    fn plan(&self, layers: &[usize], activation: &mut Vec<usize>) -> Vec<Paint> {
        self.plan_with_depth(layers, activation, |i| self.region(layers[i]).z)
    }

    pub fn plan_with_depth(
        &self,
        layers: &[usize],
        activation: &mut Vec<usize>,
        depth: impl Fn(usize) -> i32,
    ) -> Vec<Paint> {
        let mut media = vec![Vec::new(); self.planes.len()];
        for (slot, index) in layers.iter().enumerate() {
            media[*index].push(slot);
        }
        let mut first = vec![usize::MAX; self.planes.len()];
        for (i, plane) in self.planes.iter().enumerate().rev() {
            first[i] = media[i].first().copied().unwrap_or(usize::MAX);
            for child in &plane.children {
                first[i] = first[i].min(first[*child]);
            }
        }
        activation.resize(self.planes.len(), 0);
        let mut next = activation.iter().copied().max().unwrap_or(0);
        let mut entering = Vec::new();
        for (i, order) in activation.iter_mut().enumerate() {
            if first[i] == usize::MAX {
                *order = 0;
            } else if *order == 0 {
                entering.push(i);
            }
        }
        entering.sort_by_key(|i| first[*i]);
        for i in entering {
            next += 1;
            activation[i] = next;
        }
        let mut stack = vec![0];
        let mut result = Vec::new();
        while let Some(i) = stack.pop() {
            let plane = &self.planes[i];
            if plane.when_active && activation[i] == 0 {
                continue;
            }
            if let Some(color) = plane.background {
                result.push(Paint::Background(i, color));
            }
            result.extend(media[i].iter().copied().map(Paint::Media));
            let start = stack.len();
            stack.extend(plane.children.iter().copied());
            stack[start..].sort_by_key(|i| {
                let z = media[*i]
                    .first()
                    .map_or(self.planes[*i].region.z, |&slot| depth(slot));
                std::cmp::Reverse((z, activation[*i], *i))
            });
        }
        result
    }
}

fn opacity(node: Node, name: &str) -> Result<Option<f32>> {
    let Some(value) = node.attribute(name).map(str::trim) else {
        return Ok(None);
    };
    if matches!(name, "mediaOpacity" | "mediaBackgroundOpacity")
        && !node.has_tag_name("region")
        && crate::state::template::dynamic(value)
    {
        return Ok(None);
    }
    Ok(Some(
        parse_opacity(value).with_context(|| format!("invalid {name}"))?,
    ))
}

pub fn parse_opacity(value: &str) -> Result<f32> {
    let level = if let Some(percent) = value.strip_suffix('%') {
        percent.parse::<f32>()? / 100.
    } else {
        value.parse::<f32>()?
    };
    ensure!((0.0..=1.).contains(&level), "invalid opacity {value}");
    Ok(level)
}

fn color(node: Node) -> Result<Option<Color32>> {
    let alpha = opacity(node, "backgroundOpacity")?.unwrap_or(1.);

    let Some(value) = node
        .attribute("backgroundColor")
        .or_else(|| node.attribute("background-color"))
    else {
        return Ok(None);
    };
    Ok(parse_color(value)?.map(|c| c.gamma_multiply(alpha)))
}

// CSS2 allows either three integers or three percentages and clips excess values.
fn rgb(value: &str) -> Result<Color32> {
    let mut components = value.split(',').map(str::trim);
    let mut channels = [0; 3];
    let percent = value.contains('%');
    for channel in &mut channels {
        let s = components.next().context("missing rgb component")?;
        *channel = if percent {
            let pct = s
                .strip_suffix('%')
                .context("mixed rgb units")?
                .parse::<f32>()?;
            ensure!(pct.is_finite(), "invalid rgb percentage");
            (pct.clamp(0., 100.) * 255. / 100.).round() as u8
        } else {
            s.parse::<i32>()?.clamp(0, 255) as u8
        };
    }
    ensure!(components.next().is_none(), "extra rgb component");
    Ok(Color32::from_rgb(channels[0], channels[1], channels[2]))
}

pub fn parse_color(value: &str) -> Result<Option<Color32>> {
    Ok(Some(match value.trim().to_ascii_lowercase().as_str() {
        v if v.starts_with("rgb(") && v.ends_with(')') => rgb(&v[4..v.len() - 1])?,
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
        v => Color32::from_hex(v).map_err(|_| anyhow::anyhow!("unsupported color {value}"))?,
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

fn length(value: &str, size: f32) -> Result<f32> {
    if let Some(percent) = value.strip_suffix('%') {
        Ok(pixels(percent)? * size / 100.)
    } else {
        pixels(value)
    }
}

// SMIL placeholder constraints. A specified start and extent override the
// opposite edge. An automatic extent fills the space between the edges.
fn resolve_axis(
    size: f32,
    start: Option<f32>,
    extent: Option<f32>,
    end: Option<f32>,
) -> (f32, f32) {
    let width = extent.unwrap_or(size - start.unwrap_or(0.) - end.unwrap_or(0.));
    let offset = start.unwrap_or(match (extent, end) {
        (Some(_), Some(gap)) => size - gap - width,
        _ => 0.,
    });
    (offset, width)
}

impl Layout {
    pub fn parse(node: Node) -> Result<Self> {
        let mut roots = node
            .children()
            .filter(|c| c.is_element() && c.tag_name().name() == "root-layout");
        let root = roots.next();
        ensure!(roots.next().is_none(), "duplicate root-layout");
        let size = vec2(
            pixels(root.and_then(|r| r.attribute("width")).unwrap_or("960"))?,
            pixels(root.and_then(|r| r.attribute("height")).unwrap_or("540"))?,
        );
        ensure!(size.x > 0. && size.y > 0., "invalid canvas dimensions");
        let mut result = Self::default();
        result.scene.planes[0] = Plane {
            region: Region {
                canvas: Some(size),
                alignment: Some(Alignment::default()),
                ..Default::default()
            },
            background: root.map(color).transpose()?.flatten(),
            ..Default::default()
        };
        let is_point = |n: &Node| {
            n.has_tag_name("regPoint") && n.tag_name().namespace() == node.tag_name().namespace()
        };
        for n in node.children().filter(is_point) {
            result.points.declare(n)?;
        }
        for n in node
            .children()
            .filter(crate::metadata::element)
            .filter(|n| Some(*n) != root && !is_point(n))
        {
            result.read_region(n, 0, 1)?;
        }
        Ok(result)
    }

    fn read_region(&mut self, n: Node, parent: usize, depth: usize) -> Result<()> {
        ensure!(depth <= 64, "region nesting exceeds 64 levels");
        ensure!(
            n.has_tag_name("region")
                && n.tag_name().namespace() == n.parent_element().unwrap().tag_name().namespace(),
            "expected layout region"
        );
        let index = self.add(n, parent, false)?;
        let id = n
            .attribute("id")
            .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")));
        let name = n.attribute("regionName");
        for key in [id, name.filter(|v| Some(*v) != id)].into_iter().flatten() {
            ensure!(
                self.regions.insert(key.into(), index).is_none(),
                "duplicate region {key}"
            );
        }
        for child in n.children().filter(crate::metadata::element) {
            self.read_region(child, index, depth + 1)?;
        }
        Ok(())
    }

    fn add(&mut self, n: Node, parent: usize, dynamic: bool) -> Result<usize> {
        let p = self.scene.region(parent);
        let canvas = p.canvas.unwrap_or_else(|| p.logical_size());
        let frame = p
            .bounds
            .unwrap_or_else(|| Rect::from_min_size(pos2(0., 0.), canvas));
        let ignore = dynamic && parent == 0;
        let deferred = dynamic && placement::deferred(n);
        let (bounds, specified) = if ignore
            || (deferred
                && placement::AXES
                    .into_iter()
                    .flatten()
                    .any(|k| n.attribute(k).is_some_and(crate::state::template::dynamic)))
        {
            (frame, [[false; 3]; 2])
        } else {
            placement::geometry(frame, |key, size| {
                placement::coordinate(n.attribute(key), size)
            })?
        };
        ensure!(dynamic || bounds.is_positive(), "invalid region geometry");
        let index = self.scene.planes.len();
        let region = Region {
            brush_base: None,
            crop_base: None,
            specified,
            backdrop: None,
            backdrop_alpha: 1.,
            bounds: Some(bounds),
            clip: Some(bounds.intersect(p.clip.unwrap_or(frame))),
            canvas: Some(canvas),
            index,
            z: match n.attribute("z-index").filter(|_| !deferred && !ignore) {
                Some("auto") | None => 0,
                Some(v) => v.parse().context("invalid region z-index")?,
            },
            channel: if dynamic {
                p.channel
            } else {
                sound::Channel::resolve(n, Default::default())?
            },
            sound_db: if dynamic {
                p.sound_db
            } else {
                sound::region_level(p.sound_db, n)?
            },
            sensitivity: if dynamic {
                p.sensitivity.resolve(n)?
            } else {
                Sensitivity::default().resolve(n)?
            },
            chroma: if dynamic {
                p.chroma
            } else {
                Chroma::default().resolve(n)?
            },
            media_background_opacity: if dynamic {
                p.media_background_opacity
            } else {
                opacity(n, "mediaBackgroundOpacity")?
            },
            media_opacity: if dynamic {
                p.media_opacity
            } else {
                opacity(n, "mediaOpacity")?
            },
            alignment: if dynamic {
                p.alignment
            } else {
                self.points.resolve(n, Some(Alignment::default()))?
            },
            fit: if dynamic {
                p.fit
            } else {
                fit(n.attribute("fit").unwrap_or("meet"))?
            },
        };
        let when_active = match n.attribute("showBackground").unwrap_or("always") {
            "always" => dynamic,
            "whenActive" => true,
            v => bail!("invalid showBackground {v}"),
        };
        let crop = if dynamic {
            self.scene.planes[parent].crop
        } else {
            n.attribute("panZoom")
                .map(pan_zoom::Area::parse)
                .transpose()?
        };
        self.scene.planes.push(Plane {
            crop,
            region,
            background: if deferred || ignore { None } else { color(n)? },
            when_active,
            children: Vec::new(),
        });
        self.scene.planes[parent].children.push(index);
        Ok(index)
    }

    #[cfg(test)]
    pub fn resolve(&mut self, n: Node) -> Result<Region> {
        self.resolve_item(n, None, &animation_children(n, vec![])?, &HashMap::new())
    }

    pub fn resolve_item(
        &mut self,
        n: Node,
        media: Option<crate::playlist::MediaType>,
        children: &[Animation],
        timed: &HashMap<&str, Option<roxmltree::NodeId>>,
    ) -> Result<Region> {
        let mut areas = crate::area::Area::parse(n, timed)?;
        // Explicit areas (including nohref masks) precede the enclosing link.
        if let Some(link) = crate::area::Area::enclosing(n, &mut self.link_windows)? {
            areas.push(link);
        }
        if !areas.is_empty() {
            ensure!(
                media != Some(crate::playlist::MediaType::Audio)
                    || areas.iter().all(crate::area::Area::temporal),
                "spatial areas require visual media"
            );
            self.scene.areas.insert(n.id(), areas);
        }
        // BasicLayout falls back to default formatting when the selected
        // layout has no rendering surface for this reference.
        let mut index = n
            .attribute("region")
            .and_then(|name| self.regions.get(name))
            .copied()
            .unwrap_or(0);
        let moving = children.iter().any(|c| {
            c.has_tag_name("animateMotion")
                || (index != 0
                    && c.attribute("attributeName")
                        .is_some_and(animation::Motion::target))
        });
        let parent = self.scene.region(index);
        if moving || (index != 0 && placement::names().any(|key| n.has_attribute(key))) {
            index = self.add(n, index, true)?;
            if moving {
                ensure!(
                    media != Some(crate::playlist::MediaType::Audio),
                    "motion requires visual media"
                );
                let frame = parent
                    .bounds
                    .unwrap_or_else(|| Rect::from_min_size(pos2(0., 0.), parent.logical_size()));
                // The dynamic sub-region's background travels with the media.
                let plane = &mut self.scene.planes[index];
                plane.background = None;
                if parent.index != 0 && !placement::deferred(n) {
                    plane.region.backdrop = n
                        .attribute("backgroundColor")
                        .map(parse_color)
                        .transpose()?
                        .flatten();
                    plane.region.backdrop_alpha = opacity(n, "backgroundOpacity")?.unwrap_or(1.);
                }
                self.scene.motions.insert(
                    n.id(),
                    animation::Motion::parse(
                        children,
                        frame,
                        parent.clip.unwrap_or(frame),
                        &mut self.motion_points,
                    )?,
                );
            }
        }
        let mut region = self.scene.region(index);
        if let Some(value) = n.attribute("fit") {
            region.fit = fit(value)?;
        }
        if matches!(
            media,
            Some(crate::playlist::MediaType::Image | crate::playlist::MediaType::Video)
        ) && let Some(crop) =
            pan_zoom::PanZoom::parse(n, self.scene.planes[index].crop, children)?
        {
            self.scene.crops.insert(n.id(), crop);
        }
        if let Some(styles) = animation::Styles::parse(n, media, children)? {
            self.scene.animations.insert(n.id(), styles);
        }
        region.media_opacity = opacity(n, "mediaOpacity")?.or(region.media_opacity);
        region.media_background_opacity =
            opacity(n, "mediaBackgroundOpacity")?.or(region.media_background_opacity);
        region.chroma = region.chroma.resolve(n)?;
        region.sensitivity = region.sensitivity.resolve(n)?;
        region.alignment = self.points.resolve(n, region.alignment)?;
        Ok(region)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Paint::{Background, Media};

    fn layout(regions: &str) -> Result<Layout> {
        let xml = format!(r#"<layout><root-layout width="800" height="400"/>{regions}</layout>"#);
        Layout::parse(roxmltree::Document::parse(&xml)?.root_element())
    }

    fn picture(layout: &mut Layout, attrs: &str) -> Region {
        let xml = format!(r#"<img region="r" {attrs}/>"#);
        layout
            .resolve(roxmltree::Document::parse(&xml).unwrap().root_element())
            .unwrap()
    }

    #[test]
    fn background_and_media_have_independent_opacities() {
        let mut layout=layout(r#"<region id="r" mediaOpacity="50%" backgroundColor="lime" backgroundOpacity="0.25"/>"#).unwrap();
        let index = layout.regions["r"];
        assert_eq!(layout.scene.planes[index].background.unwrap().a(), 64);
        assert_eq!(picture(&mut layout, "").media_opacity, Some(0.5));
        let sub = picture(
            &mut layout,
            r#"width="50%" mediaOpacity="1" backgroundColor="blue" backgroundOpacity="75%""#,
        );
        assert_eq!(sub.media_opacity, Some(1.));
        assert_eq!(layout.scene.planes[sub.index].background.unwrap().a(), 191);
        assert_eq!(
            picture(&mut layout, r#"mediaOpacity="0%""#).media_opacity,
            Some(0.)
        );
        assert_eq!(
            picture(&mut layout, r#"height="25%""#).media_opacity,
            Some(0.5)
        );
    }

    #[test]
    fn media_align_presets_pin_matching_edges() {
        let screen = Rect::from_min_size(pos2(0., 0.), vec2(800., 400.));
        let mut layout = layout(r#"<region id="r" fit="hidden"/>"#).unwrap();
        for (i, key) in [
            "topLeft",
            "topMid",
            "topRight",
            "midLeft",
            "center",
            "midRight",
            "bottomLeft",
            "bottomMid",
            "bottomRight",
        ]
        .iter()
        .enumerate()
        {
            let region = picture(&mut layout, &format!(r#"mediaAlign="{key}""#));
            let (_, rect) = region.rects(screen, vec2(200., 100.));
            assert_eq!(rect.min, pos2((i % 3) as f32 * 300., (i / 3) as f32 * 150.));
        }
    }

    #[test]
    fn point_applies_to_subregion_at_each_scale() {
        let mut layout = layout(
            r#"<region id="r" fit="hidden" regPoint="logo"/>
          <regPoint xml:id="logo" right="20px" bottom="25%" regAlign="bottomRight"/>"#,
        )
        .unwrap();
        let region = picture(&mut layout, r#"left="50%" height="50%""#);
        for scale in [0.5, 1., 2.] {
            let screen = Rect::from_min_size(pos2(0., 0.), vec2(800., 800.) * scale);
            let (clip, rect) = region.rects(screen, vec2(100., 50.));
            assert_eq!(clip.min, pos2(400., 200.) * scale);
            assert_eq!(rect.min, pos2(680., 300.) * scale);
            assert_eq!(rect.max, pos2(780., 350.) * scale);
        }
    }

    #[test]
    fn centered_off_axis_fit_uses_near_and_far_edges() {
        let mut layout = layout(
            r#"<region id="r" mediaAlign="center" regPoint="p"/>
          <regPoint id="p" left="25%" top="150"/>"#,
        )
        .unwrap();
        let screen = Rect::from_min_size(pos2(0., 0.), vec2(800., 400.));
        for (fit, expected) in [
            ("meet", (300., 300.)),
            ("meetBest", (100., 100.)),
            ("fill", (400., 300.)),
            ("slice", (1200., 1200.)),
            ("hidden", (100., 100.)),
        ] {
            let r = picture(&mut layout, &format!(r#"fit="{fit}""#));
            let (clip, rect) = r.rects(screen, Vec2::splat(100.));
            assert_eq!(rect.size(), vec2(expected.0, expected.1));
            assert_eq!(rect.center(), pos2(200., 150.));
            assert_eq!(clip, screen);
        }
    }

    #[test]
    fn individual_attributes_override_shorthand_and_unknown_points_fall_back() {
        let mut layout =
            layout(r#"<region id="r" fit="hidden" mediaAlign="bottomRight"/>"#).unwrap();
        let screen = Rect::from_min_size(pos2(0., 0.), vec2(800., 400.));
        let mut draw = |attrs| {
            picture(&mut layout, attrs)
                .rects(screen, Vec2::splat(100.))
                .1
        };
        assert_eq!(
            draw(r#"mediaAlign="center" regAlign="topLeft""#).min,
            screen.center()
        );
        assert_eq!(draw(r#"regAlign="center""#).center(), screen.min);
        assert_eq!(
            draw(r#"regPoint="missing" regAlign="topLeft""#).min,
            screen.min
        );
        assert_eq!(draw("").max, screen.max);
    }

    #[test]
    fn rejects_invalid_point_declarations() {
        for bad in [
            r#"<regPoint/>"#,
            r#"<regPoint id="p" top="-5%"/>"#,
            r#"<regPoint id="p"/><regPoint id="p"/>"#,
            r#"<region mediaAlign="middle"/>"#,
        ] {
            assert!(layout(bad).is_err());
        }
    }

    #[test]
    fn nested_percentages_clip_without_rescaling_the_content() {
        let layout = layout(
            r#"<region left="25%" width="50%" height="50%" bottom="10px">
            <region id="child" width="100%" left="25%" top="50%" height="100%" fit="fill">
              <region id="outside" left="80%" width="100%"/>
            </region>
        </region>"#,
        )
        .unwrap();
        let child = layout.scene.region(layout.regions["child"]);
        for factor in [0.5, 1., 2.] {
            let screen = Rect::from_min_size(pos2(0., 0.), vec2(800., 800.) * factor);
            let (clip, picture) = child.rects(screen, vec2(640., 480.));
            assert_eq!(picture.min, pos2(300., 490.) * factor);
            assert_eq!(picture.size(), vec2(400., 200.) * factor);
            assert_eq!(clip.min, picture.min);
            assert_eq!(clip.size(), vec2(300., 100.) * factor);
            assert!(
                !layout
                    .scene
                    .region(layout.regions["outside"])
                    .clip(screen)
                    .is_positive()
            );
        }
    }

    #[test]
    fn child_stacks_above_parent_but_cannot_escape_parent_order() {
        let scene = layout(
            r#"<region id="whole" z-index="5"/>
          <region id="right" z-index="4"><region z-index="6"/><region z-index="-1"/></region>"#,
        )
        .unwrap()
        .scene;
        assert_eq!(
            scene.plan(&[1, 3, 4, 2], &mut vec![]),
            [Media(3), Media(2), Media(1), Media(0)]
        );
    }

    #[test]
    fn sibling_priority_tracks_activation_until_the_last_descendant_leaves() {
        let scene = layout("<region><region/><region/></region><region/>")
            .unwrap()
            .scene;
        let mut active = vec![];
        assert_eq!(scene.plan(&[2, 4], &mut active), [Media(0), Media(1)]);
        assert_eq!(
            scene.plan(&[2, 4, 3], &mut active),
            [Media(0), Media(2), Media(1)]
        );
        assert_eq!(scene.plan(&[4, 3], &mut active), [Media(1), Media(0)]);
        assert_eq!(scene.plan(&[4], &mut active), [Media(0)]);
        assert_eq!(scene.plan(&[4, 3], &mut active), [Media(0), Media(1)]);
    }

    #[test]
    fn background_is_painted_once_and_respects_inactive_ancestors() {
        let scene = layout(
            r#"<region backgroundColor="red" showBackground="whenActive">
            <region backgroundColor="lime"/></region><region backgroundColor="blue"/>"#,
        )
        .unwrap()
        .scene;
        let mut active = vec![];
        assert_eq!(scene.plan(&[], &mut active), [Background(3, Color32::BLUE)]);
        assert_eq!(
            scene.plan(&[2, 2], &mut active),
            [
                Background(3, Color32::BLUE),
                Background(1, Color32::RED),
                Background(2, Color32::GREEN),
                Media(0),
                Media(1)
            ]
        );
        assert_eq!(scene.plan(&[], &mut active), [Background(3, Color32::BLUE)]);
    }

    #[test]
    fn media_subregion_inherits_fit_and_resolves_relative_to_parent() {
        let mut layout =
            layout(r#"<region id="parent" width="50%" right="0" fit="slice"/>"#).unwrap();
        let doc=roxmltree::Document::parse(r#"<img region="parent" width="50%" right="10" top="25%" bottom="25%" backgroundColor="red"/>"#).unwrap();
        let region = layout.resolve(doc.root_element()).unwrap();
        assert_eq!(region.fit, Fit::Slice);
        assert_eq!(
            region.bounds.unwrap(),
            Rect::from_min_size(pos2(590., 100.), vec2(200., 200.))
        );
        assert!(layout.scene.plan(&[], &mut vec![]).is_empty());
        assert_eq!(
            layout.scene.plan(&[region.index], &mut vec![]),
            [Background(2, Color32::RED), Media(0)]
        );
    }

    #[test]
    fn malformed_nested_layouts_fail_validation() {
        for bad in [
            r#"<region id="a"><region regionName="a"/></region>"#,
            r#"<region showBackground="never"/>"#,
            r#"<region><img/></region>"#,
            r#"<region width="0%"/>"#,
        ] {
            assert!(layout(bad).is_err());
        }
        assert!(
            layout(&format!(
                "{}{}",
                "<region>".repeat(65),
                "</region>".repeat(65)
            ))
            .is_err()
        );
    }

    fn animated_region(xml: &str, time: i64) -> (Rect, Rect, Option<Color32>, i32, Option<i64>) {
        let mut layout =
            layout(r#"<region id="r" left="100" top="50" width="400" height="200"/>"#).unwrap();
        let doc = roxmltree::Document::parse(xml).unwrap();
        let n = doc.root_element();
        let mut region = layout.resolve(n).unwrap();
        let animation = &layout.scene.motions[&n.id()];
        let (background, wake) = animation.apply(time.into(), &mut region);
        let next = animation.stack_level(time.into(), &mut region);
        (
            region.bounds.unwrap(),
            region.clip.unwrap(),
            background,
            region.z,
            wake.into_iter().chain(next).min(),
        )
    }

    #[test]
    fn animated_size_stays_anchored_and_restores_automatic_edges() {
        let xml = r#"<img region="r" width="0" right="10%" bottom="20">
            <animate attributeName="width" from="0" to="50%" dur="2s" fill="freeze"/>
            <set attributeName="height" begin="500ms" dur="1s" to="50%"/>
        </img>"#;
        assert!(!animated_region(xml, 0).1.is_positive());
        assert_eq!(
            animated_region(xml, 1000).0,
            Rect::from_min_size(pos2(360., 130.), vec2(100., 100.))
        );
        let (bounds, clip, _, _, wake) = animated_region(xml, 2000);
        assert_eq!(
            bounds,
            Rect::from_min_size(pos2(260., 50.), vec2(200., 180.))
        );
        assert_eq!(clip, bounds);
        assert_eq!(wake, None);
    }

    #[test]
    fn animated_edges_recompute_auto_extent_and_preserve_ancestor_clip() {
        let xml = r#"<brush region="r">
            <animate attributeName="left" values="-100;100" dur="2s"/>
            <set attributeName="right" to="25%" dur="2s"/>
            <animate attributeName="top" values="0;50%" dur="2s"/>
            <set attributeName="bottom" to="10%" dur="2s"/>
        </brush>"#;
        let (bounds, clip, ..) = animated_region(xml, 0);
        assert_eq!(bounds, Rect::from_min_max(pos2(0., 50.), pos2(400., 230.)));
        assert_eq!(clip.min, pos2(100., 50.));
        assert_eq!(
            animated_region(xml, 1000).0,
            Rect::from_min_max(pos2(100., 100.), pos2(400., 230.))
        );
        assert_eq!(
            animated_region(xml, 2000).0,
            Rect::from_min_size(pos2(100., 50.), vec2(400., 200.))
        );
    }

    #[test]
    fn path_and_scalar_animation_share_priority_per_axis() {
        let xml = r#"<video region="r" width="100" height="60">
            <animateMotion dur="2s" from="(0,0)" to="(200,100)"/>
            <animate attributeName="left" begin="500ms" dur="1s" by="40"/>
            <set attributeName="top" begin="500ms" dur="1s" to="10%"/>
        </video>"#;
        assert_eq!(animated_region(xml, 1000).0.min, pos2(220., 70.));
        assert_eq!(animated_region(xml, 1500).0.min, pos2(250., 125.));
    }

    #[test]
    fn animated_background_respects_opacity_and_stacking_updates_keep_activation_order() {
        let xml = r#"<img region="r" z-index="-1" backgroundColor="blue" backgroundOpacity="50%">
            <animateColor attributeName="backgroundColor" from="blue" to="red" dur="2s" fill="freeze"/>
            <set attributeName="z-index" to="2" begin="1s" dur="1s"/>
        </img>"#;
        let (_, _, color, z, wake) = animated_region(xml, 1000);
        assert_eq!(z, 2);
        assert_eq!(wake, Some(0));
        assert_eq!(
            color,
            Some(Color32::from_rgb(128, 0, 128).gamma_multiply(0.5))
        );
        let (_, _, color, z, wake) = animated_region(xml, 2000);
        assert_eq!(color, Some(Color32::RED.gamma_multiply(0.5)));
        assert_eq!((z, wake), (-1, None));
        let scene = layout("<region/><region/>").unwrap().scene;
        let mut activation = vec![];
        let mut plan =
            |z| scene.plan_with_depth(&[1, 2], &mut activation, |i| if i == 0 { z } else { 0 });
        assert_eq!(plan(-1), [Media(0), Media(1)]);
        assert_eq!(plan(2), [Media(1), Media(0)]);
        assert_eq!(plan(0), [Media(0), Media(1)]);
    }

    #[test]
    fn media_override_individual_key_settings_without_changing_the_region() {
        let mut layout=layout(r##"<region id="r" chromaKey="lime" chromaKeyOpacity="25%" chromaKeyTolerance="#050505" mediaBackgroundOpacity="35%"/>"##).unwrap();
        let r = picture(
            &mut layout,
            r#"width="50%" chromaKey="red" mediaBackgroundOpacity="0.9""#,
        );
        assert_eq!(r.chroma.factor([250, 5, 0]), 0.25);
        assert_eq!(r.chroma.factor([0, 255, 0]), 1.);
        assert_eq!(r.media_background_opacity, Some(0.9));
        let other = picture(&mut layout, "");
        assert_eq!(other.chroma.factor([0, 255, 0]), 0.25);
        assert_eq!(other.media_background_opacity, Some(0.35));
        assert_eq!(
            picture(&mut layout, r#"chromaKeyOpacity="100%""#)
                .chroma
                .factor([0, 255, 0]),
            1.
        );
    }

    #[test]
    fn sensitivity_inherits_and_threshold_comparison_includes_equality() {
        let mut layout = layout(r#"<region id="r" sensitivity="50%"/>"#).unwrap();
        let level = picture(&mut layout, r#"width="50%""#).sensitivity;
        assert!(level.captures(|| 0.5));
        assert!(!level.captures(|| 0.499));
        for (value, expected) in [
            ("transparent", false),
            ("opaque", true),
            ("0%", true),
            ("101%", false),
        ] {
            let r = picture(&mut layout, &format!(r#"sensitivity="{value}""#));
            assert_eq!(r.sensitivity.captures(|| unreachable!()), expected);
        }
        assert!(Sensitivity::default().captures(|| 0.));
    }
}
