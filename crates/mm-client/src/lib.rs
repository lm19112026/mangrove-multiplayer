//! Exports for `mm_client.dll`. Mangrove loads the DLL, builds the
//! [`MangroveMpApi`] table and calls [`mm_init`]; every world frame it calls
//! [`mm_tick`]; on shutdown [`mm_shutdown`].
//!
//! The client owns a [`net_thread`] (the `ClientNet`) and a [`tick::Ticker`];
//! the exports translate between the C world and the Rust state. The net
//! thread starts on the first frame that has a server to connect to, so
//! `mm_init` never blocks on the network.

mod args;
mod chain;
pub mod natives;
mod net_thread;
mod probe;
mod proxies;
mod scan_hook;
mod spawn_test;
mod stats;
mod tick;
mod vehicles;

use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};

use mangrove_mp_api::MangroveMpApi;
use mm_protocol::PROTOCOL_VERSION;

pub use crate::net_thread::{In, NetHandle, Out};
use crate::scan_hook::ScanHook;
use crate::tick::Ticker;

/// The client state; one per process, reset by [`mm_shutdown`].
struct Client {
    api: Option<MangroveMpApi>,
    /// The parsed args of the last `mm_init` (reads `scan=` from here).
    args: args::Args,
    /// The parsed `server=` value; `None` when the key was missing.
    server: Option<SocketAddr>,
    net: Option<NetHandle>,
    /// A connect was already attempted and failed; logged once, retried
    /// every frame until it works.
    connect_failed: bool,
    ticker: Ticker,
    /// The `scan=` hook; `None` without a `scan=` key.
    scan: Option<ScanHook>,
    /// the native probe loop (`MM_NATIVE_PROBE=1`).
    probe: Option<probe::Probe>,
    /// `MM_SPAWN_TEST=1` (spawn, move, delete, 10 times).
    spawn_test: Option<(spawn_test::SpawnTest, proxies::NativeBackend)>,
    /// `mm_tick` calls since `mm_init` .
    ticks: u64,
}

static STATE: OnceLock<Mutex<Client>> = OnceLock::new();

/// The last error text; for callers whose `log` callback is not (yet) wired.
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// `mm_init` return codes.
pub const OK: i32 = 0;
/// The args did not parse, a key was unknown, or the api table is unusable.
pub const ERR_ARGS: i32 = 1;
/// The connect to `server=` failed.
pub const ERR_CONNECT: i32 = 3;

fn state() -> &'static Mutex<Client> {
    STATE.get_or_init(|| {
        Mutex::new(Client {
            api: None,
            args: args::Args::default(),
            server: None,
            net: None,
            connect_failed: false,
            ticker: Ticker::new(String::new(), PROTOCOL_VERSION),
            scan: None,
            probe: None,
            spawn_test: None,
            ticks: 0,
        })
    })
}

/// `mm_init`: stores the API table and parses the args. Starts nothing on
/// the network; the first [`mm_tick`] connects if a `server=` key was given.
///
/// # Safety
/// `api` must point at a live [`MangroveMpApi`] whose `version` this client
/// knows; `args`/`args_len` must point at UTF-8 of `args_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_init(
    api: *const MangroveMpApi,
    args: *const u8,
    args_len: usize,
) -> i32 {
    if api.is_null() {
        set_error("mm_init: null api");
        return ERR_ARGS;
    }
    let api = unsafe { *api };
    if api.version != mangrove_mp_api::API_VERSION {
        set_error(&format!(
            "mm_init: api version {} not supported (this client: {})",
            api.version,
            mangrove_mp_api::API_VERSION
        ));
        return ERR_ARGS;
    }
    let text = if args_len == 0 {
        String::new()
    } else if args.is_null() {
        set_error("mm_init: args null with non-zero length");
        return ERR_ARGS;
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(args, args_len) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    let (parsed, unknown) = args::parse(&text);
    // Optional console window: sink + tracing layer (off unless asked).
    if let Some(addr) = mm_log::resolve_addr(parsed.console.as_deref()) {
        mm_log::init_global(&addr, &format!("client:{}", parsed.name_or_default()));
        mm_log::install_tracing_only();
    }
    let code = if unknown.is_empty() {
        OK
    } else {
        set_error(&format!("mm_init: unknown args: {}", unknown.join(", ")));
        log_text(&api, &format!("unknown args: {}", unknown.join(", ")));
        ERR_ARGS
    };
    // detour the registration routine when the args name one
    // (before the title's threads run; the hook captures the pairs).
    if let Some(rva) = parsed.native_rva {
        natives::clear_pairs();
        let tramp = natives::detour_r(&api, rva, &parsed.native_expect, parsed.native_len);
        if tramp == 0 {
            log_text(&api, &format!("detour rva {rva:#x}: failed"));
        } else {
            log_text(&api, &format!("detour rva {rva:#x}: trampoline {tramp:#x}"));
        }
    }
    let server = match &parsed.server {
        Some(value) => match value.parse::<SocketAddr>() {
            Ok(addr) => Some(addr),
            Err(_) => {
                set_error(&format!("mm_init: bad server address {value:?}"));
                log_text(&api, &format!("bad server address {value:?}"));
                if code == OK {
                    return ERR_ARGS;
                }
                None
            }
        },
        None => None,
    };
    if let Ok(mut client) = state().lock() {
        // A re-init replaces whatever ran before.
        if let Some(old) = client.net.take() {
            old.stop();
        }
        client.api = Some(api);
        client.args = parsed;
        client.server = server;
        client.connect_failed = false;
        client.ticks = 0;
        client.ticker = Ticker::new(client.args.name_or_default().to_string(), PROTOCOL_VERSION);
        client.ticker.no_server = client.server.is_none();
        // the position chain of the build TOML, when it has one.
        if chain::load_chain_from_env() {
            log_text(&api, "player_pos chain loaded from the build TOML");
        }
        // The scan hook: `scan=position` snapshots the title's
        // memory at the mode's frames; unknown modes log once.
        client.scan = client.args.scan.as_deref().map(ScanHook::new);
        // the probe loop, only with MM_NATIVE_PROBE=1.
        let (probe_cfg, probe_warnings) = probe::ProbeConfig::from_env();
        for w in probe_warnings {
            log_text(&api, &format!("probe: {w}"));
        }
        client.spawn_test = (std::env::var("MM_SPAWN_TEST").as_deref() == Ok("1")).then(|| {
            let model = std::env::var("MM_SPAWN_MODEL")
                .ok()
                .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok())
                .unwrap_or(0);
            (
                spawn_test::SpawnTest::new(model),
                proxies::NativeBackend::new(proxies::NativesConfig::from_env(), Some(api)),
            )
        });
        client.probe = probe_cfg
            .enabled
            .then(|| probe::Probe::new(probe_cfg, mm_game::scan::cache_dir(), (api.image_base)()));
        if let Some(hook) = &client.scan
            && !hook.active()
        {
            log_text(&api, &format!("scan: unknown mode {:?}", client.args.scan));
        }
    }
    code
}

/// `mm_tick`: called by Mangrove every world frame with its frame number.
/// Connects on the first frame when a `server=` key was given.
///
/// # Safety
/// Only valid after a successful `mm_init`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_tick(world_frame: u64) {
    let Some(cell) = STATE.get() else { return };
    let Ok(mut client) = cell.lock() else { return };
    // Copy the table out: a reference into the guard would block the
    // field writes below.
    let Some(api) = client.api else { return };
    // done-when: `ticks=N world_frame=W` every 300 calls (N >= 0.95 W
    // means Mangrove ticks once per world frame).
    client.ticks += 1;
    if client.ticks.is_multiple_of(300) {
        log_text(
            &api,
            &format!("ticks={} world_frame={world_frame}", client.ticks),
        );
    }
    if client.net.is_none()
        && let Some(server) = client.server
    {
        match NetHandle::start(server, client_id(), client.args.link) {
            Ok(handle) => {
                // name the link simulator once (the acceptance run
                // reads it from the log).
                if let (Some(listen), Some(profile)) = (handle.link_listen(), client.args.link) {
                    log_text(
                        &api,
                        &format!(
                            "link: proxy {listen} -> {server} ({} ms / {} ms / {:.2} %)",
                            profile.latency_ms,
                            profile.jitter_ms,
                            profile.loss * 100.0
                        ),
                    );
                }
                client.net = Some(handle);
                client.connect_failed = false;
            }
            Err(e) => {
                if !client.connect_failed {
                    client.connect_failed = true;
                    client.ticker.connect_failed = true;
                    set_error(&format!("mm_tick: connect {server}: {e}"));
                    log_text(&api, &format!("connect {server} failed: {e}"));
                }
            }
        }
    }
    // Take the handle out: a borrow through the guard would conflict with
    // the ticker's own field borrow.
    let mut net = client.net.take();
    // at world frame 1 the captured (hash, handler) pairs go
    // to the cache directory and the count to the log (>= 1,000 confirms).
    if world_frame == 1 {
        natives::dump_pairs(&api);
    }
    match net.as_mut() {
        Some(net) => client
            .ticker
            .tick(world_frame, &net.from_net, &net.to_net, &api),
        // No server (or the connect failed): the overlay still explains.
        None => client.ticker.tick_idle(&api),
    }
    client.net = net;
    // The console's status panel: about once a second (no-op without a
    // console; the sink never blocks).
    if client.ticks.is_multiple_of(30) && mm_log::global().is_some() {
        let v = client.ticker.stats_view();
        mm_log::emit_stats(mm_log::StatsFrame {
            t: 0,
            rtt_ms: v.rtt_ms as f32,
            jitter_ms: v.rtt_jitter_ms as f32,
            loss: v.loss as f32,
            clock_offset_ms: v.clock_offset_ms as f32,
            players: v.proxies.len() as u32,
            snaps: v.snaps,
        });
    }
    // one probe call per gap (MM_NATIVE_PROBE=1 only).
    if let Some(probe) = client.probe.as_mut() {
        probe.step(
            world_frame,
            &natives::captured_calls(),
            tick::local_position(&api),
            &mut probe::RealCaller,
            &mut |line| log_text(&api, line),
        );
    }
    // MM_SPAWN_TEST=1: the native discovery done-when (spawn, move, delete, 10 times).
    if let Some((test, backend)) = client.spawn_test.as_mut() {
        backend.set_api(api);
        test.step(
            world_frame,
            tick::local_position(&api),
            backend,
            &mut |line| log_text(&api, line),
        );
    }
    // The scan hook takes its snapshots on the same frames the
    // title is asked for them.
    if let Some(hook) = client.scan.as_mut() {
        hook.tick(world_frame, &api);
    }
}

/// `mm_shutdown`: stops the net thread and resets the state. A later
/// `mm_init` starts over.
///
/// # Safety
/// Only valid after a successful `mm_init`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_shutdown() {
    if let Ok(mut client) = state().lock() {
        if let Some(net) = client.net.take() {
            net.stop();
        }
        client.api = None;
        client.args = args::Args::default();
        client.server = None;
        client.connect_failed = false;
        client.ticker = Ticker::new(String::new(), PROTOCOL_VERSION);
        client.scan = None;
        client.probe = None;
        client.spawn_test = None;
        client.ticks = 0;
        natives::clear_pairs();
    }
}

/// The last error set by `mm_init`/`mm_tick`, for callers without a working
/// `log` callback.
pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().ok().and_then(|g| g.clone())
}

/// Test support: starts a net handle without the
/// exports.
#[doc(hidden)]
pub fn debug_net_handle(server: std::net::SocketAddr) -> Result<NetHandle, mm_net::NetError> {
    NetHandle::start(server, client_id(), None)
}

/// Scratch support for the link test: a net handle whose connection
/// runs through a simulated link.
#[doc(hidden)]
pub fn debug_net_handle_link(
    server: std::net::SocketAddr,
    link: mm_net::sim::LinkProfile,
) -> Result<NetHandle, mm_net::NetError> {
    NetHandle::start(server, client_id(), Some(link))
}

/// The netcode client id. The server rejects a second client with an id
/// that is already connected, and the test bots take 0..n-1; the process id
/// is always above that and unique per process, so nothing collides.
fn client_id() -> u64 {
    u64::from(std::process::id())
}

/// `mm_last_error`: copies the last error text into `buf` (at most `cap`
/// bytes) and returns its full length; 0 when none. Lets the host explain a
/// failed `mm_init` without the `log` callback.
///
/// # Safety
/// `buf` must be valid for `cap` bytes of writes (or `cap` must be 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_last_error(buf: *mut u8, cap: usize) -> usize {
    let Some(text) = last_error() else { return 0 };
    let n = text.len().min(cap);
    if n > 0 && !buf.is_null() {
        unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), buf, n) };
    }
    text.len()
}

fn set_error(text: &str) {
    if let Ok(mut guard) = LAST_ERROR.lock() {
        *guard = Some(text.to_string());
    }
}

pub(crate) fn log_text(api: &MangroveMpApi, text: &str) {
    (api.log)(text.as_ptr(), text.len());
    mm_log::emit(mm_log::Level::Info, "mm_client", text);
}

/// Shared by the unit tests below and the integration test.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests_support {
    use std::sync::{Mutex, OnceLock};

    use mangrove_mp_api::{API_VERSION, MangroveMpApi, MpPad};

    static LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static OVERLAY: OnceLock<Mutex<String>> = OnceLock::new();
    /// The exports share one process-wide state; the tests take turns.
    static SERIAL: Mutex<()> = Mutex::new(());

    pub fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn table() -> MangroveMpApi {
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
        _hook: mangrove_mp_api::MmHookFn,
    ) -> u64 {
        0
    }

    pub fn clear() {
        logs().clear();
        overlay().clear();
        clear_error();
    }

    pub fn clear_error() {
        *super::LAST_ERROR.lock().unwrap() = None;
    }

    pub fn logs() -> std::sync::MutexGuard<'static, Vec<String>> {
        LOGS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap()
    }

    pub fn overlay() -> std::sync::MutexGuard<'static, String> {
        OVERLAY
            .get_or_init(|| Mutex::new(String::new()))
            .lock()
            .unwrap()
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
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::tests_support;
    use super::*;

    #[test]
    fn init_without_server_is_ok_and_idle() {
        let _serial = tests_support::serial();
        let api = tests_support::table();
        tests_support::clear();
        let code = unsafe { mm_init(&api, b"name=x".as_ptr(), 6) };
        assert_eq!(code, OK);
        assert_eq!(last_error(), None);
        for frame in 0..5 {
            unsafe { mm_tick(frame) };
        }
        let overlay = tests_support::overlay().clone();
        assert!(overlay.contains("no server"), "overlay was {overlay:?}");
        unsafe { mm_shutdown() };
    }

    /// The exact `MANGROVE_MP` args of game run R1 (which logged
    /// "mm_init returned 1"): they must parse and init must succeed.
    #[test]
    fn r1_args_init_ok() {
        let _serial = tests_support::serial();
        let api = tests_support::table();
        tests_support::clear();
        let text = "server=127.0.0.1:30120;name=test";
        let code = unsafe { mm_init(&api, text.as_ptr(), text.len()) };
        assert_eq!(code, OK, "{:?}", last_error());
        unsafe { mm_shutdown() };
    }

    /// A failed init exposes its reason through `mm_last_error`, also for
    /// an api version the client does not know (the stale-DLL case of R1).
    #[test]
    fn last_error_export_explains_failure() {
        let _serial = tests_support::serial();
        let mut api = tests_support::table();
        tests_support::clear();
        api.version = mangrove_mp_api::API_VERSION + 7;
        let code = unsafe { mm_init(&api, b"".as_ptr(), 0) };
        assert_eq!(code, ERR_ARGS);
        let mut buf = [0u8; 256];
        let n = unsafe { mm_last_error(buf.as_mut_ptr(), buf.len()) };
        let text = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(text.contains("api version"), "{text}");
        // A short buffer truncates but reports the full length.
        let mut small = [0u8; 4];
        assert_eq!(unsafe { mm_last_error(small.as_mut_ptr(), 4) }, n);
    }

    #[test]
    fn unknown_key_is_an_error_and_logged_once() {
        let _serial = tests_support::serial();
        let api = tests_support::table();
        tests_support::clear();
        let code = unsafe { mm_init(&api, b"colour=red".as_ptr(), 10) };
        assert_eq!(code, ERR_ARGS);
        assert!(last_error().unwrap().contains("unknown args"));
        let logged = tests_support::logs()
            .iter()
            .filter(|l| l.contains("unknown args"))
            .count();
        assert_eq!(logged, 1, "logged {logged} times");
        unsafe { mm_shutdown() };
    }

    #[test]
    fn bad_api_version_is_an_error() {
        let _serial = tests_support::serial();
        tests_support::clear();
        let mut api = tests_support::table();
        api.version = 99;
        let code = unsafe { mm_init(&api, std::ptr::null(), 0) };
        assert_eq!(code, ERR_ARGS);
        assert!(last_error().unwrap().contains("version"));
    }

    #[test]
    fn null_api_is_an_error() {
        let _serial = tests_support::serial();
        tests_support::clear();
        let code = unsafe { mm_init(std::ptr::null(), std::ptr::null(), 0) };
        assert_eq!(code, ERR_ARGS);
        assert_eq!(last_error().as_deref(), Some("mm_init: null api"));
    }

    #[test]
    fn bad_server_address_is_an_error() {
        let _serial = tests_support::serial();
        tests_support::clear();
        let api = tests_support::table();
        let code = unsafe { mm_init(&api, b"server=nope".as_ptr(), 11) };
        assert_eq!(code, ERR_ARGS);
        assert!(last_error().unwrap().contains("bad server"));
    }
}
