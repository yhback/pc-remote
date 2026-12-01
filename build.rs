// 빌드할 때 두 가지 판을 만든다.
//   일반판(기본):  cargo build --release
//   서버판:        SKYLANE_EDITION=server cargo build --release
// 서버판은 아이콘, 창 제목, 설정 파일, 첫 화면이 다르다(로그인 없이 서버 상태 화면).
fn main() {
    println!("cargo:rerun-if-env-changed=SKYLANE_EDITION");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/server/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(server_edition)");
    let server = std::env::var("SKYLANE_EDITION").as_deref() == Ok("server");
    if server {
        println!("cargo:rustc-cfg=server_edition");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon(if server { "assets/server/icon.ico" } else { "assets/icon.ico" });
        let name = if server { "Skylane Server" } else { "Skylane" };
        res.set("ProductName", name);
        res.set("FileDescription", name);
        res.compile().expect("아이콘을 exe에 넣지 못했습니다(Windows SDK의 rc.exe가 필요합니다)");
    }
}
