# DiskDiff

DiskDiff scans your disk over time and shows what changed between scans: which folders
grew, what was added, moved or deleted, and where your free space went. Each scan is kept
as a snapshot, so you can compare any two of them, browse a past scan like Finder, and spot
folders that keep growing.

It is a native app written in Rust, with the UI in [GPUI](https://www.gpui.rs) through
gpui-kit. It runs on macOS 12 or later, Windows 10 or later, and Linux. It is developed on
macOS; Windows and Linux builds are new and less tested.

| Crate | What |
|---|---|
| `engine` (`diskdiff-engine`) | Scanner, snapshot store, diffs, insights |
| `app` (`diskdiff`) | The window: graph, comparison summary, column browser, insights, manage scans |
| `cli` (`diskdiff-cli`) | Command-line tool and MCP server that let AI agents read scans and request new ones |
| `ipc` (`diskdiff-ipc`) | How other processes ask the running app to scan |

## Installing

### macOS

Download the DMG from [Releases](https://github.com/LightTitan/DiskDiff/releases) and drag
DiskDiff into Applications. One build runs on both Apple silicon and Intel Macs.

The app is not notarized by Apple, so macOS blocks it the first time. Open it once, then go to
System Settings → Privacy & Security and click **Open Anyway**. Or clear the download flag
in Terminal:

```sh
xattr -dr com.apple.quarantine /Applications/DiskDiff.app
```

To scan the whole disk, choose Help → Full Disk Access Settings… and drag DiskDiff from the
small window into the list in System Settings. Each release is signed ad hoc, so macOS may treat
an update as a different app: if scans lose access after updating, remove DiskDiff from that
list and add it again.

### Windows

Download `DiskDiff_<version>_x64-setup.exe` from
[Releases](https://github.com/LightTitan/DiskDiff/releases) and run it. It installs DiskDiff for
your user only (no administrator rights needed) and adds it to the Start menu, optionally with a
desktop shortcut. Uninstall it under Settings → Apps; your scans in `%APPDATA%\DiskDiff Native`
are kept. The installer isn't signed, so SmartScreen may ask you to confirm the first time
(**More info**, then **Run anyway**). Some system folders can only be read by an administrator:
run DiskDiff as administrator to include them. OneDrive files that are online only are never
downloaded and count as the space they take on your PC.

### Linux

Two downloads, both for x86_64 with glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 and
later) and Wayland or X11:

- `DiskDiff_<version>_amd64.AppImage` runs on any distribution: make it executable
  (`chmod +x DiskDiff_*.AppImage`) and open it.
- `DiskDiff_<version>_amd64.deb` installs DiskDiff on Ubuntu, Debian and their relatives
  (`sudo apt install ./DiskDiff_*.deb`), with a menu entry.

A scan of `/` stays on the root filesystem: on btrfs and ZFS that includes `/home` and other
subvolumes or datasets, but never other disks, network shares, snapshots or tmpfs.

## Scheduled scans

On macOS and Linux, **File → Scheduled Scans…** scans a location daily or weekly, even while
DiskDiff is closed, on one schedule for all locations or a different one for each. Nothing runs until you allow background scans there. They run at low priority
and are skipped on battery unless you turn that off. On macOS a menu bar icon shows progress while
one runs; on Linux you get notifications. DiskDiff registers a launchd agent on macOS, and a
systemd user timer (or a crontab entry without systemd) on Linux. Turning background scans off
removes it.

**Automatic scan cleanup**, off by default, thins out old scans of the locations you tick there and
leaves every other location's scans alone. The periods can be the same for all locations or
different for each. Unless you change them, it
keeps every scan of the last 7 days, one per week for the 4 weeks before that and one per month for
the 12 months before those, and deletes anything older. Scans you pin in **File → Manage Scans…**
and the newest scan of each location are always kept. Only saved scans are deleted, never your
files.

## Android phones

With [ADB](https://developer.android.com/tools/adb) installed and USB debugging allowed on the
phone, a connected phone appears in the location menu, with its internal storage and SD card as
separate locations. DiskDiff only reads from the phone. Phones can't be scanned on a schedule.

## Use with AI agents

There are three ways to bring DiskDiff into an AI conversation. None of them deletes or moves
files: an AI can tell you what to remove and why, and you decide.

### Copy for AI

**Copy for AI** on the Insights screen (or Edit → Copy Insights for AI) copies what changed,
the cleanup suggestions and the largest items as Markdown, ending with a question to the AI.
Paste it into ChatGPT, Claude or any other chat. It's a summary only, and it includes folder
and file names from the scan. `diskdiff-cli report [<path>]` prints the same report.

### AI agents with a terminal (skill)

**Help → Install skill for AI agents** saves a skill to `~/.claude/skills/diskdiff/SKILL.md`
for Claude Code and to `~/.agents/skills/diskdiff/SKILL.md`, which Codex, Cursor, Gemini CLI
and GitHub Copilot read. When you ask about disk space, the agent runs `diskdiff-cli` itself and
can dig through the whole scan history: browse folders, compare any two scans, follow a
folder's growth, read every file of a scan and start new scans. No MCP config needed.

For any other agent, or one on a different setup, **Help → Copy setup prompt for AI agents**
copies a prompt with the right path: paste it into the agent and it saves the skill where it
loads skills, or adds `diskdiff-cli guide` to its instructions if it has no skills. To install
the skill by hand:

```sh
mkdir -p ~/.claude/skills/diskdiff
/Applications/DiskDiff.app/Contents/MacOS/diskdiff-cli skill > ~/.claude/skills/diskdiff/SKILL.md
```

### MCP (Claude Desktop, Cursor…)

`diskdiff-cli mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server that
lets MCP clients read your scan history and start new scans. **Help → Copy MCP setup** copies
the config with the right path. For Claude Code:

```sh
claude mcp add diskdiff -- /Applications/DiskDiff.app/Contents/MacOS/diskdiff-cli mcp
```

For Claude Desktop (`claude_desktop_config.json`) or Cursor (`~/.cursor/mcp.json`):

```json
{ "mcpServers": { "diskdiff": { "command": "/Applications/DiskDiff.app/Contents/MacOS/diskdiff-cli", "args": ["mcp"] } } }
```

Then ask things like "What grew on my disk since last week?" or "What could I safely clean up
in my home folder?". The `disk_checkup` prompt runs a full checkup.

### Where diskdiff-cli is

| Install | Command |
|---|---|
| macOS | `DiskDiff.app/Contents/MacOS/diskdiff-cli` |
| Windows | `%LOCALAPPDATA%\Programs\DiskDiff\diskdiff-cli.exe` |
| .deb | `/usr/bin/diskdiff-cli` |
| AppImage | `DiskDiff_<version>_amd64.AppImage cli …` (so the MCP server is `… cli mcp`) |

### Tools

`list_scans`, `browse`, `list_files`, `what_changed`, `largest_files`, `largest_folders`,
`growth`, `cleanup_suggestions`, `run_scan` and `scan_status`, the same over MCP and the CLI,
which prints them as JSON:

```sh
diskdiff-cli call what_changed '{"path": "~/Downloads"}'
diskdiff-cli tools            # every tool with its arguments
diskdiff-cli report           # the Copy for AI report
diskdiff-cli guide            # the agent how-to
```

An agent can read everything in the history, not just summaries: every file of every scan.
Lists come in pages (`offset` and `next_offset`), `list_files` reads a scan's raw contents at
any depth, and `what_changed` with `min_size: 0` lists every change. With a terminal there's
no limit at all:

```sh
diskdiff-cli export ~ > scan.tsv              # every folder and file, tab-separated
diskdiff-cli export ~ --from previous         # every change since the previous scan
```

A scan an agent asks for runs in the DiskDiff app, which is started in the background if
needed, so it gets the app's Full Disk Access and shows up in the sidebar. Only when no app can
be started does `diskdiff-cli` scan by itself, with the agent's own permissions. Set
`DISKDIFF_MCP_NO_APP=1` to always scan in `diskdiff-cli`.

## Running

```sh
cargo run -p diskdiff                 # debug
./build.sh                            # release DiskDiff.app in target/ (--debug, --open, --install)
./build.sh --universal --dmg          # what a release ships: Apple silicon + Intel, packaged as a DMG
open target/DiskDiff.app
```

On Windows and Linux, `cargo build --release -p diskdiff -p diskdiff-cli` builds both
binaries (`build.sh` is macOS-only for packaging). Linux needs `pkg-config clang
libfontconfig-dev libfreetype-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev
libxcb1-dev libx11-xcb-dev libvulkan-dev libssl-dev` first.

`--universal` needs the Intel and Apple silicon standard libraries
(`rustup target add x86_64-apple-darwin aarch64-apple-darwin`).

Use the bundle for real full-disk scans. macOS grants Full Disk Access per app; a bare
binary started from a terminal borrows the terminal's permissions and may trigger privacy
prompts for Desktop, Documents and so on.

Data lives in `~/Library/Application Support/app.diskdiff.native/` (`%APPDATA%\DiskDiff Native` on
Windows, `~/.local/share/diskdiff` on Linux): `snapshots.db`, `settings.json` and, with scheduled
scans, `schedule-status.json`. While the app runs it also writes `snapshots.control.json`, the
local endpoint agents use to request scans.

## How scans are stored

Every scan is a Merkle tree, like git trees. Each directory becomes one node: a sorted
list of sub-directories (name, hash, recursive totals) and files (name, allocated size).
The node is keyed by the hash of its bytes. Scans keep every file, not just folder totals.

- **A rescan stores only what changed.** An unchanged folder has the same hash as last time,
  so it and everything below it is already stored. Identical folders inside one scan
  (duplicate `node_modules`, app frameworks) are stored once too.
- **Large folders are chunked.** Folders with over 1,024 entries are split at content-defined
  boundaries, so one changed file rewrites one chunk of about 200 entries, not the whole
  listing.
- **Comparing is proportional to the change.** Subtrees with equal hashes are skipped
  without being opened. That is what makes folder churn, "Changes", duplicates and
  "untouched" folders cheap.
- **Deleting a scan only touches what it owned.** Nodes are reference counted. Deleting a
  scan releases its root, and only nodes no other scan uses are removed. Free pages go back
  through incremental vacuum.
- Nodes are varint-encoded and zstd-compressed when larger than 96 bytes.

Measured on an M1 Pro:

| Benchmark | Result |
|---|---|
| Scan throughput | ~300k entries/s (`getattrlistbulk`, work-stealing walk) |
| `/Applications` rescan, nothing changed | 2.1 s, 0 bytes written |
| A history of 46 scans | 74 MB file (51 MB of node data) |
| Delete a scan | ~170 ms |

Cloud sizes are not stored. Inside cloud drives (`~/Library/CloudStorage`, iCloud Drive) the
browser and sidebar read each file's real length live from the disk and show it as a ☁ badge
next to the size on disk. Online-only files report their length without being downloaded, and
placeholder folders without a local listing are never opened (the process also tells macOS never
to fetch cloud files), so such totals are marked as a lower bound ("+").

## Developing

```sh
cargo test                                            # engine + app unit tests
cargo run --release -p diskdiff-engine --example bench -- ~/some/dir /tmp/b.db
cargo run -p diskdiff-engine --example demo -- /tmp/demo     # fake 9-scan history
DISKDIFF_DB=/tmp/demo/demo.db cargo run -p diskdiff
```

Development hooks (environment variables, see `app/src/dev.rs`):

- `DISKDIFF_DB`: use another store. Settings then live next to it.
- `DISKDIFF_SCREENSHOT=out.png`: save the window after 2.5 s and quit. Debug builds only.
- `DISKDIFF_APPEARANCE=dark|light`: force the appearance.
- `DISKDIFF_SCREEN=insights|largest|changes|manage|schedules`: open a screen.
- `DISKDIFF_REVEAL=/abs/path`: reveal a path in the browser.
- `DISKDIFF_KEYS="down right l"`: replay keystrokes.
- `DISKDIFF_ACTION=diskdiff::About`: dispatch an action by name, e.g. a menu command.
- `DISKDIFF_PRINT_MENUS=1`: print the menu bar.
- `DISKDIFF_MOUSE="d:40,520 m:40,600 u:40,600"`: replay mouse steps in window points (`d` press, `m` move held, `u` release, `h` hover, `c` click, `dc` double-click, `s:x,y,dy` scroll, `w:ms` wait, `shot:out.png` save the window, `quit:` quit).
- `DISKDIFF_PRINT_CLOUD=/abs/path`: print live cloud sizes of a folder's entries and quit. Launch the bundle with `open -n --env … --stdout out.txt target/DiskDiff.app` so it runs with the app's own permissions.
- `DISKDIFF_SCROLL="700,800:4,-18*25"`: replay a trackpad gesture at a window point (dx, dy per event, event count). Prefix the step with `L` for mouse-wheel lines and `S` for Shift, e.g. `700,800:LS0,3*4`.

### Releasing

1. Bump `version` in the root `Cargo.toml` and commit.
2. Tag the commit and push the tag, e.g. `git tag v0.2.2 && git push origin v0.2.2`.
3. The Release workflow builds the universal DMG, the Windows installer and the Linux AppImage
   and .deb on GitHub and attaches them to one draft release. Write the notes there and publish it.

The workflow stops if the tag doesn't match the version in `Cargo.toml`. It can also be
started by hand from the Actions tab, which drafts a release for the current version.

UI conventions are in [CLAUDE.md](CLAUDE.md). The short version: the arrow cursor on every control,
the pointing hand only for links, and no all-caps labels.

## License

DiskDiff is free software, licensed under the [GNU General Public License v3.0 or later](LICENSE).
