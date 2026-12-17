//! SMIL AudioLayout. Nested levels add in decibels, including media modifiers.
use super::animation::Track;
use crate::timing::Tick;
use anyhow::{Result, bail, ensure};
use roxmltree::Node;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Level {
    Percent(f32),
    Db(f32),
}

impl Level {
    fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        let (value, percent) = if let Some(v) = s.strip_suffix('%') {
            (v, true)
        } else if let Some(v) = s.strip_suffix("dB") {
            (v, false)
        } else {
            bail!("soundLevel requires % or dB")
        };
        let number = value.strip_prefix(['+', '-']).unwrap_or(value);
        ensure!(
            !number.ends_with('.') && number.bytes().all(|b| b.is_ascii_digit() || b == b'.'),
            "invalid soundLevel {s}"
        );
        let n = value.parse::<f32>()?;
        ensure!(
            n.is_finite() && (!percent || n >= 0.),
            "invalid soundLevel {s}"
        );
        Ok(if percent {
            Self::Percent(n)
        } else {
            Self::Db(n)
        })
    }

    fn db(self) -> f64 {
        match self {
            Self::Percent(v) => 20. * (f64::from(v) / 100.).log10(),
            Self::Db(v) => f64::from(v),
        }
    }
}

pub(super) fn region_level(parent: f64, n: Node) -> Result<f64> {
    Ok(parent
        + n.attribute("soundLevel")
            .map(Level::parse)
            .transpose()?
            .map_or(0., Level::db))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Channel {
    Left,
    Right,
    #[default]
    Both,
}

impl Channel {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim() {
            "left" => Self::Left,
            "right" => Self::Right,
            "both" => Self::Both,
            _ => bail!("invalid soundAlign {s}"),
        })
    }
    pub(super) fn resolve(n: Node, default: Self) -> Result<Self> {
        Ok(n.attribute("soundAlign")
            .map(Self::parse)
            .transpose()?
            .unwrap_or(default))
    }
    fn position(self) -> [f32; 1] {
        [match self {
            Self::Left => -1.,
            Self::Both => 0.,
            Self::Right => 1.,
        }]
    }
}

pub struct Sound {
    channel: Channel,
    routing: Vec<Track<Channel>>,
    inherited: f64,
    base: Level,
    tracks: Vec<Track<Level>>,
    decibels: bool,
    pub clip: Tick,
}

impl Sound {
    pub fn parse(n: Node, region: super::Region, clip: Tick) -> Result<Option<Arc<Self>>> {
        let inherited = region.sound_db;
        let channel = Channel::resolve(n, region.channel)?;
        let mut routing = Vec::new();
        for c in n
            .children()
            .filter(|c| c.is_element() && c.attribute("attributeName") == Some("soundAlign"))
        {
            ensure!(
                c.has_tag_name("set")
                    || (c.has_tag_name("animate") && c.attribute("calcMode") == Some("discrete")),
                "soundAlign requires set or discrete animation"
            );
            routing.push(Track::parse(c, Channel::parse)?);
        }
        Track::sort(&mut routing);
        let base = n
            .attribute("soundLevel")
            .map(Level::parse)
            .transpose()?
            .unwrap_or(Level::Db(0.));
        let decibels = std::cell::Cell::new(true);
        let mut tracks = Vec::new();
        for c in n
            .children()
            .filter(|c| c.is_element() && c.attribute("attributeName") == Some("soundLevel"))
        {
            ensure!(
                matches!(c.tag_name().name(), "animate" | "set"),
                "invalid soundLevel animation"
            );
            tracks.push(Track::parse(c, |v| {
                let level = Level::parse(v)?;
                if matches!(level, Level::Percent(_)) {
                    decibels.set(false);
                }
                Ok(level)
            })?);
        }
        if channel == Channel::Both
            && routing.is_empty()
            && tracks.is_empty()
            && inherited + base.db() == 0.
        {
            return Ok(None);
        }
        Track::sort(&mut tracks);
        Ok(Some(Arc::new(Self {
            channel,
            routing,
            inherited,
            base,
            tracks,
            decibels: decibels.get(),
            clip,
        })))
    }

    pub fn routes_channels(&self) -> bool {
        self.channel != Channel::Both || !self.routing.is_empty()
    }

    pub fn position(&self, time: Tick) -> f32 {
        Track::stack(
            &self.routing,
            time,
            self.channel.position(),
            Channel::position,
        )
        .0[0]
    }

    pub fn routing_animated(&self) -> bool {
        !self.routing.is_empty()
    }

    pub fn animated(&self) -> bool {
        !self.tracks.is_empty()
    }

    pub fn gain(&self, time: Tick) -> f64 {
        let db = if self.tracks.is_empty() {
            self.base.db()
        } else {
            // Interpolate dB envelopes in dB and percentage envelopes in amplitude.
            // Use a finite floor for silence during logarithmic interpolation.
            let resolve = |level: Level| {
                [if self.decibels {
                    level.db().clamp(-200., 200.) as f32
                } else {
                    10_f64.powf(level.db().min(200.) / 20.) as f32
                }]
            };
            let ([value], _) = Track::stack(&self.tracks, time, resolve(self.base), resolve);
            if self.decibels {
                if value <= -200. {
                    return 0.;
                }
                f64::from(value)
            } else {
                20. * f64::from(value).log10()
            }
        };
        // The standard GStreamer volume property accepts linear factors 0..10.
        10_f64.powf(((self.inherited + db) / 20.).min(1.))
    }
}
