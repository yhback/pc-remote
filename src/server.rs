//! 계정 서버: 로그인한 PC들을 기억하고, 같은 아이디의 PC끼리 서로를 찾아 연결하게 돕는다.
//!
//! 하는 일은 세 가지다.
//! 1. 로그인 확인과 켜져 있는 PC 목록 알려주기
//! 2. 연결하려는 두 PC에게 서로의 주소를 알려주기(공유기 뒤에서도 직접 연결되게)
//! 3. 직접 연결이 안 될 때 패킷을 대신 전달하기(중계). 내용은 PC끼리 암호화되어 있어 서버는 못 읽는다.

use crate::STOP;
use crate::account::{self, DevId, Device, E_BAD, E_EXISTS, E_OFFLINE, Msg};
use crate::proto::{self, Session};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::net::{IpAddr, SocketAddr, UdpSocket};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// 화면 쪽(GUI)이 서버를 끄고 상태를 읽을 때 쓴다.
#[derive(Default)]
pub struct ServerCtl {
    /// 켜면 이 서버만 끝낸다(프로그램 전체 종료는 `STOP`).
    pub stop: AtomicBool,
    /// 받을 준비가 됐다.
    pub ready: AtomicBool,
    pub port: AtomicU16,
    pub accounts: AtomicUsize,
    /// 지금 켜져 있는 PC 수.
    pub online: AtomicUsize,
}

pub struct ServerOpts {
    pub ctl: Option<Arc<ServerCtl>>,
    pub bind: SocketAddr,
    /// 계정 파일 경로. None이면 실행 파일 옆의 `skylane-server.json`.
    pub data: Option<PathBuf>,
    pub secs: Option<u64>,
}

/// 파일에 저장하는 내용. 로그인 열쇠가 들어 있으므로 이 파일은 남에게 보이면 안 된다.
#[derive(Serialize, Deserialize, Default)]
struct Store {
    /// 아이디 -> 로그인 열쇠(16진수)
    accounts: BTreeMap<String, String>,
}

struct Dev {
    id: DevId,
    hosting: bool,
    name: String,
    locals: Vec<SocketAddr>,
}

struct Sess {
    /// None이면 가입용 연결이다(가입 요청만 받는다).
    account: Option<String>,
    sess: Session,
    hello: Vec<u8>,
    reply: Vec<u8>,
    last: Instant,
    dev: Option<Dev>,
}

struct Route {
    a: SocketAddr,
    b: SocketAddr,
    last: Instant,
    bytes: u64,
}

const SESSION_IDLE: Duration = Duration::from_secs(30);
const ROUTE_IDLE: Duration = Duration::from_secs(60);
const HELLO_PER_SEC: u32 = 10;

struct Server {
    sock: UdpSocket,
    path: PathBuf,
    store: Store,
    sessions: HashMap<SocketAddr, Sess>,
    routes: HashMap<[u8; 16], Route>,
    hello_rate: HashMap<IpAddr, (Instant, u32)>,
}

pub fn run(opts: ServerOpts) -> Result<()> {
    let ctl = opts.ctl.clone().unwrap_or_default();
    let path = opts.data.unwrap_or_else(|| account::config_path().with_file_name("skylane-server.json"));
    let store: Store = match std::fs::read(&path) {
        Ok(raw) => serde_json::from_slice(&raw).with_context(|| format!("{} 형식이 잘못되었습니다", path.display()))?,
        Err(e) if e.kind() == ErrorKind::NotFound => Store::default(),
        Err(e) => return Err(e).with_context(|| format!("{} 읽기", path.display())),
    };
    let sock = proto::udp_socket(opts.bind)?;
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut srv = Server { sock, path, store, sessions: HashMap::new(), routes: HashMap::new(), hello_rate: HashMap::new() };
    srv.save()?;
    ctl.port.store(srv.sock.local_addr()?.port(), Ordering::Relaxed);
    ctl.accounts.store(srv.store.accounts.len(), Ordering::Relaxed);
    ctl.ready.store(true, Ordering::Relaxed);

    println!("== Skylane 계정 서버 ==");
    println!("포트: UDP {}", srv.sock.local_addr()?.port());
    println!("계정 파일: {} (계정 {}개)", srv.path.display(), srv.store.accounts.len());
    println!("시험용: 누구나 아이디와 비밀번호만으로 가입할 수 있습니다. 종료는 Ctrl+C.");

    let start = Instant::now();
    let mut last_sweep = Instant::now();
    let mut buf = [0u8; 2048];
    while !STOP.load(Ordering::SeqCst) && !ctl.stop.load(Ordering::SeqCst) {
        if opts.secs.is_some_and(|s| start.elapsed() >= Duration::from_secs(s)) {
            break;
        }
        if last_sweep.elapsed() >= Duration::from_secs(1) {
            srv.sweep();
            last_sweep = Instant::now();
            ctl.accounts.store(srv.store.accounts.len(), Ordering::Relaxed);
            ctl.online
                .store(srv.sessions.values().filter(|s| s.dev.as_ref().is_some_and(|d| d.hosting)).count(), Ordering::Relaxed);
        }
        let Ok((n, from)) = srv.sock.recv_from(&mut buf) else { continue };
        let data = &buf[..n];
        match data.first() {
            Some(&proto::T_RELAY) => srv.relay(from, data),
            Some(&proto::T_SRV_DATA) => srv.on_data(from, data),
            Some(&proto::T_SRV_HELLO) => srv.on_hello(from, data),
            _ => {}
        }
    }
    ctl.ready.store(false, Ordering::Relaxed);
    println!("서버 종료");
    Ok(())
}

impl Server {
    fn save(&self) -> Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(&self.store)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        opts.mode(0o600);
        opts.open(&tmp).and_then(|mut file| file.write_all(&data)).with_context(|| format!("{} 저장", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("{} 저장", self.path.display()))
    }

    fn sweep(&mut self) {
        self.sessions.retain(|addr, s| {
            let keep = s.last.elapsed() < SESSION_IDLE;
            if let (false, Some(d), Some(acc)) = (keep, &s.dev, &s.account) {
                println!("꺼짐: {acc} / {} ({addr})", d.name);
            }
            keep
        });
        self.routes.retain(|_, r| {
            let keep = r.last.elapsed() < ROUTE_IDLE;
            if !keep && r.bytes > 0 {
                println!("중계 끝: {} <-> {} ({:.1}MB)", r.a, r.b, r.bytes as f64 / 1e6);
            }
            keep
        });
        self.hello_rate.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(5));
    }

    fn relay(&mut self, from: SocketAddr, data: &[u8]) {
        if data.len() < 18 {
            return;
        }
        let conn: [u8; 16] = data[1..17].try_into().unwrap();
        let Some(r) = self.routes.get_mut(&conn) else { return };
        let to = if from == r.a {
            r.b
        } else if from == r.b {
            r.a
        } else {
            return;
        };
        if r.bytes == 0 {
            println!("중계 시작: {} <-> {}", r.a, r.b);
        }
        r.last = Instant::now();
        r.bytes += data.len() as u64;
        let _ = self.sock.send_to(data, to);
    }

    fn on_hello(&mut self, from: SocketAddr, data: &[u8]) {
        // 응답이 사라져 같은 요청이 다시 온 경우: 같은 응답을 다시 보낸다.
        if let Some(s) = self.sessions.get(&from) {
            if s.hello == data {
                let _ = self.sock.send_to(&s.reply, from);
                return;
            }
        }
        // 비밀번호 맞히기를 늦추려고 주소마다 초당 요청 수를 제한한다.
        let rate = self.hello_rate.entry(from.ip()).or_insert((Instant::now(), 0));
        if rate.0.elapsed() > Duration::from_secs(1) {
            *rate = (Instant::now(), 0);
        }
        rate.1 += 1;
        if rate.1 > HELLO_PER_SEC {
            return;
        }
        let Some((signup, id, noise)) = parse_hello(data) else { return };
        // 없는 아이디나 틀린 비밀번호에는 아무 답도 하지 않는다(어느 쪽인지 알려주지 않는다).
        let (psk, account) = if signup {
            (account::signup_psk(), None)
        } else {
            let Some(auth) = self.store.accounts.get(&id).and_then(|h| account::unhex::<32>(h)) else { return };
            (auth, Some(id))
        };
        let Ok(mut hs) = proto::srv_responder(&psk) else { return };
        let mut payload = [0u8; 64];
        if !matches!(hs.read_message(noise, &mut payload), Ok(n) if n >= 1 && payload[0] == proto::VERSION) {
            return;
        }
        let mut reply = vec![0u8; 200];
        reply[0] = proto::T_SRV_WELCOME;
        let Ok(n) = hs.write_message(&[proto::VERSION], &mut reply[1..]) else { return };
        reply.truncate(1 + n);
        let Ok(sess) = Session::with_tag(hs, proto::T_SRV_DATA) else { return };
        let _ = self.sock.send_to(&reply, from);
        self.sessions.insert(from, Sess { account, sess, hello: data.to_vec(), reply, last: Instant::now(), dev: None });
    }

    fn send(&mut self, to: SocketAddr, msg: &Msg) {
        let Some(s) = self.sessions.get_mut(&to) else { return };
        let mut pkt = Vec::new();
        if s.sess.seal(&msg.encode(), &mut pkt).is_ok() {
            let _ = self.sock.send_to(&pkt, to);
        }
    }

    fn on_data(&mut self, from: SocketAddr, data: &[u8]) {
        let Some(s) = self.sessions.get_mut(&from) else { return };
        let mut plain = Vec::new();
        if s.sess.open(data, &mut plain).is_err() {
            return;
        }
        s.last = Instant::now();
        let account = s.account.clone();
        let Some(msg) = Msg::decode(&plain) else { return };
        match (account, msg) {
            (None, Msg::Signup { id, auth }) => {
                let reply = match account::normalize_id(&id) {
                    Err(_) => Msg::Error { code: E_BAD },
                    Ok(id) => match self.store.accounts.get(&id) {
                        // 같은 요청이 다시 온 경우는 성공으로 답한다.
                        Some(old) if *old == account::hex(&auth) => Msg::SignupOk,
                        Some(_) => Msg::Error { code: E_EXISTS },
                        None => {
                            self.store.accounts.insert(id.clone(), account::hex(&auth));
                            match self.save() {
                                Ok(()) => {
                                    println!("가입: {id} ({from})");
                                    Msg::SignupOk
                                }
                                Err(e) => {
                                    println!("계정 파일을 저장하지 못했습니다: {e:#}");
                                    self.store.accounts.remove(&id);
                                    Msg::Error { code: E_BAD }
                                }
                            }
                        }
                    },
                };
                self.send(from, &reply);
            }
            (Some(acc), Msg::Register { device, hosting, name, locals }) => {
                let s = self.sessions.get_mut(&from).unwrap();
                if s.dev.is_none() {
                    println!("켜짐: {acc} / {name} ({from})");
                }
                s.dev = Some(Dev { id: device, hosting, name, locals });
                self.send(from, &Msg::Registered { public: vec![from] });
            }
            (Some(acc), Msg::List) => {
                let mut devices: Vec<Device> = self
                    .sessions
                    .iter()
                    .filter(|(_, s)| s.account.as_deref() == Some(acc.as_str()))
                    .filter_map(|(addr, s)| {
                        let d = s.dev.as_ref()?;
                        Some(Device { id: d.id, hosting: d.hosting, same_net: addr.ip() == from.ip(), name: d.name.clone() })
                    })
                    .collect();
                devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
                devices.dedup_by(|a, b| a.id == b.id);
                self.send(from, &Msg::ListReply { devices });
            }
            (Some(acc), Msg::Connect { target, conn, name, locals }) => {
                let host = self.sessions.iter().find_map(|(addr, s)| {
                    let d = s.dev.as_ref()?;
                    let ok = s.account.as_deref() == Some(acc.as_str()) && d.id == target && d.hosting;
                    ok.then(|| (*addr, d.locals.clone(), d.name.clone()))
                });
                let Some((host_addr, host_locals, host_name)) = host else {
                    self.send(from, &Msg::Error { code: E_OFFLINE });
                    return;
                };
                if !self.routes.contains_key(&conn) {
                    println!("연결 주선: {acc} / {name} -> {host_name}");
                }
                self.routes.insert(conn, Route { a: from, b: host_addr, last: Instant::now(), bytes: 0 });
                // 같은 공유기 아래로 보이면 내부 주소를 먼저 시도하게 한다.
                let order = |public: SocketAddr, locals: Vec<SocketAddr>| -> Vec<SocketAddr> {
                    let mut v = if from.ip() == host_addr.ip() { locals.clone() } else { vec![public] };
                    v.extend(if from.ip() == host_addr.ip() { vec![public] } else { locals });
                    v.dedup();
                    v
                };
                self.send(host_addr, &Msg::Incoming { conn, name, addrs: order(from, locals) });
                self.send(from, &Msg::Peer { conn, addrs: order(host_addr, host_locals) });
            }
            _ => {}
        }
    }
}

/// [T_SRV_HELLO, 가입 여부, 아이디 길이, 아이디, 연결 수립 메시지]
fn parse_hello(data: &[u8]) -> Option<(bool, String, &[u8])> {
    let signup = *data.get(1)? != 0;
    let n = *data.get(2)? as usize;
    let id = std::str::from_utf8(data.get(3..3 + n)?).ok()?.to_string();
    Some((signup, id, &data[3 + n..]))
}
