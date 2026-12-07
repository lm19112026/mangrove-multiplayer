//! The natives : the detour hook, the captured pairs, and the
//! native-call scaffolding.
//!
//! Step 2: when the args name `native_rva=<hex>`, [`detour_r`] patches
//! that RVA through the API table's v2 `detour`; the hook stores every
//! call's first two arguments as a (hash, handler) pair, and world frame
//! 1 writes the pairs to the cache directory (`natives-<time>.txt`,
//! outside the repo) and logs the count. >= 1,000 pairs confirms the
//! detour found the registration routine.
//!
//! Step 3: [`call_native`] builds the script-native context
//! ([`NativeCtx`]: return pointer, argument count, argument block) with
//! [`ARG_SLOTS`] slots, logs the call before making it (a crash names the
//! culprit), and runs it under `catch_unwind`. The caller decides when to
//! probe: only `MM_NATIVE_PROBE=1` runs the calls.

use std::sync::{Mutex, OnceLock};

use mangrove_mp_api::{MangroveMpApi, NativeCall, NativeCtx};

/// The argument slots one native call may pass.
pub type ArgSlots = [u64; 32];

/// The calls the hook captured: rcx, rdx, r8, r9 of each call.
/// Which two columns are (hash, handler) is itself one of the run's
/// answers, so all four are kept (columns 0 and 1 are the default).
static PAIRS: OnceLock<Mutex<Vec<[u64; 4]>>> = OnceLock::new();

fn pairs() -> &'static Mutex<Vec<[u64; 4]>> {
    PAIRS.get_or_init(|| Mutex::new(Vec::new()))
}

/// The hook over the detoured function: stores (arg0, arg1) — the
/// (hash, handler) pair — and returns 0; the thunk runs the original
/// after the hook anyway.
unsafe extern "C" fn native_hook(call: *const NativeCall) -> u64 {
    if call.is_null() {
        return 0;
    }
    // SAFETY: the thunk owns the NativeCall for the call's duration.
    let call = unsafe { *call };
    if let Ok(mut pairs) = pairs().lock() {
        pairs.push(call.args);
    }
    0
}

/// The (rcx, rdx) pairs captured so far (tests and the frame-1 count).
pub fn captured_pairs() -> Vec<(u64, u64)> {
    captured_calls().iter().map(|a| (a[0], a[1])).collect()
}

/// All four argument registers of every captured call.
pub fn captured_calls() -> Vec<[u64; 4]> {
    pairs().lock().map_or(Vec::new(), |g| g.clone())
}

/// Drops the captured pairs (a re-init starts clean).
pub fn clear_pairs() {
    if let Ok(mut pairs) = pairs().lock() {
        pairs.clear();
    }
}

/// Detours `rva` through the API table; returns the trampoline
/// address, 0 when the table is older than v2 (no `detour` field: its
/// `size` is below this struct's), the site did not match, or the
/// patcher ran out of pool.
pub fn detour_r(api: &MangroveMpApi, rva: u32, expect: &[u8], len: usize) -> u64 {
    if api.version < 2 || api.size < std::mem::size_of::<MangroveMpApi>() as u32 {
        log_text(
            api,
            &format!("native_rva={rva:#x}: the API table is v{}", api.version),
        );
        return 0;
    }
    // SAFETY: `expect`/`len` describe the site's bytes; `native_hook` is
    // a plain `extern "C"` fn of the table's hook shape.
    unsafe { (api.detour)(rva, expect.as_ptr(), len, native_hook) }
}

/// Calls the native at `fn_ptr` with `slots[..argc]`: builds the
/// context and runs the call under `catch_unwind`. Returns the native's
/// return value (rax), or `None` when the call panicked.
///
/// # Safety
/// `fn_ptr` must be a native's address (read from the pair table); the
/// native takes the context pointer and returns u64.
pub unsafe fn call_native(fn_ptr: u64, argc: u32, slots: &ArgSlots) -> Option<u64> {
    // SAFETY: forwarded contract.
    unsafe { call_native_ret(fn_ptr, argc, slots) }.map(|(rax, _)| rax)
}

/// Like [`call_native`], but also returns the value the native wrote to
/// `ctx.ret` (a native may answer through either; the probe records
/// both, step 3's question is which layout the real natives use).
///
/// # Safety
/// Same contract as [`call_native`].
pub unsafe fn call_native_ret(fn_ptr: u64, argc: u32, slots: &ArgSlots) -> Option<(u64, u64)> {
    let mut ret: u64 = 0;
    let ctx = NativeCtx {
        ret: &mut ret as *mut u64,
        argc,
        args: slots.as_ptr(),
    };
    let out = std::panic::catch_unwind(|| {
        // SAFETY: the native is an `unsafe extern "C" fn` of exactly this
        // shape; function pointers are word-sized on every target.
        let f: unsafe extern "C" fn(*const NativeCtx) -> u64 =
            unsafe { std::mem::transmute(fn_ptr) };
        // SAFETY: `fn_ptr` is a native's address per the contract; the
        // ctx outlives the call (it lives in this frame).
        unsafe { f(&ctx) }
    });
    out.ok().map(|rax| (rax, ret))
}

/// The absolute address of a native: the TOML stores RVAs, the process
/// loads the image at `image_base`.
pub fn native_addr(image_base: u64, rva: u64) -> u64 {
    image_base.wrapping_add(rva)
}

/// World frame 1: write the captured pairs to
/// `<cache>/natives-<time>.txt` and log the count; >= 1,000 confirms the
/// detour found the registration routine.
pub fn dump_pairs(api: &MangroveMpApi) {
    let count = captured_calls().len();
    let dir = mm_game::scan::cache_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        log_text(
            api,
            &format!("natives: {count} pairs, but {dir:?} is not writable"),
        );
        return;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("natives-{stamp}.txt"));
    let mut out = String::with_capacity(count * 48);
    // One line per call: rcx rdx r8 r9 (the run reads which two columns
    // are the hash and the handler; the first line names the columns).
    out.push_str("# rcx rdx r8 r9\n");
    for a in &captured_calls() {
        out.push_str(&format!(
            "{:#x} {:#x} {:#x} {:#x}\n",
            a[0], a[1], a[2], a[3]
        ));
    }
    match std::fs::write(&path, out) {
        Ok(()) => log_text(
            api,
            &format!(
                "natives: {count} (hash, handler) pairs to {}",
                path.display()
            ),
        ),
        Err(e) => log_text(api, &format!("natives: write {}: {e}", path.display())),
    }
}

fn log_text(api: &MangroveMpApi, text: &str) {
    crate::log_text(api, text);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// The hook stores the first two arguments as a pair; a null call is
    /// ignored.
    #[test]
    fn hook_stores_pairs() {
        clear_pairs();
        let call = NativeCall {
            site: 0x1400_0000,
            args: [0xAA, 0xBB, 0, 0],
        };
        let ret = unsafe { native_hook(&call) };
        assert_eq!(ret, 0);
        assert_eq!(captured_pairs(), vec![(0xAA, 0xBB)]);
        assert_eq!(captured_calls(), vec![[0xAA, 0xBB, 0, 0]]);
        unsafe { native_hook(std::ptr::null()) };
        assert_eq!(captured_pairs().len(), 1);
        clear_pairs();
        assert!(captured_pairs().is_empty());
    }

    /// The TOML's RVA becomes an absolute address.
    #[test]
    fn rva_becomes_an_absolute_address() {
        assert_eq!(native_addr(0x1_4000_0000, 0x4d9_dab0), 0x1_44d9_dab0);
    }

    /// `call_native` runs the call under `catch_unwind`: a panicking
    /// native yields `None`, a normal one its return value. The test fns
    /// are plain `fn` (Rust ABI): a panic inside an `extern "C"` fn
    /// aborts instead of unwinding, and the point is the catch.
    #[test]
    fn call_native_survives_a_panic() {
        fn good(_ctx: *const NativeCtx) -> u64 {
            7
        }
        fn bad(_ctx: *const NativeCtx) -> u64 {
            panic!("probe crash");
        }
        let slots = [0u64; 32];
        let good_ptr = good as *const ();
        let v = unsafe { call_native(good_ptr as u64, 0, &slots) };
        assert_eq!(v, Some(7));
        // The panic is caught; silence its hook print.
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let bad_ptr = bad as *const ();
        let v = unsafe { call_native(bad_ptr as u64, 0, &slots) };
        std::panic::set_hook(prev);
        assert_eq!(v, None);
    }
}
