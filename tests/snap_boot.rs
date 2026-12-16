use std::fs;
use std::process::Command;

use conchy_snap_boot::{
    MANAGED_BEGIN, MANAGED_END, SyncConfig, compare_kernel_versions, detect_snapshot_boot,
    install_hooks, pin_kernel, read_pinned_kernel, resolve_primary_kernel,
    select_deletable_broken_subvols, sync_snapshots, unpin_kernel, update_primary_entry,
    write_pinned_kernel,
};
use tempfile::TempDir;

fn setup_mock_system(root: &std::path::Path) {
    fs::create_dir_all(root.join("boot")).unwrap();
    fs::write(root.join("boot/vmlinuz-6.18.67_1"), vec![b'K'; 4096]).unwrap();
    fs::write(root.join("boot/initramfs-6.18.67_1.img"), vec![b'I'; 4096]).unwrap();

    fs::write(
        root.join("boot/limine.conf"),
        "timeout: 5\n\n/Conchy OS\n    protocol: linux\n    path: boot():/vmlinuz-6.18.67_1\n    module_path: boot():/initramfs-6.18.67_1.img\n    cmdline: root=UUID=abc rootflags=subvol=@ rw quiet\n",
    )
    .unwrap();

    for (id, date, desc) in [
        (1u64, "2026-12-07 10:00:00", "initial-install"),
        (2u64, "2026-12-08 11:00:00", "pre: conchy-shell"),
    ] {
        let snap_dir = root.join(format!(".snapshots/{id}"));
        fs::create_dir_all(snap_dir.join("snapshot/lib/modules/6.18.67_1")).unwrap();
        fs::write(
            snap_dir.join("info.xml"),
            format!(
                "<snapshot>\n  <type>single</type>\n  <num>{id}</num>\n  <date>{date}</date>\n  <description>{desc}</description>\n</snapshot>\n"
            ),
        )
        .unwrap();
    }
}

#[test]
fn sync_generates_limine_submenu_and_deduplicates_kernels() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_mock_system(root);

    let cfg = SyncConfig {
        root: root.to_path_buf(),
        esp: root.join("boot"),
        limine_conf: root.join("boot/limine.conf"),
        max_entries: 10,
        min_free_bytes: 1024 * 1024,
        boot_prefix: "boot():".into(),
        dry_run: false,
        snapshots_override: None,
        available_space_override: Some(128 * 1024 * 1024),
        secure_boot: None,
        primary_kernel: None,
    };

    let report = sync_snapshots(&cfg).unwrap();
    assert_eq!(report.added_entries, vec![2, 1]);
    assert!(report.skipped_for_space.is_empty());
    assert!(report.changed);

    let conf = fs::read_to_string(root.join("boot/limine.conf")).unwrap();
    assert!(conf.contains("/Conchy OS"));
    assert!(conf.contains(MANAGED_BEGIN));
    assert!(conf.contains(MANAGED_END));
    assert!(conf.contains("/+Snapshots"));
    assert!(conf.contains("rootflags=subvol=@snapshots/2/snapshot rd.overlay=1 rw"));
    assert!(conf.contains("boot():/conchy-kernels/6.18.67_1/vmlinuz"));
    assert!(root.join("boot/conchy-kernels/6.18.67_1/vmlinuz").exists());

    // Idempotent second run.
    let report2 = sync_snapshots(&cfg).unwrap();
    assert!(!report2.changed);
}

#[test]
fn esp_budget_skips_new_kernels_when_below_reserve() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_mock_system(root);

    // Give snapshot 1 an older distinct kernel that won't fit within tiny reserve.
    let old_boot = root.join(".snapshots/1/snapshot/boot");
    fs::create_dir_all(&old_boot).unwrap();
    fs::write(old_boot.join("vmlinuz-6.17.1_1"), vec![b'O'; 200_000]).unwrap();
    fs::write(old_boot.join("initramfs-6.17.1_1.img"), vec![b'P'; 200_000]).unwrap();

    let cfg = SyncConfig {
        root: root.to_path_buf(),
        esp: root.join("boot"),
        limine_conf: root.join("boot/limine.conf"),
        max_entries: 10,
        min_free_bytes: 64 * 1024 * 1024,
        boot_prefix: "boot():".into(),
        dry_run: false,
        snapshots_override: None,
        // Only 20 KiB above reserve -> fits 6.18.67_1 (8 KiB) for snap 2, skips 6.17.1_1 (400 KiB) for snap 1.
        available_space_override: Some(64 * 1024 * 1024 + 20_000),
        secure_boot: None,
        primary_kernel: None,
    };

    let report = sync_snapshots(&cfg).unwrap();
    assert_eq!(report.added_entries, vec![2]);
    assert_eq!(report.skipped_for_space, vec![1]);
    assert!(!root.join("boot/conchy-kernels/6.17.1_1").exists());
}

#[test]
fn detects_snapshot_boot_from_cmdline_and_mountinfo() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_mock_system(root);

    let status = detect_snapshot_boot(
        "root=UUID=abc rootflags=subvol=@snapshots/2/snapshot rd.overlay=1 rw",
        "26 1 0:30 /@snapshots/2/snapshot / rw,relatime shared:1 - overlay overlay rw\n",
        root,
    );
    assert!(status.is_snapshot_boot);
    assert_eq!(status.snapshot_id, Some(2));
    assert!(status.overlay);
    assert_eq!(status.description.as_deref(), Some("pre: conchy-shell"));
    assert_eq!(status.date.as_deref(), Some("2026-12-08 11:00:00"));

    let normal = detect_snapshot_boot(
        "root=UUID=abc rootflags=subvol=@ rw quiet",
        "26 1 0:30 /@ / rw,relatime shared:1 - btrfs /dev/vda2 rw\n",
        root,
    );
    assert!(!normal.is_snapshot_boot);
    assert_eq!(normal.snapshot_id, None);
}

#[test]
fn cli_detect_and_install_hook_work() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_mock_system(root);
    install_hooks(root).unwrap();
    assert!(
        root.join("etc/kernel.d/post-install/90-conchy-snap-boot")
            .exists()
    );
    assert!(root.join("etc/cron.hourly/z-conchy-snap-boot").exists());

    let cmdline_f = root.join("cmdline");
    let mount_f = root.join("mountinfo");
    fs::write(
        &cmdline_f,
        "rootflags=subvol=@snapshots/1/snapshot rd.overlay=1",
    )
    .unwrap();
    fs::write(&mount_f, "").unwrap();

    let bin = env!("CARGO_BIN_EXE_conchy-snap-boot");
    let out = Command::new(bin)
        .args([
            "detect-snapshot-boot",
            "--json",
            "--cmdline-path",
            cmdline_f.to_str().unwrap(),
            "--mountinfo-path",
            mount_f.to_str().unwrap(),
            "--root",
            root.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"is_snapshot_boot\": true"));
    assert!(stdout.contains("\"snapshot_id\": 1"));
}

#[test]
fn secure_boot_injects_blake2b_hashes_idempotently() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_mock_system(root);

    let raw = fs::read_to_string(root.join("boot/limine.conf")).unwrap();
    let hashed =
        conchy_snap_boot::inject_blake2b_hashes(&raw, &root.join("boot"), "boot():").unwrap();
    let expected_vmlinuz = conchy_snap_boot::blake2b::blake2b_512_hex(&vec![b'K'; 4096]);
    let expected_initrd = conchy_snap_boot::blake2b::blake2b_512_hex(&vec![b'I'; 4096]);
    assert!(hashed.contains(&format!(
        "path: boot():/vmlinuz-6.18.67_1#{expected_vmlinuz}"
    )));
    assert!(hashed.contains(&format!(
        "module_path: boot():/initramfs-6.18.67_1.img#{expected_initrd}"
    )));

    // Re-running on already hashed config is idempotent.
    let hashed2 =
        conchy_snap_boot::inject_blake2b_hashes(&hashed, &root.join("boot"), "boot():").unwrap();
    assert_eq!(hashed, hashed2);
}

#[test]
fn version_aware_kernel_sorting_orders_numeric_segments_correctly() {
    let mut versions = vec![
        "6.9.0_1",
        "7.3.0_1",
        "6.18.0_1",
        "6.18.67_10",
        "6.18.67_2",
        "6.18.0-rc1_1",
    ];
    versions.sort_by(|a, b| compare_kernel_versions(a, b));
    assert_eq!(
        versions,
        vec![
            "6.9.0_1",
            "6.18.0-rc1_1",
            "6.18.0_1",
            "6.18.67_2",
            "6.18.67_10",
            "7.3.0_1",
        ]
    );
}

#[test]
fn sync_auto_updates_primary_conchy_entry_and_preserves_cmdline_and_other_entries() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("boot")).unwrap();

    // Three kernels installed: lexicographical sort would pick 6.9.0_1 over 6.18.0_1,
    // while version-aware sort must pick 7.3.0_1.
    for (kver, kb, ib) in [
        ("6.9.0_1", b'A', b'a'),
        ("6.18.0_1", b'B', b'b'),
        ("7.3.0_1", b'C', b'c'),
    ] {
        fs::write(root.join(format!("boot/vmlinuz-{kver}")), vec![kb; 2048]).unwrap();
        fs::write(
            root.join(format!("boot/initramfs-{kver}.img")),
            vec![ib; 2048],
        )
        .unwrap();
    }

    fs::write(
        root.join("boot/limine.conf"),
        concat!(
            "timeout: 5\n\n",
            "/Conchy OS\n",
            "    protocol: linux\n",
            "    path: boot():/vmlinuz-6.9.0_1\n",
            "    module_path: boot():/intel-ucode.img\n",
            "    module_path: boot():/initramfs-6.9.0_1.img\n",
            "    cmdline: root=UUID=deadbeef rootflags=subvol=@ rw quiet splash mitigations=off\n\n",
            "/Windows Boot Manager\n",
            "    protocol: efi\n",
            "    path: boot():/EFI/Microsoft/Boot/bootmgfw.efi\n",
        ),
    )
    .unwrap();

    // Snapshot 1 has both 6.9.0_1 and 6.18.0_1 modules -> must pick 6.18.0_1 (not 6.9.0_1).
    let snap1 = root.join(".snapshots/1");
    fs::create_dir_all(snap1.join("snapshot/lib/modules/6.9.0_1")).unwrap();
    fs::create_dir_all(snap1.join("snapshot/lib/modules/6.18.0_1")).unwrap();
    fs::write(
        snap1.join("info.xml"),
        "<snapshot><type>single</type><num>1</num><date>2026-12-08 12:00:00</date><description>pre-upgrade</description></snapshot>\n",
    )
    .unwrap();

    let cfg = SyncConfig {
        root: root.to_path_buf(),
        esp: root.join("boot"),
        limine_conf: root.join("boot/limine.conf"),
        max_entries: 10,
        min_free_bytes: 1024 * 1024,
        boot_prefix: "boot():".into(),
        dry_run: false,
        snapshots_override: None,
        available_space_override: Some(128 * 1024 * 1024),
        secure_boot: Some(false),
        primary_kernel: None,
    };

    let report = sync_snapshots(&cfg).unwrap();
    assert_eq!(report.primary_kernel.as_deref(), Some("7.3.0_1"));
    assert!(report.changed);

    let conf = fs::read_to_string(root.join("boot/limine.conf")).unwrap();
    // Primary entry updated to 7.3.0_1
    assert!(conf.contains("    path: boot():/vmlinuz-7.3.0_1\n"));
    assert!(conf.contains("    module_path: boot():/initramfs-7.3.0_1.img\n"));
    // Microcode module, custom cmdline, and non-Conchy entry preserved verbatim
    assert!(conf.contains("    module_path: boot():/intel-ucode.img\n"));
    assert!(conf.contains(
        "    cmdline: root=UUID=deadbeef rootflags=subvol=@ rw quiet splash mitigations=off\n"
    ));
    assert!(conf.contains("/Windows Boot Manager\n"));
    assert!(conf.contains("    path: boot():/EFI/Microsoft/Boot/bootmgfw.efi\n"));
    // Snapshot 1 picked 6.18.0_1 over 6.9.0_1
    assert!(conf.contains("boot():/conchy-kernels/6.18.0_1/vmlinuz"));
    assert!(!conf.contains("boot():/conchy-kernels/6.9.0_1/vmlinuz"));
}

#[test]
fn primary_entry_update_with_secure_boot_hashes_and_explicit_override() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("boot/conchy-kernels/6.18.0_1")).unwrap();
    fs::write(root.join("boot/vmlinuz-7.3.0_1"), vec![b'N'; 2048]).unwrap();
    fs::write(root.join("boot/initramfs-7.3.0_1.img"), vec![b'n'; 2048]).unwrap();
    // Older rollback kernel only exists in conchy-kernels cache initially.
    fs::write(
        root.join("boot/conchy-kernels/6.18.0_1/vmlinuz"),
        vec![b'O'; 2048],
    )
    .unwrap();
    fs::write(
        root.join("boot/conchy-kernels/6.18.0_1/initramfs.img"),
        vec![b'o'; 2048],
    )
    .unwrap();

    fs::write(
        root.join("boot/limine.conf"),
        "timeout: 5\n\n/Conchy OS\n    protocol: linux\n    path: boot():/vmlinuz-7.3.0_1#oldhash\n    module_path: boot():/initramfs-7.3.0_1.img#oldhash\n    cmdline: root=UUID=abc rootflags=subvol=@ rw quiet\n",
    )
    .unwrap();

    // Explicit primary_kernel override restores missing kernel from conchy-kernels and pins /Conchy OS.
    let cfg = SyncConfig {
        root: root.to_path_buf(),
        esp: root.join("boot"),
        limine_conf: root.join("boot/limine.conf"),
        max_entries: 10,
        min_free_bytes: 1024 * 1024,
        boot_prefix: "boot():".into(),
        dry_run: false,
        snapshots_override: Some(Vec::new()),
        available_space_override: Some(128 * 1024 * 1024),
        secure_boot: Some(false),
        primary_kernel: Some("6.18.0_1".into()),
    };

    let report = sync_snapshots(&cfg).unwrap();
    assert_eq!(report.primary_kernel.as_deref(), Some("6.18.0_1"));
    assert!(root.join("boot/vmlinuz-6.18.0_1").exists());
    assert!(root.join("boot/initramfs-6.18.0_1.img").exists());

    let conf = fs::read_to_string(root.join("boot/limine.conf")).unwrap();
    assert!(conf.contains("    path: boot():/vmlinuz-6.18.0_1\n"));
    assert!(conf.contains("    module_path: boot():/initramfs-6.18.0_1.img\n"));

    // Verify Secure Boot hashing attaches fresh BLAKE2b-512 hashes to updated primary entry.
    let updated = update_primary_entry(&conf, "6.18.0_1", "boot():");
    let hashed =
        conchy_snap_boot::inject_blake2b_hashes(&updated, &root.join("boot"), "boot():").unwrap();
    let expected_vmlinuz = conchy_snap_boot::blake2b::blake2b_512_hex(&vec![b'O'; 2048]);
    let expected_initrd = conchy_snap_boot::blake2b::blake2b_512_hex(&vec![b'o'; 2048]);
    assert!(hashed.contains(&format!(
        "    path: boot():/vmlinuz-6.18.0_1#{expected_vmlinuz}"
    )));
    assert!(hashed.contains(&format!(
        "    module_path: boot():/initramfs-6.18.0_1.img#{expected_initrd}"
    )));

    // Dry-run with secure_boot: Some(true) also computes limine_conf_blake2b without invoking sbctl.
    let sb_dry = SyncConfig {
        dry_run: true,
        secure_boot: Some(true),
        ..cfg
    };
    let sb_report = sync_snapshots(&sb_dry).unwrap();
    assert!(sb_report.secure_boot_enabled);
    assert!(!sb_report.secure_boot_signed);
    assert!(sb_report.limine_conf_blake2b.is_some());
}

#[test]
fn broken_subvolume_cleanup_skips_mounted_and_selects_unmounted() {
    let mountinfo = concat!(
        "26 1 0:30 /@broken-20261216100000 / rw,relatime shared:1 - btrfs /dev/vda2 rw\n",
        "27 26 0:30 /@snapshots /.snapshots rw,relatime shared:2 - btrfs /dev/vda2 rw\n",
    );
    let entries = [
        "@",
        "@snapshots",
        "@home",
        "@broken-20261215090000",
        "@broken-20261216100000",
        "@broken-20261214080000",
    ];
    let deletable = select_deletable_broken_subvols(entries, mountinfo);
    assert_eq!(
        deletable,
        vec![
            "@broken-20261214080000".to_string(),
            "@broken-20261215090000".to_string(),
        ]
    );
}

fn setup_dual_kernel_system(root: &std::path::Path) {
    fs::create_dir_all(root.join("boot")).unwrap();
    fs::write(root.join("boot/vmlinuz-6.18.68_1"), vec![b'L'; 4096]).unwrap();
    fs::write(root.join("boot/initramfs-6.18.68_1.img"), vec![b'l'; 4096]).unwrap();
    fs::write(root.join("boot/vmlinuz-7.3.0_1"), vec![b'M'; 4096]).unwrap();
    fs::write(root.join("boot/initramfs-7.3.0_1.img"), vec![b'm'; 4096]).unwrap();

    fs::write(
        root.join("boot/limine.conf"),
        "timeout: 5\n\n/Conchy OS\n    protocol: linux\n    path: boot():/vmlinuz-7.3.0_1\n    module_path: boot():/initramfs-7.3.0_1.img\n    cmdline: root=UUID=abc rootflags=subvol=@ rw quiet\n",
    )
    .unwrap();
}

#[test]
fn pin_kernel_persists_across_syncs_and_rehashes_secure_boot() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_dual_kernel_system(root);

    let cfg = SyncConfig {
        root: root.to_path_buf(),
        esp: root.join("boot"),
        limine_conf: root.join("boot/limine.conf"),
        max_entries: 10,
        min_free_bytes: 1024 * 1024,
        boot_prefix: "boot():".into(),
        dry_run: false,
        snapshots_override: Some(Vec::new()),
        available_space_override: Some(128 * 1024 * 1024),
        secure_boot: Some(false),
        primary_kernel: None,
    };

    // Baseline sync without pin picks latest kernel 7.3.0_1.
    let base_report = sync_snapshots(&cfg).unwrap();
    assert_eq!(base_report.primary_kernel.as_deref(), Some("7.3.0_1"));
    assert_eq!(base_report.pinned_kernel, None);

    // Record Secure Boot config hash before pinning.
    let sb_dry_before = sync_snapshots(&SyncConfig {
        dry_run: true,
        secure_boot: Some(true),
        ..cfg.clone()
    })
    .unwrap();
    assert!(sb_dry_before.secure_boot_enabled);
    let hash_before = sb_dry_before.limine_conf_blake2b.clone().unwrap();

    // Pin to 6.18.68_1.
    let pin_report = pin_kernel(&cfg, "6.18.68_1").unwrap();
    assert_eq!(pin_report.pinned_kernel.as_deref(), Some("6.18.68_1"));
    assert_eq!(pin_report.primary_kernel.as_deref(), Some("6.18.68_1"));
    assert!(pin_report.changed);

    // Verify etc/conchy/kernel.conf was persisted.
    let conf_file = fs::read_to_string(root.join("etc/conchy/kernel.conf")).unwrap();
    assert!(conf_file.contains("pinned_kernel=6.18.68_1"));
    assert_eq!(read_pinned_kernel(root).as_deref(), Some("6.18.68_1"));

    // Verify /Conchy OS switched to 6.18.68_1.
    let limine = fs::read_to_string(root.join("boot/limine.conf")).unwrap();
    assert!(limine.contains("    path: boot():/vmlinuz-6.18.68_1\n"));
    assert!(limine.contains("    module_path: boot():/initramfs-6.18.68_1.img\n"));

    // Subsequent sync_snapshots MUST keep 6.18.68_1 and NOT jump back to 7.3.0_1.
    let resync = sync_snapshots(&cfg).unwrap();
    assert_eq!(resync.pinned_kernel.as_deref(), Some("6.18.68_1"));
    assert_eq!(resync.primary_kernel.as_deref(), Some("6.18.68_1"));
    assert!(!resync.changed);
    let limine_after = fs::read_to_string(root.join("boot/limine.conf")).unwrap();
    assert!(limine_after.contains("    path: boot():/vmlinuz-6.18.68_1\n"));

    // Under Secure Boot, BLAKE2b hashes are recomputed for the pinned kernel and config hash changes.
    let hashed =
        conchy_snap_boot::inject_blake2b_hashes(&limine_after, &root.join("boot"), "boot():")
            .unwrap();
    let expected_vmlinuz = conchy_snap_boot::blake2b::blake2b_512_hex(&vec![b'L'; 4096]);
    let expected_initrd = conchy_snap_boot::blake2b::blake2b_512_hex(&vec![b'l'; 4096]);
    assert!(hashed.contains(&format!(
        "    path: boot():/vmlinuz-6.18.68_1#{expected_vmlinuz}\n"
    )));
    assert!(hashed.contains(&format!(
        "    module_path: boot():/initramfs-6.18.68_1.img#{expected_initrd}\n"
    )));

    let sb_dry_after = sync_snapshots(&SyncConfig {
        dry_run: true,
        secure_boot: Some(true),
        ..cfg
    })
    .unwrap();
    assert!(sb_dry_after.secure_boot_enabled);
    assert_eq!(sb_dry_after.pinned_kernel.as_deref(), Some("6.18.68_1"));
    assert_eq!(sb_dry_after.primary_kernel.as_deref(), Some("6.18.68_1"));
    let hash_after = sb_dry_after.limine_conf_blake2b.unwrap();
    assert_ne!(hash_before, hash_after);
}

#[test]
fn unpin_kernel_removes_config_and_reverts_to_latest() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_dual_kernel_system(root);

    let cfg = SyncConfig {
        root: root.to_path_buf(),
        esp: root.join("boot"),
        limine_conf: root.join("boot/limine.conf"),
        max_entries: 10,
        min_free_bytes: 1024 * 1024,
        boot_prefix: "boot():".into(),
        dry_run: false,
        snapshots_override: Some(Vec::new()),
        available_space_override: Some(128 * 1024 * 1024),
        secure_boot: Some(false),
        primary_kernel: None,
    };

    pin_kernel(&cfg, "6.18.68_1").unwrap();
    assert!(root.join("etc/conchy/kernel.conf").exists());

    let unpin_report = unpin_kernel(&cfg).unwrap();
    assert!(!root.join("etc/conchy/kernel.conf").exists());
    assert_eq!(read_pinned_kernel(root), None);
    assert_eq!(unpin_report.pinned_kernel, None);
    assert_eq!(unpin_report.primary_kernel.as_deref(), Some("7.3.0_1"));
    assert!(unpin_report.changed);

    let limine = fs::read_to_string(root.join("boot/limine.conf")).unwrap();
    assert!(limine.contains("    path: boot():/vmlinuz-7.3.0_1\n"));
    assert!(limine.contains("    module_path: boot():/initramfs-7.3.0_1.img\n"));
}

#[test]
fn pinned_kernel_gracefully_falls_back_when_deleted_from_esp() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_dual_kernel_system(root);

    let cfg = SyncConfig {
        root: root.to_path_buf(),
        esp: root.join("boot"),
        limine_conf: root.join("boot/limine.conf"),
        max_entries: 10,
        min_free_bytes: 1024 * 1024,
        boot_prefix: "boot():".into(),
        dry_run: false,
        snapshots_override: Some(Vec::new()),
        available_space_override: Some(128 * 1024 * 1024),
        secure_boot: Some(false),
        primary_kernel: None,
    };

    pin_kernel(&cfg, "6.18.68_1").unwrap();
    assert_eq!(
        resolve_primary_kernel(&cfg).unwrap().as_deref(),
        Some("6.18.68_1")
    );

    // Simulate user removing/purging the pinned kernel from ESP.
    fs::remove_file(root.join("boot/vmlinuz-6.18.68_1")).unwrap();

    // sync_snapshots must NOT error or leave a dead entry — it falls back to 7.3.0_1.
    let report = sync_snapshots(&cfg).unwrap();
    assert_eq!(report.pinned_kernel.as_deref(), Some("6.18.68_1"));
    assert_eq!(report.primary_kernel.as_deref(), Some("7.3.0_1"));
    assert!(report.changed);

    let limine = fs::read_to_string(root.join("boot/limine.conf")).unwrap();
    assert!(limine.contains("    path: boot():/vmlinuz-7.3.0_1\n"));
    assert!(limine.contains("    module_path: boot():/initramfs-7.3.0_1.img\n"));
    assert!(!limine.contains("vmlinuz-6.18.68_1"));
}

#[test]
fn kernel_conf_parsing_and_validation_rules() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    assert_eq!(read_pinned_kernel(root), None);

    // Comments, blank lines, and `auto` return None.
    fs::create_dir_all(root.join("etc/conchy")).unwrap();
    fs::write(
        root.join("etc/conchy/kernel.conf"),
        "\n# comment\n  # indented comment\npinned_kernel = auto\n",
    )
    .unwrap();
    assert_eq!(read_pinned_kernel(root), None);

    // Invalid kernel versions are rejected by write_pinned_kernel.
    for bad in [
        "",
        "auto",
        "../evil",
        "6.18/bad",
        "6.18 bad",
        "6.18\nbad",
        "6.18\x00bad",
    ] {
        assert!(
            write_pinned_kernel(root, Some(bad)).is_err(),
            "expected '{bad:?}' to be rejected"
        );
    }

    // Valid write & remove.
    write_pinned_kernel(root, Some("6.18.68_1")).unwrap();
    assert_eq!(read_pinned_kernel(root).as_deref(), Some("6.18.68_1"));
    write_pinned_kernel(root, None).unwrap();
    assert_eq!(read_pinned_kernel(root), None);
    // Removing again when already absent is a no-op.
    write_pinned_kernel(root, None).unwrap();
}

#[test]
fn cli_pin_status_and_unpin_json_work() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    setup_dual_kernel_system(root);

    let bin = env!("CARGO_BIN_EXE_conchy-snap-boot");
    let esp = root.join("boot");
    let limine_conf = root.join("boot/limine.conf");

    let pin_out = Command::new(bin)
        .args([
            "pin",
            "6.18.68_1",
            "--root",
            root.to_str().unwrap(),
            "--esp",
            esp.to_str().unwrap(),
            "--limine-conf",
            limine_conf.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        pin_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pin_out.stderr)
    );
    let pin_json: serde_json::Value = serde_json::from_slice(&pin_out.stdout).unwrap();
    assert_eq!(pin_json["pinned_kernel"], "6.18.68_1");
    assert_eq!(pin_json["primary_kernel"], "6.18.68_1");

    let status_out = Command::new(bin)
        .args([
            "status",
            "--root",
            root.to_str().unwrap(),
            "--esp",
            esp.to_str().unwrap(),
            "--limine-conf",
            limine_conf.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["pinned_kernel"], "6.18.68_1");
    assert_eq!(status_json["primary_kernel"], "6.18.68_1");

    let unpin_out = Command::new(bin)
        .args([
            "unpin",
            "--root",
            root.to_str().unwrap(),
            "--esp",
            esp.to_str().unwrap(),
            "--limine-conf",
            limine_conf.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(unpin_out.status.success());
    let unpin_json: serde_json::Value = serde_json::from_slice(&unpin_out.stdout).unwrap();
    assert!(unpin_json.get("pinned_kernel").is_none());
    assert_eq!(unpin_json["primary_kernel"], "7.3.0_1");
}
