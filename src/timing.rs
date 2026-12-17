mod clip;
use anyhow::{Context, Result, bail, ensure};
use chrono::{
    DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Utc,
};
pub use clip::Clip;

/// Milliseconds in the document timeline. Calendar times are converted once at startup.
pub type Tick = i64;

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn field(s: &str, max: u32) -> Result<u32> {
    ensure!(s.len() == 2 && digits(s), "expected two digits");
    let n = s.parse()?;
    ensure!(n <= max, "field out of range");
    Ok(n)
}

fn decimal(s: &str, scale: Tick) -> Result<Tick> {
    let (whole, fraction) = s.split_once('.').unwrap_or((s, ""));
    ensure!(
        digits(whole) && (!s.contains('.') || digits(fraction)),
        "invalid decimal clock"
    );
    let whole: Tick = whole.parse()?;
    let frac: i128 = fraction
        .chars()
        .take(12)
        .collect::<String>()
        .parse()
        .unwrap_or(0);
    let sub = frac * i128::from(scale) / 10i128.pow(fraction.len().min(12) as u32);
    whole
        .checked_mul(scale)
        .and_then(|v| v.checked_add(sub as Tick))
        .context("clock too large")
}

pub fn clock(s: &str) -> Result<Tick> {
    clock_scaled(s, 1)
}

fn clock_scaled(s: &str, units: Tick) -> Result<Tick> {
    let s = s.trim();
    if s.contains(':') {
        let parts: Vec<_> = s.split(':').collect();
        let (hour, min, sec) = match parts.as_slice() {
            [min, sec] => ("00", *min, *sec),
            [hour, min, sec] if hour.len() >= 2 && digits(hour) => (*hour, *min, *sec),
            _ => bail!("invalid colon clock"),
        };
        let m = field(min, 59)?;
        field(sec.split('.').next().unwrap(), 59)?;
        return decimal(hour, 3_600_000 * units)?
            .checked_add(Tick::from(m) * 60_000 * units)
            .and_then(|v| v.checked_add(decimal(sec, 1000 * units).ok()?))
            .context("invalid or oversized clock");
    }
    for (unit, scale) in [("min", 60_000), ("ms", 1), ("h", 3_600_000), ("s", 1000)] {
        if let Some(n) = s.strip_suffix(unit) {
            return decimal(n, scale * units);
        }
    }
    decimal(s, 1000 * units)
}

/// Shared clock-based duration attributes. Media with an unknown simple
/// duration bind it later, when the decoder supplies a measurement.
pub struct DurationSpec {
    pub dur: Option<Tick>,
    pub min: Tick,
    pub max: Tick,
    pub repeat_dur: Option<Tick>,
    pub repetitions: Option<f64>,
}

impl DurationSpec {
    pub fn parse(n: roxmltree::Node) -> Result<Self> {
        let duration = |key| {
            n.attribute(key)
                .map(|v| match v.trim() {
                    "indefinite" => Ok(Tick::MAX),
                    value => clock(value),
                })
                .transpose()
                .with_context(|| format!("invalid {key}"))
        };
        let dur = if n.attribute("dur") == Some("media") {
            None
        } else {
            duration("dur")?
        };
        let bound = |key| n.attribute(key).and_then(|v| clock(v).ok());
        let min = bound("min").unwrap_or(0);
        let max = bound("max").filter(|m| *m > 0).unwrap_or(Tick::MAX);
        let (min, max) = if min <= max {
            (min, max)
        } else {
            (0, Tick::MAX)
        };
        let repeat_dur = duration("repeatDur")?;
        let repetitions = match n.attribute("repeatCount").map(str::trim) {
            None if repeat_dur.is_none() => Some(1.),
            None | Some("indefinite") => None,
            Some(value) => {
                ensure!(
                    value.bytes().all(|b| b.is_ascii_digit() || b == b'.'),
                    "invalid repeatCount"
                );
                let count = value.parse::<f64>()?;
                ensure!(
                    count.is_finite() && count > 0.,
                    "repeatCount must be positive"
                );
                Some(count)
            }
        };
        Ok(Self {
            dur,
            min,
            max,
            repeat_dur,
            repetitions,
        })
    }

    // The minimum may keep a link active after its final iteration.
    pub fn repeating_span(&self) -> Tick {
        let simple = self.dur.unwrap_or(Tick::MAX);
        let repeated = match (simple, self.repetitions) {
            (0, _) => 0,
            (Tick::MAX, _) | (_, None) => Tick::MAX,
            (_, Some(count)) => (simple as f64 * count) as Tick,
        };
        repeated.min(self.repeat_dur.unwrap_or(Tick::MAX))
    }

    pub fn link_span(&self, available: Tick) -> Tick {
        self.repeating_span()
            .min(available)
            .clamp(self.min, self.max)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Event {
    Begin,
    End,
    Repeat(Option<u64>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Point {
    Begin,
    End,
    Event(Event),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Input {
    Key(char),
    Activate(roxmltree::NodeId),
    Traverse(roxmltree::NodeId),
    Boundary(roxmltree::NodeId, Point),
    Forecast(roxmltree::NodeId, Tick),
    StateChange(usize),
    Enter(roxmltree::NodeId),
    Leave(roxmltree::NodeId),
    Focus(roxmltree::NodeId),
    Blur(roxmltree::NodeId),
}

pub(crate) fn offset(tail: &str) -> Result<Tick> {
    let tail = tail.trim();
    if tail.is_empty() {
        return Ok(0);
    }
    ensure!(
        tail.starts_with(['+', '-']),
        "expected signed timing offset"
    );
    let value = clock(&tail[1..])?;
    Ok(if tail.starts_with('-') { -value } else { value })
}

// A time-only value still depends on the presentation's local calendar
// date, including when the author specified the time zone explicitly.
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy, Debug)]
pub enum TimeBase {
    Relative,
    Absolute,
    Local,
}

#[derive(Clone, Copy, Debug)]
pub enum Time {
    Input(Input, Tick),
    Indefinite,
    Offset(Tick),
    Document {
        at: Tick,
        local: bool,
    },
    Sync {
        sibling: usize,
        point: Point,
        offset: Tick,
    },
}

// A literal semicolon is also a legal access key.
pub fn values(value: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(value);
    std::iter::from_fn(move || {
        let s = rest.take()?.trim_start();
        let skip = if s.starts_with("accesskey(;)")
            || s.starts_with("accesskey(')")
            || s.starts_with("accesskey(\")")
        {
            "accesskey(;)".len()
        } else {
            0
        };
        // A stateChange XPath can contain quoted semicolons.
        let mut quote = None;
        if let Some(offset) = s[skip..].find(|c: char| {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() && matches!(c, '\'' | '"') {
                quote = Some(c);
            }
            c == ';' && quote.is_none()
        }) {
            let i = skip + offset;
            rest = Some(&s[i + 1..]);
            Some(&s[..i])
        } else {
            Some(s)
        }
    })
}

// SMIL 1.0 syncbase syntax names a begin, an end, or an offset from
// the source begin. Resolve it through the same graph as modern references.
pub(crate) fn legacy_syncbase(s: &str) -> Result<(&str, Point, Tick)> {
    let (id, point) = s
        .strip_prefix("id(")
        .and_then(|s| s.strip_suffix(')'))
        .and_then(|s| s.split_once(")("))
        .context("expected id(name)(begin), id(name)(end) or id(name)(clock)")?;
    ensure!(
        !id.is_empty() && !id.contains(['(', ')']),
        "invalid legacy syncbase id"
    );
    Ok(match point {
        "begin" => (id, Point::Begin, 0),
        "end" => (id, Point::End, 0),
        value => (id, Point::Begin, clock(value)?),
    })
}

/// Total duration from the first start to the last end, with a begin
/// delay between successive copies. The initial delay precedes this span.
pub fn legacy_span(duration: Tick, delay: Tick, count: f64) -> Tick {
    let copies = count as Tick;
    let gaps = delay.saturating_mul(copies - 1);
    duration.saturating_mul(copies).saturating_add(gaps)
}

pub fn legacy_repeat(n: roxmltree::Node) -> Result<Option<Option<f64>>> {
    let Some(value) = n.attribute("repeat") else {
        return Ok(None);
    };
    // Later timing controls take precedence, even over an invalid legacy count.
    if n.has_attribute("repeatCount")
        || n.has_attribute("repeatDur")
        || n.attribute("end").is_some_and(|v| {
            let v = v.trim();
            clock(v.strip_prefix(['+', '-']).unwrap_or(v)).is_err() && legacy_syncbase(v).is_err()
        })
    {
        return Ok(None);
    }
    let value = value.trim();
    if value == "indefinite" {
        return Ok(Some(None));
    }
    ensure!(
        digits(value),
        "repeat must be a positive integer or indefinite"
    );
    let count = value.parse::<u64>()?;
    ensure!(count > 0, "repeat must be positive");
    Ok(Some(Some(count as f64)))
}

pub(crate) fn reference_value(s: &str) -> Result<Option<(String, Point, Tick)>> {
    if s.starts_with("id(") {
        let (id, point, offset) = legacy_syncbase(s)?;
        return Ok(Some((id.into(), point, offset)));
    }
    // A decimal offset can itself contain a dot. Scan from the right
    // until we encounter a supported time symbol.
    for (index, _) in s.rmatch_indices('.').take(2) {
        let id = &s[..index];
        let rest = &s[index + 1..];
        let split = rest.find(['+', '-']).unwrap_or(rest.len());
        let (symbol, tail) = rest.split_at(split);
        let point = match symbol.trim_end() {
            "begin" => Point::Begin,
            "end" => Point::End,
            "beginEvent" => Point::Event(Event::Begin),
            "endEvent" => Point::Event(Event::End),
            "repeatEvent" | "repeat" => Point::Event(Event::Repeat(None)),
            value if value.starts_with("repeat(") && value.ends_with(')') => {
                let number = &value[7..value.len() - 1];
                ensure!(digits(number), "invalid repeat iteration");
                Point::Event(Event::Repeat(Some(number.parse()?)))
            }
            _ => continue,
        };
        let id = id.replace(r"\.", ".").replace(r"\-", "-");
        let offset = offset(tail)?;
        return Ok(Some((id, point, offset)));
    }
    Ok(None)
}

impl Time {
    pub fn base(self) -> TimeBase {
        match self {
            Self::Document { local: true, .. } => TimeBase::Local,
            Self::Document { .. } => TimeBase::Absolute,
            _ => TimeBase::Relative,
        }
    }

    pub fn parse(s: &str, epoch: DateTime<Utc>) -> Result<Self> {
        let s = s.trim();
        if let Some(inner) = s
            .strip_prefix("wallclock(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let (date, local) = wallclock(inner.trim(), epoch)?;
            return Ok(Self::Document {
                at: deadline(date - epoch),
                local,
            });
        }
        let n = clock(s.trim_start_matches(['+', '-']))?;
        ensure!(
            !s.get(1..).unwrap_or("").starts_with(['+', '-']),
            "invalid sign"
        );
        Ok(Self::Offset(if s.starts_with('-') { -n } else { n }))
    }

    pub fn scoped(
        s: &str,
        epoch: DateTime<Utc>,
        siblings: Option<&std::collections::HashMap<&str, usize>>,
        node: roxmltree::NodeId,
        timed: &std::collections::HashMap<&str, Option<roxmltree::NodeId>>,
        media: &std::collections::HashMap<&str, Option<roxmltree::NodeId>>,
    ) -> Result<Self> {
        let s = s.trim();
        if s == "indefinite" {
            return Ok(Self::Indefinite);
        }
        if let Some(value) = s.strip_prefix("accesskey(") {
            let key = value
                .chars()
                .next()
                .context("missing accesskey character")?;
            let tail = value[key.len_utf8()..]
                .strip_prefix(')')
                .context("accesskey requires one character")?;
            return Ok(Self::Input(Input::Key(key), offset(tail)?));
        }
        for (name, kind) in [
            ("activateEvent", Input::Activate as fn(_) -> _),
            ("inBoundsEvent", Input::Enter),
            ("outOfBoundsEvent", Input::Leave),
            ("focusInEvent", Input::Focus),
            ("focusOutEvent", Input::Blur),
        ] {
            if let Some((prefix, tail)) = s.rsplit_once(name) {
                let target = if prefix.is_empty() {
                    node
                } else if let Some(id) = prefix.strip_suffix('.') {
                    let id = id.replace(r"\.", ".").replace(r"\-", "-");
                    media
                        .get(id.as_str())
                        .copied()
                        .flatten()
                        .with_context(|| format!("unknown or ambiguous input target {id}"))?
                } else {
                    continue;
                };
                return Ok(Self::Input(kind(target), offset(tail)?));
            }
        }
        let reference = |id: &str, point, offset| -> Result<Self> {
            let siblings = siblings.context("syncbase timing requires a parallel parent")?;
            let Some(&sibling) = siblings.get(id) else {
                let source = timed
                    .get(id)
                    .copied()
                    .flatten()
                    .with_context(|| format!("unknown or ambiguous syncbase {id}"))?;
                return Ok(Self::Input(Input::Boundary(source, point), offset));
            };
            Ok(Self::Sync {
                sibling,
                point,
                offset,
            })
        };
        if let Some((id, point, offset)) = reference_value(s)? {
            return reference(&id, point, offset);
        }
        Self::parse(s, epoch)
    }

    pub fn resolve(self, base: Tick) -> Tick {
        match self {
            Self::Offset(n) => base.saturating_add(n),
            Self::Document { at, .. } => at,
            Self::Indefinite | Self::Input(..) => Tick::MAX,
            Self::Sync { .. } => {
                unreachable!("resolve sibling references in the parallel container")
            }
        }
    }
}

// The scheduler samples elapsed time in whole milliseconds. Never wake before
// a calendar boundary, including when the document epoch has sub-ms precision.
pub fn deadline(delta: TimeDelta) -> Tick {
    delta.num_milliseconds() + Tick::from(delta.subsec_nanos() % 1_000_000 > 0)
}

fn calendar_date(s: &str) -> Result<NaiveDate> {
    let mut parts = s.split('-');
    let year = parts.next().unwrap_or_default();
    let month = field(parts.next().unwrap_or_default(), 12)?;
    let day = field(parts.next().unwrap_or_default(), 31)?;
    ensure!(
        year.len() == 4 && digits(year) && parts.next().is_none(),
        "expected YYYY-MM-DD"
    );
    NaiveDate::from_ymd_opt(year.parse()?, month, day).context("invalid calendar date")
}

fn wall_time(s: &str) -> Result<NaiveTime> {
    let mut parts = s.split(':');
    let hour = field(parts.next().unwrap_or_default(), 23)?;
    let minute = field(parts.next().unwrap_or_default(), 59)?;
    if let Some(seconds) = parts.next() {
        field(seconds.split('.').next().unwrap(), 59)?;
        if let Some((_, fraction)) = seconds.split_once('.') {
            ensure!(digits(fraction), "invalid fractional seconds");
        }
        ensure!(parts.next().is_none(), "expected HH:MM:SS");
        Ok(NaiveTime::parse_from_str(s, "%H:%M:%S%.f")?)
    } else {
        NaiveTime::from_hms_opt(hour, minute, 0).context("invalid wall time")
    }
}

pub fn local_datetime(s: &str) -> Result<NaiveDateTime> {
    let (date, time) = s.split_once('T').context("expected date and local time")?;
    Ok(calendar_date(date)?.and_time(wall_time(time)?))
}

fn wallclock(s: &str, epoch: DateTime<Utc>) -> Result<(DateTime<Utc>, bool)> {
    let local_date = epoch.with_timezone(&Local).date_naive();
    let (date, time) = if let Some((date, time)) = s.split_once('T') {
        (calendar_date(date)?, time)
    } else if s.contains(':') {
        (local_date, s)
    } else {
        (calendar_date(s)?, "00:00")
    };
    let (time, zone) = if let Some(t) = time.strip_suffix('Z') {
        (t, Some(FixedOffset::east_opt(0).unwrap()))
    } else if let Some(i) = time.find(['+', '-']) {
        let (hh, mm) = time[i + 1..].split_once(':').context("invalid timezone")?;
        let seconds = field(hh, 23)? * 3600 + field(mm, 59)? * 60;
        let sign = if time.as_bytes()[i] == b'-' { -1 } else { 1 };
        (&time[..i], FixedOffset::east_opt(sign * seconds as i32))
    } else {
        (time, None)
    };
    let datetime = date.and_time(wall_time(time)?);
    let instant = match zone {
        Some(z) => Ok(z.from_local_datetime(&datetime).single().unwrap().to_utc()),
        None => Local
            .from_local_datetime(&datetime)
            .single()
            .map(|t| t.to_utc())
            .context("local time is ambiguous or nonexistent; specify Z or an explicit UTC offset"),
    }?;
    // An undated wall time uses the document's local calendar date, even
    // when the author supplied a zone for the time itself.
    Ok((instant, zone.is_none() || !s.contains('T')))
}
