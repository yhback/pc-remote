//! 화면 설정. 실행 파일 옆의 `skylane-ui.json`(서버판은 `skylane-server-ui.json`)에 저장한다(비밀번호나 열쇠는 들어 있지 않다).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThemeChoice {
    /// Windows 설정을 따른다.
    System,
    Light,
    Dark,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeChoice,
    /// 0 작게, 1 보통, 2 크게, 3 아주 크게
    pub text_size: u8,
    /// 목록에 보일 이 PC의 이름. 비어 있으면 컴퓨터 이름.
    pub pc_name: String,
    /// 로그인하면 바로 이 PC를 다른 PC에서 접속할 수 있게 켠다.
    pub share_on_start: bool,
    pub mbps: u32,
    pub fps: u32,
    /// 옛 '화면 크기(원본/절반)' 설정. 이제 쓰지 않고 늘 원본으로 보낸다(옛 설정 파일을 읽으려고 남겨 둠).
    pub scale: usize,
    pub monitor: Option<usize>,
    /// 그래픽카드를 쓰지 않고 CPU로만 압축하고 푼다.
    pub software: bool,
    /// 다른 PC에 연결할 때 보기만 한다.
    pub view_only: bool,
    /// 직접 연결을 건너뛰고 서버 중계로만 연결한다.
    pub force_relay: bool,
    /// 창을 닫으면 끝내지 않고 작업 표시줄 알림 영역에 남는다.
    pub close_to_tray: bool,
    /// 화면이 나타나고 바뀔 때 부드러운 움직임을 쓴다.
    pub animations: bool,
    /// 연결하면 원격 PC 소리를 켠다.
    pub remote_audio: bool,
    /// 두 PC의 클립보드(복사한 글자와 그림)를 함께 쓴다.
    pub clipboard_sync: bool,
    /// 원격 화면 단축키 중 기본값과 다르게 바꾼 것(일 이름 -> "Ctrl+Shift+D", 빈 글자면 단축키 없음).
    pub hotkeys: std::collections::BTreeMap<String, String>,
    /// 원격 화면 위쪽에 모니터 탭 줄을 보인다.
    pub show_tabs: bool,
    /// 원격 화면에 속도 정보를 보인다.
    pub show_stats: bool,
    /// 모니터 탭을 숨겨도 위쪽 줄에 속도 정보를 보인다.
    pub stats_always: bool,
    /// 화면을 창 크기에 맞출 때 선명하게 조절한다(그래픽카드를 더 쓴다).
    pub sharp_scale: bool,
    /// 선명하게 크기 조절의 선명도 단계(0 기본, 1 조금 더, 2 더, 3 최대).
    pub sharp_level: u32,
    /// 원격 화면의 떠 있는 메뉴 버튼 자리(0~1 비율). 끌어서 옮긴 자리를 기억한다.
    pub float_x: f32,
    pub float_y: f32,
    /// 원격 화면의 옆 메뉴를 왼쪽에 띄운다(false면 오른쪽).
    pub menu_left: bool,
    /// 관리자 권한으로 실행한다(원격에서 작업 관리자 같은 관리자 권한 창도 조작할 수 있게).
    pub run_as_admin: bool,
    /// 원격 화면 창의 지난번 자리와 크기(왼쪽, 위, 너비, 높이). 없으면 화면에 맞춘다.
    pub viewer_window: Option<(i32, i32, i32, i32)>,
    /// 원격 화면 창을 최대화해 두었다.
    pub viewer_maximized: bool,
    /// 원격 PC에서 받은 파일을 이 PC의 어느 폴더에 저장할지(전체 경로). 비어 있으면 바탕화면.
    pub download_dir: String,
    /// 이 PC에서 보낸 파일을 원격 PC의 어느 폴더에 저장할지(원격 PC 안의 전체 경로). 비어 있으면 원격 PC 바탕화면.
    pub upload_dir: String,
    /// 마지막으로 쓴 서버 주소(로그인 화면에 미리 채운다).
    pub server: String,
    /// 계정 서버로 쓸 때의 UDP 포트.
    pub server_port: u16,
    /// 새 버전이 나오면 묻지 않고 받아서 바꾼 뒤 다시 켠다(원격 연결 중이면 끝날 때까지 기다린다). 끄면 알림만 띄운다.
    pub auto_update: bool,
    /// 자동 업데이트로 마지막에 받은 버전. 같은 버전을 켤 때마다 되풀이해 받지 않으려고 적어 둔다.
    pub update_done: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: ThemeChoice::System,
            text_size: 1,
            pc_name: String::new(),
            share_on_start: true,
            mbps: 10,
            fps: 60,
            scale: 1,
            monitor: None,
            software: false,
            view_only: false,
            force_relay: false,
            close_to_tray: true,
            animations: true,
            remote_audio: true,
            clipboard_sync: true,
            hotkeys: std::collections::BTreeMap::new(),
            show_tabs: true,
            show_stats: true,
            stats_always: false,
            sharp_scale: false,
            sharp_level: 0,
            float_x: 1.0,
            float_y: 0.42,
            menu_left: false,
            run_as_admin: false,
            viewer_window: None,
            viewer_maximized: false,
            download_dir: String::new(),
            upload_dir: String::new(),
            server: String::new(),
            server_port: crate::account::DEFAULT_SERVER_PORT,
            auto_update: true,
            update_done: String::new(),
        }
    }
}

impl Settings {
    /// 알림 영역으로 바로 숨겨 시작하는가: Windows를 켤 때 자동 실행(`--minimized`)일 때만. 직접 켜면 창이 뜬다.
    pub fn start_hidden(&self, minimized: bool, shooting: bool) -> bool {
        !shooting && minimized
    }

    pub fn path() -> PathBuf {
        crate::account::config_path().with_file_name(if cfg!(server_edition) {
            "skylane-server-ui.json"
        } else {
            "skylane-ui.json"
        })
    }

    pub fn load() -> Settings {
        std::fs::read(Self::path()).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(Self::path(), json);
        }
    }

    /// 목록에 보일 이 PC의 이름.
    pub fn display_name(&self) -> String {
        let n = self.pc_name.trim();
        if n.is_empty() { crate::account::computer_name() } else { n.to_string() }
    }

    pub fn zoom(&self) -> f32 {
        match self.text_size {
            0 => 0.92,
            1 => 1.0,
            2 => 1.15,
            _ => 1.3,
        }
    }

    /// 원격 화면 단축키 모음.
    pub fn hotkeys(&self) -> crate::hotkey::Hotkeys {
        crate::hotkey::Hotkeys::from_map(&self.hotkeys)
    }

    /// 공유를 다시 시작해야 반영되는 값들이 서로 같은가.
    pub fn same_sharing(&self, other: &Settings) -> bool {
        self.pc_name.trim() == other.pc_name.trim()
            && self.mbps == other.mbps
            && self.fps == other.fps
            && self.scale == other.scale
            && self.monitor == other.monitor
            && self.software == other.software
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_autostart_starts_hidden() {
        let settings = Settings::default();
        assert!(!settings.start_hidden(false, false), "직접 켜면 창이 떠야 한다");
        assert!(settings.start_hidden(true, false), "자동 실행(--minimized)은 숨겨서 시작");
        assert!(!settings.start_hidden(true, true));
    }

    #[test]
    fn partial_file_falls_back_to_defaults() {
        let s: Settings = serde_json::from_str(r#"{"theme":"Dark","mbps":20}"#).unwrap();
        assert_eq!((s.theme, s.mbps, s.fps, s.close_to_tray), (ThemeChoice::Dark, 20, 60, true));
        assert!(s.auto_update, "옛 설정 파일에 없던 자동 업데이트는 켜진 것으로 본다");
        assert!(serde_json::from_str::<Settings>("깨진 내용").is_err());
    }

    #[test]
    fn roundtrip_and_sharing_diff() {
        let a = Settings { pc_name: " 거실 ".into(), ..Settings::default() };
        let b: Settings = serde_json::from_slice(&serde_json::to_vec(&a).unwrap()).unwrap();
        assert_eq!(a, b);
        assert_eq!(b.display_name(), " 거실 ".trim());
        // 보기 설정은 공유를 다시 시작할 필요가 없고, 화질은 필요하다.
        assert!(a.same_sharing(&Settings { theme: ThemeChoice::Light, text_size: 3, ..a.clone() }));
        assert!(!a.same_sharing(&Settings { mbps: 40, ..a.clone() }));
        assert!(a.same_sharing(&Settings { pc_name: "거실".into(), ..a.clone() }));
    }
}
