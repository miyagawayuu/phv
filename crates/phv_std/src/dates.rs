//! Dates without a date crate: the proleptic Gregorian calendar, the text
//! forms PHV parses and writes, and instants in time zones. The IANA database
//! and the system's zone come from `jiff` (bundled, so every platform has the
//! same zones); the rest is here so that what PHV accepts and writes is decided
//! in one place.
//!
//! The parsers accept what PHV accepted before (chrono's `parse_from_str` with
//! the formats named at each one): a number may be preceded by white space and
//! has 1 or 2 digits (4 for a year, or any number after a sign), a space in a
//! format matches any white space or none, seconds may be 60 (a leap second,
//! counted as the second before it), and the year is within ±262,143.

use jiff::tz::{AmbiguousOffset, TimeZone};
use std::fmt::Write;

/// The first and last years of a date (chrono's range, kept as it was).
pub const MIN_YEAR: i32 = (i32::MIN >> 13) + 1;
pub const MAX_YEAR: i32 = (i32::MAX >> 13) - 1;

pub fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Whether `y-m-d` is a date (and within the years above).
pub fn valid_date(y: i64, m: u32, d: u32) -> bool {
    (MIN_YEAR as i64..=MAX_YEAR as i64).contains(&y) && (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m)
}

/// Days from 1970-01-01 to `y-m-d`.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date `days` after 1970-01-01.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A date and a time of day, in no zone. `nano` is 1,000,000,000 or more in a
/// leap second (which `second` then shows as 59).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Civil {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub nano: u32,
}

impl Civil {
    /// `y-m-d 00:00:00`, if it is a date.
    pub fn date(y: i64, m: u32, d: u32) -> Option<Civil> {
        Civil::new(y, m, d, 0, 0, 0)
    }

    /// The date and time, if both are valid (seconds below 60).
    pub fn new(y: i64, m: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<Civil> {
        (valid_date(y, m, d) && h < 24 && mi < 60 && s < 60).then_some(Civil {
            year: y as i32,
            month: m,
            day: d,
            hour: h,
            minute: mi,
            second: s,
            nano: 0,
        })
    }

    /// The date and time `secs` seconds (and `nano` nanoseconds) after
    /// 1970-01-01 00:00:00, if its year is in range.
    pub fn from_secs(secs: i64, nano: u32) -> Option<Civil> {
        let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
        let tod = secs.rem_euclid(86_400) as u32;
        (MIN_YEAR as i64..=MAX_YEAR as i64).contains(&y).then_some(Civil {
            year: y as i32,
            month: m,
            day: d,
            hour: tod / 3600,
            minute: tod / 60 % 60,
            second: tod % 60,
            nano,
        })
    }

    pub fn days(&self) -> i64 {
        days_from_civil(self.year as i64, self.month, self.day)
    }

    /// Seconds after 1970-01-01 00:00:00 (a leap second counts as the one before).
    pub fn secs(&self) -> i64 {
        self.days() * 86_400 + (self.hour * 3600 + self.minute * 60 + self.second) as i64
    }

    /// The same time `n` days later.
    pub fn add_days(&self, n: i64) -> Option<Civil> {
        let (y, m, d) = civil_from_days(self.days() + n);
        valid_date(y, m, d).then_some(Civil { year: y as i32, month: m, day: d, ..*self })
    }

    /// 0 is Monday.
    pub fn weekday_from_monday(&self) -> u32 {
        (self.days() + 3).rem_euclid(7) as u32
    }

    /// 0 is Sunday.
    pub fn weekday_from_sunday(&self) -> u32 {
        (self.days() + 4).rem_euclid(7) as u32
    }

    /// Days since January 1st (0 on January 1st).
    pub fn ordinal0(&self) -> u32 {
        (self.days() - days_from_civil(self.year as i64, 1, 1)) as u32
    }

    /// The ISO 8601 week (1 to 53).
    pub fn iso_week(&self) -> u32 {
        let thursday = self.days() - self.weekday_from_monday() as i64 + 3;
        let (y, _, _) = civil_from_days(thursday);
        ((thursday - days_from_civil(y, 1, 1)) / 7 + 1) as u32
    }

    /// `%S`: 60 in a leap second.
    fn shown_second(&self) -> u32 {
        self.second + self.nano / 1_000_000_000
    }
}

/// `%Y`: four digits, with a sign outside 0 to 9999.
pub fn write_year(out: &mut String, y: i32) {
    if (0..=9999).contains(&y) {
        let _ = write!(out, "{y:04}");
    } else {
        let _ = write!(out, "{y:+05}");
    }
}

/// `%.f`: nothing for a whole second, else 3, 6 or 9 digits after a dot.
pub fn write_fraction(out: &mut String, nano: u32) {
    let n = nano % 1_000_000_000;
    let _ = if n == 0 {
        Ok(())
    } else if n.is_multiple_of(1_000_000) {
        write!(out, ".{:03}", n / 1_000_000)
    } else if n.is_multiple_of(1000) {
        write!(out, ".{:06}", n / 1000)
    } else {
        write!(out, ".{n:09}")
    };
}

/// `%Y-%m-%d`.
pub fn date_text(c: &Civil) -> String {
    let mut out = String::new();
    write_year(&mut out, c.year);
    let _ = write!(out, "-{:02}-{:02}", c.month, c.day);
    out
}

/// `%H:%M:%S%.f`.
pub fn time_text(c: &Civil) -> String {
    let mut out = format!("{:02}:{:02}:{:02}", c.hour, c.minute, c.shown_second());
    write_fraction(&mut out, c.nano);
    out
}

/// `%Y-%m-%d %H:%M:%S%.f`.
pub fn datetime_text(c: &Civil) -> String {
    format!("{} {}", date_text(c), time_text(c))
}

/// `2026-12-04T10:00:00Z`, or with milliseconds `2026-12-04T10:00:00.123Z`.
pub fn rfc3339_utc(ts: i64, nano: u32, millis: bool) -> String {
    let c = Civil::from_secs(ts, nano).unwrap_or(Civil::from_secs(0, 0).expect("the epoch"));
    let mut out = String::new();
    write_year(&mut out, c.year);
    let _ = write!(out, "-{:02}-{:02}T{:02}:{:02}:{:02}", c.month, c.day, c.hour, c.minute, c.second);
    if millis {
        let _ = write!(out, ".{:03}", nano / 1_000_000);
    }
    out.push('Z');
    out
}

/// `Fri, 4 Dec 2026 10:00:00 +0000` (RFC 2822, in UTC).
pub fn rfc2822_utc(ts: i64) -> String {
    let c = Civil::from_secs(ts, 0).unwrap_or(Civil::from_secs(0, 0).expect("the epoch"));
    format!(
        "{}, {} {} {:04} {:02}:{:02}:{:02} +0000",
        &DAYS[c.weekday_from_monday() as usize][..3],
        c.day,
        &MONTHS[c.month as usize - 1][..3],
        c.year,
        c.hour,
        c.minute,
        c.second
    )
}

/// The current time: seconds since 1970 and the nanoseconds of the second.
pub fn now() -> (i64, u32) {
    let t = jiff::Timestamp::now();
    (t.as_second(), t.subsec_nanosecond() as u32)
}

// ----- zones -------------------------------------------------------------------

/// A time zone: UTC, the system's, or one of the IANA database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Zone {
    Utc,
    Local,
    Named(TimeZone),
}

impl Zone {
    /// An IANA name exactly as the database spells it (`Asia/Tokyo`, `UTC`).
    pub fn named(name: &str) -> Option<Zone> {
        let tz = TimeZone::get(name).ok()?;
        (tz.iana_name() == Some(name)).then_some(Zone::Named(tz))
    }

    fn tz(&self) -> TimeZone {
        match self {
            Zone::Utc => TimeZone::UTC,
            Zone::Local => TimeZone::system(),
            Zone::Named(tz) => tz.clone(),
        }
    }

    /// The offset from UTC, in seconds, at the instant `ts`. Outside the years
    /// the database covers (±9999), the offset at its nearest end.
    pub fn offset_at(&self, ts: i64) -> i32 {
        match self {
            Zone::Utc => 0,
            Zone::Local => TimeZone::system().to_offset(timestamp(ts)).seconds(),
            Zone::Named(tz) => tz.to_offset(timestamp(ts)).seconds(),
        }
    }

    /// What `T` of `date()` shows: `UTC`; the offset (`+09:00`) for the
    /// system's zone; the abbreviation (`JST`, `+04`) for a named zone.
    fn label(&self, ts: i64, offset: i32) -> String {
        match self {
            Zone::Utc => "UTC".to_string(),
            Zone::Local => fixed_offset_text(offset),
            Zone::Named(tz) => tz.to_offset_info(timestamp(ts)).abbreviation().to_string(),
        }
    }

    /// The instants a local date and time stands for.
    pub fn resolve(&self, c: &Civil) -> Mapped {
        let local = c.secs();
        if let Zone::Utc = self {
            return Mapped::Single(local);
        }
        let tz = self.tz();
        let dt = (-9999..=9999).contains(&c.year).then(|| {
            jiff::civil::DateTime::new(
                c.year as i16,
                c.month as i8,
                c.day as i8,
                c.hour as i8,
                c.minute as i8,
                c.second as i8,
                0,
            )
        });
        match dt {
            Some(Ok(dt)) => match tz.to_ambiguous_timestamp(dt).offset() {
                AmbiguousOffset::Unambiguous { offset } => Mapped::Single(local - offset.seconds() as i64),
                AmbiguousOffset::Gap { .. } => Mapped::None,
                AmbiguousOffset::Fold { before, after } => {
                    Mapped::Ambiguous(local - before.seconds() as i64, local - after.seconds() as i64)
                }
            },
            _ => Mapped::Single(local - tz.to_offset(timestamp(local)).seconds() as i64),
        }
    }
}

/// `+09:00`, or `+05:30:15` with seconds.
fn fixed_offset_text(offset: i32) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let o = offset.unsigned_abs();
    let (h, m, s) = (o / 3600, o / 60 % 60, o % 60);
    if s == 0 {
        format!("{sign}{h:02}:{m:02}")
    } else {
        format!("{sign}{h:02}:{m:02}:{s:02}")
    }
}

fn timestamp(secs: i64) -> jiff::Timestamp {
    let lo = jiff::Timestamp::MIN.as_second();
    let hi = jiff::Timestamp::MAX.as_second();
    jiff::Timestamp::from_second(secs.clamp(lo, hi)).expect("clamped to the range")
}

/// The instants of a local time: one, two (clocks turned back), or none
/// (clocks turned forward).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapped {
    Single(i64),
    Ambiguous(i64, i64),
    None,
}

impl Mapped {
    pub fn earliest(self) -> Option<i64> {
        match self {
            Mapped::Single(t) => Some(t),
            Mapped::Ambiguous(a, b) => Some(a.min(b)),
            Mapped::None => None,
        }
    }
}

/// An instant as seen in a zone.
#[derive(Clone, Debug)]
pub struct Moment {
    /// Seconds since 1970-01-01 00:00:00 UTC.
    pub ts: i64,
    pub nano: u32,
    /// The zone's offset from UTC at that instant, in seconds.
    pub offset: i32,
    /// The local date and time.
    pub civil: Civil,
    label: String,
}

impl Moment {
    /// The instant `ts` in `zone`, if its date is within the years above.
    pub fn at(ts: i64, nano: u32, zone: &Zone) -> Option<Moment> {
        Civil::from_secs(ts, 0)?;
        let offset = zone.offset_at(ts);
        let civil = Civil::from_secs(ts + offset as i64, nano)?;
        Some(Moment { ts, nano, offset, civil, label: zone.label(ts, offset) })
    }

    pub fn now(zone: &Zone) -> Moment {
        let (ts, nano) = now();
        Moment::at(ts, nano, zone).expect("the current time is in range")
    }
}

const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// PHP `date()` formatting.
pub fn format_date(fmt: &str, t: &Moment) -> String {
    let c = &t.civil;
    let mut out = String::new();
    let mut chars = fmt.chars();
    let wd = c.weekday_from_monday() as usize;
    let offset_secs = t.offset;
    let offset = |colon: bool| {
        let sign = if offset_secs < 0 { '-' } else { '+' };
        let m = offset_secs.abs() / 60;
        if colon {
            format!("{sign}{:02}:{:02}", m / 60, m % 60)
        } else {
            format!("{sign}{:02}{:02}", m / 60, m % 60)
        }
    };
    let year = c.year as i64;
    let hour = c.hour;
    while let Some(ch) = chars.next() {
        let _ = match ch {
            'd' => write!(out, "{:02}", c.day),
            'D' => write!(out, "{}", &DAYS[wd][..3]),
            'j' => write!(out, "{}", c.day),
            'S' => write!(
                out,
                "{}",
                match (c.day % 10, c.day % 100) {
                    (_, 11..=13) => "th",
                    (1, _) => "st",
                    (2, _) => "nd",
                    (3, _) => "rd",
                    _ => "th",
                }
            ),
            'l' => write!(out, "{}", DAYS[wd]),
            'N' => write!(out, "{}", wd + 1),
            'w' => write!(out, "{}", c.weekday_from_sunday()),
            'z' => write!(out, "{}", c.ordinal0()),
            'W' => write!(out, "{:02}", c.iso_week()),
            'F' => write!(out, "{}", MONTHS[c.month as usize - 1]),
            'M' => write!(out, "{}", &MONTHS[c.month as usize - 1][..3]),
            'm' => write!(out, "{:02}", c.month),
            'n' => write!(out, "{}", c.month),
            't' => write!(out, "{}", days_in_month(year, c.month)),
            'L' => write!(out, "{}", is_leap(year) as u8),
            'Y' => write!(out, "{}", c.year),
            'y' => write!(out, "{:02}", c.year % 100),
            'a' => write!(out, "{}", if hour < 12 { "am" } else { "pm" }),
            'A' => write!(out, "{}", if hour < 12 { "AM" } else { "PM" }),
            'g' => write!(out, "{}", (hour + 11) % 12 + 1),
            'G' => write!(out, "{hour}"),
            'h' => write!(out, "{:02}", (hour + 11) % 12 + 1),
            'H' => write!(out, "{hour:02}"),
            'i' => write!(out, "{:02}", c.minute),
            's' => write!(out, "{:02}", c.second),
            'v' => write!(out, "{:03}", c.nano / 1_000_000),
            'u' => write!(out, "{:06}", c.nano / 1000),
            'P' => write!(out, "{}", offset(true)),
            'O' => write!(out, "{}", offset(false)),
            'Z' => write!(out, "{offset_secs}"),
            // The zone's abbreviation (JST, CET) for a named zone; the offset otherwise.
            'T' => write!(out, "{}", t.label),
            'U' => write!(out, "{}", t.ts),
            'c' => {
                write_year(&mut out, c.year);
                write!(
                    out,
                    "-{:02}-{:02}T{:02}:{:02}:{:02}{}",
                    c.month,
                    c.day,
                    hour,
                    c.minute,
                    c.shown_second(),
                    offset(true)
                )
            }
            'r' => {
                let _ = write!(out, "{}, {:02} {} ", &DAYS[wd][..3], c.day, &MONTHS[c.month as usize - 1][..3]);
                write_year(&mut out, c.year);
                write!(out, " {hour:02}:{:02}:{:02} {}", c.minute, c.shown_second(), offset(false))
            }
            '\\' => match chars.next() {
                Some(n) => write!(out, "{n}"),
                None => Ok(()),
            },
            other => write!(out, "{other}"),
        };
    }
    out
}

// ----- parsing -------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Item {
    Lit(char),
    /// Any white space, or none.
    Space,
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    /// `%.f`: a dot and digits, or nothing.
    Fraction,
    /// `%:z`, or with `permissive` `%#z` (also `Z`, and an offset of hours alone).
    Offset {
        permissive: bool,
    },
}

#[derive(Default)]
struct Parsed {
    year: Option<i64>,
    month: Option<u32>,
    day: Option<u32>,
    hour: Option<u32>,
    minute: Option<u32>,
    second: Option<u32>,
    nano: Option<u32>,
    offset: Option<i32>,
}

/// Up to `max` ASCII digits, at least one.
fn number(s: &str, max: usize) -> Option<(&str, i64)> {
    let digits = s.bytes().take(max).take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let mut n = 0i64;
    for b in s[..digits].bytes() {
        n = n.checked_mul(10)?.checked_add((b - b'0') as i64)?;
    }
    Some((&s[digits..], n))
}

/// Digits after a dot: the first nine are the nanoseconds, the rest are skipped.
fn nanoseconds(s: &str) -> Option<(&str, u32)> {
    let (rest, v) = number(s, 9)?;
    const SCALE: [u32; 10] = [0, 100_000_000, 10_000_000, 1_000_000, 100_000, 10_000, 1_000, 100, 10, 1];
    let v = (v as u32).checked_mul(SCALE[s.len() - rest.len()])?;
    Some((rest.trim_start_matches(|c: char| c.is_ascii_digit()), v))
}

/// `+09:00`, `-0500`, `−03` (a minus sign), `Z`: the offset in seconds.
fn colon_or_space(s: &str) -> Option<&str> {
    Some(s.trim_start_matches(|c: char| c == ':' || c.is_whitespace()))
}

fn one_colon(s: &str) -> Option<&str> {
    s.strip_prefix(':')
}

fn offset(mut s: &str, colon: fn(&str) -> Option<&str>, zulu: bool, hours_alone: bool) -> Option<(&str, i32)> {
    if zulu && matches!(s.as_bytes().first(), Some(b'Z' | b'z')) {
        return Some((&s[1..], 0));
    }
    let negative = match s.chars().next()? {
        '+' => false,
        '-' => true,
        '−' => true,
        _ => return None,
    };
    s = &s[s.chars().next()?.len_utf8()..];
    let b = s.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_digit() || !b[1].is_ascii_digit() {
        return None;
    }
    let hours = ((b[0] - b'0') * 10 + (b[1] - b'0')) as i32;
    s = colon(&s[2..])?;
    let b = s.as_bytes();
    let minutes = if b.len() >= 2 {
        match (b[0], b[1]) {
            (m1 @ b'0'..=b'5', m2 @ b'0'..=b'9') => ((m1 - b'0') * 10 + (m2 - b'0')) as i32,
            _ => return None,
        }
    } else if hours_alone {
        0
    } else {
        return None;
    };
    s = match s.len() {
        len if len >= 2 => &s[2..],
        0 => s,
        _ => return None,
    };
    let secs = hours * 3600 + minutes * 60;
    Some((s, if negative { -secs } else { secs }))
}

fn parse_items(mut s: &str, items: &[Item]) -> Option<Parsed> {
    let mut p = Parsed::default();
    for item in items {
        match *item {
            Item::Lit(c) => s = s.strip_prefix(c)?,
            Item::Space => s = s.trim_start(),
            Item::Fraction => {
                if let Some(rest) = s.strip_prefix('.') {
                    let (rest, n) = nanoseconds(rest)?;
                    p.nano = Some(n);
                    s = rest;
                }
            }
            Item::Offset { permissive } => {
                let (rest, o) = offset(s.trim_start(), colon_or_space, permissive, permissive)?;
                p.offset = Some(o);
                s = rest;
            }
            field => {
                s = s.trim_start();
                let (rest, v) = match field {
                    Item::Year => {
                        if let Some(r) = s.strip_prefix('-') {
                            let (r, v) = number(r, usize::MAX)?;
                            (r, -v)
                        } else if let Some(r) = s.strip_prefix('+') {
                            number(r, usize::MAX)?
                        } else {
                            number(s, 4)?
                        }
                    }
                    _ => number(s, 2)?,
                };
                s = rest;
                match field {
                    Item::Year => p.year = Some(i32::try_from(v).ok()? as i64),
                    Item::Month if (1..=12).contains(&v) => p.month = Some(v as u32),
                    Item::Day if (1..=31).contains(&v) => p.day = Some(v as u32),
                    Item::Hour if (0..=23).contains(&v) => p.hour = Some(v as u32),
                    Item::Minute if (0..=59).contains(&v) => p.minute = Some(v as u32),
                    Item::Second if (0..=60).contains(&v) => p.second = Some(v as u32),
                    _ => return None,
                }
            }
        }
    }
    s.is_empty().then_some(p)
}

impl Parsed {
    fn date(&self) -> Option<(i64, u32, u32)> {
        let (y, m, d) = (self.year?, self.month?, self.day?);
        valid_date(y, m, d).then_some((y, m, d))
    }

    /// Hour, minute, second and nanoseconds (1e9 more in a leap second).
    fn time(&self) -> Option<(u32, u32, u32, u32)> {
        let (h, mi) = (self.hour?, self.minute?);
        let (s, leap) = match self.second.unwrap_or(0) {
            60 => (59, 1_000_000_000),
            s => (s, 0),
        };
        Some((h, mi, s, leap + self.nano.unwrap_or(0)))
    }

    fn civil(&self) -> Option<Civil> {
        let (year, month, day) = self.date()?;
        let (hour, minute, second, nano) = self.time()?;
        Some(Civil { year: year as i32, month, day, hour, minute, second, nano })
    }
}

/// Builds the items of a format of `%Y %m %d %H %M %S %.f %:z %#z`, spaces and literals.
fn items(fmt: &str) -> Vec<Item> {
    let mut out = Vec::new();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '%' => match chars.next() {
                Some('Y') => Item::Year,
                Some('m') => Item::Month,
                Some('d') => Item::Day,
                Some('H') => Item::Hour,
                Some('M') => Item::Minute,
                Some('S') => Item::Second,
                Some('.') => {
                    chars.next();
                    Item::Fraction
                }
                Some(':') => {
                    chars.next();
                    Item::Offset { permissive: false }
                }
                Some('#') => {
                    chars.next();
                    Item::Offset { permissive: true }
                }
                other => unreachable!("format letter {other:?}"),
            },
            c if c.is_whitespace() => Item::Space,
            c => Item::Lit(c),
        });
    }
    out
}

/// A date in the format (`%Y-%m-%d`).
pub fn parse_date(text: &str, fmt: &str) -> Option<Civil> {
    let (year, month, day) = parse_items(text, &items(fmt))?.date()?;
    Some(Civil { year: year as i32, month, day, hour: 0, minute: 0, second: 0, nano: 0 })
}

/// A time of day in the format (`%H:%M:%S%.f`); the date part is 1970-01-01.
pub fn parse_time(text: &str, fmt: &str) -> Option<Civil> {
    let (hour, minute, second, nano) = parse_items(text, &items(fmt))?.time()?;
    Some(Civil { year: 1970, month: 1, day: 1, hour, minute, second, nano })
}

/// A date and time in the format (`%Y-%m-%d %H:%M:%S`).
pub fn parse_datetime(text: &str, fmt: &str) -> Option<Civil> {
    parse_items(text, &items(fmt))?.civil()
}

/// A date and time with an offset in the format (`%Y-%m-%d %H:%M:%S%.f%:z`):
/// the time in UTC.
pub fn parse_datetime_offset(text: &str, fmt: &str) -> Option<Civil> {
    let p = parse_items(text, &items(fmt))?;
    to_utc(p.civil()?, p.offset?)
}

/// The local time `c` at `offset` (less than a day) in UTC, if in range.
fn to_utc(c: Civil, offset: i32) -> Option<Civil> {
    if offset.unsigned_abs() >= 86_400 {
        return None;
    }
    let utc = Civil::from_secs(c.secs() - offset as i64, c.nano)?;
    Some(utc)
}

/// RFC 3339 (`2026-11-05T10:00:00+09:00`, `...Z`, a space or `t` for `T`):
/// the time in UTC.
pub fn parse_rfc3339(s: &str) -> Option<Civil> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let digit = |i: usize| b[i].is_ascii_digit().then(|| (b[i] - b'0') as u32);
    let two = |i: usize| Some(digit(i)? * 10 + digit(i + 1)?);
    let year = (digit(0)? * 1000 + digit(1)? * 100 + digit(2)? * 10 + digit(3)?) as i64;
    if b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b't' | b'T' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (month, day) = (two(5)?, two(8)?);
    let (hour, minute, sec) = (two(11)?, two(14)?, two(17)?);
    if !valid_date(year, month, day) {
        return None;
    }
    let (sec, leap) = if sec == 60 { (59, 1_000_000_000) } else { (sec, 0) };
    let (rest, nano) = if b.get(19) == Some(&b'.') {
        let (rest, n) = nanoseconds(&s[20..])?;
        (rest, leap + n)
    } else {
        (&s[19..], leap)
    };
    if hour >= 24 || minute >= 60 || sec >= 60 {
        return None;
    }
    let (rest, off) = offset(rest, one_colon, true, false)?;
    if !rest.is_empty() {
        return None;
    }
    let c = Civil { year: year as i32, month, day, hour, minute, second: sec, nano };
    to_utc(c, off)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar() {
        for days in [-1_000_000, -719_468, -1, 0, 1, 59, 10_956, 20_000, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert!(valid_date(y, m, d), "{days}");
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        let c = Civil::date(2026, 1, 1).unwrap();
        assert_eq!((c.weekday_from_monday(), c.iso_week()), (3, 1));
        assert_eq!(Civil::date(2027, 1, 1).unwrap().iso_week(), 53);
        assert!(!valid_date(2026, 2, 29) && valid_date(2024, 2, 29) && !valid_date(1900, 2, 29));
        assert!(valid_date(MAX_YEAR as i64, 12, 31) && !valid_date(MAX_YEAR as i64 + 1, 1, 1));
    }

    #[test]
    fn formats_dates_like_php() {
        let t = Moment::at(1_772_892_309, 0, &Zone::Utc).unwrap();
        assert_eq!(format_date("Y-m-d H:i:s", &t), "2026-03-07 14:05:09");
        assert_eq!(format_date("D, j M y g:ia", &t), "Sat, 7 Mar 26 2:05pm");
        assert_eq!(format_date("l jS \\o\\f F", &t), "Saturday 7th of March");
        assert_eq!(format_date("N t L P U T", &t), "6 31 0 +00:00 1772892309 UTC");
        assert_eq!(format_date("c|r", &t), "2026-03-07T14:05:09+00:00|Sat, 07 Mar 2026 14:05:09 +0000");
        let tokyo = Moment::at(1_772_892_309, 0, &Zone::named("Asia/Tokyo").unwrap()).unwrap();
        assert_eq!(format_date("H T O", &tokyo), "23 JST +0900");
        assert_eq!(rfc2822_utc(1_772_892_309), "Sat, 7 Mar 2026 14:05:09 +0000");
        assert_eq!(rfc3339_utc(1_772_892_309, 123_456_789, true), "2026-03-07T14:05:09.123Z");
    }

    #[test]
    fn parses_like_before() {
        let utc = |c: Option<Civil>| c.map(|c| c.secs());
        assert_eq!(utc(parse_rfc3339("2026-01-01T00:00:00Z")), Some(1_767_225_600));
        assert_eq!(utc(parse_rfc3339("2026-01-01 09:00:00.5+09:00")), Some(1_767_225_600));
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00"), None);
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00+0900"), None);
        assert_eq!(utc(parse_datetime(" 2026- 1-1 0:00", "%Y-%m-%d %H:%M")), Some(1_767_225_600));
        assert_eq!(utc(parse_datetime("2026-01-0100:00", "%Y-%m-%d %H:%M")), Some(1_767_225_600));
        assert_eq!(parse_datetime("2026-01-01 00:00 ", "%Y-%m-%d %H:%M"), None);
        assert_eq!(parse_date("2026-02-29", "%Y-%m-%d"), None);
        assert_eq!(parse_date("+12026-02-28", "%Y-%m-%d").map(|c| c.year), Some(12026));
        let t = parse_time("23:59:60.25", "%H:%M:%S%.f").unwrap();
        assert_eq!((t.second, t.nano, time_text(&t)), (59, 1_250_000_000, "23:59:60.250".to_string()));
        assert_eq!(
            utc(parse_datetime_offset("2026-01-01 09:00:00+09", "%Y-%m-%d %H:%M:%S%.f%#z")),
            Some(1_767_225_600)
        );
        assert_eq!(parse_datetime_offset("2026-01-01 09:00:00+09", "%Y-%m-%d %H:%M:%S%.f%:z"), None);
    }
}
