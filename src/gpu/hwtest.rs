//! `hwtest`: 네트워크 없이 GPU 경로(캡처 -> 변환 -> 압축 -> 풀기 -> 그리기)를 돌려 단계별 시간을 잰다.

use super::{GpuHost, GpuViewer, HwtestOpts};
use crate::capture::{Capturer, Grab};
use crate::codec::{H264Decoder, H264Encoder, Scaler};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_NOTOPMOST, HWND_TOPMOST, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_CLOSE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::w;

/// 한 단계에 걸린 시간의 합과 최대값.
#[derive(Default)]
struct Stat {
    sum: Duration,
    max: Duration,
}

impl Stat {
    fn add(&mut self, d: Duration) {
        self.sum += d;
        self.max = self.max.max(d);
    }
    fn avg_ms(&self, n: f64) -> f64 {
        self.sum.as_secs_f64() * 1000.0 / n
    }
    fn max_ms(&self) -> f64 {
        self.max.as_secs_f64() * 1000.0
    }
}

/// 시험용 창. `visible`이 아니면 화면에 보이지 않는다(디코더와 스왑체인을 붙일 대상으로만 쓴다).
struct TestWindow {
    hwnd: HWND,
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // 시험 도중 창을 닫아도 무시한다(시험이 끝나면 스스로 닫는다).
    if msg == WM_CLOSE {
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

impl TestWindow {
    fn new(visible: bool) -> Result<Self> {
        unsafe {
            let class = w!("skylane-hwtest");
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), lpszClassName: class, ..Default::default() };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("skylane hwtest"),
                WS_OVERLAPPEDWINDOW,
                80,
                80,
                1296,
                759,
                None,
                None,
                None,
                None,
            )
            .context("시험용 창을 만들지 못했습니다")?;
            if visible {
                // 숨김으로 시작된 프로세스에서는 첫 ShowWindow가 무시된다. 두 번째부터 먹는다. 포커스는 가져오지 않는다.
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                // 다른 창 위로 올리되 포커스는 건드리지 않는다(잠깐 맨 위 고정으로 올렸다가 바로 푼다).
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
                let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
            }
            Ok(TestWindow { hwnd })
        }
    }

    fn resize(&self, w: i32, h: i32) {
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    fn pump(&self) {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

pub fn run(opts: HwtestOpts) -> Result<()> {
    let frames = opts.frames.max(1);
    let bps = opts.mbps.max(1).saturating_mul(1_000_000);
    let mut host = GpuHost::new(opts.monitor, opts.scale, opts.fps, bps)?;
    let (w, h) = host.size();
    {
        let m = host.monitor();
        println!("모니터 {} ({}x{}) -> 인코딩 {}x{} @ {}fps, {}Mbps", m.label, m.width(), m.height(), w, h, opts.fps, opts.mbps);
        let (sw, sh) = host.inner.source_size();
        println!(
            "잡는 대상: {:?}, 복제 중인 모니터 {}개, 합친 원본 {sw}x{sh} (모니터 번호 255 = 모든 모니터)",
            host.target(),
            host.inner.part_count()
        );
    }
    println!("인코더: {}", host.encoder_name());
    println!("인코더 설정: {}", host.inner.encoder_settings().join(", "));

    // 창은 디코더보다 먼저 만들고 나중에 없앤다(지역 변수는 만든 순서의 반대로 놓인다).
    let win = TestWindow::new(opts.window)?;
    let mut viewer = match GpuViewer::new(win.hwnd) {
        Ok(v) => {
            println!("디코더: {}", v.decoder_name());
            println!("디코더와 그리기 설정: {}", v.inner.describe());
            Some(v)
        }
        Err(e) => {
            println!("하드웨어 디코더를 쓸 수 없습니다: {e:#}");
            println!("소프트웨어 디코더(OpenH264)로 인코더 출력만 확인합니다.");
            None
        }
    };
    // PNG를 저장할 때는 소프트웨어 디코더로도 풀어 인코더 출력이 표준 형식인지 교차 확인한다(시간에는 넣지 않는다).
    let mut sw = if viewer.is_none() || opts.png.is_some() { Some(H264Decoder::new()?) } else { None };

    // 첫 화면이 올 때까지 기다린다.
    let start = Instant::now();
    while !host.has_frame() {
        host.grab(100)?;
        if start.elapsed() > Duration::from_secs(5) {
            bail!("5초 동안 화면을 받지 못했습니다");
        }
    }

    let mut t_conv = Stat::default();
    for _ in 0..30 {
        t_conv.add(host.inner.measure_convert()?);
    }
    println!("색 변환과 축소만 따로(GPU가 끝낼 때까지): 평균 {:.2}ms, 최대 {:.2}ms", t_conv.avg_ms(30.0), t_conv.max_ms());

    let (mut t_grab, mut t_enc, mut t_dec, mut t_show, mut t_sync, mut t_sw) =
        (Stat::default(), Stat::default(), Stat::default(), Stat::default(), Stat::default(), Stat::default());
    let mut t_frame = Stat::default();
    let (mut bytes, mut keyframes, mut new_frames, mut encoded, mut decoded, mut sw_decoded) =
        (0usize, 0u32, 0u32, 0u32, 0u32, 0u32);
    let mut sw_last: Option<(usize, usize, Vec<u32>)> = None;
    for i in 0..frames {
        win.pump();
        if opts.window && i == frames / 2 {
            // 도중에 창 크기를 바꿔 스왑체인 크기 조정과 비율 유지를 함께 시험한다.
            win.resize(900, 760);
        }
        let mut frame = Duration::ZERO;

        let t = Instant::now();
        if let Grab::New = host.grab(0)? {
            new_frames += 1;
        }
        t_grab.add(t.elapsed());
        frame += t.elapsed();

        let t = Instant::now();
        let out = host.encode(i == 0)?;
        t_enc.add(t.elapsed());
        frame += t.elapsed();

        if let Some(e) = out {
            encoded += 1;
            bytes += e.data.len();
            if e.keyframe {
                keyframes += 1;
            }
            if let Some(v) = viewer.as_mut() {
                let t = Instant::now();
                if v.decode(&e.data)? {
                    decoded += 1;
                }
                t_dec.add(t.elapsed());
                frame += t.elapsed();
                if opts.window {
                    let t = Instant::now();
                    v.present()?;
                    t_show.add(t.elapsed());
                    frame += t.elapsed();
                }
                // 디코딩과 그리기는 GPU에 일을 맡기고 바로 돌아온다. 실제로 끝날 때까지 기다린 시간을 따로 잰다.
                let t = Instant::now();
                v.inner.sync_gpu()?;
                t_sync.add(t.elapsed());
                frame += t.elapsed();
            }
            if let Some(sw) = sw.as_mut() {
                let t = Instant::now();
                if let Some((dw, dh, rgb)) = sw.decode(&e.data)? {
                    sw_decoded += 1;
                    if i + 1 == frames || sw_last.is_none() {
                        sw_last = Some((dw, dh, rgb.to_vec()));
                    }
                }
                t_sw.add(t.elapsed());
                if viewer.is_none() {
                    frame += t.elapsed();
                }
            }
        }
        t_frame.add(frame);
    }

    let n = frames as f64;
    println!(
        "프레임 {frames}개: 화면 변화 {new_frames}개, 키프레임 {keyframes}개, 인코더가 같은 호출 안에 내놓은 프레임 {encoded}개, \
         디코딩 성공 {}개",
        if viewer.is_some() { decoded } else { sw_decoded }
    );
    let total = t_frame.avg_ms(n);
    if viewer.is_some() {
        let show_avg = if opts.window { format!("그리기 {:.2}, ", t_show.avg_ms(n)) } else { String::new() };
        let show_max = if opts.window { format!("그리기 {:.2}, ", t_show.max_ms()) } else { String::new() };
        println!(
            "평균(ms/프레임): 캡처 {:.2}, 변환+인코딩 {:.2}, 디코딩 {:.2}, {}GPU 완료 대기 {:.2}, 합계 {:.2} (최대 약 {:.0}fps)",
            t_grab.avg_ms(n),
            t_enc.avg_ms(n),
            t_dec.avg_ms(n),
            show_avg,
            t_sync.avg_ms(n),
            total,
            1000.0 / total
        );
        println!(
            "최대(ms): 캡처 {:.2}, 변환+인코딩 {:.2}, 디코딩 {:.2}, {}GPU 완료 대기 {:.2}, 한 프레임 전체 {:.2}",
            t_grab.max_ms(),
            t_enc.max_ms(),
            t_dec.max_ms(),
            show_max,
            t_sync.max_ms(),
            t_frame.max_ms()
        );
    } else {
        println!(
            "평균(ms/프레임): 캡처 {:.2}, 변환+인코딩 {:.2}, 소프트웨어 디코딩 {:.2}, 합계 {:.2} (최대 약 {:.0}fps)",
            t_grab.avg_ms(n),
            t_enc.avg_ms(n),
            t_sw.avg_ms(n),
            total,
            1000.0 / total
        );
        println!(
            "최대(ms): 캡처 {:.2}, 변환+인코딩 {:.2}, 소프트웨어 디코딩 {:.2}, 한 프레임 전체 {:.2}",
            t_grab.max_ms(),
            t_enc.max_ms(),
            t_sw.max_ms(),
            t_frame.max_ms()
        );
    }
    println!("압축 크기: 총 {:.1}KB, 프레임당 평균 {:.1}KB", bytes as f64 / 1024.0, bytes as f64 / 1024.0 / n);
    if let Some((dw, dh)) = viewer.as_ref().and_then(|v| v.size()) {
        println!("디코더가 내놓은 그림 크기: {dw}x{dh}");
    }

    if let Some(path) = &opts.png {
        check_and_save(path, &mut host, viewer.as_mut(), sw_last.as_ref(), opts.scale, sw_decoded)?;
    }

    // 실제 사용처럼 프레임 간격을 두고도 재 본다. 쉬는 틈에 GPU가 절전 상태로 내려가면 단계별 시간이 달라질 수 있다.
    let interval = Duration::from_secs_f64(1.0 / opts.fps.max(1) as f64);
    let pace_frames = opts.fps.clamp(1, 120);
    let (mut p_enc, mut p_dec) = (Stat::default(), Stat::default());
    for _ in 0..pace_frames {
        let tick = Instant::now();
        win.pump();
        host.grab(0)?;
        let t = Instant::now();
        let out = host.encode(false)?;
        p_enc.add(t.elapsed());
        if let (Some(e), Some(v)) = (out, viewer.as_mut()) {
            let t = Instant::now();
            v.decode(&e.data)?;
            if opts.window {
                v.present()?;
            }
            v.inner.sync_gpu()?;
            p_dec.add(t.elapsed());
        }
        if let Some(rest) = interval.checked_sub(tick.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    let pn = pace_frames as f64;
    println!(
        "{}fps 간격으로 {pace_frames}프레임: 변환+인코딩 평균 {:.2}ms(최대 {:.2}), 디코딩부터 GPU 완료까지 평균 {:.2}ms(최대 {:.2})",
        opts.fps.max(1),
        p_enc.avg_ms(pn),
        p_enc.max_ms(),
        p_dec.avg_ms(pn),
        p_dec.max_ms()
    );

    // 추가 확인: 중간에 요청한 키프레임, 실행 중 비트레이트 변경, 주기적 키프레임이 없는지.
    let forced = host.encode(true)?;
    match &forced {
        Some(e) if e.keyframe => println!("중간 키프레임 요청: 키프레임이 나왔습니다({:.1}KB)", e.data.len() as f64 / 1024.0),
        Some(_) => println!("중간 키프레임 요청: 키프레임이 아닌 프레임이 나왔습니다(문제)"),
        None => println!("중간 키프레임 요청: 프레임이 나오지 않았습니다(문제)"),
    }
    if let (Some(v), Some(e)) = (viewer.as_mut(), &forced) {
        v.decode(&e.data)?;
    }
    // 실행 중 비트레이트 변경: 화면 대신 프레임마다 완전히 달라지는 무늬를 넣어 비트레이트를 꽉 채우게 하고,
    // 바꾸기 전과 후의 프레임 크기를 비교한다(화면 내용에 따라 결과가 흔들리지 않게).
    let per_frame = |b: u32| b as f64 / 8.0 / 1024.0 / opts.fps.max(1) as f64;
    let mut seed = 1u64;
    let mut run_pattern = |host: &mut GpuHost, count: usize, tail: usize| -> Result<(f64, u32, u32)> {
        let (mut tail_bytes, mut tail_n, mut keys, mut produced) = (0usize, 0u32, 0u32, 0u32);
        for k in 0..count {
            host.inner.inject_test_pattern(seed);
            seed += 1;
            if let Some(e) = host.encode(false)? {
                produced += 1;
                if e.keyframe {
                    keys += 1;
                }
                if k + tail >= count {
                    tail_bytes += e.data.len();
                    tail_n += 1;
                }
            }
        }
        Ok((tail_bytes as f64 / 1024.0 / tail_n.max(1) as f64, produced, keys))
    };
    let (kb0, n0, k0) = run_pattern(&mut host, 90, 45)?;
    let up = host.set_bitrate(bps.saturating_mul(2));
    let (kb1, n1, k1) = run_pattern(&mut host, 90, 45)?;
    let down = host.set_bitrate(bps / 2);
    let (kb2, n2, k2) = run_pattern(&mut host, 90, 45)?;
    match up.and(down) {
        Ok(()) => {
            println!(
                "실행 중 비트레이트 변경(시험 무늬, {}Mbps -> {}Mbps -> {:.1}Mbps): 프레임당 평균 {kb0:.1}KB -> {kb1:.1}KB -> {kb2:.1}KB",
                opts.mbps,
                opts.mbps * 2,
                bps as f64 / 2e6
            );
            println!(
                "  비트레이트를 꽉 채웠을 때의 기대값 {:.1}KB -> {:.1}KB -> {:.1}KB, 나온 프레임 {}개, 키프레임 {}개",
                per_frame(bps),
                per_frame(bps.saturating_mul(2)),
                per_frame(bps / 2),
                n0 + n1 + n2,
                k0 + k1 + k2
            );
        }
        Err(e) => println!("실행 중 비트레이트 변경 실패: {e:#}"),
    }
    // 호스트를 닫고(인코더 세션과 화면 복제를 놓는다) 다른 종류의 스트림을 같은 디코더에 넣어 본다.
    drop(host);
    if let Some(v) = viewer.as_mut() {
        extra_stream_checks(&opts, v, &win, bps)?;
    }
    Ok(())
}

/// 추가 확인: 도중에 해상도가 바뀌는 스트림, 소프트웨어 인코더(OpenH264)가 만든 스트림을 하드웨어 디코더가 푸는지.
fn extra_stream_checks(opts: &HwtestOpts, viewer: &mut GpuViewer, win: &TestWindow, bps: u32) -> Result<()> {
    let before = viewer.size().unwrap_or((0, 0));
    let other = if opts.scale == 1 { 2 } else { 1 };
    let mut host = GpuHost::new(opts.monitor, other, opts.fps, bps)?;
    let start = Instant::now();
    while !host.has_frame() {
        host.grab(100)?;
        if start.elapsed() > Duration::from_secs(5) {
            bail!("5초 동안 화면을 받지 못했습니다");
        }
    }
    let want = host.size();
    let mut fed = 0;
    for _ in 0..30 {
        win.pump();
        host.grab(0)?;
        // 키프레임을 요청하지 않는다. 새로 만든 GpuHost의 첫 프레임은 스스로 키프레임이어야 한다.
        if let Some(e) = host.encode(false)? {
            fed += 1;
            viewer.decode(&e.data)?;
            if opts.window {
                viewer.present()?;
            }
        }
        if viewer.size() == Some(want) {
            break;
        }
    }
    if viewer.size() == Some(want) {
        println!(
            "해상도가 바뀌는 스트림: {}x{} -> {}x{}, 프레임 {fed}개 만에 새 크기의 그림이 나왔습니다",
            before.0, before.1, want.0, want.1
        );
    } else {
        println!(
            "해상도가 바뀌는 스트림: 새 크기({}x{})의 그림이 나오지 않았습니다(문제). 지금 크기 {:?}",
            want.0,
            want.1,
            viewer.size()
        );
    }
    drop(host);

    let mut cap = Capturer::new(opts.monitor)?;
    let mut scaler = Scaler::new(cap.width() as usize, cap.height() as usize, 2)?;
    let (w, h) = (scaler.out_w, scaler.out_h);
    let mut enc = H264Encoder::new(w, h, opts.fps, bps)?;
    let start = Instant::now();
    while !cap.has_frame() {
        cap.grab(100)?;
        if start.elapsed() > Duration::from_secs(5) {
            bail!("5초 동안 화면을 받지 못했습니다");
        }
    }
    let (mut fed, mut got) = (0, 0);
    for i in 0..10 {
        win.pump();
        cap.grab(0)?;
        let scaled = scaler.run(cap.frame());
        if let Some(e) = enc.encode(scaled, i == 0)? {
            fed += 1;
            if viewer.decode(&e.data)? {
                got += 1;
            }
            if opts.window {
                viewer.present()?;
            }
        }
    }
    println!("소프트웨어 인코더(OpenH264) 스트림 {w}x{h}: 넣은 프레임 {fed}개, 하드웨어 디코더가 내놓은 그림 {got}개");
    let reference: Vec<u32> =
        scaler.run(cap.frame()).chunks_exact(4).map(|p| ((p[2] as u32) << 16) | ((p[1] as u32) << 8) | p[0] as u32).collect();
    let (dw, dh, rgb) = viewer.read_back()?;
    report_diff("원본 대 (소프트웨어 인코딩 -> 하드웨어 디코딩)", &reference, (w, h), &rgb, (dw, dh));
    Ok(())
}

/// 마지막 그림을 저장하고, 원본 화면과 얼마나 다른지 숫자로 보여준다.
fn check_and_save(
    path: &Path,
    host: &mut GpuHost,
    viewer: Option<&mut GpuViewer>,
    sw_last: Option<&(usize, usize, Vec<u32>)>,
    scale: usize,
    sw_decoded: u32,
) -> Result<()> {
    let (out_w, out_h) = host.size();
    let (sw_w, sw_h, src) = host.inner.read_back_source()?;
    let reference = box_down(&src, sw_w, sw_h, scale, out_w, out_h);
    let src_path = with_suffix(path, "_src");
    crate::save_png(&src_path, out_w, out_h, &reference)?;
    println!("원본 화면 저장(비교 기준, 1/{scale} 평균 축소): {} ({}x{})", src_path.display(), out_w, out_h);

    let hw = match viewer {
        Some(v) => {
            let (dw, dh, rgb) = v.read_back()?;
            crate::save_png(path, dw, dh, &rgb)?;
            println!("하드웨어 디코딩 결과 저장: {} ({}x{})", path.display(), dw, dh);
            report_diff("원본 대 하드웨어 디코딩", &reference, (out_w, out_h), &rgb, (dw, dh));
            Some((dw, dh, rgb))
        }
        None => None,
    };
    match sw_last {
        Some((dw, dh, rgb)) => {
            let sw_path = if hw.is_some() { with_suffix(path, "_sw") } else { path.to_path_buf() };
            crate::save_png(&sw_path, *dw, *dh, rgb)?;
            println!(
                "교차 확인: 소프트웨어 디코더(OpenH264)가 같은 스트림을 {sw_decoded}프레임 풀었습니다. 저장: {} ({}x{})",
                sw_path.display(),
                dw,
                dh
            );
            report_diff("원본 대 소프트웨어 디코딩", &reference, (out_w, out_h), rgb, (*dw, *dh));
            if let Some((hw_w, hw_h, hw_rgb)) = &hw {
                report_diff("하드웨어 디코딩 대 소프트웨어 디코딩", hw_rgb, (*hw_w, *hw_h), rgb, (*dw, *dh));
            }
        }
        None => println!("교차 확인: 소프트웨어 디코더가 그림을 내놓지 못했습니다(문제)"),
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "png".to_string());
    path.with_file_name(format!("{stem}{suffix}.{ext}"))
}

/// scale x scale 영역의 평균으로 줄인다(소프트웨어 경로의 축소와 같은 방식).
fn box_down(src: &[u32], src_w: usize, src_h: usize, scale: usize, out_w: usize, out_h: usize) -> Vec<u32> {
    let mut out = vec![0u32; out_w * out_h];
    let n = (scale * scale) as u32;
    for y in 0..out_h {
        for x in 0..out_w {
            let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
            for dy in 0..scale {
                for dx in 0..scale {
                    let (sx, sy) = ((x * scale + dx).min(src_w - 1), (y * scale + dy).min(src_h - 1));
                    let p = src[sy * src_w + sx];
                    r += (p >> 16) & 255;
                    g += (p >> 8) & 255;
                    b += p & 255;
                }
            }
            out[y * out_w + x] = ((r / n) << 16) | ((g / n) << 8) | (b / n);
        }
    }
    out
}

/// 두 그림의 차이: 채널별 평균 오차(부호 포함, 색이 한쪽으로 치우쳤는지 본다), 평균 절대 오차, 크게 다른 픽셀의 비율.
fn report_diff(label: &str, a: &[u32], a_size: (usize, usize), b: &[u32], b_size: (usize, usize)) {
    if a_size != b_size || a.len() != b.len() || a.is_empty() {
        println!("{label}: 크기가 달라 비교하지 못했습니다({}x{} 대 {}x{})", a_size.0, a_size.1, b_size.0, b_size.1);
        return;
    }
    let mut signed = [0i64; 3];
    let mut abs = [0u64; 3];
    let mut far = 0u64;
    for (pa, pb) in a.iter().zip(b) {
        let mut worst = 0i64;
        for (c, shift) in [16u32, 8, 0].into_iter().enumerate() {
            let d = ((pb >> shift) & 255) as i64 - ((pa >> shift) & 255) as i64;
            signed[c] += d;
            abs[c] += d.unsigned_abs();
            worst = worst.max(d.abs());
        }
        if worst > 16 {
            far += 1;
        }
    }
    let n = a.len() as f64;
    println!(
        "{label}: 평균 오차 R {:+.2} G {:+.2} B {:+.2}, 평균 절대 오차 R {:.2} G {:.2} B {:.2}(0~255 기준), 16 넘게 다른 픽셀 {:.2}%",
        signed[0] as f64 / n,
        signed[1] as f64 / n,
        signed[2] as f64 / n,
        abs[0] as f64 / n,
        abs[1] as f64 / n,
        abs[2] as f64 / n,
        far as f64 * 100.0 / n
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 모니터 하나와 모든 모니터(합치기 경로)를 차례로 재 본다.
    /// `cargo test --release -- --ignored hwtest_single_and_all --nocapture --test-threads=1`
    #[test]
    #[ignore = "실제 화면과 그래픽카드를 쓴다"]
    fn hwtest_single_and_all() {
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        for monitor in [None, Some(crate::capture::ALL_MONITORS)] {
            println!("==== hwtest monitor={monitor:?} ====");
            run(HwtestOpts { monitor, scale: 1, fps: 60, mbps: 10, frames: 120, png: None, window: false }).unwrap();
        }
    }
}
