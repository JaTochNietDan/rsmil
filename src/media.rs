use crate::{
    player::{Decoder, Playback},
    playlist::MediaType,
    timing::Tick,
};
use anyhow::{Context, Result, bail};
use gst::prelude::*;
use gstreamer as gst;
use std::{cell::Cell, rc::Rc, sync::mpsc, time::Instant};
use url::Url;

#[derive(Clone)]
pub struct Engine {
    downloads: Option<crate::downloads::Downloads>,
    headless: bool,
    wake: mpsc::SyncSender<()>,
    pub failures: Rc<Cell<usize>>,
    pub displays: crate::display::Displays,
}

impl Engine {
    pub fn new(
        headless: bool,
        wake: mpsc::SyncSender<()>,
        cache: Option<crate::cache::Cache>,
    ) -> Result<Self> {
        gst::init().context("initializing GStreamer")?;
        Ok(Self {
            downloads: cache.map(|cache| crate::downloads::Downloads::new(cache, wake.clone())),
            headless,
            wake,
            failures: Rc::new(Cell::new(0)),
            displays: Default::default(),
        })
    }
}

struct Pipeline {
    element: gst::Element,
    events: mpsc::Receiver<gst::Message>,
    src: Url,
    media_type: MediaType,
    preroll: Option<Instant>,
    seek: Tick,
    stop: Option<Tick>,
    live: bool,
    output: Option<crate::display::Output>,
}

impl Decoder for Engine {
    fn failed(&self, err: anyhow::Error) {
        eprintln!("{err:#}");
        self.failures.set(self.failures.get() + 1);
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
    ) -> Result<Box<dyn Playback>> {
        if let Some(d) = &self.downloads
            && src.scheme() != "file"
        {
            let ticket = d.request(src)?;
            return Ok(Box::new(Pending {
                ticket,
                engine: self.clone(),
                media_type,
                seek,
                stop,
                started: Instant::now(),
                playback: None,
                asset: None,
                reserved: if !self.headless && media_type != MediaType::Audio {
                    self.displays.reserve()
                } else {
                    None
                },
            }));
        }
        self.open(src, seek, stop, media_type)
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
    started: Instant,
    playback: Option<Box<dyn Playback>>,
    asset: Option<crate::cache::SharedAsset>,
    reserved: Option<crate::display::Output>,
}
impl Playback for Pending {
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
            drop(self.reserved.take());
            self.playback =
                Some(
                    self.engine
                        .open(&asset.playback_url()?, seek, self.stop, self.media_type)?,
                );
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
    ) -> Result<Box<dyn Playback>> {
        let element = gst::ElementFactory::make("playbin3")
            .property("uri", src.as_str())
            .build()?;
        if media_type == MediaType::Audio {
            element.set_property_from_str("flags", "audio+soft-volume");
        }
        if self.headless {
            for name in ["video-sink", "audio-sink"] {
                let sink = gst::ElementFactory::make("fakesink")
                    .property("sync", true)
                    .build()?;
                element.set_property(name, sink);
            }
        }
        let output = if !self.headless && media_type != MediaType::Audio {
            Some(self.displays.attach(&element, self.wake.clone())?)
        } else {
            None
        };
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
            preroll: Some(Instant::now()),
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
        if self.seek > 0 || self.stop.is_some() {
            let start = self
                .seek
                .saturating_add(opened.elapsed().as_millis() as Tick);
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

impl Playback for Pipeline {
    fn finished(&mut self) -> Result<bool> {
        if let Some(output) = &mut self.output {
            output.check()?;
        }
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
                    self.element.set_state(if b.percent() == 100 {
                        gst::State::Playing
                    } else {
                        gst::State::Paused
                    })?;
                }
                _ => {}
            }
        }
        Ok(false)
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.element.set_state(gst::State::Null);
    }
}
