[CmdletBinding()]
param(
    [int]$Frames = 150,
    [int]$Seconds = 0,
    [double]$LossPct = 5.0,
    [int]$BurstLen = 3,
    [double]$MaxP95Ms720p = 20.0,
    [double]$MaxP95Ms1080p = 40.0,
    [switch]$Capture,
    [switch]$Software
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $RepoRoot

try {
    Write-Host "Building e2e_loopback in release mode..." -ForegroundColor Cyan
    cargo build --release -p e2e_loopback
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release -p e2e_loopback failed"
    }

    $Resolutions = @(
        @{ Width = 1280; Height = 720; Fps = 30; BitrateKbps = 4000; MaxP95 = $MaxP95Ms720p },
        @{ Width = 1920; Height = 1080; Fps = 30; BitrateKbps = 6500; MaxP95 = $MaxP95Ms1080p }
    )

    foreach ($r in $Resolutions) {
        $argsList = @(
            "run", "--release", "-p", "e2e_loopback", "--",
            "--width", $r.Width,
            "--height", $r.Height,
            "--fps", $r.Fps,
            "--bitrate-kbps", $r.BitrateKbps,
            "--loss-pct", $LossPct,
            "--burst", $BurstLen,
            "--max-p95-ms", $r.MaxP95
        )
        if ($Seconds -gt 0) {
            $argsList += @("--seconds", $Seconds)
        } else {
            $argsList += @("--frames", $Frames)
        }
        if ($Capture) { $argsList += "--capture" }
        if ($Software) { $argsList += "--software" }

        Write-Host "`nRunning benchmark: $($r.Width)x$($r.Height)@$($r.Fps) (loss=${LossPct}%, burst=${BurstLen}, p95_limit=$($r.MaxP95)ms)..." -ForegroundColor Yellow
        & cargo @argsList
        if ($LASTEXITCODE -ne 0) {
            throw "Benchmark failed for $($r.Width)x$($r.Height)@$($r.Fps)"
        }
    }

    Write-Host "`nAll loopback benchmarks passed!" -ForegroundColor Green
}
finally {
    Pop-Location
}
