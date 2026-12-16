pub mod blake2b;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const MANAGED_BEGIN: &str = "# BEGIN conchy-snap-boot";
pub const MANAGED_END: &str = "# END conchy-snap-boot";
pub const KERNEL_CONF_REL_PATH: &str = "etc/conchy/kernel.conf";
pub const DEFAULT_MAX_ENTRIES: usize = 12;
pub const DEFAULT_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotEntry {
    pub id: u64,
    pub snap_type: String,
    pub date: String,
    pub description: String,
    pub subvol_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotBootStatus {
    pub is_snapshot_boot: bool,
    pub snapshot_id: Option<u64>,
    pub subvolume: Option<String>,
    pub overlay: bool,
    pub description: Option<String>,
    pub date: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SyncConfig {
    pub root: PathBuf,
    pub esp: PathBuf,
    pub limine_conf: PathBuf,
    pub max_entries: usize,
    pub min_free_bytes: u64,
    pub boot_prefix: String,
    pub dry_run: bool,
    pub snapshots_override: Option<Vec<SnapshotEntry>>,
    pub available_space_override: Option<u64>,
    /// Override Secure Boot hashing & signing (`None` = auto-detect from `<root>/etc/conchy/secureboot.conf`).
    pub secure_boot: Option<bool>,
    /// Optional explicit kernel version to set for the primary `/Conchy OS` Limine entry.
    pub primary_kernel: Option<String>,
}

impl SyncConfig {
    pub fn system_default() -> Self {
        Self {
            root: PathBuf::from("/"),
            esp: PathBuf::from("/boot"),
            limine_conf: PathBuf::from("/boot/limine.conf"),
            max_entries: DEFAULT_MAX_ENTRIES,
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
            boot_prefix: "boot():".to_string(),
            dry_run: false,
            snapshots_override: None,
            available_space_override: None,
            secure_boot: None,
            primary_kernel: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub added_entries: Vec<u64>,
    pub skipped_for_space: Vec<u64>,
    pub pruned_kernels: Vec<String>,
    pub active_kernels: Vec<String>,
    pub free_bytes_after: u64,
    pub changed: bool,
    #[serde(default)]
    pub secure_boot_enabled: bool,
    #[serde(default)]
    pub secure_boot_signed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limine_conf_blake2b: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleaned_broken_subvols: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelStatus {
    pub pinned_kernel: Option<String>,
    pub primary_kernel: Option<String>,
    pub installed_kernels: Vec<String>,
    pub cached_kernels: Vec<String>,
}

#[derive(Debug, Clone)]
struct KernelPair {
    kver: String,
    vmlinuz: PathBuf,
    initramfs: PathBuf,
}

#[derive(Debug, Deserialize)]
struct SnapperJsonRoot {
    #[serde(default)]
    root: Vec<SnapperJsonEntry>,
}

#[derive(Debug, Deserialize)]
struct SnapperJsonEntry {
    number: u64,
    #[serde(rename = "type", default)]
    snap_type: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    description: String,
}

/// Discovers snapper root snapshots via `snapper --jsonout` on `/` or `/.snapshots/*/info.xml`.
pub fn discover_snapshots(root: &Path) -> Result<Vec<SnapshotEntry>> {
    if root.as_os_str() == "/"
        && let Ok(out) = Command::new("snapper")
            .args(["--no-dbus", "-c", "root", "--jsonout", "list"])
            .output()
        && out.status.success()
        && let Ok(parsed) = serde_json::from_slice::<SnapperJsonRoot>(&out.stdout)
    {
        let mut entries: Vec<SnapshotEntry> = parsed
            .root
            .into_iter()
            .filter(|e| e.number > 0)
            .map(|e| SnapshotEntry {
                id: e.number,
                snap_type: if e.snap_type.is_empty() {
                    "single".into()
                } else {
                    e.snap_type
                },
                date: e.date,
                description: e.description,
                subvol_path: format!("@snapshots/{}/snapshot", e.number),
            })
            .collect();
        entries.sort_by_key(|a| std::cmp::Reverse(a.id));
        return Ok(entries);
    }

    let snaps_dir = root.join(".snapshots");
    if !snaps_dir.exists() {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();
    for entry in fs::read_dir(&snaps_dir)
        .with_context(|| format!("failed to read {}", snaps_dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(id) = name_str.parse::<u64>() else {
            continue;
        };
        if id == 0 {
            continue;
        }
        let info_path = entry.path().join("info.xml");
        let snapshot_subvol = entry.path().join("snapshot");
        if !info_path.exists() || !snapshot_subvol.is_dir() {
            continue;
        }
        let xml = fs::read_to_string(&info_path)
            .with_context(|| format!("failed to read {}", info_path.display()))?;
        let snap_type = extract_xml_tag(&xml, "type").unwrap_or_else(|| "single".into());
        let date = extract_xml_tag(&xml, "date").unwrap_or_default();
        let description = extract_xml_tag(&xml, "description").unwrap_or_default();
        entries.push(SnapshotEntry {
            id,
            snap_type,
            date,
            description,
            subvol_path: format!("@snapshots/{id}/snapshot"),
        });
    }
    entries.sort_by_key(|a| std::cmp::Reverse(a.id));
    Ok(entries)
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim().to_string())
}

/// Strips the managed block from `limine.conf` and returns `(user_content, existing_managed)`.
pub fn split_managed_block(content: &str) -> (String, Option<String>) {
    let Some(begin) = content.find(MANAGED_BEGIN) else {
        return (content.to_string(), None);
    };
    let after_begin = &content[begin..];
    let Some(end_rel) = after_begin.find(MANAGED_END) else {
        return (content.to_string(), None);
    };
    let end = begin + end_rel + MANAGED_END.len();
    let managed = content[begin..end].to_string();
    let mut user = String::new();
    user.push_str(content[..begin].trim_end());
    let tail = content[end..].trim_start_matches(['\r', '\n']);
    if !tail.is_empty() {
        if !user.is_empty() {
            user.push('\n');
        }
        user.push_str(tail);
    }
    (user, Some(managed))
}

/// Extracts the base kernel command line from user `limine.conf` entries, stripping subvol/overlay flags.
pub fn extract_base_cmdline(user_limine: &str) -> String {
    for line in user_limine.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("cmdline:") {
            return sanitize_base_cmdline(rest);
        }
    }
    if let Ok(proc_cmd) = fs::read_to_string("/proc/cmdline") {
        let sanitized = sanitize_base_cmdline(&proc_cmd);
        if !sanitized.is_empty() {
            return sanitized;
        }
    }
    "quiet".to_string()
}

fn sanitize_base_cmdline(raw: &str) -> String {
    raw.split_whitespace()
        .filter(|tok| {
            !tok.starts_with("rootflags=subvol=")
                && !tok.starts_with("rd.overlay=")
                && !tok.starts_with("BOOT_IMAGE=")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn scan_boot_kernels(boot_dir: &Path) -> BTreeMap<String, KernelPair> {
    let mut map = BTreeMap::new();
    let Ok(entries) = fs::read_dir(boot_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let Some(kver) = name.strip_prefix("vmlinuz-") else {
            continue;
        };
        let initramfs = boot_dir.join(format!("initramfs-{kver}.img"));
        if entry.path().is_file() && initramfs.is_file() {
            map.insert(
                kver.to_string(),
                KernelPair {
                    kver: kver.to_string(),
                    vmlinuz: entry.path(),
                    initramfs,
                },
            );
        }
    }
    map
}

fn scan_dedup_kernels(kernels_dir: &Path) -> BTreeMap<String, KernelPair> {
    let mut map = BTreeMap::new();
    let Ok(entries) = fs::read_dir(kernels_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let Some(kver) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        let vmlinuz = p.join("vmlinuz");
        let initramfs = p.join("initramfs.img");
        if vmlinuz.is_file() && initramfs.is_file() {
            map.insert(
                kver.clone(),
                KernelPair {
                    kver,
                    vmlinuz,
                    initramfs,
                },
            );
        }
    }
    map
}

#[derive(Debug, PartialEq, Eq)]
enum VersionToken<'a> {
    Num(u64),
    Text(&'a str),
}

fn tokenize_version(s: &str) -> Vec<VersionToken<'_>> {
    let mut tokens = Vec::new();
    for seg in s.split(['.', '_', '-']).filter(|p| !p.is_empty()) {
        let bytes = seg.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let is_digit = bytes[i].is_ascii_digit();
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() == is_digit {
                i += 1;
            }
            let part = &seg[start..i];
            if is_digit {
                if let Ok(n) = part.parse::<u64>() {
                    tokens.push(VersionToken::Num(n));
                } else {
                    tokens.push(VersionToken::Text(part));
                }
            } else {
                tokens.push(VersionToken::Text(part));
            }
        }
    }
    tokens
}

/// Compares two kernel version strings using numeric segment awareness
/// (e.g. `6.9.0_1 < 6.18.0_1 < 7.3.0_1`, `6.18.0-rc1_1 < 6.18.0_1`).
pub fn compare_kernel_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let ta = tokenize_version(a);
    let tb = tokenize_version(b);
    for (xa, xb) in ta.iter().zip(tb.iter()) {
        let ord = match (xa, xb) {
            (VersionToken::Num(na), VersionToken::Num(nb)) => na.cmp(nb),
            (VersionToken::Text(sa), VersionToken::Text(sb)) => sa.cmp(sb),
            (VersionToken::Text(_), VersionToken::Num(_)) => Ordering::Less,
            (VersionToken::Num(_), VersionToken::Text(_)) => Ordering::Greater,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    ta.len().cmp(&tb.len()).then_with(|| a.cmp(b))
}

fn latest_kernel_pair(map: &BTreeMap<String, KernelPair>) -> Option<&KernelPair> {
    map.values()
        .max_by(|a, b| compare_kernel_versions(&a.kver, &b.kver))
}

/// Updates the primary `/Conchy OS` Limine entry's `path:` and initramfs `module_path:`
/// to point at `kver`, preserving `cmdline:`, microcode modules, and all other entries.
pub fn update_primary_entry(user_conf: &str, kver: &str, boot_prefix: &str) -> String {
    let prefix = boot_prefix.trim_end_matches('/');
    let mut out = String::with_capacity(user_conf.len() + 64);
    let mut in_primary = false;

    for line in user_conf.lines() {
        let trimmed = line.trim();
        let trimmed_start = line.trim_start();
        if trimmed_start.starts_with('/') {
            in_primary = trimmed == "/Conchy OS";
            out.push_str(line);
            out.push('\n');
            continue;
        }

        if in_primary {
            let indent_len = line.len() - trimmed_start.len();
            let indent = &line[..indent_len];

            if trimmed_start.starts_with("path:") {
                out.push_str(&format!("{indent}path: {prefix}/vmlinuz-{kver}\n"));
                continue;
            }
            if let Some(raw_val) = trimmed_start.strip_prefix("module_path:") {
                let clean_val = raw_val.trim().split('#').next().unwrap_or("").trim();
                if clean_val.contains("initramfs") || clean_val.contains("initrd") {
                    out.push_str(&format!(
                        "{indent}module_path: {prefix}/initramfs-{kver}.img\n"
                    ));
                    continue;
                }
            }
        }

        out.push_str(line);
        out.push('\n');
    }

    if !user_conf.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

fn find_snapshot_kernel(
    root: &Path,
    esp: &Path,
    snap_id: u64,
    host_kernels: &BTreeMap<String, KernelPair>,
    dedup_kernels: &BTreeMap<String, KernelPair>,
) -> Option<KernelPair> {
    let snap_root = root.join(format!(".snapshots/{snap_id}/snapshot"));
    let snap_boot = snap_root.join("boot");
    let snap_kernels = scan_boot_kernels(&snap_boot);
    if let Some(pair) = latest_kernel_pair(&snap_kernels) {
        return Some(pair.clone());
    }

    // Match modules present in snapshot /lib/modules against already-cached or live /boot kernels.
    let snap_modules = snap_root.join("lib/modules");
    if let Ok(entries) = fs::read_dir(&snap_modules) {
        let mut versions: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().to_str().map(ToOwned::to_owned))
            .collect();
        versions.sort_by(|a, b| compare_kernel_versions(a, b));
        for kver in versions.into_iter().rev() {
            if let Some(pair) = dedup_kernels.get(&kver) {
                return Some(pair.clone());
            }
            if let Some(pair) = host_kernels.get(&kver) {
                return Some(pair.clone());
            }
        }
    }

    let _ = esp;
    latest_kernel_pair(host_kernels)
        .or_else(|| latest_kernel_pair(dedup_kernels))
        .cloned()
}

fn pair_total_size(pair: &KernelPair) -> u64 {
    let v_sz = fs::metadata(&pair.vmlinuz).map(|m| m.len()).unwrap_or(0);
    let i_sz = fs::metadata(&pair.initramfs).map(|m| m.len()).unwrap_or(0);
    v_sz + i_sz
}

fn dir_size(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

pub fn statvfs_free_bytes(path: &Path) -> Result<u64> {
    let target = if path.exists() {
        path
    } else {
        path.parent().unwrap_or_else(|| Path::new("/"))
    };
    let c_path = CString::new(target.as_os_str().as_bytes())
        .context("ESP path contains interior NUL byte")?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("statvfs failed for {}", target.display()));
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

fn sanitize_limine_label(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '/' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "snapshot".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn validate_kernel_version(kver: &str) -> Result<()> {
    if kver.is_empty() {
        anyhow::bail!("kernel version must not be empty");
    }
    if kver.eq_ignore_ascii_case("auto") {
        anyhow::bail!("kernel version 'auto' is reserved; use unpin to clear pinning");
    }
    if kver.contains('/') || kver.contains('\\') || kver.contains("..") {
        anyhow::bail!("invalid kernel version '{kver}': path separators and '..' are forbidden");
    }
    if kver.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!(
            "invalid kernel version '{kver}': whitespace and control characters are forbidden"
        );
    }
    Ok(())
}

/// Reads `pinned_kernel=<kver>` from `<root>/etc/conchy/kernel.conf`.
/// Ignores `#` comments and blank lines; returns `None` if absent, empty, or `auto`.
pub fn read_pinned_kernel(root: &Path) -> Option<String> {
    let conf_path = root.join(KERNEL_CONF_REL_PATH);
    let content = fs::read_to_string(conf_path).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=')
            && key.trim() == "pinned_kernel"
        {
            let v = val.trim();
            if v.is_empty() || v.eq_ignore_ascii_case("auto") {
                return None;
            }
            if validate_kernel_version(v).is_ok() {
                return Some(v.to_string());
            }
            return None;
        }
    }
    None
}

/// Writes or removes `<root>/etc/conchy/kernel.conf`.
/// When `kver` is `Some(v)`, validates `v` and writes `pinned_kernel=<v>`.
/// When `kver` is `None`, removes `<root>/etc/conchy/kernel.conf` if present.
pub fn write_pinned_kernel(root: &Path, kver: Option<&str>) -> Result<()> {
    let conf_path = root.join(KERNEL_CONF_REL_PATH);
    match kver {
        Some(ver) => {
            validate_kernel_version(ver)?;
            if let Some(parent) = conf_path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            let content = format!("# Managed by conchy-snap-boot / ;kernel\npinned_kernel={ver}\n");
            fs::write(&conf_path, content)
                .with_context(|| format!("failed to write {}", conf_path.display()))?;
        }
        None => match fs::remove_file(&conf_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to remove {}", conf_path.display()));
            }
        },
    }
    Ok(())
}

fn scan_host_and_dedup_kernels(
    cfg: &SyncConfig,
) -> (BTreeMap<String, KernelPair>, BTreeMap<String, KernelPair>) {
    let host_boot = cfg.root.join("boot");
    let mut host_kernels = scan_boot_kernels(&cfg.esp);
    if host_kernels.is_empty() && cfg.esp != host_boot {
        host_kernels = scan_boot_kernels(&host_boot);
    }
    let kernels_dir = cfg.esp.join("conchy-kernels");
    let dedup_kernels = scan_dedup_kernels(&kernels_dir);
    (host_kernels, dedup_kernels)
}

fn restore_cached_kernel_to_esp(
    esp: &Path,
    kver: &str,
    pair: &KernelPair,
    dry_run: bool,
    host_kernels: &mut BTreeMap<String, KernelPair>,
) -> Result<()> {
    let dst_vmlinuz = esp.join(format!("vmlinuz-{kver}"));
    let dst_initramfs = esp.join(format!("initramfs-{kver}.img"));
    if !dry_run {
        if !dst_vmlinuz.exists() {
            fs::copy(&pair.vmlinuz, &dst_vmlinuz).with_context(|| {
                format!(
                    "failed to restore {} -> {}",
                    pair.vmlinuz.display(),
                    dst_vmlinuz.display()
                )
            })?;
        }
        if !dst_initramfs.exists() {
            fs::copy(&pair.initramfs, &dst_initramfs).with_context(|| {
                format!(
                    "failed to restore {} -> {}",
                    pair.initramfs.display(),
                    dst_initramfs.display()
                )
            })?;
        }
    }
    host_kernels.insert(
        kver.to_string(),
        KernelPair {
            kver: kver.to_string(),
            vmlinuz: dst_vmlinuz,
            initramfs: dst_initramfs,
        },
    );
    Ok(())
}

fn resolve_primary_kernel_with_maps(
    cfg: &SyncConfig,
    pinned_kernel: Option<&str>,
    host_kernels: &mut BTreeMap<String, KernelPair>,
    dedup_kernels: &BTreeMap<String, KernelPair>,
) -> Result<Option<String>> {
    let kernels_dir = cfg.esp.join("conchy-kernels");

    // Priority 1: explicit override (e.g. `--primary-kernel` from snapshot rollback).
    if let Some(ref requested) = cfg.primary_kernel {
        if host_kernels.contains_key(requested) {
            return Ok(Some(requested.clone()));
        }
        if let Some(pair) = dedup_kernels.get(requested) {
            restore_cached_kernel_to_esp(&cfg.esp, requested, pair, cfg.dry_run, host_kernels)?;
            return Ok(Some(requested.clone()));
        }
        anyhow::bail!(
            "requested primary kernel '{requested}' not found in {} or {}",
            cfg.esp.display(),
            kernels_dir.display()
        );
    }

    // Priority 2: persistent user-pinned kernel from `<root>/etc/conchy/kernel.conf`.
    if let Some(pinned) = pinned_kernel {
        if host_kernels.contains_key(pinned) {
            return Ok(Some(pinned.to_string()));
        }
        if let Some(pair) = dedup_kernels.get(pinned) {
            restore_cached_kernel_to_esp(&cfg.esp, pinned, pair, cfg.dry_run, host_kernels)?;
            return Ok(Some(pinned.to_string()));
        }
        let fallback = latest_kernel_pair(host_kernels).map(|p| p.kver.clone());
        eprintln!(
            "conchy-snap-boot: warning: pinned kernel '{pinned}' not found in {} or {}; falling back to {}",
            cfg.esp.display(),
            kernels_dir.display(),
            fallback.as_deref().unwrap_or("none")
        );
        return Ok(fallback);
    }

    // Priority 3: latest installed kernel on the ESP (version-aware sort).
    Ok(latest_kernel_pair(host_kernels).map(|p| p.kver.clone()))
}

/// Resolves the primary kernel version using the priority order:
/// 1. Explicit `cfg.primary_kernel` override.
/// 2. Persistent `pinned_kernel` in `<root>/etc/conchy/kernel.conf` (if available on ESP or cache;
///    gracefully falls back to Priority 3 if missing).
/// 3. Latest installed kernel on the ESP (version-aware sort).
pub fn resolve_primary_kernel(cfg: &SyncConfig) -> Result<Option<String>> {
    let pinned = read_pinned_kernel(&cfg.root);
    let (mut host_kernels, dedup_kernels) = scan_host_and_dedup_kernels(cfg);
    resolve_primary_kernel_with_maps(cfg, pinned.as_deref(), &mut host_kernels, &dedup_kernels)
}

/// Pins the primary boot kernel to `kver` in `<root>/etc/conchy/kernel.conf` and syncs Limine.
pub fn pin_kernel(cfg: &SyncConfig, kver: &str) -> Result<SyncReport> {
    validate_kernel_version(kver)?;
    let (host_kernels, dedup_kernels) = scan_host_and_dedup_kernels(cfg);
    let kernels_dir = cfg.esp.join("conchy-kernels");
    if !host_kernels.contains_key(kver) && !dedup_kernels.contains_key(kver) {
        anyhow::bail!(
            "kernel '{kver}' not found in {} or {}",
            cfg.esp.display(),
            kernels_dir.display()
        );
    }
    if !cfg.dry_run {
        write_pinned_kernel(&cfg.root, Some(kver))?;
        sync_snapshots(cfg)
    } else {
        let mut dry_cfg = cfg.clone();
        dry_cfg.primary_kernel = Some(kver.to_string());
        let mut report = sync_snapshots(&dry_cfg)?;
        report.pinned_kernel = Some(kver.to_string());
        Ok(report)
    }
}

/// Removes persistent kernel pinning (`<root>/etc/conchy/kernel.conf`) and syncs Limine
/// back to the latest installed kernel.
pub fn unpin_kernel(cfg: &SyncConfig) -> Result<SyncReport> {
    if !cfg.dry_run {
        write_pinned_kernel(&cfg.root, None)?;
        sync_snapshots(cfg)
    } else {
        let mut dry_cfg = cfg.clone();
        let (host_kernels, _) = scan_host_and_dedup_kernels(cfg);
        dry_cfg.primary_kernel = latest_kernel_pair(&host_kernels).map(|p| p.kver.clone());
        let mut report = sync_snapshots(&dry_cfg)?;
        report.pinned_kernel = None;
        Ok(report)
    }
}

/// Inspects current kernel pinning, resolved primary kernel, and available kernels.
pub fn kernel_status(cfg: &SyncConfig) -> Result<KernelStatus> {
    let mut read_only_cfg = cfg.clone();
    read_only_cfg.dry_run = true;
    let pinned_kernel = read_pinned_kernel(&read_only_cfg.root);
    let (mut host_kernels, dedup_kernels) = scan_host_and_dedup_kernels(&read_only_cfg);

    let mut installed_kernels: Vec<String> = host_kernels.keys().cloned().collect();
    installed_kernels.sort_by(|a, b| compare_kernel_versions(b, a));

    let mut cached_kernels: Vec<String> = dedup_kernels.keys().cloned().collect();
    cached_kernels.sort_by(|a, b| compare_kernel_versions(b, a));

    let primary_kernel = resolve_primary_kernel_with_maps(
        &read_only_cfg,
        pinned_kernel.as_deref(),
        &mut host_kernels,
        &dedup_kernels,
    )?;

    Ok(KernelStatus {
        pinned_kernel,
        primary_kernel,
        installed_kernels,
        cached_kernels,
    })
}

/// Synchronizes Limine snapshot boot entries and deduplicated kernels on the ESP.
pub fn sync_snapshots(cfg: &SyncConfig) -> Result<SyncReport> {
    let existing_conf = if cfg.limine_conf.exists() {
        fs::read_to_string(&cfg.limine_conf)
            .with_context(|| format!("failed to read {}", cfg.limine_conf.display()))?
    } else {
        String::new()
    };
    let (mut user_conf, _) = split_managed_block(&existing_conf);
    let base_cmdline = extract_base_cmdline(&user_conf);

    let snapshots = match &cfg.snapshots_override {
        Some(list) => {
            let mut sorted = list.clone();
            sorted.sort_by_key(|a| std::cmp::Reverse(a.id));
            sorted
        }
        None => discover_snapshots(&cfg.root)?,
    };

    let (mut host_kernels, dedup_kernels) = scan_host_and_dedup_kernels(cfg);
    let kernels_dir = cfg.esp.join("conchy-kernels");
    let pinned_kernel = read_pinned_kernel(&cfg.root);

    let selected_primary_kernel = resolve_primary_kernel_with_maps(
        cfg,
        pinned_kernel.as_deref(),
        &mut host_kernels,
        &dedup_kernels,
    )?;

    if let Some(ref kver) = selected_primary_kernel {
        user_conf = update_primary_entry(&user_conf, kver, &cfg.boot_prefix);
    }

    let mut initial_free = match cfg.available_space_override {
        Some(v) => v,
        None => statvfs_free_bytes(&cfg.esp)?,
    };

    // Match each candidate snapshot to its kernel pair up to max_entries.
    let mut candidates: Vec<(SnapshotEntry, KernelPair)> = Vec::new();
    for snap in snapshots.into_iter().take(cfg.max_entries) {
        if let Some(pair) =
            find_snapshot_kernel(&cfg.root, &cfg.esp, snap.id, &host_kernels, &dedup_kernels)
        {
            candidates.push((snap, pair));
        }
    }

    // Identify dedup dirs currently referenced by host or candidate snapshots; prune unreferenced dirs first to free ESP space.
    let mut keep_kvers: BTreeSet<String> = candidates.iter().map(|(_, p)| p.kver.clone()).collect();
    for kver in host_kernels.keys() {
        keep_kvers.insert(kver.clone());
    }

    let mut pruned_kernels = Vec::new();
    for existing_kver in dedup_kernels.keys() {
        if !keep_kvers.contains(existing_kver) {
            let orphan_dir = kernels_dir.join(existing_kver);
            let freed = dir_size(&orphan_dir);
            if !cfg.dry_run {
                fs::remove_dir_all(&orphan_dir)
                    .with_context(|| format!("failed to prune {}", orphan_dir.display()))?;
            }
            initial_free = initial_free.saturating_add(freed);
            pruned_kernels.push(existing_kver.clone());
        }
    }

    // Budget new kernel copies against min_free_bytes.
    let mut remaining_budget = initial_free.saturating_sub(cfg.min_free_bytes);
    let mut planned_copies: BTreeMap<String, KernelPair> = BTreeMap::new();
    let mut kept_entries: Vec<(SnapshotEntry, KernelPair)> = Vec::new();
    let mut skipped_for_space = Vec::new();

    for (snap, pair) in candidates {
        let already_on_esp =
            dedup_kernels.contains_key(&pair.kver) || planned_copies.contains_key(&pair.kver);
        if already_on_esp {
            kept_entries.push((snap, pair));
            continue;
        }
        let needed = pair_total_size(&pair);
        if needed <= remaining_budget {
            remaining_budget -= needed;
            planned_copies.insert(pair.kver.clone(), pair.clone());
            kept_entries.push((snap, pair));
        } else {
            skipped_for_space.push(snap.id);
        }
    }

    if !cfg.dry_run && !planned_copies.is_empty() {
        fs::create_dir_all(&kernels_dir)
            .with_context(|| format!("failed to create {}", kernels_dir.display()))?;
        for (kver, pair) in &planned_copies {
            let dest_dir = kernels_dir.join(kver);
            fs::create_dir_all(&dest_dir)
                .with_context(|| format!("failed to create {}", dest_dir.display()))?;
            let dst_vmlinuz = dest_dir.join("vmlinuz");
            let dst_initramfs = dest_dir.join("initramfs.img");
            if !dst_vmlinuz.exists() {
                fs::copy(&pair.vmlinuz, &dst_vmlinuz).with_context(|| {
                    format!(
                        "failed to copy {} -> {}",
                        pair.vmlinuz.display(),
                        dst_vmlinuz.display()
                    )
                })?;
            }
            if !dst_initramfs.exists() {
                fs::copy(&pair.initramfs, &dst_initramfs).with_context(|| {
                    format!(
                        "failed to copy {} -> {}",
                        pair.initramfs.display(),
                        dst_initramfs.display()
                    )
                })?;
            }
        }
    }

    let managed_block = render_managed_block(&kept_entries, &base_cmdline, &cfg.boot_prefix);
    let mut new_conf = user_conf.trim_end().to_string();
    if !managed_block.is_empty() {
        if !new_conf.is_empty() {
            new_conf.push_str("\n\n");
        }
        new_conf.push_str(&managed_block);
    }
    if !new_conf.is_empty() && !new_conf.ends_with('\n') {
        new_conf.push('\n');
    }

    let sb_enabled = cfg
        .secure_boot
        .unwrap_or_else(|| is_secure_boot_configured(&cfg.root));
    if sb_enabled {
        new_conf = inject_blake2b_hashes(&new_conf, &cfg.esp, &cfg.boot_prefix)?;
    }

    let changed =
        new_conf != existing_conf || !planned_copies.is_empty() || !pruned_kernels.is_empty();
    if !cfg.dry_run && new_conf != existing_conf {
        if let Some(parent) = cfg.limine_conf.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp_path = cfg.limine_conf.with_extension("conf.tmp");
        fs::write(&tmp_path, &new_conf)
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &cfg.limine_conf)
            .with_context(|| format!("failed to install {}", cfg.limine_conf.display()))?;
    }

    let limine_conf_blake2b = if sb_enabled {
        Some(blake2b::blake2b_512_hex(new_conf.as_bytes()))
    } else {
        None
    };

    let mut secure_boot_signed = false;
    if sb_enabled
        && !cfg.dry_run
        && let Some(ref conf_hash) = limine_conf_blake2b
    {
        enroll_and_sign_limine(&cfg.root, &cfg.esp, conf_hash)?;
        secure_boot_signed = true;
    }

    let cleaned_broken_subvols = if !cfg.dry_run && cfg.root == Path::new("/") {
        cleanup_broken_subvolumes()
    } else {
        Vec::new()
    };

    let active_kernels_set: BTreeSet<String> =
        kept_entries.iter().map(|(_, p)| p.kver.clone()).collect();
    let free_bytes_after = cfg.min_free_bytes.saturating_add(remaining_budget);

    Ok(SyncReport {
        added_entries: kept_entries.iter().map(|(s, _)| s.id).collect(),
        skipped_for_space,
        pruned_kernels,
        active_kernels: active_kernels_set.into_iter().collect(),
        free_bytes_after,
        changed,
        secure_boot_enabled: sb_enabled,
        secure_boot_signed,
        limine_conf_blake2b,
        primary_kernel: selected_primary_kernel,
        pinned_kernel,
        cleaned_broken_subvols,
    })
}

/// Extracts top-level mounted subvolume names (e.g. `@`, `@broken-...`) from `/proc/self/mountinfo`.
pub fn mounted_subvolumes_from_mountinfo(mountinfo: &str) -> BTreeSet<String> {
    let mut mounted = BTreeSet::new();
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 5 {
            let root_field = fields[3].trim_start_matches('/');
            if !root_field.is_empty() {
                mounted.insert(root_field.to_string());
                if let Some(top) = root_field.split('/').next()
                    && !top.is_empty()
                {
                    mounted.insert(top.to_string());
                }
            }
        }
    }
    mounted
}

/// Filters candidate subvolume names to `@broken-*` entries that are not currently mounted.
pub fn select_deletable_broken_subvols<I, S>(entries: I, mountinfo: &str) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mounted = mounted_subvolumes_from_mountinfo(mountinfo);
    let mut deletable: Vec<String> = entries
        .into_iter()
        .map(|s| s.as_ref().to_string())
        .filter(|name| name.starts_with("@broken-") && !mounted.contains(name))
        .collect();
    deletable.sort();
    deletable
}

fn resolve_root_btrfs_device() -> Option<String> {
    for target in ["/.snapshots", "/", "/home", "/var/log"] {
        if let Ok(out) = Command::new("findmnt")
            .args(["-n", "-o", "FSTYPE,SOURCE", target])
            .output()
            && out.status.success()
        {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut parts = stdout.split_whitespace();
            let fstype = parts.next().unwrap_or("");
            let raw_src = parts.next().unwrap_or("");
            if fstype == "btrfs" {
                let dev = raw_src.split('[').next().unwrap_or(raw_src).trim();
                if dev.starts_with('/') {
                    return Some(dev.to_string());
                }
            }
        }
    }
    None
}

/// Best-effort cleanup of unmounted `@broken-*` Btrfs subvolumes on the top-level Btrfs root (`subvolid=5`).
fn cleanup_broken_subvolumes() -> Vec<String> {
    let Some(src_dev) = resolve_root_btrfs_device() else {
        return Vec::new();
    };
    let mnt_dir = PathBuf::from("/run/conchy-snap-boot-cleanup");
    if fs::create_dir_all(&mnt_dir).is_err() {
        return Vec::new();
    }
    let mnt_str = mnt_dir.to_string_lossy().into_owned();
    let mount_ok = Command::new("mount")
        .args(["-o", "subvolid=5", &src_dev, &mnt_str])
        .output()
        .is_ok_and(|o| o.status.success());
    if !mount_ok {
        let _ = fs::remove_dir(&mnt_dir);
        return Vec::new();
    }

    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let entries: Vec<String> = fs::read_dir(&mnt_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().to_str().map(ToOwned::to_owned))
        .collect();

    let candidates = select_deletable_broken_subvols(entries, &mountinfo);
    let mut deleted = Vec::new();
    for name in candidates {
        let target = mnt_dir.join(&name);
        if let Ok(out) = Command::new("btrfs")
            .args(["subvolume", "delete", &target.to_string_lossy()])
            .output()
            && out.status.success()
        {
            deleted.push(name);
        }
    }

    let _ = Command::new("umount").arg(&mnt_str).output();
    let _ = fs::remove_dir(&mnt_dir);
    deleted
}

/// Checks `<root>/etc/conchy/secureboot.conf` for `enabled=true`.
pub fn is_secure_boot_configured(root: &Path) -> bool {
    let conf_path = root.join("etc/conchy/secureboot.conf");
    let Ok(content) = fs::read_to_string(conf_path) else {
        return false;
    };
    content.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.starts_with('#')
            && trimmed.split_once('=').is_some_and(|(k, v)| {
                k.trim() == "enabled" && matches!(v.trim(), "true" | "1" | "yes")
            })
    })
}

/// Appends `#<blake2b-512>` hashes to all `path:` and `module_path:` lines referencing files on `esp`.
pub fn inject_blake2b_hashes(conf: &str, esp: &Path, boot_prefix: &str) -> Result<String> {
    let prefix = boot_prefix.trim_end_matches('/');
    let mut out = String::with_capacity(conf.len() + 512);
    for line in conf.lines() {
        let trimmed = line.trim_start();
        let indent_len = line.len() - trimmed.len();
        let indent = &line[..indent_len];

        let maybe_kv = trimmed
            .strip_prefix("path:")
            .map(|v| ("path:", v))
            .or_else(|| {
                trimmed
                    .strip_prefix("module_path:")
                    .map(|v| ("module_path:", v))
            });

        if let Some((key, raw_val)) = maybe_kv {
            let val = raw_val.trim();
            // Strip any existing `#<hash>` suffix before recomputing.
            let clean_val = val.split('#').next().unwrap_or(val).trim();
            if let Some(rel) = clean_val
                .strip_prefix(prefix)
                .or_else(|| clean_val.strip_prefix("boot():"))
            {
                let rel_trimmed = rel.trim_start_matches('/');
                let file_path = esp.join(rel_trimmed);
                if file_path.is_file() {
                    let digest = blake2b::blake2b_512_file(&file_path).with_context(|| {
                        format!(
                            "failed to hash {} for Limine Secure Boot",
                            file_path.display()
                        )
                    })?;
                    out.push_str(&format!("{indent}{key} {clean_val}#{digest}\n"));
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    Ok(out)
}

/// Refreshes Limine EFI binaries (when available), embeds `limine.conf` BLAKE2b hash via
/// `limine enroll-config`, and signs each EFI binary with `sbctl sign`.
pub fn enroll_and_sign_limine(root: &Path, esp: &Path, conf_hash: &str) -> Result<()> {
    let stock_efi = root.join("usr/share/limine/BOOTX64.EFI");
    let targets = [
        esp.join("EFI/BOOT/BOOTX64.EFI"),
        esp.join("EFI/limine/BOOTX64.EFI"),
    ];
    let mut processed = 0usize;
    for target in &targets {
        if !target.is_file() {
            continue;
        }
        if stock_efi.is_file() {
            fs::copy(&stock_efi, target).with_context(|| {
                format!(
                    "failed to refresh {} from {}",
                    target.display(),
                    stock_efi.display()
                )
            })?;
        }
        let target_s = target.to_string_lossy();
        let enroll = Command::new("limine")
            .args(["enroll-config", &target_s, conf_hash])
            .output()
            .context("failed to run `limine enroll-config`")?;
        if !enroll.status.success() {
            anyhow::bail!(
                "`limine enroll-config {}` failed: {}",
                target.display(),
                String::from_utf8_lossy(&enroll.stderr).trim()
            );
        }
        let sign = Command::new("sbctl")
            .args(["sign", &target_s])
            .output()
            .context("failed to run `sbctl sign`")?;
        if !sign.status.success() {
            anyhow::bail!(
                "`sbctl sign {}` failed: {} {}",
                target.display(),
                String::from_utf8_lossy(&sign.stdout).trim(),
                String::from_utf8_lossy(&sign.stderr).trim()
            );
        }
        processed += 1;
    }
    if processed == 0 {
        anyhow::bail!(
            "no Limine BOOTX64.EFI found under {}/EFI/{{BOOT,limine}}",
            esp.display()
        );
    }
    Ok(())
}

fn render_managed_block(
    entries: &[(SnapshotEntry, KernelPair)],
    base_cmdline: &str,
    boot_prefix: &str,
) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let prefix = boot_prefix.trim_end_matches('/');
    let mut out = String::new();
    out.push_str(MANAGED_BEGIN);
    out.push('\n');
    out.push_str("/+Snapshots\n");
    for (snap, pair) in entries {
        let date_short = if snap.date.len() >= 16 {
            &snap.date[..16]
        } else if snap.date.is_empty() {
            "unknown-date"
        } else {
            snap.date.as_str()
        };
        let label = sanitize_limine_label(&snap.description);
        let title = format!(
            "Snapshot #{} ({}) [{}] {}",
            snap.id, date_short, snap.snap_type, label
        );
        let cmdline = if base_cmdline.is_empty() {
            format!("rootflags=subvol={} rd.overlay=1 rw", snap.subvol_path)
        } else {
            format!(
                "{} rootflags=subvol={} rd.overlay=1 rw",
                base_cmdline, snap.subvol_path
            )
        };
        out.push_str(&format!("//{title}\n"));
        out.push_str("    protocol: linux\n");
        out.push_str(&format!(
            "    path: {prefix}/conchy-kernels/{}/vmlinuz\n",
            pair.kver
        ));
        out.push_str(&format!(
            "    module_path: {prefix}/conchy-kernels/{}/initramfs.img\n",
            pair.kver
        ));
        out.push_str(&format!("    cmdline: {cmdline}\n"));
    }
    out.push_str(MANAGED_END);
    out
}

/// Detects whether the current booted root is running from `@snapshots/<N>/snapshot`.
pub fn detect_snapshot_boot(cmdline: &str, mountinfo: &str, root: &Path) -> SnapshotBootStatus {
    let mut subvolume: Option<String> = None;
    let mut overlay = false;

    for tok in cmdline.split_whitespace() {
        if let Some(val) = tok.strip_prefix("rootflags=") {
            for opt in val.split(',') {
                if let Some(subvol) = opt.strip_prefix("subvol=") {
                    let trimmed = subvol.trim_start_matches('/');
                    if trimmed.starts_with("@snapshots/") {
                        subvolume = Some(trimmed.to_string());
                    }
                }
            }
        } else if tok == "rd.overlay=1" || tok.starts_with("rd.overlay=yes") {
            overlay = true;
        }
    }

    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 9 && fields[4] == "/" {
            let root_field = fields[3].trim_start_matches('/');
            if root_field.starts_with("@snapshots/") && subvolume.is_none() {
                subvolume = Some(root_field.to_string());
            }
            if let Some(sep_idx) = fields.iter().position(|&f| f == "-")
                && let Some(&fstype) = fields.get(sep_idx + 1)
                && fstype == "overlay"
            {
                overlay = true;
            }
        }
    }

    let snapshot_id = subvolume.as_deref().and_then(|s| {
        let rest = s.strip_prefix("@snapshots/")?;
        rest.split('/').next()?.parse::<u64>().ok()
    });

    let (description, date) = if let Some(id) = snapshot_id {
        let info_path = root.join(format!(".snapshots/{id}/info.xml"));
        if let Ok(xml) = fs::read_to_string(info_path) {
            (
                extract_xml_tag(&xml, "description"),
                extract_xml_tag(&xml, "date"),
            )
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    SnapshotBootStatus {
        is_snapshot_boot: snapshot_id.is_some(),
        snapshot_id,
        subvolume,
        overlay,
        description,
        date,
    }
}

/// Installs Void Linux kernel and hourly snapper hooks for `conchy-snap-boot`.
pub fn install_hooks(root: &Path) -> Result<Vec<PathBuf>> {
    let hook_script = "#!/bin/sh\n[ -x /usr/bin/conchy-snap-boot ] && exec /usr/bin/conchy-snap-boot sync\nexit 0\n";
    let targets = [
        root.join("etc/kernel.d/post-install/90-conchy-snap-boot"),
        root.join("etc/kernel.d/post-remove/90-conchy-snap-boot"),
        root.join("etc/cron.hourly/z-conchy-snap-boot"),
    ];
    for path in &targets {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, hook_script)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(targets.to_vec())
}
