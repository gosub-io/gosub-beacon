//! A C ABI over [`beacon_core`], so a chrome written in Swift, C# or anything else that
//! speaks C can drive the browser.
//!
//! The rules this boundary is built on, all of which exist to stop a native shell growing
//! its own idea of what the browser is:
//!
//! - **The shell keeps no state.** It asks - `tab_count`, `tab_at`, `tab_title`. Two lists
//!   that can disagree is a bug we have already had, when a GTK stack and the tab manager
//!   both believed they knew the active tab.
//! - **Events are pulled, never pushed.** [`beacon_poll_events`] is called from the shell's
//!   own run loop. A callback would fire on whichever Rust thread noticed, and AppKit and
//!   WinUI both insist on the UI thread.
//! - **Nothing Rust crosses.** Opaque pointers, `uint64_t` handles, C strings the caller
//!   frees with [`beacon_string_free`].
//! - **Single-threaded.** Every function here must be called from the same thread - the
//!   shell's UI thread. The engine's own work happens on a tokio runtime underneath, and
//!   never touches these types.
//!
//! The header in `include/beacon.h` is written by hand rather than generated, so it can
//! carry this reasoning. `examples/smoke.c` compiles against it, which is what keeps the
//! two from drifting.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, Mutex, OnceLock};

use beacon_core::address_parser::GosubRenderMode;
use beacon_core::beacon::{Beacon, DRAW_FPS};
use beacon_core::command::BeaconCommand;
use beacon_core::devtools;
use beacon_core::engine::BrowserEngine;
use beacon_core::event::{BeaconEvent, Cursor, PickerKind};
use beacon_core::startup::StartupError;
use beacon_core::tab::{GosubTab, GosubTabManager, TabId};
use gosub_engine::events::{DownloadId, EngineEvent, HitTestResponse, Modifiers, MouseButton, TabCommand};
use gosub_render_pipeline::render::backend::ExternalHandle;
use gosub_render_pipeline::render::{composite_tiles, TileTarget};
use tokio::runtime::Runtime;

#[cfg(target_os = "macos")]
mod gpu;

/// CPU tiles through Skia - the same path the GTK frontend rasterizes with. The shell gets
/// finished pixels; nothing here needs a GPU or a view.
#[cfg(not(target_os = "macos"))]
type FfiConfig = gosub_engine::DefaultRenderConfig<gosub_renderer_skia::SkiaBackend, gosub_renderer_skia::SkiaFontSystem>;

/// Vello on the GPU, so the page can be blitted into a view the native chrome owns.
#[cfg(target_os = "macos")]
type FfiConfig = gosub_engine::DefaultRenderConfig<gosub_renderer_vello::VelloBackend<gpu::FfiWgpuContext>>;

/// Send this library's logging to stderr, once.
///
/// A native shell links a Rust dylib and never installs a logger, so without this every
/// `log::warn!` in here and in the engine goes nowhere -- which is exactly how a failing
/// `beacon_attach_view` came back as a bare "false" with no reason attached. Level comes
/// from `BEACON_LOG` (or `RUST_LOG`), defaulting to warnings.
/// Send this library's logging to stderr, once, and keep it for the developer panel.
///
/// A native shell links a Rust dylib and never installs a logger, so without this every
/// `log::warn!` in here and in the engine goes nowhere -- which is exactly how a failing
/// `beacon_attach_view` came back as a bare "false" with no reason attached. Level comes
/// from `BEACON_LOG` (or `RUST_LOG`), defaulting to warnings.
///
/// The buffer the panel reads lives in `beacon_core::devtools`, shared with every other
/// frontend; this only decides what stderr sees.
fn init_logging() {
    use std::io::Write;
    use std::sync::Once;

    struct Stderr(log::LevelFilter);
    impl log::Log for Stderr {
        fn enabled(&self, meta: &log::Metadata) -> bool {
            meta.level() <= self.0
        }
        fn log(&self, record: &log::Record) {
            if self.enabled(record.metadata()) {
                let _ = writeln!(std::io::stderr(), "beacon [{}] {}", record.level(), record.args());
                if let Some(file) = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    let now = jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S%.3f");
                    let _ = writeln!(file, "{now} [{}] {}", record.level(), record.args());
                }
            }
        }
        fn flush(&self) {
            let _ = std::io::stderr().flush();
        }
    }

    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let level = devtools::level_from_env();
        devtools::install_logger(Box::new(Stderr(level)), level);
    });
}

/// The log as a file, `beacon.log` in the profile, once a browser has one. A shell that is a
/// GUI app (a WinExe, a .app) has a stderr nobody sees. The previous run's is kept as
/// `beacon.log.1`, for the run that went wrong.
static LOG_FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);

fn open_log_file() {
    let mut file = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
    if file.is_some() {
        return;
    }
    let dir = beacon_core::paths::profile_dir();
    let path = dir.join("beacon.log");
    let _ = std::fs::rename(&path, dir.join("beacon.log.1"));
    *file = std::fs::File::create(&path).ok();
}

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| Runtime::new().expect("tokio runtime"))
}

// ── C-visible types ──────────────────────────────────────────────────────────

/// Opaque browser handle.
pub struct BeaconBrowser {
    engine: BrowserEngine<FfiConfig>,
    beacon: Beacon,
    tabs: Arc<Mutex<GosubTabManager>>,
    events: tokio::sync::broadcast::Receiver<EngineEvent>,
    /// Per-resource fetch detail, on its own stream; drained into the developer panel.
    resources: tokio::sync::broadcast::Receiver<gosub_engine::events::ResourceUpdate>,
    /// Fires whenever the compositor has a new frame. This -- not
    /// `EngineEvent::Redraw`, which nothing emits -- is how a frontend learns there is
    /// something to draw; the GTK and egui frontends both repaint from it.
    redraw: Option<tokio::sync::mpsc::UnboundedReceiver<()>>,

    /// Stable `uint64_t` handles for the shell. `TabId` is a UUID, which does not fit in a
    /// C integer, and handing out pointers would invite use-after-free.
    handles: HashMap<u64, TabId>,
    next_handle: u64,

    /// Whether this browser is a private session. Asked for rather than remembered by the
    /// shell, like everything else here.
    private: bool,

    /// Events translated but not yet collected by the shell.
    pending: Vec<Outgoing>,
    /// Strings referenced by the last `poll_events` batch, kept alive until the next call.
    strings: Vec<CString>,
    /// The composited frame handed out by `acquire_frame`, owned until `release_frame`.
    frame: Vec<u8>,
    /// The favicon bytes last handed out, kept alive until the next `tab_favicon` call.
    favicon: Vec<u8>,
    /// The last history search, held so the shell can read rows out of it by index rather
    /// than the ABI having to hand back an array of structs.
    history: Vec<gosub_engine::places::VisitedPage>,
    /// The last developer-panel snapshots, same pattern: take a copy, then read it by index.
    /// A panel refreshing several times a second must not be walking a live table.
    timings: Vec<devtools::NamespaceStats>,
    logs: Vec<devtools::LogLine>,
    requests: Vec<devtools::NetRequest>,
    /// The last settings, forward-history and previous-session snapshots. Same pattern
    /// again: none of these is a live view, and none of them can move under a shell that
    /// is part way through reading it.
    settings: Vec<beacon_core::settings::SettingRow>,
    forward: Vec<(beacon_core::tab::HistoryEntryId, url::Url)>,
    session: Vec<beacon_core::session::SessionTab>,
    /// What was last written to the session file, so the same thing is not written again.
    /// `TabsChanged` also fires for a new favicon, which is not a session change.
    session_written: String,

    /// Hit tests the shell has asked for and the engine has not answered yet, and the last
    /// answer. Asked for by token because a second right-click can land before the first
    /// answer does, and an answer on the wrong menu is worse than a slow one.
    hit_tabs: HashMap<u64, TabId>,
    hit: Option<HitTestResponse>,
    next_hit_token: u64,

    /// What the shell last said about each tab's page area, so zoom can recompute the
    /// viewport without the shell having to resend it -- and so activating a tab can
    /// restore the process-wide raster DPR that another tab may have moved.
    viewports: HashMap<TabId, ViewportState>,
    /// Latest load progress per tab. The engine reports it as an event; the shell wants to
    /// ask, so it is remembered here rather than in every shell.
    progress: HashMap<TabId, f64>,
    /// Downloads the engine has offered and the shell has not answered yet. Keyed by an
    /// offer id handed to the shell in the event, so an answer can never land on the wrong
    /// offer when two arrive together.
    offers: HashMap<u64, PendingOffer>,
    next_offer: u64,
    /// The last picker request, read back by `beacon_picker_anchor` and friends after the
    /// `BEACON_PICKER` event carrying the kind and value.
    picker: Option<PickerDetails>,
    /// The control the last `BEACON_FORM_INVALID` was about, read back by
    /// `beacon_form_invalid_anchor`.
    invalid_anchor: Option<BeaconRect>,
    /// What failed loads asked the user and the shell has not answered yet, at most one per
    /// tab, keyed by the id the event carries. What is trusted or made is what is kept here,
    /// never something the shell hands back.
    questions: HashMap<u64, Question>,
    next_question: u64,

    /// The wgpu device Vello draws through, kept so attached views can share it.
    #[cfg(target_os = "macos")]
    gpu: std::sync::Arc<gpu::FfiWgpuContext>,
    /// Views the shell has attached, one per tab.
    #[cfg(target_os = "macos")]
    views: HashMap<TabId, gpu::ViewSurface>,
}

/// Something waiting to be handed to the shell as a `BeaconCEvent`.
///
/// Almost all of it is `beacon_core`'s own [`BeaconEvent`], which is the vocabulary every
/// frontend shares. The exceptions go from the engine straight to the shell: the hit-test
/// answer, a reply to a question only this ABI asks (GTK asks the engine directly, having
/// the engine's types to hand), and the clipboard traffic of a text field, which only the
/// shell can carry out. They are carried here rather than pushed into the shared enum,
/// where they would be variants the other frontends must match on and never emit.
enum Outgoing {
    Core(BeaconEvent),
    /// The engine answered hit test `token`; the answer is in `hit`.
    HitTest(TabId, u64),
    /// A field copied or cut this text; it belongs on the system clipboard.
    ClipboardWrite(TabId, String),
    /// A field wants the clipboard's text, to come back as `beacon_text_input`.
    PasteRequested(TabId),
}

/// The page area as the shell described it, in the shell's own terms: logical (CSS-ish)
/// size, the display's backing scale, and the user's zoom. The engine viewport is derived
/// from all three, which is why none of them is stored pre-multiplied.
#[derive(Clone, Copy)]
struct ViewportState {
    logical_width: u32,
    logical_height: u32,
    scale: f32,
    zoom: f32,
}

/// What a picker request carries beyond its kind and value, kept for the accessors.
struct PickerDetails {
    anchor: BeaconRect,
    min: Option<String>,
    max: Option<String>,
    step: Option<String>,
}

/// A question a failed load asks the user (`BEACON_CERTIFICATE_CHANGED`,
/// `BEACON_IDENTITY_ASKED`, `BEACON_IDENTITY_REFUSED`).
struct Question {
    tab_id: TabId,
    /// The page to load again once answered; for an identity, also the place it is for.
    url: url::Url,
    /// The certificate a changed-certificate question offers to trust.
    fingerprint: Option<[u8; 32]>,
    /// An identity question about one that was presented and refused
    /// (`BEACON_IDENTITY_REFUSED`), the only kind there is one to forget for.
    presented: bool,
}

/// Take question `id` out to answer it, when `wanted` says it is the kind being answered.
/// Any other call leaves it parked: answering the wrong kind must not throw the question away.
fn take_question(questions: &mut HashMap<u64, Question>, id: u64, wanted: impl Fn(&Question) -> bool) -> Option<Question> {
    if !questions.get(&id).is_some_and(wanted) {
        return None;
    }
    questions.remove(&id)
}

/// A download the engine offered, waiting for the shell to name a file or decline.
struct PendingOffer {
    tab_id: TabId,
    /// The engine's offer id: accepting with it places the spooled body, no refetch.
    offer: gosub_engine::events::DownloadOfferId,
    url: String,
    suggested_filename: String,
}

#[repr(C)]
pub struct BeaconConfig {
    /// Profile directory, or NULL for the platform default.
    pub user_data_dir: *const c_char,
    pub private_mode: bool,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum BeaconEventKind {
    Redraw = 0,
    TabsChanged = 1,
    ActiveTabChanged = 2,
    TitleChanged = 3,
    UrlChanged = 4,
    LoadingChanged = 5,
    Progress = 6,
    FaviconChanged = 7,
    NavStateChanged = 8,
    HoverUrl = 9,
    CursorChanged = 10,
    DownloadOffered = 11,
    TabCrashed = 12,
    Log = 13,
    DownloadChanged = 14,
    NavigationFailed = 15,
    HitTest = 16,
    Picker = 17,
    CertificateChanged = 18,
    IdentityAsked = 19,
    IdentityRefused = 20,
    ClipboardWrite = 21,
    PasteRequested = 22,
    FormInvalid = 23,
    DnsQuestionChanged = 24,
}

/// A rectangle in the page, in unzoomed CSS px of the viewport.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BeaconRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[repr(C)]
pub struct BeaconCEvent {
    pub kind: BeaconEventKind,
    /// The tab it concerns, or 0.
    pub tab: u64,
    /// Borrowed until the next `beacon_poll_events`; NULL when the event carries no text.
    pub text: *const c_char,
    /// Progress fraction, loading flag as 0/1, cursor shape - per event kind.
    pub number: f64,
}

#[repr(C)]
pub struct BeaconFrame {
    /// BGRA, premultiplied. Borrowed until `beacon_release_frame`.
    pub pixels: *const u8,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub dpr: u32,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum BeaconButton {
    Left = 0,
    Middle = 1,
    Right = 2,
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// `&mut BeaconBrowser` from a caller pointer, or return `$ret` if it is NULL.
macro_rules! browser {
    ($ptr:expr, $ret:expr) => {
        match unsafe { $ptr.as_mut() } {
            Some(b) => b,
            None => return $ret,
        }
    };
    ($ptr:expr) => {
        match unsafe { $ptr.as_mut() } {
            Some(b) => b,
            None => return,
        }
    };
}

// Declared here rather than at the top of the file: they use the `browser!` macro above,
// and a `macro_rules!` macro is only visible to modules declared after it.
mod dns_question;
mod net;
mod page;
mod settings;

fn to_str<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().ok()
}

/// Hand a Rust string to C. Freed with [`beacon_string_free`].
fn to_c_string(value: &str) -> *mut c_char {
    match CString::new(value) {
        Ok(s) => s.into_raw(),
        // An interior NUL cannot be represented; an empty string is better than a crash.
        Err(_) => CString::new("").unwrap().into_raw(),
    }
}

/// Whether an address asks for source rather than a rendered page, and whether that source
/// should be highlighted. `view-source:` is highlighted, `raw:` is not.
fn source_mode(mode: &GosubRenderMode) -> Option<bool> {
    match mode {
        GosubRenderMode::Source => Some(true),
        GosubRenderMode::RawSource => Some(false),
        _ => None,
    }
}

/// The address a tab shows for `url` under `mode` -- prefixed for a source view, so the
/// address bar says what the tab is actually showing.
fn displayed_url(mode: &GosubRenderMode, url: &url::Url) -> url::Url {
    let prefix = match source_mode(mode) {
        Some(true) => "view-source:",
        Some(false) => "raw:",
        None => return url.clone(),
    };
    url::Url::parse(&format!("{prefix}{url}")).unwrap_or_else(|_| url.clone())
}

impl BeaconBrowser {
    fn tab(&self, handle: u64) -> Option<TabId> {
        self.handles.get(&handle).copied()
    }

    /// Park a question for `tab_id`, replacing one it still has open, and return its id.
    fn ask(&mut self, tab_id: TabId, url: url::Url, fingerprint: Option<[u8; 32]>, presented: bool) -> u64 {
        self.questions.retain(|_, question| question.tab_id != tab_id);
        let id = self.next_question;
        self.next_question += 1;
        self.questions.insert(
            id,
            Question {
                tab_id,
                url,
                fingerprint,
                presented,
            },
        );
        id
    }

    fn handle_for(&mut self, tab_id: TabId) -> u64 {
        if let Some((h, _)) = self.handles.iter().find(|(_, id)| **id == tab_id) {
            return *h;
        }
        let handle = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(handle, tab_id);
        handle
    }

    /// Drain the engine and translate. Called by `poll_events` before it serves the shell.
    fn pump(&mut self) {
        // Frames first. Many notifications can pile up between polls, but they all mean the
        // same thing -- "draw the latest" -- so they coalesce into one event rather than
        // making the shell repaint once per notification.
        if let Some(redraw) = self.redraw.as_mut() {
            let mut any = false;
            while redraw.try_recv().is_ok() {
                any = true;
            }
            if any {
                self.pending.push(Outgoing::Core(BeaconEvent::Redraw));
            }
        }

        // Resource detail never produces a shell event; it only feeds the request log.
        loop {
            match self.resources.try_recv() {
                Ok(update) => self.beacon.on_resource_update(update),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }

        let mut lagged = false;
        loop {
            match self.events.try_recv() {
                // A hit test is answered to the shell that asked, not to `beacon-core`,
                // which has no opinion about what is under a pointer.
                Ok(EngineEvent::HitTestResult { token, hit, .. }) => {
                    let Some(tab_id) = self.hit_tabs.remove(&token.0) else { continue };
                    self.hit = Some(hit);
                    self.pending.push(Outgoing::HitTest(tab_id, token.0));
                }
                Ok(EngineEvent::ClipboardWrite { tab_id, text }) => {
                    if let Some(tab_id) = self.beacon.tab_for_engine(tab_id) {
                        self.pending.push(Outgoing::ClipboardWrite(tab_id, text));
                    }
                }
                Ok(EngineEvent::PasteRequested { tab_id }) => {
                    if let Some(tab_id) = self.beacon.tab_for_engine(tab_id) {
                        self.pending.push(Outgoing::PasteRequested(tab_id));
                    }
                }
                Ok(event) => {
                    let out = self.beacon.on_engine_event(event);
                    for e in &out {
                        match e {
                            // Progress arrives as an event but is asked for as a value, so it
                            // is caught on the way past rather than made the shell's problem.
                            BeaconEvent::LoadProgress(t, fraction) => {
                                self.progress.insert(*t, fraction.unwrap_or(-1.0));
                            }
                            BeaconEvent::LoadingChanged(t, false) => {
                                self.progress.remove(t);
                            }
                            _ => {}
                        }
                    }
                    self.queue(out);
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => lagged = true,
                Err(_) => break,
            }
        }
        // What was missed may have been the DNS question, which stays out.
        if lagged || self.beacon.dns_question().is_some() {
            self.sync_dns_question();
        }
    }

    /// Queue events for the shell, acting on the ones this layer owes an answer to.
    ///
    /// Two of them are not just passed on. A failed navigation gets the shared error page
    /// pushed into its tab, because a tab showing nothing at all is indistinguishable from
    /// a browser that hung; and any change to the tabs rewrites the session file, so a
    /// shell never has to remember to save one.
    fn queue(&mut self, events: Vec<BeaconEvent>) {
        for event in events {
            match &event {
                BeaconEvent::NavigationFailed(tab_id, url, error) => {
                    // Pressing Stop arrives here too, and replacing the page someone just
                    // stopped loading with an error is the opposite of what they asked for.
                    if !beacon_core::error_page::is_cancellation(error) {
                        self.show_error_page(*tab_id, url.as_str(), error);
                    }
                }
                BeaconEvent::TabsChanged => self.save_session(false),
                _ => {}
            }
            self.pending.push(Outgoing::Core(event));
        }
    }

    /// Push the shared error page into a tab whose navigation failed.
    ///
    /// The tab keeps its history, its address and its reload button: what failed is a
    /// page, not the browser, and the shell should not have to draw a special state for it.
    fn show_error_page(&mut self, tab_id: TabId, url: &str, error: &str) {
        {
            let mut tabs = self.tabs.lock().unwrap();
            if let Some(mut tab) = tabs.get_tab(tab_id) {
                tab.set_loading(false);
                tabs.update_tab(tab_id, &tab);
            }
        }
        let html = beacon_core::error_page::build(url, error);
        self.send_and_draw(
            tab_id,
            TabCommand::LoadHtml {
                html,
                base_url: url.to_string(),
            },
        );
    }

    /// Write the open tabs to the session file, so the next start can offer them back.
    ///
    /// Done here rather than asked of the shell: a session that only some frontends save is
    /// worse than none, and this layer already sees every change to the tab list. A private
    /// browser writes nothing -- that is most of what makes it private. Unless `always`, only
    /// when that differs from what the file holds.
    fn save_session(&mut self, always: bool) {
        if self.private {
            return;
        }
        let tabs = self.tabs.lock().unwrap();
        let active = tabs.active();
        let session: Vec<beacon_core::session::SessionTab> = tabs
            .order()
            .iter()
            .filter_map(|id| {
                tabs.get_tab(*id).map(|tab| beacon_core::session::SessionTab {
                    url: tab.url().to_string(),
                    pinned: tab.is_pinned(),
                    active: Some(*id) == active,
                    history: tab
                        .tab_handle()
                        .and_then(|h| beacon_core::session::tab_history(tab.url().as_str(), h.history(), tab.saved_history())),
                })
            })
            .collect();
        drop(tabs);
        // An empty list is the moment between closing the last tab and opening the next
        // one, not a session with nothing in it. Writing it would lose the real one.
        if session.is_empty() {
            return;
        }

        // `TabsChanged` also fires for a new favicon, which is not a session change, so only
        // what the session keeps is compared. The shown entry's title is kept: a new one
        // does rewrite the file.
        let fingerprint = beacon_core::session::fingerprint(&session);
        if fingerprint == self.session_written && !always {
            return;
        }
        self.session_written = fingerprint;
        beacon_core::session::save(&session);
    }

    /// Push the engine viewport derived from what the shell last said about this tab.
    ///
    /// Three numbers collapse into two here. The engine lays out in CSS pixels and
    /// rasterizes at `DEVICE_PIXEL_RATIO`, so zoom is expressed as a *smaller viewport* at a
    /// *higher* raster ratio -- the page then lays out as though the window were smaller and
    /// is drawn large, which is what zoom means. Sending a scaled-up viewport instead would
    /// reflow the page rather than magnify it.
    fn apply_viewport(&mut self, tab_id: TabId) {
        let Some(vs) = self.viewports.get(&tab_id).copied() else { return };

        // Process-wide in the engine, so it belongs to whichever tab last drew. Re-storing it
        // on activation and on every viewport change is what keeps a zoomed background tab
        // from deciding the foreground tab's resolution.
        let effective = (vs.scale * vs.zoom).max(0.1);
        let raster_dpr = (effective.ceil() as u32).clamp(1, 4);
        gosub_render_pipeline::render::DEVICE_PIXEL_RATIO.store(raster_dpr, std::sync::atomic::Ordering::Relaxed);

        let width = ((vs.logical_width as f32) / vs.zoom).round().max(1.0) as u32;
        let height = ((vs.logical_height as f32) / vs.zoom).round().max(1.0) as u32;
        self.send_and_draw(tab_id, TabCommand::SetViewport { x: 0, y: 0, width, height });
    }

    /// Make `tab_id` the active tab and wake it. The tab shown before is the caller's to
    /// suspend.
    fn show(&mut self, tab_id: TabId) {
        self.tabs.lock().unwrap().mark_active(tab_id);
        self.beacon.mru_mut().touch(tab_id);

        // Re-assert this tab's viewport: the raster DPR is process-wide, so whatever the last
        // active tab wanted is still in force until something says otherwise.
        self.apply_viewport(tab_id);
        self.send(tab_id, TabCommand::ResumeDrawing { fps: DRAW_FPS });
    }

    fn zoom_of(&self, tab_id: TabId) -> f32 {
        self.viewports.get(&tab_id).map(|v| v.zoom).unwrap_or(1.0)
    }

    /// Open a tab on `address`, optionally at a given strip position, and return its handle.
    /// Shared by `beacon_open_tab` and `beacon_reopen_closed_tab` so a reopened tab is in
    /// every respect an ordinary one. 0 at `useragent.tab.max_opened`.
    fn open_tab_at(&mut self, address: &str, position: Option<usize>) -> u64 {
        if self.tab_limit_reached() {
            return 0;
        }
        self.open_tab_with_history(address, position, None)
    }

    /// Whether this browser is at `useragent.tab.max_opened`.
    fn tab_limit_reached(&self) -> bool {
        let open = self.tabs.lock().unwrap().tab_count();
        beacon_core::engine::tab_limit_reached(self.engine.settings(), open)
    }

    /// [`open_tab_at`](Self::open_tab_at), with a saved history for the engine tab to take
    /// instead of loading `address` as a new page.
    fn open_tab_with_history(&mut self, address: &str, position: Option<usize>, history: Option<gosub_engine::tab::History>) -> u64 {
        let Ok((mode, url)) = beacon_core::address_parser::GosubAddressParser::parse_address(address) else {
            return 0;
        };
        // What the tab's address bar will read. For `view-source:` that is the prefixed
        // form, not the page behind it: the tab is showing the source, and reload has to be
        // able to work that out from the address alone.
        let display = displayed_url(&mode, &url);

        let mut tab = GosubTab::new(display.clone(), display.as_str());
        let Ok(engine_handle) = self.engine.create_tab(runtime(), Some(display.as_str()), Some((1024, 768))) else {
            return 0;
        };
        tab.set_tab_handle(engine_handle.clone());
        tab.set_saved_history(history.clone());
        tab.set_loading(true);

        let tab_id = tab.id();
        self.tabs.lock().unwrap().add_tab(tab, position);
        self.beacon.bind_engine_tab(engine_handle.tab_id, tab_id);
        self.beacon.mru_mut().insert_unused(tab_id);

        match history.filter(|_| source_mode(&mode).is_none()) {
            Some(history) => self.send_and_draw(tab_id, TabCommand::RestoreHistory { history }),
            None => self.load(tab_id, address),
        }
        self.handle_for(tab_id)
    }

    /// Load `address` into an existing tab, honouring what the address asks for.
    ///
    /// One path for every way a load starts -- a typed address, a menu item, a reopened
    /// tab, a restarted worker -- so `view-source:` typed into the address bar and
    /// `beacon_view_source` cannot end up meaning different things.
    fn load(&mut self, tab_id: TabId, address: &str) {
        self.load_reloading(tab_id, address, None);
    }

    /// [`load`](Self::load), where `reload` is `Some(ignore_cache)` when the user reloads the
    /// tab. Only a source view uses it: a page the engine loaded is reloaded by the engine.
    fn load_reloading(&mut self, tab_id: TabId, address: &str, reload: Option<bool>) {
        // Answering a question loads its page again, so one left open past here would
        // pull the tab back from wherever it is going now.
        self.questions.retain(|_, question| question.tab_id != tab_id);
        let Ok((mode, url)) = beacon_core::address_parser::GosubAddressParser::parse_address(address) else {
            return;
        };
        match source_mode(&mode) {
            Some(highlighted) => self.load_source(tab_id, url, highlighted, reload),
            None => {
                {
                    let mut tabs = self.tabs.lock().unwrap();
                    if let Some(mut tab) = tabs.get_tab(tab_id) {
                        tab.set_url(url.clone());
                        tab.set_loading(true);
                        tabs.update_tab(tab_id, &tab);
                    }
                }
                self.send_and_draw(tab_id, TabCommand::Navigate { url: url.to_string() });
            }
        }
    }

    /// Show the source of `inner` in `tab_id`, highlighted or raw.
    ///
    /// The engine fetches the bytes (with the zone's cookies) and the marked-up result is
    /// pushed in as a page. `beacon_core::source_page` owns both halves, and the GTK shell
    /// renders the same one. `reload` as for [`load_reloading`](Self::load_reloading).
    fn load_source(&mut self, tab_id: TabId, inner: url::Url, highlighted: bool, reload: Option<bool>) {
        let prefix = if highlighted { "view-source:" } else { "raw:" };
        let display = url::Url::parse(&format!("{prefix}{inner}")).unwrap_or_else(|_| inner.clone());

        let handle = {
            let mut tabs = self.tabs.lock().unwrap();
            let Some(mut tab) = tabs.get_tab(tab_id) else { return };
            // The favicon belonged to the rendered page; source is not that page.
            tab.set_favicon(None);
            tab.set_title(display.as_str());
            tab.set_url(display.clone());
            tab.set_loading(false);
            tabs.update_tab(tab_id, &tab);
            tab.tab_handle()
        };
        let Some(handle) = handle else { return };

        // Subscribed here, before the fetch is sent, so its answer cannot go past unseen.
        let events = self.engine.subscribe_events();
        runtime().spawn(async move {
            let html = match beacon_core::source_page::load(&inner, highlighted, reload, &handle, events).await {
                Ok(html) => html,
                // A source view that failed is a failed navigation like any other, and gets
                // the same page rather than an empty tab.
                Err(e) => beacon_core::error_page::build(display.as_str(), &e),
            };
            let _ = handle
                .send(TabCommand::LoadHtml {
                    html,
                    base_url: display.to_string(),
                })
                .await;
            let _ = handle.send(TabCommand::ResumeDrawing { fps: DRAW_FPS }).await;
        });
    }

    /// Blit the tab's latest composited frame onto the view it is attached to.
    ///
    /// Shared by `beacon_draw_view` and by the resize, which must repaint for itself: the
    /// two disagreeing about how a frame reaches a view is exactly how one of them ends up
    /// showing nothing.
    #[cfg(target_os = "macos")]
    fn present_latest(&mut self, tab_id: TabId) -> bool {
        let engine_id = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.engine_tab_id());
        let Some(engine_id) = engine_id else { return false };
        let Some(ExternalHandle::WgpuTextureId { id, .. }) = self.engine.compositor.frame_for(engine_id) else {
            return false;
        };
        let Some((_, page)) = gosub_renderer_vello::WgpuContextProvider::get_texture(&*self.gpu, id) else {
            return false;
        };
        let gpu = self.gpu.clone();
        match self.views.get_mut(&tab_id) {
            // What `present` reports, not merely "a view exists": a shell told the page was
            // drawn when it was not has no way to tell a blank view from a blank page.
            Some(surface) => surface.present(&gpu, &page),
            None => false,
        }
    }

    fn send(&self, tab_id: TabId, command: TabCommand) {
        let handle = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.tab_handle());
        let Some(handle) = handle else { return };
        runtime().spawn(async move {
            let _ = handle.send(command).await;
        });
    }

    fn send_and_draw(&self, tab_id: TabId, command: TabCommand) {
        let handle = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.tab_handle());
        let Some(handle) = handle else { return };
        runtime().spawn(async move {
            let _ = handle.send(command).await;
            // Drawing stays suspended until asked; navigating does not resume it.
            let _ = handle.send(TabCommand::ResumeDrawing { fps: DRAW_FPS }).await;
        });
    }
}

// ── lifecycle ────────────────────────────────────────────────────────────────

/// Point the profile at `dir`, the way `--user-data-dir` does for the other shells: see
/// [`beacon_core::paths::open_folder`]. NULL keeps whatever an earlier browser picked (the
/// platform default if none did).
fn pick_profile(dir: *const c_char) -> anyhow::Result<()> {
    if dir.is_null() {
        return Ok(());
    }
    let dir = unsafe { CStr::from_ptr(dir) }
        .to_str()
        .map(std::path::PathBuf::from)
        .map_err(|_| anyhow::anyhow!("user_data_dir is not UTF-8"))?;
    beacon_core::paths::open_folder(&dir)
}

/// Why the last [`beacon_new`] failed, worded for the user; `None` after one that worked.
static LAST_ERROR: Mutex<Option<StartupError>> = Mutex::new(None);

/// Create a browser. Returns NULL if the engine could not start; [`beacon_last_error`]
/// then says why.
///
/// # Safety
/// `config` may be NULL for defaults; if not, it must point at a valid `BeaconConfig`
/// whose `user_data_dir` is NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn beacon_new(config: *const BeaconConfig) -> *mut BeaconBrowser {
    init_logging();
    let result = unsafe { new_browser(config) };
    let mut last = LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner());
    match result {
        Ok(browser) => {
            *last = None;
            Box::into_raw(browser)
        }
        Err(e) => {
            log::error!("beacon_new: {e:#}");
            *last = Some(StartupError::from_error(&e));
            std::ptr::null_mut()
        }
    }
}

/// [`beacon_new`] without the bookkeeping.
///
/// # Safety
/// As for [`beacon_new`].
unsafe fn new_browser(config: *const BeaconConfig) -> anyhow::Result<Box<BeaconBrowser>> {
    let private = unsafe { config.as_ref() }.map(|c| c.private_mode).unwrap_or(false);
    let dir = unsafe { config.as_ref() }.map_or(std::ptr::null(), |c| c.user_data_dir);
    pick_profile(dir)?;

    #[cfg(not(target_os = "macos"))]
    let backend = Arc::new(gosub_renderer_skia::SkiaBackend::new());

    #[cfg(target_os = "macos")]
    let (gpu_context, backend) = {
        let context = Arc::new(gpu::FfiWgpuContext::new(runtime()).map_err(|e| anyhow::anyhow!("{e}"))?);
        let backend = gosub_renderer_vello::VelloBackend::new(context.clone()).map_err(|e| anyhow::anyhow!("Vello backend: {e:?}"))?;
        (context, Arc::new(backend))
    };

    // Locked here rather than by the engine, so the log has the engine's start too, a
    // failed one included. A private browser leaves no log behind.
    beacon_core::paths::lock_profile()?;
    if !private {
        open_log_file();
    }
    let mut engine = BrowserEngine::<FfiConfig>::new(runtime(), private, backend)?;
    let events = engine
        .take_event_rx()
        .ok_or_else(|| anyhow::anyhow!("engine event stream already taken"))?;
    let resources = engine
        .take_resource_rx()
        .ok_or_else(|| anyhow::anyhow!("engine resource stream already taken"))?;
    let redraw = engine.take_redraw_rx();

    let tabs = Arc::new(Mutex::new(GosubTabManager::new()));
    let beacon = Beacon::new(
        tabs.clone(),
        runtime().handle().clone(),
        std::rc::Rc::new(beacon_core::platform::NullPlatform),
    );

    Ok(Box::new(BeaconBrowser {
        engine,
        beacon,
        tabs,
        events,
        resources,
        redraw,
        handles: HashMap::new(),
        next_handle: 1,
        favicon: Vec::new(),
        history: Vec::new(),
        timings: Vec::new(),
        logs: Vec::new(),
        requests: Vec::new(),
        settings: Vec::new(),
        forward: Vec::new(),
        session: Vec::new(),
        session_written: String::new(),
        hit_tabs: HashMap::new(),
        hit: None,
        next_hit_token: 1,
        private,
        viewports: HashMap::new(),
        progress: HashMap::new(),
        offers: HashMap::new(),
        next_offer: 1,
        picker: None,
        invalid_anchor: None,
        questions: HashMap::new(),
        next_question: 1,
        pending: Vec::new(),
        strings: Vec::new(),
        frame: Vec::new(),
        #[cfg(target_os = "macos")]
        gpu: gpu_context,
        #[cfg(target_os = "macos")]
        views: HashMap::new(),
    }))
}

/// Why the last [`beacon_new`] returned NULL, in a sentence for the user. NULL when it did
/// not fail. Free with `beacon_string_free`.
#[no_mangle]
pub extern "C" fn beacon_last_error() -> *mut c_char {
    last_error(|e| Some(e.reason.clone()))
}

/// What the user can do about [`beacon_last_error`] (a command to run, a keychain to
/// unlock). NULL when there is nothing to suggest. Free with `beacon_string_free`.
#[no_mangle]
pub extern "C" fn beacon_last_error_hint() -> *mut c_char {
    last_error(|e| e.hint.clone())
}

/// The error behind [`beacon_last_error`] as Beacon has it, for a bug report. Free with
/// `beacon_string_free`.
#[no_mangle]
pub extern "C" fn beacon_last_error_detail() -> *mut c_char {
    last_error(|e| Some(e.detail.clone()))
}

fn last_error(field: impl FnOnce(&StartupError) -> Option<String>) -> *mut c_char {
    let last = LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner());
    last.as_ref().and_then(field).map_or(std::ptr::null_mut(), |s| to_c_string(&s))
}

/// Destroy a browser. Safe to call with NULL.
///
/// Returns once the engine has stopped: every tab closed and its storage released. The
/// host may exit straight after. Safe to call from any thread, a Tokio task's included.
///
/// # Safety
/// `browser` must have come from [`beacon_new`] and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn beacon_free(browser: *mut BeaconBrowser) {
    if !browser.is_null() {
        let mut browser = *unsafe { Box::from_raw(browser) };
        // A scroll fires no `TabsChanged`, so where each page was scrolled to is written
        // here, while the engine still knows it.
        browser.save_session(true);
        let BeaconBrowser { engine, .. } = browser;
        // `shutdown` blocks on the runtime, and blocking inside one panics: a host calling
        // this from a Tokio task would abort. A thread of its own is inside none.
        std::thread::scope(|s| {
            s.spawn(|| engine.shutdown(runtime()));
        });
    }
}

/// Free a string returned by this library. Safe to call with NULL.
///
/// # Safety
/// `s` must have come from one of this library's string-returning functions.
#[no_mangle]
pub unsafe extern "C" fn beacon_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

// ── tabs ─────────────────────────────────────────────────────────────────────

/// Open a tab on `url` and return its handle, or 0 on failure or at
/// `useragent.tab.max_opened`.
///
/// # Safety
/// `url` must be a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn beacon_open_tab(browser: *mut BeaconBrowser, url: *const c_char) -> u64 {
    let b = browser!(browser, 0);
    let Some(url) = to_str(url) else { return 0 };
    b.open_tab_at(url, None)
}

/// Open a tab immediately after `after`, rather than at the end of the strip.
///
/// What "New Tab to the Right" and "Duplicate Tab" mean: a tab opened from another one
/// belongs beside it, not behind every tab opened since. Falls back to the end of the strip
/// when `after` is not a tab this browser has. 0 on failure or at `useragent.tab.max_opened`,
/// as [`beacon_open_tab`].
///
/// # Safety
/// `url` must be a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn beacon_open_tab_after(browser: *mut BeaconBrowser, url: *const c_char, after: u64) -> u64 {
    let b = browser!(browser, 0);
    let Some(url) = to_str(url) else { return 0 };
    let position = b.tab(after).and_then(|tab_id| b.strip_position(tab_id)).map(|index| index + 1);
    b.open_tab_at(url, position)
}

/// Reopen the most recently closed tab, at the position it was closed from. Returns its
/// handle, or 0 when nothing has been closed or the tab limit is reached; at the limit the tab
/// stays on the closed list.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_reopen_closed_tab(browser: *mut BeaconBrowser) -> u64 {
    let b = browser!(browser, 0);
    if b.tab_limit_reached() {
        return 0;
    }
    let Some(closed) = b.beacon.closed_mut().pop() else { return 0 };
    b.open_tab_at(&closed.url, closed.position)
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_close_tab(browser: *mut BeaconBrowser, tab: u64) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    if b.tabs.lock().unwrap().tab_count() <= 1 {
        return;
    }
    if let Some(handle) = b.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.tab_handle()) {
        b.beacon.unbind_engine_tab(handle.tab_id);
        b.engine.close_tab(runtime(), handle.tab_id);
    }
    let shown = b.tabs.lock().unwrap().active();
    // Remember it before it goes, so Cmd+Shift+T has something to bring back.
    let closed = {
        let manager = b.tabs.lock().unwrap();
        let position = manager.order().iter().position(|id| *id == tab_id);
        manager.get_tab(tab_id).map(|t| (t.url().to_string(), position))
    };
    if let Some((url, position)) = closed {
        b.beacon.closed_mut().push(url, position);
    }

    b.tabs.lock().unwrap().remove_tab(tab_id);
    b.beacon.mru_mut().forget(tab_id);
    b.viewports.remove(&tab_id);
    b.progress.remove(&tab_id);
    b.questions.retain(|_, question| question.tab_id != tab_id);
    // Before the handle goes: `beacon_detach_view` resolves the tab through it, so a shell
    // that detaches after closing -- which is the order a tab strip closes a tab in -- would
    // find nothing and leave the surface behind, alive over a view it no longer draws.
    #[cfg(target_os = "macos")]
    b.views.remove(&tab_id);
    b.handles.remove(&tab);

    // `remove_tab` hands `active` to a neighbour whichever tab went. Closing one in the
    // background keeps the shown one; closing the shown one shows the neighbour, which was
    // suspended in the background and has to be woken, and the shell has to be told.
    let mut events = vec![BeaconEvent::TabsChanged];
    match shown {
        Some(shown) if shown != tab_id => b.tabs.lock().unwrap().mark_active(shown),
        _ => {
            let next = b.tabs.lock().unwrap().active();
            if let Some(next) = next {
                b.show(next);
                events.push(BeaconEvent::ActiveTabChanged(next));
            }
        }
    }
    b.queue(events);
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_activate_tab(browser: *mut BeaconBrowser, tab: u64) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let previous = b.tabs.lock().unwrap().active();
    if previous == Some(tab_id) {
        return;
    }

    // A background tab that keeps drawing at 30fps is a laptop-fan bug, and with one shared
    // GPU context it also competes with the tab the user is actually looking at.
    if let Some(previous) = previous {
        b.send(previous, TabCommand::SuspendDrawing);
    }

    b.show(tab_id);
}

/// Whether this browser is a private session: cookies and storage in memory only, and no
/// visited history recorded. Bookmarks and settings are still the shared, persistent ones,
/// which is what mainstream browsers do too.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_is_private(browser: *mut BeaconBrowser) -> bool {
    let b = browser!(browser, false);
    b.private
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_count(browser: *mut BeaconBrowser) -> usize {
    let b = browser!(browser, 0);
    b.tabs.lock().unwrap().tab_count()
}

/// The tab at `index` in strip order, or 0 if out of range.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_at(browser: *mut BeaconBrowser, index: usize) -> u64 {
    let b = browser!(browser, 0);
    let order = b.tabs.lock().unwrap().order();
    match order.get(index).copied() {
        Some(tab_id) => b.handle_for(tab_id),
        None => 0,
    }
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_active_tab(browser: *mut BeaconBrowser) -> u64 {
    let b = browser!(browser, 0);
    let active = b.tabs.lock().unwrap().active();
    match active {
        Some(tab_id) => b.handle_for(tab_id),
        None => 0,
    }
}

/// The tab's title. Free with [`beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_title(browser: *mut BeaconBrowser, tab: u64) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    let Some(tab_id) = b.tab(tab) else {
        return std::ptr::null_mut();
    };
    let title = b.tabs.lock().unwrap().get_tab(tab_id).map(|t| t.title().to_string());
    match title {
        Some(t) => to_c_string(&t),
        None => std::ptr::null_mut(),
    }
}

/// The tab's URL. Free with [`beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_url(browser: *mut BeaconBrowser, tab: u64) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    let Some(tab_id) = b.tab(tab) else {
        return std::ptr::null_mut();
    };
    let url = b.tabs.lock().unwrap().get_tab(tab_id).map(|t| t.url().to_string());
    match url {
        Some(u) => to_c_string(&u),
        None => std::ptr::null_mut(),
    }
}

macro_rules! tab_flag {
    ($name:ident, $method:ident) => {
        /// # Safety
        /// `browser` must be a live handle from [`beacon_new`].
        #[no_mangle]
        pub unsafe extern "C" fn $name(browser: *mut BeaconBrowser, tab: u64) -> bool {
            let b = browser!(browser, false);
            let Some(tab_id) = b.tab(tab) else { return false };
            let tabs = b.tabs.lock().unwrap();
            tabs.get_tab(tab_id).map(|t| t.$method()).unwrap_or(false)
        }
    };
}

tab_flag!(beacon_tab_is_loading, is_loading);

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_can_go_back(browser: *mut BeaconBrowser, tab: u64) -> bool {
    let b = browser!(browser, false);
    let Some(tab_id) = b.tab(tab) else { return false };
    let tabs = b.tabs.lock().unwrap();
    tabs.get_tab(tab_id).map(|t| t.history().can_go_back()).unwrap_or(false)
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_can_go_forward(browser: *mut BeaconBrowser, tab: u64) -> bool {
    let b = browser!(browser, false);
    let Some(tab_id) = b.tab(tab) else { return false };
    let tabs = b.tabs.lock().unwrap();
    tabs.get_tab(tab_id).map(|t| t.history().can_go_forward()).unwrap_or(false)
}

// ── commands ─────────────────────────────────────────────────────────────────

/// # Safety
/// `browser` must be a live handle; `url` a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn beacon_navigate(browser: *mut BeaconBrowser, tab: u64, url: *const c_char) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let Some(url) = to_str(url) else { return };
    b.load(tab_id, url);
}

/// What to load for `text`, typed into the address bar: the search engine's results for
/// words, the address otherwise. Only for typed text; a bookmark or a link goes to
/// [`beacon_navigate`] as it is. Free with [`beacon_string_free`]; NULL if `text` is not
/// UTF-8.
///
/// # Safety
/// `browser` must be a live handle; `text` a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn beacon_resolve_typed(browser: *mut BeaconBrowser, text: *const c_char) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    let Some(text) = to_str(text) else {
        return std::ptr::null_mut();
    };
    to_c_string(&b.engine.resolve_typed(text))
}

macro_rules! active_command {
    ($name:ident, $command:expr) => {
        /// # Safety
        /// `browser` must be a live handle from [`beacon_new`].
        #[no_mangle]
        pub unsafe extern "C" fn $name(browser: *mut BeaconBrowser) {
            let b = browser!(browser);
            // Leaving the page drops its question, as `load` does.
            if matches!($command, BeaconCommand::Back | BeaconCommand::Forward(_)) {
                if let Some(active) = b.tabs.lock().unwrap().active() {
                    b.questions.retain(|_, question| question.tab_id != active);
                }
            }
            let events = b.beacon.apply($command);
            b.queue(events);
        }
    };
}

active_command!(beacon_back, BeaconCommand::Back);
active_command!(beacon_forward, BeaconCommand::Forward(None));
active_command!(beacon_stop, BeaconCommand::Stop);

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_reload(browser: *mut BeaconBrowser, ignore_cache: bool) {
    let b = browser!(browser);

    // A source view was never a navigation the engine made -- it is HTML this layer built
    // and pushed in -- so there is nothing for the engine to reload. Fetch it again instead,
    // which is what the address in the bar says should happen.
    let active = b.beacon.active();
    let address = active.and_then(|tab_id| b.tabs.lock().unwrap().get_tab(tab_id).map(|t| t.url().to_string()));
    if let (Some(tab_id), Some(address)) = (active, address) {
        if matches!(address.split(':').next(), Some("view-source" | "raw")) {
            b.load_reloading(tab_id, &address, Some(ignore_cache));
            return;
        }
    }

    let events = b.beacon.apply(BeaconCommand::Reload { ignore_cache });
    b.queue(events);
}

// ── input ────────────────────────────────────────────────────────────────────

/// Tell the engine how big the page area is, in CSS pixels, and how many device pixels
/// there are per CSS pixel.
///
/// `scale` is what makes text sharp on a HiDPI display: without it the page is rasterized
/// at 1x and then stretched onto a 2x surface, which looks exactly like bad font
/// rendering and is not.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_set_viewport(browser: *mut BeaconBrowser, tab: u64, width: u32, height: u32, scale: f32) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    if width == 0 || height == 0 {
        return;
    }

    // The rasterizer reads this global rather than taking it per-tab, so it is re-stored
    // whenever a viewport lands -- which is also what happens on activation and resize.
    // With several tabs at different scales the last one to be sized wins, exactly as in
    // the GTK frontend; a per-tab DPR is an engine-side change.
    let zoom = b.zoom_of(tab_id);
    b.viewports.insert(
        tab_id,
        ViewportState {
            logical_width: width,
            logical_height: height,
            scale: scale.max(0.1),
            zoom,
        },
    );
    b.apply_viewport(tab_id);
}

/// Set the page zoom for a tab, as a factor (1.0 = 100%). Clamped to 0.25--5.0, the same
/// range mainstream browsers offer.
///
/// The shell keeps sending the view's *unzoomed* size to [`beacon_set_viewport`]; zoom is
/// applied here, so the two never have to be kept in step by the caller.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_set_zoom(browser: *mut BeaconBrowser, tab: u64, zoom: f32) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let zoom = zoom.clamp(0.25, 5.0);
    let Some(vs) = b.viewports.get_mut(&tab_id) else { return };
    if (vs.zoom - zoom).abs() < 1e-3 {
        return;
    }
    vs.zoom = zoom;
    b.apply_viewport(tab_id);
}

/// The tab's zoom factor; 1.0 when it has never been set.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_zoom(browser: *mut BeaconBrowser, tab: u64) -> f32 {
    let b = browser!(browser, 1.0);
    match b.tab(tab) {
        Some(tab_id) => b.zoom_of(tab_id),
        None => 1.0,
    }
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_mouse_move(browser: *mut BeaconBrowser, tab: u64, x: f32, y: f32) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    b.send(tab_id, TabCommand::MouseMove { x, y });
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_mouse_down(browser: *mut BeaconBrowser, tab: u64, x: f32, y: f32, button: BeaconButton) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let button = match button {
        BeaconButton::Left => MouseButton::Left,
        BeaconButton::Middle => MouseButton::Middle,
        BeaconButton::Right => MouseButton::Right,
    };
    b.send(tab_id, TabCommand::MouseDown { x, y, button });
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_mouse_up(browser: *mut BeaconBrowser, tab: u64, x: f32, y: f32, button: BeaconButton) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let button = match button {
        BeaconButton::Left => MouseButton::Left,
        BeaconButton::Middle => MouseButton::Middle,
        BeaconButton::Right => MouseButton::Right,
    };
    b.send(tab_id, TabCommand::MouseUp { x, y, button });
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_scroll(browser: *mut BeaconBrowser, tab: u64, delta_x: f32, delta_y: f32, precise: bool) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    b.send(tab_id, TabCommand::MouseScroll { delta_x, delta_y, precise });
}

// ── keyboard ─────────────────────────────────────────────────────────────────

/// Bit flags matching the engine's `Modifiers`, and the web's `KeyboardEvent` modifiers.
/// `META` is Command on macOS and the Windows key elsewhere.
pub const BEACON_MOD_SHIFT: u32 = 1;
pub const BEACON_MOD_CONTROL: u32 = 2;
pub const BEACON_MOD_ALT: u32 = 4;
pub const BEACON_MOD_META: u32 = 8;

fn modifiers_from_bits(bits: u32) -> Modifiers {
    let mut m = Modifiers::empty();
    if bits & BEACON_MOD_SHIFT != 0 {
        m |= Modifiers::SHIFT;
    }
    if bits & BEACON_MOD_CONTROL != 0 {
        m |= Modifiers::CONTROL;
    }
    if bits & BEACON_MOD_ALT != 0 {
        m |= Modifiers::ALT;
    }
    if bits & BEACON_MOD_META != 0 {
        m |= Modifiers::META;
    }
    m
}

/// A key went down in the page.
///
/// `key` and `code` are the web's own names -- `KeyboardEvent.key` (`"a"`, `"Enter"`,
/// `"ArrowLeft"`) and `KeyboardEvent.code` (the physical key, `"KeyA"`). The shell maps its
/// platform's key events onto those, because only the shell knows the keyboard layout: a
/// French AZERTY `A` is `KeyQ`, and nothing on this side of the boundary can work that out.
///
/// Pass NULL for `code` when the shell has no physical-key information; `key` is what the
/// engine reads today.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `key` and `code` NUL-terminated or NULL.
#[no_mangle]
pub unsafe extern "C" fn beacon_key_down(browser: *mut BeaconBrowser, tab: u64, key: *const c_char, code: *const c_char, modifiers: u32) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let Some(key) = to_str(key) else { return };
    let code = to_str(code).unwrap_or(key).to_string();
    b.send_and_draw(
        tab_id,
        TabCommand::KeyDown {
            key: key.to_string(),
            code,
            modifiers: modifiers_from_bits(modifiers),
        },
    );
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `key` and `code` NUL-terminated or NULL.
#[no_mangle]
pub unsafe extern "C" fn beacon_key_up(browser: *mut BeaconBrowser, tab: u64, key: *const c_char, code: *const c_char, modifiers: u32) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let Some(key) = to_str(key) else { return };
    let code = to_str(code).unwrap_or(key).to_string();
    b.send(
        tab_id,
        TabCommand::KeyUp {
            key: key.to_string(),
            code,
            modifiers: modifiers_from_bits(modifiers),
        },
    );
}

/// Committed text -- what an input method produced, which is not the same as which keys
/// were pressed. On macOS this is what `NSTextInputClient.insertText` hands you, and it is
/// the only way CJK, dead keys and emoji reach the page correctly.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `text` NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn beacon_text_input(browser: *mut BeaconBrowser, tab: u64, text: *const c_char) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let Some(text) = to_str(text) else { return };
    if text.is_empty() {
        return;
    }
    b.send_and_draw(tab_id, TabCommand::TextInput { text: text.to_string() });
}

// ── tab state the shell displays ─────────────────────────────────────────────

/// The tab's favicon, as the bytes the site served (usually PNG or ICO -- the shell
/// decodes). Returns NULL and writes 0 when the tab has none.
///
/// The bytes are borrowed until the next call to this function, like the strings in
/// [`beacon_poll_events`]. Copy them if you keep them.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `out_len` a valid `size_t*`.
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_favicon(browser: *mut BeaconBrowser, tab: u64, out_len: *mut usize) -> *const u8 {
    let b = browser!(browser, std::ptr::null());
    if !out_len.is_null() {
        unsafe { std::ptr::write(out_len, 0) };
    }
    let Some(tab_id) = b.tab(tab) else {
        return std::ptr::null();
    };
    let bytes = b.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.favicon().map(|f| f.to_vec()));
    let Some(bytes) = bytes else {
        return std::ptr::null();
    };
    if bytes.is_empty() {
        return std::ptr::null();
    }
    b.favicon = bytes;
    if !out_len.is_null() {
        unsafe { std::ptr::write(out_len, b.favicon.len()) };
    }
    b.favicon.as_ptr()
}

/// Load progress as a fraction 0.0--1.0, or -1.0 when nothing is loading or the server never
/// said how big the response is. A determinate bar wants the fraction; -1.0 means show a
/// barber pole, or nothing.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_progress(browser: *mut BeaconBrowser, tab: u64) -> f64 {
    let b = browser!(browser, -1.0);
    match b.tab(tab) {
        Some(tab_id) => b.progress.get(&tab_id).copied().unwrap_or(-1.0),
        None => -1.0,
    }
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_is_pinned(browser: *mut BeaconBrowser, tab: u64) -> bool {
    let b = browser!(browser, false);
    let Some(tab_id) = b.tab(tab) else { return false };
    b.tabs.lock().unwrap().get_tab(tab_id).map(|t| t.is_pinned()).unwrap_or(false)
}

/// Pin or unpin a tab. Pinned tabs are held at the left of the strip and are not closable
/// by the ordinary close gesture -- that rule lives in `beacon-core`, not in the shell.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_set_tab_pinned(browser: *mut BeaconBrowser, tab: u64, pinned: bool) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    let mut manager = b.tabs.lock().unwrap();
    if pinned {
        manager.pin_tab(tab_id);
    } else {
        manager.unpin_tab(tab_id);
    }
}

/// Move a tab to `index` in strip order -- what a drag in the tab bar means.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_move_tab(browser: *mut BeaconBrowser, tab: u64, index: usize) {
    let b = browser!(browser);
    let Some(tab_id) = b.tab(tab) else { return };
    b.tabs.lock().unwrap().reorder(tab_id, index);
}

// ── bookmarks ────────────────────────────────────────────────────────────────

/// Whether the tab's current page is bookmarked.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_tab_is_bookmarked(browser: *mut BeaconBrowser, tab: u64) -> bool {
    let b = browser!(browser, false);
    let Some(tab_id) = b.tab(tab) else { return false };
    let url = b.tabs.lock().unwrap().get_tab(tab_id).map(|t| t.url().to_string());
    match url {
        Some(url) => b.engine.places().is_bookmarked(&url),
        None => false,
    }
}

/// Add or remove a bookmark for the tab's current page; returns the state it ended in.
///
/// Internal `gosub://` pages are not bookmarkable and always return false -- the same rule
/// the GTK shell applies, kept here so every shell gets it for free.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_toggle_bookmark(browser: *mut BeaconBrowser, tab: u64) -> bool {
    let b = browser!(browser, false);
    let Some(tab_id) = b.tab(tab) else { return false };
    let entry = b
        .tabs
        .lock()
        .unwrap()
        .get_tab(tab_id)
        .map(|t| (t.url().to_string(), t.title().to_string()));
    let Some((url, title)) = entry else { return false };
    // Internal pages only. The GTK shell tests for `http`, which also rejects `file://` --
    // a local page is a perfectly reasonable thing to bookmark, and the demo corpus is
    // full of them.
    if url.starts_with("gosub:") || url.starts_with("about:") {
        return false;
    }
    let places = b.engine.places();
    if places.is_bookmarked(&url) {
        places.remove_bookmark(&url);
        false
    } else {
        places.add_bookmark(&url, if title.is_empty() { &url } else { &title });
        true
    }
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_bookmark_count(browser: *mut BeaconBrowser) -> usize {
    let b = browser!(browser, 0);
    b.engine.places().bookmarks().len()
}

/// The bookmark at `index`. Free with [`beacon_string_free`]; NULL when out of range.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_bookmark_url(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.engine.places().bookmarks().get(index) {
        Some(bookmark) => to_c_string(&bookmark.url),
        None => std::ptr::null_mut(),
    }
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_bookmark_title(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.engine.places().bookmarks().get(index) {
        Some(bookmark) => to_c_string(&bookmark.title),
        None => std::ptr::null_mut(),
    }
}

// ── history ──────────────────────────────────────────────────────────────────

/// Search visited pages for `query` and return how many matched, capped at `limit`.
///
/// Read the rows with the functions below. Results are held until the next search, which is
/// what lets an address bar re-query on every keystroke without allocating a list each time.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `query` NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn beacon_history_search(browser: *mut BeaconBrowser, query: *const c_char, limit: usize) -> usize {
    let b = browser!(browser, 0);
    let Some(query) = to_str(query) else {
        b.history.clear();
        return 0;
    };
    if query.is_empty() {
        b.history.clear();
        return 0;
    }
    b.history = b.engine.places().query_visited(query, limit.max(1));
    b.history.len()
}

/// A row from the last [`beacon_history_search`]. Free with [`beacon_string_free`]; NULL
/// when out of range.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_history_url(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.history.get(index) {
        Some(page) => to_c_string(&page.url),
        None => std::ptr::null_mut(),
    }
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_history_title(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.history.get(index) {
        Some(page) => to_c_string(&page.title),
        None => std::ptr::null_mut(),
    }
}

/// How often the page has been visited -- the obvious thing to rank suggestions by.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_history_visit_count(browser: *mut BeaconBrowser, index: usize) -> u64 {
    let b = browser!(browser, 0);
    b.history.get(index).map(|page| page.visit_count).unwrap_or(0)
}

/// Forget every visited page. Bookmarks stay.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_clear_history(browser: *mut BeaconBrowser) {
    let b = browser!(browser);
    b.engine.clear_history();
    b.history.clear();
}

/// Forget every cookie, on disk too.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_clear_cookies(browser: *mut BeaconBrowser) {
    let b = browser!(browser);
    b.engine.clear_cookies();
}

// ── developer panel: logs and timings ────────────────────────────────────────
//
// Both follow the same shape as the history search: take a snapshot, then read it by index.
// A panel that refreshes several times a second must never be walking a live table, and
// handing arrays of structs across a C boundary is how lifetimes get interesting.

/// Levels as `log` orders them, so 1 is the loudest. Matches `log::Level`.
pub const BEACON_LOG_ERROR: u32 = 1;
pub const BEACON_LOG_WARN: u32 = 2;
pub const BEACON_LOG_INFO: u32 = 3;
pub const BEACON_LOG_DEBUG: u32 = 4;
pub const BEACON_LOG_TRACE: u32 = 5;

/// Copy the newest `max` log records and return how many are available to read.
///
/// What is captured depends on `BEACON_LOG`/`RUST_LOG`, which default to warnings only -
/// a developer panel showing nothing usually means the level, not a missing feature.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_log_snapshot(browser: *mut BeaconBrowser, max: usize) -> usize {
    let b = browser!(browser, 0);
    b.logs = devtools::log_snapshot(max);
    b.logs.len()
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_log_message(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.logs.get(index) {
        Some(line) => to_c_string(&line.message),
        None => std::ptr::null_mut(),
    }
}

/// Which crate or module emitted it - the useful thing to filter a busy log by.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_log_target(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.logs.get(index) {
        Some(line) => to_c_string(&line.target),
        None => std::ptr::null_mut(),
    }
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_log_level(browser: *mut BeaconBrowser, index: usize) -> u32 {
    let b = browser!(browser, 0);
    b.logs.get(index).map(|line| line.level as u32).unwrap_or(0)
}

/// Empty the buffer. Process-wide: every window's panel clears together, because there is
/// one logger and one buffer behind it.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_log_clear(browser: *mut BeaconBrowser) {
    let b = browser!(browser);
    b.logs.clear();
    devtools::clear_logs();
}

/// When the record was logged, in milliseconds since the Unix epoch. 0 when out of range.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_log_timestamp(browser: *mut BeaconBrowser, index: usize) -> u64 {
    let b = browser!(browser, 0);
    b.logs.get(index).map(|line| line.timestamp_ms).unwrap_or(0)
}

/// Log `message` from the shell itself, at one of the `BEACON_LOG_*` levels, into the same
/// log as the engine: stderr, `beacon.log` in the profile, and the developer panel.
///
/// # Safety
/// `message` must be NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn beacon_log_write(level: u32, message: *const c_char) {
    let Some(message) = to_str(message) else { return };
    let level = match level {
        BEACON_LOG_ERROR => log::Level::Error,
        BEACON_LOG_WARN => log::Level::Warn,
        BEACON_LOG_INFO => log::Level::Info,
        BEACON_LOG_DEBUG => log::Level::Debug,
        _ => log::Level::Trace,
    };
    init_logging();
    log::log!(target: "shell", level, "{message}");
}

/// One row of the engine's timing table, in microseconds.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BeaconTiming {
    pub count: u64,
    pub total_us: u64,
    pub min_us: u64,
    pub max_us: u64,
    pub avg_us: u64,
    pub p50_us: u64,
    pub p75_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
}

/// Take a snapshot of the engine's timing table and return how many namespaces it holds.
///
/// Empty when the engine was built without its `timing` feature: the whole subsystem
/// compiles out, so this is not an error, just nothing to show.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_timing_snapshot(browser: *mut BeaconBrowser) -> usize {
    let b = browser!(browser, 0);
    b.timings = devtools::timings();
    b.timings.len()
}

/// The namespace of a snapshot row -- `html5.parse`, `net.fetch.css`. Free with
/// [`beacon_string_free`]; NULL when out of range.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_timing_namespace(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.timings.get(index) {
        Some(stats) => to_c_string(&stats.namespace),
        None => std::ptr::null_mut(),
    }
}

/// What that namespace measures, in a sentence -- for a tooltip beside the row.
///
/// The engine names its own timers and describes them; a namespace it does not know (one a
/// caller timed by hand) has no description, and this returns NULL rather than repeating
/// the name back. Free with [`beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_timing_describes(browser: *mut BeaconBrowser, index: usize) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.timings.get(index).and_then(|stats| stats.timing) {
        Some(timing) => to_c_string(timing.describes()),
        None => std::ptr::null_mut(),
    }
}

/// The numbers for a snapshot row. False when out of range, leaving `out` untouched.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `out` a valid `BeaconTiming *`.
#[no_mangle]
pub unsafe extern "C" fn beacon_timing_at(browser: *mut BeaconBrowser, index: usize, out: *mut BeaconTiming) -> bool {
    let b = browser!(browser, false);
    if out.is_null() {
        return false;
    }
    let Some(stats) = b.timings.get(index) else {
        return false;
    };
    unsafe {
        std::ptr::write(
            out,
            BeaconTiming {
                count: stats.count,
                total_us: stats.total_us,
                min_us: stats.min_us,
                max_us: stats.max_us,
                avg_us: stats.avg_us,
                p50_us: stats.p50_us,
                p75_us: stats.p75_us,
                p95_us: stats.p95_us,
                p99_us: stats.p99_us,
            },
        );
    }
    true
}

/// Clear the engine's timing table, so the next measurement starts from nothing. The point
/// of a reset button: time one navigation rather than every navigation since launch.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_timing_reset(browser: *mut BeaconBrowser) {
    let b = browser!(browser);
    b.timings.clear();
    devtools::reset_timings();
}

// ── downloads ────────────────────────────────────────────────────────────────

/// What a download is doing. Matches `beacon_core::download::DownloadState`.
#[repr(u32)]
#[derive(Clone, Copy)]
pub enum BeaconDownloadState {
    Running = 0,
    Finished = 1,
    Failed = 2,
    Cancelled = 3,
}

/// The URL a pending offer would fetch. Free with [`beacon_string_free`]; NULL if the offer
/// id is unknown (it has already been answered, or never existed).
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_offer_url(browser: *mut BeaconBrowser, offer: u64) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.offers.get(&offer) {
        Some(pending) => to_c_string(&pending.url),
        None => std::ptr::null_mut(),
    }
}

/// Accept a download offer and write it to `path`. Returns the download id to track it
/// with, or 0 if the offer is unknown.
///
/// The shell chooses the path -- an `NSSavePanel` on macOS -- because where a file goes is a
/// platform question, and the engine should not be inventing a Downloads folder.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `path` NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn beacon_download_accept(browser: *mut BeaconBrowser, offer: u64, path: *const c_char) -> u64 {
    let b = browser!(browser, 0);
    let Some(path) = to_str(path) else { return 0 };
    let Some(pending) = b.offers.remove(&offer) else { return 0 };

    let target = std::path::PathBuf::from(path);
    let filename = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| pending.suggested_filename.clone());

    let id = b.beacon.downloads_mut().next_id();
    b.beacon.downloads_mut().start(id, filename, target.clone());
    b.send(
        pending.tab_id,
        TabCommand::StartDownload {
            id: DownloadId(id),
            url: pending.url,
            target_path: target,
            offer: Some(pending.offer),
        },
    );
    id
}

/// Download `url` from `tab` into `path` without loading it first: a link's Save As. Returns
/// a download id to track it with, or 0.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `url` and `path` NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn beacon_download_url(browser: *mut BeaconBrowser, tab: u64, url: *const c_char, path: *const c_char) -> u64 {
    let b = browser!(browser, 0);
    let Some(tab_id) = b.tab(tab) else { return 0 };
    let (Some(url), Some(path)) = (to_str(url), to_str(path)) else {
        return 0;
    };

    let target = std::path::PathBuf::from(path);
    let filename = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());

    let id = b.beacon.downloads_mut().next_id();
    b.beacon.downloads_mut().start(id, filename, target.clone());
    b.send(
        tab_id,
        TabCommand::StartDownload {
            id: DownloadId(id),
            url: url.to_string(),
            target_path: target,
            offer: None,
        },
    );
    id
}

/// Decline an offer. Doing nothing at all leaks the offer, so a shell that dismisses its
/// save panel should call this.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_reject(browser: *mut BeaconBrowser, offer: u64) {
    let b = browser!(browser);
    b.offers.remove(&offer);
}

/// The page a question was asked for: the one a changed certificate was refused on, or the
/// place an identity is asked for. Free with `beacon_string_free`; NULL for an unknown id.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_question_url(browser: *mut BeaconBrowser, question: u64) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.questions.get(&question) {
        Some(asked) => to_c_string(asked.url.as_str()),
        None => std::ptr::null_mut(),
    }
}

/// Trust the certificate a `BEACON_CERTIFICATE_CHANGED` question was about, exactly that
/// one, and load its page again. False for an unknown id or another kind of question.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_certificate_trust(browser: *mut BeaconBrowser, question: u64) -> bool {
    let b = browser!(browser, false);
    let Some(asked) = take_question(&mut b.questions, question, |asked| asked.fingerprint.is_some()) else {
        return false;
    };
    let Some(fingerprint) = asked.fingerprint else { return false };
    if !b.engine.trust_certificate(&asked.url, &fingerprint) {
        return false;
    }
    b.load(asked.tab_id, asked.url.as_str());
    true
}

/// Make an identity called `name` (UTF-8, not empty) for the place a
/// `BEACON_IDENTITY_ASKED` or `BEACON_IDENTITY_REFUSED` question was asked for, replacing
/// one there, and load the page again. The server sees the name. False for an unknown id,
/// a certificate question, an empty name, or when making it failed.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`]; `name` a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn beacon_identity_make(browser: *mut BeaconBrowser, question: u64, name: *const c_char) -> bool {
    let b = browser!(browser, false);
    let Some(name) = to_str(name).map(str::trim).filter(|name| !name.is_empty()) else {
        return false;
    };
    let Some(asked) = take_question(&mut b.questions, question, |asked| asked.fingerprint.is_none()) else {
        return false;
    };
    if !b.engine.make_identity(&asked.url, name) {
        return false;
    }
    b.load(asked.tab_id, asked.url.as_str());
    true
}

/// Forget the identity a `BEACON_IDENTITY_REFUSED` question's place presents, so it is no
/// longer given there. Whether there was one; false for any other kind of question, which
/// stays open.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_identity_forget(browser: *mut BeaconBrowser, question: u64) -> bool {
    let b = browser!(browser, false);
    let Some(asked) = take_question(&mut b.questions, question, |asked| asked.presented) else {
        return false;
    };
    b.engine.forget_identity(&asked.url)
}

/// Leave a question unanswered. The tab keeps its error page.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_question_dismiss(browser: *mut BeaconBrowser, question: u64) {
    let b = browser!(browser);
    b.questions.remove(&question);
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_count(browser: *mut BeaconBrowser) -> usize {
    let b = browser!(browser, 0);
    b.beacon.downloads().entries().len()
}

/// The download id at `index`, newest last, or 0 out of range.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_at(browser: *mut BeaconBrowser, index: usize) -> u64 {
    let b = browser!(browser, 0);
    b.beacon.downloads().entries().get(index).map(|e| e.id).unwrap_or(0)
}

/// The download's file name. Free with [`beacon_string_free`]; NULL for an unknown id.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_filename(browser: *mut BeaconBrowser, id: u64) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.beacon.downloads().get(id) {
        Some(entry) => to_c_string(&entry.filename),
        None => std::ptr::null_mut(),
    }
}

/// Where the download is being written. Free with [`beacon_string_free`].
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_path(browser: *mut BeaconBrowser, id: u64) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    match b.beacon.downloads().get(id) {
        Some(entry) => to_c_string(&entry.path.to_string_lossy()),
        None => std::ptr::null_mut(),
    }
}

/// Fraction complete 0.0--1.0, or -1.0 when the server gave no total -- show bytes received
/// rather than a bar in that case.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_progress(browser: *mut BeaconBrowser, id: u64) -> f64 {
    let b = browser!(browser, -1.0);
    b.beacon.downloads().get(id).and_then(|e| e.fraction()).unwrap_or(-1.0)
}

/// Bytes written so far.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_received(browser: *mut BeaconBrowser, id: u64) -> u64 {
    let b = browser!(browser, 0);
    b.beacon.downloads().get(id).map(|e| e.received).unwrap_or(0)
}

/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_state(browser: *mut BeaconBrowser, id: u64) -> BeaconDownloadState {
    let b = browser!(browser, BeaconDownloadState::Failed);
    use beacon_core::download::DownloadState;
    match b.beacon.downloads().get(id).map(|e| &e.state) {
        Some(DownloadState::Running) => BeaconDownloadState::Running,
        Some(DownloadState::Finished) => BeaconDownloadState::Finished,
        Some(DownloadState::Cancelled) => BeaconDownloadState::Cancelled,
        Some(DownloadState::Failed(_)) | None => BeaconDownloadState::Failed,
    }
}

/// Open a finished download in the desktop's default application.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_download_open(browser: *mut BeaconBrowser, id: u64) {
    let b = browser!(browser);
    let events = b.beacon.apply(BeaconCommand::OpenDownload(id));
    b.queue(events);
}

// ── events ───────────────────────────────────────────────────────────────────

/// Collect up to `max` events into `out`; returns how many were written. Call until it
/// returns 0. Text in the returned events is borrowed until the next call.
///
/// # Safety
/// `out` must point at space for `max` `BeaconCEvent`s.
#[no_mangle]
pub unsafe extern "C" fn beacon_poll_events(browser: *mut BeaconBrowser, out: *mut BeaconCEvent, max: usize) -> usize {
    let b = browser!(browser, 0);
    if out.is_null() || max == 0 {
        return 0;
    }
    b.pump();
    // The previous batch's strings stop being valid here, which is what the header
    // promises: borrowed until the next poll.
    b.strings.clear();

    let taking = b.pending.len().min(max);
    let batch: Vec<Outgoing> = b.pending.drain(..taking).collect();

    for (i, outgoing) in batch.into_iter().enumerate() {
        let (kind, tab_id, text, number) = match outgoing {
            // Not a `BeaconEvent`: the answer to a question only this ABI asks. The token
            // goes back so a shell with two menus in flight knows which one this answers.
            Outgoing::HitTest(tab_id, token) => (BeaconEventKind::HitTest, Some(tab_id), None, token as f64),
            Outgoing::ClipboardWrite(tab_id, text) => (BeaconEventKind::ClipboardWrite, Some(tab_id), Some(text), 0.0),
            Outgoing::PasteRequested(tab_id) => (BeaconEventKind::PasteRequested, Some(tab_id), None, 0.0),
            Outgoing::Core(event) => match event {
                BeaconEvent::Redraw => (BeaconEventKind::Redraw, None, None, 0.0),
                BeaconEvent::DnsQuestionChanged => (BeaconEventKind::DnsQuestionChanged, None, None, 0.0),
                BeaconEvent::TabsChanged => (BeaconEventKind::TabsChanged, None, None, 0.0),
                BeaconEvent::ActiveTabChanged(t) => (BeaconEventKind::ActiveTabChanged, Some(t), None, 0.0),
                BeaconEvent::TitleChanged(t, title) => (BeaconEventKind::TitleChanged, Some(t), Some(title), 0.0),
                BeaconEvent::UrlChanged(t, url) => (BeaconEventKind::UrlChanged, Some(t), Some(url.to_string()), 0.0),
                BeaconEvent::LoadingChanged(t, loading) => {
                    (BeaconEventKind::LoadingChanged, Some(t), None, if loading { 1.0 } else { 0.0 })
                }
                BeaconEvent::LoadProgress(t, fraction) => (BeaconEventKind::Progress, Some(t), None, fraction.unwrap_or(-1.0)),
                BeaconEvent::FaviconChanged(t) => (BeaconEventKind::FaviconChanged, Some(t), None, 0.0),
                BeaconEvent::NavStateChanged(t) => (BeaconEventKind::NavStateChanged, Some(t), None, 0.0),
                // The tab already has the error page in it (see `queue`); this says what
                // happened, for a shell that wants to put it in a status line or its own log.
                BeaconEvent::NavigationFailed(t, url, error) => {
                    (BeaconEventKind::NavigationFailed, Some(t), Some(format!("{url}: {error}")), 0.0)
                }
                BeaconEvent::TabCrashed(t, error) => (BeaconEventKind::TabCrashed, Some(t), Some(error), 0.0),
                // Parked with an id, as a download offer is: the shell answers when the user
                // does, and the answer acts on what was asked, not on anything it passes back.
                BeaconEvent::CertificateChanged(t, url, fingerprint) => {
                    let question = b.ask(t, url, Some(fingerprint), false);
                    (
                        BeaconEventKind::CertificateChanged,
                        Some(t),
                        Some(beacon_core::devtools::format_fingerprint(&fingerprint)),
                        question as f64,
                    )
                }
                BeaconEvent::IdentityAsked {
                    tab_id,
                    url,
                    message,
                    presented,
                    ..
                } => {
                    let question = b.ask(tab_id, url, None, presented);
                    let kind = if presented {
                        BeaconEventKind::IdentityRefused
                    } else {
                        BeaconEventKind::IdentityAsked
                    };
                    (kind, Some(tab_id), Some(message), question as f64)
                }
                BeaconEvent::HoverUrl(t, url) => (BeaconEventKind::HoverUrl, Some(t), url, 0.0),
                BeaconEvent::CursorChanged(t, cursor) => (
                    BeaconEventKind::CursorChanged,
                    Some(t),
                    None,
                    match cursor {
                        Cursor::Default => 0.0,
                        Cursor::Pointer => 1.0,
                        Cursor::Text => 2.0,
                        // Additive: the Swift side falls through to the arrow for a code it does
                        // not know, so it keeps working until it grows a case for this one.
                        Cursor::Resize => 3.0,
                    },
                ),
                // An offer is parked here with an id rather than pushed at the shell whole: the
                // shell answers asynchronously (a save panel is modal and takes as long as the
                // user does), and by then a second offer may have arrived. The id is what keeps
                // an answer attached to the offer it answers.
                BeaconEvent::DownloadOffered {
                    tab_id,
                    offer: engine_offer,
                    url,
                    suggested_filename,
                    ..
                } => {
                    let offer = b.next_offer;
                    b.next_offer += 1;
                    b.offers.insert(
                        offer,
                        PendingOffer {
                            tab_id,
                            offer: engine_offer,
                            url,
                            suggested_filename: suggested_filename.clone(),
                        },
                    );
                    (
                        BeaconEventKind::DownloadOffered,
                        Some(tab_id),
                        Some(suggested_filename),
                        offer as f64,
                    )
                }
                BeaconEvent::DownloadChanged(id) => (BeaconEventKind::DownloadChanged, None, None, id as f64),
                // One picker is ever open, so the details are a single slot rather than a
                // table keyed like the download offers; the value rides along as the event's
                // text and the kind as its number.
                BeaconEvent::PickerRequested {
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
                } => {
                    b.picker = Some(PickerDetails {
                        anchor: BeaconRect { x, y, width, height },
                        min,
                        max,
                        step,
                    });
                    let kind = match kind {
                        PickerKind::Color => 0.0,
                        PickerKind::Date => 1.0,
                        PickerKind::Time => 2.0,
                        PickerKind::DateTimeLocal => 3.0,
                        PickerKind::Month => 4.0,
                        PickerKind::Week => 5.0,
                    };
                    (BeaconEventKind::Picker, Some(tab_id), Some(value), kind)
                }
                // As for a picker: one slot, the message as the text, the box read back.
                BeaconEvent::FormInvalid {
                    tab_id,
                    x,
                    y,
                    width,
                    height,
                    message,
                } => {
                    b.invalid_anchor = Some(BeaconRect { x, y, width, height });
                    (BeaconEventKind::FormInvalid, Some(tab_id), Some(message), 0.0)
                }
                BeaconEvent::Log(message) => (BeaconEventKind::Log, None, Some(message), 0.0),
            },
        };

        let tab = tab_id.map(|t| b.handle_for(t)).unwrap_or(0);
        let text_ptr = match text {
            Some(t) => {
                let c = CString::new(t).unwrap_or_else(|_| CString::new("").unwrap());
                let ptr = c.as_ptr();
                b.strings.push(c);
                ptr
            }
            None => std::ptr::null(),
        };

        unsafe {
            std::ptr::write(
                out.add(i),
                BeaconCEvent {
                    kind,
                    tab,
                    text: text_ptr,
                    number,
                },
            );
        }
    }
    taking
}

// ── frames ───────────────────────────────────────────────────────────────────

/// Composite the tab's latest frame and lend it to the caller. Returns false when nothing
/// has been rendered yet. Call [`beacon_release_frame`] when done with the pixels.
///
/// On the GPU path this reads the page texture back off the card, which is deliberately the
/// slow route: a shell that cares about speed attaches a view with
/// [`beacon_attach_view`] and never calls this. It exists for headless use - tests,
/// screenshots, thumbnails.
///
/// # Safety
/// `out` must point at a valid `BeaconFrame`.
#[no_mangle]
pub unsafe extern "C" fn beacon_acquire_frame(browser: *mut BeaconBrowser, tab: u64, out: *mut BeaconFrame) -> bool {
    let b = browser!(browser, false);
    if out.is_null() {
        return false;
    }
    let Some(tab_id) = b.tab(tab) else { return false };
    let engine_id = b.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.engine_tab_id());
    let Some(engine_id) = engine_id else { return false };
    let Some(handle) = b.engine.compositor.frame_for(engine_id) else {
        return false;
    };

    let (width, height, scale) = match &handle {
        ExternalHandle::TileCache {
            scale,
            viewport_width,
            viewport_height,
            ..
        } => (
            (f64::from(*viewport_width) * scale).round() as usize,
            (f64::from(*viewport_height) * scale).round() as usize,
            *scale,
        ),
        #[cfg(target_os = "macos")]
        ExternalHandle::WgpuTextureId { id, .. } => match b.gpu.read_back(*id) {
            Some((pixels, w, h)) => {
                b.frame = pixels;
                unsafe {
                    std::ptr::write(
                        out,
                        BeaconFrame {
                            pixels: b.frame.as_ptr(),
                            width: w,
                            height: h,
                            stride: w * 4,
                            dpr: 1,
                        },
                    );
                }
                return true;
            }
            None => return false,
        },
        _ => return false,
    };

    let ExternalHandle::TileCache {
        tiles, scroll_x, scroll_y, ..
    } = handle
    else {
        return false;
    };
    if width == 0 || height == 0 {
        return false;
    }

    // Composite onto opaque white at the frame's own scroll position, exactly as the other
    // frontends do - going through the shared compositor is what gets `fixed` and `sticky`
    // right, and the offset is what makes scrolling visible at all.
    let mut argb = vec![0xFFFF_FFFFu32; width * height];
    composite_tiles(
        &tiles,
        scale,
        (scroll_x, scroll_y),
        &mut TileTarget {
            buf: &mut argb,
            stride: width,
            origin_x: 0,
            origin_y: 0,
            width,
            height,
        },
    );

    // ARGB u32 in native order is BGRA bytes on little-endian, which is what the header
    // promises. Copy once into a buffer we own for the loan.
    b.frame.clear();
    b.frame.reserve(argb.len() * 4);
    for pixel in &argb {
        b.frame.extend_from_slice(&pixel.to_le_bytes());
    }

    unsafe {
        std::ptr::write(
            out,
            BeaconFrame {
                pixels: b.frame.as_ptr(),
                width: width as u32,
                height: height as u32,
                stride: (width * 4) as u32,
                // These tabs are never told a scale of their own (`apply_viewport` sets the
                // process-wide ratio), so theirs is that whole number.
                dpr: scale.round().max(1.0) as u32,
            },
        );
    }
    true
}

/// Return a frame lent by [`beacon_acquire_frame`].
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_release_frame(browser: *mut BeaconBrowser, _tab: u64) {
    let b = browser!(browser);
    // The loan ends here. The buffer is kept allocated for the next frame rather than
    // freed: acquire/release runs at frame rate.
    b.frame.clear();
}

/// Unused today; present so the header can promise a stable ABI while the surface grows.
#[no_mangle]
pub extern "C" fn beacon_reserved(_: *mut c_void) {}

// ── native views (GPU path) ──────────────────────────────────────────────────

/// Draw `tab` directly into a view the shell owns: an `NSView*`. The page is rendered into
/// that view with no copy and no readback, which is what a native chrome wants - it lays the
/// view out among its own widgets and Beacon fills it.
///
/// macOS only. Everywhere else, Windows included, this returns false and the shell draws
/// with [`beacon_acquire_frame`]. It also returns false if the view cannot be wrapped.
///
/// # Safety
/// `view` must be a valid pointer of the platform's expected type, and must outlive the
/// attachment: call [`beacon_detach_view`] before the view is destroyed.
#[no_mangle]
pub unsafe extern "C" fn beacon_attach_view(browser: *mut BeaconBrowser, tab: u64, view: *mut c_void, width: u32, height: u32) -> bool {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (browser, tab, view, width, height);
        false
    }
    #[cfg(target_os = "macos")]
    {
        let b = browser!(browser, false);
        let Some(tab_id) = b.tab(tab) else { return false };

        // A shell with one page view shows every tab in it, so switching tabs arrives here as
        // an attach for a view that already has a surface. Hand that surface to the new tab
        // rather than building another: a surface belongs to the view it draws into, not to
        // whatever is being shown in it.
        //
        // Building a second one is not merely wasteful -- it recompiles the blit pipeline and
        // calls `configure`, which drains the device before it returns. That device is shared
        // with the engine's renderer, and this runs on the thread AppKit dispatches the click
        // on, so a tab switch can stop the whole interface until the GPU is idle.
        if let Some(owner) = b.views.iter().find(|(_, s)| s.covers(view)).map(|(id, _)| *id) {
            let gpu = b.gpu.clone();
            let mut surface = b.views.remove(&owner).expect("found just above");
            surface.resize(&gpu, width, height);
            b.views.insert(tab_id, surface);
            // The view is still showing whatever the last tab left in it, and a page only
            // repaints when the engine says it changed -- which a tab that is merely being
            // looked at again has not. Put this tab's frame up now, or the shell shows the
            // wrong page until something happens to redraw it.
            b.present_latest(tab_id);
            return true;
        }

        match unsafe { gpu::ViewSurface::new(&b.gpu, view, width, height) } {
            Ok(surface) => {
                b.views.insert(tab_id, surface);
                b.present_latest(tab_id);
                true
            }
            Err(e) => {
                log::warn!("beacon_attach_view: {e}");
                false
            }
        }
    }
}

/// Stop drawing into the tab's view. Call this before the view is destroyed.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_detach_view(browser: *mut BeaconBrowser, tab: u64) {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (browser, tab);
    }
    #[cfg(target_os = "macos")]
    {
        let b = browser!(browser);
        if let Some(tab_id) = b.tab(tab) {
            b.views.remove(&tab_id);
        }
    }
}

/// Tell Beacon the attached view changed size, in device pixels.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_resize_view(browser: *mut BeaconBrowser, tab: u64, width: u32, height: u32) {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (browser, tab, width, height);
    }
    #[cfg(target_os = "macos")]
    {
        let b = browser!(browser);
        let Some(tab_id) = b.tab(tab) else { return };
        let gpu = b.gpu.clone();
        let Some(surface) = b.views.get_mut(&tab_id) else { return };
        surface.resize(&gpu, width, height);
        // Reconfiguring throws away what the surface was showing, and the engine's frame at
        // the new size is a layout away. Put the last one back up rather than leave the view
        // blank in the meantime: a stretched page for two frames reads as a resize, an empty
        // one reads as a crash -- and if the page is settled enough that the engine sends no
        // new frame at all, "in the meantime" never ends.
        b.present_latest(tab_id);
    }
}

/// Draw the tab's latest frame into its attached view. Call this when a `BEACON_REDRAW`
/// event arrives, from the shell's own draw cycle.
///
/// Returns false if the tab has no view attached or nothing has been rendered yet.
///
/// # Safety
/// `browser` must be a live handle from [`beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_draw_view(browser: *mut BeaconBrowser, tab: u64) -> bool {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (browser, tab);
        false
    }
    #[cfg(target_os = "macos")]
    {
        let b = browser!(browser, false);
        let Some(tab_id) = b.tab(tab) else { return false };
        b.present_latest(tab_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parked(fingerprint: Option<[u8; 32]>, presented: bool) -> HashMap<u64, Question> {
        let url = url::Url::parse("gemini://example.org/").unwrap();
        HashMap::from([(
            1,
            Question {
                tab_id: TabId::new(),
                url,
                fingerprint,
                presented,
            },
        )])
    }

    #[test]
    fn answering_the_wrong_kind_leaves_the_question_parked() {
        let mut questions = parked(None, false);
        assert!(take_question(&mut questions, 1, |asked| asked.fingerprint.is_some()).is_none());
        assert!(questions.contains_key(&1));
        assert!(take_question(&mut questions, 1, |asked| asked.fingerprint.is_none()).is_some());
        assert!(questions.is_empty());
    }

    #[test]
    fn an_unknown_question_is_not_taken() {
        let mut questions = parked(Some([7; 32]), false);
        assert!(take_question(&mut questions, 2, |_| true).is_none());
        assert_eq!(questions.len(), 1);
    }

    #[test]
    fn only_a_refused_identity_is_there_to_forget() {
        let mut questions = parked(None, false);
        assert!(take_question(&mut questions, 1, |asked| asked.presented).is_none());
        assert!(questions.contains_key(&1));
        let mut questions = parked(None, true);
        assert!(take_question(&mut questions, 1, |asked| asked.presented).is_some());
    }
}
