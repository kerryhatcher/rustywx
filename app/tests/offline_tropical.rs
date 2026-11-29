use rustywx::nhc;
use std::io::{Cursor, Write};

fn kmz(kml: &str) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("doc.kml", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(kml.as_bytes()).unwrap();
    zip.finish().unwrap().into_inner()
}

#[test]
fn independent_metadata_gis_and_kmz_parsing() {
    let metas = nhc::parse_current_storms(include_str!("fixtures/current.json")).unwrap();
    let layer = nhc::parse_gis_layer(include_str!("fixtures/track.json")).unwrap();
    let storms = nhc::parse_gis_storms(None, Some(&layer), None, None);
    assert_eq!(metas.len(), 1);
    assert_eq!(storms.len(), 1);
    let identity = storms[0].track_identity.as_ref().unwrap();
    assert_eq!(
        nhc::storm_id_identity(&metas[0].id),
        Some((identity.basin.as_str(), identity.storm_num))
    );
    assert!(nhc::bins_match(&metas[0].bin_number, &identity.bin_number));
    assert_eq!(storms[0].track.len(), 1);
    let wind = nhc::extract_kml_from_kmz(&kmz(include_str!("fixtures/wind.kml"))).unwrap();
    let contours = nhc::parse_wind_prob_kml(&wind, 34);
    assert_eq!(contours.len(), 1);
    assert_eq!(
        (
            contours[0].prob_low,
            contours[0].prob_high,
            contours[0].threshold_kt
        ),
        (5, 10, 34)
    );
    let arrival = nhc::extract_kml_from_kmz(&kmz(include_str!("fixtures/arrival.kml"))).unwrap();
    let contours = nhc::parse_arrival_kml(&arrival);
    assert_eq!(contours.len(), 1);
    assert_eq!(contours[0].label, "Mon 8 AM");
}
