//! Download and extract canal water polygons from Geofabrik PBF files.

use anyhow::{Context, Result};
use asw_core::passages::Passage;
use geo::{Coord, LineString, Polygon};
use rayon::prelude::*;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tracing::info;

use crate::shapefile::{polygon_intersects_bbox, Bbox};

/// OSM `water=` tag values kept as canal water. Features without a matching
/// tag (unnamed ponds, etc.) are excluded to avoid pulling in thousands of
/// irrelevant water bodies from the regional PBF.
const WATER_TYPES: &[&str] = &["lock", "reservoir", "lake", "river", "canal"];

/// Extract canal water polygons for all passages that have a `geofabrik_url`.
pub fn extract_canal_water(
    passages: &[Passage],
    build_bbox: Option<Bbox>,
    work_dir: &Path,
) -> Result<Vec<Polygon<f64>>> {
    let canal_dir = work_dir.join("canal-water");
    std::fs::create_dir_all(&canal_dir)?;

    let mut wanted: Vec<(&Passage, &str)> = Vec::new();
    for passage in passages {
        let Some(url) = passage.geofabrik_url else {
            continue;
        };
        // Skip if passage corridor doesn't overlap build bbox
        if build_bbox.is_some_and(|b| !passage.corridor.intersects(&b)) {
            info!("Skipping canal '{}' — outside build bbox", passage.name);
            continue;
        }
        wanted.push((passage, url));
    }
    if wanted.is_empty() {
        return Ok(Vec::new());
    }

    let osmium_check = Command::new("osmium").arg("--version").output();
    if !osmium_check.is_ok_and(|o| o.status.success()) {
        anyhow::bail!(
            "osmium-tool is required for canal water extraction. \
             Install: apt install osmium-tool (Linux) or brew install osmium-tool (macOS)"
        );
    }

    // One download at a time: passages can share an extract.
    for (_, url) in &wanted {
        download_extract(url, &canal_dir)?;
    }

    let water: Vec<Vec<Polygon<f64>>> = wanted
        .par_iter()
        .map(|(passage, url)| {
            let water = read_passage_water(passage, &extract_path(url, &canal_dir), &canal_dir)?;
            info!("{} water polygons for '{}'", water.len(), passage.name);
            Ok(water)
        })
        .collect::<Result<_>>()?;
    let all_water = water.concat();

    if !all_water.is_empty() {
        info!("Total canal water polygons: {}", all_water.len());
    }

    Ok(all_water)
}

/// Where an extract is cached: under its own file name, so passages that use
/// the same extract share one download.
fn extract_path(url: &str, work_dir: &Path) -> PathBuf {
    work_dir.join(url.rsplit('/').next().unwrap_or(url))
}

fn download_extract(url: &str, work_dir: &Path) -> Result<()> {
    let pbf_path = extract_path(url, work_dir);
    if !pbf_path.exists() {
        info!("  Downloading {}...", url);
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(600))
            .build()?;
        let mut resp = client
            .get(url)
            .send()?
            .error_for_status()
            .context("Failed to download PBF")?;
        let tmp_path = pbf_path.with_extension("pbf.tmp");
        let mut file = std::fs::File::create(&tmp_path)?;
        let result = std::io::copy(&mut resp, &mut file);
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        let bytes = result?;
        std::fs::rename(&tmp_path, &pbf_path)?;
        info!("  Downloaded {} MB", bytes / 1_000_000);
    } else {
        info!("  Using cached PBF: {:?}", pbf_path);
    }
    Ok(())
}

/// Water polygons of the extract at `pbf_path` that touch the passage.
fn read_passage_water(
    passage: &Passage,
    pbf_path: &Path,
    work_dir: &Path,
) -> Result<Vec<Polygon<f64>>> {
    // Step 1: osmium tags-filter for the water types we keep. osmium reads the
    // extract several times and drops it from memory after each pass, unless
    // told not to.
    let safe_name = passage.name.to_lowercase().replace(' ', "-");
    let filtered_path = work_dir.join(format!("{safe_name}-water.osm.pbf"));
    let status = Command::new("osmium")
        .env("OSMIUM_CLEAN_PAGE_CACHE_AFTER_READ", "no")
        .arg("tags-filter")
        .arg(pbf_path)
        .arg(format!("wr/water={}", WATER_TYPES.join(",")))
        .arg("-o")
        .arg(&filtered_path)
        .args(["-f", "pbf,pbf_compression=none", "--overwrite"])
        .status()
        .context("Failed to run osmium tags-filter")?;
    if !status.success() {
        anyhow::bail!("osmium tags-filter failed for {}", passage.name);
    }

    // Step 2: osmium export, read while it is written
    let mut export = Command::new("osmium")
        .arg("export")
        .arg(&filtered_path)
        .args(["--geometry-types=polygon", "-f", "geojsonseq", "-o", "-"])
        .stdout(Stdio::piped())
        .spawn()
        .context("Failed to run osmium export")?;
    let lines = BufReader::new(export.stdout.take().expect("piped stdout")).lines();
    let mut polygons = Vec::new();
    for line in lines {
        polygons.extend(passage_polygons(&line?, passage)?);
    }
    if !export.wait()?.success() {
        anyhow::bail!("osmium export failed for {}", passage.name);
    }
    let _ = std::fs::remove_file(&filtered_path);
    Ok(polygons)
}

/// The polygons of one exported feature that touch the passage, when it is
/// water of a type we keep.
fn passage_polygons(line: &str, passage: &Passage) -> Result<Vec<Polygon<f64>>> {
    // Each line starts with a record separator. An export without any feature
    // is one empty line.
    let line = line.trim_start_matches('\u{1e}');
    if line.is_empty() {
        return Ok(Vec::new());
    }
    let feature: geojson::Feature = line.parse().context("Failed to parse GeoJSON")?;
    let tag = |name: &str| feature.property(name).and_then(|v| v.as_str());
    if tag("natural") != Some("water") || !tag("water").is_some_and(|w| WATER_TYPES.contains(&w)) {
        return Ok(Vec::new());
    }
    let mut polygons = feature
        .geometry
        .as_ref()
        .map(|g| geojson_geometry_to_polygons(&g.value))
        .unwrap_or_default();
    polygons.retain(|p| polygon_intersects_bbox(p, passage.corridor));
    Ok(polygons)
}

fn geojson_geometry_to_polygons(value: &geojson::GeometryValue) -> Vec<Polygon<f64>> {
    match value {
        geojson::GeometryValue::Polygon { coordinates } => {
            coords_to_polygon(coordinates).into_iter().collect()
        }
        geojson::GeometryValue::MultiPolygon { coordinates } => coordinates
            .iter()
            .filter_map(|c| coords_to_polygon(c))
            .collect(),
        _ => vec![],
    }
}

fn position_to_coord(p: &geojson::Position) -> Option<Coord<f64>> {
    if p.len() < 2 {
        return None;
    }
    Some(Coord { x: p[0], y: p[1] })
}

fn coords_to_polygon(coords: &[Vec<geojson::Position>]) -> Option<Polygon<f64>> {
    if coords.is_empty() {
        return None;
    }
    let exterior = LineString::new(coords[0].iter().filter_map(position_to_coord).collect());
    if exterior.0.len() < 3 {
        return None;
    }
    let holes: Vec<LineString<f64>> = coords[1..]
        .iter()
        .map(|ring| LineString::new(ring.iter().filter_map(position_to_coord).collect()))
        .filter(|ls| ls.0.len() >= 3)
        .collect();
    Some(Polygon::new(exterior, holes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use asw_core::passages::PASSAGES;

    #[test]
    fn keeps_only_wanted_water_in_the_passage() {
        let kiel = PASSAGES.iter().find(|p| p.name == "Kiel Canal").unwrap();
        let line = |tags: &str, lon: f64| {
            let (e, n) = (lon + 0.01, 54.01);
            format!(
                "\u{1e}{{\"type\":\"Feature\",\"properties\":{{{tags}}},\"geometry\":{{\
                 \"type\":\"Polygon\",\"coordinates\":[[[{lon},54.0],[{e},54.0],[{e},{n}],[{lon},54.0]]]}}}}"
            )
        };
        let count = |line: &str| passage_polygons(line, kiel).unwrap().len();
        let canal = r#""natural":"water","water":"canal""#;
        assert_eq!(count(&line(canal, 9.5)), 1);
        assert_eq!(count(&line(canal, 12.0)), 0, "outside the passage");
        assert_eq!(count(&line(r#""natural":"water","water":"pond""#, 9.5)), 0);
        assert_eq!(count(&line(r#""natural":"water""#, 9.5)), 0);
        assert_eq!(count(&line(r#""water":"canal""#, 9.5)), 0);
        assert_eq!(count(""), 0);
        assert!(passage_polygons("not json", kiel).is_err());
    }
}
