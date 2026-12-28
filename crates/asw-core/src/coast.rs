//! Coastline stored as microdegree runs (an absolute i32 head per run, then
//! i16 deltas per point) plus a 0.1° grid index over run bounding boxes.
//! `CoastlineSections` is the build-side owner of the six arrays; `CoastlineIndex` is a borrowed view over them (from a
//! `CoastlineSections` in tests and the build, from the mapped file at
//! query time) and answers the router's geometry questions.

use geo::{Coord, Intersects, Line};

pub const GRID_STEP_DEG: f64 = 0.1;
pub const GRID_COLS: usize = 3600;
pub const GRID_ROWS: usize = 1800;
pub const GRID_CELLS: usize = GRID_COLS * GRID_ROWS;
const MICRO: f64 = 1e6;
/// More than the rounding error of a distance in nm. A box is skipped only
/// when it is farther away than this, so a skip never changes a result.
const ROUNDING_NM: f64 = 1e-9;

fn micro(deg: f64) -> i32 {
    (deg * MICRO).round() as i32
}

fn grid_col(lon: f64) -> usize {
    ((lon + 180.0) / GRID_STEP_DEG)
        .floor()
        .clamp(0.0, (GRID_COLS - 1) as f64) as usize
}

fn grid_row(lat: f64) -> usize {
    ((lat + 90.0) / GRID_STEP_DEG)
        .floor()
        .clamp(0.0, (GRID_ROWS - 1) as f64) as usize
}

/// Largest step a single delta can hold, in microdegrees (~3.6 km). Longer
/// coastline edges are subdivided into collinear steps at build time.
const MAX_DELTA: i64 = i16::MAX as i64;

/// The coastline sections exactly as written to a v4/v5 graph file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CoastlineSections {
    /// Delta index where run `i` starts. Length = run count + 1. Run `i`
    /// has `runs[i+1] - runs[i]` deltas and one more point than that.
    pub runs: Vec<u32>,
    /// Per run: min_lon, min_lat, max_lon, max_lat in microdegrees.
    pub bbox: Vec<i32>,
    /// Per run: absolute first point, lon then lat, microdegrees.
    pub heads: Vec<i32>,
    /// Per point after the first: dlon, dlat in microdegrees.
    pub deltas: Vec<i16>,
    /// CSR offsets into `grid_ids`, one per grid cell plus a sentinel.
    pub grid_offsets: Vec<u32>,
    /// Run ids whose bbox touches the cell.
    pub grid_ids: Vec<u32>,
}

impl CoastlineSections {
    /// The runs, heads, deltas and boxes of some runs, and the grid cells each
    /// of them lies in.
    fn encode(runs: &[&[(f64, f64)]]) -> (Self, Vec<(u32, u32)>) {
        let mut out = Self {
            runs: vec![0],
            ..Self::default()
        };
        let mut cell_run: Vec<(u32, u32)> = Vec::new();
        for &run in runs.iter().filter(|r| r.len() >= 2) {
            let id = (out.runs.len() - 1) as u32;
            let (mut min_lon, mut min_lat) = (f64::MAX, f64::MAX);
            let (mut max_lon, mut max_lat) = (f64::MIN, f64::MIN);
            let (mut px, mut py) = (micro(run[0].0) as i64, micro(run[0].1) as i64);
            out.heads.push(px as i32);
            out.heads.push(py as i32);
            for &(lon, lat) in run {
                min_lon = min_lon.min(lon);
                max_lon = max_lon.max(lon);
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                let (x, y) = (micro(lon) as i64, micro(lat) as i64);
                let (dx, dy) = (x - px, y - py);
                if dx == 0 && dy == 0 {
                    continue;
                }
                let n = (dx.abs().max(dy.abs()) + MAX_DELTA - 1) / MAX_DELTA;
                for k in 1..=n {
                    // k-th subdivision point along the step; the last lands
                    // exactly on (x, y), so the sum of deltas is exact.
                    let (sx, sy) = (px + dx * k / n, py + dy * k / n);
                    let (qx, qy) = if k == 1 {
                        (px, py)
                    } else {
                        (px + dx * (k - 1) / n, py + dy * (k - 1) / n)
                    };
                    out.deltas.push((sx - qx) as i16);
                    out.deltas.push((sy - qy) as i16);
                }
                px = x;
                py = y;
            }
            out.runs.push((out.deltas.len() / 2) as u32);
            out.bbox.extend([
                micro(min_lon),
                micro(min_lat),
                micro(max_lon),
                micro(max_lat),
            ]);
            for row in grid_row(min_lat)..=grid_row(max_lat) {
                for col in grid_col(min_lon)..=grid_col(max_lon) {
                    cell_run.push(((row * GRID_COLS + col) as u32, id));
                }
            }
        }
        (out, cell_run)
    }

    /// Runs are (lon, lat) polylines in degrees. Runs with fewer than two
    /// points are dropped. A step longer than `MAX_DELTA` is subdivided into
    /// equal collinear steps, so no edge is lost and every point round-trips
    /// exactly to the microdegree.
    pub fn from_runs(runs: &[Vec<(f64, f64)>]) -> Self {
        Self::from_borrowed_runs(&runs.iter().map(Vec::as_slice).collect::<Vec<_>>())
    }

    /// Same as `from_runs`, for runs that are parts of longer ones.
    pub fn from_borrowed_runs(runs: &[&[(f64, f64)]]) -> Self {
        let parts = crate::parallel::in_parallel(runs.len(), |range| Self::encode(&runs[range]));
        let mut out = Self {
            runs: vec![0],
            ..Self::default()
        };
        // (grid cell, run id)
        let mut cell_run: Vec<(u32, u32)> = Vec::new();
        for (part, part_cells) in parts {
            let first_run = (out.runs.len() - 1) as u32;
            let first_delta = (out.deltas.len() / 2) as u32;
            out.runs
                .extend(part.runs[1..].iter().map(|end| first_delta + end));
            out.heads.extend(part.heads);
            out.deltas.extend(part.deltas);
            out.bbox.extend(part.bbox);
            cell_run.extend(part_cells.iter().map(|&(cell, id)| (cell, first_run + id)));
        }
        cell_run.sort_unstable();
        out.grid_offsets = vec![0u32; GRID_CELLS + 1];
        for &(cell, _) in &cell_run {
            out.grid_offsets[cell as usize + 1] += 1;
        }
        for i in 0..GRID_CELLS {
            out.grid_offsets[i + 1] += out.grid_offsets[i];
        }
        out.grid_ids = cell_run.into_iter().map(|(_, id)| id).collect();
        out
    }

    pub fn index(&self) -> CoastlineIndex<'_> {
        CoastlineIndex::from_slices(
            &self.runs,
            &self.bbox,
            &self.heads,
            &self.deltas,
            &self.grid_offsets,
            &self.grid_ids,
        )
    }
}

/// Borrowed view over the coastline sections.
#[derive(Clone, Copy)]
pub struct CoastlineIndex<'a> {
    runs: &'a [u32],
    bbox: &'a [i32],
    heads: &'a [i32],
    deltas: &'a [i16],
    grid_offsets: &'a [u32],
    grid_ids: &'a [u32],
}

impl<'a> CoastlineIndex<'a> {
    pub fn from_slices(
        runs: &'a [u32],
        bbox: &'a [i32],
        heads: &'a [i32],
        deltas: &'a [i16],
        grid_offsets: &'a [u32],
        grid_ids: &'a [u32],
    ) -> Self {
        Self {
            runs,
            bbox,
            heads,
            deltas,
            grid_offsets,
            grid_ids,
        }
    }

    pub fn run_count(&self) -> usize {
        self.runs.len().saturating_sub(1)
    }

    /// Points of one run as (lon, lat) degrees: the head, then a running
    /// sum over the deltas.
    pub fn run_points(&self, run: usize) -> impl Iterator<Item = (f64, f64)> + 'a {
        let (s, e) = (self.runs[run] as usize * 2, self.runs[run + 1] as usize * 2);
        let (hx, hy) = (self.heads[run * 2] as i64, self.heads[run * 2 + 1] as i64);
        let (mut x, mut y) = (hx, hy);
        std::iter::once((hx, hy))
            .chain(self.deltas[s..e].chunks_exact(2).map(move |d| {
                x += d[0] as i64;
                y += d[1] as i64;
                (x, y)
            }))
            .map(|(x, y)| (x as f64 / MICRO, y as f64 / MICRO))
    }

    fn lines(&self, run: usize) -> impl Iterator<Item = Line<f64>> + 'a {
        let mut pts = self.run_points(run);
        let mut prev = pts.next();
        pts.map(move |p| {
            let a = prev.unwrap_or(p);
            prev = Some(p);
            Line::new(Coord { x: a.0, y: a.1 }, Coord { x: p.0, y: p.1 })
        })
    }

    /// Sorted, deduplicated ids of runs whose bbox intersects the envelope
    /// (degrees; may overflow ±180 after a wrap retry, the grid clamps).
    fn candidates(&self, min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Vec<usize> {
        let (mn_lon, mn_lat, mx_lon, mx_lat) = (
            micro(min_lon),
            micro(min_lat),
            micro(max_lon),
            micro(max_lat),
        );
        let mut ids = Vec::new();
        for row in grid_row(min_lat)..=grid_row(max_lat) {
            for col in grid_col(min_lon)..=grid_col(max_lon) {
                let cell = row * GRID_COLS + col;
                let (s, e) = (
                    self.grid_offsets[cell] as usize,
                    self.grid_offsets[cell + 1] as usize,
                );
                for &id in &self.grid_ids[s..e] {
                    let b = &self.bbox[id as usize * 4..id as usize * 4 + 4];
                    if b[0] > mx_lon || b[2] < mn_lon || b[1] > mx_lat || b[3] < mn_lat {
                        continue;
                    }
                    ids.push(id as usize);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Does the segment cross any coastline? Antimeridian-aware: a query
    /// crossing lon ±180 is split at the seam first.
    pub fn crosses_land(&self, lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> bool {
        if (lon1 - lon2).abs() > 180.0 {
            let (a, b) = split_at_antimeridian(lon1, lat1, lon2, lat2);
            return self.crosses_land_planar(a.0, a.1, a.2, a.3)
                || self.crosses_land_planar(b.0, b.1, b.2, b.3);
        }
        self.crosses_land_planar(lon1, lat1, lon2, lat2)
    }

    fn crosses_land_planar(&self, lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> bool {
        let line = Line::new(Coord { x: lon1, y: lat1 }, Coord { x: lon2, y: lat2 });
        self.candidates(
            lon1.min(lon2),
            lat1.min(lat2),
            lon1.max(lon2),
            lat1.max(lat2),
        )
        .into_iter()
        .any(|run| {
            self.lines(run)
                .any(|l| boxes_overlap(&line, &l) && line.intersects(&l))
        })
    }

    /// Number of coastline edges the segment P->T crosses, half-open so a
    /// shared vertex on the line counts once and a touch counts zero or
    /// two. Parity from a known-water P tells whether T is on water.
    pub fn crossing_count(&self, lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> usize {
        if (lon1 - lon2).abs() > 180.0 {
            // The seam point is t = 1 on the first half (excluded) and t = 0
            // on the second; exclude it there too, so a coastline edge lying
            // exactly on lon ±180 (the split dataset's cut edges) is counted
            // by neither half and parity survives the split.
            let (a, b) = split_at_antimeridian(lon1, lat1, lon2, lat2);
            return self.crossing_count_planar(a.0, a.1, a.2, a.3, true)
                + self.crossing_count_planar(b.0, b.1, b.2, b.3, false);
        }
        self.crossing_count_planar(lon1, lat1, lon2, lat2, true)
    }

    /// Crossings of P->T with parameter `t` in `[0, 1)`, or `(0, 1)` when
    /// `include_start` is false.
    fn crossing_count_planar(
        &self,
        px: f64,
        py: f64,
        tx: f64,
        ty: f64,
        include_start: bool,
    ) -> usize {
        let (dx, dy) = (tx - px, ty - py);
        // Strictly left of P->T; a point on the line counts as right.
        let left = |x: f64, y: f64| dx * (y - py) - dy * (x - px) > 0.0;
        let mut n = 0;
        for run in self.candidates(px.min(tx), py.min(ty), px.max(tx), py.max(ty)) {
            for l in self.lines(run) {
                let (a, b) = (l.start, l.end);
                if left(a.x, a.y) == left(b.x, b.y) {
                    continue;
                }
                let (ex, ey) = (b.x - a.x, b.y - a.y);
                let denom = dx * ey - dy * ex;
                if denom == 0.0 {
                    continue;
                }
                let t = ((a.x - px) * ey - (a.y - py) * ex) / denom;
                let lo_ok = if include_start { t >= 0.0 } else { t > 0.0 };
                if lo_ok && t < 1.0 {
                    n += 1;
                }
            }
        }
        n
    }

    /// Is any coastline within `radius_deg` degrees of the point? Shifts the
    /// point across the antimeridian like `with_wrap_retry`, but stops at the
    /// first coastline found.
    pub fn within_deg(&self, lon: f64, lat: f64, radius_deg: f64) -> bool {
        self.within_deg_planar(lon, lat, radius_deg)
            || (lon + radius_deg >= 180.0 && self.within_deg_planar(lon - 360.0, lat, radius_deg))
            || (lon - radius_deg <= -180.0 && self.within_deg_planar(lon + 360.0, lat, radius_deg))
    }

    fn within_deg_planar(&self, lon: f64, lat: f64, radius_deg: f64) -> bool {
        let pt = Coord { x: lon, y: lat };
        // The stored boxes are rounded to a microdegree.
        let reach = radius_deg + 2.0 / MICRO;
        let near = Line::new(
            Coord {
                x: lon - reach,
                y: lat - reach,
            },
            Coord {
                x: lon + reach,
                y: lat + reach,
            },
        );
        self.candidates(near.start.x, near.start.y, near.end.x, near.end.y)
            .into_iter()
            .any(|run| {
                self.lines(run).any(|l| {
                    boxes_overlap(&near, &l)
                        && point_to_segment_dist(pt, l.start, l.end) <= radius_deg
                })
            })
    }

    /// Minimum distance in nm, capped at `max_nm`.
    pub fn min_distance_nm(&self, lon: f64, lat: f64, max_nm: f64) -> f64 {
        let coslat = cos_lat_clamped(lat);
        let dlon = nm_lon_radius(max_nm, coslat);
        with_wrap_retry(lon, lon, dlon, |shift| {
            self.min_distance_nm_planar(lon + shift, lat, max_nm, coslat)
        })
    }

    fn min_distance_nm_planar(&self, lon: f64, lat: f64, max_nm: f64, coslat: f64) -> f64 {
        let dlat = max_nm / 60.0;
        let dlon = max_nm / (60.0 * coslat);
        let origin = Coord { x: 0.0, y: 0.0 };
        let frame = |(x, y)| nm_frame(Coord { x, y }, lon, lat, coslat);
        // Nearest box first: once a box is farther than the nearest segment
        // found, so is every run after it.
        let mut runs: Vec<(f64, usize)> = self
            .candidates(lon - dlon, lat - dlat, lon + dlon, lat + dlat)
            .into_iter()
            .map(|run| (self.run_box_distance(run, frame), run))
            .collect();
        runs.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let mut best = max_nm;
        for (box_distance, run) in runs {
            if box_distance > best + ROUNDING_NM {
                break;
            }
            let mut pts = self.run_points(run).map(frame);
            let Some(mut b) = pts.next() else { continue };
            for next in pts {
                let a = std::mem::replace(&mut b, next);
                let reach = best + ROUNDING_NM;
                if a.x.min(b.x) > reach
                    || a.x.max(b.x) < -reach
                    || a.y.min(b.y) > reach
                    || a.y.max(b.y) < -reach
                {
                    continue;
                }
                best = best.min(point_to_segment_dist(origin, a, b));
            }
        }
        best
    }

    /// Distance from the origin of `frame` to the bounding box of a run.
    fn run_box_distance(&self, run: usize, frame: impl Fn((f64, f64)) -> Coord<f64>) -> f64 {
        let b = &self.bbox[run * 4..run * 4 + 4];
        let min = frame((b[0] as f64 / MICRO, b[1] as f64 / MICRO));
        let max = frame((b[2] as f64 / MICRO, b[3] as f64 / MICRO));
        let dx = min.x.max(-max.x).max(0.0);
        let dy = min.y.max(-max.y).max(0.0);
        (dx * dx + dy * dy).sqrt()
    }

    /// Minimum distance in nm from a query segment to the coastline, capped
    /// at `max_nm`; 0.0 on intersection.
    pub fn segment_min_distance_nm(
        &self,
        lon1: f64,
        lat1: f64,
        lon2: f64,
        lat2: f64,
        max_nm: f64,
    ) -> f64 {
        if (lon1 - lon2).abs() > 180.0 {
            let (a, b) = split_at_antimeridian(lon1, lat1, lon2, lat2);
            return self
                .segment_min_distance_nm_wrapped(a.0, a.1, a.2, a.3, max_nm)
                .min(self.segment_min_distance_nm_wrapped(b.0, b.1, b.2, b.3, max_nm));
        }
        self.segment_min_distance_nm_wrapped(lon1, lat1, lon2, lat2, max_nm)
    }

    fn segment_min_distance_nm_wrapped(
        &self,
        lon1: f64,
        lat1: f64,
        lon2: f64,
        lat2: f64,
        max_nm: f64,
    ) -> f64 {
        let coslat = cos_lat_clamped((lat1 + lat2) / 2.0);
        let dlon = nm_lon_radius(max_nm, coslat);
        with_wrap_retry(lon1.min(lon2), lon1.max(lon2), dlon, |shift| {
            self.segment_min_distance_nm_planar(lon1 + shift, lat1, lon2 + shift, lat2, max_nm)
        })
    }

    fn segment_min_distance_nm_planar(
        &self,
        lon1: f64,
        lat1: f64,
        lon2: f64,
        lat2: f64,
        max_nm: f64,
    ) -> f64 {
        let ref_lat = (lat1 + lat2) / 2.0;
        let coslat = cos_lat_clamped(ref_lat);
        let dlat = max_nm / 60.0;
        let dlon = max_nm / (60.0 * coslat);
        let qa = nm_frame(Coord { x: lon1, y: lat1 }, lon1, ref_lat, coslat);
        let qb = nm_frame(Coord { x: lon2, y: lat2 }, lon1, ref_lat, coslat);
        let query = Line::new(qa, qb);
        let (qx0, qx1) = (qa.x.min(qb.x), qa.x.max(qb.x));
        let (qy0, qy1) = (qa.y.min(qb.y), qa.y.max(qb.y));
        let mut best = max_nm;
        for run in self.candidates(
            lon1.min(lon2) - dlon,
            lat1.min(lat2) - dlat,
            lon1.max(lon2) + dlon,
            lat1.max(lat2) + dlat,
        ) {
            let mut pts = self
                .run_points(run)
                .map(|(x, y)| nm_frame(Coord { x, y }, lon1, ref_lat, coslat));
            let Some(mut ca) = pts.next() else { continue };
            for cb in pts {
                let a = std::mem::replace(&mut ca, cb);
                // A coastline segment whose box is more than `best` away
                // from the query's box can neither cross the query nor be
                // nearer than `best`, so the result is the same without it.
                if a.x.min(cb.x) > qx1 + best
                    || a.x.max(cb.x) < qx0 - best
                    || a.y.min(cb.y) > qy1 + best
                    || a.y.max(cb.y) < qy0 - best
                {
                    continue;
                }
                if query.intersects(&Line::new(a, cb)) {
                    return 0.0;
                }
                let d = point_to_segment_dist(qa, a, cb)
                    .min(point_to_segment_dist(qb, a, cb))
                    .min(point_to_segment_dist(a, qa, qb))
                    .min(point_to_segment_dist(cb, qa, qb));
                best = best.min(d);
            }
        }
        best
    }
}

/// Do the bounding boxes of the two segments overlap or touch?
fn boxes_overlap(a: &Line<f64>, b: &Line<f64>) -> bool {
    a.start.x.min(a.end.x) <= b.start.x.max(b.end.x)
        && b.start.x.min(b.end.x) <= a.start.x.max(a.end.x)
        && a.start.y.min(a.end.y) <= b.start.y.max(b.end.y)
        && b.start.y.min(b.end.y) <= a.start.y.max(a.end.y)
}

/// A segment endpoint pair as (lon1, lat1, lon2, lat2).
type LonLatSegment = (f64, f64, f64, f64);

/// Split a query segment that crosses the antimeridian into two sub-segments that
/// meet at the seam (lon = +-180), each expressed in a single consistent longitude
/// frame. Only valid when `(lon1 - lon2).abs() > 180.0`.
fn split_at_antimeridian(
    lon1: f64,
    lat1: f64,
    lon2: f64,
    lat2: f64,
) -> (LonLatSegment, LonLatSegment) {
    // Unwrap into a continuous frame by shifting whichever endpoint is negative,
    // then find where the continuous chord crosses lon = 180.
    let (u1, u2) = if lon1 < 0.0 {
        (lon1 + 360.0, lon2)
    } else {
        (lon1, lon2 + 360.0)
    };
    let t = (180.0 - u1) / (u2 - u1);
    let lat_cross = lat1 + t * (lat2 - lat1);

    let seam1 = if lon1 < 0.0 { -180.0 } else { 180.0 };
    let seam2 = if lon2 < 0.0 { -180.0 } else { 180.0 };

    (
        (lon1, lat1, seam1, lat_cross),
        (seam2, lat_cross, lon2, lat2),
    )
}

/// cos(lat) clamped away from zero for degree->nm longitude scaling near poles.
fn cos_lat_clamped(lat: f64) -> f64 {
    lat.to_radians().cos().max(0.01)
}

/// Longitude half-width (in degrees) of a `max_nm` search radius at `coslat`.
fn nm_lon_radius(max_nm: f64, coslat: f64) -> f64 {
    max_nm / (60.0 * coslat)
}

/// Run `query(0.0)` for the primary (non-wrapped) frame and, if the query's
/// longitude extent `[lon_min, lon_max]` expanded by `dlon` overflows past
/// +/-180, retry `query` shifted by the opposite full turn (-360 or +360) and
/// take the minimum. This is the shared antimeridian handling used by both
/// the point (`min_distance_nm`) and segment
/// (`segment_min_distance_nm_wrapped`) planar distance queries: stored
/// coastline segments always live within [-180, 180], so shifting the query
/// by a full turn puts it in the same frame as segments on the far side of
/// the seam without needing to touch the stored data.
fn with_wrap_retry(
    lon_min: f64,
    lon_max: f64,
    dlon: f64,
    mut query: impl FnMut(f64) -> f64,
) -> f64 {
    let mut best = query(0.0);
    if lon_max + dlon > 180.0 {
        best = best.min(query(-360.0));
    } else if lon_min - dlon < -180.0 {
        best = best.min(query(360.0));
    }
    best
}

/// Project a lon/lat coordinate into a local equirectangular nm frame
/// centered on (ref_lon, ref_lat). Exact enough at <= ~5 nm scale.
fn nm_frame(c: Coord<f64>, ref_lon: f64, ref_lat: f64, coslat: f64) -> Coord<f64> {
    Coord {
        x: (c.x - ref_lon) * 60.0 * coslat,
        y: (c.y - ref_lat) * 60.0,
    }
}

/// Distance from point `p` to the closest point on segment `a`-`b` (in coordinate units).
///
/// Hand-rolled on purpose: geo's `Euclidean.distance(coord, &line)` computes
/// lengths via `hypot` (overflow-safe but several times slower than plain
/// `sqrt`), and this runs in the innermost loop of every coastline distance
/// query — swapping it in measured +9-30% p50 on short-route benches.
fn point_to_segment_dist(p: Coord<f64>, a: Coord<f64>, b: Coord<f64>) -> f64 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len_sq = dx * dx + dy * dy;
    if len_sq == 0.0 {
        // Degenerate segment
        let ex = p.x - a.x;
        let ey = p.y - a.y;
        return (ex * ex + ey * ey).sqrt();
    }
    let t = ((p.x - a.x) * dx + (p.y - a.y) * dy) / len_sq;
    let t = t.clamp(0.0, 1.0);
    let proj_x = a.x + t * dx;
    let proj_y = a.y + t * dy;
    let ex = p.x - proj_x;
    let ey = p.y - proj_y;
    (ex * ex + ey * ey).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wall() -> CoastlineSections {
        CoastlineSections::from_runs(&[vec![(10.0, -1.0), (10.0, 1.0)]])
    }

    #[test]
    fn from_runs_encodes_points_bbox_and_grid() {
        let s = CoastlineSections::from_runs(&[
            vec![(10.0, -1.0), (10.0, 1.0)],
            vec![(0.5, 0.5)], // dropped: fewer than 2 points
            vec![(-0.05, 0.0), (0.05, 0.0)],
        ]);
        // Deltas are i16 microdegrees, so the 2° wall step is subdivided into
        // 62 collinear steps and the 0.1° step into 4. Run i owns deltas
        // runs[i]..runs[i+1] and starts at heads[i].
        assert_eq!(s.runs, vec![0, 62, 66]);
        assert_eq!(s.heads, vec![10_000_000, -1_000_000, -50_000, 0]);
        let sum = |r: std::ops::Range<usize>| -> (i64, i64) {
            s.deltas[r.start * 2..r.end * 2]
                .chunks_exact(2)
                .fold((0, 0), |a, d| (a.0 + d[0] as i64, a.1 + d[1] as i64))
        };
        assert_eq!(sum(0..62), (0, 2_000_000));
        assert_eq!(sum(62..66), (100_000, 0));
        let idx = s.index();
        let pts: Vec<(f64, f64)> = idx.run_points(0).collect();
        assert_eq!(pts.len(), 63);
        assert_eq!((pts[0], pts[62]), ((10.0, -1.0), (10.0, 1.0)));
        assert_eq!(
            &s.bbox[0..4],
            &[10_000_000, -1_000_000, 10_000_000, 1_000_000]
        );
        assert_eq!(s.grid_offsets.len(), GRID_CELLS + 1);
        assert_eq!(*s.grid_offsets.last().unwrap() as usize, s.grid_ids.len());
        // The wall spans 21 lat rows (lat -1.0..=1.0 at 0.1°) in one lon column.
        assert_eq!(s.grid_ids.iter().filter(|&&id| id == 0).count(), 21);
        // The short run straddles lon 0 (cols 1799 and 1800), one row.
        assert_eq!(s.grid_ids.iter().filter(|&&id| id == 1).count(), 2);
    }

    #[test]
    fn long_step_is_subdivided_without_losing_the_edge() {
        // A single 1° edge: the crossing test must still see it, and its
        // interpolated points must lie on the original line.
        let s = CoastlineSections::from_runs(&[vec![(5.0, 0.0), (6.0, 0.0)]]);
        let idx = s.index();
        assert!(idx.crosses_land(5.5, -0.1, 5.5, 0.1));
        assert_eq!(idx.crossing_count(5.5, -0.1, 5.5, 0.1), 1);
        for (lon, lat) in idx.run_points(0) {
            assert!((5.0..=6.0).contains(&lon) && lat == 0.0, "{lon},{lat}");
        }
    }

    #[test]
    fn points_round_trip_exactly_through_deltas() {
        let run: Vec<(f64, f64)> = (0..200)
            .map(|i| (28.0 + i as f64 * 0.000_123, 36.5 - i as f64 * 0.000_077))
            .collect();
        let s = CoastlineSections::from_runs(std::slice::from_ref(&run));
        assert_eq!(s.runs, vec![0, 199]);
        let back: Vec<(f64, f64)> = s.index().run_points(0).collect();
        assert_eq!(back.len(), run.len());
        for (a, b) in run.iter().zip(&back) {
            assert!(
                (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6,
                "{a:?} vs {b:?}"
            );
        }
    }

    #[test]
    fn empty_sections_answer_every_query_as_open_water() {
        let s = CoastlineSections::from_runs(&[]);
        let idx = s.index();
        assert_eq!(idx.run_count(), 0);
        assert!(!idx.crosses_land(0.0, 0.0, 1.0, 1.0));
        assert_eq!(idx.crossing_count(0.0, 0.0, 1.0, 1.0), 0);
        assert_eq!(idx.min_distance_nm(28.0, 36.5, 5.1), 5.1);
        assert!(!idx.within_deg(0.0, 0.0, 1.0));
    }

    #[test]
    fn crosses_land_normal_case() {
        let s = wall();
        let idx = s.index();
        assert!(idx.crosses_land(5.0, 0.0, 15.0, 0.0));
        assert!(!idx.crosses_land(5.0, 0.0, 5.0, 1.0));
    }

    #[test]
    fn crosses_land_counts_a_segment_that_only_touches() {
        // One touch from each side, for the four comparisons of the box test.
        let s = CoastlineSections::from_runs(&[vec![(1.0, 0.0), (1.0, 1.0), (2.0, 1.0)]]);
        let idx = s.index();
        assert!(idx.crosses_land(0.0, 0.5, 1.0, 0.5));
        assert!(idx.crosses_land(1.0, 0.5, 2.0, 0.5));
        assert!(idx.crosses_land(1.5, 0.0, 1.5, 1.0));
        assert!(idx.crosses_land(1.5, 1.0, 1.5, 2.0));
    }

    #[test]
    fn crosses_land_antimeridian_no_false_positive_from_far_land() {
        let s = CoastlineSections::from_runs(&[vec![(0.0, -1.0), (0.0, 1.0)]]);
        assert!(!s.index().crosses_land(179.9, 0.0, -179.9, 0.0));
    }

    #[test]
    fn crosses_land_antimeridian_detects_real_crossing_near_seam() {
        let s = CoastlineSections::from_runs(&[vec![(179.95, -1.0), (179.95, 1.0)]]);
        assert!(s.index().crosses_land(179.9, 0.0, -179.9, 0.0));
    }

    #[test]
    fn grid_clamps_envelope_beyond_the_seam() {
        // A query shifted by +360 (wrap retry) must not index outside the grid.
        let s = CoastlineSections::from_runs(&[vec![(179.98, -0.5), (179.98, 0.5)]]);
        // The coast is 0.03 degrees away across the seam.
        assert!(s.index().within_deg(-179.99, 0.0, 0.0301));
        assert!(!s.index().within_deg(-179.99, 0.0, 0.0299));
        assert!(s.index().within_deg(-179.99 + 360.0, 0.0, 0.0301));
    }

    #[test]
    fn within_deg_reaches_across_the_seam_from_the_east() {
        let s = CoastlineSections::from_runs(&[vec![(-179.98, -0.5), (-179.98, 0.5)]]);
        assert!(s.index().within_deg(179.99, 0.0, 0.0301));
        assert!(!s.index().within_deg(179.99, 0.0, 0.0299));
    }

    #[test]
    fn within_deg_counts_a_coast_at_the_radius_across_the_seam() {
        // 179.75 + 0.25 is exactly 180: the retry must agree with the `<=`
        // of the distance test.
        let west = CoastlineSections::from_runs(&[vec![(-180.0, -0.5), (-180.0, 0.5)]]);
        assert!(west.index().within_deg(179.75, 0.0, 0.25));
        let east = CoastlineSections::from_runs(&[vec![(180.0, -0.5), (180.0, 0.5)]]);
        assert!(east.index().within_deg(-179.75, 0.0, 0.25));
    }

    #[test]
    fn within_deg_uses_the_distance_to_the_segment() {
        let s = CoastlineSections::from_runs(&[vec![(0.0, 0.0), (0.0, 1.0), (1.0, 1.0)]]);
        let idx = s.index();
        assert!(idx.within_deg(0.0, 0.5, 0.0));
        assert!(idx.within_deg(0.5, 0.5, 0.5));
        assert!(!idx.within_deg(0.5, 0.5, 0.499));
        // Inside the box of the search, but outside its circle.
        assert!(!idx.within_deg(1.4, 1.4, 0.5));
        assert!(!idx.within_deg(50.0, 50.0, 0.5));
    }

    #[test]
    fn min_distance_nm_mid_latitude_and_cap() {
        let s = CoastlineSections::from_runs(&[vec![(28.0, 36.0), (28.0, 37.0)]]);
        let idx = s.index();
        let expected = 0.1 * 60.0 * (36.5f64).to_radians().cos();
        let d = idx.min_distance_nm(28.1, 36.5, 5.1);
        assert!((d - expected).abs() < 0.05, "got {d}, expected {expected}");
        assert_eq!(idx.min_distance_nm(29.0, 36.5, 5.1), 5.1);
    }

    #[test]
    fn segment_min_distance_nm_parallel_and_crossing() {
        let s = CoastlineSections::from_runs(&[vec![(28.0, 36.0), (28.0, 37.0)]]);
        let idx = s.index();
        let expected = 0.05 * 60.0 * (36.5f64).to_radians().cos();
        let d = idx.segment_min_distance_nm(28.05, 36.4, 28.05, 36.6, 5.1);
        assert!((d - expected).abs() < 0.05, "got {d}, expected {expected}");
        assert_eq!(
            idx.segment_min_distance_nm(27.9, 36.5, 28.1, 36.5, 5.1),
            0.0
        );
    }

    /// Skipping far runs and segments must not change any answer: compare
    /// with a plain scan of every coastline segment.
    #[test]
    fn point_queries_match_a_scan_without_the_skips() {
        // Small deterministic generator, so the test needs no rand crate.
        let mut seed = 7u64;
        let mut rnd = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let runs: Vec<Vec<(f64, f64)>> = (0..60)
            .map(|_| {
                let (mut x, mut y) = (rnd(), 60.0 + rnd());
                (0..30)
                    .map(|_| {
                        x += (rnd() - 0.5) * 0.04;
                        y += (rnd() - 0.5) * 0.02;
                        (x, y)
                    })
                    .collect()
            })
            .collect();
        let sections = CoastlineSections::from_runs(&runs);
        let idx = sections.index();
        let origin = Coord { x: 0.0, y: 0.0 };
        let (mut near, mut capped) = (0, 0);
        for _ in 0..3000 {
            let (lon, lat) = (rnd() * 1.4 - 0.2, 59.8 + rnd() * 1.4);
            let coslat = cos_lat_clamped(lat);
            let want = (0..idx.run_count())
                .flat_map(|run| idx.lines(run))
                .map(|l| {
                    let a = nm_frame(l.start, lon, lat, coslat);
                    let b = nm_frame(l.end, lon, lat, coslat);
                    point_to_segment_dist(origin, a, b)
                })
                .fold(5.1, f64::min);
            assert_eq!(idx.min_distance_nm(lon, lat, 5.1), want, "{lon} {lat}");
            let radius = rnd() * 0.1;
            let pt = Coord { x: lon, y: lat };
            let within = (0..idx.run_count())
                .flat_map(|run| idx.lines(run))
                .any(|l| point_to_segment_dist(pt, l.start, l.end) <= radius);
            assert_eq!(
                idx.within_deg(lon, lat, radius),
                within,
                "{lon} {lat} {radius}"
            );
            if want < 5.1 {
                near += 1;
            } else {
                capped += 1;
            }
        }
        assert!(near > 300 && capped > 300, "near {near}, capped {capped}");
    }

    /// The far-segment skip must not change any answer: compare with a
    /// plain scan of every coastline segment.
    #[test]
    fn segment_min_distance_matches_a_scan_without_the_skip() {
        // Small deterministic generator, so the test needs no rand crate.
        let mut seed = 42u64;
        let mut rnd = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let runs: Vec<Vec<(f64, f64)>> = (0..40)
            .map(|_| {
                let (mut x, mut y) = (rnd() * 0.5, 40.0 + rnd() * 0.5);
                (0..30)
                    .map(|_| {
                        x += (rnd() - 0.5) * 0.02;
                        y += (rnd() - 0.5) * 0.02;
                        (x, y)
                    })
                    .collect()
            })
            .collect();
        let sections = CoastlineSections::from_runs(&runs);
        let idx = sections.index();
        let mut hits = [0; 3];
        for _ in 0..500 {
            let (lon1, lat1) = (rnd() * 0.5, 40.0 + rnd() * 0.5);
            let (lon2, lat2) = (lon1 + (rnd() - 0.5) * 0.1, lat1 + (rnd() - 0.5) * 0.1);
            let max_nm = 0.2 + rnd() * 3.0;
            let ref_lat = (lat1 + lat2) / 2.0;
            let coslat = cos_lat_clamped(ref_lat);
            let f = |x, y| nm_frame(Coord { x, y }, lon1, ref_lat, coslat);
            let (qa, qb) = (f(lon1, lat1), f(lon2, lat2));
            let mut want = max_nm;
            for run in 0..idx.run_count() {
                for l in idx.lines(run) {
                    let (a, b) = (f(l.start.x, l.start.y), f(l.end.x, l.end.y));
                    let d = if Line::new(qa, qb).intersects(&Line::new(a, b)) {
                        0.0
                    } else {
                        point_to_segment_dist(qa, a, b)
                            .min(point_to_segment_dist(qb, a, b))
                            .min(point_to_segment_dist(a, qa, qb))
                            .min(point_to_segment_dist(b, qa, qb))
                    };
                    want = want.min(d);
                }
            }
            let got = idx.segment_min_distance_nm(lon1, lat1, lon2, lat2, max_nm);
            assert_eq!(got, want, "{lon1} {lat1} {lon2} {lat2} {max_nm}");
            hits[if got == 0.0 {
                0
            } else if got < max_nm {
                1
            } else {
                2
            }] += 1;
        }
        // The queries must cover crossing, near and far cases.
        assert!(hits.iter().all(|&n| n > 20), "{hits:?}");
    }

    #[test]
    fn distances_across_antimeridian() {
        let s = CoastlineSections::from_runs(&[vec![(179.98, -0.5), (179.98, 0.5)]]);
        let d = s.index().min_distance_nm(-179.99, 0.0, 5.1);
        assert!((d - 1.8).abs() < 0.05, "got {d}, expected 1.8");
        let s2 = CoastlineSections::from_runs(&[vec![(179.98, 0.05), (179.98, 0.2)]]);
        let d2 = s2
            .index()
            .segment_min_distance_nm(179.9, 0.0, -179.9, 0.0, 5.1);
        assert!((d2 - 3.0).abs() < 0.05, "got {d2}, expected 3.0");
    }

    /// Diamond island around the origin; the query line y=0 passes exactly
    /// through its west vertex. The half-open rule must count that once.
    fn diamond() -> CoastlineSections {
        CoastlineSections::from_runs(&[vec![
            (-0.1, 0.0),
            (0.0, -0.1),
            (0.1, 0.0),
            (0.0, 0.1),
            (-0.1, 0.0),
        ]])
    }

    #[test]
    fn crossing_count_parity_inside_and_through_island() {
        let s = diamond();
        let idx = s.index();
        assert_eq!(
            idx.crossing_count(-1.0, 0.0, 0.0, 0.0),
            1,
            "into the island: odd"
        );
        assert_eq!(
            idx.crossing_count(-1.0, 0.0, 1.0, 0.0),
            2,
            "through the island: even"
        );
        assert_eq!(
            idx.crossing_count(-1.0, 0.5, 1.0, 0.5),
            0,
            "misses the island"
        );
    }

    #[test]
    fn crossing_count_touching_vertex_is_even() {
        // y = 0.1 touches the north vertex without entering.
        let s = diamond();
        assert_eq!(s.index().crossing_count(-1.0, 0.1, 1.0, 0.1) % 2, 0);
    }

    /// An island cut by the split dataset at lon ±180: an east ring ending
    /// on 180 and a west ring starting on -180, both with a cut edge lying
    /// exactly on the seam. The seam must belong to neither half of a split
    /// query, or the two cut edges are counted once instead of zero/twice.
    #[test]
    fn crossing_count_through_seam_cut_island_keeps_parity() {
        let s = CoastlineSections::from_runs(&[
            vec![
                (179.5, -0.5),
                (180.0, -0.5),
                (180.0, 0.5),
                (179.5, 0.5),
                (179.5, -0.5),
            ],
            vec![
                (-180.0, -0.5),
                (-179.5, -0.5),
                (-179.5, 0.5),
                (-180.0, 0.5),
                (-180.0, -0.5),
            ],
        ]);
        let idx = s.index();
        // Water to water straight through the island: enter east ring, leave
        // it at the seam edge, enter west ring at the seam edge, leave it.
        // Each ring contributes 2 crossings when the seam edges are counted
        // consistently: 4 in total, even.
        assert_eq!(idx.crossing_count(179.0, 0.0, -179.0, 0.0) % 2, 0);
        // Water to a point inside the west half of the island: odd.
        assert_eq!(idx.crossing_count(179.0, 0.0, -179.75, 0.0) % 2, 1);
        // Water to a point inside the east half: odd.
        assert_eq!(idx.crossing_count(-179.0, 0.0, 179.75, 0.0) % 2, 1);
    }

    #[test]
    fn crossing_count_across_antimeridian() {
        let s = CoastlineSections::from_runs(&[vec![(179.95, -1.0), (179.95, 1.0)]]);
        assert_eq!(s.index().crossing_count(179.9, 0.0, -179.9, 0.0), 1);
    }
}
