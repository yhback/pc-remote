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

클라이언트 실행 파일 옆에 `skylane-address.txt`가 있으면 그 파일의 첫 줄을 새 서버 주소로 바꾼다.

## 5. 계정을 DB(MySQL)에서 관리하기

기본은 계정을 파일(`skylane-server.json`)에 둔다. 아래 환경변수를 주고 켜면 계정을 MySQL에 두고, 관리자가 DB에서 계정을 보고 막고 지울 수 있다.

| 환경변수 | 뜻 |
| --- | --- |
| `DB_HOST` | DB 서버 주소. 이 값이 있어야 DB를 쓴다(없으면 파일만 쓴다) |
| `DB_PORT` | 포트(기본 3306) |
| `DB_SCHEMA` | 스키마(데이터베이스) 이름. `DB_NAME`으로 줘도 된다 |
| `DB_USER`, `DB_PASSWORD` | DB 계정 |
| `DB_SSL_MODE` | DB 연결의 암호화(TLS). `PREFERRED`(기본): 암호화하고, DB 서버가 TLS를 지원하지 않을 때만 평문으로 접속. `REQUIRED`: 반드시 암호화. `DISABLED`: 암호화하지 않음 |
| `DB_TIME_ZONE` | 표에 적는 시각의 시간대. 한국 시간은 `+09:00`. 없으면 DB 서버의 시간대(UTC인 서버가 많다) |

systemd로 돌릴 때는 `[Service]`에 `EnvironmentFile=/home/사용자이름/skylane/db.env`를 넣고 그 파일에 `DB_HOST=...`처럼 한 줄에 하나씩 적는다(비밀번호가 들어가므로 `chmod 600`). 컨테이너로 돌릴 때는 컨테이너의 환경변수로 준다(저장소 맨 위의 `Dockerfile`).

처음 켜질 때 서버가 표 `skylane_accounts`를 만들고, 파일에 있던 계정 가운데 DB에 없는 것을 한 번 옮겨 넣는다. 그 뒤로 계정 파일은 DB에서 읽은 목록의 사본일 뿐이다(DB에 닿지 않는 채로 서버가 다시 켜져도 로그인은 되게 하려는 것). 고칠 곳은 DB다.

| 열 | 뜻 |
| --- | --- |
| `login_id` | 로그인 아이디 |
| `auth_key` | 로그인 열쇠. 비밀번호가 아니라 아이디와 비밀번호로 만든 값이며, 남에게 보이면 안 된다 |
| `blocked` | 1로 바꾸면 그 계정의 로그인을 막는다. 0으로 되돌리면 다시 된다 |
| `memo` | 관리자 메모(서버는 쓰지 않는다) |
| `created_at`, `created_ip` | 가입한 시각과 주소 |
| `last_login_at`, `last_login_ip`, `last_device`, `login_count` | 마지막으로 PC가 켜진 시각, 주소, PC 이름과 켜진 횟수 |

```sql
SELECT login_id, blocked, memo, created_at, last_login_at, last_device, login_count FROM skylane_accounts ORDER BY created_at;
UPDATE skylane_accounts SET blocked = 1, memo = '퇴사' WHERE login_id = 'alice';   -- 막기
UPDATE skylane_accounts SET blocked = 0 WHERE login_id = 'alice';                 -- 풀기
DELETE FROM skylane_accounts WHERE login_id = 'alice';                            -- 지우기
```

- 서버는 10초마다 표를 다시 읽는다. 막거나 지운 계정은 그 안에 서버와의 연결이 끊기고(서버가 대신 전달하던 연결도 끊긴다) 다시 로그인할 수 없다. 이미 PC끼리 직접 이어져 있는 연결은 서버가 끊지 못하고, 그 연결이 끝나면 다시 이어지지 않는다.
- 계정은 손으로 만들 수 없다(로그인 열쇠는 프로그램이 아이디와 비밀번호로 만든다). 프로그램의 가입 화면에서 만든다.
- 비밀번호를 잊은 계정은 지운 뒤 같은 아이디로 다시 가입하게 한다. 그 계정의 PC는 모두 새 비밀번호로 다시 로그인해야 한다.
- DB에 닿지 않는 동안에도 로그인과 연결은 마지막으로 읽은 목록으로 계속된다. 새 가입만 받지 않는다(프로그램에는 "서버가 가입을 받아들이지 않았습니다"로 보인다). 서버가 알아서 다시 연결한다.
- 시각은 `DB_TIME_ZONE`의 시간대로 적힌다(주지 않으면 DB 서버의 시간대). 이 값을 바꿔도 이미 적힌 시각은 바뀌지 않는다. 주소는 서버에 보이는 주소라서, 서버 앞에 프록시가 있으면 프록시의 주소가 적힌다.
- DB 연결은 암호화하지만 DB 서버의 인증서가 진짜인지는 확인하지 않는다. 서버와 같은 내부망의 DB에만 쓴다.

## 직접 빌드하기

```bash
sudo apt update && sudo apt install build-essential   # Rust stable도 설치: https://rust-lang.org/tools/install/
cargo build --release --locked
./target/release/skylane --data "$HOME/skylane/skylane-server.json"
```

직접 빌드한 파일도 `--auto-update`를 주면 릴리스의 새 버전으로 바뀐다.
