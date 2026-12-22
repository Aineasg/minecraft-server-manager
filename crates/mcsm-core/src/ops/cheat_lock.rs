//! The no-cheat lock: a one-way switch per world that removes every way the
//! server itself offers to cheat — operator rights, console commands that
//! change the game, remote consoles, and the settings that decide game mode
//! and difficulty.
//!
//! It is enforced twice: once when the lock is set, and again before every
//! start, so a hand edit of `ops.json` or `server.properties` is undone the
//! next time the world runs. The lock lives in `state.toml` *and* in a marker
//! file in the world's folder; either one is enough to keep it on, so deleting
//! it from one place does not lift it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::paths::Paths;
use crate::properties::Properties;
use crate::util::{read_to_string_opt, write_atomic};

/// Marker file in the world's server folder.
pub const MARKER: &str = "no-cheat-lock.json";

/// `server.properties` keys frozen at the values they had when the lock was
/// set: game mode, difficulty, hardcore, and which map the server loads.
pub const FROZEN_KEYS: &[&str] = &[
    "gamemode",
    "force-gamemode",
    "difficulty",
    "hardcore",
    "level-name",
    "level-seed",
    "level-type",
    "generator-settings",
    "op-permission-level",
    "function-permission-level",
];

/// Keys forced to a value: each one is a remote way to run server commands.
pub const FORCED: &[(&str, &str)] = &[
    // RCON is a password-protected remote console with full command access.
    ("enable-rcon", "false"),
    // The server management protocol (1.21.9+) can op players and set game
    // rules over the network.
    ("management-server-enabled", "false"),
];

/// Console commands that cannot change the game: talking, listing players,
/// moderation, saving and stopping. Everything else is refused, including
/// any command a mod adds.
pub const ALLOWED_COMMANDS: &[&str] = &[
    "say",
    "me",
    "msg",
    "tell",
    "w",
    "teammsg",
    "tm",
    "list",
    "help",
    "kick",
    "ban",
    "ban-ip",
    "banlist",
    "pardon",
    "pardon-ip",
    "whitelist",
    "deop",
    "save-all",
    "save-on",
    "save-off",
    "stop",
];

/// A world's lock: when it was set and the frozen settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct CheatLock {
    /// Local time the lock was set, e.g. `2026-11-30_21-04-12`.
    pub since: String,
    /// `server.properties` values of [`FROZEN_KEYS`] at lock time.
    pub frozen: BTreeMap<String, String>,
}

fn marker_path(paths: &Paths) -> PathBuf {
    paths.server.join(MARKER)
}

/// The lock recorded in the world's folder, if any.
#[must_use]
pub fn read_marker(paths: &Paths) -> Option<CheatLock> {
    let text = read_to_string_opt(&marker_path(paths)).ok().flatten()?;
    serde_json::from_str(&text).ok()
}

/// The lock in force for a world: the one in `state.toml`, else the marker.
#[must_use]
pub fn effective(state_lock: Option<&CheatLock>, paths: &Paths) -> Option<CheatLock> {
    state_lock.cloned().or_else(|| read_marker(paths))
}

/// Set the lock: freeze the current settings, write the marker, enforce.
/// The caller makes sure the world's server is stopped.
pub fn lock(paths: &Paths, since: &str) -> Result<CheatLock> {
    if let Some(existing) = read_marker(paths) {
        enforce(paths, &existing)?;
        return Ok(existing);
    }
    let props = read_props(paths)?;
    // A key not in the file yet runs at the server's default, so that is
    // what gets frozen; otherwise a later hand edit adding it would stick.
    let frozen = FROZEN_KEYS
        .iter()
        .map(|k| {
            let value = props.get(k).unwrap_or_else(|| server_default(k));
            ((*k).to_string(), value.to_string())
        })
        .collect();
    let lock = CheatLock {
        since: since.to_string(),
        frozen,
    };
    enforce(paths, &lock)?;
    Ok(lock)
}

/// Make the world's files match the lock. Returns what had to be undone, for
/// the console. Safe to call on every start.
pub fn enforce(paths: &Paths, lock: &CheatLock) -> Result<Vec<String>> {
    let mut undone = Vec::new();
    // A record that lacks some frozen key (set before every key was frozen)
    // freezes it at the server default: what the server ran with then.
    let mut lock = lock.clone();
    for key in FROZEN_KEYS {
        lock.frozen
            .entry((*key).to_string())
            .or_insert_with(|| server_default(key).to_string());
    }
    let lock = &lock;

    // Operators: nobody.
    let ops = paths.server_file("ops.json");
    let current = read_to_string_opt(&ops)?.unwrap_or_default();
    let has_ops = serde_json::from_str::<Vec<serde_json::Value>>(&current)
        .map(|v| !v.is_empty())
        .unwrap_or(!current.trim().is_empty());
    if has_ops {
        undone.push("removed every operator from ops.json".to_string());
    }
    if has_ops || !ops.exists() {
        write_atomic(&ops, b"[]\n")?;
    }

    // Settings: frozen ones back to their locked values, remote consoles off.
    let mut props = read_props(paths)?;
    let mut changed = false;
    for (key, value) in &lock.frozen {
        if props.get(key) != Some(value.as_str()) {
            undone.push(format!("{key} set back to {value}"));
            props.set(key, value);
            changed = true;
        }
    }
    for (key, value) in FORCED {
        if props.get(key).is_some_and(|v| v != *value) {
            undone.push(format!("{key} turned off"));
            props.set(key, value);
            changed = true;
        }
    }
    if changed {
        write_atomic(
            &paths.server_file("server.properties"),
            props.render().as_bytes(),
        )?;
    }

    // Marker last: it records a lock whose files already match.
    let marker = marker_path(paths);
    let text = serde_json::to_string_pretty(lock).map_err(|e| Error::msg(e.to_string()))?;
    if read_to_string_opt(&marker)?.as_deref() != Some(text.as_str()) {
        write_atomic(&marker, text.as_bytes())?;
    }
    Ok(undone)
}

/// The vanilla dedicated server's default for each of [`FROZEN_KEYS`].
fn server_default(key: &str) -> &'static str {
    match key {
        "gamemode" => "survival",
        "difficulty" => "easy",
        "level-name" => "world",
        "level-type" => "minecraft:normal",
        "generator-settings" => "{}",
        "op-permission-level" => "4",
        "function-permission-level" => "2",
        "force-gamemode" | "hardcore" => "false",
        _ => "",
    }
}

fn read_props(paths: &Paths) -> Result<Properties> {
    Ok(Properties::parse(
        &read_to_string_opt(&paths.server_file("server.properties"))?.unwrap_or_default(),
    ))
}

/// Whether a console line may be sent to a locked world's server.
#[must_use]
pub fn command_allowed(line: &str) -> bool {
    // The server runs every line it reads: `say hi\ngive …` is two commands.
    if line.contains(['\n', '\r']) {
        return false;
    }
    let word = line
        .trim()
        .trim_start_matches('/')
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    // `minecraft:say` is the same command as `say`.
    let word = word.strip_prefix("minecraft:").unwrap_or(&word);
    ALLOWED_COMMANDS.contains(&word)
}

/// Whether the Properties page must not edit `key` on a locked world.
#[must_use]
pub fn is_locked_key(key: &str) -> bool {
    FROZEN_KEYS.contains(&key)
        || FORCED.iter().any(|(k, _)| *k == key)
        || key.starts_with("rcon.")
        || key.starts_with("management-server")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> Paths {
        let root = std::env::temp_dir().join(format!(
            "mcsm-lock-{}-{}",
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

    const PROPS: &str = "# comment\ngamemode=survival\nforce-gamemode=true\ndifficulty=hard\n\
hardcore=false\nlevel-name=world\nenable-rcon=true\nrcon.password=x\n\
management-server-enabled=true\nmotd=Hi\n";

    #[test]
    fn locking_clears_ops_turns_off_remote_consoles_and_freezes_settings() {
        let p = tmp();
        std::fs::write(p.server_file("server.properties"), PROPS).unwrap();
        std::fs::write(
            p.server_file("ops.json"),
            r#"[{"uuid":"u","name":"Me","level":4,"bypassesPlayerLimit":false}]"#,
        )
        .unwrap();

        let lock = lock(&p, "2026-11-30_21-00-00").unwrap();
        assert_eq!(lock.frozen["gamemode"], "survival");
        assert_eq!(lock.frozen["difficulty"], "hard");
        assert_eq!(
            std::fs::read_to_string(p.server_file("ops.json"))
                .unwrap()
                .trim(),
            "[]"
        );
        let text = std::fs::read_to_string(p.server_file("server.properties")).unwrap();
        let props = Properties::parse(&text);
        assert_eq!(props.get("enable-rcon"), Some("false"));
        assert_eq!(props.get("management-server-enabled"), Some("false"));
        assert_eq!(
            props.get("motd"),
            Some("Hi"),
            "unrelated settings untouched"
        );
        assert!(text.contains("# comment"));
        assert_eq!(read_marker(&p), Some(lock.clone()));

        // Hand edits after locking are undone on the next enforce (= next start).
        std::fs::write(
            p.server_file("server.properties"),
            text.replace("gamemode=survival", "gamemode=creative")
                .replace("enable-rcon=false", "enable-rcon=true"),
        )
        .unwrap();
        std::fs::write(p.server_file("ops.json"), r#"[{"name":"Me"}]"#).unwrap();
        let undone = enforce(&p, &lock).unwrap();
        assert_eq!(undone.len(), 3, "{undone:?}");
        let props = Properties::parse(
            &std::fs::read_to_string(p.server_file("server.properties")).unwrap(),
        );
        assert_eq!(props.get("gamemode"), Some("survival"));
        assert_eq!(props.get("enable-rcon"), Some("false"));
        assert_eq!(
            std::fs::read_to_string(p.server_file("ops.json"))
                .unwrap()
                .trim(),
            "[]"
        );

        // Nothing to undo: nothing reported, nothing rewritten.
        assert!(enforce(&p, &lock).unwrap().is_empty());
        std::fs::remove_dir_all(&p.root).ok();
    }

    /// Locking before the first start (no server.properties yet) must still
    /// freeze every key, or adding one by hand later would stick.
    #[test]
    fn keys_missing_at_lock_time_are_frozen_at_the_defaults() {
        let p = tmp();
        let lock = lock(&p, "t").unwrap();
        assert_eq!(lock.frozen.len(), FROZEN_KEYS.len());
        assert_eq!(lock.frozen["gamemode"], "survival");
        std::fs::write(
            p.server_file("server.properties"),
            "gamemode=creative\nlevel-name=other\n",
        )
        .unwrap();
        enforce(&p, &lock).unwrap();
        let props = Properties::parse(
            &std::fs::read_to_string(p.server_file("server.properties")).unwrap(),
        );
        assert_eq!(props.get("gamemode"), Some("survival"));
        assert_eq!(props.get("level-name"), Some("world"));
        std::fs::remove_dir_all(&p.root).ok();
    }

    #[test]
    fn the_marker_keeps_the_lock_when_state_forgets_it() {
        let p = tmp();
        std::fs::write(p.server_file("server.properties"), PROPS).unwrap();
        let lock = lock(&p, "t").unwrap();
        assert_eq!(effective(None, &p), Some(lock.clone()));
        // Locking again keeps the original frozen values.
        std::fs::write(p.server_file("server.properties"), "gamemode=creative\n").unwrap();
        assert_eq!(super::lock(&p, "later").unwrap(), lock);

        // A record missing keys still freezes them, at the defaults.
        let thin = CheatLock {
            since: "old".into(),
            frozen: BTreeMap::new(),
        };
        std::fs::write(p.server_file("server.properties"), "gamemode=creative\n").unwrap();
        enforce(&p, &thin).unwrap();
        let props = Properties::parse(
            &std::fs::read_to_string(p.server_file("server.properties")).unwrap(),
        );
        assert_eq!(props.get("gamemode"), Some("survival"));
        assert_eq!(read_marker(&p).unwrap().frozen.len(), FROZEN_KEYS.len());
        std::fs::remove_dir_all(&p.root).ok();
    }

    #[test]
    fn only_harmless_console_commands_pass() {
        for ok in [
            "say hi",
            "/say hi",
            "list",
            "whitelist add Steve",
            "kick Steve",
            "ban Steve",
            "pardon Steve",
            "save-all flush",
            "stop",
            "minecraft:say x",
            "MSG Steve hi",
        ] {
            assert!(command_allowed(ok), "{ok}");
        }
        for cheat in [
            "give Me diamond 64",
            "/gamemode creative Me",
            "op Me",
            "tp Me 0 100 0",
            "time set day",
            "weather clear",
            "effect give Me regeneration",
            "enchant Me sharpness 5",
            "xp add Me 100 levels",
            "gamerule keepInventory true",
            "difficulty peaceful",
            "summon villager",
            "setblock ~ ~ ~ diamond_block",
            "fill 0 0 0 1 1 1 air",
            "kill @e",
            "locate structure village",
            "seed",
            "datapack enable x",
            "reload",
            "function x:y",
            "execute as Me run give Me diamond",
            "attribute Me max_health base set 100",
            "item replace entity Me hotbar.0 with diamond",
            "loot give Me loot x",
            "clone 0 0 0 1 1 1 2 2 2",
            "spreadplayers 0 0 1 1 false Me",
            "player Steve spawn",
            "say hi\ngive Me diamond 64",
            "say hi\rgive Me diamond 64",
            "",
        ] {
            assert!(!command_allowed(cheat), "{cheat:?}");
        }
    }

    #[test]
    fn remote_console_keys_and_frozen_keys_are_locked_on_the_form() {
        for k in [
            "gamemode",
            "enable-rcon",
            "rcon.password",
            "management-server-port",
            "level-name",
        ] {
            assert!(is_locked_key(k), "{k}");
        }
        for k in ["motd", "max-players", "view-distance", "white-list"] {
            assert!(!is_locked_key(k), "{k}");
        }
    }
}
