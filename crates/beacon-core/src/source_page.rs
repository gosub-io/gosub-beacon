//! `view-source:` page generation: escaped, line-numbered, lightly highlighted HTML
//! source, rendered in the tab itself via `LoadHtml`.
//!
//! Lines are emitted as `<div>` rows (not `<pre>`: the engine's `white-space`
//! handling collapses pre text for now) with leading spaces as `&nbsp;` so
//! indentation survives.

use gosub_engine::events::{EngineEvent, SourceBody, SourceToken, TabCommand};
use gosub_engine::tab::{TabHandle, TabId};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::broadcast;

/// Token classes the highlighter distinguishes. Deliberately coarse: enough to make
/// markup scannable, not a full grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Text content between tags.
    Plain,
    /// A whole tag except its quoted values: `<a href=` ... `>`.
    Tag,
    /// A quoted attribute value inside a tag.
    Str,
    /// `<!-- ... -->`, and `<!doctype ...>`.
    Comment,
}

/// Split `source` into classified spans (spans may contain newlines).
fn tokenize(source: &str) -> Vec<(Class, &str)> {
    fn push<'a>(spans: &mut Vec<(Class, &'a str)>, source: &'a str, class: Class, from: usize, to: usize) {
        if to > from {
            spans.push((class, &source[from..to]));
        }
    }

    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut start = 0;
    let mut pos = 0;

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            push(&mut spans, source, Class::Plain, start, pos);
            let rest = &source[pos..];
            if rest.starts_with("<!--") {
                // Comment: up to and including "-->".
                let end = rest.find("-->").map(|i| pos + i + 3).unwrap_or(bytes.len());
                push(&mut spans, source, Class::Comment, pos, end);
                pos = end;
            } else if rest.len() >= 2 && rest.as_bytes()[1] == b'!' {
                // Doctype and friends: up to '>'.
                let end = rest.find('>').map(|i| pos + i + 1).unwrap_or(bytes.len());
                push(&mut spans, source, Class::Comment, pos, end);
                pos = end;
            } else {
                // A tag; quoted values become their own spans.
                let mut tag_start = pos;
                pos += 1;
                while pos < bytes.len() && bytes[pos] != b'>' {
                    let quote = bytes[pos];
                    if quote == b'"' || quote == b'\'' {
                        push(&mut spans, source, Class::Tag, tag_start, pos);
                        let value_start = pos;
                        pos += 1;
                        while pos < bytes.len() && bytes[pos] != quote {
                            pos += 1;
                        }
                        pos = (pos + 1).min(bytes.len());
                        push(&mut spans, source, Class::Str, value_start, pos);
                        tag_start = pos;
                    } else {
                        pos += 1;
                    }
                }
                pos = (pos + 1).min(bytes.len());
                push(&mut spans, source, Class::Tag, tag_start, pos);
            }
            start = pos;
        } else {
            pos += 1;
        }
    }
    push(&mut spans, source, Class::Plain, start, bytes.len());
    spans
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// Emit one source line's spans, converting the line's leading spaces to `&nbsp;`.
fn emit_line(out: &mut String, spans: &[(Class, &str)]) {
    let mut at_line_start = true;
    for (class, text) in spans {
        let mut body = String::with_capacity(text.len());
        for c in text.chars() {
            if at_line_start && c == ' ' {
                body.push_str("&nbsp;");
                continue;
            }
            at_line_start = false;
            match c {
                '&' => body.push_str("&amp;"),
                '<' => body.push_str("&lt;"),
                '>' => body.push_str("&gt;"),
                '"' => body.push_str("&quot;"),
                _ => body.push(c),
            }
        }
        match class {
            Class::Plain => out.push_str(&body),
            Class::Tag => {
                out.push_str("<span class=\"t\">");
                out.push_str(&body);
                out.push_str("</span>");
            }
            Class::Str => {
                out.push_str("<span class=\"s\">");
                out.push_str(&body);
                out.push_str("</span>");
            }
            Class::Comment => {
                out.push_str("<span class=\"c\">");
                out.push_str(&body);
                out.push_str("</span>");
            }
        }
    }
}

/// How long to keep waiting for the answer once the event stream has dropped events: the
/// answer may have been among them.
const LAGGED_WAIT: Duration = Duration::from_secs(30);

/// Fetch `url` through `tab` and mark up what comes back as a source page.
///
/// The two halves of `view-source:` in one place: where the bytes come from (the engine,
/// with the zone's cookies and cache, as the user's own navigation to `url` would get them)
/// and what they are turned into. Every shell wants both, and neither half is
/// toolkit-specific.
///
/// `events` must be subscribed before this is called, so the answer cannot go past
/// before anyone listens. `highlighted` off is the `raw:` prefix.
pub async fn load(
    url: &url::Url,
    highlighted: bool,
    reload: Option<bool>,
    tab: &TabHandle,
    events: broadcast::Receiver<EngineEvent>,
) -> Result<String, String> {
    static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
    let token = SourceToken(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed));
    tab.send(TabCommand::FetchSource {
        url: url.to_string(),
        token,
        reload,
    })
    .await
    .map_err(|e| format!("the tab is gone: {e:?}"))?;

    page(url, highlighted, answer(events, token, tab.tab_id, LAGGED_WAIT).await?)
}

/// The source page for what came back, or why there is none: a status outside 2xx is an
/// error, as a failed load is.
fn page(url: &url::Url, highlighted: bool, source: SourceBody) -> Result<String, String> {
    if !(200..300).contains(&source.status) {
        return Err(format!("server returned {}", source.status));
    }
    // Lossy on purpose: source view is for looking at, and a page served in a legacy
    // encoding should show its bytes with replacement characters rather than nothing.
    Ok(build(url.as_str(), &String::from_utf8_lossy(&source.body), highlighted))
}

/// Wait on `events` for the [`EngineEvent::SourceFetched`] carrying `token`; no longer than
/// `lagged_wait` once events were dropped, and not past the end of `tab`, which may have
/// dropped the command unread.
async fn answer(
    mut events: broadcast::Receiver<EngineEvent>,
    token: SourceToken,
    tab: TabId,
    lagged_wait: Duration,
) -> Result<SourceBody, String> {
    let mut deadline = None;
    loop {
        let next = match deadline {
            Some(at) => match tokio::time::timeout_at(at, events.recv()).await {
                Ok(next) => next,
                Err(_) => return Err("the engine's answer was lost".into()),
            },
            None => events.recv().await,
        };
        match next {
            Ok(EngineEvent::SourceFetched { token: t, result, .. }) if t == token => return result,
            Ok(EngineEvent::TabClosed { tab_id, .. } | EngineEvent::TabCrashed { tab_id, .. }) if tab_id == tab => {
                return Err("the tab is gone".into());
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => {
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + lagged_wait);
            }
            Err(broadcast::error::RecvError::Closed) => return Err("the engine has stopped".into()),
        }
    }
}

/// The full `view-source:` page for `source`, fetched from `url`.
/// `highlighted` off gives plain escaped text (the `raw:` address prefix).
pub fn build(url: &str, source: &str, highlighted: bool) -> String {
    let source = source.replace('\t', "    ");
    let spans = if highlighted {
        tokenize(&source)
    } else {
        vec![(Class::Plain, source.as_str())]
    };

    // Split the classified spans on newlines into per-line span lists.
    let mut lines: Vec<Vec<(Class, &str)>> = vec![Vec::new()];
    for (class, text) in spans {
        let mut first = true;
        for part in text.split('\n') {
            if !first {
                lines.push(Vec::new());
            }
            first = false;
            if !part.is_empty() {
                lines.last_mut().unwrap().push((class, part));
            }
        }
    }

    let mut rows = String::new();
    for (number, line) in lines.iter().enumerate() {
        rows.push_str(&format!(
            "<div class=\"ln\"><span class=\"n\">{}</span><span class=\"l\">",
            number + 1
        ));
        emit_line(&mut rows, line);
        rows.push_str("</span></div>");
    }

    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>Source of {title}</title><style>\
         body{{margin:0;padding:16px 20px;font-family:monospace;font-size:13px;color:#1c2333;background:#ffffff}}\
         .ln{{display:flex;line-height:1.45}}\
         .n{{flex:none;width:46px;padding-right:14px;text-align:right;color:#9aa3b2}}\
         .l{{flex:1;min-width:0;overflow-wrap:anywhere}}\
         .t{{color:#1d5fd1}} .s{{color:#116329}} .c{{color:#6b7280;font-style:italic}}\
         </style></head><body>{rows}</body></html>",
        title = escape(url),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_strings_and_comments_are_classified() {
        let spans = tokenize("<a href=\"x\">hi</a><!-- note -->");
        assert_eq!(
            spans,
            vec![
                (Class::Tag, "<a href="),
                (Class::Str, "\"x\""),
                (Class::Tag, ">"),
                (Class::Plain, "hi"),
                (Class::Tag, "</a>"),
                (Class::Comment, "<!-- note -->"),
            ]
        );
    }

    #[test]
    fn doctype_is_comment_colored_and_unterminated_input_survives() {
        assert_eq!(tokenize("<!doctype html>"), vec![(Class::Comment, "<!doctype html>")]);
        // Unterminated constructs must not panic or lose text.
        assert_eq!(tokenize("<div class=\"x"), vec![(Class::Tag, "<div class="), (Class::Str, "\"x")]);
        assert_eq!(tokenize("<!-- open"), vec![(Class::Comment, "<!-- open")]);
    }

    #[test]
    fn page_escapes_markup_and_numbers_lines() {
        let html = build("https://example.com/", "<b>&amp;</b>\n  indented", true);
        assert!(html.contains("&lt;b&gt;"), "source markup must be escaped");
        assert!(html.contains("&amp;amp;"));
        assert!(html.contains(">1<"));
        assert!(html.contains(">2<"));
        assert!(html.contains("&nbsp;&nbsp;indented"), "indentation survives");
        assert!(!html.contains("<b>&amp;</b>"), "raw source must not leak through");
    }

    #[test]
    fn raw_mode_emits_no_highlight_spans() {
        let html = build("https://example.com/", "<a href=\"x\">hi</a>", false);
        assert!(!html.contains("class=\"t\""));
        assert!(html.contains("&lt;a href="));
    }

    fn fetched(token: u64, status: u16, body: &'static str) -> EngineEvent {
        EngineEvent::SourceFetched {
            tab_id: TabId::new(),
            token: SourceToken(token),
            result: Ok(SourceBody {
                status,
                body: body.as_bytes().to_vec().into(),
            }),
        }
    }

    #[tokio::test]
    async fn the_answer_is_the_one_with_our_token() {
        let (tx, rx) = broadcast::channel(8);
        tx.send(fetched(1, 200, "theirs")).unwrap();
        tx.send(fetched(2, 200, "ours")).unwrap();
        let source = answer(rx, SourceToken(2), TabId::new(), LAGGED_WAIT).await.unwrap();
        assert_eq!(&source.body[..], b"ours");
    }

    #[tokio::test]
    async fn a_stopped_engine_is_an_error_not_a_wait() {
        let (tx, rx) = broadcast::channel::<EngineEvent>(8);
        drop(tx);
        assert!(answer(rx, SourceToken(1), TabId::new(), LAGGED_WAIT).await.is_err());
    }

    /// A tab that closes may never have read the command: the wait ends with it. Another tab
    /// closing does not end it.
    #[tokio::test]
    async fn the_wait_ends_with_the_tab() {
        let (ours, theirs) = (TabId::new(), TabId::new());
        let zone_id = gosub_engine::zone::ZoneId::new();
        let (tx, rx) = broadcast::channel(8);
        tx.send(EngineEvent::TabClosed { tab_id: theirs, zone_id }).unwrap();
        tx.send(EngineEvent::TabClosed { tab_id: ours, zone_id }).unwrap();
        tx.send(fetched(1, 200, "too late")).unwrap();
        let wait = answer(rx, SourceToken(1), ours, LAGGED_WAIT);
        let result = tokio::time::timeout(Duration::from_secs(5), wait).await.expect("still waiting");
        assert_eq!(result.map(|s| s.status), Err("the tab is gone".into()));
        drop(tx);

        let (tx, rx) = broadcast::channel(8);
        let crashed = EngineEvent::TabCrashed {
            tab_id: ours,
            zone_id,
            error: "boom".into(),
        };
        tx.send(crashed).unwrap();
        assert!(answer(rx, SourceToken(1), ours, LAGGED_WAIT).await.is_err());
    }

    /// The answer may have been among the events a lagging receiver lost, so the wait ends.
    #[tokio::test]
    async fn a_lost_answer_ends_the_wait() {
        let (tx, rx) = broadcast::channel(1);
        tx.send(fetched(1, 200, "lost")).unwrap();
        tx.send(fetched(2, 200, "other")).unwrap();
        let wait = answer(rx, SourceToken(1), TabId::new(), Duration::from_millis(50));
        let result = tokio::time::timeout(Duration::from_secs(5), wait).await.expect("still waiting");
        assert!(result.is_err());
        drop(tx);
    }

    #[test]
    fn an_error_status_is_a_failed_load() {
        let url = url::Url::parse("https://example.com/").unwrap();
        let missing = SourceBody {
            status: 404,
            body: b"gone".to_vec().into(),
        };
        assert_eq!(page(&url, true, missing), Err("server returned 404".into()));
        let found = SourceBody {
            status: 200,
            body: b"<p>here</p>".to_vec().into(),
        };
        assert!(page(&url, true, found).unwrap().contains("here"));
    }
}
