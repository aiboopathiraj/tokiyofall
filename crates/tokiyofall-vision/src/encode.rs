use std::io::Cursor;

use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, RgbaImage};
use serde::{Deserialize, Serialize};
use tokiyofall_core::{AxElement, DisplayInfo, Rect, SafetyPolicy, VisionConfig, WindowInfo};
use tokiyofall_platform::ScreenFrame;

use crate::diff::compute_dhash;
use crate::redact::redact_sensitive_regions;
use crate::som::{draw_som_marks, format_ax_legend};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedObservation {
    pub dhash: u64,
    pub display: DisplayInfo,
    pub window: WindowInfo,
    pub redacted_regions: usize,
    pub ax_legend: String,
    pub image_base64: Option<String>,
    pub mime_type: Option<String>,
    pub image_bytes_len: usize,
    pub roi_base64: Option<String>,
}

pub fn prepare_observation(
    frame: &ScreenFrame,
    elements: &[AxElement],
    vision: &VisionConfig,
    safety: &SafetyPolicy,
    include_image: bool,
    som_marks: bool,
    roi: Option<Rect>,
) -> Result<PreparedObservation> {
    let mut working = frame.image.clone();
    let redacted_regions =
        redact_sensitive_regions(&mut working, &frame.display, elements, &frame.window, safety);
    let dhash = compute_dhash(&working);
    let ax_legend = format_ax_legend(elements, 60);

    if !include_image {
        return Ok(PreparedObservation {
            dhash,
            display: frame.display.clone(),
            window: frame.window.clone(),
            redacted_regions,
            ax_legend,
            image_base64: None,
            mime_type: None,
            image_bytes_len: 0,
            roi_base64: None,
        });
    }

    let roi_base64 = if let Some(rect) = roi {
        let crop = crop_roi(&working, &frame.display, rect, vision.roi_size);
        let (bytes, _) = encode_image(&crop, vision)?;
        Some(STANDARD.encode(bytes))
    } else {
        None
    };

    if som_marks && !safety.is_blocked_window(&frame.window) {
        draw_som_marks(&mut working, &frame.display, elements);
    }

    let resized = downscale_if_needed(working, vision.max_width, vision.max_height);
    let (bytes, mime) = encode_image(&resized, vision)?;
    let image_bytes_len = bytes.len();
    let image_base64 = Some(STANDARD.encode(bytes));

    Ok(PreparedObservation {
        dhash,
        display: frame.display.clone(),
        window: frame.window.clone(),
        redacted_regions,
        ax_legend,
        image_base64,
        mime_type: Some(mime),
        image_bytes_len,
        roi_base64,
    })
}

fn downscale_if_needed(img: RgbaImage, max_w: u32, max_h: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w <= max_w && h <= max_h {
        return img;
    }
    let ratio = (max_w as f32 / w as f32).min(max_h as f32 / h as f32);
    let nw = ((w as f32 * ratio).round() as u32).max(1);
    let nh = ((h as f32 * ratio).round() as u32).max(1);
    image::imageops::resize(&img, nw, nh, FilterType::Triangle)
}

fn crop_roi(img: &RgbaImage, display: &DisplayInfo, rect: Rect, max_roi: u32) -> RgbaImage {
    let sx = img.width() as f32 / display.logical_width.max(1) as f32;
    let sy = img.height() as f32 / display.logical_height.max(1) as f32;
    let x0 = ((rect.x * sx).floor().max(0.0) as u32).min(img.width().saturating_sub(1));
    let y0 = ((rect.y * sy).floor().max(0.0) as u32).min(img.height().saturating_sub(1));
    let rw = ((rect.width * sx).ceil().max(16.0) as u32).min(img.width() - x0);
    let rh = ((rect.height * sy).ceil().max(16.0) as u32).min(img.height() - y0);
    let cropped = image::imageops::crop_imm(img, x0, y0, rw, rh).to_image();
    downscale_if_needed(cropped, max_roi, max_roi)
}

fn encode_image(img: &RgbaImage, vision: &VisionConfig) -> Result<(Vec<u8>, String)> {
    let mut out = Vec::new();
    match vision.image_format.to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => {
            let rgb = DynamicImage::ImageRgba8(img.clone()).to_rgb8();
            let mut enc = JpegEncoder::new_with_quality(&mut out, vision.jpeg_quality);
            enc.encode_image(&rgb)?;
            Ok((out, "image/jpeg".to_string()))
        }
        "png" => {
            img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)?;
            Ok((out, "image/png".to_string()))
        }
        _ => {
            img.write_to(&mut Cursor::new(&mut out), ImageFormat::WebP)?;
            Ok((out, "image/webp".to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokiyofall_core::TokiyoConfig;
    use tokiyofall_platform::{mock::MockPlatform, PlatformBackend};

    #[test]
    fn observation_encodes_webp_and_masks_secure_fields() {
        let cfg = TokiyoConfig::default();
        let policy = SafetyPolicy::new(cfg.safety.clone());
        let platform = MockPlatform::default();
        let frame = platform.capture_screen().unwrap();
        let els = platform.extract_ax_tree(40).unwrap();

        let obs = prepare_observation(&frame, &els, &cfg.vision, &policy, true, true, None).unwrap();
        assert_eq!(obs.redacted_regions, 1);
        assert!(obs.image_base64.is_some());
        assert_eq!(obs.mime_type.as_deref(), Some("image/jpeg"));
        assert!(obs.ax_legend.contains("[1] AXButton \"Search\""));

        let mut webp_vision = cfg.vision.clone();
        webp_vision.image_format = "webp".into();
        let obs_webp =
            prepare_observation(&frame, &els, &webp_vision, &policy, true, false, None).unwrap();
        assert_eq!(obs_webp.mime_type.as_deref(), Some("image/webp"));
    }
}
