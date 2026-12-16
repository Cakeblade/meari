# 프로젝트 진행 현황 및 인수인계 (STATUS.md)

이 문서는 다른 PC나 새로운 작업 세션에서 곧바로 이어서 개발할 수 있도록 지금까지 확정된 의사결정 사항과 다음 작업 순서를 요약한 문서다.

---

## 1. 현재 완료된 작업 요약
프로젝트의 기획 배경([CONCEPT.md](./CONCEPT.md))을 바탕으로 **코드 구성 헌법([CONSTITUTION.md](./CONSTITUTION.md))**, **구현 및 검증 규범([engineering-rules.md](./engineering-rules.md))**, **4대 핵심 모듈의 개념 설계(`overview.md`) 및 고정 입출력 명세(`interface.md`)**, **데이터 규격([data-spec.md](./data-spec.md))**, **기술 스택([tech-stack.md](./tech-stack.md))** 문서화를 완료했으며, **6크레이트 설계 기준 Cargo Workspace 초기 스캐폴딩**(`meari-tray`는 M4에서 추가)과 `meari-core`의 전체 도메인 모델·트레이트·API DTO 정의까지 생성을 마쳤다.

이후 M1을 마쳤다(2026-11-25). `meari-core`의 순수 정책 4종(경로 필터, 충돌 사본 이름, GC 판정기, 3-Way 동기화 판정기), 7바이트 봉투 장부 코덱, 조건부 쓰기 메모리 저장소, SQLite 로컬 인덱스를 구현하고, 두 기기·네 기기 통합 시나리오까지 워크스페이스 테스트 56개로 검증했다. 외부 평가서는 [reviews/M1-review.md](./reviews/M1-review.md).

개발은 **리드(Claude)·워커(GPT, Codex CLI)·어드바이저(Gemini, Antigravity CLI)** 구조로 진행한다. 리드는 단계를 계획하고 계약 테스트를 먼저 쓰며, 워커는 작업 명세 하나씩 구현하고, 어드바이저는 설계 분기점에서 검토한다. 운영 규칙은 [CLAUDE.md](../CLAUDE.md)(리드)·[AGENTS.md](../AGENTS.md)(워커), 코드 작성·리뷰 기준은 [CONSTITUTION.md](./CONSTITUTION.md)(최상위 헌법)와 [engineering-rules.md](./engineering-rules.md)(세부 규범), 이를 코드로 강제하는 하네스는 `scripts/`와 `.claude/settings.json`에 있다.

---

## 2. 확정된 핵심 설계 결정 (Why & What)

### ① 무서버 백엔드 및 스토리지 선정: Cloudflare R2 단독
* **결정:** 별도의 중계 서버나 외부 RDB(Lambda+RDS, 서버리스 DB 등)를 두지 않고, 순수 오브젝트 스토리지 하나와 로컬 임베디드 인덱스만으로 비동기·동시 동기화를 모두 처리한다.
* **동시성 해결:** 상시 켜둘 기기 없이 버킷 내 `vaults/<id>/manifest` 파일이 최신 공용 장부 역할을 하며, 여러 기기가 동시에 켜져 있을 때는 가벼운 `HEAD (ETag)` 폴링과 `PutObject`의 **`If-Match` 조건부 쓰기(낙관적 락)** + *"블롭 선행 업로드 → 장부 최후 1회 갱신"* 규칙으로 경합과 불완전 전송을 막는다.
* **벤더 선정:** Egress(다운로드 트래픽) 요금 평생 0원, 넉넉한 월 무료 요청(쓰기 100만/읽기 1,000만 건), `PutObject`의 원자적 `If-Match` 지원을 모두 갖춘 **Cloudflare R2**를 주력 타겟으로 확정했다(표준 S3 인터페이스로 구현해 AWS S3, Tigris, 개인 MinIO와도 호환 유지 / `If-Match` 미지원인 Backblaze B2·Garage 및 조기 삭제 위약금이 있는 Wasabi는 배제).

### ② 볼트 모델 및 동기화·삭제 정책
* **위치 독립 다중 볼트:** 원격 장부에는 볼트 루트 기준 상대 경로만 기록하므로 Windows와 Linux에서 드라이브·폴더 구조·이름이 완전히 달라도 자유롭게 1:1 매핑된다(단, 동일 기기 내 두 볼트의 로컬 절대 경로가 부모-자식 포함 관계인 것만 차단).
* **작업 폴더 무오염:** 로컬 상태 DB나 설정은 볼트 내부에 숨김 폴더로 만들지 않고 OS 앱 데이터 경로에서 통합 관리한다.
* **3-Way 판정 및 충돌 분리:** `(size, mtime)` 변경 파일만 해싱한 뒤 `(Base, Local, Remote)` 3-Way 비교를 수행하며, 동시 수정 충돌 시 덮어쓰지 않고 기기명을 붙인 사본(`파일명 (기기명).확장자`)으로 분리 보존한다.
* **원격 논리적 휴지통 + GC:** 로컬 삭제 시 디스크에서는 즉시 지우되, 원격 버킷에서는 블롭 복사 없이 장부 내 휴지통(Trash) 목록으로만 전환한다. 보관 기한 만료 시 정리하며, 휴지통 용량·개수가 임계치를 넘기면 사용자 알림 승인 후 미참조 고아 블롭만 `DELETE`한다.

### ③ 데몬 동작 및 무설정 내장 필터
* **자원 절약 루프:** 시작 시 1회 Catch-up 스캔 후 평상시에는 OS 커널 파일 이벤트(`notify`)만 구독하며 대기하고, 변경 발생 시 1~2초 모아치기(Debounce)로 묶음 처리한다.
* **내장 필터 & 안전 브레이크:** 별도 `.ignore` 파일 작성 강제 없이 오피스/OS 임시·잠금 파일(`~$*`, `*.part`, `Thumbs.db` 등)과 OS 종속 개발 부산물(`node_modules`, `__pycache__`, 내부에 `pyvenv.cfg`나 `CACHEDIR.TAG` 표식이 있는 폴더)을 기본 제외한다. 단일 배치에서 비정상적인 대량 생성·삭제가 감지되면 전송을 보류(Hold)하고 사용자 결재를 기다린다.

### ④ 프론트엔드 및 바이너리 분리 구조
* **바이너리 이원화:** 헤드리스 Linux 서버 호환을 위해 그래픽 의존성이 없는 본체 **`meari`(데몬 + 로컬 웹 서버 + CLI 통합)** 와 데스크톱 전용 **`meari-tray`(시스템 트레이 + OS 토스트 알림)** 두 실행 파일로 분리한다.
* **No-Node 온디맨드 웹 대시보드:** 상주 GUI/웹뷰를 배제해 평소 추가 RAM을 0MB로 유지한다. Node.js 생태계 없이 순수 Rust(`axum` + `askama` 템플릿 + `HTMX`)로 구현하며, 브라우저로 열었을 때 **사라지지 않는 이슈 보관함(Inbox)** 과 **고전 FTP(`Index of /...`) 감성의 파일·휴지통 탐색기**를 제공한다.

### ⑤ 고속 탐색 구조 및 입출력 계약 기반 알고리즘 교체성
* **Random Search & Listing 동시 최적화:** 모든 경로를 `(vault_id, parent_dir, name)`으로 분리해 클러스터형 B-Tree(기본 SQLite `WITHOUT ROWID`) 및 정렬된 장부 배열에 저장함으로써, 단건 조회(`O(log N)`)와 하위 손자 스캔 없는 직속 폴더 리스팅(`O(log N + k)`)을 동시에 달성한다.
* **교체 가능한 알고리즘 경계:** 해시는 `알고리즘 태그 + 다이제스트`, 장부는 `7바이트 봉투 헤더(Magic + Ver + Codec + Comp)`로 자기 기술형 포맷을 갖추고, 아래 6개 핵심 부품의 입출력을 Rust `trait`으로 고정했다:
  * `SyncPlanner` / `ConflictNamer` / `GcPlanner` ([sync-policy/interface.md](./modules/sync-policy/interface.md))
  * `ObjectStore` / `ManifestCodec` ([storage/interface.md](./modules/storage/interface.md))
  * `StateIndex` / `ContentHasher` / `PathFilter` ([daemon/interface.md](./modules/daemon/interface.md))
  * `127.0.0.1` 로컬 HTTP 제어 API ([frontend/interface.md](./modules/frontend/interface.md))

---

## 3. 다음 이어서 진행할 작업 (Next Steps)

1. **[완료] Cargo Workspace 크레이트 구조 확정 및 스캐폴딩 생성**
   * 확정 구조 (6크레이트 설계, `meari-tray`는 M4에서 추가):
     * `crates/meari-core`: 도메인 모델·고정 트레이트 계약·HTTP API DTO·순수 정책 4종(`builtin/`)
     * `crates/meari-storage`: `ObjectStore`(S3/R2, 인메모리)·`ManifestCodec`(7B 봉투 헤더)
     * `crates/meari-index`: SQLite(`WITHOUT ROWID`) 기반 `StateIndex`
     * `crates/meari-engine`: `Blake3Hasher`, `SyncEngine`, 감시 런타임
     * `crates/meari`: 헤드리스 본체 바이너리(데몬·웹·CLI)
     * `crates/meari-tray`(M4): Windows 시스템 트레이·토스트 바이너리. 순수 부분은 라이브러리로 모든 플랫폼에서 시험한다
2. **MVP 구현 단계(마일스톤) 순차 진행**
   * **M1 (완료):** `meari-core` 순수 정책(`DefaultSyncPlanner`, `DefaultConflictNamer`, `DefaultGcPlanner`, `DefaultPathFilter`)·`EnvelopeManifestCodec`·`InMemoryObjectStore`·`SqliteStateIndex` 구현 및 통합 테스트. 단계 계획과 결정 사항은 [plans/M1.md](./plans/M1.md).
     * [완료] M1-0 준비: `SyncPlan.base_removals` 계약 추가, 판정 규칙 R1~R10 명시([sync-policy/interface.md](./modules/sync-policy/interface.md) §2), `meari-core::builtin` 모듈 뼈대, 통합 테스트 환경
     * [완료] M1-a 경로 필터·충돌 사본 이름·GC 판정기 (`meari-core/tests/contract_*.rs` 계약 테스트 13개)
     * [완료] M1-b 3-Way 동기화 판정기 (파일 / 폴더 / 안전 브레이크) (계약 테스트 16개, 64개 상태 조합 전수 검사 포함)
     * [완료] M1-c 장부 코덱·메모리 저장소 (`meari-storage/tests/contract_*.rs` 계약 테스트 13개, `If-Match` 8중 경합 50라운드 포함)
     * [완료] M1-d SQLite 로컬 인덱스 (`meari-index/tests/contract_sqlite_index.rs` 계약 테스트 7개, 트리거로 일으킨 실패의 트랜잭션 롤백 포함). 워크스페이스에 `todo`·`unimplemented` 금지 린트 추가
     * [완료] M1-e 두 기기 통합 시나리오 (`meari-engine/tests/m1_*.rs` 통합 테스트 3개: 업로드·다운로드·충돌 분리·삭제 전파, 같은 파일 경합의 412와 재시도, 네 기기 동시 커밋에서 정확히 1개 성공). 공용 보조 코드 `tests/support/mod.rs`는 M2 엔진 흐름의 초안
     * M1 평가서 [reviews/M1-review.md](./reviews/M1-review.md)를 리드가 코드와 대조해 검토했다(`busy_timeout` 지적만 사실과 다름: rusqlite가 연결마다 5초를 건다). 사용자 결정: 장부 중복 키 거부 반영(M1-r-01, 워크스페이스 테스트 59개), 외래 키는 M2에서 볼트 API와 함께(→ M2 U4로 확정).
     * [해결] 보류 결정 1 (D3 보강의 계약 반영): 파일↔폴더 타입 변경 규칙(D3)과 b-02 보강 2건을 계약 문서 [sync-policy/interface.md](./modules/sync-policy/interface.md) §2에 R11(타입 변경)·R12(판정 보류의 전파)로 넣고, R6의 적용 범위(폴더를 지우는 판정만)를 명시했다.
     * [해결] 보류 결정 2 (문서 중복 정리): `CODING_STANDARDS.md`·`RUST_GUIDELINES.md`를 [engineering-rules.md](./engineering-rules.md) 하나로 흡수하고 공개 Rust 지침(Rust API Guidelines, Microsoft Pragmatic Rust Guidelines 등)으로 보충했다. 코드 주석 언어는 영어로 통일했다. `unwrap_used`·`expect_used` 린트를 추가했고(테스트는 `clippy.toml`로 예외), `todo`·`unimplemented` 린트는 M1-d가 끝나 `todo!()`가 모두 사라진 뒤 추가했다. [AGENTS.md](../AGENTS.md)는 린트로 강제할 수 없는 규칙만 남기도록 줄였다.
   * **M2 (완료, 2026-11-28):** 실제 Cloudflare R2 연동 및 단일 볼트 수동 동기화 CLI (`meari sync`) 동작 확인. 단계 계획·결정 사항은 [plans/M2.md](./plans/M2.md)(v3, 2026-11-27 승인).
     * 사용자 확정 결정 U1~U8 (2026-11-27, [reviews/M2-plan-proposal.md](./reviews/M2-plan-proposal.md) §2 기준): U1 `object_store` 0.14(`aws`만), U2 R2 테스트 전용 버킷 + 그 버킷 전용 `Object Read & Write` 토큰(버킷 준비 완료), U3 환경 변수 + CLI 플래그, U4 외래 키 `ON DELETE CASCADE` + `user_version`, U5 승인 토큰 + 종료 코드 3, U6 볼트별 원격 식별자, U7 MSRV 1.89 + `File::try_lock`, U8 78 GiB 초과 파일은 건너뛰고 보고.
     * [완료] M2-0 준비 (리드): 규범 보강(engineering-rules §5.1 로그·비밀값, §5.2 네트워크, §5.3 파일시스템과 이름), 계약 문서 갱신(storage interface §2·§3, daemon interface §2·§5 동기화 라운드 신설, data-spec), MSRV 1.89, 의존성 추가와 `cargo fetch`
     * [완료] M2-a 기반 보강: 장부 크기 상한(압축 폭탄 차단), `StateIndex` 볼트 API·외래 키·`user_version`, `RemoteIdentity`, `Blake3Hasher` 계약 테스트 (워크스페이스 테스트 77개)
     * [완료] M2-b S3 어댑터 (`object_store`, 공용 저장소 계약 묶음 11개, 멀티파트). 워크스페이스 테스트 108개, 실제 R2에서 S3 계약 테스트 11개 통과(100 MiB 왕복, 동시 조건부 쓰기 정확히 1개 성공)
     * [완료] M2-c 로컬 파일시스템 계층 (스캐너, 원자적 반영 부품, 외부 검토 반영). 워크스페이스 테스트 140개
     * [완료] M2-d 동기화 라운드 (`SyncEngine::sync_once`, 순수 판단 `round/`, 이름 검증 `meari-core::names`, 외부 검토 반영 d-03). 워크스페이스 테스트 184개, 장애 주입 통합 테스트 포함
     * [완료] M2-e CLI와 실제 R2 수동 확인 (`meari vault add/list`·`sync --accept`·`inspect-manifest`, 볼트 경로 검사 보강). 워크스페이스 테스트 212개, WSL Linux에서도 통과. 실제 R2에서 점검표 6개(Windows 기기 둘 + Linux 기기 하나) 통과
   * **현재 위치 (2026-12-15)**
     * M2 완료(M2-0~M2-e, M2-e 커밋 `08e45e1`). M3 계획 승인(2026-11-29), M3-0 완료(커밋 `eaaf4f7`), M3-a 완료(커밋 `ddc0625`), M3-b 완료(커밋 `7ad0ded`). M3-c 완료(커밋 `cdf94e0`). M3-d 완료(커밋 `4f440f8`). M3-e 완료(커밋 `9a44c4a`). M3-f(실제 환경 확인) 실행 완료(2026-12-05): 점검표 13개 중 12개 통과, 13번 메모리 목표 초과(파일 5만 개 첫 동기화 최대 92~313 MB). M3-g(후속 수정) 실행 완료(2026-12-05): 전송 상한·내려받기 중간 취소·남은 임시 파일 정리를 넣었다. 종료는 0.3초 안이고 강제 종료 뒤 정리를 확인했다. 메모리는 올리기 65 MB로 목표 안이지만, 받기와 정상 라운드는 Windows 116~121 MB, Linux 145~206 MB로 목표 초과다. 원인은 세 쪽 5만 개를 펼치는 라운드다. M3-g 완료(커밋 `21b0626`). M3-h(라운드 메모리) 완료(2026-12-06): 라운드 안 중복 복제를 없애 5만 개 라운드의 힙을 87 MB에서 44 MB로 줄였다. 실제 R2 최대 메모리는 Windows 63~73 MB, Linux 76~80 MB(usage.md의 glibc 할당기 설정)다. mimalloc은 실측에서 기준에 못 미쳐 넣지 않았다. **M3 완료.** M4 계획 승인(2026-12-06, [plans/M4.md](./plans/M4.md) v2). M4-0(리드 준비) 완료(2026-12-06): 의존성 확인·추가(트레이는 MSRV 1.91에 맞는 `tray-icon` 0.26·`tao` 0.37), HTMX 2.0.11 내장, `meari-tray` 뼈대, `meari-core::api` DTO와 계약 문서 갱신(frontend v2, daemon §5·§6·§7, data-spec §4②·§5). M4-0 커밋 `da682f0`. M4-a(휴지통 복원 엔진과 `meari trash`) 완료(커밋 `b5818aa`). M4-b(HTTP 보안 뼈대) 완료(커밋 `17cddac`): 데몬 런타임의 폴링 요청과 호출자 잠금, `meari::web` 보안 계층(`Host`·토큰·로그인·세션·헤더·오류), `meari daemon --http-port`의 기동·종료 순서와 `api.token`·`http.json`, 발견 절차. 워크스페이스 테스트 420개(Windows)·424개(Linux). M4-c(JSON API) 완료(커밋 `0cfb36a`): 전송 수 세기, 요청 해석 규칙과 원인별 오류, 인박스·상태·볼트·탐색·검색·휴지통 경로, CLI와 같이 쓰는 공용 규칙, 종료 유예 시험. 워크스페이스 테스트 479개(Windows)·483개(Linux). M4-d(웹 대시보드와 `meari dashboard`) 완료(커밋 `141b8a3`): askama·HTMX 화면 일곱 개와 쓰기 조각, 화면 오류, `meari dashboard`. 워크스페이스 테스트 520개(Windows)·524개(Linux). 실제 브라우저(Vivaldi) 확인 통과. M4-e(웹 실제 환경 확인) 완료(커밋 `9f4346a`): 실제 R2에서 기기 셋으로 결재·탐색·검색·휴지통 복원과 점검 2~7·9 통과(쉬는 메모리 M3 대비 +0.6 MB), usage.md M4 기준. 발견: AdGuard가 루프백 응답의 CSP를 넓힌다. M4-f(`meari-tray`) 완료(커밋 `e68e3f2`): 순수 로직 라이브러리와 Windows 트레이. M4-g(트레이 실제 환경 확인) 완료(2026-12-11): 로그온 때 트레이가 데몬까지 띄우는 `--start-daemon`(f-03), 대시보드가 탐색기로 열리던 문제(`open`의 `shellexecute-on-windows`), usage.md 작업 스케줄러 설정 결함. 워크스페이스 테스트 549개(Windows). **M4 완료.** R2 시험 버킷을 비웠다(2026-12-11, 객체 56,869개). M5 계획 승인(2026-12-12, [plans/M5.md](./plans/M5.md) v2): A 원격 정리(GC) + B 로그 회전·`blocked` 이슈. M5-0(리드 준비) 완료(2026-12-12): 실제 R2 확인과 GC 계약 고정. M5-a(저장소 나열·수정 시각·묶음 삭제)·M5-b(GC 판정과 키 역파싱)·M5-c(업로드 규칙)·M5-d(GC 실행기 `meari_engine::gc`) 완료. M5-e(스키마 v3·휴지통 한도 이슈·`approve_gc`·데몬 GC 루프·`meari gc`) 완료. M5-f(로그 회전·`blocked` 이슈) 완료. M5-g(실제 환경 확인) 통과(2026-12-14). **M5 완료.** M6 계획 승인(2026-12-14, [plans/M6.md](./plans/M6.md) v2): C 볼트 관리 + D 설정과 설치. M6-0(리드 준비) 완료(2026-12-15): Windows 알림 출처·Run 값 실측, 의존성 판 확인, 계약 고정.
     * Linux 확인: 이 PC의 WSL2 Ubuntu 22.04에 Rust와 C 컴파일러가 있다. 저장소 `.cargo/config.toml`의 Windows `target-dir`은 `CARGO_TARGET_DIR=$HOME/.cache/meari-target`으로 덮어 쓴다. Linux 전용 테스트는 Windows에서 컴파일되지 않으므로, 단계마다 WSL에서도 `cargo test --workspace`를 돌린다.
     * 운영 변경 (2026-11-28): 워커 모델을 `gpt-6.2-sol`로 바꿨다. 린트를 보강했다(rust-magic-linter 참고, 채택·비채택 이유는 [engineering-rules.md](./engineering-rules.md) §7.2). 워커 하네스가 위치와 상관없이 모든 빌드·린트 설정(`Cargo.toml`, `Cargo.lock`, `clippy.toml`, `rustfmt.toml`, `rust-toolchain.toml`, `.cargo/`, `CARGO_HOME`의 cargo 설정)을 되돌리고, 워커가 새로 단 `#[expect]`를 리드에게 알린다.
     * 운영 변경 (2026-12-11, 사용자 요청): 어드바이저를 `advisor` 서브에이전트(Opus)에서 Antigravity CLI `agy -p`의 `gemini-4-carbon-high`로 바꿨다([scripts/advisor.ps1](../scripts/advisor.ps1)). 계획 모드와 읽기 전용 도구 허가만으로 돌고, 질문·답변은 전처럼 `.work/advisor/<날짜>.md`에 쌓인다. 사용법은 CLAUDE.md "어드바이저 호출 시점".
     * 실제 R2 테스트: 사용자 환경 변수 `MEARI_S3_TEST_*`(이 PC에 설정됨)로 `cargo test -p meari-storage --test contract_s3_store -- --ignored`. 워커 스크립트는 이 변수들을 Codex에 넘기지 않는다.
     * 이어서 할 때: 새 세션에서는 [CLAUDE.md](../CLAUDE.md)가 자동으로 읽힌다. [plans/M2.md](./plans/M2.md)의 해당 단계 절부터 시작한다. `.work/`(작업 명세·워커 로그·어드바이저 기록)는 git에 없으므로 다른 PC에는 없을 수 있다. 어드바이저 검토(K1~K10)는 [plans/M2.md](./plans/M2.md)에 반영해 두었다.
     * 다른 PC 환경: [plans/M2.md](./plans/M2.md) "다른 PC에서 이어서 할 때". 워커를 쓰려면 Codex 데스크톱 앱(`gpt-6.2-sol`, 2026-11-27에 6.1에서 변경)이 필요하다. 워커 보고에 `[권한]` 경고가 뜨면 해당 파일을 `icacls <파일> /reset`으로 고친다.
     * R2 자격 증명 환경 변수: `MEARI_S3_ENDPOINT`·`MEARI_S3_REGION`(`auto`)·`MEARI_S3_BUCKET`·`MEARI_S3_ACCESS_KEY_ID`·`MEARI_S3_SECRET_ACCESS_KEY`·`MEARI_DEVICE_NAME`. 값은 저장소·OneDrive 폴더 안에 두지 않는다.
   * **M3 (완료, 2026-12-06):** 백그라운드 실시간 감시 데몬(`notify` + 디바운싱 + 폴링 + 폭주 보류) 완성. 단계 계획·결정 사항은 [plans/M3.md](./plans/M3.md)(v3, 2026-11-29 승인).
     * 사용자 확정 결정 V1~V9 (2026-11-29, 어드바이저 검토와 외부 검토 반영):
       * V1 결재 통로는 `state.db` 이슈 보관함(이슈 불변·대체, 데몬이 꺼져 있으면 기록 안 함). V2 새 의존성은 `notify`. 처음엔 MSRV를 지키려고 8.2였으나, 2026-11-30 사용자 결정으로 9.0(MSRV 1.91)으로 바꿨다(8.2는 Windows 이벤트 버퍼가 넘치면 감시를 조용히 해제한다). V3 폴링은 볼트마다 장부 `HEAD` 15초.
       * V4 이벤트 뒤 전체 스캔 라운드(성능 관문: 5만 파일 3초). V5 상태 DB v2(`IssueInbox` trait, `VACUUM INTO` 백업). V6 포그라운드 `meari daemon`.
       * V7 이슈는 보류와 이 기기의 충돌 사본만. V8 데몬 하나에 원격 하나. V9 계속 쓰이는 파일은 미룬 키로 빼고 나머지를 반영.
     * [완료] M3-0 준비 (리드). 내용은 다음과 같다.
       * 성능 관문 통과: 파일 5만 개의 변경 없는 라운드가 Windows 0.8초, WSL ext4 0.5초.
       * 규범 §5.4 종료·취소.
       * 계약 문서: daemon §2·§5, §6 신설, data-spec v2.
       * 의존성: `notify` 8.2(M3-d에서 9.0으로 바꿈).
     * [완료] M3-a 상태 인덱스 v2 (스키마 이전과 `VACUUM INTO` 백업, 라운드 기록, `IssueInbox`, 쓰기 트랜잭션 `IMMEDIATE`). 워크스페이스 테스트 227개
     * [완료] M3-b 라운드 보강 (`sync_once_with`, 병렬 전송 8·2, 취소 경계, 미룬 키, 충돌 사본 목록, 외부 검토 반영). 워크스페이스 테스트 242개
     * [완료] M3-c 스케줄러와 결과 규칙 (순수 상태 기계, 오류 분류, 라운드 결과 기록, 외부 검토 반영). 워크스페이스 테스트 269개
     * [완료] M3-d 데몬 런타임 (감시자 `notify` 9.0, 잠금 함수, 볼트 작업 루프, 감독자, 외부 검토 반영). 워크스페이스 테스트 306개
     * [완료] M3-e CLI (`daemon`·`status`·`inbox`, `sync` 결과 기록, 사용 안내 docs/usage.md). 워크스페이스 테스트 320개(Windows)·321개(Linux)
     * [완료] M3-f 실제 환경 확인 (Windows 2 + WSL Linux 1, 실제 R2, 점검표 13개). 12개 통과, 13번 메모리는 M3-g·M3-h에서 맞췄다. 결과와 발견 사항은 plans/M3.md "M3-f 진행 결과"(커밋 `edce005`)
     * [완료] M3-g M3-f 후속 수정 (2026-12-05 사용자 승인): g-01 전송 상한, g-02 내려받기 중간 취소, g-03 남은 엔진 임시 파일 정리, 리드의 로그 정리와 계약 문서, g-04 실제 환경 재측정. 완료(커밋 `21b0626`). 메모리 목표는 M3-h로
     * [완료] M3-h 라운드 메모리 (2026-12-05 사용자 승인): 커밋 재시도 계약 테스트, h-01 라운드 안 중복 복제 줄이기, h-01b 판정기 내부, h-02 Linux 할당기 비교(mimalloc 대신 glibc 설정, 2026-12-06 사용자 결정), h-03 실제 환경 재측정. 워크스페이스 테스트 341개(Windows)·344개(Linux). 결과는 plans/M3.md "M3-h" 절
   * **M4 (완료, 2026-12-11):** `127.0.0.1` 로컬 제어 API, 웹 대시보드(인박스 결재·탐색·휴지통 복원), `meari-tray`(Windows). 단계 계획·결정 사항은 [plans/M4.md](./plans/M4.md)(v2, 2026-12-06 승인).
     * [완료] M4-0 준비(리드): 의존성 확인·추가, HTMX 내장, `meari-tray` 뼈대, DTO·계약 문서 갱신, 트레이 이벤트 루프 시제품(`tao`, 작업 집합 12 MB). 어드바이저 검토 반영. 커밋 `da682f0`. 결과는 plans/M4.md "M4-0 진행 결과"
     * [완료] M4-a 휴지통 복원 엔진과 `meari trash`: a-01 엔진(`plan_restore`·`list_trash`·`restore_from_trash`), a-02 CLI. 계약 테스트 42개. 커밋 `b5818aa`. 결과는 plans/M4.md "M4-a 진행 결과"
     * [완료] M4-b HTTP 보안 뼈대: b-01 엔진(폴링 요청, `run_daemon_with_lock`), b-02 `meari::web` 보안 계층, b-03 `meari daemon` HTTP 조립. 계약 테스트 37개(Unix 1개 별도). 어드바이저 검토 반영. 커밋 `17cddac`. 결과는 plans/M4.md "M4-b 설계"·"M4-b 진행 결과"
     * [완료] M4-c JSON API: c-01 엔진 전송 수, c-02a 추출기·인박스, c-02b 상태·볼트, c-03 탐색·검색·휴지통. 계약 테스트 59개. 어드바이저 검토 반영. 커밋 `0cfb36a`. 결과는 plans/M4.md "M4-c 설계"·"M4-c 진행 결과"
     * [완료] M4-d 웹 대시보드와 `meari dashboard`: d-01a 틀·오류·`/`·`/inbox`·`/vaults`, d-01b browse·search·trash, d-02 쓰기 화면, d-03 `meari dashboard`. 계약 테스트 40개. 어드바이저 검토 반영. 커밋 `141b8a3`. 결과는 plans/M4.md "M4-d 설계"·"M4-d 진행 결과"
     * [완료] M4-e 웹 실제 환경 확인: 실제 R2, 기기 셋, 사용자 브라우저 단계와 리드 점검. 커밋 `9f4346a`. 결과는 plans/M4.md "M4-e 진행 결과"
     * [완료] M4-f `meari-tray`(Windows): f-01 순수 로직(Linux에서도 시험), f-02 Windows 트레이(이벤트 루프, 상태 조회, 알림, 대시보드 열기, 데몬 띄우기·끄기). 계약 테스트 29개(Windows 전용 10개). 어드바이저 검토 반영. 워크스페이스 테스트 549개(Windows). 커밋 `e68e3f2`. 결과는 plans/M4.md "M4-f 설계"·"M4-f 진행 결과"
     * [완료] M4-g 트레이 실제 환경 확인(커밋 `a8404a8`): f-03 `--start-daemon`(로그온 때 트레이가 데몬을 띄움, 2026-12-11 사용자 결정), 사용자 단계 1~6(실패 안내, 단일 실행, 띄우기·끄기, 전송 중, 대시보드 열기, 새 이슈 알림, 끝내기·다시 붙기, 로그온 작업과 로그오프), 리드 점검. `open`의 `shellexecute-on-windows`(PATH에 PowerShell이 없는 PC에서 탐색기가 열리던 문제). usage.md §6 트레이 기준으로 고침(작업 스케줄러 72시간·배터리 설정 결함 포함). 결과는 plans/M4.md "M4-g 절차"·"M4-g 진행 결과"
   * **M5 (완료, 2026-12-14):** "오래 써도 깨끗하게". A 원격 정리(GC: 휴지통 보관 기한, 고아 블롭 삭제, `trash_threshold`와 `approve_gc`) + B 운영 다듬기(`daemon.log` 회전, `blocked` 이슈). 범위는 2026-12-11, 계획 v2는 2026-12-12 사용자 승인([plans/M5.md](./plans/M5.md), 결정 X1~X8). C 볼트 관리·D 설정과 설치·E 제외 규칙·F 그 밖은 M6 이후(순서는 M5 뒤에 정함).
     * 사용자 확정 결정 (X1~X8): GC 안전 규약 세 겹(원격 시각 기준 임대 `gc/lease`, 커밋 시도의 원격 장부가 가리키는 해시만 업로드 생략, 삭제 직전 재나열·묶음 확인), 장부 목록은 `ListObjectsV2("vaults/")`, 기본값(보관 30일·유예 7일·하루 한 번·볼트당 1 GiB/1,000개), 임계치 이슈의 `approve_gc`·`acknowledge`, 명령 인자로 설정, 크기 기준 로그 회전(새 의존성 없음), 사용자가 고쳐야 하는 막힘만 `blocked`, `meari-core` 공개 trait·DTO 변경과 스키마 v3.
     * [완료] M5-0 준비(리드): 실제 R2 확인(같은 내용 다시 `PUT`이면 `Last-Modified` 갱신, 나열·`HEAD`의 수정 시각, `DeleteObjects`의 없는 키, `If-Match` 삭제는 되지만 GC에 쓸모없고 `If-Unmodified-Since`는 무시). 계약 고정: storage §2, sync-policy §4, daemon §5 5번(업로드 규칙)·새 §8(GC), data-spec §4 ③(`gc/lease`). 기본값 확정. 스키마 v3·`approve_gc`·`blocked`·로그 회전 계약은 M5-e·f 설계에서. 결과는 plans/M5.md "M5-0 진행 결과"
     * [완료] M5-a 저장소 나열·수정 시각·묶음 삭제: `ObjectStore::list`(구간 접두어), `HeadMeta.last_modified_ms`, S3 `DeleteObjects`, 메모리 저장소 시계 주입. 계약 시험 6개 + 실제 R2 3개, 시험용 래퍼 9개 위임. 워크스페이스 테스트 555개(Windows)·549개(Linux), 실제 R2 14개 통과. 결과는 plans/M5.md "M5-a 진행 결과"
     * [완료] M5-b GC 판정 확장: 새 `GcPlanInput`·`GcPlanOutput`·`BlobListing`(임계치 경고 제거), 보호 집합은 항목 ∪ 휴지통 전체, 원격 시각 기준 유예, 키 역파싱(`parse_blob_object_key`·`parse_manifest_object_key`). 계약 시험 11개(불변식 20가지 조합 포함). 워크스페이스 테스트 561개(Windows)·555개(Linux). 결과는 plans/M5.md "M5-b 진행 결과"
     * [완료] M5-c 업로드 중복 제거 규칙: 커밋 시도의 원격 장부(항목·휴지통)가 가리키는 해시만 건너뛰고, 업로드 전 `head`를 없앰. 3자 경합 재현 시험 포함 계약 시험 4개. 기존 시험 둘의 게이트를 블롭 `PUT`으로 옮김. 워크스페이스 테스트 565개(Windows)·559개(Linux). 결과는 plans/M5.md "M5-c 진행 결과"
     * [완료] M5-d GC 실행기 `meari_engine::gc`: 설계 승인(2026-12-12). 원격 시각 탐침, `gc/lease` 임대, 장부 나열·읽기(나열된 장부의 `NotFound`는 일시적 막힘), 볼트별 `IfMatch` 휴지통 정리, 다시 나열, 블롭 판정, 묶음 지우기(임대 `ETag`·남은 시간·시계 차이·묶음 상한·취소 확인), 미리 보기. 계약 시험 36개(`contract_gc_lease` 17·`contract_gc_run` 19). d-01 커밋 `065467b`. 결과는 plans/M5.md "M5-d-01 진행 결과"·"M5-d-02 진행 결과"
     * [완료] M5-e 스키마 v3, 데몬 GC 루프·임계치 이슈, `approve_gc`·`meari gc`. 설계 승인(2026-12-13, plans/M5.md "M5-e 설계"): e-01 스키마 v3·라운드 기록의 휴지통 판정·결재 일반화, e-02 엔진의 휴지통 측정·임계치·`Collector`와 휴지통 비우기, e-03 데몬 GC 루프, e-04 `approve_gc` 화면·CLI·`meari gc`·인자(2026-12-13 e-02를 둘로 나눔). e-01 완료: `meari-core` 계약(`TrashCheck`·`IssueCounts`·`IssueInbox` 확장), 스키마 v3 이전과 백업, 휴지통 한도 이슈 전이, `approve_gc` 결재. 계약 시험 20개(`contract_index_v3`). 워크스페이스 테스트 622개(Windows), `meari-index` 59개(Linux). 결과는 plans/M5.md "M5-e-01 진행 결과". e-02 완료: 라운드 보고의 휴지통 크기(`SyncReport.trash`), 한도(`TrashLimits`, 1,000개·1 GiB)와 `round_record` 세 번째 인자(CLI는 재지 않음), `Collector`와 휴지통 비우기(`empty_trash`), GC 정리 커밋의 결과 모름 규칙. 계약 시험 22개. 워크스페이스 테스트 644개(Windows). 결과는 "M5-e-02 진행 결과". e-03 완료: 데몬 GC 루프(`run_gc_loop`: 기동 5분 뒤 첫 판, 결과별 다음 시각 `next_gc_delay`, 결재 우편함의 휴지통 비우기 → 이슈 닫기 → 폴링 → 강제 판, 다른 원격 볼트 제외, 벽시계 재개), `RuntimeConfig.gc`(기본 꺼짐)와 감독자. 계약 시험 18개. 워크스페이스 테스트 662개(Windows). 결과는 "M5-e-03 진행 결과". e-04 완료: `approve_gc`(종류별 허용 규칙, JSON API, 대시보드 "Empty trash" 버튼, CLI `inbox approve`의 휴지통 분기와 데몬 꺼짐 안내), 상태 API의 이슈 수 질의. 계약 시험 7개. 워크스페이스 테스트 669개(Windows). 결과는 "M5-e-04 진행 결과". e-05 완료: `meari gc [--dry-run]`(상태 DB 없이, Ctrl+C 때 임대를 놓고 끝남), `meari daemon`의 GC·휴지통 한도 인자와 GC 켜기, 기간·크기 값 형식, usage.md. 계약 시험 9개. 워크스페이스 테스트 678개(Windows)·672개(Linux, clippy 포함). 결과는 "M5-e-05 진행 결과"
     * [완료] M5-f 로그 회전, `blocked` 이슈. 설계 승인(2026-12-14, plans/M5.md "M5-f 설계"): f-01 로그 회전(`RotatingLog`, `--log-max-size`), f-02 막힘 기록(인덱스), f-03 막힘 판정(엔진), 흔들리는 `m3_round` 시험. f-01 완료: `meari::log_file::RotatingLog`(원본을 먼저 옮기는 회전, 실패하면 같은 파일에 계속 쓰고 유예 뒤 재시도), `--log-max-size`, 흔들리던 취소 시험을 멈춘 시간으로. 계약 시험 9개. 워크스페이스 테스트 687개(Windows). 결과는 plans/M5.md "M5-f-01 진행 결과". f-02 완료: `meari-core` 계약(`BlockedPath`·`BlockedReason`·`RoundRecord::Completed.blocked`), 라운드 기록이 볼트의 막힌 경로를 갈아 끼우며 경로마다 `Blocked` 이슈를 여닫음. 계약 시험 10개. 워크스페이스 테스트 697개(Windows). 결과는 "M5-f-02 진행 결과". f-03 완료: 라운드 보고에서 막힌 경로 판정(이름 문제 여덟 가지의 문구, 표현할 수 없는 이름, 미룬 키·읽지 못한 폴더가 있으면 재지 않음), 제외된 폴더의 큰 파일은 보고하지 않음, usage.md. 계약 시험 8개. 워크스페이스 테스트 705개(Windows)·698개(Linux, clippy 포함). 결과는 "M5-f-03 진행 결과"
     * [완료] M5-g 실제 환경 확인(2026-12-14): 실제 R2 시험 버킷에서 기기 셋으로 G1 GC, G2 GC 중 편집(두 순서), 재시작 뒤 쿨다운, G3 휴지통 한도의 비우기·확인(사용자 대시보드), G4 임대, G5 로그 회전(지우기 공유 없이 쥔 동안 백업 유지), G6 `blocked`(사용자 대시보드) 통과. 발견: Git Bash에서 띄운 데몬은 Ctrl+C를 받지 못함(환경, usage.md에 안내). 결과는 plans/M5.md "M5-g 진행 결과"
   * **M6 (완료, 2026-12-15):** "설치하고 바로 쓰고, 볼트를 화면에서 관리한다." C 볼트 관리(원격 볼트 목록, 이 기기의 연결 해제) + D 설정과 설치(`config.toml`·`credentials`, `meari setup`·`meari config`, `meari install`·`uninstall`, 알림 출처). 범위와 계획 v2 모두 2026-12-14 사용자 승인([plans/M6.md](./plans/M6.md), 결정 Y1~Y11).
     * 사용자 확정 결정 (Y1~Y11):
       * 원격 볼트 목록은 `ListObjectsV2("vaults/")` 나열이다(`vaults/index.json`은 만들지 않음).
       * 해제는 이 기기의 등록만 지운다. 데몬이 켜져 있으면 감독자가 맡고, CLI는 API를 부른다.
       * 설정은 상태 폴더의 `config.toml`, 비밀값은 `credentials`(키링 없음)다. 우선순위는 인자 > 환경 변수 > 파일 > 기본값이다.
       * `meari setup`은 연결을 시험하고, 비밀 키는 표준 입력으로만 숨겨 받는다. `meari config`는 값과 출처를 보인다.
       * Windows 등록은 HKCU의 AUMID 키와 Run 키, Linux는 systemd 사용자 유닛이다.
       * 새 의존성: `toml`·`rpassword`·`windows-registry`. 계약: `meari-core`의 `remove_vault`·원격 볼트 DTO, frontend·daemon·data-spec. 스키마는 v3 그대로다.
     * 단계: M6-0 리드 준비, M6-a 볼트 해제(인덱스·엔진), M6-b 원격 목록과 해제의 API·CLI·화면, M6-c 설정, M6-d 설치와 알림 출처, M6-e 실제 환경 확인.
     * [완료] M6-0 준비(리드, 커밋 `77402ed`). 내용은 다음과 같다.
       * Windows 실측: HKCU의 AUMID 키만으로 토스트 출처가 "Meari"가 되고 아이콘도 바뀐다(바로 가기 없음). 등록되지 않은 앱 id의 토스트는 조용히 사라진다. Run 값의 경로는 끝 역슬래시를 두 배로 해야 한다.
       * 의존성: `toml` 1.2.3·`rpassword` 7.5.5·`windows-registry` 0.6.1(MSRV 1.91에 맞음)을 받아 두었다. 쓰지 않는 의존성 경고 때문에 `Cargo.toml`에는 쓰는 단계(M6-c·M6-d) 직전에 넣는다.
       * 계약 고정: `meari-core` 원격 볼트 DTO, frontend §1·§4①·§5①②·§9①, daemon §2·§6 "볼트 해제", data-spec §3·§4①·§5 `config.toml`·`credentials`.
       * 워크스페이스 시험 705개(Windows). 결과는 plans/M6.md "M6-0 진행 결과".
     * [완료] M6-a 볼트 해제: 설계 v2 승인(2026-12-15, plans/M6.md "M6-a 설계"). a-01 인덱스, a-02a 루프 안전망·이름으로 정리·`disconnect_vault`, a-02b 감독자의 해제.
       * a-01 완료: `StateIndex::remove_vault`, 열린 이슈가 있으면 번호를 쓰지 않는 삽입, 줄지 않는 `latest_issue_id`. 계약 시험 11개. 워크스페이스 시험 716개(Windows). 결과는 plans/M6.md "M6-a-01 진행 결과".
       * a-02a 완료: `ErrorClass::VaultRemoved`와 루프 안전망(`VaultExit`), 이름으로 임시 파일 정리, `disconnect_vault`, GC 결재 마무리의 `IssueNotFound`. 계약 시험 10개(+ Unix 1개). 워크스페이스 시험 726개(Windows). 결과는 plans/M6.md "M6-a-02a 진행 결과".
       * a-02b 완료: `VaultRemovals`(감독자가 붙이고 떼는 요청 통로), 볼트마다 상태 하나의 감독자 상태 기계, `RuntimeConfig.removal_wait`. 계약 시험 12개(5번 반복 통과). 워크스페이스 시험 738개(Windows)·732개(Linux, clippy 포함). 결과는 plans/M6.md "M6-a-02b 진행 결과". **M6-a 완료.**
     * [완료] M6-b 원격 목록과 해제의 표면: 설계 v2 승인(2026-12-15, 계약 변경: CLI 해제 HTTP 시한 60초, `POST /remote-vaults/connect`). b-01a 원격 목록, b-01b 해제, b-02 화면.
       * b-01a 완료: 공용 함수 `remote_vaults`, `GET /api/v1/remote-vaults`, `meari vault remote`. 계약 시험 8개. 워크스페이스 시험 746개(Windows). 결과는 plans/M6.md "M6-b-01a 진행 결과".
       * b-01b 완료: `DELETE /api/v1/vaults/{id}`, `meari vault remove`(데몬 켜짐은 API, 꺼짐은 직접). 계약 시험 18개. 워크스페이스 시험 763개(Windows). 결과는 plans/M6.md "M6-b-01b 진행 결과".
       * b-02 완료: 대시보드 `/remote-vaults`, 연결 조각, `/vaults` 줄의 해제 버튼. 계약 §9② id 이름 변경(사용자 승인). 시험 Windows 774개, WSL 768개(디버그 정보 끔). 결과는 plans/M6.md "M6-b-02 진행 결과". **M6-b 완료.**
     * [완료] M6-c 설정: 설계 v2 승인(2026-12-15, Z1: `setup`은 `toml`의 값 바이트 위치로 `config.toml`을 고침). c-01 읽기·합치기·`meari config`(`high`), c-02 `meari setup`(`high`).
       * c-01 완료: `settings` 모듈, 일곱 명령 연결, clap 기본값 제거, 로그 순서, `meari config`. 시험 788개(Windows). 개발 빌드 디버그 정보를 `line-tables-only`로 줄임(사용자 결정, 캐시 33 → 7 GB). 결과는 plans/M6.md "M6-c-01 진행 결과".
       * c-02 완료: `meari setup`(대본 입력, 연결 시험, 원자적 저장, Z1 주석 보존 고치기, 알림 셋). 시험 Windows 803개, WSL 798개. usage.md §1·§2, data-spec §5 고침. 결과는 plans/M6.md "M6-c-02 진행 결과". **M6-c 완료.**
     * [완료] M6-d 설치와 알림 출처: 설계 v2 승인(2026-12-15, Z2 아이콘 PNG를 저장소에, Z3 `meari-core::api::APP_USER_MODEL_ID` 계약 추가). d-01 `meari install`·`uninstall`(`high`), d-02 트레이 앱 id.
       * d-01·d-02 완료: `meari install`·`uninstall`(Windows Run 값·알림 출처 키·아이콘, Linux systemd 유닛), 트레이는 등록이 있을 때만 앱 id. 시험 Windows 813개, WSL 804개, `systemd-analyze verify` 통과. usage.md §2·§6 고침. 결과는 plans/M6.md "M6-d 진행 결과". **M6-d 완료.**
     * [완료] M6-e 실제 환경 확인: 절차 v2 승인(2026-12-15). 기기 셋을 `meari setup`의 설정 파일로, 점검 1~6 모두 확인(사용자가 화면·알림·로그온 확인). 알림 출처는 "Meari"로 바뀌지만 아이콘이 분홍 원으로 보임(원인 미상, 후속). journal의 ANSI 색 코드(후속). 결과는 plans/M6.md "M6-e 진행 결과". **M6-e 완료.**
     * **M7로 넘긴 후속 과제:** (1) Windows 알림 아이콘이 초록 PNG 대신 분홍 원으로 보임(출처 이름은 정상, Windows 알림 캐시나 `IconBackgroundColor`·다크 모드 영향 추정). (2) 데몬이 stderr가 터미널이 아니면 ANSI 색을 끄기(systemd journal에 색 코드가 찍힘). (3) 실제 콘솔에서 대화형 `meari setup`의 비밀 키 숨김 확인.
   * **"끝"의 기준 (2026-12-15 사용자 결정):** 혼자 매일 쓰는 것이 목표다. **M7(E 사용자 제외 규칙 + M6 후속 과제 3건)을 마지막 기능 마일스톤**으로 두고, M7을 마친 뒤 코드·문서 전체 검토를 진행하며, 그 뒤에는 쓰면서 생기는 문제만 고친다. (타인 배포 패키지는 범위 밖.)
   * **M7 (완료, 2026-12-16):** "원하는 것만 동기화한다." E 사용자 제외 규칙(볼트별 제외 규칙·기본 내장 필터 토글·보류 결재 `[제외 처리]`·대시보드·CLI) + M6 후속 과제 3건. 계획과 어드바이저·리뷰어 검토 반영은 [plans/M7.md](./plans/M7.md)(결정 W1~W8).
     * 운영 변경 (2026-12-15, 사용자 결정): 리드는 Gemini 4 Neon, 어드바이저는 `gemini-4-carbon-high`([scripts/advisor.ps1](../scripts/advisor.ps1)), 독립 리뷰어는 `gpt-6.3-astra`([scripts/reviewer.ps1](../scripts/reviewer.ps1)), 워커는 `agy` CLI `gemini-4-hydrogen-*`([scripts/worker.ps1](../scripts/worker.ps1), 기존 Codex용은 `scripts/worker-codex.ps1`로 보관)로 운영한다.
     * 단계: M7-0 리드 준비(알림 아이콘·stderr ANSI·워커 개편·계약 고정), M7-a 순수 정책·스키마 v4(a-01·a-02), M7-b 엔진·데몬 동적 필터(b-01·b-02), M7-c JSON API·CLI(c-01·c-02), M7-d 대시보드 화면, M7-e 실제 환경 확인.
     * [완료] M7-0 준비(리드): 비터미널 stderr ANSI 색 끄기(`lib.rs`), 64×64 멀티컬러 알림 아이콘·`IconBackgroundColor = "0"`(`install/windows.rs`), 워커 하네스 개편(`worker.ps1` → `agy` `gemini-4-hydrogen-*`, 기존은 `worker-codex.ps1`), 리뷰어 스크립트(`reviewer.ps1` → `gpt-6.3-astra`), 계약 고정(`data-spec` v4·`sync-policy`·`daemon`·`frontend`·`meari-core::api` DTO). 시험 Windows 813개 통과, fmt·clippy 통과. 결과는 plans/M7.md "M7-0 진행 결과".
     * [완료] M7-a 순수 정책·스키마 v4: 설계 v2 승인(2026-12-16, 계약 미세 조정 3건: `register_vault_with_filter`, `InvalidExclusionRule`, `exclude_hold_issue(issue_id)`). a-01 `meari-core` 제외 규칙·`VaultPathFilter`·`DefaultSyncPlanner`(R5·R6·R11·R13), a-02 `StateIndex`·`IssueInbox` 확장과 SQLite 스키마 v4(`v3-backup`, `vault_exclusions`, `local_hash` 무효화, 원자적 `exclude_hold_issue`, v3 보류 `Superseded`). 시험 Windows 829개, WSL 820개 통과, fmt·clippy 통과. 결과는 plans/M7.md "M7-a-01 진행 결과"·"M7-a-02 진행 결과". **M7-a 완료.**
     * [완료] M7-b 엔진·데몬 동적 필터: 설계 v2 승인(2026-12-16, 계약 미세 조정 3건: `StateIndex::vault_filter`, `SkipReason::ConflictCopyExcluded`, `VaultFilterCache` 시그니처). b-01 라운드 스냅샷 필터·중도 변경 `local_hash` 방어·디렉터리 `read_dir` 전 선평가·`filtered_keys` 및 가상 조상 평가·R5/R6/R11 전체 제외 키·제외 사본 재판정·`is_excluded_ancestor_hold`·해시 캐시 복원·`disconnect_vault`·`excludable`, b-02 `VaultFilterCache`·`SyncRequests`·`Trigger::ExclusionsChanged`·`VaultLoop`·`Supervisor`·`daemon.rs` 조립. 시험 Windows 851개, WSL 841개 통과(Unix `0o000` 읽기 불가 제외 폴더 시험 포함), fmt·clippy 통과. 결과는 plans/M7.md "M7-b-01 진행 결과"·"M7-b-02 진행 결과". **M7-b 완료.**
     * [완료] M7-c JSON API·CLI: 설계 v2 승인(2026-12-16, 계약 변경 없음). c-01 공용 규칙(`ResolveError`·`ExcludePath`·`register_with_filter`)·`/api/v1/vaults/{id}/exclusions*` 4개 경로(`ApiPath`/`ApiJson`, 캐시 갱신·즉시 깨우기)·`POST /api/v1/vaults` `use_default_filter: false`·`POST /api/v1/inbox/{id}/resolve` `exclude_path`, c-02 `meari vault add --no-default-filter`·`meari vault exclude`(위치 인자 파싱·원격 무설정 읽기/오프라인 쓰기·온라인 HTTP API·과도기 거부·토큰 마스킹)·`meari inbox exclude`(비동기 HTTP·`409 replaced_by`·오프라인 폴백 금지). 시험 Windows 866개, WSL 856개 통과, fmt·clippy 통과(신규 `#[expect]` 0개). 결과는 plans/M7.md "M7-c-01 진행 결과"·"M7-c-02 진행 결과". **M7-c 완료.**
     * [완료] M7-d 대시보드 화면 및 `docs/usage.md`: 설계 v2 승인(2026-12-16, 계약 변경 없음). d-01 `/vaults/{id}/exclusions*` 화면·HTMX 조각(`#default-filter`, `#exclusion-rules`), `/`·`/inbox` `[Exclude path]` 버튼(`hx-confirm` 정규화 규칙·`hx-sync`·재평가 상태·버튼 비움), `/vaults`·`/remote-vaults` `Exclusions` 링크 및 선택 `no_default_filter` 체크박스. 리드가 `docs/usage.md`를 M7 기준으로 갱신. 시험 Windows 873개, WSL 863개 통과, fmt·clippy 통과(신규 `#[expect]` 0개). 결과는 plans/M7.md "M7-d 진행 결과". **M7-d 완료.**
      * [완료] M7-e 실제 환경 확인(2026-12-16): 실제 R2 시험 버킷(`m7e-1216`) + Windows 2 + WSL 1에서 제외 무삭제·무변경 무충돌 재합류·양쪽 변경 3-Way 충돌 분리·`--no-default-filter`·대시보드 특수문자 규칙 왕복·기본 필터 토글·대시보드/CLI `[Exclude path]` 보류 해소 및 M6 후속 3건(비터미널 stderr ANSI 0건, 64×64 초록 멀티컬러 알림 아이콘 실측 확인, 실제 PowerShell 대화형 `meari setup` 비밀 키 숨김) 모두 통과. 결과는 plans/M7.md "M7-e 진행 결과". **M7 완료.**
    * **M7 완료 후 감사·수정 트랙 1 (완료, 2026-12-16):** 표적 분할 감사([reviews/post-m7-audit.md](./reviews/post-m7-audit.md))에서 P0 0건, P1 5건·P2-A 1건을 식별하고 전량 수정(`audit-01`: P1-1 조상 폴더 수집, P1-2 업로드 시효 가드, P2-A 스키마 v5 `vaults.filter_gen`·`apply_batch_for_filter_gen`; `audit-02`: P1-3 종료 유예 중 HTTP 포트 점유, P1-4 Unix `http.json` `0o600`·쓰기 비트 거부, P1-5 `setup`/`daemon` 볼트 내부 상태 폴더 재검사). Windows 882 / WSL 873 테스트 통과, `fmt`·`clippy -D warnings` 통과, 신규 `#[expect]` 0건. (다음: 트랙 2 코드 주석·Rustdoc·자동 문서·수동 문서 전면 정비.)

---

## 4. 에이전트 역할 분담 및 문서 운용 원칙

코딩 워커에게 장황한 추상 지침을 상시 주입하면 주의력 분산('지시사항의 저주')과 토큰 낭비가 발생하므로 **생성(Worker)과 설계·평가(Leader/Advisor)의 역할을 분리**해 운용한다.

* **설계 및 코드 리뷰(Leader / Advisor):** 아키텍처 변경이나 구현 완료 후 검수 시 [CONSTITUTION.md](./CONSTITUTION.md)(제6·7조 등)와 [engineering-rules.md](./engineering-rules.md)(§7.4 점검표)를 평가 기준표로 대조한다.
* **코드 구현(Worker):** [AGENTS.md](../AGENTS.md)를 얇게 유지하고, 작업 명세에는 추상 철학 전문 대신 **대상 모듈의 `docs/modules/<모듈>/interface.md` + 기존 모범 코드 패턴 + `cargo clippy` 및 계약 테스트 통과**에 집중해 지시한다.
