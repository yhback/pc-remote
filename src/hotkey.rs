//! 원격 화면 단축키: 어떤 일을 어떤 키 조합에 묶을지, 설정 파일에 넣고 빼는 법, 설정 화면에서 키를 눌러 고르는 법.
//!
//! 단축키는 Ctrl, Alt, Windows 키 중 하나를 꼭 포함한다(Shift만이나 글자 키만이면 평소 타자를 가로채기 때문).
//! 원격 창이 열려 있는 동안 설정 화면에서 바꾸면 `publish`로 바로 알려 창이 곧바로 새 키를 쓴다.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// 키 조합 하나: 수식 키(Ctrl, Alt, Shift)와 마지막 키(가상 키 코드).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Windows 키(좌우 어느 쪽이든).
    pub win: bool,
    pub vk: u8,
}

impl Hotkey {
    pub const fn new(ctrl: bool, alt: bool, shift: bool, vk: u8) -> Hotkey {
        Hotkey { ctrl, alt, shift, win: false, vk }
    }

    /// Windows 키를 함께 누르는 조합으로 만든다.
    pub const fn with_win(mut self) -> Hotkey {
        self.win = true;
        self
    }

    /// 눌린 상태가 이 조합과 정확히 같은가(수식 키가 더 눌려 있어도 다른 조합이다).
    pub fn matches(&self, vk: u8, ctrl: bool, alt: bool, shift: bool, win: bool) -> bool {
        self.vk == vk && self.ctrl == ctrl && self.alt == alt && self.shift == shift && self.win == win
    }

    /// 키보드 훅 스레드가 숫자 하나로 비교할 수 있게 접는다(0이 아님: 맨 위 비트가 '있음').
    pub fn pack(&self) -> u32 {
        pack_state(self.vk, self.ctrl, self.alt, self.shift, self.win)
    }

    /// 화면에 보일 이름. 예: "Ctrl+Shift+D", "Win+Alt+D".
    pub fn label(&self) -> String {
        let mut s = String::new();
        for (on, name) in [(self.win, "Win"), (self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift")] {
            if on {
                s.push_str(name);
                s.push('+');
            }
        }
        s.push_str(&vk_name(self.vk));
        s
    }

    /// `label`의 반대. 알 수 없으면 None.
    pub fn parse(text: &str) -> Option<Hotkey> {
        let mut k = Hotkey::new(false, false, false, 0);
        // 앞에서부터 수식 키를 떼어 낸다(마지막 키 이름에 '+'가 들어 있을 수 있다: Num+).
        let mut rest = text.trim();
        loop {
            if let Some(r) = rest.strip_prefix("Win+") {
                k.win = true;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("Ctrl+") {
                k.ctrl = true;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("Alt+") {
                k.alt = true;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("Shift+") {
                k.shift = true;
                rest = r;
            } else {
                break;
            }
        }
        k.vk = (8u8..=254).find(|&v| !is_modifier(v) && vk_name(v) == rest)?;
        Some(k)
    }

    /// 단축키로 쓸 수 있는 조합인가. 안 되면 이유(사용자에게 보일 글).
    /// 한/영, 한자 키가 들어간 조합은 '원격 한/영 전환'에만 쓸 수 있다(`KeyAction::check`).
    pub fn check(&self) -> Result<(), &'static str> {
        if is_modifier(self.vk) || matches!(self.vk, 0x5B | 0x5C | 0x5D) {
            return Err("Ctrl, Alt, Shift, Windows 키만으로는 정할 수 없어요");
        }
        if matches!(self.vk, 0x15 | 0x19) {
            return Err("한/영, 한자 키가 들어간 조합은 '원격 PC 한/영 전환'에만 쓸 수 있어요");
        }
        if !(self.ctrl || self.alt || self.win) {
            return Err("Ctrl, Alt, Windows 키 중 하나를 함께 눌러 주세요(글자만 누르면 평소 타자와 겹쳐요)");
        }
        let plain = !self.ctrl && !self.shift && !self.win;
        if self.alt && plain && self.vk == 0x73 {
            return Err("Alt+F4는 원격 화면 창을 닫는 키라서 쓸 수 없어요");
        }
        if self.alt && plain && self.vk == 0x09 {
            return Err("Alt+Tab은 전체 화면에서 이미 원격 PC로 가는 키라서 쓸 수 없어요(Alt+Shift+Tab처럼 다른 조합을 쓰세요)");
        }
        if self.win && self.vk == 0x4C {
            return Err("Windows+L은 Windows가 먼저 가져가서 쓸 수 없어요");
        }
        if self.vk == 0x1B {
            return Err("Esc가 들어간 조합은 Windows가 먼저 가져가요");
        }
        if self.ctrl && self.alt && !self.shift && self.vk == 0x2E {
            return Err("Ctrl+Alt+Del은 Windows가 먼저 가져가요");
        }
        if self.ctrl && self.alt && self.shift && matches!(self.vk, 0x30..=0x39 | 0x60..=0x69) {
            return Err("Ctrl+Alt+Shift+숫자는 모니터 번호 고르기에 쓰고 있어요");
        }
        Ok(())
    }
}

/// 단축키로 부를 수 있는 일들.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    /// 다음 모니터로 전환(맨 끝에서 처음으로 돈다).
    NextMonitor,
    PrevMonitor,
    Fullscreen,
    Menu,
    ToggleTabs,
    Sound,
    /// 원격 PC에 Ctrl+Alt+Del을 보낸다.
    Sas,
    /// 원격 PC에 Win+D(바탕화면 보기)를 보낸다. 이 PC의 바탕화면은 건드리지 않는다.
    RemoteDesktop,
    /// 원격 PC에 Alt+Tab(창 전환)을 보낸다. 누른 채 다시 누르면 다음 창으로 넘어간다.
    RemoteTab,
    /// 원격 PC에 Win+Shift+S(화면 캡처)를 보낸다.
    RemoteCapture,
    /// 원격 PC의 한/영을 바꾼다(원격에는 한/영 키만 간다). 기본은 한/영 키 하나: 원격 화면이 앞이면 한/영 키를
    /// 이 PC가 쓰지 않고 그대로 원격으로 보낸다(다른 원격 프로그램과 같다). Ctrl+한/영 같은 조합으로 정하면 그 조합만
    /// 원격으로 가고 한/영 키 혼자는 이 PC가 쓴다. 없으면 한/영은 늘 이 PC가 쓴다.
    RemoteIme,
}

/// '원격 한/영 전환'을 한/영 키 하나로 정했을 때(기본)의 접힌 값.
pub fn ime_alone_pack() -> u32 {
    pack_state(0x15, false, false, false, false)
}

impl KeyAction {
    pub const ALL: [KeyAction; 11] = [
        KeyAction::NextMonitor,
        KeyAction::PrevMonitor,
        KeyAction::Fullscreen,
        KeyAction::Menu,
        KeyAction::ToggleTabs,
        KeyAction::Sound,
        KeyAction::Sas,
        KeyAction::RemoteDesktop,
        KeyAction::RemoteTab,
        KeyAction::RemoteCapture,
        KeyAction::RemoteIme,
    ];

    fn index(self) -> usize {
        Self::ALL.iter().position(|a| *a == self).unwrap_or(0)
    }

    /// 설정 파일에 쓰는 이름(바꾸면 저장해 둔 단축키가 사라진다).
    pub fn id(self) -> &'static str {
        match self {
            KeyAction::NextMonitor => "next_monitor",
            KeyAction::PrevMonitor => "prev_monitor",
            KeyAction::Fullscreen => "fullscreen",
            KeyAction::Menu => "menu",
            KeyAction::ToggleTabs => "tabs",
            KeyAction::Sound => "sound",
            KeyAction::Sas => "sas",
            KeyAction::RemoteDesktop => "remote_desktop",
            KeyAction::RemoteTab => "remote_tab",
            KeyAction::RemoteCapture => "remote_capture",
            KeyAction::RemoteIme => "remote_ime",
        }
    }

    /// 이 일에 `k`를 쓸 수 있는가. '원격 한/영 전환'은 한/영 키가 들어간 조합이면 수식 키 없이도 된다(기본이 한/영 키 하나다).
    pub fn check(self, k: Hotkey) -> Result<(), &'static str> {
        if self == KeyAction::RemoteIme && k.vk == 0x15 {
            return Ok(());
        }
        k.check()
    }

    pub fn title(self) -> &'static str {
        match self {
            KeyAction::NextMonitor => "다음 모니터로 전환",
            KeyAction::PrevMonitor => "이전 모니터로 전환",
            KeyAction::Fullscreen => "전체 화면 켜고 끄기",
            KeyAction::Menu => "메뉴 열기",
            KeyAction::ToggleTabs => "모니터 탭 보이기/숨기기",
            KeyAction::Sound => "원격 PC 소리 켜고 끄기",
            KeyAction::Sas => "Ctrl+Alt+Del 보내기",
            KeyAction::RemoteDesktop => "원격 PC 바탕화면 보기 (Win+D)",
            KeyAction::RemoteTab => "원격 PC 창 전환 (Alt+Tab)",
            KeyAction::RemoteCapture => "원격 PC 화면 캡처 (Win+Shift+S)",
            KeyAction::RemoteIme => "원격 PC 한/영 전환",
        }
    }

    pub fn desc(self) -> &'static str {
        match self {
            KeyAction::NextMonitor => "원격 PC의 모니터를 1번, 2번, … 순서로 하나씩 넘겨요(전체 보기는 건너뛰어요)",
            KeyAction::PrevMonitor => "반대 순서로 넘겨요",
            KeyAction::Fullscreen => "원격 화면 창을 전체 화면으로 키우거나 되돌려요",
            KeyAction::Menu => "원격 화면 오른쪽 옆 메뉴를 열어요",
            KeyAction::ToggleTabs => "위쪽 모니터 탭 줄을 보이거나 숨겨요(전체 화면에서는 계속 내려 두기)",
            KeyAction::Sound => "원격 PC에서 나는 소리를 켜거나 꺼요",
            KeyAction::Sas => "진짜 Ctrl+Alt+Del은 이 PC가 먼저 가져가서, 대신 이 키로 원격 PC에 보내요",
            KeyAction::RemoteDesktop => "원격 화면이 전체 화면일 때, 이 키를 누르면 원격 PC에 Win+D를 보내요(이 PC의 바탕화면은 그대로예요)",
            KeyAction::RemoteTab => "원격 화면이 전체 화면일 때, Alt를 누른 채 이 조합의 마지막 키를 누르면 원격 PC에서 창을 전환해요. 계속 누르면 다음 창으로 넘어가요",
            KeyAction::RemoteCapture => "원격 화면이 전체 화면일 때, 이 키를 누르면 원격 PC에 Win+Shift+S를 보내 원격 PC의 캡처 도구를 열어요(이 PC의 캡처 도구는 열리지 않아요)",
            KeyAction::RemoteIme => "원격 화면이 앞에 있을 때 이 키를 누르면 원격 PC의 한/영이 바뀌어요(이 PC의 한/영은 그대로예요). 기본은 한/영 키예요. 칸을 누르고 Ctrl+한/영 같은 조합으로 정하면 그 조합만 원격 PC를 바꾸고, 한/영 키만 누르면 이 PC의 한/영이 바뀌어요",
        }
    }

    pub fn default_key(self) -> Option<Hotkey> {
        Some(match self {
            KeyAction::NextMonitor => Hotkey::new(true, false, true, 0x44),
            KeyAction::PrevMonitor => Hotkey::new(true, true, true, 0x25),
            KeyAction::Fullscreen => Hotkey::new(true, false, true, 0x46),
            KeyAction::Menu => Hotkey::new(true, true, true, 0x4D),
            KeyAction::ToggleTabs => Hotkey::new(true, true, true, 0x54),
            KeyAction::Sound => Hotkey::new(true, true, true, 0x53),
            KeyAction::Sas => Hotkey::new(true, true, false, 0x23),
            KeyAction::RemoteDesktop => Hotkey::new(false, true, false, 0x44).with_win(),
            KeyAction::RemoteTab => Hotkey::new(false, true, true, 0x09),
            KeyAction::RemoteCapture => Hotkey::new(false, true, false, 0x53).with_win(),
            KeyAction::RemoteIme => Hotkey::new(false, false, false, 0x15),
        })
    }
}

/// 일마다 정한 단축키 모음. None이면 그 일은 단축키가 없다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hotkeys {
    keys: [Option<Hotkey>; KeyAction::ALL.len()],
}

impl Default for Hotkeys {
    fn default() -> Self {
        let mut keys = [None; KeyAction::ALL.len()];
        for a in KeyAction::ALL {
            keys[a.index()] = a.default_key();
        }
        Hotkeys { keys }
    }
}

impl Hotkeys {
    pub fn get(&self, a: KeyAction) -> Option<Hotkey> {
        self.keys[a.index()]
    }

    pub fn set(&mut self, a: KeyAction, k: Option<Hotkey>) {
        self.keys[a.index()] = k;
    }

    pub fn reset(&mut self, a: KeyAction) {
        self.keys[a.index()] = a.default_key();
    }

    /// 화면에 보일 이름. 단축키가 없으면 빈 문자열.
    pub fn label(&self, a: KeyAction) -> String {
        self.get(a).map(|k| k.label()).unwrap_or_default()
    }

    /// 눌린 키 조합에 묶인 일.
    pub fn find(&self, vk: u8, ctrl: bool, alt: bool, shift: bool, win: bool) -> Option<KeyAction> {
        KeyAction::ALL.into_iter().find(|a| self.get(*a).is_some_and(|k| k.matches(vk, ctrl, alt, shift, win)))
    }

    /// `k`를 이미 쓰고 있는 다른 일(`except`는 빼고 본다).
    pub fn owner_of(&self, k: Hotkey, except: KeyAction) -> Option<KeyAction> {
        KeyAction::ALL.into_iter().find(|a| *a != except && self.get(*a) == Some(k))
    }

    /// 설정 파일 값에서 만든다. 없는 일은 기본값, 빈 글자는 '없음', 읽지 못하는 글자는 기본값.
    pub fn from_map(m: &BTreeMap<String, String>) -> Hotkeys {
        let mut h = Hotkeys::default();
        for a in KeyAction::ALL {
            if let Some(text) = m.get(a.id()) {
                let text = text.trim();
                if text.is_empty() {
                    h.set(a, None);
                } else if let Some(k) = Hotkey::parse(text).filter(|k| a.check(*k).is_ok()) {
                    h.set(a, Some(k));
                }
            }
        }
        // 손으로 고쳐 같은 키를 두 곳에 쓴 경우: 앞의 일만 남기고 뒤의 일은 기본값(또는 없음)으로.
        for a in KeyAction::ALL {
            if let Some(k) = h.get(a)
                && let Some(first) = KeyAction::ALL.into_iter().find(|b| h.get(*b) == Some(k))
                && first != a
            {
                h.set(a, None);
            }
        }
        h
    }

    /// 설정 파일에 넣을 값. 기본값과 다른 것만 담는다(나중에 기본값이 바뀌어도 건드리지 않은 일은 따라간다).
    pub fn to_map(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        for a in KeyAction::ALL {
            if self.get(a) != a.default_key() {
                m.insert(a.id().to_string(), self.label(a));
            }
        }
        m
    }
}

/// 키 상태를 숫자 하나로 접는다(키보드 훅 스레드가 락 없이 비교하려고). 0이 아니다.
pub fn pack_state(vk: u8, ctrl: bool, alt: bool, shift: bool, win: bool) -> u32 {
    vk as u32 | (ctrl as u32) << 8 | (alt as u32) << 9 | (shift as u32) << 10 | (win as u32) << 11 | 1 << 12
}

/// 가상 키 이름(화면 표시와 설정 파일 공용).
pub fn vk_name(vk: u8) -> String {
    match vk {
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x13 => "Pause".into(),
        0x1B => "Esc".into(),
        0x20 => "Space".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x30..=0x39 | 0x41..=0x5A => char::from(vk).to_string(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x6A => "Num*".into(),
        0x6B => "Num+".into(),
        0x6D => "Num-".into(),
        0x6E => "Num.".into(),
        0x6F => "Num/".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        0x15 => "한/영".into(),
        0x19 => "한자".into(),
        _ => format!("키 0x{vk:02X}"),
    }
}

/// Ctrl, Alt, Shift(좌우 구분 포함).
fn is_modifier(vk: u8) -> bool {
    matches!(vk, 0x10..=0x12 | 0xA0..=0xA5)
}

// ---------- 열려 있는 원격 창에 바로 알리기 ----------

static LIVE: Mutex<Option<Hotkeys>> = Mutex::new(None);
static LIVE_VERSION: AtomicU64 = AtomicU64::new(0);

/// 설정에서 바뀐 단축키를 열려 있는 원격 창에 알린다.
pub fn publish(h: &Hotkeys) {
    if let Ok(mut g) = LIVE.lock() {
        *g = Some(h.clone());
        LIVE_VERSION.fetch_add(1, Ordering::SeqCst);
    }
}

/// 알린 횟수(창이 이 값이 바뀌었는지만 가볍게 본다).
pub fn live_version() -> u64 {
    LIVE_VERSION.load(Ordering::SeqCst)
}

/// 가장 최근에 알린 단축키(없으면 None).
pub fn live() -> Option<Hotkeys> {
    LIVE.lock().ok().and_then(|g| g.clone())
}

// ---------- 설정 화면에서 키를 눌러 고르기 ----------

/// 키 누름을 기다린 결과.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressed {
    /// Esc만 눌렀다: 그만둔다.
    Cancel,
    /// Backspace만 눌렀다: 이 일의 단축키를 없앤다.
    Clear,
    Key(Hotkey),
}

/// 설정 화면이 키 조합을 기다리는 동안 쓴다. 이 프로그램 창이 앞에 있을 때 눌린 키를 읽는다.
/// 기다리는 동안에는 작은 키보드 훅이 Windows 키, Alt+Tab, Ctrl/Alt+Esc를 이 PC가 쓰지 않게 막고 대신 기록한다
/// (안 그러면 Win+D를 고르는 순간 이 PC의 바탕화면이 나타나고, Alt+Shift+Tab을 고르는 순간 이 PC의 창 전환이 열린다).
pub struct Capture {
    /// 시작할 때 이미 눌려 있던 키(뗄 때까지 무시한다).
    held: [bool; 256],
    _hook: Option<CaptureHook>,
}

impl Capture {
    pub fn begin() -> Capture {
        let mut held = [false; 256];
        for vk in 8u8..=254 {
            held[vk as usize] = key_is_down(vk);
        }
        let hook = CaptureHook::start();
        Capture { held, _hook: hook }
    }

    /// 새로 눌린 키가 있으면 돌려준다. 자주(수십 ms마다) 부른다.
    pub fn poll(&mut self) -> Option<Pressed> {
        let (ctrl, alt, shift) = (key_is_down(0x11), key_is_down(0x12), key_is_down(0x10));
        let win = CAP_WIN.iter().any(|w| w.load(Ordering::SeqCst)) || key_is_down(0x5B) || key_is_down(0x5C);
        // 훅이 막아서 기록해 둔 키(Alt+Tab, Ctrl/Alt+Esc)는 GetAsyncKeyState로 보이지 않는다.
        let swallowed = CAP_EVENT.swap(0, Ordering::SeqCst);
        if swallowed != 0 {
            let vk = (swallowed & 0xFF) as u8;
            return Some(Pressed::Key(Hotkey { ctrl: swallowed & 1 << 8 != 0, alt: swallowed & 1 << 9 != 0, shift: swallowed & 1 << 10 != 0, win: swallowed & 1 << 11 != 0, vk }));
        }
        for vk in 8u8..=254 {
            if is_modifier(vk) || matches!(vk, 0x5B | 0x5C | 0x5D | 0xE5) {
                continue;
            }
            if !key_is_down(vk) {
                self.held[vk as usize] = false;
                continue;
            }
            if std::mem::replace(&mut self.held[vk as usize], true) {
                continue;
            }
            let bare = !(ctrl || alt || shift || win);
            return Some(match vk {
                0x1B if bare => Pressed::Cancel,
                0x08 if bare => Pressed::Clear,
                _ => Pressed::Key(Hotkey { ctrl, alt, shift, win, vk }),
            });
        }
        None
    }
}

fn key_is_down(vk: u8) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
}

// ---------- 키 기다리는 동안의 작은 키보드 훅 ----------

/// 이 PC가 쓰지 못하게 막은 Windows 키(왼쪽, 오른쪽)가 눌려 있다.
static CAP_WIN: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
/// 막은 Alt+Tab, Ctrl/Alt+Esc(`pack_state` 모양, 0이면 없음).
static CAP_EVENT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

struct CaptureHook {
    thread_id: u32,
    join: Option<std::thread::JoinHandle<()>>,
}

impl CaptureHook {
    fn start() -> Option<CaptureHook> {
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_USER,
        };
        CAP_WIN.iter().for_each(|w| w.store(false, Ordering::SeqCst));
        CAP_EVENT.store(0, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel::<Option<u32>>();
        let join = std::thread::Builder::new()
            .name("skylane-capture-hook".into())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(None).ok().map(|h| HINSTANCE(h.0));
                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(capture_hook), hinst, 0).ok();
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
                let _ = tx.send(hook.is_some().then(|| GetCurrentThreadId()));
                if let Some(h) = hook {
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
                    let _ = UnhookWindowsHookEx(h);
                }
            })
            .ok()?;
        let thread_id = rx.recv_timeout(std::time::Duration::from_secs(2)).ok().flatten()?;
        Some(CaptureHook { thread_id, join: Some(join) })
    }
}

impl Drop for CaptureHook {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        CAP_WIN.iter().for_each(|w| w.store(false, Ordering::SeqCst));
    }
}

unsafe extern "system" fn capture_hook(
    code: i32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetWindowThreadProcessId, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_INJECTED,
        WM_KEYDOWN, WM_SYSKEYDOWN,
    };
    unsafe {
        if code == HC_ACTION as i32 {
            let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
            let vk = k.vkCode as u8;
            let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let mut pid = 0u32;
            GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
            let ours = pid == GetCurrentProcessId() && k.flags.0 & LLKHF_INJECTED.0 == 0;
            if ours {
                let alt = k.flags.0 & LLKHF_ALTDOWN.0 != 0;
                match vk {
                    0x5B | 0x5C => {
                        let i = (vk == 0x5C) as usize;
                        if down {
                            CAP_WIN[i].store(true, Ordering::SeqCst);
                            return LRESULT(1);
                        } else if CAP_WIN[i].swap(false, Ordering::SeqCst) {
                            return LRESULT(1);
                        }
                    }
                    0x09 | 0x1B if down && (alt || (vk == 0x1B && key_is_down(0x11))) => {
                        let win = CAP_WIN.iter().any(|w| w.load(Ordering::SeqCst));
                        CAP_EVENT.store(pack_state(vk, key_is_down(0x11), alt, key_is_down(0x10), win), Ordering::SeqCst);
                        return LRESULT(1);
                    }
                    _ => {}
                }
            } else if !ours && !down {
                // 다른 창으로 넘어간 뒤 뗀 Windows 키는 상태만 지우고 그대로 둔다.
                if matches!(vk, 0x5B | 0x5C) {
                    CAP_WIN[(vk == 0x5C) as usize].store(false, Ordering::SeqCst);
                }
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_have_no_conflicts_and_are_valid() {
        let h = Hotkeys::default();
        for a in KeyAction::ALL {
            let k = h.get(a).expect("기본값이 있다");
            assert!(a.check(k).is_ok(), "{a:?} {}", k.label());
            assert_eq!(h.owner_of(k, a), None, "{a:?} 가 다른 일과 겹침");
        }
        assert_eq!(h.label(KeyAction::NextMonitor), "Ctrl+Shift+D");
        assert_eq!(h.label(KeyAction::Fullscreen), "Ctrl+Shift+F");
        assert_eq!(h.label(KeyAction::Sas), "Ctrl+Alt+End");
        assert_eq!(h.label(KeyAction::RemoteDesktop), "Win+Alt+D");
        assert_eq!(h.label(KeyAction::RemoteTab), "Alt+Shift+Tab");
        assert_eq!(h.label(KeyAction::RemoteCapture), "Win+Alt+S");
        assert_eq!(h.label(KeyAction::RemoteIme), "한/영");
        assert!(h.to_map().is_empty(), "기본값은 파일에 적지 않는다");
    }

    /// 원격 한/영 전환: 기본은 한/영 키 하나, Ctrl+한/영 같은 조합과 없음도 저장하고 다시 읽힌다.
    /// 한/영이 든 조합은 다른 일에는 못 쓴다. 이 항목이 없던 옛 설정 파일은 기본값(한/영 키 하나)이 된다.
    #[test]
    fn remote_ime_key_rules_and_file_compat() {
        let ctrl_ime = Hotkey::new(true, false, false, 0x15);
        let alone = Hotkey::new(false, false, false, 0x15);
        assert_eq!(Hotkeys::default().get(KeyAction::RemoteIme), Some(alone));
        assert_eq!(Hotkey::parse("Ctrl+한/영"), Some(ctrl_ime));
        assert_eq!(Hotkey::parse("한/영"), Some(alone));
        assert_eq!(alone.pack(), ime_alone_pack());
        assert!(KeyAction::RemoteIme.check(alone).is_ok(), "한/영 하나도 된다(기본)");
        assert!(KeyAction::RemoteIme.check(Hotkey::new(false, false, true, 0x15)).is_ok(), "Shift+한/영");
        assert!(KeyAction::RemoteIme.check(Hotkey::new(true, false, true, 0x20)).is_ok(), "다른 조합도 된다");
        assert!(KeyAction::RemoteIme.check(Hotkey::new(false, false, false, 0x20)).is_err(), "수식 키 없는 Space는 안 된다");
        assert!(KeyAction::Fullscreen.check(ctrl_ime).is_err(), "한/영 조합은 다른 일에 못 쓴다");
        assert!(KeyAction::Menu.check(Hotkey::new(true, false, false, 0x19)).is_err(), "한자 조합도");
        // 옛 설정 파일(remote_ime 없음, 다른 단축키만 있음).
        let mut old = BTreeMap::new();
        old.insert("fullscreen".to_string(), "Ctrl+Alt+F11".to_string());
        let h = Hotkeys::from_map(&old);
        assert_eq!(h.get(KeyAction::RemoteIme), Some(alone));
        // 한/영 하나를 손수 골라 적어 둔 설정 파일도 그대로 한/영 하나다.
        old.insert("remote_ime".to_string(), "한/영".to_string());
        assert_eq!(Hotkeys::from_map(&old).get(KeyAction::RemoteIme), Some(alone));
        // 조합(Ctrl+한/영), 없음.
        for v in [Some(ctrl_ime), None] {
            let mut h = Hotkeys::default();
            h.set(KeyAction::RemoteIme, v);
            let m = h.to_map();
            assert_eq!(m["remote_ime"], v.map(|k| k.label()).unwrap_or_default());
            assert_eq!(Hotkeys::from_map(&m).get(KeyAction::RemoteIme), v);
        }
        // 손으로 다른 일에 한/영 조합을 적으면 그 일은 기본값으로 돌아가고 원격 한/영은 그대로.
        let mut bad = BTreeMap::new();
        bad.insert("menu".to_string(), "Ctrl+한/영".to_string());
        let h = Hotkeys::from_map(&bad);
        assert_eq!(h, Hotkeys::default());
    }

    #[test]
    fn label_parse_roundtrip_for_every_key() {
        for vk in 8u8..=254 {
            if is_modifier(vk) {
                continue;
            }
            let k = Hotkey::new(true, vk % 2 == 0, vk % 3 == 0, vk);
            assert_eq!(Hotkey::parse(&k.label()), Some(k), "{}", k.label());
        }
        assert_eq!(Hotkey::parse("Ctrl+Shift+D"), Some(Hotkey::new(true, false, true, 0x44)));
        assert_eq!(Hotkey::parse("Win+Alt+D"), Some(Hotkey::new(false, true, false, 0x44).with_win()));
        assert_eq!(Hotkey::parse("Alt+Shift+Tab"), Some(Hotkey::new(false, true, true, 0x09)));
        let w = Hotkey::new(true, false, false, 0x4B).with_win();
        assert_eq!(Hotkey::parse(&w.label()), Some(w));
        assert_eq!(Hotkey::parse("Ctrl+Nope"), None);
        assert_eq!(Hotkey::parse("Super+D"), None);
        assert_eq!(Hotkey::parse(""), None);
    }

    #[test]
    fn find_needs_exact_modifiers() {
        let h = Hotkeys::default();
        assert_eq!(h.find(0x44, true, false, true, false), Some(KeyAction::NextMonitor));
        assert_eq!(h.find(0x44, true, true, true, false), None, "Alt가 더 눌리면 다른 조합");
        assert_eq!(h.find(0x44, true, false, false, false), None);
        assert_eq!(h.find(0x44, true, false, true, true), None, "Win이 더 눌려도 다른 조합");
        assert_eq!(h.find(0x46, true, false, true, false), Some(KeyAction::Fullscreen));
        assert_eq!(h.find(0x23, true, true, false, false), Some(KeyAction::Sas));
        assert_eq!(h.find(0x44, false, true, false, true), Some(KeyAction::RemoteDesktop));
        assert_eq!(h.find(0x09, false, true, true, false), Some(KeyAction::RemoteTab));
        assert_eq!(h.find(0x09, false, true, false, false), None, "그냥 Alt+Tab은 단축키가 아니다");
    }

    #[test]
    fn map_roundtrip_off_and_bad_values() {
        let mut h = Hotkeys::default();
        h.set(KeyAction::Fullscreen, Some(Hotkey::new(true, true, false, 0x7A)));
        h.set(KeyAction::Sound, None);
        let m = h.to_map();
        assert_eq!(m.len(), 2);
        assert_eq!(m["fullscreen"], "Ctrl+Alt+F11");
        assert_eq!(m["sound"], "");
        assert_eq!(Hotkeys::from_map(&m), h);
        // 읽지 못하는 글자, 규칙에 어긋나는 조합은 기본값으로.
        let mut bad = BTreeMap::new();
        bad.insert("fullscreen".to_string(), "엉터리".to_string());
        bad.insert("menu".to_string(), "D".to_string());
        assert_eq!(Hotkeys::from_map(&bad), Hotkeys::default());
        // 같은 키를 두 일에 적었으면 앞의 일만 갖는다.
        let mut dup = BTreeMap::new();
        dup.insert("fullscreen".to_string(), "Ctrl+Shift+D".to_string());
        let h = Hotkeys::from_map(&dup);
        assert_eq!(h.get(KeyAction::NextMonitor), Some(Hotkey::new(true, false, true, 0x44)));
        assert_eq!(h.get(KeyAction::Fullscreen), None);
    }

    #[test]
    fn check_rules() {
        assert!(Hotkey::new(false, false, true, 0x44).check().is_err(), "Shift만은 안 된다");
        assert!(Hotkey::new(false, false, false, 0x7A).check().is_err(), "수식 키 없이는 안 된다");
        assert!(Hotkey::new(false, true, false, 0x73).check().is_err(), "Alt+F4");
        assert!(Hotkey::new(false, true, false, 0x09).check().is_err(), "Alt+Tab");
        assert!(Hotkey::new(false, true, true, 0x09).check().is_ok(), "Alt+Shift+Tab");
        assert!(Hotkey::new(false, false, false, 0x44).with_win().check().is_ok(), "Win+D");
        assert!(Hotkey::new(false, false, false, 0x4C).with_win().check().is_err(), "Win+L");
        assert!(Hotkey::new(false, false, true, 0x44).with_win().check().is_ok(), "Win+Shift+D");
        let p = Hotkey::new(false, true, true, 0x09).pack();
        assert_eq!(p, pack_state(0x09, false, true, true, false));
        assert_ne!(p, pack_state(0x09, false, true, false, false));
        assert_ne!(p, 0);
        assert!(Hotkey::new(true, true, true, 0x31).check().is_err(), "모니터 번호");
        assert!(Hotkey::new(true, false, false, 0x7A).check().is_ok(), "Ctrl+F11");
        assert!(Hotkey::new(false, true, false, 0x7A).check().is_ok(), "Alt+F11");
        assert!(Hotkey::new(true, false, true, 0xA0).check().is_err(), "수식 키 자체");
    }

    /// 키 기다리기를 시작하고 끝내도(훅 설치와 해제) 멈추거나 키를 막은 채로 남지 않는다. 훅을 잠깐 실제로 건다.
    #[test]
    #[ignore = "전역 키보드 훅을 잠깐 설치한다"]
    fn capture_hook_installs_and_releases() {
        for _ in 0..3 {
            let mut c = Capture::begin();
            assert!(c._hook.is_some(), "훅 설치");
            assert_eq!(c.poll(), None);
        }
        assert!(!CAP_WIN.iter().any(|w| w.load(Ordering::SeqCst)));
    }

    #[test]
    fn publish_bumps_version() {
        let before = live_version();
        let mut h = Hotkeys::default();
        h.set(KeyAction::Menu, None);
        publish(&h);
        assert!(live_version() > before);
        assert_eq!(live().unwrap().get(KeyAction::Menu), None);
    }
}
