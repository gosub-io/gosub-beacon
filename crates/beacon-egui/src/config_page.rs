//! `gosub://config` under egui: the engine's settings, editable.
//!
//! The engine's own page at that address is a read-only dump (it cannot do forms), so the
//! frontend draws this in its place, as GTK does with widgets. What an edit means -- text
//! typed by the key's schema, a default dropping the override, a value outside the key's
//! constraint refused -- is `beacon_core::settings`', not this file's.
//!
//! Settings come in the groups of `beacon_core::settings_layout`, one to a line: a phone
//! has no room for the rows the GTK page puts side by side.
//!
//! A switch for a boolean, a list for a key with fixed choices, a color button for a color,
//! and a text field for the rest. Numbers are typed rather than dragged: dragging a value is
//! no way to set a port on a phone. A byte size is typed with its unit (`10 MiB`). Some
//! settings are read once (the schema's `restart`), so a change to them only takes effect
//! after a restart, which their row says.

use std::collections::HashMap;

use beacon_core::settings::{self, parse_color, parse_size, SettingKind, SettingRow};
use beacon_core::settings_dns::{self, Provider};
use beacon_core::settings_layout::{self, Group};
use gosub_engine::{Config, Constraint, Setting};

/// Text sizes, in points. A phone needs them big enough to read and hit with a finger.
const TEXT: f32 = if cfg!(target_os = "android") { 16.0 } else { 13.0 };
const SMALL: f32 = if cfg!(target_os = "android") { 13.0 } else { 11.0 };
/// The height of a control, in points: a finger's width on a phone.
const CONTROL: f32 = if cfg!(target_os = "android") { 40.0 } else { 22.0 };

/// What a row asked for this frame.
enum Edit {
    Value(Setting),
    Text(String),
    Provider(&'static Provider),
    Reset,
}

/// The editor in one tab, for as long as the tab shows `gosub://config`.
pub struct ConfigView {
    config: Config,
    filter: String,
    /// The rows `filter` picks, in their groups, read again only when the filter or a value
    /// changes or the page comes back into view: reading
    /// them walks the whole store, which is no thing to do every frame.
    groups: Vec<Group>,
    /// What is being typed into a field, by key. It reaches the store when the field is left
    /// (Enter, a tap elsewhere), not on every key.
    drafts: HashMap<String, String>,
    /// The last edit the store would not take, shown rather than pretending it landed.
    refused: Option<String>,
    /// The frame this was last shown in. Shown again after a gap (another tab, another
    /// page), it reads the rows afresh: another tab's editor may have changed them.
    shown: u64,
    /// How tall the list was last frame. On a phone it shrinks as the keyboard slides in,
    /// and a field being typed into is scrolled back into view each time it does.
    visible: f32,
}

impl ConfigView {
    pub fn new(config: Config) -> Self {
        let groups = read(&config, "");
        Self {
            config,
            filter: String::new(),
            groups,
            drafts: HashMap::new(),
            refused: None,
            shown: 0,
            visible: 0.0,
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        let frame = ui.ctx().cumulative_frame_nr();
        if frame > self.shown + 1 {
            self.groups = read(&self.config, &self.filter);
        }
        self.shown = frame;
        ui.spacing_mut().interact_size.y = CONTROL;
        if cfg!(target_os = "android") {
            ui.spacing_mut().icon_width = 24.0;
            ui.spacing_mut().icon_width_inner = 14.0;
        }
        let mut edit = None;
        egui::Frame::default().inner_margin(egui::Margin::symmetric(16, 12)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Advanced settings").size(TEXT * 1.4).strong());
                ui.add_space(12.0);
                let filter = text_field(ui, &mut self.filter, "Filter settings", ui.available_width());
                if filter.changed() {
                    self.groups = read(&self.config, &self.filter);
                }
            });
            ui.label(
                egui::RichText::new("Changes apply to the running engine; settings marked \"restart\" take effect after a restart.")
                    .size(SMALL)
                    .weak(),
            );
            if let Some(refused) = &self.refused {
                ui.label(egui::RichText::new(refused).size(SMALL).color(ui.visuals().error_fg_color));
            }
            ui.add_space(8.0);

            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                let visible = ui.clip_rect().height();
                let resized = (visible - self.visible).abs() > 0.5;
                self.visible = visible;
                if self.groups.is_empty() {
                    ui.label(egui::RichText::new("No setting matches the filter.").size(TEXT).weak());
                }
                for group in &self.groups {
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new(&group.title).size(TEXT * 1.15).strong());
                    for row in group.rows.iter().flatten() {
                        ui.separator();
                        if let Some(asked) = show_row(ui, &self.config, row, &mut self.drafts, resized) {
                            edit = Some((row.info.key.clone(), asked));
                        }
                    }
                }
            });
        });

        if let Some((key, edit)) = edit {
            let problem = match &edit {
                Edit::Text(text) => settings::problem(&self.config, &key, text),
                _ => None,
            };
            let stored = match edit {
                Edit::Value(value) => settings::set(&self.config, &key, value),
                Edit::Text(text) => settings::set_text(&self.config, &key, &text),
                Edit::Provider(provider) => settings_dns::use_provider(&self.config, provider),
                Edit::Reset => settings::reset(&self.config, &key),
            };
            self.refused = (!stored).then(|| {
                let problem = problem.as_deref().unwrap_or("the value is not one it takes");
                format!("{key} was not changed: {problem}.")
            });
            self.groups = read(&self.config, &self.filter);
        }
    }
}

/// The settings `filter` picks, in their groups.
fn read(config: &Config, filter: &str) -> Vec<Group> {
    settings_layout::arrange(settings::rows(config, filter))
}

/// One setting: its label (or key) on a line of its own (bold once it differs from the
/// default), the key under a label, its type, the values it takes and its description
/// under that, then the editor and reset.
///
/// The key gets the whole width because it is the one thing that tells two rows apart:
/// `dns.cache.ttl.override.enabled` and `.seconds` cut short to fit beside a type and a
/// button read the same on a phone. `resized` says the list changed height since the last
/// frame, as it does while the phone's keyboard slides in over it.
///
/// The editor of a setting the chosen DNS mode does not use is greyed out, its value still
/// readable.
fn show_row(ui: &mut egui::Ui, config: &Config, row: &SettingRow, drafts: &mut HashMap<String, String>, resized: bool) -> Option<Edit> {
    let key = &row.info.key;
    let modified = row.is_modified();
    let unused = settings_dns::unused(config, key);
    let problem = drafts.get(key).and_then(|text| settings::problem(config, key, text));
    let mut edit = None;

    ui.horizontal_wrapped(|ui| {
        let text = egui::RichText::new(row.title()).size(TEXT);
        let text = if row.info.label.is_some() { text } else { text.monospace() };
        let text = if modified { text.strong() } else { text };
        ui.add(egui::Label::new(text).wrap());
        if row.needs_restart() {
            ui.label(egui::RichText::new("restart").size(SMALL).color(ui.visuals().warn_fg_color))
                .on_hover_text("Read once; a change takes effect after a restart");
        }
    });
    if row.info.label.is_some() {
        ui.add(egui::Label::new(egui::RichText::new(key).size(SMALL).monospace().weak()).wrap());
    }

    let mut about = row.type_name().to_string();
    if let Some(constraint) = row
        .constraint()
        .filter(|_| !matches!(row.info.constraint, Some(Constraint::Enum(_))) && row.info.kind.is_none())
    {
        about = format!("{about}, {constraint}");
    }
    // One label, so the description wraps on from the type like a line of text.
    let mut line = egui::text::LayoutJob::default();
    let (style, font, align) = (ui.style(), egui::FontSelection::Default, egui::Align::Center);
    egui::RichText::new(format!("{about}  "))
        .size(SMALL)
        .monospace()
        .weak()
        .append_to(&mut line, style, font.clone(), align);
    egui::RichText::new(&row.info.description)
        .size(SMALL)
        .weak()
        .append_to(&mut line, style, font, align);
    ui.add(egui::Label::new(line).wrap());

    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let reset = egui::Button::new(egui::RichText::new("Reset").size(SMALL));
            if ui.add_enabled(modified, reset).on_hover_text("Back to the default").clicked() {
                edit = Some(Edit::Reset);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                // A tap on Reset also takes the focus from the field, which then hands in
                // what was typed into it; the Reset is what was asked for.
                let editor = |ui: &mut egui::Ui| show_editor(ui, row, drafts, resized, problem.is_some());
                let asked = ui.add_enabled_ui(unused.is_none(), editor).inner;
                edit = edit.take().or(asked);
            });
        });
    });
    if let Some(problem) = &problem {
        let problem = egui::RichText::new(problem).size(SMALL).color(ui.visuals().error_fg_color);
        ui.add(egui::Label::new(problem).wrap());
    }
    if let Some(unused) = &unused {
        ui.add(egui::Label::new(egui::RichText::new(unused).size(SMALL).italics()).wrap());
    }
    if let Some(described) = row.choice_description(&row.current.value_string()) {
        ui.add(egui::Label::new(egui::RichText::new(described).size(SMALL).italics().weak()).wrap());
    }
    if key == settings_dns::MODE && settings_dns::takes_provider(config) {
        edit = edit.or(show_providers(ui, config));
    }
    edit
}

/// The DNS providers, each with what to know about it, and the one in use marked. None is
/// marked for a server typed by hand.
fn show_providers(ui: &mut egui::Ui, config: &Config) -> Option<Edit> {
    let chosen = settings_dns::chosen(config);
    let mut edit = None;
    let heading = match chosen {
        settings_dns::Chosen::Custom => "Provider (now a server of your own)",
        _ => "Provider",
    };
    ui.label(egui::RichText::new(heading).size(SMALL));
    for provider in settings_dns::PROVIDERS {
        let used = chosen == settings_dns::Chosen::Provider(provider);
        if ui.radio(used, egui::RichText::new(provider.name).size(TEXT)).clicked() && !used {
            edit = Some(Edit::Provider(provider));
        }
        ui.add(egui::Label::new(egui::RichText::new(provider.about).size(SMALL).weak()).wrap());
        ui.hyperlink_to(egui::RichText::new("Privacy policy").size(SMALL), provider.privacy_policy);
    }
    edit
}

/// The control that changes `row`'s value: a check box, a list of its choices, a color
/// button, or a field. A number's unit and the name of a special value (`off`) follow it.
/// `wrong` says the text being typed is no value the setting takes.
fn show_editor(ui: &mut egui::Ui, row: &SettingRow, drafts: &mut HashMap<String, String>, resized: bool, wrong: bool) -> Option<Edit> {
    let key = &row.info.key;
    let mut edit = None;
    match (&row.info.default, &row.info.constraint, row.info.kind) {
        (Setting::Bool(_), _, _) => {
            let mut on = row.current.to_bool();
            let label = egui::RichText::new(if on { "on" } else { "off" }).size(TEXT);
            if ui.checkbox(&mut on, label).changed() {
                edit = Some(Edit::Value(Setting::Bool(on)));
            }
        }
        (_, Some(Constraint::Enum(options)), _) => {
            let current = row.current.value_string();
            egui::ComboBox::from_id_salt(key)
                .selected_text(egui::RichText::new(row.choice_label(&current)).size(TEXT))
                .show_ui(ui, |ui| {
                    for option in options {
                        let label = egui::RichText::new(row.choice_label(option)).size(TEXT);
                        if ui.selectable_label(*option == current, label).clicked() && *option != current {
                            edit = Some(Edit::Text(option.clone()));
                        }
                    }
                });
        }
        (Setting::String(_), _, Some(SettingKind::Color)) => {
            let [r, g, b, a] = parse_color(&row.current.value_string()).unwrap_or([0, 0, 0, 255]);
            let mut color = egui::Color32::from_rgba_unmultiplied(r, g, b, a);
            let alpha = egui::color_picker::Alpha::OnlyBlend;
            if egui::color_picker::color_edit_button_srgba(ui, &mut color, alpha).changed() {
                let text = settings::color_text(color.to_srgba_unmultiplied());
                edit = Some(Edit::Value(Setting::String(text)));
            }
        }
        _ => {
            let shown = row.value_text();
            let mut text = drafts.get(key).cloned().unwrap_or_else(|| shown.clone());
            let width = ui.available_width().min(360.0);
            // Text that is no size is marked while it is typed; the store refuses it.
            let wrong = wrong || row.info.kind == Some(SettingKind::Size) && parse_size(&text).is_none();
            let field = text_field_marked(ui, &mut text, "", width, wrong);
            if field.lost_focus() {
                drafts.remove(key);
                if text != shown {
                    edit = Some(Edit::Text(text));
                }
            } else if field.has_focus() {
                drafts.insert(key.clone(), text);
                // Keep it above the keyboard, which covers the bottom half of a phone.
                if field.gained_focus() || resized {
                    field.scroll_to_me(Some(egui::Align::Center));
                }
            }
        }
    }
    if let Some(unit) = &row.info.unit {
        ui.label(egui::RichText::new(unit).size(SMALL).weak());
    }
    if let Some(name) = row.special_name() {
        ui.label(egui::RichText::new(name).size(SMALL).italics().weak());
    }
    edit
}

/// A one-line text field `width` wide, which raises the phone's keyboard while it has focus.
fn text_field(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32) -> egui::Response {
    text_field_marked(ui, text, hint, width, false)
}

/// [`text_field`], its text in the error color when `wrong`.
fn text_field_marked(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32, wrong: bool) -> egui::Response {
    let error = ui.visuals().error_fg_color;
    let field = ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(hint)
            .text_color_opt(wrong.then_some(error))
            .font(egui::FontId::proportional(TEXT))
            .desired_width(width)
            .min_size(egui::vec2(0.0, CONTROL))
            .vertical_align(egui::Align::Center),
    );
    #[cfg(target_os = "android")]
    crate::android::keyboard_for(&field);
    field
}
