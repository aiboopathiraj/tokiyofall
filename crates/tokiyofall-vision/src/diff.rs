use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::RgbaImage;
use tokiyofall_platform::PlatformBackend;

/// Computes a 64-bit hybrid difference hash (32 horizontal + 32 vertical bits)
/// using bilinear downsampling so both vertical sidebars and horizontal bars trigger diffs.
pub fn compute_dhash(img: &RgbaImage) -> u64 {
    let horiz = image::imageops::resize(img, 9, 4, FilterType::Triangle);
    let vert = image::imageops::resize(img, 8, 5, FilterType::Triangle);
    let mut hash: u64 = 0;
    let mut bit = 0u32;

    for y in 0..4u32 {
        for x in 0..8u32 {
            let left = luma(horiz.get_pixel(x, y).0);
            let right = luma(horiz.get_pixel(x + 1, y).0);
            if left > right {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }

    for y in 0..4u32 {
        for x in 0..8u32 {
            let top = luma(vert.get_pixel(x, y).0);
            let bottom = luma(vert.get_pixel(x, y + 1).0);
            if top > bottom {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }

    hash
}

#[inline]
fn luma(px: [u8; 4]) -> u32 {
    (px[0] as u32 * 299 + px[1] as u32 * 587 + px[2] as u32 * 114) / 1000
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[derive(Debug, Clone)]
pub struct SettleResult {
    pub settled: bool,
    pub changed_from_baseline: bool,
    pub final_dhash: u64,
    pub elapsed_ms: u64,
}

/// Polls local captures until visual motion settles (two consecutive frames below
/// `diff_threshold`) or `timeout_ms` expires, saving LLM tokens during animations.
pub async fn wait_for_visual_settle(
    platform: &dyn PlatformBackend,
    baseline_hash: Option<u64>,
    poll_ms: u64,
    timeout_ms: u64,
    diff_threshold: u32,
) -> SettleResult {
    let start = Instant::now();
    let poll = Duration::from_millis(poll_ms.max(20));
    let timeout = Duration::from_millis(timeout_ms.max(poll_ms));

    let mut prev_hash = baseline_hash;
    let mut stable_streak = 0u8;
    let mut any_change = false;
    let mut latest_hash = baseline_hash.unwrap_or(0);

    loop {
        if let Ok(frame) = platform.capture_settle_frame() {
            let h = compute_dhash(&frame.image);
            latest_hash = h;

            if let Some(base) = baseline_hash {
                if hamming_distance(base, h) > diff_threshold {
                    any_change = true;
                }
            }

            if let Some(p) = prev_hash {
                if hamming_distance(p, h) <= diff_threshold {
                    stable_streak += 1;
                    if stable_streak >= 2 && (any_change || start.elapsed() >= poll * 2) {
                        return SettleResult {
                            settled: true,
                            changed_from_baseline: any_change,
                            final_dhash: h,
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        };
                    }
                } else {
                    stable_streak = 0;
                    any_change = true;
                }
            }
            prev_hash = Some(h);
        }

        if start.elapsed() >= timeout {
            return SettleResult {
                settled: false,
                changed_from_baseline: any_change,
                final_dhash: latest_hash,
                elapsed_ms: start.elapsed().as_millis() as u64,
            };
        }
        tokio::time::sleep(poll).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn dhash_detects_visual_differences() {
        let mut a = RgbaImage::from_pixel(64, 64, Rgba([10, 10, 10, 255]));
        for x in 0..32 {
            for y in 0..32 {
                a.put_pixel(x, y, Rgba([220, 220, 220, 255]));
            }
        }
        let mut b = RgbaImage::from_pixel(64, 64, Rgba([10, 10, 10, 255]));
        for x in 32..64 {
            for y in 32..64 {
                b.put_pixel(x, y, Rgba([220, 220, 220, 255]));
            }
        }
        let ha = compute_dhash(&a);
        let hb = compute_dhash(&b);
        assert_eq!(hamming_distance(ha, ha), 0);
        assert!(hamming_distance(ha, hb) > 10);
    }
}
