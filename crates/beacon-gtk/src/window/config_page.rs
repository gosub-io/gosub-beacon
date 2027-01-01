//! `gosub://config` — an `about:config`-style editor for the engine's settings store.
//!
//! Shell-rendered (GTK widgets) because the engine cannot do forms yet. A table of
//! settings: each row holds the setting, an editor matched to its type, kind and constraint
//! (switch, dropdown, color button, spin button or entry), its type and a reset button. The
//! simple view lists the everyday groups of `settings_layout` by label; the advanced view
//! lists every key, grouped by section. The header filters by text, by type and to changed
//! keys only. The panel on the right describes the selected setting: what it does, its
//! default, what each choice means, whether a change needs a restart and, for the font
//! settings, a preview. Lists are edited there, an item at a time. Edits go straight into
//! the store.

use beacon_core::settings::{self, font_preview, parse_color, parse_size, SettingKind, SettingRow};
use beacon_core::settings_dns;
use beacon_core::settings_layout::{self, section};
use gosub_engine::{Config, Setting, SettingInfo};
use gtk4::prelude::*;
use gtk4::{gdk, glib, pango, Widget};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

/// The type filter's first entry, which lets every type through.
const ANY_TYPE: &str = "Any";

const PREVIEW_TEXT: &str = "The quick brown fox jumps over the lazy dog.";

/// The widget name of the list editor's add field, so a rebuilt panel can focus it again.
const LIST_ADD: &str = "config-list-add";

struct Page {
    config: Config,
    /// Active for the simple view, off for the advanced one.
    simple: gtk4::ToggleButton,
    search: gtk4::SearchEntry,
    modified_only: gtk4::CheckButton,
    types: gtk4::DropDown,
    /// The type filter's entries, [`ANY_TYPE`] first.
    type_names: Vec<&'static str>,
    count: gtk4::Label,
    list: gtk4::ListBox,
    detail: gtk4::Box,
    rows: RefCell<Vec<Row>>,
    selected: RefCell<Option<String>>,
}

/// A setting's line in the table.
struct Row {
    widget: gtk4::ListBoxRow,
    key: String,
    /// The value column's control, greyed out while the chosen DNS mode does not use the key.
    editor: Widget,
    /// Puts a value in the line's editor and the store; false when the store refuses it.
    apply: Rc<dyn Fn(&Setting) -> bool>,
}

/// Build the config page for `config`.
pub fn build(config: Config) -> Widget {
    new_page(config).0
}

/// The config page's widget and the page behind it, which lives as long as the widget.
fn new_page(config: Config) -> (Widget, Rc<Page>) {
    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    root.set_hexpand(true);
    root.set_vexpand(true);
    root.add_css_class("config-page");

    let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    header.add_css_class("config-header");
    let title = gtk4::Label::new(Some("Settings"));
    title.add_css_class("config-title");
    header.append(&title);
    let views = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    views.add_css_class("linked");
    let simple = gtk4::ToggleButton::with_label("Simple");
    let advanced = gtk4::ToggleButton::with_label("Advanced");
    advanced.set_group(Some(&simple));
    simple.set_active(true);
    views.append(&simple);
    views.append(&advanced);
    header.append(&views);
    let search = gtk4::SearchEntry::new();
    search.set_placeholder_text(Some("Filter settings"));
    search.set_hexpand(true);
    header.append(&search);
    let count = gtk4::Label::new(None);
    count.add_css_class("config-count");
    header.append(&count);
    let modified_only = gtk4::CheckButton::with_label("Modified only");
    header.append(&modified_only);
    let type_label = gtk4::Label::new(Some("Type"));
    header.append(&type_label);
    let mut type_names: Vec<&'static str> = settings::rows(&config, "").iter().map(SettingRow::type_name).collect();
    type_names.sort_unstable();
    type_names.dedup();
    type_names.insert(0, ANY_TYPE);
    let types = gtk4::DropDown::from_strings(&type_names);
    type_label.set_mnemonic_widget(Some(&types));
    header.append(&types);
    root.append(&header);

    let notice = gtk4::Label::new(Some(
        "Changes apply to the running engine; settings marked \"restart\" take effect after a restart.",
    ));
    notice.add_css_class("config-notice");
    notice.set_halign(gtk4::Align::Start);
    notice.set_wrap(true);
    root.append(&notice);

    let body = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    body.set_vexpand(true);
    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::Single);
    list.add_css_class("config-table");
    let none = gtk4::Label::new(Some("No setting matches the filter."));
    none.add_css_class("config-notice");
    list.set_placeholder(Some(&none));
    let table = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .hexpand(true)
        .child(&list)
        .build();
    body.append(&table);

    let detail = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    detail.add_css_class("config-detail");
    let aside = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .width_request(320)
        .hexpand(false)
        .child(&detail)
        .build();
    aside.add_css_class("config-aside");
    body.append(&aside);
    root.append(&body);

    let page = Rc::new(Page {
        config,
        simple,
        search,
        modified_only,
        types,
        type_names,
        count,
        list,
        detail,
        rows: RefCell::new(Vec::new()),
        selected: RefCell::new(None),
    });
    page.populate();
    page.show_detail();

    let weak = Rc::downgrade(&page);
    page.simple.connect_toggled({
        let weak = weak.clone();
        move |_| with(&weak, Page::populate)
    });
    page.search.connect_search_changed({
        let weak = weak.clone();
        move |_| with(&weak, Page::populate)
    });
    page.modified_only.connect_toggled({
        let weak = weak.clone();
        move |_| with(&weak, Page::populate)
    });
    page.types.connect_selected_notify({
        let weak = weak.clone();
        move |_| with(&weak, Page::populate)
    });
    page.list.connect_row_selected(move |_, widget| {
        with(&weak, |page| {
            let key = widget.and_then(|w| page.rows.borrow().iter().find(|r| r.widget == *w).map(|r| r.key.clone()));
            *page.selected.borrow_mut() = key;
            page.show_detail();
        })
    });

    // Every handler holds the page weakly; the page lives as long as its widgets.
    root.connect_destroy({
        let page = page.clone();
        move |_| {
            let _ = &page;
        }
    });
    (root.upcast(), page)
}

fn with(page: &Weak<Page>, f: impl FnOnce(&Rc<Page>)) {
    if let Some(page) = page.upgrade() {
        f(&page);
    }
}

impl Page {
    fn type_filter(&self) -> Option<&'static str> {
        match self.types.selected() as usize {
            0 => None,
            i => self.type_names.get(i).copied(),
        }
    }

    /// Rebuild the table from the store and the filters, keeping the selection when the
    /// selected key is still listed.
    fn populate(self: &Rc<Self>) {
        let keep = self.selected.borrow().clone();
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        self.rows.borrow_mut().clear();

        let filter = self.search.text().to_string();
        let simple = self.simple.is_active();
        let groups = |rows: Vec<SettingRow>| {
            if simple {
                simple_groups(rows)
            } else {
                sections(rows)
            }
        };
        let total: usize = groups(settings::rows(&self.config, "")).iter().map(|(_, rows)| rows.len()).sum();
        let shown = groups(visible(
            settings::rows(&self.config, &filter),
            self.modified_only.is_active(),
            self.type_filter(),
        ));
        let count: usize = shown.iter().map(|(_, rows)| rows.len()).sum();
        self.count.set_text(&format!("{count} of {total}"));

        for (title, rows) in shown {
            let heading = gtk4::Label::new(Some(&format!("{title} · {}", rows.len())));
            heading.add_css_class("config-group");
            heading.set_halign(gtk4::Align::Start);
            let row = gtk4::ListBoxRow::new();
            row.set_selectable(false);
            row.set_activatable(false);
            row.set_focusable(false);
            row.add_css_class("config-heading");
            row.set_child(Some(&heading));
            self.list.append(&row);

            for setting in rows {
                let row = self.build_row(setting, &filter, simple);
                self.list.append(&row.widget);
                self.rows.borrow_mut().push(row);
            }
        }

        let again = keep.and_then(|key| self.rows.borrow().iter().find(|r| r.key == key).map(|r| r.widget.clone()));
        match again {
            Some(widget) => self.list.select_row(Some(&widget)),
            None => {
                *self.selected.borrow_mut() = None;
                self.show_detail();
            }
        }
    }

    /// Grey out the editors of the settings the chosen DNS mode does not use. Their lines
    /// stay, so a value set for another mode can be read.
    fn grey_out_unused(&self) {
        for row in self.rows.borrow().iter() {
            row.editor.set_sensitive(settings_dns::unused(&self.config, &row.key).is_none());
        }
    }

    /// One line of the table: key (its label in the simple view) with its badges, editor,
    /// type, reset.
    fn build_row(self: &Rc<Self>, setting: SettingRow, filter: &str, simple: bool) -> Row {
        let type_name = setting.type_name();
        let SettingRow { info, current } = setting;
        let modified = current != info.default;

        let widget = gtk4::ListBoxRow::new();
        widget.set_activatable(false);
        if modified {
            widget.add_css_class("modified");
        }
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        line.add_css_class("config-line");

        let key_column = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        key_column.set_hexpand(true);
        let key = gtk4::Label::new(None);
        match (&info.label, simple) {
            (Some(label), true) => {
                key.set_markup(&match_markup(label, filter));
                key.add_css_class("config-name");
            }
            _ => {
                key.set_markup(&key_markup(&info.key, filter));
                key.add_css_class("config-key");
            }
        }
        key.set_xalign(0.0);
        key.set_hexpand(true);
        key.set_ellipsize(pango::EllipsizeMode::End);
        key.set_tooltip_text(Some(&match &info.label {
            Some(label) => format!("{label}\n{}", info.key),
            None => info.key.clone(),
        }));
        key_column.append(&key);
        let modified_badge = gtk4::Label::new(Some("modified"));
        modified_badge.add_css_class("config-badge");
        modified_badge.add_css_class("config-modified");
        modified_badge.set_visible(modified);
        modified_badge.set_valign(gtk4::Align::Center);
        key_column.append(&modified_badge);
        if info.restart {
            let restart = gtk4::Label::new(Some("restart"));
            restart.add_css_class("config-badge");
            restart.add_css_class("config-restart");
            restart.set_tooltip_text(Some("Read once; a change takes effect after a restart"));
            restart.set_valign(gtk4::Align::Center);
            key_column.append(&restart);
        }
        line.append(&key_column);

        let value_column = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        value_column.add_css_class("config-value");
        value_column.set_width_request(300);
        value_column.set_hexpand(false);
        line.append(&value_column);

        let type_column = gtk4::Label::new(Some(type_name));
        type_column.add_css_class("config-type");
        type_column.set_width_request(80);
        type_column.set_xalign(0.0);
        type_column.set_visible(!simple);
        line.append(&type_column);

        let reset_column = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        reset_column.set_width_request(36);
        let reset = gtk4::Button::from_icon_name("edit-undo-symbolic");
        reset.set_tooltip_text(Some("Reset to default"));
        reset.add_css_class("config-reset");
        reset.set_visible(modified);
        reset_column.append(&reset);
        line.append(&reset_column);
        widget.set_child(Some(&line));

        let special = gtk4::Label::new(info.special_name(&current));
        special.add_css_class("config-special");

        // Pushes an edit into the store and updates the line, and the panel when this key is
        // the one it shows. Setting a value equal to the default removes the override
        // instead, so the persisted store only ever holds real customizations. The line's
        // own widgets hold this, so it holds them weakly; a strong ref would keep every
        // line alive after the table is rebuilt.
        let on_change: Rc<dyn Fn(Setting) -> bool> = Rc::new({
            let page = Rc::downgrade(self);
            let info = info.clone();
            let widget = widget.downgrade();
            let modified_badge = modified_badge.downgrade();
            let reset = reset.downgrade();
            let special = special.downgrade();
            move |value: Setting| {
                let Some(page) = page.upgrade() else {
                    return false;
                };
                if !settings::set(&page.config, &info.key, value.clone()) {
                    return false;
                }
                let modified = value != info.default;
                if let Some(widget) = widget.upgrade() {
                    if modified {
                        widget.add_css_class("modified");
                    } else {
                        widget.remove_css_class("modified");
                    }
                }
                if let Some(badge) = modified_badge.upgrade() {
                    badge.set_visible(modified);
                }
                if let Some(reset) = reset.upgrade() {
                    reset.set_visible(modified);
                }
                if let Some(special) = special.upgrade() {
                    special.set_text(info.special_name(&value).unwrap_or(""));
                }
                if info.key == settings_dns::MODE {
                    page.grey_out_unused();
                }
                // The panel shows more than its own key's value for the `dns.*` settings:
                // whether the mode uses it, and the provider.
                let shown = page
                    .selected
                    .borrow()
                    .as_deref()
                    .is_some_and(|key| key == info.key || (key.starts_with("dns.") && info.key.starts_with("dns.")));
                // Later: the edit may come from a widget in the line or the panel being rebuilt.
                if !modified && page.modified_only.is_active() {
                    // Back to its default, the key no longer passes "Modified only".
                    let page = Rc::downgrade(&page);
                    glib::idle_add_local_once(move || with(&page, |page| page.populate()));
                } else if shown {
                    let page = Rc::downgrade(&page);
                    glib::idle_add_local_once(move || with(&page, |page| page.show_detail()));
                }
                true
            }
        });

        let (editor, set_editor_value) = if is_list(&info) {
            self.list_summary(&widget, &current)
        } else {
            build_editor(&info, &current, on_change.clone(), self.check(&info.key))
        };
        editor.set_sensitive(settings_dns::unused(&self.config, &info.key).is_none());
        editor.set_valign(gtk4::Align::Center);
        value_column.append(&editor);
        if let Some(unit) = &info.unit {
            let unit = gtk4::Label::new(Some(unit));
            unit.add_css_class("config-unit");
            value_column.append(&unit);
        }
        value_column.append(&special);

        let apply: Rc<dyn Fn(&Setting) -> bool> = Rc::new(move |value: &Setting| {
            if !on_change(value.clone()) {
                return false;
            }
            set_editor_value(value);
            true
        });
        reset.connect_clicked({
            let apply = apply.clone();
            let default = info.default.clone();
            move |_| {
                apply(&default);
            }
        });

        // Working in a row's editor selects the row, so the panel follows the keyboard.
        let focus = gtk4::EventControllerFocus::new();
        focus.connect_enter({
            let list = self.list.downgrade();
            let widget = widget.downgrade();
            move |_| {
                if let (Some(list), Some(widget)) = (list.upgrade(), widget.upgrade()) {
                    if !widget.is_selected() {
                        list.select_row(Some(&widget));
                    }
                }
            }
        });
        widget.add_controller(focus);

        Row {
            widget,
            key: info.key,
            editor,
            apply,
        }
    }

    /// What is wrong with a text as the value of `key`, for its editor to mark as it is typed.
    /// `None` for a key that is only checked when it is stored.
    fn check(&self, key: &str) -> Option<Check> {
        let (config, key) = (self.config.clone(), key.to_string());
        settings_dns::checked(&key).then(|| Rc::new(move |text: &str| settings::problem(&config, &key, text)) as Check)
    }

    /// The providers of the chosen DNS mode, the one in use marked, each with a button that
    /// fills in its server and addresses.
    fn providers(self: &Rc<Self>) -> gtk4::Box {
        let chosen = settings_dns::chosen(&self.config);
        let section = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let heading = gtk4::Label::new(Some(match chosen {
            settings_dns::Chosen::Custom => "Provider (now a server of your own)",
            _ => "Provider",
        }));
        heading.add_css_class("config-fact");
        heading.set_xalign(0.0);
        section.append(&heading);
        for provider in settings_dns::PROVIDERS {
            let used = chosen == settings_dns::Chosen::Provider(provider);
            let item = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
            item.add_css_class("config-choice-item");
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            let name = gtk4::Label::new(Some(provider.name));
            name.add_css_class("config-choice-name");
            name.set_xalign(0.0);
            name.set_hexpand(true);
            line.append(&name);
            let button = gtk4::Button::with_label(if used { "In use" } else { "Use" });
            button.set_sensitive(!used);
            button.connect_clicked({
                let values = settings_dns::provider_settings(&self.config, provider);
                let page = Rc::downgrade(self);
                move |_| {
                    let Some(page) = page.upgrade() else {
                        return;
                    };
                    let mut unlisted = false;
                    for (key, value) in &values {
                        // Through its line where there is one, so the editor there shows the value.
                        let line = page.rows.borrow().iter().find(|r| r.key == *key).map(|r| r.apply.clone());
                        match line {
                            Some(apply) => apply(value),
                            None => {
                                unlisted = true;
                                settings::set(&page.config, key, value.clone())
                            }
                        };
                    }
                    if unlisted {
                        // The value may have put the key on the list ("Modified only"). Later:
                        // this rebuilds the panel the button is in.
                        let page = Rc::downgrade(&page);
                        glib::idle_add_local_once(move || with(&page, |page| page.populate()));
                    }
                }
            });
            line.append(&button);
            item.append(&line);
            if used {
                item.add_css_class("current");
            }
            let about = gtk4::Label::new(Some(provider.about));
            about.set_xalign(0.0);
            about.set_wrap(true);
            about.set_wrap_mode(pango::WrapMode::WordChar);
            about.set_max_width_chars(36);
            about.add_css_class("config-choice");
            item.append(&about);
            let policy = gtk4::LinkButton::with_label(provider.privacy_policy, "Privacy policy");
            policy.set_halign(gtk4::Align::Start);
            item.append(&policy);
            section.append(&item);
        }
        section
    }

    /// A list's value column: its items in one line, and a button that opens the list in
    /// the panel.
    fn list_summary(self: &Rc<Self>, widget: &gtk4::ListBoxRow, current: &Setting) -> (Widget, EditorSetter) {
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let summary = gtk4::Label::new(Some(&list_text(current)));
        summary.add_css_class("config-list-summary");
        summary.set_xalign(0.0);
        summary.set_hexpand(true);
        summary.set_ellipsize(pango::EllipsizeMode::End);
        // An ellipsized label still asks for its whole text; keep it inside the column.
        summary.set_max_width_chars(24);
        line.append(&summary);
        let edit = gtk4::Button::with_label("Edit");
        edit.set_tooltip_text(Some("Edit the list in the panel"));
        edit.connect_clicked({
            let list = self.list.downgrade();
            let widget = widget.downgrade();
            move |_| {
                if let (Some(list), Some(widget)) = (list.upgrade(), widget.upgrade()) {
                    list.select_row(Some(&widget));
                }
            }
        });
        line.append(&edit);
        let setter = Box::new(move |v: &Setting| summary.set_text(&list_text(v)));
        (line.upcast(), setter)
    }

    /// Fill the panel with the selected key, or a hint when nothing is selected.
    fn show_detail(self: &Rc<Self>) {
        // Removing the focused widget leaves GTK pointing at a dead one. Let go of it first,
        // and come back to the add field when that is where it was.
        let root = self.detail.root();
        let focus = root.as_ref().and_then(|r| r.focus()).filter(|f| f.is_ancestor(&self.detail));
        let adding = focus
            .as_ref()
            .is_some_and(|f| f.ancestor(gtk4::Entry::static_type()).is_some_and(|e| e.widget_name() == LIST_ADD));
        if let (Some(root), Some(_)) = (&root, &focus) {
            root.set_focus(None::<&Widget>);
        }
        self.show_detail_content();
        if adding {
            if let Some(entry) = find_named(self.detail.upcast_ref(), LIST_ADD) {
                entry.grab_focus();
            }
        }
    }

    fn show_detail_content(self: &Rc<Self>) {
        while let Some(child) = self.detail.first_child() {
            self.detail.remove(&child);
        }
        let key = self.selected.borrow().clone();
        let Some(row) = key.and_then(|key| settings::rows(&self.config, &key).into_iter().find(|r| r.info.key == key)) else {
            let hint = gtk4::Label::new(Some("Select a setting to see what it does."));
            hint.add_css_class("config-notice");
            hint.set_wrap(true);
            hint.set_xalign(0.0);
            self.detail.append(&hint);
            return;
        };

        let text = |text: &str, class: &str| {
            let label = gtk4::Label::new(Some(text));
            label.set_xalign(0.0);
            label.set_wrap(true);
            // A wrapping label asks for its whole text as one line; this keeps the panel narrow.
            label.set_max_width_chars(36);
            label.add_css_class(class);
            label
        };
        if row.info.label.is_some() {
            self.detail.append(&text(row.title(), "config-detail-title"));
        }
        let key = text(&row.info.key, "config-key");
        key.set_wrap_mode(pango::WrapMode::WordChar);
        key.set_selectable(true);
        self.detail.append(&key);
        self.detail.append(&text(&row.info.description, "config-desc"));
        let unused = settings_dns::unused(&self.config, &row.info.key);
        if let Some(unused) = &unused {
            self.detail.append(&text(unused, "config-unused"));
        }

        let with_unit = |value: &Setting| {
            let mut shown = if is_list(&row.info) {
                list_text(value)
            } else {
                settings::value_text(&row.info, value)
            };
            if let Some(unit) = &row.info.unit {
                shown = format!("{shown} {unit}");
            }
            if let Some(name) = row.info.special_name(value) {
                shown = format!("{shown} ({name})");
            }
            shown
        };
        let mut facts = vec![
            ("Type", row.type_name().to_string()),
            ("Current", with_unit(&row.current)),
            ("Default", with_unit(&row.info.default)),
        ];
        if let Some(allowed) = row.constraint().filter(|_| row.choices().is_none()) {
            facts.push(("Allowed", allowed));
        }
        let applies = if row.needs_restart() { "After a restart" } else { "At once" };
        facts.push(("Applies", applies.to_string()));
        facts.push(("Set by", if row.is_modified() { "You" } else { "Default" }.to_string()));

        let grid = gtk4::Grid::new();
        grid.set_column_spacing(12);
        grid.set_row_spacing(6);
        for (i, (name, value)) in facts.into_iter().enumerate() {
            // Two fonts in one line: aligned on the baseline, not on the top edge.
            let name = text(name, "config-fact");
            name.set_valign(gtk4::Align::BaselineFill);
            grid.attach(&name, 0, i as i32, 1, 1);
            let value = text(&value, "config-fact-value");
            value.set_wrap_mode(pango::WrapMode::WordChar);
            value.set_selectable(true);
            value.set_hexpand(true);
            value.set_valign(gtk4::Align::BaselineFill);
            grid.attach(&value, 1, i as i32, 1, 1);
        }
        self.detail.append(&grid);

        let apply = self.rows.borrow().iter().find(|r| r.key == row.info.key).map(|r| r.apply.clone());
        if row.info.key == settings_dns::MODE && settings_dns::takes_provider(&self.config) {
            self.detail.append(&self.providers());
        }
        if let Some(choices) = row.choices() {
            self.detail.append(&self.choices(&row, choices));
        }
        if let (true, Setting::Map(items), Some(apply)) = (is_list(&row.info), &row.current, &apply) {
            let editor = list_editor(items, apply.clone(), self.check(&row.info.key));
            editor.set_sensitive(unused.is_none());
            self.detail.append(&editor);
        }

        if let Some((family, px)) = font_preview(&self.config, &row.info.key) {
            let card = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
            card.add_css_class("config-preview");
            card.append(&text("Preview", "config-fact"));
            let sample = text(PREVIEW_TEXT, "config-sample");
            let mut font = pango::FontDescription::new();
            font.set_family(&family);
            font.set_absolute_size(px * f64::from(pango::SCALE));
            let attrs = pango::AttrList::new();
            attrs.insert(pango::AttrFontDesc::new(&font));
            sample.set_attributes(Some(&attrs));
            card.append(&sample);
            self.detail.append(&card);
        }

        let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let copy = gtk4::Button::with_label("Copy key");
        copy.connect_clicked({
            let key = row.info.key.clone();
            move |button| button.clipboard().set_text(&key)
        });
        buttons.append(&copy);
        let reset = gtk4::Button::with_label("Reset");
        reset.set_sensitive(row.is_modified() && apply.is_some());
        let default = row.info.default.clone();
        reset.connect_clicked(move |_| {
            if let Some(apply) = &apply {
                apply(&default);
            }
        });
        buttons.append(&reset);
        self.detail.append(&buttons);
    }
}

impl Page {
    /// Every choice of the selected setting, the current one marked, each with its label
    /// and what it does when the schema says.
    fn choices(&self, row: &SettingRow, choices: &[String]) -> gtk4::Box {
        let section = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let heading = gtk4::Label::new(Some("Choices"));
        heading.add_css_class("config-fact");
        heading.set_xalign(0.0);
        section.append(&heading);
        let current = row.current.value_string();
        for choice in choices {
            let item = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
            item.add_css_class("config-choice-item");
            if *choice == current {
                item.add_css_class("current");
            }
            let label = row.choice_label(choice);
            let name = if label == choice {
                format!("<tt>{}</tt>", glib::markup_escape_text(choice))
            } else {
                format!("{} <tt>{}</tt>", glib::markup_escape_text(label), glib::markup_escape_text(choice))
            };
            let title = gtk4::Label::new(None);
            title.set_markup(&name);
            title.set_xalign(0.0);
            title.add_css_class("config-choice-name");
            item.append(&title);
            let description = row.choice_description(choice).unwrap_or("Not described by the engine.");
            let what = gtk4::Label::new(Some(description));
            what.set_xalign(0.0);
            what.set_wrap(true);
            what.set_max_width_chars(36);
            what.add_css_class("config-choice");
            if row.choice_description(choice).is_none() {
                what.add_css_class("undescribed");
            }
            item.append(&what);
            section.append(&item);
        }
        section
    }
}

/// What is wrong with a text as a setting's value, or `None`.
type Check = Rc<dyn Fn(&str) -> Option<String>>;

/// Mark `entry` as wrong, `problem` in its tooltip, or take the mark off.
fn mark(entry: &gtk4::Entry, problem: Option<String>) {
    if problem.is_some() {
        entry.add_css_class("error");
    } else {
        entry.remove_css_class("error");
    }
    entry.set_tooltip_text(problem.as_deref());
}

/// The panel's editor for a list: an entry per item with move and remove buttons, and an
/// entry that adds one. Each change goes to the store through `apply` at once; an item that
/// `check` finds wrong is marked while it is typed.
fn list_editor(items: &[String], apply: Rc<dyn Fn(&Setting) -> bool>, check: Option<Check>) -> gtk4::Box {
    let section = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let heading = gtk4::Label::new(Some(&format!("Items · {}", items.len())));
    heading.add_css_class("config-fact");
    heading.set_xalign(0.0);
    section.append(&heading);

    let items: Rc<Vec<String>> = Rc::new(items.to_vec());
    let commit = {
        let items = items.clone();
        move |edit: ListEdit, entry: Option<&gtk4::Entry>| {
            let taken = edit_list(&items, edit).is_some_and(|next| apply(&Setting::Map(next)));
            if let Some(entry) = entry {
                if taken {
                    entry.remove_css_class("error");
                } else {
                    entry.add_css_class("error");
                }
            }
        }
    };
    let commit = Rc::new(commit);
    let mark_typed = Rc::new({
        let items = items.clone();
        move |edit: ListEdit, entry: &gtk4::Entry| {
            let Some(check) = &check else {
                return;
            };
            match edit_list(&items, edit) {
                Some(next) => mark(entry, check(&next.join(","))),
                None if entry.text().trim().is_empty() => mark(entry, None),
                None => mark(entry, Some("An item cannot hold a comma.".to_string())),
            }
        }
    });
    let count = items.len();
    for (i, item) in items.iter().enumerate() {
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        line.add_css_class("config-list-item");
        let entry = gtk4::Entry::new();
        entry.set_text(item);
        entry.set_hexpand(true);
        entry.connect_activate({
            let commit = commit.clone();
            move |e| commit(ListEdit::Replace(i, e.text().to_string()), Some(e))
        });
        entry.connect_changed({
            let mark_typed = mark_typed.clone();
            move |e| mark_typed(ListEdit::Replace(i, e.text().to_string()), e)
        });
        line.append(&entry);
        for (icon, tip, edit, enabled) in [
            ("go-up-symbolic", "Move up", ListEdit::Up(i), i > 0),
            ("go-down-symbolic", "Move down", ListEdit::Down(i), i + 1 < count),
            ("list-remove-symbolic", "Remove", ListEdit::Remove(i), true),
        ] {
            let button = gtk4::Button::from_icon_name(icon);
            button.set_tooltip_text(Some(tip));
            button.set_has_frame(false);
            button.set_sensitive(enabled);
            button.connect_clicked({
                let commit = commit.clone();
                move |_| commit(edit.clone(), None)
            });
            line.append(&button);
        }
        section.append(&line);
    }

    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    let entry = gtk4::Entry::new();
    entry.set_placeholder_text(Some("Add an item"));
    entry.set_widget_name(LIST_ADD);
    entry.set_hexpand(true);
    entry.connect_activate({
        let commit = commit.clone();
        move |e| commit(ListEdit::Add(e.text().to_string()), Some(e))
    });
    entry.connect_changed(move |e| mark_typed(ListEdit::Add(e.text().to_string()), e));
    line.append(&entry);
    let add = gtk4::Button::from_icon_name("list-add-symbolic");
    add.set_tooltip_text(Some("Add"));
    add.connect_clicked({
        let entry = entry.clone();
        move |_| commit(ListEdit::Add(entry.text().to_string()), Some(&entry))
    });
    line.append(&add);
    section.append(&line);
    section
}

/// The first widget under `widget` named `name`.
fn find_named(widget: &Widget, name: &str) -> Option<Widget> {
    if widget.widget_name() == name {
        return Some(widget.clone());
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if let Some(found) = find_named(&c, name) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

/// One change to a list setting.
#[derive(Clone, Debug)]
enum ListEdit {
    Add(String),
    Replace(usize, String),
    Remove(usize),
    Up(usize),
    Down(usize),
}

/// `items` after `edit`, or `None` when the edit makes no sense: an empty item, one with
/// a comma (the store keeps a list comma-separated), or an index off the end.
fn edit_list(items: &[String], edit: ListEdit) -> Option<Vec<String>> {
    let valid = |text: &str| {
        let text = text.trim();
        (!text.is_empty() && !text.contains(',')).then(|| text.to_string())
    };
    let mut next = items.to_vec();
    match edit {
        ListEdit::Add(text) => next.push(valid(&text)?),
        ListEdit::Replace(i, text) => *next.get_mut(i)? = valid(&text)?,
        ListEdit::Remove(i) => {
            next.get(i)?;
            next.remove(i);
        }
        ListEdit::Up(i) if i > 0 && i < next.len() => next.swap(i - 1, i),
        ListEdit::Down(i) if i + 1 < next.len() => next.swap(i, i + 1),
        ListEdit::Up(_) | ListEdit::Down(_) => return None,
    }
    Some(next)
}

/// Whether `info` is a free list: a map whose values are not limited to a few choices.
fn is_list(info: &SettingInfo) -> bool {
    matches!(info.default, Setting::Map(_)) && !matches!(info.constraint, Some(gosub_engine::Constraint::Enum(_)))
}

/// A list's items in one line, or a word for none.
fn list_text(value: &Setting) -> String {
    match value {
        Setting::Map(items) if items.is_empty() => "(empty)".to_string(),
        Setting::Map(items) => items.join(", "),
        other => other.value_string(),
    }
}

/// The everyday groups of `settings_layout`, each with its settings in layout order.
fn simple_groups(rows: Vec<SettingRow>) -> Vec<(String, Vec<SettingRow>)> {
    settings_layout::arrange(rows)
        .into_iter()
        .filter(|g| g.simple)
        .map(|g| (g.title, g.rows.concat()))
        .collect()
}

/// `rows` narrowed to changed keys when `modified_only`, and to one type when `type_name`
/// names one.
fn visible(rows: Vec<SettingRow>, modified_only: bool, type_name: Option<&str>) -> Vec<SettingRow> {
    rows.into_iter()
        .filter(|r| !modified_only || r.is_modified())
        .filter(|r| type_name.is_none_or(|t| r.type_name() == t))
        .collect()
}

/// `rows` grouped by section, in the order the sections first appear.
fn sections(rows: Vec<SettingRow>) -> Vec<(String, Vec<SettingRow>)> {
    let mut groups: Vec<(String, Vec<SettingRow>)> = Vec::new();
    for row in rows {
        let title = section(&row.info.key).to_string();
        match groups.iter_mut().find(|(t, _)| *t == title) {
            Some((_, rows)) => rows.push(row),
            None => groups.push((title, vec![row])),
        }
    }
    groups
}

/// `text` as Pango markup with the part `filter` matched underlined.
fn match_markup(text: &str, filter: &str) -> String {
    let filter = filter.trim().to_lowercase();
    let at = (!filter.is_empty() && !filter.contains('*'))
        .then(|| text.to_lowercase().find(&filter))
        .flatten();
    match at.and_then(|at| Some((text.get(..at)?, text.get(at..at + filter.len())?, text.get(at + filter.len()..)?))) {
        Some((before, hit, after)) => format!(
            "{}<u><b>{}</b></u>{}",
            glib::markup_escape_text(before),
            glib::markup_escape_text(hit),
            glib::markup_escape_text(after)
        ),
        None => glib::markup_escape_text(text).to_string(),
    }
}

/// `key` as Pango markup: its section dimmed, and the part `filter` matched underlined. A
/// pattern filter (`*`) underlines nothing.
fn key_markup(key: &str, filter: &str) -> String {
    let prefix = match section(key).len() {
        n if n < key.len() => n + 1,
        _ => 0,
    };
    let filter = filter.trim().to_lowercase();
    let matched = (!filter.is_empty() && !filter.contains('*'))
        .then(|| key.to_lowercase().find(&filter).map(|at| (at, at + filter.len())))
        .flatten();

    // Cut where the dimmed part or the match starts or ends, and mark each piece.
    let mut cuts = vec![0, prefix, key.len()];
    if let Some((from, to)) = matched {
        cuts.extend([from, to]);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut markup = String::new();
    for pair in cuts.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let Some(piece) = key.get(from..to) else {
            return glib::markup_escape_text(key).to_string();
        };
        let mut piece = glib::markup_escape_text(piece).to_string();
        if matched.is_some_and(|(a, b)| from >= a && to <= b) {
            piece = format!("<u><b>{piece}</b></u>");
        }
        if to <= prefix {
            piece = format!("<span alpha=\"60%\">{piece}</span>");
        }
        markup.push_str(&piece);
    }
    markup
}

/// Pushes a value into an editor widget without firing its change handler (used by reset).
type EditorSetter = Box<dyn Fn(&Setting)>;

/// An editor widget for `info`'s type/kind/constraint, plus a setter that updates the
/// widget without triggering `on_change` (used by reset). `on_change` answers whether the
/// store took the value; free text that `check` finds wrong is marked while it is typed.
fn build_editor(
    info: &SettingInfo,
    current: &Setting,
    on_change: Rc<dyn Fn(Setting) -> bool>,
    check: Option<Check>,
) -> (Widget, EditorSetter) {
    // Guard against the setter re-entering on_change through the widget's own signal.
    let suppress = Rc::new(std::cell::Cell::new(false));
    let row = SettingRow {
        info: info.clone(),
        current: current.clone(),
    };

    if matches!(info.default, Setting::Bool(_)) {
        let sw = gtk4::Switch::new();
        sw.set_active(current.to_bool());
        sw.connect_state_set({
            let suppress = suppress.clone();
            move |_, on| {
                if !suppress.get() {
                    on_change(Setting::Bool(on));
                }
                glib::Propagation::Proceed
            }
        });
        let setter = {
            let sw = sw.clone();
            Box::new(move |v: &Setting| {
                suppress.set(true);
                sw.set_active(v.to_bool());
                suppress.set(false);
            })
        };
        return (sw.upcast(), setter);
    }

    // A list of choices -- words, or numbers such as `1,2,4,8` -- is a dropdown that shows
    // each choice's label.
    if let Some(options) = row.choices() {
        let labels: Vec<&str> = options.iter().map(|o| row.choice_label(o)).collect();
        let dropdown = gtk4::DropDown::from_strings(&labels);
        let options = options.to_vec();
        let position = {
            let options = options.clone();
            move |v: &Setting| options.iter().position(|o| *o == v.value_string())
        };
        if let Some(i) = position(current) {
            dropdown.set_selected(i as u32);
        }
        dropdown.connect_selected_notify({
            let suppress = suppress.clone();
            let template = info.default.clone();
            move |dd| {
                if suppress.get() {
                    return;
                }
                if let Some(chosen) = options.get(dd.selected() as usize) {
                    on_change(settings::parse_like(&template, chosen));
                }
            }
        });
        let setter = {
            let dropdown = dropdown.clone();
            Box::new(move |v: &Setting| {
                suppress.set(true);
                if let Some(i) = position(v) {
                    dropdown.set_selected(i as u32);
                }
                suppress.set(false);
            })
        };
        return (dropdown.upcast(), setter);
    }

    match (&info.default, info.kind) {
        (Setting::String(_), Some(SettingKind::Color)) => {
            let dialog = gtk4::ColorDialog::new();
            dialog.set_with_alpha(true);
            let button = gtk4::ColorDialogButton::new(Some(dialog));
            let rgba = |v: &Setting| {
                let [r, g, b, a] = parse_color(&v.value_string()).unwrap_or([0, 0, 0, 255]);
                let f = |c: u8| f32::from(c) / 255.0;
                gdk::RGBA::new(f(r), f(g), f(b), f(a))
            };
            button.set_rgba(&rgba(current));
            button.connect_rgba_notify({
                let suppress = suppress.clone();
                move |b| {
                    if suppress.get() {
                        return;
                    }
                    let c = b.rgba();
                    let byte = |f: f32| (f.clamp(0.0, 1.0) * 255.0).round() as u8;
                    let text = settings::color_text([byte(c.red()), byte(c.green()), byte(c.blue()), byte(c.alpha())]);
                    on_change(Setting::String(text));
                }
            });
            let setter = {
                let button = button.clone();
                Box::new(move |v: &Setting| {
                    suppress.set(true);
                    button.set_rgba(&rgba(v));
                    suppress.set(false);
                })
            };
            (button.upcast(), setter)
        }
        // A byte size is typed with its unit (`10 MiB`, `1gb`). Text that is no size, or a
        // size the store refuses, is marked and not stored.
        (Setting::UInt(_), Some(SettingKind::Size)) => {
            let entry = gtk4::Entry::new();
            entry.set_text(&row.value_text());
            entry.set_width_chars(12);
            entry.connect_changed(|e| {
                if parse_size(e.text().as_str()).is_some() {
                    e.remove_css_class("error");
                } else {
                    e.add_css_class("error");
                }
            });
            let info = info.clone();
            let commit = Rc::new({
                let suppress = suppress.clone();
                let info = info.clone();
                move |e: &gtk4::Entry| {
                    if suppress.get() {
                        return;
                    }
                    let bytes = parse_size(e.text().as_str()).and_then(|b| usize::try_from(b).ok());
                    match bytes.map(Setting::UInt) {
                        Some(value) if on_change(value.clone()) => {
                            e.set_text(&settings::value_text(&info, &value));
                            e.remove_css_class("error");
                        }
                        _ => e.add_css_class("error"),
                    }
                }
            });
            let set_text = text_commits(&entry, commit);
            let setter = {
                let entry = entry.clone();
                Box::new(move |v: &Setting| {
                    suppress.set(true);
                    set_text(&settings::value_text(&info, v));
                    entry.remove_css_class("error");
                    suppress.set(false);
                })
            };
            (entry.upcast(), setter)
        }
        (Setting::UInt(_) | Setting::SInt(_), _) => {
            let unsigned = matches!(info.default, Setting::UInt(_));
            let (lo, hi) = match row.int_bounds() {
                Some((lo, hi)) => (lo as f64, hi as f64),
                None if unsigned => (0.0, u32::MAX as f64),
                None => (i32::MIN as f64, i32::MAX as f64),
            };
            let spin = gtk4::SpinButton::with_range(lo, hi, 1.0);
            spin.set_digits(0);
            spin.set_width_chars(8);
            spin.set_value(current.to_float());
            spin.connect_value_changed({
                let suppress = suppress.clone();
                move |s| {
                    if suppress.get() {
                        return;
                    }
                    let v = s.value().round() as i64;
                    on_change(if unsigned {
                        Setting::UInt(v.max(0) as usize)
                    } else {
                        Setting::SInt(v as isize)
                    });
                }
            });
            let setter = {
                let spin = spin.clone();
                Box::new(move |v: &Setting| {
                    suppress.set(true);
                    spin.set_value(v.to_float());
                    suppress.set(false);
                })
            };
            (spin.upcast(), setter)
        }
        (Setting::Float(_), _) => {
            let (lo, hi) = row.float_bounds().unwrap_or((f64::MIN, f64::MAX));
            // A narrow range (`0.5-0.999`) needs finer steps than a wide one.
            let (step, digits) = if hi - lo <= 1.0 { (0.001, 3) } else { (0.1, 2) };
            let spin = gtk4::SpinButton::with_range(lo, hi, step);
            spin.set_digits(digits);
            spin.set_width_chars(8);
            spin.set_value(current.to_float());
            spin.connect_value_changed({
                let suppress = suppress.clone();
                move |s| {
                    if !suppress.get() {
                        on_change(Setting::Float(s.value()));
                    }
                }
            });
            let setter = {
                let spin = spin.clone();
                Box::new(move |v: &Setting| {
                    suppress.set(true);
                    spin.set_value(v.to_float());
                    suppress.set(false);
                })
            };
            (spin.upcast(), setter)
        }
        // Strings and maps (comma-separated) edit as free text, committed on Enter/focus-out.
        (template, _) => {
            let entry = gtk4::Entry::new();
            entry.set_text(&current.value_string());
            entry.set_hexpand(true);
            entry.set_width_chars(16);
            if let Some(check) = check {
                entry.connect_changed(move |e| mark(e, check(e.text().as_str())));
            }
            let template = template.clone();
            let commit = Rc::new({
                let suppress = suppress.clone();
                move |e: &gtk4::Entry| {
                    if suppress.get() {
                        return;
                    }
                    if on_change(settings::parse_like(&template, e.text().as_str())) {
                        e.remove_css_class("error");
                    } else {
                        e.add_css_class("error");
                    }
                }
            });
            let set_text = text_commits(&entry, commit);
            let setter = {
                let entry = entry.clone();
                Box::new(move |v: &Setting| {
                    suppress.set(true);
                    set_text(&v.value_string());
                    entry.remove_css_class("error");
                    suppress.set(false);
                })
            };
            (entry.upcast(), setter)
        }
    }
}

/// Run `commit` when `entry` is activated or loses focus, and return a setter for its text.
fn text_commits(entry: &gtk4::Entry, commit: Rc<dyn Fn(&gtk4::Entry)>) -> Box<dyn Fn(&str)> {
    entry.connect_activate({
        let commit = commit.clone();
        move |e| commit(e)
    });
    let focus = gtk4::EventControllerFocus::new();
    focus.connect_leave({
        let entry = entry.clone();
        move |_| commit(&entry)
    });
    entry.add_controller(focus);
    let entry = entry.clone();
    Box::new(move |text: &str| entry.set_text(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(key: &str, default: Setting, current: Setting) -> SettingRow {
        SettingRow {
            info: SettingInfo::new(key, "", default),
            current,
        }
    }

    /// Run `f` on the thread GTK runs on in tests. Without a display it is skipped
    /// locally, but fails when `CI` is set: CI runs the tests under Xvfb, so a missing
    /// display there means the GTK tests would silently stop running.
    fn with_gtk(f: impl FnOnce() + Send + std::panic::UnwindSafe + 'static) {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            assert!(std::env::var_os("CI").is_none(), "no display in CI: run the tests under xvfb-run");
            eprintln!("no display: GTK test skipped");
            return;
        }
        gtk4::test_synced(f);
    }

    #[test]
    fn a_rebuilt_table_lets_go_of_its_old_rows() {
        with_gtk(|| {
            let (_root, page) = new_page(gosub_engine::default_settings());
            // The advanced view: every key, so every kind of editor.
            page.simple.set_active(false);
            let old: Vec<_> = page.rows.borrow().iter().map(|r| r.widget.downgrade()).collect();
            assert!(old.len() > 10);
            page.populate();
            let alive = old.iter().filter(|w| w.upgrade().is_some()).count();
            assert_eq!(alive, 0, "{alive} of {} old rows still alive", old.len());
        });
    }

    /// The advanced view on `config`, and a way to find a key's line in it.
    fn advanced(config: &Config) -> (Widget, Rc<Page>) {
        let (root, page) = new_page(config.clone());
        page.simple.set_active(false);
        (root, page)
    }

    fn line(page: &Page, key: &str) -> Row {
        let rows = page.rows.borrow();
        let row = rows.iter().find(|r| r.key == key).unwrap();
        Row {
            widget: row.widget.clone(),
            key: row.key.clone(),
            editor: row.editor.clone(),
            apply: row.apply.clone(),
        }
    }

    /// Every widget of type `T` under `widget`.
    fn all<T: IsA<Widget>>(widget: &Widget, out: &mut Vec<T>) {
        if let Some(found) = widget.downcast_ref::<T>() {
            out.push(found.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            all(&c, out);
            child = c.next_sibling();
        }
    }

    fn settle() {
        while glib::MainContext::default().iteration(false) {}
    }

    #[test]
    fn a_dns_mode_greys_out_the_editors_it_does_not_use() {
        with_gtk(|| {
            let config = gosub_engine::default_settings();
            let (_root, page) = advanced(&config);
            let live = |key: &str| line(&page, key).editor.get_sensitive();
            assert!(!live("dns.remote.doh.url") && !live("dns.remote.timeout") && !live("dns.remote.bootstrap"));
            assert!(live("dns.local.table") && live("dns.cache.max_entries"));

            assert!((line(&page, "dns.mode").apply)(&Setting::String("doh".into())));
            assert!(live("dns.remote.doh.url") && live("dns.remote.timeout") && live("dns.remote.bootstrap"));
            assert!(!live("dns.remote.dot.server") && !live("dns.remote.nameservers"));

            // A line built while the mode is on, and the list editor in the panel.
            page.populate();
            assert!(live("dns.remote.doh.url") && !live("dns.remote.nameservers"));
            page.list.select_row(Some(&line(&page, "dns.remote.nameservers").widget));
            let add = find_named(page.detail.upcast_ref(), LIST_ADD).unwrap();
            assert!(!add.is_sensitive());
            page.list.select_row(Some(&line(&page, "dns.remote.bootstrap").widget));
            let add = find_named(page.detail.upcast_ref(), LIST_ADD).unwrap();
            assert!(add.is_sensitive());
            settle();
        });
    }

    #[test]
    fn a_provider_fills_in_the_lines_it_sets() {
        with_gtk(|| {
            let config = gosub_engine::default_settings();
            let (_root, page) = advanced(&config);
            let buttons = || {
                let mut found: Vec<gtk4::Button> = Vec::new();
                all(page.detail.upcast_ref(), &mut found);
                found.retain(|b| b.label().is_some_and(|l| l == "Use" || l == "In use"));
                found
            };
            let mode = line(&page, "dns.mode");
            page.list.select_row(Some(&mode.widget));
            assert!(buttons().is_empty(), "system takes no provider");
            assert!((mode.apply)(&Setting::String("dot".into())));
            settle();
            assert!(buttons().iter().all(|b| b.label().unwrap() == "Use"), "none until one is picked");
            assert_eq!(buttons().len(), settings_dns::PROVIDERS.len());
            let mut policies: Vec<gtk4::LinkButton> = Vec::new();
            all(page.detail.upcast_ref(), &mut policies);
            let policies: Vec<_> = policies.iter().map(|l| l.uri().to_string()).collect();
            let expected: Vec<_> = settings_dns::PROVIDERS.iter().map(|p| p.privacy_policy).collect();
            assert_eq!(policies, expected);

            buttons()[1].emit_clicked();
            settle();
            let provider = &settings_dns::PROVIDERS[1];
            assert_eq!(settings_dns::chosen(&config), settings_dns::Chosen::Provider(provider));
            let entry = line(&page, "dns.remote.dot.server").editor.downcast::<gtk4::Entry>().unwrap();
            assert_eq!(entry.text(), config.get_string("dns.remote.dot.server"));
            assert_eq!(buttons()[1].label().unwrap(), "In use");
            assert_eq!(buttons()[0].label().unwrap(), "Use");
        });
    }

    #[test]
    fn a_provider_picked_with_its_lines_hidden_shows_as_in_use() {
        with_gtk(|| {
            for modified_only in [true, false] {
                let config = gosub_engine::default_settings();
                assert!(settings::set_text(&config, "dns.mode", "doh"));
                let (_root, page) = advanced(&config);
                if modified_only {
                    page.modified_only.set_active(true);
                } else {
                    page.search.set_text("dns.mode");
                }
                settle();
                page.populate();
                let keys = || page.rows.borrow().iter().map(|r| r.key.clone()).collect::<Vec<_>>();
                assert_eq!(keys(), ["dns.mode"]);
                page.list.select_row(Some(&line(&page, "dns.mode").widget));
                let labels = || {
                    let mut found: Vec<gtk4::Button> = Vec::new();
                    all(page.detail.upcast_ref(), &mut found);
                    found.retain(|b| b.label().is_some_and(|l| l == "Use" || l == "In use"));
                    found
                };
                labels()[1].emit_clicked();
                settle();
                let shown: Vec<_> = labels().iter().map(|b| b.label().unwrap().to_string()).collect();
                assert_eq!(shown, ["Use", "In use"]);
                assert_eq!(keys().len(), if modified_only { 4 } else { 1 });
            }
        });
    }

    #[test]
    fn a_refused_item_stays_marked_while_it_is_still_refused() {
        with_gtk(|| {
            let config = gosub_engine::default_settings();
            assert!(settings::set_text(&config, "dns.mode", "doh"));
            let (_root, page) = advanced(&config);
            let add = |key: &str| {
                page.list.select_row(Some(&line(&page, key).widget));
                let add = find_named(page.detail.upcast_ref(), LIST_ADD).unwrap();
                add.downcast::<gtk4::Entry>().unwrap()
            };
            let other = add("net.security.blocked_domains");
            other.set_text("a,b");
            other.emit_activate();
            assert!(other.has_css_class("error"));
            other.set_text("a,bc");
            assert!(other.has_css_class("error"));

            let dns = add("dns.remote.bootstrap");
            dns.set_text("dns.example");
            dns.set_text("192.0.2.1,x");
            assert!(dns.has_css_class("error") && dns.tooltip_text().is_some());
            dns.set_text("");
            assert!(!dns.has_css_class("error"));
            settle();
        });
    }

    #[test]
    fn a_wrong_dns_value_is_marked_while_it_is_typed() {
        with_gtk(|| {
            let config = gosub_engine::default_settings();
            assert!(settings::set_text(&config, "dns.mode", "doh"));
            let (_root, page) = advanced(&config);
            let entry = line(&page, "dns.remote.doh.url").editor.downcast::<gtk4::Entry>().unwrap();
            entry.set_text("http://dns.example/q");
            assert!(entry.has_css_class("error"));
            assert!(entry.tooltip_text().unwrap().contains("not an https URL"));
            entry.emit_activate();
            assert!(!config.is_overridden("dns.remote.doh.url"));
            entry.set_text("https://dns.example/q");
            assert!(!entry.has_css_class("error") && entry.tooltip_text().is_none());
            entry.emit_activate();
            assert_eq!(config.get_string("dns.remote.doh.url"), "https://dns.example/q");

            page.list.select_row(Some(&line(&page, "dns.remote.bootstrap").widget));
            let add = find_named(page.detail.upcast_ref(), LIST_ADD).unwrap();
            let add = add.downcast::<gtk4::Entry>().unwrap();
            add.set_text("dns.example");
            assert!(add.has_css_class("error"));
            add.set_text("192.0.2.1");
            assert!(!add.has_css_class("error"));
            settle();
        });
    }

    #[test]
    fn a_reset_under_modified_only_drops_the_key() {
        with_gtk(|| {
            let config = gosub_engine::default_settings();
            assert!(settings::set(&config, "net.http.max_redirects", Setting::UInt(3)));
            assert!(settings::set(&config, "useragent.fonts.scale", Setting::Float(1.5)));
            let (_root, page) = new_page(config);
            page.simple.set_active(false);
            page.modified_only.set_active(true);
            let keys = |page: &Page| page.rows.borrow().iter().map(|r| r.key.clone()).collect::<Vec<_>>();
            assert_eq!(keys(&page), ["net.http.max_redirects", "useragent.fonts.scale"]);
            assert!(page.count.text().starts_with("2 of "), "{}", page.count.text());

            let find = |key: &str| {
                page.rows
                    .borrow()
                    .iter()
                    .find(|r| r.key == key)
                    .map(|r| (r.widget.clone(), r.apply.clone()))
            };
            let (widget, apply) = find("net.http.max_redirects").unwrap();
            page.list.select_row(Some(&widget));
            assert!(apply(&Setting::UInt(20)), "the default");
            while glib::MainContext::default().iteration(false) {}
            assert_eq!(keys(&page), ["useragent.fonts.scale"]);
            assert!(page.count.text().starts_with("1 of "), "{}", page.count.text());
            assert_eq!(*page.selected.borrow(), None);

            // An unselected key goes too, and a change that stays modified keeps its line.
            let (_, apply) = find("useragent.fonts.scale").unwrap();
            assert!(apply(&Setting::Float(1.25)));
            while glib::MainContext::default().iteration(false) {}
            assert_eq!(keys(&page), ["useragent.fonts.scale"]);
            assert!(apply(&Setting::Float(1.0)));
            while glib::MainContext::default().iteration(false) {}
            assert!(keys(&page).is_empty());
            assert!(page.count.text().starts_with("0 of "), "{}", page.count.text());
        });
    }

    #[test]
    fn the_section_is_dimmed_and_the_match_underlined() {
        assert_eq!(
            key_markup("useragent.fonts.scale", ""),
            "<span alpha=\"60%\">useragent.fonts.</span>scale"
        );
        assert_eq!(
            key_markup("net.user_agent", "AGENT"),
            "<span alpha=\"60%\">net.</span>user_<u><b>agent</b></u>"
        );
        // A match across the section's end is cut in two, each piece marked.
        assert_eq!(
            key_markup("net.port", "t.p"),
            "<span alpha=\"60%\">ne</span><span alpha=\"60%\"><u><b>t.</b></u></span><u><b>p</b></u>ort"
        );
        assert_eq!(key_markup("net.port", "net.*"), "<span alpha=\"60%\">net.</span>port");
        assert_eq!(key_markup("plain", ""), "plain");
    }

    #[test]
    fn a_label_has_its_match_underlined() {
        assert_eq!(match_markup("Home page", "PAGE"), "Home <u><b>page</b></u>");
        assert_eq!(match_markup("A & B", ""), "A &amp; B");
        assert_eq!(match_markup("Home page", "net.*"), "Home page");
    }

    #[test]
    fn list_edits_keep_order_and_refuse_what_the_store_cannot_hold() {
        let items: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        let edit = |e| edit_list(&items, e);
        assert_eq!(edit(ListEdit::Add(" d ".into())).unwrap(), ["a", "b", "c", "d"]);
        assert_eq!(edit(ListEdit::Up(2)).unwrap(), ["a", "c", "b"]);
        assert_eq!(edit(ListEdit::Down(0)).unwrap(), ["b", "a", "c"]);
        assert_eq!(edit(ListEdit::Remove(1)).unwrap(), ["a", "c"]);
        assert_eq!(edit(ListEdit::Replace(0, "x".into())).unwrap(), ["x", "b", "c"]);
        assert_eq!(edit(ListEdit::Add("   ".into())), None);
        assert_eq!(edit(ListEdit::Add("x,y".into())), None);
        assert_eq!(edit(ListEdit::Up(0)), None);
        assert_eq!(edit(ListEdit::Down(2)), None);
        assert_eq!(edit(ListEdit::Remove(3)), None);
    }

    #[test]
    fn the_simple_view_is_the_user_agent_groups() {
        let config = gosub_engine::default_settings();
        let groups = simple_groups(settings::rows(&config, ""));
        let titles: Vec<&str> = groups.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(titles[0], "General");
        assert!(titles.iter().all(|t| *t == "General" || t.starts_with("User agent")), "{titles:?}");
        let keys: Vec<&str> = groups
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(|r| r.info.key.as_str()))
            .collect();
        assert!(keys.contains(&"useragent.fonts.default_size"));
        assert!(!keys.iter().any(|k| k.starts_with("net.") || k.starts_with("engine.")));
    }

    #[test]
    fn a_map_with_choices_is_no_list() {
        let config = gosub_engine::default_settings();
        assert!(is_list(&config.get_info("useragent.fonts.fallback_list").unwrap()));
        assert!(!is_list(&config.get_info("useragent.tab.close_button").unwrap()));
        assert_eq!(list_text(&Setting::Map(vec![])), "(empty)");
    }

    #[test]
    fn rows_group_by_section_in_first_seen_order() {
        let rows = vec![
            row("net.a", Setting::Bool(false), Setting::Bool(false)),
            row("useragent.fonts.scale", Setting::Float(1.0), Setting::Float(1.0)),
            row("net.http.b", Setting::Bool(false), Setting::Bool(false)),
        ];
        let groups: Vec<_> = sections(rows).into_iter().map(|(t, rows)| (t, rows.len())).collect();
        assert_eq!(groups, [("net".to_string(), 2), ("useragent.fonts".to_string(), 1)]);
    }

    #[test]
    fn modified_only_and_type_narrow_the_rows() {
        let rows = || {
            vec![
                row("a", Setting::Bool(false), Setting::Bool(true)),
                row("b", Setting::Bool(false), Setting::Bool(false)),
                row("c", Setting::UInt(1), Setting::UInt(2)),
            ]
        };
        let keys = |rows: Vec<SettingRow>| rows.into_iter().map(|r| r.info.key).collect::<Vec<_>>();
        assert_eq!(keys(visible(rows(), false, None)), ["a", "b", "c"]);
        assert_eq!(keys(visible(rows(), true, None)), ["a", "c"]);
        assert_eq!(keys(visible(rows(), false, Some("boolean"))), ["a", "b"]);
        assert_eq!(keys(visible(rows(), true, Some("unsigned"))), ["c"]);
    }
}
