//! What a settings editor knows about the `dns.*` settings beyond their schema: which of
//! them the chosen mode uses, what the engine says is wrong with a value, and the servers of
//! known DNS providers.

use gosub_dns::DnsConfig;
use gosub_engine::{Config, Setting};

use crate::settings;

/// The setting that says which of the others are used. An editor offers [`PROVIDERS`] here.
pub const MODE: &str = "dns.mode";
const DOH_URL: &str = "dns.remote.doh.url";
const DOT_SERVER: &str = "dns.remote.dot.server";
const BOOTSTRAP: &str = "dns.remote.bootstrap";
const NAMESERVERS: &str = "dns.remote.nameservers";
const HOSTS_FILE: &str = "dns.remote.use_hosts_file";
const TABLE: &str = "dns.local.table";
const TABLE_ENABLED: &str = "dns.local.enabled";

/// A DNS provider an editor offers for the `doh` and `dot` modes.
#[derive(Debug, PartialEq, Eq)]
pub struct Provider {
    pub name: &'static str,
    /// What someone choosing should know about its answers.
    pub about: &'static str,
    /// The address of its privacy policy for the resolver.
    pub privacy_policy: &'static str,
    doh_url: &'static str,
    dot_server: &'static str,
    addresses: &'static [&'static str],
}

/// The providers, in alphabetical order, so the order is no ranking. The values come from
/// each provider's own documentation.
pub const PROVIDERS: &[Provider] = &[
    Provider {
        name: "Cloudflare",
        about: "Answers without filtering.",
        privacy_policy: "https://developers.cloudflare.com/1.1.1.1/privacy/public-dns-resolver/",
        doh_url: "https://cloudflare-dns.com/dns-query",
        dot_server: "one.one.one.one",
        addresses: &["1.1.1.1", "1.0.0.1", "2606:4700:4700::1111", "2606:4700:4700::1001"],
    },
    Provider {
        name: "Quad9",
        about: "Blocks domains known to be malicious.",
        privacy_policy: "https://quad9.net/privacy/policy/",
        doh_url: "https://dns.quad9.net/dns-query",
        dot_server: "dns.quad9.net",
        addresses: &["9.9.9.9", "149.112.112.112", "2620:fe::fe", "2620:fe::9"],
    },
];

/// Whose server the chosen mode asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chosen {
    /// No server is set.
    None,
    Provider(&'static Provider),
    /// A server or addresses that are no provider's.
    Custom,
}

fn value(config: &Config, key: &str) -> Option<Setting> {
    let info = config.get_info(key)?;
    Some(config.get(key).ok().flatten().unwrap_or(info.default))
}

fn text(config: &Config, key: &str) -> String {
    value(config, key).map(|v| v.value_string()).unwrap_or_default()
}

/// Whether `mode` uses the setting `key`. A key outside `dns.remote.*` is used in every mode.
fn mode_uses(mode: &str, key: &str) -> bool {
    match key {
        NAMESERVERS => mode == "nameservers",
        DOH_URL => mode == "doh",
        DOT_SERVER => mode == "dot",
        BOOTSTRAP | "dns.remote.fallback" => matches!(mode, "doh" | "dot"),
        _ if key.starts_with("dns.remote.") => mode != "system",
        _ => true,
    }
}

/// Why an editor greys out `key`: the chosen DNS mode does not use it. `None` when it does.
pub fn unused(config: &Config, key: &str) -> Option<String> {
    if !key.starts_with("dns.remote.") {
        return None;
    }
    let mode = text(config, MODE);
    if mode_uses(&mode, key) {
        return None;
    }
    let info = config.get_info(MODE)?;
    let label = info.choice(&mode).and_then(|c| c.label.as_deref()).unwrap_or(&mode);
    Some(format!("Not used while the DNS resolver is {label}."))
}

/// A mode that uses `key`, for the settings whose value the engine can find wrong.
fn checked_in(key: &str) -> Option<&'static str> {
    match key {
        DOH_URL | BOOTSTRAP => Some("doh"),
        DOT_SERVER => Some("dot"),
        NAMESERVERS => Some("nameservers"),
        TABLE => Some("system"),
        _ => None,
    }
}

/// Whether [`settings::problem`] can say anything about `key`.
pub fn checked(key: &str) -> bool {
    checked_in(key).is_some()
}

/// What the engine says is wrong with `new` as the value of `key`, in whichever mode uses it.
///
/// An empty value is never wrong here: it is the default, and a mode that needs a server says
/// so on the page that fails to load. In a list only an entry that was not in it before
/// counts, so a list with two wrong entries can be put right one at a time.
pub(crate) fn problem(config: &Config, key: &str, new: &Setting) -> Option<String> {
    let mode = checked_in(key)?;
    let new = match (new, value(config, key)) {
        (Setting::Map(new), Some(Setting::Map(old))) if new.iter().all(|entry| old.contains(entry)) => return None,
        (new, _) => new.value_string(),
    };
    if new.trim().is_empty() {
        return None;
    }
    let problems = |value: &str| -> Vec<String> {
        let checked = DnsConfig::from_settings(|k| match k {
            MODE => mode.to_string(),
            // Read from disk otherwise, for every letter typed.
            HOSTS_FILE => "false".to_string(),
            // A table can be megabytes, and is no part of another setting's value.
            TABLE if key != TABLE => String::new(),
            // Off, the table is not looked at.
            TABLE_ENABLED => "true".to_string(),
            k if k == key => value.to_string(),
            k => text(config, k),
        });
        // A table entry that cannot be used is left out with a warning, not an error.
        let warnings = checked.warnings().iter().filter(|_| key == TABLE);
        let found = checked.errors().iter().chain(warnings);
        found.filter(|e| e.setting == key).map(|e| e.problem.clone()).collect()
    };
    let found = problems(&new);
    if found.is_empty() || !matches!(value(config, key), Some(Setting::Map(_))) {
        return found.into_iter().next();
    }
    let before = text(config, key);
    // Without nameservers the engine reads the system's from disk.
    let before = if before.is_empty() { Vec::new() } else { problems(&before) };
    found.into_iter().find(|p| !before.contains(p))
}

/// The setting that holds the server of the chosen mode, or `None` in a mode that takes no
/// provider.
fn server_key(config: &Config) -> Option<&'static str> {
    match text(config, MODE).as_str() {
        "doh" => Some(DOH_URL),
        "dot" => Some(DOT_SERVER),
        _ => None,
    }
}

fn server_of(provider: &Provider, key: &str) -> &'static str {
    if key == DOH_URL {
        provider.doh_url
    } else {
        provider.dot_server
    }
}

/// Whether the chosen mode asks a provider's server.
pub fn takes_provider(config: &Config) -> bool {
    server_key(config).is_some()
}

/// Whose server is set for the chosen mode. Its addresses count too, in any order: with
/// another's the server is not reached.
pub fn chosen(config: &Config) -> Chosen {
    let Some(key) = server_key(config) else {
        return Chosen::None;
    };
    let server = text(config, key);
    let mut addresses = match value(config, BOOTSTRAP) {
        Some(Setting::Map(addresses)) => addresses,
        _ => Vec::new(),
    };
    if server.trim().is_empty() {
        return Chosen::None;
    }
    addresses.sort();
    let provider = PROVIDERS.iter().find(|p| {
        let mut own = p.addresses.to_vec();
        own.sort_unstable();
        server_of(p, key) == server && own == addresses
    });
    provider.map_or(Chosen::Custom, Chosen::Provider)
}

/// The settings that point Beacon at `provider`, and their values. Empty in a mode that takes
/// no provider. Both modes' servers are set: they share the addresses, which are of no use
/// with another's server.
pub fn provider_settings(config: &Config, provider: &Provider) -> Vec<(&'static str, Setting)> {
    if !takes_provider(config) {
        return Vec::new();
    }
    let addresses = provider.addresses.iter().map(|a| a.to_string()).collect();
    vec![
        (BOOTSTRAP, Setting::Map(addresses)),
        (DOH_URL, Setting::String(provider.doh_url.to_string())),
        (DOT_SERVER, Setting::String(provider.dot_server.to_string())),
    ]
}

/// Point the chosen mode at `provider`. False when a setting was refused, or the mode takes
/// no provider.
pub fn use_provider(config: &Config, provider: &Provider) -> bool {
    let values = provider_settings(config, provider);
    !values.is_empty() && values.into_iter().all(|(key, value)| settings::set(config, key, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [&str; 4] = ["system", "nameservers", "doh", "dot"];

    fn config(mode: &str) -> Config {
        let config = gosub_engine::default_settings();
        assert!(settings::set_text(&config, MODE, mode));
        config
    }

    #[test]
    fn each_mode_greys_out_what_it_does_not_use() {
        // The modes that use each setting; the rest of dns.* is used in all of them.
        let used: &[(&str, &[&str])] = &[
            (NAMESERVERS, &["nameservers"]),
            (DOH_URL, &["doh"]),
            (DOT_SERVER, &["dot"]),
            (BOOTSTRAP, &["doh", "dot"]),
            ("dns.remote.fallback", &["doh", "dot"]),
            ("dns.remote.timeout", &["nameservers", "doh", "dot"]),
            ("dns.remote.retries", &["nameservers", "doh", "dot"]),
            (HOSTS_FILE, &["nameservers", "doh", "dot"]),
        ];
        for mode in MODES {
            let config = config(mode);
            for key in config.find("*") {
                let modes = used.iter().find(|(k, _)| *k == key).map_or(&MODES[..], |(_, modes)| modes);
                assert_eq!(unused(&config, &key).is_none(), modes.contains(&mode), "{key} in {mode}");
            }
        }
        assert_eq!(
            unused(&config("system"), DOH_URL).unwrap(),
            "Not used while the DNS resolver is System."
        );
    }

    #[test]
    fn the_modes_are_the_engines() {
        let info = gosub_engine::default_settings().get_info(MODE).unwrap();
        let row = settings::SettingRow {
            current: info.default.clone(),
            info,
        };
        assert_eq!(row.choices().unwrap(), MODES);
    }

    #[test]
    fn what_the_engine_cannot_use_is_refused_in_every_mode() {
        for mode in MODES {
            let config = config(mode);
            for (key, good, bad) in [
                (
                    DOH_URL,
                    &["https://dns.example/dns-query", "https://dns.example:8443/q", "https://192.0.2.1/q"][..],
                    &[
                        "http://dns.example/q",
                        "dns.example",
                        "https://",
                        "https://dns.example/q?a=b",
                        "https://me:pw@dns.example/q",
                        "https://[2001:db8::1]/q",
                    ][..],
                ),
                (
                    DOT_SERVER,
                    &["dns.example", "192.0.2.1", "2001:db8::1"],
                    &["https://dns.example", "dns.example:853", "a b"],
                ),
                (
                    BOOTSTRAP,
                    &["192.0.2.1", "192.0.2.1, 2001:db8::1"],
                    &["dns.example", "192.0.2.1:53", "192.0.2.1, 192.0.2"],
                ),
                (
                    NAMESERVERS,
                    &["192.0.2.1", "192.0.2.1:5353, [2001:db8::1]:53"],
                    &["dns.example", "192.0.2.1:0", "192.0.2.1, 192.0.2"],
                ),
                (
                    TABLE,
                    &["a.test=127.0.0.1, a.test=::1", "ads.test=", "*.dev.test=127.0.0.1"],
                    &["a.test", "localhost=127.0.0.1", "a.test=0.0.0.0", "a.test=127.0.0.1, b.test"],
                ),
            ] {
                for bad in bad {
                    assert!(!settings::set_text(&config, key, bad), "{key} = {bad} in {mode}");
                    assert!(!config.is_overridden(key), "{key} = {bad} in {mode}");
                }
                for good in good {
                    assert!(settings::set_text(&config, key, good), "{key} = {good} in {mode}");
                }
                assert!(settings::set_text(&config, key, ""), "{key} cleared in {mode}");
            }
        }
    }

    #[test]
    fn a_list_is_put_right_one_entry_at_a_time() {
        let config = config("doh");
        let list = |entries: &[&str]| Setting::Map(entries.iter().map(|e| e.to_string()).collect());
        // Past the editor, as a store written by hand.
        config.set(BOOTSTRAP, list(&["one", "two", "192.0.2.1"])).unwrap();
        assert!(!settings::set(&config, BOOTSTRAP, list(&["one", "two", "192.0.2.1", "three"])));
        assert!(!settings::set(&config, BOOTSTRAP, list(&["one", "three", "192.0.2.1"])));
        assert!(settings::set(&config, BOOTSTRAP, list(&["192.0.2.1", "two", "one"])));
        assert!(settings::set(&config, BOOTSTRAP, list(&["192.0.2.1", "two", "192.0.2.2"])));
        assert!(settings::set(&config, BOOTSTRAP, list(&["192.0.2.1", "192.0.2.2"])));
    }

    #[test]
    fn a_wrong_url_is_not_replaced_by_another() {
        let config = config("doh");
        config.set(DOH_URL, Setting::String("one".into())).unwrap();
        assert!(!settings::set_text(&config, DOH_URL, "two"));
        assert!(settings::reset(&config, DOH_URL));
    }

    #[test]
    fn a_provider_fills_in_both_servers_and_the_addresses() {
        for (mode, other) in [("doh", "dot"), ("dot", "doh")] {
            for provider in PROVIDERS {
                let config = config(mode);
                assert_eq!(chosen(&config), Chosen::None, "none until one is picked");
                assert!(takes_provider(&config));

                assert!(use_provider(&config, provider));
                assert_eq!(chosen(&config), Chosen::Provider(provider));
                assert_eq!(text(&config, DOH_URL), provider.doh_url);
                assert_eq!(text(&config, DOT_SERVER), provider.dot_server);
                assert_eq!(text(&config, BOOTSTRAP), provider.addresses.join(","));
                let built = DnsConfig::from_settings(|k| text(&config, k));
                assert!(built.errors().is_empty(), "{:?}", built.errors());

                assert!(settings::set_text(&config, MODE, other));
                assert_eq!(chosen(&config), Chosen::Provider(provider), "in the other mode too");
            }
        }
    }

    #[test]
    fn a_provider_picked_in_the_other_mode_leaves_no_mixed_servers() {
        let config = config("doh");
        assert!(use_provider(&config, &PROVIDERS[1]));
        assert!(settings::set_text(&config, MODE, "dot"));
        assert!(use_provider(&config, &PROVIDERS[0]));
        assert!(settings::set_text(&config, MODE, "doh"));
        assert_eq!(chosen(&config), Chosen::Provider(&PROVIDERS[0]));
    }

    #[test]
    fn a_table_is_checked_while_it_is_off() {
        let config = config("system");
        assert!(settings::set_text(&config, TABLE_ENABLED, "false"));
        assert!(!settings::set_text(&config, TABLE, "a.test"));
        assert!(settings::set_text(&config, TABLE, "a.test=127.0.0.1"));
    }

    #[test]
    fn an_edited_provider_is_custom() {
        let config = config("doh");
        assert!(use_provider(&config, &PROVIDERS[1]));
        assert!(settings::set_text(
            &config,
            BOOTSTRAP,
            "149.112.112.112,9.9.9.9,2620:fe::9,2620:fe::fe"
        ));
        assert_eq!(chosen(&config), Chosen::Provider(&PROVIDERS[1]), "the order does not count");

        assert!(settings::set_text(&config, BOOTSTRAP, "9.9.9.9"));
        assert_eq!(chosen(&config), Chosen::Custom);
        assert!(use_provider(&config, &PROVIDERS[1]));
        assert!(settings::set_text(&config, DOH_URL, "https://dns.quad9.net/other"));
        assert_eq!(chosen(&config), Chosen::Custom);
    }

    #[test]
    fn a_mode_without_a_server_takes_no_provider() {
        for mode in ["system", "nameservers"] {
            let config = config(mode);
            assert!(!takes_provider(&config));
            assert!(!use_provider(&config, &PROVIDERS[0]));
            assert!(!config.is_overridden(BOOTSTRAP));
            assert_eq!(chosen(&config), Chosen::None);
        }
    }

    #[test]
    fn providers_are_in_alphabetical_order() {
        assert!(PROVIDERS.is_sorted_by_key(|p| p.name));
    }
}
