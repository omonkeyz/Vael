# Vael on NVIDIA

**Performance (i7-12700KF, RTX 5060 8 GB):** about 29 FPS (34 ms) in calm scenes, about 17 FPS (57 ms) in busy scenes (about 8,000 draws). Target: 30+ FPS everywhere.

**What to do next:** see [TODO.md](TODO.md). Licence: [NOTICE.md](NOTICE.md).

## Quick start: how to run it

**The easy way: one file, nothing to build**

1. Download `vael.exe` from the
   latest release on this repository's Releases page.
2. Put it into the folder of **your own dump** of the title's Xbox Series X
   version (v1.0.2.1), next to `game_scarlett_master.exe`.
3. Double-click it. Windows may say the publisher is unknown (the file is not
   signed): "More info", then "Run anyway".

- The first start asks once whether to download NVIDIA's DLSS and frame
  generation files (about 70 MB) from NVIDIA's own GitHub. They are NVIDIA's
  and are not part of this program; say no and the game still runs, with its
  own upscaling and no frame generation.
- Nothing is written into your game folder: settings, saves, caches, logs and
  NVIDIA's files are kept under `%LOCALAPPDATA%\vael`.
- You need Windows 10 or 11, 32 GB of RAM or more, an SSD and an NVIDIA
  GeForce RTX card with a recent driver. This repository and its releases
  contain no game files.

**In the game**

- **F1** brings up the settings menu (arrow keys pick and change, Enter does
  it): DLSS, frame generation, frame rate cap and more.
- **F3** shows the stats panel (frame rate, frame generation, draws, GPU and
  memory numbers).

**Building it yourself instead**

Install [Rust](https://rustup.rs) and the
[Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)
with "Desktop development with C++", then in PowerShell:

```powershell
git clone <this repository URL> Vael
cd Vael
.\Get-NVIDIA-DLSS.cmd
powershell -ExecutionPolicy Bypass -File scripts\play-nvidia.ps1 -Exe 'D:\Games\MyDump\game_scarlett_master.exe'
```

Put the path to **your** `game_scarlett_master.exe` in the last line. The
first start builds the layer, which takes a few minutes.

Options, requirements in full and the details are under
[How to run it](#how-to-run-it).

## What it is

Vael is a compatibility layer that runs an Xbox Series title natively on
Windows from files **you** supply, tuned for **NVIDIA RTX** cards. It loads
the title's executable, provides the console's runtime services, translates
its shaders and renders through Direct3D 12.

> **This repository contains no game files, code or assets.** You need your
> own legally obtained copy of the title. It is not affiliated with or endorsed
> by the title's developer or publisher, nor by NVIDIA. See
> [docs/asset-policy.md](docs/asset-policy.md).

What it offers:

- the Series X profile at a native 2560x1440, or the Series S profile;
- DLSS Super Resolution and DLSS frame generation (2x to 6x, switched while
  playing) through NVIDIA Streamline, loaded when the game runs (nothing of
  NVIDIA's is needed to build);
- an estimate of indirect light and of reflections in place of the title's ray
  tracing;
- the **F1** settings menu (saved to `vael-settings.txt` and applied at the
  next start) and the **F3** stats panel, in every build;
- one command to play: the launcher builds the layer the first time and
  applies what the menu saved.

## Where it stands

Tested on Windows 11 with an Intel i7-12700KF and a **GeForce RTX 5060 8 GB**,
on the title's Xbox Series X version (v1.0.2.1). The numbers below come from
earlier testing (Series X profile, 2560x1440 output, DLSS Quality); frame rates
are the layer's own count, in the opening rooms.

| | |
|---|---|
| Opening rooms | mostly 26-30 frames a second rendered (33-38 ms a frame) |
| Frame generation | 2x to 6x on top of that: by Streamline's own count, exactly 2, 4 and 6 frames shown for each one rendered |
| Device losses, crashes | none in the measured runs |
| Series S profile, 720p to 1080p by DLSS, earlier builds | 15-17 frames a second in the same rooms |

What is known to be wrong:

- **No ray tracing.** The title's own is off (`VAEL_BVH_BUILDER=1`, or the
  menu's RAY TRACING, turns it on: slow and with a broken picture). An estimate stands in for indirect light and reflections.
- **Frame generation needs room in the card's memory.** The layer fills the
  card with textures up to its budget; with frame generation on from the start
  the launcher holds a fifth of the budget back (a little less while it is only
  ready), so a few more textures can come late. Switched on from the menu on a
  full card it can still say that memory is past the budget; it then
  runs, perhaps unevenly.
- **Frames are only generated while the game's window has the focus**, and
  about a second passes after a change before they come.
- **The first run of every new build stutters** while the driver compiles
  pipelines (`vael warm` makes them ahead).
- "SAVE AND RESTART NOW" can leave the old game's process behind without a
  window; it goes when the PC restarts.
- The heat-haze pass is left out, and cutscenes can hitch.

## How to run it

You need Windows 10 or 11 (x64), a CPU with AVX2, 32 GB of RAM or more, an
SSD, an NVIDIA GeForce RTX card with a recent driver (RTX 40 or later for frame
generation, with hardware-accelerated GPU scheduling on; more than 2x needs an
RTX 50), [Rust](https://rustup.rs) (the toolchain is pinned), the Visual Studio
Build Tools with "Desktop development with C++", and **your own dump** of the
title's Xbox Series X version, v1.0.2.1 (the folder with
`game_scarlett_master.exe`).

```powershell
git clone <this repository URL> Vael
cd Vael
copy vael.example.toml vael.toml      # then set game_dir to your dump's folder, outside this one
.\Get-NVIDIA-DLSS.cmd                        # once: NVIDIA's DLSS and frame generation files, about 70 MB
scripts\play-nvidia.ps1 -Exe 'D:\Games\MyDump\game_scarlett_master.exe'
```

The first start builds the layer (a few minutes). `Get-NVIDIA-DLSS.cmd` gets
NVIDIA's files from
[NVIDIA-RTX/Streamline](https://github.com/NVIDIA-RTX/Streamline) into
`nvidia-sdk\` (git-ignored). They are NVIDIA's, under NVIDIA's licences, which
are saved beside them; this repository does not carry them and may not. Nothing
is downloaded unless you run that file; `VAEL_STREAMLINE_DIR` names another
folder if you have the Streamline SDK already.

`scripts\play-nvidia.ps1` is `scripts\play-vael.ps1` under another name;
its options:

| Option | What |
|---|---|
| *(none)* | Series X profile, 2560x1440, DLSS Quality, no frame rate cap, frame generation ready but off |
| `-FrameGen`, `-FrameGenX 4` | frame generation on from the start, 2 to 6 frames shown for each one rendered |
| `-Dlss off` / `dlaa` / `balanced` / `performance` | the title's own upscaling, or another DLSS mode |
| `-Fps 60` | a frame rate cap (30 is the title's own) |
| `-SeriesS` | the Series S profile: 1280x720 inside, faster, softer |
| `-Res 1080to1440` / `4k` | scene at 1080p upscaled by the title / the stock 3840x2160 output |
| `-NoFrameGenReady` | frame generation only with `-FrameGen` (it is otherwise made ready at every start, so the menu can switch it) |
| `-Build diag` | the diagnostics build (slower; captures, timelines, recording time in the F3 panel) |
| `-More @{VAEL_X='1'}` | add or override any switch |

What the F1 menu saved (`vael-settings.txt`) goes over these at every start;
delete that file to go back to them. Full screen: start the game, then run
`.\scripts\fullscreen.ps1` in another window. Logs go to
`%LOCALAPPDATA%\vael\logs`, saves to `%LOCALAPPDATA%\vael\data`.

## How it works, and the findings

- [docs/architecture.md](docs/architecture.md): the layer's parts.
- [docs/findings.md](docs/findings.md): measurements behind the choices.
- [docs/dlss.md](docs/dlss.md): DLSS and Frame Generation.
- [docs/ray-tracing.md](docs/ray-tracing.md): the title's ray tracing
  and the light estimate.
- [docs/asset-policy.md](docs/asset-policy.md): what may and may not be in this
  repository.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE) and [NOTICE.md](NOTICE.md); the one file
that is not covered is named in [docs/asset-policy.md](docs/asset-policy.md).
