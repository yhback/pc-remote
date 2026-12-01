//! 호스트의 부가 기능: 신뢰 통로로 온 제어 메시지를 처리하고, 소리/클립보드/파일을 보낸다.
//!
//! 호스트가 켜져 있는 동안 스레드 하나로 돈다. 화면 전환과 화질 변경은 전송 루프가 하므로 요청만 넘긴다.

use crate::audio::{self, AudioCapture};
use crate::clip::{ClipData, ClipWatcher};
use crate::ctrl::Ctrl;
use crate::files::{self, FileEvent, FileReceiver, FileSender};
use crate::host::{HostChannel, HostCtl};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 신뢰 통로에 이만큼 넘게 쌓여 있으면 파일 조각을 더 넣지 않는다(영상과 다른 메시지가 밀리지 않게).
const FILE_QUEUE_LIMIT: usize = 2 << 20;
const CLIP_POLL: Duration = Duration::from_millis(250);

pub fn spawn(channel: Arc<HostChannel>, ctl: Arc<HostCtl>, dry: bool) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("skylane-hostside".into())
        .spawn(move || Side::new(channel, dry).run(&ctl))
        .expect("부가 기능 스레드")
}

struct Side {
    ch: Arc<HostChannel>,
    /// 시험 모드: 클립보드를 건드리지 않고, Ctrl+Alt+Del도 실제로 누르지 않는다.
    dry: bool,
    generation: u64,
    clip: Option<ClipWatcher>,
    clip_t: Instant,
    audio_want: bool,
    audio: Option<AudioCapture>,
    audio_retry: Option<Instant>,
    sender: Option<FileSender>,
    receiver: Option<FileReceiver>,
    /// 파일 고르기 창(따로 스레드에서 떠 있다)이 고른 결과를 기다린다.
    pick: Option<std::sync::mpsc::Receiver<Vec<std::path::PathBuf>>>,
    /// 상대가 정해 준 저장 폴더(이 PC 안의 전체 경로, 비면 바탕화면)와, 못 쓴다고 이미 알렸는지.
    save_dir: String,
    save_warned: bool,
    /// 폴더 고르기 창이 고른 결과를 기다린다.
    folder_pick: Option<std::sync::mpsc::Receiver<Option<std::path::PathBuf>>>,
}

impl Side {
    fn new(ch: Arc<HostChannel>, dry: bool) -> Self {
        Side {
            ch,
            dry,
            generation: 0,
            clip: None,
            clip_t: Instant::now(),
            audio_want: false,
            audio: None,
            audio_retry: None,
            sender: None,
            receiver: None,
            pick: None,
            save_dir: String::new(),
            save_warned: false,
            folder_pick: None,
        }
    }

    fn run(mut self, ctl: &HostCtl) {
        while !ctl.stop.load(Ordering::SeqCst) && !crate::STOP.load(Ordering::SeqCst) {
            let cur_gen = self.ch.generation();
            if cur_gen != self.generation {
                self.generation = cur_gen;
                self.reset_peer();
            }
            if !self.ch.connected() {
                if self.audio.take().is_some() {
                    self.ch.set_audio_state(false, audio::has_output_device());
                }
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            let mut busy = false;
            while let Some(bytes) = self.ch.recv_ctrl() {
                busy = true;
                match Ctrl::decode(&bytes) {
                    Ok(m) => self.on_ctrl(m),
                    Err(_) => {} // 모르는 메시지(새 버전 또는 시험용)는 무시한다.
                }
            }
            self.pump_audio();
            self.poll_pick();
            self.poll_folder_pick();
            busy |= self.pump_files();
            self.poll_clipboard();
            std::thread::sleep(Duration::from_millis(if busy { 1 } else { 5 }));
        }
        // 끝날 때 받던 파일의 임시 파일은 FileReceiver가 지운다.
    }

    /// 새 상대: 이전 상대와 하던 일을 모두 정리한다.
    fn reset_peer(&mut self) {
        self.sender = None;
        if let Some(r) = &mut self.receiver {
            r.cancel_all();
        }
        self.audio_want = false;
        self.audio = None;
        // 연결 전부터 클립보드에 있던 것은 보내지 않는다(바뀔 때만 보낸다).
        if !self.dry {
            let mut w = ClipWatcher::new();
            let _ = w.poll();
            self.clip = Some(w);
        }
        self.ch.set_audio_state(false, audio::has_output_device());
    }

    fn send(&self, m: Ctrl) {
        self.ch.send_ctrl(m.encode());
    }

    fn notice(&self, text: impl Into<String>) {
        self.send(Ctrl::Notice(text.into()));
    }

    fn on_ctrl(&mut self, m: Ctrl) {
        match m {
            Ctrl::SelectTarget(t) => self.ch.request_target(t),
            Ctrl::SetQuality { mbps, fps } => self.ch.request_quality(mbps, fps),
            Ctrl::DropOnMonitor(m) => self.ch.request_drop(m),
            Ctrl::SetAudio(on) => {
                self.audio_want = on;
                self.audio_retry = None;
                if !on {
                    self.audio = None;
                    self.ch.set_audio_state(false, audio::has_output_device());
                }
            }
            Ctrl::SendSas => match crate::sas::send_sas(self.dry) {
                Ok(r) => self.notice(r.notice()),
                Err(e) => self.notice(format!("Ctrl+Alt+Del을 보내지 못했어요: {e:#}")),
            },
            Ctrl::RequestClipboardFiles => {
                let data = if self.dry { None } else { self.clip.as_mut().and_then(|c| c.read_now()) };
                match data {
                    Some(ClipData::Files(paths)) if !paths.is_empty() => self.start_send(paths),
                    _ => self.notice("원격 PC 클립보드에 복사된 파일이 없어요(탐색기에서 파일을 복사한 뒤 다시 해 보세요)"),
                }
            }
            Ctrl::ClipText(t) => self.set_clip(ClipData::Text(t)),
            Ctrl::ClipImagePng(p) => self.set_clip(ClipData::ImagePng(p)),
            Ctrl::FileCancel { id } => {
                if let Some(s) = &mut self.sender {
                    if id == 0 {
                        // 상대가 받기를 모두 멈췄다.
                        let _ = s.cancel_all();
                        self.sender = None;
                    } else {
                        s.on_cancel(id);
                    }
                }
                if let Some(r) = &mut self.receiver {
                    let mut reply = Vec::new();
                    let _ = r.on_msg(&Ctrl::FileCancel { id }, &mut reply);
                }
            }
            Ctrl::RequestFilePick => self.open_pick(),
            Ctrl::SetSaveDir { path } => {
                self.save_dir = path.trim().to_string();
                self.save_warned = false;
            }
            Ctrl::RequestFolderPick => self.open_folder_pick(),
            // 상대가 저장을 알렸다(호스트는 진행 표시가 없어서 따로 할 일이 없다).
            Ctrl::FileSaved { .. } => {}
            m @ (Ctrl::FileStart { .. } | Ctrl::FileData { .. } | Ctrl::FileEnd { .. }) => self.on_file(&m),
            // 호스트가 보내는 종류(HostInfo, Notice, HostStats)는 받을 일이 없다.
            _ => {}
        }
    }

    fn set_clip(&mut self, d: ClipData) {
        if self.dry {
            return;
        }
        if let Some(c) = &mut self.clip {
            if let Err(e) = c.set(&d) {
                println!("클립보드에 넣지 못했습니다: {e:#}");
            }
        }
    }

    fn poll_clipboard(&mut self) {
        if self.clip_t.elapsed() < CLIP_POLL {
            return;
        }
        self.clip_t = Instant::now();
        let Some(c) = &mut self.clip else { return };
        match c.poll() {
            Some(ClipData::Text(t)) => self.send(Ctrl::ClipText(t)),
            Some(ClipData::ImagePng(p)) => self.send(Ctrl::ClipImagePng(p)),
            // 파일은 경로가 이 PC 것이라 그대로 보낼 수 없다. 상대가 '원격 클립보드 파일 받기'로 가져간다.
            _ => {}
        }
    }

    fn start_send(&mut self, paths: Vec<std::path::PathBuf>) {
        if self.sender.as_ref().is_some_and(|s| !s.done()) {
            self.notice("이미 파일을 보내는 중이에요. 끝난 뒤 다시 해 주세요");
            return;
        }
        match FileSender::new(&paths) {
            Ok(s) if s.count() == 0 => self.notice("보낼 파일이 없어요(빈 폴더예요)"),
            Ok(s) => {
                self.send(s.batch_msg());
                self.sender = Some(s);
            }
            Err(e) => self.notice(format!("파일을 보낼 수 없어요: {e:#}")),
        }
    }

    fn on_file(&mut self, m: &Ctrl) {
        // 새 파일이 시작할 때 저장 폴더를 정한다: 상대가 정해 준 폴더, 없거나 쓸 수 없으면 바탕화면.
        let dir = if matches!(m, Ctrl::FileStart { .. }) {
            let (dir, warn) = files::resolve_save_dir(&self.save_dir);
            if let Some(w) = warn.filter(|_| !self.save_warned) {
                self.save_warned = true;
                self.notice(format!("원격 PC: {w}"));
            }
            Some(dir)
        } else {
            None
        };
        let r = self.receiver.get_or_insert_with(|| FileReceiver::new(&files::desktop_dir()));
        if let Some(d) = dir {
            r.set_dir(d);
        }
        let mut reply = Vec::new();
        let events = r.on_msg(m, &mut reply);
        for c in reply {
            self.send(c);
        }
        for e in events {
            match e {
                // 다 받은 것은 보낸 쪽 진행 카드가 FileSaved로 보인다(파일마다 안내를 띄우지 않는다).
                FileEvent::Saved(p) => println!("파일 받음: {}", p.display()),
                FileEvent::Failed { name, reason } => self.notice(format!("원격 PC가 {name}을(를) 받지 못했어요: {reason}")),
                _ => {}
            }
        }
    }

    /// 상대가 '파일 받기'를 눌렀다: 이 PC 화면에 고르기 창(파일과 폴더)을 띄운다(상대는 원격 화면으로 고른다).
    fn open_pick(&mut self) {
        if self.pick.is_some() {
            self.notice("원격 PC 화면에 고르기 창이 이미 열려 있어요");
            return;
        }
        if self.sender.as_ref().is_some_and(|s| !s.done()) {
            self.notice("이미 파일을 보내는 중이에요. 끝난 뒤 다시 해 주세요");
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        // 시험용: 대화상자 대신 정해진 파일을 고른 것으로 한다(SKYLANE_TEST_PICK="a;b").
        let test = std::env::var("SKYLANE_TEST_PICK").ok();
        if self.dry && test.is_none() {
            self.notice("시험 모드라 파일 고르기 창을 띄우지 않았어요");
            return;
        }
        std::thread::Builder::new()
            .name("skylane-pick".into())
            .spawn(move || {
                let paths = match test {
                    Some(t) => t.split(';').filter(|s| !s.is_empty()).map(std::path::PathBuf::from).collect(),
                    None => files::pick_files_on_top("상대 PC로 보낼 파일이나 폴더 고르기 - Skylane"),
                };
                let _ = tx.send(paths);
            })
            .ok();
        self.pick = Some(rx);
        self.notice("원격 PC 화면에 고르기 창을 열었어요. 받을 파일이나 폴더를 골라 주세요");
    }

    /// 상대가 '보낸 파일 저장 위치 정하기'를 눌렀다: 이 PC 화면에 폴더 고르기 창을 띄운다(상대는 원격 화면으로 고른다).
    fn open_folder_pick(&mut self) {
        if self.folder_pick.is_some() {
            self.notice("원격 PC 화면에 폴더 고르기 창이 이미 열려 있어요");
            return;
        }
        // 시험용: 대화상자 대신 정해진 폴더를 고른 것으로 한다(SKYLANE_TEST_PICK_FOLDER=경로).
        let test = std::env::var("SKYLANE_TEST_PICK_FOLDER").ok();
        if self.dry && test.is_none() {
            self.notice("시험 모드라 폴더 고르기 창을 띄우지 않았어요");
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("skylane-pick-folder".into())
            .spawn(move || {
                let picked = match test {
                    Some(t) => Some(std::path::PathBuf::from(t)),
                    None => files::pick_folder_on_top("보낸 파일을 저장할 폴더 고르기 - Skylane"),
                };
                let _ = tx.send(picked);
            })
            .ok();
        self.folder_pick = Some(rx);
    }

    fn poll_folder_pick(&mut self) {
        let Some(rx) = &self.folder_pick else { return };
        match rx.try_recv() {
            Ok(picked) => {
                self.folder_pick = None;
                match picked {
                    Some(p) => self.send(Ctrl::FolderPicked { path: p.to_string_lossy().into_owned() }),
                    None => self.notice("폴더 고르기를 취소했어요"),
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(_) => self.folder_pick = None,
        }
    }

    fn poll_pick(&mut self) {
        let Some(rx) = &self.pick else { return };
        match rx.try_recv() {
            Ok(paths) => {
                self.pick = None;
                if paths.is_empty() {
                    self.notice("고르기를 취소했어요");
                } else {
                    self.start_send(paths);
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(_) => self.pick = None,
        }
    }

    /// 파일 조각을 신뢰 통로에 채운다. 보낼 것이 남아 있으면 true.
    fn pump_files(&mut self) -> bool {
        let Some(s) = &mut self.sender else { return false };
        let queued = self.ch.queued_bytes();
        if queued < FILE_QUEUE_LIMIT {
            for m in s.next_msgs(FILE_QUEUE_LIMIT - queued) {
                self.ch.send_ctrl(m.encode());
            }
        }
        if s.done() {
            let skipped = s.skipped().len();
            self.sender = None;
            if skipped > 0 {
                self.notice(format!("파일을 보냈어요(읽지 못한 {skipped}개는 건너뜀)"));
            }
            return false;
        }
        true
    }

    fn pump_audio(&mut self) {
        if !self.audio_want {
            return;
        }
        if self.audio.is_none() {
            if self.audio_retry.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
                return;
            }
            match AudioCapture::start() {
                Ok(a) => {
                    self.audio = Some(a);
                    self.audio_retry = None;
                    self.ch.set_audio_state(true, true);
                }
                Err(e) => {
                    if self.audio_retry.is_none() {
                        self.notice(format!("원격 PC 소리를 켜지 못했어요: {e:#}"));
                        self.ch.set_audio_state(false, false);
                    }
                    self.audio_retry = Some(Instant::now());
                    return;
                }
            }
        }
        if let Some(a) = &mut self.audio {
            while let Some((seq, pkt)) = a.try_recv() {
                self.ch.send_audio(seq, &pkt);
            }
        }
    }
}
