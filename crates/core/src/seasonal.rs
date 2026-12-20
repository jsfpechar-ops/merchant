//! Deterministic CZ/SK e-commerce seasonal calendar presets (`11e`).
//!
//! All dates are computed in `Europe/Prague` local time without external calendar crates:
//! Gregorian Easter uses the Meeus/Jones/Butcher algorithm and Black Friday is the day after
//! the fourth Thursday of November. The storefront-facing strings are HTML `datetime-local`
//! values (`YYYY-MM-DDTHH:MM`) in Prague wall-clock time.

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};

/// One seasonal campaign preset with Prague-local start/end strings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SeasonalPreset {
    pub slug: &'static str,
    pub label_en: &'static str,
    pub label_cs: &'static str,
    /// HTML `datetime-local` strings in `Europe/Prague` local time (`YYYY-MM-DDTHH:MM`).
    pub start_local: String,
    pub end_local: String,
}

/// Constructs a date; every call site uses a valid year/month/day by construction, so the
/// fallback is unreachable. `unwrap_or` (not `unwrap`) keeps production code panic-free.
fn ymd(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).unwrap_or(NaiveDate::MIN)
}

/// Gregorian Easter Sunday for `year` (Meeus/Jones/Butcher algorithm).
fn easter_sunday(year: i32) -> NaiveDate {
    let a = year % 19;
    let b = year / 100;
    let c = year % 100;
    let d = b / 4;
    let e = b % 4;
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let i = c / 4;
    let k = c % 4;
    let l = (32 + 2 * e + 2 * i - h - k) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let month = (h + l - 7 * m + 114) / 31;
    let day = ((h + l - 7 * m + 114) % 31) + 1;
    ymd(year, month as u32, day as u32)
}

/// The fourth Thursday of November for `year` (US Thanksgiving).
fn fourth_thursday_of_november(year: i32) -> NaiveDate {
    let nov1 = ymd(year, 11, 1);
    let weekday_nov1 = nov1.weekday().num_days_from_monday() as i64;
    let days_to_first_thursday = (3 - weekday_nov1 + 7) % 7;
    let first_thursday = nov1 + Duration::days(days_to_first_thursday);
    first_thursday + Duration::days(21)
}

/// Black Friday: the day after the fourth Thursday of November.
fn black_friday(year: i32) -> NaiveDate {
    fourth_thursday_of_november(year) + Duration::days(1)
}

/// Cyber Monday: the Monday after Black Friday.
fn cyber_monday(year: i32) -> NaiveDate {
    black_friday(year) + Duration::days(3)
}

/// Last Sunday of a month, used for the Prague DST transition dates.
fn last_sunday(year: i32, month: u32) -> NaiveDate {
    let last_day = ymd(year, month, 31);
    let weekday = last_day.weekday().num_days_from_monday() as i64;
    let days_since_sunday = (weekday + 1) % 7;
    last_day - Duration::days(days_since_sunday)
}

/// Prague UTC offset in hours for a given UTC instant: +2 during CEST, +1 during CET.
/// DST runs from the last Sunday of March (01:00 UTC) to the last Sunday of October (01:00 UTC).
fn prague_utc_offset_hours(now: DateTime<Utc>) -> i64 {
    let year = now.year();
    let dst_start = last_sunday(year, 3)
        .and_hms_opt(1, 0, 0)
        .map(|t| t.and_utc());
    let dst_end = last_sunday(year, 10)
        .and_hms_opt(1, 0, 0)
        .map(|t| t.and_utc());
    match (dst_start, dst_end) {
        (Some(start), Some(end)) if now >= start && now < end => 2,
        _ => 1,
    }
}

/// Convert a UTC instant to the Prague local date.
fn prague_local_date(now: DateTime<Utc>) -> NaiveDate {
    let offset = prague_utc_offset_hours(now);
    let local = now + Duration::hours(offset);
    local.date_naive()
}

/// Format a naive date as an HTML `datetime-local` string at midnight Prague time.
fn fmt_local(date: NaiveDate) -> String {
    date.format("%Y-%m-%dT00:00").to_string()
}

/// All 8 presets for one calendar year, as (slug, label_en, label_cs, start, end) tuples.
fn presets_for_year(
    year: i32,
) -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    NaiveDate,
    NaiveDate,
)> {
    let easter = easter_sunday(year);
    let bf = black_friday(year);
    let cm = cyber_monday(year);
    vec![
        (
            "new_year_sales",
            "New Year Sales",
            "Novoroční výprodeje",
            ymd(year, 1, 1),
            ymd(year, 1, 15),
        ),
        (
            "valentines",
            "Valentine's Day",
            "Valentýn",
            ymd(year, 2, 7),
            ymd(year, 2, 14),
        ),
        (
            "easter",
            "Easter",
            "Velikonoce",
            easter - Duration::days(10),
            easter + Duration::days(1),
        ),
        (
            "summer_sale",
            "Summer Sale",
            "Letní výprodej",
            ymd(year, 7, 1),
            ymd(year, 7, 31),
        ),
        (
            "back_to_school",
            "Back to School",
            "Zpět do školy",
            ymd(year, 8, 20),
            ymd(year, 9, 5),
        ),
        (
            "black_friday",
            "Black Friday",
            "Black Friday",
            bf - Duration::days(4),
            cm,
        ),
        (
            "christmas",
            "Christmas",
            "Vánoce",
            ymd(year, 12, 1),
            ymd(year, 12, 23),
        ),
        (
            "post_christmas",
            "Post-Christmas Sale",
            "Povánoční výprodej",
            ymd(year, 12, 26),
            ymd(year, 12, 31),
        ),
    ]
}

/// Returns the next upcoming occurrence (current or next calendar year) of each CZ/SK e-commerce
/// seasonal event relative to `now`, ordered chronologically by start date.
pub fn upcoming_cz_sk_presets(now: DateTime<Utc>) -> Vec<SeasonalPreset> {
    let today = prague_local_date(now);
    let year = today.year();

    let mut presets = Vec::new();
    for (slug, label_en, label_cs, start, end) in presets_for_year(year) {
        let (start, end) = if end < today {
            let next = presets_for_year(year + 1);
            next.iter()
                .find(|(s, _, _, _, _)| *s == slug)
                .map(|(_, _, _, s, e)| (*s, *e))
                .unwrap_or((start, end))
        } else {
            (start, end)
        };
        presets.push(SeasonalPreset {
            slug,
            label_en,
            label_cs,
            start_local: fmt_local(start),
            end_local: fmt_local(end),
        });
    }

    presets.sort_by(|a, b| a.start_local.cmp(&b.start_local));
    presets
}

/// Looks up a single preset by slug from the upcoming set.
pub fn preset_by_slug(now: DateTime<Utc>, slug: &str) -> Option<SeasonalPreset> {
    upcoming_cz_sk_presets(now)
        .into_iter()
        .find(|preset| preset.slug == slug)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("valid timestamp")
    }

    #[test]
    fn easter_matches_known_gregorian_dates() {
        assert_eq!(easter_sunday(2026), ymd(2026, 4, 5));
        assert_eq!(easter_sunday(2027), ymd(2027, 3, 28));
        assert_eq!(easter_sunday(2025), ymd(2025, 4, 20));
        assert_eq!(easter_sunday(2024), ymd(2024, 3, 31));
    }

    #[test]
    fn black_friday_is_the_day_after_the_fourth_thursday() {
        assert_eq!(black_friday(2026), ymd(2026, 11, 27));
        assert_eq!(black_friday(2027), ymd(2027, 11, 26));
        assert_eq!(cyber_monday(2026), ymd(2026, 11, 30));
    }

    #[test]
    fn all_eight_presets_are_present() {
        let presets = upcoming_cz_sk_presets(utc(2026, 1, 1, 0, 0));
        assert_eq!(presets.len(), 8);
        let slugs: Vec<&str> = presets.iter().map(|p| p.slug).collect();
        for expected in [
            "new_year_sales",
            "valentines",
            "easter",
            "summer_sale",
            "back_to_school",
            "black_friday",
            "christmas",
            "post_christmas",
        ] {
            assert!(slugs.contains(&expected), "missing {expected}");
        }
    }

    #[test]
    fn presets_are_ordered_chronologically() {
        let presets = upcoming_cz_sk_presets(utc(2026, 1, 1, 0, 0));
        for window in presets.windows(2) {
            assert!(
                window[0].start_local <= window[1].start_local,
                "{} should start before {}",
                window[0].slug,
                window[1].slug
            );
        }
    }

    #[test]
    fn past_presets_roll_into_next_year() {
        let presets = upcoming_cz_sk_presets(utc(2026, 12, 28, 12, 0));
        let new_year = presets
            .iter()
            .find(|p| p.slug == "new_year_sales")
            .expect("new year preset");
        assert!(
            new_year.start_local.starts_with("2027-01-01"),
            "new year sales should roll to 2027, got {}",
            new_year.start_local
        );

        let post_xmas = presets
            .iter()
            .find(|p| p.slug == "post_christmas")
            .expect("post christmas preset");
        assert!(
            post_xmas.start_local.starts_with("2026-12-26"),
            "post-christmas 2026 is still upcoming on Dec 28"
        );
    }

    #[test]
    fn black_friday_preset_spans_four_days_before_to_cyber_monday() {
        let presets = upcoming_cz_sk_presets(utc(2026, 1, 1, 0, 0));
        let bf = presets
            .iter()
            .find(|p| p.slug == "black_friday")
            .expect("black friday preset");
        assert_eq!(bf.start_local, "2026-11-23T00:00");
        assert_eq!(bf.end_local, "2026-11-30T00:00");
    }

    #[test]
    fn easter_preset_spans_ten_days_before_to_easter_monday() {
        let presets = upcoming_cz_sk_presets(utc(2026, 1, 1, 0, 0));
        let easter = presets
            .iter()
            .find(|p| p.slug == "easter")
            .expect("easter preset");
        assert_eq!(easter.start_local, "2026-03-26T00:00");
        assert_eq!(easter.end_local, "2026-04-06T00:00");
    }

    #[test]
    fn preset_by_slug_finds_known_and_rejects_unknown() {
        let now = utc(2026, 6, 1, 0, 0);
        assert!(preset_by_slug(now, "black_friday").is_some());
        assert!(preset_by_slug(now, "nonexistent").is_none());
    }

    #[test]
    fn prague_offset_switches_between_cet_and_cest() {
        assert_eq!(prague_utc_offset_hours(utc(2026, 1, 15, 12, 0)), 1);
        assert_eq!(prague_utc_offset_hours(utc(2026, 7, 15, 12, 0)), 2);
    }

    #[test]
    fn year_boundary_wraps_cleanly() {
        let presets = upcoming_cz_sk_presets(utc(2026, 12, 31, 23, 30));
        let new_year = presets
            .iter()
            .find(|p| p.slug == "new_year_sales")
            .expect("new year preset");
        assert!(
            new_year.start_local.starts_with("2027-01-01"),
            "on Prague Jan 1 2027 the new year sale is current: {}",
            new_year.start_local
        );
    }

    #[test]
    fn no_panics_in_production_code_paths() {
        let source = include_str!("seasonal.rs");
        let production = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            !production.contains(".unwrap()"),
            "no .unwrap() outside tests"
        );
        assert!(
            !production.contains(".expect("),
            "no .expect() outside tests"
        );
        assert!(!production.contains("panic!"), "no panic! outside tests");
        assert!(!production.contains("todo!"), "no todo! outside tests");
    }
}
