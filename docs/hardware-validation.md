# Physical Hardware Desktop Workflow Validation

Issue [#130](https://github.com/codeworksh/voxa/issues/130) / L06 (M6 — Stability and Migration).

## Overview and Reproducible Runner

Physical hardware validation verifies installed/built Voxa bundles and the bundled `voxa-speech` worker across seven required desktop workflow areas:

1. **Shortcuts** — global shortcut registration, rebinding, focus-loss and conflict handling.
2. **Recording** — microphone capture pipeline, canonical 16 kHz mono s16le PCM normalization, and synthetic PCM streaming.
3. **Model loading** — worker protocol v1 handshake, load/switch/unload lifecycle, offline missing-model fail-closed behavior (zero downloads), and verified local model loading when present.
4. **Cancellation** — cooperative cancellation of an active stream/request with zero late `final` delivery and clean post-cancel recovery.
5. **Replay** — re-submitting retained audio under a fresh monotonic request ID without duplicate delivery.
6. **Paste** — bundle entitlements/signature, clipboard lease and restoration, destination protection, native paste gesture, and copy-only fallback.
7. **CPU fallback** — explicit `--backend cpu` / `TRANSCRIBE_BACKENDS=cpu` path verified alongside GPU acceleration where available.

The reproducible, privacy-redacted validation runner lives at [`tools/hardware_validation.py`](../tools/hardware_validation.py) with deterministic unit tests in [`tests/hardware_validation.py`](../tests/hardware_validation.py). It scrubs usernames, home paths, and hostnames, never logs or serializes transcript text, audio bytes, or clipboard contents, and always lists every required platform (explicitly marking any unexecuted platform `UNTESTED`).

```sh
# Fast bundle + worker validation (zero downloads, zero personal data)
python3 tools/hardware_validation.py --bundle target/debug/Voxa.app --format markdown

# Full validation including Rust/shell workflow suites and verified local models
python3 tools/hardware_validation.py \
  --bundle target/debug/Voxa.app \
  --model-dir /path/to/verified-models \
  --with-suite \
  --format json \
  --output hardware-report-macos-arm64.json

# Combine reports captured on separate physical machines (unexecuted platforms remain UNTESTED)
python3 tools/hardware_validation.py \
  --bundle target/debug/Voxa.app \
  --merge hardware-report-macos-x86_64.json \
  --merge hardware-report-windows.json \
  --merge hardware-report-linux-x11.json \
  --merge hardware-report-linux-wayland.json \
  --format markdown
```

## Platform Validation Matrix

| Platform | Status | Shortcuts | Recording | Model loading | Cancellation | Replay | Paste | CPU fallback |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Apple Silicon Mac (`aarch64-apple-darwin`) | `PASS` | `PASS` | `PASS` | `PASS` | `PASS` | `PASS` | `PASS` | `PASS` |
| Intel Mac (`x86_64-apple-darwin`) | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` |
| Windows (`x86_64-pc-windows-msvc`) | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` |
| Linux X11 (`x86_64-unknown-linux-gnu`) | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` |
| Linux Wayland (`x86_64-unknown-linux-gnu`) | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` | `UNTESTED` |

---

## Apple Silicon Mac (`aarch64-apple-darwin`) — `PASS`

Captured on `2026-12-19` against a freshly built and ad-hoc-signed `target/debug/Voxa.app` bundle (`VOXA_SIGNING_IDENTITY=- ./build.sh --locked`).

### Hardware & Driver Profile

- **OS**: `macOS 26.5.1 (25F80)` (`arm64`, Darwin kernel `25.5.0`)
- **CPU**: `Apple M4 Pro` (12 logical cores)
- **Memory**: `24.0 GB`
- **Audio Backend / Drivers**: `CoreAudio (AVFoundation / AudioToolbox)` — `CoreAudio.framework`, `AVFoundation.framework`, `ScreenCaptureKit.framework`
- **GPU / Accelerator**: `Apple Metal (Metal 4)` — `Metal.framework`, `Apple M4 Pro`
- **Toolchain**: `rustc 1.98.1`, `Apple clang 21.0.0 (clang-2100.1.1.101)`
- **Bundle**: `Voxa.app` (`sh.codework.voxa` `0.1.0`, `voxa-speech 0.1.0`, hardened runtime + entitlements verified via `tests/packaging.py target/debug/Voxa.app` -> `packaging: ok (arm64)`)

### Workflow Results

| Workflow Area | Status | Verification Executed & Observed Results |
| --- | --- | --- |
| **Shortcuts** | `PASS` | `cargo test --locked -p voxa-core --test triggers` passed; `bash tests/delivery.sh` passed (`Shortcut checks passed`); signed `Voxa.app` bundle and usage keys verified. |
| **Recording** | `PASS` | Streamed 1.5 s deterministic synthetic canonical 16 kHz mono s16le PCM (`24,000` samples) over framed binary IPC to bundled `Contents/Helpers/voxa-speech` (all chunks acknowledged, `final` returned); `cargo test --locked -p voxa-audio --test normalize --test sessions` passed. |
| **Model loading** | `PASS` | Verified `voxa-speech --version` (`voxa-speech 0.1.0`), protocol v1 handshake, mock load/switch/unload (`whisper_base` -> `parakeet_unified_english` -> `unload_model`), offline fail-closed `model_unavailable` with zero downloads on empty dir for both `--engine whisper` and `--engine parakeet`, and real local load/unload of `ggml-base.bin` (`141.1 MB`, `4555.9 ms` cold Metal shader compile) and `ggml-small.bin` (`465.0 MB`, `1150.8 ms`). |
| **Cancellation** | `PASS` | Sent mid-stream `cancel` to bundled `voxa-speech`; received `cancelled` with zero `final` emitted, followed by clean recovery on a fresh monotonic `request_id`; `cargo test --locked -p voxa-speech-client --test mock_transport` passed. |
| **Replay** | `PASS` | Re-submitted retained synthetic PCM under a fresh monotonic `request_id` (`session_id=20`, single `final` per attempt); `cargo test --locked -p voxa-core --test transcript_workflow --test recovery` passed. |
| **Paste** | `PASS` | `codesign --verify --deep --strict` and entitlements verified on `Voxa.app` and `voxa-speech`; `cargo test --locked -p voxa-platform --test insertion` and `cargo test --locked -p voxa-core --test protection` passed; `bash tests/delivery.sh` passed all 12 delivery/compatibility checks plus `Private AppKit pasteboard checks passed`. |
| **CPU fallback** | `PASS` | Verified explicit `--backend cpu` + `TRANSCRIBE_BACKENDS=cpu` on bundled `voxa-speech` alongside `--backend auto` (Metal 4) on both local Whisper models (table below); `cargo test --locked -p voxa-speech-engine --test gpu_selection` passed. |

### Local Whisper CPU vs Metal 4 Measurements (1.5 s Synthetic PCM)

| Local Model | Size | Backend Preference | `finalization_ms` | `wall_ms` | Result |
| --- | ---: | --- | ---: | ---: | --- |
| `ggml-base.bin` | 141.1 MB | `cpu` (`TRANSCRIBE_BACKENDS=cpu`) | 476 ms | 476.3 ms | `PASS` |
| `ggml-base.bin` | 141.1 MB | `auto` (Metal 4) | 858 ms | 859.1 ms | `PASS` |
| `ggml-small.bin` | 465.0 MB | `cpu` (`TRANSCRIBE_BACKENDS=cpu`) | 1561 ms | 1561.9 ms | `PASS` |
| `ggml-small.bin` | 465.0 MB | `auto` (Metal 4) | 273 ms | 274.0 ms | `PASS` |

### Remaining Limitations on Apple Silicon

- **Parakeet Unified English GGUF**: `parakeet-unified-en-0.6b-Q8_0.gguf` was not present in the local fixture directory, so only offline fail-closed missing-model handling and mock streaming were exercised for Parakeet (no download was triggered).
- **Live GUI / Physical Microphone**: Interactive Accessibility paste into live desktop apps and physical microphone capture (`cargo test --locked -p voxa-audio --lib real_microphone -- --ignored --nocapture`) require an interactive desktop session with Microphone and Accessibility grants; automated checks used synthetic PCM and deterministic delivery profiles (see [`docs/dictation-compatibility.md`](dictation-compatibility.md)).

---

## Intel Mac (`x86_64-apple-darwin`) — `UNTESTED`

- **Status**: `UNTESTED` — not executed on physical Intel macOS hardware for this run.
- **Runbook**:
  1. Build the `x86_64` bundle on an Intel Mac:
     ```sh
     VOXA_SIGNING_IDENTITY=- ./build.sh --locked --target x86_64-apple-darwin
     python3 tests/packaging.py target/x86_64-apple-darwin/debug/Voxa.app --arch x86_64
     ```
  2. Run the hardware validation suite (with `--model-dir` pointing at verified local models if available):
     ```sh
     python3 tools/hardware_validation.py \
       --bundle target/x86_64-apple-darwin/debug/Voxa.app \
       --with-suite \
       --format json \
       --output hardware-report-macos-x86_64.json
     ```
  3. Exercise interactive hold-to-talk, hands-free toggle, cancellation, replay, paste into TextEdit/Terminal, and CPU fallback (`--backend cpu`) on the physical Intel Mac, then merge the JSON report.

---

## Windows (`x86_64-pc-windows-msvc`) — `UNTESTED`

- **Status**: `UNTESTED` — not executed on physical Windows 10/11 hardware for this run.
- **Runbook**:
  1. Build the desktop/worker binaries on Windows (add `whisper-cuda,parakeet-cuda` or `whisper-vulkan,parakeet-vulkan` on GPU hosts; see [`docs/windows-packaging.md`](windows-packaging.md) and [`docs/gpu-inference.md`](gpu-inference.md)):
     ```powershell
     cargo build --locked -p voxa-speech --features whisper,parakeet
     cargo check --locked -p voxa-core -p voxa-platform -p voxa-audio
     ```
  2. Run the hardware validation suite:
     ```powershell
     python tools\hardware_validation.py `
       --worker target\debug\voxa-speech.exe `
       --with-suite `
       --format json `
       --output hardware-report-windows.json
     ```
  3. Verify WASAPI microphone capture, global hotkey registration, `SendInput` paste / clipboard restoration, protected-field fallback, and CUDA/Vulkan-to-CPU fallback on physical Windows hardware, then merge the JSON report.

---

## Linux X11 & Wayland (`x86_64-unknown-linux-gnu`) — `UNTESTED`

- **Status**: `UNTESTED` — not executed on physical Linux X11 or Wayland hardware for this run.
- **Runbook**:
  1. Build the speech worker on Linux (add `whisper-cuda,parakeet-cuda`, `whisper-rocm,parakeet-rocm`, or `whisper-vulkan,parakeet-vulkan` on GPU hosts; see [`docs/linux-packaging.md`](linux-packaging.md) and [`docs/gpu-inference.md`](gpu-inference.md)):
     ```sh
     cargo build --locked -p voxa-speech --features whisper,parakeet
     cargo check --locked -p voxa-core -p voxa-platform -p voxa-audio
     ```
  2. Run once in an **X11** desktop session (`XDG_SESSION_TYPE=x11`) and once in a **Wayland** desktop session (`XDG_SESSION_TYPE=wayland`):
     ```sh
     python3 tools/hardware_validation.py \
       --worker target/debug/voxa-speech \
       --with-suite \
       --format json \
       --output "hardware-report-linux-${XDG_SESSION_TYPE:-x11}.json"
     ```
  3. Verify PipeWire/PulseAudio/ALSA capture, global shortcuts (X11 grab / Wayland GlobalShortcuts portal), paste delivery (XTest on X11 / RemoteDesktop portal or copy-only fallback on Wayland), and GPU-to-CPU fallback on physical Linux hardware, then merge both JSON reports.
