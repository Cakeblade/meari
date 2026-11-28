# 동기화 데몬 내부 인터페이스 (daemon/interface.md)

> **연관 문서:** 데몬의 전체 수명 주기와 필터·안전 브레이크 개념은 [개요 문서 (overview.md)](./overview.md)를, 기본 SQLite 테이블 설계는 [데이터 규격 (../../data-spec.md)](../../data-spec.md)을 참고한다.

## 1. 설계 목적
데몬 내부에서 성능과 정책에 직접 영향을 주는 세 가지 핵심 알고리즘(**로컬 검색·리스팅 인덱스**, **파일 해시 계산기**, **경로 필터**)의 입출력 양식을 고정한다.

특히 **단건 조회(Random Search)**와 **폴더별 목록 조회(Listing)** 인터페이스를 명확히 분리·고정하여, 기본 SQLite B-Tree 구현체를 나중에 인메모리 트리(Radix Tree / FST)나 다른 임베디드 KV 엔진으로 바꾸더라도 데몬과 웹 탐색기 코드는 그대로 동작하게 만든다.

---

## 2. 로컬 상태 및 탐색 인덱스 (`StateIndex`)

### 고정 입출력 데이터 타입
```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryRecord {
    pub parent_dir: String,              // 루트 직속은 ""
    pub name: String,                    // 파일 또는 직속 하위 폴더 이름
    pub is_dir: bool,
    pub base_hash: Option<TaggedHash>,   // 마지막 원격 합의 해시
    pub local_hash: Option<TaggedHash>,  // 현재 로컬 해시
    pub size: u64,
    pub mtime_ns: i64,
    pub status: SyncStatus,              // Synced | Dirty | Conflict | Blocked
}

pub enum IndexMutation {
    Upsert(EntryRecord),
    Remove { parent_dir: String, name: String },
}

pub struct SearchQuery {
    pub keyword: String,                 // 대소문자 무시 파일명 부분/접두어 검색어
    pub limit: usize,
}

/// 볼트가 가리키는 원격 저장소 (M2). 생성할 때 정규화한다.
pub struct RemoteIdentity {
    pub endpoint: String,                // 스킴·호스트 소문자, 끝의 '/' 없음
    pub bucket: String,
}

/// 볼트 등록 정보 (`vaults` 행)
pub struct VaultRecord {
    pub vault_id: String,
    pub local_path: String,              // 호출자가 정규화(canonicalize)한 절대 경로
    pub remote: RemoteIdentity,          // M2 추가
    pub last_etag: Option<String>,
    pub filter_preset: bool,
    pub state: VaultState,
}
```

### 트레이트 명세
```rust
pub trait StateIndex: Send + Sync {
    /// [Random Search - 경로 직격 조회] 특정 상대 경로 1건의 상태를 즉시 반환
    fn get_entry(
        &self,
        vault_id: &str,
        parent_dir: &str,
        name: &str,
    ) -> Result<Option<EntryRecord>, IndexError>;

    /// [Directory Listing] 특정 폴더의 '직속 자식' 폴더·파일만 정렬(폴더 우선, 이름순)하여 반환
    fn list_dir(
        &self,
        vault_id: &str,
        parent_dir: &str,
    ) -> Result<Vec<EntryRecord>, IndexError>;

    /// [Random Search - 이름 검색] 볼트 전체에서 이름 조건에 맞는 항목을 최대 limit개 반환
    fn search_by_name(
        &self,
        vault_id: &str,
        query: &SearchQuery,
    ) -> Result<Vec<EntryRecord>, IndexError>;

    /// [해시 역조회] 동일 해시 블롭이 로컬 볼트 어딘가에 이미 존재하는지 확인
    fn contains_hash(&self, hash: &TaggedHash) -> Result<bool, IndexError>;

    /// [원자적 갱신] 한 번의 동기화 묶음 결과와 새 원격 ETag를 단일 트랜잭션으로 커밋
    fn apply_batch(
        &self,
        vault_id: &str,
        mutations: &[IndexMutation],
        new_remote_etag: Option<&str>,
    ) -> Result<(), IndexError>;

    /// [볼트 등록] (M2) 새 볼트를 등록한다
    fn register_vault(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
    ) -> Result<(), IndexError>;

    /// [볼트 조회] (M2) 미등록이면 Ok(None)
    fn get_vault(&self, vault_id: &str) -> Result<Option<VaultRecord>, IndexError>;

    /// [볼트 목록] (M2) vault_id 오름차순
    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError>;

    /// [Base 전체] (M2) 볼트의 모든 항목을 (parent_dir, name) BINARY 오름차순으로 반환
    fn list_entries(&self, vault_id: &str) -> Result<Vec<EntryRecord>, IndexError>;
}
```

### 성능 및 동작 계약
1. **직속 리스팅 격리:** `list_dir`은 하위 손자 디렉터리를 순회해서는 안 되며, 결과 건수(`k`)에 비례하는 시간(`O(log N + k)` 이하) 안에 응답해야 한다.
2. **원자성:** `apply_batch` 실행 중 오류가 발생하면 일부 행만 반영되지 않고 전체 변경이 롤백되어야 한다.
3. **행은 Base만 (M2):** 인덱스의 `entries` 행은 마지막으로 원격과 합의한 항목(Base)만 담는다. 아직 원격에 올리지 않은 로컬 새 파일에는 행이 없다. 행의 `local_hash`·`size`·`mtime_ns`는 다음 스캔에서 해시를 재사용하기 위한 기록이다.
4. **볼트 등록 (M2):** 아래 순서로 검사한다.
   * `local_path`가 비었거나, 루트에서 시작하지 않거나(`/`·`\`로도, `C:\`·`C:/` 같은 드라이브 문자로도 시작하지 않음), 구성 요소가 하나도 없거나(`/`·`\\`·`\\?\UNC\`처럼 루트 표기뿐이면 모든 경로와 겹친다고 판정된다), `.`·`..` 구성 요소가 있으면 `IndexError::InvalidVaultPath`. 이 판정은 OS와 무관하다. 정규화(canonicalize)와 OS별 절대 경로 판정은 호출자가 하고, 인덱스는 포함 관계 비교가 무의미해지는 값만 막는다.
   * 같은 `vault_id`가 이미 있으면 `IndexError::VaultAlreadyExists`.
   * `local_path`가 기존 볼트의 경로와 같거나 서로 포함 관계면 `IndexError::OverlappingVaultPath`. 포함 관계는 문자열 접두어가 아니라 경로 구성 요소 단위로 비교한다(`/data/vault`와 `/data/vault2`는 포함 관계가 아니다). 구분자는 모든 OS에서 `/`와 `\`이고 빈 구성 요소는 무시한다. 비교 전에 Windows 확장 경로 접두어를 벗긴다: `\\?\` 다음이 드라이브 문자면(`\\?\C:\…`) 접두어를 떼고, `\\?\UNC\server\…`는 `\\server\…`로 본다. 그 밖의 `\\?\…`는 그대로 둔다. Windows에서는 구성 요소를 유니코드 소문자로 바꿔 대소문자를 무시하고, 다른 OS에서는 구분한다. 저장하는 값은 받은 그대로다.
   * `vault_id`의 문자 집합 검사(오브젝트 키에 들어가므로 `[a-z0-9_-]`)와 상태 폴더가 볼트 안에 있는지 검사는 호출자(CLI)가 한다.
5. **미등록 볼트:** `list_entries`·`apply_batch`는 `IndexError::VaultNotFound`. `get_vault`는 `Ok(None)`.
6. **SQLite 파일 DB (M2):** `entries`·`inbox_issues`의 `vault_id`는 `vaults`를 참조하는 외래 키(`ON DELETE CASCADE`)이고 연결마다 `PRAGMA foreign_keys = ON`. 스키마 버전은 `PRAGMA user_version`으로 관리한다: 0(새 DB)이면 스키마를 만들고 1로 설정, 1이면 그대로, 1보다 크면 "더 새 버전이 만든 DB"로 열기를 거부(`IndexError::Backend`). 연결을 열 때 `busy_timeout`(5초)을 명시적으로 건다.

---

## 3. 스트리밍 해시 엔진 (`ContentHasher`)

파일 전체를 메모리에 적재하지 않고 스트림을 흘려보내며 해시와 크기를 계산한다.

```rust
pub struct HashOutput {
    pub hash: TaggedHash, // algo 태그 + 원시 해시 바이트
    pub total_bytes: u64,
}

#[async_trait]
pub trait ContentHasher: Send + Sync {
    /// 사용하는 해시 알고리즘의 고유 태그 ID 반환 (예: 1 = BLAKE3)
    fn algo_id(&self) -> u8;

    /// 비동기 읽기 스트림 입력 -> (태그 포함 해시, 읽은 총 바이트 수) 출력
    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> std::io::Result<HashOutput>;
}
```
* **메모리 상한 계약:** `hash_stream` 구현체는 입력 스트림 길이가 수십 GB이더라도 내부 고정 크기 버퍼(예: 256KB~1MB)만 사용하여 일정한 메모리를 유지해야 한다.

---

## 4. 경로 및 부산물 필터 (`PathFilter`)

파일시스템 스캔 및 감시 단계에서 동기화 대상 여부를 판정한다.

```rust
pub struct FilterContext<'a> {
    pub vault_id: &'a str,
    pub parent_dir: &'a str,
    pub name: &'a str,
    pub is_dir: bool,
    /// 디렉터리인 경우 내부에서 발견된 표식 파일명 목록 (예: ["pyvenv.cfg"], ["CACHEDIR.TAG"])
    pub marker_files: &'a [&'a str],
}

pub enum FilterDecision {
    Allow,
    Ignore(IgnoreReason), // TempOrLockFile | OsMetadata | DevArtifactMarker | UserExcluded
}

pub trait PathFilter: Send + Sync {
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision;
}
```

---

## 5. 동기화 라운드 (`SyncEngine::sync_once`, M2)

볼트 하나를 한 번 동기화한다. M2의 `meari sync`와 M3 데몬이 같은 라운드를 쓴다. 타입은 `meari-engine`에 두고, 아래 모양을 M2-d 계약 테스트로 고정한다(세부 이름은 그때 확정).

### 입출력 모양
```rust
pub struct SyncOptions {
    pub device_name: String,              // 충돌 사본 이름과 장부 writer_device. Windows 규칙까지 검증된 값
    pub remote: RemoteIdentity,           // 이번 실행의 설정(정규화됨). 등록 값과 다르면 오류
    pub safety_limits: SafetyThresholds,
    pub accept_token: Option<String>,     // 사용자가 승인한 토큰
}

pub enum SyncOutcome {
    Completed,
    /// 원격·로컬·인덱스 무변경. 사유를 모두 모아 한 번에 보고한다
    NeedsApproval { reasons: Vec<ApprovalReason>, token: String },
}

pub enum ApprovalReason {
    Hold { reason: HoldReason, affected_count: usize, affected_bytes: u64, summary_path: String },
    EmptyLocal { base_count: usize },     // Base가 있는데 로컬 루트가 비었다
    EmptyRemote { base_count: usize },    // Base가 있는데 원격 장부가 비었다(또는 없다)
}

pub struct SyncReport {
    pub outcome: SyncOutcome,
    pub uploaded: usize, pub downloaded: usize, pub local_deleted: usize,
    pub remote_trashed: usize, pub conflicts: usize, pub base_updated: usize,
    pub skipped: Vec<SkippedEntry>,       // 조용히 동기화되지 않는 파일을 남기지 않는다
    pub unrepresentable: Vec<String>,     // 키로 나타낼 수 없는(UTF-8이 아닌) 로컬 이름, 손실 변환한 상대 경로
    pub final_etag: Option<ETag>,
}

pub struct SkippedEntry { pub key: EntryKey, pub reason: SkipReason }

pub enum SkipReason {
    Undecidable,                          // R4·R11·R12로 판정을 보류함
    Unreadable,                           // 권한·잠금으로 읽지 못한 폴더
    Symlink,                              // 따라가지 않는 심볼릭 링크·정션
    ChangedBeforeApply,                   // 직전 재확인에서 판정 당시와 달라짐
    InvalidName(NameProblem),             // 이 OS에서 쓸 수 없는 원격 이름 (meari_core::names)
    CaseCollision,                        // 같은 폴더에서 대소문자만 다른 원격 이름 (Windows)
    FileTooLarge { size: u64, limit: u64 },
    Io(String),                           // 그 키 하나의 I/O 실패(블롭 없음, 해시 불일치 등)
}

pub enum EngineError {
    // 하위 오류: Storage, Codec, Index, Io
    VaultNotFound(String),
    RootMissing(String),                  // 볼트 루트가 없거나 폴더가 아님
    RemoteMismatch { registered: RemoteIdentity, configured: RemoteIdentity },
    CommitContention { attempts: u32 },   // 412 재판정 3회 초과
    FileChangedDuringUpload { path: String },
    InvalidDeviceName { name: String, problem: NameProblem },   // Windows 규칙까지 검사
}

impl SyncEngine {
    pub async fn sync_once(&self, vault_id: &str, options: &SyncOptions)
        -> Result<SyncReport, EngineError>;
}
```

### 라운드 순서와 불변식
1. **준비:** 기기 이름 검사(`check_name(device_name, NameRules::Windows)`, 실패하면 `InvalidDeviceName`) → 볼트 조회(없으면 `VaultNotFound`) → 원격 식별자 비교(다르면 `RemoteMismatch`, 아무것도 하지 않음) → 로컬 루트 확인(`RootMissing`).
2. **세 쪽 수집:** 스캔(Local) → `list_entries`(Base) → 장부 `GET`(Remote, `MAX_MANIFEST_BYTES`로 읽기를 자름). 장부 `NotFound`는 그 볼트의 `last_etag`가 없고 Base도 비었을 때만 빈 장부로 본다. 그 밖의 `NotFound`는 `EmptyRemote` 승인 사유다.
3. **제외 집합:** 표식 파일(`pyvenv.cfg` 등)은 세 쪽의 합집합으로 판단하고, 제외된 폴더의 하위와 내장 필터에 걸린 키, 이 OS에서 쓸 수 없는 원격 이름, Windows 대소문자 충돌 키, 읽을 수 없는 폴더의 하위를 **세 쪽 모두에서** 뺀 뒤 판정한다. 한쪽에서만 빼면 삭제로 판정되기 때문이다.
4. **판정과 승인:** `SyncPlanner`로 판정한다. Base가 있는데 Local이나 Remote가 0개면 빈 쪽 사유, `Hold`면 Hold 사유. 사유가 하나라도 있으면 토큰(사유 태그들 + 정렬된 영향 `EntryKey` 목록의 BLAKE3 앞 12 hex)을 계산하고, `accept_token`이 그 토큰과 같지 않으면 `NeedsApproval`로 끝낸다(무변경). 같으면 이번 실행에 한해 모든 사유를 통과한다.
5. **블롭 선행 업로드:** 업로드·충돌 사본의 블롭을 먼저 올린다. 원격에 이미 있으면(`head`) 건너뛴다. 업로드는 파일 리더를 감싸 해시와 바이트 수를 세고, `content_len`에 닿았을 때 해시가 계획과 다르거나 바이트가 더 있으면 읽기 오류를 내어 저장소가 객체를 확정하지 못하게 한다(storage §2 확정 조건). 이 경우 라운드는 `FileChangedDuringUpload`로 중단한다. 그 밖의 업로드 실패도 라운드를 중단한다. 커밋 전 중단은 로컬·인덱스를 바꾸지 않는다.
6. **장부 커밋과 복구:** 새 장부의 `updated_at_ms = now_ms.max(읽은 장부의 updated_at_ms.saturating_add(1))`, `writer_device = device_name`. `If-Match`에는 이번 라운드에서 읽은 ETag를 쓴다(처음이면 `IfNotExists`). 커밋이 실패하면(412든 전송 오류든) 장부를 다시 읽는다.
   * 다시 읽은 장부가 이번 라운드에서 시도한 장부 중 하나와 같으면 그 시도가 커밋된 것으로 보고 그 계획으로 7을 진행한다.
   * 다르면 2부터 다시 판정한다. 커밋 시도는 라운드당 최대 3회, 넘으면 `CommitContention`.
   * 다시 읽은 장부의 ETag가 커밋 조건으로 쓴 ETag와 같고(원격이 움직이지 않음) 실패가 `PreconditionFailed`가 아니면 경합이 아니다. 다시 시도하지 않고 원래 오류로 끝낸다(조건부 쓰기는 자동 재시도하지 않는다, engineering-rules §5.2).
   * `Unauthorized`면 바로 끝낸다. 다시 읽기도 실패하면 로컬·인덱스를 바꾸지 않고 오류로 끝낸다.
7. **로컬 반영 (전역 단계 순서):** 로컬 삭제(폴더는 하위부터, 빈 폴더만) → 충돌 사본 이름 바꾸기 → 폴더 만들기 → 다운로드. 폴더 만들기에는 계획의 폴더뿐 아니라, 다운로드·충돌 대상의 조상 중 로컬에 없고 원격에 있는 폴더(R6으로 op 없이 남은 폴더)도 부모부터 포함한다. 이렇게 만든 폴더는 판정 보류로 보고하지 않고 인덱스에 폴더로 기록한다. 지우기·덮어쓰기·이름 바꾸기 직전에 판정 당시 상태와 같은지 다시 확인한다. 다운로드는 임시 파일 → `sync_all` → 해시 확인 → 수정 시각을 원격 `mtime_ns`로 설정 → 그 뒤 `metadata()`로 크기·시각 기록 → 새 경로는 대상이 없을 때만, 덮어쓰기는 재확인 통과 뒤에만 교체.
   * **건너뛰기 전파:** 한 키를 건너뛰면 같은 키의 뒤 단계와 그 하위의 생성류도 건너뛴다(충돌의 이름 바꾸기가 안 되면 원격본 다운로드도 안 함, R11 타입 변경에서 삭제가 안 되면 생성도 안 함).
   * **오류 범위:** 키 하나의 I/O 실패와 재확인 실패는 그 키만 `skipped`에 넣고 계속한다.
8. **인덱스 갱신:** 끝난 키만 `apply_batch`로 반영한다. 업로드·`base_only_updates`는 스캔 때(해시와 같은 시점)의 크기·시각, 다운로드는 7에서 기록한 값. 지운 키·`base_removals`는 `Remove`. 건너뛴 키와 판정 보류 키는 건드리지 않는다. 단 재확인에서 `ChangedBeforeApply`가 나온 키에 Base 행이 있으면, 그 행의 `local_hash`만 비워(`None`) 다음 스캔이 크기·시각이 같아도 파일을 다시 읽게 한다(해시 캐시 무효화). 내용은 같고 시각만 바뀐 파일은 `base_hash`를 그대로 두고 크기·시각·`local_hash`만 갱신한다. 해시 없는 파일은 넣지 않는다. 이번 라운드에 반영하지 못한 원격 변경이 있을 수 있는 사유(`ChangedBeforeApply`, `Io`, `Undecidable`)로 건너뛴 키가 하나라도 있으면 새 ETag 인자를 `None`으로 둬 `last_etag`를 올리지 않는다. 매 라운드 그대로 반복되는 제외 사유(`Symlink`, `Unreadable`, `InvalidName`, `CaseCollision`, `FileTooLarge`)는 막지 않는다(막으면 `last_etag`가 영영 오르지 않는다).
9. **보고:** `skipped`에는 7의 건너뛴 키와, op가 없는데 Local·Base·Remote가 같지 않은 키(`Undecidable`), 3에서 이름 문제로 뺀 키를 담는다. `NeedsApproval` 보고에도 제외 집합의 보고와 `FileTooLarge`를 담는다. 스캔이 키로 나타낼 수 없어 건너뛴 이름은 `unrepresentable`에 담는다.
