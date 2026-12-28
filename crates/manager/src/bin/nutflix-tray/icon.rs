//! The icon, drawn here: a nut with a play mark cut out of it. No image is decoded.

/// The sizes drawn, in pixels: a desktop takes the one nearest to its panel's.
const SIZES: [i32; 5] = [16, 22, 32, 48, 64];

/// A blue that shows on a dark panel and on a light one.
const COLOR: [u8; 3] = [0x3b, 0x78, 0xe7];

pub fn all() -> Vec<ksni::Icon> {
    SIZES.into_iter().map(draw).collect()
}

/// The shape at `size` pixels. A pixel's opacity is the share it covers of 4 by 4 points.
fn draw(size: i32) -> ksni::Icon {
    let [r, g, b] = COLOR;
    // From -1 to 1 across the icon.
    let at = |pixel: i32, point: i32| {
        (pixel as f32 + (point as f32 + 0.5) / 4.0) / size as f32 * 2.0 - 1.0
    };
    let mut data = Vec::new();
    for y in 0..size {
        for x in 0..size {
            let covered = (0..16)
                .filter(|p| in_shape(at(x, p % 4), at(y, p / 4)))
                .count();
            data.extend([(covered * 255 / 16) as u8, r, g, b]);
        }
    }
    ksni::Icon {
        width: size,
        height: size,
        data,
    }
}

/// Whether the point is in the nut (a hexagon standing on a corner) and not in the play mark
/// (a triangle pointing right).
fn in_shape(x: f32, y: f32) -> bool {
    const R: f32 = 0.96;
    let nut = x.abs() <= R * 0.866 && x.abs() * 0.577 + y.abs() <= R;
    let play = x >= -0.27 && y.abs() <= (0.51 - x) * 0.58;
    nut && !play
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_a_nut_with_a_play_mark_cut_out_at_every_size() {
        for icon in all() {
            let (w, h) = (icon.width, icon.height);
            assert_eq!(icon.data.len(), (w * h * 4) as usize);
            let opacity = |x: i32, y: i32| icon.data[((y * w + x) * 4) as usize];
            // Clear outside the nut and in the mark, solid between the two.
            assert_eq!(opacity(0, 0), 0, "{w}: a corner");
            assert_eq!(opacity(w / 2, h / 2), 0, "{w}: the mark");
            assert_eq!(opacity(w / 2, h / 8), 255, "{w}: above the mark");
            assert_eq!(opacity(w / 6, h / 2), 255, "{w}: left of the mark");
            assert_eq!(icon.data[1..4], COLOR);
        }
    }
}
