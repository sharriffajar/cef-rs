param(
    [string]$TargetDir = "cef-runtime",
    [string]$Platform = "windows64"
)

$ErrorActionPreference = "Stop"

$CefVersion = "158.0.7+g8900448+chromium-158.0.8127.108"
$ArchiveName = "cef_binary_${CefVersion}_${Platform}_minimal.tar.bz2"
$ArchiveSha1 = "2b5634cb982bdac9463a161e009240fcb2601726"
$ArchiveUrl = "https://cef-builds.spotifycdn.com/$ArchiveName"

if ($Platform -ne "windows64") {
    throw "Unsupported platform '$Platform'. This script builds windows64 CEF runtime."
}
if ([string]::IsNullOrWhiteSpace($TargetDir) -or $TargetDir -eq "." -or $TargetDir -eq "..") {
    throw "Refusing unsafe target directory '$TargetDir'."
}

$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("cef-download-" + [Guid]::NewGuid().ToString("N"))
$archivePath = Join-Path $tempRoot $ArchiveName
$extractRoot = Join-Path $tempRoot "extract"

try {
    New-Item -ItemType Directory -Force -Path $extractRoot | Out-Null

    Write-Host "Downloading pinned CEF $Platform archive:"
    Write-Host "  $ArchiveUrl"

    $downloaded = $false
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($null -ne $curl) {
        Write-Host "Downloading with curl.exe (resume + 5 retries)..."
        try {
            & $curl.Source -fL -C - --retry 5 --retry-delay 2 --connect-timeout 30 --proto '=https' --tlsv1.2 -o $archivePath $ArchiveUrl
        } catch {
            Write-Warning "curl.exe failed to launch or was interrupted: $($_.Exception.Message)"
        }
        if ($LASTEXITCODE -eq 0 -and (Test-Path $archivePath) -and ((Get-Item $archivePath).Length -gt 0)) {
            $downloaded = $true
        } else {
            Write-Warning "curl.exe download failed (exit $LASTEXITCODE); falling back to PowerShell retry loop."
            if (Test-Path $archivePath) {
                Remove-Item -Path $archivePath -Force -ErrorAction SilentlyContinue
            }
        }
    }

    if (-not $downloaded) {
        $maxAttempts = 5
        for ($attempt = 1; $attempt -le $maxAttempts; $attempt++) {
            try {
                if (Test-Path $archivePath) {
                    Remove-Item -Path $archivePath -Force -ErrorAction SilentlyContinue
                }
                Write-Host "PowerShell download attempt $attempt/$maxAttempts..."
                Invoke-WebRequest -Uri $ArchiveUrl -OutFile $archivePath -UseBasicParsing
                if ((Test-Path $archivePath) -and ((Get-Item $archivePath).Length -gt 0)) {
                    $downloaded = $true
                    break
                }
            } catch {
                Write-Warning "PowerShell download attempt $attempt/$maxAttempts failed: $($_.Exception.Message)"
                if ($attempt -lt $maxAttempts) {
                    Start-Sleep -Seconds (2 * $attempt)
                }
            }
        }
    }

    if (-not $downloaded) {
        throw "Failed to download CEF archive from $ArchiveUrl after curl.exe and PowerShell retries."
    }

    $actualSha1 = (Get-FileHash -Path $archivePath -Algorithm SHA1).Hash.ToLowerInvariant()
    if ($actualSha1 -ne $ArchiveSha1.ToLowerInvariant()) {
        throw "CEF archive SHA1 mismatch: got $actualSha1, expected $ArchiveSha1"
    }

    Write-Host "Extracting CEF archive..."
    & tar.exe -xjf $archivePath -C $extractRoot
    if ($LASTEXITCODE -ne 0) {
        throw "tar.exe failed to extract $ArchiveName (exit $LASTEXITCODE)"
    }

    $extracted = Get-ChildItem -Path $extractRoot -Directory |
        Where-Object { $_.Name -like "cef_binary_*" } |
        Select-Object -First 1
    if ($null -eq $extracted) {
        if (Test-Path (Join-Path $extractRoot "libcef.dll")) {
            $extracted = Get-Item $extractRoot
        } else {
            throw "Extracted CEF archive did not contain a cef_binary_* directory"
        }
    }

    $cefRoot = $extracted.FullName
    foreach ($sub in @("Release", "Resources")) {
        $subPath = Join-Path $cefRoot $sub
        if (Test-Path $subPath) {
            Write-Host "Flattening CEF $sub/ assets into $cefRoot..."
            Copy-Item -Path (Join-Path $subPath "*") -Destination $cefRoot -Recurse -Force
            Remove-Item -Path $subPath -Recurse -Force
        }
    }

    foreach ($required in @("libcef.dll", "include\cef_api_versions.h")) {
        $requiredPath = Join-Path $cefRoot $required
        if (-not (Test-Path $requiredPath)) {
            throw "Extracted CEF archive is missing $required"
        }
    }
    $apiVersions = Get-Content (Join-Path $cefRoot "include\cef_api_versions.h") -Raw
    if ($apiVersions -notmatch "#define\s+CEF_API_VERSION_LAST\s+") {
        throw "include\cef_api_versions.h has no CEF_API_VERSION_LAST; cef-dll-sys cannot link"
    }

    $archiveJson = @{
        type = "minimal"
        name = $ArchiveName
        sha1 = $ArchiveSha1
    } | ConvertTo-Json
    Set-Content -Path (Join-Path $cefRoot "archive.json") -Value $archiveJson -Encoding ASCII

    if (Test-Path $TargetDir) {
        Remove-Item -Path $TargetDir -Recurse -Force
    }
    $parent = Split-Path -Parent $TargetDir
    if (-not [string]::IsNullOrWhiteSpace($parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    Move-Item -Path $cefRoot -Destination $TargetDir
} finally {
    if (Test-Path $tempRoot) {
        Remove-Item -Path $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

$resolvedTarget = (Resolve-Path $TargetDir).Path
Write-Host ""
Write-Host "CEF ($Platform) ready at: $resolvedTarget"
Write-Host "Run the following in PowerShell before building cef-rs-worker:"
Write-Host "  `$env:CEF_PATH = `"$resolvedTarget`""
Write-Host "  `$env:Path = `"$env:CEF_PATH;`$env:Path`""
Write-Host "  cargo build -p cef-rs-worker"
