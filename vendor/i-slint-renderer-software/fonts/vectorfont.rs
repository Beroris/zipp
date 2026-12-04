// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0
//
// Changed for Zipp (see ../ZIPP.md): glyphs are rasterized at the exact font size rather than the
// size cut down to a whole pixel, and on screens under 2x they're fitted to the pixel grid by
// skrifa's automatic hinter first, with light text's edges strengthened (`GlyphLook`).

use core::cell::RefCell;
use core::num::NonZeroU16;

use alloc::rc::Rc;
use alloc::vec::Vec;
use skrifa::MetadataProvider;
use skrifa::outline::{
    DrawSettings, Engine, GlyphStyles, HintingInstance, HintingOptions, OutlinePen, SmoothMode,
    Target,
};

use crate::PhysicalLength;
use crate::fixed::Fixed;
use i_slint_common::sharedfontique::fontique;
use i_slint_core::lengths::PhysicalPx;
use i_slint_core::textlayout::{Glyph, TextShaper};

use super::RenderableVectorGlyph;

// A length in font design space.
struct FontUnit;
type FontLength = euclid::Length<i32, FontUnit>;
type FontScaleFactor = euclid::Scale<f32, FontUnit, PhysicalPx>;

/// Number of horizontal sub-pixel positions a glyph can be placed at. The
/// shaper produces sub-pixel accurate pen positions, but glyph bitmaps live on
/// the integer pixel grid; rendering each glyph at the nearest 1/N pixel bin
/// (instead of snapping the pen to a whole pixel) keeps inter-glyph spacing
/// even. 4 bins (quarter-pixel) is enough to remove the visible unevenness at
/// UI text sizes while keeping the glyph cache small.
pub(crate) const SUBPIXEL_BIN_COUNT: i32 = 4;

/// Cache key includes blob id, font index, pixel size, glyph id, a hash of normalized
/// variation coordinates (so different variable font instances produce distinct cache
/// entries) and the horizontal sub-pixel bin.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphCacheKey {
    /// Font blob id.
    font_blob_id: u64,
    /// Font index within the blob.
    font_index: u32,
    /// Rendered pixel size.
    pixel_size: PhysicalLength,
    /// Glyph id.
    glyph_id: core::num::NonZeroU16,
    /// Hash of the normalized variation coordinates.
    coords_hash: u64,
    /// Horizontal sub-pixel bin.
    subpixel_bin: u8,
    /// The exact size it's drawn at (`f32::to_bits`), which `pixel_size` rounds down.
    raster_size: u32,
    look: GlyphLook,
}

/// How a glyph is drawn for a screen under 2x, where its edges are a good part of it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
pub struct GlyphLook {
    /// Fitted to the pixel grid (vertically) before it's rasterized.
    pub hinted: bool,
    /// Light text, on a dark background: its edges are strengthened, as DirectWrite and Skia
    /// do. Blending coverage in sRGB, as this renderer does, makes a light-on-dark edge pixel
    /// darker than the light it stands for, so light text comes out thin and grey.
    pub light: bool,
}

impl GlyphLook {
    /// How glyphs in `color` are drawn at `scale_factor`.
    pub fn for_text(color: i_slint_core::Color, scale_factor: f32) -> Self {
        let low_dpi = scale_factor < 2.0;
        let luma = 0.2126 * color.red() as f32
            + 0.7152 * color.green() as f32
            + 0.0722 * color.blue() as f32;
        Self { hinted: low_dpi, light: low_dpi && luma > 140.0 }
    }
}

/// Raises the coverage of a light glyph's edge pixels: about a gamma of 1.4, partway to what
/// blending in linear light would give, so stems read solid without the text turning bold.
fn strengthen(alpha: &mut [u8]) {
    static CURVE: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    let curve = CURVE.get_or_init(|| {
        core::array::from_fn(|i| ((i as f32 / 255.0).powf(1.0 / 1.4) * 255.0).round() as u8)
    });
    for a in alpha {
        *a = curve[*a as usize];
    }
}

/// One font at one size and variation, for the hinter, which is costly to set up.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct HinterKey {
    font_blob_id: u64,
    font_index: u32,
    raster_size: u32,
    coords_hash: u64,
}

#[derive(Default)]
struct Hinters {
    /// What the hinter learns from a whole font (its scripts and blue zones), shared by its sizes.
    styles: std::collections::HashMap<(u64, u32), GlyphStyles>,
    /// None where the font can't be hinted: its glyphs are drawn as they are.
    instances: std::collections::HashMap<HinterKey, Option<HintingInstance>>,
}

i_slint_core::thread_local!(static HINTERS: RefCell<Hinters> = RefCell::new(Hinters::default()));

/// Collects a glyph's outline for zeno, in the font's y-up space.
struct ZenoPen(Vec<zeno::Command>);

impl OutlinePen for ZenoPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.push(zeno::Command::MoveTo([x, y].into()));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.push(zeno::Command::LineTo([x, y].into()));
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.0.push(zeno::Command::QuadTo([cx0, cy0].into(), [x, y].into()));
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.push(zeno::Command::CurveTo([cx0, cy0].into(), [cx1, cy1].into(), [x, y].into()));
    }
    fn close(&mut self) {
        self.0.push(zeno::Command::Close);
    }
}

struct RenderableGlyphWeightScale;

impl clru::WeightScale<GlyphCacheKey, RenderableVectorGlyph> for RenderableGlyphWeightScale {
    fn weight(&self, _: &GlyphCacheKey, value: &RenderableVectorGlyph) -> usize {
        value.alpha_map.len()
    }
}

type GlyphCache = clru::CLruCache<
    GlyphCacheKey,
    RenderableVectorGlyph,
    std::collections::hash_map::RandomState,
    RenderableGlyphWeightScale,
>;

i_slint_core::thread_local!(static GLYPH_CACHE: core::cell::RefCell<GlyphCache>  =
    core::cell::RefCell::new(
        clru::CLruCache::with_config(
            clru::CLruCacheConfig::new(core::num::NonZeroUsize::new(1024 * 1024).unwrap())
                .with_scale(RenderableGlyphWeightScale)
        )
    )
);

pub struct VectorFont {
    font_index: u32,
    font_blob: fontique::Blob<u8>,
    swash_key: swash::CacheKey,
    swash_offset: u32,
    ascender: PhysicalLength,
    descender: PhysicalLength,
    height: PhysicalLength,
    pixel_size: PhysicalLength,
    /// The size glyphs are drawn at: the shaper's exact size, where `pixel_size` is whole pixels.
    raster_size: f32,
    x_height: PhysicalLength,
    cap_height: PhysicalLength,
    /// Normalized variation coordinates (F2Dot14, fvar axis order) for variable font rendering.
    normalized_coords: Vec<i16>,
    /// Hash of normalized_coords for use in the glyph cache key.
    coords_hash: u64,
}

fn hash_coords(coords: &[i16]) -> u64 {
    use core::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    coords.hash(&mut hasher);
    hasher.finish()
}

impl VectorFont {
    fn swash_font_ref(&self) -> swash::FontRef<'_> {
        swash::FontRef {
            data: self.font_blob.data(),
            offset: self.swash_offset,
            key: self.swash_key,
        }
    }

    pub fn new(
        font: fontique::QueryFont,
        swash_key: swash::CacheKey,
        swash_offset: u32,
        pixel_size: PhysicalLength,
    ) -> Self {
        Self::new_from_blob_and_index(font.blob, font.index, swash_key, swash_offset, pixel_size)
    }

    pub fn new_from_blob_and_index(
        font_blob: fontique::Blob<u8>,
        font_index: u32,
        swash_key: swash::CacheKey,
        swash_offset: u32,
        pixel_size: PhysicalLength,
    ) -> Self {
        Self::new_from_blob_and_index_with_coords(
            font_blob,
            font_index,
            swash_key,
            swash_offset,
            pixel_size,
            &[],
        )
    }

    pub fn new_from_blob_and_index_with_coords(
        font_blob: fontique::Blob<u8>,
        font_index: u32,
        swash_key: swash::CacheKey,
        swash_offset: u32,
        pixel_size: PhysicalLength,
        normalized_coords: &[i16],
    ) -> Self {
        let face = skrifa::FontRef::from_index(font_blob.data(), font_index).unwrap();

        let skrifa_coords: Vec<skrifa::instance::NormalizedCoord> = normalized_coords
            .iter()
            .map(|&c| skrifa::instance::NormalizedCoord::from_bits(c))
            .collect();
        let location = skrifa::instance::LocationRef::new(&skrifa_coords);

        let metrics = face.metrics(skrifa::instance::Size::unscaled(), location);

        let ascender = FontLength::new(metrics.ascent as _);
        let descender = FontLength::new(metrics.descent as _);
        let height = FontLength::new((metrics.ascent - metrics.descent) as _);
        let x_height = FontLength::new(metrics.x_height.unwrap_or_default() as _);
        let cap_height = FontLength::new(metrics.cap_height.unwrap_or_default() as _);
        let units_per_em = metrics.units_per_em;
        let scale = FontScaleFactor::new(pixel_size.get() as f32 / units_per_em as f32);
        let coords_hash = hash_coords(normalized_coords);
        Self {
            font_index,
            font_blob,
            swash_key,
            swash_offset,
            ascender: (ascender.cast() * scale).cast(),
            descender: (descender.cast() * scale).cast(),
            height: (height.cast() * scale).cast(),
            pixel_size,
            raster_size: pixel_size.get() as f32,
            x_height: (x_height.cast() * scale).cast(),
            cap_height: (cap_height.cast() * scale).cast(),
            normalized_coords: normalized_coords.to_vec(),
            coords_hash,
        }
    }

    /// Draws glyphs at `size` exactly, where the font's metrics stay in whole pixels. The shaper
    /// spaces glyphs for the exact size, so they have to be drawn at it too: a 12.5px label would
    /// otherwise come out at 12px with 12.5px gaps.
    pub fn with_raster_size(mut self, size: f32) -> Self {
        if size > 0.0 {
            self.raster_size = size;
        }
        self
    }

    /// The glyph's outline at `raster_size`, fitted to the pixel grid by the automatic hinter in
    /// its light mode: only vertically, so the baseline, x-height and horizontal strokes land on
    /// whole pixels while shapes and spacing stay as designed. That's what keeps small text crisp
    /// on a 1x screen. It's always the automatic hinter, as FreeType's light mode does, since a
    /// font's own instructions are written for ClearType and black-and-white pixels.
    fn render_hinted(
        &self,
        glyph_id: NonZeroU16,
        offset_x: f32,
    ) -> Option<(Vec<u8>, zeno::Placement)> {
        let face = skrifa::FontRef::from_index(self.font_blob.data(), self.font_index).ok()?;
        let outlines = face.outline_glyphs();
        let outline = outlines.get(skrifa::GlyphId::new(glyph_id.get().into()))?;
        let mut pen = ZenoPen(Vec::new());
        HINTERS.with(|hinters| {
            let mut hinters = hinters.borrow_mut();
            let key = HinterKey {
                font_blob_id: self.font_blob.id(),
                font_index: self.font_index,
                raster_size: self.raster_size.to_bits(),
                coords_hash: self.coords_hash,
            };
            if !hinters.instances.contains_key(&key) {
                // A handful of fonts and sizes in practice; start over rather than grow forever.
                if hinters.instances.len() >= 64 {
                    hinters.instances.clear();
                }
                let font_key = (key.font_blob_id, key.font_index);
                if hinters.styles.len() >= 16 && !hinters.styles.contains_key(&font_key) {
                    hinters.styles.clear();
                }
                let styles = hinters
                    .styles
                    .entry(font_key)
                    .or_insert_with(|| GlyphStyles::new(&outlines))
                    .clone();
                let coords: Vec<skrifa::instance::NormalizedCoord> = self
                    .normalized_coords
                    .iter()
                    .map(|&c| skrifa::instance::NormalizedCoord::from_bits(c))
                    .collect();
                let options = HintingOptions {
                    engine: Engine::Auto(Some(styles)),
                    target: Target::Smooth {
                        mode: SmoothMode::Light,
                        symmetric_rendering: true,
                        preserve_linear_metrics: true,
                    },
                };
                let instance = HintingInstance::new(
                    &outlines,
                    skrifa::instance::Size::new(self.raster_size),
                    skrifa::instance::LocationRef::new(&coords),
                    options,
                )
                .ok();
                hinters.instances.insert(key, instance);
            }
            let instance = hinters.instances.get(&key)?.as_ref()?;
            outline.draw(DrawSettings::hinted(instance, false), &mut pen).ok()
        })?;
        // Nothing to draw (a space): the usual path deals with it.
        if pen.0.is_empty() {
            return None;
        }
        let offset = zeno::Vector::new(offset_x, 0.0);
        let mut mask = zeno::Mask::new(&pen.0[..]);
        // The same placement swash gives, so hinted and unhinted glyphs line up the same way.
        mask.format(zeno::Format::Alpha)
            .origin(zeno::Origin::BottomLeft)
            .offset(offset)
            .render_offset(offset)
            .inspect(|_, _, _| {});
        Some(mask.render())
    }

    pub fn render_vector_glyph(
        &self,
        glyph_id: core::num::NonZeroU16,
        subpixel_bin: u8,
        look: GlyphLook,
        slint_context: &i_slint_core::SlintContext,
    ) -> Option<RenderableVectorGlyph> {
        GLYPH_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();

            let cache_key = GlyphCacheKey {
                font_blob_id: self.font_blob.id(),
                font_index: self.font_index,
                pixel_size: self.pixel_size,
                glyph_id,
                coords_hash: self.coords_hash,
                subpixel_bin,
                raster_size: self.raster_size.to_bits(),
                look,
            };

            if let Some(entry) = cache.get(&cache_key) {
                return Some(entry.clone());
            }

            let subpixel_offset_x = subpixel_bin as f32 / SUBPIXEL_BIN_COUNT as f32;

            let glyph = {
                let hinted = if look.hinted {
                    self.render_hinted(glyph_id, subpixel_offset_x)
                } else {
                    None
                };
                let (mut data, placement) = match hinted {
                    Some(drawn) => drawn,
                    None => {
                        let font_ref = self.swash_font_ref();
                        let mut ctx = slint_context.swash_scale_context().borrow_mut();
                        let mut scaler = ctx
                            .builder(font_ref)
                            .size(self.raster_size)
                            .normalized_coords(&self.normalized_coords)
                            .build();
                        let image = swash::scale::Render::new(&[swash::scale::Source::Outline])
                            .format(swash::zeno::Format::Alpha)
                            .offset(swash::zeno::Vector::new(subpixel_offset_x, 0.0))
                            .render(&mut scaler, glyph_id.get())?;
                        (image.data, image.placement)
                    }
                };
                if look.light {
                    strengthen(&mut data);
                }

                let alpha_map: Rc<[u8]> = data.into();

                Some(RenderableVectorGlyph {
                    x: Fixed::from_integer(placement.left),
                    y: Fixed::from_integer(placement.top - placement.height as i32),
                    width: PhysicalLength::new(placement.width.try_into().unwrap()),
                    height: PhysicalLength::new(placement.height.try_into().unwrap()),
                    alpha_map,
                    pixel_stride: placement.width.try_into().unwrap(),
                    glyph_origin_x: placement.left as f32,
                })
            };

            if let Some(ref glyph) = glyph {
                cache.put_with_weight(cache_key, glyph.clone()).ok();
            }
            glyph
        })
    }
}

impl TextShaper for VectorFont {
    type LengthPrimitive = i16;
    type Length = PhysicalLength;
    fn shape_text<GlyphStorage: core::iter::Extend<Glyph<PhysicalLength>>>(
        &self,
        text: &str,
        glyphs: &mut GlyphStorage,
    ) {
        let font_ref = self.swash_font_ref();
        let charmap = font_ref.charmap();
        let gm = font_ref.glyph_metrics(&[]);
        let metrics = font_ref.metrics(&[]);
        let scale = self.pixel_size.get() as f32 / metrics.units_per_em as f32;

        glyphs.extend(text.char_indices().map(|(byte_offset, char)| {
            let glyph_id = NonZeroU16::try_from(charmap.map(char)).ok();
            let x_advance = glyph_id.map_or_else(
                || self.pixel_size.get(),
                |id| (gm.advance_width(id.get()) * scale) as _,
            );

            Glyph {
                glyph_id,
                advance: PhysicalLength::new(x_advance),
                text_byte_offset: byte_offset,
                ..Default::default()
            }
        }));
    }

    fn glyph_for_char(&self, ch: char) -> Option<Glyph<PhysicalLength>> {
        let font_ref = self.swash_font_ref();
        let charmap = font_ref.charmap();
        let gm = font_ref.glyph_metrics(&[]);
        let metrics = font_ref.metrics(&[]);
        let scale = self.pixel_size.get() as f32 / metrics.units_per_em as f32;

        NonZeroU16::try_from(charmap.map(ch)).ok().map(|glyph_id| Glyph {
            glyph_id: Some(glyph_id),
            advance: PhysicalLength::new((gm.advance_width(glyph_id.get()) * scale) as _),
            ..Default::default()
        })
    }
}

impl i_slint_core::textlayout::FontMetrics<PhysicalLength> for VectorFont {
    fn ascent(&self) -> PhysicalLength {
        self.ascender
    }

    fn height(&self) -> PhysicalLength {
        self.height
    }

    fn descent(&self) -> PhysicalLength {
        self.descender
    }

    fn x_height(&self) -> PhysicalLength {
        self.x_height
    }

    fn cap_height(&self) -> PhysicalLength {
        self.cap_height
    }
}

impl super::GlyphRenderer for VectorFont {
    fn render_glyph(
        &self,
        glyph_id: core::num::NonZeroU16,
        slint_context: &i_slint_core::SlintContext,
    ) -> Option<super::RenderableGlyph> {
        self.render_vector_glyph(glyph_id, 0, GlyphLook::default(), slint_context).map(|glyph| {
            super::RenderableGlyph {
                x: glyph.x,
                y: glyph.y,
                width: glyph.width,
                height: glyph.height,
                alpha_map: glyph.alpha_map.into(),
                pixel_stride: glyph.pixel_stride,
                sdf: false,
            }
        })
    }

    fn scale_delta(&self) -> super::Fixed<u16, 8> {
        super::Fixed::from_integer(1)
    }
}
