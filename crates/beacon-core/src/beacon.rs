//! The browser's reaction to the engine.
//!
//! [`Beacon`] owns the mapping between engine tabs and ours, the download list, and the
//! MRU / closed-tab state, and shares the tab manager with the frontend. Its job is
//! [`Beacon::on_engine_event`]: take one `EngineEvent`, update the tabs, and say what
//! changed in terms a frontend can draw — see [`crate::event::BeaconEvent`].
//!
//! Everything here used to live in the GTK window's `handle_engine_event`, interleaved
//! with widget calls, which meant none of it could be exercised without a display.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gosub_engine::events::{
    CursorShape, DnsFallbackAnswer, DnsFallbackQuestion, EngineEvent, NavigationEvent, PickerKind as EnginePickerKind, SecurityOutcome,
    TabCommand as EngineTabCommand,
};

use crate::command::BeaconCommand;
use crate::dns_question::{Choice, DnsQuestion};
use crate::download::{DownloadState, Downloads};
use crate::event::{BeaconEvent, Cursor, PickerKind};
use crate::platform::Platform;
use crate::state::{ClosedTabs, MruList};
use crate::tab::{GosubTabManager, TabId};

/// The engine's own tab identifier.
pub type EngineTabId = gosub_engine::tab::TabId;

/// Frame rate to ask the engine for when a tab starts drawing again. Android asks for 60: a
/// finger drags the page directly, and 30 reads as stutter there in a way a wheel does not.
pub const DRAW_FPS: u16 = if cfg!(target_os = "android") { 60 } else { 30 };

/// Browser state that reacts to the engine.
pub struct Beacon {
    /// Shared with the frontend, which also reads it to build the tab strip.
    tabs: Arc<Mutex<GosubTabManager>>,
    /// Engine tab id → our tab id, for routing engine events.
    engine_tabs: HashMap<EngineTabId, TabId>,
    downloads: Downloads,
    dns_question: DnsQuestion,
    mru: MruList,
    closed: ClosedTabs,
    /// Talking to the engine is async, so applying a command needs somewhere to run the
    /// send. The frontend supplies its runtime rather than this crate owning one.
    rt: tokio::runtime::Handle,
    /// The desktop, as far as the browser is concerned. `Rc` because this and the frontend
    /// that implements it both live on the main thread.
    platform: Rc<dyn Platform>,
}

impl Beacon {
    pub fn new(tabs: Arc<Mutex<GosubTabManager>>, rt: tokio::runtime::Handle, platform: Rc<dyn Platform>) -> Self {
        Self {
            tabs,
            engine_tabs: HashMap::new(),
            downloads: Downloads::new(),
            dns_question: DnsQuestion::default(),
            mru: MruList::new(),
            closed: ClosedTabs::new(),
            rt,
            platform,
        }
    }

    /// Carry out a frontend gesture.
    pub fn apply(&mut self, command: BeaconCommand) -> Vec<BeaconEvent> {
        match command {
            BeaconCommand::Back => self.send_to_active(EngineTabCommand::GoBack),
            BeaconCommand::Forward(entry) => self.send_to_active(EngineTabCommand::GoForward { entry }),
            BeaconCommand::GoToHistoryEntry(entry) => self.send_to_active(EngineTabCommand::GoToHistoryEntry { entry }),
            BeaconCommand::Reload { ignore_cache } => self.send_to_active(EngineTabCommand::Reload { ignore_cache }),
            BeaconCommand::Stop => self.stop_active(),

            BeaconCommand::CopyText(text) => {
                self.platform.copy_text(&text);
                Vec::new()
            }
            // The frontend knows which row was clicked; where that download landed is ours
            // to remember. An id we have no record of is ignored rather than fatal.
            BeaconCommand::OpenDownload(id) => match self.downloads.get(id) {
                Some(entry) => {
                    self.platform.open_path(&entry.path);
                    Vec::new()
                }
                None => vec![BeaconEvent::Log(format!("No such download: #{id}"))],
            },

            BeaconCommand::PinTab(tab_id) => {
                self.tabs.lock().unwrap().pin_tab(tab_id);
                vec![BeaconEvent::TabsChanged]
            }
            BeaconCommand::UnpinTab(tab_id) => {
                self.tabs.lock().unwrap().unpin_tab(tab_id);
                vec![BeaconEvent::TabsChanged]
            }
        }
    }

    /// Send an engine command to the active tab, marking it loading on the way.
    ///
    /// The engine owns session history, so back/forward/reload are just asks: it answers
    /// with `HistoryChanged` and the usual navigation events, which come back through
    /// [`Self::on_engine_event`].
    /// Stop the active tab's load. Not a navigation, so unlike [`Self::send_to_active`] it does
    /// not mark the tab loading -- it did, and pressing Stop left the button on Stop. The tab
    /// stops loading here and now: the engine drops a cancelled load without reporting back.
    fn stop_active(&mut self) -> Vec<BeaconEvent> {
        let Some(tab_id) = self.active() else {
            return Vec::new();
        };
        let handle = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|tab| tab.tab_handle());
        if let Some(handle) = handle {
            self.rt.spawn(async move {
                let _ = handle.send(EngineTabCommand::CancelNavigation).await;
            });
        }
        crate::timeline::stopped(tab_id, crate::devtools::now_ms());
        self.with_tab(tab_id, |tab| tab.set_loading(false));
        vec![
            BeaconEvent::LoadProgress(tab_id, None),
            BeaconEvent::LoadingChanged(tab_id, false),
            BeaconEvent::TabsChanged,
        ]
    }

    fn send_to_active(&mut self, command: EngineTabCommand) -> Vec<BeaconEvent> {
        let Some(tab_id) = self.active() else {
            return Vec::new();
        };
        let handle = {
            let manager = self.tabs.lock().unwrap();
            let Some(tab) = manager.get_tab(tab_id) else {
                return Vec::new();
            };
            tab.tab_handle()
        };
        // Check for the handle BEFORE marking the tab loading. The other order -- which this
        // carried over from the GTK original -- left a tab that had no engine handle yet
        // spinning forever, because nothing would ever arrive to clear it.
        let Some(handle) = handle else {
            return vec![BeaconEvent::Log("Tab has no engine handle yet".into())];
        };
        {
            let mut manager = self.tabs.lock().unwrap();
            if let Some(mut tab) = manager.get_tab(tab_id) {
                tab.set_loading(true);
                manager.update_tab(tab_id, &tab);
            }
        }
        // A tab's drawing is suspended until asked to resume, and navigating does not
        // implicitly resume it -- so without this the page loads and the engine then
        // composites nothing, forever. Every navigation needs the follow-up.
        self.rt.spawn(async move {
            let _ = handle.send(command).await;
            let _ = handle.send(EngineTabCommand::ResumeDrawing { fps: DRAW_FPS }).await;
        });
        vec![BeaconEvent::LoadingChanged(tab_id, true), BeaconEvent::TabsChanged]
    }

    /// Install the real platform. A frontend whose implementation needs its own window
    /// cannot supply one at construction time -- the window does not exist yet -- so
    /// `Beacon` starts on [`crate::platform::NullPlatform`] and this swaps it in.
    pub fn set_platform(&mut self, platform: Rc<dyn Platform>) {
        self.platform = platform;
    }

    pub fn tabs(&self) -> &Arc<Mutex<GosubTabManager>> {
        &self.tabs
    }

    pub fn downloads(&self) -> &Downloads {
        &self.downloads
    }

    pub fn downloads_mut(&mut self) -> &mut Downloads {
        &mut self.downloads
    }

    /// The question about the system's DNS to show the user, if one is out.
    pub fn dns_question(&self) -> Option<&DnsFallbackQuestion> {
        self.dns_question.get()
    }

    /// Bring the question in step with the one the engine has out
    /// (`BrowserEngine::dns_question`). The engine does not say that it no longer needs an
    /// answer, so a frontend calls this at least every [`crate::dns_question::CHECK_EVERY`]
    /// while it shows one, and after it missed engine events.
    pub fn sync_dns_question(&mut self, out: Option<DnsFallbackQuestion>) -> Vec<BeaconEvent> {
        dns_question_changed(self.dns_question.sync(out, Instant::now()))
    }

    /// The user answered the question: what goes to `BrowserEngine::answer_dns_question`.
    /// `None` when nothing was out, or the question stays (see [`crate::dns_question`]).
    pub fn answer_dns_question(&mut self, choice: Choice) -> Option<(u64, DnsFallbackAnswer)> {
        self.dns_question.answer(choice, Instant::now())
    }

    pub fn mru(&self) -> &MruList {
        &self.mru
    }

    pub fn mru_mut(&mut self) -> &mut MruList {
        &mut self.mru
    }

    pub fn closed(&self) -> &ClosedTabs {
        &self.closed
    }

    pub fn closed_mut(&mut self) -> &mut ClosedTabs {
        &mut self.closed
    }

    /// Remember that `engine_id` backs `tab_id`.
    pub fn bind_engine_tab(&mut self, engine_id: EngineTabId, tab_id: TabId) {
        self.engine_tabs.insert(engine_id, tab_id);
    }

    pub fn unbind_engine_tab(&mut self, engine_id: EngineTabId) {
        if let Some(tab) = self.engine_tabs.remove(&engine_id) {
            crate::page_report::forget(tab);
            crate::timeline::forget(tab);
        }
    }

    /// Our tab id for an engine tab, if we still have one. Events for tabs we have already
    /// forgotten are dropped rather than treated as errors: the engine and the shell close
    /// tabs independently, so in-flight events for a closed tab are normal.
    pub fn tab_for_engine(&self, engine_id: EngineTabId) -> Option<TabId> {
        self.engine_tabs.get(&engine_id).copied()
    }

    /// The tab the user is looking at.
    pub fn active(&self) -> Option<TabId> {
        self.tabs.lock().unwrap().active()
    }

    /// Translate one engine event into what the frontend should reflect, applying any tab
    /// state changes on the way.
    pub fn on_engine_event(&mut self, evt: EngineEvent) -> Vec<BeaconEvent> {
        self.on_engine_event_inner(evt)
    }

    /// One per-resource event from the engine's resource stream. Folded into the
    /// developer panel's request log and otherwise dropped: a frontend has nothing to
    /// redraw for a subresource fetch, and a `BeaconEvent` per request would mean a repaint
    /// per request on a page with two hundred of them. The panel reads the log when it
    /// feels like it.
    pub fn on_resource_update(&mut self, update: gosub_engine::events::ResourceUpdate) {
        crate::devtools::record_resource(self.tab_for_engine(update.tab_id), &update.event);
    }

    fn on_engine_event_inner(&mut self, evt: EngineEvent) -> Vec<BeaconEvent> {
        match evt {
            EngineEvent::Redraw { .. } => vec![BeaconEvent::Redraw],

            EngineEvent::Navigation { tab_id, event } => match self.tab_for_engine(tab_id) {
                Some(our_id) => self.on_navigation(our_id, event),
                None => Vec::new(),
            },

            EngineEvent::FavIconChanged { tab_id, favicon } => {
                let Some(our_id) = self.tab_for_engine(tab_id) else {
                    return Vec::new();
                };
                self.with_tab(our_id, |tab| tab.set_favicon(Some(favicon)));
                vec![BeaconEvent::FaviconChanged(our_id), BeaconEvent::TabsChanged]
            }

            EngineEvent::TitleChanged { tab_id, title } => {
                let Some(our_id) = self.tab_for_engine(tab_id) else {
                    return Vec::new();
                };
                self.with_tab(our_id, |tab| tab.set_title(&title));
                vec![BeaconEvent::TitleChanged(our_id, title), BeaconEvent::TabsChanged]
            }

            EngineEvent::HoverUrl { tab_id, url } => match self.tab_for_engine(tab_id) {
                Some(our_id) => vec![BeaconEvent::HoverUrl(our_id, url)],
                None => Vec::new(),
            },

            EngineEvent::CursorChanged { tab_id, cursor } => {
                let Some(our_id) = self.tab_for_engine(tab_id) else {
                    return Vec::new();
                };
                let cursor = match cursor {
                    CursorShape::Pointer => Cursor::Pointer,
                    CursorShape::Text => Cursor::Text,
                    CursorShape::Resize => Cursor::Resize,
                    CursorShape::Default => Cursor::Default,
                };
                vec![BeaconEvent::CursorChanged(our_id, cursor)]
            }

            EngineEvent::PickerRequested {
                tab_id,
                kind,
                x,
                y,
                width,
                height,
                value,
                min,
                max,
                step,
            } => match self.tab_for_engine(tab_id) {
                Some(our_id) => vec![BeaconEvent::PickerRequested {
                    tab_id: our_id,
                    kind: match kind {
                        EnginePickerKind::Color => PickerKind::Color,
                        EnginePickerKind::Date => PickerKind::Date,
                        EnginePickerKind::Time => PickerKind::Time,
                        EnginePickerKind::DateTimeLocal => PickerKind::DateTimeLocal,
                        EnginePickerKind::Month => PickerKind::Month,
                        EnginePickerKind::Week => PickerKind::Week,
                    },
                    x,
                    y,
                    width,
                    height,
                    value,
                    min,
                    max,
                    step,
                }],
                None => Vec::new(),
            },

            EngineEvent::FormInvalid {
                tab_id,
                x,
                y,
                width,
                height,
                message,
            } => match self.tab_for_engine(tab_id) {
                Some(our_id) => vec![BeaconEvent::FormInvalid {
                    tab_id: our_id,
                    x,
                    y,
                    width,
                    height,
                    message,
                }],
                None => Vec::new(),
            },

            // The tab's engine worker died. The tab stays in the strip, marked crashed, so
            // the frontend can offer to reload it rather than taking the browser down.
            EngineEvent::TabCrashed { tab_id, error, .. } => {
                let Some(our_id) = self.tab_for_engine(tab_id) else {
                    return Vec::new();
                };
                self.unbind_engine_tab(tab_id);
                self.with_tab(our_id, |tab| {
                    tab.set_loading(false);
                    tab.set_crashed(Some(error.clone()));
                });
                vec![
                    BeaconEvent::Log(format!("Tab crashed: {error}")),
                    BeaconEvent::TabCrashed(our_id, error),
                    BeaconEvent::TabsChanged,
                    BeaconEvent::NavStateChanged(our_id),
                ]
            }

            // A renderer process (one per site) died or could not start. The engine replaces
            // it on the tabs' next render, so they recover on their own; until then they are
            // blank by design. When the error names the fork server the tab could not be
            // rendered at all, which is the engine's "no fallback for page content" rule.
            EngineEvent::RendererCrashed { site, tabs, error, .. } => {
                vec![BeaconEvent::Log(format!(
                    "Renderer for {site} crashed ({} tab(s), replaced on the next render): {error}",
                    tabs.len()
                ))]
            }

            EngineEvent::DownloadRequested {
                tab_id,
                offer,
                url,
                suggested_filename,
                total_bytes,
                ..
            } => {
                let Some(our_id) = self.tab_for_engine(tab_id) else {
                    return Vec::new();
                };
                let size = total_bytes.map(|b| format!(" ({b} bytes)")).unwrap_or_default();
                vec![
                    BeaconEvent::Log(format!("Download offered: {suggested_filename}{size}")),
                    BeaconEvent::DownloadOffered {
                        tab_id: our_id,
                        offer,
                        url: url.to_string(),
                        suggested_filename,
                        total_bytes,
                    },
                ]
            }

            EngineEvent::DownloadProgress {
                id,
                received_bytes,
                total_bytes,
                ..
            } => {
                self.downloads.update(id.0, |e| {
                    e.received = received_bytes;
                    e.total = total_bytes;
                });
                vec![BeaconEvent::DownloadChanged(id.0)]
            }

            EngineEvent::DownloadFinished {
                id, path, received_bytes, ..
            } => {
                self.downloads.update(id.0, |e| {
                    e.received = received_bytes;
                    e.state = DownloadState::Finished;
                });
                vec![
                    BeaconEvent::Log(format!("Download #{} finished: {} ({received_bytes} bytes)", id.0, path.display())),
                    BeaconEvent::DownloadChanged(id.0),
                ]
            }

            EngineEvent::DownloadFailed { id, error, .. } => {
                self.downloads.update(id.0, |e| e.state = DownloadState::Failed(error.clone()));
                vec![
                    BeaconEvent::Log(format!("Download #{} FAILED: {error}", id.0)),
                    BeaconEvent::DownloadChanged(id.0),
                ]
            }

            EngineEvent::DownloadCancelled { id, .. } => {
                self.downloads.update(id.0, |e| e.state = DownloadState::Cancelled);
                vec![
                    BeaconEvent::Log(format!("Download #{} cancelled", id.0)),
                    BeaconEvent::DownloadChanged(id.0),
                ]
            }

            EngineEvent::DnsFallbackAsked(question) => dns_question_changed(self.dns_question.ask(question, Instant::now())),

            _ => Vec::new(),
        }
    }

    fn on_navigation(&mut self, our_id: TabId, event: NavigationEvent) -> Vec<BeaconEvent> {
        let is_active = self.active() == Some(our_id);

        match event {
            // Every navigation, whoever started it: a link the page followed, a redirect, a
            // back/forward. Only the ones started here were marked loading before, so a tapped
            // link loaded under a Reload button.
            NavigationEvent::Started { url, nav_id } => {
                crate::page_report::navigation_started(our_id);
                crate::timeline::started(our_id, nav_id.0, url.as_str(), crate::devtools::now_ms());
                // Leaving for another address leaves the error page behind. The error
                // page itself arrives as a load of the failed address (the shell's
                // `LoadHtml` at that base URL), and a reload of it keeps the address
                // too; `Finished` tells those apart.
                self.with_tab(our_id, |tab| {
                    tab.set_loading(true);
                    tab.set_navigation(nav_id);
                    if tab.url().as_str() != url.as_str() {
                        tab.set_showing_error(false);
                    }
                });
                let mut out = vec![BeaconEvent::LoadingChanged(our_id, true), BeaconEvent::TabsChanged];
                if is_active {
                    // A small non-zero fraction, so the bar shows *something* the moment a
                    // load begins rather than staying empty until the first byte lands.
                    out.push(BeaconEvent::LoadProgress(our_id, Some(0.05)));
                }
                out
            }

            NavigationEvent::Progress {
                nav_id,
                received_bytes,
                expected_length,
                ..
            } => {
                crate::timeline::progressed(our_id, nav_id.0, crate::devtools::now_ms());
                if !is_active {
                    return Vec::new();
                }
                let fraction = match expected_length {
                    Some(total) if total > 0 => (received_bytes as f64 / total as f64).clamp(0.05, 0.98),
                    // Unknown length: park mid-way rather than pretending precision.
                    _ => 0.5,
                };
                vec![BeaconEvent::LoadProgress(our_id, Some(fraction))]
            }

            NavigationEvent::HistoryChanged { history } => {
                // The engine also moves the address bar target: on a back/forward traversal
                // the tab's URL is the entry we moved to, even while it is still loading.
                let current = history.current.and_then(|id| history.entries.get(id.0));
                let current_url = current.map(|e| e.url.clone());
                // And the title: the entry carries the document's, and this is the only place
                // an in-process page's title arrives -- the engine sends `TitleChanged` only for
                // pages rendered out of process. It follows `Finished`, which titled the tab
                // with its URL as a stand-in. An untitled page keeps that stand-in.
                let current_title = current.and_then(|e| e.title.clone()).filter(|t| !t.trim().is_empty());
                let url_for_event = current_url.clone();
                self.with_tab(our_id, |tab| {
                    tab.history_mut().update(history);
                    if let Some(url) = &current_url {
                        tab.set_url(url.clone());
                    }
                    if let Some(title) = &current_title {
                        tab.set_title(title);
                    }
                });
                let mut out = Vec::new();
                if let Some(url) = url_for_event {
                    out.push(BeaconEvent::UrlChanged(our_id, url));
                }
                if let Some(title) = current_title {
                    out.push(BeaconEvent::TitleChanged(our_id, title));
                    out.push(BeaconEvent::TabsChanged);
                }
                out.push(BeaconEvent::NavStateChanged(our_id));
                out
            }

            // Load ended without a page change (a download offer, a 204). The shell named the
            // tab after the address when the load began; the page that stays is the current
            // entry's, so the tab goes back to its address and title.
            NavigationEvent::Cancelled { nav_id, .. } => {
                crate::timeline::ended(our_id, nav_id.0, Some("cancelled"), crate::devtools::now_ms());
                let mut latest = false;
                let mut restored = (None, None);
                self.with_tab(our_id, |tab| {
                    latest = tab.is_latest_navigation(nav_id);
                    if latest {
                        tab.set_loading(false);
                        restored = tab.return_to_current_entry();
                    }
                });
                // A replaced navigation's end: the newer one is still loading.
                if !latest {
                    return Vec::new();
                }
                let mut out = vec![BeaconEvent::LoadingChanged(our_id, false), BeaconEvent::TabsChanged];
                let (url, title) = restored;
                if let Some(url) = url {
                    out.push(BeaconEvent::UrlChanged(our_id, url));
                }
                if let Some(title) = title {
                    out.push(BeaconEvent::TitleChanged(our_id, title));
                }
                if is_active {
                    out.push(BeaconEvent::LoadProgress(our_id, None));
                }
                out
            }

            NavigationEvent::Failed { url, error, nav_id } => {
                let cancelled = crate::error_page::is_cancellation(&error.to_string());
                if let Some(nav_id) = nav_id {
                    let outcome = if cancelled { "cancelled" } else { "failed" };
                    crate::timeline::ended(our_id, nav_id.0, Some(outcome), crate::devtools::now_ms());
                }
                self.with_tab(our_id, |tab| {
                    tab.set_loading(false);
                    // A replaced navigation's failure leaves the favicon to the newer one.
                    if nav_id.is_none_or(|id| tab.is_latest_navigation(id)) {
                        // Stopped, the page stays; failed, the error page has no favicon.
                        if cancelled {
                            tab.restore_favicon_before_load();
                        } else {
                            tab.forget_favicon_before_load();
                        }
                    }
                });
                if !cancelled {
                    self.with_tab(our_id, |tab| tab.set_showing_error(true));
                }
                let mut out = vec![BeaconEvent::LoadingChanged(our_id, false), BeaconEvent::TabsChanged];
                if is_active {
                    out.push(BeaconEvent::LoadProgress(our_id, None));
                }
                if let gosub_engine::LoadError::Tls {
                    fingerprint: Some(fingerprint),
                    ..
                } = &error
                {
                    if gosub_engine::net::protocols::known_hosts::key_for(&url).is_some() {
                        out.push(BeaconEvent::CertificateChanged(our_id, url.clone(), *fingerprint));
                    }
                }
                if let gosub_engine::LoadError::ClientCertificate {
                    url: asked_at,
                    status,
                    message,
                    presented,
                } = &error
                {
                    if let Ok(asked_at) = url::Url::parse(asked_at) {
                        out.push(BeaconEvent::IdentityAsked {
                            tab_id: our_id,
                            url: asked_at,
                            status: *status,
                            message: message.clone(),
                            presented: *presented,
                        });
                    }
                }
                out.push(BeaconEvent::NavigationFailed(our_id, url, error.to_string()));
                out
            }

            NavigationEvent::FailedUrl { url, error, .. } => {
                vec![BeaconEvent::Log(format!("Cannot load {url}: {error}"))]
            }

            NavigationEvent::Finished { url, nav_id } => {
                crate::timeline::ended(our_id, nav_id.0, None, crate::devtools::now_ms());
                self.with_tab(our_id, |tab| {
                    tab.set_loading(false);
                    // Session history is recorded by the engine; it follows up with a
                    // HistoryChanged event that refreshes the back/forward state, and the
                    // favicon arrives as its own event.
                    tab.set_title(url.as_str());
                    tab.forget_favicon_before_load();
                    // For the shell's error page the engine keeps the failure as the tab's
                    // security state. A typed address that is no URL had no load to fail.
                    let loaded = tab
                        .tab_handle()
                        .and_then(|handle| handle.security())
                        .is_some_and(|security| security.outcome == SecurityOutcome::Loaded);
                    if loaded && tab.typed_address().is_none() {
                        tab.set_showing_error(false);
                    }
                });
                let mut out = Vec::new();
                if is_active {
                    out.push(BeaconEvent::LoadProgress(our_id, None));
                }
                // Said, not just set: an untitled page sends no title of its own, and the
                // window title would keep the previous page's.
                out.push(BeaconEvent::TitleChanged(our_id, url.to_string()));
                out.push(BeaconEvent::UrlChanged(our_id, url));
                out.push(BeaconEvent::LoadingChanged(our_id, false));
                out.push(BeaconEvent::TabsChanged);
                out.push(BeaconEvent::NavStateChanged(our_id));
                out
            }

            // Read by the Page report on its own refresh; nothing else changes.
            NavigationEvent::Diagnostics { diagnostics, .. } => {
                crate::page_report::record(our_id, diagnostics);
                Vec::new()
            }

            _ => Vec::new(),
        }
    }

    /// Read-modify-write one tab through the manager, which records the change so the
    /// frontend's next refresh picks it up. A no-op if the tab is already gone.
    fn with_tab(&mut self, tab_id: TabId, apply: impl FnOnce(&mut crate::tab::GosubTab)) {
        let mut manager = self.tabs.lock().unwrap();
        if let Some(mut tab) = manager.get_tab(tab_id) {
            apply(&mut tab);
            manager.update_tab(tab_id, &tab);
        }
    }
}

fn dns_question_changed(changed: bool) -> Vec<BeaconEvent> {
    if changed {
        vec![BeaconEvent::DnsQuestionChanged]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab::GosubTab;
    use gosub_engine::NavigationId;
    use url::Url;

    /// A [`Platform`] that records what it was asked to do, so the tests can check that a
    /// command actually reached the desktop rather than just returning the right events.
    #[derive(Default)]
    struct RecordingPlatform {
        copied: std::cell::RefCell<Vec<String>>,
        opened: std::cell::RefCell<Vec<std::path::PathBuf>>,
    }

    impl Platform for RecordingPlatform {
        fn copy_text(&self, text: &str) {
            self.copied.borrow_mut().push(text.to_string());
        }
        fn open_path(&self, path: &std::path::Path) {
            self.opened.borrow_mut().push(path.to_path_buf());
        }
    }

    /// A runtime for the tests to hand Beacon. Applying a command spawns the engine send
    /// on it; nothing in these tests has a real engine to reach, so it just has to exist.
    fn test_runtime() -> tokio::runtime::Handle {
        use std::sync::OnceLock;
        static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RT.get_or_init(|| tokio::runtime::Runtime::new().unwrap()).handle().clone()
    }

    /// A Beacon with one tab, bound to an engine tab and active.
    fn beacon_with_tab() -> (Beacon, TabId, EngineTabId) {
        let manager = Arc::new(Mutex::new(GosubTabManager::new()));
        let tab = GosubTab::new(Url::parse("https://example.com/").unwrap(), "Example");
        let tab_id = tab.id();
        {
            let mut m = manager.lock().unwrap();
            m.add_tab(tab, None);
            m.set_active(tab_id);
        }
        let mut beacon = Beacon::new(manager, test_runtime(), Rc::new(crate::platform::NullPlatform));
        let engine_id = EngineTabId::new();
        beacon.bind_engine_tab(engine_id, tab_id);
        (beacon, tab_id, engine_id)
    }

    fn nav(tab_id: EngineTabId, event: NavigationEvent) -> EngineEvent {
        EngineEvent::Navigation { tab_id, event }
    }

    #[test]
    fn events_for_an_unknown_engine_tab_are_dropped() {
        let (mut beacon, _, _) = beacon_with_tab();
        let stranger = EngineTabId::new();
        let out = beacon.on_engine_event(EngineEvent::TitleChanged {
            tab_id: stranger,
            title: "nope".into(),
        });
        assert!(out.is_empty());
    }

    #[test]
    fn a_title_change_reaches_the_tab_and_the_strip() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(EngineEvent::TitleChanged {
            tab_id: engine_id,
            title: "Hello".into(),
        });
        assert!(out.contains(&BeaconEvent::TitleChanged(tab_id, "Hello".into())));
        assert!(out.contains(&BeaconEvent::TabsChanged));
        let title = beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap().title().to_string();
        assert_eq!(title, "Hello");
    }

    fn loading(beacon: &Beacon, tab_id: TabId) -> bool {
        beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap().is_loading()
    }

    #[test]
    fn any_navigation_marks_the_tab_loading_and_a_failure_clears_it() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let url = url::Url::parse("https://example.com/").unwrap();
        // Started by the page (a followed link), not through Beacon.
        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Started {
                nav_id: NavigationId::new(),
                url: url.clone(),
            },
        ));
        assert!(out.contains(&BeaconEvent::LoadingChanged(tab_id, true)));
        assert!(loading(&beacon, tab_id));

        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Failed {
                nav_id: Some(NavigationId::new()),
                url,
                error: gosub_engine::events::LoadError::InvalidUrl { message: "refused".into() },
            },
        ));
        assert!(out.contains(&BeaconEvent::LoadingChanged(tab_id, false)));
        assert!(!loading(&beacon, tab_id));
    }

    /// A gemini failure the user can act on is said beside the failure: a changed
    /// certificate with its fingerprint, and a request for an identity with what the
    /// server said. The same failure over https asks nothing.
    #[test]
    fn a_gemini_failure_the_user_can_answer_is_said_beside_it() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let fail = |beacon: &mut Beacon, url: &str, error| {
            beacon.on_engine_event(nav(
                engine_id,
                NavigationEvent::Failed {
                    nav_id: Some(NavigationId::new()),
                    url: url::Url::parse(url).unwrap(),
                    error,
                },
            ))
        };
        let changed = |fingerprint| gosub_engine::events::LoadError::Tls {
            kind: gosub_engine::events::TlsFailureKind::Other,
            host: "example.org".into(),
            fingerprint: Some(fingerprint),
            message: "changed".into(),
        };

        // Without the feature the engine pins nothing for gemini://, so nothing is asked.
        let at = url::Url::parse("gemini://example.org/").unwrap();
        let out = fail(&mut beacon, at.as_str(), changed([7; 32]));
        #[cfg(feature = "gemini")]
        assert!(out.contains(&BeaconEvent::CertificateChanged(tab_id, at, [7; 32])));
        #[cfg(not(feature = "gemini"))]
        assert!(
            !out.iter().any(|e| matches!(e, BeaconEvent::CertificateChanged(..))),
            "nothing to trust at {at}"
        );
        let out = fail(&mut beacon, "https://example.org/", changed([7; 32]));
        assert!(!out.iter().any(|e| matches!(e, BeaconEvent::CertificateChanged(..))));

        let asked_at = "gemini://example.org/private/?q";
        let out = fail(
            &mut beacon,
            "gemini://example.org/start",
            gosub_engine::events::LoadError::ClientCertificate {
                url: asked_at.into(),
                status: 61,
                message: "Not you".into(),
                presented: true,
            },
        );
        assert!(out.contains(&BeaconEvent::IdentityAsked {
            tab_id,
            url: url::Url::parse(asked_at).unwrap(),
            status: 61,
            message: "Not you".into(),
            presented: true,
        }));
    }

    #[test]
    fn stop_ends_the_load_instead_of_starting_one() {
        let (mut beacon, tab_id, _) = beacon_with_tab();
        beacon.with_tab(tab_id, |tab| tab.set_loading(true));
        let out = beacon.apply(BeaconCommand::Stop);
        assert!(out.contains(&BeaconEvent::LoadingChanged(tab_id, false)));
        assert!(!out.contains(&BeaconEvent::LoadingChanged(tab_id, true)));
        assert!(!loading(&beacon, tab_id));
    }

    #[test]
    fn the_history_entry_titles_an_in_process_page() {
        use gosub_engine::tab::{HistoryEntryId, HistoryEntrySummary, HistorySnapshot};
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let url = url::Url::parse("https://news.ycombinator.com/").unwrap();
        let title = |beacon: &Beacon| beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap().title().to_string();

        // The order the engine sends them in: `Finished` titles the tab with its URL...
        beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Finished {
                nav_id: NavigationId::new(),
                url: url.clone(),
            },
        ));
        assert_eq!(title(&beacon), url.as_str());

        // ...and the history snapshot after it carries the document's title.
        let entry = HistoryEntrySummary {
            id: HistoryEntryId(0),
            url: url.clone(),
            title: Some("Hacker News".into()),
            parent: None,
        };
        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::HistoryChanged {
                history: HistorySnapshot {
                    current: Some(HistoryEntryId(0)),
                    entries: vec![entry],
                    ..Default::default()
                },
            },
        ));
        assert_eq!(title(&beacon), "Hacker News");
        assert!(out.contains(&BeaconEvent::TitleChanged(tab_id, "Hacker News".into())));
    }

    #[test]
    fn an_untitled_page_is_titled_with_its_url() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        beacon.with_tab(tab_id, |tab| tab.set_title("Previous page"));
        let url = url::Url::parse("file:///C:/untitled.html").unwrap();
        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Finished {
                nav_id: NavigationId::new(),
                url: url.clone(),
            },
        ));
        assert!(out.contains(&BeaconEvent::TitleChanged(tab_id, url.to_string())));
    }

    #[test]
    fn progress_with_a_known_length_reports_that_fraction() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Progress {
                nav_id: NavigationId::new(),
                received_bytes: 500,
                expected_length: Some(1000),
                elapsed: std::time::Duration::ZERO,
            },
        ));
        assert_eq!(out, vec![BeaconEvent::LoadProgress(tab_id, Some(0.5))]);
    }

    #[test]
    fn progress_without_a_length_parks_midway_rather_than_reporting_nothing() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Progress {
                nav_id: NavigationId::new(),
                received_bytes: 500,
                expected_length: None,
                elapsed: std::time::Duration::ZERO,
            },
        ));
        assert_eq!(out, vec![BeaconEvent::LoadProgress(tab_id, Some(0.5))]);
    }

    #[test]
    fn a_zero_length_response_does_not_divide_by_zero() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Progress {
                nav_id: NavigationId::new(),
                received_bytes: 0,
                expected_length: Some(0),
                elapsed: std::time::Duration::ZERO,
            },
        ));
        assert_eq!(out, vec![BeaconEvent::LoadProgress(tab_id, Some(0.5))]);
    }

    #[test]
    fn progress_for_a_background_tab_is_not_reported() {
        let (mut beacon, _, engine_id) = beacon_with_tab();
        // A second tab takes over as active, so the first is now in the background.
        let other = GosubTab::new(Url::parse("https://other.example/").unwrap(), "Other");
        let other_id = other.id();
        {
            let mut m = beacon.tabs().lock().unwrap();
            m.add_tab(other, None);
            m.set_active(other_id);
        }
        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Progress {
                nav_id: NavigationId::new(),
                received_bytes: 1,
                expected_length: Some(2),
                elapsed: std::time::Duration::ZERO,
            },
        ));
        assert!(out.is_empty(), "a background tab must not move the address bar: {out:?}");
    }

    #[test]
    fn finishing_a_load_clears_progress_and_stops_the_spinner() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap();
        let url = Url::parse("https://example.com/page").unwrap();
        let out = beacon.on_engine_event(nav(
            engine_id,
            NavigationEvent::Finished {
                nav_id: NavigationId::new(),
                url: url.clone(),
            },
        ));
        assert!(out.contains(&BeaconEvent::LoadProgress(tab_id, None)));
        assert!(out.contains(&BeaconEvent::UrlChanged(tab_id, url)));
        assert!(out.contains(&BeaconEvent::LoadingChanged(tab_id, false)));
        assert!(!beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap().is_loading());
    }

    #[test]
    fn a_cancelled_load_gives_the_favicon_back_and_a_failed_one_does_not() {
        use gosub_engine::events::LoadError;
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let favicon = |beacon: &Beacon| {
            let tabs = beacon.tabs().lock().unwrap();
            tabs.get_tab(tab_id).unwrap().favicon().map(<[u8]>::to_vec)
        };
        // What the shell does when the user asks for another address.
        let begin_load = |beacon: &mut Beacon| {
            {
                let mut tabs = beacon.tabs().lock().unwrap();
                let mut tab = tabs.get_tab(tab_id).unwrap();
                tab.clear_favicon_for_load();
                tabs.update_tab(tab_id, &tab);
            }
            let nav_id = NavigationId::new();
            let url = Url::parse("https://example.com/next").unwrap();
            beacon.on_engine_event(nav(engine_id, NavigationEvent::Started { nav_id, url }));
            nav_id
        };
        let failed = |nav_id: NavigationId, error: LoadError| {
            nav(
                engine_id,
                NavigationEvent::Failed {
                    nav_id: Some(nav_id),
                    url: Url::parse("https://example.com/next").unwrap(),
                    error,
                },
            )
        };
        let cancelled = || LoadError::Cancelled {
            message: "navigation cancelled".into(),
        };
        beacon.on_engine_event(EngineEvent::FavIconChanged {
            tab_id: engine_id,
            favicon: vec![1, 2, 3],
        });

        // Replaced by a second load: the first one's cancellation is not the tab's.
        let first = begin_load(&mut beacon);
        let second = begin_load(&mut beacon);
        beacon.on_engine_event(failed(first, cancelled()));
        assert_eq!(favicon(&beacon), None);
        // Stopped: the page stays, with its favicon.
        beacon.on_engine_event(failed(second, cancelled()));
        assert_eq!(favicon(&beacon), Some(vec![1, 2, 3]));

        // Failed: the error page shows, and a later Stop has nothing to give back.
        let third = begin_load(&mut beacon);
        beacon.on_engine_event(failed(third, LoadError::InvalidUrl { message: "refused".into() }));
        let fourth = begin_load(&mut beacon);
        beacon.on_engine_event(failed(fourth, cancelled()));
        assert_eq!(favicon(&beacon), None);
    }

    #[test]
    fn a_favicon_lands_on_the_tab_as_bytes() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(EngineEvent::FavIconChanged {
            tab_id: engine_id,
            favicon: vec![1, 2, 3],
        });
        assert!(out.contains(&BeaconEvent::FaviconChanged(tab_id)));
        let tabs = beacon.tabs().lock().unwrap();
        assert_eq!(tabs.get_tab(tab_id).unwrap().favicon(), Some(&[1u8, 2, 3][..]));
    }

    #[test]
    fn a_crash_marks_the_tab_and_forgets_its_engine_id() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(EngineEvent::TabCrashed {
            tab_id: engine_id,
            zone_id: gosub_engine::zone::ZoneId::default(),
            error: "boom".into(),
        });
        assert!(out.contains(&BeaconEvent::TabCrashed(tab_id, "boom".into())));
        assert!(beacon.tab_for_engine(engine_id).is_none());
        let tabs = beacon.tabs().lock().unwrap();
        assert_eq!(tabs.get_tab(tab_id).unwrap().crashed(), Some("boom"));
    }

    #[test]
    fn a_crashed_tabs_later_events_are_dropped_rather_than_misrouted() {
        let (mut beacon, _, engine_id) = beacon_with_tab();
        beacon.on_engine_event(EngineEvent::TabCrashed {
            tab_id: engine_id,
            zone_id: gosub_engine::zone::ZoneId::default(),
            error: "boom".into(),
        });
        let out = beacon.on_engine_event(EngineEvent::TitleChanged {
            tab_id: engine_id,
            title: "ghost".into(),
        });
        assert!(out.is_empty());
    }

    #[test]
    fn hover_is_reported_for_the_active_tab() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(EngineEvent::HoverUrl {
            tab_id: engine_id,
            url: Some("https://link.example/".into()),
        });
        assert_eq!(out, vec![BeaconEvent::HoverUrl(tab_id, Some("https://link.example/".into()))]);
    }

    #[test]
    fn a_cursor_shape_crosses_the_seam_without_a_toolkit_name() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(EngineEvent::CursorChanged {
            tab_id: engine_id,
            cursor: CursorShape::Pointer,
        });
        assert_eq!(out, vec![BeaconEvent::CursorChanged(tab_id, Cursor::Pointer)]);
    }

    #[test]
    fn a_stopped_submit_asks_the_frontend_to_say_why() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(EngineEvent::FormInvalid {
            tab_id: engine_id,
            x: 10.0,
            y: 20.0,
            width: 120.0,
            height: 24.0,
            message: "Please fill out this field.".into(),
        });
        assert_eq!(
            out,
            vec![BeaconEvent::FormInvalid {
                tab_id,
                x: 10.0,
                y: 20.0,
                width: 120.0,
                height: 24.0,
                message: "Please fill out this field.".into(),
            }]
        );
        let other = beacon.on_engine_event(EngineEvent::FormInvalid {
            tab_id: EngineTabId::new(),
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            message: String::new(),
        });
        assert!(other.is_empty(), "no tab of ours: {other:?}");
    }

    #[test]
    fn a_picker_input_asks_the_frontend_for_its_picker() {
        let (mut beacon, tab_id, engine_id) = beacon_with_tab();
        let out = beacon.on_engine_event(EngineEvent::PickerRequested {
            tab_id: engine_id,
            kind: EnginePickerKind::Date,
            x: 10.0,
            y: 20.0,
            width: 44.0,
            height: 21.0,
            value: "2026-09-15".into(),
            min: Some("2026-01-01".into()),
            max: None,
            step: None,
        });
        assert_eq!(
            out,
            vec![BeaconEvent::PickerRequested {
                tab_id,
                kind: PickerKind::Date,
                x: 10.0,
                y: 20.0,
                width: 44.0,
                height: 21.0,
                value: "2026-09-15".into(),
                min: Some("2026-01-01".into()),
                max: None,
                step: None,
            }]
        );
    }

    #[test]
    fn pinning_a_tab_goes_through_the_manager_and_redraws_the_strip() {
        let (mut beacon, tab_id, _) = beacon_with_tab();
        let out = beacon.apply(BeaconCommand::PinTab(tab_id));
        assert_eq!(out, vec![BeaconEvent::TabsChanged]);
        assert!(beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap().is_pinned());

        let out = beacon.apply(BeaconCommand::UnpinTab(tab_id));
        assert_eq!(out, vec![BeaconEvent::TabsChanged]);
        assert!(!beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap().is_pinned());
    }

    #[test]
    fn a_navigation_command_with_no_active_tab_does_nothing() {
        let manager = Arc::new(Mutex::new(GosubTabManager::new()));
        let mut beacon = Beacon::new(manager, test_runtime(), Rc::new(crate::platform::NullPlatform));
        assert!(beacon.apply(BeaconCommand::Back).is_empty());
        assert!(beacon.apply(BeaconCommand::Reload { ignore_cache: false }).is_empty());
    }

    #[test]
    fn a_tab_without_an_engine_handle_reports_rather_than_pretending_to_navigate() {
        // The tab in this fixture was never given a TabHandle, which is the state a tab is
        // in between being created and the engine catching up.
        let (mut beacon, tab_id, _) = beacon_with_tab();
        let out = beacon.apply(BeaconCommand::Back);
        assert!(matches!(out.as_slice(), [BeaconEvent::Log(_)]), "expected a log line, got {out:?}");
        // ...and it must not be left looking like a load is under way, or the tab spins
        // forever: nothing is coming back to clear it.
        assert!(!beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap().is_loading());
    }

    fn beacon_with_recorder() -> (Beacon, Rc<RecordingPlatform>) {
        let platform = Rc::new(RecordingPlatform::default());
        let manager = Arc::new(Mutex::new(GosubTabManager::new()));
        let mut beacon = Beacon::new(manager, test_runtime(), platform.clone());
        beacon.set_platform(platform.clone());
        (beacon, platform)
    }

    #[test]
    fn copying_reaches_the_platform() {
        let (mut beacon, platform) = beacon_with_recorder();
        let out = beacon.apply(BeaconCommand::CopyText("https://example.com/".into()));
        assert!(out.is_empty(), "copying is not something the frontend has to redraw");
        assert_eq!(platform.copied.borrow().as_slice(), ["https://example.com/"]);
    }

    #[test]
    fn opening_a_download_resolves_the_path_core_recorded() {
        let (mut beacon, platform) = beacon_with_recorder();
        let id = beacon.downloads_mut().next_id();
        beacon
            .downloads_mut()
            .start(id, "report.pdf".into(), std::path::PathBuf::from("/tmp/report.pdf"));

        let out = beacon.apply(BeaconCommand::OpenDownload(id));
        assert!(out.is_empty());
        // The frontend only knew which row was clicked; the path came from core.
        assert_eq!(platform.opened.borrow().as_slice(), [std::path::PathBuf::from("/tmp/report.pdf")]);
    }

    #[test]
    fn a_cancelled_download_is_marked_so() {
        let (mut beacon, _platform) = beacon_with_recorder();
        let id = beacon.downloads_mut().next_id();
        beacon
            .downloads_mut()
            .start(id, "big.iso".into(), std::path::PathBuf::from("/tmp/big.iso"));

        let out = beacon.on_engine_event(EngineEvent::DownloadCancelled {
            tab_id: EngineTabId::new(),
            id: gosub_engine::events::DownloadId(id),
        });
        assert!(out.contains(&BeaconEvent::DownloadChanged(id)), "got {out:?}");
        assert_eq!(beacon.downloads().get(id).unwrap().state, DownloadState::Cancelled);
    }

    #[test]
    fn opening_an_unknown_download_says_so_instead_of_launching_something() {
        let (mut beacon, platform) = beacon_with_recorder();
        let out = beacon.apply(BeaconCommand::OpenDownload(404));
        assert!(matches!(out.as_slice(), [BeaconEvent::Log(_)]), "got {out:?}");
        assert!(platform.opened.borrow().is_empty());
    }

    /// Space starts the game on the error page only. A page that loads at the address that
    /// failed is not it, whether the shell's page was shown in between or not: the engine drops
    /// that page when it started the load again before the page came in.
    #[test]
    fn a_page_loaded_where_one_failed_is_not_the_error_page() {
        use gosub_engine::cookies::DefaultCookieJar;
        use gosub_engine::zone::ZoneServices;
        use gosub_render_pipeline::render::{backends::null::NullBackend, DefaultCompositor};
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        // Hangs up until it is `up`.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let up = Arc::new(AtomicBool::new(false));
        let answers = Arc::clone(&up);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = stream.read(&mut [0; 4096]);
                if answers.load(Ordering::SeqCst) {
                    let _ =
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi");
                }
            }
        });

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut engine: gosub_engine::GosubEngine =
                gosub_engine::GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::new(DefaultCompositor::default()));
            engine
                .settings()
                .set_transient("security.network_process", gosub_config::settings::Setting::Bool(false))
                .unwrap();
            let running = tokio::spawn(engine.start().unwrap());
            let mut events = engine.subscribe_events();
            let services = ZoneServices {
                cookie_jar: Some(DefaultCookieJar::new().into()),
                ..ZoneServices::default()
            };
            let mut zone = engine.zone_builder().services(services).create().unwrap();

            for page_shown in [false, true] {
                up.store(false, Ordering::SeqCst);
                let (mut beacon, tab_id, _) = beacon_with_tab();
                let handle = zone.tab_builder().create().await.unwrap();
                beacon.bind_engine_tab(handle.tab_id, tab_id);
                beacon.with_tab(tab_id, |tab| {
                    tab.set_url(Url::parse(&url).unwrap());
                    tab.set_tab_handle(handle.clone());
                });
                // Whether the tab shows the error page once the load ended, which has to fail or not.
                // `HistoryChanged` comes right after `Finished`, and sets the tab's url.
                let mut ended = async |beacon: &mut Beacon, fails: bool| loop {
                    let event = tokio::time::timeout(Duration::from_secs(20), events.recv()).await.unwrap().unwrap();
                    let end = match &event {
                        EngineEvent::Navigation {
                            event: NavigationEvent::Failed { .. },
                            ..
                        } => Some(true),
                        EngineEvent::Navigation {
                            event: NavigationEvent::HistoryChanged { .. },
                            ..
                        } => Some(false),
                        _ => None,
                    };
                    beacon.on_engine_event(event);
                    if let Some(failed) = end {
                        assert_eq!(failed, fails);
                        return beacon.tabs().lock().unwrap().get_tab(tab_id).unwrap().showing_error();
                    }
                };

                handle.send(EngineTabCommand::Navigate { url: url.clone() }).await.unwrap();
                assert!(ended(&mut beacon, true).await);
                let error_page = |base_url: &str| EngineTabCommand::LoadHtml {
                    html: "could not load".into(),
                    base_url: base_url.into(),
                };
                if page_shown {
                    handle.send(error_page(&url)).await.unwrap();
                    assert!(ended(&mut beacon, false).await, "the error page itself");
                }
                up.store(true, Ordering::SeqCst);
                handle.send(EngineTabCommand::Navigate { url: url.clone() }).await.unwrap();
                assert!(!ended(&mut beacon, false).await, "error page shown before: {page_shown}");

                // The page for a typed address that is no URL: nothing failed in the engine.
                beacon.with_tab(tab_id, |tab| {
                    tab.set_url(Url::parse("about:blank").unwrap());
                    tab.set_typed_address(Some("http://exa mple.com".into()));
                    tab.set_showing_error(true);
                });
                handle.send(error_page("about:blank")).await.unwrap();
                assert!(ended(&mut beacon, false).await, "typed address");
            }
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            running.abort();
        });
    }

    #[test]
    fn the_engines_dns_question_reaches_the_frontend() {
        use crate::dns_question::question;
        let (mut beacon, _, _) = beacon_with_tab();
        let changed = vec![BeaconEvent::DnsQuestionChanged];
        assert_eq!(
            beacon.on_engine_event(EngineEvent::DnsFallbackAsked(question(1, "a.test"))),
            changed
        );
        assert_eq!(beacon.dns_question(), Some(&question(1, "a.test")));
        assert_eq!(beacon.on_engine_event(EngineEvent::DnsFallbackAsked(question(1, "a.test"))), vec![]);
        assert_eq!(beacon.answer_dns_question(Choice::Close), Some((1, DnsFallbackAnswer::Deny)));
        assert_eq!(beacon.dns_question(), None);

        // A missed event is read back, and a question the engine dropped goes.
        assert_eq!(beacon.sync_dns_question(Some(question(2, "b.test"))), changed);
        assert_eq!(beacon.sync_dns_question(Some(question(2, "b.test"))), vec![]);
        assert_eq!(beacon.sync_dns_question(None), changed);
        assert_eq!(beacon.dns_question(), None);
    }
}
