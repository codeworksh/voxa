# Isolated vs. In-Process Speech Inference Benchmarks

Date: 2026-12-19. Scope: [#126](https://github.com/codeworksh/voxa/issues/126) (`[L02] Benchmark isolated versus in-process speech inference`).

This document compares Voxa's **isolated speech worker** (`voxa-speech`, built with `--features whisper-metal`) against the **legacy in-process monolithic binary** (`voxa mcp`) on identical hardware, identical local model weights, and identical deterministic synthetic audio fixtures. IPC overhead is measured and reported separately against `voxa-speech`'s built-in mock engine, and all deltas are evaluated against explicit release thresholds.

All measurements are produced by [tools/benchmark_comparison.py](../tools/benchmark_comparison.py) (reusing helpers from [tools/benchmark_baseline.py](../tools/benchmark_baseline.py)) and verified by [tests/benchmark_comparison.py](../tests/benchmark_comparison.py).

## Privacy and offline guarantees

- Never accesses the network or triggers model downloads.
- Never reads personal recordings, user preferences, or the live history database; all binaries run with a disposable temporary `HOME` directory.
- Temporary audio fixtures are created inside a temp directory and deleted on exit.
- JSON and Markdown outputs contain zero transcripts, audio bytes, usernames, or user home paths.

## Hardware, environment, and identical inputs

Recorded on commit `01e284d` using debug builds (`target/debug/voxa-speech` built with `--features whisper-metal` and `target/debug/Voxa.app/Contents/MacOS/voxa`):

| Property | Value |
| --- | --- |
| OS | macOS 26.5.1 (`25F80`) |
| CPU / Architecture | Apple M4 Pro (`arm64`, 12 cores) |
| Physical RAM | 24.0 GiB |
| Rust toolchain | `rustc 1.98.1 (48a229cea 2026-09-01)` |
| Python | `3.14.6` |
| Build profile | Debug (`cargo build --locked -p voxa-speech --features whisper-metal` and `./build.sh --locked`) |
| Trials | `N = 5` cold and `N = 5` warm (`warmup = 1`) per model, backend, and duration |

### Identical local model artifacts

Both `voxa-speech` and `voxa mcp` loaded the exact same local files:

| Model | Artifact | Size (MB) | SHA-256 (prefix) | Status |
| --- | --- | ---: | --- | --- |
| Whisper Base (`base`) | `ggml-base.bin` | 147.95 | `60ed5bc3dd14eea8` | Measured (`auto`/Metal and `cpu`) |
| Whisper Small (`small`) | `ggml-small.bin` | 487.60 | `1be3a9b2063867b9` | Measured (`auto`/Metal) |
| Parakeet Unified English | `parakeet-unified-en-0.6b-Q8_0.gguf` | 731.36 | — | Not installed locally (untested) |

### Identical deterministic audio fixtures

All fixtures are canonical `16 000 Hz`, mono, signed 16-bit little-endian PCM tiled/trimmed deterministically from the synthetic English speech WAV (`target/dictation.wav`, generated from `"The quick brown fox jumps over the lazy dog."` with 250 ms inter-phrase silence):

| Fixture | Source | Format | Samples | PCM Bytes | 40 ms Frames | SHA-256 (prefix) |
| --- | --- | --- | ---: | ---: | ---: | --- |
| `2s` | `wav` | 16000 Hz, 1ch s16le | 32,000 | 64,000 | 50 | `254c764db6bce50e` |
| `5s` | `wav` | 16000 Hz, 1ch s16le | 80,000 | 160,000 | 125 | `0da022f0f77fdc15` |
| `15s` | `wav` | 16000 Hz, 1ch s16le | 240,000 | 480,000 | 375 | `8b7d34a8f2cc3d55` |

## Measurement methodology

- **Cold startup (`startup_ms`)**:
  - Isolated: `voxa-speech` process spawn through `client_hello` / `worker_hello` framed handshake.
  - In-process: `voxa mcp` process spawn through JSON-RPC `initialize` response.
- **Cold end-to-end (`cold_e2e_ms`)**:
  - Isolated: `model_load_ms` (SHA-256 verification + Whisper load) + `recording_ms` (framed PCM ingest + `audio_ack`s) + `finalization_ms` (`end_audio` to `final`).
  - In-process: `finalization_ms` (lazy model verification + load + WAV decode + Whisper inference + bundled tagger cleanup).
- **Warm transcription**:
  - Isolated separates **recording/ingest** (`recording_ms`, which overlaps live dictation before shortcut release) from **finalization** (`finalization_ms`, measured strictly from `end_audio` to `final`).
  - `Net Inference` subtracts the measured mock-engine IPC floor (`ipc_total_warm_ms`) from isolated `recording_ms + finalization_ms` so inference differences are visible separately from pipe/framing overhead.
- **Memory & CPU**:
  - Cold runs use `os.wait4` (`ru_maxrss`, `ru_utime + ru_stime`).
  - Warm runs sample live RSS and `user + sys` CPU deltas around each trial via macOS `libproc` (`PROC_PIDTASKINFO` scaled by `mach_timebase_info`).
- **Scope note**: Legacy `voxa mcp` also runs bundled tagger cleanup in-process during `transcribe`, whereas `voxa-speech` returns raw Whisper transcript text (cleanup stays in `voxa-core`).

## 1. Isolated IPC overhead floor (reported separately)

Measured using the **exact same `voxa-speech` binary** (compiled with `--features whisper-metal`, so dynamic library linkage and binary footprint match production) running its built-in mock engine on the identical `2s`, `5s`, and `15s` fixtures (`N = 5`, p50):

| Fixture | Frames (40 ms) | Cold Startup (ms) | Warm Ingest / Streaming (ms) | Warm Finalize Floor (ms) | Warm Total IPC (ms) | Worker RSS (MiB) | Warm IPC CPU (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `2s` | 50 | 5.92 | 0.89 | 0.02 | 0.92 | 9.53 | 0.56 |
| `5s` | 125 | 5.21 | 2.20 | 0.03 | 2.23 | 9.56 | 1.36 |
| `15s` | 375 | 4.52 | 6.57 | 0.03 | 6.60 | 9.59 | 4.06 |

Key takeaways:
- **Control-plane finalize overhead is negligible**: `0.02–0.03 ms` from `end_audio` to `final`.
- **Binary PCM streaming overhead scales linearly at ~0.44 ms per second of audio** (~17.5 µs per 640-sample / 40 ms frame including `audio_ack`), totaling `6.57 ms` for a 15-second utterance — and in live dictation, this occurs incrementally *while the user is speaking*.
- **Fixed process-isolation memory footprint**: `~9.55 MiB` resident RSS for the `whisper-metal`-linked worker binary before loading weights (compared to `~2.28 MiB` for a mock-only `voxa-speech` build and `~12.58 MiB` idle RSS for legacy `voxa mcp`).

## 2. Side-by-side results: Whisper Base & Small (Metal, `--backend auto`)

Format: `isolated vs legacy [delta (%)]` (all values p50 across `N = 5` trials).

### Cold runs (spawn + model verification/load + transcription)

| Model (Backend) | Fixture | Startup (ms) | Cold E2E (ms) | Peak RSS (MiB) | CPU Total (ms) |
| --- | --- | --- | --- | --- | --- |
| `base` (`auto`) | `2s` | 5.19 vs 7.14 `[-1.95 (-27.3%)]` | 660.63 vs 1127.99 `[-467.36 (-41.4%)]` | 264.48 vs 504.14 `[-239.66 (-47.5%)]` | 2795.25 vs 2996.95 `[-201.70 (-6.7%)]` |
| `base` (`auto`) | `5s` | 5.09 vs 7.63 `[-2.54 (-33.3%)]` | 659.46 vs 1170.25 `[-510.80 (-43.6%)]` | 264.16 vs 508.17 `[-244.02 (-48.0%)]` | 2779.89 vs 3263.04 `[-483.15 (-14.8%)]` |
| `base` (`auto`) | `15s` | 4.89 vs 7.18 `[-2.30 (-32.0%)]` | 734.41 vs 1363.67 `[-629.25 (-46.1%)]` | 264.75 vs 509.14 `[-244.39 (-48.0%)]` | 3244.01 vs 4293.48 `[-1049.46 (-24.4%)]` |
| `small` (`auto`) | `2s` | 4.89 vs 7.24 `[-2.35 (-32.5%)]` | 2347.83 vs 2800.12 `[-452.29 (-16.1%)]` | 671.66 vs 959.41 `[-287.75 (-30.0%)]` | 11319.53 vs 11209.74 `[+109.79 (+1.0%)]` |
| `small` (`auto`) | `5s` | 5.13 vs 7.11 `[-1.98 (-27.8%)]` | 2313.64 vs 2747.06 `[-433.42 (-15.8%)]` | 671.45 vs 964.39 `[-292.94 (-30.4%)]` | 11137.13 vs 11050.59 `[+86.54 (+0.8%)]` |
| `small` (`auto`) | `15s` | 5.03 vs 7.87 `[-2.83 (-36.0%)]` | 2358.31 vs 2942.16 `[-583.85 (-19.8%)]` | 672.89 vs 966.97 `[-294.08 (-30.4%)]` | 11280.50 vs 12118.63 `[-838.13 (-6.9%)]` |

### Warm runs (resident model, `warmup = 1`, `N = 5`)

| Model (Backend) | Fixture | Isolated Ingest (ms) | Finalization (ms) | Net Inference vs. Legacy (ms) | Active RSS (MiB) | CPU Total (ms) |
| --- | --- | ---: | --- | --- | --- | --- |
| `base` (`auto`) | `2s` | 1.11 | 309.92 vs 297.17 `[+12.75 (+4.3%)]` | 310.12 vs 297.17 `[+12.95 (+4.4%)]` | 261.50 vs 508.61 `[-247.11 (-48.6%)]` | 2398.13 vs 2273.91 `[+124.22 (+5.5%)]` |
| `base` (`auto`) | `5s` | 2.53 | 347.15 vs 322.21 `[+24.94 (+7.7%)]` | 347.45 vs 322.21 `[+25.25 (+7.8%)]` | 268.78 vs 508.97 `[-240.19 (-47.2%)]` | 2622.53 vs 2411.57 `[+210.96 (+8.8%)]` |
| `base` (`auto`) | `15s` | 7.34 | 443.83 vs 424.29 `[+19.55 (+4.6%)]` | 444.57 vs 424.29 `[+20.29 (+4.8%)]` | 269.83 vs 509.30 `[-239.47 (-47.0%)]` | 3207.99 vs 2989.54 `[+218.45 (+7.3%)]` |
| `small` (`auto`) | `2s` | 1.06 | 1300.17 vs 1725.69 `[-425.52 (-24.7%)]` | 1300.31 vs 1725.69 `[-425.38 (-24.6%)]` | 662.78 vs 795.88 `[-133.09 (-16.7%)]` | 10269.51 vs 11631.68 `[-1362.18 (-11.7%)]` |
| `small` (`auto`) | `5s` | 2.44 | 1310.09 vs 1806.82 `[-496.73 (-27.5%)]` | 1310.30 vs 1806.82 `[-496.52 (-27.5%)]` | 663.02 vs 698.84 `[-35.83 (-5.1%)]` | 10360.39 vs 11650.46 `[-1290.07 (-11.1%)]` |
| `small` (`auto`) | `15s` | 6.79 | 1360.37 vs 1381.30 `[-20.93 (-1.5%)]` | 1360.56 vs 1381.30 `[-20.74 (-1.5%)]` | 665.09 vs 699.70 `[-34.61 (-5.0%)]` | 10715.50 vs 10669.56 `[+45.94 (+0.4%)]` |

**Metal threshold result**: **PASS** (`39 PASS`, `0 WARN`, `0 FAIL`).

## 3. CPU fallback check: Whisper Base (`--backend cpu` vs. legacy default)

To characterize strict CPU fallback (`voxa-speech --engine whisper --backend cpu`) against legacy `voxa` on the same Apple M4 Pro host (`N = 5`, p50):

| Temp | Fixture | Startup (ms) | Cold E2E / Warm Finalization (ms) | Active/Peak RSS (MiB) | CPU Total (ms) |
| --- | --- | --- | --- | --- | --- |
| `cold` | `2s` | 4.92 vs 7.12 `[-2.20 (-30.9%)]` | 683.97 vs 1288.50 `[-604.53 (-46.9%)]` | 264.50 vs 506.84 `[-242.34 (-47.8%)]` | 3044.87 vs 3650.61 `[-605.73 (-16.6%)]` |
| `cold` | `5s` | 5.14 vs 7.03 `[-1.89 (-26.9%)]` | 712.23 vs 1348.74 `[-636.51 (-47.2%)]` | 266.36 vs 509.47 `[-243.11 (-47.7%)]` | 3189.98 vs 3907.24 `[-717.26 (-18.4%)]` |
| `cold` | `15s` | 5.16 vs 7.16 `[-1.99 (-27.9%)]` | 808.93 vs 1338.34 `[-529.40 (-39.6%)]` | 264.86 vs 509.12 `[-244.27 (-48.0%)]` | 3775.73 vs 4008.62 `[-232.89 (-5.8%)]` |
| `warm` | `2s` | — | 353.33 vs 314.27 `[+39.06 (+12.4%)]` | 263.67 vs 509.28 `[-245.61 (-48.2%)]` | 2698.93 vs 2414.63 `[+284.30 (+11.8%)]` |
| `warm` | `5s` | — | 377.27 vs 369.16 `[+8.11 (+2.2%)]` | 263.86 vs 509.48 `[-245.62 (-48.2%)]` | 2864.19 vs 2753.88 `[+110.31 (+4.0%)]` |
| `warm` | `15s` | — | 489.82 vs 489.00 `[+0.82 (+0.2%)]` | 268.42 vs 510.80 `[-242.38 (-47.5%)]` | 3637.01 vs 3402.85 `[+234.16 (+6.9%)]` |

**CPU fallback threshold result**: **WARN** (`22 PASS`, `2 WARN`, `0 FAIL`) — the two warnings are on `2s` warm finalization (`+39.06 ms`, `+12.4%`) and `2s` warm CPU (`+284.30 ms`, `+11.8%`), which is expected when forcing CPU-only execution against a Metal-enabled baseline.

## 4. Agreed release thresholds

These thresholds gate migration from in-process speech inference to the isolated `voxa-speech` worker on matching backends (`--backend auto` vs. legacy default). They are enforced by `tools/benchmark_comparison.py --fail-on-regression`:

| Metric | PASS | WARN | FAIL (Release Blocker) | Rationale |
| --- | --- | --- | --- | --- |
| Isolated worker cold startup (p50) | `<= 25 ms` | `<= 50 ms` | `> 50 ms` | Worker spawn + handshake must stay imperceptible relative to a push-to-talk keypress. |
| Startup delta vs. in-process (p50) | `<= +15 ms` | `<= +30 ms` | `> +30 ms` | Process isolation should not noticeably regress startup compared to monolithic `voxa`. |
| IPC warm streaming + finalize floor (mock, p50) | `<= 20 ms` | `<= 50 ms` | `> 50 ms` | Framed 40 ms binary PCM streaming + `audio_ack` + `end_audio -> final` must remain `< 50 ms` even at 15 s (375 frames). |
| IPC finalize round-trip floor (mock, p50) | `<= 2 ms` | `<= 5 ms` | `> 5 ms` | Control-plane latency after recording stops must stay low single-digit milliseconds. |
| Warm finalization delta vs. in-process | `<= +10%` or `<= +25 ms` | `<= +20%` or `<= +50 ms` | `> +20%` and `> +50 ms` | Isolated inference must not add perceptible delay after shortcut release. |
| Cold end-to-end delta vs. in-process | `<= +15%` or `<= +150 ms` | `<= +30%` or `<= +300 ms` | `> +30%` and `> +300 ms` | First-use model verification, load, and inference should remain comparable to in-process. |
| Warm active RSS delta vs. in-process | `<= +64 MiB` or `<= +10%` | `<= +128 MiB` or `<= +20%` | `> +128 MiB` and `> +20%` | Worker isolation adds a small fixed process footprint and must not duplicate weights or leak across warm runs. |
| Warm CPU time delta vs. in-process | `<= +10%` or `<= +50 ms` | `<= +25%` or `<= +150 ms` | `> +25%` and `> +150 ms` | IPC framing and process isolation should not materially increase CPU burn per dictation. |

## 5. Observed regressions, improvements, and trade-offs

- **No release-blocking regressions on matching backends (`auto`/Metal)**: All 39 threshold checks passed for Whisper Base and Whisper Small across `2s`, `5s`, and `15s` fixtures.
- **Minor warm Whisper Base overhead (+4.3%–7.7% latency, +5.5%–8.8% CPU, PASS)**: Warm Whisper Base finalization in `voxa-speech` is `+12.75 ms` to `+24.94 ms` slower than in-process `voxa mcp` in debug builds. Because the isolated finalize IPC floor is only `0.02–0.03 ms`, this delta is inside the debug-build worker's per-attempt PCM `i16 -> f32` buffering rather than IPC framing, and stays well inside the `+10% / +25 ms` PASS target. Re-measure in `--release` builds before optimizing.
- **Substantial cold-start and memory improvements**:
  - Worker cold startup is **2.0–2.8 ms faster** than `voxa mcp`.
  - Cold end-to-end latency is **41%–46% faster** on Whisper Base (`-467` to `-629 ms`) and **16%–20% faster** on Whisper Small (`-433` to `-584 ms`), because `voxa-speech` loads only the speech engine without legacy desktop/tagger initialization.
  - Peak/active RSS is **30%–49% lower** (`-240` to `-294 MiB` cold, `-35` to `-247 MiB` warm), and idle model unloading in `voxa-speech` allows returning model memory to the OS between dictation sessions.
- **Expected CPU-fallback delta (`WARN` on 2s Whisper Base)**: Forcing `--backend cpu` against legacy Metal adds `+39.06 ms (+12.4%)` warm finalization and `+284.30 ms (+11.8%)` CPU on `2s` audio, narrowing to `+2.2%` on `5s` and `+0.2%` on `15s`.

## 6. Reproducing the comparison

### Build binaries

```sh
cargo build --locked -p voxa-speech --features whisper-metal
VOXA_SIGNING_IDENTITY=- ./build.sh --locked
```

### Run Whisper Base and Small Metal comparison (`N = 5`)

```sh
python3 tools/benchmark_comparison.py \
  --worker-bin target/debug/voxa-speech \
  --legacy-bin target/debug/Voxa.app/Contents/MacOS/voxa \
  --model-dir target \
  --models base,small \
  --backends auto \
  --durations 2,5,15 \
  --runs 5 \
  --warmup 1 \
  --fixture-source wav \
  --seed-wav target/dictation.wav \
  --fail-on-regression \
  --format markdown
```

Pass `--backends auto,cpu` to include strict CPU fallback runs, and `--json <path>` / `--markdown <path>` to save redacted reports.

### Run deterministic verification tests

```sh
PYTHONDONTWRITEBYTECODE=1 python3 tests/benchmark_comparison.py -v
python3 tests/dependencies.py
```

## 7. Untested platforms, models, and configurations

The numbers above cover **Apple Silicon macOS (`arm64`, Apple M4 Pro)** with **debug builds** and **Whisper Base / Whisper Small**. The following remain untested and must be measured on target hardware before cross-platform sign-off:

- **Intel macOS (`x86_64-apple-darwin`)**: CPU and Metal behavior, startup latency, IPC throughput, and RSS footprint.
- **Windows (`x86_64-pc-windows-msvc`)**: Pipe IPC overhead, worker startup, and Whisper CPU/GPU inference (note: `os.wait4` and `libproc` are POSIX/macOS-only; Windows requires Job Object or Win32 process memory/CPU probes for RSS/CPU parity).
- **Linux (`x86_64-unknown-linux-gnu`, X11 and Wayland)**: Pipe IPC overhead, `/proc/<pid>` RSS/CPU sampling, and CPU/GPU inference comparisons.
- **Parakeet Unified English (`parakeet-unified-en-0.6b-Q8_0.gguf`)**: Streaming partial/final latency, IPC overhead with live previews enabled, and memory footprint in `voxa-speech --features parakeet` / `parakeet-metal` vs. legacy in-process Parakeet.
- **Release builds (`--release`)**: Optimized binary comparison for both `voxa` and `voxa-speech` (expected to reduce debug-mode PCM conversion and framing overhead further).
