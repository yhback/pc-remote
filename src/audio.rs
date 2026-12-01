#![allow(dead_code)]
//! 원격 PC 소리: 호스트에서 재생 중인 소리를 그대로 잡아(WASAPI 루프백) Opus로 압축하고,
//! 클라이언트에서 풀어 기본 출력 장치로 재생한다(WASAPI 공유 모드, 지터 버퍼).
//!
//! 약속(담당: 소리 작업):
//! - 형식: 48kHz 스테레오, 10ms(480샘플) 프레임 하나가 Opus 패킷 하나다.
//! - `AudioCapture::start()`는 자기 스레드를 띄우고, `try_recv()`로 (순번, Opus 패킷)을 꺼낸다.
//!   재생 중인 소리가 없을 때는 패킷을 만들지 않아도 된다(순번은 시간 기준이라 건너뛴 만큼 커진다).
//! - `AudioPlayer::start()`도 자기 스레드를 띄운다. `push(seq, packet)`는 막히지 않는다.
//!   순서가 바뀌거나 빠진 패킷은 지터 버퍼와 손실 은닉으로 처리한다. 쌓이는 지연은 80ms를 넘기지 않는다.
//! - 둘 다 `Drop`에서 스레드를 멈춘다.
//!
//! 더한 것:
//! - `AudioCapture::set_bitrate(bps)`: Opus 비트레이트(기본 128kbps, 16k~510k로 제한).
//! - `AudioCapture::stats()`, `AudioPlayer::stats()`: 지연, 버퍼 깊이, 은닉 수 같은 기록.
//! - `AudioPlayer::set_muted(bool)`: 음소거(받은 패킷은 계속 소비해서 지연이 쌓이지 않는다).
//! - `has_output_device()`: 기본 출력 장치가 있는지.
//!
//! 장치 형식이 48kHz 스테레오 float가 아니어도 된다. 잡을 때는 장치 형식(16/24/32비트 정수, 32비트 실수,
//! 아무 채널 수, 아무 표본율)을 48kHz 스테레오 f32로 바꾸고, 재생할 때는 먼저 Windows 자동 변환
//! (AUTOCONVERTPCM)을 쓰고 안 되면 직접 바꾼다. 기본 장치가 바뀌거나 사라지면 2초 뒤 다시 연다.

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use opus1::{Application, Bitrate, Channels, OpusDecoder, OpusEncoder, SampleRate};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::GUID;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const FRAME_SAMPLES: usize = 480;
/// Opus 기본 비트레이트(스테레오 합계).
pub const DEFAULT_BITRATE: u32 = 128_000;

/// 한 프레임(10ms)의 길이.
const FRAME_DURATION: Duration = Duration::from_millis(10);
/// 한 프레임의 f32 개수(스테레오 섞어 담기).
const FRAME_LEN: usize = FRAME_SAMPLES * CHANNELS;
/// 지터 버퍼 목표 깊이(프레임 수, 40ms).
const JITTER_TARGET_FRAMES: u32 = 4;
/// 지터 버퍼 최대 깊이(프레임 수, 80ms). 넘으면 오래된 것을 버려 목표 깊이로 줄인다.
const JITTER_MAX_FRAMES: u32 = 8;
/// 버퍼가 비었을 때 손실 은닉으로 이어 붙이는 최대 프레임 수. 그 뒤로는 조용히 쉰다.
const MAX_CONCEAL_EMPTY: u32 = 2;
/// 다음 패킷까지 빈 칸이 이보다 많으면 은닉하지 않고 건너뛴다(보내는 쪽이 소리 없음으로 쉰 경우).
const MAX_CONCEAL_GAP: u32 = 5;
/// 순번이 이만큼 넘게 뒤로 가면 보내는 쪽이 새로 시작한 것으로 보고 버퍼를 비운다.
const SEQ_RESET_BACKWARD: u32 = 3000;
/// 완전한 무음 프레임이 이만큼 이어진 뒤부터는 패킷을 만들지 않는다.
const SILENT_FRAMES_BEFORE_SKIP: u32 = 5;
/// 무음으로 보는 최대 진폭(약 -100dB).
const SILENCE_PEAK: f32 = 1.0e-5;
/// 루프백 데이터가 이만큼 끊기면 소리 구간이 끝난 것으로 본다.
const CAPTURE_GAP: Duration = Duration::from_millis(40);
/// 장치를 잃었을 때 다시 열기 전에 기다리는 시간.
const REOPEN_DELAY: Duration = Duration::from_secs(2);
/// 기본 장치가 바뀌었는지 보는 간격.
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// 잡은 패킷을 쌓아 두는 최대 수(아무도 꺼내지 않으면 넘치는 것은 버린다, 2초).
const CAPTURE_QUEUE: usize = 200;
/// 재생 장치에 미리 채워 두는 양(ms). 이벤트가 10ms마다 오므로 20~30ms면 끊기지 않는다.
const RENDER_FILL_MS: u32 = 25;
/// 스레드 스택 크기. Opus 상태가 커서 넉넉히 준다.
const THREAD_STACK: usize = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// 표본 형식과 변환(순수 함수, 장치 없이 시험한다)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleKind {
    I16,
    /// 3바이트로 꽉 채운 24비트 정수.
    I24,
    /// 32비트 정수(24비트 유효값을 32비트 그릇에 담은 경우도 위쪽 정렬이라 같이 다룬다).
    I32,
    F32,
}

impl SampleKind {
    fn bytes(self) -> usize {
        match self {
            SampleKind::I16 => 2,
            SampleKind::I24 => 3,
            SampleKind::I32 | SampleKind::F32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PcmFormat {
    rate: u32,
    channels: usize,
    kind: SampleKind,
    /// 한 프레임(모든 채널 한 번씩)의 바이트 수.
    block_align: usize,
}

impl PcmFormat {
    fn is_native(&self) -> bool {
        self.rate == SAMPLE_RATE && self.channels == CHANNELS && self.kind == SampleKind::F32 && self.block_align == 8
    }
    fn describe(&self) -> String {
        let kind = match self.kind {
            SampleKind::I16 => "16비트 정수",
            SampleKind::I24 => "24비트 정수",
            SampleKind::I32 => "32비트 정수",
            SampleKind::F32 => "32비트 실수",
        };
        format!("{} Hz, {}채널, {}", self.rate, self.channels, kind)
    }
}

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

fn format_from_parts(rate: u32, channels: u16, bits: u16, float: bool, block_align: u16) -> Result<PcmFormat> {
    let kind = match (float, bits) {
        (true, 32) => SampleKind::F32,
        (false, 16) => SampleKind::I16,
        (false, 24) => SampleKind::I24,
        (false, 32) => SampleKind::I32,
        _ => bail!("지원하지 않는 소리 형식입니다({bits}비트, 실수 여부 {float})"),
    };
    if rate == 0 || channels == 0 {
        bail!("소리 형식이 이상합니다(표본율 {rate}, 채널 {channels})");
    }
    let need = channels as usize * kind.bytes();
    if (block_align as usize) < need {
        bail!("소리 형식의 프레임 크기가 이상합니다({block_align} < {need})");
    }
    Ok(PcmFormat { rate, channels: channels as usize, kind, block_align: block_align as usize })
}

/// WAVEFORMATEX(또는 WAVEFORMATEXTENSIBLE)를 읽는다.
unsafe fn parse_wave_format(p: *const WAVEFORMATEX) -> Result<PcmFormat> {
    if p.is_null() {
        bail!("소리 형식을 받지 못했습니다");
    }
    let wf = unsafe { std::ptr::read_unaligned(p) };
    let (tag, cb) = (wf.wFormatTag, wf.cbSize);
    let float = match tag {
        WAVE_FORMAT_PCM => false,
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_EXTENSIBLE if cb >= 22 => {
            let ext = unsafe { std::ptr::read_unaligned(p as *const WAVEFORMATEXTENSIBLE) };
            let sub = ext.SubFormat;
            if sub == SUBTYPE_IEEE_FLOAT {
                true
            } else if sub == SUBTYPE_PCM {
                false
            } else {
                bail!("지원하지 않는 소리 하위 형식입니다({sub:?})");
            }
        }
        _ => bail!("지원하지 않는 소리 형식 태그입니다({tag:#x})"),
    };
    format_from_parts(wf.nSamplesPerSec, wf.nChannels, wf.wBitsPerSample, float, wf.nBlockAlign)
}

/// 48kHz 스테레오 f32 형식(WAVEFORMATEXTENSIBLE).
fn native_wave_format() -> WAVEFORMATEXTENSIBLE {
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
        dwChannelMask: 3, // 왼쪽 앞 + 오른쪽 앞
        SubFormat: SUBTYPE_IEEE_FLOAT,
    }
}

#[inline]
fn read_sample(b: &[u8], kind: SampleKind) -> f32 {
    match kind {
        SampleKind::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0,
        SampleKind::I24 => i32::from_le_bytes([0, b[0], b[1], b[2]]) as f32 / 2_147_483_648.0,
        SampleKind::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        SampleKind::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
    }
}

#[inline]
fn write_sample(v: f32, kind: SampleKind, out: &mut [u8]) {
    let v = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
    match kind {
        SampleKind::I16 => out[..2].copy_from_slice(&((v * 32_767.0).round() as i16).to_le_bytes()),
        SampleKind::I24 => {
            let b = ((v * 8_388_607.0).round() as i32).to_le_bytes();
            out[..3].copy_from_slice(&b[..3]);
        }
        SampleKind::I32 => out[..4].copy_from_slice(&((v as f64 * 2_147_483_647.0).round() as i32).to_le_bytes()),
        SampleKind::F32 => out[..4].copy_from_slice(&v.to_le_bytes()),
    }
}

/// 장치 형식의 바이트 `frames`개 프레임을 스테레오 f32(표본율은 그대로)로 바꿔 `out` 끝에 붙인다.
/// 모노는 양쪽에 같이 넣는다. 3채널 이상은 Windows 기본 순서(앞왼, 앞오, 가운데, 저음, 뒤/옆...)로 보고
/// 가운데와 뒤/옆 채널을 0.707배로 섞는다(저음 채널은 뺀다).
fn device_to_stereo(data: &[u8], frames: usize, fmt: &PcmFormat, out: &mut Vec<f32>) {
    let bs = fmt.kind.bytes();
    let frames = frames.min(data.len() / fmt.block_align);
    out.reserve(frames * 2);
    for f in 0..frames {
        let fr = &data[f * fmt.block_align..(f + 1) * fmt.block_align];
        let ch = |c: usize| read_sample(&fr[c * bs..], fmt.kind);
        let (l, r) = match fmt.channels {
            1 => {
                let m = ch(0);
                (m, m)
            }
            2 => (ch(0), ch(1)),
            n => {
                const K: f32 = std::f32::consts::FRAC_1_SQRT_2;
                let c = ch(2) * K;
                let (mut l, mut r) = (ch(0) + c, ch(1) + c);
                // 5.1(앞2, 가운데, 저음, 뒤2)과 7.1(뒤2, 옆2)
                let mut i = 4;
                while i + 1 < n {
                    l += ch(i) * K;
                    r += ch(i + 1) * K;
                    i += 2;
                }
                (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0))
            }
        };
        out.push(l);
        out.push(r);
    }
}

/// 스테레오 f32 프레임들을 장치 형식 바이트로 쓴다. 모노는 두 채널 평균, 3채널 이상은 앞 두 채널에 넣고
/// 나머지는 0으로 둔다. `out`은 `frames * block_align` 바이트 이상이어야 한다.
fn stereo_to_device(stereo: &[f32], fmt: &PcmFormat, out: &mut [u8]) {
    let bs = fmt.kind.bytes();
    let frames = (stereo.len() / 2).min(out.len() / fmt.block_align);
    for f in 0..frames {
        let (l, r) = (stereo[f * 2], stereo[f * 2 + 1]);
        let fr = &mut out[f * fmt.block_align..(f + 1) * fmt.block_align];
        // 0바이트는 정수 0이고 f32 0.0이기도 하므로 나머지 채널은 조용하다.
        fr.fill(0);
        if fmt.channels == 1 {
            write_sample((l + r) * 0.5, fmt.kind, fr);
        } else {
            write_sample(l, fmt.kind, &mut fr[..bs]);
            write_sample(r, fmt.kind, &mut fr[bs..2 * bs]);
        }
    }
}

/// 스테레오 선형 보간 표본율 변환기. 조각 단위로 넣어도 이어지게 앞 조각의 마지막 프레임을 기억한다.
struct Resampler {
    in_rate: u32,
    out_rate: u32,
    step: f64,
    /// 다음 출력 위치(입력 프레임 단위). 0은 앞 조각의 마지막 프레임, 1은 이번 조각의 첫 프레임.
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Resampler { in_rate, out_rate, step: in_rate as f64 / out_rate as f64, pos: 1.0, prev: [0.0; 2] }
    }
    fn reset(&mut self) {
        self.pos = 1.0;
        self.prev = [0.0; 2];
    }
    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.in_rate == self.out_rate {
            out.extend_from_slice(input);
            return;
        }
        let n = input.len() / 2;
        if n == 0 {
            return;
        }
        let prev = self.prev;
        let get =
            |i: usize| -> (f32, f32) { if i == 0 { (prev[0], prev[1]) } else { (input[(i - 1) * 2], input[(i - 1) * 2 + 1]) } };
        out.reserve(((n as f64) / self.step) as usize + 2);
        while self.pos < n as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            let (a, b) = (get(i), get(i + 1));
            out.push(a.0 + (b.0 - a.0) * t);
            out.push(a.1 + (b.1 - a.1) * t);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = [input[(n - 1) * 2], input[(n - 1) * 2 + 1]];
    }
}

// ---------------------------------------------------------------------------
// 지터 버퍼(순수 논리, 가짜 패킷으로 시험한다)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum JitterOut {
    /// 이 순번의 패킷을 풀어 재생한다.
    Packet(u32, Vec<u8>),
    /// 이 순번은 오지 않았다. 손실 은닉으로 채운다.
    Conceal(u32),
    /// 재생할 것이 없다(조용히 쉰다).
    Idle,
}

#[derive(Clone, Copy, Debug, Default)]
struct JitterCounters {
    played: u64,
    concealed: u64,
    late: u64,
    duplicate: u64,
    overflow_dropped: u64,
    skipped_gap: u64,
    underruns: u64,
    resets: u64,
    /// push부터 꺼낼 때까지 기다린 시간 합(마이크로초)과 개수.
    wait_us_sum: u64,
    wait_count: u64,
    wait_us_max: u64,
}

struct JitterBuffer {
    packets: BTreeMap<u32, (Vec<u8>, Instant)>,
    /// 재생 중이면 다음에 내보낼 순번. None이면 쉬는 중(목표 깊이가 찰 때까지 기다린다).
    next_seq: Option<u32>,
    /// 마지막으로 내보낸(재생 또는 은닉) 순번. 이보다 작은 순번은 늦게 온 것이라 버린다.
    last_seq: Option<u32>,
    empty_conceals: u32,
    c: JitterCounters,
}

impl JitterBuffer {
    fn new() -> Self {
        JitterBuffer { packets: BTreeMap::new(), next_seq: None, last_seq: None, empty_conceals: 0, c: JitterCounters::default() }
    }

    /// 모두 비운다(장치를 다시 열 때 등). 늦은 패킷을 가려내는 기준(last_seq)은 남긴다.
    fn clear(&mut self) {
        if let Some((&max, _)) = self.packets.last_key_value() {
            self.last_seq = Some(self.last_seq.map_or(max, |l| l.max(max)));
        }
        self.packets.clear();
        self.next_seq = None;
        self.empty_conceals = 0;
    }

    /// 쌓여 있는 패킷 수.
    fn len(&self) -> usize {
        self.packets.len()
    }

    /// 지금 버퍼가 품고 있는 재생 시간(프레임 수). 재생 중이면 다음 순번부터 센다.
    /// 짧은 빈 칸(은닉할 칸)은 시간으로 세고, 긴 빈 칸(보내는 쪽이 쉰 구간, 건너뛴다)은 세지 않는다.
    fn depth_frames(&self) -> u32 {
        let Some((&first, _)) = self.packets.first_key_value() else { return 0 };
        self.depth_from(self.next_seq.unwrap_or(first))
    }

    fn depth_from(&self, start: u32) -> u32 {
        let mut prev = start.wrapping_sub(1);
        let mut total = 0u32;
        for &k in self.packets.keys() {
            if k < start {
                continue;
            }
            let d = k.wrapping_sub(prev);
            total += if d - 1 > MAX_CONCEAL_GAP { 1 } else { d };
            prev = k;
        }
        total
    }

    fn push(&mut self, seq: u32, data: &[u8], now: Instant) {
        if let Some(last) = self.last_seq
            && seq <= last
        {
            if last - seq > SEQ_RESET_BACKWARD {
                // 보내는 쪽이 다시 시작했다.
                self.packets.clear();
                self.next_seq = None;
                self.last_seq = None;
                self.empty_conceals = 0;
                self.c.resets += 1;
            } else {
                self.c.late += 1;
                return;
            }
        }
        if self.packets.contains_key(&seq) {
            self.c.duplicate += 1;
            return;
        }
        self.packets.insert(seq, (data.to_vec(), now));
        self.trim();
    }

    /// 최대 깊이를 넘으면 오래된 것을 버려 목표 깊이로 줄인다.
    fn trim(&mut self) {
        if self.depth_frames() <= JITTER_MAX_FRAMES {
            return;
        }
        let mut start = self.next_seq.unwrap_or_else(|| *self.packets.first_key_value().unwrap().0);
        while self.packets.len() > 1 && self.depth_from(start) > JITTER_TARGET_FRAMES {
            start = start.wrapping_add(1);
            while let Some((&k, _)) = self.packets.first_key_value()
                && k < start
            {
                self.packets.remove(&k);
                self.c.overflow_dropped += 1;
            }
        }
        if self.next_seq.is_some() {
            self.next_seq = Some(start);
        }
        self.last_seq = Some(start.wrapping_sub(1));
    }

    fn take(&mut self, seq: u32, now: Instant) -> JitterOut {
        let (data, arrived) = self.packets.remove(&seq).unwrap();
        let wait = now.saturating_duration_since(arrived).as_micros() as u64;
        self.c.wait_us_sum += wait;
        self.c.wait_count += 1;
        self.c.wait_us_max = self.c.wait_us_max.max(wait);
        self.c.played += 1;
        self.next_seq = Some(seq.wrapping_add(1));
        self.last_seq = Some(seq);
        self.empty_conceals = 0;
        JitterOut::Packet(seq, data)
    }

    /// 재생할 다음 10ms 프레임을 꺼낸다. 재생 장치가 10ms마다 한 번 부른다.
    fn pop(&mut self, now: Instant) -> JitterOut {
        if self.next_seq.is_none() {
            let Some((&min, &(_, arrived))) = self.packets.first_key_value() else { return JitterOut::Idle };
            let waited = now.saturating_duration_since(arrived);
            if self.depth_frames() < JITTER_TARGET_FRAMES && waited < FRAME_DURATION * JITTER_TARGET_FRAMES {
                return JitterOut::Idle;
            }
            self.next_seq = Some(min);
            self.empty_conceals = 0;
        }
        let n = self.next_seq.unwrap();
        if self.packets.contains_key(&n) {
            return self.take(n, now);
        }
        match self.packets.first_key_value() {
            None => {
                if self.empty_conceals < MAX_CONCEAL_EMPTY {
                    self.empty_conceals += 1;
                    self.c.concealed += 1;
                    self.next_seq = Some(n.wrapping_add(1));
                    self.last_seq = Some(n);
                    JitterOut::Conceal(n)
                } else {
                    // 오래 안 온다: 소리가 끝났거나 많이 늦는다. 쉬면서 다시 목표 깊이를 기다린다.
                    self.c.underruns += 1;
                    self.next_seq = None;
                    JitterOut::Idle
                }
            }
            Some((&min, _)) => {
                let gap = min.wrapping_sub(n);
                if gap <= MAX_CONCEAL_GAP {
                    self.c.concealed += 1;
                    self.next_seq = Some(n.wrapping_add(1));
                    self.last_seq = Some(n);
                    JitterOut::Conceal(n)
                } else {
                    self.c.skipped_gap += gap as u64;
                    self.take(min, now)
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 잡은 소리 -> Opus 패킷(장치와 분리, 시험 가능)
// ---------------------------------------------------------------------------

fn new_encoder(bitrate: u32) -> Result<Box<OpusEncoder>> {
    let mut enc = Box::new(
        OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::RestrictedLowDelay)
            .map_err(|e| anyhow!("Opus 압축기를 만들지 못했습니다: {e}"))?,
    );
    enc.set_bitrate(Bitrate::BitsPerSecond(NonZeroU32::new(clamp_bitrate(bitrate)).unwrap()));
    enc.set_vbr(true);
    Ok(enc)
}

fn new_decoder() -> Result<Box<OpusDecoder>> {
    Ok(Box::new(
        OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).map_err(|e| anyhow!("Opus 풀개를 만들지 못했습니다: {e}"))?,
    ))
}

fn clamp_bitrate(bps: u32) -> u32 {
    bps.clamp(16_000, 510_000)
}

#[derive(Clone, Copy, Debug, Default)]
struct EncodeCounters {
    packets: u64,
    skipped_silent: u64,
    gaps: u64,
    errors: u64,
    bytes: u64,
    /// 프레임의 첫 표본을 받은 때부터 패킷이 나올 때까지(마이크로초).
    latency_us_sum: u64,
    latency_us_max: u64,
    encode_us_sum: u64,
}

/// 장치 표본율의 스테레오 f32를 받아 48kHz로 바꾸고 10ms마다 Opus 패킷을 만든다.
/// 순번은 시간 기준이다: 이어지는 동안은 프레임마다 1씩, 데이터가 끊기면 끊긴 시간만큼 건너뛴다.
struct CaptureEncoder {
    enc: Box<OpusEncoder>,
    bitrate: u32,
    resampler: Resampler,
    pending: Vec<f32>,
    pending_since: Option<Instant>,
    start: Instant,
    next_seq: u32,
    last_data: Option<Instant>,
    silent_run: u32,
    scratch: Vec<f32>,
    out_buf: Vec<u8>,
    c: EncodeCounters,
}

impl CaptureEncoder {
    fn new(bitrate: u32, start: Instant) -> Result<Self> {
        Ok(CaptureEncoder {
            enc: new_encoder(bitrate)?,
            bitrate: clamp_bitrate(bitrate),
            resampler: Resampler::new(SAMPLE_RATE, SAMPLE_RATE),
            pending: Vec::with_capacity(FRAME_LEN * 4),
            pending_since: None,
            start,
            next_seq: 0,
            last_data: None,
            silent_run: 0,
            scratch: Vec::new(),
            out_buf: vec![0u8; 1500],
            c: EncodeCounters::default(),
        })
    }

    fn set_bitrate(&mut self, bps: u32) {
        let bps = clamp_bitrate(bps);
        if bps != self.bitrate {
            self.bitrate = bps;
            self.enc.set_bitrate(Bitrate::BitsPerSecond(NonZeroU32::new(bps).unwrap()));
        }
    }

    fn time_seq(&self, now: Instant) -> u32 {
        (now.saturating_duration_since(self.start).as_millis() / 10) as u32
    }

    /// 장치 표본율 `rate`의 스테레오 f32 조각을 넣는다. 만들어진 패킷은 `out`에 붙는다.
    fn feed(&mut self, stereo: &[f32], rate: u32, now: Instant, out: &mut Vec<(u32, Vec<u8>)>) {
        if self.resampler.in_rate != rate {
            self.flush(now, out);
            self.resampler = Resampler::new(rate, SAMPLE_RATE);
        }
        if let Some(last) = self.last_data
            && now.saturating_duration_since(last) > CAPTURE_GAP
        {
            // 소리가 한동안 없다가 다시 온다: 남은 조각을 내보내고 순번을 지금 시각으로 맞춘다.
            self.flush(now, out);
            self.resampler.reset();
            self.c.gaps += 1;
            let t = self.time_seq(now);
            if t > self.next_seq {
                self.next_seq = t;
            }
        }
        self.last_data = Some(now);
        if self.pending.is_empty() {
            self.pending_since = Some(now);
        }
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        self.resampler.process(stereo, &mut scratch);
        self.pending.extend_from_slice(&scratch);
        self.scratch = scratch;
        while self.pending.len() >= FRAME_LEN {
            let frame: Vec<f32> = self.pending.drain(..FRAME_LEN).collect();
            self.encode_frame(&frame, now, out);
            self.pending_since = if self.pending.is_empty() { None } else { Some(now) };
        }
    }

    /// 데이터가 한동안 안 오면 부른다. 남은 조각을 0으로 채워 내보낸다.
    fn idle(&mut self, now: Instant, out: &mut Vec<(u32, Vec<u8>)>) {
        if let Some(last) = self.last_data
            && now.saturating_duration_since(last) > CAPTURE_GAP
            && !self.pending.is_empty()
        {
            self.flush(now, out);
        }
    }

    fn flush(&mut self, now: Instant, out: &mut Vec<(u32, Vec<u8>)>) {
        if self.pending.is_empty() {
            return;
        }
        let mut frame = std::mem::take(&mut self.pending);
        frame.resize(FRAME_LEN, 0.0);
        self.encode_frame(&frame, now, out);
        self.pending_since = None;
    }

    fn encode_frame(&mut self, frame: &[f32], now: Instant, out: &mut Vec<(u32, Vec<u8>)>) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        let peak = frame.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        if peak <= SILENCE_PEAK {
            self.silent_run = self.silent_run.saturating_add(1);
        } else {
            self.silent_run = 0;
        }
        if self.silent_run > SILENT_FRAMES_BEFORE_SKIP {
            self.c.skipped_silent += 1;
            return;
        }
        let t0 = Instant::now();
        match self.enc.encode(frame, FRAME_SAMPLES, &mut self.out_buf) {
            Ok(n) => {
                let done = Instant::now();
                self.c.encode_us_sum += done.duration_since(t0).as_micros() as u64;
                let since = self.pending_since.unwrap_or(now);
                let lat = done.saturating_duration_since(since).as_micros() as u64;
                self.c.latency_us_sum += lat;
                self.c.latency_us_max = self.c.latency_us_max.max(lat);
                self.c.packets += 1;
                self.c.bytes += n as u64;
                out.push((seq, self.out_buf[..n].to_vec()));
            }
            Err(_) => self.c.errors += 1,
        }
    }
}

// ---------------------------------------------------------------------------
// WASAPI 공통
// ---------------------------------------------------------------------------

/// 이 스레드의 COM을 다중 스레드 방식으로 연다. 성공했을 때만 Drop에서 닫는다.
struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        ComGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn default_render_device() -> Result<IMMDevice> {
    unsafe {
        let en: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).context("소리 장치 목록을 열지 못했습니다")?;
        en.GetDefaultAudioEndpoint(eRender, eConsole).context("기본 출력 장치가 없습니다")
    }
}

fn device_id(dev: &IMMDevice) -> String {
    unsafe {
        match dev.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

fn default_device_id() -> Option<String> {
    default_render_device().ok().map(|d| device_id(&d))
}

/// 장치 오류를 알아보기 쉬운 말로.
fn describe_error(e: &anyhow::Error) -> String {
    if let Some(w) = e.downcast_ref::<windows::core::Error>()
        && w.code() == AUDCLNT_E_DEVICE_INVALIDATED
    {
        return format!("장치가 사라졌거나 바뀌었습니다({e:#})");
    }
    format!("{e:#}")
}

/// 기다리는 동안 멈춤 신호를 확인한다. 멈춰야 하면 true.
fn sleep_or_stop(stop: &AtomicBool, total: Duration) -> bool {
    let end = Instant::now() + total;
    while Instant::now() < end {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.load(Ordering::Relaxed)
}

struct CaptureDevice {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    fmt: PcmFormat,
    id: String,
}

impl CaptureDevice {
    /// 기본 출력 장치를 공유 모드 루프백으로 연다.
    fn open() -> Result<Self> {
        unsafe {
            let dev = default_render_device()?;
            let id = device_id(&dev);
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).context("소리 장치를 활성화하지 못했습니다")?;
            let mix = client.GetMixFormat().context("장치 소리 형식을 읽지 못했습니다")?;
            let fmt = parse_wave_format(mix);
            let init = match &fmt {
                Ok(_) => client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 1_000_000, 0, mix, None),
                Err(_) => Ok(()),
            };
            CoTaskMemFree(Some(mix as *const _));
            let fmt = fmt?;
            init.context("루프백 잡기를 준비하지 못했습니다")?;
            let capture: IAudioCaptureClient = client.GetService().context("잡기 서비스를 얻지 못했습니다")?;
            client.Start().context("루프백 잡기를 시작하지 못했습니다")?;
            Ok(CaptureDevice { client, capture, fmt, id })
        }
    }
}

impl Drop for CaptureDevice {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

struct RenderDevice {
    client: IAudioClient,
    render: IAudioRenderClient,
    /// 우리가 쓰는 바이트 형식(자동 변환이 되면 48k 스테레오 f32).
    fmt: PcmFormat,
    /// 장치 자체의 형식(설명용).
    mix_desc: String,
    auto_convert: bool,
    buffer_frames: u32,
    period_frames: u32,
    event: HANDLE,
    id: String,
}

impl RenderDevice {
    /// 기본 출력 장치를 공유 모드 이벤트 방식으로 연다.
    fn open() -> Result<Self> {
        unsafe {
            let dev = default_render_device()?;
            let id = device_id(&dev);
            let mut client: IAudioClient = dev.Activate(CLSCTX_ALL, None).context("소리 장치를 활성화하지 못했습니다")?;
            let mix = client.GetMixFormat().context("장치 소리 형식을 읽지 못했습니다")?;
            let mix_fmt = parse_wave_format(mix);
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
            let buffer_hns = 400_000i64; // 40ms
            let native = native_wave_format();
            let native_ptr = &native as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX;
            let mut result: Result<(PcmFormat, bool)> = Err(anyhow!("소리 재생을 시작하지 못했습니다"));
            if let Ok(f) = &mix_fmt
                && f.is_native()
            {
                result = client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer_hns, 0, mix, None)
                    .map(|_| (*f, false))
                    .map_err(Into::into);
            }
            if result.is_err() {
                // 장치 형식이 48k 스테레오 f32가 아니면 Windows 자동 변환을 먼저 써 본다.
                let auto = flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                let fresh: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
                match fresh.Initialize(AUDCLNT_SHAREMODE_SHARED, auto, buffer_hns, 0, native_ptr, None) {
                    Ok(()) => {
                        client = fresh;
                        result = parse_wave_format(native_ptr).map(|f| (f, true));
                    }
                    Err(e) => {
                        // 자동 변환이 안 되면 장치 형식 그대로 열고 직접 바꾼다.
                        result = match &mix_fmt {
                            Ok(f) => {
                                let fresh: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
                                let r = fresh.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer_hns, 0, mix, None);
                                client = fresh;
                                r.map(|_| (*f, false)).map_err(|e2| anyhow!("소리 재생을 시작하지 못했습니다: {e} / {e2}"))
                            }
                            Err(e2) => Err(anyhow!("소리 재생을 시작하지 못했습니다: {e} / {e2:#}")),
                        };
                    }
                }
            }
            CoTaskMemFree(Some(mix as *const _));
            let (fmt, auto_convert) = result?;
            let mix_desc = mix_fmt.map(|f| f.describe()).unwrap_or_else(|e| format!("{e:#}"));
            let event = CreateEventW(None, false, false, None).context("재생 이벤트를 만들지 못했습니다")?;
            let dev_out = (|| -> Result<(IAudioRenderClient, u32, u32)> {
                client.SetEventHandle(event)?;
                let render: IAudioRenderClient = client.GetService()?;
                let buffer_frames = client.GetBufferSize()?;
                let mut period = 100_000i64;
                let _ = client.GetDevicePeriod(Some(&mut period), None);
                let period_frames = ((period as u64 * fmt.rate as u64) / 10_000_000) as u32;
                Ok((render, buffer_frames, period_frames.max(1)))
            })();
            let (render, buffer_frames, period_frames) = match dev_out {
                Ok(v) => v,
                Err(e) => {
                    let _ = CloseHandle(event);
                    return Err(e.context("재생 버퍼를 준비하지 못했습니다"));
                }
            };
            Ok(RenderDevice { client, render, fmt, mix_desc, auto_convert, buffer_frames, period_frames, event, id })
        }
    }

    /// 장치 버퍼에 채워 둘 목표 프레임 수.
    fn fill_target(&self) -> u32 {
        let ms = self.fmt.rate * RENDER_FILL_MS / 1000;
        ms.max(self.period_frames * 2).min(self.buffer_frames)
    }

    /// 무음을 `frames`만큼 쓴다.
    fn write_silence(&self, frames: u32) -> Result<()> {
        if frames == 0 {
            return Ok(());
        }
        unsafe {
            self.render.GetBuffer(frames)?;
            self.render.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
        }
        Ok(())
    }

    /// 스테레오 f32(장치 표본율)를 `frames`만큼 쓴다.
    fn write(&self, stereo: &[f32], frames: u32) -> Result<()> {
        if frames == 0 {
            return Ok(());
        }
        unsafe {
            let p = self.render.GetBuffer(frames)?;
            let len = frames as usize * self.fmt.block_align;
            let buf = std::slice::from_raw_parts_mut(p, len);
            if self.fmt.is_native() {
                let n = (frames as usize * 2).min(stereo.len());
                for (i, v) in stereo[..n].iter().enumerate() {
                    buf[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                buf[n * 4..].fill(0);
            } else {
                buf.fill(0);
                stereo_to_device(stereo, &self.fmt, buf);
            }
            self.render.ReleaseBuffer(frames, 0)?;
        }
        Ok(())
    }
}

impl Drop for RenderDevice {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

/// 이 PC에 기본 출력 장치가 있는지 본다(호출한 스레드의 COM 상태를 건드리지 않게 따로 스레드에서).
pub fn has_output_device() -> bool {
    std::thread::spawn(|| {
        let _com = ComGuard::init();
        default_render_device().is_ok()
    })
    .join()
    .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 잡기(호스트)
// ---------------------------------------------------------------------------

/// 소리 잡기 기록.
#[derive(Clone, Debug, Default)]
pub struct CaptureStats {
    /// 만든 패킷 수.
    pub packets: u64,
    /// 무음이라 만들지 않은 프레임 수.
    pub skipped_silent: u64,
    /// 소리가 끊겼다가 다시 온 횟수.
    pub gaps: u64,
    /// 아무도 꺼내지 않아 버린 패킷 수.
    pub dropped_full: u64,
    pub bytes: u64,
    /// 프레임 첫 표본을 받은 때부터 패킷이 나올 때까지 평균/최대(ms). 장치 안쪽 지연은 빠져 있다.
    pub avg_latency_ms: f32,
    pub max_latency_ms: f32,
    /// 패킷 하나 압축에 든 평균 시간(마이크로초).
    pub avg_encode_us: f32,
    pub device_ok: bool,
    pub device_format: String,
    pub reopen_count: u32,
    pub last_error: String,
}

struct CaptureShared {
    stop: AtomicBool,
    bitrate: AtomicU32,
    stats: Mutex<CaptureStats>,
}

pub struct AudioCapture {
    rx: Receiver<(u32, Vec<u8>)>,
    shared: Arc<CaptureShared>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// 기본 출력 장치의 소리를 루프백으로 잡기 시작한다. 장치가 없으면 오류를 돌려준다.
    pub fn start() -> Result<Self> {
        let shared = Arc::new(CaptureShared {
            stop: AtomicBool::new(false),
            bitrate: AtomicU32::new(DEFAULT_BITRATE),
            stats: Mutex::new(CaptureStats::default()),
        });
        let (tx, rx) = sync_channel(CAPTURE_QUEUE);
        let (ready_tx, ready_rx) = sync_channel::<Result<()>>(1);
        let sh = shared.clone();
        let thread = std::thread::Builder::new()
            .name("소리 잡기".into())
            .stack_size(THREAD_STACK)
            .spawn(move || capture_thread(sh, tx, ready_tx))
            .context("소리 잡기 스레드를 만들지 못했습니다")?;
        let mut me = AudioCapture { rx, shared, thread: Some(thread) };
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(me),
            Ok(Err(e)) => {
                me.stop();
                Err(e.context("소리 잡기를 시작하지 못했습니다"))
            }
            Err(_) => {
                me.stop();
                bail!("소리 잡기를 시작하지 못했습니다(장치가 응답하지 않습니다)")
            }
        }
    }

    /// 만들어진 (순번, Opus 패킷)을 하나 꺼낸다. 없으면 None.
    pub fn try_recv(&mut self) -> Option<(u32, Vec<u8>)> {
        self.rx.try_recv().ok()
    }

    /// Opus 비트레이트(스테레오 합계, 초당 비트)를 바꾼다. 16k~510k로 제한한다.
    pub fn set_bitrate(&self, bps: u32) {
        self.shared.bitrate.store(clamp_bitrate(bps), Ordering::Relaxed);
    }

    pub fn stats(&self) -> CaptureStats {
        self.shared.stats.lock().unwrap().clone()
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn capture_thread(shared: Arc<CaptureShared>, tx: SyncSender<(u32, Vec<u8>)>, ready: SyncSender<Result<()>>) {
    let _com = ComGuard::init();
    let mut ready = Some(ready);
    let mut enc = match CaptureEncoder::new(shared.bitrate.load(Ordering::Relaxed), Instant::now()) {
        Ok(e) => e,
        Err(e) => {
            let _ = ready.take().unwrap().send(Err(e));
            return;
        }
    };
    let mut reopen = 0u32;
    while !shared.stop.load(Ordering::Relaxed) {
        match CaptureDevice::open() {
            Ok(dev) => {
                {
                    let mut s = shared.stats.lock().unwrap();
                    s.device_ok = true;
                    s.device_format = dev.fmt.describe();
                    s.reopen_count = reopen;
                }
                if let Some(r) = ready.take() {
                    let _ = r.send(Ok(()));
                }
                let r = run_capture(&dev, &shared, &tx, &mut enc);
                drop(dev);
                match r {
                    Ok(()) => break,
                    Err(e) => {
                        let mut s = shared.stats.lock().unwrap();
                        s.device_ok = false;
                        s.last_error = describe_error(&e);
                    }
                }
            }
            Err(e) => {
                if let Some(r) = ready.take() {
                    let _ = r.send(Err(e));
                    return;
                }
                let mut s = shared.stats.lock().unwrap();
                s.device_ok = false;
                s.last_error = describe_error(&e);
            }
        }
        reopen += 1;
        if sleep_or_stop(&shared.stop, REOPEN_DELAY) {
            break;
        }
    }
}

fn run_capture(
    dev: &CaptureDevice,
    shared: &CaptureShared,
    tx: &SyncSender<(u32, Vec<u8>)>,
    enc: &mut CaptureEncoder,
) -> Result<()> {
    let mut stereo = Vec::with_capacity(FRAME_LEN * 4);
    let mut out = Vec::new();
    let mut last_check = Instant::now();
    let mut dropped = 0u64;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(3));
        let now = Instant::now();
        if now.duration_since(last_check) >= DEVICE_CHECK_INTERVAL {
            last_check = now;
            if default_device_id().is_some_and(|id| id != dev.id) {
                bail!("기본 출력 장치가 바뀌었습니다");
            }
        }
        enc.set_bitrate(shared.bitrate.load(Ordering::Relaxed));
        unsafe {
            loop {
                let next = dev.capture.GetNextPacketSize()?;
                if next == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                dev.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                if frames == 0 {
                    break;
                }
                let got = Instant::now();
                stereo.clear();
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    stereo.resize(frames as usize * 2, 0.0);
                } else {
                    let bytes = std::slice::from_raw_parts(data, frames as usize * dev.fmt.block_align);
                    device_to_stereo(bytes, frames as usize, &dev.fmt, &mut stereo);
                }
                dev.capture.ReleaseBuffer(frames)?;
                enc.feed(&stereo, dev.fmt.rate, got, &mut out);
            }
        }
        enc.idle(Instant::now(), &mut out);
        for p in out.drain(..) {
            if let Err(TrySendError::Full(_)) = tx.try_send(p) {
                dropped += 1;
            }
        }
        let c = enc.c;
        let mut s = shared.stats.lock().unwrap();
        s.packets = c.packets;
        s.skipped_silent = c.skipped_silent;
        s.gaps = c.gaps;
        s.bytes = c.bytes;
        s.dropped_full = dropped;
        if c.packets > 0 {
            s.avg_latency_ms = c.latency_us_sum as f32 / c.packets as f32 / 1000.0;
            s.avg_encode_us = c.encode_us_sum as f32 / c.packets as f32;
        }
        s.max_latency_ms = c.latency_us_max as f32 / 1000.0;
    }
}

// ---------------------------------------------------------------------------
// 재생(클라이언트)
// ---------------------------------------------------------------------------

/// 소리 재생 기록.
#[derive(Clone, Debug, Default)]
pub struct PlayerStats {
    /// 풀어서 재생한 패킷 수.
    pub played: u64,
    /// 손실 은닉으로 채운 프레임 수.
    pub concealed: u64,
    /// 늦게 와서 버린 패킷 수.
    pub late: u64,
    pub duplicate: u64,
    /// 지연이 80ms를 넘어 버린 프레임 수.
    pub overflow_dropped: u64,
    /// 오래 안 와서 쉬게 된 횟수.
    pub underruns: u64,
    pub decode_errors: u64,
    /// 지금 지터 버퍼에 있는 패킷 수와 품은 시간(ms).
    pub buffered_packets: usize,
    pub buffered_ms: u32,
    /// push부터 풀기 시작할 때까지 평균/최대(ms).
    pub avg_wait_ms: f32,
    pub max_wait_ms: f32,
    /// 마지막으로 쓸 때 장치 버퍼에 들어 있던 양(ms). 실제로 귀에 닿기까지 더해지는 지연이다.
    pub device_buffer_ms: f32,
    pub device_ok: bool,
    pub device_format: String,
    pub auto_convert: bool,
    pub reopen_count: u32,
    pub last_error: String,
}

struct PlayerShared {
    stop: AtomicBool,
    muted: AtomicBool,
    jitter: Mutex<JitterBuffer>,
    stats: Mutex<PlayerStats>,
}

pub struct AudioPlayer {
    shared: Arc<PlayerShared>,
    thread: Option<JoinHandle<()>>,
}

impl AudioPlayer {
    /// 기본 출력 장치로 재생을 시작한다. 장치가 없으면 오류를 돌려준다.
    pub fn start() -> Result<Self> {
        let shared = Arc::new(PlayerShared {
            stop: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            jitter: Mutex::new(JitterBuffer::new()),
            stats: Mutex::new(PlayerStats::default()),
        });
        let (ready_tx, ready_rx) = sync_channel::<Result<()>>(1);
        let sh = shared.clone();
        let thread = std::thread::Builder::new()
            .name("소리 재생".into())
            .stack_size(THREAD_STACK)
            .spawn(move || render_thread(sh, ready_tx))
            .context("소리 재생 스레드를 만들지 못했습니다")?;
        let mut me = AudioPlayer { shared, thread: Some(thread) };
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(me),
            Ok(Err(e)) => {
                me.stop();
                Err(e.context("소리 재생을 시작하지 못했습니다"))
            }
            Err(_) => {
                me.stop();
                bail!("소리 재생을 시작하지 못했습니다(장치가 응답하지 않습니다)")
            }
        }
    }

    /// 받은 패킷을 넣는다. 막히지 않는다.
    pub fn push(&mut self, seq: u32, packet: &[u8]) {
        self.shared.jitter.lock().unwrap().push(seq, packet, Instant::now());
    }

    /// 음소거. 켜도 받은 패킷은 계속 소비해서 지연이 쌓이지 않는다.
    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> PlayerStats {
        let mut s = self.shared.stats.lock().unwrap().clone();
        let j = self.shared.jitter.lock().unwrap();
        let c = j.c;
        s.played = c.played;
        s.concealed = c.concealed;
        s.late = c.late;
        s.duplicate = c.duplicate;
        s.overflow_dropped = c.overflow_dropped;
        s.underruns = c.underruns;
        s.buffered_packets = j.len();
        s.buffered_ms = j.depth_frames() * 10;
        if c.wait_count > 0 {
            s.avg_wait_ms = c.wait_us_sum as f32 / c.wait_count as f32 / 1000.0;
        }
        s.max_wait_ms = c.wait_us_max as f32 / 1000.0;
        s
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn render_thread(shared: Arc<PlayerShared>, ready: SyncSender<Result<()>>) {
    let _com = ComGuard::init();
    let mut ready = Some(ready);
    let mut decoder = match new_decoder() {
        Ok(d) => d,
        Err(e) => {
            let _ = ready.take().unwrap().send(Err(e));
            return;
        }
    };
    let mut reopen = 0u32;
    while !shared.stop.load(Ordering::Relaxed) {
        match RenderDevice::open() {
            Ok(dev) => {
                {
                    let mut s = shared.stats.lock().unwrap();
                    s.device_ok = true;
                    s.auto_convert = dev.auto_convert;
                    s.device_format =
                        if dev.auto_convert { format!("{} (Windows 자동 변환)", dev.mix_desc) } else { dev.fmt.describe() };
                    s.reopen_count = reopen;
                }
                if let Some(r) = ready.take() {
                    let _ = r.send(Ok(()));
                }
                shared.jitter.lock().unwrap().clear();
                let r = run_render(&dev, &shared, &mut decoder);
                drop(dev);
                match r {
                    Ok(()) => break,
                    Err(e) => {
                        let mut s = shared.stats.lock().unwrap();
                        s.device_ok = false;
                        s.last_error = describe_error(&e);
                    }
                }
            }
            Err(e) => {
                if let Some(r) = ready.take() {
                    let _ = r.send(Err(e));
                    return;
                }
                let mut s = shared.stats.lock().unwrap();
                s.device_ok = false;
                s.last_error = describe_error(&e);
            }
        }
        reopen += 1;
        // 장치가 없는 동안 쌓인 것은 버린다(다시 열면 새로 채운다).
        let end = Instant::now() + REOPEN_DELAY;
        while Instant::now() < end && !shared.stop.load(Ordering::Relaxed) {
            shared.jitter.lock().unwrap().clear();
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// 지터 버퍼에서 한 프레임을 꺼내 48k 스테레오 f32 480샘플로 푼다.
fn decode_next(jitter: &Mutex<JitterBuffer>, decoder: &mut OpusDecoder, pcm: &mut [f32], errors: &mut u64) {
    let out = jitter.lock().unwrap().pop(Instant::now());
    let r = match out {
        JitterOut::Packet(_, data) => decoder.decode(&data, FRAME_SAMPLES, pcm).or_else(|_| {
            *errors += 1;
            decoder.decode(&[], FRAME_SAMPLES, pcm)
        }),
        JitterOut::Conceal(_) => decoder.decode(&[], FRAME_SAMPLES, pcm),
        JitterOut::Idle => {
            pcm.fill(0.0);
            Ok(FRAME_SAMPLES)
        }
    };
    match r {
        Ok(n) if n == FRAME_SAMPLES => {}
        _ => pcm.fill(0.0),
    }
}

fn run_render(dev: &RenderDevice, shared: &PlayerShared, decoder: &mut OpusDecoder) -> Result<()> {
    let target = dev.fill_target();
    dev.write_silence(target)?;
    unsafe { dev.client.Start().context("소리 재생을 시작하지 못했습니다")? };
    let mut resampler = Resampler::new(SAMPLE_RATE, dev.fmt.rate);
    let mut pending: VecDeque<f32> = VecDeque::with_capacity(FRAME_LEN * 8);
    let mut pcm = vec![0f32; FRAME_LEN];
    let mut conv = Vec::with_capacity(FRAME_LEN * 2);
    let mut chunk: Vec<f32> = Vec::with_capacity(target as usize * 2);
    let mut last_check = Instant::now();
    let mut errors = 0u64;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        unsafe {
            let _ = WaitForSingleObject(dev.event, 30);
        }
        let now = Instant::now();
        if now.duration_since(last_check) >= DEVICE_CHECK_INTERVAL {
            last_check = now;
            if default_device_id().is_some_and(|id| id != dev.id) {
                bail!("기본 출력 장치가 바뀌었습니다");
            }
        }
        let padding = unsafe { dev.client.GetCurrentPadding()? };
        if padding >= target {
            continue;
        }
        let want = (target - padding) as usize;
        while pending.len() / 2 < want {
            decode_next(&shared.jitter, decoder, &mut pcm, &mut errors);
            if shared.muted.load(Ordering::Relaxed) {
                pcm.fill(0.0);
            }
            conv.clear();
            resampler.process(&pcm, &mut conv);
            pending.extend(conv.iter().copied());
        }
        chunk.clear();
        chunk.extend(pending.drain(..want * 2));
        dev.write(&chunk, want as u32)?;
        let mut s = shared.stats.lock().unwrap();
        s.device_buffer_ms = (padding as f32 + want as f32) * 1000.0 / dev.fmt.rate as f32;
        s.decode_errors = errors;
    }
}

// ---------------------------------------------------------------------------
// 시험
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_stereo(freq: f32, rate: u32, frames: usize, amp: f32, phase0: usize) -> Vec<f32> {
        let mut v = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let x = ((i + phase0) as f64 * freq as f64 / rate as f64).fract();
            let s = amp * (2.0 * std::f64::consts::PI * x).sin() as f32;
            v.push(s);
            v.push(s);
        }
        v
    }

    /// 왼쪽 채널의 영교차 수로 주파수를 잰다.
    fn zero_cross_freq(stereo: &[f32], rate: u32) -> f32 {
        let left: Vec<f32> = stereo.iter().step_by(2).copied().collect();
        let mut n = 0;
        for w in left.windows(2) {
            if (w[0] < 0.0) != (w[1] < 0.0) {
                n += 1;
            }
        }
        n as f32 / 2.0 / (left.len() as f32 / rate as f32)
    }

    /// 어떤 주파수의 세기(Goertzel).
    fn tone_power(stereo: &[f32], rate: u32, freq: f32) -> f32 {
        let left: Vec<f32> = stereo.iter().step_by(2).copied().collect();
        let k = 2.0 * (2.0 * std::f32::consts::PI * freq / rate as f32).cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for x in &left {
            let s = x + k * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        (s1 * s1 + s2 * s2 - k * s1 * s2) / (left.len() as f32 * left.len() as f32)
    }

    #[test]
    fn audio_resampler_same_rate_passes_through() {
        let mut r = Resampler::new(48_000, 48_000);
        let input = sine_stereo(440.0, 48_000, 100, 0.5, 0);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn audio_resampler_44k1_to_48k_keeps_length_and_freq() {
        let mut r = Resampler::new(44_100, 48_000);
        let input = sine_stereo(1000.0, 44_100, 44_100, 0.5, 0);
        let mut out = Vec::new();
        // 일정하지 않은 조각 크기로 넣어도 이어져야 한다.
        let sizes = [441usize, 100, 37, 1000, 1];
        let mut pos = 0;
        let mut k = 0;
        while pos < 44_100 {
            let n = sizes[k % sizes.len()].min(44_100 - pos);
            r.process(&input[pos * 2..(pos + n) * 2], &mut out);
            pos += n;
            k += 1;
        }
        let frames = out.len() / 2;
        assert!((frames as i64 - 48_000).abs() <= 2, "출력 프레임 수 {frames}");
        let f = zero_cross_freq(&out, 48_000);
        assert!((f - 1000.0).abs() < 3.0, "주파수 {f}");
        // 조각 경계에서 튀지 않는다: 이웃 표본 차이가 사인파 최대 기울기를 넘지 않는다.
        let max_step = 0.5 * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0;
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        for w in left.windows(2) {
            assert!((w[1] - w[0]).abs() <= max_step * 1.1);
        }
    }

    #[test]
    fn audio_resampler_down_and_other_rates() {
        for (inr, outr) in [(48_000u32, 44_100u32), (96_000, 48_000), (16_000, 48_000), (48_000, 192_000)] {
            let mut r = Resampler::new(inr, outr);
            let input = sine_stereo(500.0, inr, inr as usize / 2, 0.5, 0);
            let mut out = Vec::new();
            for c in input.chunks(480 * 2) {
                r.process(c, &mut out);
            }
            // 마지막 입력 프레임 하나는 다음 조각을 기다리므로 출력이 (출력율/입력율)개쯤 모자랄 수 있다.
            let expect = outr as i64 / 2;
            let slack = (outr / inr) as i64 + 2;
            assert!((out.len() as i64 / 2 - expect).abs() <= slack, "{inr}->{outr}: {}", out.len() / 2);
            let f = zero_cross_freq(&out, outr);
            assert!((f - 500.0).abs() < 5.0, "{inr}->{outr}: {f}");
        }
    }

    #[test]
    fn audio_format_parse_parts() {
        assert_eq!(format_from_parts(48_000, 2, 32, true, 8).unwrap().kind, SampleKind::F32);
        assert_eq!(format_from_parts(44_100, 2, 16, false, 4).unwrap().kind, SampleKind::I16);
        assert_eq!(format_from_parts(48_000, 6, 24, false, 18).unwrap().kind, SampleKind::I24);
        assert_eq!(format_from_parts(48_000, 2, 32, false, 8).unwrap().kind, SampleKind::I32);
        assert!(format_from_parts(48_000, 2, 8, false, 2).is_err());
        assert!(format_from_parts(48_000, 2, 64, true, 16).is_err());
        assert!(format_from_parts(48_000, 2, 16, false, 2).is_err());
        let native = native_wave_format();
        let f = unsafe { parse_wave_format(&native as *const _ as *const WAVEFORMATEX) }.unwrap();
        assert!(f.is_native());
        // 정수 확장 형식
        let mut ext = native_wave_format();
        ext.Format.wBitsPerSample = 24;
        ext.Format.nBlockAlign = 6;
        ext.SubFormat = SUBTYPE_PCM;
        let f = unsafe { parse_wave_format(&ext as *const _ as *const WAVEFORMATEX) }.unwrap();
        assert_eq!(f.kind, SampleKind::I24);
        assert_eq!(f.block_align, 6);
        // 옛 PCM 태그
        let mut old = native_wave_format().Format;
        old.wFormatTag = WAVE_FORMAT_PCM;
        old.wBitsPerSample = 16;
        old.nBlockAlign = 4;
        old.nSamplesPerSec = 44_100;
        old.cbSize = 0;
        let f = unsafe { parse_wave_format(&old) }.unwrap();
        assert_eq!((f.rate, f.kind, f.is_native()), (44_100, SampleKind::I16, false));
    }

    #[test]
    fn audio_format_round_trip_all_kinds() {
        let stereo: Vec<f32> = vec![0.0, 0.0, 0.5, -0.5, 0.999, -1.0, 0.123, -0.456];
        for (kind, bits, float, tol) in [
            (SampleKind::I16, 16u16, false, 1.0 / 16_000.0),
            (SampleKind::I24, 24, false, 1.0 / 4_000_000.0),
            (SampleKind::I32, 32, false, 1.0e-6),
            (SampleKind::F32, 32, true, 0.0),
        ] {
            for ch in [1u16, 2, 6] {
                let fmt = format_from_parts(48_000, ch, bits, float, ch * bits / 8).unwrap();
                assert_eq!(fmt.kind, kind);
                let mut bytes = vec![0u8; 4 * fmt.block_align];
                stereo_to_device(&stereo, &fmt, &mut bytes);
                let mut back = Vec::new();
                device_to_stereo(&bytes, 4, &fmt, &mut back);
                assert_eq!(back.len(), 8);
                for f in 0..4 {
                    let (l, r) = (stereo[f * 2], stereo[f * 2 + 1]);
                    let (el, er) = if ch == 1 { ((l + r) / 2.0, (l + r) / 2.0) } else { (l, r) };
                    assert!((back[f * 2] - el).abs() <= tol + 1e-7, "{kind:?} {ch}ch {} vs {el}", back[f * 2]);
                    assert!((back[f * 2 + 1] - er).abs() <= tol + 1e-7, "{kind:?} {ch}ch");
                }
            }
        }
    }

    #[test]
    fn audio_format_downmix_5_1() {
        // 5.1: 앞왼, 앞오, 가운데, 저음, 뒤왼, 뒤오 (16비트)
        let fmt = format_from_parts(48_000, 6, 16, false, 12).unwrap();
        let vals: [i16; 6] = [8192, 0, 8192, 32000, 0, 8192];
        let mut bytes = Vec::new();
        for v in vals {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        device_to_stereo(&bytes, 1, &fmt, &mut out);
        let k = std::f32::consts::FRAC_1_SQRT_2;
        assert!((out[0] - (0.25 + 0.25 * k)).abs() < 1e-3, "{}", out[0]);
        assert!((out[1] - (0.25 * k + 0.25 * k)).abs() < 1e-3, "{}", out[1]);
    }

    fn pkt(seq: u32) -> Vec<u8> {
        vec![seq as u8, 0xAB]
    }

    fn drain(j: &mut JitterBuffer, now: Instant, n: usize) -> Vec<String> {
        (0..n)
            .map(|_| match j.pop(now) {
                JitterOut::Packet(s, d) => {
                    assert_eq!(d, pkt(s));
                    format!("P{s}")
                }
                JitterOut::Conceal(s) => format!("C{s}"),
                JitterOut::Idle => "I".to_string(),
            })
            .collect()
    }

    #[test]
    fn audio_jitter_waits_for_target_then_plays_in_order() {
        let t = Instant::now();
        let mut j = JitterBuffer::new();
        j.push(10, &pkt(10), t);
        j.push(11, &pkt(11), t);
        assert_eq!(drain(&mut j, t, 1), ["I"]);
        j.push(13, &pkt(13), t);
        j.push(12, &pkt(12), t); // 순서 바뀜
        assert_eq!(drain(&mut j, t, 5), ["P10", "P11", "P12", "P13", "C14"]);
    }

    #[test]
    fn audio_jitter_starts_after_time_even_if_short() {
        let t = Instant::now();
        let mut j = JitterBuffer::new();
        j.push(5, &pkt(5), t);
        assert_eq!(drain(&mut j, t + Duration::from_millis(20), 1), ["I"]);
        assert_eq!(drain(&mut j, t + Duration::from_millis(41), 1), ["P5"]);
    }

    #[test]
    fn audio_jitter_conceals_lost_and_drops_late() {
        let t = Instant::now();
        let mut j = JitterBuffer::new();
        for s in [1u32, 2, 4, 5, 7] {
            j.push(s, &pkt(s), t);
        }
        assert_eq!(drain(&mut j, t, 4), ["P1", "P2", "C3", "P4"]);
        j.push(3, &pkt(3), t); // 이미 은닉한 순번은 늦은 것
        j.push(4, &pkt(4), t); // 이미 재생한 것
        assert_eq!(j.c.late, 2);
        assert_eq!(drain(&mut j, t, 3), ["P5", "C6", "P7"]);
        j.push(9, &pkt(9), t);
        j.push(9, &pkt(9), t);
        assert_eq!(j.c.duplicate, 1);
    }

    #[test]
    fn audio_jitter_goes_idle_quietly_after_silence() {
        let t = Instant::now();
        let mut j = JitterBuffer::new();
        for s in 0..4u32 {
            j.push(s, &pkt(s), t);
        }
        assert_eq!(drain(&mut j, t, 8), ["P0", "P1", "P2", "P3", "C4", "C5", "I", "I"]);
        assert_eq!(j.c.underruns, 1);
        // 보내는 쪽이 한참 쉬었다 다시 보낸다(순번이 크게 뛴다).
        for s in 300..304u32 {
            j.push(s, &pkt(s), t);
        }
        assert_eq!(drain(&mut j, t, 4), ["P300", "P301", "P302", "P303"]);
    }

    #[test]
    fn audio_jitter_skips_big_gap_without_long_concealment() {
        let t = Instant::now();
        let mut j = JitterBuffer::new();
        for s in [0u32, 1, 2, 3] {
            j.push(s, &pkt(s), t);
        }
        assert_eq!(drain(&mut j, t, 2), ["P0", "P1"]);
        j.push(50, &pkt(50), t);
        j.push(51, &pkt(51), t);
        // 4~49는 보내는 쪽이 무음이라 만들지 않은 구간: 은닉하지 않고 건너뛴다.
        assert_eq!(drain(&mut j, t, 4), ["P2", "P3", "P50", "P51"]);
        assert_eq!(j.c.skipped_gap, 46);
    }

    #[test]
    fn audio_jitter_caps_latency_at_80ms() {
        let t = Instant::now();
        let mut j = JitterBuffer::new();
        for s in 0..30u32 {
            j.push(s, &pkt(s), t);
            assert!(j.depth_frames() <= JITTER_MAX_FRAMES, "깊이 {}", j.depth_frames());
        }
        // 가장 최근 것 근처(목표 깊이 안쪽)부터 재생한다.
        let first = drain(&mut j, t, 1);
        let s: u32 = first[0][1..].parse().unwrap();
        assert!(first[0].starts_with('P') && s >= 30 - JITTER_MAX_FRAMES, "{first:?}");
        assert!(j.c.overflow_dropped > 0);
        // 재생 중에도 넘치면 줄인다.
        for s in 30..45u32 {
            j.push(s, &pkt(s), t);
            assert!(j.depth_frames() <= JITTER_MAX_FRAMES);
        }
        // 버린 뒤에 온 옛 순번은 늦은 것으로 버린다.
        let late = j.c.late;
        j.push(28, &pkt(28), t);
        assert_eq!(j.c.late, late + 1);
    }

    #[test]
    fn audio_jitter_resets_when_sender_restarts() {
        let t = Instant::now();
        let mut j = JitterBuffer::new();
        for s in 10_000..10_004u32 {
            j.push(s, &pkt(s), t);
        }
        assert_eq!(drain(&mut j, t, 4), ["P10000", "P10001", "P10002", "P10003"]);
        for s in 0..4u32 {
            j.push(s, &pkt(s), t);
        }
        assert_eq!(j.c.resets, 1);
        assert_eq!(drain(&mut j, t, 4), ["P0", "P1", "P2", "P3"]);
    }

    #[test]
    fn audio_opus_round_trip_keeps_frequency() {
        let mut enc = new_encoder(DEFAULT_BITRATE).unwrap();
        let mut dec = new_decoder().unwrap();
        let input = sine_stereo(1000.0, 48_000, 48_000, 0.3, 0);
        let mut decoded = Vec::new();
        let mut buf = vec![0u8; 1500];
        let mut pcm = vec![0f32; FRAME_LEN];
        let mut total_bytes = 0;
        let t0 = Instant::now();
        for f in input.chunks(FRAME_LEN) {
            let n = enc.encode(f, FRAME_SAMPLES, &mut buf).unwrap();
            total_bytes += n;
            assert_eq!(dec.decode(&buf[..n], FRAME_SAMPLES, &mut pcm).unwrap(), FRAME_SAMPLES);
            decoded.extend_from_slice(&pcm);
        }
        let per_frame_us = t0.elapsed().as_micros() as f32 / 100.0;
        let tail = &decoded[FRAME_LEN * 5..];
        let f = zero_cross_freq(tail, 48_000);
        assert!((f - 1000.0).abs() < 5.0, "주파수 {f}");
        let kbps = total_bytes as f32 * 8.0 / 1000.0;
        assert!(kbps > 60.0 && kbps < 200.0, "비트레이트 {kbps}kbps");
        // 손실 은닉도 같은 길이를 돌려준다.
        assert_eq!(dec.decode(&[], FRAME_SAMPLES, &mut pcm).unwrap(), FRAME_SAMPLES);
        println!(
            "Opus 왕복: 주파수 {f:.1}Hz, {kbps:.1}kbps, 프레임당 압축+풀기 {per_frame_us:.0}us, 압축기 {}바이트, 풀개 {}바이트",
            std::mem::size_of::<OpusEncoder>(),
            std::mem::size_of::<OpusDecoder>()
        );
    }

    #[test]
    fn audio_capture_encoder_sequence_is_time_based() {
        let t0 = Instant::now();
        let mut ce = CaptureEncoder::new(DEFAULT_BITRATE, t0).unwrap();
        let mut out = Vec::new();
        // 44.1kHz 장치에서 100ms 소리(10ms 조각 10개)
        for k in 0..10 {
            let chunk = sine_stereo(1000.0, 44_100, 441, 0.3, k * 441);
            ce.feed(&chunk, 44_100, t0 + Duration::from_millis(10 * k as u64), &mut out);
        }
        let seqs: Vec<u32> = out.iter().map(|p| p.0).collect();
        assert!(seqs.len() >= 9, "{seqs:?}");
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
        // 소리가 끊기면 남은 조각을 0으로 채워 내보낸다.
        let before = *seqs.last().unwrap();
        ce.idle(t0 + Duration::from_millis(200), &mut out);
        let flushed = out.last().unwrap().0;
        assert_eq!(flushed, before + 1, "남은 조각을 내보낸다");
        // 1초 쉬었다가 다시 온다: 순번이 시간만큼(약 110) 뛰어야 한다.
        out.clear();
        for k in 0..5 {
            let chunk = sine_stereo(1000.0, 44_100, 441, 0.3, k * 441);
            ce.feed(&chunk, 44_100, t0 + Duration::from_millis(1100 + 10 * k as u64), &mut out);
        }
        assert!(out[0].0 >= 110 && out[0].0 <= 111, "다시 시작한 순번 {}", out[0].0);
        assert_eq!(ce.c.gaps, 1);
        // 완전한 무음은 다섯 프레임 뒤부터 만들지 않는다(순번은 계속 늘어난다).
        out.clear();
        let base = ce.next_seq;
        let silence = vec![0f32; FRAME_LEN];
        for k in 0..20 {
            ce.feed(&silence, 48_000, t0 + Duration::from_millis(1150 + 10 * k), &mut out);
        }
        assert!(out.len() <= 7, "무음 패킷 {}", out.len());
        assert!(ce.next_seq >= base + 20);
        assert!(ce.c.skipped_silent >= 13);
    }

    // ---------------- 실제 장치 시험(스피커에서 작은 삐 소리가 난다) ----------------

    /// 기본 출력 장치로 사인파를 직접(WASAPI) 재생한다. 처음 쓴 시각을 돌려준다.
    fn play_tone_direct(freq: f32, amp: f32, secs: f32) -> Result<Instant> {
        let _com = ComGuard::init();
        let dev = RenderDevice::open()?;
        println!("직접 재생 장치: {} / 자동 변환 {}", dev.mix_desc, dev.auto_convert);
        let rate = dev.fmt.rate;
        let total = (secs * rate as f32) as usize;
        let mut written = 0usize;
        let target = dev.fill_target();
        let mut first = None;
        unsafe { dev.client.Start()? };
        while written < total {
            unsafe {
                let _ = WaitForSingleObject(dev.event, 30);
            }
            let padding = unsafe { dev.client.GetCurrentPadding()? };
            if padding >= target {
                continue;
            }
            let n = ((target - padding) as usize).min(total - written);
            let tone = sine_stereo(freq, rate, n, amp, written);
            dev.write(&tone, n as u32)?;
            first.get_or_insert_with(Instant::now);
            written += n;
        }
        std::thread::sleep(Duration::from_millis(100));
        Ok(first.unwrap())
    }

    fn decode_all(packets: &[(u32, Vec<u8>, Instant)]) -> Vec<f32> {
        let mut dec = new_decoder().unwrap();
        let mut pcm = vec![0f32; FRAME_LEN];
        let mut all = Vec::new();
        let mut prev: Option<u32> = None;
        for (seq, data, _) in packets {
            if let Some(p) = prev {
                // 빈 칸은 무음으로 채운다.
                for _ in 0..(seq - p - 1).min(200) {
                    all.extend(std::iter::repeat_n(0.0, FRAME_LEN));
                }
            }
            dec.decode(data, FRAME_SAMPLES, &mut pcm).unwrap();
            all.extend_from_slice(&pcm);
            prev = Some(*seq);
        }
        all
    }

    /// 가장 큰 구간(진폭이 최대의 절반 이상인 10ms 프레임들)만 골라 주파수를 본다.
    fn analyze_tone(all: &[f32]) -> (f32, f32, f32, usize) {
        let peaks: Vec<f32> = all.chunks(FRAME_LEN).map(|f| f.iter().fold(0f32, |m, v| m.max(v.abs()))).collect();
        let top = peaks.iter().fold(0f32, |m, v| m.max(*v));
        let mut loud = Vec::new();
        for (i, f) in all.chunks(FRAME_LEN).enumerate() {
            if peaks[i] >= top * 0.5 && f.len() == FRAME_LEN {
                loud.extend_from_slice(f);
            }
        }
        let zc = zero_cross_freq(&loud, 48_000);
        let p1k = tone_power(&loud, 48_000, 1000.0);
        let p_off = (tone_power(&loud, 48_000, 700.0) + tone_power(&loud, 48_000, 1400.0)) / 2.0;
        (zc, p1k / p_off.max(1e-12), top, loud.len() / FRAME_LEN)
    }

    /// 풀었을 때 처음으로 소리가 있는 패킷을 받은 시각.
    fn first_loud_at(packets: &[(u32, Vec<u8>, Instant)], threshold: f32) -> Option<Instant> {
        let mut dec = new_decoder().unwrap();
        let mut pcm = vec![0f32; FRAME_LEN];
        for (_, data, at) in packets {
            dec.decode(data, FRAME_SAMPLES, &mut pcm).unwrap();
            if pcm.iter().any(|v| v.abs() > threshold) {
                return Some(*at);
            }
        }
        None
    }

    #[test]
    #[ignore]
    fn audio_device_loopback_tone() {
        assert!(has_output_device(), "기본 출력 장치가 없습니다");
        let t = Instant::now();
        let mut cap = AudioCapture::start().expect("소리 잡기 시작");
        println!("AudioCapture::start {:.1}ms, 잡기 장치: {}", t.elapsed().as_secs_f32() * 1000.0, cap.stats().device_format);
        // 잡기가 자리 잡을 때까지 잠깐 기다리고, 그동안 나온 것(다른 소리)은 버린다.
        std::thread::sleep(Duration::from_millis(300));
        let mut before = 0;
        while cap.try_recv().is_some() {
            before += 1;
        }
        println!("삐 소리 전 300ms 동안 나온 패킷(다른 소리): {before}");
        let amp = 10f32.powf(-30.0 / 20.0); // -30dB
        let player = std::thread::spawn(move || play_tone_direct(1000.0, amp, 1.5));
        let mut packets = Vec::new();
        let end = Instant::now() + Duration::from_millis(2200);
        while Instant::now() < end {
            while let Some((s, p)) = cap.try_recv() {
                packets.push((s, p, Instant::now()));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let first_write = player.join().unwrap().expect("직접 재생");
        let st = cap.stats();
        println!("잡기 기록: {st:?}");
        println!("패킷 {}개, 순번 {:?}..{:?}", packets.len(), packets.first().map(|p| p.0), packets.last().map(|p| p.0));
        assert!(packets.len() >= 100, "패킷이 너무 적습니다: {}", packets.len());
        let all = decode_all(&packets);
        let (zc, ratio, top, loud_frames) = analyze_tone(&all);
        println!(
            "풀어 본 소리: 영교차 주파수 {zc:.1}Hz, 1kHz/주변 세기 비 {ratio:.0}, 최대 진폭 {top:.4}, 큰 프레임 {loud_frames}개"
        );
        if let Some(at) = first_loud_at(&packets, amp * 0.3) {
            println!(
                "직접 재생으로 처음 쓴 때부터 첫 소리 패킷을 받을 때까지: {:.1}ms",
                at.saturating_duration_since(first_write).as_secs_f32() * 1000.0
            );
        }
        assert!((zc - 1000.0).abs() < 50.0, "주파수 {zc}");
        assert!(ratio > 100.0, "1kHz가 뚜렷하지 않습니다({ratio})");
        let t = Instant::now();
        drop(cap);
        println!("AudioCapture Drop(스레드 join) {:.1}ms", t.elapsed().as_secs_f32() * 1000.0);
    }

    #[test]
    #[ignore]
    fn audio_device_player_muted_is_silent() {
        // 음소거하면 패킷은 소비하지만 장치로는 무음만 나간다(삐 소리가 나지 않는다).
        let mut enc = new_encoder(DEFAULT_BITRATE).unwrap();
        let mut buf = vec![0u8; 1500];
        let mut cap = AudioCapture::start().expect("소리 잡기 시작");
        let mut player = AudioPlayer::start().expect("소리 재생 시작");
        player.set_muted(true);
        assert!(player.is_muted());
        std::thread::sleep(Duration::from_millis(300));
        while cap.try_recv().is_some() {}
        let start = Instant::now();
        let mut got = Vec::new();
        for k in 0..100usize {
            let frame = sine_stereo(1000.0, 48_000, FRAME_SAMPLES, 0.03, k * FRAME_SAMPLES);
            let n = enc.encode(&frame, FRAME_SAMPLES, &mut buf).unwrap();
            while Instant::now() < start + FRAME_DURATION * k as u32 {
                while let Some((s, d)) = cap.try_recv() {
                    got.push((s, d, Instant::now()));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            player.push(k as u32, &buf[..n]);
        }
        std::thread::sleep(Duration::from_millis(300));
        while let Some((s, d)) = cap.try_recv() {
            got.push((s, d, Instant::now()));
        }
        let ps = player.stats();
        println!("음소거 재생 기록: played {}, concealed {}, 루프백 패킷 {}", ps.played, ps.concealed, got.len());
        assert!(ps.played >= 95);
        let all = decode_all(&got);
        let p1k = if all.is_empty() { 0.0 } else { tone_power(&all, 48_000, 1000.0) };
        println!("루프백 1kHz 세기 {p1k:e}");
        assert!(p1k < 1e-8, "음소거인데 1kHz가 잡혔습니다({p1k})");
    }

    #[test]
    #[ignore]
    fn audio_device_player_round_trip() {
        // 사인파를 Opus로 만들어 AudioPlayer에 10ms마다 넣고, 같은 장치 루프백으로 다시 잡아 1kHz인지 본다.
        let mut enc = new_encoder(DEFAULT_BITRATE).unwrap();
        let amp = 10f32.powf(-30.0 / 20.0);
        let mut packets = Vec::new();
        let mut buf = vec![0u8; 1500];
        for k in 0..150usize {
            let frame = sine_stereo(1000.0, 48_000, FRAME_SAMPLES, amp, k * FRAME_SAMPLES);
            let n = enc.encode(&frame, FRAME_SAMPLES, &mut buf).unwrap();
            packets.push(buf[..n].to_vec());
        }
        let mut cap = AudioCapture::start().expect("소리 잡기 시작");
        let mut player = AudioPlayer::start().expect("소리 재생 시작");
        println!("재생 장치: {}", player.stats().device_format);
        std::thread::sleep(Duration::from_millis(300));
        while cap.try_recv().is_some() {}
        let start = Instant::now();
        let mut got = Vec::new();
        let mut depth_log = Vec::new();
        let mut first_push = None;
        let mut k = 0usize;
        while k < packets.len() {
            let due = start + FRAME_DURATION * k as u32;
            while Instant::now() < due {
                while let Some((s, d)) = cap.try_recv() {
                    got.push((s, d, Instant::now()));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if k == 70 {
                k += 1;
                continue; // 빠진 패킷
            }
            first_push.get_or_insert_with(Instant::now);
            if k == 40 {
                // 순서 뒤바뀜: 41을 먼저, 40을 나중에
                player.push(1041, &packets[41]);
                player.push(1040, &packets[40]);
                k += 2;
                continue;
            }
            player.push(1000 + k as u32, &packets[k]);
            if k.is_multiple_of(25) {
                let s = player.stats();
                depth_log.push((k, s.buffered_ms, s.device_buffer_ms, s.avg_wait_ms));
            }
            k += 1;
        }
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            while let Some((s, d)) = cap.try_recv() {
                got.push((s, d, Instant::now()));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let ps = player.stats();
        println!("버퍼 깊이 기록(k, 지터ms, 장치ms, 평균대기ms): {depth_log:?}");
        println!("재생 기록: {ps:?}");
        println!("잡기 기록: {:?}", cap.stats());
        assert_eq!(ps.decode_errors, 0);
        assert!(ps.played >= 140, "재생한 패킷 {}", ps.played);
        assert!(ps.concealed >= 1, "빠진 패킷을 은닉해야 합니다");
        assert!(ps.device_ok);
        let all = decode_all(&got);
        let (zc, ratio, top, loud) = analyze_tone(&all);
        println!("루프백으로 다시 잡은 소리: 영교차 {zc:.1}Hz, 1kHz/주변 비 {ratio:.0}, 최대 {top:.4}, 큰 프레임 {loud}개");
        if let Some(at) = first_loud_at(&got, amp * 0.3) {
            println!(
                "첫 push부터 루프백 첫 소리 패킷까지: {:.1}ms",
                at.saturating_duration_since(first_push.unwrap()).as_secs_f32() * 1000.0
            );
        }
        assert!((zc - 1000.0).abs() < 50.0, "주파수 {zc}");
        let t = Instant::now();
        drop(player);
        drop(cap);
        println!("AudioPlayer+AudioCapture Drop(스레드 join) {:.1}ms", t.elapsed().as_secs_f32() * 1000.0);
    }
}
