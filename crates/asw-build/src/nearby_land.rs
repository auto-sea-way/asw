//! Land tests for a cell and its children from one look at the land.
//!
//! The cascade tests the children of millions of cells near the coast. They
//! all have the same few land edges around them, so these are collected once
//! per parent. The distance from the center of a cell to those edges settles
//! most tests; the outline of the cell, which is slow to work out, is only
//! needed when an edge runs between the inner and the outer circle.

use crate::land_index::{LandIndex, LandPolygon};
use asw_core::h3::cell_center;
use geo::{Coord, Line};
use h3o::{CellIndex, Resolution};

/// Average edge length of a res-0 cell, in degrees of latitude. Each finer
/// resolution divides it by the square root of 7.
const RES_0_EDGE_DEG: f64 = 11.52;

/// Every cell lies inside a circle of this many average edge lengths around
/// its center, and holds the circle of the smaller number.
const OUTER: f64 = 1.15;
const INNER: f64 = 0.55;

/// The outer circles of a cell and all its children lie within this many
/// average edge lengths of the cell.
const FAMILY: f64 = 1.3;

/// Coarser cells have too many edges around them, and are too large to
/// measure on a flat map.
const COARSEST: Resolution = Resolution::Seven;

/// Around a cell on a very ragged coast the usual test is faster.
const MAX_EDGES: usize = 400;

fn edge_deg(res: Resolution) -> f64 {
    RES_0_EDGE_DEG / 7f64.powf(f64::from(u8::from(res)) / 2.0)
}

/// The land around one cell and its children.
pub struct NearbyLand<'a> {
    land: &'a LandIndex,
    /// `None` when the cells must be tested against all land.
    parts: Option<Vec<Part<'a>>>,
}

struct Part<'a> {
    polygon: &'a LandPolygon,
    edges: Vec<Line<f64>>,
    /// Without any edge around, all cells are on the same side.
    on_land: Option<bool>,
}

/// How a cell lies to one land polygon.
enum Side {
    Crossed,
    Inside,
    Outside,
    Unsure,
}

/// The center of a cell, and its circles as squared radii.
struct Circles {
    lon: f64,
    lat: f64,
    coslat: f64,
    inner: f64,
    outer: f64,
}

impl Circles {
    fn of(cell: CellIndex) -> Self {
        let (lat, lon) = cell_center(cell);
        let edge = edge_deg(cell.resolution());
        Self {
            lon,
            lat,
            coslat: lat.to_radians().cos(),
            inner: (INNER * edge).powi(2),
            outer: (OUTER * edge).powi(2),
        }
    }
}

impl Part<'_> {
    fn side(&self, c: &Circles) -> Side {
        let mut unsure = false;
        for e in &self.edges {
            let d = squared_distance(e, c.lon, c.lat, c.coslat);
            if d < c.inner {
                return Side::Crossed;
            }
            unsure |= d < c.outer;
        }
        if unsure {
            return Side::Unsure;
        }
        let center = Coord { x: c.lon, y: c.lat };
        if self
            .on_land
            .unwrap_or_else(|| self.polygon.holds_point(center))
        {
            Side::Inside
        } else {
            Side::Outside
        }
    }
}

impl<'a> NearbyLand<'a> {
    pub fn around(land: &'a LandIndex, parent: CellIndex) -> Self {
        let parts = Self::collect(land, parent);
        Self { land, parts }
    }

    fn collect(land: &'a LandIndex, parent: CellIndex) -> Option<Vec<Part<'a>>> {
        if parent.resolution() < COARSEST {
            return None;
        }
        let (lat, lon) = cell_center(parent);
        let dlat = FAMILY * edge_deg(parent.resolution());
        let furthest = lat.abs() + dlat;
        let dlon = dlat / furthest.to_radians().cos();
        if furthest > 85.0 || lon.abs() + dlon > 180.0 {
            return None;
        }
        let span = [lon - dlon, lat - dlat, lon + dlon, lat + dlat];
        let mut parts = Vec::new();
        for polygon in land.polygons_in(span) {
            let edges: Vec<Line<f64>> = polygon.edges_in(span).take(MAX_EDGES).collect();
            if edges.len() == MAX_EDGES {
                return None;
            }
            let on_land = edges
                .is_empty()
                .then(|| polygon.holds_point(Coord { x: lon, y: lat }));
            parts.push(Part {
                polygon,
                edges,
                on_land,
            });
        }
        Some(parts)
    }

    /// Does any land polygon intersect the cell?
    pub fn touches(&self, cell: CellIndex) -> bool {
        self.any(cell, |side| matches!(side, Side::Crossed | Side::Inside))
            .unwrap_or_else(|| self.land.touches_cell(cell))
    }

    /// Is the cell entirely inside one land polygon?
    pub fn holds(&self, cell: CellIndex) -> bool {
        self.any(cell, |side| matches!(side, Side::Inside))
            .unwrap_or_else(|| self.land.holds_cell(cell))
    }

    /// Does the cell lie as `wanted` to any polygon? `None` when that takes
    /// its outline.
    fn any(&self, cell: CellIndex, wanted: impl Fn(&Side) -> bool) -> Option<bool> {
        let circles = Circles::of(cell);
        let mut unsure = false;
        for part in self.parts.as_ref()? {
            let side = part.side(&circles);
            if wanted(&side) {
                return Some(true);
            }
            unsure |= matches!(side, Side::Unsure);
        }
        (!unsure).then_some(false)
    }
}

/// Squared distance from a point to an edge, in degrees of latitude.
fn squared_distance(e: &Line<f64>, lon: f64, lat: f64, coslat: f64) -> f64 {
    let (ax, ay) = ((e.start.x - lon) * coslat, e.start.y - lat);
    let (dx, dy) = ((e.end.x - e.start.x) * coslat, e.end.y - e.start.y);
    let length = dx * dx + dy * dy;
    let t = if length > 0.0 {
        (-(ax * dx + ay * dy) / length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (x, y) = (ax + t * dx, ay + t * dy);
    x * x + y * y
}

#[cfg(test)]
mod tests {
    use super::*;
    use asw_core::h3::{cell_polygon, neighbors};
    use geo::{LineString, Polygon};

    #[test]
    fn circles_fit_every_cell() {
        let (mut smallest, mut largest, mut family) = (f64::MAX, 0f64, 0f64);
        for res in 7..=14 {
            let res = Resolution::try_from(res).unwrap();
            // A grid over the globe, and the cells around every base cell
            // center, which include all pentagons.
            let grid = (-84..=84).step_by(4).flat_map(|lat| {
                (-179..=179).step_by(4).map(move |lon| {
                    let ll = h3o::LatLng::new(lat as f64 + 0.3, lon as f64 + 0.2).unwrap();
                    ll.to_cell(res)
                })
            });
            let base = CellIndex::base_cells().map(|c| c.center_child(res).unwrap());
            for cell in grid.chain(base) {
                for cell in neighbors(cell).into_iter().chain([cell]) {
                    let (lat, lon) = cell_center(cell);
                    let coslat = lat.to_radians().cos();
                    if lon.abs() > 179.5 || lat.abs() > 85.0 {
                        continue;
                    }
                    let edge = edge_deg(res);
                    if let Ok(finer) = Resolution::try_from(u8::from(res) + 1) {
                        for child in cell.children(finer) {
                            let (y, x) = cell_center(child);
                            let c = Coord { x, y };
                            let d = squared_distance(&Line::new(c, c), lon, lat, coslat).sqrt();
                            family = family.max((d + OUTER * edge_deg(finer)) / edge);
                        }
                    }
                    for l in cell_polygon(cell).exterior().lines() {
                        let corner = Line::new(l.start, l.start);
                        let near = squared_distance(&l, lon, lat, coslat).sqrt() / edge;
                        let far = squared_distance(&corner, lon, lat, coslat).sqrt() / edge;
                        smallest = smallest.min(near);
                        largest = largest.max(far);
                    }
                }
            }
        }
        assert!(INNER < smallest * 0.97, "inner circle {smallest}");
        assert!(OUTER > largest * 1.03, "outer circle {largest}");
        assert!(FAMILY > family * 1.03, "family {family}");
    }

    #[test]
    fn answers_match_the_tests_against_all_land() {
        let ring = |pts: &[(f64, f64)]| LineString::from(pts.to_vec());
        // Two pieces that share an outline, a lake, and a small island.
        let lake = ring(&[
            (0.040, 0.040),
            (0.044, 0.041),
            (0.043, 0.046),
            (0.040, 0.040),
        ]);
        let coast = ring(&[
            (0.0, 0.0),
            (0.1, 0.01),
            (0.09, 0.07),
            (0.03, 0.1),
            (0.0, 0.0),
        ]);
        let east = ring(&[(0.1, 0.01), (0.14, 0.02), (0.09, 0.07), (0.1, 0.01)]);
        let island = ring(&[
            (0.012, 0.07),
            (0.0125, 0.07),
            (0.0122, 0.0704),
            (0.012, 0.07),
        ]);
        let land = LandIndex::new(
            [(coast, vec![lake]), (east, vec![]), (island, vec![])]
                .into_iter()
                .map(|(outline, holes)| LandPolygon::new(Polygon::new(outline, holes)))
                .collect(),
        );
        let mut seen = [0; 4];
        for res in [Resolution::Seven, Resolution::Eight, Resolution::Nine] {
            let finer = Resolution::try_from(u8::from(res) + 1).unwrap();
            for i in 0..120 {
                for j in 0..90 {
                    let (lat, lon) = (-0.01 + j as f64 * 0.0013, -0.01 + i as f64 * 0.0013);
                    let parent = h3o::LatLng::new(lat, lon).unwrap().to_cell(res);
                    let nearby = NearbyLand::around(&land, parent);
                    for cell in parent.children(finer).chain([parent]) {
                        assert_eq!(nearby.touches(cell), land.touches_cell(cell), "{cell}");
                        assert_eq!(nearby.holds(cell), land.holds_cell(cell), "{cell}");
                        for part in nearby.parts.iter().flatten() {
                            seen[part.side(&Circles::of(cell)) as usize] += 1;
                        }
                    }
                }
            }
        }
        assert!(seen.iter().all(|&n| n > 1000), "one-sided cases: {seen:?}");
    }
}
