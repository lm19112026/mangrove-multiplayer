//! `MM_SPAWN_TEST=1` (spawn test): spawn a ped 5 m in front
//! of the player, move it 10 m, delete it, ten times, without a crash.
//!
//! It runs on the proxies' [`PedBackend`] with the build TOML's RVAs, so
//! it is also the first end-to-end check of `create_ped`, `set_coords`
//! and `delete_entity` after native discovery filled the TOML. "In front" is
//! +x of the player's position (the heading field is job). Each
//! step is logged BEFORE it is made (a crash names the step).
//!
//! Frames: wait [`START_FRAME`], then a phase every [`PHASE_FRAMES`]:
//! spawn, move, delete, pause. `MM_SPAWN_MODEL` is the model hash (hex).

use crate::proxies::PedBackend;

/// The first world frame of the test (after the title has loaded).
pub const START_FRAME: u64 = 600;
/// Frames between two phases.
pub const PHASE_FRAMES: u64 = 60;
/// How many spawn/move/delete cycles the test runs.
pub const CYCLES: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Spawn,
    Move,
    Delete,
}

/// The test's state.
pub struct SpawnTest {
    model: u32,
    phase: Phase,
    last_frame: Option<u64>,
    ped: Option<u64>,
    spawn_pos: [f32; 3],
    cycles: u32,
    failed: u32,
    done_logged: bool,
}

impl SpawnTest {
    pub fn new(model: u32) -> Self {
        Self {
            model,
            phase: Phase::Spawn,
            last_frame: None,
            ped: None,
            spawn_pos: [0.0; 3],
            cycles: 0,
            failed: 0,
            done_logged: false,
        }
    }

    /// Completed cycles (the tests).
    #[cfg(test)]
    pub fn cycles(&self) -> u32 {
        self.cycles
    }

    /// One world frame; a phase runs at most every [`PHASE_FRAMES`].
    pub fn step(
        &mut self,
        world_frame: u64,
        player: Option<[f32; 3]>,
        backend: &mut dyn PedBackend,
        log: &mut dyn FnMut(&str),
    ) {
        if world_frame < START_FRAME {
            return;
        }
        if self.cycles >= CYCLES {
            if !self.done_logged {
                self.done_logged = true;
                log(&format!(
                    "spawn test: {} cycles done, {} failed",
                    self.cycles, self.failed
                ));
            }
            return;
        }
        if let Some(last) = self.last_frame
            && world_frame < last + PHASE_FRAMES
        {
            return;
        }
        match self.phase {
            Phase::Spawn => {
                let Some(p) = player else {
                    if self.last_frame.is_none() {
                        self.last_frame = Some(world_frame);
                        log("spawn test: no player position (chain) yet; waiting");
                    }
                    return;
                };
                self.spawn_pos = [p[0] + 5.0, p[1], p[2]];
                log(&format!(
                    "spawn test cycle {}: spawn model {:#x} at {:?}",
                    self.cycles + 1,
                    self.model,
                    self.spawn_pos
                ));
                self.ped = backend.spawn(self.model, self.spawn_pos, 0.0);
                if self.ped.is_none() {
                    self.failed += 1;
                    log("spawn test: spawn returned no handle");
                    self.cycles += 1;
                    self.last_frame = Some(world_frame);
                    return;
                }
                self.phase = Phase::Move;
            }
            Phase::Move => {
                if let Some(ped) = self.ped {
                    let to = [
                        self.spawn_pos[0] + 10.0,
                        self.spawn_pos[1],
                        self.spawn_pos[2],
                    ];
                    log(&format!("spawn test: move ped {ped:#x} to {to:?}"));
                    backend.set_coords(ped, to, true);
                }
                self.phase = Phase::Delete;
            }
            Phase::Delete => {
                if let Some(ped) = self.ped.take() {
                    log(&format!("spawn test: delete ped {ped:#x}"));
                    backend.delete(ped);
                }
                self.cycles += 1;
                self.phase = Phase::Spawn;
            }
        }
        self.last_frame = Some(world_frame);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Rec {
        ops: Vec<String>,
        next: u64,
        fail_spawn: bool,
    }

    impl PedBackend for Rec {
        fn spawn(&mut self, model: u32, pos: [f32; 3], _h: f32) -> Option<u64> {
            self.ops.push(format!("spawn {model:#x} {pos:?}"));
            if self.fail_spawn {
                return None;
            }
            self.next += 1;
            Some(self.next)
        }
        fn set_coords(&mut self, ped: u64, pos: [f32; 3], snap: bool) {
            self.ops.push(format!("coords {ped} {pos:?} {snap}"));
        }
        fn set_heading(&mut self, _p: u64, _h: f32) {}
        fn set_blend(&mut self, _p: u64, _b: f32) {}
        fn set_scripted(&mut self, _p: u64) {}
        fn delete(&mut self, ped: u64) {
            self.ops.push(format!("delete {ped}"));
        }
    }

    fn run(rec: &mut Rec, player: Option<[f32; 3]>, frames: u64) -> (SpawnTest, Vec<String>) {
        let mut t = SpawnTest::new(0x42);
        let mut logs = Vec::new();
        for f in 0..frames {
            t.step(f, player, rec, &mut |l| logs.push(l.to_string()));
        }
        (t, logs)
    }

    /// Ten cycles of spawn (5 m ahead), move (10 m further), delete.
    #[test]
    fn ten_cycles_spawn_move_delete() {
        let mut rec = Rec::default();
        let (t, logs) = run(&mut rec, Some([100.0, 50.0, 2.0]), 600 + 60 * 40);
        assert_eq!(t.cycles(), CYCLES);
        assert_eq!(rec.ops.len(), 30);
        assert_eq!(rec.ops[0], "spawn 0x42 [105.0, 50.0, 2.0]");
        assert_eq!(rec.ops[1], "coords 1 [115.0, 50.0, 2.0] true");
        assert_eq!(rec.ops[2], "delete 1");
        assert!(logs.last().unwrap().contains("10 cycles done, 0 failed"));
    }

    /// Nothing happens before the start frame; a missing player position
    /// waits instead of spawning at the origin.
    #[test]
    fn waits_for_start_and_for_the_player() {
        let mut rec = Rec::default();
        let (t, logs) = run(&mut rec, None, 600 + 600);
        assert!(rec.ops.is_empty());
        assert_eq!(t.cycles(), 0);
        assert_eq!(logs.iter().filter(|l| l.contains("no player")).count(), 1);
        let mut rec = Rec::default();
        let (_, _) = run(&mut rec, Some([0.0; 3]), 599);
        assert!(rec.ops.is_empty(), "ran before the start frame");
    }

    /// A spawn without a handle counts as a failed cycle and the test
    /// still ends.
    #[test]
    fn failed_spawns_are_counted() {
        let mut rec = Rec {
            fail_spawn: true,
            ..Rec::default()
        };
        let (t, logs) = run(&mut rec, Some([0.0; 3]), 600 + 60 * 40);
        assert_eq!(t.cycles(), CYCLES);
        assert!(logs.last().unwrap().contains("10 failed"));
        assert!(rec.ops.iter().all(|o| o.starts_with("spawn")));
    }
}
