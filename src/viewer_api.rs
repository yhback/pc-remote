//! 화면 창(viewer)과 연결 쪽(client)이 주고받는 약속.
//!
//! 창은 그리기, 탭, 메뉴, 단축키, 끌어다 놓기만 맡고, 네트워크 일은 `ViewerHost`를 통해 연결 쪽에 맡긴다.
//! 창 스레드가 루프를 돌 때마다 `ViewerHost::tick`을 부른다(그 안에서 신뢰 통로, 클립보드, 파일 일을 처리한다).

use crate::ctrl::{MonInfo, Target};
use std::path::PathBuf;

/// 창이 연결 쪽에 요청하는 일.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewerCmd {
    /// 보여 줄 모니터를 바꾼다. `auto`는 끌어서 옮기는 도중 자동으로 바꾼 경우(놓으면 되돌린다).
    SelectTarget { target: Target, auto: bool },
    /// 원격 PC 소리 켜기/끄기.
    SetAudio(bool),
    /// 화질과 프레임 수.
    SetQuality { mbps: u16, fps: u8 },
    /// Ctrl+Alt+Del 보내기.
    SendSas,
    /// 이 파일(폴더 포함)들을 원격 PC로 보낸다(끌어다 놓기나 파일 고르기로 고른 것).
    SendFiles(Vec<PathBuf>),
    /// 원격 PC 클립보드에 복사된 파일을 이 PC로 받는다.
    FetchRemoteClipboardFiles,
    /// 원격 PC 화면에 파일 고르기 창을 띄워, 고른 파일을 이 PC로 받는다.
    PickRemoteFiles,
    /// 원격 PC 화면에 폴더 고르기 창을 띄워, 이 PC에서 보낸 파일이 원격 PC에 저장될 폴더를 고른다.
    PickRemoteFolder,
    /// 파일 전송을 멈춘다(`upload`면 보내기, 아니면 받기).
    CancelTransfer { upload: bool },
    /// 클립보드 공유 켜기/끄기.
    SetClipboardSync(bool),
    /// 받은 파일 폴더 열기.
    OpenDownloads,
    /// 원격에서 끌고 있는 창을 이 모니터(MonInfo.index)로 옮겨 놓는다(창이 왼쪽 버튼 뗌을 보내지 않은 상태).
    DropOnMonitor(u8),
}

/// 창이 그릴 때 읽는 현재 상태(연결 쪽이 채운다).
#[derive(Clone, Debug, Default)]
pub struct ViewerState {
    /// 원격 PC의 모니터들. 비어 있으면 아직 모른다(탭에 모니터 하나만 보인다).
    pub monitors: Vec<MonInfo>,
    /// 지금 보고 있는 것.
    pub target: Option<Target>,
    pub audio_on: bool,
    /// 원격 PC가 소리를 보낼 수 있다.
    pub audio_ok: bool,
    pub clipboard_sync: bool,
    pub mbps: u16,
    pub fps: u8,
    /// 통계 한 줄(예: "60fps · 압축 4.1ms · 풀기 1.2ms · 왕복 18ms · 8.3Mbps · NVIDIA H.264").
    pub stats: String,
    /// 진행 중인 파일 전송 안내(없으면 빈 문자열). 예: "보내는 중 a.zip 42%".
    pub transfer: String,
    /// 파일 전송(보내기, 받기) 진행 상황. 끝난 것도 잠깐 남는다.
    pub transfers: Vec<Transfer>,
    /// 끌던 창을 다른 모니터에 놓기(`DropOnMonitor`)를 원격 PC가 할 수 있다.
    pub drop_ok: bool,
    /// 이 PC에서 보낸 파일이 원격 PC에서 저장될 폴더(원격 PC 안의 경로, 비면 원격 PC 바탕화면).
    pub upload_dir: String,
}

/// 파일 전송 하나(한 번에 고른 파일 묶음)의 진행 상황.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transfer {
    /// 이 PC에서 원격 PC로 보낸다(아니면 받는다).
    pub upload: bool,
    /// 지금 오가는 파일 이름.
    pub name: String,
    /// 상대가 받은(받는 쪽이면 저장한) 바이트와 전체 바이트. 전체를 모르면 0.
    pub done: u64,
    pub total: u64,
    pub files_done: usize,
    pub files: usize,
    /// 최근 속도(바이트/초).
    pub rate: f64,
    /// 끝났다. 실패하거나 멈춘 파일 수.
    pub finished: Option<usize>,
    /// 사용자가 멈췄다.
    pub cancelled: bool,
}

/// 창이 연결 쪽에 바라는 것.
pub trait ViewerHost {
    /// 창 루프마다 부른다. 신뢰 통로, 클립보드 감시, 파일 전송을 처리할 기회다. 오래 막히면 안 된다(1ms 이내).
    fn tick(&mut self);
    /// 지금 상태.
    fn state(&self) -> ViewerState;
    /// 사용자가 한 일.
    fn command(&mut self, cmd: ViewerCmd);
    /// 화면에 잠깐 띄울 안내(쌓인 것을 모두 꺼낸다).
    fn take_notices(&mut self) -> Vec<String>;
}

/// 창 쪽 설정(연결할 때 정해서 넘긴다).
#[derive(Clone, Debug, PartialEq)]
pub struct ViewerPrefs {
    /// 위쪽 탭 줄을 보인다.
    pub tabs_visible: bool,
    /// 단축키(다음 모니터, 전체 화면, 메뉴, Ctrl+Alt+Del 보내기 등).
    pub keys: crate::hotkey::Hotkeys,
    /// 통계를 탭 줄에 보인다.
    pub show_stats: bool,
    /// 모니터 탭을 숨긴(얇은) 위쪽 줄에도 통계를 보인다.
    pub stats_always: bool,
    /// 떠 있는 메뉴 버튼 자리(움직일 수 있는 범위 안의 비율 x, y).
    pub float_at: (f32, f32),
    /// 옆 메뉴를 원격 화면 왼쪽에 띄운다(false면 오른쪽).
    pub menu_left: bool,
    /// 지난번 창 자리와 크기(화면 좌표 왼쪽, 위, 너비, 높이). 최대화 전의 크기다. None이면 화면에 맞춰 정한다.
    pub window: Option<(i32, i32, i32, i32)>,
    /// 지난번에 창을 최대화해 두었다.
    pub maximized: bool,
    /// 보낸 파일이 원격 PC에서 저장될 폴더(원격 화면의 메뉴에서 고르면 바뀐다. 기억해 다음 연결에 쓴다).
    pub upload_dir: String,
    /// 화면을 창 크기에 맞출 때 선명하게 조절한다(그래픽카드 기본 조절보다 글자 가장자리가 또렷한 대신 그래픽카드를 더 쓴다).
    pub sharp_scale: bool,
    /// 선명하게 크기 조절의 선명도 단계(0 기본 ~ 3 최대).
    pub sharp_level: u32,
}

impl Default for ViewerPrefs {
    fn default() -> Self {
        ViewerPrefs {
            tabs_visible: true,
            keys: crate::hotkey::Hotkeys::default(),
            show_stats: true,
            stats_always: false,
            float_at: (1.0, 0.42),
            menu_left: false,
            window: None,
            maximized: false,
            upload_dir: String::new(),
            sharp_scale: false,
            sharp_level: 0,
        }
    }
}
