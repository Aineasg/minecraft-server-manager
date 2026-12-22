//! Persisted application state: `data/state.toml`.
//!
//! This is the *only* file the app writes outside the server directory itself,
//! and it is deliberately small and human-readable — every field maps to
//! something the user set in the GUI, and editing it by hand is a supported way
//! to change configuration.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::instance::Instance;
use crate::memory::{MemoryBudget, DEFAULT_TOTAL_MIB};
use crate::util::{read_to_string_opt, write_atomic};

/// Bump when a field is renamed or removed so old files can be migrated.
pub const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub schema: u32,

    /// Schema-1 location of the installed versions; read once by
    /// [`migrate`](Self::migrate) into the original instance and never written.
    #[serde(rename = "minecraft_version", skip_serializing)]
    pub legacy_minecraft_version: Option<String>,
    #[serde(rename = "loader_version", skip_serializing)]
    pub legacy_loader_version: Option<String>,
    #[serde(rename = "installer_version", skip_serializing)]
    pub legacy_installer_version: Option<String>,

    /// Every world the manager knows. Never empty after [`load`](Self::load).
    pub instances: Vec<Instance>,
    /// Id of the instance the pages show and the Start button launches.
    pub active_instance: String,
    /// Show Minecraft snapshots in the version picker.
    pub allow_snapshots: bool,

    /// The user has accepted the Minecraft EULA. The server will not start
    /// until this is true; setting it writes `eula=true` to `eula.txt`.
    pub eula_accepted: bool,

    pub memory: MemorySettings,

    /// Path to the `java` binary. `None` means "find `java` on `PATH`".
    pub java_path: Option<PathBuf>,
    pub gc_preset: GcPreset,
    /// Extra JVM arguments appended verbatim, for anything the GUI doesn't model.
    pub extra_jvm_args: Vec<String>,

    /// Restart the server automatically if it exits unexpectedly (never after
    /// an out-of-memory kill).
    pub auto_restart: bool,

    /// Take a world backup automatically every this many minutes while the app
    /// is open. `0` disables it.
    pub auto_backup_minutes: u64,
    /// How many automatic backups to keep; the oldest beyond this are pruned.
    /// `0` keeps them all.
    pub auto_backup_keep: u64,

    /// Upload backups to MEGA on their own timer every this many minutes,
    /// independent of the local schedule. `0` means "right after every
    /// backup". Only meaningful once signed in on the Cloud page.
    pub cloud_upload_minutes: u64,

    /// Where world backups are written. `None` means "use the default"
    /// (`~/Documents/Minecraft Server Manager Backups`). Stored explicitly once
    /// resolved so the location is never forgotten, even if the app folder is
    /// deleted and recreated elsewhere.
    pub backup_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct MemorySettings {
    /// Hard ceiling for app + JVM + world combined, in MiB.
    pub total_mib: u64,
    /// Requested heap size in MiB. `None` lets the budget pick a safe default.
    pub xmx_mib: Option<u64>,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            total_mib: DEFAULT_TOTAL_MIB,
            xmx_mib: None,
        }
    }
}

/// The outcome of [`AppState::resolve_backup_dir`].
#[derive(Debug, Clone)]
pub struct ResolvedBackupDir {
    /// The directory backups will actually be written to.
    pub path: std::path::PathBuf,
    /// `Some(configured)` when the configured folder was unusable and
    /// [`path`](Self::path) is the `<data>/backups` fallback; `None` when the
    /// configured folder is fine and in use.
    pub fell_back_from: Option<std::path::PathBuf>,
}

/// Garbage-collector tuning preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum GcPreset {
    /// Aikar's widely-used G1 flags, *minus* `AlwaysPreTouch` (which would
    /// commit the whole heap at startup and trip the cgroup cap).
    #[default]
    Aikar,
    /// Just `-Xms`/`-Xmx`, nothing else.
    Basic,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            legacy_minecraft_version: None,
            legacy_loader_version: None,
            legacy_installer_version: None,
            instances: vec![Instance::original()],
            active_instance: Instance::original().id,
            allow_snapshots: false,
            eula_accepted: false,
            memory: MemorySettings::default(),
            java_path: None,
            gc_preset: GcPreset::default(),
            extra_jvm_args: Vec::new(),
            auto_restart: true,
            auto_backup_minutes: 0,
            auto_backup_keep: 10,
            cloud_upload_minutes: 0,
            backup_dir: None,
        }
    }
}

impl AppState {
    /// Load from `path`, returning [`AppState::default`] if the file is absent.
    pub fn load(path: &Path) -> Result<Self> {
        let Some(text) = read_to_string_opt(path)? else {
            return Ok(Self::default());
        };
        let mut state: Self = toml::from_str(&text).map_err(|source| Error::Toml {
            path: path.to_path_buf(),
            source,
        })?;
        if state.schema < SCHEMA_VERSION || state.has_legacy_versions() {
            snapshot_before_migration(path, state.schema.min(1))?;
        }
        state.migrate();
        Ok(state)
    }

    /// Bring a just-parsed state up to [`SCHEMA_VERSION`].
    ///
    /// Every field is `#[serde(default)]`, so a *new* field absent from an older
    /// file is already filled in by the time we get here — no work needed for
    /// the common "newer binary, older file" case. This is the single place to
    /// handle a field **rename** or a change in how a value is interpreted,
    /// keyed on the stored [`schema`](Self::schema): add one `if self.schema <
    /// N` block per bump of [`SCHEMA_VERSION`].
    ///
    /// A file written by a *newer* build (`schema > SCHEMA_VERSION`, i.e. the
    /// user downgraded) is kept and used as-is rather than rejected — locking
    /// someone out of their own settings would be worse. Unknown keys were
    /// already dropped by the parser, so re-saving will not preserve fields the
    /// newer version added.
    fn migrate(&mut self) {
        // Snapshot the on-disk version first: the migration arms below branch on
        // it, and the last line of this function overwrites `self.schema`.
        let from = self.schema;

        if from > SCHEMA_VERSION {
            tracing::warn!(
                file_schema = from,
                supported = SCHEMA_VERSION,
                "state.toml was written by a newer version; loading best-effort \
                 and settings unknown to this build will be lost on the next save"
            );
        }

        // Arms must test `from`, not `self.schema`.
        // Also when `schema` is missing (it then defaults to the current
        // version) but schema-1 keys are present: never drop them unread.
        if from < 2 || self.has_legacy_versions() {
            // The single server becomes the original instance, in place.
            if !self.instances.iter().any(Instance::is_original) {
                self.instances.insert(0, Instance::original());
            }
            let original = self
                .instances
                .iter_mut()
                .find(|i| i.is_original())
                .expect("inserted above");
            original.minecraft_version = original
                .minecraft_version
                .take()
                .or(self.legacy_minecraft_version.take());
            original.loader_version = original
                .loader_version
                .take()
                .or(self.legacy_loader_version.take());
            original.installer_version = original
                .installer_version
                .take()
                .or(self.legacy_installer_version.take());
        }
        self.legacy_minecraft_version = None;
        self.legacy_loader_version = None;
        self.legacy_installer_version = None;

        self.repair_instances();
        self.schema = SCHEMA_VERSION;
    }

    /// Keep the instance list usable after a hand edit: drop entries with an
    /// unsafe id or a directory outside the manager, drop duplicate ids, keep
    /// at least one instance, and point `active_instance` at one that exists.
    fn repair_instances(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.instances.retain(|i| {
            let dir_ok = i.is_original()
                || i.dir == Path::new(crate::instance::INSTANCES_DIR).join(&i.id);
            let keep = crate::instance::valid_id(&i.id) && dir_ok && seen.insert(i.id.clone());
            if !keep {
                tracing::warn!(id = %i.id, dir = %i.dir.display(), "ignoring an invalid instance in state.toml");
            }
            keep
        });
        if self.instances.is_empty() {
            self.instances.push(Instance::original());
        }
        if !self.instances.iter().any(|i| i.id == self.active_instance) {
            self.active_instance = self.instances[0].id.clone();
        }
    }

    fn has_legacy_versions(&self) -> bool {
        self.legacy_minecraft_version.is_some()
            || self.legacy_loader_version.is_some()
            || self.legacy_installer_version.is_some()
    }

    /// The instance the pages show and Start launches.
    #[must_use]
    pub fn active(&self) -> &Instance {
        self.instances
            .iter()
            .find(|i| i.id == self.active_instance)
            .unwrap_or(&self.instances[0])
    }

    pub fn active_mut(&mut self) -> &mut Instance {
        let idx = self
            .instances
            .iter()
            .position(|i| i.id == self.active_instance)
            .unwrap_or(0);
        &mut self.instances[idx]
    }

    #[must_use]
    pub fn instance(&self, id: &str) -> Option<&Instance> {
        self.instances.iter().find(|i| i.id == id)
    }

    /// Persist to `path` atomically.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        write_atomic(path, text.as_bytes())
    }

    /// The resolved memory budget for the current settings.
    #[must_use]
    pub fn budget(&self) -> MemoryBudget {
        MemoryBudget::new(self.memory.total_mib, self.memory.xmx_mib)
    }

    /// Where backups are written: the explicit setting, or the default.
    ///
    /// This is the *configured* location and does no I/O — it can point at a
    /// folder that no longer exists or is not writable. Callers about to write
    /// a backup should use [`resolve_backup_dir`](Self::resolve_backup_dir).
    #[must_use]
    pub fn backup_dir(&self, paths: &crate::Paths) -> std::path::PathBuf {
        let base = self
            .backup_dir
            .clone()
            .unwrap_or_else(|| paths.default_backup_dir());
        match &paths.instance {
            Some(ns) => base.join(ns),
            None => base,
        }
    }

    /// The backup directory to actually use right now, healing a broken one.
    ///
    /// The configured [`backup_dir`](Self::backup_dir) can stop working long
    /// after it was set — its drive is unmounted, it came from another machine,
    /// it was hand-edited wrong. Rather than let every backup fail forever,
    /// probe it: if it cannot be created or written to, fall back to
    /// `<data>/backups` (the app made that directory, so it is always usable).
    /// The configured setting is left untouched, so backups return to it on
    /// their own once it works again.
    #[must_use]
    pub fn resolve_backup_dir(&self, paths: &crate::Paths) -> ResolvedBackupDir {
        let configured = self.backup_dir(paths);
        if crate::util::dir_is_writable(&configured) {
            return ResolvedBackupDir {
                path: configured,
                fell_back_from: None,
            };
        }
        let fallback = paths.backups.clone();
        let _ = std::fs::create_dir_all(&fallback);
        ResolvedBackupDir {
            path: fallback,
            fell_back_from: Some(configured),
        }
    }

    /// The `java` invocation to use.
    #[must_use]
    pub fn java_command(&self) -> PathBuf {
        self.java_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("java"))
    }

    /// Everything is installed and the EULA is accepted, so a start is possible.
    #[must_use]
    pub fn ready_to_launch(&self) -> bool {
        self.eula_accepted && self.active().installed()
    }

    /// JVM arguments that precede `-jar fabric-server-launch.jar nogui`.
    #[must_use]
    pub fn jvm_args(&self) -> Vec<String> {
        let budget = self.budget();
        let mut args = vec![
            format!("-Xms{}M", budget.xms_mib),
            format!("-Xmx{}M", budget.xmx_mib),
        ];
        if self.gc_preset == GcPreset::Aikar {
            args.extend(AIKAR_FLAGS.iter().map(|s| (*s).to_string()));
        }
        args.extend(self.extra_jvm_args.iter().cloned());
        args
    }
}

/// Copy `state.toml` to `state.toml.schema-<from>.bak` before a migration
/// rewrites it, so a downgrade or a migration bug can always be undone. An
/// existing snapshot is kept: it is the oldest copy of that schema.
fn snapshot_before_migration(path: &Path, from: u32) -> Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".schema-{from}.bak"));
    let snapshot = path.with_file_name(name);
    if !snapshot.exists() {
        std::fs::copy(path, &snapshot).map_err(|e| Error::io(&snapshot, e))?;
    }
    Ok(())
}

/// Aikar's flags for heaps up to ~12 GiB, with `-XX:+AlwaysPreTouch` removed on
/// purpose (see [`GcPreset::Aikar`]). `-XX:+ParallelRefProcEnabled` is gone
/// too: G1 has done parallel reference processing by default for years, JDK 27
/// ignores the flag with a warning, and a JDK that expires it outright would
/// refuse to start the server.
const AIKAR_FLAGS: &[&str] = &[
    "-XX:+UseG1GC",
    "-XX:MaxGCPauseMillis=200",
    "-XX:+UnlockExperimentalVMOptions",
    "-XX:+DisableExplicitGC",
    "-XX:G1NewSizePercent=30",
    "-XX:G1MaxNewSizePercent=40",
    "-XX:G1HeapRegionSize=8M",
    "-XX:G1ReservePercent=20",
    "-XX:G1HeapWastePercent=5",
    "-XX:G1MixedGCCountTarget=4",
    "-XX:InitiatingHeapOccupancyPercent=15",
    "-XX:G1MixedGCLiveThresholdPercent=90",
    "-XX:G1RSetUpdatingPauseTimePercent=5",
    "-XX:SurvivorRatio=32",
    "-XX:+PerfDisableSharedMem",
    "-XX:MaxTenuringThreshold=1",
    "-Dusing.aikars.flags=https://mcflags.emc.gs",
    "-Daikars.new.flags=true",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_is_not_ready_to_launch() {
        assert!(!AppState::default().ready_to_launch());
    }

    #[test]
    fn round_trips_through_toml() {
        let mut s = AppState {
            eula_accepted: true,
            memory: MemorySettings {
                total_mib: 8192,
                xmx_mib: None,
            },
            ..AppState::default()
        };

        let main = s.active_mut();
        main.minecraft_version = Some("1.21.4".into());
        main.loader_version = Some("0.16.9".into());
        main.installer_version = Some("1.0.1".into());

        let text = toml::to_string_pretty(&s).unwrap();
        let back: AppState = toml::from_str(&text).unwrap();

        assert_eq!(back.active().minecraft_version.as_deref(), Some("1.21.4"));
        assert!(back.ready_to_launch());
        assert_eq!(back.memory.total_mib, 8192);
    }

    #[test]
    fn jvm_args_lead_with_heap_then_gc_flags() {
        let s = AppState::default();
        let args = s.jvm_args();
        assert_eq!(args[0], "-Xms1024M");
        assert_eq!(args[1], "-Xmx5120M");
        assert!(args.iter().any(|a| a == "-XX:+UseG1GC"));
        assert!(
            !args.iter().any(|a| a.contains("AlwaysPreTouch")),
            "AlwaysPreTouch must not be present under the cgroup cap"
        );
    }

    #[test]
    fn basic_preset_is_heap_only() {
        let s = AppState {
            gc_preset: GcPreset::Basic,
            ..AppState::default()
        };
        assert_eq!(s.jvm_args(), vec!["-Xms1024M", "-Xmx5120M"]);
    }

    #[test]
    fn missing_file_yields_default() {
        let path = std::env::temp_dir().join("mcsm-nonexistent-state.toml");
        let _ = std::fs::remove_file(&path);
        let s = AppState::load(&path).unwrap();
        assert_eq!(s.schema, SCHEMA_VERSION);
    }

    #[test]
    fn old_file_is_stamped_to_current_schema_and_keeps_known_fields() {
        let dir = std::env::temp_dir().join(format!("mcsm-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        // schema 0, a real setting, and a key this build does not know.
        std::fs::write(
            &path,
            "schema = 0\neula_accepted = true\nsome_removed_field = 42\n",
        )
        .unwrap();

        let s = AppState::load(&path).unwrap();
        assert_eq!(s.schema, SCHEMA_VERSION, "migrate() stamps the version");
        assert!(s.eula_accepted, "recognised fields survive");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resolve_backup_dir_uses_a_writable_configured_folder() {
        let root = std::env::temp_dir().join(format!("mcsm-rbd-ok-{}", std::process::id()));
        let paths = crate::Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        let chosen = root.join("my-backups");

        let state = AppState {
            backup_dir: Some(chosen.clone()),
            ..AppState::default()
        };
        let resolved = state.resolve_backup_dir(&paths);
        assert_eq!(resolved.path, chosen);
        assert!(resolved.fell_back_from.is_none());
        assert!(chosen.is_dir(), "a writable configured folder is created");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn resolve_backup_dir_falls_back_when_the_configured_folder_is_unusable() {
        let root = std::env::temp_dir().join(format!("mcsm-rbd-bad-{}", std::process::id()));
        let paths = crate::Paths::with_root(&root);
        paths.ensure_dirs().unwrap();

        // A regular file where a directory is expected: create_dir_all fails on it.
        let blocked = root.join("blocked");
        std::fs::write(&blocked, b"not a dir").unwrap();

        let state = AppState {
            backup_dir: Some(blocked.clone()),
            ..AppState::default()
        };
        let resolved = state.resolve_backup_dir(&paths);
        assert_eq!(resolved.path, paths.backups);
        assert_eq!(resolved.fell_back_from.as_deref(), Some(blocked.as_path()));
        assert!(paths.backups.is_dir());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn newer_file_loads_best_effort_without_error() {
        let dir = std::env::temp_dir().join(format!("mcsm-downgrade-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        std::fs::write(&path, "schema = 9999\nauto_backup_keep = 3\n").unwrap();

        let s = AppState::load(&path).expect("a newer file must not be rejected");
        assert_eq!(s.schema, SCHEMA_VERSION);
        assert_eq!(s.auto_backup_keep, 3);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The exact shape of a schema-1 file written by the previous release.
    const SCHEMA_1: &str = "schema = 1\nminecraft_version = \"26.3\"\nloader_version = \"0.19.5\"\n\
installer_version = \"1.1.2\"\nallow_snapshots = false\neula_accepted = true\ngc_preset = \"aikar\"\n\
extra_jvm_args = []\nauto_restart = true\nauto_backup_minutes = 5\nauto_backup_keep = 3\n\
cloud_upload_minutes = 1440\nbackup_dir = \"/srv/backups\"\n\n[memory]\ntotal_mib = 10240\nxmx_mib = 6528\n";

    #[test]
    fn schema_1_becomes_the_original_instance_with_a_snapshot() {
        let dir = std::env::temp_dir().join(format!("mcsm-v1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        std::fs::write(&path, SCHEMA_1).unwrap();

        let s = AppState::load(&path).unwrap();
        assert_eq!(s.instances.len(), 1);
        let main = s.active();
        assert!(main.is_original());
        assert_eq!(main.minecraft_version.as_deref(), Some("26.3"));
        assert_eq!(main.loader_version.as_deref(), Some("0.19.5"));
        assert_eq!(main.installer_version.as_deref(), Some("1.1.2"));
        assert!(s.ready_to_launch());
        assert_eq!(s.memory.xmx_mib, Some(6528));
        assert_eq!(s.auto_backup_keep, 3);

        let snapshot = dir.join("state.toml.schema-1.bak");
        assert_eq!(std::fs::read_to_string(&snapshot).unwrap(), SCHEMA_1);

        s.save(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        let table: toml::Table = toml::from_str(&saved).unwrap();
        assert!(
            !table.contains_key("minecraft_version"),
            "legacy key is not written back:\n{saved}"
        );
        assert_eq!(
            table["instances"][0]["minecraft_version"].as_str(),
            Some("26.3")
        );
        assert!(saved.contains("schema = 2"));

        // A second load is a no-op: same versions, snapshot untouched.
        let again = AppState::load(&path).unwrap();
        assert_eq!(again.active().minecraft_version.as_deref(), Some("26.3"));
        assert_eq!(std::fs::read_to_string(&snapshot).unwrap(), SCHEMA_1);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// With no configured folder the default is used, with or without a
    /// Documents directory: either way a world's subfolder appears once.
    #[test]
    fn a_world_subfolder_is_never_added_twice() {
        let base = crate::Paths::with_data_dir("/d");
        let wiz = base.for_instance(&Instance::new("wizards".into(), "Wizards".into()));
        let dir = AppState::default().backup_dir(&wiz);
        let n = dir
            .components()
            .filter(|c| c.as_os_str() == "wizards")
            .count();
        assert_eq!(n, 1, "{}", dir.display());
        assert_eq!(base.default_backup_dir(), wiz.default_backup_dir());
    }

    #[test]
    fn legacy_keys_without_a_schema_line_are_still_migrated() {
        let dir = std::env::temp_dir().join(format!("mcsm-noschema-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        std::fs::write(&path, "minecraft_version = \"1.21.4\"\nloader_version = \"0.16.9\"\ninstaller_version = \"1.0.1\"\n").unwrap();
        let s = AppState::load(&path).unwrap();
        assert_eq!(s.active().minecraft_version.as_deref(), Some("1.21.4"));
        assert!(s.active().installed());
        assert!(dir.join("state.toml.schema-1.bak").is_file());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn hand_edited_instances_are_repaired_not_trusted() {
        let text = "schema = 2\nactive_instance = \"gone\"\n\
[[instances]]\nid = \"main\"\nname = \"Main\"\ndir = \"server\"\n\
[[instances]]\nid = \"evil\"\nname = \"Evil\"\ndir = \"../../home\"\n\
[[instances]]\nid = \"../x\"\nname = \"Bad id\"\ndir = \"instances/../x\"\n\
[[instances]]\nid = \"main\"\nname = \"Dupe\"\ndir = \"server\"\n\
[[instances]]\nid = \"wizards\"\nname = \"Wizards\"\ndir = \"instances/wizards\"\n";
        let mut s: AppState = toml::from_str(text).unwrap();
        s.migrate();
        let ids: Vec<&str> = s.instances.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["main", "wizards"]);
        assert_eq!(
            s.active_instance, "main",
            "a missing active id falls back to the first"
        );
    }

    #[test]
    fn backup_dir_is_namespaced_per_world_but_the_base_is_not() {
        let base = crate::Paths::with_data_dir("/d");
        let state = AppState {
            backup_dir: Some("/b".into()),
            ..AppState::default()
        };
        assert_eq!(state.backup_dir(&base), Path::new("/b"));
        let wiz = base.for_instance(&Instance::new("wizards".into(), "Wizards".into()));
        assert_eq!(state.backup_dir(&wiz), Path::new("/b/wizards"));
        assert_eq!(
            state.backup_dir,
            Some("/b".into()),
            "the setting itself is untouched"
        );
    }
}
