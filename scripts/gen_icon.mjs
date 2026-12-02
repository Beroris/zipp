// Draws Zipp's icon from code: the suite's dark rounded tile with two streaks passing each other,
// one orange and one white, each trailing dots. Writes assets/app.ico (and the copy the exe
// embeds), assets/icon.png and assets/icon.svg, and assets/icon-macos.png and assets/icon-ios.png
// for the Apple builds. Run with: node scripts/gen_icon.mjs
import { writeFileSync } from "node:fs";
import { crc32, deflateSync } from "node:zlib";

const at = (p) => new URL(`../${p}`, import.meta.url);

// The design, in a 1024 × 1024 box. Each shape gives the distance from a point to its edge,
// negative inside, and writes itself as SVG.
const dot = (cx, cy, r) => ({
  sd: (x, y) => Math.hypot(x - cx, y - cy) - r,
  svg: (fill) => `<circle cx="${cx}" cy="${cy}" r="${r}" fill="${fill}"/>`,
});
// A line with round ends.
const bar = (x1, y1, x2, y2, w) => ({
  sd: (x, y) => {
    const dx = x2 - x1;
    const dy = y2 - y1;
    const t = Math.max(0, Math.min(1, ((x - x1) * dx + (y - y1) * dy) / (dx * dx + dy * dy)));
    return Math.hypot(x - x1 - dx * t, y - y1 - dy * t) - w / 2;
  },
  svg: (fill) => `<path d="M${x1} ${y1}L${x2} ${y2}" stroke="${fill}" stroke-width="${w}" stroke-linecap="round"/>`,
});

// The tile is the same graphite in every app of the suite. The mark is this app's colour, light
// at the top and deep at the bottom, with one part in white.
const TILE = [[0x2f, 0x2f, 0x36], [0x19, 0x19, 0x1d]];
const WHITE = [0xf4, 0xf4, 0xf5];
const COLOUR = [[0xfd, 0xba, 0x74], [0xf9, 0x73, 0x16]];
// Each part of the mark, and whether it is the white one.
const MARK = [
  [dot(296, 412, 30), false],
  [dot(400, 412, 44), false],
  [bar(524, 412, 704, 412, 112), false],
  [bar(320, 612, 500, 612, 112), true],
  [dot(624, 612, 44), true],
  [dot(728, 612, 30), true],
];
// The smallest dots vanish below 32px, so the smallest sizes keep one bigger dot in each trail.
const SMALL_MARK = [
  [dot(318, 412, 52), false],
  [bar(486, 412, 700, 412, 116), false],
  [bar(324, 612, 538, 612, 116), true],
  [dot(706, 612, 52), true],
];

// How the tile sits in the square, and how big the mark is drawn.
const LAYOUTS = {
  normal: { inset: 72, scale: 1.1, hairlines: true, mark: MARK },
  // 24px and below: the tile fills more of the square and the mark is bolder, with no hairlines.
  small: { inset: 28, scale: 1.22, hairlines: false, mark: SMALL_MARK },
  // macOS: the tile at 824 of 1024, as Apple's own icons sit.
  macos: { inset: 100, scale: 1.03, hairlines: true, mark: MARK },
  // iOS: full bleed and square, because iOS rounds the corners itself.
  ios: { inset: 0, scale: 1.28, hairlines: false, mark: MARK, square: true },
};

const clamp = (v) => Math.max(0, Math.min(1, v));
const mix = (a, b, t) => a.map((v, i) => v + (b[i] - v) * clamp(t));
const hex = (c) => `#${c.map((v) => v.toString(16).padStart(2, "0")).join("")}`;

// The icon at `size` pixels, as RGBA with straight alpha.
function render(size, l = size <= 24 ? LAYOUTS.small : LAYOUTS.normal) {
  const unit = size / 1024;
  const side = 1024 - l.inset * 2;
  const radius = l.square ? 0 : Math.round(side * 0.25);
  const out = new Uint8Array(size * size * 4);
  for (let row = 0; row < size; row++) {
    for (let col = 0; col < size; col++) {
      const x = (col + 0.5) / unit;
      const y = (row + 0.5) / unit;
      // How far this point is from the tile's edge.
      const qx = Math.abs(x - 512) - (side / 2 - radius);
      const qy = Math.abs(y - 512) - (side / 2 - radius);
      const edge = Math.hypot(Math.max(qx, 0), Math.max(qy, 0)) + Math.min(Math.max(qx, qy), 0) - radius;
      const inside = clamp(0.5 - edge * unit);
      if (inside === 0) continue;
      let c = mix(TILE[0], TILE[1], (y - l.inset) / side);
      if (l.hairlines) {
        // A thin band just inside the edge: faint all round, brighter at the top, gone by half way down.
        const band = inside - clamp(0.5 - (edge + 4) * unit);
        const lit = 0.16 * (1 - clamp((y - l.inset - 2) / ((side - 4) / 2)));
        c = mix(mix(c, [255, 255, 255], band * 0.07), [255, 255, 255], band * lit);
      }
      // The mark is drawn larger than its numbers, about the middle of the square.
      const mx = (x - 512) / l.scale + 512;
      const my = (y - 512) / l.scale + 512;
      const colour = mix(COLOUR[0], COLOUR[1], (my - 230) / 570);
      for (const [shape, white] of l.mark) c = mix(c, white ? WHITE : colour, 0.5 - shape.sd(mx, my) * l.scale * unit);
      out.set([...c.map(Math.round), Math.round(inside * 255)], (row * size + col) * 4);
    }
  }
  return out;
}

// `opaque` leaves out transparency altogether, which is what iOS asks of an app icon.
function png(size, layout, opaque = false) {
  const rgba = render(size, layout);
  const n = opaque ? 3 : 4; // bytes per pixel
  const stride = size * n + 1;
  const rows = Buffer.alloc(size * stride);
  for (let row = 0; row < size; row++) {
    for (let col = 0; col < size; col++) {
      for (let k = 0; k < n; k++) rows[row * stride + 1 + col * n + k] = rgba[(row * size + col) * 4 + k];
    }
  }
  const chunk = (type, data) => {
    const body = Buffer.concat([Buffer.from(type, "latin1"), data]);
    const whole = Buffer.alloc(body.length + 8);
    whole.writeUInt32BE(data.length, 0);
    body.copy(whole, 4);
    whole.writeUInt32BE(crc32(body), body.length + 4);
    return whole;
  };
  const head = Buffer.alloc(13);
  head.writeUInt32BE(size, 0);
  head.writeUInt32BE(size, 4);
  head[8] = 8; // bits per channel
  head[9] = opaque ? 2 : 6; // RGB, or RGBA
  return Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]), chunk("IHDR", head), chunk("IDAT", deflateSync(rows, { level: 9 })), chunk("IEND", Buffer.alloc(0))]);
}

// One .ico image as a 32-bit bitmap: header, pixels bottom-up as BGRA, then a 1-bit transparency mask.
function bitmap(size) {
  const rgba = render(size);
  const maskRow = Math.ceil(size / 32) * 4;
  const head = Buffer.alloc(40);
  head.writeUInt32LE(40, 0);
  head.writeInt32LE(size, 4);
  head.writeInt32LE(size * 2, 8);
  head.writeUInt16LE(1, 12);
  head.writeUInt16LE(32, 14);
  head.writeUInt32LE(size * size * 4 + maskRow * size, 20);
  const colour = Buffer.alloc(size * size * 4);
  const mask = Buffer.alloc(maskRow * size);
  for (let y = 0; y < size; y++) {
    const row = size - 1 - y;
    for (let x = 0; x < size; x++) {
      const s = (y * size + x) * 4;
      const d = (row * size + x) * 4;
      colour[d] = rgba[s + 2];
      colour[d + 1] = rgba[s + 1];
      colour[d + 2] = rgba[s];
      colour[d + 3] = rgba[s + 3];
      if (rgba[s + 3] === 0) mask[row * maskRow + (x >> 3)] |= 0x80 >> (x & 7);
    }
  }
  return Buffer.concat([head, colour, mask]);
}

// 256px is stored as PNG and the rest as bitmaps, which is what Windows tools expect.
function ico(sizes) {
  const images = sizes.map((size) => (size >= 256 ? png(size) : bitmap(size)));
  const head = Buffer.alloc(6 + 16 * sizes.length);
  head.writeUInt16LE(1, 2);
  head.writeUInt16LE(sizes.length, 4);
  let offset = head.length;
  sizes.forEach((size, i) => {
    const e = 6 + 16 * i;
    head[e] = size >= 256 ? 0 : size;
    head[e + 1] = size >= 256 ? 0 : size;
    head.writeUInt16LE(1, e + 4);
    head.writeUInt16LE(32, e + 6);
    head.writeUInt32LE(images[i].length, e + 8);
    head.writeUInt32LE(offset, e + 12);
    offset += images[i].length;
  });
  return Buffer.concat([head, ...images]);
}

// The same drawing as an SVG, for the README and anywhere else that wants a vector.
function svg() {
  const l = LAYOUTS.normal;
  const side = 1024 - l.inset * 2;
  const radius = Math.round(side * 0.25);
  const hairline = `x="${l.inset + 2}" y="${l.inset + 2}" width="${side - 4}" height="${side - 4}" rx="${radius - 2}"`;
  return `<svg width="1024" height="1024" viewBox="0 0 1024 1024" fill="none" xmlns="http://www.w3.org/2000/svg">
  <defs>
    <linearGradient id="zipp-bg" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="${hex(TILE[0])}"/><stop offset="1" stop-color="${hex(TILE[1])}"/></linearGradient>
    <linearGradient id="zipp-hi" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fff" stop-opacity=".16"/><stop offset=".5" stop-color="#fff" stop-opacity="0"/></linearGradient>
    <linearGradient id="zipp-mk" gradientUnits="userSpaceOnUse" x1="0" y1="230" x2="0" y2="800"><stop offset="0" stop-color="${hex(COLOUR[0])}"/><stop offset="1" stop-color="${hex(COLOUR[1])}"/></linearGradient>
  </defs>
  <rect x="${l.inset}" y="${l.inset}" width="${side}" height="${side}" rx="${radius}" fill="url(#zipp-bg)"/>
  <rect ${hairline} stroke="#fff" stroke-opacity=".07" stroke-width="4"/>
  <rect ${hairline} stroke="url(#zipp-hi)" stroke-width="4"/>
  <g transform="translate(512 512) scale(${l.scale}) translate(-512 -512)">
    ${l.mark.map(([shape, white]) => shape.svg(white ? hex(WHITE) : "url(#zipp-mk)")).join("\n    ")}
  </g>
</svg>
`;
}

const icon = ico([16, 20, 24, 32, 40, 48, 64, 256]);
writeFileSync(at("assets/app.ico"), icon);
writeFileSync(at("platforms/windows/res/app.ico"), icon);
writeFileSync(at("assets/icon.png"), png(256));
writeFileSync(at("assets/icon.svg"), svg());
writeFileSync(at("assets/icon-macos.png"), png(1024, LAYOUTS.macos));
writeFileSync(at("assets/icon-ios.png"), png(1024, LAYOUTS.ios, true));
console.log("wrote assets/app.ico, platforms/windows/res/app.ico, assets/icon.png, assets/icon.svg, assets/icon-macos.png, assets/icon-ios.png");
