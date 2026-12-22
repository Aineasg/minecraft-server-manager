//! Changing a world's Minecraft version, up or down.
//!
//! Mods are built for one Minecraft version, so a version change is also a
//! mod change: every enabled mod is moved to its build for the new version,
//! and mods with no such build are disabled (a mod for the wrong version stops
//! the server at startup). Going to an *older* version is the dangerous
//! direction — a world saved by a newer version can fail to load or lose
//! chunks — so by default the old map is set aside and a fresh one generated.
//! Everything starts with a world and a mods archive, so any change can be
//! undone from the Backups page.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::net::modrinth::{Modrinth, Version};
use crate::net::Http;
use crate::ops::backup;
use crate::ops::install::{self, InstallPlan, InstallProgress};
use crate::ops::mods::{self, InstalledMod, UpdateReport};
use crate::paths::Paths;

/// What the mods would do on the new version.
#[derive(Debug, Clone, Default)]
pub struct ModPlan {
    /// Installed jar SHA-512 → its build for the new version.
    pub swap: HashMap<String, Version>,
    /// Enabled mods with no build for the new version: they get disabled.
    pub unavailable: Vec<InstalledMod>,
    /// Enabled mods whose current jar already supports the new version.
    pub unchanged: usize,
}

impl ModPlan {
    /// One line for the confirmation text.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut s = format!(
            "{} mod(s) switch to a build for the new version",
            self.swap.len()
        );
        if self.unchanged > 0 {
            s.push_str(&format!(", {} already fit", self.unchanged));
        }
        if !self.unavailable.is_empty() {
            let names: Vec<&str> = self
                .unavailable
                .iter()
                .take(6)
                .map(InstalledMod::display_name)
                .collect();
            s.push_str(&format!(
                ", {} have no build and will be disabled ({}{})",
                self.unavailable.len(),
                names.join(", "),
                if self.unavailable.len() > 6 {
                    ", …"
                } else {
                    ""
                }
            ));
        }
        s.push('.');
        s
    }
}

/// Sort the enabled mods into swap / unchanged / unavailable. `release` is
/// Modrinth's answer restricted to releases, `any` the answer for every
/// channel; a release is preferred, a beta is better than disabling the mod.
#[must_use]
pub fn split_plan(
    installed: &[InstalledMod],
    release: &HashMap<String, Version>,
    any: &HashMap<String, Version>,
) -> ModPlan {
    let mut plan = ModPlan::default();
    for m in installed.iter().filter(|m| m.enabled) {
        let offer = release
            .get(&m.sha512)
            .or_else(|| any.get(&m.sha512))
            .filter(|v| !v.client_only());
        match offer {
            Some(v)
                if v.primary_file()
                    .is_some_and(|f| f.hashes.sha512 == m.sha512) =>
            {
                plan.unchanged += 1;
            }
            Some(v) => {
                plan.swap.insert(m.sha512.clone(), v.clone());
            }
            None => plan.unavailable.push(m.clone()),
        }
    }
    plan
}

/// Ask Modrinth for every enabled mod's build for `to_mc`.
pub async fn plan_mods(
    modrinth: &Modrinth,
    installed: &[InstalledMod],
    to_mc: &str,
    loader: &str,
) -> Result<ModPlan> {
    let hashes: Vec<String> = installed
        .iter()
        .filter(|m| m.enabled)
        .map(|m| m.sha512.clone())
        .collect();
    let release = modrinth
        .check_updates(&hashes, to_mc, loader, &["release"])
        .await?;
    let any = modrinth
        .check_updates(&hashes, to_mc, loader, &["release", "beta", "alpha"])
        .await?;
    Ok(split_plan(installed, &release, &any))
}

/// `true` when `to` is an older Minecraft version than `from`. `order` is a
/// version list newest first, as Fabric meta returns it. Unknown versions
/// count as not older.
#[must_use]
pub fn is_older(order: &[String], from: &str, to: &str) -> bool {
    let pos = |v: &str| order.iter().position(|o| o == v);
    matches!((pos(from), pos(to)), (Some(f), Some(t)) if t > f)
}

/// Rename the world folders (`<level>`, `_nether`, `_the_end`) to
/// `<name>-<tag>` so the server generates a fresh map, keeping the old one on
/// disk. Returns the new name of the main folder, `None` if there was no world.
pub fn set_map_aside(paths: &Paths, level: &str, tag: &str) -> Result<Option<String>> {
    if backup::world_session_in_use(&paths.server, level) {
        return Err(Error::msg("the world is in use by a running server"));
    }
    let dirs = backup::world_dirs(&paths.server, level);
    if dirs.is_empty() {
        return Ok(None);
    }
    let safe_tag: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut stem = format!("{level}-{safe_tag}");
    let mut n = 2;
    while backup::world_dirs(&paths.server, &stem)
        .iter()
        .chain(std::iter::once(&stem))
        .any(|d| paths.server.join(d).exists())
    {
        stem = format!("{level}-{safe_tag}-{n}");
        n += 1;
    }
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in &dirs {
        let suffix = dir.strip_prefix(level).unwrap_or("");
        let from = paths.server.join(dir);
        let to = paths.server.join(format!("{stem}{suffix}"));
        if let Err(e) = std::fs::rename(&from, &to) {
            // All or nothing: a half-moved map (new overworld, old nether)
            // is worse than either.
            for (f, t) in done.iter().rev() {
                let _ = std::fs::rename(t, f);
            }
            return Err(Error::io(&to, e));
        }
        done.push((from, to));
    }
    Ok(Some(stem))
}

/// Undo [`set_map_aside`]: rename `<moved>…` back to `<level>…`.
pub fn restore_map(paths: &Paths, level: &str, moved: &str) -> Result<()> {
    for dir in backup::world_dirs(&paths.server, moved) {
        let suffix = dir.strip_prefix(moved).unwrap_or("");
        let to = paths.server.join(format!("{level}{suffix}"));
        std::fs::rename(paths.server.join(&dir), &to).map_err(|e| Error::io(&to, e))?;
    }
    Ok(())
}

/// Outcome of [`change_version`].
#[derive(Debug, Clone, Default)]
pub struct ChangeReport {
    /// Archives taken before anything changed.
    pub archives: Vec<String>,
    pub java_min: Option<u32>,
    pub mods: UpdateReport,
    pub disabled: Vec<String>,
    /// Where the old map went, when it was set aside.
    pub map_moved_to: Option<String>,
}

impl ChangeReport {
    #[must_use]
    pub fn summary(&self, to: &str) -> String {
        let mut s = format!("Now on Minecraft {to}. ");
        s.push_str(&self.mods.summary());
        if !self.disabled.is_empty() {
            s.push_str(&format!(
                " Disabled {} mod(s) with no build.",
                self.disabled.len()
            ));
        }
        for (what, why) in &self.mods.failed {
            s.push_str(&format!(" Problem with {what}: {why}."));
        }
        if let Some(old) = &self.map_moved_to {
            s.push_str(&format!(
                " The old map is kept as “{old}”; a fresh one is generated."
            ));
        }
        if !self.archives.is_empty() {
            s.push_str(" Backed up first: ");
            s.push_str(&self.archives.join(", "));
            s.push('.');
        }
        s
    }
}

/// Everything [`change_version`] needs besides the network clients.
#[derive(Debug, Clone)]
pub struct VersionChange {
    pub plan: InstallPlan,
    /// The version the world is on now (`None`: no server installed).
    pub from: Option<String>,
    /// Set the current map aside and start a fresh one.
    pub fresh_map: bool,
    pub mods: ModPlan,
    /// Archive the world and mods first. Off only for a world created a
    /// moment ago, whose files are copies of another world's.
    pub backup: bool,
}

/// Back up, install the new server, move the mods, then (optionally) set the
/// old map aside. Call only while this world's server is stopped.
pub async fn change_version(
    http: &Http,
    modrinth: &Modrinth,
    paths: &Paths,
    backup_dir: &Path,
    change: &VersionChange,
    mut progress: impl FnMut(String),
) -> Result<ChangeReport> {
    let mut report = ChangeReport::default();
    let level = backup::level_name(paths);
    if backup::world_session_in_use(&paths.server, &level) {
        return Err(Error::msg(
            "stop this world's server before changing its version",
        ));
    }

    if change.backup {
        progress("Backing up the world and mods…".into());
    }
    if change.backup && paths.server.join(&level).is_dir() {
        report.archives.push(
            backup::create(paths, backup_dir, &level, false)
                .await?
                .file_name,
        );
    }
    let has_mods = std::fs::read_dir(&paths.mods).is_ok_and(|mut d| d.next().is_some());
    if change.backup && has_mods {
        report.archives.push(
            backup::create_mods(paths, backup_dir, false)
                .await?
                .file_name,
        );
    }

    // The map is set aside before anything is installed: if that fails,
    // nothing has changed yet and the error can simply be returned.
    if change.fresh_map {
        let tag = change.from.as_deref().unwrap_or("old");
        report.map_moved_to = set_map_aside(paths, &level, tag)?;
    }

    let installed_server = install::install(http, paths, &change.plan, |p| {
        progress(match p {
            InstallProgress::Step(s) => s,
            InstallProgress::Download {
                name,
                downloaded,
                total,
            } => match total {
                Some(t) if t > 0 => format!("Downloading {name}: {}%", downloaded * 100 / t),
                _ => format!("Downloading {name}: {} KiB", downloaded / 1024),
            },
        });
    })
    .await;
    report.java_min = match installed_server {
        Ok(java) => java,
        Err(e) => {
            // Nothing else changed: bring the map back and report the failure.
            if let Some(moved) = &report.map_moved_to {
                restore_map(paths, &level, moved)?;
            }
            return Err(e);
        }
    };

    // From here on the new server is installed, so the world *is* on the new
    // version: later problems are reported in the result, never returned as
    // an error that would leave the recorded version wrong.
    progress("Moving mods to the new version…".into());
    let installed = match mods::scan(paths) {
        Ok(v) => v,
        Err(e) => {
            report.mods.failed.push((
                "the mods folder (could not be read, so no mod was moved or turned off)".into(),
                e.to_string(),
            ));
            Vec::new()
        }
    };
    report.mods = mods::update_all(
        http,
        modrinth,
        paths,
        &installed,
        &change.mods.swap,
        &change.plan.minecraft_version,
        "fabric",
    )
    .await;
    for m in &change.mods.unavailable {
        if let Some(now) = installed.iter().find(|i| i.sha512 == m.sha512 && i.enabled) {
            match mods::set_enabled(now, false) {
                Ok(_) => report.disabled.push(now.display_name().to_string()),
                Err(e) => report
                    .mods
                    .failed
                    .push((now.display_name().to_string(), e.to_string())),
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ver(project: &str, sha: &str, kind: &str) -> Version {
        serde_json::from_value(serde_json::json!({
            "id": format!("{project}-{sha}"),
            "project_id": project,
            "name": project,
            "version_number": "1",
            "version_type": kind,
            "files": [{"hashes": {"sha1": "", "sha512": sha}, "url": "u",
                       "filename": format!("{sha}.jar"), "primary": true, "size": 1}]
        }))
        .unwrap()
    }

    fn jar(sha: &str, enabled: bool) -> InstalledMod {
        InstalledMod {
            path: PathBuf::from(format!("/m/{sha}.jar")),
            jar_name: format!("{sha}.jar"),
            enabled,
            meta: None,
            sha512: sha.into(),
        }
    }

    #[test]
    fn plan_prefers_releases_keeps_fitting_jars_and_disables_the_rest() {
        let installed = vec![
            jar("a", true),  // release build exists
            jar("b", true),  // only a beta exists
            jar("c", true),  // current jar already supports the target
            jar("d", true),  // nothing for the target
            jar("e", false), // disabled: left alone
            jar("f", true),  // only a client-only build
        ];
        let mut release = HashMap::new();
        release.insert("a".to_string(), ver("pa", "a-rel", "release"));
        release.insert("c".to_string(), ver("pc", "c", "release"));
        let mut any = release.clone();
        any.insert("a".to_string(), ver("pa", "a-alpha", "alpha"));
        any.insert("b".to_string(), ver("pb", "b-beta", "beta"));
        let mut client = ver("pf", "f2", "release");
        client.environment = Some("client_only".into());
        any.insert("f".to_string(), client);

        let plan = split_plan(&installed, &release, &any);
        assert_eq!(
            plan.swap["a"].primary_file().unwrap().hashes.sha512,
            "a-rel"
        );
        assert_eq!(
            plan.swap["b"].primary_file().unwrap().hashes.sha512,
            "b-beta"
        );
        assert_eq!(plan.swap.len(), 2);
        assert_eq!(plan.unchanged, 1);
        let gone: Vec<&str> = plan.unavailable.iter().map(|m| m.sha512.as_str()).collect();
        assert_eq!(gone, ["d", "f"]);
    }

    #[test]
    fn older_is_judged_by_list_order() {
        let order: Vec<String> = ["26.3", "1.21.4", "1.18.2"].map(String::from).to_vec();
        assert!(is_older(&order, "26.3", "1.18.2"));
        assert!(!is_older(&order, "1.18.2", "26.3"));
        assert!(!is_older(&order, "26.3", "26.3"));
        assert!(!is_older(&order, "26.3", "unknown"));
    }

    #[test]
    fn the_old_map_is_kept_under_a_new_name() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-ver-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let p = Paths::with_data_dir(&root);
        p.ensure_dirs().unwrap();
        std::fs::create_dir_all(p.server.join("world/region")).unwrap();
        std::fs::write(p.server.join("world/level.dat"), b"x").unwrap();
        std::fs::create_dir_all(p.server.join("world_nether")).unwrap();

        let moved = set_map_aside(&p, "world", "26.3").unwrap();
        assert_eq!(moved.as_deref(), Some("world-26.3"));
        assert!(p.server.join("world-26.3/level.dat").is_file());
        assert!(p.server.join("world-26.3_nether").is_dir());
        assert!(!p.server.join("world").exists());

        // A second change to the same tag never overwrites the first copy.
        std::fs::create_dir_all(p.server.join("world")).unwrap();
        let again = set_map_aside(&p, "world", "26.3").unwrap();
        assert_eq!(again.as_deref(), Some("world-26.3-2"));
        assert!(p.server.join("world-26.3/level.dat").is_file());

        assert_eq!(
            set_map_aside(&p, "world", "x").unwrap(),
            None,
            "no world, nothing to do"
        );

        // restore_map undoes it exactly.
        std::fs::create_dir_all(p.server.join("world")).unwrap();
        std::fs::create_dir_all(p.server.join("world_nether")).unwrap();
        std::fs::write(p.server.join("world_nether/x"), b"n").unwrap();
        let moved = set_map_aside(&p, "world", "26.3").unwrap().unwrap();
        assert!(!p.server.join("world_nether").exists());
        restore_map(&p, "world", &moved).unwrap();
        assert!(p.server.join("world_nether/x").is_file());
        assert!(!p.server.join(format!("{moved}_nether")).exists());
        std::fs::remove_dir_all(&root).ok();
    }
}
