//! Settings shared by every world: the memory budget and JVM, the `java`
//! binary, the EULA, and the backup folder. Each world's Minecraft version is
//! chosen on the Worlds page.

use std::path::PathBuf;
use std::time::Duration;

use adw::prelude::*;
use mcsm_core::memory::MemoryBudget;
use mcsm_core::state::GcPreset;
use relm4::gtk::gio;
use relm4::prelude::*;

use crate::context::{Context, LAUNCHER_JAR};
use crate::ui::versions::string_list;
use crate::ui::widgets::gib;

pub struct SettingsPage {
    ctx: Context,
    /// Outcome of the last action on this page.
    status_line: String,
    /// Created once; the heap bounds are adjusted in place when the ceiling
    /// changes, never rebuilt on every view update.
    ceiling_adj: gtk::Adjustment,
    heap_adj: gtk::Adjustment,
    /// Bumped on every keystroke in the Java-path field; the debounced save
    /// only writes when the generation it captured is still current, so typing
    /// a path does not fsync `state.toml` on every character.
    save_generation: u64,
}

#[derive(Debug)]
pub enum SettingsInput {
    EulaToggled(bool),
    AutoRestartToggled(bool),
    GcSelected(u32),
    TotalCeilingChanged(f64),
    HeapChanged(f64),
    JavaPathEdited(String),
    SaveJvm,
    /// Debounced write of the Java-path edit; carries the generation it was
    /// scheduled at so stale timers become no-ops.
    FlushState(u64),
    BackupDirEdited(String),
    BrowseBackupDir,
    /// The world list changed: keep every world's eula.txt in step.
    Reload,
}

#[derive(Debug)]
pub enum SettingsOutput {
    /// Settings that affect other pages / the banner changed.
    Changed,
    /// The backup folder was changed; the Backups page should reload.
    BackupDirChanged,
}

#[relm4::component(pub)]
impl Component for SettingsPage {
    type Init = Context;
    type Input = SettingsInput;
    type Output = SettingsOutput;
    type CommandOutput = SettingsInput;

    view! {
        adw::PreferencesPage {
            add = &adw::PreferencesGroup {
                set_title: "Settings for every world",
                #[watch]
                set_description: Some(if model.status_line.is_empty() {
                    "Memory, Java, the EULA and the backup folder apply to all worlds. Each world's Minecraft version is set on the Worlds page."
                } else {
                    model.status_line.as_str()
                }),
            },

            add = &adw::PreferencesGroup {
                set_title: "Memory",
                #[watch]
                set_description: Some(model.budget_description().as_str()),

                adw::SpinRow {
                    set_title: "Total ceiling (GiB)",
                    set_subtitle: "Hard limit for the app, the JVM and the world combined",
                    set_adjustment: Some(&model.ceiling_adj),
                    connect_value_notify[sender] => move |row| {
                        sender.input(SettingsInput::TotalCeilingChanged(row.value()));
                    },
                },

                adw::SpinRow {
                    set_title: "Java heap -Xmx (MiB)",
                    #[watch]
                    set_subtitle: &format!(
                        "Allowed range {}–{} MiB for this ceiling",
                        model.budget().xmx_min_mib.min(model.budget().xmx_max_mib),
                        model.budget().xmx_max_mib
                    ),
                    set_adjustment: Some(&model.heap_adj),
                    connect_value_notify[sender] => move |row| {
                        sender.input(SettingsInput::HeapChanged(row.value()));
                    },
                },

                #[name = "gc_row"]
                adw::ComboRow {
                    set_title: "GC flags",
                    set_model: Some(&string_list(&["Aikar's flags (no AlwaysPreTouch)", "Basic (-Xms/-Xmx only)"])),
                    #[watch]
                    #[block_signal(gc_selected)]
                    set_selected: match model.ctx.state.borrow().gc_preset { GcPreset::Aikar => 0, GcPreset::Basic => 1 },
                    connect_selected_notify[sender] => move |row| {
                        sender.input(SettingsInput::GcSelected(row.selected()));
                    } @gc_selected,
                },

                adw::SwitchRow {
                    set_title: "Auto-restart on crash",
                    set_subtitle: "Never restarts after an out-of-memory kill",
                    #[watch]
                    set_active: model.ctx.state.borrow().auto_restart,
                    connect_active_notify[sender] => move |row| {
                        sender.input(SettingsInput::AutoRestartToggled(row.is_active()));
                    },
                },
            },

            add = &adw::PreferencesGroup {
                set_title: "Java",

                #[name = "java_row"]
                adw::EntryRow {
                    set_title: "java binary (blank = use PATH)",
                    #[watch]
                    #[block_signal(java_edited)]
                    set_text: &model.ctx.state.borrow().java_path
                        .as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                    connect_changed[sender] => move |row| {
                        sender.input(SettingsInput::JavaPathEdited(row.text().to_string()));
                    } @java_edited,
                },

                adw::ActionRow {
                    set_title: "Apply Java &amp; memory changes",
                    add_suffix = &gtk::Button {
                        set_valign: gtk::Align::Center,
                        set_label: "Save",
                        connect_clicked => SettingsInput::SaveJvm,
                    },
                },
            },

            add = &adw::PreferencesGroup {
                set_title: "Minecraft EULA",

                adw::SwitchRow {
                    set_title: "I accept the Minecraft EULA",
                    set_subtitle: "https://aka.ms/MinecraftEULA — required before the server can start",
                    #[watch]
                    set_active: model.ctx.state.borrow().eula_accepted,
                    connect_active_notify[sender] => move |row| {
                        sender.input(SettingsInput::EulaToggled(row.is_active()));
                    },
                },
            },

            add = &adw::PreferencesGroup {
                set_title: "Backups",
                set_description: Some(
                    "World backups are written here. The default is your Documents folder, so deleting or moving the app folder never loses a world.",
                ),

                #[name = "backup_dir_row"]
                adw::EntryRow {
                    set_title: "Backup folder",
                    #[watch]
                    #[block_signal(backup_dir_edited)]
                    set_text: &model.ctx.base_backup_dir().display().to_string(),
                    connect_changed[sender] => move |row| {
                        sender.input(SettingsInput::BackupDirEdited(row.text().to_string()));
                    } @backup_dir_edited,
                    add_suffix = &gtk::Button {
                        set_valign: gtk::Align::Center,
                        set_icon_name: "folder-open-symbolic",
                        set_tooltip_text: Some("Choose a folder"),
                        connect_clicked => SettingsInput::BrowseBackupDir,
                    },
                },
            },

            add = &adw::PreferencesGroup {
                set_title: "About",

                adw::ActionRow {
                    set_title: "Minecraft Server Manager",
                    set_subtitle: concat!("Version ", env!("CARGO_PKG_VERSION")),
                },
                adw::ActionRow {
                    set_title: "Source",
                    set_subtitle: "https://github.com/Aineasg/minecraft-server-manager",
                },
                adw::ActionRow {
                    set_title: "Licence — GNU Affero GPL v3 or later",
                    set_subtitle: "Free software with NO WARRANTY. Any modified version you distribute or make available over a network must also be released under the AGPL.",
                    set_subtitle_lines: 3,
                },
            },
        }
    }

    fn init(
        ctx: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let state = ctx.state.borrow();
        let budget = state.budget();
        let ceiling_adj = gtk::Adjustment::new(
            state.memory.total_mib as f64 / 1024.0,
            2.0,
            64.0,
            1.0,
            1.0,
            0.0,
        );
        let heap_adj = gtk::Adjustment::new(
            budget.xmx_mib as f64,
            budget.xmx_min_mib.min(budget.xmx_max_mib) as f64,
            budget.xmx_max_mib as f64,
            256.0,
            256.0,
            0.0,
        );
        let model = SettingsPage {
            status_line: String::new(),
            ceiling_adj,
            heap_adj,
            save_generation: 0,
            ctx: ctx.clone(),
        };
        drop(state);

        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            SettingsInput::Reload => self.sync_eula_file(),
            SettingsInput::EulaToggled(on) => {
                self.ctx.state.borrow_mut().eula_accepted = on;
                let _ = self.ctx.save_state();
                self.sync_eula_file();
                let _ = sender.output(SettingsOutput::Changed);
            }
            SettingsInput::AutoRestartToggled(on) => {
                self.ctx.state.borrow_mut().auto_restart = on;
                let _ = self.ctx.save_state();
            }
            SettingsInput::GcSelected(idx) => {
                self.ctx.state.borrow_mut().gc_preset = if idx == 0 {
                    GcPreset::Aikar
                } else {
                    GcPreset::Basic
                };
                let _ = self.ctx.save_state();
            }
            SettingsInput::TotalCeilingChanged(gib_value) => {
                let mib = (gib_value * 1024.0).round() as u64;
                if self.ctx.state.borrow().memory.total_mib == mib {
                    return; // notify fired with an unchanged value
                }
                {
                    let mut st = self.ctx.state.borrow_mut();
                    st.memory.total_mib = mib;
                    // Re-clamp any explicit heap request into the new budget.
                    if let Some(x) = st.memory.xmx_mib {
                        st.memory.xmx_mib = Some(MemoryBudget::new(mib, Some(x)).xmx_mib);
                    }
                }
                self.sync_heap_adjustment();
                // Written straight away, not debounced: a spinner steps once per
                // click (1 GiB / 256 MiB), and closing the window right after an
                // edit must not lose it — the whole point of this fix.
                let _ = self.ctx.save_state();
            }
            SettingsInput::HeapChanged(mib) => {
                let total = self.ctx.state.borrow().memory.total_mib;
                let clamped = MemoryBudget::new(total, Some(mib.round() as u64)).xmx_mib;
                if self.ctx.state.borrow().memory.xmx_mib == Some(clamped) {
                    return;
                }
                self.ctx.state.borrow_mut().memory.xmx_mib = Some(clamped);
                self.sync_heap_adjustment();
                let _ = self.ctx.save_state();
            }
            SettingsInput::JavaPathEdited(text) => {
                let trimmed = text.trim();
                let new = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
                if self.ctx.state.borrow().java_path == new {
                    return;
                }
                self.ctx.state.borrow_mut().java_path = new;
                self.schedule_save(&sender);
            }
            SettingsInput::FlushState(generation) => {
                // A newer edit came in while this timer was pending; let its
                // own flush do the write.
                if generation == self.save_generation {
                    let _ = self.ctx.save_state();
                }
            }
            SettingsInput::SaveJvm => {
                // Cancel any pending debounced write — this is the immediate one.
                self.save_generation = self.save_generation.wrapping_add(1);
                let _ = self.ctx.save_state();
                self.status_line = "Java & memory settings saved.".to_string();
                let _ = sender.output(SettingsOutput::Changed);
            }
            SettingsInput::BackupDirEdited(text) => {
                let expanded = expand_tilde(text.trim());
                let new = (!expanded.as_os_str().is_empty()).then_some(expanded);
                if self.ctx.state.borrow().backup_dir == new {
                    return;
                }
                self.ctx.state.borrow_mut().backup_dir = new;
                let _ = self.ctx.save_state();
                self.status_line = format!(
                    "Backups will be saved to {}",
                    self.ctx.base_backup_dir().display()
                );
                let _ = sender.output(SettingsOutput::BackupDirChanged);
            }
            SettingsInput::BrowseBackupDir => {
                let dialog = gtk::FileDialog::builder()
                    .title("Choose the backup folder")
                    .modal(true)
                    .build();
                let start = self.ctx.base_backup_dir();
                if start.is_dir() {
                    dialog.set_initial_folder(Some(&gio::File::for_path(&start)));
                }
                let s = sender.clone();
                dialog.select_folder(gtk::Window::NONE, gio::Cancellable::NONE, move |res| {
                    if let Ok(Some(path)) = res.map(|f| f.path()) {
                        s.input(SettingsInput::BackupDirEdited(path.display().to_string()));
                    }
                });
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

impl SettingsPage {
    fn budget(&self) -> MemoryBudget {
        self.ctx.state.borrow().budget()
    }

    /// Persist settings after a short quiet period. Successive keystrokes in the
    /// Java-path field coalesce into one write: each bumps the generation, and
    /// only the last timer to fire still matches.
    fn schedule_save(&mut self, sender: &ComponentSender<Self>) {
        self.save_generation = self.save_generation.wrapping_add(1);
        let generation = self.save_generation;
        sender.oneshot_command(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            SettingsInput::FlushState(generation)
        });
    }

    /// Move the heap spinner's bounds and value to match the current budget,
    /// in place (the adjustment is never rebuilt).
    fn sync_heap_adjustment(&self) {
        let b = self.budget();
        self.heap_adj
            .set_lower(b.xmx_min_mib.min(b.xmx_max_mib) as f64);
        self.heap_adj.set_upper(b.xmx_max_mib as f64);
        self.heap_adj.set_value(b.xmx_mib as f64);
    }

    fn budget_description(&self) -> String {
        let b = self.budget();
        let cap = if b.feasible {
            format!(
                "systemd scope: MemoryHigh {} · MemoryMax {} · projected JVM RSS {}",
                gib(b.scope_high_mib),
                gib(b.scope_max_mib),
                gib(b.projected_jvm_rss_mib()),
            )
        } else {
            "This ceiling is too low to run a server — raise it.".to_string()
        };
        cap
    }

    /// Write `eula.txt` into every world that has a server installed, so
    /// accepting once covers them all.
    fn sync_eula_file(&self) {
        let accepted = self.ctx.state.borrow().eula_accepted;
        let body = format!(
            "# Managed by minecraft-server-manager\n# https://aka.ms/MinecraftEULA\neula={accepted}\n"
        );
        let instances = self.ctx.state.borrow().instances.clone();
        for inst in &instances {
            let paths = self.ctx.paths_for(inst);
            if paths.server_file(LAUNCHER_JAR).is_file() {
                let _ =
                    mcsm_core::util::write_atomic(&paths.server_file("eula.txt"), body.as_bytes());
            }
        }
    }
}

/// Expand a leading `~` / `~/` to `$HOME` so hand-typed paths behave.
fn expand_tilde(input: &str) -> PathBuf {
    match (
        input.strip_prefix("~/"),
        input == "~",
        std::env::var_os("HOME"),
    ) {
        (Some(rest), _, Some(home)) => PathBuf::from(home).join(rest),
        (_, true, Some(home)) => PathBuf::from(home),
        _ => PathBuf::from(input),
    }
}
