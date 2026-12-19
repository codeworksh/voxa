Voxa for Windows
================

Voxa is an offline-first desktop dictation application.

Installed files
---------------
- voxa.exe                     Desktop application
- voxa-speech.exe              Isolated local speech worker (co-located with voxa.exe)
- voxa-package-manifest.json   Package metadata and SHA-256 file inventory
- licenses\                    Third-party and project license notices

Architecture and runtime requirements
-------------------------------------
- Primary target: Windows 10/11 64-bit (x64 / x86_64-pc-windows-msvc).
- Experimental target: Windows 11 ARM64 (arm64 / aarch64-pc-windows-msvc, CPU inference).
- Runtime: Microsoft Visual C++ 2015-2022 Redistributable (matching architecture)
  unless app-local runtime DLLs are bundled in this folder.
- Speech acceleration (optional, probed passively at runtime):
  - NVIDIA CUDA 12.0+ driver (x64 builds with CUDA enabled)
  - Vulkan 1.2+ GPU driver (builds with Vulkan enabled)
  - CPU inference is always available offline with no GPU driver required.

Privacy and user data
---------------------
This installer does not bundle speech model weights, audio recordings, or
personal data. Speech models are downloaded or imported separately by the user
and verified locally by SHA-256 before use.

User data directories:
- Settings:  %APPDATA%\Voxa\settings
- Models:    %LOCALAPPDATA%\Voxa\models
- History:   %LOCALAPPDATA%\Voxa\history (disabled by default)
- Temporary: %LOCALAPPDATA%\Voxa\Temp

Uninstall
---------
Uninstalling Voxa via Windows Settings (Installed Apps) or msiexec removes the
application binaries, licenses, and Start Menu shortcut. Your settings, locally
installed speech models, and any saved history in %APPDATA%\Voxa and
%LOCALAPPDATA%\Voxa are preserved so upgrades and reinstalls do not lose them.
To remove all user data after uninstalling, delete those folders manually.
