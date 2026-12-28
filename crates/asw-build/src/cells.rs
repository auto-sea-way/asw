use crate::land_index::LandIndex;
use anyhow::Result;
use asw_core::coast::CoastlineIndex;
use asw_core::h3::{cell_boundary, cell_center, cell_polygon};
use asw_core::passages::{Passage, ZONE_RESOLUTION};
use asw_core::{CASCADE, H3_RES_BASE, H3_RES_LEAF};
use geo::{LineString, Polygon, Scale};
use h3o::geom::{ContainmentMode, TilerBuilder};
use h3o::{CellIndex, Resolution};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::iter::Either;
use rayon::prelude::*;
use std::collections::HashMap;
use tracing::info;

use crate::shapefile::Bbox;

/// Check if a cell's center falls within any passage corridor bbox.
fn in_passage_corridor(cell: CellIndex, corridors: &[Bbox]) -> bool {
    if corridors.is_empty() {
        return false;
    }
    let (lat, lon) = cell_center(cell);
    let m_lat = 2.0 * cell_radius_deg(cell);
    let m_lon = m_lat / lat.to_radians().cos().max(0.01);
    corridors.iter().any(|b| {
        Bbox::new(
            b.min_lon - m_lon,
            b.min_lat - m_lat,
            b.max_lon + m_lon,
            b.max_lat + m_lat,
        )
        .contains(lat, lon)
    })
}

/// Generate all navigable H3 cells via adaptive multi-resolution cascade
/// (res-3 ocean through res-10 shoreline), with extended refinement into
/// passage zones at even higher resolutions (up to res-14).
///
/// Cells in passage corridors are protected from land-elimination during the
/// cascade, allowing narrow waterways (e.g. 25m-wide Corinth Canal) to survive
/// until resolutions where they become visible.
///
/// Returns a map of `CellIndex` to sequential `node_id` (starting from 0).
pub fn generate_cells(
    land: &LandIndex,
    coastline: &CoastlineIndex<'_>,
    bbox: Option<Bbox>,
    passages: &[Passage],
) -> Result<HashMap<CellIndex, u32>> {
    let base_res = Resolution::try_from(H3_RES_BASE).expect("invalid base resolution");

    // Step 1: Generate base (res-3) covering cells
    let base_cells = generate_covering_cells(bbox, base_res)?;
    info!(
        "Generated {} res-{} covering cells",
        base_cells.len(),
        H3_RES_BASE
    );

    // Step 2: Filter to water-only (parallel)
    let pb = make_progress(
        base_cells.len(),
        &format!("filtering res-{} to water", H3_RES_BASE),
    );
    let mut current_water: Vec<CellIndex> = base_cells
        .par_iter()
        .filter_map(|&cell| {
            pb.inc(1);
            if !land.contains_polygon(&cell_polygon(cell)) {
                Some(cell)
            } else {
                None
            }
        })
        .collect();
    pb.finish_and_clear();
    info!(
        "{} res-{} cells are in water",
        current_water.len(),
        H3_RES_BASE
    );

    // Collect passage corridors for cascade-level protection.
    // Cells inside passage corridors must not be eliminated by contains_polygon
    // during the cascade, because narrow waterways (e.g. 25m-wide Corinth Canal)
    // are smaller than intermediate H3 cells — the canal only becomes visible
    // at very high resolutions (res-12 to res-14), so ancestors must survive until then.
    let passage_corridors: Vec<Bbox> = passages.iter().map(|p| p.corridor).collect();

    // Step 3: Cascade — for each tier, classify keep/refine, then expand refinements
    let mut cell_map = HashMap::new();
    let mut tier_counts: Vec<(u8, usize)> = Vec::new();

    for &(res, threshold) in CASCADE {
        let next_res = res + 1;
        let next_resolution = Resolution::try_from(next_res).expect("invalid next resolution");

        // Classify: pure water + far from coast → keep; everything else → refine
        let pb = make_progress(
            current_water.len(),
            &format!("classifying res-{} cells", res),
        );
        let (keep, refine): (Vec<CellIndex>, Vec<CellIndex>) = current_water
            .par_iter()
            .map(|&cell| {
                pb.inc(1);
                let is_far = cell_min_coast_dist(cell, coastline, threshold) > threshold;
                let keep = if is_far {
                    // Far from coast — only keep if no land intersects this cell
                    let poly = cell_polygon(cell);
                    !land.intersects_polygon(&poly)
                } else {
                    false // Near coast — always refine for higher resolution
                };
                (cell, keep)
            })
            .partition_map(|(cell, keep)| split(cell, keep));
        pb.finish_and_clear();
        info!(
            "{} res-{} cells kept, {} will refine to res-{}",
            keep.len(),
            res,
            refine.len(),
            next_res
        );

        // Kept cells are confirmed pure water — add directly to cell_map
        let before = cell_map.len();
        for cell in keep {
            insert_cell(&mut cell_map, cell);
        }
        tier_counts.push((res, cell_map.len() - before));

        // Refine to next-resolution children with hierarchical elimination.
        // NOTE: we skip the contains_polygon parent shortcut — H3 children can
        // protrude beyond parent boundary, so an all-land parent may still have
        // children that reach land. Each child is tested individually instead.
        let pb = make_progress(refine.len(), &format!("refining to res-{}", next_res));
        let corridors = &passage_corridors;
        current_water = refine
            .par_iter()
            .flat_map(|&parent_cell| {
                pb.inc(1);
                let parent_poly = cell_polygon(parent_cell);
                if !land.intersects_polygon(&parent_poly) {
                    return parent_cell.children(next_resolution).collect();
                }
                parent_cell
                    .children(next_resolution)
                    .filter(|&child| {
                        !land.contains_polygon(&cell_polygon(child))
                            || in_passage_corridor(child, corridors)
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        pb.finish_and_clear();
        info!(
            "{} res-{} water cells generated",
            current_water.len(),
            next_res
        );
    }

    // Step 4: Split leaf candidates into normal vs zone candidates
    let zone_lookup = build_zone_lookup(passages, bbox)?;
    let (zone_candidates, normal_candidates) = split_zone_candidates(current_water, &zone_lookup);

    if !zone_candidates.is_empty() {
        info!(
            "{} res-{} cells in passage zones, {} normal",
            zone_candidates.len(),
            H3_RES_LEAF,
            normal_candidates.len()
        );
    }

    // Step 4a: Normal leaf cells — group by parent for hierarchical elimination
    let leaf_res_minus_1 = Resolution::try_from(H3_RES_LEAF - 1).expect("invalid resolution");
    let normal_count = normal_candidates.len();
    let pb = make_progress(
        normal_count,
        &format!("filtering res-{} leaf cells", H3_RES_LEAF),
    );
    let (pure_leaves, _) = classify_by_parent(normal_candidates, leaf_res_minus_1, land, &pb);
    pb.finish_and_clear();
    info!(
        "{} res-{} pure water leaf cells (from {} candidates)",
        pure_leaves.len(),
        H3_RES_LEAF,
        normal_count
    );

    let before = cell_map.len();
    for cell in pure_leaves {
        insert_cell(&mut cell_map, cell);
    }
    tier_counts.push((H3_RES_LEAF, cell_map.len() - before));

    // Step 4b: Zone cascade extension — refine zone candidates beyond leaf resolution
    if !zone_candidates.is_empty() {
        // Group zone candidates by leaf_resolution
        let mut by_leaf_res: HashMap<u8, Vec<CellIndex>> = HashMap::new();
        for (cell, leaf_res) in zone_candidates {
            by_leaf_res.entry(leaf_res).or_default().push(cell);
        }

        let mut leaf_res_groups: Vec<(u8, Vec<CellIndex>)> = by_leaf_res.into_iter().collect();
        leaf_res_groups.sort_by_key(|(res, _)| *res);
        for (leaf_res, mut current) in leaf_res_groups {
            info!(
                "Zone cascade: {} res-{} cells → refine to res-{}",
                current.len(),
                H3_RES_LEAF,
                leaf_res
            );

            // Same parent-grouping strategy as the normal leaf filter, but
            // land-intersecting cells are refined further instead of dropped:
            // in passage zones, narrow waterways are smaller than cells at this
            // resolution and only become visible at res-12 to res-14.
            let pb = make_progress(current.len(), &format!("zone filter res-{}", H3_RES_LEAF));
            let (pure, straddle) = classify_by_parent(current, leaf_res_minus_1, land, &pb);
            pb.finish_and_clear();

            // Add pure water cells at leaf resolution
            let before = cell_map.len();
            for cell in &pure {
                insert_cell(&mut cell_map, *cell);
            }
            let added_at_9 = cell_map.len() - before;
            if added_at_9 > 0 {
                info!(
                    "{} zone cells kept at res-{} (pure water)",
                    added_at_9, H3_RES_LEAF
                );
            }

            // Refine straddle cells through resolutions 10..leaf_res
            current = straddle;

            for res in H3_RES_LEAF..leaf_res {
                let next_res = res + 1;
                let next_resolution = Resolution::try_from(next_res).expect("invalid resolution");

                // Expand to children
                let pb =
                    make_progress(current.len(), &format!("zone refining to res-{}", next_res));
                // In passage zones, a parent keeps all its children, "all land"
                // ones too, because narrow waterways only become visible at high
                // resolutions. A parent well inside the land has none: no
                // descendant of it can reach water.
                let expanded: Vec<CellIndex> = current
                    .par_iter()
                    .inspect(|_| pb.inc(1))
                    .filter(|&&parent_cell| !deep_inland(parent_cell, land))
                    .flat_map(|&parent_cell| {
                        parent_cell.children(next_resolution).collect::<Vec<_>>()
                    })
                    .collect();
                pb.finish_and_clear();

                if next_res < leaf_res {
                    // Intermediate resolution: keep pure water, refine straddle
                    let pb = make_progress(
                        expanded.len(),
                        &format!("zone classifying res-{}", next_res),
                    );
                    // "All land" cells count as straddle here and are refined
                    let (pure, straddle) = classify(&expanded, land, &pb);
                    pb.finish_and_clear();

                    let before = cell_map.len();
                    for cell in &pure {
                        insert_cell(&mut cell_map, *cell);
                    }
                    let added = cell_map.len() - before;
                    if added > 0 {
                        tier_counts.push((next_res, added));
                        info!("{} zone cells kept at res-{}", added, next_res);
                    }

                    current = straddle;
                    info!(
                        "{} zone cells will refine further from res-{}",
                        current.len(),
                        next_res
                    );
                } else {
                    // Leaf resolution: keep cells that are pure water
                    let pb = make_progress(
                        expanded.len(),
                        &format!("zone leaf filter res-{}", next_res),
                    );
                    let (pure, _) = classify(&expanded, land, &pb);
                    pb.finish_and_clear();

                    let before = cell_map.len();
                    for cell in &pure {
                        insert_cell(&mut cell_map, *cell);
                    }
                    let added = cell_map.len() - before;
                    tier_counts.push((next_res, added));
                    info!(
                        "{} zone cells at res-{} from {} candidates",
                        added,
                        next_res,
                        expanded.len()
                    );
                }
            }
        }
    }

    let summary: Vec<String> = tier_counts
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(res, count)| format!("{} at res-{}", count, res))
        .collect();

    info!("Total: {} nodes ({})", cell_map.len(), summary.join(", "));

    Ok(cell_map)
}

/// Split water-cell candidates into zone candidates (paired with their target
/// `leaf_resolution`) and normal candidates, by probing each cell's
/// `ZONE_RESOLUTION` ancestor against `zone_lookup`.
fn split_zone_candidates(
    current_water: Vec<CellIndex>,
    zone_lookup: &HashMap<CellIndex, u8>,
) -> (Vec<(CellIndex, u8)>, Vec<CellIndex>) {
    if zone_lookup.is_empty() {
        return (Vec::new(), current_water);
    }
    let zone_res = Resolution::try_from(ZONE_RESOLUTION).expect("invalid zone resolution");
    let mut zone = Vec::new();
    let mut normal = Vec::new();
    for cell in current_water {
        let leaf_res = cell
            .parent(zone_res)
            .and_then(|ancestor| zone_lookup.get(&ancestor).copied());
        match leaf_res {
            Some(leaf_res) => zone.push((cell, leaf_res)),
            None => normal.push(cell),
        }
    }
    (zone, normal)
}

/// Build a lookup from zone cells (at `ZONE_RESOLUTION`) to leaf_resolution.
/// For each passage overlapping the build bbox, generate covering H3 cells
/// at `ZONE_RESOLUTION` and map them to the passage's leaf_resolution.
fn build_zone_lookup(passages: &[Passage], bbox: Option<Bbox>) -> Result<HashMap<CellIndex, u8>> {
    let mut lookup = HashMap::new();
    let zone_res = Resolution::try_from(ZONE_RESOLUTION).expect("invalid zone resolution");

    for passage in passages {
        // Skip if corridor doesn't overlap with build bbox
        if bbox.is_some_and(|b| !passage.corridor.intersects(&b)) {
            continue;
        }

        let zone_cells = generate_covering_cells(Some(passage.corridor), zone_res)?;

        let mut count = 0;
        for cell in zone_cells {
            let entry = lookup.entry(cell).or_insert(0u8);
            // Take max leaf_resolution on conflict
            if passage.leaf_resolution > *entry {
                *entry = passage.leaf_resolution;
            }
            count += 1;
        }

        info!(
            "Passage '{}': {} zone cells at res-{}, leaf res-{}",
            passage.name, count, ZONE_RESOLUTION, passage.leaf_resolution
        );
    }

    Ok(lookup)
}

/// Insert a cell into the map, assigning the next available node ID.
fn insert_cell(cell_map: &mut HashMap<CellIndex, u32>, cell: CellIndex) {
    let id = cell_map.len() as u32;
    cell_map.entry(cell).or_insert(id);
}

fn split(cell: CellIndex, pure: bool) -> Either<CellIndex, CellIndex> {
    if pure {
        Either::Left(cell)
    } else {
        Either::Right(cell)
    }
}

/// Split cells into (pure water, land-intersecting), ticking `pb` per cell.
fn classify(
    cells: &[CellIndex],
    land: &LandIndex,
    pb: &ProgressBar,
) -> (Vec<CellIndex>, Vec<CellIndex>) {
    cells
        .par_iter()
        .map(|&cell| {
            pb.inc(1);
            (cell, !land.intersects_polygon(&cell_polygon(cell)))
        })
        .partition_map(|(cell, pure)| split(cell, pure))
}

/// Same as `classify`, grouped by `parent_res` ancestor so an all-water parent
/// settles its children with one test. Children are still tested individually
/// when the parent touches land (H3 children can protrude beyond the parent).
fn classify_by_parent(
    cells: Vec<CellIndex>,
    parent_res: Resolution,
    land: &LandIndex,
    pb: &ProgressBar,
) -> (Vec<CellIndex>, Vec<CellIndex>) {
    let mut by_parent: HashMap<CellIndex, Vec<CellIndex>> = HashMap::with_capacity(cells.len() / 7);
    for cell in cells {
        let parent = cell.parent(parent_res).expect("parent");
        by_parent.entry(parent).or_default().push(cell);
    }
    by_parent
        .into_par_iter()
        .flat_map(|(parent, kids)| {
            if !land.intersects_polygon(&cell_polygon(parent)) {
                pb.inc(kids.len() as u64);
                return kids.into_iter().map(|c| (c, true)).collect::<Vec<_>>();
            }
            kids.into_iter()
                .map(|c| {
                    pb.inc(1);
                    (c, !land.intersects_polygon(&cell_polygon(c)))
                })
                .collect()
        })
        .partition_map(|(cell, pure)| split(cell, pure))
}

/// The cell with a margin that holds all its descendants: they stick out of it
/// by less than a fifth of its radius, the margin is half a radius.
fn with_descendants(cell: CellIndex) -> Polygon<f64> {
    cell_polygon(cell).scale(1.5)
}

/// Is the cell, with all its descendants, inside one land polygon?
fn deep_inland(cell: CellIndex, land: &LandIndex) -> bool {
    land.contains_polygon(&with_descendants(cell))
}

/// Approximate circumradius (center-to-vertex) in degrees for each H3 resolution.
fn cell_radius_deg(cell: CellIndex) -> f64 {
    match cell.resolution() as u8 {
        0..=3 => 0.6,
        4 => 0.2,
        5 => 0.08,
        6 => 0.03,
        7 => 0.012,
        8 => 0.005,
        _ => 0.002,
    }
}

/// Minimum distance (degrees) from any point of a cell (center + 6 vertices) to the coastline.
fn cell_min_coast_dist(cell: CellIndex, coastline: &CoastlineIndex<'_>, threshold_deg: f64) -> f64 {
    let search_radius = threshold_deg + cell_radius_deg(cell);
    let (lat, lon) = cell_center(cell);
    let center_dist = coastline.min_distance_deg(lon, lat, search_radius);
    cell_boundary(cell)
        .into_iter()
        .fold(center_dist, |best, (vlat, vlon)| {
            best.min(coastline.min_distance_deg(vlon, vlat, search_radius))
        })
}

pub(crate) fn make_progress(len: usize, label: &str) -> ProgressBar {
    let pb = ProgressBar::new(len as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(&format!(
                "[{{elapsed_precise}}] {{bar:40}} {{pos}}/{{len}} {}",
                label
            ))
            .unwrap(),
    );
    pb
}

/// Generate H3 cells covering a bbox (or global) at given resolution.
fn generate_covering_cells(bbox: Option<Bbox>, res: Resolution) -> Result<Vec<CellIndex>> {
    match bbox {
        Some(Bbox {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        }) => {
            let polygon = geo::Polygon::new(
                LineString::from(vec![
                    (min_lon, min_lat),
                    (max_lon, min_lat),
                    (max_lon, max_lat),
                    (min_lon, max_lat),
                    (min_lon, min_lat),
                ]),
                vec![],
            );

            let mut tiler = TilerBuilder::new(res)
                .containment_mode(ContainmentMode::Covers)
                .build();
            tiler.add(polygon)?;

            let cells: Vec<CellIndex> = tiler.into_annotated_coverage().map(|ac| ac.cell).collect();
            Ok(cells)
        }
        None => {
            info!("Generating global res-{} covering...", res as u8);
            let cells: Vec<CellIndex> = CellIndex::base_cells()
                .flat_map(|base| base.children(res))
                .collect();
            Ok(cells)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zone cell's children must be recognized as zone candidates with the
    /// passage's leaf_resolution; cells outside every corridor stay normal.
    #[test]
    fn zone_split_recognizes_zone_children() {
        let passages = vec![Passage {
            name: "Test passage",
            corridor: Bbox::new(0.0, 0.0, 1.0, 1.0),
            leaf_resolution: 12,
            geofabrik_url: None,
            cut: None,
        }];

        let zone_lookup = build_zone_lookup(&passages, None).expect("build_zone_lookup");
        assert!(!zone_lookup.is_empty());

        let ancestor = *zone_lookup.keys().next().unwrap();
        let child = ancestor
            .children(Resolution::try_from(ZONE_RESOLUTION + 1).unwrap())
            .next()
            .unwrap();
        let outside = h3o::LatLng::new(45.0, 45.0)
            .unwrap()
            .to_cell(Resolution::try_from(ZONE_RESOLUTION + 1).unwrap());

        let (zone, normal) = split_zone_candidates(vec![child, outside], &zone_lookup);
        assert_eq!(zone, vec![(child, 12)]);
        assert_eq!(normal, vec![outside]);
    }

    /// H3 descendants reach beyond their ancestor's hexagon, so a cell whose
    /// centre lies outside a narrow corridor can still own the water inside
    /// it. Every ancestor of a cell in the corridor must be protected, or the
    /// cascade drops it as land and the channel gets no cells (Randers Fjord).
    #[test]
    fn corridor_protects_every_ancestor_of_its_cells() {
        let corridor = Bbox::new(10.10, 56.460, 10.12, 56.461); // ~110 m tall
        let res12 = Resolution::try_from(12).unwrap();
        let cells = generate_covering_cells(Some(corridor), res12).expect("covering");
        assert!(!cells.is_empty());
        for cell in cells {
            let (lat, lon) = cell_center(cell);
            if !corridor.contains(lat, lon) {
                continue;
            }
            for r in 4..12 {
                let ancestor = cell.parent(Resolution::try_from(r).unwrap()).unwrap();
                assert!(
                    in_passage_corridor(ancestor, &[corridor]),
                    "res-{r} ancestor of {cell} not protected"
                );
            }
        }
    }

    /// `deep_inland` drops a cell with all its descendants, so its margin must
    /// hold every one of them.
    #[test]
    fn margin_holds_every_descendant() {
        use geo::Intersects;
        for (lat, lon) in [(37.9, 23.0), (54.1, 9.4), (9.1, -79.7), (-35.0, 150.0)] {
            let cell = h3o::LatLng::new(lat, lon).unwrap().to_cell(Resolution::Ten);
            let margin = with_descendants(cell);
            for child in cell.children(Resolution::Fourteen) {
                for p in cell_polygon(child).exterior().coords() {
                    assert!(margin.intersects(p), "{child} reaches out of {cell}");
                }
            }
        }
    }

    /// A canal about 60 m wide and 1 km long in the middle of land gets every
    /// leaf cell that fits in it.
    #[test]
    fn a_canal_inside_land_keeps_all_its_cells() {
        use crate::land_index::LandPolygon;
        let ring = |b: Bbox| {
            let (w, s, e, n) = (b.min_lon, b.min_lat, b.max_lon, b.max_lat);
            LineString::from(vec![(w, s), (e, s), (e, n), (w, n), (w, s)])
        };
        let canal = Bbox::new(0.0, 0.0, 0.0006, 0.01);
        let polygon = Polygon::new(ring(Bbox::new(-9.0, -9.0, 9.0, 9.0)), vec![ring(canal)]);
        let runs = crate::coastline::extract_coastline(std::slice::from_ref(&polygon));
        let coast = asw_core::coast::CoastlineSections::from_runs(&runs);
        let land = LandIndex::new(vec![LandPolygon::new(polygon)]);
        let passage = Passage {
            name: "Test passage",
            corridor: canal,
            leaf_resolution: 12,
            geofabrik_url: None,
            cut: None,
        };

        let cells = generate_cells(&land, &coast.index(), Some(canal), &[passage]).unwrap();
        let fits: Vec<CellIndex> = generate_covering_cells(Some(canal), Resolution::Twelve)
            .unwrap()
            .into_iter()
            .filter(|&c| !land.intersects_polygon(&cell_polygon(c)))
            .collect();
        assert!(fits.len() > 50, "{} cells fit", fits.len());
        for c in fits {
            let kept = (9..=12).any(|r| {
                let ancestor = c.parent(Resolution::try_from(r).unwrap()).unwrap();
                cells.contains_key(&ancestor)
            });
            assert!(kept, "{c} is missing");
        }
    }

    #[test]
    fn zone_split_is_empty_lookup_passthrough() {
        let zone_lookup: HashMap<CellIndex, u8> = HashMap::new();
        let base_res = Resolution::try_from(H3_RES_BASE).expect("invalid base resolution");
        let current_water = generate_covering_cells(Some(Bbox::new(0.0, 0.0, 1.0, 1.0)), base_res)
            .expect("generate_covering_cells");

        let (zone, normal) = split_zone_candidates(current_water.clone(), &zone_lookup);
        assert!(zone.is_empty());
        assert_eq!(normal, current_water);
    }
}
