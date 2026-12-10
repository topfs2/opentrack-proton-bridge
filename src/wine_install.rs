//! Steam/Proton & Wine prefix auto-discovery and `NPClient64.dll` / `FreeTrackClient64.dll`
//! installer (`#![forbid(unsafe_code)]`).
//!
//! Scans native (`~/.local/share/Steam`) and Flatpak Steam libraries for Proton prefixes
//! (`compatdata/<appid>/pfx`), installs the bridge DLLs into `drive_c/opentrack-proton-bridge/`,
//! and safely patches `user.reg` (creating a `user.reg.opentrack-proton-bridge.bak` backup first).

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use thiserror::Error;

const REG_NP_SECTION_HEADER: &str =
    "[Software\\\\NaturalPoint\\\\NATURALPOINT\\\\NPClient Location]";
const REG_FT_SECTION_HEADER: &str = "[Software\\\\Freetrack\\\\FreetrackClient]";
const OWN_WIN_PATH: &str = "C:\\opentrack-proton-bridge\\";
const REG_PATH_LINE: &str = "\"Path\"=\"C:\\\\opentrack-proton-bridge\\\\\"";
const DLL_SUBDIR: &str = "drive_c/opentrack-proton-bridge";
const NP_DLL_FILENAME: &str = "NPClient64.dll";
const FT_DLL_FILENAME: &str = "FreeTrackClient64.dll";
const KEYS_FILENAME: &str = "np_keys.csv";
const OPENTRACK_KEYS_FILENAME: &str = "facetracknoir supported games.csv";
const REG_BACKUP_FILENAME: &str = "user.reg.opentrack-proton-bridge.bak";

/// Compiled `NPClient64.dll` bytes embedded at build time by `build.rs`.
pub const EMBEDDED_DLL_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/NPClient64.dll"));

/// Existing TrackIR / FreeTrack registry `"Path"` values found in a prefix's `user.reg`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExistingPaths {
    pub np_client_path: Option<String>,
    pub freetrack_path: Option<String>,
}

impl ExistingPaths {
    /// Returns `true` if both TrackIR and FreeTrack point to `opentrack-proton-bridge`.
    #[must_use]
    pub fn has_both_own_paths(&self) -> bool {
        self.np_client_path
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(OWN_WIN_PATH))
            && self
                .freetrack_path
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(OWN_WIN_PATH))
    }

    /// Returns `true` if either TrackIR or FreeTrack points to a path other than
    /// `opentrack-proton-bridge`.
    #[must_use]
    pub fn has_other(&self) -> bool {
        self.np_client_path
            .as_deref()
            .is_some_and(|p| !is_own_registry_path(p))
            || self
                .freetrack_path
                .as_deref()
                .is_some_and(|p| !is_own_registry_path(p))
    }

    /// Returns a copy containing only non-`opentrack-proton-bridge` paths.
    #[must_use]
    pub fn other_only(&self) -> Self {
        Self {
            np_client_path: self
                .np_client_path
                .as_ref()
                .filter(|p| !is_own_registry_path(p))
                .cloned(),
            freetrack_path: self
                .freetrack_path
                .as_ref()
                .filter(|p| !is_own_registry_path(p))
                .cloned(),
        }
    }
}

impl fmt::Display for ExistingPaths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.np_client_path, &self.freetrack_path) {
            (Some(np), Some(ft)) if np.eq_ignore_ascii_case(ft) => write!(f, "{np}"),
            (Some(np), Some(ft)) => write!(f, "TrackIR={np}, FreeTrack={ft}"),
            (Some(np), None) => write!(f, "TrackIR={np}"),
            (None, Some(ft)) => write!(f, "FreeTrack={ft}"),
            (None, None) => write!(f, "(none)"),
        }
    }
}

/// Installation state of head-tracking bridges in a Wine/Proton prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallStatus {
    /// No TrackIR or FreeTrack bridge is configured in `user.reg`.
    NotInstalled,
    /// `opentrack-proton-bridge` DLLs and both registry keys are installed.
    Installed,
    /// Another TrackIR or FreeTrack client is already configured in `user.reg`.
    OtherInstalled(ExistingPaths),
}

/// Errors returned by the Wine/Proton installer.
#[derive(Debug, Error)]
pub enum WineInstallError {
    #[error(
        "DLL binary not found at `{0}` (build it first with `cargo build --release --manifest-path dll/Cargo.toml --target x86_64-pc-windows-gnu`)"
    )]
    DllNotFound(PathBuf),
    #[error("key table file not found at `{0}`")]
    KeysNotFound(PathBuf),
    #[error("prefix `{0}` does not contain a `drive_c` directory or `user.reg`")]
    InvalidPrefix(PathBuf),
    #[error(
        "another TrackIR/FreeTrack client is already configured in `{prefix}` ({existing}); re-run with `--force` to overwrite (original `user.reg` will be backed up)"
    )]
    OtherTrackerInstalled {
        prefix: PathBuf,
        existing: ExistingPaths,
    },
    #[error("filesystem error: {0}")]
    Io(#[from] io::Error),
}

/// A discovered Steam/Proton game prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPrefix {
    pub app_id: String,
    pub game_name: String,
    pub prefix_path: PathBuf,
    pub status: InstallStatus,
}

/// Returns candidate paths where the compiled `NPClient64.dll` may live.
#[must_use]
pub fn find_compiled_dll() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("dll/target/x86_64-pc-windows-gnu/release/NPClient64.dll"),
        PathBuf::from("dll/target/x86_64-pc-windows-gnu/debug/NPClient64.dll"),
        PathBuf::from("NPClient64.dll"),
    ];
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(NP_DLL_FILENAME));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        candidates.push(
            home.join(".local/share/opentrack-proton-bridge")
                .join(NP_DLL_FILENAME),
        );
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn canonical_or_raw(path: PathBuf) -> PathBuf {
    fs::canonicalize(&path).unwrap_or(path)
}

/// Discovers Proton game prefixes across native and Flatpak Steam installations.
#[must_use]
pub fn discover_steam_prefixes() -> Vec<DiscoveredPrefix> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let steam_roots = [
        home.join(".local/share/Steam"),
        home.join(".steam/steam"),
        home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
    ];

    let mut libraries: Vec<PathBuf> = Vec::new();
    for root in steam_roots {
        let steamapps = canonical_or_raw(root.join("steamapps"));
        if steamapps.is_dir() && !libraries.contains(&steamapps) {
            libraries.push(steamapps.clone());
        }
        let vdf = steamapps.join("libraryfolders.vdf");
        if let Ok(bytes) = fs::read(&vdf) {
            let text = String::from_utf8_lossy(&bytes);
            for lib in parse_vdf_library_paths(&text) {
                let sa = canonical_or_raw(lib.join("steamapps"));
                if sa.is_dir() && !libraries.contains(&sa) {
                    libraries.push(sa);
                }
            }
        }
    }

    let mut found = Vec::new();
    let mut seen_prefixes = HashSet::new();
    for steamapps in libraries {
        let compatdata = steamapps.join("compatdata");
        let Ok(entries) = fs::read_dir(&compatdata) else {
            continue;
        };
        for entry in entries.flatten() {
            let app_id = entry.file_name().to_string_lossy().into_owned();
            if app_id.is_empty() || !app_id.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let pfx = canonical_or_raw(entry.path().join("pfx"));
            if !pfx.join("drive_c").is_dir() || !pfx.join("user.reg").is_file() {
                continue;
            }
            if !seen_prefixes.insert(pfx.clone()) {
                continue;
            }
            let manifest = steamapps.join(format!("appmanifest_{app_id}.acf"));
            let game_name = fs::read(&manifest)
                .ok()
                .and_then(|bytes| parse_acf_name(&String::from_utf8_lossy(&bytes)))
                .unwrap_or_else(|| format!("Steam App {app_id}"));
            let status = prefix_install_status(&pfx);
            found.push(DiscoveredPrefix {
                app_id,
                game_name,
                prefix_path: pfx,
                status,
            });
        }
    }

    found.sort_by(|a, b| {
        a.game_name
            .cmp(&b.game_name)
            .then_with(|| a.app_id.cmp(&b.app_id))
    });
    found
}

fn validate_prefix(prefix: &Path) -> Result<PathBuf, WineInstallError> {
    let user_reg = prefix.join("user.reg");
    if !prefix.join("drive_c").is_dir() || !user_reg.is_file() {
        return Err(WineInstallError::InvalidPrefix(prefix.to_path_buf()));
    }
    Ok(user_reg)
}

fn is_same_file(src: &Path, dst: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(s), Ok(d)) = (fs::metadata(src), fs::metadata(dst)) {
            return s.dev() == d.dev() && s.ino() == d.ino();
        }
    }
    if let (Ok(canon_src), Ok(canon_dst)) = (fs::canonicalize(src), fs::canonicalize(dst)) {
        return canon_src == canon_dst;
    }
    false
}

fn write_file_replacing(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(meta) = dst.symlink_metadata()
        && !meta.is_dir()
    {
        fs::remove_file(dst)?;
    }
    fs::write(dst, bytes)
}

fn copy_if_different(src: &Path, dst: &Path) -> io::Result<()> {
    if let Ok(meta) = dst.symlink_metadata() {
        if !meta.file_type().is_symlink() && is_same_file(src, dst) {
            return Ok(());
        }
        // Remove symlinks (including broken ones) or read-only files so we replace
        // `dst` cleanly rather than writing through a symlink or failing with EACCES.
        if !meta.is_dir() {
            fs::remove_file(dst)?;
        }
    }
    fs::copy(src, dst)?;
    Ok(())
}

fn atomic_write_user_reg(prefix: &Path, user_reg: &Path, data: &[u8]) -> io::Result<()> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = prefix.join(format!(
        "user.reg.opentrack-proton-bridge.{}.{seq}.tmp",
        std::process::id()
    ));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    if let Err(err) = file.write_all(data) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, user_reg) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn write_one_time_backup(backup: &Path, data: &[u8]) -> io::Result<()> {
    match OpenOptions::new().write(true).create_new(true).open(backup) {
        Ok(mut file) => {
            if let Err(err) = file.write_all(data) {
                drop(file);
                let _ = fs::remove_file(backup);
                return Err(err);
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

/// Inspects `prefix` and reports whether `opentrack-proton-bridge`, another
/// TrackIR/FreeTrack client, or nothing is currently installed.
#[must_use]
pub fn prefix_install_status(prefix: &Path) -> InstallStatus {
    let existing = fs::read(prefix.join("user.reg"))
        .map(|bytes| detect_existing_paths_bytes(&bytes))
        .unwrap_or_default();

    let np_dll = prefix.join(DLL_SUBDIR).join(NP_DLL_FILENAME);
    let ft_dll = prefix.join(DLL_SUBDIR).join(FT_DLL_FILENAME);

    if existing.has_both_own_paths() && np_dll.is_file() && ft_dll.is_file() {
        InstallStatus::Installed
    } else if existing.has_other() {
        InstallStatus::OtherInstalled(existing)
    } else {
        InstallStatus::NotInstalled
    }
}

/// Returns `true` if both `NPClient64.dll` and `FreeTrackClient64.dll` and their
/// `user.reg` keys are present in `prefix`.
#[must_use]
pub fn is_installed_in_prefix(prefix: &Path) -> bool {
    prefix_install_status(prefix) == InstallStatus::Installed
}

enum DllPayload<'a> {
    Path(&'a Path),
    Bytes(&'a [u8]),
}

fn install_payload_to_prefix(
    prefix: &Path,
    payload: DllPayload<'_>,
    force: bool,
) -> Result<(), WineInstallError> {
    if let DllPayload::Path(dll_source) = payload
        && !dll_source.is_file()
    {
        return Err(WineInstallError::DllNotFound(dll_source.to_path_buf()));
    }
    let user_reg = validate_prefix(prefix)?;

    // Read `user.reg` before mutating files so a read failure or conflict check does not
    // leave a partial install.
    let original = fs::read(&user_reg)?;

    if !force {
        let existing = detect_existing_paths_bytes(&original);
        if existing.has_other() {
            return Err(WineInstallError::OtherTrackerInstalled {
                prefix: prefix.to_path_buf(),
                existing,
            });
        }
    }

    let target_dir = prefix.join(DLL_SUBDIR);
    fs::create_dir_all(&target_dir)?;
    let np_dst = target_dir.join(NP_DLL_FILENAME);
    let ft_dst = target_dir.join(FT_DLL_FILENAME);
    match payload {
        DllPayload::Path(dll_source) => {
            copy_if_different(dll_source, &np_dst)?;
            copy_if_different(dll_source, &ft_dst)?;
        }
        DllPayload::Bytes(dll_bytes) => {
            write_file_replacing(&np_dst, dll_bytes)?;
            write_file_replacing(&ft_dst, dll_bytes)?;
        }
    }

    // If the prefix does not already have a key table and a local `np_keys.csv` or
    // OpenTrack `facetracknoir supported games.csv` is found, copy it automatically.
    let target_keys = target_dir.join(KEYS_FILENAME);
    if target_keys.symlink_metadata().is_err() {
        let dll_dir_ref = match payload {
            DllPayload::Path(p) => Some(p),
            DllPayload::Bytes(_) => None,
        };
        if let Some(candidate) = find_auto_keys_path(dll_dir_ref) {
            let _ = copy_if_different(&candidate, &target_keys);
        }
    }

    // Create a one-time backup of user.reg before patching (atomic, never overwrites existing).
    let backup = prefix.join(REG_BACKUP_FILENAME);
    write_one_time_backup(&backup, &original)?;

    let patched = patch_user_reg_bytes(&original);
    atomic_write_user_reg(prefix, &user_reg, &patched)?;
    Ok(())
}

/// Installs `dll_source` as both `NPClient64.dll` and `FreeTrackClient64.dll` into `prefix`
/// and patches both NaturalPoint and FreeTrack registry keys in `user.reg`.
///
/// If another TrackIR/FreeTrack client is already configured in `user.reg`, returns
/// [`WineInstallError::OtherTrackerInstalled`] unless `force` is `true`.
pub fn install_to_prefix(
    prefix: &Path,
    dll_source: &Path,
    force: bool,
) -> Result<(), WineInstallError> {
    install_payload_to_prefix(prefix, DllPayload::Path(dll_source), force)
}

/// Installs `dll_bytes` (such as [`EMBEDDED_DLL_BYTES`]) as both `NPClient64.dll` and
/// `FreeTrackClient64.dll` into `prefix` and patches both registry keys in `user.reg`.
///
/// If another TrackIR/FreeTrack client is already configured in `user.reg`, returns
/// [`WineInstallError::OtherTrackerInstalled`] unless `force` is `true`.
pub fn install_bytes_to_prefix(
    prefix: &Path,
    dll_bytes: &[u8],
    force: bool,
) -> Result<(), WineInstallError> {
    install_payload_to_prefix(prefix, DllPayload::Bytes(dll_bytes), force)
}

fn find_auto_keys_in(
    dll_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    cwd: &Path,
    home: Option<&Path>,
    system_dirs: &[&Path],
) -> Option<PathBuf> {
    let mut candidates = Vec::with_capacity(8 + system_dirs.len());
    if let Some(dir) = dll_dir {
        candidates.push(dir.join(KEYS_FILENAME));
        candidates.push(dir.join(OPENTRACK_KEYS_FILENAME));
    }
    if let Some(dir) = exe_dir {
        candidates.push(dir.join(KEYS_FILENAME));
        candidates.push(dir.join(OPENTRACK_KEYS_FILENAME));
    }
    candidates.push(cwd.join(KEYS_FILENAME));
    candidates.push(cwd.join(OPENTRACK_KEYS_FILENAME));
    candidates.push(cwd.join("dll").join(KEYS_FILENAME));
    if let Some(home_dir) = home {
        candidates.push(
            home_dir
                .join(".local/share/opentrack/settings")
                .join(OPENTRACK_KEYS_FILENAME),
        );
    }
    for sys_dir in system_dirs {
        candidates.push(sys_dir.join(OPENTRACK_KEYS_FILENAME));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Searches standard local and OpenTrack installation paths for a TrackIR Enhanced key CSV
/// (`np_keys.csv` or `facetracknoir supported games.csv`).
#[must_use]
pub fn find_auto_keys_path(dll_source: Option<&Path>) -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok();
    let exe_dir = exe_path.as_deref().and_then(Path::parent);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let system_dirs = [
        Path::new("/usr/share/doc/opentrack/settings"),
        Path::new("/usr/share/opentrack/settings"),
        Path::new("/usr/local/share/doc/opentrack/settings"),
        Path::new("/usr/local/share/opentrack/settings"),
    ];
    find_auto_keys_in(
        dll_source.and_then(Path::parent),
        exe_dir,
        Path::new("."),
        home.as_deref(),
        &system_dirs,
    )
}

/// Copies a TrackIR Enhanced Mode key CSV (`np_keys.csv` or OpenTrack `facetracknoir supported games.csv`)
/// into `<prefix>/drive_c/opentrack-proton-bridge/np_keys.csv`.
pub fn install_keys_to_prefix(prefix: &Path, keys_source: &Path) -> Result<(), WineInstallError> {
    if !keys_source.is_file() {
        return Err(WineInstallError::KeysNotFound(keys_source.to_path_buf()));
    }
    let _ = validate_prefix(prefix)?;
    let target_dir = prefix.join(DLL_SUBDIR);
    fs::create_dir_all(&target_dir)?;
    copy_if_different(keys_source, &target_dir.join(KEYS_FILENAME))?;
    Ok(())
}

/// Inspects `<prefix>/user.reg.opentrack-proton-bridge.bak` (if present) and returns
/// any non-`opentrack-proton-bridge` TrackIR/FreeTrack paths recorded in it.
#[must_use]
pub fn backup_other_paths(prefix: &Path) -> Option<ExistingPaths> {
    let bytes = fs::read(prefix.join(REG_BACKUP_FILENAME)).ok()?;
    let existing = detect_existing_paths_bytes(&bytes);
    existing.has_other().then_some(existing)
}

/// Removes `NPClient64.dll`, `FreeTrackClient64.dll`, `np_keys.csv`, and their registry sections
/// from `prefix`.
pub fn uninstall_from_prefix(prefix: &Path) -> Result<(), WineInstallError> {
    uninstall_from_prefix_with_restore(prefix, false)?;
    Ok(())
}

/// Removes `NPClient64.dll`, `FreeTrackClient64.dll`, `np_keys.csv`, and `opentrack-proton-bridge`
/// registry sections from `prefix`.
///
/// When `restore_from_backup` is `true` and `user.reg` does not already have another active
/// tracker, restores the previous `NPClient Location` and `FreetrackClient` sections from
/// `user.reg.opentrack-proton-bridge.bak` (and removes the backup file). Returns `Ok(true)` if
/// previous sections were restored, `Ok(false)` otherwise.
pub fn uninstall_from_prefix_with_restore(
    prefix: &Path,
    restore_from_backup: bool,
) -> Result<bool, WineInstallError> {
    let user_reg = validate_prefix(prefix)?;
    let original = fs::read(&user_reg)?;

    let target_dir = prefix.join(DLL_SUBDIR);
    for name in [NP_DLL_FILENAME, FT_DLL_FILENAME, KEYS_FILENAME] {
        let file = target_dir.join(name);
        if let Ok(meta) = file.symlink_metadata()
            && !meta.is_dir()
        {
            fs::remove_file(&file)?;
        }
    }
    let _ = fs::remove_dir(&target_dir);

    let mut cleaned = remove_own_sections_from_user_reg_bytes(&original);
    let mut restored = false;

    if restore_from_backup && !detect_existing_paths_bytes(&original).has_other() {
        let backup_path = prefix.join(REG_BACKUP_FILENAME);
        if let Ok(backup_bytes) = fs::read(&backup_path)
            && detect_existing_paths_bytes(&backup_bytes).has_other()
        {
            let restored_sections = extract_managed_sections_bytes(&backup_bytes);
            if !restored_sections.is_empty() {
                cleaned = remove_section_from_user_reg_bytes(&original);
                while cleaned.ends_with(b"\n") || cleaned.ends_with(b"\r") {
                    cleaned.pop();
                }
                if !cleaned.is_empty() {
                    cleaned.extend_from_slice(b"\n\n");
                }
                cleaned.extend_from_slice(&restored_sections);
                cleaned.push(b'\n');
                restored = true;
            }
        }
    }

    atomic_write_user_reg(prefix, &user_reg, &cleaned)?;
    if restored {
        let _ = fs::remove_file(prefix.join(REG_BACKUP_FILENAME));
    }
    Ok(restored)
}

/// Extracts `"path"` values from Steam's `libraryfolders.vdf`.
fn parse_vdf_library_paths(vdf: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in vdf.lines() {
        if let Some((key, val)) = parse_quoted_pair(line)
            && key.eq_ignore_ascii_case("path")
            && !val.is_empty()
        {
            out.push(PathBuf::from(val));
        }
    }
    out
}

/// Extracts `"name"` from a Steam `appmanifest_<appid>.acf`.
fn parse_acf_name(acf: &str) -> Option<String> {
    for line in acf.lines() {
        if let Some((key, val)) = parse_quoted_pair(line)
            && key.eq_ignore_ascii_case("name")
            && !val.is_empty()
        {
            return Some(val);
        }
    }
    None
}

fn parse_quoted_pair(line: &str) -> Option<(String, String)> {
    let mut parts = Vec::with_capacity(2);
    let mut chars = line.trim_start().chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' && chars.peek() == Some(&'/') {
            break;
        }
        if c == '"' {
            let mut s = String::new();
            let mut escaped = false;
            let mut closed = false;
            for inner in chars.by_ref() {
                if escaped {
                    s.push(inner);
                    escaped = false;
                } else if inner == '\\' {
                    escaped = true;
                } else if inner == '"' {
                    closed = true;
                    break;
                } else {
                    s.push(inner);
                }
            }
            if !closed {
                return None;
            }
            parts.push(s);
            if parts.len() == 2 {
                return Some((parts.remove(0), parts.remove(0)));
            }
        }
    }
    None
}

fn trim_ascii_start(mut line: &[u8]) -> &[u8] {
    while let Some((&b, rest)) = line.split_first() {
        if b.is_ascii_whitespace() {
            line = rest;
        } else {
            break;
        }
    }
    line
}

fn trim_ascii(mut line: &[u8]) -> &[u8] {
    line = trim_ascii_start(line);
    while let Some((&b, rest)) = line.split_last() {
        if b.is_ascii_whitespace() {
            line = rest;
        } else {
            break;
        }
    }
    line
}

fn split_reg_lines(content: &[u8]) -> impl Iterator<Item = &[u8]> {
    let bytes = content.strip_suffix(b"\n").unwrap_or(content);
    bytes
        .split(|&b| b == b'\n')
        .filter(|_| !content.is_empty())
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

fn section_header_matches_bytes(line: &[u8], expected: &[u8]) -> bool {
    let trimmed = trim_ascii_start(line);
    if !trimmed.starts_with(b"[") {
        return false;
    }
    let Some(close) = trimmed.iter().position(|&b| b == b']') else {
        return false;
    };
    trimmed[..=close].eq_ignore_ascii_case(expected)
}

/// Returns `true` if `line` is the exact (case-insensitive) NaturalPoint or FreeTrack
/// section header (ignoring any trailing Wine timestamp, and NOT matching subkeys).
fn is_managed_section_header_bytes(line: &[u8]) -> bool {
    section_header_matches_bytes(line, REG_NP_SECTION_HEADER.as_bytes())
        || section_header_matches_bytes(line, REG_FT_SECTION_HEADER.as_bytes())
}

fn is_own_registry_path(path: &str) -> bool {
    path.trim_end_matches('\\')
        .eq_ignore_ascii_case(OWN_WIN_PATH.trim_end_matches('\\'))
}

enum RegPathValue {
    Set(String),
    Deleted,
}

/// Parses a `"Path"="..."` (or `"Path"=-`) line from a Wine `user.reg` file.
fn parse_reg_path_value(trimmed: &[u8]) -> Option<RegPathValue> {
    if trimmed.len() < 7 || !trimmed[..6].eq_ignore_ascii_case(b"\"Path\"") {
        return None;
    }
    let rest = trim_ascii_start(&trimmed[6..]);
    let rest = rest.strip_prefix(b"=")?;
    let rest = trim_ascii_start(rest);
    if rest == b"-" {
        return Some(RegPathValue::Deleted);
    }
    let inner = rest.strip_prefix(b"\"")?;
    let mut out = Vec::with_capacity(inner.len());
    let mut escaped = false;
    let mut closed = false;
    for &b in inner {
        if escaped {
            out.push(b);
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            closed = true;
            break;
        } else {
            out.push(b);
        }
    }
    if !closed {
        return None;
    }
    Some(RegPathValue::Set(
        String::from_utf8_lossy(&out).into_owned(),
    ))
}

fn detect_existing_paths_bytes(content: &[u8]) -> ExistingPaths {
    let mut in_np = false;
    let mut in_ft = false;
    let mut np_client_path = None;
    let mut freetrack_path = None;

    for line in split_reg_lines(content) {
        let trimmed = trim_ascii(line);
        if trimmed.starts_with(b"[") {
            in_np = section_header_matches_bytes(trimmed, REG_NP_SECTION_HEADER.as_bytes());
            in_ft = section_header_matches_bytes(trimmed, REG_FT_SECTION_HEADER.as_bytes());
        } else if (in_np || in_ft)
            && let Some(val) = parse_reg_path_value(trimmed)
        {
            let parsed = match val {
                RegPathValue::Set(s) if !s.is_empty() => Some(s),
                RegPathValue::Set(_) | RegPathValue::Deleted => None,
            };
            if in_np {
                np_client_path = parsed;
            } else if in_ft {
                freetrack_path = parsed;
            }
        }
    }

    ExistingPaths {
        np_client_path,
        freetrack_path,
    }
}

#[cfg(test)]
fn has_both_paths_in_sections_bytes(content: &[u8]) -> bool {
    detect_existing_paths_bytes(content).has_both_own_paths()
}

fn remove_own_sections_from_user_reg_bytes(content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len());
    let mut managed_buf: Vec<&[u8]> = Vec::new();
    let mut in_managed = false;
    let mut section_is_own = false;

    let flush = |buf: &mut Vec<&[u8]>, is_own: bool, out: &mut Vec<u8>| {
        if !is_own {
            for l in buf.iter() {
                out.extend_from_slice(l);
                out.push(b'\n');
            }
        }
        buf.clear();
    };

    for line in split_reg_lines(content) {
        let trimmed = trim_ascii(line);
        if trimmed.starts_with(b"[") {
            if in_managed {
                flush(&mut managed_buf, section_is_own, &mut out);
            }
            in_managed = is_managed_section_header_bytes(trimmed);
            section_is_own = false;
        }
        if in_managed {
            if let Some(val) = parse_reg_path_value(trimmed) {
                section_is_own = match val {
                    RegPathValue::Set(s) => is_own_registry_path(&s),
                    RegPathValue::Deleted => false,
                };
            }
            managed_buf.push(line);
        } else {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    if in_managed {
        flush(&mut managed_buf, section_is_own, &mut out);
    }
    out
}

fn extract_managed_sections_bytes(content: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut current: Vec<&[u8]> = Vec::new();
    let mut in_managed = false;

    let flush = |section: &mut Vec<&[u8]>, out: &mut Vec<u8>| {
        while section.last().is_some_and(|l| trim_ascii(l).is_empty()) {
            section.pop();
        }
        if !section.is_empty() {
            if !out.is_empty() {
                out.extend_from_slice(b"\n\n");
            }
            for (i, line) in section.iter().enumerate() {
                if i > 0 {
                    out.push(b'\n');
                }
                out.extend_from_slice(line);
            }
        }
        section.clear();
    };

    for line in split_reg_lines(content) {
        let trimmed = trim_ascii(line);
        if trimmed.starts_with(b"[") {
            if in_managed {
                flush(&mut current, &mut out);
            }
            in_managed = is_managed_section_header_bytes(trimmed);
        }
        if in_managed {
            current.push(line);
        }
    }
    if in_managed {
        flush(&mut current, &mut out);
    }
    out
}

fn patch_user_reg_bytes(content: &[u8]) -> Vec<u8> {
    let mut cleaned = remove_section_from_user_reg_bytes(content);
    while cleaned.ends_with(b"\n") || cleaned.ends_with(b"\r") {
        cleaned.pop();
    }
    if !cleaned.is_empty() {
        cleaned.extend_from_slice(b"\n\n");
    }
    cleaned.extend_from_slice(REG_NP_SECTION_HEADER.as_bytes());
    cleaned.extend_from_slice(b" 1700000000\n#time=1da000000000000\n");
    cleaned.extend_from_slice(REG_PATH_LINE.as_bytes());
    cleaned.extend_from_slice(b"\n\n");
    cleaned.extend_from_slice(REG_FT_SECTION_HEADER.as_bytes());
    cleaned.extend_from_slice(b" 1700000000\n#time=1da000000000000\n");
    cleaned.extend_from_slice(REG_PATH_LINE.as_bytes());
    cleaned.push(b'\n');
    cleaned
}

fn remove_section_from_user_reg_bytes(content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len());
    let mut skipping = false;
    for line in split_reg_lines(content) {
        let trimmed = trim_ascii_start(line);
        if trimmed.starts_with(b"[") {
            skipping = is_managed_section_header_bytes(trimmed);
        }
        if !skipping {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    out
}

/// Idempotently sets both `NPClient Location` and `FreetrackClient` -> `C:\opentrack-proton-bridge\`
/// in a Wine `user.reg` string.
#[must_use]
pub fn patch_user_reg(content: &str) -> String {
    let patched = patch_user_reg_bytes(content.as_bytes());
    String::from_utf8(patched)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Removes any existing `NPClient Location` and `FreetrackClient` sections
/// (case-insensitive, preserving subkeys).
#[must_use]
pub fn remove_section_from_user_reg(content: &str) -> String {
    let cleaned = remove_section_from_user_reg_bytes(content.as_bytes());
    String::from_utf8(cleaned)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vdf_libraries_and_acf_name_with_escapes() {
        let vdf = r#"
        "libraryfolders"
        {
            "0"
            {
                "path"      "/home/user/.local/share/Steam"
            }
            "1"
            {
                "path"      "/mnt/games/SteamLibrary"
            }
        }
        "#;
        let paths = parse_vdf_library_paths(vdf);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/user/.local/share/Steam"),
                PathBuf::from("/mnt/games/SteamLibrary"),
            ]
        );

        let acf = r#"
        "AppState"
        {
            "appid"     "223750"
            "name"      "DCS \"World\" Steam Edition"
        }
        "#;
        assert_eq!(
            parse_acf_name(acf).as_deref(),
            Some("DCS \"World\" Steam Edition")
        );
    }

    #[test]
    fn patch_and_remove_user_reg_handles_casing_subkeys_and_idempotency() {
        let base = concat!(
            "WINE REGISTRY Version 2\n\n",
            "[Software\\\\NaturalPoint\\\\NaturalPoint\\\\NPClient Location] 100\n",
            "\"Path\"=\"C:\\\\old\\\\\"\n\n",
            "[Software\\\\NaturalPoint\\\\NATURALPOINT\\\\NPClient Location\\\\SubKey] 100\n",
            "\"Keep\"=\"yes\"\n",
        );
        let once = patch_user_reg(base);
        assert!(has_both_paths_in_sections_bytes(once.as_bytes()));
        assert!(once.contains(REG_FT_SECTION_HEADER));
        assert!(once.contains("SubKey"));
        assert!(!once.contains("C:\\\\old\\\\"));

        let twice = patch_user_reg(&once);
        assert_eq!(
            once, twice,
            "repeated patching must not accumulate blank lines"
        );

        let removed = remove_section_from_user_reg(&twice);
        assert!(!has_both_paths_in_sections_bytes(removed.as_bytes()));
        assert!(!removed.contains(REG_FT_SECTION_HEADER));
        assert!(removed.contains("SubKey"));

        let from_empty = patch_user_reg("");
        assert!(!from_empty.starts_with('\n'));
        assert!(has_both_paths_in_sections_bytes(from_empty.as_bytes()));
    }

    #[test]
    fn parse_quoted_pair_ignores_comments_and_unclosed_quotes() {
        assert!(parse_quoted_pair(r#"  // "path" "/ignored""#).is_none());
        assert!(parse_quoted_pair(r#"  "path" // "/ignored""#).is_none());
        assert!(parse_quoted_pair(r#"  "path" "/unclosed"#).is_none());
        assert_eq!(
            parse_quoted_pair(r#"  "path" "C:\\Games\\Steam""#),
            Some(("path".to_owned(), r"C:\Games\Steam".to_owned()))
        );
    }

    #[test]
    fn install_keys_returns_keys_not_found_for_missing_file() {
        let missing = Path::new("/nonexistent/opentrack-proton-bridge/missing_keys.csv");
        let err = install_keys_to_prefix(Path::new("/tmp"), missing);
        assert!(matches!(err, Err(WineInstallError::KeysNotFound(_))));
    }

    #[test]
    fn install_uninstall_preserves_non_utf8_and_prevents_self_copy_truncation()
    -> Result<(), Box<dyn std::error::Error>> {
        let unique = format!("opentrack-proton-bridge-test-{}", std::process::id());
        let root = std::env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&root);
        let pfx = root.join("pfx");
        fs::create_dir_all(pfx.join("drive_c"))?;

        // Include invalid UTF-8 (Latin-1 `0xe9` = 'é') inside an unrelated Wine registry key.
        let original_reg: &[u8] =
            b"WINE REGISTRY Version 2\n\n[Software\\\\Legacy] 100\n\"Name\"=\"Caf\xe9\"\n";
        let user_reg = pfx.join("user.reg");
        fs::write(&user_reg, original_reg)?;

        let dll_src = root.join("NPClient64.dll");
        fs::write(&dll_src, b"MZ-dummy-dll-payload")?;
        let keys_src = root.join("custom_keys.csv");
        fs::write(&keys_src, b"1130,0x11223344,0x55667788\n")?;

        assert!(!is_installed_in_prefix(&pfx));
        install_to_prefix(&pfx, &dll_src, false)?;
        assert!(is_installed_in_prefix(&pfx));

        // Backup preserves original bytes verbatim.
        assert_eq!(fs::read(pfx.join(REG_BACKUP_FILENAME))?, original_reg);
        // Patched user.reg still preserves the non-UTF-8 bytes verbatim.
        let patched_bytes = fs::read(&user_reg)?;
        assert!(patched_bytes.windows(4).any(|w| w == b"Caf\xe9"));

        // Re-installing from the already-installed DLL path (and via hardlink) must not truncate.
        let installed_np = pfx.join(DLL_SUBDIR).join(NP_DLL_FILENAME);
        install_to_prefix(&pfx, &installed_np, false)?;
        assert_eq!(fs::read(&installed_np)?, b"MZ-dummy-dll-payload");

        let hardlink_dll = root.join("hardlink_np.dll");
        fs::hard_link(&installed_np, &hardlink_dll)?;
        install_to_prefix(&pfx, &hardlink_dll, false)?;
        assert_eq!(fs::read(&installed_np)?, b"MZ-dummy-dll-payload");

        // Backup must remain unchanged after repeated installs.
        assert_eq!(fs::read(pfx.join(REG_BACKUP_FILENAME))?, original_reg);

        // Installing keys (and re-installing from destination) preserves key contents.
        install_keys_to_prefix(&pfx, &keys_src)?;
        let installed_keys = pfx.join(DLL_SUBDIR).join(KEYS_FILENAME);
        install_keys_to_prefix(&pfx, &installed_keys)?;
        assert_eq!(fs::read(&installed_keys)?, b"1130,0x11223344,0x55667788\n");

        // Unrelated user files inside `drive_c/opentrack-proton-bridge` are preserved on uninstall.
        let unrelated = pfx.join(DLL_SUBDIR).join("user_notes.txt");
        fs::write(&unrelated, b"keep me")?;

        // Uninstall removes DLLs, keys, and managed registry sections without removing user files.
        uninstall_from_prefix(&pfx)?;
        assert!(!is_installed_in_prefix(&pfx));
        assert!(!installed_np.exists());
        assert!(!installed_keys.exists());
        assert_eq!(fs::read(&unrelated)?, b"keep me");
        let cleaned_bytes = fs::read(&user_reg)?;
        assert!(cleaned_bytes.windows(4).any(|w| w == b"Caf\xe9"));
        assert!(!has_both_paths_in_sections_bytes(&cleaned_bytes));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn error_variants_and_crlf_reg_handling() {
        let missing_dll = Path::new("/nonexistent/opentrack-proton-bridge/NPClient64.dll");
        assert!(matches!(
            install_to_prefix(Path::new("/tmp"), missing_dll, false),
            Err(WineInstallError::DllNotFound(_))
        ));
        assert!(matches!(
            uninstall_from_prefix(Path::new("/nonexistent/opentrack-proton-bridge/pfx")),
            Err(WineInstallError::InvalidPrefix(_))
        ));

        let crlf = "WINE REGISTRY Version 2\r\n\r\n[Software\\\\Other] 100\r\n\"A\"=\"B\"\r\n";
        let patched = patch_user_reg(crlf);
        assert!(has_both_paths_in_sections_bytes(patched.as_bytes()));
        assert!(patched.contains("[Software\\\\Other] 100\n\"A\"=\"B\""));

        // Partial install (only one section) and last-wins override must return false.
        let only_np = format!("{REG_NP_SECTION_HEADER} 100\n{REG_PATH_LINE}\n");
        assert!(!has_both_paths_in_sections_bytes(only_np.as_bytes()));
        let overridden =
            format!("{patched}\n{REG_FT_SECTION_HEADER} 200\n\"Path\"=\"C:\\\\other\\\\\"\n");
        assert!(!has_both_paths_in_sections_bytes(overridden.as_bytes()));
        let same_section_override = format!("{patched}\"Path\"=\"C:\\\\other\\\\\"\n");
        assert!(!has_both_paths_in_sections_bytes(
            same_section_override.as_bytes()
        ));
    }

    #[cfg(unix)]
    #[test]
    fn copy_if_different_replaces_symlinks_and_readonly_files()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = std::env::temp_dir().join(format!(
            "opentrack-proton-bridge-copy-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;

        let src = root.join("src.bin");
        fs::write(&src, b"new-payload")?;

        // 1. Valid symlink destination: symlink is replaced, target is untouched.
        let sym_target = root.join("target.bin");
        fs::write(&sym_target, b"keep-target")?;
        let sym_dst = root.join("valid_sym.bin");
        symlink(&sym_target, &sym_dst)?;
        copy_if_different(&src, &sym_dst)?;
        assert!(!sym_dst.symlink_metadata()?.file_type().is_symlink());
        assert_eq!(fs::read(&sym_dst)?, b"new-payload");
        assert_eq!(fs::read(&sym_target)?, b"keep-target");

        // 2. Broken symlink destination: replaced cleanly.
        let broken_dst = root.join("broken_sym.bin");
        symlink(root.join("nonexistent_dir/missing.bin"), &broken_dst)?;
        copy_if_different(&src, &broken_dst)?;
        assert_eq!(fs::read(&broken_dst)?, b"new-payload");

        // 3. Read-only destination file: replaced cleanly.
        let ro_dst = root.join("readonly.bin");
        fs::write(&ro_dst, b"old-ro")?;
        fs::set_permissions(&ro_dst, fs::Permissions::from_mode(0o444))?;
        copy_if_different(&src, &ro_dst)?;
        assert_eq!(fs::read(&ro_dst)?, b"new-payload");

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn detects_other_tracker_blocks_without_force_and_preserves_on_uninstall()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "opentrack-proton-bridge-other-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let pfx = root.join("pfx");
        fs::create_dir_all(pfx.join("drive_c"))?;

        let other_reg = concat!(
            "WINE REGISTRY Version 2\n\n",
            "[Software\\\\NaturalPoint\\\\NATURALPOINT\\\\NPClient Location] 100\n",
            "\"Path\"=\"C:\\\\other-tracker\\\\\"\n\n",
            "[Software\\\\Freetrack\\\\FreetrackClient] 100\n",
            "\"Path\"=\"C:\\\\other-tracker\\\\\"\n",
        );
        let user_reg = pfx.join("user.reg");
        fs::write(&user_reg, other_reg)?;

        let dll_src = root.join("NPClient64.dll");
        fs::write(&dll_src, b"MZ-dummy-dll")?;

        // Status detects the other installation and formats cleanly.
        let status = prefix_install_status(&pfx);
        assert_eq!(
            status,
            InstallStatus::OtherInstalled(ExistingPaths {
                np_client_path: Some(r"C:\other-tracker\".to_owned()),
                freetrack_path: Some(r"C:\other-tracker\".to_owned()),
            })
        );
        if let InstallStatus::OtherInstalled(existing) = &status {
            assert_eq!(existing.to_string(), r"C:\other-tracker\");
        }
        let mixed = ExistingPaths {
            np_client_path: Some(OWN_WIN_PATH.to_owned()),
            freetrack_path: Some(r"C:\other-tracker\".to_owned()),
        };
        assert_eq!(
            mixed.other_only().to_string(),
            r"FreeTrack=C:\other-tracker\"
        );

        // Installing without `--force` fails and leaves prefix untouched.
        let err = install_to_prefix(&pfx, &dll_src, false);
        assert!(matches!(
            err,
            Err(WineInstallError::OtherTrackerInstalled { .. })
        ));
        assert!(!pfx.join(DLL_SUBDIR).exists());
        assert_eq!(fs::read_to_string(&user_reg)?, other_reg);

        // Uninstalling when another tracker is active must NOT remove its registry keys.
        uninstall_from_prefix(&pfx)?;
        assert_eq!(fs::read_to_string(&user_reg)?, other_reg);

        // Installing with `--force` succeeds, backs up original user.reg, and updates status.
        install_to_prefix(&pfx, &dll_src, true)?;
        assert_eq!(prefix_install_status(&pfx), InstallStatus::Installed);
        assert_eq!(
            fs::read_to_string(pfx.join(REG_BACKUP_FILENAME))?,
            other_reg
        );
        assert_eq!(
            backup_other_paths(&pfx),
            Some(ExistingPaths {
                np_client_path: Some(r"C:\other-tracker\".to_owned()),
                freetrack_path: Some(r"C:\other-tracker\".to_owned()),
            })
        );

        // Simulate an unrelated game setting written to user.reg while bridge was installed.
        let mut reg_during_use = fs::read_to_string(&user_reg)?;
        reg_during_use.push_str("\n[Software\\\\SomeGame] 200\n\"Vol\"=\"80\"\n");
        fs::write(&user_reg, &reg_during_use)?;

        // Uninstalling with restore=true restores the previous tracker's registry sections,
        // preserves unrelated post-install edits, and removes the backup file.
        let restored = uninstall_from_prefix_with_restore(&pfx, true)?;
        assert!(restored);
        assert!(!pfx.join(REG_BACKUP_FILENAME).exists());
        assert_eq!(
            prefix_install_status(&pfx),
            InstallStatus::OtherInstalled(ExistingPaths {
                np_client_path: Some(r"C:\other-tracker\".to_owned()),
                freetrack_path: Some(r"C:\other-tracker\".to_owned()),
            })
        );
        let final_reg = fs::read_to_string(&user_reg)?;
        assert!(final_reg.contains("[Software\\\\SomeGame] 200"));
        assert!(final_reg.contains(r#""Path"="C:\\other-tracker\\""#));
        assert!(!final_reg.contains("opentrack-proton-bridge"));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn embedded_dll_is_valid_pe_and_installs_via_bytes() -> Result<(), Box<dyn std::error::Error>> {
        assert!(EMBEDDED_DLL_BYTES.starts_with(b"MZ"));

        let root = std::env::temp_dir().join(format!(
            "opentrack-proton-bridge-embed-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let pfx = root.join("pfx");
        fs::create_dir_all(pfx.join("drive_c"))?;
        fs::write(pfx.join("user.reg"), "WINE REGISTRY Version 2\n")?;

        install_bytes_to_prefix(&pfx, EMBEDDED_DLL_BYTES, false)?;
        assert_eq!(prefix_install_status(&pfx), InstallStatus::Installed);
        assert_eq!(
            fs::read(pfx.join(DLL_SUBDIR).join(NP_DLL_FILENAME))?,
            EMBEDDED_DLL_BYTES
        );
        assert_eq!(
            fs::read(pfx.join(DLL_SUBDIR).join(FT_DLL_FILENAME))?,
            EMBEDDED_DLL_BYTES
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn restore_avoids_duplicate_sections_and_respects_deleted_path()
    -> Result<(), Box<dyn std::error::Error>> {
        // A managed section whose `"Path"` was explicitly deleted (`"Path"=-`) must not be
        // treated as owned by `opentrack-proton-bridge`.
        let deleted_path_reg = concat!(
            "WINE REGISTRY Version 2\n\n",
            "[Software\\\\Freetrack\\\\FreetrackClient] 100\n",
            "\"Path\"=\"C:\\\\opentrack-proton-bridge\\\\\"\n",
            "\"Path\"=-\n",
            "\"Custom\"=\"keep\"\n",
        );
        let kept = String::from_utf8(remove_own_sections_from_user_reg_bytes(
            deleted_path_reg.as_bytes(),
        ))?;
        assert!(kept.contains("\"Custom\"=\"keep\""));

        let root = std::env::temp_dir().join(format!(
            "opentrack-proton-bridge-restore-edge-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let pfx = root.join("pfx");
        fs::create_dir_all(pfx.join("drive_c"))?;

        // Backup has another tracker; current user.reg has an empty managed section (no Path)
        // plus our FreeTrack section. Restoring must not duplicate the NPClient Location header.
        let backup_reg = concat!(
            "WINE REGISTRY Version 2\n\n",
            "[Software\\\\NaturalPoint\\\\NATURALPOINT\\\\NPClient Location] 100\n",
            "\"Path\"=\"C:\\\\other-tracker\\\\\"\n",
        );
        let current_reg = concat!(
            "WINE REGISTRY Version 2\n\n",
            "[Software\\\\NaturalPoint\\\\NATURALPOINT\\\\NPClient Location] 200\n",
            "\"Empty\"=\"1\"\n\n",
            "[Software\\\\Freetrack\\\\FreetrackClient] 200\n",
            "\"Path\"=\"C:\\\\opentrack-proton-bridge\\\\\"\n",
        );
        let user_reg = pfx.join("user.reg");
        fs::write(&user_reg, current_reg)?;
        fs::write(pfx.join(REG_BACKUP_FILENAME), backup_reg)?;

        let restored = uninstall_from_prefix_with_restore(&pfx, true)?;
        assert!(restored);
        let final_reg = fs::read_to_string(&user_reg)?;
        assert_eq!(
            final_reg
                .matches("[Software\\\\NaturalPoint\\\\NATURALPOINT\\\\NPClient Location]")
                .count(),
            1
        );
        assert!(final_reg.contains(r#""Path"="C:\\other-tracker\\""#));
        assert!(!final_reg.contains("opentrack-proton-bridge"));

        // If a backup has only non-other/empty managed sections, restore=true must be a no-op
        // and leave the backup untouched.
        fs::write(
            pfx.join(REG_BACKUP_FILENAME),
            concat!(
                "WINE REGISTRY Version 2\n\n",
                "[Software\\\\Freetrack\\\\FreetrackClient] 100\n",
                "\"Path\"=\"C:\\\\opentrack-proton-bridge\\\\\"\n",
            ),
        )?;
        fs::write(&user_reg, "WINE REGISTRY Version 2\n")?;
        let restored_own = uninstall_from_prefix_with_restore(&pfx, true)?;
        assert!(!restored_own);
        assert!(pfx.join(REG_BACKUP_FILENAME).exists());

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn find_auto_keys_respects_precedence_and_preserves_existing_prefix_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "opentrack-proton-bridge-autokeys-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);

        let dll_dir = root.join("dll_dir");
        let exe_dir = root.join("exe_dir");
        let cwd_dir = root.join("cwd_dir");
        let home_dir = root.join("home_dir");
        let sys_dir = root.join("sys_dir");
        for d in [
            &dll_dir,
            &exe_dir,
            &cwd_dir.join("dll"),
            &home_dir.join(".local/share/opentrack/settings"),
            &sys_dir,
        ] {
            fs::create_dir_all(d)?;
        }

        let sys_slice = [sys_dir.as_path()];
        let lookup = |dll: Option<&Path>| {
            find_auto_keys_in(dll, Some(&exe_dir), &cwd_dir, Some(&home_dir), &sys_slice)
        };

        // Empty directories return None.
        assert_eq!(lookup(Some(&dll_dir)), None);

        // Lowest priority: system OpenTrack settings dir.
        let sys_csv = sys_dir.join(OPENTRACK_KEYS_FILENAME);
        fs::write(&sys_csv, b"sys")?;
        assert_eq!(lookup(Some(&dll_dir)), Some(sys_csv));

        // User ~/.local/share/opentrack/settings overrides system dir.
        let home_csv = home_dir
            .join(".local/share/opentrack/settings")
            .join(OPENTRACK_KEYS_FILENAME);
        fs::write(&home_csv, b"home")?;
        assert_eq!(lookup(Some(&dll_dir)), Some(home_csv));

        // CWD `dll/np_keys.csv` overrides home OpenTrack dir.
        let cwd_dll_csv = cwd_dir.join("dll").join(KEYS_FILENAME);
        fs::write(&cwd_dll_csv, b"cwd_dll")?;
        assert_eq!(lookup(Some(&dll_dir)), Some(cwd_dll_csv));

        // CWD `np_keys.csv` overrides `dll/np_keys.csv`.
        let cwd_csv = cwd_dir.join(KEYS_FILENAME);
        fs::write(&cwd_csv, b"cwd")?;
        assert_eq!(lookup(Some(&dll_dir)), Some(cwd_csv));

        // Exe dir overrides CWD.
        let exe_csv = exe_dir.join(KEYS_FILENAME);
        fs::write(&exe_csv, b"exe")?;
        assert_eq!(lookup(Some(&dll_dir)), Some(exe_csv));

        // DLL dir OpenTrack CSV overrides exe dir.
        let dll_ot_csv = dll_dir.join(OPENTRACK_KEYS_FILENAME);
        fs::write(&dll_ot_csv, b"dll_ot")?;
        assert_eq!(lookup(Some(&dll_dir)), Some(dll_ot_csv));

        // DLL dir `np_keys.csv` has highest priority.
        let dll_np_csv = dll_dir.join(KEYS_FILENAME);
        fs::write(&dll_np_csv, b"1130,0x11111111,0x22222222\n")?;
        assert_eq!(lookup(Some(&dll_dir)), Some(dll_np_csv.clone()));

        // `install_to_prefix` auto-copies from `dll_dir` when prefix has no keys,
        // and preserves existing keys on subsequent installs.
        let pfx = root.join("pfx");
        fs::create_dir_all(pfx.join("drive_c"))?;
        fs::write(pfx.join("user.reg"), "WINE REGISTRY Version 2\n")?;
        let dll_src = dll_dir.join(NP_DLL_FILENAME);
        fs::write(&dll_src, b"MZ-dummy")?;

        install_to_prefix(&pfx, &dll_src, false)?;
        let installed_keys = pfx.join(DLL_SUBDIR).join(KEYS_FILENAME);
        assert_eq!(fs::read(&installed_keys)?, b"1130,0x11111111,0x22222222\n");

        fs::write(&installed_keys, b"custom-user-keys\n")?;
        install_to_prefix(&pfx, &dll_src, false)?;
        assert_eq!(fs::read(&installed_keys)?, b"custom-user-keys\n");

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
