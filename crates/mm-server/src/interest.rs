//! Interest management: a uniform grid of 200-unit cells over x/y, rebuilt
//! each tick. One unit is one metre; wire positions are millimetres, so a
//! cell is 200 000 mm.
//!
//! A query scans the cells covering the radius around a position (3x3 for
//! radius <= 200 m, 5x5 for 400 m) and checks the exact distance.

use std::collections::HashMap;

use mm_protocol::NetId;

/// Cell size in millimetres (200 units, 1 unit = 1 m).
pub const CELL_MM: f32 = 200_000.0;

/// Cell key (x, y) and the entries inside one cell.
type CellKey = (i32, i32);
type Cell = Vec<(NetId, [i32; 3])>;

pub struct InterestGrid {
    cells: HashMap<CellKey, Cell>,
}

/// Indexes `(net_id, position in mm)` entries into the grid.
pub fn rebuild(entries: impl Iterator<Item = (NetId, [i32; 3])>) -> InterestGrid {
    let mut cells: HashMap<CellKey, Cell> = HashMap::new();
    for (id, pos) in entries {
        cells.entry(cell_of(pos)).or_default().push((id, pos));
    }
    InterestGrid { cells }
}

fn cell_of(pos: [i32; 3]) -> (i32, i32) {
    (
        (pos[0] as f32 / CELL_MM).floor() as i32,
        (pos[1] as f32 / CELL_MM).floor() as i32,
    )
}

impl InterestGrid {
    /// Net ids within `radius_mm` of `pos_mm`, excluding `exclude`.
    pub fn query(&self, pos_mm: [i32; 3], radius_mm: f32, exclude: NetId) -> Vec<NetId> {
        let k = ((radius_mm / CELL_MM).ceil() as i32).max(1);
        let (cx, cy) = cell_of(pos_mm);
        let mut out = Vec::new();
        for dx in -k..=k {
            for dy in -k..=k {
                let Some(list) = self.cells.get(&(cx + dx, cy + dy)) else {
                    continue;
                };
                for (id, pos) in list {
                    if *id == exclude {
                        continue;
                    }
                    let d = dist_mm(*pos, pos_mm);
                    if d <= radius_mm {
                        out.push(*id);
                    }
                }
            }
        }
        out
    }
}

/// Distance between two mm positions.
pub fn dist_mm(a: [i32; 3], b: [i32; 3]) -> f32 {
    let dx = (a[0] - b[0]) as f32;
    let dy = (a[1] - b[1]) as f32;
    let dz = (a[2] - b[2]) as f32;
    (dx * dx + dy * dy + dz * dz).sqrt()
}
