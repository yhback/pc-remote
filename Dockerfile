# Skylane 계정 서버(Linux)를 컨테이너로 만든다. dev-auto(Coolify)가 이 파일로 빌드해 서버에 올린다.
# Windows용 exe를 만드는 것과는 무관하다(그쪽은 .github/workflows/build.yml).
#
#   받는 포트: UDP 47700
#   계정 파일: /data/skylane-server.json  (/data 는 컨테이너를 새로 만들어도 남도록 볼륨으로 연결한다)

FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
# 같은 서버에서 다른 프로그램이 돌고 있어도 느려지지 않게 빌드에는 CPU를 2개만 쓴다.
ENV CARGO_BUILD_JOBS=2
# 의존 라이브러리만 먼저 빌드해 둔다. 소스만 바뀐 배포는 이 단계를 다시 하지 않아 빨리 끝난다.
COPY Cargo.toml Cargo.lock build.rs ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release && rm -rf src
# (임시) 새 의존 라이브러리가 더해진 Cargo.lock을 빌드 기록으로 꺼낸다. 꺼내서 저장소에 넣은 뒤 이 줄을 지우고 --locked를 되돌린다.
RUN sha256sum Cargo.lock && gzip -9c Cargo.lock | base64 | awk '{printf "YHLOCK %04d %s\n", NR, $0}' && echo YHLOCK-END
COPY src src
RUN touch src/main.rs && cargo build --release && cp target/release/skylane /skylane-server

FROM alpine:3
# 관리자(root)가 아닌 계정으로 실행한다.
RUN adduser -D -u 10001 skylane && mkdir -p /data && chown skylane:skylane /data
COPY --from=build /skylane-server /usr/local/bin/skylane-server
USER skylane
EXPOSE 47700/udp
# 자동 업데이트(--auto-update)는 켜지 않는다: 컨테이너는 새로 배포하는 것으로 버전을 올린다.
CMD ["skylane-server", "--port", "47700", "--data", "/data/skylane-server.json"]
