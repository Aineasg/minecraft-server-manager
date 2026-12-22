<div align="center">

<img src="packaging/icons/128.png" alt="" width="96" height="96">

# 🐧 Linux Minecraft Server Manager

[![CI](https://github.com/Aineasg/minecraft-server-manager/actions/workflows/ci.yml/badge.svg)](https://github.com/Aineasg/minecraft-server-manager/actions/workflows/ci.yml)
[![Licence: AGPL-3.0-or-later](https://img.shields.io/badge/licence-AGPL--3.0--or--later-blue.svg)](LICENSE)

</div>

Are you sick of searching for hours for a Linux Minecraft server manager, only to
find complex Docker setups or fragile Python scripts? **Me too.**

I wanted something simple: an intuitive GUI to manage my world, auto-install
mods, handle updates, and keep backups so I never lose progress. No more
difficult configs. No more waiting 30 seconds for a modded world to load.

**You've found it.**

<div align="center">
  <img src="docs/screenshots/worlds.png" alt="The Worlds page: several worlds side by side, each with its own Minecraft version, mods and settings" width="900">
</div>

## ⚡ Why Rust?

This tool is built in **Rust** for maximum performance and memory safety.

- **Speed:** Load worlds with 300+ mods in **5 seconds**, not 30.
- **Simplicity:** No bloated dependencies. One command and the window opens.
- **Reliability:** You set one memory number; the kernel enforces it. No more
  random out-of-memory crashes taking the world down with them.

## 🚀 How to Run

It's as simple as it gets. Clone the repo and run:

```bash
git clone https://github.com/Aineasg/minecraft-server-manager
cd minecraft-server-manager
./install.sh
```

That's it. It grabs the build and runtime dependencies with your package manager
(asks for `sudo` once, just for that), compiles a release binary, and drops it
plus a menu entry into `~/.local`. Then launch **Minecraft Server Manager** from
your app menu.

Run it as yourself, **not** `sudo ./install.sh` — everything is per-user, so a
root run would install into `/root` where your desktop never looks, and leave a
root-owned `target/` behind that breaks later builds. The script now refuses to
run as root for exactly that reason.

No hidden config files, no daemon to set up. `./install.sh --uninstall` removes
everything — your worlds and settings are never touched.

**What you'll need:** the script pulls in GTK 4 + libadwaita for you. You also
want a JRE (**Java 21+** for modern Minecraft), `tar` with `--zstd` plus the
`zstd` binary, and `systemd --user` for the hard memory cap (without it the
server still runs, the ceiling just becomes a suggestion). **rclone 1.72+** if
you want cloud backups (the Cloud page tells you if it is missing).

On Arch you can also build a proper package: `cd packaging && makepkg -si`.
Just want to try it without installing anything? `cargo run --release -p mcsm-gui`.

## 🎮 What it does

- **Dashboard** — start/stop/restart, a live console you can type commands into,
  a real-time memory meter for the whole process tree, and auto-restart (which
  stays out of the way after an out-of-memory kill).
- **Worlds** — keep several worlds side by side (say *Wizards*, a plain
  survival and a hardcore run), each with its own mods, configs, player lists
  and backups, and its **own Minecraft version** — 26.3 for one, 1.18.2 for
  another. Create one empty or as a copy of another (mods, settings, and
  optionally the map itself), pick game mode, hardcore, difficulty, seed and
  version. Changing a world's version later shows first what happens to each
  mod, backs everything up, moves every mod to its build for the new version
  and turns off the ones that have none; going to an older version starts a
  fresh map and keeps the old one. The Dashboard picks which world Start runs.
  No more deleting a world to try a different modpack.
- **No-cheat lock** — a one-time, one-way switch per world for when you know
  you'd reach for `/give` once things get hard. After a clear warning it removes
  every operator and blocks making new ones, lets only chat, list, kick, ban,
  whitelist, save and stop through the console, freezes game mode, difficulty,
  hardcore, the seed and the map, and turns off RCON and the management API.
  Hand edits are undone before every start, and a copy of a locked map stays
  locked. It cannot be turned off in the app.
- **Every per-world page** (Mods, Properties, Player access, Backups, Cloud)
  opens on the list of worlds; click one to manage just that world.
- **Mods** — search Modrinth for server-side Fabric mods that match your version,
  install them with their dependencies pulled in automatically, enable/disable
  without deleting, and remove with undo. Updates can be checked when the page
  opens or applied automatically before every start; stable releases only by
  default, never a downgrade, never a client-only build. `mods/` is archived
  before every batch of updates, so one click rolls it back, and any mod can be
  pinned to its current version. Jars you dropped in by hand are recognised too.
- **Properties** — a proper form for `server.properties` that keeps your comments
  and ordering, a raw section for anything exotic, and a **World (level.dat)**
  group that flips **hardcore**, difficulty, and difficulty-lock on a world
  that's *already* generated.
- **Player access** — ops, whitelist, and bans. Applied live as console commands
  while the server runs, written to JSON when it's stopped.
- **Backups** — `tar --zstd` snapshots of the world and, when they change, the
  mods folder, on a schedule with a retention count, plus one-click restore and
  delete. A running server gets a `save-all` flush first. They land in your
  **Documents** folder by default, so deleting the app never costs you a world.
- **Cloud** — sign in to your mega.nz account (2FA supported) inside the app
  and every backup — world and mods — is uploaded too. MEGA keeps the newest
  3 of each; restore or delete straight from the list, cancel a transfer
  mid-way, and upload on a schedule of its own instead of after every backup. The app only ever
  touches one `Minecraft Server Manager` folder on MEGA and never stores your
  password, just a session you can revoke from MEGA's settings.
- **Settings** — what every world shares: the memory budget and GC flags, your
  Java, the EULA, the backup folder. The Dashboard refuses to start a world
  whose Minecraft version needs a newer Java than the one configured, and says
  which.

## 🆕 What's new

- **🌍 Many worlds, one app.** Each world has its own Minecraft version, mods,
  settings, player lists and backups. Start one empty or as a copy of another. An
  existing server simply becomes "Main world".
- **🔀 Change a world's Minecraft version.** You see first what happens to each
  mod. Everything is backed up, and mods without a build for that version are
  turned off, not deleted. Going to an older version keeps the old map.
- **🚫 No-cheat lock.** A one-way switch per world that removes operators and
  freezes the rules.
- **⬆️ Safer mod updates.** Automatic if you want them, stable releases only by
  default, with pinning, a dependency check first and one-click rollback.
- **⏳ One job at a time per world.** Pages wait while a world is being backed up,
  restored or updated.
- **🗑️ The Files page is gone.** The folder button at the top opens the files in
  your file manager.
- **☁️ MEGA cloud backups.** A new **Cloud** page signs in to your mega.nz account
  (2FA supported) through rclone.
  - Every world and mods backup is uploaded automatically, either after each
    backup or on its own interval.
  - MEGA keeps the newest 3 of each kind.
  - Restore, delete or cancel a transfer from the list.
  - Only one `Minecraft Server Manager` folder on MEGA is ever touched.
  - Your password is never stored, only a revocable session. Your own rclone
    setup is never read.
- **🧩 Mods backups.** The mods folder is archived next to the world whenever it
  changes. Each kind has its own retention. Restores use the same safe
  stash-and-rollback as worlds.
- **🔒 Security and reliability.**
  - Dependencies updated (zip 9, tokio, rustls), clearing 8 RustSec advisories.
    CI now runs `cargo audit`.
  - The MEGA session is better protected: its config is written atomically (never through a symlink), and a sign-in
    interrupted by a crash never leaves your password behind.
  - `url` and `rustix` updated for two newer RustSec advisories.
  - Backups, mods, install and cloud handle untrusted input more strictly.
  - Fixed a pipe stall and the order in which old backups are pruned.
- **🛠️ Smoother day to day.**
  - Mod search also shows matches that have no build for your version yet.
  - Pinned dependencies must fit your Minecraft version.
  - Auto-restart no longer retries a server that failed to start.
  - Player and mod names containing `&` or `<` display correctly.
- **📦 Installer.**
  - `install.sh` refuses to run as root and honours `CARGO_TARGET_DIR`.
  - It installs Rust through rustup when the system Rust is older than 1.88,
    the new minimum.

## 📸 A look around

<table>
<tr>
<td width="50%"><img src="docs/screenshots/dashboard.png" alt="Dashboard"><br><sub><b>Dashboard</b> — pick a world, start it, use its console</sub></td>
<td width="50%"><img src="docs/screenshots/mods.png" alt="Mods page"><br><sub><b>Mods</b> — per world, with updates and one-click rollback</sub></td>
</tr>
<tr>
<td width="50%"><img src="docs/screenshots/properties.png" alt="Properties page"><br><sub><b>Properties</b> — a typed <code>server.properties</code> form plus level.dat toggles</sub></td>
<td width="50%"><img src="docs/screenshots/player-access.png" alt="Player access page"><br><sub><b>Player access</b> — ops, whitelist and bans, applied live</sub></td>
</tr>
<tr>
<td width="50%"><img src="docs/screenshots/backups.png" alt="Backups page"><br><sub><b>Backups</b> — scheduled snapshots with retention, one-click restore</sub></td>
<td width="50%"><img src="docs/screenshots/settings.png" alt="Settings page"><br><sub><b>Settings</b> — shared by every world: memory ceiling, Java, EULA</sub></td>
</tr>
</table>

<sub>The worlds, mods and players in these pictures are examples.</sub>

## 📁 Where your stuff lives

Everything sits in **one folder**:

- run from a cloned repo → it's `./data/` inside the checkout
- installed → it's `~/.local/share/MinecraftServerManager/`
- or set `MCSM_ROOT=/some/path` to put it wherever you like

```
<root>/
├── state.toml            your settings (plain text, editable by hand)
├── server/               "Main world": jars, world, mods/, config/, ops.json, …
│   └── logs/             the server's own logs, written by Java
├── instances/<world>/    every other world, laid out the same way
├── cache/                downloaded jars, reused across reinstalls
├── cloud/                rclone config (MEGA session only, 0600), cache, mods fingerprint
└── logs/                 reserved for an app log; nothing writes here yet
```

Backups are the exception — they go to
`~/Documents/Minecraft Server Manager Backups/` so a deleted app folder never
takes a world with it. Change that in **Settings → Backups**.

### First run

1. **Worlds** → open "Main world" → pick a Minecraft version → **Check** → **Install**.
2. **Settings** → accept the Minecraft EULA.
3. Set the memory ceiling if 9 GiB isn't right for your machine.
4. **Dashboard** → **Start**.

Run `MCSM_LOG=debug mcsm` if you want verbose logs.

## 🧵 Current support & roadmap

- ✅ **Fabric** (fully supported)

**Want Purpur, Spigot, or Paper?** I play daily, so this gets regular updates
based on real use. If you need another loader,
[open an issue](https://github.com/Aineasg/minecraft-server-manager/issues) and
ask — I'll add it.

## 🛠️ Hacking on it

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace          # unit tests, no network
```

`crates/mcsm-core` is all the logic with no GTK anywhere in it; `crates/mcsm-gui`
is a thin Relm4 layer, one module per page. [`DESIGN.md`](DESIGN.md) explains why
things are the way they are; [`CONTRIBUTING.md`](CONTRIBUTING.md) has the rest.

## 📜 Licence

[GNU Affero General Public License v3.0 or later](LICENSE). Free software, **no
warranty**. If you hand out a modified version — or run one as a network service
for other people — your changes have to be AGPL too.

---

*Built by Aineasg for Linux users who value their time.*
