//! Reading and writing the engine's settings store, without a toolkit.
//!
//! The store itself is the engine's (`gosub_engine::Config`): typed values, a schema with
//! a description and a default for each key, and an optional constraint. What lives here
//! is the handful of rules a *settings editor* needs and neither the engine nor a shell
//! should have to reinvent — chiefly that text typed into a box becomes a value of the
//! key's own type, and that setting a key back to its default removes the override rather
//! than storing a copy of it, so the persisted store only ever holds real customizations.
//!
//! `gosub://config` under GTK and a Preferences window under AppKit are two renderings of
//! this; both call these functions rather than each deciding what "reset" means.

use gosub_engine::{Config, Constraint, Setting, SettingInfo};

use crate::settings_dns;

pub use gosub_config::settings::{format_size, parse_color, parse_size, Choice, SettingKind, Special};

/// One row of a settings editor: what the schema says about a key, and what it is set to.
#[derive(Clone, Debug)]
pub struct SettingRow {
    pub info: SettingInfo,
    /// The value in force — the stored override, or the schema default when there is none.
    pub current: Setting,
}

impl SettingRow {
    /// Whether this key has been changed from its default. What an editor marks, and what
    /// decides whether "reset" does anything.
    pub fn is_modified(&self) -> bool {
        self.current != self.info.default
    }

    /// The constraint in one line (`left | right`, `-1 | 0-9999`), or `None` when the key
    /// takes any value of its type.
    pub fn constraint(&self) -> Option<String> {
        self.info.constraint.as_ref().map(Constraint::compact)
    }

    /// What an editor puts at the head of the row: the schema's label, or the key when the
    /// setting has none.
    pub fn title(&self) -> &str {
        self.info.label.as_deref().unwrap_or(&self.info.key)
    }

    /// The type an editor shows: the kind when there is one (`color`, `size`), else the
    /// value's type (`unsigned`, `string`).
    pub fn type_name(&self) -> &'static str {
        self.info.kind.map_or_else(|| self.info.default.type_name(), SettingKind::name)
    }

    /// Whether a change shows only after a restart, as the schema says. Not guessed from
    /// the key: most of `net.*` applies at once, and some keys elsewhere do not.
    pub fn needs_restart(&self) -> bool {
        self.info.restart
    }

    /// The values the setting is restricted to, when it is one of a list: `left`, `right`,
    /// or the `1`, `2`, `4`, `8` of a number that takes only those.
    pub fn choices(&self) -> Option<&[String]> {
        match &self.info.constraint {
            Some(Constraint::Enum(values)) => Some(values),
            _ => None,
        }
    }

    /// What a person reads for choice `value`: its label, or the value itself.
    pub fn choice_label<'a>(&'a self, value: &'a str) -> &'a str {
        self.info.choice(value).and_then(|c| c.label.as_deref()).unwrap_or(value)
    }

    /// What choosing `value` does, when the schema says.
    pub fn choice_description(&self, value: &str) -> Option<&str> {
        self.info.choice(value).and_then(|c| c.description.as_deref())
    }

    /// The bounds of an integer setting: the lowest and highest value its ranges allow.
    pub fn int_bounds(&self) -> Option<(i64, i64)> {
        let Some(Constraint::Range(ranges)) = &self.info.constraint else {
            return None;
        };
        Some((ranges.iter().map(|r| r.0).min()?, ranges.iter().map(|r| r.1).max()?))
    }

    /// The bounds of a float setting, as [`SettingRow::int_bounds`].
    pub fn float_bounds(&self) -> Option<(f64, f64)> {
        let Some(Constraint::FloatRange(ranges)) = &self.info.constraint else {
            return None;
        };
        let lo = ranges.iter().map(|r| r.0).reduce(f64::min)?;
        let hi = ranges.iter().map(|r| r.1).reduce(f64::max)?;
        Some((lo, hi))
    }

    /// The name of the current value when it means something special (`off` for `0`).
    pub fn special_name(&self) -> Option<&str> {
        self.info.special_name(&self.current)
    }

    /// The current value as an editor shows it: a byte size as `10 MiB`, anything else in
    /// its plain text form. [`set_text`] reads either back.
    pub fn value_text(&self) -> String {
        value_text(&self.info, &self.current)
    }
}

/// `value` as an editor for `info` shows it. See [`SettingRow::value_text`].
pub fn value_text(info: &SettingInfo, value: &Setting) -> String {
    match (info.kind, value) {
        (Some(SettingKind::Size), Setting::UInt(bytes)) => format_size(*bytes as u64),
        _ => value.value_string(),
    }
}

/// A color as the store keeps it, `#rrggbbaa`.
pub fn color_text([r, g, b, a]: [u8; 4]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
}

/// Whether `url` is the settings editor's address (`gosub://config`, `about:config`). The
/// engine's own page there is a read-only dump; a shell draws its editor in its place.
pub fn is_editor_url(url: &url::Url) -> bool {
    matches!(url.scheme(), "gosub" | "about") && gosub_engine::internal_pages::InternalPages::page_name(url) == "config"
}

/// Keys no editor lists: switches for features the engine does not have yet.
pub const HIDDEN: &[&str] = &["useragent.content.javascript_enabled", "useragent.content.plugins_enabled"];

/// Every key matching `filter` except [`HIDDEN`], sorted, with its schema and current value.
///
/// An empty filter means every key. A filter containing `*` is handed to the store as a
/// wildcard pattern; anything else is a case-insensitive substring of the key or of its
/// label, because that is what someone typing into a search box means by it, and the label
/// is what the editor shows.
pub fn rows(config: &Config, filter: &str) -> Vec<SettingRow> {
    let filter = filter.trim().to_lowercase();
    let mut keys = if filter.contains('*') {
        config.find(&filter)
    } else {
        config.find("*")
    };
    keys.retain(|key| !HIDDEN.contains(&key.as_str()));
    keys.sort();

    let substring = !filter.is_empty() && !filter.contains('*');
    keys.into_iter()
        .filter_map(|key| {
            let info = config.get_info(&key)?;
            let current = config.get(&key).ok().flatten().unwrap_or_else(|| info.default.clone());
            Some(SettingRow { info, current })
        })
        .filter(|row| {
            !substring
                || row.info.key.to_lowercase().contains(&filter)
                || row.info.label.as_ref().is_some_and(|l| l.to_lowercase().contains(&filter))
        })
        .collect()
}

/// Parse `text` into a `Setting` of the same variant as `template`.
///
/// A settings editor hands back text — from an entry, a dropdown or a number field — and
/// the store wants a typed value. The type comes from the schema's default rather than
/// from what the text looks like, so `net.port = "8080"` stays an integer and a string
/// setting that happens to read `true` stays a string.
pub fn parse_like(template: &Setting, text: &str) -> Setting {
    let text = text.trim();
    match template {
        Setting::Bool(_) => Setting::Bool(matches!(text.to_lowercase().as_str(), "true" | "1" | "yes" | "on")),
        Setting::UInt(_) => Setting::UInt(text.parse().unwrap_or(0)),
        Setting::SInt(_) => Setting::SInt(text.parse().unwrap_or(0)),
        Setting::Float(_) => Setting::Float(text.parse().unwrap_or(0.0)),
        Setting::String(_) => Setting::String(text.to_string()),
        Setting::Map(_) => Setting::Map(text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()),
    }
}

/// Store `value` under `key`, or remove the override when it equals the default.
///
/// Returns false when the key is unknown, the value is outside the key's constraint, the
/// engine could not use it ([`problem`]), or the store refused the write — all of which an
/// editor should show rather than pretend the edit landed.
pub fn set(config: &Config, key: &str, value: Setting) -> bool {
    let Some(info) = config.get_info(key) else {
        return false;
    };
    if let Some(constraint) = &info.constraint {
        if !constraint.allows(&value) {
            log::warn!("settings: {key} rejected: {value} is not {constraint}");
            return false;
        }
    }
    if let Some(problem) = settings_dns::problem(config, key, &value) {
        log::warn!("settings: {key} rejected: {problem}");
        return false;
    }

    let result = if value == info.default {
        config.remove(key)
    } else {
        config.set(key, value)
    };
    if let Err(e) = result {
        log::warn!("settings: writing {key} failed: {e:?}");
        return false;
    }
    true
}

/// What the engine says is wrong with `text` as the value of `key`, for an editor to show
/// while it is typed. Only the `dns.*` settings have such a check; what the schema's
/// constraint refuses is not reported here.
pub fn problem(config: &Config, key: &str, text: &str) -> Option<String> {
    let info = config.get_info(key)?;
    settings_dns::problem(config, key, &parse_like(&info.default, text))
}

/// Store the text form of a value, typed by the key's schema. What an editor's text box,
/// dropdown or number field commits.
///
/// Text that is no number for a number key is refused, not stored as the 0 `parse_like`
/// falls back to: a typo in a port is no reason to set it to 0. A byte size takes a unit
/// (`10MB`, `10 MiB`, `1gb`) as well as a plain number of bytes.
pub fn set_text(config: &Config, key: &str, text: &str) -> bool {
    let Some(info) = config.get_info(key) else {
        return false;
    };
    let text = text.trim();
    if info.kind == Some(SettingKind::Size) {
        let Some(bytes) = parse_size(text).and_then(|b| usize::try_from(b).ok()) else {
            log::warn!("settings: {key} rejected: {text:?} is not a size");
            return false;
        };
        return set(config, key, Setting::UInt(bytes));
    }
    let number = match info.default {
        Setting::UInt(_) => Some(text.parse::<usize>().is_ok()),
        Setting::SInt(_) => Some(text.parse::<isize>().is_ok()),
        // `NaN` and `inf` parse, but no setting means either.
        Setting::Float(_) => Some(text.parse::<f64>().is_ok_and(f64::is_finite)),
        _ => None,
    };
    if number == Some(false) {
        log::warn!("settings: {key} rejected: {text:?} is not a number");
        return false;
    }
    set(config, key, parse_like(&info.default, text))
}

/// The font family and size in CSS px a preview of `key` shows, for the
/// `useragent.fonts.*` keys. A family key previews its own family at the default size; any
/// other font key previews the standard family at the default size times the scale, raised
/// to the minimum size when one is set.
pub fn font_preview(config: &Config, key: &str) -> Option<(String, f64)> {
    let rest = key.strip_prefix("useragent.fonts.")?;
    let value = |key: &str| {
        let info = config.get_info(key)?;
        Some(config.get(key).ok().flatten().unwrap_or(info.default))
    };
    let family = |key: &str| value(key).map(|v| v.value_string()).unwrap_or_default();
    let size = value("useragent.fonts.default_size").map_or(16.0, |v| v.to_float());

    if rest.starts_with("family.") {
        return Some((family(key), size));
    }
    let scale = value("useragent.fonts.scale").map_or(1.0, |v| v.to_float());
    let minimum = value("useragent.fonts.minimum_size").map_or(0.0, |v| v.to_float());
    Some((family("useragent.fonts.family.standard"), (size * scale).max(minimum)))
}

/// Put a key back to its default, which means forgetting the override entirely.
pub fn reset(config: &Config, key: &str) -> bool {
    let Some(info) = config.get_info(key) else {
        return false;
    };
    set(config, key, info.default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_becomes_the_type_the_schema_asked_for() {
        assert_eq!(parse_like(&Setting::UInt(0), "8080"), Setting::UInt(8080));
        // A string setting whose text happens to read like a boolean stays a string.
        assert_eq!(parse_like(&Setting::String(String::new()), "true"), Setting::String("true".into()));
        assert_eq!(parse_like(&Setting::Bool(false), "yes"), Setting::Bool(true));
        assert_eq!(
            parse_like(&Setting::Map(vec![]), "left, right"),
            Setting::Map(vec!["left".into(), "right".into()])
        );
    }

    #[test]
    fn a_typo_in_a_number_is_refused_rather_than_stored_as_zero() {
        let config = Config::new(vec![SettingInfo::new("net.port", "", Setting::UInt(8080))]);
        assert!(set_text(&config, "net.port", " 9090 "));
        assert_eq!(config.get("net.port").unwrap(), Some(Setting::UInt(9090)));

        assert!(!set_text(&config, "net.port", "90x0"));
        assert_eq!(config.get("net.port").unwrap(), Some(Setting::UInt(9090)), "left as it was");
    }

    #[test]
    fn a_float_must_be_a_finite_number() {
        let config = Config::new(vec![SettingInfo::new("ui.scale", "", Setting::Float(1.0))]);
        assert!(set_text(&config, "ui.scale", "1.5"));
        for text in ["NaN", "inf", "-infinity"] {
            assert!(!set_text(&config, "ui.scale", text), "{text} refused");
        }
        assert_eq!(config.get("ui.scale").unwrap(), Some(Setting::Float(1.5)));
    }

    #[test]
    fn hidden_keys_are_not_listed() {
        let info = |key: &str| SettingInfo::new(key, "", Setting::Bool(false));
        let config = Config::new(vec![
            info("useragent.content.plugins_enabled"),
            info("useragent.content.images_enabled"),
        ]);

        let keys: Vec<_> = rows(&config, "").into_iter().map(|r| r.info.key).collect();
        assert_eq!(keys, ["useragent.content.images_enabled"]);
        assert!(rows(&config, "plugins").is_empty());
    }

    #[test]
    fn every_hidden_key_is_an_engine_setting() {
        // A renamed key would quietly put its switch back in every editor.
        let config = gosub_engine::default_settings();
        for key in HIDDEN {
            assert!(config.get_info(key).is_some(), "{key} is not in the engine's schema");
        }
    }

    #[test]
    fn the_editor_answers_to_both_url_forms_and_nothing_else() {
        let url = |s: &str| url::Url::parse(s).unwrap();
        assert!(is_editor_url(&url("gosub://config")));
        assert!(is_editor_url(&url("about:config")));
        assert!(!is_editor_url(&url("gosub://home")));
        assert!(!is_editor_url(&url("https://config/")));
    }

    fn row(info: SettingInfo) -> SettingRow {
        let current = info.default.clone();
        SettingRow { info, current }
    }

    #[test]
    fn a_size_takes_a_unit_and_shows_in_one() {
        let config = Config::new(vec![SettingInfo {
            kind: Some(SettingKind::Size),
            ..SettingInfo::new("net.max_bytes", "", Setting::UInt(1024))
        }]);
        for (text, bytes) in [
            ("1024", 1024),
            ("10MB", 10_000_000),
            ("10 MiB", 10 << 20),
            ("1gb", 1_000_000_000),
            ("1.5 KiB", 1536),
        ] {
            assert!(set_text(&config, "net.max_bytes", text), "{text} taken");
            assert_eq!(config.get("net.max_bytes").unwrap(), Some(Setting::UInt(bytes)), "{text}");

            // What the field shows reads back to the same number.
            let shown = rows(&config, "").remove(0).value_text();
            assert!(set_text(&config, "net.max_bytes", &shown), "{shown} taken");
            assert_eq!(config.get("net.max_bytes").unwrap(), Some(Setting::UInt(bytes)), "{shown}");
        }
        assert_eq!(rows(&config, "").remove(0).value_text(), "1536 B", "no fractions");
        assert!(set_text(&config, "net.max_bytes", "10485760"));
        assert_eq!(rows(&config, "").remove(0).value_text(), "10 MiB");
    }

    #[test]
    fn a_size_that_will_not_parse_is_refused() {
        let config = Config::new(vec![SettingInfo {
            kind: Some(SettingKind::Size),
            ..SettingInfo::new("net.max_bytes", "", Setting::UInt(1024))
        }]);
        assert!(set_text(&config, "net.max_bytes", "2 KB"));
        for text in ["", "ten MB", "10 XB", "-5", "10 MB extra"] {
            assert!(!set_text(&config, "net.max_bytes", text), "{text:?} refused");
        }
        assert_eq!(config.get("net.max_bytes").unwrap(), Some(Setting::UInt(2000)), "left as it was");
    }

    #[test]
    fn the_type_is_the_kind_before_the_value_type() {
        let config = gosub_engine::default_settings();
        assert_eq!(rows(&config, "useragent.fonts.scale").remove(0).type_name(), "float");
        let size = row(SettingInfo {
            kind: Some(SettingKind::Size),
            ..SettingInfo::new("net.max_bytes", "", Setting::UInt(1024))
        });
        assert_eq!(size.type_name(), "size");
    }

    #[test]
    fn the_font_preview_follows_size_scale_minimum_and_family() {
        let config = gosub_engine::default_settings();
        assert_eq!(font_preview(&config, "net.http.max_redirects"), None);

        assert!(set(&config, "useragent.fonts.default_size", Setting::UInt(20)));
        assert!(set(&config, "useragent.fonts.scale", Setting::Float(1.5)));
        assert!(set(&config, "useragent.fonts.family.standard", Setting::String("serif".into())));
        assert_eq!(font_preview(&config, "useragent.fonts.scale"), Some(("serif".into(), 30.0)));

        assert!(set(&config, "useragent.fonts.minimum_size", Setting::UInt(40)));
        assert_eq!(font_preview(&config, "useragent.fonts.default_size"), Some(("serif".into(), 40.0)));

        // A family key shows that family, unscaled.
        let (family, size) = font_preview(&config, "useragent.fonts.family.monospace").unwrap();
        assert_eq!((family.as_str(), size), ("monospace", 20.0));
    }

    #[test]
    fn a_number_without_a_kind_shows_as_a_number() {
        let row = row(SettingInfo::new("dns.cache.max_entries", "", Setting::UInt(1048576)));
        assert_eq!(row.value_text(), "1048576");
    }

    #[test]
    fn choices_read_by_their_label_and_describe_themselves() {
        let config = gosub_engine::default_settings();
        let row = rows(&config, "useragent.colorpicker.details").remove(0);
        assert_eq!(row.choices().unwrap(), ["full", "nocss", "packed"]);
        assert_eq!(row.choice_label("nocss"), "No CSS list");
        assert!(row.choice_description("nocss").unwrap().contains("named colours"));

        // A choice without a label reads as its value.
        let row = rows(&config, "renderer.font.antialias").remove(0);
        assert_eq!(row.choice_label("subpixel"), "subpixel");
        assert_eq!(row.choice_description("subpixel"), None);
    }

    #[test]
    fn a_list_of_numbers_is_a_choice_not_a_range() {
        let config = gosub_engine::default_settings();
        let row = rows(&config, "renderer.gpu.msaa_samples").remove(0);
        assert_eq!(row.choices().unwrap(), ["1", "2", "4", "8"]);
        assert_eq!(row.int_bounds(), None);
        assert!(set_text(&config, "renderer.gpu.msaa_samples", "4"));
        assert!(!set_text(&config, "renderer.gpu.msaa_samples", "3"));
    }

    #[test]
    fn number_bounds_come_from_the_schema() {
        let config = gosub_engine::default_settings();
        assert_eq!(rows(&config, "useragent.tab.max_opened").remove(0).int_bounds(), Some((-1, 9999)));
        let scale = rows(&config, "useragent.fonts.scale").remove(0);
        assert_eq!(scale.float_bounds(), Some((0.25, 10.0)));
        assert_eq!(scale.int_bounds(), None);
    }

    #[test]
    fn the_restart_marker_is_the_schemas_not_the_keys_prefix() {
        let config = gosub_engine::default_settings();
        let restart = |key: &str| rows(&config, key).remove(0).needs_restart();
        assert!(restart("net.timeout.connect_secs"));
        // `net.*`, yet applied at once.
        assert!(!restart("net.http.max_redirects"));
        assert!(!restart("dns.remote.retries"));
    }

    #[test]
    fn a_row_is_titled_by_its_label_and_names_its_special_values() {
        let config = gosub_engine::default_settings();
        let row = rows(&config, "useragent.fonts.minimum_size").remove(0);
        assert_eq!(row.title(), "Minimum size");
        assert_eq!(row.info.unit.as_deref(), Some("px"));
        assert_eq!(row.special_name(), Some("off"), "0 is off");

        let bare = self::row(SettingInfo::new("x.y", "", Setting::UInt(0)));
        assert_eq!(bare.title(), "x.y");
        assert_eq!(bare.special_name(), None);
    }

    #[test]
    fn search_finds_a_setting_by_its_label() {
        let config = gosub_engine::default_settings();
        let keys: Vec<_> = rows(&config, "frame-rate").into_iter().map(|r| r.info.key).collect();
        assert_eq!(keys, ["renderer.target_fps"]);
    }

    #[test]
    fn a_color_is_stored_with_its_alpha() {
        assert_eq!(color_text([0xff, 0x80, 0x00, 0xff]), "#ff8000ff");
        assert_eq!(parse_color(&color_text([1, 2, 3, 4])), Some([1, 2, 3, 4]));
    }

    #[test]
    fn a_number_that_will_not_parse_does_not_become_a_string() {
        // The alternative -- falling back to Setting::String -- would put a value of the
        // wrong type in the store, and every later read would log "setting is not an
        // integer" rather than fail here where the typing went wrong.
        assert_eq!(parse_like(&Setting::SInt(0), "not a number"), Setting::SInt(0));
    }
}
