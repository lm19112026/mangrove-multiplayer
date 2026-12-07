#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The console sink must never stall the game's tick: `mm_tick` costs the
//! same with an unreachable console as without one. One test (the sink is
//! process-wide, so it runs in its own process: this file).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use mangrove_mp_api::{API_VERSION, MangroveMpApi, MmHookFn, MpPad};
use mm_client::{OK, mm_init, mm_shutdown, mm_tick};

static OVERLAY: OnceLock<Mutex<String>> = OnceLock::new();

fn overlay() -> std::sync::MutexGuard<'static, String> {
    OVERLAY
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
        .unwrap()
}

fn api_table() -> MangroveMpApi {
    MangroveMpApi {
        version: API_VERSION,
        size: std::mem::size_of::<MangroveMpApi>() as u32,
        image_base,
        read,
        write,
        world_frame,
        set_pad,
        overlay_text,
        log,
        detour,
    }
}

unsafe extern "C" fn detour(
    _rva: u32,
    _expected: *const u8,
    _expected_len: usize,
    _hook: MmHookFn,
) -> u64 {
    0
}

extern "C" fn image_base() -> u64 {
    0x1400_0000
}
extern "C" fn read(_addr: u64, _out: *mut u8, _len: usize) -> bool {
    true
}
extern "C" fn write(_addr: u64, _data: *const u8, _len: usize) -> bool {
    true
}
extern "C" fn world_frame() -> u64 {
    0
}
extern "C" fn set_pad(_pad: *const MpPad, _active: bool) {}
extern "C" fn overlay_text(text: *const u8, len: usize) {
    let s = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    *overlay() = s.into_owned();
}
extern "C" fn log(_text: *const u8, _len: usize) {}

/// Per-call durations of `n` ticks, sorted.
fn run_ticks(n: u64, first_frame: u64) -> Vec<Duration> {
    let mut d = Vec::with_capacity(n as usize);
    for i in 0..n {
        let t = Instant::now();
        unsafe { mm_tick(first_frame + i) };
        d.push(t.elapsed());
    }
    d.sort();
    d
}

#[test]
fn unreachable_console_does_not_slow_mm_tick() {
    let api = api_table();
    // Phase A: no console.
    let args = b"name=nostall;server=127.0.0.1:39";
    assert_eq!(unsafe { mm_init(&api, args.as_ptr(), args.len()) }, OK);
    run_ticks(300, 0); // warm up
    let a = run_ticks(3000, 1000);
    unsafe { mm_shutdown() };

    // Phase B: a console that never answers (a blackhole address: the
    // worker's connect times out; refused ports are the easy case).
    for addr in ["10.255.255.1:30199", "127.0.0.1:1"] {
        let args = format!("name=nostall;server=127.0.0.1:39;console={addr}");
        assert_eq!(unsafe { mm_init(&api, args.as_ptr(), args.len()) }, OK);
        assert!(mm_log::global().is_some(), "the sink is installed");
        run_ticks(300, 0);
        let b = run_ticks(3000, 5000);
        let (med_a, med_b) = (a[a.len() / 2], b[b.len() / 2]);
        let (p99_a, p99_b) = (a[a.len() * 99 / 100], b[b.len() * 99 / 100]);
        eprintln!(
            "{addr}: median {med_a:?} -> {med_b:?}, p99 {p99_a:?} -> {p99_b:?}, max {:?}",
            b[b.len() - 1]
        );
        // Medians stay within noise; a blocked connect would cost >= 300 ms
        // per call, so the p99 bound (5 ms slack for a loaded machine) catches it.
        assert!(
            med_b <= med_a * 3 + Duration::from_micros(200),
            "median {med_a:?} -> {med_b:?}"
        );
        assert!(
            p99_b <= p99_a + Duration::from_millis(5),
            "p99 {p99_a:?} -> {p99_b:?}"
        );
        unsafe { mm_shutdown() };
    }
    // Flooding the sink (queue bound 4096) stays cheap and drops oldest.
    let sink = mm_log::global().unwrap();
    let t = Instant::now();
    for i in 0..100_000 {
        sink.log(mm_log::Level::Info, "flood", &format!("line {i}"));
    }
    let el = t.elapsed();
    let st = sink.stats();
    assert!(st.queued <= mm_log::DEFAULT_QUEUE, "{st:?}");
    assert!(
        st.dropped >= 100_000 - mm_log::DEFAULT_QUEUE as u64,
        "{st:?}"
    );
    assert!(el < Duration::from_secs(5), "100k sends took {el:?}");
    drop(overlay());
}
