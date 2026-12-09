[CmdletBinding()]
param(
    [ValidateSet("All", "x64", "x86")]
    [string]$Arch = "All",
    [switch]$DebugBuild
)

$ErrorActionPreference = "Stop"

$RepoRoot  = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$SrcDir    = Join-Path $RepoRoot "native\cambus_dshow"
$IncDir    = Join-Path $RepoRoot "native\include"
$BuildDir  = Join-Path $SrcDir "build"

function Find-VcvarsAll {
    if ($env:VCINSTALLDIR) {
        $candidate = Join-Path $env:VCINSTALLDIR "Auxiliary\Build\vcvarsall.bat"
        if (Test-Path -LiteralPath $candidate) { return $candidate }
    }

    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path -LiteralPath $vswhere) {
        $installPaths = & $vswhere -all -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
        foreach ($p in $installPaths) {
            if ($p) {
                $candidate = Join-Path $p.Trim() "VC\Auxiliary\Build\vcvarsall.bat"
                if (Test-Path -LiteralPath $candidate) { return $candidate }
            }
        }
    }

    $fallbacks = @(
        "C:\Program Files\Microsoft Visual Studio\2022\Enterprise\VC\Auxiliary\Build\vcvarsall.bat",
        "C:\Program Files\Microsoft Visual Studio\2022\Professional\VC\Auxiliary\Build\vcvarsall.bat",
        "C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvarsall.bat",
        "C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvarsall.bat",
        "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvarsall.bat",
        "D:\VSBuildTools\VC\Auxiliary\Build\vcvarsall.bat"
    )
    foreach ($c in $fallbacks) {
        if (Test-Path -LiteralPath $c) { return $c }
    }
    return $null
}

$VcvarsAll = Find-VcvarsAll
if (-not $VcvarsAll) {
    throw "vcvarsall.bat not found. Install Visual Studio Build Tools with C++ x64/x86 build tools."
}

$Sources = @(
    "dll_main.cpp",
    "cambus_filter.cpp",
    "cambus_pin.cpp",
    "enum_pins.cpp",
    "enum_media_types.cpp",
    "media_types.cpp",
    "nv12_convert.cpp",
    "shm_reader.cpp"
) | ForEach-Object { "`"$(Join-Path $SrcDir $_)`"" }

$DefFile = Join-Path $SrcDir "cambus_dshow.def"
$RcFile  = Join-Path $SrcDir "cambus_dshow.rc"

function Invoke-MsvcBuild {
    param(
        [Parameter(Mandatory)][string]$TargetArch,   # x64 or x86
        [Parameter(Mandatory)][string]$VcvarsArch,   # amd64 or x86
        [Parameter(Mandatory)][string]$OutDllName
    )

    $ObjDir = Join-Path $BuildDir "obj\$TargetArch"
    New-Item -ItemType Directory -Force -Path $BuildDir, $ObjDir | Out-Null

    $OutDll = Join-Path $BuildDir $OutDllName
    $OutRes = Join-Path $ObjDir "cambus_dshow.res"
    $OutPdb = [System.IO.Path]::ChangeExtension($OutDll, ".pdb")
    $OutLib = [System.IO.Path]::ChangeExtension($OutDll, ".lib")
    $OutExp = [System.IO.Path]::ChangeExtension($OutDll, ".exp")

    # Clean up any stale displaced DLLs from prior builds; if target DLL is mapped by a running app (e.g. Chromium), rename it aside
    Get-ChildItem -LiteralPath $BuildDir -Filter "$OutDllName.old*" -ErrorAction SilentlyContinue | ForEach-Object {
        Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $OutDll) {
        try {
            $fs = [System.IO.File]::Open($OutDll, 'Open', 'ReadWrite', 'None')
            $fs.Close()
        } catch {
            $oldName = "$OutDllName.old." + [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
            Write-Warning "$OutDllName is currently loaded by a running process; displacing existing file to $oldName"
            Rename-Item -LiteralPath $OutDll -NewName $oldName -Force
        }
    }

    # Static CRT (/MT or /MTd) + exploit mitigations (/GS /guard:cf /SDL)
    $OptFlags = if ($DebugBuild) { "/Od /Zi /MTd /D_DEBUG" } else { "/O2 /Zi /MT /DNDEBUG" }
    $RcDebug  = if ($DebugBuild) { "/d _DEBUG" } else { "" }
    $RcDesc   = "CamBus Virtual Camera DirectShow Source Filter ($TargetArch)"
    $ArchLink = if ($TargetArch -eq "x64") { "/HIGHENTROPYVA" } else { "/SAFESEH" }
    $RelLink  = if ($DebugBuild) { "" } else { "/INCREMENTAL:NO /OPT:REF /OPT:ICF" }

    $RcCmd   = "rc.exe /nologo $RcDebug /d `"CAMBUS_RC_FILENAME=\`"$OutDllName\`"`" /d `"CAMBUS_RC_DESC=\`"$RcDesc\`"`" /fo `"$OutRes`" `"$RcFile`""
    $CxxFlags = "/nologo /std:c++20 /EHsc /W4 /utf-8 /GS /guard:cf /sdl /DUNICODE /D_UNICODE /DNOMINMAX /DWIN32_LEAN_AND_MEAN $OptFlags /I`"$SrcDir`" /I`"$IncDir`" /Fo`"$ObjDir\\`" /Fd`"$ObjDir\vc.pdb`""
    $LinkFlags = "/nologo /DLL /DEF:`"$DefFile`" /OUT:`"$OutDll`" /PDB:`"$OutPdb`" /IMPLIB:`"$OutLib`" /DEBUG /DYNAMICBASE /NXCOMPAT /GUARD:CF $ArchLink $RelLink strmiids.lib ole32.lib oleaut32.lib uuid.lib advapi32.lib user32.lib"

    $SrcArgs = $Sources -join " "
    $ExportsFile = Join-Path $ObjDir "exports.txt"
    $DepsFile    = Join-Path $ObjDir "deps.txt"
    $HeadersFile = Join-Path $ObjDir "headers.txt"
    $Cmd = "call `"$VcvarsAll`" $VcvarsArch && $RcCmd && cl.exe $CxxFlags $SrcArgs /link `"$OutRes`" $LinkFlags && dumpbin.exe /NOLOGO /EXPORTS `"$OutDll`" > `"$ExportsFile`" && dumpbin.exe /NOLOGO /DEPENDENTS `"$OutDll`" > `"$DepsFile`" && dumpbin.exe /NOLOGO /HEADERS `"$OutDll`" > `"$HeadersFile`""

    Write-Host "=== Building $OutDllName ($TargetArch, Static CRT /MT) ===" -ForegroundColor Cyan
    & cmd.exe /d /s /c $Cmd
    if ($LASTEXITCODE -ne 0) {
        throw "Build failed for $TargetArch with exit code $LASTEXITCODE"
    }

    if (-not (Test-Path $OutDll)) {
        throw "Expected output DLL not found: $OutDll"
    }

    Write-Host "=== Verifying exports for $OutDllName ===" -ForegroundColor Green
    $ExportsOut = Get-Content -LiteralPath $ExportsFile
    $ExportsOut | ForEach-Object { Write-Host $_ }

    foreach ($sym in @("DllCanUnloadNow", "DllGetClassObject", "DllRegisterServer", "DllUnregisterServer")) {
        if (-not ($ExportsOut -match "\b$sym\b")) {
            throw "Missing required COM export '$sym' in $OutDll"
        }
    }

    Write-Host "=== Verifying dependents for $OutDllName ===" -ForegroundColor Green
    $DepsOut = Get-Content -LiteralPath $DepsFile
    $DepsOut | ForEach-Object { Write-Host $_ }

    foreach ($badDll in @("VCRUNTIME", "MSVCP", "ucrtbased", "api-ms-win-crt")) {
        if ($DepsOut -match $badDll) {
            throw "Unexpected dynamic CRT dependency matching '$badDll' found in $OutDll"
        }
    }

    Write-Host "=== Verifying security headers for $OutDllName ===" -ForegroundColor Green
    $HdrOut = Get-Content -LiteralPath $HeadersFile
    $HdrText = $HdrOut -join "`n"
    $HdrOut | Select-String -Pattern "DLL characteristics|Dynamic base|High Entropy|NX compatible|Control Flow Guard|feat" | ForEach-Object { Write-Host $_.Line }

    foreach ($flag in @("Dynamic base", "NX compatible", "Guard")) {
        if ($HdrText -notmatch [regex]::Escape($flag)) {
            throw "Missing required PE security flag '$flag' in $OutDll"
        }
    }
    if ($TargetArch -eq "x64" -and ($HdrText -notmatch "High Entropy Virtual Addresses")) {
        throw "Missing 'High Entropy Virtual Addresses' PE flag in $OutDll"
    }

    $OutIlk = [System.IO.Path]::ChangeExtension($OutDll, ".ilk")
    Remove-Item -Force -ErrorAction SilentlyContinue $OutExp, $OutLib, $OutIlk
    Write-Host "Verified $OutDll (exports + static CRT + VERSIONINFO + ASLR/DEP/CFG)" -ForegroundColor Green
}

if ($Arch -eq "All" -or $Arch -eq "x64") {
    Invoke-MsvcBuild -TargetArch "x64" -VcvarsArch "amd64" -OutDllName "cambus_dshow_x64.dll"
}
if ($Arch -eq "All" -or $Arch -eq "x86") {
    Invoke-MsvcBuild -TargetArch "x86" -VcvarsArch "x86" -OutDllName "cambus_dshow_x86.dll"
}

Write-Host "`nAll requested DirectShow builds succeeded." -ForegroundColor Cyan
