# Design

Decisions and structure for the Minecraft Server Manager. Written to be read
alongside the code, not instead of it.

## Goals

- **One folder.** Source, build output, and all runtime data under a single
  directory. Deleting it is a complete uninstall. Nothing in `~/.config`,
  `~/.cache`, `dconf`, or `~/.local`. The GTK toolkit's own shared caches are
  the one thing outside our control and are shared with every other GTK app.
- **Native.** GTK4 + libadwaita, so it fits a GNOME/KDE desktop. Rust, single
  binary.
- **Self-contained runtime.** No panel, no web server, no daemon. The app is
  the UI and the supervisor.
- **Hard memory ceiling.** App + JVM + world must fit in a user-set limit
  (default 9 GiB), enforced by the kernel, not hoped for.
- **Human-editable code and config.** `state.toml` and `server.properties` are
  meant to be opened in an editor; the code is split into small, focused,
  tested modules.

## Crate split

| crate | contains | tested |
|---|---|---|
| `mcsm-core` | paths, `state.toml`, `server.properties` round-trip, memory-budget math, access-file models, Fabric/Mojang/Modrinth HTTP clients, jar hashing + `fabric.mod.json` reading, install/mods/backup/server-process operations | unit-tested, no network |
| `mcsm-gui` | `main.rs`, a `Context` shared by every page, and one Relm4 component per page | logic lives in core; only pure helpers are tested here |

`mcsm-core` has no GTK dependency, so its tests run in milliseconds and the
logic can be reasoned about without a display.

## Directory layout (`mcsm_core::paths::Paths`)

`Paths` is the single source of truth. Root resolution order:

1. `$MCSM_ROOT` if set (created if missing) — used directly as the data dir.
2. **Portable mode** — the *executable itself* is in a checkout: it sits under a
   `target/` build directory with a `Cargo.toml` mentioning `mcsm` above it, or a
   `.mcsm-root` marker file sits beside it (or in a parent). → `<repo>/data/`.
   The working directory is deliberately **not** consulted, so an installed
   binary launched from inside a clone still resolves to the installed root, not
   the clone.
3. **Installed mode** — none of the above, so the binary lives in `~/.local/bin`
   or `/usr/bin` → `~/.local/share/MinecraftServerManager/` (`$XDG_DATA_HOME`).
   Still one self-contained folder, just not next to the binary.
4. The directory containing the executable (last resort).

In portable mode runtime state is nested in `<root>/data/` so it stays out of
the source tree; in every other case it sits directly in the resolved directory
(`paths.data == paths.root`). `Paths::with_root` builds the first layout,
`Paths::with_data_dir` the second.

`<data>/logs/` is created but **currently unused**: the app itself logs to
stderr (`MCSM_LOG=debug`), and the server's own rolling logs are written by the
JVM into `<data>/server/logs/`, that being its working directory. The directory
is reserved so the layout does not shift if app file-logging is added.

`./data/` is git-ignored but it is **live user data** — a Minecraft world plus
the server jars, mods and `state.toml`. Nothing in the tooling and no one
working in this repo should ever `rm -rf data`, `git clean -fdx`, or bulk-
overwrite it. A clean-slate run goes to a throwaway root
(`MCSM_ROOT="$(mktemp -d)"`), never by clearing `data/`. See `CONTRIBUTING.md`.

**Backups are the one thing that leaves the folder.** `state.backup_dir` (an
`Option`, pinned to the resolved default on first run so it is never forgotten)
points at `~/Documents/Minecraft Server Manager Backups/` by default — chosen so
that deleting or moving the app folder never loses a world. It is editable in
Settings and falls back to `<data>/backups` when there is no `~/Documents`.

## Packaging & install

`install.sh` (repo root, POSIX `sh`) detects Arch / Debian / Fedora from
`/etc/os-release`, installs the build + runtime dependencies via the native
package manager (`sudo` only for that step), installs the Rust toolchain via
`rustup` if `cargo` is absent, `cargo build --release`, then drops the binary,
`.desktop` and hicolor icons into `~/.local`. `--uninstall` reverses it and
never touches `<root>`. `packaging/PKGBUILD` is the AUR-style equivalent
installing under `/usr`.

reqwest is pinned to `native-tls` (system OpenSSL) rather than the default
rustls + aws-lc-rs stack, so the build needs only a C compiler + `libssl` — no
`cmake`/`clang` — which keeps the dependency list short on every distro.

## Instances (`mcsm_core::instance`, `mcsm_core::ops::instance`)

Each world is an `Instance` in `state.toml` (`[[instances]]`, plus
`active_instance`): an id, a display name, a server directory, its own
Minecraft/Fabric versions and a mod-update policy. The first instance is the
original layout, `<data>/server`, and keeps the top level of the backup folder
and of the MEGA folder, so archives made before instances existed stay valid.
Every other instance lives in `<data>/instances/<id>/` and gets an `<id>`
subfolder in both places — two worlds both named `world` can then never restore
over, prune, or upload into each other. `Paths::for_instance` is the one place
those paths are built; the GUI's `Context::paths()` re-resolves them from the
active instance on every call. Schema 1 files are migrated in place (versions
move into the original instance) after a copy is saved as
`state.toml.schema-1.bak`. Ids are validated on load, so a hand-edited entry
cannot point outside the manager's folder.

Every per-world page (Mods, Properties, Player access, Backups, Cloud) keeps
its own selected world and builds paths with `Context::paths_for`; only the
Dashboard and the automatic backup/upload timers act on the active world, the
one Start runs. "Running" is per world (`Context::world_running`): only the
active world can be, so console commands are routed to the server only for
it, and every other world can be edited, backed up or restored freely.

**Version change** (`ops::version`). Each world has its own versions and
`java_min` (Mojang's `javaVersion.majorVersion`, checked against
`java -version` before Start). Changing version: archive world and mods,
install the new server jars, then move each enabled mod to its build for the
new version — a release if there is one, else any channel — via
`version_files/update` with the *new* `game_versions` (the newer-than-installed
rule does not apply here: going down a version is the point). Mods with no
build, or only a client-only one, are disabled, not deleted. Going to an
older version with an existing map renames the map folders to
`<level>-<old version>` by default so a fresh one is generated. A new world on
a different version than its template runs the same path without the backup.

**No-cheat lock** (`ops::cheat_lock`). One-way per world. Recorded in the
instance *and* in `<server>/no-cheat-lock.json`; either keeps it on. Setting it
snapshots the `server.properties` keys that decide game mode, difficulty,
hardcore and the map (`FROZEN_KEYS`), forces `enable-rcon` and
`management-server-enabled` off, and empties `ops.json`. `enforce` re-applies
all of that before every start, so hand edits never take effect. The console
(typed commands and those the Player access page sends) passes only
`ALLOWED_COMMANDS` — an allow-list, so commands added by mods are refused too.
Copying a locked world *with its map* copies the lock. Mods are out of scope.

One server runs at a time, under the same scope unit as before; switching,
deleting and copying a running world are refused. A new instance is assembled
in `instances/.<id>.partial` and renamed into place only when every copy
succeeded. Server jars, `libraries/` and `versions/` are copied from an
instance on the same versions, so a copy starts offline. Deleting archives the
world and mods into the instance's backup folder first; the original
`server/` directory is never deleted.

## Server process supervision (`mcsm_core::ops::server`)

The JVM is launched as:

```
systemd-run --user --scope --unit=mcsm-server.scope \
  -p MemoryMax=<>M -p MemoryHigh=<>M -p MemorySwapMax=0 \
  --collect --quiet --working-directory=<data/server> \
  -- <java> <jvm args> -jar fabric-server-launch.jar nogui
```

- **Fixed unit name** so a JVM that outlived a crashed GUI can always be found
  (`scope_active`) and re-attached to or stopped, instead of starting a second
  JVM on the same world.
- `--scope` (not a service) keeps stdio wired to us for the console pane;
  `--collect` lets a failed scope be reused; `--quiet` keeps systemd chatter
  out of the log.
- **Log backpressure:** a reader task merges stdout+stderr and flushes batched
  lines on a 60 ms timer, capped at 500 lines per batch, so a modded startup
  spew cannot lock the UI.
- **Memory:** a 1 Hz task reads the scope's cgroup `memory.current` /
  `memory.peak` — one file read for the whole process tree, no `/proc` RSS
  summing.
- **OOM:** on exit the scope's `memory.events` `oom_kill` counter is checked.
  Auto-restart never runs after an OOM kill (that is a loop); the UI tells the
  user to lower the heap or drop mods.
- **No systemd:** falls back to a direct `java` child with no hard cap and a
  visible warning. The rest of the supervision is unchanged.

The module only *reports* via `ServerEvent`; restart policy lives in the
Dashboard page.

## Memory budget (`mcsm_core::memory`)

One ceiling in, concrete limits out. Encodes `JVM RSS ≈ Xmx × 1.25 + 512 MiB`
(metaspace, code cache, ~50-100 thread stacks, Netty direct buffers). `-Xmx` is
sized so projected RSS stays under `MemoryHigh`; the slider maximum keeps it
under `MemoryMax`. `-Xms` is set below `-Xmx` on purpose — with no
`AlwaysPreTouch` there is nothing to gain from committing the whole heap up
front, and a smaller initial commit is safer under the cap.

## `server.properties` (`mcsm_core::properties`)

Parsed into an ordered list of lines; only the value span of changed keys is
rewritten, every other line is reproduced byte-for-byte. Handles the real Java
`.properties` rules: `=` and `:` separators with surrounding whitespace,
backslash escapes, `\uXXXX` for non-Latin-1 (so a `§` colour code in the MOTD
survives a round trip), `#`/`!` comments. Line continuations are the one
unsupported feature — `server.properties` never uses them.

`properties_catalog` is a static table (key, label, type, range, default, help)
the GUI turns into a typed form. Keys not in the catalogue still round-trip;
the GUI shows them as plain text fields in an "Other" group.
`properties_catalog::restart_required(key)` marks the handful of keys the server
only reads at launch (ports, `online-mode`, `level-*`, RCON/query); the form
tags those rows. Everything else is re-applied by the dedicated server on every
start, so no `server.properties` change ever needs a world reset.

## World settings in `level.dat` (`mcsm_core::ops::level_dat`)

`hardcore`, `Difficulty` and `DifficultyLocked` live in the world's `level.dat`
(gzip-compressed NBT), not `server.properties` — `server.properties` only seeds
them at world creation. This module gunzips `level.dat`, patches those three
bytes in the `Data` compound via `fastnbt`, re-gzips, backs up the old file to
`level.dat.bak` and atomically writes. The Properties page exposes them as a
"World (level.dat)" group, disabled while the server runs (it holds the file
open and rewrites it on autosave).

## Player access (`mcsm_core::access` + GUI routing)

When the server is **running**, add/remove on the Player access page issues the
matching console command (`op`/`deop`/`whitelist add`/`whitelist remove`/`ban`/
`pardon`/`ban-ip`/`pardon-ip`) — routed to the Dashboard's stdin like backups —
so it takes effect immediately, then the JSON the server rewrote is re-read.
When **stopped**, the JSON is edited directly with an offline-mode UUID.
Running-state is checked per action via `scope_active()`.

## Mods (`mcsm_core::net::modrinth`, `mcsm_core::ops::mods`)

- **Search:** `GET /v2/search` with facets `project_type:mod`,
  `categories:fabric`, `versions:<mc>`, and `server_side:required|optional` to
  keep client-only mods out.
- **Dependencies:** a breadth-first walk with a visited-set (cycles and
  diamonds terminate). `required` is resolved recursively, `incompatible` is
  recorded for the caller to check against installed mods, `optional` is
  offered but not added, `embedded` is ignored.
- **Local jars:** identified by SHA-512 via `POST /v2/version_files`, so mods
  dropped in by hand still get enable/disable/update.
- **Updates:** one bulk `POST /v2/version_files/update` for the whole `mods/`
  directory, filtered by the instance's channel (`version_types`). The endpoint
  returns the newest build *in the allowed channels*, not "newer than yours", so
  an offer is kept only if it was published after the installed jar's own
  version (`POST /v2/version_files`) — otherwise a beta install on the release
  channel would be "updated" to an older release. Client-only builds
  (`environment`) and pinned projects are dropped. "Update all" and the
  before-start mode archive `mods/` first and record it for one-click rollback;
  required dependencies of new versions are installed unless their project is
  already present. Disabled mods are skipped and stay disabled. Mods change only
  while the server is stopped.
- **Remove:** jars move to `<server>/removed-mods/` (newest 20 kept) for Undo.
- **Enable/disable:** rename `foo.jar` ⇄ `foo.jar.disabled`.

## Install (`mcsm_core::ops::install`)

No Fabric installer jar. `meta.fabricmc.net/v2/versions/loader/<mc>/<loader>/<installer>/server/jar`
returns a ready-to-run launcher jar; the vanilla server jar comes from the
Mojang piston manifest and is SHA-1 verified. Both are cached by name under
`data/cache/` and copied into `data/server/`.

## Backups (`mcsm_core::ops::backup`)

`tar --zstd` of the `<level-name>` directory (plus `_nether` / `_the_end`
siblings if a setup keeps them separate). Restore moves the live world aside to
`<name>.pre-restore` first, and refuses to run while the server scope is active.

Two things restore/create refuse rather than do:

- **Level-name mismatch.** `restore` lists the archive (`tar -tf`) and checks its
  top-level directory against the current `level-name` before moving anything.
  Unpacking a `myworld/` archive while `level-name` is `world` would stash the
  live world, write a directory the server never reads, and let it generate a
  fresh empty world — a silent loss that looks like success.
- **Name collisions.** Archive names are second-resolution, so a manual backup
  and the auto timer firing in the same second would land on one filename;
  `create` errors instead of overwriting an archive.

Creating a backup (manual button or the auto timer) is routed through the
Dashboard's live server handle: if the server is running it sends `save-all
flush` and waits ~2 s before archiving, so the snapshot is consistent without a
`save-off`. Archives are named `<auto-?>world-YYYY-MM-DD_HH-MM-SS.tar.zst` in
the machine's **local** time (`util::local_timestamp`, read via coreutils
`date` with a pure-UTC fallback), so a user can match a file to when they took
it at a glance. Automatic backups get the `auto-world-…` prefix; `prune_auto`
keeps the newest N of those (configurable: 3/5/10/25/50/all) and never touches
a manual `world-…` archive. The timer lives on the Backups page and only runs
while the app is open — it is not a background daemon.

**Mods archives.** `mods-…`/`auto-mods-…` hold the whole `mods/` directory
(enabled and `.disabled` jars). One is made after each world backup *only if*
`mods/` changed — a SHA-256 over `(name, size, mtime)` of every file, kept in
`<data>/cloud/mods.fingerprint` — so a 300-jar folder is not re-archived every
hour. `restore_mods` uses the same stash-then-rollback as the world restore
(`mods.pre-restore`). `prune_auto` keeps N automatic archives *per kind*.

## Cloud backups (`mcsm_core::ops::cloud`)

MEGA, through `rclone`, driven as a child process like `tar`. rclone ≥ 1.72
stores the MEGA *session* in its config after the first login, so 2FA is
entered once and later commands never log in again (repeated logins are what
got accounts temporarily blocked with older rclone).

MEGA has no folder-scoped credentials, so isolation is enforced here:

- `Command::args` is the only place argv is built. It can name at most one
  local file, which must sit directly in the backup folder and carry one of
  the app's own archive names (`parse_archive_name`), and remote paths only
  under `mega:Minecraft Server Manager` — with one named exception, `about
  mega:`, because MEGA's quota is per account, not per folder; it reads three
  numbers and lists nothing. No `sync`, no directory copy, no user-supplied
  path. A table test covers every variant, exception included.
- rclone runs with `--config/--cache-dir/--temp-dir` under `<data>/cloud/` and
  with every `RCLONE_*` variable stripped, so the user's own rclone setup is
  never read.
- Sign-in writes email + obscured password (+ 2FA) to the config, runs one
  `rclone mkdir` (which logs in and makes the folder), then rewrites the file
  keeping only `type`, `user`, `session_id`, `master_key` — mode `0600`. The
  password never persists. Sign-out deletes the file; the page tells the user
  where to revoke the session on MEGA.
- One rclone process at a time. The Cloud page queues each new archive the
  Dashboard reports (`DashboardOutput::BackupCreated`) and uploads them in
  order, then prunes MEGA to the newest `CLOUD_KEEP = 3` of each kind — manual
  and automatic alike, because the quota is the user's whole account.
  `state.cloud_upload_minutes` switches to an interval instead: a timer on the
  page pushes the newest local world and mods archive not yet on MEGA
  (`pending_uploads`), and Dashboard reports are ignored except for the one
  "Back up to MEGA now" asked for. Cancel drops the command future; the rclone
  child is `kill_on_drop`, and MEGA uploads are atomic per file, so nothing
  half-written is left on either side.
- Restore from MEGA downloads into the local backup folder (rclone writes a
  `.partial` and renames, so an interrupted download is never listed) and then
  runs the ordinary local restore, guards included.
- Deletes go to MEGA's Rubbish Bin (no `--mega-hard-delete`).
- Uploads only happen while the app is open — same rule as the auto-backup
  timer. Nothing here is a daemon.

## GUI (`mcsm-gui`)

Relm4 (Elm-style) over gtk4-rs + libadwaita. `adw::NavigationSplitView` with a
sidebar `gtk::ListBox` switching pages in an `adw::ViewStack`. A top
`adw::Banner` prompts to install a server / accept the EULA.

`Context` (paths + HTTP clients + `Rc<RefCell<AppState>>`) is cloned into every
page. `AppState` is single-`RefCell` rather than a mutex because the GTK main
loop is single-threaded; background work is handed owned copies.

Pages that do I/O or network are full `Component`s and run it through
`sender.command(...)`; the results come back as messages. Pages with dynamic
row lists (Properties, Access, Mods, Backups) build their `adw::PreferencesGroup`s
imperatively and rebuild on change — simpler here than a factory.

## Deliberately out of scope for v1

- Background/daemon backups (the auto-backup timer runs only while the app is open).
- CurseForge (Modrinth only — clean API, no auth).
- Cloud providers other than MEGA.
- Syntax highlighting in the raw file editor (plain monospace `TextView`).
