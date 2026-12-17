//! Other players' nameplates, in the browser's look: a soft dark card with
//! the lime bar down its left, the name, and the player's number in a lime
//! badge. An admin's tag, where the server gives one, goes before the name
//! in its colour. Farther plates are smaller and fainter, and never cover a
//! nearer one. A script's text in the world (`label.set`) is a plate too,
//! the same card without the number: it shares the pictures and the
//! layout, and comes after the names in the list.
//!
//! Each plate is drawn once into a picture of its own ([`Pictures`]): laid
//! out and turned into triangles by an egui of its own, whose font texture
//! never goes to the GPU, then drawn into pixels here ([`raster`]). Each
//! frame a plate is one square with its picture on it, so names add no
//! letters to the interface's font texture and need no frame of egui's.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sixm_egui::egui::{
    self, Color32, ColorImage, FontId, Rect, Stroke, TextureId, TexturesDelta,
    epaint::{
        ClippedPrimitive, ClippedShape, Galley, ImageDelta, Mesh, Primitive, RectShape, Shape,
    },
    vec2,
};

/// FasterMP's lime, as the menus have it.
const LIME: Color32 = Color32::from_rgb(192, 250, 84);

/// A nameplate to draw this frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Plate {
    /// Above the player's head, as a share of the screen across and down.
    pub x: f32,
    pub y: f32,
    pub name: String,
    pub id: u32,
    /// 1 near, smaller farther away; and how opaque, from 1 to 0.
    pub scale: f32,
    pub opacity: f32,
    /// Health from 0 to 1, where known: a bar of it under the card.
    pub health: Option<f32>,
    /// Armour from 0 to 1, where known: a bar of it under the health while
    /// any is worn, none without.
    pub armour: Option<f32>,
    pub voice: Voice,
    /// An admin's tag, shown before the name.
    pub tag: Option<Tag>,
    /// A script's label: `name` is its text, and there is no number, bars
    /// or voice.
    pub label: bool,
    pub label_colour: Option<[u8; 3]>,
}

/// An admin's tag, as the server's chat gives it: "[Admin]" in red.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Tag {
    pub text: String,
    pub color: [u8; 3],
    pub bold: bool,
}

/// What a plate shows of a player's voice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Voice {
    #[default]
    Quiet,
    /// Talking: the card's edge goes lime, with a wave beside the name.
    Talking,
    /// Muted by this player: a struck-through microphone beside the name.
    Muted,
}

/// The name's size, in points, at scale 1.
const NAME: f32 = 15.0;
/// The badge's number, in points, at scale 1.
const BADGE: f32 = 12.0;
/// The space between a tag and the name, in points at scale 1.
const TAG_GAP: f32 = 5.0;
/// Pictures come in sizes of tenths. A plate is drawn from the smallest at
/// least as big as it is: never made bigger, and made smaller by a fifth at
/// most (at 0.5; the game's plates, 0.72 to 1, by a ninth at most).
const CLASSES: f32 = 10.0;
/// A picture not drawn for this long is let go.
const UNUSED: Duration = Duration::from_secs(5);
/// At most this many pictures are kept, so the rest of the interface keeps
/// most of the painter's 64 textures.
const MOST: usize = 24;
/// Pixels of room around the card in its picture, for egui's soft edges.
const ROOM: usize = 2;
/// The card's shadow lies this many points below it.
const SHADOW: f32 = 2.0;
/// The pictures' texture numbers start here, apart from any other's.
const FIRST_TEXTURE: u64 = 0x5158_0000;
/// A small white texture of the plates' own, for the bars' plain colours.
const WHITE: TextureId = TextureId::User(FIRST_TEXTURE - 1);
/// The voice icon's size, in points at scale 1.
const ICON: f32 = 14.0;
/// The bars' colours: health as it falls, and armour.
const HEALTHY: Color32 = Color32::from_rgb(236, 236, 242);
const HURT: Color32 = Color32::from_rgb(255, 179, 71);
const CRITICAL: Color32 = Color32::from_rgb(255, 106, 77);
const ARMOUR: Color32 = Color32::from_rgb(127, 184, 255);
/// The bars' empty part.
const TRACK: Color32 = Color32::from_rgba_premultiplied(8, 8, 11, 178);
/// The bars come in this many segments.
const SEGMENTS: usize = 5;

/// Pictures made since the mod was loaded, by every [`Pictures`].
static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Name pictures made since the mod was loaded.
pub fn made() -> u64 {
    MADE.load(std::sync::atomic::Ordering::Relaxed)
}

/// `scale` within the sizes plates come in.
fn step(scale: f32) -> f32 {
    scale.clamp(0.5, 1.5)
}

/// The size of picture a plate of `scale` is drawn from, in tenths.
fn class(scale: f32) -> u8 {
    (step(scale) * CLASSES - 1e-3).ceil() as u8
}

/// What a plate's picture shows: all but where it is, how faded, and how
/// much smaller than its picture it is drawn.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Look {
    name: String,
    id: u32,
    /// The picture's size, in tenths.
    class: u8,
    voice: Voice,
    tag: Option<Tag>,
    label: bool,
    label_colour: Option<[u8; 3]>,
}

impl Look {
    fn of(p: &Plate) -> Self {
        Self {
            name: p.name.clone(),
            id: p.id,
            class: class(p.scale),
            voice: p.voice,
            tag: p.tag.clone(),
            label: p.label,
            label_colour: p.label_colour,
        }
    }
    fn scale(&self) -> f32 {
        f32::from(self.class) / CLASSES
    }
    fn badge(&self) -> String {
        format!("{:02}", self.id)
    }
}

/// A card's size, and its badge's width, from the name's and the badge
/// number's widths at scale `s`, with room for a voice icon after the name
/// where `icon`.
fn measure(s: f32, name: f32, number: f32, icon: bool) -> (egui::Vec2, f32) {
    let pad = 8.0 * s;
    let badge = number + 2.0 * 6.0 * s;
    let icon = if icon { 6.0 * s + ICON * s } else { 0.0 };
    (
        vec2(
            4.0 * s + pad + name + icon + pad + badge + 4.0 * s,
            NAME * s + 2.0 * 6.0 * s,
        ),
        badge,
    )
}

/// A label's card size from its text's width at scale `s`: the plate's
/// without the badge.
fn measure_label(s: f32, text: f32) -> egui::Vec2 {
    let pad = 8.0 * s;
    vec2(
        4.0 * s + pad + text + pad + 4.0 * s,
        NAME * s + 2.0 * 6.0 * s,
    )
}

/// The colour of a health bar at `health` (0 to 1).
fn health_colour(health: f32) -> Color32 {
    if health <= 0.25 {
        CRITICAL
    } else if health <= 0.5 {
        HURT
    } else {
        HEALTHY
    }
}

/// The bars under a plate's card in whole pixels at `pixels_per_point`:
/// the gap before each, and each one's height, share full and colour.
fn bars(p: &Plate, pixels_per_point: f32) -> (f32, Vec<(f32, f32, Color32)>) {
    let s = step(p.scale);
    let px = |points: f32, least: f32| (points * s * pixels_per_point).round().max(least);
    let mut rows = Vec::new();
    if let Some(health) = p.health {
        let health = health.clamp(0.0, 1.0);
        rows.push((px(4.0, 3.0), health, health_colour(health)));
    }
    if let Some(armour) = p.armour.filter(|a| *a > 0.0) {
        rows.push((px(3.0, 2.0), armour.min(1.0), ARMOUR));
    }
    (px(2.5, 2.0), rows)
}

/// How tall the bars under a plate's card are, in points.
fn bars_height(p: &Plate, pixels_per_point: f32) -> f32 {
    let (gap, rows) = bars(p, pixels_per_point);
    rows.iter().map(|(h, _, _)| gap + h).sum::<f32>() / pixels_per_point
}

/// The bars under `card` (in points), drawn in [`WHITE`]'s plain colours,
/// each in segments, faded by `opacity`.
fn bar_mesh(p: &Plate, card: Rect, pixels_per_point: f32, opacity: f32) -> Option<Mesh> {
    let (gap, rows) = bars(p, pixels_per_point);
    if rows.is_empty() {
        return None;
    }
    let ppp = pixels_per_point;
    let left = (card.left() * ppp).round();
    let width = (card.width() * ppp).round();
    let n = SEGMENTS as f32;
    let each = (width - (n - 1.0) * gap) / n;
    let mut mesh = Mesh::with_texture(WHITE);
    let mut top = (card.bottom() * ppp).round();
    // Anywhere in the white texture is white: its middle.
    let white = Rect::from_min_max(egui::pos2(0.5, 0.5), egui::pos2(0.5, 0.5));
    let rect = |x0: f32, y0: f32, x1: f32, y1: f32| {
        Rect::from_min_max(
            egui::pos2(x0 / ppp, y0 / ppp),
            egui::pos2(x1 / ppp, y1 / ppp),
        )
    };
    for (height, full, colour) in rows {
        top += gap;
        for i in 0..SEGMENTS {
            let from = i as f32 * (each + gap);
            let (x0, x1) = ((left + from).round(), (left + from + each).round());
            mesh.add_rect_with_uv(
                rect(x0, top, x1, top + height),
                white,
                TRACK.gamma_multiply(opacity),
            );
            let part = (full * n - i as f32).clamp(0.0, 1.0);
            if part > 0.0 {
                let x = (x0 + part * (x1 - x0)).round().max(x0 + 1.0);
                mesh.add_rect_with_uv(
                    rect(x0, top, x, top + height),
                    white,
                    colour.gamma_multiply(opacity),
                );
            }
        }
        top += height;
    }
    Some(mesh)
}

/// Where each card goes on `screen`, nearest first as given, at the size
/// `size` gives it: `None` for one that would cover a nearer one. Each is put
/// on a whole pixel, so a picture moved there stays as sharp as made.
fn layout(
    screen: Rect,
    plates: &[Plate],
    pixels_per_point: f32,
    mut size: impl FnMut(&Plate) -> egui::Vec2,
) -> Vec<Option<Rect>> {
    let mut placed: Vec<Rect> = Vec::new();
    plates
        .iter()
        .map(|p| {
            let s = step(p.scale);
            let size = size(p);
            let at = egui::pos2(
                screen.left() + p.x * screen.width(),
                screen.top() + p.y * screen.height(),
            );
            // Just above the head, kept on the screen.
            let card = Rect::from_min_size(at - vec2(size.x / 2.0, size.y + 4.0 * s), size);
            let margin = 8.0;
            let shift = (screen.left() + margin - card.left()).max(0.0)
                - (card.right() - (screen.right() - margin)).max(0.0);
            let min = card.min + vec2(shift, 0.0);
            // Kept off the edge it was pushed from by a part of a pixel too.
            let across = match shift {
                s if s > 0.0 => f32::ceil,
                s if s < 0.0 => f32::floor,
                _ => f32::round,
            };
            let pixel = |v: f32, to: fn(f32) -> f32| to(v * pixels_per_point) / pixels_per_point;
            let card = Rect::from_min_size(
                egui::pos2(pixel(min.x, across), pixel(min.y, f32::round)),
                size,
            );
            if placed.iter().any(|r| r.expand(3.0).intersects(card)) {
                return None;
            }
            placed.push(card);
            Some(card)
        })
        .collect()
}

/// The shapes of a plate with the look `look`, its card `size` with its
/// corner at nothing, unfaded. `text` lays out a line in a font and colour;
/// an admin's tag is in `tag_font`.
fn shapes(
    look: &Look,
    size: egui::Vec2,
    tag_width: f32,
    name_width: f32,
    badge_width: f32,
    tag_font: FontId,
    mut text: impl FnMut(String, FontId, Color32) -> Arc<Galley>,
) -> Vec<Shape> {
    let s = look.scale();
    let card = Rect::from_min_size(egui::Pos2::ZERO, size);
    let mut out = vec![
        RectShape::filled(
            card.translate(vec2(0.0, SHADOW)),
            6.0 * s,
            Color32::from_black_alpha(90),
        )
        .into(),
        RectShape::filled(
            card,
            6.0 * s,
            Color32::from_rgba_unmultiplied(18, 18, 24, 225),
        )
        .into(),
        RectShape::stroke(
            card,
            6.0 * s,
            match look.voice {
                Voice::Talking => Stroke::new(1.0, LIME),
                _ => Stroke::new(1.0, Color32::from_white_alpha(28)),
            },
            egui::StrokeKind::Inside,
        )
        .into(),
    ];
    let bar = Rect::from_min_size(
        card.min + vec2(0.0, 5.0 * s),
        vec2(3.0 * s, card.height() - 10.0 * s),
    );
    out.push(RectShape::filled(bar, 1.5 * s, LIME).into());
    let mut line = |at: egui::Pos2, anchor: egui::Align2, words: String, font: FontId, colour| {
        let galley = text(words, font, colour);
        let rect = anchor.anchor_size(at, galley.size());
        Shape::galley(rect.min, galley, colour)
    };
    let mut text_left = card.left() + 4.0 * s + 8.0 * s;
    let middle = card.center().y;
    // An admin's tag first, in its colour, with the name's shadow.
    if let Some(tag) = &look.tag {
        let [r, g, b] = tag.color;
        for (dx, colour) in [
            (1.0, Color32::from_black_alpha(200)),
            (0.0, Color32::from_rgb(r, g, b)),
        ] {
            out.push(line(
                egui::pos2(text_left + dx, middle + dx),
                egui::Align2::LEFT_CENTER,
                tag.text.clone(),
                tag_font.clone(),
                colour,
            ));
        }
        text_left += tag_width;
    }
    out.push(line(
        egui::pos2(text_left + 1.0, middle + 1.0),
        egui::Align2::LEFT_CENTER,
        look.name.clone(),
        FontId::proportional(NAME * s),
        Color32::from_black_alpha(200),
    ));
    out.push(line(
        egui::pos2(text_left, middle),
        egui::Align2::LEFT_CENTER,
        look.name.clone(),
        FontId::proportional(NAME * s),
        look.label_colour.map_or(Color32::from_gray(240), |[r, g, b]| Color32::from_rgb(r, g, b)),
    ));
    // The voice icon after the name, drawn on a 24-unit square.
    let icon = Rect::from_min_size(
        egui::pos2(text_left + name_width + 6.0 * s, middle - ICON * s / 2.0),
        vec2(ICON * s, ICON * s),
    );
    let at = |x: f32, y: f32| icon.min + vec2(x, y) * (icon.width() / 24.0);
    let pen = |colour| Stroke::new(2.4 * ICON * s / 24.0, colour);
    match look.voice {
        Voice::Quiet => {}
        Voice::Talking => {
            for (x, top) in [
                (4.0, 10.0),
                (8.0, 7.0),
                (12.0, 4.0),
                (16.0, 7.0),
                (20.0, 10.0),
            ] {
                out.push(Shape::line_segment(
                    [at(x, top), at(x, 24.0 - top)],
                    pen(LIME),
                ));
            }
        }
        Voice::Muted => {
            let grey = Color32::from_rgb(196, 196, 207);
            let capsule = Rect::from_min_max(at(9.0, 3.0), at(15.0, 14.0));
            out.push(
                RectShape::stroke(
                    capsule,
                    capsule.width() / 2.0,
                    pen(grey),
                    egui::StrokeKind::Middle,
                )
                .into(),
            );
            let cup = (0..=8)
                .map(|i| {
                    let a = std::f32::consts::PI * i as f32 / 8.0;
                    at(12.0 + 7.0 * a.cos(), 11.0 + 7.0 * a.sin())
                })
                .collect();
            out.push(Shape::line(cup, pen(grey)));
            out.push(Shape::line_segment(
                [at(12.0, 18.0), at(12.0, 21.0)],
                pen(grey),
            ));
            out.push(Shape::line_segment(
                [at(3.0, 3.0), at(21.0, 21.0)],
                pen(grey),
            ));
        }
    }
    if look.label {
        return out;
    }
    let badge = Rect::from_min_max(
        egui::pos2(card.right() - 4.0 * s - badge_width, card.top() + 4.0 * s),
        egui::pos2(card.right() - 4.0 * s, card.bottom() - 4.0 * s),
    );
    out.push(RectShape::filled(badge, 4.0 * s, LIME.gamma_multiply(0.22)).into());
    out.push(line(
        badge.center(),
        egui::Align2::CENTER_CENTER,
        look.badge(),
        FontId::proportional(BADGE * s),
        LIME,
    ));
    out
}

/// Calls `each` with every pixel of a `size` picture whose middle is in
/// the triangle `p` (in pixels), and the pixel's weights for the three
/// corners. A pixel exactly on an edge two triangles share goes to one.
fn cover(p: [egui::Pos2; 3], size: [usize; 2], mut each: impl FnMut(usize, usize, [f32; 3])) {
    let edge = |a: egui::Pos2, b: egui::Pos2, c: egui::Pos2| {
        (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
    };
    let area = edge(p[0], p[1], p[2]);
    if area.abs() < 1e-6 || size[0] == 0 || size[1] == 0 {
        return;
    }
    let sign = area.signum();
    // Edge i lies across from corner i.
    let ends = [(p[1], p[2]), (p[2], p[0]), (p[0], p[1])];
    // Of the two triangles on either side of an edge, it runs one way for
    // the one and the other way for the other: only the one keeps a pixel
    // right on it.
    let keeps = ends.map(|(a, b)| {
        let (dx, dy) = ((b.x - a.x) * sign, (b.y - a.y) * sign);
        dy > 0.0 || (dy == 0.0 && dx < 0.0)
    });
    let ys = p.map(|q| q.y);
    let top = ys.iter().copied().fold(f32::INFINITY, f32::min);
    let bottom = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let first = ((top - 0.5).ceil().max(0.0)) as usize;
    let last = (bottom - 0.5).floor().min(size[1] as f32 - 1.0);
    if last < 0.0 {
        return;
    }
    for y in first..=last as usize {
        let middle = y as f32 + 0.5;
        // Where along the row the triangle starts and ends: each edge keeps
        // it on one side of a point, or (along the row) wholly or not at all.
        let (mut from, mut to) = (f32::NEG_INFINITY, f32::INFINITY);
        let mut out = false;
        for (a, b) in ends {
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let k = dx * (middle - a.y) * sign;
            let d = dy * sign;
            if d == 0.0 {
                out |= k < 0.0;
            } else if d > 0.0 {
                to = to.min(a.x + k / d);
            } else {
                from = from.max(a.x + k / d);
            }
        }
        if out || from > to + 1.0 {
            continue;
        }
        let left = (from - 1.5).ceil().max(0.0) as usize;
        let right = (to + 0.5).floor().min(size[0] as f32 - 1.0);
        if right < 0.0 {
            continue;
        }
        for x in left..=right as usize {
            let c = egui::pos2(x as f32 + 0.5, middle);
            let w = [0, 1, 2].map(|i| edge(ends[i].0, ends[i].1, c) * sign);
            if (0..3).all(|i| w[i] > 0.0 || (w[i] == 0.0 && keeps[i])) {
                let total = area.abs();
                each(x, y, w.map(|w| w / total));
            }
        }
    }
}

/// `image`'s colour at `uv`, between its four nearest texels.
fn sample(image: &ColorImage, uv: egui::Pos2) -> [f32; 4] {
    let [w, h] = image.resolution();
    if w == 0 || h == 0 {
        return [1.0; 4];
    }
    let x = (uv.x * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
    let y = (uv.y * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let pixels = image.pixels();
    let at = |x: usize, y: usize| pixels[y * w + x].to_array().map(|c| f32::from(c) / 255.0);
    let (a, b, c, d) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
    [0, 1, 2, 3].map(|i| {
        let top = a[i] + (b[i] - a[i]) * fx;
        let bottom = c[i] + (d[i] - c[i]) * fx;
        top + (bottom - top) * fy
    })
}

/// `meshes` (in points) drawn into a picture of `size` pixels as the
/// painter draws them: each corner's colour times `font`'s texel under it,
/// over what is drawn already, premultiplied, in gamma space. The meshes'
/// nothing goes at `origin` pixels.
fn raster(
    meshes: &[Mesh],
    font: &ColorImage,
    pixels_per_point: f32,
    origin: egui::Vec2,
    size: [usize; 2],
) -> ColorImage {
    let mut out = vec![[0.0f32; 4]; size[0] * size[1]];
    for mesh in meshes {
        for corners in mesh.indices.as_chunks::<3>().0 {
            let Some(v) = [0, 1, 2]
                .map(|i| mesh.vertices.get(corners[i] as usize))
                .into_iter()
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let at = [0, 1, 2].map(|i| (v[i].pos.to_vec2() * pixels_per_point + origin).to_pos2());
            let colours = [0, 1, 2].map(|i| v[i].color.to_array().map(|c| f32::from(c) / 255.0));
            cover(at, size, |x, y, w| {
                let uv = egui::pos2(
                    w[0] * v[0].uv.x + w[1] * v[1].uv.x + w[2] * v[2].uv.x,
                    w[0] * v[0].uv.y + w[1] * v[1].uv.y + w[2] * v[2].uv.y,
                );
                let texel = sample(font, uv);
                let src = [0, 1, 2, 3].map(|i| {
                    (w[0] * colours[0][i] + w[1] * colours[1][i] + w[2] * colours[2][i]) * texel[i]
                });
                let dst = &mut out[y * size[0] + x];
                for i in 0..4 {
                    dst[i] = src[i] + dst[i] * (1.0 - src[3]);
                }
            });
        }
    }
    let byte = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    ColorImage::new(
        size,
        out.iter()
            .map(|c| {
                Color32::from_rgba_premultiplied(byte(c[0]), byte(c[1]), byte(c[2]), byte(c[3]))
            })
            .collect(),
    )
}

/// A plate's picture, kept on the painter as a texture of its own.
struct Picture {
    texture: TextureId,
    /// The card's size in points, at the picture's size class.
    card: egui::Vec2,
    /// The picture's size in pixels, the card and room around it.
    pixels: [usize; 2],
    used: Instant,
}

/// The plate pictures made so far, for one size of pixel.
pub struct Pictures {
    /// The egui the pictures are laid out with, its own: its letters never
    /// go to the GPU, only the pictures made with them.
    egui: egui::Context,
    kept: HashMap<Look, Picture>,
    pixels_per_point: f32,
    next: u64,
    /// Pictures made and let go since the painter was last handed them.
    textures: TexturesDelta,
    /// [`WHITE`] was handed to the painter.
    white: bool,
    /// A bold face was found for bold tags ([`BOLD`]).
    bold: bool,
}

impl Default for Pictures {
    fn default() -> Self {
        let egui = egui::Context::default();
        let bold = load_bold(&egui);
        Self {
            egui,
            kept: HashMap::new(),
            pixels_per_point: 0.0,
            next: FIRST_TEXTURE,
            textures: TexturesDelta::default(),
            white: false,
            bold,
        }
    }
}

/// The font family of bold tags.
const BOLD: &str = "plate-bold";

/// Gives `context` a bold face from the system's fonts, Segoe UI's or else
/// Arial's, as [`BOLD`], with egui's own after it for letters it lacks.
/// Without one a bold tag is drawn plain: drawn twice a point apart, its
/// letters smeared on a far, small plate.
fn load_bold(context: &egui::Context) -> bool {
    let windows = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    let fonts = std::path::Path::new(&windows).join("Fonts");
    let Some(bytes) = ["segoeuib.ttf", "arialbd.ttf"]
        .iter()
        .find_map(|file| std::fs::read(fonts.join(file)).ok())
    else {
        return false;
    };
    let mut defs = egui::FontDefinitions::default();
    defs.font_data
        .insert(BOLD.into(), Arc::new(egui::FontData::from_owned(bytes)));
    let mut family = vec![BOLD.to_owned()];
    family.extend(
        defs.families[&egui::FontFamily::Proportional]
            .iter()
            .cloned(),
    );
    defs.families
        .insert(egui::FontFamily::Name(BOLD.into()), family);
    context.set_fonts(defs);
    true
}

impl Pictures {
    /// The plates (nearest first) as squares for the painter, farthest
    /// first so a nearer one is drawn over it, and the textures to hand over
    /// with them. A picture not made yet is made now.
    pub fn squares(
        &mut self,
        plates: &[Plate],
        screen: Rect,
        pixels_per_point: f32,
    ) -> (Vec<ClippedPrimitive>, TexturesDelta) {
        if self.pixels_per_point != pixels_per_point {
            self.let_go(|_| true);
            self.pixels_per_point = pixels_per_point;
        }
        self.make(plates);
        if !self.white
            && plates
                .iter()
                .any(|p| p.health.is_some() || p.armour.is_some())
        {
            self.white = true;
            let white = ColorImage::filled([4, 4], Color32::WHITE);
            self.textures
                .push(WHITE, ImageDelta::full(white, egui::TextureOptions::LINEAR));
        }
        let now = Instant::now();
        // How much smaller than its picture a plate is drawn.
        let shrink = |p: &Plate, look: &Look| step(p.scale) / look.scale();
        let looks: Vec<Look> = plates.iter().map(Look::of).collect();
        let kept = &self.kept;
        let mut cards = looks.iter().map(|l| kept.get(l).map(|p| p.card));
        let places = layout(screen, plates, pixels_per_point, |p| {
            let card = cards.next().flatten().unwrap_or_default() * shrink(p, &Look::of(p));
            card + vec2(0.0, bars_height(p, pixels_per_point))
        });
        let room = ROOM as f32 / pixels_per_point;
        let whole = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
        let mut out = Vec::new();
        for ((p, look), place) in plates.iter().zip(&looks).zip(places).rev() {
            let Some(picture) = self.kept.get_mut(look) else {
                continue;
            };
            picture.used = now;
            let Some(place) = place else { continue };
            let k = shrink(p, look);
            let card = Rect::from_min_size(place.min, picture.card * k);
            let [w, h] = picture.pixels;
            let square = Rect::from_min_size(
                card.min - vec2(room, room) * k,
                vec2(w as f32, h as f32) / pixels_per_point * k,
            );
            let mut mesh = Mesh::with_texture(picture.texture);
            let opacity = p.opacity.clamp(0.0, 1.0);
            mesh.add_rect_with_uv(square, whole, Color32::WHITE.gamma_multiply(opacity));
            out.push(ClippedPrimitive {
                clip_rect: screen,
                primitive: Primitive::Mesh(mesh),
            });
            if let Some(bars) = bar_mesh(p, card, pixels_per_point, opacity) {
                out.push(ClippedPrimitive {
                    clip_rect: screen,
                    primitive: Primitive::Mesh(bars),
                });
            }
        }
        self.let_go(|p| now.duration_since(p.used) >= UNUSED);
        while self.kept.len() > MOST {
            let Some(oldest) = self.kept.values().map(|p| p.used).min() else {
                break;
            };
            let mut once = true;
            self.let_go(|p| p.used == oldest && std::mem::take(&mut once));
        }
        (out, std::mem::take(&mut self.textures))
    }

    /// Lets go the pictures `gone` picks, their textures freed with the
    /// next frame.
    fn let_go(&mut self, mut gone: impl FnMut(&Picture) -> bool) {
        let textures = &mut self.textures;
        self.kept.retain(|_, p| {
            let go = gone(p);
            if go {
                textures.free.insert(p.texture);
            }
            !go
        });
    }

    /// Makes the picture of each plate not made yet.
    fn make(&mut self, plates: &[Plate]) {
        let mut wanted: Vec<Look> = Vec::new();
        for look in plates.iter().map(Look::of) {
            if !self.kept.contains_key(&look) && !wanted.contains(&look) {
                wanted.push(look);
            }
        }
        if wanted.is_empty() {
            return;
        }
        let pixels_per_point = self.pixels_per_point;
        let bold = self.bold;
        self.egui.set_pixels_per_point(pixels_per_point);
        let mut laid = Vec::new();
        // Its letters are laid out in a frame of its own, then drawn here
        // while its font texture still has them where they were laid.
        let mut output = self.egui.run_ui(egui::RawInput::default(), |ui| {
            let ctx = ui.ctx();
            for look in &wanted {
                let s = look.scale();
                let layout = |words: String, font: FontId, colour| {
                    ctx.fonts_mut(|f| f.layout(words, font, colour, f32::INFINITY))
                };
                let width = |galley: Arc<Galley>| galley.size().x;
                // A bold tag in a bold face, where the system has one.
                let tag_font = match &look.tag {
                    Some(t) if t.bold && bold => {
                        FontId::new(NAME * s, egui::FontFamily::Name(BOLD.into()))
                    }
                    _ => FontId::proportional(NAME * s),
                };
                let tag = look.tag.as_ref().map_or(0.0, |t| {
                    width(layout(t.text.clone(), tag_font.clone(), Color32::WHITE)) + TAG_GAP * s
                });
                let name = width(layout(
                    look.name.clone(),
                    FontId::proportional(NAME * s),
                    Color32::WHITE,
                ));
                let number = width(layout(
                    look.badge(),
                    FontId::proportional(BADGE * s),
                    Color32::WHITE,
                ));
                let (card, badge) = if look.label {
                    (measure_label(s, tag + name), 0.0)
                } else {
                    measure(s, tag + name, number, look.voice != Voice::Quiet)
                };
                let shapes = shapes(look, card, tag, name, badge, tag_font, layout)
                    .into_iter()
                    .map(|shape| ClippedShape {
                        clip_rect: Rect::EVERYTHING,
                        shape,
                        transform_after_tessellation: egui::emath::TSTransform::IDENTITY,
                    })
                    .collect();
                let meshes: Vec<Mesh> = ctx
                    .tessellate(shapes, pixels_per_point)
                    .into_iter()
                    .filter_map(|c| match c.primitive {
                        Primitive::Mesh(mesh) => Some(mesh),
                        _ => None,
                    })
                    .collect();
                laid.push((look.clone(), card, meshes));
            }
        });
        // Its font texture is read here, never sent.
        output.textures_delta.clear();
        let font = self.egui.fonts(|f| f.image());
        let now = Instant::now();
        for (look, card, meshes) in laid {
            let pixels = [
                (card.x * pixels_per_point).ceil() as usize + 2 * ROOM,
                ((card.y + SHADOW) * pixels_per_point).ceil() as usize + 2 * ROOM,
            ];
            let origin = vec2(ROOM as f32, ROOM as f32);
            let image = raster(&meshes, &font, pixels_per_point, origin, pixels);
            let texture = TextureId::User(self.next);
            self.next += 1;
            MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.textures.push(
                texture,
                ImageDelta::full(image, egui::TextureOptions::LINEAR),
            );
            self.kept.insert(
                look,
                Picture {
                    texture,
                    card,
                    pixels,
                    used: now,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plate(x: f32, y: f32, name: &str, id: u32, scale: f32) -> Plate {
        Plate {
            x,
            y,
            name: name.into(),
            id,
            scale,
            opacity: 1.0,
            health: None,
            armour: None,
            voice: Voice::Quiet,
            tag: None,
            label: false,
            label_colour: None,
        }
    }

    /// Text as wide as 0.6 of its size a letter, as egui's font about is.
    fn width(text: &str, size: f32) -> f32 {
        text.chars().count() as f32 * size * 0.6
    }

    fn size(p: &Plate) -> egui::Vec2 {
        let s = step(p.scale);
        measure(
            s,
            width(&p.name, NAME * s),
            width(&format!("{:02}", p.id), BADGE * s),
            false,
        )
        .0
    }

    const SCREEN: Rect = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1920.0, 1080.0));

    #[test]
    fn a_plate_sits_above_the_head_with_its_badge_inside() {
        let p = plate(0.5, 0.5, "Ann", 24, 1.0);
        let card = layout(SCREEN, std::slice::from_ref(&p), 1.0, size)[0].unwrap();
        assert!(card.bottom() <= 540.0 && card.bottom() > 520.0, "{card:?}");
        assert!((card.center().x - 960.0).abs() <= 1.0);
    }

    #[test]
    fn a_farther_plate_is_smaller_and_never_covers_a_nearer_one() {
        let near = plate(0.5, 0.5, "Ann", 7, 1.0);
        let far = plate(0.5, 0.5, "Bo", 9, 0.72);
        assert_eq!(
            layout(SCREEN, &[near.clone(), far.clone()], 1.0, size)[1],
            None
        );
        let apart = plate(0.8, 0.5, "Bo", 9, 0.72);
        let places = layout(SCREEN, &[near, apart], 1.0, size);
        let (a, b) = (places[0].unwrap(), places[1].unwrap());
        assert!(b.height() < a.height());
    }

    #[test]
    fn plates_at_the_edge_stay_on_the_screen() {
        for x in [0.0, 1.0] {
            let card = layout(
                SCREEN,
                &[plate(x, 0.5, "A long name here", 3, 1.0)],
                1.0,
                size,
            )[0]
            .unwrap();
            assert!(card.left() >= 8.0 && card.right() <= 1912.0, "{card:?}");
        }
    }

    #[test]
    fn cards_go_on_whole_pixels() {
        for ppp in [1.0, 1.25, 1.5, 2.0] {
            let p = plate(0.4321, 0.5432, "Ann", 2, 0.86);
            let card = layout(SCREEN, std::slice::from_ref(&p), ppp, size)[0].unwrap();
            for v in [card.min.x, card.min.y] {
                assert!(((v * ppp) - (v * ppp).round()).abs() < 1e-3, "{v} at {ppp}");
            }
        }
    }

    #[test]
    fn a_plate_is_drawn_from_the_smallest_picture_at_least_as_big() {
        assert_eq!(class(1.0), 10);
        assert_eq!(class(0.72), 8);
        assert_eq!(class(0.8), 8);
        assert_eq!(class(0.81), 9);
        assert_eq!(class(0.2), 5);
        assert_eq!(class(9.0), 15);
        let mut s = 0.5;
        while s <= 1.5 {
            let picture = f32::from(class(s)) / CLASSES;
            assert!(picture >= s - 1e-3, "{s} from {picture}: never made bigger");
            assert!(picture / s <= 1.2 + 1e-3, "{s} from {picture}");
            if (0.72..=1.0).contains(&s) {
                assert!(picture / s <= 1.12, "the game's plates: {s} from {picture}");
            }
            s += 0.01;
        }
    }

    /// A square of `colour` from two triangles, in points.
    fn square(rect: Rect, colour: Color32) -> Mesh {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(rect, colour);
        mesh
    }

    /// The accent: green well above red and blue, unlike the white text,
    /// the orange of a hurt bar or the blue of armour.
    fn limeish(c: Color32) -> bool {
        let [r, g, b] = [c.r(), c.g(), c.b()].map(i32::from);
        g > 120 && g > r + 20 && g > b + 60
    }

    fn texel(image: &ColorImage, x: usize, y: usize) -> Color32 {
        image.pixels()[y * image.resolution()[0] + x]
    }

    #[test]
    fn triangles_sharing_an_edge_cover_each_pixel_once() {
        // Half see-through: a pixel drawn twice would come out darker.
        let colour = Color32::from_black_alpha(128);
        let font = ColorImage::filled([1, 1], Color32::WHITE);
        let mut mesh = Mesh::default();
        // A diagonal right through the pixels' middles, and a fan about a corner.
        let (a, b, c, d) = (
            egui::pos2(0.5, 0.5),
            egui::pos2(8.5, 0.5),
            egui::pos2(8.5, 8.5),
            egui::pos2(0.5, 8.5),
        );
        for p in [a, b, c, d] {
            mesh.colored_vertex(p, colour);
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        let image = raster(&[mesh], &font, 1.0, egui::Vec2::ZERO, [10, 10]);
        for y in 1..8 {
            for x in 1..8 {
                assert_eq!(texel(&image, x, y).a(), 128, "{x},{y}");
            }
        }
        assert_eq!(texel(&image, 9, 9).a(), 0, "outside");
        // Either way round, the same.
        let flipped = raster(
            &[{
                let mut m = square(Rect::from_min_max(a, c), colour);
                m.indices.reverse();
                m
            }],
            &font,
            1.0,
            egui::Vec2::ZERO,
            [10, 10],
        );
        assert_eq!(texel(&flipped, 4, 4).a(), 128);
    }

    #[test]
    fn colours_blend_over_what_is_drawn_already() {
        let font = ColorImage::filled([1, 1], Color32::WHITE);
        let all = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(4.0, 4.0));
        let under = square(all, Color32::from_rgb(200, 0, 0));
        let over = square(all, Color32::from_black_alpha(128));
        let image = raster(&[under, over], &font, 1.0, egui::Vec2::ZERO, [4, 4]);
        let c = texel(&image, 2, 2);
        assert_eq!((c.a(), c.g()), (255, 0));
        assert!((99..=101).contains(&c.r()), "{c:?}");
    }

    /// The textures the painter is handed.
    struct Handed {
        set: HashMap<TextureId, Arc<ColorImage>>,
        free: std::collections::HashSet<TextureId>,
    }

    impl Handed {
        fn is_empty(&self) -> bool {
            self.set.is_empty() && self.free.is_empty()
        }
    }

    /// Pictures made for `plates`, and what the painter is handed.
    fn drawn(
        pictures: &mut Pictures,
        plates: &[Plate],
        ppp: f32,
    ) -> (Vec<ClippedPrimitive>, Handed) {
        let screen = Rect::from_min_size(egui::Pos2::ZERO, SCREEN.size() / ppp);
        let (squares, mut textures) = pictures.squares(plates, screen, ppp);
        let set = textures
            .set
            .iter()
            .map(|(id, deltas)| {
                assert_eq!(deltas.len(), 1);
                assert!(deltas[0].pos.is_none(), "sent whole");
                let egui::ImageData::Color(image) = &deltas[0].image;
                (*id, image.clone())
            })
            .collect();
        let free = textures.free.iter().copied().collect();
        textures.clear();
        (squares, Handed { set, free })
    }

    fn mesh(c: &ClippedPrimitive) -> &Mesh {
        match &c.primitive {
            Primitive::Mesh(m) => m,
            _ => panic!("a mesh"),
        }
    }

    #[test]
    fn a_card_looks_as_it_did() {
        let mut pictures = Pictures::default();
        let (squares, textures) = drawn(&mut pictures, &[plate(0.5, 0.5, "Annabel", 7, 1.0)], 1.25);
        let id = mesh(&squares[0]).texture_id;
        assert!(matches!(id, TextureId::User(_)));
        let image = textures.set[&id].clone();
        let [w, h] = image.resolution();
        let picture = pictures.kept.values().next().unwrap();
        assert_eq!(picture.pixels, [w, h]);
        // As big as the card measures, with room for its soft edge and shadow.
        assert_eq!(w, (picture.card.x * 1.25).ceil() as usize + 2 * ROOM);
        assert_eq!(
            h,
            ((picture.card.y + SHADOW) * 1.25).ceil() as usize + 2 * ROOM
        );
        assert!(
            picture.card.x > 60.0 && picture.card.y > 25.0,
            "{:?}",
            picture.card
        );
        let at = |x: f32, y: f32| texel(&image, x.round() as usize, y.round() as usize);
        // The corners are clear, rounded away.
        assert_eq!(at(1.0, 1.0).a(), 0);
        assert_eq!(texel(&image, w - 2, 1).a(), 0);
        // The lime bar down the left.
        let bar = at(ROOM as f32 + 1.5, h as f32 / 2.0);
        assert!(limeish(bar), "lime: {bar:?}");
        // The dark card, all but see-through.
        let card = at(w as f32 * 0.55, ROOM as f32 + 3.0);
        assert!(
            card.a() > 220 && card.r() < 40 && card.g() < 40,
            "dark: {card:?}"
        );
        // The name's letters, light, somewhere along its middle.
        let row = (h as f32 / 2.0 - 1.0) as usize;
        let light = (0..w / 2)
            .map(|x| texel(&image, x, row))
            .filter(|c| c.g() > 150)
            .count();
        assert!(light > 3, "letters: {light}");
        // The badge's number, lime, toward the right.
        let lime = (w * 3 / 4..w)
            .flat_map(|x| (0..h).map(move |y| (x, y)))
            .map(|(x, y)| texel(&image, x, y))
            .filter(|&c| limeish(c))
            .count();
        assert!(lime > 3, "badge: {lime}");
    }

    #[test]
    fn an_admins_tag_goes_before_the_name_in_its_colour() {
        let mut pictures = Pictures::default();
        let bare = plate(0.3, 0.5, "Ann", 7, 1.0);
        let tagged = Plate {
            x: 0.7,
            tag: Some(Tag {
                text: "[Admin]".into(),
                color: [230, 40, 40],
                bold: true,
            }),
            ..bare.clone()
        };
        let (_, textures) = drawn(&mut pictures, &[bare.clone(), tagged.clone()], 1.0);
        assert_eq!(textures.set.len(), 2, "a picture each");
        let card = |p: &Plate| pictures.kept[&Look::of(p)].card;
        assert!(
            card(&tagged).x > card(&bare).x + 30.0,
            "{:?} {:?}",
            card(&tagged),
            card(&bare)
        );
        assert_eq!(card(&tagged).y, card(&bare).y);
        let image = &textures.set[&pictures.kept[&Look::of(&tagged)].texture];
        let [w, h] = image.resolution();
        // Red letters along the middle, in the card's first part, past the bar.
        let row = (h as f32 / 2.0 - 1.0) as usize;
        let red = (10..w / 2)
            .map(|x| texel(image, x, row))
            .filter(|c| c.r() > 150 && c.g() < 100 && c.b() < 100)
            .count();
        assert!(red > 3, "tag letters: {red}");
    }

    #[test]
    fn a_bold_tag_is_drawn_once_in_a_bold_face_where_the_system_has_one() {
        let mut pictures = Pictures::default();
        let tagged = |x: f32, bold: bool| Plate {
            x,
            tag: Some(Tag {
                text: "Admin".into(),
                color: [40, 90, 230],
                bold,
            }),
            ..plate(x, 0.5, "Ann", 7, 0.72)
        };
        let (plain, bold) = (tagged(0.3, false), tagged(0.7, true));
        let (_, textures) = drawn(&mut pictures, &[plain.clone(), bold.clone()], 1.0);
        let blue = |p: &Plate| {
            let image = &textures.set[&pictures.kept[&Look::of(p)].texture];
            let [w, h] = image.resolution();
            (0..w)
                .flat_map(|x| (0..h).map(move |y| (x, y)))
                .filter(|&(x, y)| {
                    let c = texel(image, x, y);
                    c.b() > 150 && c.r() < 120
                })
                .count()
        };
        if pictures.bold {
            assert!(
                blue(&bold) > blue(&plain),
                "{} {}",
                blue(&bold),
                blue(&plain)
            );
        } else {
            assert!(blue(&bold) > 0, "drawn plain");
        }
    }

    #[test]
    fn a_picture_is_made_once_then_only_moved_and_faded() {
        let mut pictures = Pictures::default();
        let near = plate(0.5, 0.5, "Ann", 7, 1.0);
        let (first, textures) = drawn(&mut pictures, std::slice::from_ref(&near), 1.0);
        assert_eq!(textures.set.len(), 1);
        let moved = plate(0.25, 0.75, "Ann", 7, 1.0);
        let (there, textures) = drawn(&mut pictures, std::slice::from_ref(&moved), 1.0);
        assert!(textures.is_empty(), "nothing new for the painter");
        let faded = Plate {
            opacity: 0.5,
            ..near.clone()
        };
        let (dim, _) = drawn(&mut pictures, std::slice::from_ref(&faded), 1.0);
        let (a, b, c) = (mesh(&first[0]), mesh(&there[0]), mesh(&dim[0]));
        // One square each.
        assert_eq!((a.vertices.len(), a.indices.len()), (4, 6));
        assert_eq!(a.texture_id, b.texture_id);
        let shift = b.vertices[0].pos - a.vertices[0].pos;
        assert!(shift.length() > 100.0);
        for ((a, b), c) in a.vertices.iter().zip(&b.vertices).zip(&c.vertices) {
            assert!(
                (b.pos - a.pos - shift).length() < 1e-3,
                "the same square, moved"
            );
            assert_eq!((a.uv, a.pos), (c.uv, c.pos));
            assert_eq!(c.color, a.color.gamma_multiply(0.5));
        }
        // A picture drawn at its own size covers whole pixels, one for each texel.
        let square = Rect::from_min_max(a.vertices[0].pos, a.vertices[3].pos);
        let picture = pictures.kept.values().next().unwrap();
        assert_eq!(square.width(), picture.pixels[0] as f32);
        assert_eq!(square.min.x, square.min.x.round());
        // Farther, within its size class: the same picture, smaller.
        let farther = plate(0.5, 0.5, "Ann", 7, 0.95);
        let (small, textures) = drawn(&mut pictures, std::slice::from_ref(&farther), 1.0);
        assert!(textures.is_empty());
        let small = mesh(&small[0]);
        assert_eq!(small.texture_id, a.texture_id);
        let width = small.vertices[1].pos.x - small.vertices[0].pos.x;
        assert!((width - square.width() * 0.95).abs() < 0.01);
        // Another name, or another class, is a new picture.
        let (_, textures) = drawn(&mut pictures, &[plate(0.5, 0.5, "Bo", 7, 1.0)], 1.0);
        assert_eq!(textures.set.len(), 1);
        let (_, textures) = drawn(&mut pictures, &[plate(0.5, 0.5, "Ann", 7, 0.8)], 1.0);
        assert_eq!(textures.set.len(), 1);
        assert_eq!(pictures.next - FIRST_TEXTURE, 3, "three made in all");
    }

    #[test]
    fn nearer_plates_are_drawn_last() {
        let mut pictures = Pictures::default();
        let plates = [
            plate(0.3, 0.5, "Near", 1, 1.0),
            plate(0.7, 0.5, "Far", 2, 0.8),
        ];
        let (squares, textures) = drawn(&mut pictures, &plates, 1.0);
        assert_eq!(squares.len(), 2);
        assert_eq!(textures.set.len(), 2);
        let x = |c: &ClippedPrimitive| mesh(c).vertices[0].pos.x;
        assert!(x(&squares[0]) > x(&squares[1]), "the far one first");
    }

    #[test]
    fn pictures_are_let_go_when_unused_or_too_many() {
        let mut pictures = Pictures::default();
        let (_, textures) = drawn(&mut pictures, &[plate(0.5, 0.5, "Ann", 7, 1.0)], 1.0);
        let ann = *textures.set.keys().next().unwrap();
        for p in pictures.kept.values_mut() {
            p.used -= UNUSED;
        }
        let (_, textures) = drawn(&mut pictures, &[plate(0.5, 0.5, "Bo", 8, 1.0)], 1.0);
        assert!(textures.free.contains(&ann), "unused: freed");
        assert_eq!(pictures.kept.len(), 1);
        // Many names in a row: no more than the most kept, the oldest let go.
        let mut freed = 0;
        for i in 0..40 {
            let (_, textures) = drawn(
                &mut pictures,
                &[plate(0.5, 0.5, &format!("P{i}"), i, 1.0)],
                1.0,
            );
            freed += textures.free.len();
            assert!(pictures.kept.len() <= MOST);
        }
        assert_eq!(freed + MOST, 41);
        // Another size of pixel: all made anew.
        let kept = pictures.kept.len();
        let (_, textures) = drawn(&mut pictures, &[plate(0.5, 0.5, "P39", 39, 1.0)], 1.5);
        assert_eq!(textures.free.len(), kept);
        assert_eq!(textures.set.len(), 1);
    }

    fn with(health: Option<f32>, armour: Option<f32>, voice: Voice) -> Plate {
        Plate {
            health,
            armour,
            voice,
            ..plate(0.5, 0.5, "Ann", 7, 1.0)
        }
    }

    /// The bars' rectangles of each colour, in pixels at 1 pixel a point.
    fn painted(m: &Mesh, colour: Color32) -> Vec<Rect> {
        m.vertices
            .chunks(4)
            .filter(|v| v[0].color == colour)
            .map(|v| Rect::from_min_max(v[0].pos, v[3].pos))
            .collect()
    }

    #[test]
    fn health_and_armour_are_bars_of_segments_under_the_card() {
        let mut pictures = Pictures::default();
        let (squares, textures) = drawn(
            &mut pictures,
            &[with(Some(0.3), Some(0.5), Voice::Quiet)],
            1.0,
        );
        assert_eq!(squares.len(), 2, "the card, then its bars");
        assert!(
            textures.set.contains_key(&WHITE),
            "the bars' white sent once"
        );
        let card = mesh(&squares[0]);
        let bars = mesh(&squares[1]);
        assert_eq!(bars.texture_id, WHITE);
        let card_bottom = card.vertices[3].pos.y - ROOM as f32 - SHADOW;
        // Every segment's track is there, under the card, both rows.
        let tracks = painted(bars, TRACK);
        assert_eq!(tracks.len(), 2 * SEGMENTS);
        assert!(
            tracks.iter().all(|r| r.top() >= card_bottom.floor()),
            "{tracks:?}"
        );
        // 30%: one whole segment and half of the next, amber.
        let health = painted(bars, HURT);
        assert_eq!(health.len(), 2);
        let full = tracks[0].width();
        assert_eq!(health[0].width(), full);
        assert!((health[1].width() - full / 2.0).abs() <= 1.0);
        // Armour half worn: two and a half segments, blue, below the health.
        let armour = painted(bars, ARMOUR);
        assert_eq!(armour.len(), 3);
        assert!(armour[0].top() > health[0].bottom());
        // Next frame: nothing new for the painter, though health changed.
        let (_, textures) = drawn(
            &mut pictures,
            &[with(Some(0.9), Some(0.5), Voice::Quiet)],
            1.0,
        );
        assert!(textures.is_empty(), "health is no new picture");
    }

    #[test]
    fn armour_shows_only_while_worn() {
        let mut pictures = Pictures::default();
        for armour in [None, Some(0.0)] {
            let (squares, _) = drawn(&mut pictures, &[with(Some(1.0), armour, Voice::Quiet)], 1.0);
            let bars = mesh(&squares[1]);
            assert_eq!(
                painted(bars, TRACK).len(),
                SEGMENTS,
                "health alone: {armour:?}"
            );
            assert!(painted(bars, ARMOUR).is_empty());
            assert_eq!(painted(bars, HEALTHY).len(), SEGMENTS);
        }
        // Neither known: no bars at all.
        let (squares, _) = drawn(&mut pictures, &[with(None, None, Voice::Quiet)], 1.0);
        assert_eq!(squares.len(), 1);
    }

    #[test]
    fn health_turns_amber_then_red_as_it_falls() {
        assert_eq!(health_colour(1.0), HEALTHY);
        assert_eq!(health_colour(0.51), HEALTHY);
        assert_eq!(health_colour(0.5), HURT);
        assert_eq!(health_colour(0.26), HURT);
        assert_eq!(health_colour(0.25), CRITICAL);
        assert_eq!(health_colour(0.0), CRITICAL);
        // At 0 nothing is filled.
        let p = with(Some(0.0), None, Voice::Quiet);
        let card = Rect::from_min_size(egui::pos2(100.0, 100.0), vec2(80.0, 27.0));
        let bars = bar_mesh(&p, card, 1.0, 1.0).unwrap();
        assert!(painted(&bars, CRITICAL).is_empty());
    }

    #[test]
    fn the_bars_keep_the_card_above_the_head() {
        let ann = with(Some(1.0), Some(1.0), Voice::Quiet);
        let bare = with(None, None, Voice::Quiet);
        let tall = layout(SCREEN, std::slice::from_ref(&ann), 1.0, |p| {
            size(p) + vec2(0.0, bars_height(p, 1.0))
        })[0]
            .unwrap();
        let short = layout(SCREEN, std::slice::from_ref(&bare), 1.0, size)[0].unwrap();
        assert_eq!(
            tall.bottom(),
            short.bottom(),
            "the bars end where the card did"
        );
        assert!(tall.top() < short.top());
        // A gap of 3, health 4, a gap of 3 and armour 3.
        assert_eq!(bars_height(&ann, 1.0), 13.0);
    }

    #[test]
    fn talking_and_muted_have_pictures_of_their_own() {
        let mut pictures = Pictures::default();
        let (quiet, t) = drawn(&mut pictures, &[with(None, None, Voice::Quiet)], 1.0);
        let quiet_id = mesh(&quiet[0]).texture_id;
        let quiet_image = t.set[&quiet_id].clone();
        let (talking, t) = drawn(&mut pictures, &[with(None, None, Voice::Talking)], 1.0);
        let talking_id = mesh(&talking[0]).texture_id;
        assert_ne!(talking_id, quiet_id);
        let talking_image = t.set[&talking_id].clone();
        let (muted, t) = drawn(&mut pictures, &[with(None, None, Voice::Muted)], 1.0);
        let muted_image = t.set[&mesh(&muted[0]).texture_id].clone();
        // Room for the icon.
        assert!(talking_image.resolution()[0] > quiet_image.resolution()[0]);
        assert_eq!(talking_image.resolution(), muted_image.resolution());
        // Talking: the top edge is lime, and the wave too.
        let [w, h] = talking_image.resolution();
        let top = (w / 3..w * 2 / 3)
            .filter(|&x| limeish(texel(&talking_image, x, ROOM)))
            .count();
        assert!(top > w / 6, "lime edge: {top}");
        let quiet_top = (w / 3..w * 2 / 3)
            .filter(|&x| limeish(texel(&quiet_image, x, ROOM)))
            .count();
        assert_eq!(quiet_top, 0);
        // Muted: a grey icon, nothing lime but the bar and badge.
        let greys = |image: &ColorImage| {
            let [w, h] = image.resolution();
            (0..w)
                .flat_map(|x| (0..h).map(move |y| (x, y)))
                .filter(|&(x, y)| {
                    let c = texel(image, x, y);
                    c.r() > 120 && (c.r() as i32 - c.b() as i32).abs() < 25
                })
                .count()
        };
        assert!(greys(&muted_image) > greys(&quiet_image) + 10);
        let _ = h;
        // Back to quiet: the first picture again.
        let (again, t) = drawn(&mut pictures, &[with(None, None, Voice::Quiet)], 1.0);
        assert_eq!(mesh(&again[0]).texture_id, quiet_id);
        assert!(t.is_empty());
    }

    /// A script's label with `text` at the point (`x`, `y`).
    fn label(x: f32, y: f32, text: &str, scale: f32) -> Plate {
        Plate {
            label: true,
            ..plate(x, y, text, 0, scale)
        }
    }

    #[test]
    fn a_label_is_a_plate_without_a_number_and_its_picture_is_kept() {
        let mut pictures = Pictures::default();
        let name = plate(0.3, 0.5, "Door", 5, 1.0);
        let text = label(0.7, 0.5, "Door", 1.0);
        let (squares, textures) = drawn(&mut pictures, &[name.clone(), text.clone()], 1.0);
        assert_eq!(squares.len(), 2, "both are drawn");
        assert_eq!(textures.set.len(), 2, "a picture each, in the one cache");
        let card = |p: &Plate| pictures.kept[&Look::of(p)].card;
        assert!(
            card(&text).x < card(&name).x - 10.0,
            "no badge: {:?} {:?}",
            card(&text),
            card(&name)
        );
        // Next frame, moved: nothing is made again.
        let moved = label(0.6, 0.4, "Door", 1.0);
        let (squares, textures) = drawn(&mut pictures, &[name, moved], 1.0);
        assert_eq!(squares.len(), 2);
        assert!(textures.is_empty(), "the text is not rasterised again");
    }

    #[test]
    fn a_label_has_no_badge_lime_in_its_picture() {
        let mut pictures = Pictures::default();
        let text = label(0.3, 0.5, "Door", 1.0);
        let name = plate(0.7, 0.5, "Door", 7, 1.0);
        let (_, textures) = drawn(&mut pictures, &[text.clone(), name.clone()], 1.0);
        // The badge's lime letters sit at the right end of a name plate.
        let lime = |p: &Plate| {
            let image = &textures.set[&pictures.kept[&Look::of(p)].texture];
            let [w, h] = image.resolution();
            (w * 3 / 4..w)
                .flat_map(|x| (0..h).map(move |y| (x, y)))
                .map(|(x, y)| texel(image, x, y))
                .filter(|&c| limeish(c))
                .count()
        };
        assert!(lime(&name) > 3, "the control has its badge");
        assert_eq!(lime(&text), 0);
    }

    #[test]
    fn names_are_placed_first_and_a_label_that_would_cover_one_is_left_out() {
        let mut pictures = Pictures::default();
        let name = plate(0.5, 0.5, "Ann", 7, 1.0);
        // Nearer by its place in the list than nothing: the names go first.
        let over = label(0.5, 0.5, "Press E", 1.0);
        let apart = label(0.5, 0.9, "Shop", 1.0);
        let (squares, _) = drawn(&mut pictures, &[name.clone(), over, apart.clone()], 1.0);
        assert_eq!(squares.len(), 2);
        // Farthest first: the label apart, then the name over it.
        assert_eq!(
            mesh(&squares[0]).texture_id,
            pictures.kept[&Look::of(&apart)].texture
        );
        assert_eq!(
            mesh(&squares[1]).texture_id,
            pictures.kept[&Look::of(&name)].texture
        );
    }
}
