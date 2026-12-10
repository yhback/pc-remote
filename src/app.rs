//! 계정으로 쓰는 화면: 로그인하고, 이 PC를 켜 두고, 같은 아이디로 로그인한 PC 목록에서 골라 연결한다.

use crate::STOP;
use crate::account::{self, Config, DevId, Device, E_EXISTS, E_OFFLINE, Keys, Msg, SrvLink};
use crate::client::{self, ClientOpts, Route};
use crate::host::{self, AccountHost, HostOpts};
use crate::proto::{self, Path};
use anyhow::{Result, anyhow, bail};
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub struct AppOpts {
    pub server: Option<String>,
    pub id: Option<String>,
    pub password: Option<String>,
    /// 새 계정을 만든다.
    pub signup: bool,
    /// 목록에 보일 이 PC의 이름(기본: 컴퓨터 이름).
    pub name: Option<String>,
    pub no_save: bool,
    /// 이 PC는 켜 두지 않고 다른 PC에 연결만 한다.
    pub no_host: bool,
    /// 목록만 보여주고 끝낸다.
    pub list: bool,
    /// 이 이름이나 번호의 PC에 바로 연결한다.
    pub connect: Option<String>,
    /// 직접 연결을 건너뛰고 서버 중계로만 연결한다(시험용).
    pub force_relay: bool,
    pub monitor: Option<usize>,
    pub scale: usize,
    pub fps: u32,
    pub mbps: u32,
    pub dry_input: bool,
    pub software: bool,
    pub client: ClientOpts,
}

struct Login {
    server: SocketAddr,
    id: String,
    keys: Keys,
    device: DevId,
    name: String,
}

pub fn run(opts: AppOpts) -> Result<()> {
    let login = login(&opts)?;
    println!("로그인: {} (서버 {}, 이 PC 이름: {})", login.id, login.server, login.name);
    let host = (!opts.no_host).then(|| spawn_host(&opts, &login));
    let result = menu(&opts, &login);
    STOP.store(true, Ordering::SeqCst);
    if let Some(h) = host {
        let _ = h.join();
    }
    result
}

pub fn logout() -> Result<()> {
    let path = account::config_path();
    match std::fs::remove_file(&path) {
        Ok(()) => println!("저장된 로그인 정보를 지웠습니다: {}", path.display()),
        Err(_) => println!("저장된 로그인 정보가 없습니다"),
    }
    Ok(())
}

fn prompt(text: &str) -> Option<String> {
    print!("{text}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(n) if n > 0 => Some(line.trim().to_string()),
        _ => None,
    }
}

/// 입력한 글자를 화면에 보이지 않게 받는다.
fn read_secret(text: &str) -> Result<String> {
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    print!("{text}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE).ok();
        let mut mode = CONSOLE_MODE(0);
        let console = handle.filter(|h| GetConsoleMode(*h, &mut mode).is_ok());
        if let Some(h) = console {
            let _ = SetConsoleMode(h, CONSOLE_MODE(mode.0 & !ENABLE_ECHO_INPUT.0));
        }
        let read = std::io::stdin().read_line(&mut line);
        if let Some(h) = console {
            let _ = SetConsoleMode(h, mode);
            println!();
        }
        if read? == 0 {
            bail!("입력이 없습니다");
        }
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// "주소" 또는 "주소:포트". IPv4 주소만 쓴다.
pub(crate) fn resolve_server(s: &str) -> Result<SocketAddr> {
    let all = s.to_socket_addrs().or_else(|_| (s, account::DEFAULT_SERVER_PORT).to_socket_addrs());
    all.ok().and_then(|mut a| a.find(|a| a.is_ipv4())).ok_or_else(|| anyhow!("서버 주소를 알 수 없습니다: {s}"))
}

pub(crate) fn client_socket() -> Result<UdpSocket> {
    let sock = proto::udp_socket("0.0.0.0:0".parse()?)?;
    sock.set_read_timeout(Some(Duration::from_millis(100)))?;
    Ok(sock)
}

pub(crate) fn list(link: &mut SrvLink, sock: &UdpSocket) -> Result<Vec<Device>> {
    link.request(sock, &Msg::List, Duration::from_secs(4), |m| match m {
        Msg::ListReply { devices } => Some(devices),
        _ => None,
    })
}

pub(crate) fn signup(sock: &UdpSocket, server: SocketAddr, id: &str, keys: &Keys) -> Result<()> {
    let mut link = SrvLink::new(server, id, account::signup_psk(), true);
    let msg = Msg::Signup { id: id.to_string(), auth: keys.auth };
    link.request(sock, &msg, Duration::from_secs(4), |m| match m {
        Msg::SignupOk => Some(Ok(())),
        Msg::Error { code: E_EXISTS } => {
            Some(Err(anyhow!("이미 있는 아이디입니다. 다른 아이디를 쓰거나 맞는 비밀번호로 로그인하세요")))
        }
        Msg::Error { .. } => Some(Err(anyhow!("서버가 가입을 받아들이지 않았습니다"))),
        _ => None,
    })??;
    println!("계정을 만들었습니다: {id}");
    Ok(())
}

fn login(opts: &AppOpts) -> Result<Login> {
    let name = opts.name.clone().unwrap_or_else(account::computer_name);
    if opts.id.is_none() && opts.server.is_none() {
        if let Some(cfg) = account::load_config() {
            let server_text = account::server_for_saved_login(&cfg.server, &account::preset_servers());
            if let (Some(keys), Ok(server), Some(device)) =
                (cfg.keys(), resolve_server(&server_text), account::unhex::<16>(&cfg.device))
            {
                return Ok(Login { server, id: cfg.id, keys, device, name });
            }
        }
    }
    let ask = |given: &Option<String>, text: &str| -> Result<String> {
        match given {
            Some(v) => Ok(v.clone()),
            None => prompt(text).filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("입력이 없습니다")),
        }
    };
    let server_text =
        ask(&opts.server.clone().or_else(account::preset_server), "계정 서버 주소(예: 1.2.3.4 또는 my.server.com): ")?;
    let server = resolve_server(&server_text)?;
    let id = account::normalize_id(&ask(&opts.id, "아이디: ")?)?;
    let interactive = opts.password.is_none();
    let password = match &opts.password {
        Some(p) => p.clone(),
        None => read_secret("비밀번호: ")?,
    };
    println!("열쇠를 만드는 중...");
    let keys = account::derive_keys(&id, &password)?;
    let sock = client_socket()?;
    let check = |sock: &UdpSocket| list(&mut SrvLink::new(server, &id, keys.auth, false), sock).map(|_| ());

    if opts.signup {
        signup(&sock, server, &id, &keys)?;
        check(&sock)?;
    } else if let Err(e) = check(&sock) {
        if !interactive {
            return Err(e);
        }
        println!("{e:#}");
        let answer = prompt("이 아이디로 새 계정을 만들까요? (y/N): ").unwrap_or_default();
        if !answer.eq_ignore_ascii_case("y") {
            return Err(e);
        }
        if read_secret("비밀번호 한 번 더: ")? != password {
            bail!("비밀번호가 서로 다릅니다");
        }
        signup(&sock, server, &id, &keys)?;
        check(&sock)?;
    }

    let device = account::random_id();
    if !opts.no_save {
        let cfg = Config {
            server: server_text,
            id: id.clone(),
            auth: account::hex(&keys.auth),
            e2e: account::hex(&keys.e2e),
            device: account::hex(&device),
        };
        account::save_config(&cfg)?;
        println!("로그인 정보를 저장했습니다(다음부터는 묻지 않습니다): {}", account::config_path().display());
    }
    Ok(Login { server, id, keys, device, name })
}

/// 이 PC를 켜 둔다(같은 아이디의 PC에서 연결할 수 있게).
fn spawn_host(opts: &AppOpts, login: &Login) -> std::thread::JoinHandle<()> {
    let host_opts = HostOpts {
        ctl: None,
        bind: "0.0.0.0:0".parse().unwrap(),
        code: None,
        account: Some(AccountHost {
            server: login.server,
            id: login.id.clone(),
            keys: login.keys.clone(),
            device: login.device,
            name: login.name.clone(),
        }),
        monitor: opts.monitor,
        scale: opts.scale,
        fps: opts.fps,
        mbps: opts.mbps,
        view_only: false,
        dry_input: opts.dry_input,
        software: opts.software,
        quiet: true,
        max_secs: None,
        channel: None,
    };
    std::thread::spawn(move || {
        if let Err(e) = host::run(host_opts) {
            println!("이 PC 화면 내보내기를 시작하지 못했습니다(다른 PC에 연결하는 것은 됩니다): {e:#}");
        }
    })
}

fn print_list(devices: &[Device], me: DevId) {
    println!();
    println!("== 내 PC 목록 ==");
    if devices.is_empty() {
        println!("  켜져 있는 PC가 없습니다");
    }
    for (i, d) in devices.iter().enumerate() {
        let note = if d.id == me {
            "  (이 PC)"
        } else if d.same_net {
            "  (같은 네트워크)"
        } else {
            ""
        };
        println!("  {}. {}{note}", i + 1, d.name);
    }
}

/// 번호나 이름으로 고른다.
fn pick<'a>(devices: &'a [Device], choice: &str, me: DevId) -> Option<&'a Device> {
    if let Some(d) = choice.parse::<usize>().ok().and_then(|n| devices.get(n.checked_sub(1)?)) {
        return Some(d);
    }
    devices.iter().find(|d| d.id != me && d.name.eq_ignore_ascii_case(choice))
}

fn menu(opts: &AppOpts, login: &Login) -> Result<()> {
    let sock = client_socket()?;
    let mut link = SrvLink::new(login.server, &login.id, login.keys.auth, false);
    let began = Instant::now();
    loop {
        if STOP.load(Ordering::SeqCst) {
            return Ok(());
        }
        let devices = list(&mut link, &sock)
            .map_err(|e| e.context("저장된 로그인 정보가 맞지 않으면 `skylane logout` 뒤 다시 로그인하세요"))?;
        if let Some(want) = &opts.connect {
            // 상대 PC가 막 켜졌을 수 있으니 목록에 나올 때까지 잠깐 기다린다.
            match pick(&devices, want, login.device) {
                Some(d) => return connect(opts, login, d),
                None if began.elapsed() < Duration::from_secs(6) => {
                    std::thread::sleep(Duration::from_millis(300));
                    continue;
                }
                None => {
                    print_list(&devices, login.device);
                    bail!("'{want}' PC가 목록에 없습니다");
                }
            }
        }
        // 방금 켠 이 PC가 서버에 등록될 때까지 잠깐 기다렸다가 목록을 보여준다.
        if !opts.no_host && !devices.iter().any(|d| d.id == login.device) && began.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        print_list(&devices, login.device);
        if opts.list {
            return Ok(());
        }
        let Some(choice) = prompt("연결할 번호(Enter: 새로고침, q: 종료): ") else {
            // 입력을 받을 수 없는 환경(창 없이 실행)에서는 이 PC를 켜 둔 채로 기다린다.
            if opts.no_host {
                return Ok(());
            }
            println!("입력을 받을 수 없어 이 PC를 켜 둔 채로 기다립니다. 종료는 Ctrl+C.");
            while !STOP.load(Ordering::SeqCst) && !opts.client.secs.is_some_and(|s| began.elapsed() >= Duration::from_secs(s)) {
                std::thread::sleep(Duration::from_millis(200));
            }
            return Ok(());
        };
        if choice.eq_ignore_ascii_case("q") {
            return Ok(());
        }
        if choice.is_empty() {
            continue;
        }
        match pick(&devices, &choice, login.device) {
            Some(d) if d.id == login.device => println!("그건 이 PC입니다"),
            Some(d) => {
                if let Err(e) = connect(opts, login, d) {
                    println!("연결 실패: {e:#}");
                }
            }
            None => println!("목록에 없는 번호입니다"),
        }
    }
}

/// 서버에 연결을 부탁해 상대의 주소를 받고, 그 주소들로 연결한다.
fn connect(opts: &AppOpts, login: &Login, dev: &Device) -> Result<()> {
    let sock = client_socket()?;
    let mut link = SrvLink::new(login.server, &login.id, login.keys.auth, false);
    let conn = account::random_id();
    let msg =
        Msg::Connect { target: dev.id, conn, name: login.name.clone(), locals: account::local_candidates(&sock, login.server) };
    let addrs = link.request(&sock, &msg, Duration::from_secs(5), |m| match m {
        Msg::Peer { conn: c, addrs } if c == conn => Some(Ok(addrs)),
        Msg::Error { code: E_OFFLINE } => Some(Err(anyhow!("'{}' PC가 지금 꺼져 있습니다", dev.name))),
        _ => None,
    })??;
    let route = Route {
        sock,
        // 상대가 서버와 같은 공유기 뒤에 있어 내부 주소만 받았으면 서버의 공인 IP로도 가 본다(직접 연결이 되게).
        direct: if opts.force_relay { Vec::new() } else { account::with_server_side(addrs, login.server) },
        relay: Some(Path::Relay { server: login.server, conn }),
        psk: account::peer_psk(&login.keys.e2e),
        label: dev.name.clone(),
    };
    client::run(route, opts.client.clone())
}
