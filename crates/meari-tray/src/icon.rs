use crate::model::TrayState;

/// Width and height in pixels of generated tray icons.
pub const ICON_SIZE: u32 = 32;

/// Draws a square RGBA image in row order.
pub fn icon_rgba(state: TrayState) -> Vec<u8> {
    let mut pixels = Vec::new();
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            pixels.extend_from_slice(&pixel(state, x, y));
        }
    }
    pixels
}

fn pixel(state: TrayState, x: u32, y: u32) -> [u8; 4] {
    const TRANSPARENT: [u8; 4] = [0, 0, 0, 0];
    // Double the coordinates so the circle is centered between the middle pixels.
    let dx = (2 * x).abs_diff(ICON_SIZE - 1);
    let dy = (2 * y).abs_diff(ICON_SIZE - 1);
    let distance_squared = dx * dx + dy * dy;
    if distance_squared > 28 * 28 {
        return TRANSPARENT;
    }

    match state {
        TrayState::Offline if distance_squared < 23 * 23 => TRANSPARENT,
        TrayState::Offline => [120, 127, 138, 255],
        TrayState::Normal => [35, 145, 74, 255],
        TrayState::Transferring => [34, 105, 210, 255],
        TrayState::Attention if dx <= 3 && ((7..=17).contains(&y) || (20..=23).contains(&y)) => {
            [255, 255, 255, 255]
        }
        TrayState::Attention => [194, 82, 12, 255],
    }
}
