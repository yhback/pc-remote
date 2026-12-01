//! 호스트 쪽 GPU 경로: Desktop Duplication 텍스처 -> (모든 모니터면 한 장에 붙이기) -> 비디오 프로세서(BGRA -> NV12, 축소)
//! -> 하드웨어 인코더. 화면을 CPU 메모리로 읽어오지 않는다.
//!
//! 모든 모니터: 같은 그래픽카드에 붙은 출력을 각각 복제하고, 가상 데스크톱 배치대로 합친 BGRA 텍스처 한 장에
//! CopySubresourceRegion으로 붙인다(빈 곳은 검정). 출력이 서로 다른 그래픽카드에 있으면 오류(부르는 쪽이 CPU 경로로 간다).

use super::common::{
    create_device, create_device_manager, create_texture, enum_outputs, mf_startup, read_bgra, rect, set_vp_colors, texture_desc,
    vp_blt, wait_gpu,
};
use super::encoder::Encoder;
use crate::capture::{Grab, MonitorInfo, Pattern, Pick, all_info, layout, luid_key, pattern_block, pattern_fill};
use crate::codec::{Encoded, out_size, shrink, src_crop};
use crate::ctrl::Target;
use anyhow::{Context, Result, anyhow, bail};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VIDEO_ENCODER, D3D11_BOX, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;
use windows::core::Interface;

/// 인코더에 넘기는 NV12 텍스처 수. 인코더가 앞 프레임의 텍스처를 아직 읽고 있을 수 있어 돌려 가며 쓴다.
const RING: usize = 4;
/// D3D11 텍스처 한 변의 최대 크기(기능 수준 11).
const MAX_TEXTURE: usize = 16384;

/// 모니터 한 대의 화면 복제.
struct Part {
    dup: Option<IDXGIOutputDuplication>,
    output: IDXGIOutput1,
    info: MonitorInfo,
    /// 합친 텍스처 안에서의 왼쪽 위 자리.
    at: (u32, u32),
    has_frame: bool,
}

/// 비디오 프로세서와 NV12 텍스처들(출력 크기에 매여 있다).
struct Pipe {
    ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    in_view: ID3D11VideoProcessorInputView,
    vp: ID3D11VideoProcessor,
}

pub struct Host {
    // 놓는 순서: 인코더를 먼저 닫고 장치를 나중에 놓는다(필드는 위에서부터 놓인다).
    enc: Encoder,
    manager: IMFDXGIDeviceManager,
    pipe: Pipe,
    ring_pos: usize,
    vctx: ID3D11VideoContext,
    /// 마지막으로 잡은 화면의 사본(BGRA, 모든 모니터면 합친 것). 화면에 변화가 없을 때 다시 압축하려면 사본이 있어야 한다.
    src_tex: ID3D11Texture2D,
    parts: Vec<Part>,
    next_wait: usize,
    ctx: ID3D11DeviceContext,
    device: ID3D11Device,
    luid: LUID,
    monitor: MonitorInfo,
    all: bool,
    src_w: usize,
    src_h: usize,
    out_w: usize,
    out_h: usize,
    fps: u32,
    bitrate: u32,
    has_frame: bool,
    /// 다음에 압축하는 프레임은 반드시 키프레임이어야 한다(시작 직후).
    force_next: bool,
    pattern: Option<Pattern>,
    last_encode: Duration,
}

impl Host {
    /// `monitor`가 None이면 주 모니터, `ALL_MONITORS`(255)면 모든 모니터.
    pub fn new(monitor: Option<usize>, scale: usize, fps: u32, bitrate_bps: u32) -> Result<Self> {
        Self::open(Pick::from_option(monitor), scale, fps, bitrate_bps)
    }

    pub fn open(pick: Pick, scale: usize, fps: u32, bitrate_bps: u32) -> Result<Self> {
        Self::open_inner(pick, scale, fps, bitrate_bps, &[])
    }

    /// `fake`: 시험용 가짜 모니터 자리(복제하지 않고 배치에만 넣는다. 그 자리는 검정으로 남는다).
    fn open_inner(
        pick: Pick,
        scale: usize,
        fps: u32,
        bitrate_bps: u32,
        fake: &[windows::Win32::Foundation::RECT],
    ) -> Result<Self> {
        if scale == 0 || scale > 4 {
            bail!("scale은 1~4여야 합니다");
        }
        mf_startup()?;
        let outputs = enum_outputs()?.into_iter().map(|(a, o, m)| ((a, o), m)).collect();
        let chosen = crate::capture::select(outputs, pick)?;
        crate::capture::check_rotation(&chosen.iter().map(|(_, m)| m).collect::<Vec<_>>())?;
        let adapter = chosen[0].0.0.clone();
        let luid = unsafe { adapter.GetDesc1() }.context("IDXGIAdapter1::GetDesc1")?.AdapterLuid;
        for ((a, _), m) in &chosen[1..] {
            let other = unsafe { a.GetDesc1() }.context("IDXGIAdapter1::GetDesc1")?.AdapterLuid;
            if luid_key(other) != luid_key(luid) {
                bail!("{}이(가) 다른 그래픽카드에 붙어 있어 그래픽카드 안에서 합칠 수 없습니다", m.label);
            }
        }
        let mut rects: Vec<_> = chosen.iter().map(|(_, m)| m.rect).collect();
        rects.extend_from_slice(fake);
        let lay = layout(&rects);
        let all = pick == Pick::All;
        let monitor = if all { all_info(lay.bounds) } else { chosen[0].1.clone() };
        let (src_w, src_h) = (lay.width(), lay.height());
        if src_w > MAX_TEXTURE || src_h > MAX_TEXTURE {
            bail!("모든 모니터를 합친 크기({src_w}x{src_h})가 그래픽카드 텍스처 한계를 넘습니다");
        }
        let (mut out_w, mut out_h) = out_size(src_w, src_h, scale);
        if out_w < 16 || out_h < 16 {
            bail!("화면이 너무 작습니다: {out_w}x{out_h}");
        }
        let fps = fps.max(1);
        let (device, ctx) = create_device(Some(&adapter))?;
        let vdev: ID3D11VideoDevice = device.cast().context("이 그래픽카드는 D3D11 영상 처리를 지원하지 않습니다")?;
        let vctx: ID3D11VideoContext = ctx.cast().context("ID3D11VideoContext")?;

        let bind = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        let src_tex = create_texture(&device, &texture_desc(src_w as u32, src_h as u32, DXGI_FORMAT_B8G8R8A8_UNORM, bind))?;
        // 모니터가 덮지 않는 곳은 검정으로 둔다(새 텍스처의 내용은 정해져 있지 않다).
        unsafe {
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            device.CreateRenderTargetView(&src_tex, None, Some(&mut rtv)).context("CreateRenderTargetView")?;
            if let Some(rtv) = rtv {
                ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
        }
        let manager = create_device_manager(&device)?;

        // 인코더가 이 크기를 못 열면 비율을 지켜 줄여 가며 다시 연다.
        let (pipe, enc) = loop {
            let tried = Self::build_pipe(&vdev, &vctx, &device, &src_tex, (src_w, src_h), (out_w, out_h), fps).and_then(|pipe| {
                #[cfg(test)]
                if out_w > tests::FAIL_ABOVE.with(|c| c.get()) {
                    bail!("시험: 이 크기의 인코더를 거부합니다");
                }
                Ok((Encoder::open(&manager, luid, out_w, out_h, fps, bitrate_bps, &pipe.ring[0].0)?, pipe))
            });
            match tried {
                Ok((enc, pipe)) => break (pipe, enc),
                Err(e) => match shrink(out_w, out_h) {
                    Some((w, h)) => {
                        println!("{out_w}x{out_h}로 압축을 시작하지 못해 {w}x{h}로 다시 엽니다: {e:#}");
                        (out_w, out_h) = (w, h);
                    }
                    None => return Err(e),
                },
            }
        };

        let mut parts = Vec::new();
        for (((_, output), info), at) in chosen.into_iter().zip(lay.at) {
            let output: IDXGIOutput1 = output.cast().context("IDXGIOutput1")?;
            parts.push(Part { dup: None, output, info, at, has_frame: false });
        }
        let mut host = Host {
            enc,
            manager,
            pipe,
            ring_pos: 0,
            vctx,
            src_tex,
            parts,
            next_wait: 0,
            ctx,
            device,
            luid,
            monitor,
            all,
            src_w,
            src_h,
            out_w,
            out_h,
            fps,
            bitrate: bitrate_bps,
            has_frame: false,
            force_next: true,
            pattern: Pattern::new_if_enabled(),
            last_encode: Duration::ZERO,
        };
        for i in 0..host.parts.len() {
            host.reopen(i)?;
        }
        Ok(host)
    }

    /// 색 변환과 축소를 맡을 비디오 프로세서와 출력 텍스처를 만든다.
    fn build_pipe(
        vdev: &ID3D11VideoDevice,
        vctx: &ID3D11VideoContext,
        device: &ID3D11Device,
        src_tex: &ID3D11Texture2D,
        (src_w, src_h): (usize, usize),
        (out_w, out_h): (usize, usize),
        fps: u32,
    ) -> Result<Pipe> {
        let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src_w as u32,
            InputHeight: src_h as u32,
            OutputFrameRate: rate,
            OutputWidth: out_w as u32,
            OutputHeight: out_h as u32,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        unsafe {
            let vp_enum = vdev.CreateVideoProcessorEnumerator(&content).context("CreateVideoProcessorEnumerator")?;
            let in_ok = vp_enum.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM).unwrap_or(0);
            let out_ok = vp_enum.CheckVideoProcessorFormat(DXGI_FORMAT_NV12).unwrap_or(0);
            if in_ok & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0
                || out_ok & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0
            {
                bail!("이 그래픽카드의 비디오 프로세서는 BGRA -> NV12 변환을 지원하지 않습니다");
            }
            let vp = vdev.CreateVideoProcessor(&vp_enum, 0).context("CreateVideoProcessor")?;
            set_vp_colors(vctx, &vp, true);
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // 정수배 축소면 원본에서 쓰는 영역을 출력 크기의 정확한 배수로 잡는다(홀수 크기의 남는 줄은 버린다.
            // 소프트웨어 경로와 같다). 한계에 맞춰 줄인 크기면 원본 전체를 쓴다.
            let (cw, ch) = src_crop(src_w, src_h, out_w, out_h);
            let src_rect = rect(0, 0, cw as i32, ch as i32);
            let dst_rect = rect(0, 0, out_w as i32, out_h as i32);
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));

            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut in_view = None;
            vdev.CreateVideoProcessorInputView(src_tex, &vp_enum, &in_desc, Some(&mut in_view))
                .context("CreateVideoProcessorInputView")?;
            let in_view = in_view.ok_or_else(|| anyhow!("입력 뷰를 만들지 못했습니다"))?;

            let mut ring = Vec::new();
            for _ in 0..RING {
                // 인코더 입력임을 드라이버에 알린다(VIDEO_ENCODER). 일부 드라이버(Intel, AMD)는 이 표시가 있는 텍스처를
                // 더 잘 받는다. 이 표시를 받지 않는 드라이버면 빼고 만든다.
                let rt = D3D11_BIND_RENDER_TARGET.0 as u32;
                let tex = create_texture(
                    device,
                    &texture_desc(out_w as u32, out_h as u32, DXGI_FORMAT_NV12, rt | D3D11_BIND_VIDEO_ENCODER.0 as u32),
                )
                .or_else(|_| {
                    if ring.is_empty() {
                        println!("이 드라이버는 NV12 텍스처의 인코더 입력 표시(VIDEO_ENCODER)를 받지 않아 빼고 만듭니다");
                    }
                    create_texture(device, &texture_desc(out_w as u32, out_h as u32, DXGI_FORMAT_NV12, rt))
                })
                .context("NV12 텍스처")?;
                let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
                };
                let mut view = None;
                vdev.CreateVideoProcessorOutputView(&tex, &vp_enum, &out_desc, Some(&mut view))
                    .context("CreateVideoProcessorOutputView")?;
                ring.push((tex, view.ok_or_else(|| anyhow!("출력 뷰를 만들지 못했습니다"))?));
            }
            Ok(Pipe { ring, in_view, vp })
        }
    }

    fn reopen(&mut self, i: usize) -> Result<()> {
        let part = &mut self.parts[i];
        part.dup = None;
        let dup = unsafe { part.output.DuplicateOutput(&self.device) }.with_context(|| {
            format!("DuplicateOutput({}) (다른 프로그램이 전체 화면 독점 중이거나 잠금 화면일 수 있습니다)", part.info.label)
        })?;
        part.dup = Some(dup);
        Ok(())
    }

    /// 잡는 대상. 모든 모니터면 합친 사각형과 이름 "모든 모니터".
    pub fn monitor(&self) -> &MonitorInfo {
        &self.monitor
    }
    pub fn target(&self) -> Target {
        if self.all { Target::All } else { Target::Monitor(self.monitor.index as u8) }
    }
    /// 합친 원본의 (가로, 세로).
    pub fn source_size(&self) -> (usize, usize) {
        (self.src_w, self.src_h)
    }
    /// 실제로 복제 중인 모니터 수.
    pub fn part_count(&self) -> usize {
        self.parts.len()
    }
    pub fn size(&self) -> (usize, usize) {
        (self.out_w, self.out_h)
    }
    pub fn has_frame(&self) -> bool {
        self.has_frame
    }
    pub fn encoder_name(&self) -> &str {
        self.enc.name()
    }
    pub fn encoder_settings(&self) -> &[String] {
        self.enc.settings()
    }
    pub fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        self.enc.set_bitrate(bps)?;
        self.bitrate = bps;
        Ok(())
    }
    /// 마지막 `encode`(색 변환 + 압축)에 걸린 시간.
    pub fn last_encode(&self) -> Duration {
        self.last_encode
    }

    /// 최대 `timeout_ms` 동안 새 화면을 기다린다. 모든 모니터면 어느 모니터든 새 화면이 오면 New.
    pub fn grab(&mut self, timeout_ms: u32) -> Result<Grab> {
        if self.pattern.is_some() {
            return Ok(self.grab_pattern(timeout_ms));
        }
        let n = self.parts.len();
        if n == 1 {
            return Ok(if self.poll(0, timeout_ms)? { Grab::New } else { Grab::Unchanged });
        }
        let mut new = false;
        for i in 0..n {
            new |= self.poll(i, 0)?;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        while !new {
            let rest = deadline.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                break;
            }
            // 여러 출력을 한꺼번에 기다릴 수 없어서 돌아가며 짧게(최대 2ms) 기다린다.
            let i = self.next_wait % n;
            self.next_wait = self.next_wait.wrapping_add(1);
            new = self.poll(i, (rest.as_millis() as u32).clamp(1, 2))?;
        }
        Ok(if new { Grab::New } else { Grab::Unchanged })
    }

    /// `i`번 모니터에서 새 화면을 받아 합친 텍스처에 붙였으면 true.
    fn poll(&mut self, i: usize, timeout_ms: u32) -> Result<bool> {
        if self.parts[i].dup.is_none() {
            self.reopen(i)?;
        }
        let Some(dup) = self.parts[i].dup.clone() else { return Ok(false) };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                // 해상도 변경, 잠금 화면 전환 등. 다음 호출에서 다시 연다.
                self.parts[i].dup = None;
                return Ok(false);
            }
            Err(e) => return Err(e).context("AcquireNextFrame"),
        }
        // 화면 내용 변화 없이 마우스만 움직인 경우(LastPresentTime == 0)는 변화 없음으로 본다. 복사도 하지 않는다.
        let pointer_only = info.LastPresentTime == 0 && self.parts[i].has_frame;
        let result = if pointer_only { Ok(()) } else { self.copy_frame(i, resource) };
        unsafe {
            let _ = dup.ReleaseFrame();
        }
        result?;
        if pointer_only {
            return Ok(false);
        }
        self.parts[i].has_frame = true;
        self.has_frame = true;
        Ok(true)
    }

    /// 잡은 화면을 그래픽카드 안에서 합친 텍스처의 제자리로 옮긴다(프레임을 돌려준 뒤에도 써야 하기 때문).
    fn copy_frame(&mut self, i: usize, resource: Option<IDXGIResource>) -> Result<()> {
        let resource = resource.ok_or_else(|| anyhow!("프레임 리소스가 없습니다"))?;
        let tex: ID3D11Texture2D = resource.cast().context("ID3D11Texture2D")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let part = &self.parts[i];
        if desc.Width != part.info.width() || desc.Height != part.info.height() {
            bail!("캡처 크기가 바뀌었습니다({}): {}x{}", part.info.label, desc.Width, desc.Height);
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            bail!("캡처 형식이 BGRA가 아닙니다(형식 {})", desc.Format.0);
        }
        unsafe { self.ctx.CopySubresourceRegion(&self.src_tex, 0, part.at.0, part.at.1, 0, &tex, 0, None) };
        Ok(())
    }

    fn grab_pattern(&mut self, timeout_ms: u32) -> Grab {
        let pat = self.pattern.as_mut().unwrap();
        let first = pat.last.is_none();
        if !pat.wait_turn(timeout_ms) {
            return Grab::Unchanged;
        }
        let frame = pat.frame;
        if first {
            self.inject_test_pattern(1);
        }
        // 매 프레임 전체를 새로 만들면 느려서 움직이는 작은 상자만 바꾼다.
        let (x, y, bw, bh, block) = pattern_block(frame, self.src_w, self.src_h);
        let b = D3D11_BOX { left: x as u32, top: y as u32, front: 0, right: (x + bw) as u32, bottom: (y + bh) as u32, back: 1 };
        unsafe { self.ctx.UpdateSubresource(&self.src_tex, 0, Some(&b), block.as_ptr() as *const _, (bw * 4) as u32, 0) };
        self.has_frame = true;
        Grab::New
    }

    /// 사본 화면을 NV12로 바꿔 다음 텍스처에 그린다. 돌려주는 값은 그 텍스처의 번호.
    fn convert(&mut self) -> Result<usize> {
        self.ring_pos = (self.ring_pos + 1) % self.pipe.ring.len();
        vp_blt(&self.vctx, &self.pipe.vp, &self.pipe.in_view, &self.pipe.ring[self.ring_pos].1)?;
        Ok(self.ring_pos)
    }

    pub fn encode(&mut self, force_keyframe: bool) -> Result<Option<Encoded>> {
        if !self.has_frame {
            return Ok(None);
        }
        let t = Instant::now();
        let force = force_keyframe || self.force_next;
        if force && !self.enc.key_requests_ok() && self.enc.produced() > 0 {
            // 키프레임 요청을 받지 않는 인코더: 시험 프레임 없이 다시 열면 다음 프레임이 키프레임이다(크기는 같다).
            self.enc =
                Encoder::open_untested(&self.manager, self.luid, self.out_w, self.out_h, self.fps, self.bitrate, self.enc.name())
                    .context("키프레임을 만들려고 인코더를 다시 열다가 실패")?;
        }
        let pos = self.convert()?;
        // 인코더는 드라이버 안의 다른 통로로 텍스처를 읽는다. 변환 명령을 먼저 내보내 둔다.
        unsafe { self.ctx.Flush() };
        let out = self.enc.encode(&self.pipe.ring[pos].0, force)?;
        self.force_next = false;
        self.last_encode = t.elapsed();
        Ok(out)
    }

    /// 색 변환과 축소만 해 보고 GPU가 끝낼 때까지 걸린 시간을 잰다(측정용).
    pub fn measure_convert(&mut self) -> Result<Duration> {
        wait_gpu(&self.device, &self.ctx)?;
        let t = Instant::now();
        self.convert()?;
        wait_gpu(&self.device, &self.ctx)?;
        Ok(t.elapsed())
    }

    /// 시험용: 잡은 화면 대신 무늬를 원본 자리에 넣는다. 128x128 칸마다 바탕색이 무작위이고 픽셀마다 약한 잡음이 얹힌다.
    /// 프레임마다 내용이 완전히 달라서, 화질을 높이면 얼마든지 커지고 낮추면 작아진다(비트레이트 변경이 먹는지 볼 때 쓴다).
    pub fn inject_test_pattern(&mut self, seed: u64) {
        let (w, h) = (self.src_w, self.src_h);
        let mut buf = vec![0u8; w * h * 4];
        pattern_fill(&mut buf, w, seed);
        unsafe { self.ctx.UpdateSubresource(&self.src_tex, 0, None, buf.as_ptr() as *const _, (w * 4) as u32, 0) };
        self.has_frame = true;
    }

    /// 마지막으로 잡은 원본 화면을 0x00RRGGBB 픽셀로 읽어온다(색 비교용. 느리다).
    pub fn read_back_source(&mut self) -> Result<(usize, usize, Vec<u32>)> {
        read_bgra(&self.device, &self.ctx, &self.src_tex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::RECT;

    thread_local! {
        /// 이 가로보다 큰 인코더는 열리지 않는 것처럼 한다(다시 여는 경로 시험용).
        pub static FAIL_ABOVE: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    }

    /// 키프레임 요청을 받지 않는 인코더: 요청할 때마다 시험 프레임 없이 다시 열어 첫 프레임(키프레임)을 낸다.
    #[test]
    #[ignore = "실제 화면과 그래픽카드를 쓴다"]
    fn keyframe_without_force_support() {
        super::super::encoder::NO_KEY_REQUESTS.with(|c| c.set(true));
        let mut host = Host::open(Pick::Primary, 2, 60, 10_000_000).unwrap();
        let start = Instant::now();
        while !host.has_frame() {
            host.grab(100).unwrap();
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        let mut kinds = Vec::new();
        for i in 0..30 {
            host.grab(0).unwrap();
            if let Some(e) = host.encode(i == 0 || i == 15).unwrap() {
                kinds.push((i, e.keyframe));
            }
        }
        super::super::encoder::NO_KEY_REQUESTS.with(|c| c.set(false));
        println!("(프레임 번호, 키프레임): {kinds:?}");
        let keys: Vec<usize> = kinds.iter().filter(|k| k.1).map(|k| k.0).collect();
        assert!(keys.contains(&0) && keys.contains(&15), "요청한 자리에 키프레임이 없다: {keys:?}");
    }

    /// 인코더가 큰 크기를 거부하면 비율을 지켜 줄여 다시 연다.
    #[test]
    #[ignore = "실제 화면과 그래픽카드를 쓴다"]
    fn encoder_size_retry() {
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        FAIL_ABOVE.with(|c| c.set(2400));
        let host = Host::open_inner(Pick::All, 1, 60, 10_000_000, &[]).unwrap();
        FAIL_ABOVE.with(|c| c.set(usize::MAX));
        let (sw, sh) = host.source_size();
        let (ow, oh) = host.size();
        println!("원본 {sw}x{sh} -> 다시 열어 압축 {ow}x{oh}");
        assert!(ow <= 2400 && ow < sw);
        assert!(((ow as f64 / oh as f64) - (sw as f64 / sh as f64)).abs() < 0.02);
    }

    /// 실제 모니터 옆에 가짜 두 번째 모니터(1920x1080, 주 모니터 왼쪽 아래로 300 내려감)를 놓고 합치기 경로를 돌린다.
    /// 가짜 자리는 검정이어야 하고, 실제 모니터는 제자리에 붙어야 하며, 합친 크기는 한계에 맞춰 줄어야 한다.
    /// `cargo test --release -- --ignored fake_second_monitor --nocapture`
    #[test]
    #[ignore = "실제 화면과 그래픽카드를 쓴다"]
    fn fake_second_monitor_composite() {
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let real = crate::capture::list_monitors().unwrap()[0].clone();
        let fake =
            RECT { left: real.rect.left - 1920, top: real.rect.top + 300, right: real.rect.left, bottom: real.rect.top + 1380 };
        let mut host = Host::open_inner(Pick::All, 1, 60, 10_000_000, &[fake]).unwrap();
        let (sw, sh) = host.source_size();
        let want = crate::codec::out_size(sw, sh, 1);
        println!("합친 원본 {sw}x{sh} -> 압축 {:?} (기대 {want:?}), 인코더 {}", host.size(), host.encoder_name());
        assert_eq!(host.monitor().rect.left, fake.left);
        let start = Instant::now();
        while !host.has_frame() {
            host.grab(100).unwrap();
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        let (mut got, mut keys, mut t) = (0, 0, Duration::ZERO);
        for i in 0..60 {
            host.grab(0).unwrap();
            if let Some(e) = host.encode(i == 0).unwrap() {
                got += 1;
                keys += e.keyframe as u32;
            }
            t += host.last_encode();
        }
        println!("60프레임: 압축 {got}개, 키프레임 {keys}개, 변환+압축 평균 {:.2}ms", t.as_secs_f64() * 1000.0 / 60.0);
        let (w, h, px) = host.read_back_source().unwrap();
        assert_eq!((w, h), (sw, sh));
        let at = |x: usize, y: usize| px[y * w + x];
        // 가짜 모니터 자리(왼쪽)와 그 위아래 빈 곳은 검정.
        let fx = 0..1920usize;
        let black = fx.clone().step_by(37).all(|x| (0..h).step_by(41).all(|y| at(x, y) == 0));
        // 실제 모니터 자리(오른쪽)는 검정만은 아니다.
        let lit = (1920..w).step_by(13).any(|x| (0..h).step_by(17).any(|y| at(x, y) != 0));
        println!("가짜 자리 검정: {black}, 실제 모니터 자리에 내용 있음: {lit}");
        assert!(black && lit);
        assert!(got > 0 && keys >= 1);
        // 압축 크기는 한계 안, 비율 유지.
        let (ow, oh) = host.size();
        assert!(ow <= crate::codec::MAX_W && oh <= crate::codec::MAX_H);
        assert!(((ow as f64 / oh as f64) - (sw as f64 / sh as f64)).abs() < 0.02);
    }
}
