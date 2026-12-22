//! Worlds: every server instance, each with its own world, version, mods and
//! settings. The list switches the world the Start button runs and creates
//! new ones; a world's own page renames it, changes its Minecraft version
//! (moving its mods along) and deletes it.

use adw::prelude::*;
use mcsm_core::instance::{self, Instance};
use mcsm_core::ops::backup;
use mcsm_core::ops::install::InstallPlan;
use mcsm_core::ops::instance::{CopyFrom, NewWorld};
use mcsm_core::ops::mods;
use mcsm_core::ops::version::{self, ChangeReport, ModPlan, VersionChange};
use mcsm_core::Paths;
use relm4::prelude::*;

use crate::context::{Context, MODRINTH_LOADER};
use crate::ui::versions::{load_meta, string_list, Meta};
use crate::ui::widgets::{arm_or_confirm, glib_escape, world_header, world_summary};

const GAMEMODES: [(&str, &str); 3] = [
    ("survival", "Survival"),
    ("creative", "Creative"),
    ("adventure", "Adventure"),
];
const DIFFICULTIES: [(&str, &str); 4] = [
    ("peaceful", "Peaceful"),
    ("easy", "Easy"),
    ("normal", "Normal"),
    ("hard", "Hard"),
];

pub struct WorldsPage {
    ctx: Context,
    busy: bool,
    status: String,
    meta: Option<Meta>,
    /// The world whose own page is open; `None` shows the list.
    open: Option<String>,
    /// Two-click delete: the instance id armed by the first click.
    pending_delete: Option<String>,
    /// The world whose map a running "New world" copy is reading.
    copy_source: Option<String>,
    form: Form,
    detail: Detail,
    page: adw::PreferencesPage,
    groups: Vec<adw::PreferencesGroup>,
}

/// The "New world" form, kept across rebuilds.
#[derive(Debug, Clone)]
struct Form {
    name: String,
    /// 0 = empty; n = copy of `instances[n - 1]`.
    source: u32,
    /// `None` = the same version as the source (or the active world).
    version: Option<String>,
    copy_mods: bool,
    copy_settings: bool,
    copy_world: bool,
    gamemode: u32,
    difficulty: u32,
    hardcore: bool,
    seed: String,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            name: String::new(),
            source: 0,
            version: None,
            copy_mods: true,
            copy_settings: true,
            copy_world: false,
            gamemode: 0,
            difficulty: 2,
            hardcore: false,
            seed: String::new(),
        }
    }
}

/// The open world's page.
#[derive(Debug, Clone, Default)]
struct Detail {
    rename: String,
    mc: Option<String>,
    loader: Option<String>,
    preview: Option<Preview>,
}

/// What a version change would do, shown before it runs.
#[derive(Debug, Clone)]
pub struct Preview {
    to: String,
    loader: String,
    plan: ModPlan,
    older: bool,
    has_map: bool,
    fresh_map: bool,
}

#[derive(Debug)]
pub enum WorldsInput {
    Reload,
    MetaLoaded(Result<Meta, String>),
    Open(String),
    Back,
    Switch(String),
    Delete(String),
    DeleteDone(String, Result<String, String>),
    FormName(String),
    FormSource(u32),
    FormVersion(u32),
    FormCopyMods(bool),
    FormCopySettings(bool),
    FormCopyWorld(bool),
    FormGamemode(u32),
    FormDifficulty(u32),
    FormHardcore(bool),
    FormSeed(String),
    Create,
    /// `(instance, folder was created, outcome)`; the outcome carries the
    /// Java requirement of the installed version.
    CreateDone(Instance, bool, Result<Option<u32>, String>),
    Progress(String),
    RenameText(String),
    Rename,
    Snapshots(bool),
    DetailVersion(u32),
    DetailLoader(u32),
    Preview,
    PreviewDone(Result<Preview, String>),
    FreshMap(bool),
    CancelPreview,
    ApplyVersion,
    ApplyDone(String, Preview, String, Result<ChangeReport, String>),
    /// Open the warning for this world's no-cheat lock.
    AskLock(String),
    /// The warning was confirmed.
    LockConfirmed(String),
}

#[derive(Debug)]
pub enum WorldsOutput {
    /// The active world changed; every page should reload.
    Switched,
    /// Names, versions or the list changed; refresh labels.
    Changed,
}

#[relm4::component(pub)]
impl Component for WorldsPage {
    type Init = Context;
    type Input = WorldsInput;
    type Output = WorldsOutput;
    type CommandOutput = WorldsInput;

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
            },
        }
    }

    fn init(
        ctx: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let page = adw::PreferencesPage::new();
        let mut model = WorldsPage {
            ctx,
            busy: false,
            status: String::new(),
            meta: None,
            open: None,
            pending_delete: None,
            copy_source: None,
            form: Form::default(),
            detail: Detail::default(),
            page: page.clone(),
            groups: Vec::new(),
        };
        model.rebuild(&sender);
        let http = model.ctx.http.clone();
        sender.oneshot_command(async move { WorldsInput::MetaLoaded(load_meta(&http).await) });
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            WorldsInput::Reload => {
                if self
                    .open
                    .as_ref()
                    .is_some_and(|id| self.ctx.instance(id).is_none())
                {
                    self.open = None;
                }
                self.rebuild(&sender);
            }
            WorldsInput::MetaLoaded(result) => {
                match result {
                    Ok(meta) => self.meta = Some(meta),
                    Err(e) => {
                        self.status = format!("Could not load the Minecraft version list: {e}")
                    }
                }
                self.rebuild(&sender);
            }
            WorldsInput::Open(id) => {
                let Some(inst) = self.ctx.instance(&id) else {
                    return;
                };
                self.detail = Detail {
                    rename: inst.name.clone(),
                    mc: inst.minecraft_version.clone(),
                    loader: inst.loader_version.clone(),
                    preview: None,
                };
                self.open = Some(id);
                self.pending_delete = None;
                self.rebuild(&sender);
            }
            WorldsInput::Back => {
                self.open = None;
                self.rebuild(&sender);
            }
            WorldsInput::Switch(id) => {
                let current = self.ctx.state.borrow().active_instance.clone();
                if self.ctx.world_busy(&current) || self.ctx.has_job(&id) {
                    self.status =
                        "Wait until the server is stopped and no backup or change is running."
                            .into();
                    return;
                }
                let name = {
                    let mut st = self.ctx.state.borrow_mut();
                    st.active_instance = id;
                    st.active().name.clone()
                };
                self.save();
                self.status = format!("The Start button now runs “{name}”.");
                self.rebuild(&sender);
                let _ = sender.output(WorldsOutput::Switched);
            }
            WorldsInput::Delete(id) => self.delete(id, &sender),
            WorldsInput::DeleteDone(id, result) => {
                self.busy = false;
                self.ctx.end_job(&id);
                match result {
                    Ok(note) => {
                        self.ctx.state.borrow_mut().instances.retain(|i| i.id != id);
                        self.save();
                        self.status = note;
                        self.form.source = 0;
                        self.open = None;
                        let _ = sender.output(WorldsOutput::Changed);
                    }
                    Err(e) => self.status = format!("Not deleted: {e}"),
                }
                self.rebuild(&sender);
            }
            WorldsInput::FormName(t) => self.form.name = t,
            WorldsInput::FormSeed(t) => self.form.seed = t,
            WorldsInput::FormSource(i) => {
                if self.form.source != i {
                    self.form.source = i;
                    self.form.version = None;
                    self.rebuild(&sender);
                }
            }
            WorldsInput::FormVersion(i) => {
                self.form.version = self.version_choices().get(i as usize).cloned();
            }
            WorldsInput::FormCopyMods(b) => self.form.copy_mods = b,
            WorldsInput::FormCopySettings(b) => self.form.copy_settings = b,
            WorldsInput::FormCopyWorld(b) => {
                if self.form.copy_world != b {
                    self.form.copy_world = b;
                    self.rebuild(&sender);
                }
            }
            WorldsInput::FormGamemode(i) => self.form.gamemode = i,
            WorldsInput::FormDifficulty(i) => self.form.difficulty = i,
            WorldsInput::FormHardcore(b) => {
                if self.form.hardcore != b {
                    self.form.hardcore = b;
                    self.rebuild(&sender);
                }
            }
            WorldsInput::Create => self.create(&sender),
            WorldsInput::CreateDone(mut inst, created, result) => {
                self.busy = false;
                if let Some(src) = self.copy_source.take() {
                    self.ctx.end_job(&src);
                }
                if created {
                    let name = inst.name.clone();
                    match &result {
                        Ok(java) => inst.java_min = *java,
                        Err(_) => {
                            // The folder exists but has no working server:
                            // keep it listed so a version can be picked.
                            inst.minecraft_version = None;
                            inst.loader_version = None;
                            inst.installer_version = None;
                        }
                    }
                    let current = self.ctx.state.borrow().active_instance.clone();
                    let switch = !self.ctx.world_busy(&current);
                    {
                        let mut st = self.ctx.state.borrow_mut();
                        if switch {
                            st.active_instance = inst.id.clone();
                        }
                        st.instances.push(inst);
                    }
                    self.save();
                    self.form = Form::default();
                    self.status = match (&result, switch) {
                        (Err(e), _) => format!(
                            "Created “{name}”, but installing its server failed: {e}. Open it and pick a version to retry."
                        ),
                        (Ok(_), true) => format!("Created “{name}”; the Start button now runs it."),
                        (Ok(_), false) => {
                            format!("Created “{name}”. Stop the server to switch to it.")
                        }
                    };
                    let _ = sender.output(if switch {
                        WorldsOutput::Switched
                    } else {
                        WorldsOutput::Changed
                    });
                } else if let Err(e) = result {
                    self.status = format!("Could not create the world: {e}");
                }
                self.rebuild(&sender);
            }
            WorldsInput::Progress(line) => self.status = line,
            WorldsInput::RenameText(t) => self.detail.rename = t,
            WorldsInput::Rename => {
                let Some(id) = self.open.clone() else { return };
                match instance::check_name(&self.detail.rename) {
                    Ok(name) => {
                        let name = name.to_string();
                        if let Some(i) = self
                            .ctx
                            .state
                            .borrow_mut()
                            .instances
                            .iter_mut()
                            .find(|i| i.id == id)
                        {
                            i.name = name.clone();
                        }
                        self.save();
                        self.status = format!("Renamed to “{name}”.");
                        let _ = sender.output(WorldsOutput::Changed);
                    }
                    Err(e) => self.status = e.to_string(),
                }
                self.rebuild(&sender);
            }
            WorldsInput::Snapshots(on) => {
                self.ctx.state.borrow_mut().allow_snapshots = on;
                self.save();
                self.rebuild(&sender);
            }
            WorldsInput::DetailVersion(i) => {
                self.detail.mc = self.version_choices().get(i as usize).cloned();
                self.detail.preview = None;
                self.rebuild(&sender);
            }
            WorldsInput::DetailLoader(i) => {
                let inst = self.open.as_ref().and_then(|id| self.ctx.instance(id));
                if let Some(inst) = inst {
                    self.detail.loader = self.loader_choices(&inst).get(i as usize).cloned();
                }
                self.detail.preview = None;
                self.rebuild(&sender);
            }
            WorldsInput::Preview => self.preview(&sender),
            WorldsInput::PreviewDone(result) => {
                self.busy = false;
                match result {
                    Ok(p) => {
                        self.status.clear();
                        self.detail.preview = Some(p);
                    }
                    Err(e) => self.status = format!("Could not check the mods: {e}"),
                }
                self.rebuild(&sender);
            }
            WorldsInput::FreshMap(on) => {
                if let Some(p) = &mut self.detail.preview {
                    p.fresh_map = on;
                }
            }
            WorldsInput::CancelPreview => {
                self.detail.preview = None;
                self.rebuild(&sender);
            }
            WorldsInput::ApplyVersion => self.apply_version(&sender),
            WorldsInput::AskLock(id) => self.ask_lock(id, &sender),
            WorldsInput::LockConfirmed(id) => {
                let Some(inst) = self.ctx.instance(&id) else {
                    return;
                };
                if self.ctx.world_busy(&id) {
                    self.status = "Stop this world's server first, then turn the lock on.".into();
                    return;
                }
                let since = mcsm_core::util::local_timestamp();
                match mcsm_core::ops::cheat_lock::lock(&self.ctx.paths_for(&inst), &since) {
                    Ok(lock) => {
                        if let Some(i) = self
                            .ctx
                            .state
                            .borrow_mut()
                            .instances
                            .iter_mut()
                            .find(|i| i.id == id)
                        {
                            i.cheat_lock = Some(lock);
                        }
                        self.save();
                        self.status = format!(
                            "“{}” now has the no-cheat lock. Operators and cheat commands are blocked for good.",
                            inst.name
                        );
                        let _ = sender.output(WorldsOutput::Changed);
                    }
                    Err(e) => self.status = format!("The lock could not be set: {e}"),
                }
                self.rebuild(&sender);
            }
            WorldsInput::ApplyDone(id, preview, installer, result) => {
                self.busy = false;
                self.ctx.end_job(&id);
                match result {
                    Ok(report) => {
                        if let Some(i) = self.ctx.state.borrow_mut().instances.iter_mut().find(|i| i.id == id) {
                            i.minecraft_version = Some(preview.to.clone());
                            i.loader_version = Some(preview.loader.clone());
                            i.installer_version = Some(installer);
                            i.java_min = report.java_min;
                            i.mod_updates.last_rollback =
                                report.archives.iter().find(|a| a.contains("mods-")).cloned();
                        }
                        self.save();
                        self.status = report.summary(&preview.to);
                        self.detail.preview = None;
                        self.detail.mc = Some(preview.to);
                        let _ = sender.output(WorldsOutput::Changed);
                    }
                    Err(e) => self.status = format!("Version change failed: {e}. Nothing was lost: the backups taken first are on the Backups page."),
                }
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

/// Archive the world and mods into the instance's own backup folder, then
/// remove its directory. The archives stay, so a delete can be undone by
/// creating a world and restoring them on the Backups page.
async fn backup_then_delete(
    base: &Paths,
    paths: &Paths,
    backup_dir: &std::path::Path,
    inst: &Instance,
) -> Result<String, String> {
    let kept = backup::create_all(paths, backup_dir)
        .await
        .map_err(|e| format!("backup failed, so nothing was deleted: {e}"))?
        .len();
    mcsm_core::ops::instance::delete_dir(base, inst).map_err(|e| e.to_string())?;
    Ok(if kept == 0 {
        format!("Deleted “{}”.", inst.name)
    } else {
        format!(
            "Deleted “{}”. Its backups are kept in {}.",
            inst.name,
            backup_dir.display()
        )
    })
}

impl WorldsPage {
    fn save(&mut self) {
        if let Err(e) = self.ctx.save_state() {
            self.status = format!("Could not save settings: {e}");
        }
    }

    fn version_choices(&self) -> Vec<String> {
        let snapshots = self.ctx.state.borrow().allow_snapshots;
        self.meta
            .as_ref()
            .map(|m| m.choices(snapshots))
            .unwrap_or_default()
    }

    /// Stable loaders, plus the world's own loader when it is not among them
    /// (an older or pre-release build), so the picker shows what is installed.
    fn loader_choices(&self, inst: &Instance) -> Vec<String> {
        let mut out = self
            .meta
            .as_ref()
            .map(|m| m.loaders.clone())
            .unwrap_or_default();
        if let Some(current) = &inst.loader_version {
            if !out.contains(current) {
                out.insert(0, current.clone());
            }
        }
        out
    }

    fn ask_lock(&mut self, id: String, sender: &ComponentSender<Self>) {
        let Some(inst) = self.ctx.instance(&id) else {
            return;
        };
        if self.ctx.world_busy(&id) {
            self.status = "Stop this world's server first, then turn the lock on.".into();
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some(&format!("Block operator permissions in “{}”?", inst.name)),
            Some(LOCK_WARNING),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("lock", "Block forever");
        dialog.set_response_appearance("lock", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.set_response_enabled("lock", false);
        let understood =
            gtk::CheckButton::with_label("I understand this cannot be undone in the app");
        let d = dialog.clone();
        understood.connect_toggled(move |c| d.set_response_enabled("lock", c.is_active()));
        dialog.set_extra_child(Some(&understood));
        let s = sender.clone();
        dialog.connect_response(None, move |_, response| {
            if response == "lock" {
                s.input(WorldsInput::LockConfirmed(id.clone()));
            }
        });
        dialog.present(Some(&self.page));
    }

    fn delete(&mut self, id: String, sender: &ComponentSender<Self>) {
        let Some(inst) = self.ctx.instance(&id) else {
            return;
        };
        if inst.id == self.ctx.state.borrow().active_instance || inst.is_original() {
            return;
        }
        if self.ctx.has_job(&id) {
            self.status = "Wait for the change running on this world to finish.".into();
            return;
        }
        if !arm_or_confirm(&mut self.pending_delete, &id) {
            self.status = format!(
                "Click Delete again to remove “{}”. Its world and mods are backed up first.",
                inst.name
            );
            self.rebuild(sender);
            return;
        }
        self.busy = true;
        self.ctx.begin_job(&inst.id);
        self.status = format!("Backing up “{}” before deleting…", inst.name);
        self.rebuild(sender);
        let base = self.ctx.base_paths().clone();
        let paths = self.ctx.paths_for(&inst);
        let backup_dir = self.ctx.backup_dir_for(&inst);
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let r = backup_then_delete(&base, &paths, &backup_dir, &inst).await;
                    let _ = out.send(WorldsInput::DeleteDone(inst.id.clone(), r));
                })
                .drop_on_shutdown()
        });
    }

    fn create(&mut self, sender: &ComponentSender<Self>) {
        let name = match instance::check_name(&self.form.name) {
            Ok(n) => n.to_string(),
            Err(e) => {
                self.status = e.to_string();
                return;
            }
        };
        let (mut inst, source, template, eula) = {
            let st = self.ctx.state.borrow();
            let id = instance::unique_id(&name, st.instances.iter().map(|i| i.id.as_str()));
            let source = (self.form.source as usize)
                .checked_sub(1)
                .and_then(|i| st.instances.get(i))
                .cloned();
            let template = source.clone().unwrap_or_else(|| st.active().clone());
            (Instance::new(id, name), source, template, st.eula_accepted)
        };
        if let Some(src) = &source {
            if self.form.copy_world && self.ctx.world_busy(&src.id) {
                self.status = "Stop the server before copying its world.".into();
                return;
            }
            inst.mod_updates = src.mod_updates.clone();
            inst.mod_updates.last_rollback = None;
            // A copy of a locked map is the same game: it stays locked.
            if self.form.copy_world {
                inst.cheat_lock = self.ctx.cheat_lock(src);
            }
        }

        // The version: the one picked, else the template's.
        let target = self
            .form
            .version
            .clone()
            .or_else(|| template.minecraft_version.clone());
        let same_as_template = template.installed() && target == template.minecraft_version;
        let install = match (&target, same_as_template) {
            (_, true) => {
                inst.minecraft_version = template.minecraft_version.clone();
                inst.loader_version = template.loader_version.clone();
                inst.installer_version = template.installer_version.clone();
                inst.java_min = template.java_min;
                None
            }
            (Some(mc), false) => {
                let Some(meta) = &self.meta else {
                    self.status =
                        "The version list has not loaded yet; try again in a moment.".into();
                    return;
                };
                let loader = template
                    .loader_version
                    .clone()
                    .or_else(|| meta.loaders.first().cloned());
                let Some(loader) = loader else {
                    self.status = "No Fabric loader is available.".into();
                    return;
                };
                inst.minecraft_version = Some(mc.clone());
                inst.loader_version = Some(loader.clone());
                inst.installer_version = Some(meta.installer.clone());
                let older = template
                    .minecraft_version
                    .as_deref()
                    .is_some_and(|from| version::is_older(&meta.order(), from, mc));
                Some((
                    InstallPlan {
                        minecraft_version: mc.clone(),
                        loader_version: loader,
                        installer_version: meta.installer.clone(),
                        accept_eula: eula,
                    },
                    template.minecraft_version.clone(),
                    older,
                ))
            }
            (None, false) => None,
        };
        let jars_from = same_as_template.then(|| self.ctx.paths_for(&template));
        let copy = source.as_ref().map(|s| CopyFrom {
            source: self.ctx.paths_for(s),
            mods: self.form.copy_mods,
            settings: self.form.copy_settings,
            world: self.form.copy_world,
        });
        let world = NewWorld {
            gamemode: GAMEMODES[self.form.gamemode as usize % GAMEMODES.len()]
                .0
                .into(),
            difficulty: DIFFICULTIES[self.form.difficulty as usize % DIFFICULTIES.len()]
                .0
                .into(),
            hardcore: self.form.hardcore,
            seed: self.form.seed.clone(),
        };
        let copied_world = self.form.copy_world && source.is_some();

        self.busy = true;
        if let (true, Some(src)) = (self.form.copy_world, &source) {
            self.ctx.begin_job(&src.id);
            self.copy_source = Some(src.id.clone());
        }
        self.status = format!("Creating “{}”…", inst.name);
        self.rebuild(sender);
        let base = self.ctx.base_paths().clone();
        let paths = self.ctx.paths_for(&inst);
        let http = self.ctx.http.clone();
        let modrinth = self.ctx.modrinth.clone();
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let created = mcsm_core::ops::instance::create(
                        &base,
                        &inst,
                        jars_from.as_ref(),
                        copy.as_ref(),
                        &world,
                        eula,
                    )
                    .await;
                    if let Err(e) = created {
                        let _ = out.send(WorldsInput::CreateDone(inst, false, Err(e.to_string())));
                        return;
                    }
                    if let Some(lock) = &inst.cheat_lock {
                        if let Err(e) = mcsm_core::ops::cheat_lock::enforce(&paths, lock) {
                            let _ =
                                out.send(WorldsInput::CreateDone(inst, true, Err(e.to_string())));
                            return;
                        }
                    }
                    let result = match install {
                        None => Ok(inst.java_min),
                        Some((plan, from, older)) => {
                            let progress = out.clone();
                            async {
                                let installed = mods::scan(&paths)?;
                                let mod_plan = version::plan_mods(
                                    &modrinth,
                                    &installed,
                                    &plan.minecraft_version,
                                    MODRINTH_LOADER,
                                )
                                .await?;
                                let change = VersionChange {
                                    plan,
                                    from,
                                    fresh_map: copied_world && older,
                                    mods: mod_plan,
                                    backup: false,
                                };
                                let report = version::change_version(
                                    &http,
                                    &modrinth,
                                    &paths,
                                    &paths.backups,
                                    &change,
                                    |line| {
                                        let _ = progress.send(WorldsInput::Progress(line));
                                    },
                                )
                                .await?;
                                Ok::<_, mcsm_core::Error>(report.java_min)
                            }
                            .await
                            .map_err(|e| e.to_string())
                        }
                    };
                    let _ = out.send(WorldsInput::CreateDone(inst, true, result));
                })
                .drop_on_shutdown()
        });
    }

    fn preview(&mut self, sender: &ComponentSender<Self>) {
        let Some(id) = self.open.clone() else { return };
        let Some(inst) = self.ctx.instance(&id) else {
            return;
        };
        let (Some(to), Some(meta)) = (self.detail.mc.clone(), self.meta.clone()) else {
            return;
        };
        let loader = self
            .detail
            .loader
            .clone()
            .or_else(|| inst.loader_version.clone())
            .or_else(|| meta.loaders.first().cloned());
        let Some(loader) = loader else { return };
        let older = inst
            .minecraft_version
            .as_deref()
            .is_some_and(|from| version::is_older(&meta.order(), from, &to));
        let paths = self.ctx.paths_for(&inst);
        let has_map = paths.server.join(backup::level_name(&paths)).is_dir();
        self.busy = true;
        self.status = "Checking which mods have a build for that version…".into();
        self.rebuild(sender);
        let modrinth = self.ctx.modrinth.clone();
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let r = async {
                        let installed = mods::scan(&paths)?;
                        version::plan_mods(&modrinth, &installed, &to, MODRINTH_LOADER).await
                    }
                    .await
                    .map(|plan| Preview {
                        to,
                        loader,
                        plan,
                        older,
                        has_map,
                        fresh_map: older && has_map,
                    })
                    .map_err(|e| e.to_string());
                    let _ = out.send(WorldsInput::PreviewDone(r));
                })
                .drop_on_shutdown()
        });
    }

    fn apply_version(&mut self, sender: &ComponentSender<Self>) {
        let Some(id) = self.open.clone() else { return };
        let Some(inst) = self.ctx.instance(&id) else {
            return;
        };
        let Some(preview) = self.detail.preview.clone() else {
            return;
        };
        let Some(meta) = self.meta.clone() else {
            return;
        };
        if self.ctx.world_busy(&id) {
            self.status = "Stop this world's server before changing its version.".into();
            return;
        }
        let change = VersionChange {
            plan: InstallPlan {
                minecraft_version: preview.to.clone(),
                loader_version: preview.loader.clone(),
                installer_version: meta.installer.clone(),
                accept_eula: self.ctx.state.borrow().eula_accepted,
            },
            from: inst.minecraft_version.clone(),
            fresh_map: preview.fresh_map,
            mods: preview.plan.clone(),
            backup: true,
        };
        self.busy = true;
        self.ctx.begin_job(&id);
        self.status = format!("Changing “{}” to Minecraft {}…", inst.name, preview.to);
        self.rebuild(sender);
        let paths = self.ctx.paths_for(&inst);
        let backup_dir = self.ctx.backup_dir_for(&inst);
        let http = self.ctx.http.clone();
        let modrinth = self.ctx.modrinth.clone();
        let installer = meta.installer;
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let progress = out.clone();
                    let r = version::change_version(
                        &http,
                        &modrinth,
                        &paths,
                        &backup_dir,
                        &change,
                        |line| {
                            let _ = progress.send(WorldsInput::Progress(line));
                        },
                    )
                    .await
                    .map_err(|e| e.to_string());
                    let _ = out.send(WorldsInput::ApplyDone(id, preview, installer, r));
                })
                .drop_on_shutdown()
        });
    }

    fn rebuild(&mut self, sender: &ComponentSender<Self>) {
        for g in self.groups.drain(..) {
            self.page.remove(&g);
        }
        let open = self.open.clone().and_then(|id| self.ctx.instance(&id));
        match open {
            Some(inst) => self.add_detail(&inst, sender),
            None => {
                self.add_list(sender);
                self.add_create(sender);
            }
        }
    }

    fn push(&mut self, group: adw::PreferencesGroup) {
        self.page.add(&group);
        self.groups.push(group);
    }

    fn add_list(&mut self, sender: &ComponentSender<Self>) {
        let st = self.ctx.state.borrow();
        let running = self.ctx.running.get();
        let group = adw::PreferencesGroup::new();
        group.set_title("Your worlds");
        group.set_description(Some(
            "Each world has its own Minecraft version, mods, settings, player lists and backups. \
             Click one to rename it, change its version or delete it. The highlighted world is \
             the one the Start button runs.",
        ));

        for inst in &st.instances {
            let active = inst.id == st.active_instance;
            let row = adw::ActionRow::new();
            row.set_title(&glib_escape(&inst.name));
            row.set_subtitle(&glib_escape(&world_summary(&self.ctx, inst)));
            row.set_activatable(true);
            let s = sender.clone();
            let id = inst.id.clone();
            row.connect_activated(move |_| s.input(WorldsInput::Open(id.clone())));

            if active {
                row.add_prefix(&gtk::Image::from_icon_name("object-select-symbolic"));
                let tag = gtk::Label::new(Some(if running { "Running" } else { "Runs on Start" }));
                tag.add_css_class("accent");
                tag.set_valign(gtk::Align::Center);
                row.add_suffix(&tag);
            } else {
                row.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));
                let switch = gtk::Button::with_label("Run this one");
                switch.set_valign(gtk::Align::Center);
                switch.set_sensitive(!running && !self.busy);
                switch.set_tooltip_text(Some(if running {
                    "Stop the server first"
                } else {
                    "Make this the world the Start button runs"
                }));
                let s = sender.clone();
                let id = inst.id.clone();
                switch.connect_clicked(move |_| s.input(WorldsInput::Switch(id.clone())));
                row.add_suffix(&switch);
            }
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            group.add(&row);
        }
        drop(st);
        self.push(group);
    }

    fn version_row(&self, title: &str, selected: Option<&str>) -> adw::ComboRow {
        let row = adw::ComboRow::new();
        row.set_title(title);
        let choices = self.version_choices();
        if choices.is_empty() {
            row.set_subtitle("Loading the version list…");
            row.set_sensitive(false);
        }
        row.set_model(Some(&string_list(&choices)));
        if let Some(i) = selected.and_then(|v| choices.iter().position(|c| c == v)) {
            row.set_selected(i as u32);
        }
        enable_search(&row);
        row
    }

    fn add_detail(&mut self, inst: &Instance, sender: &ComponentSender<Self>) {
        let running = self.ctx.world_running(&inst.id);
        let s = sender.clone();
        let header = world_header(&self.ctx, inst, "world", move || s.input(WorldsInput::Back));
        self.push(header);

        // Name and run.
        let group = adw::PreferencesGroup::new();
        let entry = adw::EntryRow::new();
        entry.set_title("Name");
        entry.set_text(&self.detail.rename);
        entry.set_show_apply_button(true);
        let s = sender.clone();
        entry.connect_changed(move |r| s.input(WorldsInput::RenameText(r.text().to_string())));
        let s = sender.clone();
        entry.connect_apply(move |_| s.input(WorldsInput::Rename));
        group.add(&entry);
        if inst.id != self.ctx.state.borrow().active_instance {
            let row = adw::ActionRow::new();
            row.set_title("Run this world");
            row.set_subtitle("Make it the world the Start button runs");
            let b = gtk::Button::with_label("Run this one");
            b.set_valign(gtk::Align::Center);
            b.set_sensitive(!self.ctx.running.get() && !self.busy);
            let s = sender.clone();
            let id = inst.id.clone();
            b.connect_clicked(move |_| s.input(WorldsInput::Switch(id.clone())));
            row.add_suffix(&b);
            group.add(&row);
        }
        self.push(group);

        // Version.
        let group = adw::PreferencesGroup::new();
        group.set_title("Minecraft version");
        group.set_description(Some(&match &inst.minecraft_version {
            Some(mc) => format!(
                "Now on {mc} with Fabric {}{}. Changing it backs up the world and mods first, \
                 moves every mod to its build for the new version and turns off mods that have none.",
                inst.loader_version.as_deref().unwrap_or("?"),
                inst.java_min.map(|j| format!(" (needs Java {j}+)")).unwrap_or_default()
            ),
            None => "No server installed yet: pick a version and press Install.".to_string(),
        }));
        let version = self.version_row("Version", self.detail.mc.as_deref());
        let s = sender.clone();
        version.connect_selected_notify(move |r| s.input(WorldsInput::DetailVersion(r.selected())));
        group.add(&version);

        if self.meta.is_some() {
            let loader = adw::ComboRow::new();
            loader.set_title("Fabric loader");
            loader.set_subtitle("The newest stable loader works for every version");
            let loaders = self.loader_choices(inst);
            loader.set_model(Some(&string_list(&loaders)));
            let current = self
                .detail
                .loader
                .as_deref()
                .or(inst.loader_version.as_deref());
            if let Some(i) = current.and_then(|l| loaders.iter().position(|c| c == l)) {
                loader.set_selected(i as u32);
            }
            let s = sender.clone();
            loader
                .connect_selected_notify(move |r| s.input(WorldsInput::DetailLoader(r.selected())));
            group.add(&loader);
        }

        let snaps = adw::SwitchRow::new();
        snaps.set_title("Show snapshots");
        snaps.set_active(self.ctx.state.borrow().allow_snapshots);
        let s = sender.clone();
        snaps.connect_active_notify(move |r| s.input(WorldsInput::Snapshots(r.is_active())));
        group.add(&snaps);

        let same = self.detail.mc.is_some()
            && self.detail.mc == inst.minecraft_version
            && self
                .detail
                .loader
                .as_ref()
                .is_none_or(|l| Some(l) == inst.loader_version.as_ref());
        match &self.detail.preview {
            None => {
                let row = adw::ActionRow::new();
                row.set_title(if inst.installed() {
                    "Change version"
                } else {
                    "Install"
                });
                row.set_subtitle(if same {
                    "Pick a different version above"
                } else {
                    "Shows what happens to the mods before anything changes"
                });
                let b = gtk::Button::with_label("Check");
                b.set_valign(gtk::Align::Center);
                b.add_css_class("suggested-action");
                b.set_sensitive(!self.busy && !same && self.detail.mc.is_some() && !running);
                if running {
                    row.set_subtitle("Stop this world's server first");
                }
                let s = sender.clone();
                b.connect_clicked(move |_| s.input(WorldsInput::Preview));
                row.add_suffix(&b);
                group.add(&row);
            }
            Some(p) => {
                let row = adw::ActionRow::new();
                row.set_title(&format!("Change to Minecraft {}", p.to));
                row.set_subtitle(&glib_escape(&p.plan.summary()));
                row.set_subtitle_lines(0);
                group.add(&row);
                if p.older && p.has_map {
                    let fresh = adw::SwitchRow::new();
                    fresh.set_title("Start a fresh map");
                    fresh.set_subtitle(
                        "Recommended when going to an older version: a map saved by a newer \
                         version can fail to load or lose chunks. The old map is kept in the \
                         world folder, not deleted.",
                    );
                    fresh.set_active(p.fresh_map);
                    let s = sender.clone();
                    fresh.connect_active_notify(move |r| {
                        s.input(WorldsInput::FreshMap(r.is_active()))
                    });
                    group.add(&fresh);
                } else if p.has_map {
                    let note = adw::ActionRow::new();
                    note.set_title("The map is upgraded");
                    note.set_subtitle("After the first start it cannot be opened by the older version again; the backup can.");
                    group.add(&note);
                }
                let buttons = adw::ActionRow::new();
                let cancel = gtk::Button::with_label("Cancel");
                cancel.set_valign(gtk::Align::Center);
                let s = sender.clone();
                cancel.connect_clicked(move |_| s.input(WorldsInput::CancelPreview));
                let go = gtk::Button::with_label(&format!("Change to {}", p.to));
                go.set_valign(gtk::Align::Center);
                go.add_css_class("suggested-action");
                go.set_sensitive(!self.busy && !running);
                let s = sender.clone();
                go.connect_clicked(move |_| s.input(WorldsInput::ApplyVersion));
                buttons.add_suffix(&cancel);
                buttons.add_suffix(&go);
                group.add(&buttons);
            }
        }
        self.push(group);

        // No-cheat lock.
        let group = adw::PreferencesGroup::new();
        group.set_title("No-cheat lock");
        let row = adw::ActionRow::new();
        match self.ctx.cheat_lock(inst) {
            Some(lock) => {
                row.set_title("Operator permissions are blocked for good");
                row.set_subtitle(&format!(
                    "Since {}. No operators, no game-changing console commands, game mode and \
                     difficulty frozen. Checked again before every start.",
                    lock.since.replace('_', " ")
                ));
                row.add_prefix(&gtk::Image::from_icon_name("changes-prevent-symbolic"));
            }
            None => {
                row.set_title("Block operator permissions");
                row.set_subtitle(
                    "For when you know you would cheat once things get hard. One click, and it \
                     can never be turned off in the app.",
                );
                let b = gtk::Button::with_label("Block…");
                b.add_css_class("destructive-action");
                b.set_valign(gtk::Align::Center);
                b.set_sensitive(!self.busy && !running);
                if running {
                    row.set_subtitle("Stop this world's server first");
                }
                let s = sender.clone();
                let id = inst.id.clone();
                b.connect_clicked(move |_| s.input(WorldsInput::AskLock(id.clone())));
                row.add_suffix(&b);
            }
        }
        group.add(&row);
        self.push(group);

        // Delete.
        if !inst.is_original() {
            let group = adw::PreferencesGroup::new();
            let row = adw::ActionRow::new();
            row.set_title("Delete this world");
            let active = inst.id == self.ctx.state.borrow().active_instance;
            row.set_subtitle(if active {
                "Make another world the one that runs on Start first"
            } else {
                "Its world and mods are backed up first, so it can be restored"
            });
            let armed = self.pending_delete.as_deref() == Some(inst.id.as_str());
            let b = gtk::Button::with_label(if armed {
                "Click again to delete"
            } else {
                "Delete"
            });
            b.add_css_class("destructive-action");
            b.set_valign(gtk::Align::Center);
            b.set_sensitive(!self.busy && !active);
            let s = sender.clone();
            let id = inst.id.clone();
            b.connect_clicked(move |_| s.input(WorldsInput::Delete(id.clone())));
            row.add_suffix(&b);
            group.add(&row);
            self.push(group);
        }
    }

    fn add_create(&mut self, sender: &ComponentSender<Self>) {
        let st = self.ctx.state.borrow();
        let group = adw::PreferencesGroup::new();
        group.set_title("New world");
        group.set_description(Some(
            "Start an empty world, or copy an existing one — for example the same mods with \
             a fresh hardcore map, or a test copy before a big mod update.",
        ));

        let name = adw::EntryRow::new();
        name.set_title("Name (e.g. Wizards, Hardcore)");
        name.set_text(&self.form.name);
        let s = sender.clone();
        name.connect_changed(move |r| s.input(WorldsInput::FormName(r.text().to_string())));
        let s = sender.clone();
        name.connect_entry_activated(move |_| s.input(WorldsInput::Create));
        group.add(&name);

        let mut sources = vec!["Nothing — a clean server with no mods".to_string()];
        sources.extend(
            st.instances
                .iter()
                .map(|i| format!("A copy of “{}”", i.name)),
        );
        let source = adw::ComboRow::new();
        source.set_title("Start from");
        source.set_model(Some(&string_list(&sources)));
        source.set_selected(self.form.source.min(sources.len() as u32 - 1));
        let s = sender.clone();
        source.connect_selected_notify(move |r| s.input(WorldsInput::FormSource(r.selected())));
        group.add(&source);

        let template = (self.form.source as usize)
            .checked_sub(1)
            .and_then(|i| st.instances.get(i))
            .unwrap_or_else(|| st.active())
            .clone();
        drop(st);
        let chosen = self
            .form
            .version
            .clone()
            .or_else(|| template.minecraft_version.clone());
        let version = self.version_row("Minecraft version", chosen.as_deref());
        version.set_subtitle(&match &template.minecraft_version {
            Some(mc) => format!(
                "{mc} is what “{}” uses; copied mods move to the picked version",
                glib_escape(&template.name)
            ),
            None => "Any version Fabric supports".to_string(),
        });
        let s = sender.clone();
        version.connect_selected_notify(move |r| s.input(WorldsInput::FormVersion(r.selected())));
        group.add(&version);

        if self.form.source > 0 {
            let switch = |title: &str, sub: &str, on: bool, msg: fn(bool) -> WorldsInput| {
                let row = adw::SwitchRow::new();
                row.set_title(title);
                row.set_subtitle(sub);
                row.set_active(on);
                let s = sender.clone();
                row.connect_active_notify(move |r| s.input(msg(r.is_active())));
                row
            };
            group.add(&switch(
                "Copy mods",
                "The mod jars and their config folders",
                self.form.copy_mods,
                WorldsInput::FormCopyMods,
            ));
            group.add(&switch(
                "Copy server settings",
                "server.properties, operators, whitelist and bans",
                self.form.copy_settings,
                WorldsInput::FormCopySettings,
            ));
            group.add(&switch(
                "Copy the map itself",
                "Off generates a brand-new map",
                self.form.copy_world,
                WorldsInput::FormCopyWorld,
            ));
        }

        if self.form.source == 0 || !self.form.copy_world {
            let combo =
                |title: &str, items: &[(&str, &str)], sel: u32, msg: fn(u32) -> WorldsInput| {
                    let row = adw::ComboRow::new();
                    row.set_title(title);
                    let labels: Vec<&str> = items.iter().map(|i| i.1).collect();
                    row.set_model(Some(&string_list(&labels)));
                    row.set_selected(sel);
                    let s = sender.clone();
                    row.connect_selected_notify(move |r| s.input(msg(r.selected())));
                    row
                };
            group.add(&combo(
                "Game mode",
                &GAMEMODES,
                self.form.gamemode,
                WorldsInput::FormGamemode,
            ));
            let hardcore = adw::SwitchRow::new();
            hardcore.set_title("Hardcore");
            hardcore.set_subtitle(
                "One life: players become spectators when they die. Difficulty is locked to Hard.",
            );
            hardcore.set_active(self.form.hardcore);
            let s = sender.clone();
            hardcore
                .connect_active_notify(move |r| s.input(WorldsInput::FormHardcore(r.is_active())));
            group.add(&hardcore);
            if !self.form.hardcore {
                group.add(&combo(
                    "Difficulty",
                    &DIFFICULTIES,
                    self.form.difficulty,
                    WorldsInput::FormDifficulty,
                ));
            }
            let seed = adw::EntryRow::new();
            seed.set_title("Seed (optional)");
            seed.set_text(&self.form.seed);
            let s = sender.clone();
            seed.connect_changed(move |r| s.input(WorldsInput::FormSeed(r.text().to_string())));
            group.add(&seed);
        }

        let create = gtk::Button::with_label("Create world");
        create.add_css_class("suggested-action");
        create.add_css_class("pill");
        create.set_halign(gtk::Align::Center);
        create.set_margin_top(12);
        create.set_sensitive(!self.busy);
        let s = sender.clone();
        create.connect_clicked(move |_| s.input(WorldsInput::Create));
        group.add(&create);
        self.push(group);
    }
}

/// Make a string-list combo's search box filter by the item text.
fn enable_search(row: &adw::ComboRow) {
    row.set_expression(Some(gtk::PropertyExpression::new(
        gtk::StringObject::static_type(),
        None::<gtk::Expression>,
        "string",
    )));
    row.set_enable_search(true);
}

const LOCK_WARNING: &str = "Once this is on, nobody in this world can use operator powers — not \
you, not anyone — and it cannot be turned off in this app.

Blocked for good:
• Operators: everyone is removed, and nobody can be made an operator again.
• Console commands that change the game: /give, /gamemode, /tp, /time, /weather, /effect, \
/enchant, /xp, /gamerule, /difficulty, /summon, /kill, /locate, /seed, /execute and every other \
command except chat, list, kick, ban, whitelist, save and stop.
• Changing game mode, difficulty, hardcore, the seed, or which map loads.
• Remote consoles (RCON and the server management API).

Still allowed: mods, backups, whitelist and bans, and every other setting.
A copy of this world's map stays locked. Hand edits of the server files are undone before \
every start.";
