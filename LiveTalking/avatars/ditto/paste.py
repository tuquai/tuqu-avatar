"""Paste the lower face of a Ditto render onto the avatar's own frame (--model ditto).

Only the area from below the nose to the chin is Ditto's; eyes, hair and everything else stay the
native frame's pixels, which Ditto's 512 decoder would soften. The area is an ellipse in Ditto's
512x512 crop space, so it moves with the rendered face and is placed per frame by the same M_c2o
(crop → frame) that places the render. Ditto's crop is face-aligned (crop_scale 2.3, see
tools/ditto_register.py), so a fixed ellipse covers the same part of every face.
Ditto's colours are pasted as they are: they are within ~2 levels of the frame's, while a colour
offset fitted per frame on the area's edge (hair, collar) swung by up to 23 levels and flickered.

Detail: Ditto renders from a 256 px face crop and its 512 render is enlarged ~1.75x onto the frame,
so the pasted area had none of the frame's skin texture and soft lips and teeth (Laplacian variance
17 against the frame's 56 on 6fe04e07). Where the render agrees with the frame at low frequency
(still skin, the nose, the chin) the frame's own fine detail is put back; where they differ (the
lips and teeth that move) the render's own detail is kept, raised by DETAIL_GAIN. Back to 53.
"""
import cv2
import numpy as np

SIZE = 512
# centre, half axes in crop space: nose to just below the open chin. Measured on 大肥鱼's 2593
# frames, where an earlier face-space ellipse ((128, 158), (64, 50), sigma 9 in a 256 face square)
# looked right: that square is the crop scaled by 0.676, so the same ellipse is the one below.
LOWER = ((254, 395), (95, 74))
SIGMA = 13.3
DETAIL_SIGMA = 3.0   # frame px: what is "low frequency"
DETAIL_AGREE = 14.0  # levels of low-frequency difference at which the frame's detail is ~37% kept
DETAIL_GAIN = 1.4    # the render's own detail where it moves (1 = as rendered)


def lower_face_mask(center=LOWER[0], axes=LOWER[1], sigma=SIGMA):
    m = np.zeros((SIZE, SIZE), np.float32)
    cv2.ellipse(m, center, axes, 0, 0, 360, 1.0, -1)
    return cv2.GaussianBlur(m, (0, 0), sigma)


# The closed lip seam lies near y=360. Even a thin edge invisible to the low-pass
# comparison must not be copied onto the open mouth. Match src/services/paste.rs.
_y, _x = np.ogrid[:SIZE, :SIZE]
LIPS = np.clip(1 - np.maximum(abs(_x - 256) - 56, abs(_y - 360) - 22) / 14, 0, 1).astype(np.float32)
MASK = np.maximum(lower_face_mask(), LIPS)


def _roi(m_c2o, shape, pad=4):
    """Frame-space box (x0, y0, x1, y1) holding the mask area of the crop placed by m_c2o."""
    ys, xs = np.nonzero(MASK > 1e-3)
    pts = np.array([[xs.min(), ys.min()], [xs.max(), ys.min()], [xs.min(), ys.max()], [xs.max(), ys.max()]],
                   np.float32)
    p = cv2.transform(pts[None], np.asarray(m_c2o, np.float32))[0]
    x0, y0 = np.floor(p.min(0)).astype(int) - pad
    x1, y1 = np.ceil(p.max(0)).astype(int) + pad
    h, w = shape[:2]
    return max(0, x0), max(0, y0), min(w, x1), min(h, y1)


def _shift(m, x0, y0):
    out = np.array(m, np.float32).copy()
    out[0, 2] -= x0
    out[1, 2] -= y0
    return out


def restore_detail(render_u8, back_u8, sigma=DETAIL_SIGMA, agree_levels=DETAIL_AGREE, gain=DETAIL_GAIN, lips=None):
    """The render (uint8 BGR, frame space) as float32 with fine detail: the frame's (`back_u8`) where the
    two agree at low frequency, its own times `gain` where they differ. Blurs run on uint8 and the
    agreement on a half-size image: about 6 ms on a 550x490 area instead of 19."""
    low_r = cv2.GaussianBlur(render_u8, (0, 0), sigma)
    low_b = cv2.GaussianBlur(back_u8, (0, 0), sigma)
    h, w = render_u8.shape[:2]
    half = (max(1, w // 2), max(1, h // 2))
    diff = cv2.subtract(cv2.resize(low_r, half, interpolation=cv2.INTER_AREA).astype(np.float32),
                        cv2.resize(low_b, half, interpolation=cv2.INTER_AREA).astype(np.float32))
    diff = cv2.GaussianBlur(diff, (0, 0), sigma / 2)
    dist2 = cv2.transform(cv2.multiply(diff, diff), np.ones((1, 3), np.float32))
    agree = cv2.exp(dist2 * np.float32(-1.0 / agree_levels ** 2))
    agree = cv2.resize(agree, (w, h), interpolation=cv2.INTER_LINEAR)
    if lips is not None:
        agree *= 1 - lips
    agree = cv2.merge([agree] * 3)
    low_r = low_r.astype(np.float32)
    own = cv2.subtract(render_u8.astype(np.float32), low_r)
    own *= np.float32(gain)
    frame_detail = cv2.subtract(back_u8.astype(np.float32), low_b.astype(np.float32))
    return cv2.add(cv2.add(low_r, own), cv2.multiply(agree, cv2.subtract(frame_detail, own)))


def paste_lower(frame_bgr, render_rgb, m_c2o, detail=True):
    """frame_bgr with the lower face of render_rgb (Ditto's crop, placed by m_c2o crop→frame) over it;
    `detail`: with fine detail restored (restore_detail)."""
    x0, y0, x1, y1 = _roi(m_c2o, frame_bgr.shape)
    if x1 <= x0 or y1 <= y0:
        return frame_bgr
    size = (x1 - x0, y1 - y0)
    m = _shift(m_c2o, x0, y0)
    mask = cv2.warpAffine(MASK, m, size, flags=cv2.INTER_LINEAR)
    render = cv2.warpAffine(np.ascontiguousarray(render_rgb[..., ::-1]), m, size,
                            flags=cv2.INTER_CUBIC if detail else cv2.INTER_LINEAR,
                            borderMode=cv2.BORDER_REPLICATE)
    back_u8 = frame_bgr[y0:y1, x0:x1]
    if detail:
        lips = cv2.warpAffine(LIPS, m, size, flags=cv2.INTER_LINEAR)
        render = restore_detail(render, back_u8, lips=lips)
    else:
        render = render.astype(np.float32)
    back = back_u8.astype(np.float32)
    blended = cv2.add(back, cv2.multiply(cv2.merge([mask] * 3), cv2.subtract(render, back)))
    blended += np.float32(0.5)
    np.clip(blended, 0, 255, out=blended)
    out = frame_bgr.copy()
    out[y0:y1, x0:x1] = blended.astype(np.uint8)
    return out
