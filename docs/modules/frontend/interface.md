# 프론트엔드 제어 인터페이스 (frontend/interface.md)

> **연관 문서:** 웹 대시보드, 트레이, CLI의 역할 분담은 [개요 문서 (overview.md)](./overview.md)를 참고한다. 데몬 쪽 기동·종료 순서와 휴지통 복원 엔진은 [daemon/interface.md](../daemon/interface.md) §6·§7, 상태 폴더의 파일 형식은 [data-spec.md](../../data-spec.md) §5에 있다.
>
> **v2 (M4, 2026-12-06):** "같은 경로의 콘텐츠 협상"을 버리고 JSON API와 화면 경로를 나눴다. 인증·세션·발견 파일·보안 헤더를 정하고, 결재 응답·동작표·일괄 복원·오류 형식을 고정했다. 결정 근거는 [plans/M4.md](../../plans/M4.md) W1~W8.

## 1. 설계 목적과 경로 구분
`meari daemon`이 `127.0.0.1`에 여는 HTTP 서버의 입출력을 고정한다. DTO는 `meari-core::api`에 있다.

* **두 갈래의 경로:** 같은 경로에서 형식을 고르지 않는다.
  * **JSON API (`/api/v1/...`):** 트레이, `meari dashboard`, 스크립트가 쓴다. 토큰 헤더로 인증한다(§3②). 요청·응답 본문은 JSON이다.
  * **화면 (`/`, `/vaults/...`, `/inbox/...`, `/login`, `/logout`, `/assets/...`):** 브라우저가 쓴다. 세션 쿠키로 인증한다(§3③). HTML 페이지와 HTMX 조각을 준다.
* **CLI와의 관계 (W4):**
  * CLI 명령(`status`, `inbox`, `vault`, `trash`)은 지금처럼 `state.db`와 엔진을 직접 쓴다. 데몬이 꺼져 있어도 동작해야 하기 때문이다.
    * 예외는 `vault remove`(M6), 그리고 데몬이 켜져 있을 때의 `vault exclude <id> add|remove|default-filter`와 `inbox exclude <id>`(M7)다. 데몬이 켜져 있으면 감시자 캐시 갱신과 라운드 깨우기를 함께 처리하도록 API를 부르고, 꺼져 있으면 DB를 직접 고친다.
  * HTTP를 부르는 CLI 명령은 `meari dashboard`(§8①), 데몬이 켜져 있을 때의 `meari vault remove`(§5②), `meari vault exclude` 쓰기(§5②), `meari inbox exclude`(§7②)다.
  * **규칙은 한 벌만 둔다:** 아래 규칙은 `meari` 크레이트 안의 공용 함수로 두고 CLI와 HTTP 처리기가 같이 부른다.
    * `available_actions` 도출(§7①의 표)
    * 결재·확인의 오류 매핑(§7②의 표)
    * 볼트 등록 검증(§5②)
    * 원격 볼트 목록 만들기(§5②, M6). CLI `meari vault remote`는 데몬을 거치지 않고 같은 함수로 직접 나열한다.
    * 사용자 제외 규칙 검증·정규화 및 보류 경로 → 규칙 변환(§5②·§7②, M7).
* **목록이 보여 주는 것:** 디렉터리 목록과 검색은 이 기기의 Base(마지막으로 원격과 합의한 항목, daemon §2 3번)만 보여 준다. 아직 올리지 않은 로컬 새 파일은 나오지 않는다. 엔진은 `Conflict`·`Blocked` 상태를 기록하지 않으므로 `status`는 사실상 늘 `synced`다.
* **화면 언어:** 영어로 시작한다(CLI와 같음). 다국어는 나중이다.

---

## 2. 서버 수명과 발견

### ① 기동·종료 순서
* **기동 (반드시 이 순서):** 데몬 잠금 → 남은 `http.json` 지우기 → 결재 요청 지우기 → 토큰 준비 → 포트 바인딩 → 발견 파일 쓰기 → 볼트 루프와 HTTP 서비스 시작.
  * 두 번째 데몬은 잠금에서 "이미 실행 중"으로 끝나고, 첫 데몬의 `http.json`을 건드리지 않는다.
  * 잠금 뒤 단계가 실패하면 종료 코드 1이다. 발견 파일은 남기지 않고, 잠금은 풀린다.
* **종료:** 신호(또는 `POST /api/v1/shutdown`) → 새 연결 접수 중단 → 진행 중인 요청과 복원 작업, 볼트 루프를 종료 유예(30초) 하나로 묶어 기다림 → `http.json` 삭제 → 잠금 해제.
  * 종료 신호 뒤에 도착한 쓰기 요청(POST·DELETE, `shutdown` 제외)은 `503 unavailable`이다. 읽기 요청은 연결이 남아 있는 동안 처리한다.
* 자세한 계약은 daemon/interface.md §6 "HTTP 계층과 조립"이다.

### ② 바인딩
* `127.0.0.1`에만 연다. IPv6 루프백(`[::1]`)과 외부 인터페이스는 열지 않는다.
* HTTP/1.1만 쓴다(HTTP/2를 켜지 않는다). 그래서 모든 요청에 `Host`가 있다.
* 포트는 기본 `47700`(`meari_core::api::DEFAULT_HTTP_PORT`)이고 `meari daemon --http-port <N>`으로 바꾼다.
  * `0`이면 OS가 고르고, 발견 파일에 실제 포트를 쓴다(시험용).
  * 그 밖에는 1024~65535만 받는다. `Host` 검사가 포트를 요구하므로(§3①) 브라우저가 포트를 빼는 80번은 쓸 수 없다.

### ③ 발견 파일 `http.json`
* 형식은 `HttpDiscovery { port, pid, started_at_ms }`다. 파일 규칙은 data-spec §5다.
* **클라이언트(CLI·트레이)의 절차:**
  1. 상태 폴더의 `http.json`을 읽는다. 없으면 "데몬 꺼짐"이다.
  2. 데몬 잠금으로 데몬이 실제로 도는지 본다(`daemon_running`). 잠금이 풀려 있으면 남은 파일이므로 "데몬 꺼짐"이고, 그 포트로 토큰을 보내지 않는다.
  3. `http.json`을 다시 읽어 1과 같을 때만 넘어간다. 없거나 다르면 1부터 다시 한다(데몬이 막 뜨는 중이다).
  4. 토큰 헤더를 붙여 `127.0.0.1:<port>`로 요청한다. 프록시 설정은 쓰지 않는다.
  5. 연결 오류가 나면 1부터 다시 하기 전까지 토큰을 보내지 않는다.
  * 2·3의 이유: 남은 파일의 포트를 다른 프로세스가 차지했을 때 토큰을 넘기지 않으려는 것이다. 새 데몬은 잠금을 얻자마자 남은 파일을 지우므로(daemon §6), 3까지 하면 남는 창이 거의 없다.

### ④ 토큰 `api.token`
* 무작위 32바이트를 소문자 16진수 64자로 쓴 값이다. 데몬이 처음 뜰 때 만들고, 파일 규칙(권한 포함)은 data-spec §5다.
* 값은 `Debug`를 가린 뉴타입으로 들고, 로그·오류 문구·응답에 남기지 않는다(engineering-rules §5.1).
* 비교는 길이가 같을 때 모든 바이트를 훑는 상수 시간 비교다(직접 쓴다. 새 의존성 없음).
* 교체는 파일을 지우고 데몬을 다시 켜는 것으로 한다.

---

## 3. 요청 검사와 보안 헤더

### ① 모든 요청: `Host`
* `Host` 헤더가 정확히 하나이고, 값이 정확히 `127.0.0.1:<실제 포트>` 또는 `localhost:<실제 포트>`여야 한다. 바이트 단위로 비교한다.
* 아니면 `403 forbidden`이다. 없음, 둘 이상, 포트 다름, 포트 생략, `127.0.0.1.evil:<포트>`, `[::1]:<포트>`가 모두 여기에 걸린다.
* DNS 리바인딩을 막으려는 것이다. 정적 파일(`/assets/...`)도 검사한다.
* `Host` 헤더만 본다. 요청 URI의 authority(절대 형식 URI)와 `X-Forwarded-Host`·`Forwarded` 같은 헤더는 보지 않는다. 리바인딩한 페이지는 같은 출처라 이런 헤더를 사전 요청 없이 붙일 수 있기 때문이다.

### ② JSON API: 토큰
* **검사 순서:** `Host` → 토큰 → 종료 뒤 쓰기 요청이면 `503`(§2①) → 경로·메서드.
  * 503을 경로 판정 앞에 두므로 종료 뒤에는 없는 경로로 보낸 쓰기 요청도 `503`이다. 인증 전에는 종료 상태를 알려 주지 않는다.
  * 토큰이 없거나 틀리면, 경로가 있든 없든 메서드가 맞든 틀리든 `401 unauthorized`다. 인증 전에는 어떤 경로가 있는지 알려 주지 않는다.
  * 인증 뒤 없는 경로는 `404 not_found`, 메서드가 틀리면 `405 method_not_allowed`다. 이 기본 응답도 `ApiError` 본문과 §3④의 헤더를 단다.
  * 구현 주의(axum): 토큰 검사를 `route_layer`에 걸면 경로 판정이 먼저 돌아 없는 경로가 `404`가 된다. `/api/v1` 전체를 감싸는 층에 건다. `nest`와 fallback이 겹치는 방식은 계약 테스트로 확인한다.
* `X-Meari-Token` 헤더(`meari_core::api::TOKEN_HEADER`)만 본다.
  * 쿼리 문자열의 토큰은 무시한다.
  * 세션 쿠키로는 JSON API를 쓸 수 없다. 코드 발급(`/api/v1/session/code`)도 마찬가지다.

### ③ 화면: 세션과 쓰기 요청
* **검사 순서:** `Host`(403) → `/assets/...`·`/login`은 여기서 바로 처리 → 세션(401) → 쓰기 요청이면 `HX-Request`·`Origin`(403) → 종료 뒤 쓰기 요청이면 `503` → 경로·메서드(404·405).
  * 쓰기 검사는 경로 판정 앞이다. 세션은 있고 `Origin`이 없는 없는 경로로의 `POST`는 `403`이다.
* **세션:** 화면 경로는 세션 쿠키가 있어야 한다(`/login`과 `/assets/...` 제외).
  * 세션이 없거나 만료됐으면 `401`이다.
    * 보통 요청이면 로그인 안내 페이지다. 안내 문구는 "이 컴퓨터에서 `meari dashboard`를 실행하라"이고, 동작을 일으키는 링크는 없다.
    * HTMX 요청(`HX-Request: true`)이면 조각 자리에 안내 페이지를 끼우지 않도록 `HX-Refresh: true`를 함께 준다. 페이지 전체가 다시 읽혀 안내 페이지가 된다. 오류 응답에서도 HTMX가 이 헤더를 따르는지는 M4-d에서 확인한다.
* **읽기(GET):** 화면의 GET 경로는 부작용이 없다(`/login` 제외).
* **쓰기(POST):** 세션에 더해 아래를 모두 요구한다. 어긋나면 `403`이다.
  * `HX-Request: true` 헤더
  * `Origin`이 `http://` + 요청의 `Host`와 정확히 같음. `Origin`이 없거나 `null`이면 거부한다.
* 세션이 있는 쓰기 경로에 GET이면 `405`다.
* **무엇이 막는가:**
  * 같은 PC 다른 포트의 루프백 페이지는 "같은 사이트"라 `SameSite`가 막지 못한다.
  * 막는 것은 `Origin` 일치 검사, 그리고 사용자 정의 헤더(`HX-Request`) 때문에 생기는 CORS 사전 요청이다.
  * CORS 응답 헤더(`Access-Control-*`)는 어떤 경로에서도 내지 않는다.

### ④ 응답 헤더 (모든 응답)
| 헤더 | 값 | 이유 |
|---|---|---|
| `Content-Security-Policy` | `default-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'` | 인라인 스크립트·스타일 금지, 클릭재킹 방지 |
| `X-Frame-Options` | `DENY` | 오래된 브라우저의 클릭재킹 방지 |
| `Cache-Control` | `no-store` | 볼트 내용이 디스크 캐시에 남지 않게 |
| `Referrer-Policy` | `no-referrer` | 경로가 담긴 주소를 밖으로 보내지 않게 |
| `X-Content-Type-Options` | `nosniff` | 형식 추측 금지 |

* 클릭재킹을 따로 막는 이유: 같은 출처의 iframe 안 HTMX 요청은 `HX-Request`·`Origin` 검사를 통과하기 때문이다.
* CSP 때문에 화면은 인라인 `<script>`·`<style>`·`style=""` 속성을 쓰지 않는다. 스크립트와 CSS는 `/assets`에서만 받는다.

### ⑤ 브라우저 로그인 (일회용 코드)과 세션
1. CLI(`meari dashboard`)나 트레이가 토큰 헤더로 `POST /api/v1/session/code`를 부른다(§8①).
2. 데몬은 60초 동안 한 번만 쓸 수 있는 코드를 준다.
3. 브라우저로 `http://127.0.0.1:<포트>/login?code=<코드>`를 연다. 주소는 늘 `127.0.0.1`이다(`localhost`와 쿠키가 갈리지 않게).
4. 데몬은 세션 쿠키를 주고 `303`으로 `/`에 넘긴다. 주소창에서 코드가 지워진다.
* **`/login` 규칙:**
  * `GET`일 때만 코드를 쓴다. `HEAD`를 포함한 다른 메서드는 `405`다. axum의 `get()` 경로는 `HEAD`에도 같은 처리기를 돌리므로(M4-0에서 확인) 따로 막아야 한다. 코드가 `HEAD`에 소모되지 않게 하려는 것이다.
  * 코드가 없거나, 모르거나, 썼거나, 60초가 지났으면 `403`과 "로그인 링크가 만료됐다. `meari dashboard`를 다시 실행하라"는 페이지다. 쿠키는 주지 않는다.
  * 이미 세션이 있어도 코드가 맞으면 새 세션을 준다.
* **코드:** 무작위 32바이트(16진수 64자). 남아 있는 코드는 최대 16개이고, 17번째를 만들면 가장 오래된 코드를 버린다.
  * 만든 뒤 60초가 되는 순간부터 만료다(`지금 >= 만든 시각 + 60초`).
* **쿠키:** `meari_session_<포트>=<세션 id>; HttpOnly; SameSite=Strict; Path=/`. `Max-Age`가 없으므로 브라우저를 닫으면 사라진다. 평문 HTTP라 `Secure`는 붙이지 않는다.
  * 이름의 포트가 데몬의 포트와 다른 쿠키는 보지 않는다.
  * 같은 이름의 쿠키가 여럿 오면 그중 하나라도 유효한 세션이면 통과한다. 다른 루프백 서버가 같은 이름의 쿠키를 긴 `Path`로 심으면 브라우저가 그것을 먼저 보내므로(RFC 6265 §5.4), 첫 값만 보면 대시보드가 계속 `401`이 된다.
  * 로그인은 요청에 실려 온 세션 id를 다시 쓰지 않고 늘 새 id를 만든다(세션 고정 방지).
* **세션:**
  * id는 무작위 32바이트(16진수 64자)이고 데몬 메모리에만 있다. 데몬이 다시 켜지면 모두 사라진다.
  * 유휴 30분이 지나면 만료된다. 화면 요청마다 유휴 시계를 다시 센다.
  * 만든 뒤 12시간이 지나면 요청이 와도 만료된다.
  * 최대 16개다. 17번째를 만들면 가장 오래 쓰지 않은 세션을 버린다.
  * 만료는 경계를 포함한다(`지금 >= 마지막 사용 + 30분` 또는 `지금 >= 만든 시각 + 12시간`).
  * 코드와 세션의 "가장 오래된 것"은 시각이 아니라 만든 순서·쓴 순서의 순번으로 가린다. 같은 시각에 여럿을 만들어도 순서가 정해진다.
* **로그아웃:** `POST /logout`(쓰기 규칙 적용). 세션을 지우고 같은 이름의 쿠키를 `Max-Age=0`으로 내려 보낸 뒤 `200`과 `HX-Redirect: /`를 준다. 다른 세션은 그대로다.
* **토큰을 주소에 넣지 않는 이유:** 브라우저 기록에 남기 때문이다.

### ⑥ 남는 위험 (사용자가 받아들임, 2026-12-06)
1. **쿠키는 포트를 가리지 않는다(RFC 6265 §8.5).** 브라우저가 같은 PC의 다른 루프백 서버(다른 OS 사용자가 연 것 포함)에 접속하면 세션 쿠키가 그 서버로 간다. 그 서버는 이를 재사용할 수 있다. 유휴·최대 수명과 로그아웃으로 줄인다. 근본 대책(출처 범위 저장소 + 헤더)은 미룬다.
2. **Linux 다중 사용자:** 브라우저를 띄우는 명령줄에 로그인 코드가 실려 다른 사용자가 `/proc`로 볼 수 있다. 60초 일회용이라 위험이 낮다.
3. **Windows 상태 폴더 위치:** 상태 폴더를 사용자 프로필 밖(예: `D:\`)에 두면 다른 사용자가 `api.token`을 읽을 수 있다. `unsafe` 금지라 접근 권한을 직접 걸 수 없으니 usage.md에 경고한다.

* **SSH 터널(Linux 서버):** 로컬 쪽 포트를 원래 포트와 같게 맞춰야 `Host`·`Origin` 검사를 통과한다(`ssh -L 47700:127.0.0.1:47700`).

---

## 4. 오류 형식

### ① JSON API
`/api/v1` 경로의 모든 오류는 아래 본문(`ApiError`)과 표의 상태 코드다. 요청 본문이나 쿼리를 해석하지 못하면(형식 오류, 잘못된 `Content-Type` 포함) `400 bad_request`다. 요청 본문은 4 MiB까지 받고, 넘으면 역시 `400`이다(axum 기본 2 MiB의 `413`을 바꾼다. 1,000개 복원 요청이 들어가는 크기다). 경로 매개변수를 해석하지 못해도(이슈 번호가 정수가 아니거나 i64 범위를 넘음) `400`이다. 처리 순서는 해석(400) → 입력 검증(400) → 조회(404) → 처리다.

```json
{ "error": "issue_closed", "message": "issue #14 is already closed (superseded)", "replaced_by": 17 }
```

| 상태 | `error` (`ApiErrorCode`) | 언제 |
|---|---|---|
| 400 | `bad_request` | 본문·쿼리 해석 실패, 잘못된 볼트 id·경로·`dir`·제외 규칙, 볼트당 제외 규칙 500개 상한 초과(M7), 빈 검색어, 복원 항목 0개나 1,000개 초과 |
| 401 | `unauthorized` | 토큰 없음·틀림 |
| 403 | `forbidden` | `Host` 검사 실패 |
| 404 | `not_found` | 없는 경로, 등록되지 않은 볼트, 없는 이슈, 없는 폴더 |
| 405 | `method_not_allowed` | 경로는 있지만 메서드가 다름 |
| 409 | `issue_closed` | 닫힌 이슈를 결재·확인함. 대체된 보류 이슈면 `replaced_by`에 지금 열린 보류 이슈 번호 |
| 409 | `action_not_allowed` | 그 이슈 종류에 허용되지 않은 동작 |
| 409 | `vault_conflict` | 같은 볼트 id가 있거나 경로가 다른 볼트와 겹침 |
| 409 | `remote_mismatch` | 볼트에 등록된 원격이 데몬의 원격 설정과 다름 |
| 500 | `internal` | 상태 DB 오류, 장부 해석 오류, 원격 저장소 인증 실패(`Unauthorized`, 다시 해도 안 됨), 그 밖의 내부 오류 |
| 501 | `not_implemented` | 미룬 경로. M6에서 미룬 경로를 모두 구현해 지금은 쓰는 곳이 없다 |
| 503 | `unavailable` | 그 밖의 원격 저장소 오류·커밋 경합·종료로 인한 복원 취소(다시 시도), 종료 신호 뒤의 쓰기 요청, Setup-only 모드에서 동기화 의존 API 호출, 끝내지 못한 볼트 해제(M6: 루프가 30초 안에 멈추지 않음, 볼트 잠금 바쁨, 같은 볼트의 해제가 진행 중) |

* `replaced_by`는 `issue_closed`에서만 값이 있고, 그 밖에는 `null`이다.
* 상태 코드는 `ApiErrorCode::http_status`가 정한다.
* `message`는 사람이 읽는 영어 문장이다. 토큰·세션 id·코드를 담지 않는다.

### ② 화면
* 페이지 요청의 오류는 같은 상태 코드의 오류 페이지다.
* HTMX 요청의 오류는 같은 상태 코드의 오류 조각이다. 화면의 HTMX 설정이 4xx·5xx 응답도 바꿔 끼우게 한다(§9②).

---

## 5. 상태·볼트

### ① 상태: `GET /api/v1/status`
* **출력 (`DaemonStatusResponse`):**
  ```json
  {
    "daemon_state": "setup_required | idle | syncing | attention_required",
    "unresolved_issue_count": 2,
    "latest_issue_id": 17,
    "active_transfers": { "uploading": 0, "downloading": 3 },
    "vaults": [
      {
        "vault_id": "papers",
        "local_path": "D:\\Workspace\\Papers",
        "state": "synced | syncing | hold",
        "last_synced_at_ms": 1763885000000,
        "last_error": null,
        "watch_error": null,
        "hold_issue_id": null
      }
    ]
  }
  ```
* **볼트 하나 (`VaultStatusDto`):**
  * `state`: DB가 `hold`면 `hold`다. 아니면 그 볼트의 라운드 잠금이 잡혀 있을 때 `syncing`(`vault_locked`, daemon §6 "잠금"), 그 밖에는 `synced`다.
  * `hold_issue_id`: 그 볼트의 열린 `mass_change_hold` 이슈 번호다.
  * 나머지는 `vaults` 행 그대로다. 순서는 `vault_id` 오름차순이다.
* **이슈 수와 번호:**
  * `unresolved_issue_count`: 열린 이슈 수.
  * `latest_issue_id`: 지금까지 발급된 가장 큰 이슈 번호다. 볼트 해제로 그 이슈가 지워져도 내려가지 않는다(M6, daemon §2 "이슈 번호"). 이슈가 한 번도 없었으면 `null`이다. 이슈 번호는 재사용되지 않고, 이미 열린 같은 이슈를 다시 감지해도 번호를 쓰지 않는다. 그래서 트레이는 이전 값과의 차이로 새 이슈 수를 센다.
  * 두 값은 `IssueInbox::issue_counts`로 구한다(M5). 한 문장으로 읽으므로 같은 순간의 값이다. 닫힌 이슈를 모두 읽지 않는다.
  * 볼트의 `hold_issue_id`는 열린 이슈(`list_issues(false)`)에서 찾는다(M5).
* **`active_transfers`:** 모든 볼트를 합친, 지금 전송 허가를 쥔 올리기·받기 수다(daemon §5 `TransferLimits::active`).
* **`daemon_state`:** 위에서부터 처음 맞는 것이다.
  0. `setup_required`: `meari daemon --allow-setup`이 원격·기기 설정 누락으로 Setup-only 모드에 머무는 중이다. 이때 `vaults`는 빈 배열, `unresolved_issue_count`는 `0`, `active_transfers`는 `{ 0, 0 }`이며, `latest_issue_id`는 트레이 알림 기준선 보존을 위해 `state.db`의 실제 `inbox.issue_counts()?.latest_issue_id`를 그대로 반환한다.
  1. `attention_required`: 열린 이슈가 있거나 `hold`인 볼트가 있다. 사람이 결재하거나 확인할 일이 있다는 뜻이다.
  2. `syncing`: `syncing`인 볼트가 있거나 전송이 하나라도 있다.
  3. `idle`: 그 밖.
  * `last_error`·`watch_error`는 `daemon_state`를 바꾸지 않는다. 오류는 데몬이 스스로 다시 시도하고, 일시 오류까지 "주의"로 치면 오프라인 노트북이 내내 주의 아이콘이 된다. 두 값은 볼트 항목에 있으므로 화면과 트레이 툴팁이 따로 보여 준다.

### ② 볼트 목록, 연결, 해제
* **목록:** `GET /api/v1/vaults` → `VaultListResponse { vaults }`. 항목은 ①과 같은 `VaultStatusDto`다.
* **연결:** `POST /api/v1/vaults`
  * **입력 (`ConnectVaultRequest`):** `{ "vault_id": "papers", "local_path": "D:\\Workspace\\Papers", "use_default_filter": true }`
  * **검증(CLI `vault add`와 같은 함수):**
    1. 볼트 id 문자 집합(`[a-z0-9_-]`)과 길이.
    2. 로컬 경로: 입력이 절대 경로이고(`Path::is_absolute`. Windows의 `C:foo`·`\foo`는 아니다), 있는 폴더, 정규화, UTF-8. 절대 경로 요구는 HTTP만이다. 데몬의 작업 폴더는 클라이언트와 상관없기 때문이다. CLI `vault add`는 상대 경로를 셸 위치 기준으로 받는다.
    3. 상태 폴더가 볼트 안에 있지 않음.
    4. 데몬의 원격 설정과 `use_default_filter`로 `register_vault_with_filter`(한 트랜잭션, M7에서 `use_default_filter: false` 허용). `VaultAlreadyExists`·`OverlappingVaultPath`는 `409 vault_conflict`, `InvalidVaultPath`는 `400`이다.
    * 1~3의 실패는 `400 bad_request`다.
  * **출력:** `201`과 새 볼트의 `VaultStatusDto`.
  * 감독자가 다음 볼트 목록 읽기(5초 안)에 그 볼트의 루프를 띄운다. (최초부터 제외해야 하는 경로가 있으면 데몬이 꺼진 상태에서 등록·규칙 추가 뒤 띄우거나, 등록 전 폴더 정리를 권장한다.)
* **원격 볼트 목록 (M6):** `GET /api/v1/remote-vaults` → `RemoteVaultListResponse { vaults }`. 결정 근거는 plans/M6.md Y1.
  * 데몬의 원격에서 `list("vaults/")`를 끝까지 나열한다. 장부 키(`parse_manifest_object_key`가 볼트 id를 돌려주는 키)만 고르고, 그 밖의 키(예약 키 `vaults/index.json` 포함)는 조용히 건너뛴다. 장부 내용은 읽지 않는다.
  * **항목 (`RemoteVaultDto`):** `vault_id`, `manifest_size`와 `last_modified_ms`(나열 결과 그대로), `local_path`. `local_path`는 같은 id의 볼트가 이 기기에 **데몬의 원격으로** 등록돼 있을 때만 있다. 다른 원격으로 등록돼 있으면 `null`이고, 그 id로 연결하면 `409 vault_conflict`다.
  * **정렬:** `vault_id` 오름차순.
  * **오류:** 원격 인증 실패(`Unauthorized`)는 `500 internal`, 그 밖의 원격 오류는 `503 unavailable`이다(§4①, 다른 원격 조회와 같음).
  * 요청마다 나열하고 캐시하지 않는다. 장부를 읽지 않으므로 휴지통 장부 읽기의 세마포어(daemon §6 "HTTP 계층과 조립")와 상관없다.
* **해제 (M6):** `DELETE /api/v1/vaults/{vault_id}`. 결정 근거는 plans/M6.md Y2·Y3.
  * 이 기기의 등록만 지운다: 볼트 행과, 외래 키로 함께 지워지는 항목·이슈·막힌 경로(data-spec §3). 로컬 폴더의 파일과 원격 장부·블롭은 건드리지 않는다. 로컬 폴더가 이미 없어도 된다.
  * 처리기는 해제를 감독자에게 맡기고 결과를 기다린다. 순서는 daemon §6 "볼트 해제"다. 처리기가 DB 행을 직접 지우지 않는다.
  * **출력:** `204`(본문 없음).
  * **오류:** 볼트 id 문자 집합·길이 위반은 `400`, 등록되지 않은 볼트는 `404`다. 루프가 30초 안에 멈추지 않음·볼트 잠금 바쁨(다른 프로세스)·같은 볼트의 해제가 진행 중·데몬 종료 중이면 `503 unavailable`이고 행은 그대로다. 상태 DB 오류는 `500`이다.
  * **CLI `meari vault remove <id>`:**
    * 데몬이 켜져 있으면(데몬 잠금) 발견 파일로 이 경로를 부른다. HTTP 시한은 60초다(감독자의 해제 대기 30초에 잠금·임시 파일 정리·SQLite 대기가 더해지므로, M6-b). 시간 초과 문구는 `meari vault list`로 확인하라고 안내한다.
    * 데몬 잠금이 잡혀 있는데 발견 파일이 없거나(기동·종료 사이) API에 닿지 못하면, 지우지 않고 종료 코드 1이다.
    * 데몬이 꺼져 있으면 daemon §6 "볼트 해제"의 4번(잠금, 임시 파일 정리, 행 삭제)을 직접 한다.
* **볼트별 제외 규칙 (M7):** 결정 근거는 plans/M7.md W1~W7.
  * **조회:** `GET /api/v1/vaults/{vault_id}/exclusions` (`.head(method_not_allowed)` 명시) → `200 VaultExclusionsResponse { vault_id, use_default_filter, rules }` (`rules`는 사전순 정렬). 미등록 볼트는 `404`.
  * **원자적 단건 변경 (TOCTOU 방지를 위해 URL 경로 인자 대신 JSON 본문 사용):**
    * `POST /api/v1/vaults/{vault_id}/exclusions/add`: 본문 `ExclusionPatternRequest { pattern }` → 규칙 검증·정규화 후 추가(이미 있으면 500개 상한에서도 멱등 성공) → 감시자 캐시 갱신 + 해당 볼트 즉시 라운드 깨우기 → `200 VaultExclusionsResponse`.
    * `POST /api/v1/vaults/{vault_id}/exclusions/remove`: 본문 `ExclusionPatternRequest { pattern }` → 규칙 검증·정규화 후 제거(없어도 멱등 성공, 재합류 대상 `local_hash` 무효화) → 감시자 캐시 갱신 + 즉시 라운드 깨우기 → `200 VaultExclusionsResponse`.
    * `POST /api/v1/vaults/{vault_id}/exclusions/default-filter`: 본문 `DefaultFilterRequest { use_default_filter }` → `filter_preset` 갱신(`false`로 바꿀 때 `local_hash` 무효화) → 감시자 캐시 갱신 + 즉시 라운드 깨우기 → `200 VaultExclusionsResponse`.
    * **오류:** 잘못된 규칙·500개 상한 초과 `400 bad_request`, 미등록 볼트 `404 not_found`, 상태 DB 오류 `500 internal`.
  * **CLI `meari vault exclude <id>`:**
    * 읽기(`meari vault exclude <id>`): 항상 `state.db`를 직접 읽는다(원격 설정 불필요).
    * 쓰기(`add <pattern>`, `remove <pattern>`, `default-filter <on|off>`): `discover`로 데몬이 켜져 있으면 위 API를 호출하고, `discover` 실패인데 `daemon_running`이면 기동·종료 과도기 오류로 종료 코드 1이며, 데몬이 꺼져 있으면 `state.db`를 직접 수정한다(원격 설정 불필요).

---

## 6. 탐색·검색·휴지통

### 공통
* **경로의 볼트 id:** 등록되지 않았으면 `404`다. 문자 집합은 검사하지 않는다(§4 표의 "잘못된 볼트 id → 400"은 연결 본문의 id다).
* **`dir` 쿼리:** 볼트 기준 상대 경로이고 구분자는 `/`다. 생략하거나 `""`이면 루트다.
  * 앞뒤 `/`, 빈 구성 요소, `.`·`..` 구성 요소가 있거나 `\`가 들어 있으면 `400`이다.
  * `\`를 막는 이유: 이식 가능한 이름(`meari-core::names`)에는 `\`가 없으므로, `\`는 다른 구분자를 쓴 실수다. CLI `meari trash`의 `--dir`와 복원 경로도 같은 규칙이다(2026-12-06 사용자 결정).
* **시각:** `mtime_ms`는 `mtime_ns`를 1,000,000으로 내림 나눗셈(`div_euclid`)한 값이다.
* **`hash_short`:** 해시 다이제스트의 앞 4바이트를 소문자 16진수 8자로 쓴 것이다. 폴더는 `null`이다.

### ① 직속 디렉터리 목록 (`Index of /...`)
* **입력:** `GET /api/v1/vaults/{vault_id}/entries?dir=2026/papers`
* 루트가 아닌 `dir`이 인덱스에 폴더로 없으면 `404`다.
* **출력 (`DirListingResponse`):**
  ```json
  {
    "vault_id": "papers",
    "current_dir": "2026/papers",
    "parent_dir": "2026",
    "items": [
      { "name": "figures", "is_dir": true, "status": "synced", "hash_short": null, "size": 0, "mtime_ms": 1763880000000 },
      { "name": "draft.pdf", "is_dir": false, "status": "synced", "hash_short": "a1b2c3d4", "size": 4404019, "mtime_ms": 1763884000000 }
    ]
  }
  ```
  * `parent_dir`은 루트면 `null`, 맨 위 폴더면 `""`다.
  * `items`는 `list_dir` 순서(폴더 먼저, 이름순)다.

### ② 이름 검색
* **입력:** `GET /api/v1/vaults/{vault_id}/search?q=draft&limit=50`
  * `q`는 앞뒤 공백을 뺀 값이고, 비면 `400`이다.
  * `limit`은 기본 50이고, 서버가 1~500으로 자른다. 음이 아닌 정수가 아니면 `400`이다.
* **출력 (`SearchResponse`):** `{ "vault_id", "query", "items": [SearchEntryDto], "truncated" }`
  * `truncated`는 `limit`보다 많이 맞았는지다. 서버는 `limit + 1`개를 찾아 판단한다.

### ③ 휴지통 목록
* **입력:** `GET /api/v1/vaults/{vault_id}/trash?dir=2026&limit=200`
  * 원격 장부를 읽는다(`SyncEngine::list_trash`, daemon §7). 요청마다 장부 `GET` 한 번이다.
  * `dir`은 원래 위치가 `dir`이거나 그 아래인 항목만 고른다. 휴지통에는 지워진 폴더가 따로 없고 파일만 있으므로 트리가 아니라 거르기다.
    * 구성 요소 단위로, 바이트 그대로(대소문자 구분) 비교한다. `original_parent == dir`이거나 `original_parent`가 `dir + "/"`로 시작하면 맞다. 그래서 `2026`은 `20261`과 맞지 않는다.
  * HTTP 계층은 휴지통 목록과 복원을 한 번에 하나만 돌린다(daemon §6 "HTTP 계층과 조립").
  * `limit`은 기본 200이고, 서버가 1~1,000으로 자른다. GC가 없어 휴지통이 계속 커지기 때문이다. 음이 아닌 정수가 아니면 `400`이다(CLI `trash list --limit`은 범위 밖을 사용법 오류로 거부한다).
* **출력 (`TrashListResponse`):**
  ```json
  {
    "vault_id": "papers",
    "dir": "2026",
    "total_count": 5120,
    "total_bytes": 734003200,
    "matched_count": 31,
    "items": [
      { "original_parent": "2026/papers", "original_name": "old.pdf", "hash_short": "9f8e7d6c", "size": 18840, "deleted_at_ms": 1763800000000 }
    ]
  }
  ```
  * `total_count`·`total_bytes`는 휴지통 전체, `matched_count`는 `dir`에 맞은 수다.
  * `items`는 최근에 지운 것부터(`deleted_at_ms` 내림차순, 같으면 `original_parent`·`original_name` 오름차순) 최대 `limit`개다.
* **오류:** 등록된 원격이 다르면 `409 remote_mismatch`, 원격 저장소 오류는 `503`(인증 실패는 `500`), 장부 해석 오류는 `500`이다.

### ④ 휴지통 복원 (일괄)
* **입력:** `POST /api/v1/vaults/{vault_id}/trash/restore`
  ```json
  { "items": [ { "original_parent": "2026/papers", "original_name": "old.pdf", "deleted_at_ms": 1763800000000 } ] }
  ```
  * 항목은 1~1,000개다. 아니면 `400`이다.
  * 휴지통 항목은 `(original_parent, original_name, deleted_at_ms)`로 가린다(data-spec §4②).
* **출력 (`RestoreTrashResponse`):** 요청 순서대로 항목마다 결과 하나다.
  ```json
  {
    "vault_id": "papers",
    "results": [
      { "item": { "original_parent": "2026/papers", "original_name": "old.pdf", "deleted_at_ms": 1763800000000 },
        "status": "restored", "path": "2026/papers/old (restored).pdf" }
    ]
  }
  ```
  | `status` | 뜻 | `path` |
  |---|---|---|
  | `restored` | 장부에 되살렸다 | 되살린 경로(원래 이름 또는 `(restored)` 사본 이름) |
  | `already_present` | 같은 내용이 이미 그 자리에 있어 아무것도 하지 않았다 | 그 내용이 있는 경로 |
  | `not_found` | 그런 휴지통 항목이 없다(이미 복원됨 포함) | `null` |
  | `restore_path_blocked` | 조상 경로가 파일이거나 대소문자만 다른 이름이다 | 막은 조상 경로 |
  | `blob_missing` | 원격에 블롭이 없다 | `null` |
* **규칙:** 판정·이름·커밋은 daemon §7이다. 요약:
  * 성공한 항목만 모아 장부를 한 번 커밋한다. 하나도 없으면 커밋하지 않는다.
  * 같은 원래 위치의 서로 다른 항목이 여럿이면 요청 순서대로 판정한다. 첫 번째는 원래 이름이 되고, 두 번째는 `old (restored).pdf`가 된다. 두 번째가 첫 번째와 같은 내용이면 `already_present`다.
  * 로컬 파일과 인덱스는 건드리지 않는다. 다음 라운드가 원격에만 있는 항목으로 보고 받는다.
* **처리기:**
  * 복원을 데몬의 작업 추적기에 `spawn`한 뒤 기다린다. 취소 토큰은 데몬의 종료 토큰이다. 클라이언트가 끊겨도 커밋 구간이 끊기지 않는다. 종료 때는 유예 안에서 끝나기를 기다린다.
  * `restored`가 하나라도 있으면 그 볼트의 장부 폴링을 바로 깨운다(`PollRequests::request`, daemon §6). 깨우기도 띄운 작업 안에서 하므로 클라이언트가 끊겨도 일어난다.
  * 띄운 작업은 휴지통 목록·복원의 세마포어(daemon §6 "휴지통 장부 읽기")를 기다리는 동안 종료 신호가 오면 엔진을 부르지 않고 `503`(`Cancelled`)으로 끝난다. 앞선 복원이 커밋 중이어도 줄 선 작업이 종료 유예를 붙잡지 않게 하려는 것이다.
* **오류:** 요청 전체가 실패하면 아래다. 이때 장부는 바뀌지 않았거나, 바뀌었는지 모른다(원격 오류). 목록을 다시 읽어 확인한다.
  * `409 remote_mismatch`
  * `503 unavailable`: 원격 저장소 오류(인증 실패 제외), 커밋 경합 3회 초과, 종료로 인한 취소(`Cancelled`)
  * `500 internal`: 원격 인증 실패, 장부 해석 오류, 상태 DB 오류, 기기 이름 오류

---

## 7. 이슈 보관함

### ① 이슈 목록
* **입력:** `GET /api/v1/inbox?include_resolved=false` (생략하면 `false`)
* **출력 (`InboxListResponse`):** `issue_id` 내림차순이다.
  ```json
  {
    "issues": [
      {
        "issue_id": 14,
        "vault_id": "papers",
        "kind": "conflict | blocked | mass_change_hold | trash_threshold",
        "target_path": "project/build_out",
        "detail_msg": "mass create: 1840 entries, 650117120 bytes under project/build_out",
        "approval_requested": false,
        "resolution": null,
        "available_actions": ["approve_sync"],
        "created_at_ms": 1763885100000
      }
    ]
  }
  ```
  * `resolution`은 열린 이슈면 `null`, 닫혔으면 `completed | acknowledged | superseded`다.
* **동작표 (`available_actions`, 공용 함수):** `trash_threshold`는 M5(데몬 라운드가 휴지통 한도를 넘으면 연다), `blocked`는 M5-f다.

  | 이슈 | 상태 | `available_actions` |
  |---|---|---|
  | `mass_change_hold` | 열림, 결재 요청 없음, `excludable == true` | `["approve_sync", "exclude_path"]` (M7) |
  | `mass_change_hold` | 열림, 결재 요청 없음, `excludable == false` | `["approve_sync"]` |
  | `mass_change_hold` | 열림, 결재 요청됨 | `[]` (라운드가 실행하기를 기다림) |
  | `trash_threshold` | 열림, 결재 요청 없음 | `["approve_gc", "acknowledge"]` (M5) |
  | `trash_threshold` | 열림, 결재 요청됨 | `[]` (데몬이 휴지통을 비우기를 기다림, M5) |
  | `conflict`·`blocked` | 열림 | `["acknowledge"]` |
  | 모든 종류 | 닫힘 | `[]` |

  * `exclude_path`는 단일 사유 `Hold`(`MassCreate`·`MassUploadBytes`)이고 `target_path`가 비어 있지 않으며 `*`·규칙 오류가 없을 때만(`excludable == true`) 나온다(M7). `MassDelete`와 복합 보류에서는 나오지 않는다.

### ② 결재·확인
* **입력:** `POST /api/v1/inbox/{issue_id}/resolve`, 본문 `{ "action": "approve_sync | exclude_path | acknowledge | approve_gc" }`
* **처리와 결과 (공용 함수, CLI `inbox approve`·`ack`와 같음):** 검사 순서는 없음 → 닫힘 → 허용되지 않음이다(daemon §2 8번).
  * **허용 검사는 동작표가 아니라 종류와 상태로 한다(M5, M7):** 보류는 `approve_sync`와(`excludable == true && !approval_requested`일 때만) `exclude_path`, 휴지통 한도는 `approve_gc`·`acknowledge`, 그 밖은 `acknowledge`다.

  | 상황 | 결과 |
  |---|---|
  | 이슈 없음 | `404 not_found` |
  | 닫힌 이슈 | `409 issue_closed`(대체됐으면 `replaced_by`) |
  | 열린 보류 + `approve_sync` | `request_approval` → `200 { "issue_id": 14, "resolved": false, "follow_up_triggered": true }`. 이미 요청돼 있어도 같다 |
  | 열린 보류(`excludable == true`, 결재 요청 없음) + `exclude_path` (M7) | `exclude_hold_issue`(단일 `IMMEDIATE` 트랜잭션: `target_path`를 루트 고정 규칙으로 변환해 추가) → 감시자 캐시 갱신 + 볼트 즉시 라운드 깨우기 → `200 { "issue_id": 14, "resolved": false, "follow_up_triggered": true }`. 500개 상한 초과는 `400 bad_request` |
  | 열린 휴지통 한도 + `approve_gc` (M5) | `request_approval` → `200 { "issue_id": 16, "resolved": false, "follow_up_triggered": true }`. 이미 요청돼 있어도 같다 |
  | 열린 비보류 + `acknowledge` | `acknowledge` → `200 { "issue_id": 15, "resolved": true, "follow_up_triggered": false }`. 휴지통 한도 이슈는 결재 요청 중이어도 되고 요청을 거둔다 |
  | 보류 + `acknowledge`·`approve_gc`, 비보류 + `approve_sync`·`exclude_path` | `409 action_not_allowed` |
  | 휴지통 한도가 아닌 열린 이슈 + `approve_gc`, `excludable == false` 또는 결재 요청 중인 보류 + `exclude_path` | `409 action_not_allowed` |

  * `exclude_path` (M7)는 규칙만 원자적으로 추가하고 이슈를 직접 닫지 않는다. 데몬이 즉시 깨운 라운드에서 보류 원인이 사라지면 이슈가 `completed`로 닫히고, 다른 대량 변경이 남았으면 새 토큰으로 `superseded`된다. CLI `meari inbox exclude <id>`는 데몬이 켜져 있으면 API를 부르고, 꺼져 있으면 DB에 규칙만 추가하고 다음 동기화 때 반영된다고 안내한다.

  * `approve_sync`는 결재 요청만 기록한다. 이슈는 데몬의 결재 라운드가 끝까지 돌 때 닫힌다(daemon §6 "보류와 결재"). 우편함이 5초 안에 읽는다.
  * `approve_gc`(M5)도 결재 요청만 기록한다. 데몬의 GC 루프가 5초 안에 그 볼트의 휴지통을 비우고 이슈를 `completed`로 닫은 뒤 GC 한 판을 돈다(daemon §6 "`run_gc_loop`"). 데몬이 그 볼트와 다른 원격에 있으면 실행하지 않고 요청이 남는다.
  * 보류 중에 휴지통 복원 등으로 그 기기의 계획이 바뀌면 토큰이 달라져 이슈가 대체되고, 걸려 있던 결재는 실행되지 않는다. 계획이 그대로면 토큰도 그대로다. 어느 쪽이든 사람이 본 계획만 실행된다(daemon §7).

---

## 8. 세션 코드와 데몬 제어

### ① 로그인 코드: `POST /api/v1/session/code`
* 본문은 없다. 토큰 헤더만 받는다.
* **출력 (`200`, `SessionCodeResponse`):**
  ```json
  { "code": "<16진수 64자>", "login_url": "http://127.0.0.1:47700/login?code=<코드>", "expires_in_secs": 60 }
  ```
* **`meari dashboard`:**
  * 발견 절차(§2③)를 밟는다. 데몬이 꺼져 있으면 종료 코드 1과 "데몬을 먼저 띄우라"는 안내다.
  * 코드를 받아 기본 브라우저로 `login_url`을 연다.
  * `--no-open`이면 열지 않고 주소만 출력한다(SSH 터널용).
  * 발견과 토큰 읽기가 실패하면 종료 코드 1이다. 토큰 파일 문제는 문구에 경로만 넣고 내용은 넣지 않는다. 데몬이 꺼져 있으면 `meari daemon`을 먼저 띄우라고 안내한다.
  * 요청은 프록시 없이, 시간 제한 10초, 리다이렉트와 재시도 없이 보낸다. 200이 아니면 종료 코드 1이다.
  * 응답의 `login_url`은 `http://127.0.0.1:<발견한 포트>/login?code=<code>`(코드는 소문자 16진수 64자)와 정확히 같을 때만 쓴다. 아니면 열지도 출력하지도 않고 종료 코드 1이다. 포트를 가로챈 프로세스에 대비한 것이다.
  * `--no-open`의 출력은 주소 한 줄이다.
  * 열 때는 코드가 없는 안내만 출력한다(터미널 기록에 코드를 남기지 않음). 브라우저를 열지 못하면 종료 코드 1이고, 오류 문구에 주소를 넣어 60초 안에 열게 한다.

### ② 데몬 끄기: `POST /api/v1/shutdown`
* 본문은 없다. 토큰 헤더만 받는다.
* `202 Accepted`(본문 없음)를 준 뒤 종료 신호와 같은 순서로 끝난다(§2①). 이미 끝나는 중이어도 `202`다.
* 트레이가 창 없이 띄운 데몬을 끄는 수단이다.

---

## 9. 화면

### ① 경로
| 경로 | 메서드 | 내용 |
|---|---|---|
| `/` | GET | 볼트 중심 랜딩: 열린 이슈가 있으면 상단에 결재 행을 표시하고, 연결된 볼트가 있으면 첫 번째 볼트의 `Index of` 파일 탐색(볼트 헤더·서브탭 포함)을 바로 렌더링한다. 볼트가 없으면 볼트 연결 안내(빈 상태)를 보인다. 볼트 오류(`last_error`·`watch_error`)가 있으면 상단에 함께 알린다 |
| `/inbox` | GET | 닫힌 것까지 모든 이슈(`?include_resolved=true`와 같음) |
| `/inbox/{issue_id}/resolve` | POST | 폼 `action=approve_sync\|exclude_path\|approve_gc\|acknowledge` → 바뀐 이슈 행 조각. 휴지통 한도 이슈의 `approve_gc` 버튼 이름은 "Empty trash"(M5), `exclude_path` 버튼은 "Exclude path"이며 `hx-confirm`에 실제 추가 규칙 문자열을 명시한다(M7) |
| `/vaults` | GET | 볼트 목록(`Exclusions` 링크 포함, M7)과 연결 폼 |
| `/vaults` | POST | 폼 `vault_id`, `local_path`, 선택 `no_default_filter`(M7, 생략 시 기본 필터 켜짐) → 결과 조각(§5② 검증) |
| `/vaults/{vault_id}/disconnect` | POST | 해제(M6, §5②) → `200`과 빈 조각(그 볼트의 줄이 사라짐). HTMX 설정이 `204`를 화면에 반영하지 않으므로 `204`를 쓰지 않는다. 버튼은 확인을 받는다 |
| `/vaults/{vault_id}/exclusions` | GET | 볼트별 제외 규칙과 기본 내장 필터 설정 페이지(M7) |
| `/vaults/{vault_id}/exclusions/add` | POST | 폼 `pattern` → 갱신된 제외 규칙 영역 조각(M7) |
| `/vaults/{vault_id}/exclusions/remove` | POST | 폼 `pattern` → 갱신된 제외 규칙 영역 조각(M7) |
| `/vaults/{vault_id}/exclusions/default-filter` | POST | 폼 `use_default_filter` (`true`\|`false`) → 갱신된 기본 필터 토글 조각(M7) |
| `/remote-vaults` | GET | 버킷의 볼트 목록(M6, §5②). 이 기기에 없는 볼트마다 연결 폼 |
| `/remote-vaults/connect` | POST | 폼 `vault_id`, `local_path`, 선택 `no_default_filter`(M7) → 그 줄의 "이 기기" 칸 조각(M6, `POST /vaults`와 같은 검증) |
| `/vaults/{vault_id}/browse?dir=` | GET | `Index of /<dir>` 목록 |
| `/vaults/{vault_id}/search?q=` | GET | 검색 결과 |
| `/vaults/{vault_id}/trash?dir=` | GET | 휴지통 목록(고르는 칸 포함) |
| `/vaults/{vault_id}/trash/restore` | POST | 고른 항목 → 항목별 결과 조각 |
| `/settings` | GET | 원격 저장소(R2/S3) 및 기기 설정 화면(`.head(method_not_allowed)`). Setup-only 모드에서는 초기 연동 3단계 가이드와 함께 표시하고, Active 모드에서는 현재 파일 값(Secret Access Key 제외)과 환경변수 덮어쓰기 경고를 표시한다 |
| `/settings/test` | POST | 폼 값으로 연결 검증(`open_store` + `list("vaults/")`, 15초 시한·종료 취소 연동) → 결과 조각. 파일을 쓰지 않으며 비밀 키는 오류 문구에서 `[redacted]` 마스킹한다 |
| `/settings` | POST | 검증 + 연결 확인 + `config.toml`·`credentials` 원자적 저장(Unix `0o600`, `state_outside_vault` 검사). Setup-only 모드에서는 저장 직후 유효 설정을 다시 해석해 감독자를 1회 활성화하고, 활성화된 유효 S3 설정이 방금 연결 확인한 대상과 같으며 버킷에 기존 원격 볼트(`parse_manifest_object_key`)가 1개 이상 있으면 `HX-Redirect: /remote-vaults`, 그 밖에는 `HX-Redirect: /vaults`를 반환한다. Active 모드에서는 파일만 갱신하고 재시작 안내 조각을 반환한다 |
| `/settings/export` | POST | Active 모드 전용(Setup-only에서는 `503`). 디스크에 저장된 `config.toml`·`credentials`의 원격 설정(`device_name`·`allow_http` 제외)을 자동 생성 12자 60비트 확인 키(`XXXX-XXXX-XXXX`, 알파벳 `23456789ABCDEFGHJKLMNPQRSTUVWXYZ`) + `PBKDF2-HMAC-SHA256`(600,000회) + `AES-256-GCM`(AAD `meari-setup:v1`)으로 암호화해 `meari-setup:v1:<base64url_nopad>` 코드와 확인 키 조각을 반환한다(JS 복사 버튼 없이 읽기 전용 입력·텍스트영역 사용) |
| `/settings/import` | POST | Setup-only와 Active 모두 허용. 새 기기의 `device_name`, 암호화 코드(`bundle`), 확인 키(`passphrase`)를 받아 구문·길이(`<= 4096`자)·버전(`1`)·확인 키(정규화 12자) 선검증 후 복호화하고, `POST /settings`와 동일한 검증·연결 확인·원자적 저장(기존 `allow_http` 보존, 번들의 비어 있지 않은 `secret_access_key` 필수)·활성화 및 조건부 `/remote-vaults`·`/vaults` 리다이렉트를 수행한다. 복호화·구문 실패는 단일 `400` 오류 조각으로 통일한다 |
| `/login?code=` | GET | 세션 시작 → Active 모드에서는 `303 /`, Setup-only 모드에서는 `303 /settings` |
| `/logout` | POST | 세션 끝 → `HX-Redirect: /` |
| `/assets/htmx.min.js`, `/assets/meari.css`, `/assets/favicon.svg` | GET | 내장 정적 파일. 세션 없이 받는다 |

* 화면 처리기는 JSON API와 같은 공용 함수와 같은 규칙을 쓴다. 다른 것은 표현(HTML)뿐이다.
* **Setup-only 모드 격리:**
  * JSON API는 `POST /api/v1/session/code`, `POST /api/v1/shutdown`, `GET /api/v1/status`만 허용한다. 그 밖의 `/api/v1/*`는 토큰 인증과 경로·메서드 판정 뒤 전용 문구와 함께 `503 unavailable`을 반환한다.
  * 화면 경로는 `/login`, `/logout`, `/assets/*`, `/settings`, `/settings/test`, `/settings/import`만 허용한다(`/settings/export`는 Active 전용으로 `503`). 그 밖의 화면 `GET` 요청은 일반 요청이면 `303 /settings`, HTMX 요청(`HX-Request: true`)이면 `200` + `HX-Redirect: /settings`를 반환한다. 그 밖의 화면 `POST` 요청은 `503` 오류 조각을 반환한다.
* **`/settings` 보안 규칙:**
  * `secret_access_key`는 write-only다. `GET /settings` HTML과 오류·로그 어디에도 평문을 노출하지 않는다.
  * 빈 `secret_access_key`로 기존 키를 유지하는 것은 기존 `credentials` 파일이 있고, 공백 제거(`.trim()`) 후 `endpoint`와 `access_key_id`가 모두 기존 파일 값과 일치할 때만 허용한다. 둘 중 하나라도 다르면 `400`으로 재입력을 요구한다.
  * 데몬 자신의 루프백 주소(`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`)를 엔드포인트로 넣으면 즉시 `400`으로 거부한다.
  * `https://*.r2.cloudflarestorage.com/<비어 있지 않은 경로>`처럼 R2 엔드포인트에 버킷 경로를 붙인 입력은 `400`으로 거부하고 버킷 이름을 빼도록 안내한다.
  * 웹 UI에는 `allow_http` 입력을 노출하지 않고 기존 `config.toml`의 값(`unwrap_or(false)`)만 보존한다.
  * 동시 `POST /settings`·`POST /settings/test`·`POST /settings/export`·`POST /settings/import`는 `Semaphore(1)`로 직렬화하며 대기 중 데몬 종료 신호가 오면 즉시 `503`으로 빠져나온다.
* M6 화면(원격 볼트 목록, 그 연결 폼의 경로와 결과 조각, 해제 버튼)의 표식은 M6-b 설계에서 §③에 더한다.
* 모든 화면은 공통 왼쪽 사이드바(연결된 볼트 목록·상태, `/inbox`, `/vaults`, `/remote-vaults`, `/settings`, 하단 `세션 종료` 버튼)를 가진다. 볼트 내부 화면(`/`, `/vaults/{id}/browse`, `/vaults/{id}/search`, `/vaults/{id}/trash`, `/vaults/{id}/exclusions`)은 공통 볼트 헤더(볼트명·상태·로컬 경로·`파일`/`휴지통`/`제외 규칙` 서브탭)를 공유한다.

### ② HTML과 HTMX 규칙
* **HTMX:** 2.0.11을 내장한다(`crates/meari/assets/htmx.min.js`, 0BSD, tech-stack §4①). 페이지마다 아래 설정을 `<meta name="htmx-config">`로 준다.
  * `includeIndicatorStyles: false`: HTMX가 인라인 `<style>`을 넣지 않게(CSP).
  * `allowEval: false`, `allowScriptTags: false`
  * `selfRequestsOnly: true`
  * `historyCacheSize: 0`: 볼트 내용을 `localStorage`에 남기지 않게.
  * `responseHandling`에서 4xx·5xx 응답도 바꿔 끼운다(§4②).
* **이스케이프:** 모든 이름·경로·메시지는 문맥에 맞게 이스케이프한다.
  * 본문과 속성은 askama의 HTML 이스케이프를 쓴다.
  * URL 쿼리와 폼 값에 넣는 경로는 퍼센트 인코딩한다. 이름의 `/`, `?`, `#`, `%`, `&`, 줄바꿈이 그대로 남지 않게 하려는 것이다. 폼 전송은 줄바꿈을 CRLF로 바꾸므로, 이름을 폼 값에 그대로 넣지 않는다.
  * JSON을 문자열로 속성에 넣지 않는다. 필요한 값은 hidden input이나 퍼센트 인코딩한 값으로 넘긴다.
* **경로 표시:** `Index of` 제목의 브레드크럼은 구성 요소마다 링크다. 이상한 이름에서도 링크를 따라가면 같은 폴더로 돌아온다.
* **고전 FTP 목록:** 고정폭 글꼴의 표다. 열은 `MODE`, `STATUS`, `HASH`, `SIZE`, `MODIFIED`, `NAME`이다(overview §3①).

### ③ 화면 표식과 조각 (M4-d)
계약 테스트가 보는 표식이다. 결정 근거는 [plans/M4.md](../../plans/M4.md) "M4-d 설계"와 그 어드바이저 검토다.
* **바탕 틀 (세션이 있는 페이지):** `<!doctype html>`, `<title>`의 `Meari`, `<meta name="htmx-config">`, `<script src="/assets/htmx.min.js"></script>`(유일한 스크립트), `<link rel="stylesheet" href="/assets/meari.css">`, 길잡이 링크(`/`, `/inbox`, `/vaults`, `/remote-vaults`(M6)), 로그아웃 폼(`hx-post="/logout"`), 오류 자리 `id="messages"` 정확히 하나.
  * HTMX 설정은 템플릿에 고정한 리터럴이다(서버 값이 들어가지 않으므로 "JSON을 속성에 넣지 않는다"의 예외). 설정은 얕게 합쳐지므로 `responseHandling` 배열 전체를 적는다:
    `{"includeIndicatorStyles":false,"allowEval":false,"allowScriptTags":false,"selfRequestsOnly":true,"historyCacheSize":0,"historyRestoreAsHxRequest":false,"responseHandling":[{"code":"204","swap":false},{"code":"[23]..","swap":true},{"code":"[45]..","swap":true,"error":true,"target":"#messages","swapOverride":"innerHTML"},{"code":"...","swap":false}]}`
  * 금지: `<style>`, `style=`, `<base>`, `javascript:`, `on…` 속성, `hx-on…`·`hx-vals`·`hx-headers`·`hx-vars`·`hx-request`(`data-` 접두 포함). `meari.css`에 `url(`·`@import`를 쓰지 않는다.
* **로그인 안내(401)와 만료된 로그인 링크(403):** 바탕 틀 없는 최소 페이지다. `meari dashboard`를 실행하라는 안내뿐이고 폼·`hx-post`가 없다.
* **페이지와 조각:** GET의 성공은 늘 페이지다. 화면 경로의 오류는 HTMX 요청(`HX-Request: true`)이 아니면 같은 상태 코드의 오류 페이지, HTMX 요청이면 오류 조각이다. 쓰기(POST)의 성공과 오류는 늘 조각이다. 조각에는 `<!doctype`, `<html`, `<title>`이 없다. 화면 경로의 해석 실패(경로·쿼리·폼, 폼이 아닌 `Content-Type`, 4 MiB 초과)는 400 HTML이다.
* **쓰기 결과의 자리:**
  * 결재: 이슈 행 `<tr id="issue-<번호>">`의 폼이 `hx-target="#issue-<번호>" hx-swap="outerHTML"`이다. 성공 조각은 바뀐 행이다. `/`와 `/inbox`는 같은 행 템플릿을 쓴다.
  * 연결: `/vaults`의 `<tbody id="vaults">`에 `hx-swap="beforeend"`로 새 행 `<tr id="vault-<id>">`를 붙인다(201).
  * 해제 (M6): `/vaults`의 행마다 `hx-post="/vaults/<id>/disconnect" hx-target="#vault-<id>" hx-swap="outerHTML"` 폼이 있다(`hx-confirm`, `hx-disabled-elt="find button"`). 성공은 `200`과 빈 본문이라 행이 지워진다.
  * 원격 볼트 (M6): `/remote-vaults`의 `<tbody id="remotes">`에 행 `<tr id="remote-<id>">`가 있고, 넷째 칸이 `<td id="device-<id>">`다. 이 기기에 없는 볼트의 칸에는 `hx-post="/remote-vaults/connect" hx-target="#device-<id>" hx-swap="outerHTML"` 폼이 있다. 성공 조각은 연결된 칸이다(200).
  * **id 규칙 (M6-b-02):** 컨테이너 id는 `<접두>-<볼트 id>` 꼴의 어떤 행·칸 id와도 같아질 수 없게 짓는다. 볼트 id(`a-z 0-9 _ -`)가 `rows`나 `device-notes`여도 겹치지 않아야 하기 때문이다. 그래서 M4의 `vault-rows`를 `vaults`로 바꿨다.
  * 복원: 휴지통 페이지의 `#restore-results`에 항목별 결과 표를 넣는다.
* **`Index of`:** 제목은 `Index of vault://<id>/<dir>/`(루트는 `Index of vault://<id>/`)다. 브레드크럼 `<nav class="breadcrumb">`는 루트(`?dir=`)부터 현재 폴더까지 구성 요소마다 링크다. 루트가 아니면 목록 표 맨 위에 `..` 행이 있다. 크기는 1,024 단위 소수 한 자리(`B`, `KB`, `MB`, `GB`, `TB`), 시각은 UTC `YYYY-MM-DD HH:MM`이고 범위 밖이면 `-`다.
* **인코딩:** URL 쿼리 값은 RFC 3986 비예약 문자(`A-Z a-z 0-9 - . _ ~`) 말고 모든 바이트를 대문자 `%XX`로 쓴다(askama `urlencode_strict`). 그래서 이미 인코딩된 것처럼 보이는 이름(`%41`)도 두 번 풀리지 않는다.
* **휴지통 고르는 칸:** `<input type="checkbox" name="item" value="<항목 표>">`. 항목 표는 `<deleted_at_ms>:<인코딩한 original_parent>:<인코딩한 original_name>`(인코딩은 위와 같음, 루트 항목은 `123::name`)이다. 폼 전송이 줄바꿈을 CRLF로 바꿔도 값이 변하지 않는다.
  * 서버는 `:`로 정확히 3칸, 첫 칸은 `i64`, 나머지는 퍼센트 디코딩만 한다(`+`를 공백으로 바꾸지 않고, `%XX`는 대·소문자 모두 받으며, 날 문자는 받음). 깨진 `%`, UTF-8 아님, 칸 수, 숫자 해석 실패면 400이다. `item`이 아닌 폼 키는 무시한다. 0개나 1,000개 초과는 400이다.
