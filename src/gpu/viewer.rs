//! 클라이언트 쪽 GPU 경로: 하드웨어 디코더가 내놓은 NV12 텍스처를 비디오 프로세서로 창의 스왑체인에 바로 그린다.
//! 그림을 CPU 메모리로 가져오지 않는다(`read_back`만 예외. 시험용이다).

use super::common::{
    create_device, create_device_manager, create_texture, mf_startup, read_bgra, rect, set_vp_colors, texture_desc, vp_blt,
    wait_gpu,
};
use super::decoder::Decoder;
use super::resample::{Resampler, Target};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice1, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1,
};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{BOOL, Interface};

/// 선명한 크기 조절(Lanczos 셰이더)을 쓸까. 원격 창 메뉴나 설정에서 켠다. 기본은 꺼짐(그래픽카드의 기본 크기 조절을 쓴다).
static SHARP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_sharp(on: bool) {
    SHARP.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// 선명도 단계(0 기본 ~ 3 최대)마다 Lanczos에 더하는 선명하게 하기 정도. 0단계는 더하지 않는다.
pub const SHARP_AMOUNTS: [f32; 4] = [0.0, 0.4, 0.8, 1.4];
static SHARP_LEVEL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn set_sharp_level(level: u32) {
    SHARP_LEVEL.store(level.min(SHARP_AMOUNTS.len() as u32 - 1), std::sync::atomic::Ordering::Relaxed);
}

/// 한 해상도의 영상을 그리는 데 필요한 것. 영상 해상도가 바뀌면 통째로 다시 만든다.
struct Painter {
    generation: u64,
    vp_enum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    /// 디코더 텍스처(주소, 배열 번호)마다 만들어 둔 입력 뷰.
    in_views: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
    /// 스왑체인 뒤쪽 버퍼의 출력 뷰. 창 크기가 바뀌면 다시 만든다.
    back_view: Option<ID3D11VideoProcessorOutputView>,
    /// `read_back`과 측정에 쓰는 화면 밖 텍스처.
    offscreen: Option<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    /// 선명한 크기 조절용: 원본 크기 BGRA 그림(비디오 프로세서 출력 뷰 포함)과 가로로 줄인 중간 그림.
    inter: Option<(Target, ID3D11VideoProcessorOutputView)>,
    mid: Option<Target>,
    /// 스왑체인 뒤쪽 버퍼의 렌더 타깃 뷰(창 크기가 바뀌면 다시 만든다).
    back_rtv: Option<ID3D11RenderTargetView>,
}

/// 비디오 프로세서가 그릴 곳.
#[derive(Clone, Copy, PartialEq)]
enum Out {
    Back,
    Offscreen,
    Inter,
}

pub struct Viewer {
    // 놓는 순서: 그리기 도구와 디코더를 먼저, 스왑체인과 장치를 나중에(필드는 위에서부터 놓인다).
    painter: Option<Painter>,
    /// 선명한 크기 조절 셰이더(만들지 못하면 None으로 두고 비디오 프로세서의 기본 조절을 쓴다).
    resampler: Option<Resampler>,
    resample_failed: bool,
    dec: Decoder,
    _manager: IMFDXGIDeviceManager,
    swap: IDXGISwapChain1,
    swap_flags: DXGI_SWAP_CHAIN_FLAG,
    back_size: (u32, u32),
    tearing: bool,
    /// 측정할 때 한 픽셀을 읽어오는 1x1 텍스처.
    probe: Option<ID3D11Texture2D>,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    ctx: ID3D11DeviceContext,
    device: ID3D11Device,
    hwnd: HWND,
}

impl Viewer {
    pub fn new(hwnd: HWND) -> Result<Self> {
        mf_startup()?;
        let (device, ctx) = create_device(None)?;
        let vdev: ID3D11VideoDevice = device.cast().context("이 그래픽카드는 D3D11 영상 처리를 지원하지 않습니다")?;
        let vctx: ID3D11VideoContext = ctx.cast().context("ID3D11VideoContext")?;
        let manager = create_device_manager(&device)?;
        let dec = Decoder::new(&device, &manager)?;

        let (cw, ch) = client_size(hwnd);
        let (swap, swap_flags, tearing, back_size) = unsafe {
            let dxgi: IDXGIDevice1 = device.cast().context("IDXGIDevice1")?;
            // 그릴 프레임을 한 장만 쌓아 두게 한다.
            let _ = dxgi.SetMaximumFrameLatency(1);
            let factory: IDXGIFactory2 = dxgi.GetAdapter().context("GetAdapter")?.GetParent().context("IDXGIFactory2")?;
            let mut allow = BOOL(0);
            let tearing = factory
                .cast::<IDXGIFactory5>()
                .and_then(|f| {
                    f.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        &mut allow as *mut BOOL as *mut _,
                        std::mem::size_of::<BOOL>() as u32,
                    )
                })
                .is_ok()
                && allow.as_bool();
            let swap_flags = if tearing { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING } else { DXGI_SWAP_CHAIN_FLAG(0) };
            let back_size = (cw.max(8), ch.max(8));
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: back_size.0,
                Height: back_size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: BOOL(0),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: swap_flags.0 as u32,
            };
            let swap = factory
                .CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)
                .context("스왑체인을 만들지 못했습니다(플립 모델)")?;
            // Alt+Enter로 전체 화면 독점이 되는 것을 막는다.
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            (swap, swap_flags, tearing, back_size)
        };
        Ok(Viewer {
            painter: None,
            resampler: None,
            resample_failed: std::env::var("SKYLANE_VP_SCALE").is_ok_and(|v| v == "1"),
            dec,
            _manager: manager,
            swap,
            swap_flags,
            back_size,
            tearing,
            probe: None,
            vdev,
            vctx,
            ctx,
            device,
            hwnd,
        })
    }

    pub fn decoder_name(&self) -> &str {
        self.dec.name()
    }

    /// 화면 표시용 설명: 디코더 저지연 설정과 그리기 방식.
    pub fn describe(&self) -> String {
        format!(
            "디코더 저지연 모드 {}, 플립 모델 스왑체인, 대기 프레임 1, 수직 동기 없음, 찢김 허용(ALLOW_TEARING) {}",
            if self.dec.low_latency() { "적용" } else { "거부" },
            if self.tearing { "사용" } else { "지원 안 함" }
        )
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<bool> {
        self.dec.decode(data)
    }

    pub fn size(&self) -> Option<(usize, usize)> {
        self.dec.picture().map(|(_, (_, _, w, h))| (w, h))
    }

    /// 지금 그림의 해상도에 맞는 그리기 도구를 준비한다.
    fn painter(&mut self) -> Result<&mut Painter> {
        let generation = self.dec.generation();
        if self.painter.as_ref().is_some_and(|p| p.generation != generation) {
            self.painter = None;
        }
        if self.painter.is_none() {
            let Some((pic, _)) = self.dec.picture() else { bail!("아직 그림이 없습니다") };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { pic.tex.GetDesc(&mut desc) };
            let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: desc.Width,
                InputHeight: desc.Height,
                OutputFrameRate: rate,
                OutputWidth: desc.Width,
                OutputHeight: desc.Height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            unsafe {
                let vp_enum = self.vdev.CreateVideoProcessorEnumerator(&content).context("CreateVideoProcessorEnumerator")?;
                let vp = self.vdev.CreateVideoProcessor(&vp_enum, 0).context("CreateVideoProcessor")?;
                set_vp_colors(&self.vctx, &vp, false);
                self.vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                // 그림이 덮지 않는 곳(비율을 맞추고 남는 띠)은 검게 칠한다.
                let black = D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } },
                };
                self.vctx.VideoProcessorSetOutputBackgroundColor(&vp, false, &black);
                self.painter =
                    Some(Painter {
                    generation,
                    vp_enum,
                    vp,
                    in_views: HashMap::new(),
                    back_view: None,
                    offscreen: None,
                    inter: None,
                    mid: None,
                    back_rtv: None,
                });
            }
        }
        self.painter.as_mut().ok_or_else(|| anyhow!("그리기 도구를 준비하지 못했습니다"))
    }

    /// 마지막 그림을 출력(스왑체인 뒤쪽 버퍼 또는 화면 밖 텍스처) 안의 `dst` 자리에 그린다. `full`은 출력 전체 크기.
    fn blt(&mut self, to: Out, dst: RECT, full: RECT) -> Result<()> {
        let vdev = self.vdev.clone();
        let vctx = self.vctx.clone();
        let Some((pic, crop)) = self.dec.picture() else { bail!("아직 그림이 없습니다") };
        let (tex, index) = (pic.tex.clone(), pic.index);
        let painter = self.painter()?;
        let key = (tex.as_raw() as usize, index);
        if !painter.in_views.contains_key(&key) {
            if painter.in_views.len() >= 64 {
                painter.in_views.clear();
            }
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: index },
                },
            };
            let mut view = None;
            unsafe { vdev.CreateVideoProcessorInputView(&tex, &painter.vp_enum, &desc, Some(&mut view)) }
                .context("CreateVideoProcessorInputView(디코더 텍스처)")?;
            painter.in_views.insert(key, view.ok_or_else(|| anyhow!("입력 뷰를 만들지 못했습니다"))?);
        }
        let in_view = &painter.in_views[&key];
        let out_view = match to {
            Out::Back => painter.back_view.as_ref(),
            Out::Offscreen => painter.offscreen.as_ref().map(|(_, v)| v),
            Out::Inter => painter.inter.as_ref().map(|(_, v)| v),
        }
        .ok_or_else(|| anyhow!("출력 뷰가 없습니다"))?;
        let src = rect(crop.0, crop.1, crop.0 + crop.2 as i32, crop.1 + crop.3 as i32);
        unsafe {
            vctx.VideoProcessorSetStreamSourceRect(&painter.vp, 0, true, Some(&src));
            vctx.VideoProcessorSetStreamDestRect(&painter.vp, 0, true, Some(&dst));
            vctx.VideoProcessorSetOutputTargetRect(&painter.vp, true, Some(&full));
        }
        vp_blt(&vctx, &painter.vp, in_view, out_view)
    }

    /// 원본을 원래 크기 BGRA로 먼저 만든 뒤, 셰이더로 가로, 세로를 Lanczos로 조절해 뒤쪽 버퍼의 `dst` 자리에 그린다.
    fn blt_sharp(&mut self, dst: RECT, full: RECT, src: (u32, u32)) -> Result<()> {
        if self.resampler.is_none() {
            self.resampler = Some(Resampler::new(&self.device)?);
        }
        let device = self.device.clone();
        let vdev = self.vdev.clone();
        let swap = self.swap.clone();
        let (dw, dh) = ((dst.right - dst.left) as u32, (dst.bottom - dst.top) as u32);
        {
            let painter = self.painter()?;
            if painter.inter.as_ref().is_none_or(|(t, _)| {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { t.tex.GetDesc(&mut d) };
                (d.Width, d.Height) != src
            }) {
                let t = Target::new(&device, src.0, src.1)?;
                let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
                };
                let mut view = None;
                unsafe { vdev.CreateVideoProcessorOutputView(&t.tex, &painter.vp_enum, &desc, Some(&mut view)) }
                    .context("CreateVideoProcessorOutputView(원본 크기)")?;
                painter.inter = Some((t, view.ok_or_else(|| anyhow!("출력 뷰를 만들지 못했습니다"))?));
                painter.mid = None;
            }
            if painter.back_rtv.is_none() {
                let mut rtv = None;
                unsafe {
                    let back: ID3D11Texture2D = swap.GetBuffer(0).context("스왑체인 뒤쪽 버퍼")?;
                    device.CreateRenderTargetView(&back, None, Some(&mut rtv)).context("CreateRenderTargetView(스왑체인)")?;
                }
                painter.back_rtv = rtv;
            }
            // 가로를 줄인 중간 그림은 가로와 세로가 둘 다 달라질 때만 필요하다.
            if dw != src.0 && dh != src.1 && painter.mid.as_ref().is_none_or(|t| {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { t.tex.GetDesc(&mut d) };
                (d.Width, d.Height) != (dw, src.1)
            }) {
                painter.mid = Some(Target::new(&device, dw, src.1)?);
            }
        }
        // 1) 디코더의 NV12를 원본 크기 BGRA로(크기 조절 없음).
        self.blt(Out::Inter, rect(0, 0, src.0 as i32, src.1 as i32), rect(0, 0, src.0 as i32, src.1 as i32))?;
        let ctx = self.ctx.clone();
        let resampler = self.resampler.as_ref().ok_or_else(|| anyhow!("크기 조절 셰이더가 없습니다"))?;
        let painter = self.painter.as_ref().ok_or_else(|| anyhow!("그리기 도구가 없습니다"))?;
        let back = painter.back_rtv.as_ref().ok_or_else(|| anyhow!("뒤쪽 버퍼 뷰가 없습니다"))?;
        let inter = &painter.inter.as_ref().ok_or_else(|| anyhow!("원본 크기 그림이 없습니다"))?.0;
        // 그림이 덮지 않는 띠는 검게.
        unsafe { ctx.ClearRenderTargetView(back, &[0.0, 0.0, 0.0, 1.0]) };
        let _ = full;
        let amount = SHARP_AMOUNTS[SHARP_LEVEL.load(std::sync::atomic::Ordering::Relaxed) as usize];
        let (x, y) = (dst.left, dst.top);
        if dw != src.0 && dh != src.1 {
            let mid = painter.mid.as_ref().ok_or_else(|| anyhow!("중간 그림이 없습니다"))?;
            resampler.pass(&ctx, &inter.srv, &mid.rtv, (0, 0, dw as i32, src.1 as i32), 0, src.0, amount);
            resampler.pass(&ctx, &mid.srv, back, (x, y, dw as i32, dh as i32), 1, src.1, amount);
        } else if dw != src.0 {
            resampler.pass(&ctx, &inter.srv, back, (x, y, dw as i32, dh as i32), 0, src.0, amount);
        } else {
            resampler.pass(&ctx, &inter.srv, back, (x, y, dw as i32, dh as i32), 1, src.1, amount);
        }
        Ok(())
    }

    pub fn present(&mut self) -> Result<()> {
        let Some((vw, vh)) = self.size() else { return Ok(()) };
        let (cw, ch) = client_size(self.hwnd);
        if cw == 0 || ch == 0 {
            // 최소화된 창. 그릴 곳이 없다.
            return Ok(());
        }
        if (cw, ch) != self.back_size {
            // 뒤쪽 버퍼를 가리키는 것을 모두 놓아야 크기를 바꿀 수 있다.
            if let Some(p) = self.painter.as_mut() {
                p.back_view = None;
                p.back_rtv = None;
            }
            unsafe {
                self.ctx.Flush();
                self.swap.ResizeBuffers(0, cw, ch, DXGI_FORMAT_UNKNOWN, self.swap_flags).context("ResizeBuffers")?;
            }
            self.back_size = (cw, ch);
        }
        let vdev = self.vdev.clone();
        let swap = self.swap.clone();
        let painter = self.painter()?;
        if painter.back_view.is_none() {
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut view = None;
            unsafe {
                let back: ID3D11Texture2D = swap.GetBuffer(0).context("스왑체인 뒤쪽 버퍼")?;
                vdev.CreateVideoProcessorOutputView(&back, &painter.vp_enum, &desc, Some(&mut view))
                    .context("CreateVideoProcessorOutputView(스왑체인)")?;
            }
            painter.back_view = view;
        }
        let dst = letterbox(vw, vh, cw, ch);
        let full = rect(0, 0, cw as i32, ch as i32);
        let scaled = (dst.right - dst.left) as usize != vw || (dst.bottom - dst.top) as usize != vh;
        if scaled && !self.resample_failed && SHARP.load(std::sync::atomic::Ordering::Relaxed) {
            // 크기가 다르면 선명한 크기 조절(Lanczos)로 그린다. 안 되면 한 번 알리고 비디오 프로세서 조절로 돌아간다.
            if let Err(e) = self.blt_sharp(dst, full, (vw as u32, vh as u32)) {
                eprintln!("선명한 크기 조절을 쓰지 못해 기본 방식으로 그립니다: {e:#}");
                self.resample_failed = true;
                self.blt(Out::Back, dst, full)?;
            }
        } else {
            self.blt(Out::Back, dst, full)?;
        }
        // 수직 동기를 기다리지 않는다. 지원하면 찢김을 허용해 가장 빨리 내보낸다.
        let flags = if self.tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) };
        unsafe { self.swap.Present(0, flags) }.ok().context("Present")?;
        Ok(())
    }

    /// 마지막 그림을 원래 크기로 화면 밖 텍스처에 그린다.
    fn draw_offscreen(&mut self) -> Result<(usize, usize)> {
        let Some((vw, vh)) = self.size() else { bail!("아직 그림이 없습니다") };
        let device = self.device.clone();
        let vdev = self.vdev.clone();
        let painter = self.painter()?;
        if painter.offscreen.is_none() {
            let tex = create_texture(
                &device,
                &texture_desc(vw as u32, vh as u32, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET.0 as u32),
            )?;
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut view = None;
            unsafe { vdev.CreateVideoProcessorOutputView(&tex, &painter.vp_enum, &desc, Some(&mut view)) }
                .context("CreateVideoProcessorOutputView(화면 밖)")?;
            painter.offscreen = Some((tex, view.ok_or_else(|| anyhow!("출력 뷰를 만들지 못했습니다"))?));
        }
        let full = rect(0, 0, vw as i32, vh as i32);
        self.blt(Out::Offscreen, full, full)?;
        Ok((vw, vh))
    }

    pub fn read_back(&mut self) -> Result<(usize, usize, Vec<u32>)> {
        self.draw_offscreen()?;
        let Some((tex, _)) = self.painter.as_ref().and_then(|p| p.offscreen.as_ref()) else {
            bail!("화면 밖 텍스처가 없습니다")
        };
        read_bgra(&self.device, &self.ctx, tex)
    }

    /// GPU가 지금까지 맡은 일(디코딩, 그리기)을 끝낼 때까지 기다린다(측정용).
    ///
    /// 마지막 그림을 화면 밖 텍스처에 한 번 더 그리고 그 가운데 한 픽셀을 CPU로 읽어온다.
    /// 읽기는 디코딩과 색 변환이 실제로 끝나야 돌아오므로, 여기까지 잰 시간에는 GPU가 일한 시간이 모두 들어간다.
    pub fn sync_gpu(&mut self) -> Result<()> {
        if self.size().is_some() {
            let (vw, vh) = self.draw_offscreen()?;
            if self.probe.is_none() {
                let mut desc = texture_desc(1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, 0);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                self.probe = Some(create_texture(&self.device, &desc)?);
            }
            let Some((tex, _)) = self.painter.as_ref().and_then(|p| p.offscreen.as_ref()) else {
                bail!("화면 밖 텍스처가 없습니다")
            };
            let Some(probe) = self.probe.as_ref() else { bail!("읽기용 텍스처가 없습니다") };
            let (x, y) = ((vw / 2) as u32, (vh / 2) as u32);
            let one = D3D11_BOX { left: x, top: y, front: 0, right: x + 1, bottom: y + 1, back: 1 };
            unsafe {
                self.ctx.CopySubresourceRegion(probe, 0, 0, 0, 0, tex, 0, Some(&one));
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx.Map(probe, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).context("Map(1픽셀 읽기)")?;
                self.ctx.Unmap(probe, 0);
            }
        }
        wait_gpu(&self.device, &self.ctx)
    }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() {
        return (0, 0);
    }
    ((rc.right - rc.left).max(0) as u32, (rc.bottom - rc.top).max(0) as u32)
}

/// 가로세로 비율을 지키면서 창 안에 가장 크게 들어가는 자리.
fn letterbox(vw: usize, vh: usize, cw: u32, ch: u32) -> RECT {
    let (vw, vh, cw, ch) = (vw.max(1) as u64, vh.max(1) as u64, cw as u64, ch as u64);
    let (w, h) = if cw * vh <= ch * vw { (cw, (cw * vh / vw).max(1)) } else { ((ch * vw / vh).max(1), ch) };
    let (x, y) = ((cw - w) / 2, (ch - h) / 2);
    rect(x as i32, y as i32, (x + w) as i32, (y + h) as i32)
}
