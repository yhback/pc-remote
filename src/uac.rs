//! Windows 권한 확인(UAC) 창과 보안 데스크톱.
//!
//! UAC 창은 기본으로 '보안 데스크톱'에 뜬다. 보안 데스크톱은 Windows(SYSTEM)만 볼 수 있는 따로 떨어진 화면이라,
//! 이 프로그램은 일반 권한이든 관리자 권한이든 그 화면을 잡지 못한다. 그래서 원격에서 보면 UAC 창이 뜨는 순간
//! 화면이 멈춘다(잠금 화면, Ctrl+Alt+Del 화면도 같다).
//!
//! `PromptOnSecureDesktop`(HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System)을 0으로 하면 UAC 창이
//! 보통 화면에 떠서 원격에서도 보이고, Skylane이 관리자 권한으로 실행 중이면 누를 수도 있다.
//!
//! 권한 확인 자체는 그대로다: 누군가 '예'를 눌러야 관리자 권한이 생긴다. 이 설정은 창이 뜨는 자리만 바꾼다.
//! 대신 보통 화면에 뜨면 이 PC의 다른 프로그램도 그 창을 볼 수 있어 보안 데스크톱보다 덜 안전하다.
//! UAC를 끄는 값(EnableLUA)이나 묻지 않고 올리는 값(ConsentPromptBehaviorAdmin)은 건드리지 않는다.

use anyhow::{Result, bail};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, REG_DWORD, RRF_RT_REG_DWORD, RegGetValueW, RegSetKeyValueW};
use windows::core::{PCWSTR, w};

const POLICY_KEY: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System");
const SECURE_DESKTOP: PCWSTR = w!("PromptOnSecureDesktop");

/// UAC 창을 보안 데스크톱에 띄우는가(Windows 기본값). 값이 없거나 읽지 못하면 기본값(true)으로 본다.
pub fn prompts_on_secure_desktop() -> bool {
    read_dword(SECURE_DESKTOP).is_none_or(|v| v != 0)
}

/// UAC 창을 보안 데스크톱에 띄울지 정한다. 이 PC 전체의 Windows 설정이라 관리자 권한이 있어야 한다.
pub fn set_prompts_on_secure_desktop(on: bool) -> Result<()> {
    let v = on as u32;
    let err = unsafe {
        RegSetKeyValueW(HKEY_LOCAL_MACHINE, POLICY_KEY, SECURE_DESKTOP, REG_DWORD.0, Some((&v as *const u32).cast()), 4)
    };
    match err.0 {
        0 => Ok(()),
        // ERROR_ACCESS_DENIED
        5 => bail!("이 설정을 바꾸려면 Skylane을 관리자 권한으로 실행해야 해요"),
        code => bail!("Windows 설정을 바꾸지 못했어요(오류 {code})"),
    }
}

fn read_dword(name: PCWSTR) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            POLICY_KEY,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    r.is_ok().then_some(v)
}

// 입력 데스크톱 이름 읽기(Cargo.toml에 기능을 더하지 않으려고 직접 선언한다).
#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> isize;
    fn GetUserObjectInformationW(obj: isize, index: i32, info: *mut core::ffi::c_void, len: u32, needed: *mut u32) -> i32;
    fn CloseDesktop(desk: isize) -> i32;
}

const UOI_NAME: i32 = 2;
const DESKTOP_READOBJECTS: u32 = 0x0001;

/// 보통 화면의 데스크톱 이름인가.
fn is_default_desktop(name: &str) -> bool {
    name.eq_ignore_ascii_case("Default")
}

/// 지금 키보드와 화면을 받는 데스크톱이 보통 화면이 아닌가: UAC 보안 데스크톱, 잠금 화면, Ctrl+Alt+Del 화면.
/// 이때는 화면을 잡지 못한다. 그 데스크톱은 SYSTEM만 열 수 있어서, 여는 것이 실패하는 것으로도 안다.
pub fn other_desktop_active() -> bool {
    unsafe {
        let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desk == 0 {
            return true;
        }
        let mut buf = [0u16; 64];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(desk, UOI_NAME, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32, &mut needed) != 0;
        CloseDesktop(desk);
        if !ok {
            return false;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        !is_default_desktop(&String::from_utf16_lossy(&buf[..len]))
    }
}

/// 원격 화면이 멈춘 까닭을 보는 쪽에 알리는 안내.
pub fn blocked_notice() -> &'static str {
    if prompts_on_secure_desktop() {
        "원격 PC에 권한 확인(UAC) 창이나 잠금 화면이 떠 있어 화면을 가져올 수 없어요. 그 창이 닫히면 다시 보여요. \
         UAC 창을 원격에서 보고 누르려면 원격 PC의 Skylane 설정 '일반'에서 '권한 확인(UAC) 창을 원격에서 보이기'를 켜 주세요"
    } else {
        "원격 PC가 잠금 화면이나 보안 화면(Ctrl+Alt+Del)이라 화면을 가져올 수 없어요. 그 화면이 닫히면 다시 보여요"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_desktop_name() {
        assert!(is_default_desktop("Default"));
        assert!(is_default_desktop("default"));
        assert!(!is_default_desktop("Winlogon"));
        assert!(!is_default_desktop(""));
    }

    #[test]
    fn reads_without_admin() {
        // 읽기는 관리자 권한 없이 된다(값을 바꾸지는 않는다). GitHub Actions의 빌드 PC는 화면(입력 데스크톱)이 없을 수
        // 있어서 어느 데스크톱인지는 따지지 않고, 부르면 멈추지 않고 답하는지만 본다.
        let _ = prompts_on_secure_desktop();
        let _ = other_desktop_active();
        assert!(!blocked_notice().is_empty());
    }
}
