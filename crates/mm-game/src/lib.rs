//! The memory scanner: find f32 triples in the title's writable
//! memory that move like a player position between two snapshots.
//!
//! `writable_regions` walks the whole address space with `VirtualQuery`
//! (PAGE_READWRITE only, regions above 1 GiB skipped); `take` copies those
//! regions through the API table's `read`; `triples`/`filter` compare the
//! copies as f32 triples on 4-byte alignment.
//!
//! Memory budget: when the copies together exceed 4 GiB they go to raw
//! files in the cache directory (`MM_SCAN_CACHE`, default
//! `$HOME/Library/Caches/mm-scan/`) and the in-memory copies are dropped; the
//! comparison then reads the files back. The files are deleted after the
//! scan. The path comes from env or the default, never a hardcoded
//! repository path.
//!
//! The parts that need Windows (the `VirtualQuery` walk) are
//! `cfg(windows)` and gated behind the `scan-win32` feature; everything
//! else compiles and tests on every host.

pub mod chain;
pub mod natives;
pub mod scan;
