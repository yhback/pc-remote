//! 계정 서버: 로그인한 PC들을 기억하고, 같은 아이디의 PC끼리 서로를 찾아 연결하게 돕는다.
//!
//! 하는 일은 세 가지다.
//! 1. 로그인 확인과 켜져 있는 PC 목록 알려주기
//! 2. 연결하려는 두 PC에게 서로의 주소를 알려주기(공유기 뒤에서도 직접 연결되게)
//! 3. 직접 연결이 안 될 때 패킷을 대신 전달하기(중계). 내용은 PC끼리 암호화되어 있어 서버는 못 읽는다.

use crate::STOP;
use crate::account::{self, DevId, Device, E_BAD, E_EXISTS, E_OFFLINE, Msg};
use crate::proto::{self, Session};
#[cfg(unix)]
use crate::store_db;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::collections::BTreeSet;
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
    /// 계정을 DB에 둘 때: 이 파일은 DB에서 읽은 목록의 사본이다. 사본의 계정은 DB로 다시 옮겨 넣지 않는다
    /// (DB에서 지운 계정이 되살아나지 않게).
    #[cfg(unix)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    db_copy: bool,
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
    /// 계정을 DB에 두고 관리할 때만 있다(환경변수 `DB_HOST`). 없으면 계정 파일만 쓴다.
    #[cfg(unix)]
    db: Option<store_db::Db>,
    /// DB에서 계정 목록을 한 번이라도 읽었다.
    #[cfg(unix)]
    db_loaded: bool,
    /// DB에 가입을 쓰는 중인 연결. 답하기 전에 같은 요청이 다시 와도 한 번만 쓴다.
    #[cfg(unix)]
    signing: BTreeSet<SocketAddr>,
}

pub fn run(opts: ServerOpts) -> Result<()> {
    let ctl = opts.ctl.clone().unwrap_or_default();
    let path = opts.data.unwrap_or_else(|| account::config_path().with_file_name("skylane-server.json"));
    let store: Store = match std::fs::read(&path) {
        Ok(raw) => serde_json::from_slice(&raw).with_context(|| format!("{} 형식이 잘못되었습니다", path.display()))?,
        Err(e) if e.kind() == ErrorKind::NotFound => Store::default(),
        Err(e) => return Err(e).with_context(|| format!("{} 읽기", path.display())),
    };
    #[cfg(unix)]
    let mut store = store;
    let sock = proto::udp_socket(opts.bind)?;
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    #[cfg(unix)]
    let db = start_db(&mut store)?;
    let mut srv = Server {
        sock,
        path,
        store,
        sessions: HashMap::new(),
        routes: HashMap::new(),
        hello_rate: HashMap::new(),
        #[cfg(unix)]
        db,
        #[cfg(unix)]
        db_loaded: false,
        #[cfg(unix)]
        signing: BTreeSet::new(),
    };
    srv.save()?;
    ctl.port.store(srv.sock.local_addr()?.port(), Ordering::Relaxed);
    ctl.accounts.store(srv.store.accounts.len(), Ordering::Relaxed);
    ctl.ready.store(true, Ordering::Relaxed);

    println!("== Skylane 계정 서버 ==");
    println!("포트: UDP {}", srv.sock.local_addr()?.port());
    println!("계정 파일: {} (계정 {}개)", srv.path.display(), srv.store.accounts.len());
    #[cfg(unix)]
    {
        if let Some(db) = &srv.db {
            println!("계정 관리: DB {} (계정 파일은 DB에서 읽은 목록의 사본으로 둡니다)", db.target);
        }
    }
    println!("시험용: 누구나 아이디와 비밀번호만으로 가입할 수 있습니다. 종료는 Ctrl+C.");

    let start = Instant::now();
    let mut last_sweep = Instant::now();
    let mut buf = [0u8; 2048];
    while !STOP.load(Ordering::SeqCst) && !ctl.stop.load(Ordering::SeqCst) {
        if opts.secs.is_some_and(|s| start.elapsed() >= Duration::from_secs(s)) {
            break;
        }
        #[cfg(unix)]
        srv.poll_db();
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

/// 환경변수에 DB 접속 정보가 있으면 DB 일을 맡을 스레드를 띄운다.
#[cfg(unix)]
fn start_db(store: &mut Store) -> Result<Option<store_db::Db>> {
    let Some(config) = store_db::DbConfig::from_env()? else {
        // 파일만 쓰는 서버다(또는 그리로 돌아왔다): 이제 이 파일이 사본이 아니라 원본이다.
        store.db_copy = false;
        return Ok(None);
    };
    // 파일만 쓰던 서버의 계정은 DB로 한 번 옮긴다. 형식이 맞지 않는 것은 옮기지 않는다.
    let mut from_file = BTreeMap::new();
    if !store.db_copy {
        for (id, key) in &store.accounts {
            if account::normalize_id(id).is_ok_and(|n| n == *id) && account::unhex::<32>(key).is_some() {
                from_file.insert(id.clone(), key.to_ascii_lowercase());
            }
        }
    }
    Ok(Some(store_db::start(config, from_file)?))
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

    /// DB 스레드가 돌려준 것(다시 읽은 계정 목록, 가입 결과)을 반영한다.
    #[cfg(unix)]
    fn poll_db(&mut self) {
        let events: Vec<store_db::Event> = match &self.db {
            Some(db) => db.events.try_iter().collect(),
            None => return,
        };
        for event in events {
            match event {
                store_db::Event::Accounts(accounts) => self.replace_accounts(accounts),
                store_db::Event::Signup { from, id, auth, outcome } => {
                    self.signing.remove(&from);
                    let reply = match outcome {
                        store_db::Signup::Ready => {
                            if self.store.accounts.get(&id) != Some(&auth) {
                                println!("가입: {id} ({from})");
                                // DB를 다시 읽기 전에도 바로 로그인할 수 있게 한다.
                                self.store.accounts.insert(id, auth);
                                self.save_copy();
                            }
                            Msg::SignupOk
                        }
                        store_db::Signup::Exists => Msg::Error { code: E_EXISTS },
                        store_db::Signup::Failed => Msg::Error { code: E_BAD },
                    };
                    self.send(from, &reply);
                }
            }
        }
    }

    /// DB에서 다시 읽은 계정 목록으로 바꾼다. 막히거나 지워졌거나 열쇠가 바뀐 계정의 연결은 그 자리에서 끊는다.
    #[cfg(unix)]
    fn replace_accounts(&mut self, accounts: BTreeMap<String, String>) {
        if !self.db_loaded {
            self.db_loaded = true;
            println!("DB에서 계정 {}개를 읽었습니다", accounts.len());
        } else if accounts == self.store.accounts {
            return;
        }
        let gone: BTreeSet<String> =
            self.store.accounts.iter().filter(|(id, key)| accounts.get(*id) != Some(*key)).map(|(id, _)| id.clone()).collect();
        let added = accounts.keys().filter(|id| !self.store.accounts.contains_key(*id)).count();
        let mut dropped: Vec<SocketAddr> = Vec::new();
        self.sessions.retain(|addr, s| {
            let keep = !s.account.as_ref().is_some_and(|acc| gone.contains(acc));
            if !keep {
                dropped.push(*addr);
            }
            keep
        });
        // 서버가 대신 전달하던 연결도 끊는다. PC끼리 직접 이어진 연결은 서버가 끊을 수 없다.
        self.routes.retain(|_, r| !dropped.contains(&r.a) && !dropped.contains(&r.b));
        if added > 0 || !gone.is_empty() {
            let names: Vec<&str> = gone.iter().take(10).map(String::as_str).collect();
            println!(
                "DB의 계정 목록이 바뀌었습니다: 계정 {}개 (새로 {added}개, 막히거나 지워지거나 열쇠가 바뀐 것 {}개{}{}, 끊은 연결 {}개)",
                accounts.len(),
                gone.len(),
                if names.is_empty() { "" } else { ": " },
                names.join(", "),
                dropped.len()
            );
        }
        self.store.accounts = accounts;
        self.save_copy();
    }

    /// 계정 파일을 DB에서 읽은 목록의 사본으로 저장한다. DB에 닿지 않는 채로 서버가 다시 켜져도 로그인은 되게 하려는 것이다.
    #[cfg(unix)]
    fn save_copy(&mut self) {
        self.store.db_copy = true;
        if let Err(e) = self.save() {
            println!("계정 파일(DB 사본)을 저장하지 못했습니다: {e:#}");
        }
    }

    /// 가입을 DB에 쓰도록 맡긴다. 답은 DB 스레드가 일을 마친 뒤 `poll_db`가 보낸다.
    #[cfg(unix)]
    fn signup_db(&mut self, from: SocketAddr, id: &str, auth: &[u8; 32]) {
        let Ok(id) = account::normalize_id(id) else {
            self.send(from, &Msg::Error { code: E_BAD });
            return;
        };
        let auth = account::hex(auth);
        // 이미 아는 계정이면 DB에 묻지 않고 답한다(같은 요청이 다시 온 경우는 성공).
        if let Some(old) = self.store.accounts.get(&id) {
            let reply = if *old == auth { Msg::SignupOk } else { Msg::Error { code: E_EXISTS } };
            self.send(from, &reply);
            return;
        }
        if !self.signing.insert(from) {
            return;
        }
        if let Some(db) = &self.db {
            db.send(store_db::Job::Signup { from, id, auth });
        }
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
                // 계정을 DB에 두면 가입도 DB에 쓴다.
                #[cfg(unix)]
                {
                    if self.db.is_some() {
                        self.signup_db(from, &id, &auth);
                        return;
                    }
                }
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
                    // 마지막 로그인 기록(DB를 쓸 때만).
                    #[cfg(unix)]
                    {
                        if let Some(db) = &self.db {
                            db.send(store_db::Job::Login { id: acc.clone(), ip: from.ip().to_string(), device: name.clone() });
                        }
                    }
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
