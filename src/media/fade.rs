//! Feed SMIL levels to GStreamer's volume controller in stream time.
//! Linear fades use a fixed number of points. For animated levels or
//! inline filters, keep only the current buffer’s envelope.
use crate::{layout::Sound, timing::Tick, transition::Visual};
use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer_controller::{
    DirectControlBinding, InterpolationControlSource, InterpolationMode, prelude::*,
};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

#[derive(Clone, Copy)]
pub(super) struct Timing {
    pub offset: Tick,
    pub iteration_start: Tick,
    pub duration: Tick,
    pub natural: bool,
}

impl From<Visual> for Timing {
    fn from(v: Visual) -> Self {
        Self {
            offset: v.simple_offset,
            iteration_start: v.offset.saturating_sub(v.simple_offset),
            duration: v.active_duration,
            natural: v.natural_active_end,
        }
    }
}

#[derive(Clone)]
pub(super) struct NaturalEnd {
    limit: Arc<AtomicI64>,
    clip: Tick,
}
impl NaturalEnd {
    pub fn new(duration: Tick, clip: Tick) -> Self {
        Self {
            limit: Arc::new(AtomicI64::new(duration)),
            clip,
        }
    }
    pub fn duration(&self) -> Tick {
        self.limit.load(Ordering::Relaxed)
    }

    pub fn update(self, source_end: Tick) {
        self.limit.fetch_min(
            source_end.saturating_sub(self.clip).max(0),
            Ordering::Relaxed,
        );
    }
}

pub(super) fn install(
    filter: &gst::Element,
    sound: Arc<Sound>,
    timing: Timing,
    measured: Option<&NaturalEnd>,
) -> Result<()> {
    let controller = InterpolationControlSource::new();
    controller.set_mode(InterpolationMode::Linear);
    let binding = DirectControlBinding::new_absolute(filter, "volume", &controller);
    filter.add_control_binding(&binding)?;
    let measured = measured.cloned();
    let duration = move || {
        measured
            .as_ref()
            .map_or(timing.duration, NaturalEnd::duration)
    };
    if let Some(effects) = sound.linear_fades() {
        // The clip and each repeat use source timestamps. Project the
        // transition boundaries onto this iteration's source timeline.
        let schedule = move |duration: Tick| {
            let enter = effects.enter.map_or(0, |e| e.duration);
            let exit = duration.saturating_sub(effects.exit.map_or(0, |e| e.duration));
            controller.unset_all();
            for t in [
                timing.iteration_start,
                enter.saturating_sub(1),
                enter,
                exit.saturating_sub(1),
                exit,
                duration,
            ] {
                if t < timing.iteration_start || t == Tick::MAX {
                    continue;
                }
                let simple = t.saturating_sub(timing.iteration_start);
                let ms = simple.saturating_add(sound.clip) as u64;
                if ms <= gst::ClockTime::MAX.mseconds() {
                    controller.set(
                        gst::ClockTime::from_mseconds(ms),
                        sound.level_at(simple, timing.iteration_start, duration),
                    );
                }
            }
        };
        schedule(timing.duration);
        if timing.natural {
            // Source duration becomes available during preroll. Publish the
            // new points on the streaming thread before the next buffer.
            let sink = filter
                .static_pad("sink")
                .context("missing fade filter input")?;
            sink.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let duration = duration();
                if duration != timing.duration {
                    schedule(duration);
                    return gst::PadProbeReturn::Remove;
                }
                gst::PadProbeReturn::Ok
            })
            .context("installing audio duration probe")?;
        }
        return Ok(());
    }
    let sink = filter
        .static_pad("sink")
        .context("missing fade filter input")?;
    sink.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        if let Some(buffer) = info.buffer()
            && let Some(pts) = buffer.pts()
            && let Some(segment) = pad.sticky_event::<gst::event::Segment>(0)
            && let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>()
            && let Some(time) = segment.to_stream_time(pts)
        {
            let duration = duration();
            let first = time.mseconds();
            let span = buffer
                .duration()
                .map_or(50, |d| d.mseconds().saturating_add(2));
            let last = first
                .saturating_add(span)
                .min(gst::ClockTime::MAX.mseconds());
            // One millisecond is the SMIL clock resolution. Bound work for
            // unusual buffers and interpolate between adjacent control points.
            let steps = (last - first).clamp(1, 128);
            controller.unset_all();
            for i in 0..=steps {
                let t = first + (last - first) * i / steps;
                let simple = (t as Tick).saturating_sub(sound.clip).max(0);
                controller.set(
                    gst::ClockTime::from_mseconds(t),
                    sound.level_at(simple, timing.iteration_start, duration),
                );
            }
        }
        gst::PadProbeReturn::Ok
    })
    .context("installing audio fade")?;
    Ok(())
}
