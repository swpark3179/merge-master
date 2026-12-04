//! 엑셀 저장 감시와 저장 진단 로그.
//!
//! 마감 저장([`Agent::watch_save`])은 엔진이 알리는 진행([`SaveEvent`] — 저장 프로세스 시작, Excel 번호, 단계)을 받아
//! 서비스의 메모리 상태([`SaveRun`])에 두고(관리 API 상태·트레이에 보인다), 저장이 [`AgentOptions::slow_after`](crate::AgentOptions)
//! (기본 1분)가 넘도록 끝나지 않으면 '저장 지연'으로 알린다. 에이전트 PC가 DRM에 로그인되어 있지 않으면 넘겨받은 원본(관리자 PC의 DRM이
//! 암호화한 파일)을 Excel이 열지 못하고 멈추거나 실패할 수 있어서, 관리자에게 에이전트 PC에 직접 가서 확인하라고 안내한다.
//!
//! 진단 로그(`<데이터 폴더>\logs\save-diag\<서비스 id>.log`, 이어 쓰기): 저장이 지연된 때, 또는 진단 로그 없이 실패한 때부터 남긴다.
//! 그 시도의 단계 기록, [`AgentOptions::diag_every`](crate::AgentOptions)(기본 30초)마다 스냅숏(엔진의 [`Probe`] — 저장
//! 프로세스·Excel 상태와 CPU, Excel 대화 상자·화면의 다른 창, 화면 잠금 — 와 원본 형식·저장할 파일), 결과. 한 번 실패한 서비스는
//! 다음 시도(1분 뒤 다시·다시 저장)부터 처음부터 남긴다. 14일 지난 진단 로그는 다시 켤 때 지운다.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use agent_protocol::SaveStep;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::agent::Agent;
use crate::engine::{Probe, ProbeTarget, SaveEvent, SaveJob};
use crate::service::Service;

/// 진단 로그 폴더(로그 폴더 안).
pub const DIAG_DIR: &str = "save-diag";

/// Excel CPU 시간이 진단 사이에 이보다 덜 늘면 '멈춤'으로 본다.
const IDLE_CPU_MS: u64 = 100;

/// 엑셀 저장 하나의 진행(메모리 — 끝나면 지운다).
#[derive(Debug, Clone, PartialEq)]
pub struct SaveRun {
    /// 차례가 되어 저장 프로세스를 띄운 시각(에이전트 PC 시각, ms). 기다리는 동안은 없다.
    pub started_ms: Option<i64>,
    pub step: SaveStep,
    pub worker: Option<u32>,
    pub excel: Option<u32>,
    /// 시작한 뒤 [`slow_after`](crate::AgentOptions)가 지나도록 끝나지 않았다.
    pub slow: bool,
}

impl Agent {
    /// 서비스의 저장 진단 로그 파일.
    pub fn diag_log_path(&self, id: &str) -> PathBuf {
        self.data_dir().join("logs").join(DIAG_DIR).join(format!("{id}.log"))
    }

    /// 마감 저장을 엔진에 맡기고 끝날 때까지 지켜본다(모듈 설명). `diag_from_start`면(앞 시도가 실패했다) 처음부터 진단 로그를
    /// 남긴다.
    pub(crate) async fn watch_save(
        &self,
        s: &Service,
        mut job: SaveJob,
        diag_from_start: bool,
    ) -> Result<String, String> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        job.events = Some(tx);
        let (source, out) = (job.source.clone(), job.out.clone());
        let mut w = Watch {
            diag: Diag::new(self.diag_log_path(&s.id)),
            timeline: Vec::new(),
            started: None,
            step_at: Instant::now(),
            last_cpu: None,
            source,
            out,
        };
        s.set_run(Some(SaveRun { started_ms: None, step: SaveStep::Waiting, worker: None, excel: None, slow: false }));
        w.note(self, format!("저장을 시작합니다: {}", w.out.display()));
        if diag_from_start {
            w.open(self, s, "앞 시도가 실패해 이번 시도는 처음부터 진단 로그를 남깁니다");
        }

        let engine = self.engine();
        let mut save = std::pin::pin!(engine.save(job));
        let mut slow_at: Option<Instant> = None;
        let mut snap_at: Option<Instant> = w.diag.is_open().then(|| Instant::now() + self.diag_every());
        let result = loop {
            tokio::select! {
                biased;
                Some(e) = rx.recv() => {
                    if w.event(self, s, e) {
                        slow_at = Some(Instant::now() + self.slow_after());
                    }
                }
                r = &mut save => break r,
                () = until(slow_at) => {
                    slow_at = None;
                    let step = s.update_run(|r| r.slow = true).map_or(SaveStep::Starting, |r| r.step);
                    tracing::warn!(
                        id = %s.id,
                        "엑셀 저장이 {}초 넘게 끝나지 않습니다(단계: {}). 에이전트 PC가 DRM에 로그인되어 있는지, Excel·DRM 창이 떠 있는지 확인해 주세요. 진단 로그: {}",
                        self.slow_after().as_secs(),
                        step.label(),
                        w.diag.path.display()
                    );
                    self.changed();
                    if !w.diag.is_open() {
                        w.open(self, s, "엑셀 저장이 오래 끝나지 않아 진단 로그를 남깁니다(에이전트 PC의 DRM 로그인·Excel 대화 상자를 확인해 주세요)");
                    }
                    w.snapshot(self, s).await;
                    snap_at = Some(Instant::now() + self.diag_every());
                }
                () = until(snap_at) => {
                    w.snapshot(self, s).await;
                    snap_at = Some(Instant::now() + self.diag_every());
                }
            }
        };
        // 끝나기 직전에 알린 단계까지 적는다.
        while let Ok(e) = rx.try_recv() {
            w.event(self, s, e);
        }
        let took = w.started.map_or_else(String::new, |t| format!("{}, ", elapsed_text(t.elapsed())));
        match &result {
            Ok(path) => w.note(self, format!("저장했습니다({took}마지막 단계: {}): {path}", w.step(s).label())),
            Err(e) if self.is_stopping() => w.note(self, format!("에이전트를 끝내 저장을 멈췄습니다: {e}")),
            Err(e) => {
                let step = w.step(s);
                if !w.diag.is_open() {
                    w.open(self, s, "엑셀 저장에 실패해 진단 로그를 남깁니다");
                }
                w.note(self, format!("저장 실패({took}마지막 단계: {}): {e}", step.label()));
                w.snapshot(self, s).await;
                w.note(self, "이 서비스의 다음 저장 시도부터는 처음부터 진단 로그를 남깁니다".into());
            }
        }
        s.set_run(None);
        result
    }
}

/// 저장 하나를 지켜보는 동안의 것.
struct Watch {
    diag: Diag,
    /// 이 시도의 단계 기록(진단 로그를 열면 먼저 적는다).
    timeline: Vec<String>,
    /// 저장 프로세스를 띄운 때.
    started: Option<Instant>,
    /// 지금 단계가 된 때.
    step_at: Instant,
    /// 지난 스냅숏의 Excel CPU 시간.
    last_cpu: Option<u64>,
    source: PathBuf,
    out: PathBuf,
}

impl Watch {
    fn step(&self, s: &Service) -> SaveStep {
        s.save_run().map_or(SaveStep::Waiting, |r| r.step)
    }

    /// 단계 기록에 한 줄(진단 로그가 열려 있으면 거기에도).
    fn note(&mut self, agent: &Agent, text: String) {
        let line = format!("{} {text}", agent.now().format("%H:%M:%S"));
        if self.diag.is_open() {
            self.diag.write(&[line.clone()]);
        }
        self.timeline.push(line);
    }

    /// 엔진이 알린 것을 상태에 둔다. 저장 프로세스를 띄웠으면 `true`(지연 시계를 건다).
    fn event(&mut self, agent: &Agent, s: &Service, e: SaveEvent) -> bool {
        match e {
            SaveEvent::Started { worker } => {
                let now_ms = agent.now_ms();
                self.started = Some(Instant::now());
                self.step_at = Instant::now();
                s.update_run(|r| {
                    r.started_ms = Some(now_ms);
                    r.step = SaveStep::Starting;
                    r.worker = worker;
                });
                let pid = worker.map_or_else(String::new, |p| format!("(프로세스 {p})"));
                self.note(agent, format!("차례가 되어 저장 프로세스를 띄웠습니다{pid}"));
                return true;
            }
            SaveEvent::Excel { pid } => {
                s.update_run(|r| r.excel = Some(pid));
                self.note(agent, format!("저장에 쓸 숨은 Excel을 띄웠습니다(프로세스 {pid})"));
            }
            SaveEvent::Step(step) => {
                self.step_at = Instant::now();
                let slow = s
                    .update_run(|r| {
                        r.step = step;
                    })
                    .is_some_and(|r| r.slow);
                self.note(agent, format!("단계: {}", step.label()));
                if slow {
                    agent.changed(); // 지연 중이면 트레이·상태의 단계를 새로 그린다
                }
            }
        }
        false
    }

    /// 진단 로그를 연다: 머리말, 까닭, 지금까지의 단계 기록.
    fn open(&mut self, agent: &Agent, s: &Service, why: &str) {
        let r = s.record();
        let title = if r.manifest.title.is_empty() { "새 취합" } else { r.manifest.title.as_str() };
        let mut lines = vec![
            String::new(),
            format!("==================== {} ====================", agent.now().format("%Y-%m-%d %H:%M:%S")),
            format!("서비스: {title} (id {}) · 저장 시도 {}번째", s.id, r.attempts + 1),
            format!("저장할 파일: {}", self.out.display()),
            format!("원본: {}", describe_source(&self.source)),
            why.to_string(),
        ];
        lines.extend(self.timeline.iter().cloned());
        self.diag.open(&lines);
    }

    /// 스냅숏 하나(진단 로그가 열려 있을 때).
    async fn snapshot(&mut self, agent: &Agent, s: &Service) {
        if !self.diag.is_open() {
            return;
        }
        let run = s.save_run();
        let target = ProbeTarget {
            worker: run.as_ref().and_then(|r| r.worker),
            excel: run.as_ref().and_then(|r| r.excel),
            processes: !self.diag.processes_listed,
        };
        let probe: Probe = agent.engine().probe(target).await;
        self.diag.processes_listed = true;
        self.diag.snaps += 1;
        let step = run.as_ref().map_or(SaveStep::Waiting, |r| r.step);
        let since = self
            .started
            .map_or_else(|| "아직 시작 전".into(), |t| format!("저장 시작 뒤 {}", elapsed_text(t.elapsed())));
        let mut lines = vec![format!(
            "-- 진단 #{} {} · {since} · 지금: {}({}째)",
            self.diag.snaps,
            agent.now().format("%H:%M:%S"),
            step.label(),
            elapsed_text(self.step_at.elapsed())
        )];
        lines.extend(probe.lines.iter().map(|l| format!("  {l}")));
        if let Some(cpu) = probe.excel_cpu_ms {
            if let Some(prev) = self.last_cpu {
                let grew = cpu.saturating_sub(prev);
                let mut text = format!("  Excel CPU: 지난 진단 뒤 +{:.1}초", grew as f64 / 1000.0);
                if grew < IDLE_CPU_MS {
                    text.push_str(" — 거의 늘지 않음: 대화 상자·DRM 로그인 등을 기다리며 멈춘 것일 수 있습니다");
                }
                lines.push(text);
            }
            self.last_cpu = Some(cpu);
        }
        lines.push(format!("  저장할 파일: {}", file_state(&self.out)));
        self.diag.write(&lines);
    }
}

/// `at`이 있으면 그때까지, 없으면 끝나지 않는다(`select!`의 꺼 둔 시계).
async fn until(at: Option<Instant>) {
    match at {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

/// `1분 5초`, `40초`.
fn elapsed_text(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 { format!("{}분 {}초", secs / 60, secs % 60) } else { format!("{secs}초") }
}

fn file_state(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(m) => format!("있음 {}", size_text(m.len())),
        Err(_) => "아직 없음".into(),
    }
}

fn size_text(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1}MB", n as f64 / 1024.0 / 1024.0)
    } else if n >= 1024 {
        format!("{:.1}KB", n as f64 / 1024.0)
    } else {
        format!("{n}B")
    }
}

/// 원본 파일의 형식(앞 8바이트).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// zip — 일반 xlsx·xlsm·xlsb.
    Zip,
    /// OLE 복합 문서 — xls, 또는 암호를 건 문서.
    Ole,
    Unknown,
}

pub fn source_kind(head: &[u8]) -> SourceKind {
    if head.starts_with(b"PK\x03\x04") {
        SourceKind::Zip
    } else if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        SourceKind::Ole
    } else {
        SourceKind::Unknown
    }
}

/// 확장자와 형식이 맞지 않는다: DRM이 암호화한 파일일 수 있다(이 PC가 DRM에 로그인해야 Excel이 연다).
pub fn looks_protected(ext: &str, kind: SourceKind) -> bool {
    match ext.to_ascii_lowercase().as_str() {
        "xlsx" | "xlsm" | "xlsb" => kind != SourceKind::Zip,
        "xls" => kind != SourceKind::Ole,
        _ => false,
    }
}

/// 원본 파일 설명(진단 로그·받을 때의 로그): 크기, 형식, DRM 의심.
pub fn describe_source(path: &Path) -> String {
    let mut head = [0u8; 8];
    let read = File::open(path).and_then(|mut f| {
        let len = f.metadata()?.len();
        let n = f.read(&mut head)?;
        Ok((len, n))
    });
    let (len, n) = match read {
        Ok(v) => v,
        Err(e) => return format!("{} — 읽을 수 없습니다: {e}", path.display()),
    };
    let kind = source_kind(&head[..n]);
    let ext = path.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
    let mut text = format!(
        "{} {}, {}",
        path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        size_text(len),
        match kind {
            SourceKind::Zip => "zip 형식(일반 xlsx·xlsm)",
            SourceKind::Ole => "OLE 형식(xls 또는 암호를 건 문서)",
            SourceKind::Unknown => "알 수 없는 형식",
        }
    );
    if looks_protected(&ext, kind) {
        text.push_str(&format!(
            " — .{ext} 파일의 형식이 아닙니다: DRM으로 암호화된 파일일 수 있습니다(에이전트 PC가 DRM에 로그인되어 있어야 Excel이 엽니다)"
        ));
    }
    text
}

/// 진단 로그 파일(처음 쓸 때 연다, 이어 쓰기).
struct Diag {
    path: PathBuf,
    file: Option<File>,
    /// 연 적이 있다(쓰다 실패해 닫았어도 다시 열지 않는다).
    opened: bool,
    snaps: u32,
    processes_listed: bool,
}

impl Diag {
    fn new(path: PathBuf) -> Self {
        Self { path, file: None, opened: false, snaps: 0, processes_listed: false }
    }

    fn is_open(&self) -> bool {
        self.opened
    }

    fn open(&mut self, lines: &[String]) {
        self.opened = true;
        let file = self
            .path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(&self.path));
        match file {
            Ok(f) => {
                self.file = Some(f);
                self.write(lines);
            }
            Err(e) => tracing::warn!("저장 진단 로그({})를 열 수 없습니다: {e}", self.path.display()),
        }
    }

    fn write(&mut self, lines: &[String]) {
        let Some(f) = &mut self.file else { return };
        let mut text = String::new();
        for l in lines {
            text.push_str(l);
            text.push_str("\r\n");
        }
        if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| f.flush()) {
            tracing::warn!("저장 진단 로그({})를 쓸 수 없습니다: {e}", self.path.display());
            self.file = None;
        }
    }
}

/// `keep`보다 오래된(고친 시각 기준) 진단 로그를 지운다.
pub fn prune_diag(dir: &Path, keep: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for e in entries.flatten() {
        let path = e.path();
        let old =
            e.metadata().and_then(|m| m.modified()).is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > keep));
        if old && path.extension().is_some_and(|x| x == "log") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_kinds() {
        assert_eq!(source_kind(b"PK\x03\x04rest"), SourceKind::Zip);
        assert_eq!(source_kind(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]), SourceKind::Ole);
        assert_eq!(source_kind(b"<## DRM"), SourceKind::Unknown);
        assert_eq!(source_kind(b""), SourceKind::Unknown);
        assert!(!looks_protected("xlsx", SourceKind::Zip));
        assert!(looks_protected("XLSX", SourceKind::Unknown));
        assert!(looks_protected("xlsm", SourceKind::Ole), "암호를 건 xlsx·DRM 문서는 OLE일 수 있다");
        assert!(!looks_protected("xls", SourceKind::Ole));
        assert!(looks_protected("xls", SourceKind::Unknown));
    }

    #[test]
    fn describe_flags_protected_xlsx() {
        let dir = std::env::temp_dir().join(format!("save-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("source.xlsx");
        std::fs::write(&plain, b"PK\x03\x04....").unwrap();
        assert!(describe_source(&plain).contains("zip 형식"));
        assert!(!describe_source(&plain).contains("DRM"));
        let drm = dir.join("drm.xlsx");
        std::fs::write(&drm, b"\x00\x01DRMONE....").unwrap();
        assert!(describe_source(&drm).contains("DRM으로 암호화된 파일일 수 있습니다"));
        assert!(describe_source(&dir.join("none.xlsx")).contains("읽을 수 없습니다"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn elapsed() {
        assert_eq!(elapsed_text(Duration::from_secs(40)), "40초");
        assert_eq!(elapsed_text(Duration::from_secs(65)), "1분 5초");
    }
}
