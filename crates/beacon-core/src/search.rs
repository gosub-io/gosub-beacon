//! Where words typed into the address bar are searched for.
//!
//! The engine is one of a few presets, or a URL template of the user's own. Only the words
//! go into the URL: no partner, client or tracking parameters.

use url::Url;

use crate::address_parser::{Address, GosubRenderMode};

/// Which engine searches: a preset's id, or [`CUSTOM`].
pub const ENGINE_KEY: &str = "useragent.search.engine";
/// The template [`CUSTOM`] searches with.
pub const CUSTOM_URL_KEY: &str = "useragent.search.custom_url";
/// The [`ENGINE_KEY`] value that searches with the template in [`CUSTOM_URL_KEY`].
pub const CUSTOM: &str = "custom";

/// Stands for the words in a URL template, as in OpenSearch descriptions.
const TERMS: &str = "{searchTerms}";

/// The engines Beacon knows by name: id, name shown, URL template. The first is the default.
pub const PRESETS: &[(&str, &str, &str)] = &[
    // The page without scripts: Gosub cannot run the scripts duckduckgo.com builds its results
    // with yet. Same results, same privacy.
    ("duckduckgo", "DuckDuckGo", "https://html.duckduckgo.com/html/?q={searchTerms}"),
    ("startpage", "Startpage", "https://www.startpage.com/sp/search?query={searchTerms}"),
    ("brave", "Brave Search", "https://search.brave.com/search?q={searchTerms}"),
    ("mojeek", "Mojeek", "https://www.mojeek.com/search?q={searchTerms}"),
];

/// A search engine: what it is called and where a search goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchEngine {
    name: String,
    template: String,
}

impl SearchEngine {
    /// The engine the settings choose.
    pub fn from_settings(settings: &gosub_engine::Config) -> Self {
        Self::choose(&settings.get_string(ENGINE_KEY), &settings.get_string(CUSTOM_URL_KEY))
    }

    /// [`from_settings`](Self::from_settings) for a search about to be sent, saying in the
    /// log when the custom template cannot be used. Not for the address bar's hint, which
    /// asks on every key.
    pub fn for_search(settings: &gosub_engine::Config) -> Self {
        let custom_url = settings.get_string(CUSTOM_URL_KEY);
        if settings.get_string(ENGINE_KEY) == CUSTOM && Self::custom(&custom_url).is_none() {
            // Not the template itself: it can hold a key or token of the user's.
            log::warn!("{CUSTOM_URL_KEY} is no http(s) URL with {TERMS}; searching with the default");
        }
        Self::from_settings(settings)
    }

    /// The engine `id` names, with `custom_url` as the template for [`CUSTOM`]. A custom
    /// template that cannot be used, and an id nobody knows, give the default engine.
    fn choose(id: &str, custom_url: &str) -> Self {
        if id == CUSTOM {
            if let Some(engine) = Self::custom(custom_url) {
                return engine;
            }
        }
        let (_, name, template) = PRESETS.iter().find(|(preset, ..)| *preset == id).unwrap_or(&PRESETS[0]);
        Self {
            name: name.to_string(),
            template: template.to_string(),
        }
    }

    /// An engine for the user's `template`, named after its host. Only http(s): a template
    /// is followed on every search, so a `javascript:` or `file:` one must not be.
    fn custom(template: &str) -> Option<Self> {
        let template = template.trim();
        if !template.contains(TERMS) {
            return None;
        }
        let url = Url::parse(&template.replace(TERMS, "")).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Some(Self {
            name: url.host_str()?.to_string(),
            template: template.to_string(),
        })
    }

    /// What the engine is called, for "Search with ...".
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The results page for `words`. In the query they are form encoded, a space as `+`;
    /// in the path or the fragment a `+` is a plus, so there a space is `%20`.
    pub fn url_for(&self, words: &str) -> anyhow::Result<Url> {
        let terms: String = url::form_urlencoded::byte_serialize(words.as_bytes()).collect();
        let at = self.template.find(TERMS).unwrap_or(0);
        let in_query =
            self.template.find('?').is_some_and(|query| query < at) && self.template.find('#').is_none_or(|fragment| at < fragment);
        // Form encoding writes a `+` of the words as `%2B`, so every `+` here is a space.
        let terms = if in_query { terms } else { terms.replace('+', "%20") };
        Ok(Url::parse(&self.template.replace(TERMS, &terms))?)
    }
}

/// What Enter does with `address`, typed as `input`, for the address bar's first suggestion:
/// the text it goes with and what happens to it.
pub fn enter_action(input: &str, address: &Address, engine: &SearchEngine) -> (String, String) {
    match address {
        Address::Search(words) => (words.clone(), format!("Search with {}", engine.name())),
        Address::Url(GosubRenderMode::Rendered, url) => (url.to_string(), "Visit".to_string()),
        Address::Url(..) => (input.trim().to_string(), "Visit".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A custom template can take the words in its path or fragment, where `+` is a plus.
    #[test]
    fn words_are_encoded_for_where_they_go() {
        let url = |template: &str| {
            SearchEngine::custom(template)
                .expect("a usable template")
                .url_for("rust lang+c")
                .expect("a url")
                .to_string()
        };
        assert_eq!(url("https://example.com/?q={searchTerms}"), "https://example.com/?q=rust+lang%2Bc");
        assert_eq!(
            url("https://example.com/search/{searchTerms}"),
            "https://example.com/search/rust%20lang%2Bc"
        );
        assert_eq!(
            url("https://example.com/#q={searchTerms}"),
            "https://example.com/#q=rust%20lang%2Bc"
        );
        assert_eq!(
            url("https://example.com/s/{searchTerms}?lang=en"),
            "https://example.com/s/rust%20lang%2Bc?lang=en"
        );
    }

    #[test]
    fn enter_says_where_it_goes() {
        let engine = SearchEngine::choose("startpage", "");
        let search = Address::Search("rust lang".into());
        assert_eq!(
            enter_action(" rust lang ", &search, &engine),
            ("rust lang".to_string(), "Search with Startpage".to_string())
        );

        let jira = Address::Url(GosubRenderMode::Rendered, Url::parse("http://jira/").unwrap());
        assert_eq!(
            enter_action("jira", &jira, &engine),
            ("http://jira/".to_string(), "Visit".to_string())
        );

        let source = Address::Url(GosubRenderMode::Source, Url::parse("https://example.com/").unwrap());
        assert_eq!(
            enter_action("view-source:example.com", &source, &engine),
            ("view-source:example.com".to_string(), "Visit".to_string())
        );
    }

    #[test]
    fn duckduckgo_is_the_default() {
        assert_eq!(SearchEngine::choose("", "").name(), "DuckDuckGo");
        assert_eq!(SearchEngine::choose("no-such-engine", "").name(), "DuckDuckGo");
    }

    #[test]
    fn the_words_are_the_only_thing_in_the_url() {
        let engine = SearchEngine::choose("duckduckgo", "");
        assert_eq!(
            engine.url_for("rust borrow checker").unwrap().as_str(),
            "https://html.duckduckgo.com/html/?q=rust+borrow+checker"
        );
    }

    #[test]
    fn the_words_are_encoded() {
        let engine = SearchEngine::choose("duckduckgo", "");
        assert_eq!(
            engine.url_for("c++ & co #1 ?").unwrap().as_str(),
            "https://html.duckduckgo.com/html/?q=c%2B%2B+%26+co+%231+%3F"
        );
        assert_eq!(
            engine.url_for("b\u{fc}cher").unwrap().as_str(),
            "https://html.duckduckgo.com/html/?q=b%C3%BCcher"
        );
    }

    #[test]
    fn each_preset_searches_on_its_own_site() {
        for (id, name, template) in PRESETS {
            let engine = SearchEngine::choose(id, "");
            assert_eq!(engine.name(), *name);
            assert_eq!(engine.url_for("x").unwrap().as_str(), template.replace(TERMS, "x"));
        }
    }

    #[test]
    fn a_custom_template_is_used_and_named_after_its_host() {
        let engine = SearchEngine::choose(CUSTOM, " https://searx.example/search?q={searchTerms}&lang=en ");
        assert_eq!(engine.name(), "searx.example");
        assert_eq!(
            engine.url_for("a b").unwrap().as_str(),
            "https://searx.example/search?q=a+b&lang=en"
        );
    }

    #[test]
    fn a_custom_template_that_cannot_be_used_gives_the_default() {
        for template in [
            "",
            "https://searx.example/search?q=",
            "javascript:alert({searchTerms})",
            "file:///tmp/{searchTerms}",
            "not a url {searchTerms}",
        ] {
            assert_eq!(SearchEngine::choose(CUSTOM, template).name(), "DuckDuckGo", "{template:?}");
        }
    }
}
