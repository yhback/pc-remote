//! 제어 메시지(신뢰 통로로 오가는 것): 모니터 정보와 전환, 소리, 화질, Ctrl+Alt+Del, 클립보드, 파일.
//! 영상과 소리 같은 실시간 데이터는 여기 말고 각자의 패킷(K_VIDEO, K_AUDIO)으로 간다.
//!
//! 형식: [종류 1바이트][내용]. 문자열은 [길이 u32][UTF-8], 바이트 묶음은 [길이 u32][바이트]. 숫자는 리틀 엔디언.

use anyhow::{Result, anyhow, bail};

/// 무엇을 보여 줄지: 모니터 하나, 또는 모든 모니터를 한 화면에.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    All,
    Monitor(u8),
}

/// 호스트의 모니터 하나. 좌표는 가상 데스크톱 기준 물리 픽셀.
#[derive(Clone, Debug, PartialEq)]
pub struct MonInfo {
    pub index: u8,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Ctrl {
    // ---- 호스트 -> 클라이언트 ----
    /// 연결 직후와 상태가 바뀔 때마다 보낸다.
    HostInfo {
        monitors: Vec<MonInfo>,
        target: Target,
        /// 압축 방식 이름(예: "NVIDIA H.264", "CPU(OpenH264)").
        engine: String,
        /// 지금 소리를 보내는 중인가.
        audio: bool,
        /// 소리를 보낼 수 있는가(재생 장치가 없으면 false).
        audio_ok: bool,
    },
    /// 사용자에게 보여 줄 안내(예: "작업 관리자를 열었어요").
    Notice(String),
    /// 호스트 쪽 측정값(1초마다). 압축에 걸린 평균 시간(0.01ms 단위), 보낸 프레임 수/초.
    HostStats {
        encode_us: u32,
        fps: u16,
        mbps_x10: u16,
    },

    // ---- 클라이언트 -> 호스트 ----
    SelectTarget(Target),
    SetAudio(bool),
    SetQuality {
        mbps: u16,
        fps: u8,
    },
    /// Ctrl+Alt+Del을 눌러 달라.
    SendSas,
    /// 호스트 클립보드에 있는 파일(탐색기에서 복사한 것)을 보내 달라.
    RequestClipboardFiles,
    /// 호스트 화면에 파일 고르기 창을 띄워, 고른 파일을 보내 달라(원격 PC에서 파일 받기).
    RequestFilePick,
    /// 이제부터 받는 파일을 이 폴더(받는 쪽 PC 안의 전체 경로)에 저장해 달라. 빈 글자면 받는 쪽 바탕화면.
    SetSaveDir {
        path: String,
    },
    /// 호스트 화면에 폴더 고르기 창을 띄워, 고른 폴더를 `FolderPicked`로 알려 달라(보낸 파일 저장 위치 고르기).
    RequestFolderPick,
    /// 지금 왼쪽 버튼으로 끌고 있는 것(창 제목 표시줄 등)을 이 모니터(MonInfo.index)로 옮겨 놓아 달라.
    /// 호스트가 커서를 그 모니터로 옮긴 뒤 버튼을 뗀다(클라이언트는 버튼 뗌을 따로 보내지 않는다).
    DropOnMonitor(u8),

    // ---- 호스트 -> 클라이언트(더) ----
    /// 호스트 화면에서 고른 폴더(호스트 PC 안의 전체 경로).
    FolderPicked {
        path: String,
    },

    // ---- 양쪽 ----
    ClipText(String),
    /// PNG로 압축한 그림.
    ClipImagePng(Vec<u8>),
    /// 파일 전송 시작. `name`은 보내는 쪽 기준 상대 경로('/' 구분, 폴더를 보낼 때 하위 경로 포함).
    FileStart {
        id: u32,
        name: String,
        size: u64,
    },
    FileData {
        id: u32,
        offset: u64,
        data: Vec<u8>,
    },
    /// 다 보냈다. `ok`가 false면 보내는 쪽에서 실패(읽기 오류)했다.
    FileEnd {
        id: u32,
        ok: bool,
    },
    /// 받는 쪽이 거절하거나 보내는 쪽이 취소했다. `id`가 0이면 그 묶음 전체를 멈춘다.
    FileCancel {
        id: u32,
    },
    /// 받는 쪽이 파일을 다 받아 저장했다(보내는 쪽의 진행 표시가 이것으로 끝난다).
    FileSaved {
        id: u32,
    },
    /// 이제부터 보낼 묶음의 파일 수와 전체 크기(받는 쪽 진행 표시용).
    FileBatch {
        count: u32,
        total: u64,
    },
}

/// 한 메시지의 최대 크기(그림 클립보드를 생각해 넉넉히).
pub const MAX_MSG: usize = 64 * 1024 * 1024;
/// 파일 조각 하나의 크기.
pub const FILE_CHUNK: usize = 48 * 1024;

const HOST_INFO: u8 = 1;
const NOTICE: u8 = 2;
const HOST_STATS: u8 = 3;
const SELECT_TARGET: u8 = 10;
const SET_AUDIO: u8 = 11;
const SET_QUALITY: u8 = 12;
const SEND_SAS: u8 = 13;
const REQ_CLIP_FILES: u8 = 14;
const DROP_ON_MONITOR: u8 = 15;
const REQ_FILE_PICK: u8 = 16;
const SET_SAVE_DIR: u8 = 17;
const REQ_FOLDER_PICK: u8 = 18;
const CLIP_TEXT: u8 = 20;
const CLIP_IMAGE: u8 = 21;
const FILE_START: u8 = 30;
const FILE_DATA: u8 = 31;
const FILE_END: u8 = 32;
const FILE_CANCEL: u8 = 33;
const FILE_SAVED: u8 = 34;
const FILE_BATCH: u8 = 35;
const FOLDER_PICKED: u8 = 36;

struct W(Vec<u8>);
impl W {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn i32(&mut self, v: i32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
        self
    }
    fn str(&mut self, s: &str) -> &mut Self {
        self.bytes(s.as_bytes())
    }
    fn target(&mut self, t: Target) -> &mut Self {
        match t {
            Target::All => self.u8(0xff),
            Target::Monitor(i) => self.u8(i),
        }
    }
}

struct R<'a>(&'a [u8]);
impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            bail!("제어 메시지가 잘렸습니다");
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn bytes(&mut self) -> Result<Vec<u8>> {
        let n = self.u32()? as usize;
        if n > MAX_MSG {
            bail!("제어 메시지가 너무 큽니다");
        }
        Ok(self.take(n)?.to_vec())
    }
    fn str(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?).map_err(|_| anyhow!("문자열이 UTF-8이 아닙니다"))
    }
    fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }
    fn target(&mut self) -> Result<Target> {
        Ok(match self.u8()? {
            0xff => Target::All,
            i => Target::Monitor(i),
        })
    }
}

impl Ctrl {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::new());
        match self {
            Ctrl::HostInfo { monitors, target, engine, audio, audio_ok } => {
                w.u8(HOST_INFO).u8(monitors.len() as u8);
                for m in monitors {
                    w.u8(m.index).str(&m.name).i32(m.x).i32(m.y).i32(m.w).i32(m.h).u8(m.primary as u8);
                }
                w.target(*target).str(engine).u8(*audio as u8).u8(*audio_ok as u8);
            }
            Ctrl::Notice(s) => {
                w.u8(NOTICE).str(s);
            }
            Ctrl::HostStats { encode_us, fps, mbps_x10 } => {
                w.u8(HOST_STATS).u32(*encode_us).u16(*fps).u16(*mbps_x10);
            }
            Ctrl::SelectTarget(t) => {
                w.u8(SELECT_TARGET).target(*t);
            }
            Ctrl::SetAudio(on) => {
                w.u8(SET_AUDIO).u8(*on as u8);
            }
            Ctrl::SetQuality { mbps, fps } => {
                w.u8(SET_QUALITY).u16(*mbps).u8(*fps);
            }
            Ctrl::SendSas => {
                w.u8(SEND_SAS);
            }
            Ctrl::DropOnMonitor(m) => {
                w.u8(DROP_ON_MONITOR).u8(*m);
            }
            Ctrl::RequestClipboardFiles => {
                w.u8(REQ_CLIP_FILES);
            }
            Ctrl::RequestFilePick => {
                w.u8(REQ_FILE_PICK);
            }
            Ctrl::SetSaveDir { path } => {
                w.u8(SET_SAVE_DIR).str(path);
            }
            Ctrl::RequestFolderPick => {
                w.u8(REQ_FOLDER_PICK);
            }
            Ctrl::FolderPicked { path } => {
                w.u8(FOLDER_PICKED).str(path);
            }
            Ctrl::ClipText(s) => {
                w.u8(CLIP_TEXT).str(s);
            }
            Ctrl::ClipImagePng(b) => {
                w.u8(CLIP_IMAGE).bytes(b);
            }
            Ctrl::FileStart { id, name, size } => {
                w.u8(FILE_START).u32(*id).str(name).u64(*size);
            }
            Ctrl::FileData { id, offset, data } => {
                w.u8(FILE_DATA).u32(*id).u64(*offset).bytes(data);
            }
            Ctrl::FileEnd { id, ok } => {
                w.u8(FILE_END).u32(*id).u8(*ok as u8);
            }
            Ctrl::FileCancel { id } => {
                w.u8(FILE_CANCEL).u32(*id);
            }
            Ctrl::FileSaved { id } => {
                w.u8(FILE_SAVED).u32(*id);
            }
            Ctrl::FileBatch { count, total } => {
                w.u8(FILE_BATCH).u32(*count).u64(*total);
            }
        }
        w.0
    }

    pub fn decode(b: &[u8]) -> Result<Ctrl> {
        let mut r = R(b);
        let kind = r.u8()?;
        let m = match kind {
            HOST_INFO => {
                let n = r.u8()? as usize;
                let mut monitors = Vec::with_capacity(n);
                for _ in 0..n {
                    monitors.push(MonInfo {
                        index: r.u8()?,
                        name: r.str()?,
                        x: r.i32()?,
                        y: r.i32()?,
                        w: r.i32()?,
                        h: r.i32()?,
                        primary: r.bool()?,
                    });
                }
                Ctrl::HostInfo { monitors, target: r.target()?, engine: r.str()?, audio: r.bool()?, audio_ok: r.bool()? }
            }
            NOTICE => Ctrl::Notice(r.str()?),
            HOST_STATS => Ctrl::HostStats { encode_us: r.u32()?, fps: r.u16()?, mbps_x10: r.u16()? },
            SELECT_TARGET => Ctrl::SelectTarget(r.target()?),
            SET_AUDIO => Ctrl::SetAudio(r.bool()?),
            SET_QUALITY => Ctrl::SetQuality { mbps: r.u16()?, fps: r.u8()? },
            SEND_SAS => Ctrl::SendSas,
            REQ_CLIP_FILES => Ctrl::RequestClipboardFiles,
            REQ_FILE_PICK => Ctrl::RequestFilePick,
            SET_SAVE_DIR => Ctrl::SetSaveDir { path: r.str()? },
            REQ_FOLDER_PICK => Ctrl::RequestFolderPick,
            FOLDER_PICKED => Ctrl::FolderPicked { path: r.str()? },
            DROP_ON_MONITOR => Ctrl::DropOnMonitor(r.u8()?),
            CLIP_TEXT => Ctrl::ClipText(r.str()?),
            CLIP_IMAGE => Ctrl::ClipImagePng(r.bytes()?),
            FILE_START => Ctrl::FileStart { id: r.u32()?, name: r.str()?, size: r.u64()? },
            FILE_DATA => Ctrl::FileData { id: r.u32()?, offset: r.u64()?, data: r.bytes()? },
            FILE_END => Ctrl::FileEnd { id: r.u32()?, ok: r.bool()? },
            FILE_CANCEL => Ctrl::FileCancel { id: r.u32()? },
            FILE_SAVED => Ctrl::FileSaved { id: r.u32()? },
            FILE_BATCH => Ctrl::FileBatch { count: r.u32()?, total: r.u64()? },
            k => bail!("모르는 제어 메시지 종류: {k}"),
        };
        if !r.0.is_empty() {
            bail!("제어 메시지 끝에 남는 바이트가 있습니다");
        }
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_roundtrips() {
        let all = vec![
            Ctrl::HostInfo {
                monitors: vec![
                    MonInfo { index: 0, name: "LG FULL HD".into(), x: 0, y: 0, w: 1920, h: 1080, primary: true },
                    MonInfo { index: 1, name: "모니터 2".into(), x: -1920, y: 0, w: 1920, h: 1080, primary: false },
                ],
                target: Target::All,
                engine: "NVIDIA H.264".into(),
                audio: true,
                audio_ok: true,
            },
            Ctrl::Notice("안내".into()),
            Ctrl::HostStats { encode_us: 712, fps: 60, mbps_x10: 83 },
            Ctrl::SelectTarget(Target::Monitor(1)),
            Ctrl::SelectTarget(Target::All),
            Ctrl::SetAudio(false),
            Ctrl::SetQuality { mbps: 20, fps: 60 },
            Ctrl::SendSas,
            Ctrl::DropOnMonitor(1),
            Ctrl::RequestClipboardFiles,
            Ctrl::ClipText("안녕 hello\r\n".into()),
            Ctrl::ClipImagePng(vec![1, 2, 3]),
            Ctrl::FileStart { id: 7, name: "폴더/a.txt".into(), size: 1 << 40 },
            Ctrl::FileData { id: 7, offset: 48 * 1024, data: vec![9; 100] },
            Ctrl::FileEnd { id: 7, ok: true },
            Ctrl::FileCancel { id: 7 },
            Ctrl::FileCancel { id: 0 },
            Ctrl::FileSaved { id: 7 },
            Ctrl::FileBatch { count: 3, total: 1 << 33 },
            Ctrl::RequestFilePick,
            Ctrl::SetSaveDir { path: "D:\\받은 파일".into() },
            Ctrl::SetSaveDir { path: String::new() },
            Ctrl::RequestFolderPick,
            Ctrl::FolderPicked { path: "E:\\Work\\폴더".into() },
        ];
        for m in all {
            assert_eq!(Ctrl::decode(&m.encode()).unwrap(), m);
        }
    }

    #[test]
    fn rejects_truncated_and_trailing() {
        let b = Ctrl::ClipText("abc".into()).encode();
        assert!(Ctrl::decode(&b[..b.len() - 1]).is_err());
        let mut b2 = b.clone();
        b2.push(0);
        assert!(Ctrl::decode(&b2).is_err());
        assert!(Ctrl::decode(&[200]).is_err());
        assert!(Ctrl::decode(&[]).is_err());
    }
}
