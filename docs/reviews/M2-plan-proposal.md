# M2 계획 검토 및 결정 제안서

- **작성일:** 2026-11-25
- **검토 대상:** [docs/plans/M2.md](../plans/M2.md) (v2, 어드바이저 검토 및 `object_store 0.14.2` 빌드 확인 반영본)
- **검토 기준:** [CONSTITUTION.md](../CONSTITUTION.md), [engineering-rules.md](../engineering-rules.md), [data-spec.md](../data-spec.md), [storage/interface.md](../modules/storage/interface.md), [daemon/interface.md](../modules/daemon/interface.md), `crates/meari-core`·`crates/meari-index` 현재 코드 및 `object_store-0.14.2` 실제 소스

---

## 1. 총평

M2 계획(v2)은 어드바이저 검토(K1~K10)와 실제 Windows 빌드 검증까지 거치면서 데이터 유실·볼트 잠김으로 이어질 수 있는 핵심 위험을 거의 모두 사전에 막아 두었습니다. 단계 분할(`M2-0 → a → b → c → d → e`)과 작업 단위(작업 1개 = 워커 1회), 계약 변경과 구현을 같은 턴에 묶는 전략도 M1의 경험이 잘 반영되어 있습니다.

**전체 계획 방향에 찬성**하며, 아래 두 가지를 제안합니다.
1. 리드가 요청한 **결정 8건(U1~U8)**에 대한 권장안과 적용 조건 (§2)
2. `object_store-0.14.2` 실제 소스와 현재 크레이트 코드를 대조해 확인한 **구현 전 보완점 7건** (§3)

---

## 2. 사용자 결정 8건(U1~U8)에 대한 제안

| 번호 | 항목 | 권장 선택 | 핵심 조건 / 보완 포인트 |
| :--- | :--- | :--- | :--- |
| **U1** | S3 클라이언트 | **채택** (`object_store` 0.14 + `tokio-util`, `futures-util`, `bytes`, `tokio/time`) | `default-features = false, features = ["aws"]` 명시, R2 path-style 고정, `allow_http`는 로컬 루프백/명시 옵션 한정 |
| **U2** | 실제 검증 환경 | **채택** (R2 테스트 전용 버킷 + 버킷 전용 토큰) | 토큰 권한은 테스트 버킷 `Object Read & Write`로 최소화, 로컬 MinIO는 선택 |
| **U3** | 설정 방식 | **채택** (M2는 환경 변수 + CLI 플래그만) | U6 채택 시 `vault add`에도 엔드포인트·버킷이 필요함을 CLI 안내에 명시 |
| **U4** | 외래 키 & 스키마 버전 | **채택** (`ON DELETE CASCADE` + `PRAGMA user_version`) | 지원하지 않는 `user_version`(상위 버전)일 때 즉시 오류 처리 규칙 명시 |
| **U5** | 위험한 실행 승인 | **채택** (종료 코드 3 + `--accept <토큰>`) | 토큰 계산을 `(사유 + 개수 + 요약 경로)` 대신 **정렬된 영향 키 목록 BLAKE3 해시**로 강화 권장 |
| **U6** | 볼트별 원격 식별자 | **채택** (`vaults` 행에 엔드포인트 + 버킷 저장) | 저장·비교 시 엔드포인트 정규화(스킴·호스트 소문자, 끝 `/` 제거) 필수 |
| **U7** | 동시 실행 막기 | **채택** (MSRV `1.85 → 1.89`, `File::try_lock`) | 블로킹 `lock()` 대신 **`try_lock()`** 사용, 잠금 파일은 **상태 폴더 하위**(`locks/<vault_id>.lock`)에 배치 |
| **U8** | ~78 GiB 초과 파일 | **채택** (해당 키만 건너뛰고 보고) | `SyncReport`에 전용 사유로 명시 보고(침묵 건너뜀 금지) |

### 항목별 상세 근거

#### U1. S3 클라이언트: `object_store` 0.14 채택
- **근거:** 네트워크가 차단된 워커에게 SigV4 서명·멀티파트 XML 직렬화·부분 재시도·S3 오류 해석을 `rusty-s3` + `reqwest`로 직접 짜게 하면 검증 비용과 버그 위험이 훨씬 큽니다. `object_store 0.14.2`가 이미 Windows에서 MSRV 1.85·resolver 3으로 빌드 성공했고, `S3ConditionalPut::ETagMatch`가 기본값임도 확인되었습니다.
- **추가 조건 3가지:**
  1. `object_store-0.14.2/Cargo.toml`을 확인하면 **`default = ["fs"]`**가 켜져 있어 `walkdir`, `nix`, `windows-sys`가 불필요하게 따라옵니다. 루트 `Cargo.toml`에 반드시 `default-features = false, features = ["aws"]`로 지정하세요.
  2. Cloudflare R2 기본 엔드포인트(`https://<accountid>.r2.cloudflarestorage.com`)는 path-style입니다. `with_virtual_hosted_style_request(false)`를 명시적으로 고정해 두는 편이 안전합니다.
  3. `object_store`의 `ClientOptions` 기본값은 `allow_http = false`(HTTPS 강제)입니다. 로컬 MinIO(`http://127.0.0.1:9000`)를 테스트할 수 있게 하되, 원격 평문 전송 실수를 막기 위해 `allow_http`는 루프백 주소(`127.0.0.1`, `localhost`, `[::1]`)이거나 `MEARI_S3_ALLOW_HTTP=1` 같은 명시적 테스트 설정일 때만 허용하세요.

#### U2. 실제 S3 검증 환경: R2 테스트 전용 버킷 + 전용 API 토큰
- **근거:** M2 완료 기준이 "실제 R2 연동 및 100 MB 이상 왕복 검증"이므로 전용 테스트 버킷은 필수입니다.
- **실행 메모:** 사용자가 Cloudflare 대시보드에서 테스트 전용 버킷(예: `meari-test`)과 **그 버킷 하나에만 권한이 묶인 API 토큰(Object Read & Write)**을 발급해 터미널 환경 변수로 넘겨야 합니다. 로컬 MinIO는 오프라인 반복 테스트가 필요할 때 선택적으로 붙이면 충분합니다.

#### U3. 설정 방식: 환경 변수 + CLI 플래그
- **근거:** M2는 수동 1회 CLI 검증 단계이며, 비밀값을 디스크에 저장하지 않는 편이 보안·범위 통제 모두에서 깔끔합니다.
- **주의점:** U6을 채택하면 `vault add <id> <path>` 실행 시점에도 `MEARI_S3_ENDPOINT`·`MEARI_S3_BUCKET`을 읽어야 합니다(비밀 키는 불필요). `vault add` 시 두 값이 빠져 있으면 어떤 환경 변수가 필요한지 명확히 안내하고, 필요하면 `--endpoint`·`--bucket` 플래그 오버라이드도 허용하면 CLI 사용성이 좋아집니다.

#### U4. 외래 키 + 스키마 버전 (`PRAGMA user_version`)
- **근거:** `entries`와 `inbox_issues`에 `REFERENCES vaults(vault_id) ON DELETE CASCADE`를 걸면 미등록 볼트 행 삽입이 DB 레벨에서 차단되고, M4의 볼트 삭제 시 고아 행 누수도 구조적으로 사라집니다.
- **세부 조건:** `PRAGMA user_version = 1`을 도입할 때, 파일 DB를 열며 버전이 `0`이면(신규 DB) DDL 적용 후 `1`로 설정하고, `1`보다 크면 "더 새로운 버전의 Meari가 만든 DB"로 판단해 즉시 `IndexError::Backend`를 반환하도록 계약에 못 박아 두세요.

#### U5. 위험한 실행 승인 (`--accept <토큰>`, 종료 코드 3)
- **근거:** Hold(대량 생성·업로드·삭제)와 K4(한쪽이 통째로 빔)를 같은 승인 모델로 통일하고, clap 사용법 오류(2)와 겹치지 않게 종료 코드 3을 쓰는 설계가 매우 깔끔합니다.
- **개선 제안 (중요):**
  - 현재 초안의 토큰 구성은 `(사유 + 개수 + 요약 경로)`입니다. 이 경우 같은 폴더 안에서 201개 파일이 삭제되어 Hold가 뜬 뒤, 사용자가 `--accept`를 입력하는 사이에 **다른 파일 1개가 추가 삭제되고 기존 1개가 복구되면 개수(201)와 요약 경로가 그대로라 토큰이 일치**할 수 있습니다.
  - 이미 워크스페이스에 `blake3`가 있으므로, **`(사유 태그 + 정렬된 영향 EntryKey 목록 [+ K4 유형])`의 BLAKE3 다이제스트 앞 8~12 hex 문자**를 토큰으로 쓰면 구현은 몇 줄로 동일하게 단순하면서 계획이 파일 하나라도 바뀌면 토큰이 확실히 달라집니다.
  - 또한 Base가 200개를 초과하는데 로컬 루트가 통째로 빈 경우처럼 **K4와 MassDelete Hold가 동시에 해당할 때**의 동작(K4 거부 토큰과 Hold 토큰을 순차로 2회 확인할지, K4 승인 시점의 빈 쪽 허용을 별도 사유로만 다룰지)을 `daemon/interface.md` §5에 한 줄 명시해 두세요.

#### U6. 볼트별 원격 식별자 (`data-spec.md` 변경)
- **근거:** 테스트 버킷과 운영 버킷을 환경 변수로 오가다 버킷을 잘못 지정해 원격이 비어 보이는 사고를 DB 차원에서 막아 줍니다. M2 단계에서 `vaults` 스키마를 확정해 두는 편이 마이그레이션 비용도 적습니다.
- **세부 조건:**
  - `data-spec.md` §3 ① `vaults` 테이블에 `remote_endpoint TEXT NOT NULL`, `remote_bucket TEXT NOT NULL` 컬럼(및 `VaultRecord`의 대응 필드)을 추가합니다.
  - `https://abc.r2.cloudflarestorage.com` vs `https://abc.r2.cloudflarestorage.com/`처럼 끝 슬래시나 대소문자 차이만으로 불일치 거부가 나지 않도록, **엔드포인트 정규화 순수 함수**(스킴·호스트 소문자화, 끝 `/` 제거)를 등록과 검증 양쪽에서 공통으로 사용하세요.

#### U7. 같은 볼트 동시 실행 막기: MSRV `1.85 → 1.89` + `std::fs::File::try_lock`
- **근거:** 현재 개발 툴체인이 이미 stable `1.100`이고, `std::fs::File::lock` / `try_lock`은 Rust 1.89에서 표준화되어 외부 크레이트(`fs2`/`fd-lock`) 없이 Windows·Linux 모두에서 프로세스 비정상 종료 시 OS가 자동 해제하는 안전한 잠금을 얻을 수 있습니다.
- **필수 세부 조건 3가지:**
  1. **`lock()`이 아니라 `try_lock()`을 사용하세요.** CLI(`meari sync <vault>`)에서 다른 프로세스가 이미 실행 중일 때 무한 대기하면 멈춘 것처럼 보입니다. `TryLockError::WouldBlock`이면 즉시 오류 메시지 + 종료 코드 1로 끝내야 합니다.
  2. **잠금 파일 위치는 상태 폴더 하위(`locks/<vault_id>.lock`)로 고정하세요.** "작업 폴더 무오염" 원칙상 볼트 폴더 안에 잠금 파일을 두면 안 됩니다.
  3. **종료 시 잠금 파일을 삭제하지 마세요.** 파일 핸들을 닫으면 OS가 락을 해제합니다. 잠금 파일을 삭제하면 다른 프로세스의 `open`과 `try_lock` 사이에 새 inode/파일이 만들어지는 레이스가 생깁니다.

#### U8. 멀티파트 상한(~78 GiB) 초과 파일: 그 키만 건너뛰고 보고
- **근거:** 초대용량 파일 하나 때문에 볼트 전체 동기화가 영구 중단되는 것보다, 해당 키만 건너뛰고 `SyncReport`에 사유(예: `FileTooLarge { size, limit }`)를 명확히 출력하는 편이 실용적이고 안전합니다.

---

## 3. M2 계획(v2) 기술 보완 제안 (구현 전 반영 권장)

실제 코드와 `object_store-0.14.2` 소스를 대조해 확인한 7가지 보완 포인트입니다. 모두 M2-0 계약 갱신 또는 각 단계 작업 명세에 한두 줄씩만 반영하면 워커 오해와 런타임 버그를 미리 줄일 수 있습니다.

### 1) `object_store-0.14.2` 오류 매핑의 실전 함정 (M2-b `b-01`)
`object_store-0.14.2` 소스를 직접 확인한 결과, 오류 변환 시 아래 두 가지를 명세에 명시해야 합니다.
- **HTTP 409 Conflict의 매핑:** `src/client/retry.rs:171`은 `409 Conflict`를 `object_store::Error::AlreadyExists`로 변환합니다. 그리고 `src/aws/mod.rs:283~287` 주석처럼 S3/R2는 동시 `If-Match` 경합 시 `409`를 돌려줄 수 있는데, 장부용 클라이언트는 재시도가 `0`이므로 이 `409`가 그대로 `Error::AlreadyExists`로 올라옵니다. 따라서 `PutMode::Create`뿐 아니라 **`PutMode::Update`에서도 `Error::AlreadyExists | Error::Precondition`을 `StorageError::PreconditionFailed`로 매핑**하되, `Unconditional`/`head`/`get_stream`에서는 `PreconditionFailed`로 오인하지 않도록 연산 맥락을 구분해 매핑하는 편이 안전합니다.
- **`Error::Generic` 내부의 `TransientNetwork` vs `Other` 판별:** `src/client/retry.rs:183`은 5xx·429·타임아웃·연결 실패·400 Bad Request를 모두 `Error::Generic { store, source }`로 감쌉니다. 게다가 `RetryError`는 `pub(crate)`이고, 공개 타입은 `object_store::client::HttpError`뿐입니다(`src/client/mod.rs:33, 56`). 따라서 b-01 명세에 `Error::Generic`의 `source()` 체인에서 `HttpError`(연결/타임아웃/중단)를 우선 식별해 `TransientNetwork`로 분류하고, HTTP 5xx·429와 4xx(`Other`)를 어떻게 구분할지 명확히 적어 두어야 K2 커밋 복구와 재시도 분기가 의도대로 동작합니다.

### 2) 다운로드 `set_modified`와 K9 `stat` 순서 고정 (M2-c `c-02`, E8)
M2 계획의 `c-02`("교체 직전에 stat한 `size`·`mtime_ns`를 담는다")와 `E8`("다운로드한 파일의 수정 시각은 원격 `mtime_ns`로 맞춘다")를 결합할 때 **순서가 결정적**입니다.
- 반드시 아래 순서를 고정해야 합니다:
  1. `.meari-*.tmp`에 스트리밍 쓰기 + 해시 계산
  2. `sync_all` + 기대 해시 일치 확인
  3. **`File::set_modified(원격 mtime_ns)` 적용** (음수·범위 초과·OS 미지원 시 경고 로그 후 best-effort 진행, 실패로 중단하지 않음)
  4. **`set_modified` 이후 실제 파일시스템에 기록된 `metadata()`를 `stat`해 `(size, mtime_ns)` 취득**
  5. 원자적 교체(`persist_noclobber` / 재확인 후 `persist`)
- 반대로 `stat` 뒤에 `set_modified`를 하거나 원격 `mtime_ns`를 그대로 인덱스에 넣으면, 파일시스템별 타임스탬프 해상도 차이(NTFS 100ns, ext4 ns, exFAT 2s 등) 때문에 다음 라운드 스캔에서 `(size, mtime_ns)` 캐시가 빗나가 모든 다운로드 파일이 불필요하게 재해싱됩니다.

### 3) 원격 이름 검증 규칙의 OS 기준 통일 (M2-0 / M2-d)
`docs/plans/M2.md` 안에서 두 문장의 기준이 미세하게 엇갈립니다.
- 48행(규범): *"원격에서 온 이름은 경로 구성 요소로 검증한다(구분자·`.`·`..`·빈 이름, **Windows에서 쓸 수 없는 문자·예약어·끝의 점·공백**)"*
- 103행(M2-d): *"**이 OS에서 쓸 수 없는 원격 이름**, Windows의 대소문자 충돌..."*
- **제안:** 공통 안전 규칙(빈 이름, `/`, `\`, NUL, `.`, `..`)은 **모든 OS에서 항상 거부**하고, Windows 전용 규칙(금지 문자 `<>:"|?*`, 제어 문자, `CON`/`PRN`/`AUX`/`NUL`/`COM1..9`/`LPT1..9`, 끝의 `.`/공백)은 **Windows 실행 시 제외 집합(K5)으로 건너뛰되**, 검증 함수 자체는 `check_windows_rules: bool` 같은 인자를 받는 순수 함수로 구현해 Linux에서도 Windows 규칙 테스트를 모두 돌릴 수 있게 하면 깔끔합니다.

### 4) K2 커밋 복구의 이중 경합 한계 명시 (M2-d / 알려진 한계)
K2("커밋 실패 시 장부 재조회 후 이번 라운드 시도 장부와 비교")는 타임아웃 직후 다른 기기가 커밋하지 않은 일반 상황을 완벽히 해결합니다. 다만 아래 **이중 경합 시나리오**가 남아 있습니다.
- 기기 A가 충돌 사본(`bar (A).txt`)을 포함한 장부 M1을 커밋 → 서버에는 성공했지만 응답 타임아웃 → 그 직후 기기 B가 M1 위에 M2를 커밋 → A가 재조회하면 M2 ≠ M1이라 재판정으로 진입 → A의 로컬에는 아직 원래 `bar.txt`만 있고 원격에는 이미 `bar (A).txt`가 있으므로 재판정 결과 **`bar (A 2).txt`**가 하나 더 만들어지고 `bar (A).txt`도 다운로드됨.
- 데이터 유실은 없으며 매우 드문 타이밍이지만, M2 "알려진 한계"에 한 줄 기록해 두면 설계 경계가 명확해집니다.

### 5) 커밋 전 업로드 중 파일 변경(K6)의 오류 변형 분리 (M2-d `EngineError`)
M2 계획 96행은 "스캔과 업로드 사이에 파일이 바뀌면 K6 I/O 오류로 끝내 저장소 확정을 막고, 커밋 전 업로드 실패는 라운드를 중단한다"고 정했습니다. M2 수동 CLI에서는 단순하고 안전한 판단입니다.
- 다만 이 경우를 일반 `EngineError::Storage` / `EngineError::Io`와 섞지 말고 **`EngineError::FileChangedDuringUpload { path }`** 같은 전용 변형으로 분리해 두면:
  - M2 CLI에서 "네트워크 오류" 대신 "동기화 중 로컬 파일이 변경되어 안전하게 중단했습니다. 다시 실행하세요."라고 정확히 안내할 수 있고,
  - M3 상주 데몬에서는 이 오류를 받아 재스캔으로 자연스럽게 재시도할 수 있습니다.

### 6) 사소한 구현 명세 정돈 2건
- **K1 시각 단조 증가:** `updated_at_ms = now_ms.max(prev.updated_at_ms.saturating_add(1))`로 `saturating_add` 사용을 명시(`engineering-rules.md` §3.2 정수 산술 규칙 준수).
- **M2-d 통합 테스트 표현:** 111행의 *"임시 폴더 두 개 + 메모리 저장소 + **메모리 인덱스**"*는 새 `InMemoryStateIndex` 구현체를 만드는 뜻이 아니라 기존 **`SqliteStateIndex::open_in_memory()`**를 쓰는 것임을 명세에 명시해 워커가 불필요한 구현을 추가하지 않도록 합니다.

### 7) M2-0 문서·설정 일괄 동기화 체크리스트
U4·U6·U7이 승인되면 M2-0에서 아래 파일들을 한 번에 맞춰 문서와 코드의 드리프트를 막는 것을 권장합니다.
- `Cargo.toml`: `rust-version = "1.89"`, `object_store = { version = "0.14", default-features = false, features = ["aws"] }` 및 승인된 의존성 추가
- `docs/data-spec.md`: `vaults`에 `remote_endpoint`·`remote_bucket` 추가, `entries`·`inbox_issues`에 `FOREIGN KEY (vault_id) REFERENCES vaults(vault_id) ON DELETE CASCADE` 반영
- `docs/modules/storage/overview.md`: 블롭 키 예시 `blobs/b3/...` → `blobs/1/...` 정정
- `docs/STATUS.md` §3: 확정된 M2 단계 목록 반영

---

## 4. 다른 PC에서 이어서 개발·검증하기 위한 준비 제안

다른 PC(Windows 또는 Linux)에서 M2 개발, `object_store` 빌드, 실제 R2 검증(`e-02`)을 곧바로 이어서 돌리려면 아래 항목을 함께 정리해 두는 것을 권장합니다.

### 1) 저장소 동기화·git 상태 확인 (이동 전)
- 현재 `docs/plans/M2.md`와 이 제안서(`docs/reviews/M2-plan-proposal.md`)는 아직 커밋 전 상태입니다. 다른 PC로 옮기기 전에 커밋·푸시하거나(또는 OneDrive 동기화 완료 확인 후) 이동해야 계획과 제안이 그대로 이어집니다.
- `.gitignore`에 따라 아래 항목은 **git에 포함되지 않고 PC마다 따로 관리**됩니다:
  - `.cargo/config.toml` (현재 PC는 OneDrive 밖 `target-dir = "C:/cargo-target/meari"` 지정)
  - `.claude/` (Claude Code 훅·어드바이저 로컬 설정)
  - `.work/` (워커 작업 명세·로그·어드바이저 기록)

### 2) 다른 PC별 빌드 툴체인 요구사항 (`aws-lc-sys` 및 MSRV 1.89)
- **공통:** `rustup`으로 Rust **stable 1.89 이상** 설치 (`rust-toolchain.toml`이 `stable` + `clippy`, `rustfmt`, `rust-analyzer`를 지정함).
- **Windows PC:**
  - Visual Studio Build Tools (C++ MSVC 툴체인 — `aws-lc-sys` 빌드 필요).
  - PowerShell 7 (`pwsh.exe`, Microsoft Store 별칭 대신 공식 MSI 설치 권장 — 샌드박스·워커 스크립트 호환).
  - 저장소가 OneDrive 폴더 아래라면 `.cargo/config.toml`을 만들어 OneDrive 밖으로 빌드 산출물을 분리:
    ```toml
    [build]
    target-dir = "C:/cargo-target/meari"
    ```
  - Codex 워커(`scripts/worker.ps1`)를 돌리려면 Codex CLI(`codex` PATH 등록, `CODEX_EXE` 지정, 또는 Codex 데스크톱 앱)가 필요합니다.
- **Linux PC (또는 WSL):**
  - C 컴파일러(`gcc` 또는 `clang`)와 `cmake` 설치(`object_store 0.14.2`의 `aws-lc-sys` 빌드에 필요; 예: Debian/Ubuntu 기준 `sudo apt install build-essential cmake pkg-config`).
  - OneDrive 동기화로 Windows용 `.cargo/config.toml`(`C:/cargo-target/meari`)이 딸려 왔다면 Linux에서는 삭제하거나 `/tmp/meari-target` 같은 경로로 바꿔야 합니다.
  - 현재 `scripts/worker.ps1`는 PowerShell 기반이므로, Linux PC에서는 주로 **빌드·단위/계약 테스트·실제 R2 교차 동기화 검증(`meari sync`)** 용도로 쓰거나 `pwsh`를 설치해 사용합니다.

### 3) R2 테스트 자격 증명 이식 (비밀값은 저장소 밖에만 보관)
- R2 테스트 버킷의 API 키·시크릿은 **저장소·OneDrive 폴더 안에 저장하지 않습니다**(`.env` 파일도 프로젝트 폴더에 두지 않음).
- M2-0 또는 M2-e에서 저장소에는 값이 비어 있는 템플릿(`.env.example` 등)만 두는 것을 제안하며, 각 PC에서는 로컬 터미널 세션이나 OS 사용자 환경 변수로만 주입합니다.

**Windows (PowerShell 7):**
```powershell
$env:MEARI_S3_ENDPOINT = "https://<ACCOUNT_ID>.r2.cloudflarestorage.com"
$env:MEARI_S3_REGION = "auto"
$env:MEARI_S3_BUCKET = "<TEST_BUCKET>"
$env:MEARI_S3_ACCESS_KEY_ID = "<ACCESS_KEY_ID>"
$env:MEARI_S3_SECRET_ACCESS_KEY = "<SECRET_ACCESS_KEY>"
$env:MEARI_DEVICE_NAME = "win-pc-a"   # PC마다 고유 이름 (Windows 파일명 안전 문자)
```

**Linux (bash / zsh):**
```bash
export MEARI_S3_ENDPOINT="https://<ACCOUNT_ID>.r2.cloudflarestorage.com"
export MEARI_S3_REGION="auto"
export MEARI_S3_BUCKET="<TEST_BUCKET>"
export MEARI_S3_ACCESS_KEY_ID="<ACCESS_KEY_ID>"
export MEARI_S3_SECRET_ACCESS_KEY="<SECRET_ACCESS_KEY>"
export MEARI_DEVICE_NAME="linux-pc-b"
```

> 실제 S3 계약 테스트(`#[ignore]`)는 `M2.md` 계획대로 별도 접두어 환경 변수(`MEARI_S3_TEST_*`)를 쓰므로, 수동 CLI 실행용 버킷과 섞이지 않게 테스트 실행 전 전용 변수를 설정해 돌립니다.

### 4) 2대 PC 교차 검증 시나리오 제안 (`M2-e` `e-02` 보강)
한 PC에서 `--state-dir` 2개로 기기 둘을 흉내 내는 기본 점검에 더해, 다른 PC(특히 Windows ↔ Linux)가 있으면 아래 4가지를 추가로 확인하는 것을 제안합니다.
1. **기본 상태 폴더 자동 분리:** `--state-dir`를 생략했을 때 Windows는 `%LOCALAPPDATA%\meari`, Linux는 `$XDG_DATA_HOME/meari` 또는 `~/.local/share/meari`에 `state.db`와 `locks/<vault_id>.lock`이 생성되는지 확인(볼트 폴더 무오염).
2. **수정 시각(`mtime_ns`) 왕복 안정성:** PC A에서 올린 파일을 PC B가 받은 뒤, PC B에서 바로 `meari sync`를 한 번 더 돌렸을 때 **불필요한 재해싱·재업로드 없이 즉시 무변경 종료**되는지 확인(§3-2 `set_modified → stat` 순서 검증).
3. **OS 간 이름·대소문자 경계:** Linux에서 대소문자만 다른 두 파일(`Note.txt`, `note.txt`)이나 Windows 금지 문자 파일을 올렸을 때 Windows PC가 기존 파일을 덮어쓰거나 원격 휴지통으로 보내지 않고 **제외 집합(K5)으로 건너뛰고 `SyncReport`에 보고**하는지 확인.
4. **버킷 오지정 방어 (U6):** PC B에서 `MEARI_S3_BUCKET`을 일부러 다른 이름으로 바꿔 실행했을 때 원격이 빈 것으로 오인해 삭제하지 않고 **원격 식별자 불일치로 즉시 거부**되는지 확인.

---

## 5. 리드(Claude)에게 바로 전달할 회신 초안

### A. 현재 PC의 기존 Claude 세션에 바로 답할 때

> M2 계획(v2) 검토했고 전체 방향에 동의합니다. U1~U8은 아래대로 확정하고, 세부 보완 사항은 `docs/reviews/M2-plan-proposal.md`를 참고해 M2-0 계약과 각 작업 명세에 반영해 주세요.
>
> - **U1:** `object_store` 0.14 채택 (`default-features = false, features = ["aws"]`, R2 path-style 고정, `allow_http`는 루프백/명시 테스트 옵션 한정)
> - **U2:** R2 테스트 전용 버킷과 그 버킷 전용 API 토큰으로 검증 진행 (준비 여부: <준비됨 / M2-b 전까지 준비 예정>)
> - **U3:** M2는 환경 변수 + CLI 플래그만 사용 (`vault add`에도 엔드포인트·버킷 필요 안내 포함)
> - **U4:** `ON DELETE CASCADE` 외래 키 + `PRAGMA user_version` 적용 (상위 버전 DB는 오류 반환)
> - **U5:** 종료 코드 3 + `--accept <토큰>` 채택. 토큰은 `(사유 + 정렬된 영향 EntryKey 목록)`의 BLAKE3 앞 8~12 hex로 계산
> - **U6:** `vaults`에 원격 엔드포인트·버킷 저장(`data-spec.md` 갱신), 엔드포인트 정규화 후 비교
> - **U7:** MSRV `1.85 → 1.89` 상향 후 `File::try_lock()` 사용, 잠금 파일은 상태 폴더 하위 `locks/<vault_id>.lock`(종료 시 삭제 안 함)
> - **U8:** 78 GiB 초과 파일은 건너뛰고 `SyncReport`에 전용 사유로 보고
>
> 위 기준으로 `STATUS.md` §3 갱신하고 M2-0부터 진행해 주세요.

### B. 다른 PC에서 새 Claude 세션을 열어 이어서 시작할 때

> `docs/STATUS.md`, `docs/plans/M2.md`, `docs/reviews/M2-plan-proposal.md`를 먼저 읽고 이어서 진행해 주세요.
> M2 계획(v2)의 U1~U8은 `docs/reviews/M2-plan-proposal.md` §2·§5-A 기준으로 확정합니다(U2 R2 테스트 버킷 준비 여부: <준비됨 / M2-b 전까지 준비 예정>).
> `M2-plan-proposal.md` §3의 기술 보완 7건과 §4의 크로스 PC 환경 요구사항(예: `.env.example` 등)도 함께 반영해 `STATUS.md` §3을 갱신하고 M2-0부터 시작해 주세요.
