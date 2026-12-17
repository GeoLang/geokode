use geokode_core::geocode::Geocoder;
use geokode_ingest::build::{BuildInput, build};
use std::path::Path;

#[test]
fn the_east_and_west_halves_of_a_street_are_two_records() {
    let directory = tempfile::tempdir().unwrap();
    let pbf = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/queen-street.osm.pbf");
    build(&BuildInput {
        pbf: &pbf,
        addresses: &[],
        out: directory.path(),
    })
    .unwrap();
    let geocoder = Geocoder::open(directory.path()).unwrap();

    for (query, name) in [
        ("Queen Street East", "Queen Street East"),
        ("Queen St W", "Queen Street West"),
    ] {
        let found = geocoder.forward(query, 5, None);
        assert_eq!(found[0].name.as_deref(), Some(name), "{found:?}");
    }
    let mut names: Vec<_> = geocoder
        .forward("Queen Street", 5, None)
        .into_iter()
        .filter_map(|street| street.name)
        .collect();
    names.sort();
    assert_eq!(names, ["Queen Street East", "Queen Street West"]);
}
