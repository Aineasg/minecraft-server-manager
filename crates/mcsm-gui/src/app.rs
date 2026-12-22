//! The main window: a sidebar that switches between pages held in an
//! `adw::ViewStack`, plus a banner for "install a server / accept the EULA".

use adw::prelude::*;
use relm4::prelude::*;

use crate::context::Context;
use crate::ui::access_page::{AccessInput, AccessOutput, AccessPage};
use crate::ui::backups_page::{BackupsInput, BackupsOutput, BackupsPage};
use crate::ui::cloud_page::{CloudInput, CloudOutput, CloudPage};
use crate::ui::dashboard::{DashboardInput, DashboardOutput, DashboardPage};
use crate::ui::mods_page::{ModsInput, ModsPage};
use crate::ui::properties_page::{PropertiesInput, PropertiesPage};
use crate::ui::settings_page::{SettingsInput, SettingsOutput, SettingsPage};
use crate::ui::widgets::glib_escape;
use crate::ui::worlds_page::{WorldsInput, WorldsOutput, WorldsPage};

/// `(stack id, sidebar label, hover description)` in sidebar order.
const PAGES: [(&str, &str, &str); 8] = [
    (
        "dashboard",
        "Dashboard",
        "Start, stop and restart the server, watch its memory, read the console and send commands",
    ),
    (
        "worlds",
        "Worlds",
        "Your separate worlds, each with its own version, mods and settings: create, copy, change version, rename, delete",
    ),
    (
        "mods",
        "Mods",
        "Pick a world, then manage its mods: updates, install from Modrinth, enable/disable, remove",
    ),
    (
        "properties",
        "Properties",
        "Pick a world, then edit its server.properties and level.dat settings (hardcore)",
    ),
    (
        "access",
        "Player access",
        "Pick a world, then manage its operators, whitelist and bans",
    ),
    (
        "backups",
        "Backups",
        "Automatic backup schedule, plus each world's backups: create, restore, delete",
    ),
    (
        "cloud",
        "Cloud",
        "Each world's backups on your MEGA account: upload and restore",
    ),
    (
        "settings",
        "Settings",
        "Settings for every world: memory budget, Java, EULA, backup folder",
    ),
];
const SETTINGS_INDEX: i32 = 7;
const WORLDS_INDEX: i32 = 1;

pub struct AppInit {
    pub context: Context,
}

pub struct App {
    ctx: Context,
    dashboard: Controller<DashboardPage>,
    worlds: Controller<WorldsPage>,
    mods: Controller<ModsPage>,
    properties: Controller<PropertiesPage>,
    access: Controller<AccessPage>,
    backups: Controller<BackupsPage>,
    cloud: Controller<CloudPage>,
    settings: Controller<SettingsPage>,
    stack: adw::ViewStack,
    banner: adw::Banner,
    sidebar: gtk::ListBox,
    title: adw::WindowTitle,
}

#[derive(Debug)]
pub enum AppMsg {
    ShowPage(i32),
    RefreshBanner,
    /// The banner's button: go where the problem is fixed.
    BannerClicked,
    /// Backups page asked for a manual backup.
    BackupNow,
    /// Auto-backup timer fired.
    AutoBackup,
    /// A backup was taken; refresh the Backups list.
    ReloadBackups,
    /// A backup attempt finished — hand the outcome to the Backups page.
    BackupDone(Result<String, String>),
    /// A world or mods archive was just written (manual or automatic).
    BackupCreated {
        world: String,
        entry: mcsm_core::ops::backup::BackupEntry,
        automatic: bool,
    },
    /// Player access page wants a console command run on the live server.
    RunServerCommand(String),
    /// Open the data folder in the file manager.
    OpenDataFolder,
    /// The active world changed: reload every page.
    WorldSwitched,
    /// World names or the list changed.
    WorldsChanged,
    /// The Backups page archived a world that is not running.
    WorldBackedUp(String, Vec<mcsm_core::ops::backup::BackupEntry>),
}

#[relm4::component(pub)]
impl Component for App {
    type Init = AppInit;
    type Input = AppMsg;
    type Output = ();
    type CommandOutput = ();

    view! {
        adw::ApplicationWindow {
            set_title: Some("Minecraft Server Manager"),
            set_default_width: 1040,
            set_default_height: 720,

            adw::NavigationSplitView {
                set_max_sidebar_width: 260.0,

                #[wrap(Some)]
                set_sidebar = &adw::NavigationPage {
                    set_title: "Minecraft Server Manager",
                    #[wrap(Some)]
                    set_child = &adw::ToolbarView {
                        add_top_bar = &adw::HeaderBar {
                            set_title_widget: Some(&title),
                        },
                        #[wrap(Some)]
                        set_content = &gtk::ScrolledWindow {
                            set_hscrollbar_policy: gtk::PolicyType::Never,
                            #[local_ref]
                            sidebar_list -> gtk::ListBox {
                                add_css_class: "navigation-sidebar",
                                connect_row_activated[sender] => move |_, row| {
                                    sender.input(AppMsg::ShowPage(row.index()));
                                },
                            },
                        },
                    },
                },

                #[wrap(Some)]
                set_content = &adw::NavigationPage {
                    set_title: "Server",
                    #[wrap(Some)]
                    set_child = &adw::ToolbarView {
                        add_top_bar = &adw::HeaderBar {
                            pack_end = &gtk::Button {
                                set_icon_name: "folder-symbolic",
                                set_tooltip_text: Some("Open this world's folder (world, mods, config)"),
                                connect_clicked => AppMsg::OpenDataFolder,
                            },
                        },
                        #[wrap(Some)]
                        set_content = &gtk::Box {
                            set_orientation: gtk::Orientation::Vertical,

                            #[local_ref]
                            banner -> adw::Banner {
                                connect_button_clicked => AppMsg::BannerClicked,
                            },

                            #[local_ref]
                            stack -> adw::ViewStack {
                                set_vexpand: true,
                            },
                        },
                    },
                },
            }
        }
    }

    fn init(
        init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let ctx = init.context;

        let dashboard =
            DashboardPage::builder()
                .launch(ctx.clone())
                .forward(sender.input_sender(), |out| match out {
                    DashboardOutput::OpenSettings => AppMsg::ShowPage(SETTINGS_INDEX),
                    DashboardOutput::WorldChosen => AppMsg::WorldSwitched,
                    DashboardOutput::BackupDone(result) => AppMsg::BackupDone(result),
                    DashboardOutput::BackupCreated {
                        world,
                        entry,
                        automatic,
                    } => AppMsg::BackupCreated {
                        world,
                        entry,
                        automatic,
                    },
                });
        let worlds = WorldsPage::builder().launch(ctx.clone()).forward(
            sender.input_sender(),
            |out| match out {
                WorldsOutput::Switched => AppMsg::WorldSwitched,
                WorldsOutput::Changed => AppMsg::WorldsChanged,
            },
        );
        let mods = ModsPage::builder().launch(ctx.clone()).detach();
        let properties = PropertiesPage::builder().launch(ctx.clone()).detach();
        let access = AccessPage::builder().launch(ctx.clone()).forward(
            sender.input_sender(),
            |out| match out {
                AccessOutput::RunCommand(cmd) => AppMsg::RunServerCommand(cmd),
            },
        );
        let backups =
            BackupsPage::builder()
                .launch(ctx.clone())
                .forward(sender.input_sender(), |out| match out {
                    BackupsOutput::BackupNowRequested => AppMsg::BackupNow,
                    BackupsOutput::AutoBackupDue => AppMsg::AutoBackup,
                    BackupsOutput::Created(world, entries) => AppMsg::WorldBackedUp(world, entries),
                });
        let cloud = CloudPage::builder().launch(ctx.clone()).forward(
            sender.input_sender(),
            |out| match out {
                CloudOutput::BackupNowRequested => AppMsg::BackupNow,
                CloudOutput::LocalBackupsChanged => AppMsg::ReloadBackups,
            },
        );
        let settings =
            SettingsPage::builder()
                .launch(ctx.clone())
                .forward(sender.input_sender(), |out| match out {
                    SettingsOutput::Changed => AppMsg::RefreshBanner,
                    SettingsOutput::BackupDirChanged => AppMsg::ReloadBackups,
                });

        let stack = adw::ViewStack::new();
        let banner = adw::Banner::new("");
        let sidebar_list = gtk::ListBox::new();
        let title = adw::WindowTitle::new("Minecraft Server Manager", "");

        let model = App {
            ctx,
            dashboard,
            worlds,
            mods,
            properties,
            access,
            backups,
            cloud,
            settings,
            stack: stack.clone(),
            banner: banner.clone(),
            sidebar: sidebar_list.clone(),
            title: title.clone(),
        };

        let widgets = view_output!();

        for (id, title, description) in PAGES {
            let child: &gtk::Widget = match id {
                "dashboard" => model.dashboard.widget().upcast_ref(),
                "worlds" => model.worlds.widget().upcast_ref(),
                "mods" => model.mods.widget().upcast_ref(),
                "properties" => model.properties.widget().upcast_ref(),
                "access" => model.access.widget().upcast_ref(),
                "backups" => model.backups.widget().upcast_ref(),
                "cloud" => model.cloud.widget().upcast_ref(),
                "settings" => model.settings.widget().upcast_ref(),
                _ => unreachable!(),
            };
            model.stack.add_titled(child, Some(id), title);

            let label = gtk::Label::new(Some(title));
            label.set_xalign(0.0);
            label.set_margin_top(8);
            label.set_margin_bottom(8);
            label.set_margin_start(6);
            label.set_tooltip_text(Some(description));
            sidebar_list.append(&label);
        }
        if let Some(first) = sidebar_list.row_at_index(0) {
            sidebar_list.select_row(Some(&first));
        }

        model.refresh_banner();
        model.refresh_title();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, _sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            AppMsg::ShowPage(index) => {
                let Some((id, ..)) = PAGES.get(index.max(0) as usize) else {
                    return;
                };
                self.stack.set_visible_child_name(id);
                // Switching the stack does not move the sidebar's selection, so
                // a page opened from somewhere else — the EULA/install banner,
                // or the Dashboard bouncing the user to Settings — would leave
                // the sidebar highlighting whichever row was last clicked.
                // Only `row_activated` is wired up, so selecting here cannot
                // loop back into this message.
                if let Some(row) = self.sidebar.row_at_index(index) {
                    if !row.is_selected() {
                        self.sidebar.select_row(Some(&row));
                    }
                }
                self.reload_page(id);
            }
            AppMsg::RefreshBanner => self.refresh_banner(),
            AppMsg::BannerClicked => {
                let target = if self.ctx.state.borrow().active().installed() {
                    SETTINGS_INDEX
                } else {
                    WORLDS_INDEX
                };
                self.update(AppMsg::ShowPage(target), _sender, _root);
            }
            AppMsg::BackupNow => {
                let _ = self.dashboard.sender().send(DashboardInput::BackupNow);
            }
            AppMsg::AutoBackup => {
                let _ = self.dashboard.sender().send(DashboardInput::AutoBackup);
            }
            AppMsg::ReloadBackups => {
                let _ = self.backups.sender().send(BackupsInput::Reload);
            }
            AppMsg::BackupDone(result) => {
                let _ = self.backups.sender().send(BackupsInput::BackupDone(result));
            }
            AppMsg::BackupCreated {
                world,
                entry,
                automatic,
            } => {
                let _ = self.backups.sender().send(BackupsInput::Reload);
                let _ = self.cloud.sender().send(CloudInput::Enqueue {
                    world,
                    entry,
                    automatic,
                });
            }
            AppMsg::WorldBackedUp(world, entries) => {
                for entry in entries {
                    let _ = self.cloud.sender().send(CloudInput::Enqueue {
                        world: world.clone(),
                        entry,
                        automatic: false,
                    });
                }
            }
            AppMsg::RunServerCommand(cmd) => {
                let _ = self
                    .dashboard
                    .sender()
                    .send(DashboardInput::RunCommand(cmd));
            }
            AppMsg::OpenDataFolder => {
                // Nowhere on this window to show a one-off message; the
                // helper already logs it, and the Backups page has its own
                // status line for the same action.
                crate::ui::widgets::open_folder(&self.ctx.paths().server, |_| {});
            }
            AppMsg::WorldSwitched => {
                let _ = self.worlds.sender().send(WorldsInput::Reload);
                self.refresh_title();
                self.refresh_banner();
                let _ = self.dashboard.sender().send(DashboardInput::Reload);
                let _ = self.mods.sender().send(ModsInput::Reload);
                let _ = self.properties.sender().send(PropertiesInput::Reload);
                let _ = self.access.sender().send(AccessInput::Reload);
                let _ = self.backups.sender().send(BackupsInput::Reload);
                let _ = self.cloud.sender().send(CloudInput::Reload);
                let _ = self.settings.sender().send(SettingsInput::Reload);
            }
            AppMsg::WorldsChanged => {
                self.refresh_title();
                self.refresh_banner();
                let _ = self.dashboard.sender().send(DashboardInput::Reload);
                let _ = self.mods.sender().send(ModsInput::Reload);
                let _ = self.properties.sender().send(PropertiesInput::Reload);
                let _ = self.access.sender().send(AccessInput::Reload);
                let _ = self.backups.sender().send(BackupsInput::Reload);
                let _ = self.cloud.sender().send(CloudInput::Reload);
                let _ = self.settings.sender().send(SettingsInput::Reload);
            }
        }
    }
}

impl App {
    fn reload_page(&self, id: &str) {
        match id {
            "mods" => {
                let _ = self.mods.sender().send(ModsInput::Reload);
            }
            "properties" => {
                let _ = self.properties.sender().send(PropertiesInput::Reload);
            }
            "access" => {
                let _ = self.access.sender().send(AccessInput::Reload);
            }
            "backups" => {
                let _ = self.backups.sender().send(BackupsInput::Reload);
            }
            "cloud" => {
                let _ = self.cloud.sender().send(CloudInput::Reload);
            }
            "worlds" => {
                let _ = self.worlds.sender().send(WorldsInput::Reload);
            }
            _ => {}
        }
    }

    fn refresh_title(&self) {
        let st = self.ctx.state.borrow();
        let name = &st.active().name;
        self.title
            .set_subtitle(if st.instances.len() > 1 { name } else { "" });
    }

    fn refresh_banner(&self) {
        let state = self.ctx.state.borrow();
        let message = if !state.active().installed() {
            Some((
                format!(
                    "“{}” has no server installed yet — pick its Minecraft version on the Worlds page.",
                    state.active().name
                ),
                "Open Worlds",
            ))
        } else if !state.eula_accepted {
            Some((
                "The Minecraft EULA has not been accepted — do so in Settings before starting the server.".to_string(),
                "Open Settings",
            ))
        } else {
            None
        };
        match message {
            Some((text, button)) => {
                self.banner.set_title(&glib_escape(&text));
                self.banner.set_button_label(Some(button));
                self.banner.set_revealed(true);
            }
            None => self.banner.set_revealed(false),
        }
    }
}
