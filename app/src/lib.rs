//! rustywx — NEXRAD radar scope viewer built on the Ply engine.
//!
//! Stage 1: synthetic scope with pan/zoom and keyboard controls.

pub  mod adeck;
pub mod adeck_fetch;
pub mod adeck_style;
pub mod alerts;
pub mod background_work;
pub mod borders;
pub mod cache;
pub mod cities;
pub mod colors;
pub mod data;
pub mod dealias;
pub mod demo;
pub mod forecast;
pub mod geo;
pub mod kdp;
pub mod location;
pub mod melting_layer;
pub mod model;
pub mod net_port;
pub mod nhc;
pub mod nonmet;
pub mod parse_frame;
pub mod rle;
pub mod scope;
pub mod settings;
pub mod state;
pub mod system_location;
pub mod widgets;
