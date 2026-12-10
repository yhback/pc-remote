//! 화면과 상관없이 돌아가는 일들: 로그인, 목록 갱신, 이 PC 공유, 다른 PC 연결, 서버.
//! 화면(egui)은 `state()`로 지금 상태를 읽고, 버튼을 누르면 여기 함수를 부른다.
//! 알림 영역(트레이) 메뉴도 같은 함수를 부르므로 창이 숨겨져 있어도 동작한다.

use super::settings::Settings;
use crate::STOP;
use crate::account::{self, DevId, Device, E_OFFLINE, Keys, Msg, SrvLink};
use crate::client::{self, ClientOpts, ConnInfo, Route};
use crate::host::{self, AccountHost, HostCtl, HostOpts};
use crate::proto::Path;
use crate::server::{self, ServerCtl, ServerOpts};
use anyhow::{Result, anyhow, bail};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Me {
    pub id: String,
    pub server_text: String,
    pub server: SocketAddr,
    pub keys: Keys,
    pub device: DevId,
}

#[derive(Clone)]
pub enum Conn {
    Idle,
    Connecting { name: String, cancel: Arc<AtomicBool> },
    Connected { name: String, info: ConnInfo, cancel: Arc<AtomicBool> },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sharing {
    Off,
    /// 켜는 중이거나 계정 서버에 등록되는 중.
    Starting,
    /// 등록되어 다른 PC에서 고를 수 있다.
    Waiting,
    /// 누가 이 PC를 보고 있다.
    InUse,
}

#[derive(Clone)]
pub struct State {
    pub me: Option<Me>,
    /// 로그인하는 중이면 안내 문구.
    pub busy: Option<String>,
    pub login_error: Option<String>,
    /// 설정에서 계정 서버를 바꾸다 실패했으면 그 까닭.
    pub switch_error: Option<String>,
    pub devices: Vec<Device>,
    pub devices_at: Option<Instant>,
    pub list_error: Option<String>,
    pub host: Option<Arc<HostCtl>>,
    pub share_error: Option<String>,
    pub conn: Conn,
    pub conn_error: Option<String>,
    pub server: Option<Arc<ServerCtl>>,
    pub server_error: Option<String>,
    /// 원격 화면 창에서 바꾼 설정(앱이 가져가 저장한다).
    pub viewer_prefs: Option<crate::viewer_api::ViewerPrefs>,
}

impl State {
    pub fn logged_in(&self) -> bool {
        self.me.is_some()
    }

    pub fn sharing(&self) -> Sharing {
        match &self.host {
            None => Sharing::Off,
            Some(h) if h.streaming.load(Ordering::Relaxed) => Sharing::InUse,
            Some(h) if h.registered.load(Ordering::Relaxed) => Sharing::Waiting,
            Some(_) => Sharing::Starting,
        }
    }

    pub fn engine(&self) -> String {
        self.host.as_ref().map(|h| h.engine.lock().unwrap().clone()).unwrap_or_default()
    }
}

pub struct LoginReq {
    pub server: String,
    pub id: String,
    pub password: String,
    /// 새 계정을 만든다.
    pub signup: bool,
    pub password2: String,
    /// 이 PC에서 로그인을 유지한다(열쇠를 암호화해 저장).
    pub remember: bool,
}

#[derive(Clone)]
pub struct Core(Arc<Inner>);

struct Inner {
    state: Mutex<State>,
    settings: Mutex<Settings>,
    ctx: Mutex<Option<egui::Context>>,
    /// 로그인 한 번마다 올라간다. 오래된 반복 작업이 스스로 끝나게 한다.
    epoch: Mutex<u64>,
    refresh: AtomicBool,
    active: AtomicUsize,
    demo: bool,
    dry_input: bool,
    /// 계정 서버가 계정을 저장할 파일(없으면 실행 파일 옆).
    server_data: Mutex<Option<std::path::PathBuf>>,
}

struct Active<'a>(&'a AtomicUsize);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 오류를 사람이 읽을 말로.
pub fn friendly(e: &anyhow::Error) -> String {
    let full = format!("{e:#}");
    if full.contains("10048") || full.to_lowercase().contains("address already in use") {
        return "그 포트는 이미 다른 프로그램이 쓰고 있어요. 설정에서 다른 포트를 골라 보세요.".into();
    }
    full
}

impl Core {
    pub fn new(settings: Settings, dry_input: bool) -> Core {
        Core(Arc::new(Inner {
            state: Mutex::new(State {
                me: None,
                busy: None,
                login_error: None,
                switch_error: None,
                devices: Vec::new(),
                devices_at: None,
                list_error: None,
                host: None,
                share_error: None,
                conn: Conn::Idle,
                conn_error: None,
                server: None,
                server_error: None,
                viewer_prefs: None,
            }),
            settings: Mutex::new(settings),
            ctx: Mutex::new(None),
            epoch: Mutex::new(0),
            refresh: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            demo: false,
            dry_input,
            server_data: Mutex::new(None),
        }))
    }

    /// 화면 확인용. 네트워크 없이 보기 좋은 예시 데이터로 채운다.
    pub fn demo(settings: Settings) -> Core {
        let core = Core(Arc::new(Inner {
            state: Mutex::new(State {
                me: Some(Me {
                    id: "junseob".into(),
                    server_text: "my.server.com".into(),
                    server: "127.0.0.1:47700".parse().unwrap(),
                    keys: Keys { auth: [0; 32], e2e: [0; 32] },
                    device: [1; 16],
                }),
                busy: None,
                login_error: None,
                switch_error: None,
                devices: vec![
                    Device { id: [1; 16], hosting: true, same_net: true, name: "거실 PC".into() },
                    Device { id: [2; 16], hosting: true, same_net: false, name: "사무실 PC".into() },
                    Device { id: [3; 16], hosting: true, same_net: true, name: "노트북".into() },
                    Device { id: [4; 16], hosting: false, same_net: false, name: "작업실 PC".into() },
                ],
                devices_at: Some(Instant::now()),
                list_error: None,
                host: Some(Arc::new(HostCtl::default())),
                share_error: None,
                conn: Conn::Idle,
                conn_error: None,
                server: None,
                server_error: None,
                viewer_prefs: None,
            }),
            settings: Mutex::new(settings),
            ctx: Mutex::new(None),
            epoch: Mutex::new(1),
            refresh: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            demo: true,
            dry_input: true,
            server_data: Mutex::new(None),
        }));
        if let Some(h) = &core.0.state.lock().unwrap().host {
            h.registered.store(true, Ordering::Relaxed);
            *h.engine.lock().unwrap() = "그래픽카드(NVIDIA GeForce RTX 5070 Ti)".into();
        }
        core
    }

    pub fn set_ctx(&self, ctx: egui::Context) {
        *self.0.ctx.lock().unwrap() = Some(ctx);
    }

    pub fn state(&self) -> State {
        self.0.state.lock().unwrap().clone()
    }

    pub fn settings(&self) -> Settings {
        self.0.settings.lock().unwrap().clone()
    }

    pub fn set_settings(&self, s: Settings) {
        *self.0.settings.lock().unwrap() = s;
    }

    /// 마지막으로 쓴 서버 주소(로그인하거나 서버를 바꿀 때 여기서 저장한다).
    pub fn server_setting(&self) -> String {
        self.0.settings.lock().unwrap().server.clone()
    }

    pub fn is_demo(&self) -> bool {
        self.0.demo
    }

    /// 화면을 다시 그리게 한다(창이 숨겨져 있어도 알림 영역 메뉴 상태를 맞추려고 쓴다).
    fn notify(&self) {
        if let Some(ctx) = self.0.ctx.lock().unwrap().as_ref() {
            ctx.request_repaint();
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let r = f(&mut self.0.state.lock().unwrap());
        self.notify();
        r
    }

    fn epoch(&self) -> u64 {
        *self.0.epoch.lock().unwrap()
    }

    fn spawn(&self, name: &str, f: impl FnOnce(Core) + Send + 'static) {
        self.0.active.fetch_add(1, Ordering::SeqCst);
        let core = self.clone();
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
            let _guard = Active(&core.0.active);
            f(core.clone());
        });
        if spawned.is_err() {
            self.0.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    // ---------- 로그인 ----------

    /// 저장된 로그인 정보가 있으면 그것으로 로그인한 상태로 시작한다(서버에는 목록을 받을 때 확인된다).
    pub fn restore_saved_login(&self) -> Option<(String, String)> {
        let cfg = account::load_config()?;
        // 주소 파일을 고쳐 서버를 옮겼으면 저장된 옛 주소가 아니라 파일의 주소로 들어간다.
        let server_text = account::server_for_saved_login(&cfg.server, &account::preset_servers());
        let (keys, server, device) =
            (cfg.keys()?, crate::app::resolve_server(&server_text).ok()?, account::unhex::<16>(&cfg.device)?);
        let me = Me { id: cfg.id.clone(), server_text: server_text.clone(), server, keys, device };
        self.enter(me);
        Some((server_text, cfg.id))
    }

    pub fn saved_login_hint() -> Option<(String, String)> {
        let cfg = account::load_config()?;
        Some((cfg.server, cfg.id))
    }

    fn enter(&self, me: Me) {
        let share = self.settings().share_on_start;
        self.enter_with(me, share);
    }

    /// 로그인한 상태로 들어간다. `share`이면 이 PC 공유도 켠다.
    fn enter_with(&self, me: Me, share: bool) {
        *self.0.epoch.lock().unwrap() += 1;
        let epoch = self.epoch();
        self.with(|s| {
            s.me = Some(me.clone());
            s.busy = None;
            s.login_error = None;
            s.switch_error = None;
            s.devices.clear();
            s.devices_at = None;
            s.list_error = None;
        });
        let m = me.clone();
        self.spawn("목록 갱신", move |core| core.poll_loop(epoch, m));
        if share {
            self.set_sharing(true);
        }
    }

    /// 로그인한 채로 계정 서버 주소만 바꾼다(같은 서버를 안쪽 주소와 바깥 주소로 오갈 때).
    /// 열쇠는 아이디와 비밀번호에서만 나오므로 그대로 쓰고, 이 PC 식별값도 그대로라 목록에 두 번 보이지 않는다.
    pub fn switch_server(&self, addr: &str) {
        let text = addr.trim().to_string();
        let Some(me) = self.state().me else { return };
        if self.0.demo || text.is_empty() || text == me.server_text {
            return;
        }
        self.with(|s| s.switch_error = None);
        self.spawn("서버 바꾸기", move |core| {
            let server = match crate::app::resolve_server(&text) {
                Ok(a) => a,
                Err(e) => {
                    core.with(|s| s.switch_error = Some(format!("서버를 바꾸지 못했어요. {e:#}")));
                    return;
                }
            };
            // 주소를 찾는 사이 로그아웃했거나 다른 계정으로 들어갔으면 그만둔다.
            let Some(now) = core.state().me.filter(|m| m.id == me.id) else { return };
            if let Some(mut cfg) = account::load_config().filter(|c| c.id == now.id) {
                cfg.server = text.clone();
                if let Err(e) = account::save_config(&cfg) {
                    println!("바꾼 서버 주소를 저장하지 못했습니다: {e:#}");
                }
            }
            let mut st = core.settings();
            st.server = text.clone();
            st.save();
            core.set_settings(st);
            let sharing = core.state().host.is_some();
            core.stop_sharing_now();
            core.enter_with(Me { server_text: text, server, ..now }, false);
            if sharing {
                // 이전 공유가 화면과 소켓을 놓을 시간을 잠깐 준다.
                std::thread::sleep(Duration::from_millis(400));
                core.set_sharing(true);
            }
        });
    }

    pub fn clear_switch_error(&self) {
        self.with(|s| s.switch_error = None);
    }

    pub fn login(&self, req: LoginReq) {
        if self.0.demo {
            return;
        }
        self.with(|s| {
            s.busy = Some(if req.signup { "계정을 만드는 중이에요" } else { "로그인하는 중이에요" }.into());
            s.login_error = None;
        });
        self.spawn("로그인", move |core| match do_login(&req) {
            Ok(me) => {
                let mut st = core.settings();
                st.server = req.server.trim().to_string();
                st.save();
                core.set_settings(st);
                core.enter(me);
            }
            Err(e) => core.with(|s| {
                s.busy = None;
                s.login_error = Some(friendly(&e));
            }),
        });
    }

    /// 로그아웃: 공유와 연결을 끝내고 저장된 로그인 정보를 지운다.
    pub fn logout(&self) {
        self.stop_sharing_now();
        self.disconnect();
        *self.0.epoch.lock().unwrap() += 1;
        if !self.0.demo {
            let _ = std::fs::remove_file(account::config_path());
        }
        self.with(|s| {
            s.me = None;
            s.devices.clear();
            s.devices_at = None;
            s.list_error = None;
            s.conn_error = None;
            s.share_error = None;
            s.login_error = None;
            s.switch_error = None;
        });
    }

    pub fn clear_login_error(&self) {
        self.with(|s| s.login_error = None);
    }

    // ---------- 목록 ----------

    pub fn refresh(&self) {
        self.0.refresh.store(true, Ordering::SeqCst);
    }

    fn poll_loop(&self, epoch: u64, me: Me) {
        let Ok(sock) = crate::app::client_socket() else {
            self.with(|s| s.list_error = Some("네트워크를 열지 못했어요".into()));
            return;
        };
        let mut link = SrvLink::new(me.server, &me.id, me.keys.auth, false);
        let alive = |core: &Core| !STOP.load(Ordering::SeqCst) && core.epoch() == epoch;
        let mut fails = 0u32;
        while alive(self) {
            match crate::app::list(&mut link, &sock) {
                Ok(devices) => {
                    fails = 0;
                    self.with(|s| {
                        s.devices = devices;
                        s.devices_at = Some(Instant::now());
                        s.list_error = None;
                    });
                }
                Err(e) => {
                    fails += 1;
                    // 한 번 놓친 것은 조용히 넘기고, 이어서 실패하면 알린다.
                    if fails >= 2 {
                        let msg = format!("{e:#}");
                        self.with(|s| s.list_error = Some(msg));
                    }
                }
            }
            let wait_until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < wait_until && alive(self) && !self.0.refresh.swap(false, Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    // ---------- 이 PC 공유 ----------

    pub fn set_sharing(&self, on: bool) {
        if self.0.demo {
            self.with(|s| {
                s.host = on.then(|| {
                    let h = Arc::new(HostCtl::default());
                    h.registered.store(true, Ordering::Relaxed);
                    *h.engine.lock().unwrap() = "그래픽카드(NVIDIA GeForce RTX 5070 Ti)".into();
                    h
                })
            });
            return;
        }
        if !on {
            self.stop_sharing_now();
            return;
        }
        let Some(me) = self.state().me else { return };
        if self.state().host.is_some() {
            return;
        }
        let st = self.settings();
        let ctl = Arc::new(HostCtl::default());
        self.with(|s| {
            s.host = Some(ctl.clone());
            s.share_error = None;
        });
        let opts = HostOpts {
            ctl: Some(ctl.clone()),
            bind: "0.0.0.0:0".parse().unwrap(),
            code: None,
            account: Some(AccountHost {
                server: me.server,
                id: me.id.clone(),
                keys: me.keys.clone(),
                device: me.device,
                name: st.display_name(),
            }),
            monitor: st.monitor,
            // '화면 크기 절반'은 뺐다: 예전에 절반으로 저장해 둔 설정이 있어도 늘 원본으로 보낸다.
            scale: 1,
            fps: st.fps.clamp(1, 240),
            mbps: st.mbps.clamp(1, 200),
            view_only: false,
            dry_input: self.0.dry_input,
            software: st.software,
            quiet: true,
            max_secs: None,
            channel: None,
        };
        self.spawn("이 PC 공유", move |core| {
            let result = host::run(opts);
            core.with(|s| {
                // 그 사이 새로 켠 공유가 있으면 건드리지 않는다.
                if s.host.as_ref().is_some_and(|h| Arc::ptr_eq(h, &ctl)) {
                    s.host = None;
                    if let Err(e) = &result {
                        s.share_error = Some(format!("이 PC를 공유하지 못했어요: {}", friendly(e)));
                    }
                }
            });
        });
    }

    fn stop_sharing_now(&self) {
        let host = self.with(|s| s.host.take());
        if let Some(h) = host {
            h.stop.store(true, Ordering::SeqCst);
        }
    }

    /// 바뀐 공유 설정(이름, 화질 등)을 적용하려고 껐다가 다시 켠다.
    pub fn restart_sharing(&self) {
        if self.state().host.is_none() {
            return;
        }
        self.stop_sharing_now();
        let core = self.clone();
        // 이전 호스트가 소켓을 놓을 시간을 잠깐 준다.
        self.spawn("공유 다시 시작", move |_| {
            std::thread::sleep(Duration::from_millis(400));
            core.set_sharing(true);
        });
    }

    // ---------- 다른 PC 연결 ----------

    pub fn connect(&self, dev: Device) {
        if self.0.demo {
            let cancel = Arc::new(AtomicBool::new(false));
            self.with(|s| s.conn = Conn::Connecting { name: dev.name.clone(), cancel });
            return;
        }
        let Some(me) = self.state().me else { return };
        if !matches!(self.state().conn, Conn::Idle) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.with(|s| {
            s.conn = Conn::Connecting { name: dev.name.clone(), cancel: cancel.clone() };
            s.conn_error = None;
        });
        let st = self.settings();
        self.spawn("연결", move |core| {
            let result = connect_to(&core, &me, &dev, &st, &cancel);
            core.with(|s| {
                s.conn = Conn::Idle;
                if let Err(e) = &result {
                    if !cancel.load(Ordering::SeqCst) {
                        s.conn_error = Some(format!("{}에 연결하지 못했어요. {}", dev.name, friendly(e)));
                    }
                }
            });
        });
    }

    /// 원격 화면 창에서 바뀐 설정을 꺼낸다(한 번만).
    pub fn take_viewer_prefs(&self) -> Option<crate::viewer_api::ViewerPrefs> {
        self.0.state.lock().unwrap().viewer_prefs.take()
    }

    pub fn disconnect(&self) {
        let cancel = match &self.state().conn {
            Conn::Connecting { cancel, .. } | Conn::Connected { cancel, .. } => Some(cancel.clone()),
            Conn::Idle => None,
        };
        if let Some(c) = cancel {
            c.store(true, Ordering::SeqCst);
        }
        if self.0.demo {
            self.with(|s| s.conn = Conn::Idle);
        }
    }

    /// 화면 확인용: 연결된 상태(이름이 비면 연결 없음)를 흉내 낸다.
    pub fn demo_set_connected(&self, name: &str) {
        self.with(|s| {
            s.conn = if name.is_empty() {
                Conn::Idle
            } else {
                Conn::Connected {
                    name: name.into(),
                    info: ConnInfo { relay: false, width: 2560, height: 1440, fps: 60, view_only: false },
                    cancel: Arc::new(AtomicBool::new(false)),
                }
            }
        });
    }

    /// 화면 캡처용: 서버가 켜져 있는 것처럼 보이게 한다.
    pub fn demo_set_server(&self, accounts: usize, online: usize) {
        let ctl = Arc::new(ServerCtl::default());
        ctl.ready.store(true, Ordering::Relaxed);
        ctl.port.store(crate::account::DEFAULT_SERVER_PORT, Ordering::Relaxed);
        ctl.accounts.store(accounts, Ordering::Relaxed);
        ctl.online.store(online, Ordering::Relaxed);
        self.with(|s| s.server = Some(ctl));
    }

    pub fn demo_set_error(&self, e: &str) {
        self.with(|s| s.conn_error = Some(e.into()));
    }

    pub fn clear_conn_error(&self) {
        self.with(|s| s.conn_error = None);
    }

    pub fn clear_share_error(&self) {
        self.with(|s| s.share_error = None);
    }

    // ---------- 서버 ----------

    pub fn start_server(&self) {
        if self.0.demo || self.state().server.is_some() {
            return;
        }
        let port = self.settings().server_port;
        let ctl = Arc::new(ServerCtl::default());
        self.with(|s| {
            s.server = Some(ctl.clone());
            s.server_error = None;
        });
        let opts = ServerOpts {
            ctl: Some(ctl.clone()),
            bind: SocketAddr::from(([0, 0, 0, 0], port)),
            data: self.0.server_data.lock().unwrap().clone(),
            secs: None,
        };
        self.spawn("계정 서버", move |core| {
            let result = server::run(opts);
            core.with(|s| {
                if s.server.as_ref().is_some_and(|h| Arc::ptr_eq(h, &ctl)) {
                    s.server = None;
                    if let Err(e) = &result {
                        s.server_error = Some(format!("서버를 켜지 못했어요: {}", friendly(e)));
                    }
                }
            });
        });
    }

    /// 계정 서버가 쓸 파일을 정한다(시험용).
    #[allow(dead_code)]
    pub fn set_server_data(&self, path: std::path::PathBuf) {
        *self.0.server_data.lock().unwrap() = Some(path);
    }

    /// 모든 작업 스레드가 끝났는가.
    #[allow(dead_code)]
    pub fn idle(&self) -> bool {
        self.0.active.load(Ordering::SeqCst) == 0
    }

    pub fn stop_server(&self) {
        if let Some(c) = self.with(|s| s.server.take()) {
            c.stop.store(true, Ordering::SeqCst);
        }
    }

    // ---------- 끝내기 ----------

    /// 모든 작업에 끝내라고 알리고, 눌린 키를 떼고 상대에게 끝을 알릴 시간(최대 2초)을 준다.
    pub fn shutdown(&self) {
        STOP.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(2);
        while self.0.active.load(Ordering::SeqCst) > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

fn do_login(req: &LoginReq) -> Result<Me> {
    let server_text = req.server.trim().to_string();
    if server_text.is_empty() {
        bail!("서버 주소를 입력해 주세요");
    }
    if req.id.trim().is_empty() {
        bail!("아이디를 입력해 주세요");
    }
    if req.password.is_empty() {
        bail!("비밀번호를 입력해 주세요");
    }
    let server = crate::app::resolve_server(&server_text)?;
    let id = account::normalize_id(&req.id)?;
    if req.signup && req.password != req.password2 {
        bail!("비밀번호가 서로 달라요");
    }
    let keys = account::derive_keys(&id, &req.password)?;
    let sock = crate::app::client_socket()?;
    let check = |sock: &std::net::UdpSocket| crate::app::list(&mut SrvLink::new(server, &id, keys.auth, false), sock).map(|_| ());
    if req.signup {
        crate::app::signup(&sock, server, &id, &keys)?;
        check(&sock)?;
    } else if let Err(e) = check(&sock) {
        return Err(anyhow!(
            "로그인하지 못했어요. 서버 주소와 포트(UDP), 아이디, 비밀번호를 확인해 주세요. \
             서버는 틀린 비밀번호에 아무 답도 하지 않아요. ({e:#})"
        ));
    }
    // 같은 아이디로 저장된 PC 식별값이 있으면 그대로 써서 목록에 같은 PC가 두 번 보이지 않게 한다.
    let device = account::load_config()
        .filter(|c| c.id == id && c.server == server_text)
        .and_then(|c| account::unhex::<16>(&c.device))
        .unwrap_or_else(account::random_id);
    if req.remember {
        let cfg = account::Config {
            server: server_text.clone(),
            id: id.clone(),
            auth: account::hex(&keys.auth),
            e2e: account::hex(&keys.e2e),
            device: account::hex(&device),
        };
        account::save_config(&cfg)?;
    }
    Ok(Me { id, server_text, server, keys, device })
}

fn connect_to(core: &Core, me: &Me, dev: &Device, st: &Settings, cancel: &Arc<AtomicBool>) -> Result<()> {
    let sock = crate::app::client_socket()?;
    let mut link = SrvLink::new(me.server, &me.id, me.keys.auth, false);
    let conn = account::random_id();
    let msg = Msg::Connect { target: dev.id, conn, name: st.display_name(), locals: account::local_candidates(&sock, me.server) };
    let addrs = link.request(&sock, &msg, Duration::from_secs(5), |m| match m {
        Msg::Peer { conn: c, addrs } if c == conn => Some(Ok(addrs)),
        Msg::Error { code: E_OFFLINE } => Some(Err(anyhow!("그 PC가 지금 꺼져 있어요"))),
        _ => None,
    })??;
    if cancel.load(Ordering::SeqCst) {
        bail!("연결을 취소했습니다");
    }
    let route = Route {
        sock,
        direct: if st.force_relay { Vec::new() } else { addrs },
        relay: Some(Path::Relay { server: me.server, conn }),
        psk: account::peer_psk(&me.keys.e2e),
        label: dev.name.clone(),
    };
    let (core2, name, cancel2) = (core.clone(), dev.name.clone(), cancel.clone());
    let core3 = core.clone();
    let opts = ClientOpts {
        view_only: st.view_only,
        software: st.software,
        cancel: Some(cancel.clone()),
        on_connected: Some(Arc::new(move |info: ConnInfo| {
            core2.with(|s| {
                s.conn = Conn::Connected { name: name.clone(), info, cancel: cancel2.clone() };
            });
        })),
        prefs: crate::viewer_api::ViewerPrefs {
            tabs_visible: st.show_tabs,
            keys: st.hotkeys(),
            show_stats: st.show_stats,
            stats_always: st.stats_always,
            sharp_scale: st.sharp_scale,
            sharp_level: st.sharp_level,
            float_at: (st.float_x.clamp(0.0, 1.0), st.float_y.clamp(0.0, 1.0)),
            menu_left: st.menu_left,
            window: st.viewer_window,
            maximized: st.viewer_maximized,
            upload_dir: st.upload_dir.clone(),
        },
        on_prefs: Some(Arc::new(move |p: crate::viewer_api::ViewerPrefs| {
            // 앱 화면이 숨어 있어도 다음 연결과 파일에 바로 남게 여기서도 저장한다(앱은 viewer_prefs로 자기 사본을 맞춘다).
            let mut s = core3.settings();
            s.show_tabs = p.tabs_visible;
            s.show_stats = p.show_stats;
            s.stats_always = p.stats_always;
            s.sharp_scale = p.sharp_scale;
            s.sharp_level = p.sharp_level;
            (s.float_x, s.float_y) = p.float_at;
            s.menu_left = p.menu_left;
            s.viewer_window = p.window;
            s.viewer_maximized = p.maximized;
            s.upload_dir = p.upload_dir.clone();
            if !core3.is_demo() {
                s.save();
            }
            core3.set_settings(s);
            core3.with(|st| st.viewer_prefs = Some(p));
        })),
        remote: crate::remote::RemotePrefs { audio: st.remote_audio, clipboard_sync: st.clipboard_sync },
        ..ClientOpts::default()
    };
    client::run(route, opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_until(secs: u64, what: &str, mut cond: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(secs);
        while !cond() {
            assert!(Instant::now() < until, "시간 초과: {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn req(signup: bool) -> LoginReq {
        LoginReq {
            server: "127.0.0.1:47791".into(),
            id: "unit-test".into(),
            password: "unit-test-pass".into(),
            signup,
            password2: "unit-test-pass".into(),
            remember: false,
        }
    }

    /// 화면(GUI) 없이 코어만으로: 서버 켜기, 가입, 로그인, 이 PC 공유, 다른 PC에서 목록 확인, 끄기.
    #[test]
    #[ignore = "실제 UDP 포트(47791)와 화면 캡처를 쓴다"]
    fn server_login_share_roundtrip() {
        let data = std::env::temp_dir().join(format!("pcr-core-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&data);
        let st = Settings { server_port: 47791, ..Settings::default() };

        let a = Core::new(st.clone(), true);
        a.set_server_data(data.clone());
        a.start_server();
        wait_until(10, "서버 준비", || a.state().server.as_ref().is_some_and(|s| s.ready.load(Ordering::Relaxed)));
        // 가입 코드 없이 아이디와 비밀번호만으로 가입된다.
        a.login(req(true));
        wait_until(20, "가입과 로그인", || a.state().logged_in());
        wait_until(20, "이 PC 공유 등록", || a.state().sharing() == Sharing::Waiting);

        // 같은 아이디로 다른 PC(여기서는 다른 Core)가 로그인하면 목록에 공유 중인 PC가 보인다.
        let b = Core::new(Settings { share_on_start: false, ..st }, true);
        b.login(req(false));
        wait_until(20, "두 번째 로그인", || b.state().logged_in());
        let me_b = b.state().me.unwrap().device;
        wait_until(15, "목록에 공유 중인 PC", || b.state().devices.iter().any(|d| d.hosting && d.id != me_b));
        assert!(b.state().host.is_none());

        // 틀린 비밀번호로는 목록을 받을 수 없다(로그인 단계에서 거부).
        let c = Core::new(Settings::default(), true);
        c.login(LoginReq { password: "wrong-password-1".into(), ..req(false) });
        wait_until(20, "틀린 비밀번호 거부", || c.state().login_error.is_some());
        assert!(!c.state().logged_in());

        a.set_sharing(false);
        wait_until(10, "공유 끝", || a.state().host.is_none());
        a.stop_server();
        a.logout();
        b.logout();
        wait_until(10, "스레드 정리", || a.idle() && b.idle());
        let _ = std::fs::remove_file(&data);
    }
}
