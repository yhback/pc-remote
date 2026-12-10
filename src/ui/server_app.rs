//! 서버판(Skylane Server)의 화면. 로그인 없이 계정 서버의 상태만 보여 주고 켜고 끈다.
//! 일반 Skylane(원격 조작하는 앱)과 아이콘, 창 제목, 설정 파일, 화면이 다르다.

use super::core::Core;
use super::settings::{Settings, ThemeChoice};
use super::theme::{self, Palette, bold_font};
use super::widgets::{self as w, Kind};
use super::{anim, sys, tray};
use anyhow::{Result, anyhow};
use eframe::egui::{self, Align, Frame, Layout, Margin, RichText, Ui, vec2};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[derive(Default)]
pub struct ServerOpts {
    /// 창 없이 알림 영역에서 조용히 시작한다(시작 프로그램용).
    pub minimized: bool,
    /// 화면 모양 확인용: 이 폴더에 장면을 저장하고 끝낸다.
    pub shots: Option<PathBuf>,
    /// 업데이트로 다시 켠 것: 앞서 실행 중이던 서버 앱이 끝나기를 기다렸다 자리를 잡는다.
    pub relaunch: bool,
}

/// 화면 캡처 진행 상태.
struct Shots {
    dir: PathBuf,
    /// (파일 이름, 다크인가, 글자 크기)
    plan: Vec<(&'static str, bool, u8)>,
    idx: usize,
    wait: u32,
    asked: bool,
    tx: std::sync::mpsc::Sender<Arc<egui::ColorImage>>,
    rx: std::sync::mpsc::Receiver<Arc<egui::ColorImage>>,
}

struct Info {
    st: super::core::State,
    running: bool,
    ready: bool,
    port: u16,
    accounts: usize,
    online: usize,
}

struct ServerApp {
    core: Core,
    settings: Settings,
    saved: Settings,
    theme_applied: Option<(ThemeChoice, u8)>,
    tray: Option<tray::ServerTray>,
    /// 알림 영역으로 바로 숨겨 시작하는 중이면 그 뒷정리(끝나면 None).
    hidden_start: Option<tray::HiddenStart>,
    autostart: bool,
    note: Option<String>,
    quitting: bool,
    shots: Option<Shots>,
}

pub fn run_server(opts: ServerOpts) -> Result<()> {
    let shooting = opts.shots.is_some();
    if opts.relaunch {
        if !sys::wait_for_instance(Duration::from_secs(15)) {
            sys::show_main_window();
            return Ok(());
        }
    } else if !shooting && sys::already_running() {
        if !opts.minimized {
            sys::show_main_window();
        }
        return Ok(());
    }
    if !shooting {
        // 지난 업데이트에서 옮겨 둔 옛 실행 파일을 지운다.
        crate::update::cleanup();
    }
    let settings = Settings::load();
    let (rgba, px) = sys::app_icon_rgba(64);
    let icon = egui::IconData { rgba, width: px, height: px };
    let minimized = settings.start_hidden(opts.minimized, shooting);
    let viewport = egui::ViewportBuilder::default()
        .with_title(sys::WINDOW_TITLE)
        .with_inner_size([980.0, 700.0])
        .with_min_inner_size([860.0, 560.0])
        .with_icon(Arc::new(icon))
        .with_visible(!minimized);
    let native = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        sys::WINDOW_TITLE,
        native,
        Box::new(move |cc| {
            crate::diag::started();
            theme::install(&cc.egui_ctx);
            let core = if shooting { Core::demo(settings.clone()) } else { Core::new(settings.clone(), false) };
            core.set_ctx(cc.egui_ctx.clone());
            if shooting {
                core.demo_set_server(3, 2);
            } else {
                core.start_server();
                let ctx = cc.egui_ctx.clone();
                crate::update::start_checker(move || ctx.request_repaint());
            }
            let tray = if shooting {
                None
            } else {
                match tray::create_server(core.clone(), cc.egui_ctx.clone()) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        println!("알림 영역 아이콘을 만들지 못했습니다: {e:#}");
                        None
                    }
                }
            };
            // 알림 영역 아이콘이 아직 없어도(로그온 직후) 창을 바로 띄우지 않는다: `HiddenStart`가 다시 만들어 본다.
            let hidden_start = minimized.then(tray::HiddenStart::new);
            let shots = opts.shots.clone().map(|dir| {
                let _ = std::fs::create_dir_all(&dir);
                let (tx, rx) = std::sync::mpsc::channel();
                Shots {
                    dir,
                    plan: vec![("server_dark", true, 1), ("server_light", false, 1), ("server_dark_big", true, 3)],
                    idx: 0,
                    wait: 0,
                    asked: false,
                    tx,
                    rx,
                }
            });
            Ok(Box::new(ServerApp {
                core,
                saved: settings.clone(),
                settings,
                theme_applied: None,
                tray,
        hidden_start,
                autostart: sys::autostart_enabled(),
                note: None,
                quitting: false,
                shots,
            }))
        }),
    )
    .map_err(|e| crate::diag::gui_failed(anyhow!("화면을 열지 못했습니다: {e}")))?;
    Ok(())
}

impl ServerApp {
    fn apply_theme(&mut self, ctx: &egui::Context) {
        let key = (self.settings.theme, self.settings.text_size);
        if self.theme_applied == Some(key) {
            return;
        }
        ctx.set_theme(match self.settings.theme {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Light => egui::ThemePreference::Light,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
        });
        ctx.set_zoom_factor(self.settings.zoom());
        self.theme_applied = Some(key);
    }

    /// 새 버전을 제자리에 두었으면 서버를 멈추고 새 것을 켠 뒤 끝낸다.
    fn finish_update(&mut self) {
        let crate::update::Status::Ready(exe) = crate::update::status() else { return };
        if self.settings != self.saved {
            self.settings.save();
        }
        self.core.shutdown();
        let hidden = sys::find_main_window().is_some_and(|h| unsafe { !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool() });
        if let Err(e) = crate::update::relaunch(&exe, hidden) {
            crate::diag::log(&format!("{e:#}"));
        }
        crate::diag::clean_exit();
        std::process::exit(0);
    }

    fn handle_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.quitting || self.shots.is_some() {
            return;
        }
        if self.settings.close_to_tray && self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            sys::hide_main_window();
        } else {
            self.quitting = true;
            self.core.shutdown();
        }
    }

    /// 화면 모양 확인용 캡처. 장면마다 테마를 바꾸고 잠깐 기다린 뒤 찍는다.
    fn shot_step(&mut self, ctx: &egui::Context) {
        let Some(s) = self.shots.as_mut() else { return };
        ctx.request_repaint_after(Duration::from_millis(16));
        if s.idx >= s.plan.len() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let (name, dark, text) = s.plan[s.idx];
        self.settings.theme = if dark { ThemeChoice::Dark } else { ThemeChoice::Light };
        self.settings.text_size = text;
        s.wait += 1;
        if s.wait > 40 && !s.asked {
            s.asked = true;
            let (tx, repaint) = (s.tx.clone(), ctx.clone());
            ctx.request_screenshot(move |img| {
                let _ = tx.send(img);
                repaint.request_repaint();
            });
        }
        for img in s.rx.try_iter().collect::<Vec<_>>() {
            let rgb: Vec<u32> =
                img.pixels.iter().map(|c| ((c.r() as u32) << 16) | ((c.g() as u32) << 8) | c.b() as u32).collect();
            let _ = crate::save_png(&s.dir.join(format!("{name}.png")), img.width(), img.height(), &rgb);
            s.idx += 1;
            s.wait = 0;
            s.asked = false;
        }
    }

    fn info(&self) -> Info {
        let st = self.core.state();
        let (ready, port, accounts, online) = match &st.server {
            Some(s) => (
                s.ready.load(Ordering::Relaxed),
                s.port.load(Ordering::Relaxed),
                s.accounts.load(Ordering::Relaxed),
                s.online.load(Ordering::Relaxed),
            ),
            None => (false, self.settings.server_port, 0, 0),
        };
        let running = st.server.is_some();
        Info { st, running, ready, port, accounts, online }
    }

    fn status_card(&mut self, ui: &mut Ui, p: &Palette) {
        let Info { st, running, ready, port, accounts, online } = self.info();
        // 상태
        anim::reveal(ui, "srv_status", 0.0, 8.0, |ui| {
            w::card(ui, p, |ui| {
                ui.spacing_mut().item_spacing.y = 12.0;
                if let Some(e) = &st.server_error {
                    w::banner(ui, p, p.danger, p.danger_soft, e, false);
                }
                ui.horizontal(|ui| {
                    let (text, fg, bg) = if !running {
                        ("꺼져 있어요", p.muted, p.field)
                    } else if ready {
                        ("실행 중", p.ok, p.ok_soft)
                    } else {
                        ("켜는 중", p.warn, p.warn_soft)
                    };
                    w::status_pill_live(ui, text, fg, bg, running && ready);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if running {
                            if w::button_sized(ui, p, Kind::Danger, "서버 멈추기", true, vec2(0.0, 38.0)).clicked() {
                                self.core.stop_server();
                            }
                        } else if w::button_sized(ui, p, Kind::Primary, "서버 켜기", true, vec2(0.0, 38.0)).clicked() {
                            self.core.start_server();
                        }
                    });
                });
                w::divider(ui, p);
                ui.columns(3, |cols| {
                    for (col, (num, label)) in cols.iter_mut().zip([
                        (accounts.to_string(), "가입한 계정"),
                        (online.to_string(), "지금 켜진 PC"),
                        (port.to_string(), "UDP 포트"),
                    ]) {
                        col.vertical_centered(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(RichText::new(num).font(bold_font(26.0)).color(p.text));
                            w::muted(ui, p, label);
                        });
                    }
                });
            });
        });
    }

    fn addr_card(&mut self, ui: &mut Ui, p: &Palette) {
        let port = self.info().port;
        // 접속 주소
        anim::reveal(ui, "srv_addr", 0.06, 8.0, |ui| {
            ui.add_space(2.0);
            ui.label(RichText::new("접속 주소").font(bold_font(14.0)).color(p.muted));
            w::card(ui, p, |ui| {
                ui.spacing_mut().item_spacing.y = 10.0;
                let servers = crate::account::preset_servers();
                if servers.is_empty() {
                    w::muted(
                        ui,
                        p,
                        "이 폴더에 skylane-address.txt가 없어요. 일반 Skylane에 줄 서버 주소(공인 IP나 도메인)를 첫 줄에 적어 두세요.",
                    );
                }
                // 주소를 `로컬=...`, `외부=...`처럼 여럿 적어 뒀으면 이름과 함께 모두 보여 준다.
                for s in &servers {
                    ui.horizontal(|ui| {
                        if !s.name.is_empty() {
                            ui.label(RichText::new(&s.name).font(bold_font(14.0)).color(p.muted));
                        }
                        Frame::new().fill(p.field).corner_radius(w::radius(10)).inner_margin(Margin::symmetric(12, 8)).show(
                            ui,
                            |ui| {
                                ui.label(RichText::new(&s.addr).font(egui::FontId::monospace(15.0)).color(p.text));
                            },
                        );
                        if w::button_sized(ui, p, Kind::Secondary, "복사", true, vec2(0.0, 36.0)).clicked() {
                            ui.ctx().copy_text(s.addr.clone());
                        }
                    });
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("일반 Skylane이 이 주소로 접속해요. 집에서 켠다면 공유기에서 UDP {port}를 이 PC로 포워딩하고 방화벽을 허용해야 밖에서 닿아요."))
                            .size(13.5)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            });
        });
    }

    fn settings_card(&mut self, ui: &mut Ui, p: &Palette) {
        // 설정
        anim::reveal(ui, "srv_settings", 0.12, 8.0, |ui| {
            ui.add_space(2.0);
            ui.label(RichText::new("설정").font(bold_font(14.0)).color(p.muted));
            w::card(ui, p, |ui| {
                ui.spacing_mut().item_spacing.y = 12.0;
                let mut auto = self.autostart;
                w::row(ui, p, "윈도우를 켤 때 자동 실행", "PC를 다시 켜도 서버가 알아서 켜져요", |ui| {
                    if w::toggle(ui, p, &mut auto).changed() {
                        match sys::set_autostart(auto, false) {
                            Ok(()) => {
                                self.autostart = auto;
                                self.note = None;
                            }
                            Err(e) => self.note = Some(format!("{e:#}")),
                        }
                    }
                });
                if let Some(n) = &self.note {
                    w::banner(ui, p, p.danger, p.danger_soft, n, false);
                }
                w::divider(ui, p);
                w::row(
                    ui,
                    p,
                    "창을 닫으면 알림 영역에 남기",
                    "끄면 창을 닫을 때 서버도 같이 꺼져요",
                    |ui| {
                        w::toggle(ui, p, &mut self.settings.close_to_tray);
                    },
                );
                w::divider(ui, p);
                let mut i = match self.settings.theme {
                    ThemeChoice::System => 0,
                    ThemeChoice::Light => 1,
                    ThemeChoice::Dark => 2,
                };
                w::row(ui, p, "테마", "", |ui| {
                    if w::segmented(ui, p, &mut i, &["시스템", "라이트", "다크"]) {
                        self.settings.theme = [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark][i];
                    }
                });
                w::divider(ui, p);
                let mut s = self.settings.text_size as usize;
                w::row(ui, p, "글자 크기", "", |ui| {
                    if w::segmented(ui, p, &mut s, &["작게", "보통", "크게", "아주 크게"]) {
                        self.settings.text_size = s as u8;
                    }
                });
            });
        });
    }

    fn data_card(&mut self, ui: &mut Ui, p: &Palette) {
        // 계정 파일
        anim::reveal(ui, "srv_data", 0.18, 8.0, |ui| {
            ui.add_space(2.0);
            ui.label(RichText::new("계정 파일").font(bold_font(14.0)).color(p.muted));
            w::card(ui, p, |ui| {
                ui.spacing_mut().item_spacing.y = 10.0;
                let path = crate::account::config_path().with_file_name("skylane-server.json");
                ui.add(egui::Label::new(RichText::new(path.display().to_string()).size(13.0).color(p.text)).wrap());
                ui.add(
                    egui::Label::new(
                        RichText::new("가입한 계정의 로그인 열쇠가 들어 있어요. 남에게 보여 주거나 올리지 마세요. 서버를 다른 PC로 옮길 때는 이 파일만 옮기면 계정이 그대로 이어져요.")
                            .size(13.5)
                            .color(p.muted),
                    )
                    .wrap(),
                );
                if w::button_sized(ui, p, Kind::Secondary, "폴더 열기", true, vec2(0.0, 36.0)).clicked() {
                    if let Some(dir) = path.parent() {
                        let _ = std::process::Command::new("explorer").arg(dir).spawn();
                    }
                }
            });
        });
    }

    fn body(&mut self, ui: &mut Ui, p: &Palette) {
        // 제목
        ui.horizontal(|ui| {
            w::app_logo(ui, 56.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new("Skylane Server").font(bold_font(24.0)).color(p.text));
                w::muted(ui, p, "계정 확인, PC 목록, 연결 주선과 중계를 맡는 서버예요");
            });
        });
        ui.add_space(10.0);
        super::pages::update_banner(
            ui,
            p,
            " 업데이트하면 서버가 몇 초 꺼졌다 켜져요. 켜진 PC들은 20초쯤 뒤 알아서 다시 붙고, 서버 중계로 이어진 연결은 끊겨요.",
        );

        // 폭이 넓으면 2단, 좁으면(글자를 키운 경우) 1단으로 쌓는다.
        if ui.available_width() >= 780.0 {
            ui.columns(2, |cols| {
                let (left, right) = cols.split_at_mut(1);
                let (l, r) = (&mut left[0], &mut right[0]);
                l.spacing_mut().item_spacing.y = 12.0;
                r.spacing_mut().item_spacing.y = 12.0;
                self.status_card(l, p);
                self.data_card(l, p);
                self.addr_card(r, p);
                self.settings_card(r, p);
            });
        } else {
            self.status_card(ui, p);
            self.addr_card(ui, p);
            self.settings_card(ui, p);
            self.data_card(ui, p);
        }

        ui.add_space(6.0);
        w::muted(ui, p, "이 PC에서 다른 PC를 원격 조작하거나 이 PC를 원격 대상으로 쓰려면 일반 Skylane 앱을 쓰세요.");
        ui.add_space(16.0);
    }
}

impl eframe::App for ServerApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.finish_update();
        if let Some(h) = &mut self.hidden_start {
            let (core, c2) = (self.core.clone(), ctx.clone());
            if !h.step(&mut self.tray, || tray::create_server(core, c2), ctx) {
                self.hidden_start = None;
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        anim::set_enabled(self.settings.animations && self.shots.is_none());
        self.shot_step(&ctx);
        self.apply_theme(&ctx);
        self.handle_close(&ctx);
        let p = Palette::of(ui);
        egui::CentralPanel::default().frame(Frame::new().fill(p.bg).inner_margin(Margin::symmetric(24, 20))).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let avail = ui.available_width();
                ui.vertical_centered(|ui| {
                    ui.set_max_width(avail.min(940.0));
                    ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                        ui.spacing_mut().item_spacing.y = 12.0;
                        self.body(ui, &p);
                    });
                });
            });
        });
        if self.settings != self.saved && self.shots.is_none() {
            self.settings.save();
            self.saved = self.settings.clone();
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let c = if visuals.dark_mode { Palette::DARK.bg } else { Palette::LIGHT.bg };
        egui::Rgba::from(c).to_array()
    }
}
