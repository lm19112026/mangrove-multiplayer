# Mangrove Multiplayer

An experimental multiplayer layer for the [Mangrove](https://github.com/lm19112026/mangrove) runtime: a game
server, a client DLL that Mangrove loads, headless bots, a console window and the wire protocol they share.

## Status

Experimental. Clients can join a server and the world state (time, weather, players, vehicles, chat) is
synchronised. Player models are not yet spawned in the game: the client-side code for that exists but depends
on per-build data that you have to supply yourself. No game files, offsets or other title data are included in
this repository.

## License

GPL-3.0-or-later (see `LICENSE`). `mm-game` links `mangrove-pe` from the Mangrove repository, which is GPL-3.0.

## Build

Requires the Rust toolchain pinned in `rust-toolchain.toml` (installed automatically by rustup) and network
access to fetch the `mangrove-pe` git dependency.

    cargo build --workspace
    cargo test --workspace

The client DLL targets Windows. Cross-compiling from macOS uses the `x86_64-pc-windows-gnullvm` target with the
linker script in `tools/macos/gnullvm-cc.sh` (needs Homebrew LLVM/lld and mingw-w64):

    cargo build --release -p mm-client --target x86_64-pc-windows-gnullvm

Use `cargo fmt` per crate; do not run `cargo fmt --all` (it would also format the git dependency's workspace
if a local path override is in use).

## Run

Server (binds UDP `0.0.0.0:30120` by default; see `--help` for all options):

    cargo run --release -p mm-server -- --help

Bots (headless clients that walk routes, for load and latency tests):

    cargo run --release -p mm-bot -- --help
    cargo run --release -p mm-bot -- --count 3          # add --server <host:port> for a non-default address

Console window (optional, shows logs and per-client statistics of all parts):

    cargo run --release -p mm-console                    # listens on 127.0.0.1:30199
    mm-server --console 127.0.0.1:30199
    mm-bot --console 127.0.0.1:30199 --count 3

## Client switch

Mangrove loads the client DLL through one environment variable:

    MANGROVE_MP="<path of mm_client.dll>;server=192.0.2.10:30120;name=player1;console=127.0.0.1:30199"

Everything after the first `;` is a list of `key=value` pairs passed to the client. Unknown keys are reported
once in the log. All options default to off. See `docs/switches.md` for every key and environment variable.

## Design overview

| crate | role |
|---|---|
| `mm-protocol` | message types, binary codec and position/rotation quantisation shared by all parts |
| `mm-net` | transport over UDP, plus a link simulator (latency, jitter, loss) for tests |
| `mm-sim` | clock synchronisation, snapshot interpolation and lag compensation |
| `mm-server` | the 20 Hz authoritative server: sessions, interest management, validation, vehicles, world state |
| `mm-bot` | headless bots and route record/replay; used for load and latency tests |
| `mm-client` | the client DLL loaded by Mangrove through `MANGROVE_MP` (net thread, per-frame tick, proxies) |
| `mangrove-mp-api` | the C ABI between Mangrove and the client DLL |
| `mm-game` | tools that read per-build game data supplied by the user (memory scanner, pointer chains, native discovery) |
| `mm-log` | log forwarding and wire format for the console window |
| `mm-console` | native desktop window (egui) that shows logs and statistics of all parts |

`routes/circle.jsonl` is a recorded walking route used by the bots and the latency test.
