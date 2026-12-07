# oh-my-larp

[![CI](https://github.com/Soulize/oh-my-larp/actions/workflows/ci.yml/badge.svg)](https://github.com/Soulize/oh-my-larp/actions/workflows/ci.yml)
[![Windows NVIDIA build](https://github.com/Soulize/oh-my-larp/actions/workflows/windows-dualsense-hdr-release.yml/badge.svg)](https://github.com/Soulize/oh-my-larp/actions/workflows/windows-dualsense-hdr-release.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

A personal fork of [Larp](https://github.com/gamingwithhomie/larp), an Xbox Series to Windows D3D12 compatibility layer, tailored to an Intel Core i7-14650HX and NVIDIA GeForce RTX 4070 Laptop GPU (8 GB VRAM). The focus is Windows NVIDIA compatibility, stable frame pacing, long-session stability on 8 GB VRAM, native HDR and PlayStation DualSense support.

This repository contains the compatibility layer's source code. It contains no game files, game code or game assets. A user-supplied copy of the game is required.

## Target hardware

| Component | Reference configuration |
| --- | --- |
| CPU | Intel Core i7-14650HX |
| GPU | NVIDIA GeForce RTX 4070 Laptop GPU (8 GB VRAM, Ada Lovelace) |
| Operating system | Windows 11 x64 |
| Output resolution | 2560 × 1440 |
| Controller | Sony DualSense (USB for audio haptics) |
| Rendering | NVIDIA DLSS, DLSS Frame Generation, Streamline, HDR10 |

## Project focus

- **Windows NVIDIA and 8 GB VRAM:** integrate memory-management, pipeline-compilation, and rendering fixes relevant to laptop GPUs, including the DelusionFix allocation and reclamation strategy for extended play with normal texture quality.
- **Frame pacing:** retain configurable pipeline wait and NVIDIA DLSS frame generation, with Streamline and Reflex support.
- **HDR and custom resolutions:** integrate HDR color-space and swap-chain fixes for non-default output resolutions, including resize and fullscreen transitions.
- **DualSense:** integrate native adaptive triggers, WASAPI audio haptics over USB, controller hot-plug handling and cleanup. Traditional rumble is suppressed while audio haptics are active and restored on fallback.
- **Packaging:** Windows x64 NVIDIA FULL bundles SDL3, Streamline and MFG Unlocker; UPDATE contains the executable, compiled replacement shaders and documentation.

## Downloads and versioning

Use [Releases](https://github.com/Soulize/oh-my-larp/releases) for published builds and [Actions](https://github.com/Soulize/oh-my-larp/actions/workflows/windows-dualsense-hdr-release.yml) for development updates.

| Package | Purpose |
| --- | --- |
| FULL | Complete NVIDIA runtime folder with the compiled executable, shader replacements, SDK libraries, SDL3, Streamline, MFG Unlocker and launcher. |
| UPDATE | Extract over an existing compatible oh-my-larp installation to update the executable, compiled replacement shaders and environment-variable reference. Existing launcher and runtime dependencies are retained. |

The [VERSION](VERSION) file uses `<upstream version>-<local revision>`, such as `1.1.12-1`. A version change on `main` triggers a FULL and UPDATE build and publishes a GitHub Release titled `oh-my-larp v1.1.12-1`. Regular commits and manual builds produce UPDATE artifacts in GitHub Actions. The packaged NVIDIA runtime is currently based on upstream v1.2.3.

## Setup on the reference laptop

1. Extract the FULL package and run `configure.cmd` to select your game folder. For an existing compatible installation, extract the UPDATE package into the Larp root. Use FULL when installing or refreshing the bundled SDL3, Streamline, MFG Unlocker or launcher.
2. In Windows Graphics settings, set `Larp\bin\larp.exe` to use the high-performance NVIDIA GPU.
3. Use `series-s.cmd` for the 8 GB VRAM configuration. The [setup guide](docs/setup-and-quickstart.md) describes the NVIDIA shader-heap setting and memory configuration.
4. To use audio haptics, connect the DualSense via USB and close controller remapping software that could intercept the device. Enable Windows HDR before launching with HDR enabled.

### Required memory settings for long sessions

Keep `stream_budget = default` in `options.ini` for both Xbox Series S (XSS) and Xbox Series X (XSX), select Default for Stream budget in F10 → Memory, and omit `--stream-budget` when launching directly. A custom streaming budget can cause an internal game hang after extended play, leaving interactions unresponsive and textures blurred.

On the reference RTX 4070 Laptop GPU (8 GB VRAM), `low_vram_strategy = delusionfix` together with the default streaming budget has sustained extended gameplay without VRAM exhaustion while maintaining normal texture quality. Select DelusionFix in F10 → Memory → Low VRAM strategy and restart.

### Default settings

The reference configuration is applied automatically. Open the new F10 settings menu to change it.

| Setting | Default |
| --- | --- |
| Frame generation | 3x |
| Frame generator | DLSS |
| Frame generation pacing | NVIDIA Streamline |
| MFG Unlocker | On |
| Pipeline wait budget | 8 ms |
| DirectStorage I/O | handles |
| DirectStorage workers | auto |

The frame generation multiplier and generator can be changed during play. Startup settings, including HDR under Display, are saved and applied after restarting the game. Explicit environment variables override the corresponding menu preferences. Select 2560 × 1440 in Display for the reference laptop; enable Windows HDR before turning HDR on.

## Documentation

- [Setup and quick start](docs/setup-and-quickstart.md)
- [Environment variables and CLI reference](docs/environment-variables.md)
- [Controls and DualSense](docs/controls-and-input.md)
- [Troubleshooting](docs/troubleshooting-and-crashes.md)
- [Upstream project and documentation](https://github.com/gamingwithhomie/larp)

For issues specific to this fork, use [oh-my-larp Issues](https://github.com/Soulize/oh-my-larp/issues) and include your hardware, driver version, build commit and a log archive generated with `larp zip-logs`.

## Building from source

Requirements: Windows x64, the repository's Rust toolchain, Visual Studio 2022 C++ Build Tools and a Windows SDK.

```powershell
cargo build --locked --release -p larp
```

The executable is written to `target\release\larp.exe` and compiled replacement shaders to `target\shader-replace`. Both are packaged from the same build. To run from an existing compatible NVIDIA runtime folder, copy the executable and replacement shaders to its `bin` directory. The [packaging workflow](.github/workflows/windows-dualsense-hdr-release.yml) builds and packages the Windows NVIDIA distribution.

## Credits, Contributors & License

### Upstream Foundations
- **CNF (`larp` commit `1c2a608`, `GPL-3.0-or-later`)** — original `larp` base preserved untouched on the [`stock-original`](https://github.com/gamingwithhomie/larp/tree/stock-original) branch.
- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and contributors (`GPL-3.0-or-later`).
- **[Darner](https://github.com/tyr0nsur/Darner)** and contributors (`GPL-3.0-or-later`) for DualSense HID, button prompts, `nv-profile`, HDR10, exposure, AMD `amdxc64` fixes, phone audio, direct mouse camera, and Z-ROX controller hold.
- **[XCL](https://github.com/ivall/xcl)** by ivall and contributors (`GPL-2.0-only`) as behavioral reference.

### Community Contributors & Maintainers
Upstream contributor credits for Larp's development, debugging and hardware testing:
- **Core Reviewers, GPU, Shaders, Memory & Stability:** `@vanya890`, `@ZerefDragnee1l`, `@Kal0s-design`, `@weidana678-star`, `@snakeed`, `@erdtreefaithful`, `@yyc160`, `@kadiratesdev`, `@ambrosia-works`, `@Lakanya`, `@smacket-dev`, `@prikhi`, `@SteamEngineAmur`, `@ExzoTikStyle`, `@unluckiestly`, `@mikakod`, `@az1111mb`, `@HolyRoses`, `@DriifterSelf`, `@Logan1h`, `@iws322112`, `@rtho782`, `@kirksw`, `@talfour`, `@Sans0001010`, `@owsware`, `@Bud-Open`, **Mitto** (`drawn-pipelines.txt` hot-PSO residency design).
- **AMD RDNA Debugging, Live-Quads Breakthrough & Community Forks:** `@Dyll-Dot`, `@Skilletz-ttv`, `@Spo7ty`, `@iceboerg00` (`larp-amd`), `@Bov3rs` (`larp-amd`), `@Zelbrad` (`VIda-LARP`), `@StormicK` (`larp-amd-linux`), `@MrStuffnStuff` ([`MrStuffnStuff/larp-amd-linux`](https://github.com/MrStuffnStuff/larp-amd-linux)).
- **Linux / SteamOS / Proton:** `@cadae`, `@r32601366`.
- **Controls, Input, Ultrawide, UI & Localisation:** `@greedtv92`, `@IndianStalker`, `@Kassadd`, `@860776819`, `@Logard0`, `@Lynat1k`, `@Wraithstalker90`, `@H-Bole`, `@Magn-coder`, `@SheppardX`, `@Omnicrash`, `@compl3xity1337`.
- **Fluxer Community Moderators:** **Xinsys** (`Xinsys#6772`) and **NotPecunia** (`9soqko#7988`).

Licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE).

