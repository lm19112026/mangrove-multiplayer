//! The natives helpers : instruction-boundary lengths and
//! rip-relative/near-branch counts for the code patcher, via `iced-x86`.
//!
//! Mangrove's `detour` copies the first `len` bytes of a function into a
//! trampoline; `len` must end on an instruction boundary, and rip-relative
//! instructions inside the copy are not relocated (the copy shifts their
//! target). [`detour_len`] walks the disassembly until at least `min`
//! bytes are covered; [`rip_relative_count`] says how many rip-relative
//! instructions the first `len` bytes hold, so a caller can pick a `len`
//! without any (or accept the skew).

use iced_x86::{Decoder, DecoderOptions};

/// The length of the first `>= min` bytes of `code` that ends on an
/// instruction boundary. `None` when a byte decodes invalid
/// or the code runs out first.
pub fn detour_len(code: &[u8], min: usize) -> Option<usize> {
    let mut decoder = Decoder::with_ip(64, code, 0, DecoderOptions::NONE);
    let mut total = 0usize;
    while total < min {
        let inst = decoder.decode();
        if inst.is_invalid() {
            return None;
        }
        let len = inst.len();
        if len == 0 {
            return None;
        }
        total += len;
    }
    Some(total)
}

/// How many of the first `len` bytes are rip-relative instructions (the
/// detour copy does not relocate them; see the module docs).
pub fn rip_relative_count(code: &[u8], len: usize) -> usize {
    let code = &code[..len.min(code.len())];
    let mut decoder = Decoder::with_ip(64, code, 0, DecoderOptions::NONE);
    let mut count = 0usize;
    loop {
        let inst = decoder.decode();
        if inst.is_invalid() || inst.len() == 0 {
            break;
        }
        // A rip-relative memory operand or a near branch (call/jmp/jcc):
        // both change meaning when the bytes move to the trampoline.
        if inst.is_ip_rel_memory_operand()
            || inst.is_call_near()
            || inst.is_jmp_short_or_near()
            || inst.is_jcc_short_or_near()
        {
            count += 1;
        }
        if decoder.position() >= code.len() {
            break;
        }
    }
    count
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// `push rbp; mov rbp, rsp; sub rsp, 0x20` = 1 + 3 + 4 = 8 bytes;
    /// `detour_len(code, 5)` must return the first boundary >= 5, which
    /// is 4 (after `push rbp; mov rbp, rsp`)? No: 4 < 5, so it must walk
    /// into the third instruction and return 8.
    #[test]
    fn detour_len_ends_on_a_boundary() {
        let code = [0x55u8, 0x48, 0x89, 0xE5, 0x48, 0x83, 0xEC, 0x20];
        assert_eq!(detour_len(&code, 5).as_ref(), Some(&8));
        assert_eq!(detour_len(&code, 4).as_ref(), Some(&4));
        assert_eq!(detour_len(&code, 1).as_ref(), Some(&1));
    }

    /// A truncated instruction (the last byte missing) fails the decode.
    #[test]
    fn detour_len_rejects_invalid() {
        let code = [0x48u8, 0x89];
        assert_eq!(detour_len(&code, 5), None);
    }

    /// `mov rax, [rip+0x10]` = 48 8B 05 10 00 00 00 is rip-relative;
    /// `xor eax, eax` is not.
    #[test]
    fn rip_relative_counts() {
        let mut code = vec![0x31u8, 0xC0]; // xor eax, eax
        code.extend_from_slice(&[0x48, 0x8B, 0x05, 0x10, 0x00, 0x00, 0x00]);
        code.extend_from_slice(&[0x48, 0x8B, 0x0D, 0x20, 0x00, 0x00, 0x00]);
        assert_eq!(rip_relative_count(&code, 2), 0);
        assert_eq!(rip_relative_count(&code, 9), 1);
        assert_eq!(rip_relative_count(&code, code.len()), 2);
    }

    /// A near call (`e8 rel32`) inside the copy counts too.
    #[test]
    fn near_branches_count() {
        let code = [0x48u8, 0x83, 0xEC, 0x28, 0xE8, 0x47, 0x09, 0x00, 0x00];
        assert_eq!(rip_relative_count(&code, 4), 0);
        assert_eq!(rip_relative_count(&code, code.len()), 1);
    }
}
