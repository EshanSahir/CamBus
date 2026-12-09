# Wire Protocol (`CamBus-RTM`), Cryptography & Tri-Plane Networking Spec

## 1. Dual-Channel Transport Design

| Channel | Protocol | Port | Purpose |
| :--- | :--- | :--- | :--- |
| **Discovery** | UDP Multicast/Broadcast | `UDP:47770` | Lightweight signed beacon (`device_id`, `display_name`, `ed25519_pub_prefix`, `control_port`). |
| **Control** | TCP + `TCP_NODELAY` + TLS 1.3 (`Noise_IK` auth) | `TCP:47771` | Pairing, capability list exchange, `CMD_WAKE`/`CMD_SLEEP`, `CMD_SET_FORMAT`, `KSPROPERTY` get/set, `PLI` loss indicator, telemetry (`200 ms`). |
| **Media** | Raw Bound UDP + `CamBus-RTM` + ChaCha20-Poly1305 | `UDP:47772` | Encrypted video slices + systematic FEC parity packets + `qWave` `AC_VI` QoS marking. |

---

## 2. `CamBus-RTM` Binary Packet Layout (MTU-Safe `<= 1180` Bytes)

Every UDP packet fits well within standard 1500-byte Ethernet / 1280-byte IPv6 / PPPoE / VPN MTUs without IP fragmentation:

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|   Magic (0xCB, 0x52)          | Ver(1)| Flags |  Codec/Fmt    |  4 B
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                         frame_id (u32)                        |  4 B
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         slice_idx (u16)       |        data_count (u16)       |  4 B
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|        fec_count (u16)        |         width (u16)           |  4 B
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         height (u16)          |        reserved (u16)         |  4 B
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      pts_us (u64, big-endian)                 |  8 B
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|              AEAD Nonce / Counter (derived: frame_id, idx)    |
|           Encrypted Payload (<= 1120 B) + 16B Poly1305 Tag    |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- **Flags byte:**
  - `0x01` = `FLAG_KEYFRAME` (IDR + inline `SPS/PPS`)
  - `0x02` = `FLAG_FEC_PARITY` (packet is an RS/XOR parity shard for `[slice_idx .. slice_idx + group_k)`)
  - `0x04` = `FLAG_CONFIG_CHANGE` (resolution/SPS changed)
- **Header Authentication (AAD):** The 28-byte clear header is passed as **Associated Authenticated Data (AAD)** to `ChaCha20-Poly1305` so forged packet headers/frame IDs fail authentication immediately before touching FEC/decoder buffers!
- **Replay Protection:** Server rejects any packet with `frame_id + 64 < highest_completed_frame_id` or duplicate `(frame_id, slice_idx)`.

---

## 3. Systematic FEC & Strict 1-Frame Eviction Algorithm

### Encoder / Packetizer (Client)
- Split compressed frame (`N` bytes) into `data_count = ceil(N / 1120)` data shards.
- Group size `K` (adaptive: `0` parity on GbE, `2` parity per `8` shards on normal Wi-Fi, up to `2` per `4` shards on lossy Wi-Fi) using systematic **Reed-Solomon over GF(2^8)** (fast SIMD XOR/table multiply; recovers any `<= P` dropped packets per block, not just 1!).
- Pacing: Space multi-packet bursts by `50–150 µs` micro-pacing when `data_count > 10` so bursty keyframes never overflow small Wi-Fi AP TX queues.

### Receiver Eviction State Machine (Server)
Maintains at most **two** slots in memory (`current_assembling`, `latest_assembling`):
1. If packet arrives for `frame_id <= last_decoded_frame_id`: **Drop immediately** (late packet).
2. If packet arrives for `frame_id > current_frame_id` while `current` is still incomplete:
   - Allocate into `latest_assembling`; keep `current` only for at most **4 ms** grace window in case its last parity shard is in flight.
   - The instant `latest` completes (either all data shards arrive OR `received_data + received_parity >= data_count` → RS reconstructs missing shards in `<10 µs`), evict/discard `current` unconditionally and submit `latest` to `D3D11VA` decoder!
3. **Recovery Without Stalls:**
   - If a frame is evicted incomplete and `current_frame_id` drops:
     - If Intra-Refresh (GDR) is active AND frame was only a P-frame drop with minor area impact? **Wait — H.264 corruption from dropped reference P-frames looks terrible!** Therefore, on **any** incomplete frame drop, Server immediately sends `CMD_PLI(frame_id)` over the Control TCP socket, and Client forces `CODECAPI_AVEncVideoForceKeyFrame = TRUE` on the very next frame (~16–33 ms recovery)!

---

## 4. Cryptography & Trust Model (`Noise_IK` + Windows DPAPI)
1. **Identity Generation:** First launch generates an Ed25519 + X25519 keypair sealed via Windows **`CryptProtectData` (DPAPI)** per user/service.
2. **Pairing Ceremony (First Connect Only):**
   - Client displays a **6-digit SAS PIN** (derived from `HMAC(shared_secret, "CamBus-SAS")`) or QR code; user confirms on Server.
   - Both nodes pin each other's public keys; future auto-connects verify mutual cryptographic signatures silently.
3. **Ephemeral Media Keys:** Every session derives fresh `client_to_server_key` + `server_to_client_key` via HKDF, rotated every `10 minutes` or `2^24` packets.
4. **Hardware Privacy & Panic Hotkey:**
   - Client tray icon turns **solid red** + optional translucent corner badge (`"CAM LIVE -> Server"`) whenever `KSSTATE_RUN` is active.
   - Global hotkey (`RegisterHotKey`: `Ctrl + Alt + Backspace`) immediately sends `CMD_KILL` + closes `IMFMediaSource`.

---

## 5. Solving Windows 10 `qWave` DSCP Stripping & Wi-Fi Direct Concurrency

### 1. Making `qWave` (`AC_VI`) Actually Work on Non-Domain Windows 10
Because Windows 10 strips `QOSAddSocketToFlow` / `IP_TOS` DSCP values to `0` on workgroup/non-domain PCs:
- `setup-signing-and-qos.ps1` (run once during install) configures:
  1. Registry: `HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\QoS` → DWORD **`Do not use NLA` = `1`**
  2. ActiveStore / Local Policy: `New-NetQoSPolicy -Name "CamBus-Media" -AppPathNameMatchCondition "cambus-client.exe" -IPProtocolMatchCondition UDP -DSCPAction 34 -PolicyStore ActiveStore` (`DSCP 34` / `AF41` → maps to Wi-Fi WMM **`AC_VI`** Video Queue).
- At runtime in `cambus-net`, **explicitly `bind()` the UDP socket BEFORE calling `QOSCreateHandle` + `QOSAddSocketToFlow(..., QOSTrafficTypeAudioVideo)`** (avoids `ERROR_NOT_FOUND` on unbound sockets).

### 2. Tri-Plane Link Selection & Safe Wi-Fi Direct
1. **Plane 1 — Direct Gigabit Ethernet (`fe80::` / `169.254.x.x`):**
   - Enumerates `GetAdaptersAddresses`; if a wired `IF_TYPE_ETHERNET_CSMACD` interface is `IfOperStatusUp` with link-local IPv6 or `169.254.x.x` peer reachable on `47770/47771`, locks onto Ethernet immediately (`0%` FEC overhead, up to `25 Mbps`).
2. **Plane 2 — Standard Wi-Fi / LAN (`UDP:47770` + mDNS):**
   - If both laptops sit on the same `5 GHz` Wi-Fi router without AP isolation (`RTT < 15 ms`), uses LAN immediately so existing Internet stays 100% undisturbed.
3. **Plane 3 — Headless Windows 10 Wi-Fi Direct (`WiFiDirectAdvertisementPublisher`):**
   - Triggered when LAN fails (e.g., public/campus Wi-Fi AP Isolation or no router) **AND** only after probing adapter concurrency (`WlanQueryInterface` / `netsh wlan show wirelesscapabilities`):
     - Uses `DeviceInformation.Pairing.Custom.TryRegisterForAllInboundPairingRequests(DevicePairingKinds.ConfirmOnly | ProvidePin)` so **zero OS PIN popups** block connection.
     - Sets `GroupOwnerIntent = 15` on the AC-powered laptop and prefers the same channel/band as active `STA` Wi-Fi if single-channel concurrent (preventing MCC 50 ms channel-switch stalls).
     - If the hardware radio does **not** support concurrent `STA + P2P` (would drop Zoom/Discord internet!), warns user cleanly and offers one-click Direct Ethernet cable or USB-tether fallback instead of silently breaking their call!

### 3. OS Power & Thread Guardrails During Streaming
- Call `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)` while `KSSTATE_RUN` is active.
- Disable Windows 10 background throttling via `SetProcessInformation(ProcessPowerThrottling)` (`PROCESS_POWER_THROTTLING_EXECUTION_SPEED = 0`).
- Register capture/encode/network/decode threads with **`AvSetMmThreadCharacteristicsW("Distribution")`** (or `"Playback"`).
- Scoped Windows Firewall inbound rules (`INetFwPolicy2`) tied specifically to `cambus-client.exe` and `cambus-server.exe` binaries.
