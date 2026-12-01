//! 통신 규약: 연결 수립(Noise NNpsk0), 패킷 암호화, 영상 조각 내기와 다시 맞추기, 입력 이벤트.
//!
//! 암호화는 직접 만들지 않고 Noise 프로토콜 구현(snow)을 쓴다. 연결 코드에서 만든 사전 공유 키(PSK)가
//! 맞아야 연결이 수립되고, 그 뒤 모든 패킷은 ChaCha20-Poly1305로 암호화, 인증된다.

use anyhow::{Result, anyhow, bail};
use sha2::{Digest, Sha256};
use snow::{Builder, HandshakeState, StatelessTransportState};
use std::time::{Duration, Instant};

pub const VERSION: u8 = 1;
pub const DEFAULT_PORT: u16 = 47800;
const NOISE_PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"pc-remote/1";

// 바깥 패킷 종류(첫 바이트)
pub const T_HELLO: u8 = 1;
pub const T_WELCOME: u8 = 2;
pub const T_DATA: u8 = 3;
// 계정 서버와 주고받는 패킷
pub const T_SRV_HELLO: u8 = 0x10;
pub const T_SRV_WELCOME: u8 = 0x11;
pub const T_SRV_DATA: u8 = 0x12;
/// 서버를 거쳐 가는 패킷: [T_RELAY, 연결 번호 16바이트, 원래 패킷]
pub const T_RELAY: u8 = 0x13;
/// 공유기에 길을 내려고 보내는 빈 패킷. 받는 쪽은 무시한다.
pub const T_PUNCH: u8 = 0x14;
const SRV_PROLOGUE: &[u8] = b"pc-remote/srv/1";

// 암호화된 안쪽 메시지 종류(첫 바이트)
pub const K_VIDEO: u8 = 1;
pub const K_INPUT: u8 = 2;
pub const K_INPUT_ACK: u8 = 3;
pub const K_KEYREQ: u8 = 4;
pub const K_PING: u8 = 5;
pub const K_PONG: u8 = 6;
pub const K_BYE: u8 = 7;
/// 묶음 패리티(FEC)가 붙는 새 영상 조각. 상대가 CAP_FEC를 알릴 때만 쓴다.
pub const K_VFEC: u8 = 8;
/// 빠진 영상 조각을 다시 보내 달라는 요청(클라이언트 -> 호스트).
pub const K_NACK: u8 = 9;
/// 신뢰 통로(reliable.rs)의 데이터와 확인.
pub const K_REL: u8 = 10;
pub const K_REL_ACK: u8 = 11;
/// 소리 패킷(비신뢰): [K_AUDIO][순번 u32][Opus 패킷]
pub const K_AUDIO: u8 = 12;

// 연결할 때 서로 알리는 기능(CAPS 비트). 옛 프로그램은 CAPS를 보내지 않으므로 0으로 본다.
pub const CAP_FEC: u8 = 1;
pub const CAP_REL: u8 = 2;
pub const CAP_AUDIO: u8 = 4;
pub const CAPS_ALL: u8 = CAP_FEC | CAP_REL | CAP_AUDIO;

/// 이 프로그램이 상대에게 알릴 기능. 환경변수 `SKYLANE_CAPS=0`이면 None(CAPS를 아예 보내지 않아 옛 프로그램처럼 보인다).
/// 다른 숫자를 주면 그 비트만 알린다(시험용).
pub fn local_caps() -> Option<u8> {
    static CAPS: std::sync::OnceLock<Option<u8>> = std::sync::OnceLock::new();
    *CAPS.get_or_init(|| match std::env::var("SKYLANE_CAPS") {
        Ok(v) => match v.trim().parse::<u8>() {
            Ok(0) => None,
            Ok(n) => Some(n & CAPS_ALL),
            Err(_) => Some(CAPS_ALL),
        },
        Err(_) => Some(CAPS_ALL),
    })
}

/// 연결 요청에 싣는 평문: [VERSION] 또는 [VERSION, CAPS].
pub fn hello_payload(caps: Option<u8>) -> Vec<u8> {
    let mut v = vec![VERSION];
    v.extend(caps);
    v
}

/// 연결 요청 평문을 검사하고 상대의 CAPS를 돌려준다(없으면 0).
pub fn parse_hello(payload: &[u8]) -> Result<u8> {
    match payload.first() {
        Some(&VERSION) => Ok(payload.get(1).copied().unwrap_or(0)),
        _ => bail!("버전 불일치"),
    }
}

/// 영상 조각 하나에 싣는 최대 바이트. 헤더, 암호화 꼬리표, 중계 헤더를 더해도 1200바이트 아래라 VPN에서도 쪼개지지 않는다.
pub const FRAG_SIZE: usize = 1130;
pub const VIDEO_HDR: usize = 14;
const DATA_HDR: usize = 9;
const TAG: usize = 16;

// ---------- 연결 코드 ----------

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const MIN_CODE_LEN: usize = 12;

/// 무작위 연결 코드(16자, 약 80비트). 헷갈리는 글자(0, O, 1, I)는 뺐다.
pub fn new_code() -> String {
    let mut raw = [0u8; 16];
    rand::fill(&mut raw[..]);
    let chars: Vec<char> = raw.iter().map(|b| CODE_ALPHABET[(b & 31) as usize] as char).collect();
    chars.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

/// 대소문자, 띄어쓰기, 줄표 차이를 없앤다.
pub fn normalize_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

pub fn psk_from_code(code: &str) -> Result<[u8; 32]> {
    let norm = normalize_code(code);
    if norm.len() < MIN_CODE_LEN {
        bail!("연결 코드는 영문과 숫자 {MIN_CODE_LEN}자 이상이어야 합니다");
    }
    let mut h = Sha256::new();
    h.update(b"pc-remote/v1/psk/");
    h.update(norm.as_bytes());
    Ok(h.finalize().into())
}

// ---------- 연결 수립 ----------

fn handshake(psk: &[u8; 32], prologue: &[u8], initiator: bool) -> Result<HandshakeState> {
    let b = Builder::new(NOISE_PARAMS.parse()?).psk(0, psk)?.prologue(prologue)?;
    Ok(if initiator { b.build_initiator()? } else { b.build_responder()? })
}

pub fn initiator(psk: &[u8; 32]) -> Result<HandshakeState> {
    handshake(psk, PROLOGUE, true)
}

pub fn responder(psk: &[u8; 32]) -> Result<HandshakeState> {
    handshake(psk, PROLOGUE, false)
}

/// 계정 서버와의 연결 수립. PC끼리의 연결과 섞이지 않게 머리말을 다르게 쓴다.
pub fn srv_initiator(psk: &[u8; 32]) -> Result<HandshakeState> {
    handshake(psk, SRV_PROLOGUE, true)
}

pub fn srv_responder(psk: &[u8; 32]) -> Result<HandshakeState> {
    handshake(psk, SRV_PROLOGUE, false)
}

/// 호스트가 연결 수락과 함께 알려주는 영상 정보.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Welcome {
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub view_only: bool,
    /// 호스트의 기능(CAPS). None이면 보내지 않는다(옛 프로그램).
    pub caps: Option<u8>,
    /// 호스트가 지금 쓰는 화질(Mbps). 0이면 모른다(옛 프로그램). 접속한 쪽 메뉴가 실제 값을 보이게 알려 준다.
    pub mbps: u8,
}

impl Welcome {
    /// 기존 7바이트 뒤에 CAPS 1바이트, 화질(Mbps) 1바이트를 붙인다. 옛 프로그램은 뒤 바이트를 무시한다.
    pub fn encode(&self) -> Vec<u8> {
        let (w, h) = (self.width.to_le_bytes(), self.height.to_le_bytes());
        let mut v = vec![VERSION, w[0], w[1], h[0], h[1], self.fps, self.view_only as u8];
        if let Some(c) = self.caps {
            v.push(c);
            v.push(self.mbps);
        }
        v
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() < 7 {
            bail!("연결 응답이 너무 짧습니다");
        }
        if b[0] != VERSION {
            bail!("프로그램 버전이 다릅니다(상대 {}, 나 {})", b[0], VERSION);
        }
        Ok(Welcome {
            width: u16::from_le_bytes([b[1], b[2]]),
            height: u16::from_le_bytes([b[3], b[4]]),
            fps: b[5],
            view_only: b[6] != 0,
            caps: b.get(7).copied(),
            mbps: b.get(8).copied().unwrap_or(0),
        })
    }
}

// ---------- 암호화된 세션 ----------

const WINDOW_BITS: u64 = 1024;

/// 같은 패킷을 다시 보내는 공격(재전송)을 막는 창. 최근 1024개 번호를 기억한다.
#[derive(Default)]
struct Replay {
    seen_any: bool,
    max: u64,
    bits: [u64; 16],
}

impl Replay {
    fn fresh(&self, n: u64) -> bool {
        if !self.seen_any || n > self.max {
            return true;
        }
        let d = self.max - n;
        d < WINDOW_BITS && self.bits[(d / 64) as usize] & (1 << (d % 64)) == 0
    }

    fn commit(&mut self, n: u64) {
        if !self.seen_any {
            self.seen_any = true;
            self.max = n;
            self.bits = [0; 16];
            self.bits[0] = 1;
        } else if n > self.max {
            self.shift(n - self.max);
            self.max = n;
            self.bits[0] |= 1;
        } else {
            let d = self.max - n;
            if d < WINDOW_BITS {
                self.bits[(d / 64) as usize] |= 1 << (d % 64);
            }
        }
    }

    /// 비트 i가 "max - i번을 봤다"는 뜻이므로, max가 커지면 전체를 높은 쪽으로 민다.
    fn shift(&mut self, by: u64) {
        if by >= WINDOW_BITS {
            self.bits = [0; 16];
            return;
        }
        let (words, bits) = ((by / 64) as usize, (by % 64) as u32);
        for i in (0..16).rev() {
            let mut v = if i >= words { self.bits[i - words] << bits } else { 0 };
            if bits > 0 && i > words {
                v |= self.bits[i - words - 1] >> (64 - bits);
            }
            self.bits[i] = v;
        }
    }
}

pub struct Session {
    /// 패킷 첫 바이트(T_DATA 또는 T_SRV_DATA).
    tag: u8,
    st: StatelessTransportState,
    next_nonce: u64,
    replay: Replay,
}

impl Session {
    pub fn new(hs: HandshakeState) -> Result<Self> {
        Self::with_tag(hs, T_DATA)
    }

    pub fn with_tag(hs: HandshakeState, tag: u8) -> Result<Self> {
        Ok(Session { tag, st: hs.into_stateless_transport_mode()?, next_nonce: 0, replay: Replay::default() })
    }

    /// `payload`를 암호화해 보낼 패킷을 `out`에 만든다.
    pub fn seal(&mut self, payload: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let nonce = self.next_nonce;
        self.next_nonce += 1;
        out.clear();
        out.push(self.tag);
        out.extend_from_slice(&nonce.to_le_bytes());
        out.resize(DATA_HDR + payload.len() + TAG, 0);
        let n = self.st.write_message(nonce, payload, &mut out[DATA_HDR..])?;
        out.truncate(DATA_HDR + n);
        Ok(())
    }

    /// 받은 패킷을 검증하고 풀어 `out`에 넣는다. 위조, 손상, 재전송이면 오류.
    pub fn open(&mut self, packet: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if packet.len() < DATA_HDR + TAG || packet[0] != self.tag {
            bail!("데이터 패킷이 아닙니다");
        }
        let nonce = u64::from_le_bytes(packet[1..9].try_into().unwrap());
        if !self.replay.fresh(nonce) {
            bail!("이미 받은 패킷입니다");
        }
        out.resize(packet.len(), 0);
        let n = self.st.read_message(nonce, &packet[DATA_HDR..], out).map_err(|_| anyhow!("패킷 인증 실패"))?;
        out.truncate(n);
        self.replay.commit(nonce);
        Ok(())
    }
}

// ---------- 영상 조각 ----------

#[derive(Clone, Copy, Debug)]
pub struct VideoHdr {
    pub frame_id: u32,
    pub frag: u16,
    pub count: u16,
    pub keyframe: bool,
    /// 호스트가 화면을 잡은 시각(호스트 시작 뒤 ms).
    pub ts: u32,
}

/// 프레임 하나를 조각내어 조각마다 `f(안쪽 메시지)`를 부른다.
pub fn fragment(frame_id: u32, keyframe: bool, ts: u32, data: &[u8], mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let count = data.len().div_ceil(FRAG_SIZE).max(1);
    if count > u16::MAX as usize {
        bail!("프레임이 너무 큽니다({}바이트)", data.len());
    }
    let mut msg = Vec::with_capacity(VIDEO_HDR + FRAG_SIZE);
    for (i, chunk) in data.chunks(FRAG_SIZE).enumerate() {
        msg.clear();
        msg.push(K_VIDEO);
        msg.extend_from_slice(&frame_id.to_le_bytes());
        msg.extend_from_slice(&(i as u16).to_le_bytes());
        msg.extend_from_slice(&(count as u16).to_le_bytes());
        msg.push(keyframe as u8);
        msg.extend_from_slice(&ts.to_le_bytes());
        msg.extend_from_slice(chunk);
        f(&msg)?;
    }
    Ok(())
}

pub fn parse_video(msg: &[u8]) -> Option<(VideoHdr, &[u8])> {
    if msg.len() < VIDEO_HDR || msg[0] != K_VIDEO {
        return None;
    }
    let hdr = VideoHdr {
        frame_id: u32::from_le_bytes(msg[1..5].try_into().unwrap()),
        frag: u16::from_le_bytes(msg[5..7].try_into().unwrap()),
        count: u16::from_le_bytes(msg[7..9].try_into().unwrap()),
        keyframe: msg[9] != 0,
        ts: u32::from_le_bytes(msg[10..14].try_into().unwrap()),
    };
    if hdr.count == 0 || hdr.frag >= hdr.count {
        return None;
    }
    Some((hdr, &msg[VIDEO_HDR..]))
}

pub struct Frame {
    pub frame_id: u32,
    pub keyframe: bool,
    pub ts: u32,
    pub data: Vec<u8>,
    /// 이 프레임의 화면 크기. 새 형식(K_VFEC)은 조각마다 실어 오고, 옛 형식은 연결 응답의 크기를 채운다(모르면 0).
    pub width: u16,
    pub height: u16,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame({}, key={}, {}바이트, {}x{})", self.frame_id, self.keyframe, self.data.len(), self.width, self.height)
    }
}

/// 옛 형식(K_VIDEO) 조각들을 프레임으로 다시 맞춘다. 한 번에 프레임 하나만 다룬다(지연을 줄이려고 늦은 프레임은 버린다).
/// 상대가 CAP_FEC를 모를 때만 쓴다. 새 형식은 `Assembler`.
#[derive(Default)]
pub struct Reassembler {
    cur: Option<(VideoHdr, Vec<Option<Vec<u8>>>, usize)>,
    done: Option<u32>,
}

impl Reassembler {
    /// (완성된 프레임, 앞 프레임을 못 채우고 버렸는지)를 돌려준다.
    pub fn push(&mut self, hdr: VideoHdr, data: &[u8]) -> (Option<Frame>, bool) {
        let newer = |a: u32, b: u32| a.wrapping_sub(b) as i32 > 0;
        if let Some(d) = self.done {
            if !newer(hdr.frame_id, d) {
                return (None, false);
            }
        }
        let mut lost = false;
        match &self.cur {
            Some((c, _, _)) if c.frame_id == hdr.frame_id => {}
            Some((c, _, _)) if newer(c.frame_id, hdr.frame_id) => return (None, false),
            Some(_) => {
                lost = true;
                self.cur = None;
            }
            None => {}
        }
        let (c, parts, got) = self.cur.get_or_insert_with(|| (hdr, vec![None; hdr.count as usize], 0));
        if c.count != hdr.count {
            return (None, lost);
        }
        let slot = &mut parts[hdr.frag as usize];
        if slot.is_none() {
            *slot = Some(data.to_vec());
            *got += 1;
        }
        if *got < parts.len() {
            return (None, lost);
        }
        let (c, parts, _) = self.cur.take().unwrap();
        self.done = Some(c.frame_id);
        let data = parts.into_iter().flat_map(|p| p.unwrap()).collect();
        (Some(Frame { frame_id: c.frame_id, keyframe: c.keyframe, ts: c.ts, data, width: 0, height: 0 }), lost)
    }
}

// ---------- 새 영상 형식: 묶음 패리티(FEC)와 재전송 요청 ----------

/// K_VFEC 헤더: [종류][프레임 번호 u32][조각 번호 u16][데이터 조각 수 u16][패리티 조각 수 u16][표시 u8]
/// [잡은 시각 u32][가로 u16][세로 u16][프레임 바이트 수 u32]. 중계와 암호화를 더해도 1200바이트 아래다.
pub const VFEC_HDR: usize = 24;
/// 보통 프레임은 데이터 조각 이만큼마다 패리티 조각 하나를 붙인다(약 12%).
pub const FEC_GROUP: usize = 8;
/// 키프레임은 잃으면 다시 받는 데 오래 걸리므로 묶음을 작게 한다(20%).
pub const FEC_GROUP_KEY: usize = 5;
const F_KEY: u8 = 1;
const F_RETX: u8 = 2;
const FLAGS_AT: usize = 11;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FecHdr {
    pub frame_id: u32,
    /// 0..count는 데이터 조각, count..count+groups는 패리티 조각.
    pub idx: u16,
    pub count: u16,
    pub groups: u16,
    pub keyframe: bool,
    /// 재전송 요청을 받아 다시 보낸 조각.
    pub retx: bool,
    pub ts: u32,
    pub width: u16,
    pub height: u16,
    /// 프레임 전체 바이트 수.
    pub len: u32,
}

impl FecHdr {
    fn chunk_len(&self, i: usize) -> usize {
        (self.len as usize).saturating_sub(i * FRAG_SIZE).min(FRAG_SIZE)
    }
    /// 패리티 묶음 g에 드는 데이터 조각들. 엇갈려 묶어서(g, g+groups, ...) 연달아 잃어도 여러 묶음으로 나뉜다.
    fn members(&self, g: usize) -> impl Iterator<Item = usize> + use<> {
        (g..self.count as usize).step_by(self.groups.max(1) as usize)
    }
    fn parity_len(&self, g: usize) -> usize {
        self.members(g).map(|i| self.chunk_len(i)).max().unwrap_or(0)
    }
}

/// 데이터 조각 수에 맞는 패리티 조각 수.
pub fn fec_groups(count: usize, keyframe: bool) -> usize {
    count.div_ceil(if keyframe { FEC_GROUP_KEY } else { FEC_GROUP })
}

fn write_fec(msg: &mut Vec<u8>, h: &FecHdr, payload: &[u8]) {
    msg.clear();
    msg.push(K_VFEC);
    msg.extend_from_slice(&h.frame_id.to_le_bytes());
    msg.extend_from_slice(&h.idx.to_le_bytes());
    msg.extend_from_slice(&h.count.to_le_bytes());
    msg.extend_from_slice(&h.groups.to_le_bytes());
    msg.push(if h.keyframe { F_KEY } else { 0 } | if h.retx { F_RETX } else { 0 });
    msg.extend_from_slice(&h.ts.to_le_bytes());
    msg.extend_from_slice(&h.width.to_le_bytes());
    msg.extend_from_slice(&h.height.to_le_bytes());
    msg.extend_from_slice(&h.len.to_le_bytes());
    msg.extend_from_slice(payload);
}

/// 프레임 하나를 새 형식으로 조각내어 `f(안쪽 메시지)`를 부른다. 데이터 조각을 먼저, 패리티 조각을 끝에 보낸다.
#[allow(clippy::too_many_arguments)]
pub fn fragment_fec(
    frame_id: u32,
    keyframe: bool,
    ts: u32,
    width: u16,
    height: u16,
    data: &[u8],
    mut f: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let count = data.len().div_ceil(FRAG_SIZE).max(1);
    let groups = fec_groups(count, keyframe);
    if count + groups > u16::MAX as usize || data.len() > u32::MAX as usize {
        bail!("프레임이 너무 큽니다({}바이트)", data.len());
    }
    let base = FecHdr {
        frame_id,
        idx: 0,
        count: count as u16,
        groups: groups as u16,
        keyframe,
        retx: false,
        ts,
        width,
        height,
        len: data.len() as u32,
    };
    let chunk = |i: usize| &data[(i * FRAG_SIZE).min(data.len())..((i + 1) * FRAG_SIZE).min(data.len())];
    let mut msg = Vec::with_capacity(VFEC_HDR + FRAG_SIZE);
    for i in 0..count {
        write_fec(&mut msg, &FecHdr { idx: i as u16, ..base }, chunk(i));
        f(&msg)?;
    }
    let mut par = vec![0u8; FRAG_SIZE];
    for g in 0..groups {
        let n = base.parity_len(g);
        par[..n].fill(0);
        for i in base.members(g) {
            for (p, b) in par.iter_mut().zip(chunk(i)) {
                *p ^= b;
            }
        }
        write_fec(&mut msg, &FecHdr { idx: (count + g) as u16, ..base }, &par[..n]);
        f(&msg)?;
    }
    Ok(())
}

pub fn parse_fec(msg: &[u8]) -> Option<(FecHdr, &[u8])> {
    if msg.len() < VFEC_HDR || msg[0] != K_VFEC {
        return None;
    }
    let u16at = |i: usize| u16::from_le_bytes([msg[i], msg[i + 1]]);
    let u32at = |i: usize| u32::from_le_bytes(msg[i..i + 4].try_into().unwrap());
    let h = FecHdr {
        frame_id: u32at(1),
        idx: u16at(5),
        count: u16at(7),
        groups: u16at(9),
        keyframe: msg[FLAGS_AT] & F_KEY != 0,
        retx: msg[FLAGS_AT] & F_RETX != 0,
        ts: u32at(12),
        width: u16at(16),
        height: u16at(18),
        len: u32at(20),
    };
    let (count, groups, idx, len) = (h.count as usize, h.groups as usize, h.idx as usize, h.len as usize);
    if count == 0 || groups > count || idx >= count + groups {
        return None;
    }
    if len > count * FRAG_SIZE || (count > 1 && len <= (count - 1) * FRAG_SIZE) {
        return None;
    }
    let payload = &msg[VFEC_HDR..];
    let want = if idx < count { h.chunk_len(idx) } else { h.parity_len(idx - count) };
    (payload.len() == want).then_some((h, payload))
}

/// 빠진 조각 요청을 메시지로 만든다. 조각 번호 목록이 비어 있으면 그 프레임의 데이터 조각 전부를 뜻한다
/// (프레임이 통째로 사라져 조각 수를 모르는 경우). 메시지 하나는 1100바이트를 넘지 않는다.
/// 형식: [K_NACK][항목 수 u8] 항목마다 [프레임 번호 u32][개수 u16][조각 번호 u16 * 개수]
pub fn encode_nacks(reqs: &[(u32, Vec<u16>)]) -> Vec<Vec<u8>> {
    const MAX: usize = 1100;
    let mut out = Vec::new();
    let mut msg = vec![K_NACK, 0];
    let flush = |msg: &mut Vec<u8>, out: &mut Vec<Vec<u8>>| {
        if msg[1] > 0 {
            out.push(std::mem::replace(msg, vec![K_NACK, 0]));
        }
    };
    for (id, idxs) in reqs {
        let mut rest: &[u16] = idxs;
        loop {
            if msg.len() + 6 + 2 > MAX || msg[1] == u8::MAX {
                flush(&mut msg, &mut out);
            }
            let room = (MAX - msg.len() - 6) / 2;
            let (now, later) = rest.split_at(rest.len().min(room));
            msg.extend_from_slice(&id.to_le_bytes());
            msg.extend_from_slice(&(now.len() as u16).to_le_bytes());
            for i in now {
                msg.extend_from_slice(&i.to_le_bytes());
            }
            msg[1] += 1;
            rest = later;
            if rest.is_empty() {
                break;
            }
        }
    }
    flush(&mut msg, &mut out);
    out
}

pub fn parse_nack(msg: &[u8]) -> Vec<(u32, Vec<u16>)> {
    let mut out = Vec::new();
    if msg.len() < 2 || msg[0] != K_NACK {
        return out;
    }
    let mut b = &msg[2..];
    for _ in 0..msg[1] {
        if b.len() < 6 {
            break;
        }
        let id = u32::from_le_bytes(b[..4].try_into().unwrap());
        let n = u16::from_le_bytes([b[4], b[5]]) as usize;
        b = &b[6..];
        if b.len() < n * 2 {
            break;
        }
        out.push((id, b[..n * 2].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()));
        b = &b[n * 2..];
    }
    out
}

/// 재전송용으로 최근 프레임의 평문 조각을 보관한다(호스트 쪽). 약 500ms 또는 4MB까지(기한 상한 250ms보다 오래 들고 있어야 마지막 재전송 요청에도 답할 수 있다).
pub const RETX_KEEP: Duration = Duration::from_millis(500);
pub const RETX_MAX_BYTES: usize = 4 << 20;

#[derive(Default)]
pub struct RetxStore {
    /// (프레임 번호, 보낸 시각, 조각 번호 순서의 메시지들)
    frames: std::collections::VecDeque<(u32, Instant, Vec<Vec<u8>>)>,
    bytes: usize,
}

impl RetxStore {
    pub fn insert(&mut self, frame_id: u32, now: Instant, msgs: Vec<Vec<u8>>) {
        self.bytes += msgs.iter().map(|m| m.len()).sum::<usize>();
        self.frames.push_back((frame_id, now, msgs));
        while let Some((_, t, m)) = self.frames.front() {
            if now.duration_since(*t) <= RETX_KEEP && self.bytes <= RETX_MAX_BYTES {
                break;
            }
            self.bytes -= m.iter().map(|m| m.len()).sum::<usize>();
            self.frames.pop_front();
        }
    }

    /// 요청받은 조각을 '다시 보냄' 표시를 붙여 `f`로 넘긴다. `idxs`가 비면 데이터 조각 전부. 넘긴 개수를 돌려준다.
    #[cfg(test)]
    pub fn resend(&self, frame_id: u32, idxs: &[u16], f: impl FnMut(&[u8])) -> usize {
        self.resend_limited(frame_id, idxs, usize::MAX, f)
    }

    /// `resend`와 같되 한 번에 최대 `limit`개까지만 넘긴다(앞 조각부터. 남은 조각은 넘기지 않는다).
    pub fn resend_limited(&self, frame_id: u32, idxs: &[u16], limit: usize, mut f: impl FnMut(&[u8])) -> usize {
        let Some((_, _, msgs)) = self.frames.iter().find(|(id, _, _)| *id == frame_id) else { return 0 };
        let mut tmp = Vec::new();
        let mut send = |m: &Vec<u8>| {
            tmp.clear();
            tmp.extend_from_slice(m);
            tmp[FLAGS_AT] |= F_RETX;
            f(&tmp);
        };
        if idxs.is_empty() {
            let count = msgs.first().and_then(|m| parse_fec(m)).map_or(0, |(h, _)| h.count as usize);
            let n = count.min(msgs.len()).min(limit);
            msgs.iter().take(n).for_each(&mut send);
            n
        } else {
            let mut n = 0;
            for &i in idxs {
                if n >= limit {
                    break;
                }
                if let Some(m) = msgs.get(i as usize) {
                    send(m);
                    n += 1;
                }
            }
            n
        }
    }
}

/// 다시 맞춘 결과.
#[derive(Debug)]
pub enum Event {
    Frame(Frame),
    /// 이 프레임은 기한 안에 채우지 못했다(키프레임이 필요하다).
    Lost(#[allow(dead_code)] u32),
}

/// 받는 쪽 누적 통계.
#[derive(Clone, Copy, Debug, Default)]
pub struct AsmStats {
    /// 패리티로 살린 조각.
    pub recovered: u64,
    /// 다시 보내 달라고 한 조각(프레임 통째 요청은 1로 센다).
    pub nacked: u64,
    /// 다시 보내 받은 조각.
    pub retx_got: u64,
    /// 기한 안에 못 채운 프레임.
    pub lost: u64,
    /// 뒤에 온 키프레임이 먼저 완성돼 기다리지 않고 건너뛴 프레임.
    pub skipped: u64,
    /// 이미 가진 조각이 또 왔거나, 이미 넘긴 프레임의 조각이 늦게 왔다.
    pub dup: u64,
}

struct Pending {
    id: u32,
    /// 이 프레임의 조각을 하나도 못 받았으면 None(뒤 프레임이 와서 빠진 것을 안 경우).
    info: Option<FecHdr>,
    data: Vec<Option<Vec<u8>>>,
    parity: Vec<Option<Vec<u8>>>,
    have: usize,
    last: Instant,
    /// 호스트가 이 프레임을 다 보냈다고 본 시각(뒤 프레임의 조각이 오거나, 한동안 아무것도 안 왔을 때).
    ended: Option<Instant>,
    next_nack: Option<Instant>,
}

impl Pending {
    fn new(id: u32, now: Instant) -> Self {
        Pending { id, info: None, data: Vec::new(), parity: Vec::new(), have: 0, last: now, ended: None, next_nack: None }
    }

    fn complete(&self) -> bool {
        self.info.is_some_and(|h| self.have == h.count as usize)
    }

    fn is_key(&self) -> bool {
        self.info.is_some_and(|h| h.keyframe)
    }

    /// 묶음 g에서 데이터 하나만 빠졌고 패리티가 있으면 살린다.
    fn recover(&mut self, g: usize) -> bool {
        let Some(h) = self.info else { return false };
        let Some(Some(par)) = self.parity.get(g) else { return false };
        let mut miss = None;
        for i in h.members(g) {
            if self.data[i].is_none() {
                if miss.is_some() {
                    return false;
                }
                miss = Some(i);
            }
        }
        let Some(i) = miss else { return false };
        let mut buf = par.clone();
        for j in h.members(g).filter(|&j| j != i) {
            for (b, x) in buf.iter_mut().zip(self.data[j].as_ref().unwrap()) {
                *b ^= x;
            }
        }
        buf.truncate(h.chunk_len(i));
        self.data[i] = Some(buf);
        self.have += 1;
        true
    }

    fn missing(&self) -> Vec<u16> {
        (0..self.data.len()).filter(|&i| self.data[i].is_none()).map(|i| i as u16).collect()
    }

    fn take_frame(&mut self) -> Frame {
        let h = self.info.unwrap();
        let mut data = Vec::with_capacity(h.len as usize);
        for p in self.data.drain(..) {
            data.extend_from_slice(&p.unwrap());
        }
        Frame { frame_id: h.frame_id, keyframe: h.keyframe, ts: h.ts, data, width: h.width, height: h.height }
    }
}

/// 한동안 조각이 오지 않으면 그 프레임은 다 보낸 것으로 본다.
const STALL: Duration = Duration::from_millis(5);
/// 이보다 많이 앞선 프레임이 오면 밀린 것을 모두 포기한다.
const MAX_AHEAD: u32 = 90;

fn newer(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

/// 새 형식 조각들을 프레임으로 맞춘다. 여러 프레임을 동시에 모으고 프레임 번호 순서대로 내보낸다.
/// 빈 조각은 패리티로 먼저 살리고, 안 되면 잠깐 기다렸다가 재전송을 요청하고, 기한이 지나면 잃은 것으로 본다.
#[derive(Default)]
pub struct Assembler {
    pending: Vec<Pending>,
    /// 다음에 내보낼 프레임 번호. 처음 받은 조각의 프레임부터 시작한다.
    next: Option<u32>,
    events: Vec<Event>,
    pub stats: AsmStats,
}

impl Assembler {
    pub fn push(&mut self, h: FecHdr, payload: &[u8], now: Instant) {
        if h.retx {
            self.stats.retx_got += 1;
        }
        let mut next = *self.next.get_or_insert(h.frame_id);
        if newer(next, h.frame_id) {
            self.stats.dup += 1;
            return;
        }
        if h.frame_id.wrapping_sub(next) >= MAX_AHEAD {
            // 오래 끊겼다가 다시 왔다. 밀린 것은 포기하고 여기서 다시 시작한다.
            self.events.push(Event::Lost(next));
            self.stats.lost += 1;
            self.pending.clear();
            next = h.frame_id;
            self.next = Some(next);
        }
        // 호스트는 프레임을 차례로 보내므로, 이 프레임보다 앞선 프레임은 보내기가 끝났다.
        for p in &mut self.pending {
            if newer(h.frame_id, p.id) && p.ended.is_none() {
                p.ended = Some(now);
            }
        }
        let i = match self.pending.iter().position(|p| p.id == h.frame_id) {
            Some(i) => i,
            None => {
                self.pending.push(Pending::new(h.frame_id, now));
                self.pending.len() - 1
            }
        };
        let p = &mut self.pending[i];
        match p.info {
            None => {
                p.info = Some(FecHdr { idx: 0, retx: false, ..h });
                p.data = vec![None; h.count as usize];
                p.parity = vec![None; h.groups as usize];
            }
            Some(old) if old.count != h.count || old.groups != h.groups || old.len != h.len => return,
            Some(_) => {}
        }
        p.last = now;
        let (idx, count, groups) = (h.idx as usize, h.count as usize, h.groups as usize);
        let g = if idx < count {
            if p.data[idx].is_some() {
                self.stats.dup += 1;
                return;
            }
            p.data[idx] = Some(payload.to_vec());
            p.have += 1;
            if groups == 0 {
                return;
            }
            idx % groups
        } else {
            let g = idx - count;
            if p.parity[g].is_some() {
                self.stats.dup += 1;
                return;
            }
            p.parity[g] = Some(payload.to_vec());
            g
        };
        if p.recover(g) {
            self.stats.recovered += 1;
        }
    }

    /// 시간에 따른 일을 한다(재전송 요청, 기한 지난 프레임 포기, 순서대로 내보내기). 조각을 받을 때마다와 몇 ms마다 부른다.
    /// `nacks`에 (프레임 번호, 빠진 조각 번호들; 비면 전부)를 더한다.
    pub fn poll(&mut self, now: Instant, rtt: Duration, nacks: &mut Vec<(u32, Vec<u16>)>, out: &mut Vec<Event>) {
        out.append(&mut self.events);
        let Some(mut next) = self.next else { return };
        // 앞에 통째로 사라진 프레임이 있으면 자리를 만든다(뒤 프레임이 왔으니 이미 다 보낸 것이다).
        if let Some(ahead) = self.pending.iter().map(|p| p.id.wrapping_sub(next)).max() {
            for d in 0..ahead {
                let id = next.wrapping_add(d);
                if !self.pending.iter().any(|p| p.id == id) {
                    let mut p = Pending::new(id, now);
                    p.ended = Some(now);
                    self.pending.push(p);
                }
            }
        }
        // 이번 호출에서 더하는 재전송 요청의 시작 위치(`nacks`에 앞선 요청이 있으면 건드리지 않는다)와, 가장 오래된 프레임의 번호.
        let nacks_start = nacks.len();
        let oldest = next;
        let nack_wait = (rtt / 2).clamp(Duration::from_millis(3), Duration::from_millis(60));
        // 재전송이 한두 번 더 닿을 만큼 기다린다. 너무 짧으면(예전: 왕복x1.5+10ms) 재전송이 조금만 늦어도 프레임을 버리고
        // 키프레임을 기다리느라 화면이 뚝 끊긴다. 기다리는 동안 뒤 프레임은 쌓여 있다가 한꺼번에 나가므로 끊김보다 낫다.
        // 상한 250ms: 왕복이 아주 길어져도 기한이 호스트 재전송 보관(RETX_KEEP)을 넘지 않게 하고, 끊긴 화면이 너무 오래 멈추지 않게 한다.
        let deadline = (rtt * 3 + Duration::from_millis(40)).max(Duration::from_millis(80)).min(Duration::from_millis(250));
        let renack = rtt + Duration::from_millis(5);
        for p in &mut self.pending {
            if p.complete() {
                continue;
            }
            if p.ended.is_none() && now >= p.last + STALL {
                p.ended = Some(now);
            }
            let Some(ended) = p.ended else { continue };
            let first = p.next_nack.is_none();
            let due = p.next_nack.unwrap_or(ended + nack_wait);
            // 다시 묻는 것은 답이 기한 안에 올 수 있을 때만 한다.
            if now >= due && (first || now + rtt < ended + deadline) {
                let miss = p.missing();
                self.stats.nacked += miss.len().max(1) as u64;
                nacks.push((p.id, miss));
                p.next_nack = Some(now + renack);
            }
        }
        // 오래된 프레임부터 요청한다: 화면을 막고 있는 가장 오래된 프레임의 조각이 먼저 호스트에 닿고, 호스트 예산(메시지당 조각 수)이 모자라도 뒤 프레임이 잘린다.
        nacks[nacks_start..].sort_by_key(|(id, _)| id.wrapping_sub(oldest));
        // 순서대로 내보낸다.
        while let Some(i) = self.pending.iter().position(|p| p.id == next) {
            if self.pending[i].complete() {
                let f = self.pending.swap_remove(i).take_frame();
                out.push(Event::Frame(f));
                next = next.wrapping_add(1);
                continue;
            }
            // 뒤에 완성된 키프레임이 있으면 앞의 빈 프레임을 기다리지 않는다(키프레임부터 다시 그리면 된다).
            let key =
                self.pending.iter().filter(|p| p.complete() && p.is_key()).map(|p| p.id).min_by_key(|id| id.wrapping_sub(next));
            if let Some(k) = key {
                self.stats.skipped += k.wrapping_sub(next) as u64;
                self.pending.retain(|p| !newer(k, p.id));
                next = k;
                continue;
            }
            if self.pending[i].ended.is_some_and(|e| now >= e + deadline) {
                self.pending.swap_remove(i);
                out.push(Event::Lost(next));
                self.stats.lost += 1;
                next = next.wrapping_add(1);
                continue;
            }
            break;
        }
        self.next = Some(next);
    }

    /// 아직 덜 받은 키프레임이 있다(이때는 키프레임을 또 요청하지 않는다).
    pub fn key_in_flight(&self) -> bool {
        self.pending.iter().any(|p| p.is_key() && !p.complete())
    }

    /// 모으는 중인 프레임 수.
    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

// ---------- 입력 ----------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    /// 캡처 화면 안의 위치. 0..=65535로 정규화.
    MouseMove { x: u16, y: u16 },
    /// button: 0 왼쪽, 1 오른쪽, 2 가운데
    MouseButton { button: u8, down: bool },
    /// 휠 한 칸이 120
    Wheel { delta: i16 },
    /// vk: Windows 가상 키 코드. ext: 확장 키(숫자패드 Enter 등) 강제
    Key { vk: u8, down: bool, ext: bool },
}

pub const EVENT_SIZE: usize = 4 + 5;
pub const MAX_EVENTS_PER_PACKET: usize = 32;

impl InputEvent {
    fn encode(&self, out: &mut Vec<u8>) {
        let (t, a, b): (u8, u16, u16) = match *self {
            InputEvent::MouseMove { x, y } => (1, x, y),
            InputEvent::MouseButton { button, down } => (2, button as u16, down as u16),
            InputEvent::Wheel { delta } => (3, delta as u16, 0),
            InputEvent::Key { vk, down, ext } => (4, vk as u16, down as u16 | (ext as u16) << 1),
        };
        out.push(t);
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
    }

    fn decode(b: &[u8]) -> Option<Self> {
        let a = u16::from_le_bytes([b[1], b[2]]);
        let v = u16::from_le_bytes([b[3], b[4]]);
        Some(match b[0] {
            1 => InputEvent::MouseMove { x: a, y: v },
            2 if a <= 2 => InputEvent::MouseButton { button: a as u8, down: v & 1 != 0 },
            3 => InputEvent::Wheel { delta: a as i16 },
            4 if (1..=254).contains(&a) => InputEvent::Key { vk: a as u8, down: v & 1 != 0, ext: v & 2 != 0 },
            _ => return None,
        })
    }
}

/// 입력 묶음 메시지를 만든다. 각 이벤트에는 순번이 붙는다.
pub fn encode_input(events: &[(u32, InputEvent)]) -> Vec<u8> {
    let n = events.len().min(MAX_EVENTS_PER_PACKET);
    let mut msg = Vec::with_capacity(2 + n * EVENT_SIZE);
    msg.push(K_INPUT);
    msg.push(n as u8);
    for (seq, ev) in &events[..n] {
        msg.extend_from_slice(&seq.to_le_bytes());
        ev.encode(&mut msg);
    }
    msg
}

pub fn decode_input(msg: &[u8]) -> Vec<(u32, InputEvent)> {
    let mut out = Vec::new();
    if msg.len() < 2 || msg[0] != K_INPUT {
        return out;
    }
    for chunk in msg[2..].chunks_exact(EVENT_SIZE).take(msg[1] as usize) {
        let seq = u32::from_le_bytes(chunk[..4].try_into().unwrap());
        if let Some(ev) = InputEvent::decode(&chunk[4..]) {
            out.push((seq, ev));
        }
    }
    out
}

// ---------- 왕복 시간 측정 ----------

/// 클라이언트가 보내는 핑. `client_us`는 클라이언트 시계(마이크로초).
pub fn ping(client_us: u32) -> [u8; 5] {
    let t = client_us.to_le_bytes();
    [K_PING, t[0], t[1], t[2], t[3]]
}

/// 호스트의 응답. 받은 시각 값을 그대로 돌려주고 호스트 시계(ms)를 붙인다.
pub fn pong(ping: &[u8], host_ms: u32) -> Option<[u8; 9]> {
    if ping.len() < 5 || ping[0] != K_PING {
        return None;
    }
    let h = host_ms.to_le_bytes();
    Some([K_PONG, ping[1], ping[2], ping[3], ping[4], h[0], h[1], h[2], h[3]])
}

/// (클라이언트가 보냈던 시각, 호스트 시계)를 돌려준다.
pub fn parse_pong(msg: &[u8]) -> Option<(u32, u32)> {
    if msg.len() < 9 || msg[0] != K_PONG {
        return None;
    }
    Some((u32::from_le_bytes(msg[1..5].try_into().unwrap()), u32::from_le_bytes(msg[5..9].try_into().unwrap())))
}

// ---------- 경로 ----------

/// 상대에게 가는 길. 직접 가거나, 계정 서버를 거쳐 간다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    Direct(std::net::SocketAddr),
    Relay { server: std::net::SocketAddr, conn: [u8; 16] },
}

impl Path {
    /// 보낸다. 시험용 환경변수 `SKYLANE_SIM_LOSS`(퍼센트, 소수 가능)가 있으면 연결이 만들어진 뒤의 패킷(T_DATA)을
    /// 그 비율로 버리고, `SKYLANE_SIM_DELAY_MS`가 있으면 그만큼 늦게 보낸다.
    pub fn send(&self, sock: &std::net::UdpSocket, pkt: &[u8]) {
        let sim = sim();
        let data = pkt.first() == Some(&T_DATA);
        if data && sim.loss > 0.0 && rand::random::<f64>() * 100.0 < sim.loss {
            return;
        }
        let (to, wrapped) = match self {
            Path::Direct(addr) => (*addr, None),
            Path::Relay { server, conn } => {
                let mut out = Vec::with_capacity(17 + pkt.len());
                out.push(T_RELAY);
                out.extend_from_slice(conn);
                out.extend_from_slice(pkt);
                (*server, Some(out))
            }
        };
        let bytes = wrapped.as_deref().unwrap_or(pkt);
        if data && !sim.delay.is_zero() {
            send_later(sock, to, bytes.to_vec(), sim.delay);
        } else {
            let _ = sock.send_to(bytes, to);
        }
    }

    pub fn is_relay(&self) -> bool {
        matches!(self, Path::Relay { .. })
    }
}

// ---------- 손실 흉내(시험용) ----------

struct Sim {
    loss: f64,
    delay: Duration,
}

fn sim() -> &'static Sim {
    static SIM: std::sync::OnceLock<Sim> = std::sync::OnceLock::new();
    SIM.get_or_init(|| {
        let num = |k: &str| {
            std::env::var(k).ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0)
        };
        let s = Sim {
            loss: num("SKYLANE_SIM_LOSS").min(100.0),
            delay: Duration::from_secs_f64(num("SKYLANE_SIM_DELAY_MS").min(5000.0) / 1000.0),
        };
        if s.loss > 0.0 || !s.delay.is_zero() {
            println!("시험용 손실 흉내: 보내는 패킷의 {}%를 버리고 {}ms 늦게 보냅니다", s.loss, s.delay.as_millis());
        }
        s
    })
}

type Delayed = (Instant, std::sync::Arc<std::net::UdpSocket>, std::net::SocketAddr, Vec<u8>);

/// 정해진 시간 뒤에 보낸다(지연 흉내). 지연이 일정하므로 순서는 그대로다.
fn send_later(sock: &std::net::UdpSocket, to: std::net::SocketAddr, pkt: Vec<u8>, delay: Duration) {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, mpsc};
    static TX: std::sync::OnceLock<Mutex<mpsc::Sender<Delayed>>> = std::sync::OnceLock::new();
    static SOCKS: std::sync::OnceLock<Mutex<HashMap<std::net::SocketAddr, Arc<std::net::UdpSocket>>>> =
        std::sync::OnceLock::new();
    let Ok(local) = sock.local_addr() else { return };
    let clone = {
        let mut socks = SOCKS.get_or_init(Default::default).lock().unwrap();
        match socks.get(&local) {
            Some(s) => s.clone(),
            None => {
                let Ok(s) = sock.try_clone() else { return };
                socks.entry(local).or_insert(Arc::new(s)).clone()
            }
        }
    };
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Delayed>();
        std::thread::spawn(move || {
            while let Ok((at, s, to, pkt)) = rx.recv() {
                let now = Instant::now();
                if at > now {
                    std::thread::sleep(at - now);
                }
                let _ = s.send_to(&pkt, to);
            }
        });
        Mutex::new(tx)
    });
    let _ = tx.lock().unwrap().send((Instant::now() + delay, clone, to, pkt));
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Path::Direct(a) => write!(f, "{a}"),
            Path::Relay { .. } => write!(f, "서버 중계"),
        }
    }
}

/// 받은 패킷이 어느 길로 왔는지 가린다. 중계 패킷은 껍데기를 벗겨 돌려준다.
/// 서버가 아닌 곳에서 온 중계 패킷은 버린다.
pub fn unwrap_packet(server: Option<std::net::SocketAddr>, from: std::net::SocketAddr, data: &[u8]) -> Option<(Path, &[u8])> {
    if data.first() == Some(&T_RELAY) {
        let server = server.filter(|s| *s == from)?;
        if data.len() < 18 {
            return None;
        }
        return Some((Path::Relay { server, conn: data[1..17].try_into().unwrap() }, &data[17..]));
    }
    Some((Path::Direct(from), data))
}

// ---------- 소켓 ----------

/// 수신, 송신 버퍼를 넉넉히 잡은 UDP 소켓. 키프레임처럼 큰 프레임이 한꺼번에 와도 흘리지 않게 한다.
pub fn udp_socket(bind: std::net::SocketAddr) -> Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(8 << 20);
    let _ = sock.set_send_buffer_size(8 << 20);
    sock.bind(&bind.into())?;
    Ok(sock.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_packets_are_unwrapped_only_from_the_server() {
        let server: std::net::SocketAddr = "10.0.0.1:47700".parse().unwrap();
        let other: std::net::SocketAddr = "10.0.0.2:5000".parse().unwrap();
        let mut pkt = vec![T_RELAY];
        pkt.extend_from_slice(&[7u8; 16]);
        pkt.extend_from_slice(b"inner");
        let (path, inner) = unwrap_packet(Some(server), server, &pkt).unwrap();
        assert_eq!((path, inner), (Path::Relay { server, conn: [7; 16] }, &b"inner"[..]));
        assert!(unwrap_packet(Some(server), other, &pkt).is_none(), "서버가 아닌 곳의 중계 패킷은 버린다");
        assert!(unwrap_packet(None, server, &pkt).is_none());
        assert_eq!(unwrap_packet(Some(server), other, b"\x03abc").unwrap().0, Path::Direct(other));
    }

    #[test]
    fn server_and_peer_handshakes_do_not_mix() {
        let psk = [9u8; 32];
        let (mut i, mut r) = (srv_initiator(&psk).unwrap(), responder(&psk).unwrap());
        let (mut m, mut p) = ([0u8; 128], [0u8; 128]);
        let n = i.write_message(&[VERSION], &mut m).unwrap();
        assert!(r.read_message(&m[..n], &mut p).is_err());
    }

    #[test]
    fn ping_pong_roundtrip() {
        let p = pong(&ping(123_456_789), 4242).unwrap();
        assert_eq!(parse_pong(&p), Some((123_456_789, 4242)));
        assert!(pong(&[K_PING, 1], 0).is_none() && parse_pong(&p[..8]).is_none());
    }

    fn pair(code_a: &str, code_b: &str) -> Result<(Session, Session, Welcome)> {
        let mut i = initiator(&psk_from_code(code_a)?)?;
        let mut r = responder(&psk_from_code(code_b)?)?;
        let (mut m1, mut m2, mut p) = ([0u8; 256], [0u8; 256], [0u8; 256]);
        let n1 = i.write_message(&[VERSION], &mut m1)?;
        r.read_message(&m1[..n1], &mut p)?;
        let w = Welcome { width: 1516, height: 852, fps: 60, view_only: false, caps: Some(CAPS_ALL), mbps: 20 };
        let n2 = r.write_message(&w.encode(), &mut m2)?;
        let np = i.read_message(&m2[..n2], &mut p)?;
        let got = Welcome::decode(&p[..np])?;
        Ok((Session::new(i)?, Session::new(r)?, got))
    }

    #[test]
    fn code_is_random_and_normalized() {
        let (a, b) = (new_code(), new_code());
        assert_ne!(a, b);
        assert_eq!(a.len(), 19);
        assert_eq!(normalize_code("abcd-efgh jklm"), "ABCDEFGHJKLM");
        assert!(psk_from_code("short").is_err());
        assert_eq!(psk_from_code("abcd-efgh-jklm").unwrap(), psk_from_code("ABCDEFGHJKLM").unwrap());
    }

    #[test]
    fn handshake_and_roundtrip() {
        let (mut c, mut h, w) = pair("ABCD-EFGH-JKLM-NPQR", "abcdefghjklmnpqr").unwrap();
        assert_eq!(w, Welcome { width: 1516, height: 852, fps: 60, view_only: false, caps: Some(CAPS_ALL), mbps: 20 });
        let (mut pkt, mut out) = (Vec::new(), Vec::new());
        c.seal(b"hello host", &mut pkt).unwrap();
        h.open(&pkt, &mut out).unwrap();
        assert_eq!(out, b"hello host");
        h.seal(b"hello client", &mut pkt).unwrap();
        c.open(&pkt, &mut out).unwrap();
        assert_eq!(out, b"hello client");
    }

    #[test]
    fn wrong_code_fails_handshake() {
        assert!(pair("ABCD-EFGH-JKLM-NPQR", "ABCD-EFGH-JKLM-NPQS").is_err());
    }

    #[test]
    fn tampered_and_replayed_packets_are_rejected() {
        let (mut c, mut h, _) = pair("ABCD-EFGH-JKLM-NPQR", "ABCD-EFGH-JKLM-NPQR").unwrap();
        let (mut pkt, mut out) = (Vec::new(), Vec::new());
        c.seal(b"click", &mut pkt).unwrap();
        let mut bad = pkt.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(h.open(&bad, &mut out).is_err());
        h.open(&pkt, &mut out).unwrap();
        assert!(h.open(&pkt, &mut out).is_err(), "같은 패킷을 두 번 받으면 안 된다");
    }

    #[test]
    fn replay_window_handles_reordering() {
        let mut r = Replay::default();
        for n in [5u64, 3, 4, 100, 99, 1500] {
            assert!(r.fresh(n), "{n}");
            r.commit(n);
            assert!(!r.fresh(n), "{n}");
        }
        assert!(!r.fresh(100) && !r.fresh(99));
        assert!(r.fresh(1499) && r.fresh(477));
        assert!(!r.fresh(476), "창(1024)보다 오래된 번호는 거부");
    }

    #[test]
    fn fragments_reassemble_out_of_order() {
        let data: Vec<u8> = (0..FRAG_SIZE * 3 + 77).map(|i| (i % 251) as u8).collect();
        let mut msgs = Vec::new();
        fragment(7, true, 1234, &data, |m| {
            msgs.push(m.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(msgs.len(), 4);
        msgs.reverse();
        let mut ra = Reassembler::default();
        let mut done = None;
        for m in &msgs {
            let (h, d) = parse_video(m).unwrap();
            let (f, lost) = ra.push(h, d);
            assert!(!lost);
            if f.is_some() {
                done = f;
            }
        }
        let f = done.unwrap();
        assert_eq!((f.frame_id, f.keyframe, f.ts), (7, true, 1234));
        assert_eq!(f.data, data);
    }

    #[test]
    fn incomplete_frame_is_reported_lost() {
        let data = vec![9u8; FRAG_SIZE * 2];
        let (mut a, mut b) = (Vec::new(), Vec::new());
        fragment(1, false, 0, &data, |m| Ok(a.push(m.to_vec()))).unwrap();
        fragment(2, false, 0, &data, |m| Ok(b.push(m.to_vec()))).unwrap();
        let mut ra = Reassembler::default();
        let (h, d) = parse_video(&a[0]).unwrap();
        assert!(ra.push(h, d).0.is_none());
        let (h, d) = parse_video(&b[0]).unwrap();
        let (f, lost) = ra.push(h, d);
        assert!(f.is_none() && lost, "1번 프레임을 못 채웠으니 손실로 알려야 한다");
        let (h, d) = parse_video(&b[1]).unwrap();
        assert_eq!(ra.push(h, d).0.unwrap().frame_id, 2);
        let (h, d) = parse_video(&a[1]).unwrap();
        assert!(ra.push(h, d).0.is_none(), "늦게 온 옛 조각은 무시");
    }

    #[test]
    fn input_roundtrip() {
        let evs = vec![
            (1, InputEvent::MouseMove { x: 65535, y: 0 }),
            (2, InputEvent::MouseButton { button: 1, down: true }),
            (3, InputEvent::Wheel { delta: -120 }),
            (4, InputEvent::Key { vk: 0x0D, down: true, ext: true }),
            (5, InputEvent::Key { vk: 0x41, down: false, ext: false }),
        ];
        assert_eq!(decode_input(&encode_input(&evs)), evs);
        // 알 수 없는 종류나 범위를 벗어난 값은 버린다.
        let mut bad = encode_input(&[(9, InputEvent::Key { vk: 0x41, down: true, ext: false })]);
        bad[6] = 99;
        assert!(decode_input(&bad).is_empty());
    }

    #[test]
    fn caps_are_negotiated_and_old_format_still_parses() {
        // 새 응답(9바이트: 기능, 화질 포함), 기능만 있는 응답(8바이트), 옛 응답(7바이트) 모두 읽는다.
        let w = Welcome { width: 1920, height: 1080, fps: 60, view_only: true, caps: Some(CAP_FEC | CAP_REL), mbps: 20 };
        let b = w.encode();
        assert_eq!(b.len(), 9);
        assert_eq!(Welcome::decode(&b).unwrap(), w);
        assert_eq!(Welcome::decode(&b[..8]).unwrap(), Welcome { mbps: 0, ..w });
        assert_eq!(Welcome::decode(&b[..7]).unwrap(), Welcome { caps: None, mbps: 0, ..w });
        assert_eq!(Welcome { caps: None, ..w }.encode().len(), 7);
        // 연결 요청: 옛 프로그램은 [VERSION]만 보낸다.
        assert_eq!(parse_hello(&hello_payload(Some(CAPS_ALL))).unwrap(), CAPS_ALL);
        assert_eq!(parse_hello(&hello_payload(None)).unwrap(), 0);
        assert_eq!(hello_payload(None), vec![VERSION]);
        assert!(parse_hello(&[VERSION + 1, 7]).is_err() && parse_hello(&[]).is_err());
    }

    /// 시험용 작은 난수(xorshift). 매번 같은 순서로 나온다.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn chance(&mut self, p: f64) -> bool {
            (self.next() % 1_000_000) as f64 / 1e6 < p
        }
    }

    fn frame_bytes(id: u32, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i as u32).wrapping_mul(31).wrapping_add(id.wrapping_mul(7)) as u8).collect()
    }

    fn fec_msgs(id: u32, key: bool, data: &[u8]) -> Vec<Vec<u8>> {
        let mut msgs = Vec::new();
        fragment_fec(id, key, id * 16, 1280, 720, data, |m| {
            msgs.push(m.to_vec());
            Ok(())
        })
        .unwrap();
        msgs
    }

    fn push_msg(asm: &mut Assembler, m: &[u8], now: Instant) {
        let (h, p) = parse_fec(m).expect("올바른 조각");
        asm.push(h, p, now);
    }

    #[test]
    fn fec_recovers_one_loss_per_group() {
        for (len, key) in [
            (0, false),
            (1, false),
            (FRAG_SIZE, false),
            (FRAG_SIZE * 8, false),
            (FRAG_SIZE * 9 + 1, false),
            (FRAG_SIZE * 20 + 5, true),
        ] {
            let data = frame_bytes(1, len);
            let msgs = fec_msgs(3, key, &data);
            let count = len.div_ceil(FRAG_SIZE).max(1);
            let groups = fec_groups(count, key);
            assert_eq!(msgs.len(), count + groups, "{len}");
            assert!(msgs.iter().all(|m| m.len() <= VFEC_HDR + FRAG_SIZE));
            let mut asm = Assembler::default();
            let now = Instant::now();
            // 데이터 조각 g는 묶음 g에 든다. 묶음마다 하나씩 잃는다.
            for m in msgs.iter().enumerate().filter(|(i, _)| *i >= groups).map(|(_, m)| m) {
                push_msg(&mut asm, m, now);
            }
            let (mut nacks, mut out) = (Vec::new(), Vec::new());
            asm.poll(now, Duration::from_millis(20), &mut nacks, &mut out);
            assert!(nacks.is_empty());
            match &out[..] {
                [Event::Frame(f)] => {
                    assert_eq!(f.data, data, "{len}");
                    assert_eq!((f.frame_id, f.keyframe, f.ts, f.width, f.height), (3, key, 48, 1280, 720));
                }
                other => panic!("{len}: {other:?}"),
            }
            assert_eq!(asm.stats.recovered, groups as u64);
        }
        // 잘못된 조각(길이가 헤더와 안 맞음)은 버린다.
        let mut m = fec_msgs(1, false, &frame_bytes(1, 100))[0].clone();
        m.pop();
        assert!(parse_fec(&m).is_none());
    }

    #[test]
    fn nack_messages_roundtrip_and_split() {
        let reqs = vec![(5u32, vec![1u16, 2, 3]), (6, vec![]), (7, (0..1500).collect()), (u32::MAX, vec![9])];
        let msgs = encode_nacks(&reqs);
        assert!(msgs.len() >= 3 && msgs.iter().all(|m| m.len() <= 1100));
        let mut merged: Vec<(u32, Vec<u16>)> = Vec::new();
        for m in &msgs {
            for (id, idxs) in parse_nack(m) {
                match merged.last_mut() {
                    Some((last, v)) if *last == id && !idxs.is_empty() => v.extend(idxs),
                    _ => merged.push((id, idxs)),
                }
            }
        }
        assert_eq!(merged, reqs);
        assert!(parse_nack(&[K_NACK, 3, 1]).is_empty());
    }

    #[test]
    fn assembler_orders_frames_and_asks_for_missing() {
        let t0 = Instant::now();
        let ms = |x: u64| t0 + Duration::from_millis(x);
        let rtt = Duration::from_millis(20);
        let mut store = RetxStore::default();
        let datas: Vec<Vec<u8>> =
            (0..4).map(|id| frame_bytes(id, if id == 0 { FRAG_SIZE * 5 } else { FRAG_SIZE * 3 - 10 })).collect();
        let wire: Vec<Vec<Vec<u8>>> = (0..4).map(|id| fec_msgs(id as u32, id == 0, &datas[id])).collect();
        for (id, msgs) in wire.iter().enumerate() {
            store.insert(id as u32, t0, msgs.clone());
        }
        let mut asm = Assembler::default();
        // 1번 프레임은 같은 묶음에서 둘을 잃어 패리티로 못 살린다. 2, 3번이 먼저 다 온다.
        for (id, msgs) in wire.iter().enumerate() {
            for (i, m) in msgs.iter().enumerate() {
                if !(id == 1 && i < 2) {
                    push_msg(&mut asm, m, t0);
                }
            }
        }
        let (mut nacks, mut out) = (Vec::new(), Vec::new());
        asm.poll(t0, rtt, &mut nacks, &mut out);
        assert!(matches!(&out[..], [Event::Frame(f)] if f.frame_id == 0 && f.data == datas[0]));
        assert!(nacks.is_empty(), "왕복의 절반은 기다린다");
        out.clear();
        asm.poll(ms(11), rtt, &mut nacks, &mut out);
        assert_eq!(nacks, vec![(1, vec![0, 1])]);
        assert!(out.is_empty(), "1번이 올 때까지 2, 3번은 붙잡아 둔다");
        for (id, idxs) in nacks.drain(..) {
            assert_eq!(store.resend(id, &idxs, |m| push_msg(&mut asm, m, ms(31))), 2);
        }
        asm.poll(ms(31), rtt, &mut nacks, &mut out);
        let ids: Vec<u32> = out.iter().map(|e| if let Event::Frame(f) = e { f.frame_id } else { 99 }).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        for e in &out {
            if let Event::Frame(f) = e {
                assert_eq!(f.data, datas[f.frame_id as usize]);
            }
        }
        assert_eq!(asm.stats.retx_got, 2);
    }

    #[test]
    fn nacks_are_ordered_oldest_frame_first() {
        let t0 = Instant::now();
        let ms = |x: u64| t0 + Duration::from_millis(x);
        let rtt = Duration::from_millis(20);
        let datas: Vec<Vec<u8>> = (0..5).map(|id| frame_bytes(id, FRAG_SIZE * 3 - 10)).collect();
        let wire: Vec<Vec<Vec<u8>>> = (0..5).map(|id| fec_msgs(id as u32, false, &datas[id])).collect();
        let mut asm = Assembler::default();
        // 0번을 먼저 받아 다음 내보낼 프레임을 0번으로 하고, 그 뒤 3, 2, 1번 순서로 받는다(받은 순서와 프레임 순서가 다르게).
        // 0~3번은 앞의 두 조각이 빠져 패리티로 못 살린다. 4번은 다 와서 앞 프레임들의 보내기가 끝났음을 알린다.
        for id in [0usize, 3, 2, 1, 4] {
            for (i, m) in wire[id].iter().enumerate() {
                if !(id < 4 && i < 2) {
                    push_msg(&mut asm, m, t0);
                }
            }
        }
        let (mut nacks, mut out) = (Vec::new(), Vec::new());
        asm.poll(ms(11), rtt, &mut nacks, &mut out);
        let ids: Vec<u32> = nacks.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![0, 1, 2, 3], "오래된 프레임부터");
        assert!(nacks.iter().all(|(_, idxs)| idxs == &vec![0, 1]));
        // `nacks`에 이미 담겨 있던 앞선 요청은 건드리지 않는다
        let mut nacks = vec![(77u32, vec![5u16])];
        let mut asm2 = Assembler::default();
        for id in [0usize, 1, 4] {
            for (i, m) in wire[id].iter().enumerate() {
                if !(id < 4 && i < 2) {
                    push_msg(&mut asm2, m, t0);
                }
            }
        }
        asm2.poll(ms(11), rtt, &mut nacks, &mut out);
        let ids: Vec<u32> = nacks.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![77, 0, 1]);
    }

    #[test]
    fn resend_limited_keeps_front_pieces_only() {
        let mut store = RetxStore::default();
        let data = frame_bytes(9, FRAG_SIZE * 5);
        let msgs = fec_msgs(9, true, &data);
        let data_count = parse_fec(&msgs[0]).unwrap().0.count as usize;
        assert!(data_count >= 5);
        store.insert(9, Instant::now(), msgs);
        // '전부 요청'은 앞 조각부터 한도까지만
        let mut got = Vec::new();
        assert_eq!(store.resend_limited(9, &[], 3, |m| got.push(parse_fec(m).unwrap().0.idx)), 3);
        assert_eq!(got, vec![0, 1, 2]);
        // 한도가 더 크면 데이터 조각 전부
        assert_eq!(store.resend_limited(9, &[], 1000, |_| {}), data_count);
        // 조각 목록도 앞에서부터 한도까지
        let mut got = Vec::new();
        assert_eq!(store.resend_limited(9, &[4, 2, 1, 0], 2, |m| got.push(parse_fec(m).unwrap().0.idx)), 2);
        assert_eq!(got, vec![4, 2]);
        assert_eq!(store.resend_limited(9, &[0], 0, |_| {}), 0);
    }

    #[test]
    fn assembler_gives_up_after_deadline_and_skips_to_keyframe() {
        let t0 = Instant::now();
        let ms = |x: u64| t0 + Duration::from_millis(x);
        let rtt = Duration::from_millis(20);
        let data = frame_bytes(0, FRAG_SIZE * 3);
        let mut asm = Assembler::default();
        let (mut nacks, mut out) = (Vec::new(), Vec::new());
        for m in fec_msgs(0, true, &data) {
            push_msg(&mut asm, &m, t0);
        }
        // 1번은 둘을 잃고(못 살림), 2번은 다 온다.
        for m in fec_msgs(1, false, &data).iter().skip(2) {
            push_msg(&mut asm, m, t0);
        }
        for m in fec_msgs(2, false, &data) {
            push_msg(&mut asm, &m, t0);
        }
        asm.poll(t0, rtt, &mut nacks, &mut out);
        assert_eq!(out.len(), 1);
        out.clear();
        asm.poll(ms(100), rtt, &mut nacks, &mut out);
        assert!(matches!(&out[..], [Event::Lost(1), Event::Frame(f)] if f.frame_id == 2), "{out:?}");
        // 3번이 덜 왔는데 4번 키프레임이 다 오면 3번을 기다리지 않는다.
        out.clear();
        for m in fec_msgs(3, false, &data).iter().skip(2) {
            push_msg(&mut asm, m, ms(100));
        }
        for m in fec_msgs(4, true, &data) {
            push_msg(&mut asm, &m, ms(100));
        }
        assert!(!asm.key_in_flight());
        asm.poll(ms(100), rtt, &mut nacks, &mut out);
        assert!(matches!(&out[..], [Event::Frame(f)] if f.frame_id == 4 && f.keyframe), "{out:?}");
        assert_eq!(asm.stats.skipped, 1);
        // 5번이 통째로 사라지고 6번이 오면 5번 전부를 요청한다.
        out.clear();
        nacks.clear();
        for m in fec_msgs(6, false, &data) {
            push_msg(&mut asm, &m, ms(110));
        }
        asm.poll(ms(110), rtt, &mut nacks, &mut out);
        asm.poll(ms(121), rtt, &mut nacks, &mut out);
        assert_eq!(nacks, vec![(5, vec![])]);
        assert!(out.is_empty());
        // 늦게 온 옛 조각은 무시한다.
        push_msg(&mut asm, &fec_msgs(1, false, &data)[0], ms(121));
        assert_eq!(asm.pending(), 2);
    }

    #[test]
    fn video_survives_random_loss_with_fec_and_nack() {
        // 패킷 5% 손실, 도착 순서 섞임(지연 10~13ms), 왕복 20ms. 프레임 300개를 16ms마다 보낸다.
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let t0 = Instant::now();
        let ms = |x: u64| t0 + Duration::from_millis(x);
        let rtt = Duration::from_millis(20);
        let loss = 0.05;
        let mut store = RetxStore::default();
        let mut asm = Assembler::default();
        let mut to_client: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut to_host: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut sent: Vec<Vec<u8>> = Vec::new();
        let (mut got, mut lost) = (Vec::new(), 0);
        let (mut nacks, mut out) = (Vec::new(), Vec::new());
        for t in 0..6000u64 {
            if t % 16 == 0 && t / 16 < 300 {
                let id = (t / 16) as u32;
                let key = id % 60 == 0;
                let data = frame_bytes(id, if key { FRAG_SIZE * 40 + 3 } else { 300 + (rng.next() % 9000) as usize });
                let msgs = fec_msgs(id, key, &data);
                for m in &msgs {
                    if !rng.chance(loss) {
                        to_client.push((t + 10 + rng.next() % 4, m.clone()));
                    }
                }
                store.insert(id, ms(t), msgs);
                sent.push(data);
            }
            let (now, later): (Vec<_>, Vec<_>) = to_host.drain(..).partition(|(at, _)| *at <= t);
            to_host = later;
            for (_, m) in now {
                for (id, idxs) in parse_nack(&m) {
                    store.resend(id, &idxs, |m| {
                        if !rng.chance(loss) {
                            to_client.push((t + 10 + rng.next() % 4, m.to_vec()));
                        }
                    });
                }
            }
            let (now, later): (Vec<_>, Vec<_>) = to_client.drain(..).partition(|(at, _)| *at <= t);
            to_client = later;
            for (_, m) in now {
                push_msg(&mut asm, &m, ms(t));
            }
            asm.poll(ms(t), rtt, &mut nacks, &mut out);
            for m in encode_nacks(&nacks) {
                if !rng.chance(loss) {
                    to_host.push((t + 10, m));
                }
            }
            nacks.clear();
            for e in out.drain(..) {
                match e {
                    Event::Frame(f) => got.push(f),
                    Event::Lost(_) => lost += 1,
                }
            }
        }
        let ids: Vec<u32> = got.iter().map(|f| f.frame_id).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "순서대로 나와야 한다");
        for f in &got {
            assert_eq!(f.data, sent[f.frame_id as usize], "{}번 프레임 내용", f.frame_id);
        }
        let s = asm.stats;
        println!(
            "받음 {} 잃음 {lost} 건너뜀 {} 복구 {} 요청 {} 재전송 받음 {}",
            got.len(),
            s.skipped,
            s.recovered,
            s.nacked,
            s.retx_got
        );
        assert_eq!(got.len() as u64 + lost + s.skipped, 300);
        assert!(lost <= 5, "잃은 프레임 {lost}");
        assert!(s.recovered > 0 && s.retx_got > 0);
    }
}
