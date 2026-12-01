//! 화면 캡처: DXGI Desktop Duplication으로 모니터 한 대, 또는 모든 모니터를 합친 화면을 BGRA 버퍼로 가져온다.
//!
//! 주의: Desktop Duplication 이미지는 마우스 커서를 포함하지 않는다.
//!
//! 모든 모니터: 모니터마다 따로 화면을 복제하고, 가상 데스크톱 배치대로 한 장(빈 곳은 검정)에 붙인다.
//! 모니터가 서로 다른 그래픽카드에 붙어 있어도 된다(모니터마다 자기 그래픽카드의 장치를 쓴다).

use crate::ctrl::Target;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HMODULE, LUID, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1,
    IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

/// `monitor` 번호 자리에 이 값을 주면 모든 모니터를 합쳐 잡는다(제어 메시지의 Target::All 표기 0xff와 같다).
pub const ALL_MONITORS: usize = 255;

/// 캡처 대상 모니터 한 대의 정보.
#[derive(Clone, Debug)]
pub struct MonitorInfo {
    pub index: usize,
    /// 장치 이름(예: \\.\DISPLAY1).
    pub name: String,
    /// 사람이 읽는 이름(예: LG FULL HD). 모니터가 알려 주지 않으면 "모니터 N".
    pub label: String,
    /// 가상 데스크톱 좌표계에서의 위치(물리 픽셀).
    pub rect: RECT,
    pub primary: bool,
    /// 화면을 90도나 270도 돌려 놓았는가(세로 모니터). 복제한 그림은 돌아가 있지 않아서 아직 잡지 못한다.
    pub rotated: bool,
}

impl MonitorInfo {
    pub fn width(&self) -> u32 {
        (self.rect.right - self.rect.left) as u32
    }
    pub fn height(&self) -> u32 {
        (self.rect.bottom - self.rect.top) as u32
    }
}

/// 무엇을 잡을지(내부용). `Target`과 달리 "주 모니터"를 따로 가진다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Primary,
    Index(usize),
    All,
}

impl Pick {
    /// 명령줄의 `--monitor` 값. None이면 주 모니터, `ALL_MONITORS`(255)면 모든 모니터.
    pub fn from_option(monitor: Option<usize>) -> Pick {
        match monitor {
            None => Pick::Primary,
            Some(ALL_MONITORS) => Pick::All,
            Some(i) => Pick::Index(i),
        }
    }
    pub fn from_target(t: Target) -> Pick {
        match t {
            Target::All => Pick::All,
            Target::Monitor(i) => Pick::from_option(Some(i as usize)),
        }
    }
}

/// 출력 목록에서 고른 것만 남긴다(순서는 번호 순).
pub fn select<T>(list: Vec<(T, MonitorInfo)>, pick: Pick) -> Result<Vec<(T, MonitorInfo)>> {
    if list.is_empty() {
        bail!("데스크톱에 연결된 모니터를 찾지 못했습니다");
    }
    match pick {
        Pick::All => Ok(list),
        Pick::Index(i) => {
            let one = list.into_iter().find(|(_, m)| m.index == i).ok_or_else(|| anyhow!("모니터 {}번이 없습니다", i))?;
            Ok(vec![one])
        }
        Pick::Primary => {
            let pos = list.iter().position(|(_, m)| m.primary).unwrap_or(0);
            Ok(vec![list.into_iter().nth(pos).unwrap()])
        }
    }
}

/// 여러 모니터를 한 장에 붙이는 배치.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// 모든 모니터를 감싸는 사각형(가상 데스크톱 좌표).
    pub bounds: RECT,
    /// 모니터마다 합친 화면 안에서 왼쪽 위 자리(픽셀). 입력 순서와 같다.
    pub at: Vec<(u32, u32)>,
}

impl Layout {
    pub fn width(&self) -> usize {
        (self.bounds.right - self.bounds.left) as usize
    }
    pub fn height(&self) -> usize {
        (self.bounds.bottom - self.bounds.top) as usize
    }
}

/// 모니터 사각형들로 배치를 만든다. 주 모니터보다 왼쪽이나 위에 있는(음수 좌표) 모니터도 된다.
pub fn layout(rects: &[RECT]) -> Layout {
    let mut b = rects.first().copied().unwrap_or_default();
    for r in rects {
        b.left = b.left.min(r.left);
        b.top = b.top.min(r.top);
        b.right = b.right.max(r.right);
        b.bottom = b.bottom.max(r.bottom);
    }
    let at = rects.iter().map(|r| ((r.left - b.left) as u32, (r.top - b.top) as u32)).collect();
    Layout { bounds: b, at }
}

/// 합친 화면 전체를 나타내는 모니터 정보(이름 "모든 모니터", 번호 `ALL_MONITORS`).
pub fn all_info(bounds: RECT) -> MonitorInfo {
    MonitorInfo {
        index: ALL_MONITORS,
        name: "모든 모니터".into(),
        label: "모든 모니터".into(),
        rect: bounds,
        primary: false,
        rotated: false,
    }
}

/// 고른 모니터 가운데 돌려 놓은 것이 있으면 분명한 오류를 낸다(잡으면 크기가 맞지 않아 계속 실패하기 때문).
pub fn check_rotation(chosen: &[&MonitorInfo]) -> Result<()> {
    if let Some(m) = chosen.iter().find(|m| m.rotated) {
        bail!("{}은(는) 화면을 세로로 돌려 놓아서 아직 잡을 수 없습니다(가로 방향 모니터만 됩니다)", m.label);
    }
    Ok(())
}

/// 원본 한 장(`src`, 줄 간격 `pitch` 바이트, w x h)을 합친 화면(`dst`, 가로 `dst_w`)의 `at` 자리에 복사한다.
pub fn blit(dst: &mut [u8], dst_w: usize, at: (usize, usize), src: &[u8], pitch: usize, w: usize, h: usize) {
    let (ax, ay) = at;
    let dst_h = dst.len() / (dst_w * 4).max(1);
    let w = w.min(dst_w.saturating_sub(ax));
    let h = h.min(dst_h.saturating_sub(ay));
    for y in 0..h {
        let d = ((ay + y) * dst_w + ax) * 4;
        dst[d..d + w * 4].copy_from_slice(&src[y * pitch..y * pitch + w * 4]);
    }
}

// ---- 모니터 이름(QueryDisplayConfig) ----
// windows 크레이트의 Win32_Devices_Display 기능이 켜져 있지 않아 필요한 것만 직접 선언한다(user32.dll).

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PathInfo {
    // DISPLAYCONFIG_PATH_SOURCE_INFO
    src_adapter: LUID,
    src_id: u32,
    src_mode_idx: u32,
    src_status: u32,
    // DISPLAYCONFIG_PATH_TARGET_INFO
    tgt_adapter: LUID,
    tgt_id: u32,
    tgt_mode_idx: u32,
    tgt_tech: u32,
    tgt_rotation: u32,
    tgt_scaling: u32,
    tgt_refresh: [u32; 2],
    tgt_scanline: u32,
    tgt_available: i32,
    tgt_status: u32,
    flags: u32,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct ModeInfo([u8; 64]);

#[repr(C)]
#[derive(Clone, Copy)]
struct DeviceInfoHeader {
    ty: u32,
    size: u32,
    adapter: LUID,
    id: u32,
}

#[repr(C)]
struct SourceName {
    header: DeviceInfoHeader,
    gdi_name: [u16; 32],
}

#[repr(C)]
struct TargetName {
    header: DeviceInfoHeader,
    flags: u32,
    tech: u32,
    edid_maker: u16,
    edid_product: u16,
    connector: u32,
    friendly: [u16; 64],
    path: [u16; 128],
}

const QDC_ONLY_ACTIVE_PATHS: u32 = 2;
const GET_SOURCE_NAME: u32 = 1;
const GET_TARGET_NAME: u32 = 2;

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDisplayConfigBufferSizes(flags: u32, paths: *mut u32, modes: *mut u32) -> i32;
    fn QueryDisplayConfig(
        flags: u32,
        paths: *mut u32,
        path_array: *mut PathInfo,
        modes: *mut u32,
        mode_array: *mut ModeInfo,
        topology: *mut u32,
    ) -> i32;
    fn DisplayConfigGetDeviceInfo(packet: *mut DeviceInfoHeader) -> i32;
}

fn wide(s: &[u16]) -> String {
    let len = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..len]).trim().to_string()
}

/// 장치 이름(\\.\DISPLAY1)마다 모니터가 알려 준 이름(예: LG FULL HD). 못 얻으면 비어 있다.
fn friendly_names() -> HashMap<String, String> {
    let mut out = HashMap::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != 0 {
            return out;
        }
        let mut paths = vec![PathInfo::default(); np as usize];
        let mut modes = vec![ModeInfo([0; 64]); nm as usize];
        let r = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        );
        if r != 0 {
            return out;
        }
        paths.truncate(np as usize);
        for p in &paths {
            let mut src = SourceName {
                header: DeviceInfoHeader {
                    ty: GET_SOURCE_NAME,
                    size: std::mem::size_of::<SourceName>() as u32,
                    adapter: p.src_adapter,
                    id: p.src_id,
                },
                gdi_name: [0; 32],
            };
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            let mut tgt = TargetName {
                header: DeviceInfoHeader {
                    ty: GET_TARGET_NAME,
                    size: std::mem::size_of::<TargetName>() as u32,
                    adapter: p.tgt_adapter,
                    id: p.tgt_id,
                },
                flags: 0,
                tech: 0,
                edid_maker: 0,
                edid_product: 0,
                connector: 0,
                friendly: [0; 64],
                path: [0; 128],
            };
            if DisplayConfigGetDeviceInfo(&mut tgt.header) != 0 {
                continue;
            }
            let name = wide(&tgt.friendly);
            if !name.is_empty() {
                // 복제 모드(한 출력에 모니터 여럿)면 처음 것을 쓴다.
                out.entry(wide(&src.gdi_name)).or_insert(name);
            }
        }
    }
    out
}

/// 모니터 이름을 붙인다. 이름이 없으면 "모니터 N"(N = 번호 + 1), 같은 이름이 여럿이면 뒤에 "(N)"을 붙여 구별한다.
pub fn assign_labels(found: &[Option<String>]) -> Vec<String> {
    let mut labels: Vec<String> = found
        .iter()
        .enumerate()
        .map(|(i, n)| n.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("모니터 {}", i + 1)))
        .collect();
    let copy = labels.clone();
    for (i, l) in labels.iter_mut().enumerate() {
        if copy.iter().filter(|o| *o == l).count() > 1 {
            *l = format!("{l} ({})", i + 1);
        }
    }
    labels
}

pub(crate) fn enum_outputs() -> Result<Vec<(IDXGIAdapter1, IDXGIOutput, MonitorInfo)>> {
    let mut out = Vec::new();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            ai += 1;
            let mut oi = 0;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                oi += 1;
                let desc = output.GetDesc().context("IDXGIOutput::GetDesc")?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let name = wide(&desc.DeviceName);
                let rect = desc.DesktopCoordinates;
                // DXGI_MODE_ROTATION: 2 = 90도, 4 = 270도.
                let rotated = matches!(desc.Rotation.0, 2 | 4);
                let info = MonitorInfo {
                    index: out.len(),
                    name,
                    label: String::new(),
                    rect,
                    primary: rect.left == 0 && rect.top == 0,
                    rotated,
                };
                out.push((adapter.clone(), output, info));
            }
        }
    }
    let names = friendly_names();
    let found: Vec<Option<String>> = out.iter().map(|(_, _, m)| names.get(&m.name).cloned()).collect();
    for ((_, _, m), label) in out.iter_mut().zip(assign_labels(&found)) {
        m.label = label;
    }
    Ok(out)
}

/// 연결된 모니터 목록.
pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
    Ok(enum_outputs()?.into_iter().map(|(_, _, m)| m).collect())
}

/// 그래픽카드 번호(LUID)를 비교할 수 있는 값으로.
pub fn luid_key(l: LUID) -> i64 {
    ((l.HighPart as i64) << 32) | l.LowPart as i64
}

// ---- 시험 무늬 ----

/// 환경변수 SKYLANE_TEST_PATTERN=1이면 화면 대신 계속 바뀌는 무늬를 보낸다(전송 프레임 수 측정용).
pub fn test_pattern_enabled() -> bool {
    std::env::var("SKYLANE_TEST_PATTERN").is_ok_and(|v| v.trim() == "1")
}

/// 시험 무늬가 새 프레임을 내는 간격(240Hz 화면처럼 쉬지 않고 바뀐다).
pub const PATTERN_INTERVAL: Duration = Duration::from_micros(4167);

fn xorshift(seed: u64) -> impl FnMut() -> u64 {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    }
}

/// 128x128 칸마다 바탕색이 무작위이고 픽셀마다 약한 잡음이 얹힌 무늬(BGRA, 빈틈없이 가로 w).
pub fn pattern_fill(buf: &mut [u8], w: usize, seed: u64) {
    let mut next = xorshift(seed);
    let mut base = vec![0u64; w.div_ceil(128)];
    for (y, line) in buf.chunks_exact_mut(w * 4).enumerate() {
        if y % 128 == 0 {
            base.iter_mut().for_each(|b| *b = next());
        }
        let mut noise = 0u64;
        for (x, px) in line.chunks_exact_mut(4).enumerate() {
            if x % 4 == 0 {
                noise = next();
            }
            let b = base[x / 128];
            let n = noise >> ((x % 4) * 12);
            // 바탕색은 32~223, 잡음은 0~7.
            px[0] = (32 + (b & 0xbf) as u8).wrapping_add((n & 7) as u8);
            px[1] = (32 + ((b >> 8) & 0xbf) as u8).wrapping_add(((n >> 4) & 7) as u8);
            px[2] = (32 + ((b >> 16) & 0xbf) as u8).wrapping_add(((n >> 8) & 7) as u8);
            px[3] = 255;
        }
    }
}

/// `frame`번째 시험 프레임에서 바꿀 작은 영역: (x, y, 가로, 세로, BGRA 픽셀). 화면 위를 움직이는 잡음 상자다.
pub fn pattern_block(frame: u64, w: usize, h: usize) -> (usize, usize, usize, usize, Vec<u8>) {
    let (bw, bh) = (256.min(w), 256.min(h));
    let x = (frame as usize).wrapping_mul(97) % (w - bw + 1);
    let y = (frame as usize).wrapping_mul(57) % (h - bh + 1);
    let mut buf = vec![0u8; bw * bh * 4];
    pattern_fill(&mut buf, bw, frame.wrapping_add(1_000_003));
    (x, y, bw, bh, buf)
}

/// 시험 무늬의 진행 상태.
pub struct Pattern {
    pub frame: u64,
    pub last: Option<Instant>,
}

impl Pattern {
    pub fn new_if_enabled() -> Option<Pattern> {
        if test_pattern_enabled() {
            println!("시험 무늬 모드(SKYLANE_TEST_PATTERN=1): 화면 대신 계속 바뀌는 무늬를 보냅니다");
            Some(Pattern { frame: 0, last: None })
        } else {
            None
        }
    }
    /// 다음 무늬 프레임 차례까지 최대 `timeout_ms` 기다린다. 차례가 되면 true.
    pub fn wait_turn(&mut self, timeout_ms: u32) -> bool {
        if let Some(last) = self.last {
            let rest = PATTERN_INTERVAL.saturating_sub(last.elapsed());
            let limit = Duration::from_millis(timeout_ms as u64);
            if rest > limit {
                std::thread::sleep(limit);
                return false;
            }
            std::thread::sleep(rest);
        }
        self.last = Some(Instant::now());
        self.frame += 1;
        true
    }
}

// ---- CPU 경로 캡처 ----

/// 모니터 한 대의 화면 복제.
struct Part {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    info: MonitorInfo,
    at: (usize, usize),
    has_frame: bool,
}

pub struct Capturer {
    parts: Vec<Part>,
    /// 잡는 대상. 모든 모니터면 합친 사각형과 이름 "모든 모니터"(번호 `ALL_MONITORS`).
    pub monitor: MonitorInfo,
    all: bool,
    w: usize,
    h: usize,
    /// 마지막으로 받은 화면(BGRA, 빈틈없이 width*height*4 바이트).
    frame: Vec<u8>,
    has_frame: bool,
    next_wait: usize,
    pattern: Option<Pattern>,
}

/// `grab`의 결과.
pub enum Grab {
    /// 새 화면이 왔다.
    New,
    /// 화면에 변화가 없어 이전 화면을 그대로 쓴다.
    Unchanged,
}

impl Part {
    fn new(adapter: &IDXGIAdapter1, output: IDXGIOutput, info: MonitorInfo, at: (usize, usize)) -> Result<Self> {
        let mut device = None;
        let mut ctx = None;
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .context("D3D11CreateDevice")?;
        }
        let device = device.ok_or_else(|| anyhow!("D3D11 장치를 만들지 못했습니다"))?;
        let ctx = ctx.ok_or_else(|| anyhow!("D3D11 컨텍스트를 만들지 못했습니다"))?;
        let output: IDXGIOutput1 = output.cast().context("IDXGIOutput1")?;
        let mut part = Part { device, ctx, output, dup: None, staging: None, info, at, has_frame: false };
        part.reopen()?;
        Ok(part)
    }

    fn reopen(&mut self) -> Result<()> {
        self.dup = None;
        let dup = unsafe { self.output.DuplicateOutput(&self.device) }
            .context("DuplicateOutput (다른 프로그램이 전체 화면 독점 중이거나 잠금 화면일 수 있습니다)")?;
        self.dup = Some(dup);
        Ok(())
    }

    /// 새 화면이 와서 `frame`에 붙였으면 true.
    fn poll(&mut self, timeout_ms: u32, frame: &mut [u8], frame_w: usize) -> Result<bool> {
        if self.dup.is_none() {
            self.reopen()?;
        }
        let dup = self.dup.clone().unwrap();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                // 해상도 변경, 잠금 화면 전환 등. 다음 호출에서 다시 연다.
                self.dup = None;
                return Ok(false);
            }
            Err(e) => return Err(e).context("AcquireNextFrame"),
        }
        // 화면 내용 변화 없이 마우스만 움직인 경우(LastPresentTime == 0)는 변화 없음으로 본다. 복사도 하지 않는다.
        let pointer_only = info.LastPresentTime == 0 && self.has_frame;
        let result = if pointer_only { Ok(()) } else { self.copy_out(resource, frame, frame_w) };
        unsafe {
            let _ = dup.ReleaseFrame();
        }
        result?;
        if pointer_only {
            return Ok(false);
        }
        self.has_frame = true;
        Ok(true)
    }

    fn copy_out(&mut self, resource: Option<IDXGIResource>, frame: &mut [u8], frame_w: usize) -> Result<()> {
        let resource = resource.ok_or_else(|| anyhow!("프레임 리소스가 없습니다"))?;
        let tex: ID3D11Texture2D = resource.cast().context("ID3D11Texture2D")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        if desc.Width != self.info.width() || desc.Height != self.info.height() {
            bail!("캡처 크기가 바뀌었습니다: {}x{}", desc.Width, desc.Height);
        }
        if self.staging.is_none() {
            let sdesc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            unsafe { self.device.CreateTexture2D(&sdesc, None, Some(&mut staging)) }.context("CreateTexture2D(staging)")?;
            self.staging = staging;
        }
        let staging = self.staging.clone().unwrap();
        unsafe {
            self.ctx.CopyResource(&staging, &tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).context("Map(staging)")?;
            let w = desc.Width as usize;
            let h = desc.Height as usize;
            let pitch = mapped.RowPitch as usize;
            let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (h - 1) + w * 4);
            blit(frame, frame_w, self.at, src, pitch, w, h);
            self.ctx.Unmap(&staging, 0);
        }
        Ok(())
    }
}

impl Capturer {
    /// `monitor`가 None이면 주 모니터, `ALL_MONITORS`(255)면 모든 모니터를 합쳐 잡는다.
    pub fn new(monitor: Option<usize>) -> Result<Self> {
        Self::open(Pick::from_option(monitor))
    }

    pub fn open(pick: Pick) -> Result<Self> {
        let outputs = enum_outputs()?.into_iter().map(|(a, o, m)| ((a, o), m)).collect();
        let chosen = select(outputs, pick)?;
        check_rotation(&chosen.iter().map(|(_, m)| m).collect::<Vec<_>>())?;
        let rects: Vec<RECT> = chosen.iter().map(|(_, m)| m.rect).collect();
        let lay = layout(&rects);
        let all = pick == Pick::All;
        let monitor = if all { all_info(lay.bounds) } else { chosen[0].1.clone() };
        let (w, h) = (lay.width(), lay.height());
        let mut parts = Vec::new();
        for (((adapter, output), info), at) in chosen.into_iter().zip(lay.at.iter()) {
            let label = info.label.clone();
            parts.push(Part::new(&adapter, output, info, (at.0 as usize, at.1 as usize)).with_context(|| label)?);
        }
        Ok(Capturer {
            parts,
            monitor,
            all,
            w,
            h,
            frame: vec![0; w * h * 4],
            has_frame: false,
            next_wait: 0,
            pattern: Pattern::new_if_enabled(),
        })
    }

    pub fn target(&self) -> Target {
        if self.all { Target::All } else { Target::Monitor(self.monitor.index as u8) }
    }
    /// 합친 화면의 가로(모니터 하나면 그 모니터).
    pub fn width(&self) -> u32 {
        self.w as u32
    }
    pub fn height(&self) -> u32 {
        self.h as u32
    }
    /// 마지막 화면. `grab`이 한 번이라도 New를 돌려준 뒤에 의미가 있다.
    pub fn frame(&self) -> &[u8] {
        &self.frame
    }
    pub fn has_frame(&self) -> bool {
        self.has_frame
    }

    /// 최대 `timeout_ms` 동안 새 화면을 기다린다. 모든 모니터를 잡을 때는 어느 모니터든 새 화면이 오면 New.
    pub fn grab(&mut self, timeout_ms: u32) -> Result<Grab> {
        if self.pattern.is_some() {
            return Ok(self.grab_pattern(timeout_ms));
        }
        let (fw, n) = (self.w, self.parts.len());
        if n == 1 {
            if self.parts[0].poll(timeout_ms, &mut self.frame, fw)? {
                self.has_frame = true;
                return Ok(Grab::New);
            }
            return Ok(Grab::Unchanged);
        }
        let mut new = false;
        for p in &mut self.parts {
            new |= p.poll(0, &mut self.frame, fw)?;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        while !new {
            let rest = deadline.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                break;
            }
            // 한꺼번에 기다릴 수 없어서 모니터를 돌아가며 짧게 기다린다.
            let i = self.next_wait % n;
            self.next_wait = self.next_wait.wrapping_add(1);
            let slice = (rest.as_millis() as u32).clamp(1, 2);
            new = self.parts[i].poll(slice, &mut self.frame, fw)?;
        }
        if new {
            self.has_frame = true;
            Ok(Grab::New)
        } else {
            Ok(Grab::Unchanged)
        }
    }

    fn grab_pattern(&mut self, timeout_ms: u32) -> Grab {
        let pat = self.pattern.as_mut().unwrap();
        let first = pat.last.is_none();
        if !pat.wait_turn(timeout_ms) {
            return Grab::Unchanged;
        }
        if first {
            pattern_fill(&mut self.frame, self.w, 1);
        }
        let (x, y, bw, bh, block) = pattern_block(pat.frame, self.w, self.h);
        blit(&mut self.frame, self.w, (x, y), &block, bw * 4, bw, bh);
        self.has_frame = true;
        Grab::New
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(l: i32, t: i32, w: i32, h: i32) -> RECT {
        RECT { left: l, top: t, right: l + w, bottom: t + h }
    }

    #[test]
    fn layout_side_by_side_with_negative_left() {
        // 주 모니터 1920x1080, 왼쪽에 조금 위로 올라간 2560x1440.
        let lay = layout(&[r(0, 0, 1920, 1080), r(-2560, -200, 2560, 1440)]);
        assert_eq!(lay.bounds, RECT { left: -2560, top: -200, right: 1920, bottom: 1240 });
        assert_eq!((lay.width(), lay.height()), (4480, 1440));
        assert_eq!(lay.at, vec![(2560, 200), (0, 0)]);
    }

    #[test]
    fn layout_single_is_identity() {
        let lay = layout(&[r(1920, 0, 3034, 1706)]);
        assert_eq!(lay.at, vec![(0, 0)]);
        assert_eq!((lay.width(), lay.height()), (3034, 1706));
    }

    #[test]
    fn layout_stacked_vertically() {
        let lay = layout(&[r(0, 0, 1920, 1080), r(0, 1080, 1280, 1024)]);
        assert_eq!((lay.width(), lay.height()), (1920, 2104));
        assert_eq!(lay.at, vec![(0, 0), (0, 1080)]);
    }

    #[test]
    fn blit_places_monitors_and_leaves_gaps_black() {
        // 가짜 두 모니터: 4x2(흰색)는 오른쪽, 2x3(빨강)은 왼쪽 아래로 내려가 있다.
        let lay = layout(&[r(0, 0, 4, 2), r(-2, 1, 2, 3)]);
        let (w, h) = (lay.width(), lay.height());
        assert_eq!((w, h), (6, 4));
        let mut frame = vec![0u8; w * h * 4];
        let white = vec![255u8; 4 * 2 * 4];
        let red: Vec<u8> = (0..2 * 3).flat_map(|_| [0u8, 0, 255, 255]).collect();
        // 원본의 줄 간격이 가로보다 큰 경우(실제 텍스처와 같다)도 시험한다.
        let mut red_pitched = vec![7u8; 3 * 16];
        for y in 0..3 {
            red_pitched[y * 16..y * 16 + 8].copy_from_slice(&red[y * 8..y * 8 + 8]);
        }
        let at0 = (lay.at[0].0 as usize, lay.at[0].1 as usize);
        let at1 = (lay.at[1].0 as usize, lay.at[1].1 as usize);
        blit(&mut frame, w, at0, &white, 16, 4, 2);
        blit(&mut frame, w, at1, &red_pitched, 16, 2, 3);
        let px = |x: usize, y: usize| &frame[(y * w + x) * 4..(y * w + x) * 4 + 4];
        assert_eq!(px(2, 0), &[255, 255, 255, 255]);
        assert_eq!(px(5, 1), &[255, 255, 255, 255]);
        assert_eq!(px(0, 1), &[0, 0, 255, 255]);
        assert_eq!(px(1, 3), &[0, 0, 255, 255]);
        // 빈 곳은 검정.
        assert_eq!(px(0, 0), &[0, 0, 0, 0]);
        assert_eq!(px(4, 3), &[0, 0, 0, 0]);
    }

    #[test]
    fn select_picks_primary_index_all() {
        let mk = |i: usize, primary: bool| MonitorInfo {
            index: i,
            name: format!("\\\\.\\DISPLAY{}", i + 1),
            label: String::new(),
            rect: r(i as i32 * 100, 0, 100, 100),
            primary,
            rotated: i == 5,
        };
        let list = || vec![((), mk(0, false)), ((), mk(1, true))];
        assert_eq!(select(list(), Pick::Primary).unwrap()[0].1.index, 1);
        assert_eq!(select(list(), Pick::Index(0)).unwrap()[0].1.index, 0);
        assert_eq!(select(list(), Pick::All).unwrap().len(), 2);
        assert!(select(list(), Pick::Index(5)).is_err());
        assert_eq!(Pick::from_target(Target::All), Pick::All);
        assert_eq!(Pick::from_target(Target::Monitor(1)), Pick::Index(1));
        assert_eq!(Pick::from_option(Some(ALL_MONITORS)), Pick::All);
        let (a, b) = (mk(0, true), mk(5, false));
        assert!(check_rotation(&[&a]).is_ok());
        assert!(check_rotation(&[&a, &b]).is_err());
    }

    #[test]
    fn labels_fall_back_and_disambiguate() {
        let got = assign_labels(&[Some("LG FULL HD".into()), None, Some("LG FULL HD".into()), Some(String::new())]);
        assert_eq!(got, vec!["LG FULL HD (1)", "모니터 2", "LG FULL HD (3)", "모니터 4"]);
        assert_eq!(assign_labels(&[Some("DELL U2720Q".into())]), vec!["DELL U2720Q"]);
    }

    #[test]
    fn display_config_struct_sizes() {
        assert_eq!(std::mem::size_of::<PathInfo>(), 72);
        assert_eq!(std::mem::size_of::<ModeInfo>(), 64);
        assert_eq!(std::mem::size_of::<SourceName>(), 84);
        assert_eq!(std::mem::size_of::<TargetName>(), 420);
    }

    #[test]
    fn pattern_block_moves_and_stays_inside() {
        let (w, h) = (3034, 1706);
        let a = pattern_block(1, w, h);
        let b = pattern_block(2, w, h);
        assert_ne!((a.0, a.1), (b.0, b.1));
        for f in 0..500 {
            let (x, y, bw, bh, buf) = pattern_block(f, w, h);
            assert!(x + bw <= w && y + bh <= h && buf.len() == bw * bh * 4);
        }
        // 화면이 상자보다 작아도 된다.
        let (x, y, bw, bh, _) = pattern_block(3, 100, 50);
        assert_eq!((x, y, bw, bh), (0, 0, 100, 50));
    }

    /// 실제 모니터 이름을 보여 준다(`cargo test --release -- --ignored real_monitor_names --nocapture`).
    #[test]
    #[ignore = "실제 모니터 정보를 읽는다"]
    fn real_monitor_names() {
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        for m in list_monitors().unwrap() {
            println!("{}: {} / {} {:?}", m.index, m.name, m.label, (m.rect.left, m.rect.top, m.width(), m.height()));
        }
    }
}
