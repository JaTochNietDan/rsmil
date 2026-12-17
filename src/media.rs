use crate::{
    player::{Decoder, Playback, exclusive::Pause},
    playlist::MediaType,
    timing::{Clip, Tick},
};
use anyhow::{Context, Result, bail};
use gst::prelude::*;
use gstreamer as gst;
use std::{
    cell::Cell,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};
use url::Url;
mod fade;
mod progress;

#[derive(Clone)]
pub struct Engine {
    downloads: crate::downloads::Downloads,
    stream: bool,
    display: Option<crate::display::Display>,
    wake: mpsc::SyncSender<()>,
    pub failures: Rc<Cell<usize>>,
    pub deadline: Rc<Cell<Option<Instant>>>,
    continuous: bool,
}

impl Engine {
    pub fn new(
        display: Option<crate::display::Display>,
        wake: mpsc::SyncSender<()>,
        cache: crate::cache::Cache,
        stream: bool,
        continuous: bool,
    ) -> Result<Self> {
        gst::init().context("initializing GStreamer")?;
        Ok(Self {
            downloads: crate::downloads::Downloads::new(cache, wake.clone()),
            stream,
            display,
            wake,
            failures: Rc::new(Cell::new(0)),
            deadline: Default::default(),
            continuous,
        })
    }
}

struct Pipeline {
    progress: Option<std::sync::Arc<progress::Progress>>,
    audio_end: Option<fade::NaturalEnd>,
    element: gst::Element,
    events: mpsc::Receiver<gst::Message>,
    src: Url,
    media_type: MediaType,
    paused: Option<Instant>,
    preroll: Option<Instant>,
    expected_end: Option<Instant>,
    buffering: bool,
    deadline: Rc<Cell<Option<Instant>>>,
    clip: Clip,
    live: bool,
    output: Option<crate::display::Output>,
}

impl Decoder for Engine {
    fn area_changed(&self, node: roxmltree::NodeId, span: crate::area::events::Span) {
        if let Some(display) = &self.display {
            display.area_changed(node, span);
        }
    }
    fn continuous(&self) -> bool {
        self.continuous
    }

    fn inline(
        &self,
        content: crate::playlist::Inline,
        visual: crate::transition::Visual,
        offset: Tick,
    ) -> Box<dyn Playback> {
        match &self.display {
            Some(display) => Box::new(display.inline(content, visual, offset)),
            None => Box::new(HeadlessInline),
        }
    }

    fn failed(&self, err: anyhow::Error) {
        eprintln!("{err:#}");
        self.failures.set(self.failures.get().saturating_add(1));
    }

    fn lookahead(&self, url: &Url, text: bool) {
        if self.stream || url.scheme() == "file" {
            return;
        }
        if text {
            let _ = self.downloads.text(url, true, false);
        } else {
            self.downloads.warm(url);
        }
    }
    fn prefetch(&self, url: &Url) -> Result<Box<dyn Playback>> {
        let ticket = if self.stream || url.scheme() == "file" {
            None
        } else if crate::smil_text::text_path(url) {
            self.downloads.text(url, true, false)
        } else {
            self.downloads.prefetch(url)
        };
        Ok(Box::new(Prefetch(ticket)))
    }
    fn start(
        &self,
        src: &Url,
        clip: Clip,
        media_type: MediaType,
        text: Option<std::sync::Arc<crate::smil_text::External>>,
        sound: Option<std::sync::Arc<crate::layout::Sound>>,
        visual: crate::transition::Visual,
    ) -> Result<Box<dyn Playback>> {
        if let Some(text) = text {
            let ticket = self
                .downloads
                .text(src, false, self.stream)
                .context("too many simultaneous text downloads")?;
            return Ok(Box::new(TextPlayback {
                ticket: Some(ticket),
                text,
                clip,
                visual,
                display: self.display.clone(),
                output: None,
                deadline: self.deadline.clone(),
                duration: Tick::MAX,
            }));
        }
        if !self.stream && src.scheme() != "file" {
            let ticket = self.downloads.request(src)?;
            return Ok(Box::new(Pending {
                ticket: Some(ticket),
                engine: self.clone(),
                media_type,
                sound,
                visual,
                clip,
                paused: None,
                started: Instant::now(),
                playback: None,
                asset: None,
            }));
        }
        self.open(src, clip, media_type, sound, visual, None)
    }
}

struct TextPlayback {
    ticket: Option<crate::downloads::Ticket>,
    text: std::sync::Arc<crate::smil_text::External>,
    clip: Clip,
    visual: crate::transition::Visual,
    display: Option<crate::display::Display>,
    output: Option<crate::display::Output>,
    deadline: Rc<Cell<Option<Instant>>>,
    duration: Tick,
}

impl Playback for TextPlayback {
    fn pause(&mut self, mode: Option<Pause>) -> Result<()> {
        if let Some((_, at)) = self.visual.paused.take() {
            self.visual.started += at.elapsed();
        }
        self.visual.paused = mode.map(|m| (m, Instant::now()));
        if let Some(out) = &self.output {
            out.pause_visual(mode);
        }
        Ok(())
    }
    fn freeze(self: Box<Self>) -> Option<Box<dyn Playback>> {
        Box::new(self.output?).freeze()
    }
    fn discrete(&self) -> bool {
        self.duration == 0
    }
    fn remaining(&self) -> Option<Tick> {
        (self.duration != Tick::MAX).then(|| {
            self.duration
                .saturating_sub(self.visual.simple_time())
                .max(0)
        })
    }
    fn finished(&mut self) -> Result<bool> {
        if let Some(ticket) = &self.ticket {
            let Some(asset) = ticket.poll()? else {
                return Ok(false);
            };
            let crate::cache::Body::Text(data) = &asset.body else {
                bail!("expected external text");
            };
            let (content, duration) = self
                .text
                .decode(data, self.visual.region.logical_size())
                .context("decoding external text")?;
            self.ticket = None;
            let start = self.clip.start_ms();
            self.duration = self
                .clip
                .duration_ms()
                .unwrap_or(Tick::MAX)
                .min(duration.saturating_sub(start).max(0));
            if self.duration > 0 {
                self.visual.measure_duration(self.duration);
            }
            if let Some(display) = &self.display {
                self.output = Some(display.inline(
                    crate::playlist::Inline::Text(std::sync::Arc::new(content)),
                    self.visual,
                    start.saturating_add(self.visual.simple_offset),
                ));
            }
        }
        if self.discrete() {
            return Ok(false);
        }
        if let Some(left) = self.remaining() {
            if left == 0 {
                if let Some(out) = &self.output {
                    out.freeze_text();
                }
                return Ok(true);
            }
            if let Some(at) = Instant::now().checked_add(Duration::from_millis(left as u64)) {
                self.deadline
                    .set(Some(self.deadline.get().map_or(at, |old| old.min(at))));
            }
        }
        Ok(false)
    }
}

struct HeadlessInline;
impl Playback for HeadlessInline {
    fn finished(&mut self) -> Result<bool> {
        Ok(false)
    }
}

struct Prefetch(Option<crate::downloads::Ticket>);
impl Playback for Prefetch {
    fn finished(&mut self) -> Result<bool> {
        match &self.0 {
            Some(ticket) => Ok(ticket.poll()?.is_some()),
            None => Ok(true),
        }
    }
}

struct Pending {
    ticket: Option<crate::downloads::Ticket>,
    engine: Engine,
    sound: Option<std::sync::Arc<crate::layout::Sound>>,
    media_type: MediaType,
    clip: Clip,
    visual: crate::transition::Visual,
    paused: Option<Instant>,
    started: Instant,
    playback: Option<Box<dyn Playback>>,
    asset: Option<crate::cache::SharedAsset>,
}
impl Playback for Pending {
    fn discrete(&self) -> bool {
        self.media_type == MediaType::Image
    }

    fn pause(&mut self, mode: Option<Pause>) -> Result<()> {
        if let Some(p) = &mut self.playback {
            return p.pause(mode);
        }
        if let Some(at) = self.paused.take() {
            let delay = at.elapsed();
            self.started += delay;
            self.visual.started += delay;
        }
        self.paused = mode.map(|_| Instant::now());
        Ok(())
    }

    fn remaining(&self) -> Option<Tick> {
        self.playback.as_ref()?.remaining()
    }
    fn freeze(mut self: Box<Self>) -> Option<Box<dyn Playback>> {
        if self.media_type == MediaType::Image {
            self.visual.frozen_time = Some(self.visual.simple_time());
            if let Some(playback) = self.playback.take() {
                self.playback = playback.freeze();
            }
            return Some(self);
        }
        self.playback.take()?.freeze()
    }
    fn finished(&mut self) -> Result<bool> {
        if self.playback.is_none() {
            let Some(asset) = self
                .ticket
                .as_ref()
                .context("missing download ticket")?
                .poll()?
            else {
                return Ok(false);
            };
            // A response header can supply a more specific type than the
            // document, particularly for extensionless ref URLs.
            if let Some(ty) = asset.media_type {
                self.media_type = ty;
            }
            let clip = self.clip.advance(self.started.elapsed());
            if clip.expired() {
                return Ok(true);
            }
            self.playback = Some(self.engine.open(
                &asset.playback_url()?,
                clip,
                self.media_type,
                self.sound.take(),
                self.visual,
                if let crate::cache::Body::Image(bytes) = &asset.body {
                    Some(bytes.clone())
                } else {
                    None
                },
            )?);
            self.ticket = None;
            if matches!(asset.body, crate::cache::Body::Disk { .. }) {
                self.asset = Some(asset);
            }
        }
        self.playback.as_mut().unwrap().finished()
    }
}

impl Engine {
    fn open(
        &self,
        src: &Url,
        clip: Clip,
        media_type: MediaType,
        sound: Option<std::sync::Arc<crate::layout::Sound>>,
        visual: crate::transition::Visual,
        image: Option<std::sync::Arc<[u8]>>,
    ) -> Result<Box<dyn Playback>> {
        let element = gst::ElementFactory::make("playbin3")
            .property(
                "uri",
                if image.is_some() {
                    "appsrc://"
                } else {
                    src.as_str()
                },
            )
            .build()?;
        let progress =
            (media_type != MediaType::Image).then(|| progress::Progress::attach(&element));
        if let Some(bytes) = image {
            let bytes = std::sync::Mutex::new(Some(bytes));
            element.connect("source-setup", false, move |args| {
                let source = args.get(1)?.get::<gstreamer_app::AppSrc>().ok()?;
                let data = bytes.lock().ok()?.take()?;
                source.set_size(data.len() as i64);
                let _ = source.push_buffer(gst::Buffer::from_slice(data));
                let _ = source.end_of_stream();
                None
            });
        }
        let audio_end = configure_audio(&element, media_type, sound, visual.into())?;
        if self.display.is_none() {
            for name in ["video-sink", "audio-sink"] {
                let sink = gst::ElementFactory::make("fakesink")
                    .property("sync", true)
                    .build()?;
                element.set_property(name, sink);
            }
        }
        let output = self.display.as_ref().and_then(|display| {
            if media_type == MediaType::Audio {
                display.audio_links(visual)
            } else {
                Some(display.attach(&element, visual, media_type == MediaType::Image))
            }
        });
        let (sender, events) = mpsc::channel();
        let wake = self.wake.clone();
        element
            .bus()
            .context("missing playbin bus")?
            .set_sync_handler(move |_, message| {
                if matches!(
                    message.type_(),
                    gst::MessageType::Error
                        | gst::MessageType::Eos
                        | gst::MessageType::AsyncDone
                        | gst::MessageType::Buffering
                ) {
                    let _ = sender.send(message.to_owned());
                    let _ = wake.try_send(());
                }
                gst::BusSyncReply::Drop
            });
        let mut pipeline = Pipeline {
            progress,
            audio_end,
            events,
            element,
            src: src.clone(),
            media_type,
            paused: None,
            preroll: Some(Instant::now()),
            expected_end: None,
            buffering: false,
            deadline: self.deadline.clone(),
            clip,
            live: false,
            output,
        };
        if pipeline.element.set_state(gst::State::Paused)? == gst::StateChangeSuccess::NoPreroll {
            pipeline.live = true;
            pipeline.preroll = None;
            pipeline.element.set_state(gst::State::Playing)?;
        }
        Ok(Box::new(pipeline))
    }
}

impl Pipeline {
    fn ready(&mut self, opened: Instant) -> Result<bool> {
        if self.media_type == MediaType::Image {
            // The sink has already published the preroll sample to the display.
            // Its owned buffer survives pipeline shutdown, including a late upload.
            self.element.set_state(gst::State::Null)?;
            return Ok(false);
        }
        let clip = self.clip.advance(opened.elapsed());
        let duration = self
            .element
            .query_duration::<gst::ClockTime>()
            .map(|d| d.nseconds());
        let stop = clip.end_ns.filter(|end| duration.is_none_or(|d| *end < d));
        if let Some(end) = stop.or(duration) {
            if clip.start_ns >= end {
                return Ok(true);
            }
            if let Some(audio) = self.audio_end.take() {
                audio.update((end / 1_000_000) as Tick);
            }
            let remaining = Duration::from_nanos(end - clip.start_ns);
            self.expected_end = Instant::now().checked_add(remaining);
            if let Some(output) = &self.output {
                output.set_remaining(remaining.as_millis() as Tick);
            }
        }
        if clip.start_ns > 0 || stop.is_some() {
            anyhow::ensure!(
                clip.start_ns <= i64::MAX as u64,
                "seek exceeds decoder clock range"
            );
            self.element
                .seek(
                    1.0,
                    gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                    gst::SeekType::Set,
                    gst::ClockTime::from_nseconds(clip.start_ns),
                    if stop.is_some() {
                        gst::SeekType::Set
                    } else {
                        gst::SeekType::None
                    },
                    stop.map(gst::ClockTime::from_nseconds),
                )
                .with_context(|| format!("seeking {}", self.src))?;
        }
        if let Some(progress) = &self.progress {
            progress.started();
        }
        self.element.set_state(gst::State::Playing)?;
        Ok(false)
    }
}

impl Playback for crate::display::Output {
    fn pause(&mut self, mode: Option<Pause>) -> Result<()> {
        self.pause_visual(mode);
        Ok(())
    }

    fn freeze(self: Box<Self>) -> Option<Box<dyn Playback>> {
        self.freeze_motion();
        self.freeze_text();
        Some(self)
    }
    fn finished(&mut self) -> Result<bool> {
        Ok(false)
    }
}

impl Playback for Pipeline {
    fn pause(&mut self, mode: Option<Pause>) -> Result<()> {
        if let Some(out) = &self.output {
            out.pause_visual(mode);
        }
        if self.media_type == MediaType::Image && self.preroll.is_none() {
            return Ok(());
        }
        if mode.is_some() {
            self.paused.get_or_insert_with(Instant::now);
            self.element.set_state(gst::State::Paused)?;
        } else if let Some(at) = self.paused.take() {
            let delay = at.elapsed();
            if let Some(opened) = &mut self.preroll {
                *opened += delay;
            }
            if let Some(progress) = &self.progress {
                progress.unpause(at, Instant::now());
            }
            self.expected_end = self.expected_end.and_then(|end| end.checked_add(delay));
            if self.media_type != MediaType::Image && self.preroll.is_none() && !self.buffering {
                self.element.set_state(gst::State::Playing)?;
            }
        }
        Ok(())
    }

    fn remaining(&self) -> Option<Tick> {
        Some(
            self.expected_end?
                .saturating_duration_since(Instant::now())
                .as_millis() as Tick,
        )
    }
    fn freeze(mut self: Box<Self>) -> Option<Box<dyn Playback>> {
        if let Some(out) = &self.output {
            out.freeze_motion();
        }
        if self.media_type == MediaType::Image {
            // A zero-duration discrete item may still be waiting for preroll.
            return Some(self);
        }
        Some(Box::new(self.output.take()?))
    }
    fn finished(&mut self) -> Result<bool> {
        while let Ok(msg) = self.events.try_recv() {
            match msg.view() {
                gst::MessageView::Error(err) => bail!(
                    "playing {}: {} ({})",
                    self.src,
                    err.error(),
                    err.debug().as_deref().unwrap_or("no details")
                ),
                gst::MessageView::Eos(_) => return Ok(true),
                gst::MessageView::AsyncDone(_) => {
                    if let Some(opened) = self.preroll.take()
                        && self.ready(opened)?
                    {
                        return Ok(true);
                    }
                }
                gst::MessageView::Buffering(b)
                    if !self.live
                        && self.preroll.is_none()
                        && self.media_type != MediaType::Image =>
                {
                    // A trickle of bytes can slowly increase the buffering
                    // percentage forever without delivering a playable frame.
                    let buffering = b.percent() < 100;
                    if buffering != self.buffering {
                        self.buffering = buffering;
                        if self.paused.is_none() {
                            self.element.set_state(if buffering {
                                gst::State::Paused
                            } else {
                                gst::State::Playing
                            })?;
                        }
                    }
                }
                _ => {}
            }
        }
        if self.paused.is_some() {
            return Ok(false);
        }
        if let Some(since) = self.preroll {
            watch_progress(&self.deadline, since, Instant::now())
                .with_context(|| format!("waiting for {}", self.src))?;
        } else if let Some(progress) = &self.progress {
            progress
                .check(&self.deadline, Instant::now())
                .with_context(|| format!("stalled playback of {}", self.src))?;
        }
        Ok(false)
    }
}

// Schedule one wake at the earliest pending timeout across all active pipelines.
// Sink progress moves this deadline without polling frames or querying position.
fn watch_progress(deadline: &Cell<Option<Instant>>, since: Instant, now: Instant) -> Result<()> {
    let expires = since + Duration::from_secs(30);
    if now >= expires {
        bail!("decoder made no progress for 30 seconds");
    }
    deadline.set(Some(deadline.get().map_or(expires, |old| old.min(expires))));
    Ok(())
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.element.set_state(gst::State::Null);
    }
}

fn configure_audio(
    element: &gst::Element,
    media_type: MediaType,
    sound: Option<std::sync::Arc<crate::layout::Sound>>,
    timing: fade::Timing,
) -> Result<Option<fade::NaturalEnd>> {
    if let Some(sound) = sound {
        let flags = if media_type == MediaType::Audio {
            "audio+soft-volume+force-filters"
        } else {
            "video+audio+text+soft-volume+buffering+deinterlace+soft-colorbalance+force-filters"
        };
        element.set_property_from_str("flags", flags);
        let (filter, end) = audio_filter(sound, timing)?;
        element.set_property("audio-filter", filter);
        return Ok(end);
    } else if media_type == MediaType::Audio {
        element.set_property_from_str("flags", "audio+soft-volume");
    }
    Ok(None)
}

fn audio_filter(
    sound: std::sync::Arc<crate::layout::Sound>,
    timing: fade::Timing,
) -> Result<(gst::Element, Option<fade::NaturalEnd>)> {
    let offset = timing.offset;
    let end = (timing.natural && (sound.animated() || sound.routing_animated() || sound.fading()))
        .then(|| fade::NaturalEnd::new(timing.duration, sound.clip));
    let measured = end.clone();
    let time = move |t| {
        crate::layout::SampleTime::new(t, timing.iteration_start).with_duration(
            measured
                .as_ref()
                .map_or(timing.duration, fade::NaturalEnd::duration),
        )
    };
    let route = sound.routes_channels();
    let gain = sound.level_at(offset, timing.iteration_start, timing.duration);
    let volume = gst::ElementFactory::make("volume")
        .property("volume", gain)
        .build()?;
    if sound.fading() {
        fade::install(&volume, sound.clone(), timing, end.as_ref())?;
    } else if sound.animated() {
        let envelope = sound.clone();
        let sample = time.clone();
        automate(
            &volume,
            sound.clip,
            gain,
            move |t| envelope.gain(sample(t)),
            |filter, v| filter.set_property("volume", v),
        )?;
    }
    if !route {
        return Ok((volume, end));
    }
    // Simple panning silences the opposite source channel instead of mixing
    // its content into the selected one. Mono is expanded to stereo.
    let convert = gst::ElementFactory::make("audioconvert").build()?;
    let position = sound.position(time(offset));
    let pan = gst::ElementFactory::make("audiopanorama")
        .property_from_str("method", "simple")
        .property("panorama", position)
        .build()?;
    if sound.routing_animated() {
        automate(
            &pan,
            sound.clip,
            position,
            move |t| sound.position(time(t)),
            |filter, v| filter.set_property("panorama", v),
        )?;
    }
    let bin = gst::Bin::new();
    bin.add_many([&convert, &pan, &volume])?;
    gst::Element::link_many([&convert, &pan, &volume])?;
    for (element, name) in [(&convert, "sink"), (&volume, "src")] {
        let pad = element
            .static_pad(name)
            .context("missing audio filter pad")?;
        bin.add_pad(&gst::GhostPad::builder_with_target(&pad)?.name(name).build())?;
    }
    Ok((bin.upcast(), end))
}

// Apply changes to decoded PCM in stream time, before the audio sink queues
// samples. No polling timer or system mixer access is needed.
fn automate<T: Into<f64> + Copy>(
    filter: &gst::Element,
    clip: Tick,
    initial: T,
    sample: impl Fn(Tick) -> T + Send + Sync + 'static,
    apply: impl Fn(&gst::Element, T) + Send + Sync + 'static,
) -> Result<()> {
    let sink = filter
        .static_pad("sink")
        .context("missing audio filter input")?;
    let weak = filter.downgrade();
    let last = std::sync::atomic::AtomicU64::new(initial.into().to_bits());
    sink.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        if let Some(pts) = info.buffer().and_then(|b| b.pts())
            && let Some(segment) = pad.sticky_event::<gst::event::Segment>(0)
            && let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>()
            && let Some(time) = segment.to_stream_time(pts)
            && let Some(filter) = weak.upgrade()
        {
            let t = (time.mseconds() as Tick).saturating_sub(clip).max(0);
            let value = sample(t);
            let bits = value.into().to_bits();
            if last.swap(bits, std::sync::atomic::Ordering::Relaxed) != bits {
                apply(&filter, value);
            }
        }
        gst::PadProbeReturn::Ok
    })
    .context("installing audio envelope")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_pipeline(media_type: MediaType) -> Result<(Pipeline, mpsc::Sender<gst::Message>)> {
        gst::init()?;
        let element = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()?;
        element.set_state(gst::State::Paused)?;
        let (tx, events) = mpsc::channel();
        let pipeline = Pipeline {
            progress: None,
            audio_end: None,
            element,
            events,
            src: Url::parse("file:///test")?,
            media_type,
            paused: None,
            preroll: None,
            expected_end: None,
            buffering: false,
            deadline: Default::default(),
            clip: Default::default(),
            live: false,
            output: None,
        };
        Ok((pipeline, tx))
    }

    #[test]
    fn network_buffering_percentages_cannot_mask_a_stalled_sink() -> Result<()> {
        for last in [45, 100] {
            let (mut pipeline, tx) = test_pipeline(MediaType::Video)?;
            pipeline.progress = Some(std::sync::Arc::new(progress::Progress::new(
                Instant::now() - Duration::from_secs(31),
            )));
            for percent in [0, 12, 30, last] {
                tx.send(gst::message::Buffering::new(percent)).unwrap();
            }
            let error = pipeline.finished().unwrap_err();
            assert!(format!("{error:#}").contains("decoder made no progress"));
        }
        Ok(())
    }

    #[test]
    fn paused_still_does_not_restart_decoder_after_preroll() -> Result<()> {
        let (mut image, _) = test_pipeline(MediaType::Image)?;
        assert!(!image.ready(Instant::now())?);
        assert_eq!(image.element.current_state(), gst::State::Null);
        image.pause(Some(Pause::Hide))?;
        assert_eq!(image.element.current_state(), gst::State::Null);
        image.pause(None)?;
        assert_eq!(image.element.current_state(), gst::State::Null);
        assert!(!image.finished()?);
        Ok(())
    }

    #[test]
    fn progress_timeout_uses_earliest_decoder_deadline_and_expires_without_bus_events() {
        let now = Instant::now();
        let deadline = Cell::new(None);
        let earlier = now - Duration::from_secs(29);
        watch_progress(&deadline, earlier, now).unwrap();
        watch_progress(&deadline, now, now).unwrap();
        assert_eq!(deadline.get(), Some(now + Duration::from_secs(1)));
        assert!(watch_progress(&deadline, earlier, now + Duration::from_secs(1)).is_err());
    }
    // One second of constant PCM. Only an appsink receives the samples.
    fn decoded_pcm<const N: usize>(
        input: &[i16],
        xml: &str,
        clip: Tick,
    ) -> Result<Vec<(u64, [i16; N])>> {
        let doc = roxmltree::Document::parse(xml)?;
        let sound = crate::layout::Sound::parse(
            doc.root_element(),
            Default::default(),
            clip,
            Default::default(),
            &crate::layout::animation_children(doc.root_element(), vec![])?,
        )?;
        decoded_with_sound(input, sound)
    }

    fn decoded_with_sound<const N: usize>(
        input: &[i16],
        sound: Option<std::sync::Arc<crate::layout::Sound>>,
    ) -> Result<Vec<(u64, [i16; N])>> {
        decode_levels(input, sound, false, None)
    }

    fn decode_levels<const N: usize>(
        input: &[i16],
        sound: Option<std::sync::Arc<crate::layout::Sound>>,
        all_samples: bool,
        timing: Option<fade::Timing>,
    ) -> Result<Vec<(u64, [i16; N])>> {
        gst::init()?;
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("levels.wav");
        let channels = input.len() as u16;
        let bytes = 96000 * u32::from(channels);
        let mut wav = b"RIFF".to_vec();
        wav.extend((bytes + 36).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(channels.to_le_bytes());
        wav.extend(48000u32.to_le_bytes());
        wav.extend(bytes.to_le_bytes());
        wav.extend((2 * channels).to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        let frame: Vec<_> = input.iter().flat_map(|v| v.to_le_bytes()).collect();
        wav.extend(frame.repeat(48000));
        std::fs::write(&file, wav)?;
        let sink = gstreamer_app::AppSink::builder()
            .sync(false)
            .caps(
                &gst::Caps::builder("audio/x-raw")
                    .field("format", "S16LE")
                    .field("channels", N as i32)
                    .build(),
            )
            .build();
        let player = gst::ElementFactory::make("playbin3")
            .property("uri", Url::from_file_path(file).unwrap().as_str())
            .property("audio-sink", &sink)
            .build()?;
        if let Some(end) = configure_audio(
            &player,
            MediaType::Audio,
            sound,
            timing.unwrap_or(fade::Timing {
                offset: 0,
                iteration_start: 0,
                duration: 1000,
                natural: false,
            }),
        )? {
            end.update(1000);
        }
        let mut levels = Vec::new();
        player.set_state(gst::State::Playing)?;
        player.state(gst::ClockTime::from_seconds(3)).0?;
        while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_seconds(3)) {
            let buffer = sample.buffer().unwrap();
            let bytes = buffer.map_readable()?;
            let frames = bytes.chunks_exact(2 * N);
            for (index, frame) in frames.enumerate() {
                levels.push((
                    buffer.pts().unwrap().mseconds() + index as u64 / 48,
                    std::array::from_fn(|i| i16::from_le_bytes([frame[2 * i], frame[2 * i + 1]])),
                ));
                if !all_samples {
                    break;
                }
            }
        }
        player.set_state(gst::State::Null)?;
        assert!(levels.len() >= 5, "{levels:?}");
        Ok(levels)
    }

    #[test]
    fn legacy_fade_repeats_on_decoded_audio_without_fading_the_gaps() -> Result<()> {
        use crate::playlist::{self, Kind};
        let xml = r#"<smil><body><audio src="music.wav" dur="1s">
          <transitionFilter type="audioFade" begin="100ms" dur="300ms" repeat="2"/>
        </audio></body></smil>"#;
        let root = playlist::parse(xml, &Url::parse("file:///test.smil")?, chrono::Utc::now())?;
        let Kind::Seq(items) = root.kind else {
            panic!()
        };
        let Kind::Media { sound, .. } = &items[0].kind else {
            panic!()
        };
        let frames = decode_levels::<1>(&[12000], sound.clone(), true, None)?;
        assert_eq!(frames.len(), 48000);
        for (ms, expected) in [
            (50, 12000.),
            (250, 6000.),
            (450, 12000.),
            (650, 6000.),
            (850, 12000.),
        ] {
            let sample = frames[ms * 48].1[0];
            assert!(
                (f64::from(sample) - expected).abs() < 4.,
                "at {ms}ms, got {sample}"
            );
        }
        Ok(())
    }

    #[test]
    fn fades_ramp_inside_pcm_buffers_and_preserve_stereo_gain() -> Result<()> {
        use crate::playlist::{self, Kind};
        let xml = r#"<smil><head>
        <transition id="in" type="audioFade" dur="400ms"/>
        <transition id="out" type="audioVisualFade" dur="400ms"/>
        </head><body><audio src="music.wav" soundLevel="50%" transIn="in" transOut="out" dur="1s"/></body></smil>"#;
        let root = playlist::parse(xml, &Url::parse("file:///test.smil")?, chrono::Utc::now())?;
        let Kind::Seq(items) = root.kind else {
            panic!()
        };
        let Kind::Media { sound, .. } = &items[0].kind else {
            panic!()
        };
        let levels = decode_levels::<2>(&[16000, -8000], sound.clone(), true, None)?;
        assert_eq!(levels.len(), 48000);
        for (index, (_, frame)) in levels.iter().enumerate() {
            let factor = index.min(48000 - index).min(19200) as f64 / 19200.;
            for (sample, full) in frame.iter().zip([8000., -4000.]) {
                let expected = full * factor;
                assert!(
                    (f64::from(*sample) - expected).abs() < 4.,
                    "sample {index} got {frame:?} expected {expected}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn decoder_duration_drives_targeted_fade_levels_and_stereo_routing() -> Result<()> {
        use crate::playlist::{self, Kind};
        let xml = r#"<smil><body><par>
          <audio id="ad" src="test.wav" clipBegin="200ms"/>
          <transitionFilter targetElement="ad" type="audioFade" mode="out" begin="ad.end-400ms" end="ad.end" dur="400ms" fill="freeze"/>
          <set targetElement="ad" attributeName="soundAlign" begin="ad.end-600ms" to="right"/>
          <set targetElement="ad" attributeName="soundLevel" begin="ad.begin" end="ad.end-600ms" to="50%"/>
        </par></body></smil>"#;
        let root = playlist::parse(xml, &Url::parse("file:///test.smil")?, chrono::Utc::now())?;
        let Kind::Seq(items) = root.kind else {
            panic!()
        };
        let Kind::Par(group, _) = &items[0].kind else {
            panic!()
        };
        let Kind::Media { sound, .. } = &group[0].kind else {
            panic!()
        };
        let timing = fade::Timing {
            offset: 0,
            iteration_start: 0,
            duration: Tick::MAX,
            natural: true,
        };
        let frames = decode_levels::<2>(&[6000, 12000], sound.clone(), true, Some(timing))?;
        assert_eq!(frames.len(), 48000);
        for (i, (_, [left, right])) in frames.into_iter().enumerate().skip(9600) {
            // Routing follows buffer boundaries. Only check stable plateaus.
            if i < 14400 {
                assert_eq!([left, right], [3000, 6000]);
            }
            if i >= 28800 {
                let expected = 12000. * (48000 - i) as f64 / 19200.;
                assert_eq!(left, 0);
                assert!(
                    (f64::from(right) - expected).abs() < 4.,
                    "{i}: {right} vs {expected}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn natural_audio_exit_and_inline_filter_follow_source_time() -> Result<()> {
        use crate::playlist::{self, Kind};
        for inline in [false, true] {
            let child = if inline {
                r#"<transitionFilter type="audioFade" mode="out" begin="0.4s" dur="400ms" fill="freeze"/>"#
            } else {
                ""
            };
            let xml = format!(
                r#"<smil><head><transition id="exit" type="audioFade" dur="400ms"/></head>
            <body><audio src="test.wav" clipBegin="200ms" transOut="exit">{child}</audio></body></smil>"#
            );
            let root =
                playlist::parse(&xml, &Url::parse("file:///test.smil")?, chrono::Utc::now())?;
            let Kind::Seq(items) = root.kind else {
                panic!()
            };
            let Kind::Media { sound, .. } = &items[0].kind else {
                panic!()
            };
            let timing = fade::Timing {
                offset: 0,
                iteration_start: 0,
                duration: Tick::MAX,
                natural: true,
            };
            let levels = decode_levels::<1>(&[12000], sound.clone(), true, Some(timing))?;
            assert_eq!(levels.len(), 48000);
            for (index, (_, [sample])) in levels.iter().enumerate().skip(9600) {
                let expected = 12000. * (48000 - index).min(19200) as f64 / 19200.;
                assert!(
                    (f64::from(*sample) - expected).abs() < 4.,
                    "inline {inline} sample {index} got {sample} expected {expected}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn interpolated_audio_uses_inherited_gain_and_animated_channels() -> Result<()> {
        use crate::playlist::{self, Kind};
        let xml = r#"<smil><head>
            <state><data><vol>50</vol><channel>right</channel><start>200</start></data></state>
            <layout><region id="music" soundLevel="50%" soundAlign="left"/></layout>
            </head><body><audio src="music.wav" region="music" clipBegin="{start}ms"
                soundLevel="{vol}%" soundAlign="{channel}">
                <set attributeName="soundAlign" begin="200ms" to="left"/>
                <set attributeName="soundLevel" begin="400ms" to="100%"/>
            </audio></body></smil>"#;
        let root = playlist::parse(xml, &Url::parse("file:///music.smil")?, chrono::Utc::now())?;
        let Kind::Seq(items) = &root.kind else {
            panic!()
        };
        let item = &items[0];
        let resolved = item
            .templates
            .as_ref()
            .unwrap()
            .render(&item.kind, root.initial.as_ref().unwrap())?;
        let Kind::Media { sound, .. } = *resolved else {
            panic!()
        };
        let levels = decoded_with_sound::<2>(&[8192, -4096], sound)?;
        for &(time, frame) in &levels {
            assert_eq!(
                frame,
                match time {
                    0..400 => [0, -1024],
                    400..600 => [2048, 0],
                    _ => [4096, 0],
                },
                "{levels:?}"
            );
        }
        assert_eq!(levels.last().unwrap().1, [4096, 0]);
        Ok(())
    }

    #[test]
    fn repeated_pcm_uses_parallel_and_local_levels_and_channel_routing() -> Result<()> {
        use crate::playlist::{self, Kind};
        let xml = r#"<smil><body><par>
            <audio id="clip" src="music.wav" dur="1s" repeatCount="2">
               <set attributeName="soundLevel" begin="600ms" dur="200ms" to="25%"/>
            </audio>
            <set targetElement="clip" attributeName="soundLevel" begin="1200ms" dur="800ms" to="50%"/>
            <set targetElement="clip" attributeName="soundAlign" begin="1400ms" dur="600ms" to="right"/>
        </par></body></smil>"#;
        let root = playlist::parse(xml, &Url::parse("file:///music.smil")?, chrono::Utc::now())?;
        let Kind::Seq(items) = root.kind else {
            panic!()
        };
        let Kind::Par(group, _) = &items[0].kind else {
            panic!()
        };
        let Kind::Media { sound, .. } = &group[0].kind else {
            panic!()
        };
        for iteration_start in [0, 1000] {
            let timing = fade::Timing {
                offset: 0,
                iteration_start,
                duration: 2000,
                natural: false,
            };
            let levels = decode_levels::<2>(&[8192, -4096], sound.clone(), false, Some(timing))?;
            for &(ms, frame) in &levels {
                let expected = match (iteration_start, ms) {
                    (0, 600..800) => [2048, -1024],
                    (0, _) | (_, 0..200) => [8192, -4096],
                    (_, 200..400) => [4096, -2048],
                    (_, 600..800) => [0, -1024],
                    _ => [0, -2048],
                };
                assert_eq!(frame, expected, "iteration {iteration_start} at {ms} ms");
            }
        }
        Ok(())
    }

    #[test]
    fn playbin_filters_pcm_at_clip_relative_timestamps() -> Result<()> {
        let levels = decoded_pcm::<1>(
            &[8192],
            r#"<audio soundLevel="50%">
            <set attributeName="soundLevel" begin="200ms" dur="200ms" to="0%"/>
            <set attributeName="soundLevel" begin="400ms" to="200%"/>
        </audio>"#,
            200,
        )?;
        for &(time, [level]) in &levels {
            assert_eq!(
                level,
                match time {
                    0..400 => 4096,
                    400..600 => 0,
                    _ => 16384,
                },
                "{levels:?}"
            );
        }
        assert!(levels.iter().any(|v| v.1 == [0]) && levels.iter().any(|v| v.1 == [16384]));
        Ok(())
    }

    #[test]
    fn mono_routes_to_either_stereo_channel() -> Result<()> {
        for (direction, expected) in [("left", [8192, 0]), ("right", [0, 8192])] {
            let levels =
                decoded_pcm::<2>(&[8192], &format!(r#"<audio soundAlign="{direction}"/>"#), 0)?;
            assert!(levels.iter().all(|v| v.1 == expected), "{levels:?}");
        }
        Ok(())
    }

    #[test]
    fn stereo_routing_discards_opposite_channel_and_combines_with_gain() -> Result<()> {
        let levels = decoded_pcm::<2>(
            &[8192, -4096],
            r#"<audio soundAlign="left" soundLevel="50%">
        <set attributeName="soundAlign" begin="200ms" dur="200ms" to="right"/>
        <set attributeName="soundLevel" begin="400ms" dur="200ms" to="0%"/>
        <set attributeName="soundAlign" begin="600ms" to="both"/>
        </audio>"#,
            0,
        )?;
        for &(time, frame) in &levels {
            assert_eq!(
                frame,
                match time {
                    0..200 => [4096, 0],
                    200..400 => [0, -2048],
                    400..600 => [0, 0],
                    _ => [4096, -2048],
                },
                "{levels:?}"
            );
        }
        Ok(())
    }
}
