<#
.SYNOPSIS
    Stages a CamBus release build, generates SHA256SUMS.txt, optionally Authenticode-signs
    binaries, creates a portable ZIP package, and compiles the Inno Setup installer if ISCC.exe
    is installed.

.DESCRIPTION
    1. Builds native DirectShow DLLs (x64 & x86, Release /MT) via scripts\build-dshow.ps1
       and Rust workspace release binaries via cargo build --release --workspace (unless -SkipBuild).
    2. Stages cambus-client.exe, cambus-server.exe, cambus_dshow_x64.dll, cambus_dshow_x86.dll,
       scripts, LICENSE, THIRD_PARTY_NOTICES.md, EULA.txt, PRIVACY.md, SECURITY.md, README.md,
       and docs\06_DEPLOYMENT_AND_LEGAL_GUIDE.md into <OutDir>\CamBus-<Version>-win64-staging.
    3. Optionally signs staged binaries (and the compiled Setup EXE) with Authenticode SignTool
       when -SignCertThumbprint or -SignPfxPath is supplied.
    4. Writes deterministic SHA256SUMS.txt inside the staging directory.
    5. Always packages <OutDir>\CamBus-<Version>-win64-portable.zip.
    6. Compiles installer\CamBus.iss into <OutDir>\CamBus-<Version>-Setup-x64.exe when Inno Setup
       (ISCC.exe) is available on the host.
#>
[CmdletBinding()]
param(
    [string]$Version = "0.1.0",
    [string]$OutDir,
    [switch]$SkipBuild,
    [switch]$SkipZip,
    [switch]$SkipInstaller,
    [string]$SignCertThumbprint,
    [string]$SignPfxPath,
    [string]$SignPfxPassword,
    [string]$TimestampUrl = "http://timestamp.digicert.com",
    [string]$IsccPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if (-not $OutDir) {
    $OutDir = Join-Path $RepoRoot "dist"
}
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
$StageName = "CamBus-$Version-win64-staging"
$StageDir = Join-Path $OutDir $StageName
$ZipPath = Join-Path $OutDir "CamBus-$Version-win64-portable.zip"
$ChecksumsOutPath = Join-Path $OutDir "CamBus-$Version-checksums.txt"
$IssPath = Join-Path $PSScriptRoot "CamBus.iss"

function Find-SignTool {
    $cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    $kitsBin = "C:\Program Files (x86)\Windows Kits\10\bin"
    if (Test-Path $kitsBin) {
        $candidate = Get-ChildItem -Path $kitsBin -Filter "signtool.exe" -Recurse -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match "\\x64\\signtool\.exe$" } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($candidate) { return $candidate.FullName }
    }
    return $null
}

function Find-Iscc {
    param([string]$ExplicitPath)
    if ($ExplicitPath) {
        if (-not (Test-Path $ExplicitPath)) {
            throw "Specified ISCC.exe not found: $ExplicitPath"
        }
        return (Resolve-Path $ExplicitPath).Path
    }
    $cmd = Get-Command iscc.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    $candidates = @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles}\Inno Setup 6\ISCC.exe",
        "${env:LOCALAPPDATA}\Programs\Inno Setup 6\ISCC.exe"
    )
    foreach ($c in $candidates) {
        if ($c -and (Test-Path $c)) { return $c }
    }
    return $null
}

function Invoke-SignBinary {
    param(
        [Parameter(Mandatory)][string]$SignToolExe,
        [Parameter(Mandatory)][string]$TargetFile
    )
    $args = @("sign", "/fd", "SHA256", "/tr", $TimestampUrl, "/td", "SHA256", "/d", "CamBus", "/v")
    if ($SignPfxPath) {
        $args += @("/f", $SignPfxPath)
        if ($SignPfxPassword) {
            $args += @("/p", $SignPfxPassword)
        }
    } elseif ($SignCertThumbprint) {
        $args += @("/sha1", $SignCertThumbprint)
    } else {
        return
    }
    $args += $TargetFile

    Write-Host "Signing $TargetFile ..." -ForegroundColor Cyan
    & $SignToolExe @args
    if ($LASTEXITCODE -ne 0) {
        throw "signtool failed for $TargetFile with exit code $LASTEXITCODE"
    }

    & $SignToolExe verify /pa /v $TargetFile
    if ($LASTEXITCODE -ne 0) {
        throw "signtool verify /pa failed for $TargetFile with exit code $LASTEXITCODE"
    }
}

# 1. Build Release Binaries
if (-not $SkipBuild) {
    Write-Host "=== Step 1a: Building native DirectShow DLLs (x64 & x86) ===" -ForegroundColor Cyan
    $buildDshow = Join-Path $RepoRoot "scripts\build-dshow.ps1"
    & $buildDshow -Arch All
    if ($LASTEXITCODE -ne 0) {
        throw "scripts\build-dshow.ps1 failed with exit code $LASTEXITCODE"
    }

    Write-Host "=== Step 1b: Building Rust workspace release binaries ===" -ForegroundColor Cyan
    Push-Location $RepoRoot
    try {
        & cargo build --release --workspace
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release --workspace failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

# 2. Verify required artifacts exist
$RequiredArtifacts = @{
    ClientExe = Join-Path $RepoRoot "target\release\cambus-client.exe"
    ServerExe = Join-Path $RepoRoot "target\release\cambus-server.exe"
    DshowX64  = Join-Path $RepoRoot "native\cambus_dshow\build\cambus_dshow_x64.dll"
    DshowX86  = Join-Path $RepoRoot "native\cambus_dshow\build\cambus_dshow_x86.dll"
}
foreach ($kv in $RequiredArtifacts.GetEnumerator()) {
    if (-not (Test-Path $kv.Value)) {
        throw "Required build artifact missing ($($kv.Key)): $($kv.Value). Run without -SkipBuild first."
    }
}

$RequiredDocs = @(
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "EULA.txt",
    "PRIVACY.md",
    "SECURITY.md",
    "README.md"
)
foreach ($doc in $RequiredDocs) {
    $p = Join-Path $RepoRoot $doc
    if (-not (Test-Path $p)) {
        throw "Required legal/doc file missing: $p"
    }
}

# 3. Clean and populate staging directory
Write-Host "=== Step 2: Staging release files into $StageDir ===" -ForegroundColor Cyan
if (Test-Path $StageDir) {
    Remove-Item -Path $StageDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $OutDir, $StageDir, (Join-Path $StageDir "scripts"), (Join-Path $StageDir "docs") | Out-Null

foreach ($binPath in $RequiredArtifacts.Values) {
    Copy-Item -Path $binPath -Destination $StageDir -Force
}
foreach ($doc in $RequiredDocs) {
    Copy-Item -Path (Join-Path $RepoRoot $doc) -Destination $StageDir -Force
}

$GuideDoc = Join-Path $RepoRoot "docs\06_DEPLOYMENT_AND_LEGAL_GUIDE.md"
if (Test-Path $GuideDoc) {
    Copy-Item -Path $GuideDoc -Destination (Join-Path $StageDir "docs") -Force
}

foreach ($scriptName in @("setup-qos-and-firewall.ps1", "register-dshow.ps1", "uninstall-cambus.ps1")) {
    $sp = Join-Path $RepoRoot "scripts\$scriptName"
    if (Test-Path $sp) {
        Copy-Item -Path $sp -Destination (Join-Path $StageDir "scripts") -Force
    }
}

# 4. Optional Authenticode Signing of staged binaries
$DoSign = [bool]($SignCertThumbprint -or $SignPfxPath)
$SignToolExe = $null
if ($DoSign) {
    $SignToolExe = Find-SignTool
    if (-not $SignToolExe) {
        throw "Signing requested (-SignCertThumbprint or -SignPfxPath), but signtool.exe was not found."
    }
    Write-Host "=== Step 3: Authenticode signing staged binaries ===" -ForegroundColor Cyan
    foreach ($relBin in @("cambus-client.exe", "cambus-server.exe", "cambus_dshow_x64.dll", "cambus_dshow_x86.dll")) {
        Invoke-SignBinary -SignToolExe $SignToolExe -TargetFile (Join-Path $StageDir $relBin)
    }
}

# 5. Generate SHA256SUMS.txt inside staging directory
Write-Host "=== Step 4: Generating SHA256SUMS.txt ===" -ForegroundColor Cyan
$ShaFilePath = Join-Path $StageDir "SHA256SUMS.txt"
$StageFiles = Get-ChildItem -Path $StageDir -Recurse -File |
    Where-Object { $_.FullName -ne $ShaFilePath } |
    Sort-Object FullName

$ShaLines = @(foreach ($f in $StageFiles) {
    $hash = (Get-FileHash -Path $f.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    $rel = $f.FullName.Substring($StageDir.Length).TrimStart('\', '/').Replace('\', '/')
    "$hash *$rel"
})
[System.IO.File]::WriteAllLines($ShaFilePath, $ShaLines, [System.Text.UTF8Encoding]::new($false))
Write-Host "Wrote $($ShaLines.Count) checksums to $ShaFilePath" -ForegroundColor Green

# 6. Build portable ZIP package
$TopLevelArtifacts = @()
if (-not $SkipZip) {
    Write-Host "=== Step 5: Creating portable ZIP package ===" -ForegroundColor Cyan
    if (Test-Path $ZipPath) {
        Remove-Item -Path $ZipPath -Force
    }
    Compress-Archive -Path (Join-Path $StageDir "*") -DestinationPath $ZipPath -CompressionLevel Optimal -Force
    Write-Host "Created portable ZIP: $ZipPath" -ForegroundColor Green
    $TopLevelArtifacts += $ZipPath
}

# 7. Compile Inno Setup Installer if ISCC.exe is installed
$SetupExePath = Join-Path $OutDir "CamBus-$Version-Setup-x64.exe"
if (-not $SkipInstaller) {
    $ResolvedIscc = Find-Iscc -ExplicitPath $IsccPath
    if ($ResolvedIscc) {
        Write-Host "=== Step 6: Compiling Inno Setup installer via $ResolvedIscc ===" -ForegroundColor Cyan
        if (Test-Path $SetupExePath) {
            Remove-Item -Path $SetupExePath -Force
        }
        & $ResolvedIscc "/DAppVersion=$Version" "/DStageDir=$StageDir" "/DOutputDir=$OutDir" $IssPath
        if ($LASTEXITCODE -ne 0) {
            throw "ISCC.exe failed with exit code $LASTEXITCODE"
        }
        if ($DoSign -and $SignToolExe) {
            Invoke-SignBinary -SignToolExe $SignToolExe -TargetFile $SetupExePath
        }
        Write-Host "Created installer: $SetupExePath" -ForegroundColor Green
        $TopLevelArtifacts += $SetupExePath
    } else {
        Write-Warning "Inno Setup (ISCC.exe) not found. Skipping Setup EXE compilation; staging directory and portable ZIP are ready."
    }
}

# 8. Write top-level release checksums for ZIP / Installer
if ($TopLevelArtifacts.Count -gt 0) {
    $TopLines = @(foreach ($art in $TopLevelArtifacts) {
        $h = (Get-FileHash -Path $art -Algorithm SHA256).Hash.ToLowerInvariant()
        $name = [System.IO.Path]::GetFileName($art)
        "$h *$name"
    })
    [System.IO.File]::WriteAllLines($ChecksumsOutPath, $TopLines, [System.Text.UTF8Encoding]::new($false))
    Write-Host "Wrote release artifact checksums to $ChecksumsOutPath" -ForegroundColor Green
}

Write-Host "`nRelease staging complete:" -ForegroundColor Cyan
Write-Host "  Staging dir : $StageDir"
if (-not $SkipZip) { Write-Host "  Portable ZIP: $ZipPath" }
if ((Test-Path $SetupExePath)) { Write-Host "  Installer   : $SetupExePath" }
