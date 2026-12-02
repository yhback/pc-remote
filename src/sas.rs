#![allow(dead_code)]
//! Ctrl+Alt+Del(보안 화면) 요청 처리(호스트 쪽).
//!
//! 진짜 보안 화면은 Windows 서비스(LocalSystem)로 실행 중이고 그룹 정책(SoftwareSASGeneration)이 허용할 때만
//! sas.dll의 SendSAS로 열 수 있다. 그렇지 않으면 관리자 권한으로 실행 중일 때만 대신 작업 관리자를 연다
//! (Ctrl+Shift+Esc). 일반 권한일 때 작업 관리자(관리자 권한 창)를 열면 그 창이 맨 앞에 오는 순간
//! 이 프로그램이 넣는 입력이 모두 막혀 원격 조작이 멈추므로 열지 않는다.

use anyhow::Result;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, IsWellKnownSid, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_ESCAPE,
    VK_LCONTROL, VK_LSHIFT,
};
use windows::core::{s, w};

#[derive(Debug, PartialEq)]
pub enum SasResult {
    /// 보안 화면을 열었다.
    Secure,
    /// 보안 화면 대신 작업 관리자를 열었다.
    TaskManager,
    /// 일반 권한이라 아무것도 하지 않았다.
    Unavailable,
}

impl SasResult {
    /// 클라이언트에 보여 줄 안내.
    pub fn notice(&self) -> &'static str {
        match self {
            SasResult::Secure => "원격 PC에 Ctrl+Alt+Del을 보냈어요",
            SasResult::TaskManager => {
                "원격 PC는 보안 화면(Ctrl+Alt+Del)을 열 수 없어서, 대신 작업 관리자를 열었어요"
            }
            SasResult::Unavailable => {
                "원격 PC의 Skylane이 일반 권한으로 실행 중이라 Ctrl+Alt+Del을 보낼 수 없어요. 원격 PC 설정에서 '관리자 권한으로 실행'을 켜면 대신 작업 관리자를 열어 조작할 수 있어요"
            }
        }
    }
}

/// 보안 화면을 열 수 있는 조건인가: LocalSystem으로 실행 중이고 정책이 서비스를 허용(1 또는 3).
fn can_send_secure() -> bool {
    is_local_system() && matches!(sas_policy(), 1 | 3)
}

fn sas_policy() -> u32 {
    let mut v = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System"),
            w!("SoftwareSASGeneration"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    if r.is_ok() { v } else { 0 }
}

fn is_local_system() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut buf = [0u64; 64];
        let mut len = 0u32;
        let ok = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), 512, &mut len).is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return false;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool()
    }
}

fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: crate::input::INJECT_TAG,
            },
        },
    }
}

/// `dry`면 실제로 누르지 않는다(시험용).
pub fn send_sas(dry: bool) -> Result<SasResult> {
    if can_send_secure() {
        unsafe {
            if let Ok(lib) = LoadLibraryW(w!("sas.dll")) {
                if let Some(f) = GetProcAddress(lib, s!("SendSAS")) {
                    if !dry {
                        let send: extern "system" fn(i32) = std::mem::transmute(f);
                        send(0);
                    }
                    return Ok(SasResult::Secure);
                }
            }
        }
    }
    if !crate::input::running_elevated() {
        return Ok(SasResult::Unavailable);
    }
    if !dry {
        let seq = [
            key(VK_LCONTROL, false),
            key(VK_LSHIFT, false),
            key(VK_ESCAPE, false),
            key(VK_ESCAPE, true),
            key(VK_LSHIFT, true),
            key(VK_LCONTROL, true),
        ];
        unsafe { SendInput(&seq, std::mem::size_of::<INPUT>() as i32) };
    }
    Ok(SasResult::TaskManager)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_process_does_not_open_task_manager() {
        // 일반 사용자 권한이면 보안 화면도 작업 관리자도 열지 않는다. 관리자 권한(GitHub Actions의 빌드 PC가 그렇다)이면
        // 작업 관리자를 연다. 어느 쪽이든 dry라 실제로 누르지는 않는다.
        assert!(!is_local_system());
        let want = if crate::input::running_elevated() { SasResult::TaskManager } else { SasResult::Unavailable };
        assert_eq!(send_sas(true).unwrap(), want);
        assert!(SasResult::Unavailable.notice().contains("일반 권한"));
    }
}
