//! Map legend for tropical model guidance.

use crate::adeck_style::{self, WindCategory};
use crate::widgets::{ChartWidget, SYMBOL_FONT, glass_panel, nf};
use ply_engine::prelude::*;
use ply_engine::render_commands::{RenderCommand, RenderCommandConfig};

pub const WIDTH: f32 = 196.0;
pub const GAP_PX: f32 = 8.0;
pub const CONTENT_W: f32 = WIDTH - 2.0 * 8.0;
pub const CAVEAT: &str = "May differ from NHC products.";
pub const ATTRIBUTION: &str = "Source: NOAA/NHC ATCF";
pub const CONSULT: &str = "Consult nhc.noaa.gov";
/// Maximum measured stress-matrix height is 433.8 px (OpenDyslexic at 1.25x).
/// Round up and allow at least 8 px for measurement variation.
pub const FULL_HEIGHT_BOUND: f32 = 442.0;
/// Maximum measured stress-matrix height is 161.8 px (OpenDyslexic at 1.25x).
/// Round up and allow at least 8 px for measurement variation.
pub const COMPACT_HEIGHT_BOUND: f32 = 170.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewKey {
    pub w: f32,
    pub h: f32,
    pub dyslexic: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlotMetrics {
    pub key: ViewKey,
    pub y: f32,
    pub h: f32,
}

pub fn decide(prev: Option<SlotMetrics>, key: ViewKey, is_mobile: bool) -> Option<LegendMode> {
    let prev = prev.filter(|p| p.key == key && p.y.is_finite() && p.h.is_finite() && p.h > 0.0)?;
    let avail = prev.h - 2.0 * GAP_PX;
    if !is_mobile && avail >= FULL_HEIGHT_BOUND {
        Some(LegendMode::Full)
    } else if avail >= COMPACT_HEIGHT_BOUND {
        Some(LegendMode::Compact)
    } else {
        None
    }
}

pub struct LegendDraw {
    pub mode: LegendMode,
    pub cycle_line: String,
    pub cycle_stale: bool,
    pub age_line: String,
    pub fetch_stale: bool,
    pub ofcl_state: adeck_style::OfficialLegendState,
}

pub fn map_slot(
    ui: &mut Ui<'_, ChartWidget>,
    loading: bool,
    color: i32,
    mono: &'static FontAsset,
    legend: Option<&LegendDraw>,
) {
    ui.element()
        .id("map-area")
        .width(grow!())
        .height(grow!())
        .overflow(|o| o.clip())
        .layout(|l| l.direction(TopToBottom).align(Left, Bottom))
        .children(|ui| {
            if loading {
                ui.element()
                    .id("radar-loading")
                    .width(grow!())
                    .height(grow!())
                    .floating(|f| f.attach_parent().anchor((Left, Top), (Left, Top)))
                    .layout(|l| l.gap(8).align(CenterX, CenterY))
                    .children(|ui| {
                        ui.text(nf::RADAR, |t| {
                            t.font_size(18).font(&SYMBOL_FONT).color(color)
                        });
                        ui.text("Loading radar data…", |t| {
                            t.font_size(18).font(mono).color(color)
                        });
                    });
            }
            ui.element().width(grow!()).height(grow!()).empty();
            if let Some(legend) = legend {
                ui.element()
                    .id("model-legend-slot")
                    .width(fit!())
                    .height(fit!())
                    .overflow(|o| o.clip())
                    .layout(|l| l.padding((8, 0, 8, 8)))
                    .children(|ui| {
                        draw(
                            ui,
                            legend.mode,
                            &legend.cycle_line,
                            legend.cycle_stale,
                            &legend.age_line,
                            legend.fetch_stale,
                            legend.ofcl_state,
                        )
                    });
            }
        });
}

fn within_edge(edge: f32, limit: f32) -> bool {
    edge <= limit + 0.001
}

pub fn finish(
    ui: &Ui<'_, ChartWidget>,
    cmds: &mut Vec<RenderCommand<ChartWidget>>,
    key: ViewKey,
    prev: Option<SlotMetrics>,
    decided: Option<LegendMode>,
) -> Option<SlotMetrics> {
    let map = ui.bounding_box("map-area");
    let current = map.map(|b| SlotMetrics {
        key,
        y: b.y,
        h: b.height,
    });
    let valid = decided.is_some()
        && current
            .zip(prev)
            .is_some_and(|(a, b)| (a.y - b.y).abs() <= 0.5 && (a.h - b.h).abs() <= 0.5)
        && map
            .zip(ui.bounding_box("model-legend"))
            .is_some_and(|(map, panel)| {
                within_edge(map.y + GAP_PX, panel.y)
                    && within_edge(panel.y + panel.height, map.y + map.height - GAP_PX)
                    && within_edge(map.x, panel.x)
                    && within_edge(panel.x + panel.width, map.x + map.width)
            });
    if !valid {
        let id = Id::new("model-legend-slot").id;
        let mut depth = 0usize;
        cmds.retain(|cmd| {
            if depth == 0 {
                if cmd.id == id && matches!(cmd.config, RenderCommandConfig::ScissorStart()) {
                    depth = 1;
                    return false;
                }
                true
            } else {
                match cmd.config {
                    RenderCommandConfig::ScissorStart() => depth += 1,
                    RenderCommandConfig::ScissorEnd() => depth -= 1,
                    _ => {}
                }
                false
            }
        });
    }
    current
}

const TEXT: u32 = 0xE8E0DC;
const MUTED: u32 = 0x9E9590;
const WARN: u32 = 0xFFC140;

/// Which legend layout to draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegendMode {
    /// Every row: wind-category swatches, OFCL/GIS/CARQ keys, the
    /// per-model-group dash-pattern key, freshness, and the full
    /// disclaimer/attribution block.
    Full,
    /// Only the safety-critical rows (review S10 item 3): the freshness
    /// lines from review S1 (cycle age / fetch age) and the OFCL-state text
    /// from review S4, plus the short "not an official forecast" warning.
    /// Everything else — wind-category swatches, the GIS/CARQ rows, the
    /// per-model dash key, and the consult line — is dropped to fit
    /// a short or mobile window. The source line remains.
    Compact,
}

#[allow(clippy::too_many_arguments)]
pub fn draw(
    ui: &mut Ui<'_, ChartWidget>,
    mode: LegendMode,
    cycle_line: &str,
    cycle_stale: bool,
    age_line: &str,
    fetch_stale: bool,
    // Which of the three OFCL states applies this frame (review L1 +
    // fix-round Important 4; `adeck_style::OfficialLegendState` doc
    // explains why two states aren't enough). Callers compute this from
    // `adeck_style::official_legend_state(any_official_track_shown(...),
    // any_official_suppressed_by_gis(...))`, not from
    // `StormGuidance::has_official` (a cycle-selection flag from review
    // S8, which can disagree with what's actually drawn).
    ofcl_state: adeck_style::OfficialLegendState,
) {
    glass_panel::glass(
        ui.element()
            .id("model-legend")
            .width(fixed!(WIDTH))
            .height(fit!()),
    )
    .layout(|l| l.direction(TopToBottom).padding(8).gap(3))
    .children(|ui| {
        ui.element()
            .width(grow!())
            .height(fit!())
            .layout(|l| l.direction(LeftToRight).gap(6).align(Left, CenterY))
            .children(|ui| {
                ui.text(nf::HURRICANE, |t| {
                    t.font_size(12).font(&SYMBOL_FONT).color(0x0dc5b8)
                });
                ui.text("Model tracks", |t| t.font_size(12).color(TEXT));
            });

        if mode == LegendMode::Full {
            for cat in WindCategory::LEGEND {
                swatch_row(ui, cat.hex(), 4.0, cat.label());
            }
        }

        if ofcl_state == adeck_style::OfficialLegendState::Drawn && mode == LegendMode::Full {
            // Matches how OFCL is actually drawn on the map — wind-coloured
            // with a dark outline (review S4's "swatch mismatch"). Shown as
            // a few adjacent wind-category segments rather than one solid
            // fill (fix-round Important 5: a single Cat 3 block was
            // indistinguishable from the plain Cat 3 row above it), using a
            // lighter outline than the map's own (the legend panel's
            // background is itself dark, so the map's dark outline would be
            // invisible here).
            outlined_swatch_row(
                ui,
                &adeck_style::OFFICIAL_SWATCH_SEGMENTS.map(WindCategory::hex),
                adeck_style::official_outline_legend_hex(),
                adeck_style::official_legend_label(ofcl_state),
            );
        } else {
            // Review L1 + fix-round Important 4: distinct text for "OFCL
            // genuinely absent this cycle" vs. "OFCL exists but is shown as
            // the NHC advisory track instead" — conflating them into one
            // "not drawn" state let the legend claim "No OFCL" directly
            // above a row that implies an official forecast *is* shown.
            // Review S10: this plain-text form (as opposed to the outlined
            // swatch above) is also what `Compact` mode shows even when
            // `Drawn` — the OFCL-state text itself is kept in both modes
            // (it's one of the safety-critical rows), only its fancier
            // swatch rendering is full-mode-only.
            ui.text(adeck_style::official_legend_label(ofcl_state), |t| {
                t.font_size(10).color(MUTED)
            });
        }

        if mode == LegendMode::Full {
            // Split into track and cone (fix-round Important 5: one row
            // with a violet swatch was wrong for the cone, which
            // `draw_nhc_overlays` actually draws in translucent white).
            swatch_row(
                ui,
                adeck_style::rgb_hex(adeck_style::GIS_ADVISORY_RGB),
                2.0,
                "NHC advisory track",
            );
            swatch_row(ui, 0xFFFFFF, 2.0, "NHC advisory cone");
            swatch_row(ui, 0xB0B0B0, 2.0, "CARQ  past track");
            // Review S11 item 3: each default-visible model group's own
            // dash pattern, so the legend key matches what's really drawn
            // on the map rather than implying every model line looks the
            // same. (L15 — matching the real line *width* — stays out of
            // scope; only the dash pattern is updated here.)
            for group in adeck_style::MODEL_GROUP_LEGEND_ORDER {
                let Some(label) = adeck_style::model_group_legend_label(group) else {
                    continue;
                };
                let dash = adeck_style::track_style(group).dash;
                dash_swatch_row(ui, dash, label);
            }
        }

        // Review S1/S10: freshness is safety-critical, so these two lines
        // are shown in every mode, not just `Full`.
        ui.text(cycle_line, |t| {
            t.font_size(10)
                .color(if cycle_stale { WARN } else { MUTED })
        });
        ui.text(age_line, |t| {
            t.font_size(10)
                .color(if fetch_stale { WARN } else { MUTED })
        });
        ui.text("Guidance only.", |t| t.font_size(10).color(WARN));
        ui.text("Not an official forecast.", |t| t.font_size(10).color(WARN));
        // Review L1 fix-round follow-up: the ATCF README itself warns the
        // files "can differ from information issued in official NHC
        // products" (`docs/research/spaghetti-models.md` section 4's
        // source) — shown in both modes, alongside the other two
        // safety-critical caveats above, since it's the same category of
        // warning (what the models are, not just that they exist).
        ui.text(CAVEAT, |t| t.font_size(10).color(WARN));

        // Review L1: the full disclaimer and "Source: NOAA/NHC" credit
        // only live in the Tropical card, which can be closed or sit
        // off-screen on mobile while the map (and this legend) stay
        // visible. Full mode keeps both lines; Compact mode (review S10)
        // keeps just the source credit — attribution the legend shouldn't
        // drop entirely even on a short or mobile window (review N12) —
        // and drops only the secondary "consult" pointer to save space.
        ui.text(ATTRIBUTION, |t| t.font_size(10).color(MUTED));
        if mode == LegendMode::Full {
            ui.text(CONSULT, |t| t.font_size(10).color(MUTED));
        }
    });
}

fn swatch_row(ui: &mut Ui<'_, ChartWidget>, color: u32, thickness: f32, label: &str) {
    ui.element()
        .width(grow!())
        .height(fixed!(13.0))
        .layout(|l| l.direction(LeftToRight).gap(6).align(Left, CenterY))
        .children(|ui| {
            ui.element()
                .width(fixed!(18.0))
                .height(fixed!(thickness))
                .background_color(color)
                .empty();
            ui.text(label, |t| t.font_size(10).color(TEXT));
        });
}

/// Like `swatch_row`, but the swatch is a row of adjacent `fills` segments
/// inside a 2 px border of `outline` — used only for the OFCL row, so the
/// legend matches how OFCL is really drawn: a wind-coloured line (varying
/// by segment) with an outline underneath it (review S4's "swatch
/// mismatch"; the solid single-colour swatches this replaces matched
/// neither the colour variation nor the outline-plus-fill structure).
fn outlined_swatch_row(ui: &mut Ui<'_, ChartWidget>, fills: &[u32], outline: u32, label: &str) {
    ui.element()
        .width(grow!())
        .height(fixed!(13.0))
        .layout(|l| l.direction(LeftToRight).gap(6).align(Left, CenterY))
        .children(|ui| {
            ui.element()
                .width(fixed!(22.0))
                .height(fixed!(8.0))
                .background_color(outline)
                .layout(|l| l.direction(LeftToRight).padding(2).gap(1))
                .children(|ui| {
                    for &fill in fills {
                        ui.element()
                            .width(grow!())
                            .height(fixed!(4.0))
                            .background_color(fill)
                            .empty();
                    }
                });
            ui.text(label, |t| t.font_size(10).color(TEXT));
        });
}

/// Like `swatch_row`, but the swatch previews `dash`'s real on/off pattern
/// (review S11 item 3) instead of one solid bar: `adeck_style::
/// dash_preview_segments` tiles the pattern across a fixed preview width as
/// alternating (length, is_on) pieces, and this lays each piece out as its
/// own fixed-width element — a transparent one for "off", so the panel's own
/// background shows through as the gap — in the same `LeftToRight` row the
/// "on" pieces sit in, with no absolute positioning needed.
fn dash_swatch_row(
    ui: &mut Ui<'_, ChartWidget>,
    dash: Option<adeck_style::DashPattern>,
    label: &str,
) {
    const PREVIEW_PX: f32 = 28.0;
    let segments = adeck_style::dash_preview_segments(dash, PREVIEW_PX);
    ui.element()
        .width(grow!())
        .height(fixed!(13.0))
        .layout(|l| l.direction(LeftToRight).gap(6).align(Left, CenterY))
        .children(|ui| {
            ui.element()
                .width(fixed!(PREVIEW_PX))
                .height(fixed!(13.0))
                .layout(|l| l.direction(LeftToRight).align(Left, CenterY))
                .children(|ui| {
                    for (len, on) in segments {
                        let mut el = ui.element().width(fixed!(len)).height(fixed!(2.0));
                        if on {
                            el = el.background_color(TEXT);
                        }
                        el.empty();
                    }
                });
            ui.text(label, |t| t.font_size(10).color(TEXT));
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ply_engine::math::Dimensions;

    static MONO_FONT: FontAsset = FontAsset::Bytes {
        file_name: "Inter-Regular.ttf",
        data: include_bytes!("../../assets/fonts/Inter-Regular.ttf"),
    };

    // Mirrors macroquad's zero-spacing measurement for the bundled legend fonts.
    fn real_measure(
        dyslexic: bool,
        dpi: f32,
    ) -> impl Fn(&str, &ply_engine::text::TextConfig) -> Dimensions {
        let regular: &[u8] = if dyslexic {
            include_bytes!("../../assets/fonts/OpenDyslexicNerdFont-Regular.otf")
        } else {
            include_bytes!("../../assets/fonts/Inter-Regular.ttf")
        };
        let regular = fontdue::Font::from_bytes(regular, fontdue::FontSettings::default()).unwrap();
        let mono = fontdue::Font::from_bytes(
            include_bytes!("../../assets/fonts/Inter-Regular.ttf") as &[u8],
            fontdue::FontSettings::default(),
        )
        .unwrap();
        let symbols = fontdue::Font::from_bytes(
            include_bytes!("../../assets/fonts/SymbolsNerdFontMono-Regular.ttf") as &[u8],
            fontdue::FontSettings::default(),
        )
        .unwrap();
        move |text, config| {
            assert_eq!(config.letter_spacing, 0);
            let font = if config
                .font_asset
                .is_some_and(|asset| std::ptr::eq(asset, &SYMBOL_FONT))
            {
                &symbols
            } else if config
                .font_asset
                .is_some_and(|asset| std::ptr::eq(asset, &MONO_FONT))
            {
                &mono
            } else {
                &regular
            };
            let size = (f32::from(config.font_size) * dpi).ceil();
            let width = text
                .chars()
                .map(|c| font.metrics(c, size).advance_width)
                .sum::<f32>()
                / dpi;
            let (min_y, max_y) = "Xig"
                .chars()
                .map(|c| font.metrics(c, size))
                .fold((i32::MAX, i32::MIN), |(lo, hi), m| {
                    (lo.min(m.ymin), hi.max(m.ymin + m.height as i32))
                });
            Dimensions::new(width, (max_y - min_y) as f32 / dpi)
        }
    }

    fn fits(
        text: &str,
        budget: f32,
        measure: &impl Fn(&str, &ply_engine::text::TextConfig) -> Dimensions,
    ) -> bool {
        let mut config = ply_engine::text::TextConfig::default();
        config.font_size = 10;
        measure(text, &config).width <= budget
    }

    #[test]
    fn bundled_font_widths_and_official_labels_fit() {
        for dyslexic in [false, true] {
            for dpi in [1.0, 1.25, 1.5, 2.0] {
                let measure = real_measure(dyslexic, dpi);
                assert!(fits(CAVEAT, CONTENT_W, &measure));
                if dpi == 1.0 {
                    let mut config = ply_engine::text::TextConfig::default();
                    config.font_size = 10;
                    let expected = if dyslexic { 163.4 } else { 146.6 };
                    let old_expected = if dyslexic { 203.8 } else { 181.4 };
                    assert!((measure(CAVEAT, &config).width - expected).abs() < 1.0);
                    assert!(
                        (measure("May differ from official NHC products.", &config).width
                            - old_expected)
                            .abs()
                            < 1.0
                    );
                }
                assert!(!fits(
                    "May differ from official NHC products.",
                    CONTENT_W,
                    &measure
                ));
                let trap = "WWWW WWWW WWWW WWWW WWWW WWWW";
                assert!(trap.chars().count() <= 32);
                assert!(!fits(trap, CONTENT_W, &measure));
                for state in [
                    adeck_style::OfficialLegendState::Drawn,
                    adeck_style::OfficialLegendState::SuppressedForGis,
                    adeck_style::OfficialLegendState::NotIssued,
                    adeck_style::OfficialLegendState::AdvisoryTrackOnly,
                ] {
                    let budget = if state == adeck_style::OfficialLegendState::Drawn {
                        CONTENT_W - 22.0 - 6.0
                    } else {
                        CONTENT_W
                    };
                    assert!(
                        fits(adeck_style::official_legend_label(state), budget, &measure),
                        "{state:?}, dyslexic={dyslexic}, dpi={dpi}"
                    );
                }
            }
        }
    }

    fn measured_frame(
        mode: LegendMode,
        state: adeck_style::OfficialLegendState,
        cycle: &str,
        dyslexic: bool,
        dpi: f32,
        near_threshold: bool,
    ) -> (
        ply_engine::math::BoundingBox,
        Vec<RenderCommand<ChartWidget>>,
    ) {
        let k = ViewKey {
            w: 1200.0,
            h: if near_threshold {
                (match mode {
                    LegendMode::Full => FULL_HEIGHT_BOUND,
                    LegendMode::Compact => COMPACT_HEIGHT_BOUND,
                }) + 2.0 * GAP_PX
            } else {
                960.0
            },
            dyslexic,
        };
        let mut ply = Ply::<ChartWidget>::new_headless(Dimensions::new(k.w, k.h));
        ply.set_measure_text_function(real_measure(dyslexic, dpi));
        let previous = Some(SlotMetrics {
            key: k,
            y: 0.0,
            h: k.h,
        });
        let decided = if near_threshold {
            decide(previous, k, mode == LegendMode::Compact)
        } else {
            Some(mode)
        };
        assert_eq!(decided, Some(mode));
        let data = LegendDraw {
            mode: decided.unwrap(),
            cycle_line: cycle.into(),
            cycle_stale: true,
            age_line: "checked 123 h 59 min ago (stale)".into(),
            fetch_stale: true,
            ofcl_state: state,
        };
        let mut ui = ply.begin();
        ui.element()
            .width(grow!())
            .height(grow!())
            .layout(|l| l.direction(TopToBottom))
            .children(|ui| {
                map_slot(ui, false, 0xffffff, &SYMBOL_FONT, Some(&data));
            });
        let mut commands = ui.eval();
        let panel = ui.bounding_box("model-legend").unwrap();
        finish(&ui, &mut commands, k, previous, decided);
        assert!(
            has_legend(&commands),
            "panel={panel:?} map={previous:?} mode={mode:?}"
        );
        (panel, commands)
    }

    fn fragments<'a>(
        commands: &'a [RenderCommand<ChartWidget>],
        text: &str,
    ) -> Vec<&'a RenderCommand<ChartWidget>> {
        let words: Vec<_> = text.split_whitespace().collect();
        let mut selected = Vec::new();
        let mut index = 0;
        for command in commands {
            if let RenderCommandConfig::Text(t) = &command.config {
                let part: Vec<_> = t.text.split_whitespace().collect();
                if !part.is_empty() && words.get(index..index + part.len()) == Some(part.as_slice())
                {
                    index += part.len();
                    selected.push(command);
                    if index == words.len() {
                        break;
                    }
                } else if index > 0 {
                    panic!("missing fragment of {text:?}");
                }
            }
        }
        assert_eq!(index, words.len(), "missing text {text:?}");
        selected
    }

    #[test]
    fn real_layout_preserves_fixed_and_wrapped_rows() {
        let now = crate::adeck::cycle_time_unix(2026101012).unwrap() + 123 * 3600 + 59 * 60;
        let (cycle, stale) = adeck_style::cycle_freshness_line(2026101012, true, now);
        let cycle = adeck_style::stale_suffix(&cycle, stale);
        for dyslexic in [false, true] {
            for dpi in [1.0, 1.25, 1.5, 2.0] {
                for mode in [LegendMode::Full, LegendMode::Compact] {
                    for state in [
                        adeck_style::OfficialLegendState::Drawn,
                        adeck_style::OfficialLegendState::SuppressedForGis,
                        adeck_style::OfficialLegendState::NotIssued,
                        adeck_style::OfficialLegendState::AdvisoryTrackOnly,
                    ] {
                        let (baseline, _) =
                            measured_frame(mode, state, "cycle", dyslexic, dpi, false);
                        let (panel, commands) =
                            measured_frame(mode, state, &cycle, dyslexic, dpi, true);
                        for text in [
                            "Model tracks",
                            CAVEAT,
                            ATTRIBUTION,
                            "Guidance only.",
                            "Not an official forecast.",
                            adeck_style::official_legend_label(state),
                        ] {
                            assert_eq!(
                                fragments(&commands, text).len(),
                                1,
                                "{text:?} {mode:?} {state:?} {dyslexic} {dpi}"
                            );
                        }
                        if mode == LegendMode::Full {
                            assert_eq!(fragments(&commands, CONSULT).len(), 1);
                            for text in [
                                "NHC advisory track",
                                "NHC advisory cone",
                                "CARQ  past track",
                            ] {
                                assert_eq!(fragments(&commands, text).len(), 1, "{text:?}");
                            }
                            for cat in WindCategory::LEGEND {
                                assert_eq!(fragments(&commands, cat.label()).len(), 1);
                            }
                            for group in adeck_style::MODEL_GROUP_LEGEND_ORDER {
                                if let Some(label) = adeck_style::model_group_legend_label(group) {
                                    assert_eq!(fragments(&commands, label).len(), 1);
                                }
                            }
                        } else {
                            assert!(!commands.iter().any(|c| matches!(&c.config, RenderCommandConfig::Text(t) if t.text == CONSULT)));
                        }
                        let (trap_panel, trap_commands) = measured_frame(
                            mode,
                            state,
                            "WWWW WWWW WWWW WWWW WWWW WWWW",
                            dyslexic,
                            dpi,
                            true,
                        );
                        let bound = match mode {
                            LegendMode::Full => FULL_HEIGHT_BOUND,
                            LegendMode::Compact => COMPACT_HEIGHT_BOUND,
                        };
                        assert!(
                            panel.height <= bound,
                            "{mode:?} {state:?} dyslexic={dyslexic} dpi={dpi}: {} > {bound}",
                            panel.height
                        );
                        assert!(
                            trap_panel.height <= bound,
                            "{mode:?} {state:?} dyslexic={dyslexic} dpi={dpi}: {} > {bound}",
                            trap_panel.height
                        );
                        let trap_lines = fragments(&trap_commands, "WWWW WWWW WWWW WWWW WWWW WWWW");
                        assert!(trap_lines.len() >= 2);
                        for command in trap_lines {
                            assert!(
                                command.bounding_box.x + command.bounding_box.width
                                    <= trap_panel.x + WIDTH - 8.0 + 0.1
                            );
                        }
                        let age_lines = fragments(&commands, "checked 123 h 59 min ago (stale)");
                        assert!(!age_lines.is_empty());
                        let lines = fragments(&commands, &cycle);
                        assert!(lines.len() >= 2);
                        let mut config = ply_engine::text::TextConfig::default();
                        config.font_size = 10;
                        let height = real_measure(dyslexic, dpi)("Xig", &config).height;
                        for pair in lines.windows(2) {
                            assert!(
                                (pair[1].bounding_box.y - pair[0].bounding_box.y - height).abs()
                                    <= 1.0
                            );
                        }
                        assert!(
                            (panel.height - baseline.height - (lines.len() - 1) as f32 * height)
                                .abs()
                                <= 1.0,
                            "panel {} baseline {} lines {} height {}",
                            panel.height,
                            baseline.height,
                            lines.len(),
                            height
                        );
                        for command in &commands {
                            if matches!(command.config, RenderCommandConfig::Text(_)) {
                                let b = command.bounding_box;
                                assert!(
                                    b.x >= panel.x + 8.0 - 0.1
                                        && b.x + b.width <= panel.x + WIDTH - 8.0 + 0.1,
                                    "{command:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn key(w: f32, h: f32) -> ViewKey {
        ViewKey {
            w,
            h,
            dyslexic: false,
        }
    }
    fn legend(mode: LegendMode) -> LegendDraw {
        LegendDraw {
            mode,
            cycle_line: "cycle".into(),
            cycle_stale: false,
            age_line: "checked".into(),
            fetch_stale: false,
            ofcl_state: adeck_style::OfficialLegendState::Drawn,
        }
    }
    #[test]
    fn decisions_reject_stale_or_invalid_metrics_and_honor_edges() {
        let k = key(1200.0, 960.0);
        let slot = |h| Some(SlotMetrics { key: k, y: 40.0, h });
        assert_eq!(decide(None, k, false), None);
        for other in [
            key(1199.0, 960.0),
            key(1200.0, 959.0),
            ViewKey {
                dyslexic: true,
                ..k
            },
        ] {
            assert_eq!(decide(slot(900.0), other, false), None);
        }
        for h in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(decide(slot(h), k, false), None);
        }
        assert_eq!(
            decide(
                Some(SlotMetrics {
                    key: k,
                    y: f32::NAN,
                    h: 900.0
                }),
                k,
                false
            ),
            None
        );
        assert_eq!(
            decide(slot(FULL_HEIGHT_BOUND + 16.0), k, false),
            Some(LegendMode::Full)
        );
        assert_eq!(
            decide(slot(FULL_HEIGHT_BOUND + 15.0), k, false),
            Some(LegendMode::Compact)
        );
        assert_eq!(
            decide(slot(COMPACT_HEIGHT_BOUND + 16.0), k, false),
            Some(LegendMode::Compact)
        );
        assert_eq!(decide(slot(COMPACT_HEIGHT_BOUND + 15.0), k, false), None);
        assert_eq!(decide(slot(900.0), k, true), Some(LegendMode::Compact));
    }

    fn frame(
        ply: &mut Ply<ChartWidget>,
        k: ViewKey,
        prev: Option<SlotMetrics>,
        controls: f32,
        loading: bool,
        oversized: bool,
    ) -> (
        Option<SlotMetrics>,
        Option<ply_engine::math::BoundingBox>,
        Vec<RenderCommand<ChartWidget>>,
        Option<ply_engine::math::BoundingBox>,
    ) {
        let mode = decide(prev, k, k.w < 900.0);
        let data = mode.map(legend);
        let mut ui = ply.begin();
        ui.element()
            .width(grow!())
            .height(grow!())
            .layout(|l| l.direction(TopToBottom))
            .children(|ui| {
                ui.element()
                    .id("controls-bar")
                    .width(grow!())
                    .height(fixed!(controls))
                    .background_color(0x111111)
                    .empty();
                if oversized {
                    ui.element()
                        .id("map-area")
                        .width(grow!())
                        .height(grow!())
                        .overflow(|o| o.clip())
                        .layout(|l| l.direction(TopToBottom).align(Left, Bottom))
                        .children(|ui| {
                            ui.element().width(grow!()).height(grow!()).empty();
                            ui.element()
                                .id("model-legend-slot")
                                .width(fit!())
                                .height(fit!())
                                .overflow(|o| o.clip())
                                .layout(|l| l.padding((8, 0, 8, 8)))
                                .children(|ui| {
                                    ui.element()
                                        .id("model-legend")
                                        .width(fixed!(196.0))
                                        .height(fixed!(1000.0))
                                        .background_color(0x333333)
                                        .empty();
                                });
                        });
                } else {
                    map_slot(ui, loading, 0xFFFFFF, &MONO_FONT, data.as_ref());
                }
                ui.element()
                    .id("bottom-bar")
                    .width(grow!())
                    .height(fixed!(46.0))
                    .background_color(0x222222)
                    .empty();
            });
        let mut cmds = ui.eval();
        let original = cmds.clone();
        if mode.is_some() {
            assert!(has_legend(&original));
        }
        let panel = ui.bounding_box("model-legend");
        let skeleton = ui.bounding_box("radar-loading");
        let next = finish(&ui, &mut cmds, k, prev, mode);
        if !oversized && has_legend(&cmds) {
            let panel = panel.unwrap();
            let map = ui.bounding_box("map-area").unwrap();
            assert_eq!(panel.x - map.x, 8.0, "legend left inset");
            assert_eq!(
                map.y + map.height - (panel.y + panel.height),
                8.0,
                "legend bottom gap"
            );
        }
        if let Some(start) = original
            .iter()
            .position(|c| {
                c.id == Id::new("model-legend-slot").id
                    && matches!(c.config, RenderCommandConfig::ScissorStart())
            })
            .filter(|_| !has_legend(&cmds))
        {
            let mut depth = 0;
            let end = (start..original.len())
                .find(|&i| {
                    match original[i].config {
                        RenderCommandConfig::ScissorStart() => depth += 1,
                        RenderCommandConfig::ScissorEnd() => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })
                .unwrap();
            let expected: Vec<_> = original[..start]
                .iter()
                .chain(&original[end + 1..])
                .map(|c| format!("{c:?}"))
                .collect();
            let actual: Vec<_> = cmds.iter().map(|c| format!("{c:?}")).collect();
            assert_eq!(actual, expected);
        }
        assert_eq!(ui.bounding_box("bottom-bar").unwrap().y, k.h - 46.0);
        (next, panel, cmds, skeleton)
    }
    fn has_legend(cmds: &[RenderCommand<ChartWidget>]) -> bool {
        cmds.iter().any(|c| {
            c.id == Id::new("model-legend-slot").id
                && matches!(c.config, RenderCommandConfig::ScissorStart())
        })
    }
    #[test]
    fn fractional_edge_allows_rounding_but_not_overflow() {
        assert!(within_edge(828.3334 + 123.666664, 960.0 - GAP_PX));
        assert!(!within_edge(952.01, 960.0 - GAP_PX));
    }

    #[test]
    fn legend_fits_at_minimum_map_width() {
        let mut ply = Ply::<ChartWidget>::new_headless(Dimensions::new(204.0, 960.0));
        ply.set_measure_text_function(|text, config| {
            Dimensions::new(
                text.chars().count() as f32 * config.font_size as f32 * 0.5,
                config.font_size as f32 * 1.5,
            )
        });
        for (width, fits) in [(204.0, true), (203.0, false)] {
            let k = key(width, 960.0);
            ply.set_layout_dimensions(Dimensions::new(k.w, k.h));
            let (prev, _, _, _) = frame(&mut ply, k, None, 40.0, false, false);
            let (_, panel, cmds, _) = frame(&mut ply, k, prev, 40.0, false, false);
            assert!(panel.is_some());
            assert_eq!(has_legend(&cmds), fits);
        }
    }

    #[test]
    fn measured_layout_tracks_wrap_resize_and_suppression() {
        for (dyslexic, loading) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut ply = Ply::<ChartWidget>::new_headless(Dimensions::new(1200.0, 960.0));
            ply.set_measure_text_function(real_measure(dyslexic, 1.0));
            let k = ViewKey {
                dyslexic,
                ..key(1200.0, 960.0)
            };
            let (prev, _, cmds, skel1) = frame(&mut ply, k, None, 40.0, loading, false);
            assert!(!has_legend(&cmds));
            let (prev, panel, cmds, skel2) = frame(&mut ply, k, prev, 40.0, loading, false);
            assert!(has_legend(&cmds));
            let panel = panel.unwrap();
            assert!(panel.y >= 48.0 && panel.y + panel.height <= 906.0);
            if loading {
                assert!(cmds.iter().any(|command| matches!(
                    &command.config,
                    RenderCommandConfig::Text(text)
                        if text.text == "Loading radar data…"
                            && text.font_asset.is_some_and(|font| std::ptr::eq(font, &MONO_FONT))
                )));
                let (a, b) = (skel1.unwrap(), skel2.unwrap());
                assert_eq!((a.x, a.y, a.width, a.height), (b.x, b.y, b.width, b.height));
            }
            let (prev, _, cmds, _) = frame(&mut ply, k, prev, 70.0, loading, false);
            assert!(!has_legend(&cmds));
            let (prev, panel, cmds, _) = frame(&mut ply, k, prev, 70.0, loading, false);
            assert!(has_legend(&cmds));
            assert!(panel.unwrap().y >= 78.0);
            let short = ViewKey {
                dyslexic,
                ..key(1200.0, 480.0)
            };
            ply.set_layout_dimensions(Dimensions::new(short.w, short.h));
            let (prev, _, cmds, _) = frame(&mut ply, short, prev, 40.0, loading, false);
            assert!(!has_legend(&cmds));
            assert_eq!(decide(prev, short, false), Some(LegendMode::Compact));
            let (prev, _, cmds, _) = frame(&mut ply, short, prev, 40.0, loading, false);
            assert!(has_legend(&cmds));
            let (_, _, cmds, _) = frame(&mut ply, short, prev, 40.0, loading, true);
            assert!(!has_legend(&cmds));
            assert!(cmds.iter().any(|c| c.id == Id::new("controls-bar").id));
            assert!(cmds.iter().any(|c| c.id == Id::new("bottom-bar").id));
            let tiny = ViewKey {
                dyslexic,
                ..key(1200.0, 300.0)
            };
            ply.set_layout_dimensions(Dimensions::new(tiny.w, tiny.h));
            let (prev, _, _, _) = frame(&mut ply, tiny, None, 210.0, loading, false);
            assert_eq!(decide(prev, tiny, false), None);
            let (_, _, cmds, _) = frame(&mut ply, tiny, prev, 210.0, loading, false);
            assert!(!has_legend(&cmds));
        }
    }
}
