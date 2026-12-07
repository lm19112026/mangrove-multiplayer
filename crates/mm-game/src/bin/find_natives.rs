//! `find-natives <path to the game executable>`: the
//! static PE scan that looks for the game's native registration routine.
//!
//! The rule: find every `call rel32` (`E8 xx xx xx xx`) in `.text`;
//! a target with >= 1,000 call sites whose sites look "prepared" (an
//! argument load plus a `.text`-targeting `lea r?, [rip+rel32]` within the
//! 24 bytes before the call) is the registration routine R.
//!
//! Some builds load the arguments with `mov r64, [mem]` (`48 8B`) instead of
//! immediates (`mov rcx/rdx, imm64` `48 B9`/`48 BA` + `lea 48 8D 15`/`48 8D 0D`),
//! so the literal rule may match nothing. The tool therefore prints several
//! signals and lets a person choose:
//!
//! 1. the literal rule's ranked targets (expected: none),
//! 2. the widened rule's ranked targets (argument load = imm64 **or**
//!    `48 8B`, any rip-relative `lea` whose target lies in `.text`),
//! 3. the (hash, handler) pair table in `.data`: 16-byte slots whose
//!    second qword points into `.text` and whose first is a small value
//!    (the ">= 1,000 pairs" runtime check, counted statically),
//! 4. the top call-site targets as context.
//!
//! Step 1 stores nothing but the chosen R's RVA and its first 16 bytes as
//! a signature; the tool prints both for whichever target a person picks.

use mangrove_pe::ImageInfo;

/// A `call rel32` site: the call instruction's file offset and target RVA.
#[derive(Clone, Copy, Debug)]
struct CallSite {
    /// File offset of the `E8` byte.
    off: u32,
    /// RVA of the call target.
    target: u32,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(path) = args.get(1) else {
        eprintln!("usage: find-natives <path to the game executable>");
        std::process::exit(2);
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("read {path}: {e}");
            std::process::exit(1);
        }
    };
    let image = match ImageInfo::parse(&bytes) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("parse {path}: {e}");
            std::process::exit(1);
        }
    };
    let Some(text) = image.sections.iter().find(|s| s.name == ".text") else {
        eprintln!("no .text section");
        std::process::exit(1);
    };
    let start = text.file_offset as usize;
    let end = start + text.file_size as usize;
    let text_bytes = &bytes[start.min(bytes.len())..end.min(bytes.len())];

    let text_end = text.rva + text.virtual_size;

    // 1. Every `call rel32` in `.text`; the target is the next
    // instruction plus the rel32 (x86-64 RIP-relative).
    let mut calls: Vec<CallSite> = Vec::new();
    let mut targets: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    let mut i = 0usize;
    while i + 5 <= text_bytes.len() {
        if text_bytes[i] != 0xE8 {
            i += 1;
            continue;
        }
        let rel = i32::from_ne_bytes([
            text_bytes[i + 1],
            text_bytes[i + 2],
            text_bytes[i + 3],
            text_bytes[i + 4],
        ]);
        let call_rva = text.rva + i as u32;
        let target = (call_rva as i64 + 5 + rel as i64) as u32;
        *targets.entry(target).or_default() += 1;
        calls.push(CallSite {
            off: start as u32 + i as u32,
            target,
        });
        i += 5;
    }
    println!(
        "{} call sites, {} distinct targets",
        calls.len(),
        targets.len()
    );

    // 2. Rank the targets with >= 1,000 sites by their prepared sites,
    // under both the literal and the widened prepared rule.
    let mut big: Vec<(u32, usize)> = targets
        .iter()
        .filter(|&(_, n)| *n >= 1000)
        .map(|(&t, &n)| (t, n))
        .collect();
    big.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut literal: Vec<(u32, usize, usize)> = Vec::new();
    let mut widened: Vec<(u32, usize, usize)> = Vec::new();
    for &(target, sites) in &big {
        let mut lit = 0usize;
        let mut wide = 0usize;
        for call in &calls {
            if call.target != target {
                continue;
            }
            let Some(base) = call.off.checked_sub(24) else {
                continue;
            };
            let Some(site) = (base as usize).checked_sub(start) else {
                continue;
            };
            if site + 24 > text_bytes.len() {
                continue;
            }
            let window = &text_bytes[site..site + 24];
            let window_rva = text.rva + site as u32;
            if has_arg_and_lea(window, text.rva, text_end, window_rva, false) {
                lit += 1;
            }
            if has_arg_and_lea(window, text.rva, text_end, window_rva, true) {
                wide += 1;
            }
        }
        if lit >= 1000 {
            literal.push((target, sites, lit));
        }
        if wide >= 1000 {
            widened.push((target, sites, wide));
        }
    }

    println!(
        "\n--- literal rule ({} targets with >= 1000 prepared sites) ---",
        literal.len()
    );
    for (target, sites, prepared) in &literal {
        println!("  rva {target:#x}: {sites} calls, {prepared} prepared");
    }
    if literal.is_empty() {
        println!("  (none: the 48 B9/BA + 48 8D 15/0D pair matches no site in this image)");
    }

    println!("\n--- widened rule (argument = imm64 or 48 8B, any rip lea into .text) ---");
    let mut wide_top: Vec<(u32, usize)> = big
        .iter()
        .map(|&(target, _sites)| {
            let prepared = calls
                .iter()
                .filter(|c| c.target == target)
                .filter(|c| {
                    let Some(base) = c.off.checked_sub(24) else {
                        return false;
                    };
                    let Some(site) = (base as usize).checked_sub(start) else {
                        return false;
                    };
                    site + 24 <= text_bytes.len()
                        && has_arg_and_lea(
                            &text_bytes[site..site + 24],
                            text.rva,
                            text_end,
                            text.rva + site as u32,
                            true,
                        )
                })
                .count();
            (target, prepared)
        })
        .filter(|&(_, p)| p > 0)
        .collect();
    wide_top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    for (target, prepared) in wide_top.iter().take(10) {
        let sites = targets[target];
        println!("  rva {target:#x}: {sites} calls, {prepared} prepared");
    }
    for &(target, _, _) in widened.iter().take(3) {
        println!("  (widened >= 1000: rva {target:#x})");
    }

    // 3. The (hash, handler) pair table in `.data`: 16-byte slots whose
    // second qword is an ABSOLUTE pointer into `.text` (the file stores
    // image_base + rva for pointers) and whose first is a non-zero hash.
    // `legacy` is the earlier (wrong) test that compared the pointer
    // against an RVA; it is kept only so the two numbers can be compared.
    if let Some(data) = image.sections.iter().find(|s| s.name == ".data") {
        let abs_lo = image.image_base + text.rva as u64;
        let abs_hi = image.image_base + text_end as u64;
        let (mut pairs, mut legacy) = (0usize, 0usize);
        // Contiguous runs of qualifying slots: (first slot's rva, slots).
        let mut runs: Vec<(u32, usize)> = Vec::new();
        let mut run: Option<(u32, usize)> = None;
        let mut i = data.file_offset as usize;
        let d_end = (i + data.file_size as usize).min(bytes.len());
        while i + 16 <= d_end {
            let h = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap_or([0; 8]));
            let f = u64::from_ne_bytes(bytes[i + 8..i + 16].try_into().unwrap_or([0; 8]));
            if (text.rva as u64..text_end as u64).contains(&f) && h < (1u64 << 40) {
                legacy += 1;
            }
            if (abs_lo..abs_hi).contains(&f) && h != 0 {
                pairs += 1;
                let rva = data.rva + (i - data.file_offset as usize) as u32;
                run = Some(match run {
                    Some((start, n)) => (start, n + 1),
                    None => (rva, 1),
                });
            } else if let Some(r) = run.take() {
                runs.push(r);
            }
            i += 16;
        }
        if let Some(r) = run.take() {
            runs.push(r);
        }
        println!("\n--- .data pair table ---");
        println!("  {pairs} (hash != 0, absolute handler pointer into .text) 16-byte slots");
        println!("  ({legacy} by the earlier RVA-compare test, for comparison)");
        runs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        for (rva, n) in runs.iter().filter(|r| r.1 >= 16).take(8) {
            println!("  run: rva {rva:#x}, {n} slots");
        }
    }

    // 3b. The hash signal: a registrar receives a different 64-bit hash
    // at every call, loaded as `mov r64, imm64` (REX.W B8..BF, or 49 B8..BF
    // for r8-r15) shortly before the call. Rank every target with >= 200
    // sites by the number of DISTINCT immediates >= 2^32 in the 24 bytes
    // before its sites. This does not depend on the argument being rcx/rdx
    // or on a lea.
    let hash_top: Vec<u32> = {
        let mut per_target: std::collections::HashMap<
            u32,
            (usize, std::collections::HashSet<u64>),
        > = std::collections::HashMap::new();
        for call in &calls {
            if targets[&call.target] < 200 {
                continue;
            }
            let Some(site) = (call.off as usize).checked_sub(start) else {
                continue;
            };
            let from = site.saturating_sub(24);
            let window = &text_bytes[from..site.min(text_bytes.len())];
            for k in 0..window.len().saturating_sub(9) {
                if matches!(window[k], 0x48 | 0x49) && (0xB8..=0xBF).contains(&window[k + 1]) {
                    let imm =
                        u64::from_ne_bytes(window[k + 2..k + 10].try_into().unwrap_or([0; 8]));
                    if imm >= (1u64 << 32) {
                        let e = per_target.entry(call.target).or_default();
                        e.0 += 1;
                        e.1.insert(imm);
                    }
                }
            }
        }
        let mut ranked: Vec<(u32, usize, usize)> = per_target
            .into_iter()
            .map(|(t, (sites, set))| (t, sites, set.len()))
            .collect();
        ranked.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        println!("\n--- hash signal (distinct imm64 >= 2^32 before the call) ---");
        for (t, sites, distinct) in ranked.iter().take(10) {
            println!(
                "  rva {t:#x}: {} calls, {sites} imm64 loads, {distinct} distinct",
                targets[t]
            );
        }
        if ranked.is_empty() {
            println!("  (no target with >= 200 sites loads 64-bit immediates)");
        }
        ranked.iter().take(3).map(|r| r.0).collect()
    };

    // 4. Context: the top call-site targets.
    println!("\n--- top call-site targets ---");
    let mut top: Vec<(u32, usize)> = targets.iter().map(|(&t, &n)| (t, n)).collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    for (target, sites) in top.iter().take(8) {
        println!("  rva {target:#x}: {sites} calls");
    }

    // R's signature: the first 16 bytes of each candidate worth storing
    // (the literal winner, the widened winner, and the widened top 3).
    let mut sig_targets: Vec<u32> = literal.iter().map(|&(t, _, _)| t).take(1).collect();
    sig_targets.extend(widened.iter().map(|&(t, _, _)| t).take(1));
    sig_targets.extend(wide_top.iter().map(|&(t, _)| t).take(3));
    sig_targets.extend(hash_top);
    for target in sig_targets {
        if let Some(file_off) = image.rva_to_file_offset(target) {
            let o = file_off as usize;
            if o + 16 <= bytes.len() {
                let sig: Vec<String> = bytes[o..o + 16]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                println!(
                    "candidate rva {target:#x} first 16 bytes: {}",
                    sig.join(" ")
                );
            }
            // What a detour of this target would copy: the
            // first >= 5 bytes ending on an instruction boundary, and the
            // rip-relative count inside (the copy does not relocate them).
            let code_end = (o + 64).min(bytes.len());
            if let Some(len) = mm_game::natives::detour_len(&bytes[o..code_end], 5) {
                let rips = mm_game::natives::rip_relative_count(&bytes[o..code_end], len);
                println!(
                    "candidate rva {target:#x}: detour_len(5) = {len} bytes, \
                     {rips} rip-relative inside"
                );
                // The MANGROVE_MP args for a detour run on this candidate.
                let expect: Vec<String> = bytes[o..o + len]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                println!(
                    "candidate args: native_rva={target:x};native_len={len};native_expect={}{}",
                    expect.join(" "),
                    if rips > 0 {
                        "   (UNSAFE: rip-relative in the copy)"
                    } else {
                        ""
                    }
                );
            }
        }
    }
}

/// True when the 24 bytes before a call carry both an argument load and
/// `lea r?, [rip+rel32]` (`48 8D` + modrm with mod 00, rm 101) whose
/// target lies in `.text`.
///
/// `widened` picks the argument-load form: `false` is the literal
/// `mov rcx/rdx, imm64` (`48 B9`/`48 BA`); `true` accepts any
/// `mov r64, imm64` (`48 B8..BF`) or `mov r64, [mem]` (`48 8B`).
fn has_arg_and_lea(
    window: &[u8],
    text_rva: u32,
    text_end_rva: u32,
    window_rva: u32,
    widened: bool,
) -> bool {
    let mut has_arg = false;
    let mut has_lea = false;
    let mut i = 0usize;
    while i + 2 <= window.len() {
        if window[i] == 0x48 {
            if (0xB9..=0xBA).contains(&window[i + 1]) {
                // Literal: mov rcx/rdx, imm64.
                has_arg = true;
            } else if widened && ((0xB8..=0xBF).contains(&window[i + 1]) || window[i + 1] == 0x8B) {
                // Widened: any mov r64, imm64 or mov r64, [mem].
                has_arg = true;
            }
        }
        // lea r?, [rip+rel32]: 48 8D + modrm (mod 00, rm 101) + 4 bytes;
        // the target is the next instruction plus the rel32.
        if window[i] == 0x48 && window[i + 1] == 0x8D && i + 7 <= window.len() {
            let modrm = window[i + 2];
            if (modrm & 0xC7) == 0x05 {
                let rel = i32::from_ne_bytes([
                    window[i + 3],
                    window[i + 4],
                    window[i + 5],
                    window[i + 6],
                ]);
                // RVA arithmetic: the window's RVA, not its file offset
                // (the two differ by the section's raw-to-virtual shift).
                let next = window_rva + i as u32 + 7;
                let target = (next as i64 + rel as i64) as u32;
                if (text_rva..text_end_rva).contains(&target) {
                    has_lea = true;
                }
            }
        }
        i += 1;
    }
    has_arg && has_lea
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// The 24-byte window of a prepared call: both patterns present
    /// (literal rule).
    #[test]
    fn prepared_window_matches() {
        let mut window = vec![0x90u8; 24];
        // mov rcx, imm64 at 0: 48 B9 + 8 bytes.
        window[0] = 0x48;
        window[1] = 0xB9;
        // lea rdx, [rip+rel32] at 10: 48 8D 15 + 4 bytes; target = next
        // instruction (file offset 17) + rel32; any positive rel puts it
        // somewhere >= the .text rva.
        window[10] = 0x48;
        window[11] = 0x8D;
        window[12] = 0x15;
        let rel: i32 = 0x100;
        window[13..17].copy_from_slice(&rel.to_ne_bytes());
        assert!(has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, false));
        assert!(has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, true));
    }

    /// A window with only the argument load: no match.
    #[test]
    fn arg_only_window_fails() {
        let mut window = vec![0x90u8; 24];
        window[0] = 0x48;
        window[1] = 0xB9;
        assert!(!has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, false));
        assert!(!has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, true));
    }

    /// A lea whose target lies outside `.text` does not count.
    #[test]
    fn lea_outside_text_fails() {
        let mut window = vec![0x90u8; 24];
        window[0] = 0x48;
        window[1] = 0xB9;
        window[10] = 0x48;
        window[11] = 0x8D;
        window[12] = 0x15;
        // Window RVA 0x2000, next = 0x2011; +0x100000 leaves .text.
        window[13..17].copy_from_slice(&0x0010_0000i32.to_ne_bytes());
        assert!(!has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, false));
        // And a target inside .text (rel 0x100 -> 0x2111) matches.
        window[13..17].copy_from_slice(&0x100i32.to_ne_bytes());
        assert!(has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, false));
    }

    /// A window with only the lea: no match.
    #[test]
    fn lea_only_window_fails() {
        let mut window = vec![0x90u8; 24];
        window[4] = 0x48;
        window[5] = 0x8D;
        window[6] = 0x0D;
        assert!(!has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, false));
        assert!(!has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, true));
    }

    /// The widened rule accepts `48 8B` (mov from memory) where the
    /// literal rule does not; both accept `48 B9`.
    #[test]
    fn widened_accepts_mem_load() {
        let mut window = vec![0x90u8; 24];
        window[0] = 0x48;
        window[1] = 0x8B;
        window[10] = 0x48;
        window[11] = 0x8D;
        window[12] = 0x0D;
        window[13..17].copy_from_slice(&0x100i32.to_ne_bytes());
        assert!(!has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, false));
        assert!(has_arg_and_lea(&window, 0x1000, 0x9000, 0x2000, true));
    }
}
