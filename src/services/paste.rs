//! Pastes the lower face of a Ditto render onto the avatar's own frame (Python
//! LiveTalking/avatars/ditto/paste.py, whose measurements and constants this keeps).
//!
//! Only the area from below the nose to the chin is Ditto's: an ellipse in Ditto's crop space,
//! feathered, placed per frame by the same `m_c2o` (crop → frame) that places the render. Ditto
//! renders from a 256 px face crop and its 512 render is enlarged ~1.75x onto the frame, so pasted
//! as it is the area has none of the frame's skin texture and soft lips and teeth (Laplacian
//! variance 17 against the frame's 56). `restore_detail` gives it back: where the render agrees
//! with the frame at low frequency (still skin, nose, chin) the frame's own fine detail is used;
//! where they differ, the render's own detail, raised by DETAIL_GAIN. At the upper lip the
//! render always wins, since a thin lip line can disappear completely in the low-pass comparison.
//!
//! OpenCV is not available here: the Gaussian blur, area and linear resizes and the affine warps
//! (linear for the mask, cubic for the render) follow OpenCV's definitions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use crate::services::ditto::DittoFrame;

/// The crop size the constants below are measured in.
const REFERENCE: f32 = 512.0;
/// Centre and half axes of the area in the crop: nose to just below the open chin.
const CENTER: (f32, f32) = (254.0, 395.0);
const AXES: (f32, f32) = (95.0, 74.0);
const MASK_SIGMA: f32 = 13.3;
/// frame px: what is "low frequency"
const DETAIL_SIGMA: f32 = 3.0;
/// levels of low-frequency difference at which the frame's detail is ~37% kept
const DETAIL_AGREE: f32 = 14.0;
/// the render's own detail where it moves (1 = as rendered)
const DETAIL_GAIN: f32 = 1.4;

/// An image of `c` interleaved channels as f32.
#[derive(Clone)]
struct Image {
    w: usize,
    h: usize,
    c: usize,
    px: Vec<f32>,
}

impl Image {
    fn new(w: usize, h: usize, c: usize) -> Self {
        Self {
            w,
            h,
            c,
            px: vec![0.0; w * h * c],
        }
    }

    fn at(&self, x: usize, y: usize, k: usize) -> f32 {
        self.px[(y * self.w + x) * self.c + k]
    }
}

/// OpenCV's BORDER_REFLECT_101 index.
fn reflect(i: isize, n: usize) -> usize {
    let n = n as isize;
    if n == 1 {
        return 0;
    }
    let mut i = i;
    while i < 0 || i >= n {
        i = if i < 0 { -i } else { 2 * n - 2 - i };
    }
    i as usize
}

/// Gaussian blur with OpenCV's kernel for `sigma` (radius 3σ for 8-bit images, 4σ for float ones).
fn blur(src: &Image, sigma: f32, eight_bit: bool) -> Image {
    let radius = ((sigma * if eight_bit { 3.0 } else { 4.0 }).round() as usize).max(1);
    let kernel: Vec<f32> = {
        let raw: Vec<f32> = (0..=2 * radius)
            .map(|i| (-((i as f32 - radius as f32).powi(2)) / (2.0 * sigma * sigma)).exp())
            .collect();
        let sum: f32 = raw.iter().sum();
        raw.iter().map(|v| v / sum).collect()
    };
    let (w, h, c) = (src.w, src.h, src.c);
    let taps = 2 * radius + 1;
    // source index of each tap, once per position: no reflection in the inner loops
    let table = |n: usize| -> Vec<usize> {
        (0..n)
            .flat_map(|i| {
                (0..taps).map(move |t| reflect(i as isize + t as isize - radius as isize, n))
            })
            .collect()
    };
    let (xs, ys) = (table(w), table(h));
    let mut across = Image::new(w, h, c);
    for y in 0..h {
        let row = &src.px[y * w * c..(y + 1) * w * c];
        let dst = &mut across.px[y * w * c..(y + 1) * w * c];
        for x in 0..w {
            let at = &xs[x * taps..(x + 1) * taps];
            for k in 0..c {
                dst[x * c + k] = kernel
                    .iter()
                    .zip(at)
                    .map(|(weight, sx)| weight * row[sx * c + k])
                    .sum();
            }
        }
    }
    let mut out = Image::new(w, h, c);
    for y in 0..h {
        let dst = &mut out.px[y * w * c..(y + 1) * w * c];
        for (weight, sy) in kernel.iter().zip(&ys[y * taps..(y + 1) * taps]) {
            let row = &across.px[sy * w * c..(sy + 1) * w * c];
            dst.iter_mut().zip(row).for_each(|(d, v)| *d += weight * v);
        }
    }
    if eight_bit {
        out.px
            .iter_mut()
            .for_each(|v| *v = v.round().clamp(0.0, 255.0));
    }
    out
}

/// OpenCV INTER_AREA downscale: each output pixel the average of the source area it covers.
fn shrink(src: &Image, w: usize, h: usize) -> Image {
    let weights = |from: usize, to: usize| -> Vec<Vec<(usize, f32)>> {
        let scale = from as f32 / to as f32;
        (0..to)
            .map(|i| {
                let (a, b) = (i as f32 * scale, (i + 1) as f32 * scale);
                let mut cover = Vec::new();
                let mut s = a.floor() as usize;
                while (s as f32) < b && s < from {
                    let part = (b.min(s as f32 + 1.0) - a.max(s as f32)).max(0.0);
                    if part > 0.0 {
                        cover.push((s, part / scale));
                    }
                    s += 1;
                }
                cover
            })
            .collect()
    };
    let (xs, ys) = (weights(src.w, w), weights(src.h, h));
    let mut out = Image::new(w, h, src.c);
    for (y, row) in ys.iter().enumerate() {
        for (x, col) in xs.iter().enumerate() {
            for k in 0..src.c {
                let mut acc = 0.0;
                for &(sy, wy) in row {
                    for &(sx, wx) in col {
                        acc += wy * wx * src.at(sx, sy, k);
                    }
                }
                out.px[(y * w + x) * src.c + k] = acc;
            }
        }
    }
    out
}

/// OpenCV INTER_LINEAR resize of a 1-channel image (pixel centres at +0.5).
fn enlarge(src: &Image, w: usize, h: usize) -> Image {
    let coord = |i: usize, from: usize, to: usize| -> (usize, usize, f32) {
        let f = ((i as f32 + 0.5) * from as f32 / to as f32 - 0.5).max(0.0);
        let i0 = (f.floor() as usize).min(from - 1);
        (i0, (i0 + 1).min(from - 1), f - i0 as f32)
    };
    let mut out = Image::new(w, h, 1);
    for y in 0..h {
        let (y0, y1, fy) = coord(y, src.h, h);
        for x in 0..w {
            let (x0, x1, fx) = coord(x, src.w, w);
            let top = src.at(x0, y0, 0) * (1.0 - fx) + src.at(x1, y0, 0) * fx;
            let bottom = src.at(x0, y1, 0) * (1.0 - fx) + src.at(x1, y1, 0) * fx;
            out.px[y * w + x] = top * (1.0 - fy) + bottom * fy;
        }
    }
    out
}

/// The frame's fine detail put back into `render` (both the same area, 3 channels, 0..255).
fn restore_detail(render: &Image, back: &Image, lips: &[f32]) -> Image {
    let low_r = blur(render, DETAIL_SIGMA, true);
    let low_b = blur(back, DETAIL_SIGMA, true);
    let (w, h) = (render.w, render.h);
    let (hw, hh) = ((w / 2).max(1), (h / 2).max(1));
    let (small_r, small_b) = (shrink(&low_r, hw, hh), shrink(&low_b, hw, hh));
    let mut diff = small_r;
    diff.px
        .iter_mut()
        .zip(&small_b.px)
        .for_each(|(r, b)| *r -= b);
    let diff = blur(&diff, DETAIL_SIGMA / 2.0, false);
    let mut agree = Image::new(hw, hh, 1);
    for (i, v) in agree.px.iter_mut().enumerate() {
        let d2: f32 = (0..3).map(|k| diff.px[i * 3 + k].powi(2)).sum();
        *v = (-d2 / (DETAIL_AGREE * DETAIL_AGREE)).exp();
    }
    let agree = enlarge(&agree, w, h);
    let mut out = Image::new(w, h, 3);
    for (i, &lip) in lips.iter().enumerate() {
        for k in 0..3 {
            let j = i * 3 + k;
            let own = (render.px[j] - low_r.px[j]) * DETAIL_GAIN;
            let frame_detail = back.px[j] - low_b.px[j];
            out.px[j] = low_r.px[j] + own + (1.0 - lip) * agree.px[i] * (frame_detail - own);
        }
    }
    out
}

/// The feathered area in a `size` crop and its bounding box (x0, y0, x1, y1) where it is not ~0.
struct Mask {
    size: usize,
    alpha: Vec<f32>,
    bounds: (usize, usize, usize, usize),
}

fn mask(size: usize) -> Arc<Mask> {
    static MASKS: OnceLock<Mutex<HashMap<usize, Arc<Mask>>>> = OnceLock::new();
    let masks = MASKS.get_or_init(Default::default);
    if let Some(mask) = masks.lock().unwrap().get(&size) {
        return mask.clone();
    }
    let scale = size as f32 / REFERENCE;
    let (cx, cy, ax, ay) = (
        CENTER.0 * scale,
        CENTER.1 * scale,
        AXES.0 * scale,
        AXES.1 * scale,
    );
    let mut fill = Image::new(size, size, 1);
    for y in 0..size {
        for x in 0..size {
            if ((x as f32 - cx) / ax).powi(2) + ((y as f32 - cy) / ay).powi(2) <= 1.0 {
                fill.px[y * size + x] = 1.0;
            }
        }
    }
    let alpha = blur(&fill, (MASK_SIGMA * scale).max(0.3), false).px;
    let (mut x0, mut y0, mut x1, mut y1) = (size, size, 0, 0);
    for y in 0..size {
        for x in 0..size {
            if alpha[y * size + x] > 1e-3 {
                (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
            }
        }
    }
    let mask = Arc::new(Mask {
        size,
        alpha,
        bounds: (x0, y0, x1, y1),
    });
    masks.lock().unwrap().insert(size, mask.clone());
    mask
}

/// OpenCV's bicubic weights (A = -0.75) for a sample `t` past the left neighbour.
fn cubic(t: f32) -> [f32; 4] {
    const A: f32 = -0.75;
    let near = |x: f32| ((A + 2.0) * x - (A + 3.0)) * x * x + 1.0;
    let far = |x: f32| ((A * x - 5.0 * A) * x + 8.0 * A) * x - 4.0 * A;
    [far(t + 1.0), near(t), near(1.0 - t), far(2.0 - t)]
}

/// `base` (BGR, `width`×`height`) with the lower face of `crop` (Ditto's `size`×`size` RGB render,
/// placed by its m_c2o) over it; None when the crop cannot be placed. With `detail` the frame's skin
/// texture is put back where the render agrees with it (about half of the ~35 ms; settings 画质).
pub fn paste_lower(
    base: &[u8],
    (width, height): (u32, u32),
    size: usize,
    crop: &DittoFrame,
    detail: bool,
) -> Option<Arc<[u8]>> {
    let (width, height) = (width as usize, height as usize);
    let [a, b, c, d, e, f] = crop.m_c2o;
    let det = a * e - b * d;
    if size == 0 || crop.rgb.len() < size * size * 3 || det.abs() < f32::EPSILON || !det.is_finite()
    {
        return None;
    }
    let mask = mask(size);
    let (mx0, my0, mx1, my1) = mask.bounds;
    if mx0 > mx1 {
        return None;
    }
    // the frame box holding the area (Python _roi)
    let corners = [(mx0, my0), (mx1, my0), (mx0, my1), (mx1, my1)].map(|(x, y)| {
        let (x, y) = (x as f32, y as f32);
        (a * x + b * y + c, d * x + e * y + f)
    });
    let x0 =
        (corners.iter().map(|p| p.0).fold(f32::MAX, f32::min).floor() as isize - 4).max(0) as usize;
    let y0 =
        (corners.iter().map(|p| p.1).fold(f32::MAX, f32::min).floor() as isize - 4).max(0) as usize;
    let x1 = ((corners.iter().map(|p| p.0).fold(f32::MIN, f32::max).ceil() as isize + 4).max(0)
        as usize)
        .min(width);
    let y1 = ((corners.iter().map(|p| p.1).fold(f32::MIN, f32::max).ceil() as isize + 4).max(0)
        as usize)
        .min(height);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (w, h) = (x1 - x0, y1 - y0);

    // the render (cubic, edges repeated) and the mask (linear, 0 outside) at each frame pixel
    let mut render = Image::new(w, h, 3);
    let mut alpha = vec![0.0f32; w * h];
    let mut lips = if detail { vec![0.0; w * h] } else { Vec::new() };
    let scale = REFERENCE / size as f32;
    let mut back = Image::new(w, h, 3);
    let last = size as isize - 1;
    for y in 0..h {
        for x in 0..w {
            let (p, q) = ((x0 + x) as f32 - c, (y0 + y) as f32 - f);
            let (u, v) = ((e * p - b * q) / det, (a * q - d * p) / det);
            let i = y * w + x;
            let src = ((y0 + y) * width + x0 + x) * 3;
            for k in 0..3 {
                back.px[i * 3 + k] = f32::from(base[src + k]);
            }
            let (ui, vi) = (u.floor() as isize, v.floor() as isize);
            let (fu, fv) = (u - ui as f32, v - vi as f32);
            // mask: bilinear, zero outside the crop
            let m = |xx: isize, yy: isize| -> f32 {
                if xx < 0 || yy < 0 || xx > last || yy > last {
                    0.0
                } else {
                    mask.alpha[yy as usize * mask.size + xx as usize]
                }
            };
            alpha[i] = (m(ui, vi) * (1.0 - fu) + m(ui + 1, vi) * fu) * (1.0 - fv)
                + (m(ui, vi + 1) * (1.0 - fu) + m(ui + 1, vi + 1) * fu) * fv;
            // The closed lip seam lies around y=360 in aligned 512px crops. Keep both
            // source colour and fine texture out of it, feathering into surrounding skin.
            let dx = ((u * scale - 256.0).abs() - 56.0).max(0.0);
            let dy = ((v * scale - 360.0).abs() - 22.0).max(0.0);
            let lip = (1.0 - dx.max(dy) / 14.0).max(0.0);
            alpha[i] = alpha[i].max(lip);
            if detail {
                lips[i] = lip;
            }
            if alpha[i] <= 0.0 {
                continue;
            }
            // render: bicubic, BGR from Ditto's RGB, rounded to 8 bits as cv2.warpAffine gives
            let (wu, wv) = (cubic(fu), cubic(fv));
            for k in 0..3 {
                let mut acc = 0.0;
                for (j, wy) in wv.iter().enumerate() {
                    let yy = (vi + j as isize - 1).clamp(0, last) as usize;
                    for (t, wx) in wu.iter().enumerate() {
                        let xx = (ui + t as isize - 1).clamp(0, last) as usize;
                        acc += wy * wx * f32::from(crop.rgb[(yy * size + xx) * 3 + 2 - k]);
                    }
                }
                render.px[i * 3 + k] = acc.round().clamp(0.0, 255.0);
            }
        }
    }
    let detailed = if detail {
        restore_detail(&render, &back, &lips)
    } else {
        render
    };
    let mut out = base.to_vec();
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if alpha[i] <= 0.0 {
                continue;
            }
            let dst = ((y0 + y) * width + x0 + x) * 3;
            for k in 0..3 {
                let bk = back.px[i * 3 + k];
                let blended = bk + alpha[i] * (detailed.px[i * 3 + k] - bk) + 0.5;
                out[dst + k] = blended.clamp(0.0, 255.0) as u8;
            }
        }
    }
    Some(out.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ditto's 512 crop placed at frame (100, 50), scale 1, on a 600×700 frame of 60s; the render is
    /// 200 with a red mark (RGB) at the mouth, crop x 240..268, y 380..410 (Python PasteTest).
    fn paste(m_c2o: [f32; 6]) -> (Vec<u8>, usize) {
        let (w, h) = (600usize, 700usize);
        let frame = vec![60u8; w * h * 3];
        let mut rgb = vec![200u8; 512 * 512 * 3];
        for y in 380..410 {
            for x in 240..268 {
                rgb[(y * 512 + x) * 3..(y * 512 + x) * 3 + 3].copy_from_slice(&[255, 0, 0]);
            }
        }
        let out = paste_lower(
            &frame,
            (w as u32, h as u32),
            512,
            &DittoFrame { m_c2o, rgb },
            true,
        )
        .unwrap();
        (out.to_vec(), w)
    }

    /// A frame of fine skin texture (a checkerboard of 120 and 136) under a flat render of 128 at
    /// AT_100_50: how far the middle of the pasted mouth strays from the render.
    fn texture_in_the_mouth(detail: bool) -> f32 {
        let (w, h) = (600usize, 700usize);
        let frame: Vec<u8> = (0..w * h)
            .flat_map(|i| [if (i % w + i / w) % 2 == 0 { 120 } else { 136 }; 3])
            .collect();
        let rgb = vec![128u8; 512 * 512 * 3];
        let crop = DittoFrame {
            m_c2o: AT_100_50,
            rgb,
        };
        let out = paste_lower(&frame, (w as u32, h as u32), 512, &crop, detail).unwrap();
        // crop x 240..290, y 380..410
        let mut middle = Vec::new();
        for y in 430..460 {
            for x in 340..390 {
                middle.push(f32::from(pixel(&out, w, x, y)[0]));
            }
        }
        mean_abs(&middle, |_| 128.0)
    }

    #[test]
    fn the_frame_skin_texture_comes_back_in_the_mouth() {
        assert!(texture_in_the_mouth(true) > 4.0);
    }

    #[test]
    fn without_detail_the_mouth_is_the_render_as_it_is() {
        assert!(texture_in_the_mouth(false) < 1.0);
    }

    #[test]
    fn the_source_lip_line_cannot_show_through_a_moving_mouth() {
        let mut frame = vec![128u8; 512 * 512 * 3];
        for x in 210..300 {
            let i = (350 * 512 + x) * 3;
            frame[i..i + 3].fill(60);
        }
        let crop = DittoFrame {
            m_c2o: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            rgb: vec![128u8; 512 * 512 * 3],
        };
        for detail in [true, false] {
            let out = paste_lower(&frame, (512, 512), 512, &crop, detail).unwrap();
            for x in 210..300 {
                assert_eq!(pixel(&out, 512, x, 350), [128; 3], "x={x}, detail={detail}");
            }
        }
    }

    fn pixel(out: &[u8], w: usize, x: usize, y: usize) -> [u8; 3] {
        let i = (y * w + x) * 3;
        [out[i], out[i + 1], out[i + 2]]
    }

    const AT_100_50: [f32; 6] = [1.0, 0.0, 100.0, 0.0, 1.0, 50.0];

    #[test]
    fn outside_the_lower_face_is_the_native_frame() {
        let (out, w) = paste(AT_100_50);
        assert!(
            out[..330 * w * 3].iter().all(|&v| v == 60),
            "above the nose and its feather"
        );
        assert!(
            out[560 * w * 3..].iter().all(|&v| v == 60),
            "the neck and collar"
        );
    }

    #[test]
    fn the_mouth_shows_the_render() {
        let (out, w) = paste(AT_100_50);
        // crop (254, 395) is frame (354, 445): inside the red mark; crop (290, 395) is plain render
        assert_eq!(pixel(&out, w, 354, 445), [0, 0, 255]);
        assert_eq!(pixel(&out, w, 390, 445), [200, 200, 200]);
    }

    #[test]
    fn the_area_follows_the_crop() {
        let (out, w) = paste([1.0, 0.0, 150.0, 0.0, 1.0, 50.0]);
        assert_eq!(pixel(&out, w, 404, 445), [0, 0, 255]);
        assert_eq!(pixel(&out, w, 354, 445), [200, 200, 200]);
    }

    /// Textured skin, 160×120: noise of σ 12 around 128 (Python DetailTest).
    fn skin() -> Image {
        let mut state = 12345u64;
        let mut noise = || {
            // a sum of 12 uniforms: close enough to a normal draw
            (0..12)
                .map(|_| {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    (state >> 33) as f32 / (1u64 << 31) as f32
                })
                .sum::<f32>()
                - 6.0
        };
        let mut back = Image::new(160, 120, 3);
        back.px
            .iter_mut()
            .for_each(|v| *v = (128.0 + 12.0 * noise()).round().clamp(0.0, 255.0));
        back
    }

    fn mean_abs(a: &[f32], b: impl Fn(usize) -> f32) -> f32 {
        a.iter()
            .enumerate()
            .map(|(i, v)| (v - b(i)).abs())
            .sum::<f32>()
            / a.len() as f32
    }

    #[test]
    fn where_the_render_agrees_the_frame_detail_comes_back() {
        let back = skin();
        let soft = blur(&back, 2.0, true); // what Ditto gives: the same skin, softened
        let out = restore_detail(&soft, &back, &vec![0.0; back.w * back.h]);
        assert!(
            mean_abs(&out.px, |i| back.px[i]) < 2.0,
            "{}",
            mean_abs(&out.px, |i| back.px[i])
        );
    }

    #[test]
    fn where_the_render_differs_it_is_kept() {
        let back = skin();
        let mut render = back.clone();
        render.px.iter_mut().for_each(|v| *v = 30.0); // an open mouth where the frame has skin
        let out = restore_detail(&render, &back, &vec![0.0; back.w * back.h]);
        let mut middle = Vec::new();
        for y in 40..80 {
            for x in 60..100 {
                for k in 0..3 {
                    middle.push(out.at(x, y, k));
                }
            }
        }
        assert!(mean_abs(&middle, |_| 30.0) < 2.0);
    }

    #[test]
    fn the_blur_matches_opencv_on_a_step() {
        // cv2.GaussianBlur of a 0/255 step (8-bit, σ 3) is 128 at the edge and flat far from it
        let mut step = Image::new(40, 1, 1);
        step.px
            .iter_mut()
            .enumerate()
            .for_each(|(x, v)| *v = if x >= 20 { 255.0 } else { 0.0 });
        let out = blur(&step, 3.0, true);
        assert_eq!((out.px[0], out.px[39]), (0.0, 255.0));
        assert!(
            (out.px[19] + out.px[20] - 255.0).abs() <= 1.0
                && out.px[19] < 128.0
                && out.px[20] > 127.0
        );
    }
}
