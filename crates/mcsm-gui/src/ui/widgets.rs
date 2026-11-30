//! Small presentation helpers shared by the pages.

use std::path::Path;

use relm4::gtk;

/// Open `dir` in the user's file manager, creating it first so the launcher
/// never trips over a folder that does not exist yet (a backup folder before
/// the first backup, say).
///
/// Goes through `GtkFileLauncher`, i.e. the desktop portal or the
/// `inode/directory` default handler. That handler is whatever the desktop
/// has registered — if it is a terminal or nothing, the folder "opens"
/// somewhere unexpected or not at all, which is a system setting the app
/// cannot fix (`xdg-mime default org.kde.dolphin.desktop inode/directory`).
/// Failures are reported through `on_error` with a message fit for the UI.
pub fn open_folder(dir: &Path, on_error: impl Fn(String) + 'static) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        on_error(format!("Cannot create {}: {e}", dir.display()));
        return;
    }
    let file = gtk::gio::File::for_path(dir);
    let shown = dir.display().to_string();
    gtk::FileLauncher::new(Some(&file)).launch(
        gtk::Window::NONE,
        gtk::gio::Cancellable::NONE,
        move |result| {
            if let Err(e) = result {
                tracing::warn!(folder = %shown, error = %e, "could not open folder");
                on_error(format!("Could not open {shown}: {e}"));
            }
        },
    );
}

/// Format a byte count as a short human string: `938 MiB`, `2.4 GiB`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Format MiB as `X.X GiB`.
pub fn gib(mib: u64) -> String {
    format!("{:.1} GiB", mib as f64 / 1024.0)
}

/// Escape `&`, `<`, `>` so Pango markup treats the text literally.
///
/// `AdwPreferencesRow` titles, subtitles and `AdwPreferencesGroup`
/// descriptions are parsed as markup by default, so anything that comes from
/// outside the code — mod names, file paths, ban reasons — must go through
/// this or a stray `&` swallows the rest of the label.
pub fn glib_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Two-click confirmation for a destructive action, keyed by the archive's file
/// name. Returns `true` when this click is the confirming one.
///
/// Keying on the file name rather than the row index is the point. Every
/// `reload()` re-reads the directory and re-sorts it newest-first, and a
/// finished backup (the automatic timer fires on its own schedule) triggers one
/// — so an index armed against row 3 can, between the two clicks, come to mean
/// a different archive. The second click would then restore or delete a backup
/// the user never armed. A name survives the re-sort; if the armed archive is
/// gone from the list entirely, no row can match it and nothing fires.
pub fn arm_or_confirm(pending: &mut Option<String>, file_name: &str) -> bool {
    if pending.as_deref() == Some(file_name) {
        *pending = None;
        true
    } else {
        *pending = Some(file_name.to_string());
        false
    }
}

/// One line describing a world: version, enabled mods, game mode.
pub fn world_summary(ctx: &crate::context::Context, inst: &mcsm_core::Instance) -> String {
    let paths = ctx.paths_for(inst);
    let mods = std::fs::read_dir(&paths.mods)
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".jar"))
                .count()
        })
        .unwrap_or(0);
    let props = std::fs::read_to_string(paths.server_file("server.properties"))
        .map(|t| mcsm_core::properties::Properties::parse(&t))
        .unwrap_or_else(|_| mcsm_core::properties::Properties::parse(""));
    let mut sub = format!("{} · {mods} mod(s) enabled", inst.version_label());
    if props.get_bool("hardcore") == Some(true) {
        sub.push_str(" · hardcore");
    } else if let Some(mode) = props.get("gamemode") {
        sub.push_str(&format!(" · {mode}"));
    }
    if ctx.cheat_lock(inst).is_some() {
        sub.push_str(" · no-cheat lock");
    }
    sub
}

/// The first screen of every per-world page: one row per world; activating a
/// row calls `on_pick` with its id.
pub fn world_list_group(
    ctx: &crate::context::Context,
    title: &str,
    description: &str,
    on_pick: impl Fn(String) + 'static,
) -> adw::PreferencesGroup {
    use adw::prelude::*;
    let on_pick = std::rc::Rc::new(on_pick);
    let group = adw::PreferencesGroup::new();
    group.set_title(title);
    group.set_description(Some(description));
    let st = ctx.state.borrow();
    for inst in &st.instances {
        let row = adw::ActionRow::new();
        row.set_title(&glib_escape(&inst.name));
        row.set_subtitle(&glib_escape(&world_summary(ctx, inst)));
        row.set_activatable(true);
        if ctx.world_running(&inst.id) {
            let tag = gtk::Label::new(Some("Running"));
            tag.add_css_class("accent");
            row.add_suffix(&tag);
        }
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let pick = on_pick.clone();
        let id = inst.id.clone();
        row.connect_activated(move |_| pick(id.clone()));
        group.add(&row);
    }
    group
}

/// The heading of a per-world page once a world is chosen, with a button
/// back to the list.
pub fn world_header(
    ctx: &crate::context::Context,
    inst: &mcsm_core::Instance,
    what: &str,
    on_back: impl Fn() + 'static,
) -> adw::PreferencesGroup {
    use adw::prelude::*;
    let group = adw::PreferencesGroup::new();
    group.set_title(&glib_escape(&format!("{} — {what}", inst.name)));
    let mut sub = world_summary(ctx, inst);
    if ctx.world_running(&inst.id) {
        sub.push_str(" · running");
    }
    group.set_description(Some(&glib_escape(&sub)));
    let back = gtk::Button::new();
    back.set_child(Some(
        &adw::ButtonContent::builder()
            .icon_name("go-previous-symbolic")
            .label("All worlds")
            .build(),
    ));
    back.add_css_class("flat");
    back.connect_clicked(move |_| on_back());
    group.set_header_suffix(Some(&back));
    group
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glib_escape_neutralises_markup() {
        assert_eq!(
            glib_escape("Mine & Slash <3>"),
            "Mine &amp; Slash &lt;3&gt;"
        );
        assert_eq!(glib_escape("plain"), "plain");
    }

    #[test]
    fn human_bytes_scales() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KiB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn confirmation_needs_two_clicks_on_the_same_archive() {
        let mut pending = None;
        assert!(!arm_or_confirm(&mut pending, "world-a.tar.zst"));
        assert_eq!(pending.as_deref(), Some("world-a.tar.zst"));
        assert!(arm_or_confirm(&mut pending, "world-a.tar.zst"));
        assert!(pending.is_none(), "confirming must disarm");
    }

    /// The bug this keying exists for: an auto-backup landing between the two
    /// clicks re-sorts the list, so the row the user armed moves. Keyed by
    /// index, the click that lands on that row would confirm against a
    /// different archive; keyed by name it re-arms instead.
    #[test]
    fn a_click_on_a_different_archive_re_arms_instead_of_confirming() {
        let mut pending = None;
        assert!(!arm_or_confirm(&mut pending, "world-old.tar.zst"));
        assert!(
            !arm_or_confirm(&mut pending, "auto-world-new.tar.zst"),
            "a different archive must never be treated as the confirmation"
        );
        assert_eq!(pending.as_deref(), Some("auto-world-new.tar.zst"));
        assert!(arm_or_confirm(&mut pending, "auto-world-new.tar.zst"));
    }
}
