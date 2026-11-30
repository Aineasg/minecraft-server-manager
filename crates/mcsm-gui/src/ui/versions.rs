//! The Minecraft and Fabric version lists, loaded once from Fabric meta and
//! shared by the version pickers.

use mcsm_core::net::fabric::{self, GameVersion};
use mcsm_core::net::Http;
use relm4::gtk;

#[derive(Debug, Clone)]
pub struct Meta {
    /// Every Minecraft version Fabric supports, newest first.
    pub game: Vec<GameVersion>,
    /// Stable Fabric loader versions, newest first.
    pub loaders: Vec<String>,
    pub installer: String,
}

impl Meta {
    /// Versions to offer: releases, plus snapshots when asked for.
    #[must_use]
    pub fn choices(&self, snapshots: bool) -> Vec<String> {
        self.game
            .iter()
            .filter(|v| snapshots || v.stable)
            .map(|v| v.version.clone())
            .collect()
    }

    /// Every version id newest first, for older/newer comparisons.
    #[must_use]
    pub fn order(&self) -> Vec<String> {
        self.game.iter().map(|v| v.version.clone()).collect()
    }
}

pub async fn load_meta(http: &Http) -> Result<Meta, String> {
    let game = fabric::game_versions(http)
        .await
        .map_err(|e| e.to_string())?;
    let loaders = fabric::loader_versions(http)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|l| l.stable)
        .map(|l| l.version)
        .collect();
    let installer = fabric::latest_stable_installer(http)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Meta {
        game,
        loaders,
        installer,
    })
}

pub fn string_list<S: AsRef<str>>(items: &[S]) -> gtk::StringList {
    let list = gtk::StringList::new(&[]);
    for item in items {
        list.append(item.as_ref());
    }
    list
}
