//! Dates the way the desktop writes them: month and day names, the first day of the week and
//! whether clocks carry AM/PM.
//!
//! The Mac asks Foundation (`DateFormatter`, `Calendar.firstWeekday`, a "j" skeleton). There
//! is no such thing in Rust without ICU, so this reads the glibc locale tables that
//! `pure-rust-locales` carries.
//! The locale is the one for times: `LC_ALL`, then `LC_TIME`, then `LANG`, as POSIX orders them.

use jiff::civil::{Date, Weekday};
use pure_rust_locales::{locale_match, Locale};
use std::sync::OnceLock;

/// The desktop's time locale, read once. `POSIX` when none is set or it is one glibc lacks.
pub fn locale() -> Locale {
    static LOCALE: OnceLock<Locale> = OnceLock::new();
    *LOCALE.get_or_init(|| {
        ["LC_ALL", "LC_TIME", "LANG"]
            .iter()
            .filter_map(|var| std::env::var(var).ok())
            .find(|value| !value.is_empty())
            .and_then(|value| parse(&value))
            .unwrap_or(Locale::POSIX)
    })
}

/// "nl_NL.UTF-8" -> `nl_NL`, keeping a "@modifier" when glibc has that variant.
fn parse(value: &str) -> Option<Locale> {
    let (name, modifier) = match value.split_once('@') {
        Some((name, modifier)) => (name, Some(modifier)),
        None => (value, None),
    };
    let name = name.split('.').next().unwrap_or(name);
    if name == "C" {
        return Some(Locale::POSIX);
    }
    modifier
        .and_then(|m| Locale::try_from(format!("{name}@{m}").as_str()).ok())
        .or_else(|| Locale::try_from(name).ok())
}

/// "September", or the locale's word for it, as a heading uses it: the standalone form where
/// the language has one ("сентябрь", not the "сентября" of "26 сентября").
pub fn month_name(month: u32) -> &'static str {
    let locale = locale();
    let names = locale_match!(locale => LC_TIME::ALT_MON).unwrap_or(locale_match!(locale => LC_TIME::MON));
    pick(names, month)
}

/// "Sep", or the locale's abbreviation.
pub fn short_month_name(month: u32) -> &'static str {
    let locale = locale();
    let names = locale_match!(locale => LC_TIME::AB_ALT_MON).unwrap_or(locale_match!(locale => LC_TIME::ABMON));
    pick(names, month)
}

fn pick(names: &[&'static str], month: u32) -> &'static str {
    names.get((month.max(1) as usize - 1).min(11)).copied().unwrap_or("")
}

/// A column heading for the day: two letters, as the design has room for ("Mo", "ma", "月").
pub fn weekday_initials(day: Weekday) -> String {
    let locale = locale();
    let names = locale_match!(locale => LC_TIME::ABDAY);
    let name = names.get(day.to_sunday_zero_offset() as usize).copied().unwrap_or("");
    name.chars().take(2).collect()
}

/// The day a week starts on here: Sunday in the US, Monday in most of Europe.
pub fn first_weekday() -> Weekday {
    first_weekday_of(locale())
}

fn first_weekday_of(locale: Locale) -> Weekday {
    // A locale with no data (POSIX) keeps ISO's Monday, which is what the pickers drew
    // before they read the locale at all.
    let Some(week) = locale_match!(locale => LC_TIME::WEEK) else {
        return Weekday::Monday;
    };
    // glibc: `week` names a date that is day 1 of the week, and `first_weekday` counts from
    // there, 1 being that day itself. Unset means 1.
    let day_one = week
        .get(1)
        .and_then(|&ymd| super::datetime::ymd((ymd / 10000) as i32, (ymd / 100 % 100) as u32, (ymd % 100) as u32))
        .map(|date| date.weekday())
        .unwrap_or(Weekday::Sunday);
    let offset = locale_match!(locale => LC_TIME::FIRST_WEEKDAY).unwrap_or(1) - 1;
    (0..offset.rem_euclid(7)).fold(day_one, |day, _| day.next())
}

/// Whether this locale writes times with AM/PM.
pub fn uses_12_hour() -> bool {
    uses_12_hour_of(locale())
}

fn uses_12_hour_of(locale: Locale) -> bool {
    let format = locale_match!(locale => LC_TIME::T_FMT);
    ["%p", "%P", "%r", "%I", "%l"].iter().any(|spec| format.contains(spec))
}

/// `date` written with strftime's `%A %a %B %b %d %-d %Y %%`, in the locale's words. Those are
/// all the pickers ask for; any other `%` sequence is written as it stands.
pub fn format(date: Date, pattern: &str) -> String {
    format_in(date, pattern, locale())
}

fn format_in(date: Date, pattern: &str, locale: Locale) -> String {
    let weekday = date.weekday().to_sunday_zero_offset() as usize;
    let month = date.month() as usize - 1;
    let name = |names: &[&str], index: usize| names.get(index).copied().unwrap_or("").to_string();

    let mut out = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let rest = chars.as_str();
        let (spec, len) = if rest.starts_with("-d") {
            ("-d", 2)
        } else {
            (rest.get(..1).unwrap_or(""), 1)
        };
        let text = match spec {
            "A" => name(locale_match!(locale => LC_TIME::DAY), weekday),
            "a" => name(locale_match!(locale => LC_TIME::ABDAY), weekday),
            // The format form, which is the genitive where the language has one ("26
            // сентября"): `month_name` is the one for a heading.
            "B" => name(locale_match!(locale => LC_TIME::MON), month),
            "b" => name(locale_match!(locale => LC_TIME::ABMON), month),
            "d" => format!("{:02}", date.day()),
            "-d" => date.day().to_string(),
            "Y" => format!("{:04}", date.year()),
            "%" => "%".to_string(),
            _ => {
                out.push('%');
                continue;
            }
        };
        out.push_str(&text);
        chars = rest[len..].chars();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_names_are_read_like_the_environment_writes_them() {
        assert_eq!(parse("nl_NL.UTF-8"), Some(Locale::nl_NL));
        assert_eq!(parse("en_US"), Some(Locale::en_US));
        assert_eq!(parse("C.UTF-8"), Some(Locale::POSIX));
        assert_eq!(parse("aa_ER.UTF-8@saaho"), Some(Locale::aa_ER_saaho));
        assert_eq!(parse("de_DE.UTF-8@euro"), Some(Locale::de_DE_euro));
        // A modifier glibc has no variant for falls back to the plain locale.
        assert_eq!(parse("de_DE.UTF-8@nonsense"), Some(Locale::de_DE));
        assert_eq!(parse("xx_YY"), None);
    }

    #[test]
    fn weeks_start_where_the_locale_starts_them() {
        assert_eq!(first_weekday_of(Locale::en_US), Weekday::Sunday);
        assert_eq!(first_weekday_of(Locale::nl_NL), Weekday::Monday);
        assert_eq!(first_weekday_of(Locale::en_GB), Weekday::Monday);
        assert_eq!(first_weekday_of(Locale::POSIX), Weekday::Monday);
    }

    #[test]
    fn the_clock_follows_the_locale() {
        assert!(uses_12_hour_of(Locale::en_US));
        assert!(!uses_12_hour_of(Locale::en_GB));
        assert!(!uses_12_hour_of(Locale::nl_NL));
        assert!(!uses_12_hour_of(Locale::ja_JP));
    }

    #[test]
    fn dates_read_as_the_locale_writes_them() {
        let cases = [
            (Locale::en_US, (2026, 1, 3), "%A %-d %B %Y", "Saturday 3 January 2026"),
            (Locale::en_US, (2026, 1, 3), "%a %-d %b %Y", "Sat 3 Jan 2026"),
            (Locale::POSIX, (2026, 5, 31), "%A %-d %B %Y", "Sunday 31 May 2026"),
            (Locale::POSIX, (2026, 5, 31), "%-d %b", "31 May"),
            (Locale::ru_RU, (2026, 9, 14), "%A %-d %B %Y", "Понедельник 14 сентября 2026"),
            (Locale::ru_RU, (2026, 5, 31), "%a %-d %b %Y", "Вс 31 мая 2026"),
            (Locale::pl_PL, (2026, 1, 3), "%A %-d %B %Y", "sobota 3 stycznia 2026"),
            (Locale::pl_PL, (2026, 5, 31), "%-d %b", "31 maj"),
            (Locale::uk_UA, (2026, 1, 3), "%a %-d %b %Y", "сб 3 січ 2026"),
            (Locale::el_GR, (2026, 9, 14), "%A %-d %B %Y", "Δευτέρα 14 Σεπτεμβρίου 2026"),
            // glibc pads the Japanese abbreviated month to two columns.
            (Locale::ja_JP, (2026, 9, 14), "%-d %b", "14  9月"),
            (Locale::ja_JP, (2026, 5, 31), "%A %-d %B %Y", "日曜日 31 5月 2026"),
        ];
        for (locale, (y, m, d), pattern, expected) in cases {
            let date = jiff::civil::date(y, m, d);
            assert_eq!(format_in(date, pattern, locale), expected, "{locale:?} {pattern}");
        }
    }

    #[test]
    fn the_day_pads_unless_asked_not_to() {
        let date = jiff::civil::date(2026, 1, 3);
        assert_eq!(format_in(date, "%d/%-d", Locale::POSIX), "03/3");
    }

    #[test]
    fn the_year_has_four_digits() {
        let date = jiff::civil::date(999, 5, 5);
        assert_eq!(format_in(date, "%-d %b %Y", Locale::POSIX), "5 May 0999");
    }

    #[test]
    fn an_unknown_specifier_is_written_as_it_stands() {
        let date = jiff::civil::date(2026, 1, 3);
        assert_eq!(format_in(date, "%Y %q 100%% 5%", Locale::POSIX), "2026 %q 100% 5%");
    }
}
