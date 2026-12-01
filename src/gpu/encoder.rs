//! 하드웨어 H.264 인코더: Media Foundation 변환기(MFT)를 찾아 D3D11 텍스처를 그대로 넣고 Annex B 프레임을 받는다.
//!
//! 제조사 전용 API를 쓰지 않으므로 NVIDIA, AMD, Intel 드라이버가 등록한 인코더 어느 것이든 같은 코드로 돈다.

use super::common::{scan_annexb, set_pair, take_output, variant_bool, variant_u32};
use crate::codec::Encoded;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFAttributes,
    IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateAttributes,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFNominalRange_16_235,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnum2, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoTransferMatrix_BT601, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_LowDelayVBR, eAVEncH264VProfile_High,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4, VT_UI8};
use windows::core::{GUID, Interface, PWSTR};

/// 키프레임을 요청할 때만 넣기 위해 주기를 아주 길게 잡는다. 앞에서부터 드라이버가 받아 주는 첫 값을 쓴다.
const GOP_CANDIDATES: [u32; 5] = [0x7fff_ffff, 1_000_000, 65_535, 3_000, 1_000];

/// 화질과 속도 사이의 선택(0 = 가장 빠름, 100 = 가장 좋은 화질). None이면 인코더 기본값을 그대로 둔다.
///
/// RTX 5070 Ti, 3034x1706, 10Mbps에서 잰 변환+인코딩 시간: 기본값 3.99ms, 0이면 2.59ms, 33이면 3.55ms, 100이면 8.12ms.
/// 화질 차이는 재지 않았다. 지연을 더 줄여야 하면 Some(0)이나 Some(33)으로 바꿔 화질을 눈으로 확인하고 쓴다.
const QUALITY_VS_SPEED: Option<u32> = None;

/// 다른 스레드로 넘기려고 감싼다. Media Foundation 객체는 어느 스레드에서 불러도 된다.
struct SendPtr<T>(T);
unsafe impl<T> Send for SendPtr<T> {}

pub struct Encoder {
    mft: IMFTransform,
    activate: IMFActivate,
    codec: Option<ICodecAPI>,
    /// 비동기 변환기의 이벤트(입력 요청, 출력 준비)가 오는 통로. 동기식 변환기면 None.
    events: Option<Receiver<u32>>,
    event_thread: Option<std::thread::JoinHandle<()>>,
    need_input: u32,
    have_output: u32,
    provides_samples: bool,
    out_buf_size: u32,
    name: String,
    fps: u32,
    frame_no: i64,
    /// 출력 형식에 실려 오는 SPS/PPS. 키프레임에 SPS가 없을 때 앞에 붙인다.
    seq_header: Vec<u8>,
    queue: VecDeque<Encoded>,
    /// 출력이 제때 나오지 않은 횟수(연속). 인코더가 프레임을 쥐고 있는 것으로 보이면 기다리는 시간을 줄인다.
    late: u32,
    produced: u64,
    settings: Vec<String>,
    /// 마지막 키프레임 요청(CODECAPI_AVEncVideoForceKeyFrame)을 인코더가 받았는가.
    key_ok: bool,
}

/// 속도 제어 버퍼(VBV) 크기: 몇 프레임 분량을 담을지. 작을수록 프레임 크기가 고르고(순간 전송량이 덜 튄다)
/// 키프레임 화질은 조금 떨어진다.
const BUFFER_FRAMES: u32 = 4;

/// 비트레이트와 초당 프레임으로 속도 제어 버퍼 크기(비트)를 정한다.
pub fn buffer_bits(bitrate_bps: u32, fps: u32) -> u32 {
    ((bitrate_bps as u64 * BUFFER_FRAMES as u64) / fps.max(1) as u64).clamp(64_000, u32::MAX as u64) as u32
}

impl Encoder {
    /// `luid`의 그래픽카드에 붙은 하드웨어 인코더를 차례로 열어 보고, 시험 프레임 한 장이 실제로 압축되는 첫 인코더를 쓴다.
    pub fn open(
        manager: &IMFDXGIDeviceManager,
        luid: LUID,
        w: usize,
        h: usize,
        fps: u32,
        bitrate_bps: u32,
        test_tex: &ID3D11Texture2D,
    ) -> Result<Self> {
        let candidates = enum_encoders(luid)?;
        if candidates.is_empty() {
            bail!("하드웨어 H.264 인코더를 찾지 못했습니다(그래픽 드라이버가 Media Foundation 인코더를 등록하지 않았습니다)");
        }
        let mut errors = Vec::new();
        for activate in candidates {
            let name = friendly_name(&activate);
            match Self::try_open(activate, name.clone(), manager, w, h, fps, bitrate_bps, Some(test_tex)) {
                Ok(enc) => return Ok(enc),
                Err(e) => errors.push(format!("{name}: {e:#}")),
            }
        }
        bail!("쓸 수 있는 하드웨어 H.264 인코더가 없습니다({w}x{h}): {}", errors.join(" / "))
    }

    /// 이름이 `name`인 인코더를 시험 프레임 없이 연다. 다음에 넣는 프레임이 첫 프레임(키프레임)이 된다.
    /// 키프레임 요청을 받지 않는 인코더에서 키프레임을 만들 때 쓴다.
    pub fn open_untested(
        manager: &IMFDXGIDeviceManager,
        luid: LUID,
        w: usize,
        h: usize,
        fps: u32,
        bitrate_bps: u32,
        name: &str,
    ) -> Result<Self> {
        for activate in enum_encoders(luid)? {
            if friendly_name(&activate) == name {
                return Self::try_open(activate, name.to_string(), manager, w, h, fps, bitrate_bps, None);
            }
        }
        bail!("인코더 {name}를 다시 찾지 못했습니다")
    }

    #[allow(clippy::too_many_arguments)]
    fn try_open(
        activate: IMFActivate,
        name: String,
        manager: &IMFDXGIDeviceManager,
        w: usize,
        h: usize,
        fps: u32,
        bitrate_bps: u32,
        test_tex: Option<&ID3D11Texture2D>,
    ) -> Result<Self> {
        let mft: IMFTransform = unsafe { activate.ActivateObject() }.context("인코더 활성화")?;
        let mut enc = Encoder {
            mft,
            activate,
            codec: None,
            events: None,
            event_thread: None,
            need_input: 0,
            have_output: 0,
            provides_samples: true,
            out_buf_size: 0,
            name,
            fps,
            frame_no: 0,
            seq_header: Vec::new(),
            queue: VecDeque::new(),
            late: 0,
            produced: 0,
            settings: Vec::new(),
            key_ok: true,
        };
        // 여기서부터 실패하면 enc가 버려지면서 변환기를 닫는다.
        enc.configure(manager, w, h, fps, bitrate_bps)?;
        // 시험 프레임: 설정을 받아 주고도 첫 입력에서 실패하는 인코더를 걸러낸다.
        if let Some(test_tex) = test_tex {
            let first = enc.encode(test_tex, true)?.ok_or_else(|| anyhow!("시험 프레임이 1초 안에 압축돼 나오지 않았습니다"))?;
            if !first.keyframe {
                bail!("첫 프레임이 키프레임이 아닙니다");
            }
            if !enc.key_ok {
                enc.settings.push("키프레임 요청 거부(요청 때마다 인코더를 다시 엽니다)".to_string());
            }
        }
        Ok(enc)
    }

    fn configure(&mut self, manager: &IMFDXGIDeviceManager, w: usize, h: usize, fps: u32, bitrate_bps: u32) -> Result<()> {
        unsafe {
            let attrs = self.mft.GetAttributes().context("인코더 속성")?;
            let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
            if is_async {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).context("비동기 변환기 잠금 해제")?;
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            self.mft
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("인코더에 D3D11 장치 넘기기(다른 그래픽카드의 인코더일 수 있습니다)")?;
            self.codec = self.mft.cast::<ICodecAPI>().ok();

            // 일부 드라이버는 형식을 정하기 전에 넣은 값만, 일부는 정한 뒤에 넣은 값만 받는다. 양쪽에서 넣고 뒤쪽 결과를 기록한다.
            self.apply_settings(bitrate_bps, false);

            let mut ok = false;
            let mut last_err = None;
            for color in [true, false] {
                let out_t = video_type(&MFVideoFormat_H264, w, h, fps, color)?;
                out_t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
                out_t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
                if let Err(e) = self.mft.SetOutputType(0, &out_t, 0) {
                    last_err = Some(anyhow!(e).context("인코더 출력 형식(H.264)"));
                    continue;
                }
                let in_t = video_type(&MFVideoFormat_NV12, w, h, fps, color)?;
                if let Err(e) = self.mft.SetInputType(0, &in_t, 0) {
                    last_err = Some(anyhow!(e).context("인코더 입력 형식(NV12)"));
                    continue;
                }
                ok = true;
                break;
            }
            if !ok {
                return Err(last_err.unwrap_or_else(|| anyhow!("인코더 형식 설정 실패")));
            }
            self.apply_settings(bitrate_bps, true);

            let info = self.mft.GetOutputStreamInfo(0).context("인코더 출력 정보")?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.provides_samples = info.dwFlags & provides != 0;
            self.out_buf_size = info.cbSize.max((w * h * 2) as u32);
            self.refresh_seq_header();

            if is_async {
                let generator = SendPtr(self.mft.cast::<IMFMediaEventGenerator>().context("인코더 이벤트")?);
                let (tx, rx) = channel::<u32>();
                let handle = std::thread::Builder::new()
                    .name("gpu-enc-events".into())
                    .spawn(move || {
                        let generator = generator;
                        super::common::com_init();
                        // 변환기를 닫으면(Shutdown) GetEvent가 오류를 내고 이 스레드도 끝난다.
                        while let Ok(ev) = generator.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) {
                            let ty = ev.GetType().unwrap_or(0);
                            if tx.send(ty).is_err() {
                                break;
                            }
                        }
                    })
                    .context("인코더 이벤트 스레드")?;
                self.events = Some(rx);
                self.event_thread = Some(handle);
            }
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).context("인코더 시작")?;
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).context("인코더 시작")?;
        }
        Ok(())
    }

    fn set(&self, key: &GUID, value: &VARIANT) -> bool {
        match &self.codec {
            Some(c) => unsafe { c.SetValue(key, value) }.is_ok(),
            None => false,
        }
    }

    /// 저지연 설정을 넣는다. `record`면 무엇이 적용되고 거부됐는지 적어 둔다.
    /// 받아 놓고 실제로는 다른 값으로 두는 드라이버가 있어서, 읽을 수 있는 것은 다시 읽어 함께 적는다.
    fn apply_settings(&mut self, bitrate_bps: u32, record: bool) {
        let mut log = Vec::new();
        let rc = if self.set(&CODECAPI_AVEncCommonRateControlMode, &variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32)) {
            "고정 비트레이트(CBR) 적용"
        } else if self.set(&CODECAPI_AVEncCommonRateControlMode, &variant_u32(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32)) {
            "CBR 거부, 저지연 VBR 적용"
        } else {
            "비트레이트 제어 방식 거부(인코더 기본값)"
        };
        log.push(format!("{rc}{}", self.now(&CODECAPI_AVEncCommonRateControlMode)));
        let ok = self.set(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bitrate_bps));
        let _ = self.set(&CODECAPI_AVEncCommonMaxBitRate, &variant_u32(bitrate_bps));
        log.push(format!("평균 비트레이트 {}", verdict(ok)));
        let buffer = buffer_bits(bitrate_bps, self.fps);
        let ok = self.set(&CODECAPI_AVEncCommonBufferSize, &variant_u32(buffer));
        log.push(format!(
            "속도 제어 버퍼 {}KB({BUFFER_FRAMES}프레임 분량) {}{}",
            buffer / 8 / 1024,
            verdict(ok),
            self.now(&CODECAPI_AVEncCommonBufferSize)
        ));
        let ok = self.set(&CODECAPI_AVLowLatencyMode, &variant_bool(true));
        if let Some(v) = QUALITY_VS_SPEED {
            let ok = self.set(&CODECAPI_AVEncCommonQualityVsSpeed, &variant_u32(v));
            log.push(format!("화질 대 속도 {v} {}", verdict(ok)));
        }
        log.push(format!("저지연 모드 {}{}", verdict(ok), self.now(&CODECAPI_AVLowLatencyMode)));
        let ok = self.set(&CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0));
        // 거부하는 드라이버가 있다(저지연 모드면 어차피 B프레임을 쓰지 않는다). 지금 값을 읽어 함께 적는다.
        log.push(format!("B프레임 0 {}{}", verdict(ok), self.now(&CODECAPI_AVEncMPVDefaultBPictureCount)));
        match GOP_CANDIDATES.iter().find(|&&g| self.set(&CODECAPI_AVEncMPVGOPSize, &variant_u32(g))) {
            Some(g) => log.push(format!("키프레임 주기 {g} 적용{}", self.now(&CODECAPI_AVEncMPVGOPSize))),
            None => log.push(format!("키프레임 주기 거부(인코더 기본값){}", self.now(&CODECAPI_AVEncMPVGOPSize))),
        }
        if self.codec.is_none() {
            log = vec!["ICodecAPI 없음: 저지연 설정을 넣지 못했습니다".to_string()];
        }
        if record {
            self.settings = log;
        }
    }

    /// 설정의 지금 값(표시용). 읽을 수 없으면 그렇게 적는다.
    fn now(&self, key: &GUID) -> String {
        match self.get_value(key) {
            Some(v) => format!("(현재 값 {v})"),
            None => "(현재 값은 읽을 수 없음)".to_string(),
        }
    }

    /// 정수나 참거짓 설정 값을 읽는다.
    fn get_value(&self, key: &GUID) -> Option<u64> {
        let codec = self.codec.as_ref()?;
        unsafe {
            let var = codec.GetValue(key).ok()?;
            let inner = &*var.Anonymous.Anonymous;
            match inner.vt {
                VT_UI4 => Some(inner.Anonymous.ulVal as u64),
                VT_UI8 => Some(inner.Anonymous.ullVal),
                VT_BOOL => Some((inner.Anonymous.boolVal.0 != 0) as u64),
                _ => None,
            }
        }
    }

    fn refresh_seq_header(&mut self) {
        unsafe {
            let Ok(t) = self.mft.GetOutputCurrentType(0) else { return };
            let Ok(size) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else { return };
            let mut buf = vec![0u8; size as usize];
            if size > 0 && t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None).is_ok() {
                self.seq_header = buf;
            }
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// 저지연 설정 가운데 적용된 것과 거부된 것(화면 표시용).
    pub fn settings(&self) -> &[String] {
        &self.settings
    }

    /// 다시 만들지 않고 실행 중에 비트레이트를 바꾼다.
    pub fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        let codec = self.codec.as_ref().ok_or_else(|| anyhow!("이 인코더는 실행 중 설정 변경(ICodecAPI)을 지원하지 않습니다"))?;
        unsafe {
            codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bps)).context("비트레이트 변경")?;
            // 고정 비트레이트에서는 최대값도 함께 내려야 실제 출력이 따라온다. 받지 않는 인코더는 넘어간다.
            let _ = codec.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &variant_u32(bps));
            // 버퍼도 같은 프레임 수 분량으로 맞춘다(실행 중 변경을 받지 않는 인코더는 넘어간다).
            let _ = codec.SetValue(&CODECAPI_AVEncCommonBufferSize, &variant_u32(buffer_bits(bps, self.fps)));
        }
        Ok(())
    }

    /// 마지막 키프레임 요청을 받았는가. 거부하는 인코더는 다시 열어서 키프레임을 만든다.
    pub fn key_requests_ok(&self) -> bool {
        self.key_ok
    }

    /// 지금까지 내놓은 압축 프레임 수.
    pub fn produced(&self) -> u64 {
        self.produced
    }

    /// 이벤트를 하나 받아 센다. `deadline`까지 아무것도 안 오면 false.
    fn pump(&mut self, deadline: Instant) -> Result<bool> {
        let Some(rx) = &self.events else { return Ok(false) };
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(ty) => {
                if ty == METransformNeedInput.0 as u32 {
                    self.need_input += 1;
                } else if ty == METransformHaveOutput.0 as u32 {
                    self.have_output += 1;
                }
                Ok(true)
            }
            Err(RecvTimeoutError::Timeout) => Ok(false),
            Err(RecvTimeoutError::Disconnected) => bail!("인코더가 멈췄습니다(이벤트 통로가 닫혔습니다)"),
        }
    }

    /// NV12 텍스처 한 장을 압축한다. 인코더가 이번 호출 안에 내놓지 않으면 None(다음 호출 때 나온다).
    pub fn encode(&mut self, tex: &ID3D11Texture2D, force_keyframe: bool) -> Result<Option<Encoded>> {
        if force_keyframe {
            self.key_ok = !no_key_requests() && self.set(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
            // 아직 아무것도 내놓지 않았으면 첫 프레임이 어차피 키프레임이다.
            if !self.key_ok && self.produced > 0 {
                bail!("인코더가 키프레임 요청을 받아 주지 않습니다");
            }
        }
        let sample = unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false).context("MFCreateDXGISurfaceBuffer")?;
            let sample = MFCreateSample().context("MFCreateSample")?;
            sample.AddBuffer(&buffer)?;
            let fps = self.fps.max(1) as i64;
            sample.SetSampleTime(self.frame_no * 10_000_000 / fps)?;
            sample.SetSampleDuration(10_000_000 / fps)?;
            sample
        };
        self.frame_no += 1;

        if self.events.is_some() {
            // 밀린 이벤트를 먼저 비운다.
            while self.pump(Instant::now())? {}
            let deadline = Instant::now() + Duration::from_secs(1);
            while self.need_input == 0 {
                if !self.pump(deadline)? {
                    bail!("인코더가 1초 동안 입력을 받지 않습니다");
                }
            }
            unsafe { self.mft.ProcessInput(0, &sample, 0) }.context("인코더 ProcessInput")?;
            self.need_input -= 1;
            // 넣은 프레임이 이번 호출 안에 나오기를 기다린다. 계속 늦으면(프레임을 쥐고 있는 인코더) 오래 기다리지 않는다.
            let budget = if self.produced == 0 {
                Duration::from_secs(1)
            } else if self.late >= 3 {
                Duration::from_millis(2)
            } else {
                Duration::from_millis(200)
            };
            let deadline = Instant::now() + budget;
            while self.have_output == 0 && self.queue.is_empty() {
                if !self.pump(deadline)? {
                    break;
                }
            }
            if self.have_output == 0 && self.queue.is_empty() {
                self.late += 1;
            } else {
                self.late = 0;
            }
            while self.have_output > 0 {
                self.have_output -= 1;
                self.pull_output()?;
            }
        } else {
            unsafe { self.mft.ProcessInput(0, &sample, 0) }.context("인코더 ProcessInput")?;
            while self.pull_output()? {}
        }
        Ok(self.queue.pop_front())
    }

    /// 압축된 프레임 하나를 꺼내 대기열에 넣는다. 꺼낸 것이 있으면 true.
    fn pull_output(&mut self) -> Result<bool> {
        let own_sample = if self.provides_samples {
            None
        } else {
            unsafe {
                let buffer = MFCreateMemoryBuffer(self.out_buf_size).context("MFCreateMemoryBuffer")?;
                let sample = MFCreateSample().context("MFCreateSample")?;
                sample.AddBuffer(&buffer)?;
                Some(sample)
            }
        };
        let mut buf = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(own_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let r = unsafe { self.mft.ProcessOutput(0, std::slice::from_mut(&mut buf), &mut status) };
        let sample: Option<IMFSample> = take_output(&mut buf);
        match r {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                unsafe {
                    let t = self.mft.GetOutputAvailableType(0, 0).context("인코더 출력 형식 변경")?;
                    self.mft.SetOutputType(0, &t, 0).context("인코더 출력 형식 변경")?;
                }
                self.refresh_seq_header();
                return Ok(false);
            }
            Err(e) => return Err(e).context("인코더 ProcessOutput"),
        }
        let Some(sample) = sample else { return Ok(false) };
        let mut data = unsafe {
            let buffer = sample.ConvertToContiguousBuffer().context("인코더 출력 버퍼")?;
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut p, None, Some(&mut len)).context("인코더 출력 버퍼 잠금")?;
            let data = std::slice::from_raw_parts(p, len as usize).to_vec();
            let _ = buffer.Unlock();
            data
        };
        if data.is_empty() {
            return Ok(false);
        }
        let (starts, has_sps, idr) = scan_annexb(&data);
        if !starts {
            bail!("인코더 출력이 Annex B 형식이 아닙니다(시작 코드 없음)");
        }
        if idr && !has_sps {
            if self.seq_header.is_empty() {
                self.refresh_seq_header();
            }
            if self.seq_header.is_empty() {
                bail!("키프레임에 SPS/PPS가 없고 인코더가 따로 알려 주지도 않습니다");
            }
            let mut with_header = self.seq_header.clone();
            with_header.extend_from_slice(&data);
            data = with_header;
        }
        self.produced += 1;
        self.queue.push_back(Encoded { data, keyframe: idr });
        Ok(true)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            // 변환기를 닫아야 이벤트 스레드가 끝나고 드라이버 쪽 인코더 세션이 풀린다.
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
        // 이벤트 스레드가 끝나는 것을 잠깐 기다린다. 끝나지 않으면 붙잡지 않고 알리기만 한다.
        if let Some(handle) = self.event_thread.take() {
            let deadline = Instant::now() + Duration::from_millis(500);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                eprintln!("경고: 인코더 이벤트 스레드가 끝나지 않았습니다");
            }
        }
    }
}

thread_local! {
    /// 시험용: 키프레임 요청을 받지 않는 인코더인 것처럼 한다.
    pub static NO_KEY_REQUESTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn no_key_requests() -> bool {
    cfg!(test) && NO_KEY_REQUESTS.with(|c| c.get())
}

fn verdict(ok: bool) -> &'static str {
    if ok { "적용" } else { "거부" }
}

/// H.264 또는 NV12 영상 형식. `color`면 색 정보(BT.601 제한 범위)도 적는다.
fn video_type(subtype: &GUID, w: usize, h: usize, fps: u32, color: bool) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType().context("MFCreateMediaType")?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        set_pair(&t, &MF_MT_FRAME_SIZE, w as u32, h as u32)?;
        set_pair(&t, &MF_MT_FRAME_RATE, fps.max(1), 1)?;
        set_pair(&t, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        if color {
            t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32)?;
            t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        }
        Ok(t)
    }
}

/// 하드웨어 H.264 인코더 목록. 가능하면 캡처하는 그래픽카드의 것만 고른다.
fn enum_encoders(luid: LUID) -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        let mut filtered = false;
        let mut attrs: Option<IMFAttributes> = None;
        if MFCreateAttributes(&mut attrs, 1).is_ok()
            && let Some(attrs) = attrs
        {
            let bytes = std::slice::from_raw_parts(&luid as *const LUID as *const u8, std::mem::size_of::<LUID>());
            if attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes).is_ok() {
                filtered =
                    MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &attrs, &mut list, &mut count)
                        .is_ok()
                        && count > 0;
            }
        }
        if !filtered {
            if !list.is_null() {
                CoTaskMemFree(Some(list as *const _));
                list = std::ptr::null_mut();
            }
            count = 0;
            MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut list, &mut count)
                .context("MFTEnumEx(하드웨어 H.264 인코더)")?;
        }
        let mut out = Vec::new();
        if !list.is_null() {
            for i in 0..count as usize {
                if let Some(a) = list.add(i).read() {
                    out.push(a);
                }
            }
            CoTaskMemFree(Some(list as *const _));
        }
        Ok(out)
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len).is_err() || p.is_null() {
            return "이름 없는 하드웨어 인코더".to_string();
        }
        let name = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        name
    }
}
