use std::fs;
use std::process::Command;

use conchy_snap_boot::{
    MANAGED_BEGIN, MANAGED_END, SyncConfig, compare_kernel_versions, detect_snapshot_boot,
    install_hooks, select_deletable_broken_subvols, sync_snapshots, update_primary_entry,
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
