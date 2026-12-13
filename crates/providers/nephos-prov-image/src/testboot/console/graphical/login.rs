//! Recognizes a getty login prompt in a Linux console's framebuffer.

// Glyphs for "login:" from the public-domain console-setup VGA16 and
// Fixed16 fonts. The Linux framebuffer uses eight pixels per cell and
// VGA text mode can add a ninth blank column.
const VGA16: [[u8; 16]; 6] = [
    [
        0, 0, 0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3c, 0, 0, 0, 0,
    ],
    [
        0, 0, 0, 0, 0, 0x7c, 0xc6, 0xc6, 0xc6, 0xc6, 0xc6, 0x7c, 0, 0, 0, 0,
    ],
    [
        0, 0, 0, 0, 0, 0x76, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0x7c, 0x0c, 0xcc, 0x78, 0,
    ],
    [
        0, 0, 0x18, 0x18, 0, 0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3c, 0, 0, 0, 0,
    ],
    [
        0, 0, 0, 0, 0, 0xdc, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0, 0, 0, 0,
    ],
    [0, 0, 0, 0, 0x18, 0x18, 0, 0, 0, 0x18, 0x18, 0, 0, 0, 0, 0],
];
const FIXED16: [[u8; 16]; 6] = [
    [0, 0, 0, 0x18, 8, 8, 8, 8, 8, 8, 8, 8, 8, 0x3e, 0, 0],
    [
        0, 0, 0, 0, 0, 0, 0x3c, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x3c, 0, 0,
    ],
    [
        0, 0, 0, 0, 0, 2, 0x3a, 0x44, 0x44, 0x44, 0x38, 0x20, 0x3c, 0x42, 0x42, 0x3c,
    ],
    [0, 0, 0, 8, 8, 0, 0x18, 8, 8, 8, 8, 8, 8, 0x3e, 0, 0],
    [
        0, 0, 0, 0, 0, 0, 0x5c, 0x62, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0, 0,
    ],
    [0, 0, 0, 0, 0, 0, 0x18, 0x18, 0, 0, 0, 0x18, 0x18, 0, 0, 0],
];

pub(super) fn visible(frame: &[[u8; 4]], width: usize, height: usize) -> bool {
    let pixel = |x: usize, y: usize| &frame[y * width + x][..3];
    for (cell, glyphs) in [(8, &VGA16), (9, &VGA16), (8, &FIXED16), (9, &FIXED16)] {
        let word_width = cell * glyphs.len();
        if width < word_width {
            continue;
        }
        for y in (0..height / 16 * 16).step_by(16) {
            for x in (0..=width - word_width).step_by(cell) {
                let background = pixel(x, y);
                let foreground = pixel(x + 3, y + 3);
                if foreground == background {
                    continue;
                }
                let matches = glyphs.iter().enumerate().all(|(column, glyph)| {
                    glyph.iter().enumerate().all(|(row, &mask)| {
                        (0..cell).all(|bit| {
                            let color = if bit < 8 && (0x80_u8 >> bit) & mask != 0 {
                                foreground
                            } else {
                                background
                            };
                            pixel(x + column * cell + bit, y + row) == color
                        })
                    })
                });
                let blank = |left, right| {
                    (0..16).all(|row| (left..right).all(|col| pixel(col, y + row) == background))
                };
                if matches
                    // Getty writes "login:" alone or after a single hostname.
                    && (x == 0
                        || (x >= 2 * cell
                            && blank(x - cell, x)
                            && (0..x - cell).step_by(cell).all(|left| !blank(left, left + cell))))
                    // Nothing follows except a possible underline cursor.
                    && (2..12).all(|row| (x + word_width..width).all(|col| pixel(col, y + row) == background))
                {
                    return true;
                }
            }
        }
    }
    false
}
