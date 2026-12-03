# First Publish Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 새 계정이 휴대전화에서 사용자 조작 없이 빨리 Active가 되고, 기다리는 동안 화면이 이유·지난 시간·할 일을 보여 준다. 그래서 초대 스캔 한 번이 초대한 기기에 닿는다.

**Architecture:** `PkarrBackend`가 5개 미만 노드에 저장한 게시를 실패로 보고, 그 packet을 다시 찾은 것을 관측으로 치지 않으며, 건강하지 않은 pkarr `Client`를 30초에 한 번까지 새로 만든다. 계정 actor의 60초 `interval`을 순수 상태 기계 `PublishRetry`의 마감 시각으로 바꾸고, 내 레코드 `Refresh`·전경 복귀·iroh 주소 변화가 그 마감을 지금으로 당긴다. view에 런타임 `PublishProgress`를 싣고 Flutter `PublishStatus` 위젯이 홈과 내 기기 화면에 보여 준다. U1이 VM 릴레이면 새 서버 crate `server/record_relay`와 클라이언트 `RecordRoutes`가 DHT가 아플 때 HTTP로도 게시·조회한다.

**Tech Stack:** Rust 1.92.0, pkarr 8.1.0(dht), mainline 8.0.1(지금은 간접, 이번에 dev-dependency), iroh 1.3.0, tokio, reqwest 0.13.5(기존 `push-http`), axum 0.8.9. 모두 `Cargo.lock` 버전이고 새 외부 crate는 없다. Flutter 3.44.6, flutter_rust_bridge 2.11.1. 새 Dart 패키지 없음.

**Spec:** [첫 게시 설계](../specs/2026-11-29-first-publish-design.md). 상위: [M3 설계](../specs/2026-10-18-m3-account-devices-design.md) 5·5.1절, [M8 설계](../specs/2026-11-22-m8-queue-design.md)(VM·Caddy), [초대 동의 설계](../specs/2026-11-28-invite-consent-design.md) 9절. 구현자는 spec과 이 계획을 모두 읽는다.

## Global Constraints

- 값(spec 5절 그대로): `MIN_STORED_NODES = 5`, `RENEW_MIN_INTERVAL_MS = 30_000`, `FAST_DELAYS_S = [3, 5, 10, 20, 40]`, `STEADY_DELAY_S = 60`, 릴레이 클라이언트 제한 8초, 릴레이 본문 상한 `MAX_RELAY_BODY = 1104` B.
- 문구(spec 4.3절 그대로): `내 계정을 공개 목록에 올리고 있어요.`, `공개 목록에 올렸어요. 다른 사람이 찾을 수 있는지 확인하고 있어요.`, `공개 목록이 아직 응답하지 않아요. 자동으로 다시 시도하고 있어요.`, `<n>초 지났어요`, `<m>분 <s>초 지났어요`, `반영되면 연락처 추가와 메시지가 자동으로 이어져요.`, `Wi-Fi를 끄거나 다른 네트워크에 연결하면 빨라질 수 있어요.`(NoAnswer이고 60초 이상), 버튼 `지금 다시 시도`.
- 진단 줄(고정 whitelist, 키·packet·주소·seq 없음): `account_dht publish outcome=weak stored_nodes=<n>`, `account_dht client renewed`, `account_relay lookup outcome=found|absent|unavailable`, `account_relay publish outcome=stored|unavailable`.
- 바꾸지 않음: 계정 저장 상태 형식(`RecordState::encode`), `reconcile` 규칙, 오류 코드, `establish`가 첫 시도를 기다리는 것, E2E 레코드 서버(`puppet/records.rs`).
- 기존 규칙 유지: 단일 storage writer, 계정 상태 변경 하나 = 계정 커밋 하나, 네트워크 await를 커밋이나 `Mutex` guard에 걸치지 않음, test hook은 `#[cfg(all(feature = "test-hooks", debug_assertions))]`, 릴리스 산출물에 시험 표식 없음(`tools/ci/check_release_hooks.py`).
- 버전 고정: `Cargo.lock`의 `libc =0.2.189`를 풀지 않는다(전체 `cargo update` 금지). 의존 변경은 `cargo update -p <name> --precise <version>`으로만 한다. 새 로컬 crate(`record_relay`)가 lock에 더하는 것은 그 package 항목과 의존 목록 줄뿐이어야 한다. 외부 crate 버전이 하나라도 바뀌면 멈추고 보고한다.
- **이 PC에서 창이 뜨는 시험을 돌리지 않는다.** 로컬은 Rust·Dart 단위 시험과 이 계획이 이름 붙인 통합 시험 파일만. cargo는 PowerShell에서, 항상 `-j 2`. `chat_core` 전체 시험과 `--all-targets` clippy는 CI에서만(메모리). 명령은 하나씩. 그 밖은 브랜치 push로 CI를 돌린다. PR은 만들지 않는다.
- 로컬 lint 관문: `cargo clippy --locked -p chat_core --features test-hooks --lib --profile test -j 2 -- -D warnings`. `app/rust`를 바꾼 Task는 `cargo clippy --locked -p chat_ffi -j 2 -- -D warnings`, `server/record_relay`를 바꾼 Task는 `cargo clippy --locked -p record_relay -j 2 -- -D warnings`도.
- 작업 root는 격리 worktree `C:/wt/ChatProject/first-publish`(브랜치 `HyunwookYoo/first-publish`). `git add .` 금지, 경로를 지정해 커밋. `app/windows/flutter/generated_plugin_*`는 절대 stage하지 않는다. 커밋 메시지는 빈 줄 하나 뒤 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`로 끝난다. merge는 merge commit만. main push는 사용자가 말할 때만.
- **VM 배포는 Task 7에서만, 사용자가 말할 때만 한다.** 다른 Task는 VM에 접속하지 않는다.
- **merge 관문**: 마지막 제품 커밋에서 CI 모두 GREEN, Network E2E `m3`와 `m4`가 두 번 연속 GREEN. 다른 단계의 실패는 main에 있던 flake임을 증거로 짚을 때만 막지 않는다. 그리고 spec 6절 기기 확인이 U3 합격선을 넘는다(사용자 판정).

## Execution

subagent 방식, poteto mode로 돌린다(invite-consent와 같음). 모든 subagent는 `pstack:poteto-agent`이고, kickoff 첫 줄에서 poteto mode의 `worker.md`를 읽는다. 구현자와 검토자 모두 아래 "Engineering Principles"의 네 항목을 지키고 판정한다. 모델과 effort는 `~/.claude/rules/pstack-models.md`의 `feature, refactoring: opus high`에서 시작한다. 진행 기록은 worktree의 `.superpowers/sdd/2026-11-29-first-publish/`(git 밖)에 Task별 보고와 `decisions.tsv`로 둔다.

| 역할 | 모델 | effort |
|---|---|---|
| 구현 Task 1·2·3·5·6 | Opus 5.5 | high |
| 구현 Task 4·8 | Opus 5.5 | medium |
| 작업별 검토 | Opus 5.5 | high |
| 수정 라운드 | 그 Task 구현과 같게 | 같게 |
| 마지막 전체 브랜치 검토 | Fable 5.2 | high |
| Task 7 VM 배포 | subagent 없음. 사용자가 말하면 이 chat이 직접 | — |

Task 5·6은 U1이 "A + 우리 VM 릴레이"일 때만 한다. 다른 답이면 건너뛰고 결과 문서에 적는다.

## Engineering Principles (M7·M8·invite-consent와 같음, 모든 Task)

구조적 일관성, 안정성, 성능, SOLID 네 항목을 쓴다. 작업별 검토자와 마지막 검토자는 항목마다 "지킴 / 어김(파일:줄과 이유)"을 판정한다. 이번 작업에서 이름을 바꿀 곳:

- 구조적 일관성: 게시 강도와 클라이언트 새로 만들기는 `PkarrBackend` 한 곳, 재시도 시각과 진행 상태는 `PublishRetry` 한 곳, 화면 문구는 `publishStatusText` 한 곳. 상수는 각 모듈 머리에 한 번.
- 안정성: 밖에서 온 값(DHT 결과, 릴레이 HTTP 본문, 키 경로)은 경계에서 타입으로 파싱하고 패닉 없이 `CoreError`나 HTTP 상태로 끝난다. 끊긴 호출, 약한 게시, 아무도 듣지 않는 bootstrap, 신호 폭주가 모두 시험에 있다. 같은 packet을 몇 번 다시 보내도 끝 상태가 같다.
- 성능: 관측된 계정은 지금처럼 60초에 한 번만 조회한다. 클라이언트는 30초에 한 번까지만 만든다. 건강한 DHT에서는 릴레이 요청이 0이다.
- SOLID: 지연 계산과 진행 상태는 순수 `PublishRetry`, 시도 결과 분류는 순수 `attempt_of`, 화면 문구는 순수 `publishStatusText`. actor와 위젯은 그 결과만 적용한다.

## Review Focus

1. **약하게 게시한 packet을 자기 조회가 다시 찾는다**: Active가 되지 않는다. 강하게 다시 게시한 뒤에야 된다. — Task 1 `tiny_testnet_publish_is_weak_and_its_packet_is_not_found`, Task 3 `tiny_dht_never_makes_the_account_active`.
2. **`service()`의 10초 제한이 호출을 끊는다**: 끊긴 호출도 건강하지 않음으로 남고 다음 호출이 클라이언트를 새로 만든다. — Task 1 `a_dropped_call_counts_as_unhealthy`.
3. **주소 변화 신호가 한꺼번에 여러 번 온다**: 시도는 한 번, 클라이언트도 한 번만 새로 만든다. — Task 3 `address_change_burst_runs_one_attempt`.
4. **릴레이가 다른 키의 packet이나 서명이 틀린 payload를 준다**: `Found`가 아니라 `RecordUnavailable`이다. — Task 6 `relay_payload_for_another_key_is_unavailable`, Task 5 `put_with_a_bad_signature_is_400_and_stores_nothing`.
5. **이미 Active인 계정이 전경으로 돌아온다**: 추가 `refreshRecord` 호출이 없다. — Task 4 `resume_when_active_does_not_refresh`.

---

## 1. 의존 관계와 순서

```
Task 1 backend ── Task 2 PublishRetry ── Task 3 actor ── Task 4 FFI·Flutter ──┬── Task 8 결과·E2E·기기 확인
                                          (U1=VM) Task 5 relay 서버 ── Task 6 RecordRoutes ┘
                                                          └── Task 7 VM 배포 (사용자가 말할 때)
```

- 순서대로 한다. Task 5는 Task 1 뒤면 언제든 된다. Task 6은 Task 3·5 뒤다.
- Task 3이 끝나면 R2·R4·문제 2·3이 코어에서 고쳐진다. Task 4가 끝나면 문제 4가 고쳐진다.
- U1이 VM이면 기기 확인(Task 8) 전에 Task 7이 끝나야 한다.
- 한 Task = 브랜치 위 커밋 하나 이상, 각자 시험이 있다. 각 Task 뒤 브랜치를 push해 CI `rust`를 본다.

## 2. 파일 지도

| 경로 | 책임 | Task |
|---|---|---|
| `core/chat_core/src/account/pkarr_backend.rs` | 강도 판정, 약한 서명 기억, 건강 상태, 클라이언트 새로 만들기, 진단 | 1 |
| `core/chat_core/src/account/publication.rs` (`AccountServices::backend`, `PublicationView`, 새 `PublishStep`·`PublishProgress`) | clock 전달, view 필드 | 1, 2 |
| `core/chat_core/Cargo.toml`, `Cargo.lock` | dev-dependency `mainline = "=8.0.1"`(Task 1), `record_relay`(Task 6) | 1, 6 |
| `core/chat_core/src/account/manager/publish_retry.rs` (새), `manager.rs`의 `mod` 선언 | `PublishRetry`, `Attempt`, `attempt_of`, 상수 | 2 |
| `core/chat_core/src/account/manager.rs` (`run`, `auto_refresh`→`publish_attempt`, `Command::Refresh`, `commit_records`, `view`) | 마감 시각, 세 신호, 진행 상태, 소개 당기기 | 3 |
| `core/chat_core/src/account/manager/intro.rs` (`IntroRuntime::due_all`) | 소개 당기기 | 3 |
| `core/chat_core/src/transport/manager.rs` (`Gate`, `NetworkHandle`, `Note::OwnAddress`) | 주소 변화 `Notify` | 3 |
| `core/chat_core/tests/account_first_publish.rs` (새) | testnet 통합 시험 | 3, 6 |
| `core/chat_core/tests/contact_intro.rs` | 소개 당기기 시험 | 3 |
| `app/rust/src/api/account.rs`, `app/rust/src/convert.rs`, 생성물(`tools/gen_bindings.sh`) | `PublishStep`·`PublishProgress` FFI | 4 |
| `app/lib/account/publish_status.dart` (새), `account_routes.dart`, `screens/devices_screen.dart` | 위젯, 홈, 내 기기, 전경 복귀 | 4 |
| `app/test/publish_status_test.dart` (새), `account_onboarding_test.dart`, `pair_devices_test.dart` | Dart 시험 | 4 |
| `server/record_relay/` (새: `Cargo.toml`, `src/lib.rs`, `src/main.rs`, `README.md`, `tests/relay.rs`), 루트 `Cargo.toml` members | 릴레이 서버 | 5 |
| `.github/workflows/ci.yml`(서버 build·test·artifact), `server/push_proxy/deploy/setup.sh`, `server/queue_server/README.md`(Caddyfile) | 배포 코드(실행은 Task 7) | 5 |
| `core/chat_core/src/account/relay_backend.rs` (새), `account/record_routes.rs` (새), `account/mod.rs`, `queue/mod.rs`(`BUILD_URL`을 `pub(crate)`) | 릴레이 클라이언트와 묶음 | 6 |
| `docs/superpowers/results/2026-11-xx-first-publish.md` | 결과 문서 | 8 |

## 3. 공통 계약

```rust
// account/publication.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PublishStep { Trying, Checking, NoAnswer }
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PublishProgress { pub step: PublishStep, pub since: u64, pub attempts: u32, pub next_at: u64 }
// PublicationView: + pub progress: Option<PublishProgress>   (RecordState::view()는 None)

// account/pkarr_backend.rs
pub const MIN_STORED_NODES: u32 = 5;
pub const RENEW_MIN_INTERVAL_MS: u64 = 30_000;
impl PkarrBackend {
	pub fn new(clock: Arc<dyn Clock>) -> Result<Self, CoreError>;
	#[cfg(all(feature = "test-hooks", debug_assertions))]
	pub fn with_bootstrap(bootstrap: Arc<Mutex<Vec<String>>>, clock: Arc<dyn Clock>) -> Result<Self, CoreError>;
	pub(crate) fn healthy(&self) -> bool;
	pub(crate) fn forget_weak(&self, packet: &SignedPacket);
}

// account/manager/publish_retry.rs
pub(super) const FAST_DELAYS_S: [u64; 5] = [3, 5, 10, 20, 40];
pub(super) const STEADY_DELAY_S: u64 = 60;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attempt { Unanswered, Blocked, Published, Observed }
#[derive(Default)]
pub(super) struct PublishRetry { /* streak: Option<{since, attempts, step}>, done: u32 */ }
impl PublishRetry {
	pub(super) fn start(&mut self, now: u64);
	pub(super) fn finish(&mut self, attempt: Attempt, now: u64) -> Duration;
	pub(super) fn reset(&mut self);
	pub(super) fn progress(&self, next_at: u64) -> Option<PublishProgress>;
}
pub(super) fn attempt_of(result: &Result<(), CoreError>, state: PublicationState, pending: usize) -> Attempt;

// transport/manager.rs
impl NetworkHandle {
	pub(crate) async fn address_changed(&self);
	#[cfg(all(feature = "test-hooks", debug_assertions))]
	pub fn simulate_address_change(&self);
}
```

`PublishRetry`의 규칙: `start`는 열린 구간이 없을 때만 `since = now`, `attempts = 0`, `step = Trying`으로 연다. `finish(Observed | Blocked)`는 구간을 닫고 `done = 0`, 60초를 돌려준다(그래서 `progress`는 `None`). `finish(Unanswered | Published)`는 열린 구간이 없으면 `now`로 열고, `attempts += 1`, `done += 1`, `step`을 `NoAnswer` 또는 `Checking`으로 두고, `done <= 5`면 `FAST_DELAYS_S[done - 1]`초, 아니면 60초를 돌려준다. `reset`은 `done = 0`만 한다(`since`와 `attempts`는 그대로). `attempt_of`(위에서부터 처음 맞는 것): 상태가 `Observed`이고 pending이 0이면 `Observed`; 상태가 `Conflict`면 `Blocked`; 결과가 `Ok`이고 pending이 있으면 `Published`; 오류가 `RecordUnavailable`이나 `NetworkTimeout`이면 `Unanswered`; 그 밖(시계·구성원 제한 `AccountRestricted` 등)은 `Blocked`. spec 4.3:139-140이 근거다.

## 4. Tasks

### Task 1: `PkarrBackend` — 약한 게시, 약한 packet, 클라이언트 새로 만들기

**Files:**
- Modify: `core/chat_core/src/account/pkarr_backend.rs:25-111` (구조체, `new`, `lookup`, `publish`, `log_publish`), 같은 파일 시험 모듈
- Modify: `core/chat_core/src/account/publication.rs:79-84` (`backend()`가 `PkarrBackend::new(self.clock.clone())`)
- Modify: `core/chat_core/Cargo.toml` `[dev-dependencies]`에 `mainline = "=8.0.1"`, `Cargo.lock`

**Interfaces:**
- Consumes: `account::clock::{Clock, FakeClock}`, pkarr `Client`, mainline `Testnet`(시험만).
- Produces: 3절의 `PkarrBackend` 계약. Task 3·6이 `with_bootstrap`, `healthy`, `forget_weak`을 쓴다.

- [ ] **Step 1: 실패하는 시험을 쓴다.** 기존 `backend_diagnostics_preserve_store_count_and_redact_publish_errors`의 count 0·1은 `outcome=weak stored_nodes=<n>`, 5·20은 `outcome=stored stored_nodes=<n>`을 기대하게 바꾼다. 새 시험:

```rust
#[test] fn stored_count_below_five_is_unavailable() {
	for n in [0, 1, 4] { assert_eq!(publish_strength(n).unwrap_err().code, ErrorCode::RecordUnavailable); }
	for n in [5, 20] { assert!(publish_strength(n).is_ok()); }
}
#[tokio::test] async fn tiny_testnet_publish_is_weak_and_its_packet_is_not_found() {
	// Testnet::new_unseeded(1)의 bootstrap. publish → Err(RecordUnavailable). lookup → Err(RecordUnavailable), Found가 아님.
}
#[tokio::test] async fn healthy_testnet_publish_is_strong_and_found() {
	// Testnet::builder(30).build()(seeded). publish Ok. lookup Found, as_bytes가 같음. healthy() == true.
}
#[tokio::test] async fn unhealthy_call_renews_client_once_per_interval() {
	// bootstrap = 아무도 듣지 않는 127.0.0.1 포트. FakeClock.
	// lookup 1 Err → builds 1. lookup 2 → builds 2(새로 만듦). lookup 3 바로 → builds 2.
	// clock.advance_monotonic_ms(30_000) → lookup 4 → builds 3. 진단에 `account_dht client renewed` 두 번.
}
#[tokio::test] async fn a_dropped_call_counts_as_unhealthy() {
	// healthy testnet에서 한 번 성공(healthy true) → bootstrap을 dead로 바꾸고 lookup future를 첫 poll 뒤 drop
	// → healthy() == false → 30초 진행 후 다음 호출이 builds를 1 올림.
}
#[tokio::test] async fn strong_publish_clears_weak_memory() {
	// tiny에서 publish weak → bootstrap을 healthy로, 30초 진행 → publish Ok → lookup Found.
}
```

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- account::pkarr_backend`. Expected: FAIL(함수와 생성자 없음).
- [ ] **Step 3: 구현한다.** `PkarrBackend { build: Box<dyn Fn() -> Result<Client, CoreError> + Send + Sync>, clock: Arc<dyn Clock>, state: Mutex<DhtState> }`, `DhtState { client: Client, healthy: bool, built_at_ms: u64, builds: u32, weak: HashSet<[u8; 64]> }`. 호출마다: guard 안에서 (`!healthy && now - built_at_ms >= RENEW_MIN_INTERVAL_MS`)면 `build()`로 바꾸고 진단 한 줄, `healthy = false`로 두고 `Client`를 clone해 guard를 놓은 뒤 await, 끝에서 결과로 `healthy`를 정한다. `fn publish_strength(count: u32) -> Result<(), CoreError>`. 약한 게시는 `packet.signature().to_bytes()`를 `weak`에 넣고, 강한 게시는 뺀다. `lookup`의 `Found(packet)`이 `weak`에 있으면 `RecordUnavailable`. production `build`는 지금 설정(`no_relays`, `cache_size(0)`) 그대로, `with_bootstrap`은 매번 공유 목록을 읽어 `.no_default_network().dht(|c| { c.bootstrap = ..; c.bind_address = Some(LOCALHOST); c.port = Some(0); c })`. `builds`는 `#[cfg(test)] fn builds(&self) -> u32`로만 읽는다.
- [ ] **Step 4: 통과를 확인한다.** Step 2 명령, 로컬 lint 관문. Expected: PASS.
- [ ] **Step 5: 커밋한다.** `git add core/chat_core/src/account/pkarr_backend.rs core/chat_core/src/account/publication.rs core/chat_core/Cargo.toml Cargo.lock` 후 `git commit -m "fix(account): a publish on fewer than five DHT nodes is not a publish"`. Cargo.lock diff가 chat_core 의존 목록의 `mainline` 한 줄뿐인지 먼저 본다.

### Task 2: `PublishRetry`와 `PublishProgress`

**Files:**
- Create: `core/chat_core/src/account/manager/publish_retry.rs`
- Modify: `core/chat_core/src/account/manager.rs` (`mod publish_retry;` 선언), `core/chat_core/src/account/publication.rs:87-127` (`PublishStep`, `PublishProgress`, `PublicationView.progress`, `Default`), `account/mod.rs` 재수출

**Interfaces:**
- Consumes: `PublicationState`, `CoreError`.
- Produces: 3절의 `PublishRetry`, `Attempt`, `attempt_of`, `PublishStep`, `PublishProgress`. Task 3이 actor에서, Task 4가 FFI에서 쓴다.

- [ ] **Step 1: 실패하는 시험을 쓴다.**

```rust
#[test] fn fast_delays_then_steady() {
	let mut r = PublishRetry::default(); r.start(1000);
	let got: Vec<u64> = (0..7).map(|_| r.finish(Attempt::Failed, 1000).as_secs()).collect();
	assert_eq!(got, [3, 5, 10, 20, 40, 60, 60]);
}
#[test] fn published_waits_three_seconds_then_observed_ends_the_streak() {
	let mut r = PublishRetry::default(); r.start(1000);
	assert_eq!(r.finish(Attempt::Published, 1001).as_secs(), 3);
	assert_eq!(r.progress(1004).unwrap(), PublishProgress { step: PublishStep::Checking, since: 1000, attempts: 1, next_at: 1004 });
	assert_eq!(r.finish(Attempt::Observed, 1004).as_secs(), 60);
	assert_eq!(r.progress(1064), None);
}
#[test] fn reset_restarts_fast_delays_and_keeps_since() {
	// Failed 세 번 → reset → Failed 한 번은 3초. progress.since == 1000, attempts == 4, step NoAnswer.
}
#[test] fn a_new_streak_after_observed_starts_at_trying() {
	// Observed 뒤 start(2000) → progress(2000) == Some({Trying, since 2000, attempts 0, next_at 2000}).
}
#[test] fn attempt_of_table() {
	// (Ok, Observed, 0) → Observed; (Ok, Pending, 1) → Published; (Err RecordUnavailable, LocalBlocked, 1) → Failed;
	// (Ok, Observed, 1) → Published; (Err RecordConflict, Conflict, 1) → Failed.
}
#[test] fn record_state_view_has_no_progress() { /* RecordState::new().unwrap().view().progress == None */ }
```

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- publish_retry`. Expected: FAIL.
- [ ] **Step 3: 구현한다.** 3절의 규칙 그대로. `PublishRetry`는 시계를 갖지 않고 `now`를 받는다.
- [ ] **Step 4: 통과를 확인한다.** Step 2 명령, `cargo test ... -- account::publication`, 로컬 lint 관문.
- [ ] **Step 5: 커밋한다.** `git commit -m "feat(account): a retry schedule and progress for the first publish"`.

### Task 3: actor — 마감 시각, 세 신호, 진행 상태, 소개 당기기

**Files:**
- Modify: `core/chat_core/src/account/manager.rs` (`Manager` 필드 `publish_retry: PublishRetry`, `next_publish: tokio::time::Instant`; `run` 1289-1412; `auto_refresh` 1646-1650을 `publish_attempt`로; `Command::Refresh` 1391-1398; `commit_records` 1693-1702; `view` 1991-2000)
- Modify: `core/chat_core/src/account/manager/intro.rs` (`IntroRuntime::due_all`)
- Modify: `core/chat_core/src/transport/manager.rs` (`Gate`에 `address_changed: tokio::sync::Notify`; `Note::OwnAddress` 처리 ~1002에서 현재 epoch이면 `notify_one`; `NetworkHandle::address_changed`, `simulate_address_change`)
- Create: `core/chat_core/tests/account_first_publish.rs`
- Modify: `core/chat_core/tests/contact_intro.rs`

**Interfaces:**
- Consumes: Task 1 `PkarrBackend::with_bootstrap`, Task 2 전부, `CoreSlot::open_account_with_services`, `AccountHandle::{begin_create, confirm_create, snapshot, refresh_record}`.
- Produces: `AccountView.publication.progress`(phase가 `LocalReady`·`PublishPending`일 때만 `Some`), 내 레코드 `refresh_record`가 재시도 일정을 처음으로 돌림. Task 4가 기댄다.

- [ ] **Step 1: 실패하는 시험을 쓴다.** `account_first_publish.rs`는 mainline testnet 세 가지(spec 6절 `dead`, `tiny`, `healthy`)와 `Arc<Mutex<Vec<String>>>` bootstrap, `PkarrBackend::with_bootstrap`, `FakeClock`으로 계정을 연다(`account_pair_channel.rs:99-135`의 `Fixture::with_clock` 방식).

```rust
#[tokio::test(flavor = "multi_thread")]
async fn fresh_account_on_a_dead_dht_says_no_answer_then_heals_on_address_change() {
	// dead로 생성·확인. 10초 안에 snapshot: phase LocalReady, progress.step NoAnswer, attempts >= 1.
	// bootstrap = healthy, clock.advance_monotonic_ms(30_000), slot.network().simulate_address_change().
	// 10초 안에 phase Active, progress None. (60초 tick이면 실패하는 한도)
}
#[tokio::test(flavor = "multi_thread")]
async fn tiny_dht_never_makes_the_account_active() {
	// tiny로 생성. 12초 동안 100 ms마다 snapshot: Active 한 번도 없음, progress.step ∈ {NoAnswer, Checking}.
}
#[tokio::test(flavor = "multi_thread")]
async fn own_refresh_tries_now() {
	// dead. 첫 NoAnswer 뒤 attempts = k. refresh_record(own)는 5초 안에 Err(RecordUnavailable), attempts = k + 1.
}
#[tokio::test(flavor = "multi_thread")]
async fn address_change_burst_runs_one_attempt() {
	// dead, 첫 NoAnswer 뒤 attempts = k. simulate_address_change 10번 연달아. 2초 뒤 attempts == k + 1.
}
#[tokio::test(flavor = "multi_thread")]
async fn observed_account_still_looks_up_once_a_minute() {
	// healthy로 Active까지. 그 뒤 lookup 수를 세는 backend 감싸개로 30초 동안 추가 조회 0번.
}
```

`contact_intro.rs`: `intro_goes_right_after_first_observation` — 초대받은 기기 B의 내 레코드 관측을 fixture backend가 잡아 두었다가 풀고, 푼 뒤 소개가 2초 안에 초대한 기기에 닿는다(`INTRO_RETRY_MS` 30초보다 짧음).

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --test account_first_publish -j 2`, 그다음 `--test contact_intro -j 2 -- intro_goes_right_after_first_observation`. Expected: FAIL.
- [ ] **Step 3: 구현한다.**
  - `publish_attempt(&mut self) -> Result<(), CoreError>`: ready이고 local이 있을 때 `start(unix)`, `publication(Action::Refresh)`, `attempt_of(&result, state, pending)`, `finish` → `next_publish = Instant::now() + delay`. 아니면 `next_publish = now + 60s`.
  - `run`: `refresh` interval을 지우고 select 가지 `_ = tokio::time::sleep_until(self.next_publish) => self.publish_attempt().await`. lifecycle 가지는 `reset()` 뒤 `publish_attempt`. 새 가지 `_ = self.shared.network.address_changed() =>`: 관측되지 않았으면 `reset()`, `next_publish = Instant::now()`.
  - `Command::Refresh(peer)`에서 내 peer면 `reset()` 뒤 `publish_attempt()`의 결과를 답한다. `establish`는 `publish_attempt`를 부른다.
  - `view`: phase가 `LocalReady`·`PublishPending`이면 `progress(unix + next_publish까지 남은 초)`.
  - `commit_records`: `old_accepted`가 `None`이고 새 수용이 생기면 `self.messages.intro.due_all()`.
- [ ] **Step 4: 통과를 확인한다.** Step 2 명령, `cargo test ... --lib -j 2 -- account::manager`, `cargo test ... --lib -j 2 -- transport::manager`, 로컬 lint 관문. 전체 시험은 push 뒤 CI. 60초 tick에 기대던 시험이 깨지면 그 시험이 기대는 동작(조회 수, 시각)을 새 일정으로 고치고 보고에 목록을 적는다.
- [ ] **Step 5: 커밋한다.** `git commit -m "fix(account): retry the first publish in seconds and on resume or a network change"`.

### Task 4: FFI와 Flutter — `PublishStatus`

**Files:**
- Modify: `app/rust/src/api/account.rs:74-87` (`PublishStep`, `PublishProgress`, `PublicationView.progress`), `app/rust/src/convert.rs:337` 근처 From, 생성물(`bash tools/gen_bindings.sh`)
- Create: `app/lib/account/publish_status.dart`, `app/test/publish_status_test.dart`
- Modify: `app/lib/account/account_routes.dart:95-101`(전경 복귀), `:490-492`(홈), `app/lib/account/screens/devices_screen.dart:151-156`
- Test: `app/test/account_onboarding_test.dart`, `app/test/pair_devices_test.dart`

**Interfaces:**
- Consumes: Task 3의 `progress`, 기존 `AccountModel.refreshRecord(List<int> peer)`, `model.busy`.
- Produces: `({String status, String elapsed, String? hint}) publishStatusText(a.PublishProgress p, int nowSeconds)`, `class PublishStatus extends StatefulWidget { PublishStatus({required a.PublishProgress progress, required VoidCallback? onRetry}) }`.

- [ ] **Step 1: 실패하는 시험을 쓴다.**

```rust
// convert.rs
#[test] fn publish_progress_crosses_the_bridge() {
	// core PublishProgress{NoAnswer, 1000, 3, 1010} → api 같은 값; None → None.
}
```

```dart
// publish_status_test.dart
test('status per step', ...);        // Trying/Checking/NoAnswer → Global Constraints 첫 줄 문구 셋
test('elapsed text', ...);           // since 1000: now 1045 → '45초 지났어요', now 1080 → '1분 20초 지났어요', now 1000 → '0초 지났어요'
test('hint only after a minute of no answer', ...); // NoAnswer now-since 59 → null, 60 → 힌트 문구; Checking 120 → null
testWidgets('retry button calls back and the elapsed line ticks', ...); // '지금 다시 시도' 탭 → onRetry 1번; pump(1 s) 뒤 지난 시간이 1초 늘어남
// account_onboarding_test.dart
testWidgets('home shows publish status and retries my record', ...); // LocalReady + progress NoAnswer → 문구, '반영되면 연락처 추가와 메시지가 자동으로 이어져요.', 버튼 탭 → refreshRecord(내 peer) 1번
testWidgets('resume refreshes my record while waiting', ...);        // LocalReady에서 resumed → refreshRecord 1번
testWidgets('resume_when_active_does_not_refresh', ...);             // Active에서 resumed → refreshRecord 0번
// pair_devices_test.dart
testWidgets('devices screen shows publish status instead of blocked', ...); // state LocalBlocked + progress NoAnswer → '이 기기에서 차단됨' 없음, NoAnswer 문구 있음
```

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test --locked -p chat_ffi -j 2 -- convert`. 그다음 `app`에서 `flutter test test/publish_status_test.dart`(파일마다 하나씩). Expected: FAIL.
- [ ] **Step 3: 구현한다.** FFI 두 타입과 변환, 생성물. `publishStatusText`는 Global Constraints의 문구만 쓴다. `PublishStatus`는 `Timer.periodic(Duration(seconds: 1))`로 `setState`하고 `dispose`에서 끈다. 홈은 `view.publication.progress`가 있으면 기존 문장 대신 `PublishStatus`, 없으면 기존 문장. 전경 복귀는 `state == resumed`이고 phase가 `localReady`·`publishPending`이며 `publicPeerId`가 있을 때만 `model.refreshRecord`.
- [ ] **Step 4: 통과를 확인한다.** Step 2 명령, 바꾼 Dart 시험 파일을 하나씩 `flutter test`, `flutter analyze`, `cargo clippy --locked -p chat_ffi -j 2 -- -D warnings`. CI `windows`·`android`는 브랜치 push로 본다.
- [ ] **Step 5: 커밋한다.** 생성물 포함 경로를 하나씩 `git add`하고 `app/windows/flutter/generated_plugin_*`는 넣지 않는다. `git commit -m "feat(app): show what the first publish is doing and retry it on resume"`.

### Task 5: `server/record_relay` (U1 = VM일 때)

**Files:**
- Create: `server/record_relay/Cargo.toml`(axum `=0.8.9` http1·tokio, tokio `=1.53.2`, pkarr `=8.1.0` dht, http_guard path; dev: mainline `=8.0.1`, tower, http-body-util), `src/lib.rs`, `src/main.rs`, `README.md`, `tests/relay.rs`
- Modify: 루트 `Cargo.toml` members, `Cargo.lock`, `.github/workflows/ci.yml:94-118`(build·test·clippy·artifact `record_relay-x86_64-linux`), `server/push_proxy/deploy/setup.sh`(바이너리, 사용자 `record-relay`, `record_relay.service`, Caddy `handle_path /pkarr/* { reverse_proxy 127.0.0.1:8789 }`, `ufw allow 6881/udp`), `server/queue_server/README.md`의 Caddyfile

**Interfaces:**
- Consumes: pkarr `dht::{DhtClient, DhtConfig}`, `SignedPacket::{from_relay_payload, to_relay_payload}`, `http_guard::{Buckets, client_key, serve, ServeLimits}`.
- Produces: `pub fn router(dht: pkarr::dht::DhtClient) -> axum::Router`, `pub const MAX_RELAY_BODY: usize = 1104;`. HTTP: `PUT /{z32}` → 200 | 400(키·서명·형식) | 413 | 429 | 502; `GET /{z32}` → 200(payload) | 400 | 404 | 429 | 502. 환경 변수 `RELAY_LISTEN`(기본 `127.0.0.1:8789`), `RELAY_DHT_PORT`(기본 6881). 제한: 클라이언트 IP마다 분당 30, burst 10(설계자 판단). Task 6이 이 계약을 쓴다.

- [ ] **Step 1: 실패하는 시험을 쓴다.** `tests/relay.rs`(healthy testnet 30노드의 `DhtClient`로 router를 메모리에서 부름):

```rust
#[tokio::test] async fn put_then_get_returns_the_same_payload() { /* PUT 200 → GET 200, 본문 == to_relay_payload() */ }
#[tokio::test] async fn put_with_a_bad_signature_is_400_and_stores_nothing() { /* 서명 1바이트 바꿈 → 400, 같은 키 GET 404 */ }
#[tokio::test] async fn get_unknown_key_is_404() {}
#[tokio::test] async fn oversize_body_is_413() { /* 1105 B */ }
#[tokio::test] async fn malformed_key_is_400() { /* "abc", 53자 z32가 아닌 값 */ }
#[tokio::test] async fn thirty_first_request_in_a_minute_is_429() {}
```

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test -p record_relay -j 2`(처음 한 번만 `--locked` 없이, lock diff 확인 후 이후는 `--locked`). Expected: FAIL.
- [ ] **Step 3: 구현한다.** queue_server의 구조(`limit.rs`, `serve`)를 따른다. DHT는 `server_mode = true`, 포트 `RELAY_DHT_PORT`. 로그는 상태 코드와 시간만, 키는 남기지 않는다.
- [ ] **Step 4: 통과를 확인한다.** `cargo test --locked -p record_relay -j 2`, `cargo clippy --locked -p record_relay -j 2 -- -D warnings`, `bash -n server/push_proxy/deploy/setup.sh`.
- [ ] **Step 5: 커밋한다.** `git commit -m "feat(server): a pkarr record relay for the first publish"`.

### Task 6: `RelayBackend`와 `RecordRoutes` (U1 = VM일 때)

**Files:**
- Create: `core/chat_core/src/account/relay_backend.rs`(`#[cfg(feature = "push-http")]`), `core/chat_core/src/account/record_routes.rs`
- Modify: `core/chat_core/src/account/mod.rs`, `account/publication.rs:79-84`(`backend()`가 `RecordRoutes`), `core/chat_core/src/queue/mod.rs:68`(`BUILD_URL`을 `pub(crate)`), `core/chat_core/Cargo.toml` dev-dependency `record_relay = { path = "../../server/record_relay" }`, `Cargo.lock`
- Test: `core/chat_core/tests/account_first_publish.rs`, 같은 파일들의 단위 시험

**Interfaces:**
- Consumes: Task 1 `PkarrBackend::{healthy, forget_weak}`, Task 5 HTTP 계약과 `record_relay::router`, `push::client::https_client(release: bool)`.
- Produces: `pub struct RecordRoutes`(`RecordBackend` 구현), `pub(crate) fn relay_url() -> Option<String>`(= `BUILD_URL` 끝 `/`를 뗀 뒤 `/pkarr`), `#[cfg(all(feature = "test-hooks", debug_assertions))] pub fn RecordRoutes::for_test(dht: PkarrBackend, relay_base: Option<String>) -> Result<Self, CoreError>`.

- [ ] **Step 1: 실패하는 시험을 쓴다.**

```rust
// relay_backend.rs
#[tokio::test] async fn relay_payload_for_another_key_is_unavailable() { /* 다른 키로 서명한 200 본문 → Err(RecordUnavailable) */ }
#[tokio::test] async fn relay_404_is_completed_absent_and_5xx_is_unavailable() {}
// record_routes.rs
#[tokio::test] async fn healthy_dht_sends_nothing_to_the_relay() {}
#[tokio::test] async fn unhealthy_dht_asks_both_and_found_wins() { /* DHT Err, relay Found → Found; 둘 다 Found면 seq 큰 쪽 */ }
#[tokio::test] async fn relay_publish_clears_weak_memory() { /* tiny DHT weak + relay 200 → Ok; 이어서 DHT가 그 packet을 찾으면 Found */ }
#[test] fn relay_url_follows_the_queue_url() { /* Some("https://q.example/") → Some("https://q.example/pkarr"); None → None */ }
```

```rust
// tests/account_first_publish.rs
#[tokio::test(flavor = "multi_thread")]
async fn fresh_account_on_a_dead_dht_becomes_active_through_the_relay() {
	// DHT dead, 릴레이 = record_relay::router(healthy testnet)를 127.0.0.1 http로. 신호 없이 10초 안에 Active.
}
#[tokio::test(flavor = "multi_thread")]
async fn relay_sees_nothing_once_the_dht_is_healthy() {
	// healthy DHT + 요청을 세는 릴레이. Active 뒤 refresh_record(own) 두 번 → 릴레이 요청 수가 Active 때와 같음.
}
```

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- account::relay_backend account::record_routes`, `cargo test --locked -p chat_core --features test-hooks --test account_first_publish -j 2`. Expected: FAIL.
- [ ] **Step 3: 구현한다.** 규칙은 spec 4.1 C의 세 항목. 동시 사용은 `tokio::join!`. 릴레이 요청은 8초 제한. `RecordRoutes::publish`는 릴레이가 200이면 `dht.forget_weak(packet)`. `push-http`가 없는 빌드(`chat_nse`)는 relay가 `None`이다.
- [ ] **Step 4: 통과를 확인한다.** Step 2 명령, 로컬 lint 관문, `cargo check --locked -p chat_nse -j 2`.
- [ ] **Step 5: 커밋한다.** `git commit -m "feat(account): fall back to the record relay while the DHT is unhealthy"`.

### Task 7: VM 배포 (사용자가 말할 때만)

- [ ] 사용자가 배포를 말한다. 그 전에는 이 Task를 시작하지 않는다.
- [ ] Task 5가 든 커밋의 CI artifact `record_relay-x86_64-linux`를 받아 `server/queue_server/README.md`의 배포 절차대로 `/tmp`에 둔다.
- [ ] 사용자가 Oracle 콘솔의 보안 목록에 UDP 6881 ingress를 더한다(사용자 조작).
- [ ] VM에서 `sudo bash setup.sh`를 실행한다. Expected: `record_relay`·`push_proxy`·`queue_server`·`caddy` 모두 active.
- [ ] 확인: `curl -s -o /dev/null -w '%{http_code}' https://chatproject-push.duckdns.org/pkarr/<무작위 z32 키>` → `404`. `journalctl -u record_relay -n 20`에 키가 없음.

### Task 8: 결과 문서, E2E, 기기 확인

**Files:**
- Create: `docs/superpowers/results/2026-11-xx-first-publish.md`

- [ ] **Step 1:** 브랜치를 push하고 CI가 모두 GREEN인지 본다.
- [ ] **Step 2:** Network E2E를 마지막 제품 커밋에서 두 번 dispatch한다. Expected: `m3`와 `m4`가 두 번 연속 GREEN(merge 관문).
- [ ] **Step 3:** U1이 VM이면 Task 7이 끝났는지 확인한다. APK를 CI `android-apk`에서 받는다.
- [ ] **Step 4:** 사용자가 spec 6절 기기 확인 1–7을 한다. 시각, logcat 줄, 화면 사진을 받는다.
- [ ] **Step 5:** 결과 문서를 쓴다. 자동 시험 표(Task 1–6의 시험 이름과 CI run), E2E 두 run, 기기 확인 표(run마다 Active까지 초, 게시 저장 노드 수, 릴레이 사용 여부, 소개까지 초), U3 판정, spec 9절 한계의 결과, 아래 6절 "증명되지 않은 것"의 결과.
- [ ] **Step 6:** `git commit -m "docs(first-publish): results and the device check"`.

## 5. Spec coverage

| spec 절 | Task |
|---|---|
| 3.1 R1·R2 (작은 표에서 안 나옴) | 1(새로 만들기), 3(주소 변화), 6(릴레이) |
| 3.1 R3 (`stored_at=1` 성공) | 1(`publish_strength`, 약한 packet) |
| 3.1 R4, 3.3 (60초 tick) | 2, 3 |
| 3.2 (전경 복귀, 네트워크 변화) | 3(주소 변화, lifecycle), 4(Dart resumed) |
| 3.4, 4.3 (화면) | 2(데이터), 3(view), 4(위젯) |
| 4.1 A1·A2·A3 | 1 |
| 4.1 C, U1·U2 | 5, 6, 7 |
| 4.2 소개 당기기 | 3 |
| 5 값 | Global Constraints, 1, 2, 5, 6 |
| 6 시험·기기 확인 | 각 Task, 8 |
| 7 바꾸지 않는 것 | Global Constraints |
| 8 결정, 9 한계 | Execution, 8 결과 문서 |

## 6. 증명되지 않은 것 (계획 시점)

- 200노드가 아닌 30노드 testnet에서 `stored_at`이 5 이상 나온다는 것은 mainline의 K=20과 seeded 표에서 추정했다. Task 1 Step 4가 처음 확인한다. 안 되면 노드 수를 늘리고 적는다.
- dead bootstrap에서 pkarr가 `NoResponses`와 `NoDhtNodesQueried` 중 무엇을 내는지 확인하지 않았다. 둘 다 건강하지 않음이므로 시험 기대값은 `RecordUnavailable`로 둔다.
- `contact_intro.rs` fixture가 초대받은 기기의 내 레코드 관측을 잡아 둘 수 있는지 확인하지 않았다. 안 되면 `IntroRuntime::due_all` 단위 시험과 `commit_records` 호출 위치 검토로 대신하고 그렇게 적는다.
- 60초 `interval`에 기대는 기존 시험 수를 세지 않았다. Task 3 Step 4가 찾는다.
- `watch_addr`가 Android의 Wi-Fi↔LTE 전환에서 바뀐다는 것은 기기 확인 4번이 처음 보여 준다.
