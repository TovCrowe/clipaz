[CmdletBinding()]
param(
    [string]$FfmpegJsonPath = (Join-Path $PSScriptRoot 'ffmpeg.json'),
    [string]$CacheDir = (Join-Path (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path 'target\packaging\cache'),
    [string]$OutputDir = (Join-Path (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path 'target\packaging\ffmpeg')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Invoke-Native {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [Parameter(Mandatory)][string[]]$Arguments
    )

    $prevPreference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $FilePath @Arguments 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevPreference
    }

    $lines = @($output | ForEach-Object { $_.ToString() })
    if ($exitCode -ne 0) {
        $joined = $lines -join "`n"
        throw "Command '$FilePath $($Arguments -join ' ')' exited with code ${exitCode}:`n$joined"
    }
    return $lines
}

function Get-FileSha256Lower {
    param([Parameter(Mandatory)][string]$Path)
    return (Get-FileHash -Path $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-Sha256Hex {
    param(
        [Parameter(Mandatory)][string]$Value,
        [Parameter(Mandatory)][string]$FieldName
    )
    if ($Value -notmatch '^[0-9a-fA-F]{64}$') {
        throw "Invalid SHA-256 checksum in ffmpeg.json field '$FieldName': '$Value'"
    }
}

function Get-VerifiedFile {
    param(
        [Parameter(Mandatory)][string]$Url,
        [Parameter(Mandatory)][string]$ExpectedSha256,
        [Parameter(Mandatory)][string]$DestPath,
        [Parameter(Mandatory)][string]$Label
    )

    $expected = $ExpectedSha256.ToLowerInvariant()
    Assert-Sha256Hex -Value $expected -FieldName $Label

    if (Test-Path -LiteralPath $DestPath -PathType Leaf) {
        $cachedHash = Get-FileSha256Lower -Path $DestPath
        if ($cachedHash -eq $expected) {
            Write-Host "==> Reusing verified cached ${Label}: $DestPath"
            return
        }
        Write-Warning "Cached ${Label} hash mismatch (got $cachedHash, expected $expected); re-downloading."
        Remove-Item -LiteralPath $DestPath -Force
    }

    $tmpPath = "$DestPath.tmp"
    if (Test-Path -LiteralPath $tmpPath) {
        Remove-Item -LiteralPath $tmpPath -Force
    }

    Write-Host "==> Downloading ${Label} from $Url"
    try {
        Invoke-Native -FilePath 'curl.exe' -Arguments @(
            '-f', '-s', '-S', '-L',
            '--retry', '3',
            '--retry-delay', '5',
            '--retry-all-errors',
            '-o', $tmpPath,
            $Url
        ) | Out-Null

        $actualHash = Get-FileSha256Lower -Path $tmpPath
        if ($actualHash -ne $expected) {
            throw "SHA-256 mismatch for ${Label} ($Url): expected $expected, got $actualHash"
        }

        Move-Item -LiteralPath $tmpPath -Destination $DestPath -Force
        Write-Host "==> Verified ${Label} SHA-256: $actualHash"
    } catch {
        if (Test-Path -LiteralPath $tmpPath) {
            Remove-Item -LiteralPath $tmpPath -Force -ErrorAction SilentlyContinue
        }
        throw
    }
}

if (-not (Test-Path -LiteralPath $FfmpegJsonPath -PathType Leaf)) {
    throw "FFmpeg manifest not found: $FfmpegJsonPath"
}

$meta = Get-Content -LiteralPath $FfmpegJsonPath -Raw -Encoding UTF8 | ConvertFrom-Json
foreach ($requiredField in @('version', 'url', 'sha256', 'source_archive_filename', 'source_archive_url', 'source_archive_sha256')) {
    $prop = $meta.PSObject.Properties[$requiredField]
    if ($null -eq $prop -or [string]::IsNullOrWhiteSpace([string]$prop.Value)) {
        throw "Missing required field '$requiredField' in $FfmpegJsonPath"
    }
}

New-Item -ItemType Directory -Path $CacheDir -Force | Out-Null
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
$CacheDir = (Resolve-Path -LiteralPath $CacheDir).Path
$OutputDir = (Resolve-Path -LiteralPath $OutputDir).Path

$binFileName = [System.IO.Path]::GetFileName(([System.Uri]$meta.url).AbsolutePath)
if ([string]::IsNullOrWhiteSpace($binFileName)) {
    $binFileName = "ffmpeg-$($meta.version)-win64-gpl.zip"
}
$cachedBinArchive = Join-Path $CacheDir $binFileName
$cachedSourceArchive = Join-Path $CacheDir $meta.source_archive_filename

Get-VerifiedFile -Url $meta.url -ExpectedSha256 $meta.sha256 -DestPath $cachedBinArchive -Label 'FFmpeg binary archive'
Get-VerifiedFile -Url $meta.source_archive_url -ExpectedSha256 $meta.source_archive_sha256 -DestPath $cachedSourceArchive -Label 'FFmpeg source archive'

Add-Type -AssemblyName System.IO.Compression.FileSystem

$ffmpegExePath = Join-Path $OutputDir 'ffmpeg.exe'
$ffmpegLicensePath = Join-Path $OutputDir 'LICENSE-FFMPEG.txt'
$stagedSourcePath = Join-Path $OutputDir $meta.source_archive_filename

Write-Host "==> Extracting ffmpeg.exe and LICENSE.txt to $OutputDir"
$zip = [System.IO.Compression.ZipFile]::OpenRead($cachedBinArchive)
try {
    $ffmpegEntry = $null
    $licenseEntry = $null

    foreach ($entry in $zip.Entries) {
        $normalized = $entry.FullName.Replace('\', '/')
        if ($normalized -match '(^|/)bin/ffmpeg\.exe$') {
            $ffmpegEntry = $entry
        } elseif ($normalized -match '^[^/]+/LICENSE\.txt$' -or $normalized -eq 'LICENSE.txt') {
            $licenseEntry = $entry
        }
    }

    if ($null -eq $ffmpegEntry) {
        throw "Could not find bin/ffmpeg.exe inside $cachedBinArchive"
    }
    if ($null -eq $licenseEntry) {
        throw "Could not find top-level LICENSE.txt inside $cachedBinArchive"
    }

    [System.IO.Compression.ZipFileExtensions]::ExtractToFile($ffmpegEntry, $ffmpegExePath, $true)
    [System.IO.Compression.ZipFileExtensions]::ExtractToFile($licenseEntry, $ffmpegLicensePath, $true)
} finally {
    $zip.Dispose()
}

if ((Get-Item -LiteralPath $ffmpegExePath).Length -le 0) {
    throw "Extracted ffmpeg.exe is empty: $ffmpegExePath"
}
if ((Get-Item -LiteralPath $ffmpegLicensePath).Length -le 0) {
    throw "Extracted LICENSE-FFMPEG.txt is empty: $ffmpegLicensePath"
}

if ($cachedSourceArchive -ne $stagedSourcePath) {
    Copy-Item -LiteralPath $cachedSourceArchive -Destination $stagedSourcePath -Force
}
$stagedSourceHash = Get-FileSha256Lower -Path $stagedSourcePath
if ($stagedSourceHash -ne $meta.source_archive_sha256.ToLowerInvariant()) {
    throw "Staged source archive SHA-256 mismatch: expected $($meta.source_archive_sha256), got $stagedSourceHash"
}

Write-Host "==> Checking FFmpeg version matches pinned '$($meta.version)'"
$versionText = (Invoke-Native -FilePath $ffmpegExePath -Arguments @('-version')) -join "`n"
if (-not $versionText.Contains($meta.version)) {
    throw "Bundled ffmpeg.exe -version output does not contain expected pinned version '$($meta.version)':`n$versionText"
}

Write-Host '==> Checking FFmpeg filter support (ddagrab)'
$filtersText = (Invoke-Native -FilePath $ffmpegExePath -Arguments @('-hide_banner', '-filters')) -join "`n"
if ($filtersText -notmatch '\bddagrab\b') {
    throw "Bundled ffmpeg.exe is missing required 'ddagrab' filter"
}

Write-Host '==> Checking FFmpeg H.264 encoder support'
$encodersText = (Invoke-Native -FilePath $ffmpegExePath -Arguments @('-hide_banner', '-encoders')) -join "`n"
foreach ($encoder in @('libx264', 'h264_nvenc', 'h264_amf', 'h264_qsv')) {
    if ($encodersText -notmatch "\b$([regex]::Escape($encoder))\b") {
        throw "Bundled ffmpeg.exe is missing required H.264 encoder '$encoder'"
    }
}

Write-Host '==> Running FFmpeg libx264 -> MPEG-TS -> MP4 encode smoke test'
$smokeDir = Join-Path ([System.IO.Path]::GetTempPath()) "clipaz-ffmpeg-smoke-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $smokeDir -Force | Out-Null
try {
    $tsPath = Join-Path $smokeDir 'smoke.ts'
    $mp4Path = Join-Path $smokeDir 'smoke.mp4'

    Invoke-Native -FilePath $ffmpegExePath -Arguments @(
        '-hide_banner', '-loglevel', 'error', '-y',
        '-f', 'lavfi', '-i', 'color=c=blue:s=320x240:r=30:d=1',
        '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p',
        '-f', 'mpegts', $tsPath
    ) | Out-Null

    if (-not (Test-Path -LiteralPath $tsPath) -or (Get-Item -LiteralPath $tsPath).Length -le 0) {
        throw "FFmpeg smoke test produced missing or empty MPEG-TS file: $tsPath"
    }

    Invoke-Native -FilePath $ffmpegExePath -Arguments @(
        '-hide_banner', '-loglevel', 'error', '-y',
        '-f', 'mpegts', '-i', $tsPath,
        '-c', 'copy', '-movflags', '+faststart',
        $mp4Path
    ) | Out-Null

    if (-not (Test-Path -LiteralPath $mp4Path) -or (Get-Item -LiteralPath $mp4Path).Length -le 0) {
        throw "FFmpeg smoke test produced missing or empty MP4 file: $mp4Path"
    }

    Write-Host "==> FFmpeg smoke test passed ($((Get-Item -LiteralPath $mp4Path).Length) bytes MP4)"
} finally {
    Remove-Item -LiteralPath $smokeDir -Recurse -Force -ErrorAction SilentlyContinue
}
