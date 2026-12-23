//! The words for a day of the calendar, shared by the calendar page's headings and the show page's
//! "Next episode" line.

use plx_os::i18n::{msg, MonthWidth};

/// "Today", "Tomorrow" or "Saturday 26 December", for `day` and `today` in days since 1970-01-01.
pub fn day_label(day: i64, today: i64) -> String {
    match day - today {
        0 => return msg::calendar_day_today().to_string(),
        1 => return msg::calendar_day_tomorrow().to_string(),
        _ => {}
    }
    // 1970-01-01 was a Thursday.
    let weekday = match (day + 3).rem_euclid(7) {
        0 => msg::calendar_weekday_mon(),
        1 => msg::calendar_weekday_tue(),
        2 => msg::calendar_weekday_wed(),
        3 => msg::calendar_weekday_thu(),
        4 => msg::calendar_weekday_fri(),
        5 => msg::calendar_weekday_sat(),
        _ => msg::calendar_weekday_sun(),
    };
    let ymd = plx_data::watchlist::ymd_of_unix_days(day);
    let mut parts = ymd.split('-').skip(1).filter_map(|part| part.parse::<u8>().ok());
    let date = parts.next().zip(parts.next())
        .and_then(|(month, day)| plx_os::i18n::current().month_day(month, day, MonthWidth::Long));
    match date {
        Some(date) => {
            let text = msg::calendar_day_header(&date, weekday);
            // A heading starts with a capital in every language, wherever the weekday stands.
            let mut chars = text.chars();
            chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
        }
        None => weekday.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_named_from_the_viewers_today() {
        // 2026-12-23, a Wednesday.
        let today = 20_810;
        assert_eq!(day_label(today, today), "Today");
        assert_eq!(day_label(today + 1, today), "Tomorrow");
        assert_eq!(day_label(today + 3, today), "Saturday 26 December");
        assert_eq!(day_label(today + 9, today), "Friday 1 January");
    }
}
