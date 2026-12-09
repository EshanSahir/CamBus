# CamBus Security Policy & Threat Model

## 1. Supported Versions

| Component | Version | Status |
|---|---|---|
| `cambus-client.exe` / `cambus-server.exe` | `0.1.0` | Active |
| `cambus_dshow_x64.dll` / `cambus_dshow_x86.dll` | `0.1.0` | Active |

---

## 2. Cryptographic Architecture & Threat Model

CamBus is designed to protect webcam video and camera-control commands across untrusted or shared local networks (LAN, Wi-Fi, Wi-Fi Direct, and Direct Gigabit Ethernet).

### 2.1 Control Plane (`TCP:47771`) & Discovery (`UDP:47770`)
- **Outer Transport Encryption + Channel Binding:** TLS 1.3 via `rustls` (using the `ring` cryptographic provider) with ephemeral self-signed Ed25519 X.509 v3 certificates bound to the node's identity. The TLS 1.3 peer certificate SHA-256 (`tls-server-end-point` channel binding) is mixed into the `Noise_IK` handshake prologue so an active outer-TLS MitM is cryptographically defeated even before Noise static-key verification completes.
- **Inner Mutual Authentication (`Noise_IK_25519_ChaChaPoly_SHA256`):** Implemented with `snow`, providing mutual X25519 static-key authentication, forward secrecy via ephemeral keys, transcript binding, and zeroization of ephemeral handshake secrets (`Zeroize` / `ZeroizeOnDrop`).
- **First-Use Pairing (TOFU + 6-Digit SAS):** On initial pairing, both nodes derive a 6-digit Short Authentication String (`HMAC-SHA256(handshake_hash, "CamBus-SAS") % 1_000_000`) for out-of-band human verification. Unknown peers cannot stream or wake the camera without explicit user confirmation.
- **Discovery Freshness & Display-Name Sanitization:** Local `UDP:47770` signed discovery beacons enforce a bounded timestamp freshness window (`<= 30s` skew) to reject replayed beacons, and strip ASCII control characters / ANSI escape sequences (capped at `<= 64` bytes) from `display_name` and `PairingMsg` fields before display or logging.
- **Credential Persistence:** Node identities (`Ed25519` + `X25519`) and pinned peers (`peers.dpapi`) are sealed at rest using Windows DPAPI (`CryptProtectData` with `CRYPTPROTECT_UI_FORBIDDEN` and `CamBus-DPAPI-v1` entropy).

### 2.2 Media Plane (`UDP:47772`, `CamBus-RTM`)
- **Packet AEAD:** Every media and `GF(2^8)` FEC parity shard is encrypted and authenticated with **ChaCha20-Poly1305** (`16`-byte authentication tag).
- **Authenticated Header (AAD):** The `28`-byte `RtmHeader` (magic, version/flags, codec, `frame_id`, `slice_idx`, `data_count`, `fec_count`, dimensions, `pts_us`) is bound as AEAD Associated Authenticated Data (AAD), preventing unauthenticated header tampering.
- **Salted Nonces, Exhaustion Guard & Automatic Key Rotation:** Separate `ClientToServer` and `ServerToClient` 256-bit keys and per-session `session_salt` values are derived via `HKDF-SHA256` from the Noise handshake hash and `key_epoch`. Per-packet 96-bit nonces combine `(session_salt, direction, frame_id, slice_idx)` with a monotonic `frame_id` exhaustion guard (`NonceExhausted`) prior to `u32::MAX` wrap, automatic periodic media key rotation (`10 min` or `2^20` frames), and `ZeroizeOnDrop` on key structs so a `(key, nonce)` pair never repeats.
- **Anti-Replay Window:** `ReplayWindow` rejects duplicate `(frame_id, slice_idx)` packets and stale packets lagging more than `64` frames behind the highest completed frame—**only recording state after AEAD verification succeeds** so forged unauthenticated packets cannot desynchronize the replay window.

### 2.3 Host Hardening, Abuse Prevention & Memory-Safety Protections
- **DLL-Hijacking Immunity:** Both `cambus-client.exe` and `cambus-server.exe` call `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` and `SetDllDirectoryW("")` at startup, and invoke Windows tools (`regsvr32.exe`, `powershell.exe`) strictly via full `System32` / `SysWOW64` paths rather than bare command names. `cambus_dshow_x64/x86.dll` never loads external DLLs from the current working directory.
- **Binary Exploit Mitigations & Admin-Protected Install Path:** All four binaries are compiled with ASLR (`/DYNAMICBASE`), 64-bit High-Entropy VA (`/HIGHENTROPYVA`), DEP (`/NXCOMPAT`), Control Flow Guard (`/GUARD:CF`), C++ `/GS` + `/SDL`, and static MSVC CRT (`/MT` / `+crt-static`). The Inno Setup installer requires elevation (`PrivilegesRequired=admin`) and installs exclusively to `C:\Program Files\CamBus` (`{commonpf}\CamBus`), preventing non-admin users from planting hijacked binaries or COM DLLs.
- **SHM DACL & Anti-Squatting:** `cambus-shm` creates `Local\CamBusRing` and wake events with a restrictive Win32 `SECURITY_ATTRIBUTES` DACL (`SYSTEM`, `Administrators`, and `Owner` only, blocking low-integrity writes) and verifies the existing object's owner SID (`GetSecurityInfo`) on `ERROR_ALREADY_EXISTS` (`UntrustedMappingOwner`). `cambus_dshow_x64/x86.dll` likewise verifies the SHM owner SID before mapping frames.
- **Symlink-Safe Local Storage & Private Firewall Scoping:** Writes to `%LOCALAPPDATA%\CamBus\` (`consent.json`, `audit.log`, `logs\`) refuse reparse-point/symlink traversal, and `setup-qos-and-firewall.ps1` scopes inbound firewall rules (`UDP 47770`, `TCP 47771`, `UDP 47772`) strictly to the **`Private`** network profile.
- **Pairing Brute-Force Protection:** Failed `Noise_IK` / SAS pairing attempts trigger per-IP rate limiting, exponential backoff, and temporary lockout.
- **Strict Pre-Allocation Bounds:**
  - Control framing enforces strict maximum frame sizes (`<= 64 KiB`) and handshake/read timeouts (`5s`) before buffer allocation.
  - `CamBus-RTM` headers bound `data_count` (`1..=8192`), `fec_count` (`<= 2048`), dimensions (`16..=4096`, even for NV12), and assembled frame size (`<= 8 MiB`) before allocating buffers.
  - `cambus-shm` (`cambus_shm_abi.h`) and `cambus_dshow_x64/x86.dll` perform overflow-checked bounds validation against `mapped_size` before copying pixels so malformed shared-memory metadata cannot crash consumer apps.
  - Memory-unsafe media/COM FFI is isolated strictly inside `cambus-media`, `cambus-shm`, `cambus-net` Win32 wrappers, and `native/cambus_dshow`.

### 2.4 Out-of-Scope / Residual Risks
- **Compromised Local Windows Account or Administrator:** Any process running as the same local user or `SYSTEM` can access DPAPI keys, local shared memory (`CamBusShm_*`), or physical webcam devices directly.
- **Local Virtual Camera IPC:** Decoded frames in Server shared memory are intentionally readable by local Windows desktop applications (e.g., Chrome, Discord, Zoom, Teams) via `cambus_dshow_x64/x86.dll`.
- **Network Metadata / Traffic Analysis:** UDP discovery beacons (`UDP:47770`) advertise node display name and public key metadata on the local subnet so peers can discover one another; packet timing and sizes remain observable on the local network segment.

---

## 3. Antivirus & Windows SmartScreen False-Positive Transparency

Because CamBus is a newly compiled Windows system utility that combines:
1. Dual-architecture (`x64` / `x86`) in-process DirectShow COM DLLs (`cambus_dshow_*.dll`),
2. Direct Media Foundation webcam capture + global keyboard panic hotkey (`Ctrl+Alt+Backspace`),
3. Low-level UDP/TCP networking + Windows QoS/Firewall configuration, and
4. Windows DPAPI cryptographic key storage,

unsigned or newly signed builds may occasionally trigger heuristic warnings in Windows Defender SmartScreen or third-party antivirus engines (such as generic `Win32/Wacatac` or `Gen:Variant` detections) before binary reputation is established.

### How Users and Administrators Can Verify Authenticity
1. **Check SHA-256 Checksums:** Verify every staged/installed binary against the release `SHA256SUMS.txt` (`Get-FileHash -Algorithm SHA256 <file>`).
2. **Verify Authenticode Signature (for signed releases):** Run `Get-AuthenticodeSignature <file>` or `signtool verify /pa <file>`.
3. **Inspect Dependencies:** Official `cambus_dshow_x64.dll` and `cambus_dshow_x86.dll` use static CRT (`/MT`) and depend only on standard Windows system DLLs (`KERNEL32.dll`, `USER32.dll`, `ADVAPI32.dll`, `ole32.dll`, `OLEAUT32.dll`), with zero bundled third-party DLLs.
4. **Build from Source:** Every component can be rebuilt deterministically from this repository using `scripts\build-dshow.ps1`, `cargo build --release --workspace`, and `installer\build-release.ps1`.

See [docs/06_DEPLOYMENT_AND_LEGAL_GUIDE.md](docs/06_DEPLOYMENT_AND_LEGAL_GUIDE.md) for Microsoft Defender Security Intelligence submission and SmartScreen reputation warming procedures.

---

## 4. Reporting a Security Vulnerability

If you discover a security vulnerability in CamBus (for example, a cryptographic flaw, authentication bypass, memory corruption in `cambus_dshow` / `cambus-shm`, or privilege escalation in the installer/scripts):

1. **Do NOT open a public issue with exploit details** before maintainers have had a chance to investigate and patch the flaw.
2. **Include in your report:**
   - Affected component and version (e.g., `cambus-proto 0.1.0`, `cambus_dshow_x64.dll`).
   - Clear reproduction steps or a minimal proof-of-concept.
   - Impact assessment (e.g., remote crash, auth bypass, local EoP).
   - Output of `cambus-client.exe --diagnostics` or `cambus-server.exe --diagnostics` (with no secret keys).
3. **Contact:** Report privately via the repository's Private Vulnerability Reporting / Security Advisories channel (or directly to the project security maintainers listed in the release repository).
4. **Target Response Timeline:** Maintainers aim to acknowledge reports within **72 hours** and coordinate disclosure alongside a patched release and updated `SHA256SUMS.txt`.
