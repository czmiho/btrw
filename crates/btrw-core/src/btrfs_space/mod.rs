//! Read-only, offline-format Btrfs snapshot space analyzer.
//!
//! Reads the committed Btrfs superblocks, chunk tree, root tree, and all subvolume trees
//! directly from verified read-only block devices (`O_RDONLY | O_DIRECT | O_NOATIME | O_NOFOLLOW`),
//! drops root privileges to `nobody:nogroup`, installs a fail-closed `seccomp` BPF filter,
//! and computes the exact set difference `union(RO snapshots) - union(live/other subvolumes)`
//! for both compressed data extents and filesystem tree metadata, plus physical RAID usage.
//!
//! If the filesystem commits a new transaction mid-scan, the worker detects the generation
//! change cleanly and retries inside the sandboxed process with short exponential backoff.

mod sandbox;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::ffi::CString;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

const BTRFS_IOC_FS_INFO: libc::Ioctl = 0x8400_941Fu32 as libc::Ioctl;
const BTRFS_IOC_DEV_INFO: libc::Ioctl = 0xD000_941Eu32 as libc::Ioctl;
const BTRFS_IOC_SPACE_INFO: libc::Ioctl = 0xC010_9414u32 as libc::Ioctl;

const BTRFS_FS_INFO_FLAG_CSUM_INFO: u32 = 0x1;
const BTRFS_CSUM_TYPE_CRC32: u16 = 0;
const BTRFS_MAGIC: u64 = 0x4D5F_5366_5248_425Fu64; // "_BHRfS_M"
const SUPER_OFFSET: u64 = 65_536;
const SUPER_SIZE: usize = 4096;
const HEADER_SIZE: usize = 101;
const DISK_KEY_SIZE: usize = 17;
const ITEM_SIZE: usize = 25;
const KEY_PTR_SIZE: usize = 33;
const CHUNK_FIXED_SIZE: usize = 48;
const STRIPE_SIZE: usize = 32;
const FILE_EXTENT_SIZE: usize = 53;

const BTRFS_FS_TREE_OBJECTID: u64 = 5;
const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
const BTRFS_LAST_FREE_OBJECTID: u64 = u64::MAX - 255;

const BTRFS_CHUNK_ITEM_KEY: u8 = 228;
const BTRFS_ROOT_ITEM_KEY: u8 = 132;
const BTRFS_EXTENT_DATA_KEY: u8 = 108;

const BTRFS_FILE_EXTENT_INLINE: u8 = 0;
const BTRFS_FILE_EXTENT_REG: u8 = 1;
const BTRFS_FILE_EXTENT_PREALLOC: u8 = 2;

const BTRFS_ROOT_SUBVOL_RDONLY: u64 = 1 << 0;
const BTRFS_ROOT_SUBVOL_DEAD: u64 = 1 << 48;

const BTRFS_BLOCK_GROUP_DATA: u64 = 1 << 0;
const BTRFS_BLOCK_GROUP_SYSTEM: u64 = 1 << 1;
const BTRFS_BLOCK_GROUP_METADATA: u64 = 1 << 2;
const BTRFS_BLOCK_GROUP_TYPE_MASK: u64 =
    BTRFS_BLOCK_GROUP_DATA | BTRFS_BLOCK_GROUP_SYSTEM | BTRFS_BLOCK_GROUP_METADATA;

const BTRFS_BLOCK_GROUP_RAID0: u64 = 1 << 3;
const BTRFS_BLOCK_GROUP_RAID1: u64 = 1 << 4;
const BTRFS_BLOCK_GROUP_DUP: u64 = 1 << 5;
const BTRFS_BLOCK_GROUP_RAID10: u64 = 1 << 6;
const BTRFS_BLOCK_GROUP_RAID1C3: u64 = 1 << 9;
const BTRFS_BLOCK_GROUP_RAID1C4: u64 = 1 << 10;
const BTRFS_BLOCK_GROUP_PROFILE_MASK: u64 = (1 << 3)
    | (1 << 4)
    | (1 << 5)
    | (1 << 6)
    | (1 << 7)
    | (1 << 8)
    | (1 << 9)
    | (1 << 10);

const MAX_DEVICES: usize = 32;
const MAX_TREE_LEVEL: u8 = 7;

/// Supported Btrfs `incompat_flags` that do not alter chunk/root/FS-tree address translation:
/// MIXED_BACKREF (0x1), DEFAULT_SUBVOL (0x2), COMPRESS_LZO (0x8), COMPRESS_ZSTD (0x10),
/// BIG_METADATA (0x20), EXTENDED_IREF (0x40), SKINNY_METADATA (0x100), NO_HOLES (0x200),
/// METADATA_UUID (0x400), RAID1C34 (0x800).
/// Explicitly excludes MIXED_GROUPS (0x4), RAID56 (0x80), ZONED (0x1000),
/// EXTENT_TREE_V2 (0x2000), RAID_STRIPE_TREE (0x4000), REMAP_TREE, and future flags.
const SUPPORTED_INCOMPAT_FLAGS: u64 =
    0x1 | 0x2 | 0x8 | 0x10 | 0x20 | 0x40 | 0x100 | 0x200 | 0x400 | 0x800;

const GROUP_CHUNKS: u8 = 1;
const GROUP_ROOTS: u8 = 2;
const GROUP_LIVE: u8 = 4;
const GROUP_SNAP: u8 = 8;

const MAX_COMMIT_RETRIES: u32 = 4;

fn format_fsid_hex(fsid: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in fsid {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn parse_fsid_hex(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerSnapshotSpace {
    pub tree_id: u64,
    /// Total compressed data bytes referenced by this snapshot.
    pub total_data_bytes: u64,
    /// Compressed data bytes of this snapshot also referenced by live/other subvolumes.
    pub shared_with_live_bytes: u64,
    /// Compressed data bytes of this snapshot shared only with other RO snapshots (not live).
    pub shared_snaps_only_bytes: u64,
    /// Compressed data bytes referenced ONLY by this snapshot (reclaimable if deleted).
    pub exclusive_data_bytes: u64,
    /// Filesystem-tree metadata bytes referenced ONLY by this snapshot (1 logical copy).
    pub exclusive_metadata_bytes: u64,
    /// Total exclusive bytes (data + metadata) including RAID/DUP physical copies.
    pub exclusive_physical_bytes: u64,
}

impl PerSnapshotSpace {
    pub fn to_wire_line(&self) -> String {
        format!(
            "SNAP\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            self.tree_id,
            self.total_data_bytes,
            self.shared_with_live_bytes,
            self.shared_snaps_only_bytes,
            self.exclusive_data_bytes,
            self.exclusive_metadata_bytes,
            self.exclusive_physical_bytes
        )
    }

    pub fn from_wire_line(line: &str) -> Option<Self> {
        let parts: Vec<&str> = line.trim_end().split('\t').collect();
        if parts.len() != 8 || parts[0] != "SNAP" {
            return None;
        }
        Some(Self {
            tree_id: parts[1].parse().ok()?,
            total_data_bytes: parts[2].parse().ok()?,
            shared_with_live_bytes: parts[3].parse().ok()?,
            shared_snaps_only_bytes: parts[4].parse().ok()?,
            exclusive_data_bytes: parts[5].parse().ok()?,
            exclusive_metadata_bytes: parts[6].parse().ok()?,
            exclusive_physical_bytes: parts[7].parse().ok()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSpaceReport {
    pub fsid: [u8; 16],
    pub generation: u64,
    pub snapshot_count: u32,
    pub live_subvol_count: u32,
    pub device_count: u32,
    /// Union of live/other subvolumes' compressed data extents.
    pub live_data_bytes: u64,
    /// Union of RO snapshots' compressed data extents.
    pub snapshot_data_bytes: u64,
    /// Compressed data shared by both RO snapshots and live/other subvolumes.
    pub shared_data_bytes: u64,
    /// Compressed data referenced ONLY by RO snapshots.
    pub snapshot_only_data_bytes: u64,
    /// Filesystem-tree metadata blocks referenced ONLY by RO snapshots (1 logical copy).
    pub snapshot_only_metadata_bytes: u64,
    /// Total snapshot-only overhead (1 logical copy): `snapshot_only_data + snapshot_only_metadata`.
    pub snapshot_overhead_logical_bytes: u64,
    /// Total snapshot-only overhead including RAID/DUP physical copies.
    pub snapshot_overhead_physical_bytes: u64,
    /// Union of all enumerated allocated data extents.
    pub total_allocated_data_bytes: u64,
    /// True when `BTRFS_IOC_SPACE_INFO` succeeded without truncation.
    pub kernel_space_valid: bool,
    /// Kernel `BTRFS_IOC_SPACE_INFO` allocated (chunk) data bytes at discovery time.
    pub kernel_data_total_bytes: u64,
    /// Kernel `BTRFS_IOC_SPACE_INFO` used data bytes at discovery time (1 logical copy).
    pub kernel_data_used_bytes: u64,
    /// Kernel `BTRFS_IOC_SPACE_INFO` used data bytes including RAID physical copies.
    pub kernel_data_physical_used_bytes: u64,
    /// Kernel `BTRFS_IOC_SPACE_INFO` used metadata + system bytes (1 logical copy).
    pub kernel_metadata_used_bytes: u64,
    /// Kernel `BTRFS_IOC_SPACE_INFO` used metadata + system bytes including RAID physical copies.
    pub kernel_metadata_physical_bytes: u64,
    /// Sum of device sizes recorded by Btrfs (`BTRFS_IOC_DEV_INFO`).
    pub kernel_total_device_bytes: u64,
    /// Number of attempts needed (1 = succeeded on first try, >1 = retried after commit).
    pub attempts: u32,
    /// Per-snapshot space breakdown keyed by Btrfs `tree_id`.
    pub snapshots: Vec<PerSnapshotSpace>,
}

impl SnapshotSpaceReport {
    pub fn to_wire_lines(&self) -> String {
        let mut out = format!(
            "REPORT\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            format_fsid_hex(&self.fsid),
            self.generation,
            self.snapshot_count,
            self.live_subvol_count,
            self.device_count,
            self.live_data_bytes,
            self.snapshot_data_bytes,
            self.shared_data_bytes,
            self.snapshot_only_data_bytes,
            self.snapshot_only_metadata_bytes,
            self.snapshot_overhead_logical_bytes,
            self.snapshot_overhead_physical_bytes,
            self.total_allocated_data_bytes,
            u8::from(self.kernel_space_valid),
            self.kernel_data_total_bytes,
            self.kernel_data_used_bytes,
            self.kernel_data_physical_used_bytes,
            self.kernel_metadata_used_bytes,
            self.kernel_metadata_physical_bytes,
            self.kernel_total_device_bytes,
            self.attempts
        );
        for snap in &self.snapshots {
            out.push_str(&snap.to_wire_line());
            out.push('\n');
        }
        out.push_str("END\n");
        out
    }

    pub fn from_wire_output(text: &str) -> Option<Self> {
        if !text.ends_with('\n') {
            return None; // Incomplete final line / truncated stream.
        }
        let mut report: Option<Self> = None;
        let mut snaps = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();
        let mut saw_end = false;
        for line in text.lines() {
            let trimmed = line.trim_end();
            if saw_end {
                if !trimmed.is_empty() {
                    return None; // Unexpected trailing data after END.
                }
                continue;
            }
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "END" {
                saw_end = true;
                continue;
            }
            if trimmed.starts_with("REPORT\t") {
                if report.is_some() {
                    return None; // Duplicate REPORT header.
                }
                let parts: Vec<&str> = trimmed.split('\t').collect();
                if parts.len() != 22 {
                    return None;
                }
                let kvalid = match parts[14] {
                    "1" => true,
                    "0" => false,
                    _ => return None,
                };
                report = Some(Self {
                    fsid: parse_fsid_hex(parts[1])?,
                    generation: parts[2].parse().ok()?,
                    snapshot_count: parts[3].parse().ok()?,
                    live_subvol_count: parts[4].parse().ok()?,
                    device_count: parts[5].parse().ok()?,
                    live_data_bytes: parts[6].parse().ok()?,
                    snapshot_data_bytes: parts[7].parse().ok()?,
                    shared_data_bytes: parts[8].parse().ok()?,
                    snapshot_only_data_bytes: parts[9].parse().ok()?,
                    snapshot_only_metadata_bytes: parts[10].parse().ok()?,
                    snapshot_overhead_logical_bytes: parts[11].parse().ok()?,
                    snapshot_overhead_physical_bytes: parts[12].parse().ok()?,
                    total_allocated_data_bytes: parts[13].parse().ok()?,
                    kernel_space_valid: kvalid,
                    kernel_data_total_bytes: parts[15].parse().ok()?,
                    kernel_data_used_bytes: parts[16].parse().ok()?,
                    kernel_data_physical_used_bytes: parts[17].parse().ok()?,
                    kernel_metadata_used_bytes: parts[18].parse().ok()?,
                    kernel_metadata_physical_bytes: parts[19].parse().ok()?,
                    kernel_total_device_bytes: parts[20].parse().ok()?,
                    attempts: parts[21].parse().ok()?,
                    snapshots: Vec::new(),
                });
            } else if trimmed.starts_with("SNAP\t") {
                let s = PerSnapshotSpace::from_wire_line(trimmed)?;
                if !seen_ids.insert(s.tree_id) {
                    return None; // Duplicate SNAP tree_id.
                }
                snaps.push(s);
            } else {
                return None; // Unrecognized/corrupt output line.
            }
        }
        if !saw_end {
            return None; // Missing END terminator.
        }
        let mut rep = report?;
        if snaps.len() != rep.snapshot_count as usize {
            return None; // Truncated or mismatched SNAP count.
        }
        rep.snapshots = snaps;
        Some(rep)
    }

    pub fn find_snapshot(&self, tree_id: u64) -> Option<&PerSnapshotSpace> {
        self.snapshots.iter().find(|s| s.tree_id == tree_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpaceScanError {
    /// Transient: filesystem committed a new transaction while scanning; safe to retry.
    TransactionChanged(String),
    /// Non-transient: missing sudo, non-Btrfs, unsupported RAID/checksum, I/O error, etc.
    Fatal(String),
}

impl SpaceScanError {
    pub fn message(&self) -> &str {
        match self {
            Self::TransactionChanged(m) | Self::Fatal(m) => m,
        }
    }
}

#[derive(Debug)]
struct Device {
    id: u64,
    size: u64,
    fd: OwnedFd,
    uuid: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stripe {
    devid: u64,
    offset: u64,
    dev_uuid: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Chunk {
    start: u64,
    length: u64,
    flags: u64,
    stripes: Vec<Stripe>,
}

#[derive(Debug, Clone, Copy)]
struct RootDesc {
    id: u64,
    block: u64,
    generation: u64,
    level: u8,
    group: u8,
}

/// Compact bitset of RO snapshot indices (`0..nsnap`) referencing a metadata block or data extent.
/// Zero heap allocation for `<= 64` RO snapshots, exact for any number of snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SnapSet {
    Inline(u64),
    Heap(Vec<u64>),
}

impl Default for SnapSet {
    fn default() -> Self {
        Self::Inline(0)
    }
}

impl SnapSet {
    fn insert(&mut self, idx: usize) {
        let word = idx / 64;
        let bit = 1u64 << (idx % 64);
        match self {
            Self::Inline(v) if word == 0 => *v |= bit,
            Self::Inline(v) => {
                let mut vec = vec![0u64; word + 1];
                vec[0] = *v;
                vec[word] |= bit;
                *self = Self::Heap(vec);
            }
            Self::Heap(vec) => {
                if word >= vec.len() {
                    vec.resize(word + 1, 0);
                }
                vec[word] |= bit;
            }
        }
    }

    fn union_with(&mut self, other: &Self) {
        match (self, other) {
            (Self::Inline(a), Self::Inline(b)) => *a |= *b,
            (Self::Heap(a), Self::Inline(b)) => {
                if *b != 0 {
                    if a.is_empty() {
                        a.push(*b);
                    } else {
                        a[0] |= *b;
                    }
                }
            }
            (this @ Self::Inline(_), Self::Heap(b)) => {
                let a0 = match *this {
                    Self::Inline(v) => v,
                    _ => unreachable!(),
                };
                let mut vec = b.clone();
                if vec.is_empty() {
                    if a0 != 0 {
                        vec.push(a0);
                    }
                } else {
                    vec[0] |= a0;
                }
                *this = Self::Heap(vec);
            }
            (Self::Heap(a), Self::Heap(b)) => {
                if b.len() > a.len() {
                    a.resize(b.len(), 0);
                }
                for (dst, &src) in a.iter_mut().zip(b.iter()) {
                    *dst |= src;
                }
            }
        }
    }

    fn count_ones(&self) -> u32 {
        match self {
            Self::Inline(v) => v.count_ones(),
            Self::Heap(vec) => vec.iter().map(|w| w.count_ones()).sum(),
        }
    }

    fn first_set(&self) -> Option<usize> {
        match self {
            Self::Inline(v) => {
                if *v == 0 {
                    None
                } else {
                    Some(v.trailing_zeros() as usize)
                }
            }
            Self::Heap(vec) => {
                for (wi, &w) in vec.iter().enumerate() {
                    if w != 0 {
                        return Some(wi * 64 + w.trailing_zeros() as usize);
                    }
                }
                None
            }
        }
    }

    fn for_each_set<F: FnMut(usize)>(&self, mut f: F) {
        match self {
            &Self::Inline(mut v) => {
                while v != 0 {
                    let tz = v.trailing_zeros() as usize;
                    f(tz);
                    v &= v - 1;
                }
            }
            Self::Heap(vec) => {
                for (wi, &word) in vec.iter().enumerate() {
                    let mut v = word;
                    let base = wi * 64;
                    while v != 0 {
                        let tz = v.trailing_zeros() as usize;
                        f(base + tz);
                        v &= v - 1;
                    }
                }
            }
        }
    }
}

/// Lean per-extent record for allocated data extents (avoids metadata-only fields).
#[derive(Debug, Clone, Default)]
struct DataExtentEntry {
    length: u64,
    mask: u8,
    /// Exact set of RO snapshot indices (`0..nsnap`) referencing this data extent.
    snap_set: SnapSet,
}

/// Metadata tree block record used for deduplication and top-down DAG propagation.
#[derive(Debug, Clone, Default)]
struct BlockEntry {
    length: u64,
    generation: u64,
    mask: u8,
    level: u8,
    /// Exact set of RO snapshot indices (`0..nsnap`) referencing this metadata block.
    snap_set: SnapSet,
    /// True once this metadata block has been parsed during Pass 2 (RO snapshots).
    snap_walked: bool,
    /// Child block addresses (internal node) or data extent addresses (leaf) for DAG propagation.
    children: Vec<u64>,
}

#[derive(Debug, Clone)]
struct SuperMeta {
    fsid: [u8; 16],
    metadata_uuid: [u8; 16],
    generation: u64,
    root: u64,
    chunk_root: u64,
    chunk_root_generation: u64,
    root_level: u8,
    chunk_root_level: u8,
    nodesize: u32,
    sectorsize: u32,
    num_devices: u64,
    sys_chunk_array: Vec<u8>,
}

struct ScanContext {
    devices: Vec<Device>,
    super_meta: SuperMeta,
    kernel_space_valid: bool,
    kernel_data_total: u64,
    kernel_data_used: u64,
    kernel_data_physical_used: u64,
    kernel_metadata_used: u64,
    kernel_metadata_physical: u64,
    kernel_total_device_bytes: u64,
    chunks: Vec<Chunk>,
    roots: Vec<RootDesc>,
    blocks: HashMap<u64, BlockEntry>,
    data: HashMap<u64, DataExtentEntry>,
}

// --- Little-endian readers & overflow-safe arithmetic ---

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, SpaceScanError> {
    let slice = buf
        .get(off..off + 2)
        .ok_or_else(|| SpaceScanError::Fatal("truncated u16 field".into()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, SpaceScanError> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| SpaceScanError::Fatal("truncated u32 field".into()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, SpaceScanError> {
    let slice = buf
        .get(off..off + 8)
        .ok_or_else(|| SpaceScanError::Fatal("truncated u64 field".into()))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_uuid(buf: &[u8], off: usize) -> Result<[u8; 16], SpaceScanError> {
    let slice = buf
        .get(off..off + 16)
        .ok_or_else(|| SpaceScanError::Fatal("truncated uuid field".into()))?;
    let mut out = [0u8; 16];
    out.copy_from_slice(slice);
    Ok(out)
}

fn checked_add(a: u64, b: u64) -> Result<u64, SpaceScanError> {
    a.checked_add(b)
        .ok_or_else(|| SpaceScanError::Fatal("integer overflow".into()))
}

fn checked_mul(a: u64, b: u64) -> Result<u64, SpaceScanError> {
    a.checked_mul(b)
        .ok_or_else(|| SpaceScanError::Fatal("integer overflow".into()))
}

// --- CRC32C (Castagnoli) with optional x86_64 SSE4.2 hardware acceleration ---

const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = (c >> 1) ^ (0x82F6_3B78 & 0u32.wrapping_sub(c & 1));
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

pub(crate) fn crc32c_sw(data: &[u8]) -> u32 {
    let mut c = u32::MAX;
    for &b in data {
        c = (c >> 8) ^ CRC32C_TABLE[((c as u8) ^ b) as usize];
    }
    !c
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_hw(data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let mut c = u32::MAX as u64;
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let v = u64::from_ne_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        c = _mm_crc32_u64(c, v);
    }
    for &b in chunks.remainder() {
        c = _mm_crc32_u8(c as u32, b) as u64;
    }
    !(c as u32)
}

pub(crate) fn crc32c(data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sse4.2") {
            return unsafe { crc32c_hw(data) };
        }
    }
    crc32c_sw(data)
}

fn verify_block_crc32c(block: &[u8]) -> Result<bool, SpaceScanError> {
    if block.len() < 32 {
        return Err(SpaceScanError::Fatal("short checksummed block".into()));
    }
    let expected = read_u32_le(block, 0)?;
    Ok(crc32c(&block[32..]) == expected)
}

// --- Aligned O_DIRECT read ---

fn read_exact_direct(fd: RawFd, buf: &mut [u8], offset: u64) -> Result<(), SpaceScanError> {
    let size = buf.len();
    if offset > i64::MAX as u64 || (size as u64) > (i64::MAX as u64) - offset {
        return Err(SpaceScanError::Fatal("pread range overflow".into()));
    }
    if size == 0 || !size.is_multiple_of(4096) || !offset.is_multiple_of(4096) {
        return Err(SpaceScanError::Fatal("unaligned direct read".into()));
    }
    let mut aligned: *mut libc::c_void = std::ptr::null_mut();
    let rc = unsafe { libc::posix_memalign(&mut aligned, 4096, size) };
    if rc != 0 || aligned.is_null() {
        return Err(SpaceScanError::Fatal(format!(
            "aligned read buffer: {}",
            io::Error::from_raw_os_error(rc)
        )));
    }
    struct FreeGuard(*mut libc::c_void);
    impl Drop for FreeGuard {
        fn drop(&mut self) {
            unsafe { libc::free(self.0) };
        }
    }
    let _guard = FreeGuard(aligned);

    let mut done = 0usize;
    while done < size {
        let n = unsafe {
            libc::pread64(
                fd,
                (aligned as *mut u8).add(done) as *mut libc::c_void,
                size - done,
                (offset + done as u64) as libc::off64_t,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(SpaceScanError::Fatal(format!("pread (read-only): {err}")));
        }
        if n == 0 {
            return Err(SpaceScanError::Fatal(
                "short read from block device".into(),
            ));
        }
        done += n as usize;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(aligned as *const u8, buf.as_mut_ptr(), size);
    }
    Ok(())
}

// --- Btrfs RAID copy factor & on-disk parsing ---

pub(crate) fn raid_copies(flags: u64) -> Result<u64, SpaceScanError> {
    let p = flags & BTRFS_BLOCK_GROUP_PROFILE_MASK;
    if p == 0 || p == BTRFS_BLOCK_GROUP_RAID0 {
        Ok(1)
    } else if p == BTRFS_BLOCK_GROUP_RAID1
        || p == BTRFS_BLOCK_GROUP_DUP
        || p == BTRFS_BLOCK_GROUP_RAID10
    {
        Ok(2)
    } else if p == BTRFS_BLOCK_GROUP_RAID1C3 {
        Ok(3)
    } else if p == BTRFS_BLOCK_GROUP_RAID1C4 {
        Ok(4)
    } else {
        Err(SpaceScanError::Fatal(
            "unsupported RAID/parity profile; refusing inaccurate physical-space calculation"
                .into(),
        ))
    }
}

fn parse_superblock(buf: &[u8], expected_fsid: &[u8; 16]) -> Result<(SuperMeta, u64, [u8; 16]), SpaceScanError> {
    if buf.len() != SUPER_SIZE {
        return Err(SpaceScanError::Fatal("invalid superblock size".into()));
    }
    if !verify_block_crc32c(buf)? {
        return Err(SpaceScanError::TransactionChanged(
            "superblock checksum mismatch (possible concurrent commit)".into(),
        ));
    }
    let fsid = read_uuid(buf, 32)?;
    let bytenr = read_u64_le(buf, 48)?;
    let magic = read_u64_le(buf, 64)?;
    if &fsid != expected_fsid || bytenr != SUPER_OFFSET || magic != BTRFS_MAGIC {
        return Err(SpaceScanError::Fatal(
            "invalid primary superblock FSID/bytenr/magic".into(),
        ));
    }
    let incompat_flags = read_u64_le(buf, 188)?;
    let unsupported_incompat = incompat_flags & !SUPPORTED_INCOMPAT_FLAGS;
    if unsupported_incompat != 0 {
        return Err(SpaceScanError::Fatal(format!(
            "unsupported Btrfs incompat_flags: 0x{unsupported_incompat:x}"
        )));
    }
    let csum_type = read_u16_le(buf, 196)?;
    if csum_type != BTRFS_CSUM_TYPE_CRC32 {
        return Err(SpaceScanError::Fatal(
            "only CRC32C Btrfs filesystems are supported".into(),
        ));
    }
    let generation = read_u64_le(buf, 72)?;
    let root = read_u64_le(buf, 80)?;
    let chunk_root = read_u64_le(buf, 88)?;
    let num_devices = read_u64_le(buf, 136)?;
    let sectorsize = read_u32_le(buf, 144)?;
    let nodesize = read_u32_le(buf, 148)?;
    let sys_chunk_sz = read_u32_le(buf, 160)? as usize;
    let chunk_root_generation = read_u64_le(buf, 164)?;
    let root_level = buf[198];
    let chunk_root_level = buf[199];
    let dev_item_devid = read_u64_le(buf, 201)?;
    let dev_item_uuid = read_uuid(buf, 201 + 66)?;
    let raw_meta_uuid = read_uuid(buf, 571)?;
    let metadata_uuid = if raw_meta_uuid.iter().any(|&b| b != 0) {
        raw_meta_uuid
    } else {
        fsid
    };
    if sys_chunk_sz > 2048 || 811 + sys_chunk_sz > SUPER_SIZE {
        return Err(SpaceScanError::Fatal(
            "invalid system chunk array size".into(),
        ));
    }
    let sys_chunk_array = buf[811..811 + sys_chunk_sz].to_vec();
    Ok((
        SuperMeta {
            fsid,
            metadata_uuid,
            generation,
            root,
            chunk_root,
            chunk_root_generation,
            root_level,
            chunk_root_level,
            nodesize,
            sectorsize,
            num_devices,
            sys_chunk_array,
        },
        dev_item_devid,
        dev_item_uuid,
    ))
}

impl ScanContext {
    fn device_by_id(&self, id: u64) -> Result<&Device, SpaceScanError> {
        self.devices
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| SpaceScanError::Fatal("chunk refers to missing device".into()))
    }

    fn chunk_at(&self, address: u64, length: u64) -> Result<&Chunk, SpaceScanError> {
        for q in &self.chunks {
            if address >= q.start && address - q.start < q.length {
                if length > q.length - (address - q.start) {
                    return Err(SpaceScanError::Fatal("extent crosses chunk boundary".into()));
                }
                return Ok(q);
            }
        }
        Err(SpaceScanError::Fatal(
            "no chunk mapping for logical address".into(),
        ))
    }

    fn add_chunk(&mut self, start: u64, data: &[u8]) -> Result<(), SpaceScanError> {
        if data.len() < CHUNK_FIXED_SIZE {
            return Err(SpaceScanError::Fatal("short chunk item".into()));
        }
        let n = read_u16_le(data, 44)? as usize;
        if n == 0 || n > MAX_DEVICES || data.len() < CHUNK_FIXED_SIZE + n * STRIPE_SIZE {
            return Err(SpaceScanError::Fatal("invalid stripe count".into()));
        }
        let length = read_u64_le(data, 0)?;
        let flags = read_u64_le(data, 24)?;
        if length == 0 || start > u64::MAX - length {
            return Err(SpaceScanError::Fatal("invalid chunk range".into()));
        }
        let profile = flags & BTRFS_BLOCK_GROUP_PROFILE_MASK;
        if profile != 0
            && profile != BTRFS_BLOCK_GROUP_DUP
            && profile != BTRFS_BLOCK_GROUP_RAID1
            && profile != BTRFS_BLOCK_GROUP_RAID1C3
            && profile != BTRFS_BLOCK_GROUP_RAID1C4
        {
            return Err(SpaceScanError::Fatal(
                "raw metadata reader supports SINGLE/DUP/RAID1/RAID1C3/RAID1C4 only".into(),
            ));
        }
        if (n as u64) != raid_copies(flags)? {
            return Err(SpaceScanError::Fatal(
                "unexpected non-striped chunk layout".into(),
            ));
        }
        let mut stripes = Vec::with_capacity(n);
        for i in 0..n {
            let off = CHUNK_FIXED_SIZE + i * STRIPE_SIZE;
            let devid = read_u64_le(data, off)?;
            let offset = read_u64_le(data, off + 8)?;
            let dev_uuid = read_uuid(data, off + 16)?;
            let d = self.device_by_id(devid)?;
            if d.uuid != dev_uuid {
                return Err(SpaceScanError::Fatal("stripe device UUID mismatch".into()));
            }
            if offset > d.size || length > d.size - offset {
                return Err(SpaceScanError::Fatal("chunk outside device".into()));
            }
            stripes.push(Stripe {
                devid,
                offset,
                dev_uuid,
            });
        }
        for q in &self.chunks {
            if q.start == start {
                if q.length == length && q.flags == flags && q.stripes == stripes {
                    return Ok(());
                }
                return Err(SpaceScanError::Fatal("conflicting chunk mapping".into()));
            }
            let end = checked_add(start, length)?;
            let q_end = checked_add(q.start, q.length)?;
            if !(start >= q_end || q.start >= end) {
                return Err(SpaceScanError::Fatal("overlapping chunks".into()));
            }
        }
        self.chunks.push(Chunk {
            start,
            length,
            flags,
            stripes,
        });
        Ok(())
    }

    fn read_tree_block(
        &self,
        address: u64,
        generation: u64,
        level: u8,
    ) -> Result<Vec<u8>, SpaceScanError> {
        let sectorsize = self.super_meta.sectorsize as u64;
        let nodesize = self.super_meta.nodesize as usize;
        if level > MAX_TREE_LEVEL || !address.is_multiple_of(sectorsize) {
            return Err(SpaceScanError::Fatal(
                "invalid tree block address/level".into(),
            ));
        }
        let q = self.chunk_at(address, nodesize as u64)?;
        if (q.flags & (BTRFS_BLOCK_GROUP_METADATA | BTRFS_BLOCK_GROUP_SYSTEM)) == 0 {
            return Err(SpaceScanError::Fatal(
                "tree pointer outside metadata chunk".into(),
            ));
        }
        let mut buf = vec![0u8; nodesize];
        let mut any_readable = false;
        let mut last_io_err: Option<SpaceScanError> = None;
        for s in &q.stripes {
            let d = self.device_by_id(s.devid)?;
            let phys = checked_add(s.offset, address - q.start)?;
            if let Err(e) = read_exact_direct(d.fd.as_raw_fd(), &mut buf, phys) {
                last_io_err = Some(e);
                continue;
            }
            any_readable = true;
            if verify_block_crc32c(&buf)?
                && read_u64_le(&buf, 48)? == address
                && read_u64_le(&buf, 80)? == generation
                && buf[100] == level
                && read_uuid(&buf, 32)? == self.super_meta.metadata_uuid
            {
                return Ok(buf);
            }
        }
        if !any_readable
            && let Some(err) = last_io_err
        {
            return Err(err);
        }
        Err(SpaceScanError::TransactionChanged(
            "metadata block changed during scan (checksum/generation mismatch)".into(),
        ))
    }

    fn add_root(&mut self, id: u64, data: &[u8]) -> Result<(), SpaceScanError> {
        if id != BTRFS_FS_TREE_OBJECTID
            && !(BTRFS_FIRST_FREE_OBJECTID..=BTRFS_LAST_FREE_OBJECTID).contains(&id)
        {
            return Ok(());
        }
        if data.len() < 263 + 16 {
            return Err(SpaceScanError::Fatal(
                "legacy/short root item cannot be classified safely".into(),
            ));
        }
        let refs = read_u32_le(data, 216)?;
        if refs == 0 {
            return Err(SpaceScanError::TransactionChanged(
                "subvolume deletion pending; retrying".into(),
            ));
        }
        let flags = read_u64_le(data, 208)?;
        if (flags & BTRFS_ROOT_SUBVOL_DEAD) != 0 {
            return Err(SpaceScanError::TransactionChanged(
                "dead subvolume pending cleanup; retrying".into(),
            ));
        }
        if self.roots.iter().any(|r| r.id == id) {
            return Err(SpaceScanError::Fatal(
                "multiple root generations; refusing ambiguous enumeration".into(),
            ));
        }
        let parent_uuid = read_uuid(data, 263)?;
        let is_snap = (flags & BTRFS_ROOT_SUBVOL_RDONLY) != 0
            && parent_uuid.iter().any(|&b| b != 0);
        self.roots.push(RootDesc {
            id,
            block: read_u64_le(data, 176)?,
            generation: read_u64_le(data, 160)?,
            level: data[238],
            group: if is_snap { GROUP_SNAP } else { GROUP_LIVE },
        });
        Ok(())
    }

    pub(crate) fn add_data_extent(
        &mut self,
        data: &[u8],
        group: u8,
        snap_idx: Option<usize>,
    ) -> Result<Option<u64>, SpaceScanError> {
        if data.len() < 21 {
            return Err(SpaceScanError::Fatal("short file extent item".into()));
        }
        let ext_type = data[20];
        if ext_type == BTRFS_FILE_EXTENT_INLINE {
            return Ok(None); // Accounted in its metadata leaf.
        }
        if (ext_type != BTRFS_FILE_EXTENT_REG && ext_type != BTRFS_FILE_EXTENT_PREALLOC)
            || data.len() < FILE_EXTENT_SIZE
        {
            return Err(SpaceScanError::Fatal(
                "invalid file extent type/size".into(),
            ));
        }
        let address = read_u64_le(data, 21)?;
        let length = read_u64_le(data, 29)?;
        if address == 0 {
            return Ok(None); // Sparse hole.
        }
        let sectorsize = self.super_meta.sectorsize as u64;
        if length == 0 || !length.is_multiple_of(sectorsize) || !address.is_multiple_of(sectorsize)
        {
            return Err(SpaceScanError::Fatal("invalid data extent range".into()));
        }
        let q = self.chunk_at(address, length)?;
        if (q.flags & BTRFS_BLOCK_GROUP_DATA) == 0 {
            return Err(SpaceScanError::Fatal(
                "file data outside data chunk".into(),
            ));
        }
        let entry = self.data.entry(address).or_default();
        if entry.mask != 0 && entry.length != length {
            return Err(SpaceScanError::Fatal(
                "extent length changed/conflicts".into(),
            ));
        }
        entry.length = length;
        entry.mask |= group;
        if let Some(s) = snap_idx {
            entry.snap_set.insert(s);
        }
        Ok(Some(address))
    }

    fn walk(
        &mut self,
        address: u64,
        generation: u64,
        level: u8,
        group: u8,
        snap_idx: Option<usize>,
    ) -> Result<(), SpaceScanError> {
        let nodesize = self.super_meta.nodesize as usize;
        {
            let entry = self.blocks.entry(address).or_default();
            if entry.mask != 0 && (entry.generation != generation || entry.level != level) {
                return Err(SpaceScanError::TransactionChanged(
                    "metadata address reused during scan".into(),
                ));
            }
            if let Some(s) = snap_idx {
                entry.snap_set.insert(s);
                if entry.snap_walked {
                    // Already parsed in Pass 2; exact membership will propagate top-down after walk.
                    return Ok(());
                }
                entry.generation = generation;
                entry.level = level;
                entry.length = nodesize as u64;
                entry.mask |= GROUP_SNAP;
                entry.snap_walked = true;
            } else {
                if (entry.mask & group) != 0 {
                    return Ok(());
                }
                entry.generation = generation;
                entry.level = level;
                entry.length = nodesize as u64;
                entry.mask |= group;
            }
        }

        let buf = self.read_tree_block(address, generation, level)?;
        let count = read_u32_le(&buf, 96)? as usize;
        let entry_size = if level > 0 { KEY_PTR_SIZE } else { ITEM_SIZE };
        if count > (nodesize - HEADER_SIZE) / entry_size {
            return Err(SpaceScanError::Fatal(
                "tree item count exceeds block size".into(),
            ));
        }
        let mut recorded_children: Vec<u64> = if snap_idx.is_some() {
            Vec::with_capacity(count)
        } else {
            Vec::new()
        };
        for i in 0..count {
            let off = HEADER_SIZE + i * entry_size;
            if level > 0 {
                let child_block = read_u64_le(&buf, off + 17)?;
                let child_gen = read_u64_le(&buf, off + 25)?;
                if snap_idx.is_some() {
                    recorded_children.push(child_block);
                }
                self.walk(child_block, child_gen, level - 1, group, snap_idx)?;
            } else {
                let key_objectid = read_u64_le(&buf, off)?;
                let key_type = buf[off + 8];
                let key_offset = read_u64_le(&buf, off + 9)?;
                let item_offset = read_u32_le(&buf, off + 17)? as usize;
                let item_size = read_u32_le(&buf, off + 21)? as usize;
                if item_offset < count * ITEM_SIZE
                    || item_offset > nodesize - HEADER_SIZE
                    || item_size > nodesize - HEADER_SIZE - item_offset
                {
                    return Err(SpaceScanError::Fatal("leaf item outside block".into()));
                }
                let payload = &buf[HEADER_SIZE + item_offset..HEADER_SIZE + item_offset + item_size];
                if group == GROUP_CHUNKS && key_type == BTRFS_CHUNK_ITEM_KEY {
                    self.add_chunk(key_offset, payload)?;
                } else if group == GROUP_ROOTS && key_type == BTRFS_ROOT_ITEM_KEY {
                    self.add_root(key_objectid, payload)?;
                } else if (group == GROUP_LIVE || group == GROUP_SNAP)
                    && key_type == BTRFS_EXTENT_DATA_KEY
                {
                    if let Some(ext_addr) = self.add_data_extent(payload, group, snap_idx)?
                        && snap_idx.is_some()
                    {
                        recorded_children.push(ext_addr);
                    }
                }
            }
        }
        if snap_idx.is_some() {
            recorded_children.sort_unstable();
            recorded_children.dedup();
            if let Some(entry) = self.blocks.get_mut(&address) {
                entry.children = recorded_children;
            }
        }
        Ok(())
    }

    fn verify_generation(&self) -> Result<(), SpaceScanError> {
        let mut raw = [0u8; SUPER_SIZE];
        for dev in &self.devices {
            read_exact_direct(dev.fd.as_raw_fd(), &mut raw, SUPER_OFFSET)?;
            let (meta, _, _) = parse_superblock(&raw, &self.super_meta.fsid)?;
            if meta.generation != self.super_meta.generation
                || meta.root != self.super_meta.root
                || meta.chunk_root != self.super_meta.chunk_root
            {
                return Err(SpaceScanError::TransactionChanged(
                    "filesystem committed a new transaction while scanning".into(),
                ));
            }
        }
        Ok(())
    }

    fn reload_superblocks_for_retry(&mut self) -> Result<(), SpaceScanError> {
        let expected_fsid = self.super_meta.fsid;
        let mut raw = [0u8; SUPER_SIZE];
        let mut new_meta: Option<SuperMeta> = None;
        for dev in &self.devices {
            read_exact_direct(dev.fd.as_raw_fd(), &mut raw, SUPER_OFFSET)?;
            let (meta, devid, uuid) = parse_superblock(&raw, &expected_fsid)?;
            if devid != dev.id || uuid != dev.uuid {
                return Err(SpaceScanError::Fatal("device identity mismatch".into()));
            }
            if let Some(ref first) = new_meta {
                if meta.generation != first.generation
                    || meta.root != first.root
                    || meta.chunk_root != first.chunk_root
                {
                    return Err(SpaceScanError::TransactionChanged(
                        "device superblocks disagree during commit".into(),
                    ));
                }
            } else {
                new_meta = Some(meta);
            }
        }
        if let Some(meta) = new_meta {
            self.super_meta = meta;
        }
        self.chunks.clear();
        self.roots.clear();
        self.blocks.clear();
        self.data.clear();
        Ok(())
    }

    fn physical_bytes(&self, address: u64, length: u64) -> Result<u64, SpaceScanError> {
        let q = self.chunk_at(address, length)?;
        checked_mul(length, raid_copies(q.flags)?)
    }

    fn calculate_once<F>(&mut self, attempts: u32, mut on_progress: F) -> Result<SnapshotSpaceReport, SpaceScanError>
    where
        F: FnMut(usize, usize, u64, bool),
    {
        let sys_arr = self.super_meta.sys_chunk_array.clone();
        let mut pos = 0usize;
        while pos < sys_arr.len() {
            if sys_arr.len() - pos < DISK_KEY_SIZE + CHUNK_FIXED_SIZE {
                return Err(SpaceScanError::Fatal("short system chunk array".into()));
            }
            let key_type = sys_arr[pos + 8];
            let key_offset = read_u64_le(&sys_arr, pos + 9)?;
            pos += DISK_KEY_SIZE;
            if key_type != BTRFS_CHUNK_ITEM_KEY {
                return Err(SpaceScanError::Fatal("invalid system chunk key".into()));
            }
            let num_stripes = read_u16_le(&sys_arr, pos + 44)? as usize;
            let len = CHUNK_FIXED_SIZE + num_stripes * STRIPE_SIZE;
            if len > sys_arr.len() - pos {
                return Err(SpaceScanError::Fatal("system chunk exceeds array".into()));
            }
            self.add_chunk(key_offset, &sys_arr[pos..pos + len])?;
            pos += len;
        }

        let chunk_root = self.super_meta.chunk_root;
        let chunk_gen = self.super_meta.chunk_root_generation;
        let chunk_lvl = self.super_meta.chunk_root_level;
        self.walk(chunk_root, chunk_gen, chunk_lvl, GROUP_CHUNKS, None)?;

        let root = self.super_meta.root;
        let root_gen = self.super_meta.generation;
        let root_lvl = self.super_meta.root_level;
        self.walk(root, root_gen, root_lvl, GROUP_ROOTS, None)?;

        let roots = self.roots.clone();
        let live_roots: Vec<RootDesc> = roots
            .iter()
            .copied()
            .filter(|r| r.group != GROUP_SNAP)
            .collect();
        let snap_roots: Vec<RootDesc> = roots
            .iter()
            .copied()
            .filter(|r| r.group == GROUP_SNAP)
            .collect();
        let total = live_roots.len() + snap_roots.len();
        let nlive = live_roots.len() as u32;
        let mut progress_idx = 0usize;

        // Pass 1: Walk all live/other subvolumes first so `GROUP_LIVE` is finalized
        // before per-snapshot shared-with-live accounting begins.
        for r in &live_roots {
            progress_idx += 1;
            on_progress(progress_idx, total, r.id, false);
            self.walk(r.block, r.generation, r.level, r.group, None)?;
            if progress_idx.is_multiple_of(4) {
                self.verify_generation()?;
            }
        }

        // Pass 2: Walk all RO snapshots with per-snapshot index tracking (each block read once).
        let snap_tree_ids: Vec<u64> = snap_roots.iter().map(|r| r.id).collect();
        for (snap_i, r) in snap_roots.iter().enumerate() {
            progress_idx += 1;
            on_progress(progress_idx, total, r.id, true);
            self.walk(r.block, r.generation, r.level, r.group, Some(snap_i))?;
            if progress_idx.is_multiple_of(4) {
                self.verify_generation()?;
            }
        }

        let report = self.finalize_report(nlive, &snap_tree_ids, attempts)?;
        self.verify_generation()?;
        Ok(report)
    }

    /// Propagates exact snapshot membership top-down through the B-tree DAG (`level` descending)
    /// and computes exact whole-FS and per-snapshot space accounting (deduplicated per extent).
    pub(crate) fn finalize_report(
        &mut self,
        nlive: u32,
        snap_tree_ids: &[u64],
        attempts: u32,
    ) -> Result<SnapshotSpaceReport, SpaceScanError> {
        // Topological propagation: in a Btrfs B-tree, parent.level == child.level + 1.
        // Move `children` out of each block with `std::mem::take` to avoid cloning edge lists.
        for lvl in (1..=MAX_TREE_LEVEL).rev() {
            let parent_addrs: Vec<u64> = self
                .blocks
                .iter()
                .filter(|(_, b)| b.snap_walked && b.level == lvl && !b.children.is_empty())
                .map(|(&addr, _)| addr)
                .collect();
            for addr in parent_addrs {
                let (pset, children) = {
                    let b = self.blocks.get_mut(&addr).expect("parent exists");
                    (b.snap_set.clone(), std::mem::take(&mut b.children))
                };
                for child_addr in children {
                    if let Some(child) = self.blocks.get_mut(&child_addr) {
                        child.snap_set.union_with(&pset);
                    }
                }
            }
        }
        // Propagate leaf block membership down to each referenced data extent without cloning edge lists.
        for b in self.blocks.values_mut() {
            if b.snap_walked && b.level == 0 && !b.children.is_empty() {
                let ext_addrs = std::mem::take(&mut b.children);
                for ext_addr in ext_addrs {
                    if let Some(ext) = self.data.get_mut(&ext_addr) {
                        ext.snap_set.union_with(&b.snap_set);
                    }
                }
            }
        }

        let mut per_snap: Vec<PerSnapshotSpace> = snap_tree_ids
            .iter()
            .map(|&tree_id| PerSnapshotSpace {
                tree_id,
                total_data_bytes: 0,
                shared_with_live_bytes: 0,
                shared_snaps_only_bytes: 0,
                exclusive_data_bytes: 0,
                exclusive_metadata_bytes: 0,
                exclusive_physical_bytes: 0,
            })
            .collect();

        let mut live = 0u64;
        let mut snap = 0u64;
        let mut shared = 0u64;
        let mut all = 0u64;
        let mut extra = 0u64;
        let mut extra_physical = 0u64;
        let mut meta = 0u64;
        let mut meta_physical = 0u64;

        for (&addr, e) in &self.data {
            all = checked_add(all, e.length)?;
            let is_live = (e.mask & GROUP_LIVE) != 0;
            let is_snap = (e.mask & GROUP_SNAP) != 0;
            if is_live {
                live = checked_add(live, e.length)?;
            }
            if is_snap {
                snap = checked_add(snap, e.length)?;
            }
            if is_live && is_snap {
                shared = checked_add(shared, e.length)?;
            }
            let phys = if is_snap && !is_live {
                let p = self.physical_bytes(addr, e.length)?;
                extra = checked_add(extra, e.length)?;
                extra_physical = checked_add(extra_physical, p)?;
                p
            } else {
                0
            };
            let nrefs = e.snap_set.count_ones();
            if nrefs > 0 {
                let mut err: Option<SpaceScanError> = None;
                e.snap_set.for_each_set(|s| {
                    if err.is_some() || s >= per_snap.len() {
                        return;
                    }
                    let ps = &mut per_snap[s];
                    match checked_add(ps.total_data_bytes, e.length) {
                        Ok(v) => ps.total_data_bytes = v,
                        Err(er) => {
                            err = Some(er);
                            return;
                        }
                    }
                    if is_live {
                        match checked_add(ps.shared_with_live_bytes, e.length) {
                            Ok(v) => ps.shared_with_live_bytes = v,
                            Err(er) => err = Some(er),
                        }
                    } else if nrefs == 1 {
                        match checked_add(ps.exclusive_data_bytes, e.length) {
                            Ok(v) => ps.exclusive_data_bytes = v,
                            Err(er) => {
                                err = Some(er);
                                return;
                            }
                        }
                        match checked_add(ps.exclusive_physical_bytes, phys) {
                            Ok(v) => ps.exclusive_physical_bytes = v,
                            Err(er) => err = Some(er),
                        }
                    } else {
                        match checked_add(ps.shared_snaps_only_bytes, e.length) {
                            Ok(v) => ps.shared_snaps_only_bytes = v,
                            Err(er) => err = Some(er),
                        }
                    }
                });
                if let Some(er) = err {
                    return Err(er);
                }
            }
        }
        for (&addr, b) in &self.blocks {
            if (b.mask & (GROUP_LIVE | GROUP_SNAP)) == GROUP_SNAP {
                let phys = self.physical_bytes(addr, b.length)?;
                meta = checked_add(meta, b.length)?;
                meta_physical = checked_add(meta_physical, phys)?;
                if b.snap_set.count_ones() == 1
                    && let Some(s) = b.snap_set.first_set()
                    && s < per_snap.len()
                {
                    let ps = &mut per_snap[s];
                    ps.exclusive_metadata_bytes = checked_add(ps.exclusive_metadata_bytes, b.length)?;
                    ps.exclusive_physical_bytes = checked_add(ps.exclusive_physical_bytes, phys)?;
                }
            }
        }
        if checked_add(live, extra)? != all || checked_add(shared, extra)? != snap {
            return Err(SpaceScanError::Fatal(
                "set-accounting invariant failed".into(),
            ));
        }
        for ps in &per_snap {
            let sum = checked_add(
                checked_add(ps.shared_with_live_bytes, ps.shared_snaps_only_bytes)?,
                ps.exclusive_data_bytes,
            )?;
            if sum != ps.total_data_bytes {
                return Err(SpaceScanError::Fatal(
                    "per-snapshot set-accounting invariant failed".into(),
                ));
            }
        }

        Ok(SnapshotSpaceReport {
            fsid: self.super_meta.fsid,
            generation: self.super_meta.generation,
            snapshot_count: snap_tree_ids.len() as u32,
            live_subvol_count: nlive,
            device_count: self.devices.len() as u32,
            live_data_bytes: live,
            snapshot_data_bytes: snap,
            shared_data_bytes: shared,
            snapshot_only_data_bytes: extra,
            snapshot_only_metadata_bytes: meta,
            snapshot_overhead_logical_bytes: checked_add(extra, meta)?,
            snapshot_overhead_physical_bytes: checked_add(extra_physical, meta_physical)?,
            total_allocated_data_bytes: all,
            kernel_space_valid: self.kernel_space_valid,
            kernel_data_total_bytes: self.kernel_data_total,
            kernel_data_used_bytes: self.kernel_data_used,
            kernel_data_physical_used_bytes: self.kernel_data_physical_used,
            kernel_metadata_used_bytes: self.kernel_metadata_used,
            kernel_metadata_physical_bytes: self.kernel_metadata_physical,
            kernel_total_device_bytes: self.kernel_total_device_bytes,
            attempts,
            snapshots: per_snap,
        })
    }
}

fn discover_and_sandbox(mount_path: &Path) -> Result<ScanContext, SpaceScanError> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(SpaceScanError::Fatal(
            "run with sudo; root is required to inspect Btrfs block devices read-only".into(),
        ));
    }
    sandbox::disable_core_dumps().map_err(SpaceScanError::Fatal)?;
    sandbox::close_inherited_fds().map_err(SpaceScanError::Fatal)?;

    let cpath = CString::new(mount_path.as_os_str().as_bytes())
        .map_err(|_| SpaceScanError::Fatal("invalid mount path".into()))?;
    let mfd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOATIME | libc::O_NOFOLLOW,
        )
    };
    if mfd < 0 {
        return Err(SpaceScanError::Fatal(format!(
            "open mount {}: {}",
            mount_path.display(),
            io::Error::last_os_error()
        )));
    }
    let mount_fd = unsafe { OwnedFd::from_raw_fd(mfd) };

    // 1) BTRFS_IOC_FS_INFO
    let mut fs_info = [0u8; 1024];
    fs_info[48..52].copy_from_slice(&BTRFS_FS_INFO_FLAG_CSUM_INFO.to_le_bytes());
    if unsafe { libc::ioctl(mount_fd.as_raw_fd(), BTRFS_IOC_FS_INFO, fs_info.as_mut_ptr()) } < 0 {
        return Err(SpaceScanError::Fatal(format!(
            "BTRFS_IOC_FS_INFO failed (is {} a Btrfs filesystem?): {}",
            mount_path.display(),
            io::Error::last_os_error()
        )));
    }
    let max_id = read_u64_le(&fs_info, 0)?;
    let num_devices = read_u64_le(&fs_info, 8)?;
    let fsid = read_uuid(&fs_info, 16)?;
    let info_nodesize = read_u32_le(&fs_info, 32)?;
    let info_sectorsize = read_u32_le(&fs_info, 36)?;
    let info_csum_type = read_u16_le(&fs_info, 44)?;

    if num_devices == 0 || num_devices > MAX_DEVICES as u64 || max_id >= 1_000_000 {
        return Err(SpaceScanError::Fatal(
            "unsupported device count/id range".into(),
        ));
    }
    if info_csum_type != BTRFS_CSUM_TYPE_CRC32 {
        return Err(SpaceScanError::Fatal(
            "only CRC32C Btrfs filesystems are supported".into(),
        ));
    }

    // 2) BTRFS_IOC_SPACE_INFO (with headroom and bounded retry if profile count grows)
    let mut kernel_space_valid = false;
    let mut kernel_data_total = 0u64;
    let mut kernel_data_used = 0u64;
    let mut kernel_data_physical_used = 0u64;
    let mut kernel_metadata_used = 0u64;
    let mut kernel_metadata_physical = 0u64;
    for _ in 0..3 {
        let mut space_hdr = [0u8; 16];
        if unsafe { libc::ioctl(mount_fd.as_raw_fd(), BTRFS_IOC_SPACE_INFO, space_hdr.as_mut_ptr()) }
            < 0
        {
            return Err(SpaceScanError::Fatal(format!(
                "BTRFS_IOC_SPACE_INFO size: {}",
                io::Error::last_os_error()
            )));
        }
        let total_spaces = read_u64_le(&space_hdr, 8)?;
        if total_spaces == 0 || total_spaces > 1024 {
            return Err(SpaceScanError::Fatal("invalid space info count".into()));
        }
        // Request extra slots so a single newly-allocated profile does not truncate the buffer.
        let cap = total_spaces.saturating_add(8).min(1024);
        let mut spaces_buf = vec![0u8; 16 + (cap as usize) * 24];
        spaces_buf[0..8].copy_from_slice(&cap.to_le_bytes());
        if unsafe { libc::ioctl(mount_fd.as_raw_fd(), BTRFS_IOC_SPACE_INFO, spaces_buf.as_mut_ptr()) }
            < 0
        {
            return Err(SpaceScanError::Fatal(format!(
                "BTRFS_IOC_SPACE_INFO: {}",
                io::Error::last_os_error()
            )));
        }
        let actual_spaces = read_u64_le(&spaces_buf, 8)?;
        if actual_spaces >= cap {
            // Buffer may have been filled/truncated; retry with updated count.
            continue;
        }
        kernel_data_total = 0;
        kernel_data_used = 0;
        kernel_data_physical_used = 0;
        kernel_metadata_used = 0;
        kernel_metadata_physical = 0;
        for i in 0..(actual_spaces as usize) {
            let off = 16 + i * 24;
            let flags = read_u64_le(&spaces_buf, off)?;
            let total_bytes = read_u64_le(&spaces_buf, off + 8)?;
            let used = read_u64_le(&spaces_buf, off + 16)?;
            if (flags & BTRFS_BLOCK_GROUP_TYPE_MASK)
                == (BTRFS_BLOCK_GROUP_METADATA | BTRFS_BLOCK_GROUP_DATA)
            {
                return Err(SpaceScanError::Fatal(
                    "mixed data/metadata block groups are unsupported".into(),
                ));
            }
            if (flags & (BTRFS_BLOCK_GROUP_METADATA | BTRFS_BLOCK_GROUP_SYSTEM)) != 0 {
                let factor = raid_copies(flags)?;
                kernel_metadata_used = checked_add(kernel_metadata_used, used)?;
                kernel_metadata_physical =
                    checked_add(kernel_metadata_physical, checked_mul(used, factor)?)?;
            }
            if (flags & BTRFS_BLOCK_GROUP_DATA) != 0 {
                let factor = raid_copies(flags)?;
                kernel_data_total = checked_add(kernel_data_total, total_bytes)?;
                kernel_data_used = checked_add(kernel_data_used, used)?;
                kernel_data_physical_used =
                    checked_add(kernel_data_physical_used, checked_mul(used, factor)?)?;
            }
        }
        kernel_space_valid = true;
        break;
    }

    // 3) BTRFS_IOC_DEV_INFO + open each block device O_RDONLY | O_DIRECT
    let mut devices = Vec::with_capacity(num_devices as usize);
    let mut super_meta: Option<SuperMeta> = None;
    let mut raw_super = [0u8; SUPER_SIZE];

    for id in 1..=max_id {
        let mut dev_info = [0u8; 4096];
        dev_info[0..8].copy_from_slice(&id.to_le_bytes());
        if unsafe { libc::ioctl(mount_fd.as_raw_fd(), BTRFS_IOC_DEV_INFO, dev_info.as_mut_ptr()) }
            < 0
        {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENODEV) {
                continue;
            }
            return Err(SpaceScanError::Fatal(format!("BTRFS_IOC_DEV_INFO: {err}")));
        }
        if devices.len() >= MAX_DEVICES {
            return Err(SpaceScanError::Fatal("too many Btrfs devices".into()));
        }
        let dev_uuid = read_uuid(&dev_info, 8)?;
        let total_bytes = read_u64_le(&dev_info, 32)?;
        let path_bytes = &dev_info[3072..4096];
        let nul = path_bytes
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| SpaceScanError::Fatal("unterminated device path".into()))?;
        if nul == 0 {
            return Err(SpaceScanError::Fatal("empty device path".into()));
        }
        let dev_cpath = CString::new(&path_bytes[..nul])
            .map_err(|_| SpaceScanError::Fatal("invalid device path".into()))?;
        let dfd = unsafe {
            libc::open(
                dev_cpath.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECT | libc::O_CLOEXEC | libc::O_NOATIME | libc::O_NOFOLLOW,
            )
        };
        if dfd < 0 {
            let err = io::Error::last_os_error();
            let detail = if err.raw_os_error() == Some(libc::ELOOP) {
                format!(
                    "device path {} is a symlink (refused by O_NOFOLLOW; e.g. LUKS/LVM alias)",
                    String::from_utf8_lossy(&path_bytes[..nul])
                )
            } else {
                format!(
                    "open block device {} O_RDONLY|O_DIRECT: {err}",
                    String::from_utf8_lossy(&path_bytes[..nul])
                )
            };
            return Err(SpaceScanError::Fatal(detail));
        }
        let dev_fd = unsafe { OwnedFd::from_raw_fd(dfd) };
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        if unsafe { libc::fstat(dev_fd.as_raw_fd(), st.as_mut_ptr()) } < 0 {
            return Err(SpaceScanError::Fatal(format!(
                "fstat block device: {}",
                io::Error::last_os_error()
            )));
        }
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFBLK {
            return Err(SpaceScanError::Fatal(
                "device path is not a block device".into(),
            ));
        }
        read_exact_direct(dev_fd.as_raw_fd(), &mut raw_super, SUPER_OFFSET)?;
        let (meta, s_devid, s_uuid) = parse_superblock(&raw_super, &fsid)?;
        if s_devid != id || s_uuid != dev_uuid {
            return Err(SpaceScanError::Fatal("device identity mismatch".into()));
        }
        if let Some(ref first) = super_meta {
            if meta.generation != first.generation
                || meta.root != first.root
                || meta.chunk_root != first.chunk_root
            {
                return Err(SpaceScanError::TransactionChanged(
                    "device superblocks disagree; retrying after commit".into(),
                ));
            }
        } else {
            super_meta = Some(meta);
        }
        devices.push(Device {
            id,
            size: total_bytes,
            fd: dev_fd,
            uuid: dev_uuid,
        });
    }

    drop(mount_fd);

    if devices.len() as u64 != num_devices {
        return Err(SpaceScanError::Fatal(
            "not all filesystem devices are available".into(),
        ));
    }
    let meta = super_meta.ok_or_else(|| SpaceScanError::Fatal("no superblock loaded".into()))?;
    if meta.nodesize < 4096
        || meta.nodesize > 65536
        || !meta.nodesize.is_power_of_two()
        || meta.nodesize != info_nodesize
    {
        return Err(SpaceScanError::Fatal("unsupported node size".into()));
    }
    if meta.sectorsize < 4096
        || !meta.sectorsize.is_power_of_two()
        || meta.sectorsize != info_sectorsize
        || !meta.nodesize.is_multiple_of(meta.sectorsize)
    {
        return Err(SpaceScanError::Fatal("unsupported sector size".into()));
    }
    if meta.num_devices != devices.len() as u64 {
        return Err(SpaceScanError::Fatal(
            "superblock device count mismatch".into(),
        ));
    }

    let raw_fds: Vec<RawFd> = devices.iter().map(|d| d.fd.as_raw_fd()).collect();
    let mut kernel_total_device_bytes = 0u64;
    for d in &devices {
        kernel_total_device_bytes = checked_add(kernel_total_device_bytes, d.size)?;
    }
    sandbox::drop_privileges().map_err(SpaceScanError::Fatal)?;
    sandbox::install_readonly_seccomp(&raw_fds).map_err(SpaceScanError::Fatal)?;

    Ok(ScanContext {
        devices,
        super_meta: meta,
        kernel_space_valid,
        kernel_data_total,
        kernel_data_used,
        kernel_data_physical_used,
        kernel_metadata_used,
        kernel_metadata_physical,
        kernel_total_device_bytes,
        chunks: Vec::new(),
        roots: Vec::new(),
        blocks: HashMap::new(),
        data: HashMap::new(),
    })
}

/// Entry point for the isolated `--internal-space-scan <mount_path>` worker subprocess.
///
/// Drops root privileges, installs the fail-closed `seccomp` BPF filter, and writes:
/// - `PROGRESS\t<done>\t<total>\t<tree_id>\t<snap|live>` and `RETRY\t<attempt>\t<max>\t<reason>` lines to stderr
/// - `REPORT\t...` + `SNAP\t...` lines to stdout on success, or `ERROR\t<msg>` to stderr on failure.
pub fn run_sandboxed_space_worker(mount_path: &Path) -> i32 {
    let stdout_ok = sandbox::output_is_pipe_or_tty(libc::STDOUT_FILENO);
    let stderr_ok = sandbox::output_is_pipe_or_tty(libc::STDERR_FILENO);
    if !stdout_ok || !stderr_ok {
        // Never write diagnostics to a rejected (regular-file) stderr descriptor.
        if stderr_ok {
            let _ = writeln!(
                io::stderr(),
                "ERROR\tstdout must be a pipe or terminal"
            );
            let _ = io::stderr().flush();
        }
        return 2;
    }

    // Discovery itself may see disagreeing superblocks mid-commit; retry discovery up to MAX_COMMIT_RETRIES times.
    let mut ctx = None;
    for attempt in 1..=MAX_COMMIT_RETRIES {
        match discover_and_sandbox(mount_path) {
            Ok(c) => {
                ctx = Some(c);
                break;
            }
            Err(SpaceScanError::TransactionChanged(reason)) if attempt < MAX_COMMIT_RETRIES => {
                let _ = writeln!(
                    io::stderr(),
                    "RETRY\t{}\t{}\t{}",
                    attempt + 1,
                    MAX_COMMIT_RETRIES,
                    reason
                );
                let _ = io::stderr().flush();
                std::thread::sleep(Duration::from_millis(350 * (1u64 << (attempt - 1))));
            }
            Err(e) => {
                let _ = writeln!(io::stderr(), "ERROR\t{}", e.message());
                let _ = io::stderr().flush();
                return 1;
            }
        }
    }
    let Some(mut ctx) = ctx else {
        let _ = writeln!(
            io::stderr(),
            "ERROR\tfilesystem committed repeatedly during discovery; retry later"
        );
        let _ = io::stderr().flush();
        return 1;
    };

    // Now fully unprivileged & seccomp-jailed: run calculation with automatic commit retries.
    let mut last_retry_reason = String::new();
    for attempt in 1..=MAX_COMMIT_RETRIES {
        if attempt > 1 {
            let _ = writeln!(
                io::stderr(),
                "RETRY\t{attempt}\t{MAX_COMMIT_RETRIES}\t{last_retry_reason}"
            );
            let _ = io::stderr().flush();
            std::thread::sleep(Duration::from_millis(350 * (1u64 << (attempt - 2))));
            match ctx.reload_superblocks_for_retry() {
                Ok(()) => {}
                Err(SpaceScanError::TransactionChanged(reason)) if attempt < MAX_COMMIT_RETRIES => {
                    last_retry_reason = reason;
                    continue;
                }
                Err(e) => {
                    let _ = writeln!(io::stderr(), "ERROR\t{}", e.message());
                    let _ = io::stderr().flush();
                    return 1;
                }
            }
        }

        match ctx.calculate_once(attempt, |done, total, id, is_snap| {
            let kind = if is_snap { "snap" } else { "live" };
            let _ = writeln!(io::stderr(), "PROGRESS\t{done}\t{total}\t{id}\t{kind}");
            let _ = io::stderr().flush();
        }) {
            Ok(report) => {
                let wire = report.to_wire_lines();
                if let Err(e) = io::stdout().write_all(wire.as_bytes()).and_then(|()| io::stdout().flush()) {
                    let _ = writeln!(io::stderr(), "ERROR\tstdout write failed: {e}");
                    let _ = io::stderr().flush();
                    return 1;
                }
                return 0;
            }
            Err(SpaceScanError::TransactionChanged(reason)) if attempt < MAX_COMMIT_RETRIES => {
                last_retry_reason = reason;
                continue;
            }
            Err(e) => {
                let _ = writeln!(io::stderr(), "ERROR\t{}", e.message());
                let _ = io::stderr().flush();
                return 1;
            }
        }
    }

    let _ = writeln!(
        io::stderr(),
        "ERROR\tfilesystem committed repeatedly while scanning ({last_retry_reason}); retry later"
    );
    let _ = io::stderr().flush();
    1
}
