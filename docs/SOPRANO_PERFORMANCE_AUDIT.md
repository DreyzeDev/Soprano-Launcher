# Soprano performance audit

Status: **partial, source-based.** No game, GPU capture or profiler run was
available, so nothing below is a measured speed-up. Each item says how it is
known. Soprano is a renamed and modified fork of VODKA; the runtime is the
workspace under `crates/` and `apps/soprano`, and the launcher is `launcher/`.

## What was and was not inspected

Read in full or traced: `pipeline/manifest.rs`, the worker sizing, throttling and
hold logic in `pipeline/make.rs`, the call tracking in `pipeline/blobs.rs`,
`shader_replace.rs` (loading, apply, identity), the launcher's updater and the
managed-variable list, the log format (`soprano-core/src/logging.rs`) and the
frame-interval line (`soprano-gpu/src/host.rs`, `Meter::intervals_line`).

**Not inspected in this pass:** D3D12 command submission and queues, fences and
barriers (`queues.rs`, `fence.rs`, `barriers.rs`), residency and VRAM budgeting
(`cardmem.rs`, `hostmem.rs`, `heaps.rs`), texture streaming, DirectStorage
(`soprano-hle/src/modules/dstorage`), DLSS/FSR/XeSS and frame-generation paths,
shader translation CPU cost (`soprano-shader`). They are 140k+ lines, and no
claim is made about them.

## Confirmed by source

| # | Finding | Evidence | Severity | Status |
| --- | --- | --- | --- | --- |
| C1 | The warm manifest was discarded by settings that cannot change a pipeline (DLSS/FSR/XeSS folders and presets, overlay theme, controller and DirectStorage-cache settings). Every start after such a change re-described ~100k pipelines. | `manifest.rs` `RUNTIME_ONLY`/`affects_blobs`; readers of each variable are only in `dlss.rs`, `streamline.rs`, `ffx.rs`, `xess.rs`, `xefg.rs`, `overlay`, `gameinput`, `dstorage/store.rs` | Medium (start-up) | **Fixed**, test `post_process_and_peripheral_switches_keep_the_manifest` |
| C2 | The same for the tuning knobs users are told to change: `SOPRANO_PIPELINE_WORKERS`, `SOPRANO_IN_WORLD_PIPELINE_WORKERS`, `SOPRANO_SUBRENDER_WORKERS`, `SOPRANO_THROTTLE_NV_COMPILER`, `SOPRANO_NV_COMPILER_PRIO`, `SOPRANO_WAIT_PIPELINES`, `SOPRANO_LAZY_PIPELINES`. Trying a different worker count threw the manifest away. | single readers in `pipeline/make.rs` (thread counts, priorities, when pipelines are made) and `apps/soprano/src/subrender.rs` (recording threads) | Medium (start-up, and it taxes every tuning experiment) | **Fixed**, test `thread_count_and_scheduling_switches_keep_the_manifest` |
| C3 | The commit/RAM throttle limits how many workers run, so it cannot help when one pipeline creation runs away (issue #576: one compute pipeline, driver memory +2.5 GB/s, device removed after ~5 min). | `make.rs` `wait_for_commit_headroom` only applies to `worker >= 2` | High (crash) | **Mitigated** by `compile_guard.rs` (next run only) |
| C4 | After a warm start the title is held until the queue has been empty for `HOLD_EMPTY` = 3 s, and the check runs every 250 ms. | `make.rs` `HOLD_EMPTY`, `progress()` | Low-medium (start-up, up to ~3.25 s per warm start) | Open, see "Suspected" |
| C5 | `wait_until_all_made` polls every 50 ms instead of being woken when the queue drains. | `make.rs` | Negligible (<= 50 ms per call) | Not worth changing |
| C6 | The manifest identity includes a hash of the whole executable, hashed on the calling thread at start. Any rebuild invalidates every manifest, by design; the hash costs file-size / hash-speed at each start. | `manifest.rs` `exe_hash`, `identity_now` | Low | Open, unmeasured |
| C7 | The runtime had rich diagnostics (F9 panel, `SOPRANO_CARD_TIMES`, a present-interval log line) but no way to compare two runs the same way. | `overlay/perf.rs`, `cardzones.rs`, `host.rs` | Process | **Added** `soprano bench-report` |

## Suspected, not proven

- **S1, compile concurrency on a 24-thread CPU.** For an i7-13700KF (24 logical)
  with 32 GB: `default_workers_for` = min(24*3/4, `memory_cap`(32 GB) = 8) = 8,
  `hold_workers_for` = 8, and in play `(24/6).clamp(1,3)` = 3. The cap of 8 was set
  after out-of-memory and pagefile thrash reports (#239; ~400-600 MB of driver
  memory per worker). Whether 10-12 workers shorten a cold compile on this PC
  without memory pressure is unknown. It is a measurement to make, not a change:
  use `SOPRANO_PIPELINE_WORKERS=<n>` (which no longer discards the manifest) and
  `bench-report`, cold cache, three runs per value.
- **S2, the 3 s hold (C4).** It may exist so that the title can queue more
  pipelines before the hold ends. Shortening it without a reproduction risks a
  burst of compiles during play. Needs a game run with `bench-report`.
- **S3, per-pipeline bookkeeping.** `blobs::call` now also takes a lock and pushes a
  record per pipeline creation (the guard). At ~100k creations this is
  microseconds against compiles of milliseconds; not measured.

## Open from earlier work

- Issue #576 root cause is in the NVIDIA driver (one `CreateComputePipelineState`
  that does not return). VODKA/Soprano control which program is compiled and how
  many run at once; they cannot cancel the call safely. The guard quarantines the
  replacement for the *next* run. A hardware reproduction on driver 616.x is still
  needed, then either a fixed replacement or a `RETIRED` entry for
  `191ecaed66eea3b1.compute`.
- Issue #572 point 2 (one manifest per identity) and point 3 (log which identity
  part changed on rejection) are not done.
- `SOPRANO_UPSCALER` stays in the identity because `off` unhooks the title's own
  upscaler; normalising the value to off/on is a safe follow-up.
  `SOPRANO_UPSCALER_SCALE` needs a `SOPRANO_WARM_MANIFEST=verify` run.

## Test and validation record

| Command | Result |
| --- | --- |
| `cargo check --workspace` | passes |
| `cargo test -p soprano-gpu --lib` | 301 passed, 0 failed, 11 ignored |
| `cargo test -p soprano bench` | 6 passed |
| `cargo clippy -p soprano-gpu -p soprano --all-targets` | no warnings in changed code (older warnings exist elsewhere) |
| Real NVIDIA hardware | **not run** |
| Real game | **not run** |
