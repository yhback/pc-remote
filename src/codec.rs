//! 영상 압축: H.264 (OpenH264 소프트웨어 인코더와 디코더), 그리고 압축할 크기 정하기.

use anyhow::{Context, Result, bail};
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode, UsageType,
};
use openh264::formats::{BgraSliceU8, YUVBuffer, YUVSource};

/// 압축 크기 한계. H.264 레벨 5.1/5.2의 한 장 최대 크기(36864 매크로블록)이자 대부분의 하드웨어 인코더 가로 한계다.
pub const MAX_W: usize = 4096;
pub const MAX_H: usize = 2304;
/// 인코더가 크기를 거부할 때 줄여 가며 다시 여는 하한. 이보다 작은 크기에서 실패하면 크기 탓이 아니다.
pub const RETRY_MIN_W: usize = 1920;

/// 원본(w x h)을 1/scale로 줄이고, 한계(MAX_W x MAX_H)를 넘으면 비율을 지켜 더 줄인다. 결과는 짝수.
/// 한계 안이면 지금까지와 똑같이 `(원본 / scale)`을 짝수로 내린 값이다.
pub fn out_size(src_w: usize, src_h: usize, scale: usize) -> (usize, usize) {
    let s = scale.max(1);
    fit_within((src_w / s) & !1, (src_h / s) & !1, MAX_W, MAX_H)
}

/// 비율을 지키며 max_w x max_h 안에 들어가게 줄인다(늘리지는 않는다). 결과는 짝수.
pub fn fit_within(w: usize, h: usize, max_w: usize, max_h: usize) -> (usize, usize) {
    if w <= max_w && h <= max_h {
        return (w & !1, h & !1);
    }
    let (w64, h64) = (w.max(1) as u64, h.max(1) as u64);
    // 가로에 맞출지 세로에 맞출지: 더 많이 줄여야 하는 쪽.
    let (ow, oh) = if w64 * max_h as u64 >= h64 * max_w as u64 {
        (max_w as u64, (h64 * max_w as u64) / w64)
    } else {
        ((w64 * max_h as u64) / h64, max_h as u64)
    };
    ((ow as usize) & !1, (oh as usize).max(2) & !1)
}

/// 인코더가 열리지 않을 때 다음으로 시도할 크기(가로세로 3/4). 하한(`RETRY_MIN_W`)보다 작아지면 None.
pub fn shrink(w: usize, h: usize) -> Option<(usize, usize)> {
    if w <= RETRY_MIN_W {
        return None;
    }
    let nw = (w * 3 / 4).max(RETRY_MIN_W) & !1;
    let nh = (h * nw / w).max(16) & !1;
    Some((nw, nh))
}

/// 원본에서 실제로 쓰는 영역(왼쪽 위부터). 정수배 축소면 남는 줄을 버리고(지금까지와 같다), 아니면 전체를 쓴다.
pub fn src_crop(src_w: usize, src_h: usize, out_w: usize, out_h: usize) -> (usize, usize) {
    match integer_scale(src_w, src_h, out_w, out_h) {
        Some(s) => (out_w * s, out_h * s),
        None => (src_w, src_h),
    }
}

/// out이 원본을 정수 s로 나눠 짝수로 내린 크기와 같으면 Some(s).
fn integer_scale(src_w: usize, src_h: usize, out_w: usize, out_h: usize) -> Option<usize> {
    (1..=4).find(|&s| (src_w / s) & !1 == out_w && (src_h / s) & !1 == out_h)
}

/// 원본 BGRA 화면을 인코더에 넣을 크기로 맞춘다.
/// 정수배 축소는 scale x scale 영역의 평균, 그 밖의 크기(한계에 맞춰 줄인 경우)는 맡은 영역의 평균이다.
pub struct Scaler {
    pub src_w: usize,
    pub src_h: usize,
    /// 정수배 축소면 그 배율, 아니면 0.
    pub scale: usize,
    pub out_w: usize,
    pub out_h: usize,
    /// 정수배가 아닐 때 출력 칸마다 맡는 원본 범위 [시작, 끝).
    xs: Vec<(usize, usize)>,
    ys: Vec<(usize, usize)>,
    buf: Vec<u8>,
}

impl Scaler {
    /// 1/scale로 줄인다. 한계(MAX_W x MAX_H)를 넘으면 비율을 지켜 더 줄인다.
    pub fn new(src_w: usize, src_h: usize, scale: usize) -> Result<Self> {
        if scale == 0 || scale > 4 {
            bail!("scale은 1~4여야 합니다");
        }
        let (out_w, out_h) = out_size(src_w, src_h, scale);
        Self::to_size(src_w, src_h, out_w, out_h)
    }

    /// 원하는 출력 크기로 줄인다(짝수로 내린다).
    pub fn to_size(src_w: usize, src_h: usize, out_w: usize, out_h: usize) -> Result<Self> {
        let (out_w, out_h) = (out_w & !1, out_h & !1);
        if out_w < 16 || out_h < 16 {
            bail!("화면이 너무 작습니다: {out_w}x{out_h}");
        }
        if out_w > src_w || out_h > src_h {
            bail!("늘리는 것은 지원하지 않습니다: {src_w}x{src_h} -> {out_w}x{out_h}");
        }
        let scale = integer_scale(src_w, src_h, out_w, out_h).unwrap_or(0);
        let span = |n: usize, src: usize| -> Vec<(usize, usize)> {
            (0..n).map(|i| (i * src / n, ((i + 1) * src / n).max(i * src / n + 1))).collect()
        };
        let (xs, ys) = if scale == 0 { (span(out_w, src_w), span(out_h, src_h)) } else { (Vec::new(), Vec::new()) };
        Ok(Scaler { src_w, src_h, scale, out_w, out_h, xs, ys, buf: vec![0; out_w * out_h * 4] })
    }

    /// 축소한 BGRA 버퍼를 돌려준다.
    pub fn run(&mut self, src: &[u8]) -> &[u8] {
        let (s, ow, oh, sw) = (self.scale, self.out_w, self.out_h, self.src_w);
        if s == 1 {
            for y in 0..oh {
                self.buf[y * ow * 4..(y + 1) * ow * 4].copy_from_slice(&src[y * sw * 4..y * sw * 4 + ow * 4]);
            }
            return &self.buf;
        }
        let rows_per = oh.div_ceil(threads()).max(1);
        if s == 0 {
            let (xs, ys) = (&self.xs, &self.ys);
            std::thread::scope(|sc| {
                for (ci, chunk) in self.buf.chunks_mut(rows_per * ow * 4).enumerate() {
                    sc.spawn(move || {
                        for (ry, dst_row) in chunk.chunks_mut(ow * 4).enumerate() {
                            let (y0, y1) = ys[ci * rows_per + ry];
                            for (x, &(x0, x1)) in xs.iter().enumerate() {
                                let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                                for yy in y0..y1 {
                                    let row = &src[(yy * sw + x0) * 4..(yy * sw + x1) * 4];
                                    for px in row.chunks_exact(4) {
                                        b += px[0] as u32;
                                        g += px[1] as u32;
                                        r += px[2] as u32;
                                    }
                                }
                                let n = ((y1 - y0) * (x1 - x0)) as u32;
                                let d = x * 4;
                                dst_row[d] = (b / n) as u8;
                                dst_row[d + 1] = (g / n) as u8;
                                dst_row[d + 2] = (r / n) as u8;
                                dst_row[d + 3] = 255;
                            }
                        }
                    });
                }
            });
            return &self.buf;
        }
        let n = (s * s) as u32;
        std::thread::scope(|sc| {
            for (ci, chunk) in self.buf.chunks_mut(rows_per * ow * 4).enumerate() {
                sc.spawn(move || {
                    for (ry, dst_row) in chunk.chunks_mut(ow * 4).enumerate() {
                        let y = ci * rows_per + ry;
                        for x in 0..ow {
                            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                            for dy in 0..s {
                                let base = ((y * s + dy) * sw + x * s) * 4;
                                let px = &src[base..base + s * 4];
                                for dx in 0..s {
                                    b += px[dx * 4] as u32;
                                    g += px[dx * 4 + 1] as u32;
                                    r += px[dx * 4 + 2] as u32;
                                }
                            }
                            let d = x * 4;
                            dst_row[d] = (b / n) as u8;
                            dst_row[d + 1] = (g / n) as u8;
                            dst_row[d + 2] = (r / n) as u8;
                            dst_row[d + 3] = 255;
                        }
                    }
                });
            }
        });
        &self.buf
    }
}

pub struct H264Encoder {
    enc: Encoder,
    yuv: YUVBuffer,
    w: usize,
    h: usize,
}

pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

impl H264Encoder {
    pub fn new(w: usize, h: usize, fps: u32, bitrate_bps: u32) -> Result<Self> {
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::CameraVideoRealTime)
            .complexity(Complexity::Low)
            // 비트레이트를 지키려면 인코더가 프레임을 건너뛸 수 있어야 한다.
            .skip_frames(true)
            // 키프레임은 요청이 올 때만 보낸다(주기적 키프레임은 지연을 튀게 한다).
            .intra_frame_period(IntraFramePeriod::from_num_frames(0));
        let enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).context("H.264 인코더 생성")?;
        Ok(H264Encoder { enc, yuv: YUVBuffer::new(w, h), w, h })
    }

    /// `bgra`는 w*h*4 바이트. 인코더가 프레임을 건너뛰면 None.
    pub fn encode(&mut self, bgra: &[u8], force_keyframe: bool) -> Result<Option<Encoded>> {
        self.yuv.read_bgra8(BgraSliceU8::new(bgra, (self.w, self.h)));
        if force_keyframe {
            self.enc.force_intra_frame();
        }
        let bs = self.enc.encode(&self.yuv).context("H.264 인코딩")?;
        let keyframe = match bs.frame_type() {
            FrameType::IDR | FrameType::I => true,
            FrameType::P | FrameType::IPMixed => false,
            FrameType::Skip | FrameType::Invalid => return Ok(None),
        };
        let data = bs.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(Encoded { data, keyframe }))
    }
}

pub struct H264Decoder {
    dec: Decoder,
    rgb: Vec<u32>,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        Ok(H264Decoder { dec: Decoder::new().context("H.264 디코더 생성")?, rgb: Vec::new() })
    }

    /// 마지막으로 푼 그림의 픽셀(0x00RRGGBB). 아직 없으면 비어 있다.
    pub fn pixels(&self) -> &[u32] {
        &self.rgb
    }

    /// 프레임 하나 분량의 비트스트림을 풀어 (가로, 세로, 픽셀)을 돌려준다. 픽셀은 0x00RRGGBB.
    /// 아직 그림이 안 나오면 None.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<(usize, usize, &[u32])>> {
        let Some(yuv) = self.dec.decode(data).context("H.264 디코딩")? else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        self.rgb.resize(w * h, 0);
        yuv_to_rgb(&yuv, &mut self.rgb);
        Ok(Some((w, h, &self.rgb)))
    }
}

fn threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8)
}

/// I420(BT.601 제한 범위)을 0x00RRGGBB로 바꾼다. 행 단위로 나눠 여러 스레드에서 돌린다.
fn yuv_to_rgb(yuv: &impl YUVSource, out: &mut [u32]) {
    let (w, h) = yuv.dimensions();
    let (sy, su, sv) = yuv.strides();
    let (py, pu, pv) = (yuv.y(), yuv.u(), yuv.v());
    let rows_per = (h.div_ceil(threads()).max(2) + 1) & !1;
    std::thread::scope(|sc| {
        for (ci, chunk) in out.chunks_mut(rows_per * w).enumerate() {
            sc.spawn(move || {
                for (ry, row) in chunk.chunks_mut(w).enumerate() {
                    let y = ci * rows_per + ry;
                    let yr = &py[y * sy..y * sy + w];
                    let ur = &pu[(y / 2) * su..(y / 2) * su + w.div_ceil(2)];
                    let vr = &pv[(y / 2) * sv..(y / 2) * sv + w.div_ceil(2)];
                    for x in 0..w {
                        let c = 298 * (yr[x] as i32 - 16) + 128;
                        let d = ur[x / 2] as i32 - 128;
                        let e = vr[x / 2] as i32 - 128;
                        let r = ((c + 409 * e) >> 8).clamp(0, 255) as u32;
                        let g = ((c - 100 * d - 208 * e) >> 8).clamp(0, 255) as u32;
                        let b = ((c + 516 * d) >> 8).clamp(0, 255) as u32;
                        row[x] = (r << 16) | (g << 8) | b;
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_size_keeps_old_behavior_inside_limits() {
        assert_eq!(out_size(3034, 1706, 1), (3034, 1706));
        assert_eq!(out_size(3034, 1706, 2), (1516, 852));
        assert_eq!(out_size(1921, 1081, 1), (1920, 1080));
        assert_eq!(out_size(3840, 1080, 1), (3840, 1080));
    }

    #[test]
    fn out_size_fits_wide_and_tall_desktops() {
        // 2560x1440 두 대를 나란히: 5120x1440 -> 가로 4096에 맞춘다.
        assert_eq!(out_size(5120, 1440, 1), (4096, 1152));
        // 3034x1706 + 1920x1080 나란히(4954x1706).
        let (w, h) = out_size(4954, 1706, 1);
        assert!(w <= MAX_W && h <= MAX_H && w % 2 == 0 && h % 2 == 0);
        assert_eq!(w, 4096);
        assert!((w as f64 / h as f64 - 4954.0 / 1706.0).abs() < 0.01);
        // 세로로 쌓은 두 대(1920x2160 + 위아래): 세로 2304에 맞춘다.
        let (w, h) = out_size(2560, 2880, 1);
        assert_eq!(h, 2304);
        assert_eq!(w, 2048);
        // 줄인 뒤에도 한계를 넘으면 더 줄인다.
        assert_eq!(out_size(10240, 2880, 2), (4096, 1152));
    }

    #[test]
    fn shrink_steps_down_to_minimum() {
        assert_eq!(shrink(4096, 1152), Some((3072, 864)));
        assert_eq!(shrink(3072, 864), Some((2304, 648)));
        assert_eq!(shrink(2304, 648), Some((1920, 540)));
        assert_eq!(shrink(1920, 540), None);
    }

    #[test]
    fn crop_matches_integer_scale_only() {
        assert_eq!(src_crop(3034, 1706, 1516, 852), (3032, 1704));
        assert_eq!(src_crop(3035, 1707, 3034, 1706), (3034, 1706));
        assert_eq!(src_crop(5120, 1440, 4096, 1152), (5120, 1440));
    }

    #[test]
    fn fractional_scaler_averages_areas() {
        // 40x20 원본: 왼쪽 반 검정, 오른쪽 반 흰색 -> 32x16으로 줄여(정수배 아님) 끝 칸 색을 본다.
        let (sw, sh) = (40, 20);
        let mut src = vec![0u8; sw * sh * 4];
        for y in 0..sh {
            for x in sw / 2..sw {
                src[(y * sw + x) * 4..(y * sw + x) * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let mut s = Scaler::to_size(sw, sh, 32, 16).unwrap();
        assert_eq!(s.scale, 0);
        let out = s.run(&src).to_vec();
        let px = |x: usize, y: usize| out[(y * 32 + x) * 4];
        assert_eq!(px(0, 0), 0);
        assert_eq!(px(31, 15), 255);
        assert_eq!(out[3], 255);
        // 정수배는 그대로 정수배 경로를 탄다.
        let s2 = Scaler::new(3034, 1706, 2).unwrap();
        assert_eq!((s2.scale, s2.out_w, s2.out_h), (2, 1516, 852));
        let s3 = Scaler::new(5120, 1440, 1).unwrap();
        assert_eq!((s3.scale, s3.out_w, s3.out_h), (0, 4096, 1152));
    }
}
