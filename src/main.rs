use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use conchy_snap_boot::{
    DEFAULT_MAX_ENTRIES, SnapshotEntry, SyncConfig, detect_snapshot_boot, install_hooks,
    kernel_status, pin_kernel, sync_snapshots, unpin_kernel,
};

#[derive(Debug, Parser)]
#[command(
    name = "conchy-snap-boot",
    version,
    about = "Manage Limine Btrfs snapshot boot entries and detect snapshot boots"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Synchronize Limine /+Snapshots entries and deduplicated kernels on the ESP
    Sync {
        #[arg(long, default_value = "/")]
        root: PathBuf,
        #[arg(long, default_value = "/boot")]
        esp: PathBuf,
        #[arg(long, default_value = "/boot/limine.conf")]
        limine_conf: PathBuf,
        #[arg(long, default_value_t = DEFAULT_MAX_ENTRIES)]
        max_entries: usize,
        #[arg(long, default_value_t = 64)]
        min_free_mb: u64,
        #[arg(long, default_value = "boot():")]
        boot_prefix: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        snapshots_json: Option<PathBuf>,
        #[arg(long)]
        mock_free_bytes: Option<u64>,
        /// Force Secure Boot BLAKE2b hashing, limine enroll-config, and sbctl signing
        #[arg(long)]
        secure_boot: bool,
        /// Explicitly set the kernel version for the primary `/Conchy OS` Limine entry
        #[arg(long, alias = "kernel")]
        primary_kernel: Option<String>,
    },
    /// Pin the primary `/Conchy OS` Limine entry to a specific kernel version
    Pin {
        /// Kernel version to pin (e.g. `6.18.68_1`)
        kernel: String,
        #[arg(long, default_value = "/")]
        root: PathBuf,
        #[arg(long, default_value = "/boot")]
        esp: PathBuf,
        #[arg(long, default_value = "/boot/limine.conf")]
        limine_conf: PathBuf,
        #[arg(long, default_value_t = DEFAULT_MAX_ENTRIES)]
        max_entries: usize,
        #[arg(long, default_value_t = 64)]
        min_free_mb: u64,
        #[arg(long, default_value = "boot():")]
        boot_prefix: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        /// Force Secure Boot BLAKE2b hashing, limine enroll-config, and sbctl signing
        #[arg(long)]
        secure_boot: bool,
    },
    /// Remove persistent kernel pinning and revert `/Conchy OS` to the latest installed kernel
    Unpin {
        #[arg(long, default_value = "/")]
        root: PathBuf,
        #[arg(long, default_value = "/boot")]
        esp: PathBuf,
        #[arg(long, default_value = "/boot/limine.conf")]
        limine_conf: PathBuf,
        #[arg(long, default_value_t = DEFAULT_MAX_ENTRIES)]
        max_entries: usize,
        #[arg(long, default_value_t = 64)]
        min_free_mb: u64,
        #[arg(long, default_value = "boot():")]
        boot_prefix: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        /// Force Secure Boot BLAKE2b hashing, limine enroll-config, and sbctl signing
        #[arg(long)]
        secure_boot: bool,
    },
    /// Show current kernel pinning and resolved primary kernel status
    Status {
        #[arg(long, default_value = "/")]
        root: PathBuf,
        #[arg(long, default_value = "/boot")]
        esp: PathBuf,
        #[arg(long, default_value = "/boot/limine.conf")]
        limine_conf: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Detect if the running system booted from a read-only Btrfs snapshot
    DetectSnapshotBoot {
        #[arg(long)]
        json: bool,
        #[arg(long, default_value = "/proc/cmdline")]
        cmdline_path: PathBuf,
        #[arg(long, default_value = "/proc/self/mountinfo")]
        mountinfo_path: PathBuf,
        #[arg(long, default_value = "/")]
        root: PathBuf,
    },
    /// Install Void kernel.d and cron.hourly hooks
    InstallHook {
        #[arg(long, default_value = "/")]
        root: PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Sync {
            root,
            esp,
            limine_conf,
            max_entries,
            min_free_mb,
            boot_prefix,
            dry_run,
            json,
            snapshots_json,
            mock_free_bytes,
            secure_boot,
            primary_kernel,
        } => {
            let snapshots_override = if let Some(path) = snapshots_json {
                let raw = fs::read_to_string(&path)?;
                let parsed: Vec<SnapshotEntry> = serde_json::from_str(&raw)?;
                Some(parsed)
            } else {
                None
            };
            let cfg = SyncConfig {
                root,
                esp,
                limine_conf,
                max_entries,
                min_free_bytes: min_free_mb.saturating_mul(1024 * 1024),
                boot_prefix,
                dry_run,
                snapshots_override,
                available_space_override: mock_free_bytes,
                secure_boot: secure_boot.then_some(true),
                primary_kernel,
            };
            let report = sync_snapshots(&cfg)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "conchy-snap-boot: {} entries ({} skipped for ESP space), {} pruned kernels, {} MiB free remaining",
                    report.added_entries.len(),
                    report.skipped_for_space.len(),
                    report.pruned_kernels.len(),
                    report.free_bytes_after / (1024 * 1024)
                );
            }
        }
        Commands::Pin {
            kernel,
            root,
            esp,
            limine_conf,
            max_entries,
            min_free_mb,
            boot_prefix,
            dry_run,
            json,
            secure_boot,
        } => {
            let cfg = SyncConfig {
                root,
                esp,
                limine_conf,
                max_entries,
                min_free_bytes: min_free_mb.saturating_mul(1024 * 1024),
                boot_prefix,
                dry_run,
                snapshots_override: None,
                available_space_override: None,
                secure_boot: secure_boot.then_some(true),
                primary_kernel: None,
            };
            let report = pin_kernel(&cfg, &kernel)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "conchy-snap-boot: pinned_kernel={} primary_kernel={}",
                    report.pinned_kernel.as_deref().unwrap_or("none"),
                    report.primary_kernel.as_deref().unwrap_or("none")
                );
            }
        }
        Commands::Unpin {
            root,
            esp,
            limine_conf,
            max_entries,
            min_free_mb,
            boot_prefix,
            dry_run,
            json,
            secure_boot,
        } => {
            let cfg = SyncConfig {
                root,
                esp,
                limine_conf,
                max_entries,
                min_free_bytes: min_free_mb.saturating_mul(1024 * 1024),
                boot_prefix,
                dry_run,
                snapshots_override: None,
                available_space_override: None,
                secure_boot: secure_boot.then_some(true),
                primary_kernel: None,
            };
            let report = unpin_kernel(&cfg)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "conchy-snap-boot: unpinned (primary_kernel={})",
                    report.primary_kernel.as_deref().unwrap_or("none")
                );
            }
        }
        Commands::Status {
            root,
            esp,
            limine_conf,
            json,
        } => {
            let cfg = SyncConfig {
                root,
                esp,
                limine_conf,
                dry_run: true,
                ..SyncConfig::system_default()
            };
            let status = kernel_status(&cfg)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!(
                    "pinned_kernel: {}",
                    status.pinned_kernel.as_deref().unwrap_or("auto (unpinned)")
                );
                println!(
                    "primary_kernel: {}",
                    status.primary_kernel.as_deref().unwrap_or("none")
                );
                println!(
                    "installed_kernels: {}",
                    if status.installed_kernels.is_empty() {
                        "none".to_string()
                    } else {
                        status.installed_kernels.join(", ")
                    }
                );
            }
        }
        Commands::DetectSnapshotBoot {
            json,
            cmdline_path,
            mountinfo_path,
            root,
        } => {
            let cmdline = fs::read_to_string(&cmdline_path).unwrap_or_default();
            let mountinfo = fs::read_to_string(&mountinfo_path).unwrap_or_default();
            let status = detect_snapshot_boot(&cmdline, &mountinfo, &root);
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else if status.is_snapshot_boot {
                println!(
                    "Booted from snapshot #{} ({}){}",
                    status.snapshot_id.unwrap_or(0),
                    status.date.as_deref().unwrap_or("unknown date"),
                    status
                        .description
                        .as_deref()
                        .map(|d| format!(": {d}"))
                        .unwrap_or_default()
                );
            } else {
                println!("Booted from normal root subvolume");
            }
        }
        Commands::InstallHook { root } => {
            let installed = install_hooks(&root)?;
            for p in installed {
                println!("installed {}", p.display());
            }
        }
    }
    Ok(())
}
