//! 공통 위젯: 둥근 카드, 버튼, 스위치, 선택 막대, 알약 모양 표시, 입력칸, 아이콘.

use super::theme::{Palette, bold_font};
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Margin, Painter, Pos2, Rect, Response, Sense, Stroke, StrokeKind,
    Ui, vec2,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

pub fn radius(r: u8) -> CornerRadius {
    CornerRadius::same(r)
}

/// 둥근 카드. 안쪽은 가로를 꽉 채운다.
pub fn card<R>(ui: &mut Ui, p: &Palette, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(radius(16))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add(ui)
        })
        .inner
}

pub fn heading(ui: &mut Ui, p: &Palette, text: &str) {
    ui.label(egui::RichText::new(text).font(bold_font(24.0)).color(p.text));
}

pub fn title(ui: &mut Ui, p: &Palette, text: &str) {
    ui.label(egui::RichText::new(text).font(bold_font(16.0)).color(p.text));
}

pub fn muted(ui: &mut Ui, p: &Palette, text: &str) {
    ui.label(egui::RichText::new(text).size(13.5).color(p.muted));
}

pub fn divider(ui: &mut Ui, p: &Palette) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, p.border);
}

fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

fn focus_ring(ui: &Ui, p: &Palette, rect: Rect, r: u8) {
    ui.painter().rect_stroke(rect.expand(2.0), radius(r + 2), Stroke::new(2.0, p.accent), StrokeKind::Outside);
}

/// 둥근 버튼. 키보드로도 고를 수 있고, 마우스를 올리면 색이 바뀐다.
pub fn button_sized(ui: &mut Ui, p: &Palette, kind: Kind, text: &str, enabled: bool, min: egui::Vec2) -> Response {
    let (fg, base, hover, stroke) = match kind {
        Kind::Primary => (p.on_accent, p.accent, p.accent_hover, Color32::TRANSPARENT),
        Kind::Secondary => (p.text, p.card, p.card_hover, p.border),
        Kind::Danger => (p.danger, p.danger_soft, blend(p.danger_soft, p.danger, 0.18), Color32::TRANSPARENT),
        Kind::Ghost => (p.muted, Color32::TRANSPARENT, p.card_hover, Color32::TRANSPARENT),
    };
    let font = bold_font(15.0);
    // 색은 그릴 때 정한다(PLACEHOLDER가 아니면 galley()에 넘긴 색이 무시된다).
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, Color32::PLACEHOLDER);
    let size = (galley.size() + vec2(36.0, 18.0)).max(min);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let pressed = enabled && resp.is_pointer_button_down_on();
    let h = super::anim::hover(ui.ctx(), resp.id.with("hv"), enabled && resp.hovered());
    let fill = if !enabled {
        if kind == Kind::Primary { blend(p.card, p.accent, 0.35) } else { base }
    } else if pressed {
        blend(hover, Color32::BLACK, 0.12)
    } else {
        base.lerp_to_gamma(hover, h)
    };
    let rect = if pressed { rect.shrink(1.5) } else { rect };
    let painter = ui.painter();
    painter.rect_filled(rect, radius(11), fill);
    if stroke != Color32::TRANSPARENT {
        painter.rect_stroke(rect, radius(11), Stroke::new(1.0, stroke), StrokeKind::Inside);
    }
    let text_color = if enabled { fg } else { blend(fg, p.card, 0.5) };
    painter.galley(
        Pos2::new(rect.center().x - galley.size().x / 2.0, rect.center().y - galley.size().y / 2.0),
        galley,
        text_color,
    );
    if enabled && resp.has_focus() {
        focus_ring(ui, p, rect, 11);
    }
    if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp }
}

pub fn button(ui: &mut Ui, p: &Palette, kind: Kind, text: &str) -> Response {
    button_sized(ui, p, kind, text, true, vec2(0.0, 40.0))
}

/// 작은 알약 버튼(한 줄 안에 끼워 넣는 용도).
pub fn small_button(ui: &mut Ui, p: &Palette, text: &str) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_string(), bold_font(13.0), Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(24.0, 10.0), Sense::click());
    let h = super::anim::hover(ui.ctx(), resp.id.with("hv"), resp.hovered());
    let painter = ui.painter();
    painter.rect_filled(rect, radius(9), p.field.lerp_to_gamma(p.card_hover, h));
    painter.rect_stroke(rect, radius(9), Stroke::new(1.0, p.border), StrokeKind::Inside);
    painter.galley(Pos2::new(rect.center().x - galley.size().x / 2.0, rect.center().y - galley.size().y / 2.0), galley, p.text);
    if resp.has_focus() {
        focus_ring(ui, p, rect, 9);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// 설정 화면 바로 가기 한 줄. `wide`면 줄 전체 너비, 아니면 글자만큼의 작은 알약(좁은 창의 가로 줄).
pub fn nav_link(ui: &mut Ui, p: &Palette, text: &str, active: bool, wide: bool) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_string(), bold_font(14.5), Color32::PLACEHOLDER);
    let size = if wide { vec2(ui.available_width(), 38.0) } else { galley.size() + vec2(26.0, 14.0) };
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let sel = super::anim::hover(ui.ctx(), resp.id.with("on"), active);
    let hv = super::anim::hover(ui.ctx(), resp.id.with("hv"), resp.hovered() && !active);
    let painter = ui.painter();
    if hv > 0.0 {
        painter.rect_filled(rect, radius(10), p.card_hover.gamma_multiply(hv));
    }
    if sel > 0.0 {
        painter.rect_filled(rect, radius(10), p.accent_soft.gamma_multiply(sel));
        if wide {
            let bar = Rect::from_center_size(Pos2::new(rect.left() + 3.0, rect.center().y), vec2(3.0, 18.0 * sel));
            painter.rect_filled(bar, radius(2), p.accent);
        }
    }
    let color = p.muted.lerp_to_gamma(p.text, hv).lerp_to_gamma(p.accent_text, sel);
    let x = if wide { rect.left() + 16.0 } else { rect.center().x - galley.size().x / 2.0 };
    painter.galley(Pos2::new(x, rect.center().y - galley.size().y / 2.0), galley, color);
    if resp.has_focus() {
        focus_ring(ui, p, rect, 10);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// 단축키 칸. 누르면 키를 기다리는 모양(`active`)이 된다. `dim`이면 '없음'처럼 흐리게 쓴다.
pub fn keycap(ui: &mut Ui, p: &Palette, text: &str, active: bool, dim: bool) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_string(), bold_font(14.5), Color32::PLACEHOLDER);
    let size = vec2((galley.size().x + 36.0).max(190.0), 38.0);
    // 키를 기다리는 동안에는 누를 수 없게 한다(Space나 Enter 키가 칸을 다시 눌러 버리지 않도록).
    let (rect, resp) = ui.allocate_exact_size(size, if active { Sense::hover() } else { Sense::click() });
    let h = super::anim::hover(ui.ctx(), resp.id.with("hv"), resp.hovered() && !active);
    let painter = ui.painter();
    painter.rect_filled(rect, radius(10), p.field.lerp_to_gamma(p.card_hover, h));
    let (line, width) = if active { (p.accent, 2.0) } else { (p.border, 1.0) };
    painter.rect_stroke(rect, radius(10), Stroke::new(width, line), StrokeKind::Inside);
    let color = if active {
        p.accent_text
    } else if dim {
        p.muted
    } else {
        p.text
    };
    painter.galley(Pos2::new(rect.center().x - galley.size().x / 2.0, rect.center().y - galley.size().y / 2.0), galley, color);
    if !active && resp.has_focus() {
        focus_ring(ui, p, rect, 10);
    }
    if active { resp } else { resp.on_hover_cursor(CursorIcon::PointingHand) }
}

/// 켜고 끄는 스위치.
pub fn toggle(ui: &mut Ui, p: &Palette, on: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(48.0, 28.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let off = if p.dark { Color32::from_rgb(0x46, 0x4D, 0x5E) } else { Color32::from_rgb(0xAE, 0xB6, 0xC6) };
    let painter = ui.painter();
    painter.rect_filled(rect, radius(14), blend(off, p.accent, t));
    let knob_x = rect.left() + 14.0 + t * (rect.width() - 28.0);
    painter.circle_filled(Pos2::new(knob_x, rect.center().y), 10.0, Color32::WHITE);
    if resp.has_focus() {
        focus_ring(ui, p, rect, 14);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// 여러 항목 중 하나를 고르는 막대. 고른 번호가 바뀌면 true.
pub fn segmented(ui: &mut Ui, p: &Palette, selected: &mut usize, labels: &[&str]) -> bool {
    let font = FontId::proportional(14.5);
    let galleys: Vec<_> =
        labels.iter().map(|l| ui.painter().layout_no_wrap(l.to_string(), font.clone(), Color32::PLACEHOLDER)).collect();
    let widths: Vec<f32> = galleys.iter().map(|g| g.size().x + 28.0).collect();
    let total: f32 = widths.iter().sum::<f32>() + 8.0;
    let (outer, _) = ui.allocate_exact_size(vec2(total, 40.0), Sense::hover());
    ui.painter().rect_filled(outer, radius(12), p.field);
    ui.painter().rect_stroke(outer, radius(12), Stroke::new(1.0, p.border), StrokeKind::Inside);
    let mut changed = false;
    #[allow(deprecated)]
    let base_id = ui.id().with(("seg", labels.len(), labels.first().copied().unwrap_or("")));
    // 선택된 칸의 위치까지 미끄러지는 막대
    let sel = (*selected).min(widths.len().saturating_sub(1));
    let target_x = outer.left() + 4.0 + widths[..sel].iter().sum::<f32>();
    let ix = super::anim::glide(ui.ctx(), base_id.with("x"), target_x);
    let iw = super::anim::glide(ui.ctx(), base_id.with("w"), widths[sel]);
    ui.painter().rect_filled(Rect::from_min_size(Pos2::new(ix, outer.top() + 4.0), vec2(iw, 32.0)), radius(9), p.accent);
    let mut x = outer.left() + 4.0;
    for (i, g) in galleys.into_iter().enumerate() {
        let seg = Rect::from_min_size(Pos2::new(x, outer.top() + 4.0), vec2(widths[i], 32.0));
        let seg_id = base_id.with(i);
        let resp = ui.interact(seg, seg_id, Sense::click());
        let on = *selected == i;
        let hv = super::anim::hover(ui.ctx(), seg_id.with("hv"), resp.hovered() && !on);
        if hv > 0.0 {
            ui.painter().rect_filled(seg, radius(9), p.card_hover.gamma_multiply(hv));
        }
        let sel_t = super::anim::hover(ui.ctx(), seg_id.with("on"), on);
        let color = p.text.lerp_to_gamma(p.on_accent, sel_t);
        ui.painter().galley(Pos2::new(seg.center().x - g.size().x / 2.0, seg.center().y - g.size().y / 2.0), g, color);
        if resp.has_focus() {
            focus_ring(ui, p, seg, 9);
        }
        if resp.clicked() && !on {
            *selected = i;
            changed = true;
        }
        resp.on_hover_cursor(CursorIcon::PointingHand);
        x += widths[i];
    }
    changed
}

/// 알약 모양 작은 표시.
pub fn pill(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_string(), bold_font(12.5), fg);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(20.0, 8.0), Sense::hover());
    ui.painter().rect_filled(rect, radius(13), bg);
    ui.painter().galley(Pos2::new(rect.left() + 10.0, rect.center().y - galley.size().y / 2.0), galley, fg);
    resp
}

/// 점이 앞에 붙은 알약(상태 표시).
/// `live`이면 점 주위로 고리가 퍼져 나가 "지금 켜져 있다"는 느낌을 준다.
pub fn status_pill_live(ui: &mut Ui, text: &str, fg: Color32, bg: Color32, live: bool) {
    let galley = ui.painter().layout_no_wrap(text.to_string(), bold_font(13.0), fg);
    let (rect, _) = ui.allocate_exact_size(galley.size() + vec2(34.0, 10.0), Sense::hover());
    ui.painter().rect_filled(rect, radius(15), bg);
    let dot = Pos2::new(rect.left() + 15.0, rect.center().y);
    if live && super::anim::enabled() {
        let phase = ui.ctx().input(|i| i.time as f32 / 1.8).fract();
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
        ui.painter().circle_stroke(dot, 4.5 + 6.0 * phase, Stroke::new(1.5, fg.gamma_multiply((1.0 - phase) * 0.7)));
    }
    ui.painter().circle_filled(dot, 4.5, fg);
    ui.painter().galley(Pos2::new(rect.left() + 26.0, rect.center().y - galley.size().y / 2.0), galley, fg);
}

/// 알림 막대(오류, 안내). 오른쪽에 닫기를 둔다. 닫기를 눌렀으면 true.
pub fn banner(ui: &mut Ui, p: &Palette, fg: Color32, bg: Color32, text: &str, dismiss: bool) -> bool {
    let mut closed = false;
    Frame::new().fill(bg).corner_radius(radius(12)).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.add(egui::Label::new(egui::RichText::new(text).size(14.0).color(fg)).wrap());
            },
            |ui| {
                if dismiss && button_sized(ui, p, Kind::Ghost, "닫기", true, vec2(0.0, 30.0)).clicked() {
                    closed = true;
                }
            },
        );
    });
    closed
}

/// 이름표가 위에 붙은 입력칸.
pub fn text_field(ui: &mut Ui, p: &Palette, label: &str, hint: &str, text: &mut String, password_hidden: bool) -> Response {
    ui.label(egui::RichText::new(label).font(bold_font(13.5)).color(p.muted));
    ui.add_sized(
        vec2(ui.available_width(), 42.0),
        egui::TextEdit::singleline(text)
            .hint_text(egui::RichText::new(hint).color(p.muted))
            .password(password_hidden)
            .margin(Margin::symmetric(12, 11))
            .font(FontId::proportional(15.0))
            .text_color(p.text),
    )
}

/// 설정 한 줄: 왼쪽에 이름과 설명, 오른쪽에 조절 장치.
pub fn row(ui: &mut Ui, p: &Palette, name: &str, desc: &str, control: impl FnOnce(&mut Ui)) {
    egui::Sides::new().spacing(20.0).shrink_left().show(
        ui,
        |ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(egui::RichText::new(name).font(bold_font(15.0)).color(p.text));
                if !desc.is_empty() {
                    ui.add(egui::Label::new(egui::RichText::new(desc).size(13.5).color(p.muted)).wrap());
                }
            });
        },
        control,
    );
}

// ---------- 아이콘(글꼴에 기대지 않고 직접 그린다) ----------

pub fn icon_monitor(painter: &Painter, c: Pos2, s: f32, color: Color32) {
    let screen = Rect::from_center_size(Pos2::new(c.x, c.y - s * 0.06), vec2(s * 0.92, s * 0.62));
    painter.rect_stroke(screen, radius((s * 0.14) as u8), Stroke::new(s * 0.09, color), StrokeKind::Inside);
    painter.line_segment([Pos2::new(c.x, screen.bottom()), Pos2::new(c.x, c.y + s * 0.34)], Stroke::new(s * 0.09, color));
    painter.line_segment(
        [Pos2::new(c.x - s * 0.22, c.y + s * 0.38), Pos2::new(c.x + s * 0.22, c.y + s * 0.38)],
        Stroke::new(s * 0.09, color),
    );
}

pub fn icon_gear(painter: &Painter, c: Pos2, s: f32, color: Color32) {
    let st = Stroke::new(s * 0.1, color);
    painter.circle_stroke(c, s * 0.27, st);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0;
        let (dx, dy) = (a.cos(), a.sin());
        painter.line_segment(
            [Pos2::new(c.x + dx * s * 0.34, c.y + dy * s * 0.34), Pos2::new(c.x + dx * s * 0.47, c.y + dy * s * 0.47)],
            Stroke::new(s * 0.14, color),
        );
    }
    painter.circle_filled(c, s * 0.08, color);
}

pub fn icon_info(painter: &Painter, c: Pos2, s: f32, color: Color32) {
    painter.circle_stroke(c, s * 0.44, Stroke::new(s * 0.09, color));
    painter.circle_filled(Pos2::new(c.x, c.y - s * 0.17), s * 0.065, color);
    painter.line_segment([Pos2::new(c.x, c.y - s * 0.04), Pos2::new(c.x, c.y + s * 0.2)], Stroke::new(s * 0.1, color));
}

#[allow(dead_code)]
pub fn icon_server(painter: &Painter, c: Pos2, s: f32, color: Color32) {
    let st = Stroke::new(s * 0.09, color);
    for dy in [-0.22f32, 0.22] {
        let r = Rect::from_center_size(Pos2::new(c.x, c.y + dy * s), vec2(s * 0.9, s * 0.36));
        painter.rect_stroke(r, radius((s * 0.12) as u8), st, StrokeKind::Inside);
        painter.circle_filled(Pos2::new(r.left() + s * 0.17, r.center().y), s * 0.05, color);
    }
}

pub fn icon_sun(painter: &Painter, c: Pos2, s: f32, color: Color32) {
    painter.circle_stroke(c, s * 0.2, Stroke::new(s * 0.1, color));
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0;
        let (dx, dy) = (a.cos(), a.sin());
        painter.line_segment(
            [Pos2::new(c.x + dx * s * 0.32, c.y + dy * s * 0.32), Pos2::new(c.x + dx * s * 0.45, c.y + dy * s * 0.45)],
            Stroke::new(s * 0.09, color),
        );
    }
}

/// 초승달. 배경색 원으로 한쪽을 덜어 낸다.
pub fn icon_moon(painter: &Painter, c: Pos2, s: f32, color: Color32, bg: Color32) {
    painter.circle_filled(c, s * 0.38, color);
    painter.circle_filled(Pos2::new(c.x + s * 0.2, c.y - s * 0.16), s * 0.33, bg);
}

/// 체크 표시. `progress`가 0에서 1로 가면서 획이 그려진다.
pub fn icon_check(painter: &Painter, c: Pos2, s: f32, color: Color32, progress: f32) {
    let st = Stroke::new(s * 0.14, color);
    let (a, b, d) =
        (Pos2::new(c.x - s * 0.3, c.y), Pos2::new(c.x - s * 0.08, c.y + s * 0.24), Pos2::new(c.x + s * 0.32, c.y - s * 0.22));
    let first = (progress / 0.4).clamp(0.0, 1.0);
    painter.line_segment([a, a + (b - a) * first], st);
    if progress > 0.4 {
        let second = ((progress - 0.4) / 0.6).clamp(0.0, 1.0);
        painter.line_segment([b, b + (d - b) * second], st);
    }
}

/// 동그란 아이콘 배경 위에 아이콘을 그려 주는 자리를 잡는다.
/// 앱 로고 그림(아이콘과 같은 그림)을 `size` 점 크기로 보여 준다. 그림은 처음 한 번만 올린다.
pub fn app_logo(ui: &mut Ui, size: f32) {
    let ctx = ui.ctx().clone();
    #[allow(deprecated)]
    let key = egui::Id::new("app_logo_texture");
    let tex = match ctx.data(|d| d.get_temp::<egui::TextureHandle>(key)) {
        Some(t) => t,
        None => {
            let (rgba, px) = super::sys::logo_rgba();
            let image = egui::ColorImage::from_rgba_unmultiplied([px as usize, px as usize], &rgba);
            let t = ctx.load_texture("app_logo", image, egui::TextureOptions::LINEAR);
            ctx.data_mut(|d| d.insert_temp(key, t.clone()));
            t
        }
    };
    ui.add(egui::Image::new(egui::load::SizedTexture::new(tex.id(), vec2(size, size))));
}

pub fn icon_badge(ui: &mut Ui, size: f32, fill: Color32, draw: impl FnOnce(&Painter, Pos2, f32)) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    ui.painter().rect_filled(rect, radius((size * 0.32) as u8), fill);
    draw(ui.painter(), rect.center(), size * 0.5);
}

/// 글자 하나가 들어간 동그란 아바타.
pub fn avatar(ui: &mut Ui, p: &Palette, size: f32, text: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    ui.painter().circle_filled(rect.center(), size / 2.0, p.accent_soft);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, bold_font(size * 0.46), p.accent_text);
}

/// 테마 전환 같은 작은 아이콘 버튼. 안에 그릴 아이콘을 받는다.
pub fn icon_button(ui: &mut Ui, p: &Palette, tip: &str, draw: impl FnOnce(&Painter, Pos2, f32, Color32)) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
    let h = super::anim::hover(ui.ctx(), resp.id.with("hv"), resp.hovered());
    let bg = p.card.lerp_to_gamma(p.card_hover, h);
    ui.painter().rect_filled(rect, radius(12), bg);
    ui.painter().rect_stroke(rect, radius(12), Stroke::new(1.0, p.border), StrokeKind::Inside);
    draw(ui.painter(), rect.center(), 22.0, p.text);
    if resp.has_focus() {
        focus_ring(ui, p, rect, 12);
    }
    resp.on_hover_text(tip).on_hover_cursor(CursorIcon::PointingHand)
}
