//! 새 버전 확인과 업데이트.
//!
//! GitHub Actions가 릴리스마다 `latest.json`(버전과 exe 파일마다의 SHA-256)을 함께 올린다(.github/workflows/build.yml).
//! 앱은 켜질 때와 그 뒤 6시간마다 가장 새 릴리스의 `latest.json`을 읽어, 지금보다 높은 버전이면 알린다.
//! 사용자가 업데이트를 누르면 새 exe를 실행 파일 옆에 받아 SHA-256을 맞춰 보고, 지금 실행 파일을 `<이름>-old.exe`로
//! 옮긴 뒤(실행 중인 exe도 이름은 바꿀 수 있다) 새 exe를 그 자리에 두고 다시 켠다. 옛 파일은 다음에 켤 때 지운다.
//!
//! 내려받기는 Windows 10(1803)부터 들어 있는 curl.exe를 쓴다(새 의존성 없이, 프록시와 리디렉션도 처리한다).

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// 릴리스를 올리는 GitHub 저장소.
const REPO: &str = "yhback/pc-remote";

/// 이 판이 받을 릴리스 파일 이름.
pub fn asset_name() -> &'static str {
    if cfg!(server_edition) { "skylane-server.exe" } else { "skylane.exe" }
}

/// 가장 새 릴리스에 대해 알아낸 것.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Latest {
    pub version: String,
    /// 이 판 exe의 SHA-256(16진수 소문자).
    pub sha256: String,
}

/// 화면에 보일 업데이트 상태.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Status {
    /// 확인하지 않았거나 지금이 가장 새 버전이다.
    #[default]
    None,
    /// 새 버전이 있다.
    Available(Latest),
    /// 받는 중이다.
    Installing(String),
    /// 새 exe를 제자리에 두었다. 이 프로그램을 끝내고 새 것을 켜면 된다.
    Ready(PathBuf),
    /// 받거나 바꾸지 못했다(사용자에게 보일 글).
    Failed(String),
}

static STATUS: Mutex<Status> = Mutex::new(Status::None);

pub fn status() -> Status {
    STATUS.lock().map(|s| s.clone()).unwrap_or_default()
}

fn set_status(s: Status) {
    if let Ok(mut g) = STATUS.lock() {
        *g = s;
    }
}

/// '나중에'를 누르면 지금 보이는 알림을 닫는다(다음 확인에서 또 새 버전이면 다시 뜬다).
pub fn dismiss() {
    if let Ok(mut g) = STATUS.lock() {
        if matches!(*g, Status::Available(_) | Status::Failed(_)) {
            *g = Status::None;
        }
    }
}

/// 버전 글자("0.2.21")를 숫자 묶음으로. 읽지 못하는 조각은 0.
fn parts(v: &str) -> Vec<u32> {
    v.trim().trim_start_matches('v').split('.').map(|n| n.trim().parse::<u32>().unwrap_or(0)).collect()
}

/// `a`가 `b`보다 새 버전인가.
pub fn is_newer(a: &str, b: &str) -> bool {
    let (mut x, mut y) = (parts(a), parts(b));
    let n = x.len().max(y.len());
    x.resize(n, 0);
    y.resize(n, 0);
    x > y
}

/// `latest.json`을 읽어 이 판에 맞는 정보를 꺼낸다.
fn parse_latest(json: &[u8], asset: &str) -> Result<Latest> {
    let v: serde_json::Value = serde_json::from_slice(json).context("latest.json 형식이 잘못됐어요")?;
    let version = v["version"].as_str().ok_or_else(|| anyhow!("latest.json에 version이 없어요"))?.to_string();
    let sha256 = v["files"][asset].as_str().ok_or_else(|| anyhow!("latest.json에 {asset}이(가) 없어요"))?.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("latest.json의 {asset} 지문이 잘못됐어요");
    }
    Ok(Latest { version, sha256 })
}

fn curl_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\Windows"));
    let p = root.join("System32").join("curl.exe");
    if p.exists() { p } else { PathBuf::from("curl.exe") }
}

/// curl.exe로 `url`을 받는다. `out`이 있으면 그 파일에 쓰고, 없으면 받은 내용을 돌려준다.
fn curl(url: &str, out: Option<&Path>, max_secs: u32) -> Result<Vec<u8>> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new(curl_path());
    cmd.args(["-fsSL", "--retry", "2", "--connect-timeout", "15", "--max-time", &max_secs.to_string()]);
    if let Some(o) = out {
        cmd.arg("-o").arg(o);
    }
    cmd.arg(url).creation_flags(CREATE_NO_WINDOW);
    let o = cmd.output().map_err(|e| anyhow!("내려받기 도구(curl.exe)를 실행하지 못했어요: {e}"))?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
        bail!("내려받지 못했어요({}){}", o.status.code().unwrap_or(-1), if err.is_empty() { String::new() } else { format!(": {err}") });
    }
    Ok(o.stdout)
}

/// 가장 새 릴리스를 확인한다. 지금보다 새 버전이면 Some.
pub fn check() -> Result<Option<Latest>> {
    let url = format!("https://github.com/{REPO}/releases/latest/download/latest.json");
    let latest = parse_latest(&curl(&url, None, 30)?, asset_name())?;
    Ok(is_newer(&latest.version, env!("CARGO_PKG_VERSION")).then_some(latest))
}

/// 켜질 때 한 번, 그 뒤 6시간마다 확인한다. 상태가 바뀌면 `changed`를 부른다(화면 다시 그리기).
pub fn start_checker(changed: impl Fn() + Send + 'static) {
    let _ = std::thread::Builder::new().name("skylane-update-check".into()).spawn(move || {
        // 시작 직후의 바쁜 때(로그인, 공유 시작)를 피한다.
        std::thread::sleep(Duration::from_secs(10));
        loop {
            match check() {
                Ok(Some(l)) => {
                    let busy = matches!(status(), Status::Installing(_) | Status::Ready(_));
                    if !busy && status() != Status::Available(l.clone()) {
                        crate::diag::log(&format!("새 버전 있음: {} (지금 {})", l.version, env!("CARGO_PKG_VERSION")));
                        set_status(Status::Available(l));
                        changed();
                    }
                }
                Ok(None) => {}
                // 확인 실패(인터넷 없음 등)는 화면에 띄우지 않는다. 다음에 다시 확인한다.
                Err(e) => crate::diag::log(&format!("업데이트 확인 실패: {e:#}")),
            }
            std::thread::sleep(Duration::from_secs(6 * 3600));
        }
    });
}

/// `exe` 옆에 두는 파일들: 받는 중인 새 exe, 옮겨 둔 옛 exe.
fn side_paths(exe: &Path) -> (PathBuf, PathBuf) {
    let stem = exe.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "skylane".into());
    (exe.with_file_name(format!("{stem}-update.exe")), exe.with_file_name(format!("{stem}-old.exe")))
}

fn sha256_hex(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

/// 새 exe를 받아 지문을 맞춰 보고 지금 실행 파일 자리에 둔다. 다 되면 지금 실행 파일 경로를 돌려준다.
fn install_now(l: &Latest) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("실행 파일 위치를 알 수 없어요")?;
    let (new, old) = side_paths(&exe);
    let url = format!("https://github.com/{REPO}/releases/download/v{}/{}", l.version, asset_name());
    let _ = std::fs::remove_file(&new);
    curl(&url, Some(&new), 600).map_err(|e| {
        let _ = std::fs::remove_file(&new);
        e
    })?;
    let got = sha256_hex(&new).context("받은 파일을 읽지 못했어요")?;
    if got != l.sha256 {
        let _ = std::fs::remove_file(&new);
        bail!("받은 파일의 지문이 맞지 않아 업데이트하지 않았어요(받는 중 깨졌거나 바뀐 파일)");
    }
    // 실행 중인 exe는 지울 수 없지만 이름은 바꿀 수 있다.
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).with_context(|| {
        let _ = std::fs::remove_file(&new);
        format!("실행 파일을 바꾸지 못했어요. 이 폴더에 쓸 수 있는지 확인하세요({})", exe.parent().map(|p| p.display().to_string()).unwrap_or_default())
    })?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        let _ = std::fs::remove_file(&new);
        bail!("새 실행 파일을 제자리에 두지 못했어요: {e}");
    }
    Ok(exe)
}

/// 업데이트를 시작한다(받기는 따로 스레드에서). 끝나면 상태가 `Ready`나 `Failed`가 되고 `changed`를 부른다.
pub fn install(l: Latest, changed: impl Fn() + Send + 'static) {
    if matches!(status(), Status::Installing(_) | Status::Ready(_)) {
        return;
    }
    set_status(Status::Installing(l.version.clone()));
    let _ = std::thread::Builder::new().name("skylane-update".into()).spawn(move || {
        let s = match install_now(&l) {
            Ok(exe) => {
                crate::diag::log(&format!("업데이트 받음: {} -> {}", env!("CARGO_PKG_VERSION"), l.version));
                Status::Ready(exe)
            }
            Err(e) => {
                crate::diag::log(&format!("업데이트 실패: {e:#}"));
                Status::Failed(format!("{e:#}"))
            }
        };
        set_status(s);
        changed();
    });
}

/// 제자리에 둔 새 exe를 켠다(앞의 것이 끝나기를 기다렸다 자리를 잡는 `--relaunch`로). 부른 쪽은 바로 끝내야 한다.
/// 이 프로그램이 관리자 권한이면 새 것도 관리자 권한으로 켜진다.
pub fn relaunch(exe: &Path, minimized: bool) -> Result<()> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["gui", "--relaunch"]);
    if minimized {
        cmd.arg("--minimized");
    }
    cmd.spawn().map(|_| ()).map_err(|e| anyhow!("새 버전을 켜지 못했어요: {e}"))
}

/// 지난 업데이트에서 옮겨 둔 옛 실행 파일과, 받다 만 파일을 지운다(켜질 때 부른다).
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let (new, old) = side_paths(&exe);
        for p in [old, new] {
            if p.exists() {
                // 옛 프로그램이 아직 끝나는 중이면 잠깐 기다렸다 다시 해 본다.
                for _ in 0..10 {
                    if std::fs::remove_file(&p).is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("0.2.22", "0.2.21"));
        assert!(is_newer("0.3.0", "0.2.99"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(is_newer("v0.2.22", "0.2.21"));
        assert!(is_newer("0.2.21.1", "0.2.21"));
        assert!(!is_newer("0.2.21", "0.2.21"));
        assert!(!is_newer("0.2.20", "0.2.21"));
        assert!(!is_newer("0.2.9", "0.2.10"), "숫자로 비교한다");
    }

    #[test]
    fn latest_json_parsing() {
        let h = "AB".repeat(32);
        let json = format!(r#"{{"version":"0.2.22","files":{{"skylane.exe":"{h}","skylane-server.exe":"{}"}}}}"#, "cd".repeat(32));
        let l = parse_latest(json.as_bytes(), "skylane.exe").unwrap();
        assert_eq!(l, Latest { version: "0.2.22".into(), sha256: "ab".repeat(32) });
        assert_eq!(parse_latest(json.as_bytes(), "skylane-server.exe").unwrap().sha256, "cd".repeat(32));
        assert!(parse_latest(json.as_bytes(), "other.exe").is_err());
        assert!(parse_latest(br#"{"version":"0.2.22","files":{"skylane.exe":"xyz"}}"#, "skylane.exe").is_err());
        assert!(parse_latest(b"not json", "skylane.exe").is_err());
    }

    #[test]
    fn side_files_sit_next_to_exe() {
        let (new, old) = side_paths(Path::new("C:\\Tools\\skylane.exe"));
        assert_eq!(new, PathBuf::from("C:\\Tools\\skylane-update.exe"));
        assert_eq!(old, PathBuf::from("C:\\Tools\\skylane-old.exe"));
    }
}
