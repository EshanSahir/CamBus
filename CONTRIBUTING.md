# Contributing to CamBus

## Prerequisites (Windows 10 / 11 x64)
- **Rust** (`stable-x86_64-pc-windows-msvc`)
- **Visual Studio Build Tools** (C++ x64/x86 tools + Windows 10/11 SDK)
- **Inno Setup 6** (optional, only if building the `.exe` setup installer)

## Building & Testing Locally

1. Build the x64 & x86 DirectShow virtual camera DLLs and run native smoke tests:
   ```powershell
   .\scripts\build-dshow.ps1
   .\native\cambus_dshow\build\dshow_smoke_test_x64.exe
   .\native\cambus_dshow\build\dshow_smoke_test_x86.exe
   ```

2. Run the full Rust workspace test suite:
   ```powershell
   cargo test --workspace --locked
   ```

3. Run the release loopback benchmark (720p30 & 1080p30 under 5% packet loss + bursts):
   ```powershell
   .\scripts\bench-loopback.ps1 -Frames 150
   ```

4. Stage a full release package (portable ZIP + Inno Setup installer + `SHA256SUMS.txt`):
   ```powershell
   .\installer\build-release.ps1 -Version 0.1.0
   ```

## Security & Code Quality Expectations
- Never introduce GPL/AGPL/SSPL dependencies (run `cargo metadata --locked` to verify).
- Keep all native binaries compiled with `/MT` (static CRT), `/GS`, `/guard:cf`, `/DYNAMICBASE`, `/NXCOMPAT`, and `/HIGHENTROPYVA` (x64).
- Report security issues privately per [SECURITY.md](SECURITY.md).
