# Packaging Voxa for Linux Desktop Environments

Issue [#123](https://github.com/codeworksh/voxa/issues/123) / K05.

This document describes the Linux installable archive layout, desktop entry, AppStream metadata, audio and display-server requirements, installation and uninstallation steps, and the X11 / Wayland verification checklist for Voxa.

## Supported Architectures

| Architecture | Rust Target Triple | Speech Worker CPU Path | Optional Speech GPU Backends |
| --- | --- | --- | --- |
| `x86_64` | `x86_64-unknown-linux-gnu` | Always supported | CUDA (`libcuda.so.1`), ROCm/HIP (`libamdhip64.so.6`), Vulkan (`libvulkan.so.1`) |
| `aarch64` | `aarch64-unknown-linux-gnu` | Always supported | CUDA (`libcuda.so.1`), Vulkan (`libvulkan.so.1`) |

See [Cross-Platform GPU Inference and Backend Selection](gpu-inference.md) for minimum driver versions and CPU fallback behavior. GPU speech acceleration is independent of desktop UI rendering.

## System Requirements

### Audio Capture

Voxa captures microphone input in the main process via `voxa-audio`, selecting the active Linux audio server in priority order:

1. **PipeWire** (recommended, native or via `pipewire-pulse`)
2. **PulseAudio** (`libpulse` / PulseAudio daemon)
3. **ALSA** (`libasound2`)

Device audio (1–8 channels, 8–192 kHz, signed 16/24/32-bit or float32) is normalized in memory to canonical 16 kHz mono signed 16-bit PCM before streaming to `voxa-speech`. The desktop user must have access to the session audio server (PipeWire/PulseAudio user service or membership in the `audio` group for direct ALSA capture).

### Display Server and Compositor Requirements

`voxa-platform-linux` probes only the active session backend (`X11` or `Wayland`) using `dlopen` so missing libraries for the inactive backend never prevent startup. On Wayland sessions, Voxa **never** falls back to XWayland (`DISPLAY`) for global shortcuts or text insertion.

#### X11 Sessions

Detected when `XDG_SESSION_TYPE=x11` (with `DISPLAY` set) or when `XDG_SESSION_TYPE` is unset and `DISPLAY` is set without `WAYLAND_DISPLAY`.

| Capability | Runtime Library / Extension | Fallback When Absent |
| --- | --- | --- |
| Display connection & global shortcuts | `libX11.so.6` | In-app recording controls |
| Automatic `Ctrl+V` text insertion | `libXtst.so.6` (`XTest` extension) | Explicit manual copy |
| Local temporary clipboard lease & restoration | `libXfixes.so.3` (`XFixes` extension) | Explicit manual copy |

#### Wayland Sessions

Detected when `XDG_SESSION_TYPE=wayland` (with `WAYLAND_DISPLAY` set) or when `WAYLAND_DISPLAY` is set with `XDG_SESSION_TYPE` unset.

| Capability | Runtime Library / Portal | Fallback When Absent or Denied |
| --- | --- | --- |
| Wayland display connection | `libwayland-client.so.0` | Headless / unavailable |
| Portal transport | `libgio-2.0.so.0` (GLib/GIO on D-Bus session bus: `DBUS_SESSION_BUS_ADDRESS` or `XDG_RUNTIME_DIR`) | In-app controls + manual copy |
| Global push-to-talk / hands-free shortcuts | `xdg-desktop-portal` (`org.freedesktop.portal.GlobalShortcuts`) | In-app recording controls |
| Automatic `Ctrl+V` text insertion | `xdg-desktop-portal` (`org.freedesktop.portal.RemoteDesktop` with keyboard device bit `1 << 0` and user consent) | Explicit manual copy |
| Temporary clipboard lease | Fail-closed unless compositor-supported | Explicit manual copy |

Install `xdg-desktop-portal` and the matching backend for your compositor (for example `xdg-desktop-portal-gnome`, `xdg-desktop-portal-kde`, `xdg-desktop-portal-hyprland`, or `xdg-desktop-portal-wlr`). Detected desktop families include GNOME, KDE Plasma, Sway, Hyprland, COSMIC, wlroots compositors (River, labwc, Wayfire, Niri), Xfce, Cinnamon, MATE, and LXQt.

## Package Layout and Worker Discovery Contract

The Linux release archive (`voxa-<version>-linux-<arch>.tar.gz`) uses the standard FHS / XDG prefix layout expected by `voxa_speech_client::WorkerLocator` (`InstallLayout::Linux` in [`crates/voxa-speech-client/src/locator.rs`](../crates/voxa-speech-client/src/locator.rs)):

```text
<prefix>/
├── bin/
│   └── voxa
├── libexec/
│   └── voxa/
│       └── voxa-speech
└── share/
    ├── applications/
    │   └── sh.codework.voxa.desktop
    ├── doc/
    │   └── voxa/
    │       ├── LICENSE
    │       └── linux-packaging.md
    ├── icons/
    │   └── hicolor/
    │       └── scalable/
    │           └── apps/
    │               └── sh.codework.voxa.svg
    ├── metainfo/
    │   └── sh.codework.voxa.metainfo.xml
    └── voxa/
        └── install-manifest.txt
```

### Worker Discovery Rules

- `WorkerLocator` anchors discovery strictly to the canonical path of the running `voxa` executable and never searches `PATH` or the current working directory.
- When `voxa` is installed at `<prefix>/bin/voxa`, `InstallLayout::Linux` searches in order:
  1. `<prefix>/libexec/voxa/voxa-speech` (canonical packaged location)
  2. `<prefix>/lib/voxa/voxa-speech`
  3. `<prefix>/bin/voxa-speech`
- Symlinks escaping `<prefix>` are rejected (`WorkerLocatorError::UntrustedPath`).
- Before starting supervision, the locator verifies that `voxa-speech` is a regular executable file, matches the desktop crate version (`voxa-speech <version>`), and completes the versioned framed protocol handshake (`client_hello` -> `worker_hello`).

### Privacy and Runtime Data Separation

- Release archives contain **no** speech model weights, user configuration, history databases, or personal audio.
- Model downloads and SHA-256 verification happen separately at runtime into `$XDG_DATA_HOME/voxa/models` (default `~/.local/share/voxa/models`).
- Optional launch-at-login writes a single application-owned desktop entry to `$XDG_CONFIG_HOME/autostart/voxa.desktop` (default `~/.config/autostart/voxa.desktop`).

## Building a Reproducible Linux Package

> **Current workspace status:** `voxa-speech`, `voxa-speech-client`, `voxa-core`, `voxa-audio`, and `voxa-platform-linux` build and pass tests on Linux today. The root `voxa` desktop binary in `Cargo.toml` still targets macOS while the GPUI desktop migration is in progress; pass the compiled Linux desktop binary via `--app-bin` when packaging a Linux desktop build.

From the repository root:

```sh
# Package prebuilt binaries (reproducible with SOURCE_DATE_EPOCH):
SOURCE_DATE_EPOCH=1700000000 packaging/linux/package.sh \
  --app-bin target/release/voxa \
  --worker-bin target/release/voxa-speech \
  --arch x86_64 \
  --output-dir target/linux-package

# Or build voxa-speech on a Linux host and also emit an AppDir for appimagetool:
packaging/linux/package.sh \
  --app-bin /path/to/linux/voxa \
  --build-worker \
  --worker-features parakeet,whisper \
  --target x86_64-unknown-linux-gnu \
  --appdir \
  --output-dir target/linux-package
```

Outputs in `--output-dir`:

- `voxa-<version>-linux-<arch>.tar.gz` — reproducible archive (sorted entries, normalized uid/gid 0, deterministic mtime and gzip header).
- `voxa-<version>-linux-<arch>.tar.gz.sha256` — SHA-256 checksum for the archive.
- `Voxa-<version>-<arch>.AppDir/` (when `--appdir` is passed) — standard AppDir with `AppRun`, `usr/bin/voxa`, `usr/libexec/voxa/voxa-speech`, `sh.codework.voxa.desktop`, and `sh.codework.voxa.svg`.

## Installing and Uninstalling

### User Prefix Install (Default: `~/.local`)

```sh
sha256sum -c voxa-0.1.0-linux-x86_64.tar.gz.sha256
tar -xzf voxa-0.1.0-linux-x86_64.tar.gz
cd voxa-0.1.0-linux-x86_64
sha256sum -c SHA256SUMS
./install.sh
```

### System Prefix Install (`/usr/local`)

```sh
sudo ./install.sh --prefix /usr/local
```

`install.sh` validates that `--prefix` is an absolute path free of control characters, writes an escaped absolute `Exec=` path into `sh.codework.voxa.desktop` so desktop launchers work even when `~/.local/bin` is not in the session `PATH`, records installed relative paths in `<prefix>/share/voxa/install-manifest.txt`, and refreshes desktop/icon caches when `update-desktop-database` or `gtk-update-icon-cache` is available.

### Uninstall

```sh
./uninstall.sh                 # default ~/.local
sudo ./uninstall.sh --prefix /usr/local
```

`uninstall.sh` removes only files listed in `install-manifest.txt` and prunes empty Voxa directories. User settings, autostart entries, and downloaded speech models are preserved.

## Verification

### Automated Cross-Platform Packaging Verification

Run on Linux or macOS from the repository root:

```sh
python3 tests/linux_packaging.py
python3 tests/dependencies.py
cargo test --locked -p voxa-platform-linux
```

`tests/linux_packaging.py` verifies:

- Checked-in `packaging/linux/voxa.desktop` XDG Desktop Entry keys, categories, and absence of control characters.
- Checked-in `packaging/linux/sh.codework.voxa.metainfo.xml` XML well-formedness, reverse-DNS ID, launchable desktop ID, license, and version parity with `Cargo.toml`.
- Byte-for-byte reproducibility of `packaging/linux/package.py` across repeated runs with identical `SOURCE_DATE_EPOCH`.
- Archive permissions, `SHA256SUMS` integrity, rejection of forbidden model/user files, and optional `AppDir` generation.
- Full `--prefix` install and uninstall round-trip (including a prefix containing spaces), worker discovery at `<prefix>/libexec/voxa/voxa-speech`, worker `--version` and framed protocol handshake, control-character prefix rejection, and clean uninstall without touching user model files.

### Manual X11 and Wayland Desktop Verification Checklist

Run the following checklist on a live Linux X11 desktop (for example Ubuntu/Xfce/GNOME on Xorg) and a supported Wayland desktop (for example GNOME Wayland or KDE Plasma Wayland with `xdg-desktop-portal`):

1. **Install & Launch**
   - Extract the release archive, verify `sha256sum -c SHA256SUMS`, and run `./install.sh` (or `./install.sh --prefix /usr/local`).
   - Confirm `voxa` appears in the desktop application launcher via `sh.codework.voxa.desktop` and launches cleanly.
   - Verify passive session detection selects `X11` on Xorg and `Wayland` (never XWayland) on Wayland.
2. **Worker Discovery**
   - Confirm the running app locates `<prefix>/libexec/voxa/voxa-speech` without `PATH` or CWD lookup, passes the version check, and completes the framed protocol handshake.
   - Verify `voxa-speech` runs as a child process of `voxa` and exits cleanly when `voxa` quits.
3. **Recording & Delivery**
   - Open a disposable plain-text editor, trigger push-to-talk or hands-free recording, speak a short phrase, and stop.
   - **X11 (`XTest` + `XFixes` present):** confirm the final transcript is inserted once via `Ctrl+V` and the previous clipboard is restored; confirm a password/protected field blocks automatic paste and offers manual copy.
   - **Wayland (`GlobalShortcuts` + `RemoteDesktop` granted):** confirm portal consent is requested once, final transcript is delivered once, and when portal permission is denied or unavailable, Voxa falls back cleanly to in-app controls and explicit manual copy.
4. **Cancellation**
   - Start recording, speak, and press `Esc` before finalization completes.
   - Confirm no text is pasted, the clipboard is untouched, and any playback/volume adjustment is restored.
5. **Replay**
   - Trigger replay (or explicit **Copy last dictation**) after a completed dictation and confirm the last completed transcript is delivered or copied once without re-recording.
6. **Uninstall**
   - Run `./uninstall.sh` (with matching `--prefix`) and confirm binaries, desktop entry, metainfo, and icon are removed while `$XDG_DATA_HOME/voxa/models` remains intact.

## Untested Environments and Limitations

- **Live Linux X11 and Wayland desktop execution** (launch, worker discovery on Linux ELF binaries, live microphone capture via PipeWire/PulseAudio/ALSA, `XTest`/`XFixes` paste, `xdg-desktop-portal` GlobalShortcuts/RemoteDesktop consent, cancellation, and replay) has **not** been executed on Linux hardware in this change; verification on this host was performed on macOS using deterministic automated packaging, protocol handshake, and `voxa-platform-linux` adapter tests.
- **Distribution-specific packages (`.deb`, `.rpm`, Flatpak, signed AppImage):** this packaging provides the canonical prefix tarball, `install.sh`/`uninstall.sh`, XDG desktop entry, AppStream metainfo, and optional `AppDir` layout that downstream distro packages and `appimagetool` can wrap.
