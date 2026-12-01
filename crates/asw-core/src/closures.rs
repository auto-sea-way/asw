//! Areas a route may not enter: the ice cap, the seasonal Arctic passages
//! (closed unless the request sets `arctic`) and the man-made canals (closed
//! when the request sets `canals = false`). One `Closures` value answers for
//! a point, a segment and a coarse region, so the search, the smoothing and
//! the coarse corridor all close the same areas.

use crate::passages::{Bbox, PASSAGES};
use std::sync::LazyLock;

/// North of this latitude the sea is permanent pack ice: never routable.
/// The graph is built from land polygons only, so without this the Arctic
/// Ocean is open water and Asia-Europe routes go over the pole.
// ponytail: a fixed latitude and two boxes stand in for real ice data. Swap
// in a sea-ice mask (e.g. NSIDC median September extent) if routes near the
// ice edge ever matter.
pub const ICE_CAP_LAT: f64 = 80.0;

/// Seasonal Arctic passages, closed unless the request sets `arctic`.
/// Each box runs from the mainland coast up to the ice cap, cutting the
/// transit in the middle, so ports on either side stay reachable from their
/// own ocean.
const ARCTIC_PASSAGES: [Bbox; 2] = [
    // Northern Sea Route: Vilkitsky Strait and Severnaya Zemlya.
    Bbox::new(94.0, 75.5, 112.0, ICE_CAP_LAT),
    // Northwest Passage: across the Canadian Arctic Archipelago, from
    // Boothia to Queen Maud Gulf (Cambridge Bay stays outside).
    Bbox::new(-104.5, 67.0, -92.0, ICE_CAP_LAT),
];

/// Corridors of the passages with a `cut`, collected once: `in_canal` runs
/// on every relaxed edge into a cell inside the buffer.
static CANAL_CORRIDORS: LazyLock<Vec<Bbox>> = LazyLock::new(|| {
    PASSAGES
        .iter()
        .filter(|p| p.is_canal())
        .map(|p| p.corridor)
        .collect()
});

/// Cut boxes of the man-made canals, closed when a request sets
/// `canals = false`.
static CANAL_CUTS: LazyLock<Vec<Bbox>> =
    LazyLock::new(|| PASSAGES.iter().filter_map(|p| p.cut).collect());

/// Sorted res-3 regions that hold a canal cut. The coarse search keeps out
/// of them while the canals are closed (see `coarse::corridor`).
static CANAL_CUT_REGIONS: LazyLock<Vec<u64>> = LazyLock::new(|| {
    let mut regions: Vec<u64> = CANAL_CUTS
        .iter()
        .flat_map(|b| {
            [
                (b.min_lat, b.min_lon),
                (b.min_lat, b.max_lon),
                (b.max_lat, b.min_lon),
                (b.max_lat, b.max_lon),
            ]
        })
        .filter_map(|(lat, lon)| h3o::LatLng::new(lat, lon).ok())
        .map(|ll| u64::from(ll.to_cell(h3o::Resolution::Three)))
        .collect();
    regions.sort_unstable();
    regions.dedup();
    regions
});

/// Is the point inside the corridor of a man-made canal (a passage with a
/// `cut`)? A canal is narrower than most buffers, so every cell in it would
/// pay the shore penalty, and A* would rather sail around: Elbe to Kiel Bay
/// was 409 nm at a 0.1 nm buffer instead of 97 nm through the Kiel Canal.
/// Within these corridors the penalty is off, whether the canals are open
/// or closed.
#[inline]
pub(crate) fn in_canal(lat: f64, lon: f64) -> bool {
    CANAL_CORRIDORS.iter().any(|b| b.contains(lat, lon))
}

/// The areas one request closes. Cheap to copy: it only points at static
/// tables, so building one per request allocates nothing.
#[derive(Clone, Copy, Debug)]
pub struct Closures {
    arctic: &'static [Bbox],
    cuts: &'static [Bbox],
    cut_regions: &'static [u64],
}

impl Default for Closures {
    fn default() -> Self {
        Closures::DEFAULT
    }
}

impl Closures {
    /// The request defaults: Arctic passages closed, canals open.
    pub const DEFAULT: Closures = Closures {
        arctic: &ARCTIC_PASSAGES,
        cuts: &[],
        cut_regions: &[],
    };

    /// `arctic` opens the seasonal Arctic passages; the ice cap stays closed
    /// either way. `canals = false` closes the man-made canals.
    pub fn new(arctic: bool, canals: bool) -> Self {
        let (cuts, cut_regions): (&'static [Bbox], &'static [u64]) = if canals {
            (&[], &[])
        } else {
            (&CANAL_CUTS, &CANAL_CUT_REGIONS)
        };
        Closures {
            arctic: if arctic { &[] } else { &ARCTIC_PASSAGES },
            cuts,
            cut_regions,
        }
    }

    /// Canals closed through these res-3 regions only, for coarse tests.
    #[cfg(test)]
    pub(crate) fn with_closed_regions(regions: &'static [u64]) -> Self {
        Closures {
            cut_regions: regions,
            ..Closures::default()
        }
    }

    /// Is the point in the ice cap, in a closed Arctic passage, or in a
    /// closed canal?
    #[inline(always)]
    pub fn point_closed(&self, lat: f64, lon: f64) -> bool {
        lat > ICE_CAP_LAT
            || self.arctic.iter().any(|b| b.contains(lat, lon))
            || self.cuts.iter().any(|b| b.contains(lat, lon))
    }

    /// Does the planar lon/lat segment (the same geometry `crosses_land`
    /// tests) enter the ice cap, a closed Arctic passage or a closed canal?
    #[inline]
    pub fn segment_closed(&self, lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> bool {
        if lat1.max(lat2) > ICE_CAP_LAT {
            return true;
        }
        // A segment across the antimeridian is split into two pieces hugging
        // lon ±180, far from every box.
        if (lon1 - lon2).abs() > 180.0 {
            return false;
        }
        self.arctic.iter().chain(self.cuts).any(|b| {
            // Liang-Barsky: clip the segment's parameter range to the box.
            let (dx, dy) = (lon2 - lon1, lat2 - lat1);
            let (mut t0, mut t1) = (0.0f64, 1.0f64);
            for (p, q) in [
                (-dx, lon1 - b.min_lon),
                (dx, b.max_lon - lon1),
                (-dy, lat1 - b.min_lat),
                (dy, b.max_lat - lat1),
            ] {
                if p == 0.0 {
                    if q < 0.0 {
                        return false;
                    }
                } else if p < 0.0 {
                    t0 = t0.max(q / p);
                } else {
                    t1 = t1.min(q / p);
                }
            }
            t0 <= t1
        })
    }

    /// Does the res-3 region hold a closed canal? A coarse node is a whole
    /// piece of water in a res-3 region, far too big to cut a canal in the
    /// middle, so the coarse search closes the whole region.
    #[inline]
    pub fn region_closed(&self, region: u64) -> bool {
        self.cut_regions.binary_search(&region).is_ok()
    }

    /// May the coarse search enter a coarse node at (lat, lon) in `region`?
    /// Canals close through their region here, never through the cut box.
    #[inline]
    pub fn coarse_node_closed(&self, lat: f64, lon: f64, region: u64) -> bool {
        lat > ICE_CAP_LAT
            || self.arctic.iter().any(|b| b.contains(lat, lon))
            || self.region_closed(region)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(lat: f64, lon: f64) -> u64 {
        u64::from(
            h3o::LatLng::new(lat, lon)
                .unwrap()
                .to_cell(h3o::Resolution::Three),
        )
    }

    #[test]
    fn closed_canals_close_their_regions() {
        let closed = Closures::new(false, false);
        assert!(closed.region_closed(region(30.47, 32.35)), "Suez");
        assert!(!closed.region_closed(region(0.0, -140.0)), "no canal there");
        assert!(CANAL_CUT_REGIONS.is_sorted());
        let open = Closures::new(false, true);
        assert!(!open.region_closed(region(30.47, 32.35)), "canals are open");
    }

    #[test]
    fn suez_cut_closes_only_when_canals_are_closed() {
        assert!(!Closures::new(false, true).point_closed(30.47, 32.35));
        assert!(Closures::new(false, false).point_closed(30.47, 32.35));
        assert!(!Closures::new(false, true).segment_closed(32.4, 30.2, 32.3, 30.8));
        assert!(Closures::new(false, false).segment_closed(32.4, 30.2, 32.3, 30.8));
    }

    #[test]
    fn coarse_closes_canals_by_region_only() {
        let c = Closures::new(false, false);
        // Inside the Suez cut box but given a region with no cut: open.
        assert!(!c.coarse_node_closed(30.47, 32.35, region(0.0, -140.0)));
        assert!(c.coarse_node_closed(0.0, -140.0, region(30.47, 32.35)));
        assert!(
            c.coarse_node_closed(80.5, 0.0, region(0.0, -140.0)),
            "ice cap"
        );
        assert!(
            c.coarse_node_closed(74.5, -97.0, region(0.0, -140.0)),
            "NWP"
        );
        let arctic = Closures::new(true, true);
        assert!(!arctic.coarse_node_closed(74.5, -97.0, region(74.5, -97.0)));
    }

    #[test]
    fn canal_corridors_ignore_the_canals_flag() {
        // Kiel Canal corridor: the shore penalty is off, open or closed.
        assert!(in_canal(54.1, 9.42));
        assert!(!in_canal(0.0, -140.0));
    }
}
