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
- `../../src/testdata/aal092026_sample.dat`: existing a-deck test sample;
  original capture provenance is not recorded in the repository.

Keep fixtures small, deterministic and free of secrets. Record source and
capture date for future captured fixtures; sanitize and minimize them.
