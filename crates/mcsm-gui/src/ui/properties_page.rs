//! `server.properties` editor: a typed form driven by
//! [`mcsm_core::properties_catalog`], backed by the comment-preserving
//! [`mcsm_core::properties::Properties`] writer.

use adw::prelude::*;
use mcsm_core::ops::backup;
use mcsm_core::ops::level_dat::{self, WorldSettings};
use mcsm_core::ops::server::scope_active;
use mcsm_core::properties::Properties;
use mcsm_core::properties_catalog::{restart_required, FieldKind, CATALOG};
use mcsm_core::util::{read_to_string_opt, write_atomic};
use relm4::prelude::*;

use crate::context::Context;
use crate::ui::widgets::{world_header, world_list_group};

const DIFFICULTIES: [&str; 4] = ["peaceful", "easy", "normal", "hard"];

pub struct PropertiesPage {
    ctx: Context,
    /// The world being edited; `None` shows the list of worlds.
    selected: Option<String>,
    props: Option<Properties>,
    dirty: bool,
    status: String,
    /// World settings from `level.dat`, when the world has been generated.
    world: Option<WorldSettings>,
    world_level: String,
    /// The server is running, so `level.dat` must not be touched.
    world_locked: bool,
    /// The world has the no-cheat lock: its game-mode, difficulty and remote
    /// console settings are read-only here.
    cheat_locked: bool,
    /// Rows in the "World (level.dat)" group, so their sensitivity can be
    /// toggled when the server's running state is learned asynchronously.
    world_rows: Vec<gtk::Widget>,
    page: adw::PreferencesPage,
    groups: Vec<adw::PreferencesGroup>,
}

#[derive(Debug)]
pub enum PropertiesInput {
    Reload,
    Pick(String),
    Back,
    Set(String, String),
    Save,
    SetHardcore(bool),
    SetDifficulty(u8),
    SetLockDifficulty(bool),
    /// Async result of checking whether the server is running.
    WorldLocked(bool),
}

#[relm4::component(pub)]
impl Component for PropertiesPage {
    type Init = Context;
    type Input = PropertiesInput;
    type Output = ();
    type CommandOutput = ();

    view! {
        gtk::Box {
            set_orientation: gtk::Orientation::Vertical,

            #[local_ref]
            page -> adw::PreferencesPage {
                set_vexpand: true,
            },

            gtk::ActionBar {
                #[watch]
                set_visible: model.selected.is_some(),
                pack_start = &gtk::Label {
                    add_css_class: "dim-label",
                    #[watch]
                    set_label: &model.status,
                },
                pack_end = &gtk::Button {
                    set_label: "Save",
                    set_tooltip_text: Some("Write server.properties, preserving comments and key order"),
                    add_css_class: "suggested-action",
                    #[watch]
                    set_sensitive: model.dirty,
                    connect_clicked => PropertiesInput::Save,
                },
            },
        }
    }

    fn init(
        ctx: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let page = adw::PreferencesPage::new();
        let mut model = PropertiesPage {
            ctx,
            selected: None,
            props: None,
            dirty: false,
            status: String::new(),
            world: None,
            world_level: "world".to_string(),
            world_locked: true, // assume locked until the async check says otherwise
            cheat_locked: false,
            world_rows: Vec::new(),
            page: page.clone(),
            groups: Vec::new(),
        };
        model.reload(&sender);
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            PropertiesInput::Reload => self.reload(&sender),
            PropertiesInput::Pick(id) => {
                self.selected = Some(id);
                self.reload(&sender);
            }
            PropertiesInput::Back => {
                self.selected = None;
                self.reload(&sender);
            }
            PropertiesInput::Set(key, value) => {
                if let Some(props) = &mut self.props {
                    props.set(&key, &value);
                    self.dirty = true;
                    self.status = "Unsaved changes".to_string();
                }
            }
            PropertiesInput::Save => {
                let Some(props) = &self.props else { return };
                let path = self.paths().server_file("server.properties");
                match write_atomic(&path, props.render().as_bytes()) {
                    Ok(()) => {
                        self.dirty = false;
                        self.status = "Saved".to_string();
                    }
                    Err(e) => self.status = format!("Save failed: {e}"),
                }
            }
            PropertiesInput::SetHardcore(on) => {
                self.mutate_world(|w| w.hardcore = on);
            }
            PropertiesInput::SetDifficulty(level) => {
                self.mutate_world(|w| w.difficulty = level);
            }
            PropertiesInput::SetLockDifficulty(on) => {
                self.mutate_world(|w| w.difficulty_locked = on);
            }
            PropertiesInput::WorldLocked(locked) => {
                let locked = locked || self.cheat_locked;
                self.world_locked = locked;
                for row in &self.world_rows {
                    row.set_sensitive(!locked);
                }
            }
        }
    }
}

impl PropertiesPage {
    fn paths(&self) -> mcsm_core::Paths {
        match self.selected.as_ref().and_then(|id| self.ctx.instance(id)) {
            Some(inst) => self.ctx.paths_for(&inst),
            None => self.ctx.paths(),
        }
    }

    fn reload(&mut self, sender: &ComponentSender<Self>) {
        for group in self.groups.drain(..) {
            self.page.remove(&group);
        }
        self.world_rows.clear();
        self.dirty = false;
        // Drop any previously parsed file up front. Otherwise a failed re-read
        // below leaves the old `Properties` in place, and the form's rows —
        // which have already been torn down — no longer describe it; a later
        // Save would write stale content back over server.properties.
        self.props = None;

        if self
            .selected
            .as_ref()
            .is_some_and(|id| self.ctx.instance(id).is_none())
        {
            self.selected = None;
        }
        let Some(inst) = self.selected.as_ref().and_then(|id| self.ctx.instance(id)) else {
            let s = sender.clone();
            let list = world_list_group(
                &self.ctx,
                "Properties",
                "Pick a world to edit its server.properties and world settings.",
                move |id| s.input(PropertiesInput::Pick(id)),
            );
            self.page.add(&list);
            self.groups.push(list);
            self.status.clear();
            return;
        };
        let s = sender.clone();
        let header = world_header(&self.ctx, &inst, "properties", move || {
            s.input(PropertiesInput::Back)
        });
        self.page.add(&header);
        self.groups.push(header.clone());
        self.cheat_locked = self.ctx.cheat_lock(&inst).is_some();
        if self.cheat_locked {
            header.set_description(Some(
                "No-cheat lock: game mode, difficulty, hardcore, the map and remote consoles are \
                 frozen. Everything else can still be changed.",
            ));
        }

        // World settings from level.dat (hardcore etc.), if the world exists.
        self.world_level = backup::level_name(&self.paths());
        self.world = level_dat::read(&self.paths(), &self.world_level)
            .ok()
            .flatten();
        if self.world.is_some() {
            let group = self.build_world_group(sender);
            self.page.add(&group);
            self.groups.push(group);

            // Learn whether the server is running (rows stay disabled until then).
            // Only the active world can be running; any other is always free.
            let s = sender.clone();
            let flagged = self.ctx.world_running(&inst.id);
            let is_active = self.ctx.state.borrow().active_instance == inst.id;
            relm4::spawn(async move {
                let locked = flagged || (is_active && scope_active().await);
                s.input(PropertiesInput::WorldLocked(locked));
            });
        }

        let path = self.paths().server_file("server.properties");
        let text = match read_to_string_opt(&path) {
            Ok(Some(t)) => t,
            Ok(None) => {
                self.props = None;
                self.status =
                    "server.properties does not exist yet — it is created the first time the server runs.".to_string();
                let placeholder = adw::PreferencesGroup::new();
                placeholder.set_description(Some(&self.status));
                self.page.add(&placeholder);
                self.groups.push(placeholder);
                return;
            }
            Err(e) => {
                self.status = format!("Could not read server.properties: {e}");
                return;
            }
        };

        let props = Properties::parse(&text);
        let known = self.build_known_group(&props, sender);
        let other = self.build_other_group(&props, sender);
        self.page.add(&known);
        self.groups.push(known);
        if let Some(other) = other {
            self.page.add(&other);
            self.groups.push(other);
        }
        self.props = Some(props);
        self.status = "Loaded".to_string();
    }

    /// Apply a change to the world's `level.dat`. Refuses while the server runs.
    fn mutate_world(&mut self, change: impl FnOnce(&mut WorldSettings)) {
        if self.world_locked {
            self.status = "Stop the server before changing world settings.".to_string();
            return;
        }
        let Some(mut settings) = self.world else {
            return;
        };
        change(&mut settings);
        match level_dat::write(&self.paths(), &self.world_level, &settings) {
            Ok(()) => {
                self.world = Some(settings);
                self.status =
                    "Saved to level.dat — effective on the next server start.".to_string();
            }
            Err(e) => self.status = format!("level.dat write failed: {e}"),
        }
    }

    fn build_world_group(&mut self, sender: &ComponentSender<Self>) -> adw::PreferencesGroup {
        let w = self.world.unwrap_or(WorldSettings {
            hardcore: false,
            difficulty: 2,
            difficulty_locked: false,
        });
        let enabled = !self.world_locked;

        let group = adw::PreferencesGroup::new();
        group.set_title("World (level.dat)");
        group.set_description(Some(
            "Stored in the world itself, not server.properties. The server must be stopped to change these.",
        ));

        let hardcore = adw::SwitchRow::new();
        hardcore.set_title("Hardcore");
        hardcore.set_subtitle(
            "Spectator on death, difficulty forced to hard. server.properties cannot change this after the world exists.",
        );
        hardcore.set_active(w.hardcore);
        hardcore.set_sensitive(enabled);
        let s = sender.clone();
        hardcore
            .connect_active_notify(move |r| s.input(PropertiesInput::SetHardcore(r.is_active())));
        group.add(&hardcore);
        self.world_rows.push(hardcore.upcast::<gtk::Widget>());

        let difficulty = adw::ComboRow::new();
        difficulty.set_title("Difficulty (world)");
        difficulty.set_subtitle(
            "server.properties `difficulty` overrides this on start — keep them in sync.",
        );
        difficulty.set_model(Some(&gtk::StringList::new(&DIFFICULTIES)));
        difficulty.set_selected(u32::from(w.difficulty.min(3)));
        difficulty.set_sensitive(enabled);
        let s = sender.clone();
        difficulty.connect_selected_notify(move |r| {
            s.input(PropertiesInput::SetDifficulty(r.selected().min(3) as u8));
        });
        group.add(&difficulty);
        self.world_rows.push(difficulty.upcast::<gtk::Widget>());

        let lock = adw::SwitchRow::new();
        lock.set_title("Lock difficulty");
        lock.set_subtitle(
            "Players cannot change difficulty in-game. Not available in server.properties.",
        );
        lock.set_active(w.difficulty_locked);
        lock.set_sensitive(enabled);
        let s = sender.clone();
        lock.connect_active_notify(move |r| {
            s.input(PropertiesInput::SetLockDifficulty(r.is_active()));
        });
        group.add(&lock);
        self.world_rows.push(lock.upcast::<gtk::Widget>());

        group
    }

    fn build_known_group(
        &self,
        props: &Properties,
        sender: &ComponentSender<Self>,
    ) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::new();
        group.set_title("server.properties");

        for def in CATALOG {
            let current = props.get(def.key).unwrap_or(def.default).to_string();
            let key = def.key.to_string();
            let s = sender.clone();
            let help = if restart_required(def.key) {
                format!("{} · takes effect on the next server start", def.help)
            } else {
                def.help.to_string()
            };
            let help = help.as_str();

            match def.kind {
                FieldKind::Bool => {
                    let row = adw::SwitchRow::new();
                    row.set_title(def.label);
                    row.set_tooltip_text(Some(help));
                    row.set_active(current.eq_ignore_ascii_case("true"));
                    row.connect_active_notify(move |r| {
                        s.input(PropertiesInput::Set(
                            key.clone(),
                            if r.is_active() { "true" } else { "false" }.to_string(),
                        ));
                    });
                    self.guard(def.key, &row);
                    group.add(&row);
                }
                FieldKind::Int { min, max } => {
                    let row = adw::SpinRow::new(
                        Some(&gtk::Adjustment::new(
                            current.parse().unwrap_or(0.0),
                            min as f64,
                            max as f64,
                            1.0,
                            10.0,
                            0.0,
                        )),
                        1.0,
                        0,
                    );
                    row.set_title(def.label);
                    row.set_tooltip_text(Some(help));
                    row.connect_value_notify(move |r| {
                        s.input(PropertiesInput::Set(
                            key.clone(),
                            (r.value().round() as i64).to_string(),
                        ));
                    });
                    self.guard(def.key, &row);
                    group.add(&row);
                }
                FieldKind::Choice(options) => {
                    // Show exactly what the file says even if it is not one of the
                    // known options (older worlds carry values like `level-type=default`).
                    let mut opts: Vec<String> = options.iter().map(|s| (*s).to_string()).collect();
                    if !opts.contains(&current) {
                        opts.push(current.clone());
                    }
                    let refs: Vec<&str> = opts.iter().map(String::as_str).collect();
                    let row = adw::ComboRow::new();
                    row.set_title(def.label);
                    row.set_tooltip_text(Some(help));
                    row.set_model(Some(&gtk::StringList::new(&refs)));
                    if let Some(pos) = opts.iter().position(|o| *o == current) {
                        row.set_selected(pos as u32);
                    }
                    row.connect_selected_notify(move |r| {
                        if let Some(v) = opts.get(r.selected() as usize) {
                            s.input(PropertiesInput::Set(key.clone(), v.clone()));
                        }
                    });
                    self.guard(def.key, &row);
                    group.add(&row);
                }
                FieldKind::Text => {
                    let row = adw::EntryRow::new();
                    row.set_title(def.label);
                    row.set_tooltip_text(Some(help));
                    row.set_text(&current);
                    row.connect_changed(move |r| {
                        s.input(PropertiesInput::Set(key.clone(), r.text().to_string()));
                    });
                    self.guard(def.key, &row);
                    group.add(&row);
                }
            }
        }
        group
    }

    fn build_other_group(
        &self,
        props: &Properties,
        sender: &ComponentSender<Self>,
    ) -> Option<adw::PreferencesGroup> {
        let unknown: Vec<(String, String)> = props
            .iter()
            .filter(|(k, _)| mcsm_core::properties_catalog::PropDef::find(k).is_none())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if unknown.is_empty() {
            return None;
        }

        let group = adw::PreferencesGroup::new();
        group.set_title("Other keys");
        group.set_description(Some(
            "Keys not covered by the form above (mod configs, custom entries).",
        ));
        for (key, value) in unknown {
            let row = adw::EntryRow::new();
            row.set_title(&key);
            row.set_text(&value);
            self.guard(&key, &row);
            let s = sender.clone();
            let k = key.clone();
            row.connect_changed(move |r| {
                s.input(PropertiesInput::Set(k.clone(), r.text().to_string()));
            });
            group.add(&row);
        }
        Some(group)
    }

    /// Make a row read-only when the no-cheat lock freezes its key.
    fn guard(&self, key: &str, row: &impl IsA<gtk::Widget>) {
        if self.cheat_locked && mcsm_core::ops::cheat_lock::is_locked_key(key) {
            row.set_sensitive(false);
            row.set_tooltip_text(Some("Frozen by this world's no-cheat lock"));
        }
    }
}
