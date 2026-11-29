//! NHC tropical cyclone data: fetches storm metadata, text products, and
//! image products from the NHC CurrentStorms.json API, plus GIS overlays
//! (forecast cones, tracks, watches/warnings) from NOAA's ArcGIS MapServer.
//!
//! Stage 5: Replaces `ureq` with Ply `net`. The fetch is a two-phase
//! fire-and-poll state machine:
//!   Phase 1 — fire CurrentStorms.json + 4 GIS MapServer layer requests.
//!   Phase 2 — when CurrentStorms.json arrives, parse storm metas and fire
//!              per-storm text product, image, and KMZ requests.
//! All requests are polled each frame; the bundle is assembled when every
//! pending request has completed.

use crate::adeck_fetch::{ATTEMPT_TIMEOUT_SECS, Clock, SystemClock};
use crate::net_port::{NetBody, NetPoll, NetPort, PlyNet};

use crate::borders::Ring;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, Instant};

/// How often to refresh NHC data (every 5 minutes).
pub const POLL_INTERVAL: Duration = Duration::from_secs(300);

/// Base URL for the NHC tropical weather summary MapServer.
const MAPSERVER: &str = "https://mapservices.weather.noaa.gov/tropical/rest/services/tropical/NHC_tropical_weather_summary/MapServer";

/// NHC active storms JSON API.
const CURRENT_STORMS_URL: &str = "https://www.nhc.noaa.gov/CurrentStorms.json";

/// IDs owned by phase one, including GIS requests reused by phase two.
pub fn phase_one_net_ids() -> [String; 5] {
    [
        NET_ID_CURRENT_STORMS.to_owned(),
        format!("{NET_ID_GIS_PREFIX}5"),
        format!("{NET_ID_GIS_PREFIX}6"),
        format!("{NET_ID_GIS_PREFIX}7"),
        format!("{NET_ID_GIS_PREFIX}8"),
    ]
}

/// Net request IDs for phase-1 requests.
pub const NET_ID_CURRENT_STORMS: &str = "nhc-current-storms";
pub const NET_ID_GIS_PREFIX: &str = "nhc-gis-"; // + layer number

fn fire_gis_layer(net: &mut impl NetPort, layer: u32) {
    let id = format!("{NET_ID_GIS_PREFIX}{layer}");
    let url = format!("{MAPSERVER}/{layer}/query?where=1%3D1&outFields=*&f=geojson");
    net.get(&id, &url, &[]);
}

// ── Data types ──────────────────────────────────────────────────────────

/// Storm metadata from the NHC CurrentStorms.json API.
#[derive(Clone, Serialize, Deserialize)]
pub struct StormMeta {
    pub id: String,
    pub name: String,
    pub classification: String,
    /// Maximum sustained wind in knots.
    pub intensity_kt: u32,
    /// Minimum central pressure in millibars.
    pub pressure_mb: u32,
    /// Current position.
    pub lat: f64,
    pub lon: f64,
    /// Movement direction in degrees (meteorological).
    pub movement_dir_deg: Option<u32>,
    /// Movement speed in knots.
    pub movement_speed_kt: Option<u32>,
    /// ISO 8601 last update timestamp.
    pub last_update: String,
    /// NHC bin number (e.g. "AT2", "EP5").
    pub bin_number: String,
    /// Advisory number.
    pub advisory_num: String,
    /// URL to the NHC graphics page for this storm.
    pub graphics_url: String,
    /// Graphics issuance timestamp as DDHHMM (e.g. "192344") for image URLs.
    pub graphics_issuance: String,
    /// KMZ URL for earliest arrival time of 34-kt winds.
    pub earliest_arrival_kmz: String,
    /// KMZ URL for most likely arrival time of 34-kt winds.
    pub most_likely_arrival_kmz: String,
    /// KMZ URL for 34-kt wind speed probabilities.
    pub wind_probs_34kt_kmz: String,
    /// KMZ URL for 50-kt wind speed probabilities.
    pub wind_probs_50kt_kmz: String,
    /// KMZ URL for 64-kt wind speed probabilities.
    pub wind_probs_64kt_kmz: String,
    /// Product-level advisory and issuance of the earliest-arrival product, as
    /// the provider documents them on `earliestArrivalTimeTSWindsGIS`.
    #[serde(default)]
    pub earliest_arrival_stamp: ProductStamp,
    /// Same for `mostLikelyTimeTSWindsGIS`.
    #[serde(default)]
    pub most_likely_arrival_stamp: ProductStamp,
}

/// Provenance a product object carries about itself. Both fields are optional
/// in practice (legacy and partial feeds omit them) and are `None` unless they
/// match the documented schema: `advNum` is a three-digit zero-padded string
/// with an optional trailing letter, `issuance` is `YYYY-MM-DDTHH:MM:SS[.fff]Z`.
/// Storm-level `lastUpdate` and graphics times are never substituted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductStamp {
    pub adv_num: Option<String>,
    pub issuance: Option<String>,
}

impl ProductStamp {
    fn from_ref(r: Option<&KmzRef>) -> Self {
        let Some(r) = r else { return Self::default() };
        Self {
            adv_num: r.adv_num.as_deref().and_then(valid_adv_num),
            issuance: r.issuance.as_deref().and_then(valid_issuance),
        }
    }
}

/// `advNum`: exactly three ASCII digits plus an optional ASCII letter (NHC JSON
/// file reference, e.g. "042", "024A").
fn valid_adv_num(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let ok = (b.len() == 3 || b.len() == 4)
        && b[..3].iter().all(u8::is_ascii_digit)
        && b.get(3).is_none_or(u8::is_ascii_alphabetic);
    ok.then(|| s.to_owned())
}

/// `issuance`: `YYYY-MM-DDTHH:MM:SS` with optional fraction, then `Z`.
fn valid_issuance(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    let shape = b.len() >= 20
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && b[10] == b'T'
        && digits(11..13)
        && b[13] == b':'
        && digits(14..16)
        && b[16] == b':'
        && digits(17..19)
        && b[b.len() - 1] == b'Z';
    let frac = if shape { &b[19..b.len() - 1] } else { &b[..0] };
    let frac_ok = frac.is_empty()
        || (frac[0] == b'.' && frac.len() > 1 && frac[1..].iter().all(u8::is_ascii_digit));
    let range = shape && {
        let n = |r: std::ops::Range<usize>| s[r].parse::<u32>().unwrap_or(99);
        chrono::NaiveDate::from_ymd_opt(n(0..4) as i32, n(5..7), n(8..10)).is_some()
            && n(11..13) <= 23
            && n(14..16) <= 59
            && n(17..19) <= 60
    };
    (range && frac_ok).then(|| s.to_owned())
}

/// A text product (advisory, discussion, etc.) with its content.
#[derive(Clone, Serialize, Deserialize)]
pub struct TextProduct {
    pub title: String,
    pub content: String,
    pub url: String,
}

/// An image product reference with optional downloaded bytes.
#[derive(Clone, Serialize, Deserialize)]
pub struct ImageProduct {
    pub title: String,
    pub url: String,
    /// Raw image bytes (PNG/JPEG), populated after download.
    #[serde(skip)]
    pub data: Option<Vec<u8>>,
}

/// A tropical cyclone with GIS overlays (from MapServer).
#[derive(Clone, Serialize, Deserialize)]
pub struct StormGis {
    pub name: String,
    pub storm_type: String,
    pub basin: String,
    /// NHC bin number used to merge layers, compared after trimming and ignoring case.
    pub bin_number: String,
    pub advisory_num: String,
    /// Local-time display string; suppression uses the track identity's UTC timestamp.
    pub advisory_date: String,
    /// Cone timestamp, overwritten by the track timestamp when present, for display
    /// and compatibility. Suppression uses `track_identity` instead.
    pub idp_filedate_ms: Option<i64>,
    /// Identity and timestamp from the feature whose geometry is stored in `track`.
    /// Bins recycle and GIS layers and CurrentStorms can lag each other (R2-5).
    #[serde(default)]
    pub track_identity: Option<GisTrackIdentity>,
    /// Forecast cone polygon rings.
    pub cone: Vec<Ring>,
    /// Forecast track line (single ring of points).
    pub track: Vec<Ring>,
    /// Forecast points: (lat, lon, label) for each point along the track.
    pub points: Vec<(f64, f64, String)>,
    /// Watch/warning coastal segments: (lat, lon) pairs with a type label.
    pub watches_warnings: Vec<(Ring, String)>,
}

/// Identity of the forecast-track feature whose geometry is in `StormGis::track`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GisTrackIdentity {
    pub basin: String,
    pub storm_num: u32,
    pub idp_filedate_ms: Option<i64>,
    #[serde(default)]
    pub bin_number: String,
    #[serde(default)]
    pub name: String,
}

/// Complete NHC data bundle.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct NhcBundle {
    pub metas: Vec<StormMeta>,
    pub gis_storms: Vec<StormGis>,
    pub text_products: Vec<(String, Vec<TextProduct>)>,
    pub image_products: Vec<(String, Vec<ImageProduct>)>,
    /// Wind speed probability contours (34 kt threshold).
    pub wind_probs_34kt: Vec<WindProbContour>,
    /// Wind speed probability contours (50 kt threshold).
    pub wind_probs_50kt: Vec<WindProbContour>,
    /// Wind speed probability contours (64 kt threshold).
    pub wind_probs_64kt: Vec<WindProbContour>,
    /// Earliest reasonable arrival time of 34-kt winds.
    pub earliest_arrival: Vec<ArrivalTimeContour>,
    /// Most likely arrival time of 34-kt winds.
    pub most_likely_arrival: Vec<ArrivalTimeContour>,
    /// Outcome and provenance of each heavy layer, used to decide whether a
    /// failed layer may keep its last good data.
    #[serde(default)]
    pub layer_state: NhcLayerState,
}

/// A validated open line or closed ring from a KML contour.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct ContourPath {
    pub points: Ring,
    pub closed: bool,
}

/// A wind speed probability contour from a KMZ file.
#[derive(Clone, Serialize, Deserialize)]
pub struct WindProbContour {
    /// Human-readable label (e.g. "5-10", "20-30", ">90%").
    pub label: String,
    /// Lower bound of the probability range (0–100).
    pub prob_low: u32,
    /// Upper bound of the probability range (0–100).
    pub prob_high: u32,
    /// Wind threshold in knots (34, 50, or 64).
    pub threshold_kt: u32,
    /// Paths for this contour.
    #[serde(default)]
    pub paths: Vec<ContourPath>,
}

/// An arrival-time contour from a KMZ file.
#[derive(Clone, Serialize, Deserialize)]
pub struct ArrivalTimeContour {
    /// Human-readable label (e.g. "Mon 8 am", "Tue 2 pm").
    pub label: String,
    /// Paths for this contour.
    #[serde(default)]
    pub paths: Vec<ContourPath>,
}

// ── CurrentStorms.json parsing ──────────────────────────────────────────

#[derive(Deserialize)]
struct CurrentStormsResponse {
    #[serde(rename = "activeStorms")]
    active_storms: Vec<CurrentStorm>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct CurrentStorm {
    id: String,
    #[serde(rename = "binNumber")]
    bin_number: String,
    name: String,
    classification: String,
    intensity: String,
    pressure: String,
    #[serde(rename = "latitudeNumeric")]
    latitude_numeric: f64,
    #[serde(rename = "longitudeNumeric")]
    longitude_numeric: f64,
    #[serde(rename = "movementDir")]
    movement_dir: Option<u32>,
    #[serde(rename = "movementSpeed")]
    movement_speed: Option<u32>,
    #[serde(rename = "lastUpdate", default)]
    last_update: Option<String>,
    #[serde(rename = "publicAdvisory")]
    public_advisory: Option<ProductRef>,
    #[serde(rename = "forecastAdvisory")]
    forecast_advisory: Option<ProductRef>,
    #[serde(rename = "forecastDiscussion")]
    forecast_discussion: Option<ProductRef>,
    #[serde(rename = "windSpeedProbabilities")]
    wind_speed_probabilities: Option<ProductRef>,
    #[serde(rename = "forecastGraphics")]
    forecast_graphics: Option<ProductRef>,
    #[serde(rename = "earliestArrivalTimeTSWindsGIS")]
    earliest_arrival_gis: Option<KmzRef>,
    #[serde(rename = "mostLikelyTimeTSWindsGIS")]
    most_likely_arrival_gis: Option<KmzRef>,
    #[serde(rename = "windSpeedProbabilitiesGIS")]
    wind_speed_probs_gis: Option<WindProbGisRef>,
}

#[derive(Deserialize)]
struct KmzRef {
    #[serde(rename = "kmzFile", default)]
    kmz_file: Option<String>,
    #[serde(rename = "advNum", default, deserialize_with = "string_or_unverified")]
    adv_num: Option<String>,
    #[serde(default, deserialize_with = "string_or_unverified")]
    issuance: Option<String>,
}

/// Provenance fields only count when they are JSON strings. Any other type
/// (number, object, bool, array, null) decodes as unverified instead of
/// rejecting the whole feed, as these fields were ignored before.
fn string_or_unverified<'de, D>(d: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(d)?;
    Ok(match value {
        Value::String(s) => Some(s),
        _ => None,
    })
}

#[derive(Deserialize)]
struct WindProbGisRef {
    #[serde(rename = "kmzFile34kt")]
    kmz_file_34kt: Option<String>,
    #[serde(rename = "kmzFile50kt")]
    kmz_file_50kt: Option<String>,
    #[serde(rename = "kmzFile64kt")]
    kmz_file_64kt: Option<String>,
}

#[derive(Deserialize)]
struct ProductRef {
    #[serde(rename = "advNum", default)]
    adv_num: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(rename = "fileUpdateTime", default)]
    file_update_time: Option<String>,
}

/// Parse the CurrentStorms.json response body into storm metadata.
pub fn parse_current_storms(body: &str) -> Result<Vec<StormMeta>> {
    let response: CurrentStormsResponse =
        serde_json::from_str(body).map_err(|e| anyhow!("parsing CurrentStorms.json: {e}"))?;

    let metas: Vec<StormMeta> = response
        .active_storms
        .into_iter()
        .map(|s| {
            let adv_num = s
                .public_advisory
                .as_ref()
                .and_then(|p| p.adv_num.clone())
                .unwrap_or_default();
            let graphics_url = s
                .forecast_graphics
                .as_ref()
                .and_then(|p| p.url.clone())
                .unwrap_or_default();
            let graphics_issuance = s
                .forecast_graphics
                .as_ref()
                .and_then(|p| p.file_update_time.as_deref())
                .and_then(iso_to_ddhhmm)
                .unwrap_or_default();
            let earliest_arrival_kmz = s
                .earliest_arrival_gis
                .as_ref()
                .and_then(|a| a.kmz_file.clone())
                .unwrap_or_default();
            let most_likely_arrival_kmz = s
                .most_likely_arrival_gis
                .as_ref()
                .and_then(|a| a.kmz_file.clone())
                .unwrap_or_default();
            let earliest_arrival_stamp = ProductStamp::from_ref(s.earliest_arrival_gis.as_ref());
            let most_likely_arrival_stamp =
                ProductStamp::from_ref(s.most_likely_arrival_gis.as_ref());
            let wind_probs = s.wind_speed_probs_gis.as_ref();
            let wind_probs_34kt_kmz = wind_probs
                .and_then(|w| w.kmz_file_34kt.clone())
                .unwrap_or_default();
            let wind_probs_50kt_kmz = wind_probs
                .and_then(|w| w.kmz_file_50kt.clone())
                .unwrap_or_default();
            let wind_probs_64kt_kmz = wind_probs
                .and_then(|w| w.kmz_file_64kt.clone())
                .unwrap_or_default();
            StormMeta {
                id: s.id,
                name: s.name,
                classification: s.classification,
                intensity_kt: s.intensity.parse().unwrap_or(0),
                pressure_mb: s.pressure.parse().unwrap_or(0),
                lat: s.latitude_numeric,
                lon: s.longitude_numeric,
                movement_dir_deg: s.movement_dir,
                movement_speed_kt: s.movement_speed,
                last_update: s.last_update.unwrap_or_default(),
                bin_number: s.bin_number,
                advisory_num: adv_num,
                graphics_url,
                graphics_issuance,
                earliest_arrival_kmz,
                most_likely_arrival_kmz,
                wind_probs_34kt_kmz,
                wind_probs_50kt_kmz,
                wind_probs_64kt_kmz,
                earliest_arrival_stamp,
                most_likely_arrival_stamp,
            }
        })
        .collect();

    Ok(metas)
}

/// Convert an ISO 8601 timestamp like "2026-07-19T23:44:32.968Z"
/// to the DDHHMM format used in NHC image URLs (e.g. "192344").
fn iso_to_ddhhmm(iso: &str) -> Option<String> {
    let t_pos = iso.find('T')?;
    let date_part = &iso[..t_pos];
    let time_part = &iso[t_pos + 1..];

    let day: &str = date_part.rsplit('-').next()?;
    let hour = &time_part[..2];
    let minute = &time_part[3..5];

    Some(format!("{day}{hour}{minute}"))
}

// ── Text product parsing ────────────────────────────────────────────────

/// Extract text from the first <pre>…</pre> block in HTML.
fn extract_pre_content(html: &str) -> Option<String> {
    let start = html.find("<pre>")? + 5;
    let end = html[start..].find("</pre>")?;
    let raw = &html[start..start + end];
    let cleaned = raw
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&nbsp;", " ");
    Some(cleaned.trim().to_string())
}

/// Crude HTML tag stripper fallback.
fn strip_html(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        if c == '<' {
            in_tag = true;
        } else if c == '>' {
            in_tag = false;
        } else if !in_tag {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// Parse a text product from an HTML response body.
pub fn parse_text_product(title: &str, url: &str, body: &str) -> TextProduct {
    let content = extract_pre_content(body).unwrap_or_else(|| strip_html(body));
    TextProduct {
        title: title.to_string(),
        content,
        url: url.to_string(),
    }
}

/// Construct text product URLs for a storm based on known NHC patterns.
pub fn text_product_urls(meta: &StormMeta) -> Vec<(&'static str, String)> {
    let basin_prefix = if meta.bin_number.starts_with("AT") {
        "AT"
    } else if meta.bin_number.starts_with("EP") {
        "EP"
    } else if meta.bin_number.starts_with("CP") {
        "CP"
    } else {
        return Vec::new();
    };

    let bin_num = &meta.bin_number[2..];

    vec![
        (
            "Public Advisory",
            format!("https://www.nhc.noaa.gov/text/MIATCP{basin_prefix}{bin_num}.shtml"),
        ),
        (
            "Forecast Discussion",
            format!("https://www.nhc.noaa.gov/text/MIATCD{basin_prefix}{bin_num}.shtml"),
        ),
        (
            "Forecast Advisory",
            format!("https://www.nhc.noaa.gov/text/MIATCM{basin_prefix}{bin_num}.shtml"),
        ),
    ]
}

// ── Image product URL construction ───────────────────────────────────────

/// Construct image product URLs for a storm based on known NHC patterns.
pub fn construct_image_products(meta: &StormMeta) -> Vec<ImageProduct> {
    let mut products = Vec::new();

    let storm_id = meta.id.to_uppercase();
    // The NHC storm_graphics URL uses a basin prefix that differs from the
    // storm ID prefix for the Atlantic: storm ID "AL" → graphics bin "AT".
    // EP and CP map directly.  The storm number (chars 2–3 of the ID) is
    // already zero-padded to 2 digits.
    let graphics_basin = match storm_id.get(..2) {
        Some("AL") => "AT",
        Some("EP") => "EP",
        Some("CP") => "CP",
        _ => &storm_id[..2],
    };
    let bin = format!("{graphics_basin}{}", &storm_id[2..4.min(storm_id.len())]);
    let ts = &meta.graphics_issuance;

    if ts.is_empty() {
        return products;
    }

    products.push(ImageProduct {
        title: "5-Day Cone".to_string(),
        url: format!(
            "https://www.nhc.noaa.gov/storm_graphics/{bin}/refresh/{storm_id}_5day_cone+png/{ts}_5day_cone.png"
        ),
        data: None,
    });

    products.push(ImageProduct {
        title: "Key Messages".to_string(),
        url: format!(
            "https://www.nhc.noaa.gov/storm_graphics/{bin}/refresh/{storm_id}_key_messages+png/{ts}_key_messages.png"
        ),
        data: None,
    });

    products.push(ImageProduct {
        title: "Wind Field".to_string(),
        url: format!(
            "https://www.nhc.noaa.gov/storm_graphics/{bin}/refresh/{storm_id}_current_wind+png/{ts}_current_wind.png"
        ),
        data: None,
    });

    products.push(ImageProduct {
        title: "Wind Probs 34kt".to_string(),
        url: format!(
            "https://www.nhc.noaa.gov/storm_graphics/{bin}/refresh/{storm_id}_wind_probs_34_F120+png/{ts}_wind_probs_34_F120.png"
        ),
        data: None,
    });

    products.push(ImageProduct {
        title: "Peak Surge".to_string(),
        url: format!(
            "https://www.nhc.noaa.gov/storm_graphics/{bin}/refresh/{storm_id}_peak_surge+png/{ts}_peak_surge.png"
        ),
        data: None,
    });

    // WPC QPF uses a shortened storm ID: graphics basin + 2-digit storm num + 2-digit year
    // e.g. "AL022026" → "AT0226" (uses AT, not AL)
    let short_id = format!(
        "{graphics_basin}{}{}",
        &storm_id[2..4],
        &storm_id[6..8.min(storm_id.len())]
    );
    products.push(ImageProduct {
        title: "Rainfall".to_string(),
        url: format!(
            "https://www.nhc.noaa.gov/storm_graphics/{bin}/refresh/{short_id}WPCQPF+gif/{ts}_WPCQPF.gif"
        ),
        data: None,
    });

    products
}

/// Format a bin number like "AT2" to "AT02" (with leading zero).
#[allow(dead_code)]
fn format_bin(bin: &str) -> String {
    if bin.len() >= 4 {
        return bin.to_string();
    }
    let split = bin.find(|c: char| c.is_ascii_digit()).unwrap_or(bin.len());
    let letters = &bin[..split];
    let digits = &bin[split..];
    if let Ok(num) = digits.parse::<u32>() {
        format!("{letters}{num:02}")
    } else {
        bin.to_string()
    }
}

// ── KMZ / KML parsing ──────────────────────────────────────────────────

/// Largest KML entry read out of a KMZ. Real NHC wind-probability and
/// arrival-time KMLs are well under 1 MB; this leaves generous headroom
/// while still bounding a crafted or corrupted KMZ's in-memory expansion —
/// a zip entry's declared size can't be trusted before it's actually
/// decompressed (review R2-11).
const MAX_KML_BYTES: u64 = 32 * 1024 * 1024;
const MAX_LAYER_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

// Bound the input to the parse worker. The transport has already received the
// response, so this does not limit the network client's download buffer.
fn bounded_layer_body(body: NetBody) -> std::result::Result<NetBody, LayerMiss> {
    if body.len() > MAX_LAYER_RESPONSE_BYTES {
        return Err(LayerMiss::Failed(format!(
            "layer response exceeds the {MAX_LAYER_RESPONSE_BYTES} byte cap"
        )));
    }
    Ok(body)
}

/// Decompress a KMZ (ZIP) byte slice and return the KML content.
pub fn extract_kml_from_kmz(bytes: &[u8]) -> Result<String> {
    use std::io::Read;
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor).map_err(|e| anyhow!("opening KMZ zip: {e}"))?;

    for i in 0..archive.len() {
        let file = archive.by_index(i)?;
        // `name()` returns `Result` as of zip 3.0 (previously infallible
        // `&str`), since a raw entry name isn't guaranteed to decode as
        // UTF-8/CP437. An entry whose name can't be read is just skipped,
        // same as any other non-`.kml` entry.
        let Ok(name) = file.name().map(|n| n.to_string()) else {
            continue;
        };
        if name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("kml"))
        {
            let mut buf = Vec::new();
            file.take(MAX_KML_BYTES + 1)
                .read_to_end(&mut buf)
                .map_err(|e| anyhow!("reading KML entry in KMZ: {e}"))?;
            if buf.len() as u64 > MAX_KML_BYTES {
                return Err(anyhow!(
                    "KML entry in KMZ is over the {MAX_KML_BYTES} byte cap"
                ));
            }
            let kml = String::from_utf8(buf)
                .map_err(|e| anyhow!("KML entry in KMZ is not valid UTF-8: {e}"))?;
            return Ok(kml);
        }
    }
    Err(anyhow!("no KML file found in KMZ"))
}

/// Parse wind probability contours from KML content.
pub fn parse_wind_prob_kml(kml: &str, threshold_kt: u32) -> Vec<WindProbContour> {
    parse_wind_prob_kml_checked(kml, threshold_kt).items
}

pub(crate) fn parse_wind_prob_kml_checked(
    kml: &str,
    threshold_kt: u32,
) -> KmlParse<WindProbContour> {
    let parsed = parse_kml_placemarks_checked(kml);
    let items = parsed
        .items
        .into_iter()
        .filter_map(|pm| {
            let label = pm.name.filter(|s| !s.is_empty())?;
            if pm.paths.is_empty() {
                return None;
            }
            let (prob_low, prob_high) = parse_prob_range(&label);
            Some(WindProbContour {
                label,
                prob_low,
                prob_high,
                threshold_kt,
                paths: pm.paths,
            })
        })
        .collect();
    KmlParse {
        items,
        stop: parsed.stop,
        paths_accepted: parsed.paths_accepted,
        paths_rejected: parsed.paths_rejected,
    }
}

/// Parse arrival time contours from KML content.
pub fn parse_arrival_kml(kml: &str) -> Vec<ArrivalTimeContour> {
    parse_arrival_kml_checked(kml).items
}

pub(crate) fn parse_arrival_kml_checked(kml: &str) -> KmlParse<ArrivalTimeContour> {
    let parsed = parse_kml_placemarks_checked(kml);
    let items = parsed
        .items
        .into_iter()
        .filter_map(|pm| {
            if pm.paths.is_empty() {
                return None;
            }
            let label = pm
                .name
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    pm.description
                        .map(|s| {
                            let text = strip_html(&s)
                                .replace("&nbsp;", " ")
                                .replace("&amp;", "&")
                                .replace("&lt;", "<")
                                .replace("&gt;", ">")
                                .replace("&quot;", "\"");
                            text.split_whitespace().collect::<Vec<_>>().join(" ")
                        })
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
            Some(ArrivalTimeContour {
                label,
                paths: pm.paths,
            })
        })
        .collect();
    KmlParse {
        items,
        stop: parsed.stop,
        paths_accepted: parsed.paths_accepted,
        paths_rejected: parsed.paths_rejected,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KmlStop {
    Xml(String),
    Doctype,
    Depth,
}

pub(crate) struct KmlParse<T> {
    pub items: Vec<T>,
    pub stop: Option<KmlStop>,
    /// Contour paths (`coordinates` under a line or ring in a placemark) kept.
    pub paths_accepted: usize,
    /// Recognized contour paths dropped for invalid geometry.
    pub paths_rejected: usize,
}

#[derive(Default)]
struct KmlPlacemark {
    name: Option<String>,
    description: Option<String>,
    paths: Vec<ContourPath>,
}

#[derive(Clone, Copy, PartialEq)]
enum KmlFrame {
    Placemark,
    Name,
    Description,
    Path { closed: bool, has_coordinates: bool },
    Coordinates,
    Other,
}

fn parse_kml_placemarks_checked(kml: &str) -> KmlParse<KmlPlacemark> {
    use xml::reader::{ParserConfig, XmlEvent};
    const MAX_DEPTH: usize = 128;
    let parser = ParserConfig::new()
        .trim_whitespace(false)
        .whitespace_to_characters(true)
        .cdata_to_characters(true)
        .ignore_comments(true)
        .coalesce_characters(true)
        .create_reader(kml.as_bytes());
    let mut result = Vec::new();
    let mut stop = None;
    let mut stack = Vec::new();
    let mut depth = 0usize;
    let mut skip = 0usize;
    let mut current: Option<KmlPlacemark> = None;
    let mut text = String::new();
    let mut coordinates_valid = true;
    let (mut paths_accepted, mut paths_rejected) = (0usize, 0usize);
    for event in parser {
        match event {
            Ok(XmlEvent::StartElement { name, .. }) => {
                depth += 1;
                if depth > MAX_DEPTH {
                    eprintln!("nhc: KML parse stopped: depth limit exceeded");
                    stop = Some(KmlStop::Depth);
                    break;
                }
                if skip == 0 && stack.last() == Some(&KmlFrame::Coordinates) {
                    coordinates_valid = false;
                    skip = 1;
                    continue;
                }
                if skip > 0 {
                    skip += 1;
                    continue;
                }
                let supported = name.namespace.as_deref().is_none_or(is_kml_namespace);
                if !supported || (name.local_name == "Placemark" && current.is_some()) {
                    skip = 1;
                    continue;
                }
                let parent = stack.last().copied();
                let frame = match name.local_name.as_str() {
                    "Placemark" => {
                        current = Some(KmlPlacemark::default());
                        KmlFrame::Placemark
                    }
                    "name" if parent == Some(KmlFrame::Placemark) => KmlFrame::Name,
                    "description" if parent == Some(KmlFrame::Placemark) => KmlFrame::Description,
                    "LineString" | "LinearRing" if current.is_some() => KmlFrame::Path {
                        closed: name.local_name == "LinearRing",
                        has_coordinates: false,
                    },
                    "coordinates" if matches!(parent, Some(KmlFrame::Path { .. })) => {
                        if let Some(KmlFrame::Path {
                            has_coordinates, ..
                        }) = stack.last_mut()
                        {
                            *has_coordinates = true;
                        }
                        KmlFrame::Coordinates
                    }
                    _ => KmlFrame::Other,
                };
                if matches!(
                    frame,
                    KmlFrame::Name | KmlFrame::Description | KmlFrame::Coordinates
                ) {
                    text.clear();
                }
                if frame == KmlFrame::Coordinates {
                    coordinates_valid = true;
                }
                stack.push(frame);
            }
            Ok(XmlEvent::Characters(s) | XmlEvent::CData(s) | XmlEvent::Whitespace(s))
                if skip == 0 =>
            {
                if matches!(
                    stack.last(),
                    Some(KmlFrame::Name | KmlFrame::Description | KmlFrame::Coordinates)
                ) {
                    text.push_str(&s);
                }
            }
            Ok(XmlEvent::EndElement { .. }) => {
                depth = depth.saturating_sub(1);
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                if let Some(frame) = stack.pop() {
                    match frame {
                        KmlFrame::Placemark => {
                            if let Some(pm) = current.take() {
                                result.push(pm);
                            }
                        }
                        KmlFrame::Name => {
                            if let Some(pm) = &mut current {
                                pm.name = Some(text.trim().to_string());
                            }
                        }
                        KmlFrame::Description => {
                            if let Some(pm) = &mut current {
                                pm.description = Some(text.clone());
                            }
                        }
                        KmlFrame::Coordinates => {
                            let closed =
                                matches!(stack.last(), Some(KmlFrame::Path { closed: true, .. }));
                            let mut accepted = false;
                            if coordinates_valid && let Some(points) = parse_kml_coordinates(&text)
                            {
                                let mut distinct = Vec::new();
                                for point in &points {
                                    if !distinct.contains(&point) {
                                        distinct.push(point);
                                        if distinct.len() == 3 {
                                            break;
                                        }
                                    }
                                }
                                if ((!closed && points.len() >= 2)
                                    || (closed && distinct.len() >= 3))
                                    && let Some(pm) = &mut current
                                {
                                    pm.paths.push(ContourPath { points, closed });
                                    accepted = true;
                                }
                            }
                            if current.is_some() {
                                if accepted {
                                    paths_accepted += 1;
                                } else {
                                    paths_rejected += 1;
                                }
                            }
                        }
                        KmlFrame::Path {
                            has_coordinates: false,
                            ..
                        } => {
                            paths_rejected += 1;
                        }
                        _ => {}
                    }
                }
            }
            Ok(XmlEvent::Doctype { .. }) => {
                eprintln!("nhc: KML parse stopped: DOCTYPE is not supported");
                stop = Some(KmlStop::Doctype);
                break;
            }
            Err(e) => {
                eprintln!("nhc: KML parse stopped: {e}");
                stop = Some(KmlStop::Xml(e.to_string()));
                break;
            }
            _ => {}
        }
    }
    KmlParse {
        items: result,
        stop,
        paths_accepted,
        paths_rejected,
    }
}

/// Reject the entire geometry on an invalid tuple, avoiding bridges across bad points.
fn parse_kml_coordinates(text: &str) -> Option<Ring> {
    text.split_ascii_whitespace()
        .map(|tuple| {
            let parts: Vec<_> = tuple.split(',').collect();
            if !(2..=3).contains(&parts.len()) {
                return None;
            }
            let lon: f64 = parts[0].parse().ok()?;
            let lat: f64 = parts[1].parse().ok()?;
            if !lon.is_finite()
                || !lat.is_finite()
                || !(-180.0..=180.0).contains(&lon)
                || !(-90.0..=90.0).contains(&lat)
            {
                return None;
            }
            if parts.len() == 3 && !parts[2].parse::<f64>().ok()?.is_finite() {
                return None;
            }
            Some((lat, lon))
        })
        .collect()
}

/// Parse a probability range string like "5-10", "<5%", ">90%".
fn parse_prob_range(s: &str) -> (u32, u32) {
    let cleaned = s
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace('%', "")
        .trim()
        .to_string();

    if let Some(rest) = cleaned.strip_prefix('<') {
        let val: u32 = rest.trim().parse().unwrap_or(0);
        return (0, val);
    }
    if let Some(rest) = cleaned.strip_prefix('>') {
        let val: u32 = rest.trim().parse().unwrap_or(100);
        return (val, 100);
    }
    if let Some((low, high)) = cleaned.split_once('-') {
        let low: u32 = low.trim().parse().unwrap_or(0);
        let high: u32 = high.trim().parse().unwrap_or(100);
        return (low, high);
    }
    (0, 0)
}

// ── GeoJSON parsing helpers (MapServer) ──────────────────────────────────

/// Parse a GeoJSON feature collection from a MapServer layer response.
pub(crate) fn parse_gis_body(bytes: &NetBody) -> std::result::Result<Value, String> {
    let text = std::str::from_utf8(bytes.as_bytes()).map_err(|e| format!("invalid UTF-8: {e}"))?;
    let value = parse_gis_layer(text).map_err(|e| format!("{e:#}"))?;
    gis_feature_collection(value)
}

pub fn parse_gis_layer(body: &str) -> Result<Value> {
    serde_json::from_str(body).map_err(|e| anyhow!("parsing GIS layer: {e}"))
}

/// Validate the top-level shape before treating a GIS response as authoritative.
pub(crate) fn gis_feature_collection(value: Value) -> std::result::Result<Value, String> {
    check_feature_collection(&value)?;
    Ok(value)
}

fn check_feature_collection(value: &Value) -> std::result::Result<(), String> {
    let object = value.as_object().ok_or("GIS response is not an object")?;
    if object.contains_key("error") {
        return Err("GIS response contains an error".into());
    }
    if object.get("type").and_then(Value::as_str) != Some("FeatureCollection") {
        return Err("GIS response is not a FeatureCollection".into());
    }
    if !object.get("features").is_some_and(Value::is_array) {
        return Err("GIS FeatureCollection features is not an array".into());
    }
    Ok(())
}

/// Parse a GeoJSON Polygon coordinates array into one or more rings.
fn parse_polygon_rings(coords: &Value) -> Option<Vec<Ring>> {
    let rings_json = coords.as_array()?;
    let mut rings = Vec::new();
    for ring_json in rings_json {
        let points: Vec<(f64, f64)> = ring_json
            .as_array()?
            .iter()
            .map(parse_position)
            .collect::<Option<_>>()?;
        if points.len() < 3 {
            return None;
        }
        rings.push(points);
    }
    if rings.is_empty() { None } else { Some(rings) }
}

fn parse_position(value: &Value) -> Option<(f64, f64)> {
    let coords = value.as_array()?;
    let lon = coords.first()?.as_f64()?;
    let lat = coords.get(1)?.as_f64()?;
    (lon.is_finite()
        && lat.is_finite()
        && (-180.0..=180.0).contains(&lon)
        && (-90.0..=90.0).contains(&lat))
    .then_some((lat, lon))
}

fn parse_line_path_strict(coords: &Value) -> Option<Ring> {
    let points: Ring = coords
        .as_array()?
        .iter()
        .map(parse_position)
        .collect::<Option<_>>()?;
    (points.len() >= 2).then_some(points)
}

fn prop_str(feature: &Value, key: &str) -> String {
    feature
        .get("properties")
        .and_then(|p| p.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Reads an `esriFieldTypeDate` property (epoch milliseconds, e.g.
/// `idp_filedate`) as an `i64`. `prop_str` would return `""` for this —
/// the MapServer layers encode it as a JSON number, not a string (review
/// R2-1).
fn prop_i64(feature: &Value, key: &str) -> Option<i64> {
    feature.get("properties")?.get(key)?.as_i64()
}

/// Normalize supported basin codes; CurrentStorms uses AT for Atlantic, GIS uses AL.
pub fn canonical_basin(code: &str) -> Option<&'static str> {
    match code.trim().to_ascii_uppercase().as_str() {
        "AL" | "AT" => Some("AL"),
        "EP" => Some("EP"),
        "CP" => Some("CP"),
        _ => None,
    }
}

/// Extract a basin and nonzero storm number from a CurrentStorms ID.
pub fn storm_id_identity(id: &str) -> Option<(&'static str, u32)> {
    let b = id.trim().as_bytes();
    if b.len() < 4
        || !b[..2].iter().all(u8::is_ascii_alphabetic)
        || !b[2..4].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let basin = canonical_basin(std::str::from_utf8(&b[..2]).ok()?)?;
    let num = u32::from(b[2] - b'0') * 10 + u32::from(b[3] - b'0');
    (num != 0).then_some((basin, num))
}

/// Compare nonempty bin numbers after trimming and ignoring ASCII case.
pub fn bins_match(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && !b.is_empty() && a.eq_ignore_ascii_case(b)
}

fn prop_storm_num(feature: &Value, key: &str) -> Option<u32> {
    let value = feature.get("properties")?.get(key)?;
    let num = if let Some(n) = value.as_f64() {
        if !n.is_finite() || n.fract() != 0.0 || !(1.0..=99.0).contains(&n) {
            return None;
        }
        n as u32
    } else {
        let text = value.as_str()?.trim();
        if text.is_empty() || text.len() > 3 || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()?
    };
    (1..=99).contains(&num).then_some(num)
}

fn parse_track_identity(feature: &Value) -> Option<GisTrackIdentity> {
    Some(GisTrackIdentity {
        basin: canonical_basin(&prop_str(feature, "basin"))?.to_string(),
        storm_num: prop_storm_num(feature, "stormnum")?,
        idp_filedate_ms: prop_i64(feature, "idp_filedate"),
        bin_number: prop_str(feature, "binnumber").trim().to_ascii_uppercase(),
        name: prop_str(feature, "stormname").trim().to_string(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence<T> {
    Absent,
    Known(T),
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum WeakKey {
    Bin(String, Evidence<&'static str>, Evidence<u32>),
    Name(String, Evidence<&'static str>, Evidence<u32>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GisLayer {
    Cone,
    Track,
    Points,
    Watches,
}

struct GisRecord<'a> {
    layer: GisLayer,
    feature: &'a Value,
    bin: Option<String>,
    basin: Evidence<&'static str>,
    num: Evidence<u32>,
    name_key: Option<String>,
    rings: Vec<Ring>,
    point: Option<(f64, f64)>,
    tau: Option<f64>,
}

impl GisRecord<'_> {
    fn identity(&self) -> Option<(&'static str, u32)> {
        match (&self.basin, &self.num) {
            (Evidence::Known(b), Evidence::Known(n)) => Some((*b, *n)),
            _ => None,
        }
    }
    fn weak_key(&self) -> WeakKey {
        if let Some(bin) = &self.bin {
            WeakKey::Bin(bin.clone(), self.basin.clone(), self.num.clone())
        } else {
            WeakKey::Name(
                self.name_key.clone().expect("usable record has a key"),
                self.basin.clone(),
                self.num.clone(),
            )
        }
    }
}

fn gis_name_key(name: &str) -> Option<String> {
    let mut name = name.trim();
    for prefix in [
        "Hurricane",
        "Tropical Storm",
        "Tropical Depression",
        "Subtropical Storm",
        "Subtropical Depression",
        "Post-Tropical Cyclone",
        "Potential Tropical Cyclone",
    ] {
        if name
            .get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
            && name.as_bytes().get(prefix.len()) == Some(&b' ')
        {
            name = name[prefix.len() + 1..].trim();
            break;
        }
    }
    (!name.is_empty()).then(|| name.to_ascii_uppercase())
}

fn gis_record(feature: &Value, layer: GisLayer) -> Option<GisRecord<'_>> {
    let geometry = feature.get("geometry")?;
    let kind = geometry.get("type")?.as_str()?;
    let coords = geometry.get("coordinates")?;
    let mut point = None;
    let rings = match (layer, kind) {
        (GisLayer::Cone, "Polygon") => parse_polygon_rings(coords)?,
        (GisLayer::Cone, "MultiPolygon") => coords
            .as_array()?
            .iter()
            .filter_map(parse_polygon_rings)
            .flatten()
            .collect(),
        (GisLayer::Track | GisLayer::Watches, "LineString") => {
            vec![parse_line_path_strict(coords)?]
        }
        (GisLayer::Track, "MultiLineString") => coords
            .as_array()?
            .iter()
            .map(parse_line_path_strict)
            .collect::<Option<Vec<_>>>()?,
        (GisLayer::Watches, "MultiLineString") => coords
            .as_array()?
            .iter()
            .filter_map(parse_line_path_strict)
            .collect(),
        (GisLayer::Points, "Point") => {
            point = Some(parse_position(coords)?);
            Vec::new()
        }
        _ => return None,
    };
    if layer != GisLayer::Points && rings.is_empty() {
        return None;
    }
    let bin = prop_str(feature, "binnumber").trim().to_ascii_uppercase();
    let bin = (!bin.is_empty()).then_some(bin);
    let basin = match feature.get("properties").and_then(|p| p.get("basin")) {
        None | Some(Value::Null) => Evidence::Absent,
        Some(Value::String(raw)) if raw.trim().is_empty() => Evidence::Absent,
        Some(Value::String(raw)) => canonical_basin(raw).map_or(Evidence::Invalid, Evidence::Known),
        Some(_) => Evidence::Invalid,
    };
    let num_value = feature.get("properties").and_then(|p| p.get("stormnum"));
    let num = if num_value.is_none_or(Value::is_null) {
        Evidence::Absent
    } else if let Some(n) = prop_storm_num(feature, "stormnum") {
        Evidence::Known(n)
    } else {
        Evidence::Invalid
    };
    let name_key = gis_name_key(&prop_str(feature, "stormname"));
    if bin.is_none()
        && name_key.is_none()
        && !matches!((&basin, &num), (Evidence::Known(_), Evidence::Known(_)))
    {
        return None;
    }
    let tau = feature
        .get("properties")
        .and_then(|p| p.get("tau"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());
    Some(GisRecord {
        layer,
        feature,
        bin,
        basin,
        num,
        name_key,
        rings,
        point,
        tau,
    })
}

fn cmp_ring(a: &Ring, b: &Ring) -> std::cmp::Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)))
        .find(|o| !o.is_eq())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}
fn cmp_rings(a: &[Ring], b: &[Ring]) -> std::cmp::Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| cmp_ring(a, b))
        .find(|o| !o.is_eq())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}
fn cmp_optional_float(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}
fn cmp_record(a: &GisRecord<'_>, b: &GisRecord<'_>) -> std::cmp::Ordering {
    let mut order = prop_i64(b.feature, "idp_filedate").cmp(&prop_i64(a.feature, "idp_filedate"));
    for key in ["stormname", "stormtype", "basin", "advisnum", "advdate"] {
        order = order.then_with(|| prop_str(a.feature, key).cmp(&prop_str(b.feature, key)));
    }
    order
        .then_with(|| a.bin.cmp(&b.bin))
        .then_with(|| a.basin.cmp(&b.basin))
        .then_with(|| a.num.cmp(&b.num))
        .then_with(|| cmp_rings(&a.rings, &b.rings))
        .then_with(|| match (a.point, b.point) {
            (Some(a), Some(b)) => a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)),
            _ => std::cmp::Ordering::Equal,
        })
        .then_with(|| cmp_optional_float(a.tau, b.tau))
        .then_with(|| prop_str(a.feature, "datelbl").cmp(&prop_str(b.feature, "datelbl")))
        .then_with(|| prop_str(a.feature, "tcww").cmp(&prop_str(b.feature, "tcww")))
}

#[derive(Default)]
struct GisGroup<'a> {
    bins: std::collections::BTreeSet<String>,
    names: std::collections::BTreeSet<String>,
    records: Vec<GisRecord<'a>>,
}

fn assemble_group(mut group: GisGroup<'_>) -> StormGis {
    group.records.sort_by(cmp_record);
    let records = &group.records;
    let mut cones: Vec<_> = records
        .iter()
        .filter(|r| r.layer == GisLayer::Cone)
        .collect();
    cones.dedup_by(|a, b| cmp_record(a, b).is_eq());
    if let Some(first) = cones.first() {
        let date = prop_i64(first.feature, "idp_filedate");
        cones.retain(|r| prop_i64(r.feature, "idp_filedate") == date);
    }
    let mut tracks: Vec<_> = records
        .iter()
        .filter(|r| r.layer == GisLayer::Track)
        .collect();
    tracks.dedup_by(|a, b| cmp_record(a, b).is_eq());
    if let Some(first) = tracks.first() {
        let date = prop_i64(first.feature, "idp_filedate");
        tracks.retain(|r| prop_i64(r.feature, "idp_filedate") == date);
    }
    if tracks.len() > 1 {
        eprintln!("NHC GIS: conflicting tracks");
    }
    let track = (tracks.len() == 1).then(|| tracks[0]);
    let source = cones
        .first()
        .copied()
        .or(track)
        .or_else(|| tracks.first().copied())
        .or_else(|| records.iter().find(|r| r.layer == GisLayer::Watches))
        .or_else(|| records.iter().find(|r| r.layer == GisLayer::Points))
        .expect("group has records");
    let mut points: Vec<(f64, f64, String, Option<f64>)> = Vec::new();
    for r in records.iter().filter(|r| r.layer == GisLayer::Points) {
        let (lat, lon) = r.point.expect("point record");
        let label = prop_str(r.feature, "datelbl");
        if let Some(existing) = points
            .iter_mut()
            .find(|p| p.0.total_cmp(&lat).is_eq() && p.1.total_cmp(&lon).is_eq() && p.2 == label)
        {
            if cmp_optional_float(r.tau, existing.3).is_lt() {
                existing.3 = r.tau;
            }
        } else {
            points.push((lat, lon, label, r.tau));
        }
    }
    points.sort_by(|a, b| {
        cmp_optional_float(a.3, b.3)
            .then_with(|| a.0.total_cmp(&b.0))
            .then_with(|| a.1.total_cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let mut watches: Vec<_> = records
        .iter()
        .filter(|r| r.layer == GisLayer::Watches)
        .flat_map(|r| {
            r.rings
                .iter()
                .map(|ring| (ring.clone(), prop_str(r.feature, "tcww")))
        })
        .collect();
    watches.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| cmp_ring(&a.0, &b.0)));
    watches.dedup_by(|a, b| a.1 == b.1 && cmp_ring(&a.0, &b.0).is_eq());
    StormGis {
        name: prop_str(source.feature, "stormname"),
        storm_type: prop_str(source.feature, "stormtype"),
        basin: prop_str(source.feature, "basin"),
        bin_number: if group.bins.len() == 1 {
            group.bins.first().cloned().unwrap_or_default()
        } else {
            String::new()
        },
        advisory_num: prop_str(source.feature, "advisnum"),
        advisory_date: prop_str(source.feature, "advdate"),
        idp_filedate_ms: track
            .and_then(|r| prop_i64(r.feature, "idp_filedate"))
            .or_else(|| {
                cones
                    .first()
                    .and_then(|r| prop_i64(r.feature, "idp_filedate"))
            }),
        track_identity: track.and_then(|r| parse_track_identity(r.feature)),
        cone: cones.iter().flat_map(|r| r.rings.clone()).collect(),
        track: track.map_or_else(Vec::new, |r| r.rings.clone()),
        points: points.into_iter().map(|(a, b, c, _)| (a, b, c)).collect(),
        watches_warnings: watches,
    }
}

/// Parse all GIS storm data from four independent MapServer layers.
pub fn parse_gis_storms(
    cone_json: Option<&Value>,
    track_json: Option<&Value>,
    points_json: Option<&Value>,
    ww_json: Option<&Value>,
) -> Vec<StormGis> {
    use std::collections::BTreeMap;
    let mut verified: BTreeMap<(&str, u32), GisGroup<'_>> = BTreeMap::new();
    let mut weak = Vec::new();
    for (json, layer) in [
        (cone_json, GisLayer::Cone),
        (track_json, GisLayer::Track),
        (points_json, GisLayer::Points),
        (ww_json, GisLayer::Watches),
    ] {
        if let Some(features) = json
            .and_then(|j| j.get("features"))
            .and_then(Value::as_array)
        {
            for record in features.iter().filter_map(|f| gis_record(f, layer)) {
                if let Some(identity) = record.identity() {
                    let group = verified.entry(identity).or_default();
                    if let Some(bin) = &record.bin {
                        group.bins.insert(bin.clone());
                    }
                    if let Some(name) = &record.name_key {
                        group.names.insert(name.clone());
                    }
                    group.records.push(record);
                } else {
                    weak.push(record);
                }
            }
        }
    }
    for group in verified.values() {
        if group.bins.len() > 1 {
            eprintln!("NHC GIS: conflicting bins");
        }
    }
    let mut weak_groups: BTreeMap<WeakKey, GisGroup<'_>> = BTreeMap::new();
    for record in weak {
        let claimants: Vec<_> = verified
            .iter()
            .filter(|(_, g)| {
                if let Some(bin) = &record.bin {
                    g.bins.contains(bin)
                } else {
                    record
                        .name_key
                        .as_ref()
                        .is_some_and(|name| g.names.contains(name))
                }
            })
            .map(|(k, _)| *k)
            .collect();
        if claimants.is_empty() {
            let group = weak_groups.entry(record.weak_key()).or_default();
            if let Some(bin) = &record.bin {
                group.bins.insert(bin.clone());
            }
            group.records.push(record);
        } else if claimants.len() == 1 {
            let id = claimants[0];
            let competing_name = record.bin.is_some()
                && record.name_key.as_ref().is_some_and(|name| {
                    verified
                        .iter()
                        .any(|(other_id, group)| *other_id != id && group.names.contains(name))
                });
            let group = verified.get_mut(&id).expect("claimant exists");
            let veto = competing_name
                || matches!(&record.basin, Evidence::Invalid)
                || matches!(&record.num, Evidence::Invalid)
                || matches!(&record.basin, Evidence::Known(b) if *b != id.0)
                || matches!(&record.num, Evidence::Known(n) if *n != id.1);
            if !veto && group.bins.len() <= 1 && (record.bin.is_some() || group.bins.is_empty()) {
                group.records.push(record);
            } else {
                eprintln!("NHC GIS: rejected weak record");
            }
        } else {
            eprintln!("NHC GIS: ambiguous weak record");
        }
    }
    verified
        .into_values()
        .chain(weak_groups.into_values())
        .map(assemble_group)
        .collect()
}

// ── Phase-two batch parse ────────────────────────────────────────────────

/// Number of consecutive failed cycles a layer may keep its last good data.
pub const MAX_RETAINED_CYCLES: u8 = 2;

/// Provider product behind one heavy layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NhcProduct {
    WindProb34,
    WindProb50,
    WindProb64,
    EarliestArrival,
    MostLikelyArrival,
    /// One MapServer layer (cone 7, track 6, points 5, watches/warnings 8).
    Gis(u32),
    /// The assembled GIS storm set.
    GisSet,
}

/// What a source covers: one storm's KMZ or the whole MapServer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayerScope {
    Storm { id: String },
    Basin,
}

/// Exact request provenance of one layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerSource {
    pub product: NhcProduct,
    pub scope: LayerScope,
    pub url: String,
    /// Product-level `advNum` of the provider object that supplied the URL.
    pub advisory: Option<String>,
    /// Product-level `issuance` of that same object, verbatim.
    pub issued: Option<String>,
}

impl LayerSource {
    /// Retention needs positive evidence: both fields present and not blank.
    fn has_verified_provenance(&self) -> bool {
        // Only a per-storm product can be tied to its CurrentStorms entry.
        // Basin-wide products (wind probabilities, GIS) take their URL from
        // whichever storm lists one, so that entry's advisory says nothing
        // about the product's own issuance.
        let storm_product = matches!(
            self.product,
            NhcProduct::EarliestArrival | NhcProduct::MostLikelyArrival
        ) && matches!(self.scope, LayerScope::Storm { .. });
        let known = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
        storm_product && known(&self.advisory) && known(&self.issued)
    }

    fn same_provenance(&self, other: &Self) -> bool {
        self.product == other.product
            && self.scope == other.scope
            && self.url == other.url
            && self.has_verified_provenance()
            && other.has_verified_provenance()
            && self.advisory == other.advisory
            && self.issued == other.issued
    }
}

/// Result of one layer. A valid empty layer is `Fresh` and authoritative.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayerOutcome {
    Fresh(LayerSource),
    #[default]
    Absent,
    Failed {
        source: Option<LayerSource>,
        why: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerState {
    pub outcome: LayerOutcome,
    /// Source of the data now held in the layer (original, never relabelled).
    pub data_source: Option<LayerSource>,
    pub retained_cycles: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NhcLayerState {
    pub gis: LayerState,
    pub wind_probs_34kt: LayerState,
    pub wind_probs_50kt: LayerState,
    pub wind_probs_64kt: LayerState,
    pub earliest_arrival: LayerState,
    pub most_likely_arrival: LayerState,
}

/// Why a layer has no bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayerMiss {
    NotFound,
    Failed(String),
}

impl LayerMiss {
    /// Classify a settled transport error. Only the exact ureq 404 text is
    /// authoritative "nothing published".
    pub fn from_error(error: String) -> Self {
        if crate::net_port::is_http_not_found(&error) {
            Self::NotFound
        } else {
            Self::Failed(error)
        }
    }
}

/// One GIS layer as phase one saw it (before any parsing).
pub enum GisPhase1 {
    Body(NetBody),
    Settled(LayerMiss),
    /// Still in flight, or evicted: only this state becomes a phase-two request.
    NotSettled,
}

/// One GIS layer as the metadata worker left it.
pub enum GisMeta {
    /// Already a valid FeatureCollection.
    Parsed(Value),
    Settled(LayerMiss),
    NotSettled,
}

/// One GIS layer as it enters the batch.
pub enum GisInput {
    /// Already a valid FeatureCollection.
    Parsed(Value),
    Raw(NetBody),
    Settled(LayerMiss),
}

/// Everything the phase-two parse needs, owned and raw.
pub struct NhcPhase2Input {
    pub cycle: u64,
    /// CurrentStorms entries of this cycle, for install-time compatibility.
    pub metas: Vec<StormMeta>,
    /// Cone 7, track 6, points 5, watches/warnings 8.
    pub gis: [GisInput; 4],
    /// Requested KMZ layers only.
    pub kmz: Vec<(LayerSource, std::result::Result<NetBody, LayerMiss>)>,
}

#[derive(Default)]
pub struct NhcPhase2Output {
    pub cycle: u64,
    pub gis_storms: Vec<StormGis>,
    pub wind_probs_34kt: Vec<WindProbContour>,
    pub wind_probs_50kt: Vec<WindProbContour>,
    pub wind_probs_64kt: Vec<WindProbContour>,
    pub earliest_arrival: Vec<ArrivalTimeContour>,
    pub most_likely_arrival: Vec<ArrivalTimeContour>,
    pub state: NhcLayerState,
}

/// KML namespaces the parser accepts.
fn is_kml_namespace(ns: &str) -> bool {
    matches!(
        ns,
        "http://www.opengis.net/kml/2.2"
            | "http://earth.google.com/kml/2.0"
            | "http://earth.google.com/kml/2.1"
            | "http://earth.google.com/kml/2.2"
    )
}

/// What the first element of a document says about it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KmlRoot {
    /// Not `<kml>` (an HTML error page, for one) or unreadable.
    NotKml,
    /// `<kml>` with no namespace or a foreign one.
    Unnamespaced,
    /// `<kml>` in an accepted KML namespace.
    Accepted,
}

/// Classify the document root. A clean parse of an HTML error page is empty
/// and must not count as an authoritative result.
fn kml_root(kml: &str) -> KmlRoot {
    use xml::reader::{ParserConfig, XmlEvent};
    for event in ParserConfig::new().create_reader(kml.as_bytes()) {
        match event {
            Ok(XmlEvent::StartElement { name, .. }) => {
                return if name.local_name != "kml" {
                    KmlRoot::NotKml
                } else if name.namespace.as_deref().is_some_and(is_kml_namespace) {
                    KmlRoot::Accepted
                } else {
                    KmlRoot::Unnamespaced
                };
            }
            Ok(XmlEvent::EndDocument) | Err(_) => return KmlRoot::NotKml,
            _ => {}
        }
    }
    KmlRoot::NotKml
}

fn kmz_layer<T>(
    source: &LayerSource,
    bytes: &std::result::Result<NetBody, LayerMiss>,
    parse: impl FnOnce(&str) -> KmlParse<T>,
) -> (Vec<T>, LayerState) {
    let failed = |why: String| {
        (
            Vec::new(),
            LayerState {
                outcome: LayerOutcome::Failed {
                    source: Some(source.clone()),
                    why,
                },
                ..LayerState::default()
            },
        )
    };
    let bytes = match bytes {
        Err(LayerMiss::NotFound) => return (Vec::new(), LayerState::default()),
        Err(LayerMiss::Failed(why)) => return failed(why.clone()),
        Ok(bytes) => bytes,
    };
    let kml = match extract_kml_from_kmz(bytes.as_bytes()) {
        Ok(kml) => kml,
        Err(e) => return failed(format!("{e:#}")),
    };
    let root = kml_root(&kml);
    if root == KmlRoot::NotKml {
        return failed("KML entry root element is not <kml>".into());
    }
    let parsed = parse(&kml);
    if let Some(stop) = parsed.stop {
        return failed(format!("KML parse stopped: {stop:?}"));
    }
    // Recognized contour paths that all failed geometry validation are bad
    // data, not "nothing to draw". Valid siblings keep the layer fresh.
    if parsed.paths_accepted == 0 && parsed.paths_rejected > 0 {
        return failed(format!(
            "all {} contour paths rejected for invalid geometry",
            parsed.paths_rejected
        ));
    }
    // An empty result is only authoritative ("nothing to draw") when the
    // document positively identifies itself as KML.
    if parsed.items.is_empty() && root != KmlRoot::Accepted {
        return failed("empty KML has no accepted KML namespace".into());
    }
    (
        parsed.items,
        LayerState {
            outcome: LayerOutcome::Fresh(source.clone()),
            data_source: Some(source.clone()),
            retained_cycles: 0,
        },
    )
}

fn gis_set_source() -> LayerSource {
    LayerSource {
        product: NhcProduct::GisSet,
        scope: LayerScope::Basin,
        url: MAPSERVER.to_string(),
        advisory: None,
        issued: None,
    }
}

/// Layer outcomes known without parsing: `Absent` where the provider said
/// nothing is published or nothing was requested, `Failed` for a requested
/// layer that was never parsed. Used when the worker cannot finish the batch.
fn pre_status(input: &NhcPhase2Input) -> NhcLayerState {
    let mut status = NhcLayerState::default();
    for (source, bytes) in &input.kmz {
        let state = match bytes {
            Err(LayerMiss::NotFound) => LayerState::default(),
            Err(LayerMiss::Failed(why)) => unparsed(Some(source.clone()), why.clone()),
            Ok(_) => unparsed(Some(source.clone()), "phase-two parse unavailable".into()),
        };
        match source.product {
            NhcProduct::WindProb34 => status.wind_probs_34kt = state,
            NhcProduct::WindProb50 => status.wind_probs_50kt = state,
            NhcProduct::WindProb64 => status.wind_probs_64kt = state,
            NhcProduct::EarliestArrival => status.earliest_arrival = state,
            NhcProduct::MostLikelyArrival => status.most_likely_arrival = state,
            NhcProduct::Gis(_) | NhcProduct::GisSet => {}
        }
    }
    let all_absent = input
        .gis
        .iter()
        .all(|g| matches!(g, GisInput::Settled(LayerMiss::NotFound)));
    if !all_absent {
        status.gis = unparsed(Some(gis_set_source()), "phase-two parse unavailable".into());
    }
    status
}

fn unparsed(source: Option<LayerSource>, why: String) -> LayerState {
    LayerState {
        outcome: LayerOutcome::Failed { source, why },
        ..LayerState::default()
    }
}

/// Parse one phase-two batch. Every layer settles on its own: a failure in
/// one never discards another, and an integrity stop is never a `Fresh` prefix.
pub fn parse_phase2(input: &NhcPhase2Input) -> NhcPhase2Output {
    use std::borrow::Cow;
    let mut out = NhcPhase2Output {
        cycle: input.cycle,
        ..NhcPhase2Output::default()
    };
    macro_rules! fill {
        ($source:expr, $bytes:expr, $data:ident, $state:ident, $parse:expr) => {
            if out.state.$state.outcome != LayerOutcome::Absent {
                // A second request for one product cannot be told apart.
                out.$data = Vec::new();
                out.state.$state = LayerState {
                    outcome: LayerOutcome::Failed {
                        source: Some($source.clone()),
                        why: "duplicate request for one product".into(),
                    },
                    ..LayerState::default()
                };
            } else {
                (out.$data, out.state.$state) = kmz_layer($source, $bytes, $parse);
            }
        };
    }
    for (source, bytes) in &input.kmz {
        match source.product {
            NhcProduct::WindProb34 => fill!(source, bytes, wind_probs_34kt, wind_probs_34kt, |k| {
                parse_wind_prob_kml_checked(k, 34)
            }),
            NhcProduct::WindProb50 => fill!(source, bytes, wind_probs_50kt, wind_probs_50kt, |k| {
                parse_wind_prob_kml_checked(k, 50)
            }),
            NhcProduct::WindProb64 => fill!(source, bytes, wind_probs_64kt, wind_probs_64kt, |k| {
                parse_wind_prob_kml_checked(k, 64)
            }),
            NhcProduct::EarliestArrival => fill!(
                source,
                bytes,
                earliest_arrival,
                earliest_arrival,
                parse_arrival_kml_checked
            ),
            NhcProduct::MostLikelyArrival => fill!(
                source,
                bytes,
                most_likely_arrival,
                most_likely_arrival,
                parse_arrival_kml_checked
            ),
            NhcProduct::Gis(_) | NhcProduct::GisSet => {}
        }
    }

    let mut valid: [Option<Cow<'_, Value>>; 4] = [None, None, None, None];
    let mut failures = Vec::new();
    for (slot, (layer, gis)) in [7u32, 6, 5, 8].into_iter().zip(&input.gis).enumerate() {
        let checked = match gis {
            GisInput::Parsed(value) => Ok(Cow::Borrowed(value)),
            GisInput::Raw(bytes) => parse_gis_body(bytes)
                .map(Cow::Owned)
                .map_err(|e| format!("GIS layer {layer}: {e}")),
            GisInput::Settled(LayerMiss::NotFound) => continue,
            GisInput::Settled(LayerMiss::Failed(why)) => Err(format!("GIS layer {layer}: {why}")),
        };
        match checked {
            Ok(value) => valid[slot] = Some(value),
            Err(why) => failures.push(why),
        }
    }
    let source = gis_set_source();
    out.state.gis = if valid.iter().any(Option::is_some) {
        out.gis_storms = parse_gis_storms(
            valid[0].as_deref(),
            valid[1].as_deref(),
            valid[2].as_deref(),
            valid[3].as_deref(),
        );
        LayerState {
            outcome: LayerOutcome::Fresh(source.clone()),
            data_source: Some(source),
            retained_cycles: 0,
        }
    } else if failures.is_empty() {
        LayerState::default()
    } else {
        LayerState {
            outcome: LayerOutcome::Failed {
                source: Some(source),
                why: failures.join("; "),
            },
            ..LayerState::default()
        }
    };
    out
}

/// Decide the data of one KMZ layer against the previous bundle's layer.
/// `Fresh` and `Absent` always replace. A failed layer keeps old data only
/// when both sources positively name the same product, scope, URL, advisory
/// and issuance, and the retention bound is not used up.
fn settle_layer<T>(
    old_data: &mut Vec<T>,
    old: &mut LayerState,
    new_data: &mut Vec<T>,
    new: &mut LayerState,
) {
    match &new.outcome {
        LayerOutcome::Fresh(source) => {
            new.data_source = Some(source.clone());
            new.retained_cycles = 0;
        }
        LayerOutcome::Absent => {
            new_data.clear();
            *new = LayerState::default();
        }
        LayerOutcome::Failed { source, .. } => {
            let keep = old.retained_cycles < MAX_RETAINED_CYCLES
                && matches!(
                    (source, &old.data_source),
                    (Some(now), Some(then)) if now.same_provenance(then)
                );
            if keep {
                *new_data = std::mem::take(old_data);
                new.data_source = old.data_source.take();
                new.retained_cycles = old.retained_cycles + 1;
            } else {
                new_data.clear();
                new.data_source = None;
                new.retained_cycles = 0;
            }
        }
    }
}

/// Install a new bundle, retaining last good heavy layers under the bounded,
/// compatible-only rule (see `settle_layer`). GIS is never retained because
/// the individual fragments do not carry verified advisory provenance.
pub fn install_bundle(slot: &mut Option<NhcBundle>, mut new: NhcBundle) {
    let mut old = slot.take().unwrap_or_default();
    settle_layer(
        &mut old.wind_probs_34kt,
        &mut old.layer_state.wind_probs_34kt,
        &mut new.wind_probs_34kt,
        &mut new.layer_state.wind_probs_34kt,
    );
    settle_layer(
        &mut old.wind_probs_50kt,
        &mut old.layer_state.wind_probs_50kt,
        &mut new.wind_probs_50kt,
        &mut new.layer_state.wind_probs_50kt,
    );
    settle_layer(
        &mut old.wind_probs_64kt,
        &mut old.layer_state.wind_probs_64kt,
        &mut new.wind_probs_64kt,
        &mut new.layer_state.wind_probs_64kt,
    );
    settle_layer(
        &mut old.earliest_arrival,
        &mut old.layer_state.earliest_arrival,
        &mut new.earliest_arrival,
        &mut new.layer_state.earliest_arrival,
    );
    settle_layer(
        &mut old.most_likely_arrival,
        &mut old.layer_state.most_likely_arrival,
        &mut new.most_likely_arrival,
        &mut new.layer_state.most_likely_arrival,
    );

    match new.layer_state.gis.outcome {
        LayerOutcome::Fresh(_) => new.layer_state.gis.retained_cycles = 0,
        LayerOutcome::Absent => new.layer_state.gis = LayerState::default(),
        LayerOutcome::Failed { .. } => {
            new.gis_storms.clear();
            new.layer_state.gis.data_source = None;
            new.layer_state.gis.retained_cycles = 0;
        }
    }
    *slot = Some(new);
}

// ── Fetch state machine ──────────────────────────────────────────────────

/// Kind of a phase-2 dependent request.
#[derive(Clone)]
enum PendingKind {
    TextProduct {
        storm_id: String,
        title: String,
        url: String,
    },
    Image {
        storm_id: String,
        index: usize,
    },
    /// A KMZ layer with the exact provenance recorded at request time.
    Kmz(LayerSource),
    /// GIS MapServer layer (cone=7, track=6, points=5, watches/warnings=8).
    GisLayer {
        layer: u32,
    },
}

/// One pending phase-2 request tracked by its Ply net ID.
struct PendingRequest {
    net_id: String,
    kind: PendingKind,
}

/// Phases of the NHC fetch state machine. The bundle-carrying variants are
/// large; the machine holds one value, so boxing would only add indirection.
#[allow(clippy::large_enum_variant)]
enum NhcFetchPhase {
    /// Not fetching.
    Idle,
    /// Phase 1: CurrentStorms.json + 4 GIS layers in flight.
    Phase1,
    /// Network payloads have been handed to the background parser.
    AwaitingMetadata,
    /// Phase 2: per-storm text/image/KMZ requests in flight. Bytes are only
    /// collected here; nothing heavy is parsed on the calling thread.
    Phase2 {
        pending: Vec<PendingRequest>,
        /// Metadata, text products and image bytes. Heavy layers stay empty.
        results: NhcBundle,
        /// Cone 7, track 6, points 5, watches/warnings 8; `None` until settled.
        gis: [Option<GisInput>; 4],
        kmz: Vec<(LayerSource, std::result::Result<NetBody, LayerMiss>)>,
    },
    /// Every request settled; the next poll hands the input to the caller.
    Phase2Ready {
        partial: NhcBundle,
        input: NhcPhase2Input,
    },
    /// The input is with the parse worker.
    AwaitingPhase2Parse {
        cycle: u64,
        partial: NhcBundle,
        pre_status: NhcLayerState,
    },
    /// Complete — bundle ready to consume.
    Complete(NhcBundle),
    /// Error occurred.
    Error(String),
}

/// Top-level NHC fetch state, polled each frame by the app.
pub struct NhcFetchState {
    phase: NhcFetchPhase,
    cycle: u64,
    clock: Box<dyn Clock>,
    /// When the current network wait gives up on whatever has not settled.
    deadline: Option<Instant>,
}

/// Owned phase-1 bodies ready for background metadata/GIS parsing.
pub struct NhcMetadataBodies {
    pub storms: String,
    pub gis_cone: GisPhase1,
    pub gis_track: GisPhase1,
    pub gis_points: GisPhase1,
    pub gis_ww: GisPhase1,
}

/// A single value handed from the state machine to its caller.
#[allow(clippy::large_enum_variant)]
pub enum NhcPoll {
    Metadata(NhcMetadataBodies),
    /// Owned raw phase-two bytes with provenance, for the parse worker.
    Phase2(NhcPhase2Input),
    Complete(NhcBundle),
}

impl NhcPoll {
    /// Only the final bundle ends a fetch cycle. Metadata is an intermediate
    /// handoff and must keep the main loop polling after background parsing.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Complete(_))
    }
}

impl NhcFetchState {
    pub fn new() -> Self {
        Self {
            phase: NhcFetchPhase::Idle,
            cycle: 0,
            clock: Box::new(SystemClock),
            deadline: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_clock(clock: impl Clock + 'static) -> Self {
        Self {
            clock: Box::new(clock),
            ..Self::new()
        }
    }

    /// Start a network wait using the app's existing per-attempt transport
    /// deadline (`ATTEMPT_TIMEOUT_SECS`; Ply sets no HTTP timeout itself).
    fn arm_deadline(&mut self) {
        self.deadline = Some(self.clock.now() + Duration::from_secs_f64(ATTEMPT_TIMEOUT_SECS));
    }

    fn deadline_passed(&self) -> bool {
        self.deadline.is_some_and(|d| self.clock.now() >= d)
    }

    /// Identifier of the most recently started fetch cycle.
    pub fn cycle(&self) -> u64 {
        self.cycle
    }

    /// Is a fetch currently in progress?
    pub fn is_fetching(&self) -> bool {
        matches!(
            self.phase,
            NhcFetchPhase::Phase1
                | NhcFetchPhase::AwaitingMetadata
                | NhcFetchPhase::Phase2 { .. }
                | NhcFetchPhase::Phase2Ready { .. }
                | NhcFetchPhase::AwaitingPhase2Parse { .. }
        )
    }

    /// True while the phase-two input is out for parsing.
    pub fn is_awaiting_phase2(&self) -> bool {
        matches!(self.phase, NhcFetchPhase::AwaitingPhase2Parse { .. })
    }

    /// Start a new fetch cycle (phase 1).  No-op if already fetching.
    pub fn start(&mut self) {
        self.start_with(&mut PlyNet);
    }

    pub fn start_with(&mut self, net: &mut impl NetPort) {
        if self.is_fetching() {
            return;
        }
        self.cycle = self.cycle.wrapping_add(1);
        net.get(
            NET_ID_CURRENT_STORMS,
            CURRENT_STORMS_URL,
            &[("User-Agent", "rustywx/0.3")],
        );
        for layer in [5, 6, 7, 8] {
            fire_gis_layer(net, layer);
        }
        self.arm_deadline();
        self.phase = NhcFetchPhase::Phase1;
    }

    /// Poll the fetch state machine. Returns an intermediate metadata handoff
    /// for background parsing, a final bundle when complete, or `None` while
    /// network/background work is still in progress.
    pub fn poll(&mut self) -> Option<Result<NhcPoll>> {
        self.poll_with(&mut PlyNet)
    }

    pub fn poll_with(&mut self, net: &mut impl NetPort) -> Option<Result<NhcPoll>> {
        let phase = std::mem::replace(&mut self.phase, NhcFetchPhase::Idle);
        match phase {
            NhcFetchPhase::Idle => None,

            NhcFetchPhase::Phase1 => self.poll_phase1(net),

            NhcFetchPhase::AwaitingMetadata => {
                self.phase = NhcFetchPhase::AwaitingMetadata;
                None
            }

            NhcFetchPhase::Phase2 {
                pending,
                results,
                gis,
                kmz,
            } => {
                self.poll_phase2(net, pending, results, gis, kmz);
                None
            }

            NhcFetchPhase::Phase2Ready { partial, input } => {
                self.phase = NhcFetchPhase::AwaitingPhase2Parse {
                    cycle: input.cycle,
                    partial,
                    pre_status: pre_status(&input),
                };
                Some(Ok(NhcPoll::Phase2(input)))
            }

            NhcFetchPhase::AwaitingPhase2Parse {
                cycle,
                partial,
                pre_status,
            } => {
                self.phase = NhcFetchPhase::AwaitingPhase2Parse {
                    cycle,
                    partial,
                    pre_status,
                };
                None
            }

            NhcFetchPhase::Complete(bundle) => Some(Ok(NhcPoll::Complete(bundle))),
            NhcFetchPhase::Error(e) => Some(Err(anyhow!(e))),
        }
    }

    fn poll_phase1(&mut self, net: &mut impl NetPort) -> Option<Result<NhcPoll>> {
        let storms = net.poll(NET_ID_CURRENT_STORMS);
        let storms = match storms {
            NetPoll::Pending | NetPoll::Missing => {
                if self.deadline_passed() {
                    for id in phase_one_net_ids() {
                        net.cancel(&id);
                    }
                    self.phase = NhcFetchPhase::Error(
                        "CurrentStorms.json: timed out waiting for response".into(),
                    );
                } else {
                    self.phase = NhcFetchPhase::Phase1;
                }
                return None;
            }
            NetPoll::Done(Ok(body)) => String::from_utf8(body).unwrap_or_default(),
            NetPoll::Done(Err(e)) => {
                self.phase = NhcFetchPhase::Error(format!("CurrentStorms.json: {e}"));
                return None;
            }
        };
        let body = |poll| match poll {
            NetPoll::Done(Ok(bytes)) => match bounded_layer_body(bytes) {
                Ok(bytes) => GisPhase1::Body(bytes),
                Err(miss) => GisPhase1::Settled(miss),
            },
            NetPoll::Done(Err(e)) => GisPhase1::Settled(LayerMiss::from_error(e)),
            NetPoll::Pending | NetPoll::Missing => GisPhase1::NotSettled,
        };
        self.phase = NhcFetchPhase::AwaitingMetadata;
        Some(Ok(NhcPoll::Metadata(NhcMetadataBodies {
            storms,
            gis_cone: body(net.poll_shared(&format!("{NET_ID_GIS_PREFIX}7"))),
            gis_track: body(net.poll_shared(&format!("{NET_ID_GIS_PREFIX}6"))),
            gis_points: body(net.poll_shared(&format!("{NET_ID_GIS_PREFIX}5"))),
            gis_ww: body(net.poll_shared(&format!("{NET_ID_GIS_PREFIX}8"))),
        })))
    }

    /// Quietly abandon only cycles that depend on metadata parsing.
    pub fn abandon_cycle_quietly(&mut self) -> bool {
        self.abandon_cycle_quietly_with(&mut PlyNet)
    }

    pub fn abandon_cycle_quietly_with(&mut self, net: &mut impl NetPort) -> bool {
        if matches!(
            self.phase,
            NhcFetchPhase::Phase1 | NhcFetchPhase::AwaitingMetadata
        ) {
            for id in phase_one_net_ids() {
                net.cancel(&id);
            }
            self.phase = NhcFetchPhase::Idle;
            true
        } else {
            false
        }
    }

    /// Continue phase 2 after the background parser completes phase 1.
    /// `gis` is cone 7, track 6, points 5, watches/warnings 8.
    pub fn accept_metadata(&mut self, metas: Vec<StormMeta>, gis: [GisMeta; 4]) {
        self.accept_metadata_with(&mut PlyNet, metas, gis);
    }

    pub fn accept_metadata_with(
        &mut self,
        net: &mut impl NetPort,
        metas: Vec<StormMeta>,
        gis_meta: [GisMeta; 4],
    ) {
        if !matches!(self.phase, NhcFetchPhase::AwaitingMetadata) {
            return;
        }

        // Build phase-2 pending requests.
        let mut pending: Vec<PendingRequest> = Vec::new();
        let mut results = NhcBundle::default();

        // Add GIS layers that haven't arrived yet to the pending list so
        // the completion check waits for them.
        // Only a `NotSettled` layer becomes a request. A settled error or a
        // metadata parse failure is final: it is never refetched or re-parsed.
        let mut gis: [Option<GisInput>; 4] = [None, None, None, None];
        let kmz: Vec<(LayerSource, std::result::Result<NetBody, LayerMiss>)> = Vec::new();
        for (slot, (layer, meta)) in [7u32, 6, 5, 8].into_iter().zip(gis_meta).enumerate() {
            match meta {
                GisMeta::Parsed(value) => gis[slot] = Some(GisInput::Parsed(value)),
                GisMeta::Settled(miss) => gis[slot] = Some(GisInput::Settled(miss)),
                GisMeta::NotSettled => {
                    let net_id = format!("{NET_ID_GIS_PREFIX}{layer}");
                    // Presence only: polling would copy a finished body.
                    if !net.is_known(&net_id) {
                        fire_gis_layer(net, layer);
                    }
                    pending.push(PendingRequest {
                        net_id,
                        kind: PendingKind::GisLayer { layer },
                    });
                }
            }
        }

        let mut earliest_fired = false;
        let mut most_likely_fired = false;
        for meta in &metas {
            // Text products.
            for (title, url) in text_product_urls(meta) {
                let net_id = format!("nhc-text-{}-{title}", meta.id);
                net.get(&net_id, &url, &[("User-Agent", "rustywx/0.3")]);
                pending.push(PendingRequest {
                    net_id,
                    kind: PendingKind::TextProduct {
                        storm_id: meta.id.clone(),
                        title: title.to_string(),
                        url: url.clone(),
                    },
                });
            }

            // Image products.
            let images = construct_image_products(meta);
            for (i, img) in images.iter().enumerate() {
                let net_id = format!("nhc-img-{}-{i}", meta.id);
                net.get(&net_id, &img.url, &[]);
                pending.push(PendingRequest {
                    net_id,
                    kind: PendingKind::Image {
                        storm_id: meta.id.clone(),
                        index: i,
                    },
                });
            }

            // Store image product metadata (without bytes yet) in results.
            results.image_products.push((meta.id.clone(), images));

            // KMZ: wind probs (only fire once per threshold — basin-wide).
            // We'll deduplicate by checking if we already fired a request for
            // this threshold.
            // Earliest arrival (per storm).
            if !earliest_fired && !meta.earliest_arrival_kmz.is_empty() {
                earliest_fired = true;
                let net_id = "nhc-kmz-earliest".to_string();
                net.get(&net_id, &meta.earliest_arrival_kmz, &[]);
                pending.push(PendingRequest {
                    net_id,
                    kind: PendingKind::Kmz(kmz_source(
                        NhcProduct::EarliestArrival,
                        meta,
                        &meta.earliest_arrival_kmz,
                    )),
                });
            }
            if !most_likely_fired && !meta.most_likely_arrival_kmz.is_empty() {
                most_likely_fired = true;
                let net_id = "nhc-kmz-mostlikely".to_string();
                net.get(&net_id, &meta.most_likely_arrival_kmz, &[]);
                pending.push(PendingRequest {
                    net_id,
                    kind: PendingKind::Kmz(kmz_source(
                        NhcProduct::MostLikelyArrival,
                        meta,
                        &meta.most_likely_arrival_kmz,
                    )),
                });
            }
        }

        // Fire wind-prob KMZs (once per threshold — basin-wide).
        // Use the first storm that has each URL.
        for threshold_kt in [34, 50, 64] {
            let url_of = |m: &StormMeta| match threshold_kt {
                34 => m.wind_probs_34kt_kmz.clone(),
                50 => m.wind_probs_50kt_kmz.clone(),
                _ => m.wind_probs_64kt_kmz.clone(),
            };
            let selected = metas.iter().find(|m| !url_of(m).is_empty());

            if let Some(meta) = selected {
                let url = url_of(meta);
                let product = match threshold_kt {
                    34 => NhcProduct::WindProb34,
                    50 => NhcProduct::WindProb50,
                    _ => NhcProduct::WindProb64,
                };
                let net_id = format!("nhc-kmz-windprob-{threshold_kt}");
                net.get(&net_id, &url, &[]);
                pending.push(PendingRequest {
                    net_id,
                    kind: PendingKind::Kmz(kmz_source(product, meta, &url)),
                });
            }
        }

        results.metas = metas;
        self.arm_deadline();
        self.settle_or_wait(pending, results, gis, kmz);
    }

    /// Wait for the remaining requests, or hand the batch over once every
    /// request has settled.
    fn settle_or_wait(
        &mut self,
        pending: Vec<PendingRequest>,
        results: NhcBundle,
        gis: [Option<GisInput>; 4],
        kmz: Vec<(LayerSource, std::result::Result<NetBody, LayerMiss>)>,
    ) {
        if pending.is_empty() {
            let gis = gis.map(|g| {
                g.unwrap_or_else(|| GisInput::Settled(LayerMiss::Failed("not settled".into())))
            });
            let input = NhcPhase2Input {
                cycle: self.cycle,
                metas: results.metas.clone(),
                gis,
                kmz,
            };
            self.phase = NhcFetchPhase::Phase2Ready {
                partial: results,
                input,
            };
        } else {
            self.phase = NhcFetchPhase::Phase2 {
                pending,
                results,
                gis,
                kmz,
            };
        }
    }

    /// Complete the cycle with the worker's output. `false` means the state
    /// is not waiting for this cycle, so the output was ignored.
    pub fn accept_phase2(&mut self, out: NhcPhase2Output) -> bool {
        match std::mem::replace(&mut self.phase, NhcFetchPhase::Idle) {
            NhcFetchPhase::AwaitingPhase2Parse {
                cycle, mut partial, ..
            } if cycle == out.cycle => {
                partial.gis_storms = out.gis_storms;
                partial.wind_probs_34kt = out.wind_probs_34kt;
                partial.wind_probs_50kt = out.wind_probs_50kt;
                partial.wind_probs_64kt = out.wind_probs_64kt;
                partial.earliest_arrival = out.earliest_arrival;
                partial.most_likely_arrival = out.most_likely_arrival;
                partial.layer_state = out.state;
                self.phase = NhcFetchPhase::Complete(partial);
                true
            }
            other => {
                self.phase = other;
                false
            }
        }
    }

    /// The worker failed this cycle's job: complete from what is known
    /// without parsing. Returns `false` for another cycle or phase.
    pub fn reject_phase2(&mut self, cycle: u64, _error: &str) -> bool {
        match self.finish_phase2_unparsed_for(Some(cycle)) {
            Some(bundle) => {
                self.phase = NhcFetchPhase::Complete(bundle);
                true
            }
            None => false,
        }
    }

    /// Finish the awaiting cycle without a parse result (terminal worker,
    /// second closure). Returns the bundle and leaves the machine idle.
    pub fn finish_phase2_unparsed(&mut self) -> Option<NhcBundle> {
        self.finish_phase2_unparsed_for(None)
    }

    fn finish_phase2_unparsed_for(&mut self, only_cycle: Option<u64>) -> Option<NhcBundle> {
        match std::mem::replace(&mut self.phase, NhcFetchPhase::Idle) {
            NhcFetchPhase::AwaitingPhase2Parse {
                cycle,
                mut partial,
                pre_status,
            } if only_cycle.is_none_or(|c| c == cycle) => {
                partial.layer_state = pre_status;
                Some(partial)
            }
            other => {
                self.phase = other;
                None
            }
        }
    }

    pub fn reject_metadata(&mut self, error: String) {
        if matches!(self.phase, NhcFetchPhase::AwaitingMetadata) {
            self.phase = NhcFetchPhase::Error(error);
        }
    }

    fn poll_phase2(
        &mut self,
        net: &mut impl NetPort,
        mut pending: Vec<PendingRequest>,
        mut results: NhcBundle,
        mut gis: [Option<GisInput>; 4],
        mut kmz: Vec<(LayerSource, std::result::Result<NetBody, LayerMiss>)>,
    ) {
        let gis_slot = |layer: u32| match layer {
            7 => Some(0),
            6 => Some(1),
            5 => Some(2),
            8 => Some(3),
            _ => None,
        };
        // Poll all pending requests. Bytes move on unparsed.
        let mut still_pending = Vec::new();
        for req in pending.drain(..) {
            // Heavy layers keep the transport's own buffer; small text and
            // image products take the owned copy as before.
            if matches!(req.kind, PendingKind::Kmz(_) | PendingKind::GisLayer { .. }) {
                match net.poll_shared(&req.net_id) {
                    NetPoll::Pending | NetPoll::Missing => still_pending.push(req),
                    NetPoll::Done(Ok(body)) => match req.kind {
                        PendingKind::Kmz(source) => kmz.push((source, bounded_layer_body(body))),
                        PendingKind::GisLayer { layer } => {
                            if let Some(slot) = gis_slot(layer) {
                                gis[slot] = Some(match bounded_layer_body(body) {
                                    Ok(body) => GisInput::Raw(body),
                                    Err(miss) => GisInput::Settled(miss),
                                });
                            }
                        }
                        PendingKind::TextProduct { .. } | PendingKind::Image { .. } => {}
                    },
                    NetPoll::Done(Err(e)) => {
                        if !crate::net_port::is_http_not_found(&e) {
                            eprintln!("nhc: request {} failed: {e}", req.net_id);
                        }
                        match req.kind {
                            PendingKind::Kmz(source) => {
                                kmz.push((source, Err(LayerMiss::from_error(e))));
                            }
                            PendingKind::GisLayer { layer } => {
                                if let Some(slot) = gis_slot(layer) {
                                    gis[slot] = Some(GisInput::Settled(LayerMiss::from_error(e)));
                                }
                            }
                            PendingKind::TextProduct { .. } | PendingKind::Image { .. } => {}
                        }
                    }
                }
                continue;
            }
            match net.poll(&req.net_id) {
                NetPoll::Pending | NetPoll::Missing => still_pending.push(req),
                NetPoll::Done(Ok(r)) => match req.kind {
                    PendingKind::TextProduct {
                        storm_id,
                        title,
                        url,
                    } => {
                        let product =
                            parse_text_product(&title, &url, std::str::from_utf8(&r).unwrap_or(""));
                        if let Some(entry) = results
                            .text_products
                            .iter_mut()
                            .find(|(id, _)| *id == storm_id)
                        {
                            entry.1.push(product);
                        } else {
                            results.text_products.push((storm_id, vec![product]));
                        }
                    }
                    PendingKind::Image { storm_id, index } => {
                        if !r.is_empty()
                            && let Some(entry) = results
                                .image_products
                                .iter_mut()
                                .find(|(id, _)| *id == storm_id)
                            && index < entry.1.len()
                        {
                            entry.1[index].data = Some(r);
                        }
                    }
                    PendingKind::Kmz(_) | PendingKind::GisLayer { .. } => {}
                },
                NetPoll::Done(Err(e)) => {
                    // 404s are expected: not all products exist for every storm
                    // (Key Messages, Peak Surge and Rainfall are storm-specific).
                    if !crate::net_port::is_http_not_found(&e) {
                        eprintln!("nhc: request {} failed: {e}", req.net_id);
                    }
                }
            }
        }

        // Settle deadline. Checked after polling, so a response that landed
        // this frame is kept even when the deadline also elapsed.
        if !still_pending.is_empty() && self.deadline_passed() {
            for req in still_pending.drain(..) {
                net.cancel(&req.net_id);
                let timed_out = || LayerMiss::Failed("timed out waiting for response".into());
                match req.kind {
                    PendingKind::Kmz(source) => kmz.push((source, Err(timed_out()))),
                    PendingKind::GisLayer { layer } => {
                        if let Some(slot) = gis_slot(layer) {
                            gis[slot] = Some(GisInput::Settled(timed_out()));
                        }
                    }
                    // Optional extras: the cycle completes without them.
                    PendingKind::TextProduct { .. } | PendingKind::Image { .. } => {}
                }
            }
        }

        self.settle_or_wait(still_pending, results, gis, kmz);
    }
}

/// Request provenance of one KMZ layer, from the meta that supplied its URL.
fn kmz_source(product: NhcProduct, meta: &StormMeta, url: &str) -> LayerSource {
    let basin_wide = matches!(
        product,
        NhcProduct::WindProb34 | NhcProduct::WindProb50 | NhcProduct::WindProb64
    );
    if basin_wide {
        // One basin-wide file, requested through whichever storm lists it:
        // that storm's advisory is not the file's provenance.
        return LayerSource {
            product,
            scope: LayerScope::Basin,
            url: url.to_owned(),
            advisory: None,
            issued: None,
        };
    }
    // Only the product's own `advNum` and `issuance` count. The storm-level
    // advisory, `lastUpdate` and graphics clock describe other products.
    let stamp = match product {
        NhcProduct::EarliestArrival => &meta.earliest_arrival_stamp,
        _ => &meta.most_likely_arrival_stamp,
    };
    LayerSource {
        product,
        scope: LayerScope::Storm {
            id: meta.id.clone(),
        },
        url: url.to_owned(),
        advisory: stamp.adv_num.clone(),
        issued: stamp.issuance.clone(),
    }
}

impl Default for NhcFetchState {
    fn default() -> Self {
        Self::new()
    }
}

// ── Color helpers for overlays ───────────────────────────────────────────

/// Color for a wind probability contour based on its probability range.
/// Returns [r, g, b, a].
pub fn wind_prob_color(prob_high: u32) -> [u8; 4] {
    match prob_high {
        0..=5 => [0x4a, 0x90, 0xd9, 0x60],
        6..=10 => [0x4a, 0xd9, 0x90, 0x60],
        11..=20 => [0x90, 0xd9, 0x4a, 0x80],
        21..=30 => [0xd9, 0xc9, 0x4a, 0x90],
        31..=40 => [0xd9, 0x90, 0x4a, 0xa0],
        41..=50 => [0xd9, 0x6a, 0x4a, 0xb0],
        51..=60 => [0xd9, 0x4a, 0x4a, 0xc0],
        61..=70 => [0xc0, 0x3a, 0x3a, 0xd0],
        71..=80 => [0xa0, 0x2a, 0x2a, 0xe0],
        81..=90 => [0x80, 0x1a, 0x1a, 0xf0],
        _ => [0x60, 0x00, 0x00, 0xff],
    }
}

/// Color for a watch/warning type. Returns [r, g, b, a].
pub fn watch_warning_color(ww_type: &str) -> [u8; 4] {
    let t = ww_type.to_ascii_lowercase();
    if t.contains("warning") && t.contains("hurricane") {
        [0xff, 0x00, 0x00, 0xff] // red
    } else if t.contains("warning") && t.contains("tropical") {
        [0xff, 0x80, 0x00, 0xff] // orange
    } else if t.contains("watch") && t.contains("hurricane") {
        [0xff, 0x14, 0x93, 0xff] // pink
    } else if t.contains("watch") && t.contains("tropical") {
        [0xff, 0xd7, 0x00, 0xff] // gold
    } else {
        [0xff, 0xff, 0xff, 0x80] // white
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn build_kmz(entry_name: &str, content: &[u8]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            w.start_file(entry_name, opts).unwrap();
            std::io::Write::write_all(&mut w, content).unwrap();
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn track_identity_helpers_validate_inputs() {
        for (code, expected) in [
            ("AT", Some("AL")),
            (" al ", Some("AL")),
            ("ep", Some("EP")),
            ("CP", Some("CP")),
            ("WP", None),
            ("", None),
        ] {
            assert_eq!(canonical_basin(code), expected);
        }
        for (id, expected) in [
            ("al152026", Some(("AL", 15))),
            ("EP022026", Some(("EP", 2))),
            ("cp012026", Some(("CP", 1))),
            ("al1", None),
            ("aé152026", None),
            ("al1５2026", None),
            ("al002026", None),
            ("wp152026", None),
        ] {
            assert_eq!(storm_id_identity(id), expected);
        }
        assert!(bins_match("AT2", " at2 "));
        assert!(!bins_match("", " "));
        assert!(!bins_match("AT2", "AT3"));
        for (v, expected) in [
            (serde_json::json!(15.0), Some(15)),
            (serde_json::json!(15), Some(15)),
            (serde_json::json!("015"), Some(15)),
            (serde_json::json!(" 2 "), Some(2)),
            (serde_json::json!(0), None),
            (serde_json::json!(100), None),
            (serde_json::json!(15.5), None),
            (serde_json::json!("x"), None),
            (serde_json::json!(null), None),
        ] {
            assert_eq!(
                prop_storm_num(
                    &serde_json::json!({"properties":{"stormnum":v}}),
                    "stormnum"
                ),
                expected
            );
        }
    }

    #[test]
    fn track_identity_follows_stored_geometry_and_its_own_properties() {
        let cone = serde_json::json!({"features":[{"properties":{"stormname":"Nadine","basin":"AL","binnumber":"AT2","stormnum":15.0,"idp_filedate":1000},"geometry":{"type":"Polygon","coordinates":[[[-80,10],[-81,11],[-80,10]]]}}]});
        let mut track = serde_json::json!({"features":[{"properties":{"stormname":"Nadine","basin":"AL","binnumber":" at2 ","stormnum":15.0,"idp_filedate":2000},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}}]});
        let parsed = parse_gis_storms(Some(&cone), Some(&track), None, None);
        assert!(!parsed[0].track.is_empty());
        assert_eq!(
            parsed[0].track_identity,
            Some(GisTrackIdentity {
                basin: "AL".into(),
                storm_num: 15,
                idp_filedate_ms: Some(2000),
                bin_number: "AT2".into(),
                name: "Nadine".into(),
            })
        );
        track["features"][0]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("idp_filedate");
        let parsed = parse_gis_storms(Some(&cone), Some(&track), None, None);
        assert_eq!(parsed[0].idp_filedate_ms, Some(1000));
        assert_eq!(
            parsed[0].track_identity.as_ref().unwrap().idp_filedate_ms,
            None
        );
        track["features"][0]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("stormnum");
        assert!(
            parse_gis_storms(Some(&cone), Some(&track), None, None)[0]
                .track_identity
                .is_none()
        );
        track["features"][0]["properties"]["stormnum"] = serde_json::json!(15);
        track["features"][0]["properties"]["basin"] = serde_json::json!("WP");
        assert!(
            parse_gis_storms(Some(&cone), Some(&track), None, None)[0]
                .track_identity
                .is_none()
        );
        track["features"][0]["properties"]["basin"] = serde_json::json!("AL");
        let mut empty = track["features"][0].clone();
        empty["geometry"] = serde_json::Value::Null;
        track["features"].as_array_mut().unwrap().push(empty);
        let parsed = parse_gis_storms(Some(&cone), Some(&track), None, None);
        assert!(!parsed[0].track.is_empty());
        assert!(parsed[0].track_identity.is_some());
        assert!(
            parse_gis_storms(Some(&cone), None, None, None)[0]
                .track_identity
                .is_none()
        );
    }

    #[test]
    fn extract_kml_from_kmz_finds_the_kml_entry() {
        // No dedicated test existed before bumping zip 2.4.2 -> 9 for
        // RUSTSEC advisories; this pins the round trip against the new
        // major version's API (`ZipArchive`/`ZipWriter` unchanged in
        // shape, but `ZipFile::name()` became fallible).
        let kmz = build_kmz("34kt_wind_probs.kml", b"<kml>contents</kml>");
        let kml = extract_kml_from_kmz(&kmz).unwrap();
        assert_eq!(kml, "<kml>contents</kml>");
    }

    #[test]
    fn extract_kml_from_kmz_accepts_case_insensitive_extensions() {
        for name in ["doc.KML", "Track.Kml"] {
            let mut buf = std::io::Cursor::new(Vec::new());
            {
                let mut writer = zip::ZipWriter::new(&mut buf);
                let opts = zip::write::SimpleFileOptions::default();
                writer.start_file("notkml.txt", opts).unwrap();
                std::io::Write::write_all(&mut writer, b"ignored").unwrap();
                writer.start_file(name, opts).unwrap();
                std::io::Write::write_all(&mut writer, b"<kml>case</kml>").unwrap();
                writer.finish().unwrap();
            }
            assert_eq!(
                extract_kml_from_kmz(&buf.into_inner()).unwrap(),
                "<kml>case</kml>"
            );
        }
    }

    #[test]
    fn extract_kml_from_kmz_errors_without_a_kml_entry() {
        let kmz = build_kmz("readme.txt", b"not kml");
        assert!(extract_kml_from_kmz(&kmz).is_err());
    }

    #[test]
    fn extract_kml_from_kmz_rejects_a_kml_entry_over_the_cap() {
        // A zip entry's declared/decompressed size can't be trusted before
        // it's actually read, so the reader itself must be bounded
        // (review R2-11). A real NHC KML is well under 1 MB; this content
        // is one byte over the cap and highly compressible, so the KMZ
        // stays small while the decompressed entry doesn't.
        let oversized = vec![b'x'; (MAX_KML_BYTES + 1) as usize];
        let kmz = build_kmz("34kt_wind_probs.kml", &oversized);
        let err = extract_kml_from_kmz(&kmz).unwrap_err();
        assert!(format!("{err:#}").contains("cap"), "{err:#}");
    }

    #[test]
    fn iso_to_ddhhmm_parses_iso8601() {
        let result = iso_to_ddhhmm("2026-07-19T23:44:32.968Z").unwrap();
        assert_eq!(result, "192344");
    }

    #[test]
    fn iso_to_ddhhmm_handles_no_fractional() {
        let result = iso_to_ddhhmm("2026-07-01T06:30:00Z").unwrap();
        assert_eq!(result, "010630");
    }

    #[test]
    fn iso_to_ddhhmm_rejects_bad_input() {
        assert!(iso_to_ddhhmm("not-a-date").is_none());
        assert!(iso_to_ddhhmm("2026-07-19").is_none()); // no T
    }

    #[test]
    fn format_bin_pads_single_digit() {
        assert_eq!(format_bin("AT2"), "AT02");
        assert_eq!(format_bin("EP5"), "EP05");
        assert_eq!(format_bin("CP1"), "CP01");
    }

    #[test]
    fn format_bin_keeps_multi_digit() {
        assert_eq!(format_bin("AT12"), "AT12");
        assert_eq!(format_bin("AT02"), "AT02");
    }

    #[test]
    fn parse_prob_range_handles_dash() {
        assert_eq!(parse_prob_range("5-10"), (5, 10));
        assert_eq!(parse_prob_range("20-30"), (20, 30));
    }

    #[test]
    fn parse_prob_range_handles_lt_gt() {
        assert_eq!(parse_prob_range("<5%"), (0, 5));
        assert_eq!(parse_prob_range(">90%"), (90, 100));
    }

    #[test]
    fn parse_prob_range_handles_xml_entities() {
        assert_eq!(parse_prob_range("&lt;5%"), (0, 5));
        assert_eq!(parse_prob_range("&gt;90%"), (90, 100));
    }

    #[test]
    fn extract_pre_content_finds_pre_block() {
        let html = "<html><pre>Hello World</pre></html>";
        assert_eq!(extract_pre_content(html).unwrap(), "Hello World");
    }

    #[test]
    fn extract_pre_content_decodes_entities() {
        let html = "<pre>&amp; &lt; &gt;</pre>";
        assert_eq!(extract_pre_content(html).unwrap(), "& < >");
    }

    #[test]
    fn extract_pre_content_returns_none_without_pre() {
        assert!(extract_pre_content("<html>no pre</html>").is_none());
    }

    #[test]
    fn strip_html_removes_tags() {
        assert_eq!(strip_html("<b>Hello</b> <i>World</i>"), "Hello World");
    }

    #[test]
    fn parse_current_storms_empty() {
        let body = r#"{"activeStorms": []}"#;
        let metas = parse_current_storms(body).unwrap();
        assert!(metas.is_empty());
    }

    #[test]
    fn parse_current_storms_one_storm() {
        let body = r#"{
            "activeStorms": [{
                "id": "al022026",
                "binNumber": "AT2",
                "name": "Beryl",
                "classification": "Hurricane",
                "intensity": "100",
                "pressure": "974",
                "latitudeNumeric": 25.3,
                "longitudeNumeric": -85.2,
                "movementDir": 315,
                "movementSpeed": 12,
                "lastUpdate": "2026-07-19T23:44:32.968Z",
                "publicAdvisory": {"advNum": "12", "url": "https://nhc.noaa.gov/text/MIATCPAT2.shtml", "fileUpdateTime": "2026-07-19T23:44:32.968Z"},
                "forecastGraphics": {"advNum": "12", "url": "https://nhc.noaa.gov/graphics", "fileUpdateTime": "2026-07-19T23:44:32.968Z"}
            }]
        }"#;
        let metas = parse_current_storms(body).unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].name, "Beryl");
        assert_eq!(metas[0].intensity_kt, 100);
        assert_eq!(metas[0].pressure_mb, 974);
        assert_eq!(metas[0].graphics_issuance, "192344");
    }

    #[test]
    fn construct_image_products_returns_empty_without_issuance() {
        let meta = StormMeta {
            id: "al022026".to_string(),
            name: "Test".to_string(),
            classification: "TS".to_string(),
            intensity_kt: 50,
            pressure_mb: 1000,
            lat: 25.0,
            lon: -85.0,
            movement_dir_deg: None,
            movement_speed_kt: None,
            last_update: String::new(),
            bin_number: "AT2".to_string(),
            advisory_num: "5".to_string(),
            graphics_url: String::new(),
            graphics_issuance: String::new(),
            earliest_arrival_kmz: String::new(),
            most_likely_arrival_kmz: String::new(),
            wind_probs_34kt_kmz: String::new(),
            wind_probs_50kt_kmz: String::new(),
            wind_probs_64kt_kmz: String::new(),
            earliest_arrival_stamp: Default::default(),
            most_likely_arrival_stamp: Default::default(),
        };
        assert!(construct_image_products(&meta).is_empty());
    }

    #[test]
    fn construct_image_products_with_issuance() {
        let meta = StormMeta {
            id: "al022026".to_string(),
            name: "Test".to_string(),
            classification: "HU".to_string(),
            intensity_kt: 100,
            pressure_mb: 974,
            lat: 25.0,
            lon: -85.0,
            movement_dir_deg: None,
            movement_speed_kt: None,
            last_update: String::new(),
            bin_number: "AT2".to_string(),
            advisory_num: "12".to_string(),
            graphics_url: String::new(),
            graphics_issuance: "192344".to_string(),
            earliest_arrival_kmz: String::new(),
            most_likely_arrival_kmz: String::new(),
            wind_probs_34kt_kmz: String::new(),
            wind_probs_50kt_kmz: String::new(),
            wind_probs_64kt_kmz: String::new(),
            earliest_arrival_stamp: Default::default(),
            most_likely_arrival_stamp: Default::default(),
        };
        let products = construct_image_products(&meta);
        assert!(!products.is_empty());
        assert!(products[0].url.contains("AT02"));
        assert!(products[0].url.contains("192344"));
    }

    #[test]
    fn parse_wind_prob_kml_extracts_contours() {
        let kml = r#"<Placemark><name>5-10%</name><Polygon><outerBoundaryIs><LinearRing><coordinates>-80.0,25.0,0 -81.0,26.0,0 -80.5,27.0,0 -80.0,25.0,0</coordinates></LinearRing></outerBoundaryIs></Polygon></Placemark>"#;
        let contours = parse_wind_prob_kml(kml, 34);
        assert_eq!(contours.len(), 1);
        assert_eq!(contours[0].prob_low, 5);
        assert_eq!(contours[0].prob_high, 10);
        assert_eq!(contours[0].threshold_kt, 34);
        assert_eq!(contours[0].paths.len(), 1);
        assert_eq!(contours[0].paths[0].points.len(), 4); // 4 points (closed ring)
    }

    #[test]
    fn parse_arrival_kml_extracts_contours() {
        let kml = r#"<Placemark><name>Mon 8 AM</name><Polygon><outerBoundaryIs><LinearRing><coordinates>-80.0,25.0,0 -81.0,26.0,0 -80.5,27.0,0 -80.0,25.0,0</coordinates></LinearRing></outerBoundaryIs></Polygon></Placemark>"#;
        let contours = parse_arrival_kml(kml);
        assert_eq!(contours.len(), 1);
        assert_eq!(contours[0].label, "Mon 8 AM");
    }

    #[test]
    fn bare_coordinates_outside_geometry_are_ignored() {
        let placemark =
            r#"<Placemark><coordinates>-80.0,25.0,0 -81.0,26.0,0</coordinates></Placemark>"#;
        let rings = parse_arrival_kml(placemark);
        assert!(rings.is_empty()); // only 2 points, need >= 3
    }

    #[test]
    fn kml_namespace_geometry_and_decoding() {
        let kml = r#"<kml xmlns="http://www.opengis.net/kml/2.2" xmlns:atom="http://www.w3.org/2005/Atom" xmlns:gx="http://www.google.com/kml/ext/2.2"><Document>
        <Placemark id="x"><atom:author><atom:name>NHC</atom:name></atom:author><name><![CDATA[5-10%]]></name><MultiGeometry><LineString><coordinates>-80,25 -81,26</coordinates></LineString><Polygon><outerBoundaryIs><LinearRing><coordinates>-80,25 -81,26 -82,27 -80,25</coordinates></LinearRing></outerBoundaryIs></Polygon><gx:Track><gx:coord>1 2</gx:coord></gx:Track></MultiGeometry></Placemark>
        <Placemark><name>&lt;5%</name><LineString><coordinates>-80,25 -81,26 -82,27</coordinates></LineString></Placemark>
        <Placemark><name><![CDATA[>90%]]></name><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark></Document></kml>"#;
        let c = parse_wind_prob_kml(kml, 34);
        let checked = parse_wind_prob_kml_checked(kml, 34);
        assert!(checked.stop.is_none());
        assert_eq!(
            serde_json::to_value(&checked.items).unwrap(),
            serde_json::to_value(&c).unwrap()
        );
        assert_eq!(c.len(), 3);
        assert_eq!(
            (c[0].label.as_str(), c[0].prob_low, c[0].prob_high),
            ("5-10%", 5, 10)
        );
        assert_eq!((c[1].prob_low, c[1].prob_high), (0, 5));
        assert_eq!((c[2].prob_low, c[2].prob_high), (90, 100));
        assert!(!c[0].paths[0].closed);
        assert!(c[0].paths[1].closed);
        assert_eq!(c[0].paths[1].points.len(), 4);
        let prefixed = r#"<kml:kml xmlns:kml="http://www.opengis.net/kml/2.2"><kml:Placemark id="x"><kml:name>Tue 8 AM</kml:name><kml:LineString><kml:coordinates>-80,25 -81,26</kml:coordinates></kml:LineString></kml:Placemark></kml:kml>"#;
        assert_eq!(parse_arrival_kml(prefixed)[0].label, "Tue 8 AM");
        let description = r#"<Placemark><description><![CDATA[ <td>Wed&nbsp;8&nbsp;AM</td> ]]></description><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark>"#;
        assert_eq!(parse_arrival_kml(description)[0].label, "Wed 8 AM");
    }

    #[test]
    fn kml_invalid_geometry_and_subtrees_are_isolated() {
        let kml = r#"<kml><Placemark><name>A</name><LinearRing><coordinates>-80,25 -81,26 -82,27</coordinates></LinearRing><Placemark><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark></Placemark>
        <Placemark><name>B</name><LineString><coordinates>-80,NaN,0 -81,26</coordinates></LineString></Placemark>
        <Placemark><name>C</name><LineString><coordinates>-80,95,0 -81,26</coordinates></LineString></Placemark>
        <Placemark><name>D</name><LineString><coordinates>-80,,0 -81,26</coordinates></LineString></Placemark>
        <Placemark><name>E</name><LineString><coordinates>inf,25 -81,26</coordinates></LineString></Placemark>
        <Placemark><name>F</name><MultiGeometry><LinearRing><coordinates>-80,25 -81,26 -82,27</coordinates></LinearRing><LineString><coordinates>-80,<b>25</b> -81,26</coordinates></LineString><LinearRing><coordinates>-80,25 -81,26 -80,25</coordinates></LinearRing></MultiGeometry></Placemark></kml>"#;
        let c = parse_arrival_kml(kml);
        let checked = parse_arrival_kml_checked(kml);
        assert!(checked.stop.is_none());
        assert_eq!(
            serde_json::to_value(&checked.items).unwrap(),
            serde_json::to_value(&c).unwrap()
        );
        assert_eq!(
            c.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(),
            ["A", "F"]
        );
        assert!(c.iter().all(|c| c.paths.len() == 1));
    }

    #[test]
    fn kml_stops_at_truncation_and_doctype() {
        let pm = "<Placemark><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark>";
        let truncated = format!("<kml>{pm}{pm}<Placemark><LineString><coordinates>-80,");
        assert_eq!(parse_arrival_kml(&truncated).len(), 2);
        assert!(parse_arrival_kml(&format!("<!DOCTYPE kml><kml>{pm}</kml>")).is_empty());
    }

    #[test]
    fn checked_kml_preserves_prefix_and_reports_integrity_stops() {
        // The same inline placemark shape used by the #40 truncation fixture.
        let pm = "<Placemark><name>5-10%</name><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark>";
        let cases = [
            (format!("<kml>{pm}<Placemark>"), "xml"),
            (format!("<kml>{pm}</wrong>"), "xml"),
            (format!("<!DOCTYPE kml><kml>{pm}</kml>"), "doctype"),
            (
                format!("<kml>{pm}{}{}</kml>", "<x>".repeat(128), "</x>".repeat(128)),
                "depth",
            ),
        ];
        for (kml, kind) in cases {
            let arrival = parse_arrival_kml_checked(&kml);
            let wind = parse_wind_prob_kml_checked(&kml, 34);
            assert!(matches!(
                (&arrival.stop, &wind.stop, kind),
                (Some(KmlStop::Xml(_)), Some(KmlStop::Xml(_)), "xml")
                    | (Some(KmlStop::Doctype), Some(KmlStop::Doctype), "doctype")
                    | (Some(KmlStop::Depth), Some(KmlStop::Depth), "depth")
            ));
            assert_eq!(
                serde_json::to_value(&arrival.items).unwrap(),
                serde_json::to_value(parse_arrival_kml(&kml)).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&wind.items).unwrap(),
                serde_json::to_value(parse_wind_prob_kml(&kml, 34)).unwrap()
            );
            assert_eq!(arrival.items.len(), usize::from(kind != "doctype"));
        }
        for kml in ["<kml/>", "<kml><Document/></kml>"] {
            let arrival = parse_arrival_kml_checked(kml);
            let wind = parse_wind_prob_kml_checked(kml, 34);
            assert!(arrival.stop.is_none() && arrival.items.is_empty());
            assert!(wind.stop.is_none() && wind.items.is_empty());
        }
        let valid = format!("<kml>{pm}</kml>");
        assert_eq!(
            serde_json::to_value(parse_arrival_kml_checked(&valid).items).unwrap(),
            serde_json::to_value(parse_arrival_kml(&valid)).unwrap()
        );
        assert_eq!(
            serde_json::to_value(parse_wind_prob_kml_checked(&valid, 50).items).unwrap(),
            serde_json::to_value(parse_wind_prob_kml(&valid, 50)).unwrap()
        );
    }

    #[test]
    fn gis_feature_collection_requires_valid_top_level_shape() {
        for body in [
            "null",
            "[]",
            "{}",
            r#"{"error":{"code":400}}"#,
            r#"{"type":"FeatureCollection","features":null}"#,
            r#"{"type":"Feature","features":[]}"#,
            r#"{"type":"FeatureCollection","features":[],"error":null}"#,
        ] {
            assert!(
                gis_feature_collection(parse_gis_layer(body).unwrap()).is_err(),
                "{body}"
            );
        }
        let valid = parse_gis_layer(r#"{"type":"FeatureCollection","features":[]}"#).unwrap();
        assert_eq!(gis_feature_collection(valid.clone()).unwrap(), valid);
    }

    #[test]
    fn kml_depth_limit_stops_inside_ignored_foreign_subtree() {
        let placemark = |label| {
            format!(
                "<Placemark><name>{label}</name><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark>"
            )
        };
        let early = placemark("early");
        let later = placemark("later");
        let document = |depth: usize| {
            format!(
                "<kml xmlns:foreign=\"urn:foreign\">{early}{}{}{}</kml>",
                "<foreign:x>".repeat(depth),
                "</foreign:x>".repeat(depth),
                later
            )
        };
        let labels = |kml: &str| {
            parse_arrival_kml(kml)
                .into_iter()
                .map(|contour| contour.label)
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&document(1)), ["early", "later"]);
        assert_eq!(labels(&document(130)), ["early"]);
    }

    #[test]
    fn watch_warning_color_maps_types() {
        assert_eq!(
            watch_warning_color("HURRICANE WARNING"),
            [0xff, 0x00, 0x00, 0xff]
        );
        assert_eq!(
            watch_warning_color("TROPICAL STORM WARNING"),
            [0xff, 0x80, 0x00, 0xff]
        );
        assert_eq!(
            watch_warning_color("HURRICANE WATCH"),
            [0xff, 0x14, 0x93, 0xff]
        );
        assert_eq!(
            watch_warning_color("TROPICAL STORM WATCH"),
            [0xff, 0xd7, 0x00, 0xff]
        );
    }

    #[test]
    fn wind_prob_color_increases_with_probability() {
        let low = wind_prob_color(5);
        let high = wind_prob_color(90);
        // Higher probability should have more red/opacity
        assert!(high[0] >= low[0]); // red component
        assert!(high[3] >= low[3]); // alpha
    }

    #[test]
    fn parse_gis_storms_from_layers() {
        let cone_json: Value = serde_json::from_str(r#"{
            "features": [{
                "properties": {"stormname": "Beryl", "stormtype": "HU", "basin": "AT", "advisnum": "12", "advdate": "2026-07-19"},
                "geometry": {"type": "Polygon", "coordinates": [[[-80.0, 25.0], [-81.0, 26.0], [-80.5, 27.0], [-80.0, 25.0]]]}
            }]
        }"#).unwrap();
        let storms = parse_gis_storms(Some(&cone_json), None, None, None);
        assert_eq!(storms.len(), 1);
        assert_eq!(storms[0].name, "Beryl");
        assert_eq!(storms[0].cone.len(), 1);
    }

    #[test]
    fn text_product_urls_for_at_basin() {
        let meta = StormMeta {
            id: "al022026".to_string(),
            name: "Test".to_string(),
            classification: "TS".to_string(),
            intensity_kt: 50,
            pressure_mb: 1000,
            lat: 25.0,
            lon: -85.0,
            movement_dir_deg: None,
            movement_speed_kt: None,
            last_update: String::new(),
            bin_number: "AT2".to_string(),
            advisory_num: "5".to_string(),
            graphics_url: String::new(),
            graphics_issuance: String::new(),
            earliest_arrival_kmz: String::new(),
            most_likely_arrival_kmz: String::new(),
            wind_probs_34kt_kmz: String::new(),
            wind_probs_50kt_kmz: String::new(),
            wind_probs_64kt_kmz: String::new(),
            earliest_arrival_stamp: Default::default(),
            most_likely_arrival_stamp: Default::default(),
        };
        let urls = text_product_urls(&meta);
        assert_eq!(urls.len(), 3);
        assert!(urls[0].1.contains("MIATCPAT2"));
        assert!(urls[1].1.contains("MIATCDAT2"));
        assert!(urls[2].1.contains("MIATCMAT2"));
    }

    #[test]
    fn text_product_urls_unknown_basin_returns_empty() {
        let meta = StormMeta {
            id: "xx012026".to_string(),
            name: "Test".to_string(),
            classification: "TS".to_string(),
            intensity_kt: 50,
            pressure_mb: 1000,
            lat: 25.0,
            lon: -85.0,
            movement_dir_deg: None,
            movement_speed_kt: None,
            last_update: String::new(),
            bin_number: "XX1".to_string(),
            advisory_num: "5".to_string(),
            graphics_url: String::new(),
            graphics_issuance: String::new(),
            earliest_arrival_kmz: String::new(),
            most_likely_arrival_kmz: String::new(),
            wind_probs_34kt_kmz: String::new(),
            wind_probs_50kt_kmz: String::new(),
            wind_probs_64kt_kmz: String::new(),
            earliest_arrival_stamp: Default::default(),
            most_likely_arrival_stamp: Default::default(),
        };
        assert!(text_product_urls(&meta).is_empty());
    }

    #[test]
    fn parse_text_product_extracts_pre_content() {
        let body = "<html><body><pre>WINDS 100 KT\nPRESSURE 974 MB</pre></body></html>";
        let product = parse_text_product("Public Advisory", "https://example.com", body);
        assert_eq!(product.title, "Public Advisory");
        assert!(product.content.contains("WINDS 100 KT"));
    }

    #[test]
    fn nhc_fetch_state_starts_idle() {
        let state = NhcFetchState::new();
        assert!(!state.is_fetching());
    }

    #[test]
    fn metadata_handoff_is_not_a_terminal_fetch_result() {
        let metadata = NhcPoll::Metadata(NhcMetadataBodies {
            storms: String::new(),
            gis_cone: GisPhase1::NotSettled,
            gis_track: GisPhase1::NotSettled,
            gis_points: GisPhase1::NotSettled,
            gis_ww: GisPhase1::NotSettled,
        });
        assert!(!metadata.is_terminal());
        assert!(NhcPoll::Complete(NhcBundle::default()).is_terminal());
    }

    #[test]
    fn parse_arrival_kml_without_name_element() {
        // NHC arrival time KML uses <description> instead of <name> for labels
        let kml = r#"<Placemark>
    <Snippet maxLines="0">empty</Snippet>
    <styleUrl>#toa_line</styleUrl>
    <description><![CDATA[<table><tr><td>Mon 2 pm</td></tr></table>]]></description>
    <LineString><coordinates>-85.4,27.0,0.0 -85.5,27.1,0.0 -85.6,27.2,0.0 -85.4,27.0,0.0</coordinates></LineString>
</Placemark>"#;
        let contours = parse_arrival_kml(kml);
        assert_eq!(contours.len(), 1);
        assert!(!contours[0].paths.is_empty());
        // Label extracted from description HTML
        assert_eq!(contours[0].label, "Mon 2 pm");
    }

    #[test]
    fn parse_arrival_kml_no_name_no_description() {
        // Placemark with only coordinates — should still produce a contour
        let kml = r#"<Placemark>
    <LineString><coordinates>-85.4,27.0,0.0 -85.5,27.1,0.0 -85.6,27.2,0.0 -85.4,27.0,0.0</coordinates></LineString>
</Placemark>"#;
        let contours = parse_arrival_kml(kml);
        assert_eq!(contours.len(), 1);
        assert!(contours[0].label.is_empty());
        assert!(!contours[0].paths.is_empty());
    }

    #[test]
    fn parse_gis_storms_matches_points_by_storm_type_prefix() {
        // Points layer uses "Tropical Storm Fausto" but cone uses "Fausto"
        let cone_json: Value = serde_json::from_str(r#"{
            "features": [{
                "properties": {"stormname": "Fausto", "stormtype": "TS", "basin": "EP", "stormnum": 3, "advisnum": "7", "advdate": "2026-07-20"},
                "geometry": {"type": "Polygon", "coordinates": [[[-80.0, 25.0], [-81.0, 26.0], [-80.5, 27.0], [-80.0, 25.0]]]}
            }]
        }"#).unwrap();
        let points_json: Value = serde_json::from_str(
            r#"{
            "features": [{
                "properties": {"stormname": "Tropical Storm Fausto", "basin": "EP", "datelbl": "8:00 AM Mon"},
                "geometry": {"type": "Point", "coordinates": [-116.4, 13.5]}
            }]
        }"#,
        )
        .unwrap();
        let storms = parse_gis_storms(Some(&cone_json), None, Some(&points_json), None);
        assert_eq!(storms.len(), 1);
        assert_eq!(storms[0].points.len(), 1);
        assert_eq!(storms[0].points[0].2, "8:00 AM Mon");
    }

    #[test]
    fn parse_gis_storms_merges_track_by_bin_number_not_name_substring() {
        // Review N2: "Four" is a substring of "Fourteen-E", so the old
        // name-substring merge (`find(|s| name.contains(&s.name))`) could
        // attach Fourteen-E's track to Four's entry instead, since Four's
        // cone entry comes first and matches the substring test too. With
        // binnumber present on both sides, the track must land on the
        // storm it actually belongs to.
        let cone_json: Value = serde_json::from_str(
            r#"{
            "features": [
                {
                    "properties": {"stormname": "Four", "stormtype": "TD", "basin": "AT", "binnumber": "AT4", "advisnum": "1", "advdate": "2026-08-01"},
                    "geometry": {"type": "Polygon", "coordinates": [[[-80.0, 25.0], [-81.0, 26.0], [-80.5, 27.0], [-80.0, 25.0]]]}
                },
                {
                    "properties": {"stormname": "Fourteen-E", "stormtype": "HU", "basin": "EP", "stormnum": 14, "binnumber": "EP3", "advisnum": "9", "advdate": "2026-08-01"},
                    "geometry": {"type": "Polygon", "coordinates": [[[-120.0, 15.0], [-121.0, 16.0], [-120.5, 17.0], [-120.0, 15.0]]]}
                }
            ]
        }"#,
        )
        .unwrap();
        let track_json: Value = serde_json::from_str(
            r#"{
            "features": [{
                "properties": {"stormname": "Fourteen-E", "binnumber": "EP3"},
                "geometry": {"type": "LineString", "coordinates": [[-120.0, 15.0], [-121.0, 16.0]]}
            }]
        }"#,
        )
        .unwrap();
        let storms = parse_gis_storms(Some(&cone_json), Some(&track_json), None, None);
        let four = storms.iter().find(|s| s.name == "Four").unwrap();
        let fourteen_e = storms.iter().find(|s| s.name == "Fourteen-E").unwrap();
        assert!(
            four.track.is_empty(),
            "Four must not inherit Fourteen-E's track"
        );
        assert_eq!(fourteen_e.track, vec![vec![(15.0, -120.0), (16.0, -121.0)]]);
    }

    #[test]
    fn parse_gis_storms_merges_track_by_bin_number_across_a_td_to_named_storm_rename() {
        // Review N3: MapServer can lag CurrentStorms through a rename (a
        // depression upgraded and named while the track layer still used
        // the old TD-style stormname, or vice versa). An exact name match
        // would miss this entirely; the bin number doesn't change.
        let cone_json: Value = serde_json::from_str(
            r#"{
            "features": [{
                "properties": {"stormname": "TD Fifteen", "stormtype": "TD", "basin": "AT", "stormnum": 15, "binnumber": "AT3", "advisnum": "2", "advdate": "2026-08-02"},
                "geometry": {"type": "Polygon", "coordinates": [[[-80.0, 25.0], [-81.0, 26.0], [-80.5, 27.0], [-80.0, 25.0]]]}
            }]
        }"#,
        )
        .unwrap();
        let track_json: Value = serde_json::from_str(
            r#"{
            "features": [{
                "properties": {"stormname": "Nadine", "binnumber": "AT3"},
                "geometry": {"type": "LineString", "coordinates": [[-80.0, 25.0], [-81.0, 26.0]]}
            }]
        }"#,
        )
        .unwrap();
        let storms = parse_gis_storms(Some(&cone_json), Some(&track_json), None, None);
        assert_eq!(storms.len(), 1);
        assert!(
            !storms[0].track.is_empty(),
            "bin number must still merge the track across the rename"
        );
    }
    #[test]
    fn parse_gis_storms_rejects_an_unmatched_bin_instead_of_falling_back_to_substring() {
        // Review R2-2: "Six" is a substring of "Sixteen-E". The old rule
        // fell back to substring matching whenever a non-empty bin found
        // no match, so a track feature carrying a bin for a storm the
        // cone layer hasn't caught up to yet (NHC's 4 layers update
        // independently) could still attach to a different, unrelated
        // storm. With both sides carrying a bin, an unmatched bin must
        // return None, not fall through.
        let cone_json: Value = serde_json::from_str(
            r#"{
            "features": [{
                "properties": {"stormname": "Six", "stormtype": "TD", "basin": "AT", "binnumber": "AT2", "advisnum": "1", "advdate": "2026-08-01"},
                "geometry": {"type": "Polygon", "coordinates": [[[-80.0, 25.0], [-81.0, 26.0], [-80.5, 27.0], [-80.0, 25.0]]]}
            }]
        }"#,
        )
        .unwrap();
        let track_json: Value = serde_json::from_str(
            r#"{
            "features": [{
                "properties": {"stormname": "Sixteen-E", "binnumber": "EP3"},
                "geometry": {"type": "LineString", "coordinates": [[-120.0, 15.0], [-121.0, 16.0]]}
            }]
        }"#,
        )
        .unwrap();
        let storms = parse_gis_storms(Some(&cone_json), Some(&track_json), None, None);
        assert_eq!(storms.len(), 2);
        let six = storms.iter().find(|s| s.bin_number == "AT2").unwrap();
        let sixteen_e = storms.iter().find(|s| s.bin_number == "EP3").unwrap();
        assert!(
            six.track.is_empty(),
            "Six must not inherit Sixteen-E's track just because its bin went unmatched"
        );
        assert_eq!(sixteen_e.track, vec![vec![(15.0, -120.0), (16.0, -121.0)]]);
    }

    #[test]
    fn parse_gis_storms_merges_points_by_bin_number_not_name_substring() {
        // Review R2-2: a bin-merge test for the points layer specifically
        // — neither this nor the watches layer had one, so reverting the
        // bin-number change for either failed nothing.
        let cone_json: Value = serde_json::from_str(
            r#"{
            "features": [
                {
                    "properties": {"stormname": "Six", "stormtype": "TD", "basin": "AT", "binnumber": "AT2", "advisnum": "1", "advdate": "2026-08-01"},
                    "geometry": {"type": "Polygon", "coordinates": [[[-80.0, 25.0], [-81.0, 26.0], [-80.5, 27.0], [-80.0, 25.0]]]}
                },
                {
                    "properties": {"stormname": "Sixteen-E", "stormtype": "HU", "basin": "EP", "stormnum": 16, "binnumber": "EP3", "advisnum": "9", "advdate": "2026-08-01"},
                    "geometry": {"type": "Polygon", "coordinates": [[[-120.0, 15.0], [-121.0, 16.0], [-120.5, 17.0], [-120.0, 15.0]]]}
                }
            ]
        }"#,
        )
        .unwrap();
        let points_json: Value = serde_json::from_str(
            r#"{
            "features": [{
                "properties": {"stormname": "Hurricane Sixteen-E", "binnumber": "EP3", "datelbl": "8:00 AM Mon"},
                "geometry": {"type": "Point", "coordinates": [-116.4, 13.5]}
            }]
        }"#,
        )
        .unwrap();
        let storms = parse_gis_storms(Some(&cone_json), None, Some(&points_json), None);
        let six = storms.iter().find(|s| s.name == "Six").unwrap();
        let sixteen_e = storms.iter().find(|s| s.name == "Sixteen-E").unwrap();
        assert!(six.points.is_empty(), "Six must not inherit the point");
        assert_eq!(
            sixteen_e.points,
            vec![(13.5, -116.4, "8:00 AM Mon".to_string())]
        );
    }

    #[test]
    fn parse_gis_storms_merges_watches_by_bin_number_not_name_substring() {
        // Review R2-2: a bin-merge test for the watches/warnings layer.
        let cone_json: Value = serde_json::from_str(
            r#"{
            "features": [
                {
                    "properties": {"stormname": "Six", "stormtype": "TD", "basin": "AT", "binnumber": "AT2", "advisnum": "1", "advdate": "2026-08-01"},
                    "geometry": {"type": "Polygon", "coordinates": [[[-80.0, 25.0], [-81.0, 26.0], [-80.5, 27.0], [-80.0, 25.0]]]}
                },
                {
                    "properties": {"stormname": "Sixteen-E", "stormtype": "HU", "basin": "EP", "stormnum": 16, "binnumber": "EP3", "advisnum": "9", "advdate": "2026-08-01"},
                    "geometry": {"type": "Polygon", "coordinates": [[[-120.0, 15.0], [-121.0, 16.0], [-120.5, 17.0], [-120.0, 15.0]]]}
                }
            ]
        }"#,
        )
        .unwrap();
        let ww_json: Value = serde_json::from_str(
            r#"{
            "features": [{
                "properties": {"stormname": "Hurricane Sixteen-E", "binnumber": "EP3", "tcww": "HW"},
                "geometry": {"type": "LineString", "coordinates": [[-120.0, 15.0], [-121.0, 16.0]]}
            }]
        }"#,
        )
        .unwrap();
        let storms = parse_gis_storms(Some(&cone_json), None, None, Some(&ww_json));
        let six = storms.iter().find(|s| s.name == "Six").unwrap();
        let sixteen_e = storms.iter().find(|s| s.name == "Sixteen-E").unwrap();
        assert!(
            six.watches_warnings.is_empty(),
            "Six must not inherit the watch/warning"
        );
        assert_eq!(
            sixteen_e.watches_warnings,
            vec![(vec![(15.0, -120.0), (16.0, -121.0)], "HW".to_string())]
        );
    }
    fn unmatched_bin_storm() -> StormGis {
        let cone = serde_json::json!({"features":[{"properties":{"stormname":"Six","stormtype":"TD","basin":"AT","binnumber":"AT2"},"geometry":{"type":"Polygon","coordinates":[[[-80.0,25.0],[-81.0,26.0],[-80.0,25.0]]]}}]});
        let points = serde_json::json!({"features":[{"properties":{"stormname":"Hurricane Sixteen-E","binnumber":"EP3","datelbl":"test"},"geometry":{"type":"Point","coordinates":[-116.4,13.5]}}]});
        let watches = serde_json::json!({"features":[{"properties":{"stormname":"Hurricane Sixteen-E","binnumber":"EP3","tcww":"HW"},"geometry":{"type":"LineString","coordinates":[[-120.0,15.0],[-121.0,16.0]]}}]});
        let storms = parse_gis_storms(Some(&cone), None, Some(&points), Some(&watches));
        assert_eq!(storms.len(), 2);
        let other = storms.iter().find(|s| s.bin_number == "EP3").unwrap();
        assert_eq!(other.points, vec![(13.5, -116.4, "test".to_string())]);
        assert_eq!(
            other.watches_warnings,
            vec![(vec![(15.0, -120.0), (16.0, -121.0)], "HW".to_string())]
        );
        storms.into_iter().find(|s| s.bin_number == "AT2").unwrap()
    }

    #[test]
    fn unmatched_bin_does_not_attach_points_by_name() {
        assert!(unmatched_bin_storm().points.is_empty());
    }

    #[test]
    fn unmatched_bin_does_not_attach_watches_by_name() {
        assert!(unmatched_bin_storm().watches_warnings.is_empty());
    }
    #[test]
    fn cone_less_tracks_and_ambiguous_weak_records_are_order_independent() {
        let mut tracks = serde_json::json!({"features":[
            {"properties":{"stormname":"Kirk","basin":"AL","stormnum":12,"binnumber":"AT2","idp_filedate":10},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}},
            {"properties":{"stormname":"Nadine","basin":"AL","stormnum":15,"binnumber":"AT2","idp_filedate":10},"geometry":{"type":"LineString","coordinates":[[-70,10],[-71,11]]}}
        ]});
        let points = serde_json::json!({"features":[{"properties":{"stormname":"Nadine","binnumber":"AT2"},"geometry":{"type":"Point","coordinates":[-70,10]}}]});
        let cones = serde_json::json!({"features":[
            {"properties":{"stormname":"Kirk","basin":"AL","stormnum":12,"binnumber":"AT2"},"geometry":{"type":"Polygon","coordinates":[[[-80,10],[-81,11],[-80,10]]]}},
            {"properties":{"stormname":"Nadine","basin":"AL","stormnum":15,"binnumber":"AT2"},"geometry":{"type":"Polygon","coordinates":[[[-70,10],[-71,11],[-70,10]]]}}
        ]});
        let first = parse_gis_storms(Some(&cones), Some(&tracks), Some(&points), None);
        tracks["features"].as_array_mut().unwrap().reverse();
        let reversed = parse_gis_storms(Some(&cones), Some(&tracks), Some(&points), None);
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&reversed).unwrap()
        );
        assert_eq!(first.len(), 2);
        assert!(
            first
                .iter()
                .all(|s| !s.cone.is_empty() && !s.track.is_empty() && s.points.is_empty())
        );
        assert_eq!(first[0].track_identity.as_ref().unwrap().storm_num, 12);
        assert_eq!(first[1].track_identity.as_ref().unwrap().storm_num, 15);
    }

    #[test]
    fn invalid_tracks_do_not_bridge_or_compete_with_valid_tracks() {
        let mut tracks = serde_json::json!({"features":[
            {"properties":{"stormname":"Nadine","basin":"AL","stormnum":15,"binnumber":"AT2"},"geometry":{"type":"LineString","coordinates":[[-80,10],[null,11],[-82,12]]}},
            {"properties":{"stormname":"Nadine","basin":"AL","stormnum":15,"binnumber":"AT2"},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}}
        ]});
        let first = parse_gis_storms(None, Some(&tracks), None, None);
        tracks["features"].as_array_mut().unwrap().reverse();
        let reversed = parse_gis_storms(None, Some(&tracks), None, None);
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&reversed).unwrap()
        );
        assert_eq!(first[0].track[0], vec![(10.0, -80.0), (11.0, -81.0)]);
    }
    #[test]
    fn cone_positions_are_strict_and_valid_sibling_polygons_survive() {
        let mut cone = serde_json::json!({"features":[{"properties":{"binnumber":"AT2"},"geometry":{"type":"MultiPolygon","coordinates":[[[[-80,10],[-81,11],[-82,10],[-80,10]]],[[[-70,10],[0,95],[-71,11],[-70,10]]]]}}]});
        let parsed = parse_gis_storms(Some(&cone), None, None, None);
        assert_eq!(
            parsed[0].cone,
            vec![vec![
                (10.0, -80.0),
                (11.0, -81.0),
                (10.0, -82.0),
                (10.0, -80.0)
            ]]
        );
        cone["features"][0]["geometry"]["type"] = serde_json::json!("Polygon");
        cone["features"][0]["geometry"]["coordinates"] =
            serde_json::json!([[[-70, 10], [null, 11], [-71, 11], [-70, 10]]]);
        assert!(parse_gis_storms(Some(&cone), None, None, None).is_empty());
    }

    #[test]
    fn tied_tracks_normalize_only_bin_text() {
        let mut tracks = serde_json::json!({"features":[
            {"properties":{"stormname":"Jerry","basin":"AL","stormnum":9,"binnumber":"AT3","idp_filedate":100},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}},
            {"properties":{"stormname":"Jerry","basin":"AL","stormnum":9,"binnumber":" at3 ","idp_filedate":100},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}}
        ]});
        let first =
            serde_json::to_value(parse_gis_storms(None, Some(&tracks), None, None)).unwrap();
        for _ in 0..2 {
            let parsed = parse_gis_storms(None, Some(&tracks), None, None);
            assert_eq!(serde_json::to_value(&parsed).unwrap(), first);
            assert_eq!(parsed[0].track, vec![vec![(10.0, -80.0), (11.0, -81.0)]]);
            assert_eq!(parsed[0].track_identity.as_ref().unwrap().storm_num, 9);
            assert_eq!(parsed[0].track_identity.as_ref().unwrap().bin_number, "AT3");
            tracks["features"].as_array_mut().unwrap().reverse();
        }
        tracks["features"][1]["geometry"]["coordinates"][1] = serde_json::json!([-82, 12]);
        assert!(
            parse_gis_storms(None, Some(&tracks), None, None)[0]
                .track
                .is_empty()
        );
    }

    #[test]
    fn weak_bin_join_rejects_name_owned_by_another_verified_storm() {
        let mut cones = serde_json::json!({"features":[
            {"properties":{"stormname":"Kirk","basin":"AL","stormnum":12,"binnumber":"AT2"},"geometry":{"type":"Polygon","coordinates":[[[-80,10],[-81,11],[-80,10]]]}},
            {"properties":{"stormname":"Nadine","basin":"AL","stormnum":15,"binnumber":"AT3"},"geometry":{"type":"Polygon","coordinates":[[[-70,10],[-71,11],[-70,10]]]}}
        ]});
        let points = serde_json::json!({"features":[{"properties":{"stormname":"Tropical Storm Nadine","binnumber":"AT2"},"geometry":{"type":"Point","coordinates":[-80,10]}}]});
        let parsed = parse_gis_storms(Some(&cones), None, Some(&points), None);
        assert!(parsed.iter().all(|storm| storm.points.is_empty()));
        cones["features"].as_array_mut().unwrap().pop();
        let parsed = parse_gis_storms(Some(&cones), None, Some(&points), None);
        assert_eq!(parsed[0].points, vec![(10.0, -80.0, String::new())]);
    }
    #[test]
    fn weak_evidence_and_conflicting_tracks_are_not_joined() {
        let cone = serde_json::json!({"features":[{"properties":{"stormname":"Nadine","basin":"AL","stormnum":15,"binnumber":"AT2"},"geometry":{"type":"Polygon","coordinates":[[[-80,10],[-81,11],[-80,10]]]}}]});
        let mut points = serde_json::json!({"features":[{"properties":{"stormname":"Nadine","basin":"EP","binnumber":"AT2"},"geometry":{"type":"Point","coordinates":[-80,10]}}]});
        let parsed = parse_gis_storms(Some(&cone), None, Some(&points), None);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].points.is_empty());
        points["features"][0]["properties"]["basin"] = serde_json::json!("AL");
        assert_eq!(
            parse_gis_storms(Some(&cone), None, Some(&points), None)[0]
                .points
                .len(),
            1
        );
        let tracks = serde_json::json!({"features":[
            {"properties":{"stormname":"Nadine","basin":"AL","stormnum":15,"binnumber":"AT2","idp_filedate":10},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}},
            {"properties":{"stormname":"Nadine","basin":"AL","stormnum":15,"binnumber":"AT2","idp_filedate":10},"geometry":{"type":"LineString","coordinates":[[-81,11],[-80,10]]}}
        ]});
        let parsed = parse_gis_storms(Some(&cone), Some(&tracks), None, None);
        assert!(parsed[0].track.is_empty());
        assert!(parsed[0].track_identity.is_none());
    }
    #[test]
    fn validates_coordinate_range_and_keeps_only_valid_watch_paths() {
        for coordinates in [serde_json::json!([-180, -90]), serde_json::json!([180, 90])] {
            assert!(parse_position(&coordinates).is_some());
        }
        for coordinates in [
            serde_json::json!([-180.01, 0]),
            serde_json::json!([180.01, 0]),
            serde_json::json!([0, -90.01]),
            serde_json::json!([0, 90.01]),
            serde_json::json!([null, 0]),
        ] {
            assert!(parse_position(&coordinates).is_none());
        }
        let watches = serde_json::json!({"features":[{"properties":{"stormname":"Nine","binnumber":"AT9","tcww":"HW"},"geometry":{"type":"MultiLineString","coordinates":[[[-80,10],[-81,11]],[[-80,10],[0,95]]]}}]});
        let parsed = parse_gis_storms(None, None, None, Some(&watches));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].watches_warnings.len(), 1);
        let mut track = watches.clone();
        track["features"][0]["geometry"]["type"] = serde_json::json!("MultiLineString");
        assert!(parse_gis_storms(None, Some(&track), None, None).is_empty());
    }
    #[test]
    fn weak_groups_do_not_learn_keys_and_conflicted_bins_reject_claimants() {
        let mut points = serde_json::json!({"features":[
            {"properties":{"stormname":"Nine","binnumber":"AT9"},"geometry":{"type":"Point","coordinates":[-80,10]}},
            {"properties":{"stormname":"Tropical Storm Nine"},"geometry":{"type":"Point","coordinates":[-81,11]}},
            {"properties":{"stormname":"Nine","binnumber":"AT9","basin":"AL"},"geometry":{"type":"Point","coordinates":[-82,12]}}
        ]});
        let first = parse_gis_storms(None, None, Some(&points), None);
        points["features"].as_array_mut().unwrap().reverse();
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(parse_gis_storms(None, None, Some(&points), None)).unwrap()
        );
        assert_eq!(first.len(), 3);
        let cones = serde_json::json!({"features":[
            {"properties":{"stormname":"Nine","basin":"AL","stormnum":9,"binnumber":"AT9"},"geometry":{"type":"Polygon","coordinates":[[[-80,10],[-81,11],[-80,10]]]}},
            {"properties":{"stormname":"Nine","basin":"AL","stormnum":9,"binnumber":"AT1"},"geometry":{"type":"Polygon","coordinates":[[[-80,10],[-81,11],[-80,10]]]}}
        ]});
        points["features"].as_array_mut().unwrap().retain(|f| {
            f["properties"]["binnumber"] == "AT9" && f["properties"].get("basin").is_none()
        });
        let parsed = parse_gis_storms(Some(&cones), None, Some(&points), None);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].bin_number.is_empty() && parsed[0].points.is_empty());
    }
    #[test]
    fn storm_name_keys_strip_only_recognized_prefixes() {
        for prefix in [
            "Hurricane",
            "Tropical Storm",
            "Tropical Depression",
            "Subtropical Storm",
            "Subtropical Depression",
            "Post-Tropical Cyclone",
            "Potential Tropical Cyclone",
        ] {
            assert_eq!(
                gis_name_key(&format!("{prefix} Fausto")),
                gis_name_key("Fausto")
            );
        }
        assert_ne!(gis_name_key("Sixteen-E"), gis_name_key("Six"));
        assert_ne!(gis_name_key("Super Fausto"), gis_name_key("Fausto"));
    }
    #[test]
    fn partial_layers_preserve_storms_and_healthy_output() {
        let cone = serde_json::json!({"features":[{"properties":{"stormname":"Jerry","stormtype":"TS","basin":"AL","stormnum":9,"binnumber":"AT3","advisnum":"4","advdate":"today","idp_filedate":100},"geometry":{"type":"Polygon","coordinates":[[[-80,10],[-81,11],[-80,10]]]}}]});
        let track = serde_json::json!({"features":[{"properties":{"stormname":"Jerry","basin":"AL","stormnum":9,"binnumber":"AT3","idp_filedate":100},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}}]});
        let points = serde_json::json!({"features":[{"properties":{"stormname":"Jerry","binnumber":"AT3","datelbl":"now"},"geometry":{"type":"Point","coordinates":[-80,10]}}]});
        let watches = serde_json::json!({"features":[{"properties":{"stormname":"Jerry","binnumber":"AT3","tcww":"HW"},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}}]});
        let healthy = parse_gis_storms(Some(&cone), Some(&track), Some(&points), Some(&watches));
        assert_eq!(
            serde_json::to_value(&healthy).unwrap(),
            serde_json::json!([{
                "name":"Jerry","storm_type":"TS","basin":"AL","bin_number":"AT3","advisory_num":"4","advisory_date":"today","idp_filedate_ms":100,
                "track_identity":{"basin":"AL","storm_num":9,"idp_filedate_ms":100,"bin_number":"AT3","name":"Jerry"},
                "cone":[[[10.0,-80.0],[11.0,-81.0],[10.0,-80.0]]],"track":[[[10.0,-80.0],[11.0,-81.0]]],"points":[[10.0,-80.0,"now"]],"watches_warnings":[[[[10.0,-80.0],[11.0,-81.0]],"HW"]]
            }])
        );
        let empty = serde_json::json!({"features":[]});
        for c in [None, Some(&empty)] {
            let parsed = parse_gis_storms(c, Some(&track), Some(&points), Some(&watches));
            assert_eq!(parsed.len(), 1);
            assert!(parsed[0].cone.is_empty());
            assert_eq!(parsed[0].track, healthy[0].track);
            assert_eq!(parsed[0].points, healthy[0].points);
            assert_eq!(parsed[0].watches_warnings, healthy[0].watches_warnings);
        }
        let mut other_track = track.clone();
        other_track["features"][0]["properties"]["stormname"] = serde_json::json!("Kirk");
        other_track["features"][0]["properties"]["stormnum"] = serde_json::json!(12);
        other_track["features"][0]["properties"]["binnumber"] = serde_json::json!("AT2");
        other_track["features"][0]["geometry"]["coordinates"] =
            serde_json::json!([[-70, 20], [-71, 21]]);
        let mut other_points = points.clone();
        other_points["features"][0]["properties"]["stormname"] = serde_json::json!("Kirk");
        other_points["features"][0]["properties"]["binnumber"] = serde_json::json!("AT2");
        other_points["features"][0]["properties"]["basin"] = serde_json::json!("AL");
        other_points["features"][0]["properties"]["stormnum"] = serde_json::json!(12);
        other_points["features"][0]["geometry"]["coordinates"] = serde_json::json!([-70, 20]);
        let parsed = parse_gis_storms(Some(&cone), Some(&other_track), Some(&other_points), None);
        assert_eq!(parsed.len(), 2);
        assert!(
            !parsed
                .iter()
                .find(|s| s.name == "Jerry")
                .unwrap()
                .cone
                .is_empty()
        );
        let other = parsed.iter().find(|s| s.name == "Kirk").unwrap();
        assert!(other.cone.is_empty());
        assert_eq!(other.track, vec![vec![(20.0, -70.0), (21.0, -71.0)]]);
        assert_eq!(other.points, vec![(20.0, -70.0, "now".to_string())]);
    }

    #[test]
    fn tied_track_copies_with_missing_identity_conflict() {
        let mut tracks = serde_json::json!({"features":[
            {"properties":{"stormname":"Jerry","basin":"AL","stormnum":9,"binnumber":"AT3","idp_filedate":100},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}},
            {"properties":{"stormname":"Jerry","basin":"AL","binnumber":"AT3","idp_filedate":100},"geometry":{"type":"LineString","coordinates":[[-80,10],[-81,11]]}}
        ]});
        for _ in 0..2 {
            let parsed = parse_gis_storms(None, Some(&tracks), None, None);
            assert_eq!(parsed.len(), 1);
            assert!(parsed[0].track.is_empty() && parsed[0].track_identity.is_none());
            tracks["features"].as_array_mut().unwrap().reverse();
        }
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use crate::net_port::FakeNet;

    fn unsettled() -> [GisMeta; 4] {
        [
            GisMeta::NotSettled,
            GisMeta::NotSettled,
            GisMeta::NotSettled,
            GisMeta::NotSettled,
        ]
    }

    fn metadata(state: &mut NhcFetchState, net: &mut FakeNet) {
        state.start_with(net);
        net.respond(NET_ID_CURRENT_STORMS, NetPoll::Done(Ok(b"{}".to_vec())));
        assert!(matches!(
            state.poll_with(net),
            Some(Ok(NhcPoll::Metadata(_)))
        ));
    }

    #[test]
    fn cycle_advances_only_when_a_fetch_starts() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        assert_eq!(state.cycle(), 0);
        state.start_with(&mut net);
        assert_eq!(state.cycle(), 1);
        state.start_with(&mut net);
        assert_eq!(state.cycle(), 1);
        assert!(state.abandon_cycle_quietly_with(&mut net));
        state.start_with(&mut net);
        assert_eq!(state.cycle(), 2);
    }

    #[test]
    fn abandon_phase_one_and_awaiting_metadata_quietly() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        state.start_with(&mut net);
        assert_eq!(net.fired.len(), 5);
        assert!(state.poll_with(&mut net).is_none());
        assert!(state.abandon_cycle_quietly_with(&mut net));
        assert!(!state.is_fetching());
        assert!(state.poll_with(&mut net).is_none());
        assert_eq!(net.cancelled.len(), 5);
        metadata(&mut state, &mut net);
        assert!(state.abandon_cycle_quietly_with(&mut net));
        assert!(net.live.is_empty());
        assert_eq!(net.cancelled.len(), 10);
        assert!(state.poll_with(&mut net).is_none());
        assert!(!state.abandon_cycle_quietly_with(&mut net));
    }

    #[test]
    fn handoff_preserves_live_and_cached_gis_and_recovers_eviction() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        metadata(&mut state, &mut net);
        net.respond(
            "nhc-gis-7",
            NetPoll::Done(Ok(br#"{"features":[]}"#.to_vec())),
        );
        net.respond("nhc-gis-5", NetPoll::Done(Ok(b"stale".to_vec())));
        net.evict("nhc-gis-5");
        state.accept_metadata_with(&mut net, vec![], unsettled());
        assert_eq!(
            net.fired.iter().filter(|(id, _)| id == "nhc-gis-7").count(),
            1
        );
        assert_eq!(
            net.fired.iter().filter(|(id, _)| id == "nhc-gis-6").count(),
            1
        );
        assert_eq!(
            net.fired.iter().filter(|(id, _)| id == "nhc-gis-5").count(),
            2
        );
        assert!(matches!(net.poll("nhc-gis-5"), NetPoll::Pending));
        assert!(state.poll_with(&mut net).is_none());
        if let NhcFetchPhase::Phase2 { pending, gis, .. } = &state.phase {
            assert!(gis[0].is_some());
            assert!(!pending.iter().any(|p| p.net_id == "nhc-gis-7"));
            assert!(pending.iter().any(|p| p.net_id == "nhc-gis-6"));
        } else {
            panic!("expected phase 2");
        }
    }

    #[test]
    fn arrival_requests_use_first_eligible_storm_once() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        metadata(&mut state, &mut net);
        let mut metas = parse_current_storms(
            r#"{"activeStorms":[{"id":"al012026","binNumber":"AT1","name":"A","classification":"TS","intensity":"40","pressure":"1000","latitudeNumeric":1.0,"longitudeNumeric":2.0,"lastUpdate":""},{"id":"al022026","binNumber":"AT2","name":"B","classification":"TS","intensity":"40","pressure":"1000","latitudeNumeric":1.0,"longitudeNumeric":2.0,"lastUpdate":""},{"id":"al032026","binNumber":"AT3","name":"C","classification":"TS","intensity":"40","pressure":"1000","latitudeNumeric":1.0,"longitudeNumeric":2.0,"lastUpdate":""}]}"#,
        )
        .unwrap();
        metas[1].earliest_arrival_kmz = "earliest-first".into();
        metas[1].most_likely_arrival_kmz = "likely-first".into();
        metas[2].earliest_arrival_kmz = "earliest-later".into();
        metas[2].most_likely_arrival_kmz = "likely-later".into();
        state.accept_metadata_with(&mut net, metas, unsettled());
        for (id, url) in [
            ("nhc-kmz-earliest", "earliest-first"),
            ("nhc-kmz-mostlikely", "likely-first"),
        ] {
            assert_eq!(
                net.fired
                    .iter()
                    .filter(|(i, _)| i == id)
                    .collect::<Vec<_>>(),
                vec![&(id.to_string(), url.to_string())]
            );
            if let NhcFetchPhase::Phase2 { pending, .. } = &state.phase {
                assert_eq!(pending.iter().filter(|p| p.net_id == id).count(), 1);
            } else {
                panic!("expected phase 2");
            }
        }
    }

    #[test]
    fn invalid_utf8_storms_uses_response_text_fallback() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        state.start_with(&mut net);
        net.respond(NET_ID_CURRENT_STORMS, NetPoll::Done(Ok(vec![0xff])));
        match state.poll_with(&mut net) {
            Some(Ok(NhcPoll::Metadata(bodies))) => assert!(bodies.storms.is_empty()),
            _ => panic!("expected metadata"),
        }
    }

    #[test]
    fn phase_two_survives_terminal_abandon_and_completes() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        metadata(&mut state, &mut net);
        state.accept_metadata_with(&mut net, vec![], unsettled());
        assert!(state.is_fetching());
        assert!(!state.abandon_cycle_quietly_with(&mut net));
        assert!(state.poll_with(&mut net).is_none());
        for id in phase_one_net_ids().iter().skip(1) {
            net.respond(id, NetPoll::Done(Ok(br#"{"features":[]}"#.to_vec())));
        }
        // Settling returns nothing on that frame; the next poll hands the
        // raw input over once and then waits for the worker.
        assert!(state.poll_with(&mut net).is_none());
        assert!(!state.abandon_cycle_quietly_with(&mut net));
        let Some(Ok(NhcPoll::Phase2(input))) = state.poll_with(&mut net) else {
            panic!("expected the phase-two handoff");
        };
        assert!(state.is_awaiting_phase2() && state.is_fetching());
        assert!(state.poll_with(&mut net).is_none());
        assert!(state.accept_phase2(parse_phase2(&input)));
        assert!(matches!(
            state.poll_with(&mut net),
            Some(Ok(NhcPoll::Complete(_)))
        ));
    }

    fn storm_metas() -> Vec<StormMeta> {
        let mut metas = parse_current_storms(
            r#"{"activeStorms":[{"id":"al022026","binNumber":"AT2","name":"B","classification":"TS","intensity":"40","pressure":"1000","latitudeNumeric":1.0,"longitudeNumeric":2.0,"lastUpdate":"2026-09-01T15:00:00.000Z"}]}"#,
        )
        .unwrap();
        metas[0].advisory_num = "5".into();
        metas[0].wind_probs_34kt_kmz = "https://example.test/34.kmz".into();
        metas[0].wind_probs_50kt_kmz = "https://example.test/50.kmz".into();
        metas
    }

    /// Settle phase two with the 34 kt KMZ a 404 and the 50 kt KMZ bytes.
    fn settle_with_kmz(state: &mut NhcFetchState, net: &mut FakeNet) {
        metadata(state, net);
        state.accept_metadata_with(
            net,
            storm_metas(),
            [
                GisMeta::Settled(LayerMiss::Failed("timeout".into())),
                GisMeta::Settled(LayerMiss::NotFound),
                GisMeta::NotSettled,
                GisMeta::NotSettled,
            ],
        );
        let ids: Vec<String> = net.fired.iter().map(|(id, _)| id.clone()).collect();
        for id in ids {
            if id.starts_with("nhc-text-") || id.starts_with("nhc-img-") {
                net.respond(&id, NetPoll::Done(Err("http status: 404".into())));
            }
        }
        net.respond("nhc-gis-5", NetPoll::Done(Ok(b"{}".to_vec())));
        net.respond("nhc-gis-8", NetPoll::Done(Err("http status: 404".into())));
        net.respond(
            "nhc-kmz-windprob-34",
            NetPoll::Done(Err("http status: 404".into())),
        );
        net.respond("nhc-kmz-windprob-50", NetPoll::Done(Ok(b"kmz".to_vec())));
    }

    #[test]
    fn phase2_hands_raw_bytes_sources_and_settled_outcomes_to_the_caller() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        settle_with_kmz(&mut state, &mut net);
        // A settled phase-one outcome is never requested again.
        for id in ["nhc-gis-7", "nhc-gis-6"] {
            assert_eq!(net.fired.iter().filter(|(i, _)| i == id).count(), 1, "{id}");
        }
        assert!(state.poll_with(&mut net).is_none(), "settles on this frame");
        let Some(Ok(NhcPoll::Phase2(input))) = state.poll_with(&mut net) else {
            panic!("expected the handoff on the next poll");
        };
        assert_eq!(input.cycle, state.cycle());
        assert_eq!(input.metas.len(), 1);
        assert!(matches!(
            &input.gis[0],
            GisInput::Settled(LayerMiss::Failed(why)) if why == "timeout"
        ));
        assert!(matches!(
            &input.gis[1],
            GisInput::Settled(LayerMiss::NotFound)
        ));
        assert!(matches!(&input.gis[2], GisInput::Raw(b) if b.as_bytes() == b"{}"));
        assert!(matches!(
            &input.gis[3],
            GisInput::Settled(LayerMiss::NotFound)
        ));
        assert_eq!(input.kmz.len(), 2);
        for (source, bytes) in &input.kmz {
            // Basin-wide files take no storm's advisory as their own.
            assert_eq!(source.scope, LayerScope::Basin);
            assert_eq!(source.advisory, None);
            assert_eq!(source.issued, None);
            match source.product {
                NhcProduct::WindProb34 => {
                    assert_eq!(source.url, "https://example.test/34.kmz");
                    assert_eq!(bytes.as_ref().err(), Some(&LayerMiss::NotFound));
                }
                NhcProduct::WindProb50 => assert_eq!(
                    bytes.as_ref().ok().map(NetBody::as_bytes),
                    Some(&b"kmz"[..])
                ),
                ref other => panic!("unexpected product {other:?}"),
            }
        }
    }

    #[test]
    fn stale_cycle_output_is_ignored_and_the_current_one_completes() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        settle_with_kmz(&mut state, &mut net);
        state.poll_with(&mut net);
        let Some(Ok(NhcPoll::Phase2(input))) = state.poll_with(&mut net) else {
            panic!("expected the handoff");
        };
        let stale = NhcPhase2Output {
            cycle: input.cycle.wrapping_add(1),
            ..NhcPhase2Output::default()
        };
        assert!(!state.accept_phase2(stale));
        assert!(!state.reject_phase2(input.cycle.wrapping_add(1), "boom"));
        assert!(state.is_awaiting_phase2());
        assert!(state.accept_phase2(parse_phase2(&input)));
        assert!(!state.accept_phase2(parse_phase2(&input)), "only once");
    }

    #[test]
    fn unparsed_finish_keeps_absent_and_marks_requested_layers_failed() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        settle_with_kmz(&mut state, &mut net);
        state.poll_with(&mut net);
        assert!(state.poll_with(&mut net).is_some());
        let bundle = state.finish_phase2_unparsed().expect("awaiting a parse");
        assert!(!state.is_fetching());
        assert!(state.finish_phase2_unparsed().is_none());
        let status = &bundle.layer_state;
        // 404 and never-requested layers stay Absent.
        assert_eq!(status.wind_probs_34kt.outcome, LayerOutcome::Absent);
        assert_eq!(status.wind_probs_64kt.outcome, LayerOutcome::Absent);
        match &status.wind_probs_50kt.outcome {
            LayerOutcome::Failed { source, .. } => {
                assert_eq!(
                    source.as_ref().map(|s| &s.product),
                    Some(&NhcProduct::WindProb50)
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(matches!(status.gis.outcome, LayerOutcome::Failed { .. }));
        assert!(bundle.wind_probs_50kt.is_empty() && bundle.gis_storms.is_empty());
        assert_eq!(bundle.metas.len(), 1, "metadata still reaches the caller");
    }

    #[test]
    fn rejected_phase2_completes_from_known_facts_once() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        settle_with_kmz(&mut state, &mut net);
        state.poll_with(&mut net);
        state.poll_with(&mut net);
        assert!(state.reject_phase2(state.cycle(), "boom"));
        assert!(matches!(
            state.poll_with(&mut net),
            Some(Ok(NhcPoll::Complete(b)))
                if b.layer_state.wind_probs_34kt.outcome == LayerOutcome::Absent
        ));
        assert!(!state.reject_phase2(state.cycle(), "boom"));
    }

    #[test]
    fn phase_one_gis_outcomes_are_typed() {
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::new();
        state.start_with(&mut net);
        net.respond(NET_ID_CURRENT_STORMS, NetPoll::Done(Ok(b"{}".to_vec())));
        net.respond("nhc-gis-7", NetPoll::Done(Ok(b"{}".to_vec())));
        net.respond("nhc-gis-6", NetPoll::Done(Err("http status: 404".into())));
        net.respond("nhc-gis-5", NetPoll::Done(Err("timed out".into())));
        let Some(Ok(NhcPoll::Metadata(b))) = state.poll_with(&mut net) else {
            panic!("expected metadata");
        };
        assert!(matches!(b.gis_cone, GisPhase1::Body(ref bytes) if bytes.as_bytes() == b"{}"));
        assert!(matches!(
            b.gis_track,
            GisPhase1::Settled(LayerMiss::NotFound)
        ));
        assert!(matches!(
            b.gis_points,
            GisPhase1::Settled(LayerMiss::Failed(ref e)) if e == "timed out"
        ));
        assert!(matches!(b.gis_ww, GisPhase1::NotSettled));
    }
}

#[cfg(test)]
mod phase2_tests {
    use super::*;

    const PM: &str = "<Placemark><name>5-10%</name><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark>";

    fn kmz(content: &[u8]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            w.start_file("a.kml", zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut w, content).unwrap();
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    fn good_kmz() -> Vec<u8> {
        kmz(format!("<kml><Document>{PM}</Document></kml>").as_bytes())
    }

    fn source(
        product: NhcProduct,
        storm: &str,
        advisory: Option<&str>,
        issued: Option<&str>,
    ) -> LayerSource {
        LayerSource {
            product,
            scope: LayerScope::Storm { id: storm.into() },
            url: format!("https://example.test/{storm}.kmz"),
            advisory: advisory.map(Into::into),
            issued: issued.map(Into::into),
        }
    }

    fn known(product: NhcProduct, storm: &str) -> LayerSource {
        source(product, storm, Some("5"), Some("2026-09-01T15:00:00Z"))
    }

    fn input(
        gis: [GisInput; 4],
        kmz: Vec<(LayerSource, Result<Vec<u8>, LayerMiss>)>,
    ) -> NhcPhase2Input {
        NhcPhase2Input {
            cycle: 3,
            metas: Vec::new(),
            gis,
            kmz: kmz
                .into_iter()
                .map(|(source, bytes)| (source, bytes.map(NetBody::from)))
                .collect(),
        }
    }

    fn no_gis() -> [GisInput; 4] {
        std::array::from_fn(|_| GisInput::Settled(LayerMiss::NotFound))
    }

    fn raw(body: &str) -> GisInput {
        GisInput::Raw(body.as_bytes().to_vec().into())
    }

    fn feature(layer: &str, advisory: &str, geometry: &str) -> String {
        format!(
            r#"{{"type":"FeatureCollection","features":[{{"properties":{{"stormname":"Beryl","stormtype":"HU","basin":"AT","stormnum":2,"binnumber":"AT2","advisnum":"{advisory}","idp_filedate":{}}},"geometry":{geometry}}}]}}"#,
            if layer == "cone" { 1000 } else { 2000 },
        )
    }

    fn cone(advisory: &str) -> String {
        feature(
            "cone",
            advisory,
            r#"{"type":"Polygon","coordinates":[[[-80,25],[-81,26],[-80.5,27],[-80,25]]]}"#,
        )
    }

    fn track(advisory: &str) -> String {
        feature(
            "track",
            advisory,
            r#"{"type":"LineString","coordinates":[[-80,25],[-81,26]]}"#,
        )
    }

    fn meta(id: &str, advisory: &str) -> StormMeta {
        StormMeta {
            id: id.into(),
            name: "Beryl".into(),
            classification: "HU".into(),
            intensity_kt: 80,
            pressure_mb: 980,
            lat: 25.0,
            lon: -80.0,
            movement_dir_deg: None,
            movement_speed_kt: None,
            last_update: "2026-09-01T15:00:00Z".into(),
            bin_number: "AT2".into(),
            advisory_num: advisory.into(),
            graphics_url: String::new(),
            graphics_issuance: String::new(),
            earliest_arrival_kmz: String::new(),
            most_likely_arrival_kmz: String::new(),
            wind_probs_34kt_kmz: String::new(),
            wind_probs_50kt_kmz: String::new(),
            wind_probs_64kt_kmz: String::new(),
            earliest_arrival_stamp: Default::default(),
            most_likely_arrival_stamp: Default::default(),
        }
    }

    fn to_bundle(out: NhcPhase2Output, metas: Vec<StormMeta>) -> NhcBundle {
        NhcBundle {
            metas,
            gis_storms: out.gis_storms,
            wind_probs_34kt: out.wind_probs_34kt,
            wind_probs_50kt: out.wind_probs_50kt,
            wind_probs_64kt: out.wind_probs_64kt,
            earliest_arrival: out.earliest_arrival,
            most_likely_arrival: out.most_likely_arrival,
            layer_state: out.state,
            ..NhcBundle::default()
        }
    }

    fn kmz_bundle(
        kmz_layers: Vec<(LayerSource, Result<Vec<u8>, LayerMiss>)>,
        gis: [GisInput; 4],
        metas: Vec<StormMeta>,
    ) -> NhcBundle {
        to_bundle(parse_phase2(&input(gis, kmz_layers)), metas)
    }

    fn failed(source: LayerSource) -> (LayerSource, Result<Vec<u8>, LayerMiss>) {
        (source, Err(LayerMiss::Failed("timeout".into())))
    }

    #[test]
    fn phase2_input_and_output_cross_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<NhcPhase2Input>();
        assert_send_sync::<NhcPhase2Output>();
    }

    #[test]
    fn parse_phase2_isolates_each_layer() {
        let html = kmz(b"<html><body/></html>");
        let doctype = kmz(format!("<!DOCTYPE kml><kml>{PM}</kml>").as_bytes());
        let kmz_layers = vec![
            (known(NhcProduct::WindProb34, "al022026"), Ok(good_kmz())),
            (known(NhcProduct::WindProb50, "al022026"), Ok(doctype)),
            (
                known(NhcProduct::WindProb64, "al022026"),
                Err(LayerMiss::NotFound),
            ),
            (
                known(NhcProduct::EarliestArrival, "al022026"),
                Ok(kmz(br#"<kml xmlns="http://www.opengis.net/kml/2.2"/>"#)),
            ),
            (known(NhcProduct::MostLikelyArrival, "al022026"), Ok(html)),
        ];
        let gis = [
            raw(&cone("5")),
            raw(r#"{"error":{"code":400}}"#),
            raw("null"),
            GisInput::Settled(LayerMiss::NotFound),
        ];
        let out = parse_phase2(&input(gis, kmz_layers));
        assert_eq!(out.cycle, 3);
        let s = &out.state;
        assert!(matches!(s.wind_probs_34kt.outcome, LayerOutcome::Fresh(_)));
        assert_eq!(out.wind_probs_34kt.len(), 1);
        assert!(matches!(
            s.wind_probs_50kt.outcome,
            LayerOutcome::Failed { .. }
        ));
        assert!(out.wind_probs_50kt.is_empty());
        assert_eq!(s.wind_probs_64kt.outcome, LayerOutcome::Absent);
        // A valid empty document is fresh and authoritative.
        assert!(matches!(s.earliest_arrival.outcome, LayerOutcome::Fresh(_)));
        assert!(out.earliest_arrival.is_empty());
        // A clean, empty HTML document is not KML, so it is not authoritative.
        match &s.most_likely_arrival.outcome {
            LayerOutcome::Failed { why, .. } => assert!(why.contains("not <kml>"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(s.most_likely_arrival.data_source.is_none());
        // One valid cone makes GIS fresh; the bad layers do not discard it.
        assert!(matches!(s.gis.outcome, LayerOutcome::Fresh(_)));
        assert_eq!(out.gis_storms.len(), 1);
        assert_eq!(out.gis_storms[0].cone.len(), 1);
    }

    #[test]
    fn missing_source_and_transport_error_are_distinct() {
        let layers = vec![failed(known(NhcProduct::WindProb34, "al022026"))];
        let out = parse_phase2(&input(no_gis(), layers));
        match out.state.wind_probs_34kt.outcome {
            LayerOutcome::Failed { source, why } => {
                assert_eq!(source.unwrap().url, "https://example.test/al022026.kmz");
                assert_eq!(why, "timeout");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(out.state.wind_probs_50kt.outcome, LayerOutcome::Absent);
    }

    #[test]
    fn kmz_integrity_stops_are_failed_never_a_fresh_prefix() {
        let deep = format!("<kml>{PM}{}{}</kml>", "<x>".repeat(128), "</x>".repeat(128));
        let cases = [
            kmz(format!("<kml>{PM}<Placemark>").as_bytes()),
            kmz(format!("<kml>{PM}</wrong>").as_bytes()),
            kmz(format!("<!DOCTYPE kml><kml>{PM}</kml>").as_bytes()),
            kmz(deep.as_bytes()),
            kmz(b"not xml at all"),
            kmz(&[0xff, 0xfe, 0xfd]),
            vec![1, 2, 3],
        ];
        for bytes in cases {
            let out = parse_phase2(&input(
                no_gis(),
                vec![(known(NhcProduct::EarliestArrival, "al022026"), Ok(bytes))],
            ));
            assert!(
                matches!(
                    out.state.earliest_arrival.outcome,
                    LayerOutcome::Failed { .. }
                ),
                "{:?}",
                out.state.earliest_arrival.outcome
            );
            assert!(out.earliest_arrival.is_empty());
        }
    }

    #[test]
    fn kmz_over_32mib_inflated_is_failed() {
        let big = kmz(&vec![b' '; 32 * 1024 * 1024 + 1]);
        let out = parse_phase2(&input(
            no_gis(),
            vec![(known(NhcProduct::WindProb34, "al022026"), Ok(big))],
        ));
        match out.state.wind_probs_34kt.outcome {
            LayerOutcome::Failed { why, .. } => assert!(why.contains("cap"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn duplicate_product_request_is_failed() {
        let layers = vec![
            (known(NhcProduct::WindProb34, "al022026"), Ok(good_kmz())),
            (known(NhcProduct::WindProb34, "al032026"), Ok(good_kmz())),
        ];
        let out = parse_phase2(&input(no_gis(), layers));
        assert!(matches!(
            out.state.wind_probs_34kt.outcome,
            LayerOutcome::Failed { .. }
        ));
        assert!(out.wind_probs_34kt.is_empty());
    }

    #[test]
    fn gis_outcomes_follow_layer_validity() {
        let all_missing = parse_phase2(&input(no_gis(), Vec::new()));
        assert_eq!(all_missing.state.gis.outcome, LayerOutcome::Absent);
        assert!(all_missing.gis_storms.is_empty());

        let none_valid = parse_phase2(&input(
            [
                raw("null"),
                GisInput::Settled(LayerMiss::NotFound),
                GisInput::Settled(LayerMiss::Failed("timeout".into())),
                GisInput::Raw(vec![0xff].into()),
            ],
            Vec::new(),
        ));
        match &none_valid.state.gis.outcome {
            LayerOutcome::Failed { why, .. } => {
                assert!(why.contains("timeout") && why.contains("UTF-8"), "{why}");
            }
            other => panic!("{other:?}"),
        }

        // A valid empty cone is fresh; the valid track still assembles.
        let out = parse_phase2(&input(
            [
                raw(r#"{"type":"FeatureCollection","features":[]}"#),
                raw(&track("5")),
                raw("[]"),
                GisInput::Settled(LayerMiss::Failed("boom".into())),
            ],
            Vec::new(),
        ));
        assert!(matches!(out.state.gis.outcome, LayerOutcome::Fresh(_)));
        assert_eq!(out.gis_storms.len(), 1);
        assert!(out.gis_storms[0].cone.is_empty());
        assert_eq!(out.gis_storms[0].track.len(), 1);

        // Pre-parsed values are used as they are, and match the raw result.
        let parsed = GisInput::Parsed(parse_gis_layer(&track("5")).unwrap());
        let out2 = parse_phase2(&input(
            [
                GisInput::Settled(LayerMiss::NotFound),
                parsed,
                GisInput::Settled(LayerMiss::NotFound),
                GisInput::Settled(LayerMiss::NotFound),
            ],
            Vec::new(),
        ));
        assert_eq!(out2.gis_storms[0].track, out.gis_storms[0].track);
    }

    fn data_len(b: &NhcBundle) -> usize {
        b.earliest_arrival.len()
    }

    fn install(
        slot: &mut Option<NhcBundle>,
        layers: Vec<(LayerSource, Result<Vec<u8>, LayerMiss>)>,
    ) {
        install_bundle(slot, kmz_bundle(layers, no_gis(), Vec::new()));
    }

    #[test]
    fn failed_layer_from_other_storm_or_url_is_not_retained() {
        let mut slot = None;
        install(
            &mut slot,
            vec![(
                known(NhcProduct::EarliestArrival, "al022026"),
                Ok(good_kmz()),
            )],
        );
        assert_eq!(data_len(slot.as_ref().unwrap()), 1);
        // Storm B is selected now, and its layer fails.
        install(
            &mut slot,
            vec![failed(known(NhcProduct::EarliestArrival, "al032026"))],
        );
        let b = slot.as_ref().unwrap();
        assert_eq!(data_len(b), 0);
        assert!(b.layer_state.earliest_arrival.data_source.is_none());
        assert!(matches!(
            b.layer_state.earliest_arrival.outcome,
            LayerOutcome::Failed { .. }
        ));
        // Same storm id but another URL is not the same product either.
        install(
            &mut slot,
            vec![(
                known(NhcProduct::EarliestArrival, "al032026"),
                Ok(good_kmz()),
            )],
        );
        let mut moved = known(NhcProduct::EarliestArrival, "al032026");
        moved.url.push_str("?v=2");
        install(&mut slot, vec![failed(moved)]);
        assert_eq!(data_len(slot.as_ref().unwrap()), 0);
    }

    #[test]
    fn retention_is_bounded_and_keeps_original_source() {
        let src = known(NhcProduct::EarliestArrival, "al022026");
        let mut slot = None;
        install(&mut slot, vec![(src.clone(), Ok(good_kmz()))]);
        for cycle in 1..=2u8 {
            install(&mut slot, vec![failed(src.clone())]);
            let state = &slot.as_ref().unwrap().layer_state.earliest_arrival;
            assert_eq!(data_len(slot.as_ref().unwrap()), 1, "cycle {cycle}");
            assert_eq!(state.retained_cycles, cycle);
            assert_eq!(state.data_source.as_ref(), Some(&src));
            assert!(matches!(state.outcome, LayerOutcome::Failed { .. }));
        }
        install(&mut slot, vec![failed(src.clone())]);
        let b = slot.as_ref().unwrap();
        assert_eq!(data_len(b), 0);
        assert!(b.layer_state.earliest_arrival.data_source.is_none());
        assert_eq!(b.layer_state.earliest_arrival.retained_cycles, 0);
    }

    #[test]
    fn fresh_layer_resets_retention_and_absent_clears() {
        let src = known(NhcProduct::EarliestArrival, "al022026");
        let mut slot = None;
        install(&mut slot, vec![(src.clone(), Ok(good_kmz()))]);
        install(&mut slot, vec![failed(src.clone())]);
        install(&mut slot, vec![(src.clone(), Ok(good_kmz()))]);
        assert_eq!(
            slot.as_ref()
                .unwrap()
                .layer_state
                .earliest_arrival
                .retained_cycles,
            0
        );
        // Not requested at all (no storm has a URL): authoritative nothing.
        install(&mut slot, Vec::new());
        assert_eq!(data_len(slot.as_ref().unwrap()), 0);
        // And a 404 clears too.
        install(&mut slot, vec![(src.clone(), Ok(good_kmz()))]);
        install(&mut slot, vec![(src, Err(LayerMiss::NotFound))]);
        assert_eq!(data_len(slot.as_ref().unwrap()), 0);
    }

    #[test]
    fn advisory_or_issuance_change_clears() {
        for (advisory, issued) in [
            (Some("6"), Some("2026-09-01T15:00:00Z")),
            (Some("5"), Some("2026-09-01T21:00:00Z")),
        ] {
            let mut slot = None;
            install(
                &mut slot,
                vec![(
                    known(NhcProduct::EarliestArrival, "al022026"),
                    Ok(good_kmz()),
                )],
            );
            install(
                &mut slot,
                vec![failed(source(
                    NhcProduct::EarliestArrival,
                    "al022026",
                    advisory,
                    issued,
                ))],
            );
            assert_eq!(data_len(slot.as_ref().unwrap()), 0);
        }
    }

    #[test]
    fn retention_needs_positive_advisory_and_issuance_on_both_sides() {
        let blanks = [
            (None, None),
            (Some(""), Some("")),
            (Some("5"), None),
            (None, Some("2026-09-01T15:00:00Z")),
            (Some("  "), Some("2026-09-01T15:00:00Z")),
            (Some("5"), Some(" ")),
        ];
        for (advisory, issued) in blanks {
            let unknown = source(NhcProduct::EarliestArrival, "al022026", advisory, issued);
            // Equal unknown provenance on both sides is still unproven.
            let mut slot = None;
            install(&mut slot, vec![(unknown.clone(), Ok(good_kmz()))]);
            install(&mut slot, vec![failed(unknown.clone())]);
            assert_eq!(
                data_len(slot.as_ref().unwrap()),
                0,
                "{advisory:?} {issued:?}"
            );
            // Known old data, unknown new request.
            let mut slot = None;
            install(
                &mut slot,
                vec![(
                    known(NhcProduct::EarliestArrival, "al022026"),
                    Ok(good_kmz()),
                )],
            );
            install(&mut slot, vec![failed(unknown.clone())]);
            assert_eq!(data_len(slot.as_ref().unwrap()), 0);
            // Unknown old data, known new request.
            let mut slot = None;
            install(&mut slot, vec![(unknown, Ok(good_kmz()))]);
            install(
                &mut slot,
                vec![failed(known(NhcProduct::EarliestArrival, "al022026"))],
            );
            assert_eq!(data_len(slot.as_ref().unwrap()), 0);
        }
    }

    #[test]
    fn install_without_previous_bundle_keeps_empty_failed_layers() {
        let mut slot = None;
        install(
            &mut slot,
            vec![failed(known(NhcProduct::EarliestArrival, "al022026"))],
        );
        let b = slot.unwrap();
        assert_eq!(data_len(&b), 0);
        assert!(matches!(
            b.layer_state.earliest_arrival.outcome,
            LayerOutcome::Failed { .. }
        ));
    }

    #[test]
    fn bundle_without_layer_state_deserializes() {
        let mut value = serde_json::to_value(NhcBundle::default()).unwrap();
        value.as_object_mut().unwrap().remove("layer_state");
        let bundle: NhcBundle = serde_json::from_value(value).unwrap();
        assert_eq!(bundle.layer_state, NhcLayerState::default());
        assert_eq!(bundle.layer_state.gis.outcome, LayerOutcome::Absent);
    }

    fn gis_bundle(advisory: &str, metas: Vec<StormMeta>) -> NhcBundle {
        kmz_bundle(
            Vec::new(),
            [
                raw(&cone(advisory)),
                raw(&track(advisory)),
                GisInput::Settled(LayerMiss::NotFound),
                GisInput::Settled(LayerMiss::NotFound),
            ],
            metas,
        )
    }

    fn failed_gis_bundle(metas: Vec<StormMeta>) -> NhcBundle {
        kmz_bundle(
            Vec::new(),
            [
                raw("null"),
                GisInput::Settled(LayerMiss::Failed("timeout".into())),
                GisInput::Settled(LayerMiss::NotFound),
                GisInput::Settled(LayerMiss::NotFound),
            ],
            metas,
        )
    }

    #[test]
    fn failed_gis_does_not_reuse_unverified_fragments_even_for_matching_track() {
        let mut slot = Some(gis_bundle("5", vec![meta("al022026", "5")]));
        assert_eq!(slot.as_ref().unwrap().gis_storms.len(), 1);
        install_bundle(&mut slot, failed_gis_bundle(vec![meta("al022026", "5")]));
        let bundle = slot.unwrap();
        assert!(bundle.gis_storms.is_empty());
        assert!(bundle.layer_state.gis.data_source.is_none());
        assert_eq!(bundle.layer_state.gis.retained_cycles, 0);
    }

    #[test]
    fn failed_gis_clears_on_new_advisory_other_storm_or_unknown_advisory() {
        let cases = [
            vec![meta("al022026", "6")],
            vec![meta("al032026", "5")],
            vec![meta("ep022026", "5")],
            vec![meta("al022026", "")],
            Vec::new(),
        ];
        for metas in cases {
            let mut slot = Some(gis_bundle("5", vec![meta("al022026", "5")]));
            install_bundle(&mut slot, failed_gis_bundle(metas));
            assert!(slot.as_ref().unwrap().gis_storms.is_empty());
        }
        // The cached storm itself has no advisory: unproven, so not kept.
        let mut slot = Some(gis_bundle("", vec![meta("al022026", "")]));
        install_bundle(&mut slot, failed_gis_bundle(vec![meta("al022026", "")]));
        assert!(slot.as_ref().unwrap().gis_storms.is_empty());
    }

    #[test]
    fn fresh_partial_gis_does_not_mix_cached_fragments() {
        let mut slot = Some(gis_bundle("5", vec![meta("al022026", "5")]));
        // The new cycle has a valid points layer only (no cone, no track).
        let points = r#"{"type":"FeatureCollection","features":[{"properties":{"stormname":"Beryl","stormtype":"HU","basin":"AT","stormnum":2,"binnumber":"AT2","advisnum":"6","tau":12},"geometry":{"type":"Point","coordinates":[-80,25]}}]}"#;
        let fresh = kmz_bundle(
            Vec::new(),
            [
                raw("null"),
                raw(r#"{"error":{"code":500}}"#),
                raw(points),
                GisInput::Settled(LayerMiss::NotFound),
            ],
            vec![meta("al022026", "5")],
        );
        let expected = fresh.gis_storms.clone();
        install_bundle(&mut slot, fresh);
        let b = slot.as_ref().unwrap();
        assert!(matches!(b.layer_state.gis.outcome, LayerOutcome::Fresh(_)));
        assert_eq!(b.layer_state.gis.retained_cycles, 0);
        assert_eq!(b.gis_storms.len(), expected.len());
        assert!(
            b.gis_storms
                .iter()
                .all(|s| s.cone.is_empty() && s.track.is_empty())
        );
    }

    #[test]
    fn no_storm_cycle_clears_everything() {
        let src = known(NhcProduct::WindProb34, "al022026");
        let mut slot = Some(kmz_bundle(
            vec![(src.clone(), Ok(good_kmz()))],
            [
                raw(&cone("5")),
                raw(&track("5")),
                GisInput::Settled(LayerMiss::NotFound),
                GisInput::Settled(LayerMiss::NotFound),
            ],
            vec![meta("al022026", "5")],
        ));
        assert!(!slot.as_ref().unwrap().gis_storms.is_empty());
        let next = kmz_bundle(
            Vec::new(),
            [
                GisInput::Settled(LayerMiss::Failed("timeout".into())),
                GisInput::Settled(LayerMiss::Failed("timeout".into())),
                GisInput::Settled(LayerMiss::Failed("timeout".into())),
                GisInput::Settled(LayerMiss::Failed("timeout".into())),
            ],
            Vec::new(),
        );
        install_bundle(&mut slot, next);
        let b = slot.unwrap();
        assert!(b.gis_storms.is_empty() && b.wind_probs_34kt.is_empty());
        assert_eq!(b.layer_state.wind_probs_34kt.outcome, LayerOutcome::Absent);
    }

    #[test]
    fn public_parse_api_is_unchanged() {
        let _: fn(&[u8]) -> Result<String> = extract_kml_from_kmz;
        let _: fn(&str, u32) -> Vec<WindProbContour> = parse_wind_prob_kml;
        let _: fn(&str) -> Vec<ArrivalTimeContour> = parse_arrival_kml;
        let _: fn(&str) -> Result<Value> = parse_gis_layer;
        type Layer<'a> = Option<&'a Value>;
        let _: fn(Layer, Layer, Layer, Layer) -> Vec<StormGis> = parse_gis_storms;
    }

    const NS: &str = "http://www.opengis.net/kml/2.2";

    const ARRIVAL_BODY: &str = r#"{"activeStorms":[{"id":"al062023","binNumber":"AT1","name":"G","classification":"TD","intensity":"25","pressure":"1008","latitudeNumeric":1.0,"longitudeNumeric":2.0,"lastUpdate":"2023-08-22T02:00:00.000Z","publicAdvisory":{"advNum":"009","issuance":"2023-08-22T02:00:00.000Z","url":"u"},"forecastGraphics":{"advNum":"010","url":"g","fileUpdateTime":"2023-08-22T02:30:00.000Z"},"earliestArrivalTimeTSWindsGIS":ARR,"mostLikelyTimeTSWindsGIS":MOST}]}"#;

    fn arrival_metas(arr: &str, most: &str) -> Vec<StormMeta> {
        parse_current_storms(&ARRIVAL_BODY.replace("ARR", arr).replace("MOST", most)).unwrap()
    }

    #[test]
    fn arrival_provenance_comes_only_from_the_product_object() {
        let documented = r#"{"advNum":"011","issuance":"2023-08-22T03:00:00.000Z","fileUpdateTime":"2023-08-22T02:55:52.439Z","kmzFile":"https://x/e.kmz"}"#;
        let metas = arrival_metas(documented, documented);
        let m = &metas[0];
        assert_eq!(m.earliest_arrival_kmz, "https://x/e.kmz");
        let src = kmz_source(NhcProduct::EarliestArrival, m, &m.earliest_arrival_kmz);
        assert_eq!(src.advisory.as_deref(), Some("011"));
        assert_eq!(src.issued.as_deref(), Some("2023-08-22T03:00:00.000Z"));
        assert!(src.has_verified_provenance());
        let most = kmz_source(NhcProduct::MostLikelyArrival, m, "u");
        assert!(most.has_verified_provenance());
        // Storm advisory 009 / lastUpdate / graphics clock never leak in.
        assert_ne!(src.advisory.as_deref(), Some("009"));
        assert_ne!(src.issued.as_deref(), Some(m.last_update.as_str()));
    }

    #[test]
    fn missing_or_malformed_arrival_metadata_is_parsed_but_unverified() {
        let cases = [
            r#"null"#,
            r#"{"kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"011","kmzFile":"https://x/e.kmz"}"#,
            r#"{"issuance":"2023-08-22T03:00:00.000Z","kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":null,"issuance":null,"kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"11","issuance":"2023-08-22T03:00:00.000Z","kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"011","issuance":"2023-08-22 03:00","kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"011","issuance":"2023-13-22T03:00:00Z","kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"011","issuance":"2025-02-29T03:00:00Z","kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"011","issuance":"2024-04-31T03:00:00.000Z","kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"011","issuance":"","kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"011","issuance":"2023-08-22T03:00:00.Z","kmzFile":"https://x/e.kmz"}"#,
            r#"{"advNum":"011","issuance":"\u00e9","kmzFile":"https://x/e.kmz"}"#,
        ];
        for arr in cases {
            let metas = arrival_metas(arr, "null");
            assert_eq!(metas.len(), 1, "{arr}");
            let src = kmz_source(NhcProduct::EarliestArrival, &metas[0], "u");
            assert!(!src.has_verified_provenance(), "{arr}");
            assert!(!src.same_provenance(&src.clone()), "{arr}");
        }
        // A reference with no kmzFile still parses and requests nothing.
        let metas = arrival_metas(r#"{"advNum":"011"}"#, r#"{"kmzFile":null}"#);
        assert!(metas[0].earliest_arrival_kmz.is_empty());
        assert!(metas[0].most_likely_arrival_kmz.is_empty());
        // Letter-suffixed advisories and whole-second issuances are valid.
        let ok = r#"{"advNum":"024A","issuance":"2024-02-29T03:00:00Z","kmzFile":"k"}"#;
        let m = &arrival_metas(ok, "null")[0];
        assert_eq!(m.earliest_arrival_stamp.adv_num.as_deref(), Some("024A"));
        assert!(m.earliest_arrival_stamp.issuance.is_some());
    }

    #[test]
    fn nonstring_arrival_stamps_are_unverified_and_do_not_drop_the_feed() {
        let bad = [
            r#"{"advNum":11,"issuance":1693000000,"kmzFile":"https://x/bad.kmz"}"#,
            r#"{"advNum":{"n":"011"},"issuance":["2023-08-22T03:00:00.000Z"],"kmzFile":"https://x/bad.kmz"}"#,
            r#"{"advNum":true,"issuance":false,"kmzFile":"https://x/bad.kmz"}"#,
            r#"{"advNum":null,"issuance":1.5,"kmzFile":"https://x/bad.kmz"}"#,
        ];
        let good = r#"{"advNum":"011","issuance":"2023-08-22T03:00:00.000Z","kmzFile":"https://x/good.kmz"}"#;
        for b in bad {
            let storm = |id: &str, e: &str, m: &str| {
                ARRIVAL_BODY
                    .replace("ARR", e)
                    .replace("MOST", m)
                    .replace("al062023", id)
                    .replace(r#"{"activeStorms":["#, "")
                    .trim_end_matches("]}")
                    .to_owned()
            };
            let body = format!(
                r#"{{"activeStorms":[{},{}]}}"#,
                storm("al062023", b, b),
                storm("al072023", good, good)
            );
            let metas = parse_current_storms(&body).unwrap();
            assert_eq!(metas.len(), 2, "{b}");
            // URLs survive; the malformed storm is unverified, the other is verified.
            assert_eq!(metas[0].earliest_arrival_kmz, "https://x/bad.kmz");
            assert_eq!(metas[0].most_likely_arrival_kmz, "https://x/bad.kmz");
            for p in [NhcProduct::EarliestArrival, NhcProduct::MostLikelyArrival] {
                let url = if p == NhcProduct::EarliestArrival {
                    &metas[0].earliest_arrival_kmz
                } else {
                    &metas[0].most_likely_arrival_kmz
                };
                assert!(!kmz_source(p.clone(), &metas[0], url).has_verified_provenance());
                assert!(kmz_source(p, &metas[1], "u").has_verified_provenance());
            }
            assert_eq!(metas[1].earliest_arrival_kmz, "https://x/good.kmz");
        }
    }

    #[test]
    fn legacy_product_refs_without_advnum_or_url_still_parse() {
        let body = r#"{"activeStorms":[{"id":"al012026","binNumber":"AT1","name":"A","classification":"TS","intensity":"40","pressure":"1000","latitudeNumeric":1.0,"longitudeNumeric":2.0,"publicAdvisory":{"issuance":"2026-01-01T00:00:00.000Z"},"forecastGraphics":{}}]}"#;
        let metas = parse_current_storms(body).unwrap();
        assert_eq!(metas.len(), 1);
        assert!(metas[0].advisory_num.is_empty() && metas[0].last_update.is_empty());
        assert!(metas[0].graphics_url.is_empty() && metas[0].graphics_issuance.is_empty());
    }

    fn arrival_with(advisory: Option<&str>, issued: Option<&str>) -> LayerSource {
        source(NhcProduct::EarliestArrival, "al062023", advisory, issued)
    }

    #[test]
    fn arrival_is_retained_only_with_product_stamp_and_same_provenance() {
        let stamped = || arrival_with(Some("011"), Some("2023-08-22T03:00:00.000Z"));
        let fresh = || kmz_bundle(vec![(stamped(), Ok(good_kmz()))], no_gis(), Vec::new());
        let mut slot = Some(fresh());
        // Same advisory and issuance fails: retained.
        let failing = kmz_bundle(vec![failed(stamped())], no_gis(), Vec::new());
        install_bundle(&mut slot, failing);
        let b = slot.as_ref().unwrap();
        assert_eq!(b.layer_state.earliest_arrival.retained_cycles, 1);
        assert_eq!(b.earliest_arrival.len(), 1);
        // Unstamped (legacy) failing source: not retained.
        let mut slot = Some(fresh());
        let legacy = arrival_with(None, None);
        install_bundle(
            &mut slot,
            kmz_bundle(vec![failed(legacy)], no_gis(), Vec::new()),
        );
        assert!(slot.as_ref().unwrap().earliest_arrival.is_empty());
        // Newer advisory failing: not retained either.
        let mut slot = Some(fresh());
        let newer = arrival_with(Some("012"), Some("2023-08-22T09:00:00.000Z"));
        install_bundle(
            &mut slot,
            kmz_bundle(vec![failed(newer)], no_gis(), Vec::new()),
        );
        assert!(slot.as_ref().unwrap().earliest_arrival.is_empty());
        // Unstamped old data is never retained even against an equal source.
        let mut slot = Some(kmz_bundle(
            vec![(arrival_with(None, None), Ok(good_kmz()))],
            no_gis(),
            Vec::new(),
        ));
        install_bundle(
            &mut slot,
            kmz_bundle(vec![failed(arrival_with(None, None))], no_gis(), Vec::new()),
        );
        assert!(slot.as_ref().unwrap().earliest_arrival.is_empty());
    }

    fn arrival_kml_layer(inner: &str) -> (LayerOutcome, usize) {
        let out = parse_phase2(&input(
            no_gis(),
            vec![(
                known(NhcProduct::EarliestArrival, "al022026"),
                Ok(kmz(format!(r#"<kml xmlns="{NS}">{inner}</kml>"#).as_bytes())),
            )],
        ));
        (
            out.state.earliest_arrival.outcome,
            out.earliest_arrival.len(),
        )
    }

    #[test]
    fn all_rejected_contour_paths_fail_the_layer() {
        let bad = [
            "<Placemark><name>a</name><LineString/></Placemark>",
            "<Placemark><name>a</name><LinearRing/></Placemark>",
            "<Placemark><name>a</name><LineString><coordinates>-80,95 -81,26</coordinates></LineString></Placemark>",
            "<Placemark><name>a</name><LineString><coordinates>-80,NaN -81,26</coordinates></LineString></Placemark>",
            "<Placemark><name>a</name><LineString><coordinates>-80,25</coordinates></LineString></Placemark>",
            "<Placemark><name>a</name><LineString><coordinates></coordinates></LineString></Placemark>",
            "<Placemark><name>a</name><LinearRing><coordinates>-80,25 -81,26 -80,25</coordinates></LinearRing></Placemark>",
            "<Placemark><name>a</name><LineString><coordinates>-80,<b>25</b> -81,26</coordinates></LineString></Placemark>",
        ];
        for pm in bad {
            let (outcome, n) = arrival_kml_layer(pm);
            match outcome {
                LayerOutcome::Failed { why, .. } => assert!(why.contains("rejected"), "{why}"),
                other => panic!("{pm}: {other:?}"),
            }
            assert_eq!(n, 0);
        }
        // Several rejected paths across placemarks are still all rejected.
        let (outcome, _) = arrival_kml_layer(&bad.concat());
        assert!(matches!(outcome, LayerOutcome::Failed { .. }));
        // Same for wind probabilities.
        let out = parse_phase2(&input(
            no_gis(),
            vec![(
                known(NhcProduct::WindProb34, "al022026"),
                Ok(kmz(
                    format!(r#"<kml xmlns="{NS}">{}</kml>"#, bad[0]).as_bytes()
                )),
            )],
        ));
        assert!(matches!(
            out.state.wind_probs_34kt.outcome,
            LayerOutcome::Failed { .. }
        ));
    }

    #[test]
    fn valid_siblings_and_valid_empty_stay_fresh() {
        let bad = "<Placemark><name>x</name><LineString><coordinates>-80,95 -81,26</coordinates></LineString></Placemark>";
        let good = "<Placemark><name>y</name><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark>";
        // Valid sibling in another placemark, or in the same one.
        for inner in [
            format!("{bad}{good}"),
            format!("{good}{bad}"),
            "<Placemark><name>z</name><MultiGeometry><LineString><coordinates>-80,95 -81,26</coordinates></LineString><LineString><coordinates>-80,25 -81,26</coordinates></LineString></MultiGeometry></Placemark>".to_string(),
        ] {
            let (outcome, n) = arrival_kml_layer(&inner);
            assert!(matches!(outcome, LayerOutcome::Fresh(_)), "{inner}: {outcome:?}");
            assert_eq!(n, 1, "{inner}");
        }
        // Accepted namespace with no recognized paths is authoritative empty.
        for inner in [
            "",
            "<Document/>",
            "<Placemark><name>none</name></Placemark>",
            r#"<Placemark><name>f</name><Point><coordinates>-80,95</coordinates></Point></Placemark>"#,
        ] {
            let (outcome, n) = arrival_kml_layer(inner);
            assert!(
                matches!(outcome, LayerOutcome::Fresh(_)),
                "{inner}: {outcome:?}"
            );
            assert_eq!(n, 0);
        }
        // Parser counts are exposed for the checked parsers only.
        let p = parse_arrival_kml_checked(&format!("<kml>{bad}{good}</kml>"));
        assert_eq!((p.paths_accepted, p.paths_rejected), (1, 1));
        assert_eq!(
            parse_arrival_kml(&format!("<kml>{bad}{good}</kml>")).len(),
            1
        );
    }

    #[test]
    fn rejected_only_layer_does_not_replace_or_retain_without_provenance() {
        let bad = "<Placemark><name>x</name><LineString><coordinates>-80,95 -81,26</coordinates></LineString></Placemark>";
        let src = || arrival_with(Some("011"), Some("2023-08-22T03:00:00.000Z"));
        let mut slot = Some(kmz_bundle(
            vec![(src(), Ok(good_kmz()))],
            no_gis(),
            Vec::new(),
        ));
        let bytes = kmz(format!(r#"<kml xmlns="{NS}">{bad}</kml>"#).as_bytes());
        install_bundle(
            &mut slot,
            kmz_bundle(vec![(src(), Ok(bytes))], no_gis(), Vec::new()),
        );
        let b = slot.unwrap();
        // Failed with matching verified provenance: bounded retention applies.
        assert!(matches!(
            b.layer_state.earliest_arrival.outcome,
            LayerOutcome::Failed { .. }
        ));
        assert_eq!(b.layer_state.earliest_arrival.retained_cycles, 1);
    }
}

#[cfg(test)]
mod settle_tests {
    use super::*;
    use crate::net_port::FakeNet;
    use std::cell::Cell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct FakeClock(Rc<Cell<Instant>>);
    impl FakeClock {
        fn new() -> Self {
            Self(Rc::new(Cell::new(Instant::now())))
        }
        fn advance(&self, secs: f64) {
            self.0.set(self.0.get() + Duration::from_secs_f64(secs));
        }
    }
    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.0.get()
        }
    }

    const BEFORE: f64 = ATTEMPT_TIMEOUT_SECS - 1.0;
    const AFTER: f64 = ATTEMPT_TIMEOUT_SECS + 1.0;
    const NS: &str = "http://www.opengis.net/kml/2.2";

    fn unsettled() -> [GisMeta; 4] {
        std::array::from_fn(|_| GisMeta::NotSettled)
    }

    fn metas_with_kmz() -> Vec<StormMeta> {
        let mut metas = parse_current_storms(
            r#"{"activeStorms":[{"id":"al022026","binNumber":"AT2","name":"B","classification":"TS","intensity":"40","pressure":"1000","latitudeNumeric":1.0,"longitudeNumeric":2.0,"lastUpdate":"2026-09-01T15:00:00.000Z"}]}"#,
        )
        .unwrap();
        metas[0].advisory_num = "5".into();
        metas[0].wind_probs_34kt_kmz = "https://example.test/34.kmz".into();
        metas[0].earliest_arrival_kmz = "https://example.test/early.kmz".into();
        metas
    }

    fn to_phase2(clock: &FakeClock, net: &mut FakeNet, metas: Vec<StormMeta>) -> NhcFetchState {
        let mut state = NhcFetchState::with_clock(clock.clone());
        state.start_with(net);
        net.respond(NET_ID_CURRENT_STORMS, NetPoll::Done(Ok(b"{}".to_vec())));
        assert!(matches!(
            state.poll_with(net),
            Some(Ok(NhcPoll::Metadata(_)))
        ));
        state.accept_metadata_with(net, metas, unsettled());
        state
    }

    fn handoff(state: &mut NhcFetchState, net: &mut FakeNet) -> NhcPhase2Input {
        // Settling happens on one poll; the handoff on the next.
        let first = state.poll_with(net);
        let second = if first.is_none() {
            state.poll_with(net)
        } else {
            first
        };
        match second {
            Some(Ok(NhcPoll::Phase2(input))) => input,
            _ => panic!("expected the phase-two handoff"),
        }
    }

    #[test]
    fn oversized_gis_and_kmz_bodies_settle_without_reaching_the_parser() {
        let clock = FakeClock::new();
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::with_clock(clock.clone());
        state.start_with(&mut net);
        net.respond(NET_ID_CURRENT_STORMS, NetPoll::Done(Ok(b"{}".to_vec())));
        net.respond(
            "nhc-gis-7",
            NetPoll::Done(Ok(vec![0; MAX_LAYER_RESPONSE_BYTES + 1])),
        );
        let Some(Ok(NhcPoll::Metadata(meta))) = state.poll_with(&mut net) else {
            panic!("expected the metadata handoff");
        };
        let GisPhase1::Settled(miss @ LayerMiss::Failed(_)) = meta.gis_cone else {
            panic!("oversized GIS must fail before parsing");
        };
        state.accept_metadata_with(
            &mut net,
            metas_with_kmz(),
            [
                GisMeta::Settled(miss),
                GisMeta::NotSettled,
                GisMeta::NotSettled,
                GisMeta::NotSettled,
            ],
        );
        net.respond(
            "nhc-kmz-windprob-34",
            NetPoll::Done(Ok(vec![0; MAX_LAYER_RESPONSE_BYTES + 1])),
        );
        clock.advance(AFTER);
        let input = handoff(&mut state, &mut net);
        assert!(
            matches!(&input.gis[0], GisInput::Settled(LayerMiss::Failed(why)) if why.contains("byte cap"))
        );
        assert!(input.kmz.iter().any(|(source, body)| {
            source.product == NhcProduct::WindProb34
                && matches!(body, Err(LayerMiss::Failed(why)) if why.contains("byte cap"))
        }));
    }

    #[test]
    fn pending_and_missing_layers_settle_failed_at_the_transport_deadline() {
        let clock = FakeClock::new();
        let mut net = FakeNet::default();
        let mut state = to_phase2(&clock, &mut net, metas_with_kmz());
        // One GIS layer vanished from the transport (Missing), the rest hang.
        net.evict("nhc-gis-6");
        clock.advance(BEFORE);
        assert!(state.poll_with(&mut net).is_none());
        assert!(state.is_fetching() && !state.is_awaiting_phase2());
        clock.advance(AFTER - BEFORE);
        let input = handoff(&mut state, &mut net);
        for g in &input.gis {
            assert!(
                matches!(g, GisInput::Settled(LayerMiss::Failed(why)) if why.contains("timed out")),
            );
        }
        assert_eq!(input.kmz.len(), 2);
        for (_, bytes) in &input.kmz {
            assert!(matches!(bytes, Err(LayerMiss::Failed(why)) if why.contains("timed out")));
        }
        assert!(net.cancelled.contains(&"nhc-kmz-windprob-34".to_string()));
    }

    #[test]
    fn a_response_that_lands_with_the_deadline_is_kept() {
        let clock = FakeClock::new();
        let mut net = FakeNet::default();
        let mut state = to_phase2(&clock, &mut net, metas_with_kmz());
        net.respond("nhc-gis-5", NetPoll::Done(Ok(b"{}".to_vec())));
        net.respond("nhc-kmz-windprob-34", NetPoll::Done(Ok(b"kmz".to_vec())));
        clock.advance(AFTER);
        let input = handoff(&mut state, &mut net);
        assert!(matches!(&input.gis[2], GisInput::Raw(b) if b.as_bytes() == b"{}"));
        assert!(
            input
                .kmz
                .iter()
                .any(|(s, b)| s.product == NhcProduct::WindProb34 && b.is_ok())
        );
        assert!(
            input
                .kmz
                .iter()
                .any(|(s, b)| s.product == NhcProduct::EarliestArrival && b.is_err())
        );
    }

    #[test]
    fn unanswered_current_storms_fails_the_cycle_instead_of_hanging() {
        let clock = FakeClock::new();
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::with_clock(clock.clone());
        state.start_with(&mut net);
        clock.advance(BEFORE);
        assert!(state.poll_with(&mut net).is_none());
        assert!(state.is_fetching());
        clock.advance(AFTER - BEFORE);
        assert!(state.poll_with(&mut net).is_none());
        assert!(matches!(state.poll_with(&mut net), Some(Err(_))));
        assert!(!state.is_fetching());
        for id in phase_one_net_ids() {
            assert!(!net.live.contains(&id), "{id} still live");
        }
    }

    #[test]
    fn gis_presence_check_does_not_copy_a_finished_body_or_refire_it() {
        let clock = FakeClock::new();
        let mut net = FakeNet::default();
        let mut state = NhcFetchState::with_clock(clock.clone());
        state.start_with(&mut net);
        net.respond(NET_ID_CURRENT_STORMS, NetPoll::Done(Ok(b"{}".to_vec())));
        state.poll_with(&mut net);
        net.respond("nhc-gis-7", NetPoll::Done(Ok(vec![b'x'; 1024])));
        net.evict("nhc-gis-6");
        let (copies, fired) = (net.body_copies, net.fired.len());
        state.accept_metadata_with(&mut net, vec![], unsettled());
        assert_eq!(net.body_copies, copies, "presence check copied a body");
        // Only the evicted layer is fired again.
        assert_eq!(net.fired.len(), fired + 1);
        assert_eq!(net.fired.last().unwrap().0, "nhc-gis-6");
    }

    #[test]
    fn basin_wide_and_unverifiable_sources_are_never_retained() {
        let src = |product, scope| LayerSource {
            product,
            scope,
            url: "https://example.test/x.kmz".into(),
            advisory: Some("5".into()),
            issued: Some("2026-09-01T15:00:00Z".into()),
        };
        let storm = || LayerScope::Storm {
            id: "al022026".into(),
        };
        for product in [
            NhcProduct::WindProb34,
            NhcProduct::WindProb50,
            NhcProduct::WindProb64,
            NhcProduct::Gis(7),
            NhcProduct::GisSet,
        ] {
            let s = src(product, storm());
            assert!(!s.has_verified_provenance());
            assert!(!s.same_provenance(&s.clone()));
        }
        let basin = src(NhcProduct::EarliestArrival, LayerScope::Basin);
        assert!(!basin.has_verified_provenance());
        let arrival = src(NhcProduct::MostLikelyArrival, storm());
        assert!(arrival.same_provenance(&arrival.clone()));
    }

    #[test]
    fn wind_prob_requests_carry_basin_scope_without_a_storm_advisory() {
        let metas = metas_with_kmz();
        let wind = kmz_source(NhcProduct::WindProb34, &metas[0], "u");
        assert_eq!(wind.scope, LayerScope::Basin);
        assert!(wind.advisory.is_none() && wind.issued.is_none());
        // The storm's own advisory and lastUpdate are not the product's.
        let arrival = kmz_source(NhcProduct::EarliestArrival, &metas[0], "u");
        assert!(arrival.advisory.is_none() && arrival.issued.is_none());
        assert!(!arrival.has_verified_provenance());
    }

    fn arrival_layer(kml: &str) -> LayerState {
        let source = LayerSource {
            product: NhcProduct::EarliestArrival,
            scope: LayerScope::Storm {
                id: "al022026".into(),
            },
            url: "u".into(),
            advisory: Some("5".into()),
            issued: Some("t".into()),
        };
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            w.start_file("a.kml", zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut w, kml.as_bytes()).unwrap();
            w.finish().unwrap();
        }
        let body = NetBody::from(buf.into_inner());
        kmz_layer(&source, &Ok(body), parse_arrival_kml_checked).1
    }

    #[test]
    fn valid_empty_kml_needs_an_accepted_namespace() {
        for kml in [
            "<kml/>".to_string(),
            "<kml></kml>".to_string(),
            r#"<kml xmlns="urn:foreign"/>"#.to_string(),
            r#"<kml xmlns="http://example.test/kml/2.2"><Document/></kml>"#.to_string(),
        ] {
            match arrival_layer(&kml).outcome {
                LayerOutcome::Failed { why, .. } => assert!(why.contains("namespace"), "{why}"),
                other => panic!("{kml}: {other:?}"),
            }
        }
        for ns in [
            NS,
            "http://earth.google.com/kml/2.0",
            "http://earth.google.com/kml/2.1",
            "http://earth.google.com/kml/2.2",
        ] {
            let layer = arrival_layer(&format!(r#"<kml xmlns="{ns}"/>"#));
            assert!(matches!(layer.outcome, LayerOutcome::Fresh(_)), "{ns}");
        }
        // Real content is unaffected by the namespace rule.
        let placemark = "<Placemark><name>a</name><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark>";
        let layer = arrival_layer(&format!("<kml>{placemark}</kml>"));
        assert!(matches!(layer.outcome, LayerOutcome::Fresh(_)));
    }

    #[test]
    fn shared_body_reads_the_same_bytes_without_a_copy_of_the_wrapper() {
        let body = NetBody::from(vec![1, 2, 3]);
        assert_eq!((body.len(), body.is_empty()), (3, false));
        assert_eq!(body.as_ref(), &[1, 2, 3]);
        // The default shared poll hands the owned buffer through unchanged.
        let mut net = FakeNet::default();
        net.get("id", "u", &[]);
        net.respond("id", NetPoll::Done(Ok(vec![9, 8])));
        match net.poll_shared("id") {
            NetPoll::Done(Ok(b)) => assert_eq!(b.as_bytes(), [9, 8]),
            _ => panic!("expected a body"),
        }
        assert!(matches!(net.poll_shared("gone"), NetPoll::Missing));
    }
}
