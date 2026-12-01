#![allow(dead_code)]
//! 파일 전송: 보낼 파일(폴더 포함)을 조각 메시지(`Ctrl::FileStart/FileData/FileEnd`)로 만들고,
//! 받은 조각을 받은 파일 폴더에 저장한다.
//!
//! 약속(담당: 클립보드/파일 작업):
//! - `FileSender::new(paths)`: 폴더는 안의 파일을 모두 넣고 이름은 상대 경로('/')로 만든다.
//!   `next_msgs(budget_bytes)`는 그만큼의 조각 메시지를 만든다(신뢰 통로가 밀려 있으면 부르는 쪽이 적게 준다).
//!   다 보내면 `done()`이 true.
//! - `FileReceiver::new(dir)`: `on_msg`에 받은 파일 메시지를 넣으면 저장하고 이벤트를 돌려준다.
//!   같은 이름이 있으면 " (2)"를 붙인다. 이름의 ".."과 절대 경로는 거부한다(받는 PC 밖으로 쓰지 못하게).
//! - `desktop_dir()`: 이 PC의 바탕화면(저장 위치를 정하지 않았을 때 받은 파일이 가는 곳).
//! - `resolve_save_dir(custom)`: 사용자가 정한 저장 폴더(전체 경로)를 쓸 수 있게 만들어 돌려주고, 못 쓰면 바탕화면.
//! - `set_client_save_dir`/`set_upload_dir`: 설정의 '받은 파일 저장 폴더'(이 PC)와 '원격 PC로 보낸 파일 저장 위치'(원격 PC 안의 경로).
//! - `pick_files(owner)`: 보낼 것을 고르는 창(파일과 폴더, 여러 개). 취소하면 빈 목록.
//!
//! 더한 것:
//! - 빈 폴더는 이름이 '/'로 끝나는 크기 0 `FileStart`만 보낸다(`FileData`, `FileEnd` 없음). 받는 쪽은 폴더를 만들고 `Saved`.
//! - 파일은 조각(`FILE_CHUNK`)씩 읽는다(큰 파일도 메모리에 다 올리지 않는다). 읽기 오류면 `FileEnd { ok: false }`.
//! - 받는 중에는 `이름.skylane-part`에 쓰고, 다 받으면 원래 이름으로 바꾼다. 실패/취소/연결 끊김(받는 쪽 drop)이면 지운다.
//! - `FileSender::cancel_all()`, `FileReceiver::cancel(id)`, `FileReceiver::cancel_all()`: 사용자가 멈출 때.
//! - `pick_folder(owner)`: 폴더 하나 고르기. 취소하면 None.
//! - 폴더를 보낼 때 받는 쪽에 같은 이름의 폴더가 있으면 그 안에 넣는다(파일 이름이 겹치면 그 파일에 " (2)").
//! - 고르기 창(`pick_files`, `pick_files_on_top`)에서 폴더도 고른다: '열기' 왼쪽 버튼이 고른 것(파일과 폴더)이나
//!   지금 보고 있는 폴더를 돌려준다. 돌려주는 목록에 파일과 폴더가 섞일 수 있다(`FileSender::new`가 폴더를 풀어 보낸다).

use crate::ctrl::{Ctrl, FILE_CHUNK};
use anyhow::{Result, anyhow, bail};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// 파일 번호. 프로세스 안에서 겹치지 않게 하나씩 늘린다.
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

fn new_id() -> u32 {
    loop {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// 받는 중인 임시 파일 끝말.
pub const PART_EXT: &str = ".skylane-part";

// ---------------------------------------------------------------------------
// 보내기
// ---------------------------------------------------------------------------

struct Item {
    id: u32,
    /// 상대 경로('/' 구분). 빈 폴더는 '/'로 끝난다.
    name: String,
    /// None이면 빈 폴더.
    path: Option<PathBuf>,
    size: u64,
}

pub struct FileSender {
    items: Vec<Item>,
    cur: usize,
    file: Option<File>,
    started: bool,
    offset: u64,
    cancelled: HashSet<u32>,
    total: u64,
    sent: u64,
    failed: usize,
    skipped: Vec<String>,
}

impl FileSender {
    /// 고른 파일과 폴더를 보낼 준비를 한다. 고른 항목을 찾지 못하면 오류.
    /// 폴더 안에서 읽지 못한 하위 폴더와 바로가기(심볼릭 링크, 정션)는 건너뛰고 `skipped()`에 남긴다.
    pub fn new(paths: &[PathBuf]) -> Result<Self> {
        let mut items = Vec::new();
        let mut skipped = Vec::new();
        for p in paths {
            let meta = fs::metadata(p).map_err(|e| anyhow!("{}을(를) 찾지 못했습니다: {e}", p.display()))?;
            let base = top_name(p);
            if meta.is_dir() {
                walk_dir(p, &base, &mut items, &mut skipped);
            } else {
                items.push(Item { id: new_id(), name: base, path: Some(p.clone()), size: meta.len() });
            }
        }
        let total = items.iter().map(|i| i.size).sum();
        Ok(FileSender {
            items,
            cur: 0,
            file: None,
            started: false,
            offset: 0,
            cancelled: HashSet::new(),
            total,
            sent: 0,
            failed: 0,
            skipped,
        })
    }

    /// 대략 `budget_bytes`만큼의 메시지를 만든다. 0이면 아무것도 만들지 않는다.
    /// 조각 하나는 `FILE_CHUNK`라서 실제로는 budget을 조금 넘을 수 있다.
    pub fn next_msgs(&mut self, budget_bytes: usize) -> Vec<Ctrl> {
        let mut out = Vec::new();
        let mut used = 0usize;
        while used < budget_bytes && self.cur < self.items.len() {
            let (id, size) = (self.items[self.cur].id, self.items[self.cur].size);
            if self.cancelled.contains(&id) {
                self.advance();
                continue;
            }
            if !self.started {
                self.started = true;
                self.offset = 0;
                let it = &self.items[self.cur];
                used += 32 + it.name.len();
                out.push(Ctrl::FileStart { id, name: it.name.clone(), size });
                match &it.path {
                    // 빈 폴더: FileStart 하나로 끝.
                    None => self.advance(),
                    Some(p) => match File::open(p) {
                        Ok(f) => self.file = Some(f),
                        Err(_) => {
                            out.push(Ctrl::FileEnd { id, ok: false });
                            self.failed += 1;
                            self.advance();
                        }
                    },
                }
                continue;
            }
            if self.offset < size {
                let n = (size - self.offset).min(FILE_CHUNK as u64) as usize;
                let mut buf = vec![0u8; n];
                let ok = match self.file.as_mut() {
                    Some(f) => read_full(f, &mut buf).map(|k| k == n).unwrap_or(false),
                    None => false,
                };
                if !ok {
                    // 읽기 오류이거나 파일이 그 사이 줄었다.
                    out.push(Ctrl::FileEnd { id, ok: false });
                    used += 16;
                    self.failed += 1;
                    self.advance();
                    continue;
                }
                used += n + 24;
                out.push(Ctrl::FileData { id, offset: self.offset, data: buf });
                self.offset += n as u64;
                self.sent += n as u64;
            } else {
                out.push(Ctrl::FileEnd { id, ok: true });
                used += 16;
                self.advance();
            }
        }
        out
    }

    fn advance(&mut self) {
        self.cur += 1;
        self.started = false;
        self.file = None;
        self.offset = 0;
    }

    pub fn done(&self) -> bool {
        self.cur >= self.items.len()
    }

    /// 진행 안내(예: "보내는 중 a.zip 42% (3/10)"). 다 보냈으면 "보내기 끝 (10개)".
    pub fn progress(&self) -> String {
        let n = self.items.len();
        if self.done() {
            let fail = self.failed + self.cancelled.len();
            return if fail > 0 {
                format!("보내기 끝 ({n}개 중 {fail}개 실패)")
            } else {
                format!("보내기 끝 ({n}개)")
            };
        }
        let it = &self.items[self.cur];
        let pct = if it.size == 0 { 0 } else { self.offset * 100 / it.size };
        format!("보내는 중 {} {pct}% ({}/{n})", short_name(&it.name), self.cur + 1)
    }

    /// 받는 쪽이 취소했다(거절, 저장 실패, 사용자가 멈춤). 그 파일을 건너뛴다.
    pub fn on_cancel(&mut self, id: u32) {
        if self.items.iter().any(|i| i.id == id) {
            self.cancelled.insert(id);
        }
    }

    /// 보내는 쪽 사용자가 멈췄다. 보내던 파일이 있으면 받는 쪽에 알릴 `FileCancel`을 돌려준다.
    pub fn cancel_all(&mut self) -> Vec<Ctrl> {
        let mut out = Vec::new();
        if self.started && self.cur < self.items.len() {
            out.push(Ctrl::FileCancel { id: self.items[self.cur].id });
        }
        for it in &self.items[self.cur.min(self.items.len())..] {
            self.cancelled.insert(it.id);
        }
        self.cur = self.items.len();
        self.file = None;
        self.started = false;
        out
    }

    /// 받는 쪽이 저장했다고 알린 파일. 그 파일의 크기를 돌려준다(이 묶음의 것이 아니면 None).
    pub fn on_saved(&mut self, id: u32) -> Option<u64> {
        self.items.iter().find(|i| i.id == id).map(|i| i.size)
    }

    /// 이 묶음의 파일 번호인가.
    pub fn has(&self, id: u32) -> bool {
        self.items.iter().any(|i| i.id == id)
    }

    /// 지금 보내는(또는 다음에 보낼) 파일 이름.
    pub fn current_name(&self) -> String {
        self.items
            .get(self.cur.min(self.items.len().saturating_sub(1)))
            .map(|i| short_name(&i.name).to_string())
            .unwrap_or_default()
    }

    /// 묶음 알림(받는 쪽 진행 표시용).
    pub fn batch_msg(&self) -> Ctrl {
        Ctrl::FileBatch { count: self.items.len() as u32, total: self.total }
    }

    /// 실패하거나 취소한 파일 수.
    pub fn failed_count(&self) -> usize {
        self.failed + self.cancelled.len()
    }

    /// 보낼 항목 수(파일과 빈 폴더).
    pub fn count(&self) -> usize {
        self.items.len()
    }
    pub fn total_bytes(&self) -> u64 {
        self.total
    }
    pub fn sent_bytes(&self) -> u64 {
        self.sent
    }
    /// 폴더 안에서 건너뛴 항목(읽지 못한 폴더, 바로가기).
    pub fn skipped(&self) -> &[String] {
        &self.skipped
    }
}

/// 고른 항목의 이름(마지막 경로 조각). 드라이브 자체(C:\)처럼 이름이 없으면 "드라이브 C".
fn top_name(p: &Path) -> String {
    match p.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => {
            let s: String = p.to_string_lossy().chars().filter(|c| c.is_alphanumeric()).collect();
            format!("드라이브 {s}")
        }
    }
}

fn short_name(name: &str) -> &str {
    let t = name.trim_end_matches('/');
    t.rsplit('/').next().unwrap_or(t)
}

/// 폴더 안을 모두 넣는다(이름 순). 빈 폴더는 '/'로 끝나는 항목 하나.
fn walk_dir(dir: &Path, rel: &str, items: &mut Vec<Item>, skipped: &mut Vec<String>) {
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => {
            skipped.push(format!("{rel}/"));
            return;
        }
    };
    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    let before = items.len();
    let mut had_entries = false;
    for e in entries {
        had_entries = true;
        let name = format!("{rel}/{}", e.file_name().to_string_lossy());
        let Ok(ft) = e.file_type() else {
            skipped.push(name);
            continue;
        };
        if ft.is_symlink() {
            // 정션과 심볼릭 링크는 따라가지 않는다(끝없이 돌거나 엉뚱한 곳을 보낼 수 있다).
            skipped.push(name);
        } else if ft.is_dir() {
            walk_dir(&e.path(), &name, items, skipped);
        } else {
            match e.metadata() {
                Ok(m) => items.push(Item { id: new_id(), name, path: Some(e.path()), size: m.len() }),
                Err(_) => skipped.push(name),
            }
        }
    }
    if !had_entries && items.len() == before {
        items.push(Item { id: new_id(), name: format!("{rel}/"), path: None, size: 0 });
    }
}

/// 버퍼를 다 채울 때까지 읽는다. 파일 끝이면 읽은 만큼.
fn read_full(f: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

// ---------------------------------------------------------------------------
// 받기
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum FileEvent {
    Started { name: String, size: u64 },
    Progress { name: String, done: u64, size: u64 },
    Saved(PathBuf),
    Failed { name: String, reason: String },
}

struct Incoming {
    name: String,
    target: PathBuf,
    part: PathBuf,
    file: Option<BufWriter<File>>,
    size: u64,
    done: u64,
    last_done: u64,
    last_time: Instant,
}

impl Incoming {
    /// 임시 파일을 닫고 지운다.
    fn discard(&mut self) {
        self.file = None;
        let _ = fs::remove_file(&self.part);
    }
}

pub struct FileReceiver {
    dir: PathBuf,
    active: HashMap<u32, Incoming>,
    /// 거절한 번호(뒤따라오는 조각을 조용히 버린다).
    refused: HashSet<u32>,
}

const PROGRESS_GAP: Duration = Duration::from_millis(500);

impl FileReceiver {
    pub fn new(dir: &Path) -> Self {
        FileReceiver { dir: dir.to_path_buf(), active: HashMap::new(), refused: HashSet::new() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 이제부터 시작하는 파일을 둘 폴더를 바꾼다(받는 중인 파일은 원래 폴더에 계속 쓴다).
    pub fn set_dir(&mut self, dir: PathBuf) {
        self.dir = dir;
    }

    /// 받는 중인 파일 수.
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// 파일 관련 메시지만 넣는다. 거절할 때 상대에게 보낼 메시지를 `reply`에 넣는다.
    pub fn on_msg(&mut self, msg: &Ctrl, reply: &mut Vec<Ctrl>) -> Vec<FileEvent> {
        let mut ev = Vec::new();
        match msg {
            Ctrl::FileStart { id, name, size } => self.on_start(*id, name, *size, reply, &mut ev),
            Ctrl::FileData { id, offset, data } => self.on_data(*id, *offset, data, reply, &mut ev),
            Ctrl::FileEnd { id, ok } => self.on_end(*id, *ok, reply, &mut ev),
            Ctrl::FileCancel { id } => {
                self.refused.remove(id);
                if let Some(mut inc) = self.active.remove(id) {
                    inc.discard();
                    ev.push(FileEvent::Failed { name: inc.name, reason: "보내는 쪽이 취소했습니다".into() });
                }
            }
            _ => {}
        }
        ev
    }

    /// 받는 쪽 사용자가 멈췄다. 상대에게 보낼 `FileCancel`을 돌려준다.
    pub fn cancel(&mut self, id: u32) -> Option<Ctrl> {
        let mut inc = self.active.remove(&id)?;
        inc.discard();
        self.refused.insert(id);
        Some(Ctrl::FileCancel { id })
    }

    pub fn cancel_all(&mut self) -> Vec<Ctrl> {
        let ids: Vec<u32> = self.active.keys().copied().collect();
        ids.into_iter().filter_map(|id| self.cancel(id)).collect()
    }

    fn refuse(&mut self, id: u32, name: &str, reason: String, reply: &mut Vec<Ctrl>, ev: &mut Vec<FileEvent>) {
        self.refused.insert(id);
        reply.push(Ctrl::FileCancel { id });
        ev.push(FileEvent::Failed { name: name.to_string(), reason });
    }

    fn fail_active(&mut self, id: u32, reason: String, reply: &mut Vec<Ctrl>, ev: &mut Vec<FileEvent>) {
        if let Some(mut inc) = self.active.remove(&id) {
            inc.discard();
            self.refused.insert(id);
            reply.push(Ctrl::FileCancel { id });
            ev.push(FileEvent::Failed { name: inc.name, reason });
        }
    }

    fn on_start(&mut self, id: u32, name: &str, size: u64, reply: &mut Vec<Ctrl>, ev: &mut Vec<FileEvent>) {
        if let Some(mut old) = self.active.remove(&id) {
            old.discard();
            ev.push(FileEvent::Failed { name: old.name, reason: "같은 번호로 다시 시작해 버렸습니다".into() });
        }
        self.refused.remove(&id);
        let (parts, is_dir) = match check_name(name) {
            Ok(x) => x,
            Err(reason) => return self.refuse(id, name, reason, reply, ev),
        };
        let mut target = self.dir.clone();
        for p in &parts {
            target.push(p);
        }
        if is_dir {
            match fs::create_dir_all(&target) {
                Ok(()) => {
                    reply.push(Ctrl::FileSaved { id });
                    ev.push(FileEvent::Saved(target))
                }
                Err(e) => {
                    ev.push(FileEvent::Failed { name: name.into(), reason: format!("폴더를 만들지 못했습니다: {e}") })
                }
            }
            return;
        }
        if let Some(parent) = target.parent()
            && let Err(e) = fs::create_dir_all(parent)
        {
            return self.refuse(id, name, format!("폴더를 만들지 못했습니다: {e}"), reply, ev);
        }
        let (part, file) = match create_part(&target) {
            Ok(x) => x,
            Err(e) => return self.refuse(id, name, format!("임시 파일을 만들지 못했습니다: {e}"), reply, ev),
        };
        self.active.insert(
            id,
            Incoming {
                name: name.to_string(),
                target,
                part,
                file: Some(BufWriter::with_capacity(256 * 1024, file)),
                size,
                done: 0,
                last_done: 0,
                last_time: Instant::now(),
            },
        );
        ev.push(FileEvent::Started { name: name.to_string(), size });
    }

    fn on_data(&mut self, id: u32, offset: u64, data: &[u8], reply: &mut Vec<Ctrl>, ev: &mut Vec<FileEvent>) {
        let Some(inc) = self.active.get_mut(&id) else {
            // 거절했거나 이미 끝난 번호: 조용히 버린다.
            return;
        };
        if offset != inc.done {
            let expect = inc.done;
            return self.fail_active(id, format!("조각 순서가 맞지 않습니다({offset}, 기대 {expect})"), reply, ev);
        }
        if inc.done + data.len() as u64 > inc.size {
            return self.fail_active(id, "알린 크기보다 많이 왔습니다".into(), reply, ev);
        }
        let res = match inc.file.as_mut() {
            Some(f) => f.write_all(data),
            None => Err(std::io::Error::other("파일이 닫혔습니다")),
        };
        if let Err(e) = res {
            return self.fail_active(id, format!("저장하지 못했습니다: {e}"), reply, ev);
        }
        inc.done += data.len() as u64;
        let step = (inc.size / 50).max(1);
        if inc.done - inc.last_done >= step || inc.last_time.elapsed() >= PROGRESS_GAP {
            inc.last_done = inc.done;
            inc.last_time = Instant::now();
            ev.push(FileEvent::Progress { name: inc.name.clone(), done: inc.done, size: inc.size });
        }
    }

    fn on_end(&mut self, id: u32, ok: bool, reply: &mut Vec<Ctrl>, ev: &mut Vec<FileEvent>) {
        if self.refused.remove(&id) {
            return;
        }
        let Some(mut inc) = self.active.remove(&id) else { return };
        if !ok {
            inc.discard();
            ev.push(FileEvent::Failed { name: inc.name, reason: "보내는 쪽에서 파일을 읽지 못했습니다".into() });
            return;
        }
        if inc.done != inc.size {
            inc.discard();
            ev.push(FileEvent::Failed {
                name: inc.name, reason: format!("덜 받았습니다({}/{}바이트)", inc.done, inc.size)
            });
            return;
        }
        let flushed = match inc.file.take() {
            Some(mut f) => f.flush().map_err(|e| e.to_string()),
            None => Err("파일이 닫혔습니다".into()),
        };
        if let Err(e) = flushed {
            inc.discard();
            ev.push(FileEvent::Failed { name: inc.name, reason: format!("저장하지 못했습니다: {e}") });
            return;
        }
        match finalize(&inc.part, &inc.target) {
            Ok(p) => {
                // 보내는 쪽에 저장을 알린다(진행 표시가 이것으로 끝난다).
                reply.push(Ctrl::FileSaved { id });
                ev.push(FileEvent::Saved(p));
            }
            Err(e) => {
                inc.discard();
                ev.push(FileEvent::Failed { name: inc.name, reason: format!("이름을 바꾸지 못했습니다: {e}") });
            }
        }
    }
}

impl Drop for FileReceiver {
    /// 연결이 끊겨 받는 쪽이 사라지면 받다 만 임시 파일을 지운다.
    fn drop(&mut self) {
        for inc in self.active.values_mut() {
            inc.discard();
        }
    }
}

/// 받은 이름을 검사해 경로 조각과 폴더 여부를 돌려준다. 거절하면 이유.
/// 거부: 빈 이름, 절대 경로, 드라이브 문자, '..'/'.', 빈 조각, Windows 금지 문자(<>:"\|?* 와 제어 문자),
/// 끝이 점이나 공백인 조각, 장치 이름(CON, NUL, COM1 ...), 너무 긴 이름.
pub fn check_name(name: &str) -> std::result::Result<(Vec<String>, bool), String> {
    if name.is_empty() {
        return Err("이름이 비어 있습니다".into());
    }
    if name.len() > 4096 {
        return Err("이름이 너무 깁니다".into());
    }
    if name.starts_with('/') {
        return Err("절대 경로는 받지 않습니다".into());
    }
    let is_dir = name.ends_with('/');
    let body = if is_dir { &name[..name.len() - 1] } else { name };
    if body.is_empty() {
        return Err("이름이 비어 있습니다".into());
    }
    let bytes = body.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err("드라이브 문자가 있는 경로는 받지 않습니다".into());
    }
    let mut parts = Vec::new();
    for comp in body.split('/') {
        if comp.is_empty() {
            return Err("경로에 빈 조각이 있습니다".into());
        }
        if comp == "." || comp == ".." {
            return Err("'..' 같은 상위 경로는 받지 않습니다".into());
        }
        if let Some(c) = comp.chars().find(|&c| (c as u32) < 32 || "<>:\"\\|?*".contains(c)) {
            return Err(format!("쓸 수 없는 문자가 있습니다({c:?})"));
        }
        if comp.ends_with('.') || comp.ends_with(' ') {
            return Err("이름 끝이 점이나 공백입니다".into());
        }
        if comp.len() > 255 {
            return Err("이름 조각이 너무 깁니다".into());
        }
        let stem = comp.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
        if reserved {
            return Err(format!("Windows 장치 이름은 쓸 수 없습니다({comp})"));
        }
        parts.push(comp.to_string());
    }
    if parts.len() > 64 {
        return Err("폴더가 너무 깊습니다".into());
    }
    Ok((parts, is_dir))
}

/// `이름.skylane-part`를 새로 만든다. 이미 있으면(같은 이름을 동시에 받는 중) `이름 (2).skylane-part` ...
fn create_part(target: &Path) -> std::io::Result<(PathBuf, File)> {
    let fname = target.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut last = None;
    for n in 1..1000 {
        let pname = if n == 1 { format!("{fname}{PART_EXT}") } else { format!("{fname} ({n}){PART_EXT}") };
        let part = target.with_file_name(pname);
        match fs::OpenOptions::new().write(true).create_new(true).open(&part) {
            Ok(f) => return Ok((part, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("임시 파일 이름이 모두 쓰였습니다")))
}

/// 겹치지 않는 이름 후보: `a.txt`, `a (2).txt`, `a (3).txt` ...
fn candidate(target: &Path, n: u32) -> PathBuf {
    if n <= 1 {
        return target.to_path_buf();
    }
    let stem = target.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = match target.extension() {
        Some(ext) => format!("{stem} ({n}).{}", ext.to_string_lossy()),
        None => format!("{stem} ({n})"),
    };
    target.with_file_name(name)
}

/// 임시 파일을 겹치지 않는 원래 이름으로 바꾼다(있는 파일을 덮어쓰지 않는다).
fn finalize(part: &Path, target: &Path) -> Result<PathBuf> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
    use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
    use windows::core::HSTRING;
    for n in 1..10_000 {
        let cand = candidate(target, n);
        if fs::symlink_metadata(&cand).is_ok() {
            continue;
        }
        // 덮어쓰기 표시 없이 옮기면, 그 사이 같은 이름이 생겨도 덮어쓰지 않고 실패한다.
        match unsafe { MoveFileExW(&HSTRING::from(part), &HSTRING::from(cand.as_path()), MOVE_FILE_FLAGS(0)) } {
            Ok(()) => return Ok(cand),
            Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() || e.code() == ERROR_FILE_EXISTS.to_hresult() => continue,
            Err(e) => bail!("{e}"),
        }
    }
    bail!("겹치지 않는 이름을 찾지 못했습니다")
}

// ---------------------------------------------------------------------------
// 다운로드 폴더, 파일 고르기 대화상자
// ---------------------------------------------------------------------------

/// 알려진 폴더(바탕화면 등)의 경로. 찾지 못하면 None.
fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

/// 이 PC의 바탕화면(OneDrive로 옮겨진 바탕화면도 맞다). 찾지 못하면 사용자 폴더 아래 "Desktop", 그것도 없으면 "Skylane" 임시 폴더.
pub fn desktop_dir() -> PathBuf {
    use windows::Win32::UI::Shell::FOLDERID_Desktop;
    let mut cands = Vec::new();
    if let Some(d) = known_folder(&FOLDERID_Desktop) {
        cands.push(d);
    }
    if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        cands.push(home.join("Desktop"));
    }
    cands.push(std::env::temp_dir().join("Skylane"));
    for c in &cands {
        if fs::create_dir_all(c).is_ok() {
            return c.clone();
        }
    }
    cands.pop().unwrap_or_else(|| PathBuf::from("Skylane"))
}

/// 받은 파일을 둘 폴더를 정한다. `custom`은 사용자가 정한 전체 경로(예: `D:\Work`)이고, 비어 있으면 정하지 않은 것이다.
/// 정하지 않았거나 쓸 수 없으면(전체 경로가 아님, `..`이 있음, 만들 수 없음) 바탕화면을 돌려준다.
/// 둘째 값은 사용자가 정한 폴더를 쓰지 못해 바탕화면으로 돌아갔을 때 보여 줄 안내.
pub fn resolve_save_dir(custom: &str) -> (PathBuf, Option<String>) {
    let c = custom.trim();
    if c.is_empty() {
        return (desktop_dir(), None);
    }
    let p = PathBuf::from(c);
    if !p.is_absolute() || p.components().any(|x| matches!(x, std::path::Component::ParentDir)) {
        return (desktop_dir(), Some(format!("저장 폴더 '{c}'는 전체 경로(예: D:\\Work)가 아니에요. 바탕화면에 저장해요")));
    }
    match fs::create_dir_all(&p) {
        Ok(()) => (p, None),
        Err(e) => (desktop_dir(), Some(format!("저장 폴더 '{c}'를 쓸 수 없어요({e}). 바탕화면에 저장해요"))),
    }
}

// 설정에서 정한 저장 위치(앱이 시작할 때와 설정이 바뀔 때 `set_*`로 알린다). 빈 글자는 정하지 않은 것(바탕화면).
static CLIENT_DIR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static UPLOAD_DIR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// 이 PC가 원격 PC에서 받은 파일을 저장할 폴더(이 PC 안의 경로).
pub fn set_client_save_dir(dir: &str) {
    if let Ok(mut g) = CLIENT_DIR.lock() {
        *g = dir.trim().to_string();
    }
}

pub fn client_save_dir() -> String {
    CLIENT_DIR.lock().map(|g| g.clone()).unwrap_or_default()
}

/// 이 PC에서 보낸 파일이 원격 PC에서 저장될 폴더(원격 PC 안의 경로).
pub fn set_upload_dir(dir: &str) {
    if let Ok(mut g) = UPLOAD_DIR.lock() {
        *g = dir.trim().to_string();
    }
}

pub fn upload_dir() -> String {
    UPLOAD_DIR.lock().map(|g| g.clone()).unwrap_or_default()
}

/// 보낼 것을 고르는 창(파일과 폴더, 여러 개). 취소하면 빈 목록. 대화상자가 닫힐 때까지 돌아오지 않는다.
/// 폴더는 '열기' 왼쪽의 버튼으로 고른다("고른 N개 보내기" / "이 폴더 통째로 보내기").
/// 창 스레드(eframe/winit 스레드는 이미 단일 스레드 아파트)에서 부르면 그 창의 모달 대화상자가 된다.
pub fn pick_files(owner: windows::Win32::Foundation::HWND) -> Vec<PathBuf> {
    run_dialog(owner, false)
}

/// 주인 창 없이 맨 위에 보낼 것을 고르는 창(파일과 폴더)을 띄운다(호스트가 원격 사용자를 위해 띄울 때).
/// 이 스레드를 단일 스레드 아파트로 쓴다(새 스레드에서 부른다). 취소하면 빈 목록.
pub fn pick_files_on_top(title: &str) -> Vec<PathBuf> {
    pick_on_top(title, false)
}

/// 주인 창 없이 맨 위에 폴더 고르기 대화상자를 띄운다(호스트가 원격 사용자를 위해 띄울 때). 취소하면 None.
/// 이 스레드를 단일 스레드 아파트로 쓴다(새 스레드에서 부른다).
pub fn pick_folder_on_top(title: &str) -> Option<PathBuf> {
    pick_on_top(title, true).into_iter().next()
}

fn pick_on_top(title: &str, folder: bool) -> Vec<PathBuf> {
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetCursorPos, SetForegroundWindow, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::w;
    let Ok(_g) = com_sta() else { return Vec::new() };
    unsafe {
        // 맨 위에 있는 보이지 않는 작은 주인 창: 대화상자가 다른 창 뒤에 숨지 않게 한다.
        let mut p = windows::Win32::Foundation::POINT::default();
        let _ = GetCursorPos(&mut p);
        let owner = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            p.x,
            p.y,
            1,
            1,
            None,
            None,
            None,
            None,
        )
        .ok();
        if let Some(o) = owner {
            let _ = SetForegroundWindow(o);
        }
        let out = new_dialog(folder)
            .and_then(|d| {
                let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
                d.SetTitle(windows::core::PCWSTR(t.as_ptr()))?;
                Ok(d)
            })
            .ok()
            .map(|d| show_dialog(&d, owner))
            .unwrap_or_default();
        if let Some(o) = owner {
            let _ = DestroyWindow(o);
        }
        out
    }
}

/// 폴더 하나 고르기. 취소하면 None.
pub fn pick_folder(owner: windows::Win32::Foundation::HWND) -> Option<PathBuf> {
    run_dialog(owner, true).into_iter().next()
}

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { windows::Win32::System::Com::CoUninitialize() };
    }
}

/// 이 스레드를 단일 스레드 아파트로 초기화한다. 이미 다중 스레드 아파트면 Err.
/// 성공(S_OK, S_FALSE)하면 짝을 맞출 CoUninitialize를 guard로 돌려준다.
fn com_sta() -> std::result::Result<ComGuard, ()> {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    if hr.is_ok() { Ok(ComGuard) } else { Err(()) }
}

fn run_dialog(owner: windows::Win32::Foundation::HWND, folder: bool) -> Vec<PathBuf> {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    match com_sta() {
        Ok(_g) => dialog_on_sta(if owner.is_invalid() { None } else { Some(owner) }, folder).unwrap_or_default(),
        Err(()) => {
            // 이 스레드는 다중 스레드 아파트라 대화상자를 띄울 수 없다. 새 단일 스레드 아파트 스레드에서 띄운다.
            // 주인 창이 이 스레드의 창이면 주인으로 두지 않는다(이 스레드가 기다리는 동안 창이 멈춰 대화상자도 멈출 수 있다).
            let same_thread =
                !owner.is_invalid() && unsafe { GetWindowThreadProcessId(owner, None) } == unsafe { GetCurrentThreadId() };
            let raw = if owner.is_invalid() || same_thread { 0isize } else { owner.0 as isize };
            std::thread::spawn(move || {
                let _g = com_sta().ok();
                let owner = (raw != 0).then_some(windows::Win32::Foundation::HWND(raw as *mut _));
                dialog_on_sta(owner, folder).unwrap_or_default()
            })
            .join()
            .unwrap_or_default()
        }
    }
}

fn new_dialog(folder: bool) -> windows::core::Result<windows::Win32::UI::Shell::IFileOpenDialog> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::{
        FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog,
        IFileOpenDialog,
    };
    use windows::core::w;
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mut opts = dlg.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
        if folder {
            opts |= FOS_PICKFOLDERS;
            dlg.SetTitle(w!("보낼 폴더 고르기"))?;
        } else {
            opts |= FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST;
            dlg.SetTitle(w!("보낼 파일이나 폴더 고르기"))?;
        }
        dlg.SetOptions(opts)?;
        Ok(dlg)
    }
}

fn dialog_on_sta(owner: Option<windows::Win32::Foundation::HWND>, folder: bool) -> windows::core::Result<Vec<PathBuf>> {
    let dlg = new_dialog(folder)?;
    Ok(show_dialog(&dlg, owner))
}

fn show_dialog(
    dlg: &windows::Win32::UI::Shell::IFileOpenDialog,
    owner: Option<windows::Win32::Foundation::HWND>,
) -> Vec<PathBuf> {
    dialog_results(dlg, owner).unwrap_or_default()
}

fn dialog_results(
    dlg: &windows::Win32::UI::Shell::IFileOpenDialog,
    owner: Option<windows::Win32::Foundation::HWND>,
) -> windows::core::Result<Vec<PathBuf>> {
    use windows::Win32::UI::Shell::FOS_PICKFOLDERS;
    unsafe {
        // 파일 고르기 창이면 폴더도 고를 수 있게 버튼을 붙인다. 못 붙이면 예전처럼 파일만 고른다.
        // 폴더 하나 고르기 창(저장 위치 정하기)은 그대로 둔다.
        let folder_only = dlg.GetOptions().map(|o| o.0 & FOS_PICKFOLDERS.0 != 0).unwrap_or(false);
        let hook = if folder_only { None } else { attach_pick(dlg) };
        let shown = dlg.Show(owner);
        if let Some(h) = &hook {
            let _ = dlg.Unadvise(h.cookie);
        }
        if shown.is_err() {
            // 취소(ERROR_CANCELLED)나 오류: 빈 목록.
            return Ok(Vec::new());
        }
        // 버튼으로 골랐거나, '열기'를 눌렀는데 폴더도 함께 골라 둔 경우.
        if let Some(v) = hook.and_then(|h| h.picked.borrow_mut().take()) {
            return Ok(v);
        }
        Ok(array_paths(&dlg.GetResults()?))
    }
}

// ---------------------------------------------------------------------------
// 고르기 창에서 폴더도 고르기
//
// Windows 파일 열기 창은 폴더를 고르고 '열기'를 누르면 그 폴더 안으로 들어가기만 한다.
// 그래서 '열기' 왼쪽에 버튼을 하나 더한다:
// - 목록에서 고른 것이 있으면 "고른 N개 보내기": 고른 파일과 폴더를 모두 보낸다.
// - 고른 것이 없으면 "이 폴더 통째로 보내기": 지금 보고 있는 폴더를 보낸다.
// 파일과 폴더를 함께 고르고 '열기'를 누르면 Windows는 파일만 돌려주므로, 그때도 함께 고른 폴더를 더한다.
// ---------------------------------------------------------------------------

/// 고르기 창에 더한 버튼의 번호.
const PICK_BTN: u32 = 1001;
/// 고른 것이 없을 때의 버튼 글자. 버튼 폭은 창이 뜰 때의 글자로 정해지고 나중에 글자를 바꿔도 그대로라서,
/// 가장 긴 이 글자로 버튼을 만든다(더 긴 글자로 바꾸면 두 줄로 접힌다).
const PICK_LABEL_FOLDER: &str = "이 폴더 통째로 보내기";

/// 버튼 글자: 고른 것이 없으면 지금 폴더를, 있으면 고른 것을 보낸다고 알려 준다.
fn pick_label(selected: usize) -> String {
    if selected == 0 { PICK_LABEL_FOLDER.to_string() } else { format!("고른 {selected}개 보내기") }
}

/// 버튼을 눌렀을 때 보낼 것. 목록에서 고른 것(`selected`)이 있으면 그것(파일과 폴더), 없으면 지금 보고 있는 폴더(`folder`).
/// 지금 폴더가 드라이브 맨 위(C:\)이거나 공유 맨 위면 고르지 않는다(실수로 드라이브를 통째로 보내지 않게).
/// 목록에서 드라이브를 직접 고른 것은 보낸다. 보낼 것이 없으면 빈 목록(버튼을 끈다).
fn pick_choice(selected: &[PathBuf], folder: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for p in selected {
        if p.is_absolute() && !out.iter().any(|q| same_path(q, p)) {
            out.push(p.clone());
        }
    }
    if out.is_empty()
        && let Some(f) = folder
        && f.is_absolute()
        && f.parent().is_some()
    {
        out.push(f.to_path_buf());
    }
    out
}

/// '열기'를 눌렀을 때 Windows가 돌려주는 결과(`results`, 파일만)에, 목록에서 함께 고른 폴더를 더한다.
/// 결과가 모두 목록에서 고른 것(`selected`) 안에 있고 나머지가 모두 폴더일 때만 고른 것 전체를 돌려준다.
/// 아니면(이름을 직접 쳤다, 바로가기라 결과 경로가 다르다, 고른 것을 푼 뒤 눌렀다) None: 결과를 그대로 쓴다.
fn merge_ok(results: &[PathBuf], selected: &[PathBuf], is_dir: impl Fn(&Path) -> bool) -> Option<Vec<PathBuf>> {
    if results.is_empty() || !results.iter().all(|r| selected.iter().any(|s| same_path(s, r))) {
        return None;
    }
    let extra: Vec<&PathBuf> = selected.iter().filter(|s| !results.iter().any(|r| same_path(r, s))).collect();
    if extra.is_empty() || !extra.iter().all(|p| is_dir(p)) {
        return None;
    }
    Some(pick_choice(selected, None))
}

/// 같은 경로인가(Windows 경로는 대소문자를 가리지 않는다).
fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// 붙인 버튼의 결과와, 떼어 낼 때 쓸 번호.
struct PickHook {
    picked: std::rc::Rc<std::cell::RefCell<Option<Vec<PathBuf>>>>,
    cookie: u32,
}

/// 파일 고르기 창에 버튼과 사건 받는 개체를 붙인다. 하나라도 실패하면 None(창은 예전처럼 동작한다).
fn attach_pick(dlg: &windows::Win32::UI::Shell::IFileOpenDialog) -> Option<PickHook> {
    use windows::Win32::UI::Shell::{IFileDialogCustomize, IFileDialogEvents};
    use windows::core::{HSTRING, Interface};
    unsafe {
        let custom: IFileDialogCustomize = dlg.cast().ok()?;
        let picked = std::rc::Rc::new(std::cell::RefCell::new(None));
        let sink: IFileDialogEvents = PickSink { picked: picked.clone() }.into();
        let cookie = dlg.Advise(&sink).ok()?;
        if custom.AddPushButton(PICK_BTN, &HSTRING::from(PICK_LABEL_FOLDER)).is_err() {
            let _ = dlg.Unadvise(cookie);
            return None;
        }
        // '열기' 왼쪽에 둔다. 실패해도 버튼은 창 아래쪽에 보인다.
        let _ = custom.MakeProminent(PICK_BTN);
        Some(PickHook { picked, cookie })
    }
}

fn item_path(item: &windows::Win32::UI::Shell::IShellItem) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::SIGDN_FILESYSPATH;
    unsafe {
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// 항목 묶음에서 파일 시스템 경로가 있는 것만(내 PC 같은 가상 항목은 뺀다).
fn array_paths(arr: &windows::Win32::UI::Shell::IShellItemArray) -> Vec<PathBuf> {
    unsafe {
        let n = arr.GetCount().unwrap_or(0);
        (0..n).filter_map(|i| arr.GetItemAt(i).ok().and_then(|it| item_path(&it))).collect()
    }
}

/// 목록에서 지금 고른 것(파일과 폴더). 없으면 빈 목록.
/// `IFileOpenDialog::GetSelectedItems`는 파일과 폴더를 함께 고르면 폴더를 빼고, 고른 것을 풀어도 이름 칸의 옛 값을 돌려준다.
/// 그래서 창 안의 목록(IFolderView2)에 직접 묻는다. 목록을 못 얻을 때만 GetSelectedItems를 쓴다.
fn view_selection(dlg: &windows::Win32::UI::Shell::IFileOpenDialog) -> Vec<PathBuf> {
    use windows::Win32::UI::Shell::{IFolderView2, IUnknown_QueryService};
    unsafe {
        match IUnknown_QueryService::<_, IFolderView2>(dlg, &SID_SFOLDERVIEW) {
            // 고른 것이 없으면 GetSelection이 오류(요소 없음)를 돌려준다.
            Ok(view) => view.GetSelection(false).map(|a| array_paths(&a)).unwrap_or_default(),
            Err(_) => dlg.GetSelectedItems().map(|a| array_paths(&a)).unwrap_or_default(),
        }
    }
}

/// SID_SFolderView(windows 크레이트에 상수가 없다).
const SID_SFOLDERVIEW: windows::core::GUID = windows::core::GUID::from_u128(0xcde725b0_ccc9_4519_917e_325d72fab4ce);

fn current_folder(dlg: &windows::Win32::UI::Shell::IFileOpenDialog) -> Option<PathBuf> {
    unsafe { dlg.GetFolder().ok().and_then(|f| item_path(&f)) }
}

/// 버튼 글자와 켜짐/꺼짐을 지금 상태에 맞춘다.
fn refresh_pick_button(dlg: &windows::Win32::UI::Shell::IFileOpenDialog) {
    use windows::Win32::UI::Shell::{CDCS_ENABLEDVISIBLE, CDCS_VISIBLE, IFileDialogCustomize};
    use windows::core::{HSTRING, Interface};
    let selected = view_selection(dlg);
    let usable = !pick_choice(&selected, current_folder(dlg).as_deref()).is_empty();
    unsafe {
        let Ok(custom) = dlg.cast::<IFileDialogCustomize>() else { return };
        let _ = custom.SetControlLabel(PICK_BTN, &HSTRING::from(pick_label(selected.len())));
        let _ = custom.SetControlState(PICK_BTN, if usable { CDCS_ENABLEDVISIBLE } else { CDCS_VISIBLE });
    }
}

/// 고르기 창의 사건을 받는다. 창을 붙잡지 않는다(서로 붙잡으면 놓이지 않는다): 창은 부를 때마다 인자로 온다.
#[windows::core::implement(windows::Win32::UI::Shell::IFileDialogEvents, windows::Win32::UI::Shell::IFileDialogControlEvents)]
struct PickSink {
    picked: std::rc::Rc<std::cell::RefCell<Option<Vec<PathBuf>>>>,
}

impl windows::Win32::UI::Shell::IFileDialogEvents_Impl for PickSink_Impl {
    /// '열기'로 닫히기 직전: 함께 고른 폴더가 있으면 고른 것 전체를 결과로 둔다.
    fn OnFileOk(&self, pfd: windows::core::Ref<windows::Win32::UI::Shell::IFileDialog>) -> windows::core::Result<()> {
        use windows::Win32::UI::Shell::IFileOpenDialog;
        use windows::core::Interface;
        let dlg: IFileOpenDialog = pfd.ok()?.cast()?;
        let results = unsafe { dlg.GetResults() }.map(|a| array_paths(&a)).unwrap_or_default();
        *self.picked.borrow_mut() = merge_ok(&results, &view_selection(&dlg), |p| p.is_dir());
        Ok(())
    }
    fn OnFolderChanging(
        &self,
        _pfd: windows::core::Ref<windows::Win32::UI::Shell::IFileDialog>,
        _folder: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnFolderChange(&self, pfd: windows::core::Ref<windows::Win32::UI::Shell::IFileDialog>) -> windows::core::Result<()> {
        use windows::core::Interface;
        if let Ok(dlg) = pfd.ok().and_then(|d| d.cast()) {
            refresh_pick_button(&dlg);
        }
        Ok(())
    }
    fn OnSelectionChange(&self, pfd: windows::core::Ref<windows::Win32::UI::Shell::IFileDialog>) -> windows::core::Result<()> {
        use windows::core::Interface;
        if let Ok(dlg) = pfd.ok().and_then(|d| d.cast()) {
            refresh_pick_button(&dlg);
        }
        Ok(())
    }
    fn OnShareViolation(
        &self,
        _pfd: windows::core::Ref<windows::Win32::UI::Shell::IFileDialog>,
        _item: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>,
    ) -> windows::core::Result<windows::Win32::UI::Shell::FDE_SHAREVIOLATION_RESPONSE> {
        Ok(windows::Win32::UI::Shell::FDESVR_DEFAULT)
    }
    fn OnTypeChange(&self, _pfd: windows::core::Ref<windows::Win32::UI::Shell::IFileDialog>) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnOverwrite(
        &self,
        _pfd: windows::core::Ref<windows::Win32::UI::Shell::IFileDialog>,
        _item: windows::core::Ref<windows::Win32::UI::Shell::IShellItem>,
    ) -> windows::core::Result<windows::Win32::UI::Shell::FDE_OVERWRITE_RESPONSE> {
        Ok(windows::Win32::UI::Shell::FDEOR_DEFAULT)
    }
}

impl windows::Win32::UI::Shell::IFileDialogControlEvents_Impl for PickSink_Impl {
    fn OnItemSelected(
        &self,
        _c: windows::core::Ref<windows::Win32::UI::Shell::IFileDialogCustomize>,
        _ctl: u32,
        _item: u32,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    /// 더한 버튼을 눌렀다: 고른 것(없으면 지금 폴더)을 결과로 두고 창을 닫는다. 보낼 것이 없으면 아무 일도 하지 않는다.
    fn OnButtonClicked(
        &self,
        c: windows::core::Ref<windows::Win32::UI::Shell::IFileDialogCustomize>,
        ctl: u32,
    ) -> windows::core::Result<()> {
        use windows::Win32::Foundation::S_OK;
        use windows::Win32::UI::Shell::IFileOpenDialog;
        use windows::core::Interface;
        if ctl != PICK_BTN {
            return Ok(());
        }
        let dlg: IFileOpenDialog = c.ok()?.cast()?;
        let choice = pick_choice(&view_selection(&dlg), current_folder(&dlg).as_deref());
        if choice.is_empty() {
            return Ok(());
        }
        *self.picked.borrow_mut() = Some(choice);
        // Close 뒤에는 GetResults를 쓸 수 없다(오류). 결과는 picked에서 꺼낸다. Show는 여기 준 값(S_OK)으로 돌아온다.
        unsafe { dlg.Close(S_OK) }
    }
    fn OnCheckButtonToggled(
        &self,
        _c: windows::core::Ref<windows::Win32::UI::Shell::IFileDialogCustomize>,
        _ctl: u32,
        _checked: windows::core::BOOL,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnControlActivating(
        &self,
        _c: windows::core::Ref<windows::Win32::UI::Shell::IFileDialogCustomize>,
        _ctl: u32,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 시험 폴더: SKYLANE_TEST_DIR(없으면 임시 폴더) 아래 `clipfile_test_<이름>_<pid>`.
    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            let base = std::env::var_os("SKYLANE_TEST_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
            let p = base.join(format!("clipfile_test_{tag}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            TestDir(p)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn random_bytes(n: usize, mut seed: u64) -> Vec<u8> {
        let mut v = Vec::with_capacity(n);
        while v.len() < n {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            v.extend_from_slice(&seed.to_le_bytes());
        }
        v.truncate(n);
        v
    }

    /// 보내는 쪽 -> (encode/decode) -> 받는 쪽. 받는 쪽 답장(FileCancel)은 보내는 쪽에 돌려준다.
    fn pump(s: &mut FileSender, r: &mut FileReceiver, budget: usize) -> (Vec<FileEvent>, Vec<Ctrl>, Vec<String>) {
        let mut events = Vec::new();
        let mut replies = Vec::new();
        let mut progress = Vec::new();
        let mut guard = 0;
        while !s.done() {
            guard += 1;
            assert!(guard < 100_000, "끝나지 않음");
            let msgs = s.next_msgs(budget);
            assert!(!msgs.is_empty(), "budget이 있으면 무언가 만든다");
            progress.push(s.progress());
            for m in msgs {
                let bytes = m.encode();
                assert!(bytes.len() <= crate::ctrl::MAX_MSG);
                let m2 = Ctrl::decode(&bytes).unwrap();
                let mut reply = Vec::new();
                events.extend(r.on_msg(&m2, &mut reply));
                for rp in reply {
                    let rp = Ctrl::decode(&rp.encode()).unwrap();
                    if let Ctrl::FileCancel { id } = rp {
                        s.on_cancel(id);
                    }
                    replies.push(rp);
                }
            }
        }
        (events, replies, progress)
    }

    fn part_files(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.to_string_lossy().ends_with(PART_EXT) {
                    out.push(p);
                }
            }
        }
        out
    }

    #[test]
    fn roundtrip_files_and_folders() {
        let t = TestDir::new("roundtrip");
        let src = t.0.join("src");
        let dst = t.0.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let files: Vec<(&str, Vec<u8>)> = vec![
            ("zero.bin", vec![]),
            ("one.bin", vec![0x5a]),
            ("chunk_exact.bin", random_bytes(FILE_CHUNK, 1)),
            ("chunk_minus1.bin", random_bytes(FILE_CHUNK - 1, 2)),
            ("chunk_plus1.bin", random_bytes(FILE_CHUNK + 1, 3)),
            ("chunk_x2.bin", random_bytes(FILE_CHUNK * 2, 4)),
            ("random_5mb.bin", random_bytes(5 * 1024 * 1024, 5)),
            ("한글 이름 파일.txt", "안녕하세요 스카이레인\r\n".as_bytes().to_vec()),
        ];
        for (n, b) in &files {
            fs::write(src.join(n), b).unwrap();
        }
        let folder = src.join("폴더");
        fs::create_dir_all(folder.join("하위/더 깊이")).unwrap();
        fs::create_dir_all(folder.join("빈 폴더")).unwrap();
        fs::create_dir_all(folder.join("비어 있는 하위/빈 안쪽")).unwrap();
        fs::write(folder.join("a.txt"), b"aaa").unwrap();
        fs::write(folder.join("하위/더 깊이/deep.bin"), random_bytes(100_000, 9)).unwrap();
        let empty_top = src.join("빈 최상위");
        fs::create_dir_all(&empty_top).unwrap();

        let mut paths: Vec<PathBuf> = files.iter().map(|(n, _)| src.join(n)).collect();
        paths.push(folder.clone());
        paths.push(empty_top.clone());
        let mut s = FileSender::new(&paths).unwrap();
        let names: Vec<String> = s.items.iter().map(|i| i.name.clone()).collect();
        assert!(names.contains(&"폴더/하위/더 깊이/deep.bin".to_string()), "{names:?}");
        assert!(names.contains(&"폴더/빈 폴더/".to_string()), "{names:?}");
        assert!(names.contains(&"폴더/비어 있는 하위/빈 안쪽/".to_string()), "{names:?}");
        assert!(!names.contains(&"폴더/비어 있는 하위/".to_string()), "안에 빈 폴더가 있으면 그것만: {names:?}");
        assert!(names.contains(&"빈 최상위/".to_string()), "{names:?}");
        let ids: HashSet<u32> = s.items.iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), s.count(), "id는 파일마다 다르다");
        let expected_total: u64 = files.iter().map(|(_, b)| b.len() as u64).sum::<u64>() + 3 + 100_000;
        assert_eq!(s.total_bytes(), expected_total);
        assert_eq!(s.next_msgs(0), vec![], "budget 0이면 아무것도 안 만든다");

        let mut r = FileReceiver::new(&dst);
        let (events, replies, progress) = pump(&mut s, &mut r, 200 * 1024);
        // 거절 없이, 저장한 것마다 저장 알림(FileSaved)만 돌려보낸다.
        assert!(replies.iter().all(|m| matches!(m, Ctrl::FileSaved { .. })), "거절 없음: {replies:?}");
        let saved_n = events.iter().filter(|e| matches!(e, FileEvent::Saved(_))).count();
        assert_eq!(replies.len(), saved_n, "저장 알림 수");
        assert_eq!(saved_n, s.count(), "모든 항목 저장");
        assert_eq!(s.sent_bytes(), expected_total);
        assert!(progress.iter().any(|p| p.starts_with("보내는 중 random_5mb.bin ") && p.contains("% (")), "{progress:?}");
        assert_eq!(s.progress(), format!("보내기 끝 ({}개)", s.count()));
        let failed: Vec<_> = events.iter().filter(|e| matches!(e, FileEvent::Failed { .. })).collect();
        assert!(failed.is_empty(), "{failed:?}");
        let saved = events.iter().filter(|e| matches!(e, FileEvent::Saved(_))).count();
        assert_eq!(saved, s.count(), "파일과 빈 폴더 모두 저장");
        let progress_5mb =
            events.iter().filter(|e| matches!(e, FileEvent::Progress { name, .. } if name == "random_5mb.bin")).count();
        assert!((10..=60).contains(&progress_5mb), "진행 이벤트는 약 2%마다: {progress_5mb}");

        for (n, b) in &files {
            assert_eq!(&fs::read(dst.join(n)).unwrap(), b, "{n} 내용이 같다");
        }
        assert_eq!(fs::read(dst.join("폴더/a.txt")).unwrap(), b"aaa");
        assert_eq!(fs::read(dst.join("폴더/하위/더 깊이/deep.bin")).unwrap(), random_bytes(100_000, 9));
        assert!(dst.join("폴더/빈 폴더").is_dir());
        assert!(dst.join("폴더/비어 있는 하위/빈 안쪽").is_dir());
        assert!(dst.join("빈 최상위").is_dir());
        assert!(part_files(&dst).is_empty(), "임시 파일이 남지 않는다");
        assert_eq!(r.active_count(), 0);

        // 같은 것을 두 번 더 보내면 " (2)", " (3)".
        for n in [2, 3] {
            let mut s2 = FileSender::new(&[src.join("one.bin"), src.join("한글 이름 파일.txt"), folder.clone()]).unwrap();
            let (ev, rp, _) = pump(&mut s2, &mut r, 1 << 20);
            assert!(rp.iter().all(|m| matches!(m, Ctrl::FileSaved { .. })), "{rp:?}");
            let saved: Vec<PathBuf> =
                ev.into_iter().filter_map(|e| if let FileEvent::Saved(p) = e { Some(p) } else { None }).collect();
            assert!(saved.contains(&dst.join(format!("one ({n}).bin"))), "{saved:?}");
            assert!(saved.contains(&dst.join(format!("한글 이름 파일 ({n}).txt"))), "{saved:?}");
            assert!(saved.contains(&dst.join(format!("폴더/a ({n}).txt"))), "{saved:?}");
            assert_eq!(fs::read(dst.join(format!("one ({n}).bin"))).unwrap(), vec![0x5a]);
        }
        assert_eq!(fs::read(dst.join("one.bin")).unwrap(), vec![0x5a], "원래 파일은 덮어쓰지 않는다");
        assert!(part_files(&dst).is_empty());
    }

    #[test]
    fn bad_names_are_refused() {
        let t = TestDir::new("badnames");
        let dst = t.0.join("dst");
        fs::create_dir_all(&dst).unwrap();
        let mut r = FileReceiver::new(&dst);
        let bad = [
            "",
            "/",
            "../x.txt",
            "a/../../x.txt",
            "..",
            "./a",
            "/abs.txt",
            "C:/Windows/x.txt",
            "C:x.txt",
            "a\\..\\b.txt",
            "a//b.txt",
            "con",
            "NUL.txt",
            "폴더/com1.log",
            "lpt9",
            "a:stream",
            "what?.txt",
            "star*.txt",
            "pipe|.txt",
            "quote\".txt",
            "lt<gt>.txt",
            "tab\t.txt",
            "trail.",
            "trail ",
            "//server/share/x",
        ];
        for (i, name) in bad.iter().enumerate() {
            let id = 1000 + i as u32;
            let mut reply = Vec::new();
            let ev = r.on_msg(&Ctrl::FileStart { id, name: name.to_string(), size: 3 }, &mut reply);
            assert_eq!(reply, vec![Ctrl::FileCancel { id }], "{name:?} 거부");
            assert!(matches!(&ev[..], [FileEvent::Failed { .. }]), "{name:?}: {ev:?}");
            // 뒤따르는 조각은 조용히 버린다.
            let mut reply = Vec::new();
            assert!(r.on_msg(&Ctrl::FileData { id, offset: 0, data: b"abc".to_vec() }, &mut reply).is_empty());
            assert!(r.on_msg(&Ctrl::FileEnd { id, ok: true }, &mut reply).is_empty());
            assert!(reply.is_empty());
        }
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 0, "아무것도 만들지 않는다");
        assert!(!t.0.join("x.txt").exists());

        for good in ["폴더/a.txt", ".hidden", "a b.txt", "com10.txt", "console.txt", "이름.tar.gz", "x/"] {
            assert!(check_name(good).is_ok(), "{good:?} 허용");
        }
    }

    #[test]
    fn failures_leave_no_part_files() {
        let t = TestDir::new("failures");
        let dst = t.0.join("dst");
        fs::create_dir_all(&dst).unwrap();
        let mut r = FileReceiver::new(&dst);
        let start = |id: u32, size: u64| Ctrl::FileStart { id, name: format!("f{id}.bin"), size };
        let data = |id: u32, offset: u64, n: usize| Ctrl::FileData { id, offset, data: vec![7; n] };
        let mut reply = Vec::new();

        // 1) offset이 맞지 않음.
        r.on_msg(&start(1, 100), &mut reply);
        assert_eq!(part_files(&dst).len(), 1, "받는 중에는 임시 파일");
        assert!(dst.join(format!("f1.bin{PART_EXT}")).exists());
        r.on_msg(&data(1, 0, 10), &mut reply);
        let ev = r.on_msg(&data(1, 20, 10), &mut reply);
        assert!(matches!(&ev[..], [FileEvent::Failed { .. }]), "{ev:?}");
        assert_eq!(reply, vec![Ctrl::FileCancel { id: 1 }]);
        reply.clear();

        // 2) 크기가 넘침.
        r.on_msg(&start(2, 5), &mut reply);
        let ev = r.on_msg(&data(2, 0, 10), &mut reply);
        assert!(matches!(&ev[..], [FileEvent::Failed { .. }]));
        assert_eq!(reply, vec![Ctrl::FileCancel { id: 2 }]);
        reply.clear();

        // 3) 덜 받고 끝.
        r.on_msg(&start(3, 50), &mut reply);
        r.on_msg(&data(3, 0, 10), &mut reply);
        let ev = r.on_msg(&Ctrl::FileEnd { id: 3, ok: true }, &mut reply);
        assert!(matches!(&ev[..], [FileEvent::Failed { .. }]));

        // 4) 보내는 쪽 읽기 실패.
        r.on_msg(&start(4, 50), &mut reply);
        r.on_msg(&data(4, 0, 10), &mut reply);
        let ev = r.on_msg(&Ctrl::FileEnd { id: 4, ok: false }, &mut reply);
        assert!(matches!(&ev[..], [FileEvent::Failed { .. }]));

        // 5) 보내는 쪽 취소.
        r.on_msg(&start(5, 50), &mut reply);
        r.on_msg(&data(5, 0, 10), &mut reply);
        let ev = r.on_msg(&Ctrl::FileCancel { id: 5 }, &mut reply);
        assert!(matches!(&ev[..], [FileEvent::Failed { .. }]));

        // 6) 받는 쪽 사용자가 취소.
        r.on_msg(&start(6, 50), &mut reply);
        assert_eq!(r.cancel(6), Some(Ctrl::FileCancel { id: 6 }));
        assert!(r.on_msg(&data(6, 0, 10), &mut reply).is_empty(), "취소한 뒤 조각은 버린다");

        assert!(reply.is_empty(), "{reply:?}");
        assert!(part_files(&dst).is_empty(), "임시 파일이 남지 않는다");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 0, "저장된 파일도 없다");

        // 7) 받는 중에 연결이 끊김(받는 쪽 drop).
        r.on_msg(&start(7, 50), &mut reply);
        r.on_msg(&data(7, 0, 10), &mut reply);
        assert_eq!(part_files(&dst).len(), 1);
        drop(r);
        assert!(part_files(&dst).is_empty(), "drop하면 임시 파일을 지운다");
    }

    #[test]
    fn mid_transfer_cancel_and_sender_read_error() {
        let t = TestDir::new("cancel");
        let src = t.0.join("src");
        let dst = t.0.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("big.bin"), random_bytes(1_000_000, 11)).unwrap();
        fs::write(src.join("after.txt"), b"after").unwrap();
        fs::write(src.join("gone.txt"), b"will be removed").unwrap();
        fs::write(src.join("shrink.bin"), random_bytes(200_000, 12)).unwrap();
        let mut s =
            FileSender::new(&[src.join("big.bin"), src.join("gone.txt"), src.join("shrink.bin"), src.join("after.txt")]).unwrap();
        fs::remove_file(src.join("gone.txt")).unwrap();
        fs::write(src.join("shrink.bin"), b"short").unwrap();
        let mut r = FileReceiver::new(&dst);

        // big.bin 일부를 받은 뒤 받는 쪽이 취소.
        let mut big_id = None;
        let mut reply = Vec::new();
        for m in s.next_msgs(300_000) {
            if let Ctrl::FileStart { id, .. } = &m {
                big_id = Some(*id);
            }
            r.on_msg(&m, &mut reply);
        }
        let big_id = big_id.unwrap();
        assert!(s.progress().starts_with("보내는 중 big.bin "), "{}", s.progress());
        assert_eq!(part_files(&dst).len(), 1);
        let c = r.cancel(big_id).unwrap();
        assert!(part_files(&dst).is_empty(), "취소하면 임시 파일을 지운다");
        if let Ctrl::FileCancel { id } = c {
            s.on_cancel(id);
        }
        let (events, replies, _) = pump(&mut s, &mut r, 1 << 20);
        assert!(matches!(&replies[..], [Ctrl::FileSaved { .. }]), "{replies:?}");
        let saved: Vec<PathBuf> =
            events.iter().filter_map(|e| if let FileEvent::Saved(p) = e { Some(p.clone()) } else { None }).collect();
        assert_eq!(saved, vec![dst.join("after.txt")], "취소 뒤 다음 파일은 계속 보낸다");
        let failed: Vec<&str> = events
            .iter()
            .filter_map(|e| if let FileEvent::Failed { name, .. } = e { Some(name.as_str()) } else { None })
            .collect();
        assert_eq!(failed, vec!["gone.txt", "shrink.bin"], "읽기 실패는 FileEnd(ok=false)로 알린다");
        assert!(!dst.join("big.bin").exists());
        assert!(part_files(&dst).is_empty());
        assert!(s.progress().contains("실패"), "{}", s.progress());
    }

    #[test]
    fn sender_cancel_all_notifies_receiver() {
        let t = TestDir::new("cancelall");
        let src = t.0.join("src");
        let dst = t.0.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a.bin"), random_bytes(500_000, 3)).unwrap();
        fs::write(src.join("b.bin"), random_bytes(10, 4)).unwrap();
        let mut s = FileSender::new(&[src.join("a.bin"), src.join("b.bin")]).unwrap();
        let mut r = FileReceiver::new(&dst);
        let mut reply = Vec::new();
        for m in s.next_msgs(100_000) {
            r.on_msg(&m, &mut reply);
        }
        let msgs = s.cancel_all();
        assert_eq!(msgs.len(), 1);
        assert!(s.done());
        for m in msgs {
            let ev = r.on_msg(&m, &mut reply);
            assert!(matches!(&ev[..], [FileEvent::Failed { .. }]));
        }
        assert!(part_files(&dst).is_empty());
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
    }

    #[test]
    fn unique_candidates() {
        let p = Path::new("D:/x/a.tar.gz");
        assert_eq!(candidate(p, 1), PathBuf::from("D:/x/a.tar.gz"));
        assert_eq!(candidate(p, 2), PathBuf::from("D:/x/a.tar (2).gz"));
        assert_eq!(candidate(Path::new("D:/x/README"), 3), PathBuf::from("D:/x/README (3)"));
        assert_eq!(short_name("폴더/하위/a.zip"), "a.zip");
        assert_eq!(short_name("폴더/빈/"), "빈");
    }

    #[test]
    fn desktop_folder_exists() {
        let d = desktop_dir();
        assert!(d.is_absolute() && d.is_dir(), "{}", d.display());
    }

    /// 저장 폴더를 정하지 않으면 바탕화면, 정했으면 그 폴더(없으면 만든다), 못 쓰면 바탕화면과 안내.
    #[test]
    fn save_dir_resolution() {
        let desk = desktop_dir();
        assert_eq!(resolve_save_dir(""), (desk.clone(), None));
        assert_eq!(resolve_save_dir("   "), (desk.clone(), None));
        for bad in ["상대경로", "D:Work", "\\폴더", "C:\\a\\..\\b"] {
            let (d, warn) = resolve_save_dir(bad);
            assert_eq!(d, desk, "{bad}");
            assert!(warn.is_some(), "{bad}");
        }
        let base = std::env::temp_dir().join(format!("skylane-savedir-{}", std::process::id()));
        let want = base.join("새 폴더").join("하위");
        let (d, warn) = resolve_save_dir(&format!(" {} ", want.display()));
        assert_eq!((d.as_path(), warn), (want.as_path(), None));
        assert!(want.is_dir(), "없으면 만든다");
        // 파일이 있는 자리 밑에는 폴더를 만들 수 없다.
        let file = base.join("파일.txt");
        fs::write(&file, b"x").unwrap();
        let (d, warn) = resolve_save_dir(&file.join("안").display().to_string());
        assert_eq!(d, desk);
        assert!(warn.is_some());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn save_dir_settings_roundtrip() {
        set_client_save_dir("  D:\\내 파일  ");
        set_upload_dir("E:\\Work");
        assert_eq!(client_save_dir(), "D:\\내 파일");
        assert_eq!(upload_dir(), "E:\\Work");
        set_client_save_dir("");
        set_upload_dir("");
        assert_eq!((client_save_dir(), upload_dir()), (String::new(), String::new()));
    }

    /// 대화상자 COM 개체를 만들기만 한다(창은 띄우지 않는다).
    #[test]
    #[ignore]
    fn file_dialog_com_creates() {
        let _g = com_sta().expect("단일 스레드 아파트 초기화");
        let dlg = new_dialog(false).expect("파일 대화상자 생성");
        let opts = unsafe { dlg.GetOptions() }.unwrap();
        assert!(opts.0 & windows::Win32::UI::Shell::FOS_ALLOWMULTISELECT.0 != 0);
        let dlg2 = new_dialog(true).expect("폴더 대화상자 생성");
        let opts2 = unsafe { dlg2.GetOptions() }.unwrap();
        assert!(opts2.0 & windows::Win32::UI::Shell::FOS_PICKFOLDERS.0 != 0);
        // 다중 스레드 아파트 스레드에서도 초기화가 실패하는지(대체 경로가 쓰이는 조건) 확인.
        std::thread::spawn(|| {
            use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
            unsafe {
                assert!(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok());
                assert!(com_sta().is_err(), "MTA 스레드에서는 STA 초기화가 실패해야 한다");
                CoUninitialize();
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn pick_button_label() {
        assert_eq!(pick_label(0), "이 폴더 통째로 보내기");
        assert_eq!(pick_label(1), "고른 1개 보내기");
        assert_eq!(pick_label(12), "고른 12개 보내기");
        // 버튼 폭은 처음 글자로 정해진다: 처음 글자가 가장 길어야 한다(네 자리 수까지).
        assert!(pick_label(9999).chars().count() <= PICK_LABEL_FOLDER.chars().count());
    }

    #[test]
    fn pick_choice_rules() {
        let p = |s: &str| PathBuf::from(s);
        let folder = p(r"D:\Work\자료");
        // 고른 것이 있으면 그것만(파일과 폴더 섞여도, 순서 그대로). 지금 폴더는 넣지 않는다.
        let sel = vec![p(r"D:\Work\자료\폴더A"), p(r"D:\Work\자료\a.txt")];
        assert_eq!(pick_choice(&sel, Some(&folder)), sel);
        // 고른 것이 없으면 지금 폴더.
        assert_eq!(pick_choice(&[], Some(&folder)), vec![folder.clone()]);
        // 지금 폴더가 드라이브나 공유의 맨 위면 고르지 않는다.
        assert!(pick_choice(&[], Some(Path::new(r"C:\"))).is_empty());
        assert!(pick_choice(&[], Some(Path::new(r"\\server\share\"))).is_empty());
        assert_eq!(pick_choice(&[], Some(Path::new(r"\\server\share\폴더"))), vec![p(r"\\server\share\폴더")]);
        // 목록에서 드라이브를 직접 고른 것은 보낸다.
        assert_eq!(pick_choice(&[p(r"E:\")], None), vec![p(r"E:\")]);
        // 지금 폴더를 모르면(내 PC 같은 가상 위치) 빈 목록.
        assert!(pick_choice(&[], None).is_empty());
        // 전체 경로가 아닌 것은 빼고, 같은 것은 한 번만(대소문자 무시).
        let odd = vec![p("a.txt"), p(r"D:\x\A.txt"), p(r"d:\X\a.TXT"), p(r"D:\x\b.txt")];
        assert_eq!(pick_choice(&odd, Some(&folder)), vec![p(r"D:\x\A.txt"), p(r"D:\x\b.txt")]);
        // 고른 것이 모두 쓸 수 없으면 지금 폴더.
        assert_eq!(pick_choice(&[p("a.txt")], Some(&folder)), vec![folder.clone()]);
    }

    #[test]
    fn merge_ok_adds_selected_folders() {
        let p = |s: &str| PathBuf::from(s);
        let is_dir = |x: &Path| x.extension().is_none();
        let (a, b, dir) = (p(r"D:\w\a.txt"), p(r"D:\w\b.txt"), p(r"D:\w\폴더A"));
        // 파일과 폴더를 함께 고르고 '열기': 결과에는 파일만 온다. 고른 것 전체로 바꾼다(목록 순서).
        assert_eq!(merge_ok(&[a.clone()], &[dir.clone(), a.clone()], is_dir), Some(vec![dir.clone(), a.clone()]));
        assert_eq!(merge_ok(&[p(r"d:\W\A.TXT")], &[dir.clone(), a.clone()], is_dir), Some(vec![dir.clone(), a.clone()]));
        // 파일만 고른 보통 경우: 그대로.
        assert_eq!(merge_ok(&[a.clone(), b.clone()], &[a.clone(), b.clone()], is_dir), None);
        // 이름 칸에서 파일을 하나 지웠다(남은 것은 파일): 결과 그대로.
        assert_eq!(merge_ok(&[a.clone()], &[a.clone(), b.clone()], is_dir), None);
        // 이름을 직접 쳤거나 바로가기라 결과가 고른 것에 없다: 결과 그대로.
        assert_eq!(merge_ok(&[p(r"D:\other\c.txt")], &[dir.clone(), a.clone()], is_dir), None);
        // 고른 것을 푼 뒤 '열기'(이름 칸에 옛 값이 남아 있다): 결과 그대로.
        assert_eq!(merge_ok(&[a.clone()], &[], is_dir), None);
        assert_eq!(merge_ok(&[], &[dir.clone()], is_dir), None);
    }

    /// 진짜 고르기 창을 띄워 버튼과 '열기'를 눌러 본다. 사용자 화면을 건드리지 않게 보이지 않는 데스크톱에서 띄운다.
    /// 확인하는 것: 버튼이 붙는다, 파일과 폴더를 함께 고르면 둘 다 온다(버튼으로도 '열기'로도), 고르지 않으면 지금 폴더가 온다.
    /// `cargo test --release pick_dialog_real -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn pick_dialog_real() {
        let t = TestDir::new("pickdlg");
        let dir = t.0.join("고르기");
        fs::create_dir_all(dir.join("폴더A")).unwrap();
        fs::write(dir.join("폴더A/in.txt"), b"x").unwrap();
        fs::write(dir.join("a.txt"), b"a").unwrap();
        fs::write(dir.join("b.txt"), b"b").unwrap();
        let (a, b, sub) = (dir.join("a.txt"), dir.join("b.txt"), dir.join("폴더A"));
        let sorted = |mut v: Vec<PathBuf>| {
            v.sort();
            v
        };
        // (고를 이름, 누를 버튼) -> 기대하는 결과
        let got = real_dialog::run(&dir, &["폴더A", "a.txt"], real_dialog::Press::Custom);
        assert_eq!(sorted(got), sorted(vec![a.clone(), sub.clone()]), "버튼: 파일과 폴더 함께");
        let got = real_dialog::run(&dir, &[], real_dialog::Press::Custom);
        assert_eq!(got, vec![dir.clone()], "버튼: 고르지 않으면 지금 폴더");
        let got = real_dialog::run(&dir, &["폴더A"], real_dialog::Press::Custom);
        assert_eq!(got, vec![sub.clone()], "버튼: 폴더 하나");
        let got = real_dialog::run(&dir, &["폴더A", "a.txt"], real_dialog::Press::Open);
        assert_eq!(sorted(got), sorted(vec![a.clone(), sub.clone()]), "열기: 함께 고른 폴더도 온다");
        let got = real_dialog::run(&dir, &["a.txt", "b.txt"], real_dialog::Press::Open);
        assert_eq!(sorted(got), sorted(vec![a.clone(), b.clone()]), "열기: 파일만(예전과 같다)");
        let got = real_dialog::run(&dir, &["a.txt"], real_dialog::Press::Cancel);
        assert!(got.is_empty(), "취소하면 빈 목록");
    }

    /// 진짜 고르기 창을 보이지 않는 데스크톱에서 띄우고, 타이머로 항목을 고르고 버튼을 누른다.
    mod real_dialog {
        use super::super::*;
        use std::cell::RefCell;
        use windows::Win32::Foundation::{E_ABORT, HWND, LPARAM, TRUE};
        use windows::Win32::System::Ole::IOleWindow;
        use windows::Win32::UI::Input::KeyboardAndMouse::SetActiveWindow;
        use windows::Win32::UI::Shell::{
            IFileOpenDialog, IFolderView2, IShellItem, IUnknown_QueryService, SHCreateItemFromParsingName, SVGIO_ALLVIEW,
            SVSI_DESELECTOTHERS, SVSI_SELECT,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            BM_CLICK, EnumChildWindows, GetClassNameW, GetDlgItem, GetWindowTextW, KillTimer, SendMessageW, SetTimer,
        };
        use windows::core::{BOOL, HSTRING, Interface};

        #[derive(Clone, Copy, PartialEq)]
        pub enum Press {
            /// 더한 버튼("고른 N개 보내기" / "이 폴더 통째로 보내기")
            Custom,
            /// '열기'
            Open,
            /// '취소'
            Cancel,
        }

        // 보이지 않는 데스크톱(Cargo.toml에 기능을 더하지 않으려고 직접 선언한다).
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateDesktopW(
                name: *const u16,
                device: *const u16,
                devmode: *const core::ffi::c_void,
                flags: u32,
                access: u32,
                sa: *const core::ffi::c_void,
            ) -> isize;
            fn SetThreadDesktop(desk: isize) -> i32;
            fn CloseDesktop(desk: isize) -> i32;
        }

        struct Plan {
            dlg: IFileOpenDialog,
            names: Vec<String>,
            press: Press,
            ticks: u32,
            selected: bool,
        }
        thread_local! {
            static PLAN: RefCell<Option<Plan>> = const { RefCell::new(None) };
        }

        pub fn run(dir: &Path, names: &[&str], press: Press) -> Vec<PathBuf> {
            let dir = dir.to_path_buf();
            let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
            // 데스크톱은 스레드가 창을 만들기 전에 바꿔야 한다: 새 스레드에서 한다.
            std::thread::spawn(move || unsafe {
                let name: Vec<u16> = format!("skylane_test_pick_{}", std::process::id()).encode_utf16().chain([0]).collect();
                let desk = CreateDesktopW(name.as_ptr(), std::ptr::null(), std::ptr::null(), 0, 0x1000_0000, std::ptr::null());
                assert!(desk != 0, "보이지 않는 데스크톱을 만들지 못함");
                assert!(SetThreadDesktop(desk) != 0, "데스크톱을 바꾸지 못함");
                let out = {
                    let _g = com_sta().expect("단일 스레드 아파트 초기화");
                    let dlg = new_dialog(false).expect("파일 대화상자 생성");
                    let start: IShellItem =
                        SHCreateItemFromParsingName(&HSTRING::from(dir.as_os_str()), None).expect("시작 폴더");
                    dlg.SetFolder(&start).unwrap();
                    PLAN.with(|p| *p.borrow_mut() = Some(Plan { dlg: dlg.clone(), names, press, ticks: 0, selected: false }));
                    let timer = SetTimer(None, 0, 300, Some(tick));
                    let out = show_dialog(&dlg, None);
                    let _ = KillTimer(None, timer);
                    PLAN.with(|p| *p.borrow_mut() = None);
                    out
                };
                CloseDesktop(desk);
                out
            })
            .join()
            .expect("고르기 창 스레드")
        }

        /// 창의 메시지 루프가 부른다(같은 스레드). 목록이 채워지면 고르고, 다음 번에 버튼을 누른다. 6초가 지나면 닫는다.
        unsafe extern "system" fn tick(_h: HWND, _m: u32, _id: usize, _t: u32) {
            PLAN.with(|p| {
                let mut p = p.borrow_mut();
                let Some(plan) = p.as_mut() else { return };
                plan.ticks += 1;
                let Some(hwnd) = plan.dlg.cast::<IOleWindow>().ok().and_then(|w| unsafe { w.GetWindow() }.ok()) else { return };
                if plan.ticks > 20 {
                    let _ = unsafe { plan.dlg.Close(E_ABORT) };
                    return;
                }
                if !plan.selected {
                    plan.selected = select(&plan.dlg, &plan.names);
                    return;
                }
                let target = match plan.press {
                    Press::Custom => {
                        buttons(hwnd).into_iter().find(|(_, t)| t.starts_with("고른") || t.starts_with("이 폴더")).map(|b| b.0)
                    }
                    Press::Open => unsafe { GetDlgItem(Some(hwnd), 1) }.ok(),
                    Press::Cancel => unsafe { GetDlgItem(Some(hwnd), 2) }.ok(),
                };
                let Some(target) = target else { return };
                if plan.press == Press::Custom {
                    let want = pick_label(plan.names.len());
                    let text = buttons(hwnd).into_iter().find(|b| b.0 == target).map(|b| b.1).unwrap_or_default();
                    if text != want {
                        // 고른 것이 아직 버튼 글자에 반영되지 않았다: 다음 번에 다시 본다.
                        return;
                    }
                }
                plan.ticks = 100; // 한 번만 누른다(다시 불리면 닫는다).
                unsafe {
                    let _ = SetActiveWindow(hwnd);
                    SendMessageW(target, BM_CLICK, None, None);
                }
            });
        }

        /// 목록에서 이름이 맞는 것만 고른다. 모두 찾아 골랐으면 true(목록이 아직 덜 채워졌으면 false).
        fn select(dlg: &IFileOpenDialog, names: &[String]) -> bool {
            unsafe {
                let Ok(view) = IUnknown_QueryService::<_, IFolderView2>(dlg, &SID_SFOLDERVIEW) else { return false };
                let n = view.ItemCount(SVGIO_ALLVIEW).unwrap_or(0);
                if n == 0 {
                    return false;
                }
                let mut hits = Vec::new();
                for i in 0..n {
                    let Ok(item) = view.GetItem::<IShellItem>(i) else { continue };
                    let Some(name) = item_path(&item).and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                    else {
                        continue;
                    };
                    if names.contains(&name) {
                        hits.push(i);
                    }
                }
                if hits.len() != names.len() {
                    return false;
                }
                let _ = view.SelectItem(-1, SVSI_DESELECTOTHERS.0 as u32);
                for i in hits {
                    let _ = view.SelectItem(i, SVSI_SELECT.0 as u32);
                }
                true
            }
        }

        /// 창 안의 버튼(핸들, 글자).
        fn buttons(hwnd: HWND) -> Vec<(HWND, String)> {
            unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
                unsafe {
                    let out = &mut *(l.0 as *mut Vec<(HWND, String)>);
                    let mut class = [0u16; 64];
                    let n = GetClassNameW(h, &mut class) as usize;
                    if String::from_utf16_lossy(&class[..n]) == "Button" {
                        let mut text = [0u16; 128];
                        let m = GetWindowTextW(h, &mut text) as usize;
                        out.push((h, String::from_utf16_lossy(&text[..m])));
                    }
                    TRUE
                }
            }
            let mut out: Vec<(HWND, String)> = Vec::new();
            unsafe {
                let _ = EnumChildWindows(Some(hwnd), Some(each), LPARAM(&mut out as *mut _ as isize));
            }
            out
        }
    }
}
