//! SMIL 3 §11.10.4. Split the tile at its pivot. In each quadrant
//! a rotating sector is exactly one half-plane clipped to a rectangle.
use eframe::egui::{Pos2, Rect, Vec2, vec2};

type Arm = ([u8; 2], [i8; 4]);

#[derive(Clone, Copy, Debug)]
pub(super) struct Sweep {
    first: Arm,
    // Paired sweeps split the tile along x (0) or y (1).
    second: Option<(u8, Arm)>,
}

impl Sweep {
    pub fn parse(kind: &str, subtype: &str) -> Option<Self> {
        // Quadrants start at upper right and run clockwise. Signed values
        // select the quarter turn and rotation direction. Pivot units are
        // half a tile. Zero denotes a quadrant outside the tile.
        let pair = |axis, first, second| {
            Some(Self {
                first,
                second: Some((axis, second)),
            })
        };
        let first = match (kind, subtype) {
            ("clockWipe", "" | "clockwiseTwelve") => ([1, 1], [1, 2, 3, 4]),
            ("clockWipe", "clockwiseThree") => ([1, 1], [4, 1, 2, 3]),
            ("clockWipe", "clockwiseSix") => ([1, 1], [3, 4, 1, 2]),
            ("clockWipe", "clockwiseNine") => ([1, 1], [2, 3, 4, 1]),
            ("pinWheelWipe", "" | "twoBladeVertical") => ([1, 1], [1, 2, 1, 2]),
            ("pinWheelWipe", "twoBladeHorizontal") => ([1, 1], [2, 1, 2, 1]),
            ("pinWheelWipe", "fourBlade") => ([1, 1], [1, 1, 1, 1]),
            ("singleSweepWipe", "" | "clockwiseTop") => ([1, 0], [0, 1, 2, 0]),
            ("singleSweepWipe", "clockwiseRight") => ([2, 1], [0, 0, 1, 2]),
            ("singleSweepWipe", "clockwiseBottom") => ([1, 2], [2, 0, 0, 1]),
            ("singleSweepWipe", "clockwiseLeft") => ([0, 1], [1, 2, 0, 0]),
            ("singleSweepWipe", "clockwiseTopLeft") => ([0, 0], [0, 1, 0, 0]),
            ("singleSweepWipe", "counterClockwiseBottomLeft") => ([0, 2], [-1, 0, 0, 0]),
            ("singleSweepWipe", "clockwiseBottomRight") => ([2, 2], [0, 0, 0, 1]),
            ("singleSweepWipe", "counterClockwiseTopRight") => ([2, 0], [0, 0, -1, 0]),
            ("fanWipe", "" | "centerTop") => ([1, 1], [1, 2, -2, -1]),
            ("fanWipe", "centerRight") => ([1, 1], [-1, 1, 2, -2]),
            ("fanWipe", "top") => ([1, 0], [0, -1, 1, 0]),
            ("fanWipe", "right") => ([2, 1], [0, 0, -1, 1]),
            ("fanWipe", "bottom") => ([1, 2], [1, 0, 0, -1]),
            ("fanWipe", "left") => ([0, 1], [-1, 1, 0, 0]),
            ("doubleFanWipe", "" | "fanOutVertical") => ([1, 1], [1, -1, 1, -1]),
            ("doubleFanWipe", "fanOutHorizontal") => ([1, 1], [-1, 1, -1, 1]),
            ("doubleFanWipe", "fanInVertical") => {
                return pair(1, ([1, 0], [0, -1, 1, 0]), ([1, 2], [1, 0, 0, -1]));
            }
            ("doubleFanWipe", "fanInHorizontal") => {
                return pair(0, ([0, 1], [-1, 1, 0, 0]), ([2, 1], [0, 0, -1, 1]));
            }
            ("doubleSweepWipe", "" | "parallelVertical") => {
                return pair(1, ([1, 0], [0, 1, 2, 0]), ([1, 2], [2, 0, 0, 1]));
            }
            ("doubleSweepWipe", "parallelDiagonal") => {
                return pair(0, ([0, 1], [1, 2, 0, 0]), ([2, 1], [0, 0, 1, 2]));
            }
            ("doubleSweepWipe", "oppositeVertical") => {
                return pair(1, ([1, 0], [0, 1, 2, 0]), ([1, 2], [-1, 0, 0, -2]));
            }
            ("doubleSweepWipe", "oppositeHorizontal") => {
                return pair(0, ([0, 1], [1, 2, 0, 0]), ([2, 1], [0, 0, -2, -1]));
            }
            ("doubleSweepWipe", "parallelDiagonalTopLeft") => {
                return pair(1, ([0, 0], [0, 1, 0, 0]), ([2, 2], [0, 0, 0, 1]));
            }
            ("doubleSweepWipe", "parallelDiagonalBottomLeft") => {
                return pair(0, ([0, 2], [-1, 0, 0, 0]), ([2, 0], [0, 0, -1, 0]));
            }
            ("saloonDoorWipe", "" | "top") => {
                return pair(0, ([0, 0], [0, 1, 0, 0]), ([2, 0], [0, 0, -1, 0]));
            }
            ("saloonDoorWipe", "left") => {
                return pair(1, ([0, 0], [0, -1, 0, 0]), ([0, 2], [1, 0, 0, 0]));
            }
            ("saloonDoorWipe", "bottom") => {
                return pair(0, ([0, 2], [-1, 0, 0, 0]), ([2, 2], [0, 0, 0, 1]));
            }
            ("saloonDoorWipe", "right") => {
                return pair(1, ([2, 0], [0, 0, 1, 0]), ([2, 2], [0, 0, 0, -1]));
            }
            _ => return None,
        };
        Some(Self {
            first,
            second: None,
        })
    }

    pub fn sample(self, extent: f32, outside: bool) -> Sector {
        let turns = self.first.1.into_iter().map(i8::abs).max().unwrap() as f32 * extent;
        let (sin, cos) = (turns.fract() * std::f32::consts::FRAC_PI_2).sin_cos();
        Sector {
            sweep: self,
            turns,
            sin,
            cos,
            outside,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Sector {
    sweep: Sweep,
    turns: f32,
    sin: f32,
    cos: f32,
    outside: bool,
}

impl Sector {
    pub fn count(self) -> usize {
        if self.sweep.second.is_some() { 8 } else { 4 }
    }

    pub fn window(self, mut tile: Rect, index: usize) -> Option<Window> {
        let mut arm = self.sweep.first;
        if let Some((axis, second)) = self.sweep.second {
            let axis = usize::from(axis);
            if index >= 4 {
                tile.min[axis] = tile.center()[axis];
                arm = second;
            } else {
                tile.max[axis] = tile.center()[axis];
            }
        }
        let (origin, order) = arm;
        let quadrant = index % 4;
        let step = order[quadrant];
        if step == 0 {
            return None;
        }
        let pivot = tile.lerp_inside(vec2(origin[0] as f32, origin[1] as f32) * 0.5);
        let corner = [
            tile.right_top(),
            tile.right_bottom(),
            tile.left_bottom(),
            tile.left_top(),
        ][quadrant];
        let bounds = Rect::from_two_pos(pivot, corner);
        let progress = self.turns - f32::from(step.abs() - 1);
        if progress <= 0. || progress >= 1. {
            return ((progress >= 1.) != self.outside).then_some(Window { bounds, edge: None });
        }
        let (x, y) = if step > 0 {
            (-self.cos, -self.sin)
        } else {
            (self.sin, self.cos)
        };
        let mut normal = match quadrant {
            0 => vec2(x, y),
            1 => vec2(-y, x),
            2 => vec2(-x, -y),
            _ => vec2(y, -x),
        };
        if self.outside {
            normal = -normal;
        }
        Some(Window {
            bounds,
            edge: Some(Edge { pivot, normal }),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub bounds: Rect,
    pub edge: Option<Edge>,
}

impl Window {
    pub fn contains(self, p: Pos2) -> bool {
        self.bounds.contains(p) && self.edge.is_none_or(|edge| edge.distance(p) >= 0.)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Edge {
    pivot: Pos2,
    normal: Vec2,
}

impl Edge {
    pub fn distance(self, pos: Pos2) -> f32 {
        (pos - self.pivot).dot(self.normal)
    }
    // Signed distance as a function of the normalized GL viewport position.
    pub fn equation(self, rect: Rect) -> [f32; 3] {
        let coeff = self.normal * rect.size();
        [coeff.x, coeff.y, self.distance(rect.min)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transition::{Draw, Transition};
    use eframe::egui::pos2;

    fn transition(kind: &str, subtype: &str, reverse: bool) -> Transition {
        let direction = if reverse { "reverse" } else { "forward" };
        let xml = format!(
            r#"<transition type="{kind}" subtype="{subtype}" direction="{direction}" horzRepeat="2" vertRepeat="3"/>"#
        );
        let doc = roxmltree::Document::parse(&xml).unwrap();
        Transition::parse(doc.root_element()).unwrap().unwrap()
    }

    #[test]
    fn clock_angles_follow_local_tile_centers_in_both_directions() {
        let surface = Rect::from_min_size(pos2(9., 11.), vec2(400., 300.));
        for (start, subtype) in ["", "clockwiseThree", "clockwiseSix", "clockwiseNine"]
            .iter()
            .enumerate()
        {
            for reverse in [false, true] {
                let t = transition("clockWipe", subtype, reverse);
                for out in [false, true] {
                    for step in 0..=16 {
                        let p = step as f32 / 16.;
                        let mut draw = Draw::default();
                        t.render(&mut draw, p, out);
                        let windows = draw.windows(surface).collect::<Vec<_>>();
                        for tile in [pos2(109., 61.), pos2(309., 261.)] {
                            for i in 0..64 {
                                let offset = (i as f32 + 0.5) / 64.;
                                let fraction =
                                    start as f32 / 4. + if reverse { -offset } else { offset };
                                let (sin, cos) = (fraction * std::f32::consts::TAU).sin_cos();
                                let pos = tile + vec2(sin, -cos) * 45.;
                                let visible = windows.iter().filter(|w| w.contains(pos)).count();
                                assert_eq!(
                                    visible,
                                    usize::from((offset < p) != out),
                                    "{subtype} {reverse} {out} {p} {offset}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn all_rotating_wipes_partition_the_surface_and_match_shader_coordinates() {
        let rect = Rect::from_min_size(pos2(16., 8.), vec2(640., 360.));
        for (family, names) in [
            (
                "clockWipe",
                "clockwiseTwelve clockwiseThree clockwiseSix clockwiseNine",
            ),
            (
                "pinWheelWipe",
                "twoBladeVertical twoBladeHorizontal fourBlade",
            ),
            (
                "singleSweepWipe",
                "clockwiseTop clockwiseRight clockwiseBottom clockwiseLeft clockwiseTopLeft counterClockwiseBottomLeft clockwiseBottomRight counterClockwiseTopRight",
            ),
            ("fanWipe", "centerTop centerRight top right bottom left"),
            (
                "doubleFanWipe",
                "fanOutVertical fanOutHorizontal fanInVertical fanInHorizontal",
            ),
            (
                "doubleSweepWipe",
                "parallelVertical parallelDiagonal oppositeVertical oppositeHorizontal parallelDiagonalTopLeft parallelDiagonalBottomLeft",
            ),
            ("saloonDoorWipe", "top left bottom right"),
        ] {
            for subtype in names.split_whitespace() {
                let t = transition(family, subtype, false);
                let mut previous = 0;
                for p in [0., 0.12, 0.25, 0.499, 0.5, 0.78, 1.] {
                    let mut count = 0;
                    for out in [false, true] {
                        let mut d = Draw::default();
                        t.render(&mut d, p, out);
                        let windows = d.windows(rect).collect::<Vec<_>>();
                        for x in 0..19 {
                            for y in 0..13 {
                                let point = rect.lerp_inside(vec2(
                                    (x as f32 + 0.17) / 19.,
                                    (y as f32 + 0.39) / 13.,
                                ));
                                let hits = windows.iter().filter(|w| w.contains(point)).count();
                                assert!(hits <= 1, "{family} {subtype}");
                                count += hits;
                            }
                        }
                        for window in windows {
                            if let Some(edge) = window.edge {
                                let viewport = window.bounds.shrink(2.);
                                let [x, y, c] = edge.equation(viewport);
                                let uv = vec2(0.31, 0.72);
                                let at = viewport.lerp_inside(uv);
                                assert!(
                                    (edge.distance(at) - (x * uv.x + y * uv.y + c)).abs() < 0.001
                                );
                            }
                        }
                        if !out {
                            assert!(count >= previous);
                            previous = count;
                        }
                    }
                    assert_eq!(count, 19 * 13, "{family} {subtype} {p}");
                }
                assert_eq!(previous, 19 * 13);
            }
        }
    }
}
