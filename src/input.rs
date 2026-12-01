//! 호스트 쪽 입력 넣기: 받은 이벤트를 SendInput으로 이 PC에 적용한다.
//!
//! 한계: 관리자 권한 창, UAC 확인 화면, 잠금 화면에는 일반 권한 프로그램의 입력이 들어가지 않는다.
//!
//! 마우스 좌표: 받은 좌표(0..=65535)를 지금 보내는 영역(모니터 하나, 또는 모든 모니터를 감싸는 사각형)의 픽셀로 펼치고,
//! 그 픽셀을 가상 데스크톱 전체 기준의 절대 좌표로 바꿔 MOUSEEVENTF_VIRTUALDESK와 함께 넣는다.
//! VIRTUALDESK가 없으면 절대 좌표가 주 모니터에만 펼쳐져서, 주 모니터보다 왼쪽이나 위(음수 좌표)에 있는 모니터로 갈 수 없다.

use crate::proto::InputEvent;
use std::collections::BTreeSet;
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

pub struct Injector {
    /// 받은 좌표를 펼칠 영역(가상 데스크톱 좌표). 모니터 하나 또는 모든 모니터를 감싸는 사각형.
    monitor: RECT,
    /// 가상 데스크톱 전체(물리 픽셀)와, 그것을 구할 때 본 GetSystemMetrics 값(바뀌면 다시 구한다).
    desk: Option<(RECT, [i32; 4])>,
    /// true면 실제로 넣지 않고 기록만 한다(시험용).
    dry: bool,
    keys: BTreeSet<(u8, bool)>,
    buttons: [bool; 3],
    /// 마지막으로 커서를 옮긴 곳(가상 데스크톱 픽셀).
    last_px: Option<(i32, i32)>,
    pub applied: u64,
    pub moves: u64,
    /// 보는 쪽에 알릴 안내(관리자 권한 창 때문에 조작이 막힘). `take_notice`로 꺼낸다.
    notice: Option<&'static str>,
    notice_at: Option<std::time::Instant>,
}

/// 스캔 코드에 확장 표시가 필요한 키(방향키, Insert/Delete/Home/End/PageUp/PageDown, Win, 오른쪽 Ctrl/Alt 등).
fn is_extended(vk: u8) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5)
}

impl Injector {
    pub fn new(monitor: RECT, dry: bool) -> Self {
        Injector {
            monitor,
            desk: None,
            dry,
            keys: BTreeSet::new(),
            buttons: [false; 3],
            last_px: None,
            applied: 0,
            moves: 0,
            notice: None,
            notice_at: None,
        }
    }

    /// 받은 좌표를 펼칠 영역을 바꾼다(보는 모니터를 바꿨을 때). 가상 데스크톱 크기도 다시 구한다.
    pub fn set_rect(&mut self, rect: RECT) {
        self.monitor = rect;
        self.desk = None;
    }

    /// 지금 펼치는 영역.
    pub fn rect(&self) -> RECT {
        self.monitor
    }

    /// 가상 데스크톱 전체. 모니터 배치가 바뀌었으면(GetSystemMetrics 값이 달라졌으면) 다시 구한다.
    fn desk(&mut self) -> RECT {
        let sig = system_desk();
        match self.desk {
            Some((d, s)) if s == sig => d,
            _ => {
                let d = physical_desk(sig);
                self.desk = Some((d, sig));
                d
            }
        }
    }

    pub fn apply(&mut self, ev: InputEvent) {
        self.applied += 1;
        match ev {
            InputEvent::MouseMove { x, y } => {
                self.moves += 1;
                let (px, py) = self.to_pixel(x, y);
                self.last_px = Some((px, py));
                if self.dry {
                    if self.moves % 50 == 1 {
                        println!("[입력 기록] 마우스 이동 -> ({px},{py}) (누적 {}회)", self.moves);
                    }
                    return;
                }
                let (ax, ay) = pixel_to_absolute(self.desk(), px, py);
                send_mouse(ax, ay, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
            }
            InputEvent::MouseButton { button, down } => {
                let b = button as usize;
                if self.buttons[b] == down {
                    return;
                }
                self.buttons[b] = down;
                if self.dry {
                    println!("[입력 기록] 마우스 버튼 {button} {}", if down { "누름" } else { "뗌" });
                    return;
                }
                if down {
                    self.leave_elevated_front();
                }
                send_mouse(0, 0, 0, button_flag(button, down));
            }
            InputEvent::Wheel { delta } => {
                if self.dry {
                    println!("[입력 기록] 휠 {delta}");
                    return;
                }
                send_mouse(0, 0, delta as i32, MOUSEEVENTF_WHEEL);
            }
            InputEvent::Key { vk, down, ext } => {
                if down {
                    self.keys.insert((vk, ext));
                } else {
                    self.keys.remove(&(vk, ext));
                }
                if self.dry {
                    println!("[입력 기록] 키 0x{vk:02X} {}", if down { "누름" } else { "뗌" });
                    return;
                }
                if down && elevated_front().is_some() {
                    self.warn(blocked_notice());
                }
                // 넣기 전 입력기 상태는 키를 넣기 전에 읽어야 한다(넣은 뒤에 읽으면 바뀐 상태를 '전'으로 보고 대체 경로가 되돌린다).
                let ime_before = (down && matches!(vk, 0x15 | 0x19)).then(ime_now);
                let sent = send_key(vk, down, ext);
                if let Some(before) = ime_before {
                    ime_trace(vk, ext, sent, before);
                }
            }
        }
    }

    /// 보는 쪽에 띄울 안내가 있으면 꺼낸다.
    pub fn take_notice(&mut self) -> Option<&'static str> {
        self.notice.take()
    }

    /// 같은 안내를 5초에 한 번만 낸다.
    fn warn(&mut self, text: &'static str) {
        if self.notice_at.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5)) {
            return;
        }
        self.notice_at = Some(std::time::Instant::now());
        self.notice = Some(text);
    }

    /// 관리자 권한 창(작업 관리자 등)이 맨 앞이면 일반 권한인 이 프로그램이 넣는 입력은 Windows가 모두 버린다(UIPI).
    /// 누르는 곳에 일반 창(바탕화면 포함)이 있으면 그 창을 먼저 앞으로 가져와서 클릭이 들어가게 한다.
    /// 누르는 곳이 바로 그 관리자 권한 창이면 조작할 수 없으니 안내만 남긴다.
    fn leave_elevated_front(&mut self) {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, SetForegroundWindow, WindowFromPoint};
        let Some(front) = elevated_front() else { return };
        let Some((px, py)) = self.last_px else { return };
        let target = unsafe { GetAncestor(WindowFromPoint(POINT { x: px, y: py }), GA_ROOT) };
        if target.0.is_null() || target == front || window_is_higher(target) {
            self.warn(blocked_notice());
            return;
        }
        // 이 프로그램이 마지막 입력을 넣은 쪽이어야 앞창을 바꿀 수 있다(Alt를 눌렀다 떼면 확실해진다).
        send_key(0xA4, true, false);
        send_key(0xA4, false, false);
        unsafe {
            let _ = SetForegroundWindow(target);
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }

    /// 마지막으로 커서를 옮긴 곳(가상 데스크톱 픽셀).
    pub fn last_pixel(&self) -> Option<(i32, i32)> {
        self.last_px
    }

    /// 끌던 것(창 제목 표시줄 등)을 (px, py)에 놓는다: 커서를 옮기고 잠깐 기다린 뒤 왼쪽 버튼을 뗀다.
    /// Windows의 창 옮기기 루프가 옮긴 자리를 먼저 반영하도록 두 번에 나눠 옮기고 30ms씩 쉰다.
    pub fn drop_at(&mut self, px: i32, py: i32) {
        self.last_px = Some((px, py));
        let held = std::mem::take(&mut self.buttons[0]);
        if self.dry {
            println!("[입력 기록] 끌던 것을 ({px},{py})에 놓음{}", if held { "" } else { "(버튼은 이미 떼어져 있음)" });
            return;
        }
        let desk = self.desk();
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        let (ax, ay) = pixel_to_absolute(desk, px, py - 1);
        send_mouse(ax, ay, 0, flags);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let (ax, ay) = pixel_to_absolute(desk, px, py);
        send_mouse(ax, ay, 0, flags);
        std::thread::sleep(std::time::Duration::from_millis(30));
        if held {
            send_mouse(0, 0, 0, button_flag(0, false));
        }
    }

    /// 눌린 채로 남은 키와 버튼을 모두 뗀다. 연결이 끊길 때 반드시 부른다.
    pub fn release_all(&mut self) {
        for (vk, ext) in std::mem::take(&mut self.keys) {
            if self.dry {
                println!("[입력 기록] 키 0x{vk:02X} 자동 뗌");
            } else {
                send_key(vk, false, ext);
            }
        }
        for b in 0..3u8 {
            if std::mem::take(&mut self.buttons[b as usize]) {
                if self.dry {
                    println!("[입력 기록] 마우스 버튼 {b} 자동 뗌");
                } else {
                    send_mouse(0, 0, 0, button_flag(b, false));
                }
            }
        }
    }

    fn to_pixel(&self, x: u16, y: u16) -> (i32, i32) {
        normalized_to_pixel(self.monitor, x, y)
    }
}

/// 받은 좌표(0..=65535)를 `rect` 안의 픽셀로 펼친다. 0은 왼쪽(위) 끝 픽셀, 65535는 오른쪽(아래) 끝 픽셀.
pub fn normalized_to_pixel(rect: RECT, x: u16, y: u16) -> (i32, i32) {
    let w = (rect.right - rect.left).max(1) as i64;
    let h = (rect.bottom - rect.top).max(1) as i64;
    let px = rect.left as i64 + (x as i64 * (w - 1) + 32767) / 65535;
    let py = rect.top as i64 + (y as i64 * (h - 1) + 32767) / 65535;
    (px as i32, py as i32)
}

/// 가상 데스크톱 픽셀을 SendInput 절대 좌표(0..=65535, MOUSEEVENTF_VIRTUALDESK 기준)로 바꾼다.
/// Windows는 절대 좌표를 `원점 + (값 * 폭) >> 16`으로 픽셀에 되돌린다. 픽셀 가운데를 겨냥해서 반올림 오차가 없다.
pub fn pixel_to_absolute(desk: RECT, px: i32, py: i32) -> (i32, i32) {
    let vw = (desk.right - desk.left).max(1) as i64;
    let vh = (desk.bottom - desk.top).max(1) as i64;
    let ax = ((px - desk.left) as i64 * 65536 + 32768) / vw;
    let ay = ((py - desk.top) as i64 * 65536 + 32768) / vh;
    (ax.clamp(0, 65535) as i32, ay.clamp(0, 65535) as i32)
}

/// 받은 좌표를 바로 SendInput 절대 좌표로(위 둘을 합친 것).
pub fn normalized_to_absolute(rect: RECT, desk: RECT, x: u16, y: u16) -> (i32, i32) {
    let (px, py) = normalized_to_pixel(rect, x, y);
    pixel_to_absolute(desk, px, py)
}

/// GetSystemMetrics의 가상 데스크톱(왼쪽, 위, 폭, 높이). DPI 인식 프로세스에서는 물리 픽셀이다.
fn system_desk() -> [i32; 4] {
    unsafe {
        [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        ]
    }
}

/// 가상 데스크톱 전체. 받은 좌표를 펼치는 사각형(`monitor`)과 같은 좌표계여야 해서, 그 사각형을 만든
/// 모니터 목록(DXGI)을 감싸는 사각형을 쓴다. 못 구하면 GetSystemMetrics 값을 쓴다.
/// 둘 다 DPI 인식이 꺼진 프로세스에서는 배율을 적용한 값이 나오므로, 프로그램은 시작할 때 DPI 인식을 켠다(main.rs).
fn physical_desk(sig: [i32; 4]) -> RECT {
    let rects: Vec<RECT> = crate::capture::list_monitors().unwrap_or_default().into_iter().map(|m| m.rect).collect();
    if rects.is_empty() {
        return RECT { left: sig[0], top: sig[1], right: sig[0] + sig[2], bottom: sig[1] + sig[3] };
    }
    crate::capture::layout(&rects).bounds
}

fn button_flag(button: u8, down: bool) -> MOUSE_EVENT_FLAGS {
    match (button, down) {
        (0, true) => MOUSEEVENTF_LEFTDOWN,
        (0, false) => MOUSEEVENTF_LEFTUP,
        (1, true) => MOUSEEVENTF_RIGHTDOWN,
        (1, false) => MOUSEEVENTF_RIGHTUP,
        (_, true) => MOUSEEVENTF_MIDDLEDOWN,
        (_, false) => MOUSEEVENTF_MIDDLEUP,
    }
}

fn blocked_notice() -> &'static str {
    BLOCKED_NOTICE
}

const BLOCKED_NOTICE: &str = "원격 PC에서 관리자 권한 창(작업 관리자 등)이 맨 앞이라 그 창은 조작할 수 없어요. \
바탕화면이나 다른 창을 누르면 다시 조작돼요. 원격 PC의 Skylane 설정에서 '관리자 권한으로 실행'을 켜면 그 창도 조작할 수 있어요";

/// 맨 앞 창이 이 프로그램보다 높은 권한(관리자 권한)으로 실행 중이면 그 창.
pub fn elevated_front() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let fg = unsafe { GetForegroundWindow() };
    (!fg.0.is_null() && window_is_higher(fg)).then_some(fg)
}

/// 창을 만든 프로그램이 이 프로그램보다 높은 무결성 수준(관리자 권한 등)으로 실행 중인가.
fn window_is_higher(h: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    // 관리자 권한으로 실행 중이면 막힌다고 보지 않는다. 시스템 계정으로 도는 창(NVIDIA 알림 영역 메뉴 등)은
    // 실제로 조작이 되는데도 '더 높은 권한'으로 읽혀, 안내가 잘못 뜨고 앞창을 괜히 바꿨다.
    if running_elevated() {
        return false;
    }
    is_higher(process_integrity(pid), own_integrity())
}

/// 권한 수준 `il`이 내 것(`mine`)보다 높은가. 읽지 못한 것(시스템 계정으로 도는 그래픽 드라이버 알림 영역 메뉴 등)은
/// 실제로는 조작되는 경우가 많아, 막힌다고 단정하지 않는다(잘못된 안내와 앞창 바꾸기를 하지 않게).
fn is_higher(il: Option<u32>, mine: u32) -> bool {
    il.is_some_and(|il| il > mine)
}

fn own_integrity() -> u32 {
    static IL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *IL.get_or_init(|| process_integrity(std::process::id()).unwrap_or(0x2000))
}

/// 프로그램의 무결성 수준(0x2000 보통, 0x3000 높음(관리자), 0x4000 시스템). 읽지 못하면 None.
fn process_integrity(pid: u32) -> Option<u32> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel};
    use windows::Win32::System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let ph = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(ph, TOKEN_QUERY, &mut token).is_ok();
        let _ = CloseHandle(ph);
        if !opened {
            return None;
        }
        let mut buf = [0u64; 16];
        let mut len = 0u32;
        let ok = GetTokenInformation(token, TokenIntegrityLevel, Some(buf.as_mut_ptr() as *mut _), 128, &mut len).is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        let n = *GetSidSubAuthorityCount(sid);
        if n == 0 {
            return None;
        }
        Some(*GetSidSubAuthority(sid, (n - 1) as u32))
    }
}

/// 이 프로그램이 관리자 권한(높은 무결성 수준 이상)으로 실행 중인가.
pub fn running_elevated() -> bool {
    own_integrity() >= 0x3000
}

/// 이 프로그램이 넣은 입력의 표시(dwExtraInfo). 같은 PC에서 보는 쪽 창이 전체 화면이어도 호스트가 넣은 키를
/// 가로채 되먹임이 생기지 않게 보는 쪽 키보드 훅이 이 표시가 붙은 키만 건드리지 않는다.
pub const INJECT_TAG: usize = 0x534B_594C;

fn send_mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: INJECT_TAG } },
    };
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[link(name = "imm32")]
unsafe extern "system" {
    fn ImmGetDefaultIMEWnd(h: isize) -> isize;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn SendMessageTimeoutW(h: isize, msg: u32, w: usize, l: isize, flags: u32, timeout: u32, result: *mut usize) -> isize;
}

/// 창의 입력기 상태: 기본 입력기 창(0이면 없음), 한/영 열림, 변환 방식(답이 없으면 None).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImeState {
    wnd: isize,
    open: Option<usize>,
    conv: Option<usize>,
}

impl std::fmt::Display for ImeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.wnd == 0 {
            return write!(f, "입력기창 없음");
        }
        write!(f, "열림={:?} 변환={:?}", self.open, self.conv)
    }
}

/// WM_IME_CONTROL(0x283)을 입력기 창에 보낸다. SMTO_ABORTIFHUNG(2), 100ms 제한. 답이 없으면 None.
fn ime_control(w: isize, cmd: usize, value: isize) -> Option<usize> {
    let mut r = 0usize;
    (unsafe { SendMessageTimeoutW(w, 0x283, cmd, value, 2, 100, &mut r) } != 0).then_some(r)
}

/// 창 `fg`의 입력기 상태. IMC_GETOPENSTATUS(5), IMC_GETCONVERSIONMODE(1).
fn ime_status(fg: isize) -> ImeState {
    let w = unsafe { ImmGetDefaultIMEWnd(fg) };
    if w == 0 {
        return ImeState { wnd: 0, open: None, conv: None };
    }
    ImeState { wnd: w, open: ime_control(w, 5, 0), conv: ime_control(w, 1, 0) }
}

/// 한/영 키를 넣고 0.3초 뒤에도 상태가 그대로면 입력기에 직접 넣을 새 열림 값. 바뀌었거나(열림이든 변환 방식이든),
/// 입력기 창이 없거나 다른 창으로 바뀌었거나, 열림을 읽지 못했으면 None(아무것도 하지 않는다).
fn ime_fallback(before: ImeState, after: ImeState) -> Option<usize> {
    if before.wnd == 0 || before.wnd != after.wnd || before.conv != after.conv {
        return None;
    }
    match (before.open, after.open) {
        (Some(a), Some(b)) if a == b => Some(if a == 0 { 1 } else { 0 }),
        _ => None,
    }
}

/// 받은 한/영 키 누름 번호(0.3초 안에 또 눌렀으면 앞의 것에는 대체 경로를 쓰지 않는다).
static IME_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 진단 기록 한 줄을 실행 파일 옆 `skylane-keys.log`에 붙인다(512KB를 넘으면 새로 시작).
fn append_diag(line: &str) {
    use std::io::Write;
    let path = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("skylane.exe")).with_file_name("skylane-keys.log");
    let fresh = std::fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false);
    let file = if fresh { std::fs::File::create(&path) } else { std::fs::OpenOptions::new().create(true).append(true).open(&path) };
    if let Ok(mut f) = file {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(f, "{:02}:{:02}:{:02}(UTC) {line}", secs / 3600 % 24, secs / 60 % 60, secs % 60);
    }
}

/// 원격에서 온 한/영, 한자 키를 넣은 뒤 이 PC의 앞창과 입력기 상태가 바뀌었는지 기록한다(안 바뀔 때 원인을 찾으려고).
/// 상태를 읽는 데 시간이 걸릴 수 있어 키를 넣는 흐름을 막지 않게 따로 스레드에서 한다.
/// 안전장치: 한/영(0x15) 키를 넣고 0.3초 뒤에도 열림과 변환 방식이 그대로면(키보드가 다르거나 보안 프로그램이 넣은 키를
/// 막는 경우) 앞창의 기본 입력기 창에 IMC_SETOPENSTATUS(6)로 열림을 직접 뒤집는다. 입력기가 없는 창이면 아무것도 하지 않는다.
/// 지금 앞창의 입력기 상태.
fn ime_now() -> ImeState {
    ime_status(unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize)
}

fn ime_trace(vk: u8, ext: bool, sent: u32, before: ImeState) {
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow};
    let fg = unsafe { GetForegroundWindow() };
    let raw = fg.0 as isize;
    let mut cls = [0u16; 64];
    let n = unsafe { GetClassNameW(fg, &mut cls) }.max(0) as usize;
    let class = String::from_utf16_lossy(&cls[..n.min(64)]);
    let head = format!("호스트: 한/영 키 받음 vk=0x{vk:02X} 확장={ext} 넣은수={sent} 앞창클래스={class} 넣기전[{before}]");
    let seq = IME_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let _ = std::thread::Builder::new().name("skylane-ime-trace".into()).spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        let after = ime_status(raw);
        let mut line = format!("{head} 0.3초뒤[{after}]");
        let latest = IME_SEQ.load(std::sync::atomic::Ordering::SeqCst) == seq;
        let now_fg = unsafe { GetForegroundWindow() }.0 as isize;
        match ime_fallback(before, after) {
            Some(open) if vk == 0x15 && latest && now_fg == raw => {
                // IMC_SETOPENSTATUS(6): 열림을 직접 정한다(100ms 제한).
                let r = ime_control(after.wnd, 6, open as isize);
                std::thread::sleep(std::time::Duration::from_millis(50));
                line.push_str(&format!(" -> 안 바뀌어 대체 경로(IMC_SETOPENSTATUS={open}) 답={r:?} 그뒤[{}]", ime_status(raw)));
            }
            Some(_) if vk == 0x15 => {
                line.push_str(if !latest { " -> 안 바뀜, 곧바로 또 눌러 대체 경로 안 씀" } else { " -> 안 바뀜, 앞창이 바뀌어 대체 경로 안 씀" });
            }
            _ => {}
        }
        append_diag(&line);
    });
}

/// 이 PC에 키 하나를 넣는다(`INJECT_TAG`를 붙여 원격 화면 키보드 훅이 건드리지 않는다). 넣은 입력 수를 돌려준다.
pub(crate) fn send_key(vk: u8, down: bool, ext: bool) -> u32 {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    if ext || is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk as u16), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: INJECT_TAG },
        },
    };
    unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 한/영을 넣고도 입력기 상태가 그대로일 때만 열림을 뒤집는다. 입력기가 없거나, 바뀌었거나, 읽지 못하면 안 한다.
    #[test]
    fn ime_fallback_only_when_nothing_changed() {
        let s = |wnd: isize, open: Option<usize>, conv: Option<usize>| ImeState { wnd, open, conv };
        assert_eq!(ime_fallback(s(5, Some(0), Some(0)), s(5, Some(0), Some(0))), Some(1));
        assert_eq!(ime_fallback(s(5, Some(1), Some(1)), s(5, Some(1), Some(1))), Some(0));
        assert_eq!(ime_fallback(s(5, Some(0), Some(0)), s(5, Some(1), Some(1))), None, "바뀌었다");
        assert_eq!(ime_fallback(s(5, Some(1), Some(0)), s(5, Some(1), Some(1))), None, "변환 방식만 바뀌어도 바뀐 것");
        assert_eq!(ime_fallback(s(0, None, None), s(0, None, None)), None, "입력기 없는 창");
        assert_eq!(ime_fallback(s(5, None, None), s(5, None, None)), None, "읽지 못함");
        assert_eq!(ime_fallback(s(5, Some(0), Some(0)), s(6, Some(0), Some(0))), None, "다른 입력기 창");
        assert_eq!(ime_fallback(s(5, Some(0), None), s(5, Some(0), None)), Some(1), "변환 방식을 못 읽어도 열림이 그대로면");
        assert_eq!(s(0, None, None).to_string(), "입력기창 없음");
    }

    #[test]
    fn unknown_integrity_is_not_treated_as_higher() {
        assert!(!is_higher(None, 0x2000));
        assert!(!is_higher(None, 0x3000));
        assert!(is_higher(Some(0x3000), 0x2000));
        assert!(!is_higher(Some(0x3000), 0x3000));
        assert!(is_higher(Some(0x4000), 0x3000));
    }

    /// 작업 관리자를 켜 둔 채 `cargo test -- --ignored task_manager_is_higher`로 돌린다.
    #[test]
    #[ignore]
    fn task_manager_is_higher() {
        use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
        assert_eq!(own_integrity(), 0x2000);
        assert!(!running_elevated());
        let tm = unsafe { FindWindowW(windows::core::w!("TaskManagerWindow"), None) }.expect("작업 관리자를 켜 두세요");
        assert!(window_is_higher(tm));
        let shell = unsafe { windows::Win32::UI::WindowsAndMessaging::GetShellWindow() };
        assert!(!window_is_higher(shell));
    }

    #[test]
    fn maps_normalized_position_onto_monitor() {
        let inj = Injector::new(RECT { left: 1920, top: -200, right: 1920 + 2560, bottom: -200 + 1440 }, true);
        assert_eq!(inj.to_pixel(0, 0), (1920, -200));
        assert_eq!(inj.to_pixel(65535, 65535), (1920 + 2559, -200 + 1439));
        let (cx, cy) = inj.to_pixel(32768, 32768);
        assert!((cx - (1920 + 1280)).abs() <= 1 && (cy - (-200 + 720)).abs() <= 1);
    }

    /// Windows가 절대 좌표를 픽셀로 되돌리는 식(MOUSEEVENTF_VIRTUALDESK): 원점 + (값 * 폭) >> 16.
    fn windows_model(desk: RECT, ax: i32, ay: i32) -> (i32, i32) {
        let vw = (desk.right - desk.left) as i64;
        let vh = (desk.bottom - desk.top) as i64;
        (desk.left + ((ax as i64 * vw) >> 16) as i32, desk.top + ((ay as i64 * vh) >> 16) as i32)
    }

    fn r(l: i32, t: i32, w: i32, h: i32) -> RECT {
        RECT { left: l, top: t, right: l + w, bottom: t + h }
    }

    #[test]
    fn absolute_hits_every_pixel_with_negative_origin() {
        // 주 모니터 3034x1706, 왼쪽 위에 1920x1080(음수 좌표), 오른쪽에 2560x1440.
        let mons = [r(0, 0, 3034, 1706), r(-1920, -300, 1920, 1080), r(3034, 200, 2560, 1440)];
        let desk = crate::capture::layout(&mons).bounds;
        assert_eq!(desk, RECT { left: -1920, top: -300, right: 5594, bottom: 1706 });
        for m in mons {
            for px in [m.left, m.left + 1, (m.left + m.right) / 2, m.right - 2, m.right - 1] {
                for py in [m.top, m.top + 1, (m.top + m.bottom) / 2, m.bottom - 1] {
                    let (ax, ay) = pixel_to_absolute(desk, px, py);
                    assert!((0..=65535).contains(&ax) && (0..=65535).contains(&ay));
                    assert_eq!(windows_model(desk, ax, ay), (px, py), "픽셀 ({px},{py})");
                }
            }
        }
        // 모든 가로 픽셀을 훑어도 어긋나지 않는다.
        for px in desk.left..desk.right {
            let (ax, _) = pixel_to_absolute(desk, px, 0);
            assert_eq!(windows_model(desk, ax, 0).0, px);
        }
    }

    #[test]
    fn all_monitors_rect_spreads_over_union() {
        // 모든 모니터 보기: 받은 좌표는 합친 사각형 전체에 펼쳐진다. 왼쪽 끝은 음수 좌표 모니터의 왼쪽 끝.
        let mons = [r(0, 0, 1920, 1080), r(-2560, -200, 2560, 1440)];
        let union = crate::capture::layout(&mons).bounds;
        let mut inj = Injector::new(r(0, 0, 1920, 1080), true);
        inj.set_rect(union);
        assert_eq!(inj.rect(), union);
        assert_eq!(inj.to_pixel(0, 0), (-2560, -200));
        assert_eq!(inj.to_pixel(65535, 65535), (1919, 1239));
        // 합친 화면 가로 4480 중 2560 지점(주 모니터 왼쪽 끝) 근처.
        let x = (2560u32 * 65535 / 4479) as u16;
        assert_eq!(inj.to_pixel(x, 0).0, 0);
        // 창을 왼쪽 모니터에서 오른쪽 모니터로 끄는 경로: 절대 좌표가 단조롭게 늘고 Windows 식으로 되돌리면 제자리다.
        let mut last = -1;
        for step in 0..=100u32 {
            let nx = (step * 65535 / 100) as u16;
            let (px, py) = normalized_to_pixel(union, nx, 32768);
            let (ax, ay) = normalized_to_absolute(union, union, nx, 32768);
            assert!(ax >= last);
            last = ax;
            assert_eq!(windows_model(union, ax, ay), (px, py));
        }
    }

    #[test]
    fn release_all_clears_held_state() {
        let mut inj = Injector::new(RECT { left: 0, top: 0, right: 100, bottom: 100 }, true);
        inj.apply(InputEvent::Key { vk: 0x10, down: true, ext: false });
        inj.apply(InputEvent::MouseButton { button: 0, down: true });
        assert_eq!((inj.keys.len(), inj.buttons[0]), (1, true));
        inj.release_all();
        assert_eq!((inj.keys.len(), inj.buttons[0]), (0, false));
    }

    /// 실제 커서를 움직여 목표 픽셀에 닿는지 본다. 끝나면 원래 자리로 돌려놓는다.
    /// `cargo test --release -- --ignored real_cursor` 로만 돈다.
    #[test]
    #[ignore = "실제 마우스 커서를 잠깐 움직인다"]
    fn real_cursor_lands_on_target() {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
        use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        // 모든 모니터를 감싸는 사각형으로 시험한다(모니터가 여럿이면 음수 좌표 모니터까지 간다).
        let rects: Vec<RECT> = crate::capture::list_monitors().unwrap().into_iter().map(|m| m.rect).collect();
        let mut inj = Injector::new(crate::capture::layout(&rects).bounds, false);
        let mut saved = POINT::default();
        unsafe { GetCursorPos(&mut saved).unwrap() };
        let mut worst = 0;
        for (x, y) in [(0u16, 0u16), (65535, 65535), (32768, 32768), (10000, 50000)] {
            inj.apply(InputEvent::MouseMove { x, y });
            std::thread::sleep(std::time::Duration::from_millis(20));
            let mut got = POINT::default();
            unsafe { GetCursorPos(&mut got).unwrap() };
            let want = inj.to_pixel(x, y);
            println!("목표 {want:?} -> 실제 ({}, {})", got.x, got.y);
            worst = worst.max((got.x - want.0).abs()).max((got.y - want.1).abs());
        }
        unsafe { SetCursorPos(saved.x, saved.y).unwrap() };
        assert!(worst <= 1, "커서가 목표에서 {worst}픽셀 벗어났다");
    }
}
