use geokode_core::geocode::Geocoder;
use geokode_core::index::IndexWriter;
use geokode_server::create_router;
use std::path::Path;

fn refusal(index: &Path, secret: &str) -> Option<String> {
    // GEOKODE_JWT_SECRET is process-wide and this binary has one test
    unsafe { std::env::set_var("GEOKODE_JWT_SECRET", secret) };
    std::panic::catch_unwind(|| create_router(Geocoder::open(index).unwrap()))
        .err()
        .map(|panic| *panic.downcast::<String>().unwrap())
}

#[tokio::test]
async fn a_blank_or_short_secret_refuses_to_build_the_router() {
    let directory = tempfile::tempdir().unwrap();
    IndexWriter::create(directory.path())
        .unwrap()
        .finish()
        .unwrap();
    let index = directory.path();

    for blank in ["", " ".repeat(32).as_str()] {
        assert_eq!(
            refusal(index, blank).as_deref(),
            Some("GEOKODE_JWT_SECRET is empty or only whitespace")
        );
    }
    assert_eq!(
        refusal(index, &"s".repeat(31)).as_deref(),
        Some("GEOKODE_JWT_SECRET is 31 bytes, need at least 32")
    );
    assert_eq!(refusal(index, &"s".repeat(32)), None);
}
