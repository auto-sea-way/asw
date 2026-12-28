use crate::cells::graph_order;
use asw_core::coast::CoastlineIndex;
use asw_core::graph::SHORE_DIST_UNIT_NM;
use asw_core::h3::{cell_center, haversine_nm, neighbors};
use h3o::{CellIndex, Resolution};
use rayon::prelude::*;
use tracing::info;

/// An edge: (source_node_id, target_node_id). Length is recomputed at query time.
pub type Edge = (u32, u32);

/// Cells handled between two updates of the progress bar.
const CHUNK: usize = 4096;

/// How many times its own length an edge must be away from the shore to skip
/// the land test. Covers the difference between the flat shore distance and
/// the length on the sphere.
const SHORE_MARGIN: f64 = 1.5;

/// Build all edges: same-resolution + cross-resolution, without the ones that
/// cross land. `cells` is in ascending H3 order, a node id is a position in it,
/// and `shore_dist` holds the quantized shore distance per node.
pub fn build_edges(
    cells: &[CellIndex],
    shore_dist: &[u8],
    coastline: &CoastlineIndex<'_>,
) -> Vec<Edge> {
    let centers: Vec<(f64, f64)> = cells.par_iter().map(|&c| cell_center(c)).collect();

    // The segment between the two cell centres must not cross the coastline.
    // This is the same test the router applies when it smooths a path, so a
    // graph edge is never reported as a land leg. An edge that is shorter than
    // the distance to the shore cannot reach it.
    let on_water = |a: u32, b: u32| {
        let ((lat1, lon1), (lat2, lon2)) = (centers[a as usize], centers[b as usize]);
        let shore_nm = shore_dist[a as usize] as f64 * SHORE_DIST_UNIT_NM;
        shore_nm > SHORE_MARGIN * haversine_nm(lat1, lon1, lat2, lon2)
            || !coastline.crosses_land(lon1, lat1, lon2, lat2)
    };

    // Step 1: Same-resolution edges, each found from its lower cell
    info!("Building same-resolution edges...");
    let pb = crate::cells::make_progress(cells.len(), "same-res edges");
    let mut edges: Vec<Edge> = cells
        .par_chunks(CHUNK)
        .enumerate()
        .flat_map_iter(|(chunk, part)| {
            pb.inc(part.len() as u64);
            part.iter().enumerate().flat_map(move |(i, &cell)| {
                let id = chunk * CHUNK + i;
                neighbors(cell)
                    .into_iter()
                    .filter(move |&n| graph_order(n) > graph_order(cell))
                    .filter_map(move |n| Some((id as u32, find_near(cells, n, id)?)))
            })
        })
        .filter(|&(a, b)| on_water(a, b))
        .collect();
    pb.finish_and_clear();
    info!("{} same-resolution edges", edges.len());

    // Step 2: Cross-resolution edges: a cell connects to its parent and the
    // parent's neighbors, where they exist. Siblings are next to each other.
    info!("Building cross-resolution edges...");
    let pb = crate::cells::make_progress(cells.len(), "cross-res edges");
    let cross_edges: Vec<Edge> = cells
        .par_chunk_by(|&a, &b| parent(a) == parent(b))
        .flat_map_iter(|siblings| {
            pb.inc(siblings.len() as u64);
            let coarse: Vec<u32> = parent(siblings[0])
                .map(|p| {
                    let near = position(cells, p);
                    neighbors(p)
                        .into_iter()
                        .chain(std::iter::once(p))
                        .filter_map(|c| find_near(cells, c, near))
                        .collect()
                })
                .unwrap_or_default();
            let first = position(cells, siblings[0]) as u32;
            coarse
                .into_iter()
                .flat_map(move |c| (0..siblings.len() as u32).map(move |i| (c, first + i)))
        })
        .filter(|&(a, b)| on_water(b, a))
        .collect();
    pb.finish_and_clear();
    info!("{} cross-resolution edges", cross_edges.len());

    edges.extend(cross_edges);
    edges
}

fn parent(cell: CellIndex) -> Option<CellIndex> {
    let coarser = u8::from(cell.resolution()).checked_sub(1)?;
    cell.parent(Resolution::try_from(coarser).ok()?)
}

/// Position of the first cell that is not below `cell`.
fn position(cells: &[CellIndex], cell: CellIndex) -> usize {
    cells.partition_point(|&c| graph_order(c) < graph_order(cell))
}

/// Position of `cell` in the sorted `cells`, searched outwards from `near`:
/// cells of one resolution that are close together on the map are mostly close
/// together in H3 order.
fn find_near(cells: &[CellIndex], cell: CellIndex, near: usize) -> Option<u32> {
    let below = |i: usize| graph_order(cells[i]) < graph_order(cell);
    let (mut lo, mut hi) = (near, near);
    let mut step = 1;
    while lo > 0 && !below(lo - 1) {
        hi = lo;
        lo = lo.saturating_sub(step);
        step *= 2;
    }
    while hi < cells.len() && below(hi) {
        lo = hi;
        hi = (hi + step).min(cells.len());
        step *= 2;
    }
    let end = (hi + 1).min(cells.len());
    let found = lo + position(&cells[lo..end], cell);
    (cells.get(found) == Some(&cell)).then_some(found as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use asw_core::coast::CoastlineSections;

    #[test]
    fn edge_across_a_thin_wall_is_removed() {
        let a = h3o::LatLng::new(36.5, 28.0)
            .unwrap()
            .to_cell(Resolution::Ten);
        let b = neighbors(a)[0];
        let mut cells = [a, b];
        cells.sort_unstable_by_key(|&c| u64::from(c));
        let ((alat, alon), (blat, blon)) = (cell_center(a), cell_center(b));
        // A wall through the midpoint, at right angles to the edge.
        let (mlat, mlon) = ((alat + blat) / 2.0, (alon + blon) / 2.0);
        let (dlat, dlon) = (blat - alat, blon - alon);
        let wall = vec![(mlon - dlat, mlat + dlon), (mlon + dlat, mlat - dlon)];
        let far = vec![(29.0, 37.0), (29.1, 37.0)];

        let open = CoastlineSections::from_runs(&[far]);
        assert_eq!(build_edges(&cells, &[0, 0], &open.index()).len(), 1);
        let walled = CoastlineSections::from_runs(&[wall]);
        assert!(build_edges(&cells, &[0, 0], &walled.index()).is_empty());
    }

    #[test]
    fn edges_far_from_the_shore_need_no_land_test() {
        let (cells, coast) = crate::shore::tests::ragged_coast();
        let coast = coast.index();
        let shore_dist = crate::shore::compute_shore_distances(&cells, &coast);
        // With the shore at distance 0 every edge gets the land test.
        let tested = build_edges(&cells, &vec![0; cells.len()], &coast);
        assert_eq!(build_edges(&cells, &shore_dist, &coast), tested);
        let empty = CoastlineSections::from_runs(&[]);
        let all = build_edges(&cells, &shore_dist, &empty.index());
        assert!(tested.len() < all.len(), "the coast must cut some edges");
    }

    #[test]
    fn find_near_agrees_with_a_binary_search_from_everywhere() {
        let origin = h3o::LatLng::new(36.5, 28.0)
            .unwrap()
            .to_cell(Resolution::Seven);
        let mut all: Vec<CellIndex> = [Resolution::Eight, Resolution::Nine]
            .into_iter()
            .flat_map(|r| origin.children(r))
            .collect();
        all.sort_unstable_by_key(|&c| u64::from(c));
        // Every other cell, so half of the searches find nothing.
        let cells: Vec<CellIndex> = all.iter().copied().step_by(2).collect();
        for &cell in &all {
            let want = cells.iter().position(|&c| c == cell).map(|i| i as u32);
            for near in 0..=cells.len() {
                assert_eq!(find_near(&cells, cell, near), want, "{cell} from {near}");
            }
        }
        assert_eq!(find_near(&[], origin, 0), None);
    }
}
