//! Ignored live Natural Earth test. Run with
//! `cargo test -p rustywx --test borders_network -- --ignored`.

// These URLs mirror the three sources in app/src/borders.rs.
const URLS: [&str; 3] = [
    "https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_admin_1_states_provinces_lines.geojson",
    "https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_coastline.geojson",
    "https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_admin_0_boundary_lines_land.geojson",
];
const EMPTY: &str = r#"{"type":"FeatureCollection","features":[]}"#;

#[test]
#[ignore = "requires network access to Natural Earth"]
fn fetches_each_border_layer() {
    let layers: Vec<String> = URLS
        .iter()
        .map(|url| {
            ureq::get(*url)
                .call()
                .expect("fetch layer")
                .body_mut()
                .read_to_string()
                .expect("read layer")
        })
        .collect();
    assert!(
        rustywx::borders::parse_and_merge(EMPTY, EMPTY, EMPTY)
            .unwrap()
            .is_empty()
    );
    for (states, coast, country) in [
        (layers[0].as_str(), EMPTY, EMPTY),
        (EMPTY, layers[1].as_str(), EMPTY),
        (EMPTY, EMPTY, layers[2].as_str()),
    ] {
        assert!(
            !rustywx::borders::parse_and_merge(states, coast, country)
                .unwrap()
                .is_empty()
        );
    }
}
