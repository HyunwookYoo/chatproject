# Invite Consent Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 한쪽이 상대의 초대를 추가하면 대화가 시작되게 한다. 초대받은 기기가 초대의 nonce를 초대한 기기에 보내고, 초대한 기기는 그 nonce가 자기가 만든 유효한 초대의 것이면 보낸 계정을 연락처에 추가하고 알린다. 어느 경로로든 연락처가 생기면 그 상대의 `전송 보류` 텍스트가 저절로 다시 나간다. 연락처를 지울 수 있고, 지운 계정은 지우기 전에 받은 내 초대나 내 다른 기기의 Welcome으로 다시 생기지 않는다.

**Architecture:** kind 17에 요청 op 6 `ContactIntro`와 답 op 15 `Introduced`를 더한다(`mls/wire.rs`). 계정 상태 CBOR에 발급한 초대 목록(Active 12번째 칸), 지운 계정 목록(Active 13번째 칸), 연락처별 대기 소개(연락처 7번째 칸)를 더하고, 모두 비어 있으면 지금 바이트 그대로다(`account/intro.rs`, `contacts.rs`, `storage/schema.rs`). 새 actor 모듈 `account/manager/intro.rs`가 받는 쪽 처리, 보내는 쪽 tick, 답 해석을 맡는다. 연락처 추가는 `add_contact` 한 함수로 모으고 그 함수가 보류를 풀고 지운 계정 목록에서 뺀다. 연락처 삭제는 보내지 못한 텍스트를 먼저 취소하고(`MessageDbOp::CancelPeer`) 계정 커밋 하나로 연락처를 빼고 지운 계정 목록에 넣는다. 앱은 내 이름 입력란, 소개 중 표시, 초대한 쪽 OS 알림, 바뀐 보류 문구, 연락처 삭제 확인 창, 지운 상대 대화의 입력란 숨김을 더한다.

**Tech Stack:** Rust 1.92.0, 기존 minicbor·tokio·iroh(모두 Cargo.lock 버전). 새 의존성 없음. Flutter 3.44.6, flutter_rust_bridge 2.11.1, uniffi(지금 버전). 새 Dart 패키지 없음.

**Spec:** [초대 동의 설계](../specs/2026-11-28-invite-consent-design.md). 상위: [M4 설계](../specs/2026-10-21-m4-storage-outbox-design.md) 7·13절, [M5 설계](../specs/2026-11-01-m5-mls-1to1-design.md) 4.4·4.4a·4.5·4.6절, [M8 설계](../specs/2026-11-22-m8-queue-design.md) 7.1절. 구현자는 spec과 이 계획을 모두 읽는다.

## Global Constraints

- 값(spec 그대로): nonce 16 B, 이름 `validate_name` 규칙(UTF-8 64 B 이하, 제어 문자·U+2028·U+2029 없음), 만료 허용 폭 `INVITE_SKEW_S = 300`, 발급 목록 상한 `MAX_ISSUED_INVITES = 32`, 지운 계정 목록 상한 `MAX_REMOVED_PEERS = 64`, 소개 다시 시도 `INTRO_RETRY_MS = 30_000`, 소개를 기다리는 그룹 대기 `INTRO_WAIT_MS = 30_000`, 연달은 무응답 상한 `INTRO_SILENT_LIMIT = 3`, 연락처 상한 1,000(지금 값).
- wire: 요청 `[1, 6, nonce, name|null]`, 답 `[1, 15, result]`, result 0 Added · 1 Known · 2 Expired · 3 Unknown · 4 Full. 지운 계정의 소개는 `Unknown`이다(새 코드 없음). 지금 `MlsFrame`·`MlsReply` 규칙(크기 먼저, 다시 인코딩이 입력과 같음)을 따른다.
- 소개는 `Via::Direct`에서만 받아들인다. `mls_request`에 다른 경로(메일박스·푸시·큐)로 온 `ContactIntro`는 `MlsReply::Busy`이고 아무것도 바꾸지 않는다. 소개는 `mls_delivery`, M6 기록, M7 푸시, M8 큐에 넣지 않는다.
- 문구(spec 4절, 13.1절 그대로): `상대에게 보일 내 이름`, `비워 두면 이름 없이 추가돼요.`, `상대에게 연락처 추가를 알리는 중이에요.`, 알림 제목 `새 연락처`, 본문 `‹이름›님이 내 초대로 연락처에 추가됐어요`(이름은 U+2068…U+2069로 감쌈) 또는 `내 초대로 새 연락처가 추가됐어요`, 보류 문구 `상대가 아직 나를 연락처에 추가하지 않았어요. 상대에게 새 초대를 받아 다시 추가해 주세요.`, 삭제 버튼 `연락처 삭제`, 확인 창 제목 `이 연락처를 삭제할까요?`, 본문 `대화 기록은 이 기기에 남아요. 아직 보내지 못한 메시지는 전송 취소돼요. 상대는 전에 받은 내 초대로 다시 추가되지 않아요. 내 다른 기기의 연락처는 그대로예요.`, 버튼 `유지`·`연락처 삭제`, 지운 상대 대화의 안내 `연락처에서 삭제한 상대예요. 다시 연락처에 추가하면 메시지를 보낼 수 있어요.`
- 계정 상태 호환(spec 7.4): 두 목록이 비면 Active는 11칸, 지운 계정 목록만 비면 12칸, 지운 계정 목록이 있으면 13칸(발급 목록이 비면 12번째 칸 null). 대기 소개가 없으면 연락처는 6칸이다. 지금 기기의 상태와 fixture가 그대로 열려야 한다. SQL 스키마 버전(v5)은 바꾸지 않는다.
- 기존 규칙 유지: 단일 storage writer, 계정 상태 변경 하나 = 계정 커밋 하나, 네트워크 await를 커밋에 걸치지 않음, frame 상한 61,440 B, test hook은 `#[cfg(all(feature = "test-hooks", debug_assertions))]`, 릴리스 산출물에 시험 표식 없음(`tools/ci/check_release_hooks.py`).
- 버전 고정: `Cargo.lock`의 `libc =0.2.189`를 풀지 않는다(전체 `cargo update` 금지). 새 crate는 `cargo update -p <name> --precise`로만 더한다.
- **이 PC에서 창이 뜨는 시험을 돌리지 않는다.** 로컬은 Rust·Dart 단위 시험만, `cargo ... -j 2`, `chat_core` 전체 시험과 `--all-targets` clippy는 CI에서만(메모리). 명령은 하나씩. 그 밖은 브랜치 push로 CI를 돌린다. PR은 만들지 않는다.
- 로컬 lint 관문: `cargo clippy --locked -p chat_core --features test-hooks --lib --profile test -j 2 -- -D warnings`. `app/rust`를 바꾼 Task는 `cargo clippy --locked -p chat_ffi -j 2 -- -D warnings`도.
- 작업 root는 격리 worktree(브랜치 `HyunwookYoo/invite-consent`). `git add .` 금지, 경로를 지정해 커밋. `app/windows/flutter/generated_plugin_*`는 절대 stage하지 않는다. 커밋 메시지는 빈 줄 하나 뒤 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`로 끝난다. merge는 merge commit만. main push는 사용자가 말할 때만.

## Execution

subagent 방식, poteto mode로 돌린다(M8과 같음, 사용자 결정 2026-11-28). 모든 subagent는 `pstack:poteto-agent`이고, kickoff 첫 줄에서 poteto mode의 `worker.md`를 읽는다. 구현자와 검토자 모두 아래 "Engineering Principles"의 네 항목을 지키고 판정한다. 모델과 effort는 `~/.claude/rules/pstack-models.md`의 `feature, refactoring: opus high`에서 시작하고, 기계적인 Task는 한 단계 낮춘다. 진행 기록은 worktree의 `.superpowers/sdd/2026-11-28-invite-consent/`(git 밖)에 Task별 보고와 `decisions.tsv`로 둔다.

| 역할 | 모델 | effort |
|---|---|---|
| 구현 Task 2·3·4·5 | Opus 5.5 | high |
| 구현 Task 1·6·7 | Opus 5.5 | medium |
| 작업별 검토 | Opus 5.5 | high |
| 수정 라운드 | 그 Task 구현과 같게 | 같게 |
| 마지막 전체 브랜치 검토 | Fable 5.2 | high |

Task 5는 저장 상태 형식, 두 단계 삭제의 순서, 4.4a 예외를 함께 바꾸므로 high다.

## Engineering Principles (M7·M8과 같음, 모든 Task)

구조적 일관성, 안정성, 성능, SOLID 네 항목을 쓴다. 작업별 검토자와 마지막 검토자는 항목마다 "지킴 / 어김(파일:줄과 이유)"을 판정한다. 이번 작업에서 이름을 바꿀 곳:

- 구조적 일관성: 소개는 kind 17 요청이고, 같은 `launch`·`exchange`·`MlsEvent` 길을 쓴다. 연락처를 더하는 곳은 `add_contact` 하나, 지우는 곳은 `delete_contact` 하나뿐이다. 상수는 `account/intro.rs` 한 곳.
- 안정성: 밖에서 온 입력(소개 frame, 답, 초대 문자열)은 경계에서 타입으로 파싱하고 패닉 없이 타입 있는 결과로 끝난다. 모든 끝 조건(만료, 기기 없음, 모르는 버전, 무응답 3번)이 테스트로 있다. 같은 소개가 몇 번 와도 결과가 같다. 삭제는 어디서 멈춰도 다시 누르면 같은 끝 상태가 된다.
- 성능: tick마다 대기 소개가 없으면 일이 없다. 연락처마다 30초에 한 번만 접속·조회·전송한다.
- SOLID: 답 해석은 순수 함수 `intro_outcome`, 발급 목록과 지운 계정 목록 규칙은 `IssuedInvites`·`RemovedPeers` 메서드(순수), actor 코드는 그 결과만 적용한다.

## Review Focus

1. **지운 계정이 아직 유효한 옛 초대로 소개를 다시 보낸다**: `Unknown`이고 연락처·이벤트가 없다. 재시작 뒤에도 같다. — Task 5 `delete_removes_contact_and_refuses_old_invite_after_reopen`.
2. **내 다른 기기가 지운 상대를 아직 가지고 Welcome을 보낸다**: 이 기기 연락처에 다시 생기지 않는다. 수동으로 다시 추가하면 그 Welcome으로 합류한다. — Task 5 `own_welcome_does_not_readd_deleted_contact_until_manual_add`.
3. **소개가 메일박스 기록·큐 항목으로 온다**: 연락처가 생기지 않고 이벤트도 없다. — Task 3 `intro_from_queue_entry_adds_no_contact`.
4. **초대를 만든 뒤 앱을 다시 켠다**: 재시작 전에 만든 초대로 온 소개가 `Added`다. — Task 2 `issued_invite_and_pending_intro_survive_reopen`, Task 3 `intro_after_inviter_restart_is_added`.
5. **초대한 기기는 꺼져 있고 그 계정의 다른 기기만 켜져 있다**: 텍스트가 `전송 보류`를 거치지 않고 `보내기 대기`로 남다가, 초대한 기기가 켜지면 `전달됨`. — Task 4 `issuing_device_offline_waits_then_delivers`.

이전 판의 "같은 상대의 새 초대를 다시 스캔"과 "소개를 받으면 연결을 닫는 상대"는 다섯 안에서 빠졌지만 시험은 그대로다(Task 2 `accept_existing_contact_refreshes_intro_keeps_alias`, Task 4 `silent_peer_ends_intro_after_three_tries`).

---

## 1. 의존 관계와 순서

```
Task 1 wire ── Task 2 상태 ── Task 3 초대한 쪽 ── Task 4 초대받은 쪽 ── Task 5 연락처 삭제 ── Task 6 FFI·Flutter ── Task 7 ④ m4·결과 문서
```

- 순서대로 한다. Task 3·4·5는 `account/manager/intro.rs`를, Task 3·4는 `tests/contact_intro.rs`를 함께 쓴다.
- Task 4가 끝나면 한쪽 추가가 동작한다. 그 전 Task는 지금 동작을 바꾸지 않는다(Task 3의 `add_contact` 보류 풀기 제외).
- Task 5는 Task 3의 `add_contact`·`receive_intro`, Task 4의 소개 런타임과 `intro_test_hold`를 쓴다. Task 6은 Task 5의 `delete_contact`를 FFI로 잇는다. Task 7의 ④ 시나리오는 Task 4 동작만 쓰지만, 결과 문서가 모든 Task의 시험을 적으므로 마지막이다.
- 한 Task = 브랜치 위 커밋 하나 이상, 각자 시험이 있다. 각 Task 뒤 브랜치를 push해 CI `rust`를 본다.

## 2. 파일 지도

| 경로 | 책임 | Task |
|---|---|---|
| `core/chat_core/src/mls/wire.rs` | `MlsFrame::ContactIntro`, `MlsReply::Introduced`, `IntroResult`, op 범위 주석 | 1 |
| `core/chat_core/src/account/manager/mls.rs` (`label`) | 시험 hook 라벨 `contact_intro` | 1 |
| `core/chat_core/src/account/intro.rs` (새), `account/mod.rs` | 상수, `IssuedInvite(s)`, `PendingIntro` | 2 |
| `core/chat_core/src/account/{invite.rs,contacts.rs,types.rs,storage/schema.rs}` | `parse_with_nonce`, `create`이 발급 항목도 돌려줌, 연락처 7칸, Active 12칸, `ContactView.introducing` | 2 |
| `core/chat_core/src/account/manager.rs` | `create_invite` 저장, `accept_invite(.., my_name)`, `commit_local`, 시험 hook | 2, 3 |
| `core/chat_core/src/account/pair/transfer.rs`, `puppet/account.rs`, `app/rust/src/api/account.rs`, `tests/support/message_network.rs`와 `accept_invite` 호출 시험 | 새 필드·인자 따라가기 | 2 |
| `core/chat_core/src/account/manager/intro.rs` (새), `manager/mod` 선언 | 받는 쪽 `receive_intro` | 3 |
| `core/chat_core/src/account/manager.rs` (`add_contact`), `account/manager/mls.rs` (`own_welcome_peer`, `receive_mls`, `mls_request`) | 연락처 추가 한 곳, 보류 풀기, 소개 분기 | 3 |
| `core/chat_core/src/event.rs` | `CoreEvent::ContactIntroduced` | 3 |
| `core/chat_core/tests/contact_intro.rs` (새), `tests/queue_receive.rs` | 통합 시험 | 3, 4 |
| `account/manager/intro.rs`, `account/manager/mls.rs` (`Task::Intro`, `collected`, `idle_for`, `mls_event`), `account/manager/messages.rs` (`poll_messages`, Blocked 분기), `account/manager.rs` (`install_grant`) | 보내는 쪽 tick, 답 처리, 기다림 규칙 | 4 |
| `core/chat_core/tests/{message_auth,message_outbox,message_service,mls_group,mls_messages,mls_wire,puppet_message}.rs` | 한쪽 거절에 기대는 시험을 hook으로 고정 | 4 |
| `core/chat_core/src/account/intro.rs`, `account/storage/schema.rs` (`LocalAccount.removed`, Active 13번째 칸, `copy_for_update`), `LocalAccount`를 만드는 곳(`manager.rs:1234` 등) | `RemovedPeer(s)`, 인코딩, 불변식 | 5 |
| `core/chat_core/src/account/manager.rs` (`Command::DeleteContact`, `delete_contact`, `add_contact`), `account/manager/intro.rs` (`receive_intro` 4단계, `intro_forget`), `account/manager/mls.rs` (`own_welcome_peer`) | 삭제, 다시 추가 막기 | 5 |
| `core/chat_core/src/message/store.rs` (`MessageDbOp::CancelPeer`, `cancel_row`) | 보내지 못한 텍스트 취소 | 5 |
| `core/chat_core/tests/contact_delete.rs` (새) | 통합 시험 | 5 |
| `app/rust/src/api/{account.rs,chat.rs}`, `app/rust/src/convert.rs`, `app/rust/src/native.rs`, 생성물(`tools/gen_bindings.sh`) | FFI(`delete_contact` 포함), Android 알림 | 6 |
| `app/lib/account/{account_client.dart,account_model.dart,account_routes.dart}`, `app/lib/account/screens/contact_preview_screen.dart`, `app/lib/mailbox/notifier.dart`, `app/lib/main.dart`, `app/lib/network/network_model.dart`, `app/lib/message/screens/{message_presentation.dart,conversation_screen.dart}`, `app/test/*` | 화면, Windows 알림, 문구, 삭제 확인 창, 지운 상대 대화 | 6 |
| `core/chat_core/src/puppet/account.rs`, `tools/e2e/lib/src/{message_scenario.dart,protocol.dart}`, `tools/e2e/test/message_scenario_test.dart`, `docs/superpowers/results/2026-11-xx-invite-consent.md` | ④ `m4`, 결과 문서 | 7 |

## 3. 공통 계약

**wire** (`mls/wire.rs`)

```rust
const OP_CONTACT_INTRO: u64 = 6;
const OP_INTRODUCED: u64 = 15;
pub enum MlsFrame { /* 지금 variant들 */ ContactIntro { nonce: [u8; 16], name: Option<String> } }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntroResult { Added, Known, Expired, Unknown, Full }   // wire 0..=4
pub enum MlsReply { /* 지금 variant들 */ Introduced(IntroResult) }
```

**상태** (`account/intro.rs`)

```rust
pub(crate) const INVITE_SKEW_S: u64 = 300;
pub(crate) const MAX_ISSUED_INVITES: usize = 32;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IssuedInvite { pub nonce: [u8; 16], pub issued_at: u64, pub expires_at: u64 }
/// 만든 순서대로, nonce 중복 없음, 32개 이하.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct IssuedInvites(Vec<IssuedInvite>);
impl IssuedInvites {
    /// now >= expires_at + INVITE_SKEW_S인 항목을 지우고, 꽉 찼으면 가장 먼저 만든 항목(맨 앞)을 지운 뒤 맨 뒤에 넣는다.
    pub(crate) fn issue(&mut self, invite: IssuedInvite, now: u64);
    /// Err(IntroResult::Unknown): 목록에 없음. Err(IntroResult::Expired): now >= expires_at + INVITE_SKEW_S. Ok: 그 항목.
    pub(crate) fn check(&self, nonce: &[u8; 16], now: u64) -> Result<IssuedInvite, IntroResult>;
    pub(crate) fn is_empty(&self) -> bool;
    pub(crate) fn len(&self) -> usize;
    pub(crate) fn encode(&self) -> Vec<u8>;                          // [[nonce, issued_at, expires_at], ...]
    pub(crate) fn decode(input: &[u8]) -> Result<Self, CoreError>;   // 빈 목록·nonce 중복·33개 이상·issued_at >= expires_at 거부
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PendingIntro { pub to: InstallationId, pub nonce: [u8; 16], pub expires_at: u64, pub name: Option<String> }
impl PendingIntro {
    pub(crate) fn ended(&self, now: u64) -> bool;                    // now >= expires_at + INVITE_SKEW_S
}

// Task 5
pub(crate) const MAX_REMOVED_PEERS: usize = 64;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemovedPeer { pub peer: PeerId, pub removed_at: u64 }
/// 넣은 순서대로, peer 중복 없음, 64개 이하. drop할 때 항목을 지운다(Zeroize).
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct RemovedPeers(Vec<RemovedPeer>);
impl RemovedPeers {
    /// 같은 peer가 있으면 빼고, 꽉 찼으면 맨 앞을 지운 뒤 맨 뒤에 (peer, now)를 넣는다.
    pub(crate) fn record(&mut self, peer: PeerId, now: u64);
    pub(crate) fn remove(&mut self, peer: PeerId) -> bool;           // 있었으면 true
    pub(crate) fn contains(&self, peer: PeerId) -> bool;
    /// 항목이 있고 issued_at <= removed_at.
    pub(crate) fn blocks(&self, peer: PeerId, issued_at: u64) -> bool;
    pub(crate) fn is_empty(&self) -> bool;
    pub(crate) fn len(&self) -> usize;
    pub(crate) fn encode(&self) -> Vec<u8>;                          // [[peer, removed_at], ...]
    pub(crate) fn decode(input: &[u8]) -> Result<Self, CoreError>;   // 빈 목록·peer 중복·65개 이상 거부
}
```

- `Contact`에 `pub intro: Option<PendingIntro>`, `LocalAccount`에 `pub(crate) invites: IssuedInvites`와 `pub(crate) removed: RemovedPeers`(Task 5), `ContactView`에 `pub introducing: bool`.
- 연락처 한 항목: 지금 6칸, `intro`가 있으면 7번째 칸 `[to, nonce, expires_at, name|null]`. Active: 지금 11칸, `invites`가 비어 있지 않으면 12번째 칸 `bytes(invites.encode())`. Task 5가 13번째 칸 `bytes(removed.encode())`를 더한다(spec 7.4).

**초대** (`account/invite.rs`)

```rust
pub(crate) fn parse_with_nonce(input: &str, now: u64) -> Result<(InvitePreview, [u8; 16]), CoreError>;  // parse_invite는 이것을 부르고 nonce를 버린다
pub(crate) fn create(keys: &AccountKeys, cert: &InstallationCert, name: Option<String>, now: u64) -> Result<(String, IssuedInvite), CoreError>;  // issued_at = 초대 문자열의 issued_at(= now)
```

**actor** (`account/manager.rs`, `account/manager/intro.rs`)

```rust
// manager.rs
async fn create_invite(&mut self, name: Option<String>) -> Result<String, CoreError>;
async fn accept_invite(&mut self, input: &str, alias: String, my_name: Option<String>) -> Result<ContactView, CoreError>;
async fn commit_local(&mut self, request: Request, edit: impl FnOnce(&mut LocalAccount)) -> Result<(), CoreError>;  // commit_contacts의 몸통
async fn add_contact(&mut self, contact: Contact, request: Request) -> Result<(), CoreError>;  // Task 3. Task 5부터 같은 커밋에서 removed.remove(peer)
pub async fn accept_invite(&self, input: String, alias: String, my_name: Option<String>) -> Result<ContactView, CoreError>;  // AccountHandle
async fn delete_contact(&mut self, peer: PeerId) -> Result<(), CoreError>;  // Task 5
pub async fn delete_contact(&self, peer: PeerId) -> Result<(), CoreError>;  // Task 5, AccountHandle

// manager/intro.rs
pub(super) const INTRO_RETRY_MS: u64 = 30_000;
pub(super) const INTRO_WAIT_MS: u64 = 30_000;
pub(super) const INTRO_SILENT_LIMIT: u8 = 3;
pub(super) async fn receive_intro(&mut self, from: Origin, nonce: [u8; 16], name: Option<String>, request: Request) -> MlsReply;  // Task 3, 4단계는 Task 5
pub(super) enum IntroOutcome { Accepted, Ended, Retry, Silent }
pub(super) fn intro_outcome(result: &Result<MlsReply, ErrorCode>) -> IntroOutcome;  // Task 4, 순수
pub(super) async fn poll_intro(&mut self);                                                       // Task 4
pub(super) async fn intro_answered(&mut self, peer: PeerId, result: Result<MlsReply, ErrorCode>, request: Request);  // Task 4
pub(super) fn intro_pending(&self, peer: PeerId) -> bool;                                       // Task 4
pub(super) fn intro_session_up(&mut self, peer: PeerId, installation: InstallationId);          // Task 4
pub(super) fn intro_forget(&mut self, peer: PeerId);                                            // Task 5: 그 peer의 런타임 항목을 모두 지움
```

**메시지 저장소** (`message/store.rs`, Task 5)

```rust
MessageDbOp::CancelPeer(PeerId, u64)   // (peer, wall ms). 답 MessageDbReply::Done
fn cancel_row(tx: &rusqlite::Transaction<'_>, key: MessageKey, now: u64) -> R<()>;  // 지금 Cancel의 몸통(cancel_requested, outbox 삭제, HandoffWithdraw, revision)
```

**이벤트** (`event.rs`): `CoreEvent::ContactIntroduced { peer: PeerId, conversation: ConversationId, alias: String }`. serde 이름 `contact_introduced`.

**시험 hook** (`AccountHandle`, `#[cfg(all(feature = "test-hooks", debug_assertions))]`)

```rust
pub async fn intro_test_issued(&self) -> Result<usize, CoreError>;                                   // Task 2
pub async fn intro_test_send(&self, invite: String, name: Option<String>) -> Result<MlsReply, CoreError>;  // Task 3: 초대의 발급 기기와 지금 세션으로 소개 하나
pub async fn intro_test_hold(&self, hold: bool) -> Result<(), CoreError>;                            // Task 4: true면 poll_intro가 보내지 않음
```

Task 5는 새 hook을 만들지 않는다. 지운 계정 목록은 소개 답과 연락처 목록으로 확인한다.

## 4. Tasks

### Task 1: wire — `ContactIntro`와 `Introduced`

**Files:**
- Modify: `core/chat_core/src/mls/wire.rs` (op 상수 39줄 근처, `MlsFrame` 43–66, `MlsReply` 71–91, `inner`·`decode`, 모듈 주석 1–8)
- Modify: `core/chat_core/src/account/manager/mls.rs` (`label`, 390–410)
- Test: `core/chat_core/src/mls/wire.rs` `mod tests`

**Interfaces:**
- Consumes: `crate::account::invite::validate_name(&str) -> Result<(), CoreError>`.
- Produces: §3 wire.

- [ ] **Step 1: 실패하는 시험을 쓴다.**

```rust
#[test]
fn contact_intro_round_trips_and_is_bounded() {
    for name in [None, Some("가".repeat(21)), Some("a".repeat(64))] {
        let f = MlsFrame::ContactIntro { nonce: [7; 16], name: name.clone() };
        assert!(MlsFrame::decode(&f.inner()).unwrap() == f);
    }
    // nonce 15·17 B, 이름 65 B, 제어 문자, 필드 수 3·5는 실패
    for bad in [intro_bytes(&[7; 15], None), intro_bytes(&[7; 17], None),
                intro_bytes(&[7; 16], Some(&"a".repeat(65))), intro_bytes(&[7; 16], Some("a\nb"))] {
        assert!(MlsFrame::decode(&bad).is_err());
    }
}
#[test]
fn introduced_codes_round_trip_and_5_is_rejected() {
    for (code, r) in [(0, IntroResult::Added), (1, IntroResult::Known), (2, IntroResult::Expired), (3, IntroResult::Unknown), (4, IntroResult::Full)] {
        let reply = MlsReply::Introduced(r);
        assert_eq!(*reply.inner(), [0x83, 1, 15, code]);
        assert!(MlsReply::decode(&reply.inner()).unwrap() == reply);
    }
    assert!(MlsReply::decode(&[0x83, 1, 15, 5]).is_err());
}
#[test]
fn ops_6_and_15_are_not_read_as_the_other_side() {
    assert!(MlsReply::decode(&MlsFrame::ContactIntro { nonce: [1; 16], name: None }.inner()).is_err());
    assert!(MlsFrame::decode(&MlsReply::Introduced(IntroResult::Added).inner()).is_err());
}
```

`intro_bytes(nonce: &[u8], name: Option<&str>) -> Vec<u8>`는 시험 안에서 minicbor로 `[1, 6, nonce, name|null]`을 직접 쓰는 작은 도우미다.

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- mls::wire`. Expected: 컴파일 실패(`ContactIntro` 없음).
- [ ] **Step 3: §3 wire를 구현한다.** 디코더는 `(OP_CONTACT_INTRO, 4)`에서 `fixed::<16>`, 이름은 null 또는 `str` 뒤 `validate_name`. `(OP_INTRODUCED, 3)`에서 `uint`가 0–4가 아니면 `invalid()`. 모듈 주석의 op 범위를 "0-6"과 "8-15"로 고친다. `label`에 `MlsFrame::ContactIntro { .. } => "contact_intro".into()`.
- [ ] **Step 4: 통과를 확인한다.** 같은 명령. Expected: PASS. 지금 `independent_vectors_for_requests_and_replies`도 PASS. 그다음 로컬 lint 관문.
- [ ] **Step 5: 커밋한다.**

```bash
git add core/chat_core/src/mls/wire.rs core/chat_core/src/account/manager/mls.rs
git commit -m "feat(mls): add ContactIntro request and Introduced reply ops"
```

### Task 2: 상태 — 발급 목록, 대기 소개, 초대 저장

**Files:**
- Create: `core/chat_core/src/account/intro.rs`
- Modify: `core/chat_core/src/account/mod.rs` (모듈 선언), `account/invite.rs:97-206`, `account/contacts.rs`, `account/types.rs:88-97`, `account/storage/schema.rs:112-160, 300-416`, `account/pair/transfer.rs:122-128`(`intro: None`), `account/manager.rs:139-147, 219-224, 439-449, 1342, 3499-3577`, `account/manager/mls.rs:1066-1073`(`intro: None`), `puppet/account.rs:51-54, 146-150`, `app/rust/src/api/account.rs:269-276`(`None`을 넘김, Task 6에서 잇는다), `tests/support/message_network.rs:394-399`, 그 밖의 `accept_invite(` 호출(`rg -n "accept_invite\(" core app` 결과 전부)
- Test: `account/intro.rs` `mod tests`, `account/storage/schema.rs` `mod account_tests`, `account/contacts.rs` 시험, `core/chat_core/tests/account_invite.rs`

**Interfaces:**
- Consumes: Task 1 `IntroResult`.
- Produces: §3 상태(Task 5 부분 제외)·초대 전부, `commit_local`, `AccountHandle::accept_invite(input, alias, my_name)`, `ContactView.introducing`, `intro_test_issued`.

- [ ] **Step 1: 실패하는 단위 시험을 쓴다.**

```rust
// account/intro.rs
fn inv(n: u8, expires_at: u64) -> IssuedInvite { IssuedInvite { nonce: [n; 16], issued_at: 0, expires_at } }
#[test] fn issue_prunes_expired_then_evicts_oldest_at_32() {
    let mut l = IssuedInvites::default();
    l.issue(inv(0, 100), 0);
    l.issue(inv(1, 1000), 400);   // 100+300 <= 400: [0;16] 지워짐
    assert_eq!((l.len(), l.check(&[0; 16], 400).map(|i| i.nonce)), (1, Err(IntroResult::Unknown)));
    for n in 2..=32u8 { l.issue(inv(n, 2000 + u64::from(n)), 400); }
    assert_eq!(l.len(), 32);
    l.issue(inv(99, 5000), 400);
    assert_eq!((l.len(), l.check(&[1; 16], 400).map(|i| i.nonce)), (32, Err(IntroResult::Unknown)));   // 가장 먼저 만든 [1;16]이 빠짐
}
#[test] fn check_accepts_until_expiry_plus_300_and_returns_the_entry() {
    let mut l = IssuedInvites::default();
    l.issue(IssuedInvite { nonce: [5; 16], issued_at: 7, expires_at: 1000 }, 0);
    assert_eq!(l.check(&[5; 16], 1299).map(|i| i.issued_at), Ok(7));
    assert_eq!(l.check(&[5; 16], 1300).map(|i| i.issued_at), Err(IntroResult::Expired));
    assert_eq!(l.check(&[6; 16], 10).map(|i| i.issued_at), Err(IntroResult::Unknown));
}
#[test] fn issued_list_codec_rejects_empty_duplicate_33_and_bad_times() { /* encode→decode가 순서까지 같음; 빈 배열·같은 nonce 둘·33개·issued_at >= expires_at 항목 bytes는 decode Err */ }
// account/storage/schema.rs
#[test] fn active_without_invites_is_11_fields_and_with_invites_12() { /* 빈 목록 encode의 배열 머리 0x8b, 하나 넣으면 0x8c, 둘 다 decode→encode 같은 바이트 */ }
#[test] fn active_12_fields_with_empty_invite_list_is_corrupt() { /* 12번째 칸에 빈 목록 bytes를 손으로 넣으면 decode Err */ }
// account/contacts.rs
#[test] fn contact_without_intro_is_6_fields_with_intro_7() { /* intro None 항목 머리 0x86, Some 0x87, 왕복 같은 바이트; 이름 65 B intro는 decode Err */ }
```

- [ ] **Step 2: 실패하는 통합 시험을 `tests/account_invite.rs`에 쓴다.** 지금 파일의 `open`, `setup`, `invite` 도우미를 쓴다.

```rust
#[tokio::test]
async fn issued_invite_and_pending_intro_survive_reopen() {
    // a: 초대 2개 만들기 → intro_test_issued == 2. 다른 계정 초대(invite(..))를 my_name Some("나")로 추가
    // → contacts()[0].introducing == true. 네트워크 Stop, drop, open(같은 dir) 뒤에도 issued == 2, introducing == true.
}
#[tokio::test]
async fn accept_existing_contact_refreshes_intro_keeps_alias() {
    // 같은 계정의 초대 x, y(다른 nonce). x를 "first"로 추가, confirm_safety, y를 "second"로 추가
    // → alias "first", verified true, introducing true, 연락처 1개. 계정 payload가 x 추가 직후와 다르다(nonce 바뀜).
}
#[tokio::test]
async fn my_name_is_checked_like_alias() {
    // my_name "x"*65, "a\nb"는 Err이고 계정 payload가 바뀌지 않는다. Some("")는 성공한다.
    // 빈 이름이 None으로 저장되는 것은 Task 4 intro_alone_adds_contact_before_any_text가 B1 쪽 alias ""로 확인한다.
}
```

- [ ] **Step 3: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- account::intro` 그다음 `cargo test --locked -p chat_core --features test-hooks --test account_invite -j 2`. Expected: 컴파일 실패.
- [ ] **Step 4: 구현한다.**
  - §3 상태와 초대. `create`는 지금처럼 nonce를 만들고 `(문자열, IssuedInvite { nonce, issued_at: now, expires_at })`를 돌려준다. `issued_at`은 초대 문자열에 쓰는 값과 같다.
  - `create_invite`는 async가 된다. `ready()` 뒤 `create`, 그다음 `commit_local(request, |l| l.invites.issue(invite, now))`, 성공해야 문자열을 돌려준다. `Command::CreateInvite` 처리(1342줄)를 await로 바꾼다.
  - `commit_contacts`의 몸통을 `commit_local`로 옮기고 `commit_contacts(contacts, request)`는 `commit_local(request, |l| l.contacts = contacts)`가 된다.
  - `accept_invite`: `parse_with_nonce`, `validate_name(&alias)`, `my_name`을 `validate_name`하고 빈 문자열은 `None`. `PendingIntro { to: preview.issuing_cert.installation_id, nonce, expires_at: preview.expires_at, name }`. 새 연락처면 `intro: Some(..)`로 추가. 이미 연락처면 그 연락처의 `intro`만 바꿔 커밋하고 지금처럼 그 연락처의 view를 돌려준다.
  - `contact_view`가 `introducing: c.intro.is_some()`을 채운다.
  - `copy_for_update`가 `invites`를 복사한다. `Contact`의 `Zeroize`가 `intro`도 지운다.
  - 호출자: `AccountHandle::accept_invite`에 `my_name`, 퍼펫 `AcceptInvite`에 `#[serde(default)] my_name: Option<String>`, FFI는 `None`, 시험 도우미와 다른 호출은 `None`.
- [ ] **Step 5: 통과를 확인한다.** Step 3의 두 명령, 그다음 `--test account_storage -j 2`, `--test account_sql_migration -j 2`(fixture가 그대로 열리는지), 로컬 lint 관문, `cargo clippy --locked -p chat_ffi -j 2 -- -D warnings`. Expected: 모두 PASS.
- [ ] **Step 6: 커밋한다.** 바꾼 파일을 하나씩 `git add`하고 `git commit -m "feat(account): persist issued invites and pending contact intros"`.

### Task 3: 초대한 쪽 — 소개 받기, `add_contact`, 이벤트

**Files:**
- Create: `core/chat_core/src/account/manager/intro.rs`, `core/chat_core/tests/contact_intro.rs`
- Modify: `account/manager.rs` (모듈 선언, `add_contact`, `accept_invite`가 `add_contact`를 씀, 시험 hook), `account/manager/mls.rs` (`receive_mls` 2291–2333에 `ContactIntro` 분기, `mls_request` 2341–에 `ContactIntro => Busy`, `own_welcome_peer` 1063–1074가 `add_contact`를 씀), `core/chat_core/src/event.rs:32-45`, `core/chat_core/tests/queue_receive.rs`
- Test: `tests/contact_intro.rs`, `tests/queue_receive.rs`

**Interfaces:**
- Consumes: Task 1 wire, Task 2 `IssuedInvites::check`, `commit_local`, `release_message_peer(PeerId)`(`messages.rs:622`), `retry_group_now(ConversationId)`(`mls.rs:1164`), `conversation_id(PeerId, PeerId)`.
- Produces: `receive_intro`, `add_contact`, `CoreEvent::ContactIntroduced`, `intro_test_send`.

- [ ] **Step 1: 실패하는 통합 시험을 쓴다.** `tests/contact_intro.rs`는 `#![cfg(all(feature = "test-hooks", debug_assertions))]`, `include!("support/mls_network.rs")`. 이벤트는 각 `Fixture`의 bus 구독으로 센다(`support/message_network.rs`에 `introduced(&self) -> Vec<(PeerId, String)>` 도우미를 더한다. 없으면 `EventBus::subscribe`로 같은 일을 하는 sink). 모든 시험은 A1·B1 기록, `link`, `a1.account.connect_account(b1.peer)` 뒤 시작한다.

```rust
#[tokio::test] async fn intro_adds_contact_once_and_emits_one_event() {
    // B1 초대, A1이 intro_test_send(invite, Some("에이")) → Introduced(Added)
    // B1 contacts에 A가 alias "에이", verified false. B1 이벤트 [(A, "에이")] 하나.
    // 같은 초대로 다시 → Introduced(Known), 이벤트는 여전히 하나, alias 그대로.
}
#[tokio::test] async fn expired_and_unknown_nonces_add_nothing() {
    // B1 초대 만든 뒤 B1 시계를 expires_at+300으로 → Introduced(Expired)
    // B1이 초대 x를 만든 뒤 32개를 더 만들어 x를 밀어냄 → x로 보낸 소개는 Introduced(Unknown)
    // 두 경우 모두 B1 contacts 0개, 이벤트 0개.
}
#[tokio::test] async fn intro_after_inviter_restart_is_added() { /* B1 초대 → B1 재시작(지금 harness의 재시작 방식) → link, connect → Added */ }
#[tokio::test] async fn one_invite_used_by_two_accounts_adds_both() { /* A1, C1이 B1의 같은 초대 → 둘 다 Added, B1 이벤트 둘, contacts 둘 */ }
#[tokio::test] async fn known_intro_releases_my_blocked_texts() {
    // 1. A1이 B1 초대를 추가한다. Task 3에는 보내는 tick이 없으므로 소개는 나가지 않는다.
    // 2. A1이 B에게 보낸다. B1은 A를 모르므로 settle! 뒤 Blocked(ContactRequired).
    // 3. B1이 A1의 초대를 추가해 A를 가진다.
    // 4. B1이 intro_test_send(A1의 초대, None) → A1은 B를 이미 가지므로 Introduced(Known).
    // 5. A1의 텍스트가 retry 호출 없이 settle! 뒤 Delivered. A1 이벤트 0개.
}
```

`intro_test_send`는 지금 `mls_test_exchange`(`mls.rs:557`)와 같은 길로 보낸다. 초대에서 nonce를 꺼내는 일만 더한다.

`tests/queue_receive.rs`에 더한다.

```rust
#[tokio::test] async fn intro_from_queue_entry_adds_no_contact() {
    // 그 파일의 FakeQueueServer SEND 도우미로 B1 큐에 ContactIntro frame(유효한 nonce)을 봉인해 넣고 가져오기
    // → B1 contacts 0개, ContactIntroduced 이벤트 0개.
}
```

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --test contact_intro -j 2`. Expected: 컴파일 실패(`intro_test_send` 없음).
- [ ] **Step 3: 구현한다.**
  - `add_contact(contact, request)`: 1,000개면 `StorageFull` 오류, `commit_local`로 peer 순 정렬을 지켜 넣고, 그 뒤 `release_message_peer(peer)`(오류는 무시. 기록이 없으면 다음 `install_grant`가 푼다)와 `retry_group_now(conversation_id(own, peer))`. `accept_invite`(새 연락처)와 `own_welcome_peer`(4.4a)가 이것을 쓴다. `own_welcome_peer`의 1,000개 검사는 지금처럼 `ContactRequired` 답을 낸다.
  - `receive_intro(from, nonce, name, request)`: spec 8절 1–3·5–8단계 그대로. 4단계(지운 계정)는 Task 5가 더한다. 5단계(`Known`)에서도 `release_message_peer`와 `retry_group_now`. 7단계 `Contact { alias: name.unwrap_or_default(), verified_digest: None, known_installation: Some(from.installation), new_device: false, intro: None }`. 커밋 실패는 `MlsReply::Busy`. 성공하면 `bus.publish(CoreEvent::ContactIntroduced { .. })`.
  - `receive_mls`의 디코딩 match에서 `Ok(MlsFrame::ContactIntro { nonce, name }) => self.receive_intro(from, nonce, name, request).await`를 `Ok(frame) => mls_request` 앞에 둔다. `mls_request`의 match에 `MlsFrame::ContactIntro { .. } => MlsReply::Busy`.
  - `intro_test_send`: 초대를 `parse_with_nonce`로 읽고 `mls_test_exchange`와 같은 길로 발급 installation에 `MlsFrame::ContactIntro`를 보낸다.
  - `CoreEvent::ContactIntroduced`를 더하고, 그 enum을 빠짐없이 match하는 곳(`app/rust/src/convert.rs`, `tests/puppet.rs`, `tests/support/mailbox_network.rs` 등 컴파일러가 알려 주는 곳)에 분기를 더한다. `convert.rs`는 Task 6까지 무시 분기로 둔다.
- [ ] **Step 4: 통과를 확인한다.** Step 2 명령, `--test queue_receive -j 2`, `--test mls_group -j 2`(4.4a 시험이 `add_contact`로 그대로 통과), 로컬 lint 관문. Expected: PASS.
- [ ] **Step 5: 커밋한다.** `git commit -m "feat(account): add contacts from invite intros and release their holds"`.

### Task 4: 초대받은 쪽 — 보내기, 끝내기, 기다림

**Files:**
- Modify: `account/manager/intro.rs`, `account/manager/mls.rs` (`Task` 232–261에 `Intro { peer }`, `mls_event` 2123–, `collected` 1331–1345, `idle` 1173–1179 옆 `idle_for`), `account/manager/messages.rs` (`poll_messages` 1894–1904에서 `poll_mls` 앞 `poll_intro`, Blocked 분기 1392–1409), `account/manager.rs` (`install_grant` 3142–3200에서 세션 설치 뒤 `intro_session_up`, 시험 hook)
- Modify (시험 고정): `tests/{message_auth,message_outbox,message_service,mls_group,mls_messages,mls_wire,puppet_message}.rs` 가운데 한쪽 추가 뒤 `ContactRequired`·`Blocked`를 기대하는 시험
- Test: `tests/contact_intro.rs`, `account/manager/intro.rs` `mod tests`

**Interfaces:**
- Consumes: Task 2 `Contact.intro`, `PendingIntro::ended`, `commit_local`. Task 3 `add_contact`. 지금 `launch(&Session, Vec<u8>, Task, Request)`, `start_dial(PeerId, InstallationId, Request) -> bool`, `start_lookup(PeerId, Request)`, `held_record(PeerId)`, `mls_session_for(InstallationId)`, `release_message_peer`, `retry_group_now`.
- Produces: §3 actor의 Task 4 함수들, `IntroRuntime`, `intro_test_hold`.

- [ ] **Step 1: 실패하는 단위 시험을 쓴다.**

```rust
#[test] fn intro_outcome_table() {
    use IntroOutcome::*;
    assert!(matches!(intro_outcome(&Ok(MlsReply::Introduced(IntroResult::Added))), Accepted));
    assert!(matches!(intro_outcome(&Ok(MlsReply::Introduced(IntroResult::Known))), Accepted));
    for r in [IntroResult::Expired, IntroResult::Unknown, IntroResult::Full] {
        assert!(matches!(intro_outcome(&Ok(MlsReply::Introduced(r))), Ended));
    }
    assert!(matches!(intro_outcome(&Ok(MlsReply::DecryptFailed { class: 5, epoch: 0 })), Ended));
    assert!(matches!(intro_outcome(&Ok(MlsReply::ContactRequired)), Ended));
    assert!(matches!(intro_outcome(&Err(ErrorCode::UnsupportedMessageVersion)), Ended));
    assert!(matches!(intro_outcome(&Err(ErrorCode::InvalidMessage)), Ended));
    assert!(matches!(intro_outcome(&Ok(MlsReply::Busy)), Retry));
    assert!(matches!(intro_outcome(&Err(ErrorCode::TransportFailed)), Retry));
    assert!(matches!(intro_outcome(&Err(ErrorCode::PeerNotConnected)), Silent));
    assert!(matches!(intro_outcome(&Err(ErrorCode::NetworkTimeout)), Silent));
}
```

- [ ] **Step 2: 실패하는 통합 시험을 `tests/contact_intro.rs`에 더한다.** 시험마다 "한 번도 `Blocked`가 아니었다"는 `settle!` 루프 안에서 매 라운드 상태가 `Blocked`가 아닌지 assert해 본다.

```rust
#[tokio::test] async fn one_way_add_delivers_without_retry() {
    // A1이 B1 초대를 my_name Some("에이")로 추가, 바로 보냄 → Delivered, 그동안 Blocked 없음, retry 호출 없음.
    // B1 contacts에 A "에이", B1 이벤트 하나. A1 contact view introducing == false.
}
#[tokio::test] async fn intro_alone_adds_contact_before_any_text() { /* my_name Some("")로 추가만 하고 보내지 않음 → settle로 B1 contacts에 A, alias "" */ }
#[tokio::test] async fn issuing_device_offline_waits_then_delivers() {
    // B 계정에 B1(발급), B2. B1을 끊고(route 없음) A1–B2만 link. A1이 B1 초대 추가 후 보냄.
    // 120 settle 라운드(시계 120초) 동안 상태는 Queued, Blocked 아님, introducing true.
    // B1을 link → Delivered. B1 이벤트 하나.
}
#[tokio::test] async fn expired_intro_falls_back_to_contact_block() {
    // A1 intro_test_hold(true), B1 초대 추가, A1 시계를 expires_at+300으로, hold false
    // → introducing false(보내지 않고 끝남), A1이 보낸 텍스트는 Blocked(ContactRequired), B1 contacts 0개.
}
#[tokio::test] async fn rescan_after_failed_intro_delivers_blocked_text() {
    // 위 상태에서 B1이 새 초대, A1이 추가(alias 그대로) → 소개 Added → 막힌 텍스트가 retry 없이 Delivered.
}
#[tokio::test] async fn silent_peer_ends_intro_after_three_tries() {
    // B1에 message_test_m4_peer_closing(true)(kind 17을 받으면 연결을 닫는 M4 앱), A1이 B1 초대 추가
    // → A1 mls_test_sent_frames()의 "contact_intro" 수가 3에서 멈추고 introducing false. 그 뒤 settle 60라운드 동안 늘지 않음.
}
#[tokio::test] async fn unlinked_issuing_device_ends_intro() {
    // B1이 초대를 만든 뒤 B의 기록을 B2만 담은 더 새 기록으로 publish(record(B, &[B2], 1)). A1이 그 초대를 추가
    // → 조회 뒤 introducing false, B1·B2 이벤트 0개, A1이 보낸 텍스트는 Blocked(ContactRequired).
}
#[tokio::test] async fn mutual_scans_converge_without_events() {
    // A1, B1이 서로의 초대를 거의 동시에 추가 → 둘 다 contacts 1개, 각자의 alias, 이벤트 0개, 서로 보낸 텍스트 Delivered.
}
#[tokio::test] async fn inviter_other_device_learns_contact_through_own_welcome() {
    // B1(발급), B2 둘 다 link. A1이 B1 초대 추가 후 보냄 → Delivered. settle로 B2 contacts에 A(alias ""), B2가 A의 다음 텍스트를 저장. 이벤트는 B1에만.
}
```

- [ ] **Step 3: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --test contact_intro -j 2`. Expected: 새 시험 FAIL(소개가 나가지 않음).
- [ ] **Step 4: 구현한다.**
  - `IntroRuntime { next_at: BTreeMap<PeerId, u64>, silent: BTreeMap<PeerId, u8>, sending: BTreeSet<PeerId>, looked_up: BTreeSet<PeerId> }`을 `messages` 런타임 옆에 둔다(시험 hook용 `held: bool`).
  - `poll_intro`: spec 9.2절 1–4단계. 끝낼 때는 `commit_local`로 그 연락처의 `intro = None`. 보낼 때 `launch(session, MlsFrame::ContactIntro { nonce, name }.encode(), Task::Intro { peer }, request)`. 시각은 `schedule_now()`, 만료 비교는 `clock.unix_seconds()`.
  - `mls_event`에서 `Task::Intro { peer }`의 `Answer::Reply(result)`를 `intro_answered`로 보낸다. `Accepted`: `intro = None`, `release_message_peer`, `retry_group_now`. `Ended`: `intro = None`, `retry_group_now`. `Retry`: `next_at = now + INTRO_RETRY_MS`. `Silent`: 수를 하나 늘리고 3이면 `Ended`처럼, 아니면 `Retry`처럼. 커밋이 실패하면 `next_at`만 당겨 다음 tick에 다시 보낸다. 그 peer가 더는 대기 소개를 가진 연락처가 아니면 `sending`에서만 빼고 아무것도 커밋하지 않는다.
  - `intro_pending(peer)`: 그 연락처의 `intro.is_some()`.
  - `collected`: `peer_refused && !peer_answered`이고 `intro_pending(peer)`이면 `idle_for(conversation, INTRO_WAIT_MS)` 하고 끝낸다. `idle(c)`는 `idle_for(c, RETRY_MS)`가 된다.
  - Blocked 분기: `AttemptOutcome::Blocked(BlockReason::ContactRequired)`이고 `intro_pending(peer)`이면 지금 `Transient` 분기와 같은 처리로 보낸다.
  - `install_grant`: 세션을 설치한 뒤 `intro_session_up(grant.peer, grant.installation)`이 그 연락처의 `to`와 같으면 `next_at`을 지운다.
- [ ] **Step 5: 기존 시험을 고정한다.** `rg -n "ContactRequired|Blocked" core/chat_core/tests/{message_auth,message_outbox,message_service,mls_group,mls_messages,mls_wire,puppet_message}.rs`로 찾은 시험 가운데 한쪽 추가 뒤 거절을 기대하는 것은 추가하는 쪽에서 `befriend` 전에 `intro_test_hold(true)`를 부른다. 보낸 frame 수를 세는 시험은 `contact_intro` 라벨을 뺀다. 각 파일의 바뀐 시험 이름을 보고에 적는다.
- [ ] **Step 6: 통과를 확인한다.** 로컬: `--lib -j 2 -- intro`, `--test contact_intro -j 2`, Step 5에서 바꾼 파일을 하나씩(`--test <name> -j 2`), 로컬 lint 관문. 그다음 브랜치 push, CI `rust` 전체 GREEN.
- [ ] **Step 7: 커밋한다.** `git commit -m "feat(account): send invite intros and wait for them before blocking"`.

### Task 5: 연락처 삭제 — 지우기, 다시 추가 막기, 보내지 못한 텍스트 취소

**Files:**
- Modify: `core/chat_core/src/account/intro.rs` (§3 Task 5 부분), `account/storage/schema.rs` (`LocalAccount.removed`, Active 13번째 칸 인코딩·디코딩, 불변식, `copy_for_update`), `LocalAccount`를 만드는 곳 전부(`manager.rs:1234`의 기기 연결 import 등, 컴파일러가 알려 주는 곳에 `removed: RemovedPeers::default()`)
- Modify: `account/manager.rs` (`Command::DeleteContact(PeerId, oneshot::Sender<Result<(), CoreError>>)`, 오류 답 목록 201줄 근처, 처리 1344줄 근처, `delete_contact`, `AccountHandle::delete_contact`, `add_contact`), `account/manager/intro.rs` (`receive_intro` 4단계, `intro_forget`), `account/manager/mls.rs` (`own_welcome_peer` 1035–1084)
- Modify: `core/chat_core/src/message/store.rs` (`MessageDbOp::CancelPeer`, `Cancel` 몸통 384–399를 `cancel_row`로, `pending`·`key` 분류 335줄 근처는 `ReleasePeer`와 같게)
- Create: `core/chat_core/tests/contact_delete.rs`
- Test: `account/intro.rs` `mod tests`, `account/storage/schema.rs` `mod account_tests`, `tests/contact_delete.rs`

**Interfaces:**
- Consumes: Task 2 `IssuedInvites::check -> Result<IssuedInvite, IntroResult>`, `commit_local`. Task 3 `add_contact`, `receive_intro`, `intro_test_send`, 이벤트 도우미 `introduced()`. Task 4 `IntroRuntime`, `intro_test_hold`. 지금 `message_db(MessageDbOp, Request)`, `conversation_id(PeerId, PeerId)`, `messages.mls.wanted`(대화 → peer), `mls_test_sent_frames_to(InstallationId)`, `storage_test_fixture().fault(CommitFault)`(`tests/account_lifecycle.rs:419`).
- Produces: `RemovedPeers`, `LocalAccount.removed`, `MessageDbOp::CancelPeer(PeerId, u64)`, `AccountHandle::delete_contact(&self, peer: PeerId) -> Result<(), CoreError>`, `intro_forget`.

- [ ] **Step 1: 실패하는 단위 시험을 쓴다.**

```rust
// account/intro.rs
fn p(n: u8) -> PeerId { PeerId([n; 32]) }
#[test] fn removed_record_moves_to_end_and_evicts_oldest_at_64() {
    let mut r = RemovedPeers::default();
    for n in 0..64u8 { r.record(p(n), 100 + u64::from(n)); }
    r.record(p(0), 500);                      // 다시 넣으면 맨 뒤로, 개수 그대로
    assert_eq!(r.len(), 64);
    r.record(p(99), 600);                     // 꽉 참: 이제 맨 앞인 p(1)이 빠짐
    assert!(!r.contains(p(1)) && r.contains(p(0)) && r.contains(p(99)));
    assert!(r.remove(p(99)) && !r.remove(p(99)));
}
#[test] fn removed_blocks_only_invites_issued_by_removal_time() {
    let mut r = RemovedPeers::default();
    r.record(p(1), 1000);
    assert!(r.blocks(p(1), 999) && r.blocks(p(1), 1000));
    assert!(!r.blocks(p(1), 1001));
    assert!(!r.blocks(p(2), 0));
}
#[test] fn removed_list_codec_rejects_empty_duplicate_and_65() { /* encode→decode가 순서까지 같음; 빈 배열, 같은 peer 둘, 65개 bytes는 decode Err */ }
// account/storage/schema.rs
#[test] fn active_13th_field_holds_removed_peers() {
    /* removed만 있음: 배열 머리 0x8d, 12번째 칸 null(0xf6). invites와 removed 둘 다: 0x8d, 12번째 칸 bytes.
       각각 decode→encode 같은 바이트. Task 2의 11칸·12칸 시험은 그대로 PASS. */
}
#[test] fn active_13_fields_corrupt_cases() {
    /* 손으로 만든 다음 상태는 모두 decode Err: 13번째 칸이 빈 목록, 12칸인데 12번째 칸이 null,
       지운 계정이 연락처에도 있음, 지운 계정이 내 계정. */
}
```

- [ ] **Step 2: 실패하는 통합 시험을 `tests/contact_delete.rs`에 쓴다.** `#![cfg(all(feature = "test-hooks", debug_assertions))]`, `include!("support/mls_network.rs")`. 모든 시험은 Task 3처럼 기록, `link`, `connect_account` 뒤 시작한다.

```rust
#[tokio::test] async fn delete_removes_contact_and_refuses_old_invite_after_reopen() {
    // B1 초대 x. A1 intro_test_send(x, Some("에이")) → Added, B1 이벤트 1개.
    // B1 delete_contact(A) → Ok, contacts 0개. 한 번 더 delete_contact(A) → Ok(아무것도 안 함).
    // B1 재시작(지금 harness 방식), link, connect. A1 intro_test_send(x, None) → Introduced(Unknown).
    // B1 contacts 0개, 이벤트는 여전히 1개.
}
#[tokio::test] async fn invite_made_after_delete_adds_again() {
    // x로 Added, B1이 A를 지움, B1 시계 1초 앞으로, B1 초대 y. A1 intro_test_send(y, None) → Added, B1 이벤트 2개, contacts [A].
    // 그 뒤 A1 intro_test_send(x, None) → Known(막기가 풀렸다).
}
#[tokio::test] async fn manual_readd_clears_guard_and_reuses_group() {
    // A1이 B1 초대 x를 추가하고 "1"을 보냄 → Delivered(그룹 생김). B1이 A를 지움.
    // A1이 "2"를 보냄 → settle! 뒤 B1의 그 대화 기록에 "2" 없음, A1의 "2"는 Blocked(ContactRequired).
    // n = b1 mls_test_sent_frames().len(). B1이 A1의 초대를 accept_invite(.., "에이", None).
    // settle! → A1의 "2"가 retry 호출 없이 Delivered(B1 소개가 A1에서 Known, 보류 풀기). B1이 "3"을 보냄 → Delivered.
    // b1 sent frames[n..]에 "join_request"·"key_package_request" 없음(남긴 그룹으로 이어짐).
    // A1 intro_test_send(x, None) → Known.
}
#[tokio::test] async fn delete_cancels_waiting_texts_keeps_history() {
    // befriend(A1, B1). A1 "hi" → B1 저장. B1 "d" → Delivered. A1 route를 끊음. B1 "w1", "w2" → Queued.
    // befriend(B1, C1), C1 route를 끊음, B1 "c" → Queued.
    // B1 delete_contact(A) → B1 messages(A 대화): "hi" 받은 행 그대로, "d" Delivered, "w1"·"w2" Cancelled.
    // B1 conversations()에 A 대화가 있음. "c"는 Queued 그대로.
    // A1 route 복구, settle! 30라운드 → A1 기록에 "w1"·"w2" 없음.
}
#[tokio::test] async fn own_welcome_does_not_readd_deleted_contact_until_manual_add() {
    // B 계정에 B1(발급), B2. 셋 다 link. A1이 B1 초대 x를 추가하되 보내지 않음 → settle! → B1 contacts [A].
    // B1이 A를 지움. B2가 A1의 초대를 accept_invite(.., "에이", None) → B2 contacts [A].
    // A1이 "1"을 보냄 → B2가 받아 Delivered. B1의 KeyPackage 거절로 첫 그룹은 A1·B2.
    // settle! 120라운드: B2의 sync_members가 B1을 Add하고 Welcome을 보내지만 B1 contacts는 0개, B1 기록에 A 대화 없음.
    // B1이 A1의 초대를 accept_invite(.., "에이", None) → settle!로 B2가 다시 보낸 Welcome을 B1이 받음.
    // A1이 "2"를 보냄 → B1 기록에 "2"가 저장됨.
}
#[tokio::test] async fn delete_drops_pending_intro() {
    // B1 intro_test_hold(true). B1이 A1의 초대를 accept_invite(.., "에이", Some("비")) → introducing true.
    // B1 delete_contact(A). intro_test_hold(false), settle! 30라운드.
    // B1 mls_test_sent_frames()에 "contact_intro" 0개, A1 contacts 0개.
}
#[tokio::test] async fn delete_before_any_group_sends_no_group_frames() {
    // befriend(A1, B1), A1 route를 끊음. B1 "w" → Queued(그룹 없음, wanted에 들어감). B1 delete_contact(A).
    // A1 route 복구, settle! 30라운드 → B1 mls_test_sent_frames_to(A1)에 "group_query", "key_package_request",
    // "welcome", "commit:"로 시작하는 라벨이 없음. A1 conversations()에 B 대화 없음.
}
#[tokio::test] async fn failed_delete_commit_retries_to_the_same_end() {
    // befriend(A1, B1), A1 route를 끊음, B1 "w" → Queued.
    // b1.account.storage_test_fixture().fault(CommitFault::BeforeCommit) 뒤 delete_contact(A) → Err.
    // B1 재시작 → contacts [A], "w"는 Cancelled. delete_contact(A) → Ok, contacts 0개. 재시작 뒤에도 0개.
}
```

- [ ] **Step 3: 실패를 확인한다.** Run: `cargo test --locked -p chat_core --features test-hooks --lib -j 2 -- account::intro` 그다음 `cargo test --locked -p chat_core --features test-hooks --test contact_delete -j 2`. Expected: 컴파일 실패(`delete_contact`, `RemovedPeers` 없음).
- [ ] **Step 4: 구현한다.**
  - §3 `RemovedPeers`와 `LocalAccount.removed`. 인코딩은 spec 7.4 그대로. 디코더는 지운 계정 목록과 연락처의 교집합, 내 계정이 든 목록을 손상(`wire::invalid()`)으로 본다. `copy_for_update`가 `removed`를 복사한다.
  - `add_contact`: 같은 `commit_local` closure에서 `l.removed.remove(peer)`.
  - `receive_intro` 4단계: `check`가 돌려준 `invite`로 `local.removed.blocks(from.peer, invite.issued_at)`이면 `MlsReply::Introduced(IntroResult::Unknown)`. 이벤트도 보류 풀기도 없다.
  - `own_welcome_peer`: 연락처 검사 뒤 추가 전에 `local.removed.contains(peer)`이면 `Ok(Err(MlsReply::ContactRequired))`. 아무것도 커밋하지 않는다.
  - `MessageDbOp::CancelPeer(peer, now)`: 한 트랜잭션에서 `conversation_id(identity.peer, peer)` 대화의 `outbox` 행 가운데 이 installation이 보낸 것을 모두 고르고 행마다 `cancel_row`. 지금 `Cancel`도 `cancel_row`를 쓴다. 고를 행이 없으면 아무것도 쓰지 않는다. 답 `MessageDbReply::Done`.
  - `delete_contact(peer)`: spec 13.2절 그대로. `ready()`. 연락처가 아니면 `Ok(())`. `message_db(CancelPeer(peer, wall_ms))`, 그다음 `commit_local(request, |l| { l.contacts.retain(|c| c.peer != peer); l.removed.record(peer, unix_seconds) })`, 그다음 `intro_forget(peer)`와 `messages.mls.wanted.remove(&conversation_id(own, peer)?)`. 취소가 실패하면 커밋하지 않고 그 오류를 돌려준다.
  - `intro_forget(peer)`: `IntroRuntime`의 네 집합에서 그 peer를 뺀다.
- [ ] **Step 5: 통과를 확인한다.** Step 3의 두 명령, 그다음 `--test contact_intro -j 2`, `--test mls_group -j 2`, `--test message_outbox -j 2`(`Cancel`이 `cancel_row`로 그대로 통과), `--test account_storage -j 2`, `--test account_sql_migration -j 2`, 로컬 lint 관문. 그다음 브랜치 push, CI `rust` 전체 GREEN.
- [ ] **Step 6: 커밋한다.** 바꾼 파일을 하나씩 `git add`하고 `git commit -m "feat(account): delete contacts and keep them from coming back"`.

### Task 6: FFI와 Flutter — 내 이름, 소개 중, 알림, 문구, 연락처 삭제

**Files:**
- Modify: `app/rust/src/api/account.rs` (`accept_invite`에 `my_name`, `ContactView`에 `introducing`, `delete_contact(peer: Vec<u8>) -> Result<(), CoreError>`), `app/rust/src/api/chat.rs` (`ChatEvent::ContactIntroduced { peer: Vec<u8>, conversation: Vec<u8>, alias: String }`), `app/rust/src/convert.rs`, `app/rust/src/native.rs` (`Forwarder::send`, `intro_item`), 생성물(`bash tools/gen_bindings.sh`: Dart `frb_generated`, Kotlin `uniffi/chat_ffi/chat_ffi.kt`)
- Modify: `app/lib/account/account_client.dart:17-26, 68-76`, `app/lib/account/account_model.dart:216-225`, `app/lib/account/account_routes.dart:308-321`(`_add`)과 연락처 상세(387–437), `app/lib/account/screens/contact_preview_screen.dart`, `app/lib/mailbox/notifier.dart`, `app/lib/network/network_model.dart:80-86`, `app/lib/message/screens/message_presentation.dart:40`, `app/lib/message/screens/conversation_screen.dart` (입력란 410–460, 행 버튼 285–318)
- Test: `app/rust/src/native.rs` `mod tests`, `app/test/{account_onboarding_test,notifier_test,conversation_screen_test,contact_safety_test}.dart`

**Interfaces:**
- Consumes: Task 2 `accept_invite(.., my_name)`, `ContactView.introducing`. Task 3 `CoreEvent::ContactIntroduced`. Task 5 `AccountHandle::delete_contact(PeerId)`.
- Produces: Dart `acceptInvite(String input, String alias, String? myName)`, `deleteContact(List<int> peer)`(client는 `Future<void>`, model은 `Future<bool>`로 `_command`), `ChatEvent_ContactIntroduced`, `ContactView.introducing`.

- [ ] **Step 1: 실패하는 시험을 쓴다.**

```rust
// native.rs
#[test] fn contact_introduced_maps_to_one_alerting_item() {
    let conv = ConversationId([1, 2, 3, 4, /* 나머지 0 */ ..]);
    let item = intro_item(&conv, "에이");
    assert_eq!((item.id, item.title.as_str()), (notification_id(&conv.0), "새 연락처"));
    assert_eq!(item.body, "\u{2068}에이\u{2069}님이 내 초대로 연락처에 추가됐어요");
    assert!(!item.update && !item.silent && !item.cancel);
    assert_eq!(intro_item(&conv, "").body, "내 초대로 새 연락처가 추가됐어요");
}
```

```dart
// notifier_test.dart
test('contact introduced posts one notification and a tap opens that peer', ...);
// title '새 연락처', body '⁨에이⁩님이 내 초대로 연락처에 추가됐어요', 빈 alias면 '내 초대로 새 연락처가 추가됐어요'. open(id) → onOpen(peer).
// account_onboarding_test.dart
testWidgets('preview sends my name and checks 64 bytes', ...);
// 입력란 '상대에게 보일 내 이름', 도움말 '비워 두면 이름 없이 추가돼요.'; 65 B면 오류 '이름은 UTF-8 64바이트까지 입력할 수 있어요.'이고 acceptInvite를 부르지 않음; 비우면 myName null.
// contact_safety_test.dart (연락처 상세)
testWidgets('introducing contact shows the intro line', ...);   // introducing true면 '상대에게 연락처 추가를 알리는 중이에요.' 보임, false면 없음
testWidgets('delete contact asks first and returns to the list', ...);
// '연락처 삭제' 탭 → 제목 '이 연락처를 삭제할까요?'와 Global Constraints의 본문. '유지' → deleteContact 0번, 상세 그대로.
// 다시 탭 → 창의 '연락처 삭제' → deleteContact(peer) 1번, 연락처 목록('연락처' 제목)이 보임.
// conversation_screen_test.dart
testWidgets('contact required block shows the new copy', ...);  // '상대가 아직 나를 연락처에 추가하지 않았어요. 상대에게 새 초대를 받아 다시 추가해 주세요.'
testWidgets('conversation with a deleted contact keeps history without a composer', ...);
// snapshot contacts에 그 peer가 없음 → 받은 행과 보낸 행이 보이고, AppBar 제목 '상대 ‹앞 4바이트 hex›',
// '메시지 입력'·'보내기' 없음, '연락처에서 삭제한 상대예요. 다시 연락처에 추가하면 메시지를 보낼 수 있어요.' 보임,
// Cancelled 행에 '새 메시지로 보내기' 없음, Blocked 행에 '다시 시도' 없음.
```

- [ ] **Step 2: 실패를 확인한다.** Run: `cargo test --locked -p chat_ffi -j 2 -- native`. 그다음 `app`에서 `flutter test test/notifier_test.dart`(파일마다 하나씩). Expected: FAIL.
- [ ] **Step 3: 구현한다.**
  - FFI 네 가지(`my_name`, `introducing`, `ContactIntroduced`, `delete_contact`)와 `convert.rs` 변환. `delete_contact`는 지금 `confirm_safety`처럼 `id(peer)?`로 `PeerId`를 만든다. `native.rs`: `fn intro_item(conversation: &ConversationId, alias: &str) -> NativeNotifyItem`, `Forwarder::send`가 `CoreEvent::ContactIntroduced`를 그 항목 하나로 보낸다. 지금 열린 대화를 빼는 규칙은 적용하지 않는다.
  - `bash tools/gen_bindings.sh`로 생성물을 다시 만든다.
  - 미리 보기 화면: `onAdd`가 `Future<void> Function(String alias, String? myName)`이 된다. 새 `TextField`(`textDirection: TextDirection.ltr`, 이름표와 도움말은 Global Constraints 문구). 검사는 지금 `utf8.encode(..).length > 64`와 같다.
  - Windows `Notifier`: `ChatEvent_ContactIntroduced`를 받으면 `_shown[id] = peer` 하고 `platform.notify(id: notificationId(conversation), title: '새 연락처', body: ..., update: false)`. Android에서는 지금처럼 `Notifier`를 만들지 않으므로 Dart는 띄우지 않는다.
  - 연락처 상세에 `introducing` 줄, `blockLabel`의 `contactRequired` 문구, `network_model.dart`의 빠짐없는 switch에 `ChatEvent_ContactIntroduced()`.
  - 연락처 상세 끝에 `연락처 삭제` TextButton. 확인 창은 `devices_screen.dart:104-128`의 `showDialog<bool>`·`AlertDialog` 형식 그대로, 문구는 Global Constraints. 확인하면 `model.deleteContact(peer)`, 성공하면 `_go(_Page.home)`.
  - 대화 화면: `model.account.snapshot?.contacts`에 그 peer가 없으면 입력란·`보내기`·Ctrl+Enter 단축키 대신 안내 한 줄을 두고, 행의 `다시 시도`와 `새 메시지로 보내기`를 숨긴다. `전송 취소` 버튼은 그대로 둔다.
- [ ] **Step 4: 통과를 확인한다.** Step 2 명령, 바꾼 Dart 시험 파일을 하나씩 `flutter test`, `flutter analyze`, `cargo clippy --locked -p chat_ffi -j 2 -- -D warnings`. CI `windows`·`android` 작업은 브랜치 push로 본다(창이 뜨는 시험은 로컬에서 돌리지 않는다).
- [ ] **Step 5: 커밋한다.** 생성물 포함 경로를 하나씩 `git add`하고 `app/windows/flutter/generated_plugin_*`는 넣지 않는다. `git commit -m "feat(app): ask for my name, notify the inviter, and delete contacts"`.

### Task 7: ④ `m4`와 결과 문서

**Files:**
- Modify: `core/chat_core/src/puppet/account.rs` (Task 2의 `my_name` 확인), `tools/e2e/lib/src/protocol.dart:125-136`(이벤트 종류 목록에 `contact_introduced`), `tools/e2e/lib/src/message_scenario.dart:117-129, 183-210`, `tools/e2e/test/message_scenario_test.dart:148`
- Create: `docs/superpowers/results/2026-11-xx-invite-consent.md`
- Test: `tools/e2e/test/message_scenario_test.dart`, `tools/e2e/test/scenario_test.dart`(프로토콜 이벤트 종류)

**Interfaces:**
- Consumes: 퍼펫 `account_local_accept_invite { input, alias, my_name }`, 이벤트 `contact_introduced { peer, conversation, alias }`, 퍼펫 `account_local_contacts`.
- Produces: 증거 키 `contact_intro_then_delivered { key, receiver_rows, introduced_events }`.

- [ ] **Step 1: 실패하는 시험을 쓴다.** `message_scenario_test.dart`의 단계 목록 기대값에서 `contact_block_then_explicit_retry`를 `contact_intro_then_delivered`로 바꾼다. 프로토콜 시험에 `contact_introduced` 이벤트가 받아들여지는 경우를 더한다.
- [ ] **Step 2: 실패를 확인한다.** Run: `tools/e2e`에서 `dart test test/message_scenario_test.dart`. Expected: FAIL.
- [ ] **Step 3: 시나리오를 바꾼다.** `contact(owner, recipient)`가 `my_name: 'private fixture'`를 넘긴다. 183–210줄을 spec 15절대로: `contact(b, a)`, `routes()`, `connect_account`, 보냄, `Delivered`까지 기다리며 관찰한 상태에 `Blocked`가 있으면 `require` 실패(`contact_never_blocked`), `b.expectEvent(kind == 'contact_introduced')` 한 번, `account_local_contacts`(b)에 a의 peer가 alias `private fixture`로 있음, 수신 행 하나. `message_local_retry_send` 호출을 지운다. 232–233줄의 양방향 `contact`는 그대로 둔다. 연락처 삭제는 ④에 넣지 않는다(spec 15절).
- [ ] **Step 4: 통과를 확인한다.** `dart test test/message_scenario_test.dart`, `dart test test/scenario_test.dart`. 그다음 브랜치 push 뒤 Network E2E를 `m4`로 두 번 dispatch. Expected: 두 번 연속 GREEN(같은 제품 커밋).
- [ ] **Step 5: 결과 문서를 쓴다.** 자동 시험 표(Task 1–6의 시험 이름과 CI run), ④ `m4` 두 run의 증거, spec 13.6·14절 한계, spec 17절 결정 기록의 반영 위치, 기기 확인 체크리스트(spec 15절, 남음), 아래 6절 "증명되지 않은 것"의 결과.
- [ ] **Step 6: 커밋한다.** `git commit -m "test(e2e): one-way invite add delivers without retry"`.

## 5. Spec coverage

| spec 절 | Task |
|---|---|
| 1 의도, 2 목표 1 | 4, 7 |
| 2 목표 2, 4 초대한 사람 알림 | 3(이벤트), 6(알림) |
| 2 목표 3, 10 보류 풀기 | 3(`add_contact`, `Known`), 4(`Accepted`) |
| 2 목표 4, 12 양쪽 스캔 | 4 `mutual_scans_converge_without_events` |
| 2 목표 5, 13 연락처 삭제 | 5(코어), 6(화면) |
| 2 실패 조건 | Global Constraints, 3(만료·모름·큐), 4(기다림, 끝 조건), 5(다시 생기지 않음, 취소) |
| 3 사용자 결정 | 3, 4, 5, Execution |
| 4 화면과 문구 | 6 |
| 5 흐름, 9 초대받은 기기 | 4 |
| 6 프레임 | 1 |
| 7.1·7.2 발급 목록, 대기 소개 | 2 |
| 7.3·7.4 지운 계정 목록, 인코딩 | 2(12칸), 5(13칸) |
| 8 초대한 기기 | 3(1–3·5–8단계), 5(4단계) |
| 11 다른 기기 | 4 `inviter_other_device_learns_contact_through_own_welcome`, 5 `own_welcome_does_not_readd_deleted_contact_until_manual_add` |
| 12 다른 경로 | 3 `intro_from_queue_entry_adds_no_contact`, 4 `silent_peer_ends_intro_after_three_tries` |
| 13.5 지운 뒤에 오는 것 | 5 `manual_readd_clears_guard_and_reuses_group`(직접 텍스트 거절). 나머지 줄은 지금 코드 동작이고 이번에 바꾸지 않는다 |
| 15 시험 | 각 Task, 7(④) |
| 17 결정 기록 | Global Constraints, Execution, 7 결과 문서 |

## 6. 증명되지 않은 것 (계획 시점)

- 11절의 4.4a 경로가 실제로 P2를 합류시키는지는 코드를 읽고 판단했다. Task 4 `inviter_other_device_learns_contact_through_own_welcome`이 처음 증명한다. 실패하면 spec 11절을 고치고 사용자에게 알린다. Task 5 `own_welcome_does_not_readd_deleted_contact_until_manual_add`도 같은 경로에 기댄다.
- 소개 frame이 기존 시험의 frame 수 기대를 몇 개 깨는지 모른다. Task 4 Step 5가 찾는다.
- `tests/queue_receive.rs`의 도우미로 임의 kind 17 frame을 큐 항목에 넣을 수 있는지 확인하지 않았다. 안 되면 Task 3은 같은 검사를 메일박스 기록 경로(`tests/mailbox_sync.rs`)로 하고 그렇게 적는다.
- 지운 동안 그룹 epoch이 바뀐 뒤 다시 추가하면 M5 4.6절 재가입으로 따라잡는다는 것(spec 13.4)은 코드 읽기로만 판단했다. Task 5 시험은 그룹이 바뀌지 않은 경우만 본다. 바뀐 경우가 깨지면 결과 문서에 적고 사용자에게 알린다.
- `storage_test_fixture().fault(..)`가 다음 계정 커밋에 걸리는지, 메시지 연산에도 걸리는지 확인하지 않았다. 메시지 연산(`CancelPeer`)에 먼저 걸리면 Task 5 `failed_delete_commit_retries_to_the_same_end`는 `fault_after_commits`로 계정 커밋을 고른다.
