use rdp_core::{CoreError, CoreResult};

/// Converts an NV12 (`Y` plane + interleaved `UV` plane) frame into 32-bit BGRA (`B8G8R8A8`)
/// using fixed-point BT.709 (limited range) integer arithmetic on the CPU.
pub fn nv12_to_bgra(
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
    y_plane: &[u8],
    uv_plane: &[u8],
    out_bgra: &mut Vec<u8>,
) -> CoreResult<()> {
    if width == 0 || height == 0 {
        return Err(CoreError::InvalidArgument(
            "NV12 dimensions must be non-zero".to_string(),
        ));
    }
    let w = width as usize;
    let h = height as usize;
    let ys = y_stride as usize;
    let uvs = uv_stride as usize;
    let uv_h = h.div_ceil(2);
    let uv_w_bytes = w.div_ceil(2) * 2;

    if ys < w {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 y_stride ({y_stride}) < width ({width})"
        )));
    }
    if uvs < uv_w_bytes {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 uv_stride ({uv_stride}) < required UV row bytes ({uv_w_bytes})"
        )));
    }
    let min_y_len = (h - 1).saturating_mul(ys).saturating_add(w);
    if y_plane.len() < min_y_len {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 y_plane too small: {} < {}",
            y_plane.len(),
            min_y_len
        )));
    }
    let min_uv_len = (uv_h - 1).saturating_mul(uvs).saturating_add(uv_w_bytes);
    if uv_plane.len() < min_uv_len {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 uv_plane too small: {} < {}",
            uv_plane.len(),
            min_uv_len
        )));
    }

    let out_len = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| {
            CoreError::InvalidArgument(format!(
                "NV12 dimensions overflow buffer size: {width}x{height}"
            ))
        })?;
    if out_bgra.len() != out_len {
        out_bgra.resize(out_len, 0xFF);
    }
    nv12_to_bgra_slice(width, height, y_stride, uv_stride, y_plane, uv_plane, out_bgra)
}

/// Converts an NV12 frame into a pre-allocated 32-bit BGRA slice of length `width * height * 4`.
pub fn nv12_to_bgra_slice(
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
    y_plane: &[u8],
    uv_plane: &[u8],
    out_bgra: &mut [u8],
) -> CoreResult<()> {
    if width == 0 || height == 0 {
        return Err(CoreError::InvalidArgument(
            "NV12 dimensions must be non-zero".to_string(),
        ));
    }
    let w = width as usize;
    let h = height as usize;
    let ys = y_stride as usize;
    let uvs = uv_stride as usize;
    let uv_h = h.div_ceil(2);
    let uv_w_bytes = w.div_ceil(2) * 2;

    if ys < w {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 y_stride ({y_stride}) < width ({width})"
        )));
    }
    if uvs < uv_w_bytes {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 uv_stride ({uv_stride}) < required UV row bytes ({uv_w_bytes})"
        )));
    }
    let min_y_len = (h - 1).saturating_mul(ys).saturating_add(w);
    if y_plane.len() < min_y_len {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 y_plane too small: {} < {}",
            y_plane.len(),
            min_y_len
        )));
    }
    let min_uv_len = (uv_h - 1).saturating_mul(uvs).saturating_add(uv_w_bytes);
    if uv_plane.len() < min_uv_len {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 uv_plane too small: {} < {}",
            uv_plane.len(),
            min_uv_len
        )));
    }

    let out_len = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| {
            CoreError::InvalidArgument(format!(
                "NV12 dimensions overflow buffer size: {width}x{height}"
            ))
        })?;
    if out_bgra.len() < out_len {
        return Err(CoreError::InvalidArgument(format!(
            "NV12 output BGRA slice too small: {} < {}",
            out_bgra.len(),
            out_len
        )));
    }

    // BT.709 limited range (16..235 Y, 16..240 UV), 8-bit fractional precision:
    // C = Y - 16, D = U - 128, E = V - 128
    // R = clamp((298 * C + 459 * E + 128) >> 8)
    // G = clamp((298 * C - 55 * D - 136 * E + 128) >> 8)
    // B = clamp((298 * C + 541 * D + 128) >> 8)
    for row in 0..h {
        let y_row = &y_plane[row * ys..row * ys + w];
        let uv_row_idx = row >> 1;
        let uv_row = &uv_plane[uv_row_idx * uvs..uv_row_idx * uvs + uv_w_bytes];
        let dst_row = &mut out_bgra[row * w * 4..(row + 1) * w * 4];

        let mut col = 0usize;
        while col + 1 < w {
            let uv_idx = col & !1;
            let d = (uv_row[uv_idx] as i32) - 128;
            let e = (uv_row[uv_idx + 1] as i32) - 128;

            let r_add = 459 * e + 128;
            let g_add = -55 * d - 136 * e + 128;
            let b_add = 541 * d + 128;

            let c0 = ((y_row[col] as i32) - 16).max(0) * 298;
            let dst0 = col * 4;
            dst_row[dst0] = ((c0 + b_add) >> 8).clamp(0, 255) as u8;
            dst_row[dst0 + 1] = ((c0 + g_add) >> 8).clamp(0, 255) as u8;
            dst_row[dst0 + 2] = ((c0 + r_add) >> 8).clamp(0, 255) as u8;
            dst_row[dst0 + 3] = 255;

            let c1 = ((y_row[col + 1] as i32) - 16).max(0) * 298;
            let dst1 = dst0 + 4;
            dst_row[dst1] = ((c1 + b_add) >> 8).clamp(0, 255) as u8;
            dst_row[dst1 + 1] = ((c1 + g_add) >> 8).clamp(0, 255) as u8;
            dst_row[dst1 + 2] = ((c1 + r_add) >> 8).clamp(0, 255) as u8;
            dst_row[dst1 + 3] = 255;

            col += 2;
        }

        // Handle odd width tail pixel if present
        if col < w {
            let uv_idx = col & !1;
            let d = (uv_row[uv_idx] as i32) - 128;
            let e = (uv_row[uv_idx + 1] as i32) - 128;
            let c0 = ((y_row[col] as i32) - 16).max(0) * 298;
            let dst0 = col * 4;
            dst_row[dst0] = ((c0 + 541 * d + 128) >> 8).clamp(0, 255) as u8;
            dst_row[dst0 + 1] = ((c0 - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
            dst_row[dst0 + 2] = ((c0 + 459 * e + 128) >> 8).clamp(0, 255) as u8;
            dst_row[dst0 + 3] = 255;
        }
    }

    Ok(())
}
