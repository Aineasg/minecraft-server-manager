//! Shared state handed to every page: the on-disk layout, HTTP clients, and the
//! live [`AppState`] (settings).
//!
//! `AppState` lives behind `Rc<RefCell<_>>` because the GTK main loop is
//! single-threaded — every page runs on it, so there is no cross-thread access
//! and a mutex would only add ceremony. Background work never touches this;
//! it is handed owned copies of what it needs.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use mcsm_core::net::modrinth::Modrinth;
use mcsm_core::net::Http;
use mcsm_core::ops::server::ServerConfig;
use mcsm_core::{AppState, Paths};

/// Filename of the Fabric launcher jar inside the server directory.
pub const LAUNCHER_JAR: &str = "fabric-server-launch.jar";

/// The Modrinth *loader name* this app installs. Modrinth's `loaders` filter
/// (`loaders=["fabric"]`) wants the loader's slug, not the loader's version
/// number. Contrast with `AppState::loader_version`, which holds the Fabric
/// loader *version* (e.g. `"0.16.9"`) and is what gets baked into the Fabric
/// launcher jar URL — these are two different things and were being conflated
/// at the Modrinth call sites in `mods_page.rs`, which silently made both
/// "Check for updates" and "Install" return empty results for every mod.
pub const MODRINTH_LOADER: &str = "fabric";

#[derive(Clone)]
pub struct Context {
    pub paths: Paths,
    pub http: Http,
    pub modrinth: Modrinth,
    pub state: Rc<RefCell<AppState>>,
}

impl Context {
    pub fn new(paths: Paths, mut state: AppState) -> anyhow::Result<Self> {
        let http = Http::new()?;
        // Pin the backup location the first time so it is never forgotten, even
        // if this folder is later deleted and recreated somewhere else — but
        // only once the default is confirmed usable. Freezing an unwritable
        // path here (e.g. `dirs::document_dir()` resolving somewhere odd) is
        // what would otherwise make every backup fall back forever; leaving it
        // `None` lets `backup_dir()` re-resolve the default each run instead.
        if state.backup_dir.is_none() {
            let default = paths.default_backup_dir();
            if mcsm_core::util::dir_is_writable(&default) {
                state.backup_dir = Some(default);
                let _ = state.save(&paths.state_file);
            }
        }
        Ok(Self {
            modrinth: Modrinth::new(http.clone()),
            http,
            paths,
            state: Rc::new(RefCell::new(state)),
        })
    }

    /// Persist the current [`AppState`] to `state.toml`.
    pub fn save_state(&self) -> mcsm_core::Result<()> {
        self.state.borrow().save(&self.paths.state_file)
    }

    /// The configured backup directory (no I/O — may not exist or be writable).
    pub fn backup_dir(&self) -> PathBuf {
        self.state.borrow().backup_dir(&self.paths)
    }

    /// The backup directory to actually use now, falling back to
    /// `<data>/backups` when the configured one is not writable.
    pub fn resolve_backup_dir(&self) -> mcsm_core::state::ResolvedBackupDir {
        self.state.borrow().resolve_backup_dir(&self.paths)
    }

    /// `(minecraft_version, loader_version)` if the server is installed.
    pub fn installed_versions(&self) -> Option<(String, String)> {
        let s = self.state.borrow();
        Some((s.minecraft_version.clone()?, s.loader_version.clone()?))
    }

    /// A launch configuration built from the current settings.
    pub fn server_config(&self) -> ServerConfig {
        let s = self.state.borrow();
        ServerConfig {
            server_dir: self.paths.server.clone(),
            java: s.java_command(),
            jvm_args: s.jvm_args(),
            launcher_jar: LAUNCHER_JAR.to_string(),
            budget: s.budget(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression guard for the "no updates available" bug.
    ///
    /// `Context::installed_versions()` returns `(minecraft_version,
    /// loader_version)` where `loader_version` is the Fabric loader *version
    /// number* (e.g. `"0.16.9"`). Modrinth's `loaders` filter, however, wants
    /// the loader's *slug* — the literal string `"fabric"`. Passing the
    /// version number caused Modrinth to silently return an empty result for
    /// every jar, which surfaced in the GUI as "0 update(s) available" even
    /// when a newer build existed — i.e. the feature looked healthy but was
    /// lying. The fix routes every Modrinth call site through this constant
    /// instead of the second slot of `installed_versions()`, so this assertion
    /// is the contract: change it and the test breaks.
    #[test]
    fn modrinth_loader_slug_is_fabric_not_a_version_number() {
        assert_eq!(MODRINTH_LOADER, "fabric");
        // Belt and braces: any *version-number-shaped* string would be wrong
        // here, and we want a clear failure rather than a silent acceptance
        // if someone "fixes" this back to the loader_version.
        assert!(
            !MODRINTH_LOADER.chars().any(|c| c.is_ascii_digit()),
            "MODRINTH_LOADER must be a slug, not a version number"
        );
    }
}
