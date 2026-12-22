//! Mods: keep them updated (automatically or on demand, with rollback), search
//! Modrinth, install with dependencies, enable/disable, remove with undo.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use adw::prelude::*;
use mcsm_core::instance::{AutoUpdate, Channel, ModUpdatePolicy};
use mcsm_core::net::modrinth::{self, SearchHit, SearchParams, Version};
use mcsm_core::ops::backup;
use mcsm_core::ops::mods::{self, AutoUpdateOutcome, InstalledMod};
use mcsm_core::{Instance, Paths};
use relm4::prelude::*;

use crate::context::{Context, MODRINTH_LOADER};
use crate::ui::widgets::{arm_or_confirm, glib_escape, world_header, world_list_group};

const MODES: [(AutoUpdate, &str); 3] = [
    (AutoUpdate::Off, "Off — only when I click Check"),
    (AutoUpdate::Notify, "Check when this page opens"),
    (
        AutoUpdate::BeforeStart,
        "Update automatically before each start",
    ),
];
const CHANNELS: [(Channel, &str); 3] = [
    (Channel::Release, "Stable releases only"),
    (Channel::Beta, "Releases and betas"),
    (Channel::Alpha, "Everything, including alphas"),
];

pub struct ModsPage {
    ctx: Context,
    /// The world a running job (install, update, rollback) is changing.
    job: Option<String>,
    /// The world whose mods are shown; `None` shows the list of worlds.
    world: Option<String>,
    installed: Vec<InstalledMod>,
    results: Vec<SearchHit>,
    /// Matches with no build for the installed Minecraft version, shown below
    /// `results` (greyed, with the versions they do support) so a mod searched
    /// for by name never just silently fails to appear.
    unavailable: Vec<SearchHit>,
    /// sha512 of an installed jar -> the newer version available for it.
    updates: HashMap<String, Version>,
    busy: bool,
    status: String,
    filter: String,
    /// Worlds the automatic check already ran for this session.
    checked: HashSet<String>,
    /// Two-click delete: the jar name armed by the first click.
    pending_remove: Option<String>,
    /// The last removed jar, for Undo.
    last_removed: Option<PathBuf>,
    /// Memo of each jar's SHA-512 and `fabric.mod.json`, so the rescan that
    /// runs after every toggle, remove, install and page switch does not
    /// re-read every jar in `mods/` on the GTK main thread.
    scan_cache: mods::ScanCache,
    page: adw::PreferencesPage,
    groups: Vec<adw::PreferencesGroup>,
    /// Installed rows with their lowercase name, so filtering only toggles
    /// visibility and the filter box keeps focus while typing.
    rows: Vec<(String, adw::ActionRow)>,
}

#[derive(Debug)]
pub enum ModsInput {
    Reload,
    /// Open this world's mod list.
    Pick(String),
    /// Back to the list of worlds.
    Back,
    Search(String),
    /// `(installable, unavailable for this version)`.
    SearchDone(Result<(Vec<SearchHit>, Vec<SearchHit>), String>),
    Install(String),
    CheckUpdates,
    /// `(world, offers)`: the world the check ran for.
    UpdatesDone(String, Result<Vec<(String, Version)>, String>),
    ApplyUpdate(usize),
    UpdateAll,
    /// `(world, outcome)`: the world the update ran on.
    UpdateAllDone(String, Result<AutoUpdateOutcome, String>),
    /// A line for the status bar that is not the end of a job.
    Status(String),
    RollBack,
    SetMode(u32),
    SetChannel(u32),
    /// Never update this Modrinth project automatically.
    Pin(String),
    ClearPins,
    Filter(String),
    Toggle(usize, bool),
    Remove(usize),
    UndoRemove,
    OpenFolder,
    TaskDone(Result<String, String>),
}

#[relm4::component(pub)]
impl Component for ModsPage {
    type Init = Context;
    type Input = ModsInput;
    type Output = ();
    type CommandOutput = ModsInput;

    view! {
        gtk::Box {
            set_orientation: gtk::Orientation::Vertical,

            #[local_ref]
            page -> adw::PreferencesPage { set_vexpand: true },

            gtk::ActionBar {
                pack_start = &gtk::Label {
                    add_css_class: "dim-label",
                    set_wrap: true,
                    set_xalign: 0.0,
                    #[watch]
                    set_label: &model.status,
                },
                #[watch]
                set_visible: model.world.is_some(),
                pack_end = &gtk::Button {
                    set_label: "Undo remove",
                    #[watch]
                    set_visible: model.last_removed.is_some(),
                    connect_clicked => ModsInput::UndoRemove,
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
        let mut model = ModsPage {
            ctx,
            job: None,
            world: None,
            installed: Vec::new(),
            results: Vec::new(),
            unavailable: Vec::new(),
            updates: HashMap::new(),
            busy: false,
            status: String::new(),
            filter: String::new(),
            checked: HashSet::new(),
            pending_remove: None,
            last_removed: None,
            scan_cache: mods::ScanCache::default(),
            page: page.clone(),
            groups: Vec::new(),
            rows: Vec::new(),
        };
        model.rescan();
        model.rebuild(&sender);
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            ModsInput::Reload => {
                if self
                    .world
                    .as_ref()
                    .is_some_and(|id| self.ctx.instance(id).is_none())
                {
                    self.world = None;
                }
                self.rescan();
                self.rebuild(&sender);
                self.auto_check(&sender);
            }
            ModsInput::Pick(id) => {
                if self.world.as_ref() != Some(&id) {
                    self.updates.clear();
                    self.results.clear();
                    self.unavailable.clear();
                    self.last_removed = None;
                    self.pending_remove = None;
                    self.filter.clear();
                    self.status.clear();
                    self.scan_cache = mods::ScanCache::default();
                }
                self.world = Some(id);
                self.rescan();
                self.rebuild(&sender);
                self.auto_check(&sender);
            }
            ModsInput::Back => {
                self.world = None;
                self.rebuild(&sender);
            }
            ModsInput::Search(query) => {
                let Some((mc, _loader)) = self.versions() else {
                    self.status =
                        "Pick a Minecraft version for this world on the Worlds page first."
                            .to_string();
                    return;
                };
                if query.trim().is_empty() {
                    self.results.clear();
                    self.unavailable.clear();
                    self.rebuild(&sender);
                    return;
                }
                self.busy = true;
                self.status = format!("Searching Modrinth for “{query}”…");
                let modrinth = self.ctx.modrinth.clone();
                let params = SearchParams::new(query, mc.clone());
                let any_params = SearchParams {
                    any_version: true,
                    limit: 5,
                    ..params.clone()
                };
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let (scoped, any) = tokio::join!(
                                modrinth.search(&params),
                                modrinth.search(&any_params)
                            );
                            let r = scoped
                                .map(|res| {
                                    // The second search is only a hint; if it
                                    // fails, the real results still stand.
                                    let any = any.map(|a| a.hits).unwrap_or_default();
                                    let extra = modrinth::unavailable_hits(&res.hits, any, &mc, 5);
                                    (res.hits, extra)
                                })
                                .map_err(|e| e.to_string());
                            let _ = out.send(ModsInput::SearchDone(r));
                        })
                        .drop_on_shutdown()
                });
            }
            ModsInput::SearchDone(Ok((hits, unavailable))) => {
                self.busy = false;
                self.status = match unavailable.len() {
                    0 => format!("{} result(s)", hits.len()),
                    n => format!(
                        "{} result(s), {n} more with no build for your Minecraft version",
                        hits.len()
                    ),
                };
                self.results = hits;
                self.unavailable = unavailable;
                self.rebuild(&sender);
            }
            ModsInput::SearchDone(Err(e)) => {
                self.busy = false;
                self.status = format!("Search failed: {e}");
                self.rebuild(&sender);
            }
            ModsInput::Install(project_id) => {
                if self.refuse_while_running() {
                    self.rebuild(&sender);
                    return;
                }
                let Some((mc, _)) = self.versions() else {
                    return;
                };
                self.busy = true;
                self.start_job();
                self.status = "Resolving dependencies…".to_string();
                self.rebuild(&sender);
                let http = self.ctx.http.clone();
                let modrinth = self.ctx.modrinth.clone();
                let paths = self.paths();
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let result = mods::install_project(
                                &http,
                                &modrinth,
                                &paths,
                                &project_id,
                                &mc,
                                MODRINTH_LOADER,
                            )
                            .await;
                            let msg = result
                                .map(|r| {
                                    let mut s =
                                        format!("Installed {} file(s).", r.to_install.len());
                                    if !r.incompatible.is_empty() {
                                        s.push_str(&format!(
                                            " Warning: {} incompatible project(s) flagged.",
                                            r.incompatible.len()
                                        ));
                                    }
                                    s
                                })
                                .map_err(|e| e.to_string());
                            let _ = out.send(ModsInput::TaskDone(msg));
                        })
                        .drop_on_shutdown()
                });
            }
            ModsInput::CheckUpdates => {
                let Some((mc, _)) = self.versions() else {
                    return;
                };
                if self.installed.is_empty() {
                    self.status = "No mods installed.".to_string();
                    return;
                }
                self.busy = true;
                self.status = "Checking Modrinth for updates…".to_string();
                self.rebuild(&sender);
                let modrinth = self.ctx.modrinth.clone();
                let installed = self.installed.clone();
                let policy = self.policy();
                let world = self.current().id;
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let r = mods::check_updates(
                                &modrinth,
                                &installed,
                                &mc,
                                MODRINTH_LOADER,
                                &policy,
                            )
                            .await
                            .map(|m| m.into_iter().collect())
                            .map_err(|e| e.to_string());
                            let _ = out.send(ModsInput::UpdatesDone(world, r));
                        })
                        .drop_on_shutdown()
                });
            }
            ModsInput::UpdatesDone(world, _) if self.world.as_deref() != Some(world.as_str()) => {
                // Offers for a world the page no longer shows.
                self.busy = false;
                self.rebuild(&sender);
            }
            ModsInput::UpdatesDone(_, Ok(list)) => {
                self.busy = false;
                self.updates = list.into_iter().collect();
                self.status = match self.updates.len() {
                    0 => "All mods are up to date.".to_string(),
                    n => format!("{n} update(s) available."),
                };
                self.rebuild(&sender);
            }
            ModsInput::UpdatesDone(_, Err(e)) => {
                self.busy = false;
                self.status = format!("Update check failed: {e}");
                self.rebuild(&sender);
            }
            ModsInput::ApplyUpdate(idx) => {
                if self.refuse_while_running() {
                    return;
                }
                let Some(old) = self.installed.get(idx).cloned() else {
                    return;
                };
                let Some(new_version) = self.updates.get(&old.sha512).cloned() else {
                    return;
                };
                self.busy = true;
                self.start_job();
                self.status = format!("Updating {}…", old.display_name());
                self.rebuild(&sender);
                let http = self.ctx.http.clone();
                let paths = self.paths();
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let r = mods::update(&http, &paths, &old, &new_version).await;
                            let _ = out.send(ModsInput::TaskDone(
                                r.map(|()| "Updated.".to_string())
                                    .map_err(|e| e.to_string()),
                            ));
                        })
                        .drop_on_shutdown()
                });
            }
            ModsInput::UpdateAll => {
                if self.refuse_while_running() {
                    return;
                }
                let Some((mc, _)) = self.versions() else {
                    return;
                };
                self.busy = true;
                let world = self.start_job();
                self.status = "Backing up mods, then updating…".to_string();
                self.rebuild(&sender);
                let http = self.ctx.http.clone();
                let modrinth = self.ctx.modrinth.clone();
                let paths = self.paths();
                let backup_dir = self.ctx.backup_dir_for(&self.current());
                let policy = self.policy();
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let r = mods::check_and_update(
                                &http,
                                &modrinth,
                                &paths,
                                &backup_dir,
                                &mc,
                                MODRINTH_LOADER,
                                &policy,
                            )
                            .await
                            .map_err(|e| e.to_string());
                            let _ = out.send(ModsInput::UpdateAllDone(world, r));
                        })
                        .drop_on_shutdown()
                });
            }
            ModsInput::UpdateAllDone(world, result) => {
                self.busy = false;
                self.finish_job();
                match result {
                    Ok(outcome) => {
                        self.status = describe_outcome(&outcome);
                        if let Some(archive) = outcome.archive {
                            self.edit_policy_for(&world, |p| {
                                p.last_rollback = Some(archive.file_name)
                            });
                        }
                        self.updates.clear();
                    }
                    Err(e) => self.status = format!("Update failed: {e}"),
                }
                self.rescan();
                self.rebuild(&sender);
            }
            ModsInput::RollBack => {
                if self.refuse_while_running() {
                    return;
                }
                let Some(name) = self.policy().last_rollback else {
                    return;
                };
                let backup_dir = self.ctx.backup_dir_for(&self.current());
                let Some(entry) = backup::list(&backup_dir)
                    .unwrap_or_default()
                    .into_iter()
                    .find(|e| e.file_name == name)
                else {
                    self.status = format!("The archive {name} is gone from the backup folder.");
                    self.edit_policy(|p| p.last_rollback = None);
                    self.rebuild(&sender);
                    return;
                };
                self.busy = true;
                self.start_job();
                self.status = format!("Restoring mods from {name}…");
                self.rebuild(&sender);
                let paths = self.paths();
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let r = backup::restore_mods(&paths, &entry)
                                .await
                                .map(|()| format!("Mods restored from {}.", entry.file_name))
                                .map_err(|e| e.to_string());
                            let _ = out.send(ModsInput::TaskDone(r));
                        })
                        .drop_on_shutdown()
                });
                self.edit_policy(|p| p.last_rollback = None);
            }
            ModsInput::SetMode(i) => {
                if let Some((mode, _)) = MODES.get(i as usize) {
                    self.edit_policy(|p| p.mode = *mode);
                }
            }
            ModsInput::SetChannel(i) => {
                if let Some((channel, _)) = CHANNELS.get(i as usize) {
                    if self.policy().channel != *channel {
                        self.edit_policy(|p| p.channel = *channel);
                        self.updates.clear();
                        self.rebuild(&sender);
                    }
                }
            }
            ModsInput::Pin(project) => {
                self.edit_policy(|p| {
                    if !p.pinned.contains(&project) {
                        p.pinned.push(project.clone());
                    }
                });
                self.updates.retain(|_, v| v.project_id != project);
                self.status = "That mod will be skipped by updates.".to_string();
                self.rebuild(&sender);
            }
            ModsInput::ClearPins => {
                self.edit_policy(|p| p.pinned.clear());
                self.rebuild(&sender);
            }
            ModsInput::Filter(text) => {
                self.filter = text;
                self.apply_filter();
            }
            ModsInput::Toggle(idx, enabled) => {
                if self.refuse_while_running() {
                    self.rebuild(&sender);
                    return;
                }
                if let Some(m) = self.installed.get(idx) {
                    if let Err(e) = mods::set_enabled(m, enabled) {
                        self.status = format!("Toggle failed: {e}");
                    }
                }
                self.rescan();
                self.rebuild(&sender);
            }
            ModsInput::Remove(idx) => {
                if self.refuse_while_running() {
                    self.rebuild(&sender);
                    return;
                }
                let Some(m) = self.installed.get(idx).cloned() else {
                    return;
                };
                if !arm_or_confirm(&mut self.pending_remove, &m.jar_name) {
                    self.status = format!("Click remove again to take {} out.", m.display_name());
                    self.rebuild(&sender);
                    return;
                }
                match mods::remove_to_trash(&self.paths(), &m) {
                    Ok(trashed) => {
                        self.status = format!("Removed {}.", m.display_name());
                        self.last_removed = Some(trashed);
                    }
                    Err(e) => self.status = format!("Remove failed: {e}"),
                }
                self.rescan();
                self.rebuild(&sender);
            }
            ModsInput::UndoRemove => {
                if self.refuse_while_running() {
                    return;
                }
                if let Some(trashed) = self.last_removed.take() {
                    self.status = match mods::restore_from_trash(&self.paths(), &trashed) {
                        Ok(_) => "Put back.".to_string(),
                        Err(e) => format!("Undo failed: {e}"),
                    };
                }
                self.rescan();
                self.rebuild(&sender);
            }
            ModsInput::OpenFolder => {
                let mods_dir = self.paths().mods;
                let _ = std::fs::create_dir_all(&mods_dir);
                let s = sender.clone();
                crate::ui::widgets::open_folder(&mods_dir, move |e| {
                    s.input(ModsInput::Status(e));
                });
            }
            ModsInput::Status(line) => {
                self.status = line;
            }
            ModsInput::TaskDone(result) => {
                self.busy = false;
                self.finish_job();
                self.status = match result {
                    Ok(s) => s,
                    Err(e) => format!("Failed: {e}"),
                };
                self.rescan();
                self.rebuild(&sender);
            }
        }
    }

    fn update_cmd(
        &mut self,
        msg: Self::CommandOutput,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        self.update(msg, sender, root);
    }
}

impl ModsPage {
    /// The chosen world, or the active one while the list is showing.
    fn current(&self) -> Instance {
        self.world
            .as_ref()
            .and_then(|id| self.ctx.instance(id))
            .unwrap_or_else(|| self.ctx.state.borrow().active().clone())
    }

    fn paths(&self) -> Paths {
        self.ctx.paths_for(&self.current())
    }

    /// `(minecraft_version, loader_version)` of the chosen world.
    fn versions(&self) -> Option<(String, String)> {
        let w = self.current();
        Some((w.minecraft_version?, w.loader_version?))
    }

    fn policy(&self) -> ModUpdatePolicy {
        self.current().mod_updates
    }

    fn edit_policy(&self, f: impl FnOnce(&mut ModUpdatePolicy)) {
        self.edit_policy_for(&self.current().id, f);
    }

    fn edit_policy_for(&self, id: &str, f: impl FnOnce(&mut ModUpdatePolicy)) {
        if let Some(inst) = self
            .ctx
            .state
            .borrow_mut()
            .instances
            .iter_mut()
            .find(|i| i.id == id)
        {
            f(&mut inst.mod_updates);
        }
        let _ = self.ctx.save_state();
    }

    /// Check once per world per session when its policy asks for it.
    fn auto_check(&mut self, sender: &ComponentSender<Self>) {
        let Some(id) = self.world.clone() else { return };
        if self.policy().mode != AutoUpdate::Off && !self.busy && self.checked.insert(id) {
            sender.input(ModsInput::CheckUpdates);
        }
    }

    /// Jars are read lazily by a running JVM; swapping them underneath it can
    /// crash the server, and the change only takes effect on restart anyway.
    /// Mark the shown world as being changed. Returns its id.
    fn start_job(&mut self) -> String {
        let id = self.current().id;
        self.ctx.begin_job(&id);
        self.job = Some(id.clone());
        id
    }

    fn finish_job(&mut self) {
        if let Some(id) = self.job.take() {
            self.ctx.end_job(&id);
        }
    }

    fn refuse_while_running(&mut self) -> bool {
        if self.ctx.world_busy(&self.current().id) {
            self.status =
                "Stop this world's server and wait for any backup or change on it to finish first."
                    .into();
            true
        } else {
            false
        }
    }

    fn rescan(&mut self) {
        self.installed = mods::scan_cached(&self.paths(), &mut self.scan_cache).unwrap_or_default();
        // Drop update entries that no longer match an installed jar.
        let have: std::collections::HashSet<String> =
            self.installed.iter().map(|m| m.sha512.clone()).collect();
        self.updates.retain(|k, _| have.contains(k));
    }

    fn rebuild(&mut self, sender: &ComponentSender<Self>) {
        for group in self.groups.drain(..) {
            self.page.remove(&group);
        }
        self.rows.clear();

        let Some(id) = self.world.clone() else {
            let s = sender.clone();
            let list = world_list_group(
                &self.ctx,
                "Mods",
                "Pick a world to see and manage its mods. Every world has its own mod list.",
                move |id| s.input(ModsInput::Pick(id)),
            );
            self.page.add(&list);
            self.groups.push(list);
            return;
        };
        let Some(inst) = self.ctx.instance(&id) else {
            return;
        };
        let s = sender.clone();
        let header = world_header(&self.ctx, &inst, "mods", move || s.input(ModsInput::Back));
        self.page.add(&header);
        self.groups.push(header);

        if self.versions().is_none() {
            let g = adw::PreferencesGroup::new();
            g.set_title("No server installed in this world");
            g.set_description(Some(
                "Choose a Minecraft version for it on the Worlds page, then come back to add mods.",
            ));
            self.page.add(&g);
            self.groups.push(g);
            return;
        }

        self.add_updates_group(sender);
        self.add_installed_group(sender);
        self.add_search_group(sender);
    }

    fn add_updates_group(&mut self, sender: &ComponentSender<Self>) {
        let policy = self.policy();
        let group = adw::PreferencesGroup::new();
        group.set_title("Updates");
        group.set_description(Some(
            "Mods are backed up before every update, so you can roll back with one click.",
        ));

        let mode = adw::ComboRow::new();
        mode.set_title("Automatic updates");
        mode.set_model(Some(&gtk::StringList::new(&MODES.map(|m| m.1))));
        mode.set_selected(MODES.iter().position(|m| m.0 == policy.mode).unwrap_or(0) as u32);
        let s = sender.clone();
        mode.connect_selected_notify(move |r| s.input(ModsInput::SetMode(r.selected())));
        group.add(&mode);

        let channel = adw::ComboRow::new();
        channel.set_title("Update channel");
        channel.set_subtitle("Betas and alphas can break worlds; stable is safest");
        channel.set_model(Some(&gtk::StringList::new(&CHANNELS.map(|c| c.1))));
        channel.set_selected(
            CHANNELS
                .iter()
                .position(|c| c.0 == policy.channel)
                .unwrap_or(0) as u32,
        );
        let s = sender.clone();
        channel.connect_selected_notify(move |r| s.input(ModsInput::SetChannel(r.selected())));
        group.add(&channel);

        let row = adw::ActionRow::new();
        let wanted = self
            .installed
            .iter()
            .filter(|m| m.enabled && self.updates.contains_key(&m.sha512))
            .count();
        row.set_title(&match (self.updates.len(), wanted) {
            (0, _) => "No updates found yet".to_string(),
            (n, w) if w < n => format!("{n} update(s) available ({w} for enabled mods)"),
            (n, _) => format!("{n} update(s) available"),
        });
        let check = gtk::Button::with_label("Check now");
        check.set_valign(gtk::Align::Center);
        check.set_sensitive(!self.busy && !self.installed.is_empty());
        check.connect_clicked({
            let s = sender.clone();
            move |_| s.input(ModsInput::CheckUpdates)
        });
        row.add_suffix(&check);
        let all = gtk::Button::with_label("Update all");
        all.set_valign(gtk::Align::Center);
        all.add_css_class("suggested-action");
        all.set_tooltip_text(Some(
            "Back up mods/, then install every update for enabled mods",
        ));
        all.set_sensitive(!self.busy && wanted > 0);
        all.connect_clicked({
            let s = sender.clone();
            move |_| s.input(ModsInput::UpdateAll)
        });
        row.add_suffix(&all);
        group.add(&row);

        if let Some(name) = &policy.last_rollback {
            let undo = adw::ActionRow::new();
            undo.set_title("Undo the last update");
            undo.set_subtitle(&format!("Restores mods/ from {}", glib_escape(name)));
            let b = gtk::Button::with_label("Roll back");
            b.set_valign(gtk::Align::Center);
            b.add_css_class("destructive-action");
            b.set_sensitive(!self.busy);
            let s = sender.clone();
            b.connect_clicked(move |_| s.input(ModsInput::RollBack));
            undo.add_suffix(&b);
            group.add(&undo);
        }

        if !policy.pinned.is_empty() {
            let pins = adw::ActionRow::new();
            pins.set_title(&format!(
                "{} mod(s) skipped by updates",
                policy.pinned.len()
            ));
            let b = gtk::Button::with_label("Stop skipping");
            b.set_valign(gtk::Align::Center);
            b.add_css_class("flat");
            let s = sender.clone();
            b.connect_clicked(move |_| s.input(ModsInput::ClearPins));
            pins.add_suffix(&b);
            group.add(&pins);
        }

        self.page.add(&group);
        self.groups.push(group);
    }

    fn add_search_group(&mut self, sender: &ComponentSender<Self>) {
        let group = adw::PreferencesGroup::new();
        group.set_title("Add mods from Modrinth");
        group.set_description(Some(
            "Only server-side Fabric mods for this world's Minecraft version are shown. \
             Required dependencies are installed with them.",
        ));

        let search = adw::EntryRow::new();
        search.set_title("Search");
        let s = sender.clone();
        search.connect_entry_activated(move |r| s.input(ModsInput::Search(r.text().to_string())));
        let s2 = sender.clone();
        let search_clone = search.clone();
        let btn = gtk::Button::from_icon_name("system-search-symbolic");
        btn.set_valign(gtk::Align::Center);
        btn.add_css_class("flat");
        btn.connect_clicked(move |_| s2.input(ModsInput::Search(search_clone.text().to_string())));
        search.add_suffix(&btn);
        group.add(&search);

        for hit in &self.results {
            let row = adw::ActionRow::new();
            row.set_title(&glib_escape(&hit.title));
            row.set_subtitle(&glib_escape(&format!(
                "{}  ·  {} downloads",
                truncate(&hit.description, 100),
                hit.downloads
            )));
            let install = gtk::Button::with_label("Install");
            install.set_valign(gtk::Align::Center);
            install.add_css_class("suggested-action");
            install.set_sensitive(!self.busy);
            let s = sender.clone();
            let pid = hit.project_id.clone();
            install.connect_clicked(move |_| s.input(ModsInput::Install(pid.clone())));
            row.add_suffix(&install);
            group.add(&row);
        }

        let mc = self.versions().map(|(mc, _)| mc).unwrap_or_default();
        for hit in &self.unavailable {
            let row = adw::ActionRow::new();
            row.set_title(&glib_escape(&hit.title));
            let reason = hit
                .unavailable_reason(&mc)
                .unwrap_or_else(|| "Not available for your version".to_string());
            row.set_subtitle(&glib_escape(&reason));
            row.add_css_class("dim-label");
            let install = gtk::Button::with_label("Install");
            install.set_valign(gtk::Align::Center);
            install.set_sensitive(false);
            install.set_tooltip_text(Some(
                "Change this world's Minecraft version on the Worlds page to one this mod supports",
            ));
            row.add_suffix(&install);
            group.add(&row);
        }

        self.page.add(&group);
        self.groups.push(group);
    }

    fn add_installed_group(&mut self, sender: &ComponentSender<Self>) {
        let group = adw::PreferencesGroup::new();
        let enabled = self.installed.iter().filter(|m| m.enabled).count();
        group.set_title(&format!(
            "Installed ({} · {} enabled)",
            self.installed.len(),
            enabled
        ));
        let open = gtk::Button::from_icon_name("folder-symbolic");
        open.add_css_class("flat");
        open.set_tooltip_text(Some("Open this world's mods folder"));
        open.connect_clicked({
            let s = sender.clone();
            move |_| s.input(ModsInput::OpenFolder)
        });
        group.set_header_suffix(Some(&open));

        if self.installed.is_empty() {
            group.set_description(Some(
                "No mods yet. Add them from Modrinth below, or drop .jar files into the mods folder.",
            ));
        } else if self.installed.len() > 8 {
            let filter = adw::EntryRow::new();
            filter.set_title("Filter installed mods");
            filter.set_text(&self.filter);
            let s = sender.clone();
            filter.connect_changed(move |r| s.input(ModsInput::Filter(r.text().to_string())));
            group.add(&filter);
        }

        for (idx, m) in self.installed.iter().enumerate() {
            let row = adw::ActionRow::new();
            self.rows
                .push((m.display_name().to_lowercase(), row.clone()));
            row.set_title(&glib_escape(m.display_name()));
            let mut subtitle = m.version_label().unwrap_or("unknown version").to_string();
            if !m.enabled {
                subtitle.push_str("  ·  disabled");
            }
            let update = self.updates.get(&m.sha512);
            if let Some(update) = update {
                subtitle.push_str(&format!("  ·  update: {}", update.version_number));
                if update.version_type != "release" && !update.version_type.is_empty() {
                    subtitle.push_str(&format!(" ({})", update.version_type));
                }
            }
            row.set_subtitle(&glib_escape(&subtitle));

            if let Some(update) = update {
                let up = gtk::Button::with_label("Update");
                up.set_valign(gtk::Align::Center);
                up.add_css_class("suggested-action");
                up.set_sensitive(!self.busy);
                let s = sender.clone();
                up.connect_clicked(move |_| s.input(ModsInput::ApplyUpdate(idx)));
                row.add_suffix(&up);

                let skip = gtk::Button::from_icon_name("view-pin-symbolic");
                skip.set_valign(gtk::Align::Center);
                skip.add_css_class("flat");
                skip.set_tooltip_text(Some("Keep this version: skip it in future updates"));
                let s = sender.clone();
                let project = update.project_id.clone();
                skip.connect_clicked(move |_| s.input(ModsInput::Pin(project.clone())));
                row.add_suffix(&skip);
            }

            let toggle = gtk::Switch::new();
            toggle.set_valign(gtk::Align::Center);
            toggle.set_active(m.enabled);
            toggle.set_tooltip_text(Some("Enabled"));
            let s = sender.clone();
            toggle.connect_state_set(move |_, state| {
                s.input(ModsInput::Toggle(idx, state));
                gtk::glib::Propagation::Proceed
            });
            row.add_suffix(&toggle);

            let armed = self.pending_remove.as_deref() == Some(m.jar_name.as_str());
            let del = if armed {
                let b = gtk::Button::with_label("Remove");
                b.add_css_class("destructive-action");
                b
            } else {
                let b = gtk::Button::from_icon_name("user-trash-symbolic");
                b.add_css_class("flat");
                b.set_tooltip_text(Some("Remove (you can undo)"));
                b
            };
            del.set_valign(gtk::Align::Center);
            let s = sender.clone();
            del.connect_clicked(move |_| s.input(ModsInput::Remove(idx)));
            row.add_suffix(&del);

            group.add(&row);
        }

        self.page.add(&group);
        self.groups.push(group);
        self.apply_filter();
    }

    fn apply_filter(&self) {
        let needle = self.filter.trim().to_lowercase();
        for (name, row) in &self.rows {
            row.set_visible(needle.is_empty() || name.contains(&needle));
        }
    }
}

/// One status line for an "Update all" or automatic update.
pub fn describe_outcome(outcome: &AutoUpdateOutcome) -> String {
    if outcome.archive.is_none() {
        return "All mods are up to date.".to_string();
    }
    let r = &outcome.report;
    let mut s = r.summary();
    for (name, why) in r.failed.iter().take(3) {
        s.push_str(&format!(" {name}: {why}."));
    }
    s
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}
