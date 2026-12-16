# 동기화 데몬 내부 인터페이스 (daemon/interface.md)

> **연관 문서:** 데몬의 전체 수명 주기와 필터·안전 브레이크 개념은 [개요 문서 (overview.md)](./overview.md)를, 기본 SQLite 테이블 설계는 [데이터 규격 (../../data-spec.md)](../../data-spec.md)을 참고한다.

## 1. 설계 목적
데몬 내부에서 성능과 정책에 직접 영향을 주는 세 가지 핵심 알고리즘(**로컬 검색·리스팅 인덱스**, **파일 해시 계산기**, **경로 필터**)의 입출력 양식을 고정한다.

특히 **단건 조회(Random Search)**와 **폴더별 목록 조회(Listing)** 인터페이스를 명확히 분리·고정하여, 기본 SQLite B-Tree 구현체를 나중에 인메모리 트리(Radix Tree / FST)나 다른 임베디드 KV 엔진으로 바꾸더라도 데몬과 웹 탐색기 코드는 그대로 동작하게 만든다.

그 뒤 동기화 라운드(§5, M2), 데몬 런타임(§6, M3)과 HTTP 계층 조립(§6, M4), 휴지통 복원(§7, M4)의 계약이 더해졌다.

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
    pub state: VaultState,               // Synced | Hold (Syncing은 v2부터 기록하지 않는다)
    pub last_synced_at_ms: Option<i64>,  // M3: 마지막으로 끝까지 돈 라운드의 시각
    pub last_error: Option<String>,      // M3: 마지막 라운드의 오류 (라운드 결과만 쓴다)
    pub watch_error: Option<String>,     // M3: 파일 감시를 걸지 못한 이유 (감시 상태만 쓴다)
}

/// 끝난 라운드 하나의 기록 (M3). `record_round`가 한 트랜잭션으로 반영한다
pub enum RoundRecord {
    /// 라운드가 끝까지 돌았다(`SyncOutcome::Completed`)
    Completed { at_ms: i64, conflict_copies: Vec<ConflictCopyRecord>,
                trash: Option<TrashCheck>,     // M5: None이면 휴지통을 재지 않았다(CLI sync). 휴지통 상태를 바꾸지 않는다
                blocked: Option<Vec<BlockedPath>> },  // M5: 사용자가 고쳐야 풀리는 경로 전부. None이면 재지 않았다(막힘 상태를 바꾸지 않는다)
    /// 승인이 필요해 무변경으로 멈췄다(`SyncOutcome::NeedsApproval`)
    NeedsApproval {
        at_ms: i64,
        token: String,
        target_path: String,
        detail: String,
        /// M7: 단일 사유 Hold(MassCreate·MassUploadBytes)이고 target_path가 유효한 제외 규칙일 때만 참
        excludable: bool,
    },
    /// 오류로 끝났다
    Failed { message: String },
}

pub struct ConflictCopyRecord {
    pub copy_path: String,               // 이 기기가 만든 충돌 사본의 볼트 상대 경로
    pub detail: String,
}

/// 사용자가 고쳐야 풀리는 막힘 (M5). `blocked_paths.reason`에 저장한다
pub enum BlockedReason { InvalidName = 1, CaseCollision = 2, FileTooLarge = 3 }

/// 라운드가 동기화하지 못한 경로와 이슈 설명 (M5, §6 `round_record`가 만든다)
pub struct BlockedPath {
    pub path: String,                    // 볼트 기준 상대 경로 ('/' 구분)
    pub reason: BlockedReason,
    pub detail: String,                  // Blocked 이슈의 detail_msg
}

/// 라운드가 잰 휴지통이 데몬의 한도를 넘는지와 이슈 설명 (M5, 데몬이 만든다. §6 `round_record`)
pub struct TrashCheck {
    pub over_limit: bool,
    pub detail: String,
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

    /// [필터 세대 검증 원자적 갱신] (M7 후속 감사, 스키마 v5) 단일 `IMMEDIATE` 트랜잭션 안에서
    /// 현재 볼트의 `filter_gen`이 `expected_filter_gen`과 다른지 검사하고, 다르면 진행 중 라운드의
    /// 낡은 해시가 무효화를 덮어쓰지 않도록 모든 `Upsert`의 `local_hash`를 `None`으로 비운 뒤 반영한다.
    /// 기본 구현은 `apply_batch`에 위임한다.
    fn apply_batch_for_filter_gen(
        &self,
        vault_id: &str,
        mutations: &[IndexMutation],
        new_remote_etag: Option<&str>,
        _expected_filter_gen: i64,
    ) -> Result<(), IndexError> {
        self.apply_batch(vault_id, mutations, new_remote_etag)
    }

    /// [볼트 등록] (M2) 기본 필터를 켠 채(`filter_preset = true`) 새 볼트를 등록한다.
    /// 기본 구현이 `register_vault_with_filter(..., true)`에 위임한다.
    fn register_vault(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
    ) -> Result<(), IndexError> {
        self.register_vault_with_filter(vault_id, local_path, remote, true)
    }

    /// [볼트 등록·기본 필터 지정] (M7) `filter_preset`을 한 트랜잭션에 함께 넣어 새 볼트를 등록한다.
    fn register_vault_with_filter(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
        filter_preset: bool,
    ) -> Result<(), IndexError>;

    /// [볼트 조회] (M2) 미등록이면 Ok(None)
    fn get_vault(&self, vault_id: &str) -> Result<Option<VaultRecord>, IndexError>;

    /// [볼트·제외 규칙 단일 조회] (M7) `filter_preset`과 사용자 제외 규칙 목록을 함께 읽는다.
    /// 기본 구현은 `get_vault` + `list_exclusions`이며, `SqliteStateIndex`는 단일 `DEFERRED`
    /// 읽기 트랜잭션으로 오버라이드해 2조회 경합을 제거한다. 미등록이면 Ok(None).
    fn vault_filter(
        &self,
        vault_id: &str,
    ) -> Result<Option<(VaultRecord, Vec<String>)>, IndexError> {
        let Some(vault) = self.get_vault(vault_id)? else {
            return Ok(None);
        };
        let rules = self.list_exclusions(vault_id)?;
        Ok(Some((vault, rules)))
    }

    /// [볼트 목록] (M2) vault_id 오름차순
    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError>;

    /// [볼트 해제] (M6) 볼트 행을 한 쓰기 트랜잭션에서 지운다. 딸린 항목·이슈·막힌 경로·제외 규칙은
    /// 외래 키로 함께 지워진다. 미등록이면 VaultNotFound. 순서는 §6 "볼트 해제"
    fn remove_vault(&self, vault_id: &str) -> Result<(), IndexError>;

    /// [제외 규칙 목록] (M7) 볼트의 사용자 제외 규칙을 사전순(`COLLATE BINARY`)으로 반환. 미등록이면 VaultNotFound
    fn list_exclusions(&self, vault_id: &str) -> Result<Vec<String>, IndexError>;

    /// [제외 규칙 추가] (M7) 진입부에서 `ExclusionRule::parse`로 검증·정규화한 뒤 추가한다
    /// (잘못된 규칙이면 InvalidExclusionRule, 이미 있으면 500개 상한에서도 멱등 성공).
    /// 상한 초과 시 ExclusionLimitExceeded, 미등록이면 VaultNotFound
    fn add_exclusion(&self, vault_id: &str, pattern: &str) -> Result<(), IndexError>;

    /// [제외 규칙 제거] (M7) 진입부에서 `ExclusionRule::parse`로 검증·정규화한 뒤 지우고
    /// (없어도 멱등 성공), 지워진 규칙에 매칭되는 Base 행의 `entries.local_hash`를 비워 다음 스캔에서
    /// 내용을 다시 해싱하게 한다. 미등록이면 VaultNotFound
    fn remove_exclusion(&self, vault_id: &str, pattern: &str) -> Result<(), IndexError>;

    /// [기본 내장 필터 설정] (M7) `vaults.filter_preset`을 바꾸고, 해제(`false`) 시 기존 기본 필터로
    /// 제외돼 있던 Base 항목이 안전하게 재합류하도록 해당 볼트 `entries.local_hash`를 비운다.
    /// 미등록이면 VaultNotFound
    fn set_filter_preset(&self, vault_id: &str, enabled: bool) -> Result<(), IndexError>;

    /// [Base 전체] (M2) 볼트의 모든 항목을 (parent_dir, name) BINARY 오름차순으로 반환
    fn list_entries(&self, vault_id: &str) -> Result<Vec<EntryRecord>, IndexError>;

    /// [라운드 기록] (M3) 끝난 라운드의 볼트 상태와 이슈를 한 트랜잭션으로 반영 (아래 7번)
    fn record_round(&self, vault_id: &str, record: &RoundRecord) -> Result<(), IndexError>;

    /// [감시 상태] (M3) 감시 실패 이유를 기록한다. None이면 지운다
    fn set_watch_error(&self, vault_id: &str, error: Option<&str>) -> Result<(), IndexError>;
}
```

### 이슈 보관함 (`IssueInbox`, M3)
사람이 보고 결재·확인하는 이슈를 다룬다. 같은 `state.db`를 쓰므로 기본 구현은 `SqliteStateIndex`가 함께 구현한다. 데몬·CLI(M3)와 HTTP API(M4)가 같은 메서드를 부른다.

```rust
/// 이슈가 닫힌 방식. `inbox_issues.resolved`에 저장한다(0은 열림)
pub enum IssueResolution {
    Completed = 1,                       // 바라던 라운드가 끝까지 돌았다(보류 해제, 결재 실행)
    Acknowledged = 2,                    // 사람이 확인했다(충돌 사본)
    Superseded = 3,                      // 새 판정이 대체했다. 결재할 수 없다
}

pub struct InboxIssue {
    pub issue_id: i64,
    pub vault_id: String,
    pub kind: IssueKind,                 // Conflict | Blocked | MassChangeHold | TrashThreshold
    pub target_path: String,
    pub detail_msg: String,
    pub created_at_ms: i64,
    pub approval_token: Option<String>,  // MassChangeHold만
    pub approval_requested: bool,
    pub excludable: bool,                // M7: MassChangeHold에서 exclude_path 허용 여부
    pub resolution: Option<IssueResolution>,  // None이면 열림
}

/// 상태 API용 이슈 수 (M5). 한 문장으로 읽어 두 값이 같은 순간을 가리킨다
pub struct IssueCounts {
    pub unresolved: usize,               // 열린 이슈 수
    pub latest_issue_id: Option<i64>,    // 지금까지 발급된 가장 큰 이슈 번호. 내려가지 않는다(M6). 이슈가 한 번도 없었으면 None
}

pub trait IssueInbox: Send + Sync {
    /// 이슈 목록, 최근 것부터. include_resolved가 거짓이면 열린 것만
    fn list_issues(&self, include_resolved: bool) -> Result<Vec<InboxIssue>, IndexError>;

    /// 이슈 하나. 없으면 Ok(None)
    fn get_issue(&self, issue_id: i64) -> Result<Option<InboxIssue>, IndexError>;

    /// 열린 보류 이슈(approve_sync)나 열린 휴지통 한도 이슈(approve_gc, M5)에 결재를 요청한다
    /// (이미 요청돼 있으면 그대로 성공)
    fn request_approval(&self, issue_id: i64) -> Result<InboxIssue, IndexError>;

    /// 결재가 요청된 열린 보류 이슈들, 오래된 것부터 (볼트 루프의 우편함)
    fn pending_approvals(&self) -> Result<Vec<InboxIssue>, IndexError>;

    /// M5: 결재가 요청된 열린 휴지통 한도 이슈들, 오래된 것부터 (GC 루프의 우편함)
    fn pending_gc_approvals(&self) -> Result<Vec<InboxIssue>, IndexError>;

    /// M5: 휴지통을 비운 뒤 부른다. 열려 있으면 Completed로 닫는다(결재 요청도 지움).
    /// 휴지통 상태(`trash_state`)는 건드리지 않는다
    fn complete_gc_approval(&self, issue_id: i64) -> Result<(), IndexError>;

    /// M5: 열린 이슈 수와 가장 큰 이슈 번호 (상태 API)
    fn issue_counts(&self) -> Result<IssueCounts, IndexError>;

    /// 두 종류의 결재 요청을 모두 지우고 지운 개수를 돌려준다 (데몬 시작)
    fn clear_approval_requests(&self) -> Result<usize, IndexError>;

    /// 보류가 아닌 열린 이슈를 확인 처리한다
    fn acknowledge(&self, issue_id: i64) -> Result<InboxIssue, IndexError>;

    /// M7: 열린 보류 이슈의 `target_path`를 볼트 제외 규칙에 원자적으로 추가한다(`IMMEDIATE` 트랜잭션).
    /// 검사 순서: 없음(IssueNotFound) → 닫힘(IssueClosed) → 보류가 아니거나 excludable == false이거나
    /// 이미 approval_requested == true면(IssueActionNotAllowed) → `ExclusionRule::from_exact_path(&issue.target_path)`
    /// 파생 후 삽입(500개 상한 초과는 ExclusionLimitExceeded, 이미 있는 규칙이면 멱등 성공).
    /// 이슈 자체는 닫지 않는다(다음 라운드 재판정이 닫는다). 제외가 먼저 성공한 뒤 `approve_sync`가
    /// 뒤따르더라도 이미 저장된 규칙으로 다음 라운드 계획이 달라지므로 옛 토큰 승인은 실행되지 않는다.
    fn exclude_hold_issue(&self, issue_id: i64) -> Result<InboxIssue, IndexError>;
}
```

새 오류(M3, M7에서 `InvalidExclusionRule`·`ExclusionLimitExceeded` 추가):
- `IndexError::IssueNotFound(i64)`
- `IndexError::IssueClosed { issue_id, resolution, replaced_by: Option<i64> }`: `replaced_by`는 대체된 보류 이슈일 때 그 볼트에서 지금 열려 있는 보류 이슈의 id다.
- `IndexError::IssueActionNotAllowed { issue_id, kind }`: 보류도 휴지통 한도도 아닌 이슈를 결재하거나, 보류 이슈를 확인 처리하거나, 휴지통 한도가 아닌 이슈로 `complete_gc_approval`을 부르거나, 제외 불가·이미 승인 요청된 보류 이슈에 `exclude_hold_issue`를 부를 때.
- `IndexError::InvalidExclusionRule(ExclusionRuleError)` (M7): 제외 규칙이 문법·정규화 검증에 어긋날 때.
- `IndexError::ExclusionLimitExceeded { vault_id: String, limit: usize }` (M7): 볼트의 사용자 제외 규칙이 상한(500개)을 넘을 때.

이슈 번호 (M6, 결정 근거는 plans/M6.md Y3 "이슈 번호"):
- 이슈 번호는 다시 쓰지 않고, `issue_counts`의 `latest_issue_id`는 내려가지 않는다. 볼트 해제가 그 볼트의 이슈를 지워도 그대로다. SQLite 구현은 `inbox_issues`의 `sqlite_sequence` 값과 `MAX(issue_id)` 중 큰 것을 읽는다.
- 이미 열린 같은 이슈가 있어 새로 열지 않을 때는 번호를 쓰지 않는다. SQLite는 `ON CONFLICT ... DO NOTHING`으로 무시된 삽입에도 `AUTOINCREMENT` 값을 올린다(M6 계획 때 재현). 그래서 같은 쓰기 트랜잭션에서 열린 같은 이슈가 있는지 먼저 읽고, 없을 때만 넣는다. 트레이가 다시 감지된 열린 이슈를 새 이슈로 세지 않게 하려는 것이다.
- M6 이전 DB의 `sqlite_sequence` 값은 이미 부풀어 있을 수 있다. 새 실행 파일로 바꾸면 `latest_issue_id`가 한 번 뛴다. 그동안 계속 떠 있던 트레이는 거짓 알림을 한 번 낼 수 있다.

### 성능 및 동작 계약
1. **직속 리스팅 격리:** `list_dir`은 하위 손자 디렉터리를 순회해서는 안 되며, 결과 건수(`k`)에 비례하는 시간(`O(log N + k)` 이하) 안에 응답해야 한다.
2. **원자성:** `apply_batch` 실행 중 오류가 발생하면 일부 행만 반영되지 않고 전체 변경이 롤백되어야 한다.
3. **행은 Base만 (M2):** 인덱스의 `entries` 행은 마지막으로 원격과 합의한 항목(Base)만 담는다. 아직 원격에 올리지 않은 로컬 새 파일에는 행이 없다. 행의 `local_hash`·`size`·`mtime_ns`는 다음 스캔에서 해시를 재사용하기 위한 기록이다.
4. **볼트 등록 (M2):** 아래 순서로 검사한다.
   * `local_path`가 비었거나, 루트에서 시작하지 않거나(`/`·`\`로도, `C:\`·`C:/` 같은 드라이브 문자로도 시작하지 않음), 구성 요소가 하나도 없거나(`/`·`\\`·`\\?\UNC\`처럼 루트 표기뿐이면 모든 경로와 겹친다고 판정된다), `.`·`..` 구성 요소가 있으면 `IndexError::InvalidVaultPath`. 이 판정은 OS와 무관하다. 정규화(canonicalize)와 OS별 절대 경로 판정은 호출자가 하고, 인덱스는 포함 관계 비교가 무의미해지는 값만 막는다.
   * 같은 `vault_id`가 이미 있으면 `IndexError::VaultAlreadyExists`.
   * `local_path`가 기존 볼트의 경로와 같거나 서로 포함 관계면 `IndexError::OverlappingVaultPath`. 포함 관계는 문자열 접두어가 아니라 경로 구성 요소 단위로 비교한다(`/data/vault`와 `/data/vault2`는 포함 관계가 아니다). 구분자는 모든 OS에서 `/`와 `\`이고 빈 구성 요소는 무시한다. 비교 전에 Windows 확장 경로 접두어를 벗긴다: `\\?\` 다음이 드라이브 문자면(`\\?\C:\…`) 접두어를 떼고, `\\?\UNC\server\…`는 `\\server\…`로 본다. 그 밖의 `\\?\…`는 그대로 둔다. Windows에서는 구성 요소를 유니코드 소문자로 바꿔 대소문자를 무시하고, 다른 OS에서는 구분한다. 저장하는 값은 받은 그대로다.
   * `vault_id`의 문자 집합 검사(오브젝트 키에 들어가므로 `[a-z0-9_-]`)와 상태 폴더가 볼트 안에 있는지 검사는 호출자(CLI)가 한다.
5. **미등록 볼트:** `list_entries`·`apply_batch`·`remove_vault`(M6)는 `IndexError::VaultNotFound`. `get_vault`는 `Ok(None)`.
6. **SQLite 파일 DB (M2, M3에서 v2, M5에서 v3, M7에서 v4):** `entries`·`inbox_issues`·`blocked_paths`·`vault_exclusions`의 `vault_id`는 `vaults`를 참조하는 외래 키(`ON DELETE CASCADE`)이고 연결마다 `PRAGMA foreign_keys = ON`. 연결을 열 때 `busy_timeout`(5초)을 명시적으로 건다.
   * **스키마 버전**은 `PRAGMA user_version`으로 관리한다([data-spec.md](../../data-spec.md) §3).
     * 0(새 DB)이면 v4 스키마를 만들고 4로 설정한다.
     * 1이면 v1 백업 → v2 → v2 백업 → v3 → v3 백업 → v4로 이어 옮긴다.
     * 2면 v2 백업 → v3 → v3 백업 → v4로 이어 옮긴다.
     * 3이면 v3 백업 뒤 v4로 옮긴다.
     * 4이면 그대로 연다.
     * 4보다 크면 "더 새 버전이 만든 DB"로 열기를 거부한다(`IndexError::Backend`).
     * 백업은 단계마다 `VACUUM INTO`로 만든다. 한 단계를 커밋하면 돌아가지 않고 다음 단계로 이어 간다.
   * **쓰기 트랜잭션은 모두 `IMMEDIATE`(M3):** WAL에서 읽기로 시작한 트랜잭션을 쓰기로 올릴 때 다른 프로세스가 먼저 썼으면, `busy_timeout`을 거치지 않고 바로 `SQLITE_BUSY`가 난다. 데몬과 CLI가 같은 DB에 쓰기 때문이다.
7. **라운드 기록 (`record_round`, M3):** 한 트랜잭션 안에서 아래를 반영한다. 미등록 볼트면 `VaultNotFound`.
   * `Completed`:
     * 상태를 `Synced`로, `last_synced_at_ms`를 `at_ms`로 두고 `last_error`를 지운다.
     * 그 볼트의 열린 보류 이슈가 있으면 `Completed`로 닫고 결재 요청을 지운다. CLI `sync --accept`로 풀었거나 원인이 사라진 경우도 이 경로다.
     * 충돌 사본마다 `Conflict` 이슈를 연다. 같은 경로의 열린 충돌 이슈가 이미 있으면 새로 열지 않는다.
     * **휴지통 (M5):** `trash`가 `Some(check)`이면 볼트의 휴지통 상태(`vaults.trash_state`, 0: 알리지 않음, 1: 한도를 넘어 이슈를 열었음)를 아래 표대로 바꾼다. `None`이면 그대로다.

       | `over_limit` | `trash_state` | 하는 일 |
       |---|---|---|
       | 참 | 0 | `TrashThreshold` 이슈를 연다(`target_path = ""`, `detail_msg = check.detail`, `created_at_ms = at_ms`). `trash_state = 1` |
       | 참 | 1 | 아무것도 하지 않는다. 열린 이슈는 그대로이고, 확인한 이슈는 다시 열지 않는다 |
       | 거짓 | 1 | 그 볼트의 열린 `TrashThreshold` 이슈가 있으면 `Completed`로 닫는다(결재 요청도 지움). `trash_state = 0` |
       | 거짓 | 0 | 아무것도 하지 않는다 |
       * 이슈를 열 때 같은 (볼트, 종류, 대상)의 열린 이슈가 이미 있으면 새로 열지 않고 실패하지도 않는다(충돌 사본과 같다). 기록이 실패하면 볼트 루프가 볼트 잠금을 쥔 채 다시 쓰기 때문이다(§6 "밀린 기록").
     * **막힌 경로 (M5):** `blocked`가 `Some(list)`이면 그 볼트의 `blocked_paths` 행을 `list`로 갈아 끼운다(경로로 맞춤, `list` 안의 같은 경로는 처음 것만). `None`이면 그대로다.

       | 경로 | 하는 일 |
       |---|---|
       | 새로 막힘 | 행을 넣고 `Blocked` 이슈를 연다(`target_path = path`, `detail_msg = detail`, `created_at_ms = at_ms`). 같은 대상의 열린 이슈가 이미 있으면 새로 열지 않고 실패하지도 않는다 |
       | 같은 이유로 계속 막힘 | 아무것도 하지 않는다. 확인한 이슈는 다시 열지 않는다 |
       | 이유가 바뀜 | 행의 이유를 고치고, 그 경로의 열린 `Blocked` 이슈를 `Completed`로 닫고 새 이슈를 연다. 옛 이슈를 확인했어도 새 이유로 새 이슈를 연다 |
       | 더는 막히지 않음 | 행을 지우고 그 경로의 열린 `Blocked` 이슈를 `Completed`로 닫는다 |
       * `Superseded`는 보류 전용이라 쓰지 않는다(공용 규칙이 대체된 이슈에 그 볼트의 보류 번호를 붙인다).
       * 알 수 없는 `reason` 값이 든 행은 `IndexError::Backend`다.
   * `NeedsApproval`:
     * 상태를 `Hold`로 두고 `last_error`를 지운다(오류가 아니다).
     * 열린 보류 이슈가 없으면 연다(`approval_token` = 토큰, `excludable` = 기록값, `created_at_ms` = `at_ms`).
     * 열린 보류 이슈의 `approval_token`, `target_path`, `excludable`이 모두 같으면 그대로 둔다(결재 요청도 유지).
     * 하나라도 다르면(토큰 변경, 또는 v3에서 넘어온 기존 보류가 M7 재판정으로 `target_path`나 `excludable`이 달라진 경우) 옛 이슈를 `Superseded`로 닫고(결재 요청도 함께 사라진다) 새 이슈를 연다(이슈 불변성 유지).
   * `Failed`: `last_error`만 바꾼다. 상태와 이슈는 그대로다(결재 요청도 유지되어 다음 시도에서 다시 쓴다).
   * `NeedsApproval`과 `Failed`는 휴지통 상태와 막힌 경로를 바꾸지 않는다(M5).
   * `last_etag`와 `entries`는 건드리지 않는다(`apply_batch`의 몫).
8. **이슈 보관함 (`IssueInbox`, M3):**
   * **불변 행:** 이슈 행은 만든 뒤 내용(종류·대상·내용·토큰)을 바꾸지 않는다. 바뀌는 것은 해결 상태와 결재 요청뿐이다. 그래서 이슈 id로 결재하면 언제나 그 이슈를 본 사람이 본 토큰이 승인된다.
   * **불변식:** 볼트마다 열린 보류 이슈는 하나이고, 같은 (볼트, 종류, 대상)의 열린 이슈는 하나다(부분 유일 인덱스로 DB가 강제한다). 휴지통 한도 이슈는 대상이 `""`이므로 볼트마다 열린 것이 하나다.
   * **결재 요청 값(`requested_action`, M5):** 보류는 1(`approve_sync`), 휴지통 한도는 2(`approve_gc`)다. `InboxIssue.approval_requested`는 어느 값이든 참이다(동작은 종류가 정한다).
   * **`request_approval`:**
     * 열린 보류 이슈와 열린 휴지통 한도 이슈(M5)에만 된다. 닫힌 이슈는 `IssueClosed`이고, 대체된 경우 `replaced_by`에 지금 열린 보류 이슈 id를 담는다.
     * 그 밖의 종류는 `IssueActionNotAllowed`.
     * 데몬이 켜져 있는지는 호출자(CLI)가 확인한다. 데몬이 꺼져 있으면 부르지 않고, 보류는 `meari sync --accept`를, 휴지통 한도는 `meari daemon`을 먼저 띄우라고 안내한다.
   * **`pending_approvals`(볼트 루프)와 `pending_gc_approvals`(GC 루프, M5):** 각각 결재가 요청된 열린 보류 이슈와 열린 휴지통 한도 이슈만 돌려준다. 순서는 `issue_id` 오름차순이다.
   * **`complete_gc_approval`(M5):** GC 루프가 그 볼트의 휴지통을 비운 뒤 부른다.
     * 검사 순서: 없는 이슈는 `IssueNotFound` → 휴지통 한도 이슈가 아니면(닫혔어도) `IssueActionNotAllowed` → 이미 닫혔으면 아무것도 하지 않고 성공한다(비우는 사이 사람이 확인했을 수 있다).
     * 열려 있으면 `Completed`로 닫고 결재 요청을 지운다.
     * **`trash_state`는 건드리지 않는다.** 비우기 전에 장부를 읽고 비운 뒤에 기록한 라운드는 옛 휴지통을 "넘음"으로 보고한다. 상태가 0이면 이슈가 다시 열린다. 상태를 1로 두면, 비운 뒤 장부를 읽은 다음 라운드가 "아래"를 재서 0으로 되돌린다(GC 루프가 그 볼트의 폴링을 요청한다).
   * **`issue_counts`(M5):** 열린 이슈 수와, 열린 것과 닫힌 것을 합쳐 가장 큰 `issue_id`를 한 문장으로 읽는다.
   * **`clear_approval_requests`:** 두 종류의 결재 요청을 모두 지운다.
   * **`acknowledge`:** 열린 비보류 이슈를 `Acknowledged`로 닫고 결재 요청을 지운다. 보류 이슈는 `IssueActionNotAllowed`(보류는 결재하거나 원인을 없애야 풀린다). 닫힌 이슈는 `IssueClosed`. 휴지통 한도 이슈는 결재 요청 중이어도 확인할 수 있다(요청을 거둔다). `trash_state`는 1로 남아 같은 넘침으로 다시 열리지 않는다.
   * **목록 순서:** `list_issues`는 `issue_id` 내림차순이다.
   * **검사 순서:** `request_approval`과 `acknowledge`는 같은 순서로 검사한다: 없음(`IssueNotFound`) → 닫힘(`IssueClosed`) → 허용되지 않는 동작(`IssueActionNotAllowed`). M4에서 HTTP 상태 코드로 옮길 때 같은 상황이 같은 오류가 된다. `complete_gc_approval`은 사람이 부르지 않으므로 위 자체 순서를 따른다.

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

### 사용자 제외 규칙과 볼트 필터 (M7)
`FilterContext`와 `PathFilter` 시그니처는 바꾸지 않는다. 볼트마다 `filter_preset`(기본 내장 필터 활성 여부)과 사용자 제외 규칙 목록(`vault_exclusions`)을 결합한 `VaultPathFilter`가 동작한다.
* **규칙 검증·정규화 (`meari-core::builtin`):**
  * 구분자는 `/`만 허용한다(`\` 거부). 빈 문자열, `/` 단독, 끝 `/`, 빈 구성 요소(`a//b`), `.`·`..` 구성 요소, NUL·제어 문자(`\r`, `\n` 포함), `**` 포함 패턴, 선행 `!` 패턴은 거부한다.
  * 단일 정규형: 다중 구간 경로의 선행 `/`는 떼고 저장한다(`/project/build_out` → `project/build_out`). 단일 구간 루트 고정 경로(`/build_out`)만 선행 `/`를 유지한다. 선행 `!` 검사는 정규화 전후 모두 적용한다(`/!dir/file` 거부).
  * 상한: 규칙 하나 최대 512바이트, 볼트당 최대 500개(`MAX_EXCLUSION_RULES`).
* **매칭 규칙 (`IgnoreReason::UserExcluded`):**
  * 파일·폴더를 구분하지 않는다(`is_dir` 미사용 — 삭제 감시 이벤트 일관성).
  * 비교는 ASCII 대소문자 무시(`eq_ignore_ascii_case`, SQLite `COLLATE NOCASE`와 일치)이며, 각 구성 요소 안에서 `*`(0개 이상의 `/` 제외 문자)만 와일드카드로 지원한다.
  * **경로 규칙**(`/` 포함): 선행 `/`를 뗀 상대 경로 구성 요소 배열이 대상 경로(`parent_dir` 구성 요소 + `name`)와 정확히 일치하거나 조상 접두어이면 제외한다.
  * **이름 규칙**(`/` 없음): `parent_dir`의 모든 조상 구성 요소와 `name` 중 어느 하나라도 일치하면 제외한다.
* **평가 순서:** 사용자 제외 규칙을 먼저 확인해 맞으면 `Ignore(UserExcluded)`를 반환한다. 아니면 `filter_preset == true`일 때만 내장 필터(`self.path_filter`)에 위임한다. 엔진 임시 파일(`.meari-*.tmp`)은 `PathFilter` 앞에서 항상 제외한다.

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
    /// 원격·인덱스·동기화 대상 무변경(엔진 임시 파일 정리는 예외, 2번). 사유를 모두 모아 한 번에 보고한다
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
    pub conflict_copies: Vec<EntryKey>,   // M3: 이번 라운드에 이 기기가 실제로 만든 충돌 사본(이름 바꾸기 성공), 키 순
    pub final_etag: Option<ETag>,
    pub trash: TrashUsage,                // M5: 라운드가 마지막으로 원격과 맞춘 장부의 휴지통 (9번)
}

/// 장부 휴지통의 크기 (M5)
pub struct TrashUsage {
    pub entries: u64,                     // 휴지통 항목 수
    pub bytes: u64,                       // 항목 크기의 합 (넘치면 u64::MAX에서 멈춤)
}

/// 라운드 하나의 실행 제어 (M3). `sync_once`는 기본값으로 `sync_once_with`를 부른다
pub struct RoundControl {
    pub cancel: CancellationToken,        // tokio-util. 아래 6·7번의 구간 규칙대로 멈춘다
    pub deferred: BTreeSet<EntryKey>,     // 이번 라운드에서 세 쪽 모두에서 뺄 키 (3번)
    pub transfers: TransferLimits,        // 전송 허가 (5·7번)
}

/// 전송 허가. 여러 라운드가 같은 값을 나눠 쓸 수 있다(Arc)
pub struct TransferLimits {
    pub all: Arc<Semaphore>,              // 모든 블롭 전송 (기본 8)
    pub large: Arc<Semaphore>,            // 멀티파트 기준(8 MiB) 이상 파일 추가 허가 (기본 2)
    /* M4: 진행 중 전송 수 (비공개, 복제본끼리 공유) */
}
impl TransferLimits {
    pub fn new(all: usize, large: usize) -> Self;
    /// M4: 지금 허가를 쥔 올리기·받기 수. 이 값을 나눠 쓰는 모든 라운드를 합한다
    pub fn active(&self) -> meari_core::api::ActiveTransfers;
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
    Cancelled,                            // M3: 커밋 뒤 취소로 받지 못한 다운로드
    Deferred,                             // M3: RoundControl.deferred로 이번 라운드에서 뺀 키
    ConflictCopyExcluded,                 // M7: 충돌 사본 이름이 사용자 제외 규칙이나 내장 필터에 걸려 보류함
}

pub enum EngineError {
    // 하위 오류: Storage, Codec, Index, Io
    VaultNotFound(String),
    RootMissing(String),                  // 볼트 루트가 없거나 폴더가 아님
    RemoteMismatch { registered: RemoteIdentity, configured: RemoteIdentity },
    CommitContention { attempts: u32 },   // 412 재판정 3회 초과
    FileChangedDuringUpload { key: EntryKey },   // M3: 경로 문자열 대신 키 (메시지는 상대 경로)
    InvalidDeviceName { name: String, problem: NameProblem },   // Windows 규칙까지 검사
    Cancelled,                            // M3: 커밋 전 취소. 원격·인덱스·동기화 대상 무변경(엔진 임시 파일 정리는 예외)
}

impl SyncEngine {
    pub async fn sync_once(&self, vault_id: &str, options: &SyncOptions)
        -> Result<SyncReport, EngineError>;

    /// M3: 취소·미룬 키·전송 허가를 받는 라운드. 순서와 불변식은 sync_once와 같다
    pub async fn sync_once_with(&self, vault_id: &str, options: &SyncOptions, control: &RoundControl)
        -> Result<SyncReport, EngineError>;
}
```
`sync_once`는 취소하지 않는 토큰, 빈 미룬 키, 허가 1·1(M2와 같은 차례 전송)로 `sync_once_with`를 부른다.

**전송 수 세기 (`TransferLimits::active`, M4):** 데몬 상태 API(frontend §5①)가 쓴다.
* **올리기:** 업로드 작업 하나(같은 해시는 하나)가 허가를 얻은 때부터 놓을 때까지 1로 센다.
* **받기:** 다운로드 작업 하나가 허가를 얻은 때부터 놓을 때까지 1로 센다.
* 허가를 기다리는 작업은 세지 않는다. 그래서 두 수의 합은 `all` 허가 수를 넘지 않는다.
* 세는 값은 복제본(`Clone`)끼리 공유한다. 감독자가 모든 볼트에 나눠 준 값 하나로 전체를 센다.
* 수를 놓는 것은 허가를 놓는 것과 같이 RAII로 한다. 오류·취소로 작업을 버려도 수가 남지 않는다.

### 라운드 순서와 불변식
1. **준비:** 기기 이름 검사(`check_name(device_name, NameRules::Windows)`, 실패하면 `InvalidDeviceName`) → 볼트 조회(없으면 `VaultNotFound`) → 원격 식별자 비교(다르면 `RemoteMismatch`, 아무것도 하지 않음) → 로컬 루트 확인(`RootMissing`).
2. **세 쪽 수집:** 라운드 시작 시 `index`에서 해당 볼트의 `(filter_preset, list_exclusions)`를 한 번 읽어 라운드 스냅샷 필터(`VaultPathFilter`, `filter_preset`이 참일 때만 `self.path_filter`에 위임)를 구성한다(M7). 스캔(Local) → `list_entries`(Base) → 장부 `GET`(Remote, `MAX_MANIFEST_BYTES`로 읽기를 자름). 장부 `NotFound`는 그 볼트의 `last_etag`가 없고 Base도 비었을 때만 빈 장부로 본다. 그 밖의 `NotFound`는 `EmptyRemote` 승인 사유다.
   * **디렉터리 선평가 (M7):** 로컬 스캐너(`scan.rs`)와 해제 정리(`cleanup.rs`)는 디렉터리 `read_dir` 전에 `marker_files: &[]`로 필터를 먼저 평가한다. 이미 이름·경로 규칙에 걸린 디렉터리는 열지 않고 `Filtered`로 빼므로, 권한이 없는 제외 폴더(`/lost+found` 등)가 `UnreadableDir`로 빠지지 않는다. 통과한 폴더만 `read_dir` 뒤 표식 파일로 한 번 더 평가한다.
   * **남은 엔진 임시 파일 지우기(M3-g):** 스캔 직후, 장부를 읽기 전에 앞선 라운드가 남긴 엔진 임시 파일을 지운다.
     * **대상:** 정확한 모양(`.meari-` + 영숫자 6자 + `.tmp`)의 일반 파일만이다. 심볼릭 링크와 폴더는 지우지 않는다. 조상 폴더가 모두 실제 폴더인지 지우기 직전에 다시 확인한다.
     * **실패와 기록:** 실패해도 라운드는 계속한다(debug 로그). 지운 개수는 info 한 줄이다.
     * **안전한 이유:** 라운드는 볼트 잠금 안에서만 돌므로 스캔 때 보이는 임시 파일은 모두 남은 것이다.
     * **승인 라운드:** 판정 전이므로 승인을 기다리는 라운드에서도 지운다.
3. **제외 집합:** 표식 파일(`pyvenv.cfg` 등)은 세 쪽의 합집합으로 판단한다. 다음 키를 **세 쪽 모두에서** 뺀 뒤 판정한다. 한쪽에서만 빼면 삭제로 판정되기 때문이다.
   * 엔진 임시 파일(이름이 `.meari-`로 시작하고 `.tmp`로 끝남, M3-g). 경로 필터를 묻기 전에 뺀다. 파일이면 해시하지 않고, 폴더면 내려가지 않는다. `skipped`에 넣지 않고 표식 파일로도 보지 않는다.
   * 제외된 폴더의 하위, 내장 필터·사용자 제외 규칙에 걸린 키(M7).
   * 이 OS에서 쓸 수 없는 원격 이름, Windows 대소문자 충돌 키. 단, 필터로 이미 제외된 원격 키는 `InvalidName`·`CaseCollision` 검사에서 건너뛴다(M7, 제외 규칙으로 `Blocked` 이슈 해소).
   * 읽을 수 없는 폴더의 하위.
   * `RoundControl.deferred`의 키와 그 하위(M3, `Deferred`로 보고).
   * **제외된 형제·조상 보호 (M7):** 세 쪽에서 뺀 제외 키(`Exclusions.keys`)는 `SyncPlanInput.excluded_keys`로 판정기에 넘겨 충돌 사본 이름 점유(R5)와 조상 폴더 보호(R6·R11)에 반영한다. 또한 판정기가 만든 충돌 사본 이름이 `Exclusions`나 라운드 필터에 걸리면 그 충돌(R11 원격 폴더 충돌이면 그 하위 항목 포함)을 `sides`에서 빼고 `excluded_keys`에 포함한 뒤 판정을 1회 재실행해 안전 브레이크·하위 다운로드를 최종 계획과 일치시키고, 보류된 키는 `SkipReason::ConflictCopyExcluded`로 보고한다.
4. **판정과 승인:** `SyncPlanner`로 판정한다. Base가 있는데 Local이나 Remote가 0개면 빈 쪽 사유, `Hold`면 Hold 사유. 사유가 하나라도 있으면 토큰(사유 태그들 + 정렬된 영향 `EntryKey` 목록의 BLAKE3 앞 12 hex)을 계산하고, `accept_token`이 그 토큰과 같지 않으면 `NeedsApproval`로 끝낸다(동기화 대상·원격·인덱스 무변경. 2번의 엔진 임시 파일 정리는 예외). 같으면 이번 실행에 한해 모든 사유를 통과한다.
5. **블롭 선행 업로드:** 업로드·충돌 사본의 블롭을 먼저 올린다. 업로드는
   * **건너뛰기 (M5에서 바꿈):** **이번 커밋 시도가 `If-Match`로 삼는 원격 장부**(그 시도의 `remote.manifest`의 파일 항목 ∪ 휴지통 전체, 장부가 없으면 빈 집합)가 이미 가리키는 해시만 올리지 않는다. 그 밖의 해시는 원격에 같은 블롭이 있어도(`head`로 보지 않고) 다시 올린다.
     * 이유: 그 장부가 가리키는 블롭은 GC가 지우지 않는다(§8 보호 집합). 지우려면 먼저 그 장부에서 참조를 빼는 커밋이 있어야 하고, 그러면 이 시도의 `If-Match` 커밋이 실패해 새 원격 장부로 다시 판정한다. 그 밖의 블롭은 이미 고아일 수 있어, 다시 올려 수정 시각을 새로 해 GC의 유예가 지키게 한다(같은 내용을 다시 쓰면 수정 시각이 새로워진다, storage §2 7번).
     * 판정은 커밋 시도마다 그 시도의 원격 장부로 한다. 앞 시도의 결과나 로컬 Base를 다시 쓰지 않는다.
     * 대가: 다른 볼트에만 있는 내용이나 예전에 덮어쓴 내용으로 되돌린 파일은 다시 올린다.
   * 업로드는 파일 리더를 감싸 해시와 바이트 수를 세고, `content_len`에 닿았을 때 해시가 계획과 다르거나 바이트가 더 있으면 읽기 오류를 내어 저장소가 객체를 확정하지 못하게 한다(storage §2 확정 조건). 이 경우 라운드는 `FileChangedDuringUpload`로 중단한다. 그 밖의 업로드 실패도 라운드를 중단한다. 커밋 전 중단은 로컬·인덱스를 바꾸지 않는다.
   * **병렬(M3):** 같은 해시는 한 번만 올린다. 업로드는 전송 허가 안에서 동시에 한다(M5부터 업로드 전 `head`는 없다). 허가는 멀티파트 기준 이상 파일이면 `large` → `all` 순서로 얻는다(순서를 고정해 교착을 막는다).
     * **허가 뒤에 만든다(M3-g):** 전송은 허가를 얻은 뒤에만 만든다. 그래서 한 라운드에 동시에 있는 전송 수는 파일 수와 상관없이 허가 수 안팎이다.
     * **대기열을 나눈다:** 큰 파일과 작은 파일은 대기열이 따로다. 큰 파일이 `large`를 기다리는 동안에도 작은 파일은 `all`을 얻어 진행한다.
     * **첫 오류 뒤:** 새 허가를 얻지 않는다. 첫 오류가 나면 나머지 전송을 버린다. 동시에 여러 오류가 나면 `Unauthorized` → `FileChangedDuringUpload` → 그 밖의 순서로 하나를 돌려준다.
   * **취소(M3):** 2번의 장부 읽기부터 여기까지는 커밋 전 구간이다. 취소되면 진행 중인 요청을 버리고 `EngineError::Cancelled`로 끝낸다(원격·인덱스·동기화 대상 무변경).
6. **장부 커밋과 복구:** 새 장부의 `updated_at_ms = now_ms.max(읽은 장부의 updated_at_ms.saturating_add(1))`, `writer_device = device_name`. `If-Match`에는 이번 라운드에서 읽은 ETag를 쓴다(처음이면 `IfNotExists`). 커밋이 실패하면(412든 전송 오류든) 장부를 다시 읽는다.
   * 다시 읽은 장부가 이번 라운드에서 시도한 장부 중 하나와 같으면 그 시도가 커밋된 것으로 보고 그 계획으로 7을 진행한다.
   * 다르면 2부터 다시 판정한다. 커밋 시도는 라운드당 최대 3회, 넘으면 `CommitContention`.
   * 다시 읽은 장부의 ETag가 커밋 조건으로 쓴 ETag와 같고(원격이 움직이지 않음) 실패가 `PreconditionFailed`가 아니면 경합이 아니다. 다시 시도하지 않고 원래 오류로 끝낸다(조건부 쓰기는 자동 재시도하지 않는다, engineering-rules §5.2).
   * `Unauthorized`면 바로 끝낸다. 다시 읽기도 실패하면 로컬·인덱스를 바꾸지 않고 오류로 끝낸다.
   * **취소하지 않는 구간(M3):** 조건부 커밋 요청과 결과를 알기 위한 다시 읽기는 취소를 보지 않는다(engineering-rules §5.4). 이 구간에 취소가 걸리면 커밋 결과가 정해진 뒤에 판단한다. 커밋됐으면 7·8번을 진행하고, 커밋되지 않았으면 다시 판정하지 않고 `Cancelled`로 끝낸다.
7. **로컬 반영 (전역 단계 순서):** 로컬 삭제(폴더는 하위부터, 빈 폴더만) → 충돌 사본 이름 바꾸기 → 폴더 만들기 → 다운로드. 폴더 만들기에는 계획의 폴더뿐 아니라, 다운로드·충돌 대상의 조상 중 로컬에 없고 원격에 있는 폴더(R6으로 op 없이 남은 폴더)도 부모부터 포함한다. 이렇게 만든 폴더는 판정 보류로 보고하지 않고 인덱스에 폴더로 기록한다. 지우기·덮어쓰기·이름 바꾸기 직전에 판정 당시 상태와 같은지 다시 확인한다. 다운로드는 임시 파일 → `sync_all` → 해시 확인 → 수정 시각을 원격 `mtime_ns`로 설정 → 그 뒤 `metadata()`로 크기·시각 기록 → 새 경로는 대상이 없을 때만, 덮어쓰기는 재확인 통과 뒤에만 교체.
   * **건너뛰기 전파:** 한 키를 건너뛰면 같은 키의 뒤 단계와 그 하위의 생성류도 건너뛴다(충돌의 이름 바꾸기가 안 되면 원격본 다운로드도 안 함, R11 타입 변경에서 삭제가 안 되면 생성도 안 함).
   * **오류 범위:** 키 하나의 I/O 실패와 재확인 실패는 그 키만 `skipped`에 넣고 계속한다.
   * **병렬 다운로드(M3):** 지우기·이름 바꾸기·폴더 단계는 차례로 끝낸다. 그 뒤 다운로드마다 배치와 막힘을 미리 계산하고, 다운로드끼리만 전송 허가 안에서 동시에 한다. 허가를 얻은 뒤에만 만들고, 큰 파일과 작은 파일의 대기열을 나누는 것은 5번과 같다(M3-g). 결과는 키 순으로 모아 8번의 변이가 결정적이게 한다.
   * **커밋 뒤 취소(M3):** 지우기·이름 바꾸기·폴더 만들기와 8번은 취소와 상관없이 끝까지 한다.
     * **바로 멈추는 다운로드(M3-g):** 블롭 요청을 기다리거나 본문을 받고 `sync_all`·해시 확인을 하는 중이면 바로 멈추고 임시 파일을 지운다. 지우기를 기다리되, 진행 중인 블로킹 쓰기는 기다리지 않는다.
     * **교체까지 가는 다운로드:** 검증을 마친 파일은 수정 시각 설정과 교체까지 한다.
     * **보고:** 멈추거나 시작하지 않은 다운로드는 `Cancelled`로 건너뛴다. 원래 파일은 건드리지 않는다. 사본 이름을 바꾼 뒤 원격본 다운로드만 취소됐으면, 다음 라운드는 Base=옛것·Local=없음·Remote=수정본으로 보고 R9로 복구 다운로드한다.
8. **인덱스 갱신:** 끝난 키만 `apply_batch`로 반영한다. 업로드·`base_only_updates`는 스캔 때(해시와 같은 시점)의 크기·시각, 다운로드는 7에서 기록한 값. 지운 키·`base_removals`는 `Remove`. 건너뛴 키와 판정 보류 키는 건드리지 않는다. 단 재확인에서 `ChangedBeforeApply`가 나온 키에 Base 행이 있으면, 그 행의 `local_hash`만 비워(`None`) 다음 스캔이 크기·시각이 같아도 파일을 다시 읽게 한다(해시 캐시 무효화). 내용은 같고 시각만 바뀐 파일은 `base_hash`를 그대로 두고 크기·시각·`local_hash`만 갱신한다. 해시 없는 파일은 넣지 않는다. 이번 라운드에 반영하지 못한 원격 변경이 있을 수 있는 사유(`ChangedBeforeApply`, `Io`, `Undecidable`, M3의 `Cancelled`·`Deferred`)로 건너뛴 키가 하나라도 있으면 새 ETag 인자를 `None`으로 둬 `last_etag`를 올리지 않는다. 매 라운드 그대로 반복되는 제외 사유(`Symlink`, `Unreadable`, `InvalidName`, `CaseCollision`, `FileTooLarge`, `ConflictCopyExcluded`)는 막지 않는다(막으면 `last_etag`가 영영 오르지 않는다).
9. **보고:** `skipped`에는 다음을 담는다.
   * 7의 건너뛴 키.
   * op가 없는데 Local·Base·Remote가 같지 않은 키(`Undecidable`).
   * 3에서 이름 문제로 뺀 키, M3에서 미룬 키(`Deferred`).
   * `NeedsApproval` 보고에도 제외 집합의 보고와 `FileTooLarge`를 담는다.
   * 스캔이 키로 나타낼 수 없어 건너뛴 이름은 `unrepresentable`에 담는다.
   * `conflict_copies`에는 이름 바꾸기에 성공한 충돌 사본의 키를 담는다(데몬이 이슈로 남긴다).
   * **`trash` (M5):** 라운드가 마지막으로 원격과 맞춘 장부의 휴지통 항목 수와 크기 합이다.
     * 커밋했으면 커밋한 장부, 커밋하지 않았으면 읽은 장부, 결과를 몰랐다가 커밋된 것으로 본 경우는 그 장부, `NeedsApproval`은 읽은 장부다. 원격 장부가 없으면 0이다.
     * 장부를 놓기 직전에 수와 크기만 꺼낸다. 이 값 때문에 장부를 더 오래 붙잡지 않는다(M3-h 메모리).
     * 데몬은 이것으로 휴지통 한도를 판정한다(§6 `round_record`).

---

## 6. 데몬 런타임 (M3)

`meari daemon`이 등록된 볼트를 계속 동기화하는 규칙이다. 판단은 `meari-engine::daemon`의 순수 함수로 두고 계약 테스트로 고정한다. 판단은 셋이다: 스케줄러, 오류 분류, 라운드 결과 → 기록. 런타임(감시자·볼트 작업 루프·감독자)은 그 판단을 실행만 한다. CLI `meari sync`도 라운드 결과를 같은 순수 함수로 기록한다.

### 구성
* **감독자:** 볼트 목록, 우편함, 전역 전송 허가(`TransferLimits`), 종료, 볼트 해제(M6, 아래 "볼트 해제"). 데몬 잠금은 M4부터 호출자가 먼저 얻어 넘길 수 있다(`run_daemon_with_lock`).
* **HTTP 계층(M4):** `meari` 크레이트에 있고 감독자와 같은 tokio 런타임에서 돈다. 아래 "HTTP 계층과 조립"과 [frontend/interface.md](../frontend/interface.md).
* **볼트 작업 루프:** 볼트 하나. 스케줄러 + 라운드(`sync_once_with`) + 장부 폴링 + 결과 기록.
* **스케줄러(순수):**
  * 입력: 로컬 변경 표시(경로 포함), 폴링 결과, 라운드 결과, 결재 요청, 밖에서 풀린 보류, 현재 시각(`Instant`).
  * 출력: 지금 라운드를 돌지(그 라운드의 결재 토큰과 미룬 키 포함), 다음에 깨어날 시각, 볼트 상태.
  * 벽시계는 읽지 않는다.
* **이벤트 원천:** trait이다. 실제 구현은 `notify`이고, 테스트는 채널로 이벤트를 넣는다.

### 순수 판단 API (M3-c)
```rust
// meari_engine::daemon::schedule — 볼트 하나의 스케줄러. 시각은 모두 인자로 받는다
pub struct SchedulerConfig { /* 아래 기본값 표의 시간들. Default = 표의 값 */ }

pub enum Trigger { Startup, LocalChange, RemoteChange, Approval, HoldReleased,
                   DeferralExpired, SafetyScan, Retry, ExclusionsChanged } // M7: ExclusionsChanged

pub struct RoundRequest {
    pub accept_token: Option<String>,     // 걸려 있는 결재 토큰
    pub deferred: BTreeSet<EntryKey>,     // 이번 라운드에 미룰 키
    pub triggers: BTreeSet<Trigger>,      // 이 라운드를 부른 이유 (로그, 안전 스캔 때 감시 다시 걸기)
}

pub enum Action { Run(RoundRequest), Poll, Wait(Instant) }
pub enum PollResult { Found(ETag), Missing, Failed }

impl VaultScheduler {
    pub fn new(config: SchedulerConfig, now: Instant) -> Self;     // 첫 라운드(Startup)가 바로 할 일
    pub fn next_action(&mut self, now: Instant) -> Action;          // Run을 내면 그 라운드의 트리거를 소비한다
    pub fn local_change(&mut self, now: Instant, key: Option<EntryKey>);  // None = 경로를 모르는 변경(넘침 등)
    pub fn poll_finished(&mut self, now: Instant, result: PollResult);
    pub fn round_finished(&mut self, now: Instant, outcome: RoundOutcome);
    pub fn approval_requested(&mut self, now: Instant, token: String);
    pub fn hold_released(&mut self, now: Instant);
    pub fn set_watching(&mut self, now: Instant, watching: bool);
    pub fn resumed(&mut self, now: Instant);                        // 절전에서 재개
    pub fn poll_now(&mut self, now: Instant);                       // M4: 밖에서 장부를 바꿈(휴지통 복원)
    pub fn exclusions_changed(&mut self, now: Instant);             // M7: 제외 규칙 변경·exclude_path 결재(보류 지연·오류 대기 우회)
    pub fn is_held(&self) -> bool;
}

// meari_engine::daemon::outcome — 오류 분류와 라운드 결과의 해석·기록
pub enum ErrorClass { Transient, VaultConfig, VaultRemoved, FileChanging(EntryKey), Cancelled }  // M6: VaultRemoved
pub fn classify(error: &EngineError) -> ErrorClass;

pub enum RoundOutcome {
    Completed { etag: Option<ETag>, retry_soon: bool },
    NeedsApproval { etag: Option<ETag>, token: String },
    Failed(ErrorClass),
    LockBusy,                             // 볼트 잠금을 얻지 못해 라운드를 돌지 않음 (엔진 밖)
}
pub fn round_outcome(result: &Result<SyncReport, EngineError>) -> RoundOutcome;
pub fn round_record(result: &Result<SyncReport, EngineError>, at_ms: i64,
                    trash_limits: Option<&TrashLimits>) -> Option<RoundRecord>;   // M5: 세 번째 인자
/// M5: 휴지통 한도. Default = 1,000개, 1 GiB
pub struct TrashLimits { pub max_entries: u64, pub max_bytes: u64 }
pub fn describe_approval_reason(reason: &ApprovalReason) -> String;
```
* **`round_outcome`:**
  * `Completed`의 `retry_soon`은 `skipped`에 `ChangedBeforeApply`·`Io`·`Undecidable`·`Unreadable`·`Cancelled`가 하나라도 있을 때 참이다. `Deferred`는 스케줄러가 직접 다루므로 넣지 않는다.
  * `etag`는 보고의 `final_etag`다.
  * 오류는 `Failed(classify(error))`다.
* **`round_record`**(데몬과 CLI `sync`가 같이 씀):
  * `Completed`는 `RoundRecord::Completed`다. 충돌 사본마다 경로와 고정 설명을 담는다.
  * **휴지통 (M5):** `trash_limits`가 `Some(limits)`이면 `Completed`의 `trash`는 `Some(TrashCheck)`다.
    * `over_limit`은 `trash.entries > max_entries || trash.bytes > max_bytes`다. 한도와 같으면 넘지 않는다.
    * `detail`은 `trash holds N entries, B bytes; the limit is M entries or L bytes`다(N·B는 보고의 값, M·L은 한도).
    * `None`이면 `trash: None`이다. **CLI `meari sync`는 `None`을 넘긴다.** 한도는 데몬 인자라서, CLI와 데몬이 서로 다른 한도로 판정하면 이슈가 열렸다 닫혔다 한다. 데몬의 볼트 루프만 `Some(&config.trash_limits)`를 넘긴다.
    * `NeedsApproval`·`Failed`·`None`(취소)은 한도와 상관없이 같다.
  * **막힌 경로 (M5):** `Completed`의 `blocked`는 보고에서 만든다. CLI `sync`와 데몬이 똑같다(설정에 기대지 않는다).
    * **`None`:** `report.skipped`에 `Deferred`나 `Unreadable`이 하나라도 있으면 `None`이다. 그 라운드는 볼트를 다 보지 못했다(미룬 키는 세 쪽에서 빠지고, 읽지 못한 폴더의 하위는 스캔되지 않는다).
    * **그 밖에는 `Some(목록)`:** 아래 대상을 경로 순으로 넣는다. `skipped`를 먼저, `unrepresentable`을 뒤에 넣고, 같은 경로는 처음 것만 남긴다. 막힌 것이 없으면 빈 목록이다.
      * `skipped`의 `InvalidName(문제)` → `InvalidName`, `CaseCollision` → `CaseCollision`, `FileTooLarge { size, limit }` → `FileTooLarge`. 경로는 키의 상대 경로다.
      * `unrepresentable`의 손실 변환한 경로 → `InvalidName`.
      * 그 밖의 건너뛰기(`Symlink`, `Deferred`, `ConflictCopyExcluded`, 곧 풀리는 이유)는 넣지 않는다.
    * **설명 (`detail`, 고정 문구):**
      * `InvalidName`: `this name cannot be used on this device (<문제>); rename it on the device that created it`. `<문제>`는 `NameProblem`마다 다음과 같다: `Empty` → `is empty`, `DotOrDotDot` → `is . or ..`, `Separator` → `contains a path separator`, `Nul` → `contains a NUL character`, `ReservedCharacter(c)` → `contains '<c>'`, `ControlCharacter` → `contains a control character`, `ReservedDeviceName` → `is a reserved device name`, `TrailingDotOrSpace` → `ends with a dot or space`.
      * 표현할 수 없는 이름: `this name is not valid UTF-8 and cannot be synced; rename it`
      * `CaseCollision`: `another entry in this folder differs only in letter case; rename one of them`
      * `FileTooLarge`: `this file is larger than the sync limit (<size> bytes, limit <limit> bytes)`
  * `NeedsApproval`은 `RoundRecord::NeedsApproval`이다. 대상은 첫 `Hold` 사유의 `summary_path`이고, 없으면 `""`(볼트 루트)다. 설명은 사유마다 `describe_approval_reason`을 `"; "`로 잇는다. **`excludable` (M7):** `reasons`가 정확히 1개이고 `ApprovalReason::Hold { reason: HoldReason::MassCreate | HoldReason::MassUploadBytes, summary_path, .. }`이며, `summary_path`가 비어 있지 않고 `*`를 포함하지 않으며 W2 규칙 검증을 통과할 때만 `true`다(`MassDelete`·`EmptyLocal`·`EmptyRemote`·복합 사유는 `false`).
  * `Cancelled` 오류는 `None`이다(기록하지 않음).
  * 그 밖의 오류는 `Failed { message: 오류의 Display }`다.
* **`describe_approval_reason`:** CLI 보고와 같은 문구다.
  * `local folder is empty but N entries were synced before`
  * `remote manifest is empty but N entries were synced before`
  * `mass create|mass upload|mass delete: N entries, B bytes under <폴더|the vault root>`

### 런타임 API (M3-d)
```rust
// meari_engine::lock — 상태 폴더의 locks/ 잠금 파일. 블로킹 함수라 비동기 코드는 spawn_blocking으로 부른다
pub const LOCK_WAIT: Duration;                          // 1초
pub enum LockError { Busy, Io(io::Error) }
pub struct LockGuard { /* 놓으면(drop) 풀린다 */ }
pub fn lock_vault(state_dir: &Path, vault_id: &str, wait: Duration) -> Result<LockGuard, LockError>;
pub fn lock_daemon(state_dir: &Path, wait: Duration) -> Result<LockGuard, LockError>;
pub fn vault_locked(state_dir: &Path, vault_id: &str) -> io::Result<bool>;   // 만들지 않고 본다
pub fn daemon_running(state_dir: &Path) -> io::Result<bool>;

// meari_engine::daemon::watch — 감시자 (d-01)
pub type ChangeSender = tokio::sync::mpsc::UnboundedSender<Option<EntryKey>>;   // None = 경로를 모르는 변경
pub trait EventSource: Send + Sync {
    /// root를 재귀로 감시해, 거른 변경을 changes로 보낸다. 돌려준 Watching을 놓으면 멈춘다
    fn watch(&self, vault_id: &str, root: &Path, changes: ChangeSender) -> Result<Watching, WatchError>;
}
pub struct Watching { /* 감시를 붙잡아 두는 값 */ }
impl Watching { pub fn new(guard: impl Send + 'static) -> Self; }
pub struct WatchError(pub String);
pub struct NotifySource { /* notify 구현 */ }
impl NotifySource { pub fn new(filter: Arc<dyn PathFilter>) -> Self; }
pub fn event_changes(vault_id: &str, root: &Path, filter: &dyn PathFilter,
                     event: &notify::Result<notify::Event>) -> Vec<Option<EntryKey>>;   // 아래 "감시"의 거르기

// meari_engine::daemon::runtime — 볼트 작업 루프 (d-02)와 감독자 (d-03)
pub struct RuntimeConfig {              // Default = 기본값 표
    pub schedule: SchedulerConfig,
    pub poll_timeout: Duration,         // HEAD 하나의 시간 제한
    pub mailbox_interval: Duration,
    pub lock_wait: Duration,            // 배타 잠금을 얻을 때 다시 시도하는 시간
    pub shutdown_grace: Duration,
    pub resume_gap: Duration,           // 절전 재개로 볼 벽시계·단조 시계 차이
    pub trash_limits: TrashLimits,      // M5: 볼트 루프가 round_record에 넘긴다
    pub gc: Option<GcSchedule>,         // M5: Some이면 감독자가 GC 루프를 띄운다. Default = None (meari daemon이 켠다)
    pub removal_wait: Duration,         // M6: 해제가 그 볼트 루프가 멈추기를 기다리는 시간. Default = 30초
}
pub struct DaemonContext {              // 한 데몬의 모든 볼트 루프가 나눠 쓴다
    pub engine: Arc<SyncEngine>,
    pub inbox: Arc<dyn IssueInbox>,     // engine.index와 같은 상태 DB
    pub events: Arc<dyn EventSource>,
    pub state_dir: PathBuf,             // 잠금 파일은 state_dir/locks
    pub device_name: String,
    pub remote: RemoteIdentity,
    pub safety_limits: SafetyThresholds,
    pub transfers: TransferLimits,      // 모든 볼트가 나눠 쓰는 전송 허가
    pub poll_requests: PollRequests,    // M4: 밖에서 볼트 루프의 장부 폴링을 깨운다
    pub sync_requests: SyncRequests,    // M7: 제외 규칙 변경·exclude_path 뒤 볼트 라운드를 즉시 깨운다
    pub filter_cache: VaultFilterCache, // M7: NotifySource와 HTTP·볼트 루프가 공유하는 볼트별 동적 필터 캐시
    pub removals: VaultRemovals,        // M6: 밖에서 감독자에게 볼트 해제를 맡긴다
    pub config: RuntimeConfig,
}
/// M4: 볼트 루프에 "지금 장부를 폴링하라"를 보낸다. 복제본끼리 같은 통로다
pub struct PollRequests { /* tokio broadcast 송신자 (볼트 id) */ }
impl PollRequests {
    pub fn new() -> Self;                       // Default도 같다
    pub fn request(&self, vault_id: &str);      // 듣는 루프가 없으면 아무 일도 없다
}
/// M7: 볼트 루프에 "제외 규칙이 바뀌었으니 지금 라운드를 다시 돌라"를 보낸다. 복제본끼리 같은 통로다
#[derive(Clone, Debug, Default)]
pub struct SyncRequests { /* tokio broadcast 송신자 (볼트 id) */ }
impl SyncRequests {
    pub fn new() -> Self;
    pub fn request(&self, vault_id: &str);      // 듣는 루프가 없으면 아무 일도 없다
}
/// M7: NotifySource·감독자·볼트 루프·HTTP 계층이 공유하는 볼트별 동적 PathFilter 캐시.
/// 미등록 볼트는 `FilterDecision::Allow`로 폴백하며, 갱신과 제거는 내부 `refresh_lock`으로
/// 직렬화한다(`async` 함수에서는 반드시 `spawn_blocking` 안에서만 호출).
#[derive(Clone, Debug, Default)]
pub struct VaultFilterCache { /* default_filter + RwLock<HashMap<String, Arc<VaultPathFilter>>> + refresh_lock */ }
impl VaultFilterCache {
    pub fn new(default_filter: Arc<dyn PathFilter>) -> Self;
    pub fn refresh_from_index(&self, index: &dyn StateIndex, vault_id: &str) -> Result<(), IndexError>;
    pub fn remove(&self, vault_id: &str);
}
impl PathFilter for VaultFilterCache { ... }
/// M6: 감독자에게 보내는 해제 요청. 복제본끼리 같은 자리다. 감독자가 시작할 때 보내는 쪽을 붙이고,
/// 종료가 시작되면 뗀다. 붙은 감독자가 없으면 요청은 곧바로 ShuttingDown이다
#[derive(Clone, Debug, Default)]
pub struct VaultRemovals { /* Arc<Mutex<Option<mpsc 송신자>>> */ }
impl VaultRemovals {
    pub fn new() -> Self;
    pub async fn remove(&self, vault_id: &str) -> Result<(), RemoveVaultError>;  // 아래 "볼트 해제"
}
pub async fn run_vault(context: Arc<DaemonContext>, vault: VaultRecord,
                       shutdown: CancellationToken, resumed: watch::Receiver<u64>) -> VaultExit;  // M6: VaultExit
/// M6: 볼트 루프가 끝난 까닭. Shutdown: 토큰이 취소됨(데몬 종료, 또는 감독자의 해제).
/// Removed: 안전망이 등록이 사라진 것을 봄 (아래 "볼트 해제"의 루프 안전망)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaultExit { Shutdown, Removed }
/// M6: 볼트 해제의 4번(잠금, 이름으로 임시 파일 정리, 행 삭제). 감독자와, 데몬이 꺼져 있을 때의 CLI가 부른다
pub async fn disconnect_vault(index: Arc<dyn StateIndex>, filter: Arc<dyn PathFilter>, state_dir: &Path,
                              vault_id: &str, lock_wait: Duration, cancel: &CancellationToken)
                              -> Result<(), RemoveVaultError>;
/// M6: 해제의 실패. HTTP: NotFound 404, Lock·Index 500, 그 밖 503.
/// Index에는 VaultNotFound가 오지 않는다(늘 NotFound로 바꾼다)
pub enum RemoveVaultError { NotFound(String), LoopDidNotStop(String), LockBusy(String), InProgress(String),
                            ShuttingDown, Lock(io::Error), Index(IndexError) }
/// M5: 데몬의 GC 루프 (아래 "run_gc_loop"). clock은 판의 GcControl과 절전 재개 계산에 쓴다
pub async fn run_gc_loop(context: Arc<DaemonContext>, schedule: GcSchedule, clock: Arc<dyn GcClock>,
                         shutdown: CancellationToken, resumed: watch::Receiver<u64>);

// meari_engine::daemon::gc_schedule — GC 일정 (순수, M5)
pub struct GcSchedule {                 // Default = §8 "기본값"
    pub retention: Duration,            // 30일: GcOptions.retention_ms
    pub grace: Duration,                // 7일 (60초 이상): GcOptions.grace_ms
    pub interval: Duration,             // 24시간: 정기 판 간격이자 GcOptions.cooldown_ms
    pub first_delay: Duration,          // 5분: 기동 뒤 첫 시도
    pub retry_delay: Duration,          // 1시간: 끝나지 않은 판 뒤
    pub lease_wait: Duration,           // 1시간: 남이 임대를 쥐었을 때
    pub approval_retry: Duration,       // 1분: 휴지통 비우기가 실패한 뒤 결재를 다시 볼 때까지
}
pub fn next_gc_delay(result: &Result<GcReport, GcError>, schedule: &GcSchedule) -> Duration;  // §8 "일정"
pub async fn run_daemon(context: Arc<DaemonContext>, shutdown: CancellationToken) -> Result<(), DaemonError>;
/// M4: 호출자가 이미 쥔 데몬 잠금(lock_daemon의 가드)으로 돈다. 잠금은 호출자가 놓는다
pub async fn run_daemon_with_lock(context: Arc<DaemonContext>, lock: &LockGuard,
                                  shutdown: CancellationToken) -> Result<(), DaemonError>;
pub enum DaemonError { AlreadyRunning, Lock(io::Error), Index(IndexError) }
pub fn resumed_from_sleep(wall_elapsed: Option<Duration>, monotonic_elapsed: Duration, gap: Duration) -> bool;
```
* **잠금(`lock`):** 아래 "잠금" 절의 규칙이다.
  * 파일은 `state_dir/locks/<vault_id>.lock`과 `state_dir/locks/.daemon.lock`이다. 데몬 잠금 이름이 `.`으로 시작하는 것은 볼트 id(`a-z`, `0-9`, `_`, `-`)와 겹치지 않게 하려는 것이다(`daemon`은 올바른 볼트 id다). 얻는 쪽은 폴더와 파일을 만들고(내용을 지우지 않음) `try_lock`을 `wait` 동안 짧은 간격으로 다시 시도한다. 그래도 막히면 `Busy`다.
  * 보는 쪽(`vault_locked`·`daemon_running`)은 파일이 없으면 `false`이고 아무것도 만들지 않는다. 있으면 읽기 전용으로 열어 `try_lock_shared`가 막히면 `true`다.
* **`run_vault`**(볼트 하나, `shutdown`이 걸릴 때까지): 스케줄러(§6 순수 판단 API)를 실행만 한다.
  * **끝 (M6):** 토큰이 취소되면 `Shutdown`이다. 라운드가 `Failed(VaultRemoved)`로 끝나거나 그 기록이 `VaultNotFound`로 실패하면, 토큰과 상관없이 잠금을 놓고 `Removed`로 끝난다(아래 "볼트 해제"의 루프 안전망).
  * **시각:** 현재 시각은 `tokio::time::Instant::now()`를 `std::time::Instant`로 바꿔 쓰고, 잠들기는 `tokio::time::sleep_until`이다. 그래서 멈춘 시간(`start_paused`) 테스트로 시간 규칙을 그대로 돌릴 수 있다. 기록 시각(`at_ms`)만 벽시계다.
  * **감시:**
    * 시작할 때 건다. `watch`는 `spawn_blocking`으로 부른다(Linux 재귀 감시는 트리 전체를 돈다).
    * 걸 때마다 새 채널을 만들고 옛 감시와 옛 채널을 놓는다. 옛 감시의 늦은 이벤트를 버리려는 것이다.
    * 성공하면 `set_watch_error(None)`·`set_watching(true)`, 실패하면 오류 문구로 `set_watch_error`·`set_watching(false)`.
    * **다시 거는 때**(다음 라운드 앞): 안전 스캔이 실린 라운드, 감시가 없을 때(걸기 실패, 채널 닫힘), 경로를 모르는 변경(`None`)을 받은 뒤, `RootMissing`으로 끝난 라운드 뒤.
    * **채널이 닫히면:** 감시를 잃은 것으로 보고 그 분기를 끈다(닫힌 채널을 계속 기다리면 바쁜 루프가 된다). `set_watching(false)`로 1분 안전 스캔이 다음 라운드를 부르고, 그 라운드 앞에서 다시 건다.
  * **라운드:**
    * 볼트 잠금을 `lock_wait` 동안 얻는다. 막히면 라운드를 돌지 않고 `LockBusy`다(기록하지 않음). 잠금 파일 I/O 오류는 `RoundRecord::Failed`로 기록하고 `Failed(Transient)`다.
    * `sync_once_with`를 돌린다. `accept_token`·`deferred`는 `RoundRequest`에서, 취소는 `shutdown`, 전송 허가는 `context.transfers`.
    * 라운드 중에는 `next_action`을 부르지 않는다(폴링·우편함 없음, 라운드가 장부를 읽는다). 로컬 변경과 재개 신호만 스케줄러에 넣는다.
    * 끝나면 `round_record(결과, 시각, Some(&config.trash_limits))`가 `Some`이면 `record_round`로 기록하고, 기록이 끝난 뒤 `round_finished(그때 시각, round_outcome)`을 부르고 볼트 잠금을 놓는다. 잠금을 기록까지 쥐는 것은, CLI `sync --accept`의 기록이 데몬의 늦은 기록보다 먼저 들어가 풀린 보류가 다시 열리지 않게 하려는 것이다.
  * **밀린 기록:** `record_round`가 실패하면 그 기록과 볼트 잠금을 쥔 채 `mailbox_interval`마다 같은 기록을 다시 쓴다(실패마다 error 로그). `VaultNotFound`는 예외다: 다시 쓰지 않고 루프를 끝낸다(M6).
    * 그동안에는 `next_action`도 우편함 읽기도 하지 않는다. 로컬 변경과 재개 신호는 계속 받는다.
    * 새 기록으로 바꾸지 않는다.
    * 기록 없이 넘어가면 두 가지가 생긴다. DB에 보류 이슈가 없는데 스케줄러만 보류 중이면 다음 우편함 읽기가 "밖에서 풀림"으로 라운드를 부른다. 결재 라운드의 `Completed`가 기록되지 않으면 결재 요청이 남아, 지운 토큰이 새 결재로 다시 들어온다.
  * **폴링:** 장부 `HEAD`를 `poll_timeout`으로 감싼다. 있으면 `Found(etag)`, 없으면 `Missing`, 오류·시간 초과는 `Failed`.
  * **우편함:** `mailbox_interval`마다, 라운드 사이에서 밀린 기록이 없을 때만 읽는다(라운드 결과를 기록한 뒤라 이미 해결된 결재를 다시 넘기지 않는다).
    * 이 볼트의 결재 요청(`pending_approvals`)이 있으면 그 토큰으로 `approval_requested`.
    * 스케줄러가 보류 중인데 이 볼트의 열린 보류 이슈가 없으면 `hold_released`.
    * 읽기 실패는 경고 로그다.
  * **재개:** `resumed`가 바뀌면 `scheduler.resumed`.
  * **폴링 요청(M4):** 시작할 때 `context.poll_requests`를 구독한다. 자기 볼트 id가 오면 `scheduler.poll_now`다. 놓친 요청이 있으면(`Lagged`) 자기 것일 수 있으므로 `poll_now`다. 통로가 닫히면 그 분기를 끈다.
    * 기다리는 중, 라운드 중, 밀린 기록 중에는 받는다(밀린 기록 중에는 표시만 하고, 폴링은 기록이 끝난 뒤다).
    * 장부 폴링(`HEAD`) 중에는 받지 않는다. 지금처럼 종료만 본다. 그동안 온 요청은 통로에 남았다가 폴링이 끝난 뒤 처리된다. 폴링 중에 받아 표시하면, 복원 전 장부를 읽었을 수 있는 그 폴링의 `poll_finished`가 표시를 지워 요청을 잃는다.
  * **제외 규칙 변경 요청(`sync_requests`, M7):** 시작할 때 `context.sync_requests`를 구독한다. 자기 볼트 id가 오거나(`Lagged` 포함) 수신하면 `scheduler.exclusions_changed(now)`를 부른다. 대기 구간, 라운드 실행 중, 밀린 기록 중 모두 받으므로 라운드가 도는 도중에 규칙이 바뀌어도 끝난 즉시 새 스냅샷으로 한 라운드를 더 돈다.
  * **감시자 필터 캐시 갱신(M7):** `NotifySource`는 `context.filter_cache`(`VaultFilterCache`, `Arc<VaultPathFilter>` 맵, 캐시에 없는 볼트와 갱신 실패는 `Allow` 폴백)를 쓴다. 데몬 기동, HTTP API의 규칙 변경·`exclude_path`, `VaultLoop`의 라운드 시작(`watcher.restart` 직전) 시 `spawn_blocking` 안에서 캐시를 갱신하고, 볼트 해제 마무리 및 `VaultExit::Removed` 시 `spawn_blocking` 안에서 캐시에서 제거한다.
  * **기다리기:** `tokio::select!`는 `biased;`로 순서를 고정한다: 종료 → 로컬 변경 → 재개 → 제외 규칙 변경 요청 → 폴링 요청 → 밀린 기록·우편함 시각 → 스케줄러의 깨어날 시각. 멈춘 시간에서는 여러 시각이 자주 겹치므로 무작위로 고르면 테스트가 흔들린다.
  * **종료:**
    * 기다리는 중이면 곧바로 돌아온다. 폴링 중이면 버린다.
    * 라운드 중이면 그 라운드가 취소 규칙(engineering-rules §5.4)대로 끝나기를 기다리고, 기록한 뒤 돌아온다.
    * 밀린 기록이 있으면 버리고 error 로그를 남긴다. 다음 시작의 첫 라운드가 다시 판정해 기록한다.
  * **로그:**
    * **라운드:** 라운드마다 결과 한 줄(info). 건너뛴 키는 debug이고, 볼트의 건너뛴 키 집합이 바뀔 때만 warn.
    * **장부 폴링(M3-g):** 처음 실패할 때 warn 한 줄, 실패가 이어지는 동안은 debug, 회복하면 info 한 줄이다.
    * **CLI 기본 필터:** `<수준>,object_store=warn`이다. 저장소 클라이언트가 재시도마다 남기는 info를 숨긴다. `RUST_LOG`가 있으면 그것을 쓴다.
* **`run_gc_loop`**(M5, 데몬마다 하나, `shutdown`이 걸릴 때까지):
  * **판의 옵션:** `GcOptions::new(device_name)`에서 `retention_ms`·`grace_ms`·`cooldown_ms`를 일정의 `retention`·`grace`·`interval`로 덮어쓴다(밀리초로, 넘치면 `i64::MAX`). `cooldown_ms`를 덮지 않으면 짧은 `--gc-interval`을 줘도 24시간 쿨다운이 남는다.
  * **조립:** `context.engine.collector()`, `GcControl { cancel: shutdown, clock }`.
  * **정기 판:** 기동 뒤 `first_delay`가 지나면 `Scheduled` 판을 돈다. 판이 끝나면 `next_gc_delay`로 다음 시각을 잡는다. 강제 판 뒤에도 같다. 쿨다운은 원격 임대가 정하므로 재시작해도 하루 한 번이 지켜진다.
  * **결재 우편함:** 판 사이에 `mailbox_interval`마다 `pending_gc_approvals`를 읽고 오래된 것부터 처리한다.
    * 그 볼트(`engine.index.get_vault`)가 없거나 원격이 `context.remote`와 다르면 건드리지 않는다. 같은 이름의 볼트가 다른 버킷에 있을 수 있다(V8과 같은 이유). warn 로그는 이슈마다 한 번이고, 요청은 남는다(데몬이 다시 시작할 때 지워진다).
    * `empty_trash(device_name, vault_id)`가 `Emptied`면 `complete_gc_approval`을 부르고 `poll_requests.request(vault_id)`로 그 볼트의 라운드가 휴지통을 다시 재게 한다.
    * `Cancelled`면(종료) 우편함 처리를 멈춘다.
    * 실패(`empty_trash` 오류, `complete_gc_approval` 오류)하면 요청을 남기고 warn 로그 뒤 다음 요청으로 넘어간다. 한 볼트의 실패가 다른 볼트의 결재를 막지 않는다.
    * 다 돈 뒤 `Emptied`가 하나라도 있으면(`removed == 0` 포함) 곧바로 `Forced` 판을 돈다(쿨다운은 건너뛰고 임대와 유예는 지킨다).
    * 실패가 하나라도 있으면 다음 우편함 읽기만 `approval_retry` 뒤로 미룬다. 정기 판 시각은 그대로다.
    * 우편함 읽기 실패는 warn 로그다.
  * **판 도중의 결재:** 판이 끝난 뒤 처리한다. 판을 취소하면 완료 기록 없이 나열 비용만 버리기 때문이다.
  * **시각:** 잠들기는 `tokio::time`이다(멈춘 시간 시험). 다음 판의 목표 시각을 `clock.wall_ms()` 기준으로도 기억한다. `resumed`가 바뀌면 남은 대기를 `max(0, 목표 벽시계 − 지금 벽시계)`로 다시 잡는다. 단조 시계는 절전 중 멈출 수 있어, 매일 잠드는 노트북에서 하루 대기가 며칠로 늘어나지 않게 하려는 것이다.
  * **종료:** 기다리는 중이면 곧바로 돌아온다. 판이나 비우기 도중이면 같은 토큰으로 취소되고(`Stopped(Cancelled)`, `Cancelled`), 임대를 놓기까지 기다려 돌아온다.
  * **로그:** 판의 결과는 GC 실행기가 한 줄 남긴다. 비우기는 볼트와 비운 수 한 줄(info), 실패는 warn이다.
* **`run_daemon`**(감독자):
  * 데몬 잠금을 `lock_wait` 동안 얻는다. 막히면 `AlreadyRunning`, 그 밖의 잠금 오류는 `Lock`. 잠금은 돌아올 때까지 쥔다.
  * **`run_daemon_with_lock`(M4):** 잠금 얻기와 결재 요청 지우기(아래)를 빼고 `run_daemon`과 같다. 호출자가 둘 다 먼저 한다. `run_daemon`은 잠금을 얻고 결재 요청을 지운 뒤 이것을 부른다. `meari daemon`은 HTTP 기동 순서(아래 "HTTP 계층과 조립") 때문에 이것을 쓴다. 이 함수는 잠금을 놓지 않는다.
    * 결재 요청을 HTTP 서비스보다 먼저 지워야, 기동 직후 API로 들어온 결재가 지워지지 않는다.
    * 빌린 잠금(`&LockGuard`)을 담은 future라 `spawn`하지 않고, 호출자의 태스크에서 HTTP 서비스와 함께 기다린다.
  * `clear_approval_requests`로 꺼져 있던 사이의 결재 요청을 지우고 개수를 로그로 남긴다. 실패하면 `Index`.
  * **볼트 띄우기:** 등록된 볼트마다 `run_vault`를 띄운다. `mailbox_interval`마다 볼트 목록을 다시 읽어 새 볼트를 띄운다(목록 읽기 실패는 경고 로그).
    * 등록된 원격이 `context.remote`와 다른 볼트(V8)는 루프를 띄우지 않는다. 처음 볼 때 `RemoteMismatch` 오류 문구로 `record_round(Failed)`를 한 번 남긴다. 원격 설정은 데몬이 사는 동안 바뀌지 않으므로, 루프를 띄워 다른 버킷에 폴링하지 않는다.
    * 종료 신호 없이 끝난 루프(패닉 등)는 error 로그를 남기고, 다음 목록 읽기에서 다시 띄운다.
  * 같은 주기에 벽시계와 단조 시계의 경과를 비교해 `resumed_from_sleep`이면 모든 루프에 재개를 알린다(M5: GC 루프 포함).
  * **GC 루프 (M5):** `config.gc`가 `Some`이면 `run_gc_loop`를 하나 띄운다(`SystemGcClock`). 볼트 루프와 따로 관리한다(볼트 표에 넣지 않으므로 "등록되지 않은 볼트의 태스크" 오류 로그가 나지 않는다). 종료 신호 없이 끝나면 error 로그를 남긴다. 종료 때 볼트 루프와 같이 `shutdown_grace` 안에서 기다린다.
  * `shutdown`이 걸리면 루프들이 끝나기를 `shutdown_grace`까지 기다리고 돌아온다. 쉬고 있는 루프만 있으면 곧바로 돌아온다. 넘으면 경고 로그 뒤 `Ok`이고, 도는 `spawn_blocking`은 기다리지 않는다. 호출자(CLI)는 `run_daemon`이 돌아오면 런타임을 `shutdown_background`로 닫고 끝낸다.
* **조립(M3-e):** `inbox`와 `engine.index`는 같은 `Arc<SqliteStateIndex>`다. 모든 볼트가 DB 연결 하나를 나눠 쓴다. HTTP 계층은 연결을 따로 연다(아래).
* **`resumed_from_sleep`:** 벽시계 경과가 단조 시계 경과보다 `gap` 넘게 길면 참이다. 벽시계가 뒤로 갔으면(`None`) 거짓이다.

### HTTP 계층과 조립 (M4)
`meari daemon`이 감독자와 HTTP 서버를 한 프로세스에서 조립하는 규칙이다. 요청 검사·경로·DTO는 [frontend/interface.md](../frontend/interface.md)다.

* **기동 순서 (반드시):**
  1. **데몬 잠금:** `lock_daemon`. 막히면 "이미 실행 중"으로 종료 코드 1이다. 첫 데몬의 `http.json`을 건드리지 않는다.
  2. **남은 발견 파일 지우기:** 잠금을 얻었으므로 지금 있는 `http.json`은 강제 종료된 옛 데몬의 것이다. 바로 지운다(없으면 그대로). 지우지 못하면 종료 코드 1이다. 이 단계가 없으면 클라이언트가 남은 파일과 "잠금 쥠"을 보고, 다른 프로세스가 차지했을 수 있는 옛 포트로 토큰을 보낸다.
  3. **결재 요청 지우기:** `clear_approval_requests`(지운 개수를 로그로). 실패하면 종료 코드 1이다.
  4. **토큰 준비:** `api.token`을 읽거나 만든다(data-spec §5). 권한이 넓으면(Unix) 시작을 거부한다.
  5. **포트 바인딩:** `127.0.0.1:<--http-port>`. 실패하면 종료 코드 1이다.
  6. **발견 파일:** `http.json`을 임시 파일에 쓰고 이름을 바꾼다. 실패하면 종료 코드 1이다.
  7. **시작:** HTTP 서비스와 `run_daemon_with_lock`(1의 가드)을 같은 태스크에서 같이 기다린다.
  * 2~6이 실패하면 발견 파일을 남기지 않고 돌아오며, 잠금은 가드가 놓여 풀린다.
* **종료 순서:**
  1. 신호(Ctrl+C 등) 또는 `POST /api/v1/shutdown`이 같은 종료 토큰을 건다. 이때부터 `shutdown`을 뺀 모든 쓰기 요청(POST·DELETE)은 `503 unavailable`이다.
  2. HTTP 서버는 새 연결을 받지 않는다(axum 우아한 종료). 진행 중인 복원 작업은 커밋 전이면 `Cancelled`로 끝나고, 커밋 중이면 끝까지 간다(§7 5번).
  3. HTTP 우아한 종료, 작업 추적기(복원), 볼트 루프를 **`shutdown_grace`(30초) 하나로** 같이 기다린다. axum의 우아한 종료는 진행 중인 요청을 기한 없이 기다리므로 이 유예로 묶는다. 넘으면 경고 로그를 남기고 남은 것을 버린다. **이 유예 동안에도 `http.json`을 지우기 전까지는 리스너 소켓 복제 가드로 해당 포트 점유를 유지해 다른 프로세스에 포트가 재할당되는 일을 막는다.**
  4. `http.json`을 지운 뒤 포트 점유 가드와 데몬 잠금을 놓는다. 잠금을 쥐고 있으므로 이 파일은 이 데몬의 것이다. 지우기 실패는 경고 로그다(다음 클라이언트가 풀린 잠금으로 "꺼짐"을 안다).
  5. Unix에서는 `http.json`도 `0o600`으로 생성하며, 발견 절차(`discover`)는 그룹·타인 쓰기 권한(`0o022`)이 열린 `http.json`을 거부한다. 기동 시와 `meari setup` 저장 전에는 등록된 모든 볼트와 상태 폴더의 중첩(`state_outside_vault`)을 재검사한다.
* **DB 연결:** HTTP 계층은 `state.db`에 연결을 하나 따로 연다(`SqliteStateIndex::open`). 볼트 루프의 큰 `apply_batch` 뒤에 API 읽기가 줄 서지 않게 하려는 것이다. 쓰기(결재 요청, 확인, 볼트 등록)는 `IMMEDIATE` 트랜잭션과 `busy_timeout`으로 데몬의 쓰기와 줄을 선다(§2 6번).
  * 블로킹 DB 호출은 `spawn_blocking`으로 부른다.
* **엔진:** 휴지통 목록·복원(§7)은 `context.engine`을 쓴다. 기기 이름과 원격은 `context.device_name`·`context.remote`다.
* **복원 작업:** 처리기는 복원을 데몬의 작업 추적기(`tokio_util::task::TaskTracker`)에 띄우고 결과를 기다린다. 취소 토큰은 데몬의 종료 토큰이다. 클라이언트가 끊겨도 작업은 끝까지 간다. 끝나고 `restored`가 하나라도 있으면 `context.poll_requests.request(vault_id)`.
* **볼트 연결:** `POST /api/v1/vaults`로 등록한 볼트는 감독자가 다음 목록 읽기(`mailbox_interval`)에 띄운다. 감독자를 따로 부르지 않는다.
* **볼트 해제 (M6):** `DELETE /api/v1/vaults/{id}` 처리기는 해제를 감독자에게 맡기고 결과를 기다린다(아래 "볼트 해제"). 처리기가 DB 행을 직접 지우지 않는다.
* **휴지통 장부 읽기:** 휴지통 목록과 복원은 요청마다 장부 전체를 읽는다. HTTP 계층은 이 둘을 한 번에 하나만 돌린다(세마포어 1, 나머지는 줄을 선다). 동시 요청이 겹쳐 최대 메모리가 장부 크기의 배수로 늘지 않게 하려는 것이다.
* **Setup-only 모드(`--allow-setup`)와 1회 활성화:**
  * 기본 `meari daemon`은 필수 원격·기기 설정이 누락되면 종료 코드 1로 즉시 실패한다(무인 서비스의 조용한 정지 방지).
  * `meari daemon --allow-setup`은 파싱·권한 오류(`config.toml`·`credentials`), 환경변수 키 쌍 일부 누락(`Incomplete`), 이미 주어진 값의 형식 오류(잘못된 `device_name`, 잘못된 `endpoint`, 비루프백 평문 HTTP)가 없을 때만, 필수 4항목(`device_name`, `endpoint`, `bucket`, `credentials`) 중 하나 이상이 비어 있으면 Setup-only 모드로 기동한다. 형식·권한·부분 키 오류가 있으면 `--allow-setup`이어도 종료 코드 1로 거부한다.
  * Setup-only 모드에서도 기동 순서 1~6(데몬 잠금 → 남은 `http.json` 삭제 → 결재 요청 정리 → `api.token` → 포트 바인딩 → `http.json` 발행)은 동일하다. 감독자 태스크는 `shutdown` 또는 웹 `POST /settings`의 1회 활성화 신호(`oneshot`)를 기다렸다가, 활성화 신호를 받으면 저장 뒤 다시 해석한 유효 설정(`RemoteSettings`)으로 조립된 `DaemonContext`를 받아 같은 태스크에서 `run_daemon_with_lock`으로 진입한다.
  * Active 상태에서 `/settings`를 다시 저장할 때는 `config.toml`·`credentials`만 원자적으로 갱신하고 실행 중인 `DaemonContext`는 바꾸지 않는다(V8 단일 원격 불변식 유지).
* **로그:** 요청마다 info 로그를 남기지 않는다(상태 조회가 5초마다 온다). 오류 응답(5xx)과 거부(401·403)는 debug, 기동·종료와 바인딩 주소는 info다. 요청은 메서드와 경로만 남기고 쿼리 문자열은 남기지 않는다(`/login?code=`). 토큰·세션 id·코드는 남기지 않는다(engineering-rules §5.1).

### 기본값
M6부터 "바꾸는 곳"의 인자는 상태 폴더의 `config.toml`로도 바꾼다. 우선순위는 키마다 인자 > 환경 변수 > 설정 파일 > 기본값이다(data-spec §5, plans/M6.md Y4~Y6). 데몬은 기동 때 한 번만 읽는다.

| 항목 | 기본값 | 바꾸는 곳 |
|---|---|---|
| 모아치기 | 마지막 이벤트 뒤 2초 조용하면, 첫 이벤트 뒤 늦어도 30초(결재 없는 보류 중에는 30초 상한 없이 조용해질 때까지 대기) | `--debounce` |
| 장부 폴링 | 15초. `HEAD` 하나의 시간 제한 10초. 실패하면 간격을 두 배씩, 최대 5분 | `--poll-interval` |
| 안전 스캔 | 15분(감시를 걸지 못한 볼트는 1분) | |
| 곧 다시 시도 (일시적 건너뛰기) | 30초부터 두 배씩, 최대 5분 | |
| 일시 오류 재시도 | 5초부터 두 배씩, 최대 5분 | |
| 볼트 잠금 바쁨 | 5초 고정 | |
| 볼트별 설정 오류 재확인 | 10분 | |
| 보류 중 다시 판정 | 최소 30초 간격(로컬 변경은 조용해질 때까지 대기, 안전 스캔이 상한) | |
| 안전 기준치 | 한 라운드 생성 2,000개, 올리기 2 GiB, 삭제 200개 초과 시 보류 | `config.toml` `[safety]` |
| 미룬 키 대기 | 30초부터 두 배씩 최대 5분, 그 경로의 마지막 이벤트 뒤 30초와 둘 중 늦은 쪽 | |
| 우편함 읽기 | 5초 | |
| 배타 잠금 얻기 | 막히면 1초 동안 다시 시도 | |
| 절전 재개 판단 | 벽시계 경과가 단조 시계 경과보다 10초 넘게 길 때 | |
| 전송 허가 | 전체 8, 큰 파일(8 MiB 이상) 2 | |
| 종료 유예 | 30초(볼트 루프, HTTP 요청, 복원 작업을 같이 기다림) | |
| 볼트 해제 대기 (M6) | 그 볼트 루프가 멈추기를 30초 기다림(넘으면 해제 실패) | |
| 휴지통 한도 (M5) | 1,000개 또는 1 GiB(넘으면 `trash_threshold` 이슈) | `--trash-limit-entries`, `--trash-limit-size` |
| 로그 파일 (M5) | `--log-file`이 있으면 10 MiB를 넘을 때 회전, 옛 파일 셋(`.1`~`.3`) | `--log-max-size`(1 KiB 이상, `--log-file`과 함께만) |
| GC 일정 (M5) | 기동 뒤 5분에 첫 시도, 그 뒤 판의 결과에 따라(§8 "일정"). 결재 우편함 5초, 비우기 실패 뒤 1분 | `--gc-interval` 등(§8 "기본값") |
| HTTP 포트 (M4) | 47700, `127.0.0.1`만 | `--http-port` |
| 로그인 코드 (M4) | 60초 한 번, 최대 16개 | |
| 화면 세션 (M4) | 유휴 30분, 최대 12시간, 최대 16개 | |

### 트리거와 라운드
1. **트리거:** 거른 로컬 이벤트, 폴링 ETag가 "본 ETag"와 다름, 결재 요청, 밖에서 풀린 보류, 미룬 키 만료, 안전 스캔, 재시도 시각. 모두 같은 전체 라운드를 부른다(증분 스캔 없음).
2. **한 번에 하나:** 볼트 하나의 라운드는 한 번에 하나다. 도는 동안 온 트리거는 표시만 해 두고, 끝나면 한 번 더 돈다.
3. **"본 ETag":** 마지막으로 `Completed` 또는 `NeedsApproval`로 끝난 라운드의 `final_etag`다. 오류로 끝나면 바꾸지 않는다. 폴링은 인덱스의 `last_etag`가 아니라 이것과 비교한다. 판정 보류 키 때문에 `last_etag`가 오르지 않아도 폴링마다 라운드를 돌지 않게 하려는 것이다.
4. **곧 다시 시도:** 라운드가 `ChangedBeforeApply`·`Io`·`Undecidable`·`Unreadable`·`Cancelled`로 키를 건너뛰었으면 재시도 시각을 잡는다. 잠긴 파일은 잠금이 풀려도 이벤트가 오지 않으므로 이것이 파일 잠금 재시도다.
5. **미룬 키:** 라운드가 `FileChangedDuringUpload { key }`로 끝나면 그 키를 미루고 곧바로 다시 돈다. 같은 키가 다시 미뤄지면 대기 시간을 늘린다. 만료 시각은 깨어날 시각에 들어간다.
   * 그 키나 그 하위 경로의 로컬 이벤트는 로컬 변경 트리거가 되지 않고 "마지막 이벤트" 시각만 늦춘다. 1초마다 덧붙는 로그 파일이 30초마다 라운드를 부르지 않게 하려는 것이다.
   * 미룬 직후의 다시 돌기는 `Retry` 트리거다.
   * 만료되면 `DeferralExpired`로 한 번 돈다.
   * `Completed`로 끝난 라운드 뒤에는 지금 미뤄져 있지 않은 키의 대기 시간 기록을 지운다.
6. **스케줄러의 세부 규칙 (M3-c 계약 테스트로 고정):**
   * **우선순위:** 할 일이 겹치면 라운드가 폴링보다 먼저다. 라운드는 장부를 읽으므로 폴링과 안전 스캔을 겸한다. 라운드가 끝나면(결과와 상관없이) 다음 폴링과 안전 스캔 시각을 그 시점부터 다시 센다.
   * **라운드가 싣는 것:** `Run`은 그때 표시된 트리거를 모두 싣고 비운다. 모아치기가 아직 끝나지 않은 로컬 변경도 싣는다(전체 스캔이 어차피 본다). 안전 스캔·미룬 키 만료·재시도는 시각이 된 것만 싣는다. 잡혀 있던 재시도는 그 라운드가 대신하므로 지운다(라운드가 다시 실패하면 새로 잡는다).
   * **오류 대기:** 오류(일시·볼트 설정·잠금 바쁨) 뒤 재시도 시각 전에는 로컬 변경·원격 변경·안전 스캔·미룬 키 만료가 라운드를 시작하지 않는다. 그 트리거들은 재시도 라운드에 함께 실린다. 폴링은 오류 대기와 상관없이 계속한다. "곧 다시 시도"와 미룬 직후의 다시 돌기는 오류 대기가 아니다(다른 트리거를 막지 않는다).
   * **대기 시간 진행:** 일시 오류는 5초부터 두 배씩(최대 5분), 곧 다시 시도는 30초부터 두 배씩(최대 5분) 늘어난다. 볼트 설정 오류는 10분 고정이고 일시 오류의 진행을 바꾸지 않는다. `Completed`·`NeedsApproval`은 일시 오류의 진행을 처음으로 되돌린다. 곧 다시 시도는 `retry_soon`이 거짓인 `Completed`에서 처음으로 돌아간다.
   * **결재:** 새 결재(처음 보는 토큰)와 밖에서 풀린 보류는 오류 대기와 보류 간격을 건너뛰고 곧바로 라운드를 부른다. 같은 토큰이 다시 오면 새 트리거가 아니다(우편함이 5초마다 같은 요청을 보여 줘도 라운드가 몰리지 않는다). 걸린 결재 토큰은 그 뒤 모든 라운드의 `accept_token`이 된다. `Completed`나 다른 토큰의 `NeedsApproval`로 끝나면 지운다. 밖에서 풀린 보류(`hold_released`)도 지운다(그 이슈는 이미 닫혔다). 지울 때는 아직 돌지 않은 결재 트리거도 함께 지운다. 라운드가 도는 중에 도착한 결재가 지난 토큰으로 라운드를 부르지 않게 하려는 것이다.
   * **제외 규칙 변경 (`exclusions_changed`, M7):** `Trigger::ExclusionsChanged`를 표시한다. `round_due_at`에서 `Startup`·`Approval`·`HoldReleased`와 마찬가지로 **`hold_replan_min`(30초)과 `error_retry_at`을 우회해 즉시 `now`를 반환**한다(사용자가 규칙을 바꿔 재판정을 요청했으므로 즉시 1회 실행; 계속 실패하면 오류 대기가 다시 잡힌다). 라운드가 도는 도중에 받은 표시도 유지되어 끝나면 바로 한 라운드 더 돈다.
   * **보류:** 보류 중에는 결재와 밖에서 풀림·제외 규칙 변경을 뺀 트리거가 마지막 판정 라운드가 끝난 뒤 30초가 지나야 라운드를 부른다. 또한 결재가 걸려 있지 않은 보류 중에는 로컬 변경에 `debounce_max`(30초) 상한을 적용하지 않고 마지막 이벤트 뒤 `debounce_quiet`(기본 2초) 동안 조용해질 때까지 기다린다(대량 복사 도중 30초마다 중간 재판정·이슈 대체를 반복하지 않기 위함이며, 계속 쓰기가 이어져도 안전 스캔이 상한 역할을 한다). 결재가 걸려 있으면 그 라운드는 다시 판정이 아니라 결재 실행이므로 이 간격과 보류 모아치기를 적용하지 않는다(오류 대기는 적용한다).
   * **폴링 결과:** 첫 라운드가 `Completed`·`NeedsApproval`로 끝나기 전에는 폴링 결과로 라운드를 부르지 않는다("본 ETag"가 아직 없다).
     * `Found(etag)`가 본 ETag와 다르면 원격 변경이다.
     * `Missing`은 본 ETag가 있을 때만 원격 변경이다.
     * `Failed`는 폴링 간격을 두 배로 늘린다(최대 5분). 폴링이 성공하거나, 라운드가 `Completed`·`NeedsApproval`로 끝나면(장부를 읽었다) 되돌린다.
   * **잠금 바쁨:** 5초 뒤 재시도. 다른 재시도 간격은 바꾸지 않는다.
   * **취소:** `Failed(Cancelled)`는 재시도를 잡지 않는다(종료 중).
   * **재개:** `resumed`는 폴링을 곧바로 할 일로 만들고, 걸린 재시도를 지금으로 당기며, 일시 오류·폴링·곧 다시 시도의 대기 시간을 처음 값으로 되돌린다.
   * **감시:** `set_watching(false)`면 안전 스캔 간격이 1분, `true`면 15분이다.
   * **폴링 요청(`poll_now`, M4):** "폴링 요청" 표시를 단다. 표시가 있으면 `next_action`은 폴링을 곧바로 할 일로 본다. 폴링 간격과 폴링 실패 대기를 건너뛰지만, 대기 시간의 진행(폴링·일시 오류·곧 다시 시도)은 바꾸지 않는다(`resumed`와 다른 점).
     * **표시를 지우는 것:** 그 뒤에 시작한 라운드(`next_action`이 `Run`을 냄)와 끝난 폴링(`poll_finished`)이다. 요청은 복원 커밋이 끝난 뒤에 오므로, 그 뒤 시작한 라운드나 폴링은 새 장부를 본다.
     * **라운드 중에 받으면:** 그 라운드는 표시를 지우지 않는다(라운드가 커밋 전 장부를 읽었을 수 있다). 라운드가 끝나 폴링 시각을 다시 세도 표시가 남아, 라운드 뒤 곧바로 폴링한다. 라운드가 이미 새 장부를 읽었으면 그 폴링은 "본 ETag"와 같아 라운드를 부르지 않는다.
     * **우선순위:** 할 일이 겹치면 지금처럼 라운드가 폴링보다 먼저다(라운드가 표시를 지운다).
     * 폴링 결과는 평소와 같이 다룬다. 원격 변경이면 오류 대기·보류 간격·첫 라운드 규칙을 그대로 따른다.

### 오류 분류
분류는 `_` 없는 `match`로 쓴다(새 오류 변형이 생기면 컴파일이 알려 준다).
| 분류 | 오류 | 처리 |
|---|---|---|
| 일시 | 저장소 전송 오류·`Other`(5xx·429 포함)·`NotFound`, `CommitContention`, I/O, 인덱스 백엔드 오류 | 재시도 간격을 늘린다. `last_error` 기록 |
| 잠금 바쁨 | 볼트 잠금을 다른 프로세스(CLI)가 쥠 | 5초 뒤 다시. 기록하지 않는다 |
| 미룸 | `FileChangedDuringUpload` | 위 5번 |
| 취소 | `Cancelled` | 종료 중이므로 기록하지 않는다 |
| 볼트 설정 | `Unauthorized`, `RemoteMismatch`, 장부 해석 오류, `RootMissing`, 인덱스의 그 밖의 오류(백엔드 오류 제외), 라운드 내부 오류(`RoundError`), 라운드에서 난 `InvalidDeviceName` | 10분마다 다시 확인. `last_error` 기록 |
| 해제됨 (M6) | `VaultNotFound`(엔진·인덱스) | 볼트가 해제됐다. 기록하지 않고, 잠금을 놓고, 루프를 끝낸다(아래 "볼트 해제"의 루프 안전망). CLI `meari sync`는 지금처럼 오류로 끝난다 |
| 데몬 설정 | 기동 때 원격·기기 이름 설정 누락(인자·환경 변수·설정 파일 어디에도 없음), 설정 파일·비밀값 파일 오류(M6, data-spec §5), 기기 이름 규칙 위반(`InvalidDeviceName`) | 데몬을 시작하지 않고 종료 코드 1. 라운드에서 `InvalidDeviceName`이 나오면 볼트 설정으로 다룬다 |

성공하면(`Completed`·`NeedsApproval`) 재시도 간격을 초기화한다.

### 보류와 결재 (§2 7·8번과 함께)
1. **보류:** `NeedsApproval`이면 `record_round(NeedsApproval)`로 기록하고 그 볼트는 `Hold`다. 보류 중에도 트리거가 오면 다시 판정만 한다(결재 토큰 없음, 동기화 대상·원격·인덱스 무변경, 최소 30초 간격. 남은 엔진 임시 파일 정리는 예외). 판정이 바뀌면 §2 7번대로 이슈가 대체된다. 보류는 그 볼트 전체를 멈춘다(다른 기기의 변경도 받지 않는다).
2. **결재:** 우편함이 `pending_approvals`에서 이 볼트의 이슈를 찾으면 그 이슈의 토큰을 `accept_token`으로 곧바로 라운드를 돈다. 결과는 §2 7번대로 기록된다.
   * 끝까지 돌면 이슈가 해결된다.
   * 다른 토큰으로 다시 보류되면 대체된다.
   * 오류면 결재 요청이 남아 다음 시도에 다시 쓴다.
3. **밖에서 풀림:** 메모리에서 보류 중인 볼트의 열린 보류 이슈가 DB에서 사라졌으면(CLI `sync --accept`가 풀었음) 메모리의 보류도 풀고 라운드를 한 번 돈다.
4. **데몬 시작:** `clear_approval_requests`로 꺼져 있던 사이에 남은 결재 요청을 지운다(지운 개수를 로그로 남긴다).

### 감시
* 볼트 루트를 재귀로 감시하고, 심볼릭 링크는 따라가지 않는다(`follow_symlinks(false)`).
* **이벤트 하나 → 변경 목록(`event_changes`):** 이벤트의 경로마다 하나씩, 경로 순서대로.
  * **`None`(경로를 모르는 변경) 하나:** 감시 오류(`Err`), `Flag::Rescan`(이벤트 넘침), 경로가 없는 이벤트(접근 이벤트 제외).
  * **버리는 이벤트(빈 목록):** 접근 이벤트(`EventKind::Access`. Linux의 `OPEN`·`CLOSE_NOWRITE` 등). 단 쓰기를 마친 닫힘(`Access(Close(Write))`)은 쓰기가 끝났다는 신호라 버리지 않는다.
  * **경로마다:**
    * 볼트 루트 자체면 `None`(루트가 지워지거나 이름이 바뀜).
    * 볼트 루트 밖이면 버린다(밖으로 옮긴 이름 바꾸기의 반대쪽 등).
    * 루트 기준 구성 요소 중 하나라도 UTF-8이 아니면 버린다(스캔도 동기화하지 못하는 이름이다).
    * 구성 요소 중 하나라도 `PathFilter`가 거르면 버린다. 조상은 폴더로, 마지막 구성 요소는 지금 있으면 그 종류(`symlink_metadata`)로, 없으면 파일로 판단한다. 표식 파일 목록은 비운다. 그래서 표식으로만 걸러지는 폴더(예: `pyvenv.cfg`가 든 폴더)의 이벤트는 라운드를 한 번 부르고, 스캔이 거른다.
    * 반영 중인 임시 파일(이름이 `.meari-`로 시작하고 `.tmp`로 끝남)은 필터와 상관없이 버린다.
    * 그 밖에는 `Some(EntryKey)`(조상을 `/`로 이은 `parent_dir`과 마지막 이름).
* **콜백과 거르기 스레드:** `notify` 콜백은 원시 이벤트를 넘기기만 하고, 거르기(파일 시스템 조회 포함)는 볼트별 스레드가 한다. Windows의 이벤트 버퍼는 콜백이 길수록 넘치기 쉽다. `notify` 9.0은 넘치면 `Rescan`을 내고 계속 감시하며(경로를 모르는 변경이 되어 라운드와 감시 다시 걸기를 부른다), 8.2는 감시를 조용히 해제했다.
* **Linux의 새 폴더:** 감시를 건 뒤 새로 만든 폴더는 그 폴더의 생성 이벤트를 받은 뒤에야 감시된다. 그래서 새 폴더를 만들고 곧바로 그 안에 쓴 파일의 이벤트는 오지 않을 수 있다. 폴더 이벤트가 라운드를 부르고 라운드는 전체 스캔이므로 결과는 맞다.
* **다시 걸기:** 안전 스캔마다, 그리고 `RootMissing`에서 회복할 때 감시를 다시 건다. Windows `notify`는 알 수 없는 오류나 감시 폴더 삭제에서 조용히 감시를 해제한다.
* **감시 실패:** 감시를 걸지 못하면 `set_watch_error`로 기록하고 그 볼트는 1분마다 안전 스캔한다. 다시 걸리면 지운다.

### 잠금
* **데몬 잠금:** `locks/.daemon.lock`은 데몬이 사는 동안 쥔다. 같은 상태 폴더에 데몬은 하나다. M4부터 `http.json`을 지울 때까지 쥔다(위 "HTTP 계층과 조립").
* **트레이 잠금(M4):** `locks/.tray.lock`은 트레이가 사는 동안 쥔다. 막히면 두 번째 트레이는 조용히 끝난다.
* **볼트 잠금:** `locks/<vault_id>.lock`은 라운드 동안만 쥔다. 라운드 사이에는 CLI `sync`가 돌 수 있다.
* **잠겨 있는지 보기**(`meari status`, `inbox approve`): 아무것도 만들지 않는다. 파일이 없으면 "안 잠김"이고, 있으면 읽기 전용으로 열어 `try_lock_shared`로 본다.
* **배타 잠금 얻기**(데몬 시작, 라운드, CLI `sync`): 막히면 최대 1초 동안 짧게 다시 시도한 뒤 실패한다. 보기 쪽의 순간적인 공유 잠금과 부딪혀 오판하지 않게 하려는 것이다.

### 볼트 해제 (M6)
이 기기의 볼트 등록을 지우는 규칙이다. 로컬 폴더의 파일과 원격 장부·블롭은 건드리지 않는다. 결정 근거는 plans/M6.md Y2·Y3와 그 어드바이저 검토다. HTTP 경로와 CLI는 [frontend/interface.md](../frontend/interface.md) §5②.
* **누가 지우나:** 데몬이 켜져 있으면 감독자만 지운다. 데몬 몰래 행을 지우면 돌던 루프가 없는 볼트로 계속 실패하기 때문이다. 데몬이 꺼져 있으면 CLI가 아래 4번을 직접 한다.
* **감독자 순서:** 감독자의 `select!` 루프는 해제를 기다리며 막히지 않는다. 해제 요청은 응답 통로와 함께 오고, 대기와 정리는 상태와 별도 작업으로 나눈다.
  1. 그 볼트를 "해제 중"으로 표시한다. 표시된 볼트는 목록 다시 읽기가 띄우지 않는다. 같은 볼트의 해제가 이미 진행 중이면 새 요청은 실패(`503`)다.
  2. 그 볼트 루프에만 취소를 건다. 볼트 루프마다 데몬 종료 토큰의 자식 토큰을 둔다. 루프는 데몬 종료와 같은 안전 지점에서 멈춘다(받던 파일은 중간에 멈추고 그 임시 파일을 지운다, M3-g). 루프가 없는 볼트(원격이 다른 볼트, 등록 직후 아직 띄우지 않은 볼트)는 4번으로 바로 간다.
  3. 루프의 끝은 평소처럼 작업 집합에서 거둔다. 해제로 끝난 루프는 "종료 전에 끝남" 오류 로그를 남기지 않는다.
     * 해제 대기(30초) 안에 끝나지 않으면 해제는 실패(`503`)다.
     * 취소는 되돌릴 수 없으므로 그 루프는 결국 끝난다. 실제로 거둘 때까지 그 볼트는 "도는 중"으로 남아 중복 루프가 뜨지 않는다. 거둔 뒤에는 행이 남아 있으므로 다음 목록 읽기가 새 루프를 띄워 복구한다.
  4. 별도 작업에서 아래를 차례로 한다.
     * 볼트 잠금을 얻는다(위 "잠금"의 배타 잠금 규칙).
     * 볼트 폴더에 남은 엔진 임시 파일(`.meari-*.tmp`)을 지운다. 해제 뒤에는 다음 라운드가 없으므로 여기서 해야 한다. 해싱하는 스캔을 쓰지 않고 이름만 훑으며, 폴더가 없으면 건너뛴다. `remove_vault` 직전에 해당 볼트의 `(filter_preset, list_exclusions)`로 라운드와 동일한 볼트 필터를 구성해 쓰므로 `filter_preset = false` 볼트의 `.git`·`node_modules` 안 임시 파일도 누락 없이 지우고, 디렉터리 `read_dir` 전에 표식 없는 필터를 먼저 평가한다(M7).
     * `remove_vault`로 행을 지운다.
     * 잠금이 바쁘거나(예: 바깥 `meari sync`) 데몬이 종료 중이면 행을 지우지 않고 실패(`503`)다. 잠금 파일(`locks/<id>.lock`)은 지우지 않는다(data-spec §5).
  5. 표시를 풀고, 원격이 다른 볼트로 기억해 둔 것도 지운 뒤 응답한다. 행을 지우기 전까지는 같은 id의 연결 요청이 `409 vault_conflict`다.
* **루프 안전망:** 볼트 루프는 라운드가 `VaultNotFound`로 끝나거나, 라운드 결과 기록(`record_round`)이 `VaultNotFound`로 실패하면 잠금을 놓고 다시 시도하지 않고 끝난다(위 "오류 분류"의 해제됨). 데몬이 꺼진 줄 알고 CLI가 지우는 사이 데몬이 뜬 경우 등이다.
* **GC:** GC는 원격 장부를 나열하므로 해제와 상관없다. 휴지통 비우기 결재는 이슈 행과 함께 지워진다. 해제와 겹친 휴지통 비우기가 결재를 마무리하다 `IssueNotFound`를 받으면, 끝난 것으로 치고 경고와 1분 지연을 두지 않는다.
* **다시 연결:** 같은 폴더를 다시 연결하면 Base가 빈 처음 연결이다. 같은 내용은 그대로 두고, 다른 내용은 충돌 사본으로 나눈다(§5).

### 종료와 시간
* **종료:** [engineering-rules.md](../../engineering-rules.md) §5.4의 순서를 따른다. 받는 신호는 다음과 같다.
  * Windows: Ctrl+C·Ctrl+Break, 창 닫기·로그오프·시스템 종료. 마지막 셋은 OS 유예가 짧아 비정상 종료 안전성에 기댄다.
  * Linux: SIGINT·SIGTERM.
* **잠들기:** 스케줄러가 낸 깨어날 시각으로 `sleep_until`한다. 몰아서 깨우는 `interval`은 쓰지 않는다.
* **절전 재개:** 벽시계와 단조 시계의 차이가 갑자기 벌어지면 재개로 보고, 재시도 간격을 초기화한 뒤 바로 폴링한다.
* **로그:** 건너뛴 키는 디버그 수준으로만 남기고, 볼트의 건너뛴 키 집합이 바뀔 때만 경고한다.

### 로그 파일 (M5)
`meari daemon --log-file <경로>`의 파일은 크기로 회전한다. 쓰는 쪽은 데몬 하나뿐이다(트레이는 `<상태 폴더>/daemon.log`를 넘긴다). 결정 근거는 plans/M5.md X6과 "M5-f 설계" 1.
```rust
// meari::log_file (crates/meari)
pub struct RotatingLog { /* Mutex 안의 경로, 열린 파일, 지금 크기, 다음 회전 시도 크기 */ }
impl RotatingLog {
    pub const KEEP: usize = 3;                                       // <경로>.1 ~ .3
    pub fn open(path: &Path, max_bytes: u64) -> io::Result<Self>;   // 0이면 InvalidInput. 덧붙여 연다
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for RotatingLog;   // 사건 하나 = make_writer 한 번
```
* **회전 시점:** 사건을 쓰기 전에 지금 크기가 다음 회전 시도 크기 이상이면 회전한다. 열 때 다음 시도 크기는 `max_bytes`다(기동 때 이미 넘은 파일은 첫 사건에서 회전). 사건은 회전 뒤 새 파일에 쓰고 나누지 않는다(마지막 사건만큼 한도를 넘을 수 있다).
* **이름:** 회전 파일은 파일 이름 끝에 붙인다: `daemon.log.1`(가장 최근)~`.3`, 옮기는 중의 `daemon.log.rotating`.
* **순서:**
  1. 열린 파일을 닫는다.
  2. `.rotating`이 남아 있으면(회전 도중 강제 종료) 그것을 먼저 민다(4번과 같다).
  3. 원본을 `.rotating`으로 옮긴다. 실패하면 아무것도 지우거나 밀지 않는다.
  4. `.3`을 지우고 `.2 → .3`, `.1 → .2`, `.rotating → .1`로 민다(없는 파일은 건너뜀). 중간에 실패하면 `.rotating`을 원본 이름으로 되돌린다.
  5. 새 원본을 만든다.
* **실패:** 회전이 실패하면 원본을 다시 덧붙여 열고 계속 쓴다(사건을 잃지 않음).
  * 다시 연 파일의 실제 크기가 `max_bytes` 이상이면 다음 시도는 `크기 + min(1 MiB, max_bytes)`, 아래면 `max_bytes`다. 줄마다 다시 시도하지 않는다.
  * 다시 열기까지 실패하면 그 사건만 버리고(`io::Error`) 다음 사건에서 다시 연다.
  * 실패는 stderr에 한 줄 남긴다(로그 자신에게 쓰지 않는다).
* 독이 든 `Mutex`는 `PoisonError::into_inner`로 계속 쓴다.

---

## 7. 휴지통 복원 (M4)

원격 장부의 휴지통 항목을 다시 `entries`로 되살린다. 블롭은 복사하지 않고 그대로 쓴다. 웹 API(frontend §6③④)와 CLI `meari trash list|restore`가 같은 엔진 함수를 부른다. 타입은 `meari-engine::restore`에 두고 M4-a 계약 테스트로 고정한다.

### 입출력 모양
```rust
/// 휴지통 항목 하나를 가리킨다 (data-spec §4② 식별자)
pub struct TrashRef { pub original_parent: String, pub original_name: String, pub deleted_at_ms: i64 }

pub struct RestoreOptions {
    pub device_name: String,              // 장부 writer_device. 라운드와 같은 검사
    pub remote: RemoteIdentity,           // 이번 실행의 설정. 등록 값과 다르면 오류
}

pub enum RestoreStatus {
    Restored { key: EntryKey },           // 되살린 키 (원래 이름 또는 (restored) 사본 이름)
    AlreadyPresent { key: EntryKey },     // 같은 내용이 이미 있는 키. 아무것도 바꾸지 않음
    NotFound,                             // 그런 휴지통 항목이 없다 (이미 복원됨 포함)
    PathBlocked { key: EntryKey },        // 막은 조상 키 (파일이거나 대소문자만 다른 이름)
    BlobMissing,                          // 원격에 블롭이 없다
}
pub struct RestoreItem { pub target: TrashRef, pub status: RestoreStatus }

pub struct RestoreReport {
    pub items: Vec<RestoreItem>,          // 요청 순서와 같다
    pub final_etag: Option<ETag>,         // 커밋했으면 그 장부의 ETag, 커밋하지 않았으면 None
}

pub struct TrashListing {
    pub entries: Vec<TrashEntry>,         // 최근에 지운 것부터 (deleted_at_ms 내림차순, 같으면 원래 위치 오름차순)
    pub etag: Option<ETag>,               // 읽은 장부의 ETag. 장부가 없으면 None
}

/// EngineError와 따로 둔다. EngineError에 변형을 더하면 daemon::outcome::classify 계약이 바뀐다
pub enum RestoreError {
    InvalidDeviceName { name: String, problem: NameProblem },
    VaultNotFound(String),
    RemoteMismatch { registered: RemoteIdentity, configured: RemoteIdentity },
    Storage(StorageError),                // 커밋 결과를 모를 수도 있다 (아래 5번)
    Codec(CodecError),
    Index(IndexError),
    CommitContention { attempts: u32 },   // 412 재판정 3회 초과
    Cancelled,                            // 커밋 전 취소. 원격 무변경
}

/// 순수 판정 (아래 4번). 저장소 없이 계약 테스트로 이름·조상·순서를 고정한다
pub struct RestorePlan {
    pub manifest: Option<VaultManifest>,  // 커밋할 장부. Restored가 없으면 None
    pub items: Vec<RestoreItem>,          // 요청 순서
}
pub fn plan_restore(
    current: &VaultManifest,              // 읽은 장부
    items: &[TrashRef],
    missing_blobs: &BTreeSet<TaggedHash>, // 3번에서 원격에 없다고 확인한 해시
    namer: &dyn ConflictNamer,
    device_name: &str,                    // 새 장부의 writer_device
    now_ms: i64,                          // updated_at_ms = max(now_ms, current.updated_at_ms + 1)
) -> RestorePlan;

impl SyncEngine {
    pub async fn list_trash(&self, vault_id: &str, remote: &RemoteIdentity)
        -> Result<TrashListing, RestoreError>;
    pub async fn restore_from_trash(&self, vault_id: &str, options: &RestoreOptions, items: &[TrashRef],
                                    cancel: &CancellationToken)
        -> Result<RestoreReport, RestoreError>;
}
```

### 규칙
1. **준비:** 기기 이름 검사(`check_name(device_name, NameRules::Windows)`, `restore_from_trash`만) → 볼트 조회(`VaultNotFound`) → 원격 식별자 비교(`RemoteMismatch`). 로컬 루트는 보지 않는다.
2. **장부 읽기:** 장부 `GET`(`MAX_MANIFEST_BYTES`로 자름). 장부가 없으면 휴지통이 빈 것으로 본다. `list_trash`는 빈 목록, `restore_from_trash`는 모든 항목이 `NotFound`이고 커밋하지 않는다.
3. **블롭 확인:** 요청 항목과 맞는 휴지통 항목들의 블롭을 `HEAD`로 확인한다.
   * 같은 해시는 한 번만 확인한다. 동시에 최대 8개다.
   * `NotFound`면 그 해시는 "없음"이다. 그 밖의 오류는 복원 전체를 `Storage`로 끝낸다(아무것도 커밋하지 않음).
   * 다시 판정할 때(5번) 이미 확인한 해시는 다시 묻지 않고, 다시 읽은 장부에서 처음 맞는 항목의 해시만 그때 확인한다.
   * 재사용해도 되는 근거: 블롭은 그 해시를 가리키는 항목이 장부에 남아 있는 동안 지워지지 않는다. M4에는 GC가 없고, M5의 GC도 장부에서 참조를 뺀 커밋 뒤에 다시 읽어 확인한 블롭만 지운다(plans/M4.md "범위 밖"의 M5 메모). 다시 읽은 장부에 그 휴지통 항목이 남아 있으면 블롭도 남아 있다.
4. **판정 (`plan_restore`, 요청 순서대로, 작업 중 장부를 고치며):** 작업 중 장부는 읽은 장부의 `entries`와 `trash` 사본이다. 항목마다 아래를 차례로 본다.
   * **찾기:** 작업 중 휴지통에서 `(original_parent, original_name, deleted_at_ms)`가 같은 첫 항목. 없으면 `NotFound`다. 같은 항목이 요청에 두 번 있으면 두 번째는 `NotFound`다.
   * **블롭:** 3번에서 "없음"이면 `BlobMissing`이다. 작업 중 장부는 바꾸지 않는다.
   * **조상:** `original_parent`의 조상 경로를 위에서부터(`a`, `a/b`, …) 본다. 각 조상의 부모 폴더 안에서 이름을 `to_lowercase()`로 비교해 같은 항목을 찾는다(라운드의 대소문자 충돌 판정과 같은 비교).
     * 정확히 같은 이름의 폴더 하나뿐이면 통과다.
     * 맞는 항목이 없으면 그 조상은 만들 폴더다.
     * 그 밖(파일이 있음, 대소문자만 다른 이름이 있음)이면 `PathBlocked { key }`이다. 작업 중 장부는 바꾸지 않는다.
     * `key`는 막은 조상 가운데 가장 위의 것에서, 정확히 같은 이름의 폴더가 아닌 항목 중 키의 BINARY 순서로 첫 항목이다.
     * 이유: 조상 자리에 폴더를 넣으면 그 파일 항목이 `BTreeMap::insert`로 덮어써져 휴지통 없이 사라지고, 다른 기기는 R11로 그 파일을 지운다. 대소문자만 다른 이름은 Windows가 둘 다 건너뛴다.
   * **자리:** 원래 부모 폴더 안에서 이름을 `to_lowercase()`로 비교해 `original_name`과 같은 항목들을 본다.
     * 없으면 원래 이름이다.
     * 그 가운데 휴지통 항목과 해시가 같은 파일이 있으면 `AlreadyPresent { key }`이다. 그런 파일이 여럿이면 이름의 BINARY 순서로 첫 파일이다. 작업 중 장부는 바꾸지 않는다(휴지통 항목도 남는다).
     * 같은 이름의 **폴더**가 자리에 있으면 사본 이름이 된다(아래). 폴더 항목을 덮어써 그 하위가 고아가 되는 일이 없다.
     * 그 밖에는 사본 이름이다. `ConflictNamer`에 원래 이름, 기기 이름 자리에 `"restored"`, 형제로 원래 부모 폴더의 모든 이름을 넘긴다. 예: `old (restored).pdf`, 그것도 있으면 `old (restored 2).pdf`(대소문자 무시 비교는 namer가 한다).
     * 이유: 대소문자만 다른 원격 키는 Windows가 둘 다 건너뛰므로, 원래 이름으로 넣으면 기존 파일까지 모든 Windows 기기에서 멈춘다.
   * **반영:** 만들 조상 폴더를 부모부터 폴더 항목(`is_dir: true`, 해시 없음, 크기 0)으로 넣고, 파일 항목을 정한 이름으로 넣고, 작업 중 휴지통에서 그 항목 하나를 뺀다. 결과는 `Restored { key }`다.
     * 파일 항목: 휴지통 항목의 해시·크기, `mtime_ns = deleted_at_ms.saturating_mul(1_000_000)`(원래 수정 시각을 모른다).
     * 폴더 항목의 `mtime_ns`도 같은 값이다.
   * 그래서 같은 원래 위치의 서로 다른 항목이 여럿이면, 첫 번째가 원래 이름이 되고 두 번째는 사본 이름이 된다. 두 번째가 첫 번째와 같은 내용이면 `AlreadyPresent`다.
5. **커밋:** `Restored`가 하나도 없으면 커밋하지 않는다(`final_etag: None`). 있으면 작업 중 장부를 **한 번에** 커밋한다.
   * `entries`는 키 순으로 정렬하고, `updated_at_ms = now_ms.max(읽은 장부의 updated_at_ms.saturating_add(1))`, `writer_device = device_name`이다. 휴지통 식별자가 겹치지 않는 근거가 이 단조 증가다(data-spec §4②).
   * `If-Match`는 2번에서 읽은 ETag다.
   * **412:** 장부를 다시 읽어 2번부터(3번의 확인 결과는 재사용) 다시 판정한다. 커밋 시도는 최대 3회, 넘으면 `CommitContention`이다.
   * **결과를 모름(전송 오류·시간 초과·5xx):** 라운드의 커밋 복구(§5 6번)와 같다.
     * 다시 읽은 장부가 이번 호출에서 시도한 장부 중 하나와 같으면 커밋된 것으로 보고 그 시도의 결과를 돌려준다.
     * 다시 읽은 장부의 ETag가 조건으로 쓴 ETag와 같으면(원격이 움직이지 않음) 원래 오류(`Storage`)로 끝낸다. 자동으로 다시 쓰지 않는다(engineering-rules §5.2).
     * 그 밖(다른 쓰기가 끼어듦)이면 412처럼 다시 판정한다.
       * 우리 커밋이 반영된 뒤에 다른 쓰기가 끼어들었다면, 다시 판정에서 이미 되살린 항목은 휴지통에 없으므로 `NotFound`로 보고된다. 유실은 아니고 보고가 틀린 것이다. 호출자는 목록으로 확인할 수 있다.
     * 다시 읽기도 실패하면 `Storage`로 끝낸다. 이때 커밋 결과는 모른다. 호출자는 목록을 다시 읽어 확인하라고 안내한다.
   * `Unauthorized`면 바로 끝낸다.
   * **취소(engineering-rules §5.4):** 커밋 전 구간(장부 읽기, 블롭 확인, 412 뒤 다시 읽기)은 `cancel`과 함께 기다리고, 걸리면 진행 중 요청을 버리고 `Cancelled`로 끝낸다(원격 무변경). 커밋 요청과 결과를 알기 위한 다시 읽기는 끊지 않고, 커밋이 정해진 뒤 취소를 본다. 커밋됐으면 그 결과를 돌려주고, 아니면 다시 판정하지 않고 `Cancelled`다. 데몬은 종료 토큰을, CLI는 취소하지 않는 토큰을 넘긴다.
6. **로컬:** 로컬 파일·인덱스·`last_etag`는 건드리지 않는다. 볼트 잠금도 쥐지 않는다.
   * 복원은 원격 장부만 바꾸는 조건부 커밋이라 다른 기기의 커밋과 다를 것이 없다. 같은 볼트의 라운드는 412가 나면 다시 읽어 판정한다.
   * 잠금을 쥐면 라운드 내내 기다려야 해서 바쁠 때마다 실패한다.
   * 다음 라운드가 원격에만 있는 항목으로 보고 받는다. 안전 브레이크는 로컬 삭제·원격 휴지통 이동·올리기·충돌만 세고 내려받기는 세지 않으므로(`DefaultSyncPlanner`의 `summarize_*`), 대량 복원은 받는 기기에서 보류를 일으키지 않는다.

### 라운드·보류와의 관계 (3-Way 경계)
* **라운드 도중 복원:** 라운드의 커밋이 412를 받고 다시 판정해 복원 항목을 받는다. 라운드가 이미 장부를 읽은 뒤 커밋까지 마쳤으면, 데몬은 폴링 요청(§6)으로 곧바로 다시 폴링해 다음 라운드에서 받는다.
* **보류 중 복원:** 복원이 그 기기의 계획을 바꾸면 결재 토큰이 달라지고, 이슈가 대체되고, 걸려 있던 결재 요청은 실행되지 않는다(§6 "보류와 결재"). 되살린 키가 그 기기의 제외 집합(필터, 쓸 수 없는 이름, 대소문자 충돌)에 들어가 계획이 그대로면 토큰도 그대로이고 같은 계획이 실행된다. 어느 쪽이든 사람이 본 계획만 실행된다는 성질이 지켜진다. M4-a 보류 테스트는 되살린 키가 그 기기에 보이도록 꾸민다.
* **복원한 기기의 Base에 그 키가 남아 있는 경우:** Remote와 Base가 같아 아무 일도 하지 않는다. 그 키의 로컬 삭제 예정이 빠지므로 바람직하다.
* **오프라인이던 다른 기기:** Base에 키가 남아 있고 그 기기도 로컬에서 지웠다면, 돌아올 때 다시 휴지통으로 보낸다(복원이 되돌려짐). 유실은 아니다.
* **같은 경로의 동기화 전 로컬 파일:** 충돌 사본이 된다.
* **Base에 옛 내용이 있고 로컬에서 고친 기기:** 어떤 기기의 Base에 키 K(옛 해시 h_old)가 남아 있고 그 기기가 로컬에서 K를 고쳤는데(h_new), 원래 이름으로 h_old를 되살리면, 그 기기에서는 Remote = Base, Local ≠ Base라 업로드가 K를 h_new로 덮어쓴다. h_old는 장부에도 휴지통에도 없게 된다(블롭은 GC 전까지 남는다). 보통의 수정 전파와 같은 의미이지만, 복원 전보다 되살릴 수 있는 범위가 줄어든다.

## 8. 원격 정리 (GC, M5)

버킷의 휴지통 보관 기한을 지키고, 어느 장부도 가리키지 않는 블롭을 지운다. Meari가 원격 블롭을 영구히 지우는 유일한 경로다. 판정은 `GcPlanner`(sync-policy §4)가, 원격 입출력은 엔진의 GC 실행기(`meari-engine`, M5-d)가 한다. 결정 근거는 plans/M5.md X1·X2.

### 원격 객체 (data-spec §4 ③)
* **`gc/lease`:** 임대. 한 버킷에서 한 판만 돌게 한다. 판이 끝나도 지우지 않고 마지막 완료 시각을 남긴다.
* **`gc/probe/<기기 이름>`:** 원격 시각을 얻으려고 쓰는 작은 객체.

### 원격 시각
* GC의 모든 시각 판단(휴지통 만료, 블롭 유예, 임대 만료·쿨다운)은 **원격 시각**으로 한다. 로컬 시계가 틀린 기기가 막 올린 블롭을 지우거나 남의 임대를 빼앗지 않게 하려는 것이다.
* 얻는 법: `gc/probe/<기기 이름>`에 작은 본문을 조건 없이 쓰고 `head`로 읽은 `last_modified_ms`(storage §2 7번)다. `None`이면 그 판을 하지 않는다.
* 판 안의 경과 시간은 단조 시계로 잰다.

### 임대 (`gc/lease`)
* **잡기:**
  1. 원격 시각 `now`를 얻는다.
  2. `gc/lease`를 읽는다. 없으면 `IfNotExists`로 만든다.
  3. 있으면 `state == "running"`이고 `now < acquired_at_ms + duration_ms`(살아 있음)일 때 이번 판을 건너뛴다. `idle`은 시각과 상관없이 살아 있지 않다. 임대 꼴을 모르면(data-spec §4 ③: 64 KiB 초과, 깨진 JSON, `format != 1`, 모르는 `state`, `duration_ms <= 0`) 건드리지 않고 건너뛴다.
  4. 정기 판은 `now < last_completed_at_ms + 쿨다운`일 때도 건너뛴다. **`approve_gc` 뒤 깨운 판과 수동 `meari gc`는 쿨다운을 보지 않는다**(살아 있는 임대는 그대로 지킨다).
  5. 그 밖에는 읽은 `ETag`로 `IfMatch` 써서 넘겨받는다. 완료 기록(`last_completed_*`)은 그대로 옮긴다.
  6. 쓰기가 412면 다른 기기가 먼저 잡은 것이므로 이번 판을 건너뛴다(새 주인은 모른다).
* 쓴 임대의 `ETag`를 들고 있는다. 임대의 시각 필드는 모두 원격 시각이다.
* **확인:** 지우기 묶음마다 `head("gc/lease")`의 `ETag`가 내 것인지, 단조 시계로 잡은 뒤 경과가 `duration_ms - 여유`보다 작은지 본다. 아니면 그 판은 더 지우지 않고 멈춘다. `ETag`가 다르면(빼앗김) 임대를 건드리지 않고, 남은 시간이 모자라면 아래처럼 `idle`로 놓는다.
* **끝내기:** 내 `ETag`로 `IfMatch`해 `state = "idle"`로 쓴다. 412면 남이 넘겨받은 것이므로 넘어간다. 이 쓰기 한 번은 취소로 끊지 않는다.
  * **완료를 쓰는 끝:** 지우기까지 마친 판(지운 것이 없어도)과, 영구적 사유(알 수 없는 키, 해석 실패)로만 지우기가 막힌 판. `last_completed_at_ms = 1번의 원격 시각`, `last_completed_by = 기기 이름`.
  * **완료를 쓰지 않는 끝:** 일시적 사유로 지우기가 막힌 판, 중간에 멈춘 판, 임대를 잡은 뒤 오류로 끝난 판. 잡을 때 읽은 `last_completed_*`를 그대로 둔다(`null`로 덮지 않는다). 다음 판이 곧 다시 할 수 있다.
  * 빼앗긴 임대는 건드리지 않는다.

### 한 판의 절차
1. **원격 시각과 임대**(위). `now`를 이 판의 원격 시각으로 쓴다.
2. **장부 나열:** `list("vaults/")`의 키를 나눈다.
   * `vaults/index.json`(예약 키)은 건너뛴다.
   * `parse_manifest_object_key`로 역파싱되는 키는 장부다.
   * **그 밖의 키가 하나라도 있으면 이 판은 블롭을 지우지 않는다**(휴지통 정리는 한다). 보고에 그 키를 적는다. 영구적 사유다.
3. **장부 읽기:** 장부마다 내려받아 해석한다. 하나라도 실패하면 그 장부는 정리하지 않고, 이 판은 블롭을 지우지 않는다.
   * **나열된 장부의 `NotFound`를 빈 장부로 삼지 않는다.** 라운드의 장부 읽기는 첫 동기화를 위해 `NotFound`를 빈 장부로 바꾸지만, 여기서 그러면 그 볼트의 보호 집합이 비어 블롭을 모두 지울 수 있다.
   * 일시적 사유: `TransientNetwork`, `Other`(5xx·429가 여기로 온다), `NotFound`, 본문 `io` 오류. 영구적 사유: 해석 실패. `Unauthorized`는 막힘이 아니라 판 전체의 오류다.
4. **휴지통 정리:** 읽은 장부들과 빈 `blobs`로 `GcPlanner`를 불러 걷어 낼 휴지통을 얻는다. 볼트마다 휴지통만 바꾼 장부를 읽은 `ETag`로 `IfMatch` 커밋한다.
   * 새 장부의 `updated_at_ms`는 `max(1번의 원격 시각, 이전 + 1)`이다(로컬 시계가 아니다: 시계가 앞선 기기가 모든 장부를 미래로 밀어 휴지통 만료를 멈추게 하지 않게). `writer_device`는 이 기기다. `entries`는 그대로다. `IfMatch`로만 커밋한다.
   * 412면 그 장부를 다시 읽어 다시 판정한다. 걷어 낼 것이 없으면 커밋하지 않는다. 다시 읽기가 `NotFound`나 일시적 오류면 그 볼트는 정리하지 않고 일시적 사유로 지우기를 막는다. 시도는 3회까지이고, 넘으면 그 볼트는 이번 판에 정리하지 않는다(장부에 남은 항목은 보호되므로 안전하다).
   * 결과를 모르는 오류는 라운드의 커밋 복구(§5 6번)와 같이 다시 읽어 판단한다.
     * 다시 읽은 장부가 내가 쓴 장부와 같으면 정리된 것으로 본다.
     * `ETag`가 커밋 조건으로 쓴 것과 같으면(원격이 움직이지 않음) 경합이 아니다. 다시 시도하지 않고 원래 오류로 판을 끝낸다(engineering-rules §5.2). 임대는 완료 없이 놓는다.
     * 남이 썼으면 412처럼 다시 판정한다.
5. 2·3번에서 지우기를 막는 사유가 있었으면 여기서 임대를 끝내고 보고한다.
6. **다시 나열과 다시 읽기:** `list("vaults/")`를 다시 부르고 모든 장부를 다시 읽는다. 그사이 생긴 새 볼트의 장부도 들어간다. 2·3번과 같은 규칙으로, 막는 사유가 생기면 지우지 않는다.
7. **블롭 나열:** `list("blobs/")`의 키 중 `parse_blob_object_key`로 역파싱되는 것만 `BlobListing`으로 만든다. 나머지는 건드리지 않는다.
8. **판정:** 6번의 장부, 7번의 블롭, 1번의 `now`로 `GcPlanner`를 다시 불러 지울 블롭을 얻는다. 보호 집합은 다시 읽은 모든 장부의 항목 ∪ 휴지통 전체다(sync-policy §4).
9. **묶음 지우기:** 후보를 묶음(기본 100개)으로 나눠 묶음마다 다음을 한다. 1번 때 찍어 둔 벽시계·단조 시계와, 묶음을 시작할 때(1. 직전) 찍은 시각을 쓴다.
   1. 임대를 확인한다(위).
   2. 후보마다 `head`로 다시 본다(병렬, 전송 허가와 별도의 작은 상한, 취소와 함께 기다림). 없으면 뺀다. `last_modified_ms`가 `None`이거나 `now - last_modified_ms < grace`이면 뺀다(그사이 누가 다시 올림). 결과가 올 때마다 묶음의 단조 경과가 상한(기본 60초)을 넘으면 나머지를 버리고 멈춘다.
   3. 판 전체와 묶음의 벽시계 경과와 단조 시계 경과를 견준다. 어느 쪽이든 차이(양방향)가 허용치(기본 30초)를 넘으면(절전 뒤 깨어남, 벽시계 역행) 지우지 않고 멈춘다. 단조 경과 기준 남은 임대도 다시 본다.
   4. 남은 키를 곧바로 `delete_batch`한다. 일부라도 실패하면 판을 오류로 끝낸다(이미 지운 키는 확인을 마친 고아다).
10. **끝내기:** 임대를 끝내고 결과를 보고한다(로그 한 줄과 반환값).
* **남는 위험:** 9-2의 `head`와 9-4의 지우기 사이(밀리초)에 다른 기기가 같은 고아를 다시 올리고 곧바로 커밋하면 그 블롭을 잃는다. 조건부 삭제로도 막을 수 없다(storage §2 8번). 업로드 규칙(§5 5번)이 이 창을 이 밀리초로 줄인다.
* **취소:** 데몬 종료 토큰을 본다. 커밋·지우기 요청은 끊지 않고 끝난 뒤 멈춘다. 멈춘 판은 완료를 쓰지 않는다. 엔진은 취소를 오류가 아니라 "멈춤"으로 보고한다.
* **오류:** `Unauthorized`·전송 오류(나열·탐침·임대)는 그 판을 끝낸다(다음 판이 다시 한다). 엔진은 라운드 오류(`EngineError`)와 따로 `GcError`로 돌려준다(데몬의 라운드 오류 분류를 바꾸지 않게, 복원의 `RestoreError`와 같다). 오류로 끝나도 이미 지운 블롭은 보호 집합 밖이었으므로 안전하다.

### 휴지통 비우기 (`approve_gc`의 실행, M5-e)
```rust
// meari_engine::gc
/// GC에 필요한 것만 든 조립 단위. 상태 DB 없이 만든다 (meari gc)
pub struct Collector { pub store: Arc<dyn ObjectStore>, pub codec: Arc<dyn ManifestCodec>,
                       pub gc_planner: Arc<dyn GcPlanner> }
impl Collector {
    pub async fn run_gc(&self, options: &GcOptions, trigger: GcTrigger, mode: GcMode,
                        control: &GcControl) -> Result<GcReport, GcError>;   // 위 "한 판의 절차"
    pub async fn empty_trash(&self, device_name: &str, vault_id: &str, control: &GcControl)
        -> Result<EmptyTrashOutcome, GcError>;
}
pub enum EmptyTrashOutcome { Emptied { removed: usize }, Cancelled }
impl SyncEngine {
    pub fn collector(&self) -> Collector;                         // 엔진의 저장소·코덱·판정기를 나눠 쓴다
    pub async fn run_gc(&self, ...) -> Result<GcReport, GcError>; // collector()로 넘긴다
}
```
* **순서:**
  1. 기기 이름을 검사한다(`InvalidDeviceName`).
  2. 취소됐으면 `Cancelled`다.
  3. 탐침으로 원격 시각을 얻는다(위 "원격 시각").
  4. 장부를 읽는다. `NotFound`면 비울 것이 없으므로 `Emptied { removed: 0 }`이다. 볼트에 아직 장부가 없을 수 있어서, GC의 "나열된 장부"와 달리 막지 않는다. 그 밖의 읽기·해석 오류는 `GcError`다.
  5. 휴지통이 비었으면 커밋하지 않고 `Emptied { removed: 0 }`이다.
  6. 커밋 전에 취소됐으면 `Cancelled`다.
  7. 휴지통만 비운 장부를 읽은 `ETag`로 `IfMatch` 커밋한다. `updated_at_ms = max(원격 시각, 이전 + 1)`, `writer_device = 기기`, `entries`는 그대로다. 성공하면 `Emptied { removed: 그 시도에서 비운 수 }`다.
* **412와 결과 모름:**
  * 412면 다시 읽어 다시 비운다. 시도는 3회까지이고, 넘으면 `GcError::Storage(PreconditionFailed)`다.
  * 결과를 모르는 오류(`NotFound`, 전송 오류, `Other`)면 다시 읽는다.
    * 내가 쓴 장부와 같으면 커밋된 것으로 보고, 그 시도의 수로 `Emptied`다.
    * `ETag`가 그대로면 경합이 아니다. 다시 시도하지 않고 원래 오류(`GcError::Storage`)로 끝낸다.
    * 남이 썼으면 412처럼 다시 비운다.
  * `Unauthorized`는 바로 오류다.
* **취소:** 커밋 요청과 결과를 알기 위한 다시 읽기는 취소로 끊지 않는다. 그 사이 취소가 걸려도 커밋됐으면 `Emptied`다.
* **임대를 잡지 않는다.** 블롭을 지우지 않는 장부 커밋이기 때문이다. 비워서 고아가 된 블롭은 다음 GC가 유예 규칙대로 지운다.
* **데몬:** GC 루프가 결재 우편함에서 부른다(아래 "일정", M5-e-03).

### 미리 보기 (`--dry-run`)
* 원격 시각을 얻으려고 `gc/probe/<기기 이름>`만 쓴다. 임대·정리 커밋·지우기는 하지 않는다.
* 2·3번과 같이 장부를 나열해 읽고, 걷어 낼 휴지통 항목 수와, 지금 장부 기준으로 지울 수 있는 블롭 수·크기를 보고한다. 정리 뒤에야 지울 수 있는 블롭은 세지 않으므로 실제 판보다 적게 나올 수 있다. 2·3번에 막는 사유가 있으면 미리 보기도 "막힘"으로 보고하고 블롭을 세지 않는다.

### 일정 (M5-e)
* 데몬마다(버킷 하나, §6 V8) GC 루프 하나가 돈다(§6 `run_gc_loop`). 기동 뒤 `first_delay`(5분)에 첫 시도를 하고, 그 뒤는 판의 결과로 정한다. 실제로 도는지는 임대와 쿨다운이 정한다.
* **다음 판 시각 (`next_gc_delay`, 순수 함수):**

  | 판의 결과 | 다음 시도 |
  |---|---|
  | `Completed`, 영구적 막힘만 있는 `DeletionBlocked` | `interval` 뒤 |
  | `Skipped(Cooldown { last_completed_at_ms })` | `last_completed_at_ms + interval − remote_now_ms` 뒤. `[min(1분, interval), interval]`로 자른다(미래·이상한 완료 시각에도 무한 대기나 넘침이 없게). 보고에 원격 시각이 없으면 `interval` |
  | `Skipped(LeaseHeld \| LeaseContended)` | `lease_wait` 뒤 |
  | `Skipped(UnknownLease)` | `interval` 뒤(warn 로그) |
  | 일시적 막힘이 하나라도 있는 `DeletionBlocked`, `Stopped`(모든 이유), `Err` | `retry_delay` 뒤 |
  * 계산은 넘치지 않는다(포화 연산).
* `approve_gc`가 휴지통을 비운 뒤에는 곧바로 강제 판을 돈다(쿨다운 무시, 임대·유예는 지킴).
* 수동 `meari gc`는 데몬과 같은 절차를 CLI에서 한 번 돈다(쿨다운 무시). 데몬이 돌고 있어도 임대가 둘을 가른다.

### 기본값 (M5, 인자로 바꿈, plans/M5.md X3·X5)
| 값 | 기본 | 인자 |
|---|---|---|
| 휴지통 보관 기한 | 30일 | `--trash-retention` |
| 블롭 유예 | 7일, 60초보다 짧게 둘 수 없다 | `--gc-grace` |
| 쿨다운(정기 판 간격) | 24시간 | `--gc-interval` |
| 임대 길이 | 1시간 | — |
| 묶음 | 100개, 시계 허용치 30초, 묶음 상한 60초 | — |
| 기동 뒤 첫 시도 (M5-e) | 5분 | — |
| 끝나지 않은 판 뒤 다시 시도 (M5-e) | 1시간 | — |
| 남이 임대를 쥐었을 때 다시 시도 (M5-e) | 1시간 | — |
| 비우기 실패 뒤 결재 다시 읽기 (M5-e) | 1분 | — |
* 인자 값은 `30d`·`7d`·`24h`·`90s`처럼 단위를 붙인다(plans/M5.md "M5-e 설계" 8절, M5-e-04).
