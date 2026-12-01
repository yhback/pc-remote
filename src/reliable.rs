#![allow(dead_code)]
//! 신뢰 통로: 암호화된 세션 위에서 순서와 도착을 보장하는 메시지 통로(제어, 클립보드, 파일).
//!
//! 약속(담당: 전송 작업):
//! - `Reliable::send(msg)`: 메시지(최대 ctrl::MAX_MSG) 하나를 줄에 넣는다. 받는 쪽에는 같은 메시지가 같은 순서로 한 번씩 나온다.
//! - `Reliable::poll(now, rtt, out)`: 보낼 패킷(K_REL, K_REL_ACK로 시작하는 평문)을 `out`에 넘긴다. 부르는 쪽이 봉인해 보낸다.
//!   혼잡을 피하려고 창(window)과 속도 상한을 지킨다. 자주(1~5ms마다) 불러야 한다.
//! - `Reliable::on_packet(plain, now)`: K_REL/K_REL_ACK 평문을 넣는다. 다른 종류면 false.
//! - `Reliable::recv()`: 완성된 메시지를 순서대로 꺼낸다.
//! - `queued_bytes()`: 아직 확인받지 못했거나 보내지 않은 바이트(파일 보내는 쪽이 이것을 보고 속도를 맞춘다).
//!
//! 방식: 메시지를 조각(최대 SEG바이트)으로 나눠 조각마다 순번을 붙이고, 마지막 조각에 '끝' 표시를 한다.
//! 큰 메시지(10MB 이상도)는 보낼 때 조금씩 조각내므로 한꺼번에 복사하지 않는다.
//! 받는 쪽은 누적 확인(여기까지 다 받음)과 선택 확인(그 뒤에 띄엄띄엄 받은 구간)을 보낸다.
//! 보내는 쪽은 확인이 없으면 왕복 시간 기준으로 다시 보내고, 뒤 조각이 먼저 확인되면 빠진 조각을 일찍 다시 보낸다.
//! 혼잡 창은 TCP처럼 늘리고(느린 시작, 그다음 왕복마다 2조각씩), 잃으면 3/4로 줄인다(왕복 시간이 늘지 않았으면 0.9배). 그 위에 속도 상한(기본 약 8.5MB/s)을 둬서
//! 파일 전송이 영상보다 앞서 회선을 다 차지하지 않게 한다.
//! 한계: 순번은 u32라서 한 연결에서 약 4.7TB를 넘게 보내면 안 된다.

use crate::proto::{K_REL, K_REL_ACK};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

/// 조각 하나의 최대 내용 크기. 헤더, 암호화, 중계 헤더를 더해도 1200바이트 아래다.
pub const SEG: usize = 1100;
/// [K_REL][순번 u32][표시 u8]
const HDR: usize = 6;
const FLAG_END: u8 = 1;
/// 기본 속도 상한(바이트/초). 8.5MB/s(약 68Mbps): 파일 내용으로는 초당 약 8MB가 나간다.
pub const DEFAULT_RATE: u64 = 8_500_000;
/// 한꺼번에 보내 놓고 확인을 기다릴 수 있는 조각 수. 상한 속도에서 왕복 약 250ms까지 회선을 채운다(2048 * 1100B).
const MAX_WINDOW: usize = 2048;
const INIT_CWND: f64 = 32.0;
const MIN_CWND: f64 = 8.0;
/// 잃었을 때 창을 줄이는 비율. 인터넷의 손실은 대개 혼잡이 아니라 우연이라 TCP(0.5)보다 덜 줄인다.
const LOSS_CUT: f64 = 0.75;
/// 왕복 시간이 가장 짧았을 때와 비슷하면(길에 줄이 서 있지 않으면) 우연한 손실로 보고 조금만 줄인다.
const RANDOM_LOSS_CUT: f64 = 0.9;
/// 받는 쪽이 앞당겨 보관하는 최대 조각 수(그보다 먼 조각은 버린다. 보내는 쪽 창보다 크다).
const MAX_AHEAD: u32 = 8192;
const MAX_SACK: usize = 64;
/// 받는 메시지 하나의 최대 크기. 넘으면 버린다(망가진 상대를 막는다).
const MAX_MSG: usize = crate::ctrl::MAX_MSG + 1024;

struct Seg {
    pkt: Vec<u8>,
    sent: Instant,
    tries: u32,
}

pub struct Reliable {
    // ---- 보내는 쪽 ----
    queue: VecDeque<Vec<u8>>,
    /// 줄 맨 앞 메시지에서 이미 조각으로 만든 바이트 수.
    q_off: usize,
    queued: usize,
    next_seq: u32,
    inflight: BTreeMap<u32, Seg>,
    inflight_bytes: usize,
    /// 선택 확인으로 받은 것이 알려진 가장 큰 순번.
    high_sack: Option<u32>,
    cwnd: f64,
    ssthresh: f64,
    /// 창을 마지막으로 줄인 시각(한 왕복에 한 번만 줄인다).
    last_cut: Option<Instant>,
    rate: f64,
    tokens: f64,
    last_refill: Option<Instant>,
    /// 확인에서 잰 왕복 시간과 그 흔들림(평균 편차). 있으면 이것을 먼저 쓴다(확인 지연까지 들어 있어 더 맞다).
    srtt: Option<Duration>,
    rttvar: Duration,
    min_rtt: Option<Duration>,
    // ---- 받는 쪽 ----
    rcv_next: u32,
    ooo: BTreeMap<u32, (u8, Vec<u8>)>,
    partial: Vec<u8>,
    partial_bad: bool,
    ready: VecDeque<Vec<u8>>,
    ack_due: bool,
    // ---- 통계 ----
    pub retransmits: u64,
    pub sent_segments: u64,
}

impl Default for Reliable {
    fn default() -> Self {
        Reliable {
            queue: VecDeque::new(),
            q_off: 0,
            queued: 0,
            next_seq: 0,
            inflight: BTreeMap::new(),
            inflight_bytes: 0,
            high_sack: None,
            cwnd: INIT_CWND,
            ssthresh: MAX_WINDOW as f64,
            last_cut: None,
            rate: DEFAULT_RATE as f64,
            tokens: 0.0,
            last_refill: None,
            srtt: None,
            rttvar: Duration::ZERO,
            min_rtt: None,
            rcv_next: 0,
            ooo: BTreeMap::new(),
            partial: Vec::new(),
            partial_bad: false,
            ready: VecDeque::new(),
            ack_due: false,
            retransmits: 0,
            sent_segments: 0,
        }
    }
}

impl Reliable {
    pub fn send(&mut self, msg: Vec<u8>) {
        self.queued += msg.len();
        self.queue.push_back(msg);
    }

    /// 속도 상한(바이트/초)을 바꾼다. 0이면 기본값.
    pub fn set_rate(&mut self, bytes_per_sec: u64) {
        self.rate = if bytes_per_sec == 0 { DEFAULT_RATE } else { bytes_per_sec.max(16 * 1024) } as f64;
    }

    pub fn queued_bytes(&self) -> usize {
        self.queued + self.inflight_bytes
    }

    pub fn recv(&mut self) -> Option<Vec<u8>> {
        self.ready.pop_front()
    }

    /// 확인에서 잰 왕복 시간.
    pub fn srtt(&self) -> Option<Duration> {
        self.srtt
    }

    pub fn poll(&mut self, now: Instant, rtt: Option<Duration>, out: &mut dyn FnMut(&[u8])) {
        if self.ack_due {
            self.ack_due = false;
            out(&self.ack_packet());
        }
        // 왕복 시간: 확인으로 잰 값, 없으면 부르는 쪽이 준 값, 그것도 없으면 100ms.
        let (rtt, var) = match self.srtt {
            Some(s) => (s, self.rttvar),
            None => {
                let r = rtt.unwrap_or(Duration::from_millis(100));
                (r, r / 2)
            }
        };
        let rtt = rtt.max(Duration::from_micros(200));
        // 속도 상한: 토큰을 채운다(10ms 분량까지 몰아 보낼 수 있다).
        let dt = self.last_refill.map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f64());
        self.last_refill = Some(now);
        let burst = (self.rate * 0.01).max(8.0 * (SEG + HDR) as f64);
        self.tokens = (self.tokens + self.rate * dt).min(burst);
        if self.inflight.is_empty() && self.queue.is_empty() {
            return;
        }

        // 다시 보내기: 확인이 오래 없거나, 뒤 조각이 먼저 확인됐는데 이것만 빠진 경우.
        // 길이 흔들려 순서가 바뀐 것을 잃은 것으로 오해하지 않게 흔들림만큼 여유를 둔다.
        let rto = (rtt + var * 4 + Duration::from_millis(10)).max(Duration::from_millis(25));
        let fast = rtt + var * 3 + Duration::from_millis(3);
        let mut lost_any = false;
        for (&seq, seg) in self.inflight.iter_mut() {
            if self.tokens <= 0.0 {
                break;
            }
            let wait = if self.high_sack.is_some_and(|h| (h.wrapping_sub(seq) as i32) > 0) && seg.tries == 1 {
                fast
            } else {
                (rto * (1u32 << (seg.tries - 1).min(6))).min(Duration::from_secs(2))
            };
            if now.saturating_duration_since(seg.sent) < wait {
                continue;
            }
            out(&seg.pkt);
            self.tokens -= seg.pkt.len() as f64;
            seg.sent = now;
            seg.tries += 1;
            self.retransmits += 1;
            lost_any = true;
        }
        if lost_any && self.last_cut.is_none_or(|t| now.saturating_duration_since(t) >= rtt) {
            // 잃었다: 혼잡 창을 줄인다. 왕복 시간이 늘지 않았으면(줄 서는 곳이 없으면) 조금만 줄인다.
            let queued = match (self.srtt, self.min_rtt) {
                (Some(s), Some(m)) => s > m + m / 4 + Duration::from_millis(3),
                _ => true,
            };
            let cut = if queued { LOSS_CUT } else { RANDOM_LOSS_CUT };
            self.ssthresh = (self.cwnd * cut).max(MIN_CWND);
            self.cwnd = self.ssthresh;
            self.last_cut = Some(now);
        }

        // 새 조각 보내기.
        while self.tokens > 0.0 && !self.queue.is_empty() {
            let window = (self.cwnd as usize).clamp(MIN_CWND as usize, MAX_WINDOW);
            if self.inflight.len() >= window {
                break;
            }
            // 받는 쪽이 보관할 수 있는 범위를 넘지 않는다.
            if self.inflight.keys().next().is_some_and(|&first| self.next_seq.wrapping_sub(first) >= MAX_AHEAD - 1) {
                break;
            }
            let msg = self.queue.front().unwrap();
            let n = (msg.len() - self.q_off).min(SEG);
            let end = self.q_off + n == msg.len();
            let mut pkt = Vec::with_capacity(HDR + n);
            pkt.push(K_REL);
            pkt.extend_from_slice(&self.next_seq.to_le_bytes());
            pkt.push(if end { FLAG_END } else { 0 });
            pkt.extend_from_slice(&msg[self.q_off..self.q_off + n]);
            if end {
                self.queue.pop_front();
                self.q_off = 0;
            } else {
                self.q_off += n;
            }
            self.queued -= n;
            out(&pkt);
            self.tokens -= pkt.len() as f64;
            self.inflight_bytes += n;
            self.inflight.insert(self.next_seq, Seg { pkt, sent: now, tries: 1 });
            self.next_seq = self.next_seq.wrapping_add(1);
            self.sent_segments += 1;
        }
    }

    pub fn on_packet(&mut self, plain: &[u8], now: Instant) -> bool {
        match plain.first() {
            Some(&K_REL) if plain.len() >= HDR => {
                self.on_data(plain);
                true
            }
            Some(&K_REL_ACK) if plain.len() >= 6 => {
                self.on_ack(plain, now);
                true
            }
            Some(&K_REL) | Some(&K_REL_ACK) => true,
            _ => false,
        }
    }

    fn on_data(&mut self, plain: &[u8]) {
        self.ack_due = true;
        let seq = u32::from_le_bytes(plain[1..5].try_into().unwrap());
        if seq.wrapping_sub(self.rcv_next) >= MAX_AHEAD {
            // 이미 받은 것(다시 온 것)이거나 너무 멀다. 확인만 다시 보낸다.
            return;
        }
        self.ooo.entry(seq).or_insert_with(|| (plain[5], plain[HDR..].to_vec()));
        while let Some((flags, data)) = self.ooo.remove(&self.rcv_next) {
            self.rcv_next = self.rcv_next.wrapping_add(1);
            let end = flags & FLAG_END != 0;
            if self.partial.is_empty() && !self.partial_bad && end {
                // 조각 하나짜리 메시지는 복사 없이 바로 넘긴다.
                self.ready.push_back(data);
                continue;
            }
            if !self.partial_bad {
                if self.partial.len() + data.len() > MAX_MSG {
                    self.partial_bad = true;
                    self.partial = Vec::new();
                } else {
                    self.partial.extend_from_slice(&data);
                }
            }
            if end {
                let msg = std::mem::take(&mut self.partial);
                if !std::mem::take(&mut self.partial_bad) {
                    self.ready.push_back(msg);
                }
            }
        }
    }

    /// [K_REL_ACK][다음에 기다리는 순번 u32][구간 수 u8][(시작 u32, 끝 u32 미포함) * 구간 수]
    fn ack_packet(&self) -> Vec<u8> {
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for &s in self.ooo.keys() {
            match ranges.last_mut() {
                Some((_, end)) if *end == s => *end = s.wrapping_add(1),
                _ => {
                    if ranges.len() == MAX_SACK {
                        break;
                    }
                    ranges.push((s, s.wrapping_add(1)));
                }
            }
        }
        let mut pkt = Vec::with_capacity(6 + ranges.len() * 8);
        pkt.push(K_REL_ACK);
        pkt.extend_from_slice(&self.rcv_next.to_le_bytes());
        pkt.push(ranges.len() as u8);
        for (a, b) in ranges {
            pkt.extend_from_slice(&a.to_le_bytes());
            pkt.extend_from_slice(&b.to_le_bytes());
        }
        pkt
    }

    fn on_ack(&mut self, plain: &[u8], now: Instant) {
        let cum = u32::from_le_bytes(plain[1..5].try_into().unwrap());
        // 보낸 적 없는 순번까지 확인하면 이상한 패킷이다.
        if (cum.wrapping_sub(self.next_seq) as i32) > 0 {
            return;
        }
        let mut acked = Vec::new();
        while let Some((&seq, _)) = self.inflight.first_key_value() {
            if (cum.wrapping_sub(seq) as i32) <= 0 {
                break;
            }
            acked.push(self.inflight.remove(&seq).unwrap());
        }
        let n = plain[5] as usize;
        for r in plain[6..].chunks_exact(8).take(n) {
            let a = u32::from_le_bytes(r[..4].try_into().unwrap());
            let b = u32::from_le_bytes(r[4..].try_into().unwrap());
            if b.wrapping_sub(a) > MAX_AHEAD || (b.wrapping_sub(self.next_seq) as i32) > 0 {
                continue;
            }
            let mut s = a;
            while s != b {
                if let Some(seg) = self.inflight.remove(&s) {
                    acked.push(seg);
                }
                s = s.wrapping_add(1);
            }
            let top = b.wrapping_sub(1);
            if self.high_sack.is_none_or(|h| (top.wrapping_sub(h) as i32) > 0) {
                self.high_sack = Some(top);
            }
        }
        for seg in &acked {
            self.inflight_bytes -= seg.pkt.len() - HDR;
            // 한 번만 보낸 조각으로 왕복 시간을 잰다(다시 보낸 것은 어느 쪽 확인인지 모른다).
            if seg.tries == 1 {
                let sample = now.saturating_duration_since(seg.sent);
                self.min_rtt = Some(self.min_rtt.map_or(sample, |m| m.min(sample)));
                match self.srtt {
                    Some(s) => {
                        let diff = if s > sample { s - sample } else { sample - s };
                        self.rttvar = (self.rttvar * 3 + diff) / 4;
                        self.srtt = Some((s * 7 + sample) / 8);
                    }
                    None => {
                        self.srtt = Some(sample);
                        self.rttvar = sample / 2;
                    }
                }
            }
            self.cwnd += if self.cwnd < self.ssthresh { 1.0 } else { 2.0 / self.cwnd };
        }
        self.cwnd = self.cwnd.min(MAX_WINDOW as f64);
        if self.inflight.is_empty() {
            self.high_sack = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn chance(&mut self, p: f64) -> bool {
            (self.next() % 1_000_000) as f64 / 1e6 < p
        }
    }

    /// 손실, 순서 뒤섞임, 중복이 있는 길을 흉내 낸다. (도착 시각 마이크로초, 패킷)
    #[derive(Default)]
    struct Wire {
        q: Vec<(u64, Vec<u8>)>,
    }

    impl Wire {
        fn put(&mut self, rng: &mut Rng, t: u64, pkt: &[u8], loss: f64) {
            if rng.chance(loss) {
                return;
            }
            // 지연 10~30ms(뒤섞임), 5%는 한 번 더 온다.
            let copies = if rng.chance(0.05) { 2 } else { 1 };
            for _ in 0..copies {
                self.q.push((t + 10_000 + rng.next() % 20_000, pkt.to_vec()));
            }
        }
        fn take(&mut self, t: u64) -> Vec<Vec<u8>> {
            let (now, later): (Vec<_>, Vec<_>) = self.q.drain(..).partition(|(at, _)| *at <= t);
            self.q = later;
            now.into_iter().map(|(_, p)| p).collect()
        }
    }

    fn messages(rng: &mut Rng) -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = vec![vec![], vec![7], vec![1; SEG], vec![2; SEG + 1], vec![]];
        for i in 0..200u32 {
            let len = (rng.next() % 5000) as usize;
            v.push((0..len).map(|j| (j as u32 ^ i) as u8).collect());
        }
        v.push((0..300_000u32).map(|j| (j % 253) as u8).collect());
        v
    }

    /// 두 쪽이 동시에 주고받는다. 모든 메시지가 순서대로 정확히 한 번 나와야 한다.
    fn run(loss: f64, big: bool, seed: u64) {
        let mut rng = Rng(seed);
        let (mut a, mut b) = (Reliable::default(), Reliable::default());
        let (mut ab, mut ba) = (Wire::default(), Wire::default());
        let mut to_b = messages(&mut rng);
        let to_a = messages(&mut rng);
        if big {
            // 10MB를 넘는 메시지.
            to_b.push((0..12_000_000u32).map(|j| (j.wrapping_mul(2654435761) >> 24) as u8).collect());
            to_b.push(b"after big".to_vec());
        }
        for m in &to_b {
            a.send(m.clone());
        }
        for m in &to_a {
            b.send(m.clone());
        }
        let total: usize = to_b.iter().map(|m| m.len()).sum();
        assert_eq!(a.queued_bytes(), total);
        let t0 = Instant::now();
        let (mut got_b, mut got_a) = (Vec::new(), Vec::new());
        let mut t = 0u64;
        // 1ms마다 poll. 시간은 흉내 낸 것이다(실제로 기다리지 않는다).
        while (got_b.len() < to_b.len() || got_a.len() < to_a.len()) && t < 120_000_000 {
            let now = t0 + Duration::from_micros(t);
            for p in ab.take(t) {
                assert!(b.on_packet(&p, now));
            }
            for p in ba.take(t) {
                assert!(a.on_packet(&p, now));
            }
            // A는 부르는 쪽이 왕복 시간을 주고, B는 스스로 잰 값을 쓴다.
            a.poll(now, Some(Duration::from_millis(40)), &mut |p| ab.put(&mut rng, t, p, loss));
            b.poll(now, None, &mut |p| ba.put(&mut rng, t, p, loss));
            while let Some(m) = b.recv() {
                got_b.push(m);
            }
            while let Some(m) = a.recv() {
                got_a.push(m);
            }
            t += 1000;
        }
        assert_eq!(got_b.len(), to_b.len(), "B가 받은 수 (t={}ms)", t / 1000);
        assert!(got_b == to_b, "B가 받은 내용과 순서");
        assert!(got_a == to_a, "A가 받은 내용과 순서");
        let secs = t as f64 / 1e6;
        // 확인이 다 돌아오게 조금 더 돌린다.
        for _ in 0..3000 {
            let now = t0 + Duration::from_micros(t);
            for p in ab.take(t) {
                b.on_packet(&p, now);
            }
            for p in ba.take(t) {
                a.on_packet(&p, now);
            }
            a.poll(now, None, &mut |p| ab.put(&mut rng, t, p, loss));
            b.poll(now, None, &mut |p| ba.put(&mut rng, t, p, loss));
            t += 1000;
        }
        assert!(a.recv().is_none() && b.recv().is_none(), "더 나오면 안 된다");
        assert_eq!(a.queued_bytes(), 0);
        assert_eq!(b.queued_bytes(), 0);
        println!(
            "손실 {:.0}%: {:.1}초(흉내), 보낸 조각 {}, 다시 보냄 {}, 평균 {:.1}Mbps, 잰 왕복 {:?}",
            loss * 100.0,
            secs,
            a.sent_segments,
            a.retransmits,
            total as f64 * 8.0 / secs / 1e6,
            b.srtt()
        );
    }

    #[test]
    fn reliable_in_order_exactly_once_without_loss() {
        run(0.0, false, 1);
    }

    #[test]
    fn reliable_in_order_exactly_once_with_10_percent_loss() {
        run(0.10, false, 2);
        run(0.10, false, 3);
    }

    #[test]
    fn reliable_in_order_exactly_once_with_2_percent_loss() {
        run(0.02, true, 5);
    }

    #[test]
    fn reliable_big_message_over_10mb_with_loss() {
        run(0.10, true, 4);
    }

    #[test]
    fn reliable_rate_limit_is_kept() {
        // 손실 없이 큰 것을 보낼 때 속도 상한(8.5MB/s = 68Mbps)을 넘지 않는다.
        let mut a = Reliable::default();
        a.send(vec![0; 20_000_000]);
        let t0 = Instant::now();
        let mut sent = 0usize;
        for ms in 0..1000u64 {
            let now = t0 + Duration::from_millis(ms);
            a.poll(now, Some(Duration::from_millis(1)), &mut |p| sent += p.len());
            // 바로 다 받았다고 알린다.
            let mut ack = vec![K_REL_ACK];
            ack.extend_from_slice(&a.next_seq.to_le_bytes());
            ack.push(0);
            a.on_packet(&ack, now);
        }
        let mbps = sent as f64 * 8.0 / 1e6;
        assert!(mbps > 60.0 && mbps < 72.0, "{mbps:.1}Mbps");
        a.set_rate(1_000_000 / 8);
        let mut sent = 0usize;
        for ms in 1000..2000u64 {
            let now = t0 + Duration::from_millis(ms);
            a.poll(now, Some(Duration::from_millis(1)), &mut |p| sent += p.len());
            let mut ack = vec![K_REL_ACK];
            ack.extend_from_slice(&a.next_seq.to_le_bytes());
            ack.push(0);
            a.on_packet(&ack, now);
        }
        let mbps = sent as f64 * 8.0 / 1e6;
        assert!(mbps > 0.8 && mbps < 1.3, "상한을 1Mbps로 낮춘 뒤 {mbps:.2}Mbps");
    }

    #[test]
    fn reliable_ignores_other_kinds_and_bogus_acks() {
        let mut a = Reliable::default();
        assert!(!a.on_packet(&[1, 2, 3], Instant::now()));
        assert!(a.on_packet(&[K_REL], Instant::now()), "짧아도 내 종류면 먹는다");
        a.send(vec![5; 3000]);
        a.poll(Instant::now(), None, &mut |_| {});
        // 보내지 않은 순번까지 확인했다는 패킷은 무시한다.
        let mut ack = vec![K_REL_ACK];
        ack.extend_from_slice(&1000u32.to_le_bytes());
        ack.push(0);
        a.on_packet(&ack, Instant::now());
        assert_eq!(a.queued_bytes(), 3000);
    }
}
