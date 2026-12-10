#![cfg_attr(windows, windows_subsystem = "windows")]

// 서버는 계정과 전송 규약을 Windows 클라이언트와 공유한다.
#[cfg_attr(not(windows), allow(dead_code))]
mod account;
#[cfg_attr(not(windows), allow(dead_code))]
mod proto;
mod server;
// 계정을 MySQL에 두는 기능은 Linux 서버에만 있다.
#[cfg(unix)]
mod store_db;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod client;
#[cfg(windows)]
mod clip;
#[cfg(windows)]
mod codec;
#[cfg(windows)]
mod ctrl;
#[cfg(windows)]
mod diag;
#[cfg(windows)]
mod files;
#[cfg(windows)]
mod gpu;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod hostside;
#[cfg(windows)]
mod hotkey;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod reliable;
#[cfg(windows)]
mod remote;
#[cfg(windows)]
mod sas;
#[cfg(windows)]
mod screen;
#[cfg(windows)]
mod uac;
#[cfg(windows)]
mod ui;
#[cfg_attr(not(windows), allow(dead_code))]
mod update;
#[cfg(windows)]
mod viewer;
#[cfg(windows)]
mod viewer_api;
#[cfg(windows)]
mod xfer;

use anyhow::{Context, Result};
use clap::Parser;
#[cfg(windows)]
use clap::{Args, Subcommand};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::{
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

/// Ctrl+C나 콘솔 창 닫기로 종료를 요청받으면 켜진다. 모든 반복문이 이것을 보고 정리한 뒤 끝난다.
pub static STOP: AtomicBool = AtomicBool::new(false);

#[cfg_attr(windows, derive(Args))]
#[cfg_attr(unix, derive(Parser))]
#[cfg_attr(unix, command(name = "skylane", version, about = "Skylane 계정 서버"))]
struct ServerArgs {
    /// 받을 UDP 포트
    #[arg(long, default_value_t = account::DEFAULT_SERVER_PORT)]
    port: u16,
    /// 받을 주소(기본: 모든 네트워크)
    #[arg(long, default_value = "0.0.0.0")]
    bind: IpAddr,
    /// 계정 파일 경로(기본: 실행 파일 옆의 skylane-server.json)
    #[arg(long)]
    data: Option<PathBuf>,
    /// 이 시간(초)이 지나면 스스로 끝낸다
    #[arg(long)]
    secs: Option<u64>,
    /// 켤 때와 6시간마다 GitHub 릴리스를 확인해, 새 버전이면 실행 파일을 바꾸고 같은 인자로 다시 켠다
    #[cfg(unix)]
    #[arg(long)]
    auto_update: bool,
}

impl ServerArgs {
    fn run(self) -> Result<()> {
        server::run(server::ServerOpts {
            bind: SocketAddr::new(self.bind, self.port),
            data: self.data,
            secs: self.secs,
            ctl: None,
        })
    }
}

#[cfg(unix)]
fn main() -> Result<()> {
    let args = ServerArgs::parse();
    ctrlc::set_handler(|| STOP.store(true, Ordering::SeqCst)).context("서버 종료 신호를 등록하지 못했습니다")?;
    update::cleanup();
    if args.auto_update {
        // 실행 파일을 바꾸고 나면 /proc/self/exe가 지워진 옛 파일을 가리키므로 경로를 미리 구해 둔다.
        match std::env::current_exe() {
            Ok(exe) => update::start_auto_updater(exe),
            Err(e) => println!("실행 파일 위치를 알 수 없어 자동 업데이트를 끕니다: {e}"),
        }
    }
    let r = args.run();
    // 자동 업데이트로 실행 파일을 바꿔서 멈춘 것이면 같은 인자로 새 실행 파일을 다시 실행한다(프로세스 번호는 그대로).
    if let Some(exe) = update::take_ready() {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&exe).args(std::env::args_os().skip(1)).exec();
        anyhow::bail!("새 버전을 다시 실행하지 못했습니다({}): {err}", exe.display());
    }
    r
}

#[cfg(windows)]
#[derive(Parser)]
#[command(
    name = "skylane",
    version,
    about = "포터블 원격 제어 (R&D). 인자 없이 실행하면 로그인한 뒤 내 PC 목록을 보여준다(`run`과 같다)."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

/// 이 PC 화면을 내보낼 때의 설정.
#[cfg(windows)]
#[derive(Args)]
struct StreamArgs {
    /// 내보낼 모니터 번호(기본: 주 모니터)
    #[arg(long)]
    monitor: Option<usize>,
    /// 화면 축소 배율(1 = 원본, 2 = 절반)
    #[arg(long, default_value_t = 1)]
    scale: usize,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// 비트레이트(Mbps)
    #[arg(long, default_value_t = 10)]
    mbps: u32,
    /// 받은 입력을 실제로 넣지 않고 기록만 한다(시험용)
    #[arg(long)]
    dry_input: bool,
}

/// 다른 PC 화면을 볼 때의 설정.
#[cfg(windows)]
#[derive(Args)]
struct ViewArgs {
    /// 보기만 하고 입력은 보내지 않는다
    #[arg(long)]
    view_only: bool,
    /// 창을 띄우지 않고 받기만 한다(시험, 측정용)
    #[arg(long)]
    headless: bool,
    /// 이 시간(초)이 지나면 스스로 끝낸다
    #[arg(long)]
    secs: Option<u64>,
    /// 끝날 때 마지막 화면을 저장할 PNG 경로
    #[arg(long)]
    png: Option<PathBuf>,
    /// 정해진 입력을 보내 전달을 확인한다. 상대를 --dry-input으로 띄운 경우에만 쓴다
    #[arg(long, hide = true)]
    test_input: bool,
}

#[cfg(windows)]
impl ViewArgs {
    fn into_opts(self, software: bool) -> client::ClientOpts {
        client::ClientOpts {
            view_only: self.view_only,
            headless: self.headless,
            secs: self.secs,
            png: self.png,
            test_input: self.test_input,
            software,
            ..Default::default()
        }
    }
}

#[cfg(windows)]
#[derive(Subcommand)]
enum Cmd {
    /// 그래픽 화면을 연다(인자 없이 실행해도 같다)
    Gui {
        /// 창 없이 알림 영역에서 조용히 시작한다
        #[arg(long)]
        minimized: bool,
        /// 네트워크 없이 예시 데이터로 화면만 띄운다
        #[arg(long, hide = true)]
        demo: bool,
        /// 화면 모양을 PNG로 저장하고 끝낸다(폴더 경로)
        #[arg(long, hide = true)]
        shots: Option<PathBuf>,
        #[arg(long, hide = true)]
        no_tray: bool,
        #[arg(long, hide = true)]
        dry_input: bool,
        #[arg(long, hide = true)]
        server: Option<String>,
        #[arg(long, hide = true)]
        id: Option<String>,
        #[arg(long, hide = true)]
        password: Option<String>,
        #[arg(long, hide = true)]
        signup: bool,
        #[arg(long, hide = true)]
        no_save: bool,
        #[arg(long, hide = true)]
        connect: Option<String>,
        #[arg(long, hide = true)]
        name: Option<String>,
        #[arg(long, hide = true)]
        live_shot: Option<PathBuf>,
        /// 관리자 권한으로 다시 켠 것: 앞서 실행 중이던 Skylane이 끝나기를 기다린다
        #[arg(long, hide = true)]
        relaunch: bool,
    },
    /// 로그인해서 이 PC를 켜 두고, 같은 아이디의 PC 목록에서 골라 연결한다
    Run {
        /// 계정 서버 주소. "주소" 또는 "주소:포트". 생략하면 저장된 로그인 정보를 쓰거나 물어본다
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        id: Option<String>,
        /// 비밀번호. 생략하면 물어본다(명령줄에 쓰면 기록에 남으므로 시험할 때만 쓴다)
        #[arg(long)]
        password: Option<String>,
        /// 새 계정을 만든다(시험용 서버는 누구나 가입할 수 있다)
        #[arg(long)]
        signup: bool,
        /// 목록에 보일 이 PC의 이름(기본: 컴퓨터 이름)
        #[arg(long)]
        name: Option<String>,
        /// 로그인 정보를 저장하지 않는다
        #[arg(long)]
        no_save: bool,
        /// 이 PC는 켜 두지 않고 다른 PC에 연결만 한다
        #[arg(long)]
        no_host: bool,
        /// 목록만 보여주고 끝낸다
        #[arg(long)]
        list: bool,
        /// 이 이름이나 번호의 PC에 바로 연결한다
        #[arg(long)]
        connect: Option<String>,
        /// 직접 연결을 건너뛰고 서버 중계로만 연결한다(시험용)
        #[arg(long)]
        force_relay: bool,
        /// 그래픽카드를 쓰지 않고 CPU로만 압축하고 푼다
        #[arg(long)]
        software: bool,
        #[command(flatten)]
        stream: StreamArgs,
        #[command(flatten)]
        view: ViewArgs,
    },
    /// 저장된 로그인 정보를 지운다
    Logout,
    /// 계정 서버를 켠다(로그인 확인, PC 목록, 연결 주선, 중계)
    Server(ServerArgs),
    /// 계정 없이, 연결 코드로 이 PC의 화면을 내보내고 원격 입력을 받는다
    Host {
        /// 받을 UDP 포트
        #[arg(long, default_value_t = proto::DEFAULT_PORT)]
        port: u16,
        /// 받을 주소(기본: 모든 네트워크)
        #[arg(long, default_value = "0.0.0.0")]
        bind: IpAddr,
        /// 연결 코드(영문과 숫자 12자 이상). 생략하면 새로 만든다
        #[arg(long)]
        code: Option<String>,
        /// 화면만 보여주고 원격 입력은 받지 않는다
        #[arg(long)]
        view_only: bool,
        /// 그래픽카드를 쓰지 않고 CPU로만 압축한다
        #[arg(long)]
        software: bool,
        /// 이 시간(초)이 지나면 스스로 끝낸다
        #[arg(long)]
        secs: Option<u64>,
        #[command(flatten)]
        stream: StreamArgs,
    },
    /// 계정 없이, 주소와 연결 코드로 호스트에 연결한다
    Connect {
        /// 호스트 주소. "주소" 또는 "주소:포트"
        host: String,
        /// 연결 코드. 생략하면 물어본다
        #[arg(long)]
        code: Option<String>,
        /// 그래픽카드를 쓰지 않고 CPU로만 풀어 그린다
        #[arg(long)]
        software: bool,
        #[command(flatten)]
        view: ViewArgs,
    },
    /// 연결된 모니터 목록을 보여준다
    Monitors,
    /// 네트워크 없이 GPU 경로(하드웨어 압축과 풀기)만 돌려 성능을 잰다
    Hwtest {
        #[arg(long)]
        monitor: Option<usize>,
        #[arg(long, default_value_t = 1)]
        scale: usize,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 10)]
        mbps: u32,
        #[arg(long, default_value_t = 120)]
        frames: u32,
        #[arg(long)]
        png: Option<PathBuf>,
        /// 창을 띄워 실제로 그리면서 잰다
        #[arg(long)]
        window: bool,
    },
    /// 네트워크 없이 CPU 경로(캡처, 인코딩, 디코딩)만 돌려 성능을 재고 결과 그림을 저장한다
    Selftest {
        /// 캡처할 모니터 번호(기본: 주 모니터)
        #[arg(long)]
        monitor: Option<usize>,
        /// 화면 축소 배율(1 = 원본, 2 = 절반)
        #[arg(long, default_value_t = 1)]
        scale: usize,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// 비트레이트(Mbps)
        #[arg(long, default_value_t = 10)]
        mbps: u32,
        /// 돌릴 프레임 수
        #[arg(long, default_value_t = 120)]
        frames: u32,
        /// 마지막 디코딩 결과를 저장할 PNG 경로
        #[arg(long)]
        png: Option<PathBuf>,
    },
}

/// 창 프로그램으로 만들었으므로(더블클릭해도 검은 창이 안 뜨게) 터미널에서 명령으로 쓸 때만 그 터미널의 콘솔에 붙는다.
/// 이미 파이프나 파일로 연결돼 있으면 그대로 쓴다.
#[cfg(windows)]
fn attach_console() {
    use std::os::windows::io::IntoRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };
    let missing = |id| unsafe { GetStdHandle(id).map(|h| h.is_invalid() || h.0.is_null()).unwrap_or(true) };
    let (no_in, no_out, no_err) = (missing(STD_INPUT_HANDLE), missing(STD_OUTPUT_HANDLE), missing(STD_ERROR_HANDLE));
    if !(no_in || no_out || no_err) {
        return;
    }
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            let _ = AllocConsole();
        }
        // 읽기와 쓰기를 모두 열어야 Rust가 콘솔로 알아보고 한글을 올바르게 쓴다.
        let open =
            |name: &str| std::fs::OpenOptions::new().read(true).write(true).open(name).ok().map(|f| HANDLE(f.into_raw_handle()));
        if no_out {
            if let Some(h) = open("CONOUT$") {
                let _ = SetStdHandle(STD_OUTPUT_HANDLE, h);
            }
        }
        if no_err {
            if let Some(h) = open("CONOUT$") {
                let _ = SetStdHandle(STD_ERROR_HANDLE, h);
            }
        }
        if no_in {
            if let Some(h) = open("CONIN$") {
                let _ = SetStdHandle(STD_INPUT_HANDLE, h);
            }
        }
    }
}

#[cfg(windows)]
fn main() -> Result<()> {
    account::migrate_legacy_files();
    diag::init();
    // 인자 없이(더블클릭) 또는 `gui`로 실행하면 그래픽 화면이다. 그 밖의 명령은 터미널에서 쓴다.
    let first = std::env::args().nth(1);
    if first.as_deref().is_some_and(|a| a != "gui") {
        attach_console();
    }
    set_dpi_aware();
    tune_process();
    install_ctrl_handler();
    let r = match Cli::parse().cmd {
        Some(cmd) => dispatch(cmd),
        None if cfg!(server_edition) => ui::run_server(ui::ServerOpts::default()),
        None => ui::run(ui::UiOpts::default()),
    };
    match &r {
        Ok(()) => diag::clean_exit(),
        Err(e) => diag::log(&format!("오류로 종료: {e:#}")),
    }
    r
}

#[cfg(windows)]
fn dispatch(cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Gui {
            minimized,
            demo,
            shots,
            no_tray,
            dry_input,
            server,
            id,
            password,
            signup,
            no_save,
            connect,
            name,
            live_shot,
            relaunch,
        } => {
            if cfg!(server_edition) {
                return ui::run_server(ui::ServerOpts { minimized, shots, relaunch });
            }
            ui::run(ui::UiOpts {
                minimized,
                demo,
                shots,
                no_tray,
                dry_input,
                server,
                id,
                password,
                signup,
                no_save,
                connect,
                name,
                live_shot,
                relaunch,
            })
        }
        Cmd::Run { server, id, password, signup, name, no_save, no_host, list, connect, force_relay, software, stream, view } => {
            app::run(app::AppOpts {
                server,
                id,
                password,
                signup,
                name,
                no_save,
                no_host,
                list,
                connect,
                force_relay,
                monitor: stream.monitor,
                scale: stream.scale,
                fps: stream.fps.clamp(1, 240),
                mbps: stream.mbps.clamp(1, 200),
                dry_input: stream.dry_input,
                software,
                client: view.into_opts(software),
            })
        }
        Cmd::Logout => app::logout(),
        Cmd::Server(args) => args.run(),
        Cmd::Host { port, bind, code, view_only, software, secs, stream } => host::run(host::HostOpts {
            ctl: None,
            bind: SocketAddr::new(bind, port),
            code: Some(code.unwrap_or_else(proto::new_code)),
            account: None,
            monitor: stream.monitor,
            scale: stream.scale,
            fps: stream.fps.clamp(1, 240),
            mbps: stream.mbps.clamp(1, 200),
            view_only,
            dry_input: stream.dry_input,
            software,
            quiet: false,
            max_secs: secs,
            channel: None,
        }),
        Cmd::Connect { host, code, software, view } => {
            let code = match code {
                Some(c) => c,
                None => {
                    print!("연결 코드: ");
                    std::io::stdout().flush()?;
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            client::run_direct(&host, &code, view.into_opts(software))
        }
        Cmd::Monitors => {
            for m in capture::list_monitors()? {
                println!(
                    "{}: {} {}x{} 위치({},{}){}",
                    m.index,
                    m.name,
                    m.width(),
                    m.height(),
                    m.rect.left,
                    m.rect.top,
                    if m.primary { " [주 모니터]" } else { "" }
                );
            }
            Ok(())
        }
        Cmd::Hwtest { monitor, scale, fps, mbps, frames, png, window } => {
            gpu::hwtest(gpu::HwtestOpts { monitor, scale, fps, mbps, frames, png, window })
        }
        Cmd::Selftest { monitor, scale, fps, mbps, frames, png } => selftest(monitor, scale, fps, mbps, frames, png),
    }
}

#[cfg(windows)]
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(period_ms: u32) -> u32;
}

/// 지연을 줄이는 프로세스 설정. Windows의 기본 타이머 간격(약 15.6ms)을 1ms로 낮춰 짧은 대기가 제때 깨어나게 하고,
/// 다른 프로그램이 바쁠 때도 밀리지 않게 우선순위를 한 단계 올린다.
#[cfg(windows)]
fn tune_process() {
    use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass};
    unsafe {
        timeBeginPeriod(1);
        let _ = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
    }
}

/// Ctrl+C, 콘솔 창 닫기를 받으면 바로 죽지 않고 STOP을 켠다. 눌린 채 남은 키를 떼고 상대에게 종료를 알릴 시간을 번다.
#[cfg(windows)]
fn install_ctrl_handler() {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn on_ctrl(kind: u32) -> windows::core::BOOL {
        STOP.store(true, Ordering::SeqCst);
        // Ctrl+C(0), Ctrl+Break(1)가 아니면(창 닫기, 로그오프, 종료) 이 함수가 끝나는 즉시 프로세스가 죽는다.
        if kind > 1 {
            std::thread::sleep(Duration::from_millis(1500));
        }
        true.into()
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(on_ctrl), true);
    }
}

/// 0x00RRGGBB 픽셀을 PNG로 저장한다.
#[cfg(windows)]
pub fn save_png(path: &Path, w: usize, h: usize, rgb: &[u32]) -> Result<()> {
    let rgba: Vec<u8> = rgb.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255]).collect();
    let file = std::fs::File::create(path).with_context(|| format!("{} 생성", path.display()))?;
    let mut e = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.write_header()?.write_image_data(&rgba)?;
    Ok(())
}

/// 좌표를 물리 픽셀로 다루기 위해 DPI 인식을 켠다.
#[cfg(windows)]
fn set_dpi_aware() {
    use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(windows)]
fn selftest(monitor: Option<usize>, scale: usize, fps: u32, mbps: u32, frames: u32, png: Option<PathBuf>) -> Result<()> {
    let mut cap = capture::Capturer::new(monitor)?;
    let mut scaler = codec::Scaler::new(cap.width() as usize, cap.height() as usize, scale)?;
    let (w, h) = (scaler.out_w, scaler.out_h);
    println!("모니터 {} ({}x{}) -> 인코딩 {}x{} @ {}fps, {}Mbps", cap.monitor.name, cap.width(), cap.height(), w, h, fps, mbps);
    let mut enc = codec::H264Encoder::new(w, h, fps, mbps * 1_000_000)?;
    let mut dec = codec::H264Decoder::new()?;

    // 첫 화면이 올 때까지 기다린다.
    let start = Instant::now();
    while !cap.has_frame() {
        cap.grab(100)?;
        if start.elapsed() > Duration::from_secs(5) {
            anyhow::bail!("5초 동안 화면을 받지 못했습니다");
        }
    }

    let (mut t_grab, mut t_scale, mut t_enc, mut t_dec) = (Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let (mut bytes, mut keyframes, mut new_frames, mut decoded) = (0usize, 0u32, 0u32, 0u32);
    let mut last: Option<(usize, usize, Vec<u32>)> = None;
    let begin = Instant::now();
    for i in 0..frames {
        let t = Instant::now();
        if let capture::Grab::New = cap.grab(0)? {
            new_frames += 1;
        }
        t_grab += t.elapsed();

        let t = Instant::now();
        let scaled = scaler.run(cap.frame());
        t_scale += t.elapsed();

        let t = Instant::now();
        let out = enc.encode(scaled, i == 0)?;
        t_enc += t.elapsed();

        if let Some(e) = out {
            bytes += e.data.len();
            if e.keyframe {
                keyframes += 1;
            }
            let t = Instant::now();
            if let Some((dw, dh, rgb)) = dec.decode(&e.data)? {
                decoded += 1;
                if i + 1 == frames || last.is_none() {
                    last = Some((dw, dh, rgb.to_vec()));
                }
            }
            t_dec += t.elapsed();
        }
    }
    let total = begin.elapsed();
    let n = frames as f64;
    let ms = |d: Duration| d.as_secs_f64() * 1000.0 / n;
    println!("프레임 {frames}개: 화면 변화 {new_frames}개, 키프레임 {keyframes}개, 디코딩 성공 {decoded}개");
    println!(
        "평균(ms/프레임): 캡처 {:.2}, 축소 {:.2}, 인코딩 {:.2}, 디코딩 {:.2}, 합계 {:.2} (최대 약 {:.0}fps)",
        ms(t_grab),
        ms(t_scale),
        ms(t_enc),
        ms(t_dec),
        ms(total),
        1000.0 / ms(total)
    );
    println!("압축 크기: 총 {:.1}KB, 프레임당 평균 {:.1}KB", bytes as f64 / 1024.0, bytes as f64 / 1024.0 / n);

    if let (Some(path), Some((dw, dh, rgb))) = (png, last) {
        save_png(&path, dw, dh, &rgb)?;
        println!("디코딩 결과 저장: {} ({}x{})", path.display(), dw, dh);
    }
    Ok(())
}
