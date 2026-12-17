//! SMIL 3 MediaPanZoom. Resolve the source window before layout, then
//! trim the destination and texture coordinates together for transparent edges.
use super::Region;
use crate::timing::{Tick, clock};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{Rect, Vec2, pos2, vec2};
use roxmltree::Node;

#[derive(Clone, Copy)]
pub(super) struct Area([Length; 4]);

#[derive(Clone, Copy)]
enum Length {
    Px(f32),
    Fraction(f32),
}

impl Area {
    const FULL: Self = Self([
        Length::Px(0.),
        Length::Px(0.),
        Length::Fraction(1.),
        Length::Fraction(1.),
    ]);

    pub(super) fn parse(value: &str) -> Result<Self> {
        let mut parts = value.split(',').map(str::trim);
        let mut area = Self::FULL;
        for (i, field) in area.0.iter_mut().enumerate() {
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
                n.is_finite() && n.abs() <= 1_000_000. && (i < 2 || n >= 0.),
                "invalid panZoom length {s}"
            );
            *field = if percent.is_some() {
                Length::Fraction(n / 100.)
            } else {
                Length::Px(n)
            };
        }
        ensure!(parts.next().is_none(), "extra panZoom coordinate");
        Ok(area)
    }

    fn resolve(self, size: Vec2) -> [f32; 4] {
        std::array::from_fn(|i| match self.0[i] {
            Length::Px(v) => v,
            Length::Fraction(v) => v * size[i % 2],
        })
    }
}

pub(super) struct PanZoom {
    base: Area,
    motion: Option<Motion>,
}

struct Motion {
    begin: Tick,
    dur: Tick,
    count: f64,
    freeze: bool,
    discrete: bool,
    frames: Vec<(f64, Area)>,
}

impl Motion {
    fn parse(n: Node, base: Area) -> Result<Self> {
        ensure!(
            n.has_tag_name("animate")
                && n.tag_name().namespace() == n.parent_element().unwrap().tag_name().namespace()
                && n.attribute("attributeName") == Some("panZoom")
                && !n.children().any(|c| c.is_element()),
            "expected animate targeting panZoom"
        );
        crate::playlist::attributes(
            n,
            &[
                "attributeName",
                "values",
                "from",
                "to",
                "begin",
                "dur",
                "repeatCount",
                "fill",
                "calcMode",
                "keyTimes",
            ],
        )?;
        for attr in ["min", "max", "fillDefault", "restart", "restartDefault"] {
            ensure!(
                !n.has_attribute(attr),
                "unsupported panZoom animation attribute {attr}"
            );
        }
        let begin = clock(n.attribute("begin").unwrap_or("0"))?;
        let dur = clock(
            n.attribute("dur")
                .context("panZoom animation requires dur")?,
        )?;
        ensure!(dur > 0, "invalid panZoom animation duration");
        let count = match n.attribute("repeatCount").unwrap_or("1") {
            "indefinite" => f64::INFINITY,
            v => {
                let c = v.parse::<f64>()?;
                ensure!(c.is_finite() && c > 0., "invalid animation repeatCount");
                c
            }
        };
        let discrete = match n.attribute("calcMode").unwrap_or("linear") {
            "linear" => false,
            "discrete" => true,
            v => bail!("unsupported panZoom calcMode {v}"),
        };
        let freeze = match n.attribute("fill").unwrap_or("remove") {
            "remove" => false,
            "freeze" | "hold" => true,
            v => bail!("unsupported panZoom animation fill {v}"),
        };
        let areas = if let Some(list) = n.attribute("values") {
            list.trim()
                .trim_end_matches(';')
                .split(';')
                .map(Area::parse)
                .collect::<Result<Vec<_>>>()?
        } else {
            vec![
                n.attribute("from")
                    .map(Area::parse)
                    .transpose()?
                    .unwrap_or(base),
                Area::parse(
                    n.attribute("to")
                        .context("panZoom animation requires values or to")?,
                )?,
            ]
        };
        let times = if let Some(keys) = n.attribute("keyTimes") {
            let times = keys
                .trim()
                .trim_end_matches(';')
                .split(';')
                .map(|s| s.trim().parse::<f64>())
                .collect::<Result<Vec<_>, _>>()?;
            ensure!(
                times.len() == areas.len()
                    && times.first() == Some(&0.)
                    && times.windows(2).all(|w| w[0] <= w[1] && w[1] <= 1.)
                    && (discrete || times.last() == Some(&1.)),
                "invalid panZoom keyTimes"
            );
            times
        } else {
            let segments = if discrete {
                areas.len()
            } else {
                (areas.len() - 1).max(1)
            };
            (0..areas.len())
                .map(|i| i as f64 / segments as f64)
                .collect()
        };
        Ok(Self {
            begin,
            dur,
            count,
            freeze,
            discrete,
            frames: times.into_iter().zip(areas).collect(),
        })
    }

    fn sample(&self, time: Tick, size: Vec2, base: Area) -> ([f32; 4], Option<Tick>) {
        if time < self.begin {
            return (base.resolve(size), Some(self.begin - time));
        }
        let elapsed = time - self.begin;
        let cycles = elapsed as f64 / self.dur as f64;
        let done = cycles >= self.count;
        if done && !self.freeze {
            return (base.resolve(size), None);
        }
        let phase = if done {
            if self.count.fract() == 0. {
                1.
            } else {
                self.count.fract()
            }
        } else {
            (elapsed % self.dur) as f64 / self.dur as f64
        };
        let next = self.frames.partition_point(|(t, _)| *t <= phase);
        let (start, a) = self.frames[next - 1];
        let mut result = a.resolve(size);
        let mut wake = None;
        if !done {
            let until = self.frames.get(next).map_or(1., |p| p.0) - phase;
            wake = Some(
                (until.min(self.count - cycles) * self.dur as f64)
                    .ceil()
                    .max(1.) as Tick,
            );
        }
        if !self.discrete
            && let Some((end, b)) = self.frames.get(next)
        {
            let progress = ((phase - start) / (end - start)) as f32;
            for (x, y) in result.iter_mut().zip(b.resolve(size)) {
                *x += (y - *x) * progress;
            }
            if !done {
                wake = Some(0);
            }
        }
        (result, wake)
    }
}

impl PanZoom {
    pub(super) fn parse(n: Node, default: Option<Area>) -> Result<Option<Self>> {
        let area = n
            .attribute("panZoom")
            .map(Area::parse)
            .transpose()?
            .or(default);
        let mut children = n.children().filter(Node::is_element);
        let child = children.next();
        if child.is_none() && area.is_none() {
            return Ok(None);
        }
        ensure!(
            children.next().is_none(),
            "only one panZoom animation is supported per media object"
        );
        let base = area.unwrap_or(Area::FULL);
        let motion = child.map(|c| Motion::parse(c, base)).transpose()?;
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
    time: Tick,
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
    let ([x, y, w, h], wake) = match &crop.motion {
        Some(m) => m.sample(time, size, crop.base),
        None => (crop.base.resolve(size), None),
    };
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
        PanZoom::parse(doc.root_element(), None)?.context("no panZoom")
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
            crop.motion
                .as_ref()
                .unwrap()
                .sample(time, vec2(200., 100.), crop.base)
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
            crop.motion
                .as_ref()
                .unwrap()
                .sample(time, vec2(200., 100.), crop.base)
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
}
