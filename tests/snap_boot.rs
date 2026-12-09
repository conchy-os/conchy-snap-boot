use std::fs;
use std::process::Command;

use conchy_snap_boot::{
    MANAGED_BEGIN, MANAGED_END, SyncConfig, detect_snapshot_boot, install_hooks, sync_snapshots,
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
