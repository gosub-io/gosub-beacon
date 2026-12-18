use lazy_static::lazy_static;
use std::collections::HashMap;
use url::Url;

// There is a difference between a Gosub Address and a URL. A Gosub Address is something that a user
// can enter on the address bar and can be resolved in different ways. For example, the user can enter
// `example.com`, and the browser will resolve it to `https://example.com`. Or the user can enter
// `source:example.com`, and the browser will resolve it to `https://example.com`, but will set the
// render mode to "source". This can trigger the renderer to render the source code of the page instead
// of rendering the page itself.
//
// This module provides a parser that can parse a Gosub Address and convert it into a URL and a rendering
// mode. The `GosubRenderMode` enum defines the different rendering modes that are supported.
//
// The difference between render modes and schemes:
//
// - Render modes are used to determine how the content should be rendered. For example, if the render
//   mode is set to "source", then the content should be rendered as source code. The actual URL that is
//   being rendered will have its own scheme (most likely https:// or http://).
// - Schemes are used to determine how the URL should be resolved. For example, if the scheme is set to
//   "gopher", then the URL should be resolved as an gopher address and rendered as a gopher page
//   (provided the render mode is set to "rendered").
//
// When functionality is wanted, for instance a custom calclator or a custom search engine, the user
// could use a custom scheme resolver to resolve the URL to a custom page. For example, the user could
// enter `calc:2+2` and the browser would resolve it to `calc:2+2` and render the result of the calculation
// (4) instead of rendering the page.
//
// Basically:
//    - Custom renderer: for a custom view of a URL
//    - Custom scheme: for custom functionality based on the URL

/*
Ultimately, we want this to be more flexible by using some kind of extension system so user-agent can
define their own and possibly handle it their own way (by hooking in with a callback system that will
output html that is rendered back by the engine. Something like this:

fn GosubEngine::add_custom_rendermode(url: Url, mode: GosubRenderMode, callback: Fn) -> String { }

Engine::add_custom_rendermode("reverse-view:", GosubRenderMode::Custom, |str| {
    // Fetch the URL in the normal way, and reverse the content
    let html = fetch_url(url);
    html.chars().rev().collect()
}

Call on the address bar with:   `reverse-view:https://www.gosub.io


*/

/// Defines the different rendering modes for a URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GosubRenderMode {
    /// Rendered as-is (mostly HTML)
    Rendered,
    /// Rendered as highlighted source
    Source,
    /// Rendered as raw source
    RawSource,
    /// Rendered as highlighted JSON
    Json,
    /// Rendered as highlighted XML
    Xml,
    /// Custom rendering mode (user-defined). Nothing constructs this yet — it is the
    /// placeholder for the extension system sketched at the top of this file.
    #[allow(dead_code)]
    Custom(String),
}

lazy_static! {
    static ref RENDER_MODES: HashMap<&'static str, GosubRenderMode> = {
        let mut m = HashMap::new();
        m.insert("source:", GosubRenderMode::Source);
        m.insert("view-source:", GosubRenderMode::Source);
        m.insert("raw:", GosubRenderMode::RawSource);
        m.insert("raw-source:", GosubRenderMode::RawSource);
        m.insert("json:", GosubRenderMode::Json);
        m.insert("xml:", GosubRenderMode::Xml);
        m
    };
}

/// Default scheme to add when none is present
const DEFAULT_SCHEME: &str = "https://";

/// Schemes that are an address even without `//` after them: the URL standard's special
/// schemes (`https:example.com` is `https://example.com/`) and those never followed by `//`.
/// Any other `word:rest` is read as a host and port (`localhost:8080`) or as words
/// (`define:rust`), never as a scheme.
const BARE_SCHEMES: &[&str] = &[
    "about", "blob", "data", "file", "ftp", "gosub", "http", "https", "mailto", "news", "sms", "tel", "ws", "wss",
];

/// Special-use top-level names (RFC 6761, RFC 6762, ICANN's `.internal`) that the public
/// suffix list leaves out but that name hosts on a local network.
const SPECIAL_USE_NAMES: &[&str] = &["example", "internal", "local", "localhost", "test"];

/// What the address bar was given: a place to go, or words for the search engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    Url(GosubRenderMode, Url),
    Search(String),
}

/// Allows to parse a Gosub address (something that you can type on the address bar), and
/// converts it into a URL and a rendering mode.
pub struct GosubAddressParser {}

impl GosubAddressParser {
    /// Decides whether `input` is an address or a search, and parses the address.
    ///
    /// Nothing is asked of the network: a lookup to find out whether `jira` is a host would
    /// hand every word typed to the DNS resolver. `visited` stands in for it: the scheme a
    /// host was visited over before, or `None` for a host never visited.
    pub fn parse(input: &str, visited: &dyn Fn(&str) -> Option<String>) -> Result<Address, anyhow::Error> {
        let input = input.trim();
        if input.is_empty() {
            return Err(anyhow::anyhow!("Empty address"));
        }

        // `?words` is a search whatever the words look like.
        if let Some(query) = input.strip_prefix('?') {
            let query = query.trim();
            if query.is_empty() {
                return Err(anyhow::anyhow!("Empty search"));
            }
            return Ok(Address::Search(query.to_string()));
        }

        // A render mode is only ever asked of an address.
        if RENDER_MODES.keys().any(|name| input.starts_with(name)) {
            return Self::parse_address(input).map(|(mode, url)| Address::Url(mode, url));
        }

        if let Some(url) = Self::file_url_for_path(input) {
            return Ok(Address::Url(GosubRenderMode::Rendered, url));
        }

        // Written with a scheme, it is an address, or an error when it does not parse: a URL
        // with a typo in it must not end up at the search engine.
        if Self::has_scheme(input) {
            return Url::parse(input)
                .map(|url| Address::Url(GosubRenderMode::Rendered, url))
                .map_err(|e| anyhow::anyhow!("Cannot parse URL: {}", e));
        }

        // A password is never sent to a search engine: with one, this is an address or an
        // error.
        let first = input.split(char::is_whitespace).next().unwrap_or(input);
        if Self::has_password(first) {
            return Self::address_over(DEFAULT_SCHEME, input);
        }

        if input.contains(char::is_whitespace) {
            // An address whose path, query or fragment has a space in it
            // (`example.com/My Document.pdf`) is still an address.
            if first.contains(['/', '?', '#']) {
                if let Some(url) = Self::host_address(first, visited) {
                    return Self::address_over(&format!("{}://", url.scheme()), input);
                }
            }
            return Ok(Address::Search(input.to_string()));
        }

        Ok(match Self::host_address(input, visited) {
            Some(url) => Address::Url(GosubRenderMode::Rendered, url),
            None => Address::Search(input.to_string()),
        })
    }

    /// `input` behind `scheme` as an address, or an error when that does not parse.
    fn address_over(scheme: &str, input: &str) -> Result<Address, anyhow::Error> {
        Url::parse(&format!("{scheme}{input}"))
            .map(|url| Address::Url(GosubRenderMode::Rendered, url))
            .map_err(|e| anyhow::anyhow!("Cannot parse URL: {}", e))
    }

    /// Whether `token` starts with a password (`user:pass@host`, `:pass@host`).
    fn has_password(token: &str) -> bool {
        let authority = token.split(['/', '?', '#']).next().unwrap_or(token);
        authority
            .rsplit_once('@')
            .is_some_and(|(userinfo, _)| userinfo.contains(':') && userinfo != ":")
    }

    /// Whether `input` starts with a scheme: `scheme://`, or one of [`BARE_SCHEMES`] and `:`.
    fn has_scheme(input: &str) -> bool {
        let Some((scheme, rest)) = input.split_once(':') else {
            return false;
        };
        let valid = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        valid && (rest.starts_with("//") || BARE_SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()))
    }

    /// Parses `address` as an address only, with an optional render mode in front of it: for
    /// a URL the shell already holds (a link, a restored tab), which is never a search.
    pub fn parse_address(address: &str) -> Result<(GosubRenderMode, Url), anyhow::Error> {
        if address.is_empty() {
            return Err(anyhow::anyhow!("Empty address"));
        }

        let mut address = address;
        let mut mode = GosubRenderMode::Rendered;
        for (name, value) in RENDER_MODES.iter() {
            if address.starts_with(name) {
                address = &address[name.len()..];
                mode = value.clone();
            }
        }

        // A filesystem path typed straight into the address bar becomes file://. Before the
        // URL parse: that reads `C:\...` as a URL with the scheme `c`.
        if let Some(url) = Self::file_url_for_path(address) {
            return Ok((mode, url));
        }

        match Url::parse(address) {
            Ok(url) => Ok((mode, url)),
            Err(url::ParseError::RelativeUrlWithoutBase) => match Self::parse_address(&format!("{}{}", DEFAULT_SCHEME, address)) {
                Ok((_, url)) => Ok((mode, url)),
                Err(e) => Err(e),
            },
            Err(e) => Err(anyhow::anyhow!("Cannot parse URL: {}", e)),
        }
    }

    /// `input`, which has no scheme and no whitespace, as an address (`example.com/a`,
    /// `localhost:8080`, `intranet/`), or `None` when nothing about it says it is one.
    fn host_address(input: &str, visited: &dyn Fn(&str) -> Option<String>) -> Option<Url> {
        let url = Url::parse(&format!("{DEFAULT_SCHEME}{input}")).ok()?;
        let host = url.host_str()?;

        let authority = input.split(['/', '?', '#']).next().unwrap_or(input);
        let (userinfo, host_and_port) = match authority.rsplit_once('@') {
            Some((userinfo, rest)) => (Some(userinfo).filter(|u| !u.is_empty()), rest),
            None => (None, authority),
        };
        let has_port = host_and_port
            .rsplit_once(':')
            .is_some_and(|(h, port)| !h.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));

        // A user name in front of the host says it is an address.
        let is_address =
            userinfo.is_some() || has_port || input.ends_with('/') || Self::is_ip_literal(host_and_port) || Self::has_known_suffix(host);
        if is_address {
            return Some(url);
        }

        let scheme = visited(host)?;
        Url::parse(&format!("{scheme}://{input}")).ok()
    }

    /// Whether `host` is written as an IP address: four dotted numbers, or IPv6 in brackets.
    /// The URL parser also reads `3.14` as 3.0.0.14; typed, that is a number to look up.
    fn is_ip_literal(host: &str) -> bool {
        if host.starts_with('[') {
            return true;
        }
        let parts: Vec<&str> = host.split('.').collect();
        parts.len() == 4
            && parts
                .iter()
                .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    }

    /// Whether `host` ends in a top-level name: one on the public suffix list (`com`,
    /// `co.uk`), or a special-use one. `localhost` on its own counts too.
    fn has_known_suffix(host: &str) -> bool {
        let host = host.trim_end_matches('.');
        if host == "localhost" {
            return true;
        }
        let Some((_, last)) = host.rsplit_once('.') else {
            return false;
        };
        SPECIAL_USE_NAMES.contains(&last) || psl::suffix(host.as_bytes()).is_some_and(|suffix| suffix.is_known())
    }

    /// Turn an absolute filesystem path (`/...`; on Windows `C:\...` or `\\server\share\...`)
    /// or a home-relative one (`~/...`) into a `file://` URL. Anything else returns `None`
    /// and goes through the URL parse.
    fn file_url_for_path(address: &str) -> Option<Url> {
        let path = if let Some(rest) = address.strip_prefix("~/") {
            std::path::PathBuf::from(std::env::var_os("HOME")?).join(rest)
        } else if std::path::Path::new(address).is_absolute() {
            std::path::PathBuf::from(address)
        } else {
            return None;
        };
        if std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false) {
            Url::from_directory_path(&path).ok()
        } else {
            Url::from_file_path(&path).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A history with nothing in it.
    fn never_visited(_host: &str) -> Option<String> {
        None
    }

    fn parse(input: &str) -> Address {
        GosubAddressParser::parse(input, &never_visited).unwrap_or_else(|e| panic!("{input:?}: {e}"))
    }

    macro_rules! address_valid {
        ($($name:ident: $value:expr,)*) => {
            $(
                #[test]
                fn $name() {
                    let (address, expected_mode, expected_scheme, expected_host, expected_path) = $value;
                    let Address::Url(found_mode, url) = parse(address) else {
                        panic!("{address:?} was taken for a search");
                    };
                    assert_eq!(
                        found_mode, expected_mode,
                        "Mode mismatch for address: {}. Expected: {:?}, Found: {:?}",
                        address, expected_mode, found_mode
                    );
                    assert_eq!(
                        url.scheme(), expected_scheme,
                        "Scheme mismatch for address: {}. Expected: {:?}, Found: {:?}",
                        address, expected_scheme, url.scheme()
                    );
                    assert_eq!(
                        url.host_str().unwrap_or(""), expected_host,
                        "Host mismatch for address: {}. Expected: {:?}, Found: {:?}",
                        address, expected_host, url.host_str().unwrap()
                    );
                    assert_eq!(
                        url.path(), expected_path,
                        "Path mismatch for address: {}. Expected: {:?}, Found: {:?}",
                        address, expected_path, url.path()
                    );
                }
            )*
        }
    }

    address_valid! {
        test_1: ("https://example.com", GosubRenderMode::Rendered, "https", "example.com", "/"),
        test_2: ("example.com", GosubRenderMode::Rendered, "https", "example.com", "/"),
        test_3: ("http://example.com", GosubRenderMode::Rendered, "http", "example.com", "/"),
        test_4: ("http://example", GosubRenderMode::Rendered, "http", "example", "/"),

        test_11: ("source:https://example.com", GosubRenderMode::Source, "https", "example.com", "/"),
        test_12: ("raw:example.com", GosubRenderMode::RawSource, "https", "example.com", "/"),
        test_14: ("view-source:http://example", GosubRenderMode::Source, "http", "example", "/"),
        test_15: ("source:example", GosubRenderMode::Source, "https", "example", "/"),

        test_31: ("source:ftp://example.com/foo/bar", GosubRenderMode::Source, "ftp", "example.com", "/foo/bar"),
        test_32: ("raw:gopher://example.com", GosubRenderMode::RawSource, "gopher", "example.com", ""),
        test_34: ("xml:example", GosubRenderMode::Xml, "https", "example", "/"),

        test_40: ("about:blank", GosubRenderMode::Rendered, "about", "", "blank"),
        test_41: ("source:about:blank", GosubRenderMode::Source, "about", "", "blank"),

        test_50: ("file:///etc/hostname", GosubRenderMode::Rendered, "file", "", "/etc/hostname"),
    }

    #[cfg(unix)]
    address_valid! {
        test_51: ("/no/such/file.html", GosubRenderMode::Rendered, "file", "", "/no/such/file.html"),
        test_52: ("/tmp", GosubRenderMode::Rendered, "file", "", "/tmp/"),
    }

    #[cfg(windows)]
    address_valid! {
        test_60: ("C:\\no\\such\\file.html", GosubRenderMode::Rendered, "file", "", "/C:/no/such/file.html"),
        test_61: ("c:/no/such/file.html", GosubRenderMode::Rendered, "file", "", "/C:/no/such/file.html"),
        test_62: ("C:\\Windows", GosubRenderMode::Rendered, "file", "", "/C:/Windows/"),
        test_63: ("\\\\server\\share\\file.html", GosubRenderMode::Rendered, "file", "server", "/share/file.html"),
        test_64: ("source:C:\\no\\such\\file.html", GosubRenderMode::Source, "file", "", "/C:/no/such/file.html"),
    }

    fn assert_search(input: &str, words: &str) {
        assert_eq!(parse(input), Address::Search(words.to_string()), "{input:?}");
    }

    fn assert_url(input: &str, url: &str) {
        assert_eq!(
            parse(input),
            Address::Url(GosubRenderMode::Rendered, Url::parse(url).unwrap()),
            "{input:?}"
        );
    }

    #[test]
    fn words_with_spaces_are_a_search() {
        assert_search("rust borrow checker", "rust borrow checker");
        assert_search("what is rust?", "what is rust?");
    }

    #[test]
    fn a_single_word_never_visited_is_a_search() {
        assert_search("weather", "weather");
        assert_search("example", "example");
        assert_search("C++", "C++");
    }

    #[test]
    fn a_dotted_word_without_a_known_top_level_name_is_a_search() {
        assert_search("node.js", "node.js");
        assert_search("file.txt", "file.txt");
    }

    #[test]
    fn a_number_with_a_dot_is_a_search_not_an_ip_address() {
        assert_search("3.14", "3.14");
    }

    #[test]
    fn a_word_and_colon_is_a_search_not_a_scheme() {
        assert_search("define:rust", "define:rust");
    }

    #[test]
    fn a_leading_question_mark_forces_a_search() {
        assert_search("?example.com", "example.com");
        assert_search("?  rust  ", "rust");
    }

    #[test]
    fn surrounding_whitespace_is_ignored() {
        assert_url("  example.com  ", "https://example.com/");
        assert_search("  weather ", "weather");
    }

    #[test]
    fn nothing_typed_is_an_error() {
        assert!(GosubAddressParser::parse("", &never_visited).is_err());
        assert!(GosubAddressParser::parse("   ", &never_visited).is_err());
        assert!(GosubAddressParser::parse("?", &never_visited).is_err());
    }

    #[test]
    fn a_host_with_a_known_top_level_name_is_an_address() {
        assert_url("example.com", "https://example.com/");
        assert_url("example.co.uk/a?q=1", "https://example.co.uk/a?q=1");
        assert_url("example.com.", "https://example.com./");
        assert_url("b\u{fc}cher.de", "https://xn--bcher-kva.de/");
    }

    #[test]
    fn a_host_under_a_special_use_name_is_an_address() {
        assert_url("printer.local", "https://printer.local/");
        assert_url("app.test", "https://app.test/");
        assert_url("svc.internal", "https://svc.internal/");
        assert_url("app.localhost", "https://app.localhost/");
    }

    #[test]
    fn localhost_and_ip_addresses_are_addresses() {
        assert_url("localhost", "https://localhost/");
        assert_url("192.168.1.1", "https://192.168.1.1/");
        assert_url("[::1]:8080", "https://[::1]:8080/");
    }

    #[test]
    fn a_host_and_port_is_an_address_not_a_scheme() {
        assert_url("localhost:8080", "https://localhost:8080/");
        assert_url("example.com:8443/a", "https://example.com:8443/a");
        assert_url("intranet:8080", "https://intranet:8080/");
    }

    #[test]
    fn a_trailing_slash_makes_a_word_an_address() {
        assert_url("intranet/", "https://intranet/");
    }

    #[test]
    fn credentials_are_never_searched() {
        assert_url("user:pass@example.com", "https://user:pass@example.com/");
        assert_url("user:pass@intranet", "https://user:pass@intranet/");
    }

    #[test]
    fn a_word_visited_as_a_host_is_an_address_over_the_scheme_it_was_visited_with() {
        let visited = |host: &str| (host == "jira").then(|| "http".to_string());
        assert_eq!(
            GosubAddressParser::parse("jira", &visited).unwrap(),
            Address::Url(GosubRenderMode::Rendered, Url::parse("http://jira/").unwrap())
        );
        assert_eq!(
            GosubAddressParser::parse("jira/browse/GOS-1", &visited).unwrap(),
            Address::Url(GosubRenderMode::Rendered, Url::parse("http://jira/browse/GOS-1").unwrap())
        );
        assert_eq!(GosubAddressParser::parse("wiki", &visited).unwrap(), Address::Search("wiki".into()));
    }

    #[test]
    fn a_url_with_a_scheme_is_an_address_even_with_spaces() {
        assert_url("https://example.com/a b", "https://example.com/a%20b");
        assert_url("gemini://geminiprotocol.net/", "gemini://geminiprotocol.net/");
        assert_url("mailto:someone@example.com", "mailto:someone@example.com");
        assert_url("gosub://config", "gosub://config");
    }

    #[test]
    fn a_url_with_a_scheme_that_does_not_parse_is_an_error_not_a_search() {
        for input in [
            "https://",
            "http://",
            "ftp://",
            "https:///",
            "https://exa mple.com/p?token=abc",
            "https://example.com:99999/x",
            "http://[::1",
        ] {
            assert!(GosubAddressParser::parse(input, &never_visited).is_err(), "{input:?}");
        }
    }

    #[test]
    fn a_special_scheme_is_an_address_without_its_slashes() {
        assert_url("https:example.com/secret", "https://example.com/secret");
        assert_url("http:/example.com", "http://example.com/");
        assert_url("HTTPS://example.com", "https://example.com/");
    }

    #[test]
    fn a_password_is_never_searched() {
        assert_url("user:pass@example.com/a b", "https://user:pass@example.com/a%20b");
        for input in [
            "admin:hunter2@nas /share",
            "user:pass@",
            "user:pass@host:99999",
            ":pass@host x",
            "user:pass@example.com a b",
        ] {
            assert!(GosubAddressParser::parse(input, &never_visited).is_err(), "{input:?}");
        }
    }

    #[test]
    fn an_address_with_a_space_in_its_path_is_an_address() {
        assert_url("example.com/My Document.pdf", "https://example.com/My%20Document.pdf");
        assert_url("192.168.1.1/a b", "https://192.168.1.1/a%20b");
        assert_url("localhost:8080/a b", "https://localhost:8080/a%20b");
        assert_url("user@example.com/a b", "https://user@example.com/a%20b");
        assert_url("example.com/path\n/more", "https://example.com/path/more");
        assert_url("example.com?q=hello world", "https://example.com/?q=hello%20world");
        assert_url("example.com#my section", "https://example.com/#my%20section");
        let visited = |host: &str| (host == "jira").then(|| "http".to_string());
        assert_eq!(
            GosubAddressParser::parse("jira/browse/GOS 1", &visited).unwrap(),
            Address::Url(GosubRenderMode::Rendered, Url::parse("http://jira/browse/GOS%201").unwrap())
        );
    }

    #[test]
    fn words_after_an_address_without_a_path_are_a_search() {
        assert_search("example.com is down", "example.com is down");
        assert_search("john@example.com email", "john@example.com email");
        assert_search("what? no way", "what? no way");
        assert_search("c# tutorial", "c# tutorial");
    }

    #[test]
    fn an_empty_user_name_is_not_credentials() {
        assert_search("@rustlang", "@rustlang");
    }

    #[test]
    fn an_address_the_shell_holds_is_never_a_search() {
        for (input, url) in [
            ("javascript:void(0)", "javascript:void(0)"),
            ("magnet:?xt=urn:btih:abcdef", "magnet:?xt=urn:btih:abcdef"),
            ("https://example.com/a", "https://example.com/a"),
        ] {
            let (mode, found) = GosubAddressParser::parse_address(input).unwrap();
            assert_eq!((mode, found.as_str()), (GosubRenderMode::Rendered, url));
        }
    }

    #[test]
    fn a_render_mode_takes_an_address_never_a_search() {
        assert!(GosubAddressParser::parse("source:rust lang", &never_visited).is_err());
        assert_eq!(
            parse("view-source:example.com"),
            Address::Url(GosubRenderMode::Source, Url::parse("https://example.com/").unwrap())
        );
    }
}
