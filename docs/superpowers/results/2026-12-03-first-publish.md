# 첫 게시(first-publish) 결과

검증일: 2026-11-29–12-03 KST. 기준 소스는 브랜치 `HyunwookYoo/first-publish`의 `5915d5c`다. 마지막 제품 커밋은 `83b61e3`(Task 6b)이고, `5915d5c`는 spec만 고친 문서 커밋이다. 기기 확인의 APK도 `5915d5c`로 만들었다. 설계는 `docs/superpowers/specs/2026-11-29-first-publish-design.md`, 계획은 `docs/superpowers/plans/2026-11-29-first-publish.md`다. 로컬 명령은 네이티브 Windows 11에서 Rust 1.92.0(`-j 2`, 한 번에 한 시험 파일)과 Flutter로 실행했다. 창을 띄우는 시험(앱 실행, 에뮬레이터, e2e 시나리오)은 GitHub CI에서만 돈다. 상세 보고는 `.superpowers/sdd/2026-11-29-first-publish/`의 `task-0-report.md`–`task-6b-report.md`, `task-8a-report.md`, `device-check.md`에, 판정과 사용자 결정은 같은 폴더의 `progress.md`에 있다.

수 표기: **측정**은 보고서, CI, logcat에 실행 결과가 있는 수다. **추론**은 측정한 수나 코드에서 계산하거나 읽은 것이다.

## 요약

| 항목 | 결과 |
| --- | --- |
| 목표 | 새 계정이 사용자 조작 없이 빨리 Active가 된다. 기다리는 동안 화면이 무엇을 하는지, 얼마나 지났는지, 무엇을 할 수 있는지 보여 준다. Active가 되면 기다리던 소개가 바로 간다 |
| DHT 보강 (Task 1) | 5개 미만 노드에 저장한 게시는 실패다. 약하게 게시한 packet을 다시 찾아도 관측이 아니다. 건강하지 않은 pkarr `Client`는 30 s에 한 번까지 새로 만든다 |
| 재시도 일정과 신호 (Task 2, 3) | 60 s tick 대신 관측 전에는 3·5·10·20·40 s, 그다음 60 s. 내 레코드 `Refresh`, 전경 복귀, 주소 변화가 일정을 처음으로 돌리고 바로 시도한다. 처음 관측되면 기다리던 소개를 바로 보낸다 |
| 화면 (Task 4) | 홈과 내 기기 화면에 `PublishStatus`. 단계 문구, 1초마다 바뀌는 지난 시간, `지금 다시 시도` |
| 릴레이 (Task 5, 6, 6b, 7) | VM의 `record_relay`. DHT 호출이 실패한 때만 같은 호출 안에서 그 뒤에 릴레이에 묻는다(U2, 2026-12-03 사용자 결정). 2026-12-03에 배포했다 |
| CI | `5915d5c`의 CI 47105439663 모두 GREEN(측정). 마지막 제품 커밋 `83b61e3`의 46913371586도 모두 GREEN(측정) |
| Network E2E (merge 관문) | `5915d5c`에서 47110657099, 47118648339 두 번 연속 모두 GREEN(`m3`, `m4` 포함, 측정). 그 앞의 47105451657은 android 빌드 단계 실패로 시나리오가 돌지 않았다(원인 미확인, 아래) |
| 기기 확인 (U3) | SM-F971N, 집 Wi-Fi, 새 설치 2번. Active까지 DHT 시작 기준 9.2 s, 8.2 s(측정). 사용자가 2번으로 U3 합격을 받아들였다(2026-12-03) |
| 기기에서 보지 못한 것 | 게시 중 전경 복귀(spec 6-3), Wi-Fi→LTE(6-4, 사용자가 건너뜀), 소개까지 초(6-5, 사용자가 건너뜀), 릴레이 경로(DHT가 건강해서 쓰이지 않음) |
| 확인 조회 시점 | 게시 뒤 확인 조회가 3 s가 아니라 0.104 s 뒤에 돌았다(두 run 모두, 측정). 그대로 둔다(spec 4.2, 2026-12-03 설계자 판단). 아래 "확인 조회가 3 s를 기다리지 않았다" |
| 릴레이 smoke | 배포한 VM에 새 키로 PUT 200, GET 200(같은 packet), 모르는 키 GET 404. 2번 모두 통과(2026-12-04, 측정). 아래 "VM 배포" |

## 사용자에게 달라진 것

- **새 계정이 몇 초 안에 Active가 된다.** 전에는 `공개 목록 반영을 기다리고 있어요.`에서 몇 분 머물렀고, Wi-Fi를 껐다 켜야 풀렸다(spec 2절, 2026-11-29 기기 로그). 지금은 집 Wi-Fi의 새 설치 2번이 DHT 시작 뒤 9.2 s, 8.2 s에 Active가 되었다(측정).
- **기다리는 동안 화면이 진행을 보여 준다.** 홈의 연락처 위와 내 기기 화면에 세 단계 문구 중 하나가 보인다. `내 계정을 공개 목록에 올리고 있어요.`, `공개 목록에 올렸어요. 다른 사람이 찾을 수 있는지 확인하고 있어요.`, `공개 목록이 아직 응답하지 않아요. 자동으로 다시 시도하고 있어요.` 그 아래에 `<n>초 지났어요`가 1초마다 바뀌고, `지금 다시 시도` 버튼이 있다. 응답이 없는 채로 60 s가 지나면 `Wi-Fi를 끄거나 다른 네트워크에 연결하면 빨라질 수 있어요.`가 붙는다. 사용자가 기기에서 문구와 지난 시간이 1초마다 바뀌는 것을 확인했다(2026-12-03).
- **네트워크 문제를 `이 기기에서 차단됨`으로 보이지 않는다.** 진행 상태가 있으면 내 기기 화면은 저장 상태 대신 `PublishStatus`를 보인다.
- **앱에 돌아오면 바로 다시 시도한다.** 계정이 `LocalReady`나 `PublishPending`일 때만 그렇다. 실패해도 오류 문구를 띄우지 않고 버튼을 잠그지 않는다(Task 4 수정 `83008e5`).
- **DHT가 아프면 VM 릴레이가 대신 게시하고 조회한다.** DHT 호출이 실패한 때만 그렇다. 건강한 DHT에서는 VM이 키를 하나도 보지 않는다(U2).

## 근본 원인과 고친 곳

spec 3절의 원인 넷(R1–R4), 문제 2와 4, 목표 4(소개)다. 문제 3(나아진 뒤에도 3분)은 R4와 문제 2를 고쳐 함께 없어진다.

| 원인 | 고친 것 | 커밋 |
| --- | --- | --- |
| R1. bootstrap이 라우터 넷에서 끝났다(`table_size=4`). 라우터가 준 2차 노드가 답하지 않았다 | 원인 자체(죽은 노드나 IP 제한)는 고칠 수 없다(추론). 두 길로 피한다. 실패한 호출 뒤 30 s가 지나면 `PkarrBackend`가 새 소켓, 새 포트, 새 노드 ID로 `Client`를 다시 만든다(A3). 그래도 DHT 호출이 실패하면 VM 릴레이에 묻는다(C, U1) | `03b1ac1`, `eb282e3`, `cfc8837`, `afac2ea` |
| R2. mainline 8.0.1은 라우터 넷만 든 작은 표를 15분 동안 다시 채우지 않는다 | mainline은 고치지 않았다(fork가 필요). 위의 클라이언트 새로 만들기가 bootstrap을 다시 하게 한다. 주소 변화 신호가 일정을 처음으로 돌린다 | `03b1ac1`, `890ce08`, `2297a66` |
| R3. 노드 하나에 저장한 게시(`stored_at=1`)를 성공으로 셌다 | `MIN_STORED_NODES = 5` 미만은 `RecordUnavailable`이다(A1). 약하게 게시한 packet의 서명을 기억하고, 그 packet을 조회로 다시 찾아도 관측으로 치지 않는다(A2). 강한 게시나 릴레이의 `200`이 기억을 지운다 | `03b1ac1`, `cfc8837` |
| R4. 게시 뒤 확인 조회가 60 s tick에만 있었다 | `PublishRetry`가 관측 전 `FAST_DELAYS_S = [3, 5, 10, 20, 40]`, 그다음 `STEADY_DELAY_S = 60`을 정한다. 게시 직후 첫 지연 3 s가 확인 조회다. 조회 실패는 `NoAnswer`(빠른 일정), 그 밖의 막힘은 `Blocked`(60 s, 진행 표시 없음)다 | `86b47f1`, `e00d654`, `2297a66` |
| 문제 2. 화면 밖에서 UDP가 EPERM으로 막혔고, 돌아와도 바로 다시 시도하지 않았다 | EPERM은 고치지 않는다(spec 9절). 돌아오면 Dart `didChangeAppLifecycleState(resumed)`가 `nudgeMyRecord()`로 내 레코드 `Refresh`를 부른다. iroh 주소가 바뀌면 전송 manager가 계정 actor를 깨운다. 같은 주소의 재표본은 깨우지 않는다(`f017764`) | `890ce08`, `2297a66`, `f017764`, `5a7de92`, `83008e5` |
| 목표 4. 소개가 Active 뒤에도 30 s 재시도 창(`INTRO_RETRY_MS`)을 기다렸다 | 처음 관측한 commit에서 `IntroRuntime::due_all`이 재시도 대기를 비운다. 다음 tick에 소개가 간다 | `ecbd283` |
| 문제 4. 화면이 이유, 진행, 할 일을 보여 주지 않았다 | 코어 `PublicationView.progress`(`PublishStep`, `since`, `attempts`, `next_at`), FFI, Flutter `PublishStatus` | `86b47f1`, `2297a66`, `5a7de92` |

## 자동 시험

수는 각 Task 보고서의 로컬 실행이다. 모든 Rust 시험은 CI `rust`에서도 돈다.

| Task·영역 | 시험 | 결과와 CI run |
| --- | --- | --- |
| 0 CI 설정 | `ci.yml` `rust` job 제한 30 → 45분. `tools/ci/check_workflows.py` "workflows ok", `test_check_workflows.py` 64개 통과 | 로컬 통과. 커밋 `8775197`, `0ac40b8`. CI 46264436594는 취소됨 |
| 1 `PkarrBackend` | `account::pkarr_backend::tests` `backend_diagnostics_preserve_store_count_and_redact_publish_errors`(0, 1, 4는 weak, 5, 20은 stored), `stored_count_below_five_is_unavailable`, `tiny_testnet_publish_is_weak_and_its_packet_is_not_found`, `healthy_testnet_publish_is_strong_and_found`, `unhealthy_call_renews_client_once_per_interval`(자식 프로세스에서 `account_dht client renewed` 정확히 2줄), `a_dropped_call_counts_as_unhealthy`, `strong_publish_clears_weak_memory`, 수정 뒤 `overlapping_calls_keep_a_healthy_client`. 13개 통과 | CI 46266550717 `rust` GREEN(`03b1ac1`). 수정 뒤 46269753560(`eb282e3`) 첫 시도 `rust`가 `message_service` flake 후보(아래)로 실패, 시도 2 모두 GREEN |
| 2 `PublishRetry` | `account::manager::publish_retry` `fast_delays_then_steady`, `published_waits_three_seconds_then_observed_ends_the_streak`, `reset_restarts_fast_delays_and_keeps_since`, `a_new_streak_after_observed_starts_at_trying`, `start_during_a_streak_keeps_it`, `attempt_of_table`, 수정 뒤 `blocked_ends_the_streak_until_the_next_start`. `account::publication` `record_state_view_has_no_progress` | CI 46277237412(`86b47f1`), 수정 뒤 46283126729(`e00d654`) 모두 GREEN |
| 3 actor와 신호 | `transport::manager` `own_address_in_the_current_epoch_wakes_the_account_once`. 새 `tests/account_first_publish.rs` `fresh_account_on_a_dead_dht_says_no_answer_then_heals_on_address_change`, `tiny_dht_never_makes_the_account_active`, `own_refresh_tries_now`, `address_change_burst_runs_one_attempt`(신호 10번에 시도 1번), `observed_account_still_looks_up_once_a_minute`(Active 뒤 30 s에 조회 0번). `contact_intro` `intro_goes_right_after_first_observation`(관측 뒤 2 s 안에 B가 A를 더함). `due_all_ends_retry_waits_and_keeps_the_dial_grace`. 60 s tick에 기대던 기존 시험 3개를 고침(아래 계획 6절) | CI 46430978766(`4f7b9e9`) 모두 GREEN. `ios`는 runner가 없어 한 번 다시 돌림 |
| 4 FFI와 화면 | 코어 `f017764`: 같은 주소 재표본은 깨우지 않음(위 transport 시험 강화), `established_restart_reconstructs_signing_seed_and_endpoint`가 재시작 뒤 진행 상태를 확인. `chat_ffi` `convert::tests::publish_progress_crosses_the_bridge`. `publish_status_test.dart` 5개(1초 tick, 60 s 힌트, 꺼진 버튼). `account_onboarding_test.dart` `home shows publish status and retries my record`, `resume refreshes my record while waiting`, `resume_when_active_does_not_refresh`, 수정 뒤 `a failing resume refresh stays quiet and keeps buttons on`, `retry that gets no answer shows no error`. `pair_devices_test.dart` `devices screen shows publish status instead of blocked` | CI 46644070959(`5a7de92`)는 `mls_messages` flake 후보(아래)로 `rust` 실패 뒤 취소. 수정 `83008e5`의 46647057478은 Task 5 push로 취소. Task 4를 포함한 46648961396(`11983d6`)에서 `rust`, `flutter`, `android`, `windows` GREEN |
| 5 `record_relay` | `server/record_relay/tests/relay.rs` 11개: `put_then_get_returns_the_same_payload`, `put_with_a_bad_signature_is_400_and_stores_nothing`, `get_unknown_key_is_404`, `oversize_body_is_413`, `malformed_key_is_400`, `thirty_first_request_in_a_minute_is_429`, `put_under_another_key_is_400`, `the_same_packet_put_again_is_200_and_still_found`, `dht_without_answering_nodes_is_502`, `behind_the_proxy_the_limit_is_per_forwarded_client`, `log_lines_hold_method_status_and_time_only`. `config` 단위 3개 | CI 46648961396(`11983d6`) `ios`만 취소(runner 없음), 나머지 GREEN |
| 6 릴레이 클라이언트 | 서버(`bdd2e32`): `a_slow_full_query_still_answers_the_first_packet_in_time`, `the_full_query_wins_when_it_ends_in_time`, `nothing_found_in_time_is_no_answer`, `a_full_relay_answers_502_at_once`, `one_dht_call_at_a_time_serves_calls_in_turn`. 클라이언트 `account::relay_backend` `relay_payload_for_another_key_is_unavailable`, `relay_404_is_completed_absent_and_5xx_is_unavailable`, `an_oversize_answer_is_unavailable`, `a_relay_that_never_answers_is_unavailable_within_its_limit`, `the_real_relay_stores_and_finds_a_packet`, `answers_are_read_up_to_the_relay_body_limit`. `account::record_routes` `relay_publish_clears_weak_memory`, `relay_url_follows_the_queue_url`. `account_first_publish` `fresh_account_on_a_dead_dht_becomes_active_through_the_relay` | CI 46883495239(`cfc8837`)와 46889763880(`2d0bd89`)에서 새 시험이 runner 부하로 실패, 시험만 고침(`2d0bd89`, `6399862`). 46889763880의 원인은 runner 부하가 아니라 포트 6881 충돌이었다(아래 flake 후보, `4b4a0c1`). 46897221993(`6399862`) 코드 job 모두 GREEN, macOS job 둘(`bindings (macos-26)`, `ios-release`)은 runner가 없어 취소 |
| 6b U2 변경 | `account::record_routes` `a_dht_call_that_succeeds_sends_nothing_to_the_relay`, `a_failed_dht_lookup_asks_the_relay_after_it_and_takes_its_found`(DHT 호출 중에는 릴레이 요청 0), `a_weak_publish_goes_to_the_relay_after_it_and_clears_weak_memory`. `account_first_publish` `relay_sees_nothing_while_the_dht_answers`(첫 호출부터 릴레이 0). 옛 동시 경로를 적은 시험 4개는 지움. 죽은 DHT에서 Active까지 5.26–7.40 s(9 run, 측정, 시험 제한 10 s) | CI 46913371586(`83b61e3`) 모두 GREEN |

## CI

Task마다의 실패 이력은 각 보고서에 있다. 아래는 각 Task의 마지막 run과 관문 run이다.

| run | 커밋 | 결과 |
| --- | --- | --- |
| CI 46266550717 | `03b1ac1` | `rust` GREEN(Task 1). `android`, `windows`, `ios`는 취소 |
| CI 46269753560 | `eb282e3` | 시도 2 모두 GREEN(Task 1 수정) |
| CI 46283126729 | `e00d654` | 모두 GREEN(Task 2) |
| CI 46430978766 | `4f7b9e9` | 모두 GREEN(Task 3, 시도 2) |
| CI 46648961396 | `11983d6` | `ios` 취소, 나머지 GREEN(Task 4, 5) |
| CI 46897221993 | `6399862` | 코드 job 모두 GREEN, macOS job 둘 취소(Task 6) |
| CI 46913371586 | `83b61e3` | 모두 GREEN(Task 6b, 마지막 제품 커밋) |
| CI 47105439663 | `5915d5c` | 모두 GREEN(관문) |
| android-apk 47105489790 | `5915d5c` | GREEN. 기기 확인의 APK, sha256 `bd26a94c61c13d404f0183f05b8354476d96b05d9e22b83104197bebcb161996` |

## Network E2E (merge 관문)

**기준.** 마지막 커밋에서 Network E2E의 `m3`와 `m4`가 두 번 연속 GREEN이어야 한다(계획 Global Constraints). E2E는 DHT를 쓰지 않는다(`puppet/records.rs`, spec 7절). 그래서 E2E는 이 브랜치가 다른 단계를 깨지 않았다는 것만 보여 준다.

| run (`5915d5c`) | 결과 |
| --- | --- |
| 47105451657 | 실패. android job만. android의 모든 시나리오(`m2`, `m3`, `m3-auth`, `m4`, `m6`, `m7`, `m8`)가 `build_android` 단계에서 `command_exit` 1로 끝났다. 시나리오는 하나도 돌지 않았다. windows는 GREEN(측정) |
| 47110657099 | 모두 GREEN. android `m2`, `m3`, `m3-auth`, `m4`, `m6`, `m7`, `m8`, windows(측정) |
| 47118648339 | 모두 GREEN. `android-fcm`도 모든 단계가 돌았다(측정) |

**첫 run의 빌드 실패는 추적하지 못했다.** `flutter build apk --debug --target-platform android-x64`의 출력은 runner 안의 `e2e-private.log`에만 있고 workflow가 올리지 않는다. 같은 커밋의 같은 빌드가 CI 47105439663과 E2E 두 번째 run에서 통과했다(측정). rust-cache가 main nightly의 부분 일치(`full match: false`)를 받았다(측정). 원인은 인프라나 캐시로 본다(추론). 이 실패는 기존 flake 목록(`m2` `timeout_network_stop`, `m4` android-1 `retransmit_delivered`, `m6` `node_delivered_2`)에 없는 새 실패다.

**판정(컨트롤러, 2026-12-03).** 첫 run은 설명되지 않은 인프라 실패로 받아들이고, 이어서 돈 두 번째와 세 번째 run으로 관문을 채운다. 두 run은 같은 커밋의 새 dispatch이고 다시 돌린 run이 아니다. 틀렸을 때의 비용은 드문 android 빌드 실패 하나를 추적하지 않은 것이다.

## VM 배포 (Task 7, 2026-12-03)

사용자가 "지금 배포"라고 말했고, 배포 직전에 Oracle 콘솔에서 UDP 6881 ingress를 열었다. 아래는 `progress.md`의 기록이다(측정, 컨트롤러가 VM에서 확인).

| 확인 | 결과 |
| --- | --- |
| 배포한 것 | CI 46913371586(`83b61e3`)의 `record_relay-x86_64-linux`(sha256 `7f6e612a…`)와 `server/push_proxy/deploy/setup.sh` |
| 서비스 | `record_relay`, `push_proxy`, `queue_server`, `caddy` 모두 active. `record_relay` RSS 약 5 MB |
| DHT 포트 | UDP `0.0.0.0:6881`에 bind |
| HTTP 경로 | `/handle` 405, `/q/recv` 405, `/pkarr/check` 400(배포 probe 기준값) |
| 릴레이 조회 | 아무 계정도 아닌 유효한 키의 GET이 약 3.2 s에 404 |
| 로그 | `record_relay` journal은 요청마다 `method`, `status`, `ms`만 남긴다. 키, 경로, IP는 없다 |

**릴레이 smoke (2026-12-04 00:00 KST, 측정).** 저장소 밖의 일회용 프로그램(pkarr `=8.1.0`, reqwest `=0.13.5`, 저장소의 TLS 설정과 같은 `ring`과 web roots)으로 `https://chatproject-push.duckdns.org/pkarr/<z32>`를 불렀다. run마다 새 무작위 키로 TXT 하나짜리 `SignedPacket`을 서명해 `to_relay_payload()`를 PUT하고, 같은 URL을 GET하고, 또 다른 새 키를 GET했다. 키는 출력하지 않았다. run마다 요청 3개라 릴레이의 분당 30개 제한 안이다. 시간은 클라이언트에서 잰 요청 시작부터 본문 수신까지다.

| run | PUT | GET (같은 키) | GET (모르는 키) |
| --- | --- | --- | --- |
| 1 (00:00:09) | 200, 3906 ms | 200, 2555 ms, 본문 167 B | 404, 2771 ms |
| 2 (00:00:23) | 200, 3285 ms | 200, 2441 ms, 본문 167 B | 404, 3016 ms |

두 run 모두 GET 본문을 `SignedPacket::from_relay_payload`가 그 키로 받아들였고, timestamp와 bytes가 PUT한 packet과 같았다. 릴레이는 packet을 저장하지 않는다. PUT은 VM이 DHT에 게시하고, GET은 VM이 DHT에서 조회한다(`server/record_relay/src/app.rs` `publish`, `lookup`, read-in-code). 그래서 GET 200은 VM의 DHT 왕복이 실제로 된다는 뜻이다. 시간은 모두 `DHT_BUDGET` 7 s 안이고, 대부분이 DHT 질의다(추론). PUT에는 연결의 첫 TLS 핸드셰이크도 들어 있다(추론). 같은 시각의 VM journal은 컨트롤러가 본다.

## 기기 확인 (spec 6절, 2026-12-03)

**조건.** SM-F971N, 집 Wi-Fi. PC는 같은 Wi-Fi에서 `공개 목록 반영 확인` 상태로 켜 두었다. APK는 android-apk 47105489790(`5915d5c`). run마다 `pm clear --user 0`으로 앱 데이터를 지우고 `adb logcat -v time`으로 받았다.

**진단 줄은 대신할 줄로 읽었다.** spec 6절이 말하는 `account_dht …`, `account_relay …` 줄은 Rust가 stderr에 쓰고, Android 앱은 stderr를 logcat으로 넘기지 않는다(read-in-code, `task-8a-report.md`). 그래서 mainline의 `tracing` 줄을 대신 읽었다. 계정 DHT는 태그 `/mainline::`, iroh 주소 DHT는 `n0_mainline::`이다. 대응표는 `device-check.md`에 있다. 릴레이 사용에는 logcat 줄이 없다. VM의 `record_relay` journal로 판단한다.

**시각의 기준.** 아래 초는 `mainline::dht: Mainline DHT listening`(계정 DHT 시작)에서 잰다. `계정 만들기` 확인을 누른 순간은 logcat에 따로 없다. DHT 시작 바로 앞의 마지막 터치(run 1은 0.17 s 앞, run 2는 0.11 s 앞)가 그 확인이라고 보면 사용자 기준 시간은 0.1–0.2 s 길다(추론). "관측"은 확인 조회가 끝난 시각이다. run 1은 pkarr의 `DHT resolve completed with warnings`(+9.16 s)까지, run 2는 mainline `Done query`(+8.24 s)까지다.

| | run 1 | run 2 |
| --- | --- | --- |
| 조건 | 앱을 화면에 둠 | +2.0 s에 홈으로 나감, +64.6 s에 돌아옴 |
| DHT 시작 | 23:33:10.753 | 23:35:43.605 |
| `Mainline DHT listening` 횟수 | 1(클라이언트를 새로 만들지 않음) | 1 |
| 첫 내 레코드 조회 | +2.1 s 끝, `closest=0 visited=5 responders=1`(차가운 표) | +3.4 s 끝, `responders=63` |
| 라우팅 표 | +3.5 s `table_size=97` | +3.1 s `table_size=46` |
| 게시 앞 조회 | +0.1 s 뒤 다시 시작, +4.6 s 끝, `responders=80` | (첫 조회가 그 조회) |
| 게시 `stored_at` | 70(+4.6 → +6.6 s) | 42(+3.5 → +5.5 s) |
| 확인 조회 | 게시 끝 0.10 s 뒤 시작, `responders=18` | 게시 끝 0.10 s 뒤 시작, `responders=8` |
| 관측(Active)까지 | **9.2 s** | **8.2 s**(화면 밖에서) |
| 관측 뒤 다음 조회 | 앞 조회가 끝난 지 60.1 s 뒤(23:34:19.923) | 앞 조회가 끝난 지 60.1 s, 60.1 s 뒤(23:36:51.940, 23:37:54.888) |
| 릴레이 사용 | 아니오. VM journal에 그 시각 요청이 없음(측정, 컨트롤러) | 아니오(추론). 계정 DHT의 실패 줄이 없고 게시가 강했다. journal 확인 기록은 run 1만 있다 |
| EPERM | 0. 로그의 `PermissionDenied` 2줄은 시스템 `keystore2` 줄이다 | 계정 DHT 0. iroh `noq_udp`에 2줄(23:36:07.473, 23:36:10.525), 앱이 화면 밖으로 나간 지 약 22 s, 25 s 뒤 |
| 문구와 지난 시간 | 1초마다 바뀜(사용자 확인) | 화면 밖 |

수는 `fp-run1.txt`, `fp-run2.txt`에서 셌다(측정). 로그에는 공인 IP와 노드 ID가 있어 저장소에 넣지 않았다. `progress.md`의 run 2 줄은 표 크기를 +3.4 s, 첫 조회를 +5.5 s로 적었는데, 로그에서는 표 크기가 +3.1 s, 첫 조회 끝이 +3.4 s, 게시 끝이 +5.5 s다. 이 표는 로그를 따른다.

### U3 판정

U3의 기준은 "새 설치 3번 모두 30 s 안에 `공개 목록 반영 확인`"이다. 2번을 했고 둘 다 30 s 안이다(9.2 s, 8.2 s, 측정). 사용자는 세 번째 run을 건너뛰고 **2/2로 U3 합격을 받아들였다**(2026-12-03, "넘어가자", "마무리"). 두 run 모두 집 Wi-Fi의 건강한 DHT였다. 그래서 이 판정은 2026-11-29처럼 표가 라우터 넷에서 멈춘 경우를 시험하지 않았다. 그 경우는 자동 시험 `fresh_account_on_a_dead_dht_becomes_active_through_the_relay`(죽은 DHT, 10 s 안)와 `..._heals_on_address_change`만 본다.

### 기기에서 확인하지 못한 것

| spec 6절 | 상태 |
| --- | --- |
| 1. 새 설치 3번 | 2번. 사용자가 2번으로 받아들임 |
| 2. 문구와 지난 시간이 바뀜 | 확인(사용자) |
| 3. 게시 중 화면 밖 30 s 뒤 돌아오면 2 s 안에 시도 | **재현하지 못함.** run 2는 화면 밖에서 +8.2 s에 이미 Active였고, 돌아온 때(+64.6 s)에는 할 일이 없었다. Active에서 돌아오면 다시 시도하지 않는 것이 설계다. 자동 시험(`resume refreshes my record while waiting`, `resume_when_active_does_not_refresh`)만 본다 |
| 4. Wi-Fi → LTE 뒤 2 s 안에 시도 | **사용자가 건너뜀.** `watch_addr` 신호가 Android 망 전환에서 오는지는 여전히 추론이다 |
| 5. Active 뒤 PC가 연락처를 더할 때까지 초 | **사용자가 건너뜀.** 소개 당기기는 자동 시험 `intro_goes_right_after_first_observation`만 본다 |
| 6. EPERM이 보이면 `netpolicy`, `deviceidle` 기록 | run 2에서 iroh에만 2줄. 그때의 `netpolicy`, `deviceidle` 기록은 없다. spec 3.2의 원인(Data Saver, 대기 버킷, Samsung 절전)은 여전히 정하지 못했다 |
| 7. `account_dht publish outcome=`, `account_relay` 줄 | stderr라 logcat에 없다. mainline 줄로 대신했다(위) |
| 릴레이 경로 | **기기에서 한 번도 쓰이지 않았다.** DHT가 두 run 모두 건강했다. VM 릴레이의 실제 게시와 조회는 배포 뒤 smoke(PUT 200, GET 200, 위 "VM 배포")와 자동 시험만 본다. 앱이 릴레이로 가는 경로는 기기에서 보지 못했다 |

## 확인 조회가 3 s를 기다리지 않았다 (결정됨)

**본 것(측정).** spec 4.2는 게시 직후의 확인 조회를 3 s(`FAST_DELAYS_S[0]`) 뒤에 하도록 정했다. 두 run 모두 확인 조회의 `New Query … GetValue`가 `PutQuery Done` 0.104 s 뒤에 시작했다(run 1은 17.351 → 17.455, run 2는 49.135 → 49.239). run 1은 그 앞에서도 같은 간격이 한 번 더 있었다. 첫 조회가 12.827에 끝나고 다음 조회가 12.931에 시작했다. 두 run 모두 이른 확인 조회가 packet을 찾았고 Active가 되었다. 그래서 이번에는 Active가 설계보다 약 3 s 빨랐다.

**원인(코드를 읽음, 기기에서 증명하지 않음).** 시도 중에 온 주소 변화 신호다.

1. 첫 ticket은 깨우지 않는다. 전송 manager는 `Note::Bound`에서 ticket을 저장만 하고 `notify_one()`을 부르지 않는다(`core/chat_core/src/transport/manager.rs` 956행). 그 뒤 `watch_addr`의 `Note::OwnAddress`마다 ticket을 다시 만들어, 저장한 것과 다를 때만 `Gate.address_changed`(`tokio::sync::Notify`)의 `notify_one()`을 부른다(1016–1019행, `f017764`). bind 직후의 첫 표본은 같은 ticket이라 깨우지 않는다. `notify_one()`은 기다리는 쪽이 없으면 permit 하나를 남긴다.
2. 계정 actor는 `publish_attempt()`를 `select!` 가지 안에서 끝까지 await한다(`core/chat_core/src/account/manager.rs` 1305–1327행). 그동안 `network.address_changed()` 가지는 polling되지 않는다. 시도가 끝나면 다음 turn에서 남은 permit을 받는다. 그 가지는 계정이 관측 전이면 `publish_retry.reset()`과 `schedule_publish(Duration::ZERO)`를 한다(1415–1420행). 그러면 바로 다음 turn에 `sleep_until(next_publish)`가 끝나 새 시도가 돈다.
3. permit은 그 뒤의 진짜 주소 변화가 남긴다. 새 설치에서는 처음 몇 초 동안 iroh의 로컬 주소, QAD로 얻은 공인 주소, home relay가 차례로 ticket에 들어온다. run 1은 23:33:13.744에 QAD 공인 주소를 얻고 13.747에 home relay가 정해졌다. run 2는 23:35:46.600–46.601에 같은 일이 있었다(`iroh::socket`, `iroh_mainline_address_lookup` 줄, 측정). 두 시각 모두 게시로 끝난 시도(run 1은 12.931–17.351, run 2는 43.655–49.135) 안이다. run 1의 앞쪽 간격(12.827 → 12.931)은 첫 시도 중에 iroh가 로컬 주소를 더한 변화가 남긴 permit으로 본다(추론, 그 시각의 줄을 따로 짝짓지 않았다).
4. 0.104 s는 우리 쪽 대기가 0이라는 뜻이다. mainline 8.0.1의 actor는 소켓을 `READ_TIMEOUT` 50 ms로 읽으며 돈다(`mainline-8.0.1/src/rpc/socket.rs` 20행). 연달아 낸 두 질의 사이의 약 0.1 s는 그 actor가 앞 질의의 끝과 새 질의의 시작을 처리하는 바닥값이다(read-in-code, 추론).

Task 3 보고서는 "새 endpoint의 bind가 처음 `Note::OwnAddress`를 내므로 게시 뒤의 시도가 바로 온다"고 적었다. 그것은 `f017764` 전의 동작이다. `f017764` 뒤로는 같은 ticket의 재표본이 깨우지 않으므로, 기기에서 본 이른 확인 조회는 새 설치 직후의 진짜 주소 변화에서 왔다.

**결정(2026-12-03 설계자 판단, spec 4.2 "시도 중에 온 신호").** 그대로 둔다. Active가 약 3 s 빨라진다. 부하는 묶여 있다. `Notify`는 permit을 하나만 남기고, 시도는 한 번에 하나씩 돌고, 관측된 계정은 신호를 무시하고, 클라이언트 새로 만들기는 30 s에 한 번까지다. 이른 조회가 packet을 못 찾으면 그 시도는 다시 게시하거나 `NoAnswer`로 끝나고 빠른 일정을 따른다(추론). 시도 중에 신호가 오는 경우를 직접 보는 시험은 없다(아래 "후속 작업").

## U2 결정의 이력과 그 한계

| 날짜 | 누가 | U2 규칙 |
| --- | --- | --- |
| 2026-11-29 | 사용자("추천대로 가자") | DHT가 아플 때의 모든 조회와 게시를 릴레이로. 건강한 DHT에서는 VM이 아무것도 보지 않는다 |
| 2026-12-01 | 컨트롤러 판정(Task 1 minor) | 프로세스 시작 뒤 DHT가 한 번 성공할 때까지 DHT와 릴레이를 함께 쓴다. 나쁜 시작에서 DHT 시간 초과를 기다리지 않으려는 것이었다. 그 대신 앱을 켤 때마다 VM이 내 키와 연락처 키 조회를 한두 번 본다 |
| 2026-12-03 | 사용자 변경 | **DHT 먼저, 그 DHT 호출이 실패한 때만 같은 호출 안에서 릴레이.** 동시에 쓰지 않는다. 프로세스 시작이나 "건강하지 않음" 표시만으로는 쓰지 않는다. VM이 보는 것을 최소로 하려는 것이다. 2026-12-01 판정을 뒤집었다(`afac2ea`, `8a9c604`) |

이 규칙이 사용자에게 주는 비용은 spec 9절에 두 줄로 적었다(`5915d5c`).

1. **작은 표에서 `CompletedAbsent`로 끝난 조회는 릴레이에 묻지 않는다.** 노드 하나만 `NoValues`로 답해도 조회는 끝난 것이다. 그래서 릴레이로만 게시된 packet(릴레이로 게시한 내 레코드, 초대한 쪽 레코드)은 DHT 표가 나아질 때까지 보이지 않는다. 그동안 시도는 확인되지 않은 채로 빠른 일정을 따른다. run 1의 첫 조회(`responders=1`)가 바로 이 모양이었다. 그때는 아직 아무것도 게시하지 않았으므로 해가 없었다(측정, 추론).
2. **릴레이 호출에 마감 시각을 넘기지 않는다.** 일부만 답하는 느린 DHT에서 DHT 호출의 실패 시간과 릴레이의 8 s를 더하면 `service()`의 10 s를 넘을 수 있다. 그러면 릴레이의 `Found`가 버려지고 다음 시도로 미뤄진다. 죽은 bootstrap에서는 DHT 호출이 2.12–2.18 s에 실패한다(21번, 로컬 측정). 그래서 그 경우 릴레이에는 약 7.8 s가 남는다.

두 한계 모두 기기에서 나오지 않았다. 기기의 DHT가 건강해서 릴레이 경로가 한 번도 돌지 않았기 때문이다.

## spec 9절 한계의 결과

| 한계 | 결과 |
| --- | --- |
| A2의 약한 게시 기억은 프로세스 안에만 있다 | 그대로. 기기 run의 게시는 모두 강했다(70, 42) |
| R1의 원인(죽은 2차 노드인지 IP 제한인지)은 추정이다 | 그대로. 두 run 모두 bootstrap이 3.1–3.5 s에 표 46–97개를 얻어 R1이 다시 나오지 않았다(측정). 원인을 가릴 증거는 새로 없다 |
| `watch_addr` 신호가 Wi-Fi와 LTE 전환에서 온다는 것은 추정이다 | 망 전환은 시험하지 않았다(사용자가 건너뜀). 새 설치 직후의 주소 변화에서는 신호가 오는 것으로 보인다(위 "확인 조회", 추론) |
| 화면 밖의 EPERM은 고치지 않는다 | 그대로. run 2에서 화면 밖 약 22 s, 25 s 뒤 iroh에 EPERM 2줄. 계정 DHT는 그 전에 Active가 되어 영향이 없었다(측정) |
| 작은 표의 `CompletedAbsent`는 릴레이에 묻지 않는다(U2) | 기기에서 해가 되는 경우는 나오지 않았다(위) |
| 릴레이 호출에 마감 시각이 없다 | 기기에서 릴레이를 쓰지 않아 보지 못했다 |
| (spec 9절 208행) "U1이 A만이면" | 쓰이지 않는 가정이다. U1은 VM이다. 문장은 그대로 두었다(아래 작은 것) |

## 계획 6절 "증명되지 않은 것"의 결과

| 계획 시점의 질문 | 결과 |
| --- | --- |
| 30노드 testnet에서 `stored_at`이 5 이상 나오는가 | 나온다. seeded 30노드에서 `stored_nodes=30`(Task 1, 측정). 노드 수를 늘릴 필요가 없었다 |
| dead bootstrap에서 pkarr가 `NoResponses`와 `NoDhtNodesQueried` 중 무엇을 내는가 | 답하지 않는 bootstrap 소켓은 `ResolveError::NoResponses`(`account_dht lookup outcome=no_responses`), 빈 bootstrap 목록은 `NoDhtNodesQueried`(Task 1, 측정). 둘 다 `RecordUnavailable`이다 |
| `contact_intro.rs` fixture가 초대받은 기기의 내 레코드 관측을 잡아 둘 수 있는가 | 잡아 둘 수 있다. `intro_goes_right_after_first_observation`이 backend의 게시 거절로 관측을 막았다가 풀고, 2 s 안에 B가 A를 더하는 것을 본다. `due_all`을 빼면 실패한다(Task 3, 측정). 대안(단위 시험과 호출 위치 검토)은 쓰지 않았다 |
| 60 s `interval`에 기대는 기존 시험이 몇 개인가 | 3개. `account_invite.rs` `actor::duplicate_keeps_alias_and_verified`(`bf081d5`), `account_lifecycle.rs` `established_restart_reconstructs_signing_seed_and_endpoint`(`5990924`), `mls_devices.rs` `connect_fails_when_another_device_shows_a_conflicting_record`(`4f7b9e9`). 각각 제품 동작으로 기대를 다시 썼다(`task-3-report.md`). 새 시험 둘의 Linux flake도 고쳤다(`088dbf9`) |
| `watch_addr`가 Android의 Wi-Fi↔LTE 전환에서 바뀌는가 | 증명되지 않음. 기기 확인 4번을 사용자가 건너뛰었다 |

## 리뷰가 남긴 작은 것

`progress.md`에서 "minor (deferred)"로 적은 줄 전부와, 나중에 고친 것이다.

| 항목 | 출처 | 상태 |
| --- | --- | --- |
| spec 9절 208행이 U1=A만인 경우를 아직 적음 | Task 0 | 남음(쓰이지 않는 가정) |
| 처음 `healthy() == false`라 프로세스 시작마다 첫 호출이 릴레이로 감 | Task 1 → Task 6 | 고침. 2026-12-03 U2 변경으로 시작 때 릴레이를 쓰지 않는다(`afac2ea`) |
| 약한 게시 기억 `HashSet`에 상한이 없음(약하게 게시한 packet마다 64 B) | Task 1 | 남음 |
| 끝난 것이 아니라 취소된 호출도 건강하지 않음으로 셈 | Task 1 | 남음. A3가 허용한다. 30 s에 한 번 더 새로 만들 뿐이다 |
| `finish(now)`가 연속 구간이 없으면 엶 등 | Task 2 | 받아들임 |
| 소개 당기기는 수용 레코드가 None → Some일 때만. 교체나 복구된 계정이 Observed가 될 때는 당기지 않음 | Task 3 | 남음 |
| `fresh_account_..._heals_on_address_change`는 신호 없이도 통과할 수 있음(신호는 burst 시험이 봄) | Task 3 | 남음(선택) |
| 내 기기 화면의 `목록 다시 확인`이 아직 `refreshRecord`를 직접 부름(`devices_screen.dart` 257행). `clamp(0, 1 << 31)` 모양. 복귀 시험은 `localReady`만 봄 | Task 4 | 남음 |
| `nudgeMyRecord` 중의 `StorageLocked`를 다음 명령이나 이벤트까지 무시함. nudge가 `busy`를 보지 않아 명령의 `refreshRecord`와 겹칠 수 있음 | Task 4 | 남음 |
| `join!`의 DHT 쪽이 `service()` 10 s를 넘으면 릴레이 `Found`가 버려질 수 있음 | Task 6 | 모양이 바뀌어 남음. 이제 순차 호출이라 spec 9절의 "마감 시각 없음" 한계다. 기기에서는 릴레이를 쓰지 않아 보지 못했다 |
| `publication.rs:4` import 순서, 진짜 릴레이 시험의 게시 결과 미확인, `setup.sh` probe 문구, README 문구 | Task 6 | 고침(`83b61e3`) |
| spec 96행의 낡은 A3 괄호 | Task 6b | 고침(`5915d5c`) |
| 게시 충돌(`NotMostRecent` → `RecordConflict`)도 릴레이로 감 | Task 6b | 고침(`ba3ee9a`). 아래 "후속 작업" 1 |
| DHT와 릴레이가 둘 다 실패할 때 어느 오류를 돌려주는지 시험이 없음 | Task 6b | 남음 |

**flake 후보(이 브랜치의 코드가 닿지 않는 시험).**

- `message_service` `reply_sent_before_storage_failure_cannot_restore_locked_body`: CI 46269753560(`eb282e3`) 첫 시도에서 `message_service.rs:593` `poll!(&mut query).is_pending()` 실패. 시험은 자기 메모리 backend를 쓰고 `PkarrBackend`를 만들지 않는다. `03b1ac1`에서 통과했고 시도 2에서 통과했다(측정). actor가 첫 poll 안에 답하면 깨지는 시험 쪽 경합으로 본다(추론).
- `mls_messages` `revoked_or_foreign_leaf_via_mailbox_is_rejected`: CI 46644070959(`5a7de92`)에서 `:864` left `PeerNotConnected`, right `InvalidMessage`(A1–B1 세션이 hand-over 전에 사라짐). `4f7b9e9`(46430978766)와 Task 4를 포함한 `11983d6`(46648961396)에서 통과했다(측정). 회귀가 아니라 flake 후보로 본다(추론). 의심은 `f017764`의 주소 신호 변경이나 타이밍이다.
- `relay_backend` `the_real_relay_stores_and_finds_a_packet`(Windows): CI 47332907051(`2669c19`, 문서만 바뀐 커밋)의 `windows` 작업에서 `relay_backend.rs:274`, 릴레이 `GET`이 세 번 모두 502(각 약 2.18 s)로 실패했다. 첫 게시 `2d0bd89`의 46889763880 `windows`에서도 같은 시험이 실패한 적이 있다(측정). 후속 브랜치는 이 시험 본문을 바꾸지 않았고 같은 제품 코드의 `71c3c86`·`839cd66`에서 `windows`가 GREEN이었다(측정). 47337319484(`aa16ae7`)와 47496363429(`a199a9d`, 두 시도)에서도 같은 자리에서 실패했다(측정).
  **원인은 runner 부하가 아니라 UDP 포트 6881 충돌이다(측정, 브랜치 `HyunwookYoo/relay-test-flake`의 `4b4a0c1`에서 고침).** 시험 릴레이의 DHT client는 기본 설정이라 `0.0.0.0:6881`부터 bind하고, `mainline::Testnet` 노드는 `127.0.0.1:6881`부터 bind한다. Windows는 두 bind를 모두 허용하고 loopback으로 오는 답을 더 구체적인 `127.0.0.1:6881` 소켓, 곧 testnet 노드에 준다(로컬 측정). 릴레이 DHT는 답을 하나도 받지 못하고 2 s 요청 시한 뒤 `NoNodesResponded`로 끝나며, 릴레이는 502를 준다. 약 2.18 s는 이 2 s 시한에 처리 시간을 더한 값이다. Linux와 macOS는 둘째 bind를 거절해 client가 빈 포트로 물러나므로 이 실패가 없다(추론).
  진단 실행 CI 47622184567(Windows, lib 전체 30번, 진단 커밋 `197fbe1`): 릴레이 DHT는 30번 모두 `0.0.0.0:6881`이었다. 시험은 5번 실패했고, 그 5번은 정확히 자기 testnet이 `127.0.0.1:6881`을 가진 5번이었다. 조회 68번 중 실패한 18번은 모두 시작할 때 다른 loopback 소켓이 6881을 쥐고 있었고, 6881이 비어 있을 때 시작한 48번은 하나도 실패하지 않았다. 재시도(`6399862`)가 가끔 통과시킨 것은 6881을 쥔 다른 시험이 그사이 끝났기 때문이다. 로컬에서는 실행 중인 `chat_app`이 `0.0.0.0:6881`을 쥐고 있어 재현되지 않는다(혼자 20번, lib 전체 10번 모두 통과). 릴레이 DHT를 testnet 노드의 포트에 일부러 bind하면 20번 중 20번 CI와 같은 모양(세 번 502, 각 약 2.18 s)으로 실패한다.
  고침: 시험 릴레이 셋(`relay_backend.rs`, `account_first_publish.rs`의 `relay_on`, `record_relay/tests/relay.rs`의 `dht_on`)이 `PkarrBackend` 시험 client처럼 `127.0.0.1`의 포트 0에 bind한다. `6399862`의 재시도는 뺐다. 고친 뒤 CI 47623895254(같은 30번)에서 0번 실패했다(측정). 시험만의 문제다. 운영 릴레이는 Linux에서 `RELAY_DHT_PORT`에 bind하고, 기기의 DHT 답은 loopback이 아닌 주소로 오므로 wildcard 소켓이 받는다(로컬 측정).
  후속: `account_first_publish.rs`의 `nudge_burst_inside_the_gap_adds_no_attempt`도 고정 sleep(3.2 s)과 `ended + 6.5 s` 경계에 기대므로 같은 runner 지연에 깨질 수 있다. 관측 시각으로 판정하게 고친다.
- 같은 무렵 `message_service` `read_transaction_rollback_and_uncertain_commit_recover_from_db`도 CI 46427868392(`5990924`)에서 한 번 실패했다(`message_service.rs:515`). 로컬 5번과 다음 CI에서 통과했다(측정, `task-3-report.md`).

## 후속 작업

마지막 브랜치 전체 리뷰(2026-12-03, "Ready to merge: Yes")가 미룬 것이다. first-publish 브랜치에서는 고치지 않았다. 2026-12-04에 브랜치 `HyunwookYoo/fp-followups`(main `218a8c6`에서 갈라짐)에서 1, 3, 4, 5, 6, 7을 고쳤다. 2는 기기에서 재야 하므로 남겼다. 계획은 `docs/superpowers/plans/2026-12-04-first-publish-followups.md`, 보고와 판정은 `.superpowers/sdd/2026-12-04-first-publish-followups/`의 `task-1-report.md`–`task-5-report.md`와 `progress.md`에 있다. 시험 수는 각 보고서의 로컬 실행이다(측정).

| # | 문제 | 상태 |
| --- | --- | --- |
| 1 | 게시 충돌이 릴레이로 간다. DHT 게시가 `NotMostRecent`로 `RecordConflict`가 되어도 같은 호출 안에서 릴레이에 보내고, 릴레이가 `200`이면 성공으로 친다 | **고침(`ba3ee9a`).** `record_routes.rs`의 `falls_back`이 `RecordUnavailable`일 때만 `true`다. 조회와 게시가 둘 다 이 한 곳을 본다. 시험 `account::record_routes` `a_publish_conflict_stays_a_conflict_and_skips_the_relay`, `a_lookup_error_other_than_unavailable_skips_the_relay`(둘 다 릴레이 요청 0). 고치기 전에는 둘 다 실패했고, 로그에 `account_dht publish outcome=not_most_recent`가 있었다(측정) |
| 2 | 관측 전에는 actor가 더 오래 막힌다. 빠른 일정 때문에 관측 전의 계정 actor는 DHT 시도를 더 자주 await하고, 그동안 다른 `select!` 가지가 기다린다(추론) | **남음(기기에서 잰다).** 기기 로그에서 명령 응답이 늦어지는지 본다 |
| 3 | iOS의 복귀가 시도를 두 번 연달아 돈다. `cp_account_resume`의 `lifecycle` → `auto_refresh`와 Dart `didChangeAppLifecycleState(resumed)`의 내 레코드 `Refresh`가 둘 다 일정을 처음으로 돌린다 | **고침(`71c3c86`).** 플랫폼마다 복귀 경로가 하나다. iOS는 네이티브 `cp_account_resume`만 쓰고 Dart 복귀 nudge를 건너뛴다. Android와 데스크톱은 Dart가 새 FFI `nudge_my_record`를 부른다. 시험 `account_onboarding_test.dart` `resume on iOS leaves my record to the native resume`(iOS에서 nudge 0, refresh 0), `resume nudges my record while waiting` |
| 4 | `PublishRetry`가 `Refresh` 명령의 빈도를 묶지 않는다. 데스크톱에서 창 포커스가 자주 바뀌면 그때마다 바로 시도할 수 있다 | **고침(`f8a9913`, `71c3c86`).** 복귀는 `Refresh`가 아니라 새 명령 `Nudge`로 간다. `Nudge`는 마지막 시도가 끝난 뒤 3 s(`NUDGE_MIN_GAP` = `FAST_DELAYS_S[0]`) 안이면 시도를 더하지 않는다. 관측된 계정의 `Nudge`는 아무것도 조회하지 않는다. `Refresh`는 그대로 묶지 않는다(아래 판정). 시험 `account_first_publish` `nudge_burst_inside_the_gap_adds_no_attempt`, `own_refresh_is_never_paced`, `nudge_on_an_observed_account_looks_nothing_up`, `publish_retry` `nudge_waits_out_the_gap_after_an_attempt_ends` |
| 5 | 낡은 주석. `relay_backend.rs` 2행이 "push proxy's pooled client"라고 적는다 | **고침(`ba3ee9a`).** 자기 HTTPS client(`push::client::https_client`)를 쓴다고 적는다. `RelayBackend::new`가 그 함수로 새 client를 만드는 것을 코드에서 확인했다 |
| 6 | Android에서 진단 줄이 보이지 않는다. `account_dht …`, `account_relay …`는 stderr로 가고, Android 앱은 stderr를 logcat에 넘기지 않는다 | **고침(`a3b27ee`), 기기 미확인.** 줄 8곳이 모두 `account::diagnostics::emit`을 거친다. `emit`은 stderr에 전과 같은 바이트를 쓰고, 같은 문장을 `log` facade에 `info`로 보낸다(target `chat_account`). 시험 `account::diagnostics` `a_line_goes_to_the_writer_and_the_log_facade_unchanged`, `pkarr_backend` `backend_diagnostics_*` 둘의 `assert_logged`, `relay_backend` `relay_404_is_completed_absent_and_5xx_is_unavailable`. 릴리스에서 지워지지 않는다. `cargo tree`에 `release_max_level_*`가 없다(Android target 포함, 측정) |
| 7 | 시도 중에 신호가 오는 경우의 시험이 없다 | **고침(`839cd66`, 시험만).** `account_first_publish` `a_signal_during_an_attempt_runs_the_next_one_right_after_it_once`. 시도를 붙잡아 둔 동안 신호 4번을 보내고 풀면, 다음 시도가 1 s 안에 시작하고 그 뒤 1.5 s 안에 더 시작하지 않는다. 일부러 깨 본 두 경우에서 각 단언이 실패했다. permit이 남지 않으면 간격 3.005 s, 시도마다 바로 다시 돌면 시작 6번(기대 5번)(측정) |

**기기 확인 시트에 더할 것(6).** logcat 태그는 `chat_core::account::diagnostics`다. flutter_rust_bridge 2.11.1이 태그 없이 `android_logger` 0.15.1을 켜고, 그러면 태그가 `log::info!`를 부른 모듈 경로가 된다(read-in-code, `flutter_rust_bridge-2.11.1/src/misc/user_utils.rs` 25–28행, `android_logger-0.15.1/src/lib.rs` 178–188행). 기기에서는 `adb logcat | grep -E "account_(dht|relay)"`로 모은다. merge 관문은 아니다.

**컨트롤러 판정(2026-12-04).**

- `Nudge`만 묶고 `Refresh`는 묶지 않는다. 후속 4는 포커스가 돌아올 때의 시도 반복이었고, 그것은 복귀 경로다. `Refresh`는 버튼, 코어 시험 약 80개, E2E puppet이 쓴다. 틀렸을 때의 비용은 버튼을 거듭 누르면 누를 때마다 시도가 도는 것이다.
- iOS는 네이티브 복귀만 쓴다. Android와 데스크톱은 Dart nudge를 쓴다. 근거는 계획 작성자가 읽은 코드다(SceneDelegate가 resign마다 계정을 suspend한다). 틀렸을 때의 비용은 iOS가 복귀 시도 하나를 놓치는 것이다.

**미룬 작은 것(`progress.md`와 보고서의 deferred).**

| 항목 | 출처 | 상태 |
| --- | --- | --- |
| `relay_backend.rs` 3행 주석이 약 125열 | Task 1 | 남음 |
| `relay_backend.rs` 218–228행의 단언을 도우미 대신 그 자리에 씀 | Task 2 | 남음 |
| 목록 밖의 stderr 줄(`manager.rs`의 `record_conflict …`, `publication.rs` 두 줄, `connection.rs` 한 줄)은 여전히 stderr에만 감 | Task 2 | 남음(범위 밖) |
| `account_first_publish.rs` 287행 근처의 nudge 상한이 죽은 DHT 시도 약 2.2 s를 가정함(여유 약 1.3 s) | Task 3 | 남음 |
| onboarding 시험 이름 `a failing resume refresh stays quiet and keeps buttons on`이 아직 "refresh"라 함 | Task 3 | 남음 |
| 간격 안의 nudge는 지연을 3 s로 둠. 관측됐지만 인증되지 않은 계정의 nudge는 아무것도 하지 않음 | Task 3 | 받아들임(spec대로) |
| 계획 Step 3의 깨기(주소 가지의 `schedule_publish` 제거)는 간격 단언까지 가지 않음. 깨기 둘로 대신 보였다(위 7) | Task 4 | 받아들임 |
| `rustfmt --check`가 `account_first_publish.rs`의 Task 3 줄 셋을 짚음. CI에는 fmt 단계가 없음 | Task 4 | 남음 |

**CI와 Network E2E(merge 관문).**

| run | 커밋 | 결과 |
| --- | --- | --- |
| CI 47305654283 | `a3b27ee` | `rust`가 `account_sql_lifecycle` `initial_validated_resume_stays_pending_and_new_suspend_wins`(`StorageCorrupt "storage_engine_failed"`, 첫 `Fixture::open`)로 실패. SQLCipher 첫 열기 경합이다. 원인과 수정(`HyunwookYoo/sqlcipher-open`의 `8d426bb`)은 `2026-11-26-m8-queue.md`의 "main CI `rust` 47670512855" 단락에 있다(측정). 같은 시험이 `71c3c86`에서 통과했다(측정) |
| CI 47308804091 | `71c3c86` | 10개 job 모두 GREEN(측정) |
| CI 47319605445 | `839cd66` | `rust`만 실패, 나머지 9개 GREEN. `contact_intro` `mutual_scans_converge_without_events`가 `contact_intro.rs:818` `did not settle`(두 쪽 문자 `Delivered`를 60 s 안에 못 봄)로 끝났다. 기존 flake 목록에 없는 새 flake 후보다. `839cd66`은 시험 파일만 바꿨고 `contact_intro`는 같은 제품 코드인 `71c3c86`에서 통과했다. 로컬에서 이 시험만 돌리면 브랜치 코드에서 5번 중 1번, chat_core를 main(`218a8c6`)으로 되돌린 코드에서 15번 중 2번 같은 줄로 실패했다(측정). main에도 있는 flake다. 다시 돌리지 않았다 |
| Network E2E 47319975823 | `839cd66` | 모두 GREEN. android와 windows의 two-app 시나리오, `M3 account/auth and M4 message regressions` 단계, `android-fcm`(측정) |
| Network E2E 47327457429 | `839cd66` | 모두 GREEN. 같은 단계들(측정). 첫 run이 끝난 뒤 새로 dispatch했다. 다시 돌린 run이 아니다 |

merge 관문의 기준(`m3`, `m4` 두 번 연속 GREEN)을 채웠다. 이 문서 커밋의 CI는 `task-5-report.md`에 적는다.
