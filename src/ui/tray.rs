//! 알림 영역(트레이) 아이콘과 메뉴. 창이 숨겨져 있어도 메뉴로 이 PC 공유를 켜고 끄거나 창을 다시 열 수 있다.

use super::core::Core;
use super::sys;
use anyhow::{Context as _, Result};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// 알림 영역으로 바로 숨겨 시작할 때(자동 실행) 하는 뒷정리.
/// 1) 사용자가 창을 열기 전까지 창을 계속 숨긴다. 첫 화면이 그려질 때 창이 보이게 되는데, 부팅 직후처럼 느린 때는
///    그게 한참 뒤라서, 정해진 시간만 숨기면 그 뒤에 창이 떠 버린다. 그래서 시간이 아니라 사용자가 열었는지로 정한다.
/// 2) 로그온 직후에는 작업 표시줄이 아직 없어 알림 영역 아이콘을 못 만들 수 있다. 이때 창을 바로 띄우지 않고
///    만들어질 때까지 다시 해 본다(90초가 지나도 안 되면 그때 창을 띄운다. 숨은 채로는 열 방법이 없다).
pub struct HiddenStart {
    t0: Option<std::time::Instant>,
    logged: bool,
}

impl HiddenStart {
    pub fn new() -> Self {
        Self { t0: None, logged: false }
    }

    /// 매 프레임 부른다. 더 부를 필요가 없으면 false.
    pub fn step<T>(&mut self, tray: &mut Option<T>, make: impl FnOnce() -> Result<T>, ctx: &egui::Context) -> bool {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        const GIVE_UP: Duration = Duration::from_secs(90);
        if sys::USER_SHOWN.load(Ordering::Relaxed) {
            return false;
        }
        let age = self.t0.get_or_insert_with(std::time::Instant::now).elapsed();
        sys::hide_main_window();
        if tray.is_none() {
            match make() {
                Ok(t) => *tray = Some(t),
                Err(e) => {
                    if !self.logged {
                        crate::diag::log(&format!("알림 영역 아이콘을 아직 만들지 못했어요(다시 시도해요): {e:#}"));
                        self.logged = true;
                    }
                    if age >= GIVE_UP {
                        crate::diag::log("알림 영역 아이콘을 끝내 만들지 못해 창을 띄워요");
                        sys::show_main_window();
                        return false;
                    }
                }
            }
        }
        // 처음에는 촘촘히(창이 보였다 사라지는 틈을 줄인다), 그 뒤에는 느슨하게 살핀다.
        ctx.request_repaint_after(Duration::from_millis(if age < Duration::from_secs(10) { 100 } else { 500 }));
        true
    }
}
pub struct Tray {
    _icon: TrayIcon,
    share: CheckMenuItem,
    open: MenuItem,
    last: Option<(bool, bool)>,
}

pub fn create(core: Core, ctx: egui::Context) -> Result<Tray> {
    let open = MenuItem::new("Skylane 열기", true, None);
    let share = CheckMenuItem::new("다른 PC에서 접속 허용", false, false, None);
    let quit = MenuItem::new("끝내기", true, None);
    let menu = Menu::new();
    menu.append_items(&[&open, &PredefinedMenuItem::separator(), &share, &PredefinedMenuItem::separator(), &quit])
        .context("메뉴를 만들지 못했습니다")?;
    let (rgba, size) = sys::app_icon_rgba(32);
    let icon = Icon::from_rgba(rgba, size, size).context("아이콘을 만들지 못했습니다")?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Skylane")
        .with_icon(icon)
        .build()
        .context("알림 영역 아이콘을 만들지 못했습니다")?;

    let (open_id, share_id, quit_id) = (open.id().clone(), share.id().clone(), quit.id().clone());
    let (core2, ctx2) = (core.clone(), ctx.clone());
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        if e.id == open_id {
            sys::show_main_window();
            ctx2.request_repaint();
        } else if e.id == share_id {
            // 메뉴 항목이 스스로 체크 표시를 바꾸므로, 실제 상태는 `sync`가 다시 맞춘다.
            let on = core2.state().host.is_none();
            core2.set_sharing(on);
        } else if e.id == quit_id {
            core2.shutdown();
            std::process::exit(0);
        }
    }));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if matches!(
            e,
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
                | TrayIconEvent::DoubleClick { .. }
        ) {
            sys::show_main_window();
            ctx.request_repaint();
        }
    }));
    Ok(Tray { _icon: tray, share, open, last: None })
}

impl Tray {
    /// 이 PC 공유 상태와 로그인 여부를 메뉴 표시에 맞춘다.
    pub fn sync(&mut self, sharing: bool, logged_in: bool) {
        if self.last == Some((sharing, logged_in)) {
            return;
        }
        self.share.set_checked(sharing);
        self.share.set_enabled(logged_in);
        let _ = &self.open;
        self.last = Some((sharing, logged_in));
    }
}

/// 서버판 알림 영역 아이콘: 열기와 끝내기만 있다.
pub struct ServerTray {
    _icon: TrayIcon,
}

pub fn create_server(core: Core, ctx: egui::Context) -> Result<ServerTray> {
    let open = MenuItem::new("Skylane Server 열기", true, None);
    let quit = MenuItem::new("서버 끝내기", true, None);
    let menu = Menu::new();
    menu.append_items(&[&open, &PredefinedMenuItem::separator(), &quit]).context("메뉴를 만들지 못했습니다")?;
    let (rgba, size) = sys::app_icon_rgba(32);
    let icon = Icon::from_rgba(rgba, size, size).context("아이콘을 만들지 못했습니다")?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Skylane Server")
        .with_icon(icon)
        .build()
        .context("알림 영역 아이콘을 만들지 못했습니다")?;
    let (open_id, quit_id) = (open.id().clone(), quit.id().clone());
    let ctx2 = ctx.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        if e.id == open_id {
            sys::show_main_window();
            ctx2.request_repaint();
        } else if e.id == quit_id {
            core.shutdown();
            std::process::exit(0);
        }
    }));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if matches!(
            e,
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
                | TrayIconEvent::DoubleClick { .. }
        ) {
            sys::show_main_window();
            ctx.request_repaint();
        }
    }));
    Ok(ServerTray { _icon: tray })
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    fn aged(secs: u64) -> HiddenStart {
        HiddenStart { t0: Some(Instant::now() - Duration::from_secs(secs)), logged: false }
    }

    // 전역 깃발(USER_SHOWN)을 쓰므로 한 시험 안에서 차례로 확인한다.
    #[test]
    fn hidden_start_keeps_hiding_until_the_user_opens_the_window() {
        let ctx = egui::Context::default();
        sys::USER_SHOWN.store(false, Ordering::Relaxed);

        // 작업 표시줄이 아직 없으면 계속 다시 해 본다.
        let mut tray: Option<u8> = None;
        assert!(aged(5).step(&mut tray, || Err(anyhow::anyhow!("작업 표시줄 없음")), &ctx));
        assert!(tray.is_none());

        // 아이콘이 만들어져도 사용자가 열기 전까지는 계속 숨긴다(첫 화면이 늦게 그려져도 창이 뜨지 않게).
        assert!(aged(600).step(&mut tray, || Ok(1), &ctx));
        assert_eq!(tray, Some(1));
        assert!(aged(600).step(&mut tray, || Ok(2), &ctx));

        // 90초가 지나도 아이콘이 없으면 창을 띄우고 그만둔다.
        let mut none: Option<u8> = None;
        assert!(!aged(91).step(&mut none, || Err(anyhow::anyhow!("끝내 안 됨")), &ctx));

        // 사용자가 창을 열었으면 그만 숨긴다.
        sys::USER_SHOWN.store(false, Ordering::Relaxed);
        sys::show_main_window();
        assert!(!aged(1).step(&mut tray, || Ok(3), &ctx));
        sys::USER_SHOWN.store(false, Ordering::Relaxed);
    }
}