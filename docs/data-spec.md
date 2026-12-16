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

* **스키마 버전:** `PRAGMA user_version`으로 관리한다. 현재 버전은 5(M7 후속 감사)이다.
  * 0(새 DB)이면 아래 스키마를 만들고 5로 설정한다.
  * 1(M2)이면 "v1 → v2" → "v2 → v3" → "v3 → v4" → "v4 → v5"를 이어서 한다.
  * 2(M3·M4)면 "v2 → v3" → "v3 → v4" → "v4 → v5"를 이어서 한다.
  * 3(M5·M6)이면 "v3 → v4" → "v4 → v5"를 이어서 한다.
  * 4(M7)이면 "v4 → v5 이전"을 한다.
  * 5이면 그대로 연다.
  * 5보다 크면 더 새 버전의 Meari가 만든 DB이므로 열기를 거부한다.
  * 한 단계를 커밋하면 돌아가지 않고 다음 단계로 이어 간다. 단계 사이에 강제 종료되면 다음 열기가 남은 단계부터 한다.
* **v1 → v2 이전 (M3):**
  * **백업:** 이전 트랜잭션에 들어가기 전에 `VACUUM INTO`로 일관된 백업을 DB 파일 옆에 `<DB 파일 이름>.v1-backup`(기본 `state.db.v1-backup`)으로 만든다.
    * WAL 모드라 `state.db` 파일만 복사하면 `-wal`의 내용이 빠진다.
    * 백업 파일이 이미 있으면 그대로 두고 새로 만들지 않는다(가장 오래된 v1 백업을 지킨다).
    * 임시 이름 `state.db.v1-backup.partial`에 다 쓴 뒤 최종 이름으로 바꾼다. 백업 도중 강제 종료되어도 반쯤 쓴 파일이 백업으로 남지 않는다. 남은 임시 파일은 다음 이전 때 지우고 다시 만든다.
    * 백업 전 과정은 DB 쓰기 잠금 안에서 한다(동시에 연 프로세스끼리 줄을 선다).
    * M2 바이너리는 v2 DB를 열지 않으므로, 되돌리려면 이 백업을 쓴다.
  * **이전:** `IMMEDIATE` 트랜잭션 안에서 버전을 다시 읽고(동시에 연 다른 프로세스가 먼저 옮겼을 수 있음) 아래를 한 번에 적용한다. 실패하면 전체가 롤백되고 버전은 1로 남는다.
    * 새 열을 `ALTER TABLE … ADD COLUMN`으로 테이블 끝에 붙인다(새로 만든 v2 스키마와 열 순서가 같다).
    * `vaults.state`의 1(동기화 중)을 0으로 되돌린다.
    * 부분 유일 인덱스를 만든다.
    * `user_version`을 2로 설정한다.
* **v2 → v3 이전 (M5):**
  * **백업:** v1 백업과 같은 규칙으로 `<DB 파일 이름>.v2-backup`(기본 `state.db.v2-backup`)을 만든다. 임시 이름은 `state.db.v2-backup.partial`이고, 이미 있으면 그대로 두며, 전 과정을 DB 쓰기 잠금 안에서 한다.
    * M4 이하 바이너리는 v3 DB를 열지 않는다. 열었다면 `requested_action = 2`를 읽지 못해 실패했을 것이다. 되돌리려면 이 백업을 쓴다.
    * v1에서 이어 옮기면 백업이 둘 남는다(`.v1-backup`은 v1, `.v2-backup`은 v2).
  * **이전:** `IMMEDIATE` 트랜잭션 안에서 버전을 다시 읽고 아래를 한 번에 적용한다. 실패하면 전체가 롤백되고 버전은 2로 남는다.
    * `vaults`에 `trash_state`를 테이블 끝에 붙인다(기존 볼트는 0).
    * `blocked_paths` 테이블을 만든다.
    * `user_version`을 3으로 설정한다.
* **v3 → v4 이전 (M7):**
  * **백업:** 이전 단계와 같은 규칙으로 `<DB 파일 이름>.v3-backup`(기본 `state.db.v3-backup`)을 만든다. 임시 이름은 `state.db.v3-backup.partial`이고, 이미 있으면 그대로 두며, 전 과정을 DB 쓰기 잠금 안에서 한다.
    * M6 이하 바이너리는 v4 DB를 열지 않는다. 되돌리려면 이 백업을 쓴다.
  * **이전:** `IMMEDIATE` 트랜잭션 안에서 버전을 다시 읽고 아래를 한 번에 적용한다. 실패하면 전체가 롤백되고 버전은 3으로 남는다.
    * `inbox_issues`에 `excludable INTEGER NOT NULL DEFAULT 0` 열을 테이블 끝에 붙인다(기존 행은 0).
    * `vault_exclusions` 테이블을 만든다.
    * `user_version`을 4로 설정한다.
* **v4 → v5 이전 (M7 후속 감사):**
  * **백업:** 이전 단계와 같은 규칙으로 `<DB 파일 이름>.v4-backup`(기본 `state.db.v4-backup`)을 만든다. 임시 이름은 `state.db.v4-backup.partial`이고, 이미 있으면 그대로 두며, 전 과정을 DB 쓰기 잠금 안에서 한다.
  * **이전:** `IMMEDIATE` 트랜잭션 안에서 버전을 다시 읽고 아래를 한 번에 적용한다. 실패하면 전체가 롤백되고 버전은 4로 남는다.
    * `vaults`에 `filter_gen INTEGER NOT NULL DEFAULT 0` 열을 테이블 끝에 붙인다(기존 볼트는 0).
    * `user_version`을 5로 설정한다.
* **외래 키:** 연결마다 `PRAGMA foreign_keys = ON`. `entries`·`inbox_issues`·`blocked_paths`·`vault_exclusions`의 `vault_id`는 `vaults`를 참조하며 볼트를 지우면 함께 지워진다(`ON DELETE CASCADE`).

### ① 볼트 등록 테이블 (`vaults`)
```sql
CREATE TABLE vaults (
    vault_id        TEXT PRIMARY KEY,       -- [a-z0-9_-], 오브젝트 키에 들어간다
    local_path      TEXT NOT NULL UNIQUE,   -- 정규화된 로컬 절대 경로
    remote_endpoint TEXT NOT NULL,          -- 정규화된 S3 엔드포인트 (스킴·호스트 소문자, 끝 '/' 없음)
    remote_bucket   TEXT NOT NULL,          -- 버킷 이름. 동기화 설정과 다르면 거부한다
    last_etag       TEXT,                   -- 마지막으로 동기화 완료한 원격 manifest의 ETag
    filter_preset   INTEGER NOT NULL DEFAULT 1, -- 기본 내장 필터 활성 여부
    state           INTEGER NOT NULL DEFAULT 0, -- 0: 정상, 2: 보류(Hold). 1(동기화 중)은 v2부터 쓰지 않는다
    last_synced_at_ms INTEGER,              -- v2: 마지막으로 끝까지 돈 라운드의 시각 (아직 없으면 NULL)
    last_error      TEXT,                   -- v2: 마지막 라운드의 오류 메시지 (그 뒤 라운드가 끝까지 돌면 NULL)
    watch_error     TEXT,                   -- v2: 파일 감시를 걸지 못한 이유 (정상이면 NULL)
    trash_state     INTEGER NOT NULL DEFAULT 0, -- v3: 0: 휴지통 한도를 알리지 않음, 1: 넘어서 이슈를 열었음(열려 있든 확인했든)
    filter_gen      INTEGER NOT NULL DEFAULT 0  -- v5: 필터 프리셋·사용자 제외 규칙이 바뀔 때마다 단조 증가(진행 중 라운드 ABA·TOCTOU 방지)
);
```

* **"동기화 중"은 기록하지 않는다 (v2):** 프로세스가 라운드 도중 죽으면 그 값이 남아 거짓이 된다. 지금 라운드가 도는지는 그 볼트의 잠금 파일(`locks/<vault_id>.lock`)이 잠겨 있는지로 판단한다.
* **`last_error`와 `watch_error`는 출처가 다르다:** 라운드 결과는 `last_error`에만, 감시 상태는 `watch_error`에만 쓴다. 라운드가 성공해도 감시 실패 기록은 지워지지 않는다.
* **볼트 해제 (M6):** 이 기기의 해제는 이 행을 지운다. `entries`·`inbox_issues`·`blocked_paths`의 행은 외래 키(`ON DELETE CASCADE`)로 함께 지워진다. 스키마는 그대로다(daemon §6 "볼트 해제").
* **`trash_state` (v3):** 휴지통을 잰 데몬 라운드만 바꾼다(daemon §2 7번). 1이면 사람이 이슈를 확인해 닫아도 같은 넘침으로 다시 열지 않는다. 휴지통이 한도 아래로 내려가야 0이 된다.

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
    kind        INTEGER NOT NULL,       -- 1: CONFLICT, 2: BLOCKED, 3: MASS_CHANGE_HOLD, 4: TRASH_THRESHOLD
    target_path TEXT NOT NULL,
    detail_msg  TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    resolved    INTEGER NOT NULL DEFAULT 0, -- 0: 열림, 1: 완료, 2: 확인함, 3: 대체됨 (v1은 0·1만 썼다)
    approval_token   TEXT,                  -- v2: MASS_CHANGE_HOLD의 승인 토큰 (그 밖의 종류는 NULL)
    requested_action INTEGER,               -- v2: 결재 요청. NULL: 없음, 1: approve_sync, 2: approve_gc (v3)
    excludable       INTEGER NOT NULL DEFAULT 0 -- v4: MASS_CHANGE_HOLD에서 exclude_path 허용 여부 (1: 허용, 0: 불가)
);

-- v2: 볼트마다 열린 보류 이슈는 하나
CREATE UNIQUE INDEX idx_issues_open_hold ON inbox_issues (vault_id)
    WHERE kind = 3 AND resolved = 0;
-- v2: 같은 대상의 같은 종류 이슈는 열린 것이 하나 (충돌 사본 중복 방지)
CREATE UNIQUE INDEX idx_issues_open_target ON inbox_issues (vault_id, kind, target_path)
    WHERE resolved = 0;
```

* **이슈 번호 (M6):** `AUTOINCREMENT`라 번호를 다시 쓰지 않는다. 이미 열린 같은 이슈가 있으면 삽입하지 않는다. 무시된 삽입도 `sqlite_sequence`를 올리므로, 먼저 읽고 없을 때만 넣는다. 상태 API의 `latest_issue_id`는 `sqlite_sequence`와 `MAX(issue_id)` 중 큰 것이다(daemon §2 "이슈 번호").
* **이슈 행은 만든 뒤 내용을 바꾸지 않는다 (v2):** 바뀌는 것은 `resolved`와 `requested_action`뿐이다. 보류 판정이 바뀌면 옛 이슈를 3(대체됨)으로 닫고 새 행을 연다. 그래서 이슈 id로 결재하면 언제나 사람이 본 토큰을 승인한다.
* **결재 요청:** `requested_action`은 열린 보류 이슈(1)와 열린 휴지통 한도 이슈(2, v3)에만 붙고, 데몬이 켜져 있을 때만 기록한다. 데몬은 시작할 때 남아 있는 결재 요청을 지운다(꺼진 사이에 쌓인 결재가 나중에 갑자기 실행되지 않게).

### ④ 동기화하지 못하는 경로 (`blocked_paths`, v3)
사용자가 고쳐야 풀리는 막힘이다(M5-f). 끝까지 돈 라운드가 그 볼트의 행을 통째로 갈아 끼우고, 경로마다 `Blocked` 이슈를 여닫는다(daemon §2 7번). 행이 남아 있는 동안 확인한 이슈는 다시 열리지 않는다.

```sql
CREATE TABLE blocked_paths (
    vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
    path     TEXT NOT NULL,      -- 볼트 기준 상대 경로 ('/' 구분)
    reason   INTEGER NOT NULL,   -- 1: InvalidName, 2: CaseCollision, 3: FileTooLarge
    PRIMARY KEY (vault_id, path)
) WITHOUT ROWID;
```

### ⑤ 볼트별 사용자 제외 규칙 (`vault_exclusions`, v4)
이 기기에서 볼트마다 동기화하지 않을 경로·이름 규칙이다(M7, [daemon/interface.md](./modules/daemon/interface.md) §4). 원격 장부에는 저장하지 않는 로컬 설정이다.

```sql
CREATE TABLE vault_exclusions (
    vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
    pattern  TEXT NOT NULL COLLATE NOCASE, -- 단일 정규형 규칙 (최대 512바이트, 볼트당 최대 500개)
    PRIMARY KEY (vault_id, pattern)
) WITHOUT ROWID;
```

* **정규형과 대소문자:** `COLLATE NOCASE`는 ASCII 26자만 접고 비ASCII UTF-8은 바이트 그대로 비교하므로, 매처의 `eq_ignore_ascii_case`와 1:1로 일치한다. 같은 규칙(대소문자 차이 포함)의 중복 삽입은 멱등 성공한다.
* **볼트 해제:** `ON DELETE CASCADE`로 볼트 해제 시 함께 지워진다.

---

## 4. 원격 버킷 데이터 규격

### ① 볼트 인덱스 (`vaults/index.json`, M6에서 없앰)
만든 적이 없고 만들지 않는다(plans/M6.md Y1). 버킷의 볼트 목록은 `vaults/` 아래 장부 객체를 나열해 얻는다(GC는 daemon §8, 원격 볼트 목록은 frontend §5②). 기기마다 따로 고쳐야 하는 파일이 없으니 맞지 않는 목록도 없다. 키 `vaults/index.json`은 예약으로 남아, 나열하는 쪽이 건너뛴다.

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
* **휴지통 항목 식별자 (M4):** `(original_parent, original_name, deleted_at_ms)`로 항목 하나를 가린다.
  * 근거: 한 커밋은 한 경로를 한 번만 휴지통에 넣는다(장부의 키는 유일하다). 그리고 `deleted_at_ms`는 그 커밋의 `updated_at_ms`이며, 커밋마다 `max(now, 이전 + 1)`로 엄격히 커진다. 그래서 같은 식별자가 두 번 생기지 않는다.
  * 휴지통에 폴더 항목은 없다. 폴더를 지우면 그 아래 파일만 휴지통에 들어간다.
* **복원 (M4):** 휴지통에서 항목을 빼고 `entries`에 파일 항목(필요하면 조상 폴더 항목도)을 넣은 장부를 한 번에 커밋한다([daemon/interface.md](./modules/daemon/interface.md) §7).
  * 블롭은 복사하지 않고 같은 해시를 그대로 가리킨다.
  * 원래 수정 시각을 모르므로 `mtime_ns = deleted_at_ms × 1,000,000`(포화 곱)이다.
  * 같은 내용이 이미 그 자리에 있어 복원하지 않은 항목(`already_present`)은 휴지통에 남는다.
* **휴지통 정리 (M5):** GC는 보관 기한이 지난 휴지통 항목을 걷어 낸 장부를 커밋한다. `entries`는 바꾸지 않는다([daemon/interface.md](./modules/daemon/interface.md) §8).

### ③ 원격 정리 객체 (M5)
GC가 쓰는 객체는 `gc/` 아래에만 있다. `vaults/`·`blobs/` 나열에는 나오지 않는다.

* **임대 (`gc/lease`):** UTF-8 JSON. 시각은 모두 원격 시각(Unix ms, [daemon/interface.md](./modules/daemon/interface.md) §8 "원격 시각")이다.
  ```json
  {
    "format": 1,
    "state": "running",
    "holder": "pc-a",
    "acquired_at_ms": 1765500000000,
    "duration_ms": 3600000,
    "last_completed_at_ms": 1765413600000,
    "last_completed_by": "pc-b"
  }
  ```
  * `state`는 `"running"`(판이 도는 중)이나 `"idle"`(끝남)이다. `idle`이면 `acquired_at_ms`·`duration_ms`는 지난 판의 값이고 살아 있는 임대로 보지 않는다.
  * `last_completed_at_ms`·`last_completed_by`는 아직 완료된 판이 없으면 `null`이다.
  * **모르는 꼴이면 돌지 않는다:** 64 KiB를 넘거나, JSON으로 해석할 수 없거나, `format`이 1이 아니거나, `state`가 둘 중 하나가 아니거나, `duration_ms`가 0 이하이면 그 판을 하지 않고 보고한다. 임대는 건드리지 않는다. 새 형식의 임대를 옛 실행 파일이 덮어쓰지 않게 하려는 것이다.
  * 살아 있는 임대는 `state`가 `"running"`이고 원격 시각이 `acquired_at_ms + duration_ms` 전일 때뿐이다.
  * 지우지 않는다. 버킷당 하나뿐이다.
* **원격 시각 탐침 (`gc/probe/<기기 이름>`):** 본문은 짧은 고정 문자열이다. 쓴 뒤 `HEAD`의 `Last-Modified`를 원격 시각으로 읽는다. 기기마다 하나이고 지우지 않는다. 기기 이름에는 `/`를 쓸 수 없으므로 키가 한 구간이다.

---

## 5. 상태 폴더 파일 (M4에서 정리)

상태 폴더는 §3의 운영체제 데이터 경로이고, `--state-dir`이나 `MEARI_STATE_DIR`로 바꿀 수 있다. 볼트 폴더 안에는 둘 수 없다.

```text
<상태 폴더>/
├── state.db, state.db-wal, state.db-shm   로컬 인덱스와 이슈 보관함 (§3)
├── state.db.v1-backup                     v1 → v2 이전 백업 (M3, 있을 때만)
├── locks/
│   ├── .daemon.lock                       데몬이 사는 동안 (M3)
│   ├── .tray.lock                         트레이가 사는 동안 (M4)
│   └── <vault_id>.lock                    그 볼트의 라운드 동안 (M2)
├── api.token                              로컬 제어 API 토큰 (M4)
├── config.toml                            설정 (M6, 사람이 고침, 없어도 됨)
├── credentials                            원격 접근 키 한 쌍 (M6, 비밀값)
├── meari.png                              Windows 알림 아이콘 (M6, `meari install`이 씀, `uninstall`이 지움)
├── http.json                              데몬의 HTTP 발견 파일 (M4, 데몬이 도는 동안)
└── daemon.log                             트레이가 띄운 데몬의 로그 (M4)
```

* **잠금 파일:** 끝날 때 지우지 않는다(지우면 다른 프로세스의 열기와 잠그기 사이에 새 파일이 생기는 경합, M2 U7). 보는 쪽은 파일을 만들지 않는다([daemon/interface.md](./modules/daemon/interface.md) §6 "잠금").
* **`api.token` (M4):**
  * 내용은 무작위 32바이트를 소문자 16진수 64자로 쓴 것이다. 줄바꿈 없이 쓴다. 읽을 때는 앞뒤 공백을 무시하고, 16진수 64자가 아니면 데몬이 시작을 거부한다.
  * 데몬이 잠금을 얻은 뒤, 파일이 없을 때만 만든다(`create_new`). 그래서 두 데몬이 동시에 만들지 않는다.
  * **Unix:** 만들 때 `mode(0o600)`으로 권한을 정한다(만든 뒤 바꾸지 않는다). 이미 있는 파일이 그룹이나 다른 사용자에게 권한이 있으면(`mode & 0o077 != 0`) 데몬이 시작을 거부하고 `chmod 600`을 안내한다.
  * **Windows:** 상태 폴더(`%LOCALAPPDATA%`)의 상속 권한에 기댄다. 상태 폴더를 사용자 프로필 밖에 두면 다른 사용자가 읽을 수 있다([frontend/interface.md](./modules/frontend/interface.md) §3⑥ 남는 위험 3).
  * 교체: 파일을 지우고 데몬을 다시 켠다.
* **`http.json` (M4):** `meari_core::api::HttpDiscovery`의 JSON이다.
  ```json
  { "port": 47700, "pid": 12345, "started_at_ms": 1765000000000 }
  ```
  * 데몬이 포트를 바인딩한 뒤 `http.json.tmp`에 다 쓰고 `http.json`으로 이름을 바꾼다(있으면 덮어쓴다). 반쯤 쓴 파일을 읽는 일이 없다.
  * 정상 종료면 데몬 잠금을 놓기 전에 지운다. 강제 종료로 남은 파일은 풀린 데몬 잠금으로 "데몬 꺼짐"임을 안다.
  * 다음 데몬은 잠금을 얻자마자 남은 파일을 지우고, 포트를 바인딩한 뒤에 새로 쓴다. 그래서 잠금이 잡혀 있는데 옛 포트를 가리키는 파일이 보이는 때가 거의 없다.
  * 토큰을 담지 않는다.
* **`daemon.log` (M4):** 트레이가 콘솔 창 없이 띄운 데몬의 `--log-file`이다. M5부터 크기로 회전한다(daemon §6 "로그 파일").
* **`config.toml` (M6):** 사람이 고치는 설정이다. 결정 근거는 plans/M6.md Y4~Y7이다.
  ```toml
  device_name = "pc-a"

  [remote]
  endpoint = "https://<계정>.r2.cloudflarestorage.com"
  bucket = "meari"
  region = "auto"            # 없으면 auto
  allow_http = false         # 없으면 false

  [daemon]
  http_port = 47700
  poll_interval = 15         # 초
  debounce = 2               # 초
  log_file = "daemon.log"    # 상대 경로는 상태 폴더 기준
  log_max_size = "10MiB"

  [trash]
  retention = "30d"
  limit_entries = 1000
  limit_size = "1GiB"

  [gc]
  interval = "24h"
  grace = "7d"

  [safety]
  max_batch_create_count = 2000
  max_batch_upload_bytes = "2GiB"
  max_batch_delete_count = 200
  ```
  * **키와 인자·환경 변수:**

    | 키 | 인자 | 환경 변수 |
    |---|---|---|
    | `device_name` | | `MEARI_DEVICE_NAME` |
    | `remote.endpoint` | `vault add --endpoint` | `MEARI_S3_ENDPOINT` |
    | `remote.bucket` | `vault add --bucket` | `MEARI_S3_BUCKET` |
    | `remote.region` | | `MEARI_S3_REGION` |
    | `remote.allow_http` | | `MEARI_S3_ALLOW_HTTP`(`1`이면 참) |
    | `daemon.http_port` | `--http-port` | |
    | `daemon.poll_interval` | `--poll-interval` | |
    | `daemon.debounce` | `--debounce` | |
    | `daemon.log_file` | `--log-file` | |
    | `daemon.log_max_size` | `--log-max-size` | |
    | `trash.retention` | `--trash-retention` | |
    | `trash.limit_entries` | `--trash-limit-entries` | |
    | `trash.limit_size` | `--trash-limit-size` | |
    | `gc.interval` | `--gc-interval` | |
    | `gc.grace` | `--gc-grace` | |
    | `safety.max_batch_create_count` | | |
    | `safety.max_batch_upload_bytes` | | |
    | `safety.max_batch_delete_count` | | |
  * **우선순위:** 키마다 인자 > 환경 변수 > 설정 파일 > 기본값이다. 빈 환경 변수는 없는 것으로 본다. 그래서 엔드포인트와 버킷이 다른 곳에서 올 수 있다. `meari config`가 키마다 값과 출처를 보인다.
  * **값:** 같은 인자와 형식과 범위가 같다. 정수 인자는 TOML 정수, 단위가 붙는 값은 문자열(`"30d"`, `"10MiB"`, usage.md §2)이다.
    * 상대 경로(`daemon.log_file`)는 상태 폴더 기준이다. 인자 `--log-file`의 상대 경로는 지금처럼 작업 폴더 기준이다.
    * `log_max_size`는 합친 결과에 로그 파일이 있을 때만 뜻이 있다. 인자로 `--log-max-size`를 줬는데 로그 파일이 없으면 오류다.
  * **오류:** UTF-8 TOML이 아님, 모르는 키, 틀린 형식, 범위 밖 값은 오류다. 그 파일을 쓰는 명령은 파일 경로와 줄을 알리고 시작하지 않는다. 비밀값 키(`access_key_id`·`secret_access_key`)도 모르는 키다. 비밀값이 이 파일에 섞이지 않게 하려는 것이다.
  * **읽는 때:** 명령마다 시작할 때 한 번 읽는다. 데몬은 로그를 열기 전에 읽는다. 바꾸면 데몬을 다시 띄워야 적용된다.
  * **상태 폴더 자체**(`--state-dir`·`MEARI_STATE_DIR`)는 이 파일로 정할 수 없다.
  * **`meari setup`이 쓰는 규칙 (M6-c, plans/M6.md Z1):**
    * `setup`은 `device_name`과 `remote.*`만 쓴다. 파일이 없으면 그 키들과 나머지 키의 주석 예시로 새로 만든다.
    * 파일이 있으면 `toml`의 `DeTable::parse`가 주는 값의 바이트 범위만 바꾼다. 주석, 다른 키, 공백, 줄 끝(`\r\n`)은 그대로다. 빠진 키는 그 표(`device_name`은 첫 표 헤더 앞, `remote.*`는 `[remote]` 표 끝, 없으면 파일 끝에 새 `[remote]`)에 넣는다. `remote`가 인라인 표나 점 표기로만 있어 넣을 자리가 없으면 고치지 않고 오류다.
    * 고친 결과를 다시 읽어 모든 키의 값이 의도대로인지 확인한 뒤에만 쓴다. 쓰기는 `credentials`와 같다(임시 파일 → 이름 바꾸기).
  * **트레이가 띄운 데몬:** 트레이는 `--log-file <상태 폴더>/daemon.log`를 인자로 주므로 `daemon.log_file`보다 앞선다.
* **`credentials` (M6):** 원격 접근 키 한 쌍이다. `meari setup`이 쓴다. 결정 근거는 plans/M6.md Y5다.
  ```toml
  access_key_id = "<접근 키 id>"
  secret_access_key = "<비밀 키>"
  ```
  * 두 키가 모두 있어야 하고, 모르는 키는 오류다.
  * **한 쌍으로 고른다:**
    * 환경 변수 `MEARI_S3_ACCESS_KEY_ID`·`MEARI_S3_SECRET_ACCESS_KEY` 중 하나라도 있으면 환경 변수 둘을 쓴다. 하나만 있으면 오류다.
    * 둘 다 없으면 이 파일을 쓴다.
    * 출처가 다른 키 id와 비밀 키가 섞이지 않게 하려는 것이다.
  * **권한:** `api.token`과 같다. Unix에서 그룹·다른 사용자 권한이 있으면(`mode & 0o077 != 0`) 읽기를 거부하고 `chmod 600`을 안내한다. Windows는 상태 폴더의 상속 권한에 기댄다.
  * **쓰기:** 같은 폴더에 임시 파일을 `create_new`로 만든다(Unix면 `mode(0o600)`). 다 쓴 뒤 `credentials`로 이름을 바꾼다. 그래서 비밀값이 넓은 권한으로 보이는 순간이 없고, 반쯤 쓴 파일을 읽는 일도 없다.
  * 비밀 키는 로그·오류·`meari config` 출력에 나오지 않는다(engineering-rules §5.1). `meari config`는 "있음/없음"과 출처만 보인다.
