//! game-facing part: the `scan=` hook of `mm_tick`.
//!
//! When the args carry `scan=<mode>` (e.g. `scan=position`), the client
//! snapshots the title's writable memory at the mode's world frames and
//! compares the f32 triples between them. The modes and their frame lists
//! live here (`position` is the first); anything else logs once.
//!
//! The snapshots go through [`mm_game::scan::take`] and the comparison
//! through [`mm_game::scan::triples`]/[`mm_game::scan::filter`]; the
//! survivor list lands in [`mm_game::scan::cache_dir`] (env `MM_SCAN_CACHE`)
//! as `<mode>-<time>.txt`, with the count in the log.

use mangrove_mp_api::MangroveMpApi;

/// The scan modes (and its decision rules).
///
/// - `position`: snapshots at world frames 290 and 299 (both still), 400
///   (after walking forward) and 690 (after walking sideways); the
///   1-15 m / |dz| < 0.5 rule.
/// - `position-wide`: the same frames with the 0-survivor fallback rule
///   (0.5-30 m, |dz| < 2).
/// - `chain`: `MM_SCAN_ADDRS=<survivor file>`; finds the pointer
///   chains of every survivor and writes `chain-<time>.txt`.
/// - `pools`: the same input; finds the ped pool around the
///   player's vtable and writes `pools-<time>.txt`.
/// - `locomotion`: `MM_SCAN_OBJECT=<hex object start>`; reads the
///   object's 0x2000 bytes at the stick levels and writes the blend and
///   heading candidates to `locomotion-<time>.txt`.
/// - `position-4` / `position-4-wide`: more than 50 survivors: a fourth
///   walk (with a scripted input: `ly: -1.0` in
///   frames 700-760) and a fifth snapshot at 850.
pub fn frames_of(mode: &str) -> Option<&'static [u64]> {
    match mode {
        "position" | "position-wide" => Some(&[290, 299, 400, 690]),
        "position-4" | "position-4-wide" => Some(&[290, 299, 400, 690, 850]),
        // /one snapshot after the player has stood still for 300
        // frames (the survivors of are stable there).
        "chain" | "pools" => Some(&[300]),
        // rest, 0.3, rest, 0.7, rest, 1.0 forward, rest, 1.0 sideways
        // (with a scripted input).
        "locomotion" => Some(&[299, 350, 380, 450, 480, 550, 590, 650]),
        _ => None,
    }
}

/// The filter rule of `mode`.
pub fn rule_of(mode: &str) -> mm_game::scan::PositionRule {
    if mode.ends_with("-wide") {
        mm_game::scan::PositionRule::WIDE
    } else {
        mm_game::scan::PositionRule::STANDARD
    }
}

/// A `scan=` hook for `mm_tick`.
pub struct ScanHook {
    /// The mode from the args.
    mode: String,
    /// The frames of the mode (empty for an unknown mode).
    frames: &'static [u64],
    /// Which frames were already snapshotted (index into `frames`).
    done: usize,
    /// The snapshots taken so far.
    snaps: Vec<mm_game::scan::Snapshot>,
    /// the object samples taken so far.
    loco: Vec<mm_game::chain::LocoSample>,
}

/// the stick level and direction at each snapshot frame of the
/// `locomotion` mode (matches the scripted input).
const LOCO_STEPS: [(f32, char); 8] = [
    (0.0, 'f'),
    (0.3, 'f'),
    (0.0, 'f'),
    (0.7, 'f'),
    (0.0, 'f'),
    (1.0, 'f'),
    (0.0, 'f'),
    (1.0, 's'),
];
/// how much of the object each sample reads.
const LOCO_BYTES: usize = 0x2000;

impl ScanHook {
    /// Builds the hook from a `scan=` value.
    pub fn new(mode: &str) -> Self {
        Self {
            mode: mode.to_string(),
            frames: frames_of(mode).unwrap_or_default(),
            done: 0,
            snaps: Vec::new(),
            loco: Vec::new(),
        }
    }

    /// Whether the mode is known (a hook without frames never snapshots).
    pub fn active(&self) -> bool {
        frames_of(&self.mode).is_some()
    }

    /// One frame: snapshots at the mode's frames; on the last frame
    /// filters, writes the survivor list and logs the count.
    pub fn tick(&mut self, world_frame: u64, api: &MangroveMpApi) {
        let Some(&frame) = self.frames.get(self.done) else {
            return;
        };
        if world_frame < frame {
            return;
        }
        self.done += 1;
        if self.mode == "locomotion" {
            self.sample_object(api, world_frame);
        } else {
            let regions = mm_game::scan::writable_regions(api);
            self.snaps.push(mm_game::scan::take(api, &regions));
        }
        crate::log_text(
            api,
            &format!(
                "scan {}: snapshot {} at frame {world_frame}",
                self.mode, self.done
            ),
        );
        if self.done == self.frames.len() {
            match self.mode.as_str() {
                "chain" => self.finish_chain(api),
                "pools" => self.finish_pools(api),
                "locomotion" => self.finish_locomotion(api),
                _ => self.finish(api),
            }
        }
    }

    /// reads the object through the API table.
    fn sample_object(&mut self, api: &MangroveMpApi, world_frame: u64) {
        let Some(obj) = env_hex("MM_SCAN_OBJECT") else {
            crate::log_text(api, "scan locomotion: MM_SCAN_OBJECT is not set");
            return;
        };
        let mut bytes = vec![0u8; LOCO_BYTES];
        if !(api.read)(obj, bytes.as_mut_ptr(), LOCO_BYTES) {
            crate::log_text(
                api,
                &format!("scan locomotion: object {obj:#x} unreadable at frame {world_frame}"),
            );
            return;
        }
        let (stick, direction) = LOCO_STEPS[self.done - 1];
        self.loco.push(mm_game::chain::LocoSample {
            stick,
            direction,
            fields: bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_ne_bytes(*c))
                .collect(),
        });
    }

    fn finish_locomotion(&mut self, api: &MangroveMpApi) {
        let blend = mm_game::chain::blend_candidates(&self.loco);
        let heading = mm_game::chain::heading_candidates(&self.loco);
        let text = format!(
            "blend {}\nheading {}\n",
            offsets_text(&blend),
            offsets_text(&heading)
        );
        write_cache_file("locomotion", &text);
        crate::log_text(
            api,
            &format!(
                "scan locomotion: {} blend candidates, {} heading candidates ({} samples)",
                blend.len(),
                heading.len(),
                self.loco.len()
            ),
        );
        self.loco.clear();
    }

    /// The image's sections from the in-memory PE header.
    fn image_view(api: &MangroveMpApi) -> Option<mm_game::chain::ImageView> {
        let base = (api.image_base)();
        let mut header = vec![0u8; 0x1000];
        if !(api.read)(base, header.as_mut_ptr(), header.len()) {
            return None;
        }
        let sections = mm_game::chain::parse_sections(&header)?;
        mm_game::chain::ImageView::from_sections(base, &sections)
    }

    /// for every survivor of `MM_SCAN_ADDRS`.
    fn finish_chain(&mut self, api: &MangroveMpApi) {
        let addrs = survivor_addrs();
        let Some(img) = Self::image_view(api) else {
            crate::log_text(api, "scan chain: no .rdata/.data in the image header");
            return;
        };
        let Some(snap) = self.snaps.first() else {
            return;
        };
        let mut text = String::new();
        let mut with_chain = 0usize;
        for addr in &addrs {
            let chains = mm_game::chain::find_chains(snap, &img, *addr);
            if !chains.is_empty() {
                with_chain += 1;
            }
            for c in chains {
                text.push_str(&chain_line(*addr, &c));
            }
        }
        write_cache_file("chain", &text);
        crate::log_text(
            api,
            &format!(
                "scan chain: {with_chain} of {} survivors have a chain (see the file; \
                 verify after a restart before any TOML write)",
                addrs.len()
            ),
        );
        self.snaps.clear();
    }

    /// the ped pool around the player's vtable. The vtable is
    /// `MM_SCAN_VTABLE` or the one of the first survivor's object.
    fn finish_pools(&mut self, api: &MangroveMpApi) {
        let Some(img) = Self::image_view(api) else {
            crate::log_text(api, "scan pools: no .rdata/.data in the image header");
            return;
        };
        let Some(snap) = self.snaps.first() else {
            return;
        };
        let vtable = env_hex("MM_SCAN_VTABLE").or_else(|| {
            let first = *survivor_addrs().first()?;
            let obj = mm_game::chain::object_start(snap, &img, first)?;
            mm_game::scan::qword_at(snap, obj)
        });
        let Some(vtable) = vtable else {
            crate::log_text(
                api,
                "scan pools: no vtable (MM_SCAN_VTABLE or MM_SCAN_ADDRS)",
            );
            return;
        };
        let pools = mm_game::chain::find_pools(snap, &img, vtable, 8, 0x1000);
        let mut text = format!("vtable {vtable:#x}\n");
        for p in &pools {
            text.push_str(&format!(
                "pool base {:#x} stride {:#x} hits {}\n",
                p.base, p.stride, p.hits
            ));
        }
        write_cache_file("pools", &text);
        crate::log_text(
            api,
            &format!(
                "scan pools: {} pool guesses for vtable {vtable:#x}",
                pools.len()
            ),
        );
        self.snaps.clear();
    }

    /// The position filter ([`mm_game::scan::position_survivors`]); the
    /// decision rules are in the log line: 0 survivors -> rerun with
    /// `position-wide`; 1-50 -> `chain`; more than 50 -> `position-4`.
    fn finish(&mut self, api: &MangroveMpApi) {
        let refs: Vec<&mm_game::scan::Snapshot> = self.snaps.iter().collect();
        let survivors = mm_game::scan::position_survivors(&refs, &rule_of(&self.mode));
        write_survivors(&self.mode, &survivors);
        let advice = match survivors.len() {
            0 => "none: rerun with scan=position-wide",
            1..=50 => "continue with scan=chain",
            _ => "too many: rerun with scan=position-4 (fourth walk)",
        };
        crate::log_text(
            api,
            &format!(
                "scan {}: {} survivors ({advice})",
                self.mode,
                survivors.len()
            ),
        );
        self.snaps.clear();
    }
}

/// Writes the survivors, with their values in every snapshot, to
/// `MM_SCAN_CACHE/<mode>-<time>.txt` (the step 5): one line per
/// survivor, `0xADDR x,y,z x,y,z ...`.
fn write_survivors(mode: &str, survivors: &[mm_game::scan::Survivor]) {
    let dir = mm_game::scan::cache_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("{mode}-{stamp}.txt"));
    let _ = std::fs::write(path, survivor_text(survivors));
}

/// A hex value from the environment (`0x` optional).
fn env_hex(key: &str) -> Option<u64> {
    let v = std::env::var(key).ok()?;
    u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()
}

/// The survivor addresses of `MM_SCAN_ADDRS` (a survivor file).
fn survivor_addrs() -> Vec<u64> {
    std::env::var("MM_SCAN_ADDRS")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse_addrs(&t))
        .unwrap_or_default()
}

/// The first token of every line as a hex address; other lines are skipped.
fn parse_addrs(text: &str) -> Vec<u64> {
    text.lines()
        .filter_map(|l| {
            let t = l.split_whitespace().next()?;
            u64::from_str_radix(t.trim_start_matches("0x"), 16).ok()
        })
        .collect()
}

/// One line of the chain file.
fn chain_line(addr: u64, c: &mm_game::chain::Chain) -> String {
    let offs: Vec<String> = c.offsets.iter().map(|o| format!("{o:#x}")).collect();
    format!(
        "{addr:#x} global_rva={:#x} offsets=[{}] pos_offset={:#x}\n",
        c.global_rva,
        offs.join(", "),
        c.pos_offset
    )
}

fn offsets_text(offsets: &[usize]) -> String {
    offsets
        .iter()
        .map(|o| format!("{o:#x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Writes `<cache>/<name>-<time>.txt`.
fn write_cache_file(name: &str, text: &str) {
    let dir = mm_game::scan::cache_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let _ = std::fs::write(dir.join(format!("{name}-{stamp}.txt")), text);
}

/// The survivor file's text.
fn survivor_text(survivors: &[mm_game::scan::Survivor]) -> String {
    let mut text = String::new();
    for s in survivors {
        text.push_str(&format!("{:#x}", s.addr));
        for v in &s.values {
            text.push_str(&format!(" {:.3},{:.3},{:.3}", v[0], v[1], v[2]));
        }
        text.push('\n');
    }
    text
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn known_modes_have_frames() {
        assert_eq!(frames_of("position"), Some(&[290, 299, 400, 690][..]));
        assert_eq!(frames_of("position-wide"), frames_of("position"));
        assert_eq!(
            frames_of("position-4"),
            Some(&[290, 299, 400, 690, 850][..])
        );
        assert_eq!(frames_of("nope"), None);
        assert_eq!(rule_of("position"), mm_game::scan::PositionRule::STANDARD);
        assert_eq!(
            rule_of("position-4-wide"),
            mm_game::scan::PositionRule::WIDE
        );
    }

    #[test]
    fn unknown_mode_is_inactive() {
        let hook = ScanHook::new("nope");
        assert!(!hook.active(), "an unknown mode must never snapshot");
        assert!(!hook.frames.contains(&290));
    }

    #[test]
    fn position_modes_are_active() {
        for mode in ["position", "position-wide", "position-4", "position-4-wide"] {
            assert!(ScanHook::new(mode).active(), "{mode}");
        }
    }

    #[test]
    fn t15_to_t17_modes_are_active() {
        assert_eq!(frames_of("chain"), Some(&[300][..]));
        assert_eq!(frames_of("pools"), Some(&[300][..]));
        assert_eq!(
            frames_of("locomotion").map(<[u64]>::len),
            Some(LOCO_STEPS.len())
        );
        for mode in ["chain", "pools", "locomotion"] {
            assert!(ScanHook::new(mode).active(), "{mode}");
        }
    }

    /// A survivor file (address first, values after) parses; junk
    /// lines are skipped.
    #[test]
    fn survivor_addresses_parse() {
        let text = "0x1000 1.000,2.000,3.000\nnot-hex 1\n\n0xdeadbeef\n";
        assert_eq!(parse_addrs(text), vec![0x1000, 0xdead_beef]);
    }

    #[test]
    fn chain_lines_are_readable() {
        let c = mm_game::chain::Chain {
            global_rva: 0x2040,
            offsets: vec![0x18, 0x8],
            pos_offset: 0x30,
        };
        assert_eq!(
            chain_line(0x1234, &c),
            "0x1234 global_rva=0x2040 offsets=[0x18, 0x8] pos_offset=0x30\n"
        );
        assert_eq!(offsets_text(&[4, 8]), "0x4 0x8");
    }

    /// The survivor file carries the values of every snapshot.
    #[test]
    fn survivor_text_has_the_values() {
        let s = mm_game::scan::Survivor {
            addr: 0x1234,
            values: vec![[1.0, 2.0, 3.0], [4.5, 5.0, 6.0]],
        };
        assert_eq!(
            survivor_text(&[s]),
            "0x1234 1.000,2.000,3.000 4.500,5.000,6.000\n"
        );
    }
}
