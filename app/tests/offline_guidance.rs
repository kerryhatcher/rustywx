use flate2::{Compression, write::GzEncoder};
use rustywx::{adeck, adeck_style};
use std::io::Write;

#[test]
fn guidance_from_compressed_sample() {
    let sample = include_bytes!("../src/testdata/aal092026_sample.dat");
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(sample).unwrap();
    let gz = encoder.finish().unwrap();
    let now = adeck::cycle_time_unix(2026100912).unwrap();
    let records = adeck::parse_adeck(std::str::from_utf8(sample).unwrap()).unwrap();
    assert_eq!(adeck::latest_cycle(&records, now), Some(2026100912));
    let guidance = adeck::guidance_from_gzip("al092026", &gz, now).unwrap();
    assert_eq!(guidance.init, 2026100912);
    let ofcl = guidance
        .tracks
        .iter()
        .find(|track| track.tech == "OFCL")
        .unwrap();
    assert_eq!((ofcl.points[0].lat, ofcl.points[0].lon), (27.0, -87.6));
    let mut store = adeck::GuidanceStore::default();
    store.insert(guidance, now);
    let projected = adeck_style::project_tracks(&store, 27.0, -87.6);
    let track = projected.iter().find(|track| track.tech == "OFCL").unwrap();
    assert!(track.km[0].length() < 0.001);
    assert!(adeck::gunzip_limited(&gz, 10).is_err());
}
