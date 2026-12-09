//! Values of comparison Filters (`size:`, `dm:`, `depth:`, `len:`): numbers with units, dates and
//! their comparisons and ranges, in the Everything app's syntax. A value stands for an interval
//! (its granularity: `dm:2024` is the whole year, `size:10mb` is 10 MB up to 11 MB), and the
//! operators compare against that interval. Dates are UTC.

use crate::query::QueryError;

/// Half-open interval test `[lo, hi)`, optionally negated, or "the value is unknown".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cmp {
    lo: Option<i128>,
    hi: Option<i128>,
    negate: bool,
    unknown: bool,
}

impl Cmp {
    pub(crate) fn matches(&self, v: Option<i128>) -> bool {
        let Some(v) = v else {
            return self.unknown;
        };
        if self.unknown {
            return false;
        }
        let inside = self.lo.is_none_or(|l| v >= l) && self.hi.is_none_or(|h| v < h);
        inside != self.negate
    }

    const UNKNOWN: Self = Self {
        lo: None,
        hi: None,
        negate: false,
        unknown: true,
    };
}

fn bad<T>(what: &str, value: &str) -> Result<T, QueryError> {
    Err(QueryError(format!("`{value}` isn't a valid {what}")))
}

/// Applies the operator in front of `value` (or a `a..b` / `a-b` range) to intervals from `parse`.
fn compare(
    value: &str,
    dash_ranges: bool,
    parse: impl Fn(&str) -> Option<(i128, i128)>,
    what: &str,
) -> Result<Cmp, QueryError> {
    let cmp = |lo, hi, negate| Cmp {
        lo,
        hi,
        negate,
        unknown: false,
    };
    if value.eq_ignore_ascii_case("unknown") {
        return Ok(Cmp::UNKNOWN);
    }
    for op in [">=", "<=", "==", "!=", ">", "<", "=", "!"] {
        if let Some(rest) = value.strip_prefix(op) {
            let Some((a, b)) = parse(rest) else {
                return bad(what, value);
            };
            return Ok(match op {
                ">" => cmp(Some(b), None, false),
                ">=" => cmp(Some(a), None, false),
                "<" => cmp(None, Some(a), false),
                "<=" => cmp(None, Some(b), false),
                "!=" | "!" => cmp(Some(a), Some(b), true),
                _ => cmp(Some(a), Some(b), false),
            });
        }
    }
    let split = value
        .split_once("..")
        .or_else(|| dash_ranges.then(|| value.split_once('-')).flatten());
    if let Some((x, y)) = split
        && let (Some((a, _)), Some((_, b))) = (parse(x), parse(y))
    {
        return Ok(cmp(Some(a), Some(b), false));
    }
    match parse(value) {
        Some((a, b)) => Ok(cmp(Some(a), Some(b), false)),
        None => bad(what, value),
    }
}

/// `depth:`/`len:` numbers.
pub(crate) fn number(value: &str) -> Result<Cmp, QueryError> {
    compare(
        value,
        true,
        |s| s.trim().parse::<i128>().ok().map(|n| (n, n + 1)),
        "number",
    )
}

const KB: i128 = 1024;
const MB: i128 = KB * 1024;

/// `size:` values: bytes with optional `kb|mb|gb|tb` (1024-based) or a size constant.
pub(crate) fn size(value: &str) -> Result<Cmp, QueryError> {
    compare(value, true, size_interval, "size")
}

fn size_interval(s: &str) -> Option<(i128, i128)> {
    let s = s.trim().to_lowercase();
    let constant = match s.as_str() {
        "empty" => Some((0, 1)),
        "tiny" => Some((1, 10 * KB + 1)),
        "small" => Some((10 * KB + 1, 100 * KB + 1)),
        "medium" => Some((100 * KB + 1, MB + 1)),
        "large" => Some((MB + 1, 16 * MB + 1)),
        "huge" => Some((16 * MB + 1, 128 * MB + 1)),
        "gigantic" => Some((128 * MB + 1, i128::MAX)),
        _ => None,
    };
    if constant.is_some() {
        return constant;
    }
    let digits = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(digits);
    let unit = match unit.trim() {
        "" | "b" | "byte" | "bytes" => 1,
        "k" | "kb" | "kib" => KB,
        "m" | "mb" | "mib" => MB,
        "g" | "gb" | "gib" => MB * 1024,
        "t" | "tb" | "tib" => MB * MB,
        _ => return None,
    };
    let decimals = num.split_once('.').map_or(0, |(_, d)| d.len());
    let value: f64 = num.parse().ok()?;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "sizes stay far below 2^53"
    )]
    let start = (value * unit as f64).round() as i128;
    let gran = (unit / 10i128.checked_pow(u32::try_from(decimals).ok()?)?).max(1);
    Some((start, start + gran))
}

const SEC: i128 = 1_000_000_000;
const DAY: i128 = 86_400 * SEC;

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// (year, month, day) of days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let m = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn day_ns(days: i64) -> i128 {
    i128::from(days) * DAY
}

fn month_start(y: i64, m: i64) -> i128 {
    let y = y + (m - 1).div_euclid(12);
    let m = u32::try_from((m - 1).rem_euclid(12) + 1).unwrap_or(1);
    day_ns(days_from_civil(y, m, 1))
}

/// `dm:` values: dates, date constants, comparisons and `a..b` ranges.
pub(crate) fn date(value: &str, now_ns: i64) -> Result<Cmp, QueryError> {
    compare(
        value,
        false,
        |s| date_interval(s, i128::from(now_ns)),
        "date",
    )
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

fn date_interval(s: &str, now: i128) -> Option<(i128, i128)> {
    let s = s.trim().to_lowercase();
    let today = i64::try_from(now.div_euclid(DAY)).ok()?;
    let (y, m, _) = civil_from_days(today);
    let monday = today - (today + 3).rem_euclid(7);
    let day = |d: i64| (day_ns(d), day_ns(d + 1));
    match s.as_str() {
        "today" => return Some(day(today)),
        "yesterday" => return Some(day(today - 1)),
        "mtd" => return Some((month_start(y, i64::from(m)), now + 1)),
        "ytd" => return Some((month_start(y, 1), now + 1)),
        _ => {}
    }
    if let Some(i) = MONTHS.iter().position(|p| s.starts_with(p) && s.len() >= 3) {
        let m = i64::try_from(i).ok()? + 1;
        return Some((month_start(y, m), month_start(y, m + 1)));
    }
    if let Some(i) = WEEKDAYS
        .iter()
        .position(|p| s == *p || (s.starts_with(p) && s.ends_with("day")))
    {
        let back = (today - monday - i64::try_from(i).ok()?).rem_euclid(7);
        return Some(day(today - back));
    }
    if let Some(r) = relative(&s, now, today, y, i64::from(m), monday) {
        return Some(r);
    }
    absolute(&s)
}

/// `thisweek`, `lastmonth`, `past3days`, `next2weeks` …
fn relative(s: &str, now: i128, today: i64, y: i64, m: i64, monday: i64) -> Option<(i128, i128)> {
    let (dir, rest) = [
        ("this", 0),
        ("current", 0),
        ("last", -1),
        ("prev", -1),
        ("previous", -1),
        ("past", -2),
        ("coming", 1),
        ("next", 1),
    ]
    .iter()
    .filter_map(|(p, d)| s.strip_prefix(p).map(|r| (*d, r)))
    .max_by_key(|(_, r)| std::cmp::Reverse(r.len()))?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let n: i64 = if digits == 0 {
        1
    } else {
        rest[..digits].parse().ok()?
    };
    let unit = rest[digits..].trim_end_matches('s');
    // Calendar periods: this/last/next year, month, week (`n` periods back or ahead).
    let period = |k: i64| -> Option<(i128, i128)> {
        match unit {
            "year" => Some((month_start(y + k, 1), month_start(y + k + 1, 1))),
            "month" => Some((month_start(y, m + k), month_start(y, m + k + 1))),
            "week" => Some((day_ns(monday + 7 * k), day_ns(monday + 7 * k + 7))),
            _ => None,
        }
    };
    let span = match unit {
        "year" => 365 * DAY,
        "month" => 30 * DAY,
        "week" => 7 * DAY,
        "day" => DAY,
        "hour" => 3600 * SEC,
        "minute" | "min" => 60 * SEC,
        "second" | "sec" => SEC,
        _ => return None,
    };
    let n = i128::from(n);
    match dir {
        0 => period(0),
        // `lastweek` is the previous calendar week; `last3days` the 3 days up to now.
        -1 if digits == 0 => period(-1),
        -1 | -2 if unit == "day" => Some((day_ns(today) - (n - 1) * DAY, now + 1)),
        -1 | -2 => Some((now - n * span, now + 1)),
        _ if digits == 0 => period(1),
        _ => Some((now, now + n * span)),
    }
}

/// `2024`, `2024-07`, `2024-07-15T10:30`, `20240715`, `15/07/2024`, FILETIME …
fn absolute(s: &str) -> Option<(i128, i128)> {
    if s.chars().all(|c| c.is_ascii_digit()) {
        let n: i128 = s.parse().ok()?;
        return match s.len() {
            4 => {
                let y = i64::try_from(n).ok()?;
                Some((month_start(y, 1), month_start(y + 1, 1)))
            }
            6 => ymd(2000 + i64::try_from(n / 10_000).ok()?, &s[2..4], &s[4..6]),
            8 => ymd(s[..4].parse().ok()?, &s[4..6], &s[6..8]),
            // FILETIME: 100 ns ticks since 1601.
            _ if n > 99_999_999 => {
                let ns = (n - 116_444_736_000_000_000) * 100;
                Some((ns, ns + 100))
            }
            _ => None,
        };
    }
    let (date, time) = s.split_once('t').unwrap_or((s, ""));
    let parts: Vec<&str> = date.split(['-', '/', '.']).collect();
    let (start, end) = match parts.as_slice() {
        [y, mo] if y.len() == 4 => {
            let (y, mo) = (y.parse().ok()?, mo.parse::<i64>().ok()?);
            (month_start(y, mo), month_start(y, mo + 1))
        }
        [mo, y] if y.len() == 4 => {
            let (y, mo) = (y.parse().ok()?, mo.parse::<i64>().ok()?);
            (month_start(y, mo), month_start(y, mo + 1))
        }
        [y, mo, d] if y.len() == 4 => ymd(y.parse().ok()?, mo, d)?,
        // Day first, as most locales outside the US write it.
        [d, mo, y] if y.len() == 4 => ymd(y.parse().ok()?, mo, d)?,
        _ => return None,
    };
    if time.is_empty() {
        return Some((start, end));
    }
    let t: Vec<i128> = time
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let (offset, gran) = match t.as_slice() {
        [h] => (h * 3600, 3600),
        [h, mi] => (h * 3600 + mi * 60, 60),
        [h, mi, sec] => (h * 3600 + mi * 60 + sec, 1),
        _ => return None,
    };
    let at = start + offset * SEC;
    Some((at, at + gran * SEC))
}

fn ymd(y: i64, m: &str, d: &str) -> Option<(i128, i128)> {
    let (m, d): (u32, u32) = (m.parse().ok()?, d.parse().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    Some((day_ns(days), day_ns(days + 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2024-07-17 12:00 UTC, a Wednesday.
    const NOW: i64 = 1_721_217_600_000_000_000;

    fn ns(y: i64, m: u32, d: u32) -> i128 {
        day_ns(days_from_civil(y, m, d))
    }

    #[test]
    fn civil_round_trip() {
        for z in [-1_000_000, -1, 0, 19_921, 2_000_000] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
    }

    #[test]
    fn sizes() -> Result<(), QueryError> {
        assert!(size(">1gb")?.matches(Some(2 * 1024 * MB)));
        assert!(!size(">1gb")?.matches(Some(MB)));
        assert!(size("10mb..50mb")?.matches(Some(20 * MB)));
        assert!(size("10mb-50mb")?.matches(Some(50 * MB + 5)));
        assert!(size("<1mb")?.matches(Some(5)));
        assert!(size("empty")?.matches(Some(0)));
        assert!(size("unknown")?.matches(None));
        assert!(!size("tiny")?.matches(None));
        assert!(size("1.5kb")?.matches(Some(1536)));
        assert!(size("!empty")?.matches(Some(3)));
        assert!(size("abc").is_err());
        Ok(())
    }

    #[test]
    fn dates() -> Result<(), QueryError> {
        let d = |v: &str| date(v, NOW);
        assert!(d("today")?.matches(Some(ns(2024, 7, 17) + 5)));
        assert!(!d("today")?.matches(Some(ns(2024, 7, 16))));
        assert!(d("yesterday")?.matches(Some(ns(2024, 7, 16))));
        assert!(d(">2022")?.matches(Some(ns(2023, 1, 1))));
        assert!(!d(">2022")?.matches(Some(ns(2022, 12, 31))));
        assert!(d("2021-07..2022-06")?.matches(Some(ns(2022, 6, 30))));
        assert!(!d("2021-07..2022-06")?.matches(Some(ns(2022, 7, 1))));
        assert!(d("<2020")?.matches(Some(ns(2019, 12, 31))));
        assert!(d("thisweek")?.matches(Some(ns(2024, 7, 15))));
        assert!(!d("thisweek")?.matches(Some(ns(2024, 7, 14))));
        assert!(d("lastmonth")?.matches(Some(ns(2024, 6, 3))));
        assert!(d("past3days")?.matches(Some(ns(2024, 7, 15))));
        assert!(!d("past3days")?.matches(Some(ns(2024, 7, 14))));
        assert!(d("july")?.matches(Some(ns(2024, 7, 1))));
        assert!(d("monday")?.matches(Some(ns(2024, 7, 15))));
        assert!(d("15/07/2024")?.matches(Some(ns(2024, 7, 15))));
        assert!(d("20240715")?.matches(Some(ns(2024, 7, 15))));
        assert!(d("2024-07-17t12")?.matches(Some(i128::from(NOW))));
        assert!(d("ytd")?.matches(Some(ns(2024, 2, 1))));
        assert!(d("someday").is_err());
        Ok(())
    }
}
