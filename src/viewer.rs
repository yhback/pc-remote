//! 화면 창: 받은 영상을 풀어 그리고, 창이 활성일 때 이 PC의 키보드와 마우스 상태를 읽어 호스트로 보낸다.
//!
//! 창은 Win32로 직접 만든다. 최상위 창 위쪽에 탭 줄(모든 모니터, 모니터마다 하나, 통계, 메뉴 버튼)이 있고
//! 그 아래에 영상용 자식 창이 있다. 그래픽카드로 풀어 바로 그리는 길(GpuViewer)을 먼저 쓰고,
//! 안 되면 CPU로 풀어 자식 창에 StretchDIBits로 그린다.
//!
//! 메시지 처리: 창 프로시저는 일을 직접 하지 않고 사건(`Ev`)을 줄에 넣기만 한다. 영상 루프(`Session::step`)가
//! 그 줄을 비우고 그리기, 입력, 연결 쪽 일을 한다. 창 이동/크기 조절, 메뉴, 파일 고르기처럼 Windows가 자기 루프를
//! 도는 동안에는 타이머(WM_TIMER)로 `step`을 불러 영상이 멈추지 않게 한다.
//!
//! 하위 모듈: `logic`(창과 상관없는 계산, 단위 시험), `gdi`(그리기 도구), `win`(창 만들기와 창 프로시저),
//! `menu`(어두운 색으로 직접 그리는 팝업 메뉴).

use crate::client::{self, ClientOpts, FrameQueue, InputTx, LastImage, Link, Stats, StatusLine};
use crate::codec::H264Decoder;
use crate::ctrl::{MonInfo, Target};
use crate::gpu::GpuViewer;
use crate::proto::{InputEvent, Welcome};
use crate::viewer_api::{ViewerCmd, ViewerHost, ViewerPrefs, ViewerState};
use anyhow::Result;
use crate::hotkey::{Hotkeys, KeyAction};
use logic::{ImeRoute, Shortcut, cycle_target, ime_route, map_to_image, shortcut, tab_list};
use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};
use win::{Ev, Hit, Ui};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, GetForegroundWindow, WindowFromPoint};

/// 확인받지 못한 입력이 이만큼 쌓이면 마우스 이동과 키 반복은 건너뛴다(연결이 느릴 때 밀리지 않게).
const MAX_BACKLOG: usize = 64;
const REPEAT_DELAY: Duration = Duration::from_millis(400);
const REPEAT_EVERY: Duration = Duration::from_millis(33);
/// 안내 글을 띄워 두는 시간.
const NOTICE_FOR: Duration = Duration::from_secs(3);
/// 탭 위에 마우스를 이만큼 올려 두면 풍선을 띄운다.
const TIP_DELAY: Duration = Duration::from_millis(450);
/// 전체 화면, 메뉴 같은 버튼 위에 마우스를 이만큼 올려 두면 '이름 - 단축키' 안내를 띄운다.
const HINT_DELAY: Duration = Duration::from_millis(1000);
/// 탭에서 풍선(모니터 패널)으로 마우스를 옮기는 동안 풍선을 닫지 않고 기다리는 시간.
const TIP_GRACE: Duration = Duration::from_millis(350);
/// 전체 화면에서 내려온 탭 줄을 마우스가 떠난 뒤 이만큼 지나면 다시 올린다.
const REVEAL_HIDE: Duration = Duration::from_millis(700);
/// 시험용 자동 조작 중(`Demo`): 창을 화면 밖에 띄우고 앞으로 가져오지 않는다(이 PC를 쓰는 사람을 방해하지 않게).
static DEMO_QUIET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 메뉴에 보일 저장 위치 이름: 비면 "바탕화면", 아니면 마지막 폴더 이름(길면 줄인다).
fn dir_label(path: &str) -> String {
    let t = path.trim().trim_end_matches(['\\', '/']);
    if t.is_empty() {
        return "바탕화면".into();
    }
    let name = t.rsplit(['\\', '/']).next().filter(|n| !n.is_empty()).unwrap_or(t);
    if name.chars().count() > 14 { format!("{}…", name.chars().take(13).collect::<String>()) } else { name.to_string() }
}

/// 메뉴 항목 번호.
mod ids {
    pub const TABS: u32 = 1;
    pub const FULL: u32 = 2;
    pub const SOUND: u32 = 3;
    pub const SAS: u32 = 4;
    pub const CLIP: u32 = 5;
    pub const SEND: u32 = 6;
    pub const FETCH: u32 = 7;
    pub const OPEN: u32 = 8;
    pub const STATS: u32 = 9;
    pub const QUIT: u32 = 10;
    pub const STATS2: u32 = 11;
    /// 원격 PC 화면에서 파일을 골라 받기.
    pub const PICK: u32 = 12;
    /// 이 PC에서 보낸 파일이 원격 PC에서 저장될 폴더를 원격 화면에서 고르기.
    pub const DEST: u32 = 13;
    /// 옆 메뉴를 왼쪽 / 오른쪽에 띄우기.
    pub const SIDE_L: u32 = 14;
    pub const SIDE_R: u32 = 15;
    /// 화면을 창 크기에 맞출 때 선명하게 조절.
    pub const SHARP: u32 = 16;
    /// 선명도 단계 i는 SHARP_LV + i.
    pub const SHARP_LV: u32 = 20;
    pub const SHARP_LEVELS: [&str; 4] = ["기본", "조금 더", "더", "최대"];
    pub const ALL: u32 = 100;
    /// 모니터 i는 MON + i.
    pub const MON: u32 = 101;
    pub const PREV: u32 = 150;
    pub const NEXT: u32 = 151;
    /// 화질 i는 MBPS + i, 프레임 수 i는 FPS + i.
    pub const MBPS: u32 = 200;
    pub const FPS: u32 = 210;
    pub const MBPS_LIST: [u16; 4] = [5, 10, 20, 40];
    pub const FPS_LIST: [u8; 4] = [30, 60, 75, 120];
}

/// 원격 화면 창을 띄워 연결이 끝날 때까지 돈다. 연결 쪽 기능(모니터 전환, 소리, 파일 등)은 `host`로 받는다.
/// 시험용: SKYLANE_FAKE_MONITORS=1이면 `host` 대신 가짜 모니터 두 개를 가진 `FakeHost`를 쓴다.
#[allow(clippy::too_many_arguments)]
pub fn run_with(
    opts: &ClientOpts,
    label: &str,
    welcome: Welcome,
    link: &Arc<Link>,
    queue: &FrameQueue,
    stats: &Arc<Stats>,
    send_input: bool,
    last_image: &mut LastImage,
    host: &mut dyn ViewerHost,
    prefs: ViewerPrefs,
) -> Result<()> {
    let mut fake;
    let host: &mut dyn ViewerHost = if std::env::var("SKYLANE_FAKE_MONITORS").as_deref() == Ok("1") {
        fake = FakeHost::new();
        &mut fake
    } else {
        host
    };
    let image = (welcome.width as usize, welcome.height as usize);
    let how = if link.path.is_relay() { "서버 중계" } else { "직접 연결" };
    let title = format!("Skylane - {label} ({how}){}", if send_input { "" } else { " (보기 전용)" });
    let demo = Demo::from_env();
    DEMO_QUIET.store(demo.is_some(), std::sync::atomic::Ordering::Relaxed);
    // 창은 디코더보다 먼저 만들고 나중에 없앤다(Session의 필드 순서가 그렇게 되어 있다).
    let reported_prefs = prefs.clone();
    crate::gpu::viewer::set_sharp(prefs.sharp_scale);
    crate::gpu::viewer::set_sharp_level(prefs.sharp_level);
    let mut ui = Ui::new(&title, image, prefs.tabs_visible, prefs.window, prefs.maximized)?;
    ui.float_at = prefs.float_at;
    ui.menu_left = prefs.menu_left;
    let gpu = if opts.software {
        None
    } else {
        match GpuViewer::new(ui.video) {
            Ok(g) => Some(g),
            Err(e) => {
                println!("그래픽카드로 풀어 그릴 수 없어 CPU로 풉니다: {e:#}");
                None
            }
        }
    };
    let dec = if gpu.is_none() { Some(H264Decoder::new()?) } else { None };
    match &gpu {
        Some(g) => println!("영상 풀기: {}", g.decoder_name()),
        None => println!("영상 풀기: CPU(OpenH264)"),
    }
    let state = host.state();
    let session = RefCell::new(Session {
        opts,
        link,
        queue,
        stats,
        host,
        prefs,
        gpu,
        dec,
        bw: image.0,
        bh: image.1,
        tx: InputTx::new(link.clone(), stats.clone()),
        poller: InputPoller::new(send_input),
        status: StatusLine::new(),
        local_stats: String::new(),
        began: Instant::now(),
        last_present: Instant::now(),
        was_active: false,
        gpu_errors: 0,
        reason: None,
        state,
        notices: Vec::new(),
        pending_quit: false,
        pending_err: None,
        released_for_modal: false,
        video_dirty: true,
        demo,
        head: (label.to_string(), how),
        reported: reported_prefs,
        prefs_checked: Instant::now(),
        keys_ver: u64::MAX,
        ui,
    });
    let result = {
        let _modal = win::ModalHook::install(&session);
        main_loop(&session)
    };
    let mut s = session.into_inner();
    // 끝날 때는 기다리지 않고 마지막 창 상태를 알린다(창을 이미 닫았으면 앞서 알린 값을 그대로 둔다).
    s.prefs_checked = Instant::now().checked_sub(Duration::from_secs(1)).unwrap_or(s.prefs_checked);
    s.report_prefs();
    s.poller.release_all(&mut s.tx);
    s.tx.flush(Duration::from_millis(300));
    if opts.png.is_some() {
        *last_image = match (&mut s.gpu, &s.dec) {
            (Some(g), _) => g.read_back().ok(),
            (None, Some(d)) if !d.pixels().is_empty() => Some((s.bw, s.bh, d.pixels().to_vec())),
            _ => None,
        };
    }
    if let Some(r) = s.reason {
        println!("{r}");
    }
    result
}

/// 한 번 돌고 나서 할 일.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Flow {
    Go,
    Quit,
    /// 메뉴를 연다. 화면 좌표 (붙는 쪽 끝 x, 위 y)에 맞춘다(오른쪽 메뉴는 메뉴 오른쪽 위, 왼쪽 메뉴는 왼쪽 위).
    Menu(i32, i32),
    /// 파일 고르기 대화상자를 연다.
    Files,
}

fn main_loop(cell: &RefCell<Session<'_>>) -> Result<()> {
    loop {
        win::pump_messages();
        let mut flow = cell.borrow_mut().step(false)?;
        // 메뉴와 대화상자는 Windows가 자기 루프를 돈다. 그동안 Session을 빌리지 않아야 타이머가 영상을 돌릴 수 있다.
        loop {
            match flow {
                Flow::Go => break,
                Flow::Quit => return Ok(()),
                Flow::Menu(x, y) => {
                    let (rows, owner, scale, fonts, max_h, left, avoid) = {
                        let mut s = cell.borrow_mut();
                        s.before_modal();
                        let f = &s.ui.fonts;
                        (s.menu_rows(), s.ui.top, s.ui.scale, [f.normal, f.small, f.bold], s.ui.menu_max_h(), s.ui.menu_left, s.ui.float_avoid())
                    };
                    flow = Flow::Go;
                    win::begin_modal(owner);
                    if let Some(mut panel) = menu::Panel::open(owner, rows, x, y, left, avoid, max_h, scale, fonts) {
                        // 스위치와 칩은 메뉴를 연 채로 바로 반영하고 다시 그린다.
                        while let Some(pick) = panel.run() {
                            let f = cell.borrow_mut().on_menu(pick.id);
                            if f != Flow::Go || !pick.keep {
                                flow = f;
                                break;
                            }
                            let rows = cell.borrow().menu_rows();
                            panel.update(rows);
                        }
                    }
                    win::end_modal(owner);
                }
                Flow::Files => {
                    let owner = {
                        let mut s = cell.borrow_mut();
                        s.before_modal();
                        s.ui.top
                    };
                    win::begin_modal(owner);
                    let files = crate::files::pick_files(owner);
                    win::end_modal(owner);
                    if !files.is_empty() {
                        cell.borrow_mut().host.command(ViewerCmd::SendFiles(files));
                    }
                    flow = Flow::Go;
                }
            }
        }
    }
}

struct Session<'a> {
    opts: &'a ClientOpts,
    link: &'a Arc<Link>,
    queue: &'a FrameQueue,
    stats: &'a Arc<Stats>,
    host: &'a mut dyn ViewerHost,
    prefs: ViewerPrefs,
    // 놓는 순서: 디코더를 먼저, 창(ui)을 맨 나중에.
    gpu: Option<GpuViewer>,
    /// CPU로 그릴 때의 디코더와 마지막 그림 크기.
    dec: Option<H264Decoder>,
    bw: usize,
    bh: usize,
    tx: InputTx,
    poller: InputPoller,
    status: StatusLine,
    /// 연결 쪽이 통계를 주지 않을 때 보여 줄 이 창의 통계.
    local_stats: String,
    began: Instant,
    last_present: Instant,
    was_active: bool,
    gpu_errors: u32,
    reason: Option<&'static str>,
    state: ViewerState,
    notices: Vec<(String, Instant)>,
    /// Windows 자체 루프 도중에 끝내야 하는 일이 생겼다(다음 보통 루프에서 끝낸다).
    pending_quit: bool,
    pending_err: Option<anyhow::Error>,
    /// 자체 루프에 들어가며 눌린 키와 버튼을 모두 뗐다. 돌아오면 지금 상태를 기준으로 다시 잡는다.
    released_for_modal: bool,
    video_dirty: bool,
    /// 시험용 자동 조작(리더가 지워도 된다).
    demo: Option<Demo>,
    /// 메뉴 맨 위에 보일 연결한 PC 이름과 연결 방식.
    head: (String, &'static str),
    /// 마지막으로 연결 쪽에 알린 창 설정(바뀌면 다시 알려 다음 연결에 쓰게 한다).
    reported: ViewerPrefs,
    prefs_checked: Instant,
    /// 마지막으로 반영한 단축키 알림 번호(설정에서 단축키를 바꾸면 `hotkey::publish`가 번호를 올린다).
    keys_ver: u64,
    ui: Ui,
}

impl Session<'_> {
    fn image_size(&self) -> (usize, usize) {
        self.gpu.as_ref().and_then(|g| g.size()).unwrap_or((self.bw, self.bh))
    }

    /// 메뉴나 대화상자를 열기 직전. 원격에 눌린 채 남는 키가 없게 한다.
    fn before_modal(&mut self) {
        self.ui.hide_tip();
        if !self.released_for_modal {
            self.poller.release_all(&mut self.tx);
            self.tx.pump();
            self.released_for_modal = true;
        }
    }

    /// 한 번 돈다. `modal`이면 Windows 자체 루프(창 끌기, 메뉴) 안에서 타이머로 불린 것이다(입력은 읽지 않는다).
    fn step(&mut self, modal: bool) -> Result<Flow> {
        if let Some(e) = self.pending_err.take() {
            return Err(e);
        }
        if self.pending_quit {
            return Ok(Flow::Quit);
        }
        if modal {
            win::set_key_grab(false);
        }
        if modal && !self.released_for_modal {
            // 창 끌기처럼 Windows가 자체 루프에 들어갔다. 원격에 눌린 채 남는 키가 없게 한다.
            self.poller.release_all(&mut self.tx);
            self.released_for_modal = true;
        }
        let mut flow = Flow::Go;
        for ev in win::take_events() {
            match ev {
                Ev::Close => flow = Flow::Quit,
                Ev::Layout => self.ui.layout_dirty = true,
                Ev::Dpi => self.ui.rescale(),
                Ev::PaintBar => self.ui.bar_dirty = true,
                Ev::PaintVideo => self.video_dirty = true,
                Ev::PaintPopup => self.ui.popups_dirty = true,
                Ev::BarDown(x, y) => self.ui.pressed = self.ui.hit(x, y),
                Ev::BarUp(x, y) => {
                    let hit = self.ui.hit(x, y);
                    if hit.is_some() && hit == self.ui.pressed.take() {
                        flow = self.on_bar_click(hit);
                    }
                }
                Ev::FloatDown => {
                    // 펼쳐진 '전체 화면' 버튼을 눌렀으면 전체 화면을 바꾸고, 메뉴 버튼이면 끌기/메뉴 열기를 시작한다.
                    if self.ui.float_fs_hit() {
                        self.toggle_full();
                    } else {
                        self.ui.press_float();
                    }
                }
                Ev::TipDown(x, y) => {
                    // 모니터 패널의 모니터 칸을 눌렀다: 그 화면을 본다.
                    if let Some(m) = self.ui.panel_monitor_at_client(x, y) {
                        self.select(Target::Monitor(m));
                        self.ui.hide_tip();
                    }
                }
                Ev::NoticeDown => {
                    self.notices.clear();
                    self.ui.popups_dirty = true;
                }
                Ev::XferDown(x, y) => match self.ui.xfer_hit(x, y) {
                    Some(win::XferAct::Cancel { upload }) => self.host.command(ViewerCmd::CancelTransfer { upload }),
                    Some(win::XferAct::OpenFolder) => self.host.command(ViewerCmd::OpenDownloads),
                    None => {}
                },
                Ev::Drop(paths) => {
                    if !paths.is_empty() {
                        self.host.command(ViewerCmd::SendFiles(paths));
                    }
                }
            }
        }
        if let Some(due) = self.demo.as_mut().map(|d| d.due()) {
            for a in due {
                if let Some(f) = self.demo_action(&a, modal) {
                    flow = f;
                }
            }
        }
        if let Some(r) = client::ended(self.link, self.stats) {
            self.reason = Some(r);
            flow = Flow::Quit;
        }
        if self.opts.secs.is_some_and(|s| self.began.elapsed() >= Duration::from_secs(s)) {
            flow = Flow::Quit;
        }

        self.frames(modal)?;
        self.refresh_state();

        if !modal {
            self.sync_keys();
            if std::mem::take(&mut self.released_for_modal) {
                self.poller.sync();
            }
            // 앞창이 이 프로그램 창(원격 화면, 위쪽 줄, 메뉴, 메뉴 버튼 등)이면 앞에 있는 것으로 본다.
            let fg_now = unsafe { GetForegroundWindow() };
            let mut active = fg_now == self.ui.top || win::is_own_window(fg_now);
            // 앞창이 바뀌는 사이 Windows가 잠깐 '앞창 없음'을 돌려줄 수 있어, 바로 전 한 번이 아니라 1.5초 안을 본다.
            let was_recent = win::recently_active(active);
            if !active && self.ui.is_fullscreen() {
                win::note_foreign_fg(fg_now);
                // 다른 프로그램의 키보드 훅이 먼저 Win 키를 가져가 이 PC의 시작(검색) 창이 열렸다:
                // 바로 닫고 원격 화면을 앞으로 되돌린 뒤, 원격 PC에 Win 키를 보낸다.
                if was_recent && self.poller.send && win::is_start_menu(fg_now) && win::dismiss_start_menu(self.ui.top) {
                    let key = |down: bool| InputEvent::Key { vk: 0x5B, down, ext: true };
                    self.poller.emit(&mut self.tx, key(true));
                    self.poller.emit(&mut self.tx, key(false));
                    active = unsafe { GetForegroundWindow() } == self.ui.top;
                }
            }
            // 전체 화면이고 앞에 있으면 Windows 키, Alt+Tab 같은 시스템 키도 원격 PC로 보낸다.
            let hook_ok = self.ui.hook_ok();
            win::set_key_grab(active && self.ui.is_fullscreen() && self.poller.send && hook_ok);
            win::set_ime_send(self.poller.send && hook_ok);
            win::note_grab(active, self.ui.is_fullscreen(), self.poller.send, hook_ok);
            // 다른 프로그램이 나중에 건 키보드 훅이 우리보다 먼저 키를 가져가지 않게, 가로채는 동안 훅을 다시 걸어 맨 앞에 둔다.
            // 창 모드에서도 한/영 키를 훅이 받으려면 원시 키보드 입력 등록을 풀어야 한다(등록돼 있으면 이 창이 앞일 때 훅이 안 불린다).
            win::keep_hook_first(active && self.poller.send && hook_ok);
            win::flush_keylog();
            if active {
                if !self.was_active {
                    // 창으로 넘어올 때 누르고 있던 키(Alt+Tab의 Alt 등)는 보내지 않는다.
                    self.poller.sync();
                }
                // 원격에서 끌던 것(창 제목 표시줄 등)을 모니터 탭이나 모니터 패널의 칸 위에서 놓으면 그 모니터로 옮긴다.
                if self.poller.left_dragging() && !key_down(0x01) && self.state.drop_ok && self.state.monitors.len() >= 2 {
                    if let Some(m) = self.ui.drop_target() {
                        self.poller.forget_left();
                        self.host.command(ViewerCmd::DropOnMonitor(m));
                        if self.state.target != Some(Target::All) {
                            self.host.command(ViewerCmd::SelectTarget { target: Target::Monitor(m), auto: true });
                        }
                        self.ui.hide_tip();
                    }
                }
                let image = self.image_size();
                let wheel = win::take_wheel();
                // 안내 글은 이제 눌러서 닫는 창이라 영상 위로 치지 않는다(누른 것이 원격으로 가지 않게).
                let pass: [HWND; 0] = [];
                // 끌면서 탭 줄이나 모니터 패널 위에 있는 동안은 원격 커서를 멈춰 둔다(가장자리에 붙어 창이 맞춰지지 않게).
                let freeze = self.poller.left_dragging() && self.ui.cursor_on_overlay();
                let cuts = self.poller.poll(self.ui.video, &pass, image, wheel, &mut self.tx, &self.prefs.keys, freeze);
                for sc in cuts {
                    let f = self.on_shortcut(sc);
                    if f != Flow::Go {
                        flow = f;
                    }
                }
            } else {
                let _ = win::take_wheel();
                if self.was_active {
                    self.poller.release_all(&mut self.tx);
                }
            }
            self.was_active = active;
            let dragging = active && self.poller.left_dragging();
            self.ui.poll_reveal();
            self.ui.poll_hover(&self.state.monitors, dragging);
            if self.ui.poll_float() {
                // 떠 있는 메뉴 버튼을 끌지 않고 눌렀다 뗐다.
                let (x, y) = self.ui.menu_anchor();
                flow = Flow::Menu(x, y);
            }
        }
        self.host.tick();
        self.tx.pump();
        if !modal {
            self.report_prefs();
        }

        if self.ui.layout_dirty {
            self.ui.layout();
            self.video_dirty = true;
        }
        // 떠 있는 창(전체 화면의 탭 줄 포함)을 먼저 제자리에 둔 뒤 탭 줄을 그린다.
        self.update_overlays();
        if self.ui.bar_dirty {
            let stats = self.stats_text();
            self.ui.draw_bar(&stats);
        }

        if modal && flow != Flow::Go {
            // 자체 루프 안에서는 메뉴를 열 수 없다. 끝내는 것만 기억해 둔다.
            if flow == Flow::Quit {
                self.pending_quit = true;
                menu::cancel();
            }
            return Ok(Flow::Go);
        }
        Ok(flow)
    }

    /// 쌓인 프레임을 풀고 그린다.
    fn frames(&mut self, modal: bool) -> Result<()> {
        // 새 프레임을 최대 4ms 기다린다. 밀린 것이 있으면 모두 풀고 마지막 것만 그린다.
        let wait = if modal { Duration::ZERO } else { Duration::from_millis(4) };
        let mut fresh = false;
        for f in self.queue.drain(wait) {
            let ok = match (&mut self.gpu, &mut self.dec) {
                (Some(g), _) => g.decode(&f.data),
                (None, Some(d)) => d.decode(&f.data).map(|out| match out {
                    Some((w, h, _)) => {
                        (self.bw, self.bh) = (w, h);
                        true
                    }
                    None => false,
                }),
                (None, None) => Ok(false),
            };
            match ok {
                Ok(shown) => {
                    self.gpu_errors = 0;
                    if shown {
                        fresh = true;
                        self.stats.shown(self.link, f.ts);
                    }
                }
                Err(e) => {
                    // 키프레임을 다시 받아 본다. 그래도 계속 실패하면 그만둔다
                    // (그래픽카드로 그리던 창에는 CPU 그림을 다시 그릴 수 없어 도중에 바꾸지 못한다).
                    self.stats.decode_failed();
                    self.gpu_errors += 1;
                    if self.gpu.is_some() && self.gpu_errors > 20 {
                        let e = e.context("그래픽카드로 영상을 풀지 못했습니다. --software 옵션으로 다시 연결하세요");
                        if modal {
                            self.pending_err = Some(e);
                            return Ok(());
                        }
                        return Err(e);
                    }
                }
            }
        }
        let dirty = std::mem::take(&mut self.video_dirty);
        match (&mut self.gpu, &self.dec) {
            (Some(g), _) => {
                // 화면이 멈춰 있어도 가끔 다시 그려 창 크기 변화를 따라간다.
                if fresh || (g.size().is_some() && (dirty || self.last_present.elapsed() >= Duration::from_millis(100))) {
                    if let Err(e) = g.present() {
                        if modal {
                            self.pending_err = Some(e);
                            return Ok(());
                        }
                        return Err(e);
                    }
                    self.last_present = Instant::now();
                }
            }
            (None, Some(d)) if fresh || dirty => gdi::draw_frame(self.ui.video, d.pixels(), self.bw, self.bh),
            _ => {}
        }
        Ok(())
    }

    /// 연결 쪽 상태와 안내 글, 이 창의 통계를 새로 읽는다.
    fn refresh_state(&mut self) {
        let st = self.host.state();
        let a = &self.state;
        if st.stats != a.stats || st.audio_on != a.audio_on || st.audio_ok != a.audio_ok {
            self.ui.bar_dirty = true;
        }
        self.state = st;
        // 원격 화면 메뉴에서 보낸 파일 저장 위치를 바꿨으면 설정에도 남기게 알린다.
        if self.prefs.upload_dir != self.state.upload_dir {
            self.prefs.upload_dir = self.state.upload_dir.clone();
        }
        let tabs = tab_list(&self.state.monitors, self.image_size());
        if tabs != self.ui.tabs {
            self.ui.tabs = tabs;
            self.ui.bar_dirty = true;
        }
        let sel = self.selected_tab();
        if sel != self.ui.selected {
            self.ui.selected = sel;
            self.ui.bar_dirty = true;
        }
        let now = Instant::now();
        for n in self.host.take_notices() {
            self.notices.push((n, now + NOTICE_FOR));
        }
        self.notices.retain(|(_, until)| *until > now);
        if self.status.elapsed() >= Duration::from_secs(1) {
            self.local_stats = self.status.line(self.stats);
            if self.prefs.show_stats && self.state.stats.is_empty() {
                self.ui.bar_dirty = true;
            }
        }
    }

    fn stats_text(&self) -> String {
        // 모니터 탭을 숨긴 얇은 줄에는 '탭을 숨겨도 보이기'를 켰을 때만 보인다.
        if !self.prefs.show_stats || !(self.ui.tabs_visible || self.prefs.stats_always) {
            String::new()
        } else if self.state.stats.is_empty() {
            self.local_stats.clone()
        } else {
            self.state.stats.clone()
        }
    }

    fn selected_tab(&self) -> Option<usize> {
        let tabs = &self.ui.tabs;
        if tabs.len() == 1 {
            return Some(0);
        }
        let t = self.state.target?;
        tabs.iter().position(|x| x.target == Some(t))
    }

    fn update_overlays(&mut self) {
        // 안내 글: 최근 것 세 개까지, 그리고 파일 전송 진행.
        let skip = self.notices.len().saturating_sub(3);
        let lines: Vec<String> = self.notices.iter().skip(skip).map(|(n, _)| n.clone()).collect();
        // 파일 전송은 오른쪽 아래 진행 카드로 보인다.
        let transfers = self.state.transfers.clone();
        self.ui.update_popups(&lines, &transfers);
    }

    /// 시험용 자동 조작 하나(`Demo` 참고).
    fn demo_action(&mut self, a: &str, modal: bool) -> Option<Flow> {
        println!("시험 조작: {a}");
        match a {
            "menu" if !modal => {
                let (x, y) = self.ui.menu_anchor();
                return Some(Flow::Menu(x, y));
            }
            "menuleft" => {
                self.prefs.menu_left = true;
                self.ui.menu_left = true;
            }
            "esc" => menu::cancel(),
            "notip" => self.ui.force_hover = None,
            "dots" => self.ui.force_hover = Some(Hit::Dots),
            "tabs" => {
                self.ui.set_tabs_visible(!self.ui.tabs_visible);
                let mut rc = RECT::default();
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(self.ui.video, &mut rc);
                }
                println!("시험 조작: 영상 창 자리 {},{} - {},{}", rc.left, rc.top, rc.right, rc.bottom);
            }
            "full" => self.toggle_full(),
            "send" => self.host.command(ViewerCmd::SendFiles(Vec::new())),
            "pick" => self.host.command(ViewerCmd::PickRemoteFiles),
            "xcancel" => self.host.command(ViewerCmd::CancelTransfer { upload: true }),
            "reveal" => self.ui.pin_bar(!self.ui.bar_pinned()),
            "drag" => {
                self.ui.force_drag = true;
                self.ui.force_hover = Some(Hit::Tab(1));
            }
            "nodrag" => {
                self.ui.force_drag = false;
                self.ui.force_hover = None;
            }
            "float" => self.ui.set_tabs_visible(false),
            "fleft" => self.ui.float_at.0 = 0.0,
            "fmid" => self.ui.float_at.0 = 0.5,
            "fright" => self.ui.float_at.0 = 1.0,
            "fhot" => self.ui.force_float_hot = !self.ui.force_float_hot,
            "fopen" => self.ui.force_float_open = !self.ui.force_float_open,
            "hintfull" => self.ui.force_hint = Some(win::HintKind::Full),
            "hintmenu" => self.ui.force_hint = Some(win::HintKind::Dots),
            "hintfloat" => self.ui.force_hint = Some(win::HintKind::Float),
            "hintoff" => self.ui.force_hint = None,
            "hoverfull" => self.ui.force_hover = Some(Hit::Full),
            "notice" => self.notices.push(("안내 글 시험: 파일 2개를 보냈습니다".into(), Instant::now() + NOTICE_FOR)),
            _ => {
                if let Some(n) = a.strip_prefix("tip").and_then(|n| n.parse().ok()) {
                    self.ui.force_hover = Some(Hit::Tab(n));
                }
            }
        }
        None
    }

    /// 전체 화면 켜기/끄기. 켤 때 탭 줄을 다시 꺼내는 법을 알려 준다.
    fn toggle_full(&mut self) {
        let on = !self.ui.is_fullscreen();
        self.ui.set_fullscreen(on);
        if on && self.ui.is_fullscreen() {
            let until = Instant::now() + NOTICE_FOR + Duration::from_secs(2);
            if self.poller.send {
                self.notices.push(("Alt+Tab과 Windows 키는 원격 PC에서 동작해요".into(), until));
            }
            let exit = self.prefs.keys.label(KeyAction::Fullscreen);
            let exit = if exit.is_empty() { "메뉴의 '전체 화면' 스위치".to_string() } else { exit };
            self.notices.push((format!("메뉴: 가장자리의 파란 메뉴 버튼(끌어서 옮길 수 있어요) · 나가기 {exit}"), until));
        }
    }

    /// 탭 줄 보이기/숨기기. 전체 화면에서는 탭 줄을 계속 내려 두기/자동으로 올리기.
    fn toggle_tabs(&mut self) {
        if self.ui.is_fullscreen() {
            self.ui.pin_bar(!self.ui.bar_pinned());
        } else {
            self.ui.set_tabs_visible(!self.ui.tabs_visible);
        }
    }

    fn select(&mut self, target: Target) {
        self.host.command(ViewerCmd::SelectTarget { target, auto: false });
    }

    /// 설정에서 단축키를 바꿨으면(`hotkey::publish`) 곧바로 이 창에 반영하고, 버튼에 올리면 뜨는 안내의 키 이름도 맞춘다.
    fn sync_keys(&mut self) {
        let ver = crate::hotkey::live_version();
        if ver == self.keys_ver {
            return;
        }
        // 처음(keys_ver가 MAX)에는 연결할 때 받은 값을 그대로 쓴다. 알린 적이 있어도 이 연결의 설정이 더 새 것일 수 있다.
        if self.keys_ver != u64::MAX
            && let Some(h) = crate::hotkey::live()
        {
            self.prefs.keys = h;
        }
        self.keys_ver = ver;
        // 키보드 훅 스레드가 보는 '원격 바탕화면', '원격 창 전환' 단축키(없으면 0).
        win::set_macros([KeyAction::RemoteDesktop, KeyAction::RemoteTab, KeyAction::RemoteCapture].map(|a| self.prefs.keys.get(a).map(|k| k.pack()).unwrap_or(0)));
        win::set_ime_combo(self.prefs.keys.get(KeyAction::RemoteIme).map(|k| k.pack()).unwrap_or(0));
        let k = &self.prefs.keys;
        self.ui.key_labels = [k.label(KeyAction::Fullscreen), k.label(KeyAction::Menu), k.label(KeyAction::NextMonitor)];
    }

    fn on_bar_click(&mut self, hit: Option<Hit>) -> Flow {
        match hit {
            Some(Hit::Dots) => {
                let (x, y) = self.ui.menu_anchor();
                Flow::Menu(x, y)
            }
            Some(Hit::Tab(i)) => {
                if let Some(t) = self.ui.tabs.get(i).and_then(|t| t.target) {
                    self.select(t);
                }
                Flow::Go
            }
            Some(Hit::Full) => {
                self.toggle_full();
                Flow::Go
            }
            Some(Hit::Min) => {
                self.ui.minimize();
                Flow::Go
            }
            Some(Hit::Max) => {
                self.ui.toggle_max();
                Flow::Go
            }
            Some(Hit::Close) => Flow::Quit,
            None => Flow::Go,
        }
    }

    fn quality(&self) -> (u16, u8) {
        let mbps = if self.state.mbps == 0 { 10 } else { self.state.mbps };
        let fps = if self.state.fps == 0 { 60 } else { self.state.fps };
        (mbps, fps)
    }

    fn step_target(&mut self, dir: i32) {
        // 모니터 하나씩만 돈다('전체 보기' 탭은 건너뛴다: 모니터 둘이면 한 번 누를 때마다 1번 <-> 2번).
        let targets: Vec<Target> =
            self.ui.tabs.iter().filter_map(|t| t.target).filter(|t| *t != Target::All).collect();
        if targets.len() < 2 {
            return;
        }
        if let Some(t) = cycle_target(&targets, self.state.target, dir) {
            self.select(t);
        }
    }

    fn on_shortcut(&mut self, sc: Shortcut) -> Flow {
        match sc {
            Shortcut::Sas => self.host.command(ViewerCmd::SendSas),
            Shortcut::Prev => self.step_target(-1),
            Shortcut::Next => self.step_target(1),
            Shortcut::All => {
                if self.state.monitors.len() >= 2 {
                    self.select(Target::All);
                }
            }
            Shortcut::Monitor(n) => {
                if let Some(m) = self.state.monitors.get(n as usize - 1) {
                    let t = Target::Monitor(m.index);
                    self.select(t);
                }
            }
            Shortcut::ToggleTabs => self.toggle_tabs(),
            Shortcut::Menu => {
                let (x, y) = self.ui.menu_anchor();
                return Flow::Menu(x, y);
            }
            Shortcut::Fullscreen => self.toggle_full(),
            Shortcut::Sound => {
                if self.state.audio_ok {
                    self.host.command(ViewerCmd::SetAudio(!self.state.audio_on));
                }
            }
        }
        Flow::Go
    }

    /// 메뉴 내용. 상태는 연결 쪽에서 새로 읽는다(메뉴를 연 채로 스위치를 누른 직후에도 맞게 보이도록).
    fn menu_rows(&self) -> Vec<menu::Row> {
        use menu::{Chip, Row};
        let st = self.host.state();
        let (w, h) = self.image_size();
        let mut rows = vec![Row::Header { title: self.head.0.clone(), sub: format!("{} · {w}x{h}", self.head.1) }];
        // 전체 화면 <-> 창 화면 전환: 메뉴를 열면 바로 보이게 맨 위에 둔다.
        rows.push(Row::Action {
            id: ids::FULL,
            text: if self.ui.is_fullscreen() { "창 화면으로 돌아가기" } else { "전체 화면으로 보기" }.into(),
            key: self.prefs.keys.label(KeyAction::Fullscreen),
            enabled: true,
            danger: false,
        });
        rows.push(Row::Label("화면".into()));
        if st.monitors.is_empty() {
            rows.push(Row::Chips(vec![Chip { id: 0, text: "지금 화면".into(), on: true }]));
        } else {
            let mut chips = Vec::new();
            if st.monitors.len() >= 2 {
                chips.push(Chip { id: ids::ALL, text: "전체".into(), on: st.target == Some(Target::All) });
            }
            for (i, m) in st.monitors.iter().enumerate() {
                let text = if st.monitors.len() >= 2 {
                    format!("{} {}", i + 1, logic::monitor_label(m, i))
                } else {
                    logic::monitor_label(m, i)
                };
                chips.push(Chip { id: ids::MON + i as u32, text, on: st.target == Some(Target::Monitor(m.index)) });
            }
            rows.push(Row::Chips(chips));
        }
        let mbps = if st.mbps == 0 { 10 } else { st.mbps };
        let fps = if st.fps == 0 { 60 } else { st.fps };
        rows.push(Row::Label("화질".into()));
        rows.push(Row::Chips(
            ids::MBPS_LIST
                .iter()
                .enumerate()
                .map(|(i, m)| Chip { id: ids::MBPS + i as u32, text: format!("{m} Mbps"), on: *m == mbps })
                .collect(),
        ));
        rows.push(Row::Chips(
            ids::FPS_LIST
                .iter()
                .enumerate()
                .map(|(i, f)| Chip { id: ids::FPS + i as u32, text: format!("{f} fps"), on: *f == fps })
                .collect(),
        ));
        rows.push(Row::Label("설정".into()));
        let toggle =
            |id: u32, text: &str, on: bool, enabled: bool, keep: bool| Row::Toggle { id, text: text.into(), on, enabled, keep };
        rows.push(toggle(ids::SOUND, "원격 PC 소리", st.audio_on, st.audio_ok, true));
        rows.push(toggle(ids::CLIP, "클립보드 함께 쓰기", st.clipboard_sync, true, true));
        if self.ui.is_fullscreen() {
            rows.push(toggle(ids::TABS, "위쪽 줄 계속 보이기", self.ui.bar_pinned(), true, false));
        } else {
            rows.push(toggle(ids::TABS, "모니터 탭", self.ui.tabs_visible, true, false));
        }
        rows.push(toggle(ids::STATS, "속도 정보", self.prefs.show_stats, true, true));
        rows.push(toggle(ids::STATS2, "탭을 숨겨도 속도 정보", self.prefs.stats_always, self.prefs.show_stats, true));
        rows.push(toggle(ids::SHARP, "선명하게 크기 조절", self.prefs.sharp_scale, self.gpu.is_some(), true));
        if self.prefs.sharp_scale && self.gpu.is_some() {
            rows.push(Row::Chips(
                ids::SHARP_LEVELS
                    .iter()
                    .enumerate()
                    .map(|(i, t)| Chip { id: ids::SHARP_LV + i as u32, text: format!("선명도 {t}"), on: self.prefs.sharp_level as usize == i })
                    .collect(),
            ));
        }
        rows.push(toggle(ids::FULL, "전체 화면", self.ui.is_fullscreen(), true, false));
        rows.push(Row::Label("메뉴 위치".into()));
        rows.push(Row::Chips(vec![
            Chip { id: ids::SIDE_L, text: "왼쪽".into(), on: self.prefs.menu_left },
            Chip { id: ids::SIDE_R, text: "오른쪽".into(), on: !self.prefs.menu_left },
        ]));
        rows.push(Row::Sep);
        let tile = |id: u32, text: &str, key: String| menu::Tile { id, text: text.into(), key };
        let sas_key = self.prefs.keys.label(KeyAction::Sas);
        rows.push(Row::Label("빠른 작업".into()));
        rows.push(Row::Tiles(vec![
            tile(ids::SEND, "파일 보내기", String::new()),
            tile(ids::PICK, "파일 받기", String::new()),
            tile(ids::OPEN, "받은 파일 폴더", String::new()),
            tile(ids::SAS, "Ctrl+Alt+Del", sas_key),
        ]));
        rows.push(Row::Action {
            id: ids::FETCH,
            text: "원격에서 복사한 파일 받기".into(),
            key: String::new(),
            enabled: true,
            danger: false,
        });
        rows.push(Row::Action {
            id: ids::DEST,
            text: "보낸 파일 저장 위치 정하기".into(),
            key: dir_label(&st.upload_dir),
            enabled: true,
            danger: false,
        });
        rows.push(Row::Sep);
        rows.push(Row::Action { id: ids::QUIT, text: "연결 끊기".into(), key: String::new(), enabled: true, danger: true });
        rows
    }

    /// 지금 창 설정(탭, 통계, 메뉴 버튼 자리).
    fn current_prefs(&self) -> ViewerPrefs {
        // 전체 화면이나 최소화 중에는 창 자리를 읽을 수 없다: 마지막으로 알린 값(최대화 여부 포함)을 그대로 둔다.
        let mut p = ViewerPrefs {
            tabs_visible: self.ui.tabs_visible,
            float_at: self.ui.float_at,
            window: self.reported.window,
            maximized: self.reported.maximized,
            ..self.prefs.clone()
        };
        if let Some((r, max)) = self.ui.placement() {
            p.window = Some(r);
            p.maximized = max;
        }
        p
    }

    /// 창 설정이 바뀌었으면 연결 쪽에 알린다(앱이 저장해 다음 연결에 쓴다). 메뉴 버튼을 끄는 중에는 기다린다.
    fn report_prefs(&mut self) {
        // 매 바퀴(4ms) 창 자리를 읽을 필요는 없다: 0.25초에 한 번.
        if self.ui.float_dragging() || self.prefs_checked.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.prefs_checked = Instant::now();
        let now = self.current_prefs();
        if now != self.reported {
            if let Some(f) = &self.opts.on_prefs {
                f(now.clone());
            }
            self.reported = now;
        }
    }

    fn on_menu(&mut self, id: u32) -> Flow {
        let (mbps, fps) = self.quality();
        match id {
            ids::TABS => self.toggle_tabs(),
            ids::FULL => self.toggle_full(),
            ids::SOUND => self.host.command(ViewerCmd::SetAudio(!self.state.audio_on)),
            ids::SAS => self.host.command(ViewerCmd::SendSas),
            ids::CLIP => self.host.command(ViewerCmd::SetClipboardSync(!self.state.clipboard_sync)),
            ids::SEND => return Flow::Files,
            ids::FETCH => self.host.command(ViewerCmd::FetchRemoteClipboardFiles),
            ids::PICK => self.host.command(ViewerCmd::PickRemoteFiles),
            ids::DEST => self.host.command(ViewerCmd::PickRemoteFolder),
            ids::OPEN => self.host.command(ViewerCmd::OpenDownloads),
            ids::STATS => {
                self.prefs.show_stats = !self.prefs.show_stats;
                self.ui.bar_dirty = true;
            }
            ids::STATS2 => {
                self.prefs.stats_always = !self.prefs.stats_always;
                self.ui.bar_dirty = true;
            }
            ids::SHARP => {
                self.prefs.sharp_scale = !self.prefs.sharp_scale;
                crate::gpu::viewer::set_sharp(self.prefs.sharp_scale);
                self.video_dirty = true;
            }
            ids::QUIT => return Flow::Quit,
            i if (ids::SHARP_LV..ids::SHARP_LV + ids::SHARP_LEVELS.len() as u32).contains(&i) => {
                self.prefs.sharp_level = i - ids::SHARP_LV;
                crate::gpu::viewer::set_sharp_level(self.prefs.sharp_level);
                self.video_dirty = true;
            }
            ids::SIDE_L | ids::SIDE_R => {
                let left = id == ids::SIDE_L;
                if left != self.prefs.menu_left {
                    self.prefs.menu_left = left;
                    self.ui.menu_left = left;
                    // 메뉴를 새 쪽에서 다시 연다(미끄러져 나오는 움직임으로 바뀐 것을 보여 준다).
                    let (x, y) = self.ui.menu_anchor();
                    return Flow::Menu(x, y);
                }
            }
            ids::ALL => self.select(Target::All),
            ids::PREV => self.step_target(-1),
            ids::NEXT => self.step_target(1),
            i if (ids::MON..ids::MON + 32).contains(&i) => {
                if let Some(m) = self.state.monitors.get((i - ids::MON) as usize) {
                    let t = Target::Monitor(m.index);
                    self.select(t);
                }
            }
            i if (ids::MBPS..ids::MBPS + ids::MBPS_LIST.len() as u32).contains(&i) => {
                let mbps = ids::MBPS_LIST[(i - ids::MBPS) as usize];
                self.host.command(ViewerCmd::SetQuality { mbps, fps });
            }
            i if (ids::FPS..ids::FPS + ids::FPS_LIST.len() as u32).contains(&i) => {
                let fps = ids::FPS_LIST[(i - ids::FPS) as usize];
                self.host.command(ViewerCmd::SetQuality { mbps, fps });
            }
            _ => {}
        }
        Flow::Go
    }
}

/// 시험용(리더가 지워도 된다). SKYLANE_VIEWER_DEMO="tip1@2,menu@4,key28@5,esc@7"처럼 주면
/// 정해진 때(창을 띄운 뒤 초)에 창 조작을 흉내 낸다. 마우스를 실제로 움직이지 않고 화면을 확인하려고 쓴다.
/// 조작: tipN(N번 탭에 마우스를 올린 것처럼), notip, dots, menu, key<16진 가상 키>(열린 메뉴에 키), esc, tabs, full, notice.
struct Demo {
    steps: Vec<(f32, String)>,
    start: Instant,
}

impl Demo {
    fn from_env() -> Option<Demo> {
        let s = std::env::var("SKYLANE_VIEWER_DEMO").ok()?;
        let mut steps: Vec<(f32, String)> = s
            .split(',')
            .filter_map(|p| {
                let (a, t) = p.split_once('@')?;
                Some((t.trim().parse().ok()?, a.trim().to_string()))
            })
            .collect();
        steps.sort_by(|a, b| a.0.total_cmp(&b.0));
        Some(Demo { steps, start: Instant::now() })
    }

    fn due(&mut self) -> Vec<String> {
        let t = self.start.elapsed().as_secs_f32();
        let n = self.steps.iter().take_while(|s| s.0 <= t).count();
        self.steps.drain(..n).map(|s| s.1).collect()
    }
}

/// 시험용(리더가 연결 쪽을 붙이면 지운다). SKYLANE_FAKE_MONITORS=1일 때 `run`이 쓴다.
/// 가짜 모니터 두 개를 알려 주고, 받은 요청을 상태에 반영하고 안내 글로 띄운다.
struct FakeHost {
    state: ViewerState,
    notices: Vec<String>,
    /// 시험용 가짜 파일 전송(보내기인가, 시작 시각, 멈춘 시각).
    fake_xfer: Vec<(bool, Instant, Option<Instant>)>,
}

impl FakeHost {
    fn new() -> Self {
        let mon = |index: u8, name: &str, x: i32, primary: bool| MonInfo {
            index,
            name: name.into(),
            x,
            y: 0,
            w: 1920,
            h: 1080,
            primary,
        };
        FakeHost {
            state: ViewerState {
                monitors: vec![mon(0, "LG FULL HD", 0, true), mon(1, "DELL U2419H", 1920, false)],
                target: Some(Target::Monitor(0)),
                audio_on: true,
                audio_ok: true,
                clipboard_sync: true,
                mbps: 10,
                fps: 60,
                stats: String::new(),
                transfer: String::new(),
                transfers: Vec::new(),
                drop_ok: true,
                upload_dir: String::new(),
            },
            notices: vec!["시험용 가짜 모니터 두 개를 보여 줍니다".into()],
            fake_xfer: Vec::new(),
        }
    }
}

impl ViewerHost for FakeHost {
    fn tick(&mut self) {}
    fn state(&self) -> ViewerState {
        // 가짜 전송: 40MB를 8초에 보낸다(받기는 12초). 끝난 뒤 6초 동안 남는다.
        let now = Instant::now();
        let mut st = self.state.clone();
        for &(upload, t0, stop) in &self.fake_xfer {
            let span = if upload { 8.0 } else { 12.0 };
            let el = stop.unwrap_or(now).duration_since(t0).as_secs_f64();
            let k = (el / span).min(1.0);
            let total = 40u64 << 20;
            let done = (total as f64 * k) as u64;
            let over = el >= span || stop.is_some();
            if over && now.duration_since(t0).as_secs_f64() > span + 6.0 {
                continue;
            }
            st.transfers.push(crate::viewer_api::Transfer {
                upload,
                name: if upload { "회의 자료 최종본.pptx".into() } else { "프로젝트 백업.zip".into() },
                done,
                total,
                files_done: if over && stop.is_none() { 3 } else { (k * 3.0) as usize },
                files: 3,
                rate: total as f64 / span,
                finished: over.then_some(if stop.is_some() { 3 - (k * 3.0) as usize } else { 0 }),
                cancelled: stop.is_some(),
            });
        }
        st
    }
    fn command(&mut self, cmd: ViewerCmd) {
        match &cmd {
            ViewerCmd::SendFiles(_) => self.fake_xfer.push((true, Instant::now(), None)),
            ViewerCmd::PickRemoteFiles => self.fake_xfer.push((false, Instant::now(), None)),
            ViewerCmd::CancelTransfer { upload } => {
                for x in self.fake_xfer.iter_mut().filter(|x| x.0 == *upload && x.2.is_none()) {
                    x.2 = Some(Instant::now());
                }
            }
            ViewerCmd::SelectTarget { target, .. } => self.state.target = Some(*target),
            ViewerCmd::SetAudio(on) => self.state.audio_on = *on,
            ViewerCmd::SetQuality { mbps, fps } => (self.state.mbps, self.state.fps) = (*mbps, *fps),
            ViewerCmd::SetClipboardSync(on) => self.state.clipboard_sync = *on,
            _ => {}
        }
        println!("창 요청: {cmd:?}");
        self.notices.push(format!("요청: {cmd:?}"));
    }
    fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }
}

fn key_down(vk: u8) -> bool {
    unsafe { GetAsyncKeyState(vk as i32) < 0 }
}

/// 누르고 있어도 반복 입력을 만들지 않는 키: Shift/Ctrl/Alt/Win, CapsLock/NumLock/ScrollLock, 한/영, 한자.
fn no_repeat(vk: u8) -> bool {
    matches!(vk, 0xA0..=0xA5 | 0x5B | 0x5C | 0x14 | 0x90 | 0x91 | 0x15 | 0x19)
}

/// 원격 한/영 전환에서 먼저 뗄 수식 키 목록(진단 기록용). 예: "[0xA2]", 없으면 "없음".
fn ime_release_note(evs: &[InputEvent]) -> String {
    let ups: Vec<String> = evs
        .iter()
        .filter_map(|e| match e {
            InputEvent::Key { vk, down: false, .. } if *vk != 0x15 => Some(format!("0x{vk:02X}")),
            _ => None,
        })
        .collect();
    if ups.is_empty() { "없음".into() } else { format!("[{}]", ups.join(",")) }
}

struct InputPoller {
    /// 지금 눌려 있다고 본 키.
    keys: [bool; 256],
    /// 단축키로 이 창이 먹은 키(뗄 때도 호스트로 보내지 않는다).
    eaten: [bool; 256],
    /// 실제 마우스 버튼 상태(왼쪽, 오른쪽, 가운데)와, 그중 호스트에 눌렀다고 보낸 것.
    raw_buttons: [bool; 3],
    sent_buttons: [bool; 3],
    last_pos: Option<(u16, u16)>,
    /// 반복 입력 중인 키와 다음 반복 시각.
    repeat: Option<(u8, Instant)>,
    /// 호스트로 보낸다(보기 전용이면 단축키만 읽는다).
    send: bool,
    /// 전체 화면에서 가로채 원격으로 보낸, 아직 눌린 채인 시스템 키.
    grabbed: [bool; 256],
}

impl InputPoller {
    fn new(send: bool) -> Self {
        InputPoller {
            keys: [false; 256],
            eaten: [false; 256],
            raw_buttons: [false; 3],
            sent_buttons: [false; 3],
            last_pos: None,
            repeat: None,
            send,
            grabbed: [false; 256],
        }
    }

    fn emit(&self, tx: &mut InputTx, ev: InputEvent) {
        if self.send {
            tx.push(ev);
        }
    }

    /// 원격 쪽에서 마우스 버튼을 누른 채 끌고 있다.
    fn dragging(&self) -> bool {
        self.sent_buttons.iter().any(|b| *b)
    }

    /// 원격 쪽에서 왼쪽 버튼을 누른 채 끌고 있다(창 옮기기).
    fn left_dragging(&self) -> bool {
        self.sent_buttons[0]
    }

    /// 왼쪽 버튼을 뗀 것으로 치되 호스트에는 보내지 않는다(호스트가 끌던 것을 다른 모니터에 놓으며 대신 뗀다).
    fn forget_left(&mut self) {
        self.sent_buttons[0] = false;
        self.raw_buttons[0] = key_down(0x01);
    }

    /// 지금 눌린 키와 버튼을 보내지 않고 기준 상태로만 삼는다.
    fn sync(&mut self) {
        for vk in 8u8..=254 {
            self.keys[vk as usize] = key_down(vk);
        }
        self.eaten = [false; 256];
        for (i, vk) in [0x01u8, 0x02, 0x04].into_iter().enumerate() {
            if !self.sent_buttons[i] {
                self.raw_buttons[i] = key_down(vk);
            }
        }
    }

    /// 입력을 읽어 보낸다. 이 창이 먹은 단축키를 돌려준다.
    /// `pass`는 영상 위에 떠 있지만 마우스가 지나가는 창(안내 글).
    fn poll(
        &mut self,
        video: HWND,
        pass: &[HWND],
        image: (usize, usize),
        wheel: i32,
        tx: &mut InputTx,
        keys: &Hotkeys,
        freeze: bool,
    ) -> Vec<Shortcut> {
        let (mut screen, mut rc) = (POINT::default(), RECT::default());
        let ok = unsafe { GetCursorPos(&mut screen).is_ok() && GetClientRect(video, &mut rc).is_ok() };
        let mut pt = screen;
        let ok = ok && unsafe { ScreenToClient(video, &mut pt).as_bool() };
        // 영상 위에 다른 창(탭 줄, 메뉴 버튼, 다른 프로그램)이 있으면 그림 밖으로 본다.
        let under = unsafe { WindowFromPoint(screen) };
        let over_video = under == video || pass.contains(&under);
        let mapped = if ok { map_to_image(pt.x, pt.y, rc.right, rc.bottom, image.0, image.1) } else { None };

        if let Some((pos, inside)) = mapped {
            let inside = inside && over_video;
            let dragging = self.dragging();
            if (inside || (dragging && !freeze)) && self.last_pos != Some(pos) && tx.backlog() < MAX_BACKLOG {
                self.emit(tx, InputEvent::MouseMove { x: pos.0, y: pos.1 });
                self.last_pos = Some(pos);
            }
            for (i, vk) in [0x01u8, 0x02, 0x04].into_iter().enumerate() {
                let down = key_down(vk);
                if down == self.raw_buttons[i] {
                    continue;
                }
                self.raw_buttons[i] = down;
                // 그림 위에서 누른 것만 보낸다(제목 표시줄, 테두리, 탭 줄을 누른 것은 이 PC의 창 조작이다).
                if down && inside && self.send {
                    if self.last_pos != Some(pos) {
                        self.emit(tx, InputEvent::MouseMove { x: pos.0, y: pos.1 });
                        self.last_pos = Some(pos);
                    }
                    self.sent_buttons[i] = true;
                    self.emit(tx, InputEvent::MouseButton { button: i as u8, down: true });
                } else if !down && self.sent_buttons[i] {
                    self.sent_buttons[i] = false;
                    self.emit(tx, InputEvent::MouseButton { button: i as u8, down: false });
                }
            }
            if wheel != 0 && inside {
                let delta = wheel.clamp(-32768, 32767) as i16;
                self.emit(tx, InputEvent::Wheel { delta });
            }
        }

        // 전체 화면에서 가로챈 시스템 키(Windows 키, Alt+Tab 등).
        for (vk, d) in win::take_grabbed_keys() {
            self.grabbed[vk as usize] = d;
            // 한/영 키를 원격에 누르기 전에, 원격에 눌린 채로 가 있는 수식 키를 뗀다(Ctrl+한/영처럼 수식 키와 함께 가면
            // 원격 입력기가 한/영을 안 바꿀 수 있다). Ctrl+한/영으로 누르던 버릇대로 눌러도 원격 한/영이 바뀐다.
            if vk == 0x15 && d {
                let ups = self.modifier_ups();
                if !ups.is_empty() {
                    win::keylog(format!("한/영 키를 원격으로 보내기 전에 원격 수식 키 떼기 {}", ime_release_note(&ups)));
                }
                for ev in ups {
                    self.emit(tx, ev);
                }
            }
            self.emit(tx, InputEvent::Key { vk, down: d, ext: win::ime_ext(vk) });
        }
        // 전체 화면에서 훅이 가로챈 '원격 바탕화면', '원격 창 전환' 단축키.
        for id in win::take_grabbed_macros() {
            self.run_macro(id, tx);
        }
        let (evs, cuts) = self.key_events(&key_down, keys, Instant::now(), tx.backlog() < MAX_BACKLOG);
        for ev in evs {
            self.emit(tx, ev);
        }
        cuts
    }

    /// 키 상태(`down`)를 읽어 호스트로 보낼 키 사건과 이 창이 먹은 단축키를 만든다.
    /// 단축키의 마지막 키(End, 화살표 등)는 누를 때도 뗄 때도 보내지 않는다. Ctrl/Alt/Shift는 그대로 보내고 그대로 뗀다.
    /// `room`이 false면(보낼 줄이 밀림) 키 반복은 건너뛴다.
    fn key_events(
        &mut self,
        down: &dyn Fn(u8) -> bool,
        keys: &Hotkeys,
        now: Instant,
        room: bool,
    ) -> (Vec<InputEvent>, Vec<Shortcut>) {
        // 전체 화면에서는 Ctrl, Alt, Windows 키를 훅이 막아 이 PC 상태에 안 보이므로 가로챈 상태(`grabbed`)도 본다.
        let g = |a: u8, b: u8| self.grabbed[a as usize] || self.grabbed[b as usize];
        let alt_grabbed = g(0xA4, 0xA5);
        let ctrl = down(0xA2) || down(0xA3) || g(0xA2, 0xA3);
        let alt = down(0xA4) || down(0xA5) || alt_grabbed;
        let shift = down(0xA0) || down(0xA1);
        let win = down(0x5B) || down(0x5C) || g(0x5B, 0x5C);
        let ime_combo = keys.get(KeyAction::RemoteIme).map(|k| k.pack()).unwrap_or(0);
        let mut evs = Vec::new();
        let mut cuts = Vec::new();
        for vk in 8u8..=254 {
            // 좌우 구분이 없는 Shift/Ctrl/Alt는 건너뛴다. 좌우 구분이 있는 쪽(0xA0~0xA5)으로 보낸다.
            if matches!(vk, 0x10..=0x12) {
                continue;
            }
            let d = down(vk);
            if d == self.keys[vk as usize] {
                continue;
            }
            self.keys[vk as usize] = d;
            if d {
                // 원격 한/영 전환. 보통은 키보드 훅이 먼저 가로채 여기에 오지 않는다(훅이 못 받은 경우의 대비).
                // 기본(한/영 키 하나)이면 `Pass`라 아래에서 한/영 키를 그대로 원격에 보낸다. 조합(Ctrl+한/영 등)으로 정했으면
                // 한/영 키 혼자는 이 PC의 입력기가 이미 썼으므로 원격에는 보내지 않는다(보내면 두 PC가 함께 바뀐다).
                match ime_route(crate::hotkey::pack_state(vk, ctrl, alt, shift, win), ime_combo) {
                    ImeRoute::Pass => {}
                    route => {
                        self.eaten[vk as usize] = true;
                        if self.repeat.is_some_and(|(r, _)| r == vk) {
                            self.repeat = None;
                        }
                        if route == ImeRoute::Toggle {
                            let toggle = self.ime_toggle_events(win::ime_ext(0x15));
                            win::keylog(format!("vk=0x{vk:02X} 누름(창 상태 읽기) -> 원격 한/영 전환, 원격 수식 키 떼기 {}", ime_release_note(&toggle)));
                            evs.extend(toggle);
                        } else if vk == 0x15 {
                            win::keylog("vk=0x15 누름(창 상태 읽기) -> 한/영 키 혼자는 이 PC가 처리(원격으로 안 보냄)".into());
                        }
                        continue;
                    }
                }
                // Alt+F4는 이 창을 닫는 데 쓴다. 호스트로는 보내지 않는다. 전체 화면(Alt를 훅이 막음)에서는 원격 PC로 간다.
                let close = vk == 0x73 && alt && !alt_grabbed;
                let cut = if close { None } else { shortcut(vk, ctrl, alt, shift, win, keys) };
                if close || cut.is_some() {
                    self.eaten[vk as usize] = true;
                    cuts.extend(cut);
                    if self.repeat.is_some_and(|(r, _)| r == vk) {
                        self.repeat = None;
                    }
                    continue;
                }
            } else if std::mem::take(&mut self.eaten[vk as usize]) {
                continue;
            }
            evs.push(InputEvent::Key { vk, down: d, ext: false });
            if d && !no_repeat(vk) {
                self.repeat = Some((vk, now + REPEAT_DELAY));
            } else if !d && self.repeat.is_some_and(|(r, _)| r == vk) {
                self.repeat = None;
            }
        }
        if let Some((vk, at)) = self.repeat {
            if now >= at && room {
                evs.push(InputEvent::Key { vk, down: true, ext: false });
                self.repeat = Some((vk, now + REPEAT_EVERY));
            }
        }
        (evs, cuts)
    }

    /// 훅이 가로챈 원격용 단축키를 원격 PC에 보낼 키 순서로 바꿔 보낸다. 0은 Win+D(바탕화면 보기), 1은 Alt+Tab(창 전환),
    /// 2는 Win+Shift+S(화면 캡처). 지금 누르고 있는 수식 키(단축키를 누르려고 눌렀던 Alt 등)는 원격에서 먼저 떼서
    /// 원격에는 정확히 그 키만 간다.
    fn run_macro(&mut self, id: u8, tx: &mut InputTx) {
        let evs = if id == win::MACRO_IME {
            let evs = self.ime_toggle_events(win::ime_ext(0x15));
            win::keylog(format!("원격 한/영 전환 보냄: 원격 수식 키 떼기 {}, 한/영 확장={}", ime_release_note(&evs), win::ime_ext(0x15)));
            evs
        } else {
            self.macro_events(id)
        };
        for ev in evs {
            self.emit(tx, ev);
        }
    }

    /// 원격 한/영 전환으로 보낼 키 사건: 원격에 눌린 채로 가 있는 Shift/Ctrl/Alt/Win을 먼저 떼고(Ctrl+한/영이
    /// 되면 한/영이 안 바뀔 수 있다) 한/영 키를 눌렀다 뗄다. 뗄 수식 키는 다시 누르지 않는다(원격용 단축키와 같다).
    /// `keys`, `grabbed`는 그대로 두어 사용자가 수식 키를 뗄 때 떼기가 한 번 더 가고(해롭지 않다) `release_all` 흐름도 그대로다.
    fn ime_toggle_events(&self, ext: bool) -> Vec<InputEvent> {
        let mut evs = self.modifier_ups();
        evs.push(InputEvent::Key { vk: 0x15, down: true, ext });
        evs.push(InputEvent::Key { vk: 0x15, down: false, ext });
        evs
    }

    /// 원격에 눌린 채로 가 있는 Shift/Ctrl/Alt/Win(보낸 것 `keys`, 가로챈 것 `grabbed`)을 떼는 키 사건.
    /// 한/영 키를 원격에 보내기 바로 전에 쓴다. 눌림 추적은 건드리지 않는다.
    fn modifier_ups(&self) -> Vec<InputEvent> {
        let mut evs = Vec::new();
        for v in [0xA0u8, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C] {
            if self.keys[v as usize] || self.grabbed[v as usize] {
                evs.push(InputEvent::Key { vk: v, down: false, ext: false });
            }
        }
        evs
    }

    /// `run_macro`가 보낼 키 사건들(시험하려고 따로 뺐다).
    fn macro_events(&self, id: u8) -> Vec<InputEvent> {
        let key = |vk: u8, down: bool| InputEvent::Key { vk, down, ext: false };
        let held = |vks: &[u8]| vks.iter().any(|v| self.keys[*v as usize] || self.grabbed[*v as usize]);
        // 이 단축키가 원격에서 쓰는 수식 키(Win, Alt, Shift)와 마지막 키.
        let (need_win, need_alt, need_shift, last) = match id {
            0 => (true, false, false, 0x44u8),
            1 => (false, true, false, 0x09),
            _ => (true, false, true, 0x53),
        };
        let mut evs = Vec::new();
        // 원격에 눌린 채로 가 있는 Shift/Ctrl/Alt/Win 중 필요 없는 것을 뗀다.
        for (vks, needed) in [(&[0xA0u8, 0xA1][..], need_shift), (&[0xA2, 0xA3][..], false), (&[0xA4, 0xA5][..], need_alt), (&[0x5B, 0x5C][..], need_win)] {
            if !needed {
                for &v in vks {
                    if held(&[v]) {
                        evs.push(key(v, false));
                    }
                }
            }
        }
        // 필요한데 눌려 있지 않은 수식 키는 우리가 눌렀다가 마지막에 뗀다(사용자가 누르고 있는 것은 그대로 둔다).
        let mut pressed = Vec::new();
        for (vks, needed, vk) in [(&[0x5Bu8, 0x5C][..], need_win, 0x5Bu8), (&[0xA4, 0xA5][..], need_alt, 0xA4), (&[0xA0, 0xA1][..], need_shift, 0xA0)] {
            if needed && !held(vks) {
                evs.push(key(vk, true));
                pressed.push(vk);
            }
        }
        evs.extend([key(last, true), key(last, false)]);
        for vk in pressed.into_iter().rev() {
            evs.push(key(vk, false));
        }
        evs
    }

    /// 누른 채로 보낸 키와 버튼을 모두 뗀다. 창이 비활성이 되거나 닫힐 때, 메뉴를 열 때 부른다.
    fn release_all(&mut self, tx: &mut InputTx) {
        let _ = win::take_grabbed_keys();
        for vk in 8u8..=254 {
            if std::mem::take(&mut self.grabbed[vk as usize]) {
                self.emit(tx, InputEvent::Key { vk, down: false, ext: win::ime_ext(vk) });
            }
        }
        for vk in 8u8..=254 {
            let was = std::mem::take(&mut self.keys[vk as usize]);
            let eaten = std::mem::take(&mut self.eaten[vk as usize]);
            if was && !eaten {
                self.emit(tx, InputEvent::Key { vk, down: false, ext: false });
            }
        }
        for i in 0..3 {
            if std::mem::take(&mut self.sent_buttons[i]) {
                self.emit(tx, InputEvent::MouseButton { button: i as u8, down: false });
            }
        }
        self.raw_buttons = [false; 3];
        self.repeat = None;
    }
}

/// 창과 상관없는 계산(단위 시험 대상).
mod logic {
    use super::*;

    /// 창 안의 점 (x, y)를 화면 그림 위의 위치(0..=65535)로 바꾼다. 창 크기 (cw, ch) 안에 그림 (bw, bh)가
    /// 비율을 유지한 채 가운데에 놓인다고 본다. 점이 그림 밖이면 가장 가까운 가장자리로 붙이고 false를 함께 돌려준다.
    pub fn map_to_image(x: i32, y: i32, cw: i32, ch: i32, bw: usize, bh: usize) -> Option<((u16, u16), bool)> {
        let (ox, oy, dw, dh) = letterbox(bw, bh, cw, ch)?;
        let inside = x >= ox && x < ox + dw && y >= oy && y < oy + dh;
        let norm = |v: i32, len: i32| ((v.clamp(0, len - 1) as i64 * 65535 + (len as i64 - 1) / 2) / (len as i64 - 1)) as u16;
        Some(((norm(x - ox, dw), norm(y - oy, dh)), inside))
    }

    /// 창 (cw, ch) 안에 그림 (bw, bh)를 비율을 지켜 가장 크게 놓은 자리 (x, y, 가로, 세로).
    /// 그리는 쪽(gpu/viewer.rs의 letterbox)과 같은 정수 계산을 쓴다.
    pub fn letterbox(bw: usize, bh: usize, cw: i32, ch: i32) -> Option<(i32, i32, i32, i32)> {
        if cw <= 0 || ch <= 0 || bw == 0 || bh == 0 {
            return None;
        }
        let (vw, vh, w, h) = (bw as i64, bh as i64, cw as i64, ch as i64);
        let (dw, dh) = if w * vh <= h * vw { (cw, (w * vh / vw) as i32) } else { ((h * vw / vh) as i32, ch) };
        if dw < 2 || dh < 2 {
            return None;
        }
        Some(((cw - dw) / 2, (ch - dh) / 2, dw, dh))
    }

    /// 탭 하나.
    #[derive(Clone, Debug, PartialEq)]
    pub struct TabInfo {
        /// 누르면 보여 줄 것. None이면 고를 것이 없는 탭(모니터 정보를 아직 모를 때의 '지금 화면').
        pub target: Option<Target>,
        pub label: String,
        /// 풍선에 보여 줄 크기.
        pub size: (i32, i32),
        pub primary: bool,
        /// '모든 모니터' 탭(아이콘만 그린다).
        pub all: bool,
        /// 모니터 탭이면 `monitors` 안의 번호.
        pub mon: Option<usize>,
    }

    pub fn monitor_label(m: &MonInfo, i: usize) -> String {
        if m.name.trim().is_empty() { format!("모니터 {}", i + 1) } else { m.name.trim().to_string() }
    }

    /// 모니터들을 모두 덮는 사각형 (x, y, 가로, 세로).
    pub fn bounds(monitors: &[MonInfo]) -> Option<(i32, i32, i32, i32)> {
        let x0 = monitors.iter().map(|m| m.x).min()?;
        let y0 = monitors.iter().map(|m| m.y).min()?;
        let x1 = monitors.iter().map(|m| m.x + m.w).max()?;
        let y1 = monitors.iter().map(|m| m.y + m.h).max()?;
        Some((x0, y0, x1 - x0, y1 - y0))
    }

    /// 탭 목록. 모니터가 둘 이상이면 '모든 모니터' 탭이 맨 앞에 온다. 모니터 정보가 없으면 '지금 화면' 하나.
    pub fn tab_list(monitors: &[MonInfo], image: (usize, usize)) -> Vec<TabInfo> {
        if monitors.is_empty() {
            return vec![TabInfo {
                target: None,
                label: "지금 화면".into(),
                size: (image.0 as i32, image.1 as i32),
                primary: false,
                all: false,
                mon: None,
            }];
        }
        let mut tabs = Vec::new();
        if monitors.len() >= 2 {
            let (_, _, w, h) = bounds(monitors).unwrap_or_default();
            tabs.push(TabInfo {
                target: Some(Target::All),
                label: "모든 모니터".into(),
                size: (w, h),
                primary: false,
                all: true,
                mon: None,
            });
        }
        for (i, m) in monitors.iter().enumerate() {
            tabs.push(TabInfo {
                target: Some(Target::Monitor(m.index)),
                label: monitor_label(m, i),
                size: (m.w, m.h),
                primary: m.primary,
                all: false,
                mon: Some(i),
            });
        }
        tabs
    }

    /// 탭을 왼쪽부터 놓는다. `wants`는 탭마다 바라는 너비, `start`..`right`가 쓸 수 있는 곳, 탭 사이 `gap`.
    /// 모자라면 넓은 탭부터 같은 너비로 줄인다(최소 `min_w`). 돌려주는 것은 탭마다 (왼쪽, 오른쪽).
    pub fn layout_tabs(wants: &[i32], start: i32, right: i32, gap: i32, min_w: i32) -> Vec<(i32, i32)> {
        let n = wants.len() as i32;
        if n == 0 {
            return Vec::new();
        }
        let avail = (right - start - gap * (n - 1)).max(0);
        let total: i32 = wants.iter().sum();
        let mut cap = i32::MAX;
        if total > avail {
            let mut sorted = wants.to_vec();
            sorted.sort_unstable();
            let mut remaining = avail;
            for (i, w) in sorted.iter().enumerate() {
                let even = remaining / (n - i as i32);
                if *w <= even {
                    remaining -= w;
                } else {
                    cap = even;
                    break;
                }
            }
        }
        let mut x = start;
        wants
            .iter()
            .map(|w| {
                let w = (*w).min(cap).max(min_w);
                let r = (x, x + w);
                x += w + gap;
                r
            })
            .collect()
    }

    /// 이 창이 먹는 단축키.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Shortcut {
        Sas,
        Prev,
        Next,
        All,
        /// 1부터 센 모니터 번호.
        Monitor(u8),
        ToggleTabs,
        Menu,
        Fullscreen,
        Sound,
    }

    /// 키 `vk`가 눌렸을 때(수식 키 상태와 함께) 단축키인지 본다.
    /// 설정에서 고른 단축키(`keys`)가 먼저고, 그 밖에 Ctrl+Alt+Shift+0~9는 늘 '전체 보기'와 모니터 번호 고르기다.
    pub fn shortcut(vk: u8, ctrl: bool, alt: bool, shift: bool, win: bool, keys: &Hotkeys) -> Option<Shortcut> {
        if let Some(a) = keys.find(vk, ctrl, alt, shift, win) {
            return Some(match a {
                // 원격 바탕화면, 원격 창 전환은 키보드 훅이 가로채 `run_macro`가 원격 PC로 보낸다(여기서는 단축키가 아니다).
                // 원격 한/영 전환은 `ime_route`가 따로 본다.
                KeyAction::RemoteDesktop | KeyAction::RemoteTab | KeyAction::RemoteCapture | KeyAction::RemoteIme => return None,
                KeyAction::NextMonitor => Shortcut::Next,
                KeyAction::PrevMonitor => Shortcut::Prev,
                KeyAction::Fullscreen => Shortcut::Fullscreen,
                KeyAction::Menu => Shortcut::Menu,
                KeyAction::ToggleTabs => Shortcut::ToggleTabs,
                KeyAction::Sound => Shortcut::Sound,
                KeyAction::Sas => Shortcut::Sas,
            });
        }
        if !(ctrl && alt && shift) || win {
            return None;
        }
        match vk {
            0x30 | 0x60 => Some(Shortcut::All),
            0x31..=0x39 => Some(Shortcut::Monitor(vk - 0x30)),
            0x61..=0x69 => Some(Shortcut::Monitor(vk - 0x60)),
            _ => None,
        }
    }

    /// 탭 순서로 이전(-1)/다음(+1) 보기. 끝에서 처음으로 돈다.
    pub fn cycle_target(targets: &[Target], cur: Option<Target>, dir: i32) -> Option<Target> {
        if targets.is_empty() {
            return None;
        }
        let n = targets.len() as i32;
        let i = match cur.and_then(|c| targets.iter().position(|t| *t == c)) {
            Some(i) => i as i32 + dir,
            None if dir > 0 => 0,
            None => n - 1,
        };
        Some(targets[i.rem_euclid(n) as usize])
    }

    /// 전체 화면에서 이 PC 대신 원격 PC로 보낼 키인가. Chrome 원격 데스크톱(브라우저 키보드 잠금,
    /// Chromium `modifier_keyboard_hook_win.cc`)처럼 수식 키 Ctrl, Alt, Windows 자체를 이 PC가 모르게 막는다.
    /// 이 PC가 Alt를 모르면 Tab은 그냥 Tab이라 이 PC의 창 전환이 열릴 수 없고, Windows 키를 모르면 Win+D도 그냥 D다.
    /// Shift는 막지 않는다(막으면 글자 대소문자가 틀어진다). 그 밖에 메뉴 키, Alt+Tab, Alt/Ctrl+Esc.
    /// 가로채 누른 키는 뗄 때도 가로챈다(`held`, `on`과 상관없이).
    pub fn grab_key(vk: u8, down: bool, alt: bool, ctrl: bool, held: bool, on: bool) -> bool {
        if !down {
            return held;
        }
        on && (held || is_grab_modifier(vk) || vk == 0x5D || (vk == 0x09 && alt) || (vk == 0x1B && (alt || ctrl)))
    }

    /// 입력기 전환 키(한/영, 한자).
    pub fn is_ime_key(vk: u8) -> bool {
        matches!(vk, 0x15 | 0x19)
    }

    /// 한/영, 한자 키의 '눌린 채' 상태를 이만큼(ms) 조용하면 믿지 않는다. 키를 누르고 있을 때 Windows가 반복해 보내는 누름은
    /// 길어야 1초 뒤에 시작해 0.5초 안쪽 간격으로 오므로, 이보다 오래 조용했다면 떼는 사건을 놓친 것이다.
    pub const IME_HELD_STALE_MS: u32 = 1500;

    /// 한/영, 한자 키를 누르는 사건이 새로 누른 것인가(원격에 한 번 보낸다), 누르고 있어서 반복해 들어온 것인가(막기만 한다).
    /// `held`: 앞서 누른 뒤 떼는 사건을 아직 못 봤다. `up_seen`: 이 키의 떼는 사건을 한 번이라도 봤다.
    /// `gap_ms`: 바로 앞의 누르는 사건부터 지난 시간.
    /// 한/영, 한자 키가 떼는 신호를 내지 않는 키보드에서는 `held`가 풀리지 않는다. 그런 키는 반복 누름도 내지 않으므로,
    /// 떼는 사건을 본 적이 없으면 누름마다 새로 누른 것으로 본다. 본 적이 있어도 오래 조용했으면(떼는 사건을 놓침) 새로 누른 것이다.
    pub fn ime_press_is_new(held: bool, up_seen: bool, gap_ms: u32) -> bool {
        !held || !up_seen || gap_ms > IME_HELD_STALE_MS
    }

    /// 눌린 키(`state`, `hotkey::pack_state` 모양)를 어디서 처리할까. `combo`는 설정의 '원격 한/영 전환' 키(0이면 없음).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ImeRoute {
        /// 원격 PC의 한/영을 바꾼다: 원격에 눌린 수식 키를 떼고 한/영 키만 누른다(`ime_toggle_events`).
        Toggle,
        /// 한/영 키지만 이 PC가 쓴다(원격에는 보내지 않는다).
        Local,
        /// 한/영 키 하나로 정했을 때(기본)의 한/영 키이거나 다른 키: 원래대로 처리한다(한/영 키는 그대로 원격으로 간다).
        Pass,
    }

    /// 기본(한/영 키 하나)이면 한/영은 모두 `Pass`(훅이 가로채 그대로 원격에 보낸다). 조합(예: Ctrl+한/영)으로 정했으면
    /// 그 조합은 `Toggle`, 한/영 키 혼자는 `Local`. 없음(0)이면 한/영은 늘 `Local`. 한/영이 아닌 조합(예: Ctrl+Shift+Space)도 정할 수 있다.
    pub fn ime_route(state: u32, combo: u32) -> ImeRoute {
        let alone = crate::hotkey::ime_alone_pack();
        if combo == alone {
            return ImeRoute::Pass;
        }
        if combo != 0 && state == combo {
            return ImeRoute::Toggle;
        }
        if state & 0xFF == 0x15 { ImeRoute::Local } else { ImeRoute::Pass }
    }

    /// 전체 화면에서 통째로 막는 수식 키(좌우 Ctrl, 좌우 Alt, 좌우 Windows).
    pub fn is_grab_modifier(vk: u8) -> bool {
        matches!(vk, 0x11 | 0x12 | 0xA2..=0xA5 | 0x5B | 0x5C)
    }

    /// 모니터 배치 그림: 모니터들을 `area`(x, y, 가로, 세로) 안에 비율대로 줄여 놓은 사각형들(왼, 위, 오른, 아래).
    pub fn map_rects(monitors: &[MonInfo], area: (i32, i32, i32, i32)) -> Vec<(i32, i32, i32, i32)> {
        let Some((bx, by, bw, bh)) = bounds(monitors) else { return Vec::new() };
        let (ox, oy, mw, mh) = area;
        let kx = mw as f64 / bw.max(1) as f64;
        let ky = mh as f64 / bh.max(1) as f64;
        let fx = |v: i32| ox + ((v - bx) as f64 * kx).round() as i32;
        let fy = |v: i32| oy + ((v - by) as f64 * ky).round() as i32;
        monitors.iter().map(|m| (fx(m.x), fy(m.y), fx(m.x + m.w), fy(m.y + m.h))).collect()
    }

    /// 전체 화면에서 위쪽에 숨은 탭 줄을 내릴지. `edge`는 커서가 화면 맨 위에 닿음, `inside`는 탭 줄이나 그 아래
    /// 패널 위에 있음(또는 고정). 떠난 지 `hide_after`가 지나면 올린다. 돌려주는 것은 (내림, 떠난 때).
    pub fn reveal_step(
        shown: bool,
        edge: bool,
        inside: bool,
        left: Option<Instant>,
        now: Instant,
        hide_after: Duration,
    ) -> (bool, Option<Instant>) {
        if edge || (shown && inside) {
            return (true, None);
        }
        if !shown {
            return (false, None);
        }
        let since = left.unwrap_or(now);
        if now.duration_since(since) >= hide_after { (false, None) } else { (true, Some(since)) }
    }
}

/// GDI 그리기 도구.
mod gdi {
    //! 그리기 도구. 그림판(`MemDc`)에는 Direct2D(+DirectWrite)로 그려 모서리와 글자가 매끄럽다(안티에일리어싱).
    //! 그림판이 아닌 창 DC에 그릴 때(CPU 영상 띠 칠하기)만 GDI를 쓴다. 좌표는 모두 픽셀(96 DPI 기준 1:1).
    use super::logic::letterbox;
    use std::cell::{Cell, RefCell};
    use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
        D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
        D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
        DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
        DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory,
        IDWriteTextFormat,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, UPDATE_LAYERED_WINDOW_FLAGS, UpdateLayeredWindow};
    use windows::core::{PCWSTR, w};

    pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
    }
    pub const BAR_BG: COLORREF = rgb(22, 23, 26);
    pub const TAB_SEL: COLORREF = rgb(44, 46, 52);
    pub const TAB_HOVER: COLORREF = rgb(35, 37, 42);
    pub const TEXT: COLORREF = rgb(236, 238, 241);
    pub const TEXT_DIM: COLORREF = rgb(150, 156, 165);
    pub const ACCENT: COLORREF = rgb(96, 160, 255);
    pub const SEP: COLORREF = rgb(52, 54, 60);
    pub const POP_BG: COLORREF = rgb(30, 31, 35);
    pub const POP_BORDER: COLORREF = rgb(60, 62, 68);
    pub const MENU_OFF: COLORREF = rgb(110, 112, 118);
    pub const VIDEO_BG: COLORREF = rgb(0, 0, 0);

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    struct Gfx {
        d2d: ID2D1Factory,
        dw: IDWriteFactory,
        round: Option<ID2D1StrokeStyle>,
    }

    struct Canvas {
        dc: isize,
        rt: ID2D1DCRenderTarget,
        off: (f32, f32),
    }

    thread_local! {
        static GFX: RefCell<Option<Option<Gfx>>> = const { RefCell::new(None) };
        static CANVAS: RefCell<Vec<Canvas>> = const { RefCell::new(Vec::new()) };
        /// 글꼴(HFONT)마다 같은 크기·굵기의 DirectWrite 글꼴.
        static FONTS: RefCell<Vec<(isize, IDWriteTextFormat)>> = const { RefCell::new(Vec::new()) };
    }

    fn gfx<R>(f: impl FnOnce(&Gfx) -> R) -> Option<R> {
        GFX.with(|g| {
            let mut g = g.borrow_mut();
            if g.is_none() {
                let made = unsafe {
                    let d2d: Option<ID2D1Factory> = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok();
                    let dw: Option<IDWriteFactory> = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok();
                    match (d2d, dw) {
                        (Some(d2d), Some(dw)) => {
                            let props = D2D1_STROKE_STYLE_PROPERTIES {
                                startCap: D2D1_CAP_STYLE_ROUND,
                                endCap: D2D1_CAP_STYLE_ROUND,
                                ..Default::default()
                            };
                            let round = d2d.CreateStrokeStyle(&props, None).ok();
                            Some(Gfx { d2d, dw, round })
                        }
                        _ => None,
                    }
                };
                *g = Some(made);
            }
            g.as_ref().and_then(|g| g.as_ref()).map(f)
        })
    }

    pub fn font(px: i32, weight: i32) -> HFONT {
        let face = wide("Malgun Gothic\0");
        let f = unsafe {
            CreateFontW(
                -px.max(6),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                PCWSTR(face.as_ptr()),
            )
        };
        // 굵은 글씨는 600(조금 덜 굵게)으로: 요즘 화면처럼 가볍게 보인다.
        let dw_weight = if weight >= 600 { 600 } else { 400 };
        let fmt = gfx(|g| unsafe {
            let fmt =
                g.dw.CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT(dw_weight),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    px.max(6) as f32,
                    w!("ko-kr"),
                )
                .ok()?;
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let sign = g.dw.CreateEllipsisTrimmingSign(&fmt).ok();
            let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            let _ = fmt.SetTrimming(&trim, sign.as_ref());
            Some(fmt)
        })
        .flatten();
        if let Some(fmt) = fmt {
            FONTS.with(|fs| fs.borrow_mut().push((f.0 as isize, fmt)));
        }
        f
    }

    /// 글꼴을 지운다(DirectWrite 쪽 짝도).
    pub fn free_font(f: HFONT) {
        FONTS.with(|fs| fs.borrow_mut().retain(|(h, _)| *h != f.0 as isize));
        unsafe {
            let _ = DeleteObject(f.into());
        }
    }

    fn text_format(f: HFONT) -> Option<IDWriteTextFormat> {
        FONTS.with(|fs| fs.borrow().iter().find(|(h, _)| *h == f.0 as isize).map(|(_, t)| t.clone()))
    }

    /// 화면 밖 그림판(깜빡이지 않게 여기에 그린 뒤 한 번에 옮긴다). 32비트(투명도 포함) 그림에 Direct2D로 그린다.
    pub struct MemDc {
        pub dc: HDC,
        bmp: HBITMAP,
        old: HGDIOBJ,
        pub w: i32,
        pub h: i32,
        bits: *mut u8,
        drawing: Cell<bool>,
    }

    impl MemDc {
        pub fn new(w: i32, h: i32) -> Self {
            let (w, h) = (w.max(1), h.max(1));
            unsafe {
                let dc = CreateCompatibleDC(None);
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits = std::ptr::null_mut();
                let bmp = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
                let old = SelectObject(dc, bmp.into());
                if !bits.is_null() {
                    std::ptr::write_bytes(bits as *mut u8, 0, (w * h * 4) as usize);
                }
                SetBkMode(dc, TRANSPARENT);
                let m = MemDc { dc, bmp, old, w, h, bits: bits as *mut u8, drawing: Cell::new(false) };
                let rt = gfx(|g| {
                    let props = D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        dpiX: 96.0,
                        dpiY: 96.0,
                        usage: D2D1_RENDER_TARGET_USAGE_NONE,
                        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
                    };
                    g.d2d.CreateDCRenderTarget(&props).ok()
                })
                .flatten();
                if let Some(rt) = rt {
                    if rt.BindDC(dc, &rect(0, 0, w, h)).is_ok() {
                        rt.BeginDraw();
                        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                        m.drawing.set(true);
                        CANVAS.with(|c| c.borrow_mut().push(Canvas { dc: dc.0 as isize, rt, off: (0.0, 0.0) }));
                    }
                }
                m
            }
        }

        /// 앞으로 그리는 것을 (x, y)만큼 옮겨 그린다(그림자 여백 안쪽에 내용을 그릴 때).
        pub fn set_offset(&self, x: i32, y: i32) {
            CANVAS.with(|c| {
                if let Some(cv) = c.borrow_mut().iter_mut().find(|cv| cv.dc == self.dc.0 as isize) {
                    cv.off = (x as f32, y as f32);
                }
            });
        }

        /// 그리기를 마무리한다(옮기기 전에 꼭). 여러 번 불러도 된다.
        pub fn finish(&self) {
            if self.drawing.replace(false) {
                CANVAS.with(|c| {
                    let mut c = c.borrow_mut();
                    if let Some(i) = c.iter().position(|cv| cv.dc == self.dc.0 as isize) {
                        let cv = c.remove(i);
                        unsafe {
                            let _ = cv.rt.EndDraw(None, None);
                        }
                    }
                });
                unsafe {
                    let _ = GdiFlush();
                }
            }
        }

        pub fn blit(&self, hwnd: HWND, x: i32, y: i32) {
            self.finish();
            unsafe {
                let hdc = GetDC(Some(hwnd));
                let _ = BitBlt(hdc, x, y, self.w, self.h, Some(self.dc), 0, 0, SRCCOPY);
                ReleaseDC(Some(hwnd), hdc);
            }
        }

        /// 투명도가 있는 그림을 떠 있는 창(WS_EX_LAYERED)에 그대로 올린다. `at`이 있으면 그 화면 좌표로 옮긴다.
        pub fn present(&self, hwnd: HWND, at: Option<(i32, i32)>) {
            self.finish();
            let dst = at.map(|(x, y)| POINT { x, y });
            let size = SIZE { cx: self.w, cy: self.h };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            unsafe {
                let _ = UpdateLayeredWindow(
                    hwnd,
                    None,
                    dst.as_ref().map(|p| p as *const POINT),
                    Some(&size),
                    Some(self.dc),
                    Some(&POINT::default()),
                    COLORREF(0),
                    Some(&blend),
                    UPDATE_LAYERED_WINDOW_FLAGS(2),
                );
            }
        }

        /// 시험용: SKYLANE_UI_DUMP 폴더가 있으면 그림을 회색 바탕에 얹어 PNG로 남긴다.
        pub fn dump(&self, name: &str) {
            let Some(dir) = std::env::var_os("SKYLANE_UI_DUMP") else { return };
            self.finish();
            if self.bits.is_null() {
                return;
            }
            let px = unsafe { std::slice::from_raw_parts(self.bits as *const u32, (self.w * self.h) as usize) };
            let bg = 0x60u32;
            let rgb: Vec<u32> = px
                .iter()
                .map(|p| {
                    let a = p >> 24;
                    let ch = |s: u32| ((p >> s) & 0xFF) + bg * (255 - a) / 255;
                    (ch(16).min(255) << 16) | (ch(8).min(255) << 8) | ch(0).min(255)
                })
                .collect();
            let path = std::path::Path::new(&dir).join(format!("{name}.png"));
            let _ = crate::save_png(&path, self.w as usize, self.h as usize, &rgb);
        }
    }

    impl Drop for MemDc {
        fn drop(&mut self) {
            self.finish();
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bmp.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    /// 이 DC가 그림판이면 그 Direct2D 대상과 옮김값으로 `f`를 부른다.
    fn on_canvas<R>(dc: HDC, f: impl FnOnce(&ID2D1DCRenderTarget, (f32, f32)) -> R) -> Option<R> {
        CANVAS.with(|c| c.try_borrow().ok().and_then(|c| c.iter().find(|cv| cv.dc == dc.0 as isize).map(|cv| f(&cv.rt, cv.off))))
    }

    fn color_f(c: COLORREF, a: f32) -> D2D1_COLOR_F {
        let v = c.0;
        D2D1_COLOR_F {
            r: (v & 0xFF) as f32 / 255.0,
            g: ((v >> 8) & 0xFF) as f32 / 255.0,
            b: ((v >> 16) & 0xFF) as f32 / 255.0,
            a,
        }
    }

    fn brush(rt: &ID2D1DCRenderTarget, c: COLORREF, a: f32) -> Option<ID2D1SolidColorBrush> {
        unsafe { rt.CreateSolidColorBrush(&color_f(c, a), None).ok() }
    }

    fn rf(rc: RECT, off: (f32, f32)) -> D2D_RECT_F {
        D2D_RECT_F {
            left: rc.left as f32 + off.0,
            top: rc.top as f32 + off.1,
            right: rc.right as f32 + off.0,
            bottom: rc.bottom as f32 + off.1,
        }
    }

    pub fn fill(dc: HDC, rc: RECT, color: COLORREF) {
        let done = on_canvas(dc, |rt, off| unsafe {
            if let Some(b) = brush(rt, color, 1.0) {
                rt.FillRectangle(&rf(rc, off), &b);
            }
        });
        if done.is_none() {
            unsafe {
                let b = CreateSolidBrush(color);
                FillRect(dc, &rc, b);
                let _ = DeleteObject(b.into());
            }
        }
    }

    /// 반투명 둥근 사각형. `radius`는 모서리 지름(GDI RoundRect와 같은 뜻).
    pub fn round_a(dc: HDC, rc: RECT, radius: i32, color: COLORREF, alpha: f32) {
        on_canvas(dc, |rt, off| unsafe {
            if let Some(b) = brush(rt, color, alpha) {
                let r = (radius as f32 / 2.0).min((rc.right - rc.left) as f32 / 2.0).min((rc.bottom - rc.top) as f32 / 2.0);
                let rr = D2D1_ROUNDED_RECT { rect: rf(rc, off), radiusX: r, radiusY: r };
                rt.FillRoundedRectangle(&rr, &b);
            }
        });
    }

    /// 둥근 사각형 테두리(선 두께 `width`).
    pub fn stroke_round(dc: HDC, rc: RECT, radius: i32, width: f32, color: COLORREF, alpha: f32) {
        on_canvas(dc, |rt, off| unsafe {
            if let Some(b) = brush(rt, color, alpha) {
                let h = width / 2.0;
                let mut r = rf(rc, off);
                (r.left, r.top, r.right, r.bottom) = (r.left + h, r.top + h, r.right - h, r.bottom - h);
                let rad = ((radius as f32 / 2.0) - h).max(0.0).min((r.right - r.left) / 2.0).min((r.bottom - r.top) / 2.0);
                let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: rad, radiusY: rad };
                rt.DrawRoundedRectangle(&rr, &b, width, None);
            }
        });
    }

    /// 둥근 사각형. `border`가 있으면 1px 테두리도 그린다.
    pub fn round(dc: HDC, rc: RECT, radius: i32, color: COLORREF, border: Option<COLORREF>) {
        round_a(dc, rc, radius, color, 1.0);
        if let Some(c) = border {
            stroke_round(dc, rc, radius, 1.0, c, 1.0);
        }
    }

    /// 떠 있는 판 아래 부드러운 그림자. `spread`만큼 바깥으로 번진다.
    pub fn shadow(dc: HDC, rc: RECT, radius: i32, spread: i32) {
        let n = spread.max(1);
        for i in (1..=n).rev() {
            let k = 1.0 - i as f32 / (n as f32 + 1.0);
            let r = RECT { left: rc.left - i, top: rc.top - i + n / 3, right: rc.right + i, bottom: rc.bottom + i + n / 3 };
            round_a(dc, r, radius + i * 2, rgb(0, 0, 0), 0.055 * k * k);
        }
    }

    pub fn ellipse(dc: HDC, rc: RECT, color: COLORREF) {
        ellipse_a(dc, rc, color, 1.0);
    }

    pub fn ellipse_a(dc: HDC, rc: RECT, color: COLORREF, alpha: f32) {
        on_canvas(dc, |rt, off| unsafe {
            if let Some(b) = brush(rt, color, alpha) {
                let r = rf(rc, off);
                let e = D2D1_ELLIPSE {
                    point: windows_numerics::Vector2 { X: (r.left + r.right) / 2.0, Y: (r.top + r.bottom) / 2.0 },
                    radiusX: (r.right - r.left) / 2.0,
                    radiusY: (r.bottom - r.top) / 2.0,
                };
                rt.FillEllipse(&e, &b);
            }
        });
    }

    /// 꺾은선(끝이 둥근 선).
    pub fn lines(dc: HDC, pts: &[POINT], width: i32, color: COLORREF) {
        let round = gfx(|g| g.round.clone()).flatten();
        on_canvas(dc, |rt, off| unsafe {
            if let Some(b) = brush(rt, color, 1.0) {
                let p = |q: &POINT| windows_numerics::Vector2 { X: q.x as f32 + off.0 + 0.5, Y: q.y as f32 + off.1 + 0.5 };
                for w in pts.windows(2) {
                    rt.DrawLine(p(&w[0]), p(&w[1]), &b, width.max(1) as f32, round.as_ref());
                }
            }
        });
    }

    /// 이 사각형 밖에는 그리지 않는다(`pop_clip`으로 푼다). 옮김값이 적용된 좌표다.
    pub fn push_clip(dc: HDC, rc: RECT) {
        on_canvas(dc, |rt, off| unsafe {
            rt.PushAxisAlignedClip(&rf(rc, off), windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED);
        });
    }

    pub fn pop_clip(dc: HDC) {
        on_canvas(dc, |rt, _| unsafe { rt.PopAxisAlignedClip() });
    }

    /// 실수 좌표 꺾은선(끝이 둥근 선).
    pub fn linesf(dc: HDC, pts: &[(f32, f32)], width: f32, color: COLORREF, alpha: f32) {
        let round = gfx(|g| g.round.clone()).flatten();
        on_canvas(dc, |rt, off| unsafe {
            if let Some(b) = brush(rt, color, alpha) {
                let p = |q: (f32, f32)| windows_numerics::Vector2 { X: q.0 + off.0, Y: q.1 + off.1 };
                for w in pts.windows(2) {
                    rt.DrawLine(p(w[0]), p(w[1]), &b, width, round.as_ref());
                }
            }
        });
    }

    /// 선 아이콘(16칸 격자에 그린 모양을 `size`에 맞춘다). (cx, cy)는 가운데.
    pub fn icon(dc: HDC, name: &str, cx: i32, cy: i32, size: i32, color: COLORREF) {
        let u = size as f32 / 16.0;
        let (ox, oy) = (cx as f32 - 8.0 * u, cy as f32 - 8.0 * u);
        let at = |x: f32, y: f32| (ox + x * u, oy + y * u);
        let w = (1.5 * u).max(1.0);
        let line = |pts: &[(f32, f32)]| {
            let v: Vec<(f32, f32)> = pts.iter().map(|&(x, y)| at(x, y)).collect();
            linesf(dc, &v, w, color, 1.0);
        };
        let arc = |x: f32, y: f32, r: f32, a0: f32, a1: f32| {
            let n = 18;
            let v: Vec<(f32, f32)> = (0..=n)
                .map(|i| {
                    let a = (a0 + (a1 - a0) * i as f32 / n as f32).to_radians();
                    at(x + r * a.cos(), y + r * a.sin())
                })
                .collect();
            linesf(dc, &v, w, color, 1.0);
        };
        let rr = |l: f32, t: f32, r: f32, b: f32, rad: f32| {
            let (l, t) = at(l, t);
            let (r, b) = at(r, b);
            stroke_round_f(dc, (l, t, r, b), rad * u, w, color);
        };
        match name {
            "monitor" => {
                rr(1.5, 2.5, 14.5, 11.0, 2.0);
                line(&[(8.0, 11.0), (8.0, 13.5)]);
                line(&[(5.0, 13.5), (11.0, 13.5)]);
            }
            "sound" | "sound_off" => {
                line(&[(2.0, 6.0), (4.5, 6.0), (8.0, 3.0), (8.0, 13.0), (4.5, 10.0), (2.0, 10.0), (2.0, 6.0)]);
                if name == "sound" {
                    arc(8.0, 8.0, 3.2, -45.0, 45.0);
                    arc(8.0, 8.0, 6.0, -45.0, 45.0);
                } else {
                    line(&[(10.5, 6.0), (14.5, 10.0)]);
                    line(&[(14.5, 6.0), (10.5, 10.0)]);
                }
            }
            "clip" => {
                rr(3.0, 3.0, 13.0, 14.5, 2.0);
                rr(6.0, 1.5, 10.0, 4.5, 1.0);
                line(&[(6.0, 8.5), (10.0, 8.5)]);
                line(&[(6.0, 11.0), (9.0, 11.0)]);
            }
            "tabs" => {
                rr(1.5, 2.5, 14.5, 13.5, 2.0);
                line(&[(1.5, 6.0), (14.5, 6.0)]);
                line(&[(6.5, 2.5), (6.5, 6.0)]);
            }
            "stats" => {
                line(&[(3.5, 13.0), (3.5, 9.0)]);
                line(&[(8.0, 13.0), (8.0, 3.5)]);
                line(&[(12.5, 13.0), (12.5, 6.5)]);
            }
            "full" => {
                for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                    let (x, y) = (8.0 + sx * 6.0, 8.0 + sy * 6.0);
                    line(&[(x - sx * 4.0, y), (x, y), (x, y - sy * 4.0)]);
                }
            }
            "keys" => {
                rr(1.0, 3.5, 15.0, 12.5, 2.0);
                for x in [4.5f32, 7.0, 9.5, 12.0] {
                    line(&[(x, 6.8), (x + 0.01, 6.8)]);
                }
                line(&[(5.0, 9.6), (11.0, 9.6)]);
            }
            "send" | "fetch" => {
                if name == "send" {
                    line(&[(8.0, 10.0), (8.0, 2.0)]);
                    line(&[(4.8, 5.2), (8.0, 2.0), (11.2, 5.2)]);
                } else {
                    line(&[(8.0, 2.0), (8.0, 10.0)]);
                    line(&[(4.8, 6.8), (8.0, 10.0), (11.2, 6.8)]);
                }
                line(&[(2.0, 10.0), (2.0, 14.0), (14.0, 14.0), (14.0, 10.0)]);
            }
            "folder" => {
                line(&[(1.5, 4.0), (6.0, 4.0), (7.5, 5.8), (14.5, 5.8), (14.5, 13.5), (1.5, 13.5), (1.5, 4.0)]);
                line(&[(1.5, 8.0), (14.5, 8.0)]);
            }
            "power" => {
                arc(8.0, 8.8, 5.6, -55.0, 235.0);
                line(&[(8.0, 1.8), (8.0, 8.0)]);
            }
            "x" => {
                line(&[(3.5, 3.5), (12.5, 12.5)]);
                line(&[(12.5, 3.5), (3.5, 12.5)]);
            }
            _ => {}
        }
    }

    /// 실수 좌표 둥근 사각형 테두리. `radius`는 반지름.
    pub fn stroke_round_f(dc: HDC, r: (f32, f32, f32, f32), radius: f32, width: f32, color: COLORREF) {
        on_canvas(dc, |rt, off| unsafe {
            if let Some(b) = brush(rt, color, 1.0) {
                let rect = D2D_RECT_F { left: r.0 + off.0, top: r.1 + off.1, right: r.2 + off.0, bottom: r.3 + off.1 };
                let rr = D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius };
                rt.DrawRoundedRectangle(&rr, &b, width, None);
            }
        });
    }

    /// 빈 사각형 테두리(모서리 둥글게).
    pub fn outline(dc: HDC, rc: RECT, radius: i32, width: i32, color: COLORREF) {
        stroke_round(dc, rc, radius, width.max(1) as f32, color, 1.0);
    }

    /// 한 줄 글. `flags`에 DT_LEFT/DT_RIGHT/DT_CENTER를 준다(세로 가운데, 한 줄, 넘치면 '…').
    pub fn text(dc: HDC, s: &str, rc: RECT, font: HFONT, color: COLORREF, flags: DRAW_TEXT_FORMAT) {
        if s.is_empty() || rc.right <= rc.left {
            return;
        }
        let w = wide(s);
        let drawn = text_format(font).and_then(|fmt| {
            on_canvas(dc, |rt, off| unsafe {
                let align = if flags.0 & DT_CENTER.0 != 0 {
                    DWRITE_TEXT_ALIGNMENT_CENTER
                } else if flags.0 & DT_RIGHT.0 != 0 {
                    DWRITE_TEXT_ALIGNMENT_TRAILING
                } else {
                    DWRITE_TEXT_ALIGNMENT_LEADING
                };
                let _ = fmt.SetTextAlignment(align);
                if let Some(b) = brush(rt, color, 1.0) {
                    rt.DrawText(&w, &fmt, &rf(rc, off), &b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                }
            })
        });
        if drawn.is_none() {
            let mut w = w;
            let mut rc = rc;
            unsafe {
                let of = SelectObject(dc, font.into());
                SetTextColor(dc, color);
                SetBkMode(dc, TRANSPARENT);
                DrawTextW(dc, &mut w, &mut rc, flags | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
                SelectObject(dc, of);
            }
        }
    }

    /// 글의 (가로, 세로).
    pub fn measure(_dc: HDC, s: &str, font: HFONT) -> (i32, i32) {
        measure_screen(s, font)
    }

    /// 글 크기를 잰다.
    pub fn measure_screen(s: &str, font: HFONT) -> (i32, i32) {
        let w = wide(if s.is_empty() { " " } else { s });
        let dw = text_format(font).and_then(|fmt| {
            gfx(|g| unsafe {
                let layout = g.dw.CreateTextLayout(&w, &fmt, 100000.0, 100000.0).ok()?;
                let mut m = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut m).ok()?;
                Some((m.widthIncludingTrailingWhitespace.ceil() as i32, m.height.ceil() as i32))
            })
            .flatten()
        });
        let (cx, cy) = dw.unwrap_or_else(|| unsafe {
            let dc = GetDC(None);
            let of = SelectObject(dc, font.into());
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &w, &mut size);
            SelectObject(dc, of);
            ReleaseDC(None, dc);
            (size.cx, size.cy)
        });
        (if s.is_empty() { 0 } else { cx }, cy)
    }

    pub fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT { left: l, top: t, right: r, bottom: b }
    }

    /// 모니터 아이콘(화면 + 받침). (x, y)는 왼쪽 위, w는 너비(높이는 w의 3/4).
    pub fn monitor_icon(dc: HDC, x: i32, y: i32, w: i32, color: COLORREF, s: f32) {
        let h = w * 3 / 4;
        let screen_h = h * 3 / 4;
        let lw = (1.6 * s).round() as i32;
        outline(dc, rect(x, y, x + w, y + screen_h), (3.0 * s) as i32, lw, color);
        let cx = x + w / 2;
        lines(dc, &[POINT { x: cx, y: y + screen_h }, POINT { x: cx, y: y + h }], lw, color);
        lines(dc, &[POINT { x: cx - w / 4, y: y + h }, POINT { x: cx + w / 4 + 1, y: y + h }], lw, color);
    }

    /// '모든 모니터' 아이콘(모니터 두 개).
    pub fn all_icon(dc: HDC, x: i32, y: i32, w: i32, color: COLORREF, s: f32) {
        let one = w * 11 / 20;
        monitor_icon(dc, x, y, one, color, s);
        monitor_icon(dc, x + w - one, y + (2.0 * s) as i32, one, color, s);
    }

    /// CPU로 푼 그림을 창에 비율을 지켜 그린다. 남는 띠는 검게 칠한다.
    pub fn draw_frame(hwnd: HWND, pixels: &[u32], bw: usize, bh: usize) {
        let mut rc = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() || rc.right <= 0 || rc.bottom <= 0 {
            return;
        }
        let (cw, ch) = (rc.right, rc.bottom);
        unsafe {
            let hdc = GetDC(Some(hwnd));
            match letterbox(bw, bh, cw, ch) {
                Some((x, y, w, h)) if pixels.len() >= bw * bh => {
                    let bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: bw as i32,
                            biHeight: -(bh as i32),
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    // 빠른 방식(COLORONCOLOR)으로 늘이고 줄인다. HALFTONE은 곱지만 3K 화면에서 화면 지연이
                    // 26ms -> 120ms로 늘어 쓰지 않는다(이 PC에서 잰 값).
                    SetStretchBltMode(hdc, COLORONCOLOR);
                    StretchDIBits(
                        hdc,
                        x,
                        y,
                        w,
                        h,
                        0,
                        0,
                        bw as i32,
                        bh as i32,
                        Some(pixels.as_ptr() as *const _),
                        &bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                    for r in [rect(0, 0, cw, y), rect(0, y + h, cw, ch), rect(0, y, x, y + h), rect(x + w, y, cw, y + h)] {
                        if r.right > r.left && r.bottom > r.top {
                            fill(hdc, r, VIDEO_BG);
                        }
                    }
                }
                _ => fill(hdc, rc, VIDEO_BG),
            }
            ReleaseDC(Some(hwnd), hdc);
        }
    }
}

/// 창 만들기, 창 프로시저, 탭 줄과 떠 있는 창들.
mod win {
    use super::gdi::{self, MemDc, rect};
    use super::logic::{TabInfo, bounds, layout_tabs, map_rects, reveal_step};
    use super::*;
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::sync::Once;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, ClientToScreen, CreateRoundRectRgn, DT_CENTER, DT_LEFT, DT_RIGHT, EndPaint, FW_BOLD, FW_NORMAL,
        GetMonitorInfoW, HDC, HFONT, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PAINTSTRUCT, ScreenToClient,
        SetWindowRgn,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi};
    use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{PCWSTR, w};

    /// 창 프로시저가 영상 루프에 넘기는 사건.
    pub enum Ev {
        Close,
        /// 창 크기나 위치가 바뀌었다.
        Layout,
        Dpi,
        PaintBar,
        PaintVideo,
        PaintPopup,
        /// 탭 줄에서 왼쪽 버튼을 눌렀다/뗐다(창 안 좌표).
        BarDown(i32, i32),
        BarUp(i32, i32),
        /// 떠 있는 메뉴 버튼을 눌렀다(떼면 메뉴, 끌면 버튼을 옮긴다).
        FloatDown,
        /// 모니터 패널(풍선)을 눌렀다(패널 안 좌표).
        TipDown(i32, i32),
        /// 파일 전송 카드를 눌렀다(카드 안 좌표).
        XferDown(i32, i32),
        /// 아래쪽 안내 글을 눌렀다(누르면 사라진다).
        NoticeDown,
        Drop(Vec<PathBuf>),
    }

    /// 탭 줄에서 누른 곳.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Hit {
        Tab(usize),
        /// 전체 화면 켜기/끄기 버튼.
        Full,
        Dots,
        /// 창 버튼(최소화, 최대화/이전 크기, 닫기).
        Min,
        Max,
        Close,
    }

    thread_local! {
        static EVENTS: RefCell<Vec<Ev>> = const { RefCell::new(Vec::new()) };
        static WHEEL: Cell<i32> = const { Cell::new(0) };
        /// 지금 탭 줄 높이(창 프로시저가 크기 조절 중 바로 자식 창을 맞추는 데 쓴다).
        static BAR_H: Cell<i32> = const { Cell::new(0) };
        /// Windows 자체 루프 중에 영상 루프를 한 번 돌리는 함수와 그 대상.
        static MODAL: Cell<Option<(*const (), unsafe fn(*const ()))>> = const { Cell::new(None) };
        static MODAL_DEPTH: Cell<u32> = const { Cell::new(0) };
        /// 위쪽 줄에서 누를 수 있는 곳(탭, 버튼)의 x 범위. 나머지 빈 곳은 창 제목 표시줄처럼 끌어서 창을 옮긴다.
        static CAPTION_HOT: RefCell<Vec<(i32, i32)>> = const { RefCell::new(Vec::new()) };
        /// 떠 있는 창(메뉴 버튼, 모니터 패널, 안내)의 그림자 자리. 창은 내용보다 이만큼씩 크다.
        static POP_M: Cell<i32> = const { Cell::new(0) };
        /// 모니터 패널 창이 지금 버튼 안내를 보이는 중이라 마우스를 그대로 아래 창에 넘긴다.
        static TIP_PASS: Cell<bool> = const { Cell::new(false) };
    }

    // 시스템 키 가로채기(전체 화면)가 쓰는 값: 켜짐, 원격 화면 창, 가로챈 키 사건, 가로채서 눌린 채인 키.
    // 키보드 훅은 영상 창 스레드가 아니라 전용 스레드(`HookThread`)에서 돌므로 스레드끼리 나눠 쓰는 값이다.
    static GRAB_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static GRAB_TOP: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
    static GRAB_Q: std::sync::Mutex<Vec<(u8, bool)>> = std::sync::Mutex::new(Vec::new());
    static GRAB_HELD: [std::sync::atomic::AtomicBool; 256] = [const { std::sync::atomic::AtomicBool::new(false) }; 256];
    // 원격용 단축키(0 원격 바탕화면, 1 원격 창 전환, 2 원격 화면 캡처): 키 조합(`Hotkey::pack`, 0이면 없음), 가로채서 눌린 채인 마지막 키, 가로챈 사건.
    // Windows 키는 가로채서 이 PC가 알 수 없으므로 조합 판단은 훅 스레드가 한다.
    static MACROS: [std::sync::atomic::AtomicU32; 3] = [const { std::sync::atomic::AtomicU32::new(0) }; 3];
    static MACRO_HELD: [std::sync::atomic::AtomicBool; 256] = [const { std::sync::atomic::AtomicBool::new(false) }; 256];
    static GRAB_MACRO: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

    // 한/영(0x15), 한자(0x19) 키: 이 창이 키를 원격 PC로 보낼 수 있는 상태인가, 그리고 이 PC의 진짜 키가 '확장 키'였는가
    // (한/영 키가 오른쪽 Alt 자리에 있는 한글 자판은 확장 키다. 원격 PC에도 같은 모양으로 넣는다).
    static IME_SEND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static IME_EXT: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
    // 설정의 '원격 PC 한/영 전환' 키(`Hotkey::pack`, 0이면 없음). 기본은 한/영 키 하나. 훅 스레드가 `logic::ime_route`로 판단한다.
    static IME_COMBO: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    // 한/영(0), 한자(1) 키: 마지막으로 누르는 사건이 온 시각(ms), 떼는 사건을 본 적이 있는가, 누르는 사건을 본 적이 있는가.
    // 한/영, 한자 키가 누르는 신호만 내고 떼는 신호를 내지 않는 키보드가 있고, 떼는 사건을 훅이 놓칠 수도 있다. 그러면
    // '눌린 채'가 풀리지 않아 한/영이 한 번만 원격으로 가고 그 뒤로는 막히기만 했다. 이 값들로 그런 경우를 가려낸다.
    static IME_LAST_DOWN: [std::sync::atomic::AtomicU32; 2] = [const { std::sync::atomic::AtomicU32::new(0) }; 2];
    static IME_UP_SEEN: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
    static IME_DOWN_SEEN: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
    static IME_T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    /// `GRAB_MACRO`에 넣는 '원격 한/영 전환' 사건 번호(0~2는 원격용 단축키).
    pub const MACRO_IME: u8 = 3;

    /// 훅이 가로챌 '원격 한/영 전환' 키를 정한다(0이면 없음).
    pub fn set_ime_combo(v: u32) {
        if IME_COMBO.swap(v, std::sync::atomic::Ordering::SeqCst) != v {
            keylog(format!("원격 한/영 전환 키: 0x{v:04X} (한/영 키 하나로 원격={})", v == crate::hotkey::ime_alone_pack()));
        }
    }

    /// 원격 화면이 앞일 때 한/영 키를 원격 PC로만 보낼 수 있는가(보기 전용이거나 훅이 없으면 이 PC가 쓴다).
    pub fn set_ime_send(on: bool) {
        IME_SEND.store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// 가로챈 한/영, 한자 키를 원격에 넣을 때 확장 키 표시를 붙일까(다른 키는 false).
    pub fn ime_ext(vk: u8) -> bool {
        match vk {
            0x15 | 0x19 => IME_EXT[(vk == 0x19) as usize].load(std::sync::atomic::Ordering::SeqCst),
            _ => false,
        }
    }

    /// 훅이 가로챌 원격용 단축키를 정한다.
    pub fn set_macros(m: [u32; 3]) {
        for (a, v) in MACROS.iter().zip(m) {
            a.store(v, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// 가로챈 원격용 단축키 사건(번호)을 꺼낸다.
    pub fn take_grabbed_macros() -> Vec<u8> {
        GRAB_MACRO.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }

    /// 전체 화면이고 이 창이 앞에 있을 때 Windows 키, Alt+Tab, Ctrl+Esc, Alt+Esc, Ctrl+Shift+Esc를 이 PC가 쓰지 않고
    /// 원격 PC로 보낸다(Chrome 원격 데스크톱처럼). 이 키들은 이 PC에서 먼저 처리되어 GetAsyncKeyState로는 막을 수 없어서
    /// 저수준 키보드 훅으로 가로챈다. Ctrl+Alt+Del과 Win+L은 Windows가 막지 못하게 되어 있다.
    pub fn set_key_grab(on: bool) {
        GRAB_ON.store(on, std::sync::atomic::Ordering::SeqCst);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RawInputDevice {
        usage_page: u16,
        usage: u16,
        flags: u32,
        target: *mut core::ffi::c_void,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterRawInputDevices(devices: *const RawInputDevice, count: u32, size: u32) -> i32;
        fn GetRegisteredRawInputDevices(devices: *mut RawInputDevice, count: *mut u32, size: u32) -> u32;
    }

    const RAW_SIZE: u32 = std::mem::size_of::<RawInputDevice>() as u32;

    /// 이 프로그램이 '원시 키보드 입력'(일반 데스크톱 1, 키보드 6)을 받겠다고 등록해 두었는가.
    pub fn raw_keyboard_registered() -> bool {
        let mut list = [RawInputDevice { usage_page: 0, usage: 0, flags: 0, target: std::ptr::null_mut() }; 16];
        let mut n = list.len() as u32;
        let got = unsafe { GetRegisteredRawInputDevices(list.as_mut_ptr(), &mut n, RAW_SIZE) };
        if got == u32::MAX {
            return false;
        }
        list[..(got as usize).min(list.len())].iter().any(|d| d.usage_page == 1 && d.usage == 6)
    }

    /// 원시 키보드 입력 등록을 푼다. 등록돼 있어서 풀었으면 true.
    pub fn drop_raw_keyboard() -> bool {
        if !raw_keyboard_registered() {
            return false;
        }
        const RIDEV_REMOVE: u32 = 1;
        let d = RawInputDevice { usage_page: 1, usage: 6, flags: RIDEV_REMOVE, target: std::ptr::null_mut() };
        unsafe { RegisterRawInputDevices(&d, 1, RAW_SIZE) != 0 }
    }

    /// 시험용: 원시 키보드 입력을 등록한다(앱 창 라이브러리가 하는 것과 같다).
    #[cfg(test)]
    pub fn register_raw_keyboard_for_test() -> bool {
        let d = RawInputDevice { usage_page: 1, usage: 6, flags: 0, target: std::ptr::null_mut() };
        unsafe { RegisterRawInputDevices(&d, 1, RAW_SIZE) != 0 }
    }

    /// 키보드 훅 스레드(다시 걸기 요청을 보낼 곳). 0이면 없음.
    static HOOK_TID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    const WM_REHOOK: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 0x51;

    /// 가로채는 동안(`on`) 키보드 훅을 켜질 때 한 번, 그 뒤 2초마다 다시 건다. 저수준 키보드 훅은 나중에 건 것이
    /// 먼저 불리므로, 다른 상주 프로그램이 우리 뒤에 훅을 걸어 Win 키를 먼저 가져가는 것을 막는다.
    pub fn keep_hook_first(on: bool) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
        static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        let Ok(mut last) = LAST.lock() else { return };
        if !on {
            *last = None;
            return;
        }
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return;
        }
        // 앱 창 라이브러리(winit)가 이 프로그램에 걸어 둔 '원시 키보드 입력' 등록을 푼다. 등록돼 있으면 Windows가
        // 이 프로그램 창이 앞에 있는 동안 이 프로그램의 키보드 훅을 아예 부르지 않아, 진짜 키보드의 Windows 키와
        // Alt+Tab이 그대로 이 PC에서 동작한다(흉내 낸 키는 훅에 들어와서 시험으로는 드러나지 않았다).
        if drop_raw_keyboard() {
            keylog("원시 키보드 입력 등록이 있어 풀었음(등록돼 있으면 진짜 키보드 키가 훅에 오지 않음)".into());
        }
        let tid = HOOK_TID.load(std::sync::atomic::Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_REHOOK, WPARAM(0), LPARAM(0));
            }
        }
        if last.is_none() {
            keylog("가로채기 시작: 키보드 훅을 맨 앞으로 다시 걺(2초마다 반복)".into());
        }
        *last = Some(Instant::now());
    }

    /// 원격 화면이 앞에 있었던 것이 1.5초 안인가(`now_active`면 지금 시각을 기억한다).
    pub fn recently_active(now_active: bool) -> bool {
        static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        let Ok(mut last) = LAST.lock() else { return false };
        if now_active {
            *last = Some(Instant::now());
            return true;
        }
        last.is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
    }

    /// 이 PC의 시작 메뉴나 검색 창인가.
    pub fn is_start_menu(h: HWND) -> bool {
        let (_, _, exe) = window_info(h);
        let exe = exe.to_ascii_lowercase();
        exe.ends_with("\\searchhost.exe") || exe.ends_with("\\startmenuexperiencehost.exe")
    }

    /// 새어 나가 열린 시작(검색) 창을 Esc로 닫고 원격 화면 창 `top`을 앞으로 되돌린다. 되돌렸으면 true.
    pub fn dismiss_start_menu(top: HWND) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow};
        // 한 번 새어 나간 것에 한 번만(되돌리기가 실패해도 원격에 Win 키를 여러 번 보내지 않게).
        static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        if let Ok(mut last) = LAST.lock() {
            if last.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                return false;
            }
            *last = Some(Instant::now());
        }
        // 막 열린 시작(검색) 창은 Esc를 바로 받지 못한다: 잠깐 기다렸다 Esc를 넣고, 아직 열려 있으면 한 번 더 넣는다.
        // 닫히면 앞창이 원래 창(원격 화면)으로 돌아간다. 이 키에는 표시가 붙어 우리 훅이 가로채지 않는다.
        // 닫힐 때 원격 화면 창을 다시 깨우므로 창 스레드를 막지 않게 따로 스레드에서 한다.
        let top_raw = top.0 as isize;
        let _ = std::thread::Builder::new().name("skylane-start-dismiss".into()).spawn(move || {
            let top = HWND(top_raw as _);
            let fg = || unsafe { GetForegroundWindow() };
            // 1) 원격 화면을 앞으로 가져온다(검색, 시작 창은 앞창 자리를 뺏기면 스스로 닫힌다).
            //    마지막 입력을 이 프로그램이 넣었으므로 앞창을 가져올 수 있다(Alt를 눌렀다 떼면 확실해진다).
            // 2) 안 되면 Esc를 넣는다(막 열린 창은 Esc를 바로 받지 못해 잠깐 기다렸다 넣는다).
            let mut ok = false;
            'tries: for wait in [150u64, 300, 400] {
                std::thread::sleep(Duration::from_millis(wait));
                if fg() == top {
                    ok = true;
                    break;
                }
                crate::input::send_key(0xA4, true, false);
                crate::input::send_key(0xA4, false, false);
                unsafe {
                    let _ = SetForegroundWindow(top);
                }
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_millis(20));
                    if fg() == top {
                        ok = true;
                        break 'tries;
                    }
                }
                if is_start_menu(fg()) {
                    crate::input::send_key(0x1B, true, false);
                    crate::input::send_key(0x1B, false, false);
                }
            }
            keylog(format!("이 PC 시작(검색) 창 닫기: {}", if ok { "원격 화면으로 되돌림" } else { "되돌리지 못함" }));
        });
        keylog("이 PC 시작(검색) 창이 열려 닫는 중, 원격 PC에 Win 키 보냄".into());
        true
    }

    /// 창의 (클래스, 제목, 실행 파일 경로).
    fn window_info(h: HWND) -> (String, String, String) {
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
        use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetWindowTextW, GetWindowThreadProcessId};
        let mut cls = [0u16; 128];
        let mut title = [0u16; 128];
        let mut exe = [0u16; 260];
        let mut pid = 0u32;
        unsafe {
            let c = GetClassNameW(h, &mut cls).max(0) as usize;
            let t = GetWindowTextW(h, &mut title).max(0) as usize;
            GetWindowThreadProcessId(h, Some(&mut pid));
            let mut n = exe.len() as u32;
            let e = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(ph) => {
                    let ok = QueryFullProcessImageNameW(ph, PROCESS_NAME_WIN32, windows::core::PWSTR(exe.as_mut_ptr()), &mut n).is_ok();
                    let _ = windows::Win32::Foundation::CloseHandle(ph);
                    if ok { n as usize } else { 0 }
                }
                Err(_) => 0,
            };
            (
                String::from_utf16_lossy(&cls[..c.min(128)]),
                String::from_utf16_lossy(&title[..t.min(128)]),
                String::from_utf16_lossy(&exe[..e.min(260)]),
            )
        }
    }

    /// 이 프로그램의 원격 화면 창(원격 화면, 위쪽 줄, 메뉴, 떠 있는 창)인가. 같은 프로세스의 다른 창(Skylane 본 화면,
    /// 로그인 화면)은 아니다: 그 창이 앞일 때 키를 원격 PC로 보내거나 이 PC의 한/영을 막으면 안 된다.
    pub fn is_own_window(h: HWND) -> bool {
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetWindowThreadProcessId};
        if h.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid == 0 || pid != GetCurrentProcessId() {
                return false;
            }
            let mut cls = [0u16; 64];
            let n = GetClassNameW(h, &mut cls).max(0) as usize;
            String::from_utf16_lossy(&cls[..n.min(64)]).starts_with("SkylaneViewer")
        }
    }

    /// 전체 화면인데 다른 창이 앞에 왔다: 어떤 창(클래스, 제목, 프로그램)인지 기록한다(같은 창이면 한 번만).
    pub fn note_foreign_fg(h: HWND) {
        use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
        static LAST: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
        if LAST.swap(h.0 as isize, std::sync::atomic::Ordering::SeqCst) == h.0 as isize {
            return;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(h, Some(&mut pid));
        }
        let (c, t, e) = window_info(h);
        keylog(format!("다른 창이 앞에 옴: 클래스={c} 제목={t} 프로그램={e} pid={pid}"));
    }

    /// 키 가로채기 판단이 바뀌면 기록한다(왜 켜지지 않았는지 알 수 있게).
    pub fn note_grab(active: bool, full: bool, send: bool, hook: bool) {
        static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xFF);
        let v = active as u8 | (full as u8) << 1 | (send as u8) << 2 | (hook as u8) << 3;
        if LAST.swap(v, std::sync::atomic::Ordering::SeqCst) != v {
            keylog(format!(
                "가로채기 {}: 앞창={active} 전체화면={full} 입력보냄={send} 훅설치={hook}",
                if active && full && send && hook { "켬" } else { "끔" }
            ));
        }
    }

    // 진단 기록: 전체 화면 시스템 키 판단을 실행 파일 옆 skylane-keys.log에 남긴다(수식 키, Tab, Esc, Windows 키, F4만. 글자 키는 남기지 않는다).
    // 훅 스레드는 줄에만 넣고 파일 쓰기는 영상 창 스레드(`flush_keylog`)가 한다(훅은 빨리 답해야 한다).
    static KEYLOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    pub fn keylog(line: String) {
        static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let t = T0.get_or_init(Instant::now).elapsed().as_secs_f32();
        if let Ok(mut q) = KEYLOG.lock() {
            if q.len() < 4096 {
                q.push(format!("{t:9.3} {line}"));
            }
        }
    }

    /// 진단 기록 파일 경로.
    pub fn keylog_path() -> std::path::PathBuf {
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("skylane.exe")).with_file_name("skylane-keys.log")
    }

    /// 모인 진단 기록을 파일에 붙인다(512KB를 넘으면 새로 시작).
    pub fn flush_keylog() {
        let lines = KEYLOG.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        if lines.is_empty() {
            return;
        }
        use std::io::Write;
        let path = keylog_path();
        let fresh = std::fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false);
        let file = if fresh { std::fs::File::create(&path) } else { std::fs::OpenOptions::new().create(true).append(true).open(&path) };
        if let Ok(mut f) = file {
            for l in lines {
                let _ = writeln!(f, "{l}");
            }
        }
    }

    /// 가로챈 키 사건(가상 키, 누름)을 꺼낸다.
    pub fn take_grabbed_keys() -> Vec<(u8, bool)> {
        GRAB_Q.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }

    /// 저수준 키보드 훅을 따로 만든 스레드에서 돌린다. 훅은 Windows가 정한 시간(기본 0.3초) 안에 답하지 못하면 그 키를
    /// 건너뛰고 훅을 아예 떼어 버리기도 해서, 영상 창 스레드가 잠깐 바빠도(파일 전송, 크기 조절) Alt+Tab이 이 PC에서
    /// 열리지 않게 훅 전용 스레드는 아무 일도 하지 않고 메시지만 기다린다.
    struct HookThread {
        thread_id: u32,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl HookThread {
        fn start() -> Option<HookThread> {
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, PM_NOREMOVE, PeekMessageW, WM_USER};
            let (tx, rx) = std::sync::mpsc::channel::<Option<u32>>();
            let join = std::thread::Builder::new()
                .name("skylane-key-hook".into())
                .spawn(move || unsafe {
                    let hinst = GetModuleHandleW(None).ok().map(|h| HINSTANCE(h.0));
                    let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), hinst, 0).ok();
                    // 메시지 줄을 먼저 만들어 둔다(끝낼 때 PostThreadMessage가 닿게).
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
                    let _ = tx.send(hook.is_some().then(|| GetCurrentThreadId()));
                    if let Some(mut h) = hook {
                        HOOK_TID.store(GetCurrentThreadId(), std::sync::atomic::Ordering::SeqCst);
                        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                            if msg.message == WM_REHOOK {
                                // 새로 건 훅이 먼저 불린다: 새로 걸고 옛것을 푼다(사이에 빈틈이 없게).
                                if let Ok(n) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), hinst, 0) {
                                    let _ = UnhookWindowsHookEx(h);
                                    h = n;
                                }
                                continue;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        HOOK_TID.store(0, std::sync::atomic::Ordering::SeqCst);
                        let _ = UnhookWindowsHookEx(h);
                    }
                })
                .ok()?;
            let thread_id = rx.recv_timeout(Duration::from_secs(2)).ok().flatten()?;
            Some(HookThread { thread_id, join: Some(join) })
        }
    }

    impl Drop for HookThread {
        fn drop(&mut self) {
            use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            for h in GRAB_HELD.iter().chain(MACRO_HELD.iter()) {
                h.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            if let Ok(mut q) = GRAB_MACRO.lock() {
                q.clear();
            }
        }
    }

    unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            if code == HC_ACTION as i32 {
                let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
                let vk = k.vkCode as u8;
                let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                // 이 프로그램이 넣은 키(같은 PC를 호스트로 켜 둔 경우)만 건드리지 않는다. 다른 원격 프로그램(Chrome 원격 데스크톱 등)이나
                // 매크로가 넣은 키는 사용자가 누른 키로 본다(그런 프로그램으로 이 PC를 쓰고 있어도 Alt+Tab을 원격으로 보낸다).
                // 시험용: SKYLANE_GRAB_TRACE=1이면 키마다 판단을 찍는다.
                static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let trace = *TRACE.get_or_init(|| std::env::var("SKYLANE_GRAB_TRACE").is_ok_and(|v| v == "1"));
                let injected = k.flags.0 & LLKHF_INJECTED.0 != 0 && k.dwExtraInfo == crate::input::INJECT_TAG;
                let held = GRAB_HELD[vk as usize].load(std::sync::atomic::Ordering::SeqCst);
                let grab_on = GRAB_ON.load(std::sync::atomic::Ordering::SeqCst);
                let fg = GetForegroundWindow().0 as isize;
                let on = !injected && grab_on && (fg == GRAB_TOP.load(std::sync::atomic::Ordering::SeqCst) || is_own_window(HWND(fg as _)));
                // Alt와 Ctrl은 전체 화면에서 훅이 막으므로 이 PC 상태(ALTDOWN 표시, GetAsyncKeyState)에 안 보인다: 막아 둔 것도 본다.
                let gh = |v: usize| GRAB_HELD[v].load(std::sync::atomic::Ordering::SeqCst);
                let alt = k.flags.0 & LLKHF_ALTDOWN.0 != 0 || gh(0xA4) || gh(0xA5);
                let ctrl = super::key_down(0x11) || gh(0xA2) || gh(0xA3);
                // 전체 화면이 되기 전부터 눌려 있던 수식 키(Ctrl+Shift+F의 Ctrl 등)는 이 PC가 이미 누른 줄 안다:
                // 반복과 떼기를 그대로 보내야 이 PC에 눌린 채로 남지 않는다.
                let os_has = down && !held && super::logic::is_grab_modifier(vk) && super::key_down(vk);
                // 한/영, 한자 키: 누르는 사건 사이의 시간과, 떼는 사건/누르는 사건을 본 적이 있는지 적어 둔다(아래 `ime_press_is_new`).
                let ime_i = (vk == 0x19) as usize;
                let ime_key = super::logic::is_ime_key(vk) && !injected;
                let mut ime_gap = 0u32;
                if ime_key {
                    if down {
                        IME_DOWN_SEEN[ime_i].store(true, std::sync::atomic::Ordering::SeqCst);
                        let now_ms = IME_T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u32;
                        ime_gap = now_ms.wrapping_sub(IME_LAST_DOWN[ime_i].swap(now_ms, std::sync::atomic::Ordering::SeqCst));
                    } else {
                        IME_UP_SEEN[ime_i].store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let ime_up_seen = IME_UP_SEEN[ime_i].load(std::sync::atomic::Ordering::SeqCst);
                // 원격용 단축키(Win+Alt+D, Alt+Shift+Tab 등): 마지막 키를 이 PC가 못 쓰게 막고 원격 PC로 보낼 사건만 남긴다.
                // Windows 키는 이미 가로채 눌려 있으므로 `GRAB_HELD`로 본다. 떼는 키는 누를 때 막았던 것만 막는다.
                if !down && MACRO_HELD[vk as usize].swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return LRESULT(1);
                }
                if down && on {
                    let win = GRAB_HELD[0x5B].load(std::sync::atomic::Ordering::SeqCst)
                        || GRAB_HELD[0x5C].load(std::sync::atomic::Ordering::SeqCst);
                    let state = crate::hotkey::pack_state(vk, ctrl, alt, super::key_down(0x10), win);
                    if let Some(id) = (0..MACROS.len()).find(|&i| MACROS[i].load(std::sync::atomic::Ordering::SeqCst) == state) {
                        MACRO_HELD[vk as usize].store(true, std::sync::atomic::Ordering::SeqCst);
                        if let Ok(mut q) = GRAB_MACRO.lock() {
                            q.push(id as u8);
                        }
                        if trace {
                            eprintln!("키 훅: vk=0x{vk:02X} 원격용 단축키 {id} -> 가로챔");
                        }
                        keylog(format!("vk=0x{vk:02X} 누름 -> 원격용 단축키 {id}"));
                        return LRESULT(1);
                    }
                }
                // 원격 한/영 전환을 조합(Ctrl+한/영 등)으로 정한 경우: 원격 화면 창이 앞이면(창 모드, 전체 화면 모두) 이 PC가 못 쓰게 막고
                // 원격 PC에 '한/영 전환'을 보낸다(`run_macro`가 원격의 Ctrl을 먼저 떼고 한/영만 누른다). 누르고 있는 동안 반복해
                // 들어오는 누름은 막기만 하고, 뗄 때는 위의 `MACRO_HELD`가 막는다. 앞이 아니면 아무것도 가로채지 않는다.
                let combo = IME_COMBO.load(std::sync::atomic::Ordering::SeqCst);
                let alone = crate::hotkey::ime_alone_pack();
                if down && !injected && combo != 0 && combo != alone {
                    let front = fg == GRAB_TOP.load(std::sync::atomic::Ordering::SeqCst) || is_own_window(HWND(fg as _));
                    if front && IME_SEND.load(std::sync::atomic::Ordering::SeqCst) {
                        // 오른쪽 Alt 자리의 한/영 키에 ALTDOWN 표시를 붙이는 자판이 있어도 맞도록, 한/영은 실제 Alt 눌림만 본다.
                        let alt_s = if vk == 0x15 { super::key_down(0x12) || gh(0xA4) || gh(0xA5) } else { alt };
                        let win_s = gh(0x5B) || gh(0x5C) || super::key_down(0x5B) || super::key_down(0x5C);
                        let shift = super::key_down(0x10);
                        let state = crate::hotkey::pack_state(vk, ctrl, alt_s, shift, win_s);
                        if super::logic::ime_route(state, combo) == super::logic::ImeRoute::Toggle {
                            // 누르고 있어서 반복해 들어온 누름은 막기만 한다. 조합의 마지막 키가 한/영이면 떼는 사건이 안 오는
                            // 키보드에서도 다음 누름이 다시 원격으로 가도록 `ime_press_is_new`로 가린다.
                            let was = MACRO_HELD[vk as usize].swap(true, std::sync::atomic::Ordering::SeqCst);
                            let fresh = if ime_key { super::logic::ime_press_is_new(was, ime_up_seen, ime_gap) } else { !was };
                            if fresh {
                                if vk == 0x15 {
                                    IME_EXT[0].store(k.flags.0 & LLKHF_EXTENDED.0 != 0, std::sync::atomic::Ordering::SeqCst);
                                }
                                if let Ok(mut q) = GRAB_MACRO.lock() {
                                    q.push(MACRO_IME);
                                }
                                keylog(format!(
                                    "vk=0x{vk:02X} 누름 스캔=0x{:02X} 확장={} ctrl={ctrl} alt={alt_s} shift={shift} win={win_s} ALTDOWN표시={} 전체화면={grab_on} -> 원격 한/영 전환(이 PC는 안 바뀜)",
                                    k.scanCode,
                                    k.flags.0 & LLKHF_EXTENDED.0 != 0,
                                    k.flags.0 & LLKHF_ALTDOWN.0 != 0,
                                ));
                            }
                            return LRESULT(1);
                        }
                    }
                }
                // 한/영(0x15), 한자(0x19): 원격 화면 창이 앞에 있으면(창 모드, 전체 화면 모두) 이 PC의 입력기가 바꾸지 못하게 막고
                // 원격 PC로만 보낸다(Chrome 원격 데스크톱처럼 원격 쪽 한/영이 바뀐다). 그 밖의 창이 앞이면 손대지 않아 이 PC가 쓴다.
                // 눌림 상태(`GRAB_HELD`)가 앞창이 바뀐 뒤에도 남아 이 PC의 한/영까지 계속 막는 일이 없게, 앞이 아니면 풀어 준다.
                // 한/영 키는 '원격 한/영 전환'이 한/영 키 하나(기본)일 때 이렇게 보낸다. 조합(Ctrl+한/영 등)으로 정했으면 한/영 키 혼자는 이 PC가 쓴다.
                //
                // 원격에는 누를 때 '눌렀다 뗌'을 한 번에 보내고, 진짜 떼는 사건은 막기만 한다. 떼는 사건을 기다렸다 보내면,
                // 떼는 신호를 내지 않는 키보드이거나 떼는 사건을 훅이 놓쳤을 때 눌린 채로 남아 그 뒤의 한/영이 모두 막혔다
                // (한 번만 바뀌고 그 뒤로 안 바뀌던 문제).
                if ime_key {
                    let front = fg == GRAB_TOP.load(std::sync::atomic::Ordering::SeqCst) || is_own_window(HWND(fg as _));
                    let mode_ok = vk == 0x19 || combo == alone;
                    let usable = front && IME_SEND.load(std::sync::atomic::Ordering::SeqCst) && mode_ok;
                    let down_seen = IME_DOWN_SEEN[ime_i].load(std::sync::atomic::Ordering::SeqCst);
                    let mut take = false;
                    // 원격으로 '눌렀다 뗌'을 보낼까.
                    let mut tap = false;
                    if down {
                        if usable {
                            take = true;
                            tap = super::logic::ime_press_is_new(held, ime_up_seen, ime_gap);
                            GRAB_HELD[vk as usize].store(true, std::sync::atomic::Ordering::SeqCst);
                        } else if held {
                            GRAB_HELD[vk as usize].store(false, std::sync::atomic::Ordering::SeqCst);
                        }
                    } else if held {
                        take = true;
                        GRAB_HELD[vk as usize].store(false, std::sync::atomic::Ordering::SeqCst);
                    } else if usable && !down_seen {
                        // 누르는 사건 없이 떼는 사건만 내는 키보드: 떼는 사건을 한 번 누른 것으로 본다.
                        take = true;
                        tap = true;
                    }
                    if tap {
                        IME_EXT[ime_i].store(k.flags.0 & LLKHF_EXTENDED.0 != 0, std::sync::atomic::Ordering::SeqCst);
                        if let Ok(mut q) = GRAB_Q.lock() {
                            q.push((vk, true));
                            q.push((vk, false));
                        }
                    }
                    keylog(format!(
                        "vk=0x{vk:02X} {} 스캔=0x{:02X} 확장={} ctrl={ctrl} 앞창=원격화면:{front} 보낼수있음={} 방식={} 눌린채={held} 뗌본적={ime_up_seen} 간격={ime_gap}ms -> {}",
                        if down { "누름" } else { "뗌" },
                        k.scanCode,
                        k.flags.0 & LLKHF_EXTENDED.0 != 0,
                        IME_SEND.load(std::sync::atomic::Ordering::SeqCst),
                        if vk == 0x19 { "한자" } else if combo == alone { "한/영 키로 원격(기본)" } else if combo == 0 { "원격 전환 없음" } else { "조합 키로 원격" },
                        if tap { "원격으로 보냄(이 PC는 안 바뀜)" } else if take { "막기만 함(반복이거나 떼는 사건)" } else { "이 PC가 처리" }
                    ));
                    if take {
                        return LRESULT(1);
                    }
                    return CallNextHookEx(None, code, wp, lp);
                }
                let grab = !os_has && super::logic::grab_key(vk, down, alt, ctrl, held, on);
                if matches!(vk, 0x09 | 0x15 | 0x19 | 0x1B | 0x5B | 0x5C | 0x5D | 0x73 | 0xA0..=0xA5) {
                    keylog(format!(
                        "vk=0x{vk:02X} {} alt={alt} ctrl={ctrl} 넣은키={} 가로채기켬={grab_on} 앞창일치={} -> {}",
                        if down { "누름" } else { "뗌" },
                        k.flags.0 & LLKHF_INJECTED.0 != 0,
                        fg == GRAB_TOP.load(std::sync::atomic::Ordering::SeqCst),
                        if grab { "가로챔" } else if os_has { "통과(이미 눌림)" } else { "통과" }
                    ));
                }
                if trace {
                    eprintln!("키 훅: vk=0x{vk:02X} {} alt={alt} 넣은키={injected} 전체화면가로채기={grab_on} 앞창일치={} -> {}",
                        if down { "누름" } else { "뗌" }, fg == GRAB_TOP.load(std::sync::atomic::Ordering::SeqCst), if grab { "가로챔" } else { "통과" });
                }
                if grab {
                    GRAB_HELD[vk as usize].store(down, std::sync::atomic::Ordering::SeqCst);
                    if let Ok(mut q) = GRAB_Q.lock() {
                        q.push((vk, down));
                    }
                    return LRESULT(1);
                }
            }
            CallNextHookEx(None, code, wp, lp)
        }
    }

    const MODAL_TIMER: usize = 0x5C1A;
    const TOP_CLASS: PCWSTR = w!("SkylaneViewerWindow");
    const VIDEO_CLASS: PCWSTR = w!("SkylaneViewerVideo");
    const POPUP_CLASS: PCWSTR = w!("SkylaneViewerPopup");
    /// 떠 있는 창 종류(GWLP_USERDATA).
    const KIND_FLOAT: isize = 1;
    const KIND_NOTICE: isize = 2;
    /// 모니터 패널(누를 수 있다).
    const KIND_TIP: isize = 3;
    /// 전체 화면에서 위에서 내려오는 탭 줄.
    const KIND_BAR: isize = 4;
    /// 파일 전송 진행 카드(멈추기, 폴더 열기 버튼이 있다).
    const KIND_XFER: isize = 5;
    /// 모니터 패널이 끌던 창을 놓을 곳을 보여 줄 때의 `tip_for` 값.
    pub const TIP_DROP: usize = usize::MAX;
    /// 버튼에 마우스를 올려 두면 뜨는 작은 안내(누를 수 없다)일 때의 `tip_for` 값.
    pub const TIP_HINT: usize = usize::MAX - 1;
    /// 탭 줄 높이(96 DPI 기준 픽셀). 모니터 탭을 숨기면 제목과 버튼만 있는 얇은 줄이 된다.
    const BAR_H_96: f32 = 40.0;
    const SLIM_H_96: f32 = 32.0;

    thread_local! {
        /// 창마다 마지막으로 그린 그림. WM_PAINT(가려졌다 드러남, PrintWindow)에 바로 다시 옮겨 그린다.
        static PAINT_CACHE: RefCell<Vec<(HWND, MemDc)>> = const { RefCell::new(Vec::new()) };
    }

    fn cache_put(hwnd: HWND, m: MemDc) {
        PAINT_CACHE.with(|c| {
            if let Ok(mut c) = c.try_borrow_mut() {
                c.retain(|(h, _)| *h != hwnd);
                c.push((hwnd, m));
            }
        });
    }

    fn cache_clear() {
        PAINT_CACHE.with(|c| {
            if let Ok(mut c) = c.try_borrow_mut() {
                c.clear();
            }
        });
    }

    /// WM_PAINT: 기억해 둔 그림이 있으면 옮겨 그리고 true.
    fn paint_cached(hwnd: HWND) -> bool {
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let done = PAINT_CACHE.with(|c| {
                let Ok(c) = c.try_borrow() else { return false };
                let Some((_, m)) = c.iter().find(|(h, _)| *h == hwnd) else { return false };
                let _ = windows::Win32::Graphics::Gdi::BitBlt(
                    hdc,
                    0,
                    0,
                    m.w,
                    m.h,
                    Some(m.dc),
                    0,
                    0,
                    windows::Win32::Graphics::Gdi::SRCCOPY,
                );
                true
            });
            let _ = EndPaint(hwnd, &ps);
            done
        }
    }

    fn push(ev: Ev) {
        EVENTS.with(|e| {
            if let Ok(mut e) = e.try_borrow_mut() {
                e.push(ev);
            }
        });
    }

    pub fn take_events() -> Vec<Ev> {
        EVENTS.with(|e| e.try_borrow_mut().map(|mut e| std::mem::take(&mut *e)).unwrap_or_default())
    }

    pub fn take_wheel() -> i32 {
        WHEEL.with(|w| w.replace(0))
    }

    /// 이 스레드에 온 창 메시지를 모두 처리한다.
    pub fn pump_messages() {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// 자체 루프 동안 영상 루프를 돌리는 연결. 살아 있는 동안만 쓴다.
    pub struct ModalHook;

    impl ModalHook {
        pub fn install(cell: &RefCell<Session<'_>>) -> ModalHook {
            unsafe fn thunk(p: *const ()) {
                // 안전: `ModalHook`이 살아 있는 동안(= cell이 살아 있는 동안)만 불린다. 수명은 지워서 넘겼을 뿐
                // 여기서 만든 참조를 밖으로 내보내지 않는다.
                let cell = unsafe { &*(p as *const RefCell<Session<'static>>) };
                if let Ok(mut s) = cell.try_borrow_mut() {
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.step(true)));
                    match r {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => s.pending_err = Some(e),
                        Err(_) => s.pending_quit = true,
                    }
                }
            }
            MODAL.with(|m| m.set(Some((cell as *const RefCell<Session<'_>> as *const (), thunk as unsafe fn(*const ())))));
            ModalHook
        }
    }

    impl Drop for ModalHook {
        fn drop(&mut self) {
            MODAL.with(|m| m.set(None));
        }
    }

    pub fn begin_modal(hwnd: HWND) {
        let d = MODAL_DEPTH.with(|d| {
            d.set(d.get() + 1);
            d.get()
        });
        if d == 1 {
            unsafe { SetTimer(Some(hwnd), MODAL_TIMER, 10, None) };
        }
    }

    pub fn end_modal(hwnd: HWND) {
        let d = MODAL_DEPTH.with(|d| {
            d.set(d.get().saturating_sub(1));
            d.get()
        });
        if d == 0 {
            let _ = unsafe { KillTimer(Some(hwnd), MODAL_TIMER) };
        }
    }

    fn modal_tick() {
        if let Some((p, f)) = MODAL.with(|m| m.get()) {
            unsafe { f(p) };
        }
    }

    fn loword(v: isize) -> i32 {
        (v & 0xFFFF) as u16 as i16 as i32
    }
    fn hiword(v: isize) -> i32 {
        ((v >> 16) & 0xFFFF) as u16 as i16 as i32
    }

    fn add_wheel(wp: WPARAM) {
        let delta = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
        WHEEL.with(|w| w.set(w.get() + delta));
    }

    /// 시험에서 WM_DROPFILES 처리를 직접 부른다.
    #[cfg(test)]
    pub fn test_drop(wp: WPARAM) {
        drop_files(wp);
    }

    fn drop_files(wp: WPARAM) {
        let drop = HDROP(wp.0 as *mut _);
        let mut paths = Vec::new();
        unsafe {
            let n = DragQueryFileW(drop, u32::MAX, None);
            for i in 0..n {
                let len = DragQueryFileW(drop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..got.min(len)])));
            }
            DragFinish(drop);
        }
        push(Ev::Drop(paths));
    }

    /// 자식 창(영상)을 탭 줄 아래 나머지 자리에 맞춘다.
    fn fit_child(top: HWND) {
        unsafe {
            let Ok(video) = GetWindow(top, GW_CHILD) else { return };
            let mut rc = RECT::default();
            if GetClientRect(top, &mut rc).is_err() {
                return;
            }
            let bar = BAR_H.with(|b| b.get()).min(rc.bottom);
            let _ = SetWindowPos(video, None, 0, bar, rc.right, (rc.bottom - bar).max(0), SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    /// 위쪽 줄을 Windows 제목 표시줄 대신 쓰는 창인가(전체 화면이 아닐 때).
    fn custom_frame(hwnd: HWND) -> bool {
        unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) & WS_CAPTION.0 as isize != 0 }
    }

    /// 창 테두리 두께(크기 조절 영역).
    fn frame_size(hwnd: HWND) -> (i32, i32) {
        unsafe {
            let dpi = GetDpiForWindow(hwnd);
            let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            (GetSystemMetricsForDpi(SM_CXFRAME, dpi) + pad, GetSystemMetricsForDpi(SM_CYFRAME, dpi) + pad)
        }
    }

    unsafe extern "system" fn top_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            match msg {
                // Windows 제목 표시줄을 없애고 그 자리까지 창 안으로 쓴다(위쪽 줄이 제목 표시줄 노릇을 한다).
                // 좌우와 아래 테두리는 남겨 크기 조절과 그림자를 그대로 쓴다. 최대화하면 화면 밖으로 나간 만큼 위를 줄인다.
                WM_NCCALCSIZE if wp.0 != 0 && custom_frame(hwnd) => {
                    let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                    let (fx, fy) = frame_size(hwnd);
                    let r = &mut p.rgrc[0];
                    r.left += fx;
                    r.right -= fx;
                    r.bottom -= fy;
                    if IsZoomed(hwnd).as_bool() {
                        r.top += fy;
                    }
                    LRESULT(0)
                }
                WM_NCHITTEST if custom_frame(hwnd) => {
                    let d = DefWindowProcW(hwnd, msg, wp, lp);
                    if d.0 != HTCLIENT as isize {
                        return d;
                    }
                    let mut p = POINT { x: loword(lp.0), y: hiword(lp.0) };
                    let _ = ScreenToClient(hwnd, &mut p);
                    let (fx, fy) = frame_size(hwnd);
                    if !IsZoomed(hwnd).as_bool() && p.y < fy {
                        let mut rc = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rc);
                        let ht = if p.x < fx * 2 {
                            HTTOPLEFT
                        } else if p.x >= rc.right - fx * 2 {
                            HTTOPRIGHT
                        } else {
                            HTTOP
                        };
                        return LRESULT(ht as isize);
                    }
                    if p.y < BAR_H.with(|b| b.get())
                        && !CAPTION_HOT.with(|c| c.borrow().iter().any(|(a, b)| p.x >= *a && p.x < *b))
                    {
                        return LRESULT(HTCAPTION as isize);
                    }
                    LRESULT(HTCLIENT as isize)
                }
                WM_CLOSE => {
                    push(Ev::Close);
                    LRESULT(0)
                }
                WM_ERASEBKGND => LRESULT(1),
                WM_PAINT => {
                    if !paint_cached(hwnd) {
                        push(Ev::PaintBar);
                    }
                    LRESULT(0)
                }
                WM_SIZE => {
                    fit_child(hwnd);
                    push(Ev::Layout);
                    LRESULT(0)
                }
                WM_MOVE => {
                    push(Ev::Layout);
                    LRESULT(0)
                }
                WM_LBUTTONDOWN => {
                    push(Ev::BarDown(loword(lp.0), hiword(lp.0)));
                    LRESULT(0)
                }
                WM_LBUTTONUP => {
                    push(Ev::BarUp(loword(lp.0), hiword(lp.0)));
                    LRESULT(0)
                }
                WM_MOUSEWHEEL => {
                    add_wheel(wp);
                    LRESULT(0)
                }
                WM_DROPFILES => {
                    drop_files(wp);
                    LRESULT(0)
                }
                WM_DPICHANGED => {
                    let r = &*(lp.0 as *const RECT);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    push(Ev::Dpi);
                    LRESULT(0)
                }
                WM_ENTERSIZEMOVE | WM_ENTERMENULOOP => {
                    begin_modal(hwnd);
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
                WM_EXITSIZEMOVE | WM_EXITMENULOOP => {
                    end_modal(hwnd);
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
                WM_TIMER if wp.0 == MODAL_TIMER => {
                    modal_tick();
                    LRESULT(0)
                }
                // Alt를 떼면 창 메뉴로 들어가는 것을 막는다(그동안 영상이 멈춘다). Alt+F4만 Windows에 맡긴다.
                WM_SYSKEYDOWN if wp.0 == 0x73 => DefWindowProcW(hwnd, msg, wp, lp),
                WM_SYSKEYDOWN | WM_SYSKEYUP | WM_SYSCHAR | WM_KEYDOWN | WM_KEYUP | WM_CHAR => LRESULT(0),
                // 이 PC의 한글 입력기 조합 창을 띄우지 않는다(키는 원격 PC의 입력기가 처리한다).
                0x010D..=0x010F | 0x0286 => LRESULT(0),
                0x0281 => DefWindowProcW(hwnd, msg, wp, LPARAM(0)),
                WM_SYSCOMMAND if (wp.0 & 0xFFF0) == SC_KEYMENU as usize => LRESULT(0),
                WM_GETMINMAXINFO => {
                    let mi = &mut *(lp.0 as *mut MINMAXINFO);
                    let s = GetDpiForWindow(hwnd).max(96) as i32;
                    mi.ptMinTrackSize = POINT { x: 360 * s / 96, y: 240 * s / 96 };
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
    }

    unsafe extern "system" fn video_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            match msg {
                WM_ERASEBKGND => LRESULT(1),
                WM_PAINT => {
                    let mut ps = PAINTSTRUCT::default();
                    BeginPaint(hwnd, &mut ps);
                    let _ = EndPaint(hwnd, &ps);
                    push(Ev::PaintVideo);
                    LRESULT(0)
                }
                WM_MOUSEWHEEL => {
                    add_wheel(wp);
                    LRESULT(0)
                }
                WM_DROPFILES => {
                    drop_files(wp);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
    }

    unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            match msg {
                WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
                WM_NCHITTEST if kind == KIND_TIP && TIP_PASS.get() => LRESULT(HTTRANSPARENT as isize),
                WM_NCHITTEST if kind == KIND_FLOAT || kind == KIND_TIP || kind == KIND_XFER || kind == KIND_NOTICE => {
                    // 그림자 자리는 누를 수 없다(아래 창으로 넘긴다).
                    let mut r = RECT::default();
                    let _ = GetWindowRect(hwnd, &mut r);
                    let (x, y, m) = (loword(lp.0), hiword(lp.0), POP_M.get());
                    if x < r.left + m || x >= r.right - m || y < r.top + m || y >= r.bottom - m {
                        LRESULT(HTTRANSPARENT as isize)
                    } else {
                        LRESULT(HTCLIENT as isize)
                    }
                }
                WM_LBUTTONDOWN if kind == KIND_FLOAT => {
                    push(Ev::FloatDown);
                    LRESULT(0)
                }
                WM_LBUTTONDOWN if kind == KIND_TIP => {
                    push(Ev::TipDown(loword(lp.0) - POP_M.get(), hiword(lp.0) - POP_M.get()));
                    LRESULT(0)
                }
                // 안내 글: 누르면 사라진다.
                WM_LBUTTONDOWN if kind == KIND_NOTICE => {
                    push(Ev::NoticeDown);
                    LRESULT(0)
                }
                WM_LBUTTONDOWN if kind == KIND_XFER => {
                    push(Ev::XferDown(loword(lp.0) - POP_M.get(), hiword(lp.0) - POP_M.get()));
                    LRESULT(0)
                }
                WM_LBUTTONDOWN if kind == KIND_BAR => {
                    push(Ev::BarDown(loword(lp.0), hiword(lp.0)));
                    LRESULT(0)
                }
                WM_LBUTTONUP if kind == KIND_BAR => {
                    push(Ev::BarUp(loword(lp.0), hiword(lp.0)));
                    LRESULT(0)
                }
                WM_SETCURSOR if kind == KIND_FLOAT || kind == KIND_TIP || kind == KIND_XFER || kind == KIND_NOTICE => {
                    if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                        SetCursor(Some(c));
                    }
                    LRESULT(1)
                }
                WM_ERASEBKGND => LRESULT(1),
                WM_PAINT => {
                    if !paint_cached(hwnd) {
                        push(Ev::PaintPopup);
                    }
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
    }

    fn register_classes(hinst: HINSTANCE) {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| unsafe {
            // 앱 아이콘(리소스 번호 1, build.rs의 winresource가 넣는다). 없으면 기본 아이콘.
            let icon = LoadIconW(Some(hinst), PCWSTR(1 as *const u16)).ok();
            let arrow = LoadCursorW(None, IDC_ARROW).ok();
            let procs: [(PCWSTR, WNDPROC, Option<HICON>); 3] =
                [(TOP_CLASS, Some(top_proc), icon), (VIDEO_CLASS, Some(video_proc), None), (POPUP_CLASS, Some(popup_proc), None)];
            for (name, proc_, icon) in procs {
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: proc_,
                    hInstance: hinst,
                    hIcon: icon.unwrap_or_default(),
                    hIconSm: icon.unwrap_or_default(),
                    hCursor: arrow.unwrap_or_default(),
                    lpszClassName: name,
                    ..Default::default()
                };
                RegisterClassExW(&wc);
            }
        });
    }

    pub struct Fonts {
        pub normal: HFONT,
        pub small: HFONT,
        pub bold: HFONT,
        pub menu: HFONT,
    }

    impl Fonts {
        fn new(s: f32) -> Self {
            let px = |v: f32| (v * s).round() as i32;
            Fonts {
                normal: gdi::font(px(13.0), FW_NORMAL.0 as i32),
                small: gdi::font(px(12.0), FW_NORMAL.0 as i32),
                bold: gdi::font(px(13.0), FW_BOLD.0 as i32),
                menu: gdi::font(px(13.0), FW_NORMAL.0 as i32),
            }
        }
    }

    impl Drop for Fonts {
        fn drop(&mut self) {
            for f in [self.normal, self.small, self.bold, self.menu] {
                gdi::free_font(f);
            }
        }
    }

    /// 떠 있는 창 하나(메뉴 버튼, 풍선, 안내 글, 통계)의 모양.
    #[derive(Default, PartialEq, Clone)]
    struct PopupShape {
        visible: bool,
        rect: (i32, i32, i32, i32),
        content: Vec<String>,
    }

    pub struct Ui {
        /// 시스템 키를 원격으로 보내려고 건 키보드 훅(전용 스레드).
        hook: Option<HookThread>,
        pub top: HWND,
        pub video: HWND,
        pub float: HWND,
        pub tip: HWND,
        pub notice: HWND,
        pub metrics: HWND,
        /// 전체 화면에서 위에서 내려오는 탭 줄(영상 위에 겹쳐 뜬다).
        pub barpop: HWND,
        /// 전체 화면에서 탭 줄이 내려와 있다 / 계속 내려 두기로 했다 / 마우스가 탭 줄을 떠난 때.
        reveal: bool,
        pinned: bool,
        reveal_left: Option<Instant>,
        /// 떠 있는 메뉴 버튼의 자리(영상 안에서 움직일 수 있는 범위의 비율, 기본 위쪽 가운데)와 누른 상태.
        pub float_at: (f32, f32),
        /// 옆 메뉴를 원격 화면 왼쪽에 띄운다.
        pub menu_left: bool,
        float_press: Option<(POINT, (f32, f32), bool)>,
        /// 마지막으로 그린 전체 화면 버튼 자리와 창 버튼(최소화, 최대화, 닫기) 자리(탭 줄 안 x 범위).
        full_x: (i32, i32),
        win_x: [(i32, i32); 3],
        /// 창 제목(모니터 탭을 숨긴 얇은 줄에 보인다).
        title: String,
        /// 모니터 패널: 마우스가 패널을 떠난 때, 마우스 아래 모니터 칸, 패널 안 모니터 그림 자리(x, y, 가로, 세로).
        tip_left: Option<Instant>,
        tip_hot: Option<usize>,
        tip_map: Option<(i32, i32, i32, i32)>,
        /// 시험용: 원격에서 끄는 중인 것처럼 본다.
        pub force_drag: bool,
        pub scale: f32,
        pub fonts: Fonts,
        pub tabs_visible: bool,
        /// 전체 화면 전의 창 모양(스타일, 자리).
        full: Option<(isize, WINDOWPLACEMENT)>,
        pub tabs: Vec<TabInfo>,
        pub selected: Option<usize>,
        /// 마지막으로 그린 탭 자리(창 안 x 범위)와 메뉴 버튼 자리.
        tab_x: Vec<(i32, i32)>,
        dots_x: (i32, i32),
        pub hover: Option<Hit>,
        hover_since: Instant,
        pub pressed: Option<Hit>,
        tip_for: Option<usize>,
        tip_monitors: Vec<MonInfo>,
        /// 떠 있는 창마다 지금 모양과 마지막으로 그린 모양. 번호: 0 메뉴 버튼, 1 풍선(모니터 패널), 2 안내 글, 3 통계,
        /// 4 전체 화면의 탭 줄.
        shapes: [PopupShape; 5],
        drawn: [PopupShape; 5],
        pub layout_dirty: bool,
        pub bar_dirty: bool,
        pub popups_dirty: bool,
        /// 시험용: 마우스가 여기 있는 것처럼 본다.
        pub force_hover: Option<Hit>,
        /// 파일 전송 카드에 보일 것과, 카드 안 버튼 자리(카드 안 좌표).
        transfers: Vec<crate::viewer_api::Transfer>,
        xfer_hits: Vec<(RECT, XferAct)>,
        xfer_drawn: Instant,
        /// 바로 앞 바퀴에 원격 창이 보였는지(최소화에서 돌아온 때를 안다)와, 되살아난 떠 있는 창을 마지막으로 살핀 때.
        was_shown: bool,
        ghost_checked: Instant,
        /// 전송 카드 진단 기록용: 마지막으로 적은 카드 상태와, 진행이 마지막으로 바뀐 때(받은 양, 그때, 이미 적었는지).
        xfer_logged: Vec<(bool, usize, Option<usize>, bool)>,
        xfer_moved: (u64, Instant, bool),
        /// 시험용: 메뉴 버튼에 마우스가 올라간 것처럼 그린다.
        pub force_float_hot: bool,
        /// 안내 글 크기 재기 결과(같은 글이면 다시 재지 않는다).
        notice_size: (Vec<String>, i32, i32),
        /// 버튼 안내에 보일 단축키 이름: 전체 화면, 메뉴, 다음 모니터(없으면 빈 글자).
        pub key_labels: [String; 3],
        /// 지금 띄운 버튼 안내와, 메뉴 버튼(떠 있는 것)에 마우스를 올린 때.
        hint_kind: Option<HintKind>,
        float_since: Option<Instant>,
        /// 메뉴 버튼에 마우스를 올려 '전체 화면' 버튼이 위에 펼쳐진 상태.
        float_open: bool,
        /// 시험용: 마우스를 올리지 않아도 펼친다.
        pub force_float_open: bool,
        /// 시험용: 이 버튼 안내를 바로 띄운다.
        pub force_hint: Option<HintKind>,
    }

    /// 마우스를 올려 두면 안내가 뜨는 버튼.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum HintKind {
        Full,
        Dots,
        Float,
    }

    /// 파일 전송 카드의 버튼.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum XferAct {
        Cancel { upload: bool },
        OpenFolder,
    }

    impl Drop for Ui {
        fn drop(&mut self) {
            unsafe {
                drop(self.hook.take());
                set_key_grab(false);
                // 소유된 창(떠 있는 창)과 자식 창도 함께 없어진다.
                let _ = DestroyWindow(self.top);
            }
            // 남은 사건과 기억해 둔 그림은 버린다.
            let _ = take_events();
            cache_clear();
        }
    }

    impl Ui {
        pub fn new(
            title: &str,
            image: (usize, usize),
            tabs_visible: bool,
            saved: Option<(i32, i32, i32, i32)>,
            maximized: bool,
        ) -> Result<Ui> {
            let hinst: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
            register_classes(hinst);
            let title_text = title.to_string();
            let title = gdi::wide(&format!("{title}\0"));
            let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
            let top = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    TOP_CLASS,
                    PCWSTR(title.as_ptr()),
                    style,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    960,
                    600,
                    None,
                    None,
                    Some(hinst),
                    None,
                )
            }
            .map_err(|e| anyhow::anyhow!("창을 만들지 못했습니다: {e}"))?;
            let scale = unsafe { GetDpiForWindow(top) }.max(96) as f32 / 96.0;
            unsafe {
                // 창 테두리와 그림자도 어둡게(위쪽 줄과 이어져 보이게).
                use windows::Win32::Graphics::Dwm::{DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
                let on: i32 = 1;
                let _ = DwmSetWindowAttribute(top, DWMWA_USE_IMMERSIVE_DARK_MODE, &on as *const _ as *const _, 4);
                let border = gdi::BAR_BG;
                let _ = DwmSetWindowAttribute(top, DWMWA_BORDER_COLOR, &border as *const _ as *const _, 4);
                // 만들 때 계산한 테두리(제목 표시줄 포함)를 새 계산(WM_NCCALCSIZE)으로 다시 잡는다.
                let _ = SetWindowPos(
                    top,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            GRAB_TOP.store(top.0 as isize, std::sync::atomic::Ordering::SeqCst);
            let hook = HookThread::start();
            keylog(format!("원격 화면 창 열림(버전 {}), 키보드 훅 설치 {}", env!("CARGO_PKG_VERSION"), if hook.is_some() { "성공" } else { "실패" }));
            let mut ui = Ui {
                hook,
                top,
                video: HWND::default(),
                float: HWND::default(),
                tip: HWND::default(),
                notice: HWND::default(),
                metrics: HWND::default(),
                barpop: HWND::default(),
                reveal: false,
                pinned: false,
                reveal_left: None,
                float_at: (1.0, 0.42),
                menu_left: false,
                float_press: None,
                full_x: (0, 0),
                win_x: [(0, 0); 3],
                title: title_text,
                tip_left: None,
                tip_hot: None,
                tip_map: None,
                force_drag: false,
                scale,
                fonts: Fonts::new(scale),
                tabs_visible,
                full: None,
                tabs: Vec::new(),
                selected: None,
                tab_x: Vec::new(),
                dots_x: (0, 0),
                hover: None,
                hover_since: Instant::now(),
                pressed: None,
                tip_for: None,
                tip_monitors: Vec::new(),
                shapes: Default::default(),
                drawn: Default::default(),
                transfers: Vec::new(),
                xfer_hits: Vec::new(),
                xfer_drawn: Instant::now(),
                was_shown: true,
                ghost_checked: Instant::now(),
                xfer_logged: Vec::new(),
                xfer_moved: (0, Instant::now(), false),
                force_float_hot: false,
                notice_size: (Vec::new(), 0, 0),
                key_labels: Default::default(),
                hint_kind: None,
                float_since: None,
                float_open: false,
                force_float_open: false,
                force_hint: None,
                layout_dirty: true,
                bar_dirty: true,
                popups_dirty: true,
                force_hover: None,
            };
            BAR_H.with(|b| b.set(ui.docked_h()));
            unsafe {
                ui.video = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    VIDEO_CLASS,
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                    0,
                    0,
                    16,
                    16,
                    Some(top),
                    None,
                    Some(hinst),
                    None,
                )?;
                let popup = |kind: isize, alpha: u8| -> Result<HWND> {
                    let ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
                    let h = CreateWindowExW(ex, POPUP_CLASS, w!(""), WS_POPUP, 0, 0, 1, 1, Some(top), None, Some(hinst), None)?;
                    SetWindowLongPtrW(h, GWLP_USERDATA, kind);
                    // 0이면 그림마다 투명도를 주는 창(UpdateLayeredWindow, 그림자와 둥근 모서리를 직접 그린다).
                    if alpha > 0 {
                        let _ = SetLayeredWindowAttributes(h, COLORREF(0), alpha, LWA_ALPHA);
                    }
                    Ok(h)
                };
                ui.float = popup(KIND_FLOAT, 0)?;
                ui.tip = popup(KIND_TIP, 0)?;
                ui.barpop = popup(KIND_BAR, 250)?;
                ui.notice = popup(KIND_NOTICE, 0)?;
                // 3번 자리는 파일 전송 진행 카드.
                ui.metrics = popup(KIND_XFER, 0)?;
                // 탐색기에서 파일을 끌어다 놓기. 관리자 권한으로 돌 때도 받을 수 있게 메시지를 연다.
                for h in [top, ui.video] {
                    DragAcceptFiles(h, true);
                    for m in [WM_DROPFILES, WM_COPYDATA, 0x0049] {
                        let _ = ChangeWindowMessageFilterEx(h, m, MSGFLT_ALLOW, None);
                    }
                }
            }
            // 지난번 창 자리가 지금 모니터 안에 들어오면 그대로 쓴다(모니터 배치가 바뀌었으면 새로 정한다).
            let quiet = DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed);
            let restored = !quiet && saved.is_some_and(|r| restore_rect(top, r));
            if !restored {
                ui.initial_size(image, style);
            }
            unsafe {
                if DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed) {
                    // 시험용: 모든 모니터 오른쪽 바깥에 활성화하지 않고 띄운다.
                    let x = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN) + 200;
                    let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
                    let _ = SetWindowPos(top, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                    let _ = ShowWindow(top, SW_SHOWNOACTIVATE);
                } else {
                    // 다른 프로그램이 '창 숨김'으로 띄운 경우에도 창이 보이게 한다(첫 표시 요청은 그 설정에 덮인다).
                    let _ = ShowWindow(top, if restored && maximized { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL });
                    let _ = SetForegroundWindow(top);
                }
            }
            fit_child(top);
            Ok(ui)
        }

        /// 지금 창의 보통 자리(최대화 전 크기)와 최대화 여부. 전체 화면이거나 최소화 중이면 None.
        pub fn placement(&self) -> Option<((i32, i32, i32, i32), bool)> {
            if self.full.is_some() || DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            unsafe {
                if IsIconic(self.top).as_bool() {
                    return None;
                }
                let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                GetWindowPlacement(self.top, &mut wp).ok()?;
                let r = wp.rcNormalPosition;
                // rcNormalPosition은 작업 영역 기준이라 화면 좌표로 바꾼다(작업 표시줄이 왼쪽/위에 있을 때 차이 난다).
                let (dx, dy) = self
                    .monitor_info()
                    .map(|m| (m.rcWork.left - m.rcMonitor.left, m.rcWork.top - m.rcMonitor.top))
                    .unwrap_or((0, 0));
                Some(((r.left + dx, r.top + dy, r.right - r.left, r.bottom - r.top), IsZoomed(self.top).as_bool()))
            }
        }

        /// 처음 창 크기: 이 PC 모니터 작업 영역의 85% 안에 들어오게 줄이고 가운데에 놓는다.
        fn initial_size(&self, image: (usize, usize), style: WINDOW_STYLE) {
            let Some(work) = self.work_area() else { return };
            let (sw, sh) = ((work.right - work.left) as f64, (work.bottom - work.top) as f64);
            let bar = self.bar_h() as f64;
            let (iw, ih) = (image.0.max(1) as f64, image.1.max(1) as f64);
            let k = (sw * 0.85 / iw).min((sh * 0.85 - bar) / ih).min(1.0);
            let (cw, ch) = (((iw * k) as i32).max(320), ((ih * k) as i32).max(200) + bar as i32);
            let mut rc = rect(0, 0, cw, ch);
            unsafe {
                let dpi = GetDpiForWindow(self.top);
                let _ = AdjustWindowRectExForDpi(&mut rc, style, false, WINDOW_EX_STYLE(0), dpi);
                let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
                let x = work.left + ((work.right - work.left) - w).max(0) / 2;
                let y = work.top + ((work.bottom - work.top) - h).max(0) / 2;
                let _ = SetWindowPos(self.top, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }

        fn monitor_info(&self) -> Option<MONITORINFO> {
            unsafe {
                let mon = MonitorFromWindow(self.top, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                GetMonitorInfoW(mon, &mut mi).as_bool().then_some(mi)
            }
        }

        fn work_area(&self) -> Option<RECT> {
            self.monitor_info().map(|m| m.rcWork)
        }

        fn px(&self, v: f32) -> i32 {
            (v * self.scale).round() as i32
        }

        /// 지금 보이는 탭 줄의 높이(창 위쪽에 붙은 것이든 전체 화면에서 내려온 것이든). 안 보이면 0.
        pub fn bar_h(&self) -> i32 {
            if self.full.is_some() && !self.reveal { 0 } else { self.full_bar_h() }
        }

        /// 위쪽 줄이 보일 때의 높이: 모니터 탭이 있으면 40, 숨기면 제목과 버튼만 있는 얇은 줄.
        fn full_bar_h(&self) -> i32 {
            self.px(if self.tabs_visible { BAR_H_96 } else { SLIM_H_96 })
        }

        /// 창 위쪽에 붙어 영상 자리를 차지하는 줄 높이(전체 화면에서는 0: 위쪽 줄이 영상 위에 겹쳐 내려온다).
        /// 창 모드에서는 이 줄이 제목 표시줄 노릇도 하므로 늘 있다.
        /// 전체 화면 키보드 훅이 설치되어 있다.
        pub fn hook_ok(&self) -> bool {
            self.hook.is_some()
        }

        pub fn docked_h(&self) -> i32 {
            if self.full.is_none() { self.full_bar_h() } else { 0 }
        }

        pub fn minimize(&self) {
            unsafe {
                let _ = ShowWindow(self.top, SW_MINIMIZE);
            }
        }

        pub fn toggle_max(&self) {
            unsafe {
                let zoomed = IsZoomed(self.top).as_bool();
                let _ = ShowWindow(self.top, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
            }
        }

        /// 떠 있는 메뉴 버튼을 끄는 중이다.
        pub fn float_dragging(&self) -> bool {
            self.float_press.is_some_and(|(_, _, moved)| moved)
        }

        /// 탭 줄을 그리는 창: 보통은 최상위 창, 전체 화면에서는 내려오는 창.
        fn bar_hwnd(&self) -> HWND {
            if self.full.is_some() { self.barpop } else { self.top }
        }

        /// 탭 줄 왼쪽 위의 화면 좌표.
        fn bar_origin(&self) -> POINT {
            if self.full.is_some() {
                POINT { x: self.shapes[4].rect.0, y: self.shapes[4].rect.1 }
            } else {
                self.top_screen_origin()
            }
        }

        fn bar_width(&self) -> i32 {
            if self.full.is_some() {
                return self.shapes[4].rect.2;
            }
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(self.top, &mut rc);
            }
            rc.right
        }

        pub fn bar_pinned(&self) -> bool {
            self.pinned
        }

        /// 전체 화면에서 탭 줄을 계속 내려 둔다(끄면 마우스가 떠날 때 다시 올라간다).
        pub fn pin_bar(&mut self, on: bool) {
            self.pinned = on;
            if on && self.full.is_some() && !self.reveal {
                self.reveal = true;
                self.reveal_left = None;
            }
            self.bar_dirty = true;
            self.popups_dirty = true;
        }

        /// 전체 화면: 커서가 화면 맨 위에 닿으면 탭 줄을 내리고, 탭 줄과 패널을 떠나면 잠시 뒤 올린다.
        pub fn poll_reveal(&mut self) {
            if self.full.is_none() {
                self.reveal = false;
                return;
            }
            let Some(p) = cursor_pos() else { return };
            let v = self.video_screen_rect();
            let in_x = p.x >= v.left && p.x < v.right;
            // 맨 위에 커서를 올려도 탭 줄을 내리지 않는다(원격 PC의 브라우저 탭, 앱 메뉴를 가리기 때문).
            // 전체 화면에서는 메뉴 버튼으로 메뉴를 열고, '위쪽 줄 계속 보이기'를 켰을 때만 탭 줄이 보인다.
            let edge = false;
            let _ = in_x;
            let zone = in_x && p.y >= v.top - 1 && p.y < v.top + self.px(BAR_H_96) + self.px(12.0);
            let in_tip = self.tip_for.is_some_and(|t| t != TIP_HINT) && self.in_panel_zone(p);
            let inside = zone || in_tip || self.pinned || self.float_press.is_some();
            let (want, left) = reveal_step(self.reveal, edge, inside, self.reveal_left, Instant::now(), REVEAL_HIDE);
            self.reveal_left = left;
            if want != self.reveal {
                self.reveal = want;
                if !want {
                    self.hide_tip();
                    self.hover = None;
                }
                self.bar_dirty = true;
                self.popups_dirty = true;
            }
        }

        /// 모니터 DPI가 바뀌었다(다른 배율의 모니터로 옮겼다).
        pub fn rescale(&mut self) {
            self.scale = unsafe { GetDpiForWindow(self.top) }.max(96) as f32 / 96.0;
            self.fonts = Fonts::new(self.scale);
            BAR_H.with(|b| b.set(self.docked_h()));
            fit_child(self.top);
            self.layout_dirty = true;
            self.bar_dirty = true;
            self.popups_dirty = true;
        }

        pub fn set_tabs_visible(&mut self, on: bool) {
            self.tabs_visible = on;
            self.popups_dirty = true;
            BAR_H.with(|b| b.set(self.docked_h()));
            fit_child(self.top);
            self.hide_tip();
            self.layout_dirty = true;
            self.bar_dirty = true;
        }

        pub fn is_fullscreen(&self) -> bool {
            self.full.is_some()
        }

        /// 테두리 없는 전체 화면(창이 있는 모니터를 꽉 채운다) 켜기/끄기.
        pub fn set_fullscreen(&mut self, on: bool) {
            if on == self.full.is_some() {
                return;
            }
            // 전체 화면에서는 탭 줄이 영상 자리를 차지하지 않는다(위에서 겹쳐 내려온다). 창 크기가 바뀌는 순간
            // 자식 창을 맞추므로 먼저 정해 둔다.
            let docked = if on { 0 } else { self.full_bar_h() };
            BAR_H.with(|b| b.set(docked));
            self.reveal = false;
            self.pinned = false;
            self.reveal_left = None;
            self.hide_tip();
            self.hover = None;
            unsafe {
                if on {
                    let Some(mi) = self.monitor_info() else {
                        BAR_H.with(|b| b.set(self.docked_h()));
                        return;
                    };
                    let style = GetWindowLongPtrW(self.top, GWL_STYLE);
                    let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                    let _ = GetWindowPlacement(self.top, &mut wp);
                    let popup = (style & !(WS_OVERLAPPEDWINDOW.0 as isize)) | WS_POPUP.0 as isize;
                    SetWindowLongPtrW(self.top, GWL_STYLE, popup);
                    let quiet = DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed);
                    let r = if quiet {
                        // 시험용: 이 PC 화면을 덮지 않게 모든 모니터 오른쪽 바깥에 1280x720으로 둔다.
                        let x = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN) + 200;
                        rect(x, GetSystemMetrics(SM_YVIRTUALSCREEN), x + 1280, GetSystemMetrics(SM_YVIRTUALSCREEN) + 720)
                    } else {
                        mi.rcMonitor
                    };
                    let flags =
                        SWP_FRAMECHANGED | SWP_NOOWNERZORDER | if quiet { SWP_NOACTIVATE } else { SET_WINDOW_POS_FLAGS(0) };
                    self.full = Some((style, wp));
                    let _ = SetWindowPos(self.top, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
                } else if let Some((style, wp)) = self.full.take() {
                    SetWindowLongPtrW(self.top, GWL_STYLE, style);
                    let _ = SetWindowPlacement(self.top, &wp);
                    let _ = SetWindowPos(
                        self.top,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER,
                    );
                    if DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed) {
                        // 시험용: Windows가 화면 밖 자리를 화면 안으로 당겨 놓으므로 다시 바깥으로 보낸다.
                        let x = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN) + 200;
                        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
                        let _ = SetWindowPos(self.top, None, x, GetSystemMetrics(SM_YVIRTUALSCREEN), 0, 0, flags);
                    }
                }
            }
            fit_child(self.top);
            self.layout_dirty = true;
            self.bar_dirty = true;
            // 떠 있는 창들을 다시 맨 위로 올리며 보이게 한다.
            for i in [0, 2, 4] {
                if self.shapes[i].visible {
                    let hwnd = [self.float, self.tip, self.notice, self.metrics, self.barpop][i];
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    self.shapes[i] = PopupShape::default();
                }
            }
            self.popups_dirty = true;
        }

        pub fn layout(&mut self) {
            self.layout_dirty = false;
            fit_child(self.top);
            self.popups_dirty = true;
            self.bar_dirty = true;
        }

        /// 영상 자식 창의 화면 좌표 사각형.
        fn video_screen_rect(&self) -> RECT {
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(self.video, &mut rc);
                let mut p = POINT::default();
                let _ = ClientToScreen(self.video, &mut p);
                rect(p.x, p.y, p.x + rc.right, p.y + rc.bottom)
            }
        }

        fn top_screen_origin(&self) -> POINT {
            let mut p = POINT::default();
            unsafe {
                let _ = ClientToScreen(self.top, &mut p);
            }
            p
        }

        /// 메뉴를 열 자리(화면 좌표, 붙는 쪽 끝 x와 위 y): 원격 화면 오른쪽 옆(구글 원격 데스크톱처럼), 왼쪽을 골랐으면 왼쪽 옆.
        /// 탭 줄 버튼, 떠 있는 버튼, 단축키 어느 것으로 열어도 같은 자리다.
        pub fn menu_anchor(&self) -> (i32, i32) {
            let v = self.video_screen_rect();
            let top = if self.full.is_some() && self.bar_h() > 0 { v.top + self.bar_h() } else { v.top };
            let x = if self.menu_left { v.left + self.px(10.0) } else { v.right - self.px(10.0) };
            (x, top + self.px(10.0))
        }

        /// 옆 메뉴가 넘지 않을 높이(넘으면 휠로 내린다).
        /// 떠 있는 메뉴 버튼 자리(화면 좌표 왼쪽, 위, 오른쪽, 아래). 옆 메뉴가 이 버튼을 덮지 않게 비키는 데 쓴다.
        pub fn float_avoid(&self) -> Option<(i32, i32, i32, i32)> {
            if !self.shapes[0].visible {
                return None;
            }
            let (x, y, w, h) = self.float_rect();
            Some((x, y, x + w, y + h))
        }

        pub fn menu_max_h(&self) -> i32 {
            let v = self.video_screen_rect();
            let (_, top) = self.menu_anchor();
            (v.bottom - top - self.px(10.0)).max(self.px(200.0))
        }

        /// 떠 있는 메뉴 버튼 크기(파란 바탕에 흰 '메뉴' 글자, Parsec/구글 원격처럼 가장자리에 붙는 탭).
        fn float_size(&self) -> (i32, i32) {
            (self.px(84.0), self.px(36.0))
        }

        /// 메뉴 버튼이 붙은 가장자리: -1 왼쪽, 1 오른쪽, 0 떠 있음.
        pub fn float_edge(&self) -> i32 {
            if self.float_at.0 >= 0.999 {
                1
            } else if self.float_at.0 <= 0.001 {
                -1
            } else {
                0
            }
        }

        /// 떠 있는 메뉴 버튼이 움직일 수 있는 범위(버튼 왼쪽 위 자리). 가장자리에 붙으면 틈 없이, 아니면 6px 안쪽.
        fn float_room(&self) -> RECT {
            let v = self.video_screen_rect();
            let ((w, h), m) = (self.float_size(), self.px(6.0));
            let (ml, mr) = match self.float_edge() {
                -1 => (0, m),
                1 => (m, 0),
                _ => (m, m),
            };
            rect(v.left + ml, v.top + m, (v.right - mr - w).max(v.left + ml), (v.bottom - m - h).max(v.top + m))
        }

        /// 커서가 메뉴 버튼 위에 있거나 누르는 중(버튼을 밝게 그린다).
        fn float_hot(&self) -> bool {
            if self.float_press.is_some() || self.force_float_hot {
                return true;
            }
            let (x, y, w, h) = self.float_rect();
            cursor_pos().is_some_and(|p| p.x >= x && p.x < x + w && p.y >= y && p.y < y + h)
        }

        fn float_rect(&self) -> (i32, i32, i32, i32) {
            let r = self.float_room();
            let (w, h) = self.float_size();
            let x = r.left + ((r.right - r.left) as f32 * self.float_at.0).round() as i32;
            let y = r.top + ((r.bottom - r.top) as f32 * self.float_at.1).round() as i32;
            (x, y, w, h)
        }

        /// 펼쳐진 '전체 화면' 버튼의 높이(메뉴 버튼보다 조금 크다).
        fn float_fs_h(&self) -> i32 {
            self.px(46.0)
        }

        /// '전체 화면' 버튼이 메뉴 버튼 위에 붙는가(위로 펼칠 자리가 없으면 아래).
        fn float_fs_up(&self) -> bool {
            let (_, y, _, _) = self.float_rect();
            y - self.float_fs_h() >= self.video_screen_rect().top
        }

        /// 펼친 모양까지 합친 자리(펼치지 않았으면 메뉴 버튼 자리 그대로).
        fn float_view_rect(&self) -> (i32, i32, i32, i32) {
            let (x, y, w, h) = self.float_rect();
            if !self.float_open {
                return (x, y, w, h);
            }
            let fh = self.float_fs_h();
            if self.float_fs_up() { (x, y - fh, w, h + fh) } else { (x, y, w, h + fh) }
        }

        /// 펼쳐진 '전체 화면' 버튼 자리.
        fn float_fs_rect(&self) -> (i32, i32, i32, i32) {
            let (x, y, w, h) = self.float_rect();
            let fh = self.float_fs_h();
            if self.float_fs_up() { (x, y - fh, w, fh) } else { (x, y + h, w, fh) }
        }

        /// 커서가 펼쳐진 '전체 화면' 버튼 위에 있는가.
        fn float_fs_hot(&self) -> bool {
            if !self.float_open {
                return false;
            }
            let (x, y, w, h) = self.float_fs_rect();
            cursor_pos().is_some_and(|p| p.x >= x && p.x < x + w && p.y >= y && p.y < y + h)
        }

        /// 눌린 곳이 펼쳐진 '전체 화면' 버튼인가.
        pub fn float_fs_hit(&self) -> bool {
            self.float_fs_hot()
        }

        /// 떠 있는 메뉴 버튼을 눌렀다.
        pub fn press_float(&mut self) {
            if let Some(p) = cursor_pos() {
                self.float_press = Some((p, self.float_at, false));
            }
        }

        /// 떠 있는 메뉴 버튼을 누른 채 움직이면 버튼을 옮기고, 움직이지 않고 떼면 true(메뉴를 연다).
        pub fn poll_float(&mut self) -> bool {
            let Some((p0, at0, moved)) = self.float_press else { return false };
            let Some(p) = cursor_pos() else { return false };
            if !key_down(0x01) {
                self.float_press = None;
                if moved {
                    // 가장자리 가까이에 놓으면 그 가장자리에 붙인다(구글 원격의 옆 탭처럼).
                    let r = self.float_room();
                    let snap = self.px(48.0) as f32 / (r.right - r.left).max(1) as f32;
                    if self.float_at.0 < snap {
                        self.float_at.0 = 0.0;
                    } else if self.float_at.0 > 1.0 - snap {
                        self.float_at.0 = 1.0;
                    }
                }
                return !moved;
            }
            let (dx, dy) = (p.x - p0.x, p.y - p0.y);
            let moved = moved || dx.abs() > self.px(4.0) || dy.abs() > self.px(4.0);
            if moved {
                let r = self.float_room();
                let (rw, rh) = ((r.right - r.left).max(1) as f32, (r.bottom - r.top).max(1) as f32);
                self.float_at = ((at0.0 + dx as f32 / rw).clamp(0.0, 1.0), (at0.1 + dy as f32 / rh).clamp(0.0, 1.0));
            }
            self.float_press = Some((p0, at0, moved));
            false
        }

        /// 탭 줄 안의 점 (창 안 좌표)이 무엇 위인지.
        pub fn hit(&self, x: i32, y: i32) -> Option<Hit> {
            if y < 0 || y >= self.bar_h() {
                return None;
            }
            if x >= self.dots_x.0 && x < self.dots_x.1 {
                return Some(Hit::Dots);
            }
            if x >= self.full_x.0 && x < self.full_x.1 {
                return Some(Hit::Full);
            }
            for (k, hit) in [Hit::Min, Hit::Max, Hit::Close].into_iter().enumerate() {
                let (a, b) = self.win_x[k];
                if x >= a && x < b {
                    return Some(hit);
                }
            }
            self.tab_x.iter().position(|(a, b)| x >= *a && x < *b).map(Hit::Tab)
        }

        /// 지금 커서가 탭 줄 위에 있으면 그곳.
        fn hit_cursor(&self) -> Option<Hit> {
            if self.force_hover.is_some() {
                return self.force_hover;
            }
            if self.bar_h() == 0 {
                return None;
            }
            let p = cursor_pos()?;
            if unsafe { WindowFromPoint(p) } != self.bar_hwnd() {
                return None;
            }
            let o = self.bar_origin();
            self.hit(p.x - o.x, p.y - o.y)
        }

        /// 커서가 탭 줄(빈 곳 포함) 위에 있다.
        fn cursor_on_bar(&self) -> bool {
            if self.force_hover.is_some() {
                return true;
            }
            let h = self.bar_h();
            let Some(p) = cursor_pos().filter(|_| h > 0) else { return false };
            let o = self.bar_origin();
            p.x >= o.x
                && p.x < o.x + self.bar_width()
                && p.y >= o.y
                && p.y < o.y + h
                && unsafe { WindowFromPoint(p) } == self.bar_hwnd()
        }

        /// 커서가 탭 줄이나 모니터 패널 위에 있다(이때 끄는 중인 원격 커서를 멈춰 둔다).
        pub fn cursor_on_overlay(&self) -> bool {
            self.cursor_on_bar()
                || (self.tip_for.is_some_and(|t| t != TIP_HINT) && cursor_pos().is_some_and(|p| self.in_panel_zone(p)))
        }

        /// 모니터 패널과, 탭 줄에서 패널까지 내려가는 틈(이곳을 지나는 동안 패널을 닫지 않는다).
        fn in_panel_zone(&self, p: POINT) -> bool {
            let s = &self.shapes[1];
            if !s.visible {
                return false;
            }
            let (x, y, w, h) = s.rect;
            let m = self.px(4.0);
            let top = (self.bar_origin().y + self.bar_h()).min(y);
            p.x >= x - m && p.x < x + w + m && p.y >= top && p.y < y + h + m
        }

        /// 모니터 패널 안 좌표의 모니터 칸 번호(패널을 띄울 때 받은 모니터 목록 안의 번호).
        fn panel_box_at_client(&self, cx: i32, cy: i32) -> Option<usize> {
            if !self.shapes[1].visible {
                return None;
            }
            let map = self.tip_map?;
            map_rects(&self.tip_monitors, map).iter().position(|&(l, t, r, b)| cx >= l && cx < r && cy >= t && cy < b)
        }

        fn panel_box_at(&self, p: POINT) -> Option<usize> {
            let (x, y, _, _) = self.shapes[1].rect;
            self.panel_box_at_client(p.x - x, p.y - y)
        }

        /// 모니터 패널 안 좌표의 모니터(MonInfo.index).
        pub fn panel_monitor_at_client(&self, cx: i32, cy: i32) -> Option<u8> {
            self.panel_box_at_client(cx, cy).and_then(|k| self.tip_monitors.get(k)).map(|m| m.index)
        }

        /// 끌던 것을 지금 놓으면 옮길 모니터: 모니터 패널의 칸 위, 또는 모니터 탭 위.
        pub fn drop_target(&self) -> Option<u8> {
            if self.tip_for == Some(TIP_DROP) {
                if let Some(k) = cursor_pos().and_then(|p| self.panel_box_at(p)) {
                    return self.tip_monitors.get(k).map(|m| m.index);
                }
            }
            match self.hit_cursor() {
                Some(Hit::Tab(i)) => match self.tabs.get(i).and_then(|t| t.target) {
                    Some(Target::Monitor(m)) => Some(m),
                    _ => None,
                },
                _ => None,
            }
        }

        /// 마우스를 올린 곳을 강조하고, 탭 위에 잠시 머물면 모니터 패널(풍선)을 띄운다. 패널은 마우스가 탭에서 패널로
        /// 옮겨 가는 동안 닫히지 않고, 모니터 칸을 누르면 그 화면으로 바뀐다. 원격에서 창을 끌면서 탭 줄에 오면 바로
        /// '창을 옮길 모니터' 패널을 띄운다(`dragging`).
        pub fn poll_hover(&mut self, monitors: &[MonInfo], dragging: bool) {
            let dragging = dragging || self.force_drag;
            let hit = self.hit_cursor();
            if hit != self.hover {
                self.hover = hit;
                self.hover_since = Instant::now();
                self.bar_dirty = true;
            }
            let now = Instant::now();
            let p = cursor_pos();
            // 버튼 안내(TIP_HINT)는 모니터 패널이 아니다: 패널 유지 규칙(마우스가 패널로 가는 동안 기다리기)을 적용하지 않는다.
            let open = self.tip_for.is_some_and(|t| t != TIP_HINT);
            let in_panel = open && p.is_some_and(|p| self.in_panel_zone(p));
            let hint = if dragging { None } else { self.hint_due() };
            let want = if dragging {
                let keep = in_panel && self.tip_for == Some(TIP_DROP);
                (monitors.len() >= 2 && (self.cursor_on_bar() || keep)).then_some(TIP_DROP)
            } else if hint.is_some() {
                Some(TIP_HINT)
            } else if self.tip_for == Some(TIP_DROP) {
                None
            } else {
                match self.hover {
                    Some(Hit::Tab(i)) if open || self.hover_since.elapsed() >= TIP_DELAY => {
                        self.tip_left = None;
                        Some(i)
                    }
                    Some(_) => None,
                    None if in_panel => {
                        self.tip_left = None;
                        self.tip_for
                    }
                    None if open => {
                        let t = *self.tip_left.get_or_insert(now);
                        if now.duration_since(t) < TIP_GRACE { self.tip_for } else { None }
                    }
                    None => None,
                }
            };
            let hot = if want.is_some() && want == self.tip_for && want != Some(TIP_HINT) {
                p.and_then(|p| self.panel_box_at(p))
            } else {
                None
            };
            if want != self.tip_for || hot != self.tip_hot || (want == Some(TIP_HINT) && hint != self.hint_kind) {
                self.tip_hot = hot;
                match (want, hint) {
                    (Some(TIP_HINT), Some(k)) => self.show_hint(k),
                    (Some(i), _) => self.show_tip(i, monitors),
                    (None, _) => self.hide_tip(),
                }
            }
        }

        /// 마우스를 1초 올려 둔 버튼(전체 화면, 메뉴 버튼). 없으면 None.
        fn hint_due(&mut self) -> Option<HintKind> {
            if self.force_hint.is_some() {
                return self.force_hint;
            }
            // 떠 있는 메뉴 버튼: 누르는 중이 아니고 커서가 그 위에 있어야 한다.
            let over_float = self.shapes[0].visible && self.float_press.is_none() && {
                let (x, y, w, h) = self.float_rect();
                cursor_pos().is_some_and(|p| p.x >= x && p.x < x + w && p.y >= y && p.y < y + h)
            };
            if !over_float {
                self.float_since = None;
            }
            let held = self.hover_since.elapsed() >= HINT_DELAY;
            match self.hover {
                Some(Hit::Full) if held => Some(HintKind::Full),
                Some(Hit::Dots) if held => Some(HintKind::Dots),
                None if over_float && self.float_since.get_or_insert_with(Instant::now).elapsed() >= HINT_DELAY => {
                    Some(HintKind::Float)
                }
                _ => None,
            }
        }

        pub fn hide_tip(&mut self) {
            TIP_PASS.set(false);
            self.hint_kind = None;
            self.tip_for = None;
            self.tip_hot = None;
            self.tip_map = None;
            self.tip_left = None;
            self.set_popup(1, false, (0, 0, 0, 0), Vec::new());
        }

        /// 탭 줄을 그린다.
        pub fn draw_bar(&mut self, stats: &str) {
            self.bar_dirty = false;
            let bar_h = self.bar_h();
            let w = self.bar_width();
            if bar_h <= 0 || w <= 0 {
                self.tab_x.clear();
                self.dots_x = (0, 0);
                self.full_x = (0, 0);
                self.win_x = [(0, 0); 3];
                CAPTION_HOT.with(|c| c.borrow_mut().clear());
                return;
            }
            let s = self.scale;
            let m = MemDc::new(w, bar_h);
            let dc = m.dc;
            gdi::fill(dc, rect(0, 0, w, bar_h), gdi::BAR_BG);

            // 맨 오른쪽: 창 버튼(최소화, 최대화, 닫기). 전체 화면에서는 없다.
            let bw = self.px(46.0);
            let mut right = w;
            self.win_x = [(0, 0); 3];
            if self.full.is_none() {
                for k in (0..3).rev() {
                    self.win_x[k] = (right - bw, right);
                    right -= bw;
                }
                right -= self.px(4.0);
            }
            // 그 왼쪽: 메뉴 버튼(점 세 개), 전체 화면 버튼, 통계.
            let dots = (right - self.px(38.0), right - self.px(2.0));
            self.dots_x = dots;
            let full = (dots.0 - self.px(38.0), dots.0 - self.px(2.0));
            self.full_x = full;
            // 속도 정보가 길면 뒤쪽 항목부터 뺀다(글자 중간에서 자르지 않게).
            let room = w * 40 / 100;
            let mut fit = String::new();
            let sep = if stats.contains(" · ") { " · " } else { "  " };
            for part in stats.split(sep).filter(|p| !p.is_empty()) {
                let next = if fit.is_empty() { part.to_string() } else { format!("{fit} · {}", part.trim()) };
                if gdi::measure(dc, &next, self.fonts.small).0 > room {
                    break;
                }
                fit = next;
            }
            let stats = fit.as_str();
            let stats_w = if stats.is_empty() { 0 } else { gdi::measure(dc, stats, self.fonts.small).0 };
            let tabs_right = full.0 - if stats_w > 0 { stats_w + self.px(56.0) } else { self.px(8.0) };

            if self.tabs_visible {
                let wants: Vec<i32> = self
                    .tabs
                    .iter()
                    .map(|t| {
                        if t.all {
                            self.px(48.0)
                        } else {
                            let tw = gdi::measure(dc, &t.label, self.fonts.bold).0;
                            (self.px(12.0) + self.px(16.0) + self.px(8.0) + tw + self.px(14.0)).min(self.px(240.0))
                        }
                    })
                    .collect();
                self.tab_x = layout_tabs(&wants, self.px(8.0), tabs_right, self.px(4.0), self.px(48.0));
            } else {
                self.tab_x.clear();
                // 모니터 탭을 숨기면 창 제목만 흐리게 보인다.
                let ix = self.px(12.0);
                let iw = self.px(15.0);
                gdi::icon(dc, "monitor", ix + iw / 2, bar_h / 2, iw, gdi::ACCENT);
                let r = rect(ix + iw + self.px(9.0), 0, tabs_right, bar_h);
                gdi::text(dc, &self.title, r, self.fonts.small, gdi::TEXT_DIM, DT_LEFT);
            }

            // 탭: 알약 모양. 고른 탭은 밝은 바탕에 파란 아이콘, 마우스를 올린 탭은 옅은 바탕.
            let pill_h = (bar_h - self.px(12.0)).max(self.px(20.0));
            let (pt, pb) = ((bar_h - pill_h) / 2, (bar_h - pill_h) / 2 + pill_h);
            for (i, (tab, (x0, x1))) in self.tabs.iter().zip(self.tab_x.iter().copied()).enumerate() {
                let sel = self.selected == Some(i);
                let hover = self.hover == Some(Hit::Tab(i));
                let pill = rect(x0, pt, x1, pb);
                if sel {
                    gdi::round(dc, pill, self.px(20.0), gdi::TAB_SEL, None);
                    gdi::stroke_round(dc, pill, self.px(20.0), 1.0, gdi::rgb(255, 255, 255), 0.07);
                } else if hover {
                    gdi::round(dc, pill, self.px(20.0), gdi::TAB_HOVER, None);
                }
                let icon_c = if sel { gdi::ACCENT } else { gdi::TEXT_DIM };
                if tab.all {
                    let iw = self.px(22.0);
                    gdi::all_icon(dc, x0 + (x1 - x0 - iw) / 2, bar_h / 2 - iw * 3 / 8 - self.px(1.0), iw, icon_c, s);
                } else {
                    let isz = self.px(16.0);
                    let ix = x0 + self.px(12.0);
                    gdi::icon(dc, "monitor", ix + isz / 2, bar_h / 2, isz, icon_c);
                    let tx = ix + isz + self.px(8.0);
                    let text_color = if sel {
                        gdi::TEXT
                    } else if hover {
                        gdi::rgb(214, 218, 226)
                    } else {
                        gdi::TEXT_DIM
                    };
                    let font = if sel { self.fonts.bold } else { self.fonts.normal };
                    gdi::text(dc, &tab.label, rect(tx, pt, x1 - self.px(12.0), pb), font, text_color, DT_LEFT);
                }
            }

            if stats_w > 0 {
                // 속도 정보: 초록 점이 있는 작은 알약.
                let end = self.tab_x.last().map(|t| t.1).unwrap_or(0) + self.px(12.0);
                let dot = self.px(6.0);
                let right = full.0 - self.px(8.0);
                let left = (right - stats_w - dot - self.px(30.0)).max(end);
                if right - left > dot + self.px(30.0) {
                    let h2 = self.px(24.0);
                    let r = rect(left, bar_h / 2 - h2 / 2, right, bar_h / 2 + h2 / 2);
                    gdi::round_a(dc, r, h2, gdi::rgb(255, 255, 255), 0.05);
                    let dx = left + self.px(10.0);
                    gdi::ellipse(dc, rect(dx, bar_h / 2 - dot / 2, dx + dot, bar_h / 2 - dot / 2 + dot), gdi::rgb(52, 211, 120));
                    let tr = rect(dx + dot + self.px(7.0), r.top, right - self.px(10.0), r.bottom);
                    gdi::text(dc, stats, tr, self.fonts.small, gdi::TEXT_DIM, DT_LEFT);
                }
            }

            for (hit, (a, b)) in [(Hit::Full, full), (Hit::Dots, dots)] {
                if self.hover == Some(hit) {
                    let c = (a + b) / 2;
                    let r = self.px(15.0).min(bar_h / 2 - 2);
                    gdi::round(dc, rect(c - r, bar_h / 2 - r, c + r, bar_h / 2 + r), self.px(16.0), gdi::TAB_HOVER, None);
                }
            }
            full_icon(dc, (full.0 + full.1) / 2, bar_h / 2, s, gdi::TEXT, self.full.is_some());
            dots_icon(dc, (dots.0 + dots.1) / 2, bar_h / 2, s, gdi::TEXT);

            // 창 버튼.
            let zoomed = unsafe { IsZoomed(self.top).as_bool() };
            for (k, hit) in [Hit::Min, Hit::Max, Hit::Close].into_iter().enumerate() {
                let (a, b) = self.win_x[k];
                if b <= a {
                    continue;
                }
                let hot = self.hover == Some(hit);
                if hot {
                    let c = if hit == Hit::Close { gdi::rgb(196, 43, 28) } else { gdi::TAB_HOVER };
                    gdi::fill(dc, rect(a, 0, b, bar_h), c);
                }
                window_icon(dc, k, (a + b) / 2, bar_h / 2, s, gdi::TEXT, zoomed);
            }

            let mut hot = self.tab_x.clone();
            hot.extend([full, dots]);
            hot.extend(self.win_x.iter().copied().filter(|(a, b)| b > a));
            if self.full.is_none() {
                CAPTION_HOT.with(|c| *c.borrow_mut() = hot);
            }
            let target = self.bar_hwnd();
            m.dump("bar");
            m.blit(target, 0, 0);
            cache_put(target, m);
        }

        /// 떠 있는 창 하나를 보이거나 숨긴다. 모양이 바뀐 경우만 옮긴다.
        fn set_popup(&mut self, i: usize, visible: bool, r: (i32, i32, i32, i32), content: Vec<String>) {
            let shape = PopupShape { visible, rect: r, content };
            if shape == self.shapes[i] {
                return;
            }
            let hwnd = [self.float, self.tip, self.notice, self.metrics, self.barpop][i];
            let old = std::mem::replace(&mut self.shapes[i], shape);
            unsafe {
                if !visible {
                    if old.visible {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    return;
                }
                let (mut x, mut y, mut w, mut h) = r;
                if i <= 3 {
                    // 그림자 자리만큼 창을 키운다(내용은 그 안쪽에 그린다).
                    let m = self.pop_margin();
                    POP_M.set(m);
                    (x, y, w, h) = (x - m, y - m, w + m * 2, h + m * 2);
                } else if (old.rect.2, old.rect.3) != (w, h) || !old.visible {
                    let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, self.px(14.0), self.px(14.0));
                    SetWindowRgn(hwnd, if i == 4 { None } else { Some(rgn) }, false);
                }
                // 처음 보일 때는 맨 위로 올린다(전체 화면으로 바꾼 원격 창 뒤에 가려지지 않게).
                let z = if old.visible { SWP_NOZORDER } else { SET_WINDOW_POS_FLAGS(0) };
                let _ = SetWindowPos(hwnd, Some(HWND_TOP), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW | z);
            }
        }

        fn draw_popup(&mut self, i: usize) {
            self.drawn[i] = self.shapes[i].clone();
            if i == 4 {
                // 전체 화면의 탭 줄은 draw_bar가 그린다.
                self.bar_dirty = true;
                return;
            }
            let shape = &self.shapes[i];
            if !shape.visible {
                return;
            }
            let hwnd = [self.float, self.tip, self.notice, self.metrics, self.barpop][i];
            let (_, _, w, h) = shape.rect;
            let mg = self.pop_margin();
            if i == 3 {
                let m = MemDc::new(w + mg * 2, h + mg * 2);
                self.paint_xfer(&m, w, mg);
                m.dump("xfer");
                m.present(hwnd, None);
                return;
            }
            let m = MemDc::new(w + mg * 2, h + mg * 2);
            let dc = m.dc;
            let card = rect(mg, mg, mg + w, mg + h);
            let white = gdi::rgb(255, 255, 255);
            match i {
                0 => {
                    // 파란 메뉴 버튼, 흰 줄 세 개 아이콘과 '메뉴' 글자. 가장자리에 붙으면 그쪽 모서리를 펴서 옆 탭처럼.
                    let hot = shape.content.first().is_some_and(|c| c.starts_with('1'));
                    // 마우스를 올리면 위(자리가 없으면 아래)로 펼쳐지는 '전체 화면' 버튼: (펼침, 위에 붙음, 그 버튼 위에 커서, 지금 전체 화면)
                    let st = shape.content.get(1).map(|c| c.as_bytes()).unwrap_or(b"0000");
                    let flag = |k: usize| st.get(k) == Some(&b'1');
                    let (open, fs_up, fs_hot, full_on) = (flag(0), flag(1), flag(2), flag(3));
                    let edge = self.float_edge();
                    let (tw, th) = (w + mg * 2, h + mg * 2);
                    let (body, clip) = match edge {
                        1 => (rect(mg, mg, mg + w + h, mg + h), rect(0, 0, mg + w, th)),
                        -1 => (rect(mg - h, mg, mg + w, mg + h), rect(mg, 0, tw, th)),
                        _ => (card, rect(0, 0, tw, th)),
                    };
                    let radius = self.px(14.0);
                    // 위아래로 쌓은 두 칸: 전체 화면 칸(fh)과 메뉴 칸(mh).
                    let fh = if open { self.float_fs_h() } else { 0 };
                    let mh = h - fh;
                    let split = if fs_up { mg + fh } else { mg + mh };
                    let (normal, bright) = (gdi::rgb(46, 118, 245), gdi::rgb(77, 144, 255));
                    gdi::push_clip(dc, clip);
                    gdi::shadow(dc, body, radius, mg * 2 / 3);
                    gdi::round(dc, body, radius, if hot && !open { bright } else { normal }, None);
                    if open {
                        // 커서가 있는 칸만 밝게(몸통 모양 그대로 그 칸만 다시 칠한다).
                        for (is_fs, on) in [(true, fs_hot), (false, hot)] {
                            if on {
                                let part = if is_fs == fs_up { rect(0, 0, tw, split) } else { rect(0, split, tw, th) };
                                gdi::push_clip(dc, part);
                                gdi::round(dc, body, radius, bright, None);
                                gdi::pop_clip(dc);
                            }
                        }
                        let (x0, x1) = ((mg + w / 8) as f32, (mg + w * 7 / 8) as f32);
                        gdi::linesf(dc, &[(x0, split as f32), (x1, split as f32)], 1.0 * self.scale, white, 0.35);
                    }
                    gdi::stroke_round(dc, body, radius, 1.0, white, if hot || fs_hot { 0.35 } else { 0.22 });
                    gdi::pop_clip(dc);
                    m.set_offset(mg, mg);
                    if open {
                        // '전체 화면' 아이콘(지금 전체 화면이면 끝내기 모양). 메뉴 아이콘보다 조금 크게.
                        let cy = if fs_up { fh / 2 } else { mh + fh / 2 };
                        full_icon(dc, w / 2, cy, self.scale * 1.3, white, full_on);
                    }
                    // 붙은 쪽은 살짝 비켜서 가운데가 화면 안쪽으로 보이게.
                    let shift = self.px(2.0) * -edge;
                    let font = self.fonts.bold;
                    let label = "메뉴";
                    let (lw, _) = gdi::measure(dc, label, font);
                    let iw = self.px(14.0);
                    let gap = self.px(7.0);
                    let my0 = if open && fs_up { fh } else { 0 };
                    let x0 = (w - (iw + gap + lw)) / 2 + shift;
                    let s = self.scale;
                    let cy = my0 as f32 + mh as f32 / 2.0;
                    for k in -1..=1 {
                        let y = cy + k as f32 * 4.5 * s;
                        gdi::linesf(dc, &[(x0 as f32, y), ((x0 + iw) as f32, y)], 1.8 * s, white, 1.0);
                    }
                    gdi::text(dc, label, rect(x0 + iw + gap, my0, w, my0 + mh), font, white, DT_LEFT);
                }
                1 if shape.content.get(3).is_some_and(|c| c == "hint") => {
                    // 버튼 안내: 알약 모양 한 줄.
                    gdi::shadow(dc, card, h, mg);
                    gdi::round_a(dc, card, h, gdi::rgb(20, 21, 26), 0.95);
                    gdi::stroke_round(dc, card, h, 1.0, white, 0.12);
                    m.set_offset(mg, mg);
                    let font = self.fonts.normal;
                    let lh = gdi::measure(dc, "가", font).1;
                    let y = (h - lh) / 2;
                    gdi::text(dc, &shape.content[0], rect(self.px(12.0), y, w - self.px(12.0), y + lh), font, gdi::TEXT, DT_CENTER);
                }
                1 => {
                    let radius = self.px(28.0);
                    gdi::shadow(dc, card, radius, mg);
                    gdi::round_a(dc, card, radius, gdi::rgb(22, 23, 28), 0.97);
                    gdi::stroke_round(dc, card, radius, 1.0, white, 0.09);
                    m.set_offset(mg, mg);
                    self.paint_tip(dc, w, h);
                }
                _ => {
                    // 아래쪽 안내: 둥근 토스트.
                    let radius = if shape.content.len() <= 1 { h } else { self.px(28.0) };
                    gdi::shadow(dc, card, radius, mg);
                    gdi::round_a(dc, card, radius, gdi::rgb(20, 21, 26), 0.92);
                    gdi::stroke_round(dc, card, radius, 1.0, white, 0.10);
                    m.set_offset(mg, mg);
                    let font = self.fonts.normal;
                    let lh = gdi::measure(dc, "가", font).1 + self.px(6.0);
                    let top = (h - lh * shape.content.len() as i32) / 2;
                    for (k, line) in shape.content.iter().enumerate() {
                        let y = top + k as i32 * lh;
                        let color = if k == 0 { gdi::TEXT } else { gdi::rgb(190, 195, 204) };
                        gdi::text(dc, line, rect(self.px(18.0), y, w - self.px(18.0), y + lh), font, color, DT_CENTER);
                    }
                }
            }
            m.set_offset(0, 0);
            m.dump(&format!("popup{i}"));
            m.present(hwnd, None);
        }

        /// 파일 전송 카드 크기(카드 하나 높이 84, 사이 8).
        fn xfer_size(&self, n: usize) -> (i32, i32) {
            let n = n.clamp(1, 3) as i32;
            (self.px(344.0), self.px(84.0) * n + self.px(8.0) * (n - 1))
        }

        /// 전송 카드의 버튼을 눌렀다(카드 안 좌표).
        pub fn xfer_hit(&self, x: i32, y: i32) -> Option<XferAct> {
            self.xfer_hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, a)| *a)
        }

        /// 파일 전송 카드들: 상태 아이콘, 제목, 파일 이름, 진행 막대, 크기·속도·남은 시간, 멈추기/폴더 열기.
        fn paint_xfer(&mut self, m: &MemDc, w: i32, mg: i32) {
            let dc = m.dc;
            let white = gdi::rgb(255, 255, 255);
            let green = gdi::rgb(52, 211, 120);
            let red = gdi::rgb(255, 107, 107);
            let (card_h, gap) = (self.px(84.0), self.px(8.0));
            let mut hits = Vec::new();
            let list: Vec<_> = self.transfers.iter().take(3).cloned().collect();
            for (k, t) in list.iter().enumerate() {
                let top = k as i32 * (card_h + gap);
                m.set_offset(0, 0);
                let card = rect(mg, mg + top, mg + w, mg + top + card_h);
                let radius = self.px(24.0);
                gdi::shadow(dc, card, radius, mg);
                gdi::round_a(dc, card, radius, gdi::rgb(22, 23, 28), 0.96);
                gdi::stroke_round(dc, card, radius, 1.0, white, 0.09);
                m.set_offset(mg, mg + top);
                let p = |v: f32| self.px(v);
                let ok = t.finished == Some(0) && !t.cancelled;
                let bad = t.finished.is_some() && !ok;
                let (accent, icon) = if ok {
                    (green, "check")
                } else if bad {
                    (red, "x")
                } else if t.upload {
                    (gdi::ACCENT, "send")
                } else {
                    (gdi::ACCENT, "fetch")
                };
                // 둥근 상태 아이콘.
                let d = p(36.0);
                let (bx, by) = (p(14.0), p(14.0));
                gdi::ellipse_a(dc, rect(bx, by, bx + d, by + d), accent, 0.18);
                if icon == "check" {
                    let s = d as f32 / 36.0;
                    let pt = |x: f32, y: f32| (bx as f32 + x * s, by as f32 + y * s);
                    gdi::linesf(dc, &[pt(11.0, 18.5), pt(16.0, 23.5), pt(25.5, 13.0)], 2.2 * s, accent, 1.0);
                } else {
                    gdi::icon(dc, icon, bx + d / 2, by + d / 2, p(16.0), accent);
                }
                let tx = bx + d + p(12.0);
                let n =
                    if t.files > 1 { format!(" · {}/{}개", (t.files_done + 1).min(t.files), t.files) } else { String::new() };
                let title = match (t.upload, t.finished, t.cancelled) {
                    (_, Some(_), true) => "멈췄어요".to_string(),
                    (true, Some(0), _) => {
                        format!("다 보냈어요{}", if t.files > 1 { format!(" · {}개", t.files) } else { String::new() })
                    }
                    (false, Some(0), _) => {
                        format!("다 받았어요{}", if t.files > 1 { format!(" · {}개", t.files) } else { String::new() })
                    }
                    (_, Some(f), _) => format!("{f}개를 {}지 못했어요", if t.upload { "보내" } else { "받" }),
                    (true, None, _) => format!("보내는 중{n}"),
                    (false, None, _) => format!("받는 중{n}"),
                };
                // 오른쪽 위 버튼: 진행 중이면 멈추기(X), 다 받았으면 폴더 열기.
                let btn_right = w - p(12.0);
                let mut text_right = w - p(14.0);
                if t.finished.is_none() {
                    let bs = p(28.0);
                    let r = rect(btn_right - bs, p(12.0), btn_right, p(12.0) + bs);
                    gdi::ellipse_a(dc, r, white, 0.07);
                    gdi::icon(dc, "x", (r.left + r.right) / 2, (r.top + r.bottom) / 2, p(12.0), gdi::TEXT_DIM);
                    hits.push((offset_rect(r, 0, top), XferAct::Cancel { upload: t.upload }));
                    text_right = r.left - p(6.0);
                } else if !t.upload && !t.cancelled {
                    let label = "폴더 열기";
                    let lw = gdi::measure(dc, label, self.fonts.small).0 + p(20.0);
                    let r = rect(btn_right - lw, p(14.0), btn_right, p(14.0) + p(26.0));
                    gdi::round_a(dc, r, p(26.0), gdi::ACCENT, 0.18);
                    gdi::text(dc, label, r, self.fonts.small, gdi::rgb(170, 200, 255), DT_CENTER);
                    hits.push((offset_rect(r, 0, top), XferAct::OpenFolder));
                    text_right = r.left - p(6.0);
                }
                gdi::text(dc, &title, rect(tx, p(12.0), text_right, p(32.0)), self.fonts.bold, gdi::TEXT, DT_LEFT);
                let sub = if t.upload && t.finished == Some(0) && !t.cancelled {
                    "원격 PC의 다운로드\\Skylane에 저장했어요".to_string()
                } else {
                    t.name.clone()
                };
                gdi::text(dc, &sub, rect(tx, p(32.0), text_right, p(50.0)), self.fonts.small, gdi::TEXT_DIM, DT_LEFT);
                // 진행 막대.
                let (bl, br, bt) = (tx, w - p(16.0), p(57.0));
                let bar = rect(bl, bt, br, bt + p(5.0));
                gdi::round_a(dc, bar, p(6.0), white, 0.10);
                let frac = if t.total == 0 {
                    if t.finished.is_some() { 1.0 } else { 0.0 }
                } else {
                    (t.done as f64 / t.total as f64).clamp(0.0, 1.0)
                };
                let fw = ((br - bl) as f64 * frac).round() as i32;
                if fw > 0 {
                    gdi::round(dc, rect(bl, bt, bl + fw.max(p(5.0)), bt + p(5.0)), p(6.0), accent, None);
                }
                // 크기, 속도, 남은 시간.
                let mut info = if t.total > 0 {
                    format!("{} / {}", crate::xfer::bytes(t.done), crate::xfer::bytes(t.total))
                } else {
                    crate::xfer::bytes(t.done)
                };
                if t.finished.is_none() {
                    if t.rate >= 1.0 {
                        info.push_str(&format!(" · {}/s", crate::xfer::bytes(t.rate as u64)));
                    }
                    let left = crate::xfer::remaining(t.total.saturating_sub(t.done), t.rate);
                    if !left.is_empty() {
                        info.push_str(" · ");
                        info.push_str(&left);
                    }
                }
                let pct = format!("{:.0}%", frac * 100.0);
                gdi::text(dc, &info, rect(bl, p(64.0), br - p(40.0), p(80.0)), self.fonts.small, gdi::TEXT_DIM, DT_LEFT);
                gdi::text(dc, &pct, rect(br - p(40.0), p(64.0), br, p(80.0)), self.fonts.small, gdi::TEXT, DT_RIGHT);
            }
            m.set_offset(0, 0);
            self.xfer_hits = hits;
        }

        /// 떠 있는 창의 그림자 자리.
        fn pop_margin(&self) -> i32 {
            self.px(16.0)
        }

        /// 모니터 패널을 띄운다. `i`는 탭 번호, `TIP_DROP`이면 끌던 창을 놓을 모니터를 고르는 패널.
        fn show_tip(&mut self, i: usize, monitors: &[MonInfo]) {
            let drop = i == TIP_DROP;
            TIP_PASS.set(false);
            self.hint_kind = None;
            // 이미 같은 패널이 떠 있으면 자리를 옮기지 않는다(마우스로 칸을 고르는 동안 패널이 움직이지 않게).
            let keep_x = (self.tip_for == Some(i) && self.shapes[1].visible).then_some(self.shapes[1].rect.0);
            self.tip_for = Some(i);
            let (title, sub, hint, map, lit) = if drop {
                (
                    "창을 옮길 모니터".to_string(),
                    "옮길 모니터 위에서 마우스 버튼을 떼세요".to_string(),
                    String::new(),
                    true,
                    "-".to_string(),
                )
            } else {
                let Some(tab) = self.tabs.get(i).cloned() else { return };
                let (t, s) = tip_text(&tab);
                let map = !monitors.is_empty() && tab.target.is_some();
                let hint = if map && monitors.len() >= 2 {
                    match self.key_labels[2].as_str() {
                        "" => "모니터를 누르면 그 화면을 봐요".to_string(),
                        k => format!("모니터를 누르면 그 화면을 봐요 · 다음 모니터 {k}"),
                    }
                } else {
                    String::new()
                };
                let lit = if tab.all { "all".to_string() } else { tab.mon.map(|k| k.to_string()).unwrap_or_else(|| "-".into()) };
                (t, s, hint, map, lit)
            };
            let tw = gdi::measure_screen(&title, self.fonts.bold);
            let sw = gdi::measure_screen(&sub, self.fonts.small);
            let hw = if hint.is_empty() { (0, 0) } else { gdi::measure_screen(&hint, self.fonts.small) };
            let (mw, mh) = if map { self.map_size(monitors, drop) } else { (0, 0) };
            let pad = self.px(14.0);
            let w = tw.0.max(sw.0).max(mw).max(hw.0) + pad * 2;
            let map_y = pad + tw.1 + self.px(3.0) + sw.1 + self.px(10.0);
            let mut h = if map { map_y + mh + pad } else { pad + tw.1 + self.px(3.0) + sw.1 + pad };
            if !hint.is_empty() {
                h += hw.1 + self.px(6.0);
            }
            self.tip_map = map.then_some((pad + (w - 2 * pad - mw) / 2, map_y, mw, mh));
            let o = self.bar_origin();
            let y = o.y + self.bar_h() + self.px(6.0);
            let mut x = match keep_x {
                Some(x) => x,
                None if drop && !DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed) => {
                    cursor_pos().map(|p| p.x - w / 2).unwrap_or(o.x)
                }
                None if drop => o.x,
                None => o.x + self.tab_x.get(i).map(|t| t.0).unwrap_or(0),
            };
            if let Some(work) = self.monitor_info().map(|m| m.rcMonitor) {
                if !DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed) {
                    x = x.min(work.right - w - self.px(4.0)).max(work.left);
                }
            }
            let hot = self.tip_hot.map(|k| k.to_string()).unwrap_or_else(|| "-".into());
            let id = if drop { "drop".to_string() } else { i.to_string() };
            let content = vec![title, sub, hint, id, lit, hot];
            self.tip_monitors = monitors.to_vec();
            self.set_popup(1, true, (x, y, w, h), content);
            self.draw_popup(1);
        }

        /// 버튼 안내('전체 화면 - Ctrl+Shift+F')를 버튼 아래(메뉴 버튼은 옆)에 띄운다. 마우스는 아래 창으로 지나간다.
        fn show_hint(&mut self, kind: HintKind) {
            let (name, key) = match kind {
                HintKind::Full => (if self.full.is_some() { "전체 화면 끝내기" } else { "전체 화면" }, self.key_labels[0].clone()),
                HintKind::Dots | HintKind::Float => ("메뉴", self.key_labels[1].clone()),
            };
            let text = if key.is_empty() { name.to_string() } else { format!("{name} - {key}") };
            let tw = gdi::measure_screen(&text, self.fonts.normal);
            let (w, h) = (tw.0 + self.px(30.0), tw.1 + self.px(18.0));
            let (mut x, y) = match kind {
                HintKind::Float => {
                    let (fx, fy, fw, fh) = self.float_view_rect();
                    let v = self.video_screen_rect();
                    let left = fx - w - self.px(8.0);
                    (if left >= v.left { left } else { fx + fw + self.px(8.0) }, fy + (fh - h) / 2)
                }
                HintKind::Full | HintKind::Dots => {
                    let (a, b) = if kind == HintKind::Full { self.full_x } else { self.dots_x };
                    let o = self.bar_origin();
                    (o.x + (a + b) / 2 - w / 2, o.y + self.bar_h() + self.px(8.0))
                }
            };
            if let Some(work) = self.monitor_info().map(|m| m.rcMonitor) {
                if !DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed) {
                    x = x.min(work.right - w - self.px(4.0)).max(work.left);
                }
            }
            TIP_PASS.set(true);
            self.tip_for = Some(TIP_HINT);
            self.hint_kind = Some(kind);
            self.tip_map = None;
            self.tip_hot = None;
            let content = vec![text, String::new(), String::new(), "hint".into(), "-".into(), "-".into()];
            self.set_popup(1, true, (x, y, w, h), content);
            self.draw_popup(1);
        }

        /// 패널 안 모니터 배치 그림의 크기(끌던 창을 놓을 때는 더 크게).
        fn map_size(&self, monitors: &[MonInfo], big: bool) -> (i32, i32) {
            let Some((_, _, bw, bh)) = bounds(monitors) else { return (0, 0) };
            let max_w = self.px(if big { 260.0 } else { 190.0 }) as f64;
            let max_h = self.px(if big { 100.0 } else { 76.0 }) as f64;
            let k = (max_w / bw.max(1) as f64).min(max_h / bh.max(1) as f64);
            ((bw as f64 * k).round() as i32, (bh as f64 * k).round() as i32)
        }

        fn paint_tip(&self, dc: HDC, w: i32, h: i32) {
            let shape = &self.shapes[1];
            if shape.content.len() < 6 {
                return;
            }
            let pad = self.px(14.0);
            let (title, sub, hint) = (&shape.content[0], &shape.content[1], &shape.content[2]);
            let drop = shape.content[3] == "drop";
            let lit = shape.content[4].as_str();
            let tw = gdi::measure(dc, title, self.fonts.bold);
            let sw = gdi::measure(dc, sub, self.fonts.small);
            gdi::text(dc, title, rect(pad, pad, w - pad, pad + tw.1), self.fonts.bold, gdi::TEXT, DT_LEFT);
            let y = pad + tw.1 + self.px(3.0);
            gdi::text(dc, sub, rect(pad, y, w - pad, y + sw.1), self.fonts.small, gdi::TEXT_DIM, DT_LEFT);
            let Some((ox, oy, mw, mh)) = self.tip_map else { return };
            for (k, (l, t, r, b)) in map_rects(&self.tip_monitors, (ox, oy, mw, mh)).into_iter().enumerate() {
                let on = lit == "all" || lit == k.to_string();
                let (fillc, border) = if self.tip_hot == Some(k) {
                    (gdi::rgb(70, 112, 210), gdi::rgb(170, 200, 255))
                } else if on {
                    (gdi::rgb(46, 74, 140), gdi::ACCENT)
                } else {
                    (gdi::rgb(38, 40, 48), gdi::rgb(62, 65, 76))
                };
                gdi::round(dc, rect(l + 2, t + 2, r - 2, b - 2), self.px(10.0), fillc, Some(border));
                let num = (k + 1).to_string();
                let lh = gdi::measure(dc, "가", self.fonts.small).1;
                if drop && b - t > lh * 3 {
                    // 끌던 창을 놓을 때는 칸이 크다: 번호 아래에 모니터 이름도 쓴다.
                    let c = (t + b) / 2;
                    gdi::text(dc, &num, rect(l, c - lh - lh / 2, r, c), self.fonts.bold, gdi::TEXT, DT_CENTER);
                    let name = self.tip_monitors.get(k).map(|m| logic::monitor_label(m, k)).unwrap_or_default();
                    let pad = self.px(6.0);
                    gdi::text(
                        dc,
                        &name,
                        rect(l + pad, c + lh / 4, r - pad, c + lh + lh / 2),
                        self.fonts.small,
                        gdi::TEXT_DIM,
                        DT_CENTER,
                    );
                } else {
                    let font = if drop { self.fonts.bold } else { self.fonts.small };
                    gdi::text(dc, &num, rect(l, t, r, b), font, gdi::TEXT, DT_CENTER);
                }
            }
            if !hint.is_empty() {
                let hy = oy + mh + self.px(6.0);
                gdi::text(dc, hint, rect(pad, hy, w - pad, h - pad / 2), self.fonts.small, gdi::TEXT_DIM, DT_LEFT);
            }
        }

        /// 숨겨 둔 떠 있는 창이 실제로는 보이고 있으면 다시 숨긴다.
        ///
        /// Windows는 원격 창을 최소화할 때 떠 있는 창(소유된 창)을 스스로 숨기고, 되돌릴 때 스스로 다시 보인다.
        /// 최소화해 둔 사이에 전송이 끝나 카드가 없어지면(안내 글, 모니터 패널도 같다) 우리 기록은 이미 '숨김'이라
        /// 아무 일도 하지 않는데, Windows가 최소화하던 때의 그림 그대로 다시 띄운다. 그러면 '받는 중 49%'에서 멈춘 카드가
        /// 원격 창을 닫을 때까지 남는다(파일은 이미 다 받았다).
        fn hide_revived_popups(&mut self) {
            const NAMES: [&str; 5] = ["메뉴 버튼", "모니터 패널/버튼 안내", "안내 글", "전송 카드", "전체 화면 탭 줄"];
            for (i, hwnd) in [self.float, self.tip, self.notice, self.metrics, self.barpop].into_iter().enumerate() {
                if !self.shapes[i].visible && unsafe { IsWindowVisible(hwnd).as_bool() } {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    keylog(format!("숨겨 둔 {}이(가) 다시 보여서 숨김(최소화했다 되돌리면 Windows가 옛 그림으로 다시 띄움)", NAMES[i]));
                }
            }
        }

        /// 진단 기록: 전송 카드가 생기고, 끝나고, 사라지는 때와 진행이 5초 넘게 그대로인 때를 남긴다(파일 이름은 남기지 않는다).
        /// 사용자가 '진행 카드가 멈췄다'고 할 때 전송이 멈춘 것인지 카드 그림만 멈춘 것인지 이 줄들로 가린다.
        fn log_transfers(&mut self, transfers: &[crate::viewer_api::Transfer], has_video: bool) {
            let line = |t: &crate::viewer_api::Transfer| {
                format!(
                    "{} {}/{}개 {} / {} 속도 {}/s 끝={:?} 멈춤={}",
                    if t.upload { "보내기" } else { "받기" },
                    t.files_done,
                    t.files,
                    crate::xfer::bytes(t.done),
                    crate::xfer::bytes(t.total),
                    crate::xfer::bytes(t.rate as u64),
                    t.finished,
                    t.cancelled
                )
            };
            let kinds: Vec<_> = transfers.iter().map(|t| (t.upload, t.files, t.finished, t.cancelled)).collect();
            if kinds != self.xfer_logged {
                let all: Vec<String> = transfers.iter().map(line).collect();
                keylog(format!("전송 카드: {} (창 보임={has_video})", if all.is_empty() { "없음".to_string() } else { all.join(" | ") }));
                self.xfer_logged = kinds;
            }
            let Some(t) = transfers.iter().find(|t| t.finished.is_none()) else {
                self.xfer_moved = (0, Instant::now(), false);
                return;
            };
            let (done, since, logged) = self.xfer_moved;
            if t.done != done {
                if logged {
                    keylog(format!("전송이 다시 움직임({:.0}초 만에): {}", since.elapsed().as_secs_f32(), line(t)));
                }
                self.xfer_moved = (t.done, Instant::now(), false);
            } else if !logged && since.elapsed() >= Duration::from_secs(5) {
                keylog(format!("전송 진행이 5초째 그대로: {} (창 보임={has_video})", line(t)));
                self.xfer_moved.2 = true;
            }
        }

        /// 떠 있는 창들(메뉴 버튼, 안내 글, 통계)을 영상 위 제자리에 맞추고 바뀐 것만 다시 그린다.
        pub fn update_popups(&mut self, notice: &[String], transfers: &[crate::viewer_api::Transfer]) {
            let shown = unsafe { IsWindowVisible(self.top).as_bool() && !IsIconic(self.top).as_bool() };
            let v = self.video_screen_rect();
            let has_video = shown && v.right - v.left > self.px(60.0) && v.bottom - v.top > self.px(60.0);

            // 메뉴 버튼은 늘 영상 위에 떠 있다(기본 오른쪽 가장자리). 끌어서 옮길 수 있다.
            // 마우스를 올리면 옆에 '전체 화면' 버튼이 펼쳐진다(끌거나 누르는 중에는 접는다).
            self.float_open = has_video && self.float_press.is_none() && (self.force_float_open || {
                let (x, y, w, h) = self.float_view_rect();
                cursor_pos().is_some_and(|p| p.x >= x && p.x < x + w && p.y >= y && p.y < y + h)
            });
            let r = self.float_view_rect();
            let look = vec![
                format!("{}{}", self.float_hot() as u8, self.float_edge()),
                format!(
                    "{}{}{}{}",
                    self.float_open as u8,
                    self.float_fs_up() as u8,
                    self.float_fs_hot() as u8,
                    self.full.is_some() as u8
                ),
            ];
            self.set_popup(0, has_video, r, look);

            // 전체 화면에서 내려온 탭 줄.
            let bar_on = has_video && self.full.is_some() && self.reveal;
            let br = (v.left, v.top, v.right - v.left, self.full_bar_h());
            if bar_on && (!self.shapes[4].visible || self.shapes[4].rect != br) {
                self.bar_dirty = true;
            }
            self.set_popup(4, bar_on, br, Vec::new());

            if has_video && !notice.is_empty() {
                if self.notice_size.0 != notice {
                    let lh = gdi::measure_screen("가", self.fonts.normal).1 + self.px(6.0);
                    let tw = notice.iter().map(|l| gdi::measure_screen(l, self.fonts.normal).0).max().unwrap_or(0);
                    self.notice_size = (notice.to_vec(), lh, tw);
                }
                let (lh, tw) = (self.notice_size.1, self.notice_size.2);
                let w = (tw + self.px(44.0)).min(v.right - v.left - self.px(20.0));
                let h = lh * notice.len() as i32 + self.px(22.0);
                let x = (v.left + v.right) / 2 - w / 2;
                let y = v.bottom - h - self.px(28.0);
                self.set_popup(2, true, (x, y, w, h), notice.to_vec());
            } else {
                self.set_popup(2, false, (0, 0, 0, 0), Vec::new());
            }

            // 3번: 파일 전송 카드(영상 오른쪽 아래). 내용이 바뀌면 다시 그린다.
            if has_video && !transfers.is_empty() {
                let (w, h) = self.xfer_size(transfers.len());
                let (x, y) = (v.right - w - self.px(16.0), v.bottom - h - self.px(16.0));
                let r = (x.max(v.left), y.max(v.top), w, h);
                // 진행 숫자만 바뀌었으면 0.1초에 한 번만 다시 그린다(매 4ms 그리면 CPU 한 코어의 30%를 쓴다).
                let kind = |t: &crate::viewer_api::Transfer| (t.upload, t.files, t.finished, t.cancelled, t.name.clone());
                let same_kind = self.shapes[3].visible
                    && self.shapes[3].rect == r
                    && self.transfers.len() == transfers.len()
                    && self.transfers.iter().zip(transfers).all(|(a, b)| kind(a) == kind(b));
                if !same_kind || self.xfer_drawn.elapsed() >= Duration::from_millis(100) {
                    self.xfer_drawn = Instant::now();
                    let content: Vec<String> = transfers.iter().map(|t| format!("{t:?}")).collect();
                    self.transfers = transfers.to_vec();
                    self.set_popup(3, true, r, content);
                }
            } else {
                self.transfers.clear();
                self.xfer_hits.clear();
                self.set_popup(3, false, (0, 0, 0, 0), Vec::new());
            }
            if !has_video && self.tip_for.is_some() {
                self.hide_tip();
            }
            self.log_transfers(transfers, has_video);
            // 창이 숨겨지거나 다시 보이게 된 때(최소화, 되돌림)는 바로, 그 밖에는 0.25초마다 되살아난 창이 없는지 살핀다.
            if shown != self.was_shown {
                keylog(format!("원격 화면 창 {}", if shown { "다시 보임" } else { "숨겨짐(최소화)" }));
            }
            if shown != self.was_shown || self.ghost_checked.elapsed() >= Duration::from_millis(250) {
                self.ghost_checked = Instant::now();
                self.hide_revived_popups();
            }
            self.was_shown = shown;
            let redraw = std::mem::take(&mut self.popups_dirty);
            for i in 0..5 {
                if redraw || self.drawn[i] != self.shapes[i] {
                    self.draw_popup(i);
                }
            }
        }
    }

    fn tip_text(tab: &TabInfo) -> (String, String) {
        let mut sub = format!("{} x {}", tab.size.0, tab.size.1);
        if tab.primary {
            sub.push_str("  ·  주 모니터");
        }
        if tab.target.is_none() {
            sub.push_str("  ·  모니터 정보를 기다리는 중");
        }
        (tab.label.clone(), sub)
    }

    /// 저장해 둔 창 자리(화면 좌표)로 옮긴다. 창 가운데가 어느 모니터 작업 영역 안에도 없으면 false.
    pub fn restore_rect(top: HWND, r: (i32, i32, i32, i32)) -> bool {
        let (x, y, w, h) = r;
        if w < 200 || h < 150 {
            return false;
        }
        unsafe {
            let mon = windows::Win32::Graphics::Gdi::MonitorFromPoint(
                POINT { x: x + w / 2, y: y + h / 2 },
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONULL,
            );
            if mon.is_invalid() {
                return false;
            }
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(mon, &mut mi).as_bool() {
                return false;
            }
            let wa = mi.rcWork;
            let (w, h) = (w.min(wa.right - wa.left), h.min(wa.bottom - wa.top));
            let x = x.clamp(wa.left, wa.right - w);
            let y = y.clamp(wa.top, wa.bottom - h);
            SetWindowPos(top, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE).is_ok()
        }
    }

    fn offset_rect(r: RECT, dx: i32, dy: i32) -> RECT {
        rect(r.left + dx, r.top + dy, r.right + dx, r.bottom + dy)
    }

    fn cursor_pos() -> Option<POINT> {
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p).ok()? };
        Some(p)
    }

    /// 창 버튼 아이콘: 0 최소화(가로줄), 1 최대화(네모, 최대화 중이면 겹친 네모 둘), 2 닫기(X).
    fn window_icon(dc: HDC, kind: usize, cx: i32, cy: i32, s: f32, color: COLORREF, zoomed: bool) {
        let h = (5.0 * s).round() as i32;
        let width = (1.0 * s).round().max(1.0) as i32;
        match kind {
            0 => gdi::fill(dc, rect(cx - h, cy, cx + h, cy + width), color),
            1 if zoomed => {
                let g = (2.0 * s).round() as i32;
                gdi::outline(dc, rect(cx - h, cy - h + g, cx + h - g, cy + h), (2.0 * s) as i32, width, color);
                let pts = [
                    POINT { x: cx - h + g, y: cy - h + g },
                    POINT { x: cx - h + g, y: cy - h },
                    POINT { x: cx + h, y: cy - h },
                    POINT { x: cx + h, y: cy + h - g },
                    POINT { x: cx + h - g, y: cy + h - g },
                ];
                gdi::lines(dc, &pts, width, color);
            }
            1 => gdi::outline(dc, rect(cx - h, cy - h, cx + h, cy + h), (2.0 * s) as i32, width, color),
            _ => {
                gdi::lines(dc, &[POINT { x: cx - h, y: cy - h }, POINT { x: cx + h + 1, y: cy + h + 1 }], width, color);
                gdi::lines(dc, &[POINT { x: cx + h, y: cy - h }, POINT { x: cx - h - 1, y: cy + h + 1 }], width, color);
            }
        }
    }

    /// 전체 화면 버튼 아이콘: 네 모서리 꺾쇠. `exit`이면 안쪽을 향한다(전체 화면 끝내기).
    fn full_icon(dc: HDC, cx: i32, cy: i32, s: f32, color: COLORREF, exit: bool) {
        let h = (7.0 * s).round() as i32;
        let arm = (4.0 * s).round() as i32;
        let g = (2.0 * s).round() as i32;
        let width = (1.6 * s).round().max(1.0) as i32;
        for (sx, sy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
            let pts = if exit {
                // 안쪽 꼭짓점에서 바깥으로 뻗는 꺾쇠
                let (x, y) = (cx + sx * g, cy + sy * g);
                [POINT { x: x + sx * arm, y }, POINT { x, y }, POINT { x, y: y + sy * arm }]
            } else {
                let (x, y) = (cx + sx * h, cy + sy * h);
                [POINT { x: x - sx * arm, y }, POINT { x, y }, POINT { x, y: y - sy * arm }]
            };
            gdi::lines(dc, &pts, width, color);
        }
    }

    /// 세로 점 세 개(메뉴 버튼).
    fn dots_icon(dc: HDC, cx: i32, cy: i32, s: f32, color: COLORREF) {
        let r = (2.0 * s).round().max(1.0) as i32;
        let gap = (6.0 * s).round() as i32;
        for k in -1..=1 {
            let y = cy + k * gap;
            gdi::ellipse(dc, rect(cx - r, y - r, cx + r + 1, y + r + 1), color);
        }
    }
}

#[cfg(test)]
mod win_tests {
    use super::win::*;
    use windows::Win32::Foundation::WPARAM;
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

    /// 저장해 둔 창 자리로 옮기기: 모니터 안이면 그 자리, 모니터 밖(배치가 바뀜)이면 거절.
    #[test]
    fn saved_window_rect_restores_only_on_screen() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::*;
        use windows::core::w;
        unsafe {
            let h = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!(""), WS_POPUP, 0, 0, 10, 10, None, None, None, None)
                .unwrap();
            let mut wa = RECT::default();
            SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
                .unwrap();
            assert!(restore_rect(h, (wa.left + 50, wa.top + 40, 700, 500)));
            let mut r = RECT::default();
            GetWindowRect(h, &mut r).unwrap();
            assert_eq!((r.left, r.top, r.right - r.left, r.bottom - r.top), (wa.left + 50, wa.top + 40, 700, 500));
            // 모니터 밖(다른 모니터를 뗀 경우)은 거절하고 창을 옮기지 않는다.
            assert!(!restore_rect(h, (-100_000, -100_000, 700, 500)));
            GetWindowRect(h, &mut r).unwrap();
            assert_eq!((r.left, r.top), (wa.left + 50, wa.top + 40));
            // 너무 작은 값도 거절.
            assert!(!restore_rect(h, (wa.left, wa.top, 50, 50)));
            let _ = DestroyWindow(h);
        }
    }

    /// 탐색기가 보내는 것과 같은 DROPFILES 묶음을 만들어 WM_DROPFILES 처리에 넣는다.
    #[test]
    fn drop_files_become_send_files_event() {
        let names = [r"C:\시험\a.txt", r"D:\폴더 이름"];
        let mut wide: Vec<u16> = Vec::new();
        for n in names {
            wide.extend(n.encode_utf16());
            wide.push(0);
        }
        wide.push(0);
        // DROPFILES: pFiles(u32) = 20, pt(x, y), fNC(u32), fWide(u32) = 1
        let mut head = Vec::new();
        for v in [20u32, 0, 0, 0, 1] {
            head.extend(v.to_le_bytes());
        }
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, head.len() + wide.len() * 2).unwrap();
            let p = GlobalLock(h) as *mut u8;
            std::ptr::copy_nonoverlapping(head.as_ptr(), p, head.len());
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, p.add(head.len()), wide.len() * 2);
            let _ = GlobalUnlock(h);
            let _ = take_events();
            test_drop(WPARAM(h.0 as usize));
        }
        let evs = take_events();
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            Ev::Drop(paths) => {
                let got: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                assert_eq!(got, names);
            }
            _ => panic!("끌어다 놓기 사건이 아닙니다"),
        }
    }
}

/// 원격 제어 메뉴: Windows 기본 메뉴 대신 어두운 둥근 카드에 모니터/화질 칩, 켜고 끄는 스위치, 동작 버튼을 놓는다.
/// 열려 있는 동안 자체 메시지 루프를 돌고, 영상은 소유 창의 타이머(`win::begin_modal`)가 계속 돌린다.
/// 스위치와 칩은 눌러도 메뉴가 닫히지 않는다(`Pick::keep`). 바깥을 누르거나 Esc를 누르면 닫힌다.
mod menu {
    use super::gdi::{self, MemDc, rect};
    use std::cell::{Cell, RefCell};
    use std::sync::Once;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        DT_CENTER, DT_LEFT, DT_RIGHT, GetMonitorInfoW, HFONT, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture, VK_ESCAPE};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;

    pub struct Chip {
        pub id: u32,
        pub text: String,
        pub on: bool,
    }

    pub enum Row {
        /// 맨 위: 연결한 PC 이름과 연결 방식.
        Header {
            title: String,
            sub: String,
        },
        /// 묶음 이름(작은 글씨).
        Label(String),
        /// 하나만 고르는 칩들(모니터, 화질, 프레임 수).
        Chips(Vec<Chip>),
        /// 켜고 끄는 스위치. `keep`이 false면 누르면 메뉴를 닫는다(창 모양이 바뀌는 것).
        Toggle {
            id: u32,
            text: String,
            on: bool,
            enabled: bool,
            keep: bool,
        },
        /// 한 번 하는 일. 누르면 메뉴를 닫는다.
        Action {
            id: u32,
            text: String,
            key: String,
            enabled: bool,
            danger: bool,
        },
        /// 한 번 하는 일들을 두 줄 칸으로(아이콘 + 이름 + 단축키). 누르면 메뉴를 닫는다.
        Tiles(Vec<Tile>),
        Sep,
    }

    pub struct Tile {
        pub id: u32,
        pub text: String,
        pub key: String,
    }

    /// 고른 것. `keep`이면 메뉴를 닫지 않고 새 상태로 다시 그린다.
    pub struct Pick {
        pub id: u32,
        pub keep: bool,
    }

    struct Spot {
        rc: RECT,
        id: u32,
        keep: bool,
        enabled: bool,
    }

    struct St {
        rows: Vec<Row>,
        row_y: Vec<i32>,
        spots: Vec<Spot>,
        hover: Option<usize>,
        result: Option<Option<Pick>>,
        scale: f32,
        /// 보통, 작은, 굵은 글꼴(창의 것을 빌려 쓴다).
        fonts: [HFONT; 3],
        w: i32,
        /// 내용 전체 높이, 카드가 보이는 높이(화면에 다 안 들어가면 휠로 내린다), 내린 만큼.
        h: i32,
        view_h: i32,
        max_h: i32,
        scroll: i32,
        img: Option<MemDc>,
        /// 옆에서 미끄러져 나오는 움직임: 시작 시각과 마지막 자리(창 x, y, 너비, 높이).
        slide: Option<(std::time::Instant, (i32, i32, i32, i32))>,
        /// 원격 화면 왼쪽에 붙은 메뉴(왼쪽에서 미끄러져 나온다).
        left: bool,
    }

    thread_local! {
        static ST: RefCell<Option<St>> = const { RefCell::new(None) };
        static OPEN: Cell<Option<HWND>> = const { Cell::new(None) };
        static CANCEL: Cell<bool> = const { Cell::new(false) };
    }

    const CLASS: windows::core::PCWSTR = w!("SkylaneViewerMenu");
    const CARD: COLORREF = gdi::rgb(22, 23, 28);
    const WELL: COLORREF = gdi::rgb(33, 35, 42);
    const WELL_HOVER: COLORREF = gdi::rgb(44, 47, 57);
    const WHITE: COLORREF = gdi::rgb(255, 255, 255);
    const LABEL: COLORREF = gdi::rgb(122, 128, 140);
    const ICON: COLORREF = gdi::rgb(176, 182, 194);
    const DANGER: COLORREF = gdi::rgb(255, 107, 107);
    const GOOD: COLORREF = gdi::rgb(52, 211, 120);

    /// 카드 바깥 그림자 자리(이만큼 창이 카드보다 크다).
    fn margin(scale: f32) -> i32 {
        px(scale, 18.0)
    }

    fn px(scale: f32, v: f32) -> i32 {
        (v * scale).round() as i32
    }

    fn icon_for(id: u32) -> &'static str {
        use super::ids;
        match id {
            ids::SOUND => "sound",
            ids::CLIP => "clip",
            ids::TABS => "tabs",
            ids::STATS | ids::STATS2 => "stats",
            ids::FULL => "full",
            ids::SAS => "keys",
            ids::SEND => "send",
            ids::FETCH => "clip",
            ids::PICK => "fetch",
            ids::OPEN => "folder",
            ids::QUIT => "power",
            _ => "",
        }
    }

    fn layout(st: &mut St) {
        let p = |v: f32| px(st.scale, v);
        let (w, pad) = (p(340.0), p(12.0));
        let mut y = pad;
        st.spots.clear();
        st.row_y.clear();
        for row in &st.rows {
            st.row_y.push(y);
            match row {
                Row::Header { .. } => y += p(62.0),
                Row::Label(_) => y += p(26.0),
                Row::Chips(chips) => {
                    // 칸을 고르게 나눈 한 덩어리(세그먼트) 안에 칩을 놓는다.
                    let (inset, gap) = (p(3.0), p(2.0));
                    let (x0, x1) = (pad + inset, w - pad - inset);
                    let n = chips.len().max(1) as i32;
                    let cw = (x1 - x0 - gap * (n - 1)) / n;
                    for (k, c) in chips.iter().enumerate() {
                        let x = x0 + k as i32 * (cw + gap);
                        let r = if k as i32 == n - 1 { x1 } else { x + cw };
                        st.spots.push(Spot {
                            rc: rect(x, y + inset, r, y + p(36.0) - inset),
                            id: c.id,
                            keep: true,
                            enabled: true,
                        });
                    }
                    y += p(42.0);
                }
                Row::Toggle { id, enabled, keep, .. } => {
                    st.spots.push(Spot { rc: rect(pad, y, w - pad, y + p(38.0)), id: *id, keep: *keep, enabled: *enabled });
                    y += p(38.0);
                }
                Row::Action { id, enabled, danger, .. } => {
                    if *danger {
                        st.spots.push(Spot {
                            rc: rect(pad, y + p(2.0), w - pad, y + p(42.0)),
                            id: *id,
                            keep: false,
                            enabled: *enabled,
                        });
                        y += p(44.0);
                    } else {
                        st.spots.push(Spot { rc: rect(pad, y, w - pad, y + p(38.0)), id: *id, keep: false, enabled: *enabled });
                        y += p(38.0);
                    }
                }
                Row::Tiles(tiles) => {
                    let gap = p(8.0);
                    let tw = (w - pad * 2 - gap) / 2;
                    let th = p(62.0);
                    for (k, t) in tiles.iter().enumerate() {
                        let (col, line) = ((k % 2) as i32, (k / 2) as i32);
                        let x = pad + col * (tw + gap);
                        let ty = y + p(2.0) + line * (th + gap);
                        let r = if col == 1 { w - pad } else { x + tw };
                        st.spots.push(Spot { rc: rect(x, ty, r, ty + th), id: t.id, keep: false, enabled: true });
                    }
                    let lines = tiles.len().div_ceil(2) as i32;
                    y += p(4.0) + lines * th + (lines - 1).max(0) * gap;
                }
                Row::Sep => y += p(15.0),
            }
        }
        st.w = w;
        st.h = y + pad;
        st.view_h = st.h.min(st.max_h.max(p(200.0)));
        st.scroll = st.scroll.clamp(0, (st.h - st.view_h).max(0));
    }

    /// 켜고 끄는 스위치(가로 36, 세로 20 기준).
    fn switch(dc: windows::Win32::Graphics::Gdi::HDC, rc: RECT, on: bool, enabled: bool, s: f32) {
        let p = |v: f32| px(s, v);
        let (tw, th) = (p(36.0), p(20.0));
        let (tx, ty) = (rc.right - p(12.0) - tw, (rc.top + rc.bottom) / 2 - th / 2);
        let lit = on && enabled;
        let track = rect(tx, ty, tx + tw, ty + th);
        if lit {
            gdi::round(dc, track, th, gdi::ACCENT, None);
        } else {
            gdi::round_a(dc, track, th, WHITE, if enabled { 0.16 } else { 0.08 });
        }
        let d = th - p(4.0);
        let kx = if on { tx + tw - p(2.0) - d } else { tx + p(2.0) };
        let knob = rect(kx, ty + p(2.0), kx + d, ty + p(2.0) + d);
        gdi::ellipse_a(dc, rect(knob.left, knob.top + 1, knob.right, knob.bottom + 1), gdi::rgb(0, 0, 0), 0.25);
        gdi::ellipse_a(dc, knob, WHITE, if enabled { 1.0 } else { 0.5 });
    }

    /// 단축키를 작은 키보드 단추 모양으로 오른쪽에 쓴다.
    fn key_cap(dc: windows::Win32::Graphics::Gdi::HDC, key: &str, right: i32, cy: i32, font: HFONT, s: f32) {
        if key.is_empty() {
            return;
        }
        let p = |v: f32| px(s, v);
        let tw = gdi::measure_screen(key, font).0;
        let (w, h) = (tw + p(12.0), p(20.0));
        let r = rect(right - w, cy - h / 2, right, cy + h / 2);
        gdi::round_a(dc, r, p(10.0), WHITE, 0.06);
        gdi::stroke_round(dc, r, p(10.0), 1.0, WHITE, 0.10);
        gdi::text(dc, key, r, font, LABEL, DT_CENTER);
    }

    fn draw(st: &St) -> MemDc {
        let p = |v: f32| px(st.scale, v);
        let s = st.scale;
        let mg = margin(s);
        let (w, pad) = (st.w, p(12.0));
        let h = st.view_h;
        let [normal, small, bold] = st.fonts;
        let m = MemDc::new(w + mg * 2, h + mg * 2);
        let dc = m.dc;
        // 카드: 부드러운 그림자, 살짝 비치는 어두운 바탕, 아주 옅은 테두리.
        let card = rect(mg, mg, mg + w, mg + h);
        let radius = p(32.0);
        gdi::shadow(dc, card, radius, mg);
        gdi::round_a(dc, card, radius, CARD, 0.97);
        gdi::stroke_round(dc, card, radius, 1.0, WHITE, 0.09);
        // 다 안 들어가면 오른쪽에 얇은 막대로 어디쯤인지 보인다.
        if st.h > h {
            let track = h - p(24.0);
            let bar_h = (track * h / st.h).max(p(24.0));
            let y0 = mg + p(12.0) + (track - bar_h) * st.scroll / (st.h - h).max(1);
            gdi::round_a(dc, rect(mg + w - p(6.0), y0, mg + w - p(3.0), y0 + bar_h), p(4.0), WHITE, 0.25);
        }
        gdi::push_clip(dc, rect(mg + 1, mg + p(4.0), mg + w - 1, mg + h - p(4.0)));
        m.set_offset(mg, mg - st.scroll);
        let mut k = 0;
        for (row, &y) in st.rows.iter().zip(&st.row_y) {
            match row {
                Row::Header { title, sub } => {
                    // 둥근 파란 배지 안에 모니터 아이콘, 오른쪽에 PC 이름과 연결 상태(초록 점).
                    let d = p(38.0);
                    let (bx, by) = (pad + p(4.0), y + p(8.0));
                    gdi::ellipse(dc, rect(bx, by, bx + d, by + d), gdi::ACCENT);
                    gdi::icon(dc, "monitor", bx + d / 2, by + d / 2, p(18.0), WHITE);
                    let x = bx + d + p(12.0);
                    gdi::text(dc, title, rect(x, y + p(7.0), w - pad, y + p(29.0)), bold, gdi::TEXT, DT_LEFT);
                    let dot = p(7.0);
                    let cy = y + p(38.0);
                    gdi::ellipse(dc, rect(x, cy - dot / 2, x + dot, cy - dot / 2 + dot), GOOD);
                    gdi::text(dc, sub, rect(x + dot + p(7.0), y + p(29.0), w - pad, y + p(47.0)), small, gdi::TEXT_DIM, DT_LEFT);
                }
                Row::Label(t) => gdi::text(dc, t, rect(pad + p(4.0), y + p(8.0), w - pad, y + p(26.0)), small, LABEL, DT_LEFT),
                Row::Chips(chips) => {
                    if let (Some(first), Some(last)) = (st.spots.get(k), st.spots.get(k + chips.len().max(1) - 1)) {
                        let well = rect(pad, first.rc.top - p(3.0), w - pad, last.rc.bottom + p(3.0));
                        let _ = first;
                        gdi::round(dc, well, p(24.0), WELL, None);
                    }
                    for c in chips {
                        let rc = st.spots[k].rc;
                        let hot = st.hover == Some(k);
                        k += 1;
                        if c.on {
                            gdi::round(dc, rc, p(18.0), gdi::ACCENT, None);
                        } else if hot {
                            gdi::round(dc, rc, p(18.0), WELL_HOVER, None);
                        }
                        let inner = rect(rc.left + p(6.0), rc.top, rc.right - p(6.0), rc.bottom);
                        let fg = if c.on {
                            WHITE
                        } else if hot {
                            gdi::TEXT
                        } else {
                            gdi::rgb(190, 195, 204)
                        };
                        gdi::text(dc, &c.text, inner, if c.on { bold } else { small }, fg, DT_CENTER);
                    }
                }
                Row::Toggle { id, text, on, enabled, .. } => {
                    let rc = st.spots[k].rc;
                    let hot = st.hover == Some(k) && *enabled;
                    k += 1;
                    if hot {
                        gdi::round_a(dc, rc, p(20.0), WHITE, 0.06);
                    }
                    let cy = (rc.top + rc.bottom) / 2;
                    let lit = *on && *enabled;
                    let ic = if !enabled {
                        gdi::MENU_OFF
                    } else if lit {
                        gdi::ACCENT
                    } else {
                        ICON
                    };
                    let name = if *id == super::ids::SOUND && !on { "sound_off" } else { icon_for(*id) };
                    gdi::icon(dc, name, rc.left + p(20.0), cy, p(16.0), ic);
                    let color = if *enabled { gdi::TEXT } else { gdi::MENU_OFF };
                    gdi::text(dc, text, rect(rc.left + p(40.0), rc.top, rc.right - p(60.0), rc.bottom), normal, color, DT_LEFT);
                    switch(dc, rc, *on, *enabled, s);
                }
                Row::Action { id, text, key, enabled, danger } => {
                    let rc = st.spots[k].rc;
                    let hot = st.hover == Some(k) && *enabled;
                    k += 1;
                    let cy = (rc.top + rc.bottom) / 2;
                    if *danger {
                        // 빨간 기운이 도는 넓은 버튼.
                        gdi::round_a(dc, rc, p(24.0), DANGER, if hot { 0.24 } else { 0.13 });
                        let tw = gdi::measure_screen(text, bold).0;
                        let iw = p(16.0);
                        let x = (rc.left + rc.right) / 2 - (tw + iw + p(8.0)) / 2;
                        gdi::icon(dc, icon_for(*id), x + iw / 2, cy, iw, DANGER);
                        gdi::text(dc, text, rect(x + iw + p(8.0), rc.top, rc.right, rc.bottom), bold, DANGER, DT_LEFT);
                        continue;
                    }
                    if hot {
                        gdi::round_a(dc, rc, p(20.0), WHITE, 0.06);
                    }
                    let color = if *enabled { gdi::TEXT } else { gdi::MENU_OFF };
                    gdi::icon(dc, icon_for(*id), rc.left + p(20.0), cy, p(16.0), if *enabled { ICON } else { gdi::MENU_OFF });
                    gdi::text(dc, text, rect(rc.left + p(40.0), rc.top, rc.right - p(10.0), rc.bottom), normal, color, DT_LEFT);
                    key_cap(dc, key, rc.right - p(10.0), cy, small, s);
                }
                Row::Tiles(tiles) => {
                    for t in tiles {
                        let rc = st.spots[k].rc;
                        let hot = st.hover == Some(k);
                        k += 1;
                        gdi::round(dc, rc, p(24.0), if hot { WELL_HOVER } else { WELL }, None);
                        let isz = p(18.0);
                        let (ix, iy) = (rc.left + p(12.0) + isz / 2, rc.top + p(12.0) + isz / 2);
                        gdi::icon(dc, icon_for(t.id), ix, iy, isz, if hot { gdi::ACCENT } else { ICON });
                        if !t.key.is_empty() {
                            gdi::text(
                                dc,
                                &t.key,
                                rect(ix + isz, rc.top + p(6.0), rc.right - p(10.0), rc.top + p(30.0)),
                                small,
                                LABEL,
                                DT_RIGHT,
                            );
                        }
                        gdi::text(
                            dc,
                            &t.text,
                            rect(rc.left + p(12.0), rc.bottom - p(30.0), rc.right - p(8.0), rc.bottom - p(8.0)),
                            normal,
                            gdi::TEXT,
                            DT_LEFT,
                        );
                    }
                }
                Row::Sep => {
                    let yy = y + p(7.0);
                    gdi::round_a(dc, rect(pad + p(4.0), yy, w - pad - p(4.0), yy + 1), 0, WHITE, 0.07);
                }
            }
        }
        m.set_offset(0, 0);
        gdi::pop_clip(dc);
        m.dump("menu");
        m
    }

    fn finish(r: Option<Pick>) {
        ST.with(|s| {
            if let Ok(mut s) = s.try_borrow_mut() {
                if let Some(st) = s.as_mut() {
                    if st.result.is_none() {
                        st.result = Some(r);
                    }
                }
            }
        });
    }

    /// 카드 안 좌표(내리기 전)의 항목. 보이는 높이 밖은 없다.
    fn spot_at(st: &St, x: i32, y: i32) -> Option<usize> {
        if y < 0 || y >= st.view_h {
            return None;
        }
        let y = y + st.scroll;
        st.spots.iter().position(|s| s.enabled && x >= s.rc.left && x < s.rc.right && y >= s.rc.top && y < s.rc.bottom)
    }

    fn lo(v: isize) -> i32 {
        (v & 0xFFFF) as u16 as i16 as i32
    }
    fn hi(v: isize) -> i32 {
        ((v >> 16) & 0xFFFF) as u16 as i16 as i32
    }

    unsafe extern "system" fn menu_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            match msg {
                WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
                WM_MOUSEMOVE => {
                    let changed = ST.with(|s| {
                        let Ok(mut s) = s.try_borrow_mut() else { return false };
                        let Some(st) = s.as_mut() else { return false };
                        let mg = margin(st.scale);
                        let hover = spot_at(st, lo(lp.0) - mg, hi(lp.0) - mg);
                        if hover == st.hover {
                            return false;
                        }
                        st.hover = hover;
                        st.img = Some(draw(st));
                        true
                    });
                    if changed {
                        show(hwnd);
                    }
                    LRESULT(0)
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                    // 메뉴 바깥을 누르면 닫는다(마우스를 붙잡고 있어서 바깥 누름도 여기로 온다).
                    let (x, y) = (lo(lp.0), hi(lp.0));
                    let outside = ST.with(|s| {
                        s.borrow().as_ref().is_none_or(|st| {
                            let mg = margin(st.scale);
                            let (x, y) = (x - mg, y - mg);
                            x < 0 || y < 0 || x >= st.w || y >= st.view_h
                        })
                    });
                    if outside {
                        finish(None);
                    }
                    LRESULT(0)
                }
                WM_LBUTTONUP => {
                    let pick = ST.with(|s| {
                        let s = s.borrow();
                        let st = s.as_ref()?;
                        let mg = margin(st.scale);
                        let i = spot_at(st, lo(lp.0) - mg, hi(lp.0) - mg)?;
                        Some(Pick { id: st.spots[i].id, keep: st.spots[i].keep })
                    });
                    if let Some(p) = pick {
                        finish(Some(p));
                    }
                    LRESULT(0)
                }
                WM_CAPTURECHANGED => {
                    // 다른 창이 마우스를 가져갔다(Alt+Tab 등).
                    if lp.0 != hwnd.0 as isize && OPEN.get() == Some(hwnd) {
                        finish(None);
                    }
                    LRESULT(0)
                }
                WM_TIMER if wp.0 == SLIDE_TIMER => {
                    slide_step(hwnd);
                    LRESULT(0)
                }
                WM_ERASEBKGND => LRESULT(1),
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
    }

    const SLIDE_TIMER: usize = 0x51DE;
    const SLIDE_MS: f32 = 170.0;

    /// 옆에서 미끄러져 나오는 움직임 한 걸음(끝나면 타이머를 끈다).
    fn slide_step(hwnd: HWND) {
        let step = ST.with(|s| {
            let s = s.borrow();
            let st = s.as_ref()?;
            let (t0, (x, y, w, h)) = st.slide?;
            let k = (t0.elapsed().as_secs_f32() * 1000.0 / SLIDE_MS).min(1.0);
            let ease = 1.0 - (1.0 - k).powi(3);
            let dist = px(st.scale, 36.0) as f32 * if st.left { -1.0 } else { 1.0 };
            Some((x + ((1.0 - ease) * dist).round() as i32, y, w, h, k >= 1.0))
        });
        let Some((x, y, w, h, done)) = step else {
            unsafe {
                let _ = KillTimer(Some(hwnd), SLIDE_TIMER);
            }
            return;
        };
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOP), x, y, w, h, SWP_NOACTIVATE);
            if done {
                let _ = KillTimer(Some(hwnd), SLIDE_TIMER);
                ST.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.slide = None;
                    }
                });
            }
        }
    }

    /// 그려 둔 메뉴 그림을 창에 올린다(투명도 그대로).
    fn show(hwnd: HWND) {
        ST.with(|s| {
            if let Ok(s) = s.try_borrow() {
                if let Some(img) = s.as_ref().and_then(|st| st.img.as_ref()) {
                    img.present(hwnd, None);
                }
            }
        });
    }

    fn register() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| unsafe {
            let Ok(hinst) = GetModuleHandleW(None) else { return };
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(menu_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        });
    }

    pub struct Panel {
        hwnd: HWND,
        owner: HWND,
        /// 메뉴 오른쪽 위를 맞출 화면 좌표.
        anchor: (i32, i32),
        left: bool,
        /// 떠 있는 메뉴 버튼 자리(왼쪽, 위, 오른쪽, 아래). 메뉴가 이 버튼을 덮지 않게 비킨다.
        avoid: Option<(i32, i32, i32, i32)>,
        /// 열 때 앞에 있던 창. 다른 창이 앞으로 오면(Alt+Tab) 닫는다.
        fg: HWND,
    }

    /// 메뉴 카드(왼쪽 `x`, 위 `y`, 크기 `w`x`h`)가 `avoid`(왼쪽, 위, 오른쪽, 아래)를 덮으면 버튼 옆으로 비킨 왼쪽 x를 돌려준다.
    /// 오른쪽에 붙은 메뉴(`left`가 false)는 버튼 왼쪽으로, 왼쪽에 붙은 메뉴는 버튼 오른쪽으로 간다.
    pub fn dodge(x: i32, y: i32, w: i32, h: i32, left: bool, avoid: Option<(i32, i32, i32, i32)>, gap: i32) -> i32 {
        match avoid {
            Some((al, at, ar, ab)) if x < ar && x + w > al && y < ab && y + h > at => if left { ar + gap } else { al - w - gap },
            _ => x,
        }
    }

    impl Panel {
        /// 원격 화면 오른쪽에 붙는 옆 메뉴를 연다. (x, y)는 메뉴 오른쪽 위, `max_h`는 넘으면 휠로 내리는 높이.
        pub fn open(
            owner: HWND,
            rows: Vec<Row>,
            x: i32,
            y: i32,
            left: bool,
            avoid: Option<(i32, i32, i32, i32)>,
            max_h: i32,
            scale: f32,
            fonts: [HFONT; 3],
        ) -> Option<Panel> {
            register();
            let quiet = super::DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed);
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(None).ok()?;
                let ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
                // 투명도를 그림마다 주는 창(UpdateLayeredWindow): 둥근 모서리와 그림자를 직접 그린다.
                CreateWindowExW(ex, CLASS, w!(""), WS_POPUP, 0, 0, 1, 1, Some(owner), None, Some(hinst.into()), None).ok()?
            };
            unsafe {
                if !quiet {
                    let _ = SetForegroundWindow(owner);
                }
            }
            let mut st = St {
                rows,
                row_y: Vec::new(),
                spots: Vec::new(),
                hover: None,
                result: None,
                scale,
                fonts,
                w: 0,
                h: 0,
                view_h: 0,
                max_h,
                scroll: 0,
                img: None,
                slide: None,
                left,
            };
            layout(&mut st);
            st.img = Some(draw(&st));
            ST.with(|s| *s.borrow_mut() = Some(st));
            OPEN.set(Some(hwnd));
            CANCEL.set(false);
            let fg = unsafe { GetForegroundWindow() };
            let panel = Panel { hwnd, owner, anchor: (x, y), left, avoid, fg };
            panel.place(true);
            // 옆에서 미끄러져 나온다(시험 모드에서는 바로 제자리).
            if !quiet {
                let mut r = RECT::default();
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut r);
                }
                ST.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.slide = Some((std::time::Instant::now(), (r.left, r.top, r.right - r.left, r.bottom - r.top)));
                    }
                });
                slide_step(hwnd);
                unsafe {
                    SetTimer(Some(hwnd), SLIDE_TIMER, 8, None);
                }
            }
            Some(panel)
        }

        fn place(&self, visible: bool) {
            let (w, h, mg) = ST.with(|s| s.borrow().as_ref().map(|st| (st.w, st.view_h, margin(st.scale))).unwrap_or((1, 1, 0)));
            let (mut x, mut y) = (if self.left { self.anchor.0 } else { self.anchor.0 - w }, self.anchor.1);
            // 떠 있는 메뉴 버튼을 덮으면 버튼을 누를 때 그 밑의 메뉴 항목(전체 화면 등)이 눌린다. 버튼 옆으로 비킨다.
            x = dodge(x, y, w, h, self.left, self.avoid, px(ST.with(|s| s.borrow().as_ref().map_or(1.0, |st| st.scale)), 8.0));
            if !super::DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed) {
                unsafe {
                    let mon = MonitorFromPoint(POINT { x: self.anchor.0, y: self.anchor.1 }, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                    if GetMonitorInfoW(mon, &mut mi).as_bool() {
                        let r = mi.rcWork;
                        x = x.min(r.right - w - 4).max(r.left + 4);
                        y = y.min(r.bottom - h - 4).max(r.top + 4);
                    }
                }
            }
            let mut flags = SWP_NOACTIVATE;
            if visible {
                flags |= SWP_SHOWWINDOW;
            }
            // 그림자 자리만큼 창을 키운다(카드는 그 안쪽).
            show(self.hwnd);
            unsafe {
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOP), x - mg, y - mg, w + mg * 2, h + mg * 2, flags);
            }
            show(self.hwnd);
        }

        /// 상태가 바뀐 항목으로 다시 그린다(스위치, 칩을 누른 뒤).
        pub fn update(&mut self, rows: Vec<Row>) {
            ST.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.rows = rows;
                    layout(st);
                    st.img = Some(draw(st));
                }
            });
            self.place(false);
        }

        /// 무엇을 고를 때까지 기다린다. 닫히면 None.
        pub fn run(&mut self) -> Option<Pick> {
            ST.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.result = None;
                }
            });
            let quiet = super::DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed);
            unsafe {
                SetCapture(self.hwnd);
            }
            let out = loop {
                if CANCEL.get() {
                    break None;
                }
                if let Some(r) = ST.with(|s| s.borrow_mut().as_mut().and_then(|st| st.result.take())) {
                    break r;
                }
                if !quiet && unsafe { GetForegroundWindow() } != self.fg {
                    break None;
                }
                let mut msg = MSG::default();
                let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if got.0 <= 0 {
                    if got.0 == 0 {
                        unsafe { PostQuitMessage(msg.wParam.0 as i32) };
                    }
                    break None;
                }
                match msg.message {
                    WM_MOUSEWHEEL => {
                        // 휠: 메뉴가 화면보다 길면 내린다.
                        let delta = ((msg.wParam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                        let changed = ST.with(|s| {
                            let mut s = s.borrow_mut();
                            let Some(st) = s.as_mut() else { return false };
                            let max = (st.h - st.view_h).max(0);
                            let next = (st.scroll - delta * px(st.scale, 56.0) / 120).clamp(0, max);
                            if next == st.scroll {
                                return false;
                            }
                            st.scroll = next;
                            st.hover = None;
                            st.img = Some(draw(st));
                            true
                        });
                        if changed {
                            show(self.hwnd);
                        }
                        continue;
                    }
                    WM_KEYDOWN | WM_SYSKEYDOWN => {
                        if msg.wParam.0 == VK_ESCAPE.0 as usize {
                            break None;
                        }
                        continue;
                    }
                    WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR => continue,
                    _ => {}
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            };
            unsafe {
                if GetCapture() == self.hwnd {
                    let _ = ReleaseCapture();
                }
            }
            out
        }
    }

    impl Drop for Panel {
        fn drop(&mut self) {
            OPEN.set(None);
            unsafe {
                let _ = DestroyWindow(self.hwnd);
                // 메뉴를 닫은 뒤 원격 화면 창이 다시 키보드를 받게 한다.
                if !super::DEMO_QUIET.load(std::sync::atomic::Ordering::Relaxed) && GetForegroundWindow() == self.fg {
                    let _ = SetForegroundWindow(self.owner);
                }
            }
            ST.with(|s| *s.borrow_mut() = None);
        }
    }

    /// 열린 메뉴를 닫는다(연결이 끊겼을 때, 시험 조작).
    pub fn cancel() {
        CANCEL.set(true);
        if let Some(h) = OPEN.get() {
            unsafe {
                let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::logic::*;
    use super::*;

    fn mon(index: u8, x: i32, y: i32, w: i32, h: i32) -> MonInfo {
        MonInfo { index, name: format!("M{index}"), x, y, w, h, primary: index == 0 }
    }

    #[test]
    fn maps_window_point_to_image_with_letterbox() {
        // 창 1000x1000 안에 16:9 그림: 가로를 꽉 채우고 위아래에 여백이 생긴다(그림 높이 562, 위 여백 219).
        let m = |x, y| map_to_image(x, y, 1000, 1000, 1920, 1080).unwrap();
        assert_eq!(m(0, 219), ((0, 0), true));
        assert_eq!(m(999, 219 + 561), ((65535, 65535), true));
        assert_eq!(m(500, 100), ((32800, 0), false), "위 여백은 그림 밖이고 위쪽 가장자리로 붙는다");
        assert!(!m(500, 219 + 562).1);
        // 창 2000x500: 세로를 꽉 채우고 좌우에 여백(그림 너비 888, 왼쪽 여백 556).
        let m = |x, y| map_to_image(x, y, 2000, 500, 1920, 1080).unwrap();
        assert_eq!(m(556, 0), ((0, 0), true));
        assert_eq!(m(556 + 887, 499), ((65535, 65535), true));
        assert!(!m(555, 250).1 && !m(556 + 888, 250).1);
        assert!(map_to_image(0, 0, 0, 0, 1920, 1080).is_none());
        // 영상 크기가 바뀌면(1920x1080 -> 3840x1080) 같은 창에서 여백이 달라진다.
        assert_eq!(letterbox(3840, 1080, 1000, 1000), Some((0, 359, 1000, 281)));
    }

    #[test]
    fn tab_list_and_layout() {
        let one = tab_list(&[], (1280, 720));
        assert_eq!(one.len(), 1);
        assert_eq!((one[0].target, one[0].size), (None, (1280, 720)));
        let ms = [mon(0, 0, 0, 1920, 1080), mon(1, 1920, 0, 1920, 1080)];
        let tabs = tab_list(&ms, (1920, 1080));
        assert_eq!(tabs.len(), 3);
        assert!(tabs[0].all && tabs[0].target == Some(Target::All) && tabs[0].size == (3840, 1080));
        assert_eq!(tabs[2].target, Some(Target::Monitor(1)));
        assert_eq!(tab_list(&ms[..1], (1920, 1080)).len(), 1, "모니터 하나면 '모든 모니터' 탭이 없다");

        // 넉넉하면 바라는 너비 그대로.
        assert_eq!(layout_tabs(&[40, 100, 120], 6, 1000, 2, 30), vec![(6, 46), (48, 148), (150, 270)]);
        // 모자라면 넓은 탭부터 같은 너비로 줄인다: 쓸 곳 200 - 사이 4 = 196, 40은 그대로, 나머지 둘이 78씩.
        let r = layout_tabs(&[40, 100, 120], 0, 200, 2, 30);
        assert_eq!(r, vec![(0, 40), (42, 120), (122, 200)]);
        // 아주 좁으면 최소 너비를 지킨다(넘쳐도 된다).
        let r = layout_tabs(&[100, 100], 0, 20, 0, 30);
        assert_eq!(r, vec![(0, 30), (30, 60)]);
        assert!(layout_tabs(&[], 0, 100, 2, 30).is_empty());
    }

    /// 원격 바탕화면(Win+D)과 원격 창 전환(Alt+Tab)이 원격으로 가는 키 순서.
    #[test]
    fn remote_macro_keys() {
        let (mut p, key) = (InputPoller::new(true), |vk: u8, d: bool| InputEvent::Key { vk, down: d, ext: false });
        // Win+Alt+D를 누른 상태: Win은 가로채 눌려 있고 Alt도 보냈다. 원격에는 Win+D만 가야 한다.
        p.grabbed[0x5B] = true;
        p.keys[0xA4] = true;
        assert_eq!(p.macro_events(0), vec![key(0xA4, false), key(0x44, true), key(0x44, false)]);
        // Win을 안 누른 채 불렀다면(전체 화면이 아닌 경우 등) 직접 눌렀다 뗀다.
        let mut p = InputPoller::new(true);
        assert_eq!(p.macro_events(0), vec![key(0x5B, true), key(0x44, true), key(0x44, false), key(0x5B, false)]);
        // Alt+Shift+Tab을 누른 상태: 원격에는 Shift를 떼고 Alt+Tab만 간다(Alt는 사용자가 누르고 있으니 그대로).
        p.keys[0xA4] = true;
        p.keys[0xA0] = true;
        assert_eq!(p.macro_events(1), vec![key(0xA0, false), key(0x09, true), key(0x09, false)]);
        // Win+Alt+S를 누른 상태: Win은 가로채 눌려 있고 Alt도 보냈다. 원격에는 Win+Shift+S만 가야 한다(Shift는 우리가 눌렀다 뗀다).
        let mut p = InputPoller::new(true);
        p.grabbed[0x5B] = true;
        p.keys[0xA4] = true;
        assert_eq!(p.macro_events(2), vec![key(0xA4, false), key(0xA0, true), key(0x53, true), key(0x53, false), key(0xA0, false)]);
        // Alt가 원격에 없으면 눌러서 Tab을 누르고 뗀다.
        let mut p = InputPoller::new(true);
        p.keys[0xA2] = true;
        assert_eq!(p.macro_events(1), vec![key(0xA2, false), key(0xA4, true), key(0x09, true), key(0x09, false), key(0xA4, false)]);
    }

    /// 원격 한/영 전환 판단: 기본은 한/영 키 하나(한/영을 그대로 원격으로). Ctrl+한/영 같은 조합으로 정하면 그 조합만 원격,
    /// 한/영 혼자는 이 PC. 없으면 늘 이 PC.
    #[test]
    fn ime_route_follows_setting() {
        use crate::hotkey::{Hotkey, pack_state};
        // 기본값은 한/영 키 하나다.
        assert_eq!(Hotkeys::default().get(KeyAction::RemoteIme).unwrap().pack(), crate::hotkey::ime_alone_pack());
        let ctrl_ime = Hotkey::new(true, false, false, 0x15).pack();
        assert_eq!(ctrl_ime, pack_state(0x15, true, false, false, false));
        let st = |vk: u8, ctrl: bool, shift: bool| pack_state(vk, ctrl, false, shift, false);
        assert_eq!(ime_route(st(0x15, true, false), ctrl_ime), ImeRoute::Toggle);
        assert_eq!(ime_route(st(0x15, false, false), ctrl_ime), ImeRoute::Local, "한/영 혼자는 이 PC");
        assert_eq!(ime_route(st(0x15, true, true), ctrl_ime), ImeRoute::Local, "수식 키가 더 눌리면 다른 조합");
        assert_eq!(ime_route(st(0x19, false, false), ctrl_ime), ImeRoute::Pass, "한자는 그대로");
        assert_eq!(ime_route(st(0x41, true, false), ctrl_ime), ImeRoute::Pass);
        // 기본(한/영 하나): 한/영은 원래대로(훅이 그대로 원격에 보낸다).
        let alone = Hotkey::new(false, false, false, 0x15).pack();
        assert_eq!(ime_route(st(0x15, false, false), alone), ImeRoute::Pass);
        assert_eq!(ime_route(st(0x15, true, false), alone), ImeRoute::Pass);
        // 없음: 한/영은 늘 이 PC.
        assert_eq!(ime_route(st(0x15, true, false), 0), ImeRoute::Local);
        assert_eq!(ime_route(st(0x41, false, false), 0), ImeRoute::Pass);
        // 다른 조합(Ctrl+Shift+Space)으로 정하면 그 조합이 원격 전환, 한/영은 이 PC.
        let space = pack_state(0x20, true, false, true, false);
        assert_eq!(ime_route(space, space), ImeRoute::Toggle);
        assert_eq!(ime_route(st(0x15, true, false), space), ImeRoute::Local);
    }

    /// 원격 한/영 전환은 원격에 눌린 수식 키를 먼저 떼고 한/영만 눌렀다 뗄다(확장 표시는 한/영에만).
    #[test]
    fn ime_toggle_releases_remote_ctrl_first() {
        let key = |vk: u8, d: bool, ext: bool| InputEvent::Key { vk, down: d, ext };
        let mut p = InputPoller::new(true);
        // 창 모드: Ctrl을 원격에 눌렀다고 보냈다.
        p.keys[0xA2] = true;
        assert_eq!(p.ime_toggle_events(true), vec![key(0xA2, false, false), key(0x15, true, true), key(0x15, false, true)]);
        // 전체 화면: Ctrl은 훅이 가로채 눌린 채(`grabbed`), Shift도 눌려 있다.
        let mut p = InputPoller::new(true);
        p.grabbed[0xA3] = true;
        p.keys[0xA0] = true;
        assert_eq!(p.ime_toggle_events(false), vec![key(0xA0, false, false), key(0xA3, false, false), key(0x15, true, false), key(0x15, false, false)]);
        // 누른 수식 키가 없으면 한/영만.
        let p = InputPoller::new(true);
        assert_eq!(p.ime_toggle_events(false), vec![key(0x15, true, false), key(0x15, false, false)]);
        // 뗄 뒤에도 눌림 추적은 그대로다(사용자가 Ctrl을 뗄 때 떼기가 간다, release_all도 그대로).
        let mut p = InputPoller::new(true);
        p.keys[0xA2] = true;
        let _ = p.ime_toggle_events(false);
        assert!(p.keys[0xA2]);
        // 한/영 키 하나(기본)로 보낼 때 먼저 뗄 수식 키: 보낸 것과 가로챈 것 모두, 없으면 비어 있다.
        let mut p = InputPoller::new(true);
        assert_eq!(p.modifier_ups(), vec![]);
        p.keys[0xA2] = true;
        p.grabbed[0x5B] = true;
        assert_eq!(p.modifier_ups(), vec![key(0xA2, false, false), key(0x5B, false, false)]);
    }

    /// 한/영 키의 떼는 사건이 오지 않아도(떼는 신호를 내지 않는 키보드, 또는 훅이 놓침) 다음 누름이 다시 원격으로 간다.
    /// 전에는 눌린 채로 남아 한/영이 한 번만 바뀌고 그 뒤로는 막히기만 했다.
    #[test]
    fn ime_press_survives_missing_key_up() {
        use super::logic::{IME_HELD_STALE_MS, ime_press_is_new};
        // 처음 누름.
        assert!(ime_press_is_new(false, false, 0));
        assert!(ime_press_is_new(false, true, 10));
        // 떼는 사건을 한 번도 못 본 키보드: 눌린 채로 남아 있어도 누름마다 새 누름이다.
        assert!(ime_press_is_new(true, false, 200));
        assert!(ime_press_is_new(true, false, 5000));
        // 떼는 사건이 오는 키보드: 누르고 있는 동안의 반복(짧은 간격)은 새 누름이 아니다.
        assert!(!ime_press_is_new(true, true, 30));
        assert!(!ime_press_is_new(true, true, 1000));
        assert!(!ime_press_is_new(true, true, IME_HELD_STALE_MS));
        // 떼는 사건을 놓친 경우: 오래 조용했으면 새 누름이다.
        assert!(ime_press_is_new(true, true, IME_HELD_STALE_MS + 1));
    }

    /// 창 상태를 읽는 길(훅이 못 받은 경우): 조합(Ctrl+한/영)으로 정했으면 그 조합은 원격 전환, 한/영 혼자는 원격에 안 보내고
    /// 뗄 때도 안 보낸다. 기본(한/영 키 하나)이면 한/영 키를 그대로 보낸다.
    #[test]
    fn ime_keys_in_polled_path() {
        use std::cell::RefCell;
        let held: RefCell<Vec<u8>> = RefCell::new(Vec::new());
        let down = |vk: u8| held.borrow().contains(&vk);
        let t = Instant::now();
        let step = |p: &mut InputPoller, keys: &[u8], hk: &Hotkeys| {
            *held.borrow_mut() = keys.to_vec();
            p.key_events(&down, hk, t, true).0
        };
        let key = |vk: u8, down: bool| InputEvent::Key { vk, down, ext: false };
        // 원격 한/영 전환을 Ctrl+한/영으로 정한 설정.
        let mut def = Hotkeys::default();
        def.set(KeyAction::RemoteIme, Some(crate::hotkey::Hotkey::new(true, false, false, 0x15)));
        let mut p = InputPoller::new(true);
        // 한/영 혼자: 이 PC가 썼으므로 원격에는 아무것도 안 간다(뗄 때도).
        assert_eq!(step(&mut p, &[0x15], &def), vec![]);
        assert_eq!(step(&mut p, &[], &def), vec![]);
        // Ctrl+한/영: Ctrl을 먼저 보낸 뒤 누르면 원격 Ctrl을 떼고 한/영만 누른다.
        assert_eq!(step(&mut p, &[0xA2], &def), vec![key(0xA2, true)]);
        let got = step(&mut p, &[0xA2, 0x15], &def);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], key(0xA2, false));
        assert!(matches!(got[1], InputEvent::Key { vk: 0x15, down: true, .. }));
        assert!(matches!(got[2], InputEvent::Key { vk: 0x15, down: false, .. }));
        // 한/영을 떼도 보내지 않고, Ctrl을 떼면 떼기가 간다.
        assert_eq!(step(&mut p, &[0xA2], &def), vec![]);
        assert_eq!(step(&mut p, &[], &def), vec![key(0xA2, false)]);
        // 기본(한/영 키 하나): 한/영 키를 그대로 보낸다.
        let old = Hotkeys::default();
        assert_eq!(step(&mut p, &[0x15], &old), vec![key(0x15, true)]);
        assert_eq!(step(&mut p, &[], &old), vec![key(0x15, false)]);
    }

    /// 훅이 비교하는 접힌 숫자: 정확히 같은 조합만 맞고, 수식 키가 달라도 안 맞는다.
    #[test]
    fn macro_packed_state_matches_exactly() {
        use crate::hotkey::{KeyAction, pack_state};
        let keys = Hotkeys::default();
        let desk = keys.get(KeyAction::RemoteDesktop).unwrap().pack();
        let tab = keys.get(KeyAction::RemoteTab).unwrap().pack();
        assert_eq!(desk, pack_state(0x44, false, true, false, true));
        assert_eq!(tab, pack_state(0x09, false, true, true, false));
        assert_ne!(desk, pack_state(0x44, false, true, false, false), "Win이 없으면 다르다");
        assert_ne!(tab, pack_state(0x09, false, true, false, false), "그냥 Alt+Tab은 원격용이 아니다");
        assert_ne!(tab, pack_state(0x09, true, true, true, false));
    }

    #[test]
    fn upload_dir_label() {
        assert_eq!(dir_label(""), "바탕화면");
        assert_eq!(dir_label("  "), "바탕화면");
        assert_eq!(dir_label("D:\\Work\\받은 파일"), "받은 파일");
        assert_eq!(dir_label("D:\\"), "D:");
        assert_eq!(dir_label("E:\\아주아주아주아주긴폴더이름입니다"), "아주아주아주아주긴폴더이름…");
    }

    #[test]
    fn shortcut_detection() {
        use crate::hotkey::{Hotkey, vk_name};
        let keys = Hotkeys::default();
        // 기본값: Ctrl+Shift+D 다음 모니터, Ctrl+Shift+F 전체 화면, Ctrl+Alt+End Ctrl+Alt+Del 보내기.
        assert_eq!(shortcut(0x44, true, false, true, false, &keys), Some(Shortcut::Next));
        assert_eq!(shortcut(0x46, true, false, true, false, &keys), Some(Shortcut::Fullscreen));
        assert_eq!(shortcut(0x23, true, true, false, false, &keys), Some(Shortcut::Sas));
        assert_eq!(shortcut(0x23, true, false, false, false, &keys), None, "Alt 없이 Ctrl+End는 호스트로 보낸다");
        assert_eq!(shortcut(0x44, true, false, false, false, &keys), None, "Ctrl+D는 호스트로");
        assert_eq!(shortcut(0x44, true, true, true, false, &keys), None, "수식 키가 더 눌리면 다른 조합");
        assert_eq!(shortcut(0x23, true, true, true, false, &keys), None);
        assert_eq!(shortcut(0x25, true, true, true, false, &keys), Some(Shortcut::Prev));
        assert_eq!(shortcut(0x54, true, true, true, false, &keys), Some(Shortcut::ToggleTabs));
        assert_eq!(shortcut(0x4D, true, true, true, false, &keys), Some(Shortcut::Menu));
        assert_eq!(shortcut(0x53, true, true, true, false, &keys), Some(Shortcut::Sound));
        // 모니터 번호는 고를 수 없는 고정 단축키.
        assert_eq!(shortcut(0x30, true, true, true, false, &keys), Some(Shortcut::All));
        assert_eq!(shortcut(0x32, true, true, true, false, &keys), Some(Shortcut::Monitor(2)));
        assert_eq!(shortcut(0x69, true, true, true, false, &keys), Some(Shortcut::Monitor(9)));
        assert_eq!(shortcut(0x54, true, false, true, false, &keys), None, "Ctrl+Shift+T는 호스트로");
        assert_eq!(shortcut(0x41, true, true, true, false, &keys), None);
        // 사용자가 바꾼 키: 새 키만 듣고, 옛 키는 호스트로 간다. 끈 일은 아무 키도 먹지 않는다.
        let mut k = Hotkeys::default();
        k.set(KeyAction::Fullscreen, Some(Hotkey::new(false, true, false, 0x7A)));
        k.set(KeyAction::Sas, None);
        assert_eq!(shortcut(0x7A, false, true, false, false, &k), Some(Shortcut::Fullscreen));
        assert_eq!(shortcut(0x46, true, false, true, false, &k), None, "옛 전체 화면 키");
        assert_eq!(shortcut(0x23, true, true, false, false, &k), None, "끈 경우");
        assert_eq!(crate::hotkey::vk_name(0x23), "End");
        assert_eq!(vk_name(0x7B), "F12");
    }

    /// 단축키를 누를 때 Ctrl/Alt/Shift는 그대로 보내고 떼며, 마지막 키(End 등)는 보내지 않는다.
    #[test]
    fn shortcut_keys_are_eaten_and_modifiers_released() {
        use std::cell::RefCell;
        let held: RefCell<Vec<u8>> = RefCell::new(Vec::new());
        let down = |vk: u8| held.borrow().contains(&vk);
        let mut p = InputPoller::new(true);
        let t = Instant::now();
        let step = |p: &mut InputPoller, keys: &[u8]| {
            *held.borrow_mut() = keys.to_vec();
            p.key_events(&down, &Hotkeys::default(), t, true)
        };
        let key = |vk: u8, down: bool| InputEvent::Key { vk, down, ext: false };
        // Ctrl, Alt를 누른다: 그대로 보낸다.
        assert_eq!(step(&mut p, &[0xA2]), (vec![key(0xA2, true)], vec![]));
        assert_eq!(step(&mut p, &[0xA2, 0xA4]), (vec![key(0xA4, true)], vec![]));
        // End: Ctrl+Alt+Del 보내기. End는 보내지 않는다.
        assert_eq!(step(&mut p, &[0xA2, 0xA4, 0x23]), (vec![], vec![Shortcut::Sas]));
        // End를 떼도 보내지 않는다. Ctrl, Alt는 그대로 뗀다.
        assert_eq!(step(&mut p, &[0xA2, 0xA4]), (vec![], vec![]));
        assert_eq!(step(&mut p, &[]), (vec![key(0xA2, false), key(0xA4, false)], vec![]));
        // Ctrl+Alt+Shift+Left: 이전 모니터. 화살표는 보내지 않는다.
        assert_eq!(step(&mut p, &[0xA2, 0xA4, 0xA0]).1, vec![]);
        assert_eq!(step(&mut p, &[0xA2, 0xA4, 0xA0, 0x25]), (vec![], vec![Shortcut::Prev]));
        // 모두 떼면 화살표는 보내지 않고 Ctrl/Alt/Shift만 뗀다.
        assert_eq!(step(&mut p, &[]).0, vec![key(0xA0, false), key(0xA2, false), key(0xA4, false)]);
        // Ctrl+Shift+D: 다음 모니터, Ctrl+Shift+F: 전체 화면. D, F는 보내지 않는다(Ctrl, Shift는 그대로).
        assert_eq!(step(&mut p, &[0xA2, 0xA0]).1, vec![]);
        assert_eq!(step(&mut p, &[0xA2, 0xA0, 0x44]), (vec![], vec![Shortcut::Next]));
        assert_eq!(step(&mut p, &[0xA2, 0xA0]), (vec![], vec![]));
        assert_eq!(step(&mut p, &[0xA2, 0xA0, 0x46]), (vec![], vec![Shortcut::Fullscreen]));
        assert_eq!(step(&mut p, &[]).0, vec![key(0xA0, false), key(0xA2, false)]);
        // 보통 키는 그대로, Alt+F4의 F4는 보내지 않는다.
        assert_eq!(step(&mut p, &[0x41]).0, vec![key(0x41, true)]);
        assert_eq!(step(&mut p, &[]).0, vec![key(0x41, false)]);
        assert_eq!(step(&mut p, &[0xA4]).0, vec![key(0xA4, true)]);
        assert_eq!(step(&mut p, &[0xA4, 0x73]).0, vec![]);
        assert_eq!(step(&mut p, &[]).0, vec![key(0xA4, false)]);
    }

    #[test]
    fn cycles_targets() {
        let t = [Target::All, Target::Monitor(0), Target::Monitor(1)];
        assert_eq!(cycle_target(&t, Some(Target::Monitor(0)), 1), Some(Target::Monitor(1)));
        assert_eq!(cycle_target(&t, Some(Target::Monitor(1)), 1), Some(Target::All));
        assert_eq!(cycle_target(&t, Some(Target::All), -1), Some(Target::Monitor(1)));
        assert_eq!(cycle_target(&t, None, 1), Some(Target::All));
        assert_eq!(cycle_target(&[], None, 1), None);
    }

    #[test]
    fn monitor_map_rects_follow_layout() {
        let ms = [mon(0, 0, 0, 1920, 1080), mon(1, 1920, 0, 1920, 1080)];
        let r = map_rects(&ms, (10, 20, 200, 56));
        assert_eq!(r, vec![(10, 20, 110, 76), (110, 20, 210, 76)]);
        // 왼쪽 위(음수)에 있는 모니터도 그림 안에 들어온다
        let ms = [mon(0, 0, 0, 1920, 1080), mon(1, -1280, -1024, 1280, 1024)];
        for (l, t, r, b) in map_rects(&ms, (0, 0, 320, 210)) {
            assert!(l >= 0 && t >= 0 && r <= 320 && b <= 210 && l < r && t < b);
        }
        assert!(map_rects(&[], (0, 0, 10, 10)).is_empty());
    }

    #[test]
    fn system_keys_grabbed_only_in_fullscreen() {
        // 전체 화면(on)일 때만 가로챈다
        assert!(grab_key(0x5B, true, false, false, false, true), "Windows 키");
        assert!(!grab_key(0x5B, true, false, false, false, false), "창 모드에서는 이 PC가 쓴다");
        assert!(grab_key(0x09, true, true, false, false, true), "Alt+Tab");
        assert!(!grab_key(0x09, true, false, false, false, true), "Tab만은 보통 키(따로 읽는다)");
        assert!(grab_key(0x1B, true, false, true, false, true), "Ctrl+Esc");
        assert!(grab_key(0x1B, true, true, false, false, true), "Alt+Esc");
        assert!(!grab_key(0x1B, true, false, false, false, true), "Esc만은 보통 키");
        assert!(!grab_key(0x41, true, true, true, false, true), "다른 키는 보통 길로");
        for m in [0xA2u8, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C] {
            assert!(grab_key(m, true, false, false, false, true), "수식 키 0x{m:02X}는 통째로 막는다");
            assert!(!grab_key(m, true, false, false, false, false), "창 모드에서는 막지 않는다");
        }
        assert!(!grab_key(0xA0, true, false, false, false, true), "Shift는 막지 않는다(글자가 틀어진다)");
        // 가로채 누른 키는 전체 화면을 나간 뒤에도 뗄 때 가로챈다(이 PC에 뗌만 가면 시작 메뉴가 열릴 수 있다)
        assert!(grab_key(0x5B, false, false, false, true, false));
        assert!(!grab_key(0x5B, false, false, false, false, true));
    }

    #[test]
    fn fullscreen_bar_reveal() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let hide = Duration::from_millis(700);
        // 숨어 있으면 맨 위에 닿을 때만 내려온다
        assert_eq!(reveal_step(false, false, true, None, at(0), hide), (false, None));
        assert_eq!(reveal_step(false, true, false, None, at(0), hide), (true, None));
        // 탭 줄 위에 있는 동안은 그대로
        assert_eq!(reveal_step(true, false, true, None, at(100), hide), (true, None));
        // 떠나면 0.7초 뒤에 올라간다
        let (on, left) = reveal_step(true, false, false, None, at(200), hide);
        assert!(on && left == Some(at(200)));
        assert_eq!(reveal_step(true, false, false, left, at(800), hide), (true, left));
        assert_eq!(reveal_step(true, false, false, left, at(900), hide), (false, None));
        // 떠났다가 돌아오면 다시 센다
        assert_eq!(reveal_step(true, false, true, left, at(850), hide), (true, None));
    }

    fn pattern(w: usize, h: usize, t: usize) -> Vec<u8> {
        let mut v = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                v[i] = ((x + t * 4) & 0xFF) as u8;
                v[i + 1] = ((y * 2) & 0xFF) as u8;
                v[i + 2] = (((x / 64 + y / 64) % 2) * 200) as u8;
                v[i + 3] = 255;
            }
        }
        v
    }

    /// 1280x720 몇 장 다음 1920x1080 키프레임부터 이어지는 스트림(openh264).
    fn size_change_stream() -> Vec<Vec<u8>> {
        use crate::codec::H264Encoder;
        let mut out = Vec::new();
        for (w, h) in [(1280, 720), (1920, 1080)] {
            let mut enc = H264Encoder::new(w, h, 60, 8_000_000).unwrap();
            for t in 0..4 {
                if let Some(e) = enc.encode(&pattern(w, h, t), t == 0).unwrap() {
                    out.push(e.data);
                }
            }
        }
        out
    }

    #[test]
    fn cpu_decoder_follows_size_change() {
        let mut dec = H264Decoder::new().unwrap();
        let mut sizes = Vec::new();
        for f in size_change_stream() {
            if let Some((w, h, px)) = dec.decode(&f).unwrap() {
                assert_eq!(px.len(), w * h);
                sizes.push((w, h));
            }
        }
        assert_eq!(sizes.first(), Some(&(1280, 720)));
        assert_eq!(sizes.last(), Some(&(1920, 1080)));
    }

    /// 그래픽카드 디코더가 스트림 도중 해상도 변경을 따라가는지(하드웨어가 있어야 해서 따로 돌린다).
    /// cargo test --release gpu_viewer_follows_size_change -- --ignored
    #[test]
    #[ignore = "그래픽카드 하드웨어 디코더가 필요하다"]
    fn gpu_viewer_follows_size_change() {
        use crate::gpu::viewer::Viewer;
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW};
        use windows::core::w;
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("skylane 시험"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                640,
                400,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let mut v = Viewer::new(hwnd).unwrap();
        let mut sizes = Vec::new();
        for f in size_change_stream() {
            if v.decode(&f).unwrap() {
                sizes.push(v.size().unwrap());
                v.present().unwrap();
            }
        }
        let (w, h, px) = v.read_back().unwrap();
        println!("GPU 디코더 크기 변화: {sizes:?}, 마지막 읽기 {w}x{h}");
        assert_eq!(sizes.first(), Some(&(1280, 720)));
        assert_eq!(sizes.last(), Some(&(1920, 1080)));
        assert_eq!((w, h, px.len()), (1920, 1080, 1920 * 1080));
        drop(v);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn menu_dodges_the_float_button_it_would_cover() {
        // 오른쪽에 붙은 메뉴(오른쪽 위 x=700, 너비 300): 버튼(920~1000, 높이 100~140)과 겹치면 버튼 왼쪽으로 비킨다.
        let btn = Some((920, 100, 1000, 140));
        assert_eq!(menu::dodge(700, 50, 300, 600, false, btn, 8), 920 - 300 - 8);
        // 왼쪽에 붙은 메뉴는 버튼 오른쪽으로 비킨다.
        let left_btn = Some((0, 100, 84, 140));
        assert_eq!(menu::dodge(10, 50, 300, 600, true, left_btn, 8), 84 + 8);
        // 세로로 안 겹치거나 버튼이 없으면 그대로.
        assert_eq!(menu::dodge(700, 50, 300, 40, false, btn, 8), 700);
        assert_eq!(menu::dodge(700, 50, 300, 600, false, None, 8), 700);
    }
}

#[cfg(test)]
mod raw_keyboard_tests {
    /// 원시 키보드 입력이 등록돼 있으면 알아채고 풀 수 있다(이 등록이 남아 있으면 전체 화면에서 진짜 키보드의
    /// Windows 키가 훅에 오지 않는다).
    #[test]
    fn raw_keyboard_registration_is_found_and_removed() {
        assert!(super::win::register_raw_keyboard_for_test());
        assert!(super::win::raw_keyboard_registered());
        assert!(super::win::drop_raw_keyboard());
        assert!(!super::win::raw_keyboard_registered());
        assert!(!super::win::drop_raw_keyboard());
    }
}
