//! 화면들: 로그인, 내 PC 목록, 설정, 정보, 연결 중 대화상자.

use super::core::{Conn, Sharing, State, friendly};
use super::settings::ThemeChoice;
use super::sys;
use super::theme::{Palette, bold_font};
use super::widgets::{self as w, Kind};
use super::{App, Page, Shot};
use crate::account::Device;
use eframe::egui::{self, Align, Frame, Layout, Margin, RichText, Sense, Ui, vec2};
use std::sync::atomic::Ordering;

const MAX_CONTENT: f32 = 880.0;
/// 설정 화면 바로 가기: (구역 이름, 바로 가기에 보일 짧은 이름). 설정 화면에 그리는 순서와 같아야 한다.
pub(super) const SETTINGS_NAV: &[(&str, &str)] = &[
    ("화면", "화면"),
    ("이 PC 공유 (조작당하는 쪽)", "이 PC 공유"),
    ("다른 PC에 연결할 때 (조작하는 쪽)", "연결할 때"),
    ("파일 전송 저장 위치", "파일 전송"),
    ("원격 화면 단축키", "단축키"),
    ("일반", "일반"),
    ("계정", "계정"),
];
/// 긴 경로를 `max`글자 안으로 줄인다(앞부분을 줄이고 뒤쪽 폴더 이름을 남긴다).
fn shorten_path(path: &str, max: usize) -> String {
    let n = path.chars().count();
    if n <= max { path.to_string() } else { format!("…{}", path.chars().skip(n - (max - 1)).collect::<String>()) }
}

/// 바로 가기 세로 목록의 너비와, 이만큼 넓을 때만 왼쪽에 세워 둔다(좁으면 위쪽 가로 줄).
const NAV_W: f32 = 168.0;
const NAV_MIN_WIDTH: f32 = 800.0;

impl App {
    // ================= 로그인 =================

    pub(super) fn login_view(&mut self, ui: &mut Ui, p: &Palette, st: &State) {
        let busy = st.busy.is_some();
        let avail = ui.available_size();
        let card_w = 440.0f32.min(avail.x - 32.0);
        let side = ((avail.x - card_w) / 2.0).max(0.0);
        let top = ((avail.y - self.login_h) / 2.0 - 24.0).max(8.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(top);
            ui.horizontal(|ui| {
                ui.add_space(side);
                ui.vertical(|ui| {
                    ui.set_width(card_w);
                    let before = ui.cursor().top();
                    // 로고와 제목
                    ui.vertical_centered(|ui| {
                        w::app_logo(ui, 72.0);
                        ui.add_space(6.0);
                        ui.label(RichText::new("Skylane").font(bold_font(28.0)).color(p.text));
                        w::muted(ui, p, "같은 아이디로 로그인한 PC를 골라 원격으로 조작해요");
                    });
                    ui.add_space(8.0);
                    w::card(ui, p, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if let Some(err) = &st.login_error {
                            if w::banner(ui, p, p.danger, p.danger_soft, err, true) {
                                self.core.clear_login_error();
                            }
                            ui.add_space(6.0);
                        }
                        let signup = self.login.signup;
                        let mut submit = false;
                        ui.add_enabled_ui(!busy, |ui| {
                            match self.login.servers.len() {
                                0 => {
                                    let r = w::text_field(
                                        ui,
                                        p,
                                        "서버 주소",
                                        "예: 1.2.3.4 또는 my.server.com",
                                        &mut self.login.server,
                                        false,
                                    );
                                    submit |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                }
                                1 => w::muted(ui, p, &format!("서버: {}", self.login.server)),
                                _ => {
                                    // 주소 파일에 서버를 여럿 적어 뒀으면(예: 로컬, 외부) 그중에서 고른다.
                                    ui.label(RichText::new("서버").font(bold_font(13.5)).color(p.muted));
                                    let names: Vec<String> = self.login.servers.iter().map(|s| s.name.clone()).collect();
                                    let labels: Vec<&str> = names.iter().map(String::as_str).collect();
                                    ui.horizontal(|ui| {
                                        if w::segmented(ui, p, &mut self.login.server_idx, &labels) {
                                            self.login.server = self.login.servers[self.login.server_idx].addr.clone();
                                            self.core.clear_login_error();
                                        }
                                        ui.add(
                                            egui::Label::new(RichText::new(&self.login.server).size(13.5).color(p.muted))
                                                .truncate(),
                                        );
                                    });
                                }
                            }
                            ui.add_space(4.0);
                            let r = w::text_field(ui, p, "아이디", "영문, 숫자 (3자 이상)", &mut self.login.id, false);
                            submit |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.add_space(4.0);
                            ui.label(RichText::new("비밀번호").font(bold_font(13.5)).color(p.muted));
                            // '보기' 버튼은 비밀번호 칸 아래에 둔다: 아이디에서 Tab 한 번에 비밀번호 칸으로 가게(버튼이 칸보다 먼저면 Tab이 버튼에 걸린다).
                            let hide = !self.login.show_pw;
                            let r = ui.add_sized(
                                vec2(ui.available_width(), 42.0),
                                egui::TextEdit::singleline(&mut self.login.password)
                                    .hint_text(RichText::new("8자 이상").color(p.muted))
                                    .password(hide)
                                    .margin(Margin::symmetric(12, 11))
                                    .text_color(p.text),
                            );
                            submit |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if signup {
                                ui.add_space(4.0);
                                let r = w::text_field(ui, p, "비밀번호 한 번 더", "", &mut self.login.password2, hide);
                                submit |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            }
                            ui.add_space(2.0);
                            let t = if self.login.show_pw { "비밀번호 숨기기" } else { "비밀번호 보기" };
                            if w::button_sized(ui, p, Kind::Ghost, t, true, vec2(0.0, 26.0)).clicked() {
                                self.login.show_pw = !self.login.show_pw;
                            }
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                w::toggle(ui, p, &mut self.login.remember);
                                ui.label(RichText::new("이 PC에서 로그인 유지").size(14.5).color(p.text));
                            });
                        });
                        ui.add_space(10.0);
                        let label = match (busy, signup) {
                            (true, _) => "잠시만요...",
                            (false, true) => "계정 만들기",
                            (false, false) => "로그인",
                        };
                        let resp = w::button_sized(ui, p, Kind::Primary, label, !busy, vec2(ui.available_width(), 46.0));
                        if (resp.clicked() || submit) && !busy {
                            self.submit_login();
                        }
                        if let Some(msg) = &st.busy {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.add(egui::Spinner::new().size(16.0).color(p.accent));
                                w::muted(ui, p, msg);
                            });
                        }
                        ui.add_space(4.0);
                        ui.vertical_centered(|ui| {
                            let t = if signup {
                                "이미 계정이 있어요 · 로그인"
                            } else {
                                "처음이에요 · 새 계정 만들기"
                            };
                            if w::button_sized(ui, p, Kind::Ghost, t, !busy, vec2(0.0, 34.0)).clicked() {
                                self.login.signup = !self.login.signup;
                                self.core.clear_login_error();
                            }
                        });
                    });
                    ui.add_space(6.0);
                    ui.vertical_centered(|ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new("비밀번호는 서버로 보내지 않아요. 화면과 입력은 PC끼리만 아는 열쇠로 암호화돼요.")
                                    .size(12.5)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    });
                    self.login_h = ui.cursor().top() - before;
                });
            });
            ui.add_space(24.0);
        });
    }

    fn submit_login(&mut self) {
        let f = &self.login;
        self.core.login(super::core::LoginReq {
            server: f.server.clone(),
            id: f.id.clone(),
            password: f.password.clone(),
            signup: f.signup,
            password2: f.password2.clone(),
            remember: f.remember,
        });
    }

    // ================= 본 화면 =================

    pub(super) fn main_view(&mut self, ui: &mut Ui, p: &Palette, st: &State) {
        egui::Panel::left("side")
            .exact_size(236.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(p.side).inner_margin(Margin::same(16)))
            .show(ui, |ui| self.sidebar(ui, p, st));

        egui::CentralPanel::default().frame(Frame::new().fill(p.bg).inner_margin(Margin::symmetric(28, 22))).show(ui, |ui| {
            // 제목 줄
            let title = match self.page {
                Page::Devices => "내 PC",
                Page::Settings => "설정",
                Page::About => "정보",
            };
            ui.horizontal(|ui| {
                w::heading(ui, p, title);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| self.theme_button(ui, p));
            });
            ui.add_space(4.0);

            if self.page == Page::Settings && ui.available_width() >= NAV_MIN_WIDTH {
                // 넓으면 왼쪽에 고정된 바로 가기, 오른쪽에 내용(내용만 스크롤된다).
                let full = ui.available_rect_before_wrap();
                let nav = egui::Rect::from_min_size(full.min, vec2(NAV_W, full.height()));
                let rest = egui::Rect::from_min_max(egui::pos2(full.left() + NAV_W + 16.0, full.top()), full.max);
                ui.scope_builder(egui::UiBuilder::new().max_rect(nav), |ui| self.settings_nav(ui, p, false));
                ui.scope_builder(egui::UiBuilder::new().max_rect(rest), |ui| self.page_scroll(ui, p, st, title));
            } else {
                if self.page == Page::Settings {
                    self.settings_nav(ui, p, true);
                    ui.add_space(6.0);
                }
                self.page_scroll(ui, p, st, title);
            }
        });
        self.connect_dialog(ui.ctx(), p, st);
    }

    fn sidebar(&mut self, ui: &mut Ui, p: &Palette, st: &State) {
        // 아래쪽(공유 상태, 사용자 카드)을 먼저 자리 잡고, 남은 위쪽에 이름과 메뉴를 둔다.
        egui::Panel::bottom("side_bottom").frame(Frame::NONE).show_separator_line(false).resizable(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            let (text, fg, bg) = self.sharing_label(p, st);
            w::status_pill_live(ui, text, fg, bg, fg == p.ok);
            Frame::new()
                .fill(p.card)
                .stroke(egui::Stroke::new(1.0, p.border))
                .corner_radius(w::radius(14))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui.horizontal(|ui| {
                        let initial = st
                            .me
                            .as_ref()
                            .and_then(|m| m.id.chars().next())
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_default();
                        w::avatar(ui, p, 36.0, &initial);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let id = st.me.as_ref().map(|m| m.id.as_str()).unwrap_or("");
                            let srv = st.me.as_ref().map(|m| m.server_text.as_str()).unwrap_or("");
                            ui.add(egui::Label::new(RichText::new(id).font(bold_font(14.5)).color(p.text)).truncate());
                            ui.add(egui::Label::new(RichText::new(srv).size(12.0).color(p.muted)).truncate());
                        });
                    });
                    if w::button_sized(ui, p, Kind::Secondary, "로그아웃", true, vec2(ui.available_width(), 36.0)).clicked() {
                        self.core.logout();
                    }
                });
        });

        ui.horizontal(|ui| {
            w::app_logo(ui, 40.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new("Skylane").font(bold_font(18.0)).color(p.text));
                ui.label(RichText::new("원격 제어").size(12.5).color(p.muted));
            });
        });
        ui.add_space(14.0);
        for (page, label) in [(Page::Devices, "내 PC"), (Page::Settings, "설정"), (Page::About, "정보")] {
            if self.nav_item(ui, p, page, label).clicked() {
                self.page = page;
            }
        }
    }

    fn sharing_label(&self, p: &Palette, st: &State) -> (&'static str, egui::Color32, egui::Color32) {
        match st.sharing() {
            Sharing::Off => ("이 PC 공유 꺼짐", p.muted, p.field),
            Sharing::Starting => ("공유 준비 중", p.warn, p.warn_soft),
            Sharing::Waiting => ("접속 대기 중", p.ok, p.ok_soft),
            Sharing::InUse => ("누군가 접속 중", p.accent_text, p.accent_soft),
        }
    }

    fn nav_item(&self, ui: &mut Ui, p: &Palette, page: Page, label: &str) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::click());
        let on = self.page == page;
        let sel = super::anim::hover(ui.ctx(), resp.id.with("on"), on);
        let hv = super::anim::hover(ui.ctx(), resp.id.with("hv"), resp.hovered() && !on);
        if hv > 0.0 {
            ui.painter().rect_filled(rect, w::radius(12), p.card_hover.gamma_multiply(hv));
        }
        if sel > 0.0 {
            ui.painter().rect_filled(rect, w::radius(12), p.accent_soft.gamma_multiply(sel));
        }
        let color = p.text.lerp_to_gamma(p.accent_text, sel);
        let c = egui::pos2(rect.left() + 26.0, rect.center().y);
        match page {
            Page::Devices => w::icon_monitor(ui.painter(), c, 22.0, color),
            Page::Settings => w::icon_gear(ui.painter(), c, 22.0, color),
            Page::About => w::icon_info(ui.painter(), c, 22.0, color),
        }
        ui.painter().text(
            egui::pos2(rect.left() + 48.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            bold_font(15.0),
            color,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(rect, w::radius(12), egui::Stroke::new(2.0, p.accent), egui::StrokeKind::Inside);
        }
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    pub(super) fn theme_button(&mut self, ui: &mut Ui, p: &Palette) {
        let dark = p.dark;
        let tip = if dark { "라이트 테마로 바꾸기" } else { "다크 테마로 바꾸기" };
        let bg = if p.dark { p.card } else { p.card };
        let resp = w::icon_button(ui, p, tip, |painter, c, s, color| {
            if dark { w::icon_sun(painter, c, s, color) } else { w::icon_moon(painter, c, s, color, bg) }
        });
        if resp.clicked() {
            self.settings.theme = if dark { ThemeChoice::Light } else { ThemeChoice::Dark };
        }
    }

    /// 새 버전 알림 막대(연결이 있으면 끊긴다고 덧붙인다).
    fn update_notice(&mut self, ui: &mut Ui, p: &Palette, st: &State) {
        let busy = st.sharing() == Sharing::InUse || matches!(st.conn, Conn::Connected { .. });
        // 자동 업데이트가 연결이 끝나기를 기다리는 중인가(방금 받은 버전이 또 나온 경우는 자동으로 하지 않는다).
        let waiting = self.settings.auto_update
            && matches!(crate::update::status(), crate::update::Status::Available(l) if l.version != self.settings.update_done);
        let warn = match (busy, waiting) {
            (true, true) => " 연결이 끝나면 알아서 업데이트해요. 지금 누르면 연결이 잠깐 끊겼다가 다시 켜져요.",
            (true, false) => " 지금 연결이 있어서, 업데이트하면 잠깐 끊겼다가 다시 켜져요.",
            (false, _) => "",
        };
        update_banner(ui, p, warn);
    }

    /// 오류와 안내 막대.
    fn notices(&mut self, ui: &mut Ui, p: &Palette, st: &State) {
        self.update_notice(ui, p, st);
        if let Some(e) = &st.conn_error {
            if w::banner(ui, p, p.danger, p.danger_soft, e, true) {
                self.core.clear_conn_error();
            }
        }
        if let Some(e) = &st.share_error {
            if w::banner(ui, p, p.danger, p.danger_soft, e, true) {
                self.core.clear_share_error();
            }
        }
        if let Some(e) = &st.list_error {
            let msg = format!("계정 서버에서 목록을 받지 못하고 있어요. 계속 다시 시도해요. ({e})");
            let tail = if e.contains("응답") {
                " 저장된 로그인 정보가 맞지 않으면 로그아웃 후 다시 로그인해 보세요."
            } else {
                ""
            };
            w::banner(ui, p, p.warn, p.warn_soft, &(msg + tail), false);
        }
        if let Conn::Connected { name, info, cancel, .. } = &st.conn {
            w::card(ui, p, |ui| {
                ui.horizontal(|ui| {
                    let check = super::anim::appear(ui.ctx(), "check", 0.1, 0.45);
                    w::icon_badge(ui, 44.0, p.ok_soft, |painter, c, s| w::icon_check(painter, c, s, p.ok, check));
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        w::title(ui, p, &format!("{name}에 연결되어 있어요"));
                        let how = if info.relay { "서버 중계" } else { "직접 연결" };
                        let view = if info.view_only { " · 보기 전용" } else { "" };
                        w::muted(
                            ui,
                            p,
                            &format!(
                                "{how} · {}x{} · {}fps{view}   원격 화면 창에서 조작하세요. 창을 닫으면 끝나요.",
                                info.width, info.height, info.fps
                            ),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if w::button(ui, p, Kind::Danger, "연결 끊기").clicked() {
                            cancel.store(true, Ordering::SeqCst);
                        }
                    });
                });
            });
        }
    }

    // ================= 내 PC =================

    fn devices_page(&mut self, ui: &mut Ui, p: &Palette, st: &State) {
        self.this_pc_card(ui, p, st);

        let me_dev = st.me.as_ref().map(|m| m.device);
        let others: Vec<&Device> = st.devices.iter().filter(|d| Some(d.id) != me_dev).collect();
        let query = self.search.trim().to_lowercase();
        let shown: Vec<&Device> =
            others.iter().copied().filter(|d| query.is_empty() || d.name.to_lowercase().contains(&query)).collect();

        ui.horizontal(|ui| {
            w::title(ui, p, "연결할 PC");
            w::muted(ui, p, &format!("{}대", others.len()));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if w::button_sized(ui, p, Kind::Secondary, "새로고침", true, vec2(0.0, 36.0)).clicked() {
                    self.core.refresh();
                }
                if let Some(at) = st.devices_at {
                    w::muted(ui, p, &format!("{}초 전 갱신", at.elapsed().as_secs()));
                }
                if others.len() > 4 {
                    ui.add_sized(
                        vec2(200.0, 36.0),
                        egui::TextEdit::singleline(&mut self.search)
                            .hint_text(RichText::new("이름으로 찾기").color(p.muted))
                            .margin(Margin::symmetric(12, 8)),
                    );
                }
            });
        });

        if st.devices_at.is_none() && st.list_error.is_none() {
            w::card(ui, p, |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(18.0).color(p.accent));
                    w::muted(ui, p, "내 PC 목록을 불러오는 중이에요...");
                });
            });
            return;
        }
        if others.is_empty() {
            w::card(ui, p, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(14.0);
                    w::icon_badge(ui, 64.0, p.accent_soft, |painter, c, s| w::icon_monitor(painter, c, s, p.accent));
                    ui.add_space(4.0);
                    w::title(ui, p, "아직 연결할 다른 PC가 없어요");
                    ui.add(
                        egui::Label::new(
                            RichText::new("다른 PC에서 Skylane을 켜고 이 계정으로 로그인하면 여기에 나타나요.\n조작당할 PC는 '다른 PC에서 접속 허용'이 켜져 있어야 해요.")
                                .size(14.0)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                    ui.add_space(14.0);
                });
            });
            return;
        }
        if shown.is_empty() {
            w::muted(ui, p, "찾는 이름의 PC가 없어요.");
        }
        let busy = !matches!(st.conn, Conn::Idle);
        for d in shown {
            self.device_card(ui, p, d, busy);
        }
    }

    fn this_pc_card(&mut self, ui: &mut Ui, p: &Palette, st: &State) {
        let name = self.settings.display_name();
        w::card(ui, p, |ui| {
            ui.horizontal(|ui| {
                w::icon_badge(ui, 52.0, p.accent_soft, |painter, c, s| w::icon_monitor(painter, c, s, p.accent));
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 5.0;
                    ui.horizontal(|ui| {
                        w::title(ui, p, &name);
                        w::pill(ui, "이 PC", p.accent_text, p.accent_soft);
                    });
                    ui.horizontal(|ui| {
                        let (t, fg, bg) = self.sharing_label(p, st);
                        w::status_pill_live(ui, t, fg, bg, fg == p.ok);
                        let engine = st.engine();
                        if !engine.is_empty() {
                            w::muted(ui, p, &format!("압축: {engine}"));
                        }
                    });
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut on = st.host.is_some();
                    let changed = w::toggle(ui, p, &mut on).changed();
                    ui.label(RichText::new("다른 PC에서 접속 허용").size(14.5).color(p.text));
                    if changed {
                        self.core.set_sharing(on);
                    }
                });
            });
            w::muted(
                ui,
                p,
                if st.host.is_some() {
                    "이 PC가 목록에 보여요. 같은 아이디로 로그인한 PC에서 이 PC를 골라 조작할 수 있어요."
                } else {
                    "꺼져 있어서 다른 PC에서 이 PC를 고를 수 없어요."
                },
            );
            if st.host.is_some() && !self.settings.same_sharing(&self.host_applied) {
                ui.add_space(4.0);
                Frame::new().fill(p.warn_soft).corner_radius(w::radius(12)).inner_margin(Margin::symmetric(14, 10)).show(
                    ui,
                    |ui| {
                        ui.set_min_width(ui.available_width());
                        egui::Sides::new().shrink_left().show(
                            ui,
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "공유 설정(이름, 화질 등)이 바뀌었어요. 적용하면 공유가 잠깐 다시 시작돼요.",
                                        )
                                        .size(14.0)
                                        .color(p.warn),
                                    )
                                    .wrap(),
                                );
                            },
                            |ui| {
                                if w::button_sized(ui, p, Kind::Primary, "지금 적용", true, vec2(0.0, 34.0)).clicked() {
                                    self.core.restart_sharing();
                                }
                            },
                        );
                    },
                );
            }
        });
    }

    fn device_card(&mut self, ui: &mut Ui, p: &Palette, d: &Device, busy: bool) {
        let resp = Frame::new()
            .fill(p.card)
            .stroke(egui::Stroke::new(1.0, p.border))
            .corner_radius(w::radius(16))
            .inner_margin(Margin::symmetric(18, 14))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (fill, fg) = if d.hosting { (p.accent_soft, p.accent) } else { (p.field, p.muted) };
                    w::icon_badge(ui, 48.0, fill, |painter, c, s| w::icon_monitor(painter, c, s, fg));
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(RichText::new(&d.name).font(bold_font(16.0)).color(if d.hosting { p.text } else { p.muted }));
                        let sub = if !d.hosting {
                            "꺼져 있거나 프로그램이 닫혀 있어요"
                        } else if d.same_net {
                            "같은 네트워크에 있어요 · 빠르게 연결돼요"
                        } else {
                            "인터넷으로 연결해요"
                        };
                        w::muted(ui, p, sub);
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if d.hosting {
                            let r = w::button_sized(ui, p, Kind::Primary, "연결", !busy, vec2(96.0, 40.0));
                            let r = if busy { r.on_hover_text("이미 다른 PC에 연결 중이에요") } else { r };
                            if r.clicked() {
                                self.core.connect(d.clone());
                            }
                        } else {
                            w::pill(ui, "꺼짐", p.muted, p.field);
                        }
                    });
                });
            });
        if resp.response.hovered() && d.hosting {
            ui.painter().rect_stroke(
                resp.response.rect,
                w::radius(16),
                egui::Stroke::new(1.5, p.accent),
                egui::StrokeKind::Inside,
            );
        }
    }

    /// 연결하는 동안 뜨는 대화상자.
    fn connect_dialog(&mut self, ctx: &egui::Context, p: &Palette, st: &State) {
        let Conn::Connecting { name, cancel } = &st.conn else { return };
        #[allow(deprecated)]
        let modal_id = egui::Id::new("connecting");
        egui::Modal::new(modal_id).backdrop_color(egui::Color32::from_black_alpha(if p.dark { 150 } else { 90 })).show(
            ctx,
            |ui| {
                ui.set_width(380.0);
                ui.vertical_centered(|ui| {
                    ui.add_space(6.0);
                    ui.add(egui::Spinner::new().size(36.0).color(p.accent));
                    ui.add_space(6.0);
                    w::title(ui, p, &format!("{name}에 연결하는 중이에요"));
                    ui.add(
                        egui::Label::new(
                            RichText::new("같은 네트워크면 바로, 아니면 인터넷으로 연결해요.\n최대 10초쯤 걸려요.")
                                .size(14.0)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                    ui.add_space(10.0);
                    if w::button_sized(ui, p, Kind::Secondary, "취소", true, vec2(140.0, 40.0)).clicked() {
                        cancel.store(true, Ordering::SeqCst);
                        if self.core.is_demo() {
                            self.core.disconnect();
                        }
                    }
                    ui.add_space(4.0);
                });
            },
        );
    }

    // ================= 설정 =================

    fn settings_page(&mut self, ui: &mut Ui, p: &Palette, st: &State) {
        // 화면
        self.section(ui, p, "화면", |app, ui| {
            let mut i = match app.settings.theme {
                ThemeChoice::System => 0,
                ThemeChoice::Light => 1,
                ThemeChoice::Dark => 2,
            };
            w::row(ui, p, "테마", "밝은 화면, 어두운 화면, 또는 Windows 설정을 따라가요", |ui| {
                if w::segmented(ui, p, &mut i, &["시스템", "라이트", "다크"]) {
                    app.settings.theme = [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark][i];
                }
            });
            w::divider(ui, p);
            let mut s = app.settings.text_size as usize;
            w::row(ui, p, "글자 크기", "앱 전체의 글자와 버튼이 함께 커지고 작아져요", |ui| {
                if w::segmented(ui, p, &mut s, &["작게", "보통", "크게", "아주 크게"]) {
                    app.settings.text_size = s as u8;
                }
            });
        });

        // 이 PC 공유
        self.section(ui, p, "이 PC 공유 (조작당하는 쪽)", |app, ui| {
            w::row(ui, p, "PC 이름", "다른 PC의 목록에 이 이름으로 보여요", |ui| {
                let hint = crate::account::computer_name();
                ui.add_sized(
                    vec2(240.0, 40.0),
                    egui::TextEdit::singleline(&mut app.settings.pc_name)
                        .hint_text(RichText::new(hint).color(p.muted))
                        .margin(Margin::symmetric(12, 10))
                        .text_color(p.text),
                );
            });
            w::divider(ui, p);
            w::row(ui, p, "공유할 모니터", "모니터가 여러 개면 어느 화면을 보여 줄지 골라요", |ui| {
                let label = match app.settings.monitor {
                    None => "주 모니터".to_string(),
                    Some(crate::capture::ALL_MONITORS) => "모든 모니터".to_string(),
                    Some(i) => app.monitors.get(i).cloned().unwrap_or_else(|| format!("모니터 {i}")),
                };
                egui::ComboBox::from_id_salt("monitor").selected_text(label).width(260.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut app.settings.monitor, None, "주 모니터");
                    if app.monitors.len() > 1 {
                        ui.selectable_value(&mut app.settings.monitor, Some(crate::capture::ALL_MONITORS), "모든 모니터");
                    }
                    for (i, m) in app.monitors.iter().enumerate() {
                        ui.selectable_value(&mut app.settings.monitor, Some(i), m.as_str());
                    }
                });
            });
            w::divider(ui, p);
            let presets = [5u32, 10, 20, 40];
            let mut q = presets.iter().position(|v| *v == app.settings.mbps).unwrap_or(1);
            w::row(
                ui,
                p,
                "화질",
                "높을수록 선명하지만 회선을 더 써요. 느린 인터넷이면 낮추세요. 숫자는 초당 보내는 양(Mbps)이에요",
                |ui| {
                    if w::segmented(ui, p, &mut q, &["절약 5", "보통 10", "선명 20", "최고 40"]) {
                        app.settings.mbps = presets[q];
                    }
                },
            );
            w::divider(ui, p);
            let fps_list = [30u32, 60, 75, 120];
            let mut f = fps_list.iter().position(|v| *v == app.settings.fps).unwrap_or(1);
            w::row(ui, p, "초당 화면 수", "높을수록 부드럽지만 컴퓨터와 회선을 더 써요", |ui| {
                if w::segmented(ui, p, &mut f, &["30", "60", "75", "120"]) {
                    app.settings.fps = fps_list[f];
                }
            });
            w::divider(ui, p);
            let mut gpu = !app.settings.software;
            w::row(
                ui,
                p,
                "그래픽카드로 압축",
                "켜면 훨씬 빨라요. 화면이 이상하거나 오류가 나면 꺼 보세요",
                |ui| {
                    if w::toggle(ui, p, &mut gpu).changed() {
                        app.settings.software = !gpu;
                    }
                },
            );
            if st.host.is_some() && !app.settings.same_sharing(&app.host_applied) {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    w::muted(ui, p, "바뀐 값은 공유를 다시 시작해야 적용돼요.");
                    if w::button_sized(ui, p, Kind::Primary, "지금 적용", true, vec2(0.0, 34.0)).clicked() {
                        app.core.restart_sharing();
                    }
                });
            }
        });

        // 연결
        self.section(ui, p, "다른 PC에 연결할 때 (조작하는 쪽)", |app, ui| {
            w::row(ui, p, "보기만 하기", "마우스와 키보드를 보내지 않고 화면만 봐요", |ui| {
                w::toggle(ui, p, &mut app.settings.view_only);
            });
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "서버를 거쳐서만 연결",
                "직접 연결을 시도하지 않아요. 문제를 가릴 때만 쓰세요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.force_relay);
                },
            );
            w::divider(ui, p);
            w::row(ui, p, "원격 PC 소리 듣기", "원격 PC에서 나는 소리를 이 PC 스피커로 들어요", |ui| {
                w::toggle(ui, p, &mut app.settings.remote_audio);
            });
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "클립보드 함께 쓰기",
                "한쪽에서 복사한 글자와 그림을 다른 쪽에서 붙여 넣을 수 있어요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.clipboard_sync);
                },
            );
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "모니터 탭 보이기",
                "원격 화면 위쪽 줄에 모니터 탭이 보여요. 원격 화면에서 숨기거나 보이면 그대로 기억해요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.show_tabs);
                },
            );
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "속도 정보 보이기",
                "초당 화면 수, 지연 시간 같은 숫자를 탭 줄에 보여요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.show_stats);
                },
            );
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "모니터 탭을 숨겨도 속도 정보 보이기",
                "끄면 모니터 탭을 숨긴 얇은 위쪽 줄에는 속도 정보를 보이지 않아요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.stats_always);
                },
            );
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "선명하게 크기 조절",
                "원격 화면이 창이나 모니터 크기와 다를 때 글자 가장자리를 더 또렷하게 줄여요. 그래픽카드를 조금 더 써요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.sharp_scale);
                },
            );
            w::divider(ui, p);
            let mut lv = (app.settings.sharp_level as usize).min(3);
            w::row(ui, p, "선명도", "높일수록 글자 가장자리가 또렷해져요. 너무 높이면 테두리가 하얗게 번질 수 있어요. 위의 선명하게 크기 조절을 켜야 적용돼요", |ui| {
                if w::segmented(ui, p, &mut lv, &["기본", "조금 더", "더", "최대"]) {
                    app.settings.sharp_level = lv as u32;
                }
            });
        });

        self.files_section(ui, p);

        self.hotkeys_section(ui, p);

        // 일반
        self.section(ui, p, "일반", |app, ui| {
            let mut auto = app.autostart;
            w::row(
                ui,
                p,
                "Windows를 켜면 자동으로 실행",
                "작업 표시줄 알림 영역에서 조용히 시작해요. 프로그램 파일을 옮기면 다시 켜 주세요",
                |ui| {
                    if w::toggle(ui, p, &mut auto).changed() {
                        match sys::set_autostart(auto, app.settings.run_as_admin) {
                            Ok(()) => app.autostart = auto,
                            Err(e) => app.note = Some(friendly(&e)),
                        }
                    }
                },
            );
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "새 버전 자동 업데이트",
                "켤 때와 6시간마다 새 버전을 확인해서, 있으면 알아서 받아 바꾸고 다시 켜요. 원격 연결 중이면 끝난 뒤에 해요. 끄면 알림만 띄워요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.auto_update);
                },
            );
            w::divider(ui, p);
            let mut admin = app.settings.run_as_admin;
            let elevated = sys::is_elevated();
            w::row(
                ui,
                p,
                "관리자 권한으로 실행",
                if elevated {
                    "지금 관리자 권한으로 실행 중이에요. 다른 PC에서 이 PC의 작업 관리자 같은 관리자 권한 창도 조작할 수 있어요"
                } else {
                    "켜면 다른 PC에서 이 PC의 작업 관리자 같은 관리자 권한 창도 조작할 수 있어요. 켤 때 이 PC 화면에서 권한 확인을 한 번 눌러야 해요"
                },
                |ui| {
                    if w::toggle(ui, p, &mut admin).changed() {
                        app.set_run_as_admin(admin);
                    }
                },
            );
            w::divider(ui, p);
            let mut uac = app.uac_visible;
            let uac_desc = match (app.uac_visible, elevated) {
                (true, true) => {
                    "UAC 창이 보통 화면에 떠서 다른 PC에서도 보고 누를 수 있어요. 끄면 Windows 기본(보안 데스크톱)으로 돌아가요"
                }
                (true, false) => "UAC 창이 보통 화면에 떠서 다른 PC에서도 보여요. 누르려면 위의 '관리자 권한으로 실행'도 켜 주세요",
                (false, _) => {
                    "켜면 UAC 창이 보안 데스크톱 대신 보통 화면에 떠서 다른 PC에서도 보고 누를 수 있어요. '예'를 눌러야 허락되는 것은 \
                     그대로지만, 이 PC의 다른 프로그램도 그 창을 볼 수 있어 덜 안전해요. 이 PC 전체의 Windows 설정이라 관리자 권한으로 \
                     실행 중일 때만 바꿀 수 있어요"
                }
            };
            w::row(ui, p, "권한 확인(UAC) 창을 원격에서 보이기", uac_desc, |ui| {
                if w::toggle(ui, p, &mut uac).changed() {
                    app.set_uac_visible(uac);
                }
            });
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "창을 닫으면 알림 영역에 남기",
                "끄면 창을 닫을 때 프로그램도 끝나요. 켜 두면 이 PC가 계속 목록에 보여요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.close_to_tray);
                },
            );
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "움직임 효과",
                "화면이 바뀔 때 부드럽게 나타나고 움직여요. 끄면 바로바로 바뀌어요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.animations);
                },
            );
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "로그인하면 바로 이 PC 공유",
                "프로그램을 켜면 따로 누르지 않아도 다른 PC에서 접속할 수 있어요",
                |ui| {
                    w::toggle(ui, p, &mut app.settings.share_on_start);
                },
            );
            if let Some(n) = app.note.clone() {
                ui.add_space(6.0);
                if w::banner(ui, p, p.danger, p.danger_soft, &n, true) {
                    app.note = None;
                }
            }
        });

        // 계정
        self.section(ui, p, "계정", |app, ui| {
            if let Some(me) = &st.me {
                w::row(ui, p, "아이디", &format!("서버: {}", me.server_text), |ui| {
                    ui.label(RichText::new(&me.id).font(bold_font(15.0)).color(p.text));
                });
                // 주소 파일에 서버를 여럿 적어 뒀으면(예: 로컬, 외부) 로그인한 채로 바꿔 쓴다.
                let now = app.login.servers.iter().position(|s| s.addr == me.server_text);
                if let (Some(mut idx), true) = (now, app.login.servers.len() >= 2) {
                    w::divider(ui, p);
                    let names: Vec<String> = app.login.servers.iter().map(|s| s.name.clone()).collect();
                    let labels: Vec<&str> = names.iter().map(String::as_str).collect();
                    let mut picked = None;
                    w::row(
                        ui,
                        p,
                        "계정 서버",
                        "서버와 같은 네트워크에 있을 때와 밖에 있을 때 쓰는 주소를 골라요. 다시 로그인하지 않아도 되고, 이 PC 공유는 잠깐 꺼졌다 켜져요",
                        |ui| {
                            if w::segmented(ui, p, &mut idx, &labels) {
                                picked = Some(idx);
                            }
                        },
                    );
                    if let Some(i) = picked {
                        app.switch_server(i);
                    }
                    if let Some(err) = &st.switch_error {
                        ui.add_space(6.0);
                        if w::banner(ui, p, p.danger, p.danger_soft, err, true) {
                            app.core.clear_switch_error();
                        }
                    }
                }
            }
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "로그아웃",
                "이 PC에 저장된 로그인 정보를 지우고 공유를 멈춰요. 비밀번호는 저장되어 있지 않아요",
                |ui| {
                    if w::button(ui, p, Kind::Danger, "로그아웃").clicked() {
                        app.core.logout();
                    }
                },
            );
            w::divider(ui, p);
            w::muted(ui, p, &format!("설정 파일: {}", super::settings::Settings::path().display()));
        });
    }

    /// 스크롤되는 본문(페이지 내용). 설정 화면이면 지금 어느 구역이 보이는지도 살핀다.
    fn page_scroll(&mut self, ui: &mut Ui, p: &Palette, st: &State, title: &str) {
        let avail = ui.available_width();
        let pad = ((avail - MAX_CONTENT) / 2.0).max(0.0);
        let out = egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.add_space(pad);
                ui.vertical(|ui| {
                    ui.set_width(MAX_CONTENT.min(avail));
                    ui.spacing_mut().item_spacing.y = 14.0;
                    self.notices(ui, p, st);
                    let page = self.page;
                    if page != Page::Settings {
                        self.capture = None;
                        self.key_note = None;
                    }
                    super::anim::reveal(ui, ("page", title), 0.0, 10.0, |ui| match page {
                        Page::Devices => self.devices_page(ui, p, st),
                        Page::Settings => self.settings_page(ui, p, st),
                        Page::About => self.about_page(ui, p),
                    });
                    ui.add_space(20.0);
                });
            });
        });
        if self.page == Page::Settings {
            // 눌러서 옮기는 동안은 누른 구역을 밝게 두고, 사용자가 직접 스크롤하거나 마우스를 누르면 풀어 준다.
            let ctx = ui.ctx().clone();
            if ctx.input(|i| i.smooth_scroll_delta.y != 0.0 || i.pointer.any_down()) {
                self.nav_hold = None;
            }
            let n = SETTINGS_NAV.len();
            let top = out.inner_rect.top();
            let max = (out.content_size.y - out.inner_rect.height()).max(0.0);
            let active = match self.nav_hold {
                Some(h) => h,
                // 맨 아래까지 내려왔으면 마지막 구역(짧아서 맨 위까지 못 올라오는 구역 때문에).
                None if max > 0.0 && out.state.clamped_offset().y >= max - 2.0 => n - 1,
                None => (0..n).rev().find(|&i| self.section_tops[i] <= top + 48.0).unwrap_or(0),
            };
            if active != self.settings_active {
                self.settings_active = active;
                ctx.request_repaint();
            }
        }
    }

    /// 설정 화면 바로 가기. 누르면 그 구역으로 부드럽게 내려간다. `compact`면 가로 줄(좁은 창).
    fn settings_nav(&mut self, ui: &mut Ui, p: &Palette, compact: bool) {
        let mut go = None;
        if compact {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                for (i, (_, short)) in SETTINGS_NAV.iter().enumerate() {
                    if w::nav_link(ui, p, short, self.settings_active == i, false).clicked() {
                        go = Some(i);
                    }
                }
            });
        } else {
            ui.add_space(4.0);
            ui.label(RichText::new("바로 가기").font(bold_font(13.0)).color(p.muted));
            ui.add_space(2.0);
            ui.spacing_mut().item_spacing.y = 4.0;
            for (i, (_, short)) in SETTINGS_NAV.iter().enumerate() {
                if w::nav_link(ui, p, short, self.settings_active == i, true).clicked() {
                    go = Some(i);
                }
            }
        }
        if let Some(i) = go {
            self.scroll_to = Some(i);
            self.settings_active = i;
            self.nav_hold = Some(i);
        }
    }

    /// 파일을 받을 때 저장할 곳: 이 PC(원격에서 받은 파일)와 원격 PC(이 PC에서 보낸 파일).
    fn files_section(&mut self, ui: &mut Ui, p: &Palette) {
        // 폴더 고르기 창이 끝났으면 결과를 받는다(창은 따로 스레드에서 떠 있다).
        if let Some(rx) = &self.folder_pick {
            match rx.try_recv() {
                Ok(picked) => {
                    self.folder_pick = None;
                    if let Some(dir) = picked {
                        self.settings.download_dir = dir.to_string_lossy().into_owned();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => ui.ctx().request_repaint_after(std::time::Duration::from_millis(120)),
                Err(_) => self.folder_pick = None,
            }
        }
        self.section(ui, p, "파일 전송 저장 위치", |app, ui| {
            let custom = app.settings.download_dir.trim().to_string();
            w::row(
                ui,
                p,
                "받은 파일 저장 폴더",
                "원격 PC에서 받은 파일이 이 PC의 어느 폴더에 저장될지 정해요. 정하지 않으면 바탕화면에 저장돼요",
                |ui| {
                    let text = if app.folder_pick.is_some() {
                        "폴더를 고르는 중...".to_string()
                    } else if custom.is_empty() {
                        "바탕화면 (기본)".to_string()
                    } else {
                        shorten_path(&custom, 30)
                    };
                    if w::keycap(ui, p, &text, app.folder_pick.is_some(), custom.is_empty()).clicked() && app.folder_pick.is_none() {
                        let (tx, rx) = std::sync::mpsc::channel();
                        std::thread::spawn(move || {
                            let _ = tx.send(crate::files::pick_folder_on_top("받은 파일을 저장할 폴더 고르기 - Skylane"));
                        });
                        app.folder_pick = Some(rx);
                    }
                    if !custom.is_empty() && w::small_button(ui, p, "기본값").clicked() {
                        app.settings.download_dir.clear();
                    }
                },
            );
            w::divider(ui, p);
            w::row(
                ui,
                p,
                "원격 PC로 보낸 파일 저장 위치",
                "이 PC에서 보낸 파일이 원격 PC의 어느 폴더에 저장될지 정해요. 원격 PC 안의 전체 경로(예: D:\\Work)를 쓰세요. 정하지 않으면 원격 PC의 바탕화면이에요",
                |ui| {
                    let r = ui.add_sized(
                        vec2(280.0, 40.0),
                        egui::TextEdit::singleline(&mut app.upload_edit)
                            .hint_text(RichText::new("원격 PC 바탕화면 (기본)").color(p.muted))
                            .margin(Margin::symmetric(12, 10))
                            .text_color(p.text),
                    );
                    if r.lost_focus() {
                        // 입력을 마쳤다(Enter, 다른 곳을 누름): 설정에 넣는다.
                        let v = app.upload_edit.trim().to_string();
                        app.upload_edit = v.clone();
                        if v != app.settings.upload_dir {
                            app.settings.upload_dir = v;
                        }
                    } else if !r.has_focus() && app.upload_edit != app.settings.upload_dir {
                        // 입력 중이 아니면 설정(원격 화면 메뉴에서 고른 값 포함)을 그대로 보인다.
                        app.upload_edit = app.settings.upload_dir.clone();
                    }
                    if !app.settings.upload_dir.is_empty() && w::small_button(ui, p, "기본값").clicked() {
                        app.settings.upload_dir.clear();
                        app.upload_edit.clear();
                    }
                },
            );
            w::divider(ui, p);
            ui.add(
                egui::Label::new(
                    RichText::new("연결 중에는 원격 화면 메뉴의 '보낸 파일 저장 위치 정하기'로, 원격 PC 화면에 뜨는 폴더 창에서 고를 수도 있어요.")
                        .size(13.5)
                        .color(p.muted),
                )
                .wrap(),
            );
        });
    }

    /// 원격 화면 단축키 고르기. 칸을 누르고 원하는 키 조합을 누르면 정해지고, 열려 있는 원격 화면에도 바로 적용돼요.
    fn hotkeys_section(&mut self, ui: &mut Ui, p: &Palette) {
        use crate::hotkey::{Capture, Hotkeys, KeyAction, Pressed};
        let mut keys = self.settings.hotkeys();
        let mut changed = false;
        // 키를 기다리는 중이면 읽는다. 이 프로그램 창이 앞에 있을 때만 읽는다(다른 창에서 친 키를 잘못 잡지 않게).
        if let Some((action, cap)) = self.capture.as_mut() {
            let action = *action;
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
            if ui.ctx().input(|i| i.focused) {
                match cap.poll() {
                    Some(Pressed::Cancel) => {
                        self.capture = None;
                        self.key_note = None;
                    }
                    Some(Pressed::Clear) => {
                        keys.set(action, None);
                        changed = true;
                        self.capture = None;
                        self.key_note = None;
                    }
                    Some(Pressed::Key(k)) => match action.check(k) {
                        Err(why) => self.key_note = Some(why.to_string()),
                        Ok(()) => match keys.owner_of(k, action) {
                            Some(other) => {
                                self.key_note = Some(format!("{}는 이미 '{}'에 쓰고 있어요", k.label(), other.title()));
                            }
                            None => {
                                keys.set(action, Some(k));
                                changed = true;
                                self.capture = None;
                                self.key_note = None;
                            }
                        },
                    },
                    None => {}
                }
            }
        }
        self.section(ui, p, "원격 화면 단축키", |app, ui| {
            // 긴 글은 줄을 바꿔야 한다(안 바꾸면 카드가 옆으로 늘어난다).
            let wrap = |ui: &mut Ui, text: &str| {
                ui.add(egui::Label::new(RichText::new(text).size(13.5).color(p.muted)).wrap());
            };
            wrap(
                ui,
                "칸을 누른 다음 원하는 키 조합을 누르세요. Ctrl이나 Alt가 꼭 들어가야 해요(원격 PC 한/영 전환은 한/영 키 하나도 돼요). Esc는 그만두기, Backspace는 단축키 없애기예요. 원격 화면이 열려 있어도 바로 적용돼요.",
            );
            for a in KeyAction::ALL {
                w::divider(ui, p);
                let capturing = app.capture.as_ref().is_some_and(|(c, _)| *c == a);
                w::row(ui, p, a.title(), a.desc(), |ui| {
                    let current = keys.get(a);
                    let text = if capturing {
                        "키를 누르세요...".to_string()
                    } else {
                        current.map(|k| k.label()).unwrap_or_else(|| "없음".to_string())
                    };
                    if w::keycap(ui, p, &text, capturing, current.is_none()).clicked() {
                        app.capture = Some((a, Capture::begin()));
                        app.key_note = None;
                    }
                    if capturing {
                        if w::small_button(ui, p, "취소").clicked() {
                            app.capture = None;
                            app.key_note = None;
                        }
                    } else if current != a.default_key() && w::small_button(ui, p, "기본값").clicked() {
                        keys.reset(a);
                        changed = true;
                    }
                });
            }
            w::divider(ui, p);
            if let Some(note) = &app.key_note {
                ui.add(egui::Label::new(RichText::new(note).size(13.5).color(p.danger)).wrap());
            } else {
                wrap(
                    ui,
                    "고정 단축키: Ctrl+Alt+Shift+숫자는 그 번호의 모니터, 0은 모든 모니터. 전체 화면에서 Alt+Tab과 Windows 키는 원격 PC로만 가요.",
                );
            }
            if w::small_button(ui, p, "모두 기본값으로").clicked() {
                keys = Hotkeys::default();
                changed = true;
                app.capture = None;
                app.key_note = None;
            }
        });
        if changed {
            self.settings.hotkeys = keys.to_map();
        }
    }

    fn section(&mut self, ui: &mut Ui, p: &Palette, name: &str, body: impl FnOnce(&mut App, &mut Ui)) {
        // 바로 가기를 눌렀으면 이 구역이 위에 오게 스크롤하고, 이 구역이 화면 어디에 그려지는지 기억해 둔다.
        if let Some(i) = SETTINGS_NAV.iter().position(|(n, _)| *n == name) {
            let at = ui.cursor().min;
            if self.scroll_to == Some(i) {
                self.scroll_to = None;
                ui.scroll_to_rect(egui::Rect::from_min_size(at - vec2(0.0, 8.0), vec2(1.0, 1.0)), Some(Align::TOP));
            }
            self.section_tops[i] = at.y;
        }
        ui.add_space(2.0);
        ui.label(RichText::new(name).font(bold_font(14.0)).color(p.muted));
        w::card(ui, p, |ui| {
            ui.spacing_mut().item_spacing.y = 12.0;
            body(self, ui);
        });
    }

    // ================= 정보 =================

    fn about_page(&mut self, ui: &mut Ui, p: &Palette) {
        w::card(ui, p, |ui| {
            ui.horizontal(|ui| {
                w::app_logo(ui, 64.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(RichText::new("Skylane").font(bold_font(22.0)).color(p.text));
                    ui.horizontal(|ui| {
                        w::muted(ui, p, &format!("버전 {} · R&D 시험판", env!("CARGO_PKG_VERSION")));
                        let label = if self.show_notes { "릴리즈 노트 닫기" } else { "릴리즈 노트" };
                        if w::small_button(ui, p, label).clicked() {
                            self.show_notes = !self.show_notes;
                        }
                    });
                    w::muted(ui, p, "파일 하나로 어디서든 실행하는 포터블 원격 제어");
                    w::muted(ui, p, "새 버전이 나오면 화면 위에 알림이 떠요(켤 때와 6시간마다 확인해요).");
                });
            });
        });
        if self.show_notes {
            ui.label(RichText::new("릴리즈 노트").font(bold_font(14.0)).color(p.muted));
            for r in super::release_notes::RELEASES {
                w::card(ui, p, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("버전 {}", r.version)).font(bold_font(16.0)).color(p.text));
                        w::muted(ui, p, r.date);
                        if r.version == env!("CARGO_PKG_VERSION") {
                            w::pill(ui, "현재 버전", p.accent_text, p.accent_soft);
                        }
                    });
                    ui.label(RichText::new(r.title).font(bold_font(14.5)).color(p.text));
                    for l in r.items {
                        ui.horizontal_top(|ui| {
                            ui.label(RichText::new("•").color(p.accent));
                            ui.add(egui::Label::new(RichText::new(*l).size(14.5).color(p.text)).wrap());
                        });
                    }
                });
            }
        }
        let items: [(&str, &[&str]); 3] = [
            (
                "이렇게 연결돼요",
                &[
                    "서버가 같은 아이디의 PC 목록과 서로의 주소를 알려 줘요.",
                    "두 PC가 직접 연결을 먼저 시도하고, 안 되면 서버를 거쳐요.",
                    "화면은 그래픽카드로 압축해 보내서 지연이 짧아요.",
                ],
            ),
            (
                "안전하게 쓰려면",
                &[
                    "비밀번호는 서버로 보내지 않아요. 서버는 화면과 입력을 볼 수 없어요.",
                    "모든 패킷은 암호화돼요. 로그인 정보는 이 Windows 계정으로만 열 수 있게 저장돼요.",
                    "아이디와 비밀번호를 아는 사람은 켜진 내 PC를 조작할 수 있으니 비밀번호는 길게 정하세요.",
                    "본인 PC이거나 허락받은 PC에서만 쓰세요.",
                ],
            ),
            (
                "아직 안 되는 것",
                &[
                    "소리, 클립보드, 파일 전송, 상대 PC의 마우스 커서 모양.",
                    "잠금 화면과 Ctrl+Alt+Del 화면 조작. 권한 확인(UAC) 창은 설정 > 일반에서 켜야 원격에서 보여요.",
                    "두 PC 사이의 실제 인터넷 연결은 아직 충분히 시험하지 못했어요.",
                ],
            ),
        ];
        for (name, lines) in items {
            ui.label(RichText::new(name).font(bold_font(14.0)).color(p.muted));
            w::card(ui, p, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                for l in lines {
                    ui.horizontal_top(|ui| {
                        ui.label(RichText::new("•").color(p.accent));
                        ui.add(egui::Label::new(RichText::new(*l).size(14.5).color(p.text)).wrap());
                    });
                }
            });
        }
    }

    // ================= 화면 캡처(검증용) =================

    pub(super) fn shot_step(&mut self, ctx: &egui::Context) -> bool {
        let Some(shots) = self.shots.as_mut() else { return false };
        // 찍은 화면이 도착했으면 저장한다.
        let images: Vec<_> = shots.rx.try_iter().collect();
        for img in images {
            if let Some(Shot { name, .. }) = shots.plan.get(shots.idx) {
                let rgb: Vec<u32> =
                    img.pixels.iter().map(|c| ((c.r() as u32) << 16) | ((c.g() as u32) << 8) | c.b() as u32).collect();
                let path = shots.dir.join(format!("{name}.png"));
                let _ = crate::save_png(&path, img.width(), img.height(), &rgb);
                println!("저장: {} ({}x{})", path.display(), img.width(), img.height());
            }
            shots.idx += 1;
            shots.wait = 0;
            shots.asked = false;
        }
        let Some(shot) = shots.plan.get(shots.idx).cloned() else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return true;
        };
        shots.wait += 1;
        self.settings.theme = if shot.dark { ThemeChoice::Dark } else { ThemeChoice::Light };
        self.settings.text_size = shot.text;
        self.page = shot.page;
        // 화면 모양 확인용: 릴리즈 노트를 펼친 장면, 단축키 칸이 키를 기다리는 장면.
        self.show_notes = shot.name.ends_with("_notes");
        if shot.name.ends_with("_goto") {
            self.scroll_to = Some(4);
            self.nav_hold = Some(4);
        } else {
            self.nav_hold = None;
        }
        if shot.name.ends_with("_capture") {
            if self.capture.is_none() {
                self.capture = Some((crate::hotkey::KeyAction::Menu, crate::hotkey::Capture::begin()));
            }
        } else {
            self.capture = None;
        }
        self.force_login = shot.login;
        self.login.signup = shot.signup;
        self.search.clear();
        let shots = self.shots.as_mut().unwrap();
        if shots.wait == 1 {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(shot.size.0, shot.size.1)));
            (shot.setup)(&self.core);
        }
        if shots.wait >= 8 && !shots.asked {
            shots.asked = true;
            let (tx, repaint) = (shots.tx.clone(), ctx.clone());
            ctx.request_screenshot(move |img| {
                let _ = tx.send(img);
                repaint.request_repaint();
            });
        }
        ctx.request_repaint();
        true
    }
}

/// 새 버전 알림 막대(일반 앱과 서버 앱이 같이 쓴다). 새 버전이 있으면 '업데이트'와 '나중에', 받는 중이면 진행 안내,
/// 실패하면 이유를 보인다. `warn`은 새 버전 안내 뒤에 붙일 말(업데이트하면 무엇이 끊기는지).
pub(super) fn update_banner(ui: &mut Ui, p: &Palette, warn: &str) {
    use crate::update::{self, Status};
    let status = update::status();
    let (fg, bg, text) = match &status {
        Status::None | Status::Ready(_) => return,
        Status::Available(l) => {
            (p.accent_text, p.accent_soft, format!("새 버전 {}이 나왔어요(지금 {}).{warn}", l.version, env!("CARGO_PKG_VERSION")))
        }
        Status::Installing(v) => (p.accent_text, p.accent_soft, format!("새 버전 {v}을 받는 중이에요. 다 받으면 다시 켜져요.")),
        Status::Failed(e) => (p.danger, p.danger_soft, format!("업데이트하지 못했어요. {e}")),
    };
    Frame::new().fill(bg).corner_radius(w::radius(12)).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.add(egui::Label::new(RichText::new(&text).size(14.0).color(fg)).wrap());
            },
            |ui| match &status {
                Status::Available(l) => {
                    if w::button_sized(ui, p, Kind::Ghost, "나중에", true, vec2(0.0, 30.0)).clicked() {
                        update::dismiss();
                    }
                    if w::button_sized(ui, p, Kind::Primary, "업데이트", true, vec2(0.0, 30.0)).clicked() {
                        let ctx = ui.ctx().clone();
                        update::install(l.clone(), move || ctx.request_repaint());
                    }
                }
                Status::Failed(_) => {
                    if w::button_sized(ui, p, Kind::Ghost, "닫기", true, vec2(0.0, 30.0)).clicked() {
                        update::dismiss();
                    }
                }
                _ => {
                    ui.spinner();
                }
            },
        );
    });
    if matches!(status, Status::Installing(_)) {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
    }
}
