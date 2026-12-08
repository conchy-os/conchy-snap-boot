# Agent Guide for conchy-snap-boot

`conchy-snap-boot` manages Limine snapshot boot entries (`/+Snapshots`), deduplicated snapshot kernels on the EFI System Partition (`/boot/conchy-kernels/<kver>/`), ESP free-space limits, and runtime snapshot-boot detection on Conchy OS (Void Linux + Btrfs + Snapper + Limine + dracut `70overlayfs`, no systemd).

## Rules
- All code, comments, documentation, and commit messages in this repository are in **English**.
- Preserve user entries outside `# BEGIN conchy-snap-boot` / `# END conchy-snap-boot` in `/boot/limine.conf`.
- Never write snapshot entries if ESP free space would drop below the safety threshold (`--min-free-mb`, default `64` MiB).
- Validate formatting, clippy, and unit/integration tests before committing:
  `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
