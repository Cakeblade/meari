# 공통 데이터 규격 및 기본 스키마 (data-spec.md)

> **연관 문서:** 각 모듈이 알고리즘 교체를 위해 준수하는 고정 입출력 트레이트 계약은 모듈별 인터페이스 명세([sync-policy](./modules/sync-policy/interface.md), [storage](./modules/storage/interface.md), [daemon](./modules/daemon/interface.md), [frontend](./modules/frontend/interface.md))에서 정의하며, 이 문서는 모든 모듈이 공유하는 **원시 데이터 표현 방식**과 **기본 저장소 스키마**를 정의한다.

## 1. 설계 목표
볼트 내 파일 수가 수만~수십만 개 규모로 늘어나더라도 아래 세 가지 핵심 연산이 지연 없이 즉각 수행되어야 한다.

1. **단건 경로 조회 (Random Point Lookup):** 파일시스템 이벤트 발생 시 특정 상대 경로의 이전 상태를 `O(log N)`으로 즉시 조회한다.
2. **디렉터리 리스팅 (Directory Listing):** FTP 스타일 웹 대시보드에서 특정 폴더를 열었을 때, 하위 손자 디렉터리를 전수 스캔하지 않고 **직속 자식 항목(`k`개)만 `O(log N + k)`로 즉시 반환**한다.
3. **고속 직렬화 및 대조:** 원격 장부(`manifest.zst`)의 파싱 부하를 최소화하고 메모리 위에서도 즉시 이진 탐색이 가능하도록 정렬된 바이너리 구조를 사용한다.

---

## 2. 핵심 표현 규칙과 알고리즘 독립성

특정 해시, 직렬화, 압축, 인덱스 알고리즘에 영구 종속되지 않도록 **자기 기술형(Self-describing) 식별자**와 **인터페이스 분리**를 기본 원칙으로 삼는다.

* **경로 논리 분리 (`parent_dir` + `name`):**
  모든 항목의 볼트 내 상대 경로를 마지막 `/` 기준으로 부모 경로(`parent_dir`, 루트 직속이면 `""`)와 항목 이름(`name`)으로 분리해 다룬다. 이를 통해 단건 경로 탐색과 폴더별 직속 범위 조회를 동시에 최적화한다.
* **알고리즘 태그가 포함된 해시 (Tagged Digest):**
  특정 해시 길이나 종류(`BLAKE3` 32바이트 등)를 하드코딩하지 않고 **`알고리즘 식별자(1바이트 태그 또는 접두어) + 원시 해시 바이트(가변 길이 BLOB)`** 형태로 표현한다(예: `0x01` = BLAKE3, `0x02` = SHA-256). 추후 해시 알고리즘을 변경하더라도 기존 블롭과 새 블롭이 충돌 없이 공존하며 점진적 전환이 가능하다.
* **교체 가능한 인덱스 계층 (`trait StateIndex`):**
  데몬의 동기화·탐색 로직은 특정 DB 쿼리에 직접 결합하지 않고 `get_entry`, `list_dir`, `search_name`, `diff_manifest` 등의 추상 트레이트(`trait`)만 호출한다. 기본 구현체로 아래의 SQLite 클러스터형 B-Tree를 사용하되, 필요 시 인메모리 기수 트리(Radix Tree), FST(유한 상태 변환기), 또는 순수 Rust KV 엔진(`redb` 등)으로 내부 검색·리스팅 알고리즘을 통째로 교체할 수 있다.

---

## 3. 기본 로컬 인덱스 구현체: SQLite 스키마 (`state.db`)

운영체제 데이터 경로(Windows `%LOCALAPPDATA%\meari`, Linux `$XDG_DATA_HOME/meari` 또는 `~/.local/share/meari`)에 위치하는 단일 SQLite DB(`WAL` 모드 활성화)에서 모든 볼트와 이슈 상태를 관리한다.

* **스키마 버전:** `PRAGMA user_version`으로 관리한다. 0(새 DB)이면 아래 스키마를 만들고 1로 설정, 1이면 그대로 열고, 1보다 크면 더 새 버전의 Meari가 만든 DB이므로 열기를 거부한다.
* **외래 키:** 연결마다 `PRAGMA foreign_keys = ON`. `entries`·`inbox_issues`의 `vault_id`는 `vaults`를 참조하며 볼트를 지우면 함께 지워진다(`ON DELETE CASCADE`).

### ① 볼트 등록 테이블 (`vaults`)
```sql
CREATE TABLE vaults (
    vault_id        TEXT PRIMARY KEY,       -- [a-z0-9_-], 오브젝트 키에 들어간다
    local_path      TEXT NOT NULL UNIQUE,   -- 정규화된 로컬 절대 경로
    remote_endpoint TEXT NOT NULL,          -- 정규화된 S3 엔드포인트 (스킴·호스트 소문자, 끝 '/' 없음)
    remote_bucket   TEXT NOT NULL,          -- 버킷 이름. 동기화 설정과 다르면 거부한다
    last_etag       TEXT,                   -- 마지막으로 동기화 완료한 원격 manifest의 ETag
    filter_preset   INTEGER NOT NULL DEFAULT 1, -- 기본 내장 필터 활성 여부
    state           INTEGER NOT NULL DEFAULT 0  -- 0: 정상, 1: 동기화 중, 2: 보류(Hold)
);
```

### ② 파일 및 디렉터리 기준 상태 테이블 (`entries`)
`WITHOUT ROWID` 클러스터형 B-Tree를 사용하여 같은 폴더(`parent_dir`)에 속한 직속 파일과 하위 폴더 행들이 디스크 페이지 상에 물리적으로 나란히 모이도록 강제한다.

```sql
CREATE TABLE entries (
    vault_id    TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
    parent_dir  TEXT NOT NULL,          -- 예: "" (루트), "2026/papers"
    name        TEXT NOT NULL,          -- 예: "draft.pdf", "figures"
    is_dir      INTEGER NOT NULL,       -- 1: 디렉터리, 0: 일반 파일
    base_hash   BLOB,                   -- [알고리즘 태그 1B + 해시 바이트] (폴더는 NULL)
    local_hash  BLOB,                   -- 현재 로컬 해시 (미변경 시 base_hash와 동일)
    size        INTEGER NOT NULL DEFAULT 0,
    mtime_ns    INTEGER NOT NULL DEFAULT 0,
    sync_status INTEGER NOT NULL DEFAULT 0, -- 0: SYNCED, 1: DIRTY, 2: CONFLICT, 3: BLOCKED
    PRIMARY KEY (vault_id, parent_dir, name)
) WITHOUT ROWID;

-- 볼트 내 파일명 빠른 검색(Random Search)용 인덱스
CREATE INDEX idx_entries_name ON entries (vault_id, name COLLATE NOCASE);

-- 블롭 중복 확인 및 이동 감지를 위한 해시 역조회 인덱스
CREATE INDEX idx_entries_hash ON entries (base_hash) WHERE base_hash IS NOT NULL;
```

* **직속 리스팅 쿼리 (`Index of /2026/papers`):**
  `WHERE vault_id = ? AND parent_dir = '2026/papers' ORDER BY is_dir DESC, name ASC`
  → 하위에 파일이 수십만 개 있어도 현재 폴더의 직속 항목만 연속된 페이지에서 읽어 즉시 반환한다.
* **단건 조회 쿼리 (`2026/papers/draft.pdf`):**
  경로를 `('2026/papers', 'draft.pdf')`로 분리해 기본키로 즉시 조회한다.

### ③ 이슈·알림 보관함 테이블 (`inbox_issues`)
프론트엔드의 사라지지 않는 알림함(Issue Inbox)을 뒷받침하는 영구 큐다.

```sql
CREATE TABLE inbox_issues (
    issue_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    vault_id    TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
    kind        INTEGER NOT NULL,       -- 1: CONFLICT, 2: BLOCKED, 3: MASS_CHANGE_HOLD, 4: TRASH_FULL
    target_path TEXT NOT NULL,
    detail_msg  TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    resolved    INTEGER NOT NULL DEFAULT 0
);
```

---

## 4. 원격 버킷 데이터 규격

### ① 볼트 인덱스 (`vaults/index.json`)
버킷에 존재하는 볼트 목록과 각 볼트 장부의 최신 버전 힌트를 담는 수백 바이트짜리 경량 JSON 파일이다. 다중 볼트 운용 시 개별 볼트를 일일이 폴링하는 대신 이 파일 하나만 `HEAD`로 먼저 확인하여 트랜잭션 횟수를 줄인다.

### ② 볼트 장부 (`vaults/<vault_id>/manifest`) — 봉투 헤더(Envelope) 구조
특정 압축·직렬화 확장자(`.zst` 등)에 묶이지 않도록 오브젝트 키는 확장자 없는 `manifest`로 두고, 파일 선두에 고정 크기 **봉투 헤더(Envelope Header)**를 붙여 직렬화·압축 코덱을 언제든 교체할 수 있게 한다.

```text
[ 4B Magic: "MARI" ][ 1B Schema Ver ][ 1B Codec ID (Postcard/MsgPack/JSON...) ][ 1B Compression ID (Zstd/LZ4/None...) ][ Payload... ]
```

```rust
struct TaggedHash {
    algo: u8,          // 예: 1 = BLAKE3, 2 = SHA256 ...
    digest: Vec<u8>,
}

struct VaultManifest {
    updated_at_ms: i64,
    writer_device: String,
    // 기본 코덱에서는 (parent_dir, name) 사전순 정렬 상태로 기록
    entries: Vec<ManifestEntry>,
    trash: Vec<TrashEntry>,
}

struct ManifestEntry {
    parent_dir: String,
    name: String,
    is_dir: bool,
    blob_hash: Option<TaggedHash>,
    size: u64,
    mtime_ns: i64,
}

struct TrashEntry {
    original_parent: String,
    original_name: String,
    blob_hash: TaggedHash,
    size: u64,
    deleted_at_ms: i64,
}
```

* **정렬 불변식 및 코덱 교체성:** 기본 바이너리 코덱에서는 `entries` 배열을 `(parent_dir, name)` 오름차순으로 정렬하여 기록하며, 같은 키는 한 번만 나온다(중복은 코덱이 거부한다, [storage/interface.md](./modules/storage/interface.md) §3). 덕분에 메모리 적재 즉시 이진 탐색(`O(log N)`)과 디렉터리 슬라이싱(`O(log N + k)`)이 가능하며, 추후 장부 구조 자체를 B-Tree 페이지나 델타 구조로 바꾸더라도 선두의 `Schema Ver`와 `Codec ID`를 통해 하위 호환과 마이그레이션을 처리한다.
* **디버깅 도구:** 어떤 바이너리·압축 코덱이 적용되어 있든 CLI에서 헤더를 해석해 사람이 읽을 수 있는 JSON/표 형태로 출력하는 검사 명령어를 제공한다.
