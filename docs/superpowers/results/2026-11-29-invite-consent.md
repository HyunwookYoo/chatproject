# 초대 동의(invite-consent) 결과

검증일: 2026-11-28–29 KST. 기준 소스는 브랜치 `HyunwookYoo/invite-consent`의 마지막 제품 커밋 `10b7324`다(Task 1–7과 마지막 리뷰의 수정 웨이브, 아래 "마지막 리뷰의 수정 웨이브"). 그 웨이브 전의 마지막 제품 커밋은 `706e6f2`였고, 그 core·app 코드는 `772d3fe`(Task 6 끝)와 같다(측정, `git diff --stat 772d3fe..706e6f2`). 설계는 `docs/superpowers/specs/2026-11-28-invite-consent-design.md`, 계획은 `docs/superpowers/plans/2026-11-28-invite-consent.md`다. 로컬 명령은 네이티브 Windows 11에서 Rust 1.92.0(`-j 2`, 한 번에 한 시험 파일), Flutter 3.44.6·Dart로 실행했다. **창을 띄우는 것(앱 실행, 에뮬레이터, e2e 시나리오)은 로컬에서 돌리지 않았다.** 그런 시험과 `chat_core` 전체 시험·`--all-targets` clippy는 GitHub CI에서만 돈다. 상세 보고는 `.superpowers/sdd/2026-11-28-invite-consent/`의 `task-1-report.md`–`task-7-report.md`에, 판정은 같은 폴더의 `progress.md`에 있다.

수 표기: **측정**은 보고서나 로그에 실행 결과가 있는 수, **추론**은 측정한 수나 코드의 상수에서 계산하거나 읽은 수다.

## 요약

| 항목 | 결과 |
| --- | --- |
| 목표 | 한 번 스캔으로 대화가 시작된다. 내 초대를 가진 계정은 내가 허락한 계정이다. 초대받은 기기가 초대한 기기에 소개(kind 17 요청 `ContactIntro`)를 보내고, 초대한 기기는 그 계정을 연락처에 더하고 알린다 |
| wire·저장 상태 (Task 1, 2) | op 6 `ContactIntro`, op 15 `Introduced`(결과 0–4). Active 11·12·13칸, 연락처 6·7칸. 발급 목록 32개, 대기 소개. 지금 fixture가 그대로 열린다 |
| 초대한 기기 (Task 3) | `receive_intro`: `Added`와 이벤트 한 번, `Known`, `Expired`, `Unknown`, `Full`. 직접 경로만. 큐로 온 소개는 연락처를 만들지 않는다 |
| 초대받은 기기 (Task 4, 수정 웨이브) | `poll_intro`: 30 s에 한 번 접속·조회·전송, 무응답 3번이면 끝, 만료 뒤 끝. 첫 텍스트는 소개를 30 s까지 기다린 뒤 그룹을 만든다. 소개 자신의 조회가 초대한 기기를 찾으면 다음 시도를 3 s 뒤로 당긴다. 그때 세션이 있으면 그 세션으로 보내고, 없으면 접속한다(그 기기로 가는 다른 접속이 진행 중이면 하지 않음). 소개는 초대한 계정과의 세션으로만 간다 |
| 연락처 삭제 (Task 5) | `delete_contact`: 보내지 못한 텍스트 전송 취소, 계정 커밋 하나, 지운 계정 목록 64개. 지운 계정의 옛 초대 소개는 `Unknown`, 내 다른 기기의 Welcome도 되살리지 않는다 |
| 앱 (Task 6) | `상대에게 보일 내 이름` 입력란, 소개 중 안내 줄, 초대한 사람 알림 `새 연락처`, `연락처 삭제`와 확인 창, 지운 상대 대화의 안내 줄 |
| CI | 마지막 제품 커밋 `10b7324`의 CI 46240735922 모두 GREEN(측정)(아래 "CI" 표). 이 문서를 넣는 문서만의 커밋의 CI는 `final-fix-report.md`에 있다. 그 전 `706e6f2`의 46226171400은 `android` 통합 시험 하나를 다시 돌려 모두 GREEN(측정) |
| ④ `m4` | 한쪽만 초대를 추가해도 `Blocked` 없이(E2E는 약 100 ms마다 본 상태에서 `Blocked`가 없음, 코어 시험은 매 round 검사), `다시 시도` 없이 `Delivered`. 마지막 제품 커밋 `10b7324`의 Network E2E 46240736124와 46243252331에서 두 번 연속 GREEN(`contact_delivered` 805 ms, 772 ms). 그 전 `706e6f2`의 46226177487·46229135936도 GREEN(측정) |
| 기기 확인(spec 15) | 남음(아래 체크리스트) |

## 자동 시험

수는 각 Task 보고서의 로컬 실행이다. 모든 Rust 시험은 CI `rust`에서도 돈다.

| Task·영역 | 시험 | 결과와 CI run |
| --- | --- | --- |
| 1 wire | `mls/wire.rs` `contact_intro_round_trips_and_is_bounded`(nonce 15·17 B, 이름 65 B, 제어 문자, U+2028, 칸 수 3·5 거절), `introduced_codes_round_trip_and_5_is_rejected`, `ops_6_and_15_are_not_read_as_the_other_side`. 모르는 op 6에 대한 지금 디코더 답이 `DecryptFailed(CLASS_OTHER)`인 호환 시험. `--test mls_wire` 5개 통과 | 로컬 통과. 커밋 `a13099f` |
| 2 상태 | `account/intro.rs` `issue_prunes_expired_then_evicts_oldest_at_32`, `check_accepts_until_expiry_plus_300_and_returns_the_entry`, `issued_list_codec_rejects_empty_duplicate_33_and_bad_times`, `pending_intro_ends_at_expiry_plus_300`. `schema.rs` `active_without_invites_is_11_fields_and_with_invites_12`, `active_12_fields_with_empty_invite_list_is_corrupt`. `contacts.rs` `contact_without_intro_is_6_fields_with_intro_7`. `tests/account_invite.rs` `issued_invite_and_pending_intro_survive_reopen`, `accept_existing_contact_refreshes_intro_keeps_alias`, `my_name_is_checked_like_alias`. `account_sql_migration` 29개(지금 fixture가 그대로 열림) | 로컬 통과. 커밋 `fbbe5e8` |
| 3 초대한 기기 | `tests/contact_intro.rs` `intro_adds_contact_once_and_emits_one_event`, `expired_and_unknown_nonces_add_nothing`, `intro_after_inviter_restart_is_added`, `one_invite_used_by_two_accounts_adds_both`, `known_intro_releases_my_blocked_texts`. `tests/queue_receive.rs` `intro_from_queue_entry_adds_no_contact` | 로컬 통과. 커밋 `f551868`, `d1096aa` |
| 4 초대받은 기기 | lib `intro_outcome_table`, `intro_from_my_own_account_is_unknown`, `intro_at_the_contact_limit_is_full_and_adds_nothing`, `add_contact_refuses_a_second_entry_for_one_account`. `contact_intro` 9개 더: `one_way_add_delivers_without_retry`, `intro_alone_adds_contact_before_any_text`, `issuing_device_offline_waits_then_delivers`, `expired_intro_falls_back_to_contact_block`, `rescan_after_failed_intro_delivers_blocked_text`, `silent_peer_ends_intro_after_three_tries`, `unlinked_issuing_device_ends_intro`, `mutual_scans_converge_without_events`, `inviter_other_device_learns_contact_through_own_welcome`. "`Blocked`가 아님"은 매 round 검사한다. `contact_intro` 14개, 부하에서 32/32(측정) | CI 46162734845(`db2b7f2`), 수정 뒤 46167568624(`ebefca4`) GREEN |
| 5 삭제 | `account/intro.rs` `removed_record_moves_to_end_and_evicts_oldest_at_64`, `removed_blocks_only_invites_issued_by_removal_time`, `removed_list_codec_rejects_empty_duplicate_and_65`. `schema.rs` `active_13th_field_holds_removed_peers`, `active_13_fields_corrupt_cases`. `intro_tests.rs` `replaced_intro_ignores_the_old_answer_and_silent_count`. `tests/contact_delete.rs` 8개: `delete_removes_contact_and_refuses_old_invite_after_reopen`, `invite_made_after_delete_adds_again`, `manual_readd_clears_guard_and_reuses_group`, `delete_cancels_waiting_texts_keeps_history`, `own_welcome_does_not_readd_deleted_contact_until_manual_add`, `delete_drops_pending_intro`, `delete_before_any_group_sends_no_group_frames`, `failed_delete_commit_retries_to_the_same_end` | CI 46172483072(`a4c1f72`) GREEN |
| 6 앱 | `native.rs` `contact_introduced_maps_to_one_alerting_item`, `forwarder_posts_an_introduction_even_for_the_open_conversation`. `convert.rs` `contact_introduced_and_introducing_cross_the_bridge`. `notifier_test.dart` `contact introduced posts one notification and a tap opens that peer`. `account_onboarding_test.dart` `preview sends my name and checks 64 bytes`. `contact_safety_test.dart` `introducing contact shows the intro line`, `delete contact asks first and returns to the list`. `conversation_screen_test.dart` 새 보류 문구, `conversation with a deleted contact keeps history without a composer`, `a delete cancels queued rows through one conversation-wide change`. 통합 `message_test.dart`의 입력 probe는 `contact_test_add` hook으로 연락처를 만든 뒤 진짜 입력란에 친다 | CI 46181065421(`d80d2f5`), 수정 뒤 46222007474(`772d3fe`) 모두 GREEN |
| 7 e2e 하네스 | `tools/e2e/test/message_scenario_test.dart`: 단계 목록의 `contact_intro_then_delivered`, 기록에 별칭 `private fixture`가 없음, 한쪽 추가 뒤 `Blocked`면 `contact_never_blocked`로 실패, `contact_introduced` 이벤트를 받아들이고 기록에서 가림. e2e Dart 전체 331개 통과·1개 건너뜀(Windows SIGINT, 기존). `test_write_e2e_summary.py` 15개 통과 | 로컬 통과. 커밋 `706e6f2` |

**Task 4가 고정한 시험.** "한쪽만 추가하면 `ContactRequired`"에 기대던 시험은 소개 보류 hook(`intro_test_hold`)이나 `setup_without_intros`로 고정했다. 목록은 `task-4-report.md` "Pinned tests"에 있다. `mailbox_network.rs::accounts_with`의 보류는 CI 설정 시간 초과(46159453436)를 없앴지만 근본 원인은 찾지 못했다(아래 "알려진 한계").

## ④ `m4` (spec 15)

A = 에뮬레이터 앱 android-1, B = 에뮬레이터 앱 android-2. `tools/e2e/lib/src/message_scenario.dart`의 첫 단계를 바꿨다.

| | 하는 것과 확인 |
| --- | --- |
| 전 | B 초대를 A가 추가, A가 보냄, `Blocked`, A 초대를 B가 추가, A가 `다시 시도`, `Delivered`. 증거 `contact_block_then_explicit_retry` |
| 뒤 | B 초대를 A가 추가(`my_name: 'private fixture'`), 경로, `connect_account`, A가 보냄. `Delivered`나 `Blocked`까지 기다리고 `Blocked`면 `contact_never_blocked`로 실패. 이 `Blocked 없이`는 표본 검사다: 시나리오는 상태를 약 100 ms마다 읽으므로(`message_scenario.dart` `until`) 그 사이에 잠깐 `Blocked`였다가 풀린 것은 보지 못한다. 매 round를 보는 것은 코어 시험 `one_way_add_delivers_without_retry`다. B에서 `contact_introduced`(peer = A) 한 번, B의 `account_local_contacts`에 A가 별칭 `private fixture`로 있음, B의 수신 행 하나. `message_local_retry_send`를 부르지 않는다. 증거 `contact_intro_then_delivered { key, receiver_rows, introduced_events }` |

뒤의 새 저장소 단계(두 쪽 `contact`)는 그대로다. 연락처 삭제는 ④에 넣지 않았다(spec 15절). `contact_introduced`의 별칭은 사용자 글이므로 다른 이벤트처럼 진단 기록에서 `[redacted]`이고(`controller.dart` `_publicEvent`가 모르는 이벤트를 가림), 증거에는 수만 둔다.

## ④ `m4`와 합치기 기준

**기준(사용자 판정, 2026-11-28).** 최종 제품 커밋에서 `m4`가 두 번 연속 GREEN이어야 한다. 다른 단계의 실패는 main에 있던 flake임을 증거로 짚을 때만 막지 않는다.

| run (`706e6f2`) | `m4` | `contact_delivered` 대기 | 다른 단계 |
| --- | --- | --- | --- |
| 46226177487 | GREEN | 504 ms | 기본 android·`m3`·`m3-auth`·`m6`·`m7`·`m8`·windows 모두 GREEN. `android-fcm`은 시크릿이 없어 건너뜀(`FCM_SET` false, `SERVICES_SET` false, 작업은 성공으로 끝남) |
| 46229135936 | GREEN | 841 ms | 같은 단계 모두 GREEN, `android-fcm` 건너뜀 |

수는 run 로그와 `android-m3-account-summary`의 `m4-summary.json`(`waits`)에서 읽었다(측정). 대기는 A가 보낸 뒤 텍스트가 `Delivered`로 보일 때까지다. 두 run은 같은 커밋 `706e6f2`에서 이어서 돌았고 다시 돌린 run은 없다. base `30aa905`의 main 정기 run 46199009792도 모두 GREEN이었다(측정).

수정 웨이브의 F2가 제품 코드를 바꿨으므로 기준을 다시 채웠다. 첫 형태(`69d76eb`, 조회 답을 받자마자 접속)의 `a18447c` run 46237398500은 실패했다: `m4` android-1 `retransmit_delivered` 마감(45039 ms, 아래의 기존 flake), `m7` `delivery_cipher` 마감(B1이 cipher 푸시를 하나도 내지 않음), `m8` `server_held` 마감(서버 항목 7개, 초록 run은 4개). `m7`·`m8`의 node 접속 기록에서 B1이 조회 답 직후 A1로 접속하고 30–50 ms 뒤 A1의 `connect_account`가 들어왔다. `706e6f2`의 초록 run에는 이 B1 쪽 접속이 없었다(측정, `android-m3-account-summary`의 `transport`). 엇갈린 두 접속이 원인이라고 보고(추론) `10b7324`에서 조회 뒤 접속에 3 s 유예를 두었다. 시험 `intro_lookup_leaves_room_for_the_other_side_to_dial`이 `69d76eb`의 형태에서 실패한다(A1이 B1로 한 번 접속).

| run (`10b7324`) | `m4` | `contact_delivered` 대기 | 다른 단계 |
| --- | --- | --- | --- |
| 46240736124 | GREEN | 805 ms | `m3`·`m3-auth`·`m6`·`m7`·`m8`·windows GREEN. 기본 android `m2`가 `scenario_app1`의 `timeout_network_stop`(15 s)으로 실패. M7 결과의 run 43742248571과 같은 실패다(`2026-11-15-m7-push.md` 267행). `m2`는 계정이 없는 전송 시나리오이고 이 웨이브의 바뀐 곳(계정 actor의 소개·접속)이 닿지 않는다. `android-fcm` 건너뜀 |
| 46243252331 | GREEN | 772 ms | 기본 android·`m3`·`m3-auth`·`m6`·`m7`·`m8`·windows 모두 GREEN. `android-fcm` 건너뜀 |

두 run은 `10b7324`에서 이어서 돌았고 다시 돌린 run은 없다. `m7`·`m8`의 node 접속 기록은 다시 초록 run의 모양이다(조회 뒤 나가는 접속 없음, 측정). 기준을 채운다.

M8 결과의 `m4` 기존 flake(android-1 `retransmit_delivered` 마감)는 두 run에서 나오지 않았다.

## 계획 6절 "증명되지 않은 것"의 결과

| 계획 시점의 질문 | 결과 |
| --- | --- |
| 11절 4.4a 경로가 P2를 합류시키는가 | 증명됨. Task 4 `inviter_other_device_learns_contact_through_own_welcome`가 통과한다. spec 11절은 고치지 않았다. Task 5 `own_welcome_does_not_readd_deleted_contact_until_manual_add`도 통과한다 |
| 소개 frame이 기존 frame 수 기대를 몇 개 깨는가 | frame 수 시험은 하나도 깨지지 않았다. 대신 소개가 세션을 먼저 만들거나 상대를 일찍 연락처로 만들어 여러 시험의 준비를 소개 보류로 고정했다(`task-4-report.md`) |
| `queue_receive` 도우미로 kind 17 frame을 큐 항목에 넣을 수 있는가 | 넣을 수 있다. `intro_from_queue_entry_adds_no_contact`가 진짜 nonce의 `ContactIntro`를 큐 항목으로 넣는다. 메일박스 대안은 쓰지 않았다 |
| 지운 동안 그룹 epoch이 바뀐 뒤 다시 추가하면 M5 4.6 재가입으로 따라잡는가 | 증명되지 않음. Task 5 시험은 그룹이 바뀌지 않은 경우만 본다. 바뀐 경우를 깨뜨리는 결과는 보지 못했지만 시험도 없다 |
| `storage_test_fixture().fault(..)`가 계정 커밋에 걸리는가 | 걸린다. `BeforeCommit`은 `DbOp::Commit`만 읽는 hook이다. `fault_after_commits`는 필요 없었다 |

## spec 17절 결정의 반영

| 결정(2026-11-28) | 반영한 곳 |
| --- | --- |
| 1. 연락처 삭제를 넣는다. 차단은 없다. 초대 재사용과 상한 없음은 그대로 | 코어 `account/manager.rs` `delete_contact`, `account/intro.rs` `RemovedPeers`, `manager/mls.rs` `own_welcome_peer`의 지운 계정 거절, 메시지 저장소 `CancelPeer`(Task 5). 앱 연락처 상세 `연락처 삭제`와 확인 창, 지운 상대 대화의 안내 줄(Task 6) |
| 2. 만료+300초 뒤에 닿은 소개는 거절 | `account/intro.rs` `INVITE_SKEW_S = 300`, `IssuedInvites::check`가 `Expired`(Task 2, 3). 시험 `check_accepts_until_expiry_plus_300_and_returns_the_entry`, `expired_and_unknown_nonces_add_nothing` |
| 3. OS 알림만. "새 연락처" 표시는 없음 | `app/rust/src/native.rs`의 알림 항목, `app/lib/mailbox/notifier.dart`(Task 6). 연락처 행에는 표시가 없다 |
| 4. `상대에게 보일 내 이름` 입력란 | `app/lib/account/screens/contact_preview_screen.dart`, 퍼펫 `account_local_accept_invite`의 `my_name`(Task 2, 6) |
| 5. subagent 방식, poteto mode | 이 브랜치의 실행 방식. 판정과 기록은 `progress.md` |

## 알려진 한계 (spec 13.6, 14)

- **삭제는 다른 기기에 전하지 않는다.** P1에서 지워도 P2에는 남고, P2는 그 상대의 텍스트를 받는다. 기기마다 지워야 한다. 기기 연결은 지운 계정 목록을 옮기지 않는다.
- **상대에게 알리지 않는다.** 상대의 연락처에는 내가 남는다. 상대가 보내는 텍스트는 내 다른 기기가 받으면 `전달됨`, 받는 기기가 없으면 `전송 보류(ContactRequired)`다.
- **지운 뒤에 만든 초대.** 그 초대를 가진 사람은 지운 계정이라도 다시 추가할 수 있고, 추가될 때마다 알림이 뜬다.
- **차단이 아니다.** 상대는 계속 접속하고 보낼 수 있다. 이 기기가 받아서 버린다.
- **재사용 초대.** 초대가 24시간 안에 다른 사람에게 넘어가면 그 사람이 내 연락처가 된다. 알림으로 알고 삭제할 수 있다. 한 초대로 추가되는 계정 수에 상한이 없다.
- **알림 폭주.** 공개된 초대로 누구나 계정을 만들어 알림을 띄울 수 있다. 지운 계정은 다시 못 하지만 새 계정은 할 수 있다.
- **초대한 기기만 nonce를 안다.** 그 기기가 꺼져 있으면 소개와 상대의 첫 텍스트(`보내기 대기`)가 기다린다.
- **알림이 꺼져 있으면** 초대한 사람은 연락처 목록에서만 안다.
- **이름을 비워 두면** 초대한 쪽 연락처가 빈 이름이다(분석 P10과 같음).
- **보낸 텍스트 없이 소개만 있을 때(수정 웨이브에서 고침).** 전에는 기록을 갖지 않은 상대에게 소개가 첫 조회 뒤 30 s 창 하나를 기다린 뒤 접속했다. 지금은 그 조회가 초대한 기기를 찾으면 3 s 뒤에 접속한다(그 사이 세션이 생기면 그 세션으로 보낸다). `intro_without_session_dials_after_its_own_lookup`이 B가 A를 10 s(시계) 안에 더하는 것을 확인한다(고치기 전에는 실패, 측정). 남는 것: 소개의 접속이 이미 나간 뒤 같은 기기로 다른 경로(`connect_account`, 상대 쪽 접속, 메시지 경로의 증명 접속)가 접속하면 두 접속이 엇갈릴 수 있다. 3 s 유예는 그 창을 좁힐 뿐 없애지 못한다. 엇갈린 접속을 다루는 Ruling 21 쪽의 기존 결함(`mailbox_network` 교차 접속)과 같은 종류다(추론).
- **`mailbox_read` 설정 시간 초과의 근본 원인.** CI 46159453436의 설정 멈춤은 하네스의 소개 보류로 없어졌지만 원인은 찾지 못했다(`task-4-report.md` Concern 1).

## 마지막 리뷰의 수정 웨이브 (2026-11-29)

마지막 리뷰는 "고치면 합칠 수 있음"이었다. 판정된 항목(`.superpowers/sdd/2026-11-28-invite-consent/final-fix-findings.md`)을 한 웨이브로 고쳤다. 상세(RED·GREEN 명령과 출력)는 같은 폴더의 `final-fix-report.md`에 있다.

| 커밋 | 항목 | 바뀐 것 | 시험 |
| --- | --- | --- | --- |
| `4af3bd3` | M7a | `RemovedPeers::len`을 `#[cfg(test)]`로 | lib clippy 두 가지(test-hooks 시험 profile, 시험 아님) 깨끗 |
| `f373bde` | M2 | 소개 세션은 grant의 계정이 연락처의 계정이어야 한다 | `contact_intro` `intro_goes_only_to_the_inviting_account`: B의 기록이 C의 기기 C1을 나열하고 그 C1이 낸 초대. 고치기 전 A1이 C1에 소개를 보냄(`left: 1, right: 0`), 고친 뒤 통과 |
| `9eab83f` | M1 | 코드는 그대로. 실패한 계정 커밋은 계정을 잠그므로(`persist`, `ready` 실패) tick마다 다시 보내는 일이 없다. spec 9.2 문장과 주석을 고침 | lib `failed_intro_commit_makes_no_more_tries_while_locked`: 61 s 동안 조회 0번. 잠금을 끄는 돌연변이에서 실패 |
| `69d76eb`, `10b7324` | F2 | `intro_looked_up`: 소개 자신의 조회가 `to`를 나열하면 다음 시도를 `INTRO_DIAL_GRACE_MS`(3 s) 뒤로 당긴다(`69d76eb`는 바로 접속했고 E2E에서 상대 접속과 엇갈려 `10b7324`로 바꿈). 그 시도는 세션이 있으면 보내고, 없으면 접속한다. 접속은 진행 중인 `start_dial`(MLS runtime의 `dialing`)이나 텍스트의 증명 접속이 있으면 하지 않는다. spec 9.2 2–4단계 | `intro_without_session_dials_after_its_own_lookup`(고치기 전과 유예를 지운 돌연변이에서 10 s 안에 B가 A를 더하지 못해 실패). `intro_lookup_leaves_room_for_the_other_side_to_dial`(`69d76eb` 형태에서 A1 접속 1번으로 실패). `intro_lookup_does_not_dial_beside_a_live_session`, `..._a_dial_on_its_way`, `..._a_text_dial`(각 조건을 지운 돌연변이에서 접속 수 1→2로 실패). `unauthorized_device_looks_up_once_per_retry_window`(30 s에 조회 한 번), `mls_devices` 12개 통과 |
| `c112764` | M5 | 시험만 | `contact_delete` `delete_while_group_setup_is_out_makes_no_group`: `phases.remove`를 지운 돌연변이에서 B1이 A와 epoch 1 그룹을 만들어 실패(`left: Some(1)`) |
| `df08555` | M4 | 빈 대화의 `첫 메시지를 보내 보세요.`는 상대가 연락처일 때만 | `conversation_screen_test.dart` `an empty conversation invites a first message only while the peer is a contact`: 고치기 전 삭제 뒤에도 문구가 있어 실패 |
| `a994482` | CI | `account_pair_recovery`의 `confirm_wait`가 고정 80 ms 대신 기존 기기가 `AwaitingApproval`을 보일 때까지 기다린다. CI 46237378674(`a18447c`)의 `changed_payload_or_candidate_rejected` 실패(`AuthFailed` "invalid account wire data") | 80 ms 대기를 지우면 매번 같은 오류로 실패(3/3), 고친 뒤 대기 없이도 통과(3/3), 파일 19개 통과 |
| `a18447c` | M8 | fixture 경우 둘과 주석 문구("any second event would already be buffered") | `message_scenario_test.dart`: `contact_introduced` 두 번, 다른 별칭. 각각 검사의 절반을 지운 돌연변이에서 실패 |

## 리뷰가 남긴 작은 것 (Task 리뷰와 마지막 리뷰)

마지막 리뷰(2026-11-29)의 판정과 수정 웨이브의 결과다. "고침"은 이 웨이브의 커밋, "받아들임"은 사용자 판정으로 그대로 둔 것이다.

| 항목 | 출처 | 상태 |
| --- | --- | --- |
| 빈 삭제 상대 대화에 `첫 메시지를 보내 보세요.`가 안내 줄 위에 보임 | 마지막 리뷰 M4 | 고침(`df08555`) |
| `stop_group_setup`의 `phases.remove`를 지키는 시험이 없음 | 마지막 리뷰 M5 | 고침(`c112764`, 시험만) |
| `RemovedPeers::len`의 `allow(dead_code)` | 마지막 리뷰 M7a | 고침(`4af3bd3`, `#[cfg(test)]`) |
| 소개 세션을 기기로만 고름(다른 계정의 기기를 적은 초대) | 마지막 리뷰 M2 | 고침(`f373bde`) |
| e2e `contact_introduced_once`를 깨는 fixture 경우가 없음 | 마지막 리뷰 M8 | 고침(`a18447c`) |
| 커밋 실패 뒤 소개를 tick마다 다시 보냄 | 마지막 리뷰 M1, Task 4 minor (3) | 코드는 그대로. 실패한 계정 커밋이 계정을 잠가 그동안 tick이 아무것도 하지 않으므로 다시 보내기 폭주는 없다. 시험 `failed_intro_commit_makes_no_more_tries_while_locked`와 spec 9.2 문장으로 고정(`9eab83f`) |
| 소개를 기다리는 시도 쪽 대기(`messages.rs:1284-1288`)에 시험이 없음 | Task 4 minor (5) | 받아들임. 시험한 collected 쪽과 같은 조건식을 쓴다 |
| 소개의 `PeerNotConnected` 때 M4 추측이 초대한 기기를 outdated로 표시할 수 있음 | Task 4 minor (6) | 남음. 다음 정상 답에서 풀린다(`task-4-report.md` Self-review) |
| 같은 연락처를 두 번 더하면 `AccountExists`를 다시 씀, 연락처 조회가 이진·선형 섞임 | Task 4 minor (7) | 받아들임 |
| `queue_receive` 시험이 CBOR를 손으로 디코드함 | Task 3 minor (4) | 남음(시험 코드만) |
| 같은 초 안에 지우고 새 초대를 쓰면 거절(`issued_at <= removed_at`, `account/intro.rs:169-173`) | 마지막 리뷰 | 받아들임. 사람이 맞닥뜨리기 어렵다 |
| Windows에서 앱을 다시 시작한 뒤 소개 알림을 누르면 아무것도 하지 않음(`_shown`이 실행마다, 대화 행 없음) | Task 6 | 받아들임 |
| `notifier_test`가 첫 메시지 알림이 소개 알림을 바꾸는 id를 확인하지 않음 | Task 6 | 받아들임 |
| 릴리스에서만 도는 시험(`release_contact_hook_is_unavailable`, 기존 `release_storage_fixture_is_unavailable`)은 CI에서 돌지 않음 | Task 6 | 받아들임(기존) |
| 같은 nonce로 소개가 바뀌면 잠깐 두 전송이 겹칠 수 있음. 같은 nonce라 답의 뜻은 같음 | Task 5 | 받아들임 |
| `delete_cancels_waiting_texts`의 마지막 확인이 약함 | Task 5 리뷰 | 남음 |
| 들고 있는 기록이 지운 `to`를 계속 나열하면 소개가 초대 만료까지 창마다 한 번 접속함 | Task 4(base에도 있음) | 남음(기존) |
| `mailbox_network`의 `accounts_with` 보류의 근본 원인 | Task 4 Concern 1 | 받아들임. 추측: `ebefca4`로 고쳐졌을 수 있음. 나중에 CI에서만 확인 |

## 기기 확인 체크리스트 (spec 15, 남음)

| 확인 | 상태 |
| --- | --- |
| 폰이 PC의 QR을 스캔하고 `안녕`을 보낸다. PC에 "‹이름›님이 내 초대로 연락처에 추가됐어요" 알림이 뜨고, 폰의 메시지가 `다시 시도` 없이 `전달됨`이 된다 | 남음 |
| PC에서 폰 연락처를 삭제한다. 대화 목록에 그 대화가 기록과 함께 남고 입력란 대신 안내 한 줄이 보인다 | 남음 |
| 폰이 같은 QR을 다시 스캔해도 PC 연락처에 생기지 않고 알림도 없다 | 남음 |
| PC가 새 QR을 만들어 폰이 스캔하면 다시 생기고 알림이 뜬다 | 남음 |
| Android에서 소개 알림을 누르면 앱이 연락처 홈으로 열린다(Task 6 Concern 3, 기기에서 보지 않음) | 남음 |

## CI

Task 1–6의 CI 이력(실패와 원인)은 각 Task 보고서에 있다. 아래는 끝 무렵의 run이다.

| run | 커밋 | 결과 |
| --- | --- | --- |
| CI 46162734845 | `db2b7f2` | `rust` GREEN(Task 4) |
| CI 46167568624 | `ebefca4` | `rust` GREEN(Task 4 수정) |
| CI 46172483072 | `a4c1f72` | `rust` GREEN(Task 5) |
| CI 46181065421 | `d80d2f5` | 모두 GREEN(Task 6) |
| CI 46222007474 | `772d3fe` | 모두 GREEN(Task 6 수정) |
| CI 46226171400 | `706e6f2` | 첫 시도: `android`의 `integration_test/message_test.dart` **read** 단계가 420 s 안에 끝나지 않음(exit 124). write 단계는 통과했다(05:33:19 `✅ native message enqueue restart cursor and typed event probe`). read 단계는 05:33:49에 빌드를 마친 뒤 05:40:20 상한까지 아무것도 출력하지 않았다. 다시 돌린 시도 2에서는 read 단계가 빌드 뒤 약 9 s에 통과했다(측정, 두 시도의 로그). read 단계는 `testAddContact`를 부르지 않는다(`message_test.dart`에서 write 분기에만 있음). 이는 M7의 R22 멈춤(`message_test` 읽음 단계에서 출력 없이 멈춤, `2026-11-15-m7-push.md` R22·R23과 166행)과 같은 모양이고, R23의 단계별 상한이 그것을 420 s로 묶었다. 다른 작업은 모두 GREEN. 실패 작업만 다시 돌려 GREEN |
| CI 46237039654 | `69d76eb` | 다음 push로 취소 |
| CI 46237378674 | `a18447c` | `rust` 실패: `account_pair_recovery` `changed_payload_or_candidate_rejected`가 `AuthFailed`("invalid account wire data"). 시험의 고정 80 ms 대기가 상대의 코드 확인보다 먼저 끝난 경합이다. 대기를 지우면 매번 같은 오류가 나서(측정) `a994482`에서 고쳤다. `android` 실패: `account_storage_test.dart`의 마지막 read 단계가 빌드 뒤 출력 없이 420 s 상한까지 감(앱 pid 없음). R22·R23 모양이다. `windows`는 다음 push로 취소. 나머지 GREEN |
| CI 46240735922 | `10b7324` | 모두 GREEN(마지막 제품 커밋) |
| Network E2E 46237398500 | `a18447c` | 실패. `m4` android-1 `retransmit_delivered`(기존 flake), `m7` `delivery_cipher`, `m8` `server_held`. 원인은 `69d76eb`의 바로 하는 접속(위 "④ `m4`와 합치기 기준") |
| Network E2E 46240736124 | `10b7324` | `m4` GREEN(805 ms). 기본 `m2`는 기존 흔들림(위) |
| Network E2E 46243252331 | `10b7324` | 모두 GREEN(`m4` 772 ms) |
| Network E2E 46226177487 | `706e6f2` | 모두 GREEN(`m4` `contact_delivered` 504 ms) |
| Network E2E 46229135936 | `706e6f2` | 모두 GREEN(`m4` `contact_delivered` 841 ms) |
