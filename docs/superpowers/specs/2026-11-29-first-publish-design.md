# 첫 게시 — 새 계정이 휴대전화에서 빨리, 보이게 Active가 되는 설계

- 날짜: 2026-11-29
- 상태: 사용자 결정 U1–U4(8절)가 2026-11-29에 정해졌다. 구현을 진행한다.
- 상위 문서: [M3 설계](2026-10-18-m3-account-devices-design.md) 5·5.1절(게시와 조회 규칙), [M4 공개망 결과](../results/2026-10-25-m4-public-network.md)(게시 진단), [M8 설계](2026-11-22-m8-queue-design.md)(VM과 Caddy), [초대 동의 설계](2026-11-28-invite-consent-design.md) 9절(소개가 Active를 기다림).
- 증거: 2026-11-29 기기 시험의 logcat(SM-F971N, main `7d69c35`로 만든 APK, 새 계정, 집 Wi-Fi. PC는 같은 Wi-Fi에서 `공개 목록 반영 확인` 상태). 계정 DHT는 tid 23707의 `mainline::` 로그(pkarr 8.1.0 → mainline 8.0.1), iroh 주소 조회 DHT는 `n0_mainline::` 로그다.
- 표기: 근거마다 **read-in-code**(코드를 읽음), **measured-in-log**(logcat에서 셈), **inferred**(추정)를 붙인다. **사용자 결정**은 사용자가 정할 것, **설계자 판단**은 설계자가 정했고 검토 중 바꿀 수 있는 것이다.

## 1. 의도와 목표

새 계정을 만든 휴대전화가 몇 분 동안 `공개 목록 반영을 기다리고 있어요.`에 머물렀다. 그동안 초대한 PC에 소개가 가지 않았다. 사용자가 Wi-Fi를 껐다 켠 뒤에야 Active가 되었고, 그 뒤 소개와 첫 텍스트가 갔다.

**목표**

1. 새 계정은 사용자가 아무것도 하지 않아도 Active가 된다. 기준은 U3(8절)이다.
2. 앱이 전경으로 돌아오거나 네트워크가 바뀌면 바로 다시 시도한다.
3. 기다리는 동안 화면이 지금 무엇을 하는지, 얼마나 지났는지, 사용자가 무엇을 할 수 있는지 쉬운 한국어로 보여 준다.
4. Active가 되면 기다리던 소개가 바로 간다(30초 재시도 창을 기다리지 않는다).

**비목표**: 계정 확인 버튼이 첫 게시를 기다리는 문제(P12의 앞부분, 6절), Data Saver 감지 화면, iOS 네트워크 변화 감지, 라우팅 표를 디스크에 저장하기.

**실패 조건**

- 5개 미만의 노드에만 저장된 게시를 성공으로 센다. 또는 그런 게시를 다시 찾았다고 Active가 된다.
- 네트워크 오류를 `이 기기에서 차단됨`으로 보여 준다.
- 실패한 DHT 클라이언트를 계속 쓴다.
- 기다리는 동안 앱을 켜 두어도 다음 시도까지 60초를 기다린다.

## 2. 기기 시험 타임라인 (measured-in-log)

| 시각 | 계정 DHT (`mainline::`) | 같은 시각 iroh DHT (`n0_mainline::`) |
|---|---|---|
| 20:47:02.153 | 포트 44264에서 시작, 내 노드 ID로 FindNode(bootstrap) | 20:47:02.139 포트 6881에서 시작 |
| 20:47:02.4–02.6 | 라우터 넷만 답함. 212.129.33.59는 같은 노드 8개, 87.98.162.88은 같은 노드 8개, 185.157.221.247(libtorrent)은 노드 3개. 그 5개 노드는 아무도 답하지 않음 | libtorrent가 노드 16개를 줌, 2차 노드들이 답함 |
| 20:47:04.5 | bootstrap `closest=2 visited=7 responders=0`, `table_size=4` | 20:47:05.1 `closest=224 visited=118`, `table_size=53` |
| 20:47:04.6 | 내 레코드(f5b9) 조회 `responders=1`(167.86.102.121만 `NoValues`) → 없음으로 끝남 | |
| 20:47:05.1 | 첫 게시 `stored_at=1` | |
| 20:47:34–20:52:01 | 내 레코드 조회 2번, PC 레코드(bb9f) 조회 4번. 모두 `visited=5 responders=0`. 받은 것은 라우터의 Ping 응답 3개뿐 | |
| 20:48:41, 20:50:33, 20:54:51 | `Error sending request message ... PermissionDenied` 10, 10, 40번. 그 사이 `Interrupted system call` 24번 | 20:54:57, 20:55:01 iroh 스레드에도 EPERM |
| 20:48:53–20:52:43 | 내 레코드 조회가 없음. 60초 tick이면 세 번 있어야 함 | |
| 20:52:43 | libtorrent가 다시 노드를 줌 | 20:52:4x iroh도 다시 게시 |
| 20:52:52 | PC 레코드 조회 `closest=430 visited=133 responders=101`. 응답이 본 내 주소가 `118.235.31.152`(이전 `118.216.157.190`) | |
| 20:53:47–20:53:52 | 내 레코드 조회 `responders=86`, 게시 `stored_at=14`. 주소가 다시 `118.216.157.190` | |
| 20:54:51–20:54:53 | 확인 조회 `responders=0`, EPERM 40번 | |
| 20:55:06 | logcat 끝. 사용자 보고로는 약 1분 뒤 Active, 소개 도착, 첫 텍스트 전달 | |

## 3. 근본 원인

### 3.1 문제 1: 새 계정의 DHT가 라우터 넷만 가진 채 멈췄다

**R1. bootstrap이 라우터 넷에서 끝났다.** 라우터가 준 2차 노드 5개가 아무도 답하지 않았다. 표에는 라우터 넷만 남았다(`table_size=4`) (measured-in-log). 같은 휴대전화의 iroh DHT는 같은 1초 안에 노드 53개를 얻었다(measured-in-log). 두 crate의 bootstrap 목록과 갱신 규칙은 같다(`mainline-8.0.1/src/rpc.rs:43-51`, `n0-mainline-0.7.1/src/actor/config.rs:3-8`, `core.rs:31`) (read-in-code). 그래서 차이는 알고리즘이 아니라 운이다. 계정 DHT가 받은 2차 노드가 죽은 노드였다 (inferred). 집 공인 IP 하나 뒤에 DHT 클라이언트 넷(휴대전화 둘, PC 둘)이 같은 라우터를 부르므로 라우터가 이 IP를 제한했을 수도 있다 (inferred).

**R2. mainline 8.0.1은 작은 표를 스스로 고치지 않는다.** 표가 비었거나 15분이 지났을 때만 bootstrap을 다시 한다(`rpc.rs:772-790`의 `should_populate = routing_table.is_empty() || refresh_is_due`) (read-in-code). 라우터 넷이 든 표는 비어 있지 않다. 조회마다 표가 모자라면 같은 라우터 넷을 다시 부른다(`rpc.rs:396`) (read-in-code). 20:47:34부터 20:52:01까지 여섯 번의 조회가 모두 `responders=0`이었다 (measured-in-log). 고친 것은 네트워크 전환이었다. 응답이 본 내 주소가 바뀐 직후(20:52:52, `118.235.31.152`) 같은 라우터가 다시 노드를 주었고 표가 커졌다 (measured-in-log). 새 공인 IP에서 라우터가 다시 답했다는 것은 R1의 IP 제한 추정과 맞는다 (inferred).

**R3. 노드 하나에 저장한 게시를 성공으로 셌다.** mainline은 `stored_at >= 1`이면 성공이다(`rpc/put_query.rs:136-155`). pkarr는 10 미만이면 경고 로그만 남긴다(`pkarr-8.1.0/src/dht/report_policy.rs:30-37`, `client/backend/dht.rs:24-31`). `PkarrBackend::publish`는 그 수를 버리고 `Ok(())`로 바꾼다(`core/chat_core/src/account/pkarr_backend.rs:51-58`) (read-in-code). 20:47:05의 게시는 167.86.102.121 하나에 저장되었다(`stored_at=1`). 그 노드는 첫 조회에서 유일하게 답한 노드이고, 내 키에 가까운 노드가 아니다 (measured-in-log). 그래서 PC든 휴대전화든 가까운 노드를 묻는 조회로는 찾을 수 없었다. 같은 규칙이 반대쪽에도 있다. 그 노드가 표에 남아 있다가 답했다면, 휴대전화는 자기 레코드를 찾고 Active가 되었을 것이다. PC는 여전히 못 찾는다 (inferred, 이번 로그에서는 일어나지 않음).

**R4. 게시 뒤 확인이 60초 tick에만 있다.** Active는 나중 조회가 정확히 그 packet을 찾을 때만 된다(`publication.rs:633-648`, `manager.rs:1900`의 "A publish ACK is deliberately not an observation") (read-in-code). 다음 조회는 60초 `refresh` tick에서만 온다(`manager.rs:1301`, `1319`) (read-in-code). 조회가 실패하면 상태를 `LocalBlocked`로 저장하고 게시하지 않는다(`manager.rs:1811-1815`, `1843`) (read-in-code). 그래서 네트워크가 좋아도 Active까지 약 60초가 걸린다. 20:53:52 게시와 20:54:51 확인 조회 사이가 59초였다 (measured-in-log).

### 3.2 문제 2: 화면 밖에서 보낸 UDP가 EPERM으로 막혔고, 돌아와도 바로 다시 시도하지 않았다

EPERM은 세 번에 몰렸다(20:48:41, 20:50:33, 20:54:51). 20:54:57부터는 iroh 스레드에도 왔다 (measured-in-log). 20:48:53부터 20:52:43까지 60초 tick의 조회가 한 번도 없었고 EINTR이 흩어져 있다 (measured-in-log). 앱이 화면 밖에서 얼었다가 풀렸고, 화면 밖의 UDP 송신을 Android가 막았다 (inferred). 원인 후보는 Data Saver, 앱 대기 버킷, Samsung의 앱 절전이다. 6절의 기기 확인이 어느 쪽인지 기록한다.

앱이 전경으로 돌아와도 코어는 모른다. `cp_account_suspend`·`cp_account_resume`은 iOS `SceneDelegate.swift:30,47`에서만 부른다. Android `MainActivity.onResume`은 알림과 메일박스만 다룬다(`MainActivity.kt:64-74`). 네트워크 변화를 계정 DHT에 알리는 곳도 없다 (read-in-code). 그래서 돌아온 뒤 다음 tick까지 최대 60초를 기다린다.

### 3.3 문제 3: 네트워크가 나아진 뒤에도 Active까지 3분이 더 걸렸다

20:52:52에 표가 커졌다. 다음 내 레코드 조회는 55초 뒤인 20:53:47이었다. 그 게시를 확인하는 조회는 다시 60초 뒤인 20:54:51이었고 EPERM에 걸렸다. Active는 그다음 tick이다 (measured-in-log, 마지막은 사용자 보고). 원인은 R4와 문제 2다. 나아진 뒤의 모든 시간이 60초 tick을 기다리는 데 들었다.

### 3.4 문제 4: 화면이 이유도, 진행도, 할 일도 보여 주지 않는다

홈은 `LocalReady`와 `PublishPending`에 문장 하나만 보인다(`app/lib/account/account_routes.dart:490-492`). 내 기기 화면은 저장된 상태를 그대로 보여 준다(`devices_screen.dart:151-156`). 조회가 네트워크 때문에 실패해도 상태가 `LocalBlocked`가 되므로 `이 기기에서 차단됨`이 뜬다 (read-in-code). `AccountView`와 `PublicationView`에는 시도 횟수, 마지막 결과, 시각이 없다(`manager.rs:43-59`, `publication.rs:94-109`) (read-in-code). 내 레코드를 다시 시도하는 버튼은 내 기기 화면의 `목록 다시 확인` 하나뿐이다(`devices_screen.dart:242-248`).

## 4. 설계

### 4.1 (a) 첫 게시와 관측을 믿을 수 있게

먼저 세 가지를 비교했다(Exhaust the Design Space).

| 안 | 내용 | 첫 Active까지 (기대) | 개인정보 | 비용·운영 |
|---|---|---|---|---|
| A. DHT 보강 | 약한 게시는 실패, 실패한 클라이언트는 새로 만듦, 빠른 재시도 | 표가 정상이면 약 5초. 라우터가 이 IP에 답하지 않으면 네트워크가 바뀔 때까지 | 바뀌지 않음 | 서버 없음 |
| B. A + 외부 pkarr 릴레이(`pkarr.pubky.app`, `pkarr.pubky.org`) | DHT가 아플 때 HTTP로도 게시·조회 | 릴레이가 살아 있으면 수 초 | 외부 운영자가 내 IP와 내가 찾는 계정 키를 본다 | 무료, 가용성은 남의 손 |
| C. A + 우리 VM의 릴레이 | 같은 일을 `chatproject-push.duckdns.org/pkarr/`에서 | 수 초 | VM이 DHT가 아플 때의 게시·조회 IP와 계정 키를 본다. VM은 이미 푸시·큐로 IP를 본다 | 작은 서버 crate 하나, systemd 하나, Caddy 경로 하나, UDP 6881 |

버린 안:
- iroh의 따뜻한 DHT를 같이 쓰기. `iroh-mainline-address-lookup` 0.6.0은 `Dht`를 감춘다(`lib.rs:85-100`). 그 DHT는 `n0_mainline`이고 pkarr는 `mainline`이다. fork 없이는 안 된다 (read-in-code).
- 라우팅 표를 저장했다가 다음 시작에 쓰기. pkarr `DhtClient`가 안쪽 `AsyncDht`를 감춘다(`pkarr-8.1.0/src/dht/client.rs:16-19`). 새 설치에는 저장할 표도 없다.
- mainline의 15분 규칙 고치기. fork가 필요하다.

**A는 어느 결정에서도 한다(설계자 판단).** R3과 R4는 코드의 잘못이고 서버와 무관하다. **릴레이는 사용자 결정 U1이다.** 사용자는 C를 골랐다(2026-11-29, 8절). 로그에서 확인한 것은 한 IP에서 라우터가 5분 동안 답하지 않았다는 것이다(R2). A의 "새로 만들기"가 그 경우를 고친다는 근거는 추정뿐이다. 릴레이는 VM의 따뜻한 표로 DHT에 대신 게시하므로 그 경우에도 된다.

**A1. 약한 게시는 실패다.** `PkarrBackend::publish`는 `stored_nodes < MIN_STORED_NODES`(5)이면 `RecordUnavailable`을 돌려주고 `account_dht publish outcome=weak stored_nodes=<n>`을 남긴다. 같은 packet을 다시 보내는 것은 같은 seq라 안전하다(M3 5.1의 "같은 서명 packet 재시도만 같은 seq").

**A2. 약하게 게시한 packet을 다시 찾은 것은 관측이 아니다.** backend는 약하게 게시한 packet의 서명을 기억한다. 그 packet이 조회로 돌아오면 `RecordUnavailable`을 돌려준다. 같은 packet을 강하게(5개 이상, 또는 릴레이가 받음) 게시하면 기억에서 지운다. 이 규칙은 backend 경계 안에 있고, `reconcile`과 저장 상태는 바뀌지 않는다. 앱을 다시 켜면 기억이 사라진다. 그때 다시 찾은 packet은 지금처럼 관측이다(설계자 판단, 한계로 9절에 적음).

**A3. 실패한 클라이언트는 새로 만든다.** backend는 호출마다 "건강함"을 기록한다. 조회가 `Found`나 `NotFound`로 끝나거나 게시가 강하면 건강하다. 그 밖의 결과(응답 없음, 노드 없음, 약한 게시, 그리고 `service()`의 10초 제한에 끊긴 호출)는 건강하지 않다. 다음 호출을 시작할 때 직전 호출이 건강하지 않았고 마지막으로 만든 지 `RENEW_MIN_INTERVAL`(30초)이 지났으면, pkarr `Client`를 새로 만든다. 새 소켓, 새 포트, 새 노드 ID로 bootstrap을 다시 한다. "건강함"은 마지막으로 끝난 호출의 결과다. 끝나기 전에 끊긴(drop된) 호출은 건강하지 않음으로 센다. 진행 중인 호출은 "건강함"을 바꾸지 않는다. 그래서 겹친 호출이 건강한 클라이언트를 새로 만들지 않고, 건강한 DHT에서 `healthy()`가 거짓이 되지 않는다(2026-11-29 설계자 판단: 처음 문장은 호출 시작에 "건강하지 않음"으로 두라고 했는데, 그러면 겹친 호출이 건강한 클라이언트를 따뜻한 표와 함께 버리고 새로 만든다. 2026-12-03 설계자 판단: U2 변경 뒤로는 릴레이로 가는 것은 실패한 DHT 호출뿐이므로, 이 문장에서 릴레이 이야기를 뺐다).

**C. 릴레이 (U1 결정).** 새 서버 crate `server/record_relay`가 VM에서 서버 모드 DHT 노드(UDP 6881)를 돌린다. HTTP 계약은 pkarr 릴레이와 같다. `PUT /{z32 키}` 본문은 `SignedPacket::to_relay_payload()`이고, 서버는 `from_relay_payload`로 서명을 검사한 뒤 DHT에 게시한다. 저장 노드가 1개 이상이면 `200`, 아니면 `502`다. `GET /{z32 키}`는 DHT에서 찾아 `200`(같은 payload), `404`(없음), `502`(오류)다. Caddy가 `/pkarr/*`를 접두사를 떼고 넘긴다. 클라이언트 주소는 이 빌드의 큐 서버 주소(`CHATPROJECT_QUEUE_URL`) 뒤에 `/pkarr`를 붙인 것이다(설계자 판단: 같은 VM, 같은 인증서, 새 빌드 변수 없음). 큐 주소가 없는 빌드는 릴레이도 없다.

클라이언트의 production backend는 DHT와 릴레이를 묶는다(U2 결정).
- 모든 조회와 게시는 DHT에 먼저 한다. 그 DHT 호출이 실패한 때만(조회 오류, 또는 약한 게시를 포함한 게시 오류) 같은 호출 안에서 그 뒤에 릴레이로 한 번 더 한다. 두 길을 동시에 쓰지 않는다. 프로세스 시작이나 A3의 "건강하지 않음"만으로는 릴레이에 보내지 않는다. 조회가 `CompletedAbsent`로 끝나면 실패가 아니므로 릴레이에 묻지 않는다(2026-12-03 사용자 결정, 8절 U2: VM이 보는 것을 최소로).
- 릴레이에 물었으면 조회는 릴레이의 `Found`나 `CompletedAbsent`이고, 릴레이도 실패하면 DHT의 오류다. 게시는 DHT가 강하거나 릴레이가 `200`이면 성공이고, 릴레이가 `200`이면 A2의 약한 게시 기억에서 지운다.
- **릴레이로 넘기는 실패(2026-12-04 설계자 판단).** 위의 "DHT 호출이 실패한 때"는 오류 코드가 `RecordUnavailable`인 때뿐이다. 게시 충돌(`NotMostRecent` → `RecordConflict`)은 이 기기나 DHT가 더 새 packet을 안다는 답이다. 릴레이에 보내지 않고 `RecordConflict`를 그대로 돌려준다. 그전에는 릴레이가 `200`이면 충돌한 게시도 성공으로 쳤다. 조회에도 같은 규칙을 쓴다. DHT 조회의 오류는 `RecordUnavailable`과 잘못된 키의 `AuthFailed`뿐이다. `AuthFailed`는 릴레이도 HTTP 요청 전에 거절하므로 실제 요청은 달라지지 않고, 규칙이 하나로 남는다(read-in-code: `pkarr_backend.rs` 180–181·244–262행, `relay_backend.rs` 54–55행).
- 릴레이는 DHT 노드 하나보다 믿지 않는다. 서명은 코드가 다시 검사하고, 같은 seq 다른 값과 목록이 다른 낮은 seq는 보류된다(`publication.rs`의 `hold`). 목록이 같은 낮은 seq는 결과 없음과 같다(`is_older_copy`, 2026-12-28). 릴레이가 숨기면 `CompletedAbsent`가 되고, M3 5.1 표가 이미 그 경우를 다룬다 (read-in-code).
- 큐 설정이 "서버 사용 안 함"(`QueueMode::Never`)인 기기는 DHT 호출이 실패해도 릴레이에 보내지 않고 DHT의 오류를 돌려준다(릴레이도 큐 서버의 것이므로 M8 설계의 "큐 서버 요청 0"을 따른다, 2026-12-05 설계자 판단).

U2의 다른 안은 "내 레코드만 릴레이로"다. 그러면 VM이 남의 계정 키를 보지 않는다. 대신 소개가 기다리는 PC 레코드 조회(bb9f)도 같은 작은 표에서 네 번 실패했는데(measured-in-log), 그 조회는 고쳐지지 않는다.

### 4.2 (b) 전경 복귀와 네트워크 변화에 바로 다시 시도

**재시도 일정(설계자 판단).** 60초 `interval`을 마감 시각 하나로 바꾼다. 관측되지 않은 동안의 지연은 이번 연속 구간에서 끝난 시도 수 n에 따라 `FAST_DELAYS_S = [3, 5, 10, 20, 40]`초, 그다음 60초다. 관측되면 지금처럼 60초다(2026-12-17에 바뀜, 바로 아래). 게시 직후의 첫 지연 3초가 확인 조회다. R4가 이것으로 없어진다. 서버가 답하지 않다가 이번 연속 구간에서 처음 게시되면 지연을 3초부터 다시 센다(2026-12-29). 그전에는 확인 조회가 최대 60초 뒤였다. 한 구간에 한 번뿐이므로 서버가 끊겼다 붙었다 해도 시도는 많아야 다섯 번 는다. 첫 목록을 기다리는 새 기기는 간격이 다르므로(`IMPORT_DELAYS_S`, 1초부터) 많아야 일곱 번이다.

**관측된 뒤에는 조회하지 않고 다시 넣는다(2026-12-17 설계자 판단, 60초 규칙을 바꾸는 것은 사용자가 승인).** 관측된 계정은 열려 있는 동안 1분마다 내 공개 id를 내 IP에서 조회했다. 내 키에 가까운 DHT 노드에 묻고, 그 DHT 호출이 실패하면 릴레이에도 물었다. 1분 단위의 접속 신호이고 배터리와 데이터를 쓴다. 그 조회가 하던 일은 셋이다. DHT에서 레코드가 사라진 것을 알아채고, 같은 계정의 다른 기기가 올린 더 새 레코드를 알아채고, 발급 23시간 뒤에 레코드를 갱신한다(`publication.rs`의 `reconcile`, `RENEW_AFTER_SECONDS`) (read-in-code). 새 규칙은 셋을 이렇게 맡는다.
- 관측되고 pending이 없는 계정은 일정으로 내 레코드를 조회하지 않는다. 수용한 packet을 그대로 DHT에 다시 넣는다. 다음 넣기는 마지막으로 넣은 지 `KEEP_ALIVE_S`(3600초)에서 0–`KEEP_ALIVE_JITTER_S`(600초)를 무작위로 뺀 뒤, 곧 50–60분 뒤다. 무작위는 넣기가 정해진 시계를 따르지 않게 한다. 이 기기가 넣은 적 없는 수용 packet(실행 직후 조회로 관측한 것, 다른 기기가 바꾼 것)은 관측한 때부터 같은 50–60분을 센다. 조회가 찾았으니 네트워크가 지금 가지고 있다. 실행 때 바로 넣으면 실행마다 넣기가 하나 늘고, 막는 것은 아래 한계의 경우뿐이다(처음 구현은 바로 넣었는데, 실행 직후의 게시 수를 세는 기존 시험 넷, `account_auth` 셋과 `account_pair_recovery` 하나가 그 넣기를 보았다).
- 넣기 시각은 벽시계(`unix_seconds`)로 재고 actor의 100 ms tick마다 본다. DHT 노드는 실제 시간으로 버리는데 Android의 단조 시계는 깊은 잠에서 멈춘다(inferred). 그래서 오래 화면 밖에 있다 돌아오면 첫 tick에 밀린 넣기가 돈다. 넣기는 조회처럼 spawn한 task에서 돌고 `Input::KeepAlive`로 돌아온다. actor는 기다리지 않는다.
- 넣기가 거절되거나(`RecordConflict`, 더 새 seq를 가진 노드가 과반) 답을 못 받으면 바로 보통 시도(조회와 reconcile)를 한다. 다른 기기가 올린 더 새 레코드는 이렇게 알게 된다. 실패한 넣기도 다음 넣기를 50–60분 뒤로 미루므로, 넣기는 계속 실패하는데 조회는 찾는 경우에도 둘이 번갈아 돌지 않는다.
- 발급 23시간이 지난 레코드, 또는 이 기기가 지금 넣을 수 없는 레코드(`local_authorized_at`, `can_publish`)는 넣는 대신 보통 시도를 한다. 갱신은 이 길로 지금처럼 한다.
- 보통 시도는 지금처럼 실행 시, lifecycle 복귀(iOS의 모든 복귀), 내 레코드 `Refresh`, 관측되지 않은 동안의 주소 변화, 그리고 관측되지 않은 동안의 3·5·10·20·40·60초 일정에서 돈다. Android와 데스크톱의 복귀 `Nudge`는 관측된 계정에 지금처럼 아무것도 하지 않는다. 밀린 넣기는 벽시계가 이미 돌리고, 데스크톱은 창 포커스마다 `resumed`가 오므로 복귀마다 조회하면 조회가 앱 사용을 따라간다.
- 넣기는 production backend의 보통 publish다. 릴레이 규칙(U2, 4.1 C)을 그대로 따른다. DHT 호출이 `RecordUnavailable`로 실패한 때만 같은 호출 안에서 릴레이로 가고, 큐 설정이 "서버 사용 안 함"이면 가지 않는다.
- 충돌로 끝난 시도(`Attempt::Conflict`)는 60초가 아니라 50–60분 뒤에 다시 조회한다. 충돌이 있는 동안 `reconcile`은 `Refresh`의 모든 조회를 보류하므로(`publication.rs`의 `hold`, `conflict()` 반환) 조회로는 풀리지 않고, 사용자의 `Resolve`나 `RepublishAccepted`만 푼다. 그 밖의 막힘(`Blocked`: 시계, 미래 seq를 기다리는 복구)은 시간이 지나면 풀리고 그것을 알릴 신호가 없으므로 지금처럼 60초다. 명령이 관측 상태에서 꺼낸 레코드(revoke, resolve, 페어링)는 다음 시도가 60초보다 멀지 않다. 60초 tick이 하던 확인 조회 자리다(`tend_record`).
- `PkarrBackend::publish`는 한 번에 하나만 돈다. mainline은 같은 키의 넣기가 진행 중이면 서명이 다른 두 번째 넣기를 `ConflictRisk`로 거절하고(`mainline-8.0.1/src/rpc.rs` 288–311행), pkarr는 그것을 `NotMostRecent`로 바꾼다(`pkarr-8.1.0/src/dht/error.rs` 43행). 우리는 그것을 `RecordConflict`로 받고 상태를 `Conflict`로 저장한다. spawn한 넣기와 페어링이나 갱신의 게시가 겹치면 어느 노드도 답하지 않은 충돌이 생기므로 막았다(시험 `overlapping_publishes_of_one_key_both_store`, 고치기 전에는 실패).

근거(read-in-code, 이 빌드의 `Cargo.lock`: pkarr 8.1.0, mainline 8.0.1, iroh-mainline-address-lookup 0.6.0).
- **노드가 넣은 항목을 얼마나 두나.** mainline의 서버는 시간으로 버리지 않는다. 가변 항목은 1000개짜리 LRU에 있고(`rpc/server.rs` 31, 66, 134행) 다른 항목에 밀릴 때만 나간다. BEP 44는 "다시 알리지 않으면 2시간에 만료할 수 있다(MAY)", "살려 두려면 한 시간에 한 번 다시 알려야 한다(SHOULD)"고 한다. 공개 DHT의 다른 구현(libtorrent 등)의 규칙은 이 저장소에서 읽을 수 없다.
- **조회가 수명을 늘리나.** mainline 서버의 get은 `LruCache::get`으로 그 항목을 가장 최근으로 올린다(`rpc/server.rs` 390행). 시간 만료가 없으니 그것이 수명의 전부다. BEP 44는 get이 타이머를 다시 센다고 하지 않는다. 같은 seq 같은 값의 put만 "타이머를 다시 센다(SHOULD)". 그래서 조회는 넣기를 대신하지 못한다.
- **같은 packet을 이미 가진 네트워크에 넣으면.** mainline 서버는 저장한 것보다 작은 seq만 302로 거절하고(`rpc/server.rs` 345–358행) 같은 seq는 다시 저장한다(362행). `PkarrBackend::publish`는 `Ok`다(시험 `the_same_packet_again_is_stored_and_an_older_one_is_a_conflict`). 우리 backend는 pkarr cache를 끄므로(`cache_size(0)`) pkarr의 cache 검사(`client/client_impl.rs` 96–104행)도 없다.
- **더 새 seq를 가진 네트워크에 넣으면.** 넣기를 받은 노드의 과반이 같은 3xx로 거절하면 mainline이 `NotMostRecent`로 끝내고(`rpc/put_query.rs` 120–129, 169–195행) 우리는 `RecordConflict`를 받는다(`pkarr_backend.rs`의 `publish_error`). 릴레이로 넘기지 않는다(4.1 C). 과반이 아니면 나머지 노드에 저장하고 `Ok`다. 그때 이 기기는 모르고, 다음 실행·복귀(iOS)·`Refresh`·23시간 갱신 때나 내 다른 기기와의 세션(`sync_record`)에서 안다.
- **넣기 하나와 조회 하나.** 조회는 반복 GetValue 질의 하나다. 넣기는 그 질의로 가까운 노드와 token을 얻은 뒤(5분 안에 받은 token이 있으면 생략, `common/node.rs` 15, 104–105행, `rpc.rs` 315–339행) 가까운 응답 노드마다 PUT을 하나씩 보낸다(`rpc/put_query.rs` 39–77행, 보통 20개 남짓). 한 시간 간격의 넣기는 token이 늘 지났으므로 조회 하나에 PUT 약 20개를 더한 것이다. 건강한 표에서 조회 하나는 노드 133개를 방문했다(2절 20:52:52, measured-in-log).
- **같은 서명 packet을 다시 넣는 것이 안전한가.** 넣는 것은 관측되고 pending이 없고(`observed`) 이 기기가 권한을 가진 수용 packet뿐이다. 새로운 내용이 없으므로 더 새 seq를 가진 노드는 거절하고, 같은 것을 가진 노드는 타이머를 다시 세고, 없는 노드는 저장한다. `Pending`(새 packet이 나가야 함), `Conflict`(사용자가 고르는 `RepublishAccepted`의 일), `LocalBlocked`에서는 넣지 않는다.
- **iroh는 자기 endpoint 레코드를** 바뀌지 않으면 한 시간마다 같은 item으로 다시 넣는다(`iroh-mainline-address-lookup-0.6.0/src/lib.rs` 34, 295–310행). 이 앱이 그 lookup을 쓰므로(`transport/endpoint.rs` 27–29행) 기기는 이미 한 시간에 한 번 DHT에 넣고 있다.

**기기가 더 보내지 않는 것.** 열려 있고 관측된 계정이 1분마다 보내던 내 레코드 조회(한 시간에 60번, 조회마다 노드 100개 남짓)와, DHT가 실패할 때마다 릴레이에 보내던 조회다. 이제 한 시간에 넣기 약 1.1번(조회 하나와 PUT 약 20개)이고, 조회는 실행, iOS 복귀, `Refresh`, 거절되거나 답 없는 넣기, 23시간 갱신, 충돌 중과 갱신이 거듭 거절되는 동안(2026-12-31, M3 5.1) 50–60분마다, 그리고 관측되지 않은 동안의 일정에서만 한다.

**한계.** 2시간 만료는 BEP 44의 문장이고 실제 노드가 그렇게 하는지 기기에서 재지 않았다. 실행 직후의 첫 넣기는 50–60분 뒤이므로, 마지막 넣기가 실행 1–2시간 전이었다면 2시간에 버리는 노드에서는 그 사이 레코드가 빠질 수 있다(inferred). 전에는 1분 안의 조회가 그것을 보고 새 seq로 갱신했다. 과반이 아닌 노드만 더 새 레코드를 가지면 넣기는 그것을 알리지 않는다.

**바로 다시 시도하는 신호.** 셋 모두 n을 0으로 돌리고 마감을 지금으로 당긴다.
1. 내 레코드의 `Refresh` 명령. 홈의 새 `지금 다시 시도`와 내 기기 화면의 `목록 다시 확인`이 이것을 부른다. 새 FFI는 없다.
2. 전경 복귀. Dart `AccountRoutes.didChangeAppLifecycleState(resumed)`에서 계정이 `LocalReady`나 `PublishPending`이면 내 레코드를 깨운다(아래 2026-12-04 판단부터는 `Nudge` 명령, iOS 제외). iOS는 `cp_account_resume`이 `lifecycle` → 시도를 부르고, 그 경로도 n을 0으로 돌린다.

**복귀는 플랫폼마다 한 길(2026-12-04 설계자 판단).** iOS는 native 복귀만 쓴다. Dart의 복귀 nudge는 iOS에서 부르지 않는다. 근거(read-in-code): `SceneDelegate.swift` 76–86행은 `sceneWillResignActive`마다 계정을 suspend하고 `sceneDidBecomeActive`마다 `cp_account_resume`을 부른다. 그래서 iOS의 모든 복귀는 lifecycle 요청이고, actor의 그 가지가 n을 0으로 돌리고 바로 시도한다(`manager.rs` 1313–1319행). 둘 다 돌면 두 이벤트의 순서에 따라 시도가 연달아 두 번이거나, Dart 명령이 복귀 전 ticket을 들고 와 `StorageLocked`로 버려진다(`manager.rs` 1330행). native 길을 남기는 이유는 계정을 다시 여는 그 호출이 iOS에서 어차피 돌고, 관측된 계정의 조회도 그 길이 하기 때문이다. Android와 데스크톱에는 native 복귀가 없으므로(3.2절) Dart nudge가 유일한 길이다.

**복귀 nudge의 최소 간격(2026-12-04 설계자 판단).** Dart nudge는 `Refresh`가 아니라 새 명령 `Nudge`(내 레코드만)를 부른다. `Nudge`는 마지막 시도가 끝난 지 `NUDGE_MIN_GAP` = 3초(`FAST_DELAYS_S[0]`와 같음)가 지났으면 n을 0으로 돌리고 바로 시도한다. 그 안에 오면 시도하지 않는다. n을 0으로 돌리고, 마감을 "끝난 시각 + 3초"보다 늦지 않게 당기고, 바로 `Ok`로 답한다. 결과는 view의 `progress`가 보인다. 관측되었고 pending이 없는 계정에는 아무것도 하지 않는다(신호 3과 같은 조건). 앱은 그런 계정에서도 nudge를 부른다. 레코드가 만료된 연락처 가운데 마지막 조회가 3초보다 오래된 것의 쉬는 시간을 끝내기 위해서다(2026-12-29). 이유: 데스크톱은 창 포커스마다 `resumed`가 와서 nudge가 연달아 온다. 3초는 시도가 끝난 뒤 자동 일정이 가장 빨리 다시 시도하는 시각과 같으므로 간격 안의 nudge가 잃는 것은 없다. `Refresh`(`지금 다시 시도`, `목록 다시 확인`)에는 간격을 걸지 않는다. 사람이 누르는 버튼은 `busy` 동안 꺼져 연달아 오지 않는다. 그리고 코어 시험과 E2E puppet이 `Refresh`를 "지금 게시하라"로 쓰므로(`core/chat_core/tests`의 `refresh_record` 호출 약 80곳), 걸면 그 호출들이 조용히 미뤄진다. 주소 변화(신호 3)에도 걸지 않는다. `Notify`가 이미 permit 하나로 묶는다.
3. 네트워크 변화. 전송 manager가 iroh `Endpoint::watch_addr` 변화(`Note::OwnAddress`, `transport/manager.rs:950-958`)를 받을 때 `Gate`의 `tokio::sync::Notify`를 깨운다. 계정 actor가 그것을 기다리다 관측되지 않은 상태면 바로 시도한다. 플랫폼 코드가 필요 없다. Wi-Fi와 LTE를 오가면 직접 주소가 바뀌므로 신호가 온다 (inferred, 6절 기기 확인에서 본다).

신호가 와도 A3의 30초 제한은 그대로다. 그래서 신호가 잦아도 클라이언트를 1분에 두 번보다 자주 만들지 않는다.

**시도 중에 온 신호(2026-12-03 설계자 판단).** 시도가 도는 동안 온 네트워크 변화 신호는 그 시도가 끝난 뒤에 세므로, 확인 조회가 3초 뒤가 아니라 게시 바로 뒤에 올 수 있고 이것을 일부러 그대로 둔다(기기 두 run 모두 0.104 s 뒤, measured-in-log; Active가 약 3초 빨라지고, 부하는 묶여 있다. `Notify`는 permit을 하나만 남기고, 시도는 한 번에 하나씩 돌고, 관측된 계정은 신호를 무시하고, 클라이언트 새로 만들기는 30초에 한 번까지다; `core/chat_core/src/account/manager.rs` 1415–1420행, `core/chat_core/src/transport/manager.rs` 956, 1016–1019행).

**Active가 되면 소개를 당긴다(설계자 판단).** 지금은 소개가 기다린 뒤 30초(`INTRO_RETRY_MS`)마다 다시 본다(`manager/intro.rs:203-221`). 처음 관측한 commit(`commit_records`에서 수용 hash가 새로 생김)에서 `IntroRuntime.next_at`을 비운다. 다음 tick에 소개가 바로 다이얼한다.

### 4.3 (c) 기다리는 동안 화면

**데이터(설계자 판단).** 코어가 런타임 진행 상태를 view에 싣는다. 저장 상태(`RecordState`)와 그 인코딩은 바꾸지 않는다.

```rust
pub enum PublishStep { Trying, Checking, NoAnswer }
pub struct PublishProgress {
	pub step: PublishStep,
	/// 이번 연속 구간의 첫 시도 시각(유닉스 초, 이 프로세스).
	pub since: u64,
	pub attempts: u32,
	/// 다음 자동 시도 시각(유닉스 초).
	pub next_at: u64,
}
// PublicationView에 `pub progress: Option<PublishProgress>`
```

- `Trying`: 이번 구간에 끝난 시도가 아직 없다.
- `Checking`: 마지막 시도가 packet을 강하게 게시했고 확인 조회를 기다린다.
- `NoAnswer`: 마지막 시도가 `RecordUnavailable`이나 `NetworkTimeout`으로 끝났다.
- 관측되면, 또는 상태가 `Conflict`면 `None`이다.

**문구(설계자 판단, 사용자가 바꿀 수 있음).** 홈의 연락처 위와 내 기기 화면의 상태 줄이 같은 위젯 `PublishStatus`를 쓴다. `progress`가 없으면 지금 문구를 그대로 둔다.

| 조건 | 첫 줄 |
|---|---|
| `Trying` | `내 계정을 공개 목록에 올리고 있어요.` |
| `Checking` | `공개 목록에 올렸어요. 다른 사람이 찾을 수 있는지 확인하고 있어요.` |
| `NoAnswer` | `공개 목록이 아직 응답하지 않아요. 자동으로 다시 시도하고 있어요.` |

- 둘째 줄: 지난 시간 `<n>초 지났어요` 또는 `<m>분 <s>초 지났어요`. 1초마다 바뀐다.
- 셋째 줄(항상): `반영되면 연락처 추가와 메시지가 자동으로 이어져요.`
- `NoAnswer`이고 60초가 지났으면 넷째 줄: `Wi-Fi를 끄거나 다른 네트워크에 연결하면 빨라질 수 있어요.`
- 버튼 `지금 다시 시도`. 누르면 내 레코드 `Refresh`를 부른다. `model.busy` 동안 꺼진다.
- 내 기기 화면은 `progress`가 있으면 `이 기기에서 차단됨`·`공개 목록 갱신 대기` 대신 `PublishStatus`를 보인다.

## 5. 값과 근거

- `MIN_STORED_NODES = 5`: 측정한 실패는 1(이번 로그), 측정한 성공은 14(이번 로그), 21과 12(M4 결과 문서 96행 아래). 5는 양쪽에서 여유가 있다. 표준 K는 20이고 pkarr의 경고선은 10이다. 10으로 두면 12짜리 건강한 게시와 너무 가깝고, 잘못 약하다고 보면 좋은 클라이언트를 버린다.
- `RENEW_MIN_INTERVAL = 30 s`: 새 클라이언트의 bootstrap은 2.4초 걸렸다(20:47:02.153 → 04.563, measured-in-log). 30초면 1분에 두 번 넘게 만들지 않는다.
- `FAST_DELAYS_S = [3, 5, 10, 20, 40]`: 합이 78초라 처음 1분 남짓은 자주, 그 뒤는 지금과 같은 60초다. 시도 한 번은 UDP 10–40개다. 20:47:34 조회는 GetValue 5개와 Ping 5개를 보냈다. mainline은 보내는 메시지마다 trace를 두 번 찍으므로 로그 줄은 20개다(measured-in-log).
- 릴레이 HTTP 제한: 클라이언트는 `service()`의 10초 안에서 8초. 릴레이는 DHT 호출이 실패한 뒤에 가므로 그 10초에서 DHT 호출이 쓴 시간을 뺀 만큼이 남는다. 응답 없는 bootstrap에서 DHT 호출은 2.2초에 실패한다(2026-12-03 로컬 측정, mainline 요청 제한 2초). 릴레이 호출에는 남은 시간을 넘기지 않는다. 릴레이가 그 10초에서 남은 만큼만 쓰는 것은 바깥의 `service()` 10초 제한이 호출 전체를 끊기 때문이다(2026-12-03 설계자 판단, 9절 한계). 서버 본문 상한 1,104 B(서명 64 + seq 8 + DNS 1,000, M3의 1000 B 한도).
- 릴레이 서버 요청 제한: 클라이언트 IP마다 분당 30, burst 10. 빠른 일정의 처음 78초에 계정 하나가 내는 요청은 조회와 게시를 합쳐 10개 남짓이다. 집 NAT 하나 뒤의 기기 몇 대가 함께 시작해도 들어간다.

## 6. 시험

**결정적 재현(자동).** chat_core에 `mainline = "=8.0.1"`을 dev-dependency로 둔다(이미 `Cargo.lock`에 있는 버전). mainline의 `Testnet`은 127.0.0.1에서 노드를 띄운다(`dht.rs:696-812`). 세 가지 네트워크를 만든다.
- `dead`: bootstrap이 아무도 듣지 않는 127.0.0.1 포트. 조회는 노드 없음으로 끝난다. 2절의 `responders=0`을 흉내 낸다.
- `tiny`: `Testnet::new_unseeded(1)`의 노드 하나. 게시는 `stored_at=1`, 조회는 그 노드 하나에서 찾는다. R3과 A2를 흉내 낸다.
- `healthy`: seeded 노드 30개.
production backend의 builder가 공유 bootstrap 목록을 읽게 한다(test-hooks). 시험은 목록을 `dead`나 `tiny`에서 `healthy`로 바꾸고 네트워크 변화 신호를 보낸다. 이것이 휴대전화가 새 IP를 얻은 순간이다. 계정은 명령 없이 Active가 되어야 한다.

릴레이는 chat_core 시험이 `record_relay` router를 메모리에서 돌린다(`push_proxy`·`queue_server`와 같은 방식). 그 router의 DHT는 `healthy` testnet을 쓴다.

**기기 확인(사용자, 결과 문서에 기록).**
1. SM-F971N에서 앱 데이터를 지우고, 집 Wi-Fi에서 PC를 켠 채 계정을 만든다. `계정 만들기` 확인부터 `공개 목록 반영 확인`까지 시간을 잰다. 세 번 한다.
2. 진행 중에 홈 화면의 문구와 지난 시간이 바뀌는지 본다.
3. 한 번은 게시 중에 앱을 화면 밖으로 보냈다가 30초 뒤 돌아온다. 돌아온 뒤 2초 안에 `account_dht lookup started`가 찍혀야 한다.
4. 한 번은 Wi-Fi를 끄고 LTE로 바꾼다. 바뀐 뒤 2초 안에 시도가 찍혀야 한다.
5. PC 초대를 스캔해 두고, Active 뒤 PC가 연락처를 추가할 때까지 시간을 잰다.
6. EPERM이 다시 보이면 그때 `adb shell cmd netpolicy get restrict-background`와 `adb shell dumpsys deviceidle`을 기록한다(3.2절의 원인 확정).
7. logcat에서 `account_dht publish outcome=`, `account_relay` 줄을 모은다.

**진단 줄의 logcat(2026-12-04 설계자 판단).** 2026-12-03 기기 확인에서 이 줄들은 stderr라 logcat에 없었다. whitelist 진단 줄은 stderr에 그대로 쓰고, 같은 문자열을 `log` facade에도 `info`, `target: "chat_account"`로 보낸다. Android에서는 앱이 이미 켠 `android_logger`(flutter_rust_bridge 2.11.1 `setup_default_user_utils`, Trace)가 logcat으로 넘긴다. logcat tag는 호출한 모듈 경로 `chat_core::account::diagnostics`다(android_logger 0.15.1은 tag가 없으면 module path를 쓴다). tag에 `:`가 있어 logcat filterspec으로는 고르기 어려우므로 `adb logcat`에서 `account_dht`, `account_relay` 문자열로 모은다. Windows와 Linux에는 logger가 없어 stderr 출력이 바뀌지 않는다. iOS와 macOS에서는 oslog로도 간다. 문자열에 키, 주소, seq를 더하지 않는다. `log`는 이미 `Cargo.lock`에 있는 0.4.34이고, `chat_core`의 직접 의존으로 더할 뿐이다.

## 7. 바꾸지 않는 것

- 저장 상태 형식, `reconcile` 규칙, 오류 코드, M3 5.1 표.
- `establish`가 첫 시도를 기다리는 것(P12 앞부분). 표가 작으면 조회가 2초 안에 실패하므로 지금 문제의 원인이 아니다(measured-in-log). 바꾸면 확인 직후 게시를 기대는 시험이 많이 흔들린다.
- E2E 시나리오의 레코드 서버(`puppet/records.rs`). E2E는 DHT를 쓰지 않는다.
- mainline, pkarr, iroh 버전. 새 crate는 없다.

## 8. 결정

**사용자 결정**

| | 질문 | 선택지 | 추천 | 사용자 결정 (2026-11-29) |
|---|---|---|---|---|
| U1 | DHT가 아플 때 HTTP 릴레이를 쓸까 | A만 / A + 외부 pubky 릴레이 / A + 우리 VM 릴레이 | **A + 우리 VM 릴레이.** R2는 측정됐고 A로 고친다는 근거는 추정뿐이다. VM은 이미 신뢰 경계 안이다. 외부 릴레이는 누가 누구를 찾는지를 남에게 준다 | A + 우리 VM 릴레이 |
| U2 | 릴레이에 무엇을 보낼까 (U1이 VM일 때) | 내 레코드만 / DHT가 아플 때의 모든 조회와 게시 | **DHT가 아플 때의 모든 것.** 소개가 기다리는 PC 레코드 조회도 같은 이유로 실패했다. 건강한 DHT에서는 VM이 아무것도 보지 않는다 | DHT가 아플 때의 모든 조회와 게시. **2026-12-03 변경: DHT 먼저, 그 DHT 호출이 실패한 때만 같은 호출 안에서 릴레이.** 동시에 쓰지 않고, 프로세스 시작이나 건강하지 않음 표시만으로는 쓰지 않는다(VM이 보는 것을 최소로) |
| U3 | 기기 확인의 합격선 | 숫자 | **3번 모두 30초 안에 `공개 목록 반영 확인`**(U1이 VM일 때). A만이면 90초 | 3번 모두 30초 안에 `공개 목록 반영 확인` |
| U4 | VM 배포 시점 | 기기 확인 전 / 나중 | **기기 확인 전.** 배포는 사용자가 말할 때만 하는 별도 Task다 | 기기 확인 전에 배포. 배포는 사용자가 말할 때만 하는 별도 Task |

사용자는 2026-11-29에 "추천대로 가자"로 네 추천을 모두 골랐다. 같은 때 CI의 `rust` job 제한을 30분에서 45분으로 올리는 것도 승인했다.

**설계자 판단**: 4.1의 A1–A3, 릴레이 HTTP 계약과 주소, 4.2의 일정과 세 신호, 소개 당기기, 4.3의 데이터와 문구, 5절의 값, 7절의 범위.

## 9. 한계

- A2의 기억은 프로세스 안에만 있다. 약하게 게시하고 앱을 다시 켠 뒤 그 packet을 찾으면 관측이 된다.
- R1의 원인(죽은 2차 노드인지, IP 제한인지)은 추정이다. U1이 A만이면 그 경우의 회복은 네트워크 변화에 기댄다.
- `watch_addr` 신호가 Wi-Fi와 LTE 전환에서 온다는 것은 추정이다. 오지 않으면 전경 복귀와 일정이 남는다.
- 화면 밖의 EPERM은 고치지 않는다. 돌아오면 바로 다시 시도할 뿐이다.
- 작은 표에서 `CompletedAbsent`로 끝난 조회는 릴레이에 묻지 않는다(U2, 2026-12-03). 2절의 첫 조회처럼 노드 하나만 `NoValues`로 답해도 조회는 끝난 것이다. 그래서 릴레이만 가진 packet(릴레이로 게시한 내 레코드, 또는 초대한 쪽의 레코드)은 DHT 표가 나아질 때까지 보이지 않는다. 그동안 시도는 확인되지 않은 채로 남고 빠른 일정으로 다시 한다(2026-12-03 설계자 판단, 사용자 결정 U2의 결과).
- 릴레이 호출에 마감 시각을 넘기지 않는다. 일부만 답하는 느린 DHT에서 DHT 호출의 실패 시간과 릴레이의 8초를 더하면 `service()`의 10초를 넘을 수 있다. 그러면 릴레이가 `Found`를 주어도 호출 전체가 끊겨 버려진다. 결과는 다음 시도로 미뤄질 뿐이다(2026-12-03 설계자 판단).
