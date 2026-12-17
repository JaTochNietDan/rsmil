//! SMIL 3 MediaPanZoom. Resolve the source window before layout, then
//! trim the destination and texture coordinates together for transparent edges.
use super::Region;
use super::animation::Track;
use crate::timing::Tick;
use anyhow::{Context, Result, ensure};
use eframe::egui::{Rect, Vec2, pos2, vec2};
use roxmltree::Node;

#[derive(Clone, Copy, Debug)]
pub(super) struct Area {
    values: [f32; 4],
    // One bit per coordinate keeps mixed pixel/percentage crops compact
    // in the visual passed between the scheduler and renderer.
    relative: u8,
}

impl Area {
    const FULL: Self = Self {
        values: [0., 0., 1., 1.],
        relative: 0b1100,
    };

    pub(super) fn parse(value: &str) -> Result<Self> {
        Self::coordinates(value, false)
    }

    fn coordinates(value: &str, delta: bool) -> Result<Self> {
        let mut parts = value.split(',').map(str::trim);
        let mut area = Self {
            values: [0.; 4],
            relative: 0,
        };
        for (i, field) in area.values.iter_mut().enumerate() {
            let s = parts
                .next()
                .context("panZoom requires left, top, width and height")?;
            let percent = s.strip_suffix('%');
            let n = percent
                .or_else(|| s.strip_suffix("px"))
                .unwrap_or(s)
                .parse::<f32>()
                .context("invalid panZoom length")?;
            ensure!(
                n.is_finite() && n.abs() <= 1_000_000. && (delta || i < 2 || n >= 0.),
                "invalid panZoom length {s}"
            );
            *field = if percent.is_some() {
                area.relative |= 1 << i;
                n / 100.
            } else {
                n
            };
        }
        ensure!(parts.next().is_none(), "extra panZoom coordinate");
        Ok(area)
    }

    fn resolve(self, size: Vec2) -> [f32; 4] {
        std::array::from_fn(|i| {
            if self.relative & (1 << i) != 0 {
                self.values[i] * size[i % 2]
            } else {
                self.values[i]
            }
        })
    }
}

pub(super) struct PanZoom {
    base: Area,
    motion: Vec<Track<Area>>,
}

impl PanZoom {
    pub(super) fn parse(
        n: Node,
        default: Option<Area>,
        children: &[super::Animation],
    ) -> Result<Option<Self>> {
        let area = n
            .attribute("panZoom")
            .map(|value| {
                if crate::state::template::dynamic(value) {
                    Ok(Area::FULL)
                } else {
                    Area::parse(value)
                }
            })
            .transpose()?
            .or(default);
        let mut motion = children
            .iter()
            .copied()
            .filter(|c| c.attribute("attributeName") == Some("panZoom"))
            .map(|c| Track::parse_delta(c, Area::parse, |v| Area::coordinates(v, true)))
            .collect::<Result<Vec<_>>>()?;
        if motion.is_empty() && area.is_none() {
            return Ok(None);
        }
        Track::sort(&mut motion);
        let base = area.unwrap_or(Area::FULL);
        Ok(Some(Self { base, motion }))
    }
}

/// The full destination includes transparent padding for region hit testing.
pub struct Projection {
    pub bounds: Rect,
    pub image: Rect,
    pub uv: Rect,
    pub wake: Option<Tick>,
}

pub(super) fn project(
    crop: Option<&PanZoom>,
    region: Region,
    screen: Rect,
    size: Vec2,
    time: impl Into<super::animation::SampleTime>,
) -> Projection {
    let unit = Rect::from_min_max(pos2(0., 0.), pos2(1., 1.));
    let Some(crop) = crop else {
        let bounds = region.content_rect(screen, size);
        return Projection {
            bounds,
            image: bounds,
            uv: unit,
            wake: None,
        };
    };
    let ([x, y, w, h], wake) = Track::stack(
        &crop.motion,
        time,
        region.crop_base.unwrap_or(crop.base).resolve(size),
        |v| v.resolve(size),
    );
    let empty = Projection {
        bounds: Rect::NOTHING,
        image: Rect::NOTHING,
        uv: Rect::NOTHING,
        wake,
    };
    let extent = vec2(w, h);
    if w <= 0. || h <= 0. || !(size / extent).is_finite() {
        return empty;
    }
    let bounds = region.content_rect(screen, extent);
    if !bounds.is_finite() || !bounds.is_positive() {
        return empty;
    }
    let origin = vec2(x, y);
    let lo = origin.max(Vec2::ZERO);
    let hi = (origin + extent).min(size);
    if hi.x <= lo.x || hi.y <= lo.y {
        return Projection { bounds, ..empty };
    }
    let map = |v: Vec2| bounds.min + (v - origin) / extent * bounds.size();
    Projection {
        bounds,
        image: Rect::from_min_max(map(lo), map(hi)),
        uv: Rect::from_min_max((lo / size).to_pos2(), (hi / size).to_pos2()),
        wake,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(xml: &str) -> Result<PanZoom> {
        let doc = roxmltree::Document::parse(xml)?;
        PanZoom::parse(
            doc.root_element(),
            None,
            &super::super::animation::children(doc.root_element(), vec![])?,
        )?
        .context("no panZoom")
    }

    #[test]
    fn crop_precedes_meet_and_preserves_transparent_padding() {
        let crop = parse(r#"<img panZoom="-25%, 10px, 100, 100%"/>"#).unwrap();
        for factor in [0.5, 1., 2.] {
            let screen = Rect::from_min_size(pos2(0., 0.), vec2(800., 400.) * factor);
            let draw = project(Some(&crop), Region::default(), screen, vec2(200., 100.), 0);
            assert_eq!(
                draw.bounds,
                Rect::from_min_max(pos2(200., 0.) * factor, pos2(600., 400.) * factor)
            );
            assert_eq!(
                draw.image,
                Rect::from_min_max(pos2(400., 0.) * factor, pos2(600., 360.) * factor)
            );
            assert_eq!(draw.uv, Rect::from_min_max(pos2(0., 0.1), pos2(0.25, 1.)));
            assert_eq!(draw.wake, None);
        }
    }

    #[test]
    fn empty_or_offscreen_source_does_not_sample_edges() {
        for area in ["0,0,0,1", "200%,0,100%,100%", "-100,0,1,1"] {
            let crop = parse(&format!(r#"<video panZoom="{area}"/>"#)).unwrap();
            let draw = project(
                Some(&crop),
                Region::default(),
                Rect::from_min_size(pos2(0., 0.), vec2(800., 400.)),
                vec2(200., 100.),
                0,
            );
            assert!(!draw.image.is_positive());
        }
    }

    #[test]
    fn interpolation_resolves_units_at_source_size_and_freezes_fractional_repeat() {
        let crop=parse(r#"<img panZoom="0,0,100%,100%"><animate attributeName="panZoom" begin="1s" dur="2s" values="0,0,100%,100%;50%,0,100,50;100,50,50%,50%" keyTimes="0;0.25;1" repeatCount="1.25" fill="freeze"/></img>"#).unwrap();
        let sample = |time| {
            Track::stack(
                &crop.motion,
                time,
                crop.base.resolve(vec2(200., 100.)),
                |v| v.resolve(vec2(200., 100.)),
            )
        };
        assert_eq!(sample(250), ([0., 0., 200., 100.], Some(750)));
        assert_eq!(sample(1250), ([50., 0., 150., 75.], Some(0)));
        assert_eq!(sample(2250), ([100., 25., 100., 50.], Some(0)));
        assert_eq!(sample(3000), ([0., 0., 200., 100.], Some(0)));
        assert_eq!(sample(3500), ([100., 0., 100., 50.], None));
    }

    #[test]
    fn discrete_motion_sleeps_to_next_change_then_removes() {
        let crop=parse(r#"<img><animate attributeName="panZoom" dur="2s" from="0,0,10,10" to="20,20,10,10" calcMode="discrete"/></img>"#).unwrap();
        let sample = |time| {
            Track::stack(
                &crop.motion,
                time,
                crop.base.resolve(vec2(200., 100.)),
                |v| v.resolve(vec2(200., 100.)),
            )
        };
        assert_eq!(sample(500), ([0., 0., 10., 10.], Some(500)));
        assert_eq!(sample(1000), ([20., 20., 10., 10.], Some(1000)));
        assert_eq!(sample(2000), ([0., 0., 200., 100.], None));
    }

    #[test]
    fn invalid_areas_and_keyframes_fail_validation() {
        for area in [
            "1,2,3",
            "1,2,3,4,5",
            "0,0,-1%,10",
            "NaN,0,1,1",
            "0,0,10pxpx,1",
        ] {
            assert!(Area::parse(area).is_err());
        }
        for times in ["0;1", "0;0.5;0.4", "0;NaN;1", "0;1;2"] {
            assert!(parse(&format!(r#"<img><animate attributeName="panZoom" dur="1s" values="0,0,1,1;0,0,2,2;0,0,3,3" keyTimes="{times}"/></img>"#)).is_err());
        }
    }

    #[test]
    fn by_can_shrink_a_crop_with_mixed_relative_units() {
        let crop=parse(r#"<img><animate attributeName="panZoom" by="10%,5,-20%,-10" dur="2s" accumulate="sum" repeatCount="2" fill="freeze"/></img>"#).unwrap();
        let size = vec2(200., 100.);
        let sample = |t| {
            Track::stack(&crop.motion, t, crop.base.resolve(size), |v| {
                v.resolve(size)
            })
            .0
        };
        assert_eq!(sample(1000), [10., 2.5, 180., 95.]);
        assert_eq!(sample(4000), [40., 10., 120., 80.]);
    }
}
