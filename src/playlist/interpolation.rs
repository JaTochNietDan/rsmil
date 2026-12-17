//! Dynamic attributes live alongside the immutable playlist. A media interval
//! gets its own resolved values, including on a later activation after an edit.
use super::{Inline, Kind, MediaType, ParseContext, resources};
use crate::{
    layout::{Region, parse_color, parse_opacity},
    state::{
        Model,
        template::{Template, dynamic},
    },
    timing::Clip,
};
use anyhow::{Result, ensure};
use eframe::egui::Color32;
use roxmltree::Node;
use std::sync::Arc;
use url::Url;

pub struct Attributes {
    pub source: Option<Template>,
    pub clip: Option<(Option<Template>, Option<Template>)>,
    pub color: Option<Template>,
    pub(super) placement: Option<Box<crate::layout::Placement>>,
    pub measure_text: bool,
    level: Option<Template>,
    align: Option<Template>,
    crop: Option<Template>,
    opacity: Option<Template>,
    background: Option<Template>,
    allow_file: bool,
    pub infer: bool,
    pub text: Option<crate::smil_text::External>,
    infer_text: bool,
}

impl Attributes {
    pub(super) fn parse(n: Node, ctx: &ParseContext) -> Result<Option<Box<Self>>> {
        let attr = |name| {
            n.attribute(name)
                .filter(|s| dynamic(s))
                .map(|s| Template::parse(s, &ctx.schema))
                .transpose()
        };
        let source = attr("src")?;
        let color = if n.has_tag_name("brush") {
            attr("color")?
        } else {
            None
        };
        let placement = ctx.layout.placement(n, &ctx.schema)?;
        let level = attr("soundLevel")?;
        let align = attr("soundAlign")?;
        let crop = attr("panZoom")?;
        let opacity = attr("mediaOpacity")?;
        let background = attr("mediaBackgroundOpacity")?;
        let start = n
            .attribute("clipBegin")
            .or_else(|| n.attribute("clip-begin"));
        let end = n.attribute("clipEnd").or_else(|| n.attribute("clip-end"));
        let clip = if start.is_some_and(dynamic) || end.is_some_and(dynamic) {
            let parse = |s| Template::parse(s, &ctx.schema);
            Some((start.map(parse).transpose()?, end.map(parse).transpose()?))
        } else {
            None
        };
        if source.is_none()
            && clip.is_none()
            && color.is_none()
            && placement.is_none()
            && level.is_none()
            && align.is_none()
            && crop.is_none()
            && opacity.is_none()
            && background.is_none()
        {
            return Ok(None);
        }
        let infer = source.is_some() && n.has_tag_name("ref") && !n.has_attribute("type");
        let infer_text =
            source.is_some() && (infer || (n.has_tag_name("text") && !n.has_attribute("type")));
        Ok(Some(Box::new(Self {
            source,
            clip,
            color,
            placement,
            measure_text: false,
            level,
            align,
            crop,
            opacity,
            background,
            allow_file: ctx.allow_file,
            infer,
            infer_text,
            text: None,
        })))
    }

    fn url(&self, base: &Url, model: &Model) -> Result<Url> {
        if let Some(source) = &self.source {
            let value = source.render(model)?;
            ensure!(
                !value.trim().is_empty(),
                "empty media URL after state interpolation"
            );
            resources::join(base, &value, self.allow_file)
        } else {
            Ok(base.clone())
        }
    }

    fn region(&self, mut region: Region, model: &Model) -> Result<Region> {
        if let Some(placement) = &self.placement {
            placement.apply(model, &mut region)?;
        }
        if let Some(crop) = &self.crop {
            region.set_pan_zoom(&crop.render(model)?)?;
        }
        if let Some(opacity) = &self.opacity {
            region.media_opacity = Some(parse_opacity(opacity.render(model)?.trim())?);
        }
        if let Some(background) = &self.background {
            region.media_background_opacity =
                Some(parse_opacity(background.render(model)?.trim())?);
        }
        Ok(region)
    }

    pub fn render(&self, kind: &Kind, model: &Model) -> Result<Box<Kind>> {
        Ok(Box::new(match kind {
            Kind::Prefetch(src) => Kind::Prefetch(self.url(src, model)?),
            Kind::Inline {
                content,
                region,
                effects,
            } => {
                let mut region = self.region(*region, model)?;
                let content = if let Some(color) = &self.color {
                    let color = parse_color(&color.render(model)?)?.unwrap_or(Color32::TRANSPARENT);
                    region.brush_base = Some(color);
                    Inline::Brush(color)
                } else {
                    content.clone()
                };
                Kind::Inline {
                    content,
                    region,
                    effects: *effects,
                }
            }
            Kind::Media {
                src,
                media_type,
                clip,
                text,
                sound,
                region,
                effects,
            } => {
                let src = self.url(src, model)?;
                let media_type = if self.infer {
                    resources::infer(&src)
                } else {
                    *media_type
                };
                let clip = if let Some((start, end)) = &self.clip {
                    let begin = start.as_ref().map(|t| t.render(model)).transpose()?;
                    let end = end.as_ref().map(|t| t.render(model)).transpose()?;
                    Clip::values(
                        begin.as_deref(),
                        end.as_deref(),
                        media_type == MediaType::Image,
                    )?
                } else {
                    *clip
                };
                ensure!(
                    media_type != MediaType::Image || clip == Clip::default(),
                    "clipping a still image is unsupported"
                );
                let text = if self.infer_text && media_type == MediaType::Text {
                    self.text
                        .as_ref()
                        .or(text.as_deref())
                        .map(|t| Arc::new(t.for_url(&src)))
                } else {
                    text.clone()
                };
                ensure!(
                    self.crop.is_none()
                        || matches!(media_type, MediaType::Video | MediaType::Image),
                    "panZoom requires video or image media"
                );
                let sound = if matches!(media_type, MediaType::Image | MediaType::Text) {
                    ensure!(
                        self.level.is_none() && self.align.is_none(),
                        "soundLevel and soundAlign require audio or video"
                    );
                    None
                } else if let Some(track) = sound
                    && (self.level.is_some()
                        || self.align.is_some()
                        || track.clip != clip.start_ms())
                {
                    let level = self.level.as_ref().map(|t| t.render(model)).transpose()?;
                    let align = self.align.as_ref().map(|t| t.render(model)).transpose()?;
                    track.resolve(level.as_deref(), align.as_deref(), clip.start_ms())?
                } else {
                    sound.clone()
                };
                Kind::Media {
                    src,
                    clip,
                    media_type,
                    text,
                    sound,
                    region: self.region(*region, model)?,
                    effects: *effects,
                }
            }
            _ => unreachable!("only media attributes are interpolated"),
        }))
    }
}
