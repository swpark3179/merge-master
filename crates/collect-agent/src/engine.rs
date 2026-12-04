//! 마감 때 엑셀로 저장하는 곳. 실제로는 Excel([`crate::excel::ExcelEngine`], Windows — 별도 저장 프로세스), 시험·개발에는
//! [`FakeEngine`]. 서비스 중에는 Excel을 쓰지 않는다(수식은 저장할 때 Excel이 계산한다).

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use agent_protocol::SaveStep;
use agent_protocol::save_data::SaveData;
use tokio::sync::{mpsc, watch};

pub type EngineFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// 저장하는 동안 엔진이 알리는 것([`crate::save_watch`]가 받아 상태·진단 로그에 쓴다).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveEvent {
    /// 차례가 되어 저장을 시작했다(저장 프로세스 번호 — 있으면).
    Started { worker: Option<u32> },
    /// 저장에 쓸 숨은 Excel을 띄웠다.
    Excel { pid: u32 },
    /// 저장 단계가 바뀌었다.
    Step(SaveStep),
}

/// 마감 때 저장할 것: 원본 파일(`source`)을 `out`으로 복사해 취합 데이터 파일(`data`, [`SaveData`])의 계획을 쓴다.
#[derive(Debug, Clone)]
pub struct SaveJob {
    pub data: PathBuf,
    pub source: PathBuf,
    pub out: PathBuf,
    /// 진행을 알릴 곳(없으면 알리지 않는다 — 백업을 엑셀로 저장).
    pub events: Option<mpsc::UnboundedSender<SaveEvent>>,
}

impl SaveJob {
    pub fn new(data: PathBuf, source: PathBuf, out: PathBuf) -> Self {
        Self { data, source, out, events: None }
    }

    /// 진행을 알린다(받는 쪽이 없으면 그만).
    pub fn send(&self, e: SaveEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.send(e);
        }
    }
}

/// 진단 스냅숏을 뜰 대상(저장이 멈췄거나 실패했을 때).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeTarget {
    /// 저장 프로세스 번호.
    pub worker: Option<u32>,
    /// 저장 프로세스가 띄운 Excel 프로세스 번호.
    pub excel: Option<u32>,
    /// 실행 중인 프로세스 이름도 적는다(진단 로그마다 처음 한 번 — DRM 클라이언트가 떠 있는지).
    pub processes: bool,
}

/// 진단 스냅숏: 로그에 그대로 적을 줄들과 Excel이 쓴 CPU 시간(늘지 않으면 무언가를 기다리며 멈춘 것).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    pub excel_cpu_ms: Option<u64>,
    pub lines: Vec<String>,
}

pub trait Engine: Send + Sync + 'static {
    /// Excel이 있다(없으면 마감 때 취합 데이터만 남기고 관리자 PC에서 저장한다).
    fn excel_available(&self) -> bool;
    /// 저장하고 저장한 파일 경로를 돌려준다. 진행은 `job.events`로 알린다.
    fn save(&self, job: SaveJob) -> EngineFuture<Result<String, String>>;
    /// 끝낼 때: 하고 있는 저장을 그만둔다(끝날 때까지 기다린다).
    fn shutdown(&self) -> EngineFuture<()>;
    /// 진단 스냅숏(저장 프로세스·Excel 상태, 화면의 창, 화면 잠금 등). 기본은 없음.
    fn probe(&self, _target: ProbeTarget) -> EngineFuture<Probe> {
        Box::pin(async { Probe::default() })
    }
}

/// Excel 없이 쓰는 엔진(시험·`--fake-excel`): 취합 데이터 파일을 읽어 계획 요약을 JSON으로 `out`에 쓴다. `fail`번은
/// 저장에 실패한다. [`FakeEngine::without_excel`]은 Excel이 없는 PC. [`FakeEngine::hold`]로 저장을 붙잡아 멈춘 저장을 흉내 낸다.
pub struct FakeEngine {
    pub fail: AtomicU32,
    pub saved: Arc<Mutex<Vec<PathBuf>>>,
    no_excel: AtomicBool,
    held: watch::Sender<bool>,
}

impl Default for FakeEngine {
    fn default() -> Self {
        Self {
            fail: AtomicU32::new(0),
            saved: Arc::default(),
            no_excel: AtomicBool::new(false),
            held: watch::channel(false).0,
        }
    }
}

impl FakeEngine {
    pub fn fail_next(&self, times: u32) {
        self.fail.store(times, Ordering::SeqCst);
    }

    pub fn without_excel() -> Self {
        let e = Self::default();
        e.no_excel.store(true, Ordering::SeqCst);
        e
    }

    /// `true`면 저장이 '통합문서를 여는 중'에서 멈춘다(`false`로 풀 때까지 — 시험용).
    pub fn hold(&self, on: bool) {
        self.held.send_replace(on);
    }
}

impl Engine for FakeEngine {
    fn excel_available(&self) -> bool {
        !self.no_excel.load(Ordering::SeqCst)
    }

    fn save(&self, job: SaveJob) -> EngineFuture<Result<String, String>> {
        let failing = self.fail.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok();
        let (mut held, saved) = (self.held.subscribe(), self.saved.clone());
        Box::pin(async move {
            job.send(SaveEvent::Started { worker: None });
            job.send(SaveEvent::Step(SaveStep::Open));
            let _ = held.wait_for(|h| !*h).await;
            job.send(SaveEvent::Step(SaveStep::Save));
            if failing {
                return Err("시험용 저장 실패".to_string());
            }
            std::fs::read(&job.data)
                .map_err(|e| format!("취합 데이터를 읽을 수 없습니다: {e}"))
                .and_then(|bytes| SaveData::decode(&bytes))
                .and_then(|data| {
                    let summary: Vec<(String, usize)> =
                        data.plan().iter().map(|(n, p)| (n.clone(), p.cells.len())).collect();
                    std::fs::write(&job.out, serde_json::to_vec(&summary).expect("직렬화")).map_err(|e| e.to_string())
                })
                .map(|()| {
                    saved.lock().unwrap().push(job.out.clone());
                    job.out.display().to_string()
                })
        })
    }

    fn shutdown(&self) -> EngineFuture<()> {
        Box::pin(async {})
    }

    fn probe(&self, target: ProbeTarget) -> EngineFuture<Probe> {
        Box::pin(async move {
            let mut lines = vec!["시험용 엔진: 창·프로세스를 살피지 않습니다".to_string()];
            if target.processes {
                lines.push("실행 중인 프로세스: (시험용 엔진)".into());
            }
            Probe { excel_cpu_ms: None, lines }
        })
    }
}
