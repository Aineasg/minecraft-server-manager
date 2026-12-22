//! Dashboard: start/stop the server, watch its memory, read the console, and
//! send commands.

use std::path::PathBuf;
use std::time::Duration;

use adw::prelude::*;
use mcsm_core::ops::backup::{self, BackupEntry};
use mcsm_core::ops::cloud::CloudPaths;
use mcsm_core::ops::server::{
    is_mod_conflict_line, scope_active, stop_orphan_scope, ServerConfig, ServerEvent, ServerHandle,
    Status, SCOPE_UNIT,
};
use relm4::prelude::*;
use tokio::sync::{mpsc, oneshot};

use crate::context::Context;
use crate::ui::widgets::gib;

/// Restart no more than this many times before giving up.
const MAX_RESTARTS: u32 = 3;

/// Cap on console lines held in the view. When it is exceeded the oldest are
/// dropped back to [`CONSOLE_TRIM_TO`]. This only bounds the scrollback the
/// widget has to render, so a long-running or chatty server can't grow it
/// without limit; the server's own rolling log is on disk in
/// `data/server/logs/` (written by the JVM, whose working directory is
/// `data/server`), so trimming the view loses nothing permanently.
const MAX_CONSOLE_LINES: i32 = 5_000;
const CONSOLE_TRIM_TO: i32 = 4_000;

/// How close to the bottom (in pixels) still counts as "following the tail".
///
/// This **must** comfortably exceed the console view's `bottom_margin` (8px).
/// `scroll_to_iter` with `use_align = false` scrolls the minimum distance to
/// bring the last line on screen, which parks the adjustment with that margin
/// still below the viewport — so a slack smaller than the margin makes the
/// "am I at the bottom?" check false immediately after our own scroll, follow
/// latches off after the first batch, and the console stops updating at all.
/// Erring large is the safe direction: it only means the view keeps following
/// when the user has scrolled up by a line or two.
const CONSOLE_FOLLOW_SLACK: f64 = 64.0;

/// Message from the model to the running supervisor task.
#[derive(Debug)]
enum Control {
    Console(String),
    Stop,
    /// Flush the world and archive it from inside the task that owns the server
    /// handle. Replies with the new backup's file name, or an error string.
    Backup {
        level: String,
        backup_dir: PathBuf,
        auto: bool,
        reply: oneshot::Sender<Result<BackupEntry, String>>,
    },
}

pub struct DashboardPage {
    ctx: Context,
    status: Status,
    hard_cap: Option<bool>,
    /// Sender into the live supervisor task; `Some` only while running.
    control: Option<mpsc::Sender<Control>>,
    mem_current_mib: u64,
    mem_peak_mib: u64,
    mem_max_mib: u64,
    /// Set while we are deliberately stopping, to suppress auto-restart.
    stopping: bool,
    /// A user-requested restart is in flight: relaunch even on a clean exit.
    pending_restart: bool,
    restart_count: u32,
    /// This launch printed its "Done (…)! For help" line. A server that exits
    /// before that failed to *start* — bad mods, bad config, wrong Java — and
    /// fails identically every time, so it is never auto-restarted.
    reached_running: bool,
    /// This launch's log showed Fabric refusing the mod set.
    mod_conflict: bool,
    /// A server scope is active that this app did not start (previous session,
    /// or launched by hand). We can stop it but cannot stream its console.
    orphan: bool,
    /// A backup task is running; a second one must not start (see [`Self::run_backup`]).
    backup_in_flight: bool,
    /// Set for the duration of a backup when its target folder fell back from
    /// an unwritable configured one, so the outcome message can explain it.
    backup_note: Option<String>,
    console: gtk::TextBuffer,
    console_view: gtk::TextView,
    /// Between an accepted Start and the JVM launch (Java check, mod
    /// updates). Counts as running for [`Context::running`].
    launching: bool,
    /// The current launch came from the Start button, not an auto-restart:
    /// only those run the "update mods before start" step.
    user_start: bool,
    /// The world whose output the console holds.
    shown_world: Option<String>,
    /// Picks the world Start runs; disabled while a server runs.
    world_row: adw::ComboRow,
    /// Instance ids in `world_row` order.
    world_ids: Vec<String>,
    /// Blocked while the picker is refilled, so a refill is never a pick.
    world_signal: Option<gtk::glib::SignalHandlerId>,
}

#[derive(Debug)]
pub enum DashboardInput {
    /// The world picker selected this row.
    PickWorld(u32),
    /// The Start button: a launch that may update mods first.
    StartClicked,
    Start,
    /// The "update mods before start" step finished; launch now.
    ModsUpdated(Result<mcsm_core::ops::mods::AutoUpdateOutcome, String>),
    /// Result of the `java -version` pre-flight kicked off by [`Start`].
    JavaChecked(Result<String, String>),
    Stop,
    Restart,
    SendCommand(String),
    ClearConsole,
    /// Settings or install state changed.
    Reload,
    /// A server scope from outside this app was found on startup.
    OrphanDetected,
    OrphanStopped(Result<(), String>),
    /// Take a manual world backup (routed here so it can flush a live server).
    BackupNow,
    /// The automatic-backup timer fired.
    AutoBackup,
    /// Send a console command to the running server (from the Player access page).
    RunCommand(String),
    BackupFinished {
        auto: bool,
        result: Result<BackupEntry, String>,
    },
    /// The mods-if-changed step that follows every successful world backup.
    /// `Ok(None)` means nothing in `mods/` moved since the last archive.
    ModsBackupFinished {
        auto: bool,
        result: Result<Option<BackupEntry>, String>,
    },
}

#[derive(Debug)]
pub enum DashboardOutput {
    OpenSettings,
    /// The world picker changed which world runs; every page should follow.
    WorldChosen,
    /// A backup attempt finished. `Ok` carries a status line for the Backups
    /// page (and means its list should refresh); `Err` carries the reason it
    /// failed, so the page the user triggered it from can show it.
    BackupDone(Result<String, String>),
    /// An archive (world or mods) was just written. The App forwards it to the
    /// Cloud page's upload queue and refreshes the Backups list. `automatic`
    /// is true for the auto-backup timer's archives.
    BackupCreated {
        /// The world the archive is of (the active one; switching waits for
        /// backups to finish).
        world: String,
        entry: BackupEntry,
        automatic: bool,
    },
}

#[relm4::component(pub)]
impl Component for DashboardPage {
    type Init = Context;
    type Input = DashboardInput;
    type Output = DashboardOutput;
    type CommandOutput = ServerEvent;

    view! {
        adw::PreferencesPage {
            add = &adw::PreferencesGroup {
                #[watch]
                set_title: &model.world_title(),

                #[wrap(Some)]
                set_header_suffix = &gtk::Box {
                    set_spacing: 6,

                    gtk::Button {
                        set_label: "Start",
                        set_tooltip_text: Some("Launch the server inside a memory-capped systemd scope"),
                        add_css_class: "suggested-action",
                        #[watch]
                        set_sensitive: model.can_start(),
                        connect_clicked => DashboardInput::StartClicked,
                    },
                    gtk::Button {
                        #[watch]
                        set_label: if model.orphan { "Stop external" } else { "Stop" },
                        set_tooltip_text: Some("Send `stop`, then force-stop if it does not exit in time"),
                        #[watch]
                        set_sensitive: model.is_active(),
                        connect_clicked => DashboardInput::Stop,
                    },
                    gtk::Button {
                        set_label: "Restart",
                        set_tooltip_text: Some("Stop the server and start it again with the current settings"),
                        #[watch]
                        set_sensitive: model.control.is_some(),
                        connect_clicked => DashboardInput::Restart,
                    },
                },

                #[local_ref]
                world_row -> adw::ComboRow {
                    set_title: "World",
                    set_subtitle: "Which world the Start button runs",
                },

                adw::ActionRow {
                    set_title: "Status",
                    set_tooltip_text: Some("Whether the kernel is enforcing the memory ceiling for this run"),
                    #[watch]
                    set_subtitle: model.status_detail(),
                    add_suffix = &gtk::Label {
                        add_css_class: "dim-label",
                        #[watch]
                        set_label: &model.status_text(),
                    },
                },

                adw::ActionRow {
                    set_title: "Memory (whole process tree)",
                    set_tooltip_text: Some("Live cgroup usage vs the hard cap, with the peak so far"),
                    #[watch]
                    set_subtitle: &model.memory_detail(),
                    #[watch]
                    set_visible: model.mem_max_mib > 0,
                    add_suffix = &gtk::LevelBar {
                        set_width_request: 220,
                        set_valign: gtk::Align::Center,
                        #[watch]
                        set_min_value: 0.0,
                        #[watch]
                        set_max_value: model.mem_max_mib.max(1) as f64,
                        #[watch]
                        set_value: model.mem_current_mib as f64,
                    },
                },
            },

            add = &adw::PreferencesGroup {
                set_title: "Console",
                set_vexpand: true,

                #[wrap(Some)]
                set_header_suffix = &gtk::Button {
                    set_label: "Clear",
                    set_tooltip_text: Some("Clear the console view (the server's own log stays in this world's logs folder)"),
                    connect_clicked => DashboardInput::ClearConsole,
                },

                gtk::ScrolledWindow {
                    set_vexpand: true,
                    set_min_content_height: 260,
                    add_css_class: "card",

                    #[local_ref]
                    console_view -> gtk::TextView {
                        set_editable: false,
                        set_monospace: true,
                        set_cursor_visible: false,
                        set_left_margin: 8,
                        set_right_margin: 8,
                        set_top_margin: 8,
                        set_bottom_margin: 8,
                        set_wrap_mode: gtk::WrapMode::WordChar,
                    },
                },

                gtk::Entry {
                    set_placeholder_text: Some("Type a server command and press Enter (e.g. say hello)"),
                    #[watch]
                    set_sensitive: model.control.is_some(),
                    connect_activate[sender] => move |entry| {
                        let text = entry.text().to_string();
                        if !text.trim().is_empty() {
                            sender.input(DashboardInput::SendCommand(text));
                            entry.set_text("");
                        }
                    },
                },
            },
        }
    }

    fn init(
        ctx: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let console = gtk::TextBuffer::new(None);
        let console_view = gtk::TextView::with_buffer(&console);
        let ctx_active = ctx.state.borrow().active_instance.clone();

        let mut model = DashboardPage {
            ctx,
            status: Status::Stopped,
            hard_cap: None,
            control: None,
            mem_current_mib: 0,
            mem_peak_mib: 0,
            mem_max_mib: 0,
            stopping: false,
            pending_restart: false,
            restart_count: 0,
            reached_running: false,
            mod_conflict: false,
            orphan: false,
            backup_in_flight: false,
            backup_note: None,
            console,
            console_view: console_view.clone(),
            launching: false,
            user_start: false,
            shown_world: Some(ctx_active),
            world_row: adw::ComboRow::new(),
            world_ids: Vec::new(),
            world_signal: None,
        };

        // Notice a server scope left behind by a previous (crashed) session or
        // started by hand. We cannot stream its console, but we can stop it.
        {
            let sender = sender.clone();
            relm4::spawn_local(async move {
                if scope_active().await {
                    sender.input(DashboardInput::OrphanDetected);
                }
            });
        }

        let world_row = model.world_row.clone();
        let s = sender.clone();
        model.world_signal =
            Some(world_row.connect_selected_notify(move |r| {
                s.input(DashboardInput::PickWorld(r.selected()))
            }));
        model.fill_worlds();
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        self.handle(msg, &sender);
        self.publish_running();
    }

    fn update_cmd(
        &mut self,
        event: Self::CommandOutput,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        self.handle_event(event, &sender);
        self.publish_running();
    }
}

impl DashboardPage {
    fn handle(&mut self, msg: DashboardInput, sender: &ComponentSender<Self>) {
        let sender = sender.clone();
        match msg {
            DashboardInput::PickWorld(i) => {
                let Some(id) = self.world_ids.get(i as usize).cloned() else {
                    return;
                };
                if id == self.ctx.state.borrow().active_instance {
                    return;
                }
                let current = self.ctx.state.borrow().active_instance.clone();
                if self.is_active()
                    || self.launching
                    || self.ctx.world_busy(&current)
                    || self.ctx.has_job(&id)
                {
                    self.append(
                        "[manager] Can't switch worlds while one is running or being changed.\n",
                    );
                    self.fill_worlds();
                    return;
                }
                self.ctx.state.borrow_mut().active_instance = id;
                let _ = self.ctx.save_state();
                let _ = sender.output(DashboardOutput::WorldChosen);
            }
            DashboardInput::StartClicked => {
                if self.control.is_some() || self.orphan || self.launching {
                    return;
                }
                self.user_start = true;
                self.handle(DashboardInput::Start, &sender);
            }
            DashboardInput::ModsUpdated(result) => {
                if self.control.is_some() || self.orphan {
                    self.launching = false;
                    self.user_start = false;
                    return;
                }
                match result {
                    Ok(outcome) => {
                        self.append(&format!(
                            "[manager] Mods: {}\n",
                            crate::ui::mods_page::describe_outcome(&outcome)
                        ));
                        for (name, from, to) in &outcome.report.updated {
                            self.append(&format!("[manager]   {name}: {from} → {to}\n"));
                        }
                        if let Some(archive) = outcome.archive {
                            self.append(&format!(
                                "[manager] Previous mods saved as {}; roll back on the Mods page.\n",
                                archive.file_name
                            ));
                            self.ctx
                                .state
                                .borrow_mut()
                                .active_mut()
                                .mod_updates
                                .last_rollback = Some(archive.file_name);
                            let _ = self.ctx.save_state();
                        }
                    }
                    Err(e) => self.append(&format!(
                        "[manager] Mod update skipped: {e}. Starting with the mods as they are.\n"
                    )),
                }
                self.launch(&sender);
            }
            DashboardInput::Start => {
                if self.control.is_some() || self.orphan {
                    return;
                }
                let active = self.ctx.state.borrow().active_instance.clone();
                if self.ctx.has_job(&active) {
                    self.user_start = false;
                    self.append(
                        "[manager] Not starting: a change to this world is still running \
                         (version change, mod update, backup or restore). Try again when it is done.\n",
                    );
                    return;
                }
                if !self.ctx.state.borrow().ready_to_launch() {
                    self.append("[manager] Server is not installed or the EULA is not accepted — open Settings.\n");
                    let _ = sender.output(DashboardOutput::OpenSettings);
                    return;
                }
                if !self.ctx.state.borrow().budget().feasible {
                    self.append(
                        "[manager] The memory ceiling is too low to run a server — raise it in Settings.\n",
                    );
                    let _ = sender.output(DashboardOutput::OpenSettings);
                    return;
                }
                self.launching = true;
                let java = self.ctx.state.borrow().java_command();
                self.append("[manager] Checking Java…\n");
                let sender = sender.clone();
                relm4::spawn(async move {
                    let r = mcsm_core::ops::server::check_java(&java)
                        .await
                        .map_err(|e| e.to_string());
                    sender.input(DashboardInput::JavaChecked(r));
                });
            }
            DashboardInput::JavaChecked(result) => {
                if self.control.is_some() || self.orphan {
                    self.launching = false;
                    self.user_start = false;
                    return;
                }
                match result {
                    Ok(banner) => {
                        self.append(&format!("[manager] {banner}\n"));
                        let (need, mc) = {
                            let st = self.ctx.state.borrow();
                            (st.active().java_min, st.active().minecraft_version.clone())
                        };
                        let have = mcsm_core::net::mojang::java_major(&banner);
                        if let (Some(need), Some(have)) = (need, have) {
                            if have < need {
                                self.launching = false;
                                self.user_start = false;
                                self.append(&format!(
                                    "[manager] Minecraft {} needs Java {need} or newer, but the configured Java is {have}. \
                                     Install Java {need}+ and set its path in Settings.\n",
                                    mc.unwrap_or_default()
                                ));
                                let _ = sender.output(DashboardOutput::OpenSettings);
                                return;
                            }
                        }
                        if std::mem::take(&mut self.user_start) {
                            if let Some(job) = self.mods_update_job() {
                                self.append(
                                    "[manager] Checking for mod updates before starting…\n",
                                );
                                let s = sender.clone();
                                relm4::spawn(async move {
                                    s.input(DashboardInput::ModsUpdated(job.await));
                                });
                                return;
                            }
                        }
                        self.launch(&sender);
                    }
                    Err(e) => {
                        self.launching = false;
                        self.user_start = false;
                        self.append(&format!(
                            "[manager] Java check failed: {e}\n\
                             [manager] Set a working Java path in Settings (Java 21+).\n"
                        ));
                        let _ = sender.output(DashboardOutput::OpenSettings);
                    }
                }
            }
            DashboardInput::Stop => {
                if self.orphan {
                    self.append("[manager] Stopping the external server scope…\n");
                    let s = sender.clone();
                    relm4::spawn_local(async move {
                        s.input(DashboardInput::OrphanStopped(
                            stop_orphan_scope().await.map_err(|e| e.to_string()),
                        ));
                    });
                    return;
                }
                self.stopping = true;
                self.pending_restart = false;
                self.restart_count = 0;
                self.send_control(Control::Stop);
            }
            DashboardInput::Restart => {
                self.append("[manager] Restarting…\n");
                self.stopping = false;
                self.pending_restart = true;
                self.restart_count = 0;
                self.send_control(Control::Stop);
            }
            DashboardInput::SendCommand(line) if line.contains(['\n', '\r']) => {
                self.append("[manager] Not sent: type one command per line.\n");
            }
            DashboardInput::SendCommand(line) => {
                self.append(&format!("> {line}\n"));
                if self.refuse_locked_command(&line) {
                    return;
                }
                self.send_control(Control::Console(line));
            }
            DashboardInput::ClearConsole => {
                self.console.set_text("");
                self.scroll_console();
            }
            DashboardInput::Reload => {
                self.fill_worlds();
                // The next Start reads settings fresh. A different world gets
                // a clean console: the old lines belong to the other server.
                let active = self.ctx.state.borrow().active_instance.clone();
                if self.shown_world.as_ref() != Some(&active) && !self.is_active() {
                    if self.shown_world.is_some() {
                        self.console.set_text("");
                        self.hard_cap = None;
                        self.mem_max_mib = 0;
                        self.mem_peak_mib = 0;
                        self.status = Status::Stopped;
                        let name = self.ctx.state.borrow().active().name.clone();
                        self.append(&format!("[manager] Now managing “{name}”.\n"));
                    }
                    self.shown_world = Some(active);
                }
            }
            DashboardInput::OrphanDetected => {
                self.orphan = true;
                self.status = Status::Running;
                self.append(&format!(
                    "[manager] A server is already running under {SCOPE_UNIT} (previous session or started by hand). \
                     Live console and memory are unavailable for it; use “Stop external” to shut it down.\n"
                ));
            }
            DashboardInput::OrphanStopped(result) => match result {
                Ok(()) => {
                    self.orphan = false;
                    self.status = Status::Stopped;
                    self.append("[manager] External server stopped.\n");
                }
                Err(e) => self.append(&format!("[manager] Could not stop it: {e}\n")),
            },
            DashboardInput::BackupNow => self.run_backup(false, &sender),
            DashboardInput::AutoBackup => self.run_backup(true, &sender),
            DashboardInput::RunCommand(cmd) => {
                if self.control.is_some() {
                    self.append(&format!("> {cmd}\n"));
                    if self.refuse_locked_command(&cmd) {
                        return;
                    }
                    self.send_control(Control::Console(cmd));
                } else {
                    self.append(&format!(
                        "[manager] `{cmd}` not sent — the server is not running.\n"
                    ));
                }
            }
            DashboardInput::BackupFinished { auto, result } => {
                let kind = if auto { "Auto-backup" } else { "Backup" };
                let note = self.backup_note.take();
                let outcome = match result {
                    Ok(entry) => {
                        self.append(&format!("[manager] {kind}: created {}\n", entry.file_name));
                        let name = entry.file_name.clone();
                        let _ = sender.output(DashboardOutput::BackupCreated {
                            world: self.ctx.state.borrow().active_instance.clone(),
                            entry,
                            automatic: auto,
                        });
                        // Mods next: archived only if the folder changed. The
                        // in-flight flag stays up until this finishes so the
                        // two archivers never overlap.
                        let paths = self.ctx.paths().clone();
                        let backup_dir = self.ctx.resolve_backup_dir().path;
                        let fingerprint = CloudPaths::new(&paths).fingerprint;
                        let s = sender.clone();
                        relm4::spawn(async move {
                            let result = backup::create_mods_if_changed(
                                &paths,
                                &backup_dir,
                                &fingerprint,
                                auto,
                            )
                            .await
                            .map_err(|e| e.to_string());
                            s.input(DashboardInput::ModsBackupFinished { auto, result });
                        });
                        Ok(match note {
                            Some(n) => format!("Backed up {name} — {n}"),
                            None => format!("Backed up {name}"),
                        })
                    }
                    Err(e) => {
                        self.backup_in_flight = false;
                        self.append(&format!("[manager] {kind} failed: {e}\n"));
                        Err(match note {
                            Some(n) => format!("{e} ({n})"),
                            None => e,
                        })
                    }
                };
                // Report the outcome to the page the user triggered it from —
                // the Backups page otherwise never learns why nothing appeared.
                let _ = sender.output(DashboardOutput::BackupDone(outcome));
            }
            DashboardInput::ModsBackupFinished { auto, result } => {
                self.backup_in_flight = false;
                match result {
                    Ok(Some(entry)) => {
                        self.append(&format!(
                            "[manager] Mods changed — created {}\n",
                            entry.file_name
                        ));
                        let _ = sender.output(DashboardOutput::BackupCreated {
                            world: self.ctx.state.borrow().active_instance.clone(),
                            entry,
                            automatic: auto,
                        });
                    }
                    Ok(None) => {}
                    Err(e) => self.append(&format!("[manager] Mods backup failed: {e}\n")),
                }
                if auto {
                    let keep = self.ctx.state.borrow().auto_backup_keep as usize;
                    match backup::prune_auto(&self.ctx.resolve_backup_dir().path, keep) {
                        Ok(n) if n > 0 => {
                            self.append(&format!("[manager] Pruned {n} old auto-backup(s).\n"));
                        }
                        Err(e) => {
                            self.append(&format!("[manager] Auto-backup prune failed: {e}\n"))
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn handle_event(&mut self, event: ServerEvent, sender: &ComponentSender<Self>) {
        match event {
            ServerEvent::Launched { hard_cap } => {
                self.hard_cap = Some(hard_cap);
                self.status = Status::Starting;
                self.reached_running = false;
                self.mod_conflict = false;
                self.append(if hard_cap {
                    "[manager] Launched inside a systemd scope with an enforced memory cap.\n"
                } else {
                    "[manager] user systemd unavailable — running WITHOUT a hard memory cap.\n"
                });
            }
            ServerEvent::LaunchFailed(why) => {
                self.control = None;
                self.launching = false;
                self.status = Status::Crashed;
                self.stopping = false;
                self.pending_restart = false;
                self.restart_count = 0;
                self.append(&format!("[manager] Could not start the server: {why}\n"));
            }
            ServerEvent::Status(s) => {
                self.reached_running |= s == Status::Running;
                self.status = s;
            }
            ServerEvent::Log(lines) => {
                self.mod_conflict |= lines.iter().any(|l| is_mod_conflict_line(l));
                let mut text = lines.join("\n");
                text.push('\n');
                self.append(&text);
            }
            ServerEvent::Memory {
                current_mib,
                peak_mib,
                max_mib,
                ..
            } => {
                self.mem_current_mib = current_mib;
                self.mem_peak_mib = peak_mib.unwrap_or(self.mem_peak_mib.max(current_mib));
                self.mem_max_mib = max_mib;
            }
            ServerEvent::Warning(w) => self.append(&format!("[manager] {w}\n")),
            ServerEvent::Exited { code, oom_killed } => {
                self.control = None;
                self.mem_current_mib = 0;
                let clean = code == Some(0);

                if oom_killed {
                    self.append("[manager] Server was OOM-killed. Lower the heap or remove mods before restarting.\n");
                    self.restart_count = 0;
                } else if clean {
                    self.append("[manager] Server stopped.\n");
                    self.restart_count = 0;
                } else {
                    self.append(&format!(
                        "[manager] Server exited unexpectedly (code {}).\n",
                        code.map_or_else(|| "signal".into(), |c| c.to_string())
                    ));
                }

                let startup_failure = !clean && !self.stopping && !self.reached_running;
                if startup_failure {
                    let mc = self
                        .ctx
                        .installed_versions()
                        .map(|(mc, _)| mc)
                        .unwrap_or_default();
                    self.append(&if self.mod_conflict {
                        format!(
                            "[manager] Fabric refused the installed mods: some are built for a \
                             different Minecraft version than this server ({mc}) or need a \
                             dependency that is missing — see the list above. Fix them on the \
                             Mods page (remove, or update to a {mc} build), or switch the \
                             Minecraft version on the Worlds page. Not restarting: it would fail the \
                             same way.\n"
                        )
                    } else {
                        "[manager] The server failed while starting up. Not restarting \
                         automatically: it would fail the same way — see the error above.\n"
                            .to_string()
                    });
                }

                let auto = self.ctx.state.borrow().auto_restart;
                let want_restart = self.pending_restart
                    || (!self.stopping && !clean && !oom_killed && !startup_failure && auto);
                self.pending_restart = false;

                if want_restart && self.restart_count < MAX_RESTARTS {
                    self.restart_count += 1;
                    let delay = Duration::from_secs(2u64.saturating_mul(self.restart_count.into()));
                    self.append(&format!(
                        "[manager] Auto-restart {}/{MAX_RESTARTS} in {}s…\n",
                        self.restart_count,
                        delay.as_secs()
                    ));
                    let sender = sender.clone();
                    relm4::spawn_local(async move {
                        tokio::time::sleep(delay).await;
                        sender.input(DashboardInput::Start);
                    });
                } else if want_restart {
                    self.append("[manager] Giving up after repeated failures.\n");
                    self.restart_count = 0;
                }
                self.stopping = false;
            }
        }
    }
}

impl DashboardPage {
    fn launch(&mut self, sender: &ComponentSender<Self>) {
        self.launching = false;
        self.stopping = false;
        // A locked world's files are put back in line before every start, so
        // hand edits of ops.json or server.properties never take effect.
        let active = self.ctx.state.borrow().active().clone();
        if let Some(lock) = self.ctx.cheat_lock(&active) {
            match mcsm_core::ops::cheat_lock::enforce(&self.ctx.paths(), &lock) {
                Ok(undone) => {
                    for line in undone {
                        self.append(&format!("[manager] No-cheat lock: {line}.\n"));
                    }
                }
                Err(e) => {
                    self.append(&format!(
                        "[manager] Not starting: the no-cheat lock could not be applied ({e}).\n"
                    ));
                    return;
                }
            }
        }
        self.spawn_supervisor(self.ctx.server_config(), sender);
    }

    /// `true` (and a console note) when the active world is locked and `line`
    /// is not one of the harmless commands.
    fn refuse_locked_command(&self, line: &str) -> bool {
        let active = self.ctx.state.borrow().active().clone();
        if self.ctx.cheat_lock(&active).is_none()
            || mcsm_core::ops::cheat_lock::command_allowed(line)
        {
            return false;
        }
        self.append(
            "[manager] Blocked: this world has the no-cheat lock. Only chat, list, kick, ban, \
             whitelist, save and stop commands can be sent.\n",
        );
        true
    }

    /// The "update mods before start" work for the active world, or `None`
    /// when its policy does not ask for it.
    fn mods_update_job(
        &self,
    ) -> Option<
        impl std::future::Future<Output = Result<mcsm_core::ops::mods::AutoUpdateOutcome, String>>,
    > {
        let policy = self.ctx.state.borrow().active().mod_updates.clone();
        if policy.mode != mcsm_core::instance::AutoUpdate::BeforeStart {
            return None;
        }
        let (mc, _) = self.ctx.installed_versions()?;
        let http = self.ctx.http.clone();
        let modrinth = self.ctx.modrinth.clone();
        let paths = self.ctx.paths();
        let backup_dir = self.ctx.resolve_backup_dir().path;
        Some(async move {
            mcsm_core::ops::mods::check_and_update(
                &http,
                &modrinth,
                &paths,
                &backup_dir,
                &mc,
                crate::context::MODRINTH_LOADER,
                &policy,
            )
            .await
            .map_err(|e| e.to_string())
        })
    }

    fn publish_running(&self) {
        let busy = self.control.is_some() || self.orphan || self.launching;
        self.ctx.running.set(busy);
        self.ctx.dashboard_busy.set(self.backup_in_flight);
        self.world_row
            .set_sensitive(!busy && self.world_ids.len() > 1);
    }

    /// Rebuild the world picker from the instance list.
    fn fill_worlds(&mut self) {
        let st = self.ctx.state.borrow();
        self.world_ids = st.instances.iter().map(|i| i.id.clone()).collect();
        let names: Vec<String> = st.instances.iter().map(|i| i.name.clone()).collect();
        let active = st
            .instances
            .iter()
            .position(|i| i.id == st.active_instance)
            .unwrap_or(0);
        drop(st);
        if let Some(id) = &self.world_signal {
            self.world_row.block_signal(id);
        }
        self.world_row
            .set_model(Some(&crate::ui::versions::string_list(&names)));
        self.world_row.set_selected(active as u32);
        if let Some(id) = &self.world_signal {
            self.world_row.unblock_signal(id);
        }
    }

    fn world_title(&self) -> String {
        format!("Server — {}", self.ctx.state.borrow().active().name)
    }

    fn can_start(&self) -> bool {
        let state = self.ctx.state.borrow();
        // An infeasible ceiling clamps the heap to zero, and `-Xmx0M` fails at
        // launch with a raw JVM error. Refuse here instead — Settings already
        // explains that the ceiling is too low.
        self.control.is_none()
            && !self.orphan
            && !self.launching
            && state.ready_to_launch()
            && state.budget().feasible
    }

    fn is_active(&self) -> bool {
        self.control.is_some() || self.orphan
    }

    fn status_text(&self) -> String {
        match self.status {
            Status::Stopped => "Stopped",
            Status::Starting => "Starting…",
            Status::Running => "Running",
            Status::Stopping => "Stopping…",
            Status::Crashed => "Crashed",
        }
        .to_string()
    }

    fn status_detail(&self) -> &'static str {
        match self.hard_cap {
            Some(true) => "Hard memory cap: enforced by systemd",
            Some(false) => "Hard memory cap: unavailable (no user systemd)",
            None => "Not started yet",
        }
    }

    fn memory_detail(&self) -> String {
        if self.mem_max_mib == 0 {
            return "Waiting for the first sample…".into();
        }
        format!(
            "{} / {}  ·  peak {}",
            gib(self.mem_current_mib),
            gib(self.mem_max_mib),
            gib(self.mem_peak_mib),
        )
    }

    fn append(&self, text: &str) {
        // Decide whether to follow the tail *before* inserting: afterwards the
        // adjustment's `upper` has already grown by the new lines and the view
        // would never read as "at the bottom".
        let follow = self.console_is_at_bottom();

        let mut end = self.console.end_iter();
        self.console.insert(&mut end, text);

        if self.console.line_count() > MAX_CONSOLE_LINES {
            let mut start = self.console.start_iter();
            if let Some(mut cut) = self
                .console
                .iter_at_line(self.console.line_count() - CONSOLE_TRIM_TO)
            {
                self.console.delete(&mut start, &mut cut);
            }
        }

        if follow {
            self.scroll_console();
        }
    }

    /// Whether the console view is parked at the bottom.
    ///
    /// This is what makes the console readable: a running server emits a log
    /// batch every 60 ms, and unconditionally scrolling to the end on each one
    /// snatches the view back from anyone trying to read further up. An
    /// un-realised view (no size yet) reports zeroes, which correctly counts as
    /// "at the bottom" so the first lines still follow.
    fn console_is_at_bottom(&self) -> bool {
        self.console_view
            .vadjustment()
            .is_none_or(|adj| adj.value() + adj.page_size() >= adj.upper() - CONSOLE_FOLLOW_SLACK)
    }

    fn scroll_console(&self) {
        let mut end = self.console.end_iter();
        self.console_view
            .scroll_to_iter(&mut end, 0.0, false, 0.0, 0.0);
    }

    fn send_control(&self, msg: Control) {
        if let Some(tx) = &self.control {
            let tx = tx.clone();
            relm4::spawn_local(async move {
                let _ = tx.send(msg).await;
            });
        }
    }

    /// Take a world backup. When a server is running this hands the job to the
    /// supervisor task so it can `save-all flush` first; otherwise it archives
    /// straight from disk. Either way the outcome comes back as
    /// [`DashboardInput::BackupFinished`].
    fn run_backup(&mut self, auto: bool, sender: &ComponentSender<Self>) {
        // `backup::create` documents that it is never run concurrently — it
        // sweeps stray `.part` files on entry, so two overlapping runs would
        // delete each other's scratch file, and same-second runs collide on the
        // archive name. Nothing else serialises them: the manual button and the
        // auto timer both land here and each spawns a detached task. This is
        // the one place that starts a backup, so the guard belongs here.
        if self.backup_in_flight {
            // The in-flight run will emit its own `BackupDone`, which clears the
            // Backups page's "busy" state — so this request is simply folded
            // into it rather than reported as a failure (the auto timer firing
            // mid-backup is normal, not an error).
            self.append("[manager] A backup is already running — skipping this one.\n");
            return;
        }
        let active = self.ctx.state.borrow().active_instance.clone();
        if self.ctx.has_job(&active) {
            // A restore or version change is rewriting the world right now;
            // an archive taken mid-way would be broken.
            self.append("[manager] Backup skipped: this world is being changed right now.\n");
            let _ = sender.output(DashboardOutput::BackupDone(Err(
                "this world is being changed right now (restore, version change or mod update)"
                    .to_string(),
            )));
            return;
        }
        self.backup_in_flight = true;

        let level = backup::level_name(&self.ctx.paths());
        // Use the folder that is actually writable now — the configured one may
        // point at a drive that is not mounted, or a path from another machine.
        let resolved = self.ctx.resolve_backup_dir();
        let backup_dir = resolved.path;
        if let Some(configured) = resolved.fell_back_from {
            self.append(&format!(
                "[manager] Backup folder {} is not writable — using {} instead.\n",
                configured.display(),
                backup_dir.display(),
            ));
            self.backup_note = Some(format!(
                "configured folder {} was not writable, saved to {}",
                configured.display(),
                backup_dir.display(),
            ));
        }
        self.append(&format!(
            "[manager] {} backup starting…\n",
            if auto { "Automatic" } else { "Manual" }
        ));

        if let Some(control) = &self.control {
            let control = control.clone();
            let sender = sender.clone();
            relm4::spawn(async move {
                let (reply_tx, reply_rx) = oneshot::channel();
                let sent = control
                    .send(Control::Backup {
                        level,
                        backup_dir,
                        auto,
                        reply: reply_tx,
                    })
                    .await
                    .is_ok();
                let result = if sent {
                    reply_rx
                        .await
                        .unwrap_or_else(|_| Err("backup task was dropped".into()))
                } else {
                    Err("server task is no longer running".into())
                };
                sender.input(DashboardInput::BackupFinished { auto, result });
            });
        } else {
            let paths = self.ctx.paths().clone();
            let sender = sender.clone();
            relm4::spawn(async move {
                let result = backup::create(&paths, &backup_dir, &level, auto)
                    .await
                    .map_err(|e| e.to_string());
                sender.input(DashboardInput::BackupFinished { auto, result });
            });
        }
    }

    fn spawn_supervisor(&mut self, config: ServerConfig, sender: &ComponentSender<Self>) {
        let (control_tx, mut control_rx) = mpsc::channel::<Control>(32);
        self.control = Some(control_tx);
        let paths = self.ctx.paths().clone();

        sender.command(move |out, shutdown| {
            shutdown
                .register(async move {
                    let (evt_tx, mut evt_rx) = mpsc::channel::<ServerEvent>(256);
                    let (handle, _outcome) = match ServerHandle::start(config, evt_tx).await {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = out.send(ServerEvent::LaunchFailed(e.to_string()));
                            return;
                        }
                    };

                    // The model drops its `Control` sender as soon as it sees
                    // `Exited`, so `control_rx` closes while the event stream is
                    // still draining its final Status/Log messages. A closed
                    // `recv()` resolves instantly on every poll, so this branch
                    // must be disabled rather than merely ignored — otherwise
                    // `select!` picks it every iteration and the task spins a
                    // core until `evt_rx` closes (which, if the cgroup outlives
                    // the JVM, may be a long time). Breaking instead would drop
                    // the handle and lose those last console lines.
                    let mut control_open = true;

                    // Archiving runs off this loop, not in it. `backup::create`
                    // shells out to `tar` for as long as the world takes —
                    // minutes on a real save — and awaiting that inside a
                    // `select!` arm stops `evt_rx` being drained for the whole
                    // run. The log pump and the memory sampler keep filling it
                    // (the channel holds 256 messages, so roughly fifteen
                    // seconds of coalesced console batches), and once it is full
                    // the pump blocks on `send`, the JVM's stdout pipe fills
                    // behind it, and the server itself stalls on its next log
                    // write. Spawning keeps the console and the memory readout
                    // live while a backup runs.
                    let mut backup_task: Option<tokio::task::JoinHandle<()>> = None;

                    loop {
                        tokio::select! {
                            maybe_ev = evt_rx.recv() => match maybe_ev {
                                Some(ev) => {
                                    if out.send(ev).is_err() {
                                        break;
                                    }
                                }
                                None => break,
                            },
                            maybe_ctl = control_rx.recv(), if control_open => match maybe_ctl {
                                Some(Control::Console(line)) => {
                                    if let Err(e) = handle.send_command(&line).await {
                                        let _ = out.send(ServerEvent::Warning(format!(
                                            "Not sent: {e}"
                                        )));
                                    }
                                }
                                Some(Control::Stop) => handle.stop().await,
                                Some(Control::Backup { level, backup_dir, auto, reply }) => {
                                    // `backup::create` must never overlap itself
                                    // — it sweeps stray `.part` scratch files on
                                    // entry, so two runs would eat each other's.
                                    // The Dashboard's `backup_in_flight` flag is
                                    // the primary guard; this is the one that
                                    // still holds now the work is detached.
                                    if backup_task.as_ref().is_some_and(|t| !t.is_finished()) {
                                        let _ = reply.send(Err(
                                            "a backup is already running".to_string(),
                                        ));
                                    } else {
                                        // Flushing needs the handle and returns
                                        // at once, so it stays inline.
                                        let _ = handle.send_command("save-all flush").await;
                                        let paths = paths.clone();
                                        backup_task = Some(relm4::spawn(async move {
                                            tokio::time::sleep(Duration::from_secs(2)).await;
                                            let r = backup::create(&paths, &backup_dir, &level, auto)
                                                .await
                                                .map_err(|e| e.to_string());
                                            let _ = reply.send(r);
                                        }));
                                    }
                                }
                                None => control_open = false,
                            },
                        }
                    }
                    // The event stream ends when the server exits, which can
                    // easily happen part-way through a backup — let the archive
                    // finish rather than leaving a `.part` behind and telling
                    // the user the backup was dropped. (On app quit this future
                    // is dropped instead, and the process is going away with it.)
                    if let Some(task) = backup_task {
                        let _ = task.await;
                    }
                    drop(handle);
                })
                .drop_on_shutdown()
        });
    }
}
