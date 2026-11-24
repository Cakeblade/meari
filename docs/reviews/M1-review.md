# Meari M1 구현 코드 평가서 (M1-review.md)

> **평가 일자:** 2026-11-25
> **평가 대상:** Meari 워크스페이스 전체 (`HEAD` `b8c8e40` + 미커밋 M1-e 통합 테스트 포함)
> **평가 기준:** [CONSTITUTION.md](../CONSTITUTION.md), [engineering-rules.md](../engineering-rules.md), 각 모듈 `interface.md`, [data-spec.md](../data-spec.md), [plans/M1.md](../plans/M1.md)

---

## 1. 종합 평가

### 종합 등급: **A (M1 완료 기준 충족 · M2 진입 적합)**

M1 범위(순수 정책 4종, 7바이트 봉투 장부 코덱, 원자적 조건부 메모리 저장소, SQLite 로컬 인덱스, 다중 기기 통합 시나리오)가 **계약·테스트·정적 검증 기준을 빠짐없이 충족**하며 완성되었다. 특히 워커(구현)와 리드(계약 테스트·리뷰) 분리 체계가 코드 품질로 그대로 드러나며, 파일 전반에 걸쳐 **"상위 목차 함수 → 하위 실무 함수"** 2단 구조와 기교 없는 평이한 Rust 서술이 일관되게 유지된다.

다만 M2(실제 R2 연동 및 단일 볼트 수동 동기화)·M3(실시간 감시 데몬)로 넘어가기 전에 챙겨야 할 **경계 방어(Zstd 해제 상한, SQLite `busy_timeout`/외래 키, `Blake3Hasher` 단위 테스트)** 와 **문서 요약 동기화**가 몇 건 남아 있다.

| 평가 영역 | 등급 | 핵심 근거 |
|---|---|---|
| **헌법·아키텍처 적합성** | **A+** | 판단(`meari-core`)과 집행(`storage`/`index`/`engine`)의 완전 분리, 2단 서술 구조 일관 적용 |
| **계약 정합성·테스트 품질** | **A+** | 64조합 전수 표, `If-Match` 8중×50라운드 경합, 트리거 기반 SQLite 롤백, 4기기 동시 커밋까지 56/56 통과 |
| **오류 처리·정적 안전성** | **A** | `unsafe` 금지, 프로덕션 `unwrap`/`expect`/`panic`/`todo`/`#[allow]` 전면 `deny` 통과 |
| **자원 상한·성능·경계 방어** | **B+** | 고정 버퍼 스트리밍 준수, 단 Zstd 해제 상한 부재·SQLite `busy_timeout` 미설정·`LIKE` 풀스캔 한계 존재 |
| **원칙·규범·하네스 설계** | **A-** | 헌법→단일 규범→얇은 `AGENTS.md`+린트 분리가 M1에서 실효 입증. M2~M4용 I/O·보안·로깅 규범 보강 필요 |
| **문서·운영 정합성** | **A-** | `interface.md` R11~R12·`engineering-rules.md`는 최신, `STATUS.md` §1 및 `README.md` 진행 문구만 구버전 |

---

## 2. 검증 결과 및 코드 규모

### 2.1 자동 검증 통과 현황 (2026-11-25 실행)
- `cargo fmt --all -- --check` → **통과**
- `cargo clippy --workspace --all-targets -- -D warnings` → **통과** (`0.53s`, `todo!()` 0개)
- `cargo test --workspace` → **56 passed, 0 failed** (`0.49s`)
- *참고:* `meari-engine`(6건)·`meari`(1건)의 `cargo::unused_dependencies` 경고는 아직 M2 구현이 들어가지 않은 스캐폴딩 의존성 때문이며 빌드를 막지 않는다.

### 2.2 크레이트별 코드·테스트 규모

| 크레이트 | 프로덕션 (`src/`) | 테스트 (`tests/`) | 통과 테스트 수 | M1 완성도 |
|---|---:|---:|---:|---|
| `meari-core` | 1,546줄 (12파일) | 1,049줄 (4파일) | 33 (단위 4 + 계약 29) | **완료** |
| `meari-storage` | 266줄 (3파일) | 420줄 (2파일) | 13 (계약 13) | **M1 완료** (S3/R2는 M2) |
| `meari-index` | 336줄 (3파일) | 373줄 (1파일) | 7 (계약 7) | **M1 완료** (볼트/이슈 API는 M2/M4) |
| `meari-engine` | 101줄 (3파일) | 1,202줄 (3파일) | 3 (통합 3) | **M1 완료** (`SyncEngine` 실행은 M2) |
| `meari` | 56줄 (1파일) | 0줄 | 0 | **스캐폴딩** (CLI 연결은 M2~M4) |
| **합계** | **2,305줄 (22파일)** | **3,044줄 (10파일)** | **56** | **테스트:코드 비율 1.32:1** |

---

## 3. 헌법 및 규범 대조 점검

### 3.1 코드 구성 헌법 (`CONSTITUTION.md`) 대조

| 조항 | 판정 | 근거 |
|---|---|---|
| **제1~3조 (논리의 가시성)** | **충족** | 모든 구현 모듈이 직설적인 `for`/`match`/`if let`과 조기 반환(`let ... else`, `?`)을 사용. 과도한 이터레이터 체인·매크로·타입 기교 없음 |
| **제4조 (명령의 엄밀성)** | **부분 보완** | `Result` 전파·`TryFrom`/`saturating_*`·`checked_add` 준수. 단, `codec.rs`의 Zstd 해제 크기 상한과 `schema.rs`의 `busy_timeout`/FK 제약은 명시적 보강 필요 |
| **제5조 (변경 격리·과잉금지)** | **충족** | 교체 축(`ObjectStore`, `ManifestCodec`, `StateIndex`, `SyncPlanner`, `ConflictNamer`, `GcPlanner`, `ContentHasher`, `PathFilter`) 외 불필요한 추상화·미사용 확장 훅 없음 |
| **제6조 (판단과 집행의 분리)** | **충족** | `meari-core`는 외부 I/O·DB·네트워크 의존성이 전혀 없는 순수 정책 크레이트로 유지됨 |
| **제7조 (2단 위계·부품 재사용)** | **충족** | `sync_planner.rs`, `gc_planner.rs`, `codec.rs`, `sqlite.rs` 모두 상위 `pub`/trait 메서드가 파일 선두에 목차처럼 위치하고, 자립형 하위 루틴이 호출 순서대로 배치됨 |
| **수정 제1~3조 (Meari 규약)** | **충족** | `Cargo.toml`+`clippy.toml` 정적 차단과 `contract_*.rs` 선작성 계약 검증 체계가 실효적으로 작동 |

### 3.2 `engineering-rules.md` §7.4 점검표 대조

| 점검 항목 | 결과 | 세부 확인 |
|---|---|---|
| §7.1 통과선 3종(`fmt`, `clippy`, `test`) 통과 | **통과** | 56/56 통과, 경고 0(미사용 스캐폴딩 의존성 제외) |
| 프로덕션 `unwrap`·`expect`·`as` 숫자 캐스팅·검증 없는 인덱싱 없음 | **주의 1건** | `unwrap`/`expect`/`panic` 0건. `codec.rs:49,58,77,87,126,140`에 `#[repr(u8)]` enum의 `as u8` 존재(판별자 변환이라 안전하나 `From<SerializerId> for u8`로 대체 가능). `model.rs:116`·`hasher.rs:52`의 슬라이싱은 길이 검사 직후라 안전 |
| `async` 안 블로킹 호출·락 가드 `.await` 없음 | **통과** | `memory.rs`는 잠금 전 `read_to_end` 완료 후 쓰기 락 획득. `tests/support/mod.rs`도 SQLite·코덱을 `spawn_blocking`으로 격리. `disallowed-types`로 `tokio::sync::Mutex` 기본 차단 |
| 우리 크레이트 `enum`의 `match`에 `_ =>` 없음 | **통과** | `sync_planner.rs`, `memory.rs`, `codec.rs`, `sqlite.rs` 모두 모든 변형을 명시적으로 매칭 |
| 이유 없는 `.clone()`·`Arc<Mutex<_>>`·라이프타임·제네릭 없음 | **통과** | `SyncEngine`은 `Arc<dyn Trait>` 사용, 억지 제네릭 없음 |
| 새 외부 의존성 없음 | **통과** | 루트 `[workspace.dependencies]`만 사용 |
| 코드 내 문구 영어, 주석은 "왜"만 | **통과** | 전체 `.rs` 주석·에러·doc 주석 영어로 통일, 설계 일지 혼입 없음 |

---

## 4. 크레이트·모듈별 상세 코드 평가

### 4.1 `meari-core` — 순수 도메인·계약·정책 4종
- **`model.rs` · `policy.rs` · `storage.rs` · `index.rs` · `daemon.rs` · `api.rs`**
  - `(parent_dir, name)` 분리(`EntryKey`), 태그형 해시(`TaggedHash`), 7바이트 봉투 상수(`MANIFEST_MAGIC`, `MANIFEST_HEADER_LEN`, `MANIFEST_SCHEMA_V1`)가 단일 진실 공급원(§2.6)으로 고정되어 있다.
  - 오류 타입(`StorageError`, `CodecError`, `IndexError`)이 `thiserror` 기반 `Send + Sync + 'static`이며 메시지가 일관되게 소문자·마침표 없음 규칙을 따른다.
- **`builtin/sync_planner.rs` (452줄) — 가장 높은 완성도**
  - `plan()`이 `collect_entries → decide_entries → enforce_subtree_consistency → build_plan → apply_safety_brake` 5단계 목차로 한눈에 읽힌다.
  - `enforce_subtree_consistency`의 2회 `skip_descendants` 호출(사전 전파 → R6 조상 보호/R11 타입 충돌 격상 → 사후 재전파)이 중첩 폴더 타입 변경까지 빈틈없이 처리한다.
  - `contract_sync_planner.rs`(763줄)가 파일 27조합 + 폴더 37조합 = **64개 전 조합**을 표로 전수 검사하며, R1~R12·Hold 우선순위(`MassDelete > MassCreate > MassUploadBytes`)까지 검증한다.
- **`builtin/gc_planner.rs` (85줄) · `builtin/path_filter.rs` (68줄)**
  - `gc_planner.rs`는 만료 판정 단일 루틴(`is_expired`)과 `saturating_add`로 오버플로와 참조 불일치를 구조적으로 차단했다.
  - `path_filter.rs`는 규칙 목록을 파일 상단 상수 배열로 모아 가독성이 뛰어나다.
- **`builtin/conflict_namer.rs` (78줄)**
  - 유니코드 대소문자 무시 비교(`to_lowercase`)와 선두 점(`.bashrc`, `.config.json`) 처리가 정확하다.
  - *경미한 개선 여지:* `sibling_names`를 `Vec<String>`으로 두고 루프마다 선형 탐색(`contains`)하고 있어, 충돌 사본이 많은 폴더에서는 `HashSet<String>`이 더 적합하다.

### 4.2 `meari-storage` — `EnvelopeManifestCodec` · `InMemoryObjectStore`
- **`codec.rs` (143줄)**
  - `encode`·`decode` 모두 4~5줄 목차 함수로 구성되어 있고, `decode`가 인스턴스 설정이 아닌 7바이트 헤더를 따라 디코더를 선택하므로 포맷 무중단 전환 계약(`storage/interface.md` §3)을 충족한다.
  - *개선 포인트:*
    1. `decompress_payload`(`codec.rs:124`)의 `zstd::stream::decode_all`에 해제 바이트 상한이 없다. 손상·악의적 장부로 인한 OOM을 막기 위해 상한(예: `MAX_MANIFEST_BYTES` + `Read::take`) 적용이 필요하다.
    2. `encode`·`decode` 모두 `sort_entries()`로 정렬은 강제하지만, 동일 `(parent_dir, name)` 중복 항목에 대한 검사/거부는 없다.
    3. `MsgPack`/`Lz4` 미지원 분기가 `supported_*_id`와 `serialize`/`compress`/`decompress`/`deserialize`에 중복되어 있다(유효한 포맷 전용 내부 enum으로 좁히면 중복 제거 가능).
- **`memory.rs` (118줄)**
  - `put_stream`이 본문을 쓰기 락 획득 **이전**에 모두 읽어 `content_len`을 검증한 뒤, 단일 쓰기 락 안에서 `check_condition`과 전역 단조 증가 버전(`checked_add(1)`) 갱신을 원자적으로 처리한다.
  - `contract_memory_store.rs`가 삭제 후 재생성 ABA 방지와 8개 태스크 × 50라운드 동시 `If-Match` 경합을 검증해 신뢰도가 높다.

### 4.3 `meari-index` — `SqliteStateIndex`
- **`sqlite.rs` (288줄) · `schema.rs` (44줄)**
  - `ENTRY_COLUMNS` 상수, `query_entries` 공용 루틴, `backend` 오류 변환 함수, `status_to_code`/`status_from_code` 분리로 중복 없이 간결하다.
  - `apply_batch_transaction`이 트랜잭션 안에서 볼트 존재 확인(`VaultNotFound`) → 변이 적용 → `last_etag` 갱신을 원자적으로 묶고, `contract_sqlite_index.rs`가 `BEFORE INSERT` 트리거로 실제 롤백을 실증한다.
  - *개선 포인트:*
    1. `schema.rs:4-5`에 `PRAGMA busy_timeout = 5000;`이 빠져 있어, M3/M4에서 데몬·CLI·웹이 동일 `state.db`를 동시에 열면 `SQLITE_BUSY`가 즉시 발생할 수 있다.
    2. `PRAGMA foreign_keys = ON;`을 선언했으나 `entries`·`inbox_issues`에 실제 `FOREIGN KEY (vault_id) REFERENCES vaults(vault_id)` 제약이 없다.
    3. `search_by_name`(`sqlite.rs:86-89`)의 `LIKE '%' || ?2 || '%' ESCAPE '\'`는 앞쪽 와일드카드와 `ESCAPE` 절 때문에 `idx_entries_name` 인덱스를 활용하지 못하고 볼트 전체를 스캔한다(소·중규모는 문제없으나 수만 건 이상 볼트에서는 FTS5 또는 접두어 분기 고려 대상).

### 4.4 `meari-engine` & `meari` — 해셔 · M1 통합 시나리오 · CLI 스캐폴딩
- **`meari-engine/src/hasher.rs` (63줄)**
  - 고정 버퍼 스트리밍(`DEFAULT_HASH_BUFFER_BYTES = 256 KiB`)과 `u64::try_from` + `saturating_add`를 정확히 적용했다.
  - *개선 포인트:*
    1. `with_buffer_size`(`hasher.rs:26-30`)에 하한(`4 KiB`)만 있고 상한이 없다.
    2. `Blake3Hasher` 자체의 전용 단위 테스트(빈 스트림 0바이트, 버퍼 크기 초과 멀티청크 스트림, 알려진 BLAKE3 테스트 벡터 대조)가 없다.
    3. M2에서 대용량 디스크 파일을 해싱할 때 `async` 워커 스레드 점유를 피하도록 `spawn_blocking` 또는 청크별 비동기 경계를 명확히 설계해야 한다.
- **`meari-engine/tests/` (`support/mod.rs` 538줄, `m1_two_devices.rs` 284줄, `m1_concurrent_commit.rs` 380줄)**
  - 블롭 선행 업로드 검증(`check_blobs`), `If-Match` 412 시 로컬·인덱스 무변경 불변식(`DeviceState` 스냅샷 비교), 4기기 동시 커밋(`tokio::join!`) 후 최종 수렴 검증까지 매우 꼼꼼하다.
  - `plans/M1.md`의 "M2 메모"에도 짚었듯, 테스트 보조 코드의 `finish_sync`(`support/mod.rs:304`)는 로컬 트리 전체를 새 Base로 삼는데, 실제 M2 `SyncEngine`에서는 스캔~반영 사이 변경(TOCTOU)과 건너뛴 키(R4·R12)를 제외하고 합의된 항목만 Base에 반영해야 한다.
- **`meari/src/main.rs` (56줄)**
  - `InspectManifest` 안내 로그에 `implemented in M1`이라 적혀 있으나 실제 코덱 연동은 미구현 상태다(M2 CLI 정비 시 연결 또는 문구 정정 필요).

---

## 5. 코드 원칙·규범 체계 자체에 대한 평가 (메타 리뷰)

구현 코드뿐 아니라 이를 통제하는 원칙·규범 문서([CONSTITUTION.md](../CONSTITUTION.md), [engineering-rules.md](../engineering-rules.md), [AGENTS.md](../../AGENTS.md), [CLAUDE.md](../../CLAUDE.md))와 하네스(`Cargo.toml`·`clippy.toml`·`scripts/`) 자체의 실효성과 빈틈을 M1 수행 결과에 비추어 평가한다.

### 5.1 M1에서 실효가 입증된 설계 (유지할 점)
1. **3층 분리 구조 (헌법 → 단일 규범 → 얇은 워커 지침 + 린트):**
   - 추상 철학(`CONSTITUTION.md`)과 세부 리뷰 기준(`engineering-rules.md`)은 리드·어드바이저 검수용으로 분리하고, 워커에게는 47줄짜리 `AGENTS.md` + 대상 `interface.md` + 모범 코드(`gc_planner.rs`, `sync_planner.rs`)만 제공한 구조가 매우 잘 작동했다.
   - 실제로 M1-a~M1-e 워커가 스타일 편차 없이 균일한 2단 구조 코드를 생산했고, 대부분 1회 실행으로 계약 테스트와 `clippy`를 통과했다.
2. **기계적 차단 우선 (`Cargo.toml` + `clippy.toml` + 계약 테스트 `deny`):**
   - 프롬프트로 당부하면 쉽게 누락되는 항목(`unsafe`, `unwrap`/`expect`/`panic`/`todo`/`#[allow]`, `tokio::sync::Mutex`)을 컴파일 단계로 밀어내어 리뷰 부담을 크게 줄였다.
   - `c-01`에서 워커가 리드가 쓴 계약 테스트의 정렬 오류(한글 vs ASCII 바이트 순서)를 우회하지 않고 멈춰 보고한 사례는 `AGENTS.md`의 경계 규칙이 실질적으로 기능함을 보여 준다.

### 5.2 현행 원칙에서 드러난 모호함·마찰 (소폭 정비 권장)
1. **`as` 캐스팅 금지 범위의 모호함 (`engineering-rules.md` §3.2):**
   - 규범은 숫자 변환에 `as` 대신 `TryFrom`을 쓰라고만 되어 있어, `#[repr(u8)]` enum 판별자 추출(`codec.rs`의 `serializer as u8` 6곳)이 위반인지 허용인지 애매하다.
   - *권장:* "정수 폭·부호 변환은 `TryFrom` 필수, `#[repr(u8)]` enum 판별자 변환은 예외 허용(또는 `From<Enum> for u8` 구현)" 중 하나로 기준을 한 줄 명시한다.
2. **통합 테스트(`tests/*.rs`) 헬퍼와 `clippy.toml` 예외 범위 차이 (`engineering-rules.md` §7.2):**
   - `clippy.toml`의 `allow-expect-in-tests`·`allow-panic-in-tests`는 `#[test]` 함수와 `#[cfg(test)]` 모듈에만 적용되고, `tests/*.rs`의 비-`#[test]` 최상위 헬퍼 함수에는 적용되지 않는다(실제로 `contract_sync_planner.rs:204`에서 차단 발생).
   - *권장:* §7.2에 "통합 테스트 헬퍼는 `Result` 반환을 우선하고, 불가피한 `panic!`/`.expect()`에는 `#[expect(..., reason = "...")]`를 붙인다"는 안내를 한 줄 추가한다.
3. **워커 중복 코드 예방 힌트 (`d-01` → `d-02` 재실행 사례):**
   - `d-01`에서 워커가 동작은 맞지만 오류 변환·행 파싱을 약 20회 반복해 `d-02`로 중복 정리를 다시 돌려야 했다. `AGENTS.md`를 늘릴 필요는 없고, 리드가 DB/네트워크처럼 반복 보일러플레이트가 많은 작업 명세를 쓸 때만 "공통 오류 변환·행 매핑 루틴 분리"를 1줄 적어 주면 재실행 비용을 줄일 수 있다.

### 5.3 M2~M4 진입 시 규범에 보강해야 할 빈틈
M1은 메모리·로컬 SQLite 중심이었으므로, 실제 I/O·네트워크·데몬이 들어가는 M2~M4를 앞두고 [engineering-rules.md](../engineering-rules.md)에 아래 4개 영역이 아직 비어 있다.

1. **로깅 및 자격 증명 보호 규약 (M2 필수):**
   - §8 출처에 Microsoft Guidelines가 있고 `tracing`이 의존성에 들어 있지만, 본문에는 구조화 로깅 기준과 **R2 액세스 키·시크릿·서명 URL 마스킹(커스텀 `Debug` 구현으로 비밀값 유출 차단)** 규칙이 없다.
2. **네트워크 타임아웃·재시도·응답 크기 상한 (M2 필수):**
   - `CONSTITUTION.md` 제4조("자원 상한, 실패 경로 명시")의 구체화로서, §5에 파일 스트리밍 외에 **장부 해제 최대 크기(`MAX_MANIFEST_BYTES`), HTTP 연결/요청 타임아웃, 재시도(지수 백오프 + 최대 횟수 + 멱등 연산 한정)** 기준이 필요하다.
3. **파일시스템 경계 안전성 (M2~M3 필수):**
   - §1의 경로 분리 원칙은 좋지만, 실제 디스크 연동에서 결정해야 할 **심볼릭 링크 처리(무시/차단), Windows 예약어·대소문자 충돌, 실행 직전 TOCTOU 재확인** 기준이 현재 `plans/M1.md` 메모에만 흩어져 있다.
4. **종료·취소 안전성 (M3 필수):**
   - 백그라운드 데몬 종료(`Ctrl+C`/시그널) 시 진행 중인 임시 파일 쓰기·장부 커밋·SQLite 트랜잭션을 안전하게 마무리하는 취소 경계 규칙이 필요하다.

> **운용 원칙 유지 권고:** 위 보강 사항을 추가하더라도 **`AGENTS.md`는 현재의 얇은 분량(50줄 이내)을 유지**하고, 세부 기준은 `engineering-rules.md`(리드·어드바이저 리뷰용)와 기계적 린트(`Cargo.toml`·`clippy.toml`)에만 반영하는 현 원칙을 고수해야 한다.

---

## 6. 개선 과제 목록 (우선순위별)

| 우선순위 | 위치 | 항목 | 권장 조치 |
|---|---|---|---|
| **P1 (M2 착수 전/초반)** | `crates/meari-storage/src/codec.rs:124` | Zstd 해제 크기 상한 없음 | `MAX_MANIFEST_BYTES` 상수와 `Read::take`로 압축 폭탄 방어 + 초과 시 `CodecError::Compression` 테스트 추가 |
| **P1 (M2 착수 전/초반)** | `crates/meari-index/src/schema.rs:4-5` | SQLite `busy_timeout` 미설정 및 FK 제약 누락 | `PRAGMA busy_timeout = 5000;` 추가, M2 스키마 정비 시 `FOREIGN KEY (vault_id) REFERENCES vaults(vault_id)` 반영 검토 |
| **P1 (커밋 전 즉시)** | `docs/STATUS.md:10,68` · `README.md:8` | 진행 현황 문구 구버전 잔류 | M1 완료(56개 테스트, `todo`/`unimplemented` 린트 적용 완료) 기준으로 요약 문구 동기화 |
| **P1 (M2 착수 전)** | `docs/engineering-rules.md` | M2 I/O·네트워크·비밀값 로깅 규범 미비 | 로깅/자격 증명 마스킹, 네트워크 타임아웃·재시도·장부 크기 상한, `#[repr(u8)]` `as` 및 통합 테스트 헬퍼 예외 문구 보강 |
| **P2 (M2 구현 중)** | `crates/meari-engine/src/hasher.rs` | `Blake3Hasher` 전용 테스트 부재 및 버퍼 상한 없음 | 빈 입력·멀티청크·표준 BLAKE3 벡터 단위 테스트 추가, 버퍼 상한 검토 |
| **P2 (M2 구현 중)** | `crates/meari-storage/src/codec.rs` | 장부 내 중복 `(parent_dir, name)` 미검증 | `encode`/`decode` 정렬 직후 인접 중복 키 검사 추가 검토 |
| **P2 (M2~M4)** | `crates/meari/src/main.rs:53` | `inspect-manifest` CLI 미연동 | `EnvelopeManifestCodec::decode` 연결해 디버깅 도구 완성(`data-spec.md` §4) |
| **P3 (여유 시)** | `crates/meari-index/src/sqlite.rs:86-89` | `search_by_name`의 `LIKE '%...%'` 풀스캔 | 볼트 규모 증가 시 벤치마크 후 FTS5 또는 접두어 분기 검토 |
| **P3 (여유 시)** | `crates/meari-core/src/builtin/conflict_namer.rs:12-25` | 형제 목록 선형 탐색(`Vec::contains`) | `HashSet<String>`으로 교체해 불필요한 반복 탐색 제거 |

---

## 7. 결론 및 다음 권고

1. **M1 품질 결론:** 현재 M1 구현은 순수 정책, 스토리지 포맷/동시성, SQLite 트랜잭션 원자성, 다중 기기 통합 시나리오까지 **프로덕션 코어 기반으로서 매우 단단한 상태**다. 구조적 결함이나 계약 위반은 발견되지 않았으며, 3층 규범 체계(헌법·단일 규범·얇은 `AGENTS.md`+린트)도 M1에서 높은 실효성을 입증했다.
2. **즉시 할 일:** `docs/STATUS.md` §1·68줄과 `README.md` 8줄만 최신화한 뒤 M1-e 작업을 커밋한다.
3. **M2 계획 반영:** `docs/plans/M2.md` 수립 시 `plans/M1.md`의 "알려진 한계와 M2 메모"와 함께 본 평가서의 **P1·P2 항목**(규범 문서의 로깅·자격 증명 보호·네트워크 상한 보강, Zstd 해제 상한, SQLite `busy_timeout`, `Blake3Hasher` 테스트, `inspect-manifest` 연동)을 M2 초반 작업으로 편입하는 것을 권장한다.
