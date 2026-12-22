//! The `mods/` directory: enumerating what is installed, toggling mods on and
//! off, and installing new ones (with their required dependencies) from Modrinth.
//!
//! A mod is "disabled" by renaming `foo.jar` to `foo.jar.disabled` — Fabric
//! ignores it, but it stays put so it can be re-enabled without downloading
//! again.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::SystemTime;

use crate::error::{Error, Result};
use crate::hash::sha512_hex;
use crate::instance::ModUpdatePolicy;
use crate::modmeta::{self, ModMeta};
use crate::net::modrinth::{self, Modrinth, Resolution, Version};
use crate::net::Http;
use crate::paths::Paths;

const DISABLED_SUFFIX: &str = ".disabled";

/// One jar in the `mods/` directory.
#[derive(Debug, Clone)]
pub struct InstalledMod {
    /// Absolute path to the jar (with or without the `.disabled` suffix).
    pub path: PathBuf,
    /// The active filename, e.g. `sodium-fabric-0.5.8.jar`.
    pub jar_name: String,
    pub enabled: bool,
    /// Identity from the jar's `fabric.mod.json`, if it could be read.
    pub meta: Option<ModMeta>,
    pub sha512: String,
}

impl InstalledMod {
    /// Best available human label.
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.meta
            .as_ref()
            .and_then(|m| m.name.as_deref().or(Some(m.id.as_str())))
            .unwrap_or(&self.jar_name)
    }

    #[must_use]
    pub fn version_label(&self) -> Option<&str> {
        self.meta.as_ref().and_then(|m| m.version.as_deref())
    }
}

/// Identity of a jar's *contents*, cheap enough to compute for every file on
/// every scan: its size and last-modified time. Deliberately not the path —
/// enabling or disabling a mod only renames it, and re-hashing 300 MB of
/// unchanged jars because of a rename is exactly the cost this avoids.
type ContentKey = (u64, SystemTime);

/// Memo of the expensive half of [`scan`]: the SHA-512 and the
/// `fabric.mod.json` read, which together mean opening and streaming every jar
/// in `mods/`.
///
/// A rescan runs on the GTK main thread after *every* toggle, remove, install
/// and page switch, so on a 200-mod pack the uncached version is a visible
/// freeze each time. Keyed by [`ContentKey`], so a jar that was rewritten in
/// place (an update installing over the same filename) gets a fresh
/// modification time and is re-hashed, while a mere rename is free.
#[derive(Debug, Default)]
pub struct ScanCache {
    entries: HashMap<ContentKey, (String, Option<ModMeta>)>,
}

/// Enumerate `mods/`, hashing and reading metadata for each jar.
pub fn scan(paths: &Paths) -> Result<Vec<InstalledMod>> {
    scan_cached(paths, &mut ScanCache::default())
}

/// [`scan`], reusing digests and metadata for jars whose size and modification
/// time are unchanged since the last call with this `cache`.
pub fn scan_cached(paths: &Paths, cache: &mut ScanCache) -> Result<Vec<InstalledMod>> {
    let dir = &paths.mods;
    if !dir.is_dir() {
        cache.entries.clear();
        return Ok(Vec::new());
    }

    let mut mods = Vec::new();
    // Rebuilt from scratch each scan so entries for removed jars cannot pile up
    // for as long as the app is open.
    let mut fresh: HashMap<ContentKey, (String, Option<ModMeta>)> = HashMap::new();

    for entry in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
        let entry = entry.map_err(|e| Error::io(dir, e))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let (jar_name, enabled) = match name.strip_suffix(DISABLED_SUFFIX) {
            Some(base) if base.ends_with(".jar") => (base.to_string(), false),
            _ if name.ends_with(".jar") => (name.clone(), true),
            _ => continue,
        };

        let key = entry
            .metadata()
            .ok()
            .and_then(|m| Some((m.len(), m.modified().ok()?)));
        // No usable key (a filesystem without mtimes): fall back to hashing,
        // which is correct, just not cached.
        let hit = key.and_then(|k| cache.entries.get(&k).cloned());
        let (sha512, meta) = match hit {
            Some(cached) => cached,
            None => (sha512_hex(&path)?, modmeta::read_from_jar(&path).ok()),
        };
        if let Some(k) = key {
            fresh.insert(k, (sha512.clone(), meta.clone()));
        }

        mods.push(InstalledMod {
            path,
            jar_name,
            enabled,
            meta,
            sha512,
        });
    }

    cache.entries = fresh;
    mods.sort_by_key(|m| m.display_name().to_lowercase());
    Ok(mods)
}

/// Enable or disable a mod by (un)suffixing its filename. Returns the new path.
pub fn set_enabled(target: &InstalledMod, enabled: bool) -> Result<PathBuf> {
    if target.enabled == enabled {
        return Ok(target.path.clone());
    }
    let new_path = if enabled {
        target.path.with_file_name(&target.jar_name)
    } else {
        target
            .path
            .with_file_name(format!("{}{DISABLED_SUFFIX}", target.jar_name))
    };
    std::fs::rename(&target.path, &new_path).map_err(|e| Error::io(&new_path, e))?;
    Ok(new_path)
}

/// Folder in the server directory that removed jars are moved to, so a
/// removal can be undone. Fabric only loads jars directly in `mods/`.
pub const REMOVED_DIR: &str = "removed-mods";
/// Removed jars kept for undo; older ones are deleted.
const REMOVED_KEEP: usize = 20;

/// Move a mod out of `mods/` into [`REMOVED_DIR`]. Returns where it went.
pub fn remove_to_trash(paths: &Paths, target: &InstalledMod) -> Result<PathBuf> {
    let trash = paths.server.join(REMOVED_DIR);
    std::fs::create_dir_all(&trash).map_err(|e| Error::io(&trash, e))?;
    let name = target
        .path
        .file_name()
        .ok_or_else(|| Error::msg("a mod path without a file name"))?;
    let dest = trash.join(name);
    std::fs::rename(&target.path, &dest).map_err(|e| Error::io(&dest, e))?;
    // Bump the mtime so pruning keeps the most recently removed jars.
    let _ = std::fs::File::options()
        .append(true)
        .open(&dest)
        .and_then(|f| f.set_modified(SystemTime::now()));
    prune_trash(&trash, REMOVED_KEEP);
    Ok(dest)
}

/// Put a jar moved by [`remove_to_trash`] back into `mods/`.
pub fn restore_from_trash(paths: &Paths, trashed: &std::path::Path) -> Result<PathBuf> {
    let trash = paths.server.join(REMOVED_DIR);
    if trashed.parent() != Some(trash.as_path()) {
        return Err(Error::msg("that file is not in the removed-mods folder"));
    }
    let name = trashed
        .file_name()
        .ok_or_else(|| Error::msg("a path without a file name"))?;
    let dest = paths.mods.join(name);
    if dest.exists() {
        return Err(Error::msg(format!(
            "{} is already back in mods/",
            dest.display()
        )));
    }
    std::fs::rename(trashed, &dest).map_err(|e| Error::io(&dest, e))?;
    Ok(dest)
}

fn prune_trash(dir: &std::path::Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

/// Permanently delete a mod jar.
pub fn remove(target: &InstalledMod) -> Result<()> {
    std::fs::remove_file(&target.path).map_err(|e| Error::io(&target.path, e))
}

/// Download one Modrinth [`Version`]'s primary file into `mods/`, via the cache.
/// Returns the installed path, or `None` if that exact file is already present.
pub async fn install_version(
    http: &Http,
    paths: &Paths,
    version: &Version,
) -> Result<Option<PathBuf>> {
    install_version_cached(http, paths, version, &mut ScanCache::default()).await
}

/// [`install_version`], reusing `cache` for the "is this content already in
/// `mods/`?" check.
///
/// That check is a full [`scan`] — every jar in `mods/` opened, streamed and
/// SHA-512'd. Installing one mod with dependencies calls it once per version,
/// so an eight-dependency install on a large pack re-hashed the whole mods
/// directory nine times, on the GTK main thread. The cache re-stats the
/// directory on every call, so a jar written by one iteration is still seen by
/// the next — it skips the hashing, not the listing.
pub async fn install_version_cached(
    http: &Http,
    paths: &Paths,
    version: &Version,
    cache: &mut ScanCache,
) -> Result<Option<PathBuf>> {
    let file = version
        .primary_file()
        .ok_or_else(|| Error::msg(format!("Modrinth version {} has no file", version.id)))?;

    // `filename` and `hashes.sha512` come straight off the network. Both are
    // joined onto our directories, so neither is trusted as-is: a filename
    // carrying a separator (or `..`) would escape `cache/` and `mods/`, and a
    // hash that is not 128 hex digits could do the same through the prefix
    // (`../../../../x`) — or panic the slice on a short one.
    let filename = safe_file_name(&file.filename)?;
    let expected = safe_sha512(&file.hashes.sha512).ok_or_else(|| {
        Error::msg(format!(
            "Modrinth returned a malformed SHA-512 for {filename}"
        ))
    })?;
    let hash_prefix = &expected[..16];

    // Already installed (same content)?
    if scan_cached(paths, cache)?
        .iter()
        .any(|m| m.sha512 == expected)
    {
        return Ok(None);
    }

    let cache_path = paths.cache.join(format!("{hash_prefix}-{filename}"));
    if !cache_path.is_file() {
        http.download_to_file("Modrinth CDN", &file.url, &cache_path, |_, _| {})
            .await?;
    }
    if sha512_hex(&cache_path)? != expected {
        let _ = std::fs::remove_file(&cache_path);
        return Err(Error::msg(format!(
            "{filename} failed SHA-512 verification"
        )));
    }

    let dest = paths.mods.join(filename);
    std::fs::create_dir_all(&paths.mods).map_err(|e| Error::io(&paths.mods, e))?;
    std::fs::copy(&cache_path, &dest).map_err(|e| Error::io(&dest, e))?;
    Ok(Some(dest))
}

/// Reduce a filename from a remote API to a bare file-name component, refusing
/// anything that would resolve outside the directory it is joined onto.
fn safe_file_name(raw: &str) -> Result<&str> {
    let rejected = || {
        Error::msg(format!(
            "Modrinth returned an unusable file name `{raw}`; refusing to write it"
        ))
    };
    if raw.contains('/') || raw.contains('\\') || raw.contains('\0') {
        return Err(rejected());
    }
    let name = raw.trim();
    if name.is_empty() || name == "." || name == ".." {
        return Err(rejected());
    }
    Ok(name)
}

/// A SHA-512 from a remote API, lower-cased, if it is exactly 128 hex digits.
/// [`sha512_hex`] emits lower case, so the result compares directly.
fn safe_sha512(raw: &str) -> Option<String> {
    (raw.len() == 128 && raw.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| raw.to_ascii_lowercase())
}

/// Replace an installed mod with a newer Modrinth [`Version`].
///
/// Installs the new jar, then deletes the old one **only if** the update landed
/// under a different filename. When the new version keeps the same name,
/// [`install_version`] has already overwritten it in place and deleting `old`
/// would take the update with it. A no-op (`None` from `install_version`, i.e.
/// the new content was already present) still removes the stale jar.
///
/// The one exception is `old` *being* the requested version already: then the
/// "already present" no-op refers to `old` itself and removing it would delete
/// the mod outright. Today's callers cannot reach that — [`check_updates`] drops
/// any version whose file is already installed — but this is a public API, so
/// the identity case is checked here rather than relied on upstream.
pub async fn update(
    http: &Http,
    paths: &Paths,
    old: &InstalledMod,
    new_version: &Version,
) -> Result<()> {
    if new_version
        .primary_file()
        .is_some_and(|f| f.hashes.sha512 == old.sha512)
    {
        return Ok(()); // already this version: nothing to install, nothing to delete
    }
    let installed = install_version(http, paths, new_version).await?;
    if should_remove_old(installed.as_deref(), &old.path) {
        remove(old)?;
    }
    // A disabled mod stays disabled: the new jar lands as `foo.jar`, so give
    // it the suffix the old one had.
    if let (false, Some(new_path)) = (old.enabled, installed) {
        let mut disabled = new_path.clone().into_os_string();
        disabled.push(DISABLED_SUFFIX);
        std::fs::rename(&new_path, &disabled).map_err(|e| Error::io(&new_path, e))?;
    }
    Ok(())
}

/// Whether the previous jar at `old_path` should be deleted after an update
/// installed to `new_path` (`None` = nothing was written because the content
/// was already present).
fn should_remove_old(new_path: Option<&std::path::Path>, old_path: &std::path::Path) -> bool {
    new_path != Some(old_path)
}

/// Install a resolved dependency set. Returns the paths that were newly written.
pub async fn apply_resolution(
    http: &Http,
    paths: &Paths,
    resolution: &Resolution,
) -> Result<Vec<PathBuf>> {
    let mut installed = Vec::new();
    // One cache across the whole set: the dependency list is exactly the case
    // where the repeated `mods/` rescan hurts most.
    let mut cache = ScanCache::default();
    for version in &resolution.to_install {
        if let Some(path) = install_version_cached(http, paths, version, &mut cache).await? {
            installed.push(path);
        }
    }
    Ok(installed)
}

/// Resolve and install a project's newest compatible version plus dependencies.
pub async fn install_project(
    http: &Http,
    modrinth: &Modrinth,
    paths: &Paths,
    project_id: &str,
    mc: &str,
    loader: &str,
) -> Result<Resolution> {
    let candidates = modrinth.project_versions(project_id, mc, loader).await?;
    let root = modrinth::choose_version(&candidates, mc, loader)
        .cloned()
        .ok_or_else(|| {
            Error::Dependency(format!(
                "`{project_id}` has no build for Minecraft {mc} / {loader}"
            ))
        })?;
    let mut resolution = modrinth::resolve(modrinth, root, mc, loader).await?;
    let installed = scan(paths)?;
    let present = installed_projects(modrinth, &installed).await?;
    let deps = missing_dependencies(&resolution, &present);
    resolution.to_install.truncate(1);
    resolution.to_install.extend(deps);
    apply_resolution(http, paths, &resolution).await?;
    Ok(resolution)
}

/// For every installed jar Modrinth recognises, the newest version allowed by
/// `policy` when it differs from what is installed. Keyed by the installed
/// jar's SHA-512.
pub async fn check_updates(
    modrinth: &Modrinth,
    installed: &[InstalledMod],
    mc: &str,
    loader: &str,
    policy: &ModUpdatePolicy,
) -> Result<HashMap<String, Version>> {
    let hashes: Vec<String> = installed.iter().map(|m| m.sha512.clone()).collect();
    let latest = modrinth
        .check_updates(&hashes, mc, loader, policy.channel.version_types())
        .await?;
    let current = modrinth.versions_by_hash(&hashes).await?;
    Ok(filter_updates(latest, &current, installed, policy))
}

/// Drop offers that would do harm or nothing: the file already installed, a
/// build not newer than the installed one, a client-only build (it crashes a
/// dedicated server), a pinned project.
///
/// "Not newer" matters because the update endpoint answers "newest build in
/// the allowed channels", not "newer than yours": with a beta installed and
/// the channel set to releases, the newest release is older, and taking it
/// would downgrade the mod. `current` is the installed jar's own Modrinth
/// version, keyed by SHA-512; jars Modrinth does not know are never offered.
#[must_use]
pub fn filter_updates(
    mut latest: HashMap<String, Version>,
    current: &HashMap<String, Version>,
    installed: &[InstalledMod],
    policy: &ModUpdatePolicy,
) -> HashMap<String, Version> {
    let have: HashSet<&str> = installed.iter().map(|m| m.sha512.as_str()).collect();
    latest.retain(|sha, v| {
        let new_file = v
            .primary_file()
            .is_some_and(|f| !have.contains(f.hashes.sha512.as_str()));
        let newer = current
            .get(sha)
            .is_some_and(|cur| v.date_published > cur.date_published);
        new_file && newer && !v.client_only() && !policy.pinned.contains(&v.project_id)
    });
    latest
}

/// What [`update_all`] did, for the console and the Mods page.
#[derive(Debug, Default, Clone)]
pub struct UpdateReport {
    /// `(mod, old version label, new version number)`.
    pub updated: Vec<(String, String, String)>,
    /// Required dependencies the new versions brought in.
    pub added: Vec<String>,
    /// `(mod, reason)` — one failure never stops the rest.
    pub failed: Vec<(String, String)>,
}

impl UpdateReport {
    #[must_use]
    pub fn summary(&self) -> String {
        let mut s = format!("Updated {} mod(s)", self.updated.len());
        if !self.added.is_empty() {
            s.push_str(&format!(", added {} dependency(ies)", self.added.len()));
        }
        if !self.failed.is_empty() {
            s.push_str(&format!(", {} failed", self.failed.len()));
        }
        s.push('.');
        s
    }
}

/// Modrinth project id of every installed jar Modrinth recognises.
pub async fn installed_projects(
    modrinth: &Modrinth,
    installed: &[InstalledMod],
) -> Result<HashSet<String>> {
    let hashes: Vec<String> = installed.iter().map(|m| m.sha512.clone()).collect();
    Ok(modrinth
        .versions_by_hash(&hashes)
        .await?
        .into_values()
        .map(|v| v.project_id)
        .filter(|p| !p.is_empty())
        .collect())
}

/// The dependencies in `resolution` that still need installing: everything
/// after the root whose project is not already present. Without this an
/// update or install would drop a second copy of e.g. Fabric API next to the
/// one already there, and Fabric refuses to start with duplicate mod ids.
#[must_use]
pub fn missing_dependencies(resolution: &Resolution, present: &HashSet<String>) -> Vec<Version> {
    resolution
        .to_install
        .iter()
        .skip(1)
        .filter(|v| v.project_id.is_empty() || !present.contains(&v.project_id))
        .cloned()
        .collect()
}

/// Apply every offer in `updates` (keyed by installed SHA-512), installing
/// any new required dependencies. Disabled mods are left alone. Carries on
/// past failures and reports them.
pub async fn update_all(
    http: &Http,
    modrinth: &Modrinth,
    paths: &Paths,
    installed: &[InstalledMod],
    updates: &HashMap<String, Version>,
    mc: &str,
    loader: &str,
) -> UpdateReport {
    let mut report = UpdateReport::default();
    // Unknown which projects are installed means dependencies cannot be
    // checked; installing them blind is what duplicates Fabric API.
    let wanted = installed
        .iter()
        .filter(|m| m.enabled && updates.contains_key(&m.sha512))
        .count();
    if wanted == 0 {
        return report;
    }
    // Without knowing which projects are installed, new required dependencies
    // cannot be checked: installing them blind duplicates Fabric API, skipping
    // them leaves updated mods without a library. Apply nothing instead.
    let mut present = match installed_projects(modrinth, installed).await {
        Ok(p) => p,
        Err(e) => {
            report.failed.push((
                format!("{wanted} update(s), not applied: installed mods could not be identified"),
                e.to_string(),
            ));
            return report;
        }
    };
    for old in installed.iter().filter(|m| m.enabled) {
        let Some(new_version) = updates.get(&old.sha512) else {
            continue;
        };
        let name = old.display_name().to_string();
        if let Err(e) = update(http, paths, old, new_version).await {
            report.failed.push((name, e.to_string()));
            continue;
        }
        report.updated.push((
            name.clone(),
            old.version_label().unwrap_or("?").to_string(),
            new_version.version_number.clone(),
        ));
        present.insert(new_version.project_id.clone());

        match modrinth::resolve(modrinth, new_version.clone(), mc, loader).await {
            Ok(resolution) => {
                for dep in missing_dependencies(&resolution, &present) {
                    match install_version(http, paths, &dep).await {
                        Ok(_) => {
                            present.insert(dep.project_id.clone());
                            report.added.push(dep.name.clone());
                        }
                        Err(e) => report.failed.push((dep.name.clone(), e.to_string())),
                    }
                }
            }
            Err(e) => report
                .failed
                .push((format!("{name} (dependencies)"), e.to_string())),
        }
    }
    report
}

/// Result of [`check_and_update`].
#[derive(Debug, Default, Clone)]
pub struct AutoUpdateOutcome {
    /// The `mods/` archive taken before anything changed; `None` when there
    /// was nothing to update.
    pub archive: Option<crate::ops::backup::BackupEntry>,
    pub report: UpdateReport,
}

/// The whole "update my mods" action: scan, ask Modrinth, and if anything is
/// offered, archive `mods/` into `backup_dir` first, then apply. The archive is
/// what makes it safe to run unattended — one click restores the old jars.
/// Call only while the server is stopped.
pub async fn check_and_update(
    http: &Http,
    modrinth: &Modrinth,
    paths: &Paths,
    backup_dir: &std::path::Path,
    mc: &str,
    loader: &str,
    policy: &ModUpdatePolicy,
) -> Result<AutoUpdateOutcome> {
    let installed = scan(paths)?;
    let offers = check_updates(modrinth, &installed, mc, loader, policy).await?;
    let wanted = installed
        .iter()
        .filter(|m| m.enabled && offers.contains_key(&m.sha512))
        .count();
    if wanted == 0 {
        return Ok(AutoUpdateOutcome::default());
    }
    let archive = crate::ops::backup::create_mods(paths, backup_dir, false).await?;
    let report = update_all(http, modrinth, paths, &installed, &offers, mc, loader).await;
    Ok(AutoUpdateOutcome {
        archive: Some(archive),
        report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::path::Path;

    fn write_jar(dir: &Path, name: &str, mod_id: &str) {
        let path = dir.join(name);
        let file = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file::<_, ()>("fabric.mod.json", zip::write::FileOptions::default())
            .unwrap();
        write!(
            zip,
            r#"{{"id":"{mod_id}","name":"{mod_id}","version":"1.0.0"}}"#
        )
        .unwrap();
        zip.finish().unwrap();
    }

    fn temp_paths() -> Paths {
        let root = std::env::temp_dir().join(format!(
            "mcsm-mods-{}-{}",
            std::process::id(),
            fastrand_like()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        paths
    }

    fn fastrand_like() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[test]
    fn scan_classifies_enabled_and_disabled() {
        let paths = temp_paths();
        write_jar(&paths.mods, "alpha.jar", "alpha");
        write_jar(&paths.mods, "beta.jar.disabled", "beta");

        let mods = scan(&paths).unwrap();
        assert_eq!(mods.len(), 2);
        let alpha = mods.iter().find(|m| m.jar_name == "alpha.jar").unwrap();
        let beta = mods.iter().find(|m| m.jar_name == "beta.jar").unwrap();
        assert!(alpha.enabled);
        assert!(!beta.enabled);
        assert_eq!(beta.display_name(), "beta");

        std::fs::remove_dir_all(&paths.root).ok();
    }

    #[test]
    fn toggle_round_trips_the_suffix() {
        let paths = temp_paths();
        write_jar(&paths.mods, "gamma.jar", "gamma");
        let mods = scan(&paths).unwrap();
        let gamma = &mods[0];

        let disabled = set_enabled(gamma, false).unwrap();
        assert!(disabled.to_string_lossy().ends_with("gamma.jar.disabled"));
        assert!(!paths.mods.join("gamma.jar").exists());

        let rescanned = scan(&paths).unwrap();
        let again = set_enabled(&rescanned[0], true).unwrap();
        assert!(again.to_string_lossy().ends_with("gamma.jar"));

        std::fs::remove_dir_all(&paths.root).ok();
    }

    #[test]
    fn a_cached_scan_matches_an_uncached_one_and_reuses_entries() {
        let paths = temp_paths();
        write_jar(&paths.mods, "alpha.jar", "alpha");
        write_jar(&paths.mods, "beta.jar.disabled", "beta");

        let mut cache = ScanCache::default();
        let cold = scan_cached(&paths, &mut cache).unwrap();
        assert_eq!(cache.entries.len(), 2, "both jars should be memoised");

        let warm = scan_cached(&paths, &mut cache).unwrap();
        assert_eq!(cold.len(), warm.len());
        for (a, b) in cold.iter().zip(&warm) {
            assert_eq!(a.jar_name, b.jar_name);
            assert_eq!(a.enabled, b.enabled);
            assert_eq!(a.sha512, b.sha512);
            assert_eq!(a.meta, b.meta);
        }
        // Same answer as the uncached entry point.
        let plain = scan(&paths).unwrap();
        assert_eq!(
            plain.iter().map(|m| &m.sha512).collect::<Vec<_>>(),
            warm.iter().map(|m| &m.sha512).collect::<Vec<_>>()
        );

        std::fs::remove_dir_all(&paths.root).ok();
    }

    /// The cache must never outlive the bytes it describes. Enabling a mod is
    /// a rename (same content — the entry should be reused), while an update
    /// rewrites the jar in place under the *same* filename, which must
    /// invalidate: a stale digest there would silently corrupt both the
    /// "already installed" check and Modrinth's update lookup, which are keyed
    /// on SHA-512.
    #[test]
    fn the_cache_survives_a_rename_but_not_a_rewrite() {
        let paths = temp_paths();
        write_jar(&paths.mods, "gamma.jar", "gamma");

        let mut cache = ScanCache::default();
        let before = scan_cached(&paths, &mut cache).unwrap();
        let original_hash = before[0].sha512.clone();

        // Disable: a rename, content untouched.
        set_enabled(&before[0], false).unwrap();
        let renamed = scan_cached(&paths, &mut cache).unwrap();
        assert!(!renamed[0].enabled);
        assert_eq!(renamed[0].sha512, original_hash, "a rename must not rehash");

        // Rewrite the same path with different content, as an update does.
        set_enabled(&renamed[0], true).unwrap();
        // Filesystem mtimes are coarse on some setups; make the change
        // unambiguous so this asserts invalidation, not timer resolution.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_jar(&paths.mods, "gamma.jar", "gamma-but-rebuilt-differently");
        let rewritten = scan_cached(&paths, &mut cache).unwrap();
        assert_ne!(
            rewritten[0].sha512, original_hash,
            "a rewritten jar must be re-hashed, not served from the cache"
        );
        assert_eq!(rewritten[0].sha512, sha512_hex(&rewritten[0].path).unwrap());

        std::fs::remove_dir_all(&paths.root).ok();
    }

    /// A cache carried across an install run must still notice jars that run
    /// wrote. `apply_resolution` reuses one cache for every dependency, so a
    /// cache that only listed the directory once would miss the mod installed
    /// by the previous iteration and happily install it again.
    #[test]
    fn a_reused_cache_still_sees_jars_added_between_calls() {
        let paths = temp_paths();
        write_jar(&paths.mods, "first.jar", "first");

        let mut cache = ScanCache::default();
        assert_eq!(scan_cached(&paths, &mut cache).unwrap().len(), 1);

        write_jar(&paths.mods, "second.jar", "second");
        let after = scan_cached(&paths, &mut cache).unwrap();
        assert_eq!(
            after.len(),
            2,
            "a jar added since the last scan must appear"
        );
        assert!(after.iter().any(|m| m.jar_name == "second.jar"));
        for m in &after {
            assert_eq!(m.sha512, sha512_hex(&m.path).unwrap());
        }

        std::fs::remove_dir_all(&paths.root).ok();
    }

    #[test]
    fn removed_jars_do_not_linger_in_the_cache() {
        let paths = temp_paths();
        write_jar(&paths.mods, "delta.jar", "delta");
        let mut cache = ScanCache::default();
        assert_eq!(scan_cached(&paths, &mut cache).unwrap().len(), 1);
        assert_eq!(cache.entries.len(), 1);

        std::fs::remove_file(paths.mods.join("delta.jar")).unwrap();
        assert!(scan_cached(&paths, &mut cache).unwrap().is_empty());
        assert!(cache.entries.is_empty(), "the cache must not grow forever");

        std::fs::remove_dir_all(&paths.root).ok();
    }

    #[test]
    fn update_keeps_old_jar_only_when_new_reused_its_path() {
        let same = std::path::Path::new("/m/sodium.jar");
        let other = std::path::Path::new("/m/sodium-0.6.jar");

        // New version wrote a different filename: delete the old one.
        assert!(should_remove_old(Some(other), same));
        // New version overwrote the same file in place: keep it (it *is* the update).
        assert!(!should_remove_old(Some(same), same));
        // Nothing was written (content already present): still drop the stale jar.
        // `update` only reaches this with a *different* jar holding that content;
        // the case where `old` itself is the requested version short-circuits
        // before `install_version` (see `update`).
        assert!(should_remove_old(None, same));
    }

    #[test]
    fn remote_file_names_cannot_escape_the_mods_directory() {
        assert_eq!(safe_file_name("sodium-0.6.jar").unwrap(), "sodium-0.6.jar");
        for hostile in [
            "../../../.bashrc",
            "sub/dir.jar",
            "..\\windows.jar",
            "..",
            ".",
            "",
            "   ",
        ] {
            assert!(
                safe_file_name(hostile).is_err(),
                "`{hostile}` should be rejected"
            );
        }
    }

    /// The hash prefix is joined onto `cache/`, so a "hash" that is really a
    /// path must never get that far.
    #[test]
    fn remote_hashes_must_be_128_hex_digits() {
        let good = "Ab".repeat(64);
        assert_eq!(safe_sha512(&good).unwrap(), "ab".repeat(64));
        for hostile in [
            String::new(),
            "abc".to_string(),
            format!("../../../../tmp/{}", "a".repeat(113)),
            "g".repeat(128),
            "a".repeat(129),
        ] {
            assert!(
                safe_sha512(&hostile).is_none(),
                "`{hostile}` should be rejected"
            );
        }
    }

    fn offer(project: &str, file: &str, sha: &str) -> Version {
        serde_json::from_value(serde_json::json!({
            "id": format!("{project}-v2"),
            "project_id": project,
            "name": format!("{project} 2"),
            "version_number": "2.0.0",
            "version_type": "release",
            "date_published": "2026-01-01T00:00:00Z",
            "files": [{
                "hashes": {"sha1": "", "sha512": sha},
                "url": format!("https://cdn.invalid/{file}"),
                "filename": file,
                "primary": true,
                "size": 1
            }]
        }))
        .unwrap()
    }

    fn installed(sha: &str) -> InstalledMod {
        InstalledMod {
            path: PathBuf::from(format!("/m/{sha}.jar")),
            jar_name: format!("{sha}.jar"),
            enabled: true,
            meta: None,
            sha512: sha.into(),
        }
    }

    #[test]
    fn filter_drops_same_file_client_only_and_pinned() {
        let have = vec![
            installed("a"),
            installed("b"),
            installed("c"),
            installed("d"),
        ];
        let mut latest = HashMap::new();
        latest.insert("a".to_string(), offer("pa", "a2.jar", "a2"));
        latest.insert("b".to_string(), offer("pb", "b.jar", "b")); // same file
        let mut client = offer("pc", "c2.jar", "c2");
        client.environment = Some("client_only".into());
        latest.insert("c".to_string(), client);
        latest.insert("d".to_string(), offer("pd", "d2.jar", "d2"));
        let policy = ModUpdatePolicy {
            pinned: vec!["pd".into()],
            ..ModUpdatePolicy::default()
        };
        let current = dated(&["a", "b", "c", "d"], "2025-01-01T00:00:00Z");
        let kept = filter_updates(latest, &current, &have, &policy);
        let mut keys: Vec<&String> = kept.keys().collect();
        keys.sort();
        assert_eq!(keys, ["a"]);
    }

    fn dated(shas: &[&str], when: &str) -> HashMap<String, Version> {
        shas.iter()
            .map(|sha| {
                let mut v = offer("installed", &format!("{sha}.jar"), sha);
                v.date_published = when.into();
                ((*sha).to_string(), v)
            })
            .collect()
    }

    /// Real case: Fabric API 0.167.0 (beta) installed, channel = releases,
    /// Modrinth offers 0.166.2 (the newest release, published earlier).
    #[test]
    fn an_older_release_is_never_offered_over_a_newer_beta() {
        let have = vec![installed("beta"), installed("unknown")];
        let mut older = offer("fabric-api", "fabric-api-0.166.2.jar", "rel");
        older.date_published = "2026-11-01T00:00:00Z".into();
        let mut newer = offer("fabric-api", "fabric-api-0.168.0.jar", "rel2");
        newer.date_published = "2026-11-20T00:00:00Z".into();
        let current = dated(&["beta"], "2026-11-10T00:00:00Z");
        let policy = ModUpdatePolicy::default();

        let mut latest = HashMap::new();
        latest.insert("beta".to_string(), older);
        latest.insert("unknown".to_string(), newer.clone());
        assert!(filter_updates(latest, &current, &have, &policy).is_empty());

        let mut latest = HashMap::new();
        latest.insert("beta".to_string(), newer);
        assert_eq!(filter_updates(latest, &current, &have, &policy).len(), 1);
    }

    #[test]
    fn missing_dependencies_skips_the_root_and_present_projects() {
        let resolution = Resolution {
            to_install: vec![
                offer("root", "r.jar", "r"),
                offer("fabric-api", "fapi.jar", "f"),
                offer("cloth", "cloth.jar", "c"),
            ],
            ..Resolution::default()
        };
        let present: HashSet<String> = ["fabric-api".to_string()].into();
        let missing = missing_dependencies(&resolution, &present);
        let ids: Vec<&str> = missing.iter().map(|v| v.project_id.as_str()).collect();
        assert_eq!(ids, ["cloth"]);
    }

    #[tokio::test]
    async fn updating_a_disabled_mod_keeps_it_disabled() {
        let paths = temp_paths();
        write_jar(&paths.mods, "spell-1.0.jar.disabled", "spell");
        let old = scan(&paths).unwrap().pop().unwrap();
        assert!(!old.enabled);

        // Seed the download cache so no network is touched.
        let body = b"spell 2.0 jar";
        let tmp = paths.cache.join("seed");
        std::fs::write(&tmp, body).unwrap();
        let sha = sha512_hex(&tmp).unwrap();
        std::fs::rename(
            &tmp,
            paths.cache.join(format!("{}-spell-2.0.jar", &sha[..16])),
        )
        .unwrap();

        let http = Http::new().unwrap();
        update(&http, &paths, &old, &offer("spell", "spell-2.0.jar", &sha))
            .await
            .unwrap();
        assert!(paths.mods.join("spell-2.0.jar.disabled").is_file());
        assert!(!paths.mods.join("spell-2.0.jar").exists());
        assert!(!paths.mods.join("spell-1.0.jar.disabled").exists());

        std::fs::remove_dir_all(&paths.root).ok();
    }

    #[test]
    fn removed_mods_can_be_put_back() {
        let paths = temp_paths();
        write_jar(&paths.mods, "lava.jar", "lava");
        let lava = scan(&paths).unwrap().pop().unwrap();
        let trashed = remove_to_trash(&paths, &lava).unwrap();
        assert!(scan(&paths).unwrap().is_empty(), "gone from mods/");
        assert!(trashed.is_file());
        restore_from_trash(&paths, &trashed).unwrap();
        assert_eq!(scan(&paths).unwrap().len(), 1);
        assert!(
            restore_from_trash(&paths, &paths.mods.join("lava.jar")).is_err(),
            "only from the trash"
        );

        for n in 0..(REMOVED_KEEP + 3) {
            write_jar(&paths.mods, &format!("m{n}.jar"), &format!("m{n}"));
        }
        for m in scan(&paths).unwrap() {
            remove_to_trash(&paths, &m).unwrap();
        }
        let kept = std::fs::read_dir(paths.server.join(REMOVED_DIR))
            .unwrap()
            .count();
        assert_eq!(kept, REMOVED_KEEP);

        std::fs::remove_dir_all(&paths.root).ok();
    }
}
