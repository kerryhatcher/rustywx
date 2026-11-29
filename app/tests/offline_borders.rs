use rustywx::borders::{parse_and_merge, ring_affects_scope};

#[test]
fn merges_and_filters_border_layers() {
    let rings = parse_and_merge(
        include_str!("fixtures/states.geojson"),
        include_str!("fixtures/coast.geojson"),
        include_str!("fixtures/country.geojson"),
    )
    .unwrap();
    assert_eq!(
        rings,
        vec![
            vec![(32.0, -83.0), (33.0, -84.0)],
            vec![(28.0, -80.0), (29.0, -81.0)],
            vec![(40.0, -100.0), (41.0, -101.0)]
        ]
    );
    assert!(ring_affects_scope(&rings[0], 32.0, -83.0));
    assert!(!ring_affects_scope(&rings[0], -40.0, 120.0));
    assert!(
        parse_and_merge(
            "not json",
            include_str!("fixtures/coast.geojson"),
            include_str!("fixtures/country.geojson")
        )
        .is_err()
    );
}
