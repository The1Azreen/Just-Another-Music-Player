//! Desktop lyrics: the current line of synced lyrics in a borderless, transparent window that
//! floats above other apps, karaoke style. Locked, it ignores the mouse so clicks go to whatever
//! is underneath; unlocked, it can be dragged anywhere and resized from its buttons.

use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2, ViewportCommand, ViewportId};

use crate::theme::{bold, pixel, visual, MAGENTA, PURPLE, TEAL, WHITE, YELLOW};

pub const MIN_SIZE: f32 = 18.0;
pub const MAX_SIZE: f32 = 72.0;

/// What's remembered between sessions.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    pub on: bool,
    /// Clicks pass through to the windows underneath.
    pub locked: bool,
    /// Text size of the current line, in points.
    pub size: f32,
    /// Top-left corner on the desktop; None = centred near the bottom of the screen.
    pub pos: Option<[f32; 2]>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { on: false, locked: false, size: 34.0, pos: None }
    }
}

/// What to show this frame.
pub struct Content {
    /// The line being sung (or the track title when there are no synced lyrics).
    pub line: Option<String>,
    pub next: Option<String>,
    /// How far through `line` the song is (0..1), for the karaoke sweep.
    pub progress: Option<f32>,
    /// Shown dimmer: a title stand-in rather than a lyric.
    pub placeholder: bool,
}

/// Things the window asks the app to change.
#[derive(Default)]
pub struct Events {
    pub close: bool,
    pub lock: bool,
    pub size: Option<f32>,
    pub pos: Option<[f32; 2]>,
}

pub struct Window {
    /// Where the window was put when it opened; kept fixed so egui doesn't fight a drag.
    open_at: Option<[f32; 2]>,
}

/// The window's size for a text size.
pub fn window_size(text_size: f32) -> Vec2 {
    Vec2::new((text_size * 30.0).clamp(560.0, 1600.0), (text_size * 2.75 + 26.0).round())
}

impl Window {
    pub fn new() -> Window {
        Window { open_at: None }
    }

    pub fn closed(&mut self) {
        self.open_at = None;
    }

    pub fn show(&mut self, ctx: &egui::Context, s: &Settings, content: &Content) -> Events {
        let Vec2 { x: width, y: height } = window_size(s.size);
        let open_at = *self.open_at.get_or_insert_with(|| {
            s.pos.unwrap_or_else(|| {
                let screen = ctx.input(|i| i.viewport().monitor_size).unwrap_or(Vec2::new(1920.0, 1080.0));
                [((screen.x - width) / 2.0).max(0.0), (screen.y - height - 110.0).max(0.0)]
            })
        });
        let builder = egui::ViewportBuilder::default()
            .with_title("JAMP lyrics")
            .with_app_id("jamp-lyrics")
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_taskbar(false)
            .with_resizable(false)
            .with_inner_size([width, height])
            .with_position(open_at)
            .with_mouse_passthrough(s.locked);
        let mut ev = Events::default();
        let locked = s.locked;
        ctx.show_viewport_immediate(ViewportId::from_hash_of("jamp-desktop-lyrics"), builder, |ctx, _| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                let rect = ui.max_rect();
                let painter = ui.painter().clone();
                if !locked {
                    let drag = ui.interact(rect, ui.id().with("drag"), Sense::click_and_drag());
                    painter.rect_filled(rect.shrink(1.0), 10.0, Color32::from_rgba_unmultiplied(0x14, 0x0c, 0x2c, 200));
                    painter.rect_stroke(rect.shrink(1.5), 10.0, Stroke::new(2.0f32, YELLOW), egui::StrokeKind::Inside);
                    if drag.drag_started() {
                        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                    }
                    if drag.double_clicked() {
                        ev.lock = true;
                    }
                    painter.text(
                        rect.left_bottom() + Vec2::new(12.0, -6.0),
                        Align2::LEFT_BOTTOM,
                        "Drag to move · double-click or Lock to make it click-through",
                        pixel(12.0),
                        TEAL,
                    );
                    // buttons, top right
                    let mut x = rect.right() - 8.0;
                    for (label, act) in [("✕", 0), ("Lock", 1), ("A+", 2), ("A-", 3)] {
                        let w = if label == "Lock" { 52.0 } else { 30.0 };
                        let r = Rect::from_min_size(Pos2::new(x - w, rect.top() + 6.0), Vec2::new(w, 24.0));
                        x -= w + 6.0;
                        let resp = ui.interact(r, ui.id().with(label), Sense::click());
                        let fill = if resp.hovered() { MAGENTA } else { PURPLE };
                        painter.rect_filled(r, 4.0, fill);
                        painter.rect_stroke(r, 4.0, Stroke::new(1.5f32, YELLOW), egui::StrokeKind::Inside);
                        painter.text(r.center(), Align2::CENTER_CENTER, label, pixel(14.0), WHITE);
                        if resp.clicked() {
                            match act {
                                0 => ev.close = true,
                                1 => ev.lock = true,
                                2 => ev.size = Some((s.size + 4.0).min(MAX_SIZE)),
                                _ => ev.size = Some((s.size - 4.0).max(MIN_SIZE)),
                            }
                        }
                    }
                }
                draw_lines(&painter, rect, s.size, content, locked);
            });
            if ctx.input(|i| i.viewport().close_requested()) {
                ev.close = true;
            }
            if let Some(r) = ctx.input(|i| i.viewport().outer_rect) {
                ev.pos = Some([r.min.x, r.min.y]);
            }
        });
        ev
    }
}

/// Text with a dark outline so it reads over any background.
fn outlined(painter: &egui::Painter, pos: Pos2, galley: &std::sync::Arc<egui::Galley>, color: Color32, outline: f32, clip: Option<Rect>) {
    let p = match clip {
        Some(c) => painter.with_clip_rect(c),
        None => painter.clone(),
    };
    let dark = Color32::from_rgba_unmultiplied(0x10, 0x06, 0x24, 235);
    for (dx, dy) in [(-1.0, -1.0), (0.0, -1.0), (1.0, -1.0), (-1.0, 0.0), (1.0, 0.0), (-1.0, 1.0), (0.0, 1.0), (1.0, 1.0)] {
        p.galley_with_override_text_color(pos + Vec2::new(dx, dy) * outline, galley.clone(), dark);
    }
    p.galley_with_override_text_color(pos, galley.clone(), color);
}

pub fn draw_lines(painter: &egui::Painter, rect: Rect, size: f32, c: &Content, locked: bool) {
    let inner = rect.shrink2(Vec2::new(16.0, 8.0));
    let main_font: FontId = bold(size);
    let next_font: FontId = pixel((size * 0.55).max(13.0));
    let wrap = inner.width();
    let line = c.line.as_deref().map(visual).unwrap_or_default().into_owned();
    let main = painter.layout(line, main_font, WHITE, wrap);
    let next = c.next.as_deref().map(|n| painter.layout(visual(n).into_owned(), next_font, WHITE, wrap));
    let total = main.size().y + next.as_ref().map_or(0.0, |n| n.size().y + 4.0);
    let mut y = inner.center().y - total / 2.0 + if locked { 0.0 } else { 6.0 };
    let outline = (size / 14.0).clamp(1.5, 3.5);

    let pos = Pos2::new(inner.center().x - main.size().x / 2.0, y);
    if c.placeholder {
        outlined(painter, pos, &main, TEAL, outline, None);
    } else {
        // karaoke: sung part in neon yellow, the rest white (single-line lines only)
        outlined(painter, pos, &main, WHITE, outline, None);
        let done = c.progress.filter(|_| main.rows.len() == 1).unwrap_or(1.0).clamp(0.0, 1.0);
        let clip = Rect::from_min_max(pos - Vec2::splat(8.0), Pos2::new(pos.x + main.size().x * done, pos.y + main.size().y + 8.0));
        outlined(painter, pos, &main, YELLOW, outline, Some(clip));
    }
    y += main.size().y + 4.0;
    if let Some(n) = next {
        let pos = Pos2::new(inner.center().x - n.size().x / 2.0, y);
        outlined(painter, pos, &n, Color32::from_rgb(0xd8, 0xd0, 0xf0), outline * 0.7, None);
    }
}
