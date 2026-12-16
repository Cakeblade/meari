use crate::model::TrayState;

/// Width and height in pixels of generated tray icons.
pub const ICON_SIZE: u32 = 32;

const BASE_ICON: &[u8; 32 * 32 * 4] = include_bytes!("../assets/tray-base-32.rgba");

/// Builds a 32x32 RGBA tray icon from the embedded Meari mark with a state indicator badge.
pub fn icon_rgba(state: TrayState) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(BASE_ICON.len());
    for (index, &base) in BASE_ICON.as_chunks::<4>().0.iter().enumerate() {
        let index = u32::try_from(index).unwrap_or(0);
        let col = index % ICON_SIZE;
        let row = index / ICON_SIZE;
        pixels.extend_from_slice(&compose_pixel(state, base, col, row));
    }
    pixels
}

fn compose_pixel(state: TrayState, base: [u8; 4], x: u32, y: u32) -> [u8; 4] {
    const HALO: [u8; 4] = [14, 17, 28, 255];
    // Status badge centered at (24.5, 24.5) in doubled integer coordinates.
    let dx = (2 * x).abs_diff(49);
    let dy = (2 * y).abs_diff(49);
    let d2 = dx * dx + dy * dy;

    if d2 <= 11 * 11 {
        return match state {
            TrayState::Offline if d2 < 6 * 6 => HALO,
            TrayState::Offline => [150, 158, 170, 255],
            TrayState::Normal => [46, 184, 92, 255],
            TrayState::Transferring => [56, 145, 255, 255],
            TrayState::Attention => [235, 118, 22, 255],
        };
    }
    if d2 <= 15 * 15 {
        return HALO;
    }

    match state {
        TrayState::Offline => dim_grayscale(base),
        TrayState::Normal | TrayState::Transferring | TrayState::Attention => base,
    }
}

fn dim_grayscale([r, g, b, a]: [u8; 4]) -> [u8; 4] {
    let luma = (u32::from(r) * 77 + u32::from(g) * 150 + u32::from(b) * 29) >> 8;
    let dimmed = u8::try_from((luma * 3) / 4).unwrap_or(0);
    [dimmed, dimmed, dimmed, a]
}
