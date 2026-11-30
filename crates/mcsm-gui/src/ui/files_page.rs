//! A plain-text editor for any file under `data/` — the escape hatch for
//! per-mod configs, `jvm-args.txt`, `eula.txt` and anything the typed forms
//! don't cover.

use std::path::PathBuf;

use adw::prelude::*;
use gtk::glib::SignalHandlerId;
use mcsm_core::ops::backup;
use mcsm_core::util::write_atomic;
use relm4::prelude::*;

use crate::context::Context;
use crate::ui::widgets::human_bytes;

/// Files larger than this are shown read-only with a note (editing multi-MB
/// files in a TextView is pointless and slow).
const MAX_EDIT_BYTES: u64 = 2 * 1024 * 1024;

pub struct FilesPage {
    ctx: Context,
    files: Vec<PathBuf>,
    selected: Option<PathBuf>,
    editable: bool,
    dirty: bool,
    status: String,
    list: gtk::ListBox,
    buffer: gtk::TextBuffer,
    /// The `changed` handler on `buffer`, blocked while we load a file so that
    /// programmatic `set_text` doesn't mark the fresh content dirty.
    changed_handler: SignalHandlerId,
}

#[derive(Debug)]
pub enum FilesInput {
    Reload,
    Select(usize),
    MarkDirty,
    Save,
}

#[relm4::component(pub)]
impl Component for FilesPage {
    type Init = Context;
    type Input = FilesInput;
    type Output = ();
    type CommandOutput = ();

    view! {
        gtk::Box {
            set_orientation: gtk::Orientation::Vertical,

            gtk::Paned {
                set_vexpand: true,
                set_position: 260,
                set_shrink_start_child: false,

                #[wrap(Some)]
                set_start_child = &gtk::ScrolledWindow {
                    set_hscrollbar_policy: gtk::PolicyType::Never,
                    #[local_ref]
                    list -> gtk::ListBox {
                        add_css_class: "navigation-sidebar",
                        connect_row_activated[sender] => move |_, row| {
                            sender.input(FilesInput::Select(row.index() as usize));
                        },
                    },
                },

                #[wrap(Some)]
                set_end_child = &gtk::ScrolledWindow {
                    set_hexpand: true,
                    #[local_ref]
                    editor -> gtk::TextView {
                        set_monospace: true,
                        set_left_margin: 8,
                        set_right_margin: 8,
                        set_top_margin: 8,
                        set_bottom_margin: 8,
                        #[watch]
                        set_editable: model.editable,
                    },
                },
            },

            gtk::ActionBar {
                pack_start = &gtk::Button {
                    set_icon_name: "view-refresh-symbolic",
                    set_tooltip_text: Some("Rescan data/"),
                    connect_clicked => FilesInput::Reload,
                },
                pack_start = &gtk::Label {
                    add_css_class: "dim-label",
                    #[watch]
                    set_label: &model.status,
                },
                pack_end = &gtk::Button {
                    set_label: "Save",
                    add_css_class: "suggested-action",
                    #[watch]
                    set_sensitive: model.editable && model.dirty && model.selected.is_some(),
                    connect_clicked => FilesInput::Save,
                },
            },
        }
    }

    fn init(
        ctx: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let list = gtk::ListBox::new();
        let buffer = gtk::TextBuffer::new(None);
        let editor = gtk::TextView::with_buffer(&buffer);
        let changed_handler = {
            let sender = sender.clone();
            buffer.connect_changed(move |_| sender.input(FilesInput::MarkDirty))
        };

        let mut model = FilesPage {
            ctx,
            files: Vec::new(),
            selected: None,
            editable: false,
            dirty: false,
            status: String::new(),
            list: list.clone(),
            buffer,
            changed_handler,
        };
        model.rescan();
        model.populate_list();

        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, _sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            FilesInput::Reload => {
                self.rescan();
                self.populate_list();
            }
            FilesInput::Select(idx) => {
                let Some(path) = self.files.get(idx).cloned() else {
                    return;
                };
                self.load_file(&path);
            }
            FilesInput::MarkDirty => {
                if self.editable && self.selected.is_some() {
                    self.dirty = true;
                }
            }
            FilesInput::Save => {
                let Some(path) = self.selected.clone() else {
                    return;
                };
                let text =
                    self.buffer
                        .text(&self.buffer.start_iter(), &self.buffer.end_iter(), false);
                match write_atomic(&path, text.as_bytes()) {
                    Ok(()) => {
                        self.dirty = false;
                        self.status = "Saved".to_string();
                    }
                    Err(e) => self.status = format!("Save failed: {e}"),
                }
            }
        }
    }
}

impl FilesPage {
    fn rescan(&mut self) {
        self.files = editable_files(&self.ctx.paths, &self.bulk_world_dirs());
        self.status = format!("{} file(s) under data/", self.files.len());
    }

    /// Directories holding generated world data — thousands of region/entity
    /// files on any explored world, none of them hand-editable. Listing them
    /// would build one `gtk::Label` per chunk file and hang the page, so they
    /// are pruned. A world's `serverconfig/` (per-world mod settings) is
    /// deliberately *not* pruned: that is exactly what this page is for.
    fn bulk_world_dirs(&self) -> Vec<PathBuf> {
        const GENERATED: [&str; 9] = [
            "region",
            "entities",
            "poi",
            "playerdata",
            "stats",
            "advancements",
            "data",
            "DIM-1",
            "DIM1",
        ];
        let level = backup::level_name(&self.ctx.paths);
        let mut out = Vec::new();
        for world in [
            level.clone(),
            format!("{level}_nether"),
            format!("{level}_the_end"),
        ] {
            let dir = self.ctx.paths.server.join(world);
            out.extend(GENERATED.iter().map(|sub| dir.join(sub)));
        }
        out
    }

    fn populate_list(&self) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        let base = &self.ctx.paths.data;
        for path in &self.files {
            let rel = path.strip_prefix(base).unwrap_or(path);
            let label = gtk::Label::new(Some(&rel.to_string_lossy()));
            label.set_xalign(0.0);
            label.set_margin_top(4);
            label.set_margin_bottom(4);
            label.set_margin_start(6);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Start);
            self.list.append(&label);
        }
    }

    fn load_file(&mut self, path: &std::path::Path) {
        self.selected = Some(path.to_path_buf());
        self.dirty = false;

        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        // Block the dirty-tracking handler: this content is what's on disk.
        self.buffer.block_signal(&self.changed_handler);

        // Check the size *before* reading. A region file or a world-sized blob
        // would otherwise be pulled into memory in full only to be rejected —
        // which is exactly the allocation the whole app is trying to stay under.
        if size > MAX_EDIT_BYTES {
            self.buffer.set_text("(file too large to open here)");
            self.editable = false;
            self.status = format!("{} — too large to edit safely", human_bytes(size));
            self.buffer.unblock_signal(&self.changed_handler);
            return;
        }

        match std::fs::read(path) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => {
                    self.buffer.set_text(&text);
                    self.editable = true;
                    self.status = format!("{} — editable", human_bytes(size));
                }
                Err(_) => {
                    self.buffer.set_text("(binary file — not shown)");
                    self.editable = false;
                    self.status = format!("{} — binary", human_bytes(size));
                }
            },
            Err(e) => {
                self.buffer.set_text("");
                self.editable = false;
                self.status = format!("Could not read file: {e}");
            }
        }
        self.buffer.unblock_signal(&self.changed_handler);
    }
}

/// What the page lists: `data/` minus generated world data and `cloud/`, whose
/// `rclone.conf` holds the MEGA session token — never shown on screen or
/// editable here.
fn editable_files(paths: &mcsm_core::Paths, bulk_world_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut prune = bulk_world_dirs.to_vec();
    prune.push(paths.cloud.clone());
    walk(&paths.data, 5, &prune)
}

/// Depth-limited recursive file list, skipping the pre-restore stashes, obvious
/// noise, and any directory in `prune` (generated world data — see
/// [`FilesPage::bulk_world_dirs`]).
fn walk(root: &std::path::Path, max_depth: usize, prune: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".pre-restore") || name == "cache" || name == "backups" {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() && depth < max_depth => {
                    if !prune.contains(&path) {
                        stack.push((path, depth + 1));
                    }
                }
                Ok(t) if t.is_file() => out.push(path),
                _ => {}
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_skips_pruned_directories_but_keeps_their_siblings() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-files-walk-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let world = root.join("server").join("world");
        std::fs::create_dir_all(world.join("region")).unwrap();
        std::fs::create_dir_all(world.join("serverconfig")).unwrap();
        std::fs::write(world.join("region").join("r.0.0.mca"), b"chunks").unwrap();
        std::fs::write(world.join("serverconfig").join("mod.toml"), b"a=1").unwrap();
        std::fs::write(world.join("level.dat"), b"nbt").unwrap();

        let found = walk(&root, 5, &[world.join("region")]);
        let names: Vec<String> = found
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();

        assert!(
            !names.iter().any(|n| n.contains("r.0.0.mca")),
            "region files must be pruned: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.ends_with("serverconfig/mod.toml")),
            "per-world mod config must stay listed: {names:?}"
        );
        assert!(names.iter().any(|n| n.ends_with("level.dat")));

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_cloud_session_is_never_listed() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-files-cloud-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = mcsm_core::Paths::with_root(&root);
        std::fs::create_dir_all(&paths.cloud).unwrap();
        std::fs::create_dir_all(&paths.server).unwrap();
        std::fs::write(paths.cloud.join("rclone.conf"), "session_id = SESS\n").unwrap();
        std::fs::write(paths.server.join("eula.txt"), "eula=true\n").unwrap();

        let found = editable_files(&paths, &[]);
        assert!(
            !found.iter().any(|p| p.starts_with(&paths.cloud)),
            "cloud/ must not be listed: {found:?}"
        );
        assert!(found.iter().any(|p| p.ends_with("eula.txt")), "{found:?}");
        std::fs::remove_dir_all(&root).ok();
    }
}
