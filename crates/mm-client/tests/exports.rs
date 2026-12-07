#![allow(clippy::unwrap_used, clippy::expect_used)]

//! integration test: the exported entry points drive a real
//! [`mm_server`] and 3 bots. The overlay must reach
//! `MM connected, rtt X ms, players 4` — the same text the Mangrove run
//! shows (the run itself is the Done-when for the morning).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use mangrove_mp_api::{API_VERSION, MangroveMpApi, MmHookFn, MpPad};
use mm_client::{OK, mm_init, mm_shutdown, mm_tick};

static LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
static OVERLAY: OnceLock<Mutex<String>> = OnceLock::new();
/// The exports share one process-wide state; the tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn logs() -> std::sync::MutexGuard<'static, Vec<String>> {
    LOGS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap()
}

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
extern "C" fn log(text: *const u8, len: usize) {
    let s = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    logs().push(s.into_owned());
}

#[test]
fn overlay_reaches_connected_with_bots() {
    let _serial = serial();
    let srv = mm_server::spawn(mm_server::ServerConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        max_clients: 80,
        radius_m: 400.0,
    })
    .unwrap();
    let bots = mm_bot::run_bots(mm_bot::BotConfig {
        server: srv.addr,
        count: 3,
        route: mm_bot::Route::Circle { radius_m: 20.0 },
        profile: None,
        overrides: Vec::new(),
        record_player: false,
    });

    *overlay() = String::new();
    logs().clear();
    let api = api_table();
    let args = format!("server={};name=unittester", srv.addr);
    let code = unsafe { mm_init(&api, args.as_ptr(), args.len()) };
    assert_eq!(code, OK);

    let mut text = String::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut frame: u64 = 0;
    while Instant::now() < deadline {
        unsafe { mm_tick(frame) };
        frame += 1;
        text = overlay().clone();
        if text.contains("MM connected") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(text.contains("MM connected"), "overlay was {text:?}");
    assert!(text.contains("rtt"), "overlay was {text:?}");
    assert!(
        text.contains("players 4"),
        "3 bots plus ourselves must count as 4, overlay was {text:?}"
    );

    unsafe { mm_shutdown() };
    bots.stop();
    srv.stop();
}

#[test]
fn reinit_after_shutdown_works() {
    let _serial = serial();
    let api = api_table();

    let args = "name=first";
    assert_eq!(
        unsafe { mm_init(&api, args.as_ptr(), args.len()) },
        OK,
        "no server key is a valid idle start"
    );
    unsafe { mm_tick(0) };
    assert!(overlay().contains("no server"));
    unsafe { mm_shutdown() };

    // Second init in the same process: the state replaced, the overlay
    // written again, shutdown still clean.
    let args = "name=second";
    assert_eq!(unsafe { mm_init(&api, args.as_ptr(), args.len()) }, OK);
    *overlay() = String::new();
    unsafe { mm_tick(1) };
    let text = overlay().clone();
    assert!(text.contains("no server"), "overlay was {text:?}");
    unsafe { mm_shutdown() };
}
