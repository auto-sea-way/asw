use crate::coast::{CoastlineIndex, CoastlineSections, GRID_CELLS};
use crate::parallel::{as_atomic, in_parallel, Components};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

/// Quantization unit for `shore_dist`: 0.02 nm (~37 m) per step.
pub const SHORE_DIST_UNIT_NM: f64 = 0.02;
/// Saturation ceiling: 255 units = 5.1 nm. Distances beyond this store 255.
pub const SHORE_DIST_MAX_NM: f64 = SHORE_DIST_UNIT_NM * 255.0;

/// Quantize a shore distance (nm) to `shore_dist` units, rounding DOWN so
/// the stored clearance never overstates the real one.
///
/// A tiny epsilon is added before flooring to counter f64 division error
/// at exact unit boundaries (e.g. `5.1 / 0.02` evaluates to
/// `254.99999999999997` rather than `255.0`), which would otherwise round
/// an exact boundary down to the wrong unit.
pub fn quantize_shore_dist(nm: f64) -> u8 {
    (nm / SHORE_DIST_UNIT_NM + 1e-9).floor().clamp(0.0, 255.0) as u8
}

const _: () = assert!(
    cfg!(target_endian = "little"),
    "graph files are little-endian"
);

const MAGIC: [u8; 4] = *b"ASW\x05";
const VERSION_OFF: usize = 8; // u8 length + 63 bytes
const NUM_NODES_OFF: usize = 72;
const NUM_EDGES_OFF: usize = 76;
const NUM_RUNS_OFF: usize = 80;
const TABLE_OFF: usize = 88;
const SECTION_COUNT: usize = 16;
const HEADER_LEN: usize = TABLE_OFF + SECTION_COUNT * 16; // 344

const SEC_NODE_H3: usize = 0;
const SEC_OFFSETS: usize = 1;
const SEC_EDGE_TARGETS: usize = 2;
const SEC_SHORE_DIST: usize = 3;
const SEC_COAST_RUNS: usize = 4;
const SEC_COAST_BBOX: usize = 5;
const SEC_COAST_HEADS: usize = 6;
const SEC_COAST_DELTAS: usize = 7;
const SEC_GRID_OFFSETS: usize = 8;
const SEC_GRID_IDS: usize = 9;
const SEC_COARSE_REGION: usize = 10;
const SEC_COARSE_REP: usize = 11;
const SEC_COARSE_SIZE: usize = 12;
const SEC_COARSE_POS: usize = 13;
const SEC_COARSE_OFFSETS: usize = 14;
const SEC_COARSE_TARGETS: usize = 15;

/// Integer types that may be viewed directly in the mapped file.
pub trait Plain: Copy + private::Sealed {}
mod private {
    pub trait Sealed {}
}
macro_rules! plain {
    ($($t:ty),*) => { $(impl private::Sealed for $t {} impl Plain for $t {})* };
}
plain!(u8, u32, u64, i32, i16);

fn cast_slice<T: Plain>(bytes: &[u8]) -> &[T] {
    let size = std::mem::size_of::<T>();
    assert_eq!(
        bytes.len() % size,
        0,
        "section length is not a multiple of the element size"
    );
    assert_eq!(
        bytes.as_ptr() as usize % std::mem::align_of::<T>(),
        0,
        "section is not aligned"
    );
    // SAFETY: T is a plain integer (sealed), length and alignment checked
    // above, and the returned slice borrows `bytes`.
    unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const T, bytes.len() / size) }
}

fn bytes_of<T: Plain>(data: &[T]) -> &[u8] {
    // SAFETY: T is a plain integer with no padding.
    unsafe { std::slice::from_raw_parts(data.as_ptr() as *const u8, std::mem::size_of_val(data)) }
}

enum Bytes {
    Mmap(memmap2::Mmap),
    /// u64-backed so every 8-aligned section offset stays aligned in memory.
    Owned {
        buf: Vec<u64>,
        len: usize,
    },
}

impl Bytes {
    fn owned(src: &[u8]) -> Self {
        let mut buf = vec![0u64; src.len().div_ceil(8)];
        // SAFETY: the u64 buffer is at least src.len() bytes long.
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, src.len()) };
        dst.copy_from_slice(src);
        Bytes::Owned {
            buf,
            len: src.len(),
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Bytes::Mmap(m) => &m[..],
            Bytes::Owned { buf, len } => &bytes_of(buf)[..*len],
        }
    }
}

#[derive(Clone, Copy)]
struct Section {
    off: usize,
    len: usize,
}

/// File layout: 344-byte header, then sixteen 8-byte-aligned little-endian
/// sections: the v4 ten plus the coarse graph (see the v4 and v5 design
/// specs). The struct is a view over the bytes;
/// nothing is decoded at open time.
///
/// Nodes are H3 cell indices in strictly ascending order (array index =
/// node id). Edges are CSR: `offsets` into a varint stream of ascending
/// target deltas. Weights are recomputed at query time as centre-to-centre
/// haversine, so nothing per edge is stored but the id.
pub struct RoutingGraph {
    bytes: Bytes,
    version: String,
    num_nodes: u32,
    num_edges: u32,
    num_runs: u32,
    sections: [Section; SECTION_COUNT],
}

impl std::fmt::Debug for RoutingGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingGraph")
            .field("version", &self.version)
            .field("num_nodes", &self.num_nodes)
            .field("num_edges", &self.num_edges)
            .field("num_runs", &self.num_runs)
            .finish()
    }
}

impl RoutingGraph {
    /// Memory-map a v5 file. `populate` asks the kernel to read the whole
    /// file in at open (MAP_POPULATE on Linux, MADV_WILLNEED elsewhere) and
    /// also runs the monotonicity scans over the two small CSR tables (the
    /// grid table alone is 26 MB, which a phone opening the file cold must
    /// not touch; a phone caller contains query-time panics itself).
    pub fn open(path: &Path, populate: bool) -> anyhow::Result<Self> {
        let file = std::fs::File::open(path)?;
        let mut opts = memmap2::MmapOptions::new();
        if populate {
            opts.populate();
        }
        // SAFETY: the file is only ever replaced whole by rename; a mapping
        // of the old inode stays valid until dropped.
        let mmap = unsafe { opts.map(&file)? };
        #[cfg(unix)]
        if populate {
            let _ = mmap.advise(memmap2::Advice::WillNeed);
        }
        Self::parse(Bytes::Mmap(mmap), populate)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> anyhow::Result<Self> {
        Self::parse(Bytes::owned(&bytes), true)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        std::fs::write(path, self.bytes.as_slice())?;
        Ok(())
    }

    fn parse(bytes: Bytes, scan_tables: bool) -> anyhow::Result<Self> {
        let b = bytes.as_slice();
        anyhow::ensure!(
            b.len() >= 4 && &b[..3] == b"ASW",
            "Not an ASW graph file (expected ASW magic header). Rebuild required."
        );
        anyhow::ensure!(
            b[3] == MAGIC[3],
            "Unsupported ASW graph version {} (expected 5). Rebuild required.",
            b[3]
        );
        anyhow::ensure!(b.len() >= HEADER_LEN, "graph header truncated");
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let vlen = b[VERSION_OFF] as usize;
        anyhow::ensure!(vlen <= 63, "graph version string too long");
        let version = std::str::from_utf8(&b[VERSION_OFF + 1..VERSION_OFF + 1 + vlen])?.to_string();
        let num_nodes = u32_at(NUM_NODES_OFF);
        let num_edges = u32_at(NUM_EDGES_OFF);
        let num_runs = u32_at(NUM_RUNS_OFF);
        let mut sections = [Section { off: 0, len: 0 }; SECTION_COUNT];
        for (i, s) in sections.iter_mut().enumerate() {
            let off = u64_at(TABLE_OFF + i * 16) as usize;
            let len = u64_at(TABLE_OFF + i * 16 + 8) as usize;
            anyhow::ensure!(off.is_multiple_of(8), "section {i} is not 8-byte aligned");
            anyhow::ensure!(
                off >= HEADER_LEN && off.saturating_add(len) <= b.len(),
                "section {i} extends beyond end of file"
            );
            *s = Section { off, len };
        }
        let n = num_nodes as usize;
        let r = num_runs as usize;
        let expect = |i: usize, len: usize, what: &str| -> anyhow::Result<()> {
            anyhow::ensure!(
                sections[i].len == len,
                "{what} section length {} != expected {len}",
                sections[i].len
            );
            Ok(())
        };
        expect(SEC_NODE_H3, n * 8, "node_h3")?;
        expect(SEC_OFFSETS, (n + 1) * 4, "offsets")?;
        expect(SEC_SHORE_DIST, n, "shore_dist")?;
        expect(SEC_COAST_RUNS, (r + 1) * 4, "coast_runs")?;
        expect(SEC_COAST_BBOX, r * 16, "coast_bbox")?;
        expect(SEC_COAST_HEADS, r * 8, "coast_heads")?;
        expect(SEC_GRID_OFFSETS, (GRID_CELLS + 1) * 4, "grid_offsets")?;
        anyhow::ensure!(
            sections[SEC_COAST_DELTAS].len.is_multiple_of(4),
            "coast_deltas length not a multiple of 4"
        );
        anyhow::ensure!(
            sections[SEC_GRID_IDS].len % 4 == 0,
            "grid_ids length not a multiple of 4"
        );
        anyhow::ensure!(
            sections[SEC_COARSE_REGION].len.is_multiple_of(8),
            "coarse_region length not a multiple of 8"
        );
        let nc = sections[SEC_COARSE_REGION].len / 8;
        expect(SEC_COARSE_REP, nc * 4, "coarse_rep")?;
        expect(SEC_COARSE_SIZE, nc * 4, "coarse_size")?;
        expect(SEC_COARSE_POS, nc * 8, "coarse_pos")?;
        expect(SEC_COARSE_OFFSETS, (nc + 1) * 4, "coarse_offsets")?;
        anyhow::ensure!(
            sections[SEC_COARSE_TARGETS].len.is_multiple_of(4),
            "coarse_targets length not a multiple of 4"
        );
        let g = Self {
            bytes,
            version,
            num_nodes,
            num_edges,
            num_runs,
            sections,
        };
        // CSR tables: first entry 0, last entry = target section length. With
        // `scan_tables` the two small tables are also checked for monotonicity
        // (a few ms, ~30 MB of pages); the node-sized `offsets` table is never
        // scanned, keeping open O(1) in the node count as the spec asks.
        let offsets: &[u32] = g.section(SEC_OFFSETS);
        anyhow::ensure!(offsets[0] == 0, "offsets[0] != 0");
        anyhow::ensure!(
            offsets[n] as usize == g.sections[SEC_EDGE_TARGETS].len,
            "offsets sentinel != edge_targets length"
        );
        let runs: &[u32] = g.section(SEC_COAST_RUNS);
        anyhow::ensure!(runs[0] == 0, "coast_runs[0] != 0");
        anyhow::ensure!(
            !scan_tables || runs.windows(2).all(|w| w[0] <= w[1]),
            "coast_runs not monotonic"
        );
        anyhow::ensure!(
            runs[r] as usize * 4 == g.sections[SEC_COAST_DELTAS].len,
            "coast_runs sentinel != coast_deltas length"
        );
        let grid: &[u32] = g.section(SEC_GRID_OFFSETS);
        anyhow::ensure!(grid[0] == 0, "grid_offsets[0] != 0");
        anyhow::ensure!(
            !scan_tables || grid.windows(2).all(|w| w[0] <= w[1]),
            "grid_offsets not monotonic"
        );
        anyhow::ensure!(
            grid[GRID_CELLS] as usize * 4 == g.sections[SEC_GRID_IDS].len,
            "grid_offsets sentinel != grid_ids length"
        );
        let coarse: &[u32] = g.section(SEC_COARSE_OFFSETS);
        anyhow::ensure!(coarse[0] == 0, "coarse_offsets[0] != 0");
        anyhow::ensure!(
            coarse[nc] as usize * 4 == g.sections[SEC_COARSE_TARGETS].len,
            "coarse_offsets sentinel != coarse_targets length"
        );
        anyhow::ensure!(
            !scan_tables || coarse.windows(2).all(|w| w[0] <= w[1]),
            "coarse_offsets not monotonic"
        );
        Ok(g)
    }

    fn section<T: Plain>(&self, i: usize) -> &[T] {
        let s = self.sections[i];
        cast_slice(&self.bytes.as_slice()[s.off..s.off + s.len])
    }

    pub fn num_nodes(&self) -> u32 {
        self.num_nodes
    }

    pub fn num_edges(&self) -> u32 {
        self.num_edges
    }

    /// Version string stored in the file header (set by the build).
    pub fn version(&self) -> &str {
        &self.version
    }

    /// All node H3 ids, strictly ascending. Index = node id.
    pub fn node_h3s(&self) -> &[u64] {
        self.section(SEC_NODE_H3)
    }

    pub fn node_h3(&self, node: u32) -> u64 {
        self.node_h3s()[node as usize]
    }

    /// Quantized distance to shore (SHORE_DIST_UNIT_NM units, 255 = >= 5.1 nm).
    pub fn shore_dist(&self, node: u32) -> u8 {
        self.section::<u8>(SEC_SHORE_DIST)[node as usize]
    }

    /// Binary search for an exact H3 cell index.
    pub fn h3_lookup(&self, h3: u64) -> Option<u32> {
        self.node_h3s().binary_search(&h3).ok().map(|i| i as u32)
    }

    pub fn coastline(&self) -> CoastlineIndex<'_> {
        CoastlineIndex::from_slices(
            self.section(SEC_COAST_RUNS),
            self.section(SEC_COAST_BBOX),
            self.section(SEC_COAST_HEADS),
            self.section(SEC_COAST_DELTAS),
            self.section(SEC_GRID_OFFSETS),
            self.section(SEC_GRID_IDS),
        )
    }

    /// Iterate neighbors of `node` as (target_id, weight_nm) pairs.
    pub fn neighbors(&self, node: u32) -> NeighborIter<'_> {
        let offsets: &[u32] = self.section(SEC_OFFSETS);
        let (start, end) = (
            offsets[node as usize] as usize,
            offsets[node as usize + 1] as usize,
        );
        let (src_lat, src_lon) = self.node_pos(node);
        NeighborIter {
            graph: self,
            data: &self.section::<u8>(SEC_EDGE_TARGETS)[start..end],
            pos: 0,
            prev_target: 0,
            src_lat,
            src_lon,
        }
    }

    /// Neighbour ids only, no centre decode. A* uses this with its own
    /// position cache; `neighbors()` computes the weight for everyone else.
    pub fn neighbor_ids(&self, node: u32) -> impl Iterator<Item = u32> + '_ {
        let offsets: &[u32] = self.section(SEC_OFFSETS);
        let (start, end) = (
            offsets[node as usize] as usize,
            offsets[node as usize + 1] as usize,
        );
        let data = &self.section::<u8>(SEC_EDGE_TARGETS)[start..end];
        let mut pos = 0usize;
        let mut prev = 0u32;
        std::iter::from_fn(move || {
            if pos >= data.len() {
                return None;
            }
            let (delta, new_pos) = crate::varint::decode(data, pos);
            pos = new_pos;
            prev += delta;
            Some(prev)
        })
    }

    /// Number of coarse nodes (connected pieces of water per res-3 region).
    pub fn num_coarse(&self) -> u32 {
        (self.sections[SEC_COARSE_REGION].len / 8) as u32
    }

    /// Region id per coarse node, non-decreasing.
    pub fn coarse_regions(&self) -> &[u64] {
        self.section(SEC_COARSE_REGION)
    }

    /// Smallest member node id per coarse node.
    pub fn coarse_reps(&self) -> &[u32] {
        self.section(SEC_COARSE_REP)
    }

    /// Member node count per coarse node.
    pub fn coarse_sizes(&self) -> &[u32] {
        self.section(SEC_COARSE_SIZE)
    }

    /// Centroid of a coarse node as (lat, lon) degrees.
    pub fn coarse_pos(&self, c: u32) -> (f64, f64) {
        let p: &[i32] = self.section(SEC_COARSE_POS);
        let i = c as usize * 2;
        (p[i] as f64 * 1e-6, p[i + 1] as f64 * 1e-6)
    }

    /// Coarse neighbour ids of a coarse node, ascending.
    pub fn coarse_neighbors(&self, c: u32) -> &[u32] {
        let offsets: &[u32] = self.section(SEC_COARSE_OFFSETS);
        let (a, b) = (
            offsets[c as usize] as usize,
            offsets[c as usize + 1] as usize,
        );
        &self.section::<u32>(SEC_COARSE_TARGETS)[a..b]
    }

    /// Decode H3 cell center coordinates to f64 (lat, lng) in degrees.
    pub fn node_pos(&self, node: u32) -> (f64, f64) {
        let cell = h3o::CellIndex::try_from(self.node_h3(node)).expect("invalid H3 index");
        crate::h3::cell_center(cell)
    }
}

/// Iterator over a node's neighbors, decoding varint target deltas and
/// computing each edge's length from the two cell centres.
pub struct NeighborIter<'a> {
    graph: &'a RoutingGraph,
    data: &'a [u8],
    pos: usize,
    prev_target: u32,
    src_lat: f64,
    src_lon: f64,
}

impl Iterator for NeighborIter<'_> {
    type Item = (u32, f32);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.data.len() {
            return None;
        }
        let (delta, new_pos) = crate::varint::decode(self.data, self.pos);
        self.pos = new_pos;
        let target = self.prev_target + delta;
        self.prev_target = target;
        // One cell-centre decode per edge. A* does not use this iterator: it
        // walks `neighbor_ids()` and computes weights from cached centres.
        let (lat, lon) = self.graph.node_pos(target);
        let weight_nm = crate::h3::haversine_nm(self.src_lat, self.src_lon, lat, lon) as f32;
        Some((target, weight_nm))
    }
}

#[derive(Default)]
pub struct GraphBuilder {
    /// H3 index per node, in the order added (must be strictly ascending).
    node_h3: Vec<u64>,
    /// Quantized shore distance per node.
    shore_dist: Vec<u8>,
    /// Node pairs, each connected both ways. An edge given twice, or once in
    /// each direction, is stored once.
    pub edges: Vec<(u32, u32)>,
    /// Coastline runs as (lon, lat) degrees.
    pub coastline_runs: Vec<Vec<(f64, f64)>>,
    /// Stored in the header; at most 63 bytes.
    pub version: String,
}

impl GraphBuilder {
    /// Empty builder whose file will carry `version` in its header.
    pub fn with_version(version: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            ..Self::default()
        }
    }

    /// Add a node with its quantized shore distance. Returns node ID.
    pub fn add_node(&mut self, h3_index: u64, shore_dist_q: u8) -> u32 {
        let id = self.node_h3.len() as u32;
        self.node_h3.push(h3_index);
        self.shore_dist.push(shore_dist_q);
        id
    }

    /// Add a bidirectional edge. Weights are not stored: the router computes
    /// centre-to-centre haversine at query time.
    pub fn add_edge(&mut self, src: u32, dst: u32) {
        self.edges.push((src, dst));
    }

    /// Keep only the largest connected component, renumbering node ids and
    /// preserving H3 order. Returns self unchanged when already connected.
    pub fn prune_to_main_component(mut self) -> Self {
        let n = self.node_h3.len();
        let components = Components::new(n);
        in_parallel(self.edges.len(), |part| {
            for &(a, b) in &self.edges[part] {
                components.join(a, b);
            }
        });
        let labels = components.labels();
        // Node count per component, at the position of its label.
        let mut sizes = vec![0usize; n];
        for &label in &labels {
            sizes[label as usize] += 1;
        }
        let Some(main) = (0..n).max_by_key(|&label| sizes[label]) else {
            return self;
        };
        if sizes[main] == n {
            return self;
        }
        tracing::info!(
            "Pruning {} nodes in {} small components (keeping {} in main component)",
            n - sizes[main],
            sizes.iter().filter(|&&size| size > 0).count() - 1,
            sizes[main],
        );
        let kept = |node: u32| labels[node as usize] == main as u32;
        let mut new_id = vec![0u32; n];
        let mut count = 0;
        for (old, new) in new_id.iter_mut().enumerate() {
            if kept(old as u32) {
                *new = count as u32;
                self.node_h3[count] = self.node_h3[old];
                self.shore_dist[count] = self.shore_dist[old];
                count += 1;
            }
        }
        self.node_h3.truncate(count);
        self.shore_dist.truncate(count);
        // Both ends of an edge are in one component.
        self.edges.retain_mut(|(a, b)| {
            let keep = kept(*a);
            (*a, *b) = (new_id[*a as usize], new_id[*b as usize]);
            keep
        });
        self
    }

    /// Write the v5 file. Panics on builder misuse (unsorted or invalid H3
    /// ids): the builder is the only writer, so this is the one place the
    /// invariants are checked. `open` is called when everything is encoded, so
    /// an existing file stays whole until then.
    pub fn write_to<W: Write>(
        self,
        open: impl FnOnce() -> std::io::Result<W>,
    ) -> std::io::Result<()> {
        let node_h3 = &self.node_h3;
        assert!(
            node_h3.is_sorted_by(|a, b| a < b),
            "nodes must be added in strictly ascending H3 order"
        );
        let invalid = in_parallel(node_h3.len(), |nodes| {
            node_h3[nodes]
                .iter()
                .find(|&&h3| h3o::CellIndex::try_from(h3).is_err())
        });
        if let Some(h3) = invalid.into_iter().flatten().next() {
            panic!("invalid H3 index {h3:#x}");
        }
        assert!(
            self.version.len() <= 63,
            "version string longer than 63 bytes"
        );

        let adj = Adjacency::new(node_h3.len(), &self.edges);
        drop(self.edges);
        let coarse = crate::coarse::CoarseSections::build(node_h3, &adj);
        let (offsets, edge_targets, num_edges) = adj.encode();
        let coast = CoastlineSections::from_runs(&self.coastline_runs);

        // In the order of the SEC_ numbers.
        let sections: [&[u8]; SECTION_COUNT] = [
            bytes_of(node_h3),
            bytes_of(&offsets),
            &edge_targets,
            &self.shore_dist,
            bytes_of(&coast.runs),
            bytes_of(&coast.bbox),
            bytes_of(&coast.heads),
            bytes_of(&coast.deltas),
            bytes_of(&coast.grid_offsets),
            bytes_of(&coast.grid_ids),
            bytes_of(&coarse.region),
            bytes_of(&coarse.rep),
            bytes_of(&coarse.size),
            bytes_of(&coarse.pos),
            bytes_of(&coarse.offsets),
            bytes_of(&coarse.targets),
        ];

        let mut header = [0u8; HEADER_LEN];
        let mut put = |at: usize, bytes: &[u8]| header[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, &MAGIC);
        put(VERSION_OFF, &[self.version.len() as u8]);
        put(VERSION_OFF + 1, self.version.as_bytes());
        put(NUM_NODES_OFF, &(node_h3.len() as u32).to_le_bytes());
        put(NUM_EDGES_OFF, &num_edges.to_le_bytes());
        put(NUM_RUNS_OFF, &((coast.runs.len() - 1) as u32).to_le_bytes());
        let mut offset = HEADER_LEN;
        for (i, section) in sections.iter().enumerate() {
            put(TABLE_OFF + i * 16, &(offset as u64).to_le_bytes());
            put(
                TABLE_OFF + i * 16 + 8,
                &(section.len() as u64).to_le_bytes(),
            );
            offset += section.len().next_multiple_of(8);
        }

        let mut out = open()?;
        out.write_all(&header)?;
        for section in sections {
            out.write_all(section)?;
            let padding = section.len().next_multiple_of(8) - section.len();
            out.write_all(&[0; 8][..padding])?;
        }
        Ok(())
    }

    /// The v5 file in memory.
    pub fn build_bytes(self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_to(|| Ok(&mut out)).expect("writing to memory");
        out
    }

    /// Build an in-memory graph (tests and small regional builds).
    pub fn build(self) -> RoutingGraph {
        RoutingGraph::from_bytes(self.build_bytes()).expect("builder wrote an invalid graph image")
    }
}

/// The neighbors of each node, one list after another.
pub(crate) struct Adjacency {
    /// Where the list of each node starts, and the end of the last one.
    starts: Vec<u32>,
    targets: Vec<u32>,
}

impl Adjacency {
    fn new(num_nodes: usize, edges: &[(u32, u32)]) -> Self {
        assert!(edges.len() <= (u32::MAX / 2) as usize, "too many edges");
        // Count the neighbors of node i in starts[i + 2], then sum up: that
        // leaves the start of node i in starts[i + 1], which moves to its end,
        // the start of node i + 1, while the list is filled.
        let mut starts = vec![0u32; num_nodes + 2];
        let counts = as_atomic(&mut starts);
        in_parallel(edges.len(), |part| {
            for &(a, b) in &edges[part] {
                counts[a as usize + 2].fetch_add(1, Relaxed);
                counts[b as usize + 2].fetch_add(1, Relaxed);
            }
        });
        for i in 2..starts.len() {
            starts[i] += starts[i - 1];
        }
        let mut targets = vec![0u32; edges.len() * 2];
        let (next, slots) = (as_atomic(&mut starts), as_atomic(&mut targets));
        in_parallel(edges.len(), |part| {
            for &(a, b) in &edges[part] {
                for (from, to) in [(a, b), (b, a)] {
                    let slot = next[from as usize + 1].fetch_add(1, Relaxed);
                    slots[slot as usize].store(to, Relaxed);
                }
            }
        });
        starts.pop();
        Self { starts, targets }
    }

    /// Neighbors of a node, in no particular order, possibly repeated.
    pub fn of(&self, node: usize) -> &[u32] {
        &self.targets[self.starts[node] as usize..self.starts[node + 1] as usize]
    }

    /// Sorted lists without repeats, as differences in varint encoding: the
    /// byte offset per node, the bytes, and the number of targets.
    fn encode(self) -> (Vec<u32>, Vec<u8>, u32) {
        let parts = in_parallel(self.starts.len() - 1, |nodes| {
            let mut bytes = Vec::new();
            let mut ends = Vec::with_capacity(nodes.len());
            let mut count = 0u32;
            let mut list = Vec::new();
            for node in nodes {
                list.clear();
                list.extend_from_slice(self.of(node));
                list.sort_unstable();
                list.dedup();
                let mut prev = 0u32;
                for &target in &list {
                    crate::varint::encode(target - prev, &mut bytes);
                    prev = target;
                }
                count += list.len() as u32;
                ends.push(bytes.len() as u32);
            }
            (ends, bytes, count)
        });
        let mut offsets = Vec::with_capacity(self.starts.len());
        offsets.push(0);
        let mut all = Vec::with_capacity(parts.iter().map(|p| p.1.len()).sum());
        let mut total = 0;
        for (ends, bytes, count) in parts {
            let base = all.len() as u32;
            offsets.extend(ends.iter().map(|end| base + end));
            all.extend_from_slice(&bytes);
            total += count;
        }
        (offsets, all, total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square_graph() -> RoutingGraph {
        // Use real H3 cells at resolution 5, sorted by H3 index
        let c0 = h3o::LatLng::new(0.0, 0.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let c1 = h3o::LatLng::new(0.0, 1.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let c2 = h3o::LatLng::new(1.0, 0.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let c3 = h3o::LatLng::new(1.0, 1.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);

        let mut cells: Vec<(u64, f64, f64)> = vec![
            (u64::from(c0), 0.0, 0.0),
            (u64::from(c1), 0.0, 1.0),
            (u64::from(c2), 1.0, 0.0),
            (u64::from(c3), 1.0, 1.0),
        ];
        cells.sort_by_key(|(h3, _, _)| *h3);

        let mut b = GraphBuilder::default();
        let mut ids = Vec::new();
        for (h3, _, _) in &cells {
            ids.push(b.add_node(*h3, 255));
        }

        // Find which sorted index corresponds to which original cell
        let idx_of = |target_h3: u64| -> u32 {
            cells
                .iter()
                .position(|(h3, _, _)| *h3 == target_h3)
                .unwrap() as u32
        };

        let n0 = idx_of(u64::from(c0));
        let n1 = idx_of(u64::from(c1));
        let n2 = idx_of(u64::from(c2));
        let n3 = idx_of(u64::from(c3));

        b.add_edge(n0, n1);
        b.add_edge(n1, n3);
        b.add_edge(n0, n2);
        b.add_edge(n2, n3);
        b.build()
    }

    #[test]
    fn graph_builder_counts() {
        let g = square_graph();
        assert_eq!(g.num_nodes(), 4);
        assert_eq!(g.num_edges(), 8); // 4 bidirectional = 8 directed
    }

    #[test]
    fn graph_neighbors() {
        let g = square_graph();
        // Just check node 0 has 2 neighbors
        let n0: Vec<(u32, f32)> = g.neighbors(0).collect();
        assert_eq!(n0.len(), 2);
    }

    #[test]
    fn graph_node_pos_h3_roundtrip() {
        let g = square_graph();
        // Each node should decode to a valid lat/lng
        for i in 0..g.num_nodes() {
            let (lat, lng) = g.node_pos(i);
            assert!((-90.0..=90.0).contains(&lat), "lat out of range: {}", lat);
            assert!((-180.0..=180.0).contains(&lng), "lng out of range: {}", lng);
        }
    }

    #[test]
    fn builder_produces_compact_format() {
        let c0 = h3o::LatLng::new(51.5, -0.1)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let c1 = h3o::LatLng::new(48.8, 2.3)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let c2 = h3o::LatLng::new(10.0, 10.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);

        let mut cells: Vec<(u64, f64, f64)> = vec![
            (u64::from(c0), 51.5, -0.1),
            (u64::from(c1), 48.8, 2.3),
            (u64::from(c2), 10.0, 10.0),
        ];
        cells.sort_by_key(|(h3, _, _)| *h3);

        let mut b = GraphBuilder::default();
        let mut ids = Vec::new();
        for (h3, _, _) in &cells {
            ids.push(b.add_node(*h3, 255));
        }

        let idx_of = |target_h3: u64| -> u32 {
            cells
                .iter()
                .position(|(h3, _, _)| *h3 == target_h3)
                .unwrap() as u32
        };

        let n0 = idx_of(u64::from(c0));
        let n1 = idx_of(u64::from(c1));
        let n2 = idx_of(u64::from(c2));

        b.add_edge(n0, n1);
        b.add_edge(n0, n2);

        let g = b.build();

        assert_eq!(g.num_nodes(), 3);
        assert_eq!(g.num_edges(), 4);

        let n0_neighbors: Vec<(u32, f32)> = g.neighbors(n0).collect();
        assert_eq!(n0_neighbors.len(), 2);

        let n1_neighbors: Vec<(u32, f32)> = g.neighbors(n1).collect();
        assert_eq!(n1_neighbors.len(), 1);
        assert_eq!(n1_neighbors[0].0, n0);
        let (lat0, lon0) = g.node_pos(n0);
        let (lat1, lon1) = g.node_pos(n1);
        let expected = crate::h3::haversine_nm(lat1, lon1, lat0, lon0);
        assert!((n1_neighbors[0].1 as f64 - expected).abs() < 1e-3);
    }

    fn square_graph_bytes() -> Vec<u8> {
        let c0 = h3o::LatLng::new(0.0, 0.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let c1 = h3o::LatLng::new(0.0, 1.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let mut cells = [u64::from(c0), u64::from(c1)];
        cells.sort_unstable();
        let mut b = GraphBuilder::default();
        let n0 = b.add_node(cells[0], 255);
        let n1 = b.add_node(cells[1], 255);
        b.add_edge(n0, n1);
        b.build_bytes()
    }

    #[test]
    fn build_bytes_layout_header() {
        let b = GraphBuilder::with_version("0.7.0 2026-10-03");
        let bytes = b.build_bytes();
        assert_eq!(&bytes[0..4], b"ASW\x05");
        assert_eq!(bytes[8] as usize, "0.7.0 2026-10-03".len());
        assert_eq!(&bytes[9..25], b"0.7.0 2026-10-03");
        assert_eq!(bytes.len() % 8, 0);
        let g = RoutingGraph::from_bytes(bytes).unwrap();
        assert_eq!(g.version(), "0.7.0 2026-10-03");
        assert_eq!(g.num_nodes(), 0);
        assert_eq!(g.coastline().run_count(), 0);
    }

    #[test]
    fn save_open_roundtrip_through_mmap() {
        let g = square_graph();
        let dir = std::env::temp_dir().join(format!("asw-v5-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("square.graph");
        g.save(&path).unwrap();
        let loaded = RoutingGraph::open(&path, false).unwrap();
        assert_eq!(loaded.num_nodes(), g.num_nodes());
        assert_eq!(loaded.num_edges(), g.num_edges());
        assert_eq!(loaded.node_h3s(), g.node_h3s());
        let a: Vec<(u32, f32)> = loaded.neighbors(0).collect();
        let b: Vec<(u32, f32)> = g.neighbors(0).collect();
        assert_eq!(a, b);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn coastline_roundtrips_through_the_file() {
        let b = GraphBuilder {
            coastline_runs: vec![vec![(28.4, 36.0), (28.4, 37.5)]],
            ..GraphBuilder::default()
        };
        let g = b.build();
        let coast = g.coastline();
        assert_eq!(coast.run_count(), 1);
        assert!(coast.crosses_land(28.3, 36.5, 28.5, 36.5));
        // The 1.5° step is subdivided into i16-sized collinear steps.
        let pts: Vec<(f64, f64)> = coast.run_points(0).collect();
        assert_eq!((pts[0], *pts.last().unwrap()), ((28.4, 36.0), (28.4, 37.5)));
        assert!(pts.iter().all(|p| p.0 == 28.4));
    }

    #[test]
    fn from_bytes_rejects_v3_and_garbage() {
        let err = RoutingGraph::from_bytes(b"ASW\x03whatever".to_vec()).unwrap_err();
        assert!(
            err.to_string().contains("Unsupported ASW graph version 3"),
            "got: {err}"
        );
        assert!(RoutingGraph::from_bytes(vec![4, 0, 0, 0]).is_err());
        assert!(RoutingGraph::from_bytes(Vec::new()).is_err());
    }

    #[test]
    fn from_bytes_rejects_truncated_file() {
        let bytes = square_graph_bytes();
        let cut = bytes[..bytes.len() - 8].to_vec();
        let err = RoutingGraph::from_bytes(cut).unwrap_err();
        assert!(err.to_string().contains("beyond end of file"), "got: {err}");
    }

    #[test]
    fn from_bytes_rejects_misaligned_section() {
        let mut bytes = square_graph_bytes();
        // Section 0 offset lives at header byte 88; nudge it by 4.
        let off = u64::from_le_bytes(bytes[88..96].try_into().unwrap());
        bytes[88..96].copy_from_slice(&(off + 4).to_le_bytes());
        let err = RoutingGraph::from_bytes(bytes).unwrap_err();
        assert!(err.to_string().contains("aligned"), "got: {err}");
    }

    #[test]
    fn from_bytes_rejects_wrong_section_length() {
        let mut bytes = square_graph_bytes();
        // num_nodes at byte 72: claim one node more than stored.
        let n = u32::from_le_bytes(bytes[72..76].try_into().unwrap());
        bytes[72..76].copy_from_slice(&(n + 1).to_le_bytes());
        assert!(RoutingGraph::from_bytes(bytes).is_err());
    }

    /// Corrupt-but-well-formed files: section lengths match the counts, but
    /// a CSR table is not monotonic. Must fail at open, not panic at query.
    #[test]
    fn from_bytes_rejects_non_monotonic_csr_tables() {
        let bytes = square_graph_bytes();
        let g = RoutingGraph::from_bytes(bytes.clone()).unwrap();
        let sec = |i: usize| {
            let off = u64::from_le_bytes(bytes[88 + i * 16..96 + i * 16].try_into().unwrap());
            off as usize
        };
        // offsets[0] must be 0: write 1 into it.
        let mut b1 = bytes.clone();
        let o = sec(1);
        b1[o..o + 4].copy_from_slice(&1u32.to_le_bytes());
        assert!(RoutingGraph::from_bytes(b1).is_err(), "offsets[0] != 0");
        // grid_offsets: make cell 1 smaller than cell 0 (non-monotonic).
        let mut b2 = bytes.clone();
        let o = sec(8);
        b2[o..o + 4].copy_from_slice(&5u32.to_le_bytes());
        assert!(
            RoutingGraph::from_bytes(b2).is_err(),
            "grid_offsets not monotonic"
        );
        // coast_runs[0] must be 0.
        let o = sec(4);
        let mut b3 = bytes.clone();
        b3[o..o + 4].copy_from_slice(&1u32.to_le_bytes());
        assert!(RoutingGraph::from_bytes(b3).is_err(), "coast_runs[0] != 0");
        drop(g);
    }

    /// `open(path, false)` is the phone path: it must not walk the 26 MB grid
    /// table (that alone makes 26 MB resident), so the monotonicity scans run
    /// only with `populate = true` or through `from_bytes`. Query-time panics
    /// on such a file are the caller's to contain.
    #[test]
    fn open_without_populate_skips_the_table_scans() {
        let mut bytes = square_graph_bytes();
        let off = u64::from_le_bytes(bytes[88 + 8 * 16..96 + 8 * 16].try_into().unwrap()) as usize;
        // grid_offsets[1] = 5 while [2] stays 0: non-monotonic, sentinel intact.
        bytes[off + 4..off + 8].copy_from_slice(&5u32.to_le_bytes());
        assert!(RoutingGraph::from_bytes(bytes.clone()).is_err());
        let dir = std::env::temp_dir().join(format!("asw-open-skip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("g.graph");
        std::fs::write(&path, &bytes).unwrap();
        assert!(RoutingGraph::open(&path, true).is_err());
        assert!(RoutingGraph::open(&path, false).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[should_panic(expected = "strictly ascending")]
    fn builder_panics_on_unsorted_nodes() {
        let c0 = h3o::LatLng::new(0.0, 0.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let c1 = h3o::LatLng::new(1.0, 1.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let (lo, hi) = (
            u64::from(c0).min(u64::from(c1)),
            u64::from(c0).max(u64::from(c1)),
        );
        let mut b = GraphBuilder::default();
        b.add_node(hi, 255);
        b.add_node(lo, 255);
        let _ = b.build_bytes();
    }

    #[test]
    fn neighbor_weights_are_centre_to_centre_haversine() {
        let g = square_graph();
        for n in 0..g.num_nodes() {
            let (lat, lon) = g.node_pos(n);
            for (t, w) in g.neighbors(n) {
                let (tlat, tlon) = g.node_pos(t);
                let expected = crate::h3::haversine_nm(lat, lon, tlat, tlon);
                assert!(
                    (w as f64 - expected).abs() < 1e-3,
                    "edge {n}->{t}: {w} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn neighbor_ids_match_neighbors_without_decoding() {
        let g = square_graph();
        for n in 0..g.num_nodes() {
            let ids: Vec<u32> = g.neighbor_ids(n).collect();
            let full: Vec<u32> = g.neighbors(n).map(|(t, _)| t).collect();
            assert_eq!(ids, full);
        }
    }

    #[test]
    fn res13_edge_weight_is_true_distance() {
        let center = h3o::LatLng::new(9.08, -79.68)
            .unwrap()
            .to_cell(h3o::Resolution::Thirteen);
        let neighbor = crate::h3::neighbors(center)[0];
        let (lat0, lon0) = crate::h3::cell_center(center);
        let (lat1, lon1) = crate::h3::cell_center(neighbor);
        let true_dist_nm = crate::h3::haversine_nm(lat0, lon0, lat1, lon1);
        assert!(true_dist_nm < 0.005);

        let mut cells = [u64::from(center), u64::from(neighbor)];
        cells.sort_unstable();
        let mut b = GraphBuilder::default();
        let n0 = b.add_node(cells[0], 255);
        let n1 = b.add_node(cells[1], 255);
        b.add_edge(n0, n1);
        let g = b.build();
        let (_, w) = g.neighbors(n0).next().unwrap();
        assert!(w > 0.0, "canal edges must never be free");
        assert!((w as f64 - true_dist_nm).abs() < 1e-6);
    }

    #[test]
    fn quantize_rounds_down_and_saturates() {
        assert_eq!(quantize_shore_dist(0.0), 0);
        assert_eq!(quantize_shore_dist(0.019), 0); // rounds down, not nearest
        assert_eq!(quantize_shore_dist(0.02), 1);
        assert_eq!(quantize_shore_dist(0.199), 9); // 9.95 -> 9
        assert_eq!(quantize_shore_dist(5.1), 255);
        assert_eq!(quantize_shore_dist(99.0), 255); // saturates
        assert_eq!(quantize_shore_dist(-1.0), 0); // clamps
    }

    #[test]
    fn prune_keeps_main_component_and_shore_dist() {
        // 3-node chain (main) + 1 isolated node, distinct shore_dist values.
        let coords = [(0.0, 0.0), (1.0, 0.0), (2.0, 0.0), (10.0, 10.0)];
        let mut entries: Vec<(u64, f64, f64, u8)> = coords
            .iter()
            .enumerate()
            .map(|(i, &(lat, lng))| {
                let cell = h3o::LatLng::new(lat, lng)
                    .unwrap()
                    .to_cell(h3o::Resolution::Five);
                (u64::from(cell), lat, lng, (i as u8 + 1) * 10) // 10,20,30,40
            })
            .collect();
        entries.sort_by_key(|(h3, _, _, _)| *h3);

        let mut b = GraphBuilder::default();
        let mut ids = Vec::new();
        for &(h3, _, _, q) in &entries {
            ids.push(b.add_node(h3, q));
        }
        // Chain the first three entries (by sorted order); leave the last isolated.
        b.add_edge(ids[0], ids[1]);
        b.add_edge(ids[1], ids[2]);
        let pruned = b.prune_to_main_component().build();
        assert_eq!(pruned.num_nodes(), 3);
        // Every surviving node keeps the shore_dist of the entry with its H3 index.
        for (i, &h3) in pruned.node_h3s().iter().enumerate() {
            let orig = entries.iter().find(|e| e.0 == h3).unwrap();
            assert_eq!(
                pruned.shore_dist(i as u32),
                orig.3,
                "node {i} shore_dist mismatch"
            );
        }
    }

    #[test]
    fn shore_dist_survives_save_load_roundtrip() {
        // Reuse the same construction pattern as the existing roundtrip test,
        // but with distinct shore_dist values per node.
        let c0 = h3o::LatLng::new(0.0, 0.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let c1 = h3o::LatLng::new(5.0, 5.0)
            .unwrap()
            .to_cell(h3o::Resolution::Five);
        let mut cells = vec![
            (u64::from(c0), 0.0, 0.0, 7u8),
            (u64::from(c1), 5.0, 5.0, 200u8),
        ];
        cells.sort_by_key(|(h3, _, _, _)| *h3);

        let mut b = GraphBuilder::default();
        let mut ids = Vec::new();
        for &(h3, _, _, q) in &cells {
            ids.push(b.add_node(h3, q));
        }
        b.add_edge(ids[0], ids[1]);
        let loaded = RoutingGraph::from_bytes(b.build_bytes()).unwrap();
        let q: Vec<u8> = (0..loaded.num_nodes())
            .map(|i| loaded.shore_dist(i))
            .collect();
        let expected: Vec<u8> = cells.iter().map(|c| c.3).collect();
        assert_eq!(q, expected);
    }
}
