//! 진단 기록: 프로그램 오류, 갑작스러운 종료, 화면(OpenGL) 시작 실패를 실행 파일 옆 `error.log`에 남긴다.
//! 창 프로그램이라 콘솔이 없어서, 이 기록이 없으면 다른 PC에서 왜 꺼졌는지 알 수 없다.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

/// 첫 화면이 열리면 켠다. 그 전의 오류는 사용자에게 창으로 알린다.
static STARTED: AtomicBool = AtomicBool::new(false);

const MAX_LOG: u64 = 512 * 1024;

fn log_path() -> std::path::PathBuf {
    std::env::current_exe().unwrap_or_else(|_| "skylane.exe".into()).with_file_name("error.log")
}

fn now() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// 한 줄(또는 여러 줄)을 시각과 함께 붙인다. 512KB를 넘으면 새로 시작한다.
pub fn log(msg: &str) {
    let path = log_path();
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[{}] {msg}", now());
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn message_box(text: &str, yes_no: bool) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONERROR, MB_YESNO, MB_OK, MessageBoxW};
    let (t, c) = (wide(text), wide("Skylane"));
    let style = MB_ICONERROR | if yes_no { MB_YESNO } else { MB_OK };
    unsafe { MessageBoxW(None, windows::core::PCWSTR(t.as_ptr()), windows::core::PCWSTR(c.as_ptr()), style) == IDYES }
}

fn open_url(url: &str) {
    use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let u = wide(url);
    unsafe {
        ShellExecuteW(None, windows::core::w!("open"), windows::core::PCWSTR(u.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

/// 그래픽카드 제조사 번호로 드라이버 받는 곳을 고른다. 제조사를 모르거나 윈도우 기본 그래픽뿐이면
/// 마이크로소프트의 'OpenCL, OpenGL 및 Vulkan 호환 팩' 페이지로 보낸다.
fn driver_url(vendor: u32) -> &'static str {
    match vendor {
        0x10DE => "https://www.nvidia.com/Download/index.aspx",
        0x1002 | 0x1022 => "https://www.amd.com/en/support/download/drivers.html",
        0x8086 => "https://www.intel.com/content/www/us/en/download-center/home.html",
        _ => "https://apps.microsoft.com/detail/9nqpsl29bfff",
    }
}

fn gpu_vendor() -> u32 {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    unsafe {
        let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return 0 };
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            // 0x1414는 윈도우 기본 그래픽(소프트웨어)이라 건너뛴다.
            if let Ok(d) = a.GetDesc1() {
                if d.VendorId != 0x1414 {
                    return d.VendorId;
                }
            }
            i += 1;
        }
        0
    }
}

/// 창 만들기가 실패했을 때: 기록하고, OpenGL을 쓸 수 없다는 안내와 드라이버 받는 곳 열기를 보여 준다.
pub fn gui_failed(err: anyhow::Error) -> anyhow::Error {
    log(&format!("화면 시작 실패: {err:#}"));
    let url = driver_url(gpu_vendor());
    let text = format!(
        "화면을 열지 못했어요. 이 PC에서 OpenGL을 쓸 수 없는 것 같아요.\n\n\
         그래픽카드 드라이버를 설치하거나 업데이트한 뒤 다시 실행해 주세요. (원격 데스크톱이나 가상 머신에서는 OpenGL이 막혀 있을 수 있어요.)\n\n\
         드라이버 받는 페이지를 열까요?\n{url}\n\n(자세한 내용은 error.log에 남겼어요)"
    );
    if message_box(&text, true) {
        open_url(url);
    }
    err
}

/// 첫 화면이 열렸다. 이후의 오류는 창 없이 기록만 한다.
pub fn started() {
    STARTED.store(true, Ordering::Relaxed);
}

unsafe extern "system" fn on_crash(info: *const windows::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    let rec = unsafe { (*info).ExceptionRecord };
    let (code, addr) = unsafe { ((*rec).ExceptionCode.0, (*rec).ExceptionAddress as usize) };
    log(&format!("프로그램이 갑자기 멈췄어요(Windows 예외 0x{code:08X}, 주소 0x{addr:X})"));
    0 // 계속 찾기: Windows가 평소처럼 끝낸다
}

/// 프로그램 시작 때 한 번. 오류 기록 장치를 걸고 "시작" 줄을 남긴다.
/// 시작 줄 뒤에 "정상 종료"가 없으면 중간에 강제로 꺼진 것이다.
pub fn init() {
    std::panic::set_hook(Box::new(|p| {
        let bt = std::backtrace::Backtrace::force_capture();
        log(&format!("프로그램 오류: {p}\n{bt}"));
        if !STARTED.load(Ordering::Relaxed) {
            message_box("시작하다가 오류가 났어요. 실행 파일 옆의 error.log를 확인해 주세요.", false);
        }
    }));
    unsafe { windows::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(Some(on_crash)) };
    log(&format!("시작 v{} ({})", env!("CARGO_PKG_VERSION"), std::env::args().skip(1).collect::<Vec<_>>().join(" ")));
}

pub fn clean_exit() {
    log("정상 종료");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_page_follows_gpu_vendor() {
        assert!(driver_url(0x10DE).contains("nvidia"));
        assert!(driver_url(0x1002).contains("amd"));
        assert!(driver_url(0x8086).contains("intel"));
        assert!(driver_url(0).contains("microsoft"), "제조사를 모르면 마이크로소프트 호환 팩");
    }

    #[test]
    fn log_is_appended_next_to_exe() {
        log("시험 줄");
        let text = std::fs::read_to_string(log_path()).unwrap();
        assert!(text.contains("시험 줄"));
        let _ = std::fs::remove_file(log_path());
    }
}
