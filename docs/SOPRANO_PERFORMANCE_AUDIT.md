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

Second pass, read in the parts named: `cardmem.rs` (budget figures and target),
`host.rs` `video_memory` (DXGI queries), `fence.rs` (wait paths), the DirectStorage
request path in `soprano-hle/src/modules/dstorage.rs` and `dstorage/store.rs`
(`wanted`), `soprano-deflate` (the wrapper and `build.rs`), and every driver
pipeline-creation site (`git grep Create*PipelineState`).

Third pass: `queues.rs` (design comments, switches, queue types), the settle documentation
and the synchronous-submission wait in `host.rs` (`settle`, `late`, `late_line`,
`Host::execute` region), `fence.rs` wait paths, `hostmem.rs` (accounting), `heaps.rs`
(`take`, `give`, pool layout), the header design of `mips.rs`, `mip_bias.rs`,
`pipeline.rs` (`shader`, `Shader`, `timed`), `pipeline/make.rs` (`say_drained`), the
launcher-setting table in `soprano-game/src/settings.rs`, the helper pipeline creation sites.

**Still not inspected:** the bodies of `list.rs`/`draw.rs` (command recording),
`barriers.rs` (2,163 lines), `texheap.rs`, `mips.rs` and `texevents.rs` beyond their design
comments, the dispatch code of `dlss.rs`, `dlssfg.rs`, `ffx.rs`, `xess.rs`, `streamline.rs`
and `rr/`, and the translation passes of `soprano-shader` (65k lines). No claim is made
about them; the three-pass audit above is a map, not a review of the whole runtime.

## Architecture as read from the source

- **Pipelines.** Every title pipeline (graphics, compute, mesh) is created through
  `pipeline/blobs.rs` (`pipeline/host.rs` lines ~1147, 1366, 1525, 1538), which names
  the blob by a hash of the host description, loads it from disk if present
  and otherwise makes it and writes it. The warm manifest maps title keys to blob
  names so warm starts skip describing pipelines. Helper pipelines of the layer's own
  small shaders (`host.rs`, `indirect.rs`, `planes.rs`, `rr/convert.rs`, `rt.rs`,
  `sharpen.rs`) are created directly.
- **VRAM.** One budget for the whole layer (`cardmem.rs`): DXGI `QueryVideoMemoryInfo`
  for the local and non-local groups, asked at the first call of each frame (and every
  50 ms when no frame begins), one lock-guarded cache for all readers. The target is the
  budget less max(budget/16, 256 MB). Cards under 10 GB budget share memory and keep
  512 MB of room when Ray Reconstruction or frame generation is on. Pools are classed
  (cache, placeable, title demand, required) and given up in that order. The layer
  does not call `MakeResident`/`Evict`; it sets residency priority only on its pool
  heaps (`poolheap.rs`) and not on placed resources (`mips.rs` notes the spec forbids it).
- **Synchronisation.** Fence waits use `WaitOnAddress` (`fence.rs`); the `sleep` calls
  in that file are in tests and in the fallback for systems without it.
- **Storage.** DirectStorage requests are served by `dstorage.rs`: read the source
  (`seek_read` through a pool of readers), then zlib (libdeflate by default,
  `SOPRANO_INFLATE=zlib` for zlib-rs) and/or BCPack, written into the title's
  destination. Only BCPack requests use the on-disk store (`store.rs`, `wanted`: "zlib
  alone is not stored").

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

## Third pass: GPU execution, memory, streaming, upscalers, translation

Findings are labelled **confirmed** (read in the source), **hypothesis** (needs a run), or
**design** (how it is built, not a defect).

### Queues and synchronisation (`queues.rs`, `host.rs`)

- **Design.** Two host queues, graphics and compute, plus a copy queue. The title's one
  graphics queue and four compute queues map to host queues `GRAPHICS` and `COMPUTE`: all
  four title compute queues share one host compute queue, in submission order.
  `SOPRANO_ASYNC_COMPUTE` is on by default, which makes the compute queue a true
  `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue (`queues::async_compute`); `SOPRANO_ONE_QUEUE=1`
  puts everything on the graphics queue. The queues wait for each other only for six named
  reasons (`WHY_TITLE`..`WHY_FETCH`), each placed by `Host::order`.
- **Design.** Submissions are sent ahead as "flights" and landed by a relay thread
  (`late()`, default on; `SOPRANO_GPU_TIMING` turns it off). The CPU waits for the card at
  six documented settle points (a synchronous submission of the layer's own, title memory a
  flight may write being read, a stale host-copy range, a memory-value wait nothing
  satisfies, a fence wait without an event, too many lists in the air).
- **Confirmed.** Fence waits are event or `WaitOnAddress` based; the `sleep` calls in
  `fence.rs` are in tests and in a fallback.
- **Hypothesis H1.** `WHY_UNTOLD` orders a send "behind every flight of the other queue"
  whenever a texture could be reached through a view picked from a heap, which the layer
  does not track. That is correct but conservative; how often it fires, and whether it costs
  overlap on this PC, is unknown. Its counters exist only in a `--features diagnostics` build
  (`queues::COUNTS`, `queues::line`).
- **Hypothesis H2.** The title's four compute queues share one host queue, so compute work
  the title meant to run concurrently on separate queues is serialised against itself.
  Whether it matters is unknown; it was the safe choice. Not a change to make without a trace.
- **Not found:** a redundant barrier, a needless submission or a wrong state transition.
  `barriers.rs` and the recording code were not read.

### Instrumentation gap (confirmed, fixed in part)

A release build logs at info and above only (`soprano-core/src/logging.rs`, `CAP`). Two
reports that matter most were debug lines, so a release log could not show them although
their counters run in every build:

- the time the submitting thread waited for the card in settles, per frame and by reason
  (`host.rs` `late_line`): now one `settles:` info line per 5 s report;
- the pipeline drain summary (`pipeline/make.rs` `say_drained`): pipelines made, loaded
  from blobs, skipped by the manifest, and worker seconds spent translating, making and
  waiting: now an info line when a batch of 10 or more drains.

`soprano bench-report` reads both. Everything else about queue waits, fence waits, uploads,
mip delays and allocation counts is still only in a diagnostics build, and none of it was
promoted: those lines are many and per frame, and a measurement build is the right place.

### Host memory (`hostmem.rs`, `heaps.rs`)

- **Design.** `hostmem.rs` is an account, not an allocator: atomic counters per pool and
  place, kept by private-data tags that release themselves when D3D12 destroys the object.
  It adds no allocation to a resource's life beyond the tag.
- **Design.** `heaps.rs` cuts the buffers a frame makes and lets go from 128 MiB heaps
  (`HEAP`), 64 KiB steps, buffers up to 32 MiB (`MOST`; larger are committed), from the
  fullest heap with room, with one empty spare per kind and the driver call made outside the
  lock. Committed buffers made every frame "keep the card at paging work" is the stated
  reason. Pieces are given back when the host destroys the buffer, after the submissions that
  name it have finished.
- **Hypothesis H3.** `take` scans each heap's free list with `iter().find` under one global
  mutex: linear in the free pieces of a fragmented heap, taken on the order of hundreds of
  times a frame. Not shown to cost anything; the free-piece counts are not logged. Changing
  the allocator needs a benchmark first (the rule for this stage).

### Mip streaming (`mips.rs`, design comment only)

One host texture per level-set change, detiled on the CPU into upload memory, copied on the
card and swapped at completion; completion needs every byte of a read's buffer to have
landed; a buffer is freed only when no request holds it. Kept textures are named by file
path hash, texinfo index and first level. **No defect established.** The failure mode of
issues #551 and #559 (a failed storage request) leaves a change incomplete; what that does to
the title is the title's own assertion. Hypotheses about repeated uploads or spikes need a
`--features diagnostics` run with `SOPRANO_CARD_TIMES`.

### Upscaler and settings propagation (confirmed, fixed)

`SOPRANO_UPSCALER`, `_UPSCALER_SCALE`, `_FRAME_GENERATOR`, `_FRAME_GENERATION`, `_REFLEX`,
`_SHARPENER`, `_SHARPENING`, `_TEXTURE_DETAIL`, `_FIRST_PERSON`, `_DISPLAY_MODE`,
`_FRAME_RATE`, `_TRAFFIC_DENSITY` and `_CROWD_DENSITY` are the launcher's quick settings that
only set fields of the title's settings block or answer to runtime modules
(`soprano-game/src/settings.rs`, `Target`). The mip bias changes dynamic samplers only
(`mip_bias.rs`: "static samplers in root signatures are not touched"), so they cannot change a
blob's name. They no longer discard the warm manifest: switching DLSS to FSR keeps it.
Screen effects (re-translate shaders), `SOPRANO_RESOLUTION`, `SOPRANO_HDR`, `SOPRANO_RR` and
`SOPRANO_MIP_BIAS` stay counted. **Needs a `SOPRANO_WARM_MANIFEST=verify` run on hardware to
confirm no entry differs after switching.** If one did, the cost is a pipeline made late,
which then corrects its entry.

### Shader translation cost (`pipeline.rs`)

- **Confirmed.** Every container is interned by its BLAKE3 (`shader`), and each of its
  translations (`translated`, `unreplaced`, `quad`) is a `OnceLock`, so one program is
  translated once per run however many pipelines use it; a second thread asking waits for the
  first (`timed`, counted apart in `TRANSLATION_NS[1]`).
- **Confirmed.** The disk shader cache covers translations across runs (`shader_cache.rs`,
  not read in full).
- **Not established.** Which translation passes cost most. The drain line now gives translation
  seconds against making seconds per run; a per-pass profile needs Tracy
  (`soprano-tracy`, the `shader translation` zones exist).

### Compile guard, helper shaders and per-stage quarantine

- **Helper pipelines** (`host.rs` heap scatter and others, `indirect.rs`, `planes.rs`,
  `rr/convert.rs`, `rt.rs`, `sharpen.rs`) are built from fixed HLSL in the repository
  (compiled with FXC at run time), so title data cannot change them. No runaway through them
  is known. Watching them with the guard would need a call at about ten sites and would only
  log; not done, because there is nothing to show it is needed.
- **Per-stage quarantine is not identifiable from the signal.** A graphics pipeline is created
  by one `CreateGraphicsPipelineState` call that compiles every stage; the process memory
  cannot say which stage grew. A compute pipeline has one shader, so the #576 case is exact.
  Telling stages apart would need a bisecting policy across runs (quarantine one stage,
  see whether the next run still runs away), which changes the replacement lifecycle and is
  proposed, not built.

## DirectStorage zlib failures (issues #551, #559)

Two reporters see `request failed: zlib ... hr=0x8007000d` on a valid stream, followed by
the title's assertion at `+0x4da6315`, repeatably at one place in the world. One
decoded the same 319,064 bytes outside the runtime with libdeflate 1.27 and Python's zlib
without error; the other stopped the crash by selecting zlib-rs and deleting the cache.

What the source and tests establish:

- The failing requests have `options=0x1` (zlib only). Those never use the on-disk
  store, so **the DirectStorage cache is not a cause** (`store.rs` `wanted`).
- **This build of libdeflate decodes correctly on the development PC.** The new
  `soprano-deflate` tests compare it with zlib-rs streams across 15 sizes (including
  458,752 and 655,360, from the issues), five data kinds, seven level and strategy
  combinations, plus 1,048,576 and 3,866,624 bytes, trailing bytes, damaged, cut and
  too-small cases: all agree. That is not proof for every CPU: the issues are on an
  i5-12600K and a Core Ultra 9 285K.
- That leaves the **bytes the request read** (offset, size, the reader handle) and the
  decoder on those CPUs. Nothing in the source distinguishes them.

Done: when a zlib request fails, the log now has a `zlib failure detail` line: backend,
source length, first and last eight bytes, BLAKE3 prefix, what libdeflate and zlib-rs each
return for the same bytes (decoded into scratch memory), and `reread=`: the source read again
from the file and compared with what the decoder was given (`identical`, `DIFFERENT (first
difference at byte N)`, or the second read's failure). Reading it: decoders disagree, a decoder
fault; both refuse and `reread=identical`, the bytes are the file's and not a transient read
fault; `reread=DIFFERENT`, the first read was wrong. Not done: a fix, because the cause is not
known. Source reads use `ReOpenFile` handles per worker and `seek_read` with an explicit
offset; nothing in them explains wrong bytes. Needs a reproduction with the new line.

## Compile guard review (issue #576)

- **Coverage:** all title pipelines pass `blobs::call("make")` and are watched. The layer's
  own helper pipelines are not (small, fixed shaders). A non-replacement title shader is
  watched and reported, with nothing to quarantine.
- **Quarantine:** a pipeline's replaced stages are all quarantined together, even if only
  one was the cause. It is applied at `shader_replace::read` from `<cache>/pipelines`, which
  `soprano run` and `prepare-shaders` both set before reading the folder, so both honour it;
  `soprano translate` has no cache folder and ignores it. The replacement identity follows
  from the filtered set, so the manifest stays consistent.
- **Overhead:** one lock, one push and one record clone per creation, and a thread that
  wakes once a second; unmeasured, expected far below a compile's milliseconds.
- **Not proven:** that the 8 GiB growth rule fires on the real NVIDIA runaway. The tests
  are simulated.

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
| `cargo test -p soprano bench` | 10 passed |
| `cargo test -p soprano-deflate` | 4 passed (differential decode test, synthetic data) |
| `cargo test -p soprano-hle` | 107 passed, 2 ignored |
| `scripts/compare-workers.ps1` against a stand-in command | passing and failing runs recorded correctly (synthetic; the game was not run) |
| `cargo clippy -p soprano-gpu -p soprano --all-targets` | no warnings in changed code (older warnings exist elsewhere) |
| Real NVIDIA hardware | **not run** |
| Real game | **not run** |
