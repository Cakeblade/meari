# M7 완료 후 코드·문서 표적 감사 보고서 (2026-12-16)

- **기준 커밋:** `85c0c8f` (M7 완료, Windows 873 / WSL 863 테스트 통과, `fmt`·`clippy` 통과)
- **감사 방식 (안 1 — 표적 분할 감사):**
  - **영역 1 (데이터 안전·동시성·크래시 복구, 핵심 8개 파일):** 어드바이저(`gemini-4-carbon-high`, `.work/advisor/2026-12-16.md`)
  - **영역 2 (HTTP 보안·비밀값·발견·설치, 핵심 10개 파일):** 독립 리뷰어(`gpt-6.3-astra`, `.work/reviews/2026-12-16.md`)
  - **영역 3 (코드 위생·의존성) & 영역 4 (문서 정합성):** 리드 직접 점검 및 1·2 영역 전 항목 소스 교차 검증

---

## 1. 총평

- **P0 (즉시 데이터 파괴·치명 보안 결함): 0건**
- **코드 위생 (24,429줄, 6크레이트):** `unsafe` **0건**, `#[allow]` **0건**, `TODO/FIXME` **0건**, `#[expect]` **3건**(모두 합당한 사유), 불필요한 외부 의존성 없음.
- **핵심 검증 통과:** DNS 리바인딩·상수 시간 토큰 비교·세션 고정·CSRF(`Origin`·`HX-Request`)·CSP·HTML 이스케이프·비밀값 마스킹·락 순서 DAG(데드락 없음)·GC 임대(`gc/lease`)·감독자 상태 기계 모두 이상 없음.
- **실사용 전 수정 권장 P1: 5건** (데이터 안전 2건 + 보안/경계 3건). 모두 구조 변경 없이 좁은 범위에서 수정 가능하다.

---

## 2. P1 — 실사용 전 수정 권장 (5건, 모두 리드 소스 확인 완료)

| ID | 영역 | 근거 | 문제와 영향 | 최소 수정안 |
|---|---|---|---|---|
| **P1-1** | 데이터 안전 | `crates/meari-engine/src/sync/plan.rs:323-329` | `missing_ancestor_dirs`의 `if !conflict { continue; }` 때문에 폴더 단독 `DownloadOp`(예: 로컬에서 `a/`를 지웠는데 원격에 빈 폴더 `a/b/empty/` 또는 M7 제외 규칙으로 내부 파일이 걸러진 `a/b/logs/`가 생김)의 R6 무동작 조상 폴더(`a`, `a/b`)가 수집되지 않아 계약 위반 및 영구 Livelock 발생. | `if !conflict { continue; }` 3줄 제거 + 회귀 시험 추가. |
| **P1-2** | 데이터 안전 | `crates/meari-engine/src/sync/manifest.rs:103-128` | `upload_blobs` 완료 뒤 노트북 절전 또는 장시간 지연 후 장부 `PUT`을 그대로 보내면, GC 유예가 지나 이미 삭제된 블롭을 가리키는 장부가 커밋될 위험. | `upload_blobs` 시작 시 `(SystemTime, Instant)` 기록 → 장부 `PUT` 직전 시계 점프(절전, >30초) 또는 경과 상한 초과 시 커밋을 중단하고 재시도(블롭 재업로드로 `Last-Modified` 갱신). |
| **P1-3** | 보안·경계 | `crates/meari/src/web/server.rs:58-65`, `daemon.rs:138-162` | `axum::serve`는 종료 신호 수신 직후 `TcpListener`를 놓지만 `http.json`은 최대 30초의 종료 유예 뒤에 삭제됨. 그 사이 다른 프로세스가 같은 포트를 점유하면 CLI/트레이가 API 토큰을 그 포트로 보낼 수 있음. | 종료 유예 중 `http.json` 삭제 전까지 포트 소유권을 유지(`std::net::TcpListener::try_clone` 가드 보관) + 종료 유예 포트 점유 회귀 시험. |
| **P1-4** | 보안·경계 | `crates/meari/src/daemon/files.rs:64-76` | Unix에서 `http.json.tmp` 생성 시 `mode(0o600)`을 지정하지 않아 `umask 0002` 공유 그룹 환경에서 `0o664`로 생성될 수 있음(`api.token`은 `0o600`이나 발견 파일 변조 위험). | `write_discovery`에 `#[cfg(unix)] options.mode(0o600)` 적용(필요 시 `discover` 권한 검사 병행). |
| **P1-5** | 보안·경계 | `crates/meari/src/settings/setup.rs`, `daemon.rs` | 기존 상태 폴더를 등록된 볼트 내부로 옮긴 뒤 `--state-dir`로 `setup`·`daemon`을 실행하면 중첩 재검사가 없어 `credentials`·`api.token`이 동기화 대상이 될 수 있음. | `setup` 저장 전 및 `daemon` 볼트 기동 전 기존 `paths::state_outside_vault`로 등록된 볼트와 상태 폴더 중첩 재검사. |

---

## 3. P2 — 선택 수정 또는 후속 항목

### 데이터 안전·동시성 (어드바이저)
- **P2-A (M7-b ABA `local_hash` 경합 및 `sync.rs:448→458` 비-ABA TOCTOU):**
  - **평가:** 혼자 매일 쓰는 기준에서는 **P2**(동일 라운드 안에 대상 파일 `Upsert` + 규칙 추가 + 동일 크기·`mtime` 편집 + 규칙 제거 + 원격 덮어쓰기가 모두 겹쳐야 함).
  - **선택지:** (1) 스키마 v4 유지하고 수용, (2) 스키마 v5(`vaults.filter_gen` 열 추가 + `apply_batch` 단일 `IMMEDIATE` 트랜잭션 내 세대 비교)로 ABA·TOCTOU 동시 해결.
- **P2-B (Windows 비ASCII 대소문자 + 제외 규칙 경계):** W2 확정 계약(`COLLATE NOCASE`) 결과이므로 코드 유지, `docs/usage.md`에 안내 추가(트랙 2).
- **P2-C (`apply_batch` ↔ `record_round` 사이 SIGKILL):** 파일 유실 없고 자가 치유되므로(`Conflict` 알림 1건만 누락 가능) 현행 유지.

### 보안·CLI·설치 (리뷰어, 8건 — 대부분 극단적 로컬 조건)
- **P2-1:** `web/sessions.rs:16` 동일 이름 쿠키 16개 후보 제한 제거(`frontend/interface.md:123` 정합).
- **P2-2:** `web/extract.rs:31-40` `ApiQuery`에도 `decode_percent` 검사 적용(화면 `ScreenQuery`와 일치).
- **P2-3:** `web/mod.rs` 본문 없는 쓰기 경로(`session/code`, `shutdown`, `DELETE /vaults/{id}`)의 4 MiB 본문 상한 검사.
- **P2-4:** `settings/setup.rs` 동시 `setup` 실행 직렬화 잠금.
- **P2-5:** `settings/files.rs`·`daemon/files.rs`·`discovery.rs` 심볼릭 링크·특수 파일 거부 및 읽기 크기 상한.
- **P2-6:** `install/linux.rs` 열린 파일 핸들로 `0o644` 설정(TOCTOU 축소).
- **P2-7:** `install/windows.rs` 기존 다른 내용 `meari.png` 덮어쓰기·삭제 방지.
- **P2-8:** `install/windows.rs` Windows `Run` 값 260자 UTF-16 길이 제한 사전 검사.

---

## 4. 영역 3 (코드 위생) · 영역 4 (문서 정합성, 트랙 2 대상)

### 영역 3 — 코드 위생 (`crates/*/src`)
- `unsafe`: **0건**, `#[allow]`: **0건**, `TODO/FIXME`: **0건**.
- `#[expect]`: 총 **3건** (모두 유지 타당):
  1. `crates/meari-core/src/index.rs:303` (`clippy::type_complexity` — `StateIndex::vault_filter` 고정 계약 시그니처)
  2. `crates/meari-index/src/sqlite.rs:818` (`clippy::needless_pass_by_value` — `Result::map_err` 변환 함수)
  3. `crates/meari-storage/src/s3/error.rs:28` (`clippy::wildcard_enum_match_arm` — 외부 `object_store::Error` `#[non_exhaustive]`)
- `Cargo.toml`: 6크레이트 의존성 모두 실제 사용 중(군더더기 없음).
- `missing_docs` (트랙 2 기준선): 공개 항목 652건(구조체/필드 395, enum 변형 185, enum 26, 메서드 19, 연관 항목 12, 함수 11, 상수 4). `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`는 현재 경고 0건.

### 영역 4 — 문서 불일치 (트랙 2에서 일괄 정비)
1. **`README.md`:** 아직 M3 진행 중(M3-f 남음)으로 멈춰 있음 → M7 완성 기준 전면 개편.
2. **`docs/HANDOFF.md`:** 2026-12-15 M6 완료 기준 → M7 완료·유지보수 기준으로 갱신.
3. **`docs/STATUS.md`:** 상단(12행, 79~83행)에 구 Claude/Codex/`CLAUDE.md`·M2 이어하기 안내가 남음 → 현행 기준 정리.
4. **`docs/modules/storage/overview.md`:** 폐기된 `vaults/index.json`(23·53행), 구 키 형식 `blobs/1/`(29·36행, 실제는 `blobs/blake3/`), 볼트 간 중복 제거 구술(38행, 실제는 M5-c부터 동일 볼트 장부 기준), `gc/lease` 누락 → 현행 규격으로 수정.
5. **`docs/modules/frontend/overview.md`:** M5로 미뤘다는 구술(38·52·56행), M5~M7 CLI 명령 누락(65행) → M7 완료 기준으로 수정.
6. **`docs/tech-stack.md`:** `meari dashboard`만 API 호출한다는 구술(23행), 미확정 표기(`postcard`/`rmp-serde`, `object_store` 또는 `rusty-s3`), M6 크레이트(`toml`, `rpassword`, `windows-registry`) 누락 → 현행 기준으로 수정.
7. **`docs/usage.md`:** P2-B(Windows 비ASCII 제외 규칙 대소문자 구분) 안내 및 실사용 트러블슈팅 보강.

---

## 5. 트랙 1 수정 결과 (2026-12-16, 사용자 안 3 승인: P1 5건 + P2-A)

- **`audit-01` (데이터 안전·스키마 v5, `gemini-4-hydrogen-high`):**
  - **P1-1 (`crates/meari-engine/src/sync/plan.rs`):** `missing_ancestor_dirs`에서 `entry.is_dir` 분기의 `if !conflict { continue; }`를 제거해 폴더 단독 다운로드(빈 원격 폴더·M7 제외 자식만 있는 폴더) 시 R6 조상 폴더를 항상 수집하도록 수정.
  - **P1-2 (`crates/meari-engine/src/sync/manifest.rs`):** `upload_blobs` 직전에 `(SystemTime, tokio::time::Instant)`를 기록하고 `put_stream(manifest)` 직전에 `upload_stale`(벽시계-단조 시계 30초 초과 드리프트·역행, 또는 1시간 초과)로 시효를 검사해 만료 시 커밋을 중단하고 `TransientNetwork`로 재시도하도록 수정.
  - **P2-A (`meari-core/src/index.rs`, `meari-index/src/{schema.rs,sqlite.rs,sqlite/exclusions.rs}`, `meari-engine/src/sync.rs`):** SQLite 스키마 v5(`vaults.filter_gen`, `.v4-backup`) 및 `StateIndex::apply_batch_for_filter_gen`을 추가해 필터/규칙 변경마다 같은 `IMMEDIATE` 트랜잭션 안에서 `filter_gen`을 증가시키고, 라운드 커밋 시 세대가 달라졌으면(ABA 포함) 모든 `Upsert`의 `local_hash`를 원자적으로 제거.
  - 계약·회귀 시험: `crates/meari-index/tests/contract_index_v5.rs`(2건), `crates/meari-engine/tests/contract_audit_engine.rs`(3건), `manifest.rs` 단위 시험(2건).
- **`audit-02` (보안·경계, `gemini-4-hydrogen-medium`):**
  - **P1-3 (`crates/meari/src/daemon.rs`):** `std::net::TcpListener::try_clone`으로 `port_guard`를 확보해 `remove_discovery`에서 `http.json`을 삭제한 직후 `port_guard`와 `lock`을 해제함으로써 종료 유예 중 포트 선점을 차단.
  - **P1-4 (`crates/meari/src/daemon/files.rs`, `crates/meari/src/discovery.rs`):** Unix에서 `http.json.tmp`를 `0o600`으로 생성하고, `discovery::discover`가 열린 파일 핸들의 `mode & 0o022 != 0`(그룹/기타 쓰기 비트)을 `PermissionDenied`로 거부.
  - **P1-5 (`crates/meari/src/settings/setup.rs`, `crates/meari/src/daemon.rs`):** `setup` 저장 직전(`read_notices`)과 `daemon` 기동(`open_index`)에서 기존 `state.db`의 모든 등록 볼트에 대해 `paths::state_outside_vault`를 재검사해 중첩 시 파일 생성·기동 없이 거부.
  - 계약·회귀 시험: `crates/meari/tests/contract_audit_security.rs`(Windows 2건, Unix 3건).
- **교차 플랫폼 검증:**
  - Windows: `cargo fmt --all -- --check` 통과, `cargo clippy --workspace --all-targets -- -D warnings` 통과, `cargo test --workspace` **882 passed, 0 failed, 14 ignored**.
  - WSL Ubuntu 22.04: `cargo fmt --all -- --check` 통과, `cargo clippy --workspace --all-targets -- -D warnings` 통과, `cargo test --workspace` **873 passed, 0 failed, 14 ignored**(Unix P1-4 `0o600`·`mode & 0o022` 거부 시험 포함).
  - 프로덕션 `#[expect]` **3건**(신규 추가 0건).
- **다음 단계 (트랙 2):** 공개 API·내부 불변식 영어 코드 주석/Rustdoc 보강(`missing_docs` 652건 정비), 자동 문서(`cargo doc --workspace --no-deps`, 경고 0건) 생성 환경 정비, 영역 4 수동 문서 7종 일괄 개편.
