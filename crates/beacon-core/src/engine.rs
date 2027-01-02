//! Owning and configuring the Gosub engine: zones, profile storage, settings and
//! internal pages.
//!
//! The engine is fully asynchronous and owns networking, cookies, storage and the render
//! pipeline. A browser tab maps onto an engine [`TabHandle`]. Frames arrive through the
//! shared [`DefaultCompositor`] as `ExternalHandle::TileCache`; getting those onto a
//! screen is a frontend's job, not this module's.
//!
//! [`BrowserEngine`] is generic over the engine's render configuration, so the choice of
//! rasterizer (Skia, Vello, Cairo) belongs to whichever frontend constructs it. That is
//! deliberate: the moment this crate names a renderer, every frontend inherits it.

use std::sync::Arc;

use crate::address_parser::{Address, GosubAddressParser, GosubRenderMode};
use crate::search::SearchEngine;
use beacon_profile::crypto::Store;
use gosub_engine::cookies::{CookieJarHandle, CookieStoreHandle, DefaultCookieJar, SqliteCookieStore};
use gosub_engine::events::{DnsFallbackAnswer, DnsFallbackQuestion, EngineEvent};
use gosub_engine::html::RenderConfiguration;
#[cfg(feature = "gemini")]
use gosub_engine::net::protocols::identities::ClientIdentity;
use gosub_engine::net::protocols::identities::{ClientIdentitiesHandle, IdentityScope, InMemoryClientIdentities, SqliteClientIdentities};
use gosub_engine::net::protocols::known_hosts::{key_for, CertPin, InMemoryKnownHosts, KnownHostsHandle, SqliteKnownHosts};
use gosub_engine::places::SqlitePlaces;
use gosub_engine::storage::{InMemorySessionStore, PartitionPolicy, SqliteLocalStore, StorageService};
use gosub_engine::tab::TabHandle;
use gosub_engine::zone::{DnsCache, Zone, ZoneConfig, ZoneId, ZoneServices};
use gosub_engine::GosubEngine;
use gosub_render_pipeline::render::DefaultCompositor;
use tokio::runtime::Runtime;
use tokio::sync::broadcast;
use tokio::sync::mpsc;

/// Engine TabId, re-exported for callers that need to key on the engine's identifier.
pub type EngineTabId = gosub_engine::tab::TabId;

/// What a frontend's render configuration has to satisfy to be hosted here. The
/// `CompositorSink` is pinned to [`DefaultCompositor`] because that is the frame channel
/// [`BrowserEngine::compositor`] hands out.
pub trait BeaconConfig: RenderConfiguration<CompositorSink = DefaultCompositor> {}
impl<C: RenderConfiguration<CompositorSink = DefaultCompositor>> BeaconConfig for C {}

/// Owns the running engine, a single default zone and the shared compositor.
///
/// Created once per browser window. The engine itself runs on the shared tokio runtime;
/// this struct lives on the GTK main thread.
pub struct BrowserEngine<C: BeaconConfig> {
    /// Bookmarks + visited history store, shared with the engine's zone.
    places: gosub_engine::places::PlacesHandle,
    /// The certificates `gemini://` trusted on first use, shared with the engine's zone.
    known_hosts: KnownHostsHandle,
    /// The client certificates `gemini://` presents, shared with the engine's zone.
    client_identities: ClientIdentitiesHandle,
    /// The zone's cookie jar, the one its tabs use. Held to clear it.
    cookies: CookieJarHandle,
    /// Kept alive so the engine keeps running for the lifetime of the window; stopped by
    /// [`BrowserEngine::shutdown`].
    engine: GosubEngine<C>,
    zone: Zone<C>,
    /// Shared compositor; clone the `Arc` into draw callbacks to read frames.
    pub compositor: Arc<DefaultCompositor>,
    /// Fires (after `take_redraw_rx`) whenever a new frame is composited.
    redraw_rx: Option<mpsc::UnboundedReceiver<()>>,
    /// Engine event stream. Subscribed before the zone is created (the engine emits
    /// `ZoneCreated` immediately, which fails if no receiver is alive yet).
    event_rx: Option<broadcast::Receiver<EngineEvent>>,
    /// Per-resource fetch events, on their own stream so they cannot crowd the control bus.
    resource_rx: Option<broadcast::Receiver<gosub_engine::events::ResourceUpdate>>,
    /// Workers of closed tabs still stopping, for [`BrowserEngine::shutdown`] to wait on.
    closing: Vec<tokio::task::JoinHandle<()>>,
}

impl<C: BeaconConfig> BrowserEngine<C> {
    /// Build and start the engine. Must be called with `rt` as the active tokio runtime
    /// for engine tasks to spawn correctly.
    ///
    /// `backend` is the frontend's rasterizer; the engine takes ownership of it.
    ///
    /// A `private` engine backs a private-browsing window: cookies, local storage and
    /// session storage live in memory only, and the engine records no visited history.
    /// Settings are still read from (and written to) the shared store, and the persistent
    /// bookmarks/history remain readable for the UI (bookmarks bar, URL completion) —
    /// matching what mainstream browsers do in private mode.
    pub fn new(rt: &Runtime, private: bool, backend: Arc<C::RenderBackend>) -> anyhow::Result<Self> {
        let _guard = rt.enter();

        let (tx_redraw, rx_redraw) = mpsc::unbounded_channel::<()>();
        let compositor = Arc::new(DefaultCompositor::new(move || {
            let _ = tx_redraw.send(());
        }));

        let mut engine = GosubEngine::<C>::new(None, backend, compositor.clone());

        // One process per profile: a second one would write the same databases.
        crate::paths::lock_profile()?;
        let profile = crate::paths::profile();
        // Each store's key. Resolved before any store opens: on a profile's first keyed run
        // this is where its databases get encrypted, and without a keychain it fails here.
        let key = crate::paths::store_key;
        let data_dir = &profile.dir;
        let isolated = crate::cli::Cli::global().isolated();

        // Beacon's own settings, merged into the engine's store under the `useragent`
        // namespace the client schema already owns. Registering here rather than editing the
        // engine's useragent-settings.json keeps a shell-only preference in the shell, which
        // is the direction that schema is headed anyway ("intended to move to a dedicated
        // client crate, which would then merge it in itself").
        //
        // MUST come before `set_storage`: merged settings are an in-memory snapshot, and
        // `set_storage` loads stored values for the keys it knows about at attach time. Merge
        // afterwards and the key exists but its persisted value is never read back, so the
        // setting silently always reports its default.
        engine.settings().merge(&beacon_settings(), "useragent");

        // Persist settings overrides (edited via gosub://config) across runs. Attached
        // before anything reads or writes settings, so stored values win over defaults.
        // Falls back to the in-memory store if the database cannot be opened.
        let settings_db = data_dir.join(Store::Settings.file_name());
        match gosub_engine::config_storage::SqliteStorageAdapter::open(&settings_db, Some(&key(Store::Settings)?)) {
            Ok(storage) => engine.settings().set_storage(Box::new(storage)),
            Err(e) => log::warn!(
                "settings database {} unavailable, settings will not persist: {e:?}",
                settings_db.display()
            ),
        }

        // Beacon-branded versions of the engine's built-in gosub://home and gosub://help, and
        // of its page for unknown names. Everything else (blank, version, history, config
        // dump) is the engine's own; gosub://config additionally gets a shell-rendered editor.
        // The page carries the build's own version, so a preview build says which one it is
        // rather than just that it is one. Each declines while BEACON_PAGES is off, which hands
        // the request to the engine's own page; it is read per request, so flipping it in
        // gosub://config shows on the next load.
        engine.internal_pages().register("home", beacon_page(home_html()));
        engine
            .internal_pages()
            .register("help", beacon_page(include_str!("../resources/help.html").to_string()));
        // Third-party notices (scripts/third-party-licenses.sh). Not behind BEACON_PAGES: a
        // binary we hand out has to carry them whatever the settings say.
        engine.internal_pages().register(
            "licenses",
            Arc::new(|_: &gosub_engine::internal_pages::PageRequest<'_>| {
                Some(gosub_engine::internal_pages::PageResponse::html(
                    include_str!("../resources/licenses.html").to_string(),
                ))
            }),
        );
        engine.internal_pages().set_not_found(Arc::new(|req, known| {
            req.settings
                .get_bool(BEACON_PAGES)
                .then(|| gosub_engine::internal_pages::PageResponse::html(crate::not_found_page::build(req.name, req.url.as_str(), known)))
        }));

        // Must land before start(), which reads the network settings once.
        seed_user_agent(engine.settings());

        // The switch follows the command line (and the build: an `isolation` build is on
        // unless `--single-process`), so a plain run stays the single-process engine it
        // always was. Set for this run rather than stored: the engine's own defaults (and
        // the user's `security.process_isolation` choice in gosub://config) only take effect
        // once this gating comes off. Must land before start(), which reads the process
        // settings once.
        // The renderer tier needs more than the switch: a forked rasterizer and a font
        // system the engine can confine fully, both of which only the GTK frontend's
        // `isolation` build feature provides. Without them the engine says so at start
        // and keeps page rendering in-process; the switch still gets the other processes.
        engine
            .set_process_isolation_for_this_run(isolated)
            .map_err(|e| anyhow::anyhow!("security.process_isolation: {e:?}"))?;

        // start() hands back the engine main-loop future; it only runs once spawned.
        let engine_loop = engine.start().map_err(|e| anyhow::anyhow!("engine start: {e:?}"))?;
        tokio::spawn(engine_loop);

        // Subscribe before creating the zone: `create_zone` emits `ZoneCreated` on the
        // event channel, which errors out ("channel closed") if there is no live receiver.
        let event_rx = engine.subscribe_events();
        let resource_rx = engine.subscribe_resource_events();

        let zone_cfg = ZoneConfig::builder()
            .do_not_track(true)
            // Without this the engine sends no Accept-Language at all.
            .accept_languages(crate::locale::accept_language())
            .build()
            .map_err(|e| anyhow::anyhow!("ZoneConfig: {e:?}"))?;

        // The engine's local store takes a `&str`; a lossy conversion would name another
        // file and open an empty store there, so a path that is not UTF-8 is an error. Only
        // where the SQLite store is opened: a private window or the storage process do not
        // need the path.
        let open_local_db = || -> anyhow::Result<SqliteLocalStore> {
            let path = data_dir.join(Store::LocalStorage.file_name());
            let path = path
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("local store: {} is not a UTF-8 path", path.display()))?;
            SqliteLocalStore::open(path, Some(key(Store::LocalStorage)?)).map_err(|e| anyhow::anyhow!("local store: {e:?}"))
        };

        // Bookmarks + visited history. The engine records visits; Beacon queries the same
        // handle directly (star button, bookmarks bar, URL-bar completion).
        let places: gosub_engine::places::PlacesHandle = Arc::new(
            SqlitePlaces::open(data_dir.join(Store::Places.file_name()), Some(key(Store::Places)?))
                .map_err(|e| anyhow::anyhow!("places: {e:?}"))?,
        );
        if !private && places.bookmarks().is_empty() {
            places.add_bookmark("https://gosub.io", "Gosub");
        }

        // gosub://bookmarks: rendered from the live store on every request.
        engine.internal_pages().register("bookmarks", {
            let places = places.clone();
            Arc::new(move |_req: &gosub_engine::internal_pages::PageRequest<'_>| {
                let mut body = String::from(
                    "<h1>Bookmarks</h1><p class=\"sub\">The star button in the toolbar adds and removes bookmarks.</p><table>",
                );
                for b in places.bookmarks() {
                    let url = html_escape(&b.url);
                    body.push_str(&format!(
                        "<tr><td><a href=\"{url}\">{}</a></td><td class=\"muted\"><code>{url}</code></td></tr>",
                        html_escape(&b.title)
                    ));
                }
                body.push_str("</table>");
                Some(gosub_engine::internal_pages::PageResponse::html(format!(
                    "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>Bookmarks</title><style>\
                     body{{margin:0;padding:32px 40px;font-family:sans-serif;font-size:14px}}\
                     h1{{font-size:24px;margin:0 0 4px 0}} .sub{{color:#5c6675;margin:0 0 20px 0}}\
                     table{{border-collapse:collapse}} td{{padding:4px 14px 4px 0}}\
                     a{{color:#1d5fd1}} .muted{{color:#8a94a6}} code{{font-family:inherit;letter-spacing:0.03em;font-size:12px}}\
                     </style></head><body>{body}</body></html>"
                )))
            })
        });

        // The certificates gemini:// trusted on first use. A private window remembers them
        // only while it is open, like the rest of what it sees.
        let known_hosts: KnownHostsHandle = if private {
            InMemoryKnownHosts::handle()
        } else {
            Arc::new(
                SqliteKnownHosts::open(data_dir.join(Store::KnownHosts.file_name()), Some(key(Store::KnownHosts)?))
                    .map_err(|e| anyhow::anyhow!("known hosts: {e:?}"))?,
            )
        };
        // The identities the user made for gemini:// servers. A private window's are gone
        // when it closes, and it never presents the profile's.
        let client_identities: ClientIdentitiesHandle = if private {
            InMemoryClientIdentities::handle()
        } else {
            Arc::new(
                SqliteClientIdentities::open(
                    data_dir.join(Store::ClientIdentities.file_name()),
                    Some(key(Store::ClientIdentities)?),
                )
                .map_err(|e| anyhow::anyhow!("client identities: {e:?}"))?,
            )
        };

        let private_jar: Option<CookieJarHandle> = private.then(|| DefaultCookieJar::new().into());
        let cookie_store: Option<CookieStoreHandle>;
        let zone_services = if private {
            cookie_store = None;
            // Everything in memory, nothing recorded: gone when the window closes.
            ZoneServices {
                storage: Arc::new(StorageService::new(
                    Arc::new(gosub_engine::storage::InMemoryLocalStore::new()),
                    Arc::new(InMemorySessionStore::new()),
                )),
                cookie_store: None,
                cookie_jar: private_jar.clone(),
                partition_policy: PartitionPolicy::None,
                places: None,
                dns_cache: DnsCache::Off,
            }
        } else {
            let store: CookieStoreHandle = SqliteCookieStore::open(data_dir.join(Store::Cookies.file_name()), Some(key(Store::Cookies)?))
                .map_err(|e| anyhow::anyhow!("cookie store: {e:?}"))?
                .into();
            cookie_store = Some(store.clone());
            // Isolated: localStorage lives in file areas served by the engine's storage
            // process, the one store kind that process can serve; the SQLite store stays
            // in this process. The two builds therefore keep separate localStorage for the
            // same profile, which is accepted: the isolated build is a different mode.
            // Those file areas are not encrypted; only the SQLite store takes a key.
            // The storage process is Linux only, like the rest of the tier; elsewhere the
            // isolated mode keeps the SQLite store.
            #[cfg(target_os = "linux")]
            let local: Arc<dyn gosub_engine::storage::LocalStore> = if isolated {
                let dir = data_dir.join("local-storage");
                Arc::new(
                    gosub_engine::storage::ServiceLocalStore::new(&dir)
                        .map_err(|e| anyhow::anyhow!("local store service in {}: {e:?}", dir.display()))?,
                )
            } else {
                Arc::new(open_local_db()?)
            };
            #[cfg(not(target_os = "linux"))]
            let local: Arc<dyn gosub_engine::storage::LocalStore> = Arc::new(open_local_db()?);
            ZoneServices {
                storage: Arc::new(StorageService::new(local, Arc::new(InMemorySessionStore::new()))),
                cookie_store: Some(store),
                cookie_jar: None,
                partition_policy: PartitionPolicy::None,
                places: Some(places.clone()),
                dns_cache: DnsCache::Shared,
            }
        };

        let zone = engine
            .zone_builder()
            .config(zone_cfg)
            .id(ZoneId::from(profile.zone_id()))
            .services(zone_services)
            .known_hosts(known_hosts.clone())
            .client_identities(client_identities.clone())
            .create()
            .map_err(|e| anyhow::anyhow!("create_zone: {e:?}"))?;
        let cookies = zone_jar(&engine, zone.id, private_jar, cookie_store.as_ref())?;

        Ok(Self {
            places,
            known_hosts,
            client_identities,
            cookies,
            engine,
            zone,
            compositor,
            redraw_rx: Some(rx_redraw),
            event_rx: Some(event_rx),
            resource_rx: Some(resource_rx),
            closing: Vec::new(),
        })
    }

    /// Stop the engine and wait for it: every tab's worker has exited, and the zone's
    /// fetcher and the I/O thread are down, when this returns. Blocks on the runtime.
    ///
    /// Dropping the engine instead leaves the workers winding down on the runtime's
    /// threads after the caller has moved on. A host that exits right after races them:
    /// SQLCipher's exit-time cleanup frees what a worker closing its database still uses.
    pub fn shutdown(self, rt: &Runtime) {
        let Self {
            mut engine, zone, closing, ..
        } = self;
        rt.block_on(async {
            // Closed tabs have left the zone; `close_zone` does not wait for them.
            for stopping in closing {
                let _ = stopping.await;
            }
            engine.close_zone(zone).await;
            if let Err(e) = engine.shutdown().await {
                log::warn!("engine shutdown: {e:?}");
            }
        });
    }

    /// Bookmarks + visited history (star button, bookmarks bar, URL completion).
    pub fn places(&self) -> gosub_engine::places::PlacesHandle {
        self.places.clone()
    }

    /// Forget every visited page. Bookmarks stay.
    pub fn clear_history(&self) {
        self.places.clear_history();
    }

    /// Forget every cookie of this zone, on disk too. Open pages keep what they already
    /// read; their next request goes out without.
    pub fn clear_cookies(&self) {
        self.cookies.write().clear();
    }

    /// Trust the certificate a refused visit to `url` was shown (`fingerprint`, from
    /// `BeaconEvent::CertificateChanged`) in place of the one pinned there, so the next visit
    /// goes through. Exactly that certificate: whatever the server shows after it is held
    /// to it. False for a page whose protocol pins nothing.
    pub fn trust_certificate(&self, url: &url::Url, fingerprint: &[u8; 32]) -> bool {
        let Some((host, port)) = key_for(url) else {
            return false;
        };
        self.known_hosts.remember(&host, port, &CertPin::from_digest(fingerprint));
        true
    }

    /// Make an identity called `name` for the place a server asked for one at `url` (from
    /// `BeaconEvent::IdentityAsked`), replacing one already there, so the next visit
    /// presents it. It covers the host and port of `url` and every path at or below its
    /// path. False for a page whose protocol presents none, or when making it failed.
    /// Always false without the `gemini` feature.
    pub fn make_identity(&self, url: &url::Url, name: &str) -> bool {
        let Some(scope) = IdentityScope::for_url(url) else {
            return false;
        };
        #[cfg(not(feature = "gemini"))]
        {
            let _ = (scope, name);
            false
        }
        #[cfg(feature = "gemini")]
        match ClientIdentity::generate(scope, name) {
            Ok(identity) => {
                self.client_identities.add(identity);
                true
            }
            Err(e) => {
                log::warn!("could not make an identity for {url}: {e}");
                false
            }
        }
    }

    /// Stop presenting the identity `url` would present. Whether there was one.
    pub fn forget_identity(&self, url: &url::Url) -> bool {
        let port = key_for(url).map(|(_, port)| port);
        let Some(identity) = port.and_then(|port| self.client_identities.for_url(url, port)) else {
            return false;
        };
        self.client_identities.remove(&identity.scope);
        true
    }

    /// Have the engine ask before a name goes to the system's DNS, with
    /// `dns.remote.fallback = ask` (`BeaconEvent::DnsQuestionChanged`). Only for a frontend
    /// that shows the question: without this `ask` acts as `off`. Before the first tab, so no
    /// lookup goes before it. Blocks on the runtime.
    pub fn enable_dns_question(&self, rt: &Runtime) {
        rt.block_on(self.engine.set_dns_fallback_prompt(true));
    }

    /// The question the engine has out, for `Beacon::sync_dns_question`.
    pub fn dns_question(&self) -> Option<DnsFallbackQuestion> {
        self.engine.dns_fallback_question()
    }

    /// Give the engine the answer from `Beacon::answer_dns_question`. An allow starts the
    /// loads that failed waiting for it again.
    pub fn answer_dns_question(&self, rt: &Runtime, token: u64, answer: DnsFallbackAnswer) {
        // The engine tells the waiting tabs from a task.
        let _guard = rt.enter();
        self.engine.answer_dns_fallback(token, answer);
    }

    /// Whether `input`, typed into the address bar, is an address or words to search for.
    /// A single word is an address only when it was visited as a host before.
    pub fn classify_address(&self, input: &str) -> anyhow::Result<Address> {
        classify_typed(input, self.places.as_ref())
    }

    /// What to load for `input`, typed into the address bar. Only for typed text: a URL the
    /// shell holds goes straight to [`GosubAddressParser::parse_address`].
    pub fn resolve_typed(&self, input: &str) -> String {
        resolve_typed(input, self.places.as_ref(), self.settings())
    }

    /// The engine's settings store (backs the `gosub://config` page).
    pub fn settings(&self) -> &gosub_engine::Config {
        self.engine.settings()
    }

    /// A new receiver on the engine's event stream, for a task waiting on one answer (see
    /// [`crate::source_page::load`]). The window's own receiver is taken once and pumped.
    pub fn subscribe_events(&self) -> broadcast::Receiver<EngineEvent> {
        self.engine.subscribe_events()
    }

    /// The renderer processes running, for the Processes tab. Empty unless pages render
    /// out of process.
    pub fn renderers(&self) -> Vec<crate::processes::RendererInfo> {
        #[cfg(target_os = "linux")]
        if let Some(pool) = self.engine.renderer_pool() {
            return pool
                .snapshot()
                .into_iter()
                .map(|status| crate::processes::RendererInfo {
                    pid: status.pid.max(0) as u32,
                    site: status.key.site,
                    tabs: status.tabs,
                })
                .collect();
        }
        Vec::new()
    }

    /// How confined the renderers are, in a few words, when they run at all.
    pub fn renderer_tier(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        return self.engine.renderer_process_tier().map(|tier| crate::processes::tier_label(&tier));
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// Take the engine event stream (navigation, redraw, hover, …). Only the first
    /// caller receives the receiver that was subscribed before zone creation.
    pub fn take_event_rx(&mut self) -> Option<broadcast::Receiver<EngineEvent>> {
        self.event_rx.take()
    }

    /// Take the resource event stream (per-request fetch detail for the developer panel).
    /// Only the first caller receives it.
    pub fn take_resource_rx(&mut self) -> Option<broadcast::Receiver<gosub_engine::events::ResourceUpdate>> {
        self.resource_rx.take()
    }

    /// Take the redraw notification receiver (drains compositor frame notifications).
    /// Only the first caller receives it.
    pub fn take_redraw_rx(&mut self) -> Option<mpsc::UnboundedReceiver<()>> {
        self.redraw_rx.take()
    }

    /// Create a fresh engine tab in the default zone. Blocks on the runtime.
    ///
    /// `viewport` is the initial size in CSS px, from `viewport_for_new_tab()`: a hidden
    /// `GtkStack` page is never allocated, so its GLArea's resize handler (the only other
    /// `SetViewport` source) does not fire until the tab is first shown. Without an initial
    /// viewport, background tabs lay out and rasterize at the wrong size and must fully
    /// re-render on switch. `None` is safe — the engine applies its own non-zero fallback —
    /// but prefer a real size, since a viewport that differs when the tab is first shown
    /// costs a full cache drop and re-layout.
    pub fn create_tab(&mut self, rt: &Runtime, title: Option<&str>, viewport: Option<(u32, u32)>) -> anyhow::Result<TabHandle> {
        let title = tab_title(self.settings(), title);
        let mut builder = self.zone.tab_builder().title(title);
        // Falls back to the first GTK resize when the window has no allocation yet.
        if let Some((w, h)) = viewport {
            builder = builder.viewport(gosub_render_pipeline::render::Viewport::new(0, 0, w, h));
        }

        let tab = rt.block_on(builder.create())?;
        Ok(tab)
    }

    /// Close an engine tab without waiting for its worker. The zone gives its slot back
    /// at once; a tab only told `CloseTab` stays counted against `max_tabs`. `shutdown`
    /// waits for the worker.
    pub fn close_tab(&mut self, rt: &Runtime, tab_id: gosub_engine::tab::TabId) {
        if let Some(stopping) = self.zone.detach_tab(tab_id) {
            self.closing.retain(|h| !h.is_finished());
            self.closing.push(rt.spawn(stopping));
        }
    }
}

/// The jar the engine gave the zone: the one passed in for a private zone, the vault's when
/// one runs, else the store's, which hands every caller the same live jar.
fn zone_jar<C: BeaconConfig>(
    engine: &GosubEngine<C>,
    zone: ZoneId,
    private_jar: Option<CookieJarHandle>,
    store: Option<&CookieStoreHandle>,
) -> anyhow::Result<CookieJarHandle> {
    if let Some(jar) = private_jar {
        return Ok(jar);
    }
    #[cfg(target_os = "linux")]
    if let Some(vault) = engine.cookie_vault() {
        return Ok(gosub_engine::cookie_vault::client::VaultCookieJar::new(vault.clone(), zone).handle());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = engine;
    store
        .and_then(|store| store.jar_for(zone))
        .ok_or_else(|| anyhow::anyhow!("no cookie jar for zone {zone}"))
}

/// A new tab's title: `title`, else `useragent.tab.default_title`.
pub fn tab_title(settings: &gosub_engine::Config, title: Option<&str>) -> String {
    title.map_or_else(|| settings.get_string("useragent.tab.default_title"), str::to_string)
}

/// Whether a window with `open` tabs is at `useragent.tab.max_opened` (-1 is unlimited).
pub fn tab_limit_reached(settings: &gosub_engine::Config, open: usize) -> bool {
    usize::try_from(settings.get_sint("useragent.tab.max_opened")).is_ok_and(|max| open >= max)
}

/// Beacon's own versions of the engine's home, help and not-found pages, or the engine's.
const BEACON_PAGES: &str = "useragent.general.beacon_pages";

/// Beacon's settings, merged into the engine's store under `useragent`.
pub(crate) fn beacon_settings() -> gosub_engine::Config {
    gosub_engine::Config::new(vec![
        gosub_engine::SettingInfo {
            label: Some("Home page".to_string()),
            ..gosub_engine::SettingInfo::new(
                "general.homepage",
                "Page the Home button navigates to.",
                gosub_engine::Setting::String("gosub://home".to_string()),
            )
        },
        gosub_engine::SettingInfo {
            label: Some("Beacon pages".to_string()),
            ..gosub_engine::SettingInfo::new(
                "general.beacon_pages",
                "Show Beacon's own gosub://home, gosub://help and page-not-found; off shows the engine's built-in ones.",
                gosub_engine::Setting::Bool(true),
            )
        },
        gosub_engine::SettingInfo {
            label: Some("Search engine".to_string()),
            constraint: Some(gosub_engine::Constraint::Enum(
                crate::search::PRESETS
                    .iter()
                    .map(|(id, ..)| id.to_string())
                    .chain([crate::search::CUSTOM.to_string()])
                    .collect(),
            )),
            choices: crate::search::PRESETS
                .iter()
                .map(|(id, name, _)| gosub_engine::Choice {
                    value: id.to_string(),
                    label: Some(name.to_string()),
                    description: None,
                })
                .chain([gosub_engine::Choice {
                    value: crate::search::CUSTOM.to_string(),
                    label: Some("Custom".to_string()),
                    description: Some("The search URL below.".to_string()),
                }])
                .collect(),
            ..gosub_engine::SettingInfo::new(
                "search.engine",
                "Where words typed into the address bar are searched for.",
                gosub_engine::Setting::String(crate::search::PRESETS[0].0.to_string()),
            )
        },
        gosub_engine::SettingInfo {
            label: Some("Custom search URL".to_string()),
            ..gosub_engine::SettingInfo::new(
                "search.custom_url",
                "Search URL for the custom engine, with {searchTerms} where the words go.",
                gosub_engine::Setting::String(String::new()),
            )
        },
    ])
}

/// Whether `input`, typed into the address bar, is an address or words to search for, with
/// `places` as the history that makes a single word an address.
fn classify_typed(input: &str, places: &dyn gosub_engine::places::Places) -> anyhow::Result<Address> {
    GosubAddressParser::parse(input, &|host| visited_scheme(places, host))
}

/// What to load for `input`, typed into the address bar: the search engine's results for
/// words, the URL for an address. An address with a render mode, and input that is neither,
/// come back as typed, for [`GosubAddressParser::parse_address`] to load or to report.
fn resolve_typed(input: &str, places: &dyn gosub_engine::places::Places, settings: &gosub_engine::Config) -> String {
    match classify_typed(input, places) {
        Ok(Address::Search(words)) => match SearchEngine::for_search(settings).url_for(&words) {
            Ok(url) => url.to_string(),
            Err(e) => {
                log::warn!("search for {words:?}: {e}");
                input.to_string()
            }
        },
        Ok(Address::Url(GosubRenderMode::Rendered, url)) => url.to_string(),
        Ok(Address::Url(..)) | Err(_) => input.trim().to_string(),
    }
}

/// The scheme `host` was visited over, when a page on it (without a port) is in `places`.
fn visited_scheme(places: &dyn gosub_engine::places::Places, host: &str) -> Option<String> {
    places
        .query_visited(&format!("://{host}/"), 20)
        .into_iter()
        .filter_map(|page| url::Url::parse(&page.url).ok())
        .find(|url| url.host_str() == Some(host) && url.port().is_none())
        .map(|url| url.scheme().to_string())
}

/// Identify as Beacon on the wire; the engine alone would send only its Gosub token. Set for
/// this run only, so the next version's default replaces it; a UA the user stored wins.
fn seed_user_agent(settings: &gosub_engine::Config) {
    if !settings.get_string("net.user_agent").is_empty() {
        return;
    }
    let ua = gosub_engine::net::default_user_agent(Some(concat!("Beacon/", env!("CARGO_PKG_VERSION"))));
    if let Err(e) = settings.set_transient("net.user_agent", gosub_engine::Setting::String(ua)) {
        log::warn!("failed to set net.user_agent: {e:?}");
    }
}

/// A page that is Beacon's `html` while [`BEACON_PAGES`] is on, and declines otherwise.
fn beacon_page(html: String) -> gosub_engine::internal_pages::PageProvider {
    Arc::new(move |req: &gosub_engine::internal_pages::PageRequest<'_>| {
        req.settings
            .get_bool(BEACON_PAGES)
            .then(|| gosub_engine::internal_pages::PageResponse::html(html.clone()))
    })
}

/// gosub://home with the build's version and the lighthouse filled in.
fn home_html() -> String {
    include_str!("../resources/home.html")
        .replace("{{VERSION}}", env!("CARGO_PKG_VERSION"))
        .replace("{{LOGO}}", &svg_data_url(include_str!("../resources/lighthouse.svg")))
}

/// `svg` as a `data:` URL for an `<img>` in a double-quoted attribute. An `<img>` rather than
/// inline `<svg>`, because the engine sizes and clips inline SVG wrongly.
fn svg_data_url(svg: &str) -> String {
    let mut out = String::from("data:image/svg+xml,");
    for c in svg.trim().chars() {
        match c {
            '%' => out.push_str("%25"),
            '#' => out.push_str("%23"),
            '"' => out.push_str("%22"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            _ => out.push(c),
        }
    }
    out
}

/// Minimal HTML escaping for the bookmarks page.
fn html_escape(s: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use gosub_engine::internal_pages::{PageRequest, TabView};

    fn serve(provider: &gosub_engine::internal_pages::PageProvider, settings: &gosub_engine::Config) -> Option<String> {
        let url = url::Url::parse("gosub://home").unwrap();
        let req = PageRequest {
            name: "home",
            url: &url,
            settings,
            tab: &TabView::default(),
            initiator: None,
            form: None,
        };
        provider(&req).map(|page| page.html)
    }

    #[test]
    fn a_host_is_visited_over_the_scheme_of_its_pages() {
        use gosub_engine::places::Places;

        let places = gosub_engine::places::MemoryPlaces::new();
        places.record_visit("http://jira/browse/GOS-1", "");
        places.record_visit("https://wiki:8443/", "");
        places.record_visit("https://example.com/?next=http://intranet/", "");

        assert_eq!(visited_scheme(&places, "jira").as_deref(), Some("http"));
        assert_eq!(visited_scheme(&places, "wiki"), None, "only over a port");
        assert_eq!(visited_scheme(&places, "intranet"), None, "only named in a query");
        assert_eq!(visited_scheme(&places, "weather"), None);
    }

    #[test]
    fn typed_text_resolves_to_a_search_or_an_address() {
        use gosub_engine::places::Places;

        let places = gosub_engine::places::MemoryPlaces::new();
        places.record_visit("http://jira/", "");
        let settings = gosub_engine::Config::new(Vec::new());
        settings.merge(&beacon_settings(), "useragent");

        let resolve = |input: &str| resolve_typed(input, &places, &settings);
        assert_eq!(resolve("rust lang"), "https://html.duckduckgo.com/html/?q=rust+lang");
        assert_eq!(resolve("weather"), "https://html.duckduckgo.com/html/?q=weather");
        assert_eq!(resolve("jira"), "http://jira/", "visited, over the scheme it was visited with");
        assert_eq!(resolve(" example.com "), "https://example.com/");
        assert_eq!(resolve(" view-source:example.com "), "view-source:example.com");
        assert_eq!(resolve("https://exa mple.com"), "https://exa mple.com", "left for the error page");

        settings
            .set_transient(crate::search::ENGINE_KEY, gosub_engine::Setting::String("brave".into()))
            .unwrap();
        assert_eq!(resolve("weather"), "https://search.brave.com/search?q=weather");
    }

    #[test]
    fn the_search_engine_defaults_to_duckduckgo_and_takes_only_known_ones() {
        let settings = gosub_engine::Config::new(Vec::new());
        settings.merge(&beacon_settings(), "useragent");
        assert_eq!(SearchEngine::from_settings(&settings).name(), "DuckDuckGo");

        settings
            .set_transient(crate::search::ENGINE_KEY, gosub_engine::Setting::String("google".into()))
            .unwrap_err();
        settings
            .set_transient(crate::search::ENGINE_KEY, gosub_engine::Setting::String("mojeek".into()))
            .unwrap();
        assert_eq!(SearchEngine::from_settings(&settings).name(), "Mojeek");
    }

    #[test]
    fn beacons_pages_give_way_to_the_engines_when_switched_off() {
        let settings = gosub_engine::Config::new(Vec::new());
        settings.merge(&beacon_settings(), "useragent");
        let home = beacon_page("BEACON".to_string());

        assert_eq!(serve(&home, &settings).as_deref(), Some("BEACON"), "on by default");
        settings.set_transient(BEACON_PAGES, gosub_engine::Setting::Bool(false)).unwrap();
        assert_eq!(serve(&home, &settings), None, "declines, so the engine's page answers");
    }

    #[test]
    fn an_untitled_tab_takes_the_default_title_setting() {
        let settings = gosub_engine::Config::new(vec![gosub_engine::SettingInfo::new(
            "useragent.tab.default_title",
            "",
            gosub_engine::Setting::String("New Tab".into()),
        )]);
        settings
            .set_transient("useragent.tab.default_title", gosub_engine::Setting::String("Blank".into()))
            .unwrap();

        assert_eq!(tab_title(&settings, None), "Blank");
        assert_eq!(tab_title(&settings, Some("Image")), "Image", "a given title wins");
    }

    #[test]
    fn max_opened_caps_the_tabs_of_a_window() {
        let settings = gosub_engine::Config::new(vec![gosub_engine::SettingInfo::new(
            "useragent.tab.max_opened",
            "",
            gosub_engine::Setting::SInt(-1),
        )]);
        assert!(!tab_limit_reached(&settings, 500), "-1 is unlimited");

        settings
            .set_transient("useragent.tab.max_opened", gosub_engine::Setting::SInt(3))
            .unwrap();
        assert!(!tab_limit_reached(&settings, 2));
        assert!(tab_limit_reached(&settings, 3));
        assert!(tab_limit_reached(&settings, 4));
    }

    fn settings_with_ua_schema() -> gosub_engine::Config {
        let settings = gosub_engine::Config::new(vec![gosub_engine::SettingInfo::new(
            "net.user_agent",
            "",
            gosub_engine::Setting::String(String::new()),
        )]);
        settings.set_storage(Box::new(gosub_engine::config_storage::MemoryStorageAdapter::new()));
        settings
    }

    #[test]
    fn the_default_user_agent_is_not_stored() {
        let settings = settings_with_ua_schema();
        seed_user_agent(&settings);

        assert!(settings
            .get_string("net.user_agent")
            .ends_with(concat!(" Beacon/", env!("CARGO_PKG_VERSION"))));
        assert!(!settings.is_overridden("net.user_agent"), "an upgrade must bring its own default");
    }

    #[test]
    fn a_stored_user_agent_is_kept() {
        let settings = settings_with_ua_schema();
        settings
            .set("net.user_agent", gosub_engine::Setting::String("Custom/1.0".into()))
            .unwrap();
        seed_user_agent(&settings);

        assert_eq!(settings.get_string("net.user_agent"), "Custom/1.0");
    }

    #[test]
    fn home_carries_the_lighthouse_as_an_svg_data_url() {
        let home = home_html();
        assert!(!home.contains("{{"), "every placeholder is filled");
        let src = home.split(r#"class="logo" src=""#).nth(1).unwrap().split('"').next().unwrap();
        assert!(src.starts_with("data:image/svg+xml,%3Csvg "));
        assert!(!src.contains(['#', '<', '>']));
    }

    /// `clear_cookies` clears the jar `jar_for` hands out, which must be the zone's own and
    /// must take the clear to disk.
    #[test]
    fn clearing_the_stores_jar_empties_the_database() {
        let dir = std::env::temp_dir().join(format!("beacon-cookies-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cookies.db");
        let zone = ZoneId::new();
        let url = url::Url::parse("https://example.org/").unwrap();
        let mut headers = http::HeaderMap::new();
        headers.append("set-cookie", "session=1; Max-Age=3600".parse().unwrap());

        let store: CookieStoreHandle = SqliteCookieStore::open(path.clone(), None).unwrap().into();
        let tabs_jar = store.jar_for(zone).unwrap();
        tabs_jar.write().store_response_cookies(&url, &headers, None);
        assert!(!tabs_jar.read().get_all_cookies().is_empty());
        store.jar_for(zone).unwrap().write().clear();
        assert!(tabs_jar.read().get_all_cookies().is_empty(), "the zone's jar is the one cleared");
        drop((tabs_jar, store));

        let reopened: CookieStoreHandle = SqliteCookieStore::open(path, None).unwrap().into();
        assert!(reopened.jar_for(zone).unwrap().read().get_all_cookies().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
