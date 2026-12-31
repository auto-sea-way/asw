use anyhow::{Context, Result};
use asw_core::graph::GraphBuilder;
use asw_core::passages::PASSAGES;
use rayon::prelude::*;
use std::path::Path;
use tracing::info;

use crate::shapefile::Bbox;

/// Run the full build pipeline.
pub fn run(shp_path: &Path, bbox: Option<Bbox>, output_path: &Path) -> Result<()> {
    // Step 1: Load land polygons and extract canal water, side by side. A path
    // without land files fails before any canal water is downloaded.
    let shp_files = crate::shapefile::find_shp_files(shp_path)?;
    let work_dir = output_path.parent().unwrap_or(Path::new("."));
    let (land, canal_water) = rayon::join(
        || crate::shapefile::load_land_polygons(&shp_files),
        || crate::canal_water::extract_canal_water(PASSAGES, bbox, work_dir),
    );
    let (mut land, canal_water) = (land?, canal_water?);
    info!("Land index: {} polygons", land.polygon_count());

    // Step 1b: Subtract canal water from land
    if !canal_water.is_empty() {
        info!(
            "Subtracting {} canal water polygons from land...",
            canal_water.len()
        );
        land.subtract_water(&canal_water);
        info!(
            "Land index after subtraction: {} polygons",
            land.polygon_count()
        );
    }

    // Step 2: Extract coastline from post-subtraction land (includes canal waterway boundaries)
    info!("Extracting coastline segments...");
    let mut coastline_runs = crate::coastline::extract_coastline(&land.polygons());
    let search_sections = asw_core::coast::CoastlineSections::from_borrowed_runs(
        &crate::coastline::short_runs(&coastline_runs),
    );
    let coastline_index = search_sections.index();
    info!("Coastline: {} search runs", coastline_index.run_count());

    // Clip stored coastline coords to bbox (for GeoJSON export)
    if let Some(b) = bbox {
        let before = coastline_runs.len();
        coastline_runs.retain(|seg| seg.iter().any(|&(lon, lat)| b.contains(lat, lon)));
        info!(
            "Clipped coastline to bbox: {} → {} segments",
            before,
            coastline_runs.len()
        );
    }

    // Step 3: Generate cells (main cascade res-3 through res-10, extended in passage zones)
    let mut cells = crate::cells::generate_cells(&land, &coastline_index, bbox, PASSAGES)?;
    info!("Generated {} navigable cells", cells.len());

    // Step 4: Drop the ice cap. The router never enters it, so its cells
    // are dead weight.
    let before = cells.len();
    cells = cells
        .into_par_iter()
        .filter(|&c| asw_core::h3::cell_center(c).0 <= asw_core::closures::ICE_CAP_LAT)
        .collect();
    info!(
        "Dropped {} cells north of {} N",
        before - cells.len(),
        asw_core::closures::ICE_CAP_LAT
    );

    // Step 5: Per-node distance to shore (straight-line, capped at 5.1 nm)
    let shore_dist = crate::shore::compute_shore_distances(&cells, &coastline_index);
    info!("Computed shore distances for {} cells", shore_dist.len());

    // Step 6: Build edges
    let edges = crate::edges::build_edges(&cells, &shore_dist, &coastline_index);
    info!("Built {} edges", edges.len());

    // Step 7: Build graph. The cells are in H3 order already, so a cell's
    // position is its node id.
    let mut builder = GraphBuilder::with_version(format!(
        "{} {}",
        env!("CARGO_PKG_VERSION"),
        time::OffsetDateTime::now_utc().date()
    ));
    for (&cell, &shore) in cells.iter().zip(&shore_dist) {
        builder.add_node(u64::from(cell), shore);
    }
    builder.edges = edges;
    drop((cells, shore_dist));

    // Store coastline
    builder.coastline_runs = coastline_runs;

    // Step 8: Prune to the largest connected component, then write the v5 image
    let builder = builder.prune_to_main_component();
    info!("Saving graph to {:?}...", output_path);
    builder
        .write_to(|| std::fs::File::create(output_path))
        .context("Failed to write graph")?;
    // populate = true also runs the CSR table scans: the build's self-check
    // must catch a builder regression here, not on a phone.
    let graph = asw_core::graph::RoutingGraph::open(output_path, true)
        .context("Written graph does not open")?;
    info!(
        "Final graph: {} nodes, {} edges, version {}",
        graph.num_nodes(),
        graph.num_edges(),
        graph.version()
    );

    let file_size = std::fs::metadata(output_path)?.len();
    info!("Graph saved: {} MB", file_size / 1_000_000);

    Ok(())
}
