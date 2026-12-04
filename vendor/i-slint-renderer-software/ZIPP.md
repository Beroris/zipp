# Slint's software renderer, changed for Zipp

This is `i-slint-renderer-software` 1.18.1 from crates.io, which the workspace's
`[patch.crates-io]` puts in place of the published crate. Its version has to stay the same as the
`slint` version in the workspace `Cargo.toml`.

## Why

On a 100% or 150% screen, the published renderer drew small text and line icons soft and grey:

- **Text was never hinted.** Geist carries no hinting of its own, so the x-height, baseline and
  horizontal strokes fell part-way across pixels and were smeared over two rows.
- **Light text came out thin.** Coverage is blended in sRGB, which makes a light-on-dark edge
  pixel darker than the light it stands for.
- **Fractional sizes were drawn too small.** A 12.5px label was drawn at 12px with 12.5px spacing.
- **Line icons were blurred.** A 2px stroke centred a third of the way across a pixel is drawn
  as three grey pixels instead of two solid ones.
- **Shadows weren't drawn at all.** `draw_box_shadow` was left empty, so menus and dialogs had only
  their rim to stand apart from what's under them.

## What changed

- `fonts/vectorfont.rs`:
  - Glyphs are drawn at the shaper's exact size (`with_raster_size`).
  - Under 2x, outlines are fitted to the pixel grid by skrifa's automatic hinter, in its light,
    vertical-only mode, before zeno rasterizes them (`render_hinted`). Spacing doesn't change.
  - Light text gets a gamma of about 1.4 on its coverage (`GlyphLook`, `strengthen`).
- `path.rs`: under 2x, a path with a stroke and no fill (a line icon) has its points moved onto
  the pixel grid, so a whole number of pixels of each stroke is solid (`PixelSnap`).
- `lib.rs`: `draw_glyph_run` and `draw_path` pass those through. `draw_box_shadow` draws the
  shape blurred as the GPU renderers blur it (a Gaussian, sigma half the blur), in steps: the shape
  grown a little less each time (up to 13), filled faintly one over another, so that together
  they're as dark as the blur is at each distance from the edge. Filled rather than rings, which
  leave hairline gaps where their edges meet. It stays inside the shadow item's bounding rect, so
  partial redraws clear it. Inset shadows aren't drawn.
- `rustfmt.toml`: Slint's style, which formats the published sources unchanged.

At 2x and above, text and icons are drawn as published, apart from the exact font size; shadows are
drawn at every scale.

## Moving to a newer Slint

Copy the new version's crate from `~/.cargo/registry/src/*/i-slint-renderer-software-<version>`
over this folder, leaving out `Cargo.lock`, `Cargo.toml.orig`, `.cargo-ok` and
`.cargo_vcs_info.json`. Then make the same changes again: diff this folder against the 1.18.1
registry copy to see them all. Each change is marked with a "Zipp" comment.

Licensed as the rest of Slint: see `LICENSES/`. Zipp uses it under GPL-3.0-only.
