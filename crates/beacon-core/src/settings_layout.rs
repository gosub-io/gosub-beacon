//! How a settings editor arranges the engine's settings: groups, and rows of settings that
//! belong side by side.
//!
//! The engine's schema says what a setting is; where it goes on a page is Beacon's call,
//! so it lives here and not in the schema. Each row lists keys or patterns (`*` matches
//! anything, dots included), and a key goes to the first row that names it. A key no row
//! names goes into a group of its own section, so a setting the engine adds still shows up
//! before anyone places it.

use crate::settings::SettingRow;

/// A group as written down: a title and its rows, each row a list of keys or patterns.
pub struct GroupSpec {
    pub title: &'static str,
    /// Whether the group is in the simple view: settings a person browsing would change.
    pub simple: bool,
    pub rows: &'static [&'static [&'static str]],
}

/// The page, top to bottom. A pattern in a row places its keys in key order, after any key
/// named before it in the same row.
pub const LAYOUT: &[GroupSpec] = &[
    GroupSpec {
        title: "General",
        simple: true,
        rows: &[
            &["useragent.general.homepage", "useragent.general.default_page"],
            &["useragent.general.beacon_pages"],
            &["useragent.search.engine", "useragent.search.custom_url"],
            &[
                "useragent.tab.default_title",
                "useragent.tab.max_opened",
                "useragent.tab.close_button",
            ],
        ],
    },
    GroupSpec {
        title: "User agent > Fonts",
        simple: true,
        rows: &[
            &[
                "useragent.fonts.default_size",
                "useragent.fonts.minimum_size",
                "useragent.fonts.scale",
            ],
            &["useragent.fonts.family.standard", "useragent.fonts.family.*"],
            &["useragent.fonts.fallback_list"],
        ],
    },
    GroupSpec {
        title: "User agent > Zoom",
        simple: true,
        rows: &[
            &["useragent.zoom.default", "useragent.zoom.min", "useragent.zoom.max"],
            &["useragent.viewport.mobile"],
        ],
    },
    GroupSpec {
        title: "User agent > Scrolling",
        simple: true,
        rows: &[
            &["useragent.scroll.smooth.enabled", "useragent.scroll.wheel.multiplier"],
            &["useragent.scroll.kinetic.*"],
            &["useragent.scroll.subpixel.threshold"],
        ],
    },
    GroupSpec {
        title: "User agent > Content",
        simple: true,
        rows: &[&["useragent.content.*"], &["useragent.colorpicker.details"]],
    },
    GroupSpec {
        title: "User agent > Privacy",
        simple: true,
        rows: &[
            &["useragent.privacy.do_not_track", "useragent.privacy.third_party_cookies"],
            &["useragent.privacy.accept_languages"],
            &["useragent.security.local_file_access"],
        ],
    },
    GroupSpec {
        title: "Network",
        simple: false,
        rows: &[
            &["net.user_agent"],
            &["net.file.enabled", "net.gopher.enabled", "net.finger.enabled", "net.gemini.enabled"],
            &["net.tls.system_roots", "net.security.cors_enforcement"],
            &["net.security.blocked_domains"],
            &["net.security.allowlist_domains"],
        ],
    },
    GroupSpec {
        title: "Network > Limits",
        simple: false,
        rows: &[
            &["net.document.max_bytes", "net.http.max_body_bytes"],
            &["net.download.max_spool_bytes", "net.download.max_total_spool_bytes"],
            &["net.cache.memory_bytes", "net.cache.disk_bytes"],
        ],
    },
    GroupSpec {
        title: "Network > Timeouts",
        simple: false,
        rows: &[&[
            "net.timeout.connect_secs",
            "net.timeout.request_secs",
            "net.timeout.read_idle_secs",
            "net.timeout.body_secs",
        ]],
    },
    GroupSpec {
        title: "Network > HTTP",
        simple: false,
        rows: &[
            &["net.http.global_slots", "net.http.per_origin_h1", "net.http.per_origin_h2"],
            &["net.http.http2_enabled", "net.http.http3_enabled", "net.http.max_redirects"],
        ],
    },
    GroupSpec {
        title: "Network > Cookies",
        simple: false,
        rows: &[&["net.cookies.persist", "net.cookies.partitioning", "net.cookies.third_party_policy"]],
    },
    GroupSpec {
        title: "Network > Proxy",
        simple: false,
        rows: &[&["net.proxy.http", "net.proxy.https"], &["net.proxy.socks5", "net.proxy.no_proxy"]],
    },
    GroupSpec {
        title: "DNS",
        simple: false,
        rows: &[
            &["dns.mode"],
            &["dns.remote.nameservers"],
            &["dns.remote.doh.url", "dns.remote.dot.server"],
            &["dns.remote.bootstrap"],
            &["dns.remote.fallback", "dns.remote.use_hosts_file"],
            &["dns.remote.timeout", "dns.remote.retries"],
            &["dns.cache.max_entries"],
            &["dns.cache.ttl.override.enabled", "dns.cache.ttl.override.seconds"],
            &["dns.local.enabled", "dns.local.table"],
        ],
    },
    GroupSpec {
        title: "Rendering",
        simple: false,
        rows: &[
            &["renderer.prefers_color_scheme", "renderer.prefers_reduced_motion"],
            &["renderer.target_fps", "renderer.tab.default_fps", "renderer.device_pixel_ratio"],
            &["renderer.clear_color", "renderer.pixel_snap", "renderer.opengl.enabled"],
            &["renderer.tile.*"],
        ],
    },
    GroupSpec {
        title: "Rendering > GPU",
        simple: false,
        rows: &[&["renderer.gpu.msaa_samples", "renderer.gpu.*"]],
    },
    GroupSpec {
        title: "Rendering > Fonts",
        simple: false,
        rows: &[&["renderer.font.*"]],
    },
    GroupSpec {
        title: "Scripting",
        simple: false,
        rows: &[
            &["scripting.javascript_enabled", "scripting.lua_enabled", "scripting.wasm_enabled"],
            &[
                "scripting.max_run_ms",
                "scripting.max_cpu_ms_per_frame",
                "scripting.heap_limit_bytes",
            ],
        ],
    },
    GroupSpec {
        title: "Security",
        simple: false,
        rows: &[
            &["security.sandbox_mode", "security.process_isolation"],
            &[
                "security.network_process",
                "security.image_decoder_process",
                "security.renderer_process",
            ],
            &["security.cookie_vault", "security.storage_service"],
        ],
    },
    GroupSpec {
        title: "Engine",
        simple: false,
        rows: &[
            &["engine.max_zones", "engine.zone.max_tabs"],
            &["engine.worker_threads", "engine.io_concurrency", "engine.script_concurrency"],
            &["engine.channel_capacity", "engine.io_shutdown_secs"],
        ],
    },
    GroupSpec {
        title: "Engine > Storage",
        simple: false,
        rows: &[&["engine.storage.*"]],
    },
    GroupSpec {
        title: "Telemetry",
        simple: false,
        rows: &[&["telemetry.log_level", "telemetry.*"]],
    },
];

/// A group as an editor draws it: settings, a row at a time.
#[derive(Clone, Debug)]
pub struct Group {
    pub title: String,
    pub simple: bool,
    pub rows: Vec<Vec<SettingRow>>,
}

/// Arrange `settings` by [`LAYOUT`]. Groups and rows left empty (a filter took their
/// settings) are dropped; settings no row names follow in a group per section.
pub fn arrange(settings: Vec<SettingRow>) -> Vec<Group> {
    arrange_by(LAYOUT, settings)
}

fn arrange_by(layout: &[GroupSpec], mut settings: Vec<SettingRow>) -> Vec<Group> {
    // Patterns place their keys in key order, whatever order the caller has them in.
    settings.sort_by(|a, b| a.info.key.cmp(&b.info.key));
    let mut left: Vec<Option<SettingRow>> = settings.into_iter().map(Some).collect();
    let mut groups = Vec::new();

    for spec in layout {
        let mut rows = Vec::new();
        for entries in spec.rows {
            let mut row = Vec::new();
            for entry in *entries {
                for slot in left.iter_mut() {
                    if slot.as_ref().is_some_and(|s| matches(entry, &s.info.key)) {
                        row.extend(slot.take());
                    }
                }
            }
            if !row.is_empty() {
                rows.push(row);
            }
        }
        if !rows.is_empty() {
            groups.push(Group {
                title: spec.title.to_string(),
                simple: spec.simple,
                rows,
            });
        }
    }

    for setting in left.into_iter().flatten() {
        let title = section(&setting.info.key).to_string();
        match groups.iter_mut().find(|g| g.title == title) {
            Some(group) => group.rows.push(vec![setting]),
            None => groups.push(Group {
                title,
                simple: false,
                rows: vec![vec![setting]],
            }),
        }
    }
    groups
}

/// The section of the schema `key` comes from: `net` for `net.http.max_redirects`, and
/// `useragent.fonts` for the user-agent settings the engine nests under `useragent`.
pub fn section(key: &str) -> &str {
    let depth = if key.starts_with("useragent.") { 2 } else { 1 };
    match key.match_indices('.').nth(depth - 1) {
        Some((at, _)) => &key[..at],
        None => key,
    }
}

/// Whether `key` matches `pattern`, in which `*` stands for any run of characters.
pub fn matches(pattern: &str, key: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = key.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = parts.collect();
    let Some(last) = parts.pop() else {
        // No `*` at all: the whole key.
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gosub_engine::{Config, Setting, SettingInfo};

    fn rows(keys: &[&str]) -> Vec<SettingRow> {
        let mut keys = keys.to_vec();
        keys.sort();
        keys.into_iter()
            .map(|key| SettingRow {
                info: SettingInfo::new(key, "", Setting::Bool(false)),
                current: Setting::Bool(false),
            })
            .collect()
    }

    fn keys(groups: &[Group]) -> Vec<(String, Vec<Vec<String>>)> {
        groups
            .iter()
            .map(|g| {
                let rows = g.rows.iter().map(|r| r.iter().map(|s| s.info.key.clone()).collect()).collect();
                (g.title.clone(), rows)
            })
            .collect()
    }

    #[test]
    fn patterns_match_any_run_of_characters() {
        assert!(matches("a.b", "a.b"));
        assert!(!matches("a.b", "a.bc"));
        assert!(matches("a.*", "a.b.c"));
        assert!(!matches("a.*", "b.a.c"));
        assert!(matches("a.*.enabled", "a.x.y.enabled"));
        assert!(!matches("a.*.enabled", "a.enabled"));
        assert!(matches("*", "anything"));
    }

    #[test]
    fn listed_keys_and_patterns_fill_their_rows_in_order() {
        const LAYOUT: &[GroupSpec] = &[GroupSpec {
            title: "Fonts",
            simple: false,
            rows: &[&["f.size", "f.scale"], &["f.family.standard", "f.family.*"]],
        }];
        let groups = arrange_by(
            LAYOUT,
            rows(&["f.scale", "f.size", "f.family.serif", "f.family.mono", "f.family.standard"]),
        );
        assert_eq!(
            keys(&groups),
            [(
                "Fonts".to_string(),
                vec![
                    vec!["f.size".to_string(), "f.scale".to_string()],
                    vec!["f.family.standard".into(), "f.family.mono".into(), "f.family.serif".into()],
                ],
            )]
        );
    }

    #[test]
    fn a_pattern_places_its_keys_in_key_order_whatever_the_input_order() {
        const LAYOUT: &[GroupSpec] = &[GroupSpec {
            title: "Fonts",
            simple: false,
            rows: &[&["f.family.*"]],
        }];
        let mut settings = rows(&["f.family.mono", "f.family.sans", "f.family.serif"]);
        settings.reverse();
        assert_eq!(
            keys(&arrange_by(LAYOUT, settings)),
            [(
                "Fonts".to_string(),
                vec![vec![
                    "f.family.mono".to_string(),
                    "f.family.sans".to_string(),
                    "f.family.serif".to_string()
                ]],
            )]
        );
    }

    #[test]
    fn a_key_goes_to_the_first_row_that_names_it() {
        const LAYOUT: &[GroupSpec] = &[
            GroupSpec {
                title: "A",
                simple: false,
                rows: &[&["n.special"]],
            },
            GroupSpec {
                title: "B",
                simple: false,
                rows: &[&["n.*"]],
            },
        ];
        let groups = arrange_by(LAYOUT, rows(&["n.other", "n.special"]));
        assert_eq!(
            keys(&groups),
            [
                ("A".to_string(), vec![vec!["n.special".to_string()]]),
                ("B".to_string(), vec![vec!["n.other".to_string()]]),
            ]
        );
    }

    #[test]
    fn unlisted_keys_go_to_a_group_of_their_section() {
        const LAYOUT: &[GroupSpec] = &[GroupSpec {
            title: "Net",
            simple: false,
            rows: &[&["net.a"]],
        }];
        let groups = arrange_by(
            LAYOUT,
            rows(&["net.a", "net.new.thing", "useragent.fonts.new", "useragent.fonts.newer"]),
        );
        assert_eq!(
            keys(&groups),
            [
                ("Net".to_string(), vec![vec!["net.a".to_string()]]),
                ("net".to_string(), vec![vec!["net.new.thing".to_string()]]),
                (
                    "useragent.fonts".to_string(),
                    vec![vec!["useragent.fonts.new".to_string()], vec!["useragent.fonts.newer".to_string()]],
                ),
            ]
        );
    }

    #[test]
    fn a_filter_drops_empty_rows_and_groups() {
        const LAYOUT: &[GroupSpec] = &[
            GroupSpec {
                title: "A",
                simple: false,
                rows: &[&["a.x", "a.y"], &["a.z"]],
            },
            GroupSpec {
                title: "B",
                simple: false,
                rows: &[&["b.*"]],
            },
        ];
        // What `settings::rows` leaves of a, b after a filter for "y".
        let groups = arrange_by(LAYOUT, rows(&["a.y"]));
        assert_eq!(keys(&groups), [("A".to_string(), vec![vec!["a.y".to_string()]])]);
    }

    #[test]
    fn search_still_finds_settings_inside_groups() {
        let config = gosub_engine::default_settings();
        let groups = arrange(crate::settings::rows(&config, "minimum_size"));
        assert_eq!(
            keys(&groups),
            [(
                "User agent > Fonts".to_string(),
                vec![vec!["useragent.fonts.minimum_size".to_string()]]
            )]
        );
    }

    /// The engine's settings and Beacon's, as a running Beacon has them.
    fn full_schema() -> Config {
        let config = gosub_engine::default_settings();
        config.merge(&crate::engine::beacon_settings(), "useragent");
        config
    }

    #[test]
    fn every_key_and_pattern_in_the_layout_names_a_setting() {
        // A renamed key would otherwise drop quietly into its section's leftover group.
        let config = full_schema();
        let all = config.find("*");
        for spec in LAYOUT {
            for entry in spec.rows.iter().flat_map(|row| row.iter()) {
                assert!(
                    all.iter().any(|key| matches(entry, key)),
                    "{entry} in {:?} matches no setting",
                    spec.title
                );
            }
        }
    }

    #[test]
    fn the_layout_places_every_setting_there_is() {
        // Not required -- a new key still shows up in its section's group -- but a page of
        // leftovers is one nobody laid out.
        let groups = arrange(crate::settings::rows(&full_schema(), ""));
        let titles: Vec<&str> = LAYOUT.iter().map(|g| g.title).collect();
        for group in &groups {
            assert!(titles.contains(&group.title.as_str()), "{} is not laid out", group.title);
        }
    }

    #[test]
    fn section_names() {
        assert_eq!(section("net.http.max_redirects"), "net");
        assert_eq!(section("useragent.fonts.family.serif"), "useragent.fonts");
        assert_eq!(section("plain"), "plain");
        assert_eq!(section("useragent.x"), "useragent.x");
    }
}
