use asw_core::COASTLINE_SUBDIVIDE_MAX;
use geo::Polygon;
use rayon::prelude::*;
use std::borrow::Borrow;
use tracing::info;

/// Most points per run in the coastline the build searches.
const SHORT_RUN: usize = 65;

/// Extract coastline runs (lon, lat) from land polygons, subdivided to at
/// most COASTLINE_SUBDIVIDE_MAX vertices so the grid index stays selective.
pub fn extract_coastline<P: Borrow<Polygon<f64>> + Sync>(polygons: &[P]) -> Vec<Vec<(f64, f64)>> {
    info!("Extracting coastline from {} polygons...", polygons.len());
    let runs: Vec<Vec<(f64, f64)>> = polygons
        .par_iter()
        .map(P::borrow)
        .flat_map_iter(|poly| {
            std::iter::once(poly.exterior())
                .chain(poly.interiors())
                .flat_map(|ring| {
                    let points: Vec<(f64, f64)> = ring.coords().map(|c| (c.x, c.y)).collect();
                    cut(&points, COASTLINE_SUBDIVIDE_MAX)
                        .map(<[_]>::to_vec)
                        .collect::<Vec<_>>()
                })
        })
        .collect();
    info!("{} coastline runs after subdivision", runs.len());
    runs
}

/// The same coastline in shorter runs. A search walks every point of a run
/// that comes near, so short runs make the build faster. The graph file keeps
/// the long ones, which take less space.
pub fn short_runs(runs: &[Vec<(f64, f64)>]) -> Vec<&[(f64, f64)]> {
    runs.par_iter()
        .flat_map_iter(|run| cut(run, SHORT_RUN))
        .collect()
}

/// Cut a line into pieces of at most `max` points. Pieces next to each other
/// share a point, so every segment is kept.
fn cut(points: &[(f64, f64)], max: usize) -> impl Iterator<Item = &[(f64, f64)]> + '_ {
    (0..points.len().saturating_sub(1))
        .step_by(max - 1)
        .map(move |from| &points[from..(from + max).min(points.len())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_runs_keep_every_segment() {
        let run = |points: usize| -> Vec<(f64, f64)> {
            (0..points).map(|i| (i as f64, points as f64)).collect()
        };
        let segments = |runs: &[&[(f64, f64)]]| -> Vec<((f64, f64), (f64, f64))> {
            runs.iter()
                .flat_map(|r| r.windows(2).map(|w| (w[0], w[1])))
                .collect()
        };
        let runs: Vec<_> = [0, 1, 2, 64, 65, 66, 129, 256].map(run).to_vec();
        let short = short_runs(&runs);
        let long: Vec<_> = runs.iter().map(Vec::as_slice).collect();
        assert_eq!(segments(&short), segments(&long));
        assert!(short.iter().all(|r| (2..=SHORT_RUN).contains(&r.len())));
    }
}
