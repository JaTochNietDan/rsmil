//! A stream can keep a connection alive without ever producing another
//! playable frame. Observe the final sinks, after demuxing and decoding.
//! Probes only update a shared timestamp. No per-frame messages or wakeups.
use super::{gst, watch_progress};
use anyhow::Result;
use gst::prelude::*;
use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) struct Progress {
    origin: Instant,
    through: AtomicU64,
}

impl Progress {
    pub fn attach(element: &gst::Element) -> Arc<Self> {
        let progress = Arc::new(Self::new(Instant::now()));
        let listener = progress.clone();
        // playbin3 builds and may replace the sinks on streaming threads.
        element
            .downcast_ref::<gst::Bin>()
            .expect("playbin3 is a bin")
            .connect_deep_element_added(move |_, _, sink| {
                if !sink.element_flags().contains(gst::ElementFlags::SINK) || sink.is::<gst::Bin>()
                {
                    return;
                }
                if let Some(pad) = sink.static_pad("sink") {
                    listener.observe(&pad);
                }
            });
        progress
    }

    pub(super) fn new(origin: Instant) -> Self {
        Self {
            origin,
            through: AtomicU64::new(0),
        }
    }

    fn observe(self: &Arc<Self>, pad: &gst::Pad) {
        let progress = self.clone();
        let media = AtomicBool::new(false);
        pad.add_probe(
            gst::PadProbeType::BUFFER
                | gst::PadProbeType::BUFFER_LIST
                | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if let Some(event) = info.event() {
                    match event.view() {
                        gst::EventView::Caps(caps) => {
                            let av = caps.caps().structure(0).is_some_and(|s| {
                                s.name().starts_with("audio/") || s.name().starts_with("video/")
                            });
                            media.store(av, Ordering::Relaxed);
                        }
                        gst::EventView::Gap(gap) if media.load(Ordering::Relaxed) => {
                            progress.mark(Instant::now(), gap.get().1);
                        }
                        _ => {}
                    }
                } else if media.load(Ordering::Relaxed) {
                    if let Some(buffer) = info.buffer() {
                        progress.mark(Instant::now(), buffer.duration());
                    } else if let Some(list) = info.buffer_list()
                        && !list.is_empty()
                    {
                        let ns = list
                            .iter()
                            .filter_map(|b| b.duration())
                            .fold(0u64, |total, d| total.saturating_add(d.nseconds()));
                        progress.mark(
                            Instant::now(),
                            Some(gst::ClockTime::from_nseconds(
                                ns.min(gst::ClockTime::MAX.nseconds()),
                            )),
                        );
                    }
                }
                gst::PadProbeReturn::Ok
            },
        );
    }

    fn mark(&self, now: Instant, duration: Option<gst::ClockTime>) {
        let elapsed = now.saturating_duration_since(self.origin).as_nanos() as u64;
        // Respect a long frame or intentional gap, even if the other stream
        // has shorter buffers. Ignore implausible durations from bad headers.
        let span = duration
            .filter(|d| d.seconds() <= 86400)
            .map_or(0, |d| d.nseconds());
        self.through
            .fetch_max(elapsed.saturating_add(span), Ordering::Relaxed);
    }

    pub fn started(&self) {
        self.mark(Instant::now(), None);
    }

    // An exclusive container can suspend a long frame halfway through.
    // Preserve its remaining duration and give resumed media a fresh timeout.
    pub fn unpause(&self, at: Instant, now: Instant) {
        let elapsed = now.saturating_duration_since(self.origin).as_nanos() as u64;
        let delay = now.saturating_duration_since(at).as_nanos() as u64;
        let _ = self
            .through
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |through| {
                Some(through.saturating_add(delay).max(elapsed))
            });
    }

    pub fn check(&self, deadline: &Cell<Option<Instant>>, now: Instant) -> Result<()> {
        let since = self.origin + Duration::from_nanos(self.through.load(Ordering::Relaxed));
        watch_progress(deadline, since, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_move_with_presentation_and_respect_long_frames() {
        let start = Instant::now();
        let progress = Progress::new(start);
        let deadline = Cell::new(None);
        let at = |seconds| start + Duration::from_secs(seconds);
        progress.mark(at(12), Some(gst::ClockTime::from_seconds(45)));
        progress.mark(at(13), Some(gst::ClockTime::from_mseconds(20)));
        progress.check(&deadline, at(60)).unwrap();
        assert_eq!(deadline.get(), Some(at(87)));
        assert!(progress.check(&deadline, at(87)).is_err());
        deadline.set(None);
        progress.mark(at(88), None);
        progress.check(&deadline, at(88)).unwrap();
        assert_eq!(deadline.get(), Some(at(118)));
    }

    #[test]
    fn priority_pause_preserves_unplayed_part_of_a_long_frame() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let progress = Progress::new(start);
        let deadline = Cell::new(None);
        progress.mark(start, Some(gst::ClockTime::from_seconds(90)));
        progress.unpause(at(10), at(130));
        progress.check(&deadline, at(200)).unwrap();
        assert_eq!(deadline.get(), Some(at(240)));
        assert!(progress.check(&deadline, at(240)).is_err());
    }

    #[test]
    fn only_media_sink_buffers_extend_the_deadline() -> Result<()> {
        gst::init()?;
        for (caps, media) in [
            ("audio/x-raw", true),
            ("video/x-raw", true),
            ("text/x-raw", false),
        ] {
            let pipeline = gst::Pipeline::new();
            let progress = Progress::attach(pipeline.upcast_ref());
            let source = gstreamer_app::AppSrc::builder()
                .caps(&gst::Caps::builder(caps).build())
                .format(gst::Format::Time)
                .build();
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .build()?;
            pipeline.add_many([source.upcast_ref::<gst::Element>(), &sink])?;
            source.link(&sink)?;
            let bus = pipeline.bus().unwrap();
            pipeline.set_state(gst::State::Playing)?;
            let mut buffer = gst::Buffer::with_size(16)?;
            let data = buffer.get_mut().unwrap();
            data.set_pts(gst::ClockTime::ZERO);
            data.set_duration(gst::ClockTime::from_seconds(40));
            source.push_buffer(buffer)?;
            source.end_of_stream()?;
            let msg = bus.timed_pop_filtered(
                gst::ClockTime::from_seconds(3),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
            pipeline.set_state(gst::State::Null)?;
            assert_eq!(msg.unwrap().type_(), gst::MessageType::Eos);
            let deadline = Cell::new(None);
            let now = progress.origin + Duration::from_secs(60);
            assert_eq!(progress.check(&deadline, now).is_ok(), media, "{caps}");
        }
        Ok(())
    }
}
