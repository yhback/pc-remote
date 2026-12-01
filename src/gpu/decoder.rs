//! 하드웨어 H.264 디코더: Windows에 들어 있는 H.264 디코더 변환기(MFT)에 D3D11 장치를 넘겨 DXVA로 푼다.
//! 그래픽카드 제조사와 상관없이 같은 코드로 돈다. 결과는 그래픽카드 안의 NV12 텍스처다.

use super::common::{adapter_name, get_pair, take_output, variant_bool, variant_u32};
use anyhow::{Context, Result, anyhow, bail};
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_DECODER_PROFILE_H264_VLD_NOFGT, ID3D11Device, ID3D11Texture2D, ID3D11VideoDevice,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVDecVideoAcceleration_H264, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_MixedInterlaceOrProgressive,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

/// 풀린 그림 한 장. `_sample`을 쥐고 있는 동안 디코더가 이 텍스처를 다시 쓰지 않는다.
pub struct Picture {
    _sample: IMFSample,
    pub tex: ID3D11Texture2D,
    /// 텍스처 배열 안에서의 번호.
    pub index: u32,
}

pub struct Decoder {
    mft: IMFTransform,
    name: String,
    frame_no: i64,
    /// 그림에서 실제로 보이는 영역 (x, y, 가로, 세로). 텍스처는 16의 배수로 올림한 크기라 더 클 수 있다.
    crop: Option<(i32, i32, usize, usize)>,
    last: Option<Picture>,
    /// 출력 형식(해상도)이 바뀔 때마다 오른다. 그리는 쪽이 이것을 보고 다시 준비한다.
    generation: u64,
    low_latency: bool,
}

impl Decoder {
    pub fn new(device: &ID3D11Device, manager: &IMFDXGIDeviceManager) -> Result<Self> {
        // 그래픽카드가 H.264 풀기를 지원하는지 먼저 본다. 지원하지 않으면 디코더가 말없이 CPU로 풀어 버린다.
        let vdev: ID3D11VideoDevice = device.cast().context("이 그래픽카드는 D3D11 영상 처리를 지원하지 않습니다")?;
        let supported = unsafe {
            (0..vdev.GetVideoDecoderProfileCount())
                .any(|i| vdev.GetVideoDecoderProfile(i).map(|g| g == D3D11_DECODER_PROFILE_H264_VLD_NOFGT).unwrap_or(false))
        };
        if !supported {
            bail!("이 그래픽카드({})는 H.264 하드웨어 디코딩을 지원하지 않습니다", adapter_name(device));
        }
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                .context("H.264 디코더(MFT)를 만들지 못했습니다")?;
            let attrs = mft.GetAttributes().context("디코더 속성")?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                bail!("H.264 디코더가 D3D11 가속을 지원하지 않습니다");
            }
            // 프레임을 쌓아 두지 않고 푸는 대로 내놓게 한다.
            let mut low_latency = attrs.SetUINT32(&MF_LOW_LATENCY, 1).is_ok();
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("디코더에 D3D11 장치 넘기기(하드웨어 가속을 쓸 수 없습니다)")?;
            if let Ok(codec) = mft.cast::<ICodecAPI>() {
                if codec.SetValue(&CODECAPI_AVLowLatencyMode, &variant_bool(true)).is_ok()
                    || codec.SetValue(&CODECAPI_AVLowLatencyMode, &variant_u32(1)).is_ok()
                {
                    low_latency = true;
                }
                let _ = codec.SetValue(&CODECAPI_AVDecVideoAcceleration_H264, &variant_u32(1));
            }

            let in_t = MFCreateMediaType().context("MFCreateMediaType")?;
            in_t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            in_t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32)?;
            mft.SetInputType(0, &in_t, 0).context("디코더 입력 형식(H.264)")?;

            let name = format!("Microsoft H.264 디코더 MFT(DXVA, {})", adapter_name(device));
            let mut dec = Decoder { mft, name, frame_no: 0, crop: None, last: None, generation: 0, low_latency };
            dec.select_output_type()?;
            // 해상도는 첫 프레임을 받아 봐야 안다.
            dec.crop = None;
            dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).context("디코더 시작")?;
            dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).context("디코더 시작")?;
            Ok(dec)
        }
    }

    /// 디코더가 내놓을 수 있는 형식 가운데 NV12를 고르고, 보이는 영역을 읽어 둔다.
    fn select_output_type(&mut self) -> Result<()> {
        unsafe {
            let mut i = 0;
            while let Ok(t) = self.mft.GetOutputAvailableType(0, i) {
                i += 1;
                if t.GetGUID(&MF_MT_SUBTYPE).map(|g| g == MFVideoFormat_NV12).unwrap_or(false) {
                    self.mft.SetOutputType(0, &t, 0).context("디코더 출력 형식(NV12)")?;
                    self.crop = visible_area(&t);
                    self.generation += 1;
                    return Ok(());
                }
            }
        }
        bail!("디코더가 NV12 출력을 지원하지 않습니다")
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn low_latency(&self) -> bool {
        self.low_latency
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// 마지막 그림과 그 안에서 보이는 영역.
    pub fn picture(&self) -> Option<(&Picture, (i32, i32, usize, usize))> {
        match (&self.last, self.crop) {
            (Some(p), Some(c)) => Some((p, c)),
            _ => None,
        }
    }

    /// Annex B 프레임 하나를 넣고, 나온 그림이 있으면 마지막 것을 쥔다. 새 그림이 나왔으면 true.
    pub fn decode(&mut self, data: &[u8]) -> Result<bool> {
        if data.is_empty() {
            return Ok(false);
        }
        let sample = unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32).context("MFCreateMemoryBuffer")?;
            let mut p = std::ptr::null_mut();
            buffer.Lock(&mut p, None, None).context("디코더 입력 버퍼 잠금")?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            let _ = buffer.Unlock();
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample().context("MFCreateSample")?;
            sample.AddBuffer(&buffer)?;
            // 시간은 순서만 맞으면 된다(바로 그리므로 쓰지 않는다).
            sample.SetSampleTime(self.frame_no * 10_000)?;
            sample.SetSampleDuration(10_000)?;
            sample
        };
        self.frame_no += 1;
        let mut got = false;
        let mut tries = 0;
        loop {
            match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(e) if e.code() == MF_E_NOTACCEPTING && tries < 8 => {
                    // 디코더가 내놓을 그림을 쥐고 있다. 먼저 비운다.
                    tries += 1;
                    got |= self.drain()?;
                }
                Err(e) => return Err(e).context("디코더 ProcessInput"),
            }
        }
        got |= self.drain()?;
        Ok(got)
    }

    /// 디코더가 내놓을 수 있는 그림을 모두 꺼낸다. 하나라도 나왔으면 true.
    fn drain(&mut self) -> Result<bool> {
        let mut got = false;
        for _ in 0..64 {
            let info = unsafe { self.mft.GetOutputStreamInfo(0) }.context("디코더 출력 정보")?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            if info.dwFlags & provides == 0 {
                bail!("디코더가 하드웨어 가속으로 돌지 않습니다(그래픽카드 텍스처를 내놓지 않습니다)");
            }
            let mut buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let r = unsafe { self.mft.ProcessOutput(0, std::slice::from_mut(&mut buf), &mut status) };
            let sample = take_output(&mut buf);
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // 해상도가 정해졌거나 바뀌었다. 옛 그림은 버리고 출력 형식을 다시 고른다.
                    self.last = None;
                    self.select_output_type()?;
                    continue;
                }
                Err(e) => return Err(e).context("디코더 ProcessOutput"),
            }
            let Some(sample) = sample else { continue };
            let (tex, index) = unsafe {
                let buffer = sample.GetBufferByIndex(0).context("디코더 출력 버퍼")?;
                let dxgi: IMFDXGIBuffer = buffer
                    .cast()
                    .map_err(|_| anyhow!("디코더가 하드웨어 가속으로 돌지 않습니다(출력이 그래픽카드 텍스처가 아닙니다)"))?;
                let mut raw = std::ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw).context("IMFDXGIBuffer::GetResource")?;
                if raw.is_null() {
                    bail!("디코더 출력 텍스처가 없습니다");
                }
                // GetResource가 참조 수를 올려서 준다. from_raw가 그 참조를 넘겨받는다.
                (ID3D11Texture2D::from_raw(raw), dxgi.GetSubresourceIndex().context("GetSubresourceIndex")?)
            };
            if self.crop.is_none() {
                // 형식 변경 알림 없이 그림이 나온 경우. 지금 형식에서 크기를 읽는다.
                self.crop = unsafe { self.mft.GetOutputCurrentType(0) }.ok().and_then(|t| visible_area(&t));
            }
            self.last = Some(Picture { _sample: sample, tex, index });
            got = true;
        }
        Ok(got)
    }
}

/// 출력 형식에서 보이는 영역 (x, y, 가로, 세로)을 읽는다.
fn visible_area(t: &IMFMediaType) -> Option<(i32, i32, usize, usize)> {
    unsafe {
        // MFVideoArea: OffsetX(fract u16, value i16), OffsetY(같음), Area(cx i32, cy i32)
        let mut area = [0u8; 16];
        if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None).is_ok() {
            let x = i16::from_le_bytes([area[2], area[3]]) as i32;
            let y = i16::from_le_bytes([area[6], area[7]]) as i32;
            let w = i32::from_le_bytes([area[8], area[9], area[10], area[11]]);
            let h = i32::from_le_bytes([area[12], area[13], area[14], area[15]]);
            if w > 0 && h > 0 && x >= 0 && y >= 0 {
                return Some((x, y, w as usize, h as usize));
            }
        }
        let (w, h) = get_pair(t, &MF_MT_FRAME_SIZE)?;
        if w == 0 || h == 0 {
            return None;
        }
        Some((0, 0, w as usize, h as usize))
    }
}
