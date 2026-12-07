//! scanner: writable regions, snapshots, f32-triple comparison.
//!
//! See the crate docs for the memory budget; the cache directory comes
//! from `MM_SCAN_CACHE` and defaults to `$HOME/Library/Caches/mm-scan/`.

use mangrove_mp_api::MangroveMpApi;

/// One readable/writable range of the title's address space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub base: u64,
    pub len: usize,
}

/// Regions above this length are skipped (the 1 GiB cap): a heap
/// that large holds noise, and copying it would eat the budget. Used by
/// the Windows walk; the pure parts never see a region that large.
#[cfg(all(windows, feature = "scan-win32"))]
const MAX_REGION: usize = 1024 * 1024 * 1024;

/// Snapshots whose copies together exceed this go to files.
const SPILL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// The scan cache directory (`MM_SCAN_CACHE` or the default).
pub fn cache_dir() -> std::path::PathBuf {
    if let Ok(dir) = std::env::var("MM_SCAN_CACHE")
        && !dir.trim().is_empty()
    {
        return std::path::PathBuf::from(dir.trim());
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    std::path::Path::new(&home)
        .join("Library")
        .join("Caches")
        .join("mm-scan")
}

/// Walks the whole address space and returns every committed
/// PAGE_READWRITE region up to 1 GiB (the `writable_regions`).
///
/// Windows only: the walk is `VirtualQuery`. On other hosts there is no
/// address space to walk and the result is empty; `mm-client` turns the
/// `scan-win32` feature on, the Linux check gate does not call it.
pub fn writable_regions(_api: &MangroveMpApi) -> Vec<Region> {
    #[cfg(all(windows, feature = "scan-win32"))]
    {
        windows_regions()
    }
    #[cfg(not(all(windows, feature = "scan-win32")))]
    {
        Vec::new()
    }
}

/// The VirtualQuery walk (Windows).
#[cfg(all(windows, feature = "scan-win32"))]
fn windows_regions() -> Vec<Region> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
    };

    let mut regions = Vec::new();
    let mut cursor = 0x1000u64;
    // A user-mode address never reaches the top of the 64-bit space; the
    // bound just ends the walk.
    const LIMIT: u64 = 0x0000_7FFF_FFFF_F000;
    while cursor < LIMIT {
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is `size_of` bytes; `cursor` is a valid, aligned
        // address inside the walk bound.
        let got = unsafe {
            VirtualQuery(
                cursor as *const std::ffi::c_void,
                &mut info,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0 {
            break;
        }
        let size = info.RegionSize as u64;
        if info.State == MEM_COMMIT
            && info.Protect == PAGE_READWRITE
            && size <= MAX_REGION as u64
            && let Some(end) = (info.BaseAddress as u64).checked_add(size)
        {
            regions.push(Region {
                base: info.BaseAddress as u64,
                len: (end - info.BaseAddress as u64) as usize,
            });
        }
        cursor = match size.checked_add(cursor) {
            Some(next) => next,
            None => break,
        };
    }
    regions
}

/// One region's bytes: either in memory or in a file of the spill
/// directory.
enum Bytes {
    Mem(Vec<u8>),
    File(std::path::PathBuf),
}

impl Bytes {
    fn len(&self) -> usize {
        match self {
            Bytes::Mem(v) => v.len(),
            Bytes::File(p) => std::fs::metadata(p).map(|m| m.len() as usize).unwrap_or(0),
        }
    }

    /// Calls `f(offset, bytes)` over the whole region in chunks whose
    /// length is a multiple of 8 (1 MiB; the last may be shorter), so a
    /// qword scan never straddles a chunk edge.
    fn for_each_chunk(&self, f: &mut dyn FnMut(usize, &[u8])) {
        const CHUNK: usize = 1 << 20;
        match self {
            Bytes::Mem(v) => {
                for (i, chunk) in v.chunks(CHUNK).enumerate() {
                    f(i * CHUNK, chunk);
                }
            }
            Bytes::File(p) => {
                use std::io::Read;
                let Ok(mut file) = std::fs::File::open(p) else {
                    return;
                };
                let mut buf = vec![0u8; CHUNK];
                let mut off = 0usize;
                loop {
                    let mut got = 0usize;
                    while got < CHUNK {
                        match file.read(&mut buf[got..]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => got += n,
                        }
                    }
                    if got == 0 {
                        break;
                    }
                    f(off, &buf[..got]);
                    off += got;
                    if got < CHUNK {
                        break;
                    }
                }
            }
        }
    }

    /// Reads up to 12 bytes at `off`; the triple scan never needs more.
    fn read_at(&self, off: usize, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        match self {
            Bytes::Mem(v) => {
                let slice = v.get(off..off + len)?;
                buf.copy_from_slice(slice);
                Some(buf)
            }
            Bytes::File(p) => {
                use std::io::{Read, Seek, SeekFrom};
                let mut file = std::fs::File::open(p).ok()?;
                file.seek(SeekFrom::Start(off as u64)).ok()?;
                let n = file.read(&mut buf).ok()?;
                buf.truncate(n);
                Some(buf)
            }
        }
    }
}

/// The copies of every region, compared as f32 triples by [`triples`].
pub struct Snapshot {
    entries: Vec<(Region, Bytes)>,
    /// The directory the regions were spilled to; `None` while everything
    /// is in memory. Removed on drop.
    dir: Option<std::path::PathBuf>,
}

impl Snapshot {
    /// The bytes of the region at `base`.
    fn bytes_of(&self, base: u64) -> Option<&Bytes> {
        self.entries
            .iter()
            .find(|(r, _)| r.base == base)
            .map(|(_, b)| b)
    }
}

/// Copies every region through `api.read`. Regions the table cannot read
/// are skipped (they logged through `api.log` on the other side, or not).
/// When the copies together exceed 4 GiB they go to raw files in
/// [`cache_dir`] and the memory is freed; the files die with the
/// snapshot.
pub fn take(api: &MangroveMpApi, regions: &[Region]) -> Snapshot {
    let mut copied = Vec::with_capacity(regions.len());
    let mut total = 0u64;
    for region in regions {
        let mut bytes = vec![0u8; region.len];
        // The table's `read` is an `extern "C"` fn pointer: unsafe at the
        // type level, and the compiler already knows the block here.
        let ok = (api.read)(region.base, bytes.as_mut_ptr(), region.len);
        if ok {
            total = total.saturating_add(region.len as u64);
            copied.push((*region, bytes));
        }
    }
    if total <= SPILL_BYTES {
        return Snapshot {
            entries: copied
                .into_iter()
                .map(|(r, v)| (r, Bytes::Mem(v)))
                .collect(),
            dir: None,
        };
    }
    // Too large: write raw files and free the memory. A file that fails
    // to write keeps its bytes in memory (the budget is a budget).
    let dir = cache_dir().join(format!("snap-{}", std::process::id()));
    let mut entries = Vec::with_capacity(copied.len());
    let mut spilled_any = false;
    for (region, bytes) in copied {
        let path = dir.join(format!("{:016x}.bin", region.base));
        let wrote = std::fs::create_dir_all(&dir)
            .ok()
            .and_then(|()| std::fs::write(&path, &bytes).ok());
        match wrote {
            Some(()) => {
                spilled_any = true;
                entries.push((region, Bytes::File(path)));
            }
            None => entries.push((region, Bytes::Mem(bytes))),
        }
    }
    let _ = spilled_any;
    Snapshot {
        entries,
        dir: Some(dir),
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// The triple at `off` within `bytes`, or `None` when fewer than 12
/// bytes remain. Region bases are page-aligned, so every 4-byte offset
/// relative to the base is 4-byte aligned in memory too.
fn triple_at(bytes: &Bytes, off: usize) -> Option<[f32; 3]> {
    let slice = bytes.read_at(off, 12)?;
    if slice.len() < 12 {
        return None;
    }
    Some(std::array::from_fn(|i| {
        f32::from_ne_bytes([
            slice[i * 4],
            slice[i * 4 + 1],
            slice[i * 4 + 2],
            slice[i * 4 + 3],
        ])
    }))
}

/// Every 4-byte-aligned f32 triple that passes `keep(a, b)` between the
/// two snapshots. Addresses are absolute (`region.base + offset`).
pub fn triples(a: &Snapshot, b: &Snapshot, keep: impl Fn([f32; 3], [f32; 3]) -> bool) -> Vec<u64> {
    let mut out = Vec::new();
    for (region, bytes_a) in &a.entries {
        // Only addresses present in both snapshots.
        let Some(bytes_b) = b.bytes_of(region.base) else {
            continue;
        };
        let len = bytes_a.len().min(bytes_b.len());
        let mut off = 0;
        while off + 12 <= len {
            if let (Some(va), Some(vb)) = (triple_at(bytes_a, off), triple_at(bytes_b, off))
                && keep(va, vb)
            {
                out.push(region.base + off as u64);
            }
            off += 4;
        }
    }
    out
}

/// Re-checks candidate addresses against the two snapshots (extra
/// filters run here on the survivors of [`triples`]).
pub fn filter(
    cands: &[u64],
    a: &Snapshot,
    b: &Snapshot,
    keep: impl Fn([f32; 3], [f32; 3]) -> bool,
) -> Vec<u64> {
    let mut out = Vec::new();
    for &addr in cands {
        if let (Some(va), Some(vb)) = (value_at(a, addr), value_at(b, addr))
            && keep(va, vb)
        {
            out.push(addr);
        }
    }
    out
}

/// The triple at an absolute address, or `None` when no region covers it.
pub fn value_at(snapshot: &Snapshot, addr: u64) -> Option<[f32; 3]> {
    for (region, bytes) in &snapshot.entries {
        if addr >= region.base {
            let off = (addr - region.base) as usize;
            if off + 12 <= bytes.len() {
                return triple_at(bytes, off);
            }
        }
    }
    None
}

/// The 8-byte value at an absolute address, or `None` when no region
/// covers all 8 bytes.
pub fn qword_at(snapshot: &Snapshot, addr: u64) -> Option<u64> {
    for (region, bytes) in &snapshot.entries {
        if addr >= region.base {
            let off = (addr - region.base) as usize;
            if off + 8 <= bytes.len() {
                let b = bytes.read_at(off, 8)?;
                return Some(u64::from_ne_bytes(b.try_into().ok()?));
            }
        }
    }
    None
}

/// The f32 at an absolute address, or `None` when no region covers it.
pub fn f32_at(snapshot: &Snapshot, addr: u64) -> Option<f32> {
    for (region, bytes) in &snapshot.entries {
        if addr >= region.base {
            let off = (addr - region.base) as usize;
            if off + 4 <= bytes.len() {
                let b = bytes.read_at(off, 4)?;
                return Some(f32::from_ne_bytes(b.try_into().ok()?));
            }
        }
    }
    None
}

/// Every 8-aligned address whose qword satisfies `keep`.
pub fn qwords_where(snapshot: &Snapshot, keep: impl Fn(u64) -> bool) -> Vec<u64> {
    let mut out = Vec::new();
    for (region, bytes) in &snapshot.entries {
        bytes.for_each_chunk(&mut |off, chunk| {
            for (i, q) in chunk.as_chunks::<8>().0.iter().enumerate() {
                let v = u64::from_ne_bytes(*q);
                if keep(v) {
                    out.push(region.base + (off + i * 8) as u64);
                }
            }
        });
    }
    out
}

/// `len` bytes at `addr` as f32 values (4-aligned fields), or `None`
/// when the range is not inside one region.
pub fn f32s_at(snapshot: &Snapshot, addr: u64, len: usize) -> Option<Vec<f32>> {
    for (region, bytes) in &snapshot.entries {
        if addr >= region.base {
            let off = (addr - region.base) as usize;
            if off + len <= bytes.len() {
                let b = bytes.read_at(off, len)?;
                return Some(
                    b.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_ne_bytes(*c))
                        .collect(),
                );
            }
        }
    }
    None
}

/// A synthetic one-region snapshot (the tests of this crate).
#[cfg(test)]
pub(crate) fn test_snapshot(base: u64, bytes: Vec<u8>) -> Snapshot {
    test_snapshot_regions(vec![(base, bytes)])
}

/// A synthetic multi-region snapshot (the tests of this crate).
#[cfg(test)]
pub(crate) fn test_snapshot_regions(regions: Vec<(u64, Vec<u8>)>) -> Snapshot {
    Snapshot {
        entries: regions
            .into_iter()
            .map(|(base, bytes)| {
                (
                    Region {
                        base,
                        len: bytes.len(),
                    },
                    Bytes::Mem(bytes),
                )
            })
            .collect(),
        dir: None,
    }
}

/// survivor rule: how far a walk moves a triple and how much it may
/// change in z.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PositionRule {
    /// A walk moves x/y by at least this many metres...
    pub walk_min_m: f32,
    /// ...and at most this many.
    pub walk_max_m: f32,
    /// |dz| must stay below this.
    pub dz_max: f32,
    /// Consecutive moves must differ in direction by more than this.
    pub turn_deg: f32,
    /// "Still" tolerance per axis, metres.
    pub still_m: f32,
}

impl PositionRule {
    /// The rule: 1-15 m, |dz| < 0.5, a turn above 45 degrees.
    pub const STANDARD: Self = Self {
        walk_min_m: 1.0,
        walk_max_m: 15.0,
        dz_max: 0.5,
        turn_deg: 45.0,
        still_m: 0.1,
    };
    /// The fallback for 0 survivors: 0.5-30 m, |dz| < 2.
    pub const WIDE: Self = Self {
        walk_min_m: 0.5,
        walk_max_m: 30.0,
        dz_max: 2.0,
        turn_deg: 45.0,
        still_m: 0.1,
    };
}

/// A position candidate with its value in every snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct Survivor {
    pub addr: u64,
    pub values: Vec<[f32; 3]>,
}

/// filter over the snapshots in time order: the first two are both
/// "still" (equal), every following snapshot follows a walk (x/y moved
/// within the rule's range, |dz| small), and each walk turns away from the
/// previous one by more than the rule's angle. The four snapshots
/// (290, 299, 400, 690) and the five of the fourth-walk variant (850) both
/// fit.
pub fn position_survivors(snaps: &[&Snapshot], rule: &PositionRule) -> Vec<Survivor> {
    if snaps.len() < 4 {
        return Vec::new();
    }
    let still = |a: [f32; 3], b: [f32; 3]| (0..3).all(|i| (b[i] - a[i]).abs() < rule.still_m);
    let walked = |a: [f32; 3], b: [f32; 3]| {
        let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let xy = (d[0] * d[0] + d[1] * d[1]).sqrt();
        (rule.walk_min_m..=rule.walk_max_m).contains(&xy) && d[2].abs() < rule.dz_max
    };
    let turned = |v1: [f32; 3], v2: [f32; 3], v3: [f32; 3]| {
        let d1 = [v2[0] - v1[0], v2[1] - v1[1]];
        let d2 = [v3[0] - v2[0], v3[1] - v2[1]];
        let n1 = (d1[0] * d1[0] + d1[1] * d1[1]).sqrt();
        let n2 = (d2[0] * d2[0] + d2[1] * d2[1]).sqrt();
        if n1 < f32::EPSILON || n2 < f32::EPSILON {
            return false;
        }
        let cos = (d1[0] * d2[0] + d1[1] * d2[1]) / (n1 * n2);
        cos.clamp(-1.0, 1.0).acos() > rule.turn_deg.to_radians()
    };
    let step1 = triples(snaps[0], snaps[1], still);
    let step2 = filter(&step1, snaps[1], snaps[2], walked);
    let mut out = Vec::new();
    'addr: for addr in step2 {
        let mut values = Vec::with_capacity(snaps.len());
        for s in snaps {
            match value_at(s, addr) {
                Some(v) => values.push(v),
                None => continue 'addr,
            }
        }
        // values[1] -> values[2] is the first walk (already checked);
        // every later snapshot adds a walk that turns.
        for i in 2..values.len() - 1 {
            if !walked(values[i], values[i + 1]) || !turned(values[i - 1], values[i], values[i + 1])
            {
                continue 'addr;
            }
        }
        out.push(Survivor { addr, values });
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// A synthetic in-memory snapshot: one region at `base` holding
    /// `bytes`.
    fn snap(base: u64, bytes: Vec<u8>) -> Snapshot {
        Snapshot {
            entries: vec![(
                Region {
                    base,
                    len: bytes.len(),
                },
                Bytes::Mem(bytes),
            )],
            dir: None,
        }
    }

    /// The bytes of three f32s.
    fn triple(x: f32, y: f32, z: f32) -> Vec<u8> {
        let mut v = Vec::with_capacity(12);
        v.extend_from_slice(&x.to_ne_bytes());
        v.extend_from_slice(&y.to_ne_bytes());
        v.extend_from_slice(&z.to_ne_bytes());
        v
    }

    /// The unit test: a triple that moves 5 m is found; noise is
    /// not.
    #[test]
    fn a_triple_that_moves_5m_is_found_and_noise_is_not() {
        // Off 0: the mover (x +5 m). Off 4: constant noise. Off 8: a
        // second mover.
        let a = snap(0x1000, {
            let mut v = triple(1.0, 0.0, 0.0);
            v.extend(triple(9.0, 9.0, 9.0));
            v.extend(triple(100.0, 0.0, 0.0));
            v
        });
        let b = snap(0x1000, {
            let mut v = triple(6.0, 0.0, 0.0);
            v.extend(triple(9.0, 9.0, 9.0));
            v.extend(triple(105.0, 0.0, 0.0));
            v
        });
        let keep = |x: [f32; 3], y: [f32; 3]| {
            let d = [y[0] - x[0], y[1] - x[1], y[2] - x[2]];
            d[0].abs() > 4.0 && d[1].abs() < 0.5 && d[2].abs() < 0.5
        };
        let found = triples(&a, &b, keep);
        let hex: Vec<String> = found.iter().map(|v| format!("{v:#x}")).collect();
        // Movers at off 0 (0x1000) and off 24 (0x1018); the constant at
        // off 12 fails the keep. The step is 4 bytes, so the reads that
        // straddle two fields are candidates too — they simply do not
        // pass this keep.
        assert_eq!(found, vec![0x1000, 0x1018], "found {hex:?}");
    }

    /// `filter` re-checks and drops what the keep rejects.
    #[test]
    fn filter_drops_what_the_keep_rejects() {
        let a = snap(0x2000, {
            let mut v = triple(0.0, 0.0, 0.0);
            v.extend(triple(1.0, 1.0, 1.0));
            v
        });
        let b = snap(0x2000, {
            let mut v = triple(10.0, 0.0, 0.0); // passes 1..15 m along x
            v.extend(triple(1.0, 1.0, 1.0)); // unchanged: fails
            v
        });
        let keep = |x: [f32; 3], y: [f32; 3]| (y[0] - x[0]).abs() > 1.0;
        assert_eq!(filter(&[0x2000, 0x200C], &a, &b, keep), vec![0x2000]);
    }

    /// `value_at` finds covered addresses and rejects the rest.
    #[test]
    fn value_at_covers_only_its_region() {
        let s = snap(0x3000, vec![0u8; 16]);
        assert_eq!(value_at(&s, 0x3000), Some([0.0; 3]));
        assert_eq!(value_at(&s, 0x3004), Some([0.0; 3]));
        assert_eq!(value_at(&s, 0x3010), None); // 0x3010 + 12 > end
        assert_eq!(value_at(&s, 0x2FFF), None);
    }

    /// `triples` only reports addresses both snapshots cover.
    #[test]
    fn triples_need_both_snapshots() {
        let a = snap(0x4000, triple(1.0, 0.0, 0.0));
        let b = snap(0x5000, triple(6.0, 0.0, 0.0)); // a different base
        let keep = |x: [f32; 3], y: [f32; 3]| (y[0] - x[0]).abs() > 1.0;
        assert!(triples(&a, &b, keep).is_empty());
    }

    /// The spill path: a snapshot over SPILL_BYTES writes files, reads
    /// back through them, and deletes them on drop.
    #[test]
    fn spills_to_files_and_deletes_them() {
        let dir = std::env::temp_dir().join(format!("mm-scan-test-{}-spill", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Safety: the test sets and unsets its own env var.
        unsafe { std::env::set_var("MM_SCAN_CACHE", &dir) };

        // A fake table whose `read` fills every buffer with 7s, so the
        // bytes do not have to exist anywhere. The table fields are safe
        // `extern "C"` fn pointers (closures do not coerce).
        extern "C" fn read(_addr: u64, out: *mut u8, len: usize) -> bool {
            // SAFETY: `out` has `len` bytes.
            unsafe { std::ptr::write_bytes(out, 7, len) };
            true
        }
        extern "C" fn write(_addr: u64, _data: *const u8, _len: usize) -> bool {
            true
        }
        extern "C" fn image_base() -> u64 {
            0
        }
        extern "C" fn world_frame() -> u64 {
            0
        }
        extern "C" fn set_pad(_pad: *const mangrove_mp_api::MpPad, _active: bool) {}
        extern "C" fn overlay_text(_text: *const u8, _len: usize) {}
        extern "C" fn log(_text: *const u8, _len: usize) {}
        unsafe extern "C" fn detour(
            _rva: u32,
            _expected: *const u8,
            _expected_len: usize,
            _hook: mangrove_mp_api::MmHookFn,
        ) -> u64 {
            0
        }
        let api = MangroveMpApi {
            version: mangrove_mp_api::API_VERSION,
            size: std::mem::size_of::<MangroveMpApi>() as u32,
            image_base,
            read,
            write,
            world_frame,
            set_pad,
            overlay_text,
            log,
            detour,
        };
        let region = Region {
            base: 0x4000,
            len: SPILL_BYTES as usize + 4096,
        };
        let snapshot = take(&api, std::slice::from_ref(&region));
        assert!(snapshot.dir.is_some(), "should have spilled");
        let bytes = snapshot.bytes_of(0x4000).expect("region kept");
        assert_eq!(bytes.len(), region.len);
        assert_eq!(bytes.read_at(0, 12).map(|v| v.len()), Some(12));
        let snap_dir = snapshot.dir.clone().expect("dir");
        drop(snapshot);
        // The directory is gone with the snapshot.
        assert!(!snap_dir.exists(), "snapshot files must be deleted");
        unsafe { std::env::remove_var("MM_SCAN_CACHE") };
    }

    /// The cache directory honours MM_SCAN_CACHE.
    #[test]
    fn cache_dir_from_env() {
        // Safety: the test sets and unsets its own env var.
        unsafe { std::env::set_var("MM_SCAN_CACHE", "/tmp/mm-scan-env-test") };
        assert_eq!(
            cache_dir(),
            std::path::PathBuf::from("/tmp/mm-scan-env-test")
        );
        unsafe { std::env::remove_var("MM_SCAN_CACHE") };
    }

    /// A position triple is three f32 in a row; builds the bytes.
    fn triple_bytes(v: [f32; 3]) -> Vec<u8> {
        v.iter().flat_map(|f| f.to_ne_bytes()).collect()
    }

    /// Five-snapshot walk: still, still, +x 5 m, +y 5 m, -x 5 m. A decoy
    /// that only moves once, and one that never moves, are not survivors.
    #[test]
    fn position_filter_follows_the_walks() {
        let path = [
            [10.0, 10.0, 2.0],
            [10.0, 10.0, 2.0],
            [15.0, 10.0, 2.0],
            [15.0, 15.0, 2.0],
            [10.0, 15.0, 2.0],
        ];
        let make = |f: &dyn Fn(usize) -> [f32; 3]| -> Vec<Snapshot> {
            (0..5)
                .map(|i| {
                    let mut bytes = triple_bytes(f(i));
                    bytes.extend_from_slice(&triple_bytes([99.0, 99.0, 99.0]));
                    snap(0x1000, bytes)
                })
                .collect()
        };
        let real = make(&|i| path[i]);
        let refs: Vec<&Snapshot> = real.iter().collect();
        let found = position_survivors(&refs, &PositionRule::STANDARD);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].addr, 0x1000);
        assert_eq!(found[0].values.len(), 5);
        assert_eq!(found[0].values[2], [15.0, 10.0, 2.0]);
        // Four snapshots (the default frames) also pass.
        let four: Vec<&Snapshot> = real.iter().take(4).collect();
        assert_eq!(position_survivors(&four, &PositionRule::STANDARD).len(), 1);
        // A triple that walks the same direction twice does not turn.
        let straight = make(&|i| [10.0 + 5.0 * i.saturating_sub(1) as f32, 10.0, 2.0]);
        let refs: Vec<&Snapshot> = straight.iter().collect();
        assert!(position_survivors(&refs, &PositionRule::STANDARD).is_empty());
        // Too few snapshots: nothing.
        assert!(position_survivors(&refs[..3], &PositionRule::STANDARD).is_empty());
    }

    /// A 20 m walk fails the standard rule and passes the wide one; a
    /// 1.5 m z change fails the standard and passes the wide.
    #[test]
    fn wide_rule_accepts_what_standard_refuses() {
        let path = [
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
            [20.0, 0.0, 1.5],
            [20.0, 20.0, 1.5],
        ];
        let snaps: Vec<Snapshot> = path
            .iter()
            .map(|p| snap(0x2000, triple_bytes(*p)))
            .collect();
        let refs: Vec<&Snapshot> = snaps.iter().collect();
        assert!(position_survivors(&refs, &PositionRule::STANDARD).is_empty());
        assert_eq!(position_survivors(&refs, &PositionRule::WIDE).len(), 1);
    }
}
