//! Loading and caching US state boundary and coastline data for the
//! radarscope overlay. Data comes from Natural Earth's 1:50m vectors.
//!
//! Stage 4: Replaces `ureq` with Ply `net` for fetching and Ply `storage`
//! for caching. The fetch is fire-and-poll: `net::get("borders", URL, |c| c)`
//! is called once, then `net::request("borders")` is polled each frame until
//! a response arrives.

use crate::geo;
use crate::net_port::{NetPoll, NetPort, PlyNet};
use anyhow::{Result, anyhow};
use ply_engine::prelude::Storage;
use serde_json::Value;

/// One boundary line: a sequence of (lat, lon) vertices in degrees.
pub type Ring = Vec<(f64, f64)>;

/// Natural Earth 1:50m Admin 1 States/Provinces boundary lines.
const STATES_URL: &str = "https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_admin_1_states_provinces_lines.geojson";

/// Natural Earth 1:50m coastline — much more detailed than 1:110m.
const COAST_URL: &str = "https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_coastline.geojson";

/// Natural Earth 1:50m country boundary lines (international land borders).
const COUNTRY_LINES_URL: &str = "https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_admin_0_boundary_lines_land.geojson";

/// Net request IDs for each border source.
pub const NET_ID_STATES: &str = "borders-states";
pub const NET_ID_COAST: &str = "borders-coast";
pub const NET_ID_COUNTRY: &str = "borders-country";

/// Storage key for the merged cached borders.
const STORAGE_KEY: &str = "state_borders_v8";

/// Fire all three border-fetch requests via Ply `net`. Not idempotent: each
/// request cancels any cached entry with the same ID and starts a fresh one,
/// so callers gate it with their own `fired` flag.
pub fn fire_fetch_all() {
    fire_fetch_all_with(&mut PlyNet);
}

pub fn fire_fetch_all_with(net: &mut impl NetPort) {
    net.get(NET_ID_STATES, STATES_URL, &[]);
    net.get(NET_ID_COAST, COAST_URL, &[]);
    net.get(NET_ID_COUNTRY, COUNTRY_LINES_URL, &[]);
}

/// Check whether all three border requests have completed and, if so,
/// parse and merge the results. Returns `Some(rings)` when all three are
/// done, or `None` if any are still pending.
pub fn poll_and_merge() -> Option<Result<Vec<Ring>>> {
    use ply_engine::prelude::net;

    let states_resp = net::request(NET_ID_STATES)?.response()?;
    let coast_resp = net::request(NET_ID_COAST)?.response()?;
    let country_resp = net::request(NET_ID_COUNTRY)?.response()?;

    // All three have completed (response() returned Some).
    let states_resp = match states_resp {
        Ok(r) => r,
        Err(e) => return Some(Err(anyhow!("fetching states: {e}"))),
    };
    let coast_resp = match coast_resp {
        Ok(r) => r,
        Err(e) => return Some(Err(anyhow!("fetching coastlines: {e}"))),
    };
    let country_resp = match country_resp {
        Ok(r) => r,
        Err(e) => return Some(Err(anyhow!("fetching country lines: {e}"))),
    };

    let result = (|| {
        let mut rings = parse_state_lines(states_resp.text())?;
        rings.extend(parse_coastlines(coast_resp.text())?);
        rings.extend(parse_country_lines(country_resp.text())?);
        Ok(rings)
    })();

    Some(result)
}

/// Poll all border responses and return their owned bodies without parsing.
/// Copying the response is short; JSON parsing belongs on the parse worker.
pub fn poll_raw() -> Option<Result<(String, String, String)>> {
    poll_raw_with(&mut PlyNet)
}

pub fn poll_raw_with(net: &mut impl NetPort) -> Option<Result<(String, String, String)>> {
    let done = |poll| match poll {
        NetPoll::Done(result) => Some(result),
        NetPoll::Pending | NetPoll::Missing => None,
    };
    // Check every id first: `poll` copies a finished body, so polling the
    // first while a peer is pending would re-copy it every frame.
    if ![NET_ID_STATES, NET_ID_COAST, NET_ID_COUNTRY]
        .into_iter()
        .all(|id| net.is_done(id))
    {
        return None;
    }
    let states = done(net.poll(NET_ID_STATES))?;
    let coast = done(net.poll(NET_ID_COAST))?;
    let country = done(net.poll(NET_ID_COUNTRY))?;
    Some(match (states, coast, country) {
        (Ok(states), Ok(coast), Ok(country)) => (|| {
            Ok((
                strict_utf8(states, "states")?,
                strict_utf8(coast, "coastlines")?,
                strict_utf8(country, "country lines")?,
            ))
        })(),
        (Err(e), _, _) => Err(anyhow!("fetching states: {e}")),
        (_, Err(e), _) => Err(anyhow!("fetching coastlines: {e}")),
        (_, _, Err(e)) => Err(anyhow!("fetching country lines: {e}")),
    })
}

/// Decode a response body strictly: malformed UTF-8 is an error, never lossy
/// replacement, so a corrupt response cannot replace a valid overlay.
fn strict_utf8(body: Vec<u8>, what: &str) -> Result<String> {
    String::from_utf8(body).map_err(|e| anyhow!("{what} response is not valid UTF-8: {e}"))
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use crate::net_port::FakeNet;

    #[test]
    fn refetch_cancels_all_cached_responses() {
        let mut net = FakeNet::default();
        fire_fetch_all_with(&mut net);
        for id in [NET_ID_STATES, NET_ID_COAST, NET_ID_COUNTRY] {
            net.respond(id, NetPoll::Done(Ok(b"old".to_vec())));
        }
        fire_fetch_all_with(&mut net);
        assert_eq!(net.cancelled, [NET_ID_STATES, NET_ID_COAST, NET_ID_COUNTRY]);
        assert!(net.ignored.is_empty());
        assert!(poll_raw_with(&mut net).is_none());
    }

    #[test]
    fn pending_peers_never_copy_completed_bodies() {
        let mut net = FakeNet::default();
        fire_fetch_all_with(&mut net);
        net.respond(NET_ID_STATES, NetPoll::Done(Ok(b"{}".to_vec())));
        net.respond(NET_ID_COAST, NetPoll::Done(Ok(b"{}".to_vec())));
        for _ in 0..100 {
            assert!(poll_raw_with(&mut net).is_none());
        }
        assert_eq!(net.body_copies, 0);
        net.respond(NET_ID_COUNTRY, NetPoll::Done(Ok(b"{}".to_vec())));
        assert!(poll_raw_with(&mut net).unwrap().is_ok());
        assert_eq!(net.body_copies, 3, "each body copied exactly once");
    }

    #[test]
    fn invalid_utf8_body_is_an_error_not_lossy() {
        let mut net = FakeNet::default();
        fire_fetch_all_with(&mut net);
        net.respond(NET_ID_STATES, NetPoll::Done(Ok(b"{}".to_vec())));
        net.respond(NET_ID_COAST, NetPoll::Done(Ok(vec![b'{', 0xff, b'}'])));
        net.respond(NET_ID_COUNTRY, NetPoll::Done(Ok(b"{}".to_vec())));
        let err = poll_raw_with(&mut net).unwrap().unwrap_err().to_string();
        assert!(err.contains("coastlines") && err.contains("UTF-8"), "{err}");
    }
}

/// Parse and merge the three owned network payloads. Intended for the
/// background parse worker; it does no networking or graphics work.
pub fn parse_and_merge(states: &str, coast: &str, country: &str) -> Result<Vec<Ring>> {
    let mut rings = parse_state_lines(states)?;
    rings.extend(parse_coastlines(coast)?);
    rings.extend(parse_country_lines(country)?);
    Ok(rings)
}

/// Load cached border rings from Ply storage (async).
///
/// A corrupt/unparsable cache entry degrades to `Ok(None)` (cache miss —
/// the caller falls back to a fresh network fetch) rather than an error;
/// the bad entry is also removed so it self-heals once the fresh fetch
/// completes and re-saves under the same key.
pub async fn load_cached(storage: &Storage) -> Result<Option<Vec<Ring>>> {
    let bytes = storage
        .load_bytes(STORAGE_KEY)
        .await
        .map_err(|e| anyhow!("loading borders cache: {e}"))?;

    match bytes {
        Some(data) => match serde_json::from_slice::<Vec<Ring>>(&data) {
            Ok(rings) => Ok(Some(rings)),
            Err(e) => {
                eprintln!("Warning: corrupt cached borders ({e}) — treating as cache miss");
                let _ = storage.remove(STORAGE_KEY).await;
                Ok(None)
            }
        },
        None => Ok(None),
    }
}

/// Save merged border rings to Ply storage (fire-and-forget).
pub fn save_cached(storage: &Storage, rings: &[Ring]) {
    let storage = storage.clone();
    let rings = rings.to_vec();
    tokio::spawn(async move {
        if let Ok(json) = serde_json::to_vec(&rings) {
            let _ = storage.save_bytes(STORAGE_KEY, &json).await;
        }
    });
}

/// Parse Natural Earth state-lines GeoJSON. Filters to US states only
/// (`ADM0_A3 == "USA"`). Coordinates are `[lon, lat]` → `(lat, lon)`.
fn parse_state_lines(json: &str) -> Result<Vec<Ring>> {
    let root: Value = serde_json::from_str(json).map_err(|e| anyhow!("parsing states: {e}"))?;
    let features = root
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("states GeoJSON has no \"features\" array"))?;

    let mut rings = Vec::new();
    for feature in features {
        let adm0 = feature
            .get("properties")
            .and_then(|p| p.get("ADM0_A3"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if adm0 != "USA" {
            continue;
        }
        if let Some(ring) = extract_linestring(feature) {
            rings.push(ring);
        }
    }
    Ok(rings)
}

/// Parse Natural Earth coastline GeoJSON. Takes all coastlines (global).
fn parse_coastlines(json: &str) -> Result<Vec<Ring>> {
    let root: Value = serde_json::from_str(json).map_err(|e| anyhow!("parsing coastlines: {e}"))?;
    let features = root
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("coastline GeoJSON has no \"features\" array"))?;

    let mut rings = Vec::new();
    for feature in features {
        if let Some(ring) = extract_linestring(feature) {
            rings.push(ring);
        }
    }
    Ok(rings)
}

/// Parse Natural Earth country boundary lines. Includes all international
/// land borders (the dataset is small enough that filtering isn't needed).
fn parse_country_lines(json: &str) -> Result<Vec<Ring>> {
    let root: Value =
        serde_json::from_str(json).map_err(|e| anyhow!("parsing country lines: {e}"))?;
    let features = root
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("country lines GeoJSON has no \"features\" array"))?;

    let mut rings = Vec::new();
    for feature in features {
        if let Some(ring) = extract_linestring(feature) {
            rings.push(ring);
        }
    }
    Ok(rings)
}

/// Extract a LineString geometry from a GeoJSON feature as a Ring.
fn extract_linestring(feature: &Value) -> Option<Ring> {
    let coords = feature
        .get("geometry")
        .and_then(|g| g.get("coordinates"))
        .and_then(Value::as_array)?;
    let ring: Vec<(f64, f64)> = coords
        .iter()
        .filter_map(|pt| {
            let arr = pt.as_array()?;
            Some((arr.get(1)?.as_f64()?, arr.first()?.as_f64()?))
        })
        .collect();
    if ring.len() >= 2 { Some(ring) } else { None }
}

/// Does a ring have any portion inside the 230 km radarscope?
pub fn ring_affects_scope(ring: &Ring, origin_lat: f64, origin_lon: f64) -> bool {
    if ring.len() < 2 {
        return false;
    }
    for pair in ring.windows(2) {
        let a = geo::point_to_km_offset(origin_lat, origin_lon, pair[0]);
        let b = geo::point_to_km_offset(origin_lat, origin_lon, pair[1]);
        if !geo::circle_subsegments(a, b, crate::scope::MAX_RANGE_KM).is_empty() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_state_lines_as_lat_lon_pairs() {
        let json = r#"{
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {"ADM0_A3": "USA"},
                "geometry": {
                    "type": "LineString",
                    "coordinates": [[-83.0, 32.0], [-84.0, 33.0], [-85.0, 34.0]]
                }
            }]
        }"#;
        let rings = parse_state_lines(json).unwrap();
        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0].len(), 3);
        assert!((rings[0][0].0 - 32.0).abs() < 0.001);
        assert!((rings[0][0].1 - (-83.0)).abs() < 0.001);
    }

    #[test]
    fn parses_coastlines() {
        let json = r#"{
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {},
                "geometry": {
                    "type": "LineString",
                    "coordinates": [[-80.0, 28.0], [-81.0, 29.0]]
                }
            }]
        }"#;
        let rings = parse_coastlines(json).unwrap();
        assert_eq!(rings.len(), 1);
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(parse_state_lines("not json").is_err());
    }

    #[test]
    fn rejects_missing_features_array() {
        assert!(parse_state_lines(r#"{"type": "FeatureCollection"}"#).is_err());
    }

    #[test]
    fn filters_non_us_features() {
        let json = r#"{
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {"ADM0_A3": "CAN"},
                "geometry": {
                    "type": "LineString",
                    "coordinates": [[-80.0, 44.0], [-81.0, 45.0]]
                }
            }]
        }"#;
        let rings = parse_state_lines(json).unwrap();
        assert!(rings.is_empty());
    }
}
