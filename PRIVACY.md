# CamBus Privacy Policy & Local-Only Guarantee

**Effective Version:** 0.1.0  
**Scope:** `cambus-client.exe`, `cambus-server.exe`, `cambus_dshow_x64.dll`, `cambus_dshow_x86.dll`, and associated helper scripts.

---

## 1. Local-Only, Zero-Cloud Guarantee

CamBus is engineered as a **100% local, zero-cloud** device-to-device camera bridge:

- **No Cloud Servers or Relays:** CamBus does not connect to any external internet server, signaling server, STUN/TURN relay, license check server, or update check endpoint.
- **No Telemetry or Analytics:** CamBus collects **zero** usage metrics, hardware fingerprints for external tracking, crash dumps sent over the network, or behavioral analytics.
- **Local-Link Transport Only:** All discovery beacons (`UDP:47770`), encrypted control messages (`TCP:47771`), and encrypted video packets (`UDP:47772`) travel strictly between your paired Client and Server over your local Ethernet cable, LAN subnet, or local Wi-Fi Direct P2P link.

---

## 2. Camera Consent & Anti-Covert-Capture Protections

CamBus is designed for transparent, user-consented webcam sharing between your own Windows 10 PCs:

1. **First-Run Informed Consent Gate:** Both `cambus-client.exe` and `cambus-server.exe` require explicit acceptance of the EULA and Privacy Policy before running (`%LOCALAPPDATA%\CamBus\consent.json`, or explicit `--accept-terms` for scripted headless CLI use).
2. **Explicit Mutual Pairing (6-Digit SAS PIN):** Unknown devices cannot silently view or wake your webcam. First-time connection requires mutual confirmation of a 6-digit Short Authentication String (SAS) derived from the `Noise_IK` handshake, unless an operator explicitly passes `--auto-accept-pairing` for local automated testing.
3. **Demand-Driven Capture (Sleep When Unused):** The Client keeps the physical webcam **closed** whenever no application on the Server has opened the virtual camera pin. Physical camera capture begins only on explicit consumer demand and closes automatically when all consumer apps release the camera.
4. **Non-Bypassable Active Indicator & Panic Kill Switch:** Whenever the Client's physical webcam is open, the Windows system tray displays an active red live indicator (and, by default, a corner live badge). Pressing **`Ctrl+Alt+Backspace`** or choosing **Panic Kill** in the tray immediately terminates capture and cuts the stream.
5. **Video-Only Pipeline:** CamBus captures and transports video frames (`NV12`/`YUY2`/`MJPEG` -> `H.264`). It does not capture, encode, or stream microphone audio.

---

## 3. Notice on Wiretapping & Two-Party / All-Party Consent Laws

Depending on your jurisdiction, recording, transmitting, or monitoring people via a camera—even over a private local network—may be governed by privacy, workplace monitoring, or wiretapping/eavesdropping laws (including **two-party or all-party consent** statutes, GDPR, or CCPA/CPRA).

- You must only use CamBus on hardware you own or are explicitly authorized to operate.
- You must notify and obtain consent from any individuals within camera view whenever required by law or organizational policy.
- Do not obscure, disable, or tamper with CamBus's active camera indicators or pairing prompts.

---

## 4. Data Stored Locally on Your PC

CamBus stores only minimal operational state inside your Windows user profile (`%LOCALAPPDATA%\CamBus\`):

| File / Location | Purpose | Protection | Transmitted Externally? |
|---|---|---|---|
| `%LOCALAPPDATA%\CamBus\identity.dpapi` | Local Ed25519 / X25519 node keys & device ID | Encrypted via Windows DPAPI (`CryptProtectData`) to your Windows user account | **Never** (only public keys are shared with paired peers) |
| `%LOCALAPPDATA%\CamBus\peers.dpapi` | Pinned trusted peer public keys & pairing timestamps | Encrypted via Windows DPAPI (`CryptProtectData`) | **Never** |
| `%LOCALAPPDATA%\CamBus\consent.json` | Timestamp & version of your local EULA/Privacy acceptance | Local JSON file | **Never** |
| `%LOCALAPPDATA%\CamBus\logs\audit.log` | Local pairing, consent, and connection audit trail | Local rotating log | **Never** |
| `%LOCALAPPDATA%\CamBus\logs\*.log` | Rotating diagnostic logs (`5 MB x 3`) & panic logs | Local rotating log | **Never** |
| Win32 Shared Memory (`CamBusShm_*`) | Ephemeral triple-buffered NV12 video frames on Server | Volatile RAM only; overwritten on new frames & freed on exit | **Local IPC only** (to DirectShow apps like Chrome/Zoom/Teams) |

---

## 5. Revoking Trust & Deleting Your Data

You retain full control over all locally stored keys and logs:

- **Revoke All Paired Devices:** Run `cambus-client.exe --unpair-all` or `cambus-server.exe --unpair-all` (or use the tray menu) to immediately clear `peers.dpapi` and terminate trust with all peers.
- **Complete Data Wipe:** Deleting `%LOCALAPPDATA%\CamBus\`—or selecting the optional user-data wipe option during uninstallation—permanently removes your cryptographic identity, trusted peers, consent record, and logs.
