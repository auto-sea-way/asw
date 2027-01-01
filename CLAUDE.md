# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

auto-sea-way — open source maritime auto-routing. Generates a global water-surface routing graph from OSM land polygon data using H3 hexagonal grid indexing. Pure Rust.

## Build & Run

```bash
# Local build (requires land_polygons.shp or directory of split shapefiles)
# Canal water extraction also requires osmium-tool: apt install osmium-tool (Linux) or brew install osmium-tool (macOS)
cargo build --release -p asw-cli
./target/release/asw build --shp path/to/land-polygons-split-4326 --output export/asw.graph

# Cloud build (Hetzner provisioning + remote build)
# HETZNER_TOKEN is auto-loaded from .env — no need to pass --hetzner-token
asw cloud build --bbox marmaris --output export/graph.bin --keep-server
asw cloud provision
asw cloud teardown
asw cloud status

# Serve routing API (ASW_API_KEY required, loaded from .env)
asw serve --graph export/asw.graph --port 3000

# Docker
docker build -t asw .
docker run -v asw-data:/data -p 3000:3000 asw

# Export GeoJSON for visualization
asw geojson --graph export/asw.graph --bbox marmaris --coastline --output export/asw.geojson
```

## Architecture

Rust workspace with 5 crates:

- **asw-core** — graph data structures, H3 utilities, routing algorithms
- **asw-build** — graph builder: reads shapefiles, creates H3 grid, builds edges
- **asw-serve** — HTTP API server (axum) for route queries
- **asw-cloud** — Hetzner provisioning + SSH/SCP + remote build pipeline
- **asw-cli** — CLI entry point, ties all crates together

## Key Design Decisions

- H3 hexagonal grid: adaptive multi-resolution cascade (res-3 ocean through res-10 shoreline, up to res-14 in passage corridors)
- Hierarchical cell elimination: test parent cell before expanding children
- Land polygons loaded without bbox filter — R-tree handles spatial queries efficiently
- Critical narrow passages (Suez, Panama, etc.) use resolution cascade corridors
- Graph format v5: flat little-endian sections, memory-mapped (`memmap2`), sorted `u64` node ids for O(log n) lookup, per-node `shore_dist: u8` (quantized distance-to-shore, 0.02 nm units, saturating at 5.1 nm), coastline runs as an i32 microdegree head plus i16 deltas per point, with a 0.1° grid index, edge weights recomputed as centre-to-centre haversine (nothing stored per edge but the target id), plus a coarse graph (one node per connected water piece per res-3 region) for corridor search on long routes. No cells north of 80°N. Specs: `docs/superpowers/specs/2026-09-27-graph-format-v4-design.md` (base) and `docs/superpowers/specs/2026-09-30-graph-format-v5-corridor-design.md` (coarse graph)
- Nearest-node snapping via H3 binary search (no R-tree) — sorted node_h3 vec is both coordinate store and spatial index
- Query-time endpoint stitching: routes start/end at the exact requested coordinates; clear line-of-sight pairs short-circuit to a direct great-circle leg without a graph search (shore-buffer aware; no graph densification needed for deep water)
- Route geometry is great-circle: smoothing and the direct-line shortcut test each candidate leg along its great circle sampled every `LEG_STEP_NM` (20 nm) with the planar coastline check, and output legs are split to the same step, so `distance_nm` (haversine sum) is the length of the returned polyline and any renderer draws it within 0.1 nm of the checked track (issue #65)
- A* measures lengths straight from an anchor up to `SPAN_HOPS` (4) hops back, plus `HOP_SHARE` (10 %) of the hop lengths. Hop by hop, a path is up to 15 % longer than its line depending on the heading, so two ways do not compare (Rotterdam to New York would go round Scotland). The shore penalty is charged on the hop length. The coarse search gives one path per entry of `COARSE_SPANS`; the corridor holds them all
- Smoothing is greedy (farthest visible raw node), then `refine_corners` moves each corner to the raw node with the shortest two legs among those that see both neighbours, or cuts it with two nodes. Every change must pass the same `leg_clear` check and shorten the route. With a shore buffer only, `shortest_over_anchors` then finds the shortest route over anchor nodes (the greedy corners plus 128 evenly spaced raw nodes), trying up to five cheaper legs per anchor with a bound and a 1 nm minimum gain; the greedy route is always possible, so the result is never longer (it fixed Cape Town to New York at a 1 nm buffer, which the greedy probes kept on the African coast). Without a buffer it changed no test route and only cost time, so it does not run
- Arctic: never routes north of 80°N; Northern Sea Route and Northwest Passage closed unless `arctic=true`
- Canals: `canals=false` closes the man-made canals at query time through the `cut` box of each entry in `PASSAGES` (same mechanism as the Arctic boxes)
- A* buffer pool (2 buffer sets, zero-filled, allocated on first use and reused) eliminates per-request allocation spikes
- Cloud builds: shell out to system `ssh`/`scp` for streaming output
- Hetzner API via reqwest (blocking), no SDK dependency
- Bbox presets: "dev", "dev-small", "marmaris" or custom min_lon,min_lat,max_lon,max_lat
- `.env` file in project root auto-loaded by CLI (dotenvy) — `HETZNER_TOKEN` and `ASW_API_KEY` picked up automatically
- API key auth: `/route` and `/info` require `X-Api-Key` header; `/health` and `/ready` are public
- `export/` directory for all output files (graphs, GeoJSON) — gitignored
- Docker: statically-linked musl binaries on distroless/static-debian12, graph auto-download via `ASW_GRAPH_URL`
- Readiness probe: server starts TCP listener immediately, `/ready` returns 503 until graph loaded
- Server memory: the graph is memory-mapped, so RSS is the file in page cache plus the A* buffer pages touched by queries (buffers are zero-filled and lazily allocated). Planet v4 measured on Linux: 1.44 GB file, `/ready` in 0.2 s from page cache, 1.38 GB RSS after open, 1.43 GB after transoceanic routes; a 4 GB instance is enough
- CI/CD: GitHub Actions for CI, Docker push to ghcr.io, and binary releases on version tags
