param(
    [string]$Version = "v0.1.0",
    [switch]$SkipBuild,
    [string]$FfmpegBinDir = ""
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot
try {
    if ([string]::IsNullOrWhiteSpace($FfmpegBinDir)) {
        if (-not [string]::IsNullOrWhiteSpace($env:FFMPEG_DIR)) {
            $FfmpegBinDir = Join-Path $env:FFMPEG_DIR "bin"
        } else {
            $FfmpegBinDir = "D:\dev\_tools\ffmpeg-n8.1-shared\ffmpeg-n8.1-latest-win64-gpl-shared-8.1\bin"
        }
    }

    if (-not (Test-Path $FfmpegBinDir)) {
        throw "FFmpeg bin directory not found: $FfmpegBinDir"
    }

    $RequiredFfmpegFiles = @(
        "avcodec-62.dll",
        "avdevice-62.dll",
        "avfilter-11.dll",
        "avformat-62.dll",
        "avutil-60.dll",
        "swresample-6.dll",
        "swscale-9.dll",
        "ffmpeg.exe",
        "ffprobe.exe"
    )

    foreach ($file in $RequiredFfmpegFiles) {
        $full = Join-Path $FfmpegBinDir $file
        if (-not (Test-Path $full)) {
            throw "Missing required FFmpeg runtime file: $full"
        }
    }

    if (-not $SkipBuild) {
        Write-Host "Building release binaries (bloop-app, bloop-cli)..."
        cargo build --release -p bloop-app -p bloop-cli
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    }

    $ReleaseDir = Join-Path $RepoRoot "target\release"
    $AppExe = Join-Path $ReleaseDir "bloop-app.exe"
    $CliExe = Join-Path $ReleaseDir "bloop.exe"
    if (-not (Test-Path $AppExe)) { throw "Missing release binary: $AppExe" }
    if (-not (Test-Path $CliExe)) { throw "Missing release binary: $CliExe" }

    $DistRoot = Join-Path $RepoRoot "dist"
    $PackageName = "bloop-$Version-win64"
    $StageDir = Join-Path $DistRoot $PackageName
    $ZipPath = Join-Path $DistRoot "$PackageName.zip"
    $ShaPath = "$ZipPath.sha256"

    if (Test-Path $StageDir) {
        Remove-Item -Recurse -Force $StageDir
    }
    if (Test-Path $ZipPath) {
        Remove-Item -Force $ZipPath
    }
    if (Test-Path $ShaPath) {
        Remove-Item -Force $ShaPath
    }

    New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

    Copy-Item $AppExe -Destination $StageDir
    Copy-Item $CliExe -Destination $StageDir
    Copy-Item (Join-Path $RepoRoot "LICENSE") -Destination $StageDir
    Copy-Item (Join-Path $RepoRoot "README.md") -Destination $StageDir

    foreach ($file in $RequiredFfmpegFiles) {
        Copy-Item (Join-Path $FfmpegBinDir $file) -Destination $StageDir
    }

    Write-Host "Creating archive $ZipPath..."
    Compress-Archive -Path $StageDir -DestinationPath $ZipPath -Force

    $Hash = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    "$Hash  $PackageName.zip" | Set-Content -Path $ShaPath -Encoding ascii

    $SizeMiB = [Math]::Round((Get-Item $ZipPath).Length / 1MB, 2)
    Write-Host "Packaged: $ZipPath ($SizeMiB MiB)"
    Write-Host "SHA-256:  $Hash"
    Write-Host "Checksum: $ShaPath"
} finally {
    Pop-Location
}
