//! Full-screen visualizer: big spectrum bars, a steadied oscilloscope, or the cover art with the
//! spectrum radiating around it, plus an overlay that fades away while the mouse is still.

use std::f32::consts::{PI, TAU};

use egui::{Align2, Color32, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Ui, Vec2};

use crate::skins::{self, NowPlaying};
use crate::theme::*;

/// Bands in the full-screen spectrum (the small analysers use fewer).
pub const BANDS: usize = 96;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    #[default]
    Bars,
    Scope,
    Radial,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Bars, Mode::Scope, Mode::Radial];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Bars => "Bars",
            Mode::Scope => "Scope",
            Mode::Radial => "Radial",
        }
    }

    pub fn next(self) -> Mode {
        match self {
            Mode::Bars => Mode::Scope,
            Mode::Scope => Mode::Radial,
            Mode::Radial => Mode::Bars,
        }
    }
}

pub enum Click {
    Mode(Mode),
    Exit,
    Seek(f32),
}

pub struct Frame<'a> {
    pub mode: Mode,
    pub bars: &'a [f32],
    pub peaks: &'a [f32],
    pub wave: &'a [f32],
    pub np: &'a NowPlaying<'a>,
    /// Overlay opacity, 0..1 (fades out while the mouse is still).
    pub overlay: f32,
}

/// Teal → magenta → yellow as `t` goes 0 → 1 (the site's three accent colours).
fn heat(t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        lerp_color(TEAL, MAGENTA, t * 2.0)
    } else {
        lerp_color(MAGENTA, YELLOW, (t - 0.5) * 2.0)
    }
}

pub fn draw(ui: &mut Ui, f: &Frame) -> Vec<Click> {
    let rect = ui.max_rect();
    let p = ui.painter().clone();
    match f.mode {
        Mode::Bars => bars(&p, rect, f.bars, f.peaks),
        Mode::Scope => scope(&p, rect, f.wave),
        Mode::Radial => radial(&p, rect, f.bars, f.peaks, f.np),
    }
    overlay(ui, rect, f)
}

fn bars(p: &egui::Painter, rect: Rect, bars: &[f32], peaks: &[f32]) {
    let n = bars.len().max(1);
    let area = rect.shrink2(Vec2::new(rect.width() * 0.05, rect.height() * 0.12));
    let base = area.top() + area.height() * 0.72;
    let (up, down) = (area.height() * 0.68, area.height() * 0.22);
    let slot = area.width() / n as f32;
    let w = (slot * 0.74).max(1.0);
    for (i, v) in bars.iter().enumerate() {
        let x = area.left() + i as f32 * slot + (slot - w) * 0.5;
        let h = v * up;
        let col = heat(*v);
        if h > 1.0 {
            let bar = Rect::from_min_max(Pos2::new(x, base - h), Pos2::new(x + w, base));
            glow_fill(p, bar, col, w * 0.6);
            p.rect_filled(bar, 1.0, col);
            // reflection on the "floor"
            let r = Rect::from_min_max(Pos2::new(x, base + 3.0), Pos2::new(x + w, base + 3.0 + v * down));
            p.rect_filled(r, 1.0, col.gamma_multiply(0.22));
        }
        if let Some(pk) = peaks.get(i) {
            let y = base - pk * up;
            p.rect_filled(Rect::from_min_max(Pos2::new(x, y - 3.0), Pos2::new(x + w, y)), 0.0, WHITE);
        }
    }
    p.line_segment([Pos2::new(area.left(), base + 1.5), Pos2::new(area.right(), base + 1.5)], Stroke::new(1.0f32, INDIGO));
}

/// Start of a rising zero crossing, so successive frames line up instead of jittering.
fn trigger(wave: &[f32]) -> usize {
    (1..wave.len() / 2).find(|&i| wave[i - 1] < 0.0 && wave[i] >= 0.0).unwrap_or(0)
}

fn scope(p: &egui::Painter, rect: Rect, wave: &[f32]) {
    let area = rect.shrink2(Vec2::new(rect.width() * 0.04, rect.height() * 0.15));
    let mid = area.center().y;
    for k in [-0.5f32, 0.0, 0.5] {
        let y = mid + k * area.height() * 0.8;
        p.line_segment([Pos2::new(area.left(), y), Pos2::new(area.right(), y)], Stroke::new(1.0f32, Color32::from_rgb(0x22, 0x1a, 0x3c)));
    }
    let window = wave.len() / 2;
    if window < 64 {
        p.line_segment([Pos2::new(area.left(), mid), Pos2::new(area.right(), mid)], Stroke::new(2.0f32, TEAL));
        return;
    }
    let start = trigger(wave);
    let slice = &wave[start..start + window];
    // Gentle auto-gain so quiet music still fills the screen; capped so silence stays flat.
    let peak = slice.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let gain = (0.9 / peak.max(0.25)).min(3.6);
    let points: Vec<Pos2> = slice
        .iter()
        .enumerate()
        .map(|(i, s)| {
            Pos2::new(
                area.left() + i as f32 / (window - 1) as f32 * area.width(),
                mid - (s * gain).clamp(-1.0, 1.0) * area.height() * 0.45,
            )
        })
        .collect();
    // layered strokes: a wide faint halo, then the bright line
    for (width, col) in [(14.0f32, TEAL.gamma_multiply(0.08)), (7.0, TEAL.gamma_multiply(0.25)), (3.0, TEAL), (1.2, WHITE)] {
        p.add(Shape::line(points.clone(), Stroke::new(width, col)));
    }
}

fn radial(p: &egui::Painter, rect: Rect, bars: &[f32], peaks: &[f32], np: &NowPlaying) {
    let c = rect.center() - Vec2::new(0.0, rect.height() * 0.04);
    let r = rect.height().min(rect.width()) * 0.17;
    let n = bars.len().max(1);
    let spokes = n * 2; // mirrored left / right so the ring is symmetric
    let inner = r + 10.0;
    let width = (TAU * inner / spokes as f32 * 0.62).max(2.0);
    for k in 0..spokes {
        let i = if k < n { k } else { spokes - 1 - k };
        let v = bars[i];
        let a = -PI / 2.0 + k as f32 / spokes as f32 * TAU;
        let d = Vec2::angled(a);
        let len = r * 0.06 + v * r * 1.35;
        let col = heat(v);
        p.line_segment([c + d * inner, c + d * (inner + len)], Stroke::new(width * 2.2, col.gamma_multiply(0.15)));
        p.line_segment([c + d * inner, c + d * (inner + len)], Stroke::new(width, col));
        if let Some(pk) = peaks.get(i) {
            p.circle_filled(c + d * (inner + r * 0.06 + pk * r * 1.35 + 4.0), width * 0.45, WHITE);
        }
    }
    // the cover, spinning while the music plays
    match np.cover {
        Some(t) => textured_disc(p, c, r, 0.0, np.anim.cd * 0.25, t.id(), Color32::WHITE),
        None => {
            p.circle_filled(c, r, PURPLE);
            skins::paint_note(p, c, r * 0.8, YELLOW);
        }
    }
    p.circle_stroke(c, r, Stroke::new(3.0f32, YELLOW));
    glow_circle(p, c, r, MAGENTA, 12.0);
}

fn overlay(ui: &mut Ui, rect: Rect, f: &Frame) -> Vec<Click> {
    let mut clicks = Vec::new();
    let p = ui.painter().clone();
    let np = f.np;
    let a = f.overlay;

    // The current lyric stays on screen even when the rest has faded.
    if let Some(line) = np.current_lyric() {
        let pos = Pos2::new(rect.center().x, rect.bottom() - rect.height() * 0.2);
        let line = visual(line);
        glow_text(&p, pos, Align2::CENTER_CENTER, &line, bold(34.0), TEAL);
        p.text(pos, Align2::CENTER_CENTER, line.as_ref(), bold(34.0), TEAL);
    }
    if a <= 0.01 {
        return clicks;
    }

    // what's playing
    let left = rect.left() + rect.width() * 0.05;
    let bottom = rect.bottom() - 42.0;
    p.text(Pos2::new(left, bottom - 64.0), Align2::LEFT_BOTTOM, visual(&np.title()).as_ref(), bold(40.0), YELLOW.gamma_multiply(a));
    p.text(Pos2::new(left, bottom - 34.0), Align2::LEFT_BOTTOM, visual(&np.artist()).as_ref(), pixel(26.0), TEAL.gamma_multiply(a));
    p.text(
        Pos2::new(left, bottom - 8.0),
        Align2::LEFT_BOTTOM,
        format!("{} / {}", fmt_time(np.pos), fmt_time(np.dur)),
        pixel(20.0),
        DIM.gamma_multiply(a),
    );
    // progress line along the bottom (click to seek)
    let bar = Rect::from_min_max(Pos2::new(left, rect.bottom() - 26.0), Pos2::new(rect.right() - rect.width() * 0.05, rect.bottom() - 20.0));
    let resp = ui.interact(bar.expand2(Vec2::new(0.0, 8.0)), ui.id().with("viz-seek"), Sense::click());
    p.rect_filled(bar, 3.0, INDIGO.gamma_multiply(a));
    let done = Rect::from_min_max(bar.min, Pos2::new(bar.left() + bar.width() * np.progress(), bar.bottom()));
    p.rect_filled(done, 3.0, YELLOW.gamma_multiply(a));
    if resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            clicks.push(Click::Seek(((pos.x - bar.left()) / bar.width()).clamp(0.0, 1.0)));
        }
    }

    // mode buttons + exit, top right
    let mut x = rect.right() - rect.width() * 0.03;
    let y = rect.top() + 26.0;
    for (label, click, on) in [("Exit (Esc)", None, false)]
        .into_iter()
        .chain(Mode::ALL.iter().rev().map(|m| (m.label(), Some(*m), *m == f.mode)))
    {
        let galley = p.layout_no_wrap(label.to_string(), pixel(18.0), YELLOW);
        let r = Rect::from_min_max(Pos2::new(x - galley.size().x - 20.0, y - 15.0), Pos2::new(x, y + 15.0));
        let resp = ui.interact(r, ui.id().with(("viz-btn", label)), Sense::click());
        let (bg, fg) = if on {
            (INDIGO, MAGENTA)
        } else if resp.hovered() {
            (INDIGO, TEAL)
        } else {
            (INK, YELLOW)
        };
        p.rect_filled(r, 3.0, bg.gamma_multiply(a * 0.9));
        p.rect_stroke(r, 3.0, Stroke::new(1.5f32, fg.gamma_multiply(a)), StrokeKind::Inside);
        p.text(r.center(), Align2::CENTER_CENTER, label, pixel(18.0), fg.gamma_multiply(a));
        if resp.clicked() {
            clicks.push(match click {
                Some(m) => Click::Mode(m),
                None => Click::Exit,
            });
        }
        x = r.left() - 10.0;
    }
    p.text(
        Pos2::new(rect.left() + rect.width() * 0.03, y),
        Align2::LEFT_CENTER,
        "Tab / 1-3: change view   ·   Space: play / pause   ·   Esc or double-click: exit",
        pixel(16.0),
        DIM.gamma_multiply(a),
    );
    clicks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_trigger_finds_a_rising_zero_crossing() {
        let wave: Vec<f32> = (0..400).map(|i| ((i as f32 + 37.0) * 0.1).sin()).collect();
        let t = trigger(&wave);
        assert!(wave[t - 1] < 0.0 && wave[t] >= 0.0);
        assert_eq!(trigger(&[0.5; 100]), 0, "no crossing: start at the beginning");
    }

    #[test]
    fn modes_cycle_and_colours_span_the_palette() {
        assert_eq!(Mode::Bars.next().next().next(), Mode::Bars);
        assert_eq!(heat(0.0), TEAL);
        assert_eq!(heat(0.5), MAGENTA);
        assert_eq!(heat(1.0), YELLOW);
    }
}
