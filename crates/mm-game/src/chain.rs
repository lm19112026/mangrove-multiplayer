//! pure parts: the pointer scan behind the position chain, the
//! ped-pool finder and the locomotion-field finder. They work on
//! [`Snapshot`]s (a game run takes the snapshots; the tests use synthetic
//! ones), and the image's sections come from the in-memory PE header.

use crate::scan::{self, Snapshot};

/// One section of the loaded image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub rva: u32,
    pub size: u32,
}

impl Section {
    /// Whether the absolute address lies inside this section.
    pub fn contains(&self, image_base: u64, addr: u64) -> bool {
        let lo = image_base + u64::from(self.rva);
        (lo..lo + u64::from(self.size)).contains(&addr)
    }
}

/// Parses the section table out of the first page of a PE image.
pub fn parse_sections(header: &[u8]) -> Option<Vec<Section>> {
    let u16_at = |o: usize| Some(u16::from_le_bytes(header.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(header.get(o..o + 4)?.try_into().ok()?));
    if header.get(0..2)? != b"MZ" {
        return None;
    }
    let pe = u32_at(0x3C)? as usize;
    if header.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let count = u16_at(pe + 6)? as usize;
    let opt = u16_at(pe + 20)? as usize;
    let table = pe + 24 + opt;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let o = table + i * 40;
        let raw = header.get(o..o + 8)?;
        let name = String::from_utf8_lossy(raw)
            .trim_end_matches('\0')
            .to_string();
        out.push(Section {
            name,
            rva: u32_at(o + 12)?,
            size: u32_at(o + 8)?,
        });
    }
    Some(out)
}

/// The scan's view of the image: its base and the two sections the
/// pointer scan cares about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageView {
    pub base: u64,
    pub rdata: Section,
    pub data: Section,
}

impl ImageView {
    pub fn from_sections(base: u64, sections: &[Section]) -> Option<Self> {
        let find = |n: &str| sections.iter().find(|s| s.name == n).cloned();
        Some(Self {
            base,
            rdata: find(".rdata")?,
            data: find(".data")?,
        })
    }

    fn is_vtable_ptr(&self, v: u64) -> bool {
        self.rdata.contains(self.base, v)
    }
}

/// The furthest the object start lies before a field.
pub const MAX_OBJECT_BACK: u64 = 0x2000;

/// scans backwards from `p` in 8-byte steps for a qword that
/// points into `.rdata` (a vtable pointer); its address is the object
/// start. `None` when none lies within [`MAX_OBJECT_BACK`].
pub fn object_start(snap: &Snapshot, img: &ImageView, p: u64) -> Option<u64> {
    let mut a = p & !7;
    let lo = p.saturating_sub(MAX_OBJECT_BACK);
    loop {
        if let Some(v) = scan::qword_at(snap, a)
            && img.is_vtable_ptr(v)
        {
            return Some(a);
        }
        if a < lo + 8 {
            return None;
        }
        a -= 8;
    }
}

/// The position chain: follow with [`Chain::follow`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chain {
    /// The global's RVA (a pointer to an object).
    pub global_rva: u32,
    /// Offsets applied after the global's pointer: `ptr = read(ptr + off)`.
    pub offsets: Vec<u64>,
    /// The position's offset inside the final object.
    pub pos_offset: u64,
}

impl Chain {
    /// The position's address, following the chain through `read_qword`.
    pub fn follow(&self, base: u64, read_qword: &dyn Fn(u64) -> Option<u64>) -> Option<u64> {
        let mut ptr = read_qword(base + u64::from(self.global_rva))?;
        for off in &self.offsets {
            ptr = read_qword(ptr.checked_add(*off)?)?;
        }
        ptr.checked_add(self.pos_offset)
    }
}

/// How many holders one level follows (a bound on the search).
const MAX_HOLDERS_PER_LEVEL: usize = 16;
/// The depth: the global plus up to 2 more levels (3 in all).
const MAX_LEVELS: usize = 3;

/// for one survivor address `p`: object start, holders,
/// prefer a holder in `.data`, else climb up to [`MAX_LEVELS`] levels.
/// Returns every chain found (shortest first).
pub fn find_chains(snap: &Snapshot, img: &ImageView, p: u64) -> Vec<Chain> {
    let Some(o) = object_start(snap, img, p) else {
        return Vec::new();
    };
    let pos_offset = p - o;
    let mut found = Vec::new();
    // Each frontier entry: the object start and the offsets collected so far
    // (innermost last-applied first: reversed at the end).
    let mut frontier: Vec<(u64, Vec<u64>)> = vec![(o, Vec::new())];
    for _level in 0..MAX_LEVELS {
        let mut next: Vec<(u64, Vec<u64>)> = Vec::new();
        for (obj, offs) in &frontier {
            let holders = scan::qwords_where(snap, |v| v == *obj);
            let (in_data, elsewhere): (Vec<u64>, Vec<u64>) = holders
                .into_iter()
                .filter(|h| h != obj)
                .partition(|h| img.data.contains(img.base, *h));
            for h in &in_data {
                let mut offsets = offs.clone();
                offsets.reverse();
                found.push(Chain {
                    global_rva: (*h - img.base) as u32,
                    offsets,
                    pos_offset,
                });
            }
            if in_data.is_empty() {
                for h in elsewhere.iter().take(MAX_HOLDERS_PER_LEVEL) {
                    if let Some(o2) = object_start(snap, img, *h) {
                        let mut offs2 = offs.clone();
                        offs2.push(*h - o2);
                        next.push((o2, offs2));
                    }
                }
            }
        }
        if !found.is_empty() || next.is_empty() {
            break;
        }
        frontier = next;
    }
    found
}

/// A guess at a pool: an array of objects with one stride.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolGuess {
    pub base: u64,
    pub stride: u64,
    /// Slots (inside the 64-slot window around the match) whose first
    /// qword is a vtable pointer.
    pub hits: usize,
}

/// arrays where at least `min_hits` slots start with a vtable
/// pointer, around every address whose qword equals `vtable` (the
/// player's own vtable). The stride is every multiple of 8 up to
/// `max_stride`; the best-supported stride wins per anchor. Pools found
/// from several anchors are reported once (by base).
pub fn find_pools(
    snap: &Snapshot,
    img: &ImageView,
    vtable: u64,
    min_hits: usize,
    max_stride: u64,
) -> Vec<PoolGuess> {
    let anchors = scan::qwords_where(snap, |v| v == vtable);
    let mut pools: Vec<PoolGuess> = Vec::new();
    for a in anchors {
        let mut best: Option<PoolGuess> = None;
        let mut stride = 8u64;
        while stride <= max_stride {
            let mut hits = 0usize;
            let mut first = a;
            for k in -32i64..32 {
                let Some(addr) = a.checked_add_signed(k * stride as i64) else {
                    continue;
                };
                if let Some(v) = scan::qword_at(snap, addr)
                    && img.is_vtable_ptr(v)
                {
                    hits += 1;
                    first = first.min(addr);
                }
            }
            if hits >= min_hits && best.is_none_or(|b| hits > b.hits) {
                best = Some(PoolGuess {
                    base: first,
                    stride,
                    hits,
                });
            }
            stride += 8;
        }
        if let Some(b) = best {
            // One pool per base: more hits win, a tie goes to the smaller
            // stride (a multiple of the true stride sees the same slots).
            match pools.iter_mut().find(|p| p.base == b.base) {
                Some(p) if b.hits > p.hits || (b.hits == p.hits && b.stride < p.stride) => *p = b,
                Some(_) => {}
                None => pools.push(b),
            }
        }
    }
    pools
}

/// one object snapshot taken while the stick was held at `stick`
/// (0.0 = at rest) and the walk went in `direction` (`'f'` forward,
/// `'s'` sideways; ignored at rest).
pub struct LocoSample {
    pub stick: f32,
    pub direction: char,
    pub fields: Vec<f32>,
}

/// Move-blend candidates: f32 fields (by byte offset) that are ~0 at every
/// rest sample, strictly rise with the stick over the forward walks, and
/// stay within 0.0..=3.0 (the blend ratio's range).
pub fn blend_candidates(samples: &[LocoSample]) -> Vec<usize> {
    let rest: Vec<&LocoSample> = samples.iter().filter(|s| s.stick == 0.0).collect();
    let mut walks: Vec<&LocoSample> = samples
        .iter()
        .filter(|s| s.stick > 0.0 && s.direction == 'f')
        .collect();
    walks.sort_by(|a, b| a.stick.total_cmp(&b.stick));
    let n = samples.first().map_or(0, |s| s.fields.len());
    let mut out = Vec::new();
    for i in 0..n {
        let at = |s: &LocoSample| s.fields.get(i).copied();
        if !rest.iter().all(|s| at(s).is_some_and(|v| v.abs() < 0.01)) {
            continue;
        }
        let vals: Vec<f32> = walks.iter().filter_map(|s| at(s)).collect();
        if vals.len() >= 2
            && vals.windows(2).all(|w| w[1] > w[0] + 0.01)
            && vals.iter().all(|v| (0.0..=3.0).contains(v))
        {
            out.push(i * 4);
        }
    }
    out
}

/// Heading candidates: fields within -pi..=pi that hold (within 0.15 rad)
/// across the forward walks and differ by more than 0.3 rad (wrapped) in
/// the sideways walk.
pub fn heading_candidates(samples: &[LocoSample]) -> Vec<usize> {
    let forward: Vec<&LocoSample> = samples
        .iter()
        .filter(|s| s.stick > 0.0 && s.direction == 'f')
        .collect();
    let side: Vec<&LocoSample> = samples
        .iter()
        .filter(|s| s.stick > 0.0 && s.direction == 's')
        .collect();
    let n = samples.first().map_or(0, |s| s.fields.len());
    let pi = std::f32::consts::PI;
    let wrap = |d: f32| {
        let mut d = d.rem_euclid(2.0 * pi);
        if d > pi {
            d -= 2.0 * pi;
        }
        d.abs()
    };
    let mut out = Vec::new();
    for i in 0..n {
        let vals = |set: &[&LocoSample]| -> Vec<f32> {
            set.iter()
                .filter_map(|s| s.fields.get(i).copied())
                .collect()
        };
        let (f, s) = (vals(&forward), vals(&side));
        if f.len() < 2 || s.is_empty() {
            continue;
        }
        if !f.iter().chain(&s).all(|v| (-pi..=pi).contains(v)) {
            continue;
        }
        let holds = f.windows(2).all(|w| wrap(w[1] - w[0]) < 0.15);
        let turns = s.iter().all(|v| wrap(*v - f[0]) > 0.3);
        if holds && turns {
            out.push(i * 4);
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const BASE: u64 = 0x1_4000_0000;

    fn img() -> ImageView {
        ImageView {
            base: BASE,
            rdata: Section {
                name: ".rdata".into(),
                rva: 0x1000,
                size: 0x1000,
            },
            data: Section {
                name: ".data".into(),
                rva: 0x2000,
                size: 0x1000,
            },
        }
    }

    /// A PE header with two sections parses; garbage does not.
    #[test]
    fn section_table_parses() {
        let mut h = vec![0u8; 0x400];
        h[0] = b'M';
        h[1] = b'Z';
        h[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        h[0x80..0x84].copy_from_slice(b"PE\0\0");
        h[0x86..0x88].copy_from_slice(&2u16.to_le_bytes()); // sections
        h[0x94..0x96].copy_from_slice(&0xF0u16.to_le_bytes()); // optional header size
        let table = 0x80 + 24 + 0xF0;
        for (i, (name, rva, size)) in [(".rdata", 0x1000u32, 0x800u32), (".data", 0x2000, 0x400)]
            .iter()
            .enumerate()
        {
            let o = table + i * 40;
            h[o..o + name.len()].copy_from_slice(name.as_bytes());
            h[o + 8..o + 12].copy_from_slice(&size.to_le_bytes());
            h[o + 12..o + 16].copy_from_slice(&rva.to_le_bytes());
        }
        let s = parse_sections(&h).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].name, ".rdata");
        assert_eq!((s[1].rva, s[1].size), (0x2000, 0x400));
        let view = ImageView::from_sections(BASE, &s).unwrap();
        assert!(view.data.contains(BASE, BASE + 0x2000));
        assert!(!view.data.contains(BASE, BASE + 0x2400));
        assert!(parse_sections(&[0u8; 64]).is_none());
    }

    /// Writes qwords into a byte image.
    struct Mem {
        base: u64,
        bytes: Vec<u8>,
    }

    impl Mem {
        fn new(base: u64, len: usize) -> Self {
            Self {
                base,
                bytes: vec![0; len],
            }
        }
        fn put64(&mut self, addr: u64, v: u64) {
            let o = (addr - self.base) as usize;
            self.bytes[o..o + 8].copy_from_slice(&v.to_ne_bytes());
        }
        fn put_f32(&mut self, addr: u64, v: f32) {
            let o = (addr - self.base) as usize;
            self.bytes[o..o + 4].copy_from_slice(&v.to_ne_bytes());
        }
        fn snap(self) -> Snapshot {
            scan::test_snapshot(self.base, self.bytes)
        }
    }

    const VT: u64 = BASE + 0x1100; // a vtable pointer into .rdata

    /// A direct chain: the object in the heap, a `.data` global holds it.
    #[test]
    fn direct_chain_through_a_data_global() {
        let heap = 0x2_0000_0000u64;
        let mut mem = Mem::new(heap, 0x4000);
        let obj = heap + 0x100;
        mem.put64(obj, VT); // the vtable pointer
        mem.put_f32(obj + 0x40, 12.5); // x
        let mut data = Mem::new(BASE + 0x2000, 0x1000);
        data.put64(BASE + 0x2080, obj); // the global
        let snap = scan::test_snapshot_regions(vec![
            (heap, mem.bytes.clone()),
            (BASE + 0x2000, data.bytes.clone()),
        ]);
        let chains = find_chains(&snap, &img(), obj + 0x40);
        assert_eq!(chains.len(), 1);
        let c = &chains[0];
        assert_eq!(c.global_rva, 0x2080);
        assert!(c.offsets.is_empty());
        assert_eq!(c.pos_offset, 0x40);
        let read = |a: u64| scan::qword_at(&snap, a);
        assert_eq!(c.follow(BASE, &read), Some(obj + 0x40));
    }

    /// Two levels: the global holds object B, B holds a pointer to the
    /// player object A at +0x18; the chain is global -> [0x18] -> +pos.
    #[test]
    fn two_level_chain() {
        let heap = 0x2_0000_0000u64;
        let mut mem = Mem::new(heap, 0x4000);
        let a = heap + 0x100; // player object
        let b = heap + 0x800; // owner object
        mem.put64(a, VT);
        mem.put_f32(a + 0x30, 1.0);
        mem.put64(b, VT);
        mem.put64(b + 0x18, a);
        let mut data = Mem::new(BASE + 0x2000, 0x1000);
        data.put64(BASE + 0x2010, b);
        let snap = scan::test_snapshot_regions(vec![
            (heap, mem.bytes.clone()),
            (BASE + 0x2000, data.bytes.clone()),
        ]);
        let chains = find_chains(&snap, &img(), a + 0x30);
        assert_eq!(chains.len(), 1, "{chains:?}");
        assert_eq!(
            chains[0],
            Chain {
                global_rva: 0x2010,
                offsets: vec![0x18],
                pos_offset: 0x30
            }
        );
        let read = |x: u64| scan::qword_at(&snap, x);
        assert_eq!(chains[0].follow(BASE, &read), Some(a + 0x30));
    }

    /// No vtable pointer within 0x2000 bytes: no object, no chain.
    #[test]
    fn no_vtable_no_chain() {
        let heap = 0x2_0000_0000u64;
        let mem = Mem::new(heap, 0x4000);
        let snap = mem.snap();
        assert!(object_start(&snap, &img(), heap + 0x3000).is_none());
        assert!(find_chains(&snap, &img(), heap + 0x3000).is_empty());
    }

    /// A pool of 40 slots at stride 0x200 (every second slot live) is
    /// found from the player's vtable; random vtable-looking noise with
    /// no stride is not.
    #[test]
    fn pool_with_a_constant_stride() {
        let heap = 0x3_0000_0000u64;
        let mut mem = Mem::new(heap, 0x10000);
        let pool = heap + 0x400;
        for k in 0..40u64 {
            if k % 2 == 0 {
                mem.put64(pool + k * 0x200, VT);
            }
        }
        let snap = mem.snap();
        let pools = find_pools(&snap, &img(), VT, 8, 0x1000);
        assert_eq!(pools.len(), 1, "{pools:?}");
        // Every other slot is live, so 0x200 is the smallest stride that
        // lines the live slots up (its empty neighbours do not count).
        assert_eq!(pools[0].stride, 0x200);
        assert_eq!(pools[0].base, pool);
        assert!(pools[0].hits >= 8);
        // Noise: three vtable pointers at irregular distances.
        let mut noise = Mem::new(heap, 0x10000);
        for off in [0x100u64, 0x9f0, 0x5a30] {
            noise.put64(heap + off, VT);
        }
        let snap = noise.snap();
        assert!(find_pools(&snap, &img(), VT, 8, 0x1000).is_empty());
    }

    fn sample(stick: f32, dir: char, fields: Vec<f32>) -> LocoSample {
        LocoSample {
            stick,
            direction: dir,
            fields,
        }
    }

    /// Field 1 rises with the stick (blend); field 2 is a heading that
    /// holds forward and turns sideways; field 0 is noise; field 3 rises
    /// but is not 0 at rest.
    #[test]
    fn locomotion_fields() {
        let samples = vec![
            sample(0.0, 'f', vec![5.0, 0.0, 0.2, 1.0]),
            sample(0.3, 'f', vec![7.0, 0.3, 0.21, 1.3]),
            sample(0.0, 'f', vec![6.0, 0.0, 0.22, 1.0]),
            sample(0.7, 'f', vec![2.0, 0.9, 0.2, 1.7]),
            sample(1.0, 'f', vec![9.0, 1.6, 0.19, 2.0]),
            sample(1.0, 's', vec![1.0, 1.6, 1.7, 2.0]),
        ];
        assert_eq!(blend_candidates(&samples), vec![4]);
        assert_eq!(heading_candidates(&samples), vec![8]);
    }
}
