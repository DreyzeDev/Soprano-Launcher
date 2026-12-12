# Soprano optimization roadmap

Ordered by expected real-world impact. Nothing here is a promise: an item
moves from "measure" to "change" only when a run shows the effect
(`docs/SOPRANO_BENCHMARKING.md`). Evidence for each item is in
`docs/SOPRANO_PERFORMANCE_AUDIT.md`.

## Done (local, tested, not yet measured on hardware)

1. Warm manifest survives post-process, SDK-folder, overlay, controller and
   cache-size settings (audit C1).
2. Warm manifest survives worker-count and scheduling settings (C2).
3. Runaway-compile guard with replacement quarantine (C3, issue #576).
4. `soprano bench-report` with start-up timings from log timestamps (C7).
5. `scripts/compare-workers.ps1`: cold-cache worker comparison harness (S1), tested on a
   stand-in command only.
6. DirectStorage zlib failure diagnostics (#551, #559) and a differential test of the
   libdeflate build. The cause is still unknown.

7. The launcher's quick settings (upscaler, frame generation, Reflex, sharpening, texture
   detail, display mode and fields) no longer discard the warm manifest. Needs a
   `SOPRANO_WARM_MANIFEST=verify` run to confirm on hardware.
8. Settle waits and the pipeline drain summary logged at info level and read by
   `bench-report`; the DirectStorage failure line also re-reads the source.

9. Title barriers made full barriers are counted in every build and logged (audit, fourth pass).
10. The free-piece list of the placed-buffer heaps is a tested type; its scan was measured
    (synthetic) and left unchanged.
11. The zlib failure line ends in a verdict; the masked-wait hardware test states its real
    requirement. Hardware tests of the D3D12 set ran on the RTX 5060.

## Next, by impact

| Priority | Item | Why | Gate before changing code |
| --- | --- | --- | --- |
| 1 | Reproduce #576 on NVIDIA driver 616.x; then fix or retire `191ecaed66eea3b1.compute` | The only item here that crashes a run (device removal) | Hardware repro; guard log from a run |
| 2 | Cold-compile worker count on 24-thread / 32 GB PCs (S1) | A cold start compiles ~100k pipelines on 8 workers; if memory allows more, first-run time drops | Cold-cache runs at 8, 12, 16 workers, three each, peak commit recorded |
| 3 | Warm-start hold of 3 s (S2/C4) | Up to ~3.25 s on every warm start | A run showing what the title queues in those seconds |
| 4 | One manifest per identity; log why a manifest was rejected (#572 points 2-3) | Switching between two pipeline-affecting configs rebuilds everything each time | None, it is bookkeeping; needs a design for pruning |
| 5 | Normalise `SOPRANO_UPSCALER` to off/on in the identity | DLSS to FSR still discards the manifest | `SOPRANO_WARM_MANIFEST=verify` run showing pipelines are equal |
| 5b | Reproduce #551/#559 with the `zlib failure detail` line; then fix the read path or the decoder dispatch | Crashes at a fixed place for at least two users | A log containing the line, and the CPU model |
| 5c | A `--features diagnostics` run with `SOPRANO_CARD_TIMES` at a known route: read the `WHY_UNTOLD` counts (H1), settle reasons, free-piece counts of `heaps.rs` (H3) | The only way to learn whether queue overlap or allocator scans cost anything | A measurement build; not a game-play benchmark |
| 5d | Bisecting per-stage quarantine across runs | A graphics pipeline with two replaced stages quarantines both | Design review of the replacement lifecycle; a hardware repro of a graphics-stage runaway |
| 5e | A compile-time probe: create each replacement's pipeline under a job-object commit limit and report time and peak commit, on this driver; needs DXC to build the `.dxil` | The only way to find another #576-class shader before a player does, and to test the guard on real hardware | A hard memory limit before the first run; never unlimited |
| 5f | A hardware test of the masked value wait through the deferred list path | The default path is untested on hardware; the existing test drives the direct tables | Writing the test against `list/thin.rs`'s tables |
| 6 | Audit the unread subsystems: queues and fences, residency and VRAM budget on 8 GB, DirectStorage (#551, #559), shader translation CPU cost | Not inspected so far; most likely sources of frame-time wins | A frame-time capture that points at one of them (F9 panel, `SOPRANO_CARD_TIMES`) |
| 7 | Hash the executable off the start-up path or with `mmap`+`rayon` (C6) | Saves roughly the executable's size divided by hash speed per start | Time `identity_now` on a release build first |

## Not planned

- Cancelling a driver pipeline creation, terminating compile threads, or any
  fixed compile time limit: unsafe, and a limit would break valid long compiles.
- Lowering texture quality or evicting more aggressively to flatter a memory graph.
- Shortening waits (C5, the 50 ms poll) for gains below measurement noise.
