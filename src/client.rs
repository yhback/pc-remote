//! 클라이언트: 호스트 화면을 받아 보여주고, 이 PC의 키보드와 마우스 입력을 호스트로 보낸다.
//!
//! 한계: Win 키, Alt+Tab 같은 조합은 호스트로도 가지만 이 PC의 Windows도 함께 반응한다. Ctrl+Alt+Del은 넘어가지 않는다.
//! 호스트의 마우스 커서 모양은 보이지 않고, 이 PC의 커서가 그 자리를 가리킨다.

use crate::STOP;
use crate::codec::H264Decoder;
use crate::proto::{self, Assembler, Event, Frame, InputEvent, Path, Reassembler, Session, Welcome};
use crate::reliable::Reliable;
use anyhow::{Result, anyhow, bail};
use std::collections::VecDeque;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 끊김 진단 기록. 실행 파일 옆 skylane-stats.log에 남긴다(2MB를 넘으면 .log.old로 넘기고 새로 시작).
/// 호출하는 쪽(받는 스레드 등)은 완성된 한 줄을 채널에 넣기만 하고 바로 돌아온다. 파일 쓰기는 전용 스레드가 한다.
pub(crate) mod statlog {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    /// 쓰는 스레드가 못 따라가면 이 수를 넘는 줄은 버린다.
    const QUEUE_LINES: usize = 2048;
    const ROTATE_BYTES: u64 = 2 * 1024 * 1024;
    /// 넘기기도 비우기도 실패했을 때, 파일이 이 크기를 넘으면 더 쓰지 않는다.
    const HARD_BYTES: u64 = 4 * 1024 * 1024;
    /// 파일 크기는 이 줄 수마다 한 번 확인한다.
    const CHECK_EVERY: u32 = 100;

    static TX: OnceLock<Mutex<SyncSender<String>>> = OnceLock::new();
    /// 채널에 들어가 아직 쓰기 스레드가 처리하지 못한 줄 수(종료 직전에 `drain`이 기다리는 기준).
    static PENDING: AtomicUsize = AtomicUsize::new(0);

    fn now_text() -> String {
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!("{:02}:{:02}:{:02}.{:03}", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
    }

    pub fn path() -> std::path::PathBuf {
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("skylane.exe")).with_file_name("skylane-stats.log")
    }

    /// 쓰는 스레드는 처음 쓸 때 한 번 만든다. 만들지 못하면 줄은 조용히 버려진다.
    fn sender() -> &'static Mutex<SyncSender<String>> {
        TX.get_or_init(|| {
            let (tx, rx) = sync_channel(QUEUE_LINES);
            let _ = std::thread::Builder::new().name("statlog".into()).spawn(move || writer(rx));
            Mutex::new(tx)
        })
    }

    /// 시각을 붙인 한 줄을 채널에 넣는다(가득 차 있으면 버린다). 기다리지 않는다.
    fn push(msg: &str) {
        let line = format!("{} {}", now_text(), msg);
        if let Ok(tx) = sender().lock() {
            // 쓰기 스레드가 먼저 처리해 숫자가 모자라지 않도록 넣기 전에 올리고, 못 넣었으면 되돌린다(못 넣은 줄은 세지 않는다).
            PENDING.fetch_add(1, Ordering::SeqCst);
            if tx.try_send(line).is_err() {
                PENDING.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    /// 채널에 남은 줄이 다 쓰일 때까지 최대 `timeout` 기다린다. 쓰기 스레드를 만든 적이 없으면 바로 돌아온다.
    pub fn drain(timeout: Duration) {
        if TX.get().is_none() {
            return;
        }
        let end = Instant::now() + timeout;
        while PENDING.load(Ordering::SeqCst) > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// 사건 한 줄을 남긴다.
    pub fn event(msg: impl Into<String>) {
        push(&msg.into());
    }

    /// `extra`가 있으면 그 줄을 남긴다(사건 줄은 `event`가 이미 보냈다).
    pub fn flush(extra: Option<String>) {
        if let Some(e) = extra {
            push(&e);
        }
    }

    /// 로그 크기: 열어 둔 핸들이 알려 주는 값과 경로로 본 값 중 큰 쪽(한쪽이 실패하거나 낡았을 수 있다).
    fn size_of(file: Option<&std::fs::File>, p: &std::path::Path) -> u64 {
        let by_handle = file.and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
        let by_path = std::fs::metadata(p).map_or(0, |m| m.len());
        by_handle.max(by_path)
    }

    /// 커진 로그 자리를 비운다: 이름을 .log.old로 바꾸고, 그게 실패하면 파일을 비운다(truncate). 둘 다 실패하면 false.
    fn make_room(p: &std::path::Path) -> bool {
        std::fs::rename(p, p.with_extension("log.old")).is_ok() || std::fs::File::create(p).is_ok()
    }

    fn writer(rx: Receiver<String>) {
        let p = path();
        let mut file: Option<std::fs::File> = None;
        let mut since_check = CHECK_EVERY; // 첫 줄에서 바로 크기를 본다
        // 마지막으로 확인한 크기에 그 뒤 쓴 바이트를 더한 값.
        let mut approx_len: u64 = 0;
        while let Ok(mut line) = rx.recv() {
            if since_check >= CHECK_EVERY {
                since_check = 0;
                approx_len = size_of(file.as_ref(), &p);
                if approx_len > ROTATE_BYTES {
                    // 열어 둔 핸들을 먼저 닫고 넘긴다. 넘기기와 비우기가 모두 실패하면 크기를 그대로 두고 상한에서 멈춘다.
                    file = None;
                    if make_room(&p) {
                        approx_len = 0;
                    }
                }
            }
            since_check += 1;
            if approx_len >= HARD_BYTES {
                // 더 줄일 수 없는 상태에서 상한을 넘었다: 이 줄은 버린다.
                PENDING.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            if file.is_none() {
                file = std::fs::OpenOptions::new().create(true).append(true).open(&p).ok();
            }
            line.push('\n');
            if let Some(f) = &mut file {
                if f.write_all(line.as_bytes()).is_err() {
                    file = None;
                } else {
                    approx_len += line.len() as u64;
                }
            }
            PENDING.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn temp_dir(tag: &str) -> std::path::PathBuf {
            let d = std::env::temp_dir().join(format!("skylane-statlog-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        #[test]
        fn make_room_renames_when_possible() {
            let d = temp_dir("rename");
            let p = d.join("a.log");
            std::fs::write(&p, b"0123456789").unwrap();
            assert!(make_room(&p));
            assert!(!p.exists());
            assert_eq!(std::fs::read(p.with_extension("log.old")).unwrap(), b"0123456789");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn make_room_truncates_when_rename_fails() {
            let d = temp_dir("trunc");
            let p = d.join("a.log");
            std::fs::write(&p, b"0123456789").unwrap();
            // .log.old 자리에 폴더가 있으면 이름 바꾸기가 실패한다
            std::fs::create_dir(p.with_extension("log.old")).unwrap();
            assert!(make_room(&p));
            assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn size_uses_handle_and_path() {
            let d = temp_dir("size");
            let p = d.join("a.log");
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&p).unwrap();
            f.write_all(b"abcde").unwrap();
            assert_eq!(size_of(Some(&f), &p), 5);
            assert_eq!(size_of(None, &p), 5);
            assert_eq!(size_of(None, &d.join("none.log")), 0);
            drop(f);
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}
#[derive(Clone, Default)]
pub struct ClientOpts {
    /// 입력을 보내지 않고 보기만 한다.
    pub view_only: bool,
    /// 창 없이 받기만 한다(시험, 측정용).
    pub headless: bool,
    pub secs: Option<u64>,
    /// 끝날 때 마지막 화면을 저장할 PNG 경로.
    pub png: Option<PathBuf>,
    /// 정해진 입력 몇 개를 보내 전달을 확인한다(시험용).
    pub test_input: bool,
    /// 그래픽카드를 쓰지 않고 CPU로만 풀어 그린다.
    pub software: bool,
    /// 켜면 이 연결만 끝낸다(화면 쪽에서 "연결 끊기"를 누른 경우).
    pub cancel: Option<Arc<AtomicBool>>,
    /// 연결이 만들어지면 한 번 부른다(화면 쪽에서 상태를 보여 주려고).
    pub on_connected: Option<Arc<dyn Fn(ConnInfo) + Send + Sync>>,
    /// 창에서 바꾼 설정(탭 줄, 통계, 메뉴 버튼 자리)을 알린다. 다음 연결에 그대로 쓰도록 저장하는 데 쓴다.
    pub on_prefs: Option<Arc<dyn Fn(crate::viewer_api::ViewerPrefs) + Send + Sync>>,
    /// 제어 메시지와 소리를 주고받을 통로. None이면 안에서 만들고 받은 제어 메시지는 버린다.
    pub channel: Option<Arc<ClientChannel>>,
    /// 창 설정(탭 줄, Ctrl+Alt+Del 대신 누를 키, 통계).
    pub prefs: crate::viewer_api::ViewerPrefs,
    /// 소리와 클립보드 공유를 처음에 켤지.
    pub remote: crate::remote::RemotePrefs,
}

/// 연결이 만들어졌을 때 화면 쪽에 알려 주는 내용.
#[derive(Clone, Debug)]
pub struct ConnInfo {
    pub relay: bool,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub view_only: bool,
}

/// 어디로, 어떤 키로 연결할지.
pub struct Route {
    pub sock: UdpSocket,
    /// 직접 가 볼 주소들.
    pub direct: Vec<SocketAddr>,
    /// 직접 연결이 안 될 때 쓸 중계 길.
    pub relay: Option<Path>,
    pub psk: [u8; 32],
    /// 화면에 보여줄 상대 이름.
    pub label: String,
}

/// 클라이언트와 바깥 기능(제어 메시지, 소리, 상태 표시)이 주고받는 통로. Arc로 나눠 쓴다.
/// 한 번의 연결(`run`)에 하나를 쓴다. 받는 일과 신뢰 통로 돌리기는 받는 스레드가 하므로 창 스레드에 기대지 않는다.
#[derive(Default)]
pub struct ClientChannel {
    inner: Mutex<ChanInner>,
}

#[derive(Default)]
struct ChanInner {
    rel: Reliable,
    connected: bool,
    caps: u8,
    audio: VecDeque<(u32, Vec<u8>)>,
    rtt_ms: f32,
    line: String,
}

/// 꺼내 가지 않은 소리 패킷은 이만큼까지만 쌓는다(10ms짜리 기준 1초).
const MAX_AUDIO_QUEUE: usize = 100;

#[allow(dead_code)] // 리더가 제어/소리 기능을 얹을 때 부른다.
impl ClientChannel {
    /// 신뢰 통로로 보낼 제어 메시지(ctrl::Ctrl::encode 결과). 연결 전에 넣은 것은 연결되면 보낸다.
    /// 상대가 신뢰 통로(CAP_REL)를 모르면 버린다.
    pub fn send_ctrl(&self, msg: Vec<u8>) {
        let mut i = self.inner.lock().unwrap();
        if !i.connected || i.caps & proto::CAP_REL != 0 {
            i.rel.send(msg);
        }
    }

    /// 호스트가 보낸 제어 메시지를 순서대로 하나 꺼낸다.
    pub fn recv_ctrl(&self) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().rel.recv()
    }

    /// 받은 소리 패킷(순번, Opus 패킷)을 하나 꺼낸다.
    pub fn recv_audio(&self) -> Option<(u32, Vec<u8>)> {
        self.inner.lock().unwrap().audio.pop_front()
    }

    /// 호스트와 함께 쓸 수 있는 기능(CAPS). 옛 호스트면 0.
    pub fn caps(&self) -> u8 {
        self.inner.lock().unwrap().caps
    }

    pub fn connected(&self) -> bool {
        self.inner.lock().unwrap().connected
    }

    /// 최근 왕복 시간(ms, 고르게 한 값). 아직 못 쟀으면 0.
    pub fn rtt_ms(&self) -> f32 {
        self.inner.lock().unwrap().rtt_ms
    }

    /// 최근 1초의 상태 한 줄(fps, Mbps, 왕복, 화면 지연, 버린 프레임, 복구, 재전송 등).
    pub fn stats_line(&self) -> String {
        self.inner.lock().unwrap().line.clone()
    }

    /// 신뢰 통로에 쌓여 아직 확인받지 못한 바이트.
    pub fn queued_bytes(&self) -> usize {
        self.inner.lock().unwrap().rel.queued_bytes()
    }
}

const HOST_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Link {
    sock: UdpSocket,
    pub(crate) path: Path,
    sess: Mutex<Session>,
    start: Instant,
    /// 이 연결만 끝낸다(프로그램 전체 종료는 `STOP`).
    stop: AtomicBool,
    cancel: Option<Arc<AtomicBool>>,
}

impl Link {
    pub(crate) fn send(&self, msg: &[u8]) {
        let mut pkt = Vec::with_capacity(msg.len() + 32);
        if self.sess.lock().unwrap().seal(msg, &mut pkt).is_ok() {
            self.path.send(&self.sock, &pkt);
        }
    }
    fn now_us(&self) -> u32 {
        self.start.elapsed().as_micros() as u32
    }
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
            || STOP.load(Ordering::SeqCst)
            || self.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst))
    }
}

/// 다 받은 압축 프레임을 풀 쪽(창 스레드)으로 넘기는 줄.
#[derive(Default)]
pub(crate) struct FrameQueue {
    q: Mutex<VecDeque<Frame>>,
    cv: Condvar,
}

impl FrameQueue {
    /// 쌓인 프레임을 모두 꺼낸다. 없으면 최대 `wait` 동안 기다린다.
    pub(crate) fn drain(&self, wait: Duration) -> Vec<Frame> {
        let mut q = self.q.lock().unwrap();
        if q.is_empty() {
            q = self.cv.wait_timeout(q, wait).unwrap().0;
        }
        q.drain(..).collect()
    }
}

#[derive(Default)]
pub(crate) struct Stats {
    frames: AtomicU64,
    bytes: AtomicU64,
    /// 손실 때문에 버린 프레임 수.
    dropped: AtomicU64,
    keyreqs: AtomicU64,
    /// 가장 최근 왕복 시간(마이크로초). 0이면 아직 못 쟀다.
    rtt_us: AtomicU32,
    /// 호스트가 화면을 잡은 뒤 여기서 보여줄 때까지 걸린 시간의 합(ms)과 횟수.
    lag_sum_ms: AtomicU64,
    lag_count: AtomicU64,
    /// 호스트 시계 - 내 시계(ms). `clock_ok`일 때만 뜻이 있다.
    clock_off_ms: AtomicI64,
    clock_ok: AtomicBool,
    /// 호스트가 받았다고 확인해 준 마지막 입력 순번.
    acked: AtomicU32,
    host_bye: AtomicBool,
    host_lost: AtomicBool,
    /// 푸는 쪽이 실패해서 키프레임이 필요하다.
    need_key: AtomicBool,
    /// 새 영상 형식에서: 패리티로 살린 조각, 다시 보내 달라고 한 조각, 다시 받은 조각, 기한 안에 못 채운 프레임,
    /// 뒤의 키프레임으로 건너뛴 프레임.
    recovered: AtomicU64,
    nacked: AtomicU64,
    retx_got: AtomicU64,
    lost: AtomicU64,
    skipped: AtomicU64,
    /// 바깥 통로가 없을 때 신뢰 통로로 받은 제어 메시지 수와, 그중 마지막 호스트 측정값(시험 확인용).
    ctrl_msgs: AtomicU64,
    host_stats: Mutex<Option<(u32, u16, u16)>>,
}

impl Stats {
    /// 프레임 하나를 풀어 보여줬다고 기록한다. `ts`는 호스트가 그 화면을 잡은 시각.
    pub(crate) fn shown(&self, link: &Link, ts: u32) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        if self.clock_ok.load(Ordering::Relaxed) {
            let host_now = link.start.elapsed().as_millis() as i64 + self.clock_off_ms.load(Ordering::Relaxed);
            let lag = host_now - ts as i64;
            if (0..10_000).contains(&lag) {
                self.lag_sum_ms.fetch_add(lag as u64, Ordering::Relaxed);
                self.lag_count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    pub(crate) fn decode_failed(&self) {
        self.need_key.store(true, Ordering::Relaxed);
    }
}

fn resolve(host: &str) -> Result<SocketAddr> {
    let found = host.to_socket_addrs().ok().and_then(|mut a| a.next());
    let found = found.or_else(|| (host, proto::DEFAULT_PORT).to_socket_addrs().ok().and_then(|mut a| a.next()));
    found.ok_or_else(|| anyhow!("주소를 알 수 없습니다: {host}"))
}

/// 주소와 연결 코드로 바로 연결한다(계정 없이).
pub fn run_direct(host: &str, code: &str, opts: ClientOpts) -> Result<()> {
    let addr = resolve(host)?;
    let bind: SocketAddr = if addr.is_ipv4() { "0.0.0.0:0".parse()? } else { "[::]:0".parse()? };
    let route = Route {
        sock: proto::udp_socket(bind)?,
        direct: vec![addr],
        relay: None,
        psk: proto::psk_from_code(code)?,
        label: addr.to_string(),
    };
    run(route, opts)
}

/// 후보 주소 모두에 연결 요청을 보내고, 먼저 답한 길로 연결한다. 직접 연결이 안 되면 중계로 간다.
fn connect(route: &Route, cancel: Option<&AtomicBool>) -> Result<(Session, Welcome, Path)> {
    let cancelled = || STOP.load(Ordering::SeqCst) || cancel.is_some_and(|c| c.load(Ordering::SeqCst));
    let server = match route.relay {
        Some(Path::Relay { server, .. }) => Some(server),
        _ => None,
    };
    let (mut buf, mut payload) = ([0u8; 2048], [0u8; 64]);
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(9) && !cancelled() {
        let mut hs = proto::initiator(&route.psk)?;
        let mut hello = vec![0u8; 256];
        hello[0] = proto::T_HELLO;
        let n = hs.write_message(&proto::hello_payload(proto::local_caps()), &mut hello[1..])?;
        hello.truncate(1 + n);

        // 같은 요청을 0.3초 간격으로 다섯 번까지 보내고, 응답이 없으면 새 요청으로 다시 시작한다.
        'attempt: for _ in 0..5 {
            for addr in &route.direct {
                let _ = route.sock.send_to(&hello, addr);
            }
            // 직접 연결을 먼저 시도할 시간을 준 뒤에 중계를 함께 쓴다.
            if let Some(relay) = route.relay.filter(|_| route.direct.is_empty() || began.elapsed() > Duration::from_millis(1500))
            {
                relay.send(&route.sock, &hello);
            }
            let sent = Instant::now();
            while sent.elapsed() < Duration::from_millis(300) {
                if cancelled() {
                    bail!("연결을 취소했습니다");
                }
                let Ok((n, from)) = route.sock.recv_from(&mut buf) else { continue };
                let Some((path, data)) = proto::unwrap_packet(server, from, &buf[..n]) else { continue };
                let known = match path {
                    Path::Direct(a) => route.direct.contains(&a),
                    relay => route.relay == Some(relay),
                };
                if !known || data.len() < 2 || data[0] != proto::T_WELCOME {
                    continue;
                }
                match hs.read_message(&data[1..], &mut payload) {
                    Ok(m) => return Ok((Session::new(hs)?, Welcome::decode(&payload[..m])?, path)),
                    // 검증에 실패한 응답을 읽고 나면 이 요청은 다시 쓸 수 없다.
                    Err(_) => break 'attempt,
                }
            }
        }
    }
    if cancelled() {
        bail!("연결을 취소했습니다");
    }
    bail!(
        "{}이(가) 응답하지 않습니다. 상대 PC가 켜져 있는지, 주소와 방화벽(UDP 허용), 연결 코드나 비밀번호를 확인하세요. \
         키가 틀리면 상대는 아무 응답도 하지 않습니다.",
        route.label
    )
}

pub fn run(route: Route, opts: ClientOpts) -> Result<()> {
    route.sock.set_read_timeout(Some(Duration::from_millis(100)))?;
    println!("{}에 연결하는 중...", route.label);
    let (sess, welcome, path) = connect(&route, opts.cancel.as_deref())?;
    let caps = welcome.caps.unwrap_or(0) & proto::local_caps().unwrap_or(0);
    println!(
        "연결됨({}): 화면 {}x{} @ {}fps{}{}{}",
        if path.is_relay() { "서버 중계" } else { "직접 연결" },
        welcome.width,
        welcome.height,
        welcome.fps,
        if welcome.mbps > 0 { format!(", {}Mbps", welcome.mbps) } else { String::new() },
        if welcome.view_only { " (상대가 보기 전용으로 열었습니다)" } else { "" },
        if caps & proto::CAP_FEC != 0 { ", 손실 복구 켬" } else { ", 옛 방식 영상" }
    );

    if let Some(f) = &opts.on_connected {
        f(ConnInfo {
            relay: path.is_relay(),
            width: welcome.width,
            height: welcome.height,
            fps: welcome.fps,
            view_only: welcome.view_only,
        });
    }
    // 받는 스레드가 신뢰 통로와 재전송 시각을 자주 챙기도록 짧게 기다린다.
    route.sock.set_read_timeout(Some(Duration::from_millis(2)))?;
    let channel = opts.channel.clone().unwrap_or_default();
    {
        let mut c = channel.inner.lock().unwrap();
        c.connected = true;
        c.caps = caps;
        if caps & proto::CAP_REL == 0 {
            // 상대가 신뢰 통로를 모른다. 연결 전에 넣어 둔 것은 보낼 수 없다.
            c.rel = Reliable::default();
        }
    }
    let link = Arc::new(Link {
        sock: route.sock,
        path,
        sess: Mutex::new(sess),
        start: Instant::now(),
        stop: AtomicBool::new(false),
        cancel: opts.cancel.clone(),
    });
    let queue = Arc::new(FrameQueue::default());
    let stats = Arc::new(Stats::default());
    // 암호화된 첫 패킷. 호스트는 이것을 받아야 연결을 확정한다.
    link.send(&proto::ping(link.now_us()));

    let rx = {
        let (link, queue, stats, channel) = (link.clone(), queue.clone(), stats.clone(), channel.clone());
        let rcfg = RecvCfg {
            caps,
            width: welcome.width,
            height: welcome.height,
            discard_ctrl: opts.channel.is_none() && opts.headless && std::env::var_os("SKYLANE_FEATURE_TEST").is_none(),
        };
        std::thread::spawn(move || recv_loop(&link, &queue, &stats, &channel, rcfg))
    };

    let send_input = !opts.view_only && !welcome.view_only;
    let began = Instant::now();
    let mut last_image = None;
    let result = if opts.headless {
        headless(&opts, &link, &queue, &stats, &channel, send_input, &mut last_image)
    } else {
        let mut host = crate::remote::RemoteHost::new(channel.clone(), welcome.fps, welcome.mbps, opts.remote.clone());
        crate::viewer::run_with(
            &opts,
            &route.label,
            welcome,
            &link,
            &queue,
            &stats,
            send_input,
            &mut last_image,
            &mut host,
            opts.prefs.clone(),
        )
    };

    link.stop.store(true, Ordering::SeqCst);
    link.send(&[proto::K_BYE]);
    let _ = rx.join();
    channel.inner.lock().unwrap().connected = false;

    let secs = began.elapsed().as_secs_f64().max(0.001);
    let frames = stats.frames.load(Ordering::Relaxed);
    let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
    println!(
        "요약: {:.1}초 동안 프레임 {}개(평균 {:.1}fps), {:.2}Mbps, 버린 프레임 {}개, 키프레임 재요청 {}번, 왕복 {}, 화면 지연 {}",
        secs,
        frames,
        frames as f64 / secs,
        ld(&stats.bytes) as f64 * 8.0 / secs / 1e6,
        ld(&stats.dropped),
        ld(&stats.keyreqs),
        fmt_rtt(&stats),
        fmt_lag(&stats, 0, 0),
    );
    if caps & proto::CAP_FEC != 0 {
        println!(
            "손실 복구: 패리티로 살린 조각 {}개, 재전송 요청 {}조각, 다시 받은 조각 {}개, 기한 넘긴 프레임 {}개, 키프레임으로 건너뛴 프레임 {}개",
            ld(&stats.recovered),
            ld(&stats.nacked),
            ld(&stats.retx_got),
            ld(&stats.lost),
            ld(&stats.skipped),
        );
    }
    let n = ld(&stats.ctrl_msgs);
    if n > 0 {
        let hs = *stats.host_stats.lock().unwrap();
        let hs = hs.map_or(String::new(), |(e, f, m)| {
            format!(", 마지막 호스트 측정: 압축 평균 {:.1}ms, {f}fps, {:.1}Mbps", e as f64 / 1000.0, m as f64 / 10.0)
        });
        println!("신뢰 통로로 받은 제어 메시지 {n}개{hs}");
    }
    if let (Some(path), Some((w, h, pixels))) = (&opts.png, &last_image) {
        crate::save_png(path, *w, *h, pixels)?;
        println!("마지막 화면 저장: {} ({w}x{h})", path.display());
    }
    if stats.host_lost.load(Ordering::Relaxed) {
        bail!("상대의 응답이 {}초 동안 없어 연결을 끊었습니다", HOST_TIMEOUT.as_secs());
    }
    result
}

/// 마지막 화면(가로, 세로, 0x00RRGGBB 픽셀). PNG 저장용.
pub(crate) type LastImage = Option<(usize, usize, Vec<u32>)>;

/// 입력을 순번을 붙여 보내고, 호스트가 받았다고 할 때까지 다시 보낸다.
pub(crate) struct InputTx {
    link: Arc<Link>,
    stats: Arc<Stats>,
    next_seq: u32,
    queue: VecDeque<(u32, InputEvent)>,
    last_send: Instant,
    dirty: bool,
}

impl InputTx {
    pub(crate) fn new(link: Arc<Link>, stats: Arc<Stats>) -> Self {
        InputTx { link, stats, next_seq: 0, queue: VecDeque::new(), last_send: Instant::now(), dirty: false }
    }

    pub(crate) fn push(&mut self, ev: InputEvent) {
        self.next_seq += 1;
        self.queue.push_back((self.next_seq, ev));
        self.dirty = true;
    }

    /// 아직 확인받지 못한 입력 수.
    pub(crate) fn backlog(&self) -> usize {
        self.queue.len()
    }

    /// 확인된 것을 지우고, 보낼 것이 있으면 보낸다. 자주 불러야 한다.
    pub(crate) fn pump(&mut self) {
        let acked = self.stats.acked.load(Ordering::Relaxed);
        let mut advanced = false;
        while self.queue.front().is_some_and(|(seq, _)| *seq <= acked) {
            self.queue.pop_front();
            advanced = true;
        }
        if self.queue.is_empty() {
            self.dirty = false;
            return;
        }
        if self.dirty || advanced || self.last_send.elapsed() >= Duration::from_millis(30) {
            let batch: Vec<_> = self.queue.iter().take(proto::MAX_EVENTS_PER_PACKET).copied().collect();
            self.link.send(&proto::encode_input(&batch));
            self.last_send = Instant::now();
            self.dirty = false;
        }
    }

    /// 보낸 입력이 모두 확인될 때까지 최대 `wait` 동안 기다린다.
    pub(crate) fn flush(&mut self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        loop {
            self.pump();
            if self.queue.is_empty() {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// 연결이 끝났으면 그 이유를 돌려준다.
pub(crate) fn ended(link: &Link, stats: &Stats) -> Option<&'static str> {
    if stats.host_bye.load(Ordering::Relaxed) {
        Some("상대가 연결을 끝냈습니다")
    } else if stats.host_lost.load(Ordering::Relaxed) {
        Some("상대의 응답이 없습니다")
    } else if link.stopping() {
        Some("종료 요청")
    } else {
        None
    }
}

/// 일정 간격으로 상태 한 줄을 만든다.
pub(crate) struct StatusLine {
    frames: u64,
    bytes: u64,
    lag: (u64, u64),
    t: Instant,
}

impl StatusLine {
    pub(crate) fn new() -> Self {
        StatusLine { frames: 0, bytes: 0, lag: (0, 0), t: Instant::now() }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.t.elapsed()
    }

    /// 지난번에 부른 뒤로의 상태.
    pub(crate) fn line(&mut self, stats: &Stats) -> String {
        let secs = self.t.elapsed().as_secs_f64().max(0.001);
        let frames = stats.frames.load(Ordering::Relaxed);
        let bytes = stats.bytes.load(Ordering::Relaxed);
        let line = format!(
            "{:.0}fps  {:.1}Mbps  왕복 {}  화면 지연 {}",
            (frames - self.frames) as f64 / secs,
            (bytes - self.bytes) as f64 * 8.0 / secs / 1e6,
            fmt_rtt(stats),
            fmt_lag(stats, self.lag.0, self.lag.1),
        );
        self.frames = frames;
        self.bytes = bytes;
        self.lag = (stats.lag_sum_ms.load(Ordering::Relaxed), stats.lag_count.load(Ordering::Relaxed));
        self.t = Instant::now();
        line
    }
}

fn fmt_rtt(stats: &Stats) -> String {
    match stats.rtt_us.load(Ordering::Relaxed) {
        0 => "측정 안 됨".into(),
        us => format!("{:.1}ms", us as f64 / 1000.0),
    }
}

/// (sum0, count0) 이후의 평균 화면 지연.
fn fmt_lag(stats: &Stats, sum0: u64, count0: u64) -> String {
    let sum = stats.lag_sum_ms.load(Ordering::Relaxed) - sum0;
    let count = stats.lag_count.load(Ordering::Relaxed) - count0;
    if count == 0 { "측정 안 됨".into() } else { format!("{:.0}ms", sum as f64 / count as f64) }
}

/// 받는 스레드 설정.
struct RecvCfg {
    caps: u8,
    /// 연결 응답의 화면 크기(옛 형식 프레임에 채운다).
    width: u16,
    height: u16,
    discard_ctrl: bool,
}

/// 푸는 쪽 대기열 한도. 재전송 기한이 최대 250ms로 늘어, 그동안 밀린 프레임이 한꺼번에 넘어올 때 불필요하게 비우지 않도록 60장으로 둔다.
const MAX_QUEUE: usize = 60;

/// 다 맞춘 프레임을 순서와 키프레임 규칙에 맞게 줄에 넣는다.
struct Delivery {
    /// 처음에는 키프레임부터 받아야 한다.
    need_key: bool,
    last_id: Option<u32>,
}

impl Delivery {
    fn frame(&mut self, f: Frame, queue: &FrameQueue, stats: &Stats) {
        stats.bytes.fetch_add(f.data.len() as u64, Ordering::Relaxed);
        // 키프레임이 아니면 바로 앞 프레임을 넘겨 둔 상태여야 한다.
        if !f.keyframe && self.last_id != Some(f.frame_id.wrapping_sub(1)) {
            if !self.need_key {
                statlog::event(format!("프레임 순서 어긋남(id {}, 직전 {:?}) -> 키프레임 대기", f.frame_id, self.last_id));
            }
            self.need_key = true;
        }
        if self.need_key && !f.keyframe {
            stats.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.need_key = false;
        self.last_id = Some(f.frame_id);
        let mut q = queue.q.lock().unwrap();
        if q.len() >= MAX_QUEUE {
            // 푸는 쪽이 멈춰 있다. 쌓인 것을 버리고 키프레임부터 다시 받는다.
            statlog::event(format!("대기열 {MAX_QUEUE}장 초과: 그리는 쪽이 늦음 -> 비우고 키프레임부터 다시"));
            q.clear();
            self.need_key = true;
            self.last_id = None;
        } else {
            q.push_back(f);
            queue.cv.notify_one();
        }
    }

    fn lost(&mut self, stats: &Stats) {
        if !self.need_key {
            statlog::event("프레임 포기(패킷 유실/기한 초과) -> 키프레임 대기");
        }
        self.need_key = true;
        stats.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// 1초마다 통로에 남기는 상태 한 줄의 기준값.
struct LineSnap {
    t: Instant,
    frames: u64,
    bytes: u64,
    dropped: u64,
    keyreqs: u64,
    recovered: u64,
    retx: u64,
    lag: (u64, u64),
}

impl LineSnap {
    fn take(stats: &Stats) -> Self {
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        LineSnap {
            t: Instant::now(),
            frames: ld(&stats.frames),
            bytes: ld(&stats.bytes),
            dropped: ld(&stats.dropped),
            keyreqs: ld(&stats.keyreqs),
            recovered: ld(&stats.recovered),
            retx: ld(&stats.retx_got),
            lag: (ld(&stats.lag_sum_ms), ld(&stats.lag_count)),
        }
    }

    fn line(&self, stats: &Stats, rtt_ms: f32) -> String {
        let now = LineSnap::take(stats);
        let s = now.t.duration_since(self.t).as_secs_f64().max(0.001);
        let rtt = if rtt_ms > 0.0 { format!("{rtt_ms:.0}ms") } else { "측정 안 됨".into() };
        format!(
            "{:.0}fps · {:.1}Mbps · 왕복 {} · 화면 지연 {} · 버린 프레임 {} · 키프레임 요청 {} · 복구 {} · 재전송 {}",
            (now.frames - self.frames) as f64 / s,
            (now.bytes - self.bytes) as f64 * 8.0 / s / 1e6,
            rtt,
            fmt_lag(stats, self.lag.0, self.lag.1),
            now.dropped - self.dropped,
            now.keyreqs - self.keyreqs,
            now.recovered - self.recovered,
            now.retx - self.retx,
        )
    }
}

/// 패킷을 받아 프레임으로 맞춰 줄에 넣는다. 푸는 일은 하지 않는다(창 스레드가 그래픽카드로 푼다).
/// 신뢰 통로, 소리, 재전송 요청도 여기서 처리한다(창 스레드에 기대지 않는다).
fn recv_loop(link: &Link, queue: &FrameQueue, stats: &Stats, chan: &ClientChannel, cfg: RecvCfg) {
    let mut legacy = Reassembler::default();
    let mut asm = Assembler::default();
    let fec = cfg.caps & proto::CAP_FEC != 0;
    let rel = cfg.caps & proto::CAP_REL != 0;
    let mut buf = [0u8; 2048];
    let mut plain = Vec::new();
    let (mut events, mut nacks) = (Vec::new(), Vec::new());
    let server = match link.path {
        Path::Relay { server, .. } => Some(server),
        Path::Direct(_) => None,
    };
    let mut out = Delivery { need_key: true, last_id: None };
    // 호스트가 연결 직후 키프레임을 한 장 보내 주므로 처음에는 조금 기다렸다가 요청한다.
    let mut last_keyreq: Option<Instant> = None;
    let began = Instant::now();
    let mut last_rx = Instant::now();
    let mut last_ping = Instant::now();
    let mut last_pump = Instant::now();
    // 왕복 시간이 가장 짧았던 측정으로 호스트 시계를 맞춘다.
    let mut best_rtt: Option<u32> = None;
    // 고르게 한 왕복 시간(재전송 요청 시각과 기한에 쓴다).
    let mut srtt: Option<Duration> = None;
    let mut snap = LineSnap::take(stats);

    while !link.stopping() {
        let now = Instant::now();
        if now.duration_since(last_ping) >= Duration::from_millis(500) {
            link.send(&proto::ping(link.now_us()));
            last_ping = now;
        }
        if now.duration_since(last_rx) > HOST_TIMEOUT {
            stats.host_lost.store(true, Ordering::Relaxed);
            break;
        }
        let rtt = srtt.unwrap_or(Duration::from_millis(50));

        // 시간에 따른 일: 재전송 요청, 기한 지난 프레임 포기, 신뢰 통로 돌리기, 키프레임 요청.
        if fec {
            asm.poll(now, rtt, &mut nacks, &mut events);
            if !nacks.is_empty() {
                // 기한 안에 한 번만 물을 수 있는 경우가 많아, 작은 요청을 두 번 보내 요청이 사라질 확률을 줄인다
                // (호스트는 짧은 시간 안의 같은 조각 요청을 중복 억제로 걸러 한 번만 다시 보낸다. 두 번 보내는 것은
                // 도중에 사라질 요청에 대비한 것이고, 둘 다 닿아도 다시 보내기는 한 번이다).
                for m in proto::encode_nacks(&nacks) {
                    link.send(&m);
                    link.send(&m);
                }
                nacks.clear();
            }
            for e in events.drain(..) {
                match e {
                    Event::Frame(f) => out.frame(f, queue, stats),
                    Event::Lost(_) => out.lost(stats),
                }
            }
            let s = asm.stats;
            stats.recovered.store(s.recovered, Ordering::Relaxed);
            stats.nacked.store(s.nacked, Ordering::Relaxed);
            stats.retx_got.store(s.retx_got, Ordering::Relaxed);
            stats.lost.store(s.lost, Ordering::Relaxed);
            stats.skipped.store(s.skipped, Ordering::Relaxed);
        }
        if rel && now.duration_since(last_pump) >= Duration::from_millis(1) {
            pump_reliable(link, chan, srtt, cfg.discard_ctrl, stats);
            last_pump = now;
        }
        out.need_key |= stats.need_key.swap(false, Ordering::Relaxed);
        // 키프레임 요청 간격은 왕복 시간 기준(최소 100ms). 받는 중인 키프레임이 있으면 기다린다.
        let key_every = (rtt * 3 / 2 + Duration::from_millis(30)).max(Duration::from_millis(100));
        if out.need_key
            && !asm.key_in_flight()
            && now.duration_since(began) >= Duration::from_millis(300)
            && last_keyreq.is_none_or(|t| now.duration_since(t) >= key_every)
        {
            link.send(&[proto::K_KEYREQ]);
            last_keyreq = Some(now);
            stats.keyreqs.fetch_add(1, Ordering::Relaxed);
        }
        if snap.t.elapsed() >= Duration::from_secs(1) {
            let rtt_ms = srtt.map_or(0.0, |d| d.as_secs_f32() * 1000.0);
            let line = snap.line(stats, rtt_ms);
            {
                let now_s = LineSnap::take(stats);
                let abnormal = now_s.dropped != snap.dropped || now_s.keyreqs != snap.keyreqs || rtt_ms > 80.0;
                if abnormal || began.elapsed().as_secs() % 10 == 0 {
                    statlog::flush(Some(format!("상태 {line}")));
                } else {
                    statlog::flush(None);
                }
            }
            {
                let mut c = chan.inner.lock().unwrap();
                c.line = line;
                c.rtt_ms = rtt_ms;
            }
            snap = LineSnap::take(stats);
        }

        // 시간 초과(2ms)나 Windows의 UDP 연결 재설정 오류는 무시하고 계속 받는다.
        let Ok((n, from)) = link.sock.recv_from(&mut buf) else { continue };
        let Some((path, data)) = proto::unwrap_packet(server, from, &buf[..n]) else { continue };
        if path != link.path || link.sess.lock().unwrap().open(data, &mut plain).is_err() {
            continue;
        }
        let now = Instant::now();
        last_rx = now;
        match plain.first().copied() {
            Some(proto::K_VFEC) => {
                let Some((hdr, data)) = proto::parse_fec(&plain) else { continue };
                asm.push(hdr, data, now);
                // 다 찬 프레임은 다음 차례(바로 위)에서 곧장 내보낸다.
            }
            Some(proto::K_VIDEO) => {
                let Some((hdr, data)) = proto::parse_video(&plain) else { continue };
                let (frame, lost) = legacy.push(hdr, data);
                if lost {
                    out.lost(stats);
                }
                if let Some(mut f) = frame {
                    (f.width, f.height) = (cfg.width, cfg.height);
                    out.frame(f, queue, stats);
                }
            }
            Some(proto::K_REL | proto::K_REL_ACK) if rel => {
                chan.inner.lock().unwrap().rel.on_packet(&plain, now);
                // 받은 것은 바로 확인한다.
                pump_reliable(link, chan, srtt, cfg.discard_ctrl, stats);
                last_pump = now;
            }
            Some(proto::K_AUDIO) if cfg.caps & proto::CAP_AUDIO != 0 && plain.len() >= 5 => {
                let seq = u32::from_le_bytes(plain[1..5].try_into().unwrap());
                let mut c = chan.inner.lock().unwrap();
                if c.audio.len() >= MAX_AUDIO_QUEUE {
                    c.audio.pop_front();
                }
                c.audio.push_back((seq, plain[5..].to_vec()));
            }
            Some(proto::K_INPUT_ACK) if plain.len() >= 5 => {
                let seq = u32::from_le_bytes(plain[1..5].try_into().unwrap());
                stats.acked.fetch_max(seq, Ordering::Relaxed);
            }
            Some(proto::K_PONG) => {
                if let Some((sent_us, host_ms)) = proto::parse_pong(&plain) {
                    let rtt_us = link.now_us().wrapping_sub(sent_us);
                    if rtt_us < 10_000_000 {
                        stats.rtt_us.store(rtt_us.max(1), Ordering::Relaxed);
                        let sample = Duration::from_micros(rtt_us as u64);
                        srtt = Some(match srtt {
                            Some(s) => (s * 7 + sample) / 8,
                            None => sample,
                        });
                        if best_rtt.is_none_or(|best| rtt_us <= best) {
                            best_rtt = Some(rtt_us);
                            // 응답이 돌아오는 데 왕복의 절반이 걸렸다고 보고 호스트의 지금 시각을 추정한다.
                            let my_ms = link.start.elapsed().as_millis() as i64;
                            stats.clock_off_ms.store(host_ms as i64 + rtt_us as i64 / 2000 - my_ms, Ordering::Relaxed);
                            stats.clock_ok.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
            Some(proto::K_BYE) => {
                stats.host_bye.store(true, Ordering::Relaxed);
                break;
            }
            _ => {}
        }
    }
    let why = if stats.host_lost.load(Ordering::Relaxed) {
        format!("호스트 응답 없음({}초 넘게 아무것도 못 받음)", HOST_TIMEOUT.as_secs())
    } else if stats.host_bye.load(Ordering::Relaxed) {
        "호스트가 연결을 끝냄(BYE)".to_string()
    } else if link.stopping() {
        "이쪽에서 끝냄(종료 요청 또는 연결 끊기)".to_string()
    } else {
        "알 수 없음".to_string()
    };
    statlog::event(format!("연결 종료: {why}"));
    // 종료 직전 줄이 쓰이기 전에 프로세스가 끝나 유실되지 않도록 잠깐 기다린다.
    statlog::drain(Duration::from_millis(200));
}

/// 신뢰 통로를 돌려 보낼 패킷(확인, 다시 보내기, 새 조각)을 보낸다.
/// 바깥 통로가 없으면 받은 제어 메시지는 버리되, 호스트 측정값만 요약에 보이려고 기억한다.
fn pump_reliable(link: &Link, chan: &ClientChannel, rtt: Option<Duration>, discard: bool, stats: &Stats) {
    let mut c = chan.inner.lock().unwrap();
    c.rel.poll(Instant::now(), rtt, &mut |m| link.send(m));
    if discard {
        while let Some(m) = c.rel.recv() {
            stats.ctrl_msgs.fetch_add(1, Ordering::Relaxed);
            if let Ok(crate::ctrl::Ctrl::HostStats { encode_us, fps, mbps_x10 }) = crate::ctrl::Ctrl::decode(&m) {
                *stats.host_stats.lock().unwrap() = Some((encode_us, fps, mbps_x10));
            }
        }
    }
}

/// 창 없이 받기만 한다. `--test-input`이면 정해진 입력을 보내 전달 여부를 확인한다.
/// 창 없이 부가 기능(모니터 전환, 화질, Ctrl+Alt+Del, 파일, 소리)을 끝까지 시험한다.
struct FeatureTest {
    host: crate::remote::RemoteHost,
    done: usize,
    /// 끝났다고 이미 찍은 전송(보내기인가, 전체 크기, 파일 수).
    reported: Vec<(bool, u64, usize)>,
    began: Instant,
}

impl FeatureTest {
    fn new(chan: &Arc<ClientChannel>) -> Self {
        // 소리는 재생하지 않고(같은 PC에서 울리면 되먹임) 받은 패킷 수만 센다.
        let prefs = crate::remote::RemotePrefs { audio: false, clipboard_sync: false };
        FeatureTest {
            host: crate::remote::RemoteHost::new(chan.clone(), 60, 0, prefs),
            done: 0,
            reported: Vec::new(),
            began: Instant::now(),
        }
    }

    fn show(&self, what: &str) {
        use crate::viewer_api::ViewerHost;
        let s = self.host.state();
        let mons: Vec<String> = s.monitors.iter().map(|m| format!("{}#{} {}x{}", m.name, m.index, m.w, m.h)).collect();
        println!(
            "[기능 시험] {what}: 모니터 [{}], 보는 것 {:?}, 소리 {}/{}, 받은 소리 패킷 {}, 전송 '{}', 통계 '{}'",
            mons.join(", "),
            s.target,
            s.audio_on,
            s.audio_ok,
            self.host.audio_packets(),
            s.transfer,
            s.stats
        );
    }

    fn step(&mut self, t: Duration, chan: &Arc<ClientChannel>) {
        use crate::ctrl::{Ctrl, Target};
        use crate::viewer_api::{ViewerCmd, ViewerHost};
        self.host.tick();
        for n in self.host.take_notices() {
            println!("[기능 시험] 안내: {n}");
        }
        for x in self.host.state().transfers {
            let key = (x.upload, x.total, x.files);
            if let Some(fail) = x.finished
                && !self.reported.contains(&key)
            {
                self.reported.push(key);
                println!(
                    "[기능 시험] 전송 끝({:.1}초): {} {}/{}개, {} / {}, 실패 {fail}, 멈춤 {}",
                    self.began.elapsed().as_secs_f64(),
                    if x.upload { "보내기" } else { "받기" },
                    x.files_done,
                    x.files,
                    crate::xfer::bytes(x.done),
                    crate::xfer::bytes(x.total),
                    x.cancelled
                );
            }
        }
        let plan: [(u64, &str); 12] = [
            (2, "state"),
            (3, "all"),
            (6, "quality"),
            (7, "folder"),
            (8, "sas"),
            (9, "files"),
            (12, "audio"),
            (14, "drop"),
            (15, "mon0"),
            (16, "pick"),
            (17, "cancel_dl"),
            (SECS_END.with(|s| *s), "end"),
        ];
        let Some(&(at, what)) = plan.get(self.done) else { return };
        if t < Duration::from_secs(at) {
            return;
        }
        self.done += 1;
        match what {
            "all" => self.host.command(ViewerCmd::SelectTarget { target: Target::All, auto: false }),
            "quality" => self.host.command(ViewerCmd::SetQuality { mbps: 5, fps: 30 }),
            "sas" => self.host.command(ViewerCmd::SendSas),
            // 시험용: 보낸 파일 저장 위치를 원격 화면에서 고르게 한다(호스트는 SKYLANE_TEST_PICK_FOLDER 경로를 고른 것으로 한다).
            "folder" => {
                if std::env::var_os("SKYLANE_FEATURE_PICKFOLDER").is_some() {
                    self.host.command(ViewerCmd::PickRemoteFolder);
                }
            }
            "files" => {
                let paths: Vec<PathBuf> = std::env::var("SKYLANE_FEATURE_FILES")
                    .unwrap_or_default()
                    .split(';')
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect();
                self.host.command(ViewerCmd::SendFiles(paths));
            }
            // 재생은 하지 않고 호스트에 소리만 켜 달라고 한다.
            "audio" => {
                chan.send_ctrl(Ctrl::SetAudio(true).encode());
                // 시험용: 보내던 파일 멈추기.
                if std::env::var_os("SKYLANE_FEATURE_CANCEL").is_some() {
                    self.host.command(ViewerCmd::CancelTransfer { upload: true });
                }
            }
            "mon0" => self.host.command(ViewerCmd::SelectTarget { target: Target::Monitor(0), auto: false }),
            // 끌던 창을 모니터 0에 놓아 달라(호스트는 --dry-input이라 기록만 한다).
            "drop" => self.host.command(ViewerCmd::DropOnMonitor(0)),
            // 원격 PC에서 파일 받기(호스트는 SKYLANE_TEST_PICK에 적힌 파일을 고른 것으로 한다).
            "pick" => self.host.command(ViewerCmd::PickRemoteFiles),
            "cancel_dl" => {
                if std::env::var_os("SKYLANE_FEATURE_CANCEL").is_some() {
                    self.host.command(ViewerCmd::CancelTransfer { upload: false });
                }
            }
            _ => {}
        }
        self.show(what);
        for x in self.host.state().transfers {
            println!(
                "[기능 시험]   전송: {} {} {}/{} 파일 {}/{} 속도 {}/s 끝 {:?}",
                if x.upload { "보내기" } else { "받기" },
                x.name,
                crate::xfer::bytes(x.done),
                crate::xfer::bytes(x.total),
                x.files_done,
                x.files,
                crate::xfer::bytes(x.rate as u64),
                x.finished
            );
        }
    }
}

thread_local! {
    /// 기능 시험의 마지막 단계(초). SKYLANE_FEATURE_END로 바꾼다(큰 파일 시험).
    static SECS_END: u64 = std::env::var("SKYLANE_FEATURE_END").ok().and_then(|v| v.parse().ok()).unwrap_or(18);
}

fn headless(
    opts: &ClientOpts,
    link: &Arc<Link>,
    queue: &FrameQueue,
    stats: &Arc<Stats>,
    chan: &Arc<ClientChannel>,
    send_input: bool,
    last_image: &mut LastImage,
) -> Result<()> {
    let began = Instant::now();
    // 시험용: SKYLANE_REL_TEST_MB=N이면 신뢰 통로로 N MB를 보내고 다 확인받을 때까지 걸린 시간을 잰다.
    let rel_test_mb: usize = std::env::var("SKYLANE_REL_TEST_MB").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    let mut rel_test: Option<Instant> = None;
    if rel_test_mb > 0 {
        if chan.caps() & proto::CAP_REL == 0 {
            println!("신뢰 통로 시험: 상대가 신뢰 통로를 몰라 건너뜁니다");
        } else {
            for i in 0..rel_test_mb * 16 {
                chan.send_ctrl(vec![(i % 251) as u8; 64 * 1024]);
            }
            rel_test = Some(Instant::now());
        }
    }
    let mut dec = H264Decoder::new()?;
    let mut tx = InputTx::new(link.clone(), stats.clone());
    let mut script: VecDeque<InputEvent> = if opts.test_input && send_input { test_script().into() } else { VecDeque::new() };
    let sent_total = script.len() as u32;
    let mut status = StatusLine::new();
    let mut last_feed = Instant::now();
    // 시험용: SKYLANE_FEATURE_TEST=1이면 창 대신 같은 부품(RemoteHost)으로 부가 기능을 차례로 눌러 본다.
    let mut feature = std::env::var("SKYLANE_FEATURE_TEST").is_ok_and(|v| v == "1").then(|| FeatureTest::new(chan));
    let mut last_size = (0usize, 0usize);

    loop {
        if let Some(t) = &mut feature {
            t.step(began.elapsed(), chan);
        }
        if stats.host_bye.load(Ordering::Relaxed) {
            println!("상대가 연결을 끝냈습니다");
            break;
        }
        if link.stopping() || stats.host_lost.load(Ordering::Relaxed) {
            break;
        }
        if opts.secs.is_some_and(|s| began.elapsed() >= Duration::from_secs(s)) {
            break;
        }
        let frames = queue.drain(Duration::from_millis(5));
        let count = frames.len();
        for (i, f) in frames.into_iter().enumerate() {
            match dec.decode(&f.data) {
                Ok(Some((w, h, rgb))) => {
                    stats.shown(link, f.ts);
                    if feature.is_some() && (w, h) != last_size {
                        println!("[기능 시험] 받은 화면 크기: {w}x{h}");
                        last_size = (w, h);
                    }
                    if opts.png.is_some() && i + 1 == count {
                        *last_image = Some((w, h, rgb.to_vec()));
                    }
                }
                Ok(None) => {}
                Err(_) => stats.decode_failed(),
            }
        }
        // 첫 화면을 받은 뒤부터 20ms마다 입력 하나씩 보낸다.
        if stats.frames.load(Ordering::Relaxed) > 0 && last_feed.elapsed() >= Duration::from_millis(20) {
            if let Some(ev) = script.pop_front() {
                tx.push(ev);
                last_feed = Instant::now();
            }
        }
        tx.pump();
        if let Some(t) = rel_test.filter(|_| chan.queued_bytes() == 0) {
            let s = t.elapsed().as_secs_f64();
            println!(
                "신뢰 통로 시험: {rel_test_mb}MB를 {s:.2}초에 보내고 모두 확인받음({:.1}Mbps)",
                rel_test_mb as f64 * 8.388608 / s
            );
            rel_test = None;
        }
        if status.elapsed() >= Duration::from_secs(1) {
            let old = status.line(stats);
            // 받는 스레드가 1초마다 만드는 더 자세한 줄이 있으면 그것을 보인다.
            let line = chan.stats_line();
            println!("수신 중: {}", if line.is_empty() { old } else { line });
        }
    }
    if rel_test.is_some() {
        println!("신뢰 통로 시험: 끝날 때까지 다 보내지 못함(남은 {}바이트)", chan.queued_bytes());
    }

    if opts.test_input {
        for ev in script.drain(..) {
            tx.push(ev);
        }
        let ok = tx.flush(Duration::from_secs(2));
        let acked = stats.acked.load(Ordering::Relaxed);
        println!("입력 전달 시험: 보낸 {sent_total}건 중 상대가 확인한 것 {acked}건");
        if !ok || acked != sent_total {
            bail!("입력이 모두 전달되지 않았습니다");
        }
    }
    if stats.frames.load(Ordering::Relaxed) == 0 {
        bail!("화면을 한 장도 받지 못했습니다");
    }
    Ok(())
}

/// 전달 시험용 입력. 호스트를 `--dry-input`으로 띄워 두고 쓴다.
fn test_script() -> Vec<InputEvent> {
    let mut v = Vec::new();
    for i in 0..=40u32 {
        v.push(InputEvent::MouseMove { x: (i * 65535 / 40) as u16, y: (i * 65535 / 40) as u16 });
    }
    v.push(InputEvent::MouseButton { button: 0, down: true });
    v.push(InputEvent::MouseButton { button: 0, down: false });
    v.push(InputEvent::Wheel { delta: -120 });
    v.push(InputEvent::Key { vk: 0x41, down: true, ext: false });
    v.push(InputEvent::Key { vk: 0x41, down: false, ext: false });
    // 일부러 떼지 않는다. 연결이 끝날 때 호스트가 스스로 떼는지 본다.
    v.push(InputEvent::Key { vk: 0xA0, down: true, ext: false });
    v
}
