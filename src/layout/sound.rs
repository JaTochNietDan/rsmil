//! SMIL AudioLayout. Nested levels add in decibels, including media modifiers.
use super::animation::{Filter, Track};
use crate::transition::Effects;
use crate::{state::template::dynamic, timing::Tick};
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

#[derive(Clone)]
struct Envelope {
    track: Track<Level>,
    decibels: bool,
}

struct Fades {
    effects: Effects,
    inline: Vec<Filter>,
}

#[derive(Clone)]
pub struct Sound {
    fades: Option<Arc<Fades>>,
    channel: Channel,
    routing: Arc<[Track<Channel>]>,
    inherited: f64,
    base: Level,
    tracks: Arc<[Envelope]>,
    pub clip: Tick,
}

impl Sound {
    pub fn parse(
        n: Node,
        region: super::Region,
        clip: Tick,
        effects: Effects,
        children: &[super::Animation],
    ) -> Result<Option<Arc<Self>>> {
        let inherited = region.sound_db;
        let align = n.attribute("soundAlign");
        let level = n.attribute("soundLevel");
        let channel = if align.is_some_and(dynamic) {
            region.channel
        } else {
            Channel::resolve(n, region.channel)?
        };
        let mut routing = Vec::new();
        for c in children
            .iter()
            .copied()
            .filter(|c| c.attribute("attributeName") == Some("soundAlign"))
        {
            ensure!(
                c.has_tag_name("set")
                    || (c.has_tag_name("animate") && c.attribute("calcMode") == Some("discrete")),
                "soundAlign requires set or discrete animation"
            );
            routing.push(Track::parse(c, Channel::parse)?);
        }
        Track::sort(&mut routing);
        let base = level
            .filter(|s| !dynamic(s))
            .map(Level::parse)
            .transpose()?
            .unwrap_or(Level::Db(0.));
        let mut tracks = Vec::new();
        for c in children
            .iter()
            .copied()
            .filter(|c| c.attribute("attributeName") == Some("soundLevel"))
        {
            ensure!(
                matches!(c.tag_name().name(), "animate" | "set"),
                "invalid soundLevel animation"
            );
            let decibels = std::cell::Cell::new(true);
            let track = Track::parse(c, |v| {
                let level = Level::parse(v)?;
                if matches!(level, Level::Percent(_)) {
                    decibels.set(false);
                }
                Ok(level)
            })?;
            // A relative change is expressed in the unit of the offset.
            let unit = c
                .attribute("by")
                .filter(|_| !c.has_attribute("values") && !c.has_attribute("to"));
            tracks.push(Envelope {
                track,
                decibels: unit.map_or(decibels.get(), |s| s.trim().ends_with("dB")),
            });
        }
        let inline = Filter::audio(children)?;
        let fades = (effects.has_audio() || !inline.is_empty())
            .then(|| Arc::new(Fades { effects, inline }));
        if fades.is_none()
            && !align.is_some_and(dynamic)
            && !level.is_some_and(dynamic)
            && channel == Channel::Both
            && routing.is_empty()
            && tracks.is_empty()
            && inherited + base.db() == 0.
        {
            return Ok(None);
        }
        tracks.sort_unstable_by_key(|e| e.track.key());
        let sound = Self {
            fades,
            channel,
            routing: routing.into(),
            inherited,
            base,
            tracks: tracks.into(),
            clip,
        };
        Ok(Some(Arc::new(sound)))
    }

    fn neutral(&self) -> bool {
        self.fades.is_none()
            && !self.routes_channels()
            && !self.animated()
            && self.inherited + self.base.db() == 0.
    }

    // Resolve once per media activation. Keyframes stay shared across runs.
    pub fn resolve(
        &self,
        level: Option<&str>,
        align: Option<&str>,
        clip: Tick,
    ) -> Result<Option<Arc<Self>>> {
        let mut sound = self.clone();
        sound.clip = clip;
        if let Some(value) = level {
            sound.base = Level::parse(value)?;
        }
        if let Some(value) = align {
            sound.channel = Channel::parse(value)?;
        }
        Ok((!sound.neutral()).then(|| Arc::new(sound)))
    }

    pub fn routes_channels(&self) -> bool {
        self.channel != Channel::Both || !self.routing.is_empty()
    }

    pub fn position(&self, time: impl Into<super::animation::SampleTime>) -> f32 {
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

    pub fn fading(&self) -> bool {
        self.fades.is_some()
    }

    pub fn linear_fades(&self) -> Option<Effects> {
        let f = self.fades.as_ref()?;
        (f.inline.is_empty() && !self.animated()).then_some(f.effects)
    }

    pub fn level_at(&self, simple: Tick, iteration_start: Tick, duration: Tick) -> f64 {
        let time =
            super::animation::SampleTime::new(simple, iteration_start).with_duration(duration);
        let gain = self.gain(time);
        let Some(fades) = &self.fades else {
            return gain;
        };
        let factor = Filter::gain(&fades.inline, time).unwrap_or_else(|| {
            fades
                .effects
                .audio_gain(iteration_start.saturating_add(simple), duration)
        });
        gain * factor
    }

    pub fn gain(&self, time: impl Into<super::animation::SampleTime>) -> f64 {
        // Keep the stack in dB between envelopes. Each track interpolates
        // in its own units, independent of earlier or future tracks.
        let (db, _) = Track::compose(
            &self.tracks,
            time.into(),
            self.base.db(),
            |e| &e.track,
            |e, at, base| {
                let unit = |db: f64| {
                    if e.decibels {
                        db.clamp(-200., 200.) as f32
                    } else {
                        10_f64.powf(db.min(200.) / 20.) as f32
                    }
                };
                let ([value], wake) = e
                    .track
                    .evaluate(at, [unit(base)], |level| [unit(level.db())]);
                let db = if e.decibels {
                    if value <= -200. {
                        f64::NEG_INFINITY
                    } else {
                        f64::from(value)
                    }
                } else {
                    20. * f64::from(value).log10()
                };
                (db, wake)
            },
        );
        // The standard GStreamer volume property accepts linear factors 0..10.
        10_f64.powf(((self.inherited + db) / 20.).min(1.))
    }
}
