<#
.SYNOPSIS
    Builds and packages a self-contained portable release bundle into .\dist\
    containing Afterimage.exe, afterimage-engine.exe, FFmpeg LGPL DLLs, and libmpv-2.dll.
#>
param(
    [string]$FfmpegDir = $env:FFMPEG_DIR,
    [string]$LibmpvDir = $env:LIBMPV_DIR,
    [int]$CargoJobs = 2
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

function Resolve-ToolDir([string]$Explicit, [string]$LocalPathFile, [string]$RequiredFile) {
    if (-not [string]::IsNullOrWhiteSpace($Explicit) -and (Test-Path (Join-Path $Explicit $RequiredFile))) {
        return $Explicit.Trim()
    }
    $localFile = Join-Path $RepoRoot $LocalPathFile
    if (Test-Path $localFile) {
        $p = (Get-Content $localFile -Raw).Trim()
        if (-not [string]::IsNullOrWhiteSpace($p) -and (Test-Path (Join-Path $p $RequiredFile))) {
            return $p
        }
    }
    throw "Could not locate '$RequiredFile'. Set environment variable or create untracked '$LocalPathFile'."
}

$FfmpegDir = Resolve-ToolDir $FfmpegDir "ffmpeg.local.path" "bin\avcodec-63.dll"
$LibmpvDir = Resolve-ToolDir $LibmpvDir "libmpv.local.path" "libmpv-2.dll"

$CargoExe = (Get-Command cargo -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -First 1)
if (-not $CargoExe) { throw "cargo not found on PATH." }
$DotnetExe = (Get-Command dotnet -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -First 1)
if (-not $DotnetExe) { throw "dotnet not found on PATH." }

Write-Host "=== 1/3 Building Rust release engine (afterimage-engine.exe) ===" -ForegroundColor Cyan
$env:CARGO_BUILD_JOBS = "$CargoJobs"
$env:FFMPEG_DIR = $FfmpegDir
& $CargoExe build --release -p recorder-engine --bin afterimage-engine --jobs $CargoJobs
if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed." }

Write-Host "=== 2/3 Publishing self-contained WPF desktop app (Afterimage.exe) ===" -ForegroundColor Cyan
$DistDir = Join-Path $RepoRoot "dist"
if (Test-Path $DistDir) { Remove-Item $DistDir -Recurse -Force }
New-Item -ItemType Directory -Path $DistDir -Force | Out-Null

$PublishTmp = Join-Path $RepoRoot "app\GameRecorder.App\bin\Release\publish-win-x64"
if (Test-Path $PublishTmp) { Remove-Item $PublishTmp -Recurse -Force }

& $DotnetExe publish (Join-Path $RepoRoot "app\GameRecorder.App\GameRecorder.App.csproj") `
    -c Release -r win-x64 --self-contained true `
    -p:PublishSingleFile=true `
    -p:IncludeNativeLibrariesForSelfExtract=true `
    -p:EnableCompressionInSingleFile=true `
    -p:DebugType=none `
    -o $PublishTmp
if ($LASTEXITCODE -ne 0) { throw "dotnet publish failed." }

Write-Host "=== 3/3 Assembling portable dist\ bundle ===" -ForegroundColor Cyan
Copy-Item (Join-Path $PublishTmp "Afterimage.exe") (Join-Path $DistDir "Afterimage.exe") -Force
Copy-Item (Join-Path $RepoRoot "target\release\afterimage-engine.exe") (Join-Path $DistDir "afterimage-engine.exe") -Force

# Copy the 5 FFmpeg LGPL shared DLLs
$FfmpegDlls = Get-ChildItem (Join-Path $FfmpegDir "bin") -Filter "*.dll" | Where-Object {
    $_.Name -match "^(avcodec|avformat|avutil|swresample|swscale)-"
}
foreach ($dll in $FfmpegDlls) {
    Copy-Item $dll.FullName (Join-Path $DistDir $dll.Name) -Force
}

# Copy libmpv-2.dll
Copy-Item (Join-Path $LibmpvDir "libmpv-2.dll") (Join-Path $DistDir "libmpv-2.dll") -Force

# Copy notices
if (Test-Path (Join-Path $RepoRoot "THIRD_PARTY_LICENSES.txt")) {
    Copy-Item (Join-Path $RepoRoot "THIRD_PARTY_LICENSES.txt") (Join-Path $DistDir "THIRD_PARTY_LICENSES.txt") -Force
}

Write-Host "`nPortable bundle ready in: $DistDir" -ForegroundColor Green
Get-ChildItem $DistDir | Select-Object Name, @{N='Size_MB';E={[math]::Round($_.Length/1MB,2)}} | Format-Table -AutoSize
