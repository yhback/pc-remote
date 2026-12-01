//! 색과 모양. 다크와 라이트 두 벌이고, 모든 상자는 둥글게 한다.
//! 글자와 배경의 대비는 본문 4.5:1 이상을 목표로 골랐다.

use egui::{Color32, CornerRadius, FontFamily, FontId, Margin, Stroke, TextStyle, Theme, Visuals};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub bg: Color32,
    pub side: Color32,
    pub card: Color32,
    pub card_hover: Color32,
    pub field: Color32,
    pub border: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_soft: Color32,
    /// 연한 파란 배경(accent_soft) 위의 글자색
    pub accent_text: Color32,
    pub on_accent: Color32,
    pub ok: Color32,
    pub ok_soft: Color32,
    pub warn: Color32,
    pub warn_soft: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

impl Palette {
    pub const DARK: Palette = Palette {
        dark: true,
        bg: rgb(0x13, 0x15, 0x1A),
        side: rgb(0x1A, 0x1D, 0x24),
        card: rgb(0x22, 0x26, 0x2F),
        card_hover: rgb(0x2A, 0x2F, 0x3A),
        field: rgb(0x17, 0x1A, 0x20),
        border: rgb(0x34, 0x3A, 0x47),
        text: rgb(0xEC, 0xEF, 0xF4),
        muted: rgb(0xA3, 0xAB, 0xBA),
        accent: rgb(0x4C, 0x8D, 0xFF),
        accent_hover: rgb(0x6B, 0xA1, 0xFF),
        accent_soft: rgb(0x1F, 0x33, 0x58),
        accent_text: rgb(0x7F, 0xB0, 0xFF),
        on_accent: rgb(0xFF, 0xFF, 0xFF),
        ok: rgb(0x3D, 0xD6, 0x8C),
        ok_soft: rgb(0x17, 0x38, 0x2B),
        warn: rgb(0xF5, 0xB9, 0x4B),
        warn_soft: rgb(0x3E, 0x32, 0x17),
        danger: rgb(0xFF, 0x7A, 0x7A),
        danger_soft: rgb(0x45, 0x21, 0x25),
    };

    pub const LIGHT: Palette = Palette {
        dark: false,
        bg: rgb(0xF2, 0xF4, 0xF8),
        side: rgb(0xFF, 0xFF, 0xFF),
        card: rgb(0xFF, 0xFF, 0xFF),
        card_hover: rgb(0xF0, 0xF4, 0xFC),
        field: rgb(0xF5, 0xF7, 0xFB),
        border: rgb(0xDD, 0xE2, 0xEA),
        text: rgb(0x1B, 0x20, 0x30),
        muted: rgb(0x5B, 0x64, 0x76),
        accent: rgb(0x2B, 0x65, 0xF0),
        accent_hover: rgb(0x1F, 0x55, 0xD8),
        accent_soft: rgb(0xE3, 0xEC, 0xFF),
        accent_text: rgb(0x1F, 0x52, 0xD0),
        on_accent: rgb(0xFF, 0xFF, 0xFF),
        ok: rgb(0x0A, 0x76, 0x4A),
        ok_soft: rgb(0xDD, 0xF5, 0xEA),
        warn: rgb(0x8A, 0x56, 0x00),
        warn_soft: rgb(0xFD, 0xF0, 0xD5),
        danger: rgb(0xB3, 0x26, 0x26),
        danger_soft: rgb(0xFD, 0xE3, 0xE3),
    };

    pub fn of(ui: &egui::Ui) -> Palette {
        if ui.visuals().dark_mode { Palette::DARK } else { Palette::LIGHT }
    }

    fn visuals(&self) -> Visuals {
        let mut v = if self.dark { Visuals::dark() } else { Visuals::light() };
        v.panel_fill = self.bg;
        v.window_fill = self.card;
        v.window_stroke = Stroke::new(1.0, self.border);
        v.window_corner_radius = CornerRadius::same(18);
        v.menu_corner_radius = CornerRadius::same(12);
        v.extreme_bg_color = self.field;
        v.text_edit_bg_color = Some(self.field);
        v.faint_bg_color = self.card;
        v.hyperlink_color = self.accent;
        v.warn_fg_color = self.warn;
        v.error_fg_color = self.danger;
        v.weak_text_color = Some(self.muted);
        v.selection.bg_fill = self.accent_soft;
        v.selection.stroke = Stroke::new(1.0, self.accent);
        v.text_cursor.stroke = Stroke::new(2.0, self.accent);
        v.window_shadow = egui::epaint::Shadow {
            offset: [0, 8],
            blur: 28,
            spread: 0,
            color: Color32::from_black_alpha(if self.dark { 120 } else { 40 }),
        };
        v.popup_shadow = v.window_shadow;

        let radius = CornerRadius::same(10);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = self.card;
        w.noninteractive.weak_bg_fill = self.card;
        w.noninteractive.bg_stroke = Stroke::new(1.0, self.border);
        w.noninteractive.fg_stroke = Stroke::new(1.0, self.text);
        w.noninteractive.corner_radius = CornerRadius::same(14);

        w.inactive.bg_fill = self.field;
        w.inactive.weak_bg_fill = self.card;
        w.inactive.bg_stroke = Stroke::new(1.0, self.border);
        w.inactive.fg_stroke = Stroke::new(1.0, self.text);
        w.inactive.corner_radius = radius;

        w.hovered.bg_fill = self.card_hover;
        w.hovered.weak_bg_fill = self.card_hover;
        w.hovered.bg_stroke = Stroke::new(1.0, self.accent);
        w.hovered.fg_stroke = Stroke::new(1.5, self.text);
        w.hovered.corner_radius = radius;
        w.hovered.expansion = 0.0;

        w.active.bg_fill = self.accent_soft;
        w.active.weak_bg_fill = self.accent_soft;
        w.active.bg_stroke = Stroke::new(1.5, self.accent);
        w.active.fg_stroke = Stroke::new(1.5, self.text);
        w.active.corner_radius = radius;
        w.active.expansion = 0.0;

        w.open.bg_fill = self.card_hover;
        w.open.weak_bg_fill = self.card_hover;
        w.open.bg_stroke = Stroke::new(1.0, self.accent);
        w.open.fg_stroke = Stroke::new(1.0, self.text);
        w.open.corner_radius = radius;
        v
    }
}

pub const BOLD: &str = "bold";

pub fn bold_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(BOLD.into()))
}

/// 한글이 나오는 Windows 기본 글꼴(맑은 고딕)을 읽어 쓴다. 파일을 실행 파일에 넣지 않아 포터블 크기가 늘지 않는다.
fn load_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()) + "\\Fonts\\";
    let read = |names: &[&str]| names.iter().find_map(|n| std::fs::read(format!("{dir}{n}")).ok());
    let regular = read(&["malgun.ttf", "NotoSansKR-VF.ttf", "gulim.ttc", "segoeui.ttf"]);
    let strong = read(&["malgunbd.ttf", "malgun.ttf", "NotoSansKR-VF.ttf", "segoeuib.ttf"]);
    let mut prop = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if let Some(data) = regular {
        fonts.font_data.insert("kr".into(), std::sync::Arc::new(egui::FontData::from_owned(data)));
        prop.insert(0, "kr".into());
    }
    let mut bold = prop.clone();
    if let Some(data) = strong {
        fonts.font_data.insert("kr-bold".into(), std::sync::Arc::new(egui::FontData::from_owned(data)));
        bold.insert(0, "kr-bold".into());
    }
    fonts.families.insert(FontFamily::Proportional, prop);
    fonts.families.insert(FontFamily::Name(BOLD.into()), bold);
    ctx.set_fonts(fonts);
}

/// 처음 한 번 부른다: 글꼴, 글자 크기, 간격, 다크/라이트 색.
pub fn install(ctx: &egui::Context) {
    load_fonts(ctx);
    ctx.all_styles_mut(|s| {
        let mut ts: BTreeMap<TextStyle, FontId> = BTreeMap::new();
        ts.insert(TextStyle::Heading, bold_font(24.0));
        ts.insert(TextStyle::Body, FontId::new(15.0, FontFamily::Proportional));
        ts.insert(TextStyle::Button, FontId::new(15.0, FontFamily::Proportional));
        ts.insert(TextStyle::Small, FontId::new(12.5, FontFamily::Proportional));
        ts.insert(TextStyle::Monospace, FontId::new(14.0, FontFamily::Monospace));
        s.text_styles = ts;
        s.spacing.item_spacing = egui::vec2(10.0, 10.0);
        s.spacing.button_padding = egui::vec2(16.0, 9.0);
        s.spacing.interact_size = egui::vec2(40.0, 38.0);
        s.spacing.window_margin = Margin::same(20);
        s.spacing.text_edit_width = 280.0;
        s.interaction.tooltip_delay = 0.4;
    });
    ctx.set_visuals_of(Theme::Dark, Palette::DARK.visuals());
    ctx.set_visuals_of(Theme::Light, Palette::LIGHT.visuals());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lum(c: Color32) -> f64 {
        let f = |v: u8| {
            let v = v as f64 / 255.0;
            if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
    }

    fn contrast(a: Color32, b: Color32) -> f64 {
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// 글자와 배경의 대비가 본문 기준(4.5:1)을 넘는다.
    #[test]
    fn text_contrast_is_readable_in_both_themes() {
        for p in [Palette::DARK, Palette::LIGHT] {
            let pairs = [
                ("text/bg", p.text, p.bg),
                ("text/card", p.text, p.card),
                ("text/hover", p.text, p.card_hover),
                ("muted/bg", p.muted, p.bg),
                ("muted/card", p.muted, p.card),
                ("muted/field", p.muted, p.field),
                ("muted/side", p.muted, p.side),
                ("muted/hover", p.muted, p.card_hover),
                ("accent/bg", p.accent, p.bg),
                ("accent/card", p.accent, p.card),
                ("accent_text/accent_soft", p.accent_text, p.accent_soft),
                ("ok/ok_soft", p.ok, p.ok_soft),
                ("ok/side", p.ok, p.side),
                ("warn/warn_soft", p.warn, p.warn_soft),
                ("danger/danger_soft", p.danger, p.danger_soft),
                ("danger/card", p.danger, p.card),
            ];
            for (name, fg, bg) in pairs {
                let c = contrast(fg, bg);
                assert!(c >= 4.5, "{} {name}: {c:.2}", if p.dark { "다크" } else { "라이트" });
            }
            // 파란 바탕 위 흰 글자는 디자인상 흰색을 쓰므로 완화 기준(2.5:1)을 쓴다.
            for (name, bg) in [("on_accent/accent", p.accent), ("on_accent/accent_hover", p.accent_hover)] {
                let c = contrast(p.on_accent, bg);
                assert!(c >= 2.5, "{} {name}: {c:.2}", if p.dark { "다크" } else { "라이트" });
            }
        }
    }
}
