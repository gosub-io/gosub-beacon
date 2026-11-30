//! What a host's last `beacon_free` leaves in the session file. Its own process, because the
//! profile is picked once per process.

use std::ffi::CString;
use std::time::{Duration, Instant};

use beacon::*;

fn pump(browser: *mut BeaconBrowser) {
    let mut events: Vec<BeaconCEvent> = Vec::with_capacity(64);
    // SAFETY: room for 64 events; nothing borrowed from them is kept.
    while unsafe { beacon_poll_events(browser, events.as_mut_ptr(), 64) } > 0 {}
}

fn wait(browser: *mut BeaconBrowser, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        pump(browser);
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// A scroll fires no `TabsChanged`, so nothing writes it while the browser runs; freeing the
/// browser does.
#[test]
#[ignore = "opens a profile, which needs an unlocked keychain: run by hand with a throwaway one"]
fn freeing_the_browser_writes_where_the_page_was_scrolled() {
    let root = std::env::temp_dir().join(format!("beacon-ffi-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let page = root.join("long.html");
    std::fs::write(&page, "<html><body><div style=\"height: 5000px\">long</div></body></html>").unwrap();
    let url = url::Url::from_file_path(&page).unwrap().to_string();

    let dir = CString::new(root.join("profile").to_str().unwrap()).unwrap();
    let config = BeaconConfig {
        user_data_dir: dir.as_ptr(),
        private_mode: false,
    };
    // SAFETY: `config` and the strings it points at outlive the call.
    let browser = unsafe { beacon_new(&config) };
    assert!(!browser.is_null(), "beacon_new failed");

    let address = CString::new(url.as_str()).unwrap();
    // SAFETY: `browser` is live and `address` NUL-terminated.
    let tab = unsafe { beacon_open_tab(browser, address.as_ptr()) };
    assert_ne!(tab, 0);
    // SAFETY: as above.
    assert!(
        wait(browser, || !unsafe { beacon_tab_is_loading(browser, tab) }),
        "the page did not load"
    );
    std::thread::sleep(Duration::from_millis(300));
    pump(browser);
    // SAFETY: as above.
    unsafe { beacon_scroll(browser, tab, 0.0, 600.0, true) };
    std::thread::sleep(Duration::from_millis(500));
    pump(browser);

    // SAFETY: `browser` came from `beacon_new` and is not used after this.
    unsafe { beacon_free(browser) };

    let windows = beacon_core::session::load_windows();
    let scroll = windows
        .iter()
        .flatten()
        .find(|t| t.url == url)
        .and_then(|t| t.history.as_ref())
        .and_then(|h| h.current_entry().map(|e| e.scroll));
    let _ = std::fs::remove_dir_all(&root);
    assert!(scroll.is_some_and(|(_, y)| y > 0), "saved scroll {scroll:?}, session {windows:?}");
}
