use std::time::{SystemTime, UNIX_EPOCH};

use crate::CommandResult;

pub(super) fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(error) => i64::try_from(error.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
    }
}

pub(super) fn format_utc(timestamp_ms: i64) -> CommandResult<String> {
    let Some((year, month, day, hour, minute)) = utc_minute(timestamp_ms) else {
        return Err(format!(
            "manifest timestamp {timestamp_ms} ms is outside the RFC 3339 year range"
        ));
    };
    let second = timestamp_ms.div_euclid(1_000).rem_euclid(60);
    let millis = timestamp_ms.rem_euclid(1_000);
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
    ))
}

pub(super) fn format_utc_minute(timestamp_ms: i64) -> String {
    let Some((year, month, day, hour, minute)) = utc_minute(timestamp_ms) else {
        return "-".to_owned();
    };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

fn utc_minute(timestamp_ms: i64) -> Option<(i64, i64, i64, i64, i64)> {
    let minutes = timestamp_ms.div_euclid(60_000);
    let minutes_in_day = minutes.rem_euclid(1_440);
    let (year, month, day) = civil_date(minutes.div_euclid(1_440));
    (0..=9_999).contains(&year).then_some((
        year,
        month,
        day,
        minutes_in_day / 60,
        minutes_in_day % 60,
    ))
}

fn civil_date(days_since_epoch: i64) -> (i64, i64, i64) {
    // A Gregorian era starts in March so the leap day is at the end of the year.
    const DAYS_PER_ERA: i64 = 146_097;
    const DAYS_TO_UNIX_EPOCH: i64 = 719_468;
    let days = days_since_epoch + DAYS_TO_UNIX_EPOCH;
    let era = days.div_euclid(DAYS_PER_ERA);
    let day_of_era = days.rem_euclid(DAYS_PER_ERA);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_across_the_epoch_and_leap_days() {
        for (millis, expected) in [
            (-2_203_891_200_000, "1900-03-01T00:00:00.000Z"),
            (-86_400_001, "1969-12-30T23:59:59.999Z"),
            (-1, "1969-12-31T23:59:59.999Z"),
            (0, "1970-01-01T00:00:00.000Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (1_700_000_000_123, "2023-11-14T22:13:20.123Z"),
            (253_402_300_799_999, "9999-12-31T23:59:59.999Z"),
        ] {
            assert_eq!(format_utc(millis).expect("RFC 3339 timestamp"), expected);
        }
    }

    #[test]
    fn refuses_years_outside_the_rfc_3339_range() {
        for millis in [i64::MIN, 253_402_300_800_000, i64::MAX] {
            assert!(format_utc(millis).is_err());
        }
    }

    #[test]
    fn formats_utc_minutes_within_four_digit_years() {
        for (millis, expected) in [
            (i64::MIN, "-"),
            (-62_167_219_200_001, "-"),
            (-62_167_219_200_000, "0000-01-01 00:00"),
            (-1, "1969-12-31 23:59"),
            (1_700_000_000_123, "2023-11-14 22:13"),
            (253_402_300_799_999, "9999-12-31 23:59"),
            (253_402_300_800_000, "-"),
            (i64::MAX, "-"),
        ] {
            assert_eq!(format_utc_minute(millis), expected);
        }
    }
}
