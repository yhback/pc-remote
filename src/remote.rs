//! 클라이언트의 부가 기능: 창(viewer)의 요청을 제어 메시지로 바꿔 보내고, 호스트가 보낸 것(화면 정보, 안내,
//! 클립보드, 파일, 소리)을 처리한다. `ViewerHost`를 구현해 창 루프에서 `tick`으로 돈다.
//!
//! 소리는 창 루프가 메뉴나 창 끌기로 잠깐 멈춰도 끊기지 않게 따로 스레드 하나가 통로에서 꺼내 재생한다.

use crate::audio::AudioPlayer;
use crate::client::ClientChannel;
use crate::clip::{ClipData, ClipWatcher};
use crate::ctrl::Ctrl;
use crate::files::{self, FileEvent, FileReceiver, FileSender};
use crate::proto;
use crate::viewer_api::{ViewerCmd, ViewerHost, ViewerState};
use crate::xfer::{Download, Stopped, Upload};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const FILE_QUEUE_LIMIT: usize = 2 << 20;
const CLIP_POLL: Duration = Duration::from_millis(250);

/// 처음 연결할 때의 선택(설정 화면에서 온다).
#[derive(Clone, Debug)]
pub struct RemotePrefs {
    pub audio: bool,
    pub clipboard_sync: bool,
}

impl Default for RemotePrefs {
    fn default() -> Self {
        RemotePrefs { audio: true, clipboard_sync: true }
    }
}

pub struct RemoteHost {
    ch: Arc<ClientChannel>,
    state: ViewerState,
    notices: Vec<String>,
    clip: Option<ClipWatcher>,
    clip_t: Instant,
    /// 보낼 묶음들(앞의 것부터 하나씩). 끝난 것도 잠깐 남아 진행 카드에 '다 보냈어요'를 보인다.
    uploads: Vec<Upload>,
    receiver: Option<FileReceiver>,
    download: Option<Download>,
    /// 받기를 멈춘 뒤 뒤따라오는 조각을 거른다.
    dl_stopped: Stopped,
    xfer_t: Instant,
    /// '파일 받기'를 누른 때(원격 PC가 답하면 지운다). 옛 버전은 답하지 않아 안내를 띄운다.
    pick_wait: Option<Instant>,
    /// 설정에서 정한 저장 폴더를 못 쓴다고 이미 알렸는지(파일마다 알리지 않는다).
    save_warned: bool,
    host_stats: Option<(u32, u16, u16)>,
    engine: String,
    stats_t: Instant,
    started: bool,
    audio: Arc<AudioPump>,
    audio_thread: Option<JoinHandle<()>>,
}

/// 소리 재생 스레드와 나누는 상태.
#[derive(Default)]
struct AudioPump {
    on: AtomicBool,
    stop: AtomicBool,
    packets: std::sync::atomic::AtomicU64,
    error: Mutex<Option<String>>,
}

impl RemoteHost {
    pub fn new(ch: Arc<ClientChannel>, fps: u8, mbps: u8, prefs: RemotePrefs) -> Self {
        // 시험용(창 없는 시험): 설정 대신 환경 변수로 저장 위치를 정한다.
        if let Ok(d) = std::env::var("SKYLANE_DOWNLOAD_DIR") {
            files::set_client_save_dir(&d);
        }
        if let Ok(d) = std::env::var("SKYLANE_UPLOAD_DIR") {
            files::set_upload_dir(&d);
        }
        let state = ViewerState { audio_on: prefs.audio, clipboard_sync: prefs.clipboard_sync, fps, mbps: mbps as u16, ..Default::default() };
        let audio = Arc::new(AudioPump::default());
        audio.on.store(prefs.audio, Ordering::Relaxed);
        let thread = {
            let (ch, audio) = (ch.clone(), audio.clone());
            std::thread::Builder::new().name("skylane-audio-play".into()).spawn(move || audio_loop(&ch, &audio)).ok()
        };
        let clip = if prefs.clipboard_sync { Some(fresh_watcher()) } else { None };
        RemoteHost {
            ch,
            state,
            notices: Vec::new(),
            clip,
            clip_t: Instant::now(),
            uploads: Vec::new(),
            receiver: None,
            download: None,
            dl_stopped: Stopped::default(),
            xfer_t: Instant::now(),
            pick_wait: None,
            save_warned: false,
            host_stats: None,
            engine: String::new(),
            stats_t: Instant::now(),
            started: false,
            audio,
            audio_thread: thread,
        }
    }

    /// 받은 소리 패킷 수(재생 여부와 상관없이).
    pub fn audio_packets(&self) -> u64 {
        self.audio.packets.load(Ordering::Relaxed)
    }

    fn rel(&self) -> bool {
        self.ch.caps() & proto::CAP_REL != 0
    }

    fn send(&self, m: Ctrl) {
        self.ch.send_ctrl(m.encode());
    }

    fn on_ctrl(&mut self, m: Ctrl) {
        match m {
            Ctrl::HostInfo { monitors, target, engine, audio, audio_ok } => {
                self.state.monitors = monitors;
                self.state.target = Some(target);
                self.state.audio_ok = audio_ok;
                if self.state.audio_on && !audio && !audio_ok {
                    self.state.audio_on = false;
                }
                self.engine = engine;
            }
            Ctrl::Notice(t) => {
                self.pick_wait = None;
                self.notices.push(t)
            }
            Ctrl::HostStats { encode_us, fps, mbps_x10 } => self.host_stats = Some((encode_us, fps, mbps_x10)),
            Ctrl::FolderPicked { path } => {
                self.notices.push(format!("이 PC에서 보낸 파일은 원격 PC의 {path} 폴더에 저장돼요"));
                files::set_upload_dir(&path);
            }
            Ctrl::ClipText(t) => self.set_clip(ClipData::Text(t)),
            Ctrl::ClipImagePng(p) => self.set_clip(ClipData::ImagePng(p)),
            Ctrl::FileCancel { id } => {
                for u in &mut self.uploads {
                    if id == 0 {
                        let _ = u.cancel();
                    } else {
                        u.sender.on_cancel(id);
                    }
                }
                let mut reply = Vec::new();
                if let Some(r) = &mut self.receiver {
                    let ev = r.on_msg(&Ctrl::FileCancel { id }, &mut reply);
                    for e in ev {
                        Download::on_event(&mut self.download, &e, Instant::now());
                    }
                }
            }
            Ctrl::FileSaved { id } => {
                for u in &mut self.uploads {
                    if u.on_saved(id) {
                        break;
                    }
                }
            }
            Ctrl::FileBatch { count, total } => {
                self.pick_wait = None;
                // 원격 PC가 보내기 시작한다(원격에서 고른 파일, 클립보드 파일).
                // 앞 카드가 아직 안 끝났어도 늘 새 카드로 시작한다(`Download::start_batch` 설명 참고).
                self.dl_stopped.clear();
                Download::start_batch(&mut self.download, count, total, Instant::now());
            }
            m @ (Ctrl::FileStart { .. } | Ctrl::FileData { .. } | Ctrl::FileEnd { .. }) => {
                // 받기를 멈춘 뒤 뒤따라온 조각은 저장하지 않는다.
                if !self.dl_stopped.skip(Instant::now()) {
                    self.on_file(&m);
                }
            }
            _ => {}
        }
    }

    fn set_clip(&mut self, d: ClipData) {
        if !self.state.clipboard_sync {
            return;
        }
        if let Some(c) = &mut self.clip {
            if let Err(e) = c.set(&d) {
                self.notices.push(format!("원격 PC에서 복사한 것을 클립보드에 넣지 못했어요: {e:#}"));
            }
        }
    }

    fn on_file(&mut self, m: &Ctrl) {
        // 새 파일이 시작할 때 저장 폴더를 정한다: 설정에서 정한 폴더, 없거나 쓸 수 없으면 바탕화면.
        let dir = if matches!(m, Ctrl::FileStart { .. }) {
            let (dir, warn) = files::resolve_save_dir(&files::client_save_dir());
            if let Some(w) = warn.filter(|_| !self.save_warned) {
                self.save_warned = true;
                self.notices.push(w);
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
            self.ch.send_ctrl(c.encode());
        }
        let now = Instant::now();
        for e in events {
            Download::on_event(&mut self.download, &e, now);
            if let FileEvent::Failed { name, reason } = e {
                self.notices.push(format!("{name}을(를) 받지 못했어요: {reason}"));
            }
        }
    }

    fn pump_files(&mut self) {
        let now = Instant::now();
        let queued = self.ch.queued_bytes();
        // 앞의 묶음이 다 넣어졌으면(저장 알림을 기다리는 중이어도) 다음 묶음을 넣기 시작한다.
        if let Some(u) = self.uploads.iter_mut().find(|u| !u.finished() && !u.sender.done()) {
            if let Some(b) = u.take_batch() {
                self.ch.send_ctrl(b.encode());
            }
            if queued < FILE_QUEUE_LIMIT {
                for m in u.sender.next_msgs(FILE_QUEUE_LIMIT - queued) {
                    self.ch.send_ctrl(m.encode());
                }
            }
        }
        if self.xfer_t.elapsed() >= Duration::from_millis(100) {
            self.xfer_t = now;
            let queued = self.ch.queued_bytes();
            for u in &mut self.uploads {
                u.update(queued, now);
            }
            if let Some(d) = &mut self.download {
                d.update(now);
            }
            self.uploads.retain(|u| !u.expired(now));
            if self.download.as_ref().is_some_and(|d| d.expired(now)) {
                self.download = None;
            }
        }
    }

    fn poll_clipboard(&mut self) {
        if !self.state.clipboard_sync || self.clip_t.elapsed() < CLIP_POLL {
            return;
        }
        self.clip_t = Instant::now();
        let Some(c) = &mut self.clip else { return };
        match c.poll() {
            Some(ClipData::Text(t)) => self.send(Ctrl::ClipText(t)),
            Some(ClipData::ImagePng(p)) => self.send(Ctrl::ClipImagePng(p)),
            // 파일은 경로를 보내도 소용없다. 끌어다 놓기나 메뉴의 '파일 보내기'로 보낸다.
            _ => {}
        }
    }

    fn update_stats(&mut self) {
        if self.stats_t.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.stats_t = Instant::now();
        let line = self.ch.stats_line();
        self.state.stats = match self.host_stats {
            Some((enc, _, _)) if !line.is_empty() => {
                let mut s = format!("{line}  압축 {:.1}ms", enc as f64 / 1000.0);
                if !self.engine.is_empty() {
                    s.push_str("  ");
                    s.push_str(&self.engine);
                }
                s
            }
            // 옛 호스트(신뢰 통로 없음)면 창이 스스로 잰 줄을 보인다.
            _ => String::new(),
        };
        let mut t = Vec::new();
        if let Some(u) = self.uploads.iter().find(|u| !u.finished()) {
            t.push(u.sender.progress());
        }
        if let Some(d) = self.download.as_ref().filter(|d| !d.finished()) {
            let v = d.view();
            t.push(format!("받는 중 {} {}%", v.name, if v.total == 0 { 0 } else { v.done * 100 / v.total }));
        }
        self.state.transfer = t.join("  ");
        if let Some(e) = self.audio.error.lock().unwrap().take() {
            self.notices.push(e);
        }
    }

    fn need_rel(&mut self, what: &str) -> bool {
        if self.rel() {
            return true;
        }
        self.notices
            .push(format!("원격 PC의 Skylane이 옛 버전이라 {what} 기능을 쓸 수 없어요. 원격 PC도 새 버전으로 바꿔 주세요"));
        false
    }
}

fn fresh_watcher() -> ClipWatcher {
    // 연결 전부터 클립보드에 있던 것은 보내지 않는다(바뀔 때만 보낸다).
    let mut w = ClipWatcher::new();
    let _ = w.poll();
    w
}

impl ViewerHost for RemoteHost {
    fn tick(&mut self) {
        if !self.started && self.ch.connected() {
            self.started = true;
            if self.rel() && self.state.audio_on {
                self.send(Ctrl::SetAudio(true));
            }
        }
        while let Some(b) = self.ch.recv_ctrl() {
            if let Ok(m) = Ctrl::decode(&b) {
                self.on_ctrl(m);
            }
        }
        if self.rel() {
            self.pump_files();
            self.poll_clipboard();
        }
        self.update_stats();
        if self.pick_wait.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) {
            self.pick_wait = None;
            self.notices.push("원격 PC가 '파일 받기'에 답하지 않아요. 원격 PC의 Skylane도 새 버전으로 바꿔 주세요".into());
        }
    }

    fn state(&self) -> ViewerState {
        let mut transfers: Vec<_> = self.uploads.iter().map(|u| u.view()).collect();
        transfers.extend(self.download.iter().map(|d| d.view()));
        ViewerState { drop_ok: self.rel(), transfers, upload_dir: files::upload_dir(), ..self.state.clone() }
    }

    fn command(&mut self, cmd: ViewerCmd) {
        match cmd {
            ViewerCmd::SelectTarget { target, .. } => {
                if self.need_rel("모니터 전환") {
                    self.send(Ctrl::SelectTarget(target));
                    self.state.target = Some(target);
                }
            }
            ViewerCmd::SetAudio(on) => {
                if !self.need_rel("소리") {
                    return;
                }
                self.state.audio_on = on;
                self.audio.on.store(on, Ordering::Relaxed);
                self.send(Ctrl::SetAudio(on));
            }
            ViewerCmd::SetQuality { mbps, fps } => {
                if self.need_rel("화질 변경") {
                    self.send(Ctrl::SetQuality { mbps, fps });
                    self.state.mbps = mbps;
                    self.state.fps = fps;
                }
            }
            ViewerCmd::SendSas => {
                if self.need_rel("Ctrl+Alt+Del") {
                    self.send(Ctrl::SendSas);
                }
            }
            ViewerCmd::SendFiles(paths) => {
                if paths.is_empty() || !self.need_rel("파일 보내기") {
                    return;
                }
                match FileSender::new(&paths) {
                    Ok(s) if s.count() == 0 => self.notices.push("보낼 파일이 없어요(빈 폴더예요)".into()),
                    Ok(s) => {
                        // 원격 PC가 이 묶음을 어디에 저장할지(빈 글자면 원격 PC 바탕화면). 파일보다 먼저 가야 한다.
                        self.send(Ctrl::SetSaveDir { path: files::upload_dir() });
                        self.uploads.push(Upload::new(s, Instant::now()));
                    }
                    Err(e) => self.notices.push(format!("파일을 보낼 수 없어요: {e:#}")),
                }
            }
            ViewerCmd::PickRemoteFiles => {
                if self.need_rel("원격 PC에서 파일 받기") {
                    self.send(Ctrl::RequestFilePick);
                    self.pick_wait = Some(Instant::now());
                }
            }
            ViewerCmd::PickRemoteFolder => {
                if self.need_rel("원격 PC 저장 위치 정하기") {
                    self.send(Ctrl::RequestFolderPick);
                    self.notices.push("원격 PC 화면에 폴더 고르기 창을 열었어요. 보낸 파일을 저장할 폴더를 골라 주세요".into());
                }
            }
            ViewerCmd::CancelTransfer { upload } => {
                let now = Instant::now();
                if upload {
                    let mut out = Vec::new();
                    for u in self.uploads.iter_mut().filter(|u| !u.finished()) {
                        out.extend(u.cancel());
                        u.update(0, now);
                    }
                    for m in out {
                        self.send(m);
                    }
                } else if let Some(d) = self.download.as_mut().filter(|d| !d.finished()) {
                    d.cancel(now);
                    self.dl_stopped.stop(now);
                    // 받던 파일을 지우고, 원격 PC가 나머지도 보내지 않게 묶음 전체를 멈춘다(번호 0).
                    let mut out = self.receiver.as_mut().map(|r| r.cancel_all()).unwrap_or_default();
                    out.push(Ctrl::FileCancel { id: 0 });
                    for m in out {
                        self.send(m);
                    }
                }
            }
            ViewerCmd::FetchRemoteClipboardFiles => {
                if self.need_rel("원격 클립보드 파일 받기") {
                    self.send(Ctrl::RequestClipboardFiles);
                }
            }
            ViewerCmd::SetClipboardSync(on) => {
                self.state.clipboard_sync = on;
                self.clip = if on { Some(fresh_watcher()) } else { None };
            }
            ViewerCmd::OpenDownloads => open_folder(files::resolve_save_dir(&files::client_save_dir()).0),
            ViewerCmd::DropOnMonitor(m) => self.send(Ctrl::DropOnMonitor(m)),
        }
    }

    fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }
}

impl Drop for RemoteHost {
    fn drop(&mut self) {
        // 보내던 파일은 상대에게 취소를 알린다(받던 임시 파일은 FileReceiver가 지운다).
        for u in &mut self.uploads {
            for m in u.sender.cancel_all() {
                self.ch.send_ctrl(m.encode());
            }
        }
        self.audio.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.audio_thread.take() {
            let _ = t.join();
        }
    }
}

fn open_folder(dir: PathBuf) {
    let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
}

/// 통로에서 소리 패킷을 꺼내 재생한다. 소리를 끄면 장치를 닫는다.
fn audio_loop(ch: &ClientChannel, pump: &AudioPump) {
    let mut player: Option<AudioPlayer> = None;
    let mut retry: Option<Instant> = None;
    while !pump.stop.load(Ordering::SeqCst) {
        let on = pump.on.load(Ordering::Relaxed);
        let mut got = false;
        while let Some((seq, pkt)) = ch.recv_audio() {
            got = true;
            pump.packets.fetch_add(1, Ordering::Relaxed);
            if !on {
                continue;
            }
            if player.is_none() && retry.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
                match AudioPlayer::start() {
                    Ok(p) => {
                        player = Some(p);
                        retry = None;
                    }
                    Err(e) => {
                        *pump.error.lock().unwrap() = Some(format!("이 PC에서 소리를 재생하지 못했어요: {e:#}"));
                        retry = Some(Instant::now());
                    }
                }
            }
            if let Some(p) = &mut player {
                p.push(seq, &pkt);
            }
        }
        if !on {
            player = None;
        }
        std::thread::sleep(Duration::from_millis(if got { 2 } else { 4 }));
    }
}
