//! 에이전트 관리 API를 실제 소켓으로 시험한다(Excel 대신 FakeEngine, 시각은 바꿔 끼운다).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_protocol::{
    AgentInfo, Created, FolderList, HandoffManifest, OutputTarget, PROTOCOL, Package, SaveStep, ServiceState,
    ServiceStatus, StatusItem,
};
use chrono::NaiveDateTime;
use collect_agent::{FakeEngine, Running, StartOptions};
use collect_core::SheetModel;
use collect_core::config::{CollectConfig, suggested_key_col};
use collect_core::export::ExportOptions;
use collect_server::protocol::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use collect_server::{SessionHandle, SessionInit};
use collect_store::Store;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agent-api-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn at(text: &str) -> NaiveDateTime {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M").unwrap()
}

/// 바꿔 끼우는 시계.
#[derive(Clone)]
struct TestClock(Arc<Mutex<NaiveDateTime>>);

impl TestClock {
    fn new(t: &str) -> Self {
        Self(Arc::new(Mutex::new(at(t))))
    }
    fn set(&self, t: &str) {
        *self.0.lock().unwrap() = at(t);
    }
}

struct Env {
    data: PathBuf,
    engine: Arc<FakeEngine>,
    clock: TestClock,
}

impl Env {
    fn new(name: &str) -> Env {
        Env::with_engine(name, FakeEngine::default())
    }

    fn with_engine(name: &str, engine: FakeEngine) -> Env {
        let data = temp(name);
        std::fs::write(
            data.join("agent.json"),
            serde_json::json!({ "baseDir": data.join("결과"), "port": 0, "maxDays": 60 }).to_string(),
        )
        .unwrap();
        Env { data, engine: Arc::new(engine), clock: TestClock::new("2026-10-20T10:00") }
    }

    async fn start(&self) -> Running {
        self.start_with(|_| {}).await
    }

    /// 시작 옵션을 더 고쳐 시작한다.
    async fn start_with(&self, f: impl FnOnce(&mut StartOptions)) -> Running {
        let mut opts = StartOptions::new(self.data.clone(), self.engine.clone());
        opts.bind = "127.0.0.1".parse().unwrap();
        opts.port = Some(0);
        let clock = self.clock.0.clone();
        opts.clock = Arc::new(move || *clock.lock().unwrap());
        opts.retry_delay = Duration::ZERO;
        opts.ticker = false;
        f(&mut opts);
        collect_agent::start(opts).await.unwrap()
    }

    fn base(&self) -> PathBuf {
        self.data.join("결과")
    }

    /// 그 서비스가 남긴 취합 데이터 파일.
    fn result_file(&self, id: &str) -> PathBuf {
        self.data.join("services").join(id).join("result.mmsave")
    }
}

/// 넘길 묶음: 예산신청서 세션(기록 파일)을 만들고 칸 하나를 고친 뒤 사본을 뜬다.
async fn package(dir: &Path, id: &str, slug: &str, file: &str) -> Package {
    let model: SheetModel = serde_json::from_slice(include_bytes!("../../../fixtures/budget.sheet.json")).unwrap();
    let mut config = CollectConfig::suggest(&model);
    config.assignment.key_col = suggested_key_col(&model);
    config.title = "2026 예산".into();
    config.requester = "박지훈".into();
    let sheet = model.sheet.clone();
    let src = dir.join(format!("{id}-src.sqlite"));
    let copy = dir.join(format!("{id}-copy.sqlite"));
    let store = Store::open(&src).unwrap();
    store.meta("workbook", r"C:\work\budget.xlsx");
    let session =
        SessionHandle::spawn(SessionInit { sheets: vec![(model, config)], store: Some(store), restore: None });
    session
        .with(|s| {
            let at = collect_core::CellRef::new(2, 5);
            s.host_set(
                "박지훈",
                collect_core::history::BatchOrigin::Edit,
                0,
                vec![(at, collect_core::CellValue::Number(7.0))],
            );
        })
        .await
        .unwrap();
    session.backup_store(copy.clone()).await.unwrap();
    let manifest = HandoffManifest {
        id: id.into(),
        token: format!("{id}-token"),
        job_id: "job-1".into(),
        host_pc: "HOST-PC".into(),
        host_version: "1.7.4".into(),
        host_name: Some("박지훈".into()),
        title: "2026 예산".into(),
        slug: slug.into(),
        deadline: "2026-10-20T18:00".into(),
        output: OutputTarget { dir: vec!["2026".into(), "예산".into()], file_name: file.into() },
        export: ExportOptions { mark: None, styles: true, history: true, cancelled: true },
        workbook_name: "budget.xlsx".into(),
        sheets: vec![sheet],
        ip_names: Default::default(),
    };
    Package { manifest, store: std::fs::read(&copy).unwrap(), workbook: b"PK fake xlsx".to_vec() }
}

struct Reply {
    status: u16,
    body: Vec<u8>,
}

impl Reply {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {} {}", self.status, String::from_utf8_lossy(&self.body)))
    }
    fn message(&self) -> String {
        self.json::<serde_json::Value>()["message"].as_str().unwrap_or_default().to_string()
    }
}

/// 아주 작은 HTTP/1.1 클라이언트(연결마다 요청 하나).
async fn request(port: u16, method: &str, path: &str, headers: &[(&str, String)], body: &[u8]) -> Reply {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").expect("응답 머리") + 4;
    let head = String::from_utf8_lossy(&out[..split]).to_string();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut body = out[split..].to_vec();
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    Reply { status, body }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&b[..line]).unwrap().trim(), 16).unwrap();
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&b[line + 2..line + 2 + n]);
        b = &b[line + 2 + n + 2..];
    }
}

fn agent_header() -> (&'static str, String) {
    ("x-mm-agent", PROTOCOL.to_string())
}

async fn api(port: u16, method: &str, path: &str, body: &[u8], token: Option<&str>) -> Reply {
    let mut h = vec![agent_header(), ("Content-Type", "application/json".to_string())];
    if let Some(t) = token {
        h.push(("x-mm-token", t.to_string()));
    }
    request(port, method, path, &h, body).await
}

async fn create(port: u16, p: &Package) -> Reply {
    request(port, "POST", "/agent/services", &[agent_header()], &p.encode()).await
}

async fn status(port: u16, id: &str, token: &str) -> StatusItem {
    let body = serde_json::json!([{ "id": id, "token": token }]).to_string();
    let mut items: Vec<StatusItem> = api(port, "POST", "/agent/status", body.as_bytes(), None).await.json();
    items.remove(0)
}

async fn finish(port: u16, id: &str, token: &str, save: bool) -> Reply {
    let body = serde_json::json!({ "save": save }).to_string();
    api(port, "POST", &format!("/agent/services/{id}/finish"), body.as_bytes(), Some(token)).await
}

/// 상태가 `want`가 될 때까지(저장은 뒤에서 한다).
async fn until(port: u16, id: &str, token: &str, want: ServiceState) -> ServiceStatus {
    for _ in 0..200 {
        let s = status(port, id, token).await.status.unwrap();
        if s.state == want {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{id}이(가) {want:?}이(가) 되지 않았습니다");
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 참여자로 그 주소 경로에 접속해 이름으로 참여한다.
async fn join_ws(port: u16, slug: &str, name: &str) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws?s={slug}")).await.unwrap();
    let join = ClientMsg::Join { name: name.into(), token: None, protocol: PROTOCOL_VERSION };
    ws.send(Message::Text(serde_json::to_string(&join).unwrap().into())).await.unwrap();
    ws
}

/// 다음 `welcome`(그 전 메시지는 건너뛴다).
async fn next_welcome(ws: &mut Ws) -> Box<collect_server::protocol::Welcome> {
    loop {
        let Some(Ok(Message::Text(t))) = ws.next().await else { panic!("연결이 끊겼습니다") };
        if let Ok(ServerMsg::Welcome(w)) = serde_json::from_str::<ServerMsg>(&t) {
            return w;
        }
    }
}

#[tokio::test]
async fn hand_off_serve_approve_and_save() {
    let env = Env::new("flow");
    let running = env.start().await;
    let port = running.port();

    let info: AgentInfo = api(port, "GET", "/agent/info", b"", None).await.json();
    assert_eq!((info.protocol, info.services), (PROTOCOL, 0));
    assert!(info.excel && info.base_ok);

    // 받기 → 주소 경로 q4, 같은 경로를 바라는 두 번째는 q4-2.
    let p1 = package(&env.data, "svc-1", "q4", "budget_취합.xlsx").await;
    let c1 = create(port, &p1).await;
    assert_eq!(c1.status, 200, "{}", c1.message());
    let c1: Created = c1.json();
    assert_eq!(c1.slug, "q4");
    assert!(c1.output_path.ends_with("budget_취합.xlsx"));
    let p2 = package(&env.data, "svc-2", "q4", "budget_취합.xlsx").await;
    let c2: Created = create(port, &p2).await.json();
    assert_eq!(c2.slug, "q4-2");
    // 같은 id·관리 키로 다시 보내면 같은 서비스, 관리 키가 다르면 거절.
    let again: Created = create(port, &p1).await.json();
    assert_eq!(again.slug, "q4");
    let mut other = p1.clone();
    other.manifest.token = "다른 키".into();
    assert_eq!(create(port, &other).await.status, 409);

    // 참여자 서버: 받은 업무가 그 경로로 공개되어 있다.
    let session = request(port, "GET", "/api/session?s=q4", &[], b"").await;
    assert_eq!(session.status, 200);
    assert!(String::from_utf8_lossy(&session.body).contains("2026 예산"));

    // 명단 밖 참여자는 입력한 이름 그대로 바로 들어온다(자동 승인).
    assert!(String::from_utf8_lossy(&session.body).contains("\"autoApprove\":true"));
    let mut ws = join_ws(port, "q4", "정하늘").await;
    let welcome = next_welcome(&mut ws).await;
    assert_eq!(welcome.name, "정하늘");
    // 같은 이름이 접속 중이면 다른 기기는 기다린다(앞 기기를 저절로 끊지 않는다) → 관리 API로 승인하면 들어온다.
    let mut ws2 = join_ws(port, "q4", "정하늘").await;
    let mut pending = Vec::new();
    for _ in 0..100 {
        pending = status(port, "svc-1", "svc-1-token").await.status.unwrap().pending;
        if !pending.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(pending[0].name, "정하늘");
    assert_eq!(pending[0].reason, Some(collect_server::protocol::PendingReason::Online));
    let body = serde_json::json!({ "name": "정하늘" }).to_string();
    assert_eq!(api(port, "POST", "/agent/services/svc-1/approve", body.as_bytes(), Some("틀린 키")).await.status, 403);
    let ok = api(port, "POST", "/agent/services/svc-1/approve", body.as_bytes(), Some("svc-1-token")).await;
    assert_eq!(ok.status, 200, "{}", ok.message());
    assert_eq!(next_welcome(&mut ws2).await.name, "정하늘");
    let kicked = loop {
        let Some(Ok(Message::Text(t))) = ws.next().await else { panic!("연결이 끊겼습니다") };
        if let Ok(m @ ServerMsg::Kicked { .. }) = serde_json::from_str::<ServerMsg>(&t) {
            break m;
        }
    };
    assert!(matches!(kicked, ServerMsg::Kicked { reason: collect_server::protocol::KickReason::SwitchedDevice }));
    let mut ws = ws2;
    let s = status(port, "svc-1", "svc-1-token").await.status.unwrap();
    assert!(s.pending.is_empty() && s.online == 1);
    assert_eq!(s.state, ServiceState::Running);
    assert!(s.urls[0].ends_with(&format!(":{port}/q4")), "{:?}", s.urls);

    // 관리 키가 틀리면 상태도 볼 수 없다.
    assert!(status(port, "svc-1", "틀린 키").await.forbidden);
    assert!(status(port, "없는-id", "x").await.missing);

    // 지금 저장하고 끝내기 → 저장한 뒤 참여자에게 '끝났다'.
    let r = finish(port, "svc-1", "svc-1-token", true).await;
    assert_eq!(r.status, 200, "{}", r.message());
    let done = until(port, "svc-1", "svc-1-token", ServiceState::Done).await;
    let saved = PathBuf::from(done.saved_path.clone().unwrap());
    assert_eq!(saved, env.base().join("2026").join("예산").join("budget_취합.xlsx"));
    let summary: Vec<(String, usize)> = serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
    assert_eq!(summary[0].1, 1, "고친 칸 하나를 쓴다");
    assert!(!env.result_file("svc-1").exists(), "저장하면 취합 데이터는 지운다");
    assert!(!done.result_ready && !done.saved_on_host);
    let closing = loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) => {
                if let Ok(m @ ServerMsg::Closing { .. }) = serde_json::from_str::<ServerMsg>(&t) {
                    break m;
                }
            }
            other => panic!("closing을 받지 못했습니다: {other:?}"),
        }
    };
    assert!(matches!(closing, ServerMsg::Closing { ended: true, .. }));
    assert!(done.urls.is_empty());
    assert_eq!(request(port, "GET", "/api/session?s=q4", &[], b"").await.status, 404);

    // 같은 이름이 이미 있으면 덮지 않고 _2.
    finish(port, "svc-2", "svc-2-token", true).await;
    let done2 = until(port, "svc-2", "svc-2-token", ServiceState::Done).await;
    assert!(done2.saved_path.unwrap().ends_with("budget_취합_2.xlsx"));

    // 끝난 뒤 같은 경로를 바라면 다시 q4.
    let p3 = package(&env.data, "svc-3", "q4", "c.xlsx").await;
    let c3: Created = create(port, &p3).await.json();
    assert_eq!(c3.slug, "q4");
    // 저장 없이 끝내기.
    let cancelled: ServiceStatus = finish(port, "svc-3", "svc-3-token", false).await.json();
    assert_eq!(cancelled.state, ServiceState::Cancelled);
    assert!(!env.base().join("2026/예산/c.xlsx").exists());
    running.stop().await;
}

#[tokio::test]
async fn deadline_saves_and_failures_are_retried() {
    let env = Env::new("deadline");
    let running = env.start().await;
    let port = running.port();
    let p = package(&env.data, "svc-d", "hr", "인력.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);

    // 마감 전에는 아무것도 하지 않는다.
    assert!(running.agent.tick().is_empty());
    // 마감이 지나면 저장한다. 두 번 실패하고 세 번째에 된다.
    env.engine.fail_next(2);
    env.clock.set("2026-10-20T18:00");
    for h in running.agent.tick() {
        h.await.unwrap();
    }
    let s = status(port, "svc-d", "svc-d-token").await.status.unwrap();
    assert_eq!((s.state, s.attempts), (ServiceState::Saving, 1));
    assert!(s.last_error.is_some());
    for _ in 0..2 {
        for h in running.agent.tick() {
            h.await.unwrap();
        }
    }
    let s = status(port, "svc-d", "svc-d-token").await.status.unwrap();
    assert_eq!((s.state, s.attempts), (ServiceState::Done, 3));
    assert!(env.base().join("2026/예산/인력.xlsx").exists());

    // 세 번 모두 실패하면 '관리자 저장 대기'(취합 데이터를 남겼다) → 이 PC에서 다시 저장할 수도 있다.
    env.clock.set("2026-10-20T10:00");
    let p = package(&env.data, "svc-f", "hr", "실패.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);
    env.clock.set("2026-10-20T18:01");
    env.engine.fail_next(3);
    for _ in 0..3 {
        for h in running.agent.tick() {
            h.await.unwrap();
        }
    }
    let s = status(port, "svc-f", "svc-f-token").await.status.unwrap();
    assert_eq!((s.state, s.attempts), (ServiceState::AwaitingHost, 3));
    assert!(s.result_ready && s.excel);
    assert!(env.result_file("svc-f").exists());
    assert_eq!(request(port, "GET", "/api/session?s=hr", &[], b"").await.status, 404, "공유는 닫는다");
    // 옛 호스트 앱(관리 API 2)에는 '저장 실패'로 보인다.
    let body = serde_json::json!([{ "id": "svc-f", "token": "svc-f-token" }]).to_string();
    let headers = [("x-mm-agent", "2".to_string()), ("Content-Type", "application/json".to_string())];
    let old = request(port, "POST", "/agent/status", &headers, body.as_bytes()).await;
    assert_eq!(old.json::<Vec<StatusItem>>()[0].status.as_ref().unwrap().state, ServiceState::Failed);
    let r = api(port, "POST", "/agent/services/svc-f/retry", b"", Some("svc-f-token")).await;
    assert_eq!(r.status, 200, "{}", r.message());
    until(port, "svc-f", "svc-f-token", ServiceState::Done).await;
    assert!(!env.result_file("svc-f").exists());
    assert!(env.base().join("2026/예산/실패.xlsx").exists());
    running.stop().await;
}

#[tokio::test]
async fn without_excel_the_host_saves_the_collected_data() {
    use agent_protocol::HostSaved;
    use agent_protocol::client::{AgentClient, ClientError};
    use agent_protocol::save_data::SaveData;
    let env = Env::with_engine("no-excel", FakeEngine::without_excel());
    let running = env.start().await;
    let port = running.port();
    let info: AgentInfo = api(port, "GET", "/agent/info", b"", None).await.json();
    assert!(!info.excel);
    // Excel이 없어도 받는다(마감 저장은 관리자 PC에서).
    let p = package(&env.data, "svc-n", "q4", "결과.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);
    let client = AgentClient::new(&format!("127.0.0.1:{port}")).unwrap();
    let token = p.manifest.token.clone();

    // 서비스 중: 지금 상태를 받아도 서비스는 그대로다. 원본도 받을 수 있다.
    let live = SaveData::decode(&client.save_data("svc-n", &token).await.unwrap()).unwrap();
    assert!(live.live);
    assert_eq!((live.file_name.as_str(), live.sheets.len(), live.plan()[0].1.cells.len()), ("결과.xlsx", 1, 1));
    assert_eq!(client.source("svc-n", &token).await.unwrap(), b"PK fake xlsx");
    assert_eq!(status(port, "svc-n", &token).await.status.unwrap().state, ServiceState::Running);
    assert!(!env.result_file("svc-n").exists());
    let saved = HostSaved { saved_path: r"C:\관리자\결과.xlsx".into(), saved_at_ms: 1 };
    assert!(matches!(client.host_saved("svc-n", &token, &saved).await, Err(ClientError::Api { status: 409, .. })));
    assert!(matches!(client.save_data("svc-n", "틀린 키").await, Err(ClientError::Api { status: 403, .. })));

    // 마감: 취합 데이터만 남기고 관리자 저장 대기.
    env.clock.set("2026-10-20T18:00");
    for h in running.agent.tick() {
        h.await.unwrap();
    }
    let s = status(port, "svc-n", &token).await.status.unwrap();
    assert_eq!((s.state, s.attempts, s.result_ready, s.excel), (ServiceState::AwaitingHost, 0, true, false));
    assert!(env.result_file("svc-n").exists());
    assert_eq!(request(port, "GET", "/api/session?s=q4", &[], b"").await.status, 404, "공유는 닫는다");
    let r = api(port, "POST", "/agent/services/svc-n/retry", b"", Some(&token)).await;
    assert_eq!(r.status, 409);
    assert!(r.message().contains("Excel"), "{}", r.message());

    // 다시 켜도 그대로(세션 없이).
    running.stop().await;
    let running = env.start().await;
    let port = running.port();
    let client = AgentClient::new(&format!("127.0.0.1:{port}")).unwrap();
    let s = status(port, "svc-n", &token).await.status.unwrap();
    assert_eq!((s.state, s.result_ready), (ServiceState::AwaitingHost, true));
    assert!(running.agent.tick().is_empty());

    // 관리자 PC가 받아 저장하고 알린다 → 데이터를 지우고 끝낸다. 같은 알림을 다시 보내도 된다.
    let data = SaveData::decode(&client.save_data("svc-n", &token).await.unwrap()).unwrap();
    assert!(!data.live);
    assert_eq!(data.plan()[0].1.cells.len(), 1);
    let empty = HostSaved { saved_path: " ".into(), saved_at_ms: 1 };
    assert!(matches!(client.host_saved("svc-n", &token, &empty).await, Err(ClientError::Api { status: 400, .. })));
    let done = client.host_saved("svc-n", &token, &saved).await.unwrap();
    assert_eq!((done.state, done.saved_on_host, done.result_ready), (ServiceState::Done, true, false));
    assert_eq!(done.saved_path.as_deref(), Some(r"C:\관리자\결과.xlsx"));
    assert!(!env.result_file("svc-n").exists());
    assert_eq!(client.host_saved("svc-n", &token, &saved).await.unwrap().state, ServiceState::Done);
    assert!(matches!(client.save_data("svc-n", &token).await, Err(ClientError::Api { status: 409, .. })));
    running.stop().await;
}

#[tokio::test]
async fn a_save_cut_off_by_a_crash_counts_as_an_attempt() {
    let env = Env::new("crash");
    let running = env.start().await;
    let port = running.port();
    let p = package(&env.data, "svc-k", "k", "k.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);
    let data = api(port, "GET", "/agent/services/svc-k/save-data", b"", Some("svc-k-token")).await;
    assert_eq!(data.status, 200);
    running.stop().await;

    // 마감 저장의 마지막 시도 도중 꺼진 것처럼: 취합 데이터를 남겼고 엑셀 저장을 시작했다.
    std::fs::write(env.result_file("svc-k"), &data.body).unwrap();
    let path = env.data.join("services/svc-k/record.json");
    let mut record: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["state"] = "saving".into();
    record["resultFile"] = true.into();
    record["excelStartedMs"] = 1.into();
    record["retriesLeft"] = 0.into();
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    env.clock.set("2026-10-20T19:00");
    let running = env.start().await;
    let port = running.port();
    let s = status(port, "svc-k", "svc-k-token").await.status.unwrap();
    assert_eq!((s.state, s.attempts), (ServiceState::AwaitingHost, 1));
    assert!(s.last_error.unwrap().contains("도중"));
    // 이 PC에 Excel이 있으니 다시 저장할 수 있다.
    let r = api(port, "POST", "/agent/services/svc-k/retry", b"", Some("svc-k-token")).await;
    assert_eq!(r.status, 200, "{}", r.message());
    until(port, "svc-k", "svc-k-token", ServiceState::Done).await;
    assert!(env.base().join("2026/예산/k.xlsx").exists());
    running.stop().await;
}

#[tokio::test]
async fn services_come_back_after_restart() {
    let env = Env::new("restart");
    let running = env.start().await;
    let port = running.port();
    let mut later = package(&env.data, "svc-later", "a", "a.xlsx").await;
    later.manifest.deadline = "2026-10-21T18:00".into();
    let soon = package(&env.data, "svc-soon", "b", "b.xlsx").await;
    assert_eq!(create(port, &later).await.status, 200);
    assert_eq!(create(port, &soon).await.status, 200);
    running.stop().await;

    // 꺼진 사이 svc-soon의 마감이 지났다.
    env.clock.set("2026-10-20T19:00");
    let running = env.start().await;
    let port = running.port();
    let s = status(port, "svc-later", "svc-later-token").await.status.unwrap();
    assert_eq!(s.state, ServiceState::Running);
    assert_eq!(request(port, "GET", "/api/session?s=a", &[], b"").await.status, 200, "다시 공개");
    assert_eq!(status(port, "svc-soon", "svc-soon-token").await.status.unwrap().state, ServiceState::Saving);
    assert_eq!(request(port, "GET", "/api/session?s=b", &[], b"").await.status, 404);
    for h in running.agent.tick() {
        h.await.unwrap();
    }
    assert_eq!(status(port, "svc-soon", "svc-soon-token").await.status.unwrap().state, ServiceState::Done);
    assert!(env.base().join("2026/예산/b.xlsx").exists());
    running.stop().await;
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let env = Env::new("bad");
    let running = env.start().await;
    let port = running.port();

    // 헤더 없음 · 다른 판 · 브라우저.
    assert_eq!(request(port, "GET", "/agent/info", &[], b"").await.status, 400);
    let old = request(port, "GET", "/agent/info", &[("x-mm-agent", "99".into())], b"").await;
    assert_eq!(old.status, 426);
    assert!(old.message().contains("버전"));
    let browser = request(port, "GET", "/agent/info", &[agent_header(), ("Origin", "http://evil".into())], b"").await;
    assert_eq!(browser.status, 403);

    // 폴더: 기본 폴더 밖으로 못 나간다, 없는 폴더는 '저장할 때 만듦'.
    std::fs::create_dir_all(env.base().join("2026")).unwrap();
    let root: FolderList = api(port, "GET", "/agent/folders", b"", None).await.json();
    assert_eq!(root.folders, ["2026"]);
    let missing: FolderList = api(port, "GET", "/agent/folders?path=2026%2F%EC%83%88", b"", None).await.json();
    assert!(!missing.exists);
    assert_eq!(api(port, "GET", "/agent/folders?path=..", b"", None).await.status, 400);
    assert_eq!(api(port, "GET", "/agent/folders?path=C%3A%5CWindows", b"", None).await.status, 400);

    // 묶음 검사.
    assert_eq!(request(port, "POST", "/agent/services", &[agent_header()], b"garbage").await.status, 400);
    let good = package(&env.data, "svc-x", "q4", "x.xlsx").await;
    let mut p = good.clone();
    p.manifest.deadline = "2026-10-20T10:00".into();
    assert!(create(port, &p).await.message().contains("마감"), "지금은 마감이 될 수 없다");
    let mut p = good.clone();
    p.manifest.deadline = "2027-01-30T10:00".into();
    assert!(create(port, &p).await.message().contains("60일"));
    let mut p = good.clone();
    p.manifest.output.file_name = "x.xlsm".into();
    assert!(create(port, &p).await.message().contains("같은 형식"));
    let mut p = good.clone();
    p.manifest.output.dir = vec!["..".into()];
    assert_eq!(create(port, &p).await.status, 400);
    let mut p = good.clone();
    p.manifest.output.file_name = format!("{}.xlsx", "가".repeat(115));
    p.manifest.output.dir = vec!["가".repeat(100)];
    assert!(create(port, &p).await.message().contains("너무 깁니다"));
    let mut p = good.clone();
    p.store = b"not sqlite".to_vec();
    assert!(create(port, &p).await.message().contains("기록 파일"));
    assert_eq!(
        api(port, "GET", "/agent/info", b"", None).await.json::<AgentInfo>().services,
        0,
        "실패한 받기는 남지 않는다"
    );
    assert!(!env.data.join("services").join("svc-x").exists());
    running.stop().await;
}

#[tokio::test]
async fn host_client_talks_to_the_agent() {
    use agent_protocol::client::{AgentClient, ClientError};
    let env = Env::new("client");
    let running = env.start().await;
    let client = AgentClient::new(&format!("127.0.0.1:{}", running.port())).unwrap();
    let info = client.info().await.unwrap();
    assert_eq!(info.port, running.port());
    std::fs::create_dir_all(env.base().join("2026").join("새 폴더")).unwrap();
    let list = client.folders(&["2026".into()]).await.unwrap();
    assert_eq!(list.folders, ["새 폴더"]);
    assert!(matches!(client.folders(&["..".into()]).await, Err(ClientError::Api { status: 400, .. })));

    let p = package(&env.data, "svc-c", "q4", "c.xlsx").await;
    let created = client.create(&p).await.unwrap();
    assert_eq!(created.slug, "q4");
    let token = p.manifest.token.clone();
    let items =
        client.status(&[agent_protocol::StatusQuery { id: "svc-c".into(), token: token.clone() }]).await.unwrap();
    assert_eq!(items[0].status.as_ref().unwrap().state, ServiceState::Running);
    let err = client.reject("svc-c", &token, "없는 사람").await.unwrap_err();
    assert!(matches!(err, ClientError::Api { status: 400, .. }), "{err:?}");
    assert!(matches!(client.finish("svc-c", "틀린 키", true).await, Err(ClientError::Api { status: 403, .. })));
    client.finish("svc-c", &token, true).await.unwrap();
    until(running.port(), "svc-c", &token, ServiceState::Done).await;
    assert!(matches!(client.retry("svc-c", &token).await, Err(ClientError::Api { status: 409, .. })));
    running.stop().await;

    // 꺼진 에이전트
    assert!(matches!(client.info().await, Err(ClientError::Unreachable(_))));
}

/// 참여자 연결의 첫 메시지(IP 명단에 있으면 `known`).
async fn first_known(port: u16, slug: &str) -> Option<String> {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws?s={slug}")).await.unwrap();
    match tokio::time::timeout(Duration::from_millis(300), ws.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => match serde_json::from_str::<ServerMsg>(&t) {
            Ok(ServerMsg::Known { name }) => Some(name),
            _ => None,
        },
        _ => None,
    }
}

#[tokio::test]
async fn agent_ip_list_wins_and_received_lists_stay_per_service() {
    use collect_agent::admin::{Request, handle, handle_json};

    let env = Env::new("ipnames");
    std::fs::write(env.data.join("ip-names.json"), r#"{"127.0.0.1": "이서연"}"#).unwrap();
    let running = env.start().await;
    let port = running.port();
    let mut p = package(&env.data, "svc-i", "q4", "a.xlsx").await;
    p.manifest.ip_names = [("127.0.0.1", "다른이름"), ("10.1.2.3", "최도윤")]
        .into_iter()
        .map(|(ip, n)| (ip.to_string(), n.to_string()))
        .collect();
    assert_eq!(create(port, &p).await.status, 200);
    let agent = running.agent.clone();

    // 에이전트 명단이 이긴다.
    assert_eq!(first_known(port, "q4").await.as_deref(), Some("이서연"));
    let v = handle(&agent, Request::State).await.unwrap();
    assert_eq!(v.entries.len(), 1);
    assert_eq!((v.entries[0].ip.as_str(), v.entries[0].name.as_str()), ("127.0.0.1", "이서연"));
    let shadow: Vec<(String, bool)> = v.received.iter().map(|r| (r.ip.clone(), r.shadowed)).collect();
    assert_eq!(shadow, [("10.1.2.3".to_string(), false), ("127.0.0.1".to_string(), true)]);

    // 에이전트 명단에서 빼면 그 서비스는 넘겨받은 이름을 쓰고, 넘겨받은 명단에서도 빼면 이름을 묻는다.
    handle(&agent, Request::Remove { ip: "127.0.0.1".into() }).await.unwrap();
    assert_eq!(first_known(port, "q4").await.as_deref(), Some("다른이름"));
    let v = handle(&agent, Request::RemoveReceived { service: "svc-i".into(), ip: "127.0.0.1".into() }).await.unwrap();
    assert_eq!(v.received.len(), 1);
    assert_eq!(first_known(port, "q4").await, None);
    // 명단 밖 참여자(자동 승인)는 '명단 밖'에 보이고, 명단에 넣으면 그 이름으로 바로 들어온다.
    let mut ws = join_ws(port, "q4", "새사람").await;
    assert_eq!(next_welcome(&mut ws).await.name, "새사람");
    let mut v = handle(&agent, Request::State).await.unwrap();
    for _ in 0..50 {
        if !v.outsiders.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        v = handle(&agent, Request::State).await.unwrap();
    }
    assert_eq!((v.outsiders[0].name.as_str(), v.outsiders[0].ip.as_str()), ("새사람", "127.0.0.1"));
    handle(&agent, Request::Put { ip: "127.0.0.1".into(), name: "새사람".into() }).await.unwrap();
    assert_eq!(first_known(port, "q4").await.as_deref(), Some("새사람"));
    let file = std::fs::read_to_string(env.data.join("ip-names.json")).unwrap();
    assert!(file.contains("새사람"), "{file}");
    // 넘겨받은 명단을 에이전트 명단에 넣기(에이전트 명단에 있는 IP는 그대로).
    let v = handle(&agent, Request::AdoptReceived { service: "svc-i".into(), ip: None }).await.unwrap();
    assert_eq!(v.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["최도윤", "새사람"]);
    // 잘못된 파일·요청.
    assert!(handle(&agent, Request::ImportText { text: "{".into() }).await.unwrap_err().contains("JSON"));
    let bad: serde_json::Value = serde_json::from_str(&handle_json(&agent, r#"{"op":"nope"}"#).await).unwrap();
    assert_eq!(bad["ok"], false);
    let ok: serde_json::Value = serde_json::from_str(&handle_json(&agent, r#"{"op":"state"}"#).await).unwrap();
    assert_eq!(ok["view"]["entries"].as_array().map(Vec::len), Some(2));
    drop(ws);
    running.stop().await;

    // 다시 켜도 에이전트 명단과 넘겨받은 명단(뺀 것 포함)이 그대로다.
    let running = env.start().await;
    assert_eq!(first_known(running.port(), "q4").await.as_deref(), Some("새사람"));
    let v = handle(&running.agent, Request::State).await.unwrap();
    assert_eq!((v.entries.len(), v.received.len()), (2, 1));
    running.stop().await;
}

/// 관리자 연결(호스트 앱의 `HostLink`)과 그 연결이 받은 것.
struct Link {
    link: agent_protocol::link_client::HostLink,
    events: Arc<Mutex<Vec<agent_protocol::link_client::LinkEvent>>>,
}

impl Link {
    fn start(port: u16, id: &str, token: &str) -> Link {
        let client = agent_protocol::client::AgentClient::new(&format!("127.0.0.1:{port}")).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let link = agent_protocol::link_client::HostLink::start(&client, id, token, move |e| {
            seen.lock().unwrap().push(e);
        });
        Link { link, events }
    }

    /// 붙거나 멈출 때까지.
    async fn settle(&self) -> agent_protocol::link_client::LinkStatus {
        use agent_protocol::link_client::LinkStatus;
        let mut rx = self.link.subscribe();
        let wait = rx.wait_for(|s| *s != LinkStatus::Connecting);
        tokio::time::timeout(Duration::from_secs(10), wait).await.expect("연결 결과").unwrap().clone()
    }

    async fn host(&self, req: serde_json::Value) -> Result<serde_json::Value, String> {
        let req = serde_json::from_value(req).unwrap();
        self.link.call(agent_protocol::link::LinkCall::Host { req }).await
    }

    /// 밀어 준 것 중 `kind`(`snapshot`, `event` …)가 `pred`를 만족하는 것이 올 때까지.
    async fn pushed(&self, kind: &str, pred: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        use agent_protocol::link_client::LinkEvent;
        for _ in 0..250 {
            let found = self.events.lock().unwrap().iter().find_map(|e| match e {
                LinkEvent::Push(p) => {
                    let v = serde_json::to_value(p).unwrap();
                    (v["kind"] == kind && pred(&v["value"])).then(|| v["value"].clone())
                }
                _ => None,
            });
            if let Some(v) = found {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("‘{kind}’ 알림이 오지 않았습니다");
    }
}

#[tokio::test]
async fn admin_link_gives_the_host_full_control() {
    use agent_protocol::link::{LinkCall, LinkState};
    use agent_protocol::link_client::LinkStatus;
    use serde_json::json;

    let env = Env::new("link");
    let running = env.start().await;
    let port = running.port();
    let p = package(&env.data, "svc-l", "q4", "l.xlsx").await;
    let token = p.manifest.token.clone();
    assert_eq!(create(port, &p).await.status, 200);

    // 키·서비스·판이 맞아야 붙는다. 브라우저는 붙지 못한다.
    let wrong = Link::start(port, "svc-l", "틀린 키");
    assert!(matches!(wrong.settle().await, LinkStatus::Stopped(m) if m.contains("관리 키")));
    let missing = Link::start(port, "svc-없음", &token);
    assert!(matches!(missing.settle().await, LinkStatus::Stopped(m) if m.contains("없는 서비스")));
    let refused = |headers: Vec<(&'static str, String)>| async move {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("ws://127.0.0.1:{port}/agent/services/svc-l/host").into_client_request().unwrap();
        for (k, v) in headers {
            req.headers_mut().insert(k, v.parse().unwrap());
        }
        match tokio_tungstenite::connect_async(req).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => resp.status().as_u16(),
            other => panic!("거절해야 합니다: {:?}", other.map(|_| ())),
        }
    };
    assert_eq!(refused(vec![("x-mm-agent", "1".into()), ("x-mm-token", token.clone())]).await, 426, "옛 호스트 앱");
    let browser = vec![
        ("x-mm-agent", PROTOCOL.to_string()),
        ("x-mm-token", token.clone()),
        ("origin", format!("http://127.0.0.1:{port}")),
    ];
    assert_eq!(refused(browser).await, 403);

    let link = Link::start(port, "svc-l", &token);
    assert_eq!(link.settle().await, LinkStatus::Connected);
    link.pushed("status", |v| v["state"] == "running").await;
    link.pushed("snapshot", |_| true).await;
    let state: LinkState = serde_json::from_value(link.link.call(LinkCall::State).await.unwrap()).unwrap();
    assert_eq!(state.models.as_array().map(Vec::len), Some(1));
    assert_eq!(state.status.state, ServiceState::Running);

    // 참여자는 자동 승인으로 들어온다. 호스트가 끊으면 다시 승인해야 하고, 범위를 붙여 승인할 수 있다.
    let mut ws = join_ws(port, "q4", "이영희").await;
    assert_eq!(next_welcome(&mut ws).await.name, "이영희");
    link.host(json!({ "req": "participantKick", "name": "이영희" })).await.unwrap();
    let mut again = join_ws(port, "q4", "이영희").await;
    link.pushed("snapshot", |v| v["pending"].as_array().is_some_and(|p| p.iter().any(|x| x["name"] == "이영희"))).await;
    link.host(json!({ "req": "participantApprove", "name": "이영희", "sheet": 0, "range": "F5:F9", "note": "검토" }))
        .await
        .unwrap();
    assert_eq!(next_welcome(&mut again).await.name, "이영희");
    let view = link.host(json!({ "req": "configView", "sheet": 0 })).await.unwrap();
    let ranges = view["config"]["assignment"]["ranges"].as_array().unwrap().clone();
    assert!(
        ranges
            .iter()
            .any(|r| r["person"] == "이영희" && r["range"] == json!({ "row": 4, "col": 5, "rows": 5, "cols": 1 }))
    );

    // 칸 쓰기·채팅·히스토리.
    link.host(json!({ "req": "sheetSetCells", "sheet": 0, "cells": [{ "row": 4, "col": 5, "value": 4321 }] }))
        .await
        .unwrap();
    link.pushed("event", |v| v["type"] == "cells").await;
    let data = link.host(json!({ "req": "monitorGet", "sheet": 0 })).await.unwrap();
    let model: SheetModel = serde_json::from_value(data["model"].clone()).unwrap();
    assert_eq!(model.cell(collect_core::CellRef::new(4, 5)).unwrap().v, collect_core::CellValue::Number(4321.0));
    link.host(json!({ "req": "chatSend", "to": { "kind": "all" }, "text": "확인 부탁드립니다" })).await.unwrap();
    link.pushed("comms", |v| v["chat"].as_array().is_some_and(|c| c.iter().any(|m| m["text"] == "확인 부탁드립니다")))
        .await;
    let csv = link.host(json!({ "req": "historyCsv", "filter": {}, "offsetMinutes": 540 })).await.unwrap();
    assert!(csv["count"].as_u64().unwrap() >= 2, "{csv}");
    assert!(csv["csv"].as_str().unwrap().contains("4321"));

    // 마감: 비울 수 없고 범위 안이어야 한다. 바꾸면 에이전트가 그 시각에 저장한다. 마감 동작은 늘 '읽기 전용'.
    let meta = |deadline: serde_json::Value| {
        json!({ "req": "configApply", "sheet": 0, "edit": {
            "op": "setMeta", "title": "2026 예산", "description": "", "requester": "박지훈", "deadline": deadline } })
    };
    assert!(link.host(meta(json!(null))).await.unwrap_err().contains("마감"));
    assert!(link.host(meta(json!("  "))).await.unwrap_err().contains("마감"));
    assert!(link.host(meta(json!("2027-01-30T10:00"))).await.unwrap_err().contains("60일"));
    link.host(meta(json!("2026-10-21T12:00"))).await.unwrap();
    link.pushed("status", |v| v["deadline"] == "2026-10-21T12:00").await;
    let mut permissions = view["config"]["permissions"].clone();
    permissions["deadlineAction"] = json!("stopSharing");
    let edit =
        json!({ "req": "configApply", "sheet": 0, "edit": { "op": "setPermissions", "permissions": permissions } });
    let v = link.host(edit).await.unwrap();
    assert_eq!(v["config"]["permissions"]["deadlineAction"], "readOnly");
    assert_eq!(v["config"]["deadline"], "2026-10-21T12:00");
    env.clock.set("2026-10-20T18:30"); // 처음 마감은 지났다
    // 바꾼 마감까지 서비스한다(받은 지 1시간이 넘어 백업만 한다 — 저장은 시작하지 않는다).
    for h in running.agent.tick() {
        h.await.unwrap();
    }
    assert_eq!(
        status(port, "svc-l", &token).await.status.unwrap().state,
        ServiceState::Running,
        "바꾼 마감까지 서비스"
    );
    assert_eq!(running.agent.backups("svc-l").len(), 1);

    // 연결이 열려 있어도 에이전트는 바로 끝난다. 다시 켜도 바꾼 마감·값이 남아 있다.
    drop(ws);
    drop(again);
    tokio::time::timeout(Duration::from_secs(5), running.stop()).await.expect("관리자 연결이 끝내기를 막지 않는다");
    let running = env.start().await;
    let port = running.port();
    let s = status(port, "svc-l", &token).await.status.unwrap();
    assert_eq!((s.state, s.deadline.as_str()), (ServiceState::Running, "2026-10-21T12:00"));
    let link = Link::start(port, "svc-l", &token);
    assert_eq!(link.settle().await, LinkStatus::Connected);
    let data = link.host(json!({ "req": "monitorGet", "sheet": 0 })).await.unwrap();
    assert_eq!(data["view"]["config"]["deadline"], "2026-10-21T12:00");
    let model: SheetModel = serde_json::from_value(data["model"].clone()).unwrap();
    assert_eq!(model.cell(collect_core::CellRef::new(4, 5)).unwrap().v, collect_core::CellValue::Number(4321.0));
    // 호스트 PC의 IP 명단은 그 서비스의 넘겨받은 명단이 된다.
    let names = std::collections::BTreeMap::from([("127.0.0.1".to_string(), "박지훈".to_string())]);
    link.link.call(LinkCall::IpNames { names }).await.unwrap();
    assert_eq!(first_known(port, "q4").await.as_deref(), Some("박지훈"));

    // 저장을 시작하면 쓰기는 막히고(읽기는 된다), 끝나면 연결이 닫히고 다시 붙지 않는다.
    assert_eq!(finish(port, "svc-l", &token, true).await.status, 200);
    let service = running.agent.services_now().into_iter().find(|s| s.id == "svc-l").unwrap();
    let write = serde_json::from_value(json!({ "req": "snapshotTake", "label": "늦은 쓰기" })).unwrap();
    assert!(running.agent.host_request(&service, write).await.unwrap_err().contains("서비스 중이 아닙니다"));
    until(port, "svc-l", &token, ServiceState::Done).await;
    assert!(matches!(link.settle_stopped().await, LinkStatus::Stopped(m) if m.contains("서비스 중이 아닙니다")));
    running.stop().await;
}

impl Link {
    /// 멈출 때까지(끊긴 뒤 다시 붙어 보다가 거절당한다).
    async fn settle_stopped(&self) -> agent_protocol::link_client::LinkStatus {
        use agent_protocol::link_client::LinkStatus;
        let mut rx = self.link.subscribe();
        let wait = rx.wait_for(|s| matches!(s, LinkStatus::Stopped(_)));
        tokio::time::timeout(Duration::from_secs(10), wait).await.expect("연결이 멈춤").unwrap().clone()
    }
}

// ------------------------------------------------------------------ 백업

/// 서비스 중인 세션의 칸 하나를 바꾼다(참여자 입력처럼 변경 기록에 남는다).
async fn set_cell(running: &Running, id: &str, row: u32, value: f64) {
    let service = running.agent.services_now().into_iter().find(|s| s.id == id).unwrap();
    service
        .session()
        .unwrap()
        .with(move |s| {
            let at = collect_core::CellRef::new(row, 5);
            s.host_set(
                "정하늘",
                collect_core::history::BatchOrigin::Edit,
                0,
                vec![(at, collect_core::CellValue::Number(value))],
            );
        })
        .await
        .unwrap();
}

/// 시계를 맞추고 1초 점검을 한 번 돌린다(시작한 저장·백업을 기다린다).
async fn tick_at(env: &Env, running: &Running, t: &str) {
    env.clock.set(t);
    for h in running.agent.tick() {
        h.await.unwrap();
    }
}

fn backup_labels(running: &Running, id: &str) -> Vec<String> {
    running.agent.backups(id).iter().map(|b| b.label()).collect()
}

#[tokio::test]
async fn hourly_backups_keep_the_latest_three() {
    let env = Env::new("backup-hourly");
    let running = env.start().await;
    let port = running.port();
    let p = package(&env.data, "svc-b", "b", "b.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);

    // 받은 지 1시간이 안 됐으면 아직 없다.
    tick_at(&env, &running, "2026-10-20T10:59").await;
    assert!(backup_labels(&running, "svc-b").is_empty());
    for (i, t) in ["2026-10-20T11:00", "2026-10-20T12:00", "2026-10-20T13:00", "2026-10-20T14:00"].iter().enumerate() {
        set_cell(&running, "svc-b", 4, 100.0 + i as f64).await;
        tick_at(&env, &running, t).await;
    }
    assert_eq!(backup_labels(&running, "svc-b"), ["10/20 14:00", "10/20 13:00", "10/20 12:00"], "최근 3개");
    let dir = env.data.join("services/svc-b/backups");
    assert!(dir.join("backup-20261020-140000.sqlite").exists());
    assert!(!dir.join("backup-20261020-110000.sqlite").exists(), "가장 오래된 것은 지운다");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3, "다 쓰지 못한 파일이 남지 않는다");

    // 1시간이 안 됐으면 입력이 있어도 아직, 입력이 없으면 1시간이 지나도 건너뛴다(앞 백업이 밀려나지 않게).
    tick_at(&env, &running, "2026-10-20T14:30").await;
    tick_at(&env, &running, "2026-10-20T15:00").await;
    tick_at(&env, &running, "2026-10-20T16:00").await;
    assert_eq!(backup_labels(&running, "svc-b"), ["10/20 14:00", "10/20 13:00", "10/20 12:00"]);
    set_cell(&running, "svc-b", 5, 1.0).await;
    tick_at(&env, &running, "2026-10-20T16:30").await;
    assert_eq!(backup_labels(&running, "svc-b")[0], "10/20 14:00", "건너뛴 점검(16:00)부터 1시간이 아직 안 됐다");
    tick_at(&env, &running, "2026-10-20T17:00").await;
    assert_eq!(backup_labels(&running, "svc-b"), ["10/20 17:00", "10/20 14:00", "10/20 13:00"]);

    // 마감 뒤에는 백업하지 않는다(취합 데이터를 남기고 저장한다). 백업은 서비스 폴더에 그대로 남는다.
    tick_at(&env, &running, "2026-10-20T18:00").await;
    until(port, "svc-b", "svc-b-token", ServiceState::Done).await;
    tick_at(&env, &running, "2026-10-20T20:00").await;
    assert_eq!(backup_labels(&running, "svc-b").len(), 3);
    running.stop().await;
}

#[tokio::test]
async fn a_broken_store_comes_back_from_the_latest_backup() {
    use agent_protocol::save_data::SaveData;
    let env = Env::new("backup-restore");
    let running = env.start().await;
    let port = running.port();
    let p = package(&env.data, "svc-r", "r", "r.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);
    set_cell(&running, "svc-r", 4, 111.0).await;
    tick_at(&env, &running, "2026-10-20T11:00").await;
    set_cell(&running, "svc-r", 4, 222.0).await; // 백업 뒤 입력(되살리면 빠진다)
    running.stop().await;

    // 기록 파일이 손상되었다(WAL까지 — 새 파일로 바꿔 넣어 앞 연결이 늦게 쓰는 것과 섞이지 않게).
    let svc = env.data.join("services/svc-r");
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(svc.join(format!("session.sqlite{suffix}")));
    }
    std::fs::write(svc.join("session.sqlite"), "손상된 기록 파일".repeat(200)).unwrap();

    env.clock.set("2026-10-20T11:30");
    let running = env.start().await;
    let port = running.port();
    let s = status(port, "svc-r", "svc-r-token").await.status.unwrap();
    assert_eq!(s.state, ServiceState::Running, "{:?}", s.last_error);
    assert_eq!(request(port, "GET", "/api/session?s=r", &[], b"").await.status, 200, "이어서 취합한다");
    let data = api(port, "GET", "/agent/services/svc-r/save-data", b"", Some("svc-r-token")).await;
    let data = SaveData::decode(&data.body).unwrap();
    let value = data.parts.sheets[0].current.cell(collect_core::CellRef::new(4, 5)).unwrap().v.clone();
    assert_eq!(value, collect_core::CellValue::Number(111.0), "백업 시점의 값");
    assert!(svc.join("session.sqlite.broken").exists(), "손상된 파일은 옮겨 둔다");
    let o = running.agent.overview().into_iter().find(|o| o.id == "svc-r").unwrap();
    assert!(o.restored_from_ms.is_some());

    // 되살린 기록 파일에 이어서 기록하고 다음 백업도 남긴다.
    set_cell(&running, "svc-r", 4, 333.0).await;
    tick_at(&env, &running, "2026-10-20T12:30").await;
    assert_eq!(backup_labels(&running, "svc-r"), ["10/20 12:30", "10/20 11:00"]);
    running.stop().await;
    env.clock.set("2026-10-20T12:40");
    let running = env.start().await;
    let port = running.port();
    let data = api(port, "GET", "/agent/services/svc-r/save-data", b"", Some("svc-r-token")).await;
    let data = SaveData::decode(&data.body).unwrap();
    let value = data.parts.sheets[0].current.cell(collect_core::CellRef::new(4, 5)).unwrap().v.clone();
    assert_eq!(value, collect_core::CellValue::Number(333.0), "손상이 없으면 기록 파일(최신)로 이어 간다");
    running.stop().await;
}

#[tokio::test]
async fn a_backup_can_be_saved_as_a_workbook() {
    let env = Env::new("backup-export");
    let running = env.start().await;
    let port = running.port();
    let p = package(&env.data, "svc-x", "x", "x.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);
    set_cell(&running, "svc-x", 4, 111.0).await;
    tick_at(&env, &running, "2026-10-20T11:00").await;
    set_cell(&running, "svc-x", 5, 222.0).await; // 백업 뒤 입력(그 백업에는 없다)
    let backups = running.agent.backups("svc-x");
    assert_eq!(backups.len(), 1);
    let name = backups[0].name.clone();

    // 먼저 보일 경로: 저장할 폴더가 아직 없으면 기본 저장 폴더, 이름은 저장할 파일 + 백업 시각.
    let default = running.agent.backup_default_path("svc-x", &name).unwrap();
    assert_eq!(default, env.base().join("x_백업_20261020-1100.xlsx"));
    assert!(running.agent.backup_default_path("svc-x", "../x").is_none());

    let out = env.data.join("다른 곳").join("복구.xlsx");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    let saved = running.agent.export_backup("svc-x", &name, out.clone()).await.unwrap();
    assert_eq!(saved, out.display().to_string());
    // FakeEngine은 저장 계획 요약(시트마다 쓸 칸 수)을 쓴다: 넘기기 전 고친 칸 + 백업 전 입력 = 2(백업 뒤 입력은 없다).
    let summary: Vec<(String, usize)> = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(summary[0].1, 2);
    assert_eq!(
        status(port, "svc-x", "svc-x-token").await.status.unwrap().state,
        ServiceState::Running,
        "서비스는 그대로"
    );
    assert!(!env.data.join("export").join("svc-x").exists());
    assert_eq!(std::fs::read_dir(env.data.join("export")).map(|d| d.count()).unwrap_or(0), 0, "작업 폴더는 지운다");

    let bad = |r: Result<String, collect_agent::AgentError>| r.unwrap_err().status;
    assert_eq!(bad(running.agent.export_backup("svc-x", "../../session.sqlite", out.clone()).await), 400);
    assert_eq!(bad(running.agent.export_backup("svc-x", &name, out.with_extension("csv")).await), 400);
    assert_eq!(bad(running.agent.export_backup("없음", &name, out.clone()).await), 404);
    running.stop().await;

    // Excel이 없는 PC에서는 백업은 남기되 엑셀로 저장할 수 없다.
    let env = Env::with_engine("backup-export-no-excel", FakeEngine::without_excel());
    let running = env.start().await;
    let port = running.port();
    let p = package(&env.data, "svc-y", "y", "y.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);
    tick_at(&env, &running, "2026-10-20T11:00").await;
    let name = running.agent.backups("svc-y")[0].name.clone();
    let e = running.agent.export_backup("svc-y", &name, env.base().join("y.xlsx")).await.unwrap_err();
    assert_eq!(e.status, 409);
    assert!(e.message.contains("Excel"), "{}", e.message);
    running.stop().await;
}

// ------------------------------------------------------------------ 트레이 목록·저장 감시

fn tray_ids(running: &Running) -> Vec<String> {
    running.agent.tray_overview().into_iter().map(|o| o.id).collect()
}

#[tokio::test]
async fn finished_services_leave_the_tray_list_after_a_day() {
    let env = Env::new("tray-list");
    let running = env.start().await;
    let port = running.port();
    for (id, slug) in [("svc-t", "t"), ("svc-u", "u")] {
        let p = package(&env.data, id, slug, &format!("{slug}.xlsx")).await;
        assert_eq!(create(port, &p).await.status, 200);
    }
    // 10/20 10:00에 저장 없이 끝낸다. 다른 하나는 마감(10/20 18:00)이 지나 다음 날 09:59에 저장하고 끝난다.
    assert_eq!(finish(port, "svc-t", "svc-t-token", false).await.status, 200);
    assert_eq!(tray_ids(&running), ["svc-t", "svc-u"]);
    let mut changes = running.agent.subscribe();
    tick_at(&env, &running, "2026-10-21T09:59").await;
    assert_eq!(until(port, "svc-u", "svc-u-token", ServiceState::Done).await.state, ServiceState::Done);
    assert_eq!(tray_ids(&running), ["svc-t", "svc-u"], "끝난 지 하루가 되기 전에는 보인다");
    changes.mark_unchanged();

    // 끝난 지 24시간: 트레이 목록에서 빠지고 메뉴를 다시 그리게 한 번 알린다.
    tick_at(&env, &running, "2026-10-21T10:00").await;
    assert_eq!(tray_ids(&running), ["svc-u"]);
    assert!(changes.has_changed().unwrap());
    changes.mark_unchanged();
    tick_at(&env, &running, "2026-10-21T10:01").await;
    assert!(!changes.has_changed().unwrap(), "빠질 때 한 번만 알린다");

    // 관리 API·전체 목록은 그대로(관리자 앱은 계속 상태를 받는다).
    assert_eq!(running.agent.overview().len(), 2);
    assert_eq!(status(port, "svc-t", "svc-t-token").await.status.unwrap().state, ServiceState::Cancelled);
    // 늦지도 실패하지도 않은 저장은 진단 로그를 남기지 않는다.
    assert!(!running.agent.diag_log_path("svc-u").exists());
    assert!(running.agent.overview().iter().all(|o| o.diag_log.is_none() && !o.save_slow && o.save_step.is_none()));

    tick_at(&env, &running, "2026-10-22T09:59").await;
    assert!(tray_ids(&running).is_empty());
    running.stop().await;
}

/// 진단 로그에 `text`가 나올 때까지 기다려 읽는다.
async fn diag_log_with(running: &Running, id: &str, text: &str) -> String {
    let path = running.agent.diag_log_path(id);
    for _ in 0..250 {
        let log = std::fs::read_to_string(&path).unwrap_or_default();
        if log.contains(text) {
            return log;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("진단 로그에 ‘{text}’가 없습니다:\n{}", std::fs::read_to_string(&path).unwrap_or_default());
}

#[tokio::test]
async fn a_slow_save_is_flagged_and_logged() {
    let env = Env::new("slow-save");
    let running = env
        .start_with(|o| {
            o.slow_after = Duration::from_millis(100);
            o.diag_every = Duration::from_millis(100);
        })
        .await;
    let port = running.port();
    let p = package(&env.data, "svc-s", "s", "s.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);

    // 엔진이 통합문서를 여는 데서 멈춘다(DRM 로그인이 안 된 PC처럼).
    env.engine.hold(true);
    env.clock.set("2026-10-20T18:00");
    let saves = running.agent.tick();
    let mut slow = None;
    for _ in 0..250 {
        let s = status(port, "svc-s", "svc-s-token").await.status.unwrap();
        if s.save_slow {
            slow = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let s = slow.expect("저장 지연으로 알린다");
    assert_eq!(s.state, ServiceState::Saving);
    assert_eq!(s.save_step, Some(SaveStep::Open));
    assert!(s.save_started_ms.is_some());
    let o = running.agent.tray_overview().into_iter().find(|o| o.id == "svc-s").unwrap();
    assert!(o.save_slow);
    assert_eq!(o.save_step, Some(SaveStep::Open));

    // 지연된 때부터 진단 로그: 까닭, 단계 기록, 스냅숏(엔진이 살핀 것·원본 형식·저장할 파일), 간격마다 다시.
    let log = diag_log_with(&running, "svc-s", "진단 #2").await;
    assert!(log.contains("오래 끝나지 않아 진단 로그를 남깁니다"), "{log}");
    assert!(log.contains("단계: 통합문서를 여는 중"), "{log}");
    assert!(log.contains("시험용 엔진"), "{log}");
    assert!(log.contains("원본: source.xlsx"), "{log}");
    assert!(log.contains("DRM으로 암호화된 파일일 수 있습니다"), "시험 원본은 zip이 아니다: {log}");
    assert!(log.contains("저장할 파일: 아직 없음"), "{log}");
    assert_eq!(o.diag_log, Some(running.agent.diag_log_path("svc-s")));

    // 풀리면 저장하고 끝낸다: 지연 표시는 지우고 결과를 적는다. 프로세스 목록은 처음 한 번만.
    env.engine.hold(false);
    for h in saves {
        h.await.unwrap();
    }
    let s = status(port, "svc-s", "svc-s-token").await.status.unwrap();
    assert_eq!(s.state, ServiceState::Done);
    assert!(!s.save_slow && s.save_step.is_none() && s.save_started_ms.is_none());
    let log = diag_log_with(&running, "svc-s", "저장했습니다").await;
    assert_eq!(log.matches("실행 중인 프로세스").count(), 1, "{log}");
    running.stop().await;
}

#[tokio::test]
async fn a_failed_save_starts_a_diagnostic_log_for_the_next_tries() {
    let env = Env::new("save-diag-fail");
    let running = env.start().await;
    let port = running.port();
    let p = package(&env.data, "svc-x", "x", "x.xlsx").await;
    assert_eq!(create(port, &p).await.status, 200);

    // 첫 시도가 실패하면 그 자리에서 진단 로그를 남긴다(지연 전이라도).
    env.engine.fail_next(1);
    tick_at(&env, &running, "2026-10-20T18:00").await;
    let s = status(port, "svc-x", "svc-x-token").await.status.unwrap();
    assert_eq!((s.state, s.attempts), (ServiceState::Saving, 1));
    assert!(!s.save_slow);
    let log = diag_log_with(&running, "svc-x", "다음 저장 시도부터는").await;
    assert!(log.contains("실패해 진단 로그를 남깁니다"), "{log}");
    assert!(log.contains("저장 시도 1번째"), "{log}");
    assert!(log.contains("시험용 저장 실패"), "{log}");
    assert!(log.contains("진단 #1"), "{log}");
    assert!(!log.contains("앞 시도가 실패해"), "{log}");

    // 다음 시도는 처음부터 남긴다(같은 파일에 이어 쓴다).
    tick_at(&env, &running, "2026-10-20T18:01").await;
    assert_eq!(status(port, "svc-x", "svc-x-token").await.status.unwrap().state, ServiceState::Done);
    let log = diag_log_with(&running, "svc-x", "저장했습니다").await;
    assert!(log.contains("앞 시도가 실패해 이번 시도는 처음부터 진단 로그를 남깁니다"), "{log}");
    assert!(log.contains("저장 시도 2번째"), "{log}");
    assert!(log.find("시험용 저장 실패").unwrap() < log.find("저장했습니다").unwrap());
    running.stop().await;
}
