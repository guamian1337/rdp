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

    let bi_planar = yuvutils_rs::YuvBiPlanarImage {
        y_plane,
        y_stride,
        uv_plane,
        uv_stride,
        width,
        height,
    };
    yuvutils_rs::yuv_nv12_to_bgra(
        &bi_planar,
        &mut out_bgra[..out_len],
        width * 4,
        yuvutils_rs::YuvRange::Full,
        yuvutils_rs::YuvStandardMatrix::Bt709,
        yuvutils_rs::YuvConversionMode::Balanced,
    )
    .map_err(|e| CoreError::RenderBackend(format!("yuv_nv12_to_bgra failed: {e:?}")))?;

    for px in out_bgra[..out_len].chunks_exact_mut(4) {
        px[3] = 0xFF;
    }

    Ok(())
}
