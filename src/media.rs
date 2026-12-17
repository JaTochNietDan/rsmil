use crate::{
    player::{Decoder, Playback, exclusive::Pause},
    playlist::MediaType,
    timing::Tick,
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

#[derive(Clone)]
pub struct Engine {
    downloads: Option<crate::downloads::Downloads>,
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
        cache: Option<crate::cache::Cache>,
        continuous: bool,
    ) -> Result<Self> {
        gst::init().context("initializing GStreamer")?;
        Ok(Self {
            downloads: cache.map(|cache| crate::downloads::Downloads::new(cache, wake.clone())),
            display,
            wake,
            failures: Rc::new(Cell::new(0)),
            deadline: Default::default(),
            continuous,
        })
    }
}

struct Pipeline {
    element: gst::Element,
    events: mpsc::Receiver<gst::Message>,
    src: Url,
    media_type: MediaType,
    paused: Option<Instant>,
    preroll: Option<Instant>,
    expected_end: Option<Instant>,
    buffering: Option<(i32, Instant)>,
    deadline: Rc<Cell<Option<Instant>>>,
    seek: Tick,
    stop: Option<Tick>,
    live: bool,
    output: Option<crate::display::Output>,
}

impl Decoder for Engine {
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

    fn lookahead(&self, url: &Url) {
        if let Some(d) = &self.downloads {
            d.warm(url);
        }
    }
    fn prefetch(&self, url: &Url) -> Result<Box<dyn Playback>> {
        let ticket = self
            .downloads
            .as_ref()
            .filter(|_| url.scheme() != "file")
            .and_then(|d| d.prefetch(url));
        Ok(Box::new(Prefetch(ticket)))
    }
    fn start(
        &self,
        src: &Url,
        seek: Tick,
        stop: Option<Tick>,
        media_type: MediaType,
        visual: crate::transition::Visual,
    ) -> Result<Box<dyn Playback>> {
        if let Some(d) = &self.downloads
            && src.scheme() != "file"
        {
            let ticket = d.request(src)?;
            return Ok(Box::new(Pending {
                ticket,
                engine: self.clone(),
                media_type,
                visual,
                seek,
                stop,
                paused: None,
                started: Instant::now(),
                playback: None,
                asset: None,
            }));
        }
        self.open(src, seek, stop, media_type, visual)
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
        match self.0.as_ref().map(|t| t.try_recv()) {
            Some(Err(mpsc::TryRecvError::Empty)) => Ok(false),
            Some(Ok(result)) => {
                result?;
                Ok(true)
            }
            Some(Err(err)) => Err(err.into()),
            None => Ok(true),
        }
    }
}

struct Pending {
    ticket: crate::downloads::Ticket,
    engine: Engine,
    media_type: MediaType,
    seek: Tick,
    stop: Option<Tick>,
    visual: crate::transition::Visual,
    paused: Option<Instant>,
    started: Instant,
    playback: Option<Box<dyn Playback>>,
    asset: Option<crate::cache::SharedAsset>,
}
impl Playback for Pending {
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
            let asset = match self.ticket.try_recv() {
                Ok(result) => result?,
                Err(mpsc::TryRecvError::Empty) => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            let seek = if self.seek == 0 {
                0
            } else {
                self.seek
                    .saturating_add(self.started.elapsed().as_millis() as Tick)
            };
            if self.stop.is_some_and(|end| seek >= end) {
                return Ok(true);
            }
            self.playback = Some(self.engine.open(
                &asset.playback_url()?,
                seek,
                self.stop,
                self.media_type,
                self.visual,
            )?);
            self.asset = Some(asset);
        }
        self.playback.as_mut().unwrap().finished()
    }
}

impl Engine {
    fn open(
        &self,
        src: &Url,
        seek: Tick,
        stop: Option<Tick>,
        media_type: MediaType,
        visual: crate::transition::Visual,
    ) -> Result<Box<dyn Playback>> {
        let element = gst::ElementFactory::make("playbin3")
            .property("uri", src.as_str())
            .build()?;
        if media_type == MediaType::Audio {
            element.set_property_from_str("flags", "audio+soft-volume");
        }
        if self.display.is_none() {
            for name in ["video-sink", "audio-sink"] {
                let sink = gst::ElementFactory::make("fakesink")
                    .property("sync", true)
                    .build()?;
                element.set_property(name, sink);
            }
        }
        let output = self
            .display
            .as_ref()
            .filter(|_| media_type != MediaType::Audio)
            .map(|display| display.attach(&element, visual));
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
            events,
            element,
            src: src.clone(),
            media_type,
            paused: None,
            preroll: Some(Instant::now()),
            expected_end: None,
            buffering: None,
            deadline: self.deadline.clone(),
            seek,
            stop,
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
            // A paused video sink displays the preroll buffer until the SMIL interval ends.
            return Ok(false);
        }
        let seeking = self.seek > 0 || self.stop.is_some();
        let start = if seeking {
            self.seek
                .saturating_add(opened.elapsed().as_millis() as Tick)
        } else {
            0
        };
        if let Some(duration) = self.element.query_duration::<gst::ClockTime>() {
            let end = self
                .stop
                .unwrap_or(Tick::MAX)
                .min(duration.mseconds() as Tick);
            let remaining = end.saturating_sub(start).max(0);
            self.expected_end = Instant::now().checked_add(Duration::from_millis(remaining as u64));
            if let Some(output) = &self.output
                && output.needs_duration()
            {
                output.set_remaining(remaining);
            }
        }
        if seeking {
            if self.stop.is_some_and(|end| start >= end) {
                return Ok(true);
            }
            let time = |t: Tick| -> Result<gst::ClockTime> {
                let ns = (t as u64)
                    .checked_mul(1_000_000)
                    .context("seek exceeds decoder clock range")?;
                Ok(gst::ClockTime::from_nseconds(ns))
            };
            self.element
                .seek(
                    1.0,
                    gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                    gst::SeekType::Set,
                    time(start)?,
                    if self.stop.is_some() {
                        gst::SeekType::Set
                    } else {
                        gst::SeekType::None
                    },
                    self.stop.map(time).transpose()?,
                )
                .with_context(|| format!("seeking {}", self.src))?;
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
        if mode.is_some() {
            self.paused.get_or_insert_with(Instant::now);
            self.element.set_state(gst::State::Paused)?;
        } else if let Some(at) = self.paused.take() {
            let delay = at.elapsed();
            if let Some(opened) = &mut self.preroll {
                *opened += delay;
            }
            if let Some((_, since)) = &mut self.buffering {
                *since += delay;
            }
            self.expected_end = self.expected_end.and_then(|end| end.checked_add(delay));
            if self.media_type != MediaType::Image
                && self.preroll.is_none()
                && self.buffering.is_none()
            {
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
                    let percent = b.percent();
                    if percent == 100 {
                        self.buffering = None;
                    } else if self.buffering.is_none_or(|(high, _)| percent > high) {
                        self.buffering = Some((percent, Instant::now()));
                    }
                    self.element.set_state(if percent == 100 {
                        gst::State::Playing
                    } else {
                        gst::State::Paused
                    })?;
                }
                _ => {}
            }
        }
        if let Some(since) = self.preroll.or(self.buffering.map(|(_, since)| since)) {
            watch_progress(&self.deadline, since, Instant::now())
                .with_context(|| format!("waiting for {}", self.src))?;
        }
        Ok(false)
    }
}

// Schedule one wake at the earliest pending timeout across all active pipelines.
// Normal playback and static images never need a polling timer.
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
