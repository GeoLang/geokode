use geokode_core::address::{GeoResult, MatchType, OsmType};
use geokode_core::geocode::Geocoder;
use geokode_ingest::build::{BuildInput, build};
use std::path::Path;
use std::sync::OnceLock;

const MONT_BLANC_PEAK: i64 = 281_399_025;
const MONT_BLANC_QUEBEC_VILLAGE: i64 = 7_692_504;
const TORONTO_PEARSON: i64 = 148_396_221;

const ORDINARY_QUERIES: &[(&str, OsmType, i64)] = &[
    ("Toronto", OsmType::Node, 18_063_533),
    ("London", OsmType::Node, 107_775),
    ("Geneva", OsmType::Node, 33_622_904),
    ("Annecy", OsmType::Node, 26_692_465),
    ("Chamonix", OsmType::Node, 26_696_275),
    ("Haute-Savoie", OsmType::Relation, 7_407),
    ("Servoz, Haute-Savoie", OsmType::Node, 1_244_160_884),
    ("Argentière, Haute-Savoie", OsmType::Node, 285_882_627),
    ("Les Houches Haute-Savoie", OsmType::Node, 1_744_277_791),
    ("Rue du Docteur Paccard", OsmType::Way, 23_196_306),
    (
        "Rue du Docteur Paccard Haute-Savoie",
        OsmType::Way,
        23_196_306,
    ),
    (
        "38 Place de l'Église, Chamonix-Mont-Blanc",
        OsmType::Node,
        1_869_993_496,
    ),
    ("104 Rue du Docteur Paccard", OsmType::Node, 1_399_643_122),
    ("Mont Blanc du Tacul", OsmType::Node, 344_715_573),
    (
        "Toronto Pearson International Airport",
        OsmType::Way,
        TORONTO_PEARSON,
    ),
];

fn geocoder() -> &'static Geocoder {
    static INDEX: OnceLock<(tempfile::TempDir, Geocoder)> = OnceLock::new();
    &INDEX
        .get_or_init(|| {
            let directory = tempfile::tempdir().unwrap();
            let pbf =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/mont-blanc-pearson.osm.pbf");
            build(&BuildInput {
                pbf: &pbf,
                addresses: std::slice::from_ref(&pbf),
                out: directory.path(),
            })
            .unwrap();
            let geocoder = Geocoder::open(directory.path()).unwrap();
            (directory, geocoder)
        })
        .1
}

fn forward(query: &str) -> Vec<GeoResult> {
    geocoder().forward(query, 50, None)
}

#[test]
fn the_mountain_beats_every_place_named_mont_blanc() {
    for query in ["Mont Blanc", "Mont-Blanc", "Monte Bianco", "Mount Blanc"] {
        let results = forward(query);
        assert_eq!(
            results.first().and_then(|r| r.osm_id),
            Some(MONT_BLANC_PEAK),
            "{query}: {results:?}"
        );
        assert_eq!(results[0].osm_key.as_deref(), Some("natural"));
        assert_eq!(results[0].osm_value.as_deref(), Some("peak"));
    }
    assert!(
        forward("Mont Blanc")
            .iter()
            .any(|r| r.osm_id == Some(MONT_BLANC_QUEBEC_VILLAGE)),
        "the village competes"
    );
}

#[test]
fn an_airport_is_found_without_the_word_international() {
    let results = forward("Toronto Pearson Airport");
    let airport = results.first().expect("the airport is found");
    assert_eq!(airport.osm_id, Some(TORONTO_PEARSON), "{results:?}");
    assert_eq!(airport.match_type, MatchType::Fuzzy);
    assert_eq!(airport.confidence, 0.75, "3 of 4 words");
}

#[test]
fn ordinary_queries_keep_their_first_result() {
    let wrong: Vec<String> = ORDINARY_QUERIES
        .iter()
        .filter_map(|(query, osm_type, osm_id)| {
            let results = forward(query);
            let first = results.first();
            let expected = (Some(*osm_type), Some(*osm_id));
            (first.map(|r| (r.osm_type, r.osm_id)) != Some(expected))
                .then(|| format!("{query}: {first:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
