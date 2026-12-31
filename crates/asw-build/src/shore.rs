//! Per-node distance-to-shore computation (build time).

use asw_core::coast::CoastlineIndex;
use asw_core::graph::{quantize_shore_dist, SHORE_DIST_MAX_NM};
use asw_core::h3::{cell_center, haversine_nm};
use h3o::CellIndex;
use rayon::prelude::*;

/// Cells handled in one go. Each starts from the distance of the one before.
const CHUNK: usize = 1024;

/// Compute quantized straight-line distance to the nearest coastline for each
/// cell. Output order matches input order. Cells in H3 order are fastest: the
/// next cell is close by, so its shore is not much farther away.
pub fn compute_shore_distances(cells: &[CellIndex], coastline: &CoastlineIndex<'_>) -> Vec<u8> {
    let pb = crate::cells::make_progress(cells.len(), "shore distances");
    let distances = cells
        .par_chunks(CHUNK)
        .flat_map_iter(|chunk| {
            pb.inc(chunk.len() as u64);
            let mut previous: Option<((f64, f64), f64)> = None;
            chunk.iter().map(move |&cell| {
                let (lat, lon) = cell_center(cell);
                // A little more than the shore can be away: its distance is
                // measured on a flat map, the step on the sphere. Too little
                // costs a second search, never a wrong distance.
                let limit = previous.map_or(SHORE_DIST_MAX_NM, |((plat, plon), distance)| {
                    let step = haversine_nm(plat, plon, lat, lon);
                    ((distance + step) * 1.05 + 0.01).min(SHORE_DIST_MAX_NM)
                });
                let mut distance = coastline.min_distance_nm(lon, lat, limit);
                // Nothing within the limit: search the full range.
                if distance >= limit && limit < SHORE_DIST_MAX_NM {
                    distance = coastline.min_distance_nm(lon, lat, SHORE_DIST_MAX_NM);
                }
                previous = Some(((lat, lon), distance));
                quantize_shore_dist(distance)
            })
        })
        .collect();
    pb.finish_and_clear();
    distances
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use asw_core::coast::CoastlineSections;
    use h3o::{LatLng, Resolution};

    /// Cells of three resolutions, in H3 order, with a ragged coast through them.
    pub(crate) fn ragged_coast() -> (Vec<CellIndex>, CoastlineSections) {
        let origin = LatLng::new(36.5, 28.0).unwrap().to_cell(Resolution::Six);
        let mut cells: Vec<CellIndex> = [Resolution::Eight, Resolution::Nine, Resolution::Ten]
            .into_iter()
            .flat_map(|r| origin.children(r))
            .collect();
        cells.sort_unstable_by_key(|&c| u64::from(c));
        let coast: Vec<(f64, f64)> = (0..200)
            .map(|i| i as f64)
            .map(|i| (27.9 + i * 0.001, 36.5 + 0.01 * (i * 0.9).sin()))
            .collect();
        (cells, CoastlineSections::from_runs(&[coast]))
    }

    #[test]
    fn starting_from_the_previous_cell_gives_the_same_distances() {
        let (cells, coast) = ragged_coast();
        // Next to the pole a small step changes the flat distance by more than
        // its own length, so the first search can miss the shore.
        let pole = LatLng::new(-90.0, 0.0).unwrap().to_cell(Resolution::Nine);
        let mut polar: Vec<CellIndex> = pole.grid_disk(20);
        polar.sort_unstable_by_key(|&c| u64::from(c));
        let polar_coast = CoastlineSections::from_runs(&[vec![(90.0, -89.9), (90.0, -89.99)]]);

        for (cells, coast) in [(cells, coast), (polar, polar_coast)] {
            let coast = coast.index();
            let want: Vec<u8> = cells
                .iter()
                .map(|&cell| {
                    let (lat, lon) = cell_center(cell);
                    quantize_shore_dist(coast.min_distance_nm(lon, lat, SHORE_DIST_MAX_NM))
                })
                .collect();
            assert_eq!(compute_shore_distances(&cells, &coast), want);
        }
    }

    #[test]
    fn near_and_far_cells() {
        // Vertical coastline at lon 28.0
        let sections =
            asw_core::coast::CoastlineSections::from_runs(&[vec![(28.0, 36.0), (28.0, 37.0)]]);
        let coastline = sections.index();

        let near = h3o::LatLng::new(36.5, 28.05)
            .unwrap()
            .to_cell(h3o::Resolution::Nine);
        let far = h3o::LatLng::new(36.5, 29.5)
            .unwrap()
            .to_cell(h3o::Resolution::Nine);

        let result = compute_shore_distances(&[near, far], &coastline);

        // Expected value computed from the actual cell center (cell centers
        // are offset from the query coords by up to ~100 m).
        let (lat, lon) = cell_center(near);
        let expected = quantize_shore_dist((lon - 28.0) * 60.0 * lat.to_radians().cos());
        assert_eq!(result[0], expected);
        assert_eq!(result[1], 255, "cell ~72 nm from shore must saturate");
    }
}
