# Ubuntu에서 Skylane Server 실행

Ubuntu에서는 터미널에서 계정 서버를 실행한다. Windows용 Skylane으로 로그인하고 PC 목록을 확인하며 직접 연결과 서버 중계를 사용할 수 있다.

1. Ubuntu에 빌드 도구와 Rust stable을 설치한다. [Rust 설치 안내](https://rust-lang.org/tools/install/)

   ```bash
   sudo apt update
   sudo apt install build-essential
   ```

2. 저장소 루트에서 빌드하고 서버를 실행한다.

   ```bash
   cargo build --release --locked
   install -d -m 700 "$HOME/.local/share/skylane"
   ./target/release/skylane --data "$HOME/.local/share/skylane/skylane-server.json"
   ```

   기존 Windows 서버에서 옮길 때는 먼저 `skylane-server.json`을 위 경로로 복사한다. 종료하려면 `Ctrl+C`를 누른다.

3. UFW를 사용 중이면 `sudo ufw allow 47700/udp`로 기본 포트를 허용한다. 집 밖에서 접속하려면 공유기에서 UDP 47700을 Ubuntu 서버로 포트 포워딩한다. 클라우드에서는 방화벽의 인바운드 규칙에 UDP 47700을 추가한다. Windows용 Skylane에는 Ubuntu 서버의 IP 또는 도메인을 입력한다.

   클라이언트 실행 파일 옆에 `skylane-address.txt`가 있으면 그 파일의 첫 줄을 새 서버 주소로 바꾼다.
