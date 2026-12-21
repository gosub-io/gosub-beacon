use gtk4::glib;
use gtk4::glib::{clone, spawn_future_local};

mod config_page;
mod dive_page;
mod imp;
mod message;
mod page_context_menu;
mod rows;
mod tab_context_menu;
mod throbber;

use crate::application::Application;
use crate::runtime;
use crate::window::message::Message;
use gtk4::gio;
use gtk4::gio::SimpleAction;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;

// This wrapper must be in a different module than the implementation, because both will define a
// `struct BrowserWindow` and they would clash. In this case, the browser window is a subclass of
// its implementation.
glib::wrapper! {
    pub struct BrowserWindow(ObjectSubclass<imp::BrowserWindow>)
        @extends gtk4::ApplicationWindow, gtk4::Window, gtk4::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::Native, gtk4::Root, gtk4::ShortcutManager;
}

impl BrowserWindow {
    pub fn new(app: &Application, private: bool) -> Self {
        let window: Self = glib::Object::builder().property("application", app).build();
        window.imp().private.set(private);
        if private {
            window.add_css_class("private-window");
            window.set_title(Some(&format!("{} (Private)", beacon_core::build_info::product())));
        } else {
            window.set_title(Some(beacon_core::build_info::product()));
        }

        window.set_resizable(true);
        window.set_decorated(true);
        window.set_default_size(1024, 768);

        let builder = gtk4::Builder::from_resource("/io/gosub/beacon/ui/main_menu.ui");
        let menubar = builder.object::<gio::MenuModel>("app-menu").expect("Could not find app-menu");

        // The menubar lives inside the headerbar (left of the tab strip) instead
        // of occupying its own row.
        window.set_show_menubar(false);
        let menu_bar = gtk4::PopoverMenuBar::from_model(Some(&menubar));
        menu_bar.add_css_class("header-menubar");
        window.imp().headerbar.pack_start(&menu_bar);

        Self::connect_actions(app);
        Self::connect_accelerators(app, &window);

        // Start the engine and wire its redraw/event notifications before opening any tabs.
        window.imp().init_engine();

        // Spawn handler
        let window_clone = window.clone();
        spawn_future_local(async move {
            loop {
                match window_clone.imp().get_receiver().recv().await {
                    Ok(message) => {
                        window_clone.imp().handle_message(message).await;
                    }
                    Err(e) => {
                        log::error!("Error receiving message: {:?}", e);
                        return;
                    }
                }
            }
        });

        // Open the startup tabs only once the window is mapped, i.e. it has a real
        // allocated size. Creating tabs before then makes GTK measure the tab-label
        // icons against a zero-sized parent, producing `width 0, height -9`
        // allocation warnings.
        let opened = std::rc::Rc::new(std::cell::Cell::new(false));
        window.connect_map(move |window| {
            if opened.replace(true) {
                return;
            }

            // The window is MAPPED here, but not yet ALLOCATED: GLib dispatches
            // G_PRIORITY_DEFAULT (0) sources ahead of the frame clock's layout phase
            // (GDK_PRIORITY_REDRAW = 120), so `content_stack` still measures 0x0. Opening the
            // tabs now gives every one of them the engine's fallback viewport instead of the
            // real one, and each then has to reflow the first time it is shown - visible as the
            // layout jumping sideways. Wait for a real allocation (idle runs at
            // G_PRIORITY_DEFAULT_IDLE = 200, i.e. after layout) so they are born correct.
            let wait_window = window.clone();
            // Bounded: never spin forever if an allocation never arrives (window mapped then
            // immediately hidden). Falling through just restores the previous behaviour.
            let tries = std::cell::Cell::new(0u32);
            glib::idle_add_local(move || {
                let unallocated = wait_window.imp().content_stack.width() <= 0 || wait_window.imp().content_stack.height() <= 0;
                if unallocated && tries.get() < 100 {
                    tries.set(tries.get() + 1);
                    return glib::ControlFlow::Continue;
                }
                let window_clone = wait_window.clone();
                let private = window_clone.imp().private.get();
                spawn_future_local(async move {
                    // URLs on the command line become the first window's startup tabs; a
                    // window of the previous session reopens its tabs. Any other, private
                    // or opened later, starts on the URLs handed to it, or the home page if
                    // there are none.
                    let mut initial_urls: Vec<String> = beacon_core::cli::Cli::global().urls.clone();
                    let session = window_clone.imp().restore.borrow().clone().unwrap_or_default();
                    if !session.is_empty() {
                        initial_urls = Vec::new();
                    } else if private || !window_clone.imp().first_window.get() {
                        // One opened for another launch's URLs starts on those alone.
                        let handed = window_clone.imp().startup_urls.borrow().as_ref().is_some_and(|u| !u.is_empty());
                        initial_urls = if handed { Vec::new() } else { vec!["gosub://home".to_string()] };
                    } else if initial_urls.is_empty() {
                        initial_urls = vec!["gosub://home".to_string()];
                    }

                    for tab in session.iter().cloned() {
                        window_clone.imp().get_sender().send(Message::OpenSessionTab(tab)).await.unwrap();
                    }
                    for url in initial_urls.iter() {
                        window_clone
                            .imp()
                            .get_sender()
                            .send(Message::OpenTab(url.to_string(), None))
                            .await
                            .unwrap();
                    }

                    // What another launch handed over meanwhile, after the startup tabs.
                    // From here on `open_urls` opens them directly.
                    for url in window_clone.imp().startup_urls.take().unwrap_or_default() {
                        window_clone.imp().get_sender().send(Message::OpenTab(url, None)).await.unwrap();
                    }

                    // Refresh tabs on startup
                    window_clone.imp().get_sender().send(Message::RefreshTabs()).await.unwrap();

                    // Re-apply the restored session's pin flags and active tab.
                    if !session.is_empty() {
                        let pinned = (0..session.len()).filter(|i| session[*i].pinned).collect();
                        let active = session.iter().position(|t| t.active);
                        window_clone
                            .imp()
                            .get_sender()
                            .send(Message::RestoreSession { pinned, active })
                            .await
                            .unwrap();
                    }
                });
                glib::ControlFlow::Break
            });
        });

        // Chrome (header bar, tab strip, nav toolbar, bookmarks bar) is hidden in fullscreen.
        // Driven off the window's own state rather than the action, so it cannot drift.
        window.connect_fullscreened_notify(|window| {
            let show_chrome = !window.is_fullscreen();
            let imp = window.imp();
            imp.headerbar.set_visible(show_chrome);
            imp.tab_row.set_visible(show_chrome);
            imp.nav_toolbar.set_visible(show_chrome);
            imp.bookmarks_bar.set_visible(show_chrome);
        });

        window
    }

    /// Open `urls` as tabs in this window, as a second launch asks the running Beacon to.
    pub fn open_urls(&self, urls: Vec<String>) {
        // Until the startup tabs are open the content area may still be 0x0, and tabs made
        // now would get the fallback viewport; these wait for the startup path instead.
        if let Some(waiting) = self.imp().startup_urls.borrow_mut().as_mut() {
            waiting.extend(urls);
            return;
        }
        let sender = self.imp().get_sender();
        spawn_future_local(async move {
            for url in urls {
                if sender.send(Message::OpenTab(url, None)).await.is_err() {
                    return;
                }
            }
            let _ = sender.send(Message::RefreshTabs()).await;
        });
    }

    fn connect_accelerators(app: &Application, _window: &Self) {
        // Every binding, its title and its group live in one table, which the shortcuts
        // window is built from as well: see `crate::shortcuts`.
        crate::shortcuts::register(app, crate::shortcuts::Scope::Window);
    }

    /// The window app actions should act on: the focused one (multi-window safe).
    fn action_target(app: &Application) -> Option<Self> {
        app.active_window().and_then(|w| w.downcast::<Self>().ok())
    }

    pub(crate) fn connect_actions(app: &Application) {
        // Registered on every window construction; re-registration overwrites the
        // previous action, which is harmless since they all resolve the active window
        // at activation time.
        let logwindow_action = SimpleAction::new("toggle-log", None);
        logwindow_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().toggle_devtools();
            }
        });
        app.add_action(&logwindow_action);

        // Create new tab
        let new_tab_action = SimpleAction::new("open-new-tab", None);
        new_tab_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let sender = window.imp().sender.clone();
                runtime().spawn(clone!(
                    #[strong]
                    sender,
                    async move {
                        sender.send(Message::OpenTabForeground("gosub://home".into(), None)).await.unwrap();
                    }
                ));
            }
        });
        app.add_action(&new_tab_action);

        // Close the active tab (Ctrl+W).
        let close_tab_action = SimpleAction::new("close-tab", None);
        close_tab_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().close_active_tab();
            }
        });
        app.add_action(&close_tab_action);

        // Panes: split the content area, tmux style.
        type PaneAction = (&'static str, fn(&imp::BrowserWindow));
        let pane_actions: [PaneAction; 6] = [
            ("split-pane-right", |w| w.split_pane(beacon_core::pane::Split::Horizontal)),
            ("split-pane-down", |w| w.split_pane(beacon_core::pane::Split::Vertical)),
            ("close-pane", |w| w.close_pane()),
            ("zoom-pane", |w| w.toggle_pane_zoom()),
            ("focus-pane-next", |w| w.focus_pane(1)),
            ("focus-pane-prev", |w| w.focus_pane(-1)),
        ];
        for (name, run) in pane_actions {
            let action = SimpleAction::new(name, None);
            action.connect_activate({
                let app = app.clone();
                move |_, _| {
                    let Some(window) = BrowserWindow::action_target(&app) else { return };
                    run(window.imp());
                }
            });
            app.add_action(&action);
        }

        // Reopen the most recently closed tab (Ctrl+Shift+T).
        let reopen_action = SimpleAction::new("reopen-closed-tab", None);
        reopen_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().reopen_closed_tab();
            }
        });
        app.add_action(&reopen_action);

        // New private window.
        let private_action = SimpleAction::new("new-private-window", None);
        private_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                BrowserWindow::new(&app, true).present();
            }
        });
        app.add_action(&private_action);

        // Fullscreen (F11). Only flips the window state; the chrome hides itself off the
        // resulting `fullscreened` notify, so a change made by the window manager instead of
        // this action (titlebar double-click, compositor keybinding) stays in sync.
        let fullscreen_action = SimpleAction::new("toggle-fullscreen", None);
        fullscreen_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.set_fullscreened(!window.is_fullscreen());
            }
        });
        app.add_action(&fullscreen_action);

        // Focus the address bar and select what is there, so typing replaces the URL.
        let focus_url_action = SimpleAction::new("focus-address-bar", None);
        focus_url_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let imp = window.imp();
                imp.searchbar.grab_focus();
                imp.searchbar.select_region(0, -1);
            }
        });
        app.add_action(&focus_url_action);

        // Reload (F5 / Ctrl+R). Reuses the toolbar button's helper, which doubles as stop
        // while a page is still loading.
        // Reload past the cache, as Ctrl+Shift+R does everywhere else.
        let hard_reload_action = SimpleAction::new("reload-ignoring-cache", None);
        hard_reload_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let imp = window.imp();
                if let Some(tab_id) = imp.active_tab_id() {
                    imp.reload_ignoring_cache(tab_id);
                }
            }
        });
        app.add_action(&hard_reload_action);

        // The bookmarks bar is the user's to hide. Stateful so the menu can carry a tick,
        // and seeded from the window the menu is about rather than from a global default.
        let bookmarks_bar_action = SimpleAction::new_stateful("toggle-bookmarks-bar", None, &true.to_variant());
        bookmarks_bar_action.connect_activate({
            let app = app.clone();
            move |action, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                action.set_state(&window.imp().toggle_bookmarks_bar().to_variant());
            }
        });
        app.add_action(&bookmarks_bar_action);

        let activity_action = SimpleAction::new_stateful("toggle-activity", None, &false.to_variant());
        activity_action.connect_activate({
            let app = app.clone();
            move |action, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                action.set_state(&window.imp().toggle_activity().to_variant());
            }
        });
        app.add_action(&activity_action);

        // One parameterised action for the developer-pane tabs, so the menu can name
        // them the way the Mac's View menu does.
        let devtools_page_action = SimpleAction::new("devtools-page", Some(&String::static_variant_type()));
        devtools_page_action.connect_activate({
            let app = app.clone();
            move |_, parameter| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let Some(page) = parameter.and_then(|p| p.get::<String>()) else {
                    return;
                };
                window.imp().show_devtools_page(&page);
            }
        });
        app.add_action(&devtools_page_action);

        let reset_timings_action = SimpleAction::new("reset-timings", None);
        reset_timings_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().reset_timings();
            }
        });
        app.add_action(&reset_timings_action);

        let export_har_action = SimpleAction::new("export-har", None);
        export_har_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().export_har();
            }
        });
        app.add_action(&export_har_action);

        let reload_action = SimpleAction::new("reload", None);
        reload_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let imp = window.imp();
                if let Some(tab_id) = imp.active_tab_id() {
                    imp.reload_or_stop(tab_id);
                }
            }
        });
        app.add_action(&reload_action);

        let back_action = SimpleAction::new("navigate-back", None);
        back_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().navigate_back();
            }
        });
        app.add_action(&back_action);

        // Forward is anchored to the toolbar button: with several forward branches the
        // helper pops a menu asking which to follow, and it needs somewhere to appear.
        let forward_action = SimpleAction::new("navigate-forward", None);
        forward_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let imp = window.imp();
                let anchor = imp.btn_next.clone();
                imp.navigate_forward(&anchor);
            }
        });
        app.add_action(&forward_action);

        // Ctrl+D: same toggle as the toolbar star, so both add/remove identically. Internal
        // pages are not bookmarkable and the helper simply returns for them.
        let bookmark_action = SimpleAction::new("bookmark-page", None);
        bookmark_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().toggle_bookmark();
            }
        });
        app.add_action(&bookmark_action);

        let new_window_action = SimpleAction::new("new-window", None);
        new_window_action.connect_activate({
            let app = app.clone();
            move |_, _| {
                BrowserWindow::new(&app, false).present();
            }
        });
        app.add_action(&new_window_action);

        for (name, direction) in [("cycle-tab-next", 1), ("cycle-tab-prev", -1)] {
            let action = SimpleAction::new(name, None);
            action.connect_activate({
                let app = app.clone();
                move |_, _| {
                    let Some(window) = BrowserWindow::action_target(&app) else { return };
                    window.imp().cycle_tab(direction);
                }
            });
            app.add_action(&action);
        }

        // One parameterised action rather than nine. Parameter is i32, not u32: the accel is spelled `app.select-tab(3)`, and GVariant
        // parses a bare integer literal as int32. Declaring u32 here makes the detailed
        // action name fail to match and the accel silently never fires.
        let select_tab = SimpleAction::new("select-tab", Some(&i32::static_variant_type()));
        select_tab.connect_activate({
            let app = app.clone();
            move |_, param| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let Some(n) = param.and_then(|p| p.get::<i32>()) else { return };
                window.imp().select_tab_by_position(n.max(0) as usize);
            }
        });
        app.add_action(&select_tab);

        // Page zoom on the active tab.
        for (name, direction) in [("zoom-in", 1), ("zoom-out", -1)] {
            let action = SimpleAction::new(name, None);
            action.connect_activate({
                let app = app.clone();
                move |_, _| {
                    let Some(window) = BrowserWindow::action_target(&app) else { return };
                    let imp = window.imp();
                    if let Some(tab_id) = imp.active_tab_id() {
                        imp.zoom_step(tab_id, direction);
                    }
                }
            });
            app.add_action(&action);
        }
        let zoom_reset = SimpleAction::new("zoom-reset", None);
        zoom_reset.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let imp = window.imp();
                if let Some(tab_id) = imp.active_tab_id() {
                    imp.set_zoom(tab_id, 1.0);
                }
            }
        });
        app.add_action(&zoom_reset);

        let view_source = SimpleAction::new("view-source", None);
        view_source.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().view_source();
            }
        });
        app.add_action(&view_source);

        let downloads = SimpleAction::new("downloads", None);
        downloads.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                window.imp().btn_downloads.popup();
            }
        });
        app.add_action(&downloads);

        // Internal pages open in a tab of their own, as every browser's Settings does.
        for (name, url, title) in [
            ("settings", "gosub://config", "Settings"),
            ("bookmarks", "gosub://bookmarks", "Bookmarks"),
            ("show-help", "gosub://help", "Help"),
        ] {
            let action = SimpleAction::new(name, None);
            action.connect_activate({
                let app = app.clone();
                move |_, _| {
                    let Some(window) = BrowserWindow::action_target(&app) else { return };
                    let _ = window
                        .imp()
                        .get_sender()
                        .send_blocking(Message::OpenTabForeground(url.into(), Some(title.into())));
                }
            });
            app.add_action(&action);
        }

        // gosub://history lists the history of the tab it is loaded in, so it goes there.
        let history = SimpleAction::new("history", None);
        history.connect_activate({
            let app = app.clone();
            move |_, _| {
                let Some(window) = BrowserWindow::action_target(&app) else { return };
                let imp = window.imp();
                if let Some(tab_id) = imp.active_tab_id() {
                    let _ = imp.get_sender().send_blocking(Message::LoadUrl(tab_id, "gosub://history".into()));
                }
            }
        });
        app.add_action(&history);

        // Tab switching (chip clicks) is handled by `imp::BrowserWindow::activate_tab`,
        // which also syncs the address bar and nav buttons.
    }
}
