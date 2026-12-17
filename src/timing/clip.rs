//! SMIL 3 MediaClipping (4.8). Keep nanoseconds until the decoder boundary.
//! Document clock ticks are too coarse to distinguish adjacent SMPTE subframes.
use super::{Tick, clock_scaled, digits, field};
use anyhow::{Context, Result, bail, ensure};
use roxmltree::Node;
use std::time::Duration;

const NS_PER_MS: u64 = 1_000_000;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clip {
    pub start_ns: u64,
    pub end_ns: Option<u64>,
    catch_up: bool,
}

impl Clip {
    pub fn parse(node: Node, image: bool) -> Result<Self> {
        Self::values(
            node.attribute("clipBegin")
                .or_else(|| node.attribute("clip-begin")),
            node.attribute("clipEnd")
                .or_else(|| node.attribute("clip-end")),
            image,
        )
    }

    pub fn values(begin: Option<&str>, end: Option<&str>, image: bool) -> Result<Self> {
        let read = |s: Option<&str>, key: &str| {
            s.map(|s| timestamp(s.trim()).with_context(|| format!("invalid {key} {s:?}")))
                .transpose()
        };
        let start = read(begin, "clipBegin")?;
        let end_ns = read(end, "clipEnd")?;
        ensure!(
            !image || (start.is_none() && end_ns.is_none()),
            "clipping a still image is unsupported"
        );
        let start_ns = start.unwrap_or(0);
        ensure!(
            end_ns.is_none_or(|v| v > start_ns),
            "clipEnd must follow clipBegin"
        );
        Ok(Self {
            start_ns,
            end_ns,
            catch_up: false,
        })
    }

    pub fn start_ms(self) -> Tick {
        (self.start_ns / NS_PER_MS) as Tick
    }

    pub fn duration_ms(self) -> Option<Tick> {
        self.end_ns
            .map(|end| end.saturating_sub(self.start_ns).div_ceil(NS_PER_MS) as Tick)
    }

    pub fn late(mut self, delay: Tick) -> Self {
        // On-time clips start at their authored frame. Only advance past it for
        // late joins, where download and preroll delay must also be caught up.
        if delay >= 40 {
            self.catch_up = true;
            self = self.advance(Duration::from_millis(delay as u64));
        }
        self
    }

    pub fn advance(mut self, elapsed: Duration) -> Self {
        if self.catch_up {
            self.start_ns = self
                .start_ns
                .saturating_add(elapsed.as_nanos().try_into().unwrap_or(u64::MAX));
        }
        self
    }

    pub fn expired(self) -> bool {
        self.end_ns.is_some_and(|end| self.start_ns >= end)
    }
}

fn timestamp(value: &str) -> Result<u64> {
    let (metric, code) = value.split_once('=').unwrap_or(("npt", value));
    let fps: u128 = match metric {
        "npt" => return Ok(clock_scaled(code, NS_PER_MS as Tick)? as u64),
        "smpte" | "smpte-30-drop" => 30,
        "smpte-25" => 25,
        _ => bail!("unsupported clip metric {metric}"),
    };
    let mut parts = code.split(':');
    let hours = parts.next().context("missing hours")?;
    ensure!(digits(hours), "invalid SMPTE hours");
    let minutes = u128::from(hours.parse::<u64>()?) * 60
        + u128::from(field(parts.next().context("missing minutes")?, 59)?);
    let seconds = u128::from(field(parts.next().context("missing seconds")?, 59)?);
    let dropped_minute = fps == 30 && !minutes.is_multiple_of(10);
    let first = if dropped_minute && seconds == 0 { 2 } else { 0 };
    let (frames, sub) = if let Some(v) = parts.next() {
        let (frame, sub) = v.split_once('.').unwrap_or((v, "00"));
        (
            u128::from(field(frame, fps as u32 - 1)?),
            u128::from(field(sub, 1)?),
        )
    } else {
        (first, 0)
    };
    ensure!(frames >= first, "nonexistent drop-frame label");
    ensure!(parts.next().is_none(), "unexpected SMPTE field");
    let labels = (minutes * 60 + seconds) * fps + frames;
    let (index, scale, rate) = if fps == 30 {
        // NTSC omits labels 00 and 01 every minute except every tenth.
        (labels - 2 * (minutes - minutes / 10), 1001, 30000)
    } else {
        (labels, 1, 25)
    };
    let numerator = (index * 100 + sub) * scale * 1_000_000_000;
    let denominator = rate * 100;
    let ns = u64::try_from((numerator + denominator / 2) / denominator)
        .context("SMPTE time too large")?;
    ensure!(ns <= i64::MAX as u64, "SMPTE time too large");
    Ok(ns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_frame_uses_exact_ntsc_rate_and_skips_two_labels() {
        for metric in ["smpte", "smpte-30-drop"] {
            let read = |s: &str| timestamp(&format!("{metric}={s}"));
            assert_eq!(read("00:00:01:00").unwrap(), 1_001_000_000);
            assert_eq!(read("0:00:01:00.01").unwrap(), 1_001_333_667);
            assert!(read("0:01:00:00").is_err());
            assert!(read("0:01:00:01").is_err());
            assert_eq!(read("0:01:00").unwrap(), 60_060_000_000);
            assert_eq!(read("0:01:00:02").unwrap(), 60_060_000_000);
            assert_eq!(read("0:10:00:00").unwrap(), 599_999_400_000);
            assert_eq!(read("1:00:00:00").unwrap(), 3_599_996_400_000);
        }
    }

    #[test]
    fn pal_and_normal_play_time_keep_fractional_milliseconds() {
        assert_eq!(timestamp("smpte-25=0:01:00:01").unwrap(), 60_040_000_000);
        assert_eq!(timestamp("smpte-25=00:00:00:24.01").unwrap(), 960_400_000);
        for s in ["npt=00:00:00.9604", "960.4ms", "00:00.9604", "0.9604s"] {
            assert_eq!(timestamp(s).unwrap(), 960_400_000);
        }
    }

    #[test]
    fn invalid_metrics_fields_and_overflow_fail_before_playback() {
        for s in [
            "smpte-30=00:00:00",
            "smpte=0:00:00:30",
            "smpte-25=0:00:00:25",
            "smpte=0:00:00:01.02",
            "smpte=0:00:00:00:00",
            "smpte=0:60:00",
            "smpte=0:00:60",
            "smpte=:00:00",
            "smpte=00:01",
            "smpte=00:00:00:1",
            "1:00:00:11",
            "smpte=18446744073709551615:00:00",
            "999999999999h",
        ] {
            assert!(timestamp(s).is_err(), "{s}");
        }
    }

    #[test]
    fn only_a_late_join_advances_through_download_and_preroll() {
        let doc =
            roxmltree::Document::parse(r#"<video clipBegin="smpte=0:00:01:00" clipEnd="2s"/>"#)
                .unwrap();
        let clip = Clip::parse(doc.root_element(), false).unwrap();
        assert_eq!(clip.late(5).advance(Duration::from_millis(50)), clip);
        let late = clip.late(600).advance(Duration::from_micros(250));
        assert_eq!(late.start_ns, 1_601_250_000);
        assert_eq!(late.duration_ms(), Some(399));
        assert!(late.advance(Duration::from_millis(399)).expired());
    }
}
