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
}
```

### 성능 및 동작 계약
1. **직속 리스팅 격리:** `list_dir`은 하위 손자 디렉터리를 순회해서는 안 되며, 결과 건수(`k`)에 비례하는 시간(`O(log N + k)` 이하) 안에 응답해야 한다.
2. **원자성:** `apply_batch` 실행 중 오류가 발생하면 일부 행만 반영되지 않고 전체 변경이 롤백되어야 한다.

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
