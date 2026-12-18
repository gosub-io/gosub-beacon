//! Panes: the content area split into several views, each showing a tab (see
//! `beacon_core::pane`).
//!
//! With one pane the window is what it always was: every tab's page sits in `content_stack`
//! and the stack shows the active one. Once split, the stack is hidden and parks the pages no
//! pane shows; each pane is a slot (a `Box`) in a tree of `GtkPaned`s, and the page of the tab
//! it shows is moved into it. Moving a page re-realizes its GLArea, which the render area
//! handles (its Skia context is made on realize and dropped on unrealize).

use super::{BrowserWindow, WidgetExtTabId};
use crate::runtime;
use beacon_core::pane::{PaneId, PaneNode, Split};
use beacon_core::tab::TabId;
use gosub_engine::events::TabCommand as EngineTabCommand;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{glib, Widget};

impl BrowserWindow {
    /// Put the pane host beside `content_stack`, hidden until the first split.
    pub(super) fn setup_panes(&self) {
        let Some(overlay) = self.content_stack.parent().and_downcast::<gtk4::Overlay>() else {
            log::error!("content_stack is not in an overlay; panes are off");
            return;
        };
        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        content.set_hexpand(true);
        content.set_vexpand(true);
        overlay.set_child(Some(&content));
        content.append(&*self.content_stack);
        self.pane_host.set_hexpand(true);
        self.pane_host.set_vexpand(true);
        self.pane_host.set_visible(false);
        content.append(&self.pane_host);
    }

    pub(super) fn panes_split(&self) -> bool {
        self.panes.borrow().is_split()
    }

    /// Split the focused pane; a new tab opens in the new half, which takes focus. Its tab is
    /// made first and goes into the pane with the split: a tab that came later would land in
    /// whatever pane had the focus by then, and leave the new one empty.
    pub(crate) fn split_pane(&self, split: Split) {
        let active = self.active_tab_id();
        let Some(tab) = self.open_tab(None, "gosub://home", None) else {
            return;
        };
        self.change_panes(|panes| {
            if !panes.is_split() {
                // The one pane shows the active tab; the model only learns that now.
                if let Some(active) = active {
                    let focused = panes.focused();
                    panes.show(focused, active);
                }
            }
            let focused = panes.focused();
            panes.split_to_show(focused, split, tab);
        });
        self.activate_tab(tab);
    }

    /// Close the focused pane. Its tab stays open, parked, like a tab in the background.
    pub(crate) fn close_pane(&self) {
        self.change_panes(|panes| {
            let focused = panes.focused();
            panes.close(focused);
        });
        let next = {
            let panes = self.panes.borrow();
            panes.tab_in(panes.focused())
        };
        if let Some(next) = next {
            self.activate_tab(next);
        }
    }

    /// Move focus to the next (`+1`) or previous (`-1`) pane.
    pub(crate) fn focus_pane(&self, step: i32) {
        let pane = self.panes.borrow().neighbour(step);
        self.focus_pane_id(pane);
    }

    fn focus_pane_id(&self, pane: PaneId) {
        if self.panes.borrow().focused() == pane {
            return;
        }
        // Moving the focus undoes a zoom, which brings the other panes back.
        self.change_panes(|panes| panes.focus(pane));
        let tab = self.panes.borrow().tab_in(pane);
        match tab {
            Some(tab) => self.activate_tab(tab),
            None => self.mark_focused_slot(),
        }
    }

    /// The page of `tab_id` when a pane holds it rather than `content_stack`.
    pub(super) fn pane_page_for_tab(&self, tab_id: TabId) -> Option<Widget> {
        self.pane_slots
            .borrow()
            .values()
            .filter_map(|slot| slot.first_child())
            .find(|page| page.get_tab_id() == Some(tab_id))
    }

    /// An activation while split: a tab already on screen takes the focus to its pane, any
    /// other is shown in the focused pane. Tabs that leave the screen stop drawing and those
    /// that come on start.
    pub(super) fn show_in_panes(&self, tab_id: TabId) {
        self.change_panes(|panes| match panes.pane_of(tab_id) {
            Some(pane) => panes.focus(pane),
            None => {
                let focused = panes.focused();
                panes.show(focused, tab_id);
            }
        });
    }

    /// Zoom the focused pane to fill the window, or put it back among the others.
    pub(crate) fn toggle_pane_zoom(&self) {
        self.change_panes(|panes| panes.toggle_zoom());
    }

    /// Change the layout, then make the widgets match it. Tabs that left the screen stop
    /// drawing and those that came on start.
    fn change_panes(&self, change: impl FnOnce(&mut beacon_core::pane::PaneLayout)) {
        let before = self.panes.borrow().visible_tabs();
        change(&mut self.panes.borrow_mut());
        let after = self.panes.borrow().visible_tabs();
        self.rebuild_panes();
        for tab in before.iter().filter(|t| !after.contains(t)) {
            self.send_drawing(*tab, false);
        }
        for tab in after.iter().filter(|t| !before.contains(t)) {
            self.send_drawing(*tab, true);
        }
    }

    /// The tab manager follows a close with an activation of a neighbour. While split, that
    /// would replace what the focused pane shows, so the focused pane's own tab is activated
    /// in its place.
    pub(super) fn redirect_activation(&self, tab_id: TabId) -> TabId {
        if !self.swallow_activate.replace(false) {
            return tab_id;
        }
        let panes = self.panes.borrow();
        panes.tab_in(panes.focused()).unwrap_or(tab_id)
    }

    /// `tab_id` closed: the pane that showed it closes with it.
    pub(super) fn pane_tab_closed(&self, tab_id: TabId) {
        if !self.panes_split() {
            self.panes.borrow_mut().forget_tab(tab_id);
            return;
        }
        self.change_panes(|panes| {
            if let Some(pane) = panes.forget_tab(tab_id) {
                panes.close(pane);
            }
        });
        self.swallow_activate.set(true);
    }

    /// Every tab closed: back to one empty pane.
    pub(super) fn reset_panes(&self) {
        *self.panes.borrow_mut() = beacon_core::pane::PaneLayout::new();
        self.rebuild_panes();
    }

    /// Make the widgets match the layout.
    pub(super) fn rebuild_panes(&self) {
        let panes = self.panes.borrow().clone();
        // Slots of panes that are gone give their page back to the stack.
        let gone: Vec<PaneId> = self
            .pane_slots
            .borrow()
            .keys()
            .filter(|p| !panes.panes().contains(p))
            .copied()
            .collect();
        for pane in gone {
            if let Some(slot) = self.pane_slots.borrow_mut().remove(&pane) {
                self.park_slot_page(&slot);
            }
        }

        if !panes.is_split() {
            // One pane: the stack shows it, as before any split.
            for slot in self.pane_slots.borrow_mut().drain().map(|(_, s)| s) {
                self.park_slot_page(&slot);
            }
            while let Some(child) = self.pane_host.first_child() {
                self.pane_host.remove(&child);
            }
            self.pane_shape.replace(None);
            self.pane_host.set_visible(false);
            self.content_stack.set_visible(true);
            if let Some(page) = panes.tab_in(panes.focused()).and_then(|tab| self.page_for_tab(tab)) {
                self.content_stack.set_visible_child(&page);
            }
            return;
        }

        // Each pane's slot holds the page of its tab, or a placeholder.
        for pane in panes.panes() {
            let slot = self.slot_for(pane);
            let wanted = panes.tab_in(pane);
            let current = slot.first_child().and_then(|c| c.get_tab_id());
            if current.is_some() && current == wanted {
                continue;
            }
            self.park_slot_page(&slot);
            let page = wanted.and_then(|tab| self.take_page(tab));
            match page {
                Some(page) => slot.append(&page),
                None => slot.append(&empty_pane()),
            }
        }

        // The same shape keeps its widgets: building them again would re-realize every page
        // and put the dividers back in the middle.
        let shape = (panes.root().clone(), panes.is_zoomed());
        if self.pane_shape.borrow().as_ref() == Some(&shape) {
            self.mark_focused_slot();
            return;
        }
        self.pane_shape.replace(Some(shape));

        while let Some(child) = self.pane_host.first_child() {
            self.pane_host.remove(&child);
        }
        // Detach every slot first: a slot can only sit in one `GtkPaned`.
        for slot in self.pane_slots.borrow().values() {
            if let Some(paned) = slot.parent().and_downcast::<gtk4::Paned>() {
                if paned.start_child().as_ref() == Some(slot.upcast_ref()) {
                    paned.set_start_child(Widget::NONE);
                } else {
                    paned.set_end_child(Widget::NONE);
                }
            }
        }
        // Zoomed, the focused pane is all there is; the others wait in their slots.
        let root = if panes.is_zoomed() {
            self.slot_for(panes.focused()).upcast()
        } else {
            self.build_pane_widget(panes.root())
        };
        self.pane_host.append(&root);
        self.content_stack.set_visible(false);
        self.pane_host.set_visible(true);
        self.mark_focused_slot();
    }

    fn build_pane_widget(&self, node: &PaneNode) -> Widget {
        match node {
            PaneNode::Leaf(pane) => self.slot_for(*pane).upcast(),
            PaneNode::Split { split, first, second } => {
                let orientation = match split {
                    Split::Horizontal => gtk4::Orientation::Horizontal,
                    Split::Vertical => gtk4::Orientation::Vertical,
                };
                let paned = gtk4::Paned::new(orientation);
                paned.set_wide_handle(true);
                paned.set_shrink_start_child(false);
                paned.set_shrink_end_child(false);
                paned.set_start_child(Some(&self.build_pane_widget(first)));
                paned.set_end_child(Some(&self.build_pane_widget(second)));
                let Some(key) = node.key() else {
                    return paned.upcast();
                };
                // The divider goes where the layout keeps it, on the first frame the paned has a
                // size; `GtkPaned` only takes a position in px.
                let window = self.obj().downgrade();
                paned.connect_map(move |paned| {
                    let window = window.clone();
                    paned.add_tick_callback(move |paned, _| {
                        let size = paned_size(paned);
                        if size <= 0 {
                            return glib::ControlFlow::Continue;
                        }
                        if let Some(window) = window.upgrade() {
                            let ratio = window.imp().panes.borrow().ratio(key);
                            paned.set_position((f64::from(size) * ratio).round() as i32);
                        }
                        glib::ControlFlow::Break
                    });
                });
                // A divider the user moved stays there. Positions GTK picks itself, before one
                // is set, and those of a paned being taken apart are not kept.
                let window = self.obj().downgrade();
                paned.connect_position_notify(move |paned| {
                    let size = paned_size(paned);
                    if !paned.is_position_set() || !paned.is_mapped() || size <= 0 {
                        return;
                    }
                    if paned.start_child().is_none() || paned.end_child().is_none() {
                        return;
                    }
                    if let Some(window) = window.upgrade() {
                        if let Ok(mut panes) = window.imp().panes.try_borrow_mut() {
                            panes.set_ratio(key, f64::from(paned.position()) / f64::from(size));
                        }
                    }
                });
                paned.upcast()
            }
        }
    }

    fn slot_for(&self, pane: PaneId) -> gtk4::Box {
        if let Some(slot) = self.pane_slots.borrow().get(&pane) {
            return slot.clone();
        }
        let slot = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        slot.add_css_class("pane");
        slot.set_hexpand(true);
        slot.set_vexpand(true);
        // Capture, so the page underneath still gets the click it was meant for.
        let click = gtk4::GestureClick::new();
        click.set_propagation_phase(gtk4::PropagationPhase::Capture);
        click.set_button(0);
        let window = self.obj().downgrade();
        click.connect_pressed(move |_, _, _, _| {
            if let Some(window) = window.upgrade() {
                window.imp().focus_pane_id(pane);
            }
        });
        slot.add_controller(click);
        self.pane_slots.borrow_mut().insert(pane, slot.clone());
        slot
    }

    fn mark_focused_slot(&self) {
        let focused = self.panes.borrow().focused();
        for (pane, slot) in self.pane_slots.borrow().iter() {
            if *pane == focused {
                slot.add_css_class("focused");
            } else {
                slot.remove_css_class("focused");
            }
        }
    }

    /// Take `tab`'s page out of wherever it is, for a slot.
    fn take_page(&self, tab: TabId) -> Option<Widget> {
        let page = self.page_for_tab(tab)?;
        unparent_page(&self.content_stack, &page);
        Some(page)
    }

    /// Hand a slot's page back to the stack, or drop its placeholder.
    fn park_slot_page(&self, slot: &gtk4::Box) {
        while let Some(child) = slot.first_child() {
            slot.remove(&child);
            if child.get_tab_id().is_some() {
                self.content_stack.add_child(&child);
            }
        }
    }

    /// Start or stop `tab` drawing, with the viewport it will be shown at.
    fn send_drawing(&self, tab: TabId, drawing: bool) {
        let handle = {
            let manager = self.tab_manager.lock().unwrap();
            manager.get_tab(tab).and_then(|t| t.tab_handle())
        };
        let Some(handle) = handle else { return };
        runtime().spawn(async move {
            let command = if drawing {
                EngineTabCommand::ResumeDrawing { fps: 30 }
            } else {
                EngineTabCommand::SuspendDrawing
            };
            let _ = handle.send(command).await;
        });
    }
}

/// Take `page` out of the stack or the slot it is in.
pub(super) fn unparent_page(stack: &gtk4::Stack, page: &Widget) {
    match page.parent() {
        Some(parent) if parent == *stack.upcast_ref::<Widget>() => stack.remove(page),
        Some(parent) => {
            if let Some(slot) = parent.downcast_ref::<gtk4::Box>() {
                slot.remove(page);
            }
        }
        None => {}
    }
}

fn empty_pane() -> Widget {
    let label = gtk4::Label::new(Some("Empty pane"));
    label.add_css_class("dim-label");
    label.set_hexpand(true);
    label.set_vexpand(true);
    label.upcast()
}

/// The length of `paned` along its divider's axis.
fn paned_size(paned: &gtk4::Paned) -> i32 {
    match paned.orientation() {
        gtk4::Orientation::Horizontal => paned.width(),
        _ => paned.height(),
    }
}
