<div align="center">

<!-- ===== LOGO ===== -->
<img src="manual/logo-bw.png" alt="Pejvak DSP Logo" width="180"/>

# 🎛️ PEJVAK RVB

**A Professional Hybrid Algorithmic Reverb — Dual Engine. Pure Rust.**

[![Version](https://img.shields.io/badge/version-1.2.1-blue?style=for-the-badge&logo=github)](https://github.com/Pejvak-DSP/PejvakRVB/releases)
[![License](https://img.shields.io/badge/license-GPL--3.0--or--later-success?style=for-the-badge)](LICENSE)
[![Rust](https://img.shields.io/badge/Built_with-Rust_🦀-orange?style=for-the-badge&logo=rust)](https://www.rust-lang.org)
[![Platforms](https://img.shields.io/badge/Platforms-Windows_%7C_macOS_%7C_Linux-lightgrey?style=for-the-badge)](https://github.com/Pejvak-DSP/PejvakRVB/releases)

[![VST3](https://img.shields.io/badge/Format-VST3-8A2BE2?style=flat-square)](https://steinbergmedia.github.io/vst3_dev_portal/)
[![CLAP](https://img.shields.io/badge/Format-CLAP-FF4500?style=flat-square)](https://cleveraudio.org)
[![Org](https://img.shields.io/badge/Publisher-Pejvak_DSP-cyan?style=flat-square)](https://github.com/Pejvak-DSP)

</div>

<br>

> **PEJVAK RVB** is a high-end algorithmic reverb plugin written entirely in Rust. It combines two completely independent DSP engines in a single package — a faithful port of the legendary CloudSeed, and a modern Filtered Feedback Delay Network (FFDN) — and layers a rich, click-free texture system on top.
>
> **Design Goals:** Pure `f64` DSP, zero allocation on the audio thread, SIMD where it is bit-exact, and a UI that feels as good as it sounds.

---

## Table of Contents

- [Features](#-features)
- [Security & Reliability](#️-security--reliability)
- [Screenshots](#-screenshots)
- [Installation](#-installation)
- [Building from Source](#️-building-from-source)
- [Project Structure](#-project-structure)
- [Contributing](#-contributing)
- [Credits](#-credits)
- [License](#-license)

---

## ✨ Features

### 🌌 Dual Engine Architecture

Switch seamlessly between two distinct worlds of reverb:

| Engine | Character | Highlights |
| :--- | :--- | :--- |
| **☁️ CloudSeed** | Warm, dense, and deep | Faithful port of [Valdemar Erlingsson's *CloudSeed* (legacy-v1)](https://github.com/ValdemarOrn/CloudSeed/tree/legacy-v1). 49 parameters, deep early-diffusion front-end, and Velvet-Noise diffusion. |
| **🌐 FFDN** | Clean, modern, and characterful | Filtered Feedback Delay Network. Features Householder & Velvet matrices, **Time-Varying Matrix** (with sine-wave LFO), frequency-dependent attenuation, loop HP/LP filtering, mid-focus, modulated delay lines, Velvet saturation, spectral tilt, early reflections, and 3 dynamics stages (Attack / Ducking / Gate). |

*Switching engines instantly clears the departing engine's buffers, ensuring zero bleed-over from stale tails.*

### 🌀 Time-Varying Feedback Matrix

The FFDN engine's feedback matrix can be **slowly rotated** via a continuous sine-wave LFO, controlled by two dedicated knobs on the MODULATION card:

- **Matrix Amt** (0..1) — depth of the Givens rotation applied to pairs of delay lines. At 0, the matrix is static (bit-identical to the previous version).
- **Matrix Rate** (0.01..2.0 Hz) — speed of rotation.

The LFO uses a **continuous sine wave** rather than a sawtooth, and the rotation is applied in-place with pre-computed `sin/cos` pairs. This eliminates the metallic clicks and zipper noise that a naive sawtooth-driven matrix would produce, while still delivering a lush, evolving tail on long decays. Both parameters are disabled when the MODULATION card's master switch is off.

### 🎨 Texture Rack (6 Layers)

Available on **both** engines. Drag the chips in the Signal Chain to reorder them:

- **Shimmer:** Granular pitch shifter inside a feedback loop.
- **Mist:** Short modulated delay with light feedback.
- **Drift:** Very slow pitch wobble.
- **Crystal:** Dual grain readers in a shared buffer.
- **Scatter:** Overlapping grains with random start positions.
- **Bloom:** Slow-rising reverse-reverb character.

*Every layer features a 20 ms anti-click smoother and clears its buffers on the rising edge from zero.*

### 🔮 ILLUSION — Granular Cloud

A beautiful granular cloud with pitched overtones. Features 8 parameters (Spark, Still, Aura, Veil, Wide, Tint, Rate, Grain) and 8 independent anti-click techniques, including Catmull-Rom cubic interpolation, per-grain smoothstep fades, a DC blocker, and soft-clip saturation.

*Moving Spark from zero to any positive value fades the cloud in over one second, so the texture never "snaps" on at the very bottom of the knob range.*

### ⚡ SIMD Acceleration (Bit-Exact)

The DSP core uses the [`wide`](https://crates.io/crates/wide) crate to vectorize three hot loops with **four-lane `f64` SIMD**:

- Stereo input cross-blend (CloudSeed)
- Stereo input cross-blend (FFDN)
- Final M/S width stage (both engines)

The `wide` crate maps these operations to the widest vector instructions enabled at compile time (AVX on x86_64, NEON on ARM, with an SSE2 / scalar fallback elsewhere). **No FMA is used, and no reassociation is performed** — every SIMD operation is mathematically identical to the scalar reference, so the output is bit-for-bit the same as the non-SIMD path. This is enforced by the test suite.

### 🪶 Low CPU Footprint

A reverb is usually one of several plugins on a busy session, so PEJVAK RVB is built to stay out of the way:

- **It sleeps when the signal does.** Smart Idle puts `process()` to sleep after **0.5 s** below **−100 dBFS**, so an instance on a muted or silent track costs almost nothing. A hysteresis band prevents flapping on borderline signals, and the buffers are cleared on wake so no tail bleeds through.
- **The audio thread does no bookkeeping.** Zero heap allocation, no locks, and no I/O inside `process()`; every buffer is sized in `activate()` and reused in place.
- **Parameters are pushed only when they change.** A static preset performs no per-block parameter work — the plugin compares each value against the last one it sent to the DSP and skips the call when they match.
- **The UI is not a 60 fps render loop.** egui repaints on input, on short fade animations, and on a **10 Hz** idle poll, so a window sitting in the background does not keep re-rendering the whole canvas.
- **`f64` DSP with vectorised hot loops.** The three most expensive per-sample stages run four lanes at a time, with no accuracy trade-off (see above).

### 🚀 Everything Else

- 🕹️ **Drag-and-Drop Signal Chain** with smooth animations and cursor feedback.
- ↩️ **Undo / Redo:** 50 steps with parameter-name tooltips. Undo never cuts the reverb tail.
- 🛑 **TX Kill Switch:** One-click master switch for all six texture layers and ILLUSION.
- 🎛️ **100 Factory Presets** across 16 color-coded categories.
- 🎨 **Dark / Light theme** and a DPI-aware **Size** menu (70 % – 300 %). Only the menu changes the window size: hosts clamp every edge/corner drag back to the last chosen size.
- ⌨️ **DAW Shortcut Forwarding:** Use DAW shortcuts (Space, Numpad, etc.) directly from the plugin window without focus loss.
- 📖 **Bundled HTML Manual** with a sticky header, live search, and print-to-PDF support.
- 🔄 **Check for Updates:** Built-in update checker with Minisign2 and SHA-256 verified downloads.
- 💾 **Full State Persistence:** Preset name, texture chain order, theme, global window size, and UI preferences all survive a host reload.
- 🪶 **Low CPU footprint:** Smart Idle sleep when silent, a zero-allocation audio thread, SIMD hot loops, and a UI that idles at 10 repaints per second.
- 🧹 **Clippy-clean, bit-identical DSP:** Every output-stage gain is per-sample smoothed, neutral settings are covered by `*_is_bit_identical` tests, and **86 tests** (48 DSP + 38 plugin) pass on every release.
- 🧩 **Host-robust windowing:** physical-pixel size persistence, per-instance preset dialogs, and a vendored `baseview` patch that removes the FL Studio repaint loop.

---

## 🛡️ Security & Reliability

Building a plugin that runs inside a DAW means every millisecond counts and every failure mode is visible. PEJVAK RVB takes this seriously.

### Real-Time Safety

- **Zero heap allocation** inside `process()`. Every buffer is sized in `activate()` and reused in place.
- **No locks, no I/O, no panics** on the audio thread. All blocking work (file dialogs, preset scans, update checks) runs on background threads.
- **Panic latch:** The DSP chain is wrapped in `catch_unwind`. A first caught panic wipes every internal buffer and forces a clean re-push of all parameters, then continues. A second panic latches the engine into silence until the host calls `activate()` or `reset()` — a single bug can never take down the audio thread repeatedly.

### Smart Idle

When both the input and the output stay below **−100 dBFS** for **0.5 s**, the plugin enters sleep mode: `process()` returns immediately, saving CPU. A two-threshold hysteresis band (`WAKE_LEVEL = 10 × SLEEP_LEVEL`) prevents flapping on borderline signals. On wake, the internal buffers are cleared so the tail cannot bleed across the silence.

### Update Checker

The **Check for Updates** menu option is designed to be safe by default:

- **HTTPS-only** requests. ureq is configured with `https_only(true)`, so a malicious mirror cannot downgrade the connection to plaintext.
- **Pinned Minisign2 verification.** Every download requires an exact companion `<asset>.minisig2` sidecar verified against the pinned SLH-DSA public key. A missing or invalid signature aborts the install.
- **Streaming SHA-256 verification.** The installer is hashed as it downloads and compared against GitHub's immutable `digest` field. A mismatch aborts the install and deletes the partial file.
- **Explicit user confirmation.** The updater requires explicit user confirmation before opening a downloaded installer or archive.

### Input Validation

- **All XML presets** are parsed with `Option`-typed slots. A file missing half its parameters loads cleanly without resetting the user's state.
- **All parameter strings** are filtered for metacharacters before parsing, so a hostile `*.xml` cannot trigger shell commands or path traversal.
- **All CPU-side delay clamps** are defensive. `ModulatedAllpass`, `ModulatedDelay`, and `MultitapDiffuser` bound their internal indices against buffer length, so a future parameter-range change can never produce undefined behaviour inside an `unsafe` block.

---

## 📸 Screenshots

<div align="center">
  <img src="screenshots/cloud.png" alt="CloudSeed Engine" width="800"/>
  <br>
  <i>CloudSeed Engine — Warm and Dense</i>
</div>

<br>

<div align="center">
  <img src="screenshots/ffdn.png" alt="FFDN Engine" width="800"/>
  <br>
  <i>FFDN Engine — Modern and Characterful (incl. Time-Varying Matrix)</i>
</div>

<br>

<div align="center">
  <img src="screenshots/texture.png" alt="Texture Rack" width="800"/>
  <br>
  <i>Texture Rack &amp; ILLUSION</i>
</div>

---

## 📦 Installation

Download the release asset for your platform from the [Releases](https://github.com/Pejvak-DSP/PejvakRVB/releases) page. Windows and macOS ship installers only; Linux ships a `.deb` package for Debian/Ubuntu and a `.tar.gz` archive for other distributions. Every release is tested on Linux (DSP + plugin tests + clippy) and Windows (plugin tests) and built automatically by GitHub Actions on every supported platform.

### 🪟 Windows

Download **`PEJVAK-RVB-windows-x64-setup.exe`** and run it. The self-extracting installer:

1. Copies the `Pejvak_RVB.vst3` bundle into `C:\Program Files\Common Files\VST3\Pejvak_RVB.vst3\` and `Pejvak_RVB.clap` into `C:\Program Files\Common Files\CLAP\`.
2. Removes the *Mark of the Web* flag from the installed plugin files (so Windows Defender stops scanning them on every first load).
3. Offers to open the project page once installation completes.

> **Note:** If Windows SmartScreen warns about the installer, click **More info → Run anyway**. This warning will disappear once the installer is code-signed with an Authenticode certificate.

### 🍎 macOS (Universal Binary)

Download **`PEJVAK-RVB-macos-universal.pkg`** and double-click it. This is a standard Apple package installer that:

1. Installs the VST3 and CLAP bundles into `/Library/Audio/Plug-Ins/VST3/` and `/Library/Audio/Plug-Ins/CLAP/` (system-wide; the installer prompts for an administrator password).
2. Installs universal binaries that run natively on both Apple Silicon and Intel Macs.

> **Note:** The plugin bundles are ad-hoc signed for free distribution and are **not notarized by Apple**; the `.pkg` is not Developer ID signed. On first launch macOS may show a Gatekeeper warning: open System Settings → Privacy & Security → **Open Anyway**, or remove the quarantine attribute from the installed bundles with `xattr -dr com.apple.quarantine`.

### 🐧 Linux

**Debian / Ubuntu:** download **`PEJVAK-RVB-linux-x64.deb`** and install it with:

```bash
sudo apt install ./PEJVAK-RVB-linux-x64.deb
```

**Other distributions (Fedora, Arch, etc.):** download **`PEJVAK-RVB-linux-x64.tar.gz`** and extract it manually:

```bash
tar -xzf PEJVAK-RVB-linux-x64.tar.gz
mkdir -p ~/.vst3 ~/.clap
cp -R Pejvak_RVB.vst3 ~/.vst3/
cp Pejvak_RVB.clap ~/.clap/
```

This places the plugins at `~/.vst3/Pejvak_RVB.vst3/` and `~/.clap/Pejvak_RVB.clap`. For a system-wide install (requires `sudo`), use `/usr/lib/vst3/Pejvak_RVB.vst3/` and `/usr/lib/clap/Pejvak_RVB.clap` instead, then rescan plugins in your DAW.

> **Note:** The Linux build is compiled against the current Ubuntu LTS toolchain. The `.deb` package declares its runtime dependencies automatically; the `.tar.gz` archive expects the standard `libx11`, `libxcb`, `libgl1`, and `libasound2` packages to be installed (they almost always are on a desktop system).

### 🔄 Updating

Once installed, use the ☰ menu → **Check for updates** option inside the plugin. It will:

1. Query the GitHub Releases API and compare the remote tag against the installed version.
2. Show the release notes for any newer version.
3. Download the appropriate asset for your platform (with Minisign2 and SHA-256 verification). On Linux it prefers `.deb` and falls back to `.tar.gz` for non-Debian distributions.
4. Offer a button to open the installer once you have closed your DAW. For the Linux `.tar.gz` fallback, the verified archive is saved for manual extraction as described under Linux above.

---

## 🛠️ Building from Source

Ensure you have **Rust 1.98+** installed.

> Linux users also need X11 and OpenGL development libraries — see `CONTRIBUTING.md`.

```bash
git clone https://github.com/Pejvak-DSP/PejvakRVB.git
cd PejvakRVB
cargo nice-plug bundle Pejvak_RVB --release
```

The bundled plugins will appear in `target/bundled/`.

> **Note:** The workspace pins `baseview` to the patched copy in `vendor/baseview` via `[patch.crates-io]`. That patch fixes the FL Studio UI-thread repaint loop, so keep both `vendor/` and the `[patch.crates-io]` section when you clone or update the repository.

### ✅ Verifying the Build

The DSP suite is bit-identical by design — every neutral/default value is covered by a `*_is_bit_identical` test, every stability-critical stage has a `*_keeps_network_stable` test, and every SIMD path is validated against the scalar reference. Before running the bundled plugins:

```bash
# 48 DSP tests (41 unit + 7 block-size integration), all passing
cargo test -p fdn_reverb_core

# 38 plugin tests (XML parser/preset I/O, parameter handling, resize/timeout, updater, string parsing)
cargo test -p Pejvak_RVB

# zero warnings across both crates, including tests
cargo clippy --workspace --all-targets -- -D warnings
```

### 🍏 macOS Universal Binary

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
cargo build --target aarch64-apple-darwin --release
cargo build --target x86_64-apple-darwin --release

mkdir -p target/universal/release
lipo -create \
  target/aarch64-apple-darwin/release/libPejvak_RVB.dylib \
  target/x86_64-apple-darwin/release/libPejvak_RVB.dylib \
  -output target/universal/release/libPejvak_RVB.dylib
```

The full release pipeline (all three platforms, the Windows `.exe` and macOS `.pkg` installers, and the Linux `.deb` and `.tar.gz` packages) is defined in `.github/workflows/release.yml`. Each release binary requires a detached `.minisig2` signature signed offline by the maintainer.

---

## 🧱 Project Structure

```text
PejvakRVB/
├── fdn_reverb_core/        ← Pure DSP core (CloudSeed, FFDN, Textures)
│   └── src/
│       ├── cloudseed/      ← Faithful CloudSeed port
│       ├── ffdn/           ← Filtered Feedback Delay Network
│       │   └── mod.rs      ← Time-Varying Matrix (sine LFO + Givens rotation)
│       └── texture/        ← Six texture layers + ILLUSION
├── Pejvak_RVB/             ← Plugin wrapper (params, UI, presets)
│   ├── fonts/
│   └── src/
│       ├── lib.rs          ← Plugin definition & audio thread
│       ├── diag.rs         ← Opt-in `diag-log` tracing (off in releases)
│       ├── editor/         ← Modular egui interface
│       │   ├── mod.rs      ← Root, size sync, resize requests, keyboard forwarding
│       │   ├── header.rs   ← Menus (incl. Size), tabs, toggles
│       │   ├── pages.rs    ← MAIN and TEXTURE page layouts
│       │   ├── widgets.rs  ← Knobs, faders, custom UI components
│       │   ├── theme.rs    ← Dark/Light theme definitions
│       │   ├── xml.rs      ← Preset saving/loading & state snapshots
│       │   ├── presets_ui.rs ← Preset browser menu
│       │   ├── param_ext.rs ← Typed parameter setter helper
│       │   └── overlay.rs  ← About modal, update modal, disabled overlay
│       ├── updater.rs      ← GitHub release checker
│       ├── manual.rs       ← HTML manual loader
│       └── presets.rs      ← 100 factory presets
├── vendor/baseview/        ← Patched baseview (Win32 WM_PAINT fix)
├── manual/                 ← Bundled HTML manual + logo
├── screenshots/            ← README images
├── .github/workflows/      ← Release CI (release.yml)
├── CHANGELOG.md
├── CONTRIBUTING.md
├── LICENSE
└── Cargo.toml              ← Workspace root ([patch.crates-io] → vendor/baseview)
```

---

## 🤝 Contributing

Bug reports, feature requests, and pull requests are welcome. Please read `CONTRIBUTING.md` first — the real-time safety and DSP rules there are strict. See `CHANGELOG.md` for release history.

---

## 🙏 Credits

PEJVAK RVB stands on the shoulders of giants. Huge thanks to:

- **CloudSeed** — Valdemar Erlingsson (the original reference implementation)
- **CloudReverb** — xunil-cloud (JUCE fork & modern parameter layout)
- **FFDN Theory** — Fagerström et al., "Velvet-Noise Feedback Delay Network" (DAFx 2020); Schlecht & Habets (IEEE TSP 2017); Välimäki et al. (IEEE/ACM TASLP 2017)
- **Time-Varying Matrix** — Givens rotation technique, standard in modern FDN implementations (Valhalla, Cinematic Rooms, Tai Chi)
- **Granular Design** — Curtis Roads, *Microsound* (MIT Press, 2001)

Built with Rust, nice-plug, egui, wide, and ureq.

---

## 📄 License

This project is licensed under the GNU General Public License v3.0 or later.

```text
Copyright (C) 2026 Pejvak DSP
Author: Amin Yousefinejad
See the LICENSE file for the full text.
```

<div align="center">

Pejvak DSP · Designed & developed by Amin Yousefinejad

<i>Made with ♥ for the audio community.</i>

</div>
