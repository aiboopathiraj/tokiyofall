use image::{Rgba, RgbaImage};
use tokiyofall_core::{AxElement, DisplayInfo};

// Compact 3x5 bitmap glyphs for digits 0..9 so SoM tags render with zero external font files.
const DIGITS_3X5: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b001, 0b010, 0b010], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
];

/// Draws clean Set-of-Marks (SoM) bounding boxes and numbered badges onto an image copy.
pub fn draw_som_marks(img: &mut RgbaImage, display: &DisplayInfo, elements: &[AxElement]) {
    let w = img.width();
    let h = img.height();
    let sx = w as f32 / display.logical_width.max(1) as f32;
    let sy = h as f32 / display.logical_height.max(1) as f32;

    let palette = [
        Rgba([255, 89, 94, 255]),
        Rgba([25, 130, 196, 255]),
        Rgba([138, 201, 38, 255]),
        Rgba([255, 202, 58, 255]),
        Rgba([106, 76, 147, 255]),
    ];

    for (idx, el) in elements.iter().take(60).enumerate() {
        let color = palette[idx % palette.len()];
        let x0 = ((el.bounds.x * sx).floor().max(0.0) as u32).min(w.saturating_sub(2));
        let y0 = ((el.bounds.y * sy).floor().max(0.0) as u32).min(h.saturating_sub(2));
        let x1 = (((el.bounds.x + el.bounds.width) * sx).ceil().max(0.0) as u32).min(w.saturating_sub(1));
        let y1 = (((el.bounds.y + el.bounds.height) * sy).ceil().max(0.0) as u32).min(h.saturating_sub(1));

        if x1 <= x0 + 2 || y1 <= y0 + 2 {
            continue;
        }

        draw_rect_outline(img, x0, y0, x1, y1, color);
        draw_badge(img, x0, y0, el.id, color);
    }
}

fn draw_rect_outline(img: &mut RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32, color: Rgba<u8>) {
    for x in x0..=x1 {
        img.put_pixel(x, y0, color);
        img.put_pixel(x, y1, color);
    }
    for y in y0..=y1 {
        img.put_pixel(x0, y, color);
        img.put_pixel(x1, y, color);
    }
}

fn draw_badge(img: &mut RgbaImage, x0: u32, y0: u32, id: u32, bg: Rgba<u8>) {
    let digits = id.to_string();
    let scale = 2u32;
    let char_w = 3 * scale;
    let char_h = 5 * scale;
    let pad = 3u32;
    let bw = (digits.len() as u32) * (char_w + 2) + pad * 2;
    let bh = char_h + pad * 2;

    let bx = x0.min(img.width().saturating_sub(bw + 1));
    let by = y0.saturating_sub(bh).min(img.height().saturating_sub(bh + 1));

    for py in by..by + bh {
        for px in bx..bx + bw {
            if px < img.width() && py < img.height() {
                img.put_pixel(px, py, bg);
            }
        }
    }

    let fg = Rgba([255, 255, 255, 255]);
    for (ci, ch) in digits.bytes().enumerate() {
        let d = (ch.saturating_sub(b'0') as usize).min(9);
        let glyph = DIGITS_3X5[d];
        let ox = bx + pad + (ci as u32) * (char_w + 2);
        let oy = by + pad;
        for (row_idx, row_bits) in glyph.iter().enumerate() {
            for col in 0..3u32 {
                if (row_bits >> (2 - col)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = ox + col * scale + sx;
                            let py = oy + (row_idx as u32) * scale + sy;
                            if px < img.width() && py < img.height() {
                                img.put_pixel(px, py, fg);
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn format_ax_legend(elements: &[AxElement], max_items: usize) -> String {
    if elements.is_empty() {
        return "(no interactive AX elements detected)".to_string();
    }
    elements
        .iter()
        .take(max_items)
        .map(AxElement::format_compact)
        .collect::<Vec<_>>()
        .join("\n")
}
