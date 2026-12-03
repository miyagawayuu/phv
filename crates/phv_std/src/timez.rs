//! Dates in time zones (`std.time`), with the IANA database bundled by `jiff`:
//! the fields of an instant in a zone, the instant of a local date and time,
//! formatting with `date()`'s letters, and parsing ISO 8601 text.

use super::{int, s};
use crate::dates::{self, Civil, Mapped, Moment, Zone};
use phv_vm::{BuiltinFn, Value, Vm, VmError};

pub(crate) fn zone(vm: &mut Vm, name: &str) -> Result<Zone, VmError> {
    Zone::named(name).ok_or_else(|| {
        vm.throw("ValueError", format!("unknown time zone `{name}` (use a name like \"Asia/Tokyo\" or \"UTC\")"))
    })
}

pub(crate) fn instant(vm: &mut Vm, ts: i64, tz: &Zone) -> Result<Moment, VmError> {
    Moment::at(ts, 0, tz).ok_or_else(|| vm.throw("ValueError", "the time is out of range"))
}

/// The instant a local date and time stands for in `tz`. A time that occurs
/// twice (clocks turned back) is the earlier one; a time that does not occur
/// (clocks turned forward) is moved past the gap.
fn local(tz: &Zone, c: Civil) -> Option<i64> {
    match tz.resolve(&c) {
        Mapped::None => tz.resolve(&Civil::from_secs(c.secs() + 3600, c.nano)?).earliest(),
        found => found.earliest(),
    }
}

/// `2026-11-05`, `2026-11-05 10:00`, `2026-11-05T10:00:30`, and RFC 3339 with
/// an offset or `Z` (which then decides the instant, not `tz`).
pub fn parse(text: &str, tz: &Zone) -> Option<i64> {
    let t = text.trim();
    if let Some(utc) = dates::parse_rfc3339(t) {
        return Some(utc.secs());
    }
    for f in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"] {
        if let Some(c) = dates::parse_datetime(t, f) {
            return local(tz, c);
        }
    }
    local(tz, dates::parse_date(t, "%Y-%m-%d")?)
}

pub fn lookup(name: &str) -> Option<BuiltinFn> {
    let f: BuiltinFn = match name {
        "__tz_check" => |vm, a| {
            zone(vm, s(&a[0]))?;
            Ok(Value::Null)
        },
        // [year, month, day, hour, minute, second, weekday (1 = Monday), UTC offset in seconds]
        "__tz_fields" => |vm, a| {
            let tz = zone(vm, s(&a[1]))?;
            let t = instant(vm, int(&a[0]), &tz)?;
            let c = t.civil;
            let fields = [
                c.year as i64,
                c.month as i64,
                c.day as i64,
                c.hour as i64,
                c.minute as i64,
                c.second as i64,
                c.weekday_from_monday() as i64 + 1,
                t.offset as i64,
            ];
            Ok(Value::list(fields.into_iter().map(Value::Int).collect()))
        },
        "__tz_make" => |vm, a| {
            let tz = zone(vm, s(&a[6]))?;
            let n: Vec<i64> = a[..6].iter().map(int).collect();
            let part = |i: usize| u32::try_from(n[i]).ok();
            let naive = i32::try_from(n[0])
                .ok()
                .and_then(|y| Civil::new(y as i64, part(1)?, part(2)?, part(3)?, part(4)?, part(5)?));
            let Some(naive) = naive else {
                return Err(vm.throw(
                    "ValueError",
                    format!(
                        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} is not a valid date and time",
                        n[0], n[1], n[2], n[3], n[4], n[5]
                    ),
                ));
            };
            match local(&tz, naive) {
                Some(ts) => Ok(Value::Int(ts)),
                None => Err(vm.throw("ValueError", "the date is out of range")),
            }
        },
        "__tz_format" => |vm, a| {
            let tz = zone(vm, s(&a[1]))?;
            let t = instant(vm, int(&a[0]), &tz)?;
            super::sys::reserve_date(vm, s(&a[2]))?;
            Ok(Value::str(dates::format_date(s(&a[2]), &t)))
        },
        "__tz_parse" => |vm, a| {
            let tz = zone(vm, s(&a[1]))?;
            Ok(parse(s(&a[0]), &tz).map_or(Value::Null, Value::Int))
        },
        _ => return None,
    };
    Some(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_and_daylight_saving() {
        let tokyo = Zone::named("Asia/Tokyo").unwrap();
        let ny = Zone::named("America/New_York").unwrap();
        assert_eq!(parse("2026-01-01 09:00", &tokyo), Some(1_767_225_600));
        assert_eq!(parse("2026-01-01T00:00:00Z", &ny), Some(1_767_225_600), "an offset in the text wins");
        // 2026-03-08 02:30 does not exist in New York: moved past the gap (03:30 EDT).
        let gap = parse("2026-03-08 02:30", &ny).unwrap();
        assert_eq!(Moment::at(gap, 0, &ny).unwrap().civil.hour, 3);
        // 2026-11-01 01:30 happens twice: the earlier one (EDT).
        let twice = parse("2026-11-01 01:30", &ny).unwrap();
        assert_eq!(Moment::at(twice, 0, &ny).unwrap().offset, -4 * 3600);
        assert_eq!(parse("tomorrow", &ny), None);
        assert!(Zone::named("asia/tokyo").is_none() && Zone::named("Mars/Base").is_none());
    }
}
