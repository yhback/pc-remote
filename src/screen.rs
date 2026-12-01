//! 화면 잡기와 압축(호스트 쪽). 모니터 하나 또는 모든 모니터를 한 화면으로 잡는다.
//!
//! 약속(담당: 다중 모니터 작업):
//! - `Source::open_target(opts, target, force_cpu)`: target이 `Target::All`이면 모든 모니터를 가상 데스크톱 배치대로 한 장에
//!   합친다(빈 곳은 검정). 합친 크기가 인코더 한계(가로 4096, 세로 2304)를 넘으면 비율을 지켜 줄이고, 인코더가 그 크기를
//!   못 열면 더 줄여 다시 연다. 모니터들이 서로 다른 그래픽카드에 붙어 있으면 CPU 경로로 합친다.
//! - `Source::open(opts, force_cpu)`: `opts.monitor`를 따른다. None이면 주 모니터, `capture::ALL_MONITORS`(255)면 모든 모니터.
//! - `monitors()`: 이 PC의 모니터 목록(ctrl::MonInfo). 이름은 모니터가 알려 준 이름(예: LG FULL HD), 없으면 "모니터 N".
//!   번호는 `capture::list_monitors`의 index와 같다. `target()`: 지금 잡는 것.
//! - `input_rect()`: 받은 마우스 좌표(0..=65535)를 펼칠 가상 데스크톱 영역(RECT). 모니터 하나면 그 모니터,
//!   All이면 모든 모니터를 감싸는 사각형. 영상 한 장이 정확히 이 사각형을 담는다.
//! - `last_encode_us()`: 마지막 `encode`(CPU 경로는 축소 + 압축, GPU 경로는 색 변환 + 압축)에 걸린 시간(마이크로초).
//! - 모니터를 바꿀 때는 새 Source를 열고(크기가 바뀔 수 있다) 첫 프레임은 키프레임이다.
//! - 환경변수 SKYLANE_TEST_PATTERN=1이면 화면 대신 계속 바뀌는 무늬를 낸다(grab이 약 240Hz로 New. 전송 프레임 수 측정용).

use crate::capture::{Capturer, Grab, MonitorInfo, Pick};
use crate::codec::{Encoded, H264Encoder, Scaler, out_size, shrink};
use crate::ctrl::{MonInfo, Target};
use crate::gpu::GpuHost;
use crate::host::HostOpts;
use anyhow::{Result, bail};
use std::time::Instant;
use windows::Win32::Foundation::RECT;

enum Inner {
    Cpu { cap: Capturer, scaler: Scaler, enc: H264Encoder },
    Gpu(GpuHost),
}

/// 화면을 잡아 압축한다(그래픽카드 경로 또는 CPU 경로).
pub struct Source {
    inner: Inner,
    last_encode_us: u32,
}

impl Source {
    pub fn open(opts: &HostOpts, force_cpu: bool) -> Result<Self> {
        Self::open_pick(opts, Pick::from_option(opts.monitor), force_cpu)
    }

    /// 모니터 하나(`Target::Monitor(번호)`) 또는 모든 모니터(`Target::All`)를 잡는다.
    pub fn open_target(opts: &HostOpts, target: Target, force_cpu: bool) -> Result<Self> {
        Self::open_pick(opts, Pick::from_target(target), force_cpu)
    }

    /// `open_target`과 같지만 프레임 수와 화질을 따로 준다(연결 중에 바꿀 때).
    pub fn open_target_with(opts: &HostOpts, target: Target, fps: u32, mbps: u32, force_cpu: bool) -> Result<Self> {
        Self::open_with(Pick::from_target(target), opts.scale, fps, mbps, opts.software || force_cpu)
    }

    fn open_pick(opts: &HostOpts, pick: Pick, force_cpu: bool) -> Result<Self> {
        Self::open_with(pick, opts.scale, opts.fps, opts.mbps, opts.software || force_cpu)
    }

    fn open_with(pick: Pick, scale: usize, fps: u32, mbps: u32, cpu_only: bool) -> Result<Self> {
        let bps = mbps.saturating_mul(1_000_000);
        if !cpu_only {
            match crate::gpu::GpuHost::new(pick_option(pick), scale, fps, bps) {
                Ok(g) => return Ok(Source { inner: Inner::Gpu(g), last_encode_us: 0 }),
                Err(e) => println!("그래픽카드 압축을 쓸 수 없어 CPU로 압축합니다: {e:#}"),
            }
        }
        let cap = Capturer::open(pick)?;
        let (src_w, src_h) = (cap.width() as usize, cap.height() as usize);
        if !(1..=4).contains(&scale) {
            bail!("scale은 1~4여야 합니다");
        }
        let (mut w, mut h) = out_size(src_w, src_h, scale);
        loop {
            let scaler = Scaler::to_size(src_w, src_h, w, h)?;
            match H264Encoder::new(scaler.out_w, scaler.out_h, fps, bps) {
                Ok(enc) => return Ok(Source { inner: Inner::Cpu { cap, scaler, enc }, last_encode_us: 0 }),
                Err(e) => match shrink(w, h) {
                    Some(next) => {
                        println!("{w}x{h}로 압축을 시작하지 못해 {}x{}로 다시 엽니다: {e:#}", next.0, next.1);
                        (w, h) = next;
                    }
                    None => return Err(e),
                },
            }
        }
    }

    /// 잡는 모니터. 모든 모니터면 이름 "모든 모니터"(번호 255), 사각형은 모든 모니터를 감싸는 것.
    pub fn monitor(&self) -> &MonitorInfo {
        match &self.inner {
            Inner::Cpu { cap, .. } => &cap.monitor,
            Inner::Gpu(g) => g.monitor(),
        }
    }
    /// 압축해서 내보내는 영상의 (가로, 세로). 짝수.
    pub fn size(&self) -> (usize, usize) {
        match &self.inner {
            Inner::Cpu { scaler, .. } => (scaler.out_w, scaler.out_h),
            Inner::Gpu(g) => g.size(),
        }
    }
    pub fn name(&self) -> String {
        match &self.inner {
            Inner::Cpu { .. } => "CPU(OpenH264)".into(),
            Inner::Gpu(g) => g.encoder_name().to_string(),
        }
    }
    /// 그래픽카드로 압축하는가.
    pub fn is_gpu(&self) -> bool {
        matches!(self.inner, Inner::Gpu(_))
    }
    /// 최대 `timeout_ms` 동안 새 화면을 기다린다. 모든 모니터면 어느 모니터든 새 화면이 오면 New.
    pub fn grab(&mut self, timeout_ms: u32) -> Result<Grab> {
        match &mut self.inner {
            Inner::Cpu { cap, .. } => cap.grab(timeout_ms),
            Inner::Gpu(g) => g.grab(timeout_ms),
        }
    }
    pub fn has_frame(&self) -> bool {
        match &self.inner {
            Inner::Cpu { cap, .. } => cap.has_frame(),
            Inner::Gpu(g) => g.has_frame(),
        }
    }
    pub fn encode(&mut self, key: bool) -> Result<Option<Encoded>> {
        let t = Instant::now();
        let out = match &mut self.inner {
            Inner::Cpu { cap, scaler, enc } => {
                if !cap.has_frame() {
                    return Ok(None);
                }
                enc.encode(scaler.run(cap.frame()), key)
            }
            Inner::Gpu(g) => g.encode(key),
        };
        self.last_encode_us = t.elapsed().as_micros().min(u32::MAX as u128) as u32;
        out
    }
    /// 마지막 `encode`에 걸린 시간(마이크로초). 아직 압축하지 않았으면 0.
    pub fn last_encode_us(&self) -> u32 {
        self.last_encode_us
    }
    /// 실행 중에 비트레이트를 바꾼다. CPU 경로는 지원하지 않는다(새로 열어야 한다).
    pub fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        match &mut self.inner {
            Inner::Cpu { .. } => bail!("CPU 압축은 실행 중 비트레이트 변경을 지원하지 않습니다"),
            Inner::Gpu(g) => g.set_bitrate(bps),
        }
    }

    pub fn target(&self) -> Target {
        match &self.inner {
            Inner::Cpu { cap, .. } => cap.target(),
            Inner::Gpu(g) => g.target(),
        }
    }
    pub fn input_rect(&self) -> RECT {
        self.monitor().rect
    }
    /// 이 PC의 모니터 목록(`monitors()`와 같다).
    pub fn monitors(&self) -> Vec<MonInfo> {
        monitors()
    }
}

fn pick_option(pick: Pick) -> Option<usize> {
    match pick {
        Pick::Primary => None,
        Pick::Index(i) => Some(i),
        Pick::All => Some(crate::capture::ALL_MONITORS),
    }
}

/// 이 PC의 모니터 목록. 이름은 모니터가 알려 준 이름(예: LG FULL HD), 없으면 "모니터 N".
pub fn monitors() -> Vec<MonInfo> {
    crate::capture::list_monitors().unwrap_or_default().into_iter().map(|m| to_mon_info(&m)).collect()
}

fn to_mon_info(m: &MonitorInfo) -> MonInfo {
    MonInfo {
        index: m.index.min(254) as u8,
        name: m.label.clone(),
        x: m.rect.left,
        y: m.rect.top,
        w: m.width() as i32,
        h: m.height() as i32,
        primary: m.primary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::ALL_MONITORS;

    #[test]
    fn pick_round_trip() {
        for p in [Pick::Primary, Pick::Index(0), Pick::Index(3), Pick::All] {
            assert_eq!(Pick::from_option(pick_option(p)), p);
        }
        assert_eq!(pick_option(Pick::All), Some(ALL_MONITORS));
    }

    #[test]
    fn mon_info_uses_label() {
        let m = MonitorInfo {
            index: 1,
            name: "\\\\.\\DISPLAY2".into(),
            label: "LG FULL HD".into(),
            rect: RECT { left: -1920, top: 0, right: 0, bottom: 1080 },
            primary: false,
            rotated: false,
        };
        assert_eq!(
            to_mon_info(&m),
            MonInfo { index: 1, name: "LG FULL HD".into(), x: -1920, y: 0, w: 1920, h: 1080, primary: false }
        );
    }

    /// 실제 화면으로 모니터 하나와 모든 모니터를 CPU와 GPU 경로에서 열어 보고 몇 프레임 압축한다.
    /// `cargo test --release -- --ignored real_sources --nocapture`
    #[test]
    #[ignore = "실제 화면을 잡는다"]
    fn real_sources() {
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let list = monitors();
        println!("모니터 목록: {list:?}");
        for software in [false, true] {
            for target in [Target::Monitor(list[0].index), Target::All] {
                let mut src = Source::open_with(Pick::from_target(target), 1, 60, 10, software).unwrap();
                let r = src.input_rect();
                assert_eq!(src.target(), target);
                let mut got = 0;
                for i in 0..40 {
                    src.grab(20).unwrap();
                    if let Some(e) = src.encode(i == 0).unwrap() {
                        assert!(i > 0 || e.keyframe);
                        got += 1;
                    }
                }
                println!(
                    "{} {:?}: 입력 영역 ({},{})-({},{}), 영상 {:?}, 압축 프레임 {got}개, 마지막 압축 {}us",
                    src.name(),
                    target,
                    r.left,
                    r.top,
                    r.right,
                    r.bottom,
                    src.size(),
                    src.last_encode_us()
                );
                assert!(got > 0);
            }
        }
        // `--monitor 255`도 모든 모니터다.
        let src = Source::open_with(Pick::from_option(Some(ALL_MONITORS)), 1, 60, 10, true).unwrap();
        assert_eq!(src.target(), Target::All);
    }
}
