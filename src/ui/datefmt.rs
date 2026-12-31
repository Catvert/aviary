use chrono::{Datelike, Locale, NaiveDate};
use gpui_kit::base::Date;

/// Transfer calendar fields without interpreting midnight in a time zone.
pub(super) fn picker_date(day: NaiveDate) -> Date {
    Date::Single(
        i16::try_from(day.year())
            .ok()
            .and_then(|year| jiff::civil::Date::new(year, day.month() as i8, day.day() as i8).ok()),
    )
}

pub(super) fn selected_day(date: Date) -> Option<NaiveDate> {
    let day = date.start()?;
    NaiveDate::from_ymd_opt(day.year().into(), day.month() as u32, day.day() as u32)
}

/// Picks the `chrono::Locale` matching the language currently set in
/// `rust-i18n`, so date formats with `%A`, `%B`, `%a`, `%b` render in the
/// user's language. Falls back to `en_US` for any tag we don't explicitly
/// map.
pub(super) fn current_locale() -> Locale {
    let lang = rust_i18n::locale();
    match lang.as_ref() {
        "fr" | "fr-FR" => Locale::fr_FR,
        "zh" | "zh-CN" | "zh_CN" | "zh-Hans" => Locale::zh_CN,
        _ => Locale::en_US,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_round_trips_calendar_days_and_keeps_empty_selections() {
        for (year, month, day) in [(2024, 2, 29), (2026, 3, 29), (2026, 10, 25)] {
            let date = NaiveDate::from_ymd_opt(year, month, day).unwrap();
            assert_eq!(selected_day(picker_date(date)), Some(date));
        }
        assert_eq!(selected_day(Date::Single(None)), None);
        assert_eq!(selected_day(picker_date(NaiveDate::MAX)), None);
    }
}
