#pragma once

/*
 * CamBus Shared-Memory Triple-Buffer ABI
 *
 * Cache-line aligned (64-byte) lock-free triple-buffer layout shared between
 * `cambus-server.exe` (producer) and `cambus_dshow_x64/x86.dll` (consumers).
 *
 * Identical binary layout on x86 (32-bit), x64 (64-bit), C/C++20, and Rust
 * (`#[repr(C)]` in `crates/cambus-shm`). Zero implicit struct padding.
 */

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define CAMBUS_SHM_MAGIC             0x434D4253u /* "CMBS" */
#define CAMBUS_SHM_VERSION           1u
#define CAMBUS_SLOTS                 3u
#define CAMBUS_SHM_HEADER_SIZE       4096u
#define CAMBUS_DEFAULT_MAX_SLOT_BYTES (4u * 1024u * 1024u) /* 4 MiB: fits 1080p NV12 & YUY2 */
#define CAMBUS_MAX_CAPS              16u

/* Win32 named kernel object paths (session-local) */
#define CAMBUS_SHM_NAME_A            "Local\\CamBusRing"
#define CAMBUS_SHM_NAME_W            L"Local\\CamBusRing"
#define CAMBUS_WAKE_EVENT_NAME_A     "Local\\CamBusWakeEvent"
#define CAMBUS_WAKE_EVENT_NAME_W     L"Local\\CamBusWakeEvent"
#define CAMBUS_FRAME_EVENT_NAME_A    "Local\\CamBusFrameEvent"
#define CAMBUS_FRAME_EVENT_NAME_W    L"Local\\CamBusFrameEvent"

/* Standard Windows FOURCC pixel formats (little-endian) */
#define CAMBUS_FOURCC_NV12           0x3231564Eu /* 'NV12' */
#define CAMBUS_FOURCC_YUY2           0x32595559u /* 'YUY2' */
#define CAMBUS_FOURCC_MJPG           0x47504A4Du /* 'MJPG' */
#define CAMBUS_FOURCC_RGB24          0x33424752u /* 'RGB3' */

/* Slot metadata flags */
#define CAMBUS_SLOT_FLAG_KEYFRAME    0x00000001u
#define CAMBUS_SLOT_FLAG_PLACEHOLDER 0x00000002u

/* Control property bitmasks */
#define CAMBUS_PROCAMP_AUTO_BRIGHTNESS    (1u << 0)
#define CAMBUS_PROCAMP_AUTO_CONTRAST      (1u << 1)
#define CAMBUS_PROCAMP_AUTO_HUE           (1u << 2)
#define CAMBUS_PROCAMP_AUTO_SATURATION    (1u << 3)
#define CAMBUS_PROCAMP_AUTO_SHARPNESS     (1u << 4)
#define CAMBUS_PROCAMP_AUTO_GAMMA         (1u << 5)
#define CAMBUS_PROCAMP_AUTO_WHITE_BALANCE (1u << 6)
#define CAMBUS_PROCAMP_AUTO_BACKLIGHT     (1u << 7)
#define CAMBUS_PROCAMP_AUTO_GAIN          (1u << 8)

#define CAMBUS_CAMCTRL_AUTO_EXPOSURE      (1u << 0)
#define CAMBUS_CAMCTRL_AUTO_FOCUS         (1u << 1)
#define CAMBUS_CAMCTRL_AUTO_ZOOM          (1u << 2)
#define CAMBUS_CAMCTRL_AUTO_PAN           (1u << 3)
#define CAMBUS_CAMCTRL_AUTO_TILT          (1u << 4)
#define CAMBUS_CAMCTRL_AUTO_ROLL          (1u << 5)
#define CAMBUS_CAMCTRL_AUTO_IRIS          (1u << 6)
#define CAMBUS_CAMCTRL_LOW_LIGHT_COMP     (1u << 7)

#if defined(_MSC_VER)
#define CAMBUS_ALIGN64 __declspec(align(64))
#else
#define CAMBUS_ALIGN64 __attribute__((aligned(64)))
#endif

/*
 * Per-slot metadata (exactly 64 bytes, 1 cache line, zero implicit holes).
 * Producer writes slot payload + CAMBUS_SLOT_META, issues a release barrier,
 * then updates CAMBUS_SHM_HEADER::latest_slot and frame_counter.
 * Consumer validates double-fetch invariants before copying slot bytes.
 */
typedef struct CAMBUS_ALIGN64 _CAMBUS_SLOT_META {
    uint32_t width;
    uint32_t height;
    uint32_t fourcc;        /* CAMBUS_FOURCC_NV12 or CAMBUS_FOURCC_YUY2 */
    uint32_t stride;        /* Tight byte stride (== width for NV12) */
    uint32_t payload_bytes; /* Validated byte length within slot */
    uint32_t flags;         /* CAMBUS_SLOT_FLAG_* */
    uint64_t client_pts_us; /* Telemetry timestamp only; never used as local clock */
    uint8_t  _pad[32];
} CAMBUS_SLOT_META;

/*
 * Negotiated / supported camera format capability entry (24 bytes).
 */
typedef struct _CAMBUS_FORMAT_CAP {
    uint32_t width;
    uint32_t height;
    uint32_t fps_num;
    uint32_t fps_den;
    uint32_t fourcc;
    uint32_t flags;
} CAMBUS_FORMAT_CAP;

/*
 * DirectShow IAMVideoProcAmp + IAMCameraControl property snapshot (128 bytes).
 * Consumers update fields and atomically increment `props_seq` in the header,
 * then signal `Local\CamBusWakeEvent` so `cambus-server` forwards `PropSet`.
 */
typedef struct CAMBUS_ALIGN64 _CAMBUS_CONTROL_PROPS {
    /* IAMVideoProcAmp */
    int32_t  brightness;
    int32_t  contrast;
    int32_t  hue;
    int32_t  saturation;
    int32_t  sharpness;
    int32_t  gamma;
    int32_t  white_balance;
    int32_t  backlight_comp;
    int32_t  gain;
    uint32_t proc_amp_auto_mask;

    /* IAMCameraControl */
    int32_t  exposure;
    int32_t  focus;
    int32_t  zoom;
    int32_t  pan;
    int32_t  tilt;
    int32_t  roll;
    int32_t  iris;
    int32_t  low_light_comp; /* 0 = AUTO_EXPOSURE_PRIORITY disabled (FPS locked) */
    uint32_t cam_ctrl_auto_mask;

    uint8_t  _pad[52];
} CAMBUS_CONTROL_PROPS;

/*
 * Shared-memory ring header (4096 bytes).
 * Followed immediately at byte offset 4096 by Slot[0], Slot[1], Slot[2],
 * each of size `max_slot_bytes`.
 */
typedef struct CAMBUS_ALIGN64 _CAMBUS_SHM_HEADER {
    /* Cache line 0 (offsets 0..63): Identity & lock-free ring coordination */
    uint32_t         magic;               /* CAMBUS_SHM_MAGIC */
    uint32_t         version;             /* CAMBUS_SHM_VERSION */
    uint32_t         header_bytes;        /* CAMBUS_SHM_HEADER_SIZE (4096) */
    uint32_t         max_slot_bytes;      /* Capacity per slot in bytes */
    volatile int32_t latest_slot;         /* 0, 1, or 2; updated with release/InterlockedExchange */
    volatile int32_t frame_counter;       /* Monotonic counter incremented per published frame */
    volatile int32_t server_alive;        /* 1 while cambus-server is active, 0 otherwise */
    volatile int32_t active_consumers;    /* Atomic refcount of active DirectShow/consumer pins */
    uint64_t         server_heartbeat_ms; /* Monotonic server heartbeat timestamp (ms) */
    volatile int32_t client_connected;    /* 1 when remote camera client is paired & linked */
    volatile int32_t format_seq;          /* Bumped by consumer on requested_* change + WakeEvent */
    volatile int32_t props_seq;           /* Bumped by consumer on props change + WakeEvent */
    uint32_t         caps_count;          /* Valid entries in `caps` (<= CAMBUS_MAX_CAPS) */
    uint32_t         active_width;        /* Current live stream width */
    uint32_t         active_height;       /* Current live stream height */

    /* Cache line 1 (offsets 64..127): Active & requested stream format + telemetry */
    uint32_t         active_fourcc;       /* Current live stream FOURCC */
    uint32_t         active_fps_num;      /* Current live stream FPS numerator */
    uint32_t         active_fps_den;      /* Current live stream FPS denominator */
    uint32_t         requested_width;     /* Consumer-requested width (0 = default) */
    uint32_t         requested_height;    /* Consumer-requested height (0 = default) */
    uint32_t         requested_fourcc;    /* Consumer-requested FOURCC (0 = NV12) */
    uint32_t         requested_fps_num;   /* Consumer-requested FPS numerator */
    uint32_t         requested_fps_den;   /* Consumer-requested FPS denominator */
    uint32_t         dropped_frames;      /* Total frames dropped / evicted */
    uint32_t         total_frames_rx;     /* Total frames received by server */
    uint32_t         rtt_us;                /* Current link RTT telemetry (us) */
    uint32_t         bitrate_kbps;          /* Current video bitrate telemetry (kbps) */
    volatile uint64_t last_consumer_poll_ms;/* Consumer liveness timestamp (GetTickCount64 ms) */
    uint32_t         _reserved1[2];

    /* Offsets 128..319: 3 x 64-byte slot metadata */
    CAMBUS_SLOT_META     meta[CAMBUS_SLOTS];

    /* Offsets 320..447: 128-byte camera control properties */
    CAMBUS_CONTROL_PROPS props;

    /* Offsets 448..831: 16 x 24-byte client capability table */
    CAMBUS_FORMAT_CAP    caps[CAMBUS_MAX_CAPS];

    /* Offsets 832..4095: Padding to 4096-byte page boundary */
    uint8_t              _header_pad[CAMBUS_SHM_HEADER_SIZE - 832u];
} CAMBUS_SHM_HEADER;

#ifdef __cplusplus
static_assert(sizeof(CAMBUS_SLOT_META) == 64, "CAMBUS_SLOT_META must be 64 bytes");
static_assert(sizeof(CAMBUS_FORMAT_CAP) == 24, "CAMBUS_FORMAT_CAP must be 24 bytes");
static_assert(sizeof(CAMBUS_CONTROL_PROPS) == 128, "CAMBUS_CONTROL_PROPS must be 128 bytes");
static_assert(sizeof(CAMBUS_SHM_HEADER) == CAMBUS_SHM_HEADER_SIZE, "CAMBUS_SHM_HEADER must be 4096 bytes");
static_assert(offsetof(CAMBUS_SHM_HEADER, last_consumer_poll_ms) == 112, "last_consumer_poll_ms offset mismatch");
static_assert((offsetof(CAMBUS_SHM_HEADER, last_consumer_poll_ms) % 8) == 0, "last_consumer_poll_ms must be 8-byte aligned");
static_assert(offsetof(CAMBUS_SHM_HEADER, _reserved1) == 120, "_reserved1 offset mismatch");
static_assert(offsetof(CAMBUS_SHM_HEADER, meta) == 128, "meta offset mismatch");
static_assert(offsetof(CAMBUS_SHM_HEADER, props) == 320, "props offset mismatch");
static_assert(offsetof(CAMBUS_SHM_HEADER, caps) == 448, "caps offset mismatch");
#elif defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L)
_Static_assert(sizeof(CAMBUS_SLOT_META) == 64, "CAMBUS_SLOT_META must be 64 bytes");
_Static_assert(sizeof(CAMBUS_FORMAT_CAP) == 24, "CAMBUS_FORMAT_CAP must be 24 bytes");
_Static_assert(sizeof(CAMBUS_CONTROL_PROPS) == 128, "CAMBUS_CONTROL_PROPS must be 128 bytes");
_Static_assert(sizeof(CAMBUS_SHM_HEADER) == CAMBUS_SHM_HEADER_SIZE, "CAMBUS_SHM_HEADER must be 4096 bytes");
_Static_assert(offsetof(CAMBUS_SHM_HEADER, last_consumer_poll_ms) == 112, "last_consumer_poll_ms offset mismatch");
_Static_assert((offsetof(CAMBUS_SHM_HEADER, last_consumer_poll_ms) % 8) == 0, "last_consumer_poll_ms must be 8-byte aligned");
_Static_assert(offsetof(CAMBUS_SHM_HEADER, _reserved1) == 120, "_reserved1 offset mismatch");
_Static_assert(offsetof(CAMBUS_SHM_HEADER, meta) == 128, "meta offset mismatch");
_Static_assert(offsetof(CAMBUS_SHM_HEADER, props) == 320, "props offset mismatch");
_Static_assert(offsetof(CAMBUS_SHM_HEADER, caps) == 448, "caps offset mismatch");
#endif

static inline size_t cambus_shm_total_size(uint32_t max_slot_bytes) {
    return (size_t)CAMBUS_SHM_HEADER_SIZE + ((size_t)CAMBUS_SLOTS * (size_t)max_slot_bytes);
}

static inline size_t cambus_shm_slot_offset(uint32_t max_slot_bytes, uint32_t slot_idx) {
    return (size_t)CAMBUS_SHM_HEADER_SIZE + ((size_t)(slot_idx % CAMBUS_SLOTS) * (size_t)max_slot_bytes);
}

#ifdef __cplusplus
}
#endif
