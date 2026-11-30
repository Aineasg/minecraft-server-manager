//! Server instances: independent worlds, each with its own server directory,
//! Minecraft/Fabric versions and `mods/`.
//!
//! The first instance is the original single-server layout: its directory is
//! `<data>/server`, its backups sit directly in the backup folder and its
//! cloud archives directly in the MEGA folder, exactly as before instances
//! existed. Every later instance lives in `<data>/instances/<id>/` and gets
//! its own subfolder (`<id>`) in both backup locations, so two worlds that are
//! both called `world` can never restore over each other or prune each other's
//! archives.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Directory of the original instance, relative to the data directory.
pub const ORIGINAL_DIR: &str = "server";
/// Parent of every other instance, relative to the data directory.
pub const INSTANCES_DIR: &str = "instances";
const MAX_ID_LEN: usize = 40;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Instance {
    /// Stable identifier: names the directory and the backup subfolder.
    /// Never changes after creation; renaming only touches [`name`](Self::name).
    pub id: String,
    /// What the user calls it, e.g. "Wizards" or "Hardcore".
    pub name: String,
    /// Server directory relative to the data directory.
    pub dir: PathBuf,
    /// Minecraft version installed in this instance, e.g. `"1.21.4"`.
    pub minecraft_version: Option<String>,
    /// Fabric loader version, e.g. `"0.16.9"`.
    pub loader_version: Option<String>,
    /// Fabric installer version used to build the launcher jar URL.
    pub installer_version: Option<String>,
    /// Minimum Java major version for `minecraft_version`, from Mojang.
    pub java_min: Option<u32>,
    /// Set once, never cleared by the app: see [`crate::ops::cheat_lock`].
    pub cheat_lock: Option<crate::ops::cheat_lock::CheatLock>,
    pub mod_updates: ModUpdatePolicy,
}

impl Default for Instance {
    fn default() -> Self {
        Self::original()
    }
}

impl Instance {
    /// The instance that owns `<data>/server`.
    #[must_use]
    pub fn original() -> Self {
        Self {
            id: "main".into(),
            name: "Main world".into(),
            dir: PathBuf::from(ORIGINAL_DIR),
            minecraft_version: None,
            loader_version: None,
            installer_version: None,
            java_min: None,
            cheat_lock: None,
            mod_updates: ModUpdatePolicy::default(),
        }
    }

    /// A new instance under `<data>/instances/<id>`.
    #[must_use]
    pub fn new(id: String, name: String) -> Self {
        Self {
            dir: Path::new(INSTANCES_DIR).join(&id),
            id,
            name,
            ..Self::original()
        }
    }

    /// `true` for the instance that uses the pre-instance layout.
    #[must_use]
    pub fn is_original(&self) -> bool {
        self.dir == Path::new(ORIGINAL_DIR)
    }

    /// Subfolder for this instance's backups and cloud archives; `None` for
    /// the original instance, which keeps the top level.
    #[must_use]
    pub fn namespace(&self) -> Option<&str> {
        (!self.is_original()).then_some(self.id.as_str())
    }

    #[must_use]
    pub fn installed(&self) -> bool {
        self.minecraft_version.is_some()
            && self.loader_version.is_some()
            && self.installer_version.is_some()
    }

    /// One line for lists: "Fabric 1.21.4" or "not installed".
    #[must_use]
    pub fn version_label(&self) -> String {
        match &self.minecraft_version {
            Some(mc) => format!("Minecraft {mc} · Fabric"),
            None => "No server installed".into(),
        }
    }
}

/// How this instance's mods are kept current.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ModUpdatePolicy {
    pub mode: AutoUpdate,
    pub channel: Channel,
    /// Modrinth project ids that are never updated automatically.
    pub pinned: Vec<String>,
    /// File name (in this instance's backup folder) of the mods archive taken
    /// right before the last batch of updates, for one-click rollback.
    pub last_rollback: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AutoUpdate {
    /// Only when the user presses "Check for updates".
    Off,
    /// Check when the Mods page opens; the user applies.
    #[default]
    Notify,
    /// Before every manual start: archive `mods/`, apply updates, then start.
    BeforeStart,
}

/// Which Modrinth release channels an update may come from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Channel {
    #[default]
    Release,
    Beta,
    Alpha,
}

impl Channel {
    /// The `version_types` filter for Modrinth's update endpoint.
    #[must_use]
    pub fn version_types(self) -> &'static [&'static str] {
        match self {
            Self::Release => &["release"],
            Self::Beta => &["release", "beta"],
            Self::Alpha => &["release", "beta", "alpha"],
        }
    }
}

/// Turn a display name into an id: lowercase ASCII letters, digits and single
/// dashes. Non-ASCII letters are dropped; an empty result becomes `"world"`.
#[must_use]
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= MAX_ID_LEN {
            break;
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "world".into()
    } else {
        out
    }
}

/// An id that is safe as a single path component and a remote folder name.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !id.starts_with('-')
}

/// `slugify(name)`, made unique against `taken` with a `-2`, `-3`… suffix.
#[must_use]
pub fn unique_id<'a>(name: &str, taken: impl Iterator<Item = &'a str> + Clone) -> String {
    let base = slugify(name);
    let clash = |c: &str| taken.clone().any(|t| t == c);
    if !clash(&base) && base != ORIGINAL_DIR {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|c| !clash(c))
        .expect("an unbounded range always yields a free suffix")
}

/// Validate a user-entered display name.
pub fn check_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::msg("Give the world a name."));
    }
    if name.chars().count() > 60 {
        return Err(Error::msg("Keep the name under 60 characters."));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_instance_keeps_the_old_layout() {
        let o = Instance::original();
        assert!(o.is_original());
        assert_eq!(o.namespace(), None);
        assert_eq!(o.dir, Path::new("server"));
    }

    #[test]
    fn new_instances_live_under_instances_and_get_a_namespace() {
        let i = Instance::new("wizards".into(), "Wizards".into());
        assert_eq!(i.dir, Path::new("instances/wizards"));
        assert!(!i.is_original());
        assert_eq!(i.namespace(), Some("wizards"));
    }

    #[test]
    fn slugs_are_path_safe() {
        assert_eq!(slugify("Wizards & Witches!"), "wizards-witches");
        assert_eq!(slugify("../../etc"), "etc");
        assert_eq!(slugify("Κόσμος"), "world");
        assert_eq!(slugify("  Hardcore 2  "), "hardcore-2");
        assert!(slugify(&"x".repeat(200)).len() <= MAX_ID_LEN);
        for s in ["Wizards & Witches!", "../../etc", "Κόσμος", "a/b"] {
            assert!(valid_id(&slugify(s)), "{s}");
        }
    }

    #[test]
    fn invalid_ids_are_rejected() {
        for bad in ["", "a/b", "..", "A", "-x", "a b", "a.b"] {
            assert!(!valid_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn unique_id_adds_a_suffix_and_never_takes_server() {
        let taken = ["main", "wizards", "wizards-2"];
        assert_eq!(unique_id("Wizards", taken.iter().copied()), "wizards-3");
        assert_eq!(unique_id("Survival", taken.iter().copied()), "survival");
        assert_eq!(unique_id("Server", taken.iter().copied()), "server-2");
    }

    #[test]
    fn channels_widen_the_version_types() {
        assert_eq!(Channel::Release.version_types(), ["release"]);
        assert_eq!(Channel::Alpha.version_types().len(), 3);
    }
}
