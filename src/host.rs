//! 호스트: 이 PC의 화면을 보내고, 받은 입력을 이 PC에 적용한다.

use crate::STOP;
use crate::account::{self, DevId, Keys, Msg, SrvLink};
use crate::capture::Grab;
use crate::ctrl::{Ctrl, Target};
use crate::input::Injector;
use crate::proto::{self, Path, RetxStore, Session, Welcome};
use crate::reliable::Reliable;
use crate::screen::Source;
use anyhow::{Result, bail};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;

/// 계정으로 켜 둘 때 필요한 정보.
pub struct AccountHost {
    pub server: SocketAddr,
    pub id: String,
    pub keys: Keys,
    pub device: DevId,
    pub name: String,
}

/// 화면 쪽(GUI)이 호스트를 끄고 상태를 읽을 때 쓴다.
#[derive(Default)]
pub struct HostCtl {
    /// 켜면 이 호스트만 끝낸다(프로그램 전체 종료는 `STOP`).
    pub stop: AtomicBool,
    /// 계정 서버에 등록돼 다른 PC의 목록에 보인다.
    pub registered: AtomicBool,
    /// 지금 누가 이 PC를 보고 있다.
    pub streaming: AtomicBool,
    /// 압축 방식 이름(예: 그래픽카드 이름 또는 CPU).
    pub engine: Mutex<String>,
}

impl HostCtl {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst) || STOP.load(Ordering::SeqCst)
    }
}

/// 호스트와 바깥 기능(제어 메시지, 소리)이 주고받는 통로. Arc로 나눠 쓴다.
///
/// - 제어 메시지(ctrl 바이트)는 신뢰 통로로 오간다. 상대가 신뢰 통로(CAP_REL)를 모르거나 연결이 없으면 보낸 것은 버린다.
/// - 새 상대가 확정될 때마다 `generation()`이 1 늘고 이전 상대의 줄(보낼 것, 받은 것)은 비운다.
///   끊기면 `generation()`은 그대로이고 `connected()`가 false가 된다.
#[derive(Default)]
pub struct HostChannel {
    inner: Mutex<ChanInner>,
    link: Mutex<Option<ChanLink>>,
    /// 바깥 기능(hostside)이 보내는 일(모니터 전환, 화질)을 전송 루프가 가져간다.
    req: Mutex<Requests>,
    audio_on: AtomicBool,
    audio_ok: AtomicBool,
}

/// 전송 루프가 처리할 요청.
#[derive(Default)]
struct Requests {
    target: Option<Target>,
    /// 끌던 창을 이 모니터(MonInfo.index)로 옮겨 놓는다.
    drop: Option<u8>,
    quality: Option<(u16, u8)>,
    /// HostInfo를 다시 보낸다.
    info: bool,
}

#[derive(Default)]
struct ChanInner {
    rel: Reliable,
    generation: u64,
    connected: bool,
    caps: u8,
    /// 바깥 통로가 없어 버린 제어 메시지 수와 바이트(시험 확인용).
    dropped_msgs: u64,
    dropped_bytes: u64,
}

/// 소리를 바로 보내려고 호스트가 켜져 있는 동안 걸어 두는 길.
#[allow(dead_code)] // send_audio가 쓴다(소리 기능이 붙으면 불린다).
struct ChanLink {
    sock: UdpSocket,
    shared: Arc<Mutex<Shared>>,
}

#[allow(dead_code)] // 리더가 제어/소리 기능을 얹을 때 부른다.
impl HostChannel {
    /// 신뢰 통로로 보낼 제어 메시지(ctrl::Ctrl::encode 결과).
    pub fn send_ctrl(&self, msg: Vec<u8>) {
        let mut i = self.inner.lock().unwrap();
        if i.connected && i.caps & proto::CAP_REL != 0 {
            i.rel.send(msg);
        }
    }

    /// 상대가 보낸 제어 메시지를 순서대로 하나 꺼낸다.
    pub fn recv_ctrl(&self) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().rel.recv()
    }

    /// 소리 패킷 하나를 바로 보낸다(비신뢰). 연결이 없거나 상대가 소리(CAP_AUDIO)를 모르면 버린다.
    pub fn send_audio(&self, seq: u32, packet: &[u8]) {
        let link = self.link.lock().unwrap();
        let Some(l) = link.as_ref() else { return };
        let mut sh = l.shared.lock().unwrap();
        let Some(p) = sh.peer.as_mut() else { return };
        if p.caps & proto::CAP_AUDIO == 0 {
            return;
        }
        let mut msg = Vec::with_capacity(5 + packet.len());
        msg.push(proto::K_AUDIO);
        msg.extend_from_slice(&seq.to_le_bytes());
        msg.extend_from_slice(packet);
        let mut pkt = Vec::with_capacity(msg.len() + 32);
        if p.sess.seal(&msg, &mut pkt).is_ok() {
            p.path.send(&l.sock, &pkt);
        }
    }

    /// 새 상대가 확정될 때마다 1씩 는다(처음 연결 전에는 0).
    pub fn generation(&self) -> u64 {
        self.inner.lock().unwrap().generation
    }

    pub fn connected(&self) -> bool {
        self.inner.lock().unwrap().connected
    }

    /// 지금 상대와 함께 쓸 수 있는 기능(상대가 알린 CAPS와 이 프로그램의 CAPS가 모두 가진 것). 옛 프로그램이면 0.
    pub fn caps(&self) -> u8 {
        self.inner.lock().unwrap().caps
    }

    /// 신뢰 통로에 쌓여 아직 확인받지 못한 바이트(파일을 보낼 때 속도를 맞추는 데 쓴다).
    pub fn queued_bytes(&self) -> usize {
        self.inner.lock().unwrap().rel.queued_bytes()
    }

    /// 보여 줄 모니터를 바꿔 달라(전송 루프가 다음 차례에 화면 잡기를 새로 연다).
    pub fn request_target(&self, t: Target) {
        self.req.lock().unwrap().target = Some(t);
    }

    /// 지금 끌고 있는 것을 이 모니터로 옮겨 놓아 달라.
    pub fn request_drop(&self, monitor: u8) {
        self.req.lock().unwrap().drop = Some(monitor);
    }

    /// 화질(Mbps)과 프레임 수를 바꿔 달라.
    pub fn request_quality(&self, mbps: u16, fps: u8) {
        self.req.lock().unwrap().quality = Some((mbps, fps));
    }

    /// 소리 상태를 알리고 HostInfo를 다시 보내게 한다.
    pub fn set_audio_state(&self, on: bool, ok: bool) {
        self.audio_on.store(on, Ordering::Relaxed);
        self.audio_ok.store(ok, Ordering::Relaxed);
        self.req.lock().unwrap().info = true;
    }

    fn take_requests(&self) -> Requests {
        std::mem::take(&mut *self.req.lock().unwrap())
    }

    fn on_peer(&self, caps: u8) {
        let mut i = self.inner.lock().unwrap();
        i.generation += 1;
        i.connected = true;
        i.caps = caps;
        i.rel = Reliable::default();
    }

    fn on_gone(&self) {
        self.inner.lock().unwrap().connected = false;
    }
}

pub struct HostOpts {
    /// 화면 쪽에서 끄고 상태를 읽을 수 있게 한다. 없으면 `STOP`으로만 끝난다.
    pub ctl: Option<Arc<HostCtl>>,
    pub bind: SocketAddr,
    /// 연결 코드로 받는다.
    pub code: Option<String>,
    /// 같은 계정의 PC에서 오는 연결을 받는다.
    pub account: Option<AccountHost>,
    pub monitor: Option<usize>,
    pub scale: usize,
    pub fps: u32,
    pub mbps: u32,
    pub view_only: bool,
    pub dry_input: bool,
    /// 그래픽카드를 쓰지 않고 CPU로만 압축한다.
    pub software: bool,
    /// 안내와 통계 출력을 줄인다(다른 화면과 함께 뜰 때).
    pub quiet: bool,
    pub max_secs: Option<u64>,
    /// 제어 메시지와 소리를 주고받을 통로. None이면 안에서 만들고 받은 제어 메시지는 버린다.
    pub channel: Option<Arc<HostChannel>>,
}

struct Peer {
    path: Path,
    sess: Session,
    /// 이 연결을 만든 연결 요청과 그 응답. 같은 요청이 다시 오면 응답만 다시 보낸다.
    hello: Vec<u8>,
    reply: Vec<u8>,
    last_seen: Instant,
    need_key: bool,
    last_seq: u32,
    injector: Injector,
    /// 함께 쓸 수 있는 기능(상대 CAPS와 내 CAPS가 모두 가진 것).
    caps: u8,
    /// 재전송 요청에 답하려고 보관하는 최근 프레임 조각(새 영상 형식일 때만).
    store: RetxStore,
}

#[derive(Default)]
struct Shared {
    /// 지금 조작 중인 상대.
    peer: Option<Peer>,
    /// 연결 요청에는 답했지만 아직 암호화된 첫 패킷을 받지 못한 상대들.
    /// 첫 패킷이 검증되어야 `peer`가 된다(가로챈 연결 요청을 다시 보내 기존 연결을 끊는 것을 막는다).
    /// 상대가 여러 길(내부 주소, 공인 주소, 중계)로 동시에 요청하므로 여럿을 기억한다.
    pending: Vec<Peer>,
    /// 지금 상대에게서 받은 재전송 요청 수와 다시 보낸 영상 조각 수.
    nacks: u64,
    resent: u64,
    /// 받은 마우스 좌표를 펼칠 영역(지금 잡는 모니터, 모든 모니터면 전체). 모니터를 바꾸면 갱신한다.
    input_rect: RECT,
}

const PEER_TIMEOUT: Duration = Duration::from_secs(5);
/// 한 프레임에서 이 개수까지는 한꺼번에 보내고, 그 뒤로는 간격을 둔다(큰 키프레임이 공유기에서 넘치지 않게).
const BURST_PACKETS: usize = 16;
const PACE_PER_PACKET: Duration = Duration::from_micros(120);
/// 조각 사이 대기의 아래쪽 한계(이보다 촘촘하게는 보내지 않는다).
const PACE_MIN: Duration = Duration::from_micros(60);
/// 같은 조각에 대한 재전송 요청이 이 시간 안에 또 오면 다시 보내지 않는다(요청은 두 번씩 오고, 다시 보낸 조각이 아직 가는 중일 수 있다).
const RESEND_DEDUPE: Duration = Duration::from_millis(15);
const RESEND_DEDUPE_MAX: usize = 4096;
/// 조각 번호 자리에 쓰는 값: "프레임 데이터 조각 전부"를 요청한 경우.
const WHOLE_FRAME: u16 = u16::MAX;

/// 한 프레임을 보낼 때 BURST 뒤 조각마다 둘 대기 시간. 보내는 스레드가 캡처와 압축도 해야 하므로
/// 프레임 간격의 절반 안에 다 보내려고 그 절반을 남은 조각 수로 나누되 60us~120us 안으로 한다. 조각이 BURST 이하면 대기 없음.
fn pace_per_packet(interval: Duration, packets: usize) -> Duration {
    if packets <= BURST_PACKETS {
        return Duration::ZERO;
    }
    let ns = (interval.as_nanos() / 2) / (packets - BURST_PACKETS) as u128;
    let ns = ns.clamp(PACE_MIN.as_nanos(), PACE_PER_PACKET.as_nanos());
    Duration::from_nanos(ns as u64)
}

/// 다시 보낼 (프레임, 조각)마다 '실제 발송 예정 시각'을 적어 두고, 그 시각부터 15ms 안에 같은 조각 요청이 또 오면 거른다.
/// 예정 시각이 아직 오지 않은(대기열에서 기다리는) 조각도 막는다.
#[derive(Default)]
struct ResendDedupe {
    seen: std::collections::HashMap<(u32, u16), Instant>,
}

impl ResendDedupe {
    /// 지금 이 조각을 새로 다시 보내도 되면 true(기록은 하지 않는다. 대기열에 실제로 넣은 뒤 `record`).
    fn allow(&self, key: (u32, u16), now: Instant) -> bool {
        !self.seen.get(&key).is_some_and(|due| now < *due + RESEND_DEDUPE)
    }

    /// 이 조각의 발송 예정 시각 `due`를 적는다.
    fn record(&mut self, key: (u32, u16), due: Instant, now: Instant) {
        if self.seen.len() >= RESEND_DEDUPE_MAX && !self.seen.contains_key(&key) {
            self.seen.retain(|_, d| now < *d + RESEND_DEDUPE);
            if self.seen.len() >= RESEND_DEDUPE_MAX {
                // 아직도 많으면 예정 시각이 오래된 것부터 절반을 비운다.
                let mut times: Vec<Instant> = self.seen.values().copied().collect();
                times.sort_unstable();
                let cut = times[times.len() / 2];
                self.seen.retain(|_, d| *d > cut);
            }
        }
        self.seen.insert(key, due);
    }

    fn clear(&mut self) {
        self.seen.clear();
    }
}

/// 재전송 요청 하나로 다시 보내는 최대 조각 수.
const MAX_RESEND: usize = 600;
/// 보낼 시각을 기다리는 재전송 조각 대기열의 상한(넘으면 새 조각은 버린다. 받는 쪽이 다시 요청한다).
const RESEND_QUEUE_MAX: usize = 2048;
/// 보낼 시각이 이보다 조금 뒤여도 지금 보낸다(Windows 소켓 읽기 시간 제한이 ms 단위라 1ms 묶음으로 보낸다).
const RESEND_SLACK: Duration = Duration::from_millis(1);

/// 재전송 요청 한 항목에서 이번에 보낼 수 있는 조각 수.
/// `requested`는 요청한 조각 수(None이면 '데이터 조각 전부'), `budget`은 MAX_RESEND 예산에서 남은 수.
fn resend_limit(requested: Option<usize>, budget: usize) -> usize {
    requested.map_or(budget, |r| r.min(budget))
}

/// 한 재전송 요청 건에서 `k`번째(0부터)로 대기열에 넣는 조각의 보낼 시각: 첫 BURST_PACKETS개는 지금, 그 뒤는 조각마다 PACE_PER_PACKET씩.
fn resend_due(now: Instant, k: usize) -> Instant {
    if k < BURST_PACKETS {
        now
    } else {
        now + PACE_PER_PACKET.saturating_mul((k - BURST_PACKETS).min(u32::MAX as usize) as u32)
    }
}

/// 보낼 시각이 있는 재전송 조각 대기열(보낼 시각 순서. 같은 시각은 넣은 순서). 받는 스레드가 기다리지 않고 틈틈이 비운다.
#[derive(Default)]
struct ResendQueue {
    q: std::collections::VecDeque<(Instant, Vec<u8>, Path)>,
}

impl ResendQueue {
    /// 대기열에 넣는다. 가득 찼으면 버리고 false.
    fn push(&mut self, due: Instant, pkt: Vec<u8>, path: Path) -> bool {
        if self.q.len() >= RESEND_QUEUE_MAX {
            return false;
        }
        // 먼저 온 요청의 뒤쪽 조각(먼 미래)보다 새 요청의 첫 조각이 앞서 나가도록 시각 순서로 끼워 넣는다.
        let at = self.q.partition_point(|(d, _, _)| *d <= due);
        self.q.insert(at, (due, pkt, path));
        true
    }

    /// 보낼 시각이 `now + RESEND_SLACK` 이하인 맨 앞 조각을 꺼낸다.
    fn pop_due(&mut self, now: Instant) -> Option<(Vec<u8>, Path)> {
        if self.q.front().is_some_and(|(d, _, _)| *d <= now + RESEND_SLACK) {
            self.q.pop_front().map(|(_, pkt, path)| (pkt, path))
        } else {
            None
        }
    }

    /// 다음 조각을 보낼 시각.
    fn next_due(&self) -> Option<Instant> {
        self.q.front().map(|(d, _, _)| *d)
    }

    fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    fn clear(&mut self) {
        self.q.clear();
    }
}

/// 받는 스레드의 소켓 읽기 시간 제한: 대기열이 비면 `base`, 아니면 다음 조각 시각까지 남은 시간(`base`보다 길지 않게, 최소 1ms).
fn recv_timeout(base: Duration, next_due: Option<Instant>, now: Instant) -> Duration {
    match next_due {
        Some(d) => base.min(d.saturating_duration_since(now)).max(Duration::from_millis(1)),
        None => base,
    }
}

pub fn run(opts: HostOpts) -> Result<()> {
    let ctl = opts.ctl.clone().unwrap_or_default();
    let channel = opts.channel.clone().unwrap_or_default();
    let mut psks = Vec::new();
    if let Some(code) = &opts.code {
        psks.push(proto::psk_from_code(code)?);
    }
    if let Some(a) = &opts.account {
        psks.push(account::peer_psk(&a.keys.e2e));
    }
    if psks.is_empty() {
        bail!("연결 코드나 계정이 있어야 호스트를 켤 수 있습니다");
    }
    let src = Source::open(&opts, false)?;
    let (w, h) = src.size();
    if w > u16::MAX as usize || h > u16::MAX as usize {
        bail!("화면이 너무 큽니다: {w}x{h}");
    }
    let welcome = Welcome {
        width: w as u16,
        height: h as u16,
        fps: opts.fps.min(255) as u8,
        view_only: opts.view_only,
        caps: proto::local_caps(),
        mbps: opts.mbps.clamp(1, 255) as u8,
    };

    let sock = proto::udp_socket(opts.bind)?;
    let idle_timeout = Duration::from_millis(if opts.account.is_some() { 50 } else { 200 });
    sock.set_read_timeout(Some(idle_timeout))?;
    let shared = Arc::new(Mutex::new(Shared { input_rect: src.input_rect(), ..Default::default() }));
    let start = Instant::now();
    let mon = src.monitor().clone();
    *ctl.engine.lock().unwrap() = src.name();
    *channel.link.lock().unwrap() = Some(ChanLink { sock: sock.try_clone()?, shared: shared.clone() });

    if opts.quiet {
        println!("이 PC 화면을 내보낼 준비가 됐습니다: {}x{} -> {w}x{h}, {}", mon.width(), mon.height(), src.name());
    } else {
        println!("== Skylane 호스트 ==");
        println!("화면: {} {}x{} -> 전송 {w}x{h} @ {}fps, {}Mbps", mon.name, mon.width(), mon.height(), opts.fps, opts.mbps);
        println!("압축: {}", src.name());
        println!("포트: UDP {}", sock.local_addr()?.port());
        if let Some(code) = &opts.code {
            println!("연결 코드: {code}");
            println!("이 코드를 아는 사람은 이 PC를 조작할 수 있습니다.");
        }
        if let Some(a) = &opts.account {
            println!("계정: {} (이 PC 이름: {})", a.id, a.name);
        }
        if welcome.caps.is_none() {
            println!("기능 알림을 끈 시험 모드(SKYLANE_CAPS=0): 옛 방식으로만 보냅니다");
        }
        println!("종료는 Ctrl+C.");
    }
    if opts.view_only {
        println!("보기 전용: 원격 입력을 받지 않습니다");
    }
    if opts.dry_input {
        println!("입력 기록 모드: 받은 입력을 실제로 넣지 않고 기록만 합니다");
    }

    let account = opts.account.as_ref().map(|a| AccountRx {
        link: SrvLink::new(a.server, &a.id, a.keys.auth, false),
        register: Msg::Register {
            device: a.device,
            hosting: true,
            name: a.name.clone(),
            locals: account::local_candidates(&sock, a.server),
        },
        last_register: None,
        announced: false,
        warned: false,
        since: Instant::now(),
        punches: Vec::new(),
        ctl: ctl.clone(),
    });
    let rx = Rx {
        sock: sock.try_clone()?,
        shared: shared.clone(),
        psks,
        welcome,
        view_only: opts.view_only,
        dry: opts.dry_input,
        start,
        account,
        ctl: ctl.clone(),
        channel: channel.clone(),
        discard_ctrl: false,
        idle_timeout,
    };
    let rx = std::thread::spawn(move || recv_loop(rx));
    // 소리, 클립보드, 파일, Ctrl+Alt+Del 같은 부가 기능(신뢰 통로 위).
    let side = Some(crate::hostside::spawn(channel.clone(), ctl.clone(), opts.dry_input));

    let mut slot = Some(src);
    let result = send_loop(&opts, &ctl, &channel, &mut slot, &sock, &shared, start);

    // 이 호스트의 받는 쪽만 멈춘다(프로그램 전체의 STOP은 건드리지 않는다).
    ctl.stop.store(true, Ordering::SeqCst);
    ctl.streaming.store(false, Ordering::SeqCst);
    ctl.registered.store(false, Ordering::SeqCst);
    let _ = rx.join();
    if let Some(s) = side {
        let _ = s.join();
    }
    *channel.link.lock().unwrap() = None;
    let mut sh = shared.lock().unwrap();
    if let Some(p) = &mut sh.peer {
        p.injector.release_all();
        let mut pkt = Vec::new();
        if p.sess.seal(&[proto::K_BYE], &mut pkt).is_ok() {
            p.path.send(&sock, &pkt);
        }
    }
    channel.on_gone();
    let (n, b) = {
        let i = channel.inner.lock().unwrap();
        (i.dropped_msgs, i.dropped_bytes)
    };
    if n > 0 && !opts.quiet {
        println!("신뢰 통로로 받은 제어 메시지 {n}개({b}바이트, 받을 곳이 없어 버림)");
    }
    if !opts.quiet {
        println!("호스트 종료");
    }
    result
}

/// 1초 단위 호스트 측정값(상대에게 HostStats로 알린다).
struct Meter {
    t: Instant,
    frames: u32,
    bytes: usize,
    encode_us: u64,
    encodes: u32,
}

impl Meter {
    fn new() -> Self {
        Meter { t: Instant::now(), frames: 0, bytes: 0, encode_us: 0, encodes: 0 }
    }
}

fn send_loop(
    opts: &HostOpts,
    ctl: &HostCtl,
    channel: &HostChannel,
    slot: &mut Option<Source>,
    sock: &UdpSocket,
    shared: &Arc<Mutex<Shared>>,
    start: Instant,
) -> Result<()> {
    // 화질과 프레임 수는 상대가 바꿀 수 있다(SetQuality).
    let (mut fps, mut mbps) = (opts.fps.max(1), opts.mbps.max(1));
    let mut interval = Duration::from_secs_f64(1.0 / fps as f64);
    // 화면이 새로 그려지는 때가 조금 흔들려도 한 프레임을 놓치지 않게, 정한 때보다 이만큼 일찍 와도 보낸다.
    // 대신 다음 차례는 '정한 때 + 간격'으로 잡아(압축이 끝난 때가 아니라) 평균이 설정 fps에 맞게 한다.
    let mut slack = (interval / 4).min(Duration::from_millis(3));
    let mut last_gen = 0u64;
    let mut next_due = Instant::now();
    let (mut frame_id, mut dirty, mut want_key) = (0u32, false, false);
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let (mut stat_t, mut stat_frames, mut stat_bytes) = (Instant::now(), 0u32, 0usize);
    let mut meter = Meter::new();
    let mut capture_failing: Option<Instant> = None;
    // 화면이 UAC 보안 데스크톱이나 잠금 화면이라 멈춘 까닭을 이번에 이미 알렸다(보통 화면으로 돌아오면 다시 알린다).
    let mut told_blocked = false;
    let mut last_reopen: Option<Instant> = None;

    while !ctl.stopping() {
        if opts.max_secs.is_some_and(|m| start.elapsed() >= Duration::from_secs(m)) {
            break;
        }
        let active = {
            let mut sh = shared.lock().unwrap();
            match &mut sh.peer {
                Some(p) if p.last_seen.elapsed() > PEER_TIMEOUT => {
                    println!("연결 끊김(응답 없음): {}", p.path);
                    p.injector.release_all();
                    sh.peer = None;
                    channel.on_gone();
                    false
                }
                Some(p) => {
                    want_key |= std::mem::take(&mut p.need_key);
                    true
                }
                None => false,
            }
        };
        ctl.streaming.store(active, Ordering::Relaxed);
        if !active {
            // 연결이 없으면 화면을 잡지 않는다.
            std::thread::sleep(Duration::from_millis(20));
            (dirty, want_key) = (false, false);
            (stat_t, stat_frames, stat_bytes) = (Instant::now(), 0, 0);
            meter = Meter::new();
            continue;
        }

        // 바깥 기능이 보낸 요청(모니터 전환, 화질)과 새 상대에게 보낼 화면 정보.
        let mut req = channel.take_requests();
        let cur_gen = channel.generation();
        if cur_gen != last_gen {
            last_gen = cur_gen;
            req.info = true;
            // 새로 붙은 쪽에도 화면이 멈춘 까닭을 알린다.
            told_blocked = false;
        }
        let new_size_ok = shared.lock().unwrap().peer.as_ref().is_some_and(|p| p.caps & proto::CAP_FEC != 0);
        if let Some(m) = req.drop {
            drop_on_monitor(shared, m, opts.quiet);
        }
        if let Some((m, f)) = req.quality {
            let (m, f) = ((m as u32).clamp(1, 100), (f as u32).clamp(10, 240));
            if (m, f) != (mbps, fps) {
                let src = slot.as_mut().expect("화면 잡기");
                if f == fps && src.is_gpu() && src.set_bitrate(m * 1_000_000).is_ok() {
                    mbps = m;
                } else {
                    let (t, cpu) = (src.target(), !src.is_gpu());
                    match reopen(opts, slot, (t, f, m, cpu), (fps, mbps), !new_size_ok)? {
                        Ok(()) => {
                            (mbps, fps) = (m, f);
                            want_key = true;
                        }
                        Err(why) => notice(channel, &format!("화질을 바꾸지 못했어요: {why}")),
                    }
                }
                interval = Duration::from_secs_f64(1.0 / fps as f64);
                slack = (interval / 4).min(Duration::from_millis(3));
                if !opts.quiet {
                    println!("화질: {mbps}Mbps, {fps}fps");
                }
                req.info = true;
            }
        }
        if let Some(t) = req.target {
            let cur = slot.as_ref().expect("화면 잡기");
            if t == cur.target() {
                req.info = true;
            } else if !new_size_ok {
                notice(channel, "상대 프로그램이 옛 버전이라 모니터를 바꿀 수 없어요");
            } else {
                let cpu = !cur.is_gpu();
                match reopen(opts, slot, (t, fps, mbps, cpu), (fps, mbps), false)? {
                    Ok(()) => {
                        let src = slot.as_ref().expect("화면 잡기");
                        if !opts.quiet {
                            let (w, h) = src.size();
                            println!("화면 전환: {} {w}x{h}", src.monitor().name);
                        }
                        *ctl.engine.lock().unwrap() = src.name();
                        let rect = src.input_rect();
                        let mut sh = shared.lock().unwrap();
                        sh.input_rect = rect;
                        if let Some(p) = &mut sh.peer {
                            p.injector.release_all();
                            p.injector.set_rect(rect);
                        }
                        want_key = true;
                        dirty = false;
                    }
                    Err(why) => notice(channel, &format!("그 화면으로 바꾸지 못했어요: {why}")),
                }
                req.info = true;
            }
        }
        let src = slot.as_mut().expect("화면 잡기");
        if req.info && channel.caps() & proto::CAP_REL != 0 {
            let m = Ctrl::HostInfo {
                monitors: src.monitors(),
                target: src.target(),
                engine: src.name(),
                audio: channel.audio_on.load(Ordering::Relaxed),
                audio_ok: channel.audio_ok.load(Ordering::Relaxed),
            };
            channel.send_ctrl(m.encode());
        }

        // 1초마다 측정값을 상대에게 알린다(신뢰 통로가 있을 때).
        if meter.t.elapsed() >= Duration::from_secs(1) {
            let s = meter.t.elapsed().as_secs_f64();
            if channel.caps() & proto::CAP_REL != 0 {
                let m = Ctrl::HostStats {
                    encode_us: (meter.encode_us / meter.encodes.max(1) as u64) as u32,
                    fps: (meter.frames as f64 / s).round() as u16,
                    mbps_x10: (meter.bytes as f64 * 8.0 / s / 1e5).round().min(u16::MAX as f64) as u16,
                };
                channel.send_ctrl(m.encode());
            }
            meter = Meter::new();
        }

        // 보낼 것이 밀려 있으면 다음 전송 시각까지만, 아니면 한 프레임 간격만큼 새 화면을 기다린다.
        let timeout = if dirty { next_due.saturating_duration_since(Instant::now() + slack) } else { interval };
        let timeout_ms = (timeout.as_micros().div_ceil(1000) as u32).max(1);
        match src.grab(timeout_ms) {
            Ok(Grab::New) => {
                dirty = true;
                capture_failing = None;
                told_blocked = false;
            }
            Ok(Grab::Unchanged) => {
                capture_failing = None;
                told_blocked = false;
            }
            Err(e) => {
                // 잠금 화면, 권한 확인 화면, 해상도 변경 중에는 캡처가 잠깐 실패한다. 잠시 뒤 다시 시도한다.
                let since = *capture_failing.get_or_insert_with(|| {
                    println!("화면 캡처 실패, 다시 시도합니다: {e:#}");
                    Instant::now()
                });
                if crate::uac::other_desktop_active() {
                    // UAC 보안 데스크톱이나 잠금 화면: 그 화면이 닫힐 때까지 연결을 끊지 않고 기다린다(예전에는 30초 뒤 끊겼다).
                    // 30초는 보통 화면으로 돌아온 뒤부터 센다. 원격에는 왜 멈췄는지 한 번 알린다.
                    capture_failing = Some(Instant::now());
                    if !told_blocked {
                        told_blocked = true;
                        println!("UAC 보안 데스크톱이나 잠금 화면이라 화면을 잡을 수 없어 기다립니다");
                        notice(channel, crate::uac::blocked_notice());
                    }
                } else if since.elapsed() > Duration::from_secs(30) {
                    return Err(e.context("30초 동안 화면을 캡처하지 못했습니다"));
                }
                std::thread::sleep(Duration::from_millis(300));
                want_key = true;
                continue;
            }
        }
        if !src.has_frame() {
            continue;
        }
        let now = Instant::now();
        let due = now + slack >= next_due;
        if !(want_key || (dirty && due)) {
            continue;
        }
        // 다음 차례. 밀려 있었으면(화면이 한동안 멈춰 있었으면) 지금부터 다시 센다.
        next_due = if now > next_due + interval { now + interval } else { next_due + interval };

        let ts = start.elapsed().as_millis() as u32;
        let enc_t = Instant::now();
        let encoded = match src.encode(want_key) {
            Ok(e) => e,
            Err(e) => {
                // 그래픽카드 장치를 잃는 등으로 압축이 실패했다. 다시 열고, 금방 또 실패하면 CPU로 내려간다.
                println!("압축 실패, 다시 엽니다: {e:#}");
                let force_cpu = last_reopen.is_some_and(|t| t.elapsed() < Duration::from_secs(10));
                let t = src.target();
                if let Err(why) = reopen(opts, slot, (t, fps, mbps, force_cpu), (fps, mbps), !new_size_ok)? {
                    bail!("압축을 다시 시작하지 못했습니다: {why}");
                }
                let src = slot.as_ref().expect("화면 잡기");
                println!("압축: {}", src.name());
                *ctl.engine.lock().unwrap() = src.name();
                last_reopen = Some(Instant::now());
                want_key = true;
                continue;
            }
        };
        meter.encode_us += enc_t.elapsed().as_micros() as u64;
        meter.encodes += 1;
        let Some(e) = encoded else {
            // 인코더가 이 프레임을 건너뛰었다. 다음 차례에 지금 화면을 다시 보낸다.
            dirty = true;
            continue;
        };
        dirty = false;
        if e.keyframe {
            want_key = false;
        }
        let (w, h) = src.size();
        let (w, h) = (w.min(u16::MAX as usize) as u16, h.min(u16::MAX as usize) as u16);

        // 암호화는 잠금 안에서, 전송은 잠금 밖에서 한다(전송 중에도 입력을 받을 수 있게).
        packets.clear();
        let path = {
            let mut sh = shared.lock().unwrap();
            match &mut sh.peer {
                Some(p) if p.caps & proto::CAP_FEC != 0 => {
                    let mut plain = Vec::new();
                    proto::fragment_fec(frame_id, e.keyframe, ts, w, h, &e.data, |m| {
                        let mut pkt = Vec::with_capacity(m.len() + 32);
                        p.sess.seal(m, &mut pkt)?;
                        packets.push(pkt);
                        plain.push(m.to_vec());
                        Ok(())
                    })?;
                    p.store.insert(frame_id, Instant::now(), plain);
                    Some(p.path)
                }
                Some(p) => {
                    proto::fragment(frame_id, e.keyframe, ts, &e.data, |m| {
                        let mut pkt = Vec::with_capacity(m.len() + 32);
                        p.sess.seal(m, &mut pkt)?;
                        packets.push(pkt);
                        Ok(())
                    })?;
                    Some(p.path)
                }
                None => None,
            }
        };
        let Some(path) = path else { continue };
        let t0 = Instant::now();
        let pace = pace_per_packet(interval, packets.len());
        for (i, pkt) in packets.iter().enumerate() {
            if i >= BURST_PACKETS {
                let due = pace.saturating_mul((i - BURST_PACKETS).min(u32::MAX as usize) as u32);
                while t0.elapsed() < due {
                    std::hint::spin_loop();
                }
            }
            path.send(sock, pkt);
        }
        frame_id = frame_id.wrapping_add(1);
        stat_frames += 1;
        stat_bytes += e.data.len();
        meter.frames += 1;
        meter.bytes += e.data.len();
        if stat_t.elapsed() >= Duration::from_secs(5) {
            if !opts.quiet {
                let s = stat_t.elapsed().as_secs_f64();
                let (nacks, resent) = {
                    let sh = shared.lock().unwrap();
                    (sh.nacks, sh.resent)
                };
                println!(
                    "전송 중: {:.0}fps, {:.2}Mbps (이 연결에서 재전송 요청 {nacks}번, 다시 보낸 조각 {resent}개)",
                    stat_frames as f64 / s,
                    stat_bytes as f64 * 8.0 / s / 1e6
                );
            }
            (stat_t, stat_frames, stat_bytes) = (Instant::now(), 0, 0);
        }
    }
    Ok(())
}

/// 화면 잡기를 새로 연다. 한 프로그램이 같은 모니터를 두 번 잡을 수 없어서(DuplicateOutput이 거부) 기존 것을 먼저 닫는다.
/// 새로 열지 못하면(또는 `keep_size`인데 크기가 달라지면) 기존 설정으로 되돌리고 이유를 돌려준다. 되돌리지도 못하면 Err.
fn reopen(
    opts: &HostOpts,
    slot: &mut Option<Source>,
    want: (Target, u32, u32, bool),
    old_rate: (u32, u32),
    keep_size: bool,
) -> Result<std::result::Result<(), String>> {
    let old = slot.take().expect("화면 잡기");
    let (old_t, old_size, old_cpu) = (old.target(), old.size(), !old.is_gpu());
    drop(old);
    let (t, fps, mbps, cpu) = want;
    let why = match Source::open_target_with(opts, t, fps, mbps, cpu) {
        Ok(n) if !keep_size || n.size() == old_size => {
            *slot = Some(n);
            return Ok(Ok(()));
        }
        Ok(_) => "화면 크기가 달라져서 상대가 받을 수 없어요".to_string(),
        Err(e) => format!("{e:#}"),
    };
    let back = Source::open_target_with(opts, old_t, old_rate.0, old_rate.1, old_cpu)
        .map_err(|e| e.context("화면 잡기를 되돌리지 못했습니다"))?;
    *slot = Some(back);
    Ok(Err(why))
}

/// 끌던 것을 모니터 `index`로 옮겨 놓는다. 지금 커서가 있는 모니터 안의 상대 위치를 그 모니터의 같은 자리로 옮긴다.
fn drop_on_monitor(shared: &Mutex<Shared>, index: u8, quiet: bool) {
    let mons = crate::screen::monitors();
    let Some(to) = mons.iter().find(|m| m.index == index) else { return };
    let mut sh = shared.lock().unwrap();
    let Some(p) = &mut sh.peer else { return };
    let rect = |m: &crate::ctrl::MonInfo| (m.x, m.y, m.w, m.h);
    let cur = p.injector.last_pixel();
    let from = cur.and_then(|(x, y)| mons.iter().find(|m| x >= m.x && x < m.x + m.w && y >= m.y && y < m.y + m.h));
    let (x, y) = drop_point(from.map(rect), rect(to), cur);
    if !quiet {
        println!("끌던 창을 {}(으)로 옮김: ({x},{y})", to.name);
    }
    p.injector.drop_at(x, y);
}

/// 모니터 `from` 안의 점 `cur`를 모니터 `to` 안의 같은 비율 자리로 옮긴다. 가장자리에 놓으면 Windows가 창을
/// 최대화하거나 반쪽에 붙이므로(창 맞춤) 가장자리에서 조금 안쪽으로 둔다. 어디서 왔는지 모르면 위쪽 가운데.
fn drop_point(from: Option<(i32, i32, i32, i32)>, to: (i32, i32, i32, i32), cur: Option<(i32, i32)>) -> (i32, i32) {
    let (fx, fy) = match (from, cur) {
        (Some((x, y, w, h)), Some((cx, cy))) if w > 0 && h > 0 => ((cx - x) as f64 / w as f64, (cy - y) as f64 / h as f64),
        _ => (0.5, 0.1),
    };
    let (x, y, w, h) = to;
    let mx = (w / 20).clamp(8, 80);
    let my = (h / 12).clamp(8, 90);
    let px = x + (fx * w as f64).round() as i32;
    let py = y + (fy * h as f64).round() as i32;
    (px.clamp(x + mx, x + w - 1 - mx), py.clamp(y + my, y + h - 1 - my))
}

fn notice(channel: &HostChannel, text: &str) {
    println!("{text}");
    channel.send_ctrl(Ctrl::Notice(text.to_string()).encode());
}

/// 연결 요청을 검증하고 (세션, 보낼 응답, 상대 CAPS)를 만든다. 가진 키 중 하나와 맞아야 한다.
fn accept(psks: &[[u8; 32]], msg: &[u8], welcome: &Welcome) -> Result<(Session, Vec<u8>, u8)> {
    for psk in psks {
        let mut hs = proto::responder(psk)?;
        let mut payload = [0u8; 64];
        let Ok(n) = hs.read_message(msg, &mut payload) else { continue };
        let peer_caps = proto::parse_hello(&payload[..n])?;
        let mut out = vec![0u8; 256];
        out[0] = proto::T_WELCOME;
        let m = hs.write_message(&welcome.encode(), &mut out[1..])?;
        out.truncate(1 + m);
        return Ok((Session::new(hs)?, out, peer_caps));
    }
    bail!("키 불일치")
}

/// 계정 서버와의 연결을 유지하고, 연결 요청이 오면 상대 쪽으로 길을 낸다.
struct AccountRx {
    link: SrvLink,
    register: Msg,
    last_register: Option<Instant>,
    announced: bool,
    warned: bool,
    since: Instant,
    /// (보낼 주소, 남은 횟수, 다음에 보낼 시각)
    punches: Vec<(SocketAddr, u8, Instant)>,
    ctl: Arc<HostCtl>,
}

impl AccountRx {
    fn tick(&mut self, sock: &UdpSocket) {
        self.link.tick(sock);
        if self.link.is_ready() {
            // 등록을 주기적으로 다시 보내 켜져 있음을 알리고 공유기의 길도 유지한다.
            if self.last_register.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                self.link.send(sock, &self.register);
                self.last_register = Some(Instant::now());
            }
        } else if !self.announced && !self.warned && self.since.elapsed() > Duration::from_secs(5) {
            println!("계정 서버({})에 연결하지 못하고 있습니다. 계속 시도합니다.", self.link.server);
            self.warned = true;
        }
        let now = Instant::now();
        for (addr, left, at) in &mut self.punches {
            if now >= *at {
                let _ = sock.send_to(&[proto::T_PUNCH], *addr);
                *left -= 1;
                *at = now + Duration::from_millis(200);
            }
        }
        self.punches.retain(|p| p.1 > 0);
    }

    fn on_packet(&mut self, data: &[u8]) {
        match self.link.on_packet(data) {
            Some(Msg::Ready) => self.last_register = None,
            Some(Msg::Registered { .. }) if self.announced => self.ctl.registered.store(true, Ordering::Relaxed),
            Some(Msg::Registered { public }) if !self.announced => {
                self.announced = true;
                self.ctl.registered.store(true, Ordering::Relaxed);
                let public = public.first().map(|a| a.to_string()).unwrap_or_default();
                println!(
                    "계정 서버에 등록됐습니다(밖에서 보이는 주소 {public}). 같은 아이디로 로그인한 PC에서 이 PC를 고를 수 있습니다."
                );
            }
            Some(Msg::Incoming { name, addrs, .. }) => {
                println!("연결 요청: {name}");
                // 연결하려는 PC가 서버와 같은 공유기 뒤에 있어 내부 주소만 받았으면 서버의 공인 IP 쪽으로도 길을 낸다.
                let addrs = account::with_server_side(addrs, self.link.server);
                let now = Instant::now();
                self.punches.extend(addrs.into_iter().map(|a| (a, 10u8, now)));
            }
            _ => {}
        }
    }
}

struct Rx {
    sock: UdpSocket,
    shared: Arc<Mutex<Shared>>,
    psks: Vec<[u8; 32]>,
    welcome: Welcome,
    view_only: bool,
    dry: bool,
    start: Instant,
    account: Option<AccountRx>,
    ctl: Arc<HostCtl>,
    channel: Arc<HostChannel>,
    /// 바깥에서 통로를 주지 않았으면 받은 제어 메시지를 버린다(쌓이지 않게).
    discard_ctrl: bool,
    idle_timeout: Duration,
}

/// 신뢰 통로를 돌린다(확인 보내기, 다시 보내기, 새 조각 보내기). 상대가 신뢰 통로를 알 때만.
fn pump_reliable(rx: &Rx, p: &mut Peer, pkt: &mut Vec<u8>) {
    if p.caps & proto::CAP_REL == 0 {
        return;
    }
    let mut ch = rx.channel.inner.lock().unwrap();
    ch.rel.poll(Instant::now(), None, &mut |m| {
        if p.sess.seal(m, pkt).is_ok() {
            p.path.send(&rx.sock, pkt);
        }
    });
    if rx.discard_ctrl {
        while let Some(m) = ch.rel.recv() {
            ch.dropped_msgs += 1;
            ch.dropped_bytes += m.len() as u64;
        }
    }
}

fn recv_loop(mut rx: Rx) {
    let mut buf = [0u8; 2048];
    let (mut plain, mut pkt) = (Vec::new(), Vec::new());
    let (mut hello_window, mut hello_count) = (Instant::now(), 0u32);
    // 재전송 요청 중복 거르기와, 암호화해 둔 재전송 조각의 '보낼 시각이 있는 대기열'.
    // 받는 스레드는 조각 사이를 기다리지 않는다: 잠금 안에서 암호화해 대기열에 넣고, 보낼 시각이 된 것은 매 반복 recv 전에 보낸다.
    let mut resend_seen = ResendDedupe::default();
    let mut resend_q = ResendQueue::default();
    let mut bad_logged: Option<Instant> = None;
    let mut last_pump = Instant::now();
    // 소켓 읽기 시간 제한: 지금 소켓에 걸려 있는 값(바뀔 때만 set_read_timeout을 부른다). 평소 값은 아래 base_timeout.
    let mut cur_timeout = rx.idle_timeout;

    while !rx.ctl.stopping() {
        if let Some(acc) = &mut rx.account {
            acc.tick(&rx.sock);
        }
        let base_timeout = {
            let mut sh = rx.shared.lock().unwrap();
            // 신뢰 통로를 쓰는 상대가 있으면 자주(2ms) 깨어나 돌린다. 없으면 예전처럼 느긋하게 기다린다.
            let fast = sh.peer.as_ref().is_some_and(|p| p.caps & proto::CAP_REL != 0);
            let base_timeout = if fast { Duration::from_millis(2) } else { rx.idle_timeout };
            // 상대가 사라졌다(5초 무응답 등으로 다른 스레드가 peer를 비움): 그 상대에게 가던 조각은 버린다.
            if sh.peer.is_none() && !resend_q.is_empty() {
                resend_q.clear();
                resend_seen.clear();
            }
            if fast && last_pump.elapsed() >= Duration::from_millis(1) {
                if let Some(p) = sh.peer.as_mut() {
                    pump_reliable(&rx, p, &mut pkt);
                }
                last_pump = Instant::now();
            }
            base_timeout
        };
        // 보낼 시각이 된 재전송 조각을 보내고(1ms 안쪽은 묶어서), 대기열이 남아 있으면 다음 조각 시각까지만 기다린다.
        let now = Instant::now();
        while let Some((rp, rpath)) = resend_q.pop_due(now) {
            rpath.send(&rx.sock, &rp);
        }
        let want_timeout = recv_timeout(base_timeout, resend_q.next_due(), now);
        if want_timeout != cur_timeout {
            cur_timeout = want_timeout;
            let _ = rx.sock.set_read_timeout(Some(want_timeout));
        }
        // 시간 초과나 Windows의 UDP 연결 재설정 오류는 무시하고 계속 받는다.
        let Ok((n, from)) = rx.sock.recv_from(&mut buf) else { continue };
        let Some(&kind) = buf[..n].first() else { continue };
        let mut server = None;
        if let Some(acc) = &mut rx.account {
            if from == acc.link.server && matches!(kind, proto::T_SRV_WELCOME | proto::T_SRV_DATA) {
                acc.on_packet(&buf[..n]);
                continue;
            }
            server = Some(acc.link.server);
        }
        let Some((path, data)) = proto::unwrap_packet(server, from, &buf[..n]) else { continue };
        match data.first() {
            Some(&proto::T_HELLO) => {
                let mut sh = rx.shared.lock().unwrap();
                sh.pending.retain(|p| p.last_seen.elapsed() < Duration::from_secs(10));
                // 응답이 도중에 사라져 같은 요청이 다시 온 경우: 새 세션을 만들지 않고 같은 응답을 다시 보낸다.
                if let Some(p) = sh.pending.iter().chain(sh.peer.iter()).find(|p| p.path == path && p.hello == data) {
                    path.send(&rx.sock, &p.reply);
                    continue;
                }
                // 무차별 대입을 늦추기 위해 초당 연결 시도 수를 제한한다.
                if hello_window.elapsed() > Duration::from_secs(1) {
                    (hello_window, hello_count) = (Instant::now(), 0);
                }
                hello_count += 1;
                if hello_count > 30 {
                    continue;
                }
                match accept(&rx.psks, &data[1..], &rx.welcome) {
                    Ok((sess, reply, peer_caps)) => {
                        path.send(&rx.sock, &reply);
                        let rect = sh.input_rect;
                        if sh.pending.len() >= 8 {
                            sh.pending.remove(0);
                        }
                        sh.pending.push(Peer {
                            path,
                            sess,
                            hello: data.to_vec(),
                            reply,
                            last_seen: Instant::now(),
                            need_key: true,
                            last_seq: 0,
                            injector: Injector::new(rect, rx.dry),
                            caps: peer_caps & rx.welcome.caps.unwrap_or(0),
                            store: RetxStore::default(),
                        });
                    }
                    Err(_) => {
                        if bad_logged.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                            println!("연결 거부(코드나 비밀번호 불일치 또는 잘못된 요청): {path}");
                            bad_logged = Some(Instant::now());
                        }
                    }
                }
            }
            Some(&proto::T_DATA) => {
                let mut guard = rx.shared.lock().unwrap();
                let sh = &mut *guard;
                let from_peer = match &mut sh.peer {
                    Some(p) => p.path == path && p.sess.open(data, &mut plain).is_ok(),
                    None => false,
                };
                if !from_peer {
                    let found = sh.pending.iter_mut().position(|p| p.path == path && p.sess.open(data, &mut plain).is_ok());
                    let Some(i) = found else { continue };
                    let confirmed = sh.pending.remove(i);
                    sh.pending.clear();
                    if let Some(old) = &mut sh.peer {
                        println!("새 연결이 들어와 이전 연결을 끊습니다: {}", old.path);
                        old.injector.release_all();
                    }
                    println!("연결됨: {path}{}", caps_note(confirmed.caps));
                    rx.channel.on_peer(confirmed.caps);
                    (sh.nacks, sh.resent) = (0, 0);
                    // 이전 상대에게 가던 재전송 조각은 새 연결로 보내지 않는다.
                    resend_q.clear();
                    resend_seen.clear();
                    sh.peer = Some(confirmed);
                }
                let p = sh.peer.as_mut().unwrap();
                p.last_seen = Instant::now();
                let reply: Option<Vec<u8>> = match plain.first().copied() {
                    Some(proto::K_INPUT) => {
                        for (seq, ev) in proto::decode_input(&plain) {
                            // 순서대로, 한 번씩만 적용한다.
                            if seq == p.last_seq.wrapping_add(1) {
                                p.last_seq = seq;
                                if !rx.view_only {
                                    p.injector.apply(ev);
                                    if let Some(n) = p.injector.take_notice() {
                                        notice(&rx.channel, n);
                                    }
                                }
                            }
                        }
                        let mut m = vec![proto::K_INPUT_ACK];
                        m.extend_from_slice(&p.last_seq.to_le_bytes());
                        Some(m)
                    }
                    Some(proto::K_KEYREQ) => {
                        p.need_key = true;
                        None
                    }
                    Some(proto::K_NACK) => {
                        let mut budget = MAX_RESEND;
                        // 이 요청 건에서 대기열에 넣은 조각 수(보낼 시각 계산용).
                        let mut queued = 0usize;
                        sh.nacks += 1;
                        let now = Instant::now();
                        for (id, idxs) in proto::parse_nack(&plain) {
                            // 요청 건 전체 예산(MAX_RESEND)까지만. 남은 조각은 보내지 않는다(받는 쪽이 다시 요청한다).
                            let limit = resend_limit(if idxs.is_empty() { None } else { Some(idxs.len()) }, budget);
                            if limit == 0 {
                                break;
                            }
                            // 이미 보냈거나 보낼 예정인 조각(15ms 창)은 건너뛴다. 조각 목록이 비면 데이터 조각 전부를 뜻한다(앞 조각부터 limit개).
                            let idxs: Vec<u16> = if idxs.is_empty() {
                                if !resend_seen.allow((id, WHOLE_FRAME), now) {
                                    continue;
                                }
                                Vec::new()
                            } else {
                                let v: Vec<u16> = idxs.iter().copied().filter(|&i| resend_seen.allow((id, i), now)).take(limit).collect();
                                if v.is_empty() {
                                    continue;
                                }
                                v
                            };
                            let whole = idxs.is_empty();
                            let queued_before = queued;
                            let mut last_due = now;
                            // 암호화(nonce 순서)는 잠금 안에서 하고, 발송은 하지 않고 보낼 시각과 함께 대기열에 넣는다.
                            let sess = &mut p.sess;
                            let n = p.store.resend_limited(id, &idxs, limit, |m| {
                                if sess.seal(m, &mut pkt).is_err() {
                                    return;
                                }
                                let due = resend_due(now, queued);
                                if resend_q.push(due, pkt.clone(), path) {
                                    queued += 1;
                                    last_due = due;
                                    if let Some((h, _)) = proto::parse_fec(m) {
                                        resend_seen.record((id, h.idx), due, now);
                                    }
                                }
                            });
                            if whole && queued > queued_before {
                                resend_seen.record((id, WHOLE_FRAME), last_due, now);
                            }
                            budget = budget.saturating_sub(n.max(1));
                            sh.resent += n as u64;
                        }
                        None
                    }
                    Some(proto::K_REL | proto::K_REL_ACK) => {
                        if p.caps & proto::CAP_REL != 0 {
                            rx.channel.inner.lock().unwrap().rel.on_packet(&plain, Instant::now());
                            // 받은 것은 바로 확인한다(다음 차례까지 기다리지 않는다).
                            pump_reliable(&rx, p, &mut pkt);
                            last_pump = Instant::now();
                        }
                        None
                    }
                    Some(proto::K_PING) => proto::pong(&plain, rx.start.elapsed().as_millis() as u32).map(|m| m.to_vec()),
                    Some(proto::K_BYE) => {
                        println!(
                            "연결 종료: {path} (입력 {}건 적용, 그중 마우스 이동 {}건)",
                            p.injector.applied, p.injector.moves
                        );
                        p.injector.release_all();
                        sh.peer = None;
                        // 연결이 끝났으니 보내려던 재전송 조각도 버린다.
                        resend_q.clear();
                        resend_seen.clear();
                        rx.channel.on_gone();
                        continue;
                    }
                    _ => None,
                };
                if let Some(m) = reply {
                    if p.sess.seal(&m, &mut pkt).is_ok() {
                        path.send(&rx.sock, &pkt);
                    }
                }
            }
            _ => {}
        }
    }
}

fn caps_note(caps: u8) -> String {
    if caps == 0 {
        return " (옛 방식)".into();
    }
    let mut v = Vec::new();
    if caps & proto::CAP_FEC != 0 {
        v.push("손실 복구");
    }
    if caps & proto::CAP_REL != 0 {
        v.push("신뢰 통로");
    }
    if caps & proto::CAP_AUDIO != 0 {
        v.push("소리");
    }
    format!(" ({})", v.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pace_is_zero_within_burst_and_clamped_beyond() {
        let iv = Duration::from_millis(16);
        assert_eq!(pace_per_packet(iv, 0), Duration::ZERO);
        assert_eq!(pace_per_packet(iv, BURST_PACKETS), Duration::ZERO);
        // 조각이 BURST보다 1개 많으면 간격이 아주 커도 120us로 막힌다
        assert_eq!(pace_per_packet(iv, BURST_PACKETS + 1), PACE_PER_PACKET);
        // 조각이 많으면 60us 아래로 내려가지 않는다
        assert_eq!(pace_per_packet(iv, 100_000), PACE_MIN);
        // 가운데: 목표 시간은 간격의 절반이다. 8ms / 100 = 80us
        assert_eq!(pace_per_packet(iv, BURST_PACKETS + 100), Duration::from_micros(80));
        // 8ms / 200 = 40us는 하한 60us로 올라간다(예전 식이면 80us였다)
        assert_eq!(pace_per_packet(iv, BURST_PACKETS + 200), PACE_MIN);
        // 절반 목표라서 예전보다 짧지 않다: 8ms / 50 = 160us는 상한 120us로 내려간다
        assert_eq!(pace_per_packet(iv, BURST_PACKETS + 50), PACE_PER_PACKET);
        // 상한에 맞닿는 경계: 8ms / 120us = 66.7개 → 67개일 때 119us
        assert_eq!(pace_per_packet(iv, BURST_PACKETS + 67), Duration::from_nanos(8_000_000 / 67));
        // 간격이 0이어도(0으로 나눔 없이) 하한
        assert_eq!(pace_per_packet(Duration::ZERO, BURST_PACKETS + 5), PACE_MIN);
        // 아주 큰 조각 수에서도 넘치지 않는다
        assert_eq!(pace_per_packet(iv, usize::MAX), PACE_MIN);
    }

    #[test]
    fn resend_limit_follows_request_and_budget() {
        // 건당 99개 상한은 없다: 예산(MAX_RESEND)까지는 요청한 만큼 전부
        assert_eq!(resend_limit(Some(0), MAX_RESEND), 0);
        assert_eq!(resend_limit(Some(16), MAX_RESEND), 16);
        assert_eq!(resend_limit(Some(150), MAX_RESEND), 150);
        assert_eq!(resend_limit(Some(MAX_RESEND), MAX_RESEND), MAX_RESEND);
        // 요청이 예산보다 많으면 예산만큼(앞 조각부터 보내는 것은 RetxStore::resend_limited가 맡는다)
        assert_eq!(resend_limit(Some(MAX_RESEND + 1), MAX_RESEND), MAX_RESEND);
        assert_eq!(resend_limit(Some(100_000), MAX_RESEND), MAX_RESEND);
        // '전부 요청'은 남은 예산 전부
        assert_eq!(resend_limit(None, MAX_RESEND), MAX_RESEND);
        // 같은 요청 안에서 이미 쓴 예산은 빠지고, 다 썼으면 0
        assert_eq!(resend_limit(None, MAX_RESEND - 90), MAX_RESEND - 90);
        assert_eq!(resend_limit(Some(50), 0), 0);
        assert_eq!(resend_limit(None, 0), 0);
        assert_eq!(resend_limit(Some(50), 10), 10);
    }

    #[test]
    fn resend_due_bursts_then_paces() {
        let t = Instant::now();
        // 첫 BURST_PACKETS개는 지금
        for k in 0..BURST_PACKETS {
            assert_eq!(resend_due(t, k), t);
        }
        // 그 뒤는 조각마다 PACE_PER_PACKET씩 늘어난다
        assert_eq!(resend_due(t, BURST_PACKETS), t);
        assert_eq!(resend_due(t, BURST_PACKETS + 1), t + PACE_PER_PACKET);
        assert_eq!(resend_due(t, BURST_PACKETS + 10), t + PACE_PER_PACKET * 10);
        // 예산 끝(600번째)도 약 70ms 안
        let last = resend_due(t, MAX_RESEND - 1) - t;
        assert_eq!(last, PACE_PER_PACKET * (MAX_RESEND - 1 - BURST_PACKETS) as u32);
        assert!(last < Duration::from_millis(80));
        // 단조 증가
        let mut prev = t;
        for k in 0..MAX_RESEND {
            let d = resend_due(t, k);
            assert!(d >= prev);
            prev = d;
        }
    }

    fn test_path() -> Path {
        Path::Direct("127.0.0.1:9".parse().unwrap())
    }

    #[test]
    fn resend_queue_pops_only_what_is_due_with_1ms_slack() {
        let mut q = ResendQueue::default();
        let t = Instant::now();
        for (i, off_us) in [0u64, 0, 500, 1_000, 1_001, 5_000].into_iter().enumerate() {
            assert!(q.push(t + Duration::from_micros(off_us), vec![i as u8], test_path()));
        }
        assert_eq!(q.next_due(), Some(t));
        // 지금(t)까지: 0, 0, 500us, 1000us(1ms 허용 안)까지 4개. 1001us는 아직
        let mut got = Vec::new();
        while let Some((p, _)) = q.pop_due(t) {
            got.push(p[0]);
        }
        assert_eq!(got, vec![0, 1, 2, 3]);
        assert_eq!(q.next_due(), Some(t + Duration::from_micros(1_001)));
        // 4ms 뒤(+1ms 허용 = 5ms)면 마지막 5ms 것까지 나간다
        let mut got = Vec::new();
        while let Some((p, _)) = q.pop_due(t + Duration::from_millis(4)) {
            got.push(p[0]);
        }
        assert_eq!(got, vec![4, 5]);
        assert!(q.is_empty());
        assert!(q.pop_due(t + Duration::from_secs(1)).is_none());
        assert_eq!(q.next_due(), None);
    }

    #[test]
    fn resend_queue_keeps_due_order_and_fifo_for_equal_times() {
        let mut q = ResendQueue::default();
        let t = Instant::now();
        // 먼저 온 요청의 뒤쪽 조각(먼 미래) 뒤에 새 요청의 첫 조각들(지금)이 들어와도 지금 것이 먼저 나간다
        assert!(q.push(t + Duration::from_millis(50), vec![1], test_path()));
        assert!(q.push(t, vec![2], test_path()));
        assert!(q.push(t, vec![3], test_path()));
        assert!(q.push(t + Duration::from_millis(50), vec![4], test_path()));
        let mut got = Vec::new();
        while let Some((p, _)) = q.pop_due(t + Duration::from_secs(1)) {
            got.push(p[0]);
        }
        assert_eq!(got, vec![2, 3, 1, 4]);
    }

    #[test]
    fn resend_queue_drops_new_items_when_full() {
        let mut q = ResendQueue::default();
        let t = Instant::now();
        for i in 0..RESEND_QUEUE_MAX {
            assert!(q.push(t + Duration::from_micros(i as u64), vec![0], test_path()));
        }
        // 가득 차면 새 항목(더 이르더라도)은 버리고, 기존 항목은 그대로
        assert!(!q.push(t, vec![9], test_path()));
        assert_eq!(q.q.len(), RESEND_QUEUE_MAX);
        assert!(q.q.iter().all(|(_, p, _)| p[0] == 0));
        // 하나 꺼내면 다시 들어간다
        assert!(q.pop_due(t).is_some());
        assert!(q.push(t, vec![9], test_path()));
        // 비우기
        q.clear();
        assert!(q.is_empty());
    }

    #[test]
    fn recv_timeout_shrinks_to_next_due_and_restores() {
        let t = Instant::now();
        let base = Duration::from_millis(200);
        // 대기열이 비면 원래 값
        assert_eq!(recv_timeout(base, None, t), base);
        // 다음 조각까지 남은 시간(base보다 작을 때만), 최소 1ms
        assert_eq!(recv_timeout(base, Some(t + Duration::from_millis(7)), t), Duration::from_millis(7));
        assert_eq!(recv_timeout(base, Some(t + Duration::from_micros(300)), t), Duration::from_millis(1));
        assert_eq!(recv_timeout(base, Some(t), t), Duration::from_millis(1));
        assert_eq!(recv_timeout(base, Some(t - Duration::from_millis(1)), t), Duration::from_millis(1));
        // base보다 길어지지 않는다(2ms 평소 값이면 2ms)
        let fast = Duration::from_millis(2);
        assert_eq!(recv_timeout(fast, Some(t + Duration::from_millis(50)), t), fast);
        assert_eq!(recv_timeout(base, Some(t + Duration::from_secs(5)), t), base);
    }

    #[test]
    fn resend_dedupe_blocks_until_due_plus_window() {
        let mut d = ResendDedupe::default();
        let t = Instant::now();
        let ms = Duration::from_millis;
        assert!(d.allow((1, 1), t));
        // 70ms 뒤에 나갈 예정인 조각: 미래 예정 시각도 막는다
        d.record((1, 1), t + ms(70), t);
        assert!(!d.allow((1, 1), t + ms(1)));
        assert!(!d.allow((1, 1), t + ms(70)));
        assert!(!d.allow((1, 1), t + ms(84)));
        // 예정 시각 + 15ms가 지나면 다시 허용
        assert!(d.allow((1, 1), t + ms(85)));
        // 바로 나가는 조각(예정 = 지금)은 15ms 창
        d.record((2, 2), t, t);
        assert!(!d.allow((2, 2), t + ms(14)));
        assert!(d.allow((2, 2), t + ms(15)));
    }

    #[test]
    fn resend_dedupe_blocks_repeat_within_window_only() {
        let mut d = ResendDedupe::default();
        let t = Instant::now();
        let ms = Duration::from_millis;
        // allow는 기록하지 않는다(대기열에 실제로 넣은 뒤 record)
        assert!(d.allow((7, 3), t));
        assert!(d.allow((7, 3), t));
        d.record((7, 3), t, t);
        assert!(!d.allow((7, 3), t + ms(5)));
        // 다른 조각이나 다른 프레임은 따로 센다
        assert!(d.allow((7, 4), t + ms(5)));
        assert!(d.allow((8, 3), t + ms(5)));
        // 15ms가 지나면 다시 허용
        assert!(d.allow((7, 3), t + ms(16)));
        // 비우면 모두 허용
        d.clear();
        assert!(d.allow((7, 3), t + ms(5)));
    }

    #[test]
    fn resend_dedupe_stays_bounded() {
        let mut d = ResendDedupe::default();
        let t = Instant::now();
        for i in 0..(RESEND_DEDUPE_MAX as u32 * 3) {
            // 모두 15ms 안에 들어오는 최악의 경우
            let now = t + Duration::from_micros(i as u64);
            assert!(d.allow((i, 0), now));
            d.record((i, 0), now, now);
            assert!(d.seen.len() <= RESEND_DEDUPE_MAX);
        }
    }

    #[test]
    fn duplicate_nack_is_suppressed_while_pieces_are_queued() {
        // 같은 요청이 두 번 와도(클라이언트가 두 번 보낸다) 두 번째는 대기열에 넣지 않는다
        let (mut seen, mut q) = (ResendDedupe::default(), ResendQueue::default());
        let t = Instant::now();
        let handle = |now: Instant, seen: &mut ResendDedupe, q: &mut ResendQueue| {
            let mut queued = 0;
            for i in 0..40u16 {
                if !seen.allow((5, i), now) {
                    continue;
                }
                let due = resend_due(now, queued);
                if q.push(due, vec![i as u8], test_path()) {
                    queued += 1;
                    seen.record((5, i), due, now);
                }
            }
            queued
        };
        assert_eq!(handle(t, &mut seen, &mut q), 40);
        assert_eq!(handle(t + Duration::from_micros(300), &mut seen, &mut q), 0);
        assert_eq!(q.q.len(), 40);
        // 모든 조각이 자기 예정 시각 + 15ms가 지나야 다시 받는다(14ms 시점엔 전부 막힘, 마지막 조각은 약 2.8ms에 나가므로 그 +16ms 뒤엔 전부 허용).
        let last_due = resend_due(t, 39);
        assert_eq!(handle(t + Duration::from_millis(14), &mut seen, &mut q), 0);
        assert_eq!(handle(last_due + Duration::from_millis(16), &mut seen, &mut q), 40);
    }

    #[test]
    fn drop_point_keeps_relative_place_away_from_edges() {
        let left = (0, 0, 1920, 1080);
        let right = (1920, 0, 2560, 1440);
        // 왼쪽 모니터 가운데 → 오른쪽 모니터 가운데
        assert_eq!(super::drop_point(Some(left), right, Some((960, 540))), (3200, 720));
        // 맨 위 가장자리에서 끌던 것은 창 맞춤(최대화)이 안 되게 조금 내려 놓는다
        let (_, y) = super::drop_point(Some(left), right, Some((960, 0)));
        assert!((90..200).contains(&y), "{y}");
        // 어디서 왔는지 모르면 위쪽 가운데
        assert_eq!(super::drop_point(None, right, None), (3200, 144));
        // 왼쪽(음수 좌표) 모니터로도 간다
        let (x, _) = super::drop_point(Some(left), (-1920, 0, 1920, 1080), Some((1900, 500)));
        assert!((-1920..0).contains(&x), "{x}");
    }
}
