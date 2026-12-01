//! GPU 경로의 호스트와 클라이언트가 함께 쓰는 것: Media Foundation 시작, D3D11 장치, 색 변환 설정, 작은 도우미.

use crate::capture::MonitorInfo;
use anyhow::{Context, Result, anyhow, bail};
use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use windows::Win32::Foundation::{HMODULE, RECT, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_STREAM, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Query, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
    ID3D11VideoProcessor, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601, DXGI_FORMAT,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice, IDXGIOutput};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIDeviceManager, IMFSample, MF_VERSION, MFCreateDXGIDeviceManager, MFSTARTUP_FULL, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{BOOL, GUID, Interface};

/// 이 스레드에서 COM을 쓸 수 있게 한다. 이미 다른 방식(STA)으로 초기화돼 있으면 그대로 둔다.
/// 짝이 되는 CoUninitialize는 부르지 않는다(스레드가 끝날 때까지 COM 객체를 쓰기 때문).
pub fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// Media Foundation을 프로세스에서 한 번 시작한다. 끝낼 때 MFShutdown은 부르지 않는다(프로세스 수명과 같다).
pub fn mf_startup() -> Result<()> {
    static STARTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    com_init();
    let r = STARTED.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| e.to_string()));
    match r {
        Ok(()) => Ok(()),
        Err(e) => bail!("Media Foundation을 시작하지 못했습니다: {e}"),
    }
}

/// 데스크톱에 연결된 출력 목록. `capture::list_monitors`와 같은 함수를 쓴다(번호와 이름이 같다).
pub fn enum_outputs() -> Result<Vec<(IDXGIAdapter1, IDXGIOutput, MonitorInfo)>> {
    crate::capture::enum_outputs()
}

/// 영상 처리를 쓸 수 있는 D3D11 장치를 만든다. `adapter`가 None이면 기본 그래픽카드.
/// Media Foundation이 다른 스레드에서 같은 장치를 쓰므로 다중 스레드 보호를 켠다.
pub fn create_device(adapter: Option<&IDXGIAdapter1>) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut ctx = None;
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    unsafe {
        match adapter {
            Some(a) => D3D11CreateDevice(
                a,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            ),
            None => D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            ),
        }
        .context("D3D11CreateDevice(영상 처리 지원)")?;
    }
    let device = device.ok_or_else(|| anyhow!("D3D11 장치를 만들지 못했습니다"))?;
    let ctx = ctx.ok_or_else(|| anyhow!("D3D11 컨텍스트를 만들지 못했습니다"))?;
    let mt: ID3D11Multithread = ctx.cast().context("ID3D11Multithread")?;
    unsafe {
        let _ = mt.SetMultithreadProtected(true);
    }
    Ok((device, ctx))
}

/// 장치가 올라가 있는 그래픽카드 이름.
pub fn adapter_name(device: &ID3D11Device) -> String {
    unsafe {
        let Ok(dxgi) = device.cast::<IDXGIDevice>() else { return String::new() };
        let Ok(adapter) = dxgi.GetAdapter() else { return String::new() };
        let Ok(desc) = adapter.GetDesc() else { return String::new() };
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        String::from_utf16_lossy(&desc.Description[..len])
    }
}

/// Media Foundation 변환기에 D3D11 장치를 넘겨줄 장치 관리자.
pub fn create_device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let mut token = 0u32;
    let mut mgr: Option<IMFDXGIDeviceManager> = None;
    unsafe {
        MFCreateDXGIDeviceManager(&mut token, &mut mgr).context("MFCreateDXGIDeviceManager")?;
        let mgr = mgr.ok_or_else(|| anyhow!("장치 관리자를 만들지 못했습니다"))?;
        mgr.ResetDevice(device, token).context("IMFDXGIDeviceManager::ResetDevice")?;
        Ok(mgr)
    }
}

pub fn variant_u32(v: u32) -> VARIANT {
    let mut var = VARIANT::default();
    unsafe {
        (*var.Anonymous.Anonymous).vt = VT_UI4;
        (*var.Anonymous.Anonymous).Anonymous.ulVal = v;
    }
    var
}

pub fn variant_bool(v: bool) -> VARIANT {
    let mut var = VARIANT::default();
    unsafe {
        (*var.Anonymous.Anonymous).vt = VT_BOOL;
        (*var.Anonymous.Anonymous).Anonymous.boolVal = VARIANT_BOOL(if v { -1 } else { 0 });
    }
    var
}

/// 가로, 세로처럼 32비트 값 둘을 64비트 속성 하나에 담는다(MFSetAttributeSize, MFSetAttributeRatio와 같다).
pub fn set_pair(attrs: &IMFAttributes, key: &GUID, hi: u32, lo: u32) -> Result<()> {
    unsafe { attrs.SetUINT64(key, ((hi as u64) << 32) | lo as u64) }.context("SetUINT64")?;
    Ok(())
}

pub fn get_pair(attrs: &IMFAttributes, key: &GUID) -> Option<(u32, u32)> {
    let v = unsafe { attrs.GetUINT64(key) }.ok()?;
    Some(((v >> 32) as u32, v as u32))
}

/// ProcessOutput에 넘기는 구조체에서 샘플을 꺼낸다. 함께 온 이벤트 모음은 여기서 놓아 준다.
pub fn take_output(buf: &mut windows::Win32::Media::MediaFoundation::MFT_OUTPUT_DATA_BUFFER) -> Option<IMFSample> {
    unsafe {
        let _ = ManuallyDrop::take(&mut buf.pEvents);
        ManuallyDrop::take(&mut buf.pSample)
    }
}

/// 화면(RGB)과 영상(YCbCr) 사이의 색 변환 약속. 인코더 쪽과 디코더 쪽이 같은 함수를 쓴다.
///
/// YCbCr 쪽은 BT.601 제한 범위(16~235)다. 기존 소프트웨어 경로(OpenH264 변환과 `codec::yuv_to_rgb`)가
/// 같은 식을 쓰므로, 한쪽만 GPU 경로여도 색이 맞는다. RGB 쪽은 전체 범위(0~255).
/// `to_yuv`가 참이면 RGB -> YCbCr(호스트), 거짓이면 YCbCr -> RGB(클라이언트).
pub fn set_vp_colors(vctx: &ID3D11VideoContext, vp: &ID3D11VideoProcessor, to_yuv: bool) {
    // 옛 방식의 비트 묶음: Usage(1비트) | RGB_Range(1비트, 0 = 전체) | YCbCr_Matrix(1비트, 0 = BT.601)
    // | YCbCr_xvYCC(1비트) | Nominal_Range(2비트, 1 = 16~235, 2 = 0~255)
    let rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
    let yuv = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 };
    let (input, output) = if to_yuv { (rgb, yuv) } else { (yuv, rgb) };
    unsafe {
        vctx.VideoProcessorSetStreamColorSpace(vp, 0, &input);
        vctx.VideoProcessorSetOutputColorSpace(vp, &output);
        // 새 방식(Windows 10 이상)이 있으면 그쪽으로 한 번 더 못박는다. 드라이버가 옛 방식을 다르게 읽는 경우가 있다.
        if let Ok(v1) = vctx.cast::<ID3D11VideoContext1>() {
            let rgb = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
            let yuv = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601;
            let (input, output) = if to_yuv { (rgb, yuv) } else { (yuv, rgb) };
            v1.VideoProcessorSetStreamColorSpace1(vp, 0, input);
            v1.VideoProcessorSetOutputColorSpace1(vp, output);
        }
        // 드라이버가 임의로 넣는 화질 보정(잡음 제거, 선명하게 등)을 끈다. 색이 달라지고 지연이 늘 수 있다.
        vctx.VideoProcessorSetStreamAutoProcessingMode(vp, 0, false);
    }
}

/// 비디오 프로세서로 입력 한 장을 출력에 그린다.
pub fn vp_blt(
    vctx: &ID3D11VideoContext,
    vp: &ID3D11VideoProcessor,
    input: &ID3D11VideoProcessorInputView,
    output: &ID3D11VideoProcessorOutputView,
) -> Result<()> {
    // 구조체가 참조 수를 올리지 않고 포인터만 빌려 쓴다(ManuallyDrop이라 놓을 때도 건드리지 않는다).
    let stream = D3D11_VIDEO_PROCESSOR_STREAM {
        Enable: BOOL(1),
        pInputSurface: unsafe { std::mem::transmute_copy(input) },
        ..Default::default()
    };
    unsafe { vctx.VideoProcessorBlt(vp, output, 0, std::slice::from_ref(&stream)) }.context("VideoProcessorBlt")?;
    Ok(())
}

pub fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}

pub fn texture_desc(w: u32, h: u32, format: DXGI_FORMAT, bind: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

pub fn create_texture(device: &ID3D11Device, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
    let mut tex = None;
    unsafe { device.CreateTexture2D(desc, None, Some(&mut tex)) }
        .with_context(|| format!("CreateTexture2D({}x{}, 형식 {})", desc.Width, desc.Height, desc.Format.0))?;
    tex.ok_or_else(|| anyhow!("텍스처를 만들지 못했습니다"))
}

/// BGRA 텍스처를 CPU로 읽어 0x00RRGGBB 픽셀로 돌려준다(시험용. 느리다).
pub fn read_bgra(device: &ID3D11Device, ctx: &ID3D11DeviceContext, tex: &ID3D11Texture2D) -> Result<(usize, usize, Vec<u32>)> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        bail!("BGRA 텍스처가 아닙니다(형식 {})", desc.Format.0);
    }
    let mut sdesc = texture_desc(desc.Width, desc.Height, desc.Format, 0);
    sdesc.Usage = D3D11_USAGE_STAGING;
    sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    let staging = create_texture(device, &sdesc)?;
    let (w, h) = (desc.Width as usize, desc.Height as usize);
    let mut out = vec![0u32; w * h];
    unsafe {
        ctx.CopyResource(&staging, tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).context("Map(staging)")?;
        let pitch = mapped.RowPitch as usize;
        let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (h - 1) + w * 4);
        for y in 0..h {
            let row = &src[y * pitch..y * pitch + w * 4];
            for (x, px) in row.chunks_exact(4).enumerate() {
                out[y * w + x] = ((px[2] as u32) << 16) | ((px[1] as u32) << 8) | px[0] as u32;
            }
        }
        ctx.Unmap(&staging, 0);
    }
    Ok((w, h, out))
}

/// 지금까지 넘긴 GPU 명령이 실제로 끝날 때까지 기다린다(측정용).
pub fn wait_gpu(device: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<()> {
    let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    let mut query: Option<ID3D11Query> = None;
    unsafe { device.CreateQuery(&desc, Some(&mut query)) }.context("CreateQuery")?;
    let query = query.ok_or_else(|| anyhow!("쿼리를 만들지 못했습니다"))?;
    let start = std::time::Instant::now();
    unsafe {
        ctx.End(&query);
        ctx.Flush();
        loop {
            let mut done = BOOL(0);
            // 아직 안 끝났으면 S_FALSE(성공 코드)가 오고 done은 0으로 남는다.
            ctx.GetData(&query, Some(&mut done as *mut BOOL as *mut _), std::mem::size_of::<BOOL>() as u32, 0)
                .context("ID3D11DeviceContext::GetData")?;
            if done.as_bool() {
                return Ok(());
            }
            if start.elapsed() > std::time::Duration::from_secs(2) {
                bail!("GPU 작업이 2초 안에 끝나지 않았습니다");
            }
            std::thread::yield_now();
        }
    }
}

/// Annex B 비트스트림에서 첫 그림 조각까지 훑어 (시작 코드로 시작하는가, SPS가 있는가, IDR인가)를 돌려준다.
pub fn scan_annexb(data: &[u8]) -> (bool, bool, bool) {
    let starts = data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]);
    let mut has_sps = false;
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            match data[i + 3] & 0x1f {
                7 => has_sps = true,
                5 => return (starts, has_sps, true),
                1 => return (starts, has_sps, false),
                _ => {}
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    (starts, has_sps, false)
}
