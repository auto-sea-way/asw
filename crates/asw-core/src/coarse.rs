//! Coarse graph and corridor search (graph format v5).
//!
//! A coarse node is one connected piece of water inside one res-3 H3 region.
//! A long route first finds coarse paths over these ~41k coarse nodes, then the
//! fine A* is limited to the regions along them. See the v5 design spec.

use crate::graph::{Adjacency, RoutingGraph};
use crate::h3::haversine_nm;
use crate::parallel::{in_parallel, Components};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

/// Resolution of the coarse regions.
pub const REGION_RES: u64 = 3;

/// Rings of coarse neighbours added around the coarse paths.
pub const CORRIDOR_RINGS: usize = 1;

/// The corridor holds one coarse path per entry, measured straight over this
/// many hops. A line between centres of coarse nodes is only a rough length,
/// and the two paths are often the two ways worth comparing: over single hops
/// New York to Rotterdam goes round Scotland, over two hops through the
/// Channel. The fine A* picks the way with the lower cost, which is nearly
/// always the shorter one.
const COARSE_SPANS: [u8; 2] = [1, 2];

/// Shorter great-circle distances skip the corridor: the full search takes a
/// few ms there, less than the coarse search costs (planet bench: no gain at
/// 534 nm, 1.5x at 1,265 nm).
// Fixed threshold; a short great circle can still hide a long
// detour (both sides of an isthmus), which then runs the full search as v4 did.
pub const CORRIDOR_MIN_NM: f64 = 500.0;

/// Region of an H3 cell: its res-3 parent, or the cell itself when it is
/// res 3 or coarser. Plain bit operations: set the resolution field to 3 and
/// the digits of resolutions 4..15 to 7 ("unused").
#[inline]
pub fn region_of(h3: u64) -> u64 {
    let res = (h3 >> 52) & 0xF;
    if res <= REGION_RES {
        return h3;
    }
    let digits_below = (1u64 << ((15 - REGION_RES) * 3)) - 1;
    (h3 & !(0xF << 52)) | (REGION_RES << 52) | digits_below
}

/// The coarse sections exactly as written to a v5 graph file.
#[derive(Default)]
pub(crate) struct CoarseSections {
    pub region: Vec<u64>,
    pub rep: Vec<u32>,
    pub size: Vec<u32>,
    /// lat, lon in microdegrees, two entries per coarse node.
    pub pos: Vec<i32>,
    pub offsets: Vec<u32>,
    pub targets: Vec<u32>,
}

impl CoarseSections {
    /// Build from the node ids and their neighbors.
    pub fn build(node_h3: &[u64], adj: &Adjacency) -> Self {
        let n = node_h3.len();

        // Pieces: nodes connected by edges that stay inside one region.
        let components = Components::new(n);
        in_parallel(n, |nodes| {
            for u in nodes {
                let region = region_of(node_h3[u]);
                for &v in adj.of(u) {
                    if v as usize > u && region_of(node_h3[v as usize]) == region {
                        components.join(u as u32, v);
                    }
                }
            }
        });
        // The label of a piece is its smallest member, which becomes its rep.
        let labels = components.labels();
        let mut pieces: Vec<(u64, u32)> = labels
            .iter()
            .enumerate()
            .filter(|&(i, &label)| i == label as usize)
            .map(|(i, &rep)| (region_of(node_h3[i]), rep))
            .collect();
        pieces.sort_unstable();
        let nc = pieces.len();
        let mut coarse_of_rep = vec![0u32; n];
        for (c, &(_, rep)) in pieces.iter().enumerate() {
            coarse_of_rep[rep as usize] = c as u32;
        }
        let coarse_of = |node: usize| coarse_of_rep[labels[node] as usize];

        // The edges between pieces.
        let mut links: Vec<(u32, u32)> = in_parallel(n, |nodes| {
            let mut links = Vec::new();
            for u in nodes {
                let c = coarse_of(u);
                let others = adj.of(u).iter().map(|&v| coarse_of(v as usize));
                links.extend(others.filter(|&other| other != c).map(|other| (c, other)));
            }
            links.sort_unstable();
            links.dedup();
            links
        })
        .concat();
        links.sort_unstable();
        links.dedup();
        let offsets = (0..=nc as u32)
            .map(|c| links.partition_point(|link| link.0 < c) as u32)
            .collect();

        let mut size = vec![0u32; nc];
        let mut acc = vec![[0f64; 3]; nc];
        let directions = in_parallel(n, |nodes| {
            node_h3[nodes]
                .iter()
                .map(|&h| {
                    let cell = h3o::CellIndex::try_from(h).expect("invalid H3 index");
                    let (lat, lon) = crate::h3::cell_center(cell);
                    let (lat, lon) = (lat.to_radians(), lon.to_radians());
                    [lat.cos() * lon.cos(), lat.cos() * lon.sin(), lat.sin()]
                })
                .collect::<Vec<[f64; 3]>>()
        });
        // Added up in node order: another order rounds differently, and the same
        // input would no longer give the same file.
        for (u, direction) in directions.iter().flatten().enumerate() {
            let c = coarse_of(u) as usize;
            size[c] += 1;
            for (sum, part) in acc[c].iter_mut().zip(direction) {
                *sum += part;
            }
        }
        let mut pos = Vec::with_capacity(nc * 2);
        for a in &acc {
            let lat = a[2].atan2((a[0] * a[0] + a[1] * a[1]).sqrt()).to_degrees();
            let lon = a[1].atan2(a[0]).to_degrees();
            pos.push((lat * 1e6).round() as i32);
            pos.push((lon * 1e6).round() as i32);
        }

        Self {
            region: pieces.iter().map(|p| p.0).collect(),
            rep: pieces.iter().map(|p| p.1).collect(),
            size,
            pos,
            offsets,
            targets: links.iter().map(|link| link.1).collect(),
        }
    }
}

/// Coarse node that contains `node`.
///
/// A region with one piece needs no search. Otherwise flood-fill from the
/// node inside its region, but only until it has seen more nodes than the
/// second-largest piece: past that point the node must be in the largest
/// piece. Finishing earlier gives the piece's smallest id, its rep.
pub fn coarse_node_of(graph: &RoutingGraph, node: u32) -> Option<u32> {
    let region = region_of(graph.node_h3(node));
    let regions = graph.coarse_regions();
    let lo = regions.partition_point(|&r| r < region);
    let hi = regions.partition_point(|&r| r <= region);
    match hi - lo {
        0 => return None,
        1 => return Some(lo as u32),
        _ => {}
    }
    let sizes = &graph.coarse_sizes()[lo..hi];
    let largest = (0..sizes.len()).max_by_key(|&i| sizes[i]).unwrap();
    let limit = (0..sizes.len())
        .filter(|&i| i != largest)
        .map(|i| sizes[i])
        .max()
        .unwrap() as usize;

    let mut seen = HashSet::from([node]);
    let mut stack = vec![node];
    let mut min_id = node;
    while let Some(u) = stack.pop() {
        for v in graph.neighbor_ids(u) {
            if region_of(graph.node_h3(v)) == region && seen.insert(v) {
                if seen.len() > limit {
                    return Some((lo + largest) as u32);
                }
                min_id = min_id.min(v);
                stack.push(v);
            }
        }
    }
    graph.coarse_reps()[lo..hi]
        .iter()
        .position(|&r| r == min_id)
        .map(|i| (lo + i) as u32)
}

/// Sorted region ids the fine search may use between `start` and `goal`, or
/// None when a corridor does not apply: both ends in one coarse node (a
/// short route) or no coarse path. The caller then searches the whole graph.
///
/// The coarse paths stay out of the areas `closures` closes. A coarse node
/// is a whole piece of water in a res-3 region, far too big to cut a canal
/// in the middle, so the region around a closed canal is closed here and
/// the paths go around. The ring added around them can still include such a
/// region, and the fine search may use its open water.
pub fn corridor(
    graph: &RoutingGraph,
    start: u32,
    goal: u32,
    closures: &crate::closures::Closures,
) -> Option<Vec<u64>> {
    let cs = coarse_node_of(graph, start)?;
    let ct = coarse_node_of(graph, goal)?;
    if cs == ct {
        return None;
    }
    let mut in_set = HashSet::new();
    for span in COARSE_SPANS {
        in_set.extend(coarse_path(graph, cs, ct, closures, span)?);
    }
    let mut frontier: Vec<u32> = in_set.iter().copied().collect();
    for _ in 0..CORRIDOR_RINGS {
        let mut next = Vec::new();
        for &u in &frontier {
            for &v in graph.coarse_neighbors(u) {
                if in_set.insert(v) {
                    next.push(v);
                }
            }
        }
        frontier = next;
    }
    let regions = graph.coarse_regions();
    let mut out: Vec<u64> = in_set.iter().map(|&c| regions[c as usize]).collect();
    out.sort_unstable();
    out.dedup();
    Some(out)
}

/// A* over the coarse nodes from `cs` to `ct`, with lengths measured straight
/// over up to `span` hops, as in `routing::astar`. None when `closures` leaves
/// no way through.
fn coarse_path(
    graph: &RoutingGraph,
    cs: u32,
    ct: u32,
    closures: &crate::closures::Closures,
    span: u8,
) -> Option<Vec<u32>> {
    let nc = graph.num_coarse() as usize;
    let regions = graph.coarse_regions();
    let (tlat, tlon) = graph.coarse_pos(ct);
    let mut g = vec![f64::INFINITY; nc];
    let mut prev = vec![u32::MAX; nc];
    let mut hops = vec![0u8; nc];
    let mut closed = vec![false; nc];
    let mut open = BinaryHeap::new();
    g[cs as usize] = 0.0;
    open.push(Reverse((0u64, cs)));
    while let Some(Reverse((_, u))) = open.pop() {
        if u == ct {
            break;
        }
        if std::mem::replace(&mut closed[u as usize], true) {
            continue;
        }
        let u_hops = hops[u as usize] % span;
        let a = (0..u_hops).fold(u, |c, _| prev[c as usize]);
        let (alat, alon) = graph.coarse_pos(a);
        for &v in graph.coarse_neighbors(u) {
            if closed[v as usize] {
                continue;
            }
            let (vlat, vlon) = graph.coarse_pos(v);
            if v != ct && closures.coarse_node_closed(vlat, vlon, regions[v as usize]) {
                continue;
            }
            let ng = g[a as usize] + haversine_nm(alat, alon, vlat, vlon);
            if ng < g[v as usize] {
                g[v as usize] = ng;
                prev[v as usize] = u;
                hops[v as usize] = u_hops + 1;
                // f >= 0, so the f64 bit pattern orders like the value.
                let f = ng + haversine_nm(vlat, vlon, tlat, tlon);
                open.push(Reverse((f.to_bits(), v)));
            }
        }
    }
    if prev[ct as usize] == u32::MAX {
        return None;
    }
    let mut path = vec![ct];
    let mut c = ct;
    while c != cs {
        c = prev[c as usize];
        path.push(c);
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::closures::Closures;
    use crate::graph::GraphBuilder;
    use h3o::{LatLng, Resolution};

    fn cell(lat: f64, lon: f64, res: Resolution) -> u64 {
        u64::from(LatLng::new(lat, lon).unwrap().to_cell(res))
    }

    #[test]
    fn region_of_matches_h3o_parent() {
        for &(lat, lon) in &[(0.0, 0.0), (36.8, 28.3), (-60.0, 170.0), (79.9, -100.0)] {
            for res in [
                Resolution::Four,
                Resolution::Seven,
                Resolution::Ten,
                Resolution::Thirteen,
            ] {
                let c = LatLng::new(lat, lon).unwrap().to_cell(res);
                let want = u64::from(c.parent(Resolution::Three).unwrap());
                assert_eq!(region_of(u64::from(c)), want, "{lat},{lon} res {res:?}");
            }
            let r3 = cell(lat, lon, Resolution::Three);
            assert_eq!(region_of(r3), r3);
            let r2 = cell(lat, lon, Resolution::Two);
            assert_eq!(region_of(r2), r2);
        }
    }

    /// Graph over `cells` (any order) with the given edges between their
    /// indices. Returns the graph and each cell's node id.
    fn build(cells: &[u64], edges: &[(usize, usize)]) -> (RoutingGraph, Vec<u32>) {
        let mut order: Vec<usize> = (0..cells.len()).collect();
        order.sort_by_key(|&i| cells[i]);
        let mut b = GraphBuilder::default();
        let mut ids = vec![0u32; cells.len()];
        for &i in &order {
            ids[i] = b.add_node(cells[i], 255);
        }
        for &(a, c) in edges {
            b.add_edge(ids[a], ids[c]);
        }
        (b.build(), ids)
    }

    /// Children of one res-3 cell, in a line of res-7 neighbours.
    fn children_chain(parent: h3o::CellIndex, count: usize) -> Vec<u64> {
        let center = parent.center_child(Resolution::Seven).unwrap();
        let mut out = vec![u64::from(center)];
        let mut cur = center;
        while out.len() < count {
            let next = cur
                .grid_disk::<Vec<_>>(1)
                .into_iter()
                .find(|c| {
                    !out.contains(&u64::from(*c)) && c.parent(Resolution::Three) == Some(parent)
                })
                .unwrap();
            out.push(u64::from(next));
            cur = next;
        }
        out
    }

    #[test]
    fn pieces_split_by_connectivity_inside_a_region() {
        // One region, two separate chains (3 and 2 nodes) = two coarse nodes.
        let parent = LatLng::new(10.0, 10.0).unwrap().to_cell(Resolution::Three);
        let c = children_chain(parent, 6);
        // chain A: c0-c1-c2, chain B: c4-c5 (c3 left out so they never touch)
        let cells = vec![c[0], c[1], c[2], c[4], c[5]];
        let (g, ids) = build(&cells, &[(0, 1), (1, 2), (3, 4)]);
        assert_eq!(g.num_coarse(), 2);
        assert_eq!(g.coarse_regions(), &[u64::from(parent); 2]);
        let mut sizes = g.coarse_sizes().to_vec();
        sizes.sort();
        assert_eq!(sizes, vec![2, 3]);
        // Every node finds the coarse node whose rep is in its own chain.
        let a = coarse_node_of(&g, ids[1]).unwrap();
        let b = coarse_node_of(&g, ids[4]).unwrap();
        assert_ne!(a, b);
        assert_eq!(coarse_node_of(&g, ids[0]), Some(a));
        assert_eq!(coarse_node_of(&g, ids[2]), Some(a));
        assert_eq!(coarse_node_of(&g, ids[3]), Some(b));
        assert_eq!(g.coarse_sizes()[a as usize], 3);
        assert_eq!(g.coarse_sizes()[b as usize], 2);
    }

    #[test]
    fn coarse_edges_follow_fine_edges_across_regions() {
        // Three regions in a row: A-B-C, fine edges only A-B and B-C.
        let pa = LatLng::new(0.0, 0.0).unwrap().to_cell(Resolution::Three);
        let pb = LatLng::new(0.0, 3.0).unwrap().to_cell(Resolution::Three);
        let pc = LatLng::new(0.0, 6.0).unwrap().to_cell(Resolution::Three);
        let cells: Vec<u64> = [pa, pb, pc]
            .iter()
            .map(|p| u64::from(p.center_child(Resolution::Seven).unwrap()))
            .collect();
        let (g, ids) = build(&cells, &[(0, 1), (1, 2)]);
        assert_eq!(g.num_coarse(), 3);
        let [ca, cb, cc] = [0, 1, 2].map(|i| coarse_node_of(&g, ids[i]).unwrap());
        assert_eq!(g.coarse_neighbors(ca), &[cb]);
        assert_eq!(g.coarse_neighbors(cc), &[cb]);
        let mut nb = g.coarse_neighbors(cb).to_vec();
        nb.sort();
        let mut want = vec![ca, cc];
        want.sort();
        assert_eq!(nb, want);
        // Centroid of a one-node piece is the cell centre.
        let (lat, lon) = g.coarse_pos(ca);
        let (nlat, nlon) = g.node_pos(ids[0]);
        assert!((lat - nlat).abs() < 1e-5 && (lon - nlon).abs() < 1e-5);
        // Corridor from A to C holds all three regions (path) and nothing else.
        let corr = corridor(&g, ids[0], ids[2], &Closures::DEFAULT).unwrap();
        let mut want = vec![u64::from(pa), u64::from(pb), u64::from(pc)];
        want.sort();
        assert_eq!(corr, want);
        // Same coarse node at both ends: no corridor.
        assert!(corridor(&g, ids[0], ids[0], &Closures::DEFAULT).is_none());
        // B closed: the only coarse path is gone.
        let closed = Closures::with_closed_regions(Vec::leak(vec![u64::from(pb)]));
        assert!(corridor(&g, ids[0], ids[2], &closed).is_none());
    }

    #[test]
    fn coarse_edges_of_many_pieces_match_a_plain_search() {
        // Seven regions of 49 nodes in many small pieces: each thread sees
        // parts of the same pieces.
        let center = LatLng::new(10.0, 10.0).unwrap().to_cell(Resolution::Three);
        let cells: Vec<u64> = center
            .grid_disk::<Vec<_>>(1)
            .into_iter()
            .flat_map(|region| region.children(Resolution::Five))
            .map(u64::from)
            .collect();
        let edges: Vec<(usize, usize)> = (0..250)
            .map(|i| (i * 7919 % cells.len(), (i * i * 31 + 5) % cells.len()))
            .filter(|(a, b)| a != b)
            .collect();
        let (g, ids) = build(&cells, &edges);
        let mut want = vec![std::collections::BTreeSet::new(); g.num_coarse() as usize];
        for &u in &ids {
            let piece = coarse_node_of(&g, u).unwrap();
            let others = g.neighbor_ids(u).map(|v| coarse_node_of(&g, v).unwrap());
            want[piece as usize].extend(others.filter(|&other| other != piece));
        }
        for (piece, want) in want.into_iter().enumerate() {
            let want: Vec<u32> = want.into_iter().collect();
            assert_eq!(g.coarse_neighbors(piece as u32), want, "piece {piece}");
        }
    }

    #[test]
    fn corridor_holds_the_way_of_each_span() {
        // Two ways of 8 hops along the equator, every node in its own region:
        // a zigzag, shorter over two hops, and two straight legs over a
        // corner, shorter hop by hop.
        let zigzag = (0..=8).map(|i| match i {
            0 | 8 => (0.0, 3.0 * i as f64),
            _ => (if i % 2 == 0 { -0.9 } else { 0.9 }, 3.0 * i as f64),
        });
        let corner = (1..8).map(|i| (2.0 + 0.5 * (4 - i32::abs(i - 4)) as f64, 3.0 * i as f64));
        let cells: Vec<u64> = zigzag
            .chain(corner)
            .map(|(lat, lon)| cell(lat, lon, Resolution::Seven))
            .collect();
        let zigzag: Vec<usize> = (0..=8).collect();
        let corner: Vec<usize> = [0].into_iter().chain(9..16).chain([8]).collect();
        let edges: Vec<(usize, usize)> = zigzag
            .windows(2)
            .chain(corner.windows(2))
            .map(|w| (w[0], w[1]))
            .collect();
        let (g, ids) = build(&cells, &edges);
        assert_eq!(g.num_coarse(), 16);
        let node = |i: usize| coarse_node_of(&g, ids[i]).unwrap();
        let path = |span| {
            let mut p = coarse_path(&g, node(0), node(8), &Closures::DEFAULT, span).unwrap();
            p.reverse();
            p
        };
        assert_eq!(path(1), corner.iter().map(|&i| node(i)).collect::<Vec<_>>());
        assert_eq!(path(2), zigzag.iter().map(|&i| node(i)).collect::<Vec<_>>());
        let corr = corridor(&g, ids[0], ids[8], &Closures::DEFAULT).unwrap();
        assert_eq!(corr.len(), 16);
    }

    #[test]
    fn coarse_path_starts_a_new_line_after_each_span() {
        // Two ways of 3 hops to node 3. With lines from node 0 to 2 and 2 to
        // 3, the way over the early corner is the short one; with lines from
        // node 0 to 1 and 1 to 3 it would be the way over the late corner. The
        // goal is back near the start, so the search tries both ways first.
        let at = [
            (0.0, 0.0),
            (2.0, 3.0),
            (0.0, 6.0),
            (0.0, 9.0),
            (0.0, 3.0),
            (-2.0, 6.0),
            (6.0, 0.0),
        ];
        let cells = at.map(|(lat, lon)| cell(lat, lon, Resolution::Seven));
        let edges = [(0, 1), (1, 2), (2, 3), (0, 4), (4, 5), (5, 3), (3, 6)];
        let (g, ids) = build(&cells, &edges);
        assert_eq!(g.num_coarse(), 7);
        let node = |i: usize| coarse_node_of(&g, ids[i]).unwrap();
        let path = coarse_path(&g, node(0), node(6), &Closures::DEFAULT, 2).unwrap();
        assert_eq!(path, [6, 3, 2, 1, 0].map(node));
    }

    #[test]
    fn flood_stops_early_inside_the_largest_piece() {
        // Big chain of 6 plus a separate single node in the same region: the
        // limit is 1, so a node of the big chain is resolved after 2 visits.
        let parent = LatLng::new(-20.0, 40.0).unwrap().to_cell(Resolution::Three);
        let c = children_chain(parent, 8);
        let cells = vec![c[0], c[1], c[2], c[3], c[4], c[5], c[7]];
        let edges: Vec<(usize, usize)> = (0..5).map(|i| (i, i + 1)).collect();
        let (g, ids) = build(&cells, &edges);
        assert_eq!(g.num_coarse(), 2);
        let big = coarse_node_of(&g, ids[3]).unwrap();
        assert_eq!(g.coarse_sizes()[big as usize], 6);
        let single = coarse_node_of(&g, ids[6]).unwrap();
        assert_eq!(g.coarse_sizes()[single as usize], 1);
        assert_eq!(g.coarse_reps()[single as usize], ids[6]);
    }
}
