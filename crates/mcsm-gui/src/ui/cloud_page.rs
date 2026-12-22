//! Cloud: back the world and mods up to the user's MEGA account and restore
//! from there.
//!
//! One page, two states. With no stored session it is a sign-in form; with
//! one it is the account line, a "Back up to MEGA now" button, and the list
//! of archives on MEGA with Restore / Delete. Archive *creation* is the
//! Dashboard's job (it flushes a live server first); this page learns about
//! each new archive through [`CloudInput::Enqueue`] and uploads it. MEGA keeps
//! the newest [`CLOUD_KEEP`] of each kind — every upload prunes the rest.

use std::collections::VecDeque;

use adw::prelude::*;
use gtk::glib;
use mcsm_core::ops::backup::{self, BackupEntry, BackupKind};
use mcsm_core::ops::cloud::{self, Account, CloudError, CloudPaths, RemoteEntry, CLOUD_KEEP};
use mcsm_core::ops::server::scope_active;
use mcsm_core::Error;
use relm4::prelude::*;
use tokio::sync::oneshot;

use crate::context::Context;
use crate::ui::widgets::{arm_or_confirm, glib_escape, human_bytes};
use crate::ui::widgets::{world_header, world_list_group};

#[derive(Debug, Clone, PartialEq, Eq)]
enum View {
    /// rclone is missing or too old; the message says which.
    Unavailable(String),
    SignedOut,
    SignedIn,
}

/// A failed cloud operation, with the one distinction the page acts on: a
/// dead session flips the page back to the sign-in form.
#[derive(Debug, Clone)]
pub struct Failure {
    message: String,
    session_lost: bool,
}

impl Failure {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            session_lost: false,
        }
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Self {
            session_lost: matches!(e, Error::Cloud(CloudError::NotSignedIn)),
            message: e.to_string(),
        }
    }
}

/// Sidebar visits closer together than this reuse the last listing rather
/// than spawning another two rclone processes per click.
const RELIST_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// "Upload to MEGA" choices: label and minutes (`0` = after every backup).
const UPLOAD_INTERVALS: [(&str, u64); 6] = [
    ("After every backup", 0),
    ("Every hour", 60),
    ("Every 2 hours", 120),
    ("Every 6 hours", 360),
    ("Every 12 hours", 720),
    ("Daily", 1440),
];

/// The user pressed Cancel while a transfer ran.
const CANCELLED: &str = "Cancelled.";

/// `2026-09-21_18-30-05` → `2026-09-21 18:30`.
fn pretty_timestamp(ts: &str) -> String {
    match (ts.get(..10), ts.get(11..13), ts.get(14..16)) {
        (Some(date), Some(h), Some(m)) if ts.len() == 19 => format!("{date} {h}:{m}"),
        _ => ts.to_string(),
    }
}

pub struct CloudPage {
    ctx: Context,
    /// Bound to the selected world's MEGA folder (or the active world's
    /// while the list of worlds shows).
    cp: CloudPaths,
    /// The world whose MEGA archives are listed; `None` shows the list.
    selected: Option<String>,
    /// The world a running restore is changing.
    job: Option<String>,
    view: View,
    account: Option<Account>,
    remote: Vec<RemoteEntry>,
    /// Archives waiting to be uploaded, oldest first; drained one at a time.
    /// Each with the cloud paths of the world it belongs to, so a world
    /// switch never sends an archive into another world's MEGA folder.
    queue: VecDeque<(BackupEntry, CloudPaths)>,
    /// An rclone command is running. Only ever one.
    busy: bool,
    status: String,
    pending_restore: Option<String>,
    pending_delete: Option<String>,
    /// Fires the interval upload while `cloud_upload_minutes > 0`.
    upload_timer: Option<glib::SourceId>,
    /// Aborts the running transfer when sent; `Some` only while an upload or
    /// download is in flight.
    cancel: Option<oneshot::Sender<()>>,
    /// When the remote list was last fetched successfully. Opening the page
    /// re-lists only if this is older than [`RELIST_AFTER`]; the Refresh
    /// button always does.
    last_listed: Option<std::time::Instant>,
    page: adw::PreferencesPage,
    groups: Vec<adw::PreferencesGroup>,
    /// The sign-in form is built once so typed text survives rebuilds.
    signin_group: adw::PreferencesGroup,
    email_row: adw::EntryRow,
    password_row: adw::PasswordEntryRow,
    code_row: adw::EntryRow,
    signin_button: gtk::Button,
}

#[derive(Debug)]
pub enum CloudInput {
    /// The page was opened: refresh if signed in.
    Reload,
    Pick(String),
    Back,
    /// A local backup of a stopped world, made here for "Back up to MEGA now".
    DirectBackupDone(String, Result<Vec<BackupEntry>, String>),
    /// The interval timer listed the running world's folder.
    TickListed(CloudPaths, Result<Vec<RemoteEntry>, String>),
    /// Run (or re-run) the rclone check.
    Probe,
    /// `Ok(signed_in)` from the probe.
    Probed(Result<bool, String>),
    SignIn,
    SignedIn(Result<Account, String>),
    SignOut,
    Refresh,
    Listed(Result<(Account, Vec<RemoteEntry>), Failure>),
    /// "Back up to MEGA now" — the Dashboard makes the archive; it comes back
    /// as [`CloudInput::Enqueue`].
    BackupNow,
    /// A new local archive exists; upload it when the worker is free. In
    /// interval mode automatic archives wait for the tick instead.
    Enqueue {
        /// The world the archive belongs to.
        world: String,
        entry: BackupEntry,
        automatic: bool,
    },
    /// A progress line from a running transfer.
    Progress(String),
    /// Stop the running upload or download and drop the rest of the queue.
    Cancel,
    SetUploadInterval(u32),
    /// The interval-upload timer fired.
    UploadTick,
    /// `(name, pruned names, fresh remote list)`.
    /// The last field is the MEGA subfolder the listing came from.
    UploadDone(
        Result<(String, Vec<String>, Vec<RemoteEntry>), Failure>,
        Option<String>,
    ),
    Restore(usize),
    Delete(usize),
    /// A restore or delete finished; `Ok` carries the status line.
    TaskDone(Result<String, Failure>),
}

#[derive(Debug)]
pub enum CloudOutput {
    /// The user pressed "Back up to MEGA now".
    BackupNowRequested,
    /// A download landed in the backup folder; the Backups page should reload.
    LocalBackupsChanged,
}

#[relm4::component(pub)]
impl Component for CloudPage {
    type Init = Context;
    type Input = CloudInput;
    type Output = CloudOutput;
    type CommandOutput = CloudInput;

    view! {
        gtk::Box {
            set_orientation: gtk::Orientation::Vertical,

            #[local_ref]
            page -> adw::PreferencesPage { set_vexpand: true },

            gtk::ActionBar {
                pack_start = &gtk::Label {
                    add_css_class: "dim-label",
                    set_ellipsize: gtk::pango::EllipsizeMode::End,
                    #[watch]
                    set_label: &model.status,
                },
                pack_end = &gtk::Button {
                    set_label: "Back up to MEGA now",
                    #[watch]
                    set_visible: model.view == View::SignedIn && model.selected.is_some(),
                    set_tooltip_text: Some("Archive the world (and the mods if they changed), then upload"),
                    add_css_class: "suggested-action",
                    #[watch]
                    set_sensitive: !model.busy,
                    connect_clicked => CloudInput::BackupNow,
                },
                pack_end = &gtk::Button {
                    set_label: "Refresh",
                    #[watch]
                    set_visible: model.view == View::SignedIn,
                    #[watch]
                    set_sensitive: !model.busy,
                    connect_clicked => CloudInput::Refresh,
                },
                pack_end = &gtk::Button {
                    set_label: "Cancel",
                    set_tooltip_text: Some("Stop the running transfer; nothing half-uploaded is left on MEGA"),
                    add_css_class: "destructive-action",
                    #[watch]
                    set_visible: model.cancel.is_some(),
                    connect_clicked => CloudInput::Cancel,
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
        let cp = CloudPaths::new(&ctx.paths());
        match cloud::discard_interrupted_sign_in(&cp) {
            Ok(0) => {}
            Ok(n) => {
                tracing::warn!("removed {n} config file(s) left by an interrupted MEGA sign-in")
            }
            Err(e) => tracing::warn!("could not clean up an interrupted MEGA sign-in: {e}"),
        }

        let signin_group = adw::PreferencesGroup::new();
        signin_group.set_title("Sign in to MEGA");
        signin_group.set_description(Some(
            "Only a session token is stored, never your password — revoke it any time at \
             MEGA → Settings → Security → Active sessions. The app only ever touches the \
             “Minecraft Server Manager” folder on MEGA.",
        ));
        let email_row = adw::EntryRow::new();
        email_row.set_title("Email");
        let password_row = adw::PasswordEntryRow::new();
        password_row.set_title("Password");
        let code_row = adw::EntryRow::new();
        code_row.set_title("Two-factor code (leave blank if not enabled)");
        let signin_button = gtk::Button::with_label("Sign in");
        signin_button.add_css_class("suggested-action");
        signin_button.set_halign(gtk::Align::End);
        signin_button.set_margin_top(12);
        signin_group.add(&email_row);
        signin_group.add(&password_row);
        signin_group.add(&code_row);
        signin_group.add(&signin_button);
        let s = sender.clone();
        signin_button.connect_clicked(move |_| s.input(CloudInput::SignIn));
        let s = sender.clone();
        code_row.connect_entry_activated(move |_| s.input(CloudInput::SignIn));
        let s = sender.clone();
        password_row.connect_entry_activated(move |_| s.input(CloudInput::SignIn));

        let mut model = CloudPage {
            ctx,
            selected: None,
            job: None,
            cp,
            view: View::SignedOut,
            account: None,
            remote: Vec::new(),
            queue: VecDeque::new(),
            busy: true,
            status: "Checking for rclone…".to_string(),
            pending_restore: None,
            pending_delete: None,
            upload_timer: None,
            cancel: None,
            last_listed: None,
            page: page.clone(),
            groups: Vec::new(),
            signin_group,
            email_row,
            password_row,
            code_row,
            signin_button,
        };
        model.rebuild(&sender);
        model.probe(&sender);
        model.rearm_timer(&sender);
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            CloudInput::Reload => {
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|id| self.ctx.instance(id).is_none())
                {
                    self.selected = None;
                }
                self.bind_to_selected(&sender);
                let stale = self.last_listed.is_none_or(|t| t.elapsed() >= RELIST_AFTER);
                if self.view == View::SignedIn && !self.busy && stale {
                    self.refresh(&sender);
                }
            }
            CloudInput::Pick(id) => {
                self.selected = Some(id);
                self.bind_to_selected(&sender);
                if self.view == View::SignedIn && !self.busy {
                    self.refresh(&sender);
                }
                self.rebuild(&sender);
            }
            CloudInput::Back => {
                self.selected = None;
                self.rebuild(&sender);
            }
            CloudInput::DirectBackupDone(world, result) => {
                self.busy = false;
                self.ctx.end_job(&world);
                match result {
                    Ok(entries) if entries.is_empty() => {
                        self.status = "This world has no map or mods to back up yet.".into();
                    }
                    Ok(entries) => {
                        let cp = self.cp_for(&world);
                        for e in entries {
                            self.queue.push_back((e, cp.clone()));
                        }
                        self.pump(&sender);
                    }
                    Err(e) => self.status = format!("Backup failed: {e}"),
                }
                self.rebuild(&sender);
            }
            CloudInput::TickListed(cp, result) => match result {
                Ok(remote) => {
                    let local = backup::list(&self.dir_for_cp(&cp)).unwrap_or_default();
                    let pending = cloud::pending_uploads(&local, &remote);
                    self.queue
                        .extend(pending.into_iter().map(|e| (e, cp.clone())));
                    self.pump(&sender);
                }
                Err(e) => self.status = format!("Scheduled upload skipped: {e}"),
            },
            CloudInput::Probe => {
                self.busy = true;
                self.status = "Checking for rclone…".to_string();
                self.probe(&sender);
            }
            CloudInput::Probed(result) => {
                self.busy = false;
                self.status.clear();
                match result {
                    Ok(true) => {
                        self.view = View::SignedIn;
                        self.refresh(&sender);
                    }
                    Ok(false) => self.view = View::SignedOut,
                    Err(msg) => self.view = View::Unavailable(msg),
                }
                self.rebuild(&sender);
            }
            CloudInput::SignIn => {
                if self.busy {
                    return;
                }
                let email = self.email_row.text().to_string();
                let password = self.password_row.text().to_string();
                let code = self.code_row.text().to_string();
                self.busy = true;
                self.signin_button.set_sensitive(false);
                self.status = "Signing in to MEGA…".to_string();
                let cp = self.cp.clone();
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let code = (!code.trim().is_empty()).then_some(code);
                            let r = cloud::sign_in(&cp, &email, &password, code.as_deref())
                                .await
                                .map_err(|e| e.to_string());
                            let _ = out.send(CloudInput::SignedIn(r));
                        })
                        .drop_on_shutdown()
                });
            }
            CloudInput::SignedIn(result) => {
                self.busy = false;
                self.signin_button.set_sensitive(true);
                match result {
                    Ok(account) => {
                        self.password_row.set_text("");
                        self.code_row.set_text("");
                        self.account = Some(account);
                        self.view = View::SignedIn;
                        self.status = "Signed in.".to_string();
                        self.rebuild(&sender);
                        self.refresh(&sender);
                    }
                    Err(e) => self.status = e,
                }
            }
            CloudInput::SignOut => {
                if let Err(e) = cloud::sign_out(&self.cp) {
                    self.status = format!("Could not remove the session file: {e}");
                    return;
                }
                self.forget_session(
                    "Signed out. To also revoke the session on MEGA: Settings → Security → Active sessions.",
                );
                self.rebuild(&sender);
            }
            CloudInput::Refresh => {
                if !self.busy {
                    self.refresh(&sender);
                }
            }
            CloudInput::Listed(result) => {
                self.busy = false;
                match result {
                    Ok((account, remote)) => {
                        self.account = Some(account);
                        self.remote = remote;
                        self.last_listed = Some(std::time::Instant::now());
                        self.status = format!("{} archive(s) on MEGA", self.remote.len());
                    }
                    Err(f) => self.fail(f),
                }
                self.rebuild(&sender);
                self.pump(&sender);
            }
            CloudInput::BackupNow => {
                let Some(inst) = self.selected.as_ref().and_then(|id| self.ctx.instance(id)) else {
                    return;
                };
                if inst.id == self.ctx.state.borrow().active_instance {
                    // The Dashboard owns this world's server and flushes it first.
                    self.status = "Backing up… (progress in the Dashboard console)".to_string();
                    let _ = sender.output(CloudOutput::BackupNowRequested);
                    return;
                }
                if self.ctx.world_busy(&inst.id) {
                    self.status = "Wait for the change running on this world to finish.".into();
                    return;
                }
                self.busy = true;
                self.ctx.begin_job(&inst.id);
                self.status = format!("Backing up “{}”…", inst.name);
                let paths = self.ctx.paths_for(&inst);
                let dir = self.ctx.backup_dir_for(&inst);
                let world = inst.id.clone();
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let r = backup::create_all(&paths, &dir)
                                .await
                                .map_err(|e| e.to_string());
                            let _ = out.send(CloudInput::DirectBackupDone(world, r));
                        })
                        .drop_on_shutdown()
                });
            }
            CloudInput::Enqueue {
                world,
                entry,
                automatic,
            } => {
                if self.view != View::SignedIn {
                    return;
                }
                // Interval mode: the timer's archives wait for the tick; one
                // the user asked for by hand goes up now.
                if automatic && self.upload_minutes() > 0 {
                    return;
                }
                let cp = self.cp_for(&world);
                self.queue.push_back((entry, cp));
                self.pump(&sender);
            }
            CloudInput::Progress(line) => self.status = line,
            CloudInput::Cancel => {
                if let Some(tx) = self.cancel.take() {
                    let _ = tx.send(());
                }
                self.queue.clear();
                self.status = "Cancelling…".to_string();
            }
            CloudInput::SetUploadInterval(idx) => {
                let minutes = UPLOAD_INTERVALS.get(idx as usize).map_or(0, |(_, m)| *m);
                if self.upload_minutes() == minutes {
                    return; // programmatic re-selection during rebuild
                }
                self.ctx.state.borrow_mut().cloud_upload_minutes = minutes;
                let _ = self.ctx.save_state();
                self.rearm_timer(&sender);
            }
            CloudInput::UploadTick => {
                // Not gated on `busy`: `pump` no-ops while a transfer runs and
                // `UploadDone` pumps again, so a tick that lands mid-upload
                // still drains afterwards instead of waiting a whole interval.
                if self.view != View::SignedIn {
                    return;
                }
                // Automatic backups are of the world that runs on Start.
                let active = self.ctx.state.borrow().active_instance.clone();
                let cp = self.cp_for(&active);
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let r = cloud::list(&cp).await.map_err(|e| e.to_string());
                            let _ = out.send(CloudInput::TickListed(cp, r));
                        })
                        .drop_on_shutdown()
                });
            }
            CloudInput::UploadDone(result, folder) => {
                self.busy = false;
                self.cancel = None;
                match result {
                    Ok((name, pruned, remote)) => {
                        // A listing of another world's folder is not this page's list.
                        if folder == self.cp.remote_sub {
                            self.remote = remote;
                            self.last_listed = Some(std::time::Instant::now());
                        }
                        self.status = if pruned.is_empty() {
                            format!("Uploaded {name}")
                        } else {
                            format!(
                                "Uploaded {name}; removed {} older archive(s) from MEGA",
                                pruned.len()
                            )
                        };
                    }
                    Err(f) => self.fail(f),
                }
                self.rebuild(&sender);
                self.pump(&sender);
            }
            CloudInput::Restore(idx) => {
                self.pending_delete = None;
                let Some(entry) = self.remote.get(idx).cloned() else {
                    return;
                };
                if !arm_or_confirm(&mut self.pending_restore, &entry.name) {
                    self.status = format!(
                        "Stop the server first. Click Restore again to confirm — this downloads \
                         the archive and replaces the current {}.",
                        entry.kind.label()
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
                self.status = format!("Downloading {}…", entry.name);
                self.rebuild(&sender);
                let (cancel_tx, cancel_rx) = oneshot::channel();
                self.cancel = Some(cancel_tx);
                let cp = self.cp.clone();
                let paths = self.ctx.paths_for(&inst);
                let backup_dir = self.ctx.backup_dir_for(&inst);
                let flagged = self.ctx.world_running(&inst.id);
                let is_active = self.ctx.state.borrow().active_instance == inst.id;
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            if flagged || (is_active && scope_active().await) {
                                let _ = out.send(CloudInput::TaskDone(Err(Failure::plain(
                                    "Stop the server before restoring a backup.",
                                ))));
                                return;
                            }
                            let name = entry.name.clone();
                            let progress = out.clone();
                            let download = async {
                                cloud::download(&cp, &entry, &backup_dir, |line| {
                                    let _ = progress.send(CloudInput::Progress(format!(
                                        "Downloading {name}: {}",
                                        cloud::strip_log_prefix(&line)
                                    )));
                                })
                                .await
                                .map_err(Failure::from)
                            };
                            // Only the download is cancellable: once the
                            // archive is local, the restore runs to completion
                            // (it has its own rollback).
                            let local = tokio::select! {
                                r = download => r,
                                _ = cancel_rx => Err(Failure::plain(CANCELLED)),
                            };
                            let r = async {
                                let local = local?;
                                let _ = progress
                                    .send(CloudInput::Progress(format!("Restoring {name}…")));
                                let local_entry = backup::list(&backup_dir)
                                    .map_err(Failure::from)?
                                    .into_iter()
                                    .find(|e| e.path == local)
                                    .ok_or_else(|| {
                                        Failure::plain(
                                            "the downloaded archive is not in the backup folder",
                                        )
                                    })?;
                                match entry.kind {
                                    BackupKind::World => {
                                        let level = backup::level_name(&paths);
                                        backup::restore(&paths, &local_entry, &level).await
                                    }
                                    BackupKind::Mods => {
                                        backup::restore_mods(&paths, &local_entry).await
                                    }
                                }
                                .map_err(Failure::from)?;
                                Ok::<_, Failure>(format!("Restored {name}"))
                            }
                            .await;
                            let _ = out.send(CloudInput::TaskDone(r));
                        })
                        .drop_on_shutdown()
                });
            }
            CloudInput::Delete(idx) => {
                self.pending_restore = None;
                let Some(entry) = self.remote.get(idx).cloned() else {
                    return;
                };
                if !arm_or_confirm(&mut self.pending_delete, &entry.name) {
                    self.status = "Click Delete again to confirm — it goes to MEGA's Rubbish Bin."
                        .to_string();
                    self.rebuild(&sender);
                    return;
                }
                self.busy = true;
                self.status = format!("Deleting {} on MEGA…", entry.name);
                self.rebuild(&sender);
                let cp = self.cp.clone();
                sender.command(move |out, shutdown| {
                    shutdown
                        .register(async move {
                            let r = cloud::delete(&cp, &entry)
                                .await
                                .map(|()| format!("Deleted {} on MEGA", entry.name))
                                .map_err(Failure::from);
                            let _ = out.send(CloudInput::TaskDone(r));
                        })
                        .drop_on_shutdown()
                });
            }
            CloudInput::TaskDone(result) => {
                self.busy = false;
                self.cancel = None;
                if let Some(id) = self.job.take() {
                    self.ctx.end_job(&id);
                }
                match result {
                    Ok(note) => {
                        if note.starts_with("Restored") {
                            let _ = sender.output(CloudOutput::LocalBackupsChanged);
                        }
                        self.status = note;
                        self.refresh(&sender);
                    }
                    Err(f) => {
                        self.fail(f);
                        self.rebuild(&sender);
                        // A failed restore or delete must not park queued uploads.
                        self.pump(&sender);
                    }
                }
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

impl Drop for CloudPage {
    fn drop(&mut self) {
        if let Some(id) = self.upload_timer.take() {
            id.remove();
        }
    }
}

impl CloudPage {
    fn probe(&mut self, sender: &ComponentSender<Self>) {
        let cp = self.cp.clone();
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let r = cloud::rclone_version(&cp)
                        .await
                        .map(|_| cloud::signed_in(&cp))
                        .map_err(|e| e.to_string());
                    let _ = out.send(CloudInput::Probed(r));
                })
                .drop_on_shutdown()
        });
    }

    /// Account line + remote list, in one command.
    fn refresh(&mut self, sender: &ComponentSender<Self>) {
        self.busy = true;
        self.status = "Contacting MEGA…".to_string();
        let cp = self.cp.clone();
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let r = async {
                        Ok::<_, Error>((cloud::account(&cp).await?, cloud::list(&cp).await?))
                    }
                    .await
                    .map_err(Failure::from);
                    let _ = out.send(CloudInput::Listed(r));
                })
                .drop_on_shutdown()
        });
    }

    /// Start the next queued upload if nothing else is running. Each upload
    /// is followed by a prune and a fresh listing in the same command.
    fn pump(&mut self, sender: &ComponentSender<Self>) {
        if self.busy || self.view != View::SignedIn {
            return;
        }
        let Some((entry, cp)) = self.queue.pop_front() else {
            return;
        };
        self.busy = true;
        self.status = format!("Uploading {}…", entry.file_name);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.cancel = Some(cancel_tx);
        // The archive's own folder: the one it was written to.
        let backup_dir = entry
            .path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.dir_for_cp(&cp));
        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let label = entry.file_name.clone();
                    let progress = out.clone();
                    let transfer = cloud::upload(&cp, &entry.path, &backup_dir, |line| {
                        let _ = progress.send(CloudInput::Progress(format!(
                            "Uploading {label}: {}",
                            cloud::strip_log_prefix(&line)
                        )));
                    });
                    // Dropping `transfer` drops the rclone child, which is
                    // spawned with `kill_on_drop`, so Cancel really stops it.
                    // The prune + listing after a finished upload are not
                    // cancellable: they are quick and leave MEGA consistent.
                    let uploaded = tokio::select! {
                        r = transfer => r.map_err(Failure::from),
                        _ = cancel_rx => Err(Failure::plain(CANCELLED)),
                    };
                    let r = async {
                        let name = uploaded?;
                        let pruned = cloud::prune(&cp).await.map_err(Failure::from)?;
                        let remote = cloud::list(&cp).await.map_err(Failure::from)?;
                        Ok::<_, Failure>((name, pruned, remote))
                    }
                    .await;
                    let _ = out.send(CloudInput::UploadDone(r, cp.remote_sub.clone()));
                })
                .drop_on_shutdown()
        });
    }

    /// Cancel any running timer and start a fresh one if an interval is set.
    fn rearm_timer(&mut self, sender: &ComponentSender<Self>) {
        if let Some(id) = self.upload_timer.take() {
            id.remove();
        }
        let minutes = self.upload_minutes();
        if minutes == 0 {
            return;
        }
        let sender = sender.clone();
        self.upload_timer = Some(glib::timeout_add_seconds_local(
            (minutes * 60) as u32,
            move || {
                sender.input(CloudInput::UploadTick);
                glib::ControlFlow::Continue
            },
        ));
    }

    fn upload_minutes(&self) -> u64 {
        self.ctx.state.borrow().cloud_upload_minutes
    }

    fn fail(&mut self, f: Failure) {
        if f.message == CANCELLED {
            self.status = CANCELLED.to_string();
        } else if f.session_lost {
            let _ = cloud::sign_out(&self.cp);
            self.forget_session(
                "Signed out of MEGA — the session expired or was revoked. Sign in again.",
            );
        } else {
            self.status = format!("Failed: {}", f.message);
        }
    }

    fn forget_session(&mut self, status: &str) {
        self.view = View::SignedOut;
        self.account = None;
        self.remote.clear();
        self.queue.clear();
        self.pending_restore = None;
        self.pending_delete = None;
        self.last_listed = None;
        self.status = status.to_string();
    }

    /// Cloud paths for `world`'s MEGA folder, keeping this page's rclone setup.
    fn cp_for(&self, world: &str) -> CloudPaths {
        let inst = self
            .ctx
            .instance(world)
            .unwrap_or_else(|| self.ctx.state.borrow().active().clone());
        let fresh = CloudPaths::new(&self.ctx.paths_for(&inst));
        CloudPaths {
            remote_sub: fresh.remote_sub,
            fingerprint: fresh.fingerprint,
            ..self.cp.clone()
        }
    }

    /// The local backup folder of the world `cp` belongs to.
    fn dir_for_cp(&self, cp: &CloudPaths) -> std::path::PathBuf {
        let st = self.ctx.state.borrow();
        let inst = st
            .instances
            .iter()
            .find(|i| i.namespace().map(str::to_string) == cp.remote_sub)
            .unwrap_or_else(|| st.active())
            .clone();
        drop(st);
        self.ctx.backup_dir_for(&inst)
    }

    /// Point `cp` at the selected world's folder; a different folder means
    /// the remote list is stale.
    fn bind_to_selected(&mut self, sender: &ComponentSender<Self>) {
        let world = self
            .selected
            .clone()
            .unwrap_or_else(|| self.ctx.state.borrow().active_instance.clone());
        let cp = self.cp_for(&world);
        if cp.remote_sub != self.cp.remote_sub {
            self.cp = cp;
            self.remote.clear();
            self.last_listed = None;
            self.pending_restore = None;
            self.pending_delete = None;
            self.rebuild(sender);
        }
    }

    fn rebuild(&mut self, sender: &ComponentSender<Self>) {
        for group in self.groups.drain(..) {
            self.page.remove(&group);
        }
        match self.view.clone() {
            View::Unavailable(msg) => self.add_unavailable_group(&msg, sender),
            View::SignedOut => {
                self.page.add(&self.signin_group);
                self.groups.push(self.signin_group.clone());
            }
            View::SignedIn => {
                self.add_account_group(sender);
                match self.selected.as_ref().and_then(|id| self.ctx.instance(id)) {
                    None => {
                        let s = sender.clone();
                        let list = world_list_group(
                            &self.ctx,
                            "Worlds on MEGA",
                            "Pick a world to see, upload or restore its MEGA backups. Each world has its own folder there.",
                            move |id| s.input(CloudInput::Pick(id)),
                        );
                        self.page.add(&list);
                        self.groups.push(list);
                    }
                    Some(inst) => {
                        let s = sender.clone();
                        let header = world_header(&self.ctx, &inst, "MEGA backups", move || {
                            s.input(CloudInput::Back)
                        });
                        self.page.add(&header);
                        self.groups.push(header);
                        self.add_remote_group(sender);
                    }
                }
            }
        }
    }

    fn add_unavailable_group(&mut self, msg: &str, sender: &ComponentSender<Self>) {
        let group = adw::PreferencesGroup::new();
        group.set_title("Cloud backups need rclone");
        group.set_description(Some(&format!(
            "{}\n\nInstall the rclone package with your package manager, then check again.",
            glib_escape(msg)
        )));
        let again = gtk::Button::with_label("Check again");
        again.set_halign(gtk::Align::Start);
        let s = sender.clone();
        again.connect_clicked(move |_| s.input(CloudInput::Probe));
        group.add(&again);
        self.page.add(&group);
        self.groups.push(group);
    }

    fn add_account_group(&mut self, sender: &ComponentSender<Self>) {
        let group = adw::PreferencesGroup::new();
        group.set_title("MEGA account");
        let row = adw::ActionRow::new();
        match &self.account {
            Some(a) => {
                row.set_title(&glib_escape(&a.email));
                row.set_subtitle(&format!(
                    "{} of {} used",
                    human_bytes(a.used_bytes),
                    human_bytes(a.total_bytes)
                ));
            }
            None => row.set_title("Signed in"),
        }
        let out = gtk::Button::with_label("Sign out");
        out.set_valign(gtk::Align::Center);
        out.set_sensitive(!self.busy);
        let s = sender.clone();
        out.connect_clicked(move |_| s.input(CloudInput::SignOut));
        row.add_suffix(&out);
        group.add(&row);

        let labels: Vec<&str> = UPLOAD_INTERVALS.iter().map(|(l, _)| *l).collect();
        let interval = adw::ComboRow::new();
        interval.set_title("Upload to MEGA");
        interval.set_subtitle(
            "On a timer, the newest local world and mods backups go up — independent of the local schedule. Runs only while this app is open.",
        );
        interval.set_model(Some(&gtk::StringList::new(&labels)));
        let current = self.upload_minutes();
        interval.set_selected(
            UPLOAD_INTERVALS
                .iter()
                .position(|(_, m)| *m == current)
                .unwrap_or(0) as u32,
        );
        let s = sender.clone();
        interval
            .connect_selected_notify(move |r| s.input(CloudInput::SetUploadInterval(r.selected())));
        group.add(&interval);

        self.page.add(&group);
        self.groups.push(group);
    }

    fn add_remote_group(&mut self, sender: &ComponentSender<Self>) {
        let group = adw::PreferencesGroup::new();
        group.set_title("On MEGA");
        group.set_description(Some(&format!(
            "The newest {CLOUD_KEEP} world and {CLOUD_KEEP} mods backups are kept; older ones are \
             deleted automatically."
        )));
        if self.remote.is_empty() {
            let row = adw::ActionRow::new();
            row.set_title("Nothing on MEGA yet");
            row.set_subtitle("Press “Back up to MEGA now” to make and upload the first one");
            group.add(&row);
        }
        for (idx, entry) in self.remote.iter().enumerate() {
            let row = adw::ActionRow::new();
            row.set_title(&glib_escape(&entry.name));
            let tag = if entry.automatic { "automatic · " } else { "" };
            row.set_subtitle(&format!(
                "{} · {tag}{} · {}",
                entry.kind.label(),
                human_bytes(entry.size_bytes),
                pretty_timestamp(&entry.timestamp)
            ));

            let armed_restore = self.pending_restore.as_deref() == Some(entry.name.as_str());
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
            restore.connect_clicked(move |_| s.input(CloudInput::Restore(idx)));
            row.add_suffix(&restore);

            let delete = if self.pending_delete.as_deref() == Some(entry.name.as_str()) {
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
            delete.connect_clicked(move |_| s.input(CloudInput::Delete(idx)));
            row.add_suffix(&delete);

            group.add(&row);
        }
        self.page.add(&group);
        self.groups.push(group);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_from_archive_names_read_like_dates() {
        assert_eq!(pretty_timestamp("2026-09-21_18-30-05"), "2026-09-21 18:30");
        assert_eq!(pretty_timestamp("weird"), "weird");
    }

    #[test]
    fn session_loss_is_detected_from_the_error_type() {
        let lost = Failure::from(Error::Cloud(CloudError::NotSignedIn));
        assert!(lost.session_lost);
        let other = Failure::from(Error::Cloud(CloudError::QuotaExceeded));
        assert!(!other.session_lost);
        assert!(other.message.contains("full"));
        assert!(!Failure::plain("x").session_lost);
    }
}
