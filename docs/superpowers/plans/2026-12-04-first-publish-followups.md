# First Publish Follow-ups Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 첫 게시 마지막 리뷰가 남긴 후속 작업 1·3·4·5·6·7을 닫는다. 게시 충돌이 릴레이에서 성공으로 바뀌지 않고, 복귀 신호가 플랫폼마다 한 번만 시도하고 데스크톱 포커스 폭주에도 묶이며, 진단 줄이 Android logcat에 보이고, 시도 중에 온 신호의 동작이 시험으로 고정된다.

**Architecture:** `RecordRoutes`가 DHT 오류 중 `RecordUnavailable`만 릴레이로 넘긴다. 진단 줄은 새 `account::diagnostics::emit` 한 곳을 지나 stderr와 `log` facade(target `chat_account`)로 함께 간다. Dart의 복귀 nudge는 새 코어 명령 `Nudge`를 부르고 iOS에서는 부르지 않는다. `Nudge`의 3초 간격은 순수 `PublishRetry`가 마지막 시도의 끝 시각으로 정하고 actor는 그 결과만 적용한다. 시도 중 주소 변화 신호는 동작을 바꾸지 않고 시험만 더한다.

**Tech Stack:** Rust 1.92.0, pkarr 8.1.0, mainline 8.0.1(dev), tokio, `log` 0.4.34(이미 `Cargo.lock`에 있음, `chat_core` 직접 의존으로만 더함), flutter_rust_bridge 2.11.1, Flutter 3.44.6. 새 외부 crate와 Dart 패키지 없음.

**Spec:** [첫 게시 설계](../specs/2026-11-29-first-publish-design.md)(4.1 C의 "릴레이로 넘기는 실패", 4.2의 "복귀는 플랫폼마다 한 길"·"복귀 nudge의 최소 간격"·"시도 중에 온 신호", 6절의 "진단 줄의 logcat", 모두 2026-12-04 설계자 판단은 이 계획과 같은 커밋에서 더함). [첫 게시 결과](../results/2026-12-03-first-publish.md)의 "후속 작업". 구현자는 spec, 결과 문서의 그 절, 이 계획을 모두 읽는다.

**범위 밖:** 후속 작업 2(관측 전 actor가 더 오래 막힘). 기기에서 먼저 잰다(사용자 결정 2026-12-04).

## Global Constraints

- 값: `NUDGE_MIN_GAP = 3 s`(= `FAST_DELAYS_S[0]`), `log` target `"chat_account"`, level `info`. 기존 `FAST_DELAYS_S = [3, 5, 10, 20, 40]`, `STEADY_DELAY_S = 60`, `RENEW_MIN_INTERVAL_MS = 30_000`은 바꾸지 않는다.
- 진단 줄 whitelist(문자열을 바꾸지 않음, 키·packet·주소·seq 없음): `account_dht client renewed`, `account_dht lookup started`, `account_dht publish started`, `account_dht publish outcome=<..>[ stored_nodes=<n>]`, `account_dht lookup outcome=<..>`, `account_relay lookup outcome=found|absent|unavailable`, `account_relay publish outcome=stored|unavailable`. Windows·Linux의 stderr 출력은 한 바이트도 바뀌지 않는다.
- 바꾸지 않음: 계정 저장 상태 형식(`RecordState::encode`), `reconcile` 규칙, 오류 코드, `Refresh` 명령의 동작(간격 없음), 주소 변화 신호와 iOS lifecycle 가지의 동작, E2E 레코드 서버(`puppet/records.rs`), `server/record_relay`.
- 기존 규칙 유지: 단일 storage writer, 네트워크 await를 커밋이나 `Mutex` guard에 걸치지 않음, test hook은 `#[cfg(all(feature = "test-hooks", debug_assertions))]`, 릴리스 산출물에 시험 표식 없음(`tools/ci/check_release_hooks.py`).
- 버전 고정: `Cargo.lock`의 `libc =0.2.189`를 풀지 않는다. `cargo update` 금지. 이번 lock 변경은 `chat_core` 의존 목록에 `"log",` 한 줄뿐이어야 한다. 외부 crate 버전이 하나라도 바뀌면 멈추고 보고한다.
- **이 PC에서 창이 뜨는 시험을 돌리지 않는다.** cargo는 PowerShell에서, 항상 `-j 2`, 명령은 하나씩. `chat_core` 전체 시험과 `--all-targets` clippy는 CI에서만. 로컬은 이 계획이 이름 붙인 시험 파일과 모듈만, 파일 하나씩 돈다. 그 밖은 브랜치 push로 CI를 본다. PR은 만들지 않는다.
- 로컬 lint 관문: `cargo clippy --locked -p chat_core --features test-hooks --lib --profile test -j 2 -- -D warnings`. `app/rust`를 바꾼 Task는 `cargo clippy --locked -p chat_ffi -j 2 -- -D warnings`와 `app`에서 `flutter analyze`도.
- 작업 root는 worktree `C:/wt/ChatProject/fp-followups`(브랜치 `HyunwookYoo/fp-followups`, base `main` 218a8c6). `C:/ChatProject`의 작업 트리는 건드리지 않는다. `git add .` 금지, 경로를 지정해 커밋. `app/windows/flutter/generated_plugin_*`는 절대 stage하지 않는다. 커밋 메시지는 빈 줄 하나 뒤 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`로 끝난다. merge는 merge commit만. main push는 사용자가 말할 때만.
- **VM 배포 없음.** 어느 Task도 `server/record_relay`나 VM 설정을 바꾸지 않는다. 바꿔야 하게 되면 멈추고 보고한다.
- **merge 관문:** 마지막 제품 커밋에서 CI 모두 GREEN, Network E2E `m3`와 `m4`가 두 번 연속 GREEN. 다른 단계의 실패는 main에 있던 flake임을 증거로 짚을 때만 막지 않는다(결과 문서 "flake 후보" 목록).

## Execution

subagent 방식, poteto mode(first-publish와 같음). 모든 subagent는 `pstack:poteto-agent`이고 kickoff 첫 줄에서 poteto mode의 `worker.md`를 읽는다. 진행 기록은 worktree의 `.superpowers/sdd/2026-12-04-fp-followups/`(git 밖)에 Task별 보고와 `decisions.tsv`로 둔다.

| 역할 | 모델 | effort |
|---|---|---|
| 구현 Task 1·2·3·4 | Opus 5.5 | high |
| 구현 Task 5(결과 문서·관문) | Opus 5.5 | medium |
| 작업별 검토 | Opus 5.5 | high |
| 수정 라운드 | 그 Task 구현과 같게 | 같게 |
| 마지막 전체 브랜치 검토 | Fable 5.2 | high |

## Engineering Principles (모든 Task)

구조적 일관성, 안정성, 성능, SOLID. 작업별 검토자와 마지막 검토자는 항목마다 "지킴 / 어김(파일:줄과 이유)"을 판정한다.

- 구조적 일관성: 릴레이로 넘길지는 `record_routes::falls_back` 한 곳, 진단 출력은 `diagnostics::emit` 한 곳, 시도 간격은 `PublishRetry` 한 곳. 복귀 시도는 플랫폼마다 한 길.
- 안정성: 충돌은 충돌로 끝난다(릴레이가 덮지 않음). 신호 폭주(포커스, 주소 변화)에도 시도는 묶인다. 시험은 고정 sleep이 아니라 관측한 시각과 여유 있는 경계로 판정한다.
- 성능: 건강한 DHT와 충돌에서 릴레이 요청 0. 관측된 계정은 nudge로 조회하지 않는다. 데스크톱 포커스 폭주는 3초에 시도 하나.
- SOLID: 간격 계산은 순수 `PublishRetry`, actor는 결과만 적용. `RecordRoutes`는 길 고르기만, 오류 분류는 backend가 한다.

## Review Focus

1. **릴레이가 받아 줄 상황의 게시 충돌**: `RecordConflict`로 끝나고 릴레이 요청 0. — Task 1 `a_publish_conflict_stays_a_conflict_and_skips_the_relay`.
2. **사람이나 시험이 `Refresh`를 연달아 부른다**(`지금 다시 시도`, 코어 시험 약 80곳, E2E puppet): 매번 바로 시도한다. — Task 3 `own_refresh_is_never_paced`.
3. **Active 계정에서 데스크톱 포커스가 오간다**: 조회가 늘지 않는다. — Task 3 `nudge_on_an_observed_account_looks_nothing_up`.
4. **iOS에서 Dart `resumed`가 native 복귀보다 먼저 온다**: Dart는 아무 명령도 보내지 않는다. — Task 3 Dart `resume on iOS leaves my record to the native resume`.
5. **데스크톱 stderr를 세는 시험**: `unhealthy_call_renews_client_once_per_interval`(자식 프로세스 stderr에서 `account_dht client renewed`가 정확히 2줄)이 그대로 통과한다. — Task 2 Step 4.

---

## 1. 순서와 파일 지도

```
Task 1 RecordRoutes ── Task 2 diagnostics ── Task 3 Nudge·iOS ── Task 4 시도 중 신호 시험 ── Task 5 결과·관문
```

순서대로 한다(Task 3·4는 같은 시험 파일, Task 1·2는 같은 backend 모듈을 만진다). 각 Task 뒤 브랜치를 push해 CI `rust`를 본다.

| 경로 | 책임 | Task |
|---|---|---|
| `core/chat_core/src/account/record_routes.rs` | 릴레이로 넘길 오류, 시험 | 1 |
| `core/chat_core/src/account/relay_backend.rs` 1–4행 | 낡은 모듈 주석 | 1 |
| `core/chat_core/src/account/diagnostics.rs`(새), `account/mod.rs` | `emit`, 시험용 capture logger | 2 |
| `core/chat_core/src/account/pkarr_backend.rs`, `relay_backend.rs` | 진단 줄을 `emit`으로 | 2 |
| `core/chat_core/Cargo.toml`, `Cargo.lock` | `log = "0.4"` | 2 |
| `core/chat_core/src/account/manager/publish_retry.rs` | `NUDGE_MIN_GAP`, `finish`의 끝 시각, `nudge_not_before` | 3 |
| `core/chat_core/src/account/manager.rs` | `Command::Nudge`, `AccountHandle::nudge_record`, actor `nudge` | 3 |
| `app/rust/src/api/account.rs`, 생성물(`tools/gen_bindings.sh`) | FFI `nudge_my_record` | 3 |
| `app/lib/account/account_client.dart`, `account_model.dart`, `account_routes.dart` | client 메서드, nudge, iOS 제외 | 3 |
| `app/test/account_onboarding_test.dart`, `account_model_test.dart`, `support/fake_mailbox.dart`(그리고 `implements AccountClient`인 모든 fake) | Dart 시험 | 3 |
| `core/chat_core/tests/account_first_publish.rs` | Nudge 시험(3), 시도 중 신호 시험(4) | 3, 4 |
| `docs/superpowers/results/2026-12-03-first-publish.md` | 후속 작업 상태 | 5 |

---

## 2. Tasks

### Task 1: 릴레이는 `RecordUnavailable`일 때만 (후속 1, 5)

**Files:**
- Modify: `core/chat_core/src/account/record_routes.rs:1-2`(모듈 주석), `:44-67`(`lookup`, `publish`), 같은 파일 시험 모듈
- Modify: `core/chat_core/src/account/relay_backend.rs:1-4`(모듈 주석)

**Interfaces:**
- Consumes: `PkarrBackend`(`publish_error`가 `NotMostRecent` → `RecordConflict`, 그 밖 → `RecordUnavailable`; 조회 오류는 `RecordUnavailable`, 잘못된 키는 `AuthFailed`).
- Produces: `fn falls_back(error: &CoreError) -> bool`(`record_routes.rs` 안, private). `true`는 `error.code == ErrorCode::RecordUnavailable`일 때뿐.

- [ ] **Step 1: 실패하는 시험을 쓴다**(`record_routes.rs` 시험 모듈, 기존 `FakeRelay`·`healthy()`·`dht()`·`within()` 사용).

```rust
#[tokio::test]
async fn a_publish_conflict_stays_a_conflict_and_skips_the_relay() {
    let net = healthy();
    let relay = FakeRelay::new(None, true); // a relay that would answer 200
    let routes = routes(dht(&net.bootstrap), &relay);
    within(routes.publish(&packet_at(SEED + 8, 2_000))).await.unwrap();
    // An older packet of the same key: pkarr refuses it as NotMostRecent (pkarr-8.1.0 client_impl.rs:217-225).
    let older = within(routes.publish(&packet_at(SEED + 8, 1_000))).await;
    assert_eq!(older.unwrap_err().code, ErrorCode::RecordConflict);
    assert_eq!(relay.requests(), 0);
}

#[tokio::test]
async fn a_lookup_error_other_than_unavailable_skips_the_relay() {
    let (_socket, dead) = dead();
    let relay = FakeRelay::new(Some(packet_at(SEED + 9, 1_000)), true);
    let routes = routes(dht(&dead), &relay);
    let invalid = (0..=u8::MAX).map(|b| [b; 32])
        .find(|k| pkarr::PublicKey::try_from(k).is_err())
        .expect("some [b; 32] is not a curve point");
    assert_eq!(within(routes.lookup(PeerId(invalid))).await.unwrap_err().code, ErrorCode::AuthFailed);
    assert_eq!(relay.requests(), 0);
}
```

- [ ] **Step 2: 실패를 확인한다.** Run(PowerShell): `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- account::record_routes`. Expected: 새 시험 둘 FAIL(첫째는 `Ok(())`라 `unwrap_err` panic, 둘째는 `requests() == 1`). 첫째가 `RecordConflict`가 아닌 다른 오류로 실패하면(pkarr가 `NotMostRecent`를 내지 않음) 멈추고 보고한다.
- [ ] **Step 3: 구현한다.** `lookup`과 `publish`의 `(Err(error), Some(relay))` 가지에 `if falls_back(&error)` guard를 건다. 나머지는 지금처럼 DHT 결과를 그대로 돌려준다. 모듈 주석 1–2행은 "the record relay only after a DHT call failed with `RecordUnavailable`, in that same call". `relay_backend.rs` 1–2행의 "on the push proxy's pooled client"를 "on its own HTTPS client (`push::client::https_client`)"로 고친다.
- [ ] **Step 4: 통과를 확인한다.** Step 2 명령(기존 `a_weak_publish_goes_to_the_relay_after_it_and_clears_weak_memory`, `a_failed_dht_lookup_asks_the_relay_after_it_and_takes_its_found` 포함 모두 PASS), 로컬 lint 관문.
- [ ] **Step 5: 커밋.** `git add core/chat_core/src/account/record_routes.rs core/chat_core/src/account/relay_backend.rs`, 메시지 `fix(account): a publish conflict stays a conflict and skips the relay`.

### Task 2: 진단 줄을 logcat에도 (후속 6)

**Files:**
- Create: `core/chat_core/src/account/diagnostics.rs`
- Modify: `core/chat_core/src/account/mod.rs`(`mod diagnostics;`), `core/chat_core/Cargo.toml` `[dependencies]`에 `log = "0.4"`, `Cargo.lock`
- Modify: `core/chat_core/src/account/pkarr_backend.rs:142,183,205,264-298`, `relay_backend.rs:65-90`

**Interfaces:**
- Produces:
  - `pub(crate) const LOG_TARGET: &str = "chat_account";`
  - `pub(crate) fn emit(output: &mut impl std::io::Write, line: std::fmt::Arguments<'_>)`: `writeln!(output, "{line}")`(오류 무시, 지금처럼), 그리고 `log::info!(target: LOG_TARGET, "{line}")`.
  - `#[cfg(test)] pub(crate) fn logged() -> Vec<(log::Level, String, String)>`: 처음 부를 때 capture logger를 `log::set_logger`로 한 번 설치하고(`OnceLock`, `set_max_level(Info)`), 지금까지 받은 (level, target, message)를 돌려준다. logger는 target이 `LOG_TARGET`인 기록만 받는다.

- [ ] **Step 1: 실패하는 시험을 쓴다.**
  - `diagnostics::tests::a_line_goes_to_the_writer_and_the_log_facade_unchanged`: `emit(&mut buf, format_args!("account_dht publish outcome=weak stored_nodes=1"))` → `buf == b"account_dht publish outcome=weak stored_nodes=1\n"`, `logged()`에 `(Level::Info, "chat_account", "account_dht publish outcome=weak stored_nodes=1")`가 있다.
  - `pkarr_backend::tests::backend_diagnostics_preserve_store_count_and_redact_publish_errors`와 `..._redact_lookup_packets_and_error_payloads`: 기존 writer 단언은 그대로 두고, 각 줄(끝의 `\n` 뺀 것)이 `logged()`에 `Level::Info`, target `chat_account`로 있다는 단언을 더한다.
  - `relay_backend::tests::relay_404_is_completed_absent_and_5xx_is_unavailable`: `logged()`에 `account_relay lookup outcome=absent`와 `account_relay lookup outcome=unavailable`이 있다.
- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test -p chat_core --features test-hooks --lib -j 2 -- account::diagnostics`(이번 한 번만 `--locked` 없이). Expected: FAIL(모듈 없음). 그다음 `git diff Cargo.lock`이 `chat_core` 의존 목록의 `"log",` 한 줄뿐인지 본다. 아니면 멈추고 보고한다.
- [ ] **Step 3: 구현한다.** whitelist의 모든 `writeln!(std::io::stderr().lock(), ...)`와 `log_publish`·`log_lookup`의 `writeln!(output, ...)`를 `emit(…, format_args!(…))`로 바꾼다. 문자열은 한 글자도 바꾸지 않는다.
- [ ] **Step 4: 통과를 확인한다.** `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- account::diagnostics`, 같은 명령의 `-- account::pkarr_backend`(자식 프로세스 시험 `unhealthy_call_renews_client_once_per_interval` 포함), `-- account::relay_backend`, 로컬 lint 관문. 그리고 `cargo tree --locked -p chat_core -e features -i log`에서 `max_level_*`나 `release_max_level_*` feature가 `info`보다 낮게 잡혀 있지 않은지 본다(있으면 릴리스 APK에서 줄이 지워진다. 멈추고 보고).
- [ ] **Step 5: 커밋.** 경로: `core/chat_core/src/account/diagnostics.rs core/chat_core/src/account/mod.rs core/chat_core/src/account/pkarr_backend.rs core/chat_core/src/account/relay_backend.rs core/chat_core/Cargo.toml Cargo.lock`. 메시지 `feat(account): send record diagnostics to logcat too`.

### Task 3: 복귀 nudge — 플랫폼마다 한 길, 코어에서 3초 간격 (후속 3, 4)

**Files:**
- Modify: `core/chat_core/src/account/manager/publish_retry.rs`(상수, 필드, `finish`, 새 메서드, 시험)
- Modify: `core/chat_core/src/account/manager.rs:168`(enum), `:252`(거절 목록), `:528-531`(handle), `:1399` 근처(actor 가지), `:1664-1680`(`publish_attempt`가 `finish`에 끝 시각을 넘김)
- Modify: `app/rust/src/api/account.rs:327` 근처, 생성물(`bash tools/gen_bindings.sh`, Git Bash)
- Modify: `app/lib/account/account_client.dart`, `account_model.dart:250-258`, `account_routes.dart:103-109`
- Test: `core/chat_core/tests/account_first_publish.rs`, `app/test/account_onboarding_test.dart`, `implements AccountClient`인 모든 Dart fake(`rg "implements AccountClient" app`)

**Interfaces:**
- Produces(코어):
  - `pub(super) const NUDGE_MIN_GAP: Duration = Duration::from_secs(FAST_DELAYS_S[0]);`
  - `PublishRetry::finish(&mut self, attempt: Attempt, now: u64, ended: tokio::time::Instant) -> Duration` — 지금 규칙 그대로, 그리고 모든 `attempt`에 대해 `ended`를 기억한다.
  - `PublishRetry::nudge_not_before(&self) -> Option<tokio::time::Instant>` — 끝난 시도가 없으면 `None`, 있으면 `ended + NUDGE_MIN_GAP`.
  - `Command::Nudge(oneshot::Sender<Result<(), CoreError>>)`, `AccountHandle::nudge_record(&self) -> Result<(), CoreError>`.
  - actor `async fn nudge(&mut self) -> Result<(), CoreError>`: 관측되었고 pending이 없으면(주소 변화 가지와 같은 조건, `manager.rs:1416`) `Ok(())`. 아니면 `reset()`; `nudge_not_before()`가 지금보다 뒤면 그 시각이 `next_publish`보다 이를 때만 `schedule_publish(그 시각 - 지금)` 하고 `Ok(())`; 그 밖은 `publish_attempt().await`.
- Produces(FFI·Dart): `pub async fn nudge_my_record() -> Result<(), CoreError>`(`app/rust/src/api/account.rs`), Dart `AccountClient.nudgeMyRecord() -> Future<void>`. `AccountModel.nudgeMyRecord()`는 `client.nudgeMyRecord()`를 부르고 오류를 지금처럼 삼킨다(peer 불필요, `_closed`면 아무것도 안 함). `refreshRecord`·`refreshMyRecord`는 바꾸지 않는다.
- Dart 복귀 조건: 지금 조건 `&& defaultTargetPlatform != TargetPlatform.iOS`.

- [ ] **Step 1: 실패하는 시험을 쓴다.**
  - `publish_retry::tests::nudge_waits_out_the_gap_after_an_attempt_ends`: 새 `PublishRetry`는 `nudge_not_before() == None`. `t0 = Instant::now()`, `start(1000)`, `finish(Unanswered, 1000, t0)` → `Some(t0 + 3 s)`. `finish(Observed, 1003, t0 + 3 s)` → `Some(t0 + 6 s)`. `NUDGE_MIN_GAP == Duration::from_secs(FAST_DELAYS_S[0])`. 기존 시험의 `finish` 호출에는 `Instant::now()`를 넘긴다(기대값은 그대로).
  - `account_first_publish.rs`(기존 `dead()`, `created()`, `settled`, `attempts()` 사용):

```rust
#[tokio::test(flavor = "multi_thread")]
async fn nudge_burst_inside_the_gap_adds_no_attempt() {
    let (_socket, dead) = dead();
    let d = created(dead, None).await;
    within(20, &d.account, settled).await;          // next automatic attempt is >= 5 s away
    tokio::time::sleep(Duration::from_millis(3_200)).await;
    // Past the gap: the nudge tries now (dead DHT -> RecordUnavailable).
    let first = tokio::time::timeout(Duration::from_secs(5), d.account.nudge_record()).await
        .expect("a nudge after the gap tries now");
    assert_eq!(first.unwrap_err().code, ErrorCode::RecordUnavailable);
    let k = attempts(&d.account.snapshot().await.unwrap());
    let ended = tokio::time::Instant::now();
    for _ in 0..5 {
        let r = tokio::time::timeout(Duration::from_secs(1), d.account.nudge_record()).await
            .expect("a nudge inside the gap answers at once");
        assert!(r.is_ok());
    }
    assert_eq!(attempts(&d.account.snapshot().await.unwrap()), k);
    // The one attempt 3 s after `first` ended (about 2.2 s on a dead DHT), and no other before the next fast delay.
    tokio::time::sleep_until(ended + Duration::from_millis(6_500)).await;
    assert_eq!(attempts(&d.account.snapshot().await.unwrap()), k + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn own_refresh_is_never_paced() {
    // dead DHT, settled; refresh_record(own) twice back to back:
    // each returns RecordUnavailable within 5 s and attempts goes k -> k + 2.
}

#[tokio::test(flavor = "multi_thread")]
async fn nudge_on_an_observed_account_looks_nothing_up() {
    // healthy testnet, Active; before = counting.lookups; nudge_record() == Ok(()) at once;
    // after 5 s counting.lookups == before.
}
```

  - Dart(`account_onboarding_test.dart`): `ScreenClient`에 `nudged` 카운터와 `nudgeWait`를 더한다(실패는 `failure`를 따른다). 기존 `resume refreshes my record while waiting`은 `resume nudges my record while waiting`으로 이름을 바꾸고 `c.nudged == 1`, `c.refreshed`는 비어 있음을 단언한다. `a failing resume refresh stays quiet and keeps buttons on`은 `nudgeWait`로 같은 것을 본다. `resume_when_active_does_not_refresh`는 `c.nudged == 0`도 단언한다. 새 시험 `resume on iOS leaves my record to the native resume`: `debugDefaultTargetPlatformOverride = TargetPlatform.iOS`(`addTearDown`으로 되돌림), `localReady`에서 inactive → resumed 뒤 `c.nudged == 0`, `c.refreshed` 비어 있음.
- [ ] **Step 2: 실패를 확인한다.** `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- publish_retry`, `cargo test --locked -p chat_core --features test-hooks --test account_first_publish -j 2`. Expected: FAIL(`nudge_record`, `nudge_not_before` 없음).
- [ ] **Step 3: 코어를 구현한다.** Interfaces 그대로. `own_refresh_tries_now`와 `Refresh` 가지는 바꾸지 않는다.
- [ ] **Step 4: 코어 통과를 확인한다.** Step 2 명령 둘, `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- account::manager`, 로컬 lint 관문.
- [ ] **Step 5: FFI와 Dart를 구현한다.** `nudge_my_record`를 `refresh_record` 옆에 더하고 `bash tools/gen_bindings.sh`로 생성물을 다시 만든다. Dart 변경은 Interfaces 그대로. `account_routes.dart` 103행 주석은 "Android and desktop only: iOS resumes the account natively, and that resume already tries (spec 4.2)."로 바꾼다.
- [ ] **Step 6: Dart 통과를 확인한다.** `app`에서 `flutter test test/account_onboarding_test.dart`, 그다음 `flutter test test/account_model_test.dart`(하나씩), `flutter analyze`, `cargo clippy --locked -p chat_ffi -j 2 -- -D warnings`. CI `bindings`·`windows`·`android`는 push로 본다.
- [ ] **Step 7: 커밋.** 코어·FFI·생성물·Dart를 경로로 지정한다(`git status`로 생성물 경로를 확인하고 `app/windows/flutter/generated_plugin_*`는 빼고). 메시지 `feat(account): pace the resume nudge in the core, one resume path per platform`.

### Task 4: 시도 중에 온 신호의 시험 (후속 7)

**Files:**
- Test: `core/chat_core/tests/account_first_publish.rs`(`Counting`과 `created()`)

**Interfaces:**
- Consumes: `NetworkHandle::simulate_address_change`, Task 3의 `created()` 모양.
- Produces(시험 안): `Counting`에 `hold: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>`, `entered: tokio::sync::Notify`, `starts: Mutex<Vec<tokio::time::Instant>>`, `ends: Mutex<Vec<tokio::time::Instant>>`. `lookup`은 시작 시각을 적고, `hold`가 있으면 꺼내 `entered.notify_one()` 뒤 그 receiver를 기다리고, 안쪽 조회를 한 뒤 끝 시각을 적는다(`std::sync::Mutex` guard를 await에 걸치지 않는다). 기존 `lookups` 카운터는 그대로.

- [ ] **Step 1: 시험을 쓴다.**

```rust
#[tokio::test(flavor = "multi_thread")]
async fn a_signal_during_an_attempt_runs_the_next_one_right_after_it_once() {
    // dead DHT, settled. Arm `hold`. network.simulate_address_change() -> an attempt starts and waits.
    // timeout(5 s, entered.notified()). n = starts.len().
    // simulate_address_change() three times while it waits, then release `hold`.
    // Wait until ends.len() == n + 1. E1 = ends[n - 1] (the held attempt), S2 = starts[n], E2 = ends[n].
    // assert: S2 - E1 < 1 s   (the fast delay alone would be 3 s)
    // assert: after E2 + 1.5 s, starts.len() == n + 1  (the three signals made one follow-up, spec 4.2 "시도 중에 온 신호")
}
```

- [ ] **Step 2: 통과를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --test account_first_publish -j 2 -- a_signal_during_an_attempt`. Expected: PASS(동작은 이미 있다. 시험이 그것을 고정한다).
- [ ] **Step 3: 시험이 무는지 확인한다.** `manager.rs`의 주소 변화 가지에서 `self.schedule_publish(Duration::ZERO);`를 잠시 지우고 Step 2를 돌린다. Expected: FAIL(`S2 - E1 >= 3 s`). 되돌리고 `git diff core/chat_core/src`가 비었는지 본다. 보고에 두 run을 적는다.
- [ ] **Step 4: 파일 전체를 돈다.** `cargo test --locked -p chat_core --features test-hooks --test account_first_publish -j 2`. Expected: 모두 PASS.
- [ ] **Step 5: 커밋.** `git add core/chat_core/tests/account_first_publish.rs`, 메시지 `test(account): pin the attempt a signal during an attempt starts`.

### Task 5: 결과 문서와 merge 관문

**Files:**
- Modify: `docs/superpowers/results/2026-12-03-first-publish.md`("후속 작업" 1·3·4·5·6·7의 상태와 커밋, "리뷰가 남긴 작은 것"의 게시 충돌 줄을 "고침")

- [ ] **Step 1:** 마지막 제품 커밋을 push하고 CI가 모두 GREEN인지 본다. 빨간 단계는 결과 문서의 flake 후보와 짚어 보고 main에도 있던 것인지 증거로 가른다.
- [ ] **Step 2:** Network E2E를 마지막 제품 커밋에서 두 번 dispatch한다. Expected: `m3`와 `m4`가 두 번 연속 GREEN.
- [ ] **Step 3:** 결과 문서를 고친다. 후속 작업마다 한 줄(무엇을 했는지, 커밋, 시험 이름, CI run). 후속 2는 "남음(기기에서 잰다)". 선택 기기 확인(사용자가 할 때): Android에서 `adb logcat`에 `account_dht`·`account_relay` 줄이 보이는지. merge 관문은 아니다.
- [ ] **Step 4: 커밋.** `git add docs/superpowers/results/2026-12-03-first-publish.md`, 메시지 `docs(first-publish): close the follow-ups`.

---

## 3. 증명되지 않은 것

- pkarr가 30노드 testnet에서 더 오래된 packet 게시를 `NotMostRecent`로 거절한다는 것은 pkarr 자체 시험(`pkarr-8.1.0/src/client/tests.rs` 905–925행, 같은 client의 cache 검사)에서 읽었다. 우리 `PkarrBackend` 구성의 cache가 켜져 있는지는 Task 1 Step 2가 처음 본다.
- 의존 그래프 어딘가가 `log`의 `release_max_level_*`를 켜면 릴리스 APK에서 줄이 지워진다. Task 2 Step 4가 본다.
- 데스크톱 포커스 폭주의 실제 빈도는 재지 않았다. 3초 간격은 일정의 첫 빠른 지연과 맞춘 값이다(spec 4.2 설계자 판단).
