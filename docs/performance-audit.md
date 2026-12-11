# Soprano Launcher performance audit (in progress)

Status: partial. Only the items below were actually inspected; nothing here is a
benchmark result. No game, GPU run or profiler capture was available in this
session, so every finding is from source reading and unit tests.

## Inspected

- `crates/soprano-gpu/src/pipeline/manifest.rs` (whole file): warm manifest identity, file format, atomic write.
- Readers of every launcher-managed `SOPRANO_*` variable (grep over `crates/` and `apps/`).
- `crates/soprano-gpu/src/dlss.rs` (`wanted`), `cardmem.rs` (`upscaler_on`) for gating behaviour.
- Open issues #572, #576 (text only; logs not reproduced).
- Repo size: ~291k lines of Rust; `soprano-gpu` 143k, `soprano-shader` 65k, `soprano-hle` 36k.

## Confirmed

1. **Warm manifest discarded by unrelated settings (issue #572).** The identity
   hashes every `SOPRANO_*`/`VKD3D_*` variable not in `RUNTIME_ONLY`. SDK paths,
   DLSS preset/INT8, overlay theme, controller and streaming-cache variables
   were hashed although their only readers are the upscaler loaders, overlay,
   input modules and the DirectStorage cache. Changing them forced a full
   re-description of ~100k pipelines. **Fixed** in this branch (18 names added,
   regression test `post_process_and_peripheral_switches_keep_the_manifest`).
   Expected effect: fewer full warm-up passes after launcher setting changes.
   Not benchmarked.

## Not changed on purpose

- `SOPRANO_UPSCALER`: `off` unhooks the title's own upscaler (`run.rs:362`), so
  it can change behaviour. A safe fix normalises the value to off/on before hashing.
- `SOPRANO_UPSCALER_SCALE`: render-size effect on pipelines unproven. Needs a
  `SOPRANO_WARM_MANIFEST=verify` run on a real install.

## Suspected, unverified

- Issue #576: a 173 KB replacement compute shader (`191ecaed66eea3b1`) makes the
  driver compile grow past 128 GB until device removal. A watchdog on
  commit growth per compile (not a time limit) is a candidate; needs the repro.
- Single manifest file per build means switching between two pipeline-affecting
  configs rewrites it each time; per-identity manifests (issue #572 point 2) would help.
- Logging which identity part changed on rejection (#572 point 3) is missing.

## Remaining

Shader compile watchdog, VRAM budget on 8 GB cards, DirectStorage queue
(issues #551, #559), frame pacing, CPU hot-path profiling and the benchmark
harness are not started.

## #576 runaway driver compile: investigation and mitigation

**Root cause (from source and the issue's logs, not reproduced on hardware).**
One `CreateComputePipelineState` for the replacement compute shader
`191ecaed66eea3b1` (173 KB, 5 immediate samplers) never returns on driver 616.x;
the driver's compiler threads allocate ~2.5 GB/s until commit is exhausted and the
device is removed after 5-6 min. The existing bulk throttle
(`pipeline/make.rs`, `wait_for_commit_headroom`) limits *concurrent workers*; here
only one creation is in flight (`1 being made`), so it cannot help.

**What Soprano Launcher controls:** which program goes into the call (a replacement or the
translation, `shader_replace`), how many creations run at once, diagnostics.
**What the driver controls:** the compiler's allocations and whether the call ever
returns. There is no cancel; terminating the thread or freeing inputs mid-call is
unsafe, so no cancellation was added.

**Mitigation (`crates/soprano-gpu/src/compile_guard.rs`).** A watchdog samples
process private bytes while creations run. If exactly one creation is in flight
and the process grew by >= 8 GiB (`SOPRANO_COMPILE_RUNAWAY_GB`, `0` = off) during
it, after >= 15 s and still growing, it logs the pipeline and shaders, and
quarantines the replacement it holds in `<cache>/pipelines/replacement-quarantine-v1.txt`
(hash, stage, BLAKE3 prefix of the file). The next run's `shader_replace::read`
skips that replacement and uses the translation (the user's confirmed workaround).
A changed replacement file is not quarantined. `SOPRANO_REPLACEMENT_QUARANTINE=off`
or deleting the file restores it. No time limit is used.

**Limits.** The first run still suffers the runaway (and may lose the device);
protection starts at the next run. With several creations in flight nothing is
judged. A program without a replacement is only reported. Process-wide bytes
include non-compile growth; the 8 GiB / 15 s / sole-creation conditions bound that.
Not validated on NVIDIA hardware or driver 616.x. Next step: ship a fix or a
`RETIRED` entry for `191ecaed66eea3b1.compute` once a hardware repro confirms it.
