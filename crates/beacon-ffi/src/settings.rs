//! The engine's settings store, over the C ABI.
//!
//! `gosub://config` is a page under GTK because GTK can put widgets in a tab; a Mac shell
//! wants a Preferences window instead, and neither is the browser's business. So the ABI
//! hands over rows -- key, description, type, current value, default, constraint, and the
//! schema's label, unit, kind, choice labels and restart flag -- and the shell decides what
//! a boolean or a bounded number looks like on its platform.
//!
//! Snapshot then read by index, like every other list here. The rules about what a write
//! means (typing text into a value of the key's own type; setting a key to its default
//! removing the override rather than storing a copy) live in `beacon_core::settings`,
//! shared with the GTK page.

use std::ffi::c_char;

use beacon_core::settings::{self, SettingKind};
use beacon_core::settings_dns::{self, Chosen, Provider};
use gosub_engine::{Config, Constraint, Setting};

use crate::{to_c_string, to_str, BeaconBrowser};

/// What kind of value a setting holds, so a shell can pick an editor for it.
#[repr(u32)]
#[derive(Clone, Copy)]
pub enum BeaconSettingType {
    Bool = 0,
    Int = 1,
    Uint = 2,
    Float = 3,
    String = 4,
    /// A comma-separated list, edited as text.
    Map = 5,
}

/// What a setting's value means beyond its type, so a shell can pick a fitting editor.
#[repr(u32)]
#[derive(Clone, Copy)]
pub enum BeaconSettingKind {
    /// Nothing more than its type says.
    None = 0,
    /// A string `#rrggbb` or `#rrggbbaa`: a color picker.
    Color = 1,
    /// An unsigned number of bytes, shown and typed with a unit (`10 MiB`).
    Size = 2,
}

fn type_of(setting: &Setting) -> BeaconSettingType {
    match setting {
        Setting::Bool(_) => BeaconSettingType::Bool,
        Setting::SInt(_) => BeaconSettingType::Int,
        Setting::UInt(_) => BeaconSettingType::Uint,
        Setting::Float(_) => BeaconSettingType::Float,
        Setting::String(_) => BeaconSettingType::String,
        Setting::Map(_) => BeaconSettingType::Map,
    }
}

fn or_null(text: Option<String>) -> *mut c_char {
    text.map_or(std::ptr::null_mut(), |text| to_c_string(&text))
}

/// Snapshot the settings whose key matches `filter`, sorted, and return how many.
///
/// An empty or NULL filter means every setting. A filter containing `*` is a wildcard
/// pattern; anything else is a case-insensitive substring, which is what someone typing
/// into a search field means.
///
/// # Safety
/// `browser` must be a live handle; `filter` NUL-terminated or NULL.
#[no_mangle]
pub unsafe extern "C" fn beacon_settings_snapshot(browser: *mut BeaconBrowser, filter: *const c_char) -> usize {
    let b = browser!(browser, 0);
    let filter = to_str(filter).unwrap_or("");
    b.settings = settings::rows(b.engine.settings(), filter);
    b.settings.len()
}

macro_rules! setting_string {
    ($name:ident, $doc:literal, |$row:ident| $value:expr) => {
        #[doc = $doc]
        ///
        /// Free with [`crate::beacon_string_free`]; NULL when out of range or absent.
        ///
        /// # Safety
        /// `browser` must be a live handle from [`crate::beacon_new`].
        #[no_mangle]
        pub unsafe extern "C" fn $name(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
            let b = browser!(browser, std::ptr::null_mut());
            let Some($row) = b.settings.get(index) else {
                return std::ptr::null_mut();
            };
            match $value {
                Some(value) => to_c_string(&value),
                None => std::ptr::null_mut(),
            }
        }
    };
}

setting_string!(beacon_setting_key, "The setting's key, in dot notation.", |row| Some(
    row.info.key.clone()
));
setting_string!(
    beacon_setting_description,
    "What the setting does, from the engine's own schema.",
    |row| Some(row.info.description.clone())
);
setting_string!(
    beacon_setting_value,
    "The value in force, as text — the stored override, or the default when there is none.",
    |row| Some(row.current.value_string())
);
setting_string!(beacon_setting_default, "The schema's default, as text.", |row| Some(
    row.info.default.value_string()
));
setting_string!(
    beacon_setting_label,
    "A short title for the setting (`Default size`). NULL when it has none; show the key then.",
    |row| row.info.label.clone()
);
setting_string!(
    beacon_setting_unit,
    "The unit of a number (`px`, `ms`, `s`), to show next to its value. NULL when it has none.",
    |row| row.info.unit.clone()
);
setting_string!(
    beacon_setting_value_text,
    "The value in force as an editor shows it: a byte size as `10 MiB`, anything else as [`beacon_setting_value`]. [`beacon_setting_set`] reads either back.",
    |row| Some(row.value_text())
);
setting_string!(
    beacon_setting_value_name,
    "The name of the value in force when it has a special meaning (`off` for a 0 minimum font size). NULL when it has none.",
    |row| row.special_name().map(str::to_string)
);
setting_string!(
    beacon_setting_constraint,
    "The values this setting will accept, in one line (`left | right`, `-1 | 0-9999`). NULL when it takes anything of its type.",
    |row| row.constraint()
);

/// What kind of value the setting holds. `BEACON_SETTING_STRING` for an unknown index,
/// which is the type that accepts anything.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_type(browser: *mut BeaconBrowser, index: usize) -> BeaconSettingType {
    let b = browser!(browser, BeaconSettingType::String);
    match b.settings.get(index) {
        Some(row) => type_of(&row.info.default),
        None => BeaconSettingType::String,
    }
}

/// What the setting's value means beyond its type. `BEACON_SETTING_KIND_NONE` for an
/// unknown index.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_kind(browser: *mut BeaconBrowser, index: usize) -> BeaconSettingKind {
    let b = browser!(browser, BeaconSettingKind::None);
    match b.settings.get(index).and_then(|row| row.info.kind) {
        Some(SettingKind::Color) => BeaconSettingKind::Color,
        Some(SettingKind::Size) => BeaconSettingKind::Size,
        None => BeaconSettingKind::None,
    }
}

/// Whether a change to this setting shows only after a restart: the engine reads it once.
/// What an editor marks next to it.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_needs_restart(browser: *mut BeaconBrowser, index: usize) -> bool {
    let b = browser!(browser, false);
    b.settings.get(index).is_some_and(|row| row.needs_restart())
}

/// Whether this setting has been changed from its default — what an editor marks, and what
/// decides whether a reset control does anything.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_is_modified(browser: *mut BeaconBrowser, index: usize) -> bool {
    let b = browser!(browser, false);
    b.settings.get(index).is_some_and(|row| row.is_modified())
}

/// How many literal choices the setting is restricted to, or 0 when it is unconstrained or
/// constrained by range instead. A shell with a non-zero count should offer a popup rather
/// than a text field, numbers included: a setting that takes `1,2,4,8` has choices, not a
/// range.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_choice_count(browser: *mut BeaconBrowser, index: usize) -> usize {
    let b = browser!(browser, 0);
    match b.settings.get(index).and_then(|row| row.info.constraint.as_ref()) {
        Some(Constraint::Enum(values)) => values.len(),
        _ => 0,
    }
}

/// Choice `choice` of a constrained setting. Free with [`crate::beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_choice(browser: *mut BeaconBrowser, index: usize, choice: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.settings.get(index).and_then(|row| row.info.constraint.as_ref()) {
        Some(Constraint::Enum(values)) => match values.get(choice) {
            Some(value) => to_c_string(value),
            None => std::ptr::null_mut(),
        },
        _ => std::ptr::null_mut(),
    }
}

/// What choice `choice` reads as: its label (`No CSS list`), or its value when it has none.
/// What a popup shows; [`beacon_setting_choice`] is what [`beacon_setting_set`] takes.
/// Free with [`crate::beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_choice_label(browser: *mut BeaconBrowser, index: usize, choice: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    let Some(row) = b.settings.get(index) else {
        return std::ptr::null_mut();
    };
    match row.choices().and_then(|values| values.get(choice)) {
        Some(value) => to_c_string(row.choice_label(value)),
        None => std::ptr::null_mut(),
    }
}

/// What picking choice `choice` does, or NULL when the schema does not say. Free with
/// [`crate::beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_choice_description(browser: *mut BeaconBrowser, index: usize, choice: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    let Some(row) = b.settings.get(index) else {
        return std::ptr::null_mut();
    };
    match row
        .choices()
        .and_then(|values| values.get(choice))
        .and_then(|value| row.choice_description(value))
    {
        Some(description) => to_c_string(description),
        None => std::ptr::null_mut(),
    }
}

/// The bounds of a numeric setting, written into `lo` and `hi`. False when the setting is
/// not range-constrained, leaving both untouched — a stepper should then use whatever its
/// platform's default bounds are.
///
/// The widest range when the schema lists several: a setting allowing `-1` or `0-9999`
/// means one thing to a validator and another to a stepper, and the stepper's job is to
/// reach every allowed value.
///
/// # Safety
/// `browser` must be a live handle; `lo` and `hi` must point at `int64_t`s.
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_range(browser: *mut BeaconBrowser, index: usize, lo: *mut i64, hi: *mut i64) -> bool {
    let b = browser!(browser, false);
    if lo.is_null() || hi.is_null() {
        return false;
    }
    let Some((low, high)) = b.settings.get(index).and_then(|row| row.int_bounds()) else {
        return false;
    };
    unsafe {
        std::ptr::write(lo, low);
        std::ptr::write(hi, high);
    }
    true
}

/// The bounds of a float setting, written into `lo` and `hi`; [`beacon_setting_range`] for
/// a setting of type `BEACON_SETTING_FLOAT`. False when it is not range-constrained,
/// leaving both untouched.
///
/// # Safety
/// `browser` must be a live handle; `lo` and `hi` must point at `double`s.
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_float_range(browser: *mut BeaconBrowser, index: usize, lo: *mut f64, hi: *mut f64) -> bool {
    let b = browser!(browser, false);
    if lo.is_null() || hi.is_null() {
        return false;
    }
    let Some((low, high)) = b.settings.get(index).and_then(|row| row.float_bounds()) else {
        return false;
    };
    unsafe {
        std::ptr::write(lo, low);
        std::ptr::write(hi, high);
    }
    true
}

/// Write `value` to `key`, typed by the key's own schema: `"true"`, `"8080"`, `"left"`, and
/// for a byte size a unit as well (`"10 MiB"`, `"1gb"`).
///
/// False when the key is unknown, the value is outside its constraint, the engine cannot
/// use it (a `dns.*` value), or the store refused the write — a shell should put the editor
/// back rather than assume it landed.
/// Writing the default removes the override, so the stored profile only holds real changes.
///
/// Some settings are read once (see [`beacon_setting_needs_restart`]), so a write to them
/// only takes effect after a restart. That is the engine's behaviour, not this call's.
///
/// # Safety
/// `browser` must be a live handle; `key` and `value` NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_set(browser: *mut BeaconBrowser, key: *const c_char, value: *const c_char) -> bool {
    let b = browser!(browser, false);
    let (Some(key), Some(value)) = (to_str(key), to_str(value)) else {
        return false;
    };
    settings::set_text(b.engine.settings(), key, value)
}

/// Put `key` back to its default, which means forgetting the override entirely.
///
/// # Safety
/// `browser` must be a live handle; `key` NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_reset(browser: *mut BeaconBrowser, key: *const c_char) -> bool {
    let b = browser!(browser, false);
    let Some(key) = to_str(key) else { return false };
    settings::reset(b.engine.settings(), key)
}

/// Why an editor greys the setting out: the chosen DNS mode does not use it. NULL when it is
/// used. Keep its value readable: it is in force again once the mode is.
///
/// Free with [`crate::beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_unused(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    let Some(row) = b.settings.get(index) else {
        return std::ptr::null_mut();
    };
    or_null(settings_dns::unused(b.engine.settings(), &row.info.key))
}

/// What the engine says is wrong with `text` as the value of `key`, to show while it is
/// typed. NULL when it finds nothing. Only the `dns.*` settings have such a check, and it
/// does not cover the setting's constraint: [`beacon_setting_set`] decides.
///
/// Free with [`crate::beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle; `key` and `text` NUL-terminated or NULL.
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_problem(browser: *mut BeaconBrowser, key: *const c_char, text: *const c_char) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    let (Some(key), Some(text)) = (to_str(key), to_str(text)) else {
        return std::ptr::null_mut();
    };
    or_null(settings::problem(b.engine.settings(), key, text))
}

/// How many DNS providers to offer with this setting. 0 for every setting but the DNS mode,
/// and for that one too while the mode takes no provider.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_setting_provider_count(browser: *mut BeaconBrowser, index: usize) -> usize {
    let b = browser!(browser, 0);
    match b.settings.get(index) {
        Some(row) => provider_count(b.engine.settings(), &row.info.key),
        None => 0,
    }
}

fn provider_count(config: &Config, key: &str) -> usize {
    if key == settings_dns::MODE && settings_dns::takes_provider(config) {
        settings_dns::PROVIDERS.len()
    } else {
        0
    }
}

macro_rules! provider_string {
    ($name:ident, $doc:literal, |$provider:ident| $value:expr) => {
        #[doc = $doc]
        ///
        /// Free with [`crate::beacon_string_free`]; NULL when out of range.
        ///
        /// # Safety
        /// `browser` must be a live handle from [`crate::beacon_new`].
        #[no_mangle]
        pub unsafe extern "C" fn $name(browser: *mut BeaconBrowser, provider: usize) -> *mut c_char {
            let _ = browser!(browser, std::ptr::null_mut());
            match settings_dns::PROVIDERS.get(provider) {
                Some($provider) => to_c_string($value),
                None => std::ptr::null_mut(),
            }
        }
    };
}

provider_string!(beacon_dns_provider_name, "The name of DNS provider `provider`.", |p| p.name);
provider_string!(
    beacon_dns_provider_about,
    "What someone choosing the provider should know about its answers.",
    |p| p.about
);
provider_string!(
    beacon_dns_provider_privacy_policy,
    "The address of the provider's privacy policy, for a link.",
    |p| p.privacy_policy
);

/// Whether the chosen DNS mode asks this provider. False for all of them while no server is
/// set, or one of the user's own.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_provider_is_used(browser: *mut BeaconBrowser, provider: usize) -> bool {
    let b = browser!(browser, false);
    settings_dns::PROVIDERS
        .get(provider)
        .is_some_and(|provider| is_used(b.engine.settings(), provider))
}

fn is_used(config: &Config, provider: &Provider) -> bool {
    matches!(settings_dns::chosen(config), Chosen::Provider(used) if used == provider)
}

/// Whether the chosen DNS mode asks a server that is no provider's.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_server_is_custom(browser: *mut BeaconBrowser) -> bool {
    let b = browser!(browser, false);
    settings_dns::chosen(b.engine.settings()) == Chosen::Custom
}

/// Point DNS at a provider: its server for both modes that take one, and its addresses.
/// Read the settings again after it. False when there is no such provider, the chosen mode
/// takes none, or the store refused a value.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_provider_use(browser: *mut BeaconBrowser, provider: usize) -> bool {
    let b = browser!(browser, false);
    settings_dns::PROVIDERS
        .get(provider)
        .is_some_and(|provider| settings_dns::use_provider(b.engine.settings(), provider))
}

/// The page a new tab opens on: `useragent.general.homepage`, or `gosub://home` when it is
/// unset. Free with [`crate::beacon_string_free`].
///
/// Asked for rather than hard-coded in the shell, so the setting means the same thing in
/// every frontend.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_homepage(browser: *mut BeaconBrowser) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    let homepage = b.engine.settings().get_string("useragent.general.homepage");
    to_c_string(if homepage.is_empty() { "gosub://home" } else { &homepage })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::beacon_string_free;
    use std::ffi::{CStr, CString};

    #[test]
    fn providers_are_offered_at_the_mode_that_takes_one() {
        let config = gosub_engine::default_settings();
        for (mode, offered) in [
            ("system", 0),
            ("nameservers", 0),
            ("doh", settings_dns::PROVIDERS.len()),
            ("dot", settings_dns::PROVIDERS.len()),
        ] {
            assert!(settings::set_text(&config, settings_dns::MODE, mode));
            assert_eq!(provider_count(&config, settings_dns::MODE), offered, "{mode}");
            assert_eq!(provider_count(&config, "dns.remote.doh.url"), 0, "{mode}");
        }
    }

    #[test]
    fn one_provider_at_most_is_used() {
        let config = gosub_engine::default_settings();
        assert!(settings::set_text(&config, settings_dns::MODE, "doh"));
        let used = || settings_dns::PROVIDERS.iter().filter(|p| is_used(&config, p)).count();
        assert_eq!(used(), 0);
        assert!(settings_dns::use_provider(&config, &settings_dns::PROVIDERS[1]));
        assert!(is_used(&config, &settings_dns::PROVIDERS[1]));
        assert_eq!(used(), 1);
        assert!(settings::set_text(&config, "dns.remote.doh.url", "https://dns.example/q"));
        assert_eq!(used(), 0);
    }

    #[test]
    fn an_absent_text_is_null_and_a_present_one_the_callers() {
        assert!(or_null(None).is_null());
        let text = or_null(Some("wrong".into()));
        // SAFETY: `text` is a string this library handed out, freed once.
        unsafe {
            assert_eq!(CStr::from_ptr(text).to_str(), Ok("wrong"));
            beacon_string_free(text);
        }
    }

    #[test]
    fn no_browser_is_answered_with_nothing() {
        let none = std::ptr::null_mut();
        let text = CString::new("dns.mode").unwrap();
        // SAFETY: every one of them takes a NULL browser.
        unsafe {
            assert!(beacon_setting_unused(none, 0).is_null());
            assert!(beacon_setting_problem(none, text.as_ptr(), text.as_ptr()).is_null());
            assert_eq!(beacon_setting_provider_count(none, 0), 0);
            assert!(beacon_dns_provider_name(none, 0).is_null());
            assert!(beacon_dns_provider_about(none, 0).is_null());
            assert!(beacon_dns_provider_privacy_policy(none, 0).is_null());
            assert!(!beacon_dns_provider_is_used(none, 0));
            assert!(!beacon_dns_server_is_custom(none));
            assert!(!beacon_dns_provider_use(none, 0));
        }
    }
}
