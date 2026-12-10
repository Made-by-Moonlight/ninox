//! The Swarm tab: a hub (DONE) with a ray from every worker card, orchestrator
//! zones around it, and the conversations between zones drawn through the
//! hub. The data and the zone order come from `ninox_core::swarm` (computed
//! once, server-side logic); this file only places and draws them.
//!
//! The map is one canvas so rays and thread lines share the cards' exact
//! coordinates; [`place`] is the single source of those coordinates.

use iced::widget::canvas::{self, Frame, Geometry, Path, Stroke};
use iced::widget::{column, container, row, text, Space};
use iced::{alignment, mouse, Alignment, Background, Border, Color, Element, Length, Pixels, Point, Rectangle, Renderer, Size, Theme, Vector};

use ninox_core::swarm::{self, Card, CardState, HubMessage, LayoutMemory, NoProgress, ProgressKind, Snapshot, Zone};
use ninox_core::Store;

use super::shell::tokens;
use crate::app::{App, Message};
use crate::style::{MONO, MONO_MEDIUM, SANS, SANS_BOLD, SANS_SEMIBOLD};

// ── state ───────────────────────────────────────────────────────────────────

/// Seconds between animation frames.
pub const FRAME_SECS: f32 = 1.0 / 30.0;
/// How long a message's speech bubble and its zone's red glow last.
const BUBBLE_SECS: f32 = 7.0;
const MESSAGE_DOT_SECS: f32 = 2.0;
const LANDING_DOT_SECS: f32 = 1.4;
const EFFECT_KEEP_SECS: f32 = BUBBLE_SECS + 1.0;
/// Only the newest few messages of one refresh animate, so a burst doesn't
/// cover the map in bubbles.
const MAX_NEW_EFFECTS: usize = 3;

#[derive(Debug, Clone, PartialEq)]
pub enum EffectKind {
    /// A worker landed: a green dot flies from its zone into the hub.
    Landing { zone: Option<String> },
    /// A cross-tree message arrived: a red dot flies between the zones and a
    /// bubble shows the text beside the receiver.
    Message { from_zone: String, to_zone: String, from: String, to: String, text: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Effect {
    pub kind: EffectKind,
    pub born: f32,
}

#[derive(Debug, Clone, Default)]
pub struct SwarmState {
    pub snapshot:  Option<Snapshot>,
    memory:        Option<LayoutMemory>,
    /// Animation clock in seconds; advances only while the tab is showing.
    pub phase:     f32,
    pub effects:   Vec<Effect>,
    seen_landing:  i64,
    seen_message:  i64,
    /// Reduced motion: no tick runs, so no effects may be spawned.
    pub still:     bool,
    /// Bumps whenever the static layer's inputs change.
    pub version:   u64,
    /// The thread drawer, when one is open.
    pub drawer:    Option<super::swarm_rail::Drawer>,
    /// The rail entry that opened the terminal being shown.
    pub pinned:    Option<ninox_core::swarm::RailEntry>,
    /// `Open in Fleet` was used: the fleet islands show instead of the map.
    pub fleet_open: bool,
    /// A short inline note under the header (e.g. why a click did nothing).
    pub note:      Option<String>,
    #[cfg(debug_assertions)]
    mirrored_at:   Option<std::time::Instant>,
}

#[cfg(debug_assertions)]
const MIRROR_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

impl SwarmState {
    /// The map shows a copy of a store (dev demo or live mirror), so its
    /// sessions cannot be opened from this instance.
    pub fn read_only() -> bool {
        #[cfg(debug_assertions)]
        {
            std::env::var_os("NINOX_SWARM_DEMO_DB").is_some() || std::env::var_os("NINOX_SWARM_MIRROR_DB").is_some()
        }
        #[cfg(not(debug_assertions))]
        {
            false
        }
    }

    /// Rebuilds the snapshot from the store and turns what is new since the
    /// last one into animations (none on the first load).
    pub fn refresh(&mut self, store: &Store, now: i64) {
        // Debug builds only. `NINOX_SWARM_DEMO_DB` is a seeded database the
        // poller never touches (see `seed_swarm_demo_db`); `NINOX_SWARM_MIRROR_DB`
        // is the live store, re-copied read-only into a scratch file every
        // `MIRROR_EVERY` so the real fleet can be watched without any write.
        #[cfg(debug_assertions)]
        {
            if let Some(demo) = std::env::var_os("NINOX_SWARM_DEMO_DB").and_then(|p| Store::open(p).ok()) {
                return self.refresh_from(&demo, now);
            }
            if let Some(src) = std::env::var_os("NINOX_SWARM_MIRROR_DB") {
                let scratch = std::env::temp_dir().join(format!("ninox-swarm-mirror-{}.db", std::process::id()));
                if self.mirrored_at.is_none_or(|t| t.elapsed() >= MIRROR_EVERY)
                    && Store::mirror_copy(&src, &scratch).is_ok()
                {
                    self.mirrored_at = Some(std::time::Instant::now());
                }
                if let Ok(copy) = Store::open(&scratch) {
                    return self.refresh_from(&copy, now);
                }
            }
        }
        self.refresh_from(store, now);
    }

    fn refresh_from(&mut self, store: &Store, now: i64) {
        let Ok(snap) = swarm::snapshot_from_store(store, &NoProgress, &mut self.memory, now) else { return };
        self.absorb(snap);
    }

    fn absorb(&mut self, snap: Snapshot) {
        let first = self.snapshot.is_none();
        let landing_at = snap.hub.latest.as_ref().map_or(0, |l| l.at);
        let newest_msg = snap.hub_messages.iter().map(|m| m.at).max().unwrap_or(0);
        if !first && !self.still {
            if let Some(l) = snap.hub.latest.as_ref().filter(|l| l.at > self.seen_landing) {
                let zone = snap.rail.completed.iter().find(|e| e.session_id == l.session_id).and_then(|e| e.zone_id.clone());
                self.effects.push(Effect { kind: EffectKind::Landing { zone }, born: self.phase });
            }
            let mut fresh: Vec<&HubMessage> = snap.hub_messages.iter().filter(|m| m.at > self.seen_message).collect();
            fresh.sort_by_key(|m| std::cmp::Reverse(m.at));
            for m in fresh.into_iter().take(MAX_NEW_EFFECTS) {
                let from_zone = sender_zone(&snap, m);
                let to_zone = if from_zone == m.a_id { m.b_id.clone() } else { m.a_id.clone() };
                self.effects.push(Effect {
                    kind: EffectKind::Message {
                        from_zone,
                        to_zone,
                        from: m.from_session.clone(),
                        to: m.to_session.clone(),
                        text: m.text.clone(),
                    },
                    born: self.phase,
                });
            }
        }
        self.seen_landing = self.seen_landing.max(landing_at);
        self.seen_message = self.seen_message.max(newest_msg);
        let same = self.snapshot.as_ref().is_some_and(|old| {
            let mut a = old.clone();
            a.generated_at = snap.generated_at;
            a == snap && old.generated_at / 60_000 == snap.generated_at / 60_000
        });
        if !same {
            self.version += 1;
        }
        self.snapshot = Some(snap);
    }

    pub fn tick(&mut self) {
        self.phase += FRAME_SECS;
        let now = self.phase;
        self.effects.retain(|e| now - e.born < EFFECT_KEEP_SECS);
    }
}

/// Which of a thread's two zones a message came from.
fn sender_zone(snap: &Snapshot, m: &HubMessage) -> String {
    if m.from_session == m.a_id {
        return m.a_id.clone();
    }
    if m.from_session == m.b_id {
        return m.b_id.clone();
    }
    snap.band
        .iter()
        .chain(&snap.zones)
        .find(|z| z.workers.iter().any(|w| w.id == m.from_session))
        .map(|z| z.id.clone())
        .unwrap_or_else(|| m.a_id.clone())
}

// ── geometry ────────────────────────────────────────────────────────────────

const PAD: f32 = 18.0;
const GAP_Y: f32 = 20.0;
const CARD_W: f32 = 220.0;
const CARD_H: f32 = 66.0;
const CARD_GAP: f32 = 8.0;
const STRIP_H: f32 = 20.0;
/// Width kept clear around the hub between the two zone columns.
const HUB_GAP: f32 = 260.0;
const HUB_R: f32 = 60.0;
const DAY_MS: i64 = 86_400_000;
/// Below this inner width the columns stack under the hub.
const TWO_COLUMN_MIN: f32 = 2.0 * CARD_W + 200.0;

#[derive(Debug, Clone, PartialEq)]
pub struct PlacedZone {
    pub rect:  Rectangle,
    /// Header height: title, then subtitle lines when there are any.
    pub head:  f32,
    /// The title, wrapped at word boundaries to at most two lines.
    pub title: Vec<String>,
    /// Indices into the zone's workers that are shown as cards (not stale).
    pub live:  Vec<usize>,
    /// One rect per `live` entry.
    pub cards: Vec<Rectangle>,
    /// Workers idle for over a day, folded into one strip.
    pub stale: usize,
    pub strip: Option<Rectangle>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    /// Band zones first, then the zones, in the snapshot's order.
    pub zones:  Vec<PlacedZone>,
    pub hub:    Point,
    pub height: f32,
}

/// The zone's subtitle: the step and its percentage (only a real task-list
/// percentage counts), and the first thread.
fn subtitle(z: &Zone) -> (Option<String>, Option<String>) {
    let pct = match (z.percent, z.percent_kind) {
        (Some(p), Some(ProgressKind::Steps)) => Some(format!("{p}% of steps")),
        _ => None,
    };
    let base = match (&z.plan_step, pct) {
        (Some(step), Some(p)) => Some(format!("{} · {p}", clip(step, 36))),
        (Some(step), None) => Some(clip(step, 48)),
        (None, p) => p,
    };
    let thread = z.threads.first().map(|t| {
        let more = if z.threads.len() > 1 { format!(" +{}", z.threads.len() - 1) } else { String::new() };
        let label = if t.label.is_empty() { t.other_display_name.clone() } else { t.label.clone() };
        format!("↔ {label} · {} msgs{more}", t.count)
    });
    (base, thread)
}

const TITLE_LINE_H: f32 = 13.0;

/// The zone title in capitals, wrapped to the zone's width. The estimate is
/// 7.8 px per bold 11 px capital, deliberately generous so it never overruns.
fn title_lines(z: &Zone, width: f32, stale_in_title: usize) -> Vec<String> {
    let note = if stale_in_title > 0 { format!(" · {stale_in_title} stale") } else { String::new() };
    wrap_lines(&format!("{}{note}", swarm::bare_name(&z.name).to_uppercase()), ((width - 16.0) / 7.8) as usize, 2)
}

fn head_height(z: &Zone) -> f32 {
    match subtitle(z) {
        (None, None) => 26.0,
        (Some(_), Some(_)) => 58.0,
        _ => 42.0,
    }
}

fn live_indices(z: &Zone) -> Vec<usize> {
    z.workers.iter().enumerate().filter(|(_, c)| c.stale_ms.is_none()).map(|(i, _)| i).collect()
}

/// The zone's shown cards with their rects.
fn live_cards<'a>(z: &'a Zone, p: &'a PlacedZone) -> impl Iterator<Item = (&'a Card, Rectangle)> {
    p.live.iter().zip(&p.cards).map(|(i, r)| (&z.workers[*i], *r))
}

/// Compact zones in two columns either side of the hub, as in the approved
/// mock-up: fixed-width cards, stale workers folded into one strip, a zone
/// with nothing live reduced to its header.
pub fn place(s: &Snapshot, width: f32) -> Placed {
    let inner = (width - 2.0 * PAD).max(1.0);
    let two = inner >= TWO_COLUMN_MIN;
    let gap = if two { HUB_GAP.min(inner - 2.0 * CARD_W) } else { 0.0 };
    let col_w = if two { (inner - gap) / 2.0 } else { inner };
    let per_row = (((col_w + CARD_GAP) / (CARD_W + CARD_GAP)).floor() as usize).max(1);
    let hub = Point::new(width / 2.0, PAD + HUB_R + 60.0);
    let top = if two { PAD } else { hub.y + HUB_R + 70.0 };
    let col_x = [PAD, PAD + col_w + gap];
    let mut col_y = [top, top];
    let mut zones = Vec::new();

    for z in s.band.iter().chain(&s.zones) {
        let live = live_indices(z);
        let stale = z.workers.len() - live.len();
        let cols = live.len().min(per_row).max(1);
        let w = if live.is_empty() { 260.0_f32.min(col_w) } else { cols as f32 * (CARD_W + CARD_GAP) - CARD_GAP };
        let title = title_lines(z, w, if live.is_empty() { stale } else { 0 });
        let extra = TITLE_LINE_H * (title.len() as f32 - 1.0);
        let head = head_height(z) + extra;
        let rows = live.len().div_ceil(cols);
        let mut h = if live.is_empty() { head.max(34.0 + extra) } else { head + rows as f32 * (CARD_H + CARD_GAP) - CARD_GAP };
        let strip_y = h + CARD_GAP;
        if stale > 0 && !live.is_empty() {
            h += CARD_GAP + STRIP_H;
        }
        let c = if two && col_y[1] < col_y[0] { 1 } else { 0 };
        let rect = Rectangle::new(Point::new(col_x[c], col_y[c]), Size::new(w, h));
        let cards = (0..live.len())
            .map(|i| {
                Rectangle::new(
                    Point::new(rect.x + (i % cols) as f32 * (CARD_W + CARD_GAP), rect.y + head + (i / cols) as f32 * (CARD_H + CARD_GAP)),
                    Size::new(CARD_W, CARD_H),
                )
            })
            .collect();
        let strip = (stale > 0 && !live.is_empty()).then(|| Rectangle::new(Point::new(rect.x, rect.y + strip_y), Size::new(w, STRIP_H)));
        zones.push(PlacedZone { rect, head, title, live, cards, stale, strip });
        col_y[c] += h + GAP_Y;
    }

    let height = (col_y[0].max(col_y[1]) - GAP_Y + PAD).max(hub.y + HUB_R + 70.0);
    Placed { zones, hub, height }
}

/// All zones in the order [`place`] returns them.
fn ordered_zones(s: &Snapshot) -> impl Iterator<Item = &Zone> {
    s.band.iter().chain(s.zones.iter())
}

// ── text helpers ────────────────────────────────────────────────────────────

/// Up to `max_lines` lines of about `max_chars` each, breaking at spaces; the
/// last line ends in an ellipsis when the text doesn't fit.
pub fn wrap_lines(s: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    let max_chars = max_chars.max(4);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cut = false;
    for w in s.split_whitespace() {
        let w = clip(w, max_chars);
        let sep = usize::from(!cur.is_empty());
        if cur.chars().count() + sep + w.chars().count() <= max_chars {
            if sep == 1 {
                cur.push(' ');
            }
            cur.push_str(&w);
        } else if lines.len() + 1 < max_lines {
            lines.push(std::mem::replace(&mut cur, w));
        } else {
            cut = true;
            break;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if cut {
        if let Some(last) = lines.last_mut() {
            let mut t: String = last.chars().take(max_chars.saturating_sub(1)).collect();
            if t.ends_with('…') {
                t.pop();
            }
            t.push('…');
            *last = t;
        }
    }
    lines
}

pub fn wrap_two(s: &str, max_chars: usize) -> Vec<String> {
    wrap_lines(s, max_chars, 2)
}

/// A thread line cut at a word boundary in its label, keeping the message
/// count that follows the last separator.
fn clip_thread(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    match s.rsplit_once(" · ") {
        Some((label, suffix)) if suffix.chars().count() + 6 < max_chars => {
            format!("{} · {suffix}", clip_words(label, max_chars - suffix.chars().count() - 3))
        }
        _ => clip_words(s, max_chars),
    }
}

/// One line, cut at a word boundary.
fn clip_words(s: &str, max_chars: usize) -> String {
    wrap_lines(s, max_chars, 1).into_iter().next().unwrap_or_default()
}

fn clip(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars.saturating_sub(1)).collect::<String>() + "…"
    }
}

fn age(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    match s {
        0..=59 => format!("{s} s ago"),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

fn short_age(ms: i64) -> String {
    let h = (ms / 3_600_000).max(0);
    if h >= 24 { format!("{}d", h / 24) } else { format!("{h}h") }
}

// ── colours ─────────────────────────────────────────────────────────────────

/// The eight zone colours, indexed by `Zone::color`.
pub const ZONE_COLORS: [Color; 8] =
    [tokens::TEAL, tokens::VIOLET, tokens::AMBER, tokens::GREEN, tokens::BLUE, tokens::PINK, tokens::CYAN, tokens::ORANGE];

fn zone_color(z: &Zone) -> Color {
    ZONE_COLORS[(z.color as usize) % ZONE_COLORS.len()]
}

fn alpha(c: Color, a: f32) -> Color {
    Color { a, ..c }
}

fn mix(base: Color, over: Color, t: f32) -> Color {
    Color {
        r: base.r + (over.r - base.r) * t,
        g: base.g + (over.g - base.g) * t,
        b: base.b + (over.b - base.b) * t,
        a: 1.0,
    }
}

// ── drawing ─────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn txt(frame: &mut Frame, content: impl Into<String>, at: Point, color: Color, size: f32, font: iced::Font, h: alignment::Horizontal, v: alignment::Vertical) {
    frame.fill_text(canvas::Text {
        content: content.into(),
        position: at,
        color,
        size: Pixels(size),
        font,
        horizontal_alignment: h,
        vertical_alignment: v,
        ..canvas::Text::default()
    });
}

/// A rounded rectangle from four bezier corners. (`Path::rounded_rectangle`
/// lost its right edge on some cards in the software renderer.)
fn rounded(rect: Rectangle, radius: f32) -> Path {
    let r = radius.min(rect.width / 2.0).min(rect.height / 2.0).max(0.0);
    let k = r * 0.5523;
    let (x0, y0, x1, y1) = (rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);
    Path::new(|b| {
        b.move_to(Point::new(x0 + r, y0));
        b.line_to(Point::new(x1 - r, y0));
        b.bezier_curve_to(Point::new(x1 - r + k, y0), Point::new(x1, y0 + r - k), Point::new(x1, y0 + r));
        b.line_to(Point::new(x1, y1 - r));
        b.bezier_curve_to(Point::new(x1, y1 - r + k), Point::new(x1 - r + k, y1), Point::new(x1 - r, y1));
        b.line_to(Point::new(x0 + r, y1));
        b.bezier_curve_to(Point::new(x0 + r - k, y1), Point::new(x0, y1 - r + k), Point::new(x0, y1 - r));
        b.line_to(Point::new(x0, y0 + r));
        b.bezier_curve_to(Point::new(x0, y0 + r - k), Point::new(x0 + r - k, y0), Point::new(x0 + r, y0));
        b.close();
    })
}

/// Where the segment from `inside` (a point inside `rect`) toward `target`
/// leaves `rect`.
fn exit_point(rect: Rectangle, inside: Point, target: Point) -> Point {
    let (dx, dy) = (target.x - inside.x, target.y - inside.y);
    let tx = if dx.abs() < 1e-3 { f32::INFINITY } else { ((if dx > 0.0 { rect.x + rect.width } else { rect.x }) - inside.x) / dx };
    let ty = if dy.abs() < 1e-3 { f32::INFINITY } else { ((if dy > 0.0 { rect.y + rect.height } else { rect.y }) - inside.y) / dy };
    let t = tx.min(ty).min(1.0);
    Point::new(inside.x + dx * t, inside.y + dy * t)
}

fn toward(from: Point, to: Point, dist: f32) -> Point {
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    let len = (dx * dx + dy * dy).sqrt().max(1e-3);
    Point::new(to.x - dx / len * dist, to.y - dy / len * dist)
}

fn lerp(a: Point, b: Point, t: f32) -> Point {
    Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

/// A point `t` (0..1) of the way along the polyline.
fn along(points: &[Point], t: f32) -> Point {
    let segs = points.len().saturating_sub(1).max(1) as f32;
    let f = (t.clamp(0.0, 1.0) * segs).min(segs - 1e-3);
    let i = f.floor() as usize;
    lerp(points[i], points[(i + 1).min(points.len() - 1)], f - i as f32)
}

/// A ray from a card's edge to the hub's rim, straight and short.
fn ray(card: Rectangle, hub: Point) -> (Point, Point) {
    let center = Point::new(card.x + card.width / 2.0, card.y + card.height / 2.0);
    let from = exit_point(card, center, hub);
    (from, toward(from, hub, HUB_R + 2.0))
}

fn zone_anchor(p: &PlacedZone, hub: Point) -> Point {
    let center = Point::new(p.rect.x + p.rect.width / 2.0, p.rect.y + p.rect.height / 2.0);
    exit_point(p.rect, center, hub)
}

/// Everything that holds still between snapshots; cached by the canvas.
fn draw_static(frame: &mut Frame, s: &Snapshot, placed: &Placed) {
    let st = SwarmState::default();
    let zones: Vec<&Zone> = ordered_zones(s).collect();
    let anchors: std::collections::HashMap<&str, Point> =
        zones.iter().zip(&placed.zones).map(|(z, p)| (z.id.as_str(), zone_anchor(p, placed.hub))).collect();
    let hub = placed.hub;

    for (z, p) in zones.iter().zip(&placed.zones) {
        draw_panel(frame, p, zone_color(z), alpha(zone_color(z), 0.3));
    }

    // Threads with traffic in the last day, drawn through the hub; the ones
    // talking right now are stronger.
    for t in s.threads.iter().filter(|t| s.generated_at - t.last_at < DAY_MS) {
        let (Some(&a), Some(&b)) = (anchors.get(t.a_id.as_str()), anchors.get(t.b_id.as_str())) else { continue };
        let w = 1.0 + (t.a_to_b + t.b_to_a).min(40) as f32 / 14.0;
        let stroke = Stroke::default().with_color(alpha(tokens::RED, if t.talking { 0.7 } else { 0.3 })).with_width(w);
        frame.stroke(&Path::line(a, toward(a, hub, HUB_R + 2.0)), stroke);
        frame.stroke(&Path::line(b, toward(b, hub, HUB_R + 2.0)), stroke);
    }

    // Cards that need attention keep a faint solid ray; working ones get dots
    // in the layer beneath this one, idle ones none.
    for (z, p) in zones.iter().zip(&placed.zones) {
        for (card, r) in live_cards(z, p) {
            let color = match card.state {
                CardState::NeedsYou => alpha(tokens::AMBER, 0.4),
                CardState::Issue => alpha(tokens::RED, 0.35),
                _ => continue,
            };
            let (from, to) = ray(r, hub);
            frame.stroke(&Path::line(from, to), Stroke::default().with_color(color).with_width(1.0));
        }
    }

    draw_hub(frame, s, hub, &st);
    for (z, p) in zones.iter().zip(&placed.zones) {
        draw_zone(frame, z, p);
    }
}

/// The zone's flat raised panel, a thin accent bar along its top, and a
/// border (tinted with the zone colour, or red while a message arrives).
fn panel_rect(p: &PlacedZone) -> Rectangle {
    Rectangle::new(Point::new(p.rect.x - 8.0, p.rect.y - 6.0), Size::new(p.rect.width + 16.0, p.rect.height + 12.0))
}

fn draw_panel(frame: &mut Frame, p: &PlacedZone, accent: Color, border: Color) {
    let r = panel_rect(p);
    frame.fill(&rounded(r, 10.0), tokens::PANEL2);
    frame.stroke(&rounded(r, 10.0), Stroke::default().with_color(border).with_width(1.0));
    frame.fill(&rounded(Rectangle::new(Point::new(r.x + 14.0, r.y), Size::new(r.width - 28.0, 2.5)), 1.25), alpha(accent, 0.85));
}

/// Points `spacing` apart along a segment, starting `offset` in.
fn dots_along(from: Point, to: Point, spacing: f32, offset: f32) -> Vec<Point> {
    let len = ((to.x - from.x).powi(2) + (to.y - from.y).powi(2)).sqrt();
    let mut out = Vec::new();
    let mut at = offset.rem_euclid(spacing);
    while at < len {
        out.push(lerp(from, to, at / len));
        at += spacing;
    }
    out
}

/// Beneath the static layer: the marching dots on live
/// rays (cards are opaque, so the dots vanish behind them).
fn draw_under(frame: &mut Frame, s: &Snapshot, placed: &Placed, st: &SwarmState) {
    #[cfg(test)]
    if ANIMATION_OFF.get() {
        return;
    }
    let march = st.phase * 22.0;
    for (z, p) in ordered_zones(s).zip(&placed.zones) {
        let c = zone_color(z);
        for (card, r) in live_cards(z, p) {
            if matches!(card.state, CardState::Working | CardState::Review) {
                let (from, to) = ray(r, placed.hub);
                for d in dots_along(from, to, 12.0, march) {
                    frame.fill(&Path::circle(d, 1.5), alpha(c, 0.8));
                }
            }
        }
    }
}

/// Above the static layer: progress slivers, the hub pulse and message effects.
fn draw_over(frame: &mut Frame, s: &Snapshot, placed: &Placed, st: &SwarmState) {
    #[cfg(test)]
    if ANIMATION_OFF.get() {
        return;
    }
    let zones: Vec<&Zone> = ordered_zones(s).collect();
    let anchors: std::collections::HashMap<&str, Point> =
        zones.iter().zip(&placed.zones).map(|(z, p)| (z.id.as_str(), zone_anchor(p, placed.hub))).collect();
    for (z, p) in zones.iter().zip(&placed.zones) {
        let hot = st.effects.iter().any(|e| {
            matches!(&e.kind, EffectKind::Message { to_zone, .. } if *to_zone == z.id) && st.phase - e.born < BUBBLE_SECS
        });
        if hot {
            frame.stroke(&rounded(panel_rect(p), 10.0), Stroke::default().with_color(alpha(tokens::RED, 0.9)).with_width(1.5));
            let strip = Rectangle::new(Point::new(p.rect.x, p.rect.y - 2.0), Size::new(p.rect.width, 20.0 + TITLE_LINE_H * (p.title.len() as f32 - 1.0)));
            frame.fill(&Path::rectangle(strip.position(), strip.size()), tokens::PANEL2);
            draw_zone_title(frame, p, tokens::RED);
        }
        for (card, r) in live_cards(z, p) {
            if card.progress.is_none() && matches!(card.state, CardState::Working | CardState::Review) {
                draw_sliver(frame, r, zone_color(z), st.phase);
            }
        }
    }
    draw_hub_pulse(frame, st, placed.hub);
    draw_effects(frame, s, st, &anchors, placed.hub, &zones, placed);
}

fn draw_hub_pulse(frame: &mut Frame, st: &SwarmState, hub: Point) {
    let pulse = st
        .effects
        .iter()
        .filter(|e| matches!(e.kind, EffectKind::Landing { .. }))
        .map(|e| st.phase - e.born - LANDING_DOT_SECS)
        .filter(|t| (0.0..1.0).contains(t))
        .fold(0.0_f32, |a, t| a.max(1.0 - t));
    if pulse > 0.0 {
        frame.stroke(&Path::circle(hub, HUB_R + 9.0 + pulse * 12.0), Stroke::default().with_color(alpha(tokens::GREEN, 0.1 + pulse * 0.3)).with_width(2.0));
    }
}

fn draw_sliver(frame: &mut Frame, r: Rectangle, zc: Color, phase: f32) {
    let track = card_track(r);
    let sliver = track.width * 0.25;
    let x = track.x - sliver + (track.width + sliver) * (phase * 0.45).fract();
    let (x0, x1) = (x.max(track.x), (x + sliver).min(track.x + track.width));
    if x1 > x0 {
        frame.fill(&Path::rectangle(Point::new(x0, track.y), Size::new(x1 - x0, 4.0)), alpha(zc, 0.8));
    }
}

fn card_track(r: Rectangle) -> Rectangle {
    Rectangle::new(Point::new(r.x + 1.0, r.y + r.height - 6.0), Size::new(r.width - 2.0, 4.0))
}

fn draw_tooltip(frame: &mut Frame, at: Point, name: &str) {
    let lines = wrap_lines(name, 58, 8);
    let widest = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0) as f32;
    let (w, h) = ((widest * 6.6 + 16.0).min(420.0), 10.0 + lines.len() as f32 * 15.0);
    let x = (at.x + 12.0).min(frame.width() - w - 4.0).max(4.0);
    let r = Rectangle::new(Point::new(x, (at.y + 16.0).min(frame.height() - h - 4.0)), Size::new(w, h));
    frame.fill(&rounded(r, 5.0), tokens::DRAWER_SURFACE);
    frame.stroke(&rounded(r, 5.0), Stroke::default().with_color(tokens::DRAWER_BORDER).with_width(1.0));
    for (i, l) in lines.into_iter().enumerate() {
        txt(frame, l, Point::new(r.x + 8.0, r.y + 13.0 + i as f32 * 15.0), tokens::TEXT, 11.0, MONO, alignment::Horizontal::Left, alignment::Vertical::Center);
    }
}

fn draw_hub(frame: &mut Frame, s: &Snapshot, hub: Point, _st: &SwarmState) {
    frame.fill(&Path::circle(hub, HUB_R + 9.0), alpha(tokens::GREEN, 0.08));
    frame.fill(&Path::circle(hub, HUB_R), tokens::PANEL);
    frame.stroke(&Path::circle(hub, HUB_R), Stroke::default().with_color(alpha(tokens::GREEN, 0.6)).with_width(1.0));
    frame.fill(&Path::circle(hub, 43.0), mix(tokens::PANEL2, tokens::GREEN, 0.14));
    frame.stroke(&Path::circle(hub, 43.0), Stroke::default().with_color(alpha(tokens::GREEN, 0.55)).with_width(1.0));
    txt(frame, "DONE", hub, tokens::GREEN, 12.0, MONO_MEDIUM, alignment::Horizontal::Center, alignment::Vertical::Center);

    if let Some(l) = &s.hub.latest {
        let label = format!("{} · {}", clip(&l.text, 44), age((s.generated_at - l.at).max(0)));
        let w = label.chars().count() as f32 * 6.6 + 20.0;
        let r = Rectangle::new(Point::new(hub.x - w / 2.0, hub.y + HUB_R + 22.0), Size::new(w, 22.0));
        frame.fill(&rounded(r, 11.0), tokens::PANEL);
        frame.stroke(&rounded(r, 11.0), Stroke::default().with_color(alpha(tokens::GREEN, 0.5)).with_width(1.0));
        txt(frame, label, Point::new(hub.x, r.y + 11.0), tokens::GREEN, 11.0, MONO, alignment::Horizontal::Center, alignment::Vertical::Center);
    } else {
        txt(frame, "nothing landed yet", Point::new(hub.x, hub.y + HUB_R + 33.0), tokens::DIM2, 11.0, MONO, alignment::Horizontal::Center, alignment::Vertical::Center);
    }
}

fn draw_zone_title(frame: &mut Frame, p: &PlacedZone, color: Color) {
    let cx = p.rect.x + p.rect.width / 2.0;
    for (i, line) in p.title.iter().enumerate() {
        txt(frame, line.clone(), Point::new(cx, p.rect.y + 8.0 + i as f32 * TITLE_LINE_H), color, 11.0, SANS_BOLD, alignment::Horizontal::Center, alignment::Vertical::Center);
    }
}

fn draw_zone(frame: &mut Frame, z: &Zone, p: &PlacedZone) {
    let cx = p.rect.x + p.rect.width / 2.0;
    draw_zone_title(frame, p, zone_color(z));

    let sub_chars = ((p.rect.width - 16.0) / 6.6) as usize;
    let (base, thread) = subtitle(z);
    let mut y = p.rect.y + 25.0 + TITLE_LINE_H * (p.title.len() as f32 - 1.0);
    let two_lines = base.is_some() && thread.is_some();
    match (base, thread) {
        (Some(b), Some(th)) if b.chars().count() + th.chars().count() + 3 <= sub_chars => {
            let total = b.chars().count() + 3 + th.chars().count();
            let left = cx - total as f32 * 6.6 / 2.0;
            txt(frame, format!("{b} · "), Point::new(left, y + 1.0), tokens::DIM, 11.0, MONO, alignment::Horizontal::Left, alignment::Vertical::Center);
            txt(frame, th, Point::new(left + (b.chars().count() + 3) as f32 * 6.6, y + 1.0), tokens::RED, 11.0, MONO, alignment::Horizontal::Left, alignment::Vertical::Center);
        }
        (b, th) => {
            if let Some(b) = b {
                txt(frame, clip_words(&b, sub_chars), Point::new(cx, y), tokens::DIM, 11.0, MONO, alignment::Horizontal::Center, alignment::Vertical::Center);
                y += 15.0;
            }
            if let Some(th) = th {
                txt(frame, clip_thread(&th, sub_chars), Point::new(cx, y), tokens::RED, 11.0, MONO, alignment::Horizontal::Center, alignment::Vertical::Center);
            }
        }
    }
    let _ = two_lines;

    for (card, r) in live_cards(z, p) {
        draw_card(frame, z, card, r);
    }

    if let Some(strip) = p.strip {
        let names: Vec<String> = z
            .workers
            .iter()
            .filter_map(|w| w.stale_ms.map(|ms| format!("{} {}", w.display_name, short_age(ms))))
            .collect();
        let line = format!("{} stale · {}", p.stale, names.join(", "));
        frame.fill(&rounded(strip, 6.0), alpha(tokens::PANEL, 0.7));
        txt(frame, clip(&line, ((strip.width - 16.0) / 6.4) as usize), Point::new(strip.x + 8.0, strip.y + strip.height / 2.0), tokens::DIM2, 10.5, MONO, alignment::Horizontal::Left, alignment::Vertical::Center);
    }
}

fn draw_card(frame: &mut Frame, z: &Zone, card: &Card, r: Rectangle) {
    let zc = zone_color(z);
    let (border_c, status_c, dot_c) = match card.state {
        CardState::NeedsYou => (tokens::AMBER, tokens::AMBER, tokens::AMBER),
        CardState::Issue => (tokens::RED, tokens::RED, tokens::RED),
        CardState::Review => (tokens::VIOLET, tokens::TEXT, tokens::VIOLET),
        CardState::Working => (tokens::BORDER, tokens::TEXT, tokens::GREEN),
        CardState::Idle => (tokens::BORDER, tokens::DIM, tokens::DIM),
    };
    frame.fill(&rounded(r, 8.0), tokens::PANEL);
    frame.stroke(&rounded(r, 8.0), Stroke::default().with_color(border_c).with_width(1.0));

    let name_chars = ((r.width - 36.0) / 7.4) as usize;
    frame.fill(&Path::circle(Point::new(r.x + 14.0, r.y + 14.0), 4.0), alpha(zc, 0.7));
    let name = match &card.worker_type {
        Some(t) => format!("{} · {}", clip(&card.display_name, name_chars.saturating_sub(t.chars().count() + 3)), t.to_lowercase()),
        None => clip(&card.display_name, name_chars),
    };
    txt(frame, name, Point::new(r.x + 24.0, r.y + 14.0), tokens::TEXT, 12.5, MONO_MEDIUM, alignment::Horizontal::Left, alignment::Vertical::Center);

    let line_chars = ((r.width - 32.0) / 6.4) as usize;
    frame.fill(&Path::circle(Point::new(r.x + 14.0, r.y + 33.0), 3.0), dot_c);
    for (i, l) in wrap_two(&card.status_line, line_chars).into_iter().enumerate() {
        txt(frame, l, Point::new(r.x + 24.0, r.y + 33.0 + i as f32 * 15.0), status_c, 12.0, SANS, alignment::Horizontal::Left, alignment::Vertical::Center);
    }

    // Full card width, inside the border, so it reads at a glance.
    let track = card_track(r);
    frame.fill(&Path::rectangle(track.position(), track.size()), mix(tokens::PANEL2, tokens::TEXT, 0.12));
    if let Some(f) = card.progress {
        let color = if card.progress_kind == Some(ProgressKind::Steps) { zc } else { alpha(zc, 0.8) };
        frame.fill(&Path::rectangle(track.position(), Size::new(track.width * f.clamp(0.0, 1.0), 4.0)), color);
    }
}

fn draw_effects(
    frame: &mut Frame,
    s: &Snapshot,
    st: &SwarmState,
    anchors: &std::collections::HashMap<&str, Point>,
    hub: Point,
    _zones: &[&Zone],
    _placed: &Placed,
) {
    for e in &st.effects {
        let dt = st.phase - e.born;
        match &e.kind {
            EffectKind::Landing { zone } if dt < LANDING_DOT_SECS => {
                let from = zone.as_deref().and_then(|z| anchors.get(z)).copied().unwrap_or(hub);
                let p = lerp(from, hub, (dt / LANDING_DOT_SECS).powf(0.8));
                frame.fill(&Path::circle(p, 5.0), tokens::GREEN);
                frame.fill(&Path::circle(p, 9.0), alpha(tokens::GREEN, 0.25));
            }
            EffectKind::Message { from_zone, to_zone, from, to, text } => {
                let (Some(&a), Some(&b)) = (anchors.get(from_zone.as_str()), anchors.get(to_zone.as_str())) else { continue };
                if dt < MESSAGE_DOT_SECS {
                    let p = along(&[a, hub, b], dt / MESSAGE_DOT_SECS);
                    frame.fill(&Path::circle(p, 5.0), tokens::RED);
                    frame.fill(&Path::circle(p, 9.0), alpha(tokens::RED, 0.25));
                }
                if (MESSAGE_DOT_SECS * 0.8..BUBBLE_SECS).contains(&dt) {
                    // The hub's surroundings are the one area with no text under
                    // it, so the bubble sits above the hub, leaning toward the receiver.
                    let w = 260.0_f32;
                    let lines = wrap_two(text, (w / 6.4) as usize - 2);
                    let h = 26.0 + lines.len() as f32 * 15.0;
                    let lean = ((b.x - hub.x) / 6.0).clamp(-60.0, 60.0);
                    let x = (hub.x - w / 2.0 + lean).clamp(4.0, (frame.width() - w - 4.0).max(4.0));
                    let y = (hub.y - HUB_R - h - 14.0).max(4.0);
                    let r = Rectangle::new(Point::new(x, y), Size::new(w, h));
                    let fade = ((BUBBLE_SECS - dt) / 0.6).clamp(0.0, 1.0);
                    frame.fill(&rounded(r, 10.0), alpha(tokens::PANEL, fade));
                    frame.stroke(&rounded(r, 10.0), Stroke::default().with_color(alpha(tokens::RED, fade)).with_width(1.0));
                    txt(frame, format!("{} → {}", clip(from, 14), clip(to, 14)), Point::new(x + 10.0, y + 11.0), alpha(tokens::RED, fade), 10.5, MONO, alignment::Horizontal::Left, alignment::Vertical::Center);
                    for (i, l) in lines.into_iter().enumerate() {
                        txt(frame, l, Point::new(x + 10.0, y + 26.0 + i as f32 * 15.0), alpha(tokens::TEXT, fade), 12.0, SANS, alignment::Horizontal::Left, alignment::Vertical::Center);
                    }
                }
            }
            _ => {}
        }
    }
    let _ = s;
}

// ── canvas program ──────────────────────────────────────────────────────────

pub struct SwarmCanvas<'a> {
    pub state: &'a SwarmState,
}

#[derive(Debug, Clone, PartialEq)]
enum Click {
    Session(String),
    Thread(String, String),
}

#[derive(Default)]
pub struct Hover {
    /// The static layer, rebuilt only when `version`, `scroll` or the size change.
    cache:  canvas::Cache,
    seen:   std::cell::Cell<(u64, u32)>,
    /// Cursor position in the viewport and the full name under it.
    tip:    Option<(Point, String)>,
    /// What a click here does.
    target: Option<Click>,
    scroll: f32,
}

/// Pixels per wheel line.
const WHEEL_LINE_PX: f32 = 48.0;

impl SwarmCanvas<'_> {
    fn content_height(&self, width: f32) -> f32 {
        self.state.snapshot.as_ref().map_or(0.0, |s| place(s, width).height)
    }

    fn max_scroll(&self, bounds: Rectangle) -> f32 {
        (self.content_height(bounds.width) - bounds.height).max(0.0)
    }

    /// What is under `at` (content coordinates): the full name and the
    /// session a click opens, for a zone's header or one of its cards.
    fn hit_at(&self, width: f32, at: Point) -> Option<(String, Click)> {
        let s = self.state.snapshot.as_ref()?;
        let placed = place(s, width);
        for (z, p) in ordered_zones(s).zip(&placed.zones) {
            let head = Rectangle::new(p.rect.position(), Size::new(p.rect.width, p.head.min(p.rect.height)));
            for (c, r) in live_cards(z, p) {
                if r.contains(at) {
                    return Some((c.name.clone(), Click::Session(c.id.clone())));
                }
            }
            if head.contains(at) {
                let thread_line = Rectangle::new(
                    Point::new(p.rect.x, p.rect.y + TITLE_LINE_H * (p.title.len() as f32 - 1.0) + if subtitle(z).0.is_some() { 32.0 } else { 17.0 }),
                    Size::new(p.rect.width, 16.0),
                );
                if let Some(t) = z.threads.first().filter(|_| thread_line.contains(at)) {
                    return Some((format!("{} ↔ {}", z.name, t.other_display_name), Click::Thread(z.id.clone(), t.other_id.clone())));
                }
                return Some((z.name.clone(), Click::Session(z.id.clone())));
            }
        }
        None
    }
}

impl canvas::Program<Message> for SwarmCanvas<'_> {
    type State = Hover;

    fn draw(&self, hover: &Hover, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, _cursor: mouse::Cursor) -> Vec<Geometry> {
        let mut geometry = Vec::new();
        let mut under = Frame::new(renderer, bounds.size());
        let mut frame = Frame::new(renderer, bounds.size());
        if let Some(s) = &self.state.snapshot {
            let placed = place(s, bounds.width);
            let scroll = hover.scroll.clamp(0.0, (placed.height - bounds.height).max(0.0));
            let key = (self.state.version, scroll.to_bits());
            if hover.seen.get() != key {
                hover.cache.clear();
                hover.seen.set(key);
            }
            under.with_save(|f| {
                f.translate(Vector::new(0.0, -scroll));
                draw_under(f, s, &placed, self.state);
            });
            geometry.push(under.into_geometry());
            geometry.push(hover.cache.draw(renderer, bounds.size(), |f| {
                f.translate(Vector::new(0.0, -scroll));
                draw_static(f, s, &placed);
            }));
            frame.with_save(|f| {
                f.translate(Vector::new(0.0, -scroll));
                draw_over(f, s, &placed, self.state);
            });
            if placed.height > bounds.height {
                let track = bounds.height - 8.0;
                let thumb = (track * bounds.height / placed.height).max(24.0);
                let y = 4.0 + (track - thumb) * scroll / (placed.height - bounds.height);
                frame.fill(&rounded(Rectangle::new(Point::new(bounds.width - 3.0, y), Size::new(2.0, thumb)), 1.0), alpha(tokens::DIM, 0.35));
            }
            if let Some((at, name)) = &hover.tip {
                draw_tooltip(&mut frame, *at, name);
            }
        }
        geometry.push(frame.into_geometry());
        geometry
    }

    fn update(&self, hover: &mut Hover, event: canvas::Event, bounds: Rectangle, cursor: mouse::Cursor) -> (canvas::event::Status, Option<Message>) {
        let canvas::Event::Mouse(m) = event else { return (canvas::event::Status::Ignored, None) };
        let mut changed = false;
        match m {
            mouse::Event::WheelScrolled { delta } if cursor.is_over(bounds) => {
                let dy = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => y * WHEEL_LINE_PX,
                    mouse::ScrollDelta::Pixels { y, .. } => y,
                };
                let next = (hover.scroll - dy).clamp(0.0, self.max_scroll(bounds));
                changed = (next - hover.scroll).abs() > f32::EPSILON;
                hover.scroll = next;
            }
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                if let Some(click) = hover.target.clone().filter(|_| cursor.is_over(bounds)) {
                    let msg = match click {
                        Click::Session(id) => Message::SwarmOpenSession(id),
                        Click::Thread(a, b) => Message::SwarmOpenThread { a, b },
                    };
                    return (canvas::event::Status::Captured, Some(msg));
                }
                return (canvas::event::Status::Ignored, None);
            }
            mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft => {}
            _ => return (canvas::event::Status::Ignored, None),
        }
        hover.scroll = hover.scroll.min(self.max_scroll(bounds));
        let hit = cursor.position_in(bounds).and_then(|at| self.hit_at(bounds.width, Point::new(at.x, at.y + hover.scroll)).map(|h| (at, h)));
        let next = hit.as_ref().map(|(at, (name, _))| (*at, name.clone()));
        hover.target = hit.map(|(_, (_, id))| id);
        if next != hover.tip {
            hover.tip = next;
            changed = true;
        }
        if changed { (canvas::event::Status::Captured, None) } else { (canvas::event::Status::Ignored, None) }
    }

    fn mouse_interaction(&self, hover: &Hover, _bounds: Rectangle, _cursor: mouse::Cursor) -> mouse::Interaction {
        if hover.target.is_some() { mouse::Interaction::Pointer } else { mouse::Interaction::default() }
    }
}

// ── view ────────────────────────────────────────────────────────────────────

fn stat<'a>(value: u32, label: &'a str, color: Color) -> Element<'a, Message> {
    column![
        text(value.to_string()).size(20).font(SANS_SEMIBOLD).color(if value > 0 { color } else { tokens::TEXT }),
        text(label).size(12).font(SANS).color(tokens::DIM),
    ]
    .spacing(0)
    .into()
}

/// "Just in" banner: the latest landing, tinted from the theme's own green.
fn just_in<'a>(snap: &'a Snapshot) -> Option<Element<'a, Message>> {
    let l = snap.hub.latest.as_ref()?;
    let fresh = snap.generated_at - l.at < 3_600_000;
    fresh.then(|| {
        container(
            row![
                text("●").size(10).color(tokens::GREEN),
                text("Just in").size(12.5).font(SANS_BOLD).color(tokens::GREEN),
                text(l.text.clone()).size(12.5).font(SANS).color(tokens::TEXT),
                Space::new(Length::Fill, 0),
                text(age(snap.generated_at - l.at)).size(11.5).font(SANS).color(tokens::DIM),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        )
        .padding([7, 20])
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(mix(tokens::PANEL, tokens::GREEN, 0.12))),
            border: Border { color: mix(tokens::BORDER, tokens::GREEN, 0.45), width: 1.0, radius: 0.0.into() },
            ..Default::default()
        })
        .into()
    })
}

pub fn swarm_view(app: &App) -> Element<'_, Message> {
    let st = &app.swarm;
    let Some(snap) = &st.snapshot else {
        return container(text("Loading the swarm…").size(13).font(SANS).color(tokens::DIM))
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();
    };
    let h = &snap.header;
    let header = row![
        stat(h.in_progress, "in progress", tokens::TEAL),
        stat(snap.threads.iter().filter(|t| snap.generated_at - t.last_at < DAY_MS).count() as u32, "threads today", tokens::RED),
        stat(h.need_decision, "need a decision", tokens::AMBER),
        stat(h.issues, "issues", tokens::RED),
        stat(h.completed_today, "completed today", tokens::GREEN),
    ]
    .spacing(40)
    .align_y(Alignment::End)
    .padding([10, 20]);

    let map = canvas::Canvas::new(SwarmCanvas { state: st }).width(Length::Fill).height(Length::Fill);

    // Fixed slots: the map canvas keeps its position in the widget tree (and so
    // its scroll offset) whether or not a banner or note is showing.
    let banner: Element<Message> = just_in(snap).unwrap_or_else(|| Space::new(0, 0).into());
    let note: Element<Message> = match &st.note {
        Some(n) => container(text(n.clone()).size(12.5).font(SANS).color(tokens::AMBER))
            .padding([6, 20])
            .width(Length::Fill)
            .style(|_| container::Style { background: Some(Background::Color(mix(tokens::PANEL, tokens::AMBER, 0.1))), ..Default::default() })
            .into(),
        None => Space::new(0, 0).into(),
    };
    let col = column![banner, note].width(Length::Fill).height(Length::Fill);
    let left = column![header, container(map).padding([0, 12]).width(Length::Fill).height(Length::Fill)].width(Length::Fill).height(Length::Fill);
    col.push(row![left, super::swarm_rail::rail(app)].height(Length::Fill)).into()
}

// Lets a test render a frame without the animated layers, to prove the
// rest is pixel-stable.
#[cfg(test)]
thread_local! {
    pub static ANIMATION_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use ninox_core::swarm::{Header, Hub, Rail};

    fn card(id: &str) -> Card {
        Card {
            id: id.into(),
            name: id.into(),
            display_name: id.into(),
            worker_type: None,
            state: CardState::Working,
            status_line: "step 1/2 · do it".into(),
            step: None,
            progress: None,
            progress_kind: None,
            stale_ms: None,
        }
    }

    fn zone(id: &str, workers: usize, ring: bool, span: u8) -> Zone {
        Zone {
            id: id.into(),
            name: id.into(),
            display_name: id.into(),
            color: 0,
            coordinator: false,
            group: None,
            slot: 0,
            span,
            ring,
            plan_step: None,
            percent: None,
            percent_kind: None,
            workers: (0..workers).map(|i| card(&format!("{id}-{i}"))).collect(),
            threads: vec![],
        }
    }

    fn snap(zones: Vec<Zone>) -> Snapshot {
        Snapshot {
            generated_at: 0,
            header: Header { in_progress: 0, threads_talking: 0, need_decision: 0, issues: 0, completed_today: 0 },
            hub: Hub { latest: None },
            band: vec![],
            zones,
            threads: vec![],
            hub_messages: vec![],
            rail: Rail::default(),
        }
    }

    fn six() -> Snapshot {
        snap(vec![
            zone("a", 3, true, 1),
            zone("b", 5, true, 2),
            zone("c", 2, true, 1),
            zone("d", 5, false, 3),
            zone("e", 3, false, 2),
            zone("f", 2, false, 1),
        ])
    }

    #[test]
    fn wrap_two_breaks_at_words_and_ends_with_an_ellipsis() {
        assert_eq!(wrap_two("short", 20), ["short"]);
        assert_eq!(wrap_two("Waiting for your approval: kubectl apply", 24), ["Waiting for your", "approval: kubectl apply"]);
        let l = wrap_two("one two three four five six seven eight nine ten eleven twelve", 16);
        assert_eq!(l.len(), 2);
        assert!(l[1].ends_with('…') && l[1].chars().count() <= 16, "{l:?}");
        assert!(wrap_two("", 10).is_empty());
        assert!(wrap_two(&"x".repeat(60), 10).iter().all(|l| l.chars().count() <= 10));
    }

    #[test]
    fn cards_sit_inside_their_zone_and_never_overlap() {
        let placed = place(&six(), 1280.0);
        assert_eq!(placed.zones.len(), 6);
        for z in &placed.zones {
            for (i, c) in z.cards.iter().enumerate() {
                assert!(c.x >= z.rect.x - 0.01 && c.x + c.width <= z.rect.x + z.rect.width + 0.01, "{c:?} in {:?}", z.rect);
                assert!(c.y + c.height <= z.rect.y + z.rect.height + 0.01);
                for d in &z.cards[i + 1..] {
                    assert!(c.intersection(d).is_none(), "{c:?} overlaps {d:?}");
                }
            }
        }
        for (i, a) in placed.zones.iter().enumerate() {
            for b in &placed.zones[i + 1..] {
                assert!(a.rect.intersection(&b.rect).is_none(), "{:?} overlaps {:?}", a.rect, b.rect);
            }
        }
    }

    #[test]
    fn the_hub_sits_between_the_two_columns_and_clear_of_every_card() {
        let placed = place(&six(), 1500.0);
        for z in &placed.zones {
            assert!(z.rect.x + z.rect.width < placed.hub.x - HUB_R || z.rect.x > placed.hub.x + HUB_R, "{:?}", z.rect);
        }
    }

    #[test]
    fn cards_have_a_fixed_width_and_zones_hug_their_cards() {
        let placed = place(&six(), 1500.0);
        for z in &placed.zones {
            assert!(z.cards.iter().all(|c| (c.width - CARD_W).abs() < 0.01));
            let cols = z.cards.len().clamp(1, 3);
            assert!(z.rect.width <= cols as f32 * (CARD_W + CARD_GAP), "{:?}", z.rect);
        }
    }

    #[test]
    fn stale_workers_fold_into_a_strip_and_empty_zones_collapse() {
        let mut busy = zone("a", 3, true, 1);
        busy.workers[1].stale_ms = Some(2 * 86_400_000);
        busy.workers[2].stale_ms = Some(5 * 86_400_000);
        let mut quiet = zone("b", 2, true, 1);
        for w in &mut quiet.workers {
            w.stale_ms = Some(3 * 86_400_000);
        }
        let placed = place(&snap(vec![busy, quiet]), 1500.0);
        assert_eq!(placed.zones[0].cards.len(), 1);
        assert_eq!(placed.zones[0].stale, 2);
        assert!(placed.zones[0].strip.is_some());
        assert!(placed.zones[1].cards.is_empty() && placed.zones[1].strip.is_none());
        assert!(placed.zones[1].rect.height <= 34.0);
    }

    #[test]
    fn narrow_windows_stack_the_zones_under_the_hub() {
        let placed = place(&six(), 560.0);
        for z in &placed.zones {
            assert!(z.rect.y > placed.hub.y + HUB_R);
            assert!(z.rect.x + z.rect.width <= 560.0 - PAD + 0.01);
        }
    }

    #[test]
    fn a_ray_runs_from_the_card_edge_to_the_hub_rim() {
        let card = Rectangle::new(Point::new(100.0, 100.0), Size::new(220.0, 66.0));
        let hub = Point::new(700.0, 130.0);
        let (from, to) = ray(card, hub);
        assert!((from.x - 320.0).abs() < 0.5, "{from:?}");
        let rim = ((to.x - hub.x).powi(2) + (to.y - hub.y).powi(2)).sqrt();
        assert!((rim - (HUB_R + 2.0)).abs() < 0.5);
    }

    #[test]
    fn long_zone_titles_wrap_at_word_boundaries_and_tooltips_never_truncate() {
        let name = "All production offline inference services managed by Widgets";
        let mut z = zone("a", 1, true, 1);
        z.name = name.into();
        let lines = title_lines(&z, 220.0, 0);
        assert!(lines.len() <= 2 && lines.iter().all(|l| l.chars().count() <= 26), "{lines:?}");
        assert!(lines[0].split(' ').all(|w| name.to_uppercase().split(' ').any(|n| n == w)), "no mid-word cut on line one: {lines:?}");
        let tip = wrap_lines("[2026-Q4-LO4-P1/P2] All production offline inference services managed by Widgets and the rest of the team", 58, 8);
        assert!(tip.len() >= 2 && !tip.last().unwrap().ends_with('…'), "{tip:?}");
        assert!(tip.concat().replace(' ', "").contains("theteam"));
    }

    #[test]
    fn an_empty_zone_keeps_room_for_a_two_line_title_and_its_subtitle() {
        let mut z = zone("a", 1, true, 1);
        z.name = "All production offline inference services managed by Widgets and friends of the team".into();
        z.plan_step = Some("step 2/6".into());
        z.workers[0].stale_ms = Some(3 * 86_400_000);
        let placed = place(&snap(vec![z]), 560.0);
        let p = &placed.zones[0];
        assert!(p.cards.is_empty() && p.title.len() == 2);
        assert!(p.rect.height >= p.head, "{} < {}", p.rect.height, p.head);
    }

    #[test]
    fn a_zone_without_a_step_shows_no_subtitle() {
        let z = zone("a", 1, true, 1);
        assert_eq!(subtitle(&z), (None, None));
        let mut z = z;
        z.percent = Some(40);
        z.percent_kind = Some(ProgressKind::Lifecycle);
        assert_eq!(subtitle(&z).0, None, "a lifecycle percentage is not worth a line");
        z.percent_kind = Some(ProgressKind::Steps);
        assert_eq!(subtitle(&z).0.as_deref(), Some("40% of steps"));
    }

    #[test]
    fn placement_is_stable_for_the_same_snapshot() {
        assert_eq!(place(&six(), 1280.0), place(&six(), 1280.0));
    }

    #[test]
    fn effects_appear_only_for_what_is_new_and_expire() {
        let mut st = SwarmState::default();
        let mut s = snap(vec![zone("a", 1, true, 1), zone("b", 1, true, 1)]);
        s.hub.latest = Some(swarm::Landing { session_id: "w".into(), text: "PR merged: w".into(), at: 10 });
        s.hub_messages = vec![HubMessage { a_id: "a".into(), b_id: "b".into(), from_session: "a".into(), to_session: "b".into(), text: "hi".into(), at: 5 }];
        st.absorb(s.clone());
        assert!(st.effects.is_empty(), "the first load animates nothing");
        s.hub.latest = Some(swarm::Landing { session_id: "w2".into(), text: "PR merged: w2".into(), at: 20 });
        s.hub_messages.push(HubMessage { a_id: "a".into(), b_id: "b".into(), from_session: "b".into(), to_session: "a".into(), text: "yo".into(), at: 30 });
        st.absorb(s.clone());
        assert_eq!(st.effects.len(), 2);
        assert!(matches!(&st.effects[1].kind, EffectKind::Message { from_zone, to_zone, .. } if from_zone == "b" && to_zone == "a"));
        st.absorb(s);
        assert_eq!(st.effects.len(), 2, "the same snapshot adds nothing");
        for _ in 0..((EFFECT_KEEP_SECS / FRAME_SECS) as usize + 2) {
            st.tick();
        }
        assert!(st.effects.is_empty());
    }

    #[test]
    fn reduced_motion_spawns_no_effects() {
        let mut st = SwarmState { still: true, ..Default::default() };
        let mut s = snap(vec![zone("a", 1, true, 1), zone("b", 1, true, 1)]);
        st.absorb(s.clone());
        s.hub.latest = Some(swarm::Landing { session_id: "w".into(), text: "PR merged: w".into(), at: 20 });
        st.absorb(s);
        assert!(st.effects.is_empty());
    }

    #[test]
    fn wrap_two_keeps_a_long_word_after_the_first_line() {
        let l = wrap_two("hi supercalifragilisticexpialidocious end", 12);
        assert!(l.len() <= 2 && l.iter().all(|x| x.chars().count() <= 12), "{l:?}");
        assert!(l.iter().any(|x| x.contains("super")), "{l:?}");
    }
}
