//! Windows와 직접 맞닿는 것들: 알림 영역(트레이) 아이콘, 시작 프로그램, 한 번에 하나만 실행, 창 보이기/숨기기.

use anyhow::{Result, anyhow, bail};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow};
use windows::core::{PCWSTR, w};

#[cfg(not(server_edition))]
pub const WINDOW_TITLE: &str = "Skylane";
#[cfg(server_edition)]
pub const WINDOW_TITLE: &str = "Skylane Server";
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
#[cfg(not(server_edition))]
const RUN_VALUE: PCWSTR = w!("Skylane");
#[cfg(server_edition)]
const RUN_VALUE: PCWSTR = w!("SkylaneServer");
#[cfg(not(server_edition))]
const INSTANCE_MUTEX: PCWSTR = w!("Local\\skylane-gui-instance");
#[cfg(server_edition)]
const INSTANCE_MUTEX: PCWSTR = w!("Local\\skylane-server-instance");

#[cfg(not(server_edition))]
const ICON_32: &[u8] = include_bytes!("../../assets/icon_32.png");
#[cfg(not(server_edition))]
const ICON_64: &[u8] = include_bytes!("../../assets/icon_64.png");
#[cfg(not(server_edition))]
const ICON_256: &[u8] = include_bytes!("../../assets/icon_256.png");
#[cfg(server_edition)]
const ICON_32: &[u8] = include_bytes!("../../assets/server/icon_32.png");
#[cfg(server_edition)]
const ICON_64: &[u8] = include_bytes!("../../assets/server/icon_64.png");
#[cfg(server_edition)]
const ICON_256: &[u8] = include_bytes!("../../assets/server/icon_256.png");
const OLD_RUN_VALUE: PCWSTR = w!("pc-remote");

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 이미 실행 중이면 true. 이름 있는 뮤텍스를 만들어 본다(핸들은 프로세스가 끝날 때까지 쥔다).
pub fn already_running() -> bool {
    unsafe {
        match CreateMutexW(None, true, INSTANCE_MUTEX) {
            Ok(h) => {
                let exists = GetLastError() == ERROR_ALREADY_EXISTS;
                let _ = h; // 닫지 않고 프로세스가 끝날 때까지 쥔다
                exists
            }
            // 관리자 권한으로 실행 중인 Skylane이 만든 것은 일반 권한으로 열 수 없다: 이미 실행 중이다.
            Err(e) => e.code() == windows::Win32::Foundation::E_ACCESSDENIED,
        }
    }
}

/// 관리자 권한으로 다시 켠 쪽: 앞서 실행 중이던 Skylane이 끝나기를 `max`까지 기다렸다가 자리를 잡는다.
/// 자리를 잡았으면 true.
pub fn wait_for_instance(max: std::time::Duration) -> bool {
    let t = std::time::Instant::now();
    loop {
        unsafe {
            if let Ok(h) = CreateMutexW(None, true, INSTANCE_MUTEX) {
                if GetLastError() != ERROR_ALREADY_EXISTS {
                    return true; // 닫지 않고 프로세스가 끝날 때까지 쥔다
                }
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
        }
        if t.elapsed() >= max {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// 지금 관리자 권한으로 실행 중인가.
pub fn is_elevated() -> bool {
    crate::input::running_elevated()
}

/// 이 프로그램을 관리자 권한으로 다시 띄운다(Windows 권한 확인 창이 뜬다). 띄웠으면 Ok, 사용자가 취소하면 Err.
/// 띄운 쪽은 이 프로그램이 끝나기를 기다렸다 시작하므로, 부른 쪽은 Ok를 받으면 바로 끝내야 한다.
pub fn relaunch_elevated(minimized: bool) -> Result<()> {
    use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = wide(&std::env::current_exe()?.to_string_lossy());
    let args = wide(if minimized { "gui --relaunch --minimized" } else { "gui --relaunch" });
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| {
        if e.code() == windows::core::HRESULT::from_win32(windows::Win32::Foundation::ERROR_CANCELLED.0) {
            anyhow!("권한 확인 창에서 '아니요'를 눌러서 관리자 권한으로 켜지 않았어요")
        } else {
            anyhow!("관리자 권한으로 다시 켜지 못했어요: {}", e.message())
        }
    })
}

pub fn find_main_window() -> Option<HWND> {
    let title = wide(WINDOW_TITLE);
    unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())).ok().filter(|h| !h.0.is_null()) }
}

/// 사용자가(알림 영역 아이콘, 다시 실행 등으로) 창을 열었다. 숨겨 시작하는 중이면 그만 숨긴다.
pub static USER_SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn show_main_window() {
    USER_SHOWN.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(h) = find_main_window() {
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
            let _ = ShowWindow(h, SW_RESTORE);
            let _ = SetForegroundWindow(h);
        }
    }
}

pub fn hide_main_window() {
    if let Some(h) = find_main_window() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// Windows를 켤 때 자동으로 실행되게 등록돼 있는가(시작 프로그램 항목 또는 관리자 권한 예약 작업).
pub fn autostart_enabled() -> bool {
    run_value_exists() || task_exists()
}

fn run_value_exists() -> bool {
    unsafe {
        let mut size = 0u32;
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, Some(&mut size)).is_ok() && size > 2
    }
}

/// 관리자 권한으로 자동 실행하는 예약 작업 이름. 시작 프로그램(레지스트리 Run)으로는 권한 확인 없이 관리자 권한으로
/// 켤 수 없어서, '로그온할 때, 가장 높은 권한으로' 실행하는 예약 작업을 쓴다.
#[cfg(not(server_edition))]
const TASK_NAME: &str = "Skylane";
#[cfg(server_edition)]
const TASK_NAME: &str = "SkylaneServer";

fn schtasks(args: &[&str]) -> std::io::Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("schtasks.exe").args(args).creation_flags(CREATE_NO_WINDOW).output()
}

fn task_exists() -> bool {
    schtasks(&["/Query", "/TN", TASK_NAME]).is_ok_and(|o| o.status.success())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// 로그온하면 `command args`를 `run_level`(HighestAvailable 또는 LeastPrivilege)로 실행하는 예약 작업 XML.
/// 기본 예약 작업은 72시간 뒤 끝내고 배터리일 때 멈추므로 둘 다 끈다.
fn task_xml(user: &str, command: &str, args: &str, run_level: &str) -> String {
    let (user, command, args) = (xml_escape(user), xml_escape(command), xml_escape(args));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Skylane을 관리자 권한으로 자동 실행</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>{run_level}</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>"{command}"</Command><Arguments>{args}</Arguments></Exec></Actions>
</Task>
"#
    )
}

fn create_task(name: &str, run_level: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        (_, Ok(u)) => u,
        _ => bail!("Windows 사용자 이름을 알 수 없어요"),
    };
    let xml = task_xml(&user, &exe.to_string_lossy(), "gui --minimized", run_level);
    let path = std::env::temp_dir().join(format!("skylane-task-{}.xml", std::process::id()));
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(xml.encode_utf16().flat_map(|c| c.to_le_bytes()));
    std::fs::write(&path, bytes)?;
    let out = schtasks(&["/Create", "/TN", name, "/XML", &path.to_string_lossy(), "/F"]);
    let _ = std::fs::remove_file(&path);
    let out = out?;
    if !out.status.success() {
        bail!("관리자 권한 자동 실행을 등록하지 못했어요(예약 작업 오류 {})", out.status.code().unwrap_or(-1));
    }
    Ok(())
}

fn delete_task(name: &str) -> bool {
    schtasks(&["/Delete", "/TN", name, "/F"]).is_ok_and(|o| o.status.success())
}

/// 자동 실행 방식을 '관리자 권한으로 실행' 설정에 맞춘다(자동 실행이 켜져 있을 때만).
/// 관리자 권한이면 예약 작업, 아니면 시작 프로그램 항목. 예약 작업을 만들거나 지우려면 관리자 권한이어야 한다.
pub fn sync_autostart(admin: bool) {
    if !is_elevated() {
        return;
    }
    if admin && run_value_exists() && !task_exists() {
        let _ = set_autostart(true, true);
    } else if !admin && task_exists() {
        let _ = set_autostart(true, false);
    }
}

/// 이름이 pc-remote였을 때 등록한 시작 프로그램 항목이 있으면 지우고 Skylane으로 다시 등록한다.
pub fn migrate_autostart() {
    if cfg!(server_edition) {
        return;
    }
    unsafe {
        let mut size = 0u32;
        let old = RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, OLD_RUN_VALUE, RRF_RT_REG_SZ, None, None, Some(&mut size)).is_ok()
            && size > 2;
        if old {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, OLD_RUN_VALUE);
            let _ = set_autostart(true, false);
        }
    }
}

/// 자동 실행을 켜거나 끈다. 등록할 때는 지금 이 실행 파일의 경로를 쓴다.
/// `admin`이고 지금 관리자 권한이면 권한 확인 없이 관리자 권한으로 켜지는 예약 작업으로 등록한다.
pub fn set_autostart(on: bool, admin: bool) -> Result<()> {
    if on && admin && is_elevated() {
        create_task(TASK_NAME, "HighestAvailable")?;
        unsafe {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE);
        }
        return Ok(());
    }
    if task_exists() && !delete_task(TASK_NAME) && !on {
        bail!("관리자 권한 자동 실행을 끄려면 Skylane을 관리자 권한으로 켜야 해요");
    }
    unsafe {
        if on {
            let exe = std::env::current_exe()?;
            let cmd = format!("\"{}\" gui --minimized", exe.display());
            let data = wide(&cmd);
            let err = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            );
            if err.0 != 0 {
                bail!("시작 프로그램에 등록하지 못했습니다(오류 {})", err.0);
            }
        } else {
            // 등록돼 있지 않아도 괜찮다.
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE);
        }
    }
    Ok(())
}

/// 앱 아이콘(tools/make_icon.py로 만든 PNG). 창, 알림 영역 아이콘에 같이 쓴다.
/// 32 이하는 32, 그보다 크면 64를 쓴다. 가로세로는 요청한 `size`가 아니라 돌려주는 그림의 크기다.
pub fn app_icon_rgba(size: u32) -> (Vec<u8>, u32) {
    decode_png(if size <= 32 { ICON_32 } else { ICON_64 })
}

/// 화면에 크게 보이는 로고(256px).
pub fn logo_rgba() -> (Vec<u8>, u32) {
    decode_png(ICON_256)
}

fn decode_png(bytes: &[u8]) -> (Vec<u8>, u32) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().expect("내장 아이콘이 깨졌습니다");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("내장 아이콘 크기")];
    let info = reader.next_frame(&mut buf).expect("내장 아이콘을 읽지 못했습니다");
    debug_assert_eq!(info.color_type, png::ColorType::Rgba);
    buf.truncate(info.buffer_size());
    (buf, info.width)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 내 사용자 레지스트리의 시작 프로그램 항목을 켰다 끈 뒤 원래대로 돌려 놓는다.
    #[test]
    #[ignore = "사용자 레지스트리(HKCU Run)를 잠깐 바꾼다"]
    fn autostart_toggles_and_restores() {
        let before = autostart_enabled();
        set_autostart(true, false).unwrap();
        assert!(autostart_enabled());
        set_autostart(false, false).unwrap();
        assert!(!autostart_enabled());
        set_autostart(false, false).unwrap(); // 이미 없어도 괜찮다
        if before {
            set_autostart(true, false).unwrap();
        }
    }

    /// 예약 작업 XML이 Windows에 받아들여지는지: 일반 권한으로 만들 수 있는 LeastPrivilege로 이름을 바꿔 만들고 지운다.
    #[test]
    #[ignore = "내 예약 작업을 잠깐 만든다"]
    fn task_xml_is_accepted() {
        let name = "SkylaneXmlTest";
        create_task(name, "LeastPrivilege").unwrap();
        let q = schtasks(&["/Query", "/TN", name, "/XML"]).unwrap();
        let text = String::from_utf8_lossy(&q.stdout).to_string();
        assert!(delete_task(name));
        assert!(text.contains("PT0S"), "{text}");
        assert!(text.contains("gui --minimized"), "{text}");
    }

    #[test]
    fn task_xml_escapes_paths() {
        let x = task_xml("PC\\me", "C:\\A&B\\skylane.exe", "gui --minimized", "HighestAvailable");
        assert!(x.contains("C:\\A&amp;B\\skylane.exe"));
        assert!(x.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(x.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
    }

    #[test]
    fn icon_has_rounded_transparent_corners() {
        for want in [32u32, 64] {
            let (px, w) = app_icon_rgba(want);
            assert_eq!(w, want);
            assert_eq!(px.len(), (w * w * 4) as usize);
            assert_eq!(px[3], 0, "모서리는 투명해야 한다");
            let mid = ((w / 2 * w + w / 2) * 4) as usize;
            assert_eq!(px[mid + 3], 255);
        }
    }
}
