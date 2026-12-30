/// A lon/lat box. Points on the edges are inside.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bbox {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

impl Bbox {
    /// Same order as the `--bbox` option: min_lon, min_lat, max_lon, max_lat.
    pub const fn new(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Self {
        Bbox {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        }
    }

    /// Is the point (lat, lon) inside the box?
    #[inline]
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lon >= self.min_lon && lon <= self.max_lon && lat >= self.min_lat && lat <= self.max_lat
    }

    /// Do the two boxes share at least one point?
    pub fn intersects(&self, other: &Bbox) -> bool {
        self.max_lon >= other.min_lon
            && self.min_lon <= other.max_lon
            && self.max_lat >= other.min_lat
            && self.min_lat <= other.max_lat
    }
}

impl From<(f64, f64, f64, f64)> for Bbox {
    fn from((min_lon, min_lat, max_lon, max_lat): (f64, f64, f64, f64)) -> Self {
        Bbox::new(min_lon, min_lat, max_lon, max_lat)
    }
}

/// A critical maritime passage defined by a corridor bounding box.
///
/// The system uses zone cells at `ZONE_RESOLUTION` to identify which areas
/// of the main cascade should be refined further to `leaf_resolution`.
/// This extends the adaptive cascade into narrow waterways without
/// generating flat-resolution corridor cells.
pub struct Passage {
    pub name: &'static str,
    /// Where cells are refined, usually a box around the waterway. It also picks
    /// the water from the extract: every water polygon whose bounding box
    /// overlaps it, whole. So a small box can bring in a long stretch of river.
    pub corridor: Bbox,
    /// Cascade refines to this resolution within zone
    pub leaf_resolution: u8,
    /// Geofabrik PBF URL for water that is not inside the coastline: inland
    /// canals, and harbours behind a river mouth. None where the coastline
    /// already provides the water gaps.
    pub geofabrik_url: Option<&'static str>,
    /// Box across the middle of a man-made canal, closed when a request sets
    /// `canals=false`. It cuts the
    /// transit and leaves the ports at both ends reachable. None for natural
    /// straits and for dead-end channels.
    pub cut: Option<Bbox>,
}

impl Passage {
    /// A man-made canal: the passages that `canals=false` closes.
    pub fn is_canal(&self) -> bool {
        self.cut.is_some()
    }
}

/// H3 resolution used for passage-zone membership lookups.
pub const ZONE_RESOLUTION: u8 = 5;

/// Critical passages with corridor bounding boxes.
///
/// Leaf resolution guidelines by canal width:
/// - ~200m+ (Suez): res-11 (25m edge)
/// - ~33m (Panama locks): res-13 (3.5m edge)
/// - ~15m locks (Kiel): res-13 (3.5m edge)
/// - ~25m (Corinth, Lefkada): res-13 (3.5m edge)
/// - ~11m (Osor): res-14 (1.3m edge)
/// - Wide straits (Bosphorus, Dover, etc.): res-10
pub static PASSAGES: &[Passage] = &[
    Passage {
        name: "Suez Canal",
        corridor: Bbox::new(32.20, 29.85, 32.65, 31.32),
        leaf_resolution: 11,
        geofabrik_url: None, // sea-level canal, coastline provides gaps
        cut: Some(Bbox::new(32.20, 30.45, 32.65, 30.50)),
    },
    Passage {
        name: "Panama Canal",
        // West edge sits between the Gatun locks (-79.924) and the Rio Chagres
        // polygon below the dam (east end -79.930). The extract keeps every water
        // polygon that touches this box, and the river joins Gatun Lake at the
        // spillway, so a box that reaches it lets routes go over the dam.
        corridor: Bbox::new(-79.928, 8.88, -79.50, 9.42),
        leaf_resolution: 13, // bumped from 11 — lock channels need 3.5m edges
        geofabrik_url: Some("https://download.geofabrik.de/central-america/panama-latest.osm.pbf"),
        cut: Some(Bbox::new(-79.70, 9.04, -79.60, 9.06)),
    },
    Passage {
        name: "Kiel Canal",
        corridor: Bbox::new(9.05, 53.85, 10.20, 54.40),
        leaf_resolution: 13, // bumped from 11 — lock entrances need 3.5m edges
        geofabrik_url: Some(
            "https://download.geofabrik.de/europe/germany/schleswig-holstein-latest.osm.pbf",
        ),
        cut: Some(Bbox::new(9.40, 53.85, 9.45, 54.40)),
    },
    Passage {
        name: "Corinth Canal",
        corridor: Bbox::new(22.94, 37.88, 23.03, 37.96),
        leaf_resolution: 13,
        geofabrik_url: None, // sea-level canal, coastline provides gaps
        cut: Some(Bbox::new(22.980, 37.928, 22.988, 37.942)),
    },
    Passage {
        name: "Lefkada Canal",
        corridor: Bbox::new(20.69, 38.775, 20.75, 38.855),
        leaf_resolution: 13, // ~25m at the floating bridge
        geofabrik_url: None, // sea-level channel, coastline provides gaps
        cut: Some(Bbox::new(20.70, 38.805, 20.75, 38.815)),
    },
    Passage {
        name: "Potidea Canal",
        corridor: Bbox::new(23.31, 40.185, 23.345, 40.20),
        leaf_resolution: 12, // ~40m
        geofabrik_url: None,
        cut: Some(Bbox::new(23.327, 40.19, 23.331, 40.20)),
    },
    Passage {
        name: "Osor Channel",
        corridor: Bbox::new(14.38, 44.685, 14.405, 44.70),
        leaf_resolution: 14, // ~11m at the swing bridge, res-13 cells do not fit
        geofabrik_url: None,
        cut: Some(Bbox::new(14.3917, 44.6925, 14.3924, 44.6933)),
    },
    Passage {
        name: "Privlaka Channel",
        corridor: Bbox::new(14.455, 44.541, 14.468, 44.549),
        leaf_resolution: 14, // narrow cut at Mali Losinj, res-13 cells do not fit
        geofabrik_url: None,
        cut: Some(Bbox::new(14.4603, 44.5448, 14.4608, 44.5462)),
    },
    Passage {
        name: "Vistula Spit Canal",
        corridor: Bbox::new(19.30, 54.348, 19.325, 54.372),
        leaf_resolution: 13, // ~25m lock chamber
        geofabrik_url: None,
        cut: Some(Bbox::new(19.305, 54.355, 19.320, 54.358)),
    },
    // Natural straits — coastline already provides the water gaps
    Passage {
        name: "Evripos Strait",
        corridor: Bbox::new(23.57, 38.44, 23.62, 38.48),
        leaf_resolution: 13, // ~40m at the Chalkis old bridge, res-12 cells do not fit
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Trogir Channel",
        corridor: Bbox::new(16.235, 43.51, 16.265, 43.522),
        leaf_resolution: 13, // narrow, with bridges
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Menai Strait",
        corridor: Bbox::new(-4.20, 53.21, -4.15, 53.23),
        leaf_resolution: 12, // the Swellies between the two bridges, rocks and islets
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Poros Strait",
        corridor: Bbox::new(23.448, 37.490, 23.466, 37.502),
        leaf_resolution: 11, // ~130m east of Poros town
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "East River",
        corridor: Bbox::new(-73.97, 40.745, -73.93, 40.785),
        leaf_resolution: 11, // both channels around Roosevelt Island, ~200m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Swinomish Channel",
        corridor: Bbox::new(-122.53, 48.36, -122.47, 48.46),
        leaf_resolution: 12, // ~100m dredged channel
        geofabrik_url: None,
        cut: None,
    },
    // Harbour behind a river mouth: the water comes from the OSM extract
    Passage {
        name: "Sibenik Channel",
        corridor: Bbox::new(15.84, 43.71, 15.92, 43.75),
        leaf_resolution: 11, // St. Anthony Channel, ~150m; the harbour is river water in OSM
        geofabrik_url: Some("https://download.geofabrik.de/europe/croatia-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Bosphorus",
        corridor: Bbox::new(28.95, 40.95, 29.20, 41.28),
        leaf_resolution: 10,
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Dardanelles",
        corridor: Bbox::new(26.10, 39.95, 26.75, 40.50),
        leaf_resolution: 10,
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Malacca Strait",
        corridor: Bbox::new(103.35, 1.10, 103.90, 1.40),
        leaf_resolution: 10,
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Singapore Strait",
        corridor: Bbox::new(103.70, 1.15, 104.35, 1.30),
        leaf_resolution: 10,
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Messina Strait",
        corridor: Bbox::new(15.55, 38.05, 15.70, 38.35),
        leaf_resolution: 10,
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Dover Strait",
        corridor: Bbox::new(1.15, 50.85, 1.70, 51.20),
        leaf_resolution: 10,
        geofabrik_url: None,
        cut: None,
    },
    // ── New canals ──────────────────────────────────────────────────────
    Passage {
        name: "Houston Ship Channel",
        corridor: Bbox::new(-95.30, 29.30, -94.70, 29.80),
        leaf_resolution: 12,
        geofabrik_url: Some("https://download.geofabrik.de/north-america/us/texas-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Cape Cod Canal",
        corridor: Bbox::new(-70.65, 41.72, -70.48, 41.79),
        leaf_resolution: 12,
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/us/massachusetts-latest.osm.pbf",
        ),
        cut: Some(Bbox::new(-70.57, 41.75, -70.55, 41.785)),
    },
    Passage {
        name: "Cape May Canal",
        corridor: Bbox::new(-74.975, 38.945, -74.895, 38.972),
        leaf_resolution: 12, // ~100m
        geofabrik_url: None,
        cut: Some(Bbox::new(-74.94, 38.945, -74.93, 38.972)),
    },
    Passage {
        name: "Chesapeake-Delaware Canal",
        corridor: Bbox::new(-75.85, 39.40, -75.55, 39.60),
        leaf_resolution: 12,
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/us/delaware-latest.osm.pbf",
        ),
        cut: Some(Bbox::new(-75.70, 39.50, -75.68, 39.58)),
    },
    // The OSM coastline closes across the Elk River mouth, so the river and
    // Back Creek, the west end of the C&D Canal, are land. The river water is
    // only in the Maryland extract. A separate passage with no cut, so the
    // canal's shore penalty exemption stays inside the canal box.
    Passage {
        name: "Elk River and Back Creek",
        corridor: Bbox::new(-75.90, 39.49, -75.85, 39.53),
        leaf_resolution: 12,
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/us/maryland-latest.osm.pbf",
        ),
        cut: None,
    },
    // In OSM the canal polygon stops 49 m short of the Delaware River at
    // Reedy Point, so the east end connects through the Delaware City Branch
    // Channel, 35 m wide at its narrowest. Its water comes with the canal's
    // Delaware extract.
    Passage {
        name: "Delaware City Branch Channel",
        corridor: Bbox::new(-75.600, 39.556, -75.585, 39.580),
        leaf_resolution: 13,
        geofabrik_url: None,
        cut: None,
    },
    // Narrow sounds found by the ferry-route audit: OSM route=ferry lines whose
    // route was much longer than the ferry line. One box per blocked stretch;
    // the comment is the narrowest width measured land to land along the line.
    Passage {
        name: "Kinn, Norway 1",
        corridor: Bbox::new(5.1126, 61.8936, 5.1255, 61.9039),
        leaf_resolution: 12, // ~97m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Måløy, Norway",
        corridor: Bbox::new(5.1200, 61.9276, 5.1244, 61.9310),
        leaf_resolution: 11, // ~134m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Österåker, Sweden 1",
        corridor: Bbox::new(18.5774, 59.4283, 18.6016, 59.4566),
        leaf_resolution: 13, // ~21m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Österåker, Sweden 2",
        corridor: Bbox::new(18.6312, 59.4649, 18.6343, 59.4676),
        leaf_resolution: 11, // ~208m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Värmdö, Sweden 1",
        corridor: Bbox::new(18.6349, 59.4244, 18.6415, 59.4287),
        leaf_resolution: 11, // ~190m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Värmdö, Sweden 2",
        corridor: Bbox::new(18.5478, 59.4198, 18.5551, 59.4224),
        leaf_resolution: 13, // ~34m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Värmdö, Sweden 3",
        corridor: Bbox::new(18.4813, 59.4430, 18.4840, 59.4513),
        leaf_resolution: 12, // ~97m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Storäng, Sweden 1",
        corridor: Bbox::new(18.9250, 59.6449, 18.9283, 59.6474),
        leaf_resolution: 11, // ~174m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Storäng, Sweden 2",
        corridor: Bbox::new(18.9188, 59.6354, 18.9219, 59.6380),
        leaf_resolution: 11, // ~192m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Gothenburg southern archipelago, Sweden 1",
        corridor: Bbox::new(11.7874, 57.6151, 11.7996, 57.6213),
        leaf_resolution: 12, // ~48m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Gothenburg southern archipelago, Sweden 2",
        corridor: Bbox::new(11.7796, 57.5876, 11.7989, 57.6090),
        leaf_resolution: 12, // ~76m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Styrsö, Sweden",
        corridor: Bbox::new(11.7689, 57.6205, 11.7718, 57.6229),
        leaf_resolution: 11, // ~266m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Kragerø, Norway",
        corridor: Bbox::new(9.4497, 58.8626, 9.5071, 58.8857),
        leaf_resolution: 12, // ~54m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Ričina, Croatia",
        corridor: Bbox::new(15.2528, 44.0918, 15.2588, 44.0960),
        leaf_resolution: 11, // ~118m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Ždrelašćica, Croatia",
        corridor: Bbox::new(15.2497, 44.0116, 15.2628, 44.0221),
        leaf_resolution: 12, // ~54m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Muće, Croatia",
        corridor: Bbox::new(15.1455, 44.0232, 15.1494, 44.0257),
        leaf_resolution: 11, // ~149m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Zadar Poluotok, Croatia",
        corridor: Bbox::new(15.2201, 44.1161, 15.2279, 44.1201),
        leaf_resolution: 12, // ~72m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Zadar archipelago, Croatia 1",
        corridor: Bbox::new(15.1432, 43.9483, 15.1486, 43.9507),
        leaf_resolution: 11, // ~167m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Zadar archipelago, Croatia 2",
        corridor: Bbox::new(15.1663, 43.9338, 15.1717, 43.9380),
        leaf_resolution: 12, // ~77m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Djurgården, Sweden 1",
        corridor: Bbox::new(18.7266, 59.4543, 18.7520, 59.4667),
        leaf_resolution: 13, // ~35m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Österåker, Sweden 3",
        corridor: Bbox::new(18.7889, 59.4930, 18.8022, 59.4952),
        leaf_resolution: 11, // ~246m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Österåker, Sweden 4",
        corridor: Bbox::new(18.7726, 59.4905, 18.7750, 59.4932),
        leaf_resolution: 11, // ~188m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Djurgården, Sweden 2",
        corridor: Bbox::new(18.7481, 59.4761, 18.7504, 59.4791),
        leaf_resolution: 11, // ~138m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Värmdö, Sweden 4",
        corridor: Bbox::new(18.7659, 59.3835, 18.7743, 59.3919),
        leaf_resolution: 12, // ~42m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Gomalandet, Norway",
        corridor: Bbox::new(7.7326, 63.1107, 7.7567, 63.1165),
        leaf_resolution: 13, // ~40m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Houtskär, Finland 1",
        corridor: Bbox::new(21.1628, 60.3547, 21.1806, 60.3615),
        leaf_resolution: 11, // ~139m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Houtskär, Finland 2",
        corridor: Bbox::new(21.1561, 60.3288, 21.1637, 60.3422),
        leaf_resolution: 13, // ~3m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Houtskär, Finland 3",
        corridor: Bbox::new(21.1797, 60.3246, 21.1828, 60.3270),
        leaf_resolution: 11, // ~207m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Houtskär, Finland 4",
        corridor: Bbox::new(21.1851, 60.3764, 21.1919, 60.3798),
        leaf_resolution: 11, // ~226m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Houtskär, Finland 5",
        corridor: Bbox::new(21.1899, 60.3136, 21.1983, 60.3168),
        leaf_resolution: 13, // ~30m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Houtskär, Finland 6",
        corridor: Bbox::new(21.2120, 60.3091, 21.2202, 60.3129),
        leaf_resolution: 11, // ~147m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Pyin Gyi, Myanmar",
        corridor: Bbox::new(98.5300, 13.1665, 98.5358, 13.1772),
        leaf_resolution: 11, // ~179m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Min Ka Kye, Myanmar",
        corridor: Bbox::new(98.5744, 13.2463, 98.5765, 13.2495),
        leaf_resolution: 11, // ~238m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Kyat Kone, Myanmar",
        corridor: Bbox::new(98.5623, 13.1890, 98.5729, 13.1943),
        leaf_resolution: 11, // ~208m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Österåker, Sweden 5",
        corridor: Bbox::new(18.8257, 59.4760, 18.8310, 59.4838),
        leaf_resolution: 11, // ~104m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Djurgården, Sweden 3",
        corridor: Bbox::new(18.7500, 59.4626, 18.7629, 59.4664),
        leaf_resolution: 11, // ~127m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Hardbakke, Norway",
        corridor: Bbox::new(4.8204, 61.0474, 4.8226, 61.0498),
        leaf_resolution: 11, // ~203m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Steinsund, Norway",
        corridor: Bbox::new(4.8176, 61.0551, 4.8378, 61.0752),
        leaf_resolution: 13, // ~27m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Solund, Norway",
        corridor: Bbox::new(4.7902, 61.1090, 4.8055, 61.1130),
        leaf_resolution: 11, // ~194m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Buvika, Norway",
        corridor: Bbox::new(9.2349, 58.7193, 9.2629, 58.7314),
        leaf_resolution: 12, // ~57m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Øysang, Norway",
        corridor: Bbox::new(9.2541, 58.7468, 9.2604, 58.7522),
        leaf_resolution: 13, // ~26m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Bodø, Norway",
        corridor: Bbox::new(13.8999, 67.4055, 13.9825, 67.4302),
        leaf_resolution: 12, // ~78m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Kinn, Norway 2",
        corridor: Bbox::new(4.8143, 61.6057, 4.8569, 61.6203),
        leaf_resolution: 12, // ~54m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Skorpa, Norway",
        corridor: Bbox::new(4.7826, 61.5860, 4.7850, 61.5895),
        leaf_resolution: 11, // ~213m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Soukka, Finland",
        corridor: Bbox::new(24.6659, 60.1176, 24.6701, 60.1203),
        leaf_resolution: 12, // ~82m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Suvisaaristo, Finland",
        corridor: Bbox::new(24.6835, 60.1144, 24.6974, 60.1290),
        leaf_resolution: 11, // ~175m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Kamijima, Japan",
        corridor: Bbox::new(133.1694, 34.2808, 133.1782, 34.2937),
        leaf_resolution: 11, // ~122m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Ōsakikamijima, Japan",
        corridor: Bbox::new(133.0823, 34.3039, 133.0882, 34.3127),
        leaf_resolution: 11, // ~140m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Sandhamn, Sweden",
        corridor: Bbox::new(18.9112, 59.2886, 18.9226, 59.2929),
        leaf_resolution: 12, // ~51m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Rindö, Sweden",
        corridor: Bbox::new(18.3546, 59.3831, 18.4001, 59.4036),
        leaf_resolution: 11, // ~229m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Kure, Japan",
        corridor: Bbox::new(132.8533, 34.1876, 132.8654, 34.1961),
        leaf_resolution: 11, // ~142m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Storhaug, Norway",
        corridor: Bbox::new(5.7392, 58.9713, 5.7498, 58.9755),
        leaf_resolution: 11, // ~129m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Langøy, Norway",
        corridor: Bbox::new(5.7715, 59.0019, 5.7844, 59.0047),
        leaf_resolution: 12, // ~86m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Rönnäng, Sweden",
        corridor: Bbox::new(11.5706, 57.9231, 11.6030, 57.9370),
        leaf_resolution: 13, // ~5m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Grötö, Sweden 1",
        corridor: Bbox::new(11.6855, 57.6940, 11.6889, 57.6961),
        leaf_resolution: 12, // ~50m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Grötö, Sweden 2",
        corridor: Bbox::new(11.6832, 57.7069, 11.6886, 57.7126),
        leaf_resolution: 11, // ~135m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Hjuvik, Sweden",
        corridor: Bbox::new(11.6995, 57.7068, 11.7041, 57.7095),
        leaf_resolution: 13, // ~10m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Grötö, Sweden 3",
        corridor: Bbox::new(11.6659, 57.6976, 11.6698, 57.7001),
        leaf_resolution: 12, // ~71m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Malkenes, Norway",
        corridor: Bbox::new(5.6861, 60.0756, 5.6889, 60.0778),
        leaf_resolution: 13, // ~9m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Bjørnafjorden, Norway",
        corridor: Bbox::new(5.7044, 60.0473, 5.7072, 60.0533),
        leaf_resolution: 11, // ~155m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Tysnes, Norway",
        corridor: Bbox::new(5.7098, 60.0326, 5.7122, 60.0353),
        leaf_resolution: 11, // ~255m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Nes, Norway",
        corridor: Bbox::new(6.0039, 59.9849, 6.0076, 59.9878),
        leaf_resolution: 11, // ~220m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Laajasalo, Finland",
        corridor: Bbox::new(25.0264, 60.1782, 25.0687, 60.1893),
        leaf_resolution: 14, // ~10m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Fossá, Faroe Islands",
        corridor: Bbox::new(-6.5243, 62.2921, -6.5201, 62.2989),
        leaf_resolution: 11, // ~149m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Drivenes, Norway",
        corridor: Bbox::new(5.2002, 60.0068, 5.2077, 60.0163),
        leaf_resolution: 13, // ~27m
        geofabrik_url: None,
        cut: None,
    },
    // Narrow channels to ports found with 500 random port pairs: the fjord,
    // bay or river behind each one had no cells, so routes to the port ended
    // with a land leg. The comment is the narrowest width of the widest water
    // path from the port to the open sea.
    Passage {
        name: "Kirke Narrows, Chile",
        corridor: Bbox::new(-73.0149, -52.0612, -73.0027, -52.0558),
        leaf_resolution: 11, // ~125m, the way into Ultima Esperanza and Puerto Natales
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Hario Strait, Japan",
        corridor: Bbox::new(129.7516, 33.0502, 129.7626, 33.0570),
        leaf_resolution: 11, // ~170m, the way into Omura Bay
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Oder at Szczecin, Poland",
        corridor: Bbox::new(14.5813, 53.4279, 14.6386, 53.5211),
        leaf_resolution: 11, // ~170m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Piast Canal, Poland",
        // A sea-level fairway from the Szczecin Lagoon to the Swina, with no
        // locks, so `canals=false` keeps it open (like the Houston Ship Channel).
        corridor: Bbox::new(14.2799, 53.8059, 14.3432, 53.8526),
        leaf_resolution: 11, // ~170m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Randers Fjord, Denmark",
        corridor: Bbox::new(10.0475, 56.4547, 10.2223, 56.4851),
        leaf_resolution: 12, // ~68m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Iddefjord, Norway",
        corridor: Bbox::new(11.2391, 59.0896, 11.3810, 59.1203),
        leaf_resolution: 12, // ~87m, Svinesund to Halden
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Svelvik, Norway",
        corridor: Bbox::new(10.4062, 59.6077, 10.4175, 59.6194),
        leaf_resolution: 11, // ~145m, the way into the Drammensfjord
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Drammen, Norway",
        corridor: Bbox::new(10.2180, 59.7291, 10.2433, 59.7381),
        leaf_resolution: 11, // ~144m, the river mouth at the port
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Banes Bay, Cuba",
        corridor: Bbox::new(-75.6855, 20.8767, -75.6708, 20.8857),
        leaf_resolution: 11, // ~129m, the bay entrance
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Morlaix River, France",
        corridor: Bbox::new(-3.8640, 48.5857, -3.8336, 48.6234),
        leaf_resolution: 13, // ~34m
        geofabrik_url: None,
        cut: None,
    },
    Passage {
        name: "Lower Elbe, Germany",
        corridor: Bbox::new(9.33, 53.55, 9.85, 53.83),
        leaf_resolution: 10, // ~2 km
        geofabrik_url: Some(
            "https://download.geofabrik.de/europe/germany/schleswig-holstein-latest.osm.pbf",
        ),
        cut: None,
    },
    Passage {
        name: "Port of Hamburg, Germany",
        corridor: Bbox::new(9.70, 53.50, 9.96, 53.55),
        leaf_resolution: 11, // ~300m in the Koehlbrand
        geofabrik_url: Some("https://download.geofabrik.de/europe/germany/hamburg-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Scheldt at Antwerp, Belgium",
        // Ends short of the Zoommeer, so the Scheldt-Rhine Canal stays a dead
        // end and Antwerp to Rotterdam goes by sea.
        corridor: Bbox::new(4.21, 51.24, 4.39, 51.39),
        leaf_resolution: 11, // ~400m
        geofabrik_url: Some("https://download.geofabrik.de/europe/belgium-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Port of Rotterdam, Netherlands",
        // From the sea to the city docks.
        corridor: Bbox::new(4.05, 51.865, 4.52, 51.985),
        leaf_resolution: 11, // ~400m
        geofabrik_url: Some(
            "https://download.geofabrik.de/europe/netherlands/zuid-holland-latest.osm.pbf",
        ),
        cut: None,
    },
    // The St Lawrence from the sea to Montreal. Each box overlaps the
    // bounding box of one stretch of the river, which brings in the whole
    // stretch; a box over the whole river would also bring in thousands of
    // lakes.
    Passage {
        name: "St Lawrence at Montreal, Canada",
        corridor: Bbox::new(-73.55, 45.50, -73.12, 46.03),
        leaf_resolution: 11, // ~600m
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/canada/quebec-latest.osm.pbf",
        ),
        cut: None,
    },
    Passage {
        name: "Lac Saint-Pierre, Canada",
        corridor: Bbox::new(-72.85, 46.20, -72.80, 46.22),
        leaf_resolution: 10, // ~10 km
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/canada/quebec-latest.osm.pbf",
        ),
        cut: None,
    },
    Passage {
        name: "St Lawrence at Quebec, Canada",
        corridor: Bbox::new(-71.25, 46.79, -71.18, 46.82),
        leaf_resolution: 10, // ~1 km
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/canada/quebec-latest.osm.pbf",
        ),
        cut: None,
    },
    Passage {
        name: "St Lawrence Middle Estuary, Canada",
        corridor: Bbox::new(-69.96, 47.68, -69.92, 47.71),
        leaf_resolution: 10, // ~20 km
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/canada/quebec-latest.osm.pbf",
        ),
        cut: None,
    },
    Passage {
        name: "Karnaphuli at Chattogram, Bangladesh",
        corridor: Bbox::new(91.78, 22.21, 91.87, 22.36),
        leaf_resolution: 11, // ~400m
        geofabrik_url: Some("https://download.geofabrik.de/asia/bangladesh-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Yangon River, Myanmar",
        corridor: Bbox::new(96.13, 16.49, 96.34, 16.77),
        leaf_resolution: 11, // ~600m
        geofabrik_url: Some("https://download.geofabrik.de/asia/myanmar-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Rivers to Ho Chi Minh City, Vietnam",
        corridor: Bbox::new(106.74, 10.40, 106.97, 10.77),
        leaf_resolution: 11, // ~400m
        geofabrik_url: Some("https://download.geofabrik.de/asia/vietnam-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Chao Phraya at Bangkok, Thailand",
        corridor: Bbox::new(100.50, 13.53, 100.62, 13.72),
        leaf_resolution: 11, // ~300m
        geofabrik_url: Some("https://download.geofabrik.de/asia/thailand-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Vridi Canal at Abidjan, Ivory Coast",
        // A sea-level fairway without locks, so `canals=false` keeps it open.
        corridor: Bbox::new(-4.05, 5.22, -3.98, 5.32),
        leaf_resolution: 11, // ~300m
        geofabrik_url: Some("https://download.geofabrik.de/africa/ivory-coast-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Port of Mombasa, Kenya",
        corridor: Bbox::new(39.60, -4.09, 39.68, -4.03),
        leaf_resolution: 11, // ~400m
        geofabrik_url: Some("https://download.geofabrik.de/africa/kenya-latest.osm.pbf"),
        cut: None,
    },
    Passage {
        name: "Southampton Water, England",
        corridor: Bbox::new(-1.48, 50.81, -1.29, 50.92),
        leaf_resolution: 11, // ~500m
        geofabrik_url: Some(
            "https://download.geofabrik.de/europe/united-kingdom/england/hampshire-latest.osm.pbf",
        ),
        cut: None,
    },
    Passage {
        name: "Savannah River, USA",
        corridor: Bbox::new(-81.16, 32.03, -80.85, 32.14),
        leaf_resolution: 11, // ~200m
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/us/georgia-latest.osm.pbf",
        ),
        cut: None,
    },
    Passage {
        name: "Elizabeth River at Norfolk, USA",
        corridor: Bbox::new(-76.36, 36.83, -76.28, 37.00),
        leaf_resolution: 11, // ~700m
        geofabrik_url: Some(
            "https://download.geofabrik.de/north-america/us/virginia-latest.osm.pbf",
        ),
        cut: None,
    },
    Passage {
        name: "Aura River, Finland",
        corridor: Bbox::new(22.1884, 60.4327, 22.2243, 60.4479),
        leaf_resolution: 12, // ~72m, Turku harbour
        geofabrik_url: None,
        cut: None,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bbox_takes_lat_then_lon() {
        let suez = PASSAGES.iter().find(|p| p.name == "Suez Canal").unwrap();
        assert!(suez.corridor.contains(30.47, 32.35));
        assert!(!suez.corridor.contains(32.35, 30.47), "lat and lon swapped");
    }

    #[test]
    fn bbox_edges_are_inside() {
        let b = Bbox::new(1.0, 2.0, 3.0, 4.0);
        assert!(b.contains(2.0, 1.0) && b.contains(4.0, 3.0));
        assert!(!b.contains(4.000_001, 3.0));
        assert!(
            b.intersects(&Bbox::new(3.0, 4.0, 5.0, 6.0)),
            "touching corners"
        );
        assert!(!b.intersects(&Bbox::new(3.1, 0.0, 5.0, 6.0)));
    }

    #[test]
    fn every_box_is_well_formed_and_every_cut_inside_its_corridor() {
        for p in PASSAGES {
            let k = p.corridor;
            assert!(k.min_lon < k.max_lon && k.min_lat < k.max_lat, "{}", p.name);
            if let Some(c) = p.cut {
                assert!(c.min_lon < c.max_lon && c.min_lat < c.max_lat, "{}", p.name);
                assert!(
                    k.contains(c.min_lat, c.min_lon) && k.contains(c.max_lat, c.max_lon),
                    "{}",
                    p.name
                );
            }
        }
    }
}
