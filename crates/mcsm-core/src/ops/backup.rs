//! World backups: `tar --zstd` archives of the level directory (and its
//! `_nether` / `_the_end` siblings if a setup keeps them separate).
//!
//! `zstd` compresses fast enough to run inline and Minecraft worlds are highly
//! compressible, so we shell out to the system `tar`, which every Arch install
//! has, rather than pulling in a tar+zstd crate stack.
//!
//! Restoring requires the server to be stopped — extracting over a live world
//! corrupts region files. The caller is responsible for that ordering.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tokio::process::Command;

use crate::error::{Error, Result};
use crate::paths::Paths;
use crate::properties::Properties;
use crate::util::{local_timestamp, read_to_string_opt, write_atomic};

/// One archive in the `backups/` directory.
#[derive(Debug, Clone)]
pub struct BackupEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub created: SystemTime,
    pub size_bytes: u64,
}

/// The level directories that exist for `level_name`, relative to the server dir.
pub(crate) fn world_dirs(server_dir: &Path, level_name: &str) -> Vec<String> {
    world_dir_names(level_name)
        .into_iter()
        .filter(|name| server_dir.join(name).is_dir())
        .collect()
}

/// The three candidate world directory names for `level_name`, existing or not.
fn world_dir_names(level_name: &str) -> Vec<String> {
    vec![
        level_name.to_string(),
        format!("{level_name}_nether"),
        format!("{level_name}_the_end"),
    ]
}

/// The world directory name from `server.properties` (`level-name`), or
/// `"world"` if it is unset or the file does not exist yet.
#[must_use]
pub fn level_name(paths: &Paths) -> String {
    read_to_string_opt(&paths.server_file("server.properties"))
        .ok()
        .flatten()
        .and_then(|text| {
            Properties::parse(&text)
                .get("level-name")
                .map(str::to_string)
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "world".to_string())
}

/// Which part of the server an archive holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupKind {
    /// The level directory (plus `_nether` / `_the_end` siblings).
    World,
    /// The whole `mods/` directory, enabled and `.disabled` jars alike.
    Mods,
}

impl BackupKind {
    /// Lower-case noun for status lines and row subtitles.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::World => "world",
            Self::Mods => "mods",
        }
    }
}

/// Filename prefixes. Automatic archives carry `auto-` so retention can target
/// them without ever touching a manual backup.
const AUTO_PREFIX: &str = "auto-world-";
const MANUAL_PREFIX: &str = "world-";
const AUTO_MODS_PREFIX: &str = "auto-mods-";
const MANUAL_MODS_PREFIX: &str = "mods-";
const SUFFIX: &str = ".tar.zst";

/// Split one of the app's own archive names into `(automatic, kind, timestamp)`.
///
/// `None` for anything the app did not name — a stray `.tar.zst` the user
/// dropped into the folder, a `.part` scratch file, a name whose timestamp is
/// not the `YYYY-MM-DD_HH-MM-SS` shape [`crate::util::local_timestamp`] makes.
/// The cloud module uses this as its allow-list: only names that parse are
/// ever handed to rclone.
#[must_use]
pub fn parse_archive_name(name: &str) -> Option<(bool, BackupKind, &str)> {
    let stem = name.strip_suffix(SUFFIX)?;
    let (auto, kind, ts) = if let Some(ts) = stem.strip_prefix(AUTO_PREFIX) {
        (true, BackupKind::World, ts)
    } else if let Some(ts) = stem.strip_prefix(AUTO_MODS_PREFIX) {
        (true, BackupKind::Mods, ts)
    } else if let Some(ts) = stem.strip_prefix(MANUAL_PREFIX) {
        (false, BackupKind::World, ts)
    } else {
        (
            false,
            BackupKind::Mods,
            stem.strip_prefix(MANUAL_MODS_PREFIX)?,
        )
    };
    crate::util::looks_like_timestamp(ts).then_some((auto, kind, ts))
}

impl BackupEntry {
    /// Whether this archive was made by the automatic-backup timer.
    #[must_use]
    pub fn is_automatic(&self) -> bool {
        parse_archive_name(&self.file_name).is_some_and(|(auto, ..)| auto)
    }

    /// What the archive holds. A `.tar.zst` the app did not name counts as a
    /// world archive — that is what every archive was before mods archives
    /// existed, and the world restore path still verifies the contents.
    #[must_use]
    pub fn kind(&self) -> BackupKind {
        parse_archive_name(&self.file_name).map_or(BackupKind::World, |(_, kind, _)| kind)
    }
}

/// Delete leftover `*.tar.zst.part` files from a backup run that was killed
/// before `tar` finished. They are scratch files, never valid archives, and
/// [`create`] is the only thing that writes them and is never run concurrently.
fn remove_stale_partials(dir: &Path) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .ends_with(".tar.zst.part")
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Existing backups in `dir`, newest first. A missing directory is empty.
pub fn list(dir: &Path) -> Result<Vec<BackupEntry>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
        let entry = entry.map_err(|e| Error::io(dir, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".tar.zst") {
            continue;
        }
        let meta = entry.metadata().map_err(|e| Error::io(entry.path(), e))?;
        entries.push(BackupEntry {
            path: entry.path(),
            file_name: name,
            created: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            size_bytes: meta.len(),
        });
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.created));
    Ok(entries)
}

/// Create a new archive of the current world into `backup_dir`.
///
/// Callers that back up a *running* server should send `save-all flush` and
/// wait a moment first; this function only archives what is on disk. `auto`
/// marks the archive as one made by the automatic-backup timer (see
/// [`prune_auto`]).
pub async fn create(
    paths: &Paths,
    backup_dir: &Path,
    level_name: &str,
    auto: bool,
) -> Result<BackupEntry> {
    let dirs = world_dirs(&paths.server, level_name);
    if dirs.is_empty() {
        return Err(Error::msg(format!(
            "no world directory named `{level_name}` to back up"
        )));
    }
    let prefix = if auto { AUTO_PREFIX } else { MANUAL_PREFIX };
    create_archive(&paths.server, &dirs, backup_dir, prefix).await
}

/// Create a new archive of the whole `mods/` directory (enabled and
/// `.disabled` jars alike) into `backup_dir`.
///
/// Mods are only read by the JVM at startup, so this is safe on a running
/// server with no flush. Prefer [`create_mods_if_changed`], which skips the
/// work when nothing in `mods/` moved.
pub async fn create_mods(paths: &Paths, backup_dir: &Path, auto: bool) -> Result<BackupEntry> {
    if !paths.mods.is_dir() {
        return Err(Error::msg("there is no mods directory to back up"));
    }
    let prefix = if auto {
        AUTO_MODS_PREFIX
    } else {
        MANUAL_MODS_PREFIX
    };
    create_archive(&paths.server, &["mods".to_string()], backup_dir, prefix).await
}

/// Archive a *stopped* world: its map (if generated) and its `mods/` (if
/// any), as manual backups into `backup_dir`. Errors when there is nothing to
/// back up, so a caller never reports an empty success.
pub async fn create_all(paths: &Paths, backup_dir: &Path) -> Result<Vec<BackupEntry>> {
    let mut made = Vec::new();
    let level = level_name(paths);
    if !world_dirs(&paths.server, &level).is_empty() {
        made.push(create(paths, backup_dir, &level, false).await?);
    }
    let has_mods = std::fs::read_dir(&paths.mods).is_ok_and(|mut d| d.next().is_some());
    if has_mods {
        made.push(create_mods(paths, backup_dir, false).await?);
    }
    Ok(made)
}

/// A content fingerprint of `mods_dir`: SHA-256 over the sorted list of
/// `(relative path, size, mtime)` of every file under it.
///
/// Renaming `foo.jar` ⇄ `foo.jar.disabled` changes it; touching nothing does
/// not. Cheap enough to run before every scheduled backup even for a 300-jar
/// folder — it never reads file contents.
pub fn mods_fingerprint(mods_dir: &Path) -> Result<String> {
    use sha2::Digest as _;

    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) -> Result<()> {
        for entry in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
            let entry = entry.map_err(|e| Error::io(dir, e))?;
            let path = entry.path();
            let meta = entry.metadata().map_err(|e| Error::io(&path, e))?;
            if meta.is_dir() {
                walk(&path, base, out)?;
                continue;
            }
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            out.push(format!("{rel}\0{}\0{mtime}\n", meta.len()));
        }
        Ok(())
    }

    let mut lines = Vec::new();
    if mods_dir.is_dir() {
        walk(mods_dir, mods_dir, &mut lines)?;
    }
    lines.sort();
    let mut hasher = sha2::Sha256::new();
    for line in &lines {
        hasher.update(line.as_bytes());
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Archive `mods/` only when it changed since the last time, judged by
/// [`mods_fingerprint`] recorded in `fingerprint_file`.
///
/// Returns `Ok(None)` when the fingerprint matches **and** a local mods
/// archive still exists (so there is something to restore from), or when
/// `mods/` holds no files at all. Otherwise archives and records the new
/// fingerprint.
pub async fn create_mods_if_changed(
    paths: &Paths,
    backup_dir: &Path,
    fingerprint_file: &Path,
    auto: bool,
) -> Result<Option<BackupEntry>> {
    let has_files = paths.mods.is_dir()
        && std::fs::read_dir(&paths.mods)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
    if !has_files {
        return Ok(None);
    }
    let current = mods_fingerprint(&paths.mods)?;
    let recorded = read_to_string_opt(fingerprint_file)?.map(|s| s.trim().to_string());
    let have_archive = list(backup_dir)?
        .iter()
        .any(|e| e.kind() == BackupKind::Mods);
    if recorded.as_deref() == Some(current.as_str()) && have_archive {
        return Ok(None);
    }
    let entry = create_mods(paths, backup_dir, auto).await?;
    write_atomic(fingerprint_file, current.as_bytes())?;
    Ok(Some(entry))
}

/// `tar --zstd` the given `dirs` (relative to `base`) into a new
/// `<prefix><timestamp>.tar.zst` under `backup_dir`. Shared by the world and
/// mods archivers.
async fn create_archive(
    base: &Path,
    dirs: &[String],
    backup_dir: &Path,
    prefix: &str,
) -> Result<BackupEntry> {
    std::fs::create_dir_all(backup_dir).map_err(|e| Error::io(backup_dir, e))?;
    remove_stale_partials(backup_dir);

    // The name embeds the local date and time (not UTC), so the user can match
    // an archive to when they actually took it: a 22:07 backup says 22:07.
    // Names are still second-resolution, so a manual backup and the auto timer
    // firing in the same second would otherwise silently overwrite each other
    // (and the partial sweep above would eat the other run's scratch file).
    // Refuse instead of destroying an archive.
    let file_name = format!("{prefix}{}{SUFFIX}", local_timestamp());
    let archive = backup_dir.join(&file_name);
    if archive.exists() {
        return Err(Error::msg(format!(
            "a backup named {file_name} already exists — wait a second and try again"
        )));
    }
    let partial = archive.with_extension("zst.part");

    let mut cmd = Command::new("tar");
    cmd.arg("--zstd")
        .arg("-cf")
        .arg(&partial)
        .arg("-C")
        .arg(base);
    for dir in dirs {
        cmd.arg(dir);
    }
    run(cmd, "tar (create backup)").await?;

    std::fs::rename(&partial, &archive).map_err(|e| Error::io(&archive, e))?;
    let meta = std::fs::metadata(&archive).map_err(|e| Error::io(&archive, e))?;
    Ok(BackupEntry {
        path: archive,
        file_name,
        created: meta.modified().unwrap_or_else(|_| SystemTime::now()),
        size_bytes: meta.len(),
    })
}

/// The top-level directory names an archive contains, in listing order.
///
/// Used to check a backup against the current `level-name` before anything is
/// moved. Shelling out to `tar -t` keeps this consistent with the extraction
/// path, which uses the same `tar`.
async fn archive_top_level_dirs(archive: &Path) -> Result<Vec<String>> {
    let mut cmd = Command::new("tar");
    cmd.arg("--zstd").arg("-tf").arg(archive);
    let output = cmd.output().await.map_err(Error::IoBare)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::msg(format!(
            "could not read the backup archive ({}): {}",
            output.status,
            stderr.trim()
        )));
    }
    top_level_names(&String::from_utf8_lossy(&output.stdout))
}

/// The distinct top-level names in a `tar -t` listing, refusing any member
/// that would land outside the directory it is extracted into.
///
/// GNU tar strips a leading `/` and skips `..` members on its own, but a
/// stripped `/etc/x` still extracts — as `etc/x` under the server dir — and
/// would be invisible to a check that only looks at non-empty top-level
/// names. Archives can come back from MEGA, so they are not trusted.
fn top_level_names(listing: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for line in listing.lines().filter(|l| !l.is_empty()) {
        let rel = line.trim_start_matches("./");
        if rel.starts_with('/') || rel.split('/').any(|part| part == "..") {
            return Err(Error::msg(format!(
                "the backup archive holds `{line}`, which points outside the server \
                 folder — refusing to restore it"
            )));
        }
        let top = rel.split('/').next().unwrap_or("");
        if !top.is_empty() && !names.iter().any(|n| n == top) {
            names.push(top.to_string());
        }
    }
    Ok(names)
}

/// Whether a running server still holds one of the world's `session.lock`
/// files.
///
/// Every Minecraft server — vanilla, Fabric, Paper, and no matter how it was
/// launched — takes an exclusive `flock` on `<level>/session.lock` for its
/// whole run and only drops it on shutdown. Trying and failing to take that
/// lock ourselves is the one check that also catches a server this app did not
/// start: the no-systemd fallback where the JVM is a bare child process, or one
/// the user launched by hand. The systemd-scope check only sees servers we
/// started.
///
/// A missing lock file (or any error opening it) counts as "not locked": this
/// is a guard layered on top of the scope check, and a world that simply has no
/// `session.lock` yet must still be restorable.
#[cfg(unix)]
pub(crate) fn world_session_in_use(server_dir: &Path, level_name: &str) -> bool {
    use rustix::fs::{flock, FlockOperation};

    for name in world_dirs(server_dir, level_name) {
        let lock_path = server_dir.join(&name).join("session.lock");
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            continue;
        };
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            // We took the lock, so nobody else holds it — release it again.
            Ok(()) => {
                let _ = flock(&file, FlockOperation::Unlock);
            }
            // Held by a live server.
            Err(rustix::io::Errno::WOULDBLOCK) => return true,
            // Anything else (permissions, unsupported FS): don't block on a
            // signal we can't read.
            Err(_) => continue,
        }
    }
    false
}

#[cfg(not(unix))]
pub(crate) fn world_session_in_use(_server_dir: &Path, _level_name: &str) -> bool {
    false
}

/// Restore a backup over the current world. **The server must be stopped.**
///
/// The current world directories are moved aside to `<name>.pre-restore`
/// (replacing any previous such copy) before extraction, so a bad restore is
/// recoverable.
///
/// Refuses outright when the archive's world directory does not match the
/// current `level-name`. Extracting a `myworld/` archive while `level-name` is
/// `world` would move the live world aside, unpack a directory the server never
/// looks at, and let it generate a fresh empty world — a silent loss that looks
/// like a successful restore.
pub async fn restore(paths: &Paths, backup: &BackupEntry, level_name: &str) -> Result<()> {
    // Hard stop: never extract over a world a server still has open. Doing so
    // leaves the JVM writing region/entity/playerdata files to inodes that no
    // longer match what is on disk, and the mismatch survives a restart — it
    // shows up in-game as missing item models, broken villager trades and
    // desynced durability, not as an obvious crash. The systemd-scope check in
    // the caller misses a bare-JVM fallback or a hand-started server; this one
    // does not.
    if world_session_in_use(&paths.server, level_name) {
        return Err(Error::msg(
            "the world is still in use by a running Minecraft server — stop the \
             server and wait for it to fully exit before restoring a backup",
        ));
    }

    if backup.kind() != BackupKind::World {
        return Err(Error::msg(format!(
            "{} is not a world backup — use Restore on a world archive",
            backup.file_name
        )));
    }
    refuse_if_unsafe(backup)?;

    let contents = archive_top_level_dirs(&backup.path).await?;
    if !contents.iter().any(|name| name == level_name) {
        return Err(Error::msg(format!(
            "{} holds `{}`, but the current level-name is `{level_name}` — \
             set level-name to `{}` in Properties (or rename the world) before restoring",
            backup.file_name,
            contents.join("`, `"),
            contents.first().map_or("?", String::as_str),
        )));
    }
    // Anything beyond the world directories would be extracted straight into
    // the server dir without being stashed first: a `mods/x.jar`, a
    // `fabric-server-launch.jar` or a `server.properties` riding along in a
    // world archive would replace the real one and run on the next start.
    let allowed = world_dir_names(level_name);
    if let Some(extra) = contents.iter().find(|name| !allowed.contains(name)) {
        return Err(Error::msg(format!(
            "{} holds `{extra}` besides the world — a world backup made by this \
             app never does, so it is not restored",
            backup.file_name
        )));
    }

    let mut cmd = Command::new("tar");
    cmd.arg("--zstd")
        .arg("-xf")
        .arg(&backup.path)
        .arg("-C")
        .arg(&paths.server);

    // `run` is lazy — the child is not spawned until `restore_with` awaits it,
    // which is after the live world has been stashed.
    restore_with(&paths.server, level_name, run(cmd, "tar (restore backup)")).await
}

/// The checks both restore paths share: no `create` mid-run in the same
/// folder, and the archive is actually there.
fn refuse_if_unsafe(backup: &BackupEntry) -> Result<()> {
    // A concurrent `create` is writing a `*.tar.zst.part` scratch file for its
    // entire run; extracting while it archives would produce a silently partial
    // archive. The parts are swept at the start of every `create`, so a stray
    // one here means "crashed run" — delete it by hand.
    if let Some(dir) = backup.path.parent() {
        let running = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().ends_with(".tar.zst.part"))
            })
            .unwrap_or(false);
        if running {
            return Err(Error::msg(
                "a backup appears to be in progress (found a *.tar.zst.part file) — \
                 wait for it to finish before restoring",
            ));
        }
    }
    if !backup.path.is_file() {
        return Err(Error::msg(format!(
            "backup {} is missing",
            backup.file_name
        )));
    }
    Ok(())
}

/// Restore a mods archive over `mods/`. **The server must be stopped** — the
/// JVM has the jars open, and a swap under it is not picked up until restart
/// anyway.
///
/// The live `mods/` is moved to `mods.pre-restore` first (replacing any
/// previous stash) and put back if extraction fails. Refuses a world archive.
pub async fn restore_mods(paths: &Paths, backup: &BackupEntry) -> Result<()> {
    if backup.kind() != BackupKind::Mods {
        return Err(Error::msg(format!(
            "{} is not a mods backup — use Restore on a mods archive",
            backup.file_name
        )));
    }
    if world_session_in_use(&paths.server, &level_name(paths)) {
        return Err(Error::msg(
            "the server is still running — stop it and wait for it to fully exit \
             before restoring mods",
        ));
    }
    refuse_if_unsafe(backup)?;

    let contents = archive_top_level_dirs(&backup.path).await?;
    if contents != ["mods"] {
        return Err(Error::msg(format!(
            "{} holds `{}`, not a mods folder",
            backup.file_name,
            contents.join("`, `")
        )));
    }

    let mut cmd = Command::new("tar");
    cmd.arg("--zstd")
        .arg("-xf")
        .arg(&backup.path)
        .arg("-C")
        .arg(&paths.server);
    restore_dirs_with(
        &paths.server,
        &["mods".to_string()],
        "mods",
        run(cmd, "tar (restore mods)"),
    )
    .await
}

/// World-restore wrapper over [`restore_dirs_with`].
async fn restore_with<F>(server_dir: &Path, level_name: &str, extract: F) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    restore_dirs_with(server_dir, &world_dir_names(level_name), "world", extract).await
}

/// Move the live `names` aside, run `extract`, and — if it fails — put them
/// back before reporting the error. `what` is the noun for the message
/// ("world", "mods").
///
/// The rollback is the whole point. Without it a failed extraction leaves the
/// server directory with no world (or no mods) at all — the old one parked in a
/// `.pre-restore` stash the user has never heard of — and the next start
/// generates a fresh empty world over the top, which reads as "the restore
/// destroyed my save" rather than "the restore failed".
///
/// `extract` is a parameter rather than inlined so the failure path is
/// reachable from a test: forcing a real `tar -x` to fail after the stash step
/// is not something a test can arrange, because stashing clears exactly the
/// paths tar is about to write.
async fn restore_dirs_with<F>(
    server_dir: &Path,
    names: &[String],
    what: &str,
    extract: F,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    let stashed = stash_dirs(server_dir, names)?;
    match extract.await {
        Ok(()) => Ok(()),
        Err(e) => Err(match unstash_worlds(&stashed) {
            stuck if stuck.is_empty() => Error::msg(format!(
                "{e}\n\nThe previous {what} was put back unchanged."
            )),
            stuck => Error::msg(format!(
                "{e}\n\nThe previous {what} could NOT be put back automatically — \
                 it is still safe at: {}. Rename it back by hand before starting \
                 the server.",
                stuck.join(", ")
            )),
        }),
    }
}

/// One directory moved aside before extraction: `(live path, stash path)`.
type Stash = (PathBuf, PathBuf);

/// Move every existing directory in `names` aside to `<name>.pre-restore`,
/// replacing any previous stash.
///
/// All-or-nothing: if one rename fails part-way through, the ones already moved
/// are put back before the error is returned, so a failure here never leaves the
/// server dir half-stripped.
fn stash_dirs(server_dir: &Path, names: &[String]) -> Result<Vec<Stash>> {
    let mut stashed: Vec<Stash> = Vec::new();
    for name in names {
        let live = server_dir.join(name);
        if !live.is_dir() {
            continue;
        }
        let stash = server_dir.join(format!("{name}.pre-restore"));
        let step = std::fs::remove_dir_all(&stash)
            .or_else(|e| if stash.exists() { Err(e) } else { Ok(()) })
            .and_then(|()| std::fs::rename(&live, &stash));
        match step {
            Ok(()) => stashed.push((live, stash)),
            Err(e) => {
                unstash_worlds(&stashed);
                return Err(Error::io(&live, e));
            }
        }
    }
    Ok(stashed)
}

/// Undo [`stash_dirs`]. Returns the stash paths it could *not* move back,
/// so the caller can name them: those still hold the user's only copy.
fn unstash_worlds(stashed: &[Stash]) -> Vec<String> {
    let mut stuck = Vec::new();
    for (live, stash) in stashed {
        // A failed `tar -x` may still have written part of the world before it
        // gave up. That debris has to go, or the rename below cannot land.
        if live.exists() {
            let _ = std::fs::remove_dir_all(live);
        }
        if std::fs::rename(stash, live).is_err() {
            stuck.push(stash.display().to_string());
        }
    }
    stuck
}

/// Permanently delete one backup archive.
pub fn delete(entry: &BackupEntry) -> Result<()> {
    match std::fs::remove_file(&entry.path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(&entry.path, e)),
    }
}

/// Delete the oldest automatic backups in `dir`, keeping the `keep` most recent
/// of each kind (world, mods).
///
/// `keep == 0` keeps everything. Manual backups are never touched. Returns how
/// many files were removed.
pub fn prune_auto(dir: &Path, keep: usize) -> Result<usize> {
    if keep == 0 {
        return Ok(0);
    }
    // Newest by the timestamp in the name, not by mtime: an archive fetched
    // back from MEGA carries the download time as its mtime (MEGA keeps none),
    // so by mtime an old archive would count as the newest and push out a
    // genuinely recent one. Every automatic archive has a parseable name.
    let mut entries: Vec<BackupEntry> = list(dir)?
        .into_iter()
        .filter(BackupEntry::is_automatic)
        .collect();
    entries.sort_by_cached_key(|e| {
        std::cmp::Reverse(parse_archive_name(&e.file_name).map(|(_, _, ts)| ts.to_string()))
    });
    let mut removed = 0;
    for kind in [BackupKind::World, BackupKind::Mods] {
        for stale in entries.iter().filter(|e| e.kind() == kind).skip(keep) {
            delete(stale)?;
            removed += 1;
        }
    }
    Ok(removed)
}

async fn run(mut cmd: Command, what: &str) -> Result<()> {
    let output = cmd.output().await.map_err(Error::IoBare)?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(Error::msg(format!(
        "{what} failed ({}): {}",
        output.status,
        stderr.trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rollback that makes a failed restore survivable.
    ///
    /// `restore` moves the live world aside *before* it extracts. If `tar`
    /// then fails, the old behaviour returned the error with the world still
    /// stashed — leaving the server directory with no world at all, so the
    /// next start generated a fresh empty one and the user's save looked
    /// destroyed. `unstash_worlds` puts it back, including clearing whatever
    /// partial extraction `tar` managed before it gave up.
    #[test]
    fn a_failed_extraction_puts_the_world_back() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-roll-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        let region = paths.server.join("world").join("region");
        std::fs::create_dir_all(&region).unwrap();
        std::fs::write(region.join("r.0.0.mca"), b"the only copy").unwrap();
        std::fs::create_dir_all(paths.server.join("world_nether")).unwrap();

        let stashed = stash_dirs(&paths.server, &world_dir_names("world")).unwrap();
        assert_eq!(stashed.len(), 2, "world and world_nether are both stashed");
        assert!(!paths.server.join("world").exists());
        assert!(paths.server.join("world.pre-restore").is_dir());

        // Simulate a `tar -x` that died half-way and left debris behind.
        std::fs::create_dir_all(paths.server.join("world").join("region")).unwrap();
        std::fs::write(
            paths.server.join("world").join("region").join("r.0.0.mca"),
            b"truncated garbage",
        )
        .unwrap();

        let stuck = unstash_worlds(&stashed);
        assert!(stuck.is_empty(), "nothing should be stuck: {stuck:?}");
        assert_eq!(
            std::fs::read(region.join("r.0.0.mca")).unwrap(),
            b"the only copy",
            "the pre-restore copy must be back in place, debris gone"
        );
        assert!(paths.server.join("world_nether").is_dir());
        assert!(!paths.server.join("world.pre-restore").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    /// Regression for the failed-restore data loss, driven through the same
    /// stash/rollback path `restore` uses.
    ///
    /// Before the rollback existed, a `tar -x` that exited non-zero propagated
    /// straight out with the live world still parked at `world.pre-restore`:
    /// the server directory had no world left, and the next start generated an
    /// empty one over the top.
    #[tokio::test]
    async fn a_failing_extraction_puts_the_world_back_through_restore() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-e2e-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        let region = paths.server.join("world").join("region");
        std::fs::create_dir_all(&region).unwrap();
        std::fs::write(region.join("r.0.0.mca"), b"live chunks").unwrap();
        std::fs::create_dir_all(paths.server.join("world_the_end")).unwrap();

        let err = restore_with(&paths.server, "world", async {
            // Stand in for a `tar` that died half-way: the debris it wrote has
            // to be cleared by the rollback too.
            std::fs::create_dir_all(paths.server.join("world").join("region")).unwrap();
            std::fs::write(
                paths.server.join("world").join("region").join("r.0.0.mca"),
                b"half-written garbage",
            )
            .unwrap();
            Err(Error::msg("tar (restore backup) failed (exit status: 2)"))
        })
        .await
        .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("tar (restore backup) failed"), "got: {msg}");
        assert!(msg.contains("put back unchanged"), "got: {msg}");

        assert!(paths.server.join("world").is_dir());
        assert_eq!(
            std::fs::read(region.join("r.0.0.mca")).unwrap(),
            b"live chunks",
            "the live world must be back, byte for byte, debris removed"
        );
        assert!(paths.server.join("world_the_end").is_dir());
        assert!(!paths.server.join("world.pre-restore").exists());
        assert!(!paths.server.join("world_the_end.pre-restore").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    /// A restore that fails before extraction (here: an archive whose top-level
    /// directory does not match `level-name`) must not move anything aside.
    /// Guards the ordering in `restore` — the stash step has to stay *after*
    /// every pre-flight check.
    #[tokio::test]
    async fn a_refused_restore_leaves_the_world_untouched() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-untouched-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::create_dir_all(paths.server.join("oldworld")).unwrap();
        std::fs::write(paths.server.join("oldworld").join("level.dat"), b"old").unwrap();
        let bdir = paths.backups.clone();
        let entry = create(&paths, &bdir, "oldworld", false).await.unwrap();

        let live = paths.server.join("world");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("level.dat"), b"live").unwrap();

        assert!(restore(&paths, &entry, "world").await.is_err());
        assert_eq!(std::fs::read(live.join("level.dat")).unwrap(), b"live");
        assert!(!paths.server.join("world.pre-restore").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn world_dirs_only_lists_existing() {
        let root = std::env::temp_dir().join(format!("mcsm-bk-{}", std::process::id()));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::create_dir_all(paths.server.join("world")).unwrap();
        std::fs::create_dir_all(paths.server.join("world_the_end")).unwrap();

        let dirs = world_dirs(&paths.server, "world");
        assert!(dirs.contains(&"world".to_string()));
        assert!(dirs.contains(&"world_the_end".to_string()));
        assert!(!dirs.contains(&"world_nether".to_string()));

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn create_then_list_then_restore_roundtrip() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-rt-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        let region = paths.server.join("world").join("region");
        std::fs::create_dir_all(&region).unwrap();
        std::fs::write(region.join("r.0.0.mca"), b"chunkdata").unwrap();

        let bdir = paths.backups.clone();
        let entry = create(&paths, &bdir, "world", false).await.unwrap();
        assert!(entry.path.is_file());
        assert!(!entry.is_automatic());
        assert_eq!(list(&bdir).unwrap().len(), 1);

        std::fs::write(region.join("r.0.0.mca"), b"CORRUPTED").unwrap();
        restore(&paths, &entry, "world").await.unwrap();
        let restored = std::fs::read(region.join("r.0.0.mca")).unwrap();
        assert_eq!(restored, b"chunkdata");
        assert!(paths.server.join("world.pre-restore").is_dir());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn restore_refuses_an_archive_for_a_different_level_name() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-name-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();

        // A backup taken while level-name was `oldworld`.
        let region = paths.server.join("oldworld").join("region");
        std::fs::create_dir_all(&region).unwrap();
        std::fs::write(region.join("r.0.0.mca"), b"old chunks").unwrap();
        let bdir = paths.backups.clone();
        let entry = create(&paths, &bdir, "oldworld", false).await.unwrap();

        // ...and a live world under the current level-name `world`.
        let live = paths.server.join("world").join("region");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("r.0.0.mca"), b"live chunks").unwrap();

        let err = restore(&paths, &entry, "world").await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("oldworld"), "got: {msg}");
        assert!(msg.contains("world"), "got: {msg}");

        // The live world was not touched and nothing was stashed aside.
        assert_eq!(
            std::fs::read(live.join("r.0.0.mca")).unwrap(),
            b"live chunks"
        );
        assert!(!paths.server.join("world.pre-restore").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn create_refuses_to_overwrite_an_existing_archive() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-clash-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::create_dir_all(paths.server.join("world")).unwrap();
        std::fs::write(paths.server.join("world").join("level.dat"), b"x").unwrap();

        let bdir = paths.backups.clone();
        let first = create(&paths, &bdir, "world", false).await.unwrap();
        // Same second, same prefix => same name. Must not clobber the first.
        std::fs::write(&first.path, b"pretend this is the real archive").unwrap();
        if let Err(e) = create(&paths, &bdir, "world", false).await {
            assert!(e.to_string().contains("already exists"), "got: {e}");
            assert_eq!(
                std::fs::read(&first.path).unwrap(),
                b"pretend this is the real archive"
            );
        }
        // If the clock ticked over into the next second the name differs and the
        // second create legitimately succeeds; either way the first is intact.
        assert!(first.path.is_file());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn create_sweeps_orphan_partials() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-part-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::create_dir_all(paths.server.join("world").join("region")).unwrap();
        std::fs::write(
            paths.server.join("world").join("region").join("r.0.0.mca"),
            b"x",
        )
        .unwrap();

        let bdir = paths.backups.clone();
        std::fs::write(bdir.join("world-2020-01-01_00-00-00.tar.zst.part"), b"junk").unwrap();
        std::fs::write(
            bdir.join("auto-world-2020-01-01_00-00-00.tar.zst.part"),
            b"junk",
        )
        .unwrap();

        create(&paths, &bdir, "world", false).await.unwrap();

        let leftover: Vec<_> = std::fs::read_dir(&bdir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".part"))
            .collect();
        assert!(
            leftover.is_empty(),
            "orphan partials not swept: {leftover:?}"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn restore_refuses_while_a_backup_is_in_progress() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-part-guard-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::create_dir_all(paths.server.join("world")).unwrap();

        // Simulate a concurrently running `create` via its scratch file.
        let bdir = paths.backups.clone();
        std::fs::write(bdir.join("world-2026-01-01_00-00-00.tar.zst.part"), b"wip").unwrap();

        let entry = BackupEntry {
            path: bdir.join("world-2025-12-31_00-00-00.tar.zst"),
            file_name: "world-2025-12-31_00-00-00.tar.zst".into(),
            created: SystemTime::UNIX_EPOCH,
            size_bytes: 0,
        };
        let err = restore(&paths, &entry, "world").await.unwrap_err();
        assert!(err.to_string().contains("in progress"), "got: {err}");

        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_refuses_while_a_server_holds_session_lock() {
        use rustix::fs::{flock, FlockOperation};

        let root = std::env::temp_dir().join(format!(
            "mcsm-bk-session-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();

        // A live world with a backup to restore from.
        let region = paths.server.join("world").join("region");
        std::fs::create_dir_all(&region).unwrap();
        std::fs::write(region.join("r.0.0.mca"), b"live chunks").unwrap();
        let bdir = paths.backups.clone();
        let entry = create(&paths, &bdir, "world", false).await.unwrap();

        // Simulate a running server: hold an exclusive lock on session.lock.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(paths.server.join("world").join("session.lock"))
            .unwrap();
        flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();

        let err = restore(&paths, &entry, "world").await.unwrap_err();
        assert!(err.to_string().contains("still in use"), "got: {err}");
        // The live world was left untouched.
        assert_eq!(
            std::fs::read(region.join("r.0.0.mca")).unwrap(),
            b"live chunks"
        );
        assert!(!paths.server.join("world.pre-restore").exists());

        // Server exits -> lock released -> restore now goes through.
        flock(&lock, FlockOperation::Unlock).unwrap();
        drop(lock);
        restore(&paths, &entry, "world").await.unwrap();
        assert!(paths.server.join("world.pre-restore").is_dir());

        std::fs::remove_dir_all(&root).ok();
    }

    fn touch_backup(dir: &std::path::Path, name: &str, mtime_offset_secs: u64) {
        let path = dir.join(name);
        let file = std::fs::File::create(&path).unwrap();
        let when = SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(1_700_000_000 + mtime_offset_secs);
        file.set_modified(when).unwrap();
    }

    #[test]
    fn delete_removes_the_file_and_tolerates_a_missing_one() {
        let root = std::env::temp_dir().join(format!("mcsm-bk-del-{}", std::process::id()));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        touch_backup(&paths.backups, "world-2026-01-01_00-00-00.tar.zst", 0);

        let entry = list(&paths.backups).unwrap().pop().unwrap();
        delete(&entry).unwrap();
        assert!(list(&paths.backups).unwrap().is_empty());
        delete(&entry).unwrap(); // second time is a no-op

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn prune_auto_keeps_newest_and_spares_manual_backups() {
        let root = std::env::temp_dir().join(format!("mcsm-bk-prune-{}", std::process::id()));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();

        for i in 0..5 {
            touch_backup(
                &paths.backups,
                &format!("auto-world-2026-01-0{}_00-00-00.tar.zst", i + 1),
                i * 100,
            );
        }
        touch_backup(&paths.backups, "world-2026-01-01_12-00-00.tar.zst", 50);

        let removed = prune_auto(&paths.backups, 2).unwrap();
        assert_eq!(removed, 3);

        let remaining: Vec<String> = list(&paths.backups)
            .unwrap()
            .into_iter()
            .map(|e| e.file_name)
            .collect();
        assert_eq!(
            remaining
                .iter()
                .filter(|n| n.starts_with("auto-world-"))
                .count(),
            2
        );
        assert!(remaining
            .iter()
            .any(|n| n == "world-2026-01-01_12-00-00.tar.zst"));
        // keep == 0 is a no-op
        assert_eq!(prune_auto(&paths.backups, 0).unwrap(), 0);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn archive_names_parse_into_kind_and_timestamp() {
        assert_eq!(
            parse_archive_name("world-2026-09-21_18-30-00.tar.zst"),
            Some((false, BackupKind::World, "2026-09-21_18-30-00"))
        );
        assert_eq!(
            parse_archive_name("auto-world-2026-09-21_18-30-00.tar.zst"),
            Some((true, BackupKind::World, "2026-09-21_18-30-00"))
        );
        assert_eq!(
            parse_archive_name("mods-2026-09-21_18-30-00.tar.zst"),
            Some((false, BackupKind::Mods, "2026-09-21_18-30-00"))
        );
        assert_eq!(
            parse_archive_name("auto-mods-2026-09-21_18-30-00.tar.zst"),
            Some((true, BackupKind::Mods, "2026-09-21_18-30-00"))
        );
        // Not ours: wrong prefix, wrong suffix, junk timestamp.
        assert_eq!(
            parse_archive_name("backup-2026-09-21_18-30-00.tar.zst"),
            None
        );
        assert_eq!(parse_archive_name("world-2026-09-21_18-30-00.zip"), None);
        assert_eq!(parse_archive_name("world-yesterday.tar.zst"), None);
        assert_eq!(
            parse_archive_name("world-2026-09-21_18-30-00.tar.zst.part"),
            None
        );
    }

    #[test]
    fn prune_auto_keeps_newest_per_kind() {
        let root = std::env::temp_dir().join(format!("mcsm-bk-prune-kind-{}", std::process::id()));
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();

        for i in 0..4 {
            touch_backup(
                &paths.backups,
                &format!("auto-world-2026-01-0{}_00-00-00.tar.zst", i + 1),
                i * 100,
            );
            touch_backup(
                &paths.backups,
                &format!("auto-mods-2026-01-0{}_00-00-00.tar.zst", i + 1),
                i * 100 + 50,
            );
        }

        let removed = prune_auto(&paths.backups, 3).unwrap();
        assert_eq!(removed, 2, "one world and one mods archive go");

        let remaining: Vec<String> = list(&paths.backups)
            .unwrap()
            .into_iter()
            .map(|e| e.file_name)
            .collect();
        assert_eq!(
            remaining
                .iter()
                .filter(|n| n.starts_with("auto-world-"))
                .count(),
            3
        );
        assert_eq!(
            remaining
                .iter()
                .filter(|n| n.starts_with("auto-mods-"))
                .count(),
            3
        );
        assert!(!remaining
            .iter()
            .any(|n| n == "auto-world-2026-01-01_00-00-00.tar.zst"));
        assert!(!remaining
            .iter()
            .any(|n| n == "auto-mods-2026-01-01_00-00-00.tar.zst"));

        std::fs::remove_dir_all(&root).ok();
    }

    /// An old archive downloaded back from MEGA has a brand-new mtime. Ranking
    /// by mtime would keep it and delete the genuinely newest one.
    #[test]
    fn prune_auto_ranks_by_the_name_not_the_mtime() {
        let root = temp_root("prune-mtime");
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        touch_backup(
            &paths.backups,
            "auto-world-2026-01-03_00-00-00.tar.zst",
            300,
        );
        touch_backup(
            &paths.backups,
            "auto-world-2026-01-02_00-00-00.tar.zst",
            200,
        );
        // Oldest by name, newest on disk: just re-downloaded.
        touch_backup(
            &paths.backups,
            "auto-world-2026-01-01_00-00-00.tar.zst",
            9_000,
        );

        assert_eq!(prune_auto(&paths.backups, 2).unwrap(), 1);
        let remaining: Vec<String> = list(&paths.backups)
            .unwrap()
            .into_iter()
            .map(|e| e.file_name)
            .collect();
        assert!(
            !remaining.contains(&"auto-world-2026-01-01_00-00-00.tar.zst".to_string()),
            "{remaining:?}"
        );
        assert!(remaining.contains(&"auto-world-2026-01-03_00-00-00.tar.zst".to_string()));

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn top_level_names_refuse_members_outside_the_server_dir() {
        assert_eq!(
            top_level_names("world/\nworld/level.dat\n./world_nether/x\n").unwrap(),
            ["world", "world_nether"]
        );
        for hostile in ["/etc/passwd", "world/../../.bashrc", "../x", ".//etc/x"] {
            assert!(
                top_level_names(&format!("world/\n{hostile}\n")).is_err(),
                "`{hostile}` should be refused"
            );
        }
    }

    /// A world archive smuggling a `mods/` jar would have it extracted over
    /// the live mods (never stashed) and run on the next start.
    #[tokio::test]
    async fn restore_refuses_a_world_archive_with_extra_entries() {
        let root = temp_root("extra");
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::create_dir_all(paths.server.join("world")).unwrap();
        std::fs::write(paths.server.join("world").join("level.dat"), b"old").unwrap();
        std::fs::write(paths.mods.join("evil.jar"), b"payload").unwrap();
        let entry = create_archive(
            &paths.server,
            &["world".to_string(), "mods".to_string()],
            &paths.backups,
            MANUAL_PREFIX,
        )
        .await
        .unwrap();
        std::fs::remove_file(paths.mods.join("evil.jar")).unwrap();
        std::fs::write(paths.server.join("world").join("level.dat"), b"live").unwrap();

        let msg = restore(&paths, &entry, "world")
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("`mods`"), "got: {msg}");
        assert!(!paths.mods.join("evil.jar").exists());
        assert_eq!(
            std::fs::read(paths.server.join("world").join("level.dat")).unwrap(),
            b"live"
        );
        assert!(!paths.server.join("world.pre-restore").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mcsm-bk-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn mods_fingerprint_changes_with_contents_and_is_stable() {
        let root = temp_root("fp");
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::write(paths.mods.join("a.jar"), b"aaaa").unwrap();
        std::fs::write(paths.mods.join("b.jar.disabled"), b"bb").unwrap();

        let first = mods_fingerprint(&paths.mods).unwrap();
        assert_eq!(first, mods_fingerprint(&paths.mods).unwrap(), "stable");
        assert_eq!(first.len(), 64, "hex sha-256");

        std::fs::rename(paths.mods.join("b.jar.disabled"), paths.mods.join("b.jar")).unwrap();
        let renamed = mods_fingerprint(&paths.mods).unwrap();
        assert_ne!(first, renamed, "enable/disable is a change");

        std::fs::remove_file(paths.mods.join("a.jar")).unwrap();
        assert_ne!(renamed, mods_fingerprint(&paths.mods).unwrap());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn create_mods_archives_the_mods_dir_and_is_skipped_when_unchanged() {
        let root = temp_root("mods");
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::write(paths.mods.join("fabric-api.jar"), b"jar").unwrap();
        std::fs::write(paths.mods.join("old.jar.disabled"), b"old").unwrap();
        let bdir = paths.backups.clone();
        let fp = paths.cloud.join("mods.fingerprint");

        let first = create_mods_if_changed(&paths, &bdir, &fp, false)
            .await
            .unwrap()
            .expect("first run always archives");
        assert_eq!(first.kind(), BackupKind::Mods);
        assert!(!first.is_automatic());
        assert!(first.file_name.starts_with("mods-"));
        assert!(fp.is_file(), "fingerprint recorded");

        // Nothing changed → no new archive.
        assert!(create_mods_if_changed(&paths, &bdir, &fp, true)
            .await
            .unwrap()
            .is_none());
        assert_eq!(list(&bdir).unwrap().len(), 1);

        // A change → a new (automatic) archive.
        std::fs::write(paths.mods.join("sodium.jar"), b"new").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await; // distinct second
        let second = create_mods_if_changed(&paths, &bdir, &fp, true)
            .await
            .unwrap()
            .expect("changed mods are archived");
        assert!(second.is_automatic());
        assert_eq!(list(&bdir).unwrap().len(), 2);

        // The archive holds exactly `mods/…`.
        let tops = archive_top_level_dirs(&second.path).await.unwrap();
        assert_eq!(tops, vec!["mods".to_string()]);

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn create_mods_if_changed_re_archives_when_no_local_archive_exists() {
        // The fingerprint says "unchanged" but the user deleted the archive —
        // there is nothing to fall back on, so make one.
        let root = temp_root("mods-gone");
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::write(paths.mods.join("x.jar"), b"x").unwrap();
        let bdir = paths.backups.clone();
        let fp = paths.cloud.join("mods.fingerprint");

        let first = create_mods_if_changed(&paths, &bdir, &fp, false)
            .await
            .unwrap()
            .unwrap();
        delete(&first).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert!(create_mods_if_changed(&paths, &bdir, &fp, false)
            .await
            .unwrap()
            .is_some());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn create_mods_if_changed_skips_an_empty_mods_dir() {
        let root = temp_root("mods-empty");
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        let fp = paths.cloud.join("mods.fingerprint");
        assert!(create_mods_if_changed(&paths, &paths.backups, &fp, false)
            .await
            .unwrap()
            .is_none());
        assert!(list(&paths.backups).unwrap().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn restore_mods_roundtrip_and_kind_checks() {
        let root = temp_root("mods-restore");
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::write(paths.mods.join("keep.jar"), b"v1").unwrap();
        let bdir = paths.backups.clone();

        let mods_archive = create_mods(&paths, &bdir, false).await.unwrap();

        // Mutate mods/ then restore.
        std::fs::write(paths.mods.join("keep.jar"), b"v2").unwrap();
        std::fs::write(paths.mods.join("extra.jar"), b"junk").unwrap();
        restore_mods(&paths, &mods_archive).await.unwrap();
        assert_eq!(std::fs::read(paths.mods.join("keep.jar")).unwrap(), b"v1");
        assert!(
            !paths.mods.join("extra.jar").exists(),
            "restore replaces, not merges"
        );
        assert!(paths
            .server
            .join("mods.pre-restore")
            .join("extra.jar")
            .is_file());

        // Wrong kind in either direction is refused before anything moves.
        std::fs::create_dir_all(paths.server.join("world")).unwrap();
        std::fs::write(paths.server.join("world").join("level.dat"), b"w").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let world_archive = create(&paths, &bdir, "world", false).await.unwrap();
        let err = restore_mods(&paths, &world_archive)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a mods backup"), "{err}");
        let err = restore(&paths, &mods_archive, "world")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a world backup"), "{err}");
        assert_eq!(std::fs::read(paths.mods.join("keep.jar")).unwrap(), b"v1");

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_failing_mods_extraction_puts_the_mods_back() {
        let root = temp_root("mods-roll");
        let paths = Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        std::fs::write(paths.mods.join("only.jar"), b"the only copy").unwrap();

        let failing =
            async { Err::<(), Error>(Error::msg("tar (restore backup) failed (exit status: 2)")) };
        let err = restore_dirs_with(&paths.server, &["mods".to_string()], "mods", failing)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("put back unchanged"), "{err}");
        assert_eq!(
            std::fs::read(paths.mods.join("only.jar")).unwrap(),
            b"the only copy"
        );
        assert!(!paths.server.join("mods.pre-restore").exists());

        std::fs::remove_dir_all(&root).ok();
    }
}
