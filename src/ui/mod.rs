//! 그래픽 화면(GUI). 로그인, 내 PC 목록, 설정을 한 창에 담는다. 원격 화면은 기존처럼 별도 창에 뜬다.

mod anim;
mod core;
mod pages;
mod release_notes;
mod server_app;
pub use server_app::{ServerOpts, run_server};
mod settings;
mod sys;
mod theme;
mod tray;
mod widgets;

use self::core::{Conn, Core, Sharing, State};
use self::settings::{Settings, ThemeChoice};
use anyhow::{Result, anyhow};
use eframe::egui;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// 명령줄에서 받는 값. 대부분 시험용이다.
#[derive(Default)]
pub struct UiOpts {
    /// 창 없이 알림 영역에서 조용히 시작한다(시작 프로그램용).
    pub minimized: bool,
    /// 네트워크 없이 예시 데이터로 화면만 띄운다.
    pub demo: bool,
    /// 화면 모양을 PNG로 저장하고 끝낸다(다크/라이트 각 화면). 폴더 경로.
    pub shots: Option<PathBuf>,
    pub no_tray: bool,
    pub dry_input: bool,
    /// 시험용: 미리 채워서 바로 로그인한다.
    pub server: Option<String>,
    pub id: Option<String>,
    pub password: Option<String>,
    pub signup: bool,
    pub no_save: bool,
    /// 시험용: 이 이름의 PC가 목록에 나타나면 바로 연결한다.
    pub connect: Option<String>,
    pub name: Option<String>,
    /// 시험용: 연결되고 몇 초 뒤 창 모양을 이 경로에 저장하고 끝낸다.
    pub live_shot: Option<PathBuf>,
    /// 관리자 권한으로 다시 켠 것(앞서 실행 중이던 것이 끝나기를 기다린다).
    pub relaunch: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Devices,
    Settings,
    About,
}

#[derive(Default)]
struct LoginForm {
    server: String,
    id: String,
    password: String,
    password2: String,
    signup: bool,
    /// 실행 파일 옆 주소 파일에 미리 적어 둔 서버들. 하나면 그 주소를 쓰고 입력받지 않으며, 둘 이상이면 고르게 한다.
    servers: Vec<crate::account::ServerChoice>,
    /// `servers`에서 고른 번호.
    server_idx: usize,
    remember: bool,
    show_pw: bool,
}

/// 화면 모양 확인용으로 찍을 장면 하나.
#[derive(Clone)]
struct Shot {
    name: String,
    dark: bool,
    page: Page,
    login: bool,
    signup: bool,
    size: (f32, f32),
    /// 글자 크기(0~3)
    text: u8,
    setup: fn(&Core),
}

struct Shots {
    tx: std::sync::mpsc::Sender<Arc<egui::ColorImage>>,
    rx: std::sync::mpsc::Receiver<Arc<egui::ColorImage>>,
    dir: PathBuf,
    plan: Vec<Shot>,
    idx: usize,
    wait: u32,
    asked: bool,
}

pub struct App {
    core: Core,
    settings: Settings,
    saved: Settings,
    /// 공유를 마지막으로 켤 때 쓴 값(바뀌면 \"지금 적용\"을 보여 준다).
    host_applied: Settings,
    was_hosting: bool,
    /// 설정 화면에서 단축키로 쓸 키 누름을 기다리는 중인 일.
    capture: Option<(crate::hotkey::KeyAction, crate::hotkey::Capture)>,
    /// 단축키 고르기 안내(안 되는 조합의 이유 등).
    key_note: Option<String>,
    /// 정보 화면에서 릴리즈 노트를 펼쳤다.
    show_notes: bool,
    /// 설정의 '원격 PC에 저장할 위치' 입력칸 글자(입력을 마칠 때 설정에 넣는다)와, 폴더 고르기 창의 결과를 기다리는 통로.
    upload_edit: String,
    folder_pick: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    /// 설정 화면 바로 가기: 누른 구역(그리는 중 한 번 쓰고 지운다), 지금 보이는 구역, 눌러서 옮기는 동안 고정한 구역,
    /// 구역마다 마지막으로 그린 화면 위치(어디까지 내려왔는지 알아내는 데 쓴다).
    scroll_to: Option<usize>,
    settings_active: usize,
    nav_hold: Option<usize>,
    section_tops: Vec<f32>,
    page: Page,
    login: LoginForm,
    login_h: f32,
    search: String,
    monitors: Vec<String>,
    autostart: bool,
    /// UAC 창을 보통 화면에 띄우는가(원격에서 보인다). 이 PC 전체의 Windows 설정이라 켤 때와 바꿀 때만 읽는다.
    uac_visible: bool,
    /// 묻지 않고 받기 시작한 새 버전(자동 업데이트). 다 받으면 원격 연결이 없을 때 다시 켠다.
    update_auto: Option<String>,
    note: Option<String>,
    tray: Option<tray::Tray>,
    /// 알림 영역으로 바로 숨겨 시작하는 중이면 그 뒷정리(끝나면 None).
    hidden_start: Option<tray::HiddenStart>,
    quitting: bool,
    shots: Option<Shots>,
    force_login: bool,
    auto_connect: Option<String>,
    live_shot: Option<(PathBuf, Option<std::time::Instant>)>,
    live_rx: std::sync::mpsc::Receiver<Arc<egui::ColorImage>>,
    live_tx: std::sync::mpsc::Sender<Arc<egui::ColorImage>>,
    theme_applied: Option<(ThemeChoice, u8)>,
    /// 직전 프레임이 다크였는지(테마가 바뀌는 순간을 알아채려고).
    last_dark: Option<bool>,
    /// 테마 전환 때 옛 배경색이 서서히 걷히는 효과(시작 시각, 옛 배경색).
    theme_fade: Option<(f64, egui::Color32)>,
}

fn monitor_names() -> Vec<String> {
    crate::capture::list_monitors()
        .map(|v| {
            v.into_iter()
                .map(|m| {
                    format!(
                        "{} {}: {}x{}{}",
                        m.label,
                        m.index + 1,
                        m.width(),
                        m.height(),
                        if m.primary { " (주 모니터)" } else { "" }
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn run(opts: UiOpts) -> Result<()> {
    let real = !opts.demo && opts.shots.is_none();
    if opts.relaunch {
        if !sys::wait_for_instance(Duration::from_secs(15)) {
            sys::show_main_window();
            return Ok(());
        }
    } else if real && sys::already_running() {
        if !opts.minimized {
            sys::show_main_window();
        }
        return Ok(());
    }
    if real {
        sys::migrate_autostart();
        // 지난 업데이트에서 옮겨 둔 옛 실행 파일을 지운다.
        crate::update::cleanup();
    }
    let mut settings = Settings::load();
    // '관리자 권한으로 실행'을 켜 두었으면 관리자 권한으로 다시 켠다(권한 확인을 취소하면 일반 권한으로 그냥 켠다).
    if real && settings.run_as_admin && !opts.relaunch && opts.server.is_none() && !sys::is_elevated() {
        if sys::relaunch_elevated(opts.minimized).is_ok() {
            return Ok(());
        }
    }
    if real {
        sys::sync_autostart(settings.run_as_admin);
    }
    if let Some(n) = &opts.name {
        settings.pc_name = n.clone();
    }
    let size = [1040.0, 780.0];
    let (rgba, icon_px) = sys::app_icon_rgba(64);
    let icon = egui::IconData { rgba, width: icon_px, height: icon_px };
    let minimized = settings.start_hidden(opts.minimized, opts.shots.is_some());
    let viewport = egui::ViewportBuilder::default()
        .with_title(sys::WINDOW_TITLE)
        .with_inner_size(size)
        .with_min_inner_size([780.0, 540.0])
        .with_icon(Arc::new(icon))
        .with_visible(!minimized);
    let native = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        sys::WINDOW_TITLE,
        native,
        Box::new(move |cc| {
            crate::diag::started();
            theme::install(&cc.egui_ctx);
            let core = if opts.demo || opts.shots.is_some() {
                Core::demo(settings.clone())
            } else {
                Core::new(settings.clone(), opts.dry_input)
            };
            core.set_ctx(cc.egui_ctx.clone());
            if real {
                let ctx = cc.egui_ctx.clone();
                crate::update::start_checker(move || ctx.request_repaint());
            }
            let mut login = LoginForm { remember: !opts.no_save, ..LoginForm::default() };
            login.server = opts.server.clone().unwrap_or_else(|| settings.server.clone());
            login.servers = crate::account::preset_servers();
            login.id = opts.id.clone().unwrap_or_default();
            if let Some((server, id)) = Core::saved_login_hint() {
                if login.server.is_empty() {
                    login.server = server;
                }
                if login.id.is_empty() {
                    login.id = id;
                }
            }
            // 주소 파일이 있으면 거기 적힌 주소만 쓴다: 지난번에 쓴 주소가 그 안에 있으면 그것, 없으면 첫 주소.
            if !login.servers.is_empty() {
                login.server_idx = login.servers.iter().position(|s| s.addr == login.server).unwrap_or(0);
                login.server = login.servers[login.server_idx].addr.clone();
            }
            if let Some(pw) = &opts.password {
                login.password = pw.clone();
            }
            let tray = if opts.no_tray || opts.shots.is_some() {
                None
            } else {
                match tray::create(core.clone(), cc.egui_ctx.clone()) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        println!("알림 영역 아이콘을 만들지 못했습니다: {e:#}");
                        None
                    }
                }
            };
            // 알림 영역 아이콘이 아직 없어도(로그온 직후) 창을 바로 띄우지 않는다: `HiddenStart`가 다시 만들어 본다.
            let hidden_start = minimized.then(tray::HiddenStart::new);
            let (live_tx, live_rx) = std::sync::mpsc::channel();
            crate::files::set_client_save_dir(&settings.download_dir);
            crate::files::set_upload_dir(&settings.upload_dir);
            let upload_edit = settings.upload_dir.clone();
            let mut app = App {
                core: core.clone(),
                saved: settings.clone(),
                host_applied: settings.clone(),
                settings,
                was_hosting: false,
                capture: None,
                key_note: None,
                show_notes: false,
                upload_edit,
                folder_pick: None,
                scroll_to: None,
                settings_active: 0,
                nav_hold: None,
                section_tops: vec![f32::MAX; pages::SETTINGS_NAV.len()],
                page: Page::Devices,
                login,
                login_h: 560.0,
                search: String::new(),
                monitors: monitor_names(),
                autostart: sys::autostart_enabled(),
                uac_visible: !crate::uac::prompts_on_secure_desktop(),
                update_auto: None,
                note: None,
                tray,
                hidden_start,
                quitting: false,
                shots: opts.shots.clone().map(|dir| {
                    let _ = std::fs::create_dir_all(&dir);
                    let (tx, rx) = std::sync::mpsc::channel();
                    Shots { tx, rx, dir, plan: shot_plan(), idx: 0, wait: 0, asked: false }
                }),
                force_login: false,
                auto_connect: opts.connect.clone(),
                live_shot: opts.live_shot.clone().map(|p| (p, None)),
                live_rx,
                live_tx,
                theme_applied: None,
                last_dark: None,
                theme_fade: None,
            };
            if !core.is_demo() {
                if opts.demo {
                    // 위에서 처리됨
                } else if core.restore_saved_login().is_none() {
                    if let (Some(_), Some(_), Some(_)) = (&opts.server, &opts.id, &opts.password) {
                        core.login(self::core::LoginReq {
                            server: app.login.server.clone(),
                            id: app.login.id.clone(),
                            password: app.login.password.clone(),
                            signup: opts.signup,
                            password2: app.login.password.clone(),
                            remember: !opts.no_save,
                        });
                    }
                }
            }
            app.apply_theme(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| crate::diag::gui_failed(anyhow!("화면을 열지 못했습니다: {e}")))?;
    Ok(())
}

fn shot_plan() -> Vec<Shot> {
    fn none(c: &Core) {
        c.demo_set_connected("");
        c.clear_conn_error();
    }
    fn connecting(c: &Core) {
        let d = c.state().devices[1].clone();
        c.connect(d);
    }
    fn connected(c: &Core) {
        c.disconnect();
        c.demo_set_connected("사무실 PC");
    }
    fn failed(c: &Core) {
        c.demo_set_connected("");
        c.demo_set_error("사무실 PC에 연결하지 못했어요. 사무실 PC이(가) 응답하지 않습니다. 상대 PC가 켜져 있는지, 주소와 방화벽(UDP 허용)을 확인하세요.");
    }
    let mut v = Vec::new();
    for (dark, tag) in [(true, "dark"), (false, "light")] {
        let mk = |name: &str, page: Page, login: bool, signup: bool, size: (f32, f32), setup: fn(&Core)| Shot {
            name: format!("{tag}_{name}"),
            dark,
            page,
            login,
            signup,
            size,
            text: 1,
            setup,
        };
        v.push(mk("1_login", Page::Devices, true, false, (1040.0, 780.0), none));
        v.push(mk("2_signup", Page::Devices, true, true, (1040.0, 780.0), none));
        v.push(mk("3_devices", Page::Devices, false, false, (1040.0, 780.0), none));
        v.push(mk("4_connecting", Page::Devices, false, false, (1040.0, 780.0), connecting));
        v.push(mk("5_connected", Page::Devices, false, false, (1040.0, 780.0), connected));
        v.push(mk("6_error", Page::Devices, false, false, (1040.0, 780.0), failed));
        v.push(mk("7_settings", Page::Settings, false, false, (1040.0, 2400.0), none));
        v.push(mk("7b_capture", Page::Settings, false, false, (1040.0, 2400.0), none));
        v.push(mk("7c_goto", Page::Settings, false, false, (1300.0, 900.0), none));
        v.push(mk("7d_narrow", Page::Settings, false, false, (780.0, 800.0), none));
        v.push(mk("8_about", Page::About, false, false, (1040.0, 900.0), none));
        v.push(mk("8b_notes", Page::About, false, false, (1040.0, 1500.0), none));
        let mut small = mk("9_small_bigtext", Page::Devices, false, false, (780.0, 540.0), none);
        small.text = 3;
        v.push(small);
        let mut login = mk("10_small_login", Page::Devices, true, false, (780.0, 540.0), none);
        login.text = 2;
        v.push(login);
    }
    v
}

impl App {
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
        // 최소 창 크기는 확대한 글자 기준의 점(point) 단위라서, 글자를 키우면 창도 그만큼 커야 내용이 잘리지 않는다.
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(780.0, 540.0)));
        self.theme_applied = Some(key);
    }

    /// 설정이 바뀌었으면 저장하고, 백그라운드 작업이 쓰는 값도 갱신한다.
    fn persist_settings(&mut self) {
        if self.core.is_demo() {
            return;
        }
        // 로그인하거나 서버를 바꿀 때 백그라운드 작업이 저장한 서버 주소를 화면 쪽 설정에도 맞춘다.
        // 안 맞추면 다음에 다른 설정을 저장할 때 옛 주소로 되돌아간다.
        let server = self.core.server_setting();
        if self.saved.server != server {
            self.settings.server = server.clone();
            self.saved.server = server;
        }
        if self.settings != self.saved {
            // 열려 있는 원격 화면 창이 바뀐 단축키를 바로 쓰게 알린다.
            if self.settings.hotkeys != self.saved.hotkeys {
                crate::hotkey::publish(&self.settings.hotkeys());
            }
            // 파일 저장 위치는 연결이 쓰는 값이라 바뀌면 바로 알린다.
            if self.settings.download_dir != self.saved.download_dir {
                crate::files::set_client_save_dir(&self.settings.download_dir);
            }
            if self.settings.upload_dir != self.saved.upload_dir {
                crate::files::set_upload_dir(&self.settings.upload_dir);
            }
            self.settings.save();
            self.core.set_settings(self.settings.clone());
            self.saved = self.settings.clone();
        }
    }

    /// 주소 파일에 적어 둔 서버 중 `idx`번째로 계정 서버를 바꾼다(로그인은 그대로).
    fn switch_server(&mut self, idx: usize) {
        let Some(addr) = self.login.servers.get(idx).map(|s| s.addr.clone()) else { return };
        // 로그아웃하면 뜨는 로그인 화면도 같은 서버를 고른 채로 둔다.
        self.login.server_idx = idx;
        self.login.server = addr.clone();
        self.core.switch_server(&addr);
    }

    /// '관리자 권한으로 실행'을 바꾼다. 켤 때 지금 일반 권한이면 관리자 권한으로 다시 켠다(이 프로그램은 끝난다).
    fn set_run_as_admin(&mut self, on: bool) {
        self.settings.run_as_admin = on;
        if on && !sys::is_elevated() {
            self.settings.save();
            match sys::relaunch_elevated(false) {
                Ok(()) => {
                    self.core.shutdown();
                    std::process::exit(0);
                }
                Err(e) => {
                    self.settings.run_as_admin = false;
                    self.settings.save();
                    self.note = Some(e.to_string());
                }
            }
            return;
        }
        if self.autostart {
            if let Err(e) = sys::set_autostart(true, on) {
                self.note = Some(e.to_string());
            }
        }
        if !on && sys::is_elevated() {
            self.note = Some("다음에 Skylane을 켤 때부터 일반 권한으로 실행돼요".into());
        }
    }

    /// '권한 확인(UAC) 창을 원격에서 보이기'를 바꾼다. 이 PC 전체의 Windows 설정이라 관리자 권한으로 실행 중이어야 한다.
    /// 일반 권한일 때 따로 권한 확인을 띄우지 않는다: 그 창이 바로 원격에서 안 보이는 보안 데스크톱에 뜨기 때문이다.
    fn set_uac_visible(&mut self, on: bool) {
        if !sys::is_elevated() {
            self.note =
                Some("먼저 위의 '관리자 권한으로 실행'을 켜 주세요. 이 설정은 관리자 권한으로 실행 중일 때만 바꿀 수 있어요".into());
            return;
        }
        if let Err(e) = crate::uac::set_prompts_on_secure_desktop(!on) {
            self.note = Some(e.to_string());
        }
        // 실제로 바뀌었는지 다시 읽어 보여 준다.
        self.uac_visible = !crate::uac::prompts_on_secure_desktop();
    }

    /// 지금 다시 켜도 끊길 원격 연결이 없고, 로그인 화면에 넣던 것도 없는가(자동 업데이트를 해도 되는 때).
    fn idle_for_update(&self, st: &State) -> bool {
        let remote = st.sharing() == Sharing::InUse || !matches!(st.conn, Conn::Idle);
        let typing = !st.logged_in() && (st.busy.is_some() || !self.login.password.is_empty());
        !remote && !typing
    }

    /// 자동 업데이트: 새 버전이 있으면 누르지 않아도 받기 시작한다(원격 연결 중이면 끝날 때까지 기다린다).
    /// 다 받으면 `finish_update`가 다시 켠다. 창이 숨겨져 있어도(알림 영역) 돈다.
    fn auto_update_step(&mut self, ctx: &egui::Context, st: &State) {
        use crate::update::Status;
        match crate::update::status() {
            Status::Available(l) => {
                let (on, idle) = (self.settings.auto_update, self.idle_for_update(st));
                if crate::update::auto_install_ok(on, idle, &l.version, &self.settings.update_done) {
                    self.update_auto = Some(l.version.clone());
                    let ctx = ctx.clone();
                    crate::update::install(l, move || ctx.request_repaint());
                } else if on && !idle {
                    // 연결이 끝났는지 조금 뒤 다시 본다.
                    ctx.request_repaint_after(Duration::from_secs(5));
                }
            }
            // 받지 못했거나 '나중에'로 닫았으면 자동으로 하던 일은 잊는다(다음 확인 때 다시 한다).
            Status::None | Status::Failed(_) => self.update_auto = None,
            _ => {}
        }
    }

    /// 새 버전을 제자리에 두었으면 새 것을 켜고 이 프로그램을 정리한 뒤 끝낸다.
    fn finish_update(&mut self, ctx: &egui::Context, st: &State) {
        let crate::update::Status::Ready(exe) = crate::update::status() else { return };
        if let Some(v) = &self.update_auto {
            // 묻지 않고 받은 업데이트는 원격 연결이 끝난 뒤에 다시 켠다(새 실행 파일은 이미 제자리에 있다).
            if !self.idle_for_update(st) {
                ctx.request_repaint_after(Duration::from_secs(5));
                return;
            }
            // 같은 버전을 켤 때마다 되풀이해 받지 않게 적어 둔다.
            self.settings.update_done = v.clone();
        }
        self.persist_settings();
        // 창이 숨겨져 있었으면(알림 영역) 새 것도 숨겨서 켠다.
        let hidden = sys::find_main_window().is_some_and(|h| unsafe { !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool() });
        // 새 것을 먼저 켠다(이 프로그램이 끝나기를 기다렸다 자리를 잡는다). 켜지 못하면 옛 실행 파일로 되돌리고 계속 돈다.
        if let Err(e) = crate::update::relaunch(&exe, hidden) {
            crate::update::undo_install(&exe, &format!("{e:#}"));
            self.update_auto = None;
            return;
        }
        self.core.shutdown();
        crate::diag::clean_exit();
        std::process::exit(0);
    }

    fn track_host(&mut self, st: &State) {
        let hosting = st.host.is_some();
        if hosting && !self.was_hosting {
            self.host_applied = self.core.settings();
        }
        self.was_hosting = hosting;
    }

    fn handle_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.quitting {
            return;
        }
        // 로그인 전이어도 창만 숨기고 알림 영역에 남는다(서버를 켜 둔 PC가 로그인 화면에서 꺼지지 않도록).
        if self.settings.close_to_tray && self.tray.is_some() && self.shots.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            sys::hide_main_window();
        } else {
            self.quitting = true;
            self.core.shutdown();
        }
    }

    /// 시험용: 연결된 지 3초가 지나면 창 모양을 저장하고 끝낸다.
    fn live_shot_step(&mut self, ctx: &egui::Context, st: &State) {
        let Some((path, since)) = self.live_shot.as_mut() else { return };
        for img in self.live_rx.try_iter() {
            let rgb: Vec<u32> =
                img.pixels.iter().map(|c| ((c.r() as u32) << 16) | ((c.g() as u32) << 8) | c.b() as u32).collect();
            let _ = crate::save_png(path, img.width(), img.height(), &rgb);
            println!("창 모양 저장: {}", path.display());
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if matches!(st.conn, Conn::Connected { .. }) {
            let t = *since.get_or_insert_with(std::time::Instant::now);
            if t.elapsed() > Duration::from_secs(3) && t.elapsed() < Duration::from_secs(60) {
                *since = Some(t - Duration::from_secs(120));
                let (tx, repaint) = (self.live_tx.clone(), ctx.clone());
                ctx.request_screenshot(move |img| {
                    let _ = tx.send(img);
                    repaint.request_repaint();
                });
            }
        }
    }

    /// 시험용: 이 이름의 PC가 목록에 나오면 바로 연결한다.
    fn auto_connect_step(&mut self, st: &State) {
        let Some(want) = self.auto_connect.clone() else { return };
        if !matches!(st.conn, Conn::Idle) {
            return;
        }
        let me = st.me.as_ref().map(|m| m.device);
        if let Some(d) = st.devices.iter().find(|d| Some(d.id) != me && d.hosting && d.name.eq_ignore_ascii_case(&want)) {
            self.auto_connect = None;
            self.core.connect(d.clone());
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let st = self.core.state();
        self.auto_update_step(_ctx, &st);
        self.finish_update(_ctx, &st);
        if let Some(h) = &mut self.hidden_start {
            let (core, ctx) = (self.core.clone(), _ctx.clone());
            if !h.step(&mut self.tray, || tray::create(core, ctx), _ctx) {
                self.hidden_start = None;
            }
        }
        if let Some(t) = &mut self.tray {
            t.sync(st.host.is_some(), st.logged_in());
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let shooting = self.shot_step(&ctx);
        self.apply_theme(&ctx);
        // 글자를 키워 창이 최소 크기보다 작아졌다면 창을 키운다(안 그러면 내용이 오른쪽으로 잘린다).
        if let Some(r) = ctx.input(|i| i.viewport().inner_rect) {
            if r.width() < 779.0 || r.height() < 539.0 {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(r.width().max(780.0), r.height().max(540.0))));
            }
        }
        let st = self.core.state();
        // 원격 화면 창에서 바꾼 것(모니터 탭 숨김, 속도 정보, 메뉴 버튼 자리)을 기억해 다음 연결에도 쓴다.
        if let Some(v) = self.core.take_viewer_prefs() {
            self.settings.show_tabs = v.tabs_visible;
            self.settings.show_stats = v.show_stats;
            self.settings.stats_always = v.stats_always;
            self.settings.sharp_scale = v.sharp_scale;
            self.settings.sharp_level = v.sharp_level;
            (self.settings.float_x, self.settings.float_y) = v.float_at;
            self.settings.menu_left = v.menu_left;
            self.settings.viewer_window = v.window;
            self.settings.viewer_maximized = v.maximized;
            self.settings.upload_dir = v.upload_dir;
        }
        self.handle_close(&ctx);
        self.finish_update(&ctx, &st);
        self.track_host(&st);
        self.auto_connect_step(&st);
        self.live_shot_step(&ctx, &st);
        // 화면 캡처 모드는 움직임 중간이 아니라 완성된 모습을 찍는다.
        anim::set_enabled(self.settings.animations && self.shots.is_none());
        let p = theme::Palette::of(ui);
        self.theme_fade_step(&ctx, p.dark);

        if st.logged_in() && !self.force_login {
            self.main_view(ui, &p, &st);
        } else {
            self.login_screen(ui, &p, &st);
        }
        self.persist_settings();

        let busy = st.busy.is_some() || matches!(st.conn, Conn::Connecting { .. }) || st.sharing() == Sharing::Starting;
        if shooting || busy {
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if st.logged_in() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let c = if visuals.dark_mode { theme::Palette::DARK.bg } else { theme::Palette::LIGHT.bg };
        egui::Rgba::from(c).to_array()
    }
}

impl App {
    /// 다크와 라이트가 바뀌는 순간, 옛 배경색을 위에 덮었다가 0.28초 동안 걷어 낸다.
    fn theme_fade_step(&mut self, ctx: &egui::Context, dark: bool) {
        let now = ctx.input(|i| i.time);
        if let Some(was) = self.last_dark {
            if was != dark && anim::enabled() && self.shots.is_none() {
                let old = if was { theme::Palette::DARK.bg } else { theme::Palette::LIGHT.bg };
                self.theme_fade = Some((now, old));
            }
        }
        self.last_dark = Some(dark);
        if let Some((t0, color)) = self.theme_fade {
            let t = ((now - t0) / 0.28) as f32;
            if t >= 1.0 {
                self.theme_fade = None;
            } else {
                let alpha = 1.0 - anim::ease_out(t);
                ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::NULL.with("theme_fade"))).rect_filled(
                    ctx.content_rect(),
                    0.0,
                    color.gamma_multiply(alpha),
                );
                ctx.request_repaint();
            }
        }
    }

    fn login_screen(&mut self, ui: &mut egui::Ui, p: &theme::Palette, st: &State) {
        egui::Panel::top("login_top")
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(p.bg).inner_margin(egui::Margin::symmetric(20, 14)))
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| self.theme_button(ui, p));
            });
        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg)).show(ui, |ui| {
            self.login_view(ui, p, st);
        });
    }
}
