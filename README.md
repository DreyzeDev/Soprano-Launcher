# Soprano Launcher

A Windows launcher and Direct3D 12 runtime for playing an Xbox Series title on an NVIDIA RTX PC. The runtime (`soprano.exe`) loads the game from a copy you provide and translates its console GPU work to D3D12. The launcher (`soprano-launcher.exe`) sets everything up around it: game and runtime paths, graphics settings, controls, updates and a first-run PC check.

Soprano Launcher is built for one thing: a steady frame rate on mid-range cards, including 8 GB ones. It is not a general emulator and it does not cheat on numbers: no benchmark figure here is estimated, and frame-generation frames are never counted as rendered frames.

> **You supply the game.** This repository and its release ZIP contain no game files, code, assets, saves, caches or proprietary SDK binaries. Use only a copy you are legally entitled to run. The project is independent of the game's developer and publisher.

## What you need

| | |
| --- | --- |
| GPU | NVIDIA GeForce RTX, with a current driver. D3D12 with Shader Model 6.6, Resource Binding Tier 3 and 32-lane waves. Ray tracing needs DXR. |
| CPU | x86-64-v3 with AVX2 |
| OS | Windows 10 or 11, 64-bit |
| RAM / disk | PC Setup checks both and sizes the settings to your card's VRAM. Shader and pipeline caches are large, so keep them on an SSD. |
| Other | Microsoft Edge WebView2 (for the launcher). The D3D12 Agility SDK 1.620.2 sits beside `soprano.exe`; the launcher downloads it and the optional DLSS, FidelityFX, Streamline and SDL3 runtimes with pinned SHA-256 checks. |

AMD and Intel GPUs are not supported: AMD's driver often crashes in its shader compiler on this workload.

## Install and run

1. Download `soprano-win64.zip` and `SHA256SUMS.txt` from the same release on the [releases page](https://github.com/DreyzeDev/Soprano-Launcher/releases).
2. Check the hash: `Get-FileHash -Algorithm SHA256 .\soprano-win64.zip` must match the line in `SHA256SUMS.txt`.
3. Extract to a writable folder that is not your game folder.
4. Start `soprano-launcher.exe`, point it at the game folder, install the runtimes it offers, open **PC Setup** once, then press **Play**.

Releases are what the launcher's updater follows; until the first one is published the update check finds nothing.

### From the command line

```powershell
.\scripts\get-runtimes.ps1 -Components D3D12,DLSS,Streamline,MFG,FSR,SDL3
$env:SOPRANO_DLSS_PATH       = Join-Path $PWD.Path 'dlss'
$env:SOPRANO_STREAMLINE_DIR  = Join-Path $PWD.Path 'streamline'
$env:SOPRANO_FSR_PATH        = Join-Path $PWD.Path 'fsr'
$env:SOPRANO_RESOLUTION      = '1920x1080'
$env:SOPRANO_FRAME_RATE      = '60'
.\soprano.exe run 'F:\Games\Title\game_master.exe' --execute --console series-s
```

`.\soprano.exe config` prints the data and cache folders. By default they are `%LOCALAPPDATA%\soprano\data` and `%LOCALAPPDATA%\soprano\cache`; `SOPRANO_DATA_DIR` and `SOPRANO_CACHE_DIR` move them. `-Components D3D12` downloads only the Direct3D runtime.

To translate shaders before the first launch instead of while playing:

```powershell
.\soprano.exe prepare-shaders 'F:\Games\Title' --pipelines
```

## Features

**Upscaling and frame generation.** DLSS, FSR and XeSS upscaling; DLSS or FSR frame generation (2x to 4x with Streamline, Reflex optional). On RTX 20, 30 and 40 cards the launcher can install the MFG-Unlocker that Streamline needs. In `settings.ini`:

```ini
upscaler = dlss
upscaler_mode = quality      ; native, ultra quality, quality, balanced, performance, ultra performance
frame_generator = dlss       ; or fsr
frame_generation = 2x
reflex = on
```

**PC Setup.** One page that checks the usual causes of crashes and stutter: pagefile, the NVIDIA shader-cache profile, which GPU runs the game on dual-GPU machines, hardware GPU scheduling, driver version, game files, controller remappers and overlays, free RAM and disk, and settings suited to your card's VRAM. *Apply all recommended* fixes what it can; the pagefile and GPU-scheduling changes ask for administrator rights and a restart. It can also import saves from a LarpCity install, after backing up your own.

**Display.** Ultrawide at your monitor's own shape (`SOPRANO_ULTRAWIDE=1` or the Graphics page; options in `ultrawide\uw-options.ini`) and 16:10 sizes in the resolution list. Alt+Enter toggles borderless fullscreen.

**Controls.** Raw 1:1 mouse aim, keyboard and mouse bindings with in-game prompts, Xbox and PlayStation pads, and a live editor in the F10 menu. Hotkeys: F5 force on-foot, F6 cursor lock, F7 first person, F8 vehicle-camera auto-centre, `[` and `]` aim sensitivity, F9 performance HUD, F10 menu.

**Screen effects.** Switches for motion blur, depth of field, vignette, aim and speed vignette, dark screen edges and heat haze, in the launcher, or in `settings.ini` (`motion_blur`, `depth_of_field`, `vignette`, `aim_vignette`, `dark_edges`, `heat_haze`). All are on by default; the shader effects also have `SOPRANO_DEPTH_OF_FIELD=0`, `SOPRANO_VIGNETTE=0`, `SOPRANO_AIM_VIGNETTE=0`, `SOPRANO_DARK_EDGES=0` and `SOPRANO_HEAT_HAZE=0`. Turning a shader effect off re-translates only the shaders it touches.

**Mods.** `.dll` and `.asi` files in a `mods` folder beside `soprano.exe` load before the game. `SOPRANO_MODS_DIR` adds a folder and `SOPRANO_NO_MODS=1` turns loading off. Mods run with full access to your PC; use only ones you trust.

## What is different in this fork

- **The warm pipeline manifest survives unrelated settings.** It used to be thrown away, and all ~100k pipelines described again, when you changed anything the launcher passes to the runtime, such as the DLSS preset or a runtime folder. Only variables that can change what a pipeline is made from now count. `SOPRANO_UPSCALER` and `SOPRANO_UPSCALER_SCALE` still do.
- **Runaway-compile guard.** If a single pipeline creation makes the process grow by 8 GiB or more (`SOPRANO_COMPILE_RUNAWAY_GB`, `0` turns it off), the guard logs the pipeline and shaders, and quarantines the shader replacement it held in `replacement-quarantine-v1.txt` in the pipeline cache. The next start uses the normal translation of that program. The driver call itself cannot be cancelled safely, so the first run is not protected. Delete the file or set `SOPRANO_REPLACEMENT_QUARANTINE=off` to use the replacement again.
- **Updates** come from this repository's releases only.

Both engine changes have unit tests with simulated memory and no GPU driver. They have not been validated on real NVIDIA hardware yet. The reasoning, limits and open work are in [docs/performance-audit.md](docs/performance-audit.md).

## Performance

There are no measured results for this fork yet, so none are shown. When they are, each one will name the hardware, driver, scene, cache state (cold or warm) and the upscaler and frame-generation settings, and native frames will be reported apart from generated ones.

## Troubleshooting

- **Long "Compiling pipelines" screen.** Normal on the first start and after an update; later starts are much faster. `prepare-shaders` does the work ahead of time.
- **Low memory while compiling.** The runtime drops to two compile workers when Windows commit or free RAM runs low. `SOPRANO_PIPELINE_WORKERS=<n>` sets the count. A larger pagefile helps; PC Setup can set it.
- **Logs.** `SOPRANO_LOG` sets the log level. Attach the launcher log when you report a problem.

## Build from source

You need Rust (the toolchain is pinned in `rust-toolchain.toml`), Visual Studio Build Tools with the C++ x64 workload and the Windows SDK, and an x64 DirectX Shader Compiler. The packager finds DXC through `DXC`, the Windows Kits, `C:\VulkanSDK` and `PATH`, in that order.

```powershell
.\scripts\build-release.ps1
```

This builds `soprano.exe` for x86-64-v3, compiles the replacement shaders, and writes `dist\soprano-win64`, its ZIP and `dist\SHA256SUMS.txt`. `-TargetDir` sets the Cargo output folder; `-SkipBuild` repackages an existing build. For the launcher, install Node.js, pnpm and WebView2, then run `pnpm install` and `pnpm tauri build` in `launcher\`.

Tests: `cargo test --workspace`, and `cargo test` in `launcher\src-tauri` (it needs `pnpm build` in `launcher\` first).

## License and credits

GPL-3.0-or-later, see [LICENSE](LICENSE). This project builds on the work of many people and projects, listed with what each contributed in [CREDITS.md](CREDITS.md).
