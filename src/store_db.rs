//! 계정을 MySQL에 두고 관리한다(Linux 서버, 선택 사항).
//!
//! 환경변수 `DB_HOST`가 있으면 켜진다. 함께 읽는 것: `DB_PORT`(기본 3306), `DB_SCHEMA`(없으면 `DB_NAME`),
//! `DB_USER`, `DB_PASSWORD`, `DB_SSL_MODE`(`SslMode`), `DB_TIME_ZONE`(표에 적는 시각의 시간대).
//! `DB_HOST`가 없으면 지금까지처럼 계정 파일만 쓴다.
//!
//! 서버의 주 반복문은 DB를 기다리지 않는다(기다리는 동안 중계가 멈추기 때문이다). DB 일은 이 파일의 스레드가
//! 하고 결과만 돌려준다.
//! - 계정 목록은 켤 때와 그 뒤 `RELOAD`마다 다시 읽는다. 관리자가 DB에서 계정을 막거나(`blocked = 1`) 지우면
//!   그 시간 안에 서버에 반영된다.
//! - DB에 닿지 않는 동안에도 서버는 마지막으로 읽은 목록으로 로그인을 계속 받는다. 새 가입만 안 된다.

use anyhow::{Context, Result, anyhow};
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder, SslOpts, params};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// 계정 목록을 다시 읽는 간격.
const RELOAD: Duration = Duration::from_secs(10);
/// DB 일이 실패했을 때 다시 연결해 보기까지 기다리는 시간. 실패가 이어지면 `RETRY_MAX`까지 두 배씩 늘린다.
const RETRY: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// 계정 표. 없으면 서버가 켜질 때 만든다. 열(column)을 더 두고 싶으면 덧붙여도 된다(서버는 아래 열만 읽고 쓴다).
const TABLE: &str = "CREATE TABLE IF NOT EXISTS skylane_accounts (
    login_id      VARCHAR(32)  NOT NULL COMMENT '로그인 아이디(소문자)',
    auth_key      CHAR(64)     NOT NULL COMMENT '로그인 열쇠(16진수 64자). 비밀번호가 아니라 아이디와 비밀번호로 만든 열쇠',
    blocked       TINYINT(1)   NOT NULL DEFAULT 0 COMMENT '1이면 로그인을 막는다',
    memo          VARCHAR(255) NULL COMMENT '관리자 메모',
    created_at    DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP COMMENT '가입 시각',
    created_ip    VARCHAR(64)  NULL COMMENT '가입한 주소',
    last_login_at DATETIME     NULL COMMENT '마지막으로 PC가 켜진 시각',
    last_login_ip VARCHAR(64)  NULL COMMENT '마지막으로 켜진 PC의 주소',
    last_device   VARCHAR(100) NULL COMMENT '마지막으로 켜진 PC의 이름',
    login_count   INT UNSIGNED NOT NULL DEFAULT 0 COMMENT 'PC가 켜진 횟수',
    PRIMARY KEY (login_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='Skylane 계정. 서버가 10초마다 다시 읽는다'";

/// DB 연결을 암호화(TLS)할지. 환경변수 `DB_SSL_MODE`로 고른다(MySQL의 ssl-mode와 같은 이름).
/// 어느 쪽이든 DB 서버의 인증서가 진짜인지는 확인하지 않는다: 같은 내부망의 DB에 쓰는 것을 전제로 한다.
#[derive(Clone, Copy, PartialEq)]
enum SslMode {
    /// 암호화하지 않는다.
    Disabled,
    /// 기본값. 암호화해 보고, DB 서버가 TLS를 지원하지 않을 때만 평문으로 접속한다.
    Preferred,
    /// 반드시 암호화한다.
    Required,
}

pub struct DbConfig {
    host: String,
    port: u16,
    schema: String,
    user: String,
    password: Option<String>,
    ssl: SslMode,
    /// `DB_TIME_ZONE`: 표에 적는 시각(가입, 마지막 로그인)의 시간대. `+09:00` 꼴. 없으면 DB 서버의 시간대 그대로다.
    time_zone: Option<String>,
}

impl DbConfig {
    /// 환경변수에서 읽는다. `DB_HOST`가 없으면 None(계정 파일만 쓴다).
    pub fn from_env() -> Result<Option<DbConfig>> {
        let get = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let Some(host) = get("DB_HOST") else { return Ok(None) };
        let port = match get("DB_PORT") {
            Some(p) => p.parse::<u16>().with_context(|| format!("DB_PORT 값이 포트 번호가 아닙니다: {p}"))?,
            None => 3306,
        };
        let schema = get("DB_SCHEMA").or_else(|| get("DB_NAME")).context("DB_HOST를 주면 DB_SCHEMA(스키마 이름)도 필요합니다")?;
        let user = get("DB_USER").context("DB_HOST를 주면 DB_USER도 필요합니다")?;
        let ssl = match get("DB_SSL_MODE").map(|v| v.to_uppercase()).as_deref() {
            None | Some("PREFERRED") => SslMode::Preferred,
            Some("DISABLED") => SslMode::Disabled,
            Some("REQUIRED") => SslMode::Required,
            Some(other) => anyhow::bail!("DB_SSL_MODE는 DISABLED, PREFERRED, REQUIRED 가운데 하나여야 합니다: {other}"),
        };
        let time_zone = get("DB_TIME_ZONE");
        if let Some(zone) = &time_zone {
            if !valid_time_zone(zone) {
                anyhow::bail!("DB_TIME_ZONE은 +09:00 같은 꼴이어야 합니다(-13:59부터 +14:00까지): {zone}");
            }
        }
        Ok(Some(DbConfig { host, port, schema, user, password: get("DB_PASSWORD"), ssl, time_zone }))
    }

    /// 기록에 남길 접속 정보(비밀번호는 뺀다).
    fn describe(&self) -> String {
        format!("{}@{}:{}/{}", self.user, self.host, self.port, self.schema)
    }

    /// 접속한다. 두 번째 값은 연결이 암호화됐는지다.
    fn connect(&self) -> Result<(Conn, bool)> {
        let plain = || {
            OptsBuilder::new()
                .ip_or_hostname(Some(self.host.clone()))
                .tcp_port(self.port)
                .user(Some(self.user.clone()))
                .pass(self.password.clone())
                .db_name(Some(self.schema.clone()))
                .prefer_socket(false)
                .tcp_connect_timeout(Some(Duration::from_secs(5)))
                .read_timeout(Some(Duration::from_secs(10)))
                .write_timeout(Some(Duration::from_secs(10)))
        };
        if self.ssl == SslMode::Disabled {
            return Ok((Conn::new(plain())?, false));
        }
        let tls = SslOpts::default().with_danger_accept_invalid_certs(true).with_danger_skip_domain_validation(true);
        match Conn::new(plain().ssl_opts(Some(tls))) {
            Ok(conn) => Ok((conn, true)),
            Err(mysql::Error::DriverError(mysql::DriverError::TlsNotSupported)) if self.ssl == SslMode::Preferred => {
                Ok((Conn::new(plain())?, false))
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// `+09:00` 꼴이고 MySQL이 받는 범위(-13:59 ~ +14:00)인지 본다. 이 값은 SQL 문장에 그대로 들어가므로 꼴을 엄격히 본다.
fn valid_time_zone(zone: &str) -> bool {
    let b = zone.as_bytes();
    if b.len() != 6 || (b[0] != b'+' && b[0] != b'-') || b[3] != b':' {
        return false;
    }
    if !(b[1].is_ascii_digit() && b[2].is_ascii_digit() && b[4].is_ascii_digit() && b[5].is_ascii_digit()) {
        return false;
    }
    let hours = u32::from(b[1] - b'0') * 10 + u32::from(b[2] - b'0');
    let minutes = u32::from(b[4] - b'0') * 10 + u32::from(b[5] - b'0');
    let limit: u32 = if b[0] == b'+' { 14 * 60 } else { 13 * 60 + 59 };
    minutes < 60 && hours * 60 + minutes <= limit
}

/// 서버가 DB 스레드에 맡기는 일.
pub enum Job {
    /// 새 계정을 만든다. 결과는 `Event::Signup`으로 돌아온다. `auth`는 16진수 소문자다.
    Signup { from: SocketAddr, id: String, auth: String },
    /// 로그인한 PC가 켜졌다(마지막 로그인 기록).
    Login { id: String, ip: String, device: String },
}

pub enum Signup {
    /// 이 아이디와 열쇠로 쓸 수 있다(방금 만들었거나, 같은 요청이 다시 온 것).
    Ready,
    /// 이미 있는 아이디다(열쇠가 다르거나 막힌 계정).
    Exists,
    /// DB에 쓰지 못했다.
    Failed,
}

/// DB 스레드가 서버에 돌려주는 것. 보낸 순서가 DB에서 일어난 순서다.
pub enum Event {
    /// 막히지 않은 계정 전체(아이디 -> 로그인 열쇠).
    Accounts(BTreeMap<String, String>),
    Signup { from: SocketAddr, id: String, auth: String, outcome: Signup },
}

pub struct Db {
    /// 기록에 남길 접속 정보(비밀번호는 없다).
    pub target: String,
    jobs: Sender<Job>,
    pub events: Receiver<Event>,
}

impl Db {
    pub fn send(&self, job: Job) {
        let _ = self.jobs.send(job);
    }
}

/// DB 일을 맡을 스레드를 띄운다. 접속은 스레드가 하므로 DB가 꺼져 있어도 서버는 켜진다.
/// `file_accounts`: 파일만 쓰던 서버의 계정. DB에 없는 것만 한 번 옮겨 넣는다(파일로 쓰던 서버를 DB로 바꿀 때).
pub fn start(config: DbConfig, file_accounts: BTreeMap<String, String>) -> Result<Db> {
    let target = config.describe();
    let (jobs, job_rx) = mpsc::channel();
    let (event_tx, events) = mpsc::channel();
    std::thread::Builder::new()
        .name("skylane-db".into())
        .spawn(move || worker(config, file_accounts, job_rx, event_tx))
        .context("DB 스레드를 띄우지 못했습니다")?;
    Ok(Db { target, jobs, events })
}

fn worker(config: DbConfig, file_accounts: BTreeMap<String, String>, jobs: Receiver<Job>, events: Sender<Event>) {
    let mut conn: Option<Conn> = None;
    let mut next_try = Instant::now();
    let mut retry = RETRY;
    let mut next_load = Instant::now();
    let mut imported = false;
    let mut last_error = String::new();
    loop {
        // 이번 바퀴에 DB 일이 실패했다: 연결을 버리고, 기다렸다가 다시 연결한다.
        let mut failed = false;
        if conn.is_none() && Instant::now() >= next_try {
            match open(&config, &file_accounts, &mut imported) {
                Ok((c, encrypted)) => {
                    println!("DB에 연결했습니다: {} ({})", config.describe(), if encrypted { "암호화된 연결" } else { "암호화하지 않은 연결" });
                    next_load = Instant::now();
                    conn = Some(c);
                }
                Err(e) => {
                    report(&mut last_error, format!("DB에 연결하지 못했습니다({}): {e:#}", config.describe()));
                    failed = true;
                }
            }
        }
        if Instant::now() >= next_load {
            if let Some(c) = conn.as_mut() {
                match load(c) {
                    Ok(accounts) => {
                        if events.send(Event::Accounts(accounts)).is_err() {
                            return;
                        }
                        next_load = Instant::now() + RELOAD;
                        // 다 잘 됐다: 다음에 같은 오류가 나면 다시 기록하고, 기다리는 시간도 처음으로 돌린다.
                        last_error.clear();
                        retry = RETRY;
                    }
                    Err(e) => {
                        report(&mut last_error, format!("계정 목록을 DB에서 읽지 못했습니다: {e:#}"));
                        failed = true;
                    }
                }
            }
        }
        if !failed {
            match jobs.recv_timeout(Duration::from_secs(1)) {
                Ok(Job::Signup { from, id, auth }) => {
                    let outcome = match conn.as_mut() {
                        // 연결이 없는 동안에는 가입을 받지 않는다(연결하지 못한 까닭은 이미 기록했다).
                        None => Signup::Failed,
                        Some(c) => match signup(c, &id, &auth, &from.ip().to_string()) {
                            Ok(outcome) => outcome,
                            Err(e) => {
                                report(&mut last_error, format!("가입을 DB에 쓰지 못했습니다({id}): {e:#}"));
                                failed = true;
                                Signup::Failed
                            }
                        },
                    };
                    if events.send(Event::Signup { from, id, auth, outcome }).is_err() {
                        return;
                    }
                }
                Ok(Job::Login { id, ip, device }) => {
                    if let Some(c) = conn.as_mut() {
                        if let Err(e) = login(c, &id, &ip, &device) {
                            report(&mut last_error, format!("로그인 기록을 DB에 쓰지 못했습니다: {e:#}"));
                            failed = true;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                // 서버가 끝났다.
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        if failed {
            conn = None;
            next_try = Instant::now() + retry;
            retry = (retry * 2).min(RETRY_MAX);
            // 기다리는 동안 들어오는 가입에는 곧바로 '안 됨'으로 답해야 하므로 여기서 자지 않고 계속 돈다.
        }
    }
}

/// 같은 오류가 이어지는 동안에는 한 번만 기록한다.
fn report(last: &mut String, message: String) {
    if *last != message {
        println!("{message}");
        *last = message;
    }
}

fn open(config: &DbConfig, file_accounts: &BTreeMap<String, String>, imported: &mut bool) -> Result<(Conn, bool)> {
    let (mut conn, encrypted) = config.connect()?;
    if let Some(zone) = &config.time_zone {
        // 이 연결의 NOW()와 CURRENT_TIMESTAMP(가입 시각, 마지막 로그인 시각)가 이 시간대의 시각이 된다.
        let statement = format!("SET time_zone = '{zone}'");
        conn.query_drop(statement.as_str()).context("DB_TIME_ZONE을 DB에 적용하지 못했습니다")?;
    }
    if let Err(e) = conn.query_drop(TABLE) {
        // 표를 만들 권한이 없는 DB 계정이어도 표가 이미 있으면 쓸 수 있다.
        if count(&mut conn).is_err() {
            return Err(e).context("계정 표(skylane_accounts)를 만들지 못했습니다");
        }
    }
    if !*imported {
        let moved = import(&mut conn, file_accounts)?;
        if moved > 0 {
            println!("계정 파일에 있던 계정 {moved}개를 DB로 옮겼습니다");
        }
        *imported = true;
    }
    Ok((conn, encrypted))
}

fn count(conn: &mut Conn) -> Result<u64> {
    let n: Option<u64> = conn.query_first("SELECT COUNT(*) FROM skylane_accounts")?;
    Ok(n.unwrap_or(0))
}

/// 계정 파일의 계정 가운데 DB에 없는 아이디만 넣는다(같은 아이디가 있으면 DB 것이 그대로 남는다). 넣은 개수를 돌려준다.
fn import(conn: &mut Conn, accounts: &BTreeMap<String, String>) -> Result<u64> {
    if accounts.is_empty() {
        return Ok(0);
    }
    let before = count(conn)?;
    for (id, auth) in accounts {
        conn.exec_drop(
            "INSERT IGNORE INTO skylane_accounts (login_id, auth_key) VALUES (:id, :auth)",
            params! { "id" => id.as_str(), "auth" => auth.as_str() },
        )?;
    }
    Ok(count(conn)?.saturating_sub(before))
}

fn load(conn: &mut Conn) -> Result<BTreeMap<String, String>> {
    let rows: Vec<(String, String)> = conn.query("SELECT login_id, auth_key FROM skylane_accounts WHERE blocked = 0")?;
    // 관리자가 손으로 넣은 값이 대문자여도 통하게 한다(클라이언트는 아이디를 소문자로 보낸다).
    Ok(rows.into_iter().map(|(id, key)| (id.to_lowercase(), key.to_ascii_lowercase())).collect())
}

fn signup(conn: &mut Conn, id: &str, auth: &str, ip: &str) -> Result<Signup> {
    // 이미 있는 아이디면 아무것도 바꾸지 않는다. 같은 순간에 같은 아이디로 가입이 둘 들어와도 하나만 들어간다.
    conn.exec_drop(
        "INSERT IGNORE INTO skylane_accounts (login_id, auth_key, created_ip) VALUES (:id, :auth, :ip)",
        params! { "id" => id, "auth" => auth, "ip" => ip },
    )?;
    let found: Option<(String, u8)> =
        conn.exec_first("SELECT auth_key, blocked FROM skylane_accounts WHERE login_id = :id", params! { "id" => id })?;
    match found {
        Some((key, blocked)) => Ok(if blocked == 0 && key.eq_ignore_ascii_case(auth) { Signup::Ready } else { Signup::Exists }),
        None => Err(anyhow!("계정이 표에 들어가지 않았습니다")),
    }
}

fn login(conn: &mut Conn, id: &str, ip: &str, device: &str) -> Result<()> {
    let device: String = device.chars().take(100).collect();
    conn.exec_drop(
        "UPDATE skylane_accounts SET last_login_at = NOW(), last_login_ip = :ip, last_device = :device, \
         login_count = login_count + 1 WHERE login_id = :id",
        params! { "ip" => ip, "device" => device.as_str(), "id" => id },
    )?;
    Ok(())
}
