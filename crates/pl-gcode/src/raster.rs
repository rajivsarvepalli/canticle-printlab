//! One layer of a print as a grid of cells, so "is there plastic under this
//! line?" has an answer.
//!
//! The slicer knows the geometry and does not write it into the file; the file
//! only says where the nozzle went. Stamping each extruded line into a grid, at
//! its announced width, recovers enough of the shape to check one layer against
//! the one below it — which is how a solid layer printed over a hollow shows up
//! as a number instead of as a rough surface nobody can explain.
//!
//! The grid is sparse: tiles are allocated where plastic lands, so a part in
//! the corner of a 300 mm bed costs what the part costs, and no bed size has to
//! be known in advance.

use std::collections::HashMap;

/// Edge of one cell, mm. Fine enough to resolve a 0.4 mm line, coarse enough
/// that a kilogram print is a second of work.
pub const CELL_MM: f64 = 0.2;
/// Cells along one edge of a tile.
const TILE: i32 = 64;
const TILE_CELLS: usize = (TILE * TILE) as usize;

/// Plastic of any kind is in this cell.
pub const PLASTIC: u8 = 1;
/// A wall a person looks at passes through this cell.
pub const VISIBLE_WALL: u8 = 2;

/// A sparse occupancy grid for one layer.
#[derive(Debug, Default)]
pub struct Grid {
    index: HashMap<(i32, i32), usize>,
    tiles: Vec<Box<[u8; TILE_CELLS]>>,
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt()
}

impl Grid {
    /// An empty grid.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget every stamp but keep the tiles: the next layer lands in much the
    /// same place.
    pub fn clear(&mut self) {
        for t in &mut self.tiles {
            t.fill(0);
        }
    }

    /// True when nothing has been stamped since the last [`Grid::clear`].
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.tiles.iter().all(|t| t.iter().all(|c| *c == 0))
    }

    fn cell_of(x: f64, y: f64) -> (i32, i32) {
        ((x / CELL_MM).floor() as i32, (y / CELL_MM).floor() as i32)
    }

    fn split(cx: i32, cy: i32) -> ((i32, i32), usize) {
        let key = (cx.div_euclid(TILE), cy.div_euclid(TILE));
        let at = (cy.rem_euclid(TILE) * TILE + cx.rem_euclid(TILE)) as usize;
        (key, at)
    }

    /// The bits stamped at a point.
    #[must_use]
    pub fn at(&self, x: f64, y: f64) -> u8 {
        let (cx, cy) = Self::cell_of(x, y);
        let (key, at) = Self::split(cx, cy);
        self.index.get(&key).map_or(0, |i| self.tiles[*i][at])
    }

    /// Stamp a line of the given width. Returns the number of cells touched, so
    /// a caller can bound the work a very large print costs.
    pub fn stamp(&mut self, from: (f64, f64), to: (f64, f64), width_mm: f64, bits: u8) -> usize {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let len = (dx * dx + dy * dy).sqrt();
        // A cell counts as covered when a sample lands in it, so sampling the
        // full width would cover cells whose centres lie outside the line and
        // make everything look a cell wider than it is. Half a cell is held
        // back on each side; the cells covered are then the ones whose centres
        // the line reaches.
        let half = (width_mm.max(CELL_MM) / 2.0 - CELL_MM / 2.0).max(0.0);
        // A lattice of points no further apart than a cell's half-diagonal
        // cannot step over a cell, whatever the line's direction.
        let pitch = CELL_MM * 0.7;
        let (ux, uy) = if len > 1e-9 {
            (dx / len, dy / len)
        } else {
            (1.0, 0.0)
        };
        let along = (len / pitch).ceil() as usize + 1;
        let across = (2.0 * half / pitch).ceil() as usize + 1;
        let mut cached: Option<((i32, i32), usize)> = None;
        let mut touched = 0usize;
        for a in 0..along {
            let t = if along > 1 {
                len * a as f64 / (along - 1) as f64
            } else {
                0.0
            };
            let (px, py) = (from.0 + ux * t, from.1 + uy * t);
            for c in 0..across {
                let off = if across > 1 {
                    -half + 2.0 * half * c as f64 / (across - 1) as f64
                } else {
                    0.0
                };
                let (cx, cy) = Self::cell_of(px - uy * off, py + ux * off);
                let (key, at) = Self::split(cx, cy);
                let tile = match cached {
                    Some((k, i)) if k == key => i,
                    _ => {
                        let i = match self.index.get(&key) {
                            Some(i) => *i,
                            None => {
                                self.tiles.push(Box::new([0u8; TILE_CELLS]));
                                self.index.insert(key, self.tiles.len() - 1);
                                self.tiles.len() - 1
                            }
                        };
                        cached = Some((key, i));
                        i
                    }
                };
                self.tiles[tile][at] |= bits;
                touched += 1;
            }
        }
        touched
    }

    /// Walk a line and measure how much of it lies over cells without `bits`:
    /// the total, and the longest unbroken stretch.
    #[must_use]
    pub fn uncovered(&self, from: (f64, f64), to: (f64, f64), bits: u8) -> (f64, f64) {
        let len = distance(from, to);
        if len < 1e-9 {
            return (0.0, 0.0);
        }
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let n = ((len / (CELL_MM / 2.0)).ceil() as usize).max(1);
        let step = len / n as f64;
        let (mut total, mut run, mut longest) = (0.0f64, 0.0f64, 0.0f64);
        for k in 0..n {
            let t = (k as f64 + 0.5) / n as f64;
            if self.at(from.0 + dx * t, from.1 + dy * t) & bits == 0 {
                total += step;
                run += step;
                longest = longest.max(run);
            } else {
                run = 0.0;
            }
        }
        (total, longest)
    }

    /// How many times a path enters cells carrying `bits`.
    ///
    /// `margin_mm` at each end of the whole path is not looked at: a trip that
    /// starts or ends on a wall has not crossed it.
    #[must_use]
    pub fn crossings(&self, path: &[(f64, f64)], bits: u8, margin_mm: f64) -> usize {
        let total: f64 = path.windows(2).map(|w| distance(w[0], w[1])).sum();
        if total <= 2.0 * margin_mm {
            return 0;
        }
        let mut walked = 0.0f64;
        let mut inside = false;
        let mut first = true;
        let mut count = 0usize;
        for w in path.windows(2) {
            let (a, b) = (w[0], w[1]);
            let len = distance(a, b);
            if len < 1e-9 {
                continue;
            }
            let n = ((len / (CELL_MM / 2.0)).ceil() as usize).max(1);
            for k in 0..n {
                let t = (k as f64 + 0.5) / n as f64;
                let d = walked + len * t;
                if d < margin_mm || d > total - margin_mm {
                    continue;
                }
                let hit = self.at(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t) & bits != 0;
                if first {
                    // Already on the wall where the look begins: not an entry.
                    first = false;
                } else if hit && !inside {
                    count += 1;
                }
                inside = hit;
            }
            walked += len;
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamped_line_is_there_and_its_surroundings_are_not() {
        let mut g = Grid::new();
        let touched = g.stamp((10.0, 10.1), (30.0, 10.1), 0.6, PLASTIC);
        assert!(touched > 100);
        assert_eq!(g.at(20.0, 10.1), PLASTIC);
        assert_eq!(
            g.at(20.0, 10.3),
            PLASTIC,
            "0.2 from the centre of a 0.6 line"
        );
        assert_eq!(g.at(20.0, 10.5), 0, "0.4 from the centre: outside the line");
        assert_eq!(g.at(20.0, 11.0), 0, "outside the width");
        assert_eq!(g.at(35.0, 10.1), 0, "past the end");
        assert_eq!(g.at(-5.0, -5.0), 0, "a tile that was never touched");
    }

    #[test]
    fn a_diagonal_leaves_no_holes() {
        let mut g = Grid::new();
        g.stamp((0.0, 0.0), (40.0, 37.0), 0.45, PLASTIC);
        let (gap, _) = g.uncovered((0.0, 0.0), (40.0, 37.0), PLASTIC);
        assert!(gap < 1e-9, "{gap} mm of the line's own centre is missing");
    }

    #[test]
    fn negative_coordinates_are_ordinary() {
        let mut g = Grid::new();
        g.stamp((-20.0, -3.0), (-10.0, -3.0), 0.5, PLASTIC);
        assert_eq!(g.at(-15.0, -3.0), PLASTIC);
        assert_eq!(g.at(15.0, 3.0), 0);
    }

    #[test]
    fn a_line_over_a_gap_measures_the_gap() {
        // Two strips of plastic 12 mm apart, and a line laid across both.
        let mut below = Grid::new();
        below.stamp((0.0, 0.0), (0.0, 20.0), 4.0, PLASTIC);
        below.stamp((14.0, 0.0), (14.0, 20.0), 4.0, PLASTIC);
        let (total, longest) = below.uncovered((-1.0, 10.0), (15.0, 10.0), PLASTIC);
        assert!((total - 10.0).abs() < 0.5, "{total}");
        assert!((longest - 10.0).abs() < 0.5, "{longest}");
    }

    #[test]
    fn clearing_keeps_the_tiles_and_drops_the_plastic() {
        let mut g = Grid::new();
        g.stamp((0.0, 0.0), (10.0, 0.0), 0.5, PLASTIC | VISIBLE_WALL);
        assert!(!g.is_blank());
        g.clear();
        assert!(g.is_blank());
        assert_eq!(g.at(5.0, 0.0), 0);
    }

    #[test]
    fn crossing_a_wall_counts_once_and_arriving_at_one_does_not() {
        let mut g = Grid::new();
        // A square of wall, 20 mm on a side.
        for (a, b) in [
            ((0.0, 0.0), (20.0, 0.0)),
            ((20.0, 0.0), (20.0, 20.0)),
            ((20.0, 20.0), (0.0, 20.0)),
            ((0.0, 20.0), (0.0, 0.0)),
        ] {
            g.stamp(a, b, 0.6, PLASTIC | VISIBLE_WALL);
        }
        let n = |path: &[(f64, f64)]| g.crossings(path, VISIBLE_WALL, 0.6);
        // Straight through: in one side, out the other.
        assert_eq!(n(&[(-10.0, 10.0), (30.0, 10.0)]), 2);
        // From the middle to outside: one wall.
        assert_eq!(n(&[(10.0, 10.0), (30.0, 10.0)]), 1);
        // From outside to a point on the wall: an arrival, not a crossing.
        assert_eq!(n(&[(-10.0, 10.0), (0.0, 10.0)]), 0);
        // Leaving from a point on the wall, outward.
        assert_eq!(n(&[(20.0, 10.0), (40.0, 10.0)]), 0);
        // Too short to cross anything.
        assert_eq!(n(&[(9.0, 10.0), (10.0, 10.0)]), 0);
        // A trip chopped into short moves is still one trip: the wall sits
        // where two of them meet.
        assert_eq!(
            n(&[(10.0, 10.0), (19.9, 10.0), (20.1, 10.0), (30.0, 10.0)]),
            1
        );
    }
}
