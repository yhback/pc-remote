#![allow(dead_code)]
//! 클립보드 공유: 이 PC 클립보드가 바뀌면 알아채고, 상대가 보낸 내용을 이 PC 클립보드에 넣는다.
//!
//! 약속(담당: 클립보드/파일 작업):
//! - `ClipWatcher::new()` 뒤 `poll()`을 자주(예: 100~300ms마다) 부르면, 사용자가 새로 복사한 내용이 있을 때 한 번 돌려준다.
//!   `set()`으로 우리가 넣은 내용은 `poll()`이 돌려주지 않는다(서로 주고받으며 무한히 도는 것을 막는다).
//! - 그림은 PNG로 주고받는다. 파일은 경로 목록만 돌려준다(실제 전송은 files.rs).
//! - 아무 스레드에서나 쓸 수 있다(창 핸들 없이 OpenClipboard).
//!
//! 더한 것:
//! - `ClipWatcher::read_now()`: 바뀜과 상관없이 지금 클립보드 내용을 읽는다(예: `RequestClipboardFiles`를 받았을 때).
//! - `dib_to_png`, `png_to_dib`: 클립보드 그림 형식(DIB)과 PNG 사이 변환.
//! - 크기 한도 `MAX_TEXT_BYTES`(16MB), `MAX_PNG_BYTES`(32MB). 넘으면 `poll()`이 건너뛴다.
//!
//! 우선순위: 파일 목록 > 그림 > 글자. 다만 글자와 서식 있는 글자(RTF)가 함께 있으면(워드, 엑셀에서 복사)
//! 그림(문서 모양을 찍은 것)보다 글자를 고른다. 그래야 상대 PC에서 글자로 붙여 넣을 수 있다.

use anyhow::{Result, anyhow, bail};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::core::w;

#[derive(Clone, Debug, PartialEq)]
pub enum ClipData {
    Text(String),
    ImagePng(Vec<u8>),
    Files(Vec<PathBuf>),
}

/// 글자는 UTF-8로 이만큼까지만 보낸다.
pub const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;
/// 그림은 PNG로 이만큼까지만 보낸다.
pub const MAX_PNG_BYTES: usize = 32 * 1024 * 1024;
/// 그림 한 장의 최대 픽셀 수(가로x세로). 이보다 크면 변환하지 않는다(메모리 보호).
const MAX_PIXELS: u64 = 64 * 1024 * 1024;
/// 클립보드를 다른 프로그램이 열고 있을 때 다시 시도할 간격과 횟수.
const RETRY_GAP: Duration = Duration::from_millis(60);
const MAX_TRIES: u32 = 30;

pub struct ClipWatcher {
    gate: Gate,
    /// 마지막으로 `set()`한 내용의 지문. 클립보드 기록 프로그램이 같은 내용을 다시 넣어도 되돌려 보내지 않게.
    last_set: Option<u64>,
    fmt_png: u32,
    fmt_rtf: u32,
}

impl ClipWatcher {
    pub fn new() -> Self {
        let seq = unsafe { GetClipboardSequenceNumber() };
        let (fmt_png, fmt_rtf) =
            unsafe { (RegisterClipboardFormatW(w!("PNG")), RegisterClipboardFormatW(w!("Rich Text Format"))) };
        ClipWatcher { gate: Gate::new(seq), last_set: None, fmt_png, fmt_rtf }
    }

    /// 사용자가 새로 복사한 내용이 있으면 한 번 돌려준다. 막히지 않는다(클립보드가 잠겨 있으면 다음 poll에서 다시 본다).
    pub fn poll(&mut self) -> Option<ClipData> {
        let seq = unsafe { GetClipboardSequenceNumber() };
        let now = Instant::now();
        if !self.gate.should_read(seq, now) {
            return None;
        }
        let Some(open) = OpenGuard::try_open() else {
            self.gate.open_failed(seq, now);
            return None;
        };
        // 열어 둔 동안의 순번을 기억해야, 읽는 사이 바뀐 것을 두 번 돌려주지 않는다.
        let seq_now = unsafe { GetClipboardSequenceNumber() };
        let raw = self.read_raw();
        drop(open);
        self.gate.read_done(seq_now);
        let data = raw.and_then(convert_raw)?;
        let fp = fingerprint(&data);
        if self.last_set == Some(fp) {
            return None;
        }
        self.last_set = None;
        Some(data)
    }

    /// 바뀜과 상관없이 지금 클립보드에 있는 내용을 읽는다. 크기 한도를 넘거나 비어 있으면 None.
    pub fn read_now(&mut self) -> Option<ClipData> {
        let open = OpenGuard::open_retry(8)?;
        let raw = self.read_raw();
        drop(open);
        raw.and_then(convert_raw)
    }

    /// 상대가 보낸 내용을 이 PC 클립보드에 넣는다. 파일 목록은 상대 PC 경로라서 넣지 않는다(Ok로 무시).
    pub fn set(&mut self, data: &ClipData) -> Result<()> {
        let items: Vec<(u32, Vec<u8>)> = match data {
            ClipData::Files(_) => return Ok(()),
            ClipData::Text(s) => {
                let mut u: Vec<u16> = s.encode_utf16().collect();
                u.push(0);
                let bytes: Vec<u8> = u.iter().flat_map(|c| c.to_le_bytes()).collect();
                vec![(CF_UNICODETEXT.0 as u32, bytes)]
            }
            ClipData::ImagePng(png) => {
                let dib = png_to_dib(png)?;
                vec![(CF_DIB.0 as u32, dib), (self.fmt_png, png.clone())]
            }
        };
        let open = OpenGuard::open_retry(10).ok_or_else(|| anyhow!("다른 프로그램이 클립보드를 쓰고 있어 넣지 못했습니다"))?;
        unsafe { EmptyClipboard() }.map_err(|e| anyhow!("클립보드를 비우지 못했습니다: {e}"))?;
        for (fmt, bytes) in &items {
            unsafe { put_global(*fmt, bytes) }?;
        }
        let seq = unsafe { GetClipboardSequenceNumber() };
        drop(open);
        // 닫은 뒤 순번이 한 번 더 오를 수 있어 닫은 뒤 값을 기억한다.
        let seq_after = unsafe { GetClipboardSequenceNumber() };
        self.gate.after_set(seq_after.max(seq));
        self.last_set = Some(fingerprint(data));
        Ok(())
    }

    /// 클립보드가 열린 상태에서 원본 바이트를 꺼낸다(변환은 닫은 뒤에 한다).
    fn read_raw(&self) -> Option<Raw> {
        unsafe {
            if available(CF_HDROP.0 as u32) {
                let files = read_hdrop();
                if !files.is_empty() {
                    return Some(Raw::Files(files));
                }
            }
            let has_text = available(CF_UNICODETEXT.0 as u32);
            let office_text = has_text && available(self.fmt_rtf);
            if !office_text {
                if available(self.fmt_png)
                    && let Some(b) = global_bytes(self.fmt_png, MAX_PNG_BYTES)
                    && b.starts_with(PNG_SIG)
                {
                    return Some(Raw::Png(b));
                }
                for f in [CF_DIBV5.0 as u32, CF_DIB.0 as u32] {
                    if available(f)
                        && let Some(b) = global_bytes(f, 1 << 30)
                    {
                        return Some(Raw::Dib(b));
                    }
                }
            }
            if has_text && let Some(b) = global_bytes(CF_UNICODETEXT.0 as u32, MAX_TEXT_BYTES * 4) {
                return Some(Raw::Text(b));
            }
        }
        None
    }
}

impl Default for ClipWatcher {
    fn default() -> Self {
        Self::new()
    }
}

enum Raw {
    Files(Vec<PathBuf>),
    Png(Vec<u8>),
    Dib(Vec<u8>),
    Text(Vec<u8>),
}

fn convert_raw(raw: Raw) -> Option<ClipData> {
    match raw {
        Raw::Files(f) => Some(ClipData::Files(f)),
        Raw::Png(b) => (b.len() <= MAX_PNG_BYTES).then_some(ClipData::ImagePng(b)),
        Raw::Dib(b) => {
            let png = dib_to_png(&b).ok()?;
            (png.len() <= MAX_PNG_BYTES).then_some(ClipData::ImagePng(png))
        }
        Raw::Text(b) => {
            let s = utf16_bytes_to_string(&b);
            (!s.is_empty() && s.len() <= MAX_TEXT_BYTES).then_some(ClipData::Text(s))
        }
    }
}

/// UTF-16(리틀 엔디언) 바이트를 첫 NUL까지 문자열로.
fn utf16_bytes_to_string(b: &[u8]) -> String {
    let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&u)
}

fn fingerprint(d: &ClipData) -> u64 {
    let mut h = DefaultHasher::new();
    match d {
        ClipData::Text(s) => (0u8, s).hash(&mut h),
        ClipData::ImagePng(b) => (1u8, b).hash(&mut h),
        ClipData::Files(f) => (2u8, f).hash(&mut h),
    }
    h.finish()
}

// ---------------------------------------------------------------------------
// 에코 방지와 재시도 판단(순수 논리, 시험 가능)
// ---------------------------------------------------------------------------

struct Gate {
    /// 이미 처리한 순번.
    seen: u32,
    /// 우리가 `set()`으로 만든 순번.
    own: Option<u32>,
    retry_at: Option<Instant>,
    tries: u32,
}

impl Gate {
    fn new(seq: u32) -> Self {
        Gate { seen: seq, own: None, retry_at: None, tries: 0 }
    }
    /// 이번 poll에서 클립보드를 열어 읽어야 하나.
    fn should_read(&mut self, seq: u32, now: Instant) -> bool {
        if seq == self.seen {
            return false;
        }
        if self.own == Some(seq) {
            self.seen = seq;
            self.retry_at = None;
            self.tries = 0;
            return false;
        }
        if let Some(t) = self.retry_at
            && now < t
        {
            return false;
        }
        true
    }
    /// 다른 프로그램이 클립보드를 열고 있었다. 잠시 뒤 다시 본다. 너무 오래 잠겨 있으면 이번 바뀜은 포기한다.
    fn open_failed(&mut self, seq: u32, now: Instant) {
        self.tries += 1;
        if self.tries >= MAX_TRIES {
            self.seen = seq;
            self.retry_at = None;
            self.tries = 0;
        } else {
            self.retry_at = Some(now + RETRY_GAP);
        }
    }
    fn read_done(&mut self, seq: u32) {
        self.seen = seq;
        self.retry_at = None;
        self.tries = 0;
    }
    fn after_set(&mut self, seq: u32) {
        self.own = Some(seq);
        self.seen = seq;
        self.retry_at = None;
        self.tries = 0;
    }
}

// ---------------------------------------------------------------------------
// Win32 클립보드 도우미
// ---------------------------------------------------------------------------

struct OpenGuard;

impl OpenGuard {
    fn try_open() -> Option<OpenGuard> {
        unsafe { OpenClipboard(None) }.ok().map(|_| OpenGuard)
    }
    fn open_retry(tries: u32) -> Option<OpenGuard> {
        for i in 0..tries {
            if let Some(g) = Self::try_open() {
                return Some(g);
            }
            if i + 1 < tries {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        None
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

unsafe fn available(fmt: u32) -> bool {
    fmt != 0 && unsafe { IsClipboardFormatAvailable(fmt) }.is_ok()
}

/// 열린 클립보드에서 메모리 형식 데이터를 복사해 온다. `max`보다 크면 None.
unsafe fn global_bytes(fmt: u32, max: usize) -> Option<Vec<u8>> {
    unsafe {
        let h = GetClipboardData(fmt).ok()?;
        if h.is_invalid() {
            return None;
        }
        let g = HGLOBAL(h.0);
        let n = GlobalSize(g);
        if n == 0 || n > max {
            return None;
        }
        let p = GlobalLock(g) as *const u8;
        if p.is_null() {
            return None;
        }
        let v = std::slice::from_raw_parts(p, n).to_vec();
        let _ = GlobalUnlock(g);
        Some(v)
    }
}

/// 열린(비운) 클립보드에 메모리 형식 데이터를 넣는다.
unsafe fn put_global(fmt: u32, bytes: &[u8]) -> Result<()> {
    unsafe {
        let g = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)).map_err(|e| anyhow!("메모리를 잡지 못했습니다: {e}"))?;
        let p = GlobalLock(g) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(g));
            bail!("메모리를 잠그지 못했습니다");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(g);
        if let Err(e) = SetClipboardData(fmt, Some(HANDLE(g.0))) {
            let _ = GlobalFree(Some(g));
            bail!("클립보드에 넣지 못했습니다: {e}");
        }
        Ok(())
    }
}

unsafe fn read_hdrop() -> Vec<PathBuf> {
    unsafe {
        let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) else { return Vec::new() };
        if h.is_invalid() {
            return Vec::new();
        }
        let drop = HDROP(h.0);
        let n = DragQueryFileW(drop, u32::MAX, None);
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            let len = DragQueryFileW(drop, i, None) as usize;
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len + 1];
            let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
            out.push(PathBuf::from(String::from_utf16_lossy(&buf[..got.min(len)])));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// DIB <-> PNG 변환(순수, 시험 가능)
// ---------------------------------------------------------------------------

const PNG_SIG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

/// RGBA 8비트 그림(위에서 아래로).
#[derive(Clone, Debug, PartialEq)]
pub struct Rgba {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// 마스크 하나로 채널 값을 꺼내 8비트로 늘린다.
#[derive(Clone, Copy)]
struct Mask {
    m: u32,
    shift: u32,
    bits: u32,
}

impl Mask {
    fn new(m: u32) -> Self {
        if m == 0 {
            return Mask { m: 0, shift: 0, bits: 0 };
        }
        let shift = m.trailing_zeros();
        let bits = (m >> shift).trailing_ones().min(16);
        Mask { m, shift, bits }
    }
    fn get(&self, v: u32) -> u8 {
        if self.bits == 0 {
            return 0;
        }
        let x = (v & self.m) >> self.shift;
        let max = (1u32 << self.bits) - 1;
        ((x.min(max) * 255 + max / 2) / max) as u8
    }
}

/// 클립보드의 DIB(BITMAPINFOHEADER/V4/V5 + 픽셀)를 RGBA로 푼다.
/// 1/4/8비트 팔레트, 16비트(555, 마스크), 24비트, 32비트(BI_RGB, BI_BITFIELDS) 지원. 위아래 뒤집힘 처리.
/// 32비트 BI_RGB의 네 번째 바이트는 모두 0이면 불투명으로 본다(대부분의 프로그램이 0으로 채운다).
pub fn dib_to_rgba(d: &[u8]) -> Result<Rgba> {
    if d.len() < 40 {
        bail!("그림 머리가 너무 짧습니다");
    }
    let hs = rd_u32(d, 0) as usize;
    if !(40..=1024).contains(&hs) || d.len() < hs {
        bail!("모르는 그림 머리 크기: {hs}");
    }
    let w = rd_u32(d, 4) as i32;
    let h = rd_u32(d, 8) as i32;
    let bpp = rd_u16(d, 14) as u32;
    let comp = rd_u32(d, 16);
    let clr_used = rd_u32(d, 32) as usize;
    if w <= 0 || h == 0 || h == i32::MIN {
        bail!("그림 크기가 잘못되었습니다");
    }
    let top_down = h < 0;
    let (w, hh) = (w as u32, h.unsigned_abs());
    if w as u64 * hh as u64 > MAX_PIXELS {
        bail!("그림이 너무 큽니다");
    }
    let mut off = hs;
    // 채널 마스크(r, g, b, a)와 32비트 BI_RGB인지(알파 바이트를 따로 판단).
    let (masks, rgb32) = match (comp, bpp) {
        (BI_RGB, 16) => ([0x7c00, 0x03e0, 0x001f, 0], false),
        (BI_RGB, 24) => ([0xff0000, 0xff00, 0xff, 0], false),
        (BI_RGB, 32) => ([0xff0000, 0xff00, 0xff, 0xff000000], true),
        (BI_RGB, 1 | 4 | 8) => ([0; 4], false),
        (BI_BITFIELDS | BI_ALPHABITFIELDS, 16 | 32) => {
            let n = if comp == BI_ALPHABITFIELDS { 4 } else { 3 };
            let m = if hs >= 52 {
                let a = if hs >= 56 { rd_u32(d, 52) } else { 0 };
                [rd_u32(d, 40), rd_u32(d, 44), rd_u32(d, 48), a]
            } else {
                if d.len() < hs + n * 4 {
                    bail!("그림 색 마스크가 잘렸습니다");
                }
                let a = if n == 4 { rd_u32(d, hs + 12) } else { 0 };
                off += n * 4;
                [rd_u32(d, hs), rd_u32(d, hs + 4), rd_u32(d, hs + 8), a]
            };
            (m, false)
        }
        _ => bail!("지원하지 않는 그림 형식(압축 {comp}, {bpp}비트)"),
    };
    let mut palette = Vec::new();
    if bpp <= 8 {
        let n = if clr_used == 0 { 1usize << bpp } else { clr_used.min(256) };
        if d.len() < off + n * 4 {
            bail!("그림 팔레트가 잘렸습니다");
        }
        for i in 0..n {
            let p = off + i * 4;
            palette.push([d[p + 2], d[p + 1], d[p], 255]);
        }
        off += n * 4;
    }
    let stride = (w as usize * bpp as usize).div_ceil(32) * 4;
    let need = stride * hh as usize;
    if d.len() < off + need {
        bail!("그림 픽셀이 잘렸습니다");
    }
    let bits = &d[off..off + need];
    let mk = [Mask::new(masks[0]), Mask::new(masks[1]), Mask::new(masks[2]), Mask::new(masks[3])];
    let has_amask = masks[3] != 0;
    let wu = w as usize;
    let mut px = vec![0u8; wu * hh as usize * 4];
    for y in 0..hh as usize {
        let sy = if top_down { y } else { hh as usize - 1 - y };
        let row = &bits[sy * stride..(sy + 1) * stride];
        let out = &mut px[y * wu * 4..(y + 1) * wu * 4];
        for x in 0..wu {
            let o = &mut out[x * 4..x * 4 + 4];
            if bpp <= 8 {
                let b = bpp as usize;
                let bit = x * b;
                let idx = ((row[bit / 8] >> (8 - b - bit % 8)) as usize) & ((1usize << b) - 1);
                o.copy_from_slice(palette.get(idx).unwrap_or(&[0, 0, 0, 255]));
                continue;
            }
            let v = match bpp {
                16 => rd_u16(row, x * 2) as u32,
                24 => row[x * 3] as u32 | (row[x * 3 + 1] as u32) << 8 | (row[x * 3 + 2] as u32) << 16,
                _ => rd_u32(row, x * 4),
            };
            o[0] = mk[0].get(v);
            o[1] = mk[1].get(v);
            o[2] = mk[2].get(v);
            o[3] = if has_amask { mk[3].get(v) } else { 255 };
        }
    }
    // 알파가 모두 0이면 프로그램이 알파를 쓰지 않은 것이다(BI_RGB 32비트나 마스크가 있어도 비어 있는 경우).
    if (rgb32 || has_amask) && px.chunks_exact(4).all(|p| p[3] == 0) {
        for p in px.chunks_exact_mut(4) {
            p[3] = 255;
        }
    }
    Ok(Rgba { w, h: hh, px })
}

/// RGBA를 PNG로. 모두 불투명이면 RGB로 저장한다(더 작다).
pub fn rgba_to_png(img: &Rgba) -> Result<Vec<u8>> {
    let opaque = img.px.chunks_exact(4).all(|p| p[3] == 255);
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, img.w, img.h);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
        let mut wr = enc.write_header()?;
        if opaque {
            let rgb: Vec<u8> = img.px.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
            wr.write_image_data(&rgb)?;
        } else {
            wr.write_image_data(&img.px)?;
        }
        wr.finish()?;
    }
    Ok(out)
}

/// PNG를 RGBA 8비트로 푼다(회색, 팔레트, 16비트도 RGBA로 바꾼다).
pub fn png_to_rgba(png_bytes: &[u8]) -> Result<Rgba> {
    let mut dec = png::Decoder::new_with_limits(std::io::Cursor::new(png_bytes), png::Limits { bytes: 1 << 30 });
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut rd = dec.read_info()?;
    {
        let info = rd.info();
        if info.width as u64 * info.height as u64 > MAX_PIXELS {
            bail!("그림이 너무 큽니다");
        }
    }
    let mut buf = vec![0u8; rd.output_buffer_size().ok_or_else(|| anyhow!("그림이 너무 큽니다"))?];
    let fi = rd.next_frame(&mut buf)?;
    let (w, h) = (fi.width, fi.height);
    let mut px = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        let row = &buf[y * fi.line_size..];
        for x in 0..w as usize {
            match fi.color_type {
                png::ColorType::Rgba => px.extend_from_slice(&row[x * 4..x * 4 + 4]),
                png::ColorType::Rgb => px.extend_from_slice(&[row[x * 3], row[x * 3 + 1], row[x * 3 + 2], 255]),
                png::ColorType::GrayscaleAlpha => px.extend_from_slice(&[row[x * 2], row[x * 2], row[x * 2], row[x * 2 + 1]]),
                png::ColorType::Grayscale => px.extend_from_slice(&[row[x], row[x], row[x], 255]),
                png::ColorType::Indexed => bail!("팔레트 그림을 풀지 못했습니다"),
            }
        }
    }
    Ok(Rgba { w, h, px })
}

/// RGBA를 CF_DIB(BITMAPINFOHEADER, 32비트 BI_RGB, 아래에서 위로, BGRA)로.
pub fn rgba_to_dib(img: &Rgba) -> Vec<u8> {
    let (w, h) = (img.w as usize, img.h as usize);
    let mut d = Vec::with_capacity(40 + w * h * 4);
    d.extend_from_slice(&40u32.to_le_bytes());
    d.extend_from_slice(&(img.w as i32).to_le_bytes());
    d.extend_from_slice(&(img.h as i32).to_le_bytes());
    d.extend_from_slice(&1u16.to_le_bytes());
    d.extend_from_slice(&32u16.to_le_bytes());
    d.extend_from_slice(&BI_RGB.to_le_bytes());
    d.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    d.extend_from_slice(&2835i32.to_le_bytes()); // 72dpi
    d.extend_from_slice(&2835i32.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        for p in img.px[y * w * 4..(y + 1) * w * 4].chunks_exact(4) {
            d.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
    }
    d
}

pub fn dib_to_png(d: &[u8]) -> Result<Vec<u8>> {
    rgba_to_png(&dib_to_rgba(d)?)
}

pub fn png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(rgba_to_dib(&png_to_rgba(png_bytes)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 시험용 그림: 가로가 4의 배수가 아니게(줄 끝 채움을 시험), 위아래가 구별되게.
    fn sample(w: u32, h: u32, alpha: bool) -> Rgba {
        let mut px = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let a = if alpha { ((x * 37 + y * 11) % 256) as u8 } else { 255 };
                px.extend_from_slice(&[(x * 20) as u8, (y * 30) as u8, ((x + y) * 7) as u8, a]);
            }
        }
        Rgba { w, h, px }
    }

    fn header(hs: u32, w: i32, h: i32, bpp: u16, comp: u32, clr_used: u32) -> Vec<u8> {
        let mut d = vec![0u8; hs as usize];
        d[0..4].copy_from_slice(&hs.to_le_bytes());
        d[4..8].copy_from_slice(&w.to_le_bytes());
        d[8..12].copy_from_slice(&h.to_le_bytes());
        d[12..14].copy_from_slice(&1u16.to_le_bytes());
        d[14..16].copy_from_slice(&bpp.to_le_bytes());
        d[16..20].copy_from_slice(&comp.to_le_bytes());
        d[32..36].copy_from_slice(&clr_used.to_le_bytes());
        d
    }

    /// 줄 단위로 픽셀을 붙인다. `bottom_up`이면 마지막 줄부터.
    fn pixels(img: &Rgba, bpp: usize, bottom_up: bool, f: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        let stride = (img.w as usize * bpp).div_ceil(32) * 4;
        let mut out = Vec::new();
        let rows: Vec<usize> = if bottom_up { (0..img.h as usize).rev().collect() } else { (0..img.h as usize).collect() };
        for y in rows {
            let mut row = Vec::new();
            for x in 0..img.w as usize {
                let i = (y * img.w as usize + x) * 4;
                row.extend(f(&img.px[i..i + 4]));
            }
            row.resize(stride, 0);
            out.extend(row);
        }
        out
    }

    #[test]
    fn dib24_bottom_up_and_top_down() {
        let img = sample(5, 3, false);
        for bottom_up in [true, false] {
            let mut d = header(40, 5, if bottom_up { 3 } else { -3 }, 24, BI_RGB, 0);
            d.extend(pixels(&img, 24, bottom_up, |p| vec![p[2], p[1], p[0]]));
            assert_eq!(dib_to_rgba(&d).unwrap(), img, "bottom_up={bottom_up}");
        }
    }

    #[test]
    fn dib32_rgb_alpha_zero_means_opaque() {
        let img = sample(3, 2, false);
        let mut d = header(40, 3, 2, 32, BI_RGB, 0);
        d.extend(pixels(&img, 32, true, |p| vec![p[2], p[1], p[0], 0]));
        assert_eq!(dib_to_rgba(&d).unwrap(), img);
    }

    #[test]
    fn dib32_rgb_with_real_alpha() {
        let img = sample(4, 3, true);
        let mut d = header(40, 4, 3, 32, BI_RGB, 0);
        d.extend(pixels(&img, 32, true, |p| vec![p[2], p[1], p[0], p[3]]));
        assert_eq!(dib_to_rgba(&d).unwrap(), img);
    }

    #[test]
    fn dib32_bitfields_after_header_and_v5() {
        let img = sample(3, 3, true);
        // BITMAPINFOHEADER + 마스크 3개(RGB 순서로 저장한 특이한 배치), 알파 없음.
        let mut d = header(40, 3, 3, 32, BI_BITFIELDS, 0);
        for m in [0x000000ffu32, 0x0000ff00, 0x00ff0000] {
            d.extend_from_slice(&m.to_le_bytes());
        }
        d.extend(pixels(&img, 32, true, |p| vec![p[0], p[1], p[2], 0x55]));
        let mut opaque = img.clone();
        for p in opaque.px.chunks_exact_mut(4) {
            p[3] = 255;
        }
        assert_eq!(dib_to_rgba(&d).unwrap(), opaque);

        // BITMAPV5HEADER(124바이트), 마스크가 머리 안에, 알파 마스크 있음, 위에서 아래로.
        let mut v5 = header(124, 3, -3, 32, BI_BITFIELDS, 0);
        v5[40..44].copy_from_slice(&0x00ff0000u32.to_le_bytes());
        v5[44..48].copy_from_slice(&0x0000ff00u32.to_le_bytes());
        v5[48..52].copy_from_slice(&0x000000ffu32.to_le_bytes());
        v5[52..56].copy_from_slice(&0xff000000u32.to_le_bytes());
        v5.extend(pixels(&img, 32, false, |p| vec![p[2], p[1], p[0], p[3]]));
        assert_eq!(dib_to_rgba(&v5).unwrap(), img);
    }

    #[test]
    fn dib16_555_and_565() {
        // 5비트 값이 그대로 늘어나는지: 31 -> 255, 0 -> 0.
        let mut d = header(40, 2, 1, 16, BI_RGB, 0);
        d.extend_from_slice(&0x7c00u16.to_le_bytes()); // 빨강
        d.extend_from_slice(&0x001fu16.to_le_bytes()); // 파랑
        let r = dib_to_rgba(&d).unwrap();
        assert_eq!(r.px, vec![255, 0, 0, 255, 0, 0, 255, 255]);

        let mut d = header(40, 1, 1, 16, BI_BITFIELDS, 0);
        for m in [0xf800u32, 0x07e0, 0x001f] {
            d.extend_from_slice(&m.to_le_bytes());
        }
        d.extend_from_slice(&0x07e0u16.to_le_bytes()); // 초록(6비트)
        d.extend_from_slice(&[0, 0]);
        assert_eq!(dib_to_rgba(&d).unwrap().px, vec![0, 255, 0, 255]);
    }

    #[test]
    fn dib8_and_1bit_palette() {
        let mut d = header(40, 3, 1, 8, BI_RGB, 3);
        for c in [[0u8, 0, 255, 0], [0, 255, 0, 0], [255, 0, 0, 0]] {
            d.extend_from_slice(&c); // BGRX
        }
        d.extend_from_slice(&[2, 1, 0, 0]);
        assert_eq!(dib_to_rgba(&d).unwrap().px, vec![0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255]);

        let mut d = header(40, 9, 1, 1, BI_RGB, 0);
        d.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 0]);
        d.extend_from_slice(&[0b1010_0000, 0b1000_0000, 0, 0]);
        let px = dib_to_rgba(&d).unwrap().px;
        let on: Vec<bool> = px.chunks_exact(4).map(|p| p[0] == 255).collect();
        assert_eq!(on, vec![true, false, true, false, false, false, false, false, true]);
    }

    #[test]
    fn dib_rejects_bad() {
        assert!(dib_to_rgba(&[0; 10]).is_err());
        let d = header(40, 4, 4, 24, BI_RGB, 0); // 픽셀 없음
        assert!(dib_to_rgba(&d).is_err());
        let d = header(40, 4, 4, 24, 1 /* RLE8 */, 0);
        assert!(dib_to_rgba(&d).is_err());
        let d = header(40, 100_000, 100_000, 32, BI_RGB, 0);
        assert!(dib_to_rgba(&d).is_err());
    }

    #[test]
    fn png_dib_roundtrip_keeps_pixels() {
        for alpha in [false, true] {
            let img = sample(7, 5, alpha);
            let png = rgba_to_png(&img).unwrap();
            assert!(png.starts_with(PNG_SIG));
            let dib = png_to_dib(&png).unwrap();
            assert_eq!(rd_u32(&dib, 0), 40);
            assert_eq!(dib.len(), 40 + 7 * 5 * 4);
            assert_eq!(dib_to_rgba(&dib).unwrap(), img);
            let png2 = dib_to_png(&dib).unwrap();
            assert_eq!(png_to_rgba(&png2).unwrap(), img);
        }
    }

    #[test]
    fn png_gray_and_16bit_become_rgba() {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 2, 1);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Sixteen);
            let mut wr = enc.write_header().unwrap();
            wr.write_image_data(&[0xff, 0xff, 0x00, 0x00]).unwrap();
            wr.finish().unwrap();
        }
        assert_eq!(png_to_rgba(&out).unwrap().px, vec![255, 255, 255, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn gate_ignores_own_set_and_retries() {
        let t0 = Instant::now();
        let mut g = Gate::new(10);
        assert!(!g.should_read(10, t0), "처음 내용은 돌려주지 않는다");
        assert!(g.should_read(11, t0), "사용자가 복사함");
        g.read_done(11);
        assert!(!g.should_read(11, t0), "같은 순번은 한 번만");

        // 우리가 넣은 것은 읽지 않는다.
        g.after_set(13);
        assert!(!g.should_read(13, t0));
        assert!(g.should_read(14, t0), "그 뒤 사용자가 복사하면 읽는다");
        g.read_done(14);

        // 열기 실패: 잠깐 기다린 뒤 다시.
        assert!(g.should_read(15, t0));
        g.open_failed(15, t0);
        assert!(!g.should_read(15, t0 + Duration::from_millis(10)));
        assert!(g.should_read(15, t0 + RETRY_GAP));
        g.read_done(15);
        assert!(!g.should_read(15, t0 + RETRY_GAP * 2));

        // 계속 잠겨 있으면 포기한다.
        let mut t = t0;
        for _ in 0..MAX_TRIES {
            assert!(g.should_read(16, t));
            g.open_failed(16, t);
            t += RETRY_GAP;
        }
        assert!(!g.should_read(16, t + RETRY_GAP), "포기한 바뀜은 다시 보지 않는다");
        assert!(g.should_read(17, t), "다음 바뀜은 본다");
    }

    #[test]
    fn utf16_text_stops_at_nul_and_keeps_newlines() {
        let s = "가나\r\nab\n";
        let mut b: Vec<u8> = s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        b.extend_from_slice(&[0, 0, 0x41, 0]);
        assert_eq!(utf16_bytes_to_string(&b), s);
        assert_eq!(convert_raw(Raw::Text(vec![0, 0])), None);
    }

    /// 4K 화면 크기 그림의 변환 시간을 잰다(정확한 수치가 필요할 때만).
    #[test]
    #[ignore]
    fn bench_4k_dib_png() {
        let img = sample(3840, 2160, false);
        let dib = rgba_to_dib(&img);
        let t = Instant::now();
        let png = dib_to_png(&dib).unwrap();
        let enc = t.elapsed();
        let t = Instant::now();
        let back = png_to_dib(&png).unwrap();
        let dec = t.elapsed();
        assert_eq!(back.len(), dib.len());
        println!("4K: DIB {}바이트 -> PNG {}바이트 {enc:?}, PNG -> DIB {dec:?}", dib.len(), png.len());
    }

    // -----------------------------------------------------------------------
    // 실제 클립보드 시험(사용자 클립보드를 잠깐 바꾼다). `cargo test clip::tests::real_clipboard -- --ignored`
    // 시작할 때 클립보드의 모든 메모리 형식을 저장했다가 끝에(실패해도) 되돌린다.
    // -----------------------------------------------------------------------

    struct Snapshot(Vec<(u32, Vec<u8>)>);

    /// 메모리(HGLOBAL)가 아닌 핸들 형식: 비트맵, 메타파일, 팔레트, 소유자 그리기, 개인/GDI 형식.
    fn is_handle_format(f: u32) -> bool {
        matches!(f, 2 | 3 | 9 | 14 | 0x80 | 0x82 | 0x83 | 0x8e) || (0x200..=0x3ff).contains(&f)
    }

    fn snapshot() -> Snapshot {
        use windows::Win32::System::DataExchange::EnumClipboardFormats;
        let _g = OpenGuard::open_retry(50).expect("클립보드를 열지 못함");
        let mut out = Vec::new();
        let mut f = 0;
        loop {
            f = unsafe { EnumClipboardFormats(f) };
            if f == 0 {
                break;
            }
            if is_handle_format(f) {
                continue;
            }
            if let Some(b) = unsafe { global_bytes(f, 1 << 30) } {
                out.push((f, b));
            }
        }
        Snapshot(out)
    }

    fn restore(s: &Snapshot) {
        let _g = OpenGuard::open_retry(50).expect("클립보드를 열지 못함");
        unsafe {
            EmptyClipboard().unwrap();
            for (f, b) in &s.0 {
                let _ = put_global(*f, b);
            }
        }
    }

    struct RestoreOnDrop(Snapshot);
    impl Drop for RestoreOnDrop {
        fn drop(&mut self) {
            restore(&self.0);
        }
    }

    fn kind(d: &Option<ClipData>) -> String {
        match d {
            None => "없음".into(),
            Some(ClipData::Text(s)) => format!("글자 {}바이트", s.len()),
            Some(ClipData::ImagePng(b)) => format!("그림 PNG {}바이트", b.len()),
            Some(ClipData::Files(f)) => format!("파일 {}개", f.len()),
        }
    }

    #[test]
    #[ignore]
    fn real_clipboard() {
        let mut probe = ClipWatcher::new();
        let before = probe.read_now();
        let snap = snapshot();
        let formats_before: Vec<u32> = snap.0.iter().map(|x| x.0).collect();
        println!("시작 전 클립보드: {} (메모리 형식 {}개 저장)", kind(&before), formats_before.len());
        let guard = RestoreOnDrop(snap);

        let mut w = ClipWatcher::new();
        assert_eq!(w.poll(), None, "새로 만든 직후는 아무것도 돌려주지 않음");

        // 1) 글자 왕복(줄바꿈 그대로) + set 직후 poll은 None.
        let text = "스카이레인 clipfile 시험\r\n둘째 줄\n셋째\ttab";
        w.set(&ClipData::Text(text.into())).unwrap();
        assert_eq!(w.poll(), None, "set 직후 poll은 None");
        assert_eq!(ClipWatcher::new().read_now(), Some(ClipData::Text(text.into())), "글자 왕복");
        println!("글자 왕복 통과");

        // 2) 그림 왕복. 다른 감시자(상대 쪽 같은 것)는 바뀜을 본다.
        let img = sample(33, 17, true);
        let png = rgba_to_png(&img).unwrap();
        let mut other = ClipWatcher::new();
        w.set(&ClipData::ImagePng(png.clone())).unwrap();
        assert_eq!(w.poll(), None, "그림 set 직후 poll은 None");
        let got = other.poll().expect("다른 감시자는 그림을 봄");
        let ClipData::ImagePng(got_png) = got else { panic!("그림이 아님: {got:?}") };
        assert_eq!(png_to_rgba(&got_png).unwrap(), img, "그림 왕복(PNG 형식)");
        {
            let g = OpenGuard::open_retry(50).unwrap();
            let dib = unsafe { global_bytes(CF_DIB.0 as u32, 1 << 30) }.expect("CF_DIB 있음");
            let v5 = unsafe { global_bytes(CF_DIBV5.0 as u32, 1 << 30) };
            drop(g);
            assert_eq!(dib_to_rgba(&dib).unwrap(), img, "그림 왕복(CF_DIB)");
            // 시스템이 만들어 준 CF_DIBV5도 풀리는지(알파는 시스템 변환에 따라 다를 수 있어 크기만 비교).
            if let Some(v5) = v5 {
                let r = dib_to_rgba(&v5).unwrap();
                assert_eq!((r.w, r.h), (33, 17));
                let same_rgb = r.px.chunks_exact(4).zip(img.px.chunks_exact(4)).all(|(a, b)| a[..3] == b[..3]);
                println!("시스템 CF_DIBV5 머리 {}바이트, 풀기 성공, 색 같음 {same_rgb}", rd_u32(&v5, 0));
            }
        }
        println!("그림 왕복 통과");

        // 3) 다른 프로그램(PowerShell)이 바꾼 것을 poll이 한 번 알아챈다.
        assert_eq!(w.poll(), None);
        let marker = "skylane-clipfile-ps-시험";
        let script = std::env::temp_dir().join(format!("clipfile_ps_{}.ps1", std::process::id()));
        // PowerShell 5.1은 BOM 있는 UTF-8 스크립트를 UTF-8로 읽는다.
        let body = format!("\u{feff}Set-Clipboard -Value '{marker}'\r\n");
        std::fs::write(&script, body.as_bytes()).unwrap();
        let st = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .status()
            .unwrap();
        let _ = std::fs::remove_file(&script);
        assert!(st.success());
        let t0 = Instant::now();
        let mut seen = Vec::new();
        while t0.elapsed() < Duration::from_secs(3) {
            if let Some(d) = w.poll() {
                seen.push(d);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let kinds: Vec<String> = seen.iter().map(|d| kind(&Some(d.clone()))).collect();
        println!("PowerShell 뒤 poll 결과 {}개: {kinds:?}", seen.len());
        assert_eq!(seen.len(), 1, "한 번만 알아챈다");
        match &seen[0] {
            ClipData::Text(s) => assert_eq!(s.trim_end(), marker),
            o => panic!("글자가 아님: {o:?}"),
        }

        // 4) Files는 넣지 않고 Ok.
        w.set(&ClipData::Files(vec![PathBuf::from("C:/없는/파일.txt")])).unwrap();
        assert!(matches!(ClipWatcher::new().read_now(), Some(ClipData::Text(_))), "파일 set은 무시");

        // 되돌리고 확인.
        drop(guard);
        let after = ClipWatcher::new().read_now();
        let snap_after = snapshot();
        let formats_after: Vec<u32> = snap_after.0.iter().map(|x| x.0).collect();
        println!("되돌린 뒤 클립보드: {} (메모리 형식 {}개)", kind(&after), formats_after.len());
        assert_eq!(after, before, "사용자 클립보드가 원래대로");
        for f in &formats_before {
            assert!(formats_after.contains(f), "형식 {f}이 되돌아옴");
        }
        println!("사용자 클립보드 되돌림 확인: 같음");
    }
}
