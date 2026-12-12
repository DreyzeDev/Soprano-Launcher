# Benchmarking Soprano

Rule: a number is only quoted with its kind, its conditions and its method.
If a run was not made, there is no number.

## Kinds

Every report states one of:

- **synthetic**: a constructed workload or a fixture log, not the title;
- **runtime-only**: the runtime on its own (translation, `prepare-shaders`,
  pipeline warm-up) without the title playing;
- **real game**: the title played on the runtime, on a copy you are entitled to run.

`soprano bench-report --kind <synthetic|runtime-only|game>` requires the
kind and prints it first. The unit tests of the report use synthetic log text;
they check the arithmetic, not performance.

## What a run gives you

The runtime already records, at info level, in its log (stderr):

- the title's present intervals every few seconds: shortest, median, 95th,
  99th percentile, longest, and the frame-to-frame change;
- pipeline worker counts, the warm manifest's size, how long the title was
  held for pipelines, device removals and compile-guard events.

Capture the log: `cmd /c ".\soprano.exe run <exe> --execute --console series-s 2> run.log"`
(or the launcher's own log). Then:

```powershell
.\soprano.exe bench-report run.log --kind game
```

Live, `SOPRANO_PERF_OVERLAY=1` (or F9) shows the frame rate, the 1% and 0.1%
low of the last minute, how busy the card and the processors are, and the
memory of the process and card. `SOPRANO_CARD_TIMES=1` adds per-frame time by
what ran, in the log.

Also read: the `settles:` line (ms per frame the submitting thread waited for the card, by
reason; reported as the mean and worst of the runtime's 5 s windows) and the last
`host pipelines: all made` line (pipelines made, loaded, skipped by the manifest, and worker
seconds translating, making and waiting). Those seconds are summed over workers, so they exceed
wall time when workers run together, and "making" includes translation, the host's description
and the driver compile. The settle wait is CPU time spent waiting; it is not a GPU-idle figure.
Queue-level, upload, mip and allocation figures exist only in a `--features diagnostics` build
(`SOPRANO_CARD_TIMES`); measure with that build separately and say so, as it is not the build
players run.

Start-up figures come from the log's own timestamps: time from the first log line to
the warm manifest loading, to the title's input being released, and to the first
present window. The first line is written after the command line is read, so it is
process start to within the runtime's own initialisation.

## What the report does not give

- **No overall 1% or 0.1% low.** The log holds each window's percentiles,
  not the frames, and percentiles of windows cannot be merged. The report
  gives the frame-weighted mean of window medians, the worst window's 99th
  percentile and the longest interval. For a true 1% low, read the F9 panel
  or capture frame times with a tool such as PresentMon.
- **No frame-generation figures.** The intervals are the title's own
  presents, so they are native frames. The rate frame generation outputs
  is shown separately by the F9 panel and must never be quoted as native.
- **No CPU, GPU or VRAM series.** Use the F9 panel or an external monitor
  and record them beside the run.

## Protocol for a comparison

1. Same machine, same driver, same game build, same save and route, same
   resolution, upscaler, frame-generation and sync settings. Write them down:
   GPU, driver, CPU, RAM, OS build, Soprano build id (logged as `soprano build`).
2. Separate **cold** (empty `SOPRANO_CACHE_DIR`) from **warm** (second start,
   manifest loaded: `warm manifest: N entries` in the report) runs. Never mix.
3. At least three runs per configuration; report each, not only the best.
4. Change one thing at a time. Thread-count settings
   (`SOPRANO_PIPELINE_WORKERS` and the like) no longer discard the manifest, so
   a warm comparison across them is valid.
5. For frame times use a fixed route of at least two minutes after the
   world has loaded and pipelines have drained (hold released).

## Worker-count comparison (cold compile)

`scripts/compare-workers.ps1` runs a command per worker count on an empty cache,
at least three times each, and writes `results.csv`: wall seconds, the highest private
memory and working set sampled, exit code and device-removal lines in the log.

```powershell
pwsh scripts\compare-workers.ps1 -Exe .\soprano.exe -Workers 8,12,16 -Runs 3 -Kind runtime-only `
  -CommandArgs 'prepare-shaders "F:\Games\Title" --pipelines --jobs {workers}' -OutDir .\bench-workers
```

`{workers}` is replaced in the arguments, and `SOPRANO_PIPELINE_WORKERS` is set for the
child. `prepare-shaders` sizes itself with `--jobs`; `soprano run` with the environment
variable. A configuration with any non-zero exit code or device removal is not a
candidate however fast it was. The result is pipeline-making time; it says nothing about
frame rate, and a faster cold compile must not be quoted as a performance gain in play.
The harness was tested only against a stand-in command, not against the game.

## Tests that run on a real adapter (no game)

These ignored tests need a D3D12 device and were run on the RTX 5060 (driver 32.0.16.1088):

```powershell
cargo test -p soprano-gpu --lib -- --ignored --exact copyback::readbacks::tests::readback_write_ranges_on_hardware --nocapture
cargo test -p soprano-gpu --lib -- --ignored --exact draw::every_rebound_stride_table_lives_until_the_list_is_released
cargo test -p soprano-gpu --lib -- --ignored --exact rr::convert::tests::conversions_on_one_list_share_the_ring_heap_until_the_list_is_released
$env:SOPRANO_DEFER_LISTS = '0'   # the masked-wait test drives the direct list tables
cargo test -p soprano-gpu --lib -- --ignored --exact list::wait_tests::wait32_mask_on_guest_queues --nocapture
```

They check runtime behaviour on the adapter. They are not benchmarks and not a game run. Synthetic
CPU microbenchmarks (`heaps::tests::free_list_cost`, upstream's `benchmark_*` in `soprano-shader`)
run in release with `--ignored --nocapture` and say nothing about frame time.

## Hardware validation checklist (RTX 5060 8 GB)

The PC used for development is this hardware (RTX 5060, i7-13700KF, 32 GB), but it has no game, so
none of the items that need one has been done. Record driver, build id and result for each.

- [ ] Driver 616.x: replay issue #576's start, with the shipped replacement present.
  Expect a `running away` error line and a quarantine file after it; the next start must
  log `shader replacement quarantined: its pipeline ran away` and no longer stall.
- [ ] Cold cache then warm cache start: `bench-report` shows manifest entries 0 then N,
  and the hold released far sooner the second time.
- [ ] Change `SOPRANO_PIPELINE_WORKERS` between two warm starts: the manifest must still load.
- [ ] 8 GB VRAM pressure: play a streaming-heavy route for 30 minutes with F9 on; note the
  card's memory against its budget, any texture-quality drops and any stalls.
- [ ] Revisit the DirectStorage failure location of #551 `(-2352, -5528, 7)`; on a failure keep
  the `zlib failure detail` line.
- [ ] Device-removal recovery: after one, the log names the creation running at the time.
- [ ] Long run: two hours, memory flat apart from caches.
- [ ] Frame generation on and off: compare the title's own present intervals (native) apart
  from the F9 panel's generated rate.

## Record template

```
kind: real game | runtime-only | synthetic
date, build id, driver, GPU/CPU/RAM/OS
settings: resolution, upscaler+mode, frame generation (off/2x...), cache cold|warm
route / scene and duration
runs: [typical interval ms, worst p99 ms, longest ms, uneven windows] x3
pipeline warm-up: workers, queued, held ms, manifest entries
events: device removals, runaway compiles, quarantined replacements
notes: anything that differed between runs
```

## Status

No measured results exist for Soprano yet: the maintainers' hardware (RTX 5060 8 GB,
i7-13700KF, 32 GB) has not been used for a run, and no real-game test has been done.
The upstream VODKA README's tables were measured by another author on other
hardware and are not Soprano results.
