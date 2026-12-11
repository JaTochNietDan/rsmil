//! A display pipeline has a longer lifetime than the decoders feeding it.
use anyhow::{Context, Result, bail};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as app;
use std::{cell::RefCell, rc::Rc, sync::mpsc};

#[derive(Clone, Default)]
pub struct Displays(Rc<RefCell<Vec<Display>>>);

impl Displays {
    pub fn reserve(&self) -> Option<Output> {
        self.0.borrow_mut().pop().map(|display| Output {
            display: Some(display),
            pool: self.clone(),
        })
    }
    pub fn attach(&self, playbin: &gst::Element, wake: mpsc::SyncSender<()>) -> Result<Output> {
        let display = match self.0.borrow_mut().pop() {
            Some(display) => display,
            None => Display::new(wake)?,
        };
        let frames = display.source.clone();
        let still = frames.clone();
        // The decoder schedules delivery. The persistent display timestamps frames on arrival.
        let sink = app::AppSink::builder()
            .caps(&gst::Caps::builder("video/x-raw").build())
            .max_buffers(1)
            .enable_last_sample(false)
            .callbacks(
                app::AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        forward_frame(&frames, s.pull_sample().map_err(|_| gst::FlowError::Eos)?)
                    })
                    .new_preroll(move |s| {
                        forward_frame(&still, s.pull_preroll().map_err(|_| gst::FlowError::Eos)?)
                    })
                    .build(),
            )
            .build();
        playbin.set_property("video-sink", sink);
        Ok(Output {
            display: Some(display),
            pool: self.clone(),
        })
    }

    // Called after all simultaneous stops and starts have been processed. Windows that
    // found no successor should disappear (e.g. during a scheduled blank interval).
    pub fn close_unused(&self) {
        self.0.borrow_mut().clear();
    }
}

fn forward_frame(
    source: &app::AppSrc,
    mut sample: gst::Sample,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    // PTS and DTS belong to the clip, including any seek offset. A new buffer
    // header retains the decoded pixel memory without changing the decoder's copy.
    let mut buffer = sample.buffer_owned().ok_or(gst::FlowError::Error)?;
    let header = buffer.make_mut();
    header.set_pts(None);
    header.set_dts(None);
    sample.make_mut().set_buffer(Some(&buffer));
    source.push_sample(&sample)
}

pub struct Output {
    display: Option<Display>,
    pool: Displays,
}

impl Output {
    pub fn check(&mut self) -> Result<()> {
        if let Some(d) = &self.display
            && let Ok(message) = d.errors.try_recv()
        {
            self.display.take();
            bail!("presentation window: {message}");
        }
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(display) = self.display.take() {
            self.pool.0.borrow_mut().push(display);
        }
    }
}

struct Display {
    pipeline: gst::Pipeline,
    source: app::AppSrc,
    errors: mpsc::Receiver<String>,
}

impl Display {
    fn new(wake: mpsc::SyncSender<()>) -> Result<Self> {
        let pipeline = gst::Pipeline::new();
        let source = app::AppSrc::builder()
            .format(gst::Format::Time)
            .is_live(true)
            .do_timestamp(true)
            .max_buffers(2)
            .max_bytes(0)
            .leaky_type(app::AppLeakyType::Downstream)
            .build();
        let convert = gst::ElementFactory::make("videoconvert").build()?;
        let sink = gst::ElementFactory::make("autovideosink")
            .property("sync", false)
            .build()?;
        pipeline.add_many([source.upcast_ref(), &convert, &sink])?;
        gst::Element::link_many([source.upcast_ref(), &convert, &sink])?;
        let (sender, errors) = mpsc::channel();
        pipeline
            .bus()
            .context("missing presentation bus")?
            .set_sync_handler(move |_, msg| {
                if let gst::MessageView::Error(err) = msg.view() {
                    let _ = sender.send(err.error().to_string());
                    let _ = wake.try_send(());
                }
                gst::BusSyncReply::Drop
            });
        let display = Self {
            pipeline,
            source,
            errors,
        };
        display.pipeline.set_state(gst::State::Playing)?;
        Ok(display)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_clips_render_on_one_display_timeline() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let source = app::AppSrc::builder()
            .format(gst::Format::Time)
            .is_live(true)
            .do_timestamp(true)
            .build();
        let sink = app::AppSink::builder().sync(false).build();
        pipeline
            .add_many([source.upcast_ref::<gst::Element>(), sink.upcast_ref()])
            .unwrap();
        source.link(&sink).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .field("width", 1)
            .field("height", 1)
            .field("framerate", gst::Fraction::new(24, 1))
            .build();
        let mut previous = None;
        for clip_time in [10, 0, 1] {
            let timestamp = gst::ClockTime::from_seconds(clip_time);
            let mut buffer = gst::Buffer::with_size(4).unwrap();
            buffer.get_mut().unwrap().set_pts(timestamp);
            buffer.get_mut().unwrap().set_dts(timestamp);
            let sample = gst::Sample::builder().buffer(&buffer).caps(&caps).build();
            forward_frame(&source, sample).unwrap();
            let shown = sink
                .try_pull_sample(gst::ClockTime::from_seconds(2))
                .expect("frame reached display");
            let pts = shown.buffer().unwrap().pts().unwrap();
            assert!(previous.is_none_or(|last| pts >= last));
            assert_eq!(buffer.pts(), Some(timestamp));
            previous = Some(pts);
        }
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
