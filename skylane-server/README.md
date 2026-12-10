# Ubuntu에서 Skylane Server 실행

Ubuntu(Linux x86_64)에서는 화면 없이 터미널이나 systemd로 계정 서버를 실행한다. Windows용 Skylane으로 로그인하고 PC 목록을 확인하며 직접 연결과 서버 중계를 사용할 수 있다.

## 1. 실행 파일 받기

GitHub Releases에 빌드된 실행 파일(`skylane-server-linux`)이 올라간다. 정적 빌드라 Rust나 다른 라이브러리를 설치하지 않아도 된다.

```bash
install -d -m 700 "$HOME/skylane"
cd "$HOME/skylane"
curl -fL -o skylane-server-linux https://github.com/yhback/pc-remote/releases/latest/download/skylane-server-linux
chmod +x skylane-server-linux
./skylane-server-linux --version
```

기존 Windows 서버에서 옮길 때는 Windows 서버 exe 옆의 `skylane-server.json`을 이 폴더로 복사한다.

## 2. 실행

```bash
./skylane-server-linux --data "$HOME/skylane/skylane-server.json" --auto-update
```

- `--auto-update`: 켤 때와 6시간마다 새 버전을 확인한다. 새 버전이 있으면 받아서 SHA-256 지문을 맞춰 보고 실행 파일을 바꾼 뒤,
  같은 인자로 스스로 다시 켜진다(프로세스 번호가 그대로라 터미널, systemd 어느 쪽이든 그대로 이어진다).
  다시 켜지는 몇 초 동안 서버가 멈추고, 켜진 PC들은 20초쯤 뒤 알아서 다시 붙는다. 서버 중계로 이어진 연결은 끊긴다.
- 실행 파일이 있는 폴더에 서버를 돌리는 사용자가 쓸 수 있어야 업데이트된다(위처럼 홈 폴더에 두면 된다).
- 내려받기에 `curl`(없으면 `wget`)을 쓴다. 둘 다 없으면 `sudo apt install curl`.
- 종료하려면 `Ctrl+C`.

## 3. 늘 켜 두기(systemd)

`/etc/systemd/system/skylane-server.service`(`사용자이름`을 바꾼다):

```ini
[Unit]
Description=Skylane account server
After=network-online.target
Wants=network-online.target

[Service]
User=사용자이름
WorkingDirectory=/home/사용자이름/skylane
ExecStart=/home/사용자이름/skylane/skylane-server-linux --data /home/사용자이름/skylane/skylane-server.json --auto-update
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now skylane-server
journalctl -u skylane-server -f    # 기록 보기(업데이트 기록도 여기 나온다)
```

## 4. 방화벽과 주소

UFW를 사용 중이면 `sudo ufw allow 47700/udp`로 기본 포트를 허용한다. 집 밖에서 접속하려면 공유기에서 UDP 47700을 Ubuntu 서버로 포트 포워딩한다. 클라우드에서는 방화벽의 인바운드 규칙에 UDP 47700을 추가한다. Windows용 Skylane에는 Ubuntu 서버의 IP 또는 도메인을 입력한다.

클라이언트 실행 파일 옆에 `skylane-address.txt`가 있으면 그 파일의 첫 줄을 새 서버 주소로 바꾼다. 저장된 로그인이 옛 주소를 가리키고 있어도 다음에 켤 때 이 파일의 주소로 들어간다(0.2.25부터).

서버와 같은 네트워크의 PC는 안쪽 주소로, 밖의 PC는 공인 IP나 도메인으로 접속해야 한다면 이름을 붙여 두 줄로 적는다. 로그인 화면과 설정 > 계정에서 골라 쓸 수 있다.

```
로컬=192.168.0.10:47700
외부=my.server.com:47700
```

## 직접 빌드하기

```bash
sudo apt update && sudo apt install build-essential   # Rust stable도 설치: https://rust-lang.org/tools/install/
cargo build --release --locked
./target/release/skylane --data "$HOME/skylane/skylane-server.json"
```

직접 빌드한 파일도 `--auto-update`를 주면 릴리스의 새 버전으로 바뀐다.
