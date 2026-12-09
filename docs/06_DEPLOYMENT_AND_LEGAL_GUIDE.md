# CamBus Deployment, Signing, SmartScreen, and Legal Guide

This guide covers building, signing, distributing, testing in a clean Windows Sandbox, clearing SmartScreen / Defender false positives, and meeting legal/privacy compliance requirements for **CamBus**.

---

## 1. Release Packaging & Installation Layout

CamBus ships four core native/Rust binaries that work together side-by-side:

| Artifact | Purpose | CRT / Runtime Dependency |
|---|---|---|
| `cambus-server.exe` | Virtual camera host daemon (UDP/Noise decrypt -> D3D11VA decode -> `cambus-shm` writer + tray UI) | Static MSVC CRT (`/MT`), standard Win32/D3D11/MF system DLLs |
| `cambus-client.exe` | Physical webcam sender daemon (MF capture -> GPU H.264 encode -> CamBus-RTM UDP+FEC + panic hotkey) | Static MSVC CRT (`/MT`), standard Win32/D3D11/MF system DLLs |
| `cambus_dshow_x64.dll` | 64-bit DirectShow COM source filter (`CLSID_CamBusVideoSource`) for 64-bit apps (Chrome, OBS, Teams, Zoom x64) | Static MSVC CRT (`/MT`) — zero `VCRUNTIME140.dll` dependency |
| `cambus_dshow_x86.dll` | 32-bit DirectShow COM source filter for 32-bit apps via WOW6432Node | Static MSVC CRT (`/MT`) — zero `VCRUNTIME140.dll` dependency |

### Building & Staging a Release
Run from an elevated or standard PowerShell prompt:

```powershell
.\installer\build-release.ps1 -Version 0.1.0
```

What `build-release.ps1` does:
1. Builds `cambus_dshow_x64.dll` and `cambus_dshow_x86.dll` via `scripts\build-dshow.ps1 -Arch All`.
2. Builds `cambus-client.exe` and `cambus-server.exe` via `cargo build --release --workspace`.
3. Stages binaries side-by-side with `LICENSE`, `THIRD_PARTY_NOTICES.md`, `EULA.txt`, `PRIVACY.md`, `SECURITY.md`, `README.md`, `scripts\setup-qos-and-firewall.ps1`, and `docs\06_DEPLOYMENT_AND_LEGAL_GUIDE.md` into `dist\CamBus-<Version>-win64-staging\`.
4. Optionally Authenticode-signs all 4 binaries (and the compiled Setup EXE) if `-SignCertThumbprint` or `-SignPfxPath` is supplied.
5. Generates deterministic `SHA256SUMS.txt` inside the staging directory.
6. Always builds a clean portable ZIP: `dist\CamBus-<Version>-win64-portable.zip`.
7. Compiles `installer\CamBus.iss` via `ISCC.exe` into `dist\CamBus-<Version>-Setup-x64.exe` when Inno Setup 6 is installed.

### Installed Layout (`C:\Program Files\CamBus\`)
- `cambus-server.exe`, `cambus-client.exe`, `cambus_dshow_x64.dll`, `cambus_dshow_x86.dll` live side-by-side in `{commonpf}\CamBus` (`C:\Program Files\CamBus\`) so `cambus-server.exe` discovers the DLLs directly next to the executable without relying on `PATH` or dev build folders.
- Inno Setup enforces `PrivilegesRequired=admin` and locks `{app}`, `{app}\scripts`, and `{app}\docs` with `admins-full system-full users-readexec` ACLs so standard non-admin users cannot plant hijacked executables or COM DLLs.
- Inno Setup enforces `AppMutex=Local\CamBusClientSingleInstance,Local\CamBusServerSingleInstance` and `CloseApplications=yes` so upgrades and uninstalls cleanly stop active daemons/COM locks.
- HKLM COM registration runs for both 64-bit (`%SystemRoot%\System32\regsvr32.exe /s`) and 32-bit WOW6432Node (`%SystemRoot%\SysWOW64\regsvr32.exe /s`), and `setup-qos-and-firewall.ps1` is invoked via its full `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` path.
- `setup-qos-and-firewall.ps1` sets `HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\QoS\"Do not use NLA" = 1`, configures `ActiveStore` DSCP `34` (`AF41` / `AC_VI`), and adds inbound firewall rules (`UDP 47770`, `TCP 47771`, `UDP 47772`) scoped strictly to the `Private` network profile and exact installed binaries.
- Uninstall unregisters both COM DLLs, removes firewall/QoS entries, and prompts (or accepts `/WIPEUSERDATA`) to wipe `%LOCALAPPDATA%\CamBus\`.

---

## 2. Authenticode Code Signing (OV, EV, and Trusted Signing)

Unsigned Windows executables and COM DLLs trigger Windows Defender SmartScreen warnings and elevated AV heuristics. Before public distribution:

### Signing Options
1. **Azure Trusted Signing / EV Code Signing Certificate (Recommended):**
   - Provides the fastest path to SmartScreen reputation and satisfies enterprise Application Control / AppLocker / WDAC policies.
   - Hardware token / HSM EV certs can be passed via certificate store SHA-1 thumbprint:
     ```powershell
     .\installer\build-release.ps1 -Version 0.1.0 -SignCertThumbprint "<THUMBPRINT>"
     ```
2. **OV Code Signing Certificate (`.pfx` or store):**
   ```powershell
   .\installer\build-release.ps1 -Version 0.1.0 -SignPfxPath "C:\certs\cambus.pfx" -SignPfxPassword "<PASS>"
   ```
3. **Internal / Enterprise Self-Signed CA (Lab / Org Deployment):**
   - Create a code-signing cert, sign via `build-release.ps1`, and deploy the root CA public certificate to `LocalMachine\Root` and `LocalMachine\TrustedPublisher` via GPO/MDM.

### Signing Rules
- Always sign **all four binaries** (`cambus-client.exe`, `cambus-server.exe`, `cambus_dshow_x64.dll`, `cambus_dshow_x86.dll`) **before** `SHA256SUMS.txt` and Inno Setup compilation, then sign `CamBus-<Version>-Setup-x64.exe` (and enable `/DSignToolName=...` in `ISCC.exe` so the Inno Setup uninstaller stub is also signed via `SignedUninstaller=yes`).
- Always use SHA-256 file digest (`/fd SHA256`) and RFC 3161 SHA-256 timestamping (`/tr http://timestamp.digicert.com /td SHA256`) so signatures remain valid after certificate expiration.
- Verify every signed binary:
  ```powershell
  signtool.exe verify /pa /v .\dist\CamBus-0.1.0-Setup-x64.exe
  Get-AuthenticodeSignature .\dist\CamBus-0.1.0-win64-staging\cambus-server.exe
  ```

---

## 3. Windows Defender SmartScreen Warming

Even legitimately signed binaries (especially with a new OV certificate) can display *"Windows protected your PC"* until Microsoft's cloud reputation service observes clean downloads and installs:

1. **Minimize Churn on Release Artifacts:** Publish signed release binaries with a stable version and publisher identity rather than pushing frequent unsigned rebuilds under identical filenames.
2. **Consistent Publisher Subject & Cert Continuity:** Keep the exact same certificate `Subject` (`CN=...`) across certificate renewals so reputation carries forward where supported.
3. **Sign Both Inner Payloads and Outer Installer:** SmartScreen evaluates the outer installer (`CamBus-*-Setup-x64.exe`), the inner executables, and the COM DLLs loaded by third-party browsers (`chrome.exe`, `msedge.exe`, `zoom.exe`).
4. **Pre-Submit Before Public Announcement:** Submit the final signed `CamBus-<Version>-Setup-x64.exe` and core binaries to Microsoft Security Intelligence (Section 4) before announcing the release to users.

---

## 4. Microsoft Defender Security Intelligence (WDSI) Submission

If Windows Defender or a third-party AV flags a false positive (or proactively prior to release):

1. **Verify Build Cleanliness Locally First:**
   - Confirm hashes match `SHA256SUMS.txt`.
   - Confirm `dumpbin /DEPENDENTS` on all 4 binaries shows only standard Windows OS DLLs (no unexpected runtime DLLs).
2. **Submit via Microsoft WDSI Portal:**
   - Open `https://www.microsoft.com/en-us/wdsi/filesubmission`.
   - Sign in with an organizational/developer account and select **Software developer**.
   - Upload the signed installer (`CamBus-<Version>-Setup-x64.exe`) and, if flagged individually, `cambus_dshow_x64.dll`, `cambus_dshow_x86.dll`, `cambus-client.exe`, or `cambus-server.exe`.
   - Choose **"Incorrectly detected as malware / false positive"** (or pre-release submission), specify the exact Defender detection name (if any), and describe CamBus concisely: *"Open-source local-network virtual webcam bridge (MIT licensed); DirectShow COM source filter + Media Foundation H.264 RTP/FEC transport."*
3. **Validate Updated Signatures on Test Machines:**
   ```powershell
   & "$env:ProgramFiles\Windows Defender\MpCmdRun.exe" -SignatureUpdate
   & "$env:ProgramFiles\Windows Defender\MpCmdRun.exe" -Scan -ScanType 3 -File "D:\Projects\CamBus\dist\CamBus-0.1.0-win64-staging"
   ```

---

## 5. Clean Windows Sandbox Testing (`.wsb`)

Before shipping a release, validate the staged/installer package in an **isolated, clean Windows 10/11 Sandbox** with no Visual C++ Redistributable, Rust toolchain, or dev directories present.

### Sample `CamBus-Test.wsb` Configuration
Save as `CamBus-Test.wsb` (update `<HostFolder>` to your `dist` path) and double-click to launch:

```xml
<Configuration>
  <VGpu>Enable</VGpu>
  <Networking>Enable</Networking>
  <MappedFolders>
    <MappedFolder>
      <HostFolder>C:\Path\To\CamBus\dist</HostFolder>
      <SandboxFolder>C:\Users\WDAGUtilityAccount\Desktop\CamBusDist</SandboxFolder>
      <ReadOnly>true</ReadOnly>
    </MappedFolder>
  </MappedFolders>
</Configuration>
```

### Clean-Machine Verification Checklist (Inside Sandbox)
1. **Verify Static CRT (Zero VC++ Redist Dependency) & Exploit Mitigations:**
   - Run `cambus-server.exe --help` and `cambus-client.exe --help` immediately in Sandbox without installing any VC++ Redistributable. Neither should fail with `VCRUNTIME140.dll was not found`.
   - On a build host with MSVC tools, verify ASLR, DEP, High-Entropy VA (x64), and Control Flow Guard (`/GUARD:CF`) on all 4 binaries:
     ```powershell
     foreach ($bin in @("cambus-client.exe", "cambus-server.exe", "cambus_dshow_x64.dll", "cambus_dshow_x86.dll")) {
         dumpbin.exe /HEADERS ".\dist\CamBus-0.1.0-win64-staging\$bin" | Select-String -Pattern "DLL characteristics|Dynamic base|High Entropy VA|NX compatible|Guard"
     }
     ```
     Confirm `Dynamic base` (ASLR), `NX compatible` (DEP), `Guard` (CFG), and `High Entropy VA` (on x64 binaries) appear under `DLL characteristics`, and `dumpbin /DEPENDENTS` shows zero `VCRUNTIME140.dll` dependency.
2. **Install, Admin ACLs & Path With Spaces:**
   - Run `CamBus-0.1.0-Setup-x64.exe` (installs to `C:\Program Files\CamBus\`) or extract the portable ZIP into `C:\Program Files\CamBus Test Dir\`.
   - Verify non-admin users cannot write to `C:\Program Files\CamBus` (`icacls "C:\Program Files\CamBus"` shows `Users:(RX)` / `Administrators:(F)` / `SYSTEM:(F)`).
3. **DirectShow Detection, HKLM Registration & Private Firewall Scoping:**
   ```powershell
   cd "C:\Program Files\CamBus"
   .\cambus-server.exe --check-dshow
   Get-NetFirewallRule -Group CamBus | Format-Table Name, Profile, Enabled, Action
   ```
   Confirm `x64_dll` and `x86_dll` resolve to `C:\Program Files\CamBus\cambus_dshow_x64.dll` / `x86.dll` (`hklm=true` for both), and all `CamBus` firewall rules report `Profile = Private` (never `Public`).
4. **First-Run Informed Consent Gate:**
   - Launch `cambus-client.exe --no-tray` or `cambus-server.exe --no-tray` without prior consent; verify it refuses silent capture/streaming until consent is accepted (`%LOCALAPPDATA%\CamBus\consent.json` or `--accept-terms`).
5. **Single-Instance Mutex Check:**
   - Start one `cambus-server.exe`, then try launching a second instance; verify the second instance exits cleanly with a user-facing single-instance message (`Local\CamBusServerSingleInstance`).
6. **Loopback Smoke & Diagnostics:**
   - Test `cambus-server.exe --diagnostics` and `--unpair-all`.
   - Test synthetic streaming with `cambus-client.exe --synthetic --accept-terms --auto-accept-pairing --server 127.0.0.1`.
7. **Clean Uninstall Verification:**
   - Run Uninstall from Windows Settings / Control Panel, choose **Yes** on the optional `%LOCALAPPDATA%\CamBus` wipe prompt (or test `/VERYSILENT /WIPEUSERDATA`), and verify:
     - `C:\Program Files\CamBus\` is removed.
     - HKLM DirectShow CLSID keys (`{6D4B8C1E-9A2F-4E3D-8B7C-1F5A2E9C4D01}`) are removed in both 64-bit and `WOW6432Node`.
     - `Get-NetFirewallRule -Group CamBus` returns empty.
     - `%LOCALAPPDATA%\CamBus\` is deleted when wiped.

---

## 6. Legal, Licensing & Privacy Compliance Summary

- **Open-Source License (`LICENSE` & `THIRD_PARTY_NOTICES.md`):**
  - All 7 first-party CamBus crates are **MIT** licensed.
  - Audited all **166** packages in `Cargo.lock` (**159** third-party crates): **0 GPL, AGPL, or SSPL** dependencies. Dual/tri-licensed `r-efi` (`MIT OR Apache-2.0 OR LGPL-2.1-or-later`) and `memchr` (`Unlicense OR MIT`) are used under permissive MIT/Apache-2.0 terms.
  - Native DirectShow DLLs link strictly to standard Windows SDK libraries with static `/MT` CRT.
- **Privacy & Zero-Telemetry (`PRIVACY.md`):**
  - Strictly local-link transport; zero cloud relays, zero analytics, zero phone-home telemetry.
  - Keys and trusted peer lists are sealed per-user with Windows DPAPI (`CryptProtectData`).
- **Camera Consent & Wiretapping Compliance (`EULA.txt` & `PRIVACY.md`):**
  - Explicit first-run consent gate (`consent.json`), mutual 6-digit `Noise_IK` SAS pairing, non-bypassable red active-camera tray indicator, `Ctrl+Alt+Backspace` panic kill switch, and video-only transport (no microphone audio).
  - Operators remain legally responsible for compliance with local/regional two-party or all-party consent, workplace monitoring, and privacy laws.
