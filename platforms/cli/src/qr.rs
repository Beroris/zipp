//! QR codes drawn in a terminal, two rows of modules to a line of text.
//!
//! The colours are set outright, black on white, rather than left to the terminal: on a dark
//! terminal a code drawn in its own colours comes out inverted, which many scanners can't read.

use qrcode::{Color, EcLevel, QrCode};

const QUIET: usize = 2;

pub fn draw(text: &str) -> String {
    let Ok(code) = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::L) else { return String::new() };
    let w = code.width();
    let dark = |x: usize, y: usize| -> bool {
        // Coordinates include the quiet zone around the code.
        if x < QUIET || y < QUIET || x >= w + QUIET || y >= w + QUIET {
            return false;
        }
        code[(x - QUIET, y - QUIET)] == Color::Dark
    };
    let size = w + 2 * QUIET;
    let mut out = String::new();
    for y in (0..size).step_by(2) {
        // Black text on a bright white background.
        out.push_str("\x1b[30;107m");
        for x in 0..size {
            out.push(match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_code_is_square_with_its_margin() {
        let s = super::draw("zipp://add?d=AAAA");
        let lines: Vec<&str> = s.lines().collect();
        let width = lines[0].trim_start_matches("\x1b[30;107m").trim_end_matches("\x1b[0m").chars().count();
        assert_eq!(lines.len(), width.div_ceil(2));
    }
}
