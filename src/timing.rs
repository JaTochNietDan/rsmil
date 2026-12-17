use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveTime, TimeZone, Utc};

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
        return decimal(hour, 3_600_000)?
            .checked_add(Tick::from(m) * 60_000)
            .and_then(|v| v.checked_add(decimal(sec, 1000).ok()?))
            .context("invalid or oversized clock");
    }
    for (unit, scale) in [("min", 60_000), ("ms", 1), ("h", 3_600_000), ("s", 1000)] {
        if let Some(n) = s.strip_suffix(unit) {
            return decimal(n, scale);
        }
    }
    decimal(s, 1000)
}

#[derive(Clone, Copy, Debug)]
pub enum Time {
    Offset(Tick),
    Document(Tick),
    Sync {
        sibling: usize,
        end: bool,
        offset: Tick,
    },
}

impl Time {
    pub fn parse(s: &str, epoch: DateTime<Utc>) -> Result<Self> {
        let s = s.trim();
        if let Some(inner) = s
            .strip_prefix("wallclock(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let date = wallclock(inner.trim(), epoch)?;
            return Ok(Self::Document((date - epoch).num_milliseconds()));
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
    ) -> Result<Self> {
        let s = s.trim();
        for (symbol, end) in [(".begin", false), (".end", true)] {
            let Some((id, tail)) = s.rsplit_once(symbol) else {
                continue;
            };
            let tail = tail.trim_start();
            if !tail.is_empty() && !tail.starts_with(['+', '-']) {
                continue;
            }
            let id = id.replace(r"\.", ".").replace(r"\-", "-");
            let sibling = *siblings
                .context("syncbase timing requires a parallel parent")?
                .get(id.as_str())
                .with_context(|| format!("unknown syncbase sibling {id}"))?;
            let offset = if tail.is_empty() {
                0
            } else {
                let value = clock(&tail[1..])?;
                if tail.starts_with('-') { -value } else { value }
            };
            return Ok(Self::Sync {
                sibling,
                end,
                offset,
            });
        }
        Self::parse(s, epoch)
    }

    pub fn resolve(self, base: Tick) -> Tick {
        match self {
            Self::Offset(n) => base.saturating_add(n),
            Self::Document(n) => n,
            Self::Sync { .. } => {
                unreachable!("resolve sibling references in the parallel container")
            }
        }
    }
}

fn wallclock(s: &str, epoch: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let local_date = epoch.with_timezone(&Local).date_naive();
    let (date, time) = if let Some((date, time)) = s.split_once('T') {
        (NaiveDate::parse_from_str(date, "%Y-%m-%d")?, time)
    } else if s.contains(':') {
        (local_date, s)
    } else {
        (NaiveDate::parse_from_str(s, "%Y-%m-%d")?, "00:00")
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
    let time = NaiveTime::parse_from_str(time, "%H:%M:%S%.f")
        .or_else(|_| NaiveTime::parse_from_str(time, "%H:%M"))?;
    let datetime = date.and_time(time);
    match zone {
        Some(z) => Ok(z.from_local_datetime(&datetime).single().unwrap().to_utc()),
        None => Local
            .from_local_datetime(&datetime)
            .single()
            .map(|t| t.to_utc())
            .context("local time is ambiguous or nonexistent; specify Z or an explicit UTC offset"),
    }
}
