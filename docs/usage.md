# Meari 사용 안내 (M6-c 기준: 웹 대시보드, Windows 트레이, 원격 정리, 원격 볼트 목록과 해제, 설정 파일)

`meari` 명령줄 하나로 볼트를 등록하고, 한 번 동기화하거나, 데몬으로 계속 동기화한다. 데몬이 돌 때는 브라우저 대시보드로 이슈를 결재하고, 볼트를 둘러보고, 원격 휴지통에서 되살린다. 이 문서는 사용자용이다. 설계 규칙은 [modules/daemon/interface.md](./modules/daemon/interface.md)에 있다.

## 1. 설정
### 처음 설정: `meari setup`
새 기기에서는 이것만 하면 된다.
```
meari setup
```
- 기기 이름, 엔드포인트, 버킷, 접근 키 id를 묻고, 마지막에 비밀 키를 화면에 보이지 않게 묻는다. 이미 값이 있으면 `[지금 값]`이 보이고 Enter로 그대로 둔다.
- 저장하기 전에 새 값으로 버킷을 한 번 나열해 연결을 시험한다. 실패하면 아무것도 저장하지 않는다. 오프라인에서 미리 써 두려면 `--no-check`.
- 인자로도 줄 수 있다: `--device-name`, `--endpoint`, `--bucket`, `--access-key-id`, `--region`, `--allow-http`. **비밀 키는 인자로 받지 않는다**(셸 기록과 프로세스 목록에 남기 때문). 스크립트에서는 표준 입력 첫 줄로 넘긴다: `Get-Content key.txt | meari setup --device-name pc-a ...`.
- 저장되는 곳: 상태 폴더의 `config.toml`(설정, 사람이 고쳐도 됨)과 `credentials`(접근 키 한 쌍, Linux에서는 `chmod 600`). 이미 있는 `config.toml`은 주석과 다른 키를 그대로 두고 바꿀 값만 고친다.
- 데몬이 돌고 있으면 다시 띄워야 적용된다고 알린다. 원격을 바꾸면 그 원격과 다른 볼트를 알린다(그 볼트는 `remote_mismatch`로 멈춘다).

### 지금 쓰이는 값: `meari config`
키마다 실제로 쓰일 값과 출처(`env …`, `file`, `default`, `not set`)를 보인다. 접근 키는 있음/없음만 보인다. 설정 파일이 깨졌으면 파일 경로와 줄을 알린다.

### 설정 파일 `config.toml`
`meari setup`이 만든 파일에 주석으로 예시가 있다. 키와 형식은 [data-spec.md](./data-spec.md) §5에 있다.
- **우선순위:** 키마다 명령 인자 > 환경 변수 > `config.toml` > 기본값. 빈 환경 변수는 없는 것으로 본다. 접근 키는 환경 변수 둘이 다 있으면 환경 변수, 없으면 `credentials`다(하나만 있으면 오류).
- **데몬 설정**(`[daemon]`, `[trash]`, `[gc]`)은 데몬을 다시 띄워야 적용된다. 모르는 키나 잘못된 값이 있으면 그 파일을 쓰는 명령은 시작하지 않고 경로와 줄을 알린다. `status`, `inbox`, `vault list`, `vault remove`, `dashboard`는 설정 파일을 읽지 않으므로 파일이 깨져도 동작한다.
- **`daemon.log_file`:** 상대 경로는 상태 폴더 기준이다. 트레이가 띄운 데몬은 늘 `<상태 폴더>\daemon.log`에 쓴다(트레이가 `--log-file`을 인자로 주므로 이 키보다 앞선다).
- 메모장으로 저장할 때는 "UTF-8"(BOM 없음)으로 저장한다.

### 환경 변수
환경 변수는 설정 파일보다 앞선다. 서비스나 스크립트에서 값을 덮어쓸 때 쓴다.
| 변수 | 내용 |
|---|---|
| `MEARI_S3_ENDPOINT` | S3 호환 엔드포인트 (R2: `https://<계정>.r2.cloudflarestorage.com`) |
| `MEARI_S3_BUCKET` | 버킷 이름 |
| `MEARI_S3_ACCESS_KEY_ID`, `MEARI_S3_SECRET_ACCESS_KEY` | 그 버킷의 읽기·쓰기 키. 둘 다 있어야 한다. 값은 대화나 공유 문서에 붙여 넣지 않는다 |
| `MEARI_DEVICE_NAME` | 이 기기의 이름 |
| `MEARI_STATE_DIR` | 상태 폴더 (선택) |

- **기기 이름은 기기마다 달라야 한다.** 충돌 사본 이름(`보고서 (pc-a).docx`)에 기기 이름이 들어간다. 두 기기가 같은 이름을 쓰면 누가 만든 사본인지 가릴 수 없다. 이름에는 Windows가 허용하지 않는 문자(`/ \ : * ? " < > |`)를 쓸 수 없다.
- **상태 폴더:** `--state-dir`이 먼저이고, 그다음 `MEARI_STATE_DIR`, 그다음 기본값이다. 기본값은 Windows `%LOCALAPPDATA%\meari`, Linux `$XDG_DATA_HOME/meari` 또는 `~/.local/share/meari`다. 이 안에 `config.toml`·`credentials`(설정), `state.db`(로컬 인덱스, 이슈), `locks/`, 대시보드용 `api.token`(데몬 API 토큰)과 `http.json`(데몬이 연 포트)이 있다. 볼트 폴더 안에는 아무것도 만들지 않는다.

## 2. 명령
| 명령 | 하는 일 |
|---|---|
| `meari setup [--device-name] [--endpoint] [--bucket] [--access-key-id] [--region] [--allow-http] [--no-check]` | 원격·기기 이름·접근 키를 상태 폴더의 `config.toml`·`credentials`에 저장한다(§1) |
| `meari config` | 키마다 지금 쓰일 값과 출처(§1) |
| `meari vault add <id> <폴더> [--endpoint] [--bucket]` | 폴더를 볼트로 등록한다. id는 `a-z 0-9 _ -` 1~64자 |
| `meari vault list` | 등록된 볼트 |
| `meari vault remote` | 버킷에 있는 볼트(id, 마지막 변경 UTC, 장부 크기, 이 기기 폴더 또는 `-`). 데몬 없이 원격을 바로 읽는다 |
| `meari vault remove <id>` | 이 기기에서 볼트 연결을 끊는다. 볼트 폴더와 원격은 그대로 둔다(§4 "볼트 해제") |
| `meari sync <id> [--accept <토큰>]` | 한 번 동기화한다 |
| `meari daemon [--poll-interval <초>] [--debounce <초>] [--log-file <경로> [--log-max-size <크기>]] [--http-port <포트>] [GC 인자]` | 등록된 모든 볼트를 계속 동기화하고, `127.0.0.1:<포트>`(기본 47700)에 대시보드와 로컬 API를 연다(§5). 하루 한 번 원격 정리도 한다(§4 "원격 정리") |
| `meari dashboard [--no-open]` | 데몬의 대시보드를 브라우저로 연다. `--no-open`이면 로그인 주소만 출력한다(SSH 터널용) |
| `meari status` | 데몬이 켜져 있는지, 볼트마다 상태·마지막 동기화·마지막 오류·감시 오류·열린 이슈 수 |
| `meari inbox [--all]` | 열린 이슈(`--all`이면 닫힌 것까지) |
| `meari inbox approve <번호>` | 보류된 변경을 결재하거나, 휴지통 한도 이슈면 휴지통을 비운다(데몬이 켜져 있을 때) |
| `meari inbox ack <번호>` | 충돌 사본·휴지통 한도·막힘 이슈를 확인 처리한다 |
| `meari trash list <id> [--dir <폴더>] [--limit <개수>]` | 원격 휴지통(최근에 지운 것부터, 기본 200개, 최대 1,000개) |
| `meari trash restore <id> <경로>... [--deleted-at <ms>]` | 휴지통에서 되살린다(§4) |
| `meari gc [--dry-run] [--trash-retention <기간>] [--gc-grace <기간>]` | 원격 정리를 지금 한 번 한다(하루 한 번 제한 없이). `--dry-run`은 무엇을 지울지만 보인다(§4 "원격 정리") |
| `meari inspect-manifest <파일>` · `--vault <id>` | 장부 정보 |
| `meari-tray [--state-dir <폴더>] [--start-daemon]` | Windows 트레이: 데몬 띄우기·끄기, 상태 아이콘과 알림, 대시보드 열기(§6) |

**종료 코드:** 0 성공, 1 오류, 2 잘못된 인자, 3 결재 필요(`sync`). `meari gc`는 정리를 마쳤거나 다른 기기가 정리 중이라 건너뛰면 0, 지우기가 막혔거나 멈췄으면 1이다.

**기간과 크기 값:** 기간은 양의 정수에 `s`·`m`·`h`·`d`를 붙인다(`90s`, `30d`). 크기는 양의 정수에 `B`·`KiB`·`MiB`·`GiB`를 붙인다(`512MiB`).

## 3. 데몬이 하는 일
- **로컬 변경:** 파일 시스템 이벤트로 알아채고, 2초 조용해지면(이벤트가 계속 와도 첫 이벤트 뒤 30초 안에) 동기화한다. `--debounce`로 조용한 시간을 바꾼다.
- **원격 변경:** 볼트마다 15초에 한 번 원격 장부를 확인한다(`HEAD` 한 번). `--poll-interval`로 바꾼다.
- **안전 스캔:** 이벤트가 빠져도 맞도록 15분마다 전체를 다시 본다. 감시를 걸지 못한 볼트는 1분마다 본다(`meari status`의 `watch error`).
- **실패:** 네트워크 오류는 5초부터 두 배씩 최대 5분 간격으로 다시 시도한다. 인증 실패·원격 불일치·볼트 폴더 없음은 10분마다 다시 확인한다. 이유는 `meari status`의 `last error`에 보인다.
- **계속 바뀌는 파일:** 업로드 도중 바뀌는 파일(쓰는 중인 로그 등)은 잠시 빼 두고 나머지를 먼저 올린다. 30초부터 최대 5분까지 기다렸다 다시 시도한다.
- **로그:**
  - **출력과 수준:** 기본은 stderr이고 수준은 `info`다. `--log-file`이면 그 파일에 이어 쓴다. 시작하지 못하거나 오류로 멈춘 이유도 그 파일에 남는다.
  - **회전:** 로그 파일이 10 MiB를 넘으면 `<파일>.1`로 밀고 새로 쓴다. 옛 파일은 `.1`(가장 최근)~`.3` 셋만 남는다. 한도는 `--log-max-size <크기>`(1 KiB 이상, `--log-file`과 함께)로 바꾼다. 로그 보기 프로그램이 파일을 쥐고 있어 회전하지 못하면 같은 파일에 계속 쓰고 조금 뒤 다시 시도한다(로그를 잃지 않는다).
  - **저장소 재시도:** 저장소 클라이언트가 요청을 다시 시도할 때마다 남기는 기록은 `warn` 이상만 보인다.
  - **원격 확인 실패:** 원격 확인이 처음 실패하면 warn 한 줄, 다시 되면 info 한 줄만 남는다.
  - **수준 바꾸기:** `RUST_LOG`로 바꾼다. 주면 위 기본값을 모두 대신한다. 예: `RUST_LOG=debug,object_store=info`.
- **같은 상태 폴더에 데몬은 하나다.** 두 번째는 "already running"으로 끝난다.
- **메모리:** 라운드는 볼트의 모든 항목을 잠시 메모리에 올린다. 그래서 최대 메모리는 항목 수에 비례하고, 여러 볼트의 라운드가 동시에 돌면 그만큼 더해진다.
  - **실측 조건:** 파일 5만 개 볼트, 2026-12-05.
  - **Windows:** 라운드 중 최대 67~73 MB, 쉬는 동안 23~28 MB다.
  - **Linux:** 아래 할당기 설정을 주면 라운드 중 최대 76~80 MB, 쉬는 동안 51~55 MB다. 설정이 없으면 최대 약 150 MB까지 쓰고, 쉬는 동안에도 그만큼 쥐고 있다(§6).

## 4. 보류와 결재
- **보류 조건:** 한 번에 많이 지우거나(200개 초과), 많이 만들거나(500개 초과), 많이 올리거나, 한쪽(로컬 폴더나 원격)이 통째로 비면 데몬은 아무것도 바꾸지 않고 그 볼트를 보류한다. 이슈가 생긴다.
- **보류는 그 볼트 전체를 멈춘다.** 다른 기기의 변경도 받지 않는다. 다른 볼트는 계속 돈다.
- **결재 순서:**
  1. `meari inbox`로 내용을 본다.
  2. `meari inbox approve <번호>`나 대시보드의 `Approve sync`로 결재한다. 데몬이 몇 초 안에 그 계획대로 실행한다. 이슈는 그 실행이 끝나야 닫힌다(대시보드는 새로 고쳐야 보인다).
  3. 결재 전에 파일이 또 바뀌어 계획이 달라지면, 옛 이슈는 "replaced by #새번호"로 닫히고 새 이슈가 생긴다. 사람이 본 계획만 실행된다.
- **데몬이 꺼져 있을 때:** `inbox approve`는 결재를 기록하지 않는다. 며칠 뒤 데몬을 켰을 때 갑자기 실행되지 않게 하려는 것이다. 대신 안내하는 `meari sync <id> --accept <토큰>`을 직접 실행한다.
- **막힌 파일 (`blocked`):** 사용자가 고쳐야만 동기화되는 파일은 경로마다 이슈가 된다. 이슈의 설명이 이유와 고칠 방법을 말한다.
  - **이 기기에서 쓸 수 없는 이름:** 다른 기기에서 만든 `a:b.txt`(Windows에서 `:` 금지) 같은 이름이다. 만든 기기에서 이름을 바꾸면 풀린다. 잘못된 이름의 폴더는 그 폴더 하나로 잡힌다.
  - **대소문자만 다른 이름:** `Notes.txt`와 `notes.txt`가 한 폴더에 있으면 Windows에서는 둘 다 받지 않는다. 하나의 이름을 바꾸면 풀린다.
  - **너무 큰 파일:** 동기화 한도(약 78 GiB)를 넘는 로컬 파일이다.
  - **UTF-8이 아닌 로컬 이름:** Linux에서 이름이 깨진 파일이다. 이름을 바꾸면 풀린다.
  - **닫힘:** 고친 뒤 다음 동기화(데몬이든 `meari sync`든)가 이슈를 닫는다. `meari inbox ack <번호>`로 확인만 하면 그 막힘이 계속되는 동안 다시 알리지 않는다. 고쳤다가 다시 막히거나 이유가 바뀌면 새 이슈가 생긴다.
  - 심볼릭 링크처럼 설계상 동기화하지 않는 것과, 쓰는 중이라 잠깐 미룬 파일은 이슈가 되지 않는다.
- **충돌 사본:** 두 기기에서 같은 파일을 고치면, 이 기기 쪽 내용이 `이름 (기기).확장자` 사본으로 남고 원래 이름은 다른 쪽 내용이 된다. 사본을 만든 기기의 `meari inbox`에 이슈가 생긴다. 정리한 뒤 `meari inbox ack <번호>`나 대시보드의 `Acknowledge`.
- **원격 휴지통과 되살리기:** 동기화로 지워진 파일은 원격 휴지통에 남는다. 30일이 지나면 원격 정리가 걷어 낸다(아래 "원격 정리").
  - **찾기:** `meari trash list <id>`나 대시보드의 Trash에서 찾는다. 경로는 `/`로 나눈다(`2026/papers/old.pdf`).
  - **되살리기:** `meari trash restore <id> <경로>...`나 대시보드에서 골라 되살린다. 같은 경로의 항목이 여럿이면 가장 최근 것이고, `--deleted-at`으로 고른다.
  - **되살린 위치:**
    - 지워진 상위 폴더도 함께 되살아난다.
    - 그 자리에 다른 내용의 파일이 있으면 `이름 (restored).확장자`로 되살린다.
    - 같은 내용이 이미 있으면 아무것도 하지 않는다(`already present`).
    - 상위 경로가 파일이면 되살리지 못한다(`blocked`).
  - **로컬 반영:** 되살리기는 원격 장부만 바꾼다. 데몬이 돌면 곧 로컬에 내려오고(대시보드로 되살리면 바로), 다른 기기도 다음 확인 때 받는다.
  - **데몬과 함께 써도 된다:** 데몬이 돌아도, 꺼져 있어도 쓸 수 있다.
- **휴지통 한도와 비우기:** 데몬은 라운드마다 볼트의 원격 휴지통 크기를 잰다. 1,000개나 1 GiB를 넘으면 그 볼트에 휴지통 한도 이슈(`trash_threshold`)가 생긴다.
  - **비우기:** `meari inbox approve <번호>`나 대시보드의 `Empty trash`. 데몬이 몇 초 안에 그 볼트의 휴지통을 비우고 이슈를 닫은 뒤 원격 정리를 한 번 한다. 비운 파일은 더는 되살릴 수 없다.
  - **확인만:** `meari inbox ack <번호>`나 `Acknowledge`. 휴지통은 그대로이고, 같은 넘침으로 이슈가 다시 생기지 않는다(한도 아래로 내려갔다가 다시 넘으면 생긴다).
  - **데몬이 꺼져 있으면** `inbox approve`는 기록하지 않고 `meari daemon`을 먼저 띄우라고 안내한다.
  - **한도 바꾸기:** `meari daemon --trash-limit-entries <개수> --trash-limit-size <크기>`. `meari sync`는 휴지통을 재지 않는다.
- **원격 정리 (GC):** 버킷에서 쓸모없어진 것을 지운다. 지우는 것은 두 가지다.
  1. 휴지통 항목 중 보관 기한(기본 30일)이 지난 것.
  2. 어느 볼트의 장부(파일과 휴지통)도 가리키지 않는 블롭 중, 올린 지 유예(기본 7일)가 지난 것.
  - **언제:** 데몬이 켜진 지 5분 뒤에 처음 하고, 그 뒤 하루에 한 번 한다. 버킷 전체에서 하루 한 번이다. 여러 기기가 데몬을 돌려도 원격의 임대(`gc/lease`)가 한 기기만 하게 한다. 휴지통을 비우면 곧바로 한 번 더 한다.
  - **안전장치:** 장부 자리(`vaults/`)에 읽지 못한 장부나 알 수 없는 객체가 하나라도 있으면 그 판은 블롭을 지우지 않는다. `blobs/` 아래의 알아볼 수 없는 객체는 건드리지 않는다. 시각은 각 기기 시계가 아니라 원격 저장소의 시각으로 잰다.
  - **인자 (`meari daemon`):** `--trash-retention <기간>`(기본 `30d`), `--gc-grace <기간>`(기본 `7d`, `60s` 이상), `--gc-interval <기간>`(기본 `24h`, `1m` 이상).
  - **직접 하기:** `meari gc`는 하루 한 번 제한 없이 지금 한 번 한다. 데몬이 돌고 있어도 된다. 다른 기기가 정리 중이면 `skipped: lease held by <기기>`로 끝난다. 먼저 `meari gc --dry-run`으로 무엇을 지울지 볼 수 있다. 미리 보기는 휴지통 정리 뒤에야 지울 수 있게 되는 블롭을 세지 않으므로 실제보다 적게 나올 수 있다.
  - **Ctrl+C:** 하던 판을 멈추고 임대를 놓은 뒤 끝난다(종료 코드 1).
- **원격 볼트 목록:** `meari vault remote`나 대시보드의 `Remote vaults`. 버킷에 장부가 있는 볼트를 id 순서로 보인다. 다른 기기에서 만든 볼트도 나온다. 이 기기에 없는 볼트는 대시보드에서 절대 경로를 넣어 바로 연결할 수 있다(`meari vault add`와 같은 검사).
- **볼트 해제:** `meari vault remove <id>`나 대시보드 `Vaults`의 `Disconnect`.
  - **하는 일:** 그 볼트의 동기화를 멈추고, 엔진이 남긴 임시 파일(`.meari-*.tmp`)을 지운 뒤, 이 기기의 등록과 이슈를 지운다. 볼트 폴더의 파일과 원격(장부, 블롭, 휴지통)은 그대로다. 다시 쓰려면 `meari vault add`로 연결한다.
  - **데몬이 돌면** 명령은 데몬에게 부탁한다(최대 60초). 돌던 동기화가 30초 안에 멈추지 않거나, 다른 meari 프로세스가 그 볼트를 쓰고 있으면 아무것도 바꾸지 않고 다시 시도하라고 안내한다. 시간이 초과되면 `meari vault list`로 해제됐는지 확인한다.
  - **데몬이 꺼져 있으면** 명령이 직접 해제한다. 데몬이 막 뜨거나 끄는 중이면 잠시 뒤 다시 시도하라고 안내한다.
  - 폴더가 이미 지워진 볼트나 다른 버킷에 등록된 볼트도 해제할 수 있다.

## 5. 웹 대시보드와 로컬 API
- **열기:** 데몬이 도는 기기에서 `meari dashboard`를 실행한다. 데몬에게 60초짜리 일회용 로그인 주소를 받아 기본 브라우저로 연다. 주소는 터미널에 찍지 않는다. 브라우저가 열리지 않으면 `meari dashboard --no-open`으로 주소를 받아 직접 연다. 한 주소로는 한 번만 로그인된다.
- **화면:**
  - 홈: 볼트 상태와 열린 이슈(결재·확인 버튼)
  - Inbox: 닫힌 것까지 모든 이슈
  - Vaults: 볼트 목록, 연결(절대 경로, 기본 필터), 해제(`Disconnect`, 확인 창)
  - Remote vaults: 버킷의 볼트와 이 기기에 없는 볼트의 연결 폼
  - Browse: 고전 FTP 목록(`Index of`)
  - Search: 이름 검색
  - Trash: 원격 휴지통에서 골라 되살리기
  - 시각은 UTC다. 목록은 이 기기가 마지막으로 맞춘 상태(Base)를 보인다. 아직 올리지 않은 로컬 새 파일은 나오지 않는다.
- **세션:** 30분 동안 쓰지 않거나 12시간이 지나면 끝난다. 데몬을 다시 켜도 끝난다. 다 쓰면 `Log out`을 누른다.
- **열리는 곳:** `127.0.0.1:<포트>`에만 연다. 다른 기기나 `[::1]`에서는 연결되지 않는다. 기본 포트 47700이 쓰이고 있으면 `meari daemon --http-port <1024~65535>`로 바꾼다. 데몬은 실제 포트를 상태 폴더의 `http.json`에 적고, `meari dashboard`는 그것을 읽는다.
- **원격 서버(SSH):** 서버에서 데몬을 돌리고, 로컬 PC에서 **같은 포트로** 터널을 연다. 포트가 다르면 주소 검사에 걸려 403이다.
  ```sh
  ssh -L 47700:127.0.0.1:47700 서버      # 로컬 PC
  meari dashboard --no-open                # 서버에서. 나온 주소를 로컬 브라우저에 연다
  ```
- **API 토큰:** 데몬이 처음 뜰 때 상태 폴더에 `api.token`을 만든다. 대시보드와 트레이가 이것으로 데몬에 말한다. 바꾸려면 파일을 지우고 데몬을 다시 켠다.
  - **Linux:** 이 파일은 권한 600이어야 한다. 다른 사용자가 읽을 수 있으면 데몬이 시작을 거부하고 `chmod 600 <경로>`를 안내한다.
  - **Windows:** 권한을 따로 걸지 않고 상태 폴더의 권한에 기댄다. 상태 폴더를 사용자 프로필 밖(예: `D:\meari`)에 두면 다른 사용자가 토큰을 읽을 수 있으니, 기본 위치(`%LOCALAPPDATA%\meari`)에 둔다.
- **함께 알아 둘 위험:**
  - 브라우저 쿠키는 포트를 가리지 않는다. 같은 PC에서 다른 사람이 연 루프백 웹 서버에 접속하면 세션 쿠키가 그쪽으로 갈 수 있다. 다 쓰면 로그아웃한다.
  - HTTP를 거르는 광고 차단·보안 프로그램(예: AdGuard)이 대시보드 응답을 고칠 수 있다. 스크립트를 끼우고 보안 헤더(CSP)를 넓힌다. 2026-12-11 이 PC에서 확인했다. 대시보드는 그래도 동작하지만, 그런 프로그램의 필터링 예외에 `127.0.0.1`을 넣기를 권한다.

## 6. 자동 시작
데몬은 앞에서 도는 프로그램이다. 서비스 관리자로 띄운다.

### Linux (systemd 사용자 유닛)
`~/.config/meari/env`(권한 600)에 환경 변수를 `이름=값` 줄로 적는다. 그다음 `~/.config/systemd/user/meari.service`를 만든다.
```ini
[Unit]
Description=Meari sync daemon
After=network-online.target

[Service]
EnvironmentFile=%h/.config/meari/env
# glibc 할당기가 라운드 뒤 메모리를 OS에 돌려주게 한다(§3 메모리)
Environment=MALLOC_ARENA_MAX=2
Environment=MALLOC_MMAP_THRESHOLD_=131072
Environment=MALLOC_TRIM_THRESHOLD_=131072
ExecStart=%h/.cargo/bin/meari daemon
Restart=on-failure
RestartSec=30

[Install]
WantedBy=default.target
```
```sh
systemctl --user daemon-reload
systemctl --user enable --now meari
journalctl --user -u meari -f      # 로그
loginctl enable-linger "$USER"     # 로그인하지 않아도 돌게 하려면
```
`systemctl --user stop meari`는 SIGTERM을 보낸다. 데몬은 도는 라운드를 안전한 지점에서 멈춘다. 받는 중인 파일도 중간에서 멈추고 반쯤 받은 임시 파일을 지운다. 보통 몇 초, 늦어도 30초 안에 끝난다.

**할당기 설정:**
- **무엇을 하나:** 위 `Environment=` 세 줄은 glibc 할당기 설정이다.
  - 큰 메모리 블록을 늘 따로 잡아 해제할 때 OS에 돌려주게 한다.
  - 스레드별 메모리 영역을 둘로 묶는다.
- **직접 띄울 때:** 셸에서 직접 띄울 때도 같은 변수를 앞에 붙인다.
  ```sh
  MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=131072 MALLOC_TRIM_THRESHOLD_=131072 meari daemon
  ```
- **설정이 없을 때:** 동작은 같지만, 큰 볼트의 라운드 뒤에도 메모리를 쥐고 있다(§3).
- **Windows:** 할당기가 스스로 돌려주므로 따로 할 것이 없다.

### Windows (트레이와 작업 스케줄러)
`meari-tray`는 알림 영역의 아이콘이다. 데몬을 콘솔 창 없이 띄우고 끄며, 상태와 새 이슈를 보이고, 대시보드를 연다.
- **설치:** `cargo install --path crates/meari-tray`로 `meari.exe`와 같은 폴더(`%USERPROFILE%\.cargo\bin`)에 둔다. 트레이는 자기 옆의 `meari.exe`를, 없으면 PATH의 `meari`를 띄운다.
- **인자:** `--state-dir <폴더>`(CLI와 같은 규칙), `--start-daemon`(뜰 때 데몬이 꺼져 있으면 띄운다). 트레이는 상태 폴더마다 하나만 뜬다. 두 번째는 조용히 끝난다.

**로그온 때 띄우기.** 비밀값은 사용자 환경 변수로 둔다. 로그온할 때 트레이를 `--start-daemon`으로 띄우는 작업을 만든다. 트레이가 데몬을 콘솔 창 없이 띄운다.
```powershell
$tray     = "$env:USERPROFILE\.cargo\bin\meari-tray.exe"
$me       = "$env:USERDOMAIN\$env:USERNAME"
$action   = New-ScheduledTaskAction -Execute $tray -Argument "--start-daemon"
$logon    = New-ScheduledTaskTrigger -AtLogOn -User $me
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
$user     = New-ScheduledTaskPrincipal -UserId $me -LogonType Interactive -RunLevel Limited
Register-ScheduledTask -TaskName "Meari tray" -Action $action -Trigger $logon -Settings $settings -Principal $user
```
- **설정을 꼭 준다.** 설정이 없으면 작업 스케줄러가 작업을 72시간 뒤에 끝내고, 배터리로는 시작하지 않으며, 배터리로 바뀌면 멈춘다.
- **옛 데몬 작업이 있으면 먼저 지운다:** `Unregister-ScheduledTask -TaskName "Meari daemon"`. 둘이 함께 뜨면 늦은 쪽 데몬이 잠금 때문에 끝나고, 트레이가 시작 실패 알림을 띄운다(먼저 뜬 데몬은 그대로 돈다).
- 데몬 로그는 상태 폴더의 `daemon.log`다.

**트레이 쓰기.**
- **아이콘:** 초록 정상, 파랑 전송 중, 주황 확인할 이슈나 보류가 있음, 회색 데몬 꺼짐. 툴팁에 상태(`Meari: idle`, `Meari: syncing ↑1 ↓0`, `Meari: 2 open issues`)와 오류가 난 볼트를 보인다.
  - 처음에는 작업 표시줄의 숨겨진 아이콘(`^`) 안에 있을 수 있다. 끌어내 두면 보기 쉽다.
- **왼쪽 클릭**은 대시보드를 연다. **오른쪽 클릭** 메뉴는 `Open dashboard`, `Start daemon`, `Stop daemon`, `Quit tray`다.
- **`Quit tray`는 트레이만 끝낸다.** 데몬은 계속 돈다. 데몬을 끄려면 `Stop daemon`을 누른다(안전하게 멈춘다).
- **알림:** 새 이슈는 조회 한 번에 묶어서 알린다(`Meari: 2 new issues`). 트레이가 뜰 때 이미 있던 이슈는 알리지 않는다. 데몬을 띄우지 못하면 `Meari: daemon failed to start` 알림과 툴팁으로 이유를 알린다. 흔한 원인은 사용자 환경 변수에 자격 증명이 없는 것이다.
  - 지금은 알림의 출처가 "Windows PowerShell"로 보인다(설치 프로그램과 함께 고칠 예정). 설정에서 "Windows PowerShell" 알림을 끄면 Meari 알림도 보이지 않고 툴팁만 남는다.
- **작업 스케줄러에서 작업을 "끝내기"하지 않는다.** 트레이가 띄운 데몬까지 신호 없이 함께 끝날 수 있다. 메뉴로 끈다.
- **로그오프·시스템 종료:** 트레이가 띄운 데몬은 종료 신호를 받지 못하고 OS가 끝낸다(2026-12-11 확인). 비정상 종료에 대비한 설계라 손상은 없다. 다시 로그온하면 트레이가 새 데몬을 띄워 따라잡고, 받다 만 임시 파일(`.meari-xxxxxx.tmp`)은 다음 라운드가 지운다.

**트레이 없이 데몬만 띄우려면** 같은 설정으로 데몬 작업을 만든다. 콘솔 창이 함께 뜬다.
```powershell
$meari  = "$env:USERPROFILE\.cargo\bin\meari.exe"
$log    = "$env:LOCALAPPDATA\meari\daemon.log"
$action = New-ScheduledTaskAction -Execute $meari -Argument "daemon --log-file `"$log`""
Register-ScheduledTask -TaskName "Meari daemon" -Action $action -Trigger $logon -Settings $settings -Principal $user
```
- 창에서 Ctrl+C나 Ctrl+Break를 누르면 안전하게 멈춘다.
  - Git Bash 같은 셸에서 백그라운드로 띄운 데몬은 Ctrl+C를 받지 못할 수 있다(Windows가 셸의 "Ctrl+C 무시"를 자식 프로세스에 물려준다). 그때는 Ctrl+Break나 트레이의 `Stop daemon`으로 끈다(M5-g에서 확인).
- 창 닫기·로그오프·시스템 종료와 작업 "끝내기"는 OS가 기다려 주는 시간이 짧거나 없다. 이때도 위처럼 다시 켜면 손상 없이 따라잡는다.

## 7. 그 밖의 안내
- **CLI와 데몬을 같이 쓸 때:** 데몬 라운드가 도는 동안 `meari sync`는 잠금 때문에 거부될 수 있다(1초 동안 다시 시도). 반대로 `meari sync`가 도는 동안 데몬은 5초 뒤 다시 시도한다.
- **R2가 아닌 S3 저장소:** 큰 파일을 올리다 끊기면 멀티파트 업로드 조각이 남을 수 있다. R2는 기본으로 7일 뒤 정리한다. MinIO·AWS S3에서는 버킷 수명 주기 규칙으로 "미완료 멀티파트 업로드 정리"를 설정한다.
- **이벤트가 오지 않는 곳:** 네트워크 드라이브와 WSL의 `/mnt/c`에서는 반대편에서 바뀐 파일의 이벤트가 오지 않는다. 안전 스캔(15분)이 맞춘다.
- **Windows 감시 핸들:** 데몬이 볼트를 감시하는 동안에는 상위 폴더 이름 바꾸기나 외장 드라이브 "안전 제거"가 "사용 중"으로 막힐 수 있다. 데몬을 멈추고 한다.
- **절전에서 깨어날 때:** Linux는 재개를 알아채고 바로 원격을 확인한다. Windows는 재개를 따로 알아채지 못해 재개 로그가 없다. 그래도 다음 원격 확인과 실패 재시도로 늦어도 30초 안에 따라잡는다.
- **겹치는 볼트 루트는 지원하지 않는다:** 같은 폴더, 또는 한쪽이 다른 쪽의 상위·하위인 폴더를 여러 볼트나 여러 상태 폴더의 루트로 쓰지 않는다. 잠금이 따로라서 한쪽의 정리가 다른 쪽이 받는 중인 임시 파일을 지울 수 있다. 그 파일은 다음 라운드에 다시 받으므로 내용을 잃지는 않는다.
