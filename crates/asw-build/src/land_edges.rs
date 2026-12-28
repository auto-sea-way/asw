//! Fast polygon tests against one large land polygon.
//!
//! A split land polygon can have over 100,000 points, and the cascade tests
//! millions of cells against it. `geo` walks every edge on each test. Here
//! consecutive edges are grouped into boxes, and the groups into larger
//! groups, so a test only looks at the edges near the cell. The answers are
//! those of `geo::Intersects` and `geo::Contains`, except that `contains` says
//! no when the outlines touch.

use geo::kernels::{Kernel, Orientation, RobustKernel};
use geo::{BoundingRect, Coord, Intersects, Line, LineString, Polygon};

/// Edges per group, and groups per larger group.
const GROUP: usize = 32;

/// min x, min y, max x, max y
pub type Span = [f64; 4];

fn overlap(a: &Span, b: &Span) -> bool {
    a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3]
}

fn merge(spans: &[Span]) -> Span {
    spans.iter().skip(1).fold(spans[0], |a, b| {
        [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ]
    })
}

fn line_span(l: &Line<f64>) -> Span {
    [
        l.start.x.min(l.end.x),
        l.start.y.min(l.end.y),
        l.start.x.max(l.end.x),
        l.start.y.max(l.end.y),
    ]
}

fn cell_span(cell: &Polygon<f64>) -> Span {
    let r = cell.bounding_rect().expect("non-empty cell");
    [r.min().x, r.min().y, r.max().x, r.max().y]
}

/// Group boxes for one ring. The points stay in the polygon.
#[derive(Clone, Debug)]
struct RingIndex {
    groups: Vec<Span>,
    larger: Vec<Span>,
}

impl RingIndex {
    fn new(ring: &LineString<f64>) -> Self {
        let spans: Vec<Span> = ring.lines().map(|l| line_span(&l)).collect();
        let groups: Vec<Span> = spans.chunks(GROUP).map(merge).collect();
        let larger = groups.chunks(GROUP).map(merge).collect();
        RingIndex { groups, larger }
    }

    /// The ring's edges whose box overlaps `query`.
    fn edges<'a>(
        &'a self,
        ring: &'a LineString<f64>,
        query: Span,
    ) -> impl Iterator<Item = Line<f64>> + 'a {
        let last = ring.0.len().saturating_sub(1);
        self.larger
            .iter()
            .enumerate()
            .filter(move |(_, s)| overlap(s, &query))
            .flat_map(move |(i, _)| {
                let from = i * GROUP;
                let to = (from + GROUP).min(self.groups.len());
                (from..to).filter(move |&g| overlap(&self.groups[g], &query))
            })
            .flat_map(move |g| {
                let from = g * GROUP;
                (from..(from + GROUP).min(last)).map(|e| Line::new(ring.0[e], ring.0[e + 1]))
            })
            .filter(move |l| overlap(&line_span(l), &query))
    }
}

/// Edge groups of every ring of a polygon: the exterior first, then the holes.
#[derive(Clone, Debug)]
pub struct LandEdges {
    rings: Vec<RingIndex>,
}

fn rings(poly: &Polygon<f64>) -> impl Iterator<Item = &LineString<f64>> {
    std::iter::once(poly.exterior()).chain(poly.interiors())
}

impl LandEdges {
    pub fn new(poly: &Polygon<f64>) -> Self {
        LandEdges {
            rings: rings(poly).map(RingIndex::new).collect(),
        }
    }

    pub fn edges<'a>(
        &'a self,
        land: &'a Polygon<f64>,
        query: Span,
    ) -> impl Iterator<Item = Line<f64>> + 'a {
        self.rings
            .iter()
            .zip(rings(land))
            .flat_map(move |(index, ring)| index.edges(ring, query))
    }

    /// Is a point that lies on no edge inside the land? Counts the edges a
    /// ray to the east crosses.
    pub fn holds_point(&self, land: &Polygon<f64>, p: Coord<f64>) -> bool {
        self.edges(land, [p.x, p.y, f64::INFINITY, p.y])
            .filter(|l| {
                let up = l.start.y <= p.y && p.y < l.end.y;
                let down = l.end.y <= p.y && p.y < l.start.y;
                match RobustKernel::orient2d(l.start, l.end, p) {
                    Orientation::CounterClockwise => up,
                    Orientation::Clockwise => down,
                    Orientation::Collinear => false,
                }
            })
            .count()
            % 2
            == 1
    }

    /// Does an edge of the land meet the cell or its outline?
    fn meets_edge(&self, land: &Polygon<f64>, cell: &Polygon<f64>) -> bool {
        self.edges(land, cell_span(cell))
            .any(|e| cell.intersects(&e))
    }

    /// Same answer as `land.intersects(cell)`. `cell` has no holes.
    pub fn intersects(&self, land: &Polygon<f64>, cell: &Polygon<f64>) -> bool {
        self.meets_edge(land, cell) || self.holds_point(land, cell.exterior().0[0])
    }

    /// Is the cell inside the land, clear of its outline? `cell` has no holes.
    pub fn contains(&self, land: &Polygon<f64>, cell: &Polygon<f64>) -> bool {
        !self.meets_edge(land, cell) && self.holds_point(land, cell.exterior().0[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::Contains;

    /// Small deterministic generator, so a failure repeats.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// A star-shaped ring with a ragged outline.
    fn blob(rng: &mut Rng, x: f64, y: f64, radius: f64, points: usize) -> LineString<f64> {
        let mut ring: Vec<Coord<f64>> = (0..points)
            .map(|i| {
                let a = i as f64 / points as f64 * std::f64::consts::TAU;
                let r = radius * (0.6 + 0.4 * rng.next());
                Coord {
                    x: x + r * a.cos(),
                    y: y + r * a.sin(),
                }
            })
            .collect();
        ring.push(ring[0]);
        LineString::new(ring)
    }

    fn check(land: &Polygon<f64>, cell: &Polygon<f64>, seen: &mut [usize; 3]) {
        let index = LandEdges::new(land);
        let hit = land.intersects(cell);
        let touches = land.exterior().intersects(cell.exterior())
            || land.interiors().iter().any(|h| h.intersects(cell));
        let inside = land.contains(cell) && !touches;
        assert_eq!(index.intersects(land, cell), hit, "intersects {cell:?}");
        assert_eq!(index.contains(land, cell), inside, "contains {cell:?}");
        seen[usize::from(hit) + usize::from(inside)] += 1;
    }

    #[test]
    fn answers_match_geo() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut seen = [0; 3];
        for points in [3, 31, 32, 33, 1024, 1025, 3000] {
            let outline = blob(&mut rng, 0.0, 0.0, 1.0, points);
            let holes = vec![
                blob(&mut rng, 0.2, 0.1, 0.12, points),
                blob(&mut rng, -0.2, -0.1, 0.005, 6),
            ];
            let land = Polygon::new(outline, holes);
            for _ in 0..(60_000 / points).min(400) {
                let size = [0.002, 0.03, 0.3, 1.5][(rng.next() * 4.0) as usize];
                let (x, y) = (rng.next() * 2.4 - 1.2, rng.next() * 2.4 - 1.2);
                let cell = Polygon::new(blob(&mut rng, x, y, size, 6), vec![]);
                check(&land, &cell, &mut seen);
            }
        }
        assert!(seen.iter().all(|&n| n > 100), "one-sided cases: {seen:?}");
    }

    #[test]
    fn answers_match_geo_when_outlines_touch() {
        let square = |x0: i32, y0: i32, x1: i32, y1: i32| {
            LineString::from(
                [(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)]
                    .map(|(x, y)| (f64::from(x), f64::from(y)))
                    .to_vec(),
            )
        };
        let land = Polygon::new(square(0, 0, 8, 8), vec![square(3, 3, 5, 5)]);
        let mut seen = [0; 3];
        for x0 in -2..10 {
            for y0 in -2..10 {
                for w in 1..11 {
                    for h in 1..11 {
                        let cell = Polygon::new(square(x0, y0, x0 + w, y0 + h), vec![]);
                        check(&land, &cell, &mut seen);
                    }
                }
            }
        }
        assert!(seen.iter().all(|&n| n > 0), "one-sided cases: {seen:?}");
    }
}
