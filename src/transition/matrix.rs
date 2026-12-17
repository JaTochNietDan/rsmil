//! SMIL 3.0 §11.10.5. The recommendation specifies the traversal order
//! but leaves the resolution to the renderer. One 8×8 tile fits in a u64.
use eframe::egui::{Rect, vec2};

#[derive(Clone, Copy)]
enum Order {
    Snake,
    Diagonal,
    Spiral,
    Parallel,
    Opposite,
    ParallelDiagonal,
    TwoBox,
    FourBox,
    Waterfall,
}

#[derive(Debug)]
pub(super) struct Matrix {
    pub steps: u8,
    ranks: [u8; 64],
}

use Order::*;

// Clockwise, starting in the upper left. Each inner ring starts after
// all cells in its enclosing rings, including for rectangular boxes.
const fn spiral(x: u8, y: u8, width: u8, height: u8) -> u8 {
    let mut inset = 0;
    while x > inset && y > inset && x + inset + 1 < width && y + inset + 1 < height {
        inset += 1;
    }
    let w = width - 2 * inset;
    let h = height - 2 * inset;
    let (x, y) = (x - inset, y - inset);
    width * height - w * h
        + if y == 0 {
            x
        } else if x == w - 1 {
            w - 1 + y
        } else if y == h - 1 {
            w + h - 2 + (w - 1 - x)
        } else {
            2 * (w - 1) + h - 1 + (h - 1 - y)
        }
}

const fn diagonal(x: u8, y: u8) -> u8 {
    let line = x + y;
    let (first, len, left) = if line < 8 {
        (line * (line + 1) / 2, line + 1, 0)
    } else {
        let len = 15 - line;
        (64 - len * (len + 1) / 2, len, line - 7)
    };
    let offset = x - left;
    first
        + if line.is_multiple_of(2) {
            offset
        } else {
            len - 1 - offset
        }
}

const fn snake(x: u8, y: u8) -> u8 {
    y * 8 + if y.is_multiple_of(2) { x } else { 7 - x }
}

const fn matrix(order: Order, transpose: bool, right: bool, bottom: bool) -> Matrix {
    let mut result = Matrix {
        steps: 0,
        ranks: [0; 64],
    };
    let mut i = 0;
    while i < 64 {
        let mut x = i % 8;
        let mut y = i / 8;
        if right {
            x = 7 - x;
        }
        if bottom {
            y = 7 - y;
        }
        if transpose {
            (x, y) = (y, x);
        }
        let rank = match order {
            Snake => snake(x, y),
            Diagonal => diagonal(x, y),
            Spiral => spiral(x, y, 8, 8),
            Parallel | Opposite => {
                let column = if x >= 4 { 7 - x } else { x };
                let row = if x >= 4 && matches!(order, Opposite) {
                    7 - y
                } else {
                    y
                };
                snake(row, column)
            }
            ParallelDiagonal => {
                let d = diagonal(x, y);
                if d < 32 { d } else { 63 - d }
            }
            TwoBox => spiral(y, if x < 4 { x } else { 7 - x }, 8, 4),
            FourBox => spiral(
                if y < 4 { y } else { 7 - y },
                if x < 4 { x } else { 7 - x },
                4,
                4,
            ),
            // Stagger successive streams by half a cell.
            Waterfall => 2 * y + x,
        };
        result.ranks[i as usize] = rank;
        if result.steps <= rank {
            result.steps = rank + 1;
        }
        i += 1;
    }
    result
}

// First entry for each family is its SMIL default subtype.
#[rustfmt::skip]
static PATTERNS: &[(&str,&str,Matrix)] = &[
    ("snakeWipe", "topLeftHorizontal", matrix(Snake, false, false, false)),
    ("snakeWipe", "topLeftVertical", matrix(Snake, true, false, false)),
    ("snakeWipe", "topLeftDiagonal", matrix(Diagonal, false, false, false)),
    ("snakeWipe", "topRightDiagonal", matrix(Diagonal, false, true, false)),
    ("snakeWipe", "bottomRightDiagonal", matrix(Diagonal, false, true, true)),
    ("snakeWipe", "bottomLeftDiagonal", matrix(Diagonal, false, false, true)),
    ("spiralWipe", "topLeftClockwise", matrix(Spiral, false, false, false)),
    ("spiralWipe", "topRightClockwise", matrix(Spiral, true, true, false)),
    ("spiralWipe", "bottomRightClockwise", matrix(Spiral, false, true, true)),
    ("spiralWipe", "bottomLeftClockwise", matrix(Spiral, true, false, true)),
    ("spiralWipe", "topLeftCounterClockwise", matrix(Spiral, true, false, false)),
    ("spiralWipe", "topRightCounterClockwise", matrix(Spiral, false, true, false)),
    ("spiralWipe", "bottomRightCounterClockwise", matrix(Spiral, true, true, true)),
    ("spiralWipe", "bottomLeftCounterClockwise", matrix(Spiral, false, false, true)),
    ("parallelSnakesWipe", "verticalTopSame", matrix(Parallel, false, false, false)),
    ("parallelSnakesWipe", "verticalBottomSame", matrix(Parallel, false, false, true)),
    ("parallelSnakesWipe", "verticalTopLeftOpposite", matrix(Opposite, false, false, false)),
    ("parallelSnakesWipe", "verticalBottomLeftOpposite", matrix(Opposite, false, false, true)),
    ("parallelSnakesWipe", "horizontalLeftSame", matrix(Parallel, true, false, false)),
    ("parallelSnakesWipe", "horizontalRightSame", matrix(Parallel, true, true, false)),
    ("parallelSnakesWipe", "horizontalTopLeftOpposite", matrix(Opposite, true, false, false)),
    ("parallelSnakesWipe", "horizontalTopRightOpposite", matrix(Opposite, true, true, false)),
    ("parallelSnakesWipe", "diagonalBottomLeftOpposite", matrix(ParallelDiagonal, false, false, false)),
    ("parallelSnakesWipe", "diagonalTopLeftOpposite", matrix(ParallelDiagonal, false, true, false)),
    ("boxSnakesWipe", "twoBoxTop", matrix(TwoBox, false, false, false)),
    ("boxSnakesWipe", "twoBoxBottom", matrix(TwoBox, false, false, true)),
    ("boxSnakesWipe", "twoBoxLeft", matrix(TwoBox, true, false, false)),
    ("boxSnakesWipe", "twoBoxRight", matrix(TwoBox, true, true, false)),
    ("boxSnakesWipe", "fourBoxVertical", matrix(FourBox, false, false, false)),
    ("boxSnakesWipe", "fourBoxHorizontal", matrix(FourBox, true, false, false)),
    ("waterfallWipe", "verticalLeft", matrix(Waterfall, false, false, false)),
    ("waterfallWipe", "verticalRight", matrix(Waterfall, false, true, false)),
    ("waterfallWipe", "horizontalLeft", matrix(Waterfall, true, false, false)),
    ("waterfallWipe", "horizontalRight", matrix(Waterfall, true, true, false)),
];

impl Matrix {
    pub fn find(kind: &str, subtype: &str) -> Option<&'static Self> {
        PATTERNS
            .iter()
            .find(|(ty, sub, _)| *ty == kind && (subtype.is_empty() || *sub == subtype))
            .map(|(_, _, matrix)| matrix)
    }

    pub fn mask(&self, progress: f32, reverse: bool, out: bool) -> u64 {
        let count = (progress * f32::from(self.steps)).round() as u8;
        let mut mask = 0u64;
        for (i, &rank) in self.ranks.iter().enumerate() {
            let rank = if reverse { self.steps - 1 - rank } else { rank };
            mask |= u64::from((rank < count) != out) << i;
        }
        mask
    }
}

// Greedily merge adjacent cells. A horizontal snake needs at most two
// clip rectangles per tile, even when almost all cells are visible.
pub(super) fn blocks(mut mask: u64, bounds: Rect) -> impl Iterator<Item = Rect> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let bit = mask.trailing_zeros();
        let (x, y) = (bit % 8, bit / 8);
        let width = (mask >> bit).trailing_ones().min(8 - x);
        let mut strip = ((1u64 << width) - 1) << bit;
        let mut end = y;
        while strip != 0 && mask & strip == strip {
            mask ^= strip;
            strip <<= 8;
            end += 1;
        }
        let point = |a, b| bounds.lerp_inside(vec2(a as f32 / 8., b as f32 / 8.));
        Some(Rect::from_min_max(point(x, y), point(x + width, end)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::pos2;

    #[test]
    fn every_step_is_disjoint_complete_and_reversible() {
        let bounds = Rect::from_min_max(pos2(0., 0.), pos2(8., 8.));
        let mut unique = std::collections::HashSet::new();
        for &(family, subtype, ref pattern) in PATTERNS {
            assert!(unique.insert(pattern.ranks), "{family} {subtype}");
            let count = match family {
                "snakeWipe" | "spiralWipe" => 1,
                "parallelSnakesWipe" => 2,
                "boxSnakesWipe" if subtype.starts_with("four") => 4,
                "boxSnakesWipe" => 2,
                _ => 0,
            };
            for reverse in [false, true] {
                let mut last = 0;
                for step in 0..=pattern.steps {
                    let p = f32::from(step) / f32::from(pattern.steps);
                    let mask = pattern.mask(p, reverse, false);
                    assert_eq!(mask, !pattern.mask(p, reverse, true));
                    assert_eq!(mask, pattern.mask(1. - p, !reverse, true));
                    assert_eq!(mask & last, last);
                    if step > 0 {
                        assert_ne!(mask, last);
                        if count > 0 {
                            assert_eq!((mask ^ last).count_ones(), count, "{subtype}");
                        }
                    }
                    last = mask;
                    let mut covered = 0u64;
                    for rect in blocks(mask, bounds) {
                        assert!(rect.is_positive() && bounds.contains_rect(rect));
                        for y in rect.top() as usize..rect.bottom() as usize {
                            for x in rect.left() as usize..rect.right() as usize {
                                let bit = 1u64 << (8 * y + x);
                                assert_eq!(covered & bit, 0);
                                covered |= bit;
                            }
                        }
                    }
                    assert_eq!(covered, mask);
                }
                assert_eq!(last, u64::MAX);
            }
        }
        assert_eq!(unique.len(), 34);
    }

    #[test]
    fn defaults_follow_the_documented_starting_edges() {
        for (family, indices) in [
            ("snakeWipe", &[0, 1, 2, 3, 4, 5, 6, 7, 15, 14][..]),
            ("spiralWipe", &[0, 1, 2, 3, 4, 5, 6, 7, 15, 23]),
            ("parallelSnakesWipe", &[0, 7, 8, 15]),
            ("boxSnakesWipe", &[0, 7, 8, 15]),
            ("waterfallWipe", &[0, 1, 2, 8]),
        ] {
            let pattern = Matrix::find(family, "").unwrap();
            let steps = match family {
                "waterfallWipe" => 3,
                "parallelSnakesWipe" | "boxSnakesWipe" => 2,
                _ => 10,
            };
            let expected = indices.iter().fold(0u64, |mask, i| mask | (1u64 << i));
            assert_eq!(
                pattern.mask(steps as f32 / f32::from(pattern.steps), false, false),
                expected,
                "{family}"
            );
        }
    }
}
