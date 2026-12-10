//! Periodic schedule series calculation (spec 4.7.7).
use crate::model::*;
use crate::util;
use chrono::{Datelike, Duration, NaiveDate};

/// Hard cap on generated candidate dates per call (guards against bad input).
const MAX_CANDIDATES: usize = 5000;

fn add_days(y: i32, m: u32, d: u32, days: i64) -> Option<(i32, u32, u32)> {
    let base = NaiveDate::from_ymd_opt(y, m, d)?;
    let shifted = base.checked_add_signed(Duration::days(days))?;
    Some((shifted.year(), shifted.month(), shifted.day()))
}

/// Weekday codes are 0=Sunday..6=Saturday (`util::weekday_name`); an empty
/// selector means "the anchor date's weekday". Sorted/deduped in weekday order.
fn weekday_codes(byweekday: &[String], anchor_wd: u32) -> Vec<u32> {
    if byweekday.is_empty() {
        return vec![anchor_wd];
    }
    let mut codes: Vec<u32> = byweekday.iter().filter_map(|s| util::weekday_name(s)).collect();
    codes.sort_unstable();
    codes.dedup();
    codes
}

/// Month days; an empty selector means "the anchor date's day of month".
/// Non-positive values are ignored, duplicates removed.
fn month_days(bymonthday: &[i64], anchor_day: u32) -> Vec<u32> {
    let mut days: Vec<u32> = if bymonthday.is_empty() {
        vec![anchor_day]
    } else {
        bymonthday.iter().filter_map(|&d| if d > 0 { Some(d as u32) } else { None }).collect()
    };
    days.sort_unstable();
    days.dedup();
    days
}

/// All candidate dates for one "period" index `n` (n=0 is the anchor
/// day/week/month). Dates are returned in chronological order.
fn period_candidates(
    freq: Freq, step: i64, n: i64, wcodes: &[u32], mdays: &[u32],
    ay: i32, am: u32, ad: u32, anchor_wd: u32,
) -> Option<Vec<(i32, u32, u32)>> {
    match freq {
        Freq::Daily => {
            let shift = n.checked_mul(step)?;
            add_days(ay, am, ad, shift).map(|d| vec![d])
        }
        Freq::Weekly => {
            // ISO week starts on Monday. `anchor_wd` is 0=Sun..6=Sat, so the
            // number of days back to Monday is (wd + 6) % 7.
            let back = ((anchor_wd + 6) % 7) as i64;
            let monday = add_days(ay, am, ad, -back)?;
            let shift = n.checked_mul(step)?.checked_mul(7)?;
            let week_start = add_days(monday.0, monday.1, monday.2, shift)?;
            let mut out: Vec<(i32, u32, u32)> = wcodes
                .iter()
                .filter_map(|&wd| {
                    add_days(week_start.0, week_start.1, week_start.2, ((wd + 6) % 7) as i64)
                })
                .collect();
            out.sort();
            out.dedup();
            Some(out)
        }
        Freq::Monthly => {
            let advance = n.checked_mul(step)?;
            let anchor_idx = (ay as i64) * 12 + (am as i64 - 1);
            let target_idx = anchor_idx.checked_add(advance)?;
            let y = target_idx.div_euclid(12) as i32;
            let m = target_idx.rem_euclid(12) as u32 + 1; // always 1..=12
            let dim = util::days_in_month(y, m);
            let mut out: Vec<(i32, u32, u32)> = mdays
                .iter()
                .map(|&d| (y, m, if d > dim { dim } else { d }))
                .collect();
            out.sort();
            out.dedup();
            Some(out)
        }
    }
}

/// First scheduled instant strictly after `after_ts` on the series anchored at
/// `anchor_date` (YYYY-MM-DD in the schedule timezone), at local time `hh:mm`.
/// Returns a UTC epoch. DST gaps are skipped; ambiguous times use the first
/// occurrence. Callers needing a non-midnight time must use this helper;
/// `next_run_after` is kept as a midnight-only compatibility wrapper.
pub fn next_run_after_at(
    after_ts: i64, tz: &str, freq: Freq, interval: i64, byweekday: &[String],
    bymonthday: &[i64], anchor_date: &str, hh: u32, mm: u32,
) -> Result<Option<i64>, String> {
    // Empty timezone means "host local" (spec 4.7.7); an explicitly supplied
    // but unrecognised name is an error rather than a silent fallback.
    let tz_norm = util::tz_name_or_local(tz);
    if !tz.is_empty() && !util::tz_valid(tz) {
        return Err(format!("invalid timezone: {}", tz));
    }
    if hh > 23 || mm > 59 {
        return Err(format!("invalid time of day: {:02}:{:02}", hh, mm));
    }
    let (ay, am, ad) = util::parse_date(anchor_date)
        .ok_or_else(|| format!("invalid anchor date: {}", anchor_date))?;
    let step = if interval < 1 { 1 } else { interval };
    let anchor_wd = util::weekday(ay, am, ad);
    let wcodes = weekday_codes(byweekday, anchor_wd);
    let mdays = month_days(bymonthday, ad);

    let mut seen = 0usize;
    for n in 0i64.. {
        if seen >= MAX_CANDIDATES {
            break;
        }
        let batch = match period_candidates(freq, step, n, &wcodes, &mdays, ay, am, ad, anchor_wd) {
            Some(b) => b,
            None => break, // arithmetic overflow: no further representable dates
        };
        if batch.is_empty() {
            break;
        }
        for (y, m, d) in batch {
            if seen >= MAX_CANDIDATES {
                break;
            }
            seen += 1;
            let mut nonexistent = false;
            if let Some(ts) = util::zonetime_to_utc(y, m, d, hh, mm, 0, &tz_norm, &mut nonexistent) {
                if !nonexistent && ts > after_ts {
                    return Ok(Some(ts));
                }
            }
        }
    }
    Ok(None)
}

/// First scheduled instant strictly after `after_ts` on the series anchored at
/// `anchor_date`, at local midnight. Compatibility wrapper: callers with a
/// configured time of day should use `next_run_after_at` instead.
pub fn next_run_after(
    after_ts: i64, tz: &str, freq: Freq, interval: i64, byweekday: &[String],
    bymonthday: &[i64], anchor_date: &str,
) -> Result<Option<i64>, String> {
    next_run_after_at(after_ts, tz, freq, interval, byweekday, bymonthday, anchor_date, 0, 0)
}

/// Next run for a stored schedule row. `anchor_date` comes from start_on or the
/// definition creation date expressed in the schedule timezone.
pub fn next_from_schedule(s: &Schedule, after_ts: i64, anchor_date: &str) -> Result<Option<i64>, String> {
    let (hh, mm) = util::parse_hhmm(&s.time_of_day)
        .ok_or_else(|| format!("invalid time_of_day: {}", s.time_of_day))?;
    next_run_after_at(
        after_ts, &s.timezone, s.freq, s.interval, &s.byweekday, &s.bymonthday,
        anchor_date, hh, mm,
    )
}

/// Initial next_run_at for a newly saved schedule spec.
pub fn first_next(s: &ScheduleSpec, anchor_date: &str, now_ts: i64) -> Result<Option<i64>, String> {
    let (hh, mm) = util::parse_hhmm(&s.time)
        .ok_or_else(|| format!("invalid time: {}", s.time))?;
    next_run_after_at(
        now_ts.saturating_sub(1), &s.timezone, s.freq, s.interval, &s.byweekday,
        &s.bymonthday, anchor_date, hh, mm,
    )
}

/// Anchor date (YYYY-MM-DD) for a schedule: `start_on` if present, otherwise
/// the creation date converted into the schedule timezone. Falls back to the
/// raw date part of `created_at_utc` when parsing/conversion fails.
pub fn anchor_date_for(s: &Schedule, created_at_utc: &str) -> String {
    if let Some(start) = &s.start_on {
        return start.clone();
    }
    let raw_date = created_at_utc.split(|c| c == 'T' || c == ' ').next().unwrap_or("").to_string();
    let tz = util::tz_name_or_local(&s.timezone);
    match util::iso_to(created_at_utc).and_then(|ts| util::local_parts_in_tz(ts, &tz)) {
        Some((y, m, d, _, _, _)) => format!("{:04}-{:02}-{:02}", y, m, d),
        None => raw_date,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(iso: &str) -> i64 {
        util::iso_to(iso).expect("valid ISO timestamp")
    }

    #[test]
    fn daily_interval_one_emits_next_day_at_given_time_utc() {
        let got = next_run_after_at(
            ts("2024-01-01T09:30:00Z"), "UTC", Freq::Daily, 1, &[], &[], "2024-01-01", 9, 30,
        ).unwrap();
        assert_eq!(got, Some(ts("2024-01-02T09:30:00Z")));
    }

    #[test]
    fn weekly_interval_two_emits_mon_and_wed_of_alternating_weeks() {
        let wd = ["mon".to_string(), "wed".to_string()];
        let mut after = ts("2023-12-31T00:00:00Z");
        let mut dates = Vec::new();
        for _ in 0..4 {
            let got = next_run_after_at(
                after, "UTC", Freq::Weekly, 2, &wd, &[], "2024-01-01", 9, 0,
            ).unwrap().expect("a next run");
            dates.push(util::iso_from(got)[..10].to_string());
            after = got;
        }
        assert_eq!(dates, ["2024-01-01", "2024-01-03", "2024-01-15", "2024-01-17"]);
    }

    #[test]
    fn monthly_day_31_clamps_to_last_day_of_thirty_day_month() {
        let got = next_run_after_at(
            ts("2024-04-01T00:00:00Z"), "UTC", Freq::Monthly, 1, &[], &[31], "2024-04-01", 9, 0,
        ).unwrap();
        assert_eq!(got, Some(ts("2024-04-30T09:00:00Z")));
    }

    #[test]
    fn compatibility_wrapper_uses_midnight() {
        let got = next_run_after(
            ts("2024-01-01T00:00:00Z"), "UTC", Freq::Daily, 1, &[], &[], "2024-01-01",
        ).unwrap();
        assert_eq!(got, Some(ts("2024-01-02T00:00:00Z")));
    }

    #[test]
    fn invalid_timezone_and_anchor_are_errors() {
        assert!(next_run_after_at(
            0, "Not/AZone", Freq::Daily, 1, &[], &[], "2024-01-01", 0, 0,
        ).is_err());
        assert!(next_run_after_at(
            0, "UTC", Freq::Daily, 1, &[], &[], "not-a-date", 0, 0,
        ).is_err());
    }
}
