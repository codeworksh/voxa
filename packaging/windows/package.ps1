<#
.SYNOPSIS
    Stage Voxa for Windows and build the WiX v4 MSI installer.

.DESCRIPTION
    Stages voxa.exe, co-located voxa-speech.exe (per InstallLayout::Windows),
    license notices, optional app-local runtime DLLs, and a SHA-256 manifest,
    then builds a self-contained WiX v4 MSI installer.

    Optionally builds voxa-speech.exe via Cargo for the requested target and
    speech backend, and optionally Authenticode-signs the worker, app, and MSI
    using signtool.exe when -SignThumbprint is supplied.

.EXAMPLE
    .\packaging\windows\package.ps1 -AppExe target\release\voxa.exe -BuildWorker

.EXAMPLE
    .\packaging\windows\package.ps1 -Arch x64 -SpeechBackend vulkan `
      -AppExe target\x86_64-pc-windows-msvc\release\voxa.exe `
      -WorkerExe target\x86_64-pc-windows-msvc\release\voxa-speech.exe
#>
[CmdletBinding()]
param(
    [ValidateSet("x64", "arm64")]
    [string]$Arch = "x64",

    [ValidateSet("release", "debug")]
    [string]$Profile = "release",

    [ValidateSet("cpu", "vulkan", "cuda", "cuda+vulkan")]
    [string]$SpeechBackend = "cpu",

    [Parameter(Mandatory = $true)]
    [string]$AppExe,

    [string]$WorkerExe = "",

    [switch]$BuildWorker,

    [string[]]$RuntimeDlls = @(),

    [string]$StageDir = "",

    [string]$OutputMsi = "",

    [switch]$SkipMsi,

    [string]$SignThumbprint = "",

    [string]$TimestampUrl = "http://timestamp.digicert.com"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$PackagePy = Join-Path $PSScriptRoot "package.py"
$WxsPath = Join-Path $PSScriptRoot "voxa.wxs"

$RustTarget = switch ($Arch) {
    "x64"   { "x86_64-pc-windows-msvc" }
    "arm64" { "aarch64-pc-windows-msvc" }
}

if ($Arch -eq "arm64" -and ($SpeechBackend -eq "cuda" -or $SpeechBackend -eq "cuda+vulkan")) {
    throw "CUDA speech backend is not supported on arm64 (use cpu or vulkan)."
}

function Resolve-Python {
    if (Get-Command py -ErrorAction SilentlyContinue) {
        return @("py", "-3")
    }
    if (Get-Command python3 -ErrorAction SilentlyContinue) {
        return @("python3")
    }
    if (Get-Command python -ErrorAction SilentlyContinue) {
        return @("python")
    }
    throw "Python 3.9+ is required to run packaging/windows/package.py."
}

function Invoke-Python([string[]]$Arguments) {
    $py = Resolve-Python
    $exe = $py[0]
    $prefix = @()
    if ($py.Length -gt 1) {
        $prefix = $py[1..($py.Length - 1)]
    }
    & $exe @prefix $PackagePy @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "package.py failed with exit code $LASTEXITCODE"
    }
}

function Invoke-SignFile([string]$Path) {
    if ([string]::IsNullOrWhiteSpace($SignThumbprint)) {
        return
    }
    if (-not (Get-Command signtool.exe -ErrorAction SilentlyContinue)) {
        throw "signtool.exe not found on PATH; required when -SignThumbprint is set."
    }
    & signtool.exe sign /fd SHA256 /sha1 $SignThumbprint /tr $TimestampUrl /td SHA256 $Path
    if ($LASTEXITCODE -ne 0) {
        throw "signtool.exe failed for $Path (exit code $LASTEXITCODE)"
    }
}

$py = Resolve-Python
$pyExe = $py[0]
$pyPrefix = if ($py.Length -gt 1) { $py[1..($py.Length - 1)] } else { @() }
$Version = (& $pyExe @pyPrefix $PackagePy version).Trim()
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($Version)) {
    throw "Failed to read synced workspace version."
}
$MsiVersion = (& $pyExe @pyPrefix $PackagePy version --msi).Trim()
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($MsiVersion)) {
    throw "Failed to compute MSI ProductVersion."
}

if ($BuildWorker) {
    $workerFeatures = switch ($SpeechBackend) {
        "cpu"         { "parakeet,whisper" }
        "vulkan"      { "parakeet,whisper,voxa-speech-engine/parakeet-vulkan,voxa-speech-engine/whisper-vulkan" }
        "cuda"        { "parakeet,whisper,voxa-speech-engine/parakeet-cuda,voxa-speech-engine/whisper-cuda" }
        "cuda+vulkan" { "parakeet,whisper,voxa-speech-engine/parakeet-cuda,voxa-speech-engine/whisper-cuda,voxa-speech-engine/parakeet-vulkan,voxa-speech-engine/whisper-vulkan" }
    }
    $cargoArgs = @("build", "--locked", "-p", "voxa-speech", "--target", $RustTarget, "--features", $workerFeatures)
    if ($Profile -eq "release") {
        $cargoArgs += "--release"
    }
    Write-Host "Building voxa-speech.exe ($RustTarget, $Profile, $SpeechBackend)..."
    Push-Location $RepoRoot
    try {
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build -p voxa-speech failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
    if ([string]::IsNullOrWhiteSpace($WorkerExe)) {
        $WorkerExe = Join-Path $RepoRoot "target\$RustTarget\$Profile\voxa-speech.exe"
    }
}

if ([string]::IsNullOrWhiteSpace($WorkerExe)) {
    throw "Specify -WorkerExe or pass -BuildWorker to compile voxa-speech.exe."
}

if ([string]::IsNullOrWhiteSpace($StageDir)) {
    $StageDir = Join-Path $RepoRoot "target\windows-package\$Arch\stage"
}
if ([string]::IsNullOrWhiteSpace($OutputMsi)) {
    $OutputMsi = Join-Path $RepoRoot "target\windows-package\$Arch\Voxa-$Version-$Arch.msi"
}

$DllWxsPath = Join-Path (Split-Path -Parent $StageDir) "runtime-dlls.wxs"
if (Test-Path $DllWxsPath) {
    Remove-Item -Force $DllWxsPath
}

$stageArgs = @(
    "stage",
    "--app-exe", $AppExe,
    "--worker-exe", $WorkerExe,
    "--stage-dir", $StageDir,
    "--arch", $Arch,
    "--speech-backend", $SpeechBackend
)
foreach ($dll in $RuntimeDlls) {
    $stageArgs += @("--runtime-dll", $dll)
}
if ($RuntimeDlls.Count -gt 0) {
    $stageArgs += @("--dll-wxs-out", $DllWxsPath)
}

Write-Host "Staging Windows package..."
Invoke-Python $stageArgs

if (-not [string]::IsNullOrWhiteSpace($SignThumbprint)) {
    # Sign nested worker before the app executable, then re-stage manifest checksums.
    Invoke-SignFile (Join-Path $StageDir "voxa-speech.exe")
    Invoke-SignFile (Join-Path $StageDir "voxa.exe")
    $resignedArgs = @(
        "stage",
        "--app-exe", (Join-Path $StageDir "voxa.exe"),
        "--worker-exe", (Join-Path $StageDir "voxa-speech.exe"),
        "--stage-dir", "$StageDir.signed",
        "--arch", $Arch,
        "--speech-backend", $SpeechBackend
    )
    foreach ($dll in $RuntimeDlls) {
        $resignedArgs += @("--runtime-dll", $dll)
    }
    if ($RuntimeDlls.Count -gt 0) {
        $resignedArgs += @("--dll-wxs-out", $DllWxsPath)
    }
    Invoke-Python $resignedArgs
    Remove-Item -Recurse -Force $StageDir
    Move-Item "$StageDir.signed" $StageDir
}

Write-Host "Verifying staged package..."
Invoke-Python @("verify", $StageDir)

if ($SkipMsi) {
    Write-Host "Skipping MSI build (-SkipMsi)."
    exit 0
}

if (-not (Get-Command wix -ErrorAction SilentlyContinue)) {
    throw "WiX v4 CLI ('wix') not found on PATH. Install via: dotnet tool install --global wix"
}

$msiDir = Split-Path -Parent $OutputMsi
if (-not (Test-Path $msiDir)) {
    New-Item -ItemType Directory -Force -Path $msiDir | Out-Null
}

$wixInputs = @($WxsPath)
$wixArgs = @(
    "build",
    "-arch", $Arch,
    "-d", "ProductVersion=$MsiVersion",
    "-d", "StageDir=$StageDir",
    "-o", $OutputMsi
)
if ($RuntimeDlls.Count -gt 0 -and (Test-Path $DllWxsPath)) {
    $wixInputs += $DllWxsPath
    $wixArgs += @("-d", "IncludeRuntimeDlls=1")
}

Write-Host "Building MSI installer ($OutputMsi)..."
& wix @wixArgs @wixInputs
if ($LASTEXITCODE -ne 0) {
    throw "wix build failed with exit code $LASTEXITCODE"
}

Invoke-SignFile $OutputMsi

$hash = (Get-FileHash -Algorithm SHA256 -Path $OutputMsi).Hash.ToLowerInvariant()
$msiName = Split-Path -Leaf $OutputMsi
Set-Content -Path "$OutputMsi.sha256" -Value "$hash  $msiName" -Encoding Ascii
Write-Host "MSI ready: $OutputMsi (sha256: $hash)"
