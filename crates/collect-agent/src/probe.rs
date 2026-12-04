//! 저장 진단 스냅숏(Windows): 엑셀 저장이 멈췄거나 실패했을 때 진단 로그([`crate::save_watch`])에 적을 것.
//!
//! - 저장 프로세스·그 Excel이 살아 있는지, Excel이 쓴 CPU 시간(늘지 않으면 대화 상자·로그인 등을 기다리며 멈춘 것).
//! - 최상위 창: Excel 프로세스의 창(숨은 것 포함 — 열린 대화 상자 `#32770`), 화면에 보이는 그 밖의 창(DRM 로그인 창 등).
//! - 화면 잠금 여부(잠겨 있으면 로그인 창에 아무도 답할 수 없다), 사용자, 실행 중인 프로세스 이름(DRM 클라이언트가 떠 있는지).
//!
//! 에이전트 PC 안의 로그 파일에만 남긴다(밖으로 보내지 않는다).

use std::collections::BTreeMap;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
};
use windows::core::BOOL;

use crate::engine::{Probe, ProbeTarget};

/// `GetExitCodeProcess`가 돌려주는 '아직 실행 중'.
const STILL_ACTIVE: u32 = 259;
/// 화면에 보이는 다른 창은 이만큼만 적는다.
const MAX_OTHER_WINDOWS: usize = 30;

/// 진단 스냅숏을 뜬다(블로킹 — `spawn_blocking`에서 부른다).
pub fn snapshot(target: ProbeTarget) -> Probe {
    let names = process_names();
    let name_of = |pid: u32| names.get(&pid).cloned().unwrap_or_else(|| "?".into());
    let mut lines = Vec::new();
    if let Some(pid) = target.worker {
        lines.push(format!("저장 프로세스 {pid}: {}", process_state(pid).0));
    }
    let mut excel_cpu_ms = None;
    match target.excel {
        Some(pid) => {
            let (state, cpu) = process_state(pid);
            excel_cpu_ms = cpu;
            let cpu = cpu.map_or_else(String::new, |ms| format!(", CPU {:.1}초", ms as f64 / 1000.0));
            lines.push(format!("Excel {pid}: {state}{cpu}"));
        }
        None => lines.push("Excel: 아직 띄우지 않았거나 번호를 받지 못했습니다".into()),
    }

    let windows = top_windows();
    if let Some(excel) = target.excel {
        let mine: Vec<String> = windows.iter().filter(|w| w.pid == excel).map(Window::describe).collect();
        if mine.is_empty() {
            lines.push("Excel 창: 없음".into());
        } else {
            lines.push(format!("Excel 창({}개 — #32770은 대화 상자):", mine.len()));
            lines.extend(mine.into_iter().map(|w| format!("  {w}")));
        }
    }
    let skip = |w: &Window| {
        Some(w.pid) == target.excel
            || !w.visible
            || w.title.trim().is_empty()
            || matches!(w.class.as_str(), "Progman" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
    };
    let others: Vec<&Window> = windows.iter().filter(|w| !skip(w)).collect();
    if others.is_empty() {
        lines.push("화면에 보이는 다른 창: 없음".into());
    } else {
        lines.push(format!("화면에 보이는 다른 창({}개 — DRM 로그인 창이 있는지 보세요):", others.len()));
        for w in others.iter().take(MAX_OTHER_WINDOWS) {
            lines.push(format!("  {} — {}", w.describe(), name_of(w.pid)));
        }
        if others.len() > MAX_OTHER_WINDOWS {
            lines.push(format!("  … 외 {}개", others.len() - MAX_OTHER_WINDOWS));
        }
    }

    lines.push(format!("화면 잠금: {}", lock_state()));
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        (_, Ok(u)) => u,
        _ => "알 수 없음".into(),
    };
    lines.push(format!("사용자: {user}"));
    if target.processes {
        let mut all: Vec<&String> = names.values().collect();
        all.sort_by_key(|n| n.to_lowercase());
        all.dedup();
        let list: Vec<&str> = all.iter().map(|s| s.as_str()).collect();
        lines.push(format!("실행 중인 프로세스({}종): {}", list.len(), list.join(", ")));
    }
    Probe { excel_cpu_ms, lines }
}

/// 프로세스 상태 글자와 CPU 시간(ms, 커널 + 사용자).
fn process_state(pid: u32) -> (String, Option<u64>) {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return ("찾을 수 없음(이미 끝났을 수 있음)".into(), None);
        };
        let mut code = 0u32;
        let state = match GetExitCodeProcess(h, &mut code) {
            Ok(()) if code == STILL_ACTIVE => "실행 중".to_string(),
            Ok(()) => format!("끝남(종료 코드 {code})"),
            Err(e) => format!("상태를 알 수 없음({e})"),
        };
        let (mut created, mut exited, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let cpu = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user)
            .ok()
            .map(|()| (filetime_100ns(kernel) + filetime_100ns(user)) / 10_000);
        let _ = CloseHandle(h);
        (state, cpu)
    }
}

fn filetime_100ns(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

/// 실행 중인 프로세스 번호 → 실행 파일 이름.
fn process_names() -> BTreeMap<u32, String> {
    let mut out = BTreeMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            out.insert(e.th32ProcessID, wide(&e.szExeFile));
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

fn wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

struct Window {
    pid: u32,
    visible: bool,
    title: String,
    class: String,
}

impl Window {
    fn describe(&self) -> String {
        format!("[{}] \"{}\" ({})", if self.visible { "보임" } else { "숨김" }, self.title, self.class)
    }
}

/// 최상위 창 모두(위에 있는 것부터).
fn top_windows() -> Vec<Window> {
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let out = &mut *(lparam.0 as *mut Vec<Window>);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let mut title = [0u16; 512];
            let n = GetWindowTextW(hwnd, &mut title).max(0) as usize;
            let mut class = [0u16; 256];
            let m = GetClassNameW(hwnd, &mut class).max(0) as usize;
            out.push(Window {
                pid,
                visible: IsWindowVisible(hwnd).as_bool(),
                title: String::from_utf16_lossy(&title[..n]),
                class: String::from_utf16_lossy(&class[..m]),
            });
        }
        BOOL(1)
    }
    let mut out: Vec<Window> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut Vec<Window> as isize));
    }
    out
}

/// 화면 잠금 여부: 입력 데스크톱이 `Default`면 잠기지 않음(잠기면 `Winlogon`이거나 열 수 없다).
fn lock_state() -> String {
    unsafe {
        let Ok(desk) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) else {
            return "잠김(입력 데스크톱을 열 수 없음 — 잠금 화면이거나 다른 사용자로 전환됨)".into();
        };
        let mut buf = [0u16; 256];
        let mut need = 0u32;
        let name = GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut need),
        )
        .map(|()| wide(&buf))
        .unwrap_or_default();
        let _ = CloseDesktop(desk);
        match name.as_str() {
            "Default" => "잠기지 않음".into(),
            "" => "알 수 없음".into(),
            other => format!("잠김(입력 데스크톱: {other})"),
        }
    }
}
