//! Scanning Android devices over ADB (Android Debug Bridge).
//!
//! An Android storage root is addressed as `adb://<serial><remote-path>`, e.g.
//! `adb://DEVICE123/storage/emulated/0`. Keeping a path-like URI means the
//! rest of the engine (Merkle store, diffing, move detection, `strip_prefix`,
//! `LargeFile::abs`) treats it like any other scan root, while platform code
//! recognises the `adb://` prefix and avoids local filesystem syscalls.

use crate::node::{self, DirChild, FLAG_UNREADABLE, FileChild, Node, Summary};
use crate::platform::DiskSpace;
use crate::scan::{Progress, ScanOutcome};
use crate::store::{LargeFile, NewScan, NodeWriter, Store};
use anyhow::{Context, Result, anyhow, bail};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{SystemTime, UNIX_EPOCH};

const LARGEST_KEEP: usize = 1000;

/// Parsed `adb://<serial><remote_path>` location.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AdbTarget {
    pub serial: String,
    /// Absolute POSIX path on the device (starts with `/`, no trailing `/` unless `"/"`).
    pub remote_path: String,
}

impl AdbTarget {
    pub fn new(serial: impl Into<String>, remote_path: impl AsRef<str>) -> Self {
        let serial = serial.into();
        let remote_path = normalize_remote(remote_path.as_ref());
        Self { serial, remote_path }
    }

    /// Canonical URI string: `adb://<serial><remote_path>`.
    pub fn to_uri(&self) -> String {
        format!("adb://{}{}", self.serial, self.remote_path)
    }

    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(self.to_uri())
    }

    /// True for a whole-storage root such as `/storage/emulated/0` or `/storage/<uuid>`.
    pub fn is_storage_root(&self) -> bool {
        self.remote_path == "/storage/emulated/0"
            || self.remote_path == "/sdcard"
            || self.remote_path == "/storage/self/primary"
            || self
                .remote_path
                .strip_prefix("/storage/")
                .is_some_and(|rest| !rest.is_empty() && !rest.contains('/') && rest != "emulated" && rest != "self")
    }

    /// Human-friendly storage label for a storage root, or the remote path for subfolders.
    pub fn storage_label(&self) -> String {
        if self.remote_path == "/storage/emulated/0"
            || self.remote_path == "/sdcard"
            || self.remote_path == "/storage/self/primary"
        {
            return "Internal storage".into();
        }
        if let Some(uuid) = self
            .remote_path
            .strip_prefix("/storage/")
            .filter(|r| !r.is_empty() && !r.contains('/') && *r != "emulated" && *r != "self")
        {
            return format!("SD card ({uuid})");
        }
        self.remote_path.clone()
    }
}

/// Returns `true` if `path` refers to an Android device over ADB.
pub fn is_adb(path: &Path) -> bool {
    parse(path).is_some()
}

/// Parses an `adb://` path (also tolerating `adb:/` or Windows `adb:\` after
/// `Path::components` normalization).
pub fn parse(path: &Path) -> Option<AdbTarget> {
    let raw = path.to_str()?;
    let norm: String = raw.replace('\\', "/");
    let rest = norm
        .strip_prefix("adb://")
        .or_else(|| norm.strip_prefix("adb:/"))?;
    let rest = rest.trim_start_matches('/');
    let (serial, tail) = match rest.find('/') {
        Some(ix) => (&rest[..ix], &rest[ix..]),
        None => (rest, "/storage/emulated/0"),
    };
    if serial.is_empty() {
        return None;
    }
    Some(AdbTarget::new(serial, tail))
}

/// Normalizes an ADB path into canonical `adb://<serial><remote_path>` form.
pub fn normalize(path: &Path) -> Option<PathBuf> {
    parse(path).map(|t| t.to_path_buf())
}

/// Formats an ADB path for human display (e.g. `/storage/emulated/0/DCIM` or
/// `Internal storage/DCIM`).
pub fn display_path(path: &Path, device_name: Option<&str>) -> Option<String> {
    let t = parse(path)?;
    let prefix = device_name.unwrap_or(&t.serial);
    if let Some(rest) = t.remote_path.strip_prefix("/storage/emulated/0") {
        let rest = rest.trim_start_matches('/');
        if rest.is_empty() {
            return Some(format!("{prefix} / Internal storage"));
        }
        return Some(format!("{prefix} / Internal storage / {rest}"));
    }
    Some(format!("{prefix} / {}", t.remote_path.trim_start_matches('/')))
}

fn normalize_remote(p: &str) -> String {
    let mut parts = Vec::new();
    for seg in p.split('/') {
        if !seg.is_empty() && seg != "." {
            parts.push(seg);
        }
    }
    if parts.is_empty() {
        "/".into()
    } else {
        format!("/{}", parts.join("/"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceState {
    Ready,
    Unauthorized,
    Offline,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Storage {
    pub label: String,
    pub remote_path: String,
    pub root: PathBuf,
    pub space: Option<DiskSpace>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    pub name: String,
    pub model: String,
    pub state: DeviceState,
    pub storages: Vec<Storage>,
}

/// Locates the `adb` executable on `PATH`, via Android SDK environment
/// variables, or in standard platform SDK install directories.
pub fn find_adb() -> Option<PathBuf> {
    let bin = if cfg!(windows) { "adb.exe" } else { "adb" };

    if let Some(p) = std::env::var_os("ADB").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(bin);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(sdk) = std::env::var_os(var) {
            let cand = PathBuf::from(sdk).join("platform-tools").join(bin);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    let mut candidates = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(PathBuf::from(home).join("Library/Android/sdk/platform-tools/adb"));
        }
        candidates.push(PathBuf::from("/opt/homebrew/bin/adb"));
        candidates.push(PathBuf::from("/usr/local/bin/adb"));
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(local).join("Android").join("Sdk").join("platform-tools").join("adb.exe"));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(PathBuf::from(home).join("Android/Sdk/platform-tools/adb"));
        }
        candidates.push(PathBuf::from("/usr/bin/adb"));
        candidates.push(PathBuf::from("/usr/local/bin/adb"));
    }

    candidates.into_iter().find(|p| p.is_file())
}

fn adb_command(adb: &Path) -> Command {
    let mut cmd = Command::new(adb);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Lists connected Android devices visible to ADB, along with their storage
/// roots for authorized devices. Returns `Ok(None)` when `adb` is not installed.
pub fn list_devices() -> Result<Option<Vec<Device>>> {
    let Some(adb) = find_adb() else {
        return Ok(None);
    };
    let out = adb_command(&adb)
        .args(["devices", "-l"])
        .output()
        .with_context(|| format!("run {}", adb.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        bail!("adb devices failed: {err}");
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut devices = parse_devices_output(&text);
    for dev in &mut devices {
        if dev.state == DeviceState::Ready {
            populate_device_details(&adb, dev);
        }
    }
    Ok(Some(devices))
}

fn parse_devices_output(text: &str) -> Vec<Device> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else { continue };
        let Some(state_str) = parts.next() else { continue };
        let state = match state_str {
            "device" => DeviceState::Ready,
            "unauthorized" => DeviceState::Unauthorized,
            "offline" => DeviceState::Offline,
            other => DeviceState::Other(other.to_owned()),
        };
        let mut model = String::new();
        for tok in parts {
            if let Some(m) = tok.strip_prefix("model:") {
                model = m.replace('_', " ");
            }
        }
        let name = if model.is_empty() { serial.to_owned() } else { model.clone() };
        devices.push(Device { serial: serial.to_owned(), name, model, state, storages: Vec::new() });
    }
    devices
}

fn populate_device_details(adb: &Path, dev: &mut Device) {
    // Single shell round-trip: friendly name + primary storage path + external storages.
    let script = concat!(
        "echo NAME:$(settings get global device_name 2>/dev/null); ",
        "echo MARKET:$(getprop ro.product.marketname 2>/dev/null); ",
        "echo MODEL:$(getprop ro.product.model 2>/dev/null); ",
        "echo PRIMARY:$(readlink -f /sdcard 2>/dev/null || echo /storage/emulated/0); ",
        "for d in /storage/*; do ",
        "  b=${d##*/}; ",
        "  case \"$b\" in emulated|self|enc_emulated|'*') continue;; esac; ",
        "  if [ -d \"$d\" ] && [ -r \"$d\" ]; then echo EXTRA:$d; fi; ",
        "done"
    );
    let out = match adb_command(adb).args(["-s", &dev.serial, "shell", script]).output() {
        Ok(o) if o.status.success() => o,
        _ => {
            let root = AdbTarget::new(&dev.serial, "/storage/emulated/0").to_path_buf();
            dev.storages.push(Storage {
                label: "Internal storage".into(),
                remote_path: "/storage/emulated/0".into(),
                root,
                space: None,
            });
            return;
        }
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut name = None;
    let mut market = None;
    let mut model = None;
    let mut primary = String::from("/storage/emulated/0");
    let mut extras = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("NAME:").map(str::trim).filter(|s| valid_prop(s)) {
            name = Some(v.to_owned());
        } else if let Some(v) = line.strip_prefix("MARKET:").map(str::trim).filter(|s| valid_prop(s)) {
            market = Some(v.to_owned());
        } else if let Some(v) = line.strip_prefix("MODEL:").map(str::trim).filter(|s| valid_prop(s)) {
            model = Some(v.to_owned());
        } else if let Some(v) = line.strip_prefix("PRIMARY:").map(str::trim).filter(|s| s.starts_with('/')) {
            primary = normalize_remote(v);
        } else if let Some(v) = line.strip_prefix("EXTRA:").map(str::trim).filter(|s| s.starts_with('/')) {
            extras.push(normalize_remote(v));
        }
    }
    if let Some(m) = model {
        dev.model = m;
    }
    if let Some(n) = name.or(market).or_else(|| (!dev.model.is_empty()).then(|| dev.model.clone())) {
        dev.name = n;
    }

    let mut roots = vec![primary];
    for e in extras {
        if !roots.contains(&e) {
            roots.push(e);
        }
    }
    for remote_path in roots {
        let target = AdbTarget::new(&dev.serial, &remote_path);
        let space = remote_disk_space(adb, &dev.serial, &remote_path);
        dev.storages.push(Storage {
            label: target.storage_label(),
            remote_path,
            root: target.to_path_buf(),
            space,
        });
    }
}

fn valid_prop(s: &str) -> bool {
    !s.is_empty() && !s.eq_ignore_ascii_case("null")
}

/// Queries total and available bytes on the remote Android filesystem via `df -k`.
pub fn disk_space(target: &AdbTarget) -> Option<DiskSpace> {
    let adb = find_adb()?;
    remote_disk_space(&adb, &target.serial, &target.remote_path)
}

fn remote_disk_space(adb: &Path, serial: &str, remote_path: &str) -> Option<DiskSpace> {
    let cmd = format!("df -k {}", shell_quote(remote_path));
    let out = adb_command(adb).args(["-s", serial, "shell", &cmd]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_df_k(&String::from_utf8_lossy(&out.stdout))
}

fn parse_df_k(text: &str) -> Option<DiskSpace> {
    // Expect columns: Filesystem  1K-blocks  Used  Available  Use%  Mounted on
    // Some devices wrap long filesystem names onto two lines; collect numeric triples.
    let mut lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.len() < 2 {
        return None;
    }
    lines.remove(0); // header
    let joined = lines.join(" ");
    let tokens: Vec<&str> = joined.split_whitespace().collect();
    for w in tokens.windows(4) {
        if let (Ok(total_k), Ok(_used_k), Ok(avail_k)) =
            (w[0].parse::<u64>(), w[1].parse::<u64>(), w[2].parse::<u64>())
            && w[3].ends_with('%')
        {
            return Some(DiskSpace {
                total: total_k.saturating_mul(1024),
                free: avail_k.saturating_mul(1024),
            });
        }
    }
    None
}

fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

// ---- scanning -----------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File,
    Other,
}

#[derive(Default)]
struct DirBuilder {
    dirs: HashMap<String, DirBuilder>,
    files: Vec<(String, u64)>,
    unreadable: bool,
}

impl DirBuilder {
    fn ensure_dir(&mut self, rel: &str) -> &mut DirBuilder {
        let mut cur = self;
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            cur = cur.dirs.entry(part.to_owned()).or_default();
        }
        cur
    }

    fn insert_file(&mut self, rel: &str, size: u64) {
        let mut parts = rel.split('/').filter(|p| !p.is_empty()).peekable();
        let mut cur = self;
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                cur.files.push((part.to_owned(), size));
                return;
            }
            cur = cur.dirs.entry(part.to_owned()).or_default();
        }
    }

    fn mark_unreadable(&mut self, rel: &str) {
        if rel.is_empty() {
            self.unreadable = true;
            return;
        }
        self.ensure_dir(rel).unreadable = true;
    }

    fn write_to(self, writer: &mut NodeWriter) -> Result<Summary> {
        let mut node = Node::default();
        if self.unreadable {
            node.flags |= FLAG_UNREADABLE;
        }
        for (name, size) in self.files {
            node.files.push(FileChild { name: name.into(), size });
        }
        for (name, child) in self.dirs {
            let s = child.write_to(writer)?;
            node.dirs.push(DirChild {
                name: name.into(),
                hash: s.hash,
                size: s.size,
                files: s.files,
                dirs: s.dirs,
                flags: s.flags,
            });
        }
        node.sort();
        let (pieces, summary) = node::chunk(&node);
        for p in pieces {
            writer.put(&p.hash, &p.raw)?;
        }
        Ok(summary)
    }
}

/// Scans an Android storage root over ADB and saves it into `store`.
pub fn scan(store: &Store, target: &AdbTarget, temporary: bool, progress: &Progress) -> Result<ScanOutcome> {
    let t0 = std::time::Instant::now();
    let started_at = now();
    let adb = find_adb().ok_or_else(|| {
        anyhow!("ADB was not found. Install Android Platform Tools (or Android Studio) to scan Android devices.")
    })?;

    ensure_device_ready(&adb, &target.serial)?;

    // Resolve symlinks like `/sdcard` → `/storage/emulated/0` only for the command
    // we run on-device; keep the caller's canonical URI as `scans.root`.
    let walk_root = resolve_remote_root(&adb, &target.serial, &target.remote_path);
    let disk = remote_disk_space(&adb, &target.serial, &walk_root).unwrap_or_default();
    progress.expected.store(disk.used(), Relaxed);

    let use_printf = supports_find_printf(&adb, &target.serial, &walk_root);
    let (mut tree, largest, seen_root, stderr_text, exit_ok) = if use_printf {
        walk_find_printf(&adb, &target.serial, &walk_root, progress)?
    } else {
        walk_find_stat(&adb, &target.serial, &walk_root, progress)?
    };

    if progress.cancelled() {
        bail!("scan cancelled");
    }

    let unreadable_paths = parse_unreadable_paths(&stderr_text, &walk_root);
    for rel in &unreadable_paths {
        tree.mark_unreadable(rel);
    }
    if !unreadable_paths.is_empty() {
        progress.unreadable.fetch_add(unreadable_paths.len() as u64, Relaxed);
    }

    if !seen_root && !exit_ok {
        let msg = stderr_text.trim();
        if msg.is_empty() {
            bail!("could not read {} on Android device {}", target.remote_path, target.serial);
        }
        bail!("ADB scan failed: {msg}");
    }

    progress.saving.store(true, Relaxed);
    let mut writer = store.writer()?;
    let summary = tree.write_to(&mut writer)?;
    let (nodes_added, bytes_added) = (writer.inserted, writer.added);
    let mut largest: Vec<LargeFile> =
        largest.into_iter().map(|Reverse((size, path))| LargeFile { path, size }).collect();
    largest.sort_by_key(|f| Reverse(f.size));

    let scan_id = writer.finish(NewScan {
        root: target.to_uri(),
        started_at,
        finished_at: now(),
        summary,
        disk_total: disk.total,
        disk_free: disk.free,
        unreadable: progress.unreadable.load(Relaxed),
        full_access: true,
        temporary,
        scheduled: false,
        largest,
    })?;
    Ok(ScanOutcome { scan_id, nodes_added, bytes_added, seconds: t0.elapsed().as_secs_f64() })
}

fn ensure_device_ready(adb: &Path, serial: &str) -> Result<()> {
    let out = adb_command(adb).args(["devices", "-l"]).output().context("run adb devices")?;
    let devs = parse_devices_output(&String::from_utf8_lossy(&out.stdout));
    match devs.into_iter().find(|d| d.serial == serial) {
        Some(d) if d.state == DeviceState::Ready => Ok(()),
        Some(d) if d.state == DeviceState::Unauthorized => {
            bail!("Android device {} is unauthorized — unlock your phone and allow USB debugging.", d.name)
        }
        Some(d) if d.state == DeviceState::Offline => {
            bail!("Android device {} is offline — reconnect the USB cable and try again.", d.name)
        }
        Some(d) => bail!("Android device {} is not ready ({:?}).", d.name, d.state),
        None => bail!("Android device {serial} is not connected."),
    }
}

fn resolve_remote_root(adb: &Path, serial: &str, remote_path: &str) -> String {
    let cmd = format!("readlink -f {} 2>/dev/null || echo {}", shell_quote(remote_path), shell_quote(remote_path));
    match adb_command(adb).args(["-s", serial, "shell", &cmd]).output() {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            if s.starts_with('/') { normalize_remote(&s) } else { remote_path.to_owned() }
        }
        _ => remote_path.to_owned(),
    }
}

fn supports_find_printf(adb: &Path, serial: &str, walk_root: &str) -> bool {
    let cmd = format!("find {} -maxdepth 0 -printf '%M\\t%s\\t%P\\0' 2>/dev/null", shell_quote(walk_root));
    adb_command(adb)
        .args(["-s", serial, "shell", &cmd])
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

type WalkOutput = (DirBuilder, BinaryHeap<Reverse<(u64, String)>>, bool, String, bool);

fn walk_find_printf(adb: &Path, serial: &str, walk_root: &str, progress: &Progress) -> Result<WalkOutput> {
    // No `-xdev`: since Android 11, `Android/data` and `Android/obb` are separate
    // mounts inside the storage, and `-xdev` would silently leave them out.
    let cmd = format!("find {} -printf '%M\\t%s\\t%P\\0'", shell_quote(walk_root));
    let mut child = adb_command(adb)
        .args(["-s", serial, "shell", &cmd])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn adb shell find")?;

    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });

    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut buf = Vec::with_capacity(512);
    let mut tree = DirBuilder::default();
    let mut largest: BinaryHeap<Reverse<(u64, String)>> = BinaryHeap::new();
    let mut largest_floor = 0u64;
    let mut seen_root = false;
    let mut records = 0u64;

    loop {
        if records.is_multiple_of(64) && progress.cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stderr_thread.join();
            return Ok((tree, largest, seen_root, String::new(), false));
        }
        buf.clear();
        let n = reader.read_until(0, &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.last() == Some(&0) {
            buf.pop();
        }
        records += 1;
        if let Some((kind, size, rel)) = parse_printf_record(&buf) {
            ingest_entry(&mut tree, &mut largest, &mut largest_floor, &mut seen_root, walk_root, kind, size, &rel, progress);
        }
    }

    let status = child.wait()?;
    let stderr_text = stderr_thread.join().unwrap_or_default();
    Ok((tree, largest, seen_root, stderr_text, status.success()))
}

fn walk_find_stat(adb: &Path, serial: &str, walk_root: &str, progress: &Progress) -> Result<WalkOutput> {
    // Spaces, not `\t`: `stat -c` prints escapes literally. The name comes last,
    // so names containing spaces still parse.
    let cmd = format!("find {} -exec stat -c '%f %s %n' {{}} +", shell_quote(walk_root));
    let mut child = adb_command(adb)
        .args(["-s", serial, "shell", &cmd])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn adb shell find stat")?;

    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });

    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut line = Vec::with_capacity(512);
    let mut tree = DirBuilder::default();
    let mut largest: BinaryHeap<Reverse<(u64, String)>> = BinaryHeap::new();
    let mut largest_floor = 0u64;
    let mut seen_root = false;
    let mut records = 0u64;

    loop {
        if records.is_multiple_of(64) && progress.cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stderr_thread.join();
            return Ok((tree, largest, seen_root, String::new(), false));
        }
        line.clear();
        // Bytes, not `read_line`: a name that isn't valid UTF-8 would fail the scan.
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        records += 1;
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if let Some((kind, size, rel)) = parse_stat_record(trimmed, walk_root) {
            ingest_entry(&mut tree, &mut largest, &mut largest_floor, &mut seen_root, walk_root, kind, size, &rel, progress);
        }
    }

    let status = child.wait()?;
    let stderr_text = stderr_thread.join().unwrap_or_default();
    Ok((tree, largest, seen_root, stderr_text, status.success()))
}

#[allow(clippy::too_many_arguments)]
fn ingest_entry(
    tree: &mut DirBuilder,
    largest: &mut BinaryHeap<Reverse<(u64, String)>>,
    largest_floor: &mut u64,
    seen_root: &mut bool,
    walk_root: &str,
    kind: EntryKind,
    size: u64,
    rel: &str,
    progress: &Progress,
) {
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() {
        *seen_root = true;
        progress.dirs.fetch_add(1, Relaxed);
        return;
    }
    match kind {
        EntryKind::Dir => {
            tree.ensure_dir(rel);
            progress.dirs.fetch_add(1, Relaxed);
            if let Some(mut cur) = progress.current.try_lock() {
                cur.clear();
                cur.push_str(walk_root);
                cur.push('/');
                cur.push_str(rel);
            }
        }
        EntryKind::File => {
            tree.insert_file(rel, size);
            progress.files.fetch_add(1, Relaxed);
            progress.bytes.fetch_add(size, Relaxed);
            if size > *largest_floor {
                largest.push(Reverse((size, rel.to_owned())));
                if largest.len() > LARGEST_KEEP {
                    largest.pop();
                    if let Some(Reverse((min, _))) = largest.peek() {
                        *largest_floor = *min;
                    }
                }
            }
        }
        EntryKind::Other => {}
    }
}

/// Parses one NUL-terminated record from `find -printf '%M\t%s\t%P\0'`. A name
/// that isn't valid UTF-8 is kept (lossily) so its size still counts.
fn parse_printf_record(raw: &[u8]) -> Option<(EntryKind, u64, String)> {
    let s = String::from_utf8_lossy(raw);
    let mut parts = s.splitn(3, '\t');
    let mode = parts.next()?;
    let size: u64 = parts.next()?.parse().ok()?;
    let rel = parts.next()?.to_owned();
    let kind = match mode.as_bytes().first() {
        Some(b'd') => EntryKind::Dir,
        Some(b'-') => EntryKind::File,
        _ => EntryKind::Other,
    };
    Some((kind, size, rel))
}

/// Parses one line from `stat -c '%f %s %n'` (fallback for older Android).
fn parse_stat_record(line: &str, walk_root: &str) -> Option<(EntryKind, u64, String)> {
    let mut parts = line.splitn(3, ' ');
    let mode_hex = u32::from_str_radix(parts.next()?, 16).ok()?;
    let size: u64 = parts.next()?.parse().ok()?;
    let full = parts.next()?;
    // POSIX S_IFMT = 0o170000, S_IFDIR = 0o040000, S_IFREG = 0o100000.
    let kind = match mode_hex & 0o170000 {
        0o040000 => EntryKind::Dir,
        0o100000 => EntryKind::File,
        _ => EntryKind::Other,
    };
    let rel = if full == walk_root {
        String::new()
    } else {
        full.strip_prefix(walk_root)?.trim_start_matches('/').to_owned()
    };
    Some((kind, size, rel))
}

/// Extracts relative paths of unreadable directories from `find` stderr.
fn parse_unreadable_paths(stderr: &str, walk_root: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in stderr.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("permission denied") && !lower.contains("operation not permitted") {
            continue;
        }
        if let Some(ix) = line.find(walk_root) {
            let rest = &line[ix + walk_root.len()..];
            let end = rest.find(':').or_else(|| rest.find('\'')).unwrap_or(rest.len());
            let rel = rest[..end].trim_matches(['/', '\'', '"', ' ']);
            out.push(rel.to_owned());
        }
    }
    out
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_paths_across_separators() {
        let t = parse(Path::new("adb://DEV001/storage/emulated/0")).unwrap();
        assert_eq!(t.serial, "DEV001");
        assert_eq!(t.remote_path, "/storage/emulated/0");
        assert_eq!(t.to_uri(), "adb://DEV001/storage/emulated/0");
        assert!(t.is_storage_root());
        assert_eq!(t.storage_label(), "Internal storage");

        // Components-collapsed and Windows backslash variants still parse cleanly.
        let t2 = parse(Path::new(r"adb:\DEV001\storage\emulated\0\DCIM\")).unwrap();
        assert_eq!(t2.serial, "DEV001");
        assert_eq!(t2.remote_path, "/storage/emulated/0/DCIM");
        assert!(!t2.is_storage_root());

        // External SD card root.
        let sd = parse(Path::new("adb://DEV001/storage/1A2B-3C4D")).unwrap();
        assert!(sd.is_storage_root());
        assert_eq!(sd.storage_label(), "SD card (1A2B-3C4D)");

        assert!(!is_adb(Path::new("Photos")));
    }

    #[test]
    fn parses_adb_devices_output() {
        let sample = "\
List of devices attached
DEV001                 device usb:1-2 product:demo model:Pixel_9 device:demo transport_id:1
DEV002                 unauthorized usb:1-3 transport_id:2
DEV003                 offline
";
        let devs = parse_devices_output(sample);
        assert_eq!(devs.len(), 3);
        assert_eq!(devs[0].serial, "DEV001");
        assert_eq!(devs[0].name, "Pixel 9");
        assert_eq!(devs[0].state, DeviceState::Ready);
        assert_eq!(devs[1].state, DeviceState::Unauthorized);
        assert_eq!(devs[2].state, DeviceState::Offline);
    }

    #[test]
    fn parses_df_k_output() {
        let sample = "\
Filesystem     1K-blocks      Used Available Use% Mounted on
/dev/fuse      100000000  60000000  40000000  60% /storage/emulated
";
        let d = parse_df_k(sample).unwrap();
        assert_eq!(d.total, 100_000_000 * 1024);
        assert_eq!(d.free, 40_000_000 * 1024);
    }

    #[test]
    fn builds_and_stores_tree_from_printf_records() {
        let records: &[&[u8]] = &[
            b"drwxrws---\t4096\t",
            b"drwxrws---\t4096\tDCIM",
            b"drwxrws---\t4096\tDCIM/Camera",
            b"-rw-rw----\t5000000\tDCIM/Camera/photo.jpg",
            b"drwxrws---\t4096\tDownload",
            b"-rw-rw----\t12000000\tDownload/film.mp4",
            b"lrwxrwxrwx\t12\tDownload/link",
        ];
        let mut tree = DirBuilder::default();
        let mut largest = BinaryHeap::new();
        let mut floor = 0;
        let mut seen_root = false;
        let progress = Progress::default();
        for r in records {
            let (kind, size, rel) = parse_printf_record(r).unwrap();
            ingest_entry(&mut tree, &mut largest, &mut floor, &mut seen_root, "/storage/emulated/0", kind, size, &rel, &progress);
        }
        assert!(seen_root);
        assert_eq!(progress.files.load(Relaxed), 2);
        assert_eq!(progress.bytes.load(Relaxed), 17_000_000);

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("test.db")).unwrap();
        let mut writer = store.writer().unwrap();
        let summary = tree.write_to(&mut writer).unwrap();
        let target = AdbTarget::new("DEV001", "/storage/emulated/0");
        let scan_id = writer
            .finish(NewScan {
                root: target.to_uri(),
                started_at: 100,
                finished_at: 101,
                summary,
                disk_total: 128_000_000_000,
                disk_free: 64_000_000_000,
                unreadable: 0,
                full_access: true,
                temporary: false,
                scheduled: false,
                largest: vec![LargeFile { path: "Download/film.mp4".into(), size: 12_000_000 }],
            })
            .unwrap();
        let scans = store.scans().unwrap();
        let s = scans.iter().find(|x| x.id == scan_id).unwrap();
        assert_eq!(s.size, 17_000_000);
        let root_path = target.to_path_buf();
        let listing = crate::query::list(&store, s, None, &root_path).unwrap();
        assert_eq!(listing.items.len(), 2);
        let cam = crate::query::list(&store, s, None, &root_path.join("DCIM").join("Camera")).unwrap();
        assert_eq!(cam.items.len(), 1);
        assert_eq!(&*cam.items[0].name, "photo.jpg");
        assert_eq!(cam.items[0].size, 5_000_000);
    }

    #[test]
    fn parses_stat_fallback_and_unreadable_stderr() {
        let (kind, size, rel) = parse_stat_record("81b0 2048 /storage/emulated/0/Download/my film.mp4", "/storage/emulated/0").unwrap();
        assert_eq!(kind, EntryKind::File);
        assert_eq!(size, 2048);
        assert_eq!(rel, "Download/my film.mp4");

        let (kind, _, rel) = parse_stat_record("41fd 4096 /storage/emulated/0/Photos", "/storage/emulated/0").unwrap();
        assert_eq!(kind, EntryKind::Dir);
        assert_eq!(rel, "Photos");

        // A name that isn't valid UTF-8 still counts.
        let (kind, size, _) = parse_printf_record(b"-rw-rw----\t10\tDownload/bad\xffname").unwrap();
        assert_eq!((kind, size), (EntryKind::File, 10));

        // toybox quotes nothing; other `find`s quote the path.
        let stderr = "find: /storage/emulated/0/Android/data/app: Permission denied\n";
        assert_eq!(parse_unreadable_paths(stderr, "/storage/emulated/0"), vec!["Android/data/app"]);
        let stderr = "find: '/storage/emulated/0/Android/data/app': Permission denied\n";
        assert_eq!(parse_unreadable_paths(stderr, "/storage/emulated/0"), vec!["Android/data/app"]);
    }
}
