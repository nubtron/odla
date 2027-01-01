//! How long something took, written as the two largest units: `7m 32s`.

use std::time::{Duration, SystemTime};

/// Time of day in the system time zone, also for entries from a previous session.
pub fn clock(at: SystemTime) -> Option<String> {
    let time = jiff::Timestamp::try_from(at).ok()?;
    Some(jiff::tz::TimeZone::system().to_datetime(time).strftime("%H:%M").to_string())
}

/// Such as `5s`, `7m 32s`, `1h 02m` and `2d 03h`. Below a second is `0s`, and
/// a second unit of nothing is left out, so an exact minute is `12m`.
pub fn human(time: Duration) -> String {
    shown(time, false)
}

/// [`human`] without seconds, unless under a minute, where seconds are all
/// there is: `45s`, then `1m`, `7m`, `1h 02m`. For an age that is read, not
/// a duration that is counted.
pub fn human_coarse(time: Duration) -> String {
    shown(time, true)
}

fn shown(time: Duration, coarse: bool) -> String {
    let seconds = time.as_secs();
    // Coarse cuts the seconds off a whole minute, so no seconds unit is
    // left to show.
    let seconds = if coarse && seconds >= 60 { seconds - seconds % 60 } else { seconds };
    let units = [(seconds / 86_400, "d"), (seconds / 3_600 % 24, "h"), (seconds / 60 % 60, "m"), (seconds % 60, "s")];
    let at = units.iter().position(|(value, _)| *value > 0).unwrap_or(3);
    let (value, unit) = units[at];
    match units.get(at + 1) {
        Some((next, next_unit)) if *next > 0 => format!("{value}{unit} {next:02}{next_unit}"),
        _ => format!("{value}{unit}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_largest_units() {
        let shown = |seconds| human(Duration::from_secs(seconds));
        assert_eq!(
            [0, 5, 60, 65, 452, 720, 3600, 3720, 86_400, 90_061, 187_200].map(shown),
            ["0s", "5s", "1m", "1m 05s", "7m 32s", "12m", "1h", "1h 02m", "1d", "1d 01h", "2d 04h"]
        );
        assert_eq!(human(Duration::from_millis(1500)), "1s");
    }

    #[test]
    fn coarse_keeps_seconds_only_under_a_minute() {
        let shown = |seconds| human_coarse(Duration::from_secs(seconds));
        assert_eq!(
            [0, 5, 59, 60, 65, 452, 720, 3600, 3661, 3720, 86_400, 90_061].map(shown),
            ["0s", "5s", "59s", "1m", "1m", "7m", "12m", "1h", "1h 01m", "1h 02m", "1d", "1d 01h"]
        );
        assert_eq!(human_coarse(Duration::from_millis(1500)), "1s");
    }
}
