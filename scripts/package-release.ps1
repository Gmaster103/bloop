param(
    [string]$Version = "v0.6.0",
    [switch]$SkipBuild,
    [switch]$SkipInstaller,
    [string]$FfmpegBinDir = ""
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$PrevRustFlags = $env:RUSTFLAGS
$HasPrevRustFlags = Test-Path Env:RUSTFLAGS
$StageParent = $null
$FfmpegStageDir = Join-Path $RepoRoot "crates\bloop-app\resources\ffmpeg"
$StagedFfmpegForNsis = $false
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
        $RemapArgs = [System.Collections.Generic.List[string]]::new()
        $AddRemap = {
            param([string]$SourcePath, [string]$TargetName)
            if ([string]::IsNullOrWhiteSpace($SourcePath)) { return }
            $Clean = $SourcePath.TrimEnd('\', '/')
            $RemapArgs.Add("--remap-path-prefix=$Clean=$TargetName")
            $Fwd = $Clean.Replace('\', '/')
            if ($Fwd -ne $Clean) {
                $RemapArgs.Add("--remap-path-prefix=$Fwd=$TargetName")
            }
        }

        $UserProfile = $env:USERPROFILE
        $CargoHome = if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) { $env:CARGO_HOME } elseif ($UserProfile) { Join-Path $UserProfile ".cargo" } else { "" }
        $RustupHome = if (-not [string]::IsNullOrWhiteSpace($env:RUSTUP_HOME)) { $env:RUSTUP_HOME } elseif ($UserProfile) { Join-Path $UserProfile ".rustup" } else { "" }

        & $AddRemap $UserProfile "build"
        & $AddRemap $CargoHome "cargo"
        & $AddRemap $RustupHome "rustup"
        & $AddRemap $RepoRoot "bloop"
        $RemapArgs.Add("-C")
        $RemapArgs.Add("link-arg=/PDBALTPATH:%_PDB%")

        $AddedFlags = ($RemapArgs | ForEach-Object {
            if ($_ -match '\s') { "`"$_`"" } else { $_ }
        }) -join " "
        $env:RUSTFLAGS = if ([string]::IsNullOrWhiteSpace($PrevRustFlags)) {
            $AddedFlags
        } else {
            "$PrevRustFlags $AddedFlags"
        }

        if (-not $SkipInstaller) {
            Write-Host "Building release bloop-cli with path remapping..."
            cargo build --release -p bloop-cli
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release -p bloop-cli failed with exit code $LASTEXITCODE"
            }

            Write-Host "Staging FFmpeg runtime files for NSIS bundle..."
            if (Test-Path $FfmpegStageDir) {
                Remove-Item -Recurse -Force $FfmpegStageDir
            }
            New-Item -ItemType Directory -Path $FfmpegStageDir -Force | Out-Null
            $StagedFfmpegForNsis = $true
            foreach ($file in $RequiredFfmpegFiles) {
                Copy-Item (Join-Path $FfmpegBinDir $file) -Destination $FfmpegStageDir -Force
            }

            Write-Host "Building NSIS installer with cargo tauri build..."
            $NsisConfigPath = Join-Path $RepoRoot "crates\bloop-app\tauri.nsis.conf.json"
            Push-Location (Join-Path $RepoRoot "crates\bloop-app")
            try {
                cargo tauri build --bundles nsis --config $NsisConfigPath
                if ($LASTEXITCODE -ne 0) {
                    throw "cargo tauri build --bundles nsis failed with exit code $LASTEXITCODE"
                }
            } finally {
                Pop-Location
            }
        } else {
            Write-Host "Building release binaries (bloop-app, bloop-cli) with path remapping..."
            cargo build --release -p bloop-app -p bloop-cli
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release failed with exit code $LASTEXITCODE"
            }
        }
    }

    $ReleaseDir = Join-Path $RepoRoot "target\release"
    $AppExe = Join-Path $ReleaseDir "bloop-app.exe"
    $CliExe = Join-Path $ReleaseDir "bloop.exe"
    if (-not (Test-Path $AppExe)) { throw "Missing release binary: $AppExe" }
    if (-not (Test-Path $CliExe)) { throw "Missing release binary: $CliExe" }

    $ForbiddenPatterns = [System.Collections.Generic.List[object]]::new()
    if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        $CleanProfile = $env:USERPROFILE.TrimEnd('\', '/')
        $FwdProfile = $CleanProfile.Replace('\', '/')
        $ForbiddenPatterns.Add(@{ Label = $CleanProfile; Pattern = [regex]::Escape($CleanProfile) })
        if ($FwdProfile -ne $CleanProfile) {
            $ForbiddenPatterns.Add(@{ Label = $FwdProfile; Pattern = [regex]::Escape($FwdProfile) })
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($env:USERNAME) -and $env:USERNAME.Length -ge 3) {
        $EscUser = [regex]::Escape($env:USERNAME)
        $ForbiddenPatterns.Add(@{ Label = "path-bounded '$env:USERNAME'"; Pattern = "[\\/]$EscUser(?=[\\/]|$)" })
    }
    $ForbiddenPatterns.Add(@{ Label = "Windows Users path"; Pattern = "[A-Za-z]:[\\/]Users[\\/]" })

    foreach ($ExePath in @($AppExe, $CliExe)) {
        $Bytes = [System.IO.File]::ReadAllBytes($ExePath)
        $AsciiText = [System.Text.Encoding]::ASCII.GetString($Bytes)
        $Utf16Text = [System.Text.Encoding]::Unicode.GetString($Bytes)
        foreach ($Check in $ForbiddenPatterns) {
            $AsciiHits = [regex]::Matches($AsciiText, $Check.Pattern, [System.Text.RegularExpressions.RegexOptions]::IgnoreCase).Count
            $Utf16Hits = [regex]::Matches($Utf16Text, $Check.Pattern, [System.Text.RegularExpressions.RegexOptions]::IgnoreCase).Count
            if ($AsciiHits -gt 0 -or $Utf16Hits -gt 0) {
                throw "Privacy check failed for ${ExePath}: matched $($Check.Label) (ASCII=$AsciiHits, UTF-16LE=$Utf16Hits). Rebuild without -SkipBuild so path remapping applies."
            }
        }
    }
    Write-Host "Privacy check passed: 0 leaked username or user-profile path matches in release binaries."

    $DistRoot = Join-Path $RepoRoot "dist"
    $PackageName = "bloop-$Version-win64"
    $StageParent = Join-Path $DistRoot ".stage-$PID"
    $StageDir = Join-Path $StageParent $PackageName
    $ZipPath = Join-Path $DistRoot "$PackageName.zip"
    $ShaPath = "$ZipPath.sha256"

    if (Test-Path $StageParent) {
        Remove-Item -Recurse -Force $StageParent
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

    if (-not $SkipInstaller) {
        $NsisOutDir = Join-Path $ReleaseDir "bundle\nsis"
        $InstallerSrc = Get-ChildItem -Path $NsisOutDir -Filter "*-setup.exe" -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending |
            Select-Object -First 1
        if (-not $InstallerSrc) {
            throw "Expected NSIS setup executable not found under $NsisOutDir"
        }
        $SetupName = "bloop-$Version-win64-setup.exe"
        $SetupPath = Join-Path $DistRoot $SetupName
        $SetupShaPath = "$SetupPath.sha256"
        if (Test-Path $SetupPath) { Remove-Item -Force $SetupPath }
        if (Test-Path $SetupShaPath) { Remove-Item -Force $SetupShaPath }
        Copy-Item $InstallerSrc.FullName -Destination $SetupPath -Force

        $SetupHash = (Get-FileHash -Path $SetupPath -Algorithm SHA256).Hash.ToLowerInvariant()
        "$SetupHash  $SetupName" | Set-Content -Path $SetupShaPath -Encoding ascii

        $SetupSizeMiB = [Math]::Round((Get-Item $SetupPath).Length / 1MB, 2)
        Write-Host "Installer: $SetupPath ($SetupSizeMiB MiB)"
        Write-Host "SHA-256:   $SetupHash"
        Write-Host "Checksum:  $SetupShaPath"
    }
} finally {
    if ($StageParent -and (Test-Path $StageParent)) {
        Remove-Item -Recurse -Force $StageParent -ErrorAction SilentlyContinue
    }
    if ($StagedFfmpegForNsis -and (Test-Path $FfmpegStageDir)) {
        Remove-Item -Recurse -Force $FfmpegStageDir -ErrorAction SilentlyContinue
    }
    $ResourcesParent = Split-Path -Parent $FfmpegStageDir
    if ($StagedFfmpegForNsis -and (Test-Path $ResourcesParent)) {
        $Remaining = Get-ChildItem -Path $ResourcesParent -Force -ErrorAction SilentlyContinue
        if (-not $Remaining) {
            Remove-Item -Force $ResourcesParent -ErrorAction SilentlyContinue
        }
    }
    if ($HasPrevRustFlags) {
        $env:RUSTFLAGS = $PrevRustFlags
    } else {
        Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
    }
    Pop-Location
}
