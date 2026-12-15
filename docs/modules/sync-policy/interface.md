# 볼트 모델 및 동기화 정책 인터페이스 (sync-policy/interface.md)

> **연관 문서:** 정책의 배경과 판단 원칙은 [개요 문서 (overview.md)](./overview.md)를, 공통 원시 타입(`TaggedHash` 등)은 [데이터 규격 (../../data-spec.md)](../../data-spec.md)을 참고한다.

## 1. 설계 목적
이 모듈의 인터페이스는 디스크나 네트워크에 일절 접근하지 않는 **순수 입출력 함수(Pure Function / Stateless Trait)**로만 구성한다.

입력으로 현재 상태 스냅샷을 넣고 출력으로 행동 계획표(`SyncPlan`, `GcPlan`)만 돌려받도록 입출력을 고정함으로써, 내부의 3-Way 판정 알고리즘, 폭주 감지 공식, 충돌 파일 명명 규칙을 언제든 독립적으로 수정·교체하고 시뮬레이션 테스트할 수 있게 한다.

---

## 2. 3-Way 동기화 판정기 (`SyncPlanner`)

로컬 상태(`Local`), 마지막 합의 상태(`Base`), 원격 최신 장부(`Remote`) 세 가지를 대조하여 실행할 작업 목록과 보류 여부를 산출한다.

### 고정 입력 (`SyncPlanInput`)
```rust
pub struct SyncPlanInput<'a> {
    pub vault_id: &'a str,
    pub device_name: &'a str,
    pub local_entries: &'a [NodeSnapshot],   // 현재 로컬 스캔·감시 결과
    pub base_entries: &'a [NodeSnapshot],    // 마지막 동기화 완료 기준 상태
    pub remote_entries: &'a [NodeSnapshot],  // 원격 manifest의 활성 목록
    pub safety_limits: SafetyThresholds,     // 폭주·대량 삭제 보류 기준치
    /// M7: 필터·미룸 등으로 세 쪽에서 제외됐으나 형제 이름 점유와 조상 폴더 보호(R5·R6·R11)에
    /// 반영해야 하는 키 목록. 기본값은 빈 슬라이스.
    pub excluded_keys: &'a [EntryKey],
}

pub struct NodeSnapshot {
    pub parent_dir: String,
    pub name: String,
    pub is_dir: bool,
    pub content_hash: Option<TaggedHash>,
    pub size: u64,
    pub mtime_ns: i64,
}

pub struct SafetyThresholds {
    pub max_batch_create_count: usize,
    pub max_batch_upload_bytes: u64,
    pub max_batch_delete_count: usize,
}
```

### 고정 출력 (`SyncPlanOutput`)
```rust
pub enum SyncPlanOutput {
    /// 안전 기준치를 통과하여 즉시 실행 가능한 계획
    Ready(SyncPlan),
    /// 대량 생성·삭제 등이 감지되어 사용자 승인이 필요한 보류 상태
    Hold {
        reason: HoldReason,
        summary_path: String,
        affected_count: usize,
        affected_bytes: u64,
        pending_plan: SyncPlan,
    },
}

pub struct SyncPlan {
    pub uploads: Vec<UploadOp>,           // 로컬 -> 원격 블롭 업로드 및 장부 등재
    pub downloads: Vec<DownloadOp>,       // 원격 -> 로컬 블롭 다운로드 및 교체
    pub local_deletes: Vec<EntryKey>,     // 원격 삭제 전파에 따른 로컬 즉시 삭제
    pub remote_trash_moves: Vec<TrashOp>, // 로컬 삭제 전파에 따른 원격 휴지통 전환
    pub conflicts: Vec<ConflictOp>,       // 양쪽 상이 수정에 따른 기기명 사본 분리
    pub base_only_updates: Vec<NodeSnapshot>, // 양쪽 결과가 같아 전송 없이 기준점만 갱신
    pub base_removals: Vec<EntryKey>,     // 양쪽에서 모두 삭제되어 전송 없이 기준점에서만 제거
}
```

### 인터페이스 계약 및 불변식
```rust
pub trait SyncPlanner: Send + Sync {
    fn plan(&self, input: SyncPlanInput<'_>) -> SyncPlanOutput;
}
```
1. **결정론적 순수성:** 동일한 `SyncPlanInput`에 대해 항상 동일한 `SyncPlanOutput`을 반환해야 하며 외부 I/O를 수행하지 않는다.
2. **비파괴 보장:** `Local != Base`이고 `Remote != Base`이며 두 해시가 다를 경우(한쪽 삭제·한쪽 수정 포함), 어느 한쪽의 해시도 유실되지 않고 `downloads`·`uploads`·`conflicts` 조합으로 양쪽 내용물이 모두 보존되어야 한다.

### 판정 규칙
기본 구현(`DefaultSyncPlanner`)과 계획을 실행하는 엔진은 아래 규칙을 따른다.

* **R1 동일성:** 두 스냅샷이 같다는 것은 `(is_dir, content_hash)`가 같다는 뜻이다. `size`·`mtime_ns`는 비교하지 않는다(기기 간 시각 차이로 가짜 충돌이 생기는 것을 막는다).
* **R2 결정론:** 출력의 모든 목록은 `EntryKey` 오름차순이며 입력 순서와 무관하다.
* **R3 기준점만 갱신:** 양쪽 결과가 같으면 `base_only_updates`에 Local 스냅샷을 넣는다(로컬 인덱스의 크기·수정 시각 변경 감지가 로컬 값 기준이다). 양쪽에서 모두 삭제되었으면 `base_removals`에 넣는다.
* **R4 해시 없는 파일:** 파일인데 `content_hash`가 `None`이면 그 키에는 아무 동작도 내지 않는다.
* **R5 충돌 사본 이름:** `ConflictNamer`에 넘기는 형제 이름은 같은 폴더의 Local 이름 ∪ Remote 이름 ∪ `excluded_keys`의 형제 이름(M7) ∪ 이 계획에서 이미 만든 사본 이름이다. 제외된 원격·로컬 파일이 충돌 사본으로 덮어쓰이는 일을 막는다.
* **R6 폴더 하위 일관성:** 살아남는 하위 항목(업로드·다운로드·충돌·유지, 판정을 보류한 항목, `excluded_keys`에 속한 제외 항목(M7) 포함)이 있으면 직속 부모뿐 아니라 모든 조상 폴더를 `local_deletes`·`remote_trash_moves`에 넣지 않는다. 로컬에 살아남았지만 원격에 없는 조상 폴더는 `uploads`에 넣어 원격 장부의 폴더 계층을 유지한다. R6은 폴더를 지우는 판정(Local이 폴더인 `local_deletes`, Remote가 폴더인 `remote_trash_moves`, R11의 Base가 폴더인 타입 변경)에만 적용하고, `base_removals`는 바꾸지 않는다. 단, `excluded_keys`에만 있는 하위 항목 때문에 조상 폴더를 지우지 않을 때는 로컬·원격에 이미 없는 조상 폴더를 새로 `uploads`로 만들지 않는다(원격에 있는 조상 폴더의 삭제·타입 변경만 막는다).
* **R7 폴더 휴지통:** `TrashEntry.blob_hash`가 필수이므로 폴더는 휴지통에 들어가지 않는다. 폴더의 `TrashOp`는 원격 활성 목록에서 빼기만 한다.
* **R8 적용 순서:** 같은 키에 삭제류(`local_deletes`·`remote_trash_moves`)와 생성류(`uploads`·`downloads`)가 함께 나오면 삭제류를 먼저 적용한다.
* **R9 수정 대 삭제:** 한쪽이 파일을 수정하고 다른 쪽이 삭제했으면 충돌로 분리하지 않고 수정본을 원래 경로로 복구한다(`uploads` 또는 `downloads`).
* **R10 충돌 단독 표현:** 충돌로 분리한 항목은 `conflicts`에만 넣고, 그 원격본과 로컬 사본을 `downloads`·`uploads`에 다시 넣지 않는다.
* **R11 파일↔폴더 타입 변경:** 같은 경로가 파일에서 폴더로, 또는 폴더에서 파일로 바뀐 경우다.
  * 한쪽만 바뀜(다른 쪽 == Base): 사라지는 쪽을 지우고 새 항목을 반영한다. Local이 바뀌었으면 `remote_trash_moves`(remote 스냅샷) + `uploads`(local), Remote가 바뀌었으면 `local_deletes` + `downloads`(remote). 실행 순서는 R8을 따른다.
  * 양쪽 다 바뀜: Local 파일 vs Remote 폴더는 `conflicts`(로컬 파일을 사본 이름으로 분리)로, Local 폴더 vs Remote 파일은 그 키와 하위 전체의 판정을 보류한다(아무 동작도 내지 않고 사용자가 해결한다).
  * Base가 폴더인 한쪽 타입 변경에서 R6이 폴더 쪽 삭제를 막으면(그 폴더 아래 살아남는 항목이 있으면), 양쪽이 모두 바뀐 것으로 보고 바로 위 규칙을 적용한다. 예: 로컬 폴더에 새 파일이 있는데 원격이 그 폴더를 파일로 바꿨으면 하위 전체를 보류한다. Base가 파일인 타입 변경은 지워지는 쪽이 파일이라 R6 대상이 아니다.
* **R12 판정 보류의 전파:** 판정을 보류한 키(R4, R11)의 하위 키는 모두 판정을 보류한다. 보류된 키는 R6에서 살아남는 항목으로 친다.
* **R13 안전 브레이크 `summary_path` (M7):** `Hold` 판정의 `summary_path`는 영향 항목의 `parent_dir`가 아니라 **영향 항목 자신의 상대 경로(`join_rel_path(parent_dir, name)`)들의 공통 경로 접두어**로 계산한다(경로 구성 요소 단위). 예: 루트 직속 새 폴더 `build_out/`과 하위 파일들은 `"build_out"`, 기존 `project/` 아래 새 폴더 `project/build_out/`은 `"project/build_out"`, 단일 파일 `docs/huge.iso`는 `"docs/huge.iso"`, 루트 직속 서로 다른 두 경로는 `""`다.

---

## 3. 충돌 파일 명명기 (`ConflictNamer`)

충돌 분리 시 로컬 수정본에 부여할 새 파일명을 생성한다.

```rust
pub struct ConflictNameInput<'a> {
    pub original_name: &'a str,      // 예: "report.final.docx"
    pub device_name: &'a str,        // 예: "win-desktop"
    pub sibling_names: &'a [String], // 같은 폴더 내 이미 존재하는 파일명 목록 (중복 회피용)
}

pub trait ConflictNamer: Send + Sync {
    /// 출력 예: "report.final (win-desktop).docx" (이미 존재 시 번호 부여)
    fn resolve_name(&self, input: ConflictNameInput<'_>) -> String;
}
```

---

## 4. 휴지통 및 가비지 컬렉션 판정기 (`GcPlanner`)

버킷 내 모든 볼트의 장부와 버킷의 블롭 목록을 받아, 걷어 낼 휴지통 항목과 지울 수 있는 블롭을 계산한다. 원격 입출력은 하지 않는다(실행 절차는 daemon §8, M5).

```rust
/// `blobs/` 나열에서 정규 블롭 키로 역파싱된 객체 하나 (M5)
pub struct BlobListing {
    pub hash: TaggedHash,
    pub last_modified_ms: i64,
}

pub struct GcPlanInput<'a> {
    pub all_vault_manifests: &'a [VaultManifestView],
    pub blobs: &'a [BlobListing],
    /// 원격 시각(Unix ms). 로컬 시계가 아니다(daemon §8 임대).
    pub remote_now_ms: i64,
    pub retention_ms: i64,
    pub grace_ms: i64,
}

pub struct GcPlanOutput {
    /// 만료 항목을 걷어 낸 새 휴지통 목록. 줄어드는 볼트만, 볼트 id 오름차순.
    pub pruned_trash_entries_per_vault: Vec<(String, Vec<TrashEntry>)>,
    /// 어느 장부도 가리키지 않고 유예가 지난 블롭. 오름차순, 중복 없음.
    pub deletable_blobs: Vec<TaggedHash>,
}

pub trait GcPlanner: Send + Sync {
    fn plan_gc(&self, input: GcPlanInput<'_>) -> GcPlanOutput;
}
```
* **만료:** 휴지통 항목은 `deleted_at_ms + retention_ms <= remote_now_ms`(더하기는 포화)이면 만료다. 걷어 낸 목록은 남는 항목을 원래 순서대로 둔다.
* **보호 집합:** 입력의 모든 장부에서 항목(`entries`, `blob_hash`가 있는 것은 폴더라도)의 `blob_hash`와 휴지통(`trash`)의 **모든** 항목의 `blob_hash`다. **만료 여부를 따지지 않는다.** 아직 장부에서 빠지지 않은 휴지통 항목은 만료됐어도 블롭을 지키게 하려는 것이다(정리 커밋이 실패한 볼트, 복원의 블롭 확인 재사용, daemon §7).
* **지울 수 있는 블롭:** `blobs`에 있고, 보호 집합에 없고, `last_modified_ms > 0`이며, `remote_now_ms - last_modified_ms >= grace_ms`인 것(빼기는 포화, 미래 시각이면 지우지 않음).
* **두 번 부르기:** 실행기는 먼저 처음 읽은 장부와 빈 `blobs`로 불러 걷어 낼 휴지통을 얻고, 정리 커밋 뒤 다시 나열해 읽은 장부와 실제 블롭 목록으로 다시 불러 지울 블롭을 얻는다. 정리 목록과 지울 블롭 목록이 한 판정에서 서로 엇갈리지 않게 하려는 것이다.
* **임계치 경고는 판정기에 없다(M5):** 휴지통 크기·개수는 볼트마다 라운드 기록에서 잰다(daemon, M5-e).
* **참조 안전성 불변식:** 입력 장부 중 단 한 곳이라도 항목이나 휴지통(만료 포함)에서 가리키는 `TaggedHash`, 유예 안의 블롭, 수정 시각이 0 이하인 블롭은 절대 `deletable_blobs`에 들어가지 않는다.
