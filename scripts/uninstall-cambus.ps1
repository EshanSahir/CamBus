<#
.SYNOPSIS
    Cleanly uninstalls CamBus (both installed and portable ZIP deployments).
.DESCRIPTION
    1. Stops running cambus-client / cambus-server processes.
    2. If Inno Setup's unins000.exe is present, invokes the standard uninstaller.
    3. Otherwise (portable ZIP), unregisters cambus_dshow_x64.dll & cambus_dshow_x86.dll,
       removes CamBus firewall rules & qWave QoS policies (when elevated), cleans up
       cached updater installers, and optionally wipes %LOCALAPPDATA%\CamBus.
#>
[CmdletBinding()]
param(
    [switch]$WipeUserData,
    [switch]$Silent
)

$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RootDir   = Split-Path -Parent $ScriptDir

function Test-IsAdmin {
    $identity  = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

Write-Host "Stopping any running CamBus processes..." -ForegroundColor Cyan
foreach ($procName in @("cambus-client", "cambus-server")) {
    Get-Process -Name $procName -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
}
Start-Sleep -Milliseconds 400

# Check if an Inno Setup uninstaller exists alongside this installation or in Program Files.
$UninsCandidates = @(
    (Join-Path $RootDir "unins000.exe"),
    (Join-Path ${env:ProgramFiles} "CamBus\unins000.exe")
) | Where-Object { $_ -and (Test-Path $_) }

if ($UninsCandidates.Count -gt 0) {
    $UninsExe = $UninsCandidates[0]
    $args = @()
    if ($Silent) { $args += "/SILENT" }
    if ($WipeUserData) { $args += "/WIPEUSERDATA" }
    Write-Host "Launching CamBus uninstaller: $UninsExe $($args -join ' ')" -ForegroundColor Cyan
    if ($args.Count -gt 0) {
        Start-Process -FilePath $UninsExe -ArgumentList $args -Wait
    } else {
        Start-Process -FilePath $UninsExe -Wait
    }
    Write-Host "CamBus uninstall completed." -ForegroundColor Green
    exit 0
}

# Portable ZIP cleanup path
Write-Host "Portable installation detected under $RootDir" -ForegroundColor Cyan

$X64Dll = Join-Path $RootDir "cambus_dshow_x64.dll"
$X86Dll = Join-Path $RootDir "cambus_dshow_x86.dll"

if (Test-Path $X64Dll) {
    Write-Host "Unregistering 64-bit DirectShow filter..." -ForegroundColor Cyan
    & "$env:SystemRoot\System32\regsvr32.exe" /u /s "`"$X64Dll`""
}
if ((Test-Path $X86Dll) -and (Test-Path "$env:SystemRoot\SysWOW64\regsvr32.exe")) {
    Write-Host "Unregistering 32-bit DirectShow filter..." -ForegroundColor Cyan
    & "$env:SystemRoot\SysWOW64\regsvr32.exe" /u /s "`"$X86Dll`""
}

$NetCfgScript = Join-Path $ScriptDir "setup-qos-and-firewall.ps1"
if (Test-Path $NetCfgScript) {
    if (Test-IsAdmin) {
        Write-Host "Removing CamBus Windows Firewall rules & qWave QoS policies..." -ForegroundColor Cyan
        & $NetCfgScript -Uninstall
    } else {
        Write-Warning "Not running as Administrator; skipping HKLM/firewall/QoS removal. Re-run elevated if you configured firewall/QoS."
    }
}

$UserDataDir = Join-Path $env:LOCALAPPDATA "CamBus"
$UpdatesDir  = Join-Path $UserDataDir "updates"
if (Test-Path $UpdatesDir) {
    Remove-Item -Path $UpdatesDir -Recurse -Force -ErrorAction SilentlyContinue
}

if (Test-Path $UserDataDir) {
    $shouldWipe = [bool]$WipeUserData
    if (-not $shouldWipe -and -not $Silent) {
        $reply = Read-Host "Also delete local CamBus identity, paired peers, consent, and logs at '$UserDataDir'? [y/N]"
        if ($reply -match "^[Yy]") {
            $shouldWipe = $true
        }
    }
    if ($shouldWipe) {
        Write-Host "Removing $UserDataDir ..." -ForegroundColor Cyan
        Remove-Item -Path $UserDataDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host "CamBus portable cleanup complete. You may now delete '$RootDir'." -ForegroundColor Green
