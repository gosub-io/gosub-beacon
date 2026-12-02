//! `gosub://config` — an `about:config`-style editor for the engine's settings store.
//!
//! Shell-rendered (GTK widgets) because the engine cannot do forms yet. Settings come in
//! the groups and rows of `beacon_core::settings_layout`, several to a row where they
//! belong together. Each shows its label (the key under it), its type, an editor matched
//! to its type, kind and constraint (switch, dropdown, color button, spin button or
//! entry), its unit and its description. Edits go straight into the store; the title
//! turns bold once the value differs from the schema default, and a reset button restores
//! the default. Settings the engine reads once (the schema's `restart`) are marked, as a
//! change to them only shows after a restart.

use beacon_core::settings::{self, parse_color, parse_size, SettingKind, SettingRow};
use beacon_core::settings_layout;
use gosub_engine::{Config, Setting, SettingInfo};
use gtk4::prelude::*;
use gtk4::{gdk, glib, Widget};
use std::rc::Rc;

/// Build the config page for `config`. Rows are (re)built on every filter change so the
/// list always reflects the store.
pub fn build(config: Config) -> Widget {
    let page = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    page.set_hexpand(true);
    page.set_vexpand(true);
    page.add_css_class("config-page");

    // Header: title + search.
    let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    header.add_css_class("config-header");
    let title = gtk4::Label::new(Some("Advanced settings"));
    title.add_css_class("config-title");
    title.set_halign(gtk4::Align::Start);
    header.append(&title);
    let search = gtk4::SearchEntry::new();
    search.set_placeholder_text(Some("Filter settings"));
    search.set_hexpand(true);
    header.append(&search);
    page.append(&header);

    let notice = gtk4::Label::new(Some(
        "Changes apply to the running engine; settings marked \"restart\" take effect after a restart.",
    ));
    notice.add_css_class("config-notice");
    notice.set_halign(gtk4::Align::Start);
    notice.set_wrap(true);
    page.append(&notice);

    let groups = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .vexpand(true)
        .child(&groups)
        .build();
    page.append(&scroller);

    populate(&groups, &config, "");
    search.connect_search_changed({
        let groups = groups.clone();
        let config = config.clone();
        move |entry| populate(&groups, &config, entry.text().as_str())
    });

    page.upcast::<Widget>()
}

/// Rebuild the groups: every key when `filter` is empty, otherwise keys or labels
/// containing `filter` (case-insensitive substring; a `*` makes it a key pattern instead).
fn populate(groups: &gtk4::Box, config: &Config, filter: &str) {
    while let Some(child) = groups.first_child() {
        groups.remove(&child);
    }

    let arranged = settings_layout::arrange(settings::rows(config, filter));
    if arranged.is_empty() {
        let none = gtk4::Label::new(Some("No setting matches the filter."));
        none.add_css_class("config-notice");
        none.set_halign(gtk4::Align::Start);
        groups.append(&none);
    }
    for group in arranged {
        let heading = gtk4::Label::new(Some(&group.title));
        heading.add_css_class("config-group");
        heading.set_halign(gtk4::Align::Start);
        groups.append(&heading);

        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::None);
        list.add_css_class("config-list");
        for settings in group.rows {
            list.append(&build_row(config, settings));
        }
        groups.append(&list);
    }
}

/// How many settings sit side by side in a row of `n`: all of them up to three, four as a
/// 2x2 block, and more three to a line.
fn columns(n: usize) -> usize {
    match n {
        0..=3 => n,
        4 => 2,
        _ => 3,
    }
}

/// One row of the layout: its settings in a grid of equal columns.
fn build_row(config: &Config, settings: Vec<SettingRow>) -> gtk4::ListBoxRow {
    let row = gtk4::ListBoxRow::new();
    row.set_activatable(false);
    let grid = gtk4::Grid::new();
    grid.set_column_spacing(24);
    grid.set_row_spacing(12);
    grid.set_column_homogeneous(true);
    grid.add_css_class("config-row");

    let columns = columns(settings.len()).max(1);
    for (i, setting) in settings.into_iter().enumerate() {
        let cell = build_cell(config.clone(), setting);
        grid.attach(&cell, (i % columns) as i32, (i / columns) as i32, 1, 1);
    }

    row.set_child(Some(&grid));
    row
}

/// One setting: title (its label, or its key), key, restart marker, type, reset, then the
/// editor with its unit and the name of a special value, then the description and what the
/// chosen choice does.
fn build_cell(config: Config, row: SettingRow) -> Widget {
    let SettingRow { info, current } = row;
    let cell = gtk4::Grid::new();
    cell.set_column_spacing(8);
    cell.set_row_spacing(2);
    cell.set_valign(gtk4::Align::Start);
    cell.add_css_class("config-cell");

    let title = gtk4::Label::new(Some(info.label.as_deref().unwrap_or(&info.key)));
    title.set_halign(gtk4::Align::Start);
    title.set_hexpand(true);
    title.set_xalign(0.0);
    title.set_wrap(true);
    title.set_selectable(true);
    title.add_css_class(if info.label.is_some() { "config-name" } else { "config-key" });
    if current != info.default {
        title.add_css_class("modified");
    }
    cell.attach(&title, 0, 0, 1, 1);

    let badges = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    badges.set_valign(gtk4::Align::Center);
    if info.restart {
        let restart = gtk4::Label::new(Some("restart"));
        restart.add_css_class("config-restart");
        restart.set_tooltip_text(Some("Read once; a change takes effect after a restart"));
        badges.append(&restart);
    }
    let type_label = gtk4::Label::new(Some(info.kind.map_or_else(|| info.default.type_name(), SettingKind::name)));
    type_label.add_css_class("config-type");
    badges.append(&type_label);
    cell.attach(&badges, 1, 0, 1, 1);

    let reset = gtk4::Button::from_icon_name("edit-undo-symbolic");
    reset.set_has_frame(false);
    reset.set_tooltip_text(Some("Reset to default"));
    reset.set_sensitive(current != info.default);
    reset.add_css_class("config-reset");
    cell.attach(&reset, 2, 0, 1, 1);

    let mut line = 1;
    if info.label.is_some() {
        let key = gtk4::Label::new(Some(&info.key));
        key.set_halign(gtk4::Align::Start);
        key.set_xalign(0.0);
        key.set_wrap(true);
        key.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        key.set_selectable(true);
        key.add_css_class("config-key");
        key.add_css_class("under-name");
        cell.attach(&key, 0, line, 3, 1);
        line += 1;
    }

    let value_line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    value_line.add_css_class("config-value");
    cell.attach(&value_line, 0, line, 3, 1);
    line += 1;

    let desc = gtk4::Label::new(Some(&info.description));
    desc.set_halign(gtk4::Align::Start);
    desc.set_wrap(true);
    desc.set_xalign(0.0);
    desc.add_css_class("config-desc");
    cell.attach(&desc, 0, line, 3, 1);
    line += 1;

    // What the chosen value of an enum does, under the description; hidden when the
    // schema does not say.
    let choice = gtk4::Label::new(None);
    choice.set_halign(gtk4::Align::Start);
    choice.set_wrap(true);
    choice.set_xalign(0.0);
    choice.add_css_class("config-choice");
    cell.attach(&choice, 0, line, 3, 1);

    let special = gtk4::Label::new(None);
    special.add_css_class("config-special");
    let notes = {
        let info = info.clone();
        let special = special.clone();
        let choice = choice.clone();
        move |value: &Setting| {
            special.set_text(info.special_name(value).unwrap_or(""));
            let described = info.choice(&value.value_string()).and_then(|c| c.description.as_deref());
            choice.set_text(described.unwrap_or(""));
            choice.set_visible(described.is_some());
        }
    };
    notes(&current);

    // The value editor + the closure that pushes an edit into the store and updates the
    // cell's modified/reset state. Setting a value equal to the default removes the
    // override instead, so the persisted store only ever holds real customizations.
    let on_change: Rc<dyn Fn(Setting) -> bool> = Rc::new({
        let key = info.key.clone();
        let default = info.default.clone();
        let title = title.clone();
        let reset = reset.clone();
        move |value: Setting| {
            if !settings::set(&config, &key, value.clone()) {
                return false;
            }
            let modified = value != default;
            if modified {
                title.add_css_class("modified");
            } else {
                title.remove_css_class("modified");
            }
            reset.set_sensitive(modified);
            notes(&value);
            true
        }
    });

    let (editor, set_editor_value) = build_editor(&info, &current, on_change.clone());
    editor.set_valign(gtk4::Align::Center);
    value_line.append(&editor);
    if let Some(unit) = &info.unit {
        let unit = gtk4::Label::new(Some(unit));
        unit.add_css_class("config-unit");
        value_line.append(&unit);
    }
    value_line.append(&special);

    reset.connect_clicked({
        let default = info.default.clone();
        move |_| {
            set_editor_value(&default);
            on_change(default.clone());
        }
    });

    cell.upcast()
}

/// Pushes a value into an editor widget without firing its change handler (used by reset).
type EditorSetter = Box<dyn Fn(&Setting)>;

/// An editor widget for `info`'s type/kind/constraint, plus a setter that updates the
/// widget without triggering `on_change` (used by reset). `on_change` answers whether the
/// store took the value.
fn build_editor(info: &SettingInfo, current: &Setting, on_change: Rc<dyn Fn(Setting) -> bool>) -> (Widget, EditorSetter) {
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

    #[test]
    fn four_settings_make_a_square() {
        assert_eq!(columns(1), 1);
        assert_eq!(columns(3), 3);
        assert_eq!(columns(4), 2);
        assert_eq!(columns(6), 3);
    }
}
