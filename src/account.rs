//! 계정: 같은 아이디로 로그인한 PC끼리 서로를 찾고 연결한다.
//!
//! 비밀번호는 어디에도 보내지 않는다. 아이디와 비밀번호에서 열쇠 두 개를 만든다.
//! - 로그인 열쇠: 계정 서버와의 연결을 암호화하고 서로를 확인하는 데 쓴다. 서버도 이 열쇠를 안다.
//! - PC 열쇠: PC끼리의 연결에만 쓴다. 서버는 이 열쇠를 모르므로 서버가 화면을 보거나 조작할 수 없다.

use crate::proto::{self, Session};
#[cfg(windows)]
use anyhow::Context;
use anyhow::{Result, anyhow, bail};
#[cfg(windows)]
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use snow::HandshakeState;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const DEFAULT_SERVER_PORT: u16 = 47700;
pub type DevId = [u8; 16];

// 서버와 주고받는 메시지 종류(암호화된 안쪽 첫 바이트)
pub const S_REGISTER: u8 = 1;
pub const S_REGISTERED: u8 = 2;
pub const S_LIST: u8 = 3;
pub const S_LIST_REPLY: u8 = 4;
pub const S_CONNECT: u8 = 5;
pub const S_PEER: u8 = 6;
pub const S_INCOMING: u8 = 7;
pub const S_SIGNUP: u8 = 8;
pub const S_ERROR: u8 = 9;
pub const S_SIGNUP_OK: u8 = 10;
/// 서버가 보내는 것이 아니라, 로그인이 막 끝났음을 알리려고 `SrvLink::on_packet`이 만들어 돌려주는 값.
pub const S_READY: u8 = 0;

pub const E_OFFLINE: u8 = 1;
pub const E_EXISTS: u8 = 2;
pub const E_BAD: u8 = 3;

// ---------- 열쇠 ----------

#[derive(Clone)]
pub struct Keys {
    pub auth: [u8; 32],
    pub e2e: [u8; 32],
}

/// 아이디를 소문자로 맞추고 쓸 수 있는 글자인지 확인한다.
pub fn normalize_id(id: &str) -> Result<String> {
    let id = id.trim().to_lowercase();
    let ok = (3..=32).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c));
    if !ok {
        bail!("아이디는 영문, 숫자, . _ - @ 로 3~32자여야 합니다");
    }
    Ok(id)
}

/// 아이디와 비밀번호에서 열쇠를 만든다(Argon2id). 일부러 느리게 만들어 비밀번호 맞히기를 어렵게 한다.
pub fn derive_keys(id: &str, password: &str) -> Result<Keys> {
    if password.chars().count() < 8 {
        bail!("비밀번호는 8자 이상이어야 합니다");
    }
    let salt = Sha256::digest(format!("pc-remote/v1/salt/{id}").as_bytes());
    let mut out = [0u8; 64];
    argon2::Argon2::default()
        .hash_password_into(password.as_bytes(), &salt[..16], &mut out)
        .map_err(|e| anyhow!("열쇠를 만들지 못했습니다: {e}"))?;
    Ok(Keys { auth: out[..32].try_into().unwrap(), e2e: out[32..].try_into().unwrap() })
}

/// 가입용 연결에 쓰는 키. 시험용이라 가입 코드 없이 누구나 가입할 수 있어서 모두에게 같은 공개 키다.
pub fn signup_psk() -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"pc-remote/v1/signup/open");
    h.finalize().into()
}

/// 주소 파일(`skylane-address.txt`)에 적어 둔 서버 하나.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerChoice {
    /// `로컬=주소`처럼 적었을 때의 이름. 주소만 적은 옛 방식이면 빈 글자.
    pub name: String,
    pub addr: String,
}

/// 고를 수 있게 보여 주는 서버 수의 한도(로그인 화면의 고르는 막대에 들어갈 만큼).
const MAX_SERVER_CHOICES: usize = 4;

/// 주소 파일 내용을 읽는다. 빈 줄과 `#`으로 시작하는 줄은 건너뛴다.
/// - `이름=주소` 줄이 있으면 그 줄들이 골라 쓸 수 있는 서버다(예: `로컬=192.168.0.10:47700`, `외부=my.server.com:47700`).
/// - 없으면 예전처럼 첫 줄을 주소 하나로 쓴다. 이름 붙은 줄이 있으면 이름 없는 줄은 쓰지 않으므로,
///   옛 버전도 읽을 수 있게 첫 줄에 주소만 한 번 더 적어 둬도 된다.
pub fn parse_servers(text: &str) -> Vec<ServerChoice> {
    let mut named: Vec<ServerChoice> = Vec::new();
    let mut plain: Option<&str> = None;
    let lines = text.lines().map(|l| l.trim().trim_start_matches('\u{feff}').trim());
    for line in lines.filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let Some((name, addr)) = line.split_once('=') else {
            plain = plain.or(Some(line));
            continue;
        };
        let (name, addr) = (name.trim(), addr.trim());
        if addr.is_empty() || named.len() >= MAX_SERVER_CHOICES || named.iter().any(|s| s.addr == addr) {
            continue;
        }
        // 이름이 비었거나 깨졌으면(메모장에서 UTF-8이 아닌 방식으로 저장) 번호로 부른다.
        let name = if name.is_empty() || name.contains('\u{fffd}') {
            format!("서버 {}", named.len() + 1)
        } else {
            name.chars().take(12).collect()
        };
        if named.iter().all(|s| s.name != name) {
            named.push(ServerChoice { name, addr: addr.to_string() });
        }
    }
    match plain {
        Some(addr) if named.is_empty() => vec![ServerChoice { name: String::new(), addr: addr.to_string() }],
        _ => named,
    }
}

/// 실행 파일 옆 `skylane-address.txt`에 적어 둔 서버들. 파일이 없거나 비어 있으면 빈 목록.
/// 하나면 로그인 화면에서 주소를 묻지 않고, 둘 이상이면 그중에서 고르게 한다.
pub fn preset_servers() -> Vec<ServerChoice> {
    let path = config_path().with_file_name("skylane-address.txt");
    std::fs::read(path).map(|raw| parse_servers(&String::from_utf8_lossy(&raw))).unwrap_or_default()
}

/// 주소 파일의 첫 서버 주소.
pub fn preset_server() -> Option<String> {
    preset_servers().into_iter().next().map(|s| s.addr)
}

/// 저장해 둔 로그인으로 들어갈 때 쓸 서버 주소.
/// 주소 파일에 그 주소가 있으면 그대로 쓴다(지난번에 고른 서버). 파일은 있는데 그 주소가 없으면
/// 서버를 옮겨 파일을 고친 것이므로 파일의 첫 주소를 쓴다. 파일이 없으면 저장된 주소 그대로다.
/// 열쇠는 아이디와 비밀번호에서만 나오므로 주소가 바뀌어도 다시 로그인할 필요가 없다.
pub fn server_for_saved_login(saved: &str, servers: &[ServerChoice]) -> String {
    match servers.first() {
        Some(first) if servers.iter().all(|s| s.addr != saved) => first.addr.clone(),
        _ => saved.to_string(),
    }
}

/// PC끼리 연결할 때 쓰는 사전 공유 키.
pub fn peer_psk(e2e: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"pc-remote/v1/peer/");
    h.update(e2e);
    h.finalize().into()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn random_id() -> DevId {
    let mut id = [0u8; 16];
    rand::fill(&mut id[..]);
    id
}

pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into())
}

// ---------- 메시지 ----------

struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }
    fn id(&mut self) -> Option<DevId> {
        self.bytes(16).map(|b| b.try_into().unwrap())
    }
    fn str8(&mut self) -> Option<String> {
        let n = self.u8()? as usize;
        String::from_utf8(self.bytes(n)?.to_vec()).ok()
    }
    fn addrs(&mut self) -> Option<Vec<SocketAddr>> {
        let n = self.u8()? as usize;
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            let b = self.bytes(6)?;
            let ip = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
            v.push(SocketAddr::V4(SocketAddrV4::new(ip, u16::from_le_bytes([b[4], b[5]]))));
        }
        Some(v)
    }
}

fn put_str8(out: &mut Vec<u8>, s: &str) {
    let mut end = s.len().min(255);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    out.push(end as u8);
    out.extend_from_slice(&s.as_bytes()[..end]);
}

/// IPv4 주소만 싣는다(최대 8개).
fn put_addrs(out: &mut Vec<u8>, addrs: &[SocketAddr]) {
    let v4: Vec<&SocketAddrV4> =
        addrs.iter().filter_map(|a| if let SocketAddr::V4(a) = a { Some(a) } else { None }).take(8).collect();
    out.push(v4.len() as u8);
    for a in v4 {
        out.extend_from_slice(&a.ip().octets());
        out.extend_from_slice(&a.port().to_le_bytes());
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: DevId,
    pub hosting: bool,
    /// 요청한 PC와 같은 공인 IP에 있다(같은 공유기 아래일 가능성이 높다).
    pub same_net: bool,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    Register {
        device: DevId,
        hosting: bool,
        name: String,
        locals: Vec<SocketAddr>,
    },
    Registered {
        public: Vec<SocketAddr>,
    },
    List,
    ListReply {
        devices: Vec<Device>,
    },
    Connect {
        target: DevId,
        conn: [u8; 16],
        name: String,
        locals: Vec<SocketAddr>,
    },
    /// 연결할 상대의 주소 후보(클라이언트가 받는다).
    Peer {
        conn: [u8; 16],
        addrs: Vec<SocketAddr>,
    },
    /// 누가 연결하려 한다(호스트가 받는다).
    Incoming {
        conn: [u8; 16],
        name: String,
        addrs: Vec<SocketAddr>,
    },
    Signup {
        id: String,
        auth: [u8; 32],
    },
    SignupOk,
    Error {
        code: u8,
    },
    Ready,
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        match self {
            Msg::Register { device, hosting, name, locals } => {
                o.push(S_REGISTER);
                o.extend_from_slice(device);
                o.push(*hosting as u8);
                put_str8(&mut o, name);
                put_addrs(&mut o, locals);
            }
            Msg::Registered { public } => {
                o.push(S_REGISTERED);
                put_addrs(&mut o, public);
            }
            Msg::List => o.push(S_LIST),
            Msg::ListReply { devices } => {
                o.push(S_LIST_REPLY);
                o.push(devices.len().min(255) as u8);
                for d in devices.iter().take(255) {
                    o.extend_from_slice(&d.id);
                    o.push(d.hosting as u8 | (d.same_net as u8) << 1);
                    put_str8(&mut o, &d.name);
                }
            }
            Msg::Connect { target, conn, name, locals } => {
                o.push(S_CONNECT);
                o.extend_from_slice(target);
                o.extend_from_slice(conn);
                put_str8(&mut o, name);
                put_addrs(&mut o, locals);
            }
            Msg::Peer { conn, addrs } => {
                o.push(S_PEER);
                o.extend_from_slice(conn);
                put_addrs(&mut o, addrs);
            }
            Msg::Incoming { conn, name, addrs } => {
                o.push(S_INCOMING);
                o.extend_from_slice(conn);
                put_str8(&mut o, name);
                put_addrs(&mut o, addrs);
            }
            Msg::Signup { id, auth } => {
                o.push(S_SIGNUP);
                put_str8(&mut o, id);
                o.extend_from_slice(auth);
            }
            Msg::SignupOk => o.push(S_SIGNUP_OK),
            Msg::Error { code } => o.extend_from_slice(&[S_ERROR, *code]),
            Msg::Ready => o.push(S_READY),
        }
        o
    }

    pub fn decode(b: &[u8]) -> Option<Msg> {
        let mut r = Rd(b);
        Some(match r.u8()? {
            S_REGISTER => Msg::Register { device: r.id()?, hosting: r.u8()? != 0, name: r.str8()?, locals: r.addrs()? },
            S_REGISTERED => Msg::Registered { public: r.addrs()? },
            S_LIST => Msg::List,
            S_LIST_REPLY => {
                let n = r.u8()?;
                let mut devices = Vec::new();
                for _ in 0..n {
                    let (id, flags) = (r.id()?, r.u8()?);
                    devices.push(Device { id, hosting: flags & 1 != 0, same_net: flags & 2 != 0, name: r.str8()? });
                }
                Msg::ListReply { devices }
            }
            S_CONNECT => Msg::Connect { target: r.id()?, conn: r.id()?, name: r.str8()?, locals: r.addrs()? },
            S_PEER => Msg::Peer { conn: r.id()?, addrs: r.addrs()? },
            S_INCOMING => Msg::Incoming { conn: r.id()?, name: r.str8()?, addrs: r.addrs()? },
            S_SIGNUP => Msg::Signup { id: r.str8()?, auth: r.bytes(32)?.try_into().unwrap() },
            S_SIGNUP_OK => Msg::SignupOk,
            S_ERROR => Msg::Error { code: r.u8()? },
            S_READY => Msg::Ready,
            _ => return None,
        })
    }
}

// ---------- 서버와의 연결 ----------

/// 계정 서버와의 암호화된 연결. 소켓은 밖에서 쥐고 있고, 받은 패킷을 넘겨받아 처리한다
/// (같은 소켓으로 PC끼리의 패킷도 오가기 때문이다).
pub struct SrvLink {
    pub server: SocketAddr,
    id: String,
    psk: [u8; 32],
    signup: bool,
    hs: Option<(HandshakeState, Instant)>,
    sess: Option<Session>,
    last_rx: Instant,
}

impl SrvLink {
    /// `signup`이면 가입용 연결이다. 이때 `psk`는 가입 코드에서 만든 키다.
    pub fn new(server: SocketAddr, id: &str, psk: [u8; 32], signup: bool) -> Self {
        SrvLink { server, id: id.to_string(), psk, signup, hs: None, sess: None, last_rx: Instant::now() }
    }

    pub fn is_ready(&self) -> bool {
        self.sess.is_some()
    }

    /// 자주 부른다. 연결이 없거나 끊긴 것 같으면 로그인 요청을 다시 보낸다.
    pub fn tick(&mut self, sock: &UdpSocket) {
        if self.sess.is_some() {
            if self.last_rx.elapsed() < Duration::from_secs(20) {
                return;
            }
            self.sess = None;
        }
        if self.hs.as_ref().is_some_and(|(_, sent)| sent.elapsed() < Duration::from_millis(700)) {
            return;
        }
        let Ok(mut hs) = proto::srv_initiator(&self.psk) else { return };
        let mut pkt = vec![proto::T_SRV_HELLO, self.signup as u8];
        put_str8(&mut pkt, &self.id);
        let at = pkt.len();
        pkt.resize(at + 128, 0);
        let Ok(n) = hs.write_message(&[proto::VERSION], &mut pkt[at..]) else { return };
        pkt.truncate(at + n);
        let _ = sock.send_to(&pkt, self.server);
        self.hs = Some((hs, Instant::now()));
    }

    /// 서버에서 온 패킷을 처리한다. 안쪽 메시지가 있으면 돌려준다. 로그인이 막 끝났으면 `Msg::Ready`.
    pub fn on_packet(&mut self, data: &[u8]) -> Option<Msg> {
        match *data.first()? {
            proto::T_SRV_WELCOME => {
                let (mut hs, _) = self.hs.take()?;
                let mut payload = [0u8; 64];
                hs.read_message(&data[1..], &mut payload).ok()?;
                self.sess = Session::with_tag(hs, proto::T_SRV_DATA).ok();
                self.last_rx = Instant::now();
                self.sess.as_ref().map(|_| Msg::Ready)
            }
            proto::T_SRV_DATA => {
                let mut plain = Vec::new();
                self.sess.as_mut()?.open(data, &mut plain).ok()?;
                self.last_rx = Instant::now();
                Msg::decode(&plain)
            }
            _ => None,
        }
    }

    pub fn send(&mut self, sock: &UdpSocket, msg: &Msg) -> bool {
        let Some(sess) = &mut self.sess else { return false };
        let mut pkt = Vec::new();
        sess.seal(&msg.encode(), &mut pkt).is_ok() && sock.send_to(&pkt, self.server).is_ok()
    }

    /// 요청을 보내고 `accept`가 고른 응답이 올 때까지 기다린다(필요하면 로그인부터 한다).
    /// 소켓에는 짧은 읽기 제한 시간이 걸려 있어야 한다.
    pub fn request<T>(
        &mut self,
        sock: &UdpSocket,
        msg: &Msg,
        wait: Duration,
        mut accept: impl FnMut(Msg) -> Option<T>,
    ) -> Result<T> {
        let until = Instant::now() + wait;
        let mut buf = [0u8; 2048];
        let mut last_send: Option<Instant> = None;
        while Instant::now() < until && !crate::STOP.load(std::sync::atomic::Ordering::SeqCst) {
            self.tick(sock);
            if self.is_ready() && last_send.is_none_or(|t| t.elapsed() >= Duration::from_millis(600)) {
                self.send(sock, msg);
                last_send = Some(Instant::now());
            }
            let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
            if from != self.server {
                continue;
            }
            match self.on_packet(&buf[..n]) {
                Some(Msg::Ready) => last_send = None,
                Some(m) => {
                    if let Some(v) = accept(m) {
                        return Ok(v);
                    }
                }
                None => {}
            }
        }
        if self.is_ready() {
            bail!("서버({})가 요청에 답하지 않습니다", self.server)
        }
        if self.signup {
            bail!("서버({})에 연결하지 못했습니다. 서버 주소를 확인하세요", self.server)
        }
        bail!("서버({})에 로그인하지 못했습니다. 서버 주소, 아이디, 비밀번호를 확인하세요", self.server)
    }
}

/// 이 PC가 `server` 쪽으로 나갈 때 쓰는 내부 주소. `sock`의 포트를 붙여 돌려준다.
pub fn local_candidates(sock: &UdpSocket, server: SocketAddr) -> Vec<SocketAddr> {
    let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
    let probe = || -> std::io::Result<SocketAddr> {
        let s = UdpSocket::bind("0.0.0.0:0")?;
        s.connect(server)?;
        s.local_addr()
    };
    match probe() {
        Ok(a) if port != 0 && !a.ip().is_unspecified() => vec![SocketAddr::new(a.ip(), port)],
        _ => Vec::new(),
    }
}

/// 공유기 안쪽에서만 쓰는 주소(사설, 자기 자신, 자동 할당)인가.
fn is_inner(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_loopback() || ip.is_link_local()
}

/// 서버가 알려 준 상대 주소(`addrs`)에, 서버와 같은 공유기 뒤에 있는 상대를 밖에서 찾아갈 후보 주소를 더한다.
///
/// 상대 PC가 계정 서버와 같은 PC(또는 같은 내부망)에 있고 서버에 내부 주소로 로그인하면, 서버에는 그 PC의 내부 주소만
/// 보인다. 그러면 밖에 있는 쪽은 갈 수 없는 내부 주소만 받아 직접 연결이 늘 실패하고 서버 중계로 갔다.
/// 내가 서버에 공인 주소로 닿아 있는데 받은 주소가 모두 내부 주소라면 상대는 서버와 같은 공유기 뒤에 있는 것이므로,
/// '서버의 공인 IP + 상대의 포트'도 가 본다. 상대가 내 쪽으로 길을 내는 패킷을 보내면 공유기가 보통 같은 포트로
/// 내보내서 이 주소로 길이 난다. 공유기가 포트를 바꾸면 안 되고, 그때는 전처럼 중계로 간다.
pub fn with_server_side(addrs: Vec<SocketAddr>, server: SocketAddr) -> Vec<SocketAddr> {
    let SocketAddr::V4(srv) = server else { return addrs };
    let inner_only = !addrs.is_empty() && addrs.iter().all(|a| matches!(a, SocketAddr::V4(a) if is_inner(*a.ip())));
    if is_inner(*srv.ip()) || !inner_only {
        return addrs;
    }
    let mut out = addrs.clone();
    for a in &addrs {
        let cand = SocketAddr::V4(SocketAddrV4::new(*srv.ip(), a.port()));
        if cand != server && !out.contains(&cand) {
            out.push(cand);
        }
    }
    out
}

// ---------- 저장 ----------

/// 로그인 정보. 비밀번호는 저장하지 않고 열쇠만 저장한다. 파일은 Windows 사용자 계정에 묶어 암호화한다(DPAPI).
#[cfg(windows)]
#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    pub server: String,
    pub id: String,
    pub auth: String,
    pub e2e: String,
    pub device: String,
}

#[cfg(windows)]
impl Config {
    pub fn keys(&self) -> Option<Keys> {
        Some(Keys { auth: unhex(&self.auth)?, e2e: unhex(&self.e2e)? })
    }
}

/// 이름이 pc-remote였을 때 만든 파일을 새 이름으로 옮긴다(새 이름 파일이 이미 있으면 건드리지 않는다).
#[cfg(windows)]
pub fn migrate_legacy_files() {
    let Some(dir) = config_path().parent().map(std::path::Path::to_path_buf) else { return };
    for (old, new) in [
        ("pc-remote.cfg", "skylane.cfg"),
        ("pc-remote-ui.json", "skylane-ui.json"),
        ("pc-remote-server.json", "skylane-server.json"),
        ("pc-remote-address.txt", "skylane-address.txt"),
    ] {
        let (from, to) = (dir.join(old), dir.join(new));
        if from.exists() && !to.exists() {
            let _ = std::fs::rename(from, to);
        }
    }
}

/// 실행 파일 옆의 `skylane.cfg`.
pub fn config_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("skylane"));
    exe.with_file_name("skylane.cfg")
}

#[cfg(windows)]
fn dpapi(data: &[u8], protect: bool) -> Result<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData};
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if protect {
            CryptProtectData(&input, windows::core::PCWSTR::null(), None, None, None, 0, &mut out)?;
        } else {
            CryptUnprotectData(&input, None, None, None, None, 0, &mut out)?;
        }
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(out.pbData as *mut _)));
        Ok(v)
    }
}

#[cfg(windows)]
pub fn load_config() -> Option<Config> {
    let raw = std::fs::read(config_path()).ok()?;
    let plain = dpapi(&raw, false).ok()?;
    serde_json::from_slice(&plain).ok()
}

#[cfg(windows)]
pub fn save_config(cfg: &Config) -> Result<()> {
    let path = config_path();
    let enc = dpapi(&serde_json::to_vec(cfg)?, true).context("로그인 정보를 암호화하지 못했습니다")?;
    std::fs::write(&path, enc).with_context(|| format!("{} 저장", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_file_one_or_many() {
        let c = |name: &str, addr: &str| ServerChoice { name: name.into(), addr: addr.into() };
        // 옛 방식: 첫 줄이 주소 하나(BOM, 빈 줄, 주석은 건너뛴다).
        assert_eq!(
            parse_servers("\u{feff}# 서버\r\n\r\n my.server.com:47700 \r\n다음 줄\r\n"),
            vec![c("", "my.server.com:47700")]
        );
        assert!(parse_servers("").is_empty() && parse_servers("# 주석만\n").is_empty());
        // 이름을 붙이면 골라 쓴다. 옛 버전용으로 첫 줄에 주소만 적어 둔 것은 쓰지 않는다.
        let two = parse_servers("192.168.0.10:47700\n로컬 = 192.168.0.10:47700\n외부=my.server.com:47700\n");
        assert_eq!(two, vec![c("로컬", "192.168.0.10:47700"), c("외부", "my.server.com:47700")]);
        // 같은 주소나 같은 이름을 또 적은 줄, 주소가 빈 줄은 버리고, 이름이 없으면 번호로 부른다.
        let odd = parse_servers("=1.1.1.1\n로컬=1.1.1.1\n외부=\n서버 1=2.2.2.2\n밖=3.3.3.3\n");
        assert_eq!(odd, vec![c("서버 1", "1.1.1.1"), c("밖", "3.3.3.3")]);
        assert_eq!(parse_servers("a=1\nb=2\nc=3\nd=4\ne=5\n").len(), MAX_SERVER_CHOICES);

        // 저장된 주소가 파일에 있으면 그대로(지난번에 고른 것), 없으면 파일의 첫 주소, 파일이 없으면 저장된 그대로.
        assert_eq!(server_for_saved_login("my.server.com:47700", &two), "my.server.com:47700");
        assert_eq!(server_for_saved_login("192.168.0.99:47700", &two), "192.168.0.10:47700");
        assert_eq!(server_for_saved_login("192.168.0.99:47700", &[]), "192.168.0.99:47700");
    }

    #[test]
    fn keys_depend_on_id_and_password() {
        let a = derive_keys("alice", "correct horse").unwrap();
        let b = derive_keys("alice", "correct horse").unwrap();
        assert_eq!((a.auth, a.e2e), (b.auth, b.e2e));
        assert_ne!(a.auth, a.e2e);
        assert_ne!(a.auth, derive_keys("alice", "correct horsf").unwrap().auth);
        assert_ne!(a.auth, derive_keys("alicf", "correct horse").unwrap().auth);
        assert!(derive_keys("alice", "short").is_err());
        assert_eq!(normalize_id("  Alice@Home ").unwrap(), "alice@home");
        assert!(normalize_id("a b").is_err() && normalize_id("ab").is_err());
    }

    #[test]
    fn messages_roundtrip() {
        let a: SocketAddr = "192.168.0.7:5000".parse().unwrap();
        let b: SocketAddr = "203.0.113.9:61000".parse().unwrap();
        let msgs = vec![
            Msg::Register { device: [1; 16], hosting: true, name: "거실 PC".into(), locals: vec![a] },
            Msg::Registered { public: vec![b] },
            Msg::List,
            Msg::ListReply {
                devices: vec![
                    Device { id: [1; 16], hosting: true, same_net: true, name: "거실 PC".into() },
                    Device { id: [2; 16], hosting: false, same_net: false, name: "OFFICE".into() },
                ],
            },
            Msg::Connect { target: [2; 16], conn: [3; 16], name: "노트북".into(), locals: vec![a] },
            Msg::Peer { conn: [3; 16], addrs: vec![b, a] },
            Msg::Incoming { conn: [3; 16], name: "노트북".into(), addrs: vec![b, a] },
            Msg::Signup { id: "alice".into(), auth: [5; 32] },
            Msg::SignupOk,
            Msg::Error { code: E_OFFLINE },
        ];
        for m in msgs {
            assert_eq!(Msg::decode(&m.encode()), Some(m));
        }
        assert_eq!(Msg::decode(&[S_PEER, 1, 2]), None, "잘린 메시지는 버린다");
        // 상대가 서버와 같은 공유기 뒤에 있어 내부 주소만 받았으면 '서버 공인 IP + 상대 포트'를 더한다.
        let srv: SocketAddr = "203.0.113.50:47700".parse().unwrap();
        let cand: SocketAddr = "203.0.113.50:5000".parse().unwrap();
        assert_eq!(with_server_side(vec![a], srv), vec![a, cand]);
        assert_eq!(with_server_side(vec![a, a], srv), vec![a, a, cand], "같은 후보는 한 번만");
        assert_eq!(with_server_side(vec![b, a], srv), vec![b, a], "상대의 공인 주소를 알면 그대로");
        assert!(with_server_side(Vec::new(), srv).is_empty());
        let lan_srv: SocketAddr = "192.168.0.2:47700".parse().unwrap();
        assert_eq!(with_server_side(vec![a], lan_srv), vec![a], "서버에 내부 주소로 닿아 있으면 그대로");
        let same_port: SocketAddr = "192.168.0.7:47700".parse().unwrap();
        assert_eq!(with_server_side(vec![same_port], srv), vec![same_port], "서버 자신의 주소는 후보가 아니다");
        assert_eq!(unhex::<4>(&hex(&[0, 1, 0xab, 0xff])), Some([0, 1, 0xab, 0xff]));
    }

    #[cfg(windows)]
    #[test]
    fn config_survives_encryption() {
        let cfg =
            Config { server: "s:1".into(), id: "alice".into(), auth: hex(&[1; 32]), e2e: hex(&[2; 32]), device: hex(&[3; 16]) };
        let enc = dpapi(&serde_json::to_vec(&cfg).unwrap(), true).unwrap();
        assert!(!enc.windows(5).any(|w| w == b"alice"), "저장되는 내용에 아이디가 그대로 보이면 안 된다");
        let back: Config = serde_json::from_slice(&dpapi(&enc, false).unwrap()).unwrap();
        assert_eq!((back.id.as_str(), back.keys().unwrap().e2e), ("alice", [2; 32]));
    }
}
