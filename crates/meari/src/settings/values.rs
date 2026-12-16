use std::fmt;
use std::time::Duration;

use crate::CommandResult;

pub(crate) type DurationValue = UnitValue<Duration>;
pub(crate) type SizeValue = UnitValue<u64>;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct UnitValue<T> {
    pub(crate) parsed: T,
    text: String,
}

impl<T> UnitValue<T> {
    pub(super) fn new(parsed: T, text: &str) -> Self {
        Self {
            parsed,
            text: text.to_owned(),
        }
    }
}

impl<T> fmt::Display for UnitValue<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

pub(crate) const HTTP_PORT_ERROR: &str = "use 0 or a port between 1024 and 65535";
pub(crate) const LOG_MAX_SIZE_ERROR: &str = "use a size of at least 1KiB";
pub(crate) const GC_DURATION_ERROR: &str = "use a duration of at least 60s";
pub(crate) const DURATION_ERROR: &str = "use a positive integer followed by s, m, h, or d";
pub(crate) const DURATION_OVERFLOW: &str = "duration must fit in i64 milliseconds";
pub(crate) const SIZE_ERROR: &str = "use a positive integer followed by B, KiB, MiB, or GiB";
pub(crate) const SIZE_OVERFLOW: &str = "size must fit in u64 bytes";
pub(crate) const NONEMPTY_TEXT_ERROR: &str = "must not be empty";

pub(crate) fn nonempty_text(value: &str) -> Result<&str, &'static str> {
    let value = value.trim();
    if value.is_empty() {
        return Err(NONEMPTY_TEXT_ERROR);
    }
    Ok(value)
}

pub(crate) fn http_port(value: &str) -> CommandResult<u16> {
    match value.parse::<u16>() {
        Ok(port @ (0 | 1024..=u16::MAX)) => Ok(port),
        Ok(_) | Err(_) => Err(HTTP_PORT_ERROR.to_owned()),
    }
}

pub(crate) fn parse_log_max_size(value: &str) -> CommandResult<SizeValue> {
    let size = parse_size(value)?;
    if size.parsed < 1_024 {
        return Err(LOG_MAX_SIZE_ERROR.to_owned());
    }
    Ok(size)
}

pub(crate) fn parse_gc_minute_duration(value: &str) -> CommandResult<DurationValue> {
    let duration = parse_duration(value)?;
    if duration.parsed < Duration::from_secs(60) {
        return Err(GC_DURATION_ERROR.to_owned());
    }
    Ok(duration)
}

pub(crate) fn parse_duration(value: &str) -> CommandResult<DurationValue> {
    let invalid = || DURATION_ERROR.to_owned();
    let (amount, unit) = amount_and_unit(value).ok_or_else(invalid)?;
    let seconds_per_unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return Err(invalid()),
    };
    amount
        .checked_mul(seconds_per_unit)
        .map(Duration::from_secs)
        .filter(|duration| i64::try_from(duration.as_millis()).is_ok())
        .map(|duration| UnitValue::new(duration, value))
        .ok_or_else(|| DURATION_OVERFLOW.to_owned())
}

pub(crate) fn parse_size(value: &str) -> CommandResult<SizeValue> {
    let invalid = || SIZE_ERROR.to_owned();
    let (amount, unit) = amount_and_unit(value).ok_or_else(invalid)?;
    let bytes_per_unit = match unit {
        "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        _ => return Err(invalid()),
    };
    amount
        .checked_mul(bytes_per_unit)
        .map(|bytes| UnitValue::new(bytes, value))
        .ok_or_else(|| SIZE_OVERFLOW.to_owned())
}

fn amount_and_unit(value: &str) -> Option<(u64, &str)> {
    let unit_start = value.find(|character: char| !character.is_ascii_digit())?;
    let (amount, unit) = value.split_at(unit_start);
    let amount = amount.parse().ok()?;
    (amount > 0).then_some((amount, unit))
}
