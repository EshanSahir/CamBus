[CmdletBinding()]
param(
    [switch]$Unregister,
    [ValidateSet("All", "x64", "x86")]
    [string]$Arch = "All",
    [string]$DllDir = ""
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($DllDir)) {
    $BuildDir = Join-Path $RepoRoot "native\cambus_dshow\build"
} else {
    $BuildDir = (Resolve-Path -LiteralPath $DllDir).Path
}

$Dll64 = Join-Path $BuildDir "cambus_dshow_x64.dll"
$Dll32 = Join-Path $BuildDir "cambus_dshow_x86.dll"

$RegSvr64 = Join-Path $env:SystemRoot "System32\regsvr32.exe"
$RegSvr32 = Join-Path $env:SystemRoot "SysWOW64\regsvr32.exe"

function Invoke-RegSvr {
    param(
        [Parameter(Mandatory)][string]$RegSvrExe,
        [Parameter(Mandatory)][string]$DllPath,
        [switch]$Remove
    )
    if (-not (Test-Path -LiteralPath $DllPath)) {
        throw "DLL not found: $DllPath. Run scripts\build-dshow.ps1 first."
    }
    if (-not (Test-Path -LiteralPath $RegSvrExe)) {
        throw "regsvr32 not found: $RegSvrExe"
    }

    # Explicitly quote the DLL path so spaces and non-ASCII characters work reliably
    $argLine = if ($Remove) { "/s /u `"$DllPath`"" } else { "/s `"$DllPath`"" }
    $action = if ($Remove) { "Unregistering" } else { "Registering" }
    Write-Host "$action $DllPath via $RegSvrExe ..." -ForegroundColor Cyan
    $proc = Start-Process -FilePath $RegSvrExe -ArgumentList $argLine -Wait -PassThru -NoNewWindow
    if ($proc.ExitCode -ne 0) {
        throw "$RegSvrExe failed on '$DllPath' with exit code $($proc.ExitCode)"
    }
    Write-Host "OK: $DllPath" -ForegroundColor Green
}

if ($Arch -eq "All" -or $Arch -eq "x64") {
    Invoke-RegSvr -RegSvrExe $RegSvr64 -DllPath $Dll64 -Remove:$Unregister
}
if ($Arch -eq "All" -or $Arch -eq "x86") {
    if (Test-Path -LiteralPath $RegSvr32) {
        Invoke-RegSvr -RegSvrExe $RegSvr32 -DllPath $Dll32 -Remove:$Unregister
    } else {
        Write-Warning "SysWOW64 regsvr32.exe not present on this OS; skipping x86 registration."
    }
}
