//! Creating, cloning and deleting instance directories.
//!
//! A new instance is assembled in `<data>/instances/.<id>.partial` and renamed
//! into place only when every step succeeded, so a failed copy never leaves a
//! half-built world in the list. Copies use `cp -a --reflink=auto`, which is
//! instant on btrfs/xfs and a plain copy elsewhere.

use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::error::{Error, Result};
use crate::instance::Instance;
use crate::paths::Paths;
use crate::properties::Properties;
use crate::util::{read_to_string_opt, write_atomic};

/// Files and folders that make up an installed server (not the world, not the
/// mods). The Fabric launcher downloads `libraries/` and `versions/` on first
/// start; copying them makes a clone start offline and without the wait.
const SERVER_FILES: &[&str] = &[
    "fabric-server-launch.jar",
    "server.jar",
    "libraries",
    "versions",
    ".fabric",
];
/// Player lists carried over with "settings".
const PLAYER_FILES: &[&str] = &[
    "ops.json",
    "whitelist.json",
    "banned-players.json",
    "banned-ips.json",
    "usercache.json",
];
/// Per-mod configuration, carried over with "mods".
const MOD_CONFIG_DIRS: &[&str] = &["config", "defaultconfigs", "automodpack"];

/// How the new world starts.
#[derive(Debug, Clone)]
pub struct NewWorld {
    pub gamemode: String,
    pub difficulty: String,
    pub hardcore: bool,
    /// Empty for a random seed.
    pub seed: String,
}

impl Default for NewWorld {
    fn default() -> Self {
        Self {
            gamemode: "survival".into(),
            difficulty: "normal".into(),
            hardcore: false,
            seed: String::new(),
        }
    }
}

/// What to bring over from an existing instance.
#[derive(Debug, Clone)]
pub struct CopyFrom {
    /// Paths bound to the source instance.
    pub source: Paths,
    /// `mods/` plus mod configuration folders.
    pub mods: bool,
    /// `server.properties` and the player lists.
    pub settings: bool,
    /// The world itself (`<level-name>` and its `_nether`/`_the_end` siblings).
    pub world: bool,
}

/// Build `instance`'s directory.
///
/// * `jars_from`: an instance with the same Minecraft + Fabric versions whose
///   server files can be copied. `None` leaves the instance without a server;
///   the caller installs one.
/// * `copy`: clone from an existing instance; `None` starts empty.
/// * `world`: settings for a freshly generated world. Applied unless the
///   world itself is copied.
pub async fn create(
    base: &Paths,
    instance: &Instance,
    jars_from: Option<&Paths>,
    copy: Option<&CopyFrom>,
    world: &NewWorld,
    eula_accepted: bool,
) -> Result<()> {
    if instance.is_original() || !crate::instance::valid_id(&instance.id) {
        return Err(Error::msg(format!(
            "`{}` is not a valid new instance",
            instance.id
        )));
    }
    let target = base.for_instance(instance);
    if target.server.exists() {
        return Err(Error::msg(format!(
            "{} already exists; pick another name",
            target.server.display()
        )));
    }
    let parent = base.instances_dir();
    std::fs::create_dir_all(&parent).map_err(|e| Error::io(&parent, e))?;
    let staging = parent.join(format!(".{}.partial", instance.id));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(|e| Error::io(&staging, e))?;
    }
    std::fs::create_dir_all(&staging).map_err(|e| Error::io(&staging, e))?;

    let built = build(&staging, jars_from, copy, world, eula_accepted).await;
    if let Err(e) = built {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    std::fs::rename(&staging, &target.server).map_err(|e| Error::io(&target.server, e))?;
    std::fs::create_dir_all(&target.mods).map_err(|e| Error::io(&target.mods, e))?;
    Ok(())
}

async fn build(
    dest: &Path,
    jars_from: Option<&Paths>,
    copy: Option<&CopyFrom>,
    world: &NewWorld,
    eula_accepted: bool,
) -> Result<()> {
    if let Some(src) = jars_from {
        copy_entries(&src.server, dest, SERVER_FILES).await?;
    }

    let mut props = Properties::parse("");
    if let Some(c) = copy {
        if c.mods {
            copy_entries(&c.source.server, dest, &["mods"]).await?;
            copy_entries(&c.source.server, dest, MOD_CONFIG_DIRS).await?;
        }
        if c.settings {
            copy_entries(&c.source.server, dest, PLAYER_FILES).await?;
            if let Some(text) = read_to_string_opt(&c.source.server_file("server.properties"))? {
                props = Properties::parse(&text);
            }
        }
        if c.world {
            let level = crate::ops::backup::level_name(&c.source);
            if crate::ops::backup::world_session_in_use(&c.source.server, &level) {
                return Err(Error::msg(
                    "the source world is in use by a running server; stop it before copying the world",
                ));
            }
            let dirs = crate::ops::backup::world_dirs(&c.source.server, &level);
            let names: Vec<&str> = dirs.iter().map(String::as_str).collect();
            copy_entries(&c.source.server, dest, &names).await?;
            props.set("level-name", &level);
        }
    }

    let copied_world = copy.is_some_and(|c| c.world);
    if !copied_world {
        props.set("level-name", "world");
        props.set("gamemode", &world.gamemode);
        props.set_bool("hardcore", world.hardcore);
        props.set(
            "difficulty",
            if world.hardcore {
                "hard"
            } else {
                &world.difficulty
            },
        );
        props.set("level-seed", world.seed.trim());
    }
    write_atomic(&dest.join("server.properties"), props.render().as_bytes())?;
    if eula_accepted {
        write_atomic(
            &dest.join("eula.txt"),
            b"# https://aka.ms/MinecraftEULA\neula=true\n",
        )?;
    }
    Ok(())
}

/// `cp -a` each of `names` that exists in `from` into `to`.
async fn copy_entries(from: &Path, to: &Path, names: &[&str]) -> Result<()> {
    let sources: Vec<PathBuf> = names
        .iter()
        .map(|n| from.join(n))
        .filter(|p| p.exists())
        .collect();
    if sources.is_empty() {
        return Ok(());
    }
    let mut cmd = Command::new("cp");
    cmd.arg("-a").arg("--reflink=auto").arg("--");
    cmd.args(&sources).arg(to);
    let out = cmd.output().await.map_err(Error::IoBare)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(Error::msg(format!(
            "copying {} failed: {}",
            names.join(", "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// Remove an instance's directory. Refuses the original `server/` directory
/// and anything that is not exactly `<data>/instances/<id>`.
pub fn delete_dir(base: &Paths, instance: &Instance) -> Result<()> {
    if instance.is_original() || !crate::instance::valid_id(&instance.id) {
        return Err(Error::msg("the main world's folder is never deleted"));
    }
    let dir = base.for_instance(instance).server;
    if dir.parent() != Some(base.instances_dir().as_path()) {
        return Err(Error::msg(format!("refusing to delete {}", dir.display())));
    }
    if !dir.exists() {
        return Ok(());
    }
    std::fs::remove_dir_all(&dir).map_err(|e| Error::io(&dir, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> Paths {
        let root = std::env::temp_dir().join(format!(
            "mcsm-inst-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let p = Paths::with_data_dir(root);
        p.ensure_dirs().unwrap();
        p
    }

    fn seed_main(p: &Paths) {
        std::fs::write(p.server_file("server.jar"), b"vanilla").unwrap();
        std::fs::write(p.server_file("fabric-server-launch.jar"), b"fabric").unwrap();
        std::fs::create_dir_all(p.server.join("libraries/net")).unwrap();
        std::fs::write(p.server.join("libraries/net/x.jar"), b"lib").unwrap();
        std::fs::write(p.mods.join("wizards.jar"), b"spells").unwrap();
        std::fs::write(p.mod_config.join("wizards.json"), b"{}").unwrap();
        std::fs::write(p.server_file("ops.json"), b"[]").unwrap();
        std::fs::write(
            p.server_file("server.properties"),
            "# keep me\nlevel-name=survival\nmotd=Hi\ngamemode=survival\n",
        )
        .unwrap();
        std::fs::create_dir_all(p.server.join("survival/region")).unwrap();
        std::fs::write(p.server.join("survival/level.dat"), b"dat").unwrap();
    }

    #[tokio::test]
    async fn fresh_hardcore_world_gets_jars_but_no_mods_or_world() {
        let base = tmp("fresh");
        seed_main(&base);
        let inst = Instance::new("hardcore".into(), "Hardcore".into());
        let world = NewWorld {
            hardcore: true,
            seed: " 42 ".into(),
            ..NewWorld::default()
        };
        create(&base, &inst, Some(&base), None, &world, true)
            .await
            .unwrap();

        let p = base.for_instance(&inst);
        assert_eq!(
            std::fs::read(p.server_file("server.jar")).unwrap(),
            b"vanilla"
        );
        assert!(p.server.join("libraries/net/x.jar").is_file());
        assert!(p.mods.is_dir());
        assert_eq!(
            std::fs::read_dir(&p.mods).unwrap().count(),
            0,
            "no mods carried over"
        );
        assert!(!p.server.join("survival").exists(), "no world carried over");
        let props = Properties::parse(
            &std::fs::read_to_string(p.server_file("server.properties")).unwrap(),
        );
        assert_eq!(props.get("level-name"), Some("world"));
        assert_eq!(props.get("hardcore"), Some("true"));
        assert_eq!(props.get("difficulty"), Some("hard"));
        assert_eq!(props.get("level-seed"), Some("42"));
        assert!(std::fs::read_to_string(p.server_file("eula.txt"))
            .unwrap()
            .contains("eula=true"));
        assert!(!base.instances_dir().join(".hardcore.partial").exists());
        // The source is untouched.
        assert!(base.server.join("survival/level.dat").is_file());

        std::fs::remove_dir_all(&base.root).ok();
    }

    #[tokio::test]
    async fn clone_with_mods_and_settings_but_a_new_world() {
        let base = tmp("clone");
        seed_main(&base);
        let inst = Instance::new("wizards-2".into(), "Wizards 2".into());
        let copy = CopyFrom {
            source: base.clone(),
            mods: true,
            settings: true,
            world: false,
        };
        create(
            &base,
            &inst,
            Some(&base),
            Some(&copy),
            &NewWorld::default(),
            false,
        )
        .await
        .unwrap();
        let p = base.for_instance(&inst);
        assert_eq!(
            std::fs::read(p.mods.join("wizards.jar")).unwrap(),
            b"spells"
        );
        assert!(p.mod_config.join("wizards.json").is_file());
        assert!(p.server_file("ops.json").is_file());
        assert!(!p.server.join("survival").exists());
        let text = std::fs::read_to_string(p.server_file("server.properties")).unwrap();
        assert!(text.contains("# keep me"), "comments survive: {text}");
        let props = Properties::parse(&text);
        assert_eq!(props.get("motd"), Some("Hi"));
        assert_eq!(props.get("level-name"), Some("world"));
        assert!(
            !p.server_file("eula.txt").exists(),
            "no EULA without acceptance"
        );

        std::fs::remove_dir_all(&base.root).ok();
    }

    #[tokio::test]
    async fn clone_with_world_keeps_its_level_name() {
        let base = tmp("world");
        seed_main(&base);
        let inst = Instance::new("copy".into(), "Copy".into());
        let copy = CopyFrom {
            source: base.clone(),
            mods: false,
            settings: false,
            world: true,
        };
        create(&base, &inst, None, Some(&copy), &NewWorld::default(), false)
            .await
            .unwrap();
        let p = base.for_instance(&inst);
        assert_eq!(
            std::fs::read(p.server.join("survival/level.dat")).unwrap(),
            b"dat"
        );
        let props = Properties::parse(
            &std::fs::read_to_string(p.server_file("server.properties")).unwrap(),
        );
        assert_eq!(props.get("level-name"), Some("survival"));
        assert!(
            !p.server_file("server.jar").exists(),
            "no jars without a source"
        );

        std::fs::remove_dir_all(&base.root).ok();
    }

    #[tokio::test]
    async fn existing_target_and_the_original_are_refused() {
        let base = tmp("refuse");
        let inst = Instance::new("taken".into(), "Taken".into());
        std::fs::create_dir_all(base.for_instance(&inst).server.join("world")).unwrap();
        let err = create(&base, &inst, None, None, &NewWorld::default(), false).await;
        assert!(err.is_err());
        assert!(
            base.for_instance(&inst).server.join("world").is_dir(),
            "left alone"
        );

        assert!(create(
            &base,
            &Instance::original(),
            None,
            None,
            &NewWorld::default(),
            false
        )
        .await
        .is_err());
        assert!(delete_dir(&base, &Instance::original()).is_err());
        assert!(base.server.is_dir());

        std::fs::remove_dir_all(&base.root).ok();
    }

    #[tokio::test]
    async fn a_failed_copy_leaves_nothing_behind() {
        let base = tmp("fail");
        seed_main(&base);
        // An unreadable source file makes `cp` fail midway.
        let locked = base.mods.join("locked.jar");
        std::fs::write(&locked, b"x").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&locked).is_ok() {
            return; // running as root: permissions are not enforced
        }
        let inst = Instance::new("broken".into(), "Broken".into());
        let copy = CopyFrom {
            source: base.clone(),
            mods: true,
            settings: false,
            world: false,
        };
        let r = create(&base, &inst, None, Some(&copy), &NewWorld::default(), false).await;
        assert!(r.is_err());
        assert!(!base.for_instance(&inst).server.exists());
        assert!(!base.instances_dir().join(".broken.partial").exists());

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(&base.root).ok();
    }

    #[test]
    fn delete_removes_only_the_instance_folder() {
        let base = tmp("delete");
        let inst = Instance::new("gone".into(), "Gone".into());
        let dir = base.for_instance(&inst).server;
        std::fs::create_dir_all(dir.join("world")).unwrap();
        delete_dir(&base, &inst).unwrap();
        assert!(!dir.exists());
        assert!(base.server.is_dir());
        std::fs::remove_dir_all(&base.root).ok();
    }
}
