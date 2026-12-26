//! Times: once, or again and again in the five fields of cron.

use anyhow::{Context, bail, ensure};
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Schedule {
    Once(Timestamp),
    Cron(String),
}

impl Schedule {
    /// `+90m`, `09:00`, `2026-12-27 09:00` or `0 9 * * 1-5`, in local time.
    pub fn parse(text: &str, now: Timestamp, zone: &TimeZone) -> anyhow::Result<Self> {
        let text = text.trim();
        if let Some(wait) = text.strip_prefix('+') {
            return Ok(Self::Once(now.checked_add(duration(wait)?)?));
        }
        if text.split_whitespace().count() == 5 {
            let cron = Cron::parse(text)?;
            cron.next(now, zone).with_context(|| format!("`{text}` never comes"))?;
            return Ok(Self::Cron(text.into()));
        }
        if let Ok(date) = text.parse::<DateTime>() {
            let time = date.to_zoned_datetime(zone.clone())?.timestamp();
            ensure!(time > now, "{text} is over");
            return Ok(Self::Once(time));
        }
        let Ok(time) = text.parse::<Time>() else {
            bail!("`{text}` is not a time: use `+90m`, `09:00`, `2026-12-27 09:00`, or five fields of cron such as `0 9 * * 1-5`");
        };
        let today = now.to_zoned_datetime(zone.clone()).date();
        let at = |date: Date| anyhow::Ok(date.to_datetime(time).to_zoned_datetime(zone.clone())?.timestamp());
        let first = at(today)?;
        Ok(Self::Once(if first > now { first } else { at(today.tomorrow()?)? }))
    }

    /// The first time after `since`, which may be in the past.
    pub fn next(&self, since: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        match self {
            Self::Once(time) => Some(*time),
            Self::Cron(text) => Cron::parse(text).ok()?.next(since, zone),
        }
    }
}

/// Such as `90m`; the units are s, m, h and d.
fn duration(text: &str) -> anyhow::Result<SignedDuration> {
    let unit = match text.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 24 * 3600,
        _ => 0,
    };
    let count = (unit > 0).then(|| text[..text.len() - 1].parse::<u32>().ok()).flatten();
    let count = count.with_context(|| format!("`+{text}` is not a time to wait: use such as `+90m`, with s, m, h or d"))?;
    Ok(SignedDuration::from_secs(i64::from(count) * unit))
}

/// A bit for each value that fits.
struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// Whether both days are given. Then one of them is enough, as in cron.
    either: bool,
}

impl Cron {
    fn parse(text: &str) -> anyhow::Result<Self> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minutes, hours, days, months, weekdays] = fields[..] else { bail!("cron has five fields") };
        let mut week = field(weekdays, 0, 7)?;
        // Sunday is 0 and 7.
        week |= week >> 7 & 1;
        Ok(Self {
            minutes: field(minutes, 0, 59)?,
            hours: field(hours, 0, 23)?,
            days: field(days, 1, 31)?,
            months: field(months, 1, 12)?,
            weekdays: week,
            either: !days.starts_with('*') && !weekdays.starts_with('*'),
        })
    }

    fn is_on(&self, date: Date) -> bool {
        let has = |bits: u64, value: i8| bits >> value & 1 == 1;
        let (day, weekday) = (has(self.days, date.day()), has(self.weekdays, date.weekday().to_sunday_zero_offset()));
        has(self.months, date.month()) && if self.either { day || weekday } else { day && weekday }
    }

    fn next(&self, since: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        let mut date = since.to_zoned_datetime(zone.clone()).date();
        // February 29 is up to eight years away.
        for _ in 0..=8 * 366 {
            if self.is_on(date) {
                for hour in (0..24).filter(|hour| self.hours >> hour & 1 == 1) {
                    for minute in (0..60).filter(|minute| self.minutes >> minute & 1 == 1) {
                        // A time that the change of the clocks leaves out is an hour later.
                        let time = date.at(hour, minute, 0, 0).to_zoned_datetime(zone.clone()).ok()?.timestamp();
                        if time > since {
                            return Some(time);
                        }
                    }
                }
            }
            date = date.tomorrow().ok()?;
        }
        None
    }
}

/// `*`, `5`, `1-5`, `*/10`, `8-18/2`, and lists of these.
fn field(text: &str, from: u8, to: u8) -> anyhow::Result<u64> {
    let mut bits = 0;
    for part in text.split(',') {
        let wrong = || format!("`{part}` in cron: use numbers from {from} to {to}, such as `5`, `1-5`, `*/10` or `1,3`");
        let number = |text: &str| text.parse::<u8>().ok().filter(|number| (from..=to).contains(number)).with_context(wrong);
        let (range, step) = part.split_once('/').map_or((part, None), |(range, step)| (range, Some(step)));
        let (first, last) = match range.split_once('-') {
            _ if range == "*" => (from, to),
            Some((first, last)) => (number(first)?, number(last)?),
            None => (number(range)?, if step.is_some() { to } else { number(range)? }),
        };
        let step: u8 = step.map_or(Some(1), |step| step.parse().ok()).filter(|step| *step > 0).with_context(wrong)?;
        ensure!(first <= last, wrong());
        for value in (first..=last).step_by(step.into()) {
            bits |= 1 << value;
        }
    }
    Ok(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn madrid() -> TimeZone {
        TimeZone::get("Europe/Madrid").unwrap()
    }

    fn time(text: &str) -> Timestamp {
        text.parse::<DateTime>().unwrap().to_zoned_datetime(madrid()).unwrap().timestamp()
    }

    /// The times that follow `since`.
    fn after(cron: &str, since: &str, count: usize) -> Vec<String> {
        let schedule = Schedule::parse(cron, time(since), &madrid()).unwrap();
        let mut now = time(since);
        (0..count).map(|_| {
            now = schedule.next(now, &madrid()).unwrap();
            now.to_zoned_datetime(madrid()).strftime("%a %m-%d %H:%M").to_string()
        }).collect()
    }

    #[test]
    fn cron_gives_the_next_times() {
        // A Saturday.
        let now = "2026-12-26 04:30";
        assert_eq!(after("0 9 * * 1-5", now, 2), ["Mon 12-28 09:00", "Tue 12-29 09:00"]);
        assert_eq!(after("*/20 8-9 * * *", now, 4), ["Sat 12-26 08:00", "Sat 12-26 08:20", "Sat 12-26 08:40", "Sat 12-26 09:00"]);
        assert_eq!(after("30 4 * * *", now, 1), ["Sun 12-27 04:30"]);
        assert_eq!(after("0 0 * * 7", now, 1), after("0 0 * * 0", now, 1));
        assert_eq!(after("0 0 31 * *", now, 2), ["Thu 12-31 00:00", "Sun 01-31 00:00"]);
        assert_eq!(after("0 0 1 * 1", now, 2), ["Mon 12-28 00:00", "Fri 01-01 00:00"]);
        assert_eq!(after("0 0 29 2 *", now, 1), ["Tue 02-29 00:00"]);
    }

    #[test]
    fn cron_goes_on_when_the_clocks_change() {
        assert_eq!(after("30 2 * * *", "2026-03-28 12:00", 2), ["Sun 03-29 03:30", "Mon 03-30 02:30"]);
        assert_eq!(after("30 2 * * *", "2026-10-24 12:00", 2), ["Sun 10-25 02:30", "Mon 10-26 02:30"]);
    }

    #[test]
    fn a_time_can_be_given_in_several_ways() {
        let now = time("2026-12-26 04:30");
        let once = |text: &str| match Schedule::parse(text, now, &madrid()).unwrap() {
            Schedule::Once(time) => time,
            other => panic!("{other:?}"),
        };
        assert_eq!(once("+90m"), time("2026-12-26 06:00"));
        assert_eq!(once("+2d"), time("2026-12-28 04:30"));
        assert_eq!(once("09:00"), time("2026-12-26 09:00"));
        assert_eq!(once("04:00"), time("2026-12-27 04:00"));
        assert_eq!(once("2027-01-02 09:00"), time("2027-01-02 09:00"));
        for wrong in ["", "soon", "+5", "+m", "+é", "2020-01-01 09:00", "60 * * * *", "* * * * MON", "5-1 * * * *", "*/0 * * * *", "0 0 31 2 *"] {
            assert!(Schedule::parse(wrong, now, &madrid()).is_err(), "{wrong}");
        }
    }
}
