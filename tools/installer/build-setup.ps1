param(
    [string]$Version = "",
    [string]$RuntimeDir = "",
    [switch]$SkipBuild,
    [switch]$NoBundledAi
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$StageDir = Join-Path $RepoRoot "target\setup-stage"

if (-not $Version) {
    $cargoToml = Get-Content (Join-Path $RepoRoot "Cargo.toml") -Raw
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        throw "Unable to read version from Cargo.toml"
    }
}

foreach ($toolDir in @(
    "D:\develop\msvc\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64",
    "D:\develop\rust\cargo\bin"
)) {
    if ((Test-Path $toolDir) -and ($env:PATH -notlike "*$toolDir*")) {
        $env:PATH = "$toolDir;$env:PATH"
    }
}

if (-not $SkipBuild) {
    Push-Location $RepoRoot
    try {
        & cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed (exit $LASTEXITCODE)"
        }
    } finally {
        Pop-Location
    }
}

$ReleaseExe = Join-Path $RepoRoot "target\release\lx-pure-rust.exe"
if (-not (Test-Path $ReleaseExe)) {
    throw "Release binary not found: $ReleaseExe"
}

if (Test-Path $StageDir) {
    Remove-Item -Recurse -Force $StageDir
}
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

Copy-Item $ReleaseExe (Join-Path $StageDir "lx-pure-rust.exe")

foreach ($dll in @("lxaudio.dll", "lxmedia.dll", "lxsandbox.dll")) {
    $dllSrc = Join-Path $RepoRoot "runtime\windows-x64\$dll"
    if (-not (Test-Path $dllSrc)) {
        throw "Missing runtime DLL: $dllSrc"
    }
    Copy-Item $dllSrc (Join-Path $StageDir $dll)
}

Copy-Item -Path (Join-Path $RepoRoot "assets") -Destination $StageDir -Recurse -Force

if ($NoBundledAi) {
    Write-Host "Skipping bundled offline AI runtime (-NoBundledAi)"
} else {
    $AiSource = $RuntimeDir
    if (-not $AiSource) {
        $AiSource = Join-Path $RepoRoot "target\experience6"
    }
    $ModelsSrc = Join-Path $AiSource "models"
    $PythonSrc = Join-Path $AiSource "python"
    if ((Test-Path $ModelsSrc) -and (Test-Path $PythonSrc)) {
        Copy-Item -Path $ModelsSrc -Destination (Join-Path $StageDir "models") -Recurse -Force
        Copy-Item -Path $PythonSrc -Destination (Join-Path $StageDir "python") -Recurse -Force
        Write-Host "Bundled offline ONNX/CREPE runtime from $AiSource"
    } else {
        Write-Warning "Offline AI runtime not bundled: models and python not found in $AiSource"
    }
}

$Iscc = $null
foreach ($candidate in @(
    "D:\develop\inno\ISCC.exe",
    (Join-Path ${env:ProgramFiles(x86)} "Inno Setup 6\ISCC.exe"),
    (Join-Path $env:ProgramFiles "Inno Setup 6\ISCC.exe")
)) {
    if ($candidate -and (Test-Path $candidate)) {
        $Iscc = $candidate
        break
    }
}
if (-not $Iscc) {
    $cmd = Get-Command iscc -ErrorAction SilentlyContinue
    if ($cmd) {
        $Iscc = $cmd.Source
    }
}
if (-not $Iscc) {
    throw "ISCC.exe (Inno Setup 6) not found"
}

$IssFile = Join-Path $PSScriptRoot "lx-pure-rust-setup.iss"
& $Iscc "/DAppVersion=$Version" "/DDistDir=$StageDir" $IssFile
if ($LASTEXITCODE -ne 0) {
    throw "ISCC failed (exit $LASTEXITCODE)"
}

$InstallerPath = Join-Path $RepoRoot "dist\LXPureRust-$Version-Setup.exe"
if (-not (Test-Path $InstallerPath)) {
    throw "Installer not found: $InstallerPath"
}
$Installer = Get-Item $InstallerPath
$SizeMb = [math]::Round($Installer.Length / 1MB, 2)
$Sha256 = (Get-FileHash $InstallerPath -Algorithm SHA256).Hash.ToLowerInvariant()
$ChecksumsPath = Join-Path $RepoRoot "dist\SHA256SUMS.txt"
$ChecksumsLine = "$Sha256  LXPureRust-$Version-Setup.exe`n"
[System.IO.File]::WriteAllText($ChecksumsPath, $ChecksumsLine, (New-Object System.Text.UTF8Encoding($false)))
Write-Host "Checksums: $ChecksumsPath"

Write-Host "Installer: $InstallerPath"
Write-Host ("Size: {0} MB" -f $SizeMb)
Write-Host "SHA256: $Sha256"
