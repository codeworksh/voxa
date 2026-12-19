# Performance Baselines

Date: 2026-12-19. Scope: [#125](https://github.com/codeworksh/voxa/issues/125) (`[L01] Baseline startup, latency, memory and CPU usage`).

This document records reproducible cold and warm baselines for startup time, recording/streaming ingest latency, transcript finalization latency, resident/peak memory (RSS), and CPU usage before legacy macOS code is removed. All measurements are produced by [benchmark_baseline.py](../tools/benchmark_baseline.py) and verified by [tests/benchmark_baseline.py](../tests/benchmark_baseline.py).

## Privacy and offline guarantees

- The harness never accesses the network or triggers model downloads.
- It never reads personal recordings, user preferences, or the live history database; legacy `voxa` runs execute with a disposable temporary `HOME` directory.
- Audio fixtures are generated in a temporary directory and deleted on exit.
- Output reports (JSON and Markdown) never include transcript text, raw audio bytes, usernames, or user home paths.

## Hardware and environment

Recorded on clean commit `1ef70c9` using debug binaries (`target/debug/Voxa.app/Contents/MacOS/voxa` and `target/debug/voxa-speech`):

| Property | Value |
| --- | --- |
| OS | macOS 26.5.1 (`25F80`) |
| CPU / Architecture | Apple M4 Pro (`arm64`, 12 cores) |
| Physical RAM | 24.0 GiB |
| Rust toolchain | `rustc 1.98.1 (48a229cea 2026-09-01)` |
| Python | `3.14.6` |
| Build profile | Debug (`cargo build --locked` / `./build.sh --locked`) |

## Models and audio fixtures

### Models evaluated

| Model | File | Size | Status on baseline host |
| --- | --- | ---: | --- |
| Standalone worker mock | built-in `MockEngine` | 0 B | Measured (cold & warm, `N = 5`) |
| Whisper Base (legacy) | `ggml-base.bin` | 147.95 MB | Measured (cold & warm, `N = 5`) |
| Whisper Small (legacy) | `ggml-small.bin` | 487.60 MB | Measured (cold & warm, `N = 5`) |
| Parakeet Unified English | `parakeet-unified-en-0.6b-Q8_0.gguf` | 731.36 MB | Not installed on this host (untested) |

### Deterministic synthetic audio fixtures

All fixtures use Voxa's canonical PCM format (`16 000 Hz`, mono, signed 16-bit little-endian; 640 samples / 40 ms per streaming frame).

1. **Cross-platform synthetic waveform (`--fixture-source synthetic`)**: Pure-Python multi-formant voiced/unvoiced envelope with 4 Hz syllable modulation and 250 ms pauses every 2.0 s. Used for CI, non-macOS hosts, and `voxa-speech` IPC framing/streaming baselines.
2. **Synthetic speech WAV (`--fixture-source wav --seed-wav target/dictation.wav` or `--fixture-source say`)**: Deterministic tiling (with 250 ms inter-phrase silence) and trimming of the `say`-generated English sentence `"The quick brown fox jumps over the lazy dog."` (identical to `smoke.sh` and `tests/dictation.sh`). Used for real Whisper/Parakeet decoding so the model runs real token generation and bundled cleanup without touching personal audio.

| Fixture | Duration | Samples | PCM Bytes | `synthetic` SHA-256 (prefix) | `wav` (speech seed) SHA-256 (prefix) |
| --- | ---: | ---: | ---: | --- | --- |
| `2s` | 2.0 s | 32,000 | 64,000 | `f40dd05f85f2ed2c` | `254c764db6bce50e` |
| `5s` | 5.0 s | 80,000 | 160,000 | `7ccb6ed4b6826dbb` | `0da022f0f77fdc15` |
| `15s` | 15.0 s | 240,000 | 480,000 | `257a45a7f1c1e696` | `8b7d34a8f2cc3d55` |

## Measurement procedure

### Cold vs. warm definitions

- **Cold CLI startup**: Spawns a fresh process (`voxa --help` or `voxa-speech --version`) for each trial (`N = 5`), waiting with `os.wait4` to capture wall time, peak RSS (`ru_maxrss`), and `user + sys` CPU time.
- **Cold transcription**: Spawns a fresh process per trial (`N = 5` per fixture duration), performs handshake/initialize, samples pre-model idle RSS, loads/verifies the model, runs one transcription, samples active RSS, and reaps peak RSS and CPU via `os.wait4`.
- **Warm transcription**: Keeps a single process alive with the model resident in memory, runs 1 discarded warmup transcription, and then executes `N = 5` measured trials per fixture duration. Live RSS and `user + sys` CPU deltas are sampled before and after each trial via macOS `libproc` (`PROC_PIDTASKINFO` scaled with `mach_timebase_info`) or Linux `/proc/<pid>/{status,stat}`.

### Separating recording latency from finalization latency

- In the **standalone speech worker (`voxa-speech`)**, `recording_ms` measures `begin_audio` through streaming all canonical 640-sample binary PCM16 frames and receiving every `audio_ack`. `finalization_ms` separately measures `end_audio` through the terminal `final` event.
- In the **legacy monolithic binary (`voxa mcp --audio-dir`)**, audio is passed as a pre-recorded WAV file rather than live streaming chunks; `recording_ms` is therefore marked `—` and `finalization_ms` covers file decode, Whisper inference, and bundled tagger cleanup (plus model SHA-256 verification and load on cold runs).
- **Statistics**: Every metric reports `n`, `min`, `p50` (median), `p95`, `mean`, sample `stdev` (`±`), and `variance` (`stdev^2`). Real-time factor is `RTF = finalization_ms / (duration_s * 1000)`.

## Recorded baselines (Apple M4 Pro, macOS 26.5.1, `N = 5`)

### 1. Cold CLI process startup

| Binary | Runs | Startup ms (`min / p50 / p95 / sd`) | Peak RSS (MiB) | CPU Total (ms) | CPU % |
| --- | ---: | --- | --- | --- | --- |
| `voxa-speech --version` | 5 | 1.93 / 2.18 / 5.36 (sd 1.73) | 1.75 (±0.00) | 1.27 (±0.42) | 57.51 (±9.97) |
| `voxa --help` | 5 | 5.20 / 5.97 / 16.10 (sd 5.71) | 11.98 (±0.01) | 4.80 (±1.21) | 78.24 (±18.28) |

### 2. Standalone speech worker IPC floor (`voxa-speech`, mock engine, `synthetic` fixtures)

Establishes the framed pipe protocol overhead floor with recording/streaming ingest separated from finalization:

| Component | Temp | Fixture | Runs | Startup (ms) | Recording (ms) | Finalization (ms) | Idle RSS (MiB) | Active/Peak RSS (MiB) | CPU (ms) | CPU % |
| --- | --- | --- | ---: | --- | --- | --- | --- | --- | --- | --- |
| `voxa-speech (mock)` | cold | 2s | 5 | 2.20 (±0.53) | 0.81 (±0.13) | 0.03 (±0.03) | 2.16 (±0.00) | 2.23 (±0.01) | 2.00 (±0.24) | 58.24 (±4.08) |
| `voxa-speech (mock)` | cold | 5s | 5 | 2.33 (±0.42) | 2.27 (±0.16) | 0.04 (±0.00) | 2.16 (±0.00) | 2.23 (±0.01) | 3.16 (±0.25) | 61.07 (±0.48) |
| `voxa-speech (mock)` | cold | 15s | 5 | 2.32 (±0.18) | 6.69 (±0.17) | 0.04 (±0.00) | 2.16 (±0.00) | 2.23 (±0.01) | 5.72 (±0.21) | 60.97 (±0.78) |
| `voxa-speech (mock)` | warm | 2s | 5 | — | 0.95 (±0.03) | 0.03 (±0.01) | 2.16 (±0.00) | 2.27 (±0.01) | 0.61 (±0.03) | 62.26 (±0.57) |
| `voxa-speech (mock)` | warm | 5s | 5 | — | 2.19 (±0.02) | 0.03 (±0.00) | 2.16 (±0.00) | 2.28 (±0.01) | 1.35 (±0.01) | 60.76 (±0.72) |
| `voxa-speech (mock)` | warm | 15s | 5 | — | 6.66 (±0.28) | 0.03 (±0.01) | 2.16 (±0.00) | 2.28 (±0.00) | 4.13 (±0.15) | 61.26 (±0.45) |

### 3. Legacy monolithic `voxa` (`voxa mcp`, Whisper Base & Small, `wav` speech fixtures)

Values are `p50 (±stdev)`. Cold `finalization_ms` includes model verification, model load, decode, and bundled tagger cleanup; warm `finalization_ms` measures decode + cleanup with the model resident.

| Component | Temp | Fixture | Runs | Startup (ms) | Recording (ms) | Finalization (ms) | RTF | Idle RSS (MiB) | Active/Peak RSS (MiB) | CPU (ms) | CPU % |
| --- | --- | --- | ---: | --- | --- | --- | --- | --- | --- | --- | --- |
| `legacy-voxa (base)` | cold | 2s | 5 | 9.65 (±1.09) | — | 2521.70 (±725.44) | 1.26 (±0.36) | 12.56 (±0.02) | 510.53 (±18.91) | 3900.52 (±254.41) | 153.04 (±59.53) |
| `legacy-voxa (base)` | cold | 5s | 5 | 6.83 (±1.08) | — | 1156.66 (±23.76) | 0.23 (±0.01) | 12.58 (±0.01) | 506.67 (±2.61) | 3148.41 (±62.95) | 271.15 (±2.87) |
| `legacy-voxa (base)` | cold | 15s | 5 | 6.77 (±0.20) | — | 1217.89 (±18.95) | 0.08 (±0.00) | 12.59 (±0.01) | 507.97 (±2.60) | 3586.66 (±98.98) | 291.32 (±3.61) |
| `legacy-voxa (base)` | warm | 2s | 5 | — | — | 312.45 (±14.40) | 0.16 (±0.01) | 12.55 (±0.00) | 509.66 (±0.06) | 2405.93 (±106.72) | 767.15 (±2.74) |
| `legacy-voxa (base)` | warm | 5s | 5 | — | — | 349.26 (±5.43) | 0.07 (±0.00) | 12.55 (±0.00) | 511.03 (±0.57) | 2633.34 (±27.73) | 753.01 (±5.34) |
| `legacy-voxa (base)` | warm | 15s | 5 | — | — | 465.90 (±19.88) | 0.03 (±0.00) | 12.55 (±0.00) | 519.00 (±1.27) | 3350.47 (±140.86) | 715.72 (±3.84) |
| `legacy-voxa (small)` | cold | 2s | 5 | 7.05 (±1.09) | — | 2950.06 (±348.49) | 1.48 (±0.17) | 12.58 (±0.01) | 960.89 (±124.56) | 11811.19 (±844.58) | 384.13 (±19.02) |
| `legacy-voxa (small)` | cold | 5s | 5 | 6.69 (±0.30) | — | 2814.06 (±109.02) | 0.56 (±0.02) | 12.58 (±0.02) | 964.27 (±2.22) | 11178.77 (±536.45) | 394.38 (±5.76) |
| `legacy-voxa (small)` | cold | 15s | 5 | 7.09 (±1.22) | — | 2770.18 (±89.01) | 0.18 (±0.01) | 12.58 (±0.02) | 963.70 (±33.24) | 11016.54 (±510.57) | 395.92 (±5.57) |
| `legacy-voxa (small)` | warm | 2s | 5 | — | — | 1257.76 (±25.66) | 0.63 (±0.01) | 12.61 (±0.00) | 800.59 (±40.42) | 9888.74 (±148.67) | 785.74 (±5.88) |
| `legacy-voxa (small)` | warm | 5s | 5 | — | — | 1309.57 (±42.19) | 0.26 (±0.01) | 12.61 (±0.00) | 800.61 (±0.02) | 10232.72 (±161.40) | 780.53 (±13.66) |
| `legacy-voxa (small)` | warm | 15s | 5 | — | — | 1370.25 (±58.53) | 0.09 (±0.00) | 12.61 (±0.00) | 800.64 (±0.02) | 10538.08 (±239.08) | 769.18 (±17.64) |

> [!NOTE]
> The first cold 2 s Whisper Base trial includes one-time OS file-cache and GPU/Metal kernel initialization (~725 ms stdev across the 5 cold trials). Subsequent cold runs (5 s and 15 s) settle to ~1.16–1.22 s (±19–24 ms), giving an effective cold model-load + verification overhead of ~800 ms for Whisper Base and ~1.45–1.65 s for Whisper Small.

## Reproducing the baselines

### Fast synthetic / CI mode (no model weights required)

```sh
cargo build --locked -p voxa-speech
python3 tools/benchmark_baseline.py \
  --mode worker \
  --runs 5 \
  --fixture-source synthetic \
  --format markdown
```

### Legacy macOS app with local Whisper and/or Parakeet models

Build the debug bundle (or point `--legacy-bin` at an existing build) and provide a synthetic speech seed WAV (e.g., generated by `bash tests/dictation.sh` or `--fixture-source say` in an interactive macOS desktop session):

```sh
VOXA_SIGNING_IDENTITY=- ./build.sh --locked
python3 tools/benchmark_baseline.py \
  --mode legacy \
  --legacy-models base,small \
  --runs 5 \
  --warmup 1 \
  --durations 2,5,15 \
  --fixture-source wav \
  --seed-wav target/dictation.wav \
  --format markdown
```

To include Parakeet Unified English when `parakeet-unified-en-0.6b-Q8_0.gguf` is installed locally, pass `--legacy-models parakeet,base,small`. Use `--json <path>` and `--markdown <path>` to save structured reports.

### Harness verification test

```sh
python3 tests/benchmark_baseline.py
```

## Untested platforms, models, and scenarios

The measurements above cover Apple Silicon macOS (`arm64`) with debug builds, `voxa-speech` (mock engine), and legacy Whisper Base and Whisper Small. The following remain untested and should be recorded on target hardware before removing legacy code or signing off cross-platform parity:

- **Intel macOS (`x86_64-apple-darwin`)**: CPU-only and Metal/GPU behavior, startup time, and memory footprint.
- **Windows (`x86_64-pc-windows-msvc`)**: `voxa-speech` startup, pipe IPC throughput, RSS/CPU sampling (note: `os.wait4` and `libproc` are POSIX/macOS-only; Windows runs record wall-clock latency and require a Windows RSS/CPU probe or Job Object instrumentation for memory/CPU parity).
- **Linux (`x86_64-unknown-linux-gnu`, X11 and Wayland)**: `voxa-speech` startup, `/proc/<pid>` RSS/CPU sampling, and GPU/CPU inference baselines.
- **Parakeet Unified English (`parakeet-unified-en-0.6b-Q8_0.gguf`)**: Streaming partial/final latency and RSS in both legacy `voxa` and `voxa-speech --features parakeet` / `parakeet-metal`.
- **Standalone `voxa-speech` native inference builds**: `--features whisper`, `--features whisper-metal`, `--features parakeet`, and `--features parakeet-metal` compared head-to-head against the legacy monolithic numbers above.
- **Release builds (`--release`) and GUI idle overlay**: Release optimization impact on inference latency and long-running GPUI overlay idle CPU/RSS.
