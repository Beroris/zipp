// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0
//
// Changed for Zipp (see ZIPP.md): `PixelSnap`, which puts a line drawing's points on the pixel
// grid under 2x so its strokes cover whole pixels.

//! Path rendering support for the software renderer using zeno

use super::PhysicalRect;
use super::draw_functions::{PremultipliedRgbaColor, TargetPixel};
use alloc::vec;
use alloc::vec::Vec;
use zeno::{Cap, Fill, Join, Mask, Stroke, Style};

pub use zeno::Command;

/// The grid a line icon's points are moved onto, so its strokes cover whole pixels. (Zipp)
///
/// Under 2x, a 2px stroke centred a third of the way across a pixel is drawn as three grey
/// pixels instead of two solid ones, which is most of what makes small line icons look blurred.
/// A stroke is centred so that a whole number of pixels is solid: on pixel centres for an odd
/// number, on pixel edges for an even one. A 1.5px stroke gets one solid pixel and a quarter
/// either side, a 2.25px one two and an eighth.
#[derive(Clone, Copy, Debug)]
pub struct PixelSnap {
    /// 0.5 to put points on pixel centres, 0 on pixel edges.
    phase: f32,
}

impl PixelSnap {
    /// For a stroke `width` device pixels wide at `scale_factor`; None where it isn't worth it.
    pub fn for_stroke(width: f32, scale_factor: f32) -> Option<Self> {
        if scale_factor >= 2.0 || width <= 0.0 || width > 4.0 {
            return None;
        }
        // The solid core: rounded down unless the stroke is within a quarter pixel of the next.
        let pixels = (width + 0.25).floor().max(1.0) as i32;
        Some(Self { phase: if pixels % 2 == 1 { 0.5 } else { 0.0 } })
    }

    fn snap(self, p: zeno::Point) -> zeno::Point {
        zeno::Point::new(
            (p.x - self.phase).round() + self.phase,
            (p.y - self.phase).round() + self.phase,
        )
    }
}

/// Convert Slint's PathDataIterator to zeno's Command format
///
/// Zipp: with `snap`, each point a segment ends on is moved onto the pixel grid, and a curve's
/// control points move with the end they belong to, so curves keep their shape.
pub fn convert_path_data_to_zeno(
    path_data: i_slint_core::graphics::PathDataIterator,
    rotation: crate::RotationInfo,
    scale_factor: i_slint_core::lengths::ScaleFactor,
    offset: euclid::Vector2D<f32, i_slint_core::lengths::PhysicalPx>,
    snap: Option<PixelSnap>,
) -> Vec<Command> {
    use crate::Transform as _;
    use i_slint_core::lengths::LogicalPoint;
    use lyon_path::Event;
    let mut commands = Vec::new();

    let convert_point = |p| {
        let p = (LogicalPoint::from_untyped(p) * scale_factor + offset).transformed(rotation);
        zeno::Point::new(p.x, p.y)
    };
    // An end point on the grid, and how far it moved.
    let end_point = |p| {
        let p = convert_point(p);
        match snap {
            Some(snap) => {
                let q = snap.snap(p);
                (q, q - p)
            }
            None => (p, zeno::Vector::ZERO),
        }
    };
    // How far the last end point moved: the next segment's first control point moves with it.
    let mut moved = zeno::Vector::ZERO;

    for event in path_data.iter() {
        match event {
            Event::Begin { at } => {
                let (at, by) = end_point(at);
                moved = by;
                commands.push(Command::MoveTo(at));
            }
            Event::Line { to, .. } => {
                let (to, by) = end_point(to);
                moved = by;
                commands.push(Command::LineTo(to));
            }
            Event::Quadratic { ctrl, to, .. } => {
                let (to, by) = end_point(to);
                let ctrl = convert_point(ctrl) + (moved + by) * 0.5;
                moved = by;
                commands.push(Command::QuadTo(ctrl, to));
            }
            Event::Cubic { ctrl1, ctrl2, to, .. } => {
                let (to, by) = end_point(to);
                let ctrl1 = convert_point(ctrl1) + moved;
                let ctrl2 = convert_point(ctrl2) + by;
                moved = by;
                commands.push(Command::CurveTo(ctrl1, ctrl2, to));
            }
            Event::End { close, .. } => {
                if close {
                    commands.push(Command::Close);
                }
            }
        }
    }

    commands
}

/// Common rendering logic for both filled and stroked paths
fn render_path_with_style<T: TargetPixel>(
    commands: &[Command],
    path_geometry: &PhysicalRect,
    clip_geometry: &PhysicalRect,
    color: PremultipliedRgbaColor,
    style: zeno::Style,
    buffer: &mut impl crate::target_pixel_buffer::TargetPixelBuffer<TargetPixel = T>,
) {
    // The mask needs to be rendered at the full path size
    let path_width = path_geometry.size.width as usize;
    let path_height = path_geometry.size.height as usize;

    if path_width == 0 || path_height == 0 {
        return;
    }

    // Create a buffer for the mask output
    let mut mask_buffer = vec![0u8; path_width * path_height];

    // Render the full path into the mask
    Mask::new(commands)
        .size(path_width as u32, path_height as u32)
        .style(style)
        .render_into(&mut mask_buffer, None);

    // Calculate the intersection region - only apply within clipped area
    // clip_geometry is relative to screen, path_geometry is also relative to screen
    let clip_x_start = clip_geometry.origin.x.max(0) as usize;
    let clip_y_start = clip_geometry.origin.y.max(0) as usize;
    let clip_x_end = (clip_geometry.max_x().max(0) as usize).min(buffer.line_slice(0).len());
    let clip_y_end = (clip_geometry.max_y().max(0) as usize).min(buffer.num_lines());

    let path_x_start = path_geometry.origin.x as isize;
    let path_y_start = path_geometry.origin.y as isize;

    // Apply the mask only within the clipped region
    for screen_y in clip_y_start..clip_y_end {
        let line = buffer.line_slice(screen_y);

        // Calculate the y coordinate in the mask buffer
        let mask_y = screen_y as isize - path_y_start;
        if mask_y < 0 || mask_y >= path_height as isize {
            continue;
        }

        // Iterate the writable portion of the line directly to avoid indexing by loop variable
        let line_slice = &mut line[clip_x_start..clip_x_end];
        for (i, pixel) in line_slice.iter_mut().enumerate() {
            let screen_x = clip_x_start + i;

            // Calculate the x coordinate in the mask buffer
            let mask_x = screen_x as isize - path_x_start;
            if mask_x < 0 || mask_x >= path_width as isize {
                continue;
            }

            let mask_idx = (mask_y as usize) * path_width + (mask_x as usize);
            let coverage = mask_buffer[mask_idx];

            if coverage > 0 {
                // Scale all color components by coverage to maintain premultiplication
                let coverage_factor = coverage as u16;
                let alpha_color = PremultipliedRgbaColor {
                    red: ((color.red as u16 * coverage_factor) / 255) as u8,
                    green: ((color.green as u16 * coverage_factor) / 255) as u8,
                    blue: ((color.blue as u16 * coverage_factor) / 255) as u8,
                    alpha: ((color.alpha as u16 * coverage_factor) / 255) as u8,
                };
                T::blend(pixel, alpha_color);
            }
        }
    }
}

/// Render a filled path
///
/// * `commands` - The path commands to render
/// * `path_geometry` - The full bounding box of the path in screen coordinates
/// * `clip_geometry` - The clipped region where the path should be rendered (intersection of path and clip)
/// * `color` - The color to render the path
/// * `buffer` - The target pixel buffer
pub fn render_filled_path<T: TargetPixel>(
    commands: &[Command],
    path_geometry: &PhysicalRect,
    clip_geometry: &PhysicalRect,
    color: PremultipliedRgbaColor,
    buffer: &mut impl crate::target_pixel_buffer::TargetPixelBuffer<TargetPixel = T>,
) {
    render_path_with_style(
        commands,
        path_geometry,
        clip_geometry,
        color,
        zeno::Style::Fill(Fill::NonZero),
        buffer,
    );
}

/// Render a stroked path
///
/// * `commands` - The path commands to render
/// * `path_geometry` - The full bounding box of the path in screen coordinates
/// * `clip_geometry` - The clipped region where the path should be rendered (intersection of path and clip)
/// * `color` - The color to render the path
/// * `stroke_width` - The width of the stroke
/// * `buffer` - The target pixel buffer
pub fn render_stroked_path<T: TargetPixel>(
    commands: &[Command],
    path_geometry: &PhysicalRect,
    clip_geometry: &PhysicalRect,
    color: PremultipliedRgbaColor,
    stroke_width: f32,
    stroke_line_cap: i_slint_core::items::LineCap,
    stroke_line_join: i_slint_core::items::LineJoin,
    stroke_miter_limit: f32,
    buffer: &mut impl crate::target_pixel_buffer::TargetPixelBuffer<TargetPixel = T>,
) {
    let mut stroke = Stroke::new(stroke_width);
    stroke
        .cap(match stroke_line_cap {
            i_slint_core::items::LineCap::Round => Cap::Round,
            i_slint_core::items::LineCap::Square => Cap::Square,
            i_slint_core::items::LineCap::Butt | _ => Cap::Butt,
        })
        .join(match stroke_line_join {
            i_slint_core::items::LineJoin::Round => Join::Round,
            i_slint_core::items::LineJoin::Bevel => Join::Bevel,
            i_slint_core::items::LineJoin::Miter | _ => Join::Miter,
        })
        .miter_limit(stroke_miter_limit);
    let style = Style::Stroke(stroke);
    render_path_with_style(commands, path_geometry, clip_geometry, color, style, buffer);
}
