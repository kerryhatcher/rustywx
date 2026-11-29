# Offline integration fixtures

These small, synthetic examples use the shapes of the upstream feeds; they are
not captures of real responses. They use values from existing parser unit tests
and have no capture date. They exercise parsing without network access.

- `states.geojson`, `coast.geojson`, `country.geojson`: Natural Earth GeoJSON
  layer shapes, from the sources named in `app/src/borders.rs`.
- `current.json`: [NHC CurrentStorms](https://www.nhc.noaa.gov/CurrentStorms.json) shape.
- `track.json`: NHC ArcGIS forecast track feature shape; attribute names match
  the NHC GIS layers used by `app/src/nhc.rs`.
- `wind.kml`, `arrival.kml`: representative NHC KML placemarks.

The separate `../../src/testdata/aal092026_sample.dat` is a captured a-deck
sample, not synthetic: 48 real rows from
[`aal092026.dat.gz`](https://ftp.nhc.noaa.gov/atcf/aid_public/aal092026.dat.gz),
fetched 2026-10-09 15:36 UTC with trailing whitespace removed. The source and
transcription are recorded in `docs/plans/spaghetti-models-overlay.md`, Task 1.

Keep fixtures small, deterministic and free of secrets. Record source and
capture date for future captured fixtures; sanitize and minimize them.
