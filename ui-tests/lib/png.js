// The pixels of a PNG screenshot, read with Node's own zlib, so that a spec can measure what a
// browser draws where its computed style cannot say: a checkbox in its own look is drawn by the
// engine, and its edge is in no property (finding 35 of the follow-up).
import zlib from 'node:zlib';

/** The channels of a pixel for each colour type this reader takes, at 8 bits a channel. */
const CHANNELS = { 0: 1, 2: 3, 4: 2, 6: 4 };

/** The value Paeth's filter predicts from the pixel to the left, above and above-left. */
function paeth(a, b, c) {
  const p = a + b - c;
  const pa = Math.abs(p - a);
  const pb = Math.abs(p - b);
  const pc = Math.abs(p - c);
  if (pa <= pb && pa <= pc) return a;
  return pb <= pc ? b : c;
}

/**
 * The pixels of `png`, a buffer: `{ width, height, rgb }`, where `rgb(x, y)` gives the pixel's red,
 * green and blue, from 0 to 255. A screenshot holds no transparency, so an alpha channel is left
 * out. It reads the 8-bit, non-interlaced grey, grey with alpha, RGB and RGBA images the browsers
 * write, and throws on any other.
 */
export function readPng(png) {
  const signature = [137, 80, 78, 71, 13, 10, 26, 10];
  if (!signature.every((b, i) => png[i] === b)) throw new Error('not a PNG');
  let at = 8;
  let header = null;
  const data = [];
  while (at < png.length) {
    const length = png.readUInt32BE(at);
    const type = png.toString('latin1', at + 4, at + 8);
    const body = png.subarray(at + 8, at + 8 + length);
    if (type === 'IHDR') {
      header = {
        width: body.readUInt32BE(0),
        height: body.readUInt32BE(4),
        depth: body[8],
        colour: body[9],
        interlace: body[12],
      };
    } else if (type === 'IDAT') {
      data.push(body);
    } else if (type === 'IEND') {
      break;
    }
    at += 12 + length;
  }
  if (!header) throw new Error('a PNG with no header');
  const channels = CHANNELS[header.colour];
  if (header.depth !== 8 || !channels || header.interlace !== 0) {
    throw new Error(`a PNG this reader does not take: depth ${header.depth}, colour type ${header.colour}, interlace ${header.interlace}`);
  }
  const raw = zlib.inflateSync(Buffer.concat(data));
  const stride = header.width * channels;
  const pixels = Buffer.alloc(stride * header.height);
  for (let y = 0; y < header.height; y++) {
    const filter = raw[y * (stride + 1)];
    const line = raw.subarray(y * (stride + 1) + 1, (y + 1) * (stride + 1));
    const out = y * stride;
    for (let i = 0; i < stride; i++) {
      const left = i >= channels ? pixels[out + i - channels] : 0;
      const up = y > 0 ? pixels[out - stride + i] : 0;
      const upLeft = y > 0 && i >= channels ? pixels[out - stride + i - channels] : 0;
      const predicted = [0, left, up, (left + up) >> 1, paeth(left, up, upLeft)][filter];
      if (predicted === undefined) throw new Error(`a PNG line with filter ${filter}`);
      pixels[out + i] = (line[i] + predicted) & 0xff;
    }
  }
  const rgb = (x, y) => {
    const i = y * stride + x * channels;
    return channels < 3 ? [pixels[i], pixels[i], pixels[i]] : [pixels[i], pixels[i + 1], pixels[i + 2]];
  };
  return { width: header.width, height: header.height, rgb };
}

/** The relative luminance of a colour given as red, green and blue from 0 to 255 (WCAG 2). */
function luminance(c) {
  const linear = (v) => {
    const s = v / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2]);
}

/** The contrast of two colours, each red, green and blue from 0 to 255 (WCAG 2). */
export function contrastOf(a, b) {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

/** A colour as `#rrggbb`. */
export const hexOf = (c) => `#${c.map((v) => Math.round(v).toString(16).padStart(2, '0')).join('')}`;

/**
 * The share of the pixels of the middle of image `img`, its central half each way, that stand out
 * by 3 to 1 or more against `fill`: for a ticked box, the tick drawn over its fill.
 */
export function markInside(img, fill) {
  const [x0, x1] = [Math.floor(img.width / 4), Math.ceil((img.width * 3) / 4)];
  const [y0, y1] = [Math.floor(img.height / 4), Math.ceil((img.height * 3) / 4)];
  let marked = 0;
  let all = 0;
  for (let y = y0; y < y1; y++) {
    for (let x = x0; x < x1; x++) {
      all += 1;
      if (contrastOf(img.rgb(x, y), fill) >= 3) marked += 1;
    }
  }
  return all ? marked / all : 0;
}

/**
 * The pixel of image `img` that stands out most against `behind`, the colour the control stands on,
 * and its contrast with it: for a box, its edge when it is unticked, its fill when it is ticked.
 */
export function mostAgainst(img, behind) {
  let best = { ratio: 1, colour: behind };
  for (let y = 0; y < img.height; y++) {
    for (let x = 0; x < img.width; x++) {
      const c = img.rgb(x, y);
      const ratio = contrastOf(c, behind);
      if (ratio > best.ratio) best = { ratio, colour: c };
    }
  }
  return best;
}
