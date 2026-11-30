//! Session persistence: which tabs are open, saved as the browser runs and restored on
//! the next start (when no URLs are given on the command line).
//!
//! A v3 file is a header line and then JSON: `{"windows": [[tab, ...], ...]}`, each tab
//! `{"url", "pinned", "active", "history"}`, windows and tabs in strip order. `history` is the
//! engine's session history of the tab (every entry's URL, title and scroll offset), so back,
//! forward and the scroll position survive a restart.
//!
//! The older files are read too. v2 is one tab per line in strip order, `[*][!]<url>` - `*`
//! marks the active tab, `!` a pinned one - with a blank line between windows. A v1 file is a
//! session of one window.
//!
//! Sealed with the profile key like the rest of the profile (it names every open page).
//! Private windows never write.

use gosub_engine::tab::History;
use serde_json::{json, Map, Value};

/// One open tab, as remembered across restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTab {
    pub url: String,
    pub pinned: bool,
    pub active: bool,
    /// Back, forward and scroll; `None` from an older file, or where the shell had none.
    pub history: Option<History>,
}

const FILE: &str = "session.tabs";

/// The first line of a v2 file; in v1 a blank line means nothing.
const V2: &str = "# gosub-beacon session v2";

/// The first line of a v3 file; JSON follows.
const V3: &str = "# gosub-beacon session v3";

/// The previous session's tabs, every window's in one list with the first window's active
/// tab, for a shell with one window. Empty when there is none (or it cannot be read).
pub fn load() -> Vec<SessionTab> {
    merge(load_windows())
}

fn merge(windows: Vec<Vec<SessionTab>>) -> Vec<SessionTab> {
    let mut windows = windows.into_iter();
    let mut tabs = windows.next().unwrap_or_default();
    tabs.extend(windows.flatten().map(|t| SessionTab { active: false, ..t }));
    tabs
}

/// The previous session's windows, each with at least one tab; empty when there is none
/// (or it cannot be read).
pub fn load_windows() -> Vec<Vec<SessionTab>> {
    match crate::paths::read_profile_file(FILE) {
        Ok(Some(content)) => parse(&String::from_utf8_lossy(&content)),
        Ok(None) => Vec::new(),
        Err(e) => {
            log::warn!("cannot read the previous session: {e:#}");
            Vec::new()
        }
    }
}

/// The history to keep for a tab that shows `url`: the engine's `live` one. A tab mid-load or
/// on an error page keeps it too and reopens on the page it last showed, as the engine has no
/// entry for an address it never loaded. A page the shell draws itself (a source view, the
/// settings editor, the game) is no entry the engine could load again, so such a tab keeps
/// none and reopens on its address.
///
/// `saved` is the history the tab was restored with. It stands until the engine has taken it,
/// so a save right after a restore loses nothing. A history restored onto nothing (only a
/// POST answer was left) is kept as it is: the next start shows nothing again, rather than
/// asking for the POST answer's address.
pub fn tab_history(url: &str, live: History, saved: Option<&History>) -> Option<History> {
    let parsed = url::Url::parse(url).ok();
    let drawn = url.starts_with("view-source:")
        || url.starts_with("raw:")
        || parsed
            .as_ref()
            .is_some_and(|u| crate::settings::is_editor_url(u) || crate::dive::is_dive(u));
    if drawn {
        return None;
    }
    if live.is_empty() {
        return saved.cloned();
    }
    Some(live)
}

/// What a shell that saves on every change compares to see if the file needs writing: each
/// tab's address, pin and place, and where its history stands, with the shown entry's title
/// and POST mark. A scroll alone does not count; it goes out with the next write.
pub fn fingerprint(tabs: &[SessionTab]) -> String {
    tabs.iter()
        .map(|tab| {
            // A POST answer reloaded with GET (or the other way) changes only the mark; a
            // title that arrives after the commit, or a reload's new one, only the title.
            let history = tab
                .history
                .as_ref()
                .map(|h| (h.len(), h.current(), h.current_entry().map(|e| (e.post, e.title.clone()))));
            format!("{}{}{:?}{}", u8::from(tab.active), u8::from(tab.pinned), history, tab.url)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Persist the tabs of a shell with one window.
pub fn save(tabs: &[SessionTab]) {
    write(&serialize(&[tabs]));
}

/// Persist every window's tabs.
pub fn save_windows(windows: &[Vec<SessionTab>]) {
    write(&serialize(windows));
}

/// Written via a temp file so a crash mid-write cannot truncate the previous session.
fn write(content: &str) {
    if let Err(e) = crate::paths::write_profile_file(FILE, content.as_bytes()) {
        log::warn!("cannot save the session: {e:#}");
    }
}

fn serialize<W: AsRef<[SessionTab]>>(windows: &[W]) -> String {
    let windows: Vec<Value> = windows
        .iter()
        .map(AsRef::as_ref)
        .filter(|w| !w.is_empty())
        .map(|window| Value::Array(window.iter().map(tab_json).collect()))
        .collect();
    format!("{V3}\n{}\n", json!({ "windows": windows }))
}

fn tab_json(tab: &SessionTab) -> Value {
    let mut out = Map::new();
    out.insert("url".into(), tab.url.clone().into());
    out.insert("pinned".into(), tab.pinned.into());
    out.insert("active".into(), tab.active.into());
    if let Some(history) = tab.history.as_ref().and_then(|h| serde_json::to_value(h).ok()) {
        out.insert("history".into(), history);
    }
    Value::Object(out)
}

fn parse(content: &str) -> Vec<Vec<SessionTab>> {
    match content.split_once('\n') {
        Some((V3, rest)) => parse_v3(rest),
        _ if content == V3 => Vec::new(),
        _ => parse_lines(content),
    }
}

/// A file that is not JSON is lost, as an unreadable file is. A tab without a URL is
/// skipped, and one whose history does not read back, or is empty, opens on its URL alone.
fn parse_v3(content: &str) -> Vec<Vec<SessionTab>> {
    let root: Value = match serde_json::from_str(content) {
        Ok(root) => root,
        Err(e) => {
            log::warn!("cannot read the previous session: {e}");
            return Vec::new();
        }
    };
    let windows = root.get("windows").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut out: Vec<Vec<SessionTab>> = windows
        .iter()
        .map(|window| {
            let tabs = window.as_array().map(Vec::as_slice).unwrap_or_default();
            tabs.iter().filter_map(parse_tab).collect()
        })
        .collect();
    out.retain(|w: &Vec<SessionTab>| !w.is_empty());
    out
}

fn parse_tab(tab: &Value) -> Option<SessionTab> {
    let url = tab.get("url")?.as_str().filter(|u| !u.is_empty())?.to_string();
    let flag = |name: &str| tab.get(name).and_then(Value::as_bool).unwrap_or(false);
    let history = tab.get("history").and_then(|h| match serde_json::from_value::<History>(h.clone()) {
        // Restoring it would show nothing at all; the URL at least shows the page.
        Ok(history) if history.is_empty() => None,
        Ok(history) => Some(history),
        Err(e) => {
            log::warn!("the saved history of {url} does not read back: {e}");
            None
        }
    });
    Some(SessionTab {
        pinned: flag("pinned"),
        active: flag("active"),
        url,
        history,
    })
}

/// A v1 or v2 file.
fn parse_lines(content: &str) -> Vec<Vec<SessionTab>> {
    let v2 = content.lines().next() == Some(V2);
    let mut windows = vec![Vec::new()];
    for mut line in content.lines() {
        if line.is_empty() {
            if v2 && windows.last().is_some_and(|w| !w.is_empty()) {
                windows.push(Vec::new());
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let active = line.starts_with('*');
        if active {
            line = &line[1..];
        }
        let pinned = line.starts_with('!');
        if pinned {
            line = &line[1..];
        }
        if !line.is_empty() {
            windows.last_mut().unwrap().push(SessionTab {
                url: line.to_string(),
                pinned,
                active,
                history: None,
            });
        }
    }
    windows.retain(|w| !w.is_empty());
    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(url: &str, pinned: bool, active: bool) -> SessionTab {
        SessionTab {
            url: url.into(),
            pinned,
            active,
            history: None,
        }
    }

    fn browsed(urls: &[&str]) -> History {
        let mut history = History::default();
        for url in urls {
            history.push(url::Url::parse(url).unwrap(), Some(url.to_string()));
        }
        history.set_current_scroll(0, 640);
        history
    }

    #[test]
    fn roundtrip_preserves_windows_order_and_flags() {
        let windows = vec![
            vec![tab("https://a.example/", true, false), tab("https://b.example/x?y=1", false, true)],
            vec![tab("gosub://home", false, true)],
        ];
        assert_eq!(parse(&serialize(&windows)), windows);
    }

    #[test]
    fn a_window_without_tabs_is_not_written() {
        let windows = vec![vec![], vec![tab("https://a.example/", false, true)], vec![]];
        // Compared as JSON: the key order is serde_json's, and differs with `preserve_order`.
        let written = serialize(&windows);
        let (header, body) = written.split_once('\n').unwrap();
        assert_eq!(header, V3);
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            json!({ "windows": [[{ "url": "https://a.example/", "pinned": false, "active": true }]] })
        );
    }

    #[test]
    fn each_tab_keeps_its_history_across_a_save() {
        let mut with = tab("https://b.example/", false, true);
        with.history = Some(browsed(&["https://a.example/", "https://b.example/"]));
        let windows = vec![
            vec![tab("https://x.example/", true, false), with],
            vec![tab("gosub://home", false, true)],
        ];
        let read = parse(&serialize(&windows));
        assert_eq!(read, windows);
        let history = read[0][1].history.as_ref().unwrap();
        assert_eq!(history.current_entry().map(|e| e.scroll), Some((0, 640)));
        assert!(history.can_go_back());
    }

    #[test]
    fn a_tab_keeps_the_history_of_the_page_it_shows() {
        let history = browsed(&["https://a.example/", "https://b.example/"]);
        assert_eq!(tab_history("https://b.example/", history.clone(), None), Some(history.clone()));
        // The shell draws these itself.
        assert_eq!(tab_history("gosub://config", history.clone(), None), None);
        assert_eq!(tab_history("about:config", history.clone(), None), None);
        assert_eq!(tab_history("gosub://dive", history.clone(), None), None);
        // Mid-load or on an error page the tab shows another address: it reopens on the page
        // it showed last.
        assert_eq!(tab_history("https://c.example/", history.clone(), None), Some(history.clone()));
        assert_eq!(tab_history("https://a.example/", History::default(), None), None);
        let source = browsed(&["view-source:https://b.example/"]);
        assert_eq!(tab_history("view-source:https://b.example/", source, None), None);
        // The engine has not taken the restored history yet: it stands.
        assert_eq!(
            tab_history("https://b.example/", History::default(), Some(&history)),
            Some(history.clone())
        );
        // Once it has, the engine's is the one.
        let later = browsed(&["https://c.example/"]);
        assert_eq!(tab_history("https://c.example/", later.clone(), Some(&history)), Some(later));
    }

    #[test]
    fn a_history_restored_onto_nothing_is_kept() {
        let mut history = History::default();
        let entry = history.push(url::Url::parse("https://a.example/sent").unwrap(), None);
        history.set_post(entry, true);
        let (restored, target) = history.restored();
        assert_eq!(target, None);
        assert_eq!(tab_history("https://a.example/sent", restored.clone(), None), Some(restored));
    }

    #[test]
    fn a_scroll_alone_leaves_the_fingerprint() {
        let tab = |history: History| SessionTab {
            url: "https://b.example/".into(),
            pinned: false,
            active: true,
            history: Some(history),
        };
        let history = browsed(&["https://a.example/", "https://b.example/"]);
        let mut scrolled = history.clone();
        scrolled.set_current_scroll(0, 300);
        assert_eq!(fingerprint(&[tab(history.clone())]), fingerprint(&[tab(scrolled)]));
        let mut back = history.clone();
        back.go_back();
        assert_ne!(fingerprint(&[tab(history.clone())]), fingerprint(&[tab(back)]));
        let mut longer = history.clone();
        longer.push(url::Url::parse("https://b.example/#x").unwrap(), None);
        assert_ne!(fingerprint(&[tab(history.clone())]), fingerprint(&[tab(longer)]));
        // A form posting to its own address changes only the mark.
        let mut posted = history.clone();
        let current = posted.current().unwrap();
        posted.set_post(current, true);
        assert_ne!(fingerprint(&[tab(history.clone())]), fingerprint(&[tab(posted)]));
        let mut titled = history.clone();
        titled.set_entry_title(current, Some("Later title".into()));
        assert_ne!(fingerprint(&[tab(history)]), fingerprint(&[tab(titled)]));
    }

    #[test]
    fn a_v2_file_still_reads() {
        let v2 = "# gosub-beacon session v2\n!https://a.example/\n*https://b.example/\n\nhttps://c.example/\n";
        assert_eq!(
            parse(v2),
            vec![
                vec![tab("https://a.example/", true, false), tab("https://b.example/", false, true)],
                vec![tab("https://c.example/", false, false)]
            ]
        );
    }

    #[test]
    fn a_history_that_does_not_read_back_leaves_its_tab_on_its_url() {
        let mut with = tab("https://b.example/", false, true);
        with.history = Some(browsed(&["https://a.example/", "https://b.example/"]));
        let text = serialize(&[vec![with]]).replace("\"parent\":0", "\"parent\":5");
        assert_eq!(parse(&text), vec![vec![tab("https://b.example/", false, true)]]);
    }

    #[test]
    fn an_empty_history_leaves_its_tab_on_its_url() {
        let mut with = tab("https://b.example/", false, true);
        with.history = Some(History::default());
        assert_eq!(parse(&serialize(&[vec![with]])), vec![vec![tab("https://b.example/", false, true)]]);
    }

    #[test]
    fn a_v3_file_that_is_not_json_is_no_session() {
        assert!(parse("# gosub-beacon session v3\n{\"windows\": [[{\"url\"").is_empty());
        assert!(parse("# gosub-beacon session v3").is_empty());
        let no_url = "# gosub-beacon session v3\n{\"windows\":[[{\"active\":true},{\"url\":\"https://a.example/\"}]]}";
        assert_eq!(parse(no_url), vec![vec![tab("https://a.example/", false, false)]]);
    }

    #[test]
    fn a_v1_file_is_one_window() {
        let v1 = "# gosub-beacon session v1\n!https://a.example/\n*https://b.example/\n";
        assert_eq!(
            parse(v1),
            vec![vec![tab("https://a.example/", true, false), tab("https://b.example/", false, true)]]
        );
    }

    #[test]
    fn a_blank_line_in_a_v1_file_is_no_window_break() {
        let v1 = "# gosub-beacon session v1\n*https://a.example/\n\nhttps://b.example/\n";
        assert_eq!(
            parse(v1),
            vec![vec![
                tab("https://a.example/", false, true),
                tab("https://b.example/", false, false)
            ]]
        );
        assert_eq!(parse("https://a.example/\n\nhttps://b.example/\n").len(), 1);
    }

    #[test]
    fn parse_skips_comments_and_extra_blank_lines() {
        let windows = parse("# gosub-beacon session v2\n\n*!https://a.example/\n\n\n# between\nhttps://b.example/\n\n");
        assert_eq!(
            windows,
            vec![
                vec![tab("https://a.example/", true, true)],
                vec![tab("https://b.example/", false, false)]
            ]
        );
    }

    #[test]
    fn one_window_takes_every_window_with_the_first_active_tab() {
        let windows = vec![
            vec![tab("https://a.example/", false, true)],
            vec![tab("https://b.example/", true, true)],
        ];
        assert_eq!(
            merge(windows),
            vec![tab("https://a.example/", false, true), tab("https://b.example/", true, false)]
        );
    }

    #[test]
    fn empty_content_is_an_empty_session() {
        assert!(parse("").is_empty());
        assert!(parse("# only a comment\n").is_empty());
        assert!(merge(Vec::new()).is_empty());
    }
}
