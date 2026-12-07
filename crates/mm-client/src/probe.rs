//! The native probe loop.
//!
//! With `MM_NATIVE_PROBE=1` and the detour's captured calls
//! ([`crate::natives::captured_calls`]), the probe calls candidate
//! handlers one per `MM_PROBE_GAP` frames with a test argument block and
//! records what each call returns. Nothing here guesses which handler is
//! `create_ped`: a run produces a result file, a person reads
//! it, and the RVAs go into the build TOML.
//!
//! Safety net, in this order:
//! 1. the call is logged BEFORE it is made (a crash names the culprit);
//! 2. the in-flight candidate is written to `probe-inflight.txt` before
//!    the call and removed after it; a hard crash leaves the file behind,
//!    and the next run moves that hash to `probe-crashers.txt` and never
//!    calls it again (so repeated runs walk past every crasher);
//! 3. the call runs under `catch_unwind` ([`crate::natives::call_native_ret`]).
//!
//! Switches (all env, all default off; no paths or ports in code):
//! `MM_NATIVE_PROBE=1` enables; `MM_PROBE_START` first world frame
//! (default 600, after the title has loaded); `MM_PROBE_GAP` frames
//! between calls (default 30); `MM_PROBE_FROM` / `MM_PROBE_COUNT` window
//! over the candidate list (default 0 / 50); `MM_PROBE_HASHES` comma-
//! separated hex hashes tried first; `MM_PROBE_COLS` which captured
//! columns are (hash, handler) (default `0,1`; the columns are rcx, rdx,
//! r8, r9); `MM_PROBE_ARGS` the argument block as comma-separated tokens
//! (`model`, `x`, `y`, `z`, `h`, `ent`, or a number; default
//! `0,model,x,y,z,h,0,0` = a typical create-ped argument shape, a guess that the
//! results confirm or refute); `MM_PROBE_MODEL` the model hash (hex);
//! `MM_PROBE_POS` `x,y,z` when the chain gives no player position (else
//! the test position is the player's plus 5 m in x).

use std::collections::HashSet;
use std::path::PathBuf;

use crate::natives::ArgSlots;

/// The default first frame of the probe.
pub const DEFAULT_START_FRAME: u64 = 600;
/// The default number of frames between two calls.
pub const DEFAULT_GAP_FRAMES: u64 = 30;
/// The default candidate window size.
pub const DEFAULT_COUNT: usize = 50;
/// The default argument block (see the module docs).
pub const DEFAULT_ARGS: &str = "0,model,x,y,z,h,0,0";

/// One token of the test argument block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgTok {
    /// A literal 64-bit value.
    Lit(u64),
    /// The model hash.
    Model,
    /// The test position (f32 bits in the low half of the slot).
    X,
    Y,
    Z,
    /// The heading, 0.0 (f32 bits).
    Heading,
    /// The handle the previous probe call returned.
    Entity,
}

/// Parses `0,model,x,y,z,h,0,0`; `None` when a token is unknown.
pub fn parse_args(text: &str) -> Option<Vec<ArgTok>> {
    let mut out = Vec::new();
    for tok in text.split(',') {
        let tok = tok.trim();
        out.push(match tok {
            "model" => ArgTok::Model,
            "x" => ArgTok::X,
            "y" => ArgTok::Y,
            "z" => ArgTok::Z,
            "h" => ArgTok::Heading,
            "ent" => ArgTok::Entity,
            _ => ArgTok::Lit(parse_u64(tok)?),
        });
    }
    if out.is_empty() || out.len() > 32 {
        return None;
    }
    Some(out)
}

fn parse_u64(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

/// The probe's settings.
#[derive(Clone, Debug)]
pub struct ProbeConfig {
    pub enabled: bool,
    pub start_frame: u64,
    pub gap_frames: u64,
    pub from: usize,
    pub count: usize,
    pub hashes: Vec<u64>,
    pub hash_col: usize,
    pub handler_col: usize,
    pub args: Vec<ArgTok>,
    pub model: u32,
    pub pos: Option<[f32; 3]>,
}

impl ProbeConfig {
    /// Reads the switches through `get` (the environment in production,
    /// a map in the tests). A malformed value falls back to its default
    /// and is named in the returned warnings.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut warn = Vec::new();
        let mut num = |key: &str, default: u64| -> u64 {
            match get(key) {
                Some(v) => parse_u64(&v).unwrap_or_else(|| {
                    warn.push(format!("{key}={v:?} is not a number"));
                    default
                }),
                None => default,
            }
        };
        let start_frame = num("MM_PROBE_START", DEFAULT_START_FRAME);
        let gap_frames = num("MM_PROBE_GAP", DEFAULT_GAP_FRAMES).max(1);
        let from = num("MM_PROBE_FROM", 0) as usize;
        let count = num("MM_PROBE_COUNT", DEFAULT_COUNT as u64) as usize;
        let model = num("MM_PROBE_MODEL", 0) as u32;
        let hashes: Vec<u64> = get("MM_PROBE_HASHES")
            .map(|v| v.split(',').filter_map(parse_u64).collect())
            .unwrap_or_default();
        let (mut hash_col, mut handler_col) = (0usize, 1usize);
        if let Some(v) = get("MM_PROBE_COLS") {
            let cols: Vec<usize> = v
                .split(',')
                .filter_map(|c| c.trim().parse().ok())
                .filter(|c| *c < 4)
                .collect();
            if cols.len() == 2 {
                (hash_col, handler_col) = (cols[0], cols[1]);
            } else {
                warn.push(format!("MM_PROBE_COLS={v:?} needs two columns 0..=3"));
            }
        }
        let args_text = get("MM_PROBE_ARGS").unwrap_or_else(|| DEFAULT_ARGS.to_string());
        let args = parse_args(&args_text).unwrap_or_else(|| {
            warn.push(format!("MM_PROBE_ARGS={args_text:?} is malformed"));
            parse_args(DEFAULT_ARGS).unwrap_or_default()
        });
        let pos = get("MM_PROBE_POS").and_then(|v| {
            let p: Vec<f32> = v.split(',').filter_map(|c| c.trim().parse().ok()).collect();
            (p.len() == 3).then(|| [p[0], p[1], p[2]])
        });
        let cfg = Self {
            enabled: get("MM_NATIVE_PROBE").as_deref() == Some("1"),
            start_frame,
            gap_frames,
            from,
            count,
            hashes,
            hash_col,
            handler_col,
            args,
            model,
            pos,
        };
        (cfg, warn)
    }

    /// The configuration of the process environment.
    pub fn from_env() -> (Self, Vec<String>) {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

/// One candidate: a captured (hash, handler) pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub hash: u64,
    pub handler: u64,
}

/// The candidate list: captured calls in table order, duplicates by
/// handler dropped (a handler registered under two hashes is probed once,
/// under the first), zero handlers dropped; hashes named in
/// `cfg.hashes` come first in the order given; then the window
/// `from..from+count`.
pub fn candidates(calls: &[[u64; 4]], cfg: &ProbeConfig) -> Vec<Candidate> {
    let mut seen = HashSet::new();
    let mut all: Vec<Candidate> = Vec::new();
    for c in calls {
        let (hash, handler) = (c[cfg.hash_col], c[cfg.handler_col]);
        if handler == 0 || !seen.insert(handler) {
            continue;
        }
        all.push(Candidate { hash, handler });
    }
    let mut ordered: Vec<Candidate> = Vec::with_capacity(all.len());
    for h in &cfg.hashes {
        if let Some(c) = all.iter().find(|c| c.hash == *h) {
            ordered.push(*c);
        }
    }
    for c in &all {
        if !ordered.contains(c) {
            ordered.push(*c);
        }
    }
    ordered.into_iter().skip(cfg.from).take(cfg.count).collect()
}

/// Fills the argument block from the tokens.
pub fn fill_args(tokens: &[ArgTok], model: u32, pos: [f32; 3], entity: u64) -> ArgSlots {
    let mut slots = [0u64; 32];
    for (slot, tok) in slots.iter_mut().zip(tokens) {
        *slot = match tok {
            ArgTok::Lit(v) => *v,
            ArgTok::Model => u64::from(model),
            ArgTok::X => u64::from(pos[0].to_bits()),
            ArgTok::Y => u64::from(pos[1].to_bits()),
            ArgTok::Z => u64::from(pos[2].to_bits()),
            ArgTok::Heading => u64::from(0.0f32.to_bits()),
            ArgTok::Entity => entity,
        };
    }
    slots
}

/// What a call did, as far as the probe can see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// `None` = the call panicked.
    pub rax: Option<u64>,
    pub ctx_ret: u64,
}

/// Makes the native call; the real one wraps
/// [`crate::natives::call_native_ret`], the tests record.
pub trait NativeCaller {
    fn call(&mut self, handler: u64, argc: u32, slots: &ArgSlots) -> Outcome;
}

/// The real caller.
pub struct RealCaller;

impl NativeCaller for RealCaller {
    fn call(&mut self, handler: u64, argc: u32, slots: &ArgSlots) -> Outcome {
        // SAFETY: `handler` is the second argument of a captured
        // registration call, i.e. a handler address by the probe's own
        // hypothesis; the run's result file confirms or refutes it, and
        // the in-flight file survives a hard crash.
        match unsafe { crate::natives::call_native_ret(handler, argc, slots) } {
            Some((rax, ctx_ret)) => Outcome {
                rax: Some(rax),
                ctx_ret,
            },
            None => Outcome {
                rax: None,
                ctx_ret: 0,
            },
        }
    }
}

/// The probe loop's state.
pub struct Probe {
    cfg: ProbeConfig,
    dir: PathBuf,
    image_base: u64,
    cands: Option<Vec<Candidate>>,
    next: usize,
    last_call_frame: Option<u64>,
    crashers: HashSet<u64>,
    last_entity: u64,
    results_path: Option<PathBuf>,
    announced: bool,
    finished: bool,
}

/// The in-flight file name inside the cache directory.
const INFLIGHT: &str = "probe-inflight.txt";
/// The crasher list file name.
const CRASHERS: &str = "probe-crashers.txt";

impl Probe {
    /// A probe that writes its files into `dir`; reads the crasher
    /// list and turns a leftover in-flight file into a new crasher.
    pub fn new(cfg: ProbeConfig, dir: PathBuf, image_base: u64) -> Self {
        let mut crashers: HashSet<u64> = std::fs::read_to_string(dir.join(CRASHERS))
            .unwrap_or_default()
            .lines()
            .filter_map(parse_u64)
            .collect();
        let inflight = dir.join(INFLIGHT);
        if let Ok(text) = std::fs::read_to_string(&inflight) {
            // "<hash> <handler>": the previous run died inside this call.
            if let Some(hash) = text.split_whitespace().next().and_then(parse_u64)
                && crashers.insert(hash)
            {
                let _ = std::fs::create_dir_all(&dir);
                let mut all: Vec<String> = crashers.iter().map(|h| format!("{h:#x}")).collect();
                all.sort();
                let _ = std::fs::write(dir.join(CRASHERS), all.join("\n") + "\n");
            }
            let _ = std::fs::remove_file(&inflight);
        }
        Self {
            cfg,
            dir,
            image_base,
            cands: None,
            next: 0,
            last_call_frame: None,
            crashers,
            last_entity: 0,
            results_path: None,
            announced: false,
            finished: false,
        }
    }

    /// The hashes the previous runs crashed in.
    #[cfg(test)]
    pub fn crashers(&self) -> &HashSet<u64> {
        &self.crashers
    }

    /// One world frame. At most one call per [`ProbeConfig::gap_frames`];
    /// returns whether a call was made. `player` is the chain's local
    /// position (the test position is 5 m in front in x), `calls` the
    /// captured registration calls.
    pub fn step(
        &mut self,
        world_frame: u64,
        calls: &[[u64; 4]],
        player: Option<[f32; 3]>,
        caller: &mut dyn NativeCaller,
        log: &mut dyn FnMut(&str),
    ) -> bool {
        if !self.cfg.enabled || self.finished || world_frame < self.cfg.start_frame {
            return false;
        }
        if let Some(last) = self.last_call_frame
            && world_frame < last + self.cfg.gap_frames
        {
            return false;
        }
        if self.cands.is_none() {
            let list = candidates(calls, &self.cfg);
            if list.is_empty() {
                if !self.announced {
                    self.announced = true;
                    log("probe: no captured registration calls (run with native_rva=...)");
                }
                return false;
            }
            log(&format!(
                "probe: {} candidates (window {}..{}), {} known crashers skipped",
                list.len(),
                self.cfg.from,
                self.cfg.from + list.len(),
                list.iter()
                    .filter(|c| self.crashers.contains(&c.hash))
                    .count()
            ));
            self.cands = Some(list);
        }
        let Some(cands) = self.cands.as_ref() else {
            return false;
        };
        let Some(&cand) = cands.get(self.next) else {
            self.finished = true;
            log(&format!("probe: done, {} candidates tried", self.next));
            return false;
        };
        let index = self.cfg.from + self.next;
        self.next += 1;
        if self.crashers.contains(&cand.hash) {
            log(&format!(
                "probe #{index}: skip crasher hash {:#x}",
                cand.hash
            ));
            return false;
        }
        let Some(pos) = self.cfg.pos.or(player.map(|p| [p[0] + 5.0, p[1], p[2]])) else {
            // No test position yet: do not burn the candidate.
            self.next -= 1;
            if !self.announced {
                self.announced = true;
                log("probe: no player position (chain) and no MM_PROBE_POS; waiting");
            }
            return false;
        };
        let slots = fill_args(&self.cfg.args, self.cfg.model, pos, self.last_entity);
        let argc = self.cfg.args.len() as u32;
        let rva = cand.handler.wrapping_sub(self.image_base);
        // 1. Log first, 2. mark in flight, 3. call.
        log(&format!(
            "probe #{index} frame {world_frame}: hash {:#x} handler {:#x} (rva {rva:#x}) args {:?}",
            cand.hash,
            cand.handler,
            &slots[..argc as usize]
        ));
        let _ = std::fs::create_dir_all(&self.dir);
        let _ = std::fs::write(
            self.dir.join(INFLIGHT),
            format!("{:#x} {:#x}\n", cand.hash, cand.handler),
        );
        let out = caller.call(cand.handler, argc, &slots);
        let _ = std::fs::remove_file(self.dir.join(INFLIGHT));
        self.last_call_frame = Some(world_frame);
        match out.rax {
            Some(rax) => {
                if out.ctx_ret != 0 {
                    self.last_entity = out.ctx_ret;
                } else if rax != 0 {
                    self.last_entity = rax;
                }
                log(&format!(
                    "probe #{index}: returned rax {rax:#x} ctx.ret {:#x}",
                    out.ctx_ret
                ));
            }
            None => log(&format!("probe #{index}: PANIC (caught)")),
        }
        self.record(index, cand, rva, &out, world_frame, pos);
        true
    }

    /// Appends one result line to `probe-results-<stamp>.txt`.
    fn record(
        &mut self,
        index: usize,
        c: Candidate,
        rva: u64,
        out: &Outcome,
        frame: u64,
        pos: [f32; 3],
    ) {
        let path = self.results_path.get_or_insert_with(|| {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            self.dir.join(format!("probe-results-{stamp}.txt"))
        });
        let line = format!(
            "{index} frame {frame} hash {:#x} handler {:#x} rva {rva:#x} rax {} ctx_ret {:#x} pos {:.2},{:.2},{:.2}\n",
            c.hash,
            c.handler,
            out.rax.map_or("PANIC".to_string(), |v| format!("{v:#x}")),
            out.ctx_ret,
            pos[0],
            pos[1],
            pos[2]
        );
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&*path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg_of(pairs: &[(&str, &str)]) -> ProbeConfig {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        ProbeConfig::from_lookup(|k| map.get(k).cloned()).0
    }

    fn calls(n: u64) -> Vec<[u64; 4]> {
        (1..=n).map(|i| [0x1000 + i, 0x2000 + i, 0, 0]).collect()
    }

    /// A scratch directory per test (no new global state).
    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mm-probe-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[derive(Default)]
    struct Fake {
        called: Vec<(u64, u32, Vec<u64>)>,
        panic_on: Option<u64>,
        ret: u64,
    }

    impl NativeCaller for Fake {
        fn call(&mut self, handler: u64, argc: u32, slots: &ArgSlots) -> Outcome {
            self.called
                .push((handler, argc, slots[..argc as usize].to_vec()));
            if self.panic_on == Some(handler) {
                return Outcome {
                    rax: None,
                    ctx_ret: 0,
                };
            }
            Outcome {
                rax: Some(self.ret),
                ctx_ret: 0,
            }
        }
    }

    #[test]
    fn off_by_default() {
        let cfg = cfg_of(&[]);
        assert!(!cfg.enabled);
        let d = dir("off");
        let mut probe = Probe::new(cfg, d, 0);
        let mut fake = Fake::default();
        assert!(!probe.step(10_000, &calls(5), Some([0.0; 3]), &mut fake, &mut |_| {}));
        assert!(fake.called.is_empty());
    }

    #[test]
    fn switches_parse_and_bad_values_warn() {
        let map: HashMap<String, String> = [
            ("MM_NATIVE_PROBE", "1"),
            ("MM_PROBE_START", "100"),
            ("MM_PROBE_GAP", "0"),
            ("MM_PROBE_COLS", "2,3"),
            ("MM_PROBE_ARGS", "1,model,bogus"),
            ("MM_PROBE_MODEL", "0xdead"),
            ("MM_PROBE_POS", "1,2,3"),
            ("MM_PROBE_HASHES", "0x10,0x20"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let (cfg, warn) = ProbeConfig::from_lookup(|k| map.get(k).cloned());
        assert!(cfg.enabled);
        assert_eq!(cfg.start_frame, 100);
        assert_eq!(cfg.gap_frames, 1, "a zero gap is raised to 1");
        assert_eq!((cfg.hash_col, cfg.handler_col), (2, 3));
        assert_eq!(cfg.model, 0xdead);
        assert_eq!(cfg.pos, Some([1.0, 2.0, 3.0]));
        assert_eq!(cfg.hashes, vec![0x10, 0x20]);
        // The malformed args fell back to the default block, with a warning.
        assert_eq!(cfg.args, parse_args(DEFAULT_ARGS).unwrap());
        assert_eq!(warn.len(), 1);
    }

    #[test]
    fn args_fill_tokens() {
        let t = parse_args("0,model,x,y,z,h,ent,0x10").unwrap();
        let s = fill_args(&t, 0xAB, [1.0, 2.0, 3.0], 77);
        assert_eq!(s[0], 0);
        assert_eq!(s[1], 0xAB);
        assert_eq!(f32::from_bits(s[2] as u32), 1.0);
        assert_eq!(f32::from_bits(s[3] as u32), 2.0);
        assert_eq!(f32::from_bits(s[4] as u32), 3.0);
        assert_eq!(f32::from_bits(s[5] as u32), 0.0);
        assert_eq!(s[6], 77);
        assert_eq!(s[7], 0x10);
        assert_eq!(s[8], 0);
        assert!(parse_args("nope").is_none());
    }

    #[test]
    fn candidates_dedupe_order_and_window() {
        let mut c = calls(6);
        c.push([0x9999, 0x2003, 0, 0]); // handler 0x2003 again: dropped
        c.push([0x5, 0, 0, 0]); // zero handler: dropped
        let cfg = cfg_of(&[
            ("MM_PROBE_HASHES", "0x1005,0xdead"),
            ("MM_PROBE_COUNT", "4"),
        ]);
        let list = candidates(&c, &cfg);
        // The named hash first (an absent one is ignored), then table order.
        assert_eq!(
            list.iter().map(|c| c.hash).collect::<Vec<_>>(),
            vec![0x1005, 0x1001, 0x1002, 0x1003]
        );
        let cfg = cfg_of(&[("MM_PROBE_FROM", "2"), ("MM_PROBE_COUNT", "2")]);
        let list = candidates(&c, &cfg);
        assert_eq!(
            list.iter().map(|c| c.hash).collect::<Vec<_>>(),
            vec![0x1003, 0x1004]
        );
    }

    /// One call per gap, in order, with the test position 5 m ahead; the
    /// result file gets one line per call; a panic is recorded and the
    /// next candidate still runs.
    #[test]
    fn one_call_per_gap_and_results_are_recorded() {
        let d = dir("gap");
        let cfg = cfg_of(&[
            ("MM_NATIVE_PROBE", "1"),
            ("MM_PROBE_START", "100"),
            ("MM_PROBE_GAP", "10"),
            ("MM_PROBE_COUNT", "3"),
            ("MM_PROBE_MODEL", "0x77"),
        ]);
        let mut probe = Probe::new(cfg, d.clone(), 0x1000);
        let mut fake = Fake {
            panic_on: Some(0x2002),
            ret: 0x55,
            ..Fake::default()
        };
        let mut logs: Vec<String> = Vec::new();
        let list = calls(5);
        let mut made = Vec::new();
        for frame in 0..200u64 {
            let did = probe.step(frame, &list, Some([10.0, 0.0, 0.0]), &mut fake, &mut |l| {
                logs.push(l.to_string())
            });
            if did {
                made.push(frame);
            }
        }
        // Frames 100, 110, 120; then done.
        assert_eq!(made, vec![100, 110, 120]);
        assert_eq!(fake.called.len(), 3);
        // First call: args 0,model,x,y,z,h,0,0 with x = 15 m.
        let (handler, argc, args) = &fake.called[0];
        assert_eq!((*handler, *argc), (0x2001, 8));
        assert_eq!(args[1], 0x77);
        assert_eq!(f32::from_bits(args[2] as u32), 15.0);
        // The call was logged before its result.
        let call_log = logs
            .iter()
            .position(|l| l.starts_with("probe #0 frame 100"))
            .unwrap();
        let ret_log = logs
            .iter()
            .position(|l| l.contains("probe #0: returned"))
            .unwrap();
        assert!(call_log < ret_log);
        assert!(logs.iter().any(|l| l.contains("probe #1: PANIC")));
        assert!(logs.iter().any(|l| l.contains("probe: done, 3")));
        // The in-flight file is gone; the results file has 3 lines.
        assert!(!d.join(INFLIGHT).exists());
        let results = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("probe-results-")
            })
            .unwrap();
        let text = std::fs::read_to_string(results.path()).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert!(text.contains("rva 0x1001")); // 0x2001 - image base 0x1000
        assert!(text.contains("PANIC"));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A hard crash leaves the in-flight file; the next run turns its
    /// hash into a crasher and never calls it again.
    #[test]
    fn a_hard_crash_is_skipped_next_time() {
        let d = dir("crash");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(INFLIGHT), "0x1002 0x2002\n").unwrap();
        let cfg = cfg_of(&[
            ("MM_NATIVE_PROBE", "1"),
            ("MM_PROBE_START", "0"),
            ("MM_PROBE_GAP", "1"),
        ]);
        let mut probe = Probe::new(cfg, d.clone(), 0);
        assert!(probe.crashers().contains(&0x1002));
        assert!(!d.join(INFLIGHT).exists());
        assert!(
            std::fs::read_to_string(d.join(CRASHERS))
                .unwrap()
                .contains("0x1002")
        );
        let mut fake = Fake::default();
        let list = calls(3);
        for frame in 0..10 {
            probe.step(frame, &list, Some([0.0; 3]), &mut fake, &mut |_| {});
        }
        let handlers: Vec<u64> = fake.called.iter().map(|c| c.0).collect();
        assert_eq!(handlers, vec![0x2001, 0x2003], "the crasher was called");
        // A second probe in the same dir still knows it.
        let again = Probe::new(cfg_of(&[("MM_NATIVE_PROBE", "1")]), d.clone(), 0);
        assert!(again.crashers().contains(&0x1002));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// No captured calls: one log line, no call; no position: waits
    /// without burning the candidate.
    #[test]
    fn waits_for_calls_and_for_a_position() {
        let d = dir("wait");
        let cfg = cfg_of(&[
            ("MM_NATIVE_PROBE", "1"),
            ("MM_PROBE_START", "0"),
            ("MM_PROBE_GAP", "1"),
        ]);
        let mut probe = Probe::new(cfg, d.clone(), 0);
        let mut fake = Fake::default();
        let mut logs = Vec::new();
        assert!(!probe.step(1, &[], Some([0.0; 3]), &mut fake, &mut |l| {
            logs.push(l.to_string())
        }));
        assert!(!probe.step(2, &[], Some([0.0; 3]), &mut fake, &mut |l| {
            logs.push(l.to_string())
        }));
        assert_eq!(logs.iter().filter(|l| l.contains("no captured")).count(), 1);
        let list = calls(2);
        assert!(!probe.step(3, &list, None, &mut fake, &mut |_| {}));
        assert!(fake.called.is_empty());
        // The position arrives: candidate 0 is still the first one called.
        assert!(probe.step(4, &list, Some([1.0, 1.0, 1.0]), &mut fake, &mut |_| {}));
        assert_eq!(fake.called[0].0, 0x2001);
        let _ = std::fs::remove_dir_all(&d);
    }
}
