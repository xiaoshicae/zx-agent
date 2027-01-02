//! 到点的时刻（[`When`]）：反复的是时刻表（[`Timetable`]），即五段的 cron 表达式，按它所在时区的钟点到点；
//! 回看只有一次（[`Once`]）。

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

/// 两次到点之间至少隔多少分钟：每次都要运行模型，更频繁的盯守应交给监控系统。
const MIN_GAP_MINUTES: u32 = 5;
/// 往后找多少天：2 月 29 日最多隔八年才来一次。
const DAYS_AHEAD: usize = 8 * 366;

/// 最远约到多少天之后：更久的事没有人还在等。
const MAX_DAYS_AHEAD: i64 = 90;

/// 什么时候到点。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum When {
    Every(Timetable),
    Once(Once),
}

impl When {
    /// `after` 之后第一次到点的时刻；不再到点时为 `None`。
    pub(crate) fn next_after(&self, after: Timestamp) -> Option<Timestamp> {
        match self {
            Self::Every(timetable) => timetable.next_after(after),
            Self::Once(once) => Timestamp::from_millisecond(once.at_ms).ok().filter(|at| *at > after),
        }
    }

    /// `time` 在它的时区里的写法，精确到分钟。
    pub(crate) fn shown(&self, time: Timestamp) -> String {
        let name = match self {
            Self::Every(timetable) => timetable.time_zone(),
            Self::Once(once) => &once.time_zone,
        };
        // 设下时查过；这台机器不认识的，钟点按 UTC，名字也这么写。
        let (zone, name) = zone_named(name).map_or((TimeZone::UTC, "UTC"), |zone| (zone, name));
        format!("{} {name}", time.to_zoned_datetime(zone).strftime("%Y-%m-%d %H:%M"))
    }
}

/// 只到点一次的时刻。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Once {
    /// 自 Unix 纪元以来的毫秒数。
    at_ms: i64,
    /// 向人说起它时用的时区，IANA 的名字。
    time_zone: String,
}

impl Once {
    /// 从现在起 `minutes` 分钟之后，向人说起时用时区 `time_zone`。错误写给模型看，下同。
    pub(crate) fn after_minutes(minutes: u32, time_zone: &str) -> Result<Self, String> {
        let at = Timestamp::now() + SignedDuration::from_mins(i64::from(minutes));
        zone_named(time_zone)?;
        Self::within_reach(at, time_zone)
    }

    /// 时区 `time_zone` 里的钟点 `local`，写作 `2027-01-03T09:00`。
    pub(crate) fn at_local(local: &str, time_zone: &str) -> Result<Self, String> {
        let wrong = |_| format!("{local:?} is no time of day on a date, such as 2027-01-03T09:00");
        let zone = zone_named(time_zone)?;
        let local: DateTime = local.parse().map_err(wrong)?;
        let zoned = local.to_zoned_datetime(zone).map_err(wrong)?;
        Self::within_reach(zoned.timestamp(), time_zone)
    }

    fn within_reach(at: Timestamp, time_zone: &str) -> Result<Self, String> {
        let ahead = at.duration_since(Timestamp::now());
        if ahead <= SignedDuration::ZERO {
            return Err("that time has passed".into());
        }
        if ahead > SignedDuration::from_hours(24 * MAX_DAYS_AHEAD) {
            return Err(format!("that is more than {MAX_DAYS_AHEAD} days ahead"));
        }
        Ok(Self {
            at_ms: at.as_millisecond(),
            time_zone: time_zone.to_string(),
        })
    }
}

fn zone_named(name: &str) -> Result<TimeZone, String> {
    TimeZone::get(name)
        .map_err(|_| format!("{name:?} is no time zone known here; give an IANA name, such as Asia/Shanghai"))
}

/// 反复到点的时刻。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Written", into = "Written")]
pub(crate) struct Timetable {
    written: Written,
    zone: TimeZone,
    minutes: Field,
    hours: Field,
    days: Field,
    months: Field,
    weekdays: Field,
}

/// 时刻表写下来的样子。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Written {
    cron: String,
    time_zone: String,
}

/// 一段允许的数，每个数一位。
#[derive(Clone, Copy, Debug)]
struct Field {
    allowed: u64,
    /// 写的是 `*`，即没有限定。
    any: bool,
}

impl Field {
    /// 段 `text`，其中的数在 `least` 到 `most` 之间：逗号隔开的 `*`、`a` 或 `a-b`，各可带 `/步长`。
    fn parse(text: &str, name: &str, least: u32, most: u32) -> Result<Self, String> {
        let wrong = || format!("the {name} {text:?} is not a list of numbers and ranges from {least} to {most}");
        let mut allowed = 0;
        for part in text.split(',') {
            let (range, step) = match part.split_once('/') {
                Some((range, step)) => (range, Some(step)),
                None => (part, None),
            };
            let (from, to) = match (range, range.split_once('-')) {
                ("*", _) => (least, most),
                (_, Some((from, to))) => (number(from).ok_or_else(wrong)?, number(to).ok_or_else(wrong)?),
                (from, None) => {
                    let from = number(from).ok_or_else(wrong)?;
                    // `5/15` 从 5 起每隔 15。
                    (from, if step.is_some() { most } else { from })
                }
            };
            let step = step
                .map_or(Some(1), number)
                .filter(|step| *step > 0)
                .ok_or_else(wrong)?;
            if from < least || to > most || from > to {
                return Err(wrong());
            }
            for number in (from..=to).step_by(step as usize) {
                allowed |= 1 << number;
            }
        }
        Ok(Self {
            allowed,
            any: text == "*",
        })
    }

    fn allows(self, number: i8) -> bool {
        u32::try_from(number).is_ok_and(|number| self.allowed & (1 << number) != 0)
    }

    /// 允许的数，从小到大。
    fn numbers(self) -> impl Iterator<Item = i8> {
        (0..60).filter(move |number| self.allows(*number))
    }
}

/// `text` 写的数：只有数字，没有符号。
fn number(text: &str) -> Option<u32> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    digits.then(|| text.parse().ok()).flatten()
}

impl Timetable {
    /// 在时区 `time_zone`（IANA 的名字）里按 `cron` 到点。错误写给模型看：写得不对、太频繁、从不到点，
    /// 或不认识的时区。
    pub(crate) fn parse(cron: &str, time_zone: &str) -> Result<Self, String> {
        let fields: Vec<&str> = cron.split_whitespace().collect();
        let [minutes, hours, days, months, weekdays] = fields[..] else {
            return Err(format!(
                "{cron:?} is not a cron expression of five fields: minute, hour, day of month, month, day of week"
            ));
        };
        let mut weekdays = Field::parse(weekdays, "day of week", 0, 7)?;
        // 0 与 7 都是星期日。
        weekdays.allowed |= weekdays.allowed >> 7;
        let timetable = Self {
            written: Written {
                cron: fields.join(" "),
                time_zone: time_zone.to_string(),
            },
            zone: zone_named(time_zone)?,
            minutes: Field::parse(minutes, "minute", 0, 59)?,
            hours: Field::parse(hours, "hour", 0, 23)?,
            days: Field::parse(days, "day of month", 1, 31)?,
            months: Field::parse(months, "month", 1, 12)?,
            weekdays,
        };
        if timetable.gap() < MIN_GAP_MINUTES {
            return Err(format!(
                "{cron:?} comes more often than every {MIN_GAP_MINUTES} minutes"
            ));
        }
        if timetable.next_after(Timestamp::now()).is_none() {
            return Err(format!("{cron:?} never comes"));
        }
        Ok(timetable)
    }

    pub(crate) fn cron(&self) -> &str {
        &self.written.cron
    }

    pub(crate) fn time_zone(&self) -> &str {
        &self.written.time_zone
    }

    /// `after` 之后第一次到点的时刻；不再到点时为 `None`。
    ///
    /// 夏令时开始时跳过的钟点，顺延同样的时长；结束时重复的钟点，只在第一次到点。
    pub(crate) fn next_after(&self, after: Timestamp) -> Option<Timestamp> {
        let today = after.to_zoned_datetime(self.zone.clone()).date();
        let days = std::iter::successors(Some(today), |day| day.tomorrow().ok()).take(DAYS_AHEAD);
        days.filter(|day| self.comes_on(*day))
            .find_map(|day| self.times_on(day).find(|time| *time > after))
    }

    /// 这一天是否到点。日与星期都限定时，符合其一就算，与 cron 一样。
    fn comes_on(&self, date: Date) -> bool {
        let day = self.days.allows(date.day());
        let weekday = self.weekdays.allows(date.weekday().to_sunday_zero_offset());
        let either = !self.days.any && !self.weekdays.any;
        self.months.allows(date.month()) && if either { day || weekday } else { day && weekday }
    }

    /// 这一天到点的各个时刻，从早到晚。
    fn times_on(&self, date: Date) -> impl Iterator<Item = Timestamp> {
        let times = self
            .hours
            .numbers()
            .flat_map(|hour| self.minutes.numbers().map(move |minute| (hour, minute)));
        times.filter_map(move |(hour, minute)| {
            let local = date.at(hour, minute, 0, 0);
            let zoned: Option<ZonedDateTime> = local.to_zoned_datetime(self.zone.clone()).ok();
            zoned.map(|zoned| zoned.timestamp())
        })
    }

    /// 一小时里两次到点之间最短的分钟数，含跨到下一小时的。
    fn gap(&self) -> u32 {
        let minutes: Vec<u32> = self
            .minutes
            .numbers()
            .filter_map(|minute| u32::try_from(minute).ok())
            .collect();
        let next = minutes
            .iter()
            .skip(1)
            .copied()
            .chain(minutes.first().map(|first| first + 60));
        minutes
            .iter()
            .zip(next)
            .map(|(minute, next)| next - minute)
            .min()
            .unwrap_or(60)
    }
}

impl TryFrom<Written> for Timetable {
    type Error = String;

    fn try_from(Written { cron, time_zone }: Written) -> Result<Self, String> {
        Self::parse(&cron, &time_zone)
    }
}

impl From<Timetable> for Written {
    fn from(timetable: Timetable) -> Self {
        timetable.written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 时区 `zone` 里从 `after` 起，`cron` 接下来 `count` 次到点的时刻，按 UTC。
    fn coming(cron: &str, zone: &str, after: &str, count: usize) -> Vec<String> {
        let timetable = Timetable::parse(cron, zone).unwrap();
        let after: Timestamp = after.parse().unwrap();
        std::iter::successors(timetable.next_after(after), |time| timetable.next_after(*time))
            .take(count)
            .map(|time| time.to_string())
            .collect()
    }

    #[test]
    fn a_timetable_comes_at_the_times_of_day_of_its_zone() {
        // 北京时间每个工作日 9:00；2027-01-01 是星期五。
        assert_eq!(
            coming("0 9 * * 1-5", "Asia/Shanghai", "2027-01-01T00:59:59Z", 3),
            ["2027-01-01T01:00:00Z", "2027-01-04T01:00:00Z", "2027-01-05T01:00:00Z"]
        );
        assert_eq!(
            coming("*/20 8-9 * * *", "UTC", "2027-01-01T09:20:00Z", 3),
            ["2027-01-01T09:40:00Z", "2027-01-02T08:00:00Z", "2027-01-02T08:20:00Z"]
        );
        assert_eq!(
            coming("5/25 0 1 1,7 *", "UTC", "2027-01-01T00:05:00Z", 3),
            ["2027-01-01T00:30:00Z", "2027-01-01T00:55:00Z", "2027-07-01T00:05:00Z"]
        );
    }

    #[test]
    fn sunday_is_0_and_7_and_either_of_two_kinds_of_days_will_do() {
        for sunday in ["0 0 * * 0", "0 0 * * 7"] {
            assert_eq!(
                coming(sunday, "UTC", "2027-01-01T00:00:00Z", 1),
                ["2027-01-03T00:00:00Z"]
            );
        }
        // 每月 2 日，以及每个星期日。
        assert_eq!(
            coming("0 0 2 * 0", "UTC", "2027-01-01T00:00:00Z", 3),
            ["2027-01-02T00:00:00Z", "2027-01-03T00:00:00Z", "2027-01-10T00:00:00Z"]
        );
    }

    #[test]
    fn a_time_the_clocks_skip_comes_later_and_one_they_repeat_comes_once() {
        // 2027-03-14 02:00 拨到 03:00。
        assert_eq!(
            coming("30 2 * * *", "America/New_York", "2027-03-13T12:00:00Z", 2),
            ["2027-03-14T07:30:00Z", "2027-03-15T06:30:00Z"]
        );
        // 2027-11-07 02:00 拨回 01:00。
        assert_eq!(
            coming("30 1 * * *", "America/New_York", "2027-11-06T12:00:00Z", 2),
            ["2027-11-07T05:30:00Z", "2027-11-08T06:30:00Z"]
        );
    }

    #[test]
    fn a_leap_day_is_found_years_ahead() {
        assert_eq!(
            coming("0 0 29 2 *", "UTC", "2096-03-01T00:00:00Z", 1),
            ["2104-02-29T00:00:00Z"]
        );
    }

    #[test]
    fn what_is_no_timetable_is_refused_with_the_reason() {
        let cases = [
            ("0 9 * *", "UTC", "five fields"),
            ("60 * * * *", "UTC", "the minute \"60\" is not a list"),
            ("0 24 * * *", "UTC", "the hour \"24\""),
            ("0 0 0 * *", "UTC", "the day of month \"0\""),
            ("0 0 * JAN *", "UTC", "the month \"JAN\""),
            ("0 0 * * 5-1", "UTC", "the day of week \"5-1\""),
            ("*/0 * * * *", "UTC", "the minute \"*/0\""),
            ("+5 * * * *", "UTC", "the minute \"+5\""),
            (", * * * *", "UTC", "the minute \",\""),
            ("* * * * *", "UTC", "more often than every 5 minutes"),
            ("0,58 * * * *", "UTC", "more often than every 5 minutes"),
            ("0 0 30 2 *", "UTC", "never comes"),
            ("0 9 * * *", "Mars/Olympus", "no time zone known here"),
        ];
        for (cron, zone, expected) in cases {
            let error = Timetable::parse(cron, zone).unwrap_err();
            assert!(error.contains(expected), "{cron} {zone}: {error}");
        }
    }

    #[test]
    fn a_timetable_is_kept_as_it_was_written() {
        let record = r#"{"cron":"0 9 * * 1-5","timeZone":"Asia/Shanghai"}"#;
        let timetable: Timetable = serde_json::from_str(record).unwrap();
        assert_eq!(serde_json::to_string(&timetable).unwrap(), record);
        assert_eq!(
            When::Every(timetable).shown("2027-01-01T01:00:00Z".parse().unwrap()),
            "2027-01-01 09:00 Asia/Shanghai"
        );
    }
}
