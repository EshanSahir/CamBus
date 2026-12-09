/// Built-in NV12 placeholder frame generator ("Connecting...", "Reconnecting...", etc.)
/// so virtual camera consumers receive valid frames immediately with zero black-screen hangs.

use crate::{CAMBUS_MAX_DIM, CAMBUS_MIN_DIM};

/// Overflow-safe NV12 byte size check (`width * height * 3 / 2`) enforcing even `16..=4096` bounds.
#[inline]
pub fn checked_nv12_frame_size(width: u32, height: u32) -> Option<usize> {
    if !(CAMBUS_MIN_DIM..=CAMBUS_MAX_DIM).contains(&width)
        || !(CAMBUS_MIN_DIM..=CAMBUS_MAX_DIM).contains(&height)
        || (width & 1) != 0
        || (height & 1) != 0
    {
        return None;
    }
    let y_bytes = (width as usize).checked_mul(height as usize)?;
    let uv_bytes = (width as usize).checked_mul((height / 2) as usize)?;
    y_bytes.checked_add(uv_bytes)
}

#[inline]
pub fn nv12_frame_size(width: u32, height: u32) -> usize {
    checked_nv12_frame_size(width, height).unwrap_or(0)
}

pub fn generate_nv12_placeholder(width: u32, height: u32, label: &str, frame_idx: u32) -> Vec<u8> {
    let Some(size) = checked_nv12_frame_size(width, height) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; size];
    generate_nv12_placeholder_into(width, height, label, frame_idx, &mut buf);
    buf
}

pub fn generate_nv12_placeholder_into(
    width: u32,
    height: u32,
    label: &str,
    frame_idx: u32,
    dst: &mut [u8],
) {
    let Some(total) = checked_nv12_frame_size(width, height) else {
        return;
    };
    let w = width as usize;
    let h = height as usize;
    let y_len = w * h;
    if dst.len() < total {
        return;
    }

    let (y_plane, uv_plane) = dst[..total].split_at_mut(y_len);

    // Dark slate background (Y=24..34 subtle vertical gradient, U=134, V=122 cool blue-gray)
    for row in 0..h {
        let y_val = 22u8.saturating_add(((row * 16) / h) as u8);
        let row_slice = &mut y_plane[row * w..(row + 1) * w];
        row_slice.fill(y_val);
    }
    for row in 0..(h / 2) {
        let uv_row = &mut uv_plane[row * w..(row + 1) * w];
        for pair in uv_row.chunks_exact_mut(2) {
            pair[0] = 134;
            pair[1] = 122;
        }
    }

    // Center card rectangle
    let card_w = (w * 3 / 5).max(120).min(w - 8);
    let card_h = (h / 4).max(48).min(h - 8);
    let card_x = (w - card_w) / 2;
    let card_y = (h - card_h) / 2;

    fill_rect_nv12(
        y_plane,
        uv_plane,
        w,
        card_x,
        card_y,
        card_w,
        card_h,
        38,
        142,
        118,
    );

    // Top accent border (CamBus teal-blue)
    fill_rect_nv12(y_plane, uv_plane, w, card_x, card_y, card_w, 4, 150, 185, 75);

    // Animated pulse bar at bottom of card
    let bar_w = (card_w / 5).max(16);
    let travel = card_w.saturating_sub(bar_w);
    let bar_x = if travel > 0 {
        card_x + ((frame_idx as usize * 8) % travel)
    } else {
        card_x
    };
    fill_rect_nv12(
        y_plane,
        uv_plane,
        w,
        bar_x,
        card_y + card_h - 6,
        bar_w,
        4,
        180,
        180,
        90,
    );

    // Draw crisp scaled 5x7 text centered in card
    let scale = if w >= 1280 { 3 } else if w >= 640 { 2 } else { 1 };
    let text = if label.is_empty() {
        "CAMBUS CONNECTING..."
    } else {
        label
    };
    let char_adv = 6 * scale;
    let max_chars = (card_w.saturating_sub(16)) / char_adv;
    let shown: Vec<char> = text.chars().take(max_chars).collect();
    let text_w = shown.len() * char_adv;
    let start_x = card_x + (card_w.saturating_sub(text_w)) / 2;
    let start_y = card_y + (card_h.saturating_sub(7 * scale)) / 2;

    for (idx, ch) in shown.iter().enumerate() {
        draw_glyph(
            y_plane,
            w,
            h,
            start_x + idx * char_adv,
            start_y,
            scale,
            *ch,
            235,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect_nv12(
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    stride: usize,
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    yv: u8,
    uv_u: u8,
    uv_v: u8,
) {
    for r in y..(y + rh) {
        let row = &mut y_plane[r * stride + x..r * stride + x + rw];
        row.fill(yv);
    }
    let uv_y0 = y / 2;
    let uv_y1 = (y + rh + 1) / 2;
    let x0 = x & !1;
    let x1 = (x + rw + 1) & !1;
    for r in uv_y0..uv_y1 {
        let row_off = r * stride;
        let mut c = x0;
        while c + 1 < x1 && row_off + c + 1 < uv_plane.len() {
            uv_plane[row_off + c] = uv_u;
            uv_plane[row_off + c + 1] = uv_v;
            c += 2;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_glyph(
    y_plane: &mut [u8],
    width: usize,
    height: usize,
    gx: usize,
    gy: usize,
    scale: usize,
    ch: char,
    luma: u8,
) {
    let bits = glyph_5x7(ch);
    for (row, &row_bits) in bits.iter().enumerate() {
        for col in 0..5usize {
            if (row_bits & (1 << (4 - col))) != 0 {
                for sy in 0..scale {
                    let py = gy + row * scale + sy;
                    if py >= height {
                        continue;
                    }
                    for sx in 0..scale {
                        let px = gx + col * scale + sx;
                        if px < width {
                            y_plane[py * width + px] = luma;
                        }
                    }
                }
            }
        }
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
    }
}
