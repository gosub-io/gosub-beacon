//! The egui frontend: chrome, viewport, and the loop that turns gestures into
//! [`BeaconCommand`]s and [`BeaconEvent`]s into pixels.
//!
//! Everything about *what the browser does* lives in `beacon-core`; this file is only
//! about drawing it and collecting input. Where it reaches past core — sending
//! `TabCommand` straight to a tab handle for pointer and viewport events — that is
//! per-frame input plumbing the command seam has no opinion about yet.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use beacon_core::beacon::{Beacon, DRAW_FPS};
use beacon_core::command::BeaconCommand;
use beacon_core::engine::BrowserEngine;
use beacon_core::event::{BeaconEvent, Cursor};
use beacon_core::tab::{GosubTab, GosubTabManager, TabId};
use eframe::egui_wgpu::RenderState;
use gosub_engine::events::{EngineEvent, MouseButton, TabCommand};
use gosub_render_pipeline::render::backend::ExternalHandle;
use gosub_render_pipeline::render::{argb_u32_to_rgba8, composite_tiles, TileTarget};
use gosub_renderer_vello::{VelloBackend, WgpuContextProvider};
use tokio::runtime::Runtime;

use crate::chrome::{self, Favicons};
use crate::context::EguiContextProvider;
use crate::platform::EguiPlatform;

/// Phone layout: no tab strip and no bookmarks bar, which a phone has no room for. Tabs are
/// behind a button that opens a list of them instead.
const COMPACT: bool = cfg!(target_os = "android");

/// Fling (kinetic scroll) tuning. The release speed is measured over the last `FLING_WINDOW`
/// seconds of the swipe; a finger held still that long before lifting does not fling.
const FLING_WINDOW: f64 = 0.1;
/// How much velocity a fling keeps per millisecond: iOS's "normal" deceleration rate.
const FLING_DECAY: f32 = 0.998;
/// Slower than this at release (points per second) is a drag that ended, not a flick.
const FLING_MIN: f32 = 150.0;
/// A fling has stopped once it is slower than this.
const FLING_STOP: f32 = 20.0;
/// How far a wheel notch with Ctrl held zooms the page: by e to the power of this times the
/// notch's distance in points, so about a fifth per notch.
const WHEEL_ZOOM: f32 = 0.0015;
/// Upper bound on a release speed, against a stray sample pair a few microseconds apart.
const FLING_MAX: f32 = 8000.0;

/// The velocity a finger lifted off with, in points per second, from its last positions, or
/// `None` when that is no flick: too slow, or the finger had stopped before it lifted.
fn fling_velocity(trail: &std::collections::VecDeque<(f64, egui::Pos2)>, now: f64) -> Option<egui::Vec2> {
    let recent: Vec<_> = trail.iter().filter(|(t, _)| now - t <= FLING_WINDOW).collect();
    let (&&(t0, p0), &&(t1, p1)) = (recent.first()?, recent.last()?);
    // The finger must still have been moving when it lifted, over a span long enough to
    // measure: two samples in one frame say nothing about speed.
    if now - t1 > FLING_WINDOW / 2.0 || t1 - t0 < 0.01 {
        return None;
    }
    let velocity = (p1 - p0) / (t1 - t0) as f32;
    let speed = velocity.length();
    (speed >= FLING_MIN).then(|| velocity * (speed.min(FLING_MAX) / speed))
}

/// Bookmark bar text size, in points. A phone needs it big enough to hit with a finger.
const BOOKMARK_TEXT: f32 = if cfg!(target_os = "android") { 16.0 } else { 12.0 };

/// Link-hover status text size, in points.
const STATUS_TEXT: f32 = if cfg!(target_os = "android") { 14.0 } else { 11.0 };

/// This frontend's render configuration: Vello on egui's own wgpu device.
pub type EguiConfig = gosub_engine::DefaultRenderConfig<VelloBackend<EguiContextProvider>>;

/// Per-tab drawing state. Scroll lives here rather than in core because it is a property of
/// how this frontend is presenting the page, and the engine owns the authoritative value.
#[derive(Default)]
struct TabView {
    /// CPU tile-cache path.
    cpu_texture: Option<egui::TextureHandle>,
    /// (engine wgpu texture id, egui handle) for the GPU path. Keyed on the texture id so it
    /// is re-registered only when the texture itself changes — on resize, not every frame.
    gpu_texture: Option<(u64, egui::TextureId)>,
    scroll_x: f32,
    scroll_y: f32,
    page_height: f32,
    viewport: Option<(u32, u32)>,
    /// Screen points per page CSS px, from the engine's `PageScaleChanged`: a page laid out
    /// wider than the screen (a phone showing a desktop page at 980px) is shown scaled down.
    /// `None` while the page is laid out at the screen's size.
    page_scale: Option<f32>,
    /// The display scale the engine was last told about (`SetDisplayScale`).
    display_scale: Option<f32>,
    /// The game, while the tab plays it in place of its page (`gosub://dive`).
    dive: Option<crate::dive::DiveView>,
    /// The settings editor, while the tab is on `gosub://config`.
    config: Option<crate::config_page::ConfigView>,
    /// A text field on the page has focus, by the engine's last `FocusChanged`.
    editable: bool,
}

impl TabView {
    /// Screen points per page CSS px, unzoomed. The engine maps what the user does on screen
    /// into the page itself; this keeps the frontend's own scroll position, which the CPU path
    /// composites at, in page px.
    fn scale(&self) -> f32 {
        self.page_scale.unwrap_or(1.0)
    }

    /// The page's viewport height in its own CSS px: what the engine scrolls by.
    fn page_viewport_height(&self) -> f32 {
        self.viewport.map(|(_, h)| h as f32).unwrap_or(0.0) / self.scale()
    }
}

pub struct BeaconApp {
    rt: &'static Runtime,
    /// The texture registry Vello renders into; the GPU path resolves ids through it.
    context: Arc<EguiContextProvider>,
    /// Taken by `on_exit`, which stops it.
    engine: Option<BrowserEngine<EguiConfig>>,
    beacon: Beacon,
    tabs: Arc<Mutex<GosubTabManager>>,
    event_rx: tokio::sync::broadcast::Receiver<EngineEvent>,
    resource_rx: tokio::sync::broadcast::Receiver<gosub_engine::events::ResourceUpdate>,

    views: HashMap<TabId, TabView>,
    address_bar: String,
    /// True while the address bar is being edited, so engine updates do not fight the caret.
    address_bar_focused: bool,
    status: String,
    cursor: Cursor,
    /// What went wrong, or what an answer did, shown to the user for a moment.
    toasts: chrome::Toasts,
    favicons: Favicons,
    /// Bookmarks, read from the engine's places store at startup and after the star.
    bookmarks: Vec<(String, String)>,
    /// The tabs as last saved (`session::fingerprint`), so the session is written only when
    /// they change.
    session: String,
    /// The fingers on the page, at most two, in the order they went down, and where each was
    /// last seen. One scrolls the page; two pinch it.
    touches: Vec<(egui::TouchId, egui::Pos2)>,
    /// The fingers on the page pinched: their gesture ends without a fling or a tap. Cleared once
    /// the last of them lifts.
    pinched: bool,
    /// Zoom asked for with the mouse (Ctrl and the wheel) or a trackpad pinch this frame, as a
    /// factor; 1 for none.
    wheel_zoom: f32,
    /// The pointer was last driven by a finger, not a mouse. A finger has no hover, so the
    /// link a tap went down on is not shown as hovered after it lifts.
    finger: bool,
    /// The activity strip over the page, while it is switched on (Show activity).
    activity: Option<chrome::ActivityStrip>,
    /// The loading bar along the top of the page.
    progress: chrome::LoadingBar,
    /// Per tab, the queue that forwards [`Self::send_active`]'s commands in order.
    senders: std::cell::RefCell<HashMap<TabId, tokio::sync::mpsc::UnboundedSender<TabCommand>>>,
    /// The tab list is showing in place of the page (compact layout).
    tab_list_open: bool,
    /// The finger's recent positions, with their times, for the speed it lifts off at.
    touch_trail: std::collections::VecDeque<(f64, egui::Pos2)>,
    /// A scroll still going after the finger let go: velocity in points per second, and when
    /// it was last advanced.
    fling: Option<(egui::Vec2, f64)>,
    /// Where the mouse was over the page last frame, so only real movement reaches the engine.
    last_pointer: Option<egui::Pos2>,
    /// What a failed load of the active tab asks the user, shown over the page until answered.
    question: Option<Question>,
    /// A button of the DNS question has the keyboard focus, so space presses that.
    dns_question_focused: bool,
    /// The About box is showing (menu > About).
    about_open: bool,
    /// Why pages cannot be drawn on this GPU, shown in their place (see [`gpu_notice`]).
    /// While it is set no tab is asked to draw.
    gpu_notice: Option<String>,
    /// A menu asked for a paste; the clipboard's text goes into next frame's input.
    paste_requested: bool,
    /// The hit test a long press or right click on the page is waiting for: its token, and
    /// where on screen and on the page it was.
    menu_hit: Option<(u64, egui::Pos2, egui::Vec2)>,
    next_hit_token: u64,
    /// The text field menu to open over the page this frame, at that point.
    open_field_menu: Option<(egui::Pos2, egui::Vec2)>,
    /// Where the open text field menu is.
    field_menu: Option<egui::Pos2>,
    /// The native date or time dialog open over a form control, and what it is for.
    #[cfg(target_os = "android")]
    picker: Option<NativePicker>,
    /// The download the downloads bar shows; its close button cancels it while it runs,
    /// and only dismisses it once it has ended.
    #[cfg(target_os = "android")]
    download_bar: Option<u64>,
    /// The tab each download was started in, which is where a cancel goes.
    #[cfg(target_os = "android")]
    download_tabs: std::collections::HashMap<u64, TabId>,
    /// How far each finished download got on its way into the shared Downloads folder. Written
    /// from the thread that copies it.
    #[cfg(target_os = "android")]
    published: Arc<Mutex<HashMap<u64, Published>>>,
    #[cfg(target_os = "android")]
    egui_ctx: egui::Context,
}

/// A question a failed load asks the user, as GTK asks it in a dialog.
enum Question {
    /// The server showed another certificate than on the first visit; trusting it
    /// stores exactly this one.
    Certificate {
        tab_id: TabId,
        url: url::Url,
        fingerprint: [u8; 32],
    },
    /// The server asked for a client certificate. `refused` while the one presented was
    /// not accepted; `name` is the name being typed for a new one.
    Identity {
        tab_id: TabId,
        url: url::Url,
        message: String,
        refused: Option<u8>,
        name: String,
    },
}

/// A native picker in progress. A date and time control asks for its date first, then its
/// time; `date` holds the first answer while the second dialog is up.
#[cfg(target_os = "android")]
struct NativePicker {
    tab_id: TabId,
    kind: beacon_core::event::PickerKind,
    /// The control's value when it asked, which a cancel puts back.
    original: String,
    date: Option<crate::picker_value::Date>,
    /// Where the time dialog starts.
    time: Option<crate::picker_value::Time>,
}

/// A finished download on its way to the shared Downloads folder.
#[cfg(target_os = "android")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Published {
    Copying,
    Done,
    /// Copying failed; the file stays in the app's own storage.
    Failed,
}

impl BeaconApp {
    /// Expects the profile to be open already: see [`crate::startup`].
    pub fn new(
        egui_ctx: &egui::Context,
        render_state: Option<&RenderState>,
        rt: &'static Runtime,
        urls: Vec<String>,
    ) -> anyhow::Result<Self> {
        // Deliberately NOT holding `rt.enter()` across this function. `BrowserEngine::new`
        // enters the runtime for its own setup, and `create_tab` below does a `block_on` --
        // which panics if it runs while a runtime context is already entered. Holding a
        // guard here stalls startup before the first frame, with an empty log.

        let context = Arc::new(
            EguiContextProvider::from_render_state(render_state)
                .ok_or_else(|| anyhow::anyhow!("eframe is not running its wgpu renderer; Beacon's egui frontend needs it"))?,
        );
        // On a phone, Vello rendering the whole HiDPI viewport takes longer than a frame (~55 ms
        // on a Fairphone 6), so every scroll step lagged. The tile pipeline rasterizes once and
        // scrolls by compositing (~12 ms). The desktop keeps the scene path for now, unless
        // `GOSUB_VELLO_GPU_TILES=1` asks for the phone's path, pinch zoom included.
        let gpu_tiles = cfg!(target_os = "android") || std::env::var("GOSUB_VELLO_GPU_TILES").as_deref() == Ok("1");
        let backend = VelloBackend::new(context.clone())
            .map_err(|e| anyhow::anyhow!("Vello backend: {e:?}"))?
            .with_gpu_tiles(gpu_tiles);

        let mut engine = BrowserEngine::<EguiConfig>::new(rt, false, Arc::new(backend))?;
        // A phone lays pages out as mobile browsers do: at the width their viewport <meta> asks
        // for, or 980px, shown scaled to fit. For this run only, so it never becomes a setting
        // the desktop inherits. BEACON_MOBILE_VIEWPORT turns it on here too, to try it there.
        if cfg!(target_os = "android") || std::env::var_os("BEACON_MOBILE_VIEWPORT").is_some() {
            if let Err(e) = engine
                .settings()
                .set_transient("useragent.viewport.mobile", gosub_engine::Setting::Bool(true))
            {
                log::warn!("mobile viewport: {e}");
            }
        }
        engine.enable_dns_question(rt);
        let event_rx = engine
            .take_event_rx()
            .ok_or_else(|| anyhow::anyhow!("engine event stream already taken"))?;
        let resource_rx = engine
            .take_resource_rx()
            .ok_or_else(|| anyhow::anyhow!("engine resource stream already taken"))?;

        // Repaint whenever a frame is composited. The compositor's notification is the only
        // thing that knows a page changed, so without this egui would idle and the page
        // would appear frozen until the pointer moved.
        if let Some(mut redraw_rx) = engine.take_redraw_rx() {
            let ctx = egui_ctx.clone();
            rt.spawn(async move {
                while redraw_rx.recv().await.is_some() {
                    ctx.request_repaint();
                }
            });
        }

        // The DNS question comes without a frame when only a part of a page failed.
        let mut asked_rx = engine.subscribe_events();
        let ctx = egui_ctx.clone();
        rt.spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match asked_rx.recv().await {
                    Ok(EngineEvent::DnsFallbackAsked(_)) | Err(RecvError::Lagged(_)) => ctx.request_repaint(),
                    Ok(_) => {}
                    Err(RecvError::Closed) => break,
                }
            }
        });

        let tabs = Arc::new(Mutex::new(GosubTabManager::new()));
        let beacon = Beacon::new(tabs.clone(), rt.handle().clone(), Rc::new(EguiPlatform::new(egui_ctx.clone())));

        let gpu_notice = render_state.and_then(|rs| gpu_notice(&rs.adapter.get_info().name));
        let places = engine.places();
        let mut app = Self {
            rt,
            context,
            engine: Some(engine),
            beacon,
            tabs,
            event_rx,
            resource_rx,
            views: HashMap::new(),
            address_bar: String::new(),
            address_bar_focused: false,
            status: String::new(),
            cursor: Cursor::Default,
            toasts: Default::default(),
            favicons: Favicons::default(),
            bookmarks: Vec::new(),
            session: String::new(),
            touches: Vec::new(),
            pinched: false,
            wheel_zoom: 1.0,
            finger: false,
            last_pointer: None,
            question: None,
            dns_question_focused: false,
            about_open: false,
            gpu_notice,
            paste_requested: false,
            menu_hit: None,
            next_hit_token: 0,
            open_field_menu: None,
            field_menu: None,
            touch_trail: Default::default(),
            fling: None,
            tab_list_open: false,
            senders: Default::default(),
            progress: Default::default(),
            activity: None,
            #[cfg(target_os = "android")]
            picker: None,
            #[cfg(target_os = "android")]
            download_bar: None,
            #[cfg(target_os = "android")]
            download_tabs: std::collections::HashMap::new(),
            #[cfg(target_os = "android")]
            published: Default::default(),
            #[cfg(target_os = "android")]
            egui_ctx: egui_ctx.clone(),
        };
        app.bookmarks = places.bookmarks().into_iter().map(|b| (b.title, b.url)).collect();

        // URLs given become the startup tabs; without any (always, on Android) the previous
        // session comes back, as in GTK, or else the home page.
        let mut session = Vec::new();
        let urls = if urls.is_empty() {
            session = beacon_core::session::load();
            session.iter().map(|t| t.url.clone()).collect()
        } else {
            urls
        };
        let urls = if urls.is_empty() { vec!["gosub://home".to_string()] } else { urls };
        let opened: Vec<Option<TabId>> = if session.is_empty() {
            urls.iter().map(|url| app.open_tab(url)).collect()
        } else {
            session
                .iter()
                .map(|tab| app.open_tab_with_history(&tab.url, tab.history.clone()))
                .collect()
        };
        // A session where nothing would open still leaves a tab to use.
        if opened.iter().all(Option::is_none) {
            app.open_tab("gosub://home");
        }
        for (restored, tab_id) in session.iter().zip(opened) {
            let Some(tab_id) = tab_id else { continue };
            if restored.pinned {
                app.tabs.lock().unwrap().pin_tab(tab_id);
            }
            if restored.active {
                app.activate(tab_id);
            }
        }
        log::info!("beacon-egui ready with {} tab(s)", app.tabs.lock().unwrap().tab_count());
        Ok(app)
    }

    /// Open a tab on `url`, creating the engine tab behind it. Refused at
    /// `useragent.tab.max_opened`.
    fn open_tab(&mut self, url: &str) -> Option<TabId> {
        let open = self.tabs.lock().unwrap().tab_count();
        if beacon_core::engine::tab_limit_reached(self.engine.as_ref()?.settings(), open) {
            self.toasts.push("Tab limit reached".to_string());
            return None;
        }
        self.open_tab_with_history(url, None)
    }

    /// [`open_tab`](Self::open_tab), with a saved history for the engine tab to take instead
    /// of loading `url` as a new page.
    fn open_tab_with_history(&mut self, url: &str, history: Option<gosub_engine::tab::History>) -> Option<TabId> {
        let (_mode, url) = beacon_core::address_parser::GosubAddressParser::parse_address(url).ok()?;

        // The game is not an engine page: its tab gets a blank one underneath.
        let dive = beacon_core::dive::is_dive(&url);
        let url = if dive { url::Url::parse("gosub://blank").ok()? } else { url };

        let mut tab = GosubTab::new(url.clone(), url.as_str());
        let handle = match self.engine.as_mut()?.create_tab(self.rt, Some(url.as_str()), Some((1024, 768))) {
            Ok(handle) => handle,
            Err(e) => {
                self.toasts.push(format!("could not create engine tab: {e}"));
                return None;
            }
        };
        let engine_id = handle.tab_id;
        tab.set_tab_handle(handle.clone());
        tab.set_saved_history(history.clone().filter(|_| !dive));
        tab.set_loading(true);

        let tab_id = tab.id();
        self.tabs.lock().unwrap().add_tab(tab, None);
        self.beacon.bind_engine_tab(engine_id, tab_id);
        self.beacon.mru_mut().insert_unused(tab_id);
        self.views.insert(tab_id, TabView::default());

        let command = match history.filter(|_| !dive) {
            Some(history) => TabCommand::RestoreHistory { history },
            None => TabCommand::Navigate { url: url.to_string() },
        };
        log::debug!("open_tab: engine tab {engine_id:?}: {}", url.as_str());
        let draw = self.draw_command();
        self.rt.spawn(async move {
            if let Err(e) = handle.send(command).await {
                log::warn!("open command was not delivered: {e:?}");
            }
            if let Some(draw) = draw {
                let _ = handle.send(draw).await;
            }
        });
        if dive {
            self.start_dive(tab_id);
        }
        Some(tab_id)
    }

    /// Show the game in `tab_id`, over whatever page it has. The game is this frontend's
    /// alone: core's tab keeps the page's address and title, the engine keeps the page, and
    /// leaving the game shows it again.
    fn start_dive(&mut self, tab_id: TabId) {
        let Some(view) = self.views.get_mut(&tab_id) else { return };
        view.dive.get_or_insert_with(Default::default);
        if self.active() == Some(tab_id) {
            self.address_bar = beacon_core::dive::URL.to_string();
            self.progress = Default::default();
            self.fling = None;
        }
    }

    /// Leave the game for the page under it. False when `tab_id` was not playing.
    fn leave_dive(&mut self, tab_id: TabId) -> bool {
        if self.views.get_mut(&tab_id).and_then(|v| v.dive.take()).is_none() {
            return false;
        }
        if self.active() == Some(tab_id) {
            if let Some(tab) = self.tabs.lock().unwrap().get_tab(tab_id) {
                self.address_bar = tab.url().to_string();
            }
        }
        true
    }

    fn is_diving(&self, tab_id: TabId) -> bool {
        self.views.get(&tab_id).is_some_and(|v| v.dive.is_some())
    }

    /// What a tab is called in the strip and the tab list.
    fn tab_title(&self, tab_id: TabId, tab: &GosubTab) -> String {
        if self.is_diving(tab_id) {
            beacon_core::dive::TITLE.to_string()
        } else if beacon_core::settings::is_editor_url(tab.url()) {
            "Advanced settings".to_string()
        } else if tab.title().is_empty() {
            tab.url().to_string()
        } else {
            tab.title().to_string()
        }
    }

    /// Whether the active tab is playing the game.
    fn diving(&self) -> bool {
        self.active().is_some_and(|id| self.is_diving(id))
    }

    fn active(&self) -> Option<TabId> {
        self.tabs.lock().unwrap().active()
    }

    /// What starts a tab drawing, unless this GPU cannot draw pages: a page drawn on a Mali
    /// loses the device, and egui's own drawing with it, and the app goes down.
    fn draw_command(&self) -> Option<TabCommand> {
        self.gpu_notice.is_none().then_some(TabCommand::ResumeDrawing { fps: DRAW_FPS })
    }

    fn active_handle(&self) -> Option<gosub_engine::tab::TabHandle> {
        let id = self.active()?;
        self.tabs.lock().unwrap().get_tab(id)?.tab_handle()
    }

    /// Send a raw engine command to the active tab. Used for pointer, key and viewport
    /// traffic, which is this frontend's own input plumbing rather than a browser decision.
    ///
    /// In order: a tap is a move, a press and a release, and the engine follows the link under
    /// the pointer as of the press. Sent from a task each, they raced, and a press that beat its
    /// move followed whatever link the pointer was last over -- or none. So each tab gets one
    /// task that forwards its commands as they were queued.
    fn send_active(&self, command: TabCommand) {
        if matches!(command, TabCommand::ResumeDrawing { .. }) && self.draw_command().is_none() {
            return;
        }
        let Some(tab_id) = self.active() else { return };
        let mut senders = self.senders.borrow_mut();
        if let std::collections::hash_map::Entry::Vacant(entry) = senders.entry(tab_id) {
            let Some(handle) = self.active_handle() else { return };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<TabCommand>();
            self.rt.spawn(async move {
                while let Some(command) = rx.recv().await {
                    let _ = handle.send(command).await;
                }
            });
            entry.insert(tx);
        }
        if let Some(tx) = senders.get(&tab_id) {
            let _ = tx.send(command);
        }
    }

    /// Send a command and then make sure the tab is actually drawing. Drawing is suspended
    /// until asked, and neither navigating nor resizing resumes it on its own.
    fn send_active_and_draw(&self, command: TabCommand) {
        self.send_active(command);
        self.send_active(TabCommand::ResumeDrawing { fps: DRAW_FPS });
    }

    /// Switch to a tab: record it, promote it in the MRU list, and follow the address bar.
    fn activate(&mut self, tab_id: TabId) {
        // A fling belongs to the page it started on, and so does a loading bar.
        self.fling = None;
        self.progress = Default::default();
        self.tabs.lock().unwrap().mark_active(tab_id);
        self.beacon.mru_mut().touch(tab_id);
        if self.is_diving(tab_id) {
            self.address_bar = beacon_core::dive::URL.to_string();
        } else if let Some(tab) = self.tabs.lock().unwrap().get_tab(tab_id) {
            self.address_bar = tab.url().to_string();
        }
    }

    /// Close a tab, shutting down its engine worker. Refuses the last one, as GTK does --
    /// a browser with no tabs has nothing to show and no way back.
    fn close_tab(&mut self, tab_id: TabId) {
        if self.tabs.lock().unwrap().tab_count() <= 1 {
            return;
        }
        if let Some(handle) = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.tab_handle()) {
            self.beacon.unbind_engine_tab(handle.tab_id);
            if let Some(engine) = self.engine.as_mut() {
                engine.close_tab(self.rt, handle.tab_id);
            }
        }
        if let Some(tab) = self.tabs.lock().unwrap().get_tab(tab_id) {
            self.beacon.closed_mut().push(tab.url().to_string(), None);
        }
        self.tabs.lock().unwrap().remove_tab(tab_id);
        self.beacon.mru_mut().forget(tab_id);
        self.views.remove(&tab_id);
        // Dropping the sender ends the tab's forwarding task.
        self.senders.borrow_mut().remove(&tab_id);
        self.favicons.forget(tab_id);
        // remove_tab hands over to a neighbour; follow it so the address bar agrees.
        let next = self.tabs.lock().unwrap().active();
        if let Some(next) = next {
            self.activate(next);
        }
    }

    fn dispatch(&mut self, command: BeaconCommand) {
        let events = self.beacon.apply(command);
        self.absorb(events);
    }

    /// Drain everything the engine has said since the last frame.
    fn pump_engine(&mut self, ctx: &egui::Context) {
        loop {
            match self.resource_rx.try_recv() {
                Ok(update) => self.beacon.on_resource_update(update),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        loop {
            match self.event_rx.try_recv() {
                Ok(event) => {
                    log::debug!("engine event: {}", engine_event_name(&event));
                    // A link to the game (the error page's, the help page's): the engine has
                    // no such page, so stop its navigation and show the game instead.
                    if let EngineEvent::Navigation {
                        tab_id: engine_id,
                        event: gosub_engine::events::NavigationEvent::Started { url, .. },
                    } = &event
                    {
                        if beacon_core::dive::is_dive(url) {
                            if let Some(tab_id) = self.beacon.tab_for_engine(*engine_id) {
                                if let Some(handle) = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.tab_handle()) {
                                    self.rt.spawn(async move {
                                        let _ = handle.send(TabCommand::CancelNavigation).await;
                                    });
                                }
                                self.start_dive(tab_id);
                            }
                            continue;
                        }
                    }
                    if let EngineEvent::PageScaleChanged {
                        tab_id: engine_id, scale, ..
                    } = &event
                    {
                        if let Some(view) = self.beacon.tab_for_engine(*engine_id).and_then(|id| self.views.get_mut(&id)) {
                            view.page_scale = (*scale != 1.0).then_some(*scale as f32);
                        }
                        continue;
                    }
                    if self.page_input_event(ctx, &event) {
                        continue;
                    }
                    let out = self.beacon.on_engine_event(event);
                    self.absorb(out);
                }
                // What was missed may have been the DNS question, which stays out.
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => self.sync_dns_question(),
                Err(_) => break,
            }
        }
    }

    /// The engine's side of typing into the page: where focus is, the clipboard, and the
    /// hit test a text field menu waits for. Returns whether `event` was one of those.
    fn page_input_event(&mut self, ctx: &egui::Context, event: &EngineEvent) -> bool {
        let tab_for = |engine_id| self.beacon.tab_for_engine(engine_id);
        match event {
            EngineEvent::FocusChanged {
                tab_id, focused, editable, ..
            } => {
                if let Some(view) = tab_for(*tab_id).and_then(|id| self.views.get_mut(&id)) {
                    view.editable = *focused && *editable;
                }
            }
            // A new page starts with nothing focused, and says nothing about it.
            EngineEvent::Navigation {
                tab_id,
                event: gosub_engine::events::NavigationEvent::Started { .. },
            } => {
                if let Some(view) = tab_for(*tab_id).and_then(|id| self.views.get_mut(&id)) {
                    view.editable = false;
                }
                return false;
            }
            EngineEvent::ClipboardWrite { text, .. } => ctx.copy_text(text.clone()),
            EngineEvent::PasteRequested { tab_id } => {
                if tab_for(*tab_id) == self.active() {
                    self.request_paste(ctx);
                }
            }
            EngineEvent::HitTestResult { tab_id, token, hit } => {
                if let Some((wanted, pos, rel)) = self.menu_hit {
                    if token.0 == wanted {
                        self.menu_hit = None;
                        // An answer from a tab no longer in front has no menu to open.
                        if hit.is_editable && tab_for(*tab_id) == self.active() {
                            self.open_field_menu = Some((pos, rel));
                            ctx.request_repaint();
                        }
                    }
                }
            }
            _ => return false,
        }
        true
    }

    /// Paste into whatever has focus, next frame: the clipboard's text arrives as egui's own
    /// paste, which a text field in the chrome or the page takes.
    fn request_paste(&mut self, ctx: &egui::Context) {
        if cfg!(target_os = "android") {
            // egui-winit's clipboard is its own copy there; see `raw_input_hook`.
            self.paste_requested = true;
            ctx.request_repaint();
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }
    }

    /// Reflect what core said changed.
    fn absorb(&mut self, events: Vec<BeaconEvent>) {
        for event in events {
            match event {
                BeaconEvent::UrlChanged(tab_id, url) => {
                    // The engine committed a page while the game was up: a history step or
                    // the page's own navigation took the tab elsewhere, and the game goes.
                    // The blank page under a tab opened on the game arriving is not that.
                    if url.as_str() != "gosub://blank" {
                        self.leave_dive(tab_id);
                    }
                    if self.active() == Some(tab_id) && !self.is_diving(tab_id) {
                        if !self.address_bar_focused {
                            self.address_bar = url.to_string();
                        }
                        // The link belonged to the page that is gone; the next pointer
                        // move finds what is under it on the new one.
                        self.status.clear();
                    }
                }
                BeaconEvent::HoverUrl(tab_id, url) => {
                    if self.active() == Some(tab_id) {
                        self.status = url.unwrap_or_default();
                    }
                }
                BeaconEvent::CursorChanged(tab_id, cursor) => {
                    if self.active() == Some(tab_id) {
                        self.cursor = cursor;
                    }
                }
                // Core's running commentary (downloads, failed loads); what matters of it is
                // already on screen, in the downloads bar or the error page.
                BeaconEvent::Log(message) => log::warn!("{message}"),
                BeaconEvent::TabCrashed(tab_id, _) => {
                    self.views.remove(&tab_id);
                    self.senders.borrow_mut().remove(&tab_id);
                    self.favicons.forget(tab_id);
                }
                BeaconEvent::FaviconChanged(tab_id) => self.favicons.forget(tab_id),
                BeaconEvent::NavigationFailed(tab_id, url, error) => self.load_error_page(tab_id, &url, &error),
                // Asked over the page when it is the active tab's; a background tab keeps its
                // error page, and asks when it is reloaded in front.
                BeaconEvent::CertificateChanged(tab_id, url, fingerprint) => {
                    if self.active() == Some(tab_id) {
                        self.question = Some(Question::Certificate { tab_id, url, fingerprint });
                    }
                }
                BeaconEvent::IdentityAsked {
                    tab_id,
                    url,
                    status,
                    message,
                    presented,
                } => {
                    if self.active() == Some(tab_id) {
                        let name = url.host_str().unwrap_or_default().to_string();
                        self.question = Some(Question::Identity {
                            tab_id,
                            url,
                            message,
                            refused: presented.then_some(status),
                            name,
                        });
                    }
                }
                // Only the active tab's load is reported. `None` is the load ending, which
                // runs the bar to the end before it goes.
                BeaconEvent::LoadProgress(tab_id, fraction) => {
                    if self.active() == Some(tab_id) && !self.is_diving(tab_id) {
                        self.progress.set(fraction.map(|f| f as f32));
                    }
                }
                // The tab strip, the buttons and the viewport are all rebuilt from current
                // state every frame, so these need no separate handling in an immediate-mode
                // UI -- unlike GTK, where each one has a widget to poke.
                BeaconEvent::Redraw
                | BeaconEvent::TabsChanged
                | BeaconEvent::ActiveTabChanged(_)
                | BeaconEvent::TitleChanged(..)
                | BeaconEvent::LoadingChanged(..)
                | BeaconEvent::NavStateChanged(_)
                | BeaconEvent::DnsQuestionChanged => {}
                #[cfg(target_os = "android")]
                BeaconEvent::PickerRequested {
                    tab_id,
                    kind,
                    value,
                    min,
                    max,
                    ..
                } => self.open_picker(tab_id, kind, value, min.as_deref(), max.as_deref()),
                #[cfg(target_os = "android")]
                BeaconEvent::DownloadOffered {
                    tab_id,
                    offer,
                    url,
                    suggested_filename,
                    ..
                } => self.accept_download(tab_id, offer, url, &suggested_filename),
                #[cfg(target_os = "android")]
                BeaconEvent::DownloadChanged(id) => self.publish_when_finished(id),
                // No bubble at the control here: the message is enough to fix the field. A tab
                // in the background says nothing over the page in front.
                BeaconEvent::FormInvalid { tab_id, message, .. } if self.active() == Some(tab_id) => self.toasts.push(message),
                BeaconEvent::FormInvalid { .. } => {}
                // The desktop egui frontend has no save dialog or pickers yet.
                #[cfg(not(target_os = "android"))]
                BeaconEvent::PickerRequested { .. } | BeaconEvent::DownloadOffered { .. } | BeaconEvent::DownloadChanged(_) => {}
            }
        }
    }

    /// Show the branded error page in a tab whose navigation failed. Stop arrives as a
    /// cancelled navigation and is not an error.
    fn load_error_page(&self, tab_id: TabId, url: &url::Url, error: &str) {
        if beacon_core::error_page::is_cancellation(error) {
            return;
        }
        let Some(handle) = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.tab_handle()) else {
            return;
        };
        let html = if cfg!(target_os = "android") {
            beacon_core::error_page::build_for_touch(url.as_str(), error)
        } else {
            beacon_core::error_page::build(url.as_str(), error)
        };
        let base_url = url.to_string();
        let draw = self.draw_command();
        self.rt.spawn(async move {
            let _ = handle.send(TabCommand::LoadHtml { html, base_url }).await;
            if let Some(draw) = draw {
                let _ = handle.send(draw).await;
            }
        });
    }

    /// Turn the latest composited frame for `tab_id` into something egui can paint.
    fn refresh_texture(&mut self, tab_id: TabId, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let Some(engine_id) = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.engine_tab_id()) else {
            return;
        };
        let Some(handle) = self.engine.as_ref().and_then(|e| e.compositor.frame_for(engine_id)) else {
            log::debug!("no composited frame yet for engine tab {engine_id:?}");
            return;
        };
        let Some(view) = self.views.get_mut(&tab_id) else { return };

        match handle {
            ExternalHandle::TileCache {
                tiles,
                scale,
                viewport_width,
                viewport_height,
                page_height,
                ..
            } => {
                log::debug!(
                    "frame: TileCache {} tile(s) {viewport_width}x{viewport_height} scale={scale} page_height={page_height}",
                    tiles.len()
                );
                view.page_height = page_height;
                let w = (f64::from(viewport_width) * scale).round() as usize;
                let h = (f64::from(viewport_height) * scale).round() as usize;
                if w == 0 || h == 0 {
                    return;
                }
                // Composite onto opaque white at the local (immediate) scroll, then convert to
                // RGBA8 for egui. Going through the shared compositor rather than doing the
                // scroll maths here is what gets `sticky` and `fixed` right.
                let mut buf = vec![0xFFFF_FFFFu32; w * h];
                composite_tiles(
                    &tiles,
                    scale,
                    (view.scroll_x, view.scroll_y),
                    &mut TileTarget {
                        buf: &mut buf,
                        stride: w,
                        origin_x: 0,
                        origin_y: 0,
                        width: w,
                        height: h,
                    },
                );
                let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &argb_u32_to_rgba8(&buf));
                match &mut view.cpu_texture {
                    Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                    None => view.cpu_texture = Some(ctx.load_texture("page", image, egui::TextureOptions::LINEAR)),
                }
            }

            ExternalHandle::WgpuTextureId { id, .. } => {
                log::debug!("frame: WgpuTextureId {id}");
                // Re-register only when the wgpu texture itself changes. The engine renders
                // into the same texture every frame, so keying on anything per-frame would
                // churn a bind-group free+register each time and wreck the frame rate.
                if view.gpu_texture.as_ref().map(|(known, _)| *known == id).unwrap_or(false) {
                    return;
                }
                let Some(state) = frame.wgpu_render_state() else { return };
                let Some((_, texture_view)) = self.context.get_texture(id) else {
                    return;
                };
                if let Some((_, old)) = view.gpu_texture.take() {
                    state.renderer.write().free_texture(&old);
                }
                let registered = state.renderer.write().register_native_texture(
                    self.context.device_ref(),
                    &texture_view,
                    eframe::wgpu::FilterMode::Linear,
                );
                view.gpu_texture = Some((id, registered));
            }

            other => log::debug!("frame: unhandled handle {other:?}"),
        }
    }
}

/// Variant name only -- engine events are chatty and their payloads are large.
fn engine_event_name(event: &EngineEvent) -> &'static str {
    match event {
        EngineEvent::Redraw { .. } => "Redraw",
        EngineEvent::Navigation { .. } => "Navigation",
        EngineEvent::TitleChanged { .. } => "TitleChanged",
        EngineEvent::FavIconChanged { .. } => "FavIconChanged",
        EngineEvent::HoverUrl { .. } => "HoverUrl",
        EngineEvent::CursorChanged { .. } => "CursorChanged",
        EngineEvent::TabCrashed { .. } => "TabCrashed",
        EngineEvent::PageScaleChanged { .. } => "PageScaleChanged",
        EngineEvent::VisualViewportChanged { .. } => "VisualViewportChanged",
        _ => "other",
    }
}

/// Form pickers and downloads on Android, through the Java helper (see `android::helper`).
#[cfg(target_os = "android")]
impl BeaconApp {
    /// Send `commands` to `tab_id`'s engine tab, in order.
    fn send_to_tab(&self, tab_id: TabId, commands: Vec<TabCommand>) {
        let Some(handle) = self.tabs.lock().unwrap().get_tab(tab_id).and_then(|t| t.tab_handle()) else {
            return;
        };
        self.rt.spawn(async move {
            for command in commands {
                let _ = handle.send(command).await;
            }
        });
    }

    /// Open the native dialog a date or time control asked for. Colour, month and week have
    /// no Android dialog, so they are logged and left alone, as GTK does with what it cannot
    /// draw; the engine draws no picker of its own.
    fn open_picker(&mut self, tab_id: TabId, kind: beacon_core::event::PickerKind, value: String, min: Option<&str>, max: Option<&str>) {
        use crate::android::helper;
        use crate::picker_value as pv;
        use beacon_core::event::PickerKind;

        let (date, time) = match kind {
            PickerKind::Date => (pv::parse_date(&value), None),
            PickerKind::Time => (None, pv::parse_time(&value)),
            PickerKind::DateTimeLocal => pv::parse_date_time(&value),
            PickerKind::Color | PickerKind::Month | PickerKind::Week => {
                self.toasts.push(format!(
                    "{kind:?} picker requested (current {value:?}); not available on Android yet"
                ));
                return;
            }
        };
        if kind == PickerKind::Time {
            helper::show_time_picker(time.map(|t| (t.hour, t.minute)));
        } else {
            // A date and time control's bounds carry a time too; the dialog bounds the date.
            let bound = |b: Option<&str>| pv::bound_millis(b.map(|b| b.split('T').next().unwrap_or(b)));
            helper::show_date_picker(date.map(|d| (d.year, d.month, d.day)), bound(min), bound(max));
        }
        self.picker = Some(NativePicker {
            tab_id,
            kind,
            original: value,
            date: None,
            time,
        });
    }

    /// Hand the open dialog's answer to the control: the value and then the close, as GTK
    /// does on OK. A cancel answers with the value the control came in with.
    fn poll_picker(&mut self) {
        use crate::android::helper;
        use crate::picker_value as pv;
        use beacon_core::event::PickerKind;

        let Some(picker) = &mut self.picker else { return };
        // egui sleeps while nothing happens, and a dialog's answer is not an event it sees.
        self.egui_ctx.request_repaint_after(std::time::Duration::from_millis(100));
        let Some(answer) = helper::take_picker_result() else { return };
        let value = if answer.is_empty() {
            None
        } else {
            match picker.kind {
                PickerKind::Date => pv::date_from_dialog(&answer).map(pv::format_date),
                PickerKind::Time => pv::time_from_dialog(&answer).map(pv::format_time),
                PickerKind::DateTimeLocal => match picker.date {
                    // The date is in; ask for the time.
                    None => match pv::date_from_dialog(&answer) {
                        Some(date) => {
                            picker.date = Some(date);
                            helper::show_time_picker(picker.time.map(|t| (t.hour, t.minute)));
                            return;
                        }
                        None => None,
                    },
                    Some(date) => pv::time_from_dialog(&answer).map(|time| format!("{}T{}", pv::format_date(date), pv::format_time(time))),
                },
                PickerKind::Color | PickerKind::Month | PickerKind::Week => None,
            }
        };
        let Some(picker) = self.picker.take() else { return };
        let value = value.unwrap_or(picker.original);
        self.send_to_tab(picker.tab_id, vec![TabCommand::PickerChanged { value }, TabCommand::PickerClosed]);
    }

    /// Take a download the engine offered. There is no save dialog on a phone: it is written
    /// to the app's own storage and copied to Downloads once it finishes.
    fn accept_download(&mut self, tab_id: TabId, offer: gosub_engine::events::DownloadOfferId, url: String, suggested: &str) {
        let Some(dir) = crate::android::download_dir() else { return };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            log::warn!("cannot create {}: {e}", dir.display());
            return;
        }
        let name = download_name(suggested);
        // A download's file appears only once the engine starts writing it, so the paths of
        // the ones already handed out count as taken too. A cancelled one left nothing on
        // disk, so its name is free again.
        let reserved: Vec<_> = self
            .beacon
            .downloads()
            .entries()
            .iter()
            .filter(|e| e.state != beacon_core::download::DownloadState::Cancelled)
            .map(|e| e.path.clone())
            .collect();
        let path = free_path(&dir, &name, &reserved);
        let downloads = self.beacon.downloads_mut();
        let id = downloads.next_id();
        downloads.start(id, name, path.clone());
        self.download_bar = Some(id);
        self.download_tabs.insert(id, tab_id);
        self.send_to_tab(
            tab_id,
            vec![TabCommand::StartDownload {
                id: gosub_engine::events::DownloadId(id),
                url,
                target_path: path,
                offer: Some(offer),
            }],
        );
    }

    /// Once download `id` has finished, copy it into the shared Downloads folder, off the UI
    /// thread. The private copy goes once the shared one is written.
    fn publish_when_finished(&mut self, id: u64) {
        let Some(entry) = self.beacon.downloads().get(id) else { return };
        if entry.state != beacon_core::download::DownloadState::Finished {
            return;
        }
        let mut published = self.published.lock().unwrap();
        if published.contains_key(&id) {
            return;
        }
        published.insert(id, Published::Copying);
        drop(published);

        let (path, name) = (entry.path.clone(), entry.filename.clone());
        let published = self.published.clone();
        let ctx = self.egui_ctx.clone();
        std::thread::spawn(move || {
            let state = if crate::android::helper::publish_download(&path, &name) {
                let _ = std::fs::remove_file(&path);
                Published::Done
            } else {
                Published::Failed
            };
            published.lock().unwrap().insert(id, state);
            ctx.request_repaint();
        });
    }

    /// A strip above the page for the latest download: its progress, then Open once it is in
    /// Downloads. The close button cancels a download still running, and hides the bar until
    /// the next download.
    fn downloads_bar(&mut self, ui: &mut egui::Ui) {
        use beacon_core::download::DownloadState;

        let Some(id) = self.download_bar else { return };
        let Some(entry) = self.beacon.downloads().get(id).cloned() else {
            return;
        };
        let published = self.published.lock().unwrap().get(&id).copied();
        let status = match (&entry.state, published) {
            (DownloadState::Running, _) => match entry.fraction() {
                Some(f) => format!("{:.0}%", f * 100.0),
                None => format!("{} KB", entry.received / 1024),
            },
            (DownloadState::Failed(error), _) => format!("failed: {error}"),
            (DownloadState::Cancelled, _) => "cancelled".to_string(),
            (DownloadState::Finished, Some(Published::Done)) => "in Downloads".to_string(),
            (DownloadState::Finished, Some(Published::Failed)) => "kept in app storage".to_string(),
            (DownloadState::Finished, _) => "saving".to_string(),
        };
        let mut open = false;
        let mut close = false;
        egui::Panel::bottom("downloads")
            .frame(egui::Frame::default().inner_margin(egui::Margin::symmetric(8, 6)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(&entry.filename).strong());
                    ui.label(status);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = ui.add(egui::Button::new("\u{00D7}").frame(false)).clicked();
                        if published == Some(Published::Done) {
                            open = ui.button("Open").clicked();
                        }
                    });
                });
            });
        if open {
            self.dispatch(BeaconCommand::OpenDownload(id));
        }
        if close {
            // A download still arriving is stopped, not just hidden.
            if entry.state == DownloadState::Running {
                if let Some(tab_id) = self.download_tabs.get(&id).copied() {
                    self.send_to_tab(
                        tab_id,
                        vec![TabCommand::CancelDownload {
                            id: gosub_engine::events::DownloadId(id),
                        }],
                    );
                }
            }
            self.download_bar = None;
        }
    }
}

/// A file name for a download: the server's suggestion with anything that would make it a
/// path taken out.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn download_name(suggested: &str) -> String {
    let name: String = suggested
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | '\0') { '_' } else { c })
        .collect();
    let name = name.trim().trim_start_matches('.');
    if name.is_empty() {
        "download".to_string()
    } else {
        name.to_string()
    }
}

/// `dir/name`, or `dir/name (2)` and up when that is taken, the number before the extension.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn free_path(dir: &std::path::Path, name: &str, reserved: &[std::path::PathBuf]) -> std::path::PathBuf {
    let free = |p: &std::path::Path| !p.exists() && !reserved.iter().any(|r| r == p);
    let path = dir.join(name);
    if free(&path) {
        return path;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| free(p))
        .unwrap_or(path)
}

impl eframe::App for BeaconApp {
    // Wait for the engine before the process exits, or its workers race SQLCipher's
    // exit-time cleanup (see `BrowserEngine::shutdown`).
    fn on_exit(&mut self) {
        // The last frame saved what was open before it; this is what is open now, scroll
        // offsets included.
        self.session.clear();
        self.save_session();
        if let Some(engine) = self.engine.take() {
            engine.shutdown(self.rt);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        #[cfg(target_os = "android")]
        let _keyboard = crate::android::KeyboardSync(ctx.clone());
        // Read once: the panel frames below need this while `ui` is borrowed mutably.
        let faint = ui.visuals().faint_bg_color;
        self.pump_engine(&ctx);
        #[cfg(target_os = "android")]
        self.poll_picker();
        self.show_question(&ctx);
        self.show_about(&ctx);
        self.save_session();

        let Some(active) = self.active() else { return };

        // View > Show Activity's shortcut in the GTK frontend.
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::A)) {
            self.toggle_activity();
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack)) {
            self.back_key(&ctx, active);
        }
        // Space on the page a failed navigation shows starts the game, as in GTK.
        let showing_error = self.tabs.lock().unwrap().get_tab(active).is_some_and(|t| t.showing_error());
        if showing_error
            && !self.address_bar_focused
            && !self.dns_question_focused
            && !self.diving()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
        {
            self.start_dive(active);
        }

        // The window runs under the status and navigation bars on Android; keep the chrome
        // and the page out from under them. Added first, so they are the outermost panels.
        #[allow(unused_mut)]
        let mut bottom_inset = 0.0;
        #[cfg(target_os = "android")]
        if let Some((_, top, _, bottom)) = crate::android::content_rect() {
            let ppp = ctx.pixels_per_point();
            let screen = ctx.content_rect().height() * ppp;
            bottom_inset = (screen - bottom as f32) / ppp;
            inset(ui, egui::Panel::top("inset-top"), top as f32 / ppp, faint);
            inset(ui, egui::Panel::bottom("inset-bottom"), bottom_inset, faint);
        }
        self.toasts.show(&ctx, bottom_inset);

        // ── scroll ────────────────────────────────────────────────────────
        // Raw wheel events, not egui's smoothed delta: the engine smooths scrolling itself,
        // and forwarding an already-smoothed value double-smooths it into a slow ramp.
        // Trackpad deltas are already smooth and go to the engine as precise, unanimated.
        // Ctrl and the wheel zoom the page instead, as a pinch would, and so does a trackpad pinch.
        let (scroll, precise, zoom) = ctx.input(|i| {
            let mut acc = egui::Vec2::ZERO;
            let mut precise = true;
            let mut zoom = 1.0;
            for event in &i.events {
                if let egui::Event::Zoom(factor) = event {
                    zoom *= factor;
                }
                if let egui::Event::MouseWheel {
                    unit, delta, modifiers, ..
                } = event
                {
                    let scale = match unit {
                        egui::MouseWheelUnit::Line => 134.0,
                        // A wheel notch arrives as a whole-number Point delta; a trackpad
                        // sends fractional ones. Scale the former, pass the latter through.
                        egui::MouseWheelUnit::Point => {
                            if delta.x.fract() == 0.0 && delta.y.fract() == 0.0 {
                                134.0
                            } else {
                                1.0
                            }
                        }
                        egui::MouseWheelUnit::Page => 800.0,
                    };
                    if modifiers.ctrl || modifiers.command {
                        zoom *= (delta.y * scale * WHEEL_ZOOM).exp();
                        continue;
                    }
                    precise &= scale == 1.0;
                    acc += *delta * scale;
                }
            }
            (acc, precise, zoom)
        });
        // The settings editor scrolls itself; the engine page hidden under it must not move
        // or zoom along, nor keep a zoom to apply to the next page.
        let on_config = self
            .tabs
            .lock()
            .unwrap()
            .get_tab(active)
            .is_some_and(|tab| beacon_core::settings::is_editor_url(tab.url()));
        if !on_config {
            self.wheel_zoom *= zoom;
        }
        if scroll != egui::Vec2::ZERO && !on_config {
            // Screen points: a notch moves the page as far on screen at any scale, and the engine
            // maps it into the page.
            let (dx, dy) = (-scroll.x, -scroll.y);
            self.scroll_view(active, dx, dy);
            self.send_active(TabCommand::MouseScroll {
                delta_x: dx,
                delta_y: dy,
                precise,
            });
        }

        self.refresh_texture(active, &ctx, frame);

        // ── tab strip ─────────────────────────────────────────────────────
        if !COMPACT {
            egui::Panel::top("tabs")
                .frame(egui::Frame::default().fill(faint).inner_margin(egui::Margin {
                    left: 6,
                    right: 6,
                    top: 4,
                    bottom: 0,
                }))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let order = self.tabs.lock().unwrap().order();
                        // Share the strip between tabs, down to a floor -- past that they would
                        // be unreadable, and a scrolling strip is the lesser evil.
                        let count = order.len().max(1) as f32;
                        let room = ui.available_width() - 34.0;
                        let width = (room / count).clamp(90.0, 240.0);

                        let mut action = None;
                        for tab_id in order {
                            let Some(tab) = self.tabs.lock().unwrap().get_tab(tab_id) else {
                                continue;
                            };
                            let icon = self.favicons.get(&ctx, tab_id, tab.favicon());
                            let title = self.tab_title(tab_id, &tab);
                            let (response, closed) =
                                chrome::tab(ui, &title, icon.as_ref(), tab.is_loading(), Some(tab_id) == self.active(), width);
                            let response = response.on_hover_text(tab.url().as_str());
                            if closed {
                                action = Some(chrome::TabAction::Close(tab_id));
                            } else if response.clicked() {
                                action = Some(chrome::TabAction::Activate(tab_id));
                            }
                        }
                        if ui
                            .add(egui::Button::new(egui::RichText::new("+").size(16.0)).frame(false))
                            .on_hover_text("New tab")
                            .clicked()
                        {
                            if let Some(id) = self.open_tab("gosub://home") {
                                action = Some(chrome::TabAction::Activate(id));
                            }
                        }

                        match action {
                            Some(chrome::TabAction::Activate(tab_id)) => self.activate(tab_id),
                            Some(chrome::TabAction::Close(tab_id)) => self.close_tab(tab_id),
                            None => {}
                        }
                    });
                });
        }

        // ── toolbar ───────────────────────────────────────────────────────
        egui::Panel::top("toolbar")
            .frame(egui::Frame::default().inner_margin(egui::Margin::symmetric(8, 6)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let diving = self.diving();
                    let (can_back, can_forward, loading, url) = {
                        let tabs = self.tabs.lock().unwrap();
                        match tabs.get_tab(active) {
                            Some(tab) => (
                                tab.history().can_go_back(),
                                tab.history().can_go_forward(),
                                tab.is_loading(),
                                tab.url().clone(),
                            ),
                            None => return,
                        }
                    };

                    if chrome::tool_button(ui, "\u{23f4}", "Back", can_back || diving).clicked() && !self.leave_dive(active) {
                        self.dispatch(BeaconCommand::Back);
                    }
                    // Compact keeps back and reload; forward, home and the star give their
                    // room to the address bar.
                    if !COMPACT && chrome::tool_button(ui, "\u{23f5}", "Forward", can_forward).clicked() {
                        self.dispatch(BeaconCommand::Forward(None));
                    }
                    if loading && !diving {
                        if chrome::tool_button(ui, "\u{1f5d9}", "Stop", true).clicked() {
                            self.dispatch(BeaconCommand::Stop);
                        }
                    } else if chrome::tool_button(ui, "\u{21bb}", "Reload", !diving).clicked() {
                        // A reload leaves the error page, as in GTK. Core says so only once
                        // the page is there, and until then space would start the game.
                        {
                            let mut tabs = self.tabs.lock().unwrap();
                            if let Some(mut tab) = tabs.get_tab(active) {
                                tab.set_showing_error(false);
                                tabs.update_tab(active, &tab);
                            }
                        }
                        self.dispatch(BeaconCommand::Reload { ignore_cache: false });
                    }
                    if !COMPACT && chrome::tool_button(ui, "\u{1f3e0}", "Home", true).clicked() {
                        self.navigate_active("gosub://home");
                    }
                    ui.add_space(4.0);

                    // The address bar takes the room left after the trailing controls, so
                    // they stay put instead of drifting with the URL length.
                    let trailing = if COMPACT {
                        2.0 * (ui.spacing().interact_size.y + ui.spacing().item_spacing.x)
                    } else {
                        30.0
                    };
                    let response = ui.add_sized(
                        [ui.available_width() - trailing, ui.spacing().interact_size.y],
                        egui::TextEdit::singleline(&mut self.address_bar)
                            .hint_text("Enter address")
                            .vertical_align(egui::Align::Center),
                    );
                    self.address_bar_focused = response.has_focus();
                    // Select the whole address on focus, as browsers do, so typing replaces it.
                    if response.gained_focus() {
                        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
                            let end = egui::text::CCursor::new(self.address_bar.chars().count());
                            state
                                .cursor
                                .set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), end)));
                            state.store(ui.ctx(), response.id);
                        }
                    }
                    #[cfg(target_os = "android")]
                    crate::android::keyboard_for(&response);
                    response.context_menu(|ui| {
                        if ui.button("Copy").clicked() {
                            let selected = egui::TextEdit::load_state(ui.ctx(), response.id)
                                .and_then(|state| state.cursor.char_range())
                                .map(|range| {
                                    let [start, end] = range.sorted_cursors().map(|c| c.index.0);
                                    self.address_bar.chars().skip(start).take(end - start).collect::<String>()
                                })
                                .filter(|text| !text.is_empty());
                            ui.ctx().copy_text(selected.unwrap_or_else(|| self.address_bar.clone()));
                        }
                        if ui.button("Paste").clicked() {
                            response.request_focus();
                            self.request_paste(ui.ctx());
                        }
                    });
                    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        // Typed: words go to the search engine.
                        let target = match self.engine.as_ref() {
                            Some(engine) => engine.resolve_typed(&self.address_bar),
                            None => self.address_bar.clone(),
                        };
                        self.navigate_active(&target);
                    }

                    if COMPACT {
                        let count = self.tabs.lock().unwrap().tab_count();
                        if chrome::tab_count_button(ui, count).clicked() {
                            self.tab_list_open = !self.tab_list_open;
                            // The field being typed into is about to go; so does the keyboard,
                            // this frame rather than once egui notices the field is gone.
                            ui.memory_mut(|m| m.stop_text_input());
                        }
                        // Frameless like the other toolbar buttons.
                        let menu = egui::Button::new(egui::RichText::new("\u{2630}").size(18.0))
                            .frame(false)
                            .min_size(egui::Vec2::splat(ui.spacing().interact_size.y));
                        egui::containers::menu::MenuButton::from_button(menu).ui(ui, |ui| {
                            let bookmarked = self.bookmarks.iter().any(|(_, b)| b.as_str() == url.as_str());
                            if ui
                                .button(if bookmarked { "Remove Bookmark" } else { "Bookmark This Page" })
                                .clicked()
                            {
                                self.toggle_bookmark();
                                ui.close();
                            }
                            // In a tab of their own, as in GTK, so the page being read stays.
                            if ui.button("Settings").clicked() {
                                self.open_in_front("gosub://config");
                                ui.close();
                            }
                            if ui.button("Help").clicked() {
                                self.open_in_front("gosub://help");
                                ui.close();
                            }
                            if ui.button("About").clicked() {
                                self.about_open = true;
                                ui.close();
                            }
                            ui.separator();
                            ui.label(egui::RichText::new("Developer").small().weak());
                            let mut showing = self.activity.is_some();
                            if ui.checkbox(&mut showing, "Show activity").changed() {
                                self.toggle_activity();
                                ui.close();
                            }
                        });
                    } else {
                        let bookmarked = self.bookmarks.iter().any(|(_, b)| b.as_str() == url.as_str());
                        let star = if bookmarked { "\u{2605}" } else { "\u{2606}" };
                        if chrome::tool_button(ui, star, "Bookmark this page", true).clicked() {
                            self.toggle_bookmark();
                        }
                    }
                });
            });

        // ── bookmarks bar ─────────────────────────────────────────────────
        if !COMPACT && !self.bookmarks.is_empty() {
            egui::Panel::top("bookmarks")
                .frame(egui::Frame::default().inner_margin(egui::Margin {
                    left: 10,
                    right: 8,
                    top: 0,
                    bottom: 5,
                }))
                .show(ui, |ui| {
                    // Scrolls sideways once the bookmarks outgrow the window, which on a
                    // phone is after three or four of them.
                    let mut go = None;
                    egui::ScrollArea::horizontal()
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 10.0;
                                for (title, url) in &self.bookmarks {
                                    if ui
                                        .add(egui::Button::new(egui::RichText::new(title).size(BOOKMARK_TEXT)).frame(false))
                                        .on_hover_text(url)
                                        .clicked()
                                    {
                                        go = Some(url.clone());
                                    }
                                }
                            });
                        });
                    if let Some(url) = go {
                        self.navigate_active(&url);
                    }
                });
        }

        self.dns_question_bar(ui);

        #[cfg(target_os = "android")]
        self.downloads_bar(ui);

        // ── tab list, in place of the page (compact) ──────────────────────
        if self.tab_list_open {
            self.tab_list(ui, &ctx);
            return;
        }

        // ── page ──────────────────────────────────────────────────────────
        // No inner margin: the page is the panel. egui's default 8px frame narrowed the page
        // by 16px, which on a phone is a column of text.
        let page_frame = egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::ZERO);
        egui::CentralPanel::default().frame(page_frame).show(ui, |ui| {
            let size = ui.available_size();
            if size.x > 1.0 && size.y > 1.0 {
                let wanted = (size.x as u32, size.y as u32);
                let changed = self.views.get(&active).and_then(|v| v.viewport) != Some(wanted);
                if changed {
                    if let Some(view) = self.views.get_mut(&active) {
                        view.viewport = Some(wanted);
                    }
                    self.send_active_and_draw(TabCommand::SetViewport {
                        x: 0,
                        y: 0,
                        width: wanted.0,
                        height: wanted.1,
                    });
                }
            }
            // The engine draws a frame of composited tiles at the screen's own resolution, so it
            // is shown pixel for pixel however far the page is zoomed.
            let ppp = ctx.pixels_per_point();
            if self.views.get(&active).is_some_and(|v| v.display_scale != Some(ppp)) {
                if let Some(view) = self.views.get_mut(&active) {
                    view.display_scale = Some(ppp);
                }
                self.send_active_and_draw(TabCommand::SetDisplayScale { scale: ppp });
            }

            // Rasterize at the display's real resolution. Without this the page is drawn at 1x
            // and stretched onto a HiDPI surface, which reads as blurry text rather than as the
            // scaling bug it is. A page shown scaled down needs that many fewer pixels: a desktop
            // page at 980px on a phone rasterized at the phone's 3x would be seven times what the
            // screen shows. Checked every frame, so a new scale, a tab switch and a move to
            // another display all land; the engine re-rasterizes on the redraw this asks for.
            let scale = self.views.get(&active).map_or(1.0, TabView::scale);
            let raster_dpr = ((ctx.pixels_per_point().max(1.0) * scale).ceil() as u32).clamp(1, 4);
            let dpr = &gosub_render_pipeline::render::DEVICE_PIXEL_RATIO;
            if dpr.swap(raster_dpr, std::sync::atomic::Ordering::Relaxed) != raster_dpr {
                self.send_active(TabCommand::ResumeDrawing { fps: DRAW_FPS });
            }

            // A crashed tab's worker is gone, and its view with it, so no frame is coming: say
            // so, and offer to start it again. The only tab included, which cannot be closed.
            let crashed = self
                .tabs
                .lock()
                .unwrap()
                .get_tab(active)
                .and_then(|t| t.crashed().map(str::to_string));
            if let Some(error) = crashed {
                let mut reload = false;
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() / 3.0);
                    ui.heading("This tab crashed");
                    ui.label(egui::RichText::new(error).weak());
                    ui.add_space(8.0);
                    reload = ui.button("Reload Tab").clicked();
                });
                if reload {
                    self.revive(active);
                }
                return;
            }

            if let Some(dive) = self.views.get_mut(&active).and_then(|v| v.dive.as_mut()) {
                let rect = ui.available_rect_before_wrap();
                dive.show(ui, rect, !self.address_bar_focused);
                return;
            }

            // The engine's page at gosub://config is a read-only dump; the editor goes in its
            // place, as GTK's does. The engine still navigates there, so the address, history
            // and Back work as for any page.
            if let Some(view) = self.views.get_mut(&active) {
                if !on_config {
                    view.config = None;
                } else if let Some(engine) = &self.engine {
                    let config = view
                        .config
                        .get_or_insert_with(|| crate::config_page::ConfigView::new(engine.settings().clone()));
                    config.show(ui);
                    return;
                }
            }

            if let Some(notice) = &self.gpu_notice {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() / 3.0);
                    ui.heading("Pages cannot be shown on this device yet");
                    ui.label(notice);
                });
                return;
            }

            let texture = self.views.get(&active).and_then(|view| {
                view.cpu_texture
                    .as_ref()
                    .map(|t| t.id())
                    .or_else(|| view.gpu_texture.as_ref().map(|(_, id)| *id))
            });

            let Some(texture) = texture else {
                ui.centered_and_justified(|ui| {
                    ui.label(egui::RichText::new("Loading…").italics().color(egui::Color32::GRAY));
                });
                return;
            };

            let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());

            // A finger dragging the page scrolls it, as on any phone, and two fingers pinch it:
            // they scroll it by their midpoint and zoom it by their distance. From the raw touch
            // events rather than egui's drag, which drops in and out during a swipe and knows one
            // finger only. Mouse drags are left alone: there the wheel above scrolls. The
            // movement is already in points and tracks the fingers, so it goes through as precise.
            let mut drag = egui::Vec2::ZERO;
            let mut pinch: Option<(egui::Pos2, f32)> = None;
            let now = ctx.input(|i| i.time);
            ctx.input(|i| {
                for event in &i.events {
                    let egui::Event::Touch { id, phase, pos, .. } = *event else {
                        continue;
                    };
                    let finger = self.touches.iter().position(|(touch, _)| *touch == id);
                    match (phase, finger) {
                        (egui::TouchPhase::Start, None) if rect.contains(pos) && self.touches.len() < 2 => {
                            if self.touches.is_empty() {
                                // A finger on the page catches a fling, as on any phone.
                                self.pinched = false;
                                self.fling = None;
                                self.touch_trail.clear();
                                self.touch_trail.push_back((now, pos));
                            } else {
                                self.pinched = true;
                            }
                            self.touches.push((id, pos));
                        }
                        (egui::TouchPhase::Move, Some(n)) => {
                            let from = std::mem::replace(&mut self.touches[n].1, pos);
                            if let [_, _] = self.touches.as_slice() {
                                // Two fingers: the page follows their midpoint and zooms about
                                // it by how much further apart they moved.
                                let other = self.touches[1 - n].1;
                                drag += (pos - from) / 2.0;
                                let (before, after) = (from.distance(other), pos.distance(other));
                                if before > 1.0 && after > 1.0 {
                                    let factor = pinch.map_or(1.0, |(_, f)| f) * after / before;
                                    pinch = Some((pos.lerp(other, 0.5), factor));
                                }
                            } else {
                                drag += pos - from;
                                self.touch_trail.push_back((now, pos));
                            }
                        }
                        (egui::TouchPhase::End | egui::TouchPhase::Cancel, Some(n)) => {
                            self.touches.remove(n);
                            if self.touches.is_empty() && phase == egui::TouchPhase::End && !self.pinched {
                                self.fling = fling_velocity(&self.touch_trail, now).map(|v| (v, now));
                            }
                        }
                        _ => {}
                    }
                }
            });
            while self.touch_trail.front().is_some_and(|(t, _)| now - t > FLING_WINDOW) {
                self.touch_trail.pop_front();
            }

            // A released fling keeps the page going at the finger's speed, slowing down until
            // it stops. Each frame moves it as far as its velocity carried it since the last.
            if let (true, Some((velocity, last))) = (self.touches.is_empty(), self.fling) {
                let dt = (now - last) as f32;
                drag += velocity * dt;
                let velocity = velocity * FLING_DECAY.powf(dt * 1000.0);
                self.fling = (velocity.length() > FLING_STOP).then_some((velocity, now));
                ctx.request_repaint();
            }
            if drag != egui::Vec2::ZERO {
                // The page follows the finger on screen, at whatever scale it is shown: the
                // engine maps screen points into the page.
                let (dx, dy) = (-drag.x, -drag.y);
                self.scroll_view(active, dx, dy);
                self.send_active(TabCommand::MouseScroll {
                    delta_x: dx,
                    delta_y: dy,
                    precise: true,
                });
            }
            // After the scroll: the page has followed the fingers' midpoint, and now zooms about
            // where it is. The mouse zooms about the pointer, or the middle of the page.
            let wheel_zoom = std::mem::replace(&mut self.wheel_zoom, 1.0);
            if wheel_zoom != 1.0 {
                let focus = ctx.pointer_latest_pos().filter(|pos| rect.contains(*pos)).unwrap_or(rect.center());
                pinch = Some((focus, pinch.map_or(1.0, |(_, f)| f) * wheel_zoom));
            }
            if let Some((focus, factor)) = pinch {
                let focus = focus - rect.min;
                self.send_active(TabCommand::PinchZoom {
                    focus_x: focus.x,
                    focus_y: focus.y,
                    factor,
                });
            }

            ui.painter().image(
                texture,
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
            self.progress.paint(ui, rect);
            let active_tab = self.active();
            if let Some(strip) = self.activity.as_mut() {
                strip.paint(ui, rect, active_tab);
            }

            // ── status: only while a link is under the pointer ────────────
            // Drawn over the page's bottom-left corner, not as a panel: a panel coming and
            // going resizes the page, and each resize is a re-layout with the old frame
            // stretched to the new size until it lands. A swipe crossing links did that on
            // every link.
            // egui-winit turns a finger into pointer moves as well, in the same frame as the
            // touch, so a move without a touch is a mouse.
            ctx.input(|i| {
                if i.events.iter().any(|e| matches!(e, egui::Event::Touch { .. })) {
                    self.finger = true;
                } else if i.events.iter().any(|e| matches!(e, egui::Event::PointerMoved(_))) {
                    self.finger = false;
                }
            });
            if !self.status.is_empty() && !self.finger {
                let padding = egui::vec2(8.0, 3.0);
                let color = ui.visuals().weak_text_color();
                let mut job = egui::text::LayoutJob::simple_singleline(self.status.clone(), egui::FontId::proportional(STATUS_TEXT), color);
                job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 2.0 * padding.x);
                let galley = ui.painter().layout_job(job);
                let size = galley.size() + 2.0 * padding;
                let bubble = egui::Rect::from_min_size(egui::pos2(rect.min.x, rect.max.y - size.y), size);
                let radius = egui::CornerRadius {
                    ne: 4,
                    ..Default::default()
                };
                ui.painter().rect_filled(bubble, radius, faint);
                ui.painter().galley(bubble.min + padding, galley, color);
            }

            // Hover follows a mouse, and only when it actually moved: every move is a hit test,
            // and a hover change can restyle and re-layout the page. A finger has no hover, and
            // a swipe forwarded as moves re-laid the page out for every link it crossed. A tap
            // sends its own move below.
            let touching = !self.touches.is_empty() || ctx.input(|i| i.any_touches());
            let pointer = ctx.pointer_latest_pos().filter(|pos| rect.contains(*pos) && !touching);
            if let Some(pos) = pointer {
                if self.last_pointer != Some(pos) {
                    let rel = pos - rect.min;
                    self.send_active(TabCommand::MouseMove { x: rel.x, y: rel.y });
                }
                ui.ctx().set_cursor_icon(match self.cursor {
                    Cursor::Pointer => egui::CursorIcon::PointingHand,
                    Cursor::Text => egui::CursorIcon::Text,
                    Cursor::Resize => egui::CursorIcon::ResizeNwSe,
                    Cursor::Default => egui::CursorIcon::Default,
                });
            }
            self.last_pointer = pointer;

            // The fingers of a pinch lifting are no tap.
            let tapped = response.clicked() && !self.pinched;
            // Their release is this frame's click, so once they are all off the pinch is over
            // and a mouse click after it counts again.
            if self.touches.is_empty() {
                self.pinched = false;
            }
            if tapped {
                // The click's own position: a finger lifting takes the pointer away with it,
                // so by now the context may have none.
                if let Some(pos) = response.interact_pointer_pos() {
                    self.tap(pos - rect.min);
                }
            }

            // A long press or a right click on a text field opens its menu. Whether it is
            // on one is the engine's to say; the menu opens on the answer.
            if response.secondary_clicked() && !self.pinched {
                if let Some(pos) = response.interact_pointer_pos() {
                    let rel = pos - rect.min;
                    self.next_hit_token += 1;
                    self.menu_hit = Some((self.next_hit_token, pos, rel));
                    self.send_active(TabCommand::QueryHitTest {
                        x: rel.x,
                        y: rel.y,
                        token: gosub_engine::events::HitTestToken(self.next_hit_token),
                    });
                }
            }
            let menu_id = response.id.with("field-menu");
            if let Some((pos, rel)) = self.open_field_menu.take() {
                // The menu acts on the focused field, so the field pressed gets the focus, as
                // a tap would give it. The tap drops a selection, hence Copy all rather than
                // Select all and Copy.
                self.tap(rel);
                response.request_focus();
                self.field_menu = Some(pos);
                egui::Popup::open_id(&ctx, menu_id);
            }
            let (mut paste, mut copy_all) = (false, false);
            if let Some(pos) = self.field_menu {
                let shown = egui::Popup::menu(&response)
                    .id(menu_id)
                    .open_memory(None)
                    .at_position(pos)
                    .show(|ui| {
                        paste = ui.button("Paste").clicked();
                        copy_all = ui.button("Copy all").clicked();
                    });
                if shown.is_none() {
                    self.field_menu = None;
                }
            }
            if paste || copy_all {
                // The page keeps the keys: a paste arrives as next frame's input.
                response.request_focus();
            }
            if paste {
                self.request_paste(&ctx);
            }
            if copy_all {
                self.send_active(crate::page_keys::chord('a'));
                self.send_active(crate::page_keys::chord('c'));
            }

            // Keys go to the page once it was tapped or clicked, as in GTK, until something
            // in the chrome takes the focus. Tab, the arrows and Escape stay the page's
            // meanwhile; egui would move or drop its focus with them.
            if tapped {
                response.request_focus();
            }
            if response.has_focus() {
                ui.memory_mut(|m| {
                    m.set_focus_lock_filter(
                        response.id,
                        egui::EventFilter {
                            tab: true,
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: true,
                        },
                    )
                });
                for command in ctx.input(|i| crate::page_keys::commands(&i.events)) {
                    self.send_active(command);
                }
                #[cfg(target_os = "android")]
                if self.views.get(&active).is_some_and(|v| v.editable) {
                    crate::android::page_field(tapped);
                }
            }
        });
    }

    /// Clipboard text to paste, from a menu. egui-winit has no system clipboard on Android,
    /// so the text is put into the frame's input here, where egui's own paste would be.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        #[cfg(target_os = "android")]
        crate::android::paste(&mut raw_input.events, std::mem::take(&mut self.paste_requested));
        #[cfg(not(target_os = "android"))]
        let _ = raw_input;
    }
}

/// An empty strip `size` points deep, keeping what comes after it off a system bar.
#[cfg(target_os = "android")]
fn inset(ui: &mut egui::Ui, panel: egui::Panel, size: f32, fill: egui::Color32) {
    if size > 0.0 {
        panel
            .exact_size(size)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::default().fill(fill))
            .show(ui, |_| {});
    }
}

impl BeaconApp {
    /// A tap on the page at `rel`, in screen points from its corner.
    fn tap(&self, rel: egui::Vec2) {
        // The engine follows the link under the pointer, and for a tap this is the first it
        // hears of where the finger is. For a mouse it is a no-op.
        self.send_active(TabCommand::MouseMove { x: rel.x, y: rel.y });
        // Press and release together: a press without its release would leave the pointer
        // holding whatever it went down on.
        self.send_active(TabCommand::MouseDown {
            x: rel.x,
            y: rel.y,
            button: MouseButton::Left,
        });
        self.send_active(TabCommand::MouseUp {
            x: rel.x,
            y: rel.y,
            button: MouseButton::Left,
        });
    }

    /// Show or hide the activity strip. Showing it subscribes to the engine's telemetry,
    /// which is what makes the engine announce its stages; hiding drops the subscription.
    fn toggle_activity(&mut self) {
        self.activity = match self.activity.take() {
            Some(_) => None,
            None => Some(chrome::ActivityStrip::new()),
        };
    }

    /// The Back key (Android's Back button or gesture, a keyboard's Back key). It unwinds
    /// whatever the chrome has open before it touches the page: the address bar's focus,
    /// a menu, the About box, the tab list. Then it goes back in the tab's history, and with
    /// no history left Beacon goes to the background on Android.
    fn back_key(&mut self, ctx: &egui::Context, active: TabId) {
        // Any text field in the chrome: the address bar, or one on the settings page. The page
        // itself holds egui's focus too while it takes keys, and Back is not for that.
        if self.address_bar_focused || ctx.text_edit_focused() {
            ctx.memory_mut(|m| m.stop_text_input());
        } else if egui::Popup::is_any_open(ctx) {
            egui::Popup::close_all(ctx);
        } else if self.about_open {
            self.about_open = false;
        } else if self.tab_list_open {
            self.tab_list_open = false;
        } else if self.leave_dive(active) {
        } else if self
            .tabs
            .lock()
            .unwrap()
            .get_tab(active)
            .is_some_and(|tab| tab.history().can_go_back())
        {
            self.dispatch(BeaconCommand::Back);
        } else {
            #[cfg(target_os = "android")]
            crate::android::move_to_background();
        }
    }

    /// The tab list: every tab as a card to switch to or close, and a way to open a new one.
    /// Shown instead of the page while the tab button is toggled on.
    fn tab_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ui, |ui| {
            let order = self.tabs.lock().unwrap().order();
            let mut action = None;
            ui.horizontal(|ui| {
                let label = if order.len() == 1 {
                    "1 tab".to_owned()
                } else {
                    format!("{} tabs", order.len())
                };
                ui.heading(label);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Done").clicked() {
                        self.tab_list_open = false;
                    }
                    if ui.button("+ New tab").clicked() {
                        if let Some(id) = self.open_tab("gosub://home") {
                            action = Some(chrome::TabAction::Activate(id));
                        }
                    }
                });
            });
            ui.add_space(8.0);
            // Two columns of cards, each the top of its page as last drawn. The page textures
            // are already on the GPU and registered with egui, so a card costs no copy.
            let gap = 12.0;
            let width = ((ui.available_width() - gap) / 2.0).floor();
            egui::ScrollArea::vertical().show(ui, |ui| {
                for row in order.chunks(2) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &tab_id in row {
                            let Some(tab) = self.tabs.lock().unwrap().get_tab(tab_id) else {
                                continue;
                            };
                            let icon = self.favicons.get(ctx, tab_id, tab.favicon());
                            let title = self.tab_title(tab_id, &tab);
                            let thumbnail = self.views.get(&tab_id).and_then(|view| {
                                let texture = view
                                    .dive
                                    .as_ref()
                                    .and_then(|d| d.texture())
                                    .or_else(|| view.gpu_texture.as_ref().map(|(_, id)| *id))
                                    .or_else(|| view.cpu_texture.as_ref().map(|t| t.id()))?;
                                let (w, h) = view.viewport?;
                                Some(chrome::Thumbnail {
                                    texture,
                                    aspect: w as f32 / h.max(1) as f32,
                                })
                            });
                            let active = Some(tab_id) == self.active();
                            let (response, closed) = chrome::tab_card(ui, &title, icon.as_ref(), thumbnail, active, width);
                            if closed {
                                action = Some(chrome::TabAction::Close(tab_id));
                            } else if response.clicked() {
                                action = Some(chrome::TabAction::Activate(tab_id));
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            });
            match action {
                // Picking a tab (or opening one) is done with the list.
                Some(chrome::TabAction::Activate(tab_id)) => {
                    self.activate(tab_id);
                    self.tab_list_open = false;
                }
                Some(chrome::TabAction::Close(tab_id)) => self.close_tab(tab_id),
                None => {}
            }
        });
    }

    /// Move the frontend's own copy of a tab's scroll position by a delta in screen points. Only
    /// the CPU path composites at it; the engine owns the scroll position, and the zoom.
    fn scroll_view(&mut self, tab_id: TabId, dx: f32, dy: f32) {
        if let Some(view) = self.views.get_mut(&tab_id) {
            let scale = view.scale();
            let max_y = (view.page_height - view.page_viewport_height()).max(0.0);
            view.scroll_x = (view.scroll_x + dx / scale).max(0.0);
            view.scroll_y = (view.scroll_y + dy / scale).clamp(0.0, max_y);
        }
    }

    /// Name, version and the commits this build came from.
    fn show_about(&mut self, ctx: &egui::Context) {
        if !self.about_open {
            return;
        }
        let mut licences = false;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("about")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.heading(beacon_core::build_info::product());
            ui.label(format!("Version {}", beacon_core::build_info::VERSION));
            ui.label(format!("Beacon {}", beacon_core::build_info::COMMIT));
            ui.label(format!("Engine {}", beacon_core::build_info::ENGINE_COMMIT));
            ui.label("© 2024-2026 Gosub contributors · https://gosub.io");
            ui.horizontal(|ui| {
                licences = ui.button("Licences").clicked();
                close = ui.button("Close").clicked();
            });
        });
        if licences {
            self.navigate_active("gosub://licenses");
        }
        if licences || close || modal.should_close() {
            self.about_open = false;
        }
    }

    /// The question a failed load asks, over the page, and what the answer does: trusting
    /// a changed certificate or making an identity stores it and loads the page again.
    /// Dropped when its tab is no longer the active one.
    fn show_question(&mut self, ctx: &egui::Context) {
        let active = self.active();
        let Some(question) = self.question.as_mut() else { return };
        let (Question::Certificate { tab_id, .. } | Question::Identity { tab_id, .. }) = question;
        if active != Some(*tab_id) {
            self.question = None;
            return;
        }
        let server = |url: &url::Url| match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
            None => url.host_str().unwrap_or_default().to_string(),
        };
        #[derive(PartialEq)]
        enum Answer {
            None,
            Cancel,
            Trust,
            Forget,
            Rename,
            Make,
        }
        let mut answer = Answer::None;
        let modal = egui::Modal::new(egui::Id::new("load-question")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            match question {
                Question::Certificate { url, fingerprint, .. } => {
                    let server = server(url);
                    ui.heading(format!("The certificate of {server} changed"));
                    ui.label(format!(
                        "{server} showed another certificate than on your first visit. A server that \
                         renewed its certificate does this, and so does someone intercepting the \
                         connection. Trust it only if you expected the change, or can check the \
                         fingerprint with the server's owner."
                    ));
                    ui.label("The new certificate is SHA-256");
                    ui.monospace(beacon_core::devtools::format_fingerprint(fingerprint));
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            answer = Answer::Cancel;
                        }
                        if ui.button("Trust and Reload").clicked() {
                            answer = Answer::Trust;
                        }
                    });
                }
                Question::Identity {
                    url,
                    message,
                    refused: Some(status),
                    ..
                } => {
                    let refusal = if *status == 62 {
                        "says the identity you gave it is not valid"
                    } else {
                        "does not accept the identity you gave it"
                    };
                    ui.heading(format!("{} {refusal}", server(url)));
                    ui.label(format!("The server says: {message}"));
                    ui.label(
                        "You can keep the identity, forget it so this place no longer gets it, \
                         or make a new one in its place.",
                    );
                    ui.horizontal(|ui| {
                        if ui.button("Keep").clicked() {
                            answer = Answer::Cancel;
                        }
                        if ui.button("Forget").clicked() {
                            answer = Answer::Forget;
                        }
                        if ui.button("Make a New One").clicked() {
                            answer = Answer::Rename;
                        }
                    });
                }
                Question::Identity {
                    url,
                    message,
                    refused: None,
                    name,
                    ..
                } => {
                    let server = server(url);
                    ui.heading(format!("{server} asks who you are"));
                    ui.label(format!("The server says: {message}"));
                    ui.label(format!(
                        "Beacon can make a certificate for you to give it. It goes to {server}{} and \
                         the pages under it, and to no other server. The server can recognise you by \
                         it on every visit.",
                        url.path()
                    ));
                    ui.label("Name the server sees");
                    let field = ui.text_edit_singleline(name);
                    let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            answer = Answer::Cancel;
                        }
                        let named = !name.trim().is_empty();
                        if ui.add_enabled(named, egui::Button::new("Make Identity and Reload")).clicked() || (entered && named) {
                            answer = Answer::Make;
                        }
                    });
                }
            }
        });
        if modal.should_close() && answer == Answer::None {
            answer = Answer::Cancel;
        }
        let reload = match (answer, question) {
            (Answer::None, _) => return,
            (Answer::Rename, Question::Identity { refused, .. }) => {
                *refused = None;
                return;
            }
            (Answer::Trust, Question::Certificate { url, fingerprint, .. }) => {
                let trusted = self.engine.as_ref().is_some_and(|e| e.trust_certificate(url, fingerprint));
                if trusted {
                    self.toasts.push(format!("Trusted the new certificate of {}", server(url)));
                }
                trusted.then(|| url.clone())
            }
            (Answer::Forget, Question::Identity { url, .. }) => {
                if self.engine.as_ref().is_some_and(|e| e.forget_identity(url)) {
                    self.toasts.push(format!("Forgot the identity for {}", server(url)));
                }
                None
            }
            (Answer::Make, Question::Identity { url, name, .. }) => {
                let made = self.engine.as_ref().is_some_and(|e| e.make_identity(url, name.trim()));
                if !made {
                    self.toasts.push(format!("Could not make an identity for {}", server(url)));
                }
                made.then(|| url.clone())
            }
            _ => None,
        };
        self.question = None;
        if let Some(url) = reload {
            self.navigate_active(url.as_str());
        }
    }

    /// Ask the engine which DNS question is out, and keep that one.
    fn sync_dns_question(&mut self) {
        if let Some(engine) = &self.engine {
            let events = self.beacon.sync_dns_question(engine.dns_question());
            self.absorb(events);
        }
    }

    /// The question before a name goes to the system's DNS, as a strip above the page: it is
    /// about the whole window, and browsing goes on under it.
    fn dns_question_bar(&mut self, ui: &mut egui::Ui) {
        use beacon_core::dns_question::{words, Choice, ALLOW_ALL, ALLOW_NAME, CHECK_EVERY, CLOSE, DENY};

        self.dns_question_focused = false;
        if self.beacon.dns_question().is_none() {
            return;
        }
        self.sync_dns_question();
        let Some(words) = self.beacon.dns_question().map(words) else {
            return;
        };
        ui.ctx().request_repaint_after(CHECK_EVERY);

        let visuals = ui.visuals();
        let fill = if words.warning {
            visuals.warn_fg_color.gamma_multiply(0.18)
        } else {
            visuals.faint_bg_color
        };
        let mut choice = None;
        let mut focused = false;
        egui::Panel::top("dns-question")
            .frame(egui::Frame::default().fill(fill).inner_margin(egui::Margin::symmetric(12, 8)))
            .show(ui, |ui| {
                let mut button = |ui: &mut egui::Ui, button: egui::Button, of: Choice| {
                    let response = ui.add(button);
                    if response.clicked() {
                        choice = Some(of);
                        // A click focuses the button, and a space meant for the page would then
                        // answer the next question with it.
                        response.surrender_focus();
                    }
                    focused |= response.has_focus();
                    response
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    button(ui, egui::Button::new("\u{00D7}").frame(false), Choice::Close).on_hover_text(CLOSE);
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        let mut heading = egui::RichText::new(&words.heading).strong();
                        if words.warning {
                            heading = heading.color(ui.visuals().warn_fg_color);
                        }
                        ui.add(egui::Label::new(heading).wrap());
                        ui.add(egui::Label::new(&words.text).wrap());
                        ui.horizontal_wrapped(|ui| {
                            button(ui, egui::Button::new(DENY), Choice::Deny);
                            button(ui, egui::Button::new(ALLOW_NAME), Choice::AllowName);
                            button(ui, egui::Button::new(ALLOW_ALL), Choice::AllowAll);
                        });
                    });
                });
            });
        self.dns_question_focused = focused;
        let Some((token, answer)) = choice.and_then(|choice| self.beacon.answer_dns_question(choice)) else {
            return;
        };
        if let Some(engine) = &self.engine {
            engine.answer_dns_question(self.rt, token, answer);
        }
    }

    /// Navigate the active tab, running the address through the same parser the GTK
    /// frontend uses so `example.com` and `/etc/hosts` behave the same in both.
    fn navigate_active(&mut self, address: &str) {
        self.fling = None;
        let Ok((_mode, url)) = beacon_core::address_parser::GosubAddressParser::parse_address(address) else {
            self.toasts.push(format!("cannot parse address: {address}"));
            return;
        };
        let Some(active) = self.active() else { return };
        if beacon_core::dive::is_dive(&url) {
            self.start_dive(active);
            return;
        }
        // Going somewhere from the game goes from the page under it.
        if let Some(view) = self.views.get_mut(&active) {
            view.dive = None;
        }
        {
            let mut tabs = self.tabs.lock().unwrap();
            if let Some(mut tab) = tabs.get_tab(active) {
                tab.set_url(url.clone());
                tab.set_loading(true);
                // Typing an address leaves the error page, as in GTK. Core cannot tell when the
                // navigation starts, as the url is already the new one, and until the page is
                // there space would start the game.
                tab.set_showing_error(false);
                tabs.update_tab(active, &tab);
            }
        }
        self.address_bar = url.to_string();
        self.send_active_and_draw(TabCommand::Navigate { url: url.to_string() });
    }

    /// Open `url` in a new tab and switch to it.
    fn open_in_front(&mut self, url: &str) {
        if let Some(tab_id) = self.open_tab(url) {
            self.activate(tab_id);
        }
    }

    /// Bookmark the active tab's page, or drop its bookmark if it has one.
    fn toggle_bookmark(&mut self) {
        let Some(tab) = self.active().and_then(|id| self.tabs.lock().unwrap().get_tab(id)) else {
            return;
        };
        let Some(engine) = &self.engine else { return };
        let places = engine.places();
        let url = tab.url().to_string();
        if self.bookmarks.iter().any(|(_, b)| *b == url) {
            places.remove_bookmark(&url);
        } else {
            places.add_bookmark(&url, if tab.title().is_empty() { &url } else { tab.title() });
        }
        self.bookmarks = places.bookmarks().into_iter().map(|b| (b.title, b.url)).collect();
    }

    /// Give a crashed tab a new engine worker and load its page again. The tab keeps its
    /// place, its address and its history, as in GTK.
    fn revive(&mut self, tab_id: TabId) {
        let Some((url, crashed)) = self
            .tabs
            .lock()
            .unwrap()
            .get_tab(tab_id)
            .map(|t| (t.url().to_string(), t.tab_handle()))
        else {
            return;
        };
        let Some(engine) = self.engine.as_mut() else { return };
        // The crashed engine tab still holds a zone slot.
        if let Some(crashed) = crashed {
            self.beacon.unbind_engine_tab(crashed.tab_id);
            engine.close_tab(self.rt, crashed.tab_id);
        }
        let handle = match engine.create_tab(self.rt, Some(&url), Some((1024, 768))) {
            Ok(handle) => handle,
            Err(e) => {
                self.toasts.push(format!("could not restart the tab: {e}"));
                return;
            }
        };
        self.beacon.bind_engine_tab(handle.tab_id, tab_id);
        {
            let mut tabs = self.tabs.lock().unwrap();
            if let Some(mut tab) = tabs.get_tab(tab_id) {
                tab.set_tab_handle(handle.clone());
                tab.set_crashed(None);
                tab.set_loading(true);
                tabs.update_tab(tab_id, &tab);
            }
        }
        // A sender made since the crash still forwards to the dead worker.
        self.senders.borrow_mut().remove(&tab_id);
        self.views.insert(tab_id, TabView::default());
        let draw = self.draw_command();
        self.rt.spawn(async move {
            let _ = handle.send(TabCommand::Navigate { url }).await;
            if let Some(draw) = draw {
                let _ = handle.send(draw).await;
            }
        });
    }

    /// Save which tabs are open whenever that changed. Android ends the app without
    /// asking, so this cannot wait for the way out; GTK saves after every tab change too.
    fn save_session(&mut self) {
        let active = self.active();
        let session: Vec<beacon_core::session::SessionTab> = {
            let tabs = self.tabs.lock().unwrap();
            tabs.order()
                .iter()
                .filter_map(|id| {
                    let tab = tabs.get_tab(*id)?;
                    // A tab playing the game comes back to it, not to the page under it.
                    let url = if self.is_diving(*id) {
                        beacon_core::dive::URL.to_string()
                    } else {
                        tab.url().to_string()
                    };
                    let history = if self.is_diving(*id) {
                        None
                    } else {
                        tab.tab_handle()
                            .and_then(|h| beacon_core::session::tab_history(&url, h.history(), tab.saved_history()))
                    };
                    Some(beacon_core::session::SessionTab {
                        url,
                        pinned: tab.is_pinned(),
                        active: Some(*id) == active,
                        history,
                    })
                })
                .collect()
        };
        let fingerprint = beacon_core::session::fingerprint(&session);
        if !session.is_empty() && fingerprint != self.session {
            beacon_core::session::save(&session);
            self.session = fingerprint;
        }
    }
}

/// What to show in place of pages on a GPU that cannot draw them, by the adapter's name.
/// Vello loses the Vulkan device on Arm Mali GPUs on the first page (GOS-162, KI-001).
fn gpu_notice(adapter: &str) -> Option<String> {
    adapter.contains("Mali").then(|| {
        format!(
            "Beacon's renderer does not work on this GPU ({adapter}) yet: the page stays blank. \
             A fix is on its way in the renderer. Settings and the game work."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_name_cannot_leave_its_folder() {
        assert_eq!(download_name("report.pdf"), "report.pdf");
        assert_eq!(download_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(download_name("a\\b"), "a_b");
        assert_eq!(download_name(".hidden"), "hidden");
        assert_eq!(download_name("  "), "download");
    }

    #[test]
    fn a_taken_name_gets_a_number_before_its_extension() {
        let dir = std::env::temp_dir().join(format!("beacon-free-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_path(&dir, "a.pdf", &[]), dir.join("a.pdf"));
        std::fs::write(dir.join("a.pdf"), b"").unwrap();
        assert_eq!(free_path(&dir, "a.pdf", &[]), dir.join("a (2).pdf"));
        std::fs::write(dir.join("a (2).pdf"), b"").unwrap();
        assert_eq!(free_path(&dir, "a.pdf", &[]), dir.join("a (3).pdf"));
        std::fs::write(dir.join("notes"), b"").unwrap();
        assert_eq!(free_path(&dir, "notes", &[]), dir.join("notes (2)"));
        // A name handed to a download that has not created its file yet is taken as well.
        assert_eq!(free_path(&dir, "b.zip", &[dir.join("b.zip")]), dir.join("b (2).zip"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_toolbar_glyphs_are_in_egui_s_own_fonts() {
        // The app brings no fonts of its own, so what egui bundles is what a phone shows: a
        // glyph missing there is a box on every device. Back, forward, stop, reload, the menu.
        let mut fonts = egui::epaint::text::Fonts::new(Default::default(), egui::FontDefinitions::default());
        let font = egui::FontId::proportional(14.0);
        for glyph in ['\u{23f4}', '\u{23f5}', '\u{1f5d9}', '\u{21bb}', '\u{2630}'] {
            assert!(fonts.has_glyph(&font, glyph), "U+{:04X} is missing", glyph as u32);
        }
    }

    #[test]
    fn only_a_mali_gpu_gets_the_notice() {
        assert!(gpu_notice("Mali-G71").is_some_and(|n| n.contains("Mali-G71")));
        assert!(gpu_notice("Adreno (TM) 740").is_none());
        assert!(gpu_notice("AMD Radeon RX 7600 (RADV NAVI33)").is_none());
    }
}
