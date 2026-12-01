//! 파일 전송 진행 세기: 보내는 묶음(`Upload`)과 받는 묶음(`Download`)을 따라가며 창에 보일
//! `viewer_api::Transfer`를 만든다. 네트워크는 건드리지 않는다(부르는 쪽이 메시지를 넣고 꺼낸다).
//!
//! - 보내기: 조각을 통로에 넣은 양에서 아직 통로에 남은 양을 빼서 '상대에게 간 양'으로 본다.
//!   받는 쪽이 `FileSaved`로 저장을 알리면 그 파일은 확실히 끝난 것이다. 묶음의 모든 파일이 저장되거나
//!   실패하면 끝난다. 옛 상대(저장 알림을 안 보냄)는 다 넣고 통로가 2초 동안 비어 있으면 끝난 것으로 본다.
//! - 받기: `FileBatch`(파일 수, 전체 크기)로 묶음을 시작하고, 파일 시작/진행/저장/실패 이벤트로 센다.
//!   묶음 알림 없이 파일이 오면(옛 상대, 클립보드 파일) 온 파일만큼 늘려 간다.
//! - 끝난 묶음은 `KEEP_FINISHED` 동안 남아 '다 보냈어요/다 받았어요'를 보인 뒤 사라진다.
//! - 받는 묶음에 `STALLED` 동안 아무 소식이 없으면 더 오지 않는 것으로 보고 끝낸다(카드가 영영 남지 않게).
//! - 받기를 멈춘 뒤 이미 길에 있던 조각은 `Stopped`로 걸러 저장하지 않는다.

use crate::files::{FileEvent, FileSender};
use crate::viewer_api::Transfer;
use std::time::{Duration, Instant};

pub const KEEP_FINISHED: Duration = Duration::from_secs(6);
const LEGACY_IDLE: Duration = Duration::from_secs(2);
/// 받는 묶음에 이만큼 아무 소식(시작, 진행, 저장, 실패)이 없으면 더 오지 않는 것으로 본다.
/// 연결은 응답이 5초 없으면 끊기므로, 이어져 있는데 이만큼 조용하면 보내는 쪽이 그만둔 것이다.
pub const STALLED: Duration = Duration::from_secs(15);
/// 받기를 멈춘 뒤, 길에 있던 조각이 다 지나갔다고 보는 조용한 시간.
const STOP_QUIET: Duration = Duration::from_secs(3);

/// 속도 재기(0.5초마다 새로 재고 부드럽게 섞는다).
#[derive(Debug)]
struct Rate {
    t: Instant,
    last: u64,
    value: f64,
}

impl Rate {
    fn new(now: Instant) -> Self {
        Rate { t: now, last: 0, value: 0.0 }
    }
    fn update(&mut self, done: u64, now: Instant) {
        let dt = now.duration_since(self.t).as_secs_f64();
        if dt < 0.5 {
            return;
        }
        let v = done.saturating_sub(self.last) as f64 / dt;
        self.value = if self.value == 0.0 { v } else { self.value * 0.6 + v * 0.4 };
        self.t = now;
        self.last = done;
    }
}

pub struct Upload {
    pub sender: FileSender,
    confirmed: u64,
    files_ok: usize,
    batch_sent: bool,
    rate: Rate,
    idle_since: Option<Instant>,
    finished_at: Option<Instant>,
    cancelled: bool,
    done: u64,
}

impl Upload {
    pub fn new(sender: FileSender, now: Instant) -> Self {
        Upload {
            sender,
            confirmed: 0,
            files_ok: 0,
            batch_sent: false,
            rate: Rate::new(now),
            idle_since: None,
            finished_at: None,
            cancelled: false,
            done: 0,
        }
    }

    /// 처음 한 번 보낼 묶음 알림.
    pub fn take_batch(&mut self) -> Option<crate::ctrl::Ctrl> {
        if self.batch_sent {
            return None;
        }
        self.batch_sent = true;
        Some(self.sender.batch_msg())
    }

    /// 받는 쪽이 저장을 알렸다. 이 묶음의 파일이면 true.
    pub fn on_saved(&mut self, id: u32) -> bool {
        match self.sender.on_saved(id) {
            Some(size) => {
                self.confirmed += size;
                self.files_ok += 1;
                true
            }
            None => false,
        }
    }

    pub fn cancel(&mut self) -> Vec<crate::ctrl::Ctrl> {
        self.cancelled = true;
        self.sender.cancel_all()
    }

    pub fn finished(&self) -> bool {
        self.finished_at.is_some()
    }

    /// 다 지나서 지워도 되는가.
    pub fn expired(&self, now: Instant) -> bool {
        self.finished_at.is_some_and(|t| now.duration_since(t) >= KEEP_FINISHED)
    }

    /// 상태를 새로 센다. `queued`는 아직 통로에 남은 바이트.
    pub fn update(&mut self, queued: usize, now: Instant) {
        if self.finished_at.is_some() {
            return;
        }
        let total = self.sender.total_bytes();
        let in_flight = self.sender.sent_bytes().saturating_sub(queued as u64);
        self.done = self.confirmed.max(in_flight).min(total);
        self.rate.update(self.done, now);
        let n = self.sender.count();
        let all_put = self.sender.done();
        let accounted = self.files_ok + self.sender.failed_count();
        if self.cancelled || (all_put && accounted >= n) {
            self.finish(now);
            return;
        }
        // 옛 상대: 저장 알림이 하나도 없고, 다 넣었고, 통로가 비었다.
        if all_put && self.files_ok == 0 && queued == 0 {
            let since = *self.idle_since.get_or_insert(now);
            if now.duration_since(since) >= LEGACY_IDLE {
                self.files_ok = n.saturating_sub(self.sender.failed_count());
                self.confirmed = total;
                self.done = total;
                self.finish(now);
            }
        } else {
            self.idle_since = None;
        }
    }

    fn finish(&mut self, now: Instant) {
        if !self.cancelled {
            self.done = self.done.max(self.confirmed);
        }
        self.finished_at = Some(now);
    }

    pub fn view(&self) -> Transfer {
        Transfer {
            upload: true,
            name: self.sender.current_name(),
            done: self.done,
            total: self.sender.total_bytes(),
            files_done: self.files_ok,
            files: self.sender.count(),
            rate: self.rate.value,
            finished: self.finished_at.map(|_| self.sender.count().saturating_sub(self.files_ok)),
            cancelled: self.cancelled,
        }
    }
}

#[derive(Debug)]
pub struct Download {
    name: String,
    total: u64,
    files: usize,
    /// 묶음 알림 없이 시작했다(온 파일만큼 늘린다).
    open: bool,
    saved_bytes: u64,
    cur_size: u64,
    cur_done: u64,
    files_done: usize,
    failed: usize,
    rate: Rate,
    finished_at: Option<Instant>,
    cancelled: bool,
    last_event: Instant,
}

impl Download {
    pub fn batch(count: u32, total: u64, now: Instant) -> Self {
        let mut d = Download::open(now);
        d.open = false;
        d.files = count as usize;
        d.total = total;
        d
    }

    /// 묶음 알림이 왔다: 늘 새 카드로 시작한다.
    ///
    /// 보내는 쪽은 한 번에 한 묶음만 보내고, 앞 묶음의 조각은 이 알림보다 먼저 다 왔다. 그러니 앞 카드가 아직
    /// 안 끝났어도(끝 알림이 빠졌거나 도중에 끊김) 더 올 것이 없다. 앞 카드를 그대로 두면 새 파일이 거기에 섞여
    /// 세어져서, 다 받아도 100%가 되지 못한 채 남는다.
    pub fn start_batch(slot: &mut Option<Download>, count: u32, total: u64, now: Instant) {
        *slot = Some(Download::batch(count, total, now));
    }

    fn open(now: Instant) -> Self {
        Download {
            name: String::new(),
            total: 0,
            files: 0,
            open: true,
            saved_bytes: 0,
            cur_size: 0,
            cur_done: 0,
            files_done: 0,
            failed: 0,
            rate: Rate::new(now),
            finished_at: None,
            cancelled: false,
            last_event: now,
        }
    }

    pub fn finished(&self) -> bool {
        self.finished_at.is_some()
    }

    pub fn expired(&self, now: Instant) -> bool {
        self.finished_at.is_some_and(|t| now.duration_since(t) >= KEEP_FINISHED)
    }

    pub fn cancel(&mut self, now: Instant) {
        self.cancelled = true;
        self.finished_at.get_or_insert(now);
    }

    /// 받기 이벤트를 넣는다. 묶음이 없으면 새로 연다(`slot`이 None일 때).
    pub fn on_event(slot: &mut Option<Download>, e: &FileEvent, now: Instant) {
        if slot.as_ref().is_none_or(|d| d.finished()) {
            if !matches!(e, FileEvent::Started { .. }) {
                return;
            }
            *slot = Some(Download::open(now));
        }
        let Some(d) = slot.as_mut() else { return };
        d.last_event = now;
        match e {
            FileEvent::Started { name, size } => {
                d.name = short(name);
                d.cur_size = *size;
                d.cur_done = 0;
                if d.open {
                    d.files += 1;
                    d.total += size;
                }
            }
            FileEvent::Progress { done, .. } => d.cur_done = *done,
            FileEvent::Saved(p) => {
                // 빈 폴더도 Saved가 온다(Started 없이). 묶음 수에 들어 있으면 센다.
                if p.is_dir() && d.cur_size == 0 && d.cur_done == 0 && d.open {
                    d.files += 1;
                }
                d.saved_bytes += d.cur_size;
                d.cur_size = 0;
                d.cur_done = 0;
                d.files_done += 1;
            }
            FileEvent::Failed { .. } => {
                d.failed += 1;
                d.cur_size = 0;
                d.cur_done = 0;
            }
        }
        if d.files > 0 && d.files_done + d.failed >= d.files {
            d.finished_at = Some(now);
        }
    }

    pub fn update(&mut self, now: Instant) {
        if self.finished_at.is_some() {
            return;
        }
        self.rate.update(self.done(), now);
        // 안전망: 소식이 끊겼다(보내는 쪽이 도중에 그만둠 등). 못 받은 것은 실패로 세고 끝낸다.
        // 이게 없으면 끝 알림이 하나라도 빠질 때 카드가 연결이 끝날 때까지 남는다.
        if now.duration_since(self.last_event) >= STALLED {
            self.finished_at = Some(now);
        }
    }

    fn done(&self) -> u64 {
        let d = self.saved_bytes + self.cur_done;
        if self.total > 0 { d.min(self.total) } else { d }
    }

    pub fn view(&self) -> Transfer {
        Transfer {
            upload: false,
            name: self.name.clone(),
            done: self.done(),
            total: self.total,
            files_done: self.files_done,
            files: self.files,
            rate: self.rate.value,
            finished: self.finished_at.map(|_| self.files.saturating_sub(self.files_done)),
            cancelled: self.cancelled,
        }
    }
}

fn short(name: &str) -> String {
    let t = name.trim_end_matches('/');
    t.rsplit('/').next().unwrap_or(t).to_string()
}

/// 받기를 멈춘 뒤에 오는 파일 조각 거르기.
///
/// 멈춰 달라는 말이 보내는 쪽에 닿기 전에 이미 길에 오른 조각(많으면 몇 MB)이 뒤따라온다.
/// 이것을 그대로 받으면 멈춘 뒤에도 파일이 더 저장되고, 도중에 끊긴 마지막 파일은 끝 알림이 오지 않아
/// 받는 중 카드가 새로 생겨 그대로 남는다. 그래서 다음 묶음 알림이 오거나 `STOP_QUIET` 동안 조용해질 때까지 버린다.
#[derive(Debug, Default)]
pub struct Stopped {
    last: Option<Instant>,
}

impl Stopped {
    /// 사용자가 받기를 멈췄다.
    pub fn stop(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// 새 묶음 알림이 왔다: 멈춘 묶음의 조각은 다 지나갔다.
    pub fn clear(&mut self) {
        self.last = None;
    }

    /// 지금 온 파일 조각을 버려야 하는가.
    pub fn skip(&mut self, now: Instant) -> bool {
        match self.last {
            Some(t) if now.duration_since(t) < STOP_QUIET => {
                self.last = Some(now);
                true
            }
            _ => {
                self.last = None;
                false
            }
        }
    }
}

/// 바이트를 읽기 쉽게(예: "12.3 MB").
pub fn bytes(n: u64) -> String {
    let n = n as f64;
    if n < 1024.0 {
        format!("{n:.0} B")
    } else if n < 1024.0 * 1024.0 {
        format!("{:.0} KB", n / 1024.0)
    } else if n < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB", n / 1048576.0)
    } else {
        format!("{:.2} GB", n / 1073741824.0)
    }
}

/// 남은 시간(예: "12초 남음", "3분 남음"). 속도를 모르면 빈 문자열.
pub fn remaining(left: u64, rate: f64) -> String {
    if rate < 1.0 || left == 0 {
        return String::new();
    }
    let s = (left as f64 / rate).ceil() as u64;
    if s < 60 {
        format!("{s}초 남음")
    } else if s < 3600 {
        format!("{}분 남음", s.div_ceil(60))
    } else {
        format!("{}시간 {}분 남음", s / 3600, (s % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctrl::Ctrl;
    use std::path::PathBuf;

    fn temp_files(tag: &str, sizes: &[usize]) -> (PathBuf, Vec<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("skylane-xfer-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = sizes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let p = dir.join(format!("f{i}.bin"));
                std::fs::write(&p, vec![1u8; *n]).unwrap();
                p
            })
            .collect();
        (dir, paths)
    }

    #[test]
    fn upload_finishes_on_saved_acks() {
        let (dir, paths) = temp_files("ack", &[100_000, 5]);
        let t0 = Instant::now();
        let mut up = Upload::new(FileSender::new(&paths).unwrap(), t0);
        assert!(matches!(up.take_batch(), Some(Ctrl::FileBatch { count: 2, total: 100_005 })));
        assert!(up.take_batch().is_none(), "묶음 알림은 한 번");
        let msgs = up.sender.next_msgs(usize::MAX);
        let ids: Vec<u32> =
            msgs.iter().filter_map(|m| if let Ctrl::FileStart { id, .. } = m { Some(*id) } else { None }).collect();
        // 다 넣었지만 아직 통로에 남아 있다: 끝나지 않았고 진행은 0.
        up.update(100_005, t0);
        assert!(!up.finished());
        assert_eq!(up.view().done, 0);
        // 통로가 비었어도 저장 알림을 기다린다(첫 파일 저장됨).
        assert!(up.on_saved(ids[0]));
        up.update(0, t0 + Duration::from_secs(5));
        assert!(!up.finished(), "두 번째 파일 저장 알림 전");
        assert_eq!(up.view().files_done, 1);
        assert!(up.on_saved(ids[1]));
        assert!(!up.on_saved(9999), "다른 묶음 번호");
        up.update(0, t0 + Duration::from_secs(6));
        let v = up.view();
        assert_eq!((v.finished, v.done, v.total, v.files_done), (Some(0), 100_005, 100_005, 2));
        assert!(!up.expired(t0 + Duration::from_secs(7)));
        assert!(up.expired(t0 + Duration::from_secs(13)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upload_legacy_peer_and_cancel() {
        let (dir, paths) = temp_files("legacy", &[1000]);
        let t0 = Instant::now();
        let mut up = Upload::new(FileSender::new(&paths).unwrap(), t0);
        up.sender.next_msgs(usize::MAX);
        up.update(0, t0);
        assert!(!up.finished());
        up.update(0, t0 + Duration::from_millis(2100));
        assert_eq!(up.view().finished, Some(0), "옛 상대는 통로가 2초 비면 끝");

        let mut up = Upload::new(FileSender::new(&paths).unwrap(), t0);
        up.sender.next_msgs(10);
        let msgs = up.cancel();
        assert!(matches!(&msgs[..], [Ctrl::FileCancel { .. }]));
        up.update(0, t0);
        let v = up.view();
        assert!(v.cancelled && v.finished == Some(1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn download_counts_batch_and_open() {
        let t0 = Instant::now();
        let mut slot = Some(Download::batch(2, 300, t0));
        let ev = |e: FileEvent, s: &mut Option<Download>| Download::on_event(s, &e, t0);
        ev(FileEvent::Started { name: "폴더/a.bin".into(), size: 100 }, &mut slot);
        ev(FileEvent::Progress { name: "폴더/a.bin".into(), done: 40, size: 100 }, &mut slot);
        let v = slot.as_ref().unwrap().view();
        assert_eq!((v.name.as_str(), v.done, v.total, v.files), ("a.bin", 40, 300, 2));
        ev(FileEvent::Saved(PathBuf::from("C:/없는/a.bin")), &mut slot);
        ev(FileEvent::Started { name: "b.bin".into(), size: 200 }, &mut slot);
        ev(FileEvent::Failed { name: "b.bin".into(), reason: "x".into() }, &mut slot);
        let v = slot.as_ref().unwrap().view();
        assert_eq!((v.done, v.files_done, v.finished), (100, 1, Some(1)));

        // 묶음 알림 없이(클립보드 파일, 옛 상대) 오면 온 만큼 센다.
        let mut slot = None;
        Download::on_event(&mut slot, &FileEvent::Progress { name: "x".into(), done: 1, size: 2 }, t0);
        assert!(slot.is_none(), "시작 전 진행은 무시");
        Download::on_event(&mut slot, &FileEvent::Started { name: "x".into(), size: 10 }, t0);
        Download::on_event(&mut slot, &FileEvent::Saved(PathBuf::from("C:/없는/x")), t0);
        let v = slot.as_ref().unwrap().view();
        assert_eq!((v.files, v.files_done, v.total, v.finished), (1, 1, 10, Some(0)));
    }

    /// 사용자 보고(파일은 다 받았는데 카드가 75%쯤에서 멈춰 남음): 끝나지 못한 앞 카드가 남아 있을 때
    /// 새 묶음이 와도 새 카드로 시작해 100%로 끝나야 한다.
    #[test]
    fn new_batch_replaces_unfinished_card() {
        let t0 = Instant::now();
        let ev = |e: FileEvent, s: &mut Option<Download>| Download::on_event(s, &e, t0);
        // 앞 받기를 멈춘 뒤 뒤따라온 파일 하나가 시작만 하고 끝나지 않아 남은 카드(0/1).
        let mut slot = None;
        ev(FileEvent::Started { name: "four_3.png".into(), size: 3_000_000 }, &mut slot);
        ev(FileEvent::Progress { name: "four_3.png".into(), done: 1_671_168, size: 3_000_000 }, &mut slot);
        assert_eq!(slot.as_ref().unwrap().view().finished, None);
        // 다시 받기: 3MB 파일 네 개.
        Download::start_batch(&mut slot, 4, 12_000_000, t0);
        for i in 0..4 {
            ev(FileEvent::Started { name: format!("four_{i}.png"), size: 3_000_000 }, &mut slot);
            ev(FileEvent::Saved(PathBuf::from(format!("C:/없는/four_{i}.png"))), &mut slot);
        }
        let v = slot.as_ref().unwrap().view();
        // 고치기 전에는 앞 카드에 섞여 4/5개, 12MB/15MB(80%)에서 끝나지 않았다.
        assert_eq!((v.files_done, v.files, v.done, v.total, v.finished), (4, 4, 12_000_000, 12_000_000, Some(0)));
    }

    /// 소식이 끊긴 받기 카드는 영영 남지 않는다(끝 알림이 빠져도 `STALLED` 뒤 끝나고 사라진다).
    #[test]
    fn download_stalled_card_ends() {
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        let mut slot = Some(Download::batch(4, 400, t0));
        let at = |s: u64, e: FileEvent, slot: &mut Option<Download>| Download::on_event(slot, &e, t0 + sec(s));
        for i in 0..3 {
            at(i, FileEvent::Started { name: format!("{i}.png"), size: 100 }, &mut slot);
            at(i, FileEvent::Saved(PathBuf::from(format!("C:/없는/{i}.png"))), &mut slot);
        }
        // 넷째 파일은 시작만 하고 끝 알림이 오지 않는다(보내는 쪽이 도중에 그만둠): 75%에서 멈춘다.
        at(3, FileEvent::Started { name: "3.png".into(), size: 100 }, &mut slot);
        let d = slot.as_mut().unwrap();
        d.update(t0 + sec(3) + STALLED - Duration::from_millis(1));
        let v = d.view();
        assert_eq!((v.done, v.total, v.files_done, v.finished), (300, 400, 3, None), "아직 기다린다");
        d.update(t0 + sec(3) + STALLED);
        let v = d.view();
        assert_eq!((v.done, v.files_done, v.finished), (300, 3, Some(1)), "못 받은 1개로 끝난다");
        assert!(!d.expired(t0 + sec(3) + STALLED + sec(5)));
        assert!(d.expired(t0 + sec(3) + STALLED + KEEP_FINISHED), "끝난 뒤에는 다른 카드처럼 사라진다");

        // 소식이 계속 오면(큰 파일을 천천히 받는 중) 끝내지 않는다.
        let mut slot = Some(Download::batch(1, 1000, t0));
        at(0, FileEvent::Started { name: "big.png".into(), size: 1000 }, &mut slot);
        for s in 1..60 {
            at(s, FileEvent::Progress { name: "big.png".into(), done: s * 10, size: 1000 }, &mut slot);
            slot.as_mut().unwrap().update(t0 + sec(s) + Duration::from_millis(900));
        }
        assert_eq!(slot.as_ref().unwrap().view().finished, None);
    }

    /// 받기를 멈춘 뒤 뒤따라온 조각은 버리고, 다음 묶음이나 조용해진 뒤의 파일은 받는다.
    #[test]
    fn stopped_skips_leftovers_until_next_batch() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut st = Stopped::default();
        assert!(!st.skip(t0), "멈춘 적이 없으면 받는다");
        st.stop(t0);
        assert!(st.skip(t0 + ms(10)));
        // 조각이 이어서 오는 동안은 멈춘 지 오래돼도 계속 버린다(느린 연결).
        for i in 1..10 {
            assert!(st.skip(t0 + ms(10) + STOP_QUIET * i - ms(1) * i), "{i}");
        }
        // 다음 묶음 알림이 오면 곧바로 받는다.
        st.clear();
        assert!(!st.skip(t0 + ms(20)));
        // 묶음 알림이 없는 상대(옛 버전): 조용해진 뒤에 오는 파일은 받는다.
        st.stop(t0);
        assert!(st.skip(t0 + ms(100)));
        assert!(!st.skip(t0 + ms(100) + STOP_QUIET));
        assert!(!st.skip(t0 + ms(101) + STOP_QUIET), "한 번 풀리면 계속 받는다");
    }

    #[test]
    fn readable_sizes_and_time() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(5 * 1048576 + 300_000), "5.3 MB");
        assert_eq!(remaining(100, 10.0), "10초 남음");
        assert_eq!(remaining(1000, 10.0), "2분 남음");
        assert_eq!(remaining(100, 0.0), "");
    }
}
