# Changelog

All notable changes to **Btrfs Rewind (`btrw`)** are documented in this file.

## [0.2.0] - 2026-12-05

### Added
* **Btrfs Snapshot Space Overhead Analyzer (`F4` / `S`):**
  * On-demand read-only analyzer that reads the committed Btrfs superblocks, chunk tree, root tree, and all subvolume trees directly via `O_RDONLY | O_DIRECT` block reads with full CRC32C verification (including x86_64 SSE4.2 hardware acceleration).
  * Computes the exact set difference `union(RO snapshots) − union(live/other subvolumes)` without requiring Btrfs `qgroups` — capturing compressed data shared exclusively across multiple snapshots (which summing per-snapshot `btrfs filesystem du` `Exclusive` columns misses), snapshot-only filesystem-tree metadata, and physical disk usage across `SINGLE`, `DUP`, `RAID1`, `RAID1C3`, and `RAID1C4` profiles.
  * Displays a complete breakdown: **Selected snapshot** (step through snapshots interactively with `[` / `]` or `←` / `→` to inspect per-snapshot total, shared-with-live, shared-with-other-snapshots, and exclusive reclaimable logical/physical RAID bytes), **Total**, **Shared**, **Private to snapshots (reclaimable overhead)**, and **Directly reported by Btrfs kernel (`BTRFS_IOC_SPACE_INFO`)**.
  * Runs in an isolated worker subprocess (`btrw --internal-space-scan`) that closes inherited file descriptors, disables core dumps, drops root privileges to `nobody:nogroup` (`65534:65534`) with all Linux capabilities cleared, and installs a fail-closed `seccomp` BPF filter allowing only `pread64` from the pinned read-only block devices.
  * Automatically detects concurrent Btrfs transaction commits (both between subvolumes and after completion) and retries cleanly inside the sandbox with short backoff, while remaining immediately cancellable with `Esc`.
  * Full English and Czech localization (`en.ftl` / `cs.ftl`) and unit test coverage for CRC32C, RAID factors, compression/sharing/preallocation/inline/hole accounting, and IPC wire format.

### Changed
* Moved **External GUI Diff** shortcut from `F4` to `Shift+F2` so **`F4 Space` / `F4 Prostor`** (also `S`) is directly visible in the main function-key bar.

### Fixed
* **Snapshot picker `btrfs filesystem du` reliability:**
  * Read both `stdout` and `stderr` as raw bytes (preserving non-UTF-8 warnings) and mark exit-0 runs with non-empty `stderr` (such as `Permission denied` on subdirectories) as incomplete (`~`) with the warning reason shown for the selected row instead of caching them as clean totals.
  * Retry failed and incomplete entries on `s`, preserve previous values as stale (`~`) if a forced `Space` refresh fails, ignore repeated `s` while a batch is already running, preserve already-delivered results on `Esc`, and report unexpected worker termination.
  * Cancel and reap the `btrfs filesystem du` subprocess cleanly when leaving the snapshot picker (`Enter` / double-click / `q` / `Esc`) and on application exit or `SIGTERM`/`SIGHUP`.

## [0.1.0] - 2026-11-24

### Added
* Initial public release of **Btrfs Rewind (`btrw`)**:
  * Midnight Commander–style dual-pane TUI with mouse support, synchronized navigation, sorting, filtering, and virtual subvolume nesting tree (`F8` / `g`).
  * Automatic Btrfs subvolume and snapshot discovery (`btrbk`, `snapper`, `timeshift`, manual, top-level `subvol=/`, and unmounted subvolumes via `--snapshots-dir`) using kernel `parent_uuid == uuid` and true `otime` timestamps.
  * Collapsible Day → Hour snapshot picker (`1` / `2`), timeline bar with exact width calculation for hundreds of snapshots, and background `btrfs filesystem du`.
  * Hybrid diff engine: binary `btrfs send --no-data` TLV parser for RO ↔ RO, strict read-only `FIEMAP` + `BTRFS_IOC_TREE_SEARCH` extent comparison for RO ↔ `LIVE`, optional temporary RO snapshot mode with orphan cleanup registry, built-in unified & side-by-side diff viewer, `.patch` export (`F2`), queued async directory summaries (`Space`), and de-escalated external GUI diff (`F4`).
  * Time-Travel file history viewer (`F3`) with `FIEMAP` deduplication, 2-version pinning, and `.patch` export.
  * Safe atomic file recovery (`F5` / `F6`) with mandatory `y` confirmation, TOCTOU checks, mount/subvolume boundary enforcement, auto-discovered snapshot root protection, `.bak` backups, and Btrfs `FICLONE` reflinks.
  * In-app `F9` settings (`~/.config/btrw/config.toml`), English & Czech localization, and universal static `x86_64-unknown-linux-musl` `.deb` (`xz`) and `.tar.gz` release builds.
