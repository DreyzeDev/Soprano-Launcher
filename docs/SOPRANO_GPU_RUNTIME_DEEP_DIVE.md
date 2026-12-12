# Soprano GPU runtime: how it is built

This explains how the graphics runtime executes work, as read from the source. It is not a
review of every file. Each section says what was read and what was not. Findings and figures
are in `SOPRANO_PERFORMANCE_AUDIT.md`; how to measure is in `SOPRANO_BENCHMARKING.md`.

Soprano is a modified fork of VODKA, which is a fork of `larp`. Most of this design is theirs;
the notes mark where a choice is upstream's stated, measured reason.

## 1. The shape of the problem

The title was written for a console. Its GPU commands, barriers, memory and storage calls
arrive at the runtime in the console's form, and the runtime has to give the PC's D3D12 device
work that means the same. Three consequences drive most of the design:

- the title's memory is ordinary host memory the card must see, so the runtime keeps **host
  copies** of title memory on the card and brings what the shaders wrote back (`shadow.rs`);
- the title orders its work by its own fences, barriers and value waits, and the runtime must keep
  that order without adding more than it needs;
- the title asks for thousands of resources and pipelines a second while it streams, so creation
  and destruction have to be cheap.

## 2. Queues and submission (`queues.rs`, `queue.rs`, `host.rs`, `list.rs`)

- **Host queues.** A graphics queue, a compute queue and a copy queue. The title has one graphics
  queue and four compute queues; its compute queues' submissions all run on the one host compute
  queue, in the order submitted. By default that host queue is a true `COMPUTE` queue
  (`SOPRANO_ASYNC_COMPUTE`, on); `SOPRANO_ONE_QUEUE=1` puts everything on the graphics queue.
  Copies the title says are final, and that nothing still to run depends on, go to the copy queue.
- **Ordering between queues** is by `ID3D12CommandQueue::Wait` on the other queue's fence, placed
  only for six named reasons (`WHY_TITLE`, `WHY_SHARED`, `WHY_SEND`, `WHY_UNTOLD`, `WHY_SETUP`,
  `WHY_FETCH`). The conservative one is `WHY_UNTOLD`: where a texture could be reached through a
  view picked from a heap by a computed index (not tracked), a send waits behind every flight of
  the other queue.
- **Flights.** With `late()` (default) a submission is sent while the card still runs earlier
  ones; a relay thread lands flights in order (merges what shaders wrote to host copies, does
  read-backs, bottom-of-pipe writes and fence signals). The submitting thread **settles** (waits
  for the card) at six points: a synchronous submission of the layer's own, title memory a flight
  may write being read, a stale host-copy range, a memory-value wait nothing satisfies, a fence
  wait without an event, and too many lists in the air.
- **Deferred lists.** By default (`SOPRANO_DEFER_LISTS`, on) the title's list calls are written
  down (`list/thin.rs`) and replayed into a host list at submission, so a title list has no host
  list while it is recorded. Tests that drive the direct tables need `SOPRANO_DEFER_LISTS=0`.
- **Command allocators** (`allocators.rs`) are pooled per thread and frame, leased per list, and
  reset only when every lease is back.
- **Fences** wait by event or `WaitOnAddress`; there is no sleep-polling on the GPU path.

*Not read:* the bodies of `list.rs` and `draw.rs`, the lock order across `host.rs`.

**Open questions, none measured:** how often `WHY_UNTOLD` fires; whether serialising the title's
four compute queues onto one host queue costs overlap. Both need a `--features diagnostics` build
(`queues::line`), which is not the build players run.

## 3. Barriers (`barriers.rs`)

The title states its orderings as enhanced-barrier groups. Each call becomes one `Barrier` call:
buffer entries as global barriers (entries that order nothing are dropped, exact duplicates joined),
texture entries as texture barriers on the host textures, with the title's own layouts. The layer
keeps no state per resource; the title's records say it. A depth texture's unordered access goes
through a colour twin with copies at the barriers that enter and leave it. A value outside the
title's mappings, or a group of an unknown type or size, becomes a **full barrier**; that count is
now kept in every build.

## 4. Memory

- **Budget (`cardmem.rs`).** One budget for the whole layer, from DXGI `QueryVideoMemoryInfo`
  asked at the first call of a frame (and every 50 ms with no frame). Target: budget less
  max(1/16, 256 MB). Cards under 10 GiB share memory and keep 512 MB of room when Ray
  Reconstruction or frame generation is on. Pools are classed (cache, placeable, title demand,
  required) and given up in that order. The layer does not call `MakeResident` or `Evict`.
- **Account (`hostmem.rs`).** Atomic counters per pool and place, kept by private-data tags that
  release themselves when D3D12 destroys the object. It is not an allocator.
- **Placed buffers (`heaps.rs`).** 128 MiB heaps, 64 KiB steps, buffers up to 32 MiB, first fit in
  the fullest heap that has room, one spare empty heap per kind, the driver call made outside
  the pool lock. The free-piece list is a type of its own (`FreeList`, tested against a bitmap
  model). Its worst-case scan is under a microsecond on this CPU.
- **Placed textures (`texheap.rs`).** D3D12 Memory Allocator pools; blocks of 64 MiB, or 32 MiB
  under a 10 GiB budget; textures of 128 KiB or less on 4 KiB placement; a heap is made only
  while the budget allows.

## 5. Mip streaming (`mips.rs`, design comment read)

A mip level set lives on the card only, under a handle. A change reads its bytes into a buffer,
detiles them on the CPU into upload memory, uploads into a host texture of its own, and at
completion copies the kept levels from the previous texture and swaps. Changes of one handle
complete in order. A buffer's memory is held until every byte has landed and every request that
names it has ended. Kept textures are named by file path hash, texinfo index and first level.
*Not read:* the code, `texevents.rs`. No defect established.

## 6. Storage (`soprano-hle/src/modules/dstorage.rs`)

A request reads its source through a pool of per-worker handles (`ReOpenFile`, `seek_read` at an
explicit offset), inflates (libdeflate by default, `SOPRANO_INFLATE=zlib` for zlib-rs) and/or
unpacks BCPack, and writes into the title's memory in place. Only BCPack requests use the on-disk
store. On a zlib failure the log has a `zlib failure detail` line with a verdict; see the audit for
what is and is not known about issues #551 and #559.

## 7. Shader translation and pipelines

- Every container is interned by its BLAKE3; each translation is a `OnceLock`, so a program is
  translated once per run. A disk shader cache covers runs.
- Every title pipeline is created through `pipeline/blobs.rs`: named by a hash of its description,
  loaded from disk if present, made and written otherwise. The **warm manifest** maps title keys
  to blob names so a warm start skips describing pipelines; its identity counts only what can
  change a description (`manifest.rs`, `RUNTIME_ONLY`).
- Workers: three quarters of the logical processors, capped by RAM (8 on 32 GB), 3 in play on 24
  threads; the throttle drops to two while commit or free RAM is low.
- The **compile guard** (`compile_guard.rs`) watches one pipeline creation at a time and
  quarantines the replacement it held if the process grows by 8 GiB; it cannot cancel the driver.

## 8. Upscalers and frame generation

DLSS, FSR and XeSS answer the title's own FidelityFX upscale path (`dlss.rs`, `ffx.rs`, `xess.rs`);
frame generation is `dlssfg.rs`, `fsrfg.rs`, `xefg.rs`. The settings reach the runtime through one
shared `settings.rs`. They do not change a pipeline's description and no longer discard the warm
manifest. *Not read:* the dispatch code, formats and transitions of any of them.

## 9. Known costs and unverified hypotheses

| Item | Status |
| --- | --- |
| Free-piece scan in `heaps.rs` | measured synthetic: under 1 us worst case; not a cost |
| Translation per shader | synthetic: sub-millisecond to about 1 ms; real figure is `translating_s` |
| `WHY_UNTOLD` orders behind every flight | hypothesis; needs a diagnostics build |
| Four title compute queues on one host queue | hypothesis |
| Driver compile of ~100k pipelines on 8 workers | hypothesis; `compare-workers.ps1` |
| 3 s hold after a warm start (`HOLD_EMPTY`) | hypothesis |
| In-place decode into title memory under concurrent writers | hypothesis (#551, #559) |
| #576 runaway compile | not reproduced; driver 616.92 vs 610.88 on the PC used for the audit |
