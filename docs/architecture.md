# Meari 아키텍처 개요 (C4 · 시퀀스 · 상태 기계 · 스키마)

이 문서는 Meari 전체 구조를 **C4 모델(L1~L3)**과 **핵심 동작 흐름(시퀀스·상태·ER 다이어그램)**으로 한눈에 볼 수 있게 정리한 시각 안내서다.

- **L4(코드 수준 클래스·모듈·함수 상세)**는 손으로 복제하지 않고 Rustdoc 자동 문서(`pwsh -NoProfile -File scripts/docs.ps1 -Private -Open`)와 IDE(`rust-analyzer` Call Hierarchy)에 위임한다.
- 세부 계약과 데이터 포맷의 정본은 [data-spec.md](./data-spec.md) 및 `docs/modules/*/interface.md`다.

---

## 1. C4 Level 1 — System Context

```mermaid
flowchart LR
    User["사용자 (Windows / Linux)"]
    Browser["로컬 브라우저 (온디맨드 대시보드)"]
    Meari["Meari (meari + meari-tray)"]
    LocalFS["로컬 볼트 폴더들 (기기별 독립 경로)"]
    R2["Cloudflare R2 / S3 호환 버킷 (유일한 원격 백엔드)"]

    User -->|"CLI 명령 · 파일 편집"| Meari
    User -->|"이슈 결재 · 탐색 · 제외 규칙"| Browser
    Browser -->|"HTTP 127.0.0.1 (HTMX + Session)"| Meari
    Meari <-->|"파일 감시 · 스캔 · 원자적 반영"| LocalFS
    Meari <-->|"S3 HTTPS (If-Match 장부 · BLAKE3 블롭 · gc/lease)"| R2
```

- 중계 서버나 외부 DB 없이 **오브젝트 스토리지 버킷 1개 + 기기별 로컬 SQLite 1개**로 다중 기기 비동기·동시 동기화를 처리한다.

---

## 2. C4 Level 2 — Container

```mermaid
flowchart TB
    subgraph Device["로컬 기기 (Windows 또는 Linux)"]
        direction TB
        Tray["meari-tray (Windows 전용, 시스템 트레이 · OS 토스트)"]
        Browser["로컬 웹 브라우저"]

        subgraph CoreBin["meari 본체 바이너리 (헤드리스 단일 실행 파일)"]
            CLI["CLI 명령 (setup · vault · sync · gc · inbox · trash · install)"]
            Web["로컬 HTTP / HTMX 서버 (127.0.0.1, axum + askama)"]
            Daemon["백그라운드 데몬 (Supervisor · VaultLoop · GcLoop)"]
        end

        subgraph StateDir["상태 폴더 (OS 앱 데이터 경로, 볼트 외부 강제)"]
            DB[("state.db (SQLite WAL, 스키마 v5)")]
            Cfg["config.toml · credentials (0600)"]
            RunFiles["api.token (0600) · http.json (0600) · daemon.lock · daemon.log"]
        end

        Vaults["로컬 볼트 폴더들 (숨김 폴더 무오염)"]
    end

    subgraph Remote["Cloudflare R2 / S3 버킷"]
        Manifests["vaults/&lt;vault_id&gt;/manifest (7B 봉투 + Postcard + Zstd)"]
        Blobs["blobs/blake3/&lt;ab&gt;/&lt;hash&gt; (내용 주소화 불변 블롭)"]
        Lease["gc/lease (원격 시각 기반 GC 임대)"]
    end

    Tray -->|"http.json 발견 · X-Meari-Token"| Web
    Browser -->|"세션 쿠키 · CSRF 가드"| Web
    CLI -->|"데몬 기동 시 HTTP / 미기동 시 직접 실행"| Web
    CLI --> DB
    CLI --> Cfg
    Web --> Daemon
    Web --> DB
    Daemon --> DB
    Daemon --> RunFiles
    Daemon <-->|"notify 감시 · 스캔 · 원자적 교체"| Vaults
    Daemon <-->|"S3 HTTPS"| Manifests
    Daemon <-->|"S3 HTTPS"| Blobs
    Daemon <-->|"S3 HTTPS"| Lease
```

---

## 3. C4 Level 3 — Crate & Component 구조

### 3.1 워크스페이스 크레이트 의존 그래프

```mermaid
flowchart BT
    Core["meari-core (도메인 모델 · 고정 trait · 순수 정책 4종 · API DTO, I/O 없음)"]
    Storage["meari-storage (S3ObjectStore · InMemoryObjectStore · EnvelopeManifestCodec)"]
    Index["meari-index (SqliteStateIndex · 스키마 v5 · WITHOUT ROWID)"]
    Engine["meari-engine (SyncEngine · Collector · Restore · Supervisor · VaultLoop · Notify)"]
    Meari["meari (CLI · daemon · web/HTMX · settings · install)"]
    Tray["meari-tray (Windows 트레이 · 토스트 · 순수 상태 모델)"]

    Storage --> Core
    Index --> Core
    Engine --> Core
    Engine --> Storage
    Engine --> Index
    Meari --> Core
    Meari --> Storage
    Meari --> Index
    Meari --> Engine
    Tray --> Core
```

### 3.2 `meari-engine` 및 `meari::web` 내부 컴포넌트

```mermaid
flowchart LR
    subgraph WebLayer["meari::web (127.0.0.1)"]
        Guard["보안 가드 (Host · Token/Session · Origin/HX-Request · CSP)"]
        Api["JSON API (/api/v1/*)"]
        Pages["Askama + HTMX 화면 (/ · /inbox · /vaults · /exclusions · /browse · /trash)"]
        Guard --> Api
        Guard --> Pages
    end

    subgraph Runtime["meari-engine::daemon"]
        Sup["Supervisor (볼트 기동 · 해제 · 상태 기계)"]
        Cache["VaultFilterCache (동적 제외 규칙 캐시)"]
        Watch["NotifySource (OS 커널 감시 + 디바운스)"]
        VLoop["VaultLoop (폴링 · 감시 · 보류 결재 · 즉시 깨우기)"]
        GLoop["GcLoop (주기 GC · 임계치 결재 비우기)"]
        Sup --> VLoop
        Sup --> GLoop
        Watch --> Cache
        Watch --> VLoop
    end

    subgraph Ops["핵심 실행기"]
        Sync["SyncEngine (3-Way 라운드 · If-Match · 시효 가드)"]
        Restore["restore (휴지통 논리 복원)"]
        GC["Collector (gc/lease · 휴지통 정리 · 고아 삭제)"]
    end

    Api --> Sup
    Api --> Cache
    Pages --> Sup
    VLoop --> Sync
    GLoop --> GC
    Api --> Restore
```

---

## 4. 핵심 동작 시퀀스

### 4.1 3-Way 동기화 라운드와 `If-Match` 경합·시효 가드

```mermaid
sequenceDiagram
    participant VL as VaultLoop / CLI
    participant SE as SyncEngine
    participant DB as SqliteStateIndex (v5)
    participant FS as Local Vault FS
    participant S3 as R2 / ObjectStore

    VL->>SE: sync_once_with(vault_id, control)
    SE->>DB: vault_filter(vault_id) -> (filter_gen, rules)
    SE->>FS: scan_vault(root, filter, base_hashes)
    Note over SE,FS: (size, mtime) 변경 파일만 BLAKE3 스트리밍 해싱

    loop 최대 3회 커밋 시도 (412 PreconditionFailed 시 재계획)
        SE->>S3: get_stream("vaults/<id>/manifest") -> (ETag, Remote)
        SE->>SE: DefaultSyncPlanner::plan(Base, Local, Remote, SafetyThresholds)
        alt 안전 브레이크(Hold) 발동
            SE-->>VL: SyncOutcome::NeedsApproval(token)
        else 정상 계획
            SE->>SE: (wall_start, mono_start) 기록
            SE->>S3: put_stream("blobs/blake3/...") 병렬 업로드 (최대 8)
            SE->>SE: upload_stale 검사 (시계 드리프트 >30s 또는 >1h 시 중단)
            SE->>S3: put_stream("vaults/<id>/manifest", IfMatch/IfNoneMatch)
        end
    end

    SE->>FS: 다운로드 병렬 반영 (임시 파일 -> 원자적 교체) + 조상 폴더 복원
    SE->>DB: apply_batch_for_filter_gen(..., expected_filter_gen)
    Note over DB: 단일 IMMEDIATE 트랜잭션에서 filter_gen 불일치 시 local_hash 자동 제거
    SE->>DB: record_round(Completed / Hold / Failed)
    SE-->>VL: SyncReport
```

### 4.2 GC 3중 안전 규약 (`gc/lease` · 재나열 · 묶음 확인)

```mermaid
sequenceDiagram
    participant GL as GcLoop / meari gc
    participant GC as Collector
    participant S3 as R2 / ObjectStore

    GL->>GC: collect(options)
    GC->>S3: 원격 시각 탐침 (HEAD/PUT 메타데이터 Last-Modified)
    GC->>S3: put_stream("gc/lease", IfNoneMatch 또는 만료 시 IfMatch)
    Note over GC,S3: 임대 획득 실패 시 LeaseHeld로 즉시 종료

    GC->>S3: list("vaults/") -> 모든 볼트 장부 읽기
    loop 볼트별 만료 휴지통 정리
        GC->>S3: put_stream("vaults/<id>/manifest", IfMatch)
    end

    GC->>S3: list("blobs/blake3/") + 모든 장부 재읽기
    GC->>GC: DefaultGcPlanner::plan(보호집합 = 항목 ∪ 휴지통, 원격시각 기준 유예 7일)

    loop 삭제 묶음 (배치 상한 · 취소 확인)
        GC->>S3: head("gc/lease") -> ETag 일치 · 남은 시간 · 시계 드리프트 재확인
        GC->>S3: delete_batch(고아 블롭 키 묶음)
    end

    GC->>S3: delete_batch(["gc/lease"]) 임대 반납
```

### 4.3 로컬 HTTP 발견 · 세션 로그인 · CSRF 방어

```mermaid
sequenceDiagram
    participant C as CLI / meari-tray / Browser
    participant FS as State Dir
    participant W as meari::web (127.0.0.1)

    Note over W,FS: 기동 시 api.token(0600) 준비 -> 포트 바인드(port_guard 보유) -> http.json(0600) 원자적 기록
    C->>FS: discover(): http.json(쓰기 비트 0o022 거부) + daemon.lock 확인
    C->>W: POST /api/v1/session/code (Host: 127.0.0.1:PORT, X-Meari-Token)
    W->>W: 상수 시간 토큰 검증 -> 일회용 코드 발급
    W-->>C: 200 { login_url: "http://127.0.0.1:PORT/login?code=..." }

    C->>W: 브라우저 GET /login?code=...
    W-->>C: 303 / + Set-Cookie (HttpOnly; SameSite=Strict; Path=/)

    C->>W: HTMX 쓰기 요청 (Cookie + Origin: http://127.0.0.1:PORT + HX-Request: true)
    W->>W: Host · Session · Origin · HX-Request 검증 -> 핸들러 실행
    W-->>C: 200 HTML 조각 (엄격한 CSP 헤더)
    Note over W,FS: 종료 유예 중 port_guard 유지 -> http.json 삭제 직후 port_guard · daemon.lock 해제
```

### 4.4 M7 제외 규칙 변경과 스키마 v5 `filter_gen` 경합 방어

```mermaid
sequenceDiagram
    participant Sync as 진행 중인 SyncEngine 라운드
    participant API as Web/CLI 제외 규칙 변경
    participant DB as SqliteStateIndex (v5)
    participant Cache as VaultFilterCache

    Sync->>DB: vault_filter(vault_id) -> filter_gen = N
    Note over Sync: 원격 전송·다운로드 진행 중 (로컬 편집 + ABA 규칙 추가/제거 발생 가능)

    API->>DB: add_exclusion / remove_exclusion / set_filter_preset
    Note over DB: 단일 IMMEDIATE 트랜잭션: 규칙 반영 + vaults.filter_gen = N + 1 (+ local_hash 무효화)
    API->>Cache: refresh(vault_id)
    API->>API: SyncRequests::request(vault_id) 즉시 재동기화 예약

    Sync->>DB: apply_batch_for_filter_gen(mutations, etag, expected = N)
    Note over DB: 같은 IMMEDIATE 트랜잭션에서 SELECT filter_gen (N+1 != N) -> Upsert의 local_hash를 NULL로 기록
    Note over Sync: 다음 예약 라운드에서 변경 파일을 빠짐없이 재해싱하여 업로드
```

---

## 5. 상태 기계

### 5.1 데몬 감독자(`Supervisor`) 볼트 상태

```mermaid
stateDiagram-v2
    [*] --> Idle: 볼트 등록
    Idle --> Syncing: 기동 Catch-up / Notify 디바운스 / 폴링 / 규칙 변경
    Syncing --> Idle: 라운드 완료 (Completed)
    Syncing --> Hold: 안전 브레이크 발동 (NeedsApproval)
    Hold --> Syncing: 결재 승인 / 제외 처리 / 로컬 복구
    Syncing --> ErrorBackoff: 일시 네트워크·저장소 오류
    ErrorBackoff --> Syncing: 지수 백오프 만료 / 즉시 요청
    Idle --> Removing: 볼트 연결 해제 요청
    Syncing --> Removing: 취소 신호 + 종료 대기
    Hold --> Removing: 볼트 연결 해제 요청
    ErrorBackoff --> Removing: 볼트 연결 해제 요청
    Removing --> [*]: 상태 DB 제거 + 캐시 정리 완료
```

### 5.2 이슈 보관함(`inbox_issues`) 전이

```mermaid
stateDiagram-v2
    [*] --> Open: 보류 / 충돌 사본 / 휴지통 임계치 / 막힌 경로 발생
    Open --> Acknowledged: 사용자 확인 (Conflict · TrashThreshold · Blocked)
    Open --> Requested: 사용자 결재 요청 (Hold 승인 · TrashThreshold 비우기)
    Requested --> Completed: 데몬이 요청 작업 완료
    Open --> Completed: 조건 자연 해소 (로컬 복구 · 제외 후 재평가 · 휴지통 감소)
    Open --> Superseded: 새 보류 토큰으로 대체 / 제외 규칙 적용
    Requested --> Acknowledged: 휴지통 임계치 요청 철회
    Acknowledged --> [*]
    Completed --> [*]
    Superseded --> [*]
```

---

## 6. 로컬 상태 DB ER 다이어그램 (SQLite 스키마 v5)

```mermaid
erDiagram
    vaults ||--o{ entries : "ON DELETE CASCADE"
    vaults ||--o{ inbox_issues : "ON DELETE CASCADE"
    vaults ||--o{ blocked_paths : "ON DELETE CASCADE"
    vaults ||--o{ vault_exclusions : "ON DELETE CASCADE"

    vaults {
        TEXT vault_id PK
        TEXT local_path UK
        TEXT remote_endpoint
        TEXT remote_bucket
        TEXT last_etag
        INTEGER filter_preset "DEFAULT 1"
        INTEGER state "DEFAULT 0"
        INTEGER last_synced_at_ms
        TEXT last_error
        TEXT watch_error
        INTEGER trash_state "DEFAULT 0 (v3)"
        INTEGER filter_gen "DEFAULT 0 (v5)"
    }

    entries {
        TEXT vault_id PK "WITHOUT ROWID"
        TEXT parent_dir PK
        TEXT name PK
        INTEGER is_dir
        BLOB base_hash
        BLOB local_hash
        INTEGER size
        INTEGER mtime_ns
        INTEGER sync_status
    }

    inbox_issues {
        INTEGER issue_id PK "AUTOINCREMENT"
        TEXT vault_id FK
        INTEGER kind
        TEXT target_path
        TEXT detail_msg
        INTEGER created_at
        INTEGER resolved
        TEXT approval_token "v2"
        INTEGER requested_action "v2"
        INTEGER excludable "DEFAULT 0 (v4)"
    }

    blocked_paths {
        TEXT vault_id PK "WITHOUT ROWID (v3)"
        TEXT path PK
        INTEGER reason
    }

    vault_exclusions {
        TEXT vault_id PK "WITHOUT ROWID (v4)"
        TEXT pattern PK "COLLATE NOCASE"
    }
```

---

## 7. L4(코드 수준) 탐색 방법

- **Rustdoc HTML 생성 및 열람 (공개 API / 내부 항목 포함):**
  ```powershell
  pwsh -NoProfile -File scripts/docs.ps1 -Open
  pwsh -NoProfile -File scripts/docs.ps1 -Private -Open
  ```
- **실시간 호출 그래프(Call Graph):** 비동기(`tokio`) Rust 코드는 정적 콜그래프 도구보다 IDE의 `rust-analyzer` **Call Hierarchy**(`Incoming Calls` / `Outgoing Calls`)를 쓰는 편이 정확하고 노이즈가 없다.
