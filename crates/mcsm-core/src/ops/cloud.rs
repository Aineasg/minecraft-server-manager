//! Cloud backups: archives pushed to (and pulled from) the user's MEGA account
//! through `rclone`.
//!
//! rclone is driven the way `backup.rs` drives `tar`: as a child process, one
//! command per operation, never concurrently. Everything it may write lives
//! under `<data>/cloud/` — a private config holding only the MEGA *session*
//! (the password is used for one login and discarded), a cache dir and a temp
//! dir — and every `RCLONE_*` variable is stripped from its environment, so
//! the user's own rclone setup is never read.
//!
//! The isolation is structural: [`Command::args`] is the only place argv is
//! assembled, and it can only name (a) one archive file that sits directly in
//! the backup folder and carries one of the app's own names, and (b) paths
//! under `mega:Minecraft Server Manager`. There is no `sync`, no directory
//! copy, no user-supplied path. The one command that names the account root
//! (`about mega:`) exists because MEGA reports quota per account, not per
//! folder; it reads three numbers and lists nothing. MEGA itself has no
//! folder-scoped credentials, so this — plus the revocable session — is the
//! boundary.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::ops::backup::{parse_archive_name, BackupEntry, BackupKind};
use crate::paths::Paths;

/// The rclone remote name inside our private config.
pub const REMOTE: &str = "mega";
/// The one folder on MEGA the app ever reads or writes.
pub const REMOTE_DIR: &str = "Minecraft Server Manager";
/// Newest archives kept on MEGA, per kind, manual and automatic alike.
pub const CLOUD_KEEP: usize = 3;
/// rclone 1.72 is the first release that stores the MEGA session in its config
/// after the first login; older versions log in on every command, which needs
/// a fresh 2FA code each time and gets accounts temporarily blocked.
pub const MIN_RCLONE: (u64, u64) = (1, 72);

#[derive(Debug, Clone, thiserror::Error)]
pub enum CloudError {
    #[error("rclone is not installed — install the `rclone` package (1.72 or newer)")]
    RcloneMissing,
    #[error("rclone {0} is too old — cloud backups need 1.72 or newer")]
    RcloneTooOld(String),
    #[error("not signed in to MEGA — sign in on the Cloud page")]
    NotSignedIn,
    #[error("MEGA sign-in failed: {0}")]
    LoginFailed(String),
    #[error(
        "MEGA asked for a two-factor code — enter the current code from your authenticator app"
    )]
    TwoFactorRequired,
    #[error("MEGA storage is full — delete something on MEGA or upgrade the account")]
    QuotaExceeded,
    #[error("{0}")]
    Other(String),
}

/// Everything rclone is allowed to write, all under `<data>/cloud/`.
#[derive(Debug, Clone)]
pub struct CloudPaths {
    pub dir: PathBuf,
    /// The private rclone config: `[mega]` with the session token. `0600`.
    pub config: PathBuf,
    pub cache_dir: PathBuf,
    pub temp_dir: PathBuf,
    /// Last archived `mods/` fingerprint (see `backup::mods_fingerprint`).
    pub fingerprint: PathBuf,
    /// The rclone binary. `"rclone"` (found on `PATH`) outside tests.
    pub rclone: PathBuf,
    /// The instance subfolder under the MEGA folder; `None` for the original
    /// instance. Only ever a [`valid_id`](crate::instance::valid_id).
    pub remote_sub: Option<String>,
}

impl CloudPaths {
    #[must_use]
    pub fn new(paths: &Paths) -> Self {
        let dir = paths.cloud.clone();
        let remote_sub = paths
            .instance
            .clone()
            .filter(|ns| crate::instance::valid_id(ns));
        Self {
            config: dir.join("rclone.conf"),
            cache_dir: dir.join("cache"),
            temp_dir: dir.join("tmp"),
            fingerprint: match &remote_sub {
                Some(ns) => dir.join(format!("mods-{ns}.fingerprint")),
                None => dir.join("mods.fingerprint"),
            },
            rclone: PathBuf::from("rclone"),
            remote_sub,
            dir,
        }
    }
}

/// One rclone invocation. `args` is the single place argv is built, so the
/// isolation invariants are checkable in one table test.
#[derive(Debug, Clone)]
pub enum Command {
    Version,
    /// `rclone obscure -` — password on stdin, obscured form on stdout.
    Obscure,
    /// Create the remote folder; doubles as the login probe.
    Mkdir,
    About,
    List,
    Upload {
        local: PathBuf,
    },
    Download {
        name: String,
        local: PathBuf,
    },
    Delete {
        name: String,
    },
}

fn remote_root(cp: &CloudPaths) -> String {
    match cp
        .remote_sub
        .as_deref()
        .filter(|ns| crate::instance::valid_id(ns))
    {
        Some(ns) => format!("{REMOTE}:{REMOTE_DIR}/{ns}"),
        None => format!("{REMOTE}:{REMOTE_DIR}"),
    }
}

fn remote_path(cp: &CloudPaths, name: &str) -> String {
    format!("{}/{name}", remote_root(cp))
}

impl Command {
    /// The full argv after the binary.
    #[must_use]
    pub fn args(&self, cp: &CloudPaths) -> Vec<OsString> {
        let mut a: Vec<OsString> = match self {
            Self::Version => return vec!["version".into()],
            Self::Obscure => return vec!["obscure".into(), "-".into()],
            _ => Vec::new(),
        };
        for (flag, path) in [
            ("--config", &cp.config),
            ("--cache-dir", &cp.cache_dir),
            ("--temp-dir", &cp.temp_dir),
        ] {
            a.push(flag.into());
            a.push(path.clone().into_os_string());
        }
        let stats = [
            "--stats",
            "1s",
            "--stats-one-line",
            "--stats-log-level",
            "NOTICE",
        ];
        match self {
            Self::Version | Self::Obscure => {} // returned above
            Self::Mkdir => {
                a.push("mkdir".into());
                a.push(remote_root(cp).into());
            }
            Self::About => {
                a.push("about".into());
                a.push("--json".into());
                a.push(format!("{REMOTE}:").into());
            }
            Self::List => {
                a.push("lsjson".into());
                a.push("--files-only".into());
                a.push(remote_root(cp).into());
            }
            Self::Upload { local } => {
                a.push("copyto".into());
                a.extend(stats.iter().map(|s| OsString::from(*s)));
                a.push(local.clone().into_os_string());
                let name = local
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                a.push(remote_path(cp, &name).into());
            }
            Self::Download { name, local } => {
                a.push("copyto".into());
                a.extend(stats.iter().map(|s| OsString::from(*s)));
                a.push(remote_path(cp, name).into());
                a.push(local.clone().into_os_string());
            }
            Self::Delete { name } => {
                a.push("deletefile".into());
                a.push(remote_path(cp, name).into());
            }
        }
        a
    }
}

/// The allow-list for local files: `local` must sit directly in `backup_dir`
/// and carry one of the app's own archive names. Returns the file name.
pub fn local_archive_name(local: &Path, backup_dir: &Path) -> Result<String> {
    let name = local
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| parse_archive_name(n).is_some())
        .ok_or_else(|| {
            Error::msg(format!(
                "{} is not a backup archive made by this app",
                local.display()
            ))
        })?;
    if local.parent() != Some(backup_dir) {
        return Err(Error::msg(format!(
            "{} is outside the backup folder {}",
            local.display(),
            backup_dir.display()
        )));
    }
    Ok(name.to_string())
}

/// The child's environment: everything except `RCLONE_*`, so the user's own
/// rclone config, remotes and flags can never leak into ours.
pub fn fenced_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    vars.filter(|(k, _)| {
        !k.to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("RCLONE_")
    })
    .collect()
}

/// `(major, minor, patch)` from the first line of `rclone version`.
#[must_use]
pub fn parse_rclone_version(stdout: &str) -> Option<(u64, u64, u64)> {
    let first = stdout.lines().next()?;
    let ver = first.strip_prefix("rclone v")?;
    let digits: String = ver
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let mut it = digits.split('.').map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next().flatten().unwrap_or(0)))
}

#[must_use]
pub fn version_ok(v: (u64, u64, u64)) -> bool {
    (v.0, v.1) >= MIN_RCLONE
}

/// The config rclone logs in with. `obscured_pass` is `rclone obscure` output.
#[must_use]
pub fn login_config(email: &str, obscured_pass: &str, twofa: Option<&str>) -> String {
    let mut s = format!("[{REMOTE}]\ntype = mega\nuser = {email}\npass = {obscured_pass}\n");
    if let Some(code) = twofa.map(str::trim).filter(|c| !c.is_empty()) {
        s.push_str(&format!("2fa = {code}\n"));
    }
    s
}

/// Drop `pass` and `2fa` from a config rclone has already logged in with,
/// leaving the session token it stored.
#[must_use]
pub fn strip_secrets(config: &str) -> String {
    let mut out = String::new();
    for line in config.lines() {
        let key = line.split('=').next().unwrap_or("").trim();
        if key == "pass" || key == "2fa" {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `key = value` lookup in the config text (first section only — there is
/// only ever one).
#[must_use]
pub fn config_value(config: &str, key: &str) -> Option<String> {
    config.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_string())
    })
}

/// One archive on MEGA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub kind: BackupKind,
    pub automatic: bool,
    /// `YYYY-MM-DD_HH-MM-SS` from the name — MEGA keeps no modification times.
    pub timestamp: String,
    pub size_bytes: u64,
}

#[derive(Deserialize)]
struct LsEntry {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Size", default)]
    size: i64,
    #[serde(rename = "IsDir", default)]
    is_dir: bool,
}

/// Parse `rclone lsjson` output, keep only the app's own archives, newest
/// first by the timestamp in the name.
pub fn parse_lsjson(json: &str) -> Result<Vec<RemoteEntry>> {
    let raw: Vec<LsEntry> = serde_json::from_str(json).map_err(|source| Error::Json {
        what: "rclone lsjson output",
        source,
    })?;
    let mut entries: Vec<RemoteEntry> = raw
        .into_iter()
        .filter(|e| !e.is_dir)
        .filter_map(|e| {
            let (automatic, kind, ts) = parse_archive_name(&e.name)?;
            Some(RemoteEntry {
                timestamp: ts.to_string(),
                name: e.name.clone(),
                kind,
                automatic,
                size_bytes: e.size.max(0) as u64,
            })
        })
        .collect();
    entries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    Ok(entries)
}

/// Signed-in account summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub email: String,
    pub used_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Deserialize)]
struct AboutJson {
    #[serde(default)]
    used: u64,
    #[serde(default)]
    total: u64,
}

/// `(used, total)` from `rclone about --json`.
pub fn parse_about(json: &str) -> Result<(u64, u64)> {
    let a: AboutJson = serde_json::from_str(json).map_err(|source| Error::Json {
        what: "rclone about output",
        source,
    })?;
    Ok((a.used, a.total))
}

/// Which remote archives to delete so that only the newest `keep` of each
/// kind remain. Manual archives get no exemption on MEGA — the quota is the
/// user's whole account, so "at most 3" has to mean it.
#[must_use]
pub fn prune_plan(entries: &[RemoteEntry], keep: usize) -> Vec<RemoteEntry> {
    let mut sorted: Vec<&RemoteEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    let mut plan = Vec::new();
    for kind in [BackupKind::World, BackupKind::Mods] {
        plan.extend(
            sorted
                .iter()
                .filter(|e| e.kind == kind)
                .skip(keep)
                .map(|e| (*e).clone()),
        );
    }
    plan
}

/// Turn rclone's stderr into one actionable error.
#[must_use]
pub fn classify_stderr(stderr: &str) -> CloudError {
    let lower = stderr.to_ascii_lowercase();
    let last = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(strip_log_prefix)
        .unwrap_or_else(|| "rclone failed without saying why".to_string());

    if lower.contains("multi-factor") || lower.contains("emfarequired") {
        CloudError::TwoFactorRequired
    } else if lower.contains("login with previous auth keys failed")
        || lower.contains("didn't find section in config file")
        || lower.contains("couldn't decode master key")
    {
        CloudError::NotSignedIn
    } else if lower.contains("couldn't login") {
        let reason = last
            .rsplit("couldn't login:")
            .next()
            .unwrap_or(&last)
            .trim()
            .to_string();
        CloudError::LoginFailed(reason)
    } else if lower.contains("over quota")
        || lower.contains("eoverquota")
        || lower.contains("quota exceeded")
    {
        CloudError::QuotaExceeded
    } else {
        CloudError::Other(last)
    }
}

/// `2026/09/21 18:00:00 ERROR : msg` → `msg`; `2026/09/21 18:00:00 msg` → `msg`.
/// Public so the GUI can show rclone's progress lines without the noise.
#[must_use]
pub fn strip_log_prefix(line: &str) -> String {
    let rest = match line.get(20..) {
        Some(rest)
            if line.as_bytes().get(4) == Some(&b'/') && line.as_bytes().get(19) == Some(&b' ') =>
        {
            rest
        }
        _ => line,
    };
    for level in ["ERROR : ", "NOTICE: ", "INFO  : ", "DEBUG : ", "CRITICAL: "] {
        if let Some(r) = rest.strip_prefix(level) {
            return r.trim().to_string();
        }
    }
    rest.trim().to_string()
}

use std::process::Stdio;

use tokio::io::{AsyncWriteExt as _, BufReader};

use crate::util::next_line_lossy;

/// Create `<data>/cloud` (`0700`) and its cache and temp subdirectories.
pub fn ensure_dirs(cp: &CloudPaths) -> Result<()> {
    for d in [&cp.dir, &cp.cache_dir, &cp.temp_dir] {
        std::fs::create_dir_all(d).map_err(|e| Error::io(d, e))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&cp.dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| Error::io(&cp.dir, e))?;
    }
    Ok(())
}

fn command(cp: &CloudPaths, cmd: &Command) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(&cp.rclone);
    c.args(cmd.args(cp));
    c.env_clear().envs(fenced_env(std::env::vars_os()));
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Closing the app mid-upload must not leave an rclone running.
    c.kill_on_drop(true);
    c
}

fn spawn_error(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        CloudError::RcloneMissing.into()
    } else {
        Error::IoBare(e)
    }
}

/// Run to completion; stdout on success, a classified error otherwise.
async fn run(cp: &CloudPaths, cmd: &Command, stdin: Option<&[u8]>) -> Result<String> {
    let mut c = command(cp, cmd);
    if stdin.is_some() {
        c.stdin(Stdio::piped());
    }
    let mut child = c.spawn().map_err(spawn_error)?;
    if let Some(bytes) = stdin {
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(bytes).await.map_err(Error::IoBare)?;
            pipe.write_all(b"\n").await.map_err(Error::IoBare)?;
        }
    }
    let output = child.wait_with_output().await.map_err(Error::IoBare)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(classify_stderr(&String::from_utf8_lossy(&output.stderr)).into())
    }
}

/// Run a transfer, handing each stderr line (rclone's `--stats` output) to
/// `on_line` as it arrives.
async fn run_streaming(
    cp: &CloudPaths,
    cmd: &Command,
    mut on_line: impl FnMut(String),
) -> Result<()> {
    let mut c = command(cp, cmd);
    c.stdout(Stdio::null());
    let mut child = c.spawn().map_err(spawn_error)?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::msg("rclone's stderr was not captured"))?;
    let mut stderr = BufReader::new(stderr);
    let mut buf = Vec::new();
    let mut tail: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    while let Some(line) = next_line_lossy(&mut stderr, &mut buf)
        .await
        .map_err(Error::IoBare)?
    {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if tail.len() == 40 {
            tail.pop_front();
        }
        tail.push_back(line.clone());
        on_line(line);
    }
    let status = child.wait().await.map_err(Error::IoBare)?;
    if status.success() {
        Ok(())
    } else {
        let joined: Vec<String> = tail.into();
        Err(classify_stderr(&joined.join("\n")).into())
    }
}

/// `rclone version`, gated on [`MIN_RCLONE`].
pub async fn rclone_version(cp: &CloudPaths) -> Result<(u64, u64, u64)> {
    let out = run(cp, &Command::Version, None).await?;
    let v = parse_rclone_version(&out).ok_or_else(|| {
        CloudError::Other(format!(
            "could not read rclone's version from `{}`",
            out.lines().next().unwrap_or("")
        ))
    })?;
    if !version_ok(v) {
        return Err(CloudError::RcloneTooOld(format!("{}.{}.{}", v.0, v.1, v.2)).into());
    }
    Ok(v)
}

/// Whether a session is stored (the private config exists).
#[must_use]
pub fn signed_in(cp: &CloudPaths) -> bool {
    cp.config.is_file()
}

/// Write the config `0600` from the first byte, through a fresh temp file
/// renamed over it: `create_new` refuses a planted symlink (so the session is
/// never written through one), and a crash mid-write leaves the old config
/// whole instead of half a new one. Not `util::write_atomic`, which creates
/// with default permissions.
fn write_config(cp: &CloudPaths, text: &str) -> Result<()> {
    use std::io::Write as _;

    let tmp = config_tmp(cp);
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let written = opts.open(&tmp).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &cp.config)
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io(&cp.config, e));
    }
    Ok(())
}

fn config_tmp(cp: &CloudPaths) -> PathBuf {
    cp.dir.join("rclone.conf.tmp")
}

/// Remove any config a sign-in left behind when it was killed halfway (app
/// crash, power loss): one that still holds `pass` or `2fa`. `rclone obscure`
/// is reversible, so the password must never outlive the login. Run before
/// anything else touches the cloud folder; returns how many files went.
pub fn discard_interrupted_sign_in(cp: &CloudPaths) -> Result<usize> {
    let mut removed = 0;
    for path in [cp.config.clone(), config_tmp(cp)] {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if config_value(&text, "pass").is_some() || config_value(&text, "2fa").is_some() {
            std::fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Log in once with email + password (+ 2FA code), let rclone store the
/// session, then rewrite the config without the password and code.
///
/// On any failure the config is removed, so a half-finished sign-in never
/// leaves credentials on disk.
pub async fn sign_in(
    cp: &CloudPaths,
    email: &str,
    password: &str,
    twofa: Option<&str>,
) -> Result<Account> {
    let email = email.trim();
    if email.is_empty() || password.is_empty() {
        return Err(CloudError::LoginFailed("email and password are both required".into()).into());
    }
    // Both land as `key = value` lines in the rclone config; a newline in
    // either would add keys of its own (`type = local`, another remote, …).
    if email.chars().any(char::is_control) {
        return Err(CloudError::LoginFailed("the email address is not valid".into()).into());
    }
    if twofa.is_some_and(|c| !c.trim().chars().all(|ch| ch.is_ascii_digit())) {
        return Err(
            CloudError::LoginFailed("the two-factor code must be digits only".into()).into(),
        );
    }
    ensure_dirs(cp)?;
    let obscured = run(cp, &Command::Obscure, Some(password.as_bytes()))
        .await?
        .trim()
        .to_string();
    write_config(cp, &login_config(email, &obscured, twofa))?;

    let outcome = async {
        run(cp, &Command::Mkdir, None).await?;
        let after = std::fs::read_to_string(&cp.config).map_err(|e| Error::io(&cp.config, e))?;
        if config_value(&after, "session_id").is_none() {
            return Err(CloudError::Other(
                "rclone signed in but did not store a session — update rclone to 1.72 or newer"
                    .into(),
            )
            .into());
        }
        write_config(cp, &strip_secrets(&after))
    }
    .await;
    if let Err(e) = outcome {
        let _ = std::fs::remove_file(&cp.config);
        return Err(e);
    }
    account(cp).await
}

/// Forget the stored session. Does not contact MEGA — the session stays valid
/// there until the user revokes it (MEGA → Settings → Security → Active
/// sessions), which the page tells them.
pub fn sign_out(cp: &CloudPaths) -> Result<()> {
    match std::fs::remove_file(&cp.config) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(&cp.config, e)),
    }
}

fn require_session(cp: &CloudPaths) -> Result<String> {
    let text = std::fs::read_to_string(&cp.config).map_err(|_| CloudError::NotSignedIn)?;
    config_value(&text, "user").ok_or_else(|| CloudError::NotSignedIn.into())
}

/// Email plus quota from `rclone about`.
pub async fn account(cp: &CloudPaths) -> Result<Account> {
    let email = require_session(cp)?;
    let (used_bytes, total_bytes) = parse_about(&run(cp, &Command::About, None).await?)?;
    Ok(Account {
        email,
        used_bytes,
        total_bytes,
    })
}

/// The app's archives in the MEGA folder, newest first.
pub async fn list(cp: &CloudPaths) -> Result<Vec<RemoteEntry>> {
    require_session(cp)?;
    parse_lsjson(&run(cp, &Command::List, None).await?)
}

/// Upload one local archive. `local` must pass [`local_archive_name`].
/// Returns the archive name.
pub async fn upload(
    cp: &CloudPaths,
    local: &Path,
    backup_dir: &Path,
    on_progress: impl FnMut(String),
) -> Result<String> {
    let name = local_archive_name(local, backup_dir)?;
    require_session(cp)?;
    ensure_dirs(cp)?;
    run_streaming(
        cp,
        &Command::Upload {
            local: local.to_path_buf(),
        },
        on_progress,
    )
    .await?;
    Ok(name)
}

/// Fetch `entry` into `backup_dir` unless it is already there. Returns the
/// local path. rclone writes a `.partial` file and renames on completion, so
/// an interrupted download never shows up as a backup.
pub async fn download(
    cp: &CloudPaths,
    entry: &RemoteEntry,
    backup_dir: &Path,
    on_progress: impl FnMut(String),
) -> Result<PathBuf> {
    let local = backup_dir.join(&entry.name);
    local_archive_name(&local, backup_dir)?;
    if local.is_file() {
        return Ok(local);
    }
    require_session(cp)?;
    ensure_dirs(cp)?;
    std::fs::create_dir_all(backup_dir).map_err(|e| Error::io(backup_dir, e))?;
    remove_partial_downloads(backup_dir, &entry.name);
    run_streaming(
        cp,
        &Command::Download {
            name: entry.name.clone(),
            local: local.clone(),
        },
        on_progress,
    )
    .await?;
    Ok(local)
}

/// Delete `<name>.<random>.partial` files a killed download of `name` left in
/// `dir`. rclone writes to such a scratch name and renames on completion, so
/// they are never valid archives and `backup::list` never shows them — but
/// nothing else would ever clean them up. Only this archive's own litter is
/// touched, and only one download runs at a time.
fn remove_partial_downloads(dir: &Path, name: &str) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if file.starts_with(name) && file.ends_with(".partial") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The local archives an interval upload should push: the newest local
/// archive of each kind that is not already on MEGA (matched by name).
///
/// Only the newest per kind, because MEGA keeps just [`CLOUD_KEEP`] and
/// anything older would be pruned straight after landing. `local` is
/// newest-first as `backup::list` returns it.
#[must_use]
pub fn pending_uploads(local: &[BackupEntry], remote: &[RemoteEntry]) -> Vec<BackupEntry> {
    let mut out = Vec::new();
    for kind in [BackupKind::World, BackupKind::Mods] {
        // Newest by the timestamp in the name — comparing whole names would
        // sort every `world-…` after every `auto-world-…`.
        let newest = local
            .iter()
            .filter_map(|e| {
                let (_, k, ts) = parse_archive_name(&e.file_name)?;
                (k == kind).then_some((ts, e))
            })
            .max_by(|a, b| a.0.cmp(b.0))
            .map(|(_, e)| e);
        if let Some(entry) = newest {
            if !remote.iter().any(|r| r.name == entry.file_name) {
                out.push(entry.clone());
            }
        }
    }
    out
}

/// Move one archive on MEGA to the Rubbish Bin.
pub async fn delete(cp: &CloudPaths, entry: &RemoteEntry) -> Result<()> {
    parse_archive_name(&entry.name)
        .ok_or_else(|| Error::msg(format!("{} is not one of the app's archives", entry.name)))?;
    require_session(cp)?;
    run(
        cp,
        &Command::Delete {
            name: entry.name.clone(),
        },
        None,
    )
    .await
    .map(|_| ())
}

/// Delete everything beyond the newest [`CLOUD_KEEP`] of each kind. Returns
/// the names removed.
pub async fn prune(cp: &CloudPaths) -> Result<Vec<String>> {
    let entries = list(cp).await?;
    let mut removed = Vec::new();
    for stale in prune_plan(&entries, CLOUD_KEEP) {
        delete(cp, &stale).await?;
        removed.push(stale.name);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn cp() -> CloudPaths {
        CloudPaths::new(&crate::Paths::with_root("/srv/mc"))
    }

    fn backup_dir() -> PathBuf {
        PathBuf::from("/home/u/Documents/Minecraft Server Manager Backups")
    }

    fn strs(args: &[std::ffi::OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn an_instance_gets_its_own_remote_folder_and_fingerprint() {
        let base = crate::Paths::with_root("/srv/mc");
        let wiz = base.for_instance(&crate::Instance::new("wizards".into(), "Wizards".into()));
        let wcp = CloudPaths::new(&wiz);
        assert_eq!(
            wcp.fingerprint,
            Path::new("/srv/mc/data/cloud/mods-wizards.fingerprint")
        );
        assert_eq!(
            cp().fingerprint,
            Path::new("/srv/mc/data/cloud/mods.fingerprint")
        );
        for cmd in [
            Command::Mkdir,
            Command::List,
            Command::Delete {
                name: "world-2026-09-21_18-30-00.tar.zst".into(),
            },
        ] {
            let args = strs(&cmd.args(&wcp));
            let remote: Vec<&String> = args.iter().filter(|a| a.contains("mega:")).collect();
            assert_eq!(remote.len(), 1, "{args:?}");
            assert!(
                remote[0].starts_with("mega:Minecraft Server Manager/wizards"),
                "{args:?}"
            );
        }
        // The original instance keeps the top-level folder its archives already use.
        let main = strs(&Command::List.args(&cp()));
        assert!(
            main.iter().any(|a| a == "mega:Minecraft Server Manager"),
            "{main:?}"
        );

        // A subfolder that is not a valid id never reaches argv.
        let mut evil = wcp.clone();
        evil.remote_sub = Some("../../other".into());
        let args = strs(&Command::List.args(&evil));
        assert!(
            args.iter().any(|a| a == "mega:Minecraft Server Manager"),
            "{args:?}"
        );
        assert!(!args.iter().any(|a| a.contains("..")), "{args:?}");
    }

    /// Invariants 1–3 of the spec, over every command: at most one local
    /// path, and it is one of our archives directly under the backup dir;
    /// every remote path sits under `mega:Minecraft Server Manager` (bare
    /// `mega:` only for `about`); the private config/cache/temp dirs are
    /// always passed for anything that talks to the remote.
    #[test]
    fn every_command_only_names_our_archives_and_our_remote_folder() {
        let bdir = backup_dir();
        let world = bdir.join("world-2026-09-21_18-30-00.tar.zst");
        let cmds = [
            Command::Mkdir,
            Command::About,
            Command::List,
            Command::Upload {
                local: world.clone(),
            },
            Command::Download {
                name: "auto-mods-2026-09-21_18-30-00.tar.zst".into(),
                local: bdir.join("auto-mods-2026-09-21_18-30-00.tar.zst"),
            },
            Command::Delete {
                name: "world-2026-09-21_18-30-00.tar.zst".into(),
            },
        ];
        for cmd in &cmds {
            let args = strs(&cmd.args(&cp()));
            let joined = args.join(" ");
            assert!(
                joined.contains("--config /srv/mc/data/cloud/rclone.conf"),
                "{joined}"
            );
            assert!(
                joined.contains("--cache-dir /srv/mc/data/cloud/cache"),
                "{joined}"
            );
            assert!(
                joined.contains("--temp-dir /srv/mc/data/cloud/tmp"),
                "{joined}"
            );

            // Local paths: skip the values of the three fencing flags.
            let mut locals = Vec::new();
            let mut skip = false;
            for a in &args {
                if skip {
                    skip = false;
                    continue;
                }
                if a == "--config" || a == "--cache-dir" || a == "--temp-dir" {
                    skip = true;
                    continue;
                }
                if a.starts_with('/') {
                    locals.push(a.clone());
                }
            }
            assert!(locals.len() <= 1, "{joined}");
            for l in &locals {
                let p = std::path::Path::new(l);
                assert_eq!(p.parent(), Some(bdir.as_path()), "{joined}");
                let name = p.file_name().unwrap().to_str().unwrap();
                assert!(
                    crate::ops::backup::parse_archive_name(name).is_some(),
                    "{joined}"
                );
            }

            for a in args.iter().filter(|a| a.contains("mega:")) {
                if matches!(cmd, Command::About) {
                    assert_eq!(a, "mega:");
                } else {
                    assert!(a.starts_with("mega:Minecraft Server Manager"), "{joined}");
                }
            }
            assert!(
                !args
                    .iter()
                    .any(|a| a == "sync" || a == "mount" || a == "copy"),
                "{joined}"
            );
        }

        // `version` and `obscure` never touch the remote and take no fencing flags.
        assert_eq!(strs(&Command::Version.args(&cp())), ["version"]);
        assert_eq!(strs(&Command::Obscure.args(&cp())), ["obscure", "-"]);
        assert!(!strs(&Command::Delete { name: "x".into() }.args(&cp()))
            .iter()
            .any(|a| a.contains("hard-delete")));
    }

    #[test]
    fn upload_and_download_map_the_same_name_on_both_sides() {
        let bdir = backup_dir();
        let up = strs(
            &Command::Upload {
                local: bdir.join("mods-2026-09-21_18-30-00.tar.zst"),
            }
            .args(&cp()),
        );
        assert_eq!(
            up[up.len() - 2],
            bdir.join("mods-2026-09-21_18-30-00.tar.zst")
                .display()
                .to_string()
        );
        assert_eq!(
            up[up.len() - 1],
            "mega:Minecraft Server Manager/mods-2026-09-21_18-30-00.tar.zst"
        );
        assert!(up.iter().any(|a| a == "copyto"), "{up:?}");

        let down = strs(
            &Command::Download {
                name: "mods-2026-09-21_18-30-00.tar.zst".into(),
                local: bdir.join("mods-2026-09-21_18-30-00.tar.zst"),
            }
            .args(&cp()),
        );
        assert_eq!(
            down[down.len() - 2],
            "mega:Minecraft Server Manager/mods-2026-09-21_18-30-00.tar.zst"
        );
        assert_eq!(
            down[down.len() - 1],
            bdir.join("mods-2026-09-21_18-30-00.tar.zst")
                .display()
                .to_string()
        );
    }

    #[test]
    fn local_archive_name_is_an_allow_list() {
        let bdir = backup_dir();
        assert_eq!(
            local_archive_name(&bdir.join("world-2026-09-21_18-30-00.tar.zst"), &bdir).unwrap(),
            "world-2026-09-21_18-30-00.tar.zst"
        );
        // Not directly under the backup dir.
        assert!(local_archive_name(
            &bdir.join("sub").join("world-2026-09-21_18-30-00.tar.zst"),
            &bdir
        )
        .is_err());
        assert!(
            local_archive_name(std::path::Path::new("/home/u/Documents/tax.pdf"), &bdir).is_err()
        );
        // Right dir, not our name.
        assert!(local_archive_name(&bdir.join("notes.txt"), &bdir).is_err());
        assert!(
            local_archive_name(&bdir.join("world-2026-09-21_18-30-00.tar.zst.part"), &bdir)
                .is_err()
        );
    }

    #[test]
    fn fenced_env_drops_every_rclone_variable() {
        let vars = [
            ("RCLONE_CONFIG", "/home/u/.config/rclone/rclone.conf"),
            ("RCLONE_MEGA_USER", "someone@example.com"),
            ("rclone_lowercase", "x"),
            ("PATH", "/usr/bin"),
            ("HOME", "/home/u"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()));
        let kept: Vec<String> = fenced_env(vars)
            .into_iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(kept, ["PATH", "HOME"]);
    }

    #[test]
    fn rclone_version_is_parsed_and_gated() {
        assert_eq!(
            parse_rclone_version("rclone v1.75.1\n- os/version: arch\n"),
            Some((1, 75, 1))
        );
        assert_eq!(
            parse_rclone_version("rclone v1.72.0-beta.8000.abcdef\n"),
            Some((1, 72, 0))
        );
        assert_eq!(
            parse_rclone_version("rclone v1.69.1-DEV\n"),
            Some((1, 69, 1))
        );
        assert_eq!(parse_rclone_version("garbage"), None);
        assert!(version_ok((1, 72, 0)));
        assert!(version_ok((2, 0, 0)));
        assert!(!version_ok((1, 71, 2)));
    }

    #[test]
    fn config_is_written_with_secrets_and_rewritten_without_them() {
        let text = login_config("me@example.com", "OBSCURED", Some("123456"));
        assert_eq!(
            text,
            "[mega]\ntype = mega\nuser = me@example.com\npass = OBSCURED\n2fa = 123456\n"
        );
        assert!(!login_config("me@example.com", "OBSCURED", None).contains("2fa"));

        // What rclone leaves behind after the first login.
        let after = "[mega]\ntype = mega\nuser = me@example.com\npass = OBSCURED\n2fa = 123456\nsession_id = SESS\nmaster_key = KEY==\n";
        let stripped = strip_secrets(after);
        assert_eq!(
            stripped,
            "[mega]\ntype = mega\nuser = me@example.com\nsession_id = SESS\nmaster_key = KEY==\n"
        );
        assert_eq!(
            config_value(&stripped, "user").as_deref(),
            Some("me@example.com")
        );
        assert_eq!(
            config_value(&stripped, "session_id").as_deref(),
            Some("SESS")
        );
        assert_eq!(config_value(&stripped, "pass"), None);
    }

    #[test]
    fn lsjson_is_filtered_to_our_archives_and_sorted_newest_first() {
        let json = r#"[
          {"Path":"world-2026-09-20_10-00-00.tar.zst","Name":"world-2026-09-20_10-00-00.tar.zst","Size":1000,"MimeType":"application/zstd","ModTime":"2026-09-20T10:00:01Z","IsDir":false},
          {"Path":"auto-world-2026-09-21_18-30-00.tar.zst","Name":"auto-world-2026-09-21_18-30-00.tar.zst","Size":2000,"MimeType":"application/zstd","ModTime":"2026-09-21T18:30:05Z","IsDir":false},
          {"Path":"mods-2026-09-19_09-00-00.tar.zst","Name":"mods-2026-09-19_09-00-00.tar.zst","Size":300,"MimeType":"application/zstd","ModTime":"2026-09-19T09:00:00Z","IsDir":false},
          {"Path":"holiday.jpg","Name":"holiday.jpg","Size":5,"MimeType":"image/jpeg","ModTime":"2026-01-01T00:00:00Z","IsDir":false},
          {"Path":"sub","Name":"sub","Size":-1,"MimeType":"inode/directory","ModTime":"2026-01-01T00:00:00Z","IsDir":true}
        ]"#;
        let entries = parse_lsjson(json).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "auto-world-2026-09-21_18-30-00.tar.zst",
                "world-2026-09-20_10-00-00.tar.zst",
                "mods-2026-09-19_09-00-00.tar.zst"
            ]
        );
        assert_eq!(entries[0].kind, BackupKind::World);
        assert!(entries[0].automatic);
        assert_eq!(entries[0].size_bytes, 2000);
        assert_eq!(entries[0].timestamp, "2026-09-21_18-30-00");
        assert_eq!(entries[2].kind, BackupKind::Mods);
        assert!(parse_lsjson("[]").unwrap().is_empty());
        assert!(parse_lsjson("not json").is_err());
    }

    #[test]
    fn about_json_gives_used_and_total() {
        assert_eq!(
            parse_about(r#"{"total":21474836480,"used":3221225472,"free":18253611008}"#).unwrap(),
            (3221225472, 21474836480)
        );
        // MEGA sometimes omits fields; missing means 0.
        assert_eq!(parse_about(r#"{"used":5}"#).unwrap(), (5, 0));
    }

    fn remote(name: &str, size: u64) -> RemoteEntry {
        let (automatic, kind, ts) = crate::ops::backup::parse_archive_name(name).unwrap();
        RemoteEntry {
            name: name.to_string(),
            kind,
            automatic,
            timestamp: ts.to_string(),
            size_bytes: size,
        }
    }

    #[test]
    fn prune_plan_keeps_the_newest_n_of_each_kind_manual_or_not() {
        let entries = vec![
            remote("world-2026-09-25_00-00-00.tar.zst", 1),
            remote("auto-world-2026-09-24_00-00-00.tar.zst", 1),
            remote("auto-world-2026-09-23_00-00-00.tar.zst", 1),
            remote("world-2026-09-22_00-00-00.tar.zst", 1), // 4th world → goes, even though manual
            remote("auto-world-2026-09-21_00-00-00.tar.zst", 1), // 5th → goes
            remote("mods-2026-09-20_00-00-00.tar.zst", 1),
            remote("mods-2026-09-10_00-00-00.tar.zst", 1),
        ];
        let plan: Vec<String> = prune_plan(&entries, 3)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            plan,
            [
                "world-2026-09-22_00-00-00.tar.zst",
                "auto-world-2026-09-21_00-00-00.tar.zst"
            ]
        );
        assert!(prune_plan(&entries[..3], 3).is_empty());
        assert_eq!(CLOUD_KEEP, 3);
    }

    #[test]
    fn stderr_is_classified_into_actionable_errors() {
        let mfa = "2026/09/21 18:00:00 Failed to create file system for \"mega:Minecraft Server Manager\": couldn't login: Multi-factor authentication required";
        assert!(matches!(
            classify_stderr(mfa),
            CloudError::TwoFactorRequired
        ));

        let bad = "2026/09/21 18:00:00 Failed to create file system for \"mega:x\": couldn't login: Object (typically, node or user) not found";
        match classify_stderr(bad) {
            CloudError::LoginFailed(s) => assert!(s.contains("not found"), "{s}"),
            other => panic!("{other:?}"),
        }

        let dead = "2026/09/21 18:00:00 Failed to create file system: login with previous auth keys failed: Access denied";
        assert!(matches!(classify_stderr(dead), CloudError::NotSignedIn));
        let nocfg = "2026/09/21 18:00:00 Failed to create file system for \"mega:x\": didn't find section in config file (\"mega\")";
        assert!(matches!(classify_stderr(nocfg), CloudError::NotSignedIn));

        let full = "2026/09/21 18:00:00 ERROR : world.tar.zst: Failed to copy: upload file failed: Over quota";
        assert!(matches!(classify_stderr(full), CloudError::QuotaExceeded));

        match classify_stderr("2026/09/21 18:00:00 ERROR : Attempt 3/3 failed with 1 errors\n2026/09/21 18:00:00 Failed to copyto: dial tcp: lookup g.api.mega.co.nz: no such host\n") {
            CloudError::Other(s) => assert_eq!(s, "Failed to copyto: dial tcp: lookup g.api.mega.co.nz: no such host"),
            other => panic!("{other:?}"),
        }
        match classify_stderr("") {
            CloudError::Other(s) => assert_eq!(s, "rclone failed without saying why"),
            other => panic!("{other:?}"),
        }
    }

    /// A stand-in `rclone` that keeps a "remote" under `<cloud>/fake-remote/`
    /// and speaks just enough of the real CLI: obscure, mkdir (login),
    /// about, lsjson, copyto, deletefile, version. `mkdir` appends the session
    /// keys to the config the way rclone ≥ 1.72 does, and refuses with the
    /// real MFA message when the 2FA code is `000000`.
    const FAKE_RCLONE: &str = r#"#!/bin/sh
set -e
cmd=""; config=""; a1=""; a2=""
while [ $# -gt 0 ]; do
  case "$1" in
    --config) config="$2"; shift 2 ;;
    --cache-dir|--temp-dir|--stats|--stats-log-level) shift 2 ;;
    --*) shift ;;
    *) if [ -z "$cmd" ]; then cmd="$1"; elif [ -z "$a1" ]; then a1="$1"; else a2="$1"; fi; shift ;;
  esac
done
here="$(dirname "$config")"
remote="$here/fake-remote"
case "$cmd" in
  version)
    if [ -f "$(dirname "$0")/fake-version" ]; then cat "$(dirname "$0")/fake-version"; else echo "rclone v1.75.1"; fi ;;
  obscure) IFS= read -r pw; echo "OBS($pw)" ;;
  mkdir)
    if grep -q '^2fa = 000000' "$config"; then
      echo "2026/09/21 18:00:00 Failed to create file system for \"mega:Minecraft Server Manager\": couldn't login: Multi-factor authentication required" >&2
      exit 1
    fi
    if ! grep -q '^session_id' "$config"; then printf 'session_id = SESS\nmaster_key = KEY==\n' >> "$config"; fi
    mkdir -p "$remote" ;;
  about) echo '{"total":100,"used":25,"free":75}' ;;
  lsjson)
    printf '['; sep=""
    for f in "$remote"/*; do
      [ -f "$f" ] || continue
      printf '%s{"Name":"%s","Size":%s,"IsDir":false}' "$sep" "$(basename "$f")" "$(stat -c %s "$f")"
      sep=","
    done
    printf ']\n' ;;
  copyto)
    case "$a1" in
      mega:*) cp "$remote/$(basename "$a1")" "$a2" ;;
      *) cp "$a1" "$remote/$(basename "$a2")" ;;
    esac
    echo "2026/09/21 18:00:00 NOTICE:          1 B / 1 B, 100%, 1 B/s, ETA 0s" >&2 ;;
  deletefile) rm -f "$remote/$(basename "$a1")" ;;
  *) echo "fake rclone: unknown command $cmd" >&2; exit 2 ;;
esac
"#;

    /// Both fake scripts, written exactly once per test process.
    ///
    /// Writing them per test raced: a child forked by one test can still hold
    /// the write descriptor another test just used for its script, and exec
    /// then fails with `ETXTBSY`. One shared write before any spawn avoids it.
    /// `(rclone, rclone reporting v1.69.1)`.
    fn fake_scripts() -> &'static (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        static SCRIPTS: std::sync::OnceLock<(PathBuf, PathBuf)> = std::sync::OnceLock::new();
        SCRIPTS.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("mcsm-fake-rclone-{}", std::process::id()));
            let old = dir.join("old");
            std::fs::create_dir_all(&old).unwrap();
            let write = |path: &Path| {
                std::fs::write(path, FAKE_RCLONE).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
                // A child another test thread forked while the file was open
                // for writing holds that descriptor until it execs, and until
                // then running the script fails with ETXTBSY ("Text file
                // busy"). Wait for those children before any test runs it.
                for _ in 0..500 {
                    match std::process::Command::new(path)
                        .arg("version")
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                    {
                        Err(e) if e.raw_os_error() == Some(26) => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        _ => break,
                    }
                }
            };
            write(&dir.join("rclone"));
            write(&old.join("rclone"));
            std::fs::write(old.join("fake-version"), "rclone v1.69.1\n").unwrap();
            (dir.join("rclone"), old.join("rclone"))
        })
    }

    /// A throwaway root with the fake rclone installed; returns `(root, cp, backup_dir)`.
    fn fake_setup(tag: &str) -> (PathBuf, CloudPaths, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "mcsm-cloud-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = crate::Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        let mut cp = CloudPaths::new(&paths);
        cp.rclone = fake_scripts().0.clone();
        (root, cp, paths.backups.clone())
    }

    fn mode_of(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn version_gate_reports_missing_and_too_old() {
        let (root, mut cp, _) = fake_setup("ver");
        assert_eq!(rclone_version(&cp).await.unwrap(), (1, 75, 1));

        cp.rclone = fake_scripts().1.clone();
        match rclone_version(&cp).await.unwrap_err() {
            Error::Cloud(CloudError::RcloneTooOld(v)) => assert_eq!(v, "1.69.1"),
            other => panic!("{other}"),
        }

        cp.rclone = root.join("does-not-exist");
        assert!(matches!(
            rclone_version(&cp).await.unwrap_err(),
            Error::Cloud(CloudError::RcloneMissing)
        ));
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn sign_in_keeps_only_the_session_and_locks_the_files_down() {
        let (root, cp, _) = fake_setup("signin");
        assert!(!signed_in(&cp));

        let account = sign_in(&cp, " me@example.com ", "hunter2", Some("123456"))
            .await
            .unwrap();
        assert_eq!(
            account,
            Account {
                email: "me@example.com".into(),
                used_bytes: 25,
                total_bytes: 100
            }
        );
        assert!(signed_in(&cp));

        let text = std::fs::read_to_string(&cp.config).unwrap();
        assert!(text.contains("session_id = SESS"), "{text}");
        assert!(text.contains("master_key = KEY=="), "{text}");
        assert!(text.contains("user = me@example.com"), "{text}");
        assert!(
            !text.contains("pass"),
            "password must not be stored: {text}"
        );
        assert!(!text.contains("2fa"), "2fa code must not be stored: {text}");
        assert!(!text.contains("hunter2"), "{text}");
        assert_eq!(mode_of(&cp.config), 0o600);
        assert_eq!(mode_of(&cp.dir), 0o700);

        sign_out(&cp).unwrap();
        assert!(!signed_in(&cp));
        sign_out(&cp).unwrap(); // idempotent
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_failed_sign_in_leaves_nothing_behind() {
        let (root, cp, _) = fake_setup("signin-mfa");
        let err = sign_in(&cp, "me@example.com", "hunter2", Some("000000"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Cloud(CloudError::TwoFactorRequired)),
            "{err}"
        );
        assert!(!signed_in(&cp));
        assert!(!cp.config.exists());

        // Blank credentials never even spawn rclone.
        assert!(sign_in(&cp, "", "x", None).await.is_err());
        assert!(sign_in(&cp, "a@b", "", None).await.is_err());
        // Nor does anything that would inject extra config lines.
        assert!(sign_in(&cp, "a@b\ntype = local", "x", None).await.is_err());
        assert!(sign_in(&cp, "a@b", "x", Some("123\n[evil]")).await.is_err());
        assert!(!cp.config.exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_interrupted_sign_in_is_discarded_and_a_session_kept() {
        let (root, cp, _) = fake_setup("interrupted");
        ensure_dirs(&cp).unwrap();
        std::fs::write(&cp.config, login_config("me@example.com", "OBS", None)).unwrap();
        std::fs::write(config_tmp(&cp), "[mega]\n2fa = 123456\n").unwrap();
        assert_eq!(discard_interrupted_sign_in(&cp).unwrap(), 2);
        assert!(!cp.config.exists() && !config_tmp(&cp).exists());

        let session = "[mega]\ntype = mega\nuser = me@example.com\nsession_id = SESS\n";
        write_config(&cp, session).unwrap();
        assert_eq!(discard_interrupted_sign_in(&cp).unwrap(), 0);
        assert_eq!(std::fs::read_to_string(&cp.config).unwrap(), session);
        let (empty_root, empty_cp, _) = fake_setup("none");
        assert_eq!(discard_interrupted_sign_in(&empty_cp).unwrap(), 0);
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&empty_root).ok();
    }

    #[test]
    fn the_config_is_never_written_through_a_symlink_or_left_loose() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};
        let (root, cp, _) = fake_setup("symlink");
        ensure_dirs(&cp).unwrap();
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "orig").unwrap();
        symlink(&outside, &cp.config).unwrap();
        symlink(&outside, config_tmp(&cp)).unwrap();

        write_config(&cp, "secret\n").unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "orig");
        assert!(!std::fs::symlink_metadata(&cp.config)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&cp.config).unwrap(), "secret\n");
        assert_eq!(mode_of(&cp.config), 0o600);
        assert!(!config_tmp(&cp).exists());

        std::fs::set_permissions(&cp.config, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_config(&cp, "again\n").unwrap();
        assert_eq!(mode_of(&cp.config), 0o600);
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn upload_list_prune_download_delete_roundtrip() {
        let (root, cp, bdir) = fake_setup("rt");
        sign_in(&cp, "me@example.com", "pw", None).await.unwrap();

        // Only our archives, only from the backup dir.
        let stray = root.join("world-2026-09-21_18-30-00.tar.zst");
        std::fs::write(&stray, b"outside").unwrap();
        assert!(upload(&cp, &stray, &bdir, |_| {}).await.is_err());
        std::fs::write(bdir.join("notes.txt"), b"not ours").unwrap();
        assert!(upload(&cp, &bdir.join("notes.txt"), &bdir, |_| {})
            .await
            .is_err());
        assert!(
            list(&cp).await.unwrap().is_empty(),
            "nothing must have been uploaded"
        );

        // Four world archives → after prune, the newest three remain.
        let names = [
            "world-2026-09-21_10-00-00.tar.zst",
            "auto-world-2026-09-21_11-00-00.tar.zst",
            "world-2026-09-21_12-00-00.tar.zst",
            "auto-world-2026-09-21_13-00-00.tar.zst",
        ];
        let mut progress_lines = 0;
        for n in names {
            std::fs::write(bdir.join(n), n.as_bytes()).unwrap();
            let uploaded = upload(&cp, &bdir.join(n), &bdir, |_| progress_lines += 1)
                .await
                .unwrap();
            assert_eq!(uploaded, n);
        }
        assert!(progress_lines >= 4, "stats lines are forwarded");
        std::fs::write(bdir.join("mods-2026-09-21_09-00-00.tar.zst"), b"m").unwrap();
        upload(
            &cp,
            &bdir.join("mods-2026-09-21_09-00-00.tar.zst"),
            &bdir,
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(list(&cp).await.unwrap().len(), 5);
        let pruned = prune(&cp).await.unwrap();
        assert_eq!(pruned, ["world-2026-09-21_10-00-00.tar.zst"]);
        let remaining = list(&cp).await.unwrap();
        assert_eq!(remaining.len(), 4);
        assert_eq!(remaining[0].name, "auto-world-2026-09-21_13-00-00.tar.zst");
        assert_eq!(
            remaining[0].size_bytes,
            "auto-world-2026-09-21_13-00-00.tar.zst".len() as u64
        );

        // Download restores a locally-deleted archive; an existing one is left alone.
        let target = bdir.join("world-2026-09-21_12-00-00.tar.zst");
        std::fs::remove_file(&target).unwrap();
        // Litter from a download that was killed part-way is swept first.
        let litter = bdir.join("world-2026-09-21_12-00-00.tar.zst.abcd1234.partial");
        std::fs::write(&litter, b"half").unwrap();
        let other_litter = bdir.join("mods-2026-09-21_09-00-00.tar.zst.ffff.partial");
        std::fs::write(&other_litter, b"half").unwrap();
        let entry = remaining
            .iter()
            .find(|e| e.name == "world-2026-09-21_12-00-00.tar.zst")
            .unwrap()
            .clone();
        assert_eq!(download(&cp, &entry, &bdir, |_| {}).await.unwrap(), target);
        assert!(!litter.exists(), "this archive's partial is swept");
        assert!(
            other_litter.exists(),
            "another archive's partial is left alone"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"world-2026-09-21_12-00-00.tar.zst"
        );
        std::fs::write(&target, b"local edit").unwrap();
        download(&cp, &entry, &bdir, |_| {}).await.unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"local edit",
            "present locally → not re-downloaded"
        );

        delete(&cp, &entry).await.unwrap();
        assert_eq!(list(&cp).await.unwrap().len(), 3);
        assert!(
            target.is_file(),
            "deleting on MEGA never touches the local copy"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    fn local(name: &str) -> BackupEntry {
        BackupEntry {
            path: PathBuf::from("/b").join(name),
            file_name: name.to_string(),
            created: std::time::SystemTime::UNIX_EPOCH,
            size_bytes: 1,
        }
    }

    #[test]
    fn pending_uploads_is_the_newest_local_per_kind_missing_on_mega() {
        let locals = vec![
            local("auto-world-2026-09-21_13-00-00.tar.zst"),
            local("world-2026-09-21_12-00-00.tar.zst"),
            local("mods-2026-09-21_09-00-00.tar.zst"),
            local("stray.tar.zst"),
        ];
        let on_mega = vec![remote("world-2026-09-21_12-00-00.tar.zst", 1)];
        let names: Vec<String> = pending_uploads(&locals, &on_mega)
            .into_iter()
            .map(|e| e.file_name)
            .collect();
        assert_eq!(
            names,
            [
                "auto-world-2026-09-21_13-00-00.tar.zst",
                "mods-2026-09-21_09-00-00.tar.zst"
            ]
        );

        // Newest of each kind already up → nothing to do, even though older
        // local archives are not on MEGA.
        let on_mega = vec![
            remote("auto-world-2026-09-21_13-00-00.tar.zst", 1),
            remote("mods-2026-09-21_09-00-00.tar.zst", 1),
        ];
        assert!(pending_uploads(&locals, &on_mega).is_empty());
        assert!(pending_uploads(&[], &[]).is_empty());
    }

    /// The same round trip against the **real** rclone, with an `alias`
    /// remote standing in for MEGA. This is what proves the flags and output
    /// formats the fake script mimics (`lsjson --files-only`, `copyto
    /// --stats-one-line`, `deletefile`, `about --json`) are what rclone
    /// actually speaks. Skips itself when rclone is not installed, so CI
    /// without it stays green.
    #[tokio::test]
    async fn real_rclone_speaks_the_dialect_the_fake_mimics() {
        let root = std::env::temp_dir().join(format!(
            "mcsm-cloud-real-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = crate::Paths::with_root(&root);
        paths.ensure_dirs().unwrap();
        let cp = CloudPaths::new(&paths);
        if rclone_version(&cp).await.is_err() {
            eprintln!("rclone not installed — skipping the real-rclone test");
            return;
        }
        ensure_dirs(&cp).unwrap();
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        write_config(
            &cp,
            &format!(
                "[{REMOTE}]\ntype = alias\nremote = {}\nuser = me@example.com\n",
                store.display()
            ),
        )
        .unwrap();
        run(&cp, &Command::Mkdir, None).await.unwrap();
        assert!(store.join(REMOTE_DIR).is_dir());

        let account = account(&cp).await.unwrap();
        assert_eq!(account.email, "me@example.com");
        assert!(
            account.total_bytes > 0,
            "about --json gives a total for a local disk"
        );

        let bdir = paths.backups.clone();
        let names = [
            "world-2026-09-22_10-00-00.tar.zst",
            "auto-world-2026-09-22_11-00-00.tar.zst",
            "world-2026-09-22_12-00-00.tar.zst",
            "auto-world-2026-09-22_13-00-00.tar.zst",
        ];
        let mut lines = Vec::new();
        for n in names {
            std::fs::write(bdir.join(n), n.as_bytes()).unwrap();
            upload(&cp, &bdir.join(n), &bdir, |l| lines.push(l))
                .await
                .unwrap();
        }
        assert!(
            lines.iter().any(|l| l.contains("100%")),
            "stats lines are forwarded: {lines:?}"
        );
        assert_eq!(list(&cp).await.unwrap().len(), 4);
        assert_eq!(
            prune(&cp).await.unwrap(),
            ["world-2026-09-22_10-00-00.tar.zst"]
        );
        let remaining = list(&cp).await.unwrap();
        assert_eq!(remaining[0].name, "auto-world-2026-09-22_13-00-00.tar.zst");
        assert_eq!(remaining[0].size_bytes, remaining[0].name.len() as u64);

        let target = bdir.join("world-2026-09-22_12-00-00.tar.zst");
        std::fs::remove_file(&target).unwrap();
        let entry = remaining
            .iter()
            .find(|e| e.name == "world-2026-09-22_12-00-00.tar.zst")
            .unwrap();
        download(&cp, entry, &bdir, |_| {}).await.unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"world-2026-09-22_12-00-00.tar.zst"
        );

        delete(&cp, entry).await.unwrap();
        assert_eq!(list(&cp).await.unwrap().len(), 2);

        // A download of something that is not there is a classified error, not a hang.
        let ghost = RemoteEntry {
            name: "mods-2026-01-01_00-00-00.tar.zst".into(),
            kind: BackupKind::Mods,
            automatic: false,
            timestamp: "2026-01-01_00-00-00".into(),
            size_bytes: 0,
        };
        match download(&cp, &ghost, &bdir, |_| {}).await.unwrap_err() {
            Error::Cloud(CloudError::Other(msg)) => {
                assert!(msg.contains("Failed to copyto"), "{msg}")
            }
            other => panic!("{other}"),
        }
        std::fs::remove_dir_all(&root).ok();
    }
}
