//! Every setting has a reader: its full key as a string literal in non-test Rust code of
//! Beacon or the engine, outside the schema and the settings editors. A literal is not
//! proof the setting works, only that something looks at it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Settings nothing reads yet. Wiring one up fails the test until it is taken off.
const UNWIRED: &[&str] = &[
    "dns.cache.max_entries",
    "dns.cache.ttl.override.enabled",
    "dns.cache.ttl.override.seconds",
    "dns.local.enabled",
    "dns.local.table",
    "dns.remote.doh.enabled",
    "dns.remote.dot.enabled",
    "dns.remote.nameservers",
    "dns.remote.retries",
    "dns.remote.timeout",
    "dns.remote.use_hosts_file",
    "net.http.max_redirects",
    "net.http.http2_enabled",
    "net.http.http3_enabled",
    "net.http.max_body_bytes",
    "net.cookies.persist",
    "net.cookies.partitioning",
    "net.cookies.third_party_policy",
    "net.cache.disk_bytes",
    "net.cache.memory_bytes",
    "net.security.cors_enforcement",
    "net.security.blocked_domains",
    "net.security.allowlist_domains",
    "net.proxy.http",
    "net.proxy.https",
    "net.proxy.socks5",
    "net.proxy.no_proxy",
    "net.tls.system_roots",
    "renderer.opengl.enabled",
    "renderer.device_pixel_ratio",
    "renderer.target_fps",
    "renderer.pixel_snap",
    "renderer.gpu.msaa_samples",
    "renderer.gpu.vsync",
    "renderer.gpu.srgb_framebuffer",
    "renderer.gpu.prefer_low_power",
    "renderer.font.antialias",
    "renderer.font.hint_style",
    "renderer.font.dpi",
    "engine.max_zones",
    "engine.worker_threads",
    "engine.io_concurrency",
    "engine.script_concurrency",
    "engine.channel_capacity",
    "engine.storage.quota_per_zone_bytes",
    "engine.storage.font_cache_bytes",
    "engine.storage.sqlite_busy_ms",
    "engine.storage.sqlite_pool_max",
    "scripting.lua_enabled",
    "scripting.wasm_enabled",
    "scripting.max_cpu_ms_per_frame",
    "security.sandbox_mode",
    "telemetry.log_level",
    "telemetry.trace_enabled",
    "useragent.general.default_page",
    "useragent.zoom.default",
    "useragent.zoom.min",
    "useragent.zoom.max",
    "useragent.fonts.default_size",
    "useragent.fonts.minimum_size",
    "useragent.fonts.scale",
    "useragent.fonts.family.standard",
    "useragent.fonts.family.serif",
    "useragent.fonts.family.sans_serif",
    "useragent.fonts.family.monospace",
    "useragent.fonts.fallback_list",
    "useragent.content.javascript_enabled",
    "useragent.content.images_enabled",
    "useragent.content.plugins_enabled",
    "useragent.privacy.do_not_track",
    "useragent.privacy.accept_languages",
    "useragent.privacy.third_party_cookies",
    "useragent.security.local_file_access",
    "useragent.scroll.wheel.multiplier",
    "useragent.scroll.smooth.enabled",
    "useragent.scroll.subpixel.threshold",
    "useragent.scroll.kinetic.friction",
    "useragent.scroll.kinetic.min_velocity",
    "useragent.scroll.kinetic.interval_ms",
    "useragent.colorpicker.details",
];

/// Files that name every key without acting on one. Matched on the path's tail, not the file
/// name: `beacon-ffi/src/settings.rs` is a reader.
const SCHEMA_FILES: &[&str] = &[
    "beacon-core/src/settings.rs",
    "beacon-core/src/settings_layout.rs",
    "beacon-core/src/settings_audit.rs",
    "beacon-gtk/src/window/config_page.rs",
    "beacon-egui/src/config_page.rs",
    "gosub_engine/src/engine/internal_pages.rs",
    "gosub_engine/src/engine/settings_store.rs",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if !matches!(name.to_str(), Some("target" | "tests" | "benches" | "examples" | "gosub_config")) {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && !SCHEMA_FILES.iter().any(|f| path.ends_with(f)) {
            out.push(path);
        }
    }
}

/// The non-test part of a file: everything before its first `#[cfg(test)] mod`.
fn code(path: &Path) -> String {
    let mut text = std::fs::read_to_string(path).unwrap_or_default();
    let tests = text
        .match_indices("#[cfg(test)]")
        .map(|(at, attr)| at + attr.len())
        .find(|&end| text[end..].trim_start().starts_with("mod "));
    if let Some(end) = tests {
        text.truncate(end - "#[cfg(test)]".len());
    }
    text
}

#[test]
fn only_the_schema_files_are_skipped() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    rust_files(&crates, &mut files);
    assert!(files.iter().any(|f| f.ends_with("beacon-ffi/src/settings.rs")));
    assert!(!files.iter().any(|f| f.ends_with("beacon-core/src/settings.rs")));
}

#[test]
fn every_setting_has_a_reader() {
    let beacon = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let engine = beacon.join("../gosub-engine");
    assert!(
        engine.join("crates").is_dir(),
        "the engine checkout is missing at {}",
        engine.display()
    );

    let mut files = Vec::new();
    rust_files(&beacon.join("crates"), &mut files);
    rust_files(&engine.join("crates"), &mut files);
    rust_files(&engine.join("bin"), &mut files);
    let source: Vec<String> = files.iter().map(|f| code(f)).collect();

    let config = gosub_engine::default_settings();
    config.merge(&crate::engine::beacon_settings(), "useragent");
    let unread: BTreeSet<String> = config
        .find("*")
        .into_iter()
        .filter(|key| {
            let literal = format!("\"{key}\"");
            !source.iter().any(|s| s.contains(&literal))
        })
        .collect();
    let listed: BTreeSet<String> = UNWIRED.iter().map(|k| k.to_string()).collect();

    let new: Vec<_> = unread.difference(&listed).collect();
    let wired: Vec<_> = listed.difference(&unread).collect();
    assert!(
        new.is_empty(),
        "settings nothing reads (wire them or list them in UNWIRED): {new:?}"
    );
    assert!(wired.is_empty(), "settings now read, take them off UNWIRED: {wired:?}");
}
