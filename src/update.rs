//! 새 버전 확인과 업데이트(Windows 앱 두 가지와 Linux 서버 공용).
//!
//! GitHub Actions가 릴리스마다 `latest.json`(버전과 실행 파일마다의 SHA-256)을 함께 올린다(.github/workflows/build.yml).
//! 켜질 때와 그 뒤 6시간마다 가장 새 릴리스의 `latest.json`을 읽어, 지금보다 높은 버전이면 알린다.
//!
//! - Windows(일반 앱, 서버 앱): 화면 위에 알림을 띄우고, 사용자가 '업데이트'를 누르면 새 exe를 실행 파일 옆에 받아
//!   SHA-256을 맞춰 보고, 지금 실행 파일을 `<이름>-old.exe`로 옮긴 뒤(실행 중인 exe도 이름은 바꿀 수 있다) 새 exe를
//!   그 자리에 두고 다시 켠다. 옛 파일은 다음에 켤 때 지운다.
//!   일반 앱은 설정의 '자동 업데이트'(기본 켜짐)가 켜져 있으면 누르지 않아도 원격 연결이 없을 때 알아서 그렇게 한다.
//! - Linux 서버(`--auto-update`): 화면이 없으므로 스스로 받아 지문을 맞춰 보고 실행 파일을 바꾼 뒤, 서버를 멈추고
//!   같은 인자로 자기 자신을 다시 실행한다(같은 프로세스 번호라 터미널, systemd 어느 쪽에서 켰든 그대로 이어진다).
//!
//! 내려받기는 Windows에 들어 있는 curl.exe, Linux에서는 curl(없으면 wget)을 쓴다(TLS 의존성을 넣지 않으려고).

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// 릴리스를 올리는 GitHub 저장소.
const REPO: &str = "yhback/pc-remote";

/// 확인 간격.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);

/// 확인하지 못했을 때(Windows를 켠 직후라 인터넷이 아직 안 되는 등) 다시 해 보기까지 기다리는 시간.
/// 차례로 쓰고, 다 쓰면 평소 간격으로 돌아간다.
#[cfg_attr(not(windows), allow(dead_code))]
const RETRY_AFTER: [Duration; 3] = [Duration::from_secs(60), Duration::from_secs(5 * 60), Duration::from_secs(30 * 60)];

/// 확인에 `fails`번 이어서 실패한 뒤 다음 확인까지 기다릴 시간(0이면 방금 성공).
#[cfg_attr(not(windows), allow(dead_code))]
fn next_check_after(fails: usize) -> Duration {
    match fails {
        0 => CHECK_EVERY,
        n => RETRY_AFTER.get(n - 1).copied().unwrap_or(CHECK_EVERY),
    }
}

/// 새 버전 `latest`를 사용자에게 묻지 않고 바로 받을 것인가.
/// `enabled`: 설정의 자동 업데이트. `idle`: 원격 연결이 없다(받고 나서 다시 켜면 연결이 끊기므로).
/// `done`: 자동 업데이트로 마지막에 받은 버전. 방금 받은 버전을 또 받으라고 나오면(릴리스의 버전 표시가 잘못된 경우 등)
/// 켤 때마다 되풀이하지 않고 알림만 띄운다.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn auto_install_ok(enabled: bool, idle: bool, latest: &str, done: &str) -> bool {
    enabled && idle && latest.trim() != done.trim()
}

/// 이 판이 받을 릴리스 파일 이름.
pub fn asset_name() -> &'static str {
    if cfg!(unix) {
        "skylane-server-linux"
    } else if cfg!(server_edition) {
        "skylane-server.exe"
    } else {
        "skylane.exe"
    }
}

fn log(msg: &str) {
    #[cfg(windows)]
    crate::diag::log(msg);
    #[cfg(not(windows))]
    println!("{msg}");
}

/// 가장 새 릴리스에 대해 알아낸 것.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Latest {
    pub version: String,
    /// 이 판 실행 파일의 SHA-256(16진수 소문자).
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
    /// 새 실행 파일을 제자리에 두었다. 이 프로그램을 끝내고 새 것을 켜면 된다.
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

/// '나중에'나 '닫기'를 누르면 지금 보이는 알림을 닫는다(다음 확인에서 또 새 버전이면 다시 뜬다).
#[cfg_attr(not(windows), allow(dead_code))]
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

/// 명령을 돌려 결과를 받는다. Windows에서는 검은 창이 뜨지 않게 한다.
fn run_tool(mut cmd: std::process::Command, name: &str) -> Result<Vec<u8>> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let o = cmd.output().map_err(|e| anyhow!("내려받기 도구({name})를 실행하지 못했어요: {e}"))?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
        bail!("내려받지 못했어요({name} {}){}", o.status.code().unwrap_or(-1), if err.is_empty() { String::new() } else { format!(": {err}") });
    }
    Ok(o.stdout)
}

fn curl_cmd(url: &str, out: Option<&Path>, max_secs: u32) -> std::process::Command {
    #[cfg(windows)]
    let exe = {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\Windows"));
        let p = root.join("System32").join("curl.exe");
        if p.exists() { p } else { PathBuf::from("curl.exe") }
    };
    #[cfg(not(windows))]
    let exe = PathBuf::from("curl");
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["-fsSL", "--retry", "2", "--connect-timeout", "15", "--max-time", &max_secs.to_string()]);
    if let Some(o) = out {
        cmd.arg("-o").arg(o);
    }
    cmd.arg(url);
    cmd
}

/// `url`을 받는다. `out`이 있으면 그 파일에 쓰고, 없으면 받은 내용을 돌려준다.
fn fetch(url: &str, out: Option<&Path>, max_secs: u32) -> Result<Vec<u8>> {
    let r = run_tool(curl_cmd(url, out, max_secs), "curl");
    // Linux에서 curl이 없으면 wget을 쓴다.
    #[cfg(not(windows))]
    if r.as_ref().is_err_and(|e| e.to_string().contains("실행하지 못했어요")) {
        let mut cmd = std::process::Command::new("wget");
        cmd.args(["-q", "--tries=3", "--timeout=30", "-O"]);
        match out {
            Some(o) => cmd.arg(o),
            None => cmd.arg("-"),
        };
        cmd.arg(url);
        return run_tool(cmd, "wget").context("curl도 wget도 쓸 수 없어요(sudo apt install curl)");
    }
    r
}

/// 가장 새 릴리스를 확인한다. 지금보다 새 버전이면 Some.
pub fn check() -> Result<Option<Latest>> {
    let url = format!("https://github.com/{REPO}/releases/latest/download/latest.json");
    let latest = parse_latest(&fetch(&url, None, 30)?, asset_name())?;
    Ok(is_newer(&latest.version, env!("CARGO_PKG_VERSION")).then_some(latest))
}

/// 켜질 때 한 번(3초 뒤), 그 뒤 6시간마다 확인한다. 새 버전을 찾으면 상태를 `Available`로 두고 `changed`를 부른다.
/// 확인하지 못하면 6시간을 기다리지 않고 1분, 5분, 30분 뒤에 다시 해 본다.
#[cfg(windows)]
pub fn start_checker(changed: impl Fn() + Send + 'static) {
    let _ = std::thread::Builder::new().name("skylane-update-check".into()).spawn(move || {
        // 켜자마자 확인한다: 자동 업데이트로 다시 켜지는 일은 다른 PC가 붙기 전에 끝나는 편이 낫다.
        std::thread::sleep(Duration::from_secs(3));
        let mut fails = 0;
        loop {
            match check() {
                Ok(found) => {
                    fails = 0;
                    if let Some(l) = found {
                        let busy = matches!(status(), Status::Installing(_) | Status::Ready(_));
                        if !busy && status() != Status::Available(l.clone()) {
                            log(&format!("새 버전 있음: {} (지금 {})", l.version, env!("CARGO_PKG_VERSION")));
                            set_status(Status::Available(l));
                            changed();
                        }
                    }
                }
                // 확인 실패(인터넷 없음 등)는 화면에 띄우지 않는다. 조금 뒤 다시 확인한다.
                Err(e) => {
                    fails += 1;
                    log(&format!("업데이트 확인 실패({fails}번째): {e:#}"));
                }
            }
            std::thread::sleep(next_check_after(fails));
        }
    });
}

/// `exe` 옆에 두는 파일들: 받는 중인 새 실행 파일, 옮겨 둔 옛 실행 파일(Windows만 쓴다).
fn side_paths(exe: &Path) -> (PathBuf, PathBuf) {
    let name = exe.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "skylane".into());
    let stem = name.strip_suffix(".exe").unwrap_or(&name).to_string();
    let ext = if name.ends_with(".exe") { ".exe" } else { "" };
    (exe.with_file_name(format!("{stem}-update{ext}")), exe.with_file_name(format!("{stem}-old{ext}")))
}

fn sha256_hex(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

/// 새 실행 파일을 `exe` 옆에 받아 지문을 맞춰 본다. 맞으면 받은 파일 경로.
fn download_verified(l: &Latest, exe: &Path) -> Result<PathBuf> {
    let (new, _) = side_paths(exe);
    let url = format!("https://github.com/{REPO}/releases/download/v{}/{}", l.version, asset_name());
    let _ = std::fs::remove_file(&new);
    if let Err(e) = fetch(&url, Some(&new), 600) {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    let got = sha256_hex(&new).context("받은 파일을 읽지 못했어요")?;
    if got != l.sha256 {
        let _ = std::fs::remove_file(&new);
        bail!("받은 파일의 지문이 맞지 않아 업데이트하지 않았어요(받는 중 깨졌거나 바뀐 파일)");
    }
    Ok(new)
}

fn dir_of(exe: &Path) -> String {
    exe.parent().map(|p| p.display().to_string()).unwrap_or_default()
}

/// 새 실행 파일을 받아 지문을 맞춰 보고 `exe` 자리에 둔다. 다 되면 `exe`를 돌려준다.
#[cfg(windows)]
fn install_now(l: &Latest, exe: &Path) -> Result<PathBuf> {
    let new = download_verified(l, exe)?;
    let (_, old) = side_paths(exe);
    // 실행 중인 exe는 지울 수 없지만 이름은 바꿀 수 있다.
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(exe, &old) {
        let _ = std::fs::remove_file(&new);
        bail!("실행 파일을 바꾸지 못했어요. 이 폴더에 쓸 수 있는지 확인하세요({}): {e}", dir_of(exe));
    }
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::rename(&old, exe);
        let _ = std::fs::remove_file(&new);
        bail!("새 실행 파일을 제자리에 두지 못했어요: {e}");
    }
    Ok(exe.to_path_buf())
}

/// Linux: 실행 권한을 주고 같은 폴더 안에서 이름을 바꿔 한 번에 갈아 끼운다(돌고 있는 프로그램은 옛 파일을 그대로 쓴다).
#[cfg(not(windows))]
fn install_now(l: &Latest, exe: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let new = download_verified(l, exe)?;
    let mode = std::fs::metadata(exe).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o755) | 0o100;
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(mode)).context("받은 파일에 실행 권한을 주지 못했어요")?;
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::remove_file(&new);
        bail!("실행 파일을 바꾸지 못했어요. 이 폴더에 쓸 수 있는지 확인하세요({}): {e}", dir_of(exe));
    }
    Ok(exe.to_path_buf())
}

/// Windows: 업데이트를 시작한다(받기는 따로 스레드에서). 끝나면 상태가 `Ready`나 `Failed`가 되고 `changed`를 부른다.
#[cfg(windows)]
pub fn install(l: Latest, changed: impl Fn() + Send + 'static) {
    if matches!(status(), Status::Installing(_) | Status::Ready(_)) {
        return;
    }
    set_status(Status::Installing(l.version.clone()));
    let _ = std::thread::Builder::new().name("skylane-update".into()).spawn(move || {
        let s = match std::env::current_exe().context("실행 파일 위치를 알 수 없어요").and_then(|exe| install_now(&l, &exe)) {
            Ok(exe) => {
                log(&format!("업데이트 받음: {} -> {}", env!("CARGO_PKG_VERSION"), l.version));
                Status::Ready(exe)
            }
            Err(e) => {
                log(&format!("업데이트 실패: {e:#}"));
                Status::Failed(format!("{e:#}"))
            }
        };
        set_status(s);
        changed();
    });
}

/// Windows: 제자리에 둔 새 exe를 켠다(앞의 것이 끝나기를 기다렸다 자리를 잡는 `--relaunch`로). 부른 쪽은 바로 끝내야 한다.
/// 이 프로그램이 관리자 권한이면 새 것도 관리자 권한으로 켜진다.
#[cfg(windows)]
pub fn relaunch(exe: &Path, minimized: bool) -> Result<()> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["gui", "--relaunch"]);
    if minimized {
        cmd.arg("--minimized");
    }
    cmd.spawn().map(|_| ()).map_err(|e| anyhow!("새 버전을 켜지 못했어요: {e}"))
}

/// Windows: 제자리에 둔 새 exe를 켜지 못했을 때, 옮겨 둔 옛 exe를 제자리로 되돌리고 실패로 알린다.
/// 이 프로그램은 옛 exe로 돌고 있으므로 그대로 계속 쓸 수 있다(사람이 없는 PC가 업데이트하다 꺼진 채로 남지 않게).
#[cfg(windows)]
pub fn undo_install(exe: &Path, why: &str) {
    let (new, old) = side_paths(exe);
    if old.exists() {
        let _ = std::fs::remove_file(&new);
        // 새 exe가 지워졌거나(백신 등) 자리를 비켜 줘야 옛 exe를 되돌릴 수 있다.
        if !exe.exists() || std::fs::rename(exe, &new).is_ok() {
            if std::fs::rename(&old, exe).is_ok() {
                let _ = std::fs::remove_file(&new);
            } else {
                let _ = std::fs::rename(&new, exe);
            }
        }
    }
    log(&format!("업데이트 되돌림: {why}"));
    set_status(Status::Failed(why.to_string()));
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

/// Linux 서버: 켜질 때와 6시간마다 확인해서 새 버전이면 실행 파일을 바꾸고 서버를 멈춘다(`STOP`).
/// 서버가 멈추면 `main`이 `take_ready`로 알아채 같은 인자로 다시 실행한다. `exe`는 시작할 때 구한 실행 파일 경로
/// (파일을 바꾼 뒤에는 /proc/self/exe가 지워진 옛 파일을 가리키므로 미리 구해 둔다).
#[cfg(not(windows))]
pub fn start_auto_updater(exe: PathBuf) {
    let _ = std::thread::Builder::new().name("skylane-update".into()).spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        loop {
            match check() {
                Ok(Some(l)) => {
                    println!("새 버전 {}이 있어 받습니다(지금 {})", l.version, env!("CARGO_PKG_VERSION"));
                    match install_now(&l, &exe) {
                        Ok(exe) => {
                            println!("새 버전 {}으로 바꿨습니다. 서버를 다시 켭니다.", l.version);
                            set_status(Status::Ready(exe));
                            crate::STOP.store(true, std::sync::atomic::Ordering::SeqCst);
                            return;
                        }
                        Err(e) => println!("업데이트하지 못했습니다: {e:#}"),
                    }
                }
                Ok(None) => {}
                Err(e) => println!("업데이트 확인 실패(다음에 다시 확인합니다): {e:#}"),
            }
            std::thread::sleep(CHECK_EVERY);
        }
    });
}

/// 업데이트로 바꾼 실행 파일이 있으면 그 경로(서버를 멈춘 이유가 업데이트인지 보려고).
#[cfg(not(windows))]
pub fn take_ready() -> Option<PathBuf> {
    match std::mem::take(&mut *STATUS.lock().ok()?) {
        Status::Ready(p) => Some(p),
        other => {
            set_status(other);
            None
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
    fn auto_install_only_when_enabled_idle_and_not_repeated() {
        assert!(auto_install_ok(true, true, "0.2.26", "0.2.25"));
        assert!(auto_install_ok(true, true, "0.2.26", ""));
        assert!(!auto_install_ok(false, true, "0.2.26", ""), "설정에서 껐다");
        assert!(!auto_install_ok(true, false, "0.2.26", ""), "원격 연결 중에는 기다린다");
        assert!(!auto_install_ok(true, true, "0.2.26", "0.2.26"), "방금 받은 버전을 또 받지 않는다");
    }

    #[test]
    fn failed_checks_retry_sooner_then_fall_back() {
        assert_eq!(next_check_after(0), CHECK_EVERY);
        assert_eq!(next_check_after(1), Duration::from_secs(60));
        assert_eq!(next_check_after(3), Duration::from_secs(30 * 60));
        assert_eq!(next_check_after(4), CHECK_EVERY);
        assert_eq!(next_check_after(100), CHECK_EVERY);
    }

    /// 실제 릴리스에서 받아 바꿔 끼우는 길 전체를 임시 폴더에서 해 본다(인터넷이 필요해 평소에는 건너뛴다).
    /// `cargo test update_from_real_release -- --ignored`
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn update_from_real_release() {
        let dir = std::env::temp_dir().join(format!("skylane-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("skylane.exe");
        std::fs::write(&exe, b"old exe").unwrap();
        let url = format!("https://github.com/{REPO}/releases/latest/download/latest.json");
        let latest = parse_latest(&fetch(&url, None, 30).unwrap(), "skylane.exe").unwrap();
        let (new, old) = side_paths(&exe);

        // 받아서 지문을 맞춰 보고 제자리에 둔다. 옛 것은 옆에 남는다.
        assert_eq!(install_now(&latest, &exe).unwrap(), exe);
        assert_eq!(sha256_hex(&exe).unwrap(), latest.sha256);
        assert_eq!(std::fs::read(&old).unwrap(), b"old exe");
        assert!(!new.exists());

        // 새 것을 켜지 못했을 때: 옛 것을 되돌린다.
        undo_install(&exe, "시험");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old exe");
        assert!(!new.exists() && !old.exists());
        assert_eq!(status(), Status::Failed("시험".into()));

        // 지문이 다르면 바꾸지 않는다.
        let wrong = Latest { version: latest.version.clone(), sha256: "0".repeat(64) };
        assert!(install_now(&wrong, &exe).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"old exe");
        assert!(!new.exists() && !old.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_json_parsing() {
        let h = "AB".repeat(32);
        let json = format!(
            r#"{{"version":"0.2.22","files":{{"skylane.exe":"{h}","skylane-server.exe":"{}","skylane-server-linux":"{}"}}}}"#,
            "cd".repeat(32),
            "ef".repeat(32)
        );
        let l = parse_latest(json.as_bytes(), "skylane.exe").unwrap();
        assert_eq!(l, Latest { version: "0.2.22".into(), sha256: "ab".repeat(32) });
        assert_eq!(parse_latest(json.as_bytes(), "skylane-server.exe").unwrap().sha256, "cd".repeat(32));
        assert_eq!(parse_latest(json.as_bytes(), "skylane-server-linux").unwrap().sha256, "ef".repeat(32));
        assert!(parse_latest(json.as_bytes(), "other.exe").is_err());
        assert!(parse_latest(br#"{"version":"0.2.22","files":{"skylane.exe":"xyz"}}"#, "skylane.exe").is_err());
        assert!(parse_latest(b"not json", "skylane.exe").is_err());
    }

    #[test]
    fn side_files_sit_next_to_exe() {
        let base = Path::new("tools");
        let (new, old) = side_paths(&base.join("skylane.exe"));
        assert_eq!((new, old), (base.join("skylane-update.exe"), base.join("skylane-old.exe")));
        let (new, old) = side_paths(&base.join("skylane"));
        assert_eq!((new, old), (base.join("skylane-update"), base.join("skylane-old")));
    }
}
