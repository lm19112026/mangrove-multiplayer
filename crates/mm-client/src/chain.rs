//! The position chain: the scan finds the local player's
//! position address; once, this module holds it.
//!
//! scan writes the survivors to the cache directory; turns one
//! of them into a stable chain and the TOML. Until the chain exists
//! ([`set_position_addr`] has not run with a real address),
//! [`position_addr`] is `None` and the client sends no local player.
//!
//! The address is process-wide state (the client is one per process), so
//! it lives in a `OnceLock`-like static; a re-init clears it.

use std::sync::atomic::{AtomicU64, Ordering};

/// The chain's position address (absolute, title space); 0 = none.
static POSITION_ADDR: AtomicU64 = AtomicU64::new(0);

/// The driven vehicle's position address; 0 = none until a scan finds
/// the vehicle pool's position field.
static VEHICLE_POS_ADDR: AtomicU64 = AtomicU64::new(0);

/// The position chain of the build TOML (`[player_pos]`, ): the
/// global's RVA, the offsets applied after the pointer, the position's
/// offset in the final object. Followed through the API table's `read`
/// every frame (the pointers move between runs, the RVA does not).
static CHAIN: std::sync::Mutex<Option<mm_game::chain::Chain>> = std::sync::Mutex::new(None);

/// Parses the `[player_pos]` section: `global_rva = 0x..`,
/// `offsets = [0x.., 0x..]`, `pos_offset = 0x..`. `None` when the section
/// or the RVA is missing.
pub fn parse_player_pos(text: &str) -> Option<mm_game::chain::Chain> {
    let num = |v: &str| {
        let v = v.trim().trim_end_matches(',');
        match v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
            Some(h) => u64::from_str_radix(h, 16).ok(),
            None => v.parse().ok(),
        }
    };
    let mut in_section = false;
    let (mut global, mut pos, mut offsets) = (None, 0u64, Vec::new());
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_section = sec.trim() == "player_pos";
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "global_rva" => global = num(value),
            "pos_offset" => pos = num(value).unwrap_or(0),
            "offsets" => {
                let inner = value.trim().trim_start_matches('[').trim_end_matches(']');
                offsets = inner.split(',').filter_map(|p| num(p.trim())).collect();
            }
            _ => {}
        }
    }
    Some(mm_game::chain::Chain {
        global_rva: u32::try_from(global?).ok()?,
        offsets,
        pos_offset: pos,
    })
}

/// Loads the chain from the build TOML (`mm_init`); a missing file or
/// section leaves the chain unset.
pub fn load_chain_from_env() -> bool {
    let chain = crate::proxies::toml_path_from_env()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| parse_player_pos(&t));
    let found = chain.is_some();
    if let Ok(mut slot) = CHAIN.lock() {
        *slot = chain;
    }
    found
}

/// The position address: the TOML chain followed through `api.read`, else
/// the address [`set_position_addr`] holds (the tests, the scan runs).
pub fn resolve_position(api: &mangrove_mp_api::MangroveMpApi) -> Option<u64> {
    let chain = CHAIN.lock().ok().and_then(|g| g.clone());
    match chain {
        Some(c) => {
            let read = |addr: u64| {
                let mut b = [0u8; 8];
                (api.read)(addr, b.as_mut_ptr(), 8).then(|| u64::from_ne_bytes(b))
            };
            c.follow((api.image_base)(), &read)
        }
        None => position_addr(),
    }
}

/// Sets the position address found by the scan. chain
/// builder calls it; until then nothing does (the warnings are the
/// task's own TODO markers).
#[allow(dead_code)]
pub fn set_position_addr(addr: u64) {
    POSITION_ADDR.store(addr, Ordering::Relaxed);
}

/// The position address, or `None` before the chain exists.
pub fn position_addr() -> Option<u64> {
    match POSITION_ADDR.load(Ordering::Relaxed) {
        0 => None,
        addr => Some(addr),
    }
}

/// Sets the vehicle's position address found by the scan.
#[allow(dead_code)]
pub fn set_vehicle_pos_addr(addr: u64) {
    VEHICLE_POS_ADDR.store(addr, Ordering::Relaxed);
}

/// The vehicle's position address, or `None` before finds it.
pub fn vehicle_pos_addr() -> Option<u64> {
    match VEHICLE_POS_ADDR.load(Ordering::Relaxed) {
        0 => None,
        addr => Some(addr),
    }
}

/// Clears the chain (a re-init or `mm_shutdown`); calls it.
#[allow(dead_code)]
pub fn clear() {
    if let Ok(mut slot) = CHAIN.lock() {
        *slot = None;
    }
    POSITION_ADDR.store(0, Ordering::Relaxed);
    VEHICLE_POS_ADDR.store(0, Ordering::Relaxed);
}

/// Serialises the tests that touch the statics above (they are
/// process-wide; without the lock the tests race each other).
#[cfg(test)]
pub(crate) static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn empty_until_set() {
        let _guard = LOCK.lock().unwrap();
        clear();
        assert_eq!(position_addr(), None);
        set_position_addr(0x1400_0000);
        assert_eq!(position_addr(), Some(0x1400_0000));
        clear();
        assert_eq!(position_addr(), None);
    }

    /// the vehicle address starts at `None` and survives the
    /// position chain's lifecycle.
    #[test]
    fn vehicle_addr_is_independent() {
        let _guard = LOCK.lock().unwrap();
        clear();
        assert_eq!(vehicle_pos_addr(), None);
        set_vehicle_pos_addr(0x1600_0000);
        set_position_addr(0x1400_0000);
        assert_eq!(vehicle_pos_addr(), Some(0x1600_0000));
        assert_eq!(position_addr(), Some(0x1400_0000));
        clear();
        assert_eq!(vehicle_pos_addr(), None);
        assert_eq!(position_addr(), None);
    }

    /// The `[player_pos]` section parses; a missing section or RVA gives
    /// `None`.
    #[test]
    fn player_pos_section_parses() {
        let text = "[build]\nexe_blake3 = \"x\"\n\n[player_pos]\nkind = \"chain\"\nglobal_rva = 0x2040\noffsets = [0x18, 0x8]  # two levels\npos_offset = 0x30\n\n[natives]\ncreate_ped = 0x1\n";
        let c = parse_player_pos(text).unwrap();
        assert_eq!(c.global_rva, 0x2040);
        assert_eq!(c.offsets, vec![0x18, 0x8]);
        assert_eq!(c.pos_offset, 0x30);
        assert!(parse_player_pos("[natives]\nglobal_rva = 0x1\n").is_none());
        assert!(parse_player_pos("[player_pos]\npos_offset = 4\n").is_none());
        // No offsets: a direct chain.
        let direct =
            parse_player_pos("[player_pos]\nglobal_rva = 16\npos_offset = 0x20\n").unwrap();
        assert!(direct.offsets.is_empty());
    }
}
