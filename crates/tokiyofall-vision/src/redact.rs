use image::{Rgba, RgbaImage};
use tokiyofall_core::{AxElement, DisplayInfo, SafetyPolicy, WindowInfo};

/// Masks sensitive UI regions (`AXSecureTextField` or blocked bundle IDs) before
/// any image buffer is encoded or transmitted to external providers.
pub fn redact_sensitive_regions(
    img: &mut RgbaImage,
    display: &DisplayInfo,
    elements: &[AxElement],
    window: &WindowInfo,
    safety: &SafetyPolicy,
) -> usize {
    let w = img.width();
    let h = img.height();

    if safety.is_blocked_window(window) {
        for px in img.pixels_mut() {
            *px = Rgba([16, 16, 20, 255]);
        }
        return 1;
    }

    let scale_x = w as f32 / display.logical_width.max(1) as f32;
    let scale_y = h as f32 / display.logical_height.max(1) as f32;
    let mut masked_count = 0usize;

    for el in elements {
        if !el.is_secure {
            continue;
        }
        let x0 = ((el.bounds.x * scale_x).floor().max(0.0) as u32).min(w);
        let y0 = ((el.bounds.y * scale_y).floor().max(0.0) as u32).min(h);
        let x1 = (((el.bounds.x + el.bounds.width) * scale_x).ceil().max(0.0) as u32).min(w);
        let y1 = (((el.bounds.y + el.bounds.height) * scale_y).ceil().max(0.0) as u32).min(h);

        for py in y0..y1 {
            for px in x0..x1 {
                img.put_pixel(px, py, Rgba([12, 12, 16, 255]));
            }
        }
        masked_count += 1;
    }

    masked_count
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokiyofall_core::{Rect, TokiyoConfig};

    #[test]
    fn masks_secure_text_fields_in_pixel_buffer() {
        let cfg = TokiyoConfig::default();
        let policy = SafetyPolicy::new(cfg.safety);
        let display = DisplayInfo {
            logical_width: 100,
            logical_height: 100,
            backing_scale: 2.0,
        };
        let mut img = RgbaImage::from_pixel(200, 200, Rgba([250, 250, 250, 255]));
        let elements = vec![AxElement {
            id: 1,
            role: "AXSecureTextField".into(),
            label: "Password".into(),
            value: None,
            bounds: Rect::new(10.0, 10.0, 20.0, 10.0),
            is_secure: true,
            is_focused: true,
        }];
        let win = WindowInfo::default();
        let count = redact_sensitive_regions(&mut img, &display, &elements, &win, &policy);
        assert_eq!(count, 1);
        // Logical (15, 15) * 2.0 = Pixel (30, 30) should be redacted dark
        assert_eq!(img.get_pixel(30, 30), &Rgba([12, 12, 16, 255]));
        // Outside box remains untouched
        assert_eq!(img.get_pixel(5, 5), &Rgba([250, 250, 250, 255]));
    }
}
