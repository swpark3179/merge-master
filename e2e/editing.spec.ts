import type { Browser, BrowserContext, Page } from "@playwright/test";
import { expect, test } from "@playwright/test";

import { enter } from "./join";

// 4단계 동시 편집: 개발 서버(collect-dev-server --required F --dev-admin)에 여러 브라우저를 붙여 확인한다.
// 서버 상태가 테스트 사이에 남으므로 테스트마다 다른 사람(행)을 쓴다.
// 열: F 신청 금액(숫자·천원·필수) · G 증감률(수식) · H 산출 근거(글자) · I 집행 시기(목록)
// 행(0부터): 최도윤 7–11 · 정하늘 17–21 · 한지우 22–26 · 오세린 27–31 · 김민지 12–16

const F = 5;
const G = 6;
const H = 7;
const I = 8;

const unique = (prefix: string) => `${prefix}${Date.now() % 100000}`;

// 테스트마다 연 브라우저는 닫는다(남아 있으면 다음 테스트에서 같은 이름이 '접속 중'이 된다).
const contexts: BrowserContext[] = [];
test.afterEach(async () => {
  for (const c of contexts.splice(0)) await c.close();
});

async function newPage(browser: Browser): Promise<Page> {
  const context = await browser.newContext();
  contexts.push(context);
  return context.newPage();
}

async function open(browser: Browser, name: string, path = "/q4"): Promise<Page> {
  const page = await newPage(browser);
  await enter(page, name, path);
  return page;
}

const cell = (page: Page, r: number, c: number) => page.locator(`.mmg-cell[data-r="${r}"][data-c="${c}"]`);
// 다른 사람의 커서·편집 잠금 표시(칸 위 겹). 칸과 같은 좌표(병합이면 왼쪽 위)를 단다.
const mark = (page: Page, r: number, c: number) => page.locator(`.mmg-mark[data-r="${r}"][data-c="${c}"]`);
const text = (page: Page, r: number, c: number) => cell(page, r, c).locator(".mmg-text");

async function typeInto(page: Page, r: number, c: number, value: string, key = "Enter") {
  await cell(page, r, c).click();
  await page.keyboard.type(value);
  await page.keyboard.press(key);
}

async function paste(page: Page, tsv: string) {
  await page.evaluate((data) => {
    const dt = new DataTransfer();
    dt.setData("text/plain", data);
    const target = document.activeElement ?? document.body;
    target.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
  }, tsv);
}

test("그리드에서 입력하면 정규화되어 다른 사람에게 바로 보이고 진행률이 오른다", async ({ browser }) => {
  const a = await open(browser, "정하늘");
  const b = await open(browser, "최도윤");
  const before = await a.locator(".mine-progress b").textContent();
  await typeInto(a, 17, F, "9,800");
  await expect(text(a, 17, F)).toHaveText("9,800");
  await expect(a.locator(".cell-detail .addr")).toHaveText("F19"); // Enter는 아래 칸으로
  await expect(text(b, 17, F)).toHaveText("9,800");
  await expect(a.locator(".mine-progress b")).not.toHaveText(before!);
  await expect(a.locator(".status")).toContainText("내 변경 1건");
  // 남의 행은 입력할 수 없다(알림).
  await cell(a, 7, F).click();
  await a.keyboard.type("1");
  await expect(a.locator(".toast")).toContainText("이 칸은 입력할 수 없습니다");
  await expect(text(a, 7, F)).not.toHaveText("1");
});

test("형식이 맞지 않으면 편집기에 오류가 보이고, Esc로 취소한다", async ({ browser }) => {
  const a = await open(browser, "정하늘");
  await typeInto(a, 18, F, "구천팔백");
  await expect(a.locator(".cell-error")).toContainText("숫자만 입력할 수 있습니다(천원 단위)");
  await a.keyboard.press("Escape");
  await expect(a.locator(".cell-error")).toHaveCount(0);
  await expect(text(a, 18, F)).toHaveText("");
  // F2로 고치기: 숫자는 서식 없이 편집기에 들어간다.
  await cell(a, 17, F).click();
  await a.keyboard.press("F2");
  await expect(a.getByLabel("셀 입력")).toHaveValue("9800");
  await a.keyboard.press("Escape");
});

test("편집 중인 칸은 다른 사람에게 잠기고, 확정하거나 호스트가 풀면 풀린다", async ({ browser, request }) => {
  // 정하늘의 H18:H22를 새 참여자에게도 범위 배정해 두 사람이 같은 칸을 편집할 수 있게 한다.
  const helper = unique("공유");
  const b = await newPage(browser);
  await enter(b, helper, "/q4", "H18:H22");
  const a = await open(browser, "정하늘");

  await cell(a, 17, H).click();
  await a.keyboard.type("간담회");
  await expect(a.locator(".status")).toContainText("H18 편집 중");
  await expect(mark(b, 17, H).locator(".lock-tag")).toHaveText("정하늘");
  await cell(b, 17, H).click();
  await expect(b.locator(".hint-bar.lock")).toContainText("정하늘 님이 입력 중입니다");
  await b.keyboard.type("x");
  await expect(b.locator(".toast").last()).toContainText("정하늘 님이 입력 중입니다");
  await b.getByRole("button", { name: "끝나면 알려 주기" }).click();

  await a.keyboard.type(" 4회");
  await a.keyboard.press("Enter");
  await expect(mark(b, 17, H).locator(".lock-tag")).toHaveCount(0);
  await expect(text(b, 17, H)).toHaveText("간담회 4회");
  await expect(b.locator(".toast", { hasText: "H18 칸을 이제 입력할 수 있습니다" })).toBeVisible();

  // 편집기를 열어 둔 채 자리를 비우면 호스트가 잠금을 푼다.
  await cell(a, 18, H).click();
  await a.keyboard.type("임시");
  await expect(mark(b, 18, H).locator(".lock-tag")).toBeVisible();
  const snap = await (await request.get("/__dev/snapshot")).json();
  expect(snap.participants.find((p: { name: string }) => p.name === "정하늘").editing).toEqual({
    sheet: 0,
    row: 18,
    col: H,
  });
  expect((await request.post("/__dev/unlock", { data: { name: "정하늘" } })).ok()).toBe(true);
  await expect(a.locator(".toast", { hasText: "호스트가 편집 잠금을 해제했습니다" })).toBeVisible();
  await expect(mark(b, 18, H).locator(".lock-tag")).toHaveCount(0);
  await expect(text(a, 18, H)).toHaveText("");
});

test("한글 입력(IME 확정)도 첫 글자부터 받는다", async ({ browser }) => {
  const a = await open(browser, "정하늘");
  await cell(a, 20, H).click();
  // IME는 keydown 없이 조합한 글자가 편집기에 들어온다(insertText가 같은 경로).
  await a.keyboard.insertText("한글 산출 근거");
  await expect(a.locator(".cell-editor.on")).toBeVisible();
  await a.keyboard.press("Enter");
  await expect(text(a, 20, H)).toHaveText("한글 산출 근거");
});

test("끊긴 사이 같은 칸을 다른 사람이 바꿨으면 내 값으로 덮어쓰고 알린다", async ({ browser, request }) => {
  const helper = unique("충돌");
  const b = await newPage(browser);
  await enter(b, helper, "/q4", "H28:H32");
  const a = await open(browser, "오세린");
  await a.evaluate(() => window.__mmTest!.offline(true));
  await typeInto(a, 30, H, "오프라인 값");
  await typeInto(b, 30, H, "먼저 넣은 값");
  await expect(text(b, 30, H)).toHaveText("먼저 넣은 값");
  await a.evaluate(() => window.__mmTest!.offline(false));
  await expect(
    a.locator(".toast", { hasText: "H31: 다른 사람이 먼저 바꾼 값을 내 입력으로 덮어썼습니다" }),
  ).toBeVisible();
  await expect(text(b, 30, H)).toHaveText("오프라인 값");
});

test("범위를 지우고 Ctrl+Z로 되돌리며, Ctrl+Y로 다시 실행한다", async ({ browser }) => {
  const a = await open(browser, "한지우");
  const b = await open(browser, "최도윤");
  await typeInto(a, 22, F, "100");
  await a.keyboard.type("200");
  await a.keyboard.press("Enter");
  await expect(text(b, 23, F)).toHaveText("200");
  await cell(a, 22, F).click();
  await cell(a, 23, F).click({ modifiers: ["Shift"] });
  await a.keyboard.press("Delete");
  await expect(text(a, 22, F)).toHaveText("");
  await expect(text(b, 23, F)).toHaveText("");
  await a.keyboard.press("Control+z");
  await expect(text(a, 22, F)).toHaveText("100");
  await expect(text(b, 23, F)).toHaveText("200");
  await a.keyboard.press("Control+y");
  await expect(text(b, 22, F)).toHaveText("");
  await a.keyboard.press("Control+z");
  await expect(text(b, 22, F)).toHaveText("100");
});

test("Excel에서 복사한 표를 붙여넣으면 형식을 검사해 한 번에 반영한다", async ({ browser }) => {
  const a = await open(browser, "한지우");
  const b = await open(browser, "최도윤");
  await cell(a, 22, H).click();
  await paste(a, "강사료 2회\t1분기\r\n교재 30권\t5분기\r\n");
  await expect(text(b, 22, H)).toHaveText("강사료 2회");
  await expect(text(b, 22, I)).toHaveText("1분기");
  await expect(text(b, 23, H)).toHaveText("교재 30권");
  await expect(a.locator(".toast")).toContainText("형식이 맞지 않는 1칸");
  await expect(text(a, 23, I)).toHaveText("");
  // 한 칸을 범위에 붙이면 범위를 채운다.
  await cell(a, 25, F).click();
  await cell(a, 26, F).click({ modifiers: ["Shift"] });
  await paste(a, "1,500\r\n");
  await expect(text(b, 25, F)).toHaveText("1,500");
  await expect(text(b, 26, F)).toHaveText("1,500");
});

test("목록 칸은 드롭다운에서 고른다", async ({ browser }) => {
  const a = await open(browser, "오세린");
  await cell(a, 27, I).click();
  await a.getByRole("button", { name: "목록 열기" }).click();
  await a.locator(".cell-list").getByRole("option", { name: "2분기" }).click();
  await expect(text(a, 27, I)).toHaveText("2분기");
  // Alt+↓로 열면 지금 값(2분기)에서 시작한다.
  await cell(a, 28, I).click();
  await a.keyboard.press("Alt+ArrowDown");
  await a.keyboard.press("ArrowDown");
  await a.keyboard.press("Enter");
  await expect(text(a, 28, I)).toHaveText("3분기");
});

test("끊긴 동안의 입력은 대기열에 남았다가(새로 고쳐도) 다시 연결되면 보낸다", async ({ browser }) => {
  const a = await open(browser, "오세린");
  const b = await open(browser, "최도윤");
  await a.evaluate(() => window.__mmTest!.offline(true));
  await expect(a.locator(".status")).toContainText("오프라인");
  await typeInto(a, 29, F, "500");
  await typeInto(a, 30, F, "600");
  await expect(a.locator(".status")).toContainText("입력 2건이 대기 중");
  await expect(text(a, 29, F)).toHaveText("500");
  await expect(text(b, 29, F)).toHaveText("");
  // 끊긴 채 새로 고침: 대기열은 브라우저(IndexedDB)에 남아 있다가 다시 들어오면 보낸다.
  await a.reload();
  await expect(a.locator(".status")).toContainText("실시간 동기화");
  await expect(text(b, 29, F)).toHaveText("500");
  await expect(text(b, 30, F)).toHaveText("600");
  await expect(a.locator(".status")).not.toContainText("대기 중");

  // 새로 고치지 않고 다시 연결해도 보낸다.
  await a.evaluate(() => window.__mmTest!.offline(true));
  await typeInto(a, 31, F, "700");
  await a.evaluate(() => window.__mmTest!.offline(false));
  await expect(text(b, 31, F)).toHaveText("700");
});

test("수식 결과(재계산)가 모두에게 반영된다", async ({ browser, request }) => {
  const a = await open(browser, "최도윤");
  expect((await request.post("/__dev/formulas", { data: [["G11", 0.065]] })).ok()).toBe(true);
  await expect(text(a, 10, G)).toHaveText("+6.5%");
});

test("행 단위 폼(1g): 형식별 입력·자동 저장·이력·다음 미입력", async ({ browser }) => {
  const a = await open(browser, "김민지");
  const b = await open(browser, "최도윤");
  await a.getByRole("tab", { name: "행 단위" }).click();
  await expect(a.getByLabel("내 담당 행")).toContainText("내 담당 행");
  await a.getByLabel("내 담당 행").getByRole("button").filter({ hasText: /^13/ }).first().click();
  await expect(a.locator(".row-head")).toContainText("13행");
  await expect(a.locator(".summary-band")).toContainText("교육훈련비");
  const amount = a.getByLabel(/신청 금액/);
  await amount.fill("구천");
  await expect(a.locator(".field-note.error")).toContainText("숫자만");
  await amount.fill("3,500");
  await a.getByLabel(/산출 근거/).click(); // 칸을 벗어나면 저장
  await expect(text(b, 12, F)).toHaveText("3,500");
  await expect(a.locator(".row-history")).toContainText("(빈 값) → 3,500");
  await a.getByRole("radio", { name: "3분기" }).click();
  await expect(text(b, 12, I)).toHaveText("3분기");
  await expect(a.locator(".compare")).toContainText("같은 비목 비교");
  await a.getByRole("button", { name: "다음 미입력 ›" }).click();
  await expect(a.locator(".row-head")).not.toContainText("13행");
  await a.getByRole("button", { name: "그리드에서 이 행 보기 →" }).click();
  await expect(a.locator(".cell-detail .addr")).toHaveText(/^F\d+$/);
});

test("조회조건·내 담당만·필수 미입력만 필터", async ({ browser }) => {
  const a = await open(browser, "최도윤");
  await expect(a.getByTestId("row-count")).toContainText("행 · 내 담당");
  // 조회조건 콤보는 펼치면 검색 칸이 있다(항목이 많아도 찾기 쉽게). 검색해서 여러 개를 고를 수 있다.
  const combo = a.getByRole("combobox", { name: "부서 조회조건" });
  const count = async () => Number((await a.getByTestId("row-count").textContent())!.match(/표시 ([\d,]+)행/)![1]);
  await combo.click();
  await a.getByLabel("부서 검색").fill("재무");
  await expect(a.getByRole("option")).toHaveText(["검색 결과 모두 선택 (1)", "재무팀"]);
  await a.getByRole("option", { name: "재무팀" }).click();
  await expect(a.getByRole("option", { name: "재무팀" })).toHaveAttribute("aria-selected", "true");
  await expect(combo).toHaveText(/재무팀/);
  await expect(a.getByTestId("row-count")).toContainText("표시");
  const one = await count();
  const shown = await a.locator(".mmg-left .mmg-rowhead").count();
  expect(shown).toBeLessThan(40);
  // 목록은 열린 채로: 검색어를 지우고 하나 더 고르면 두 부서가 함께 보인다.
  await a.getByLabel("부서 검색").fill("");
  const second = (await a.getByRole("option").allTextContents()).find((o) => o !== "전체" && o !== "재무팀")!;
  await a.getByRole("option", { name: second, exact: true }).click();
  await expect(combo).toHaveText(/재무팀 외 1/);
  await expect.poll(count).toBeGreaterThan(one);
  // 다시 누르면 뺀다. Esc로 닫는다.
  await a.getByRole("option", { name: second, exact: true }).click();
  await expect.poll(count).toBe(one);
  await a.keyboard.press("Escape");
  await expect(a.getByRole("listbox")).toHaveCount(0);
  await expect(combo).toHaveText(/재무팀/);
  await a.getByRole("button", { name: "필터 지우기" }).click();
  await expect(combo).toHaveText(/전체/);
  // 담당자 없는 행도 '내 담당'에 든다는 것을 이름에서 알린다.
  await expect(a.locator(".filter-bar")).toContainText("내 담당만 (담당자 없는 행 포함)");
  await a.getByLabel("내 담당만").check();
  await expect(a.getByTestId("row-count")).toContainText("표시 170행");
  await a.getByLabel("필수 미입력만").check();
  await expect(a.getByTestId("row-count")).toContainText("표시");
});

test("서식 정책: 배경색만 허용하면 채우기만 쓸 수 있다", async ({ browser, request }) => {
  const a = await open(browser, "정하늘");
  await expect(a.getByText("서식은 호스트가 관리합니다")).toBeVisible();
  expect((await request.post("/__dev/config", { data: { format: "fillOnly" } })).ok()).toBe(true);
  await expect(a.getByText("배경색만 바꿀 수 있습니다")).toBeVisible();
  await expect(a.getByRole("button", { name: "굵게" })).toBeDisabled();
  await cell(a, 19, H).click();
  await a.getByLabel("채우기", { exact: true }).click();
  await a.getByRole("button", { name: "노랑", exact: true }).click();
  await expect(cell(a, 19, H)).toHaveCSS("background-color", "rgb(255, 243, 176)");
  // 새 색(빨강·진한 노랑·진한 파랑).
  await a.getByLabel("채우기", { exact: true }).click();
  await a.getByRole("button", { name: "진한 노랑", exact: true }).click();
  await expect(cell(a, 19, H)).toHaveCSS("background-color", "rgb(255, 255, 0)");
  // 글자색·맞춤은 '허용'일 때만.
  await expect(a.getByRole("button", { name: "가운데 맞춤" })).toBeDisabled();
  await request.post("/__dev/config", { data: { format: "none" } });
});

test("서식 허용이면 글자색·맞춤도 바꾼다", async ({ browser, request }) => {
  const a = await open(browser, "정하늘");
  const b = await open(browser, "최도윤");
  expect((await request.post("/__dev/config", { data: { format: "all" } })).ok()).toBe(true);
  try {
    await expect(a.getByRole("button", { name: "가운데 맞춤" })).toBeEnabled();
    await cell(a, 20, H).click();
    await a.getByLabel("글자색", { exact: true }).click();
    await a.getByRole("button", { name: "글자 빨강" }).click();
    await expect(cell(a, 20, H)).toHaveCSS("color", "rgb(234, 42, 42)");
    await a.getByRole("button", { name: "가운데 맞춤" }).click();
    await expect(cell(a, 20, H)).toHaveCSS("justify-content", "center");
    await expect(a.getByRole("button", { name: "가운데 맞춤" })).toHaveAttribute("aria-pressed", "true");
    await expect(cell(b, 20, H)).toHaveCSS("justify-content", "center"); // 모두에게 보인다(남의 행이라 글자는 회색)
    // 다시 누르면 일반 맞춤.
    await a.getByRole("button", { name: "가운데 맞춤" }).click();
    await expect(cell(a, 20, H)).not.toHaveCSS("justify-content", "center");
  } finally {
    await request.post("/__dev/config", { data: { format: "none" } });
  }
});

test("남의 행 '누구나 편집'이면 남의 행 입력 칸도 내 칸처럼 흰 바탕으로 보인다", async ({ browser, request }) => {
  const a = await open(browser, "한지우");
  const D = 3;
  const bg = (r: number, c: number) => cell(a, r, c).evaluate((el) => getComputedStyle(el).backgroundColor);
  // 읽기 전용(개발 서버 기본)이면 남의 행(최도윤 7–11)은 회색, 내 행(22–26)과 다르다.
  await expect(cell(a, 9, H)).toHaveClass(/deco-others/);
  const mine = await bg(23, H);
  expect(await bg(9, H)).not.toBe(mine);
  expect((await request.post("/__dev/config", { data: { othersRows: "editable" } })).ok()).toBe(true);
  try {
    await expect(cell(a, 9, H)).not.toHaveClass(/deco-others/);
    expect(await bg(9, H)).toBe(mine);
    await expect(cell(a, 11, F)).toHaveClass(/deco-missing/); // 내가 채울 수 있는 필수 빈칸
    await expect(cell(a, 9, D)).toHaveClass(/deco-locked/); // 입력 금지 칸은 빗금 그대로
  } finally {
    await request.post("/__dev/config", { data: { othersRows: "readOnly" } });
  }
});

test("취소 행: 상단 토글로 행 전체를 취소 표시하면 모두에게 보이고 필수 칸에서 빠진다", async ({ browser }) => {
  const a = await open(browser, "오세린");
  const b = await open(browser, "최도윤");
  const required = async () => (await a.locator(".mine-progress b").textContent())!.split("/")[1]!.trim();
  const before = await required();
  await cell(a, 29, H).click();
  const toggle = a.getByRole("button", { name: "취소 행" });
  await expect(toggle).toHaveAttribute("aria-pressed", "false");
  await toggle.click();
  await expect(cell(a, 29, F)).toHaveClass(/mmg-cancelled/);
  await expect(cell(b, 29, F)).toHaveClass(/mmg-cancelled/);
  await expect(cell(b, 29, 3)).toHaveClass(/mmg-cancelled/); // 보이는 열 전체(잠금 열 D도)
  await expect(toggle).toHaveAttribute("aria-pressed", "true");
  await expect.poll(required).not.toBe(before);
  // 남의 행은 표시할 수 없다.
  await cell(b, 29, H).click();
  await b.getByRole("button", { name: "취소 행" }).click();
  await expect(b.locator(".toast").last()).toContainText("내가 입력할 수 있는 행만");
  // 다시 누르면 풀린다.
  await cell(a, 29, H).click();
  await toggle.click();
  await expect(cell(b, 29, F)).not.toHaveClass(/mmg-cancelled/);
  await expect.poll(required).toBe(before);
});

test("마감까지 남은 시간이 오른쪽 위에 보이고, 지나면 읽기 전용이 된다", async ({ browser, request }) => {
  const hidden = "http://127.0.0.1:8098";
  const a = await open(browser, "김민지", `${hidden}/q4`);
  // 로컬 시각 `YYYY-MM-DDTHH:MM`: 2일 3시간 30분 뒤(분이 넘어가도 '2일 3시간'으로 보인다).
  const at = new Date(Date.now() + ((2 * 24 + 3) * 60 + 30) * 60_000);
  const p = (n: number) => String(n).padStart(2, "0");
  const local = `${at.getFullYear()}-${p(at.getMonth() + 1)}-${p(at.getDate())}T${p(at.getHours())}:${p(at.getMinutes())}`;
  expect((await request.post(`${hidden}/__dev/config`, { data: { deadline: local } })).ok()).toBe(true);
  const left = a.locator(".top .deadline-left");
  await expect(left).toContainText("2일 3시간 남음");
  // 남은 시간은 호스트 PC 시각 기준: 이 기기 시계가 틀려도(1시간 빠름) 같게 보인다.
  await a.clock.install({ time: Date.now() + 3_600_000 });
  await a.reload();
  await expect(left).toContainText("2일 3시간 남음");
  await expect(left).toContainText(`마감 ${at.getMonth() + 1}/${at.getDate()}`);
  await expect(left).not.toHaveClass(/urgent/);
  expect((await request.post(`${hidden}/__dev/config`, { data: { deadline: "2000-01-01T09:00" } })).ok()).toBe(true);
  await expect(left.locator("b")).toHaveText("마감 지남");
  await expect(left).toHaveClass(/urgent/);
  await expect(a.locator(".readonly-bar")).toContainText("마감 시각이 지났습니다 — 읽기 전용입니다");
  await cell(a, 12, F).click();
  await a.keyboard.type("1");
  await expect(a.locator(".toast", { hasText: "마감 시각이 지났습니다. 이제 입력할 수 없습니다" })).toBeVisible();
  await expect(a.locator(".toast", { hasText: "마감되어 입력할 수 없습니다" })).toBeVisible();
  await request.post(`${hidden}/__dev/config`, { data: { deadline: "" } });
  await expect(a.locator(".readonly-bar")).toHaveCount(0);
  await expect(left).toHaveCount(0);
});

test("마감 동작이 '공유 닫기'면 마감 시각에 이 업무의 공유가 닫힌다", async ({ browser, request }) => {
  const hidden = "http://127.0.0.1:8098";
  const a = await open(browser, "이서연", `${hidden}/q4`);
  const config = (data: object) => request.post(`${hidden}/__dev/config`, { data });
  expect((await config({ deadlineAction: "stopSharing", deadline: "2000-01-02T09:00" })).ok()).toBe(true);
  try {
    await expect(a.getByText("마감 시각이 지나 공유가 닫혔습니다")).toBeVisible();
    await expect(a.locator(".readonly-bar")).toHaveCount(0); // 읽기 전용으로 바꾸지는 않는다
  } finally {
    // 다시 공개하면 이어서 받는다(같은 마감으로는 다시 닫지 않는다).
    expect((await request.post(`${hidden}/__dev/publish?s=q4`)).ok()).toBe(true);
    await expect(a.locator(".status")).toContainText("실시간 동기화");
    await config({ deadline: "", deadlineAction: "readOnly" });
  }
});

test("호스트가 취합을 마감하면 사유와 함께 읽기 전용이 되고, 다시 열 수 있다", async ({ browser, request }) => {
  const a = await open(browser, "최도윤");
  expect((await request.post("/__dev/close", { data: { closed: true } })).ok()).toBe(true);
  await expect(a.locator(".readonly-bar")).toContainText("호스트가 취합을 마감했습니다");
  await cell(a, 8, F).click();
  await a.keyboard.type("1");
  await expect(a.locator(".toast").last()).toContainText("마감되어 입력할 수 없습니다");
  // 마감 뒤에 들어온 사람도 같은 안내를 본다.
  const b = await open(browser, "한지우");
  await expect(b.locator(".readonly-bar")).toContainText("호스트가 취합을 마감했습니다");
  expect((await request.post("/__dev/close", { data: { closed: false } })).ok()).toBe(true);
  await expect(a.locator(".readonly-bar")).toHaveCount(0);
  await expect(b.locator(".readonly-bar")).toHaveCount(0);
});

test("Alt+Enter 여러 줄은 그리드에 줄을 나눠 보이고, 사이드바 '셀 내용'에서 자세히 보고 고친다", async ({
  browser,
}) => {
  const a = await open(browser, "오세린");
  const b = await open(browser, "최도윤");
  await cell(a, 28, H).click();
  await a.keyboard.type("첫 줄");
  await a.keyboard.press("Alt+Enter");
  await a.keyboard.type("둘째 줄");
  await a.keyboard.press("Enter");
  const lines = (page: Page) => text(page, 28, H).evaluate((el) => (el as HTMLElement).innerText);
  await expect.poll(() => lines(a)).toBe("첫 줄\n둘째 줄");
  await expect.poll(() => lines(b)).toBe("첫 줄\n둘째 줄");
  // 두 줄이 다 보이도록 행이 높아진다.
  const height = await cell(a, 28, H).evaluate((el) => el.getBoundingClientRect().height);
  expect(height).toBeGreaterThan(30);

  // 사이드바(처음부터 열림)의 '셀 내용': 고른 칸의 위치와 내용 전체, 여기서 고친다.
  await cell(a, 28, H).click();
  const panel = a.locator(".side-panel");
  await expect(panel.getByRole("tab", { name: "셀 내용" })).toHaveAttribute("aria-selected", "true");
  await expect(panel.locator(".cell-detail .addr")).toHaveText("H29");
  const box = panel.getByLabel("셀 내용 편집");
  await expect(box).toHaveValue("첫 줄\n둘째 줄");
  await box.fill("첫 줄\n둘째 줄\n셋째 줄");
  await expect(mark(b, 28, H).locator(".lock-tag")).toHaveText("오세린"); // 고치는 동안 잠김
  await box.press("Control+Enter");
  await expect.poll(() => lines(b)).toBe("첫 줄\n둘째 줄\n셋째 줄");
  await expect(mark(b, 28, H).locator(".lock-tag")).toHaveCount(0);
  // 남의 칸은 읽기만 한다.
  await cell(b, 28, H).click();
  await expect(b.locator(".cell-detail .detail-value")).toContainText("셋째 줄");
  await expect(b.getByLabel("셀 내용 편집")).toHaveCount(0);

  // 위쪽 버튼 하나로 사이드바를 닫고 연다.
  await a.getByRole("button", { name: /^사이드바/ }).click();
  await expect(a.locator(".side-panel")).toHaveCount(0);
  await a.getByRole("button", { name: /^사이드바/ }).click();
  await expect(a.locator(".side-panel")).toBeVisible();
});

test("사이드바 '셀 내용'에서 고치다 다른 칸을 누르면 누른 칸이 아니라 고치던 칸에 들어간다", async ({ browser }) => {
  const a = await open(browser, "오세린");
  const b = await open(browser, "최도윤");
  const panel = a.locator(".side-panel");
  const box = panel.getByLabel("셀 내용 편집");
  const before = await text(a, 31, H).textContent();
  await cell(a, 27, H).click();
  await expect(panel.locator(".cell-detail .addr")).toHaveText("H28");
  await box.fill("사이드바에서 쓴 근거");
  await expect(mark(b, 27, H).locator(".lock-tag")).toHaveText("오세린");
  // 저장하지 않고 그리드의 다른 칸을 누른다.
  await cell(a, 31, H).click();
  await expect(panel.locator(".cell-detail .addr")).toHaveText("H32");
  await expect(text(a, 27, H)).toHaveText("사이드바에서 쓴 근거");
  await expect(text(b, 27, H)).toHaveText("사이드바에서 쓴 근거");
  await expect(text(a, 31, H)).toHaveText(before ?? "");
  await expect(text(b, 31, H)).toHaveText(before ?? "");
  await expect(mark(b, 27, H).locator(".lock-tag")).toHaveCount(0);

  // 형식이 맞지 않으면(숫자 열에 글자) 그 칸은 취소하고 알린다. 누른 칸에도 들어가지 않는다.
  const beforeF = await text(a, 31, F).textContent();
  await cell(a, 27, F).click();
  await box.fill("숫자 아님");
  await cell(a, 31, F).click();
  await expect(a.locator(".toast", { hasText: "F28" })).toContainText("입력을 취소했습니다");
  await expect(text(a, 27, F)).toHaveText("");
  await expect(text(a, 31, F)).toHaveText(beforeF ?? "");
});

test("크기 조절: 호스트가 허용하면 참여자가 머리글 경계를 끌어 열 너비를 바꾸고 모두에게 보인다", async ({
  browser,
  request,
}) => {
  const a = await open(browser, "오세린");
  const b = await open(browser, "김민지");
  const colHead = (page: Page, letter: string) => page.locator(".mmg-colhead", { hasText: new RegExp(`^${letter}$`) });
  const width = async (page: Page) => (await colHead(page, "H").boundingBox())!.width;
  // 기본은 금지: 머리글 경계 손잡이가 없다.
  await expect(colHead(a, "H")).toBeVisible();
  await expect(colHead(a, "H").locator(".mmg-resize-col")).toHaveCount(0);
  expect((await request.post("/__dev/config", { data: { resize: true } })).ok()).toBe(true);
  try {
    const grip = colHead(a, "H").locator(".mmg-resize-col");
    await expect(grip).toHaveCount(1);
    await expect(a.locator(".status")).toContainText("머리글 경계를 끌어 크기 조절");
    const before = await width(b);
    const box = (await grip.boundingBox())!;
    await a.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await a.mouse.down();
    await a.mouse.move(box.x + 60, box.y + 5, { steps: 5 });
    await a.mouse.up();
    await expect.poll(() => width(a)).toBeGreaterThan(before + 40);
    await expect.poll(() => width(b)).toBeGreaterThan(before + 40);
    // 머리글을 오른쪽 클릭해 값으로도 바꾼다(pt).
    await colHead(a, "H").click({ button: "right" });
    const menu = a.getByRole("menu", { name: "열 메뉴" });
    await expect(menu).toBeVisible();
    await menu.getByLabel("열 너비(pt)").fill("90");
    await menu.getByLabel("열 너비(pt)").press("Enter");
    await expect.poll(() => width(b)).toBe(120); // 90pt = 120px
    await a.keyboard.press("Escape");
    await expect(menu).toHaveCount(0);
  } finally {
    await request.post("/__dev/config", { data: { resize: false } });
  }
  await expect(colHead(a, "H").locator(".mmg-resize-col")).toHaveCount(0);
});

// 표에 행을 붙이므로 이 파일의 마지막에 둔다(개발 서버 상태가 남는다).
test("행 추가: 표 아래에 붙인 행은 모두에게 보이고 추가한 사람의 행이 된다", async ({ browser, request }) => {
  const a = await open(browser, "한지우");
  const b = await open(browser, "최도윤");
  const addRow = (page: Page) => page.getByRole("button", { name: "행 추가", exact: true });
  await expect(addRow(a)).toHaveCount(0);
  expect((await request.post("/__dev/config", { data: { addRows: true } })).ok()).toBe(true);
  try {
    const count = async (page: Page) =>
      Number((await page.getByTestId("row-count").textContent())!.split("행")[0]!.replace(/,/g, ""));
    // 행 추가는 보이는 마지막 행 번호칸 바로 아래의 ＋.
    await expect(addRow(a)).toBeVisible();
    await expect(addRow(a).locator("xpath=..")).toHaveClass(/mmg-rowfoot/);
    const before = await count(a);
    const row = 2 + before; // 머리글 2행 + 데이터 행
    await addRow(a).click();
    await expect(a.locator(".toast", { hasText: "행을 추가했습니다" })).toBeVisible();
    await expect.poll(() => count(a)).toBe(before + 1);
    await expect.poll(() => count(b)).toBe(before + 1);
    // 새 행으로 가 있다: 입력할 첫 칸(A)이 골라져 있고(바로 입력할 수 있게 편집기에 포커스), 담당자 칸(C)에 내 이름.
    await expect(a.locator(".cell-detail .addr")).toHaveText(`A${row + 1}`);
    await expect(a.getByLabel("셀 입력")).toBeFocused();
    await expect(text(a, row, 2)).toHaveText("한지우");
    await a.keyboard.type("연구");
    await a.keyboard.press("Tab");
    await expect(text(a, row, 0)).toHaveText("연구");
    await typeInto(a, row, F, "777");
    await expect(text(a, row, F)).toHaveText("777");
    // 잠금 열(D 비목)도 새 행에서는 적을 수 있다. 담당자 칸(C)은 그대로 잠겨 있다.
    await typeInto(a, row, 3, "새 비목");
    await expect(text(a, row, 3)).toHaveText("새 비목");
    await cell(a, row, 2).click();
    await a.keyboard.type("x");
    await expect(a.locator(".toast").last()).toContainText("이 칸은 입력할 수 없습니다");
    await b.locator(".mmg-scroller").evaluate((el) => (el.scrollTop = el.scrollHeight));
    await expect(text(b, row, F)).toHaveText("777");
    // 남(최도윤)은 그 행에 입력할 수 없다.
    await cell(b, row, H).click();
    await b.keyboard.type("x");
    await expect(b.locator(".toast").last()).toContainText("이 칸은 입력할 수 없습니다");
    // 행 번호 오른쪽 클릭: 내가 추가한 행은 지울 수 있고(값이 있으면 확인), 남의 행(추가한 행·불러온 행)은 지울 수 없다.
    const rowHead = (page: Page, r: number) => page.locator(`.mmg-rowhead[data-row-head="${r}"]`);
    await rowHead(b, row).click({ button: "right" });
    await expect(b.getByRole("menuitem", { name: "행 삭제" })).toBeDisabled();
    await b.keyboard.press("Escape");
    await rowHead(a, row - 1).click({ button: "right" }); // 엑셀에서 불러온 마지막 행(남의 행)
    await expect(a.getByRole("menuitem", { name: "행 삭제" })).toBeDisabled();
    await a.keyboard.press("Escape");
    await rowHead(a, row).click({ button: "right" });
    await a.getByRole("menuitem", { name: "행 삭제" }).click();
    await expect(a.getByRole("menu")).toContainText("값이 있는 칸");
    await a.getByRole("menu").getByRole("button", { name: "행 삭제" }).click();
    await expect.poll(() => count(a)).toBe(before);
    await expect.poll(() => count(b)).toBe(before);
    await expect(b.locator(".toast").last()).toContainText("한지우 님이");
  } finally {
    await request.post("/__dev/config", { data: { addRows: false } });
  }
});
