param(
    [Parameter(Mandatory = $true)]
    [string]$Renderer,
    [string]$CefDir = $env:CEF_PATH,
    [string]$SceneDir = (Join-Path (Get-Location) "js-bridge")
)

$ErrorActionPreference = "Stop"

if (-not $CefDir) {
    throw "CefDir parameter or CEF_PATH environment variable is required."
}

$SceneDir = (Resolve-Path $SceneDir).Path
$SceneFile = (Join-Path $SceneDir "test-scene.html")
$SceneUrl = "file:///" + ($SceneFile -replace "\\", "/")
$WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("cef-rs-smoke-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

function Invoke-Checked {
    param([string]$Exe, [string[]]$Arguments)
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed with exit code ${LASTEXITCODE}: $Exe $($Arguments -join ' ')"
    }
}

try {
    Write-Host "==> Checking doctor --json"
    $doctorJson = & $Renderer doctor --cef-dir $CefDir --json
    if ($LASTEXITCODE -ne 0) {
        throw "doctor failed with exit code $LASTEXITCODE`: $doctorJson"
    }
    $doctor = $doctorJson | ConvertFrom-Json
    if (-not $doctor.ok) {
        throw "doctor returned ok=false: $doctorJson"
    }

    Write-Host "==> Rendering preview frames twice for deterministic PNG hashes"
    foreach ($prefix in @("run1", "run2")) {
        $outPattern = Join-Path $WorkDir "${prefix}_{frame}.png"
        Invoke-Checked $Renderer @(
            "render-frame",
            "--cef-dir", $CefDir,
            "--allow-file-root", $SceneDir,
            "--url", $SceneUrl,
            "--frame", "0", "--frame", "15", "--frame", "45", "--frame", "59",
            "--width", "640", "--height", "360", "--fps", "30",
            "--output", $outPattern,
            "--overwrite", "--json"
        ) | Out-Null
    }

    foreach ($suffix in @("000000", "000015", "000045", "000059")) {
        $h1 = (Get-FileHash -Algorithm SHA256 (Join-Path $WorkDir "run1_${suffix}.png")).Hash
        $h2 = (Get-FileHash -Algorithm SHA256 (Join-Path $WorkDir "run2_${suffix}.png")).Hash
        if ($h1 -ne $h2) {
            throw "Preview frame $suffix hash mismatch: $h1 vs $h2"
        }
    }
    $h45 = (Get-FileHash -Algorithm SHA256 (Join-Path $WorkDir "run1_000045.png")).Hash
    $h59 = (Get-FileHash -Algorithm SHA256 (Join-Path $WorkDir "run1_000059.png")).Hash
    if ($h45 -ne $h59) {
        throw "Static hold frames 45 and 59 differed: $h45 vs $h59"
    }

    Write-Host "==> Rendering 16-frame MP4 twice with 2 workers"
    foreach ($name in @("run1", "run2")) {
        $mp4 = Join-Path $WorkDir "${name}.mp4"
        Invoke-Checked $Renderer @(
            "render",
            "--cef-dir", $CefDir,
            "--allow-file-root", $SceneDir,
            "--url", $SceneUrl,
            "--width", "640", "--height", "360", "--fps", "30", "--total-frames", "16",
            "--workers", "2",
            "--output", $mp4,
            "--progress-format", "none", "--overwrite", "--json"
        ) | Out-Null

        Invoke-Checked "ffmpeg" @("-v", "error", "-i", $mp4, "-f", "null", "-")
        $count = (& ffprobe -v error -count_frames -select_streams v:0 -show_entries stream=nb_read_frames -of default=nokey=1:noprint_wrappers=1 $mp4).Trim()
        if ($count -ne "16") {
            throw "Expected 16 decoded video frames in $mp4, got '$count'"
        }
        $md5Lines = (& ffmpeg -v error -i $mp4 -map 0:v:0 -f framemd5 -) | Where-Object { $_ -and -not $_.StartsWith("#") }
        Set-Content -Path (Join-Path $WorkDir "${name}.framemd5") -Value $md5Lines -Encoding ascii
    }

    $m1 = (Get-FileHash -Algorithm SHA256 (Join-Path $WorkDir "run1.framemd5")).Hash
    $m2 = (Get-FileHash -Algorithm SHA256 (Join-Path $WorkDir "run2.framemd5")).Hash
    if ($m1 -ne $m2) {
        $l1 = @(Get-Content (Join-Path $WorkDir "run1.framemd5"))
        $l2 = @(Get-Content (Join-Path $WorkDir "run2.framemd5"))
        $diffs = @()
        $maxLen = [Math]::Max($l1.Count, $l2.Count)
        for ($i = 0; $i -lt $maxLen; $i++) {
            $a = if ($i -lt $l1.Count) { $l1[$i] } else { "<missing>" }
            $b = if ($i -lt $l2.Count) { $l2[$i] } else { "<missing>" }
            if ($a -ne $b) { $diffs += "frame ${i}: $a != $b" }
        }
        $ssim = (& ffmpeg -hide_banner -i (Join-Path $WorkDir "run1.mp4") -i (Join-Path $WorkDir "run2.mp4") -lavfi "ssim" -f null - 2>&1) | Select-String "SSIM"
        Write-Host "framemd5 diffs ($($diffs.Count)/$maxLen):"
        $diffs | ForEach-Object { Write-Host "  $_" }
        if ($ssim) { Write-Host "SSIM: $ssim" }
        throw "Decoded MP4 framemd5 mismatch across runs: $m1 vs $m2"
    }

    Write-Host "==> Verifying decoded pixels are non-blank"
    foreach ($path in @((Join-Path $WorkDir "run1_000015.png"), (Join-Path $WorkDir "run1.mp4"))) {
        $rawPath = Join-Path $WorkDir "frame.rgb"
        if (Test-Path $rawPath) { Remove-Item $rawPath -Force }
        Invoke-Checked "ffmpeg" @("-v", "error", "-y", "-i", $path, "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", $rawPath)
        $bytes = [System.IO.File]::ReadAllBytes($rawPath)
        if ($bytes.Length -lt 3) {
            throw "Decoded raw frame from $path was empty"
        }
        $min = 255
        $max = 0
        for ($i = 0; $i -lt $bytes.Length; $i++) {
            $b = $bytes[$i]
            if ($b -lt $min) { $min = $b }
            if ($b -gt $max) { $max = $b }
            if (($max - $min) -ge 20) { break }
        }
        if (($max - $min) -lt 20) {
            throw "Blank or low-contrast decoded frame from $path (min=$min, max=$max)"
        }
    }

    Write-Host "E2E smoke OK: deterministic previews and decoded frames, 16-frame MP4 x2, non-blank pixels"
}
finally {
    if (Test-Path $WorkDir) {
        Remove-Item -Recurse -Force $WorkDir
    }
}
