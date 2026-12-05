use super::*;

#[test]
fn crc32c_matches_standard_vector_sw_and_hw() {
    let vec = b"123456789";
    assert_eq!(crc32c_sw(vec), 0xe306_9283);
    assert_eq!(crc32c(vec), 0xe306_9283);
}

#[test]
fn raid_copy_factors_match_btrfs_profiles() {
    assert_eq!(raid_copies(0).unwrap(), 1);
    assert_eq!(raid_copies(BTRFS_BLOCK_GROUP_RAID0).unwrap(), 1);
    assert_eq!(raid_copies(BTRFS_BLOCK_GROUP_RAID1).unwrap(), 2);
    assert_eq!(raid_copies(BTRFS_BLOCK_GROUP_DUP).unwrap(), 2);
    assert_eq!(raid_copies(BTRFS_BLOCK_GROUP_RAID10).unwrap(), 2);
    assert_eq!(raid_copies(BTRFS_BLOCK_GROUP_RAID1C3).unwrap(), 3);
    assert_eq!(raid_copies(BTRFS_BLOCK_GROUP_RAID1C4).unwrap(), 4);
    // RAID5/RAID6 parity bit (1<<7 or 1<<8) must be rejected.
    assert!(raid_copies(1 << 7).is_err());
    assert!(raid_copies(1 << 8).is_err());
}

fn make_test_ctx() -> ScanContext {
    ScanContext {
        devices: Vec::new(),
        super_meta: SuperMeta {
            fsid: [0x11; 16],
            metadata_uuid: [0x11; 16],
            generation: 1,
            root: 0,
            chunk_root: 0,
            chunk_root_generation: 1,
            root_level: 0,
            chunk_root_level: 0,
            nodesize: 16384,
            sectorsize: 4096,
            num_devices: 1,
            sys_chunk_array: Vec::new(),
        },
        kernel_space_valid: true,
        kernel_data_total: 0,
        kernel_data_used: 0,
        kernel_data_physical_used: 0,
        kernel_metadata_used: 0,
        kernel_metadata_physical: 0,
        kernel_total_device_bytes: 0,
        chunks: vec![
            Chunk {
                start: 4096,
                length: 16 * 1024 * 1024,
                flags: BTRFS_BLOCK_GROUP_DATA | BTRFS_BLOCK_GROUP_RAID1,
                stripes: Vec::new(),
            },
            Chunk {
                start: 32 * 1024 * 1024,
                length: 16 * 1024 * 1024,
                flags: BTRFS_BLOCK_GROUP_METADATA | BTRFS_BLOCK_GROUP_RAID1,
                stripes: Vec::new(),
            },
        ],
        roots: Vec::new(),
        blocks: HashMap::new(),
        data: HashMap::new(),
    }
}

#[test]
fn extent_accounting_handles_compression_sharing_prealloc_holes_and_inline() {
    let mut ctx = make_test_ctx();

    // Helper to synthesize a 53-byte btrfs_file_extent_item.
    let mk_ext = |ext_type: u8, compression: u8, disk_bytenr: u64, disk_num_bytes: u64| {
        let mut buf = [0u8; FILE_EXTENT_SIZE];
        buf[16] = compression;
        buf[20] = ext_type;
        buf[21..29].copy_from_slice(&disk_bytenr.to_le_bytes());
        buf[29..37].copy_from_slice(&disk_num_bytes.to_le_bytes());
        buf
    };

    // 1. Compressed extent (4096 bytes on disk, 128 KiB uncompressed) referenced twice by snapshot 0.
    let e1 = mk_ext(BTRFS_FILE_EXTENT_REG, 3, 4096, 4096);
    ctx.add_data_extent(&e1, GROUP_SNAP, Some(0)).unwrap();
    ctx.add_data_extent(&e1, GROUP_SNAP, Some(0)).unwrap();
    assert_eq!(ctx.data.len(), 1);
    assert_eq!(ctx.data[&4096].length, 4096);
    assert_eq!(ctx.data[&4096].mask, GROUP_SNAP);
    assert_eq!(ctx.data[&4096].snap_set.count_ones(), 1);

    // 2. Same extent also referenced by LIVE -> becomes shared (not snapshot-only).
    ctx.add_data_extent(&e1, GROUP_LIVE, None).unwrap();
    assert_eq!(ctx.data[&4096].mask, GROUP_SNAP | GROUP_LIVE);

    // 3. Preallocated extent referenced by snapshot 0, then also snapshot 1 -> count_ones == 2.
    let e2 = mk_ext(BTRFS_FILE_EXTENT_PREALLOC, 0, 8192, 4096);
    ctx.add_data_extent(&e2, GROUP_SNAP, Some(0)).unwrap();
    assert_eq!(ctx.data[&8192].mask, GROUP_SNAP);
    assert_eq!(ctx.data[&8192].snap_set.count_ones(), 1);
    assert_eq!(ctx.physical_bytes(8192, 4096).unwrap(), 8192);
    ctx.add_data_extent(&e2, GROUP_SNAP, Some(1)).unwrap();
    assert_eq!(ctx.data[&8192].snap_set.count_ones(), 2);

    // 4. Sparse hole (disk_bytenr == 0) is ignored.
    let hole = mk_ext(BTRFS_FILE_EXTENT_REG, 0, 0, 0);
    ctx.add_data_extent(&hole, GROUP_LIVE, None).unwrap();
    assert_eq!(ctx.data.len(), 2);

    // 5. Inline extent belongs to metadata leaf, not data extents.
    let inline = mk_ext(BTRFS_FILE_EXTENT_INLINE, 0, 0, 0);
    ctx.add_data_extent(&inline[..21], GROUP_SNAP, Some(0)).unwrap();
    assert_eq!(ctx.data.len(), 2);

    // 6. Conflicting length at same logical address is rejected.
    let conflict = mk_ext(BTRFS_FILE_EXTENT_REG, 0, 8192, 8192);
    assert!(ctx.add_data_extent(&conflict, GROUP_SNAP, Some(0)).is_err());
}

#[test]
fn per_snapshot_deduplicates_reflinks_and_propagates_shared_subtrees() {
    let mut ctx = make_test_ctx();
    let mib = 1024 * 1024;
    let mk_ext = |addr: u64, len: u64| {
        let mut buf = [0u8; FILE_EXTENT_SIZE];
        buf[20] = BTRFS_FILE_EXTENT_REG;
        buf[21..29].copy_from_slice(&addr.to_le_bytes());
        buf[29..37].copy_from_slice(&len.to_le_bytes());
        buf
    };

    // Extent A (1 MiB): private to snap 0, referenced TWICE (intra-snapshot reflink across two leaves).
    let ext_a = mk_ext(4096, mib);
    ctx.add_data_extent(&ext_a, GROUP_SNAP, Some(0)).unwrap();
    ctx.add_data_extent(&ext_a, GROUP_SNAP, Some(0)).unwrap();

    // Extent B (2 MiB): shared with LIVE and snap 0 (referenced twice in snap 0).
    let ext_b = mk_ext(4096 + mib, 2 * mib);
    ctx.add_data_extent(&ext_b, GROUP_LIVE, None).unwrap();
    ctx.add_data_extent(&ext_b, GROUP_SNAP, Some(0)).unwrap();
    ctx.add_data_extent(&ext_b, GROUP_SNAP, Some(0)).unwrap();

    // Extent C (512 KiB): inside a shared metadata subtree owned by BOTH snap 0 and snap 1 (not LIVE).
    let ext_c_addr = 4096 + 3 * mib;
    let ext_c = mk_ext(ext_c_addr, mib / 2);
    ctx.add_data_extent(&ext_c, GROUP_SNAP, Some(0)).unwrap();

    // Shared internal node (level 1) -> leaf (level 0) -> Extent C.
    let mut parent_set = SnapSet::default();
    parent_set.insert(0);
    parent_set.insert(1);
    let mut leaf_set = SnapSet::default();
    leaf_set.insert(0); // Only walked during snap 0; snap 1 hit parent_node early!
    let leaf_addr = 32 * 1024 * 1024;
    let parent_addr = leaf_addr + 16384;
    ctx.blocks.insert(
        parent_addr,
        BlockEntry {
            length: 16384,
            generation: 1,
            mask: GROUP_SNAP,
            level: 1,
            snap_set: parent_set,
            snap_walked: true,
            children: vec![leaf_addr],
        },
    );
    ctx.blocks.insert(
        leaf_addr,
        BlockEntry {
            length: 16384,
            generation: 1,
            mask: GROUP_SNAP,
            level: 0,
            snap_set: leaf_set,
            snap_walked: true,
            children: vec![ext_c_addr],
        },
    );

    let rep = ctx.finalize_report(1, &[301, 302], 1).expect("finalize");
    let s0 = rep.find_snapshot(301).expect("snap 0");
    let s1 = rep.find_snapshot(302).expect("snap 1");

    // Snap 0: A (1 MiB exclusive) + B (2 MiB live-shared) + C (0.5 MiB snaps-only) = 3.5 MiB.
    // Intra-snapshot reflinks of A and B MUST NOT inflate total or create fake shared_snaps_only!
    assert_eq!(s0.total_data_bytes, mib + 2 * mib + mib / 2);
    assert_eq!(s0.exclusive_data_bytes, mib);
    assert_eq!(s0.shared_with_live_bytes, 2 * mib);
    assert_eq!(s0.shared_snaps_only_bytes, mib / 2);
    assert_eq!(s0.exclusive_metadata_bytes, 0); // Both parent & leaf are shared by snap 0 & snap 1.
    assert_eq!(s0.exclusive_physical_bytes, 2 * mib); // RAID1 factor 2 on exclusive 1 MiB.

    // Snap 1: propagated C (0.5 MiB snaps-only) from shared parent -> leaf -> C.
    assert_eq!(s1.total_data_bytes, mib / 2);
    assert_eq!(s1.shared_snaps_only_bytes, mib / 2);
    assert_eq!(s1.exclusive_data_bytes, 0);
}

#[test]
fn snapset_handles_more_than_64_snapshots() {
    let mut a = SnapSet::default();
    a.insert(3);
    a.insert(70);
    let mut b = SnapSet::default();
    b.insert(70);
    b.insert(130);
    a.union_with(&b);
    assert_eq!(a.count_ones(), 3);
    assert_eq!(a.first_set(), Some(3));
    let mut collected = Vec::new();
    a.for_each_set(|i| collected.push(i));
    assert_eq!(collected, vec![3, 70, 130]);
}

#[test]
fn rejects_unsupported_incompat_flags_in_superblock() {
    let fsid = [0x42u8; 16];
    let mut raw = [0u8; SUPER_SIZE];
    raw[32..48].copy_from_slice(&fsid);
    raw[48..56].copy_from_slice(&SUPER_OFFSET.to_le_bytes());
    raw[64..72].copy_from_slice(&BTRFS_MAGIC.to_le_bytes());
    // Set unsupported incompat flag (e.g. RAID_STRIPE_TREE = 0x4000).
    raw[188..196].copy_from_slice(&0x4000u64.to_le_bytes());
    raw[196..198].copy_from_slice(&BTRFS_CSUM_TYPE_CRC32.to_le_bytes());
    let csum = crc32c(&raw[32..]);
    raw[0..4].copy_from_slice(&csum.to_le_bytes());

    let err = parse_superblock(&raw, &fsid).unwrap_err();
    assert!(matches!(err, SpaceScanError::Fatal(_)));
    assert!(err.message().contains("incompat_flags"));
}

#[test]
fn report_wire_format_roundtrips_and_rejects_corrupt_outputs() {
    let rep = SnapshotSpaceReport {
        fsid: [0x84, 0xbe, 0xf9, 0x36, 0xa6, 0xf1, 0x40, 0xd1, 0x9c, 0x19, 0x2e, 0x8d, 0xde, 0xbc, 0x0d, 0xf2],
        generation: 1516,
        snapshot_count: 2,
        live_subvol_count: 16,
        device_count: 2,
        live_data_bytes: 18_555_834_368,
        snapshot_data_bytes: 1_234_567_890,
        shared_data_bytes: 1_002_357_458,
        snapshot_only_data_bytes: 232_210_432,
        snapshot_only_metadata_bytes: 32_800_768,
        snapshot_overhead_logical_bytes: 265_011_200,
        snapshot_overhead_physical_bytes: 530_022_400,
        total_allocated_data_bytes: 18_788_044_800,
        kernel_space_valid: true,
        kernel_data_total_bytes: 21_474_836_480,
        kernel_data_used_bytes: 18_788_044_800,
        kernel_data_physical_used_bytes: 37_576_089_600,
        kernel_metadata_used_bytes: 1_073_741_824,
        kernel_metadata_physical_bytes: 2_147_483_648,
        kernel_total_device_bytes: 1_000_000_000_000,
        attempts: 2,
        snapshots: vec![
            PerSnapshotSpace {
                tree_id: 312,
                total_data_bytes: 500_000_000,
                shared_with_live_bytes: 400_000_000,
                shared_snaps_only_bytes: 80_000_000,
                exclusive_data_bytes: 20_000_000,
                exclusive_metadata_bytes: 1_048_576,
                exclusive_physical_bytes: 42_097_152,
            },
            PerSnapshotSpace {
                tree_id: 313,
                total_data_bytes: 510_000_000,
                shared_with_live_bytes: 420_000_000,
                shared_snaps_only_bytes: 80_000_000,
                exclusive_data_bytes: 10_000_000,
                exclusive_metadata_bytes: 524_288,
                exclusive_physical_bytes: 21_048_576,
            },
        ],
    };
    let wire = rep.to_wire_lines();
    let parsed = SnapshotSpaceReport::from_wire_output(&wire).expect("parse wire");
    assert_eq!(parsed, rep);
    assert_eq!(parsed.find_snapshot(313).map(|s| s.exclusive_data_bytes), Some(10_000_000));

    // Truncated (missing 2nd SNAP line) must be rejected.
    let truncated: String = wire.lines().take(2).collect::<Vec<_>>().join("\n");
    assert!(SnapshotSpaceReport::from_wire_output(&truncated).is_none());

    // Duplicate SNAP tree_id must be rejected.
    let mut dup_snap = rep.clone();
    dup_snap.snapshots[1].tree_id = 312;
    assert!(SnapshotSpaceReport::from_wire_output(&dup_snap.to_wire_lines()).is_none());

    // Duplicate REPORT header must be rejected.
    let dup_hdr = format!("{wire}{wire}");
    assert!(SnapshotSpaceReport::from_wire_output(&dup_hdr).is_none());

    // Missing trailing newline or missing END terminator must be rejected.
    let no_nl = wire.trim_end_matches('\n');
    assert!(SnapshotSpaceReport::from_wire_output(no_nl).is_none());
    let no_end = wire.replace("END\n", "");
    assert!(SnapshotSpaceReport::from_wire_output(&no_end).is_none());

    // Trailing garbage after END must be rejected.
    let trailing = format!("{wire}SNAP\t999\t0\t0\t0\t0\t0\t0\n");
    assert!(SnapshotSpaceReport::from_wire_output(&trailing).is_none());

    // Non-ASCII 32-byte UTF-8 FSID must be rejected without panicking.
    let non_ascii_fsid = "č".repeat(16); // 16 × 2 bytes = 32 bytes, non-ASCII.
    assert_eq!(non_ascii_fsid.len(), 32);
    assert!(parse_fsid_hex(&non_ascii_fsid).is_none());
}
