//! World backups: automatic-backup schedule, manual create, restore, delete.
//!
//! Creating a backup is routed to the Dashboard (via [`BackupsOutput`]) so it
//! can `save-all flush` a running server first; this page owns the schedule,
//! the list, restore and delete.

use adw::prelude::*;
use gtk::glib;
use mcsm_core::ops::backup::{self, BackupEntry, BackupKind};
use mcsm_core::ops::server::scope_active;
use relm4::prelude::*;

use crate::context::Context;
use crate::ui::widgets::{
    arm_or_confirm, glib_escape, human_bytes, open_folder, world_header, world_list_group,
};

/// Auto-backup interval choices: label and minutes (`0` = off).
const INTERVALS: [(&str, u64); 9] = [
    ("Off", 0),
    ("Every 5 minutes", 5),
    ("Every 15 minutes", 15),
    ("Every 30 minutes", 30),
    ("Every hour", 60),
    ("Every 2 hours", 120),
    ("Every 6 hours", 360),
    ("Every 12 hours", 720),
    ("Daily", 1440),
];

/// How many automatic backups to keep: label and count (`0` = keep all).
const KEEP_CHOICES: [(&str, u64); 6] = [
    ("3", 3),
    ("5", 5),
    ("10", 10),
    ("25", 25),
    ("50", 50),
    ("All", 0),
];

pub struct BackupsPage {
    ctx: Context,
    /// The world a running restore is changing.
    job: Option<String>,
    /// The world whose backups are listed; `None` shows the list of worlds.
    selected: Option<String>,
    entries: Vec<BackupEntry>,
    /// The folder the list is showing — the resolved one, which is the
    /// `<data>/backups` fallback when the configured folder is not writable.
    backup_dir: std::path::PathBuf,
    busy: bool,
    status: String,
    /// Archive file name awaiting a confirming second click. Keyed by name and
    /// not by row index — see [`arm_or_confirm`].
    pending_restore: Option<String>,
    pending_delete: Option<String>,
    /// The live auto-backup timer, if an interval is set.
    auto_timer: Option<glib::SourceId>,
    page: adw::PreferencesPage,
    groups: Vec<adw::PreferencesGroup>,
}

#[derive(Debug)]
pub enum BackupsInput {
    Reload,
    Pick(String),
    Back,
    /// A backup made on this page (a world that is not running) finished.
    /// `(world, archives)`: the world the backup was of.
    DirectBackupDone(String, Result<Vec<BackupEntry>, String>),
    RequestBackup,
    /// Show the backup folder in the file manager.
    OpenFolder,
    /// Something to put on the status line (e.g. a failed folder launch).
    Status(String),
    /// The Dashboard finished (or refused) a backup we asked for.
    BackupDone(Result<String, String>),
    SetInterval(u32),
    SetKeep(u32),
    Restore(usize),
    Delete(usize),
    TaskDone(Result<String, String>),
}

#[derive(Debug)]
pub enum BackupsOutput {
    /// The user pressed "Back up now" on the world that runs on Start.
    BackupNowRequested,
    /// Archives this page wrote for a world that is not running; queued for
    /// that world's cloud folder.
    Created(String, Vec<BackupEntry>),
    /// The auto-backup timer fired.
    AutoBackupDue,
}

#[relm4::component(pub)]
impl Component for BackupsPage {
    type Init = Context;
    type Input = BackupsInput;
    type Output = BackupsOutput;
    type CommandOutput = BackupsInput;

    view! {
        gtk::Box {
            set_orientation: gtk::Orientation::Vertical,

            #[local_ref]
            page -> adw::PreferencesPage { set_vexpand: true },

            gtk::ActionBar {
                #[watch]
                set_visible: model.selected.is_some(),
                pack_start = &gtk::Label {
                    add_css_class: "dim-label",
                    #[watch]
                    set_label: &model.status,
                },
                pack_end = &gtk::Button {
                    set_label: "Open folder",
                    set_tooltip_text: Some("Show the backup folder in your file manager"),
                    connect_clicked => BackupsInput::OpenFolder,
                },
                pack_end = &gtk::Button {
                    set_label: "Back up now",
                    set_tooltip_text: Some("Flush a running server, archive the world, then the mods if they changed"),
                    add_css_class: "suggested-action",
                    #[watch]
                    set_sensitive: !model.busy,
                    connect_clicked => BackupsInput::RequestBackup,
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
        let mut model = BackupsPage {
            backup_dir: ctx.backup_dir(),
            ctx,
            job: None,
            selected: None,
            entries: Vec::new(),
            busy: false,
            status: String::new(),
            pending_restore: None,
            pending_delete: None,
            auto_timer: None,
            page: page.clone(),
            groups: Vec::new(),
        };
        model.reload();
        model.rebuild(&sender);
        model.rearm_timer(&sender);
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            BackupsInput::Reload => {
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|id| self.ctx.instance(id).is_none())
                {
                    self.selected = None;
                }
                self.reload();
                self.rebuild(&sender);
            }
            BackupsInput::Pick(id) => {
                self.selected = Some(id);
                self.pending_restore = None;
                self.pending_delete = None;
                self.reload();
                self.rebuild(&sender);
            }
            BackupsInput::Back => {
                self.selected = None;
                self.reload();
                self.rebuild(&sender);
            }
            BackupsInput::DirectBackupDone(world, result) => {
                self.busy = false;
                self.ctx.end_job(&world);
                self.reload();
                match result {
                    Ok(entries) => {
                        self.status = format!(
                            "Backed up: {}",
                            entries
                                .iter()
                                .map(|e| e.file_name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                        let _ = sender.output(BackupsOutput::Created(world, entries));
                    }
                    Err(e) => self.status = format!("Backup failed: {e}"),
                }
                self.rebuild(&sender);
            }
            BackupsInput::OpenFolder => {
                let s = sender.clone();
                open_folder(&self.backup_dir, move |msg| {
                    s.input(BackupsInput::Status(msg))
                });
            }
            BackupsInput::Status(msg) => {
                self.status = msg;
            }
            BackupsInput::RequestBackup => {
                let Some(inst) = self.selected.as_ref().and_then(|id| self.ctx.instance(id)) else {
                    return;
                };
                self.busy = true;
                if inst.id == self.ctx.state.borrow().active_instance {
                    // The Dashboard owns this world's server and flushes it first.
                    self.status = "Backing up… (progress in the Dashboard console)".to_string();
                    self.rebuild(&sender);
                    let _ = sender.output(BackupsOutput::BackupNowRequested);
                    return;
                }
                if self.ctx.world_busy(&inst.id) {
                    self.busy = false;
                    self.status = "Wait for the change running on this world to finish.".into();
                    self.rebuild(&sender);
                    return;
                }
                self.ctx.begin_job(&inst.id);
                let world = inst.id.clone();
                self.status = format!("Backing up “{}”…", inst.name);
                self.rebuild(&sender);
                let paths = self.ctx.paths_for(&inst);
                let dir = self.backup_dir.clone();
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let r = match backup::create_all(&paths, &dir).await {
                                Ok(v) if v.is_empty() => {
                                    Err("this world has no map or mods yet".to_string())
                                }
                                Ok(v) => Ok(v),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = out.send(BackupsInput::DirectBackupDone(world, r));
                        })
                        .drop_on_shutdown()
                });
            }
            BackupsInput::BackupDone(result) => {
                self.busy = false;
                self.reload();
                match result {
                    Ok(note) => self.status = note,
                    Err(e) => self.status = format!("Backup failed: {e}"),
                }
                self.rebuild(&sender);
            }
            BackupsInput::SetInterval(idx) => {
                let minutes = INTERVALS.get(idx as usize).map_or(0, |(_, m)| *m);
                if self.ctx.state.borrow().auto_backup_minutes == minutes {
                    return; // programmatic re-selection during rebuild
                }
                self.ctx.state.borrow_mut().auto_backup_minutes = minutes;
                let _ = self.ctx.save_state();
                self.rearm_timer(&sender);
                self.reload();
                self.rebuild(&sender);
            }
            BackupsInput::SetKeep(idx) => {
                let keep = KEEP_CHOICES.get(idx as usize).map_or(0, |(_, k)| *k);
                if self.ctx.state.borrow().auto_backup_keep == keep {
                    return;
                }
                self.ctx.state.borrow_mut().auto_backup_keep = keep;
                let _ = self.ctx.save_state();
            }
            BackupsInput::Restore(idx) => {
                self.pending_delete = None;
                let Some(entry) = self.entries.get(idx).cloned() else {
                    return;
                };
                if !arm_or_confirm(&mut self.pending_restore, &entry.file_name) {
                    self.status = format!(
                        "Stop the server first. Click Restore again to confirm — this replaces the current {}.",
                        entry.kind().label()
                    );
                    self.rebuild(&sender);
                    return;
                }
                let Some(inst) = self.selected.as_ref().and_then(|id| self.ctx.instance(id)) else {
                    return;
                };
                if self.ctx.world_busy(&inst.id) {
                    self.status = "Wait for the change running on this world to finish.".into();
                    self.rebuild(&sender);
                    return;
                }
                self.busy = true;
                self.ctx.begin_job(&inst.id);
                self.job = Some(inst.id.clone());
                self.status = format!("Restoring {}…", entry.file_name);
                let paths = self.ctx.paths_for(&inst);
                let flagged = self.ctx.world_running(&inst.id);
                let is_active = self.ctx.state.borrow().active_instance == inst.id;
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            if flagged || (is_active && scope_active().await) {
                                let _ = out.send(BackupsInput::TaskDone(Err(
                                    "Stop the server before restoring a backup.".to_string(),
                                )));
                                return;
                            }
                            let r = match entry.kind() {
                                BackupKind::World => {
                                    let level = backup::level_name(&paths);
                                    backup::restore(&paths, &entry, &level).await
                                }
                                BackupKind::Mods => backup::restore_mods(&paths, &entry).await,
                            }
                            .map(|()| format!("Restored {}", entry.file_name))
                            .map_err(|e| e.to_string());
                            let _ = out.send(BackupsInput::TaskDone(r));
                        })
                        .drop_on_shutdown()
                });
            }
            BackupsInput::Delete(idx) => {
                self.pending_restore = None;
                let Some(entry) = self.entries.get(idx).cloned() else {
                    return;
                };
                if !arm_or_confirm(&mut self.pending_delete, &entry.file_name) {
                    self.status = "Click Delete again to confirm.".to_string();
                    self.rebuild(&sender);
                    return;
                }
                match backup::delete(&entry) {
                    Ok(()) => self.status = format!("Deleted {}", entry.file_name),
                    Err(e) => self.status = format!("Delete failed: {e}"),
                }
                self.reload();
                self.rebuild(&sender);
            }
            BackupsInput::TaskDone(result) => {
                self.busy = false;
                if let Some(id) = self.job.take() {
                    self.ctx.end_job(&id);
                }
                self.status = match result {
                    Ok(s) => s,
                    Err(e) => format!("Failed: {e}"),
                };
                self.reload();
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

impl Drop for BackupsPage {
    fn drop(&mut self) {
        if let Some(id) = self.auto_timer.take() {
            id.remove();
        }
    }
}

impl BackupsPage {
    fn reload(&mut self) {
        // Show the folder backups actually land in, which is the fallback when
        // the configured one is unwritable — otherwise a successful backup
        // would never show up in this list.
        let Some(inst) = self.selected.as_ref().and_then(|id| self.ctx.instance(id)) else {
            self.entries.clear();
            self.status.clear();
            return;
        };
        self.backup_dir = self.ctx.backup_dir_for(&inst);
        self.entries = backup::list(&self.backup_dir).unwrap_or_default();
        let total: u64 = self.entries.iter().map(|e| e.size_bytes).sum();
        let autos = self.entries.iter().filter(|e| e.is_automatic()).count();
        self.status = format!(
            "{} backup(s) ({autos} automatic), {} total",
            self.entries.len(),
            human_bytes(total)
        );
    }

    /// Cancel any running timer and start a fresh one if an interval is set.
    fn rearm_timer(&mut self, sender: &ComponentSender<Self>) {
        if let Some(id) = self.auto_timer.take() {
            id.remove();
        }
        let minutes = self.ctx.state.borrow().auto_backup_minutes;
        if minutes == 0 {
            return;
        }
        let sender = sender.clone();
        self.auto_timer = Some(glib::timeout_add_seconds_local(
            (minutes * 60) as u32,
            move || {
                let _ = sender.output(BackupsOutput::AutoBackupDue);
                glib::ControlFlow::Continue
            },
        ));
    }

    fn rebuild(&mut self, sender: &ComponentSender<Self>) {
        for group in self.groups.drain(..) {
            self.page.remove(&group);
        }
        self.add_schedule_group(sender);
        let Some(inst) = self.selected.as_ref().and_then(|id| self.ctx.instance(id)) else {
            let s = sender.clone();
            let list = world_list_group(
                &self.ctx,
                "Backups",
                "Pick a world to see, make or restore its backups. Each world keeps its own.",
                move |id| s.input(BackupsInput::Pick(id)),
            );
            self.page.add(&list);
            self.groups.push(list);
            return;
        };
        let s = sender.clone();
        let header = world_header(&self.ctx, &inst, "backups", move || {
            s.input(BackupsInput::Back)
        });
        self.page.add(&header);
        self.groups.push(header);
        self.add_list_group(sender);
    }

    fn add_schedule_group(&mut self, sender: &ComponentSender<Self>) {
        let group = adw::PreferencesGroup::new();
        group.set_title("Automatic backups");
        group.set_description(Some(
            "Backs up the world that runs on Start, only while this app is open. A running server is flushed with `save-all` first.",
        ));

        let interval_labels: Vec<&str> = INTERVALS.iter().map(|(l, _)| *l).collect();
        let interval_row = adw::ComboRow::new();
        interval_row.set_title("Interval");
        interval_row.set_model(Some(&gtk::StringList::new(&interval_labels)));
        let current_min = self.ctx.state.borrow().auto_backup_minutes;
        interval_row.set_selected(
            INTERVALS
                .iter()
                .position(|(_, m)| *m == current_min)
                .unwrap_or(0) as u32,
        );
        let s = sender.clone();
        interval_row
            .connect_selected_notify(move |r| s.input(BackupsInput::SetInterval(r.selected())));
        group.add(&interval_row);

        let keep_labels: Vec<&str> = KEEP_CHOICES.iter().map(|(l, _)| *l).collect();
        let keep_row = adw::ComboRow::new();
        keep_row.set_title("Keep automatic backups");
        keep_row.set_subtitle("Oldest automatic backups past this count are deleted");
        keep_row.set_model(Some(&gtk::StringList::new(&keep_labels)));
        let current_keep = self.ctx.state.borrow().auto_backup_keep;
        keep_row.set_selected(
            KEEP_CHOICES
                .iter()
                .position(|(_, k)| *k == current_keep)
                .unwrap_or(2) as u32,
        );
        let s = sender.clone();
        keep_row.connect_selected_notify(move |r| s.input(BackupsInput::SetKeep(r.selected())));
        group.add(&keep_row);

        self.page.add(&group);
        self.groups.push(group);
    }

    fn add_list_group(&mut self, sender: &ComponentSender<Self>) {
        let group = adw::PreferencesGroup::new();
        group.set_title("Backups");
        let dir = glib_escape(&self.backup_dir.display().to_string());
        group.set_description(Some(&if self.entries.is_empty() {
            format!("No backups yet. Saved to {dir}")
        } else {
            format!("Saved to {dir}")
        }));

        for (idx, entry) in self.entries.iter().enumerate() {
            let row = adw::ActionRow::new();
            row.set_title(&glib_escape(&entry.file_name));
            let tag = if entry.is_automatic() {
                "automatic · "
            } else {
                ""
            };
            row.set_subtitle(&format!(
                "{} · {tag}{}",
                entry.kind().label(),
                human_bytes(entry.size_bytes)
            ));

            let armed_restore = self.pending_restore.as_deref() == Some(entry.file_name.as_str());
            let restore = gtk::Button::with_label(if armed_restore {
                "Confirm restore"
            } else {
                "Restore"
            });
            restore.set_valign(gtk::Align::Center);
            restore.set_sensitive(!self.busy);
            if armed_restore {
                restore.add_css_class("destructive-action");
            }
            let s = sender.clone();
            restore.connect_clicked(move |_| s.input(BackupsInput::Restore(idx)));
            row.add_suffix(&restore);

            let delete = if self.pending_delete.as_deref() == Some(entry.file_name.as_str()) {
                let b = gtk::Button::with_label("Confirm delete");
                b.add_css_class("destructive-action");
                b
            } else {
                gtk::Button::from_icon_name("user-trash-symbolic")
            };
            delete.set_valign(gtk::Align::Center);
            delete.add_css_class("flat");
            delete.set_sensitive(!self.busy);
            let s = sender.clone();
            delete.connect_clicked(move |_| s.input(BackupsInput::Delete(idx)));
            row.add_suffix(&delete);

            group.add(&row);
        }

        self.page.add(&group);
        self.groups.push(group);
    }
}
