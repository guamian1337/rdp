use rdp_core::ScaleMode;

/// Destination rectangle in child-viewport client coordinates (pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DestRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl DestRect {
    #[inline]
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Computes the destination rectangle inside a viewport of `(vp_w, vp_h)` for a remote surface
/// of `(src_w, src_h)` according to `scale_mode`.
pub fn compute_dest_rect(
    vp_w: u32,
    vp_h: u32,
    src_w: u32,
    src_h: u32,
    scale_mode: ScaleMode,
) -> DestRect {
    if vp_w == 0 || vp_h == 0 || src_w == 0 || src_h == 0 {
        return DestRect::new(0, 0, vp_w, vp_h);
    }

    match scale_mode {
        ScaleMode::Stretch => DestRect::new(0, 0, vp_w, vp_h),
        ScaleMode::Original => {
            let x = if vp_w > src_w {
                ((vp_w - src_w) / 2) as i32
            } else {
                0
            };
            let y = if vp_h > src_h {
                ((vp_h - src_h) / 2) as i32
            } else {
                0
            };
            DestRect::new(x, y, src_w, src_h)
        }
        ScaleMode::Fit => {
            let vp_wf = vp_w as f64;
            let vp_hf = vp_h as f64;
            let src_wf = src_w as f64;
            let src_hf = src_h as f64;

            let scale = (vp_wf / src_wf).min(vp_hf / src_hf);
            let dst_w = ((src_wf * scale).round() as u32).clamp(1, vp_w);
            let dst_h = ((src_hf * scale).round() as u32).clamp(1, vp_h);
            let x = ((vp_w - dst_w) / 2) as i32;
            let y = ((vp_h - dst_h) / 2) as i32;
            DestRect::new(x, y, dst_w, dst_h)
        }
    }
}

/// Maps a client-area mouse coordinate `(client_x, client_y)` inside the child HWND viewport
/// `(vp_w, vp_h)` to remote desktop pixel coordinates `[0..remote_w - 1, 0..remote_h - 1]`.
pub fn map_client_to_remote(
    client_x: i32,
    client_y: i32,
    vp_w: u32,
    vp_h: u32,
    remote_w: u32,
    remote_h: u32,
    scale_mode: ScaleMode,
) -> (i32, i32) {
    if vp_w == 0 || vp_h == 0 || remote_w == 0 || remote_h == 0 {
        return (client_x.max(0), client_y.max(0));
    }

    let max_x = (remote_w - 1) as i32;
    let max_y = (remote_h - 1) as i32;

    let dst = compute_dest_rect(vp_w, vp_h, remote_w, remote_h, scale_mode);
    if dst.width == 0 || dst.height == 0 {
        return (0, 0);
    }

    let rel_x = client_x - dst.x;
    let rel_y = client_y - dst.y;

    let (rx, ry) = match scale_mode {
        ScaleMode::Original => (rel_x, rel_y),
        ScaleMode::Fit | ScaleMode::Stretch => {
            let nx = (rel_x as f64) * (remote_w as f64) / (dst.width as f64);
            let ny = (rel_y as f64) * (remote_h as f64) / (dst.height as f64);
            (nx.floor() as i32, ny.floor() as i32)
        }
    };

    (rx.clamp(0, max_x), ry.clamp(0, max_y))
}
