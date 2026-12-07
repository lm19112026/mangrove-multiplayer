# Switches of the multiplayer client

All default off. Paths and ports never live in code .

## `MANGROVE_MP` (Mangrove side)
`MANGROVE_MP=<path of mm_client.dll>;<args>`; the args go verbatim to `mm_init`.

## Args (`;`-separated `key=value`, unknown keys are an error logged once)
| key | meaning |
|---|---|
| `server=host:port` | the server; without it the client only shows "no server" |
| `name=<text>` | the player name for `Hello` |
| `link=<latency>/<jitter>/<loss>` | a simulated link in front of the connection, e.g. `link=100/20/0.02` (one-way ms, ms, 0..1) |
| `scan=<mode>` | game-data scans (below) |
| `console=host:port` | mirror the client's log and status numbers to an `mm-console` window (see "Console window"); `MM_CONSOLE` is the env alternative |
| `native_rva=<hex>;native_len=<n>;native_expect=<hex bytes>` | detour the registration routine at that RVA; `find-natives` prints ready `candidate args:` lines |

## Scan modes (`scan=`)
| mode | frames | input | output (`MM_SCAN_CACHE`, default `$HOME/Library/Caches/mm-scan/`) |
|---|---|---|---|
| `position` | 290 299 400 690 | replay an input script | `position-<t>.txt`: survivors with values; log line says what to do next |
| `position-wide` | same | same | the 0-survivor fallback rule (0.5-30 m, dz < 2) |
| `position-4`, `position-4-wide` | + 850 | replay an input script | the >50-survivor rule (fourth walk) |
| `chain` | 300 | `MM_SCAN_ADDRS=<survivor file>` | `chain-<t>.txt`: `addr global_rva=.. offsets=[..] pos_offset=..` |
| `pools` | 300 | `MM_SCAN_ADDRS` (or `MM_SCAN_VTABLE=<hex>`) | `pools-<t>.txt`: pool base/stride/hits |
| `locomotion` | 299 350 380 450 480 550 590 650 | `MM_SCAN_OBJECT=<hex object start>`, replay an input script | `locomotion-<t>.txt`: blend and heading field offsets |

## Environment
| variable | meaning |
|---|---|
| `MM_GAME_TOML` | the build TOML (`[natives]`, `[player_pos]`); default: the single `*.toml` in `<cache>/builds/` |
| `MM_SCAN_CACHE` | the cache directory |
| `MM_STATS=1` | overlay lines: rtt, jitter, loss, throughput, clock offset, snaps, own position, per-proxy lag/delay/jitter |
| `MM_CONSOLE=<host:port>` (`1` = default address, `0`/`off` = off) | the console address for client, server and bots when no `console=` / `--console` is given; `MM_CONSOLE_NAME` overrides the source name |
| `MM_NATIVE_PROBE=1` | the probe loop (`probe.rs`): one candidate native per `MM_PROBE_GAP` frames, results in `probe-results-<t>.txt`, a crash leaves `probe-inflight.txt` and the hash is skipped next run (`probe-crashers.txt`) |
| `MM_PROBE_START` `MM_PROBE_GAP` `MM_PROBE_FROM` `MM_PROBE_COUNT` | first frame (600), frames between calls (30), candidate window (0, 50) |
| `MM_PROBE_HASHES` `MM_PROBE_COLS` `MM_PROBE_ARGS` `MM_PROBE_MODEL` `MM_PROBE_POS` | named hashes first; which captured columns are (hash, handler) (`0,1`; rcx rdx r8 r9); the argument block (`0,model,x,y,z,h,0,0`); the model hash; a test position when the chain gives none |
| `MM_SPAWN_TEST=1` | spawn 5 m ahead, move 10 m, delete, 10 times (needs the TOML RVAs); `MM_SPAWN_MODEL=<hex>` |

## Server and tools
`mm-server` and `mm-bot` take their options on the command line (`--help`). `find-natives <exe>` is the static
registration finder. Use `cargo fmt` per crate as needed.

## Console window (`mm-console`)
Optional and off by default. `mm-console [--listen 127.0.0.1:30199]` is a native desktop window (eframe/egui,
MIT/Apache-licensed; runs natively on the host, outside any compatibility layer) that shows the log lines of all MM parts. Start it first; sources
connect to it and reconnect by themselves when either side restarts.
- Sources: client `console=127.0.0.1:30199` in the `MANGROVE_MP` args (shown as `client:<name>`), server and bot
  `--console 127.0.0.1:30199` (shown as `server` / `bot`), or `MM_CONSOLE=127.0.0.1:30199` for all. Pass the address to each part you start.
- Window: columns time (UTC), source, level, target, message; filters for level, source (checkboxes in the right
  panel) and text search (message, target, source); pause, auto-scroll, clear, select (click, ctrl/shift-click),
  copy selection, save (tab-separated, filtered, to the path in the box). The right panel also shows per client
  rtt, jitter, loss, clock offset, players and snaps (the `MM_STATS` numbers, sent about once a second).
- Never stalls a part: lines go to a bounded queue (4096 frames, oldest dropped) and a background thread
  connects, reconnects and writes; with no console listening the cost is one short mutex lock per line
  (test `crates/mm-client/tests/console_no_stall.rs`: `mm_tick` p99 unchanged with an unreachable console).
- Wire format v1 (`mm-log`): one JSON object per line, first a `{"k":"hello","v":1,"source":"..."}`, then
  `{"k":"log","t":<ms>,"level":"info","target":"..","msg":".."}` and `{"k":"stats","t":..,"rtt_ms":..,..}`.
  A different version is rejected, malformed lines are skipped.
