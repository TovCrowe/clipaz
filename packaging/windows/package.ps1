[CmdletBinding()]
param(
    [string]$Version = '',
    [string]$BinaryPath = '',
    [string]$FfmpegStageDir = '',
    [string]$FfmpegJsonPath = (Join-Path $PSScriptRoot 'ffmpeg.json'),
    [string]$OutputDir = '',
    [string]$IsccPath = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
if ([string]::IsNullOrWhiteSpace($BinaryPath)) {
    $BinaryPath = Join-Path $repoRoot 'target\release\clipaz.exe'
}
if ([string]::IsNullOrWhiteSpace($FfmpegStageDir)) {
    $FfmpegStageDir = Join-Path $repoRoot 'target\packaging\ffmpeg'
}
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path $repoRoot 'dist'
}

function Invoke-Native {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [Parameter(Mandatory)][string[]]$Arguments,
        [string]$WorkingDirectory = $repoRoot
    )

    Push-Location -LiteralPath $WorkingDirectory
    $prevPreference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $FilePath @Arguments 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevPreference
        Pop-Location
    }

    $lines = @($output | ForEach-Object { $_.ToString() })
    if ($exitCode -ne 0) {
        $joined = $lines -join "`n"
        throw "Command '$FilePath $($Arguments -join ' ')' exited with code ${exitCode}:`n$joined"
    }
    return $lines
}

function Get-CargoPackageVersion {
    param([Parameter(Mandatory)][string]$CargoTomlPath)

    $inPackage = $false
    foreach ($line in (Get-Content -LiteralPath $CargoTomlPath -Encoding UTF8)) {
        $trimmed = $line.Trim()
        if ($trimmed -match '^\[(.+)\]$') {
            $inPackage = ($Matches[1].Trim() -eq 'package')
            continue
        }
        if ($inPackage -and $trimmed -match '^version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    throw "Could not find [package] version in $CargoTomlPath"
}

function Resolve-IsccExecutable {
    param([string]$ExplicitPath)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            throw "Specified ISCC.exe not found: $ExplicitPath"
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).Path
    }

    $fromPath = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
    if ($null -ne $fromPath) {
        return $fromPath.Source
    }

    $candidates = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe')
    )
    foreach ($candidate in $candidates) {
        if (-not [string]::IsNullOrWhiteSpace($candidate) -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            return $candidate
        }
    }

    throw 'Inno Setup 6 compiler (ISCC.exe) not found in PATH or standard Program Files locations'
}

$cargoTomlPath = Join-Path $repoRoot 'Cargo.toml'
$cargoVersion = Get-CargoPackageVersion -CargoTomlPath $cargoTomlPath
if (-not [string]::IsNullOrWhiteSpace($Version) -and $Version -ne $cargoVersion) {
    throw "Requested version '$Version' does not match Cargo.toml version '$cargoVersion'"
}
$resolvedVersion = $cargoVersion
Write-Host "==> Packaging clipaz $resolvedVersion for Windows x64"

if (-not (Test-Path -LiteralPath $FfmpegJsonPath -PathType Leaf)) {
    throw "FFmpeg manifest not found: $FfmpegJsonPath"
}
$ffmpegMeta = Get-Content -LiteralPath $FfmpegJsonPath -Raw -Encoding UTF8 | ConvertFrom-Json
foreach ($requiredField in @('version', 'ffmpeg_commit', 'btbn_commit', 'source_archive_filename', 'source_archive_url', 'source_archive_sha256', 'license')) {
    $prop = $ffmpegMeta.PSObject.Properties[$requiredField]
    if ($null -eq $prop -or [string]::IsNullOrWhiteSpace([string]$prop.Value)) {
        throw "Missing required field '$requiredField' in $FfmpegJsonPath"
    }
}
$libsProp = $ffmpegMeta.PSObject.Properties['libraries']
if ($null -eq $libsProp -or $null -eq $libsProp.Value -or @($libsProp.Value).Count -eq 0) {
    throw "FFmpeg manifest $FfmpegJsonPath must contain a non-empty 'libraries' list"
}

$licensePath = Join-Path $repoRoot 'LICENSE'
$ffmpegExePath = Join-Path $FfmpegStageDir 'ffmpeg.exe'
$ffmpegLicensePath = Join-Path $FfmpegStageDir 'LICENSE-FFMPEG.txt'
$stagedSourceArchive = Join-Path $FfmpegStageDir $ffmpegMeta.source_archive_filename

foreach ($requiredFile in @($BinaryPath, $licensePath, $ffmpegExePath, $ffmpegLicensePath, $stagedSourceArchive)) {
    if (-not (Test-Path -LiteralPath $requiredFile -PathType Leaf)) {
        throw "Required packaging input file not found: $requiredFile"
    }
}

$sourceArchiveActualSha = (Get-FileHash -LiteralPath $stagedSourceArchive -Algorithm SHA256).Hash.ToLowerInvariant()
if ($sourceArchiveActualSha -ne $ffmpegMeta.source_archive_sha256.ToLowerInvariant()) {
    throw "Staged FFmpeg source archive SHA-256 mismatch: expected $($ffmpegMeta.source_archive_sha256), got $sourceArchiveActualSha"
}

$isccExe = Resolve-IsccExecutable -ExplicitPath $IsccPath

New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
$OutputDir = (Resolve-Path -LiteralPath $OutputDir).Path

$workRoot = Join-Path ([System.IO.Path]::GetTempPath()) "clipaz-package-$([guid]::NewGuid().ToString('N'))"
$zipRoot = Join-Path $workRoot 'zip-root'
$bundleName = "clipaz-$resolvedVersion-windows-x64"
$bundleDir = Join-Path $zipRoot $bundleName
New-Item -ItemType Directory -Path $bundleDir -Force | Out-Null

try {
    $noticesPath = Join-Path $bundleDir 'THIRD-PARTY-NOTICES.txt'
    $aboutConfig = Join-Path $repoRoot 'packaging\about.toml'
    $aboutTemplate = Join-Path $repoRoot 'packaging\about.hbs'

    Write-Host '==> Generating Rust crate and embedded font notices with cargo-about'
    Invoke-Native -FilePath 'cargo' -Arguments @(
        'about', 'generate',
        '--fail', '--locked',
        '-c', $aboutConfig,
        '-o', $noticesPath,
        $aboutTemplate
    ) | Out-Null

    Write-Host '==> Appending FFmpeg GPLv3 redistribution and library manifest section'
    $sb = [System.Text.StringBuilder]::new()
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine('================================================================================')
    [void]$sb.AppendLine('BUNDLED FFMPEG (GPLv3)')
    [void]$sb.AppendLine('================================================================================')
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine("clipaz bundles a statically linked Windows x64 FFmpeg binary built from BtbN/FFmpeg-Builds.")
    [void]$sb.AppendLine("The full GNU General Public License v3.0 text is distributed alongside this file as LICENSE-FFMPEG.txt.")
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine("Version: $($ffmpegMeta.version)")
    [void]$sb.AppendLine("License: $($ffmpegMeta.license)")
    [void]$sb.AppendLine("FFmpeg commit: $($ffmpegMeta.ffmpeg_commit)")
    [void]$sb.AppendLine("BtbN/FFmpeg-Builds commit: $($ffmpegMeta.btbn_commit)")
    [void]$sb.AppendLine("Corresponding source archive: $($ffmpegMeta.source_archive_filename)")
    [void]$sb.AppendLine("Source archive URL: $($ffmpegMeta.source_archive_url)")
    [void]$sb.AppendLine("Source archive SHA-256: $($ffmpegMeta.source_archive_sha256)")
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine('Statically linked win64-gpl libraries included in the corresponding source archive:')
    foreach ($lib in $ffmpegMeta.libraries) {
        [void]$sb.AppendLine("  - $($lib.name): $($lib.repo) @ $($lib.commit)")
    }

    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    $existingNotices = ([System.IO.File]::ReadAllText($noticesPath, $utf8NoBom) -replace "`r`n", "`n").TrimEnd()
    $ffmpegSection = ($sb.ToString() -replace "`r`n", "`n")
    [System.IO.File]::WriteAllText($noticesPath, ($existingNotices + "`n" + $ffmpegSection), $utf8NoBom)

    Copy-Item -LiteralPath $BinaryPath -Destination (Join-Path $bundleDir 'clipaz.exe') -Force
    Copy-Item -LiteralPath $ffmpegExePath -Destination (Join-Path $bundleDir 'ffmpeg.exe') -Force
    Copy-Item -LiteralPath $licensePath -Destination (Join-Path $bundleDir 'LICENSE') -Force
    Copy-Item -LiteralPath $ffmpegLicensePath -Destination (Join-Path $bundleDir 'LICENSE-FFMPEG.txt') -Force

    $portableZipName = "clipaz-$resolvedVersion-windows-x64-portable.zip"
    $portableZipPath = Join-Path $OutputDir $portableZipName
    if (Test-Path -LiteralPath $portableZipPath) {
        Remove-Item -LiteralPath $portableZipPath -Force
    }

    Write-Host "==> Creating portable archive $portableZipPath"
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $zipRoot,
        $portableZipPath,
        [System.IO.Compression.CompressionLevel]::Optimal,
        $false
    )

    $setupExeName = "clipaz-$resolvedVersion-windows-x64-setup.exe"
    $setupExePath = Join-Path $OutputDir $setupExeName
    if (Test-Path -LiteralPath $setupExePath) {
        Remove-Item -LiteralPath $setupExePath -Force
    }

    $issPath = Join-Path $repoRoot 'packaging\windows\clipaz.iss'
    Write-Host "==> Building Inno Setup installer $setupExePath"
    Invoke-Native -FilePath $isccExe -Arguments @(
        "/DAppVersion=$resolvedVersion",
        "/DStageDir=$bundleDir",
        "/DOutputDir=$OutputDir",
        $issPath
    ) | Out-Null

    if (-not (Test-Path -LiteralPath $setupExePath -PathType Leaf)) {
        throw "Expected Inno Setup output missing: $setupExePath"
    }

    $distSourceArchivePath = Join-Path $OutputDir $ffmpegMeta.source_archive_filename
    if ((Resolve-Path -LiteralPath $stagedSourceArchive).Path -ne $distSourceArchivePath) {
        Write-Host "==> Copying verified FFmpeg source archive to $distSourceArchivePath"
        Copy-Item -LiteralPath $stagedSourceArchive -Destination $distSourceArchivePath -Force
    }

    $checksumTargets = @(
        $setupExeName,
        $portableZipName,
        $ffmpegMeta.source_archive_filename
    )

    $checksumLines = foreach ($fileName in $checksumTargets) {
        $filePath = Join-Path $OutputDir $fileName
        $hash = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $fileName"
    }

    $shaSumsPath = Join-Path $OutputDir 'SHA256SUMS.txt'
    [System.IO.File]::WriteAllText($shaSumsPath, (($checksumLines -join "`n") + "`n"), $utf8NoBom)
    Write-Host "==> Wrote $shaSumsPath"
    $checksumLines | ForEach-Object { Write-Host "    $_" }
} finally {
    Remove-Item -LiteralPath $workRoot -Recurse -Force -ErrorAction SilentlyContinue
}
