//! GPU 경로: 화면을 CPU로 읽어오지 않고 그래픽카드 안에서 캡처, 색 변환, H.264 압축을 하고(호스트),
//! 받은 영상을 그래픽카드로 풀어 바로 창에 그린다(클라이언트). 지연을 줄이는 핵심 경로다.
//!
//! 이 파일의 공개 함수 모양은 다른 모듈과의 약속이다. 모양을 바꾸지 말고 속만 채운다.
//!
//! 속은 하위 모듈에 있다.
//! - `host`: Desktop Duplication -> 비디오 프로세서(BGRA -> NV12, 축소) -> `encoder`
//! - `encoder`: Media Foundation 하드웨어 H.264 인코더(제조사 공통)
//! - `viewer`: Media Foundation H.264 디코더(DXVA) -> 비디오 프로세서 -> 플립 모델 스왑체인
//! - `hwtest`: 위 경로를 네트워크 없이 돌려 재는 시험
//!
//! 색 약속: 영상은 BT.601 제한 범위(16~235)다. 소프트웨어 경로(`codec`)와 같아서 한쪽만 GPU 경로여도 색이 맞는다.
//!
//! 스레드: `GpuHost`와 `GpuViewer`는 각각 만든 스레드에서만 쓴다. COM 초기화(다중 스레드 방식)와
//! Media Foundation 시작은 `new` 안에서 알아서 한다. 부르는 쪽이 먼저 COM을 초기화했어도 괜찮다.

pub(crate) mod common;
pub(crate) mod decoder;
pub(crate) mod encoder;
pub(crate) mod host;
pub(crate) mod hwtest;
pub(crate) mod resample;
pub(crate) mod viewer;

use crate::capture::{Grab, MonitorInfo, Pick};
use crate::codec::Encoded;
use crate::ctrl::Target;
use anyhow::Result;
use std::path::PathBuf;
use std::time::Duration;
use windows::Win32::Foundation::HWND;

/// 호스트 쪽. 한 스레드에서만 쓴다.
pub struct GpuHost {
    inner: host::Host,
}

impl GpuHost {
    /// `monitor`가 None이면 주 모니터, `capture::ALL_MONITORS`(255)면 모든 모니터. `scale`은 1~4(1 = 원본).
    /// 하드웨어 인코더가 없으면 오류.
    pub fn new(monitor: Option<usize>, scale: usize, fps: u32, bitrate_bps: u32) -> Result<Self> {
        Ok(GpuHost { inner: host::Host::new(monitor, scale, fps, bitrate_bps)? })
    }
    /// 모니터 하나 또는 모든 모니터(가상 데스크톱 배치대로 한 장에 합친다). 합친 크기가 한계(4096x2304)를 넘으면
    /// 비율을 지켜 줄이고, 인코더가 그 크기를 못 열면 더 줄여 다시 연다.
    /// 모니터들이 서로 다른 그래픽카드에 붙어 있으면 오류(CPU 경로로 합쳐야 한다).
    pub fn new_target(target: Target, scale: usize, fps: u32, bitrate_bps: u32) -> Result<Self> {
        Ok(GpuHost { inner: host::Host::open(Pick::from_target(target), scale, fps, bitrate_bps)? })
    }
    /// 잡는 모니터. 모든 모니터면 이름 "모든 모니터", 사각형은 모든 모니터를 감싸는 것.
    pub fn monitor(&self) -> &MonitorInfo {
        self.inner.monitor()
    }
    pub fn target(&self) -> Target {
        self.inner.target()
    }
    /// 마지막 압축(색 변환 + 인코딩)에 걸린 시간.
    pub fn last_encode(&self) -> Duration {
        self.inner.last_encode()
    }
    /// 압축해서 내보내는 영상의 (가로, 세로). 짝수.
    pub fn size(&self) -> (usize, usize) {
        self.inner.size()
    }
    /// 최대 `timeout_ms` 동안 새 화면을 기다린다. 뜻은 `capture::Capturer::grab`과 같다.
    pub fn grab(&mut self, timeout_ms: u32) -> Result<Grab> {
        self.inner.grab(timeout_ms)
    }
    pub fn has_frame(&self) -> bool {
        self.inner.has_frame()
    }
    /// 마지막으로 잡은 화면을 압축한다. 결과는 Annex B 형식의 프레임 하나. 인코더가 아직 내놓지 않으면 None.
    /// `force_keyframe`이면 이 프레임을 키프레임(IDR, SPS/PPS 포함)으로 만든다. 주기적 키프레임은 넣지 않는다.
    ///
    /// 만든 뒤 처음 압축하는 프레임은 요청하지 않아도 키프레임이다. 아직 잡은 화면이 없으면 None.
    pub fn encode(&mut self, force_keyframe: bool) -> Result<Option<Encoded>> {
        self.inner.encode(force_keyframe)
    }
    pub fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        self.inner.set_bitrate(bps)
    }
    /// 쓰고 있는 인코더 이름(화면 표시용).
    pub fn encoder_name(&self) -> &str {
        self.inner.encoder_name()
    }
}

/// 클라이언트 쪽. 창을 만든 스레드에서만 쓴다.
pub struct GpuViewer {
    inner: viewer::Viewer,
}

impl GpuViewer {
    /// `hwnd` 창에 그릴 준비를 한다. 하드웨어 디코더를 못 쓰면 오류.
    pub fn new(hwnd: HWND) -> Result<Self> {
        Ok(GpuViewer { inner: viewer::Viewer::new(hwnd)? })
    }
    /// Annex B 형식의 프레임 하나를 푼다. 새 그림이 나왔으면 true.
    pub fn decode(&mut self, data: &[u8]) -> Result<bool> {
        self.inner.decode(data)
    }
    /// 마지막 그림을 창에 그린다. 창 크기가 바뀌었으면 맞추고, 비율을 유지하며 남는 곳은 검게 둔다.
    /// 수직 동기를 기다리지 않는다.
    pub fn present(&mut self) -> Result<()> {
        self.inner.present()
    }
    /// 마지막 그림의 (가로, 세로). 아직 없으면 None.
    pub fn size(&self) -> Option<(usize, usize)> {
        self.inner.size()
    }
    /// 마지막 그림을 0x00RRGGBB 픽셀로 읽어온다(시험과 PNG 저장용. 느려도 된다).
    pub fn read_back(&mut self) -> Result<(usize, usize, Vec<u32>)> {
        self.inner.read_back()
    }
    pub fn decoder_name(&self) -> &str {
        self.inner.decoder_name()
    }
}

pub struct HwtestOpts {
    pub monitor: Option<usize>,
    pub scale: usize,
    pub fps: u32,
    pub mbps: u32,
    pub frames: u32,
    /// 마지막으로 푼 그림을 저장할 PNG 경로.
    pub png: Option<PathBuf>,
    /// 창을 띄워 실제로 그리면서 잰다.
    pub window: bool,
}

/// 네트워크 없이 GPU 경로만 돌려 단계별 시간을 잰다(`selftest`의 GPU판).
pub fn hwtest(opts: HwtestOpts) -> Result<()> {
    hwtest::run(opts)
}
