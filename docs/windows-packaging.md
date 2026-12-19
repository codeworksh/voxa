# Windows Packaging and Installer

Voxa packages a self-contained Windows Installer (`.msi`) built with WiX v4. The installer delivers the desktop executable (`voxa.exe`), the isolated speech worker (`voxa-speech.exe`), license notices, package metadata, and a Start Menu shortcut without bundling speech model weights or personal data.

## Architecture Support

| Architecture | Rust Target | WiX `-arch` | Support Tier | Speech Backends | Hardware Status |
| --- | --- | --- | --- | --- | --- |
| Windows x64 (Windows 10/11 64-bit) | `x86_64-pc-windows-msvc` | `x64` | **Primary** | CPU (`parakeet`, `whisper`), Vulkan (`*-vulkan`), CUDA (`*-cuda`) | Pending clean Windows x64 VM verification |
| Windows ARM64 (Windows 11 ARM64) | `aarch64-pc-windows-msvc` | `arm64` | **Experimental** | CPU (`parakeet`, `whisper`), Vulkan (`*-vulkan`) | Untested on native Windows ARM64 hardware; CUDA is unsupported on ARM64 |

## Installation Layout and Worker Discovery

The MSI installs into `%ProgramFiles%\Voxa\` (`ProgramFiles64Folder\Voxa`) with the speech worker co-located directly beside the desktop binary:

```text
%ProgramFiles%\Voxa\
  voxa.exe
  voxa-speech.exe
  voxa-package-manifest.json
  README-Windows.txt
  licenses\
    LICENSE.txt
    Apache-2.0.txt
    Hex-MIT.txt
    Cleanup.txt
```

This layout matches the primary trusted candidate in [`crates/voxa-speech-client/src/locator.rs`](../crates/voxa-speech-client/src/locator.rs) (`InstallLayout::Windows`):

- `WorkerLocator` resolves `voxa-speech.exe` relative to `voxa.exe` without consulting `PATH` or the current working directory.
- `voxa.exe`, `voxa-speech.exe`, and `voxa-speech-client` versions must match (`package.py` verifies `Cargo.toml`, `crates/voxa-speech/Cargo.toml`, and `crates/voxa-speech-client/Cargo.toml` before staging).
- `voxa-speech.exe` is probed for `--version` (`voxa-speech <version>`) and a framed speech protocol v1 handshake before the supervisor reports readiness.

## Runtime Dependencies

- **Visual C++ Runtime**: Requires the Microsoft Visual C++ 2015–2022 Redistributable matching the installer architecture (`x64` or `arm64`). For fully self-contained app-local deployments, pass `-RuntimeDlls` to `packaging/windows/package.ps1` (or `--runtime-dll` to `packaging/windows/package.py`) to co-locate `vcruntime140.dll`, `vcruntime140_1.dll`, and `msvcp140.dll` in `%ProgramFiles%\Voxa\`.
- **Optional GPU Drivers**: Speech GPU acceleration is probed passively at runtime (see [`docs/gpu-inference.md`](gpu-inference.md)) and is never bundled in the installer:
  - NVIDIA CUDA 12.0+ (`%SystemRoot%\System32\nvcuda.dll`, R525+ driver) on `x64` CUDA builds.
  - Vulkan 1.2+ (`%SystemRoot%\System32\vulkan-1.dll`) on Vulkan builds.
  - CPU inference always works offline with no GPU driver installed.
- **No Bundled Model Weights or User Data**: `package.py` rejects `.gguf`, `.bin`, audio, database, and signing key files from the staging directory. Users download or import verified speech models separately into `%LOCALAPPDATA%\Voxa\models`.

## User Data Paths and Uninstall Behavior

Per [`crates/voxa-platform/src/paths.rs`](../crates/voxa-platform/src/paths.rs) and [`crates/voxa-platform-windows/src/launch_at_login.rs`](../crates/voxa-platform-windows/src/launch_at_login.rs):

| Data | Windows Location | Removed on Uninstall? |
| --- | --- | --- |
| Installed binaries, licenses, manifest | `%ProgramFiles%\Voxa\` | Yes |
| Start Menu shortcut | `%ProgramData%\Microsoft\Windows\Start Menu\Programs\Voxa\` | Yes |
| User settings | `%APPDATA%\Voxa\settings` | Preserved |
| Verified local speech models | `%LOCALAPPDATA%\Voxa\models` | Preserved |
| Optional transcript history (off by default) | `%LOCALAPPDATA%\Voxa\history` | Preserved |
| Temporary runtime files | `%LOCALAPPDATA%\Voxa\Temp` | Preserved |
| Optional Launch at Login entry (off by default) | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`Voxa`) | User-managed via Settings |

## Build Prerequisites (Windows Host)

1. Rust toolchain (`rustup target add x86_64-pc-windows-msvc`; optionally `aarch64-pc-windows-msvc`).
2. Visual Studio 2022 Build Tools with the **Desktop development with C++** workload and CMake (required to build `transcribe-cpp` in `voxa-speech.exe`).
3. Python 3.9+ (`py -3` or `python3`).
4. WiX Toolset v4 CLI:

```powershell
dotnet tool install --global wix
wix --version
```

5. Optional: Windows SDK (`signtool.exe`) and a code-signing certificate thumbprint for Authenticode signing.

## Building and Staging the Installer

### 1. Stage and verify layout (cross-platform)

`packaging/windows/package.py` runs on macOS, Linux, and Windows to validate version sync, stage binaries/licenses, compute SHA-256 digests in `voxa-package-manifest.json`, and reject unsafe or disallowed files:

```sh
python3 packaging/windows/package.py stage \
  --app-exe path/to/voxa.exe \
  --worker-exe path/to/voxa-speech.exe \
  --stage-dir target/windows-package/x64/stage \
  --arch x64 \
  --speech-backend cpu

python3 packaging/windows/package.py verify target/windows-package/x64/stage
```

### 2. Build the MSI on Windows

From a Windows PowerShell prompt at the repository root:

```powershell
# Build voxa-speech.exe (CPU path), stage with voxa.exe, and build the x64 MSI
.\packaging\windows\package.ps1 `
  -Arch x64 `
  -Profile release `
  -SpeechBackend cpu `
  -AppExe target\x86_64-pc-windows-msvc\release\voxa.exe `
  -BuildWorker
```

To bundle app-local VC++ runtime DLLs and sign the worker, app, and MSI:

```powershell
.\packaging\windows\package.ps1 `
  -Arch x64 `
  -Profile release `
  -SpeechBackend vulkan `
  -AppExe target\x86_64-pc-windows-msvc\release\voxa.exe `
  -BuildWorker `
  -RuntimeDlls @("C:\path\to\vcruntime140.dll", "C:\path\to\vcruntime140_1.dll", "C:\path\to\msvcp140.dll") `
  -SignThumbprint "<40-HEX-CERT-THUMBPRINT>"
```

Outputs under `target\windows-package\<arch>\`:
- `Voxa-<version>-<arch>.msi`
- `Voxa-<version>-<arch>.msi.sha256`
- `stage\voxa-package-manifest.json`

## Clean Windows Environment Verification Checklist

Run these steps on a clean Windows 10/11 x64 VM (snapshot before starting so each test starts cleanly).

### 1. Fresh Install

1. Verify the MSI SHA-256 matches `Voxa-<version>-x64.msi.sha256`.
2. Install with verbose logging:
   ```powershell
   msiexec /i Voxa-0.1.0-x64.msi /l*v install.log
   ```
3. Confirm exit code `0` and confirm `%ProgramFiles%\Voxa\` contains `voxa.exe`, `voxa-speech.exe`, `voxa-package-manifest.json`, `README-Windows.txt`, and `licenses\`.
4. Confirm no `.gguf`, `.bin`, or audio files were installed.
5. Verify the bundled worker directly from the installed directory:
   ```powershell
   & "$env:ProgramFiles\Voxa\voxa-speech.exe" --version
   ```
   Expected output: `voxa-speech 0.1.0`.
6. Launch **Voxa** from the Start Menu (`Voxa -> Voxa`) and confirm the app starts without missing-DLL errors and connects to `voxa-speech.exe`.

### 2. Dictation

1. Confirm microphone access is granted in Windows Privacy settings and select a working input device in Voxa Settings.
2. Download or import a verified local speech model (e.g., Whisper Base or Parakeet Unified English) into `%LOCALAPPDATA%\Voxa\models`.
3. Open Notepad in a blank document.
4. Trigger hold-to-talk (or hands-free), speak a short test phrase, and release. Confirm the transcript appears once in Notepad and preserves any newer clipboard entry.
5. Verify cancellation (`Esc` during recording): confirm no text is pasted and audio/capture resources are released.
6. Verify protected-field safety: focus a Windows password field (or UAC/elevated window) and confirm automatic paste is blocked and manual copy fallback is offered safely.

### 3. Upgrade

1. With version `N` installed, configure a recognizable setting in `%APPDATA%\Voxa\settings` and keep a verified model in `%LOCALAPPDATA%\Voxa\models`.
2. Build or obtain version `N+1` (higher `ProductVersion`, same `UpgradeCode` `8E7B4C2A-9F31-4D68-B5A2-3C1E7D4F9A01`).
3. Quit running Voxa (or verify Windows Installer closes/restarts cleanly) and run:
   ```powershell
   msiexec /i Voxa-0.1.1-x64.msi /l*v upgrade.log
   ```
4. Confirm **Settings -> Apps -> Installed apps** shows exactly one **Voxa** entry with the new version (no duplicate entries).
5. Confirm `& "$env:ProgramFiles\Voxa\voxa-speech.exe" --version` reports `voxa-speech 0.1.1`.
6. Launch Voxa and confirm saved settings and models in `%APPDATA%\Voxa` and `%LOCALAPPDATA%\Voxa` were preserved and dictation still works.
7. Confirm installing the older version `N` over `N+1` is blocked with `"A newer version of Voxa is already installed."`

### 4. Uninstall

1. Quit Voxa (and disable Launch at Login if enabled).
2. Uninstall via **Settings -> Apps -> Installed apps -> Voxa -> Uninstall** or:
   ```powershell
   msiexec /x Voxa-0.1.1-x64.msi /l*v uninstall.log
   ```
3. Confirm `%ProgramFiles%\Voxa\` and the Start Menu `Voxa` folder are removed cleanly with no leftover `.exe` files.
4. Confirm `%APPDATA%\Voxa` and `%LOCALAPPDATA%\Voxa` remain intact for user data safety (and document manual removal `Remove-Item -Recurse "$env:APPDATA\Voxa", "$env:LOCALAPPDATA\Voxa"` for a complete wipe).

## Verification Status and Untested Platforms

### Automated Cross-Platform Checks

- `python3 tests/windows_packaging.py` — validates staging layout, version synchronization, SHA-256 manifest verification, rejection of missing/tampered/disallowed files and symlink escapes, WiX v4 XML schema and upgrade/uninstall invariants in `packaging/windows/voxa.wxs`, and PowerShell/doc invariants.
- `python3 tests/dependencies.py` — validates workspace dependency centralization and target isolation.
- `cargo test --locked -p voxa-platform-windows` — validates Windows platform adapter unit tests.

### Untested Platforms and Environments

The following require a native Windows host/VM and remain untested until run in a clean Windows environment:

- **Native Windows x64 MSI build**: Running `wix build` via `packaging/windows/package.ps1` with real Windows `voxa.exe` and `voxa-speech.exe` binaries.
- **Clean Windows x64 VM lifecycle**: Fresh install (`msiexec /i`), live microphone dictation, `MajorUpgrade` from `N` to `N+1`, downgrade rejection, and uninstall (`msiexec /x`).
- **Windows x64 GPU backends**: CUDA 12.0+ and Vulkan 1.2+ packaged worker builds on physical NVIDIA/AMD/Intel GPUs.
- **Windows ARM64 (`aarch64-pc-windows-msvc`)**: Native compilation, `wix build -arch arm64`, and execution on Windows 11 ARM64 hardware.
- **Authenticode signing**: `signtool.exe` signing of `voxa-speech.exe`, `voxa.exe`, and the `.msi` with a production certificate.
