# Install FVA from GitHub Releases.
#
# Usage:
#   irm https://raw.githubusercontent.com/Xeon-Dot/fva/main/scripts/install.ps1 | iex
#   .\scripts\install.ps1 [-Version v0.2.0] [-InstallDir $env:LOCALAPPDATA\Programs\fva\bin]
#
# Environment:
#   FVA_VERSION    Pin release tag (e.g. v0.2.0)
#   FVA_INSTALL_DIR Destination directory
#   FVA_REPO       GitHub repo slug (default: Xeon-Dot/fva)

[CmdletBinding()]
param(
    [string]$Version = $env:FVA_VERSION,
    [string]$InstallDir = $(if ($env:FVA_INSTALL_DIR) { $env:FVA_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\fva\bin" }),
    [string]$Repo = $(if ($env:FVA_REPO) { $env:FVA_REPO } else { "Xeon-Dot/fva" }),
    [switch]$NoPathUpdate
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$BinaryName = "fva.exe"

function Write-Step([string]$Message) {
    Write-Host "==> $Message"
}

function Get-Architecture {
    $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
    switch ($arch) {
        "X64" { return "amd64" }
        "Arm64" { return "arm64" }
        default { throw "unsupported CPU architecture: $arch" }
    }
}

function Get-AssetUrl([string]$FileName) {
    if ($Version) {
        return "https://github.com/$Repo/releases/download/$Version/$FileName"
    }
    return "https://github.com/$Repo/releases/latest/download/$FileName"
}

function Test-FileSha256([string]$Path, [string]$Expected) {
    $actual = (Get-FileHash -Path $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $Expected.ToLowerInvariant()) {
        throw "checksum mismatch for $(Split-Path -Leaf $Path)"
    }
}

function Add-ToUserPath([string]$Directory) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ([string]::IsNullOrWhiteSpace($userPath)) {
        $userPath = ""
    }

    $parts = $userPath -split ";" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    if ($parts -contains $Directory) {
        return
    }

    $newPath = if ($parts.Count -gt 0) { ($parts + $Directory) -join ";" } else { $Directory }
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    $env:Path = "$env:Path;$Directory"
    Write-Step "added $Directory to user PATH (restart terminal if command is not found)"
}

$tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("fva-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tempDir -Force | Out-Null

try {
    $arch = Get-Architecture
    $artifact = "fva-windows-$arch.zip"

    Write-Step "downloading $artifact"
    $archivePath = Join-Path $tempDir $artifact
    Invoke-WebRequest -Uri (Get-AssetUrl $artifact) -OutFile $archivePath -UseBasicParsing

    Write-Step "downloading checksums"
    $sumsPath = Join-Path $tempDir "SHA256SUMS.txt"
    try {
        Invoke-WebRequest -Uri (Get-AssetUrl "SHA256SUMS.txt") -OutFile $sumsPath -UseBasicParsing
        $expected = $null
        foreach ($line in Get-Content -Path $sumsPath) {
            $parts = $line.Trim() -split '\s+', 2
            if ($parts.Count -eq 2 -and $parts[1].Trim().TrimStart('*') -eq $artifact) {
                $expected = $parts[0].Trim()
                break
            }
        }
        if (-not $expected) {
            throw "checksum entry not found for $artifact"
        }
        Test-FileSha256 -Path $archivePath -Expected $expected
        Write-Step "checksum verified"
    }
    catch {
        Write-Step "checksum verification skipped: $($_.Exception.Message)"
    }

    Write-Step "extracting archive"
    $extractDir = Join-Path $tempDir "extract"
    if (Test-Path $extractDir) {
        Remove-Item -Path $extractDir -Recurse -Force
    }
    # Expand-Archive calls a ZipFile overload that is missing on some PowerShell
    # builds (PS 7.7 "no overload for ExtractToDirectory"). Use the 2-arg API,
    # with bsdtar as a fallback.
    try {
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [System.IO.Compression.ZipFile]::ExtractToDirectory($archivePath, $extractDir)
    }
    catch {
        New-Item -ItemType Directory -Path $extractDir -Force | Out-Null
        tar -xf $archivePath -C $extractDir
    }

    $sourceBinary = Join-Path $extractDir $BinaryName
    if (-not (Test-Path $sourceBinary)) {
        throw "binary not found in archive: $BinaryName"
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $destBinary = Join-Path $InstallDir $BinaryName
    Copy-Item -Path $sourceBinary -Destination $destBinary -Force

    Write-Step "installed $destBinary"

    if (-not $NoPathUpdate) {
        Add-ToUserPath -Directory $InstallDir
    }
    else {
        Write-Step "skipped PATH update"
    }

    Write-Step "done"
    & $destBinary --version
}
finally {
    Remove-Item -Path $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}