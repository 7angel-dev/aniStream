use eframe::egui;

pub const ICON_SIZE: usize = 256;
pub const GLYPH_GRID_SIZE: usize = 9;

// 9x9 minimalist pixel logo matrix ('#' = pure white #FFFFFF glyph pixel, '.' = background).
pub const GLYPH_MATRIX: [&str; GLYPH_GRID_SIZE] = [
    "..#####..",
    ".#..#..#.",
    "#..#....#",
    "#.##.##.#",
    "#.#####.#",
    "#.#####.#",
    "#.#.#.#.#",
    ".##...##.",
    "..#...#..",
];

pub const BG_MATTE: [u8; 4] = [0x12, 0x14, 0x17, 0xFF];
pub const BORDER_MUTED: [u8; 4] = [0x2A, 0x2E, 0x35, 0xFF];
pub const GLYPH_WHITE: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];
const SQUIRCLE_EXPONENT: f64 = 4.6;

fn blend_rgba(under: [u8; 4], over: [u8; 4], coverage: f64) -> [u8; 4] {
    let t = coverage.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| -> u8 { ((a as f64) * (1.0 - t) + (b as f64) * t).round() as u8 };
    [
        mix(under[0], over[0]),
        mix(under[1], over[1]),
        mix(under[2], over[2]),
        mix(under[3], over[3]),
    ]
}

fn squircle_sdf_pixels(px: f64, py: f64, center: f64, half_size: f64) -> f64 {
    let u = (px - center).abs() / half_size;
    let v = (py - center).abs() / half_size;
    if u == 0.0 && v == 0.0 {
        return -half_size;
    }
    let up = u.powf(SQUIRCLE_EXPONENT);
    let vp = v.powf(SQUIRCLE_EXPONENT);
    let sum = up + vp;
    let norm = sum.powf(1.0 / SQUIRCLE_EXPONENT);
    let scale = sum.powf(1.0 / SQUIRCLE_EXPONENT - 1.0);
    let grad_u = u.powf(SQUIRCLE_EXPONENT - 1.0) * scale;
    let grad_v = v.powf(SQUIRCLE_EXPONENT - 1.0) * scale;
    let grad_len = (grad_u * grad_u + grad_v * grad_v).sqrt().max(1e-6);
    (norm - 1.0) * half_size / grad_len
}

/// Renders the minimalist 9x9 pixel-glyph icon into an RGBA buffer of `size x size`.
pub fn render_rgba_icon(size: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; size * size * 4];
    let s = size as f64;
    // ~9% outer margin matching macOS HIG Dock proportions.
    let pad = (s * 0.09).round();
    let box_w = (s - 2.0 * pad).max(4.0);
    let half_size = box_w * 0.5;
    let center = s * 0.5;
    // ~1.5% border thickness (clamped to at least 1px on small icon sizes).
    let border_w = (s * 0.015).max(1.0);

    // Strictly integer nearest-neighbor scale for the 9x9 glyph (~50-55% of squircle width).
    let glyph_scale = ((box_w * 0.52) / GLYPH_GRID_SIZE as f64)
        .round()
        .max(1.0) as usize;
    let glyph_w = GLYPH_GRID_SIZE * glyph_scale;
    let glyph_x0 = (size - glyph_w) / 2;
    let glyph_y0 = (size - glyph_w) / 2;

    for y in 0..size {
        for x in 0..size {
            let in_glyph_bounds = x >= glyph_x0
                && x < glyph_x0 + glyph_w
                && y >= glyph_y0
                && y < glyph_y0 + glyph_w;

            let color = if in_glyph_bounds
                && GLYPH_MATRIX[(y - glyph_y0) / glyph_scale].as_bytes()[(x - glyph_x0) / glyph_scale]
                    == b'#'
            {
                GLYPH_WHITE
            } else {
                let sdf = squircle_sdf_pixels(x as f64 + 0.5, y as f64 + 0.5, center, half_size);
                if sdf >= 0.5 {
                    [0, 0, 0, 0]
                } else {
                    let outer_alpha = (0.5 - sdf).clamp(0.0, 1.0);
                    let border_cov = if sdf <= -border_w - 0.5 {
                        0.0
                    } else if sdf >= -border_w + 0.5 {
                        1.0
                    } else {
                        sdf + border_w + 0.5
                    };
                    let mut c = blend_rgba(BG_MATTE, BORDER_MUTED, border_cov);
                    c[3] = (outer_alpha * 255.0).round() as u8;
                    c
                }
            };

            let offset = (y * size + x) * 4;
            rgba[offset..offset + 4].copy_from_slice(&color);
        }
    }

    rgba
}

/// Programmatically generates the 256x256 RGBA window icon from the 9x9 logo matrix.
pub fn generate_app_icon_data() -> egui::IconData {
    egui::IconData {
        rgba: render_rgba_icon(ICON_SIZE),
        width: ICON_SIZE as u32,
        height: ICON_SIZE as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_at(icon: &egui::IconData, x: usize, y: usize) -> [u8; 4] {
        let idx = (y * icon.width as usize + x) * 4;
        [
            icon.rgba[idx],
            icon.rgba[idx + 1],
            icon.rgba[idx + 2],
            icon.rgba[idx + 3],
        ]
    }

    #[test]
    fn generates_valid_256x256_minimal_squircle_icon() {
        for row in GLYPH_MATRIX {
            assert_eq!(row.len(), GLYPH_GRID_SIZE);
        }

        let icon = generate_app_icon_data();
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(
            icon.rgba.len(),
            icon.width as usize * icon.height as usize * 4
        );

        // Outer corners must be fully transparent (macOS HIG outer margin + squircle).
        for (cx, cy) in [(0, 0), (255, 0), (0, 255), (255, 255)] {
            assert_eq!(pixel_at(&icon, cx, cy), [0, 0, 0, 0], "corner ({cx},{cy})");
        }

        // Matte background pixel inside squircle outside glyph area.
        assert_eq!(pixel_at(&icon, 50, 50), BG_MATTE);

        // Border pixel on the flat squircle edge (pad=23, border_w~=3.84 -> x=24, y=128).
        assert_eq!(pixel_at(&icon, 24, 128), BORDER_MUTED);

        // Center pixel and entire center glyph cell (4, 4) must be pure unblurred white.
        let box_w = 256.0 - 2.0 * (256.0 * 0.09_f64).round();
        let scale = ((box_w * 0.52) / GLYPH_GRID_SIZE as f64).round() as usize;
        let glyph_w = GLYPH_GRID_SIZE * scale;
        let gx0 = (256 - glyph_w) / 2;
        let gy0 = (256 - glyph_w) / 2;

        assert_eq!(pixel_at(&icon, 128, 128), GLYPH_WHITE);
        for dy in 0..scale {
            for dx in 0..scale {
                assert_eq!(
                    pixel_at(&icon, gx0 + 4 * scale + dx, gy0 + 4 * scale + dy),
                    GLYPH_WHITE
                );
                // Matrix cell (4, 1) is '.' -> must remain matte dark background (nearest-neighbor).
                assert_eq!(
                    pixel_at(&icon, gx0 + scale + dx, gy0 + 4 * scale + dy),
                    BG_MATTE
                );
            }
        }
    }
}
