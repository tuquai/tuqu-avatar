// Has the camera's picture changed, or only shaken? (web/camera.js samples the preview every few seconds.)
//
// 1. The frame is drawn at SAMPLE_W x SAMPLE_H, turned to grey and blurred a little (sensor noise, sub-pixel shifts).
// 2. The shake is taken out: the integer shift of up to MAX_SHIFT px that best lines the frame up with the baseline
//    (least mean absolute difference of the two pictures, each with its own mean and contrast taken out, so a change
//    of exposure does not move it).
// 3. The lined-up pictures are compared cell by cell with the structure term of SSIM (Wang et al. 2004), which
//    ignores brightness and contrast: a cell's dissimilarity is (1 - cs) / 2, 0 the same, 1 the opposite.
// 4. Colour, which the structure term cannot see: each cell's mean chroma (Cb, Cr) moves; the median move of all the
//    cells is the white balance drifting, and a cell that moves CHROMA more than that is a coloured thing come or gone.
//    A median move of CHROMA_ALL or more (the whole picture another colour) is a change as well.
// 5. A change is one cell over CELL (a sheet of paper, an object held up, writing), the mean over MEAN (another
//    room, the camera turned away) or a colour change. SceneTracker then only counts a change the next sample
//    confirms: the next frame still differs from the baseline and is the same as the last one, so a hand passing and
//    a camera still moving are not changes.
export const SAMPLE_W = 64, SAMPLE_H = 48;
export const MAX_SHIFT = 5;  // px of SAMPLE_W: 8% of the width, more than a hand-held phone shakes
export const CELL = 0.25, MEAN = 0.1;  // measured on test scenes: no change <= 0.17 (a 5 px shake), a change >= 0.43
export const CHROMA = 40, CHROMA_ALL = 40;  // of Cb/Cr (0-255): white balance drifts by 5-15
const CELL_PX = 8, C2 = (0.03 * 255) ** 2;

// {y: grey with a 3x3 box blur, cb, cr} as Float32Arrays of SAMPLE_W x SAMPLE_H, from RGBA
export function prepare(rgba) {
  const n = SAMPLE_W * SAMPLE_H, grey = new Float32Array(n), y = new Float32Array(n);
  const cb = new Float32Array(n), cr = new Float32Array(n);
  for (let i = 0; i < n; i++) {
    const r = rgba[i * 4], g = rgba[i * 4 + 1], b = rgba[i * 4 + 2];
    grey[i] = 0.299 * r + 0.587 * g + 0.114 * b;
    cb[i] = -0.1687 * r - 0.3313 * g + 0.5 * b;
    cr[i] = 0.5 * r - 0.4187 * g - 0.0813 * b;
  }
  for (let v = 0; v < SAMPLE_H; v++) {
    for (let u = 0; u < SAMPLE_W; u++) {
      let sum = 0, count = 0;
      for (let q = Math.max(0, v - 1); q <= Math.min(SAMPLE_H - 1, v + 1); q++) {
        for (let p = Math.max(0, u - 1); p <= Math.min(SAMPLE_W - 1, u + 1); p++) { sum += grey[q * SAMPLE_W + p]; count++; }
      }
      y[v * SAMPLE_W + u] = sum / count;
    }
  }
  return { y, cb, cr };
}

const median = (values) => { const s = [...values].sort((p, q) => p - q); return s[s.length >> 1]; };

function standardized(img) {
  let mean = 0;
  for (const v of img) mean += v;
  mean /= img.length;
  let variance = 0;
  for (const v of img) variance += (v - mean) ** 2;
  const sd = Math.sqrt(variance / img.length) || 1, out = new Float32Array(img.length);
  for (let i = 0; i < img.length; i++) out[i] = (img[i] - mean) / sd;
  return out;
}

// [dx, dy] with b(x, y) ~ a(x + dx, y + dy), over the inner area both pictures share at every shift
function bestShift(a, b) {
  const sa = standardized(a), sb = standardized(b), m = MAX_SHIFT;
  let best = [0, 0], bestCost = Infinity;
  for (let dy = -m; dy <= m; dy++) {
    for (let dx = -m; dx <= m; dx++) {
      let cost = 0;
      for (let y = m; y < SAMPLE_H - m; y++) {
        const rowA = (y + dy) * SAMPLE_W + dx, rowB = y * SAMPLE_W;
        for (let x = m; x < SAMPLE_W - m; x++) cost += Math.abs(sa[rowA + x] - sb[rowB + x]);
      }
      if (cost < bestCost - 1e-6 || (Math.abs(cost - bestCost) <= 1e-6 && Math.abs(dx) + Math.abs(dy) < Math.abs(best[0]) + Math.abs(best[1]))) {
        bestCost = cost; best = [dx, dy];
      }
    }
  }
  return best;
}

// {changed, shift, cell (the largest structural dissimilarity), mean, chroma (the largest local colour move),
// chromaAll (the colour move of the whole picture)}: b against the baseline a (both from prepare())
export function compare(a, b) {
  const shift = bestShift(a.y, b.y), [dx, dy] = shift, m = MAX_SHIFT;
  const cells = [], moves = [];
  for (let y0 = m; y0 + CELL_PX <= SAMPLE_H - m; y0 += CELL_PX) {
    for (let x0 = m; x0 + CELL_PX <= SAMPLE_W - m; x0 += CELL_PX) {
      let ma = 0, mb = 0, cba = 0, cbb = 0, cra = 0, crb = 0;
      const n = CELL_PX * CELL_PX;
      for (let y = y0; y < y0 + CELL_PX; y++) {
        for (let x = x0; x < x0 + CELL_PX; x++) {
          const ia = (y + dy) * SAMPLE_W + x + dx, ib = y * SAMPLE_W + x;
          ma += a.y[ia]; mb += b.y[ib]; cba += a.cb[ia]; cbb += b.cb[ib]; cra += a.cr[ia]; crb += b.cr[ib];
        }
      }
      ma /= n; mb /= n;
      let va = 0, vb = 0, cov = 0;
      for (let y = y0; y < y0 + CELL_PX; y++) {
        for (let x = x0; x < x0 + CELL_PX; x++) {
          const pa = a.y[(y + dy) * SAMPLE_W + x + dx] - ma, pb = b.y[y * SAMPLE_W + x] - mb;
          va += pa * pa; vb += pb * pb; cov += pa * pb;
        }
      }
      va /= n; vb /= n; cov /= n;
      cells.push((1 - (2 * cov + C2) / (va + vb + C2)) / 2);
      moves.push([(cbb - cba) / n, (crb - cra) / n]);
    }
  }
  const cell = Math.max(...cells), mean = cells.reduce((s, v) => s + v, 0) / cells.length;
  const drift = [median(moves.map((v) => v[0])), median(moves.map((v) => v[1]))];
  const chroma = Math.max(...moves.map(([p, q]) => Math.hypot(p - drift[0], q - drift[1])));
  const chromaAll = Math.hypot(...drift);
  return { changed: cell >= CELL || mean >= MEAN || chroma >= CHROMA || chromaAll >= CHROMA_ALL,
           shift, cell, mean, chroma, chromaAll };
}

// push(rgba) of each sample: 'baseline' (the first), 'same', 'pending' (differs, not confirmed yet) or 'changed' (the
// new picture is the baseline now). matches(rgba): is this the scene of the baseline (e.g. the one last described)?
export class SceneTracker {
  constructor() { this.baseline = null; this.candidate = null; }

  push(rgba) {
    const now = prepare(rgba);
    if (!this.baseline) { this.baseline = now; return 'baseline'; }
    if (!compare(this.baseline, now).changed) { this.candidate = null; return 'same'; }
    if (this.candidate && !compare(this.candidate, now).changed) {
      this.baseline = now; this.candidate = null;
      return 'changed';
    }
    this.candidate = now;
    return 'pending';
  }

  matches(rgba) {
    return !!this.baseline && !compare(this.baseline, prepare(rgba)).changed;
  }

  reset() { this.baseline = null; this.candidate = null; }
}
