# 프로젝트 구현 및 검증 규범 (engineering-rules.md)

본 문서는 [코드 구성 헌법 (CONSTITUTION.md)](./CONSTITUTION.md) 수정 제1조~제3조 제3항의 위임에 따라 Meari의 경계 운용, Rust 작성 기준, 자동 검증 설정을 정하는 **단일 하위 규범**이다. 이전의 `CODING_STANDARDS.md`와 `RUST_GUIDELINES.md`를 흡수했고, 공개된 Rust 지침(§8 참고 출처)으로 보충했다.

* **누가 쓰는가:** 리드·어드바이저는 설계와 코드 리뷰 때 이 문서를 평가 기준표로 대조한다. 워커에게는 전문을 상시 주입하지 않고, [AGENTS.md](../AGENTS.md)의 최소 규칙, 작업 명세(대상 `interface.md`와 모범 코드), 린트(§7.2), 계약 테스트로 같은 기준을 강제한다.
* **문서 언어:** 설계 문서(`docs/`)는 한국어로 쓴다. 코드 안의 글과 커밋 메시지는 영어로 쓴다(§2.5).

---

## 0. 기본 컨셉: 기교 없는 구현 (헌법 제2조·제3조)

**가장 뻔한 코드를 쓴다.** 같은 일을 하는 방법이 여럿이면 줄 수가 적은 쪽이 아니라 처음 보는 사람이 가장 빨리 이해하는 쪽을 고른다.

* **판단 기준:** 이 함수를 처음 보는 사람(또는 AI)이 한 번 읽고 무슨 일을 하는지 말할 수 있는가. 아니라면 더 평범하게 다시 쓴다.
* **영리함은 측정 뒤에만:** 성능 기교(버퍼 재사용, 복잡한 이터레이터 조합, 할당 회피 트릭)는 병목이 측정된 루틴 안에서만, 이유를 주석 한 줄로 남기고 쓴다. 루틴 경계가 깔끔하면 그 안만 바꿀 수 있다.
* **타입으로 막되 타입 놀이는 하지 않는다:** 잘못된 상태와 실수를 타입으로 막는 것(§3)은 기본이다. 타입 수준 프로그래밍, 과한 제네릭, 트레이트 체조는 기교다.
* **다른 언어 관용구를 옮기지 않는다:** C#·Java·Python식 구조(예: `throw_if_null()` 같은 함수, 상속 흉내)를 그대로 옮기지 않고 Rust의 방식(`Option`, `Result`, `enum`, 소유권)으로 쓴다.

---

## 1. 아키텍처와 경계 운용 (수정 제1조)

* **기준 문서:** 모듈 책임은 [CONCEPT.md](./CONCEPT.md), 공통 원시 데이터 표현은 [data-spec.md](./data-spec.md), 모듈별 고정 입출력은 각 `docs/modules/<모듈>/interface.md`를 따른다.
* **판단과 집행의 분리 (헌법 제6조):** `meari-core`는 외부 I/O·DB·네트워크 없는 순수 도메인·트레이트·정책만 둔다(`builtin/`의 기본 정책 포함). `meari-storage`·`meari-index`는 `interface.md`에 고정된 계약만 구현하고, I/O를 조합하는 흐름은 `meari-engine`이 맡는다.
* **단방향 의존성:** 정책 계층에 SQLite 쿼리나 S3 헤더 같은 구현 세부사항이 새어 나오지 않게 한다.
* **교체 경계는 `dyn`, 나머지는 구체 타입:** `interface.md`에 정한 교체 축은 `Arc<dyn Trait>`로 주고받는다(`SyncEngine` 참고). `SyncEngine<S, C, I, P, …>`처럼 구조체에 제네릭 매개변수를 줄줄이 달지 않는다.
* **지금 필요한 것만 (헌법 제5조 제2항):** 현재 마일스톤에 쓰이지 않는 미래 대비 옵션, 빈 확장 훅, 미사용 설정을 만들지 않는다. `interface.md`의 교체 축 외에는 구현체가 하나뿐인 `trait`을 만들지 않는다. 알맹이 없이 호출만 넘기는 중계 계층을 두지 않는다.
* **기존 구조 우선:** 새 기능은 기존 크레이트·트레이트 경계 안에서 해결한다. 크레이트는 `crates/` 아래 형제로 두고 중첩하지 않는다.
* **두 종류의 경로를 섞지 않는다:** 볼트 상대 경로는 `/`로 구분한 `String`(`EntryKey`, `split_rel_path`)이고, OS 경로만 `Path`·`PathBuf`다. 둘 사이 변환은 한 곳에서만 한다. 내부 경로는 Windows와 Linux에서 똑같이 `/` 기준이다.
* **설계 문서–코드 정합성:** 기존 계약 밖의 동작이 필요하면 먼저 해당 `interface.md`의 입출력과 규칙부터 개정한 뒤 구현체를 맞춘다. 문서와 코드를 어긋난 채로 두지 않는다.

---

## 2. 코드 구조와 서술 (헌법 제3조·제7조)

### 2.1 상위 목차 함수 → 하위 실무 함수
코드를 열었을 때 **모듈의 역할 → 제공하는 기능 → 기능을 이루는 루틴**이 위에서 아래로 드러나야 한다.

1. **모듈:** 명확한 책임 단위 하나를 맡는다(예: `codec`, `sqlite`, `sync_planner`).
2. **기능(상위 목차 함수):** 모듈이 외부에 제공하는 동작(`pub` 함수·트레이트 구현)을 파일 위쪽에 둔다. 세부 로직을 늘어놓지 않고 어떤 루틴을 어떤 순서로 조합하는지만 보이게 쓴다.
3. **루틴(하위 실무 함수):** 기능 아래에 호출 순서대로 둔다. 특정 호출자의 큰 문맥에 기대지 않고 최소한의 입력만 받아 한 가지 일을 끝내는 부품으로 쓴다. 의미 있는 처리 단계 단위로만 나누고, 1~2줄짜리 연산까지 억지로 쪼개지 않는다.
4. 여러 흐름에서 같이 쓰는 루틴은 공용 하위 모듈로 옮긴다.

```text
[모듈] codec.rs
  ├── [기능] encode(&self, manifest)   ← 외부 계약·전체 흐름이 한눈에 보임
  │     ├── [루틴] serialize_payload(...)
  │     ├── [루틴] compress_payload(...)
  │     └── [루틴] write_envelope(...)
  └── [기능] decode(&self, raw_bytes)
        ├── [루틴] parse_envelope(...)
        └── ...
```

**모범 코드:** `crates/meari-core/src/builtin/gc_planner.rs`(작은 예)와 `sync_planner.rs`(큰 예: "모으기 → 키별 판정 → 하위 일관성 → 계획 만들기 → 안전 브레이크")가 이 구조의 기준점이다. 새 모듈은 이 둘의 구조와 이름 짓는 방식을 따른다.

### 2.2 평탄한 제어 흐름
* 깊은 중첩(`if`/`match` 3~4단 이상) 대신 조기 반환(`return`, `?`, `let … else`)으로 핵심 경로를 왼쪽에 둔다.
* 분기와 반복은 흐름이 한눈에 보이는 `for`, `match`, `if let`으로 쓴다.

### 2.3 이터레이터와 매크로
`map`·`filter`·`collect` 한두 단계와 `collect::<Result<Vec<_>, _>>()`는 괜찮다. 단계가 셋을 넘거나 클로저 안에 분기·에러 처리가 섞이면 평범한 `for` 루프로 쓴다. 줄 수를 줄이려고 `macro_rules!`를 만들지 않는다.

```rust
// 나쁨
let records = rows.iter().filter(|r| !r.is_dir).map(parse_row)
    .try_fold(Vec::new(), |mut acc, r| { acc.push(r?); Ok::<_, IndexError>(acc) })?;

// 좋음
let mut records = Vec::new();
for row in rows {
    if row.is_dir {
        continue;
    }
    records.push(parse_row(row)?);
}
```

### 2.4 이름
* 설계 문서의 용어를 그대로 식별자로 쓴다(`EntryKey`, `base_removals`, `TrashEntry`).
* 대소문자는 Rust 관례를 따른다: 타입·트레이트는 `UpperCamelCase`, 함수·모듈은 `snake_case`, 상수는 `SCREAMING_SNAKE_CASE`. 약어도 한 단어로 본다(`Uuid`). 다만 이미 계약에 정해진 이름(`ETag`)은 그대로 둔다.
* 변환 함수 이름으로 비용을 드러낸다: `as_*`(공짜, 빌림 → 빌림), `to_*`(비용 있음, 새 값을 만듦), `into_*`(소유권을 소비). 예: `TaggedHash::to_tagged_bytes()`.
* 단순 getter에는 `get_` 접두사를 붙이지 않는다.
* `Manager`, `Service`, `Factory` 같은 뜻 없는 이름을 쓰지 않는다.

### 2.5 주석과 문서
* **언어:** 코드 안의 글(주석, doc 주석, 에러·로그 메시지)과 커밋 메시지는 **영어**로 쓴다. `scripts/`의 하네스는 출력을 리드와 사용자가 읽으므로 한국어를 쓴다.
* **"왜"만 쓴다:** 코드로 이미 드러나는 내용에는 주석을 달지 않는다. 순서가 중요한 이유, 비직관적인 제약, 우회 이유처럼 꼭 필요한 곳에만 짧게 쓴다. 긴 배경·설계 의도는 소스에 쌓지 않고 `docs/`에 쓴다.
* **매직 값:** 의미 있는 숫자·문자열은 이름 있는 상수로 두고, 왜 그 값인지를 doc 주석에 적는다(예: `MANIFEST_HEADER_LEN`, `DEFAULT_HASH_BUFFER_BYTES`).
* **doc 주석:** 공개 항목의 첫 문장은 한 줄 요약으로 쓴다. 공개 모듈에는 `//!` 설명을 둔다. 실패·패닉 조건이 자명하지 않으면 함께 적는다.
* **설계 일지 금지:** 코드 주석과 doc 주석에 작업 과정, 자기 보고, 변경 이력을 쓰지 않는다. 최종 상태만 설명한다.

### 2.6 단일 진실 공급원
오브젝트 키 규칙, 봉투 헤더 상수, SQL 스키마, API DTO, 규칙 목록(예: 필터 이름 목록), 판정 조건(예: GC 만료 판정)은 한 곳에만 정의하고 나머지는 그것을 쓴다.

---

## 3. 타입과 데이터 (헌법 제4조)

### 3.1 불가능한 상태를 표현 불가능하게
모순된 조합이 가능한 `bool`·`Option` 묶음 대신 `enum`으로 유효한 상태만 허용한다.

```rust
// 나쁨: is_loading == true 이면서 error == Some(..) 인 상태를 만들 수 있다
struct Fetch {
    is_loading: bool,
    error: Option<String>,
    data: Option<VaultManifest>,
}

// 좋음: 네 상태 중 정확히 하나만 가능하다
enum Fetch {
    Idle,
    Loading,
    Ready(VaultManifest),
    Failed(StorageError),
}
```
Meari의 예: `SyncPlanOutput::{Ready, Hold}`, `FilterDecision::{Allow, Ignore(reason)}`, `WriteCondition`.

### 3.2 타입으로 실수를 막기
* **뉴타입:** 순서를 헷갈리기 쉬운 문자열·숫자는 감싼다(`ETag(String)`, `TaggedHash`, `EntryKey`). 불변식을 가진 뉴타입은 실패할 수 있는 생성자를 둔다(`TaggedHash::from_tagged_bytes`가 `Option`을 반환하듯).
* **의미 있는 인자:** 뜻이 드러나지 않는 `bool`·`Option` 인자 대신 `enum`이나 전용 타입을 쓴다.
* **검증은 경계에서 한 번:** 외부 입력(파일 경로, 장부 바이트, SQL 행)은 경계에서 검증하고, 검증된 값은 타입으로 들고 다닌다.
* **`match` 완전성:** 우리 크레이트의 `enum`을 `match`할 때 `_ =>`로 뭉뚱그리지 않는다. 새 변형이 추가되면 처리하지 않은 곳을 컴파일러가 알려줘야 한다.
* **정수 변환:** `as` 캐스팅 대신 `TryFrom`이나 `checked_*`·`saturating_*`를 쓴다. 예외는 `#[repr(u8)]` 같은 정수 표현을 가진 우리 `enum`의 판별자를 꺼내는 `as`뿐이다(`SerializerId::Postcard as u8`). 값이 잘리거나 부호가 바뀔 수 없기 때문이다.
  ```rust
  let size = i64::try_from(entry.size)
      .map_err(|_| IndexError::Backend(format!("size out of range: {}", entry.size)))?;
  let expires_at = trash.deleted_at_ms.saturating_add(retention_ms);
  ```

### 3.3 표준 트레이트
* 공개 타입은 `Debug`를 구현한다. `Clone`, `PartialEq`, `Eq`, `Default`, `Hash`, `Ord`도 의미가 맞으면 갖춘다.
* 변환은 `From`·`TryFrom`으로 구현한다. `Into`는 `From`에서 자동으로 생기므로 직접 구현하지 않는다. 사람이 읽을 출력은 `Display`로 한다.
* `Deref`는 스마트 포인터에만 구현하고, 상속 흉내나 자동 변환 용도로 쓰지 않는다.
* 공개 타입과 `async` 함수가 돌려주는 future는 `Send`가 되게 한다(`tokio` 멀티스레드 런타임에서 옮겨 다닐 수 있어야 한다).

### 3.4 소유권과 가시성
* **받을 땐 빌리고, 돌려줄 땐 소유한다:** 매개변수는 `&String` 대신 `&str`, `&Vec<T>` 대신 `&[T]`, `&PathBuf` 대신 `&Path`를 받는다. 반환은 `String`, `Vec<T>` 같은 소유 타입으로 한다.
* **borrow checker 에러는 이 순서로 푼다:** ① 빌림(`&`)으로 바꿀 수 있는지 본다 → ② 데이터 흐름을 정리한다(값을 먼저 꺼내 두기, 함수 나누기) → ③ 그래도 복잡하면 소유 타입으로 단순하게 간다(이 단계의 `.clone()`은 정상) → ④ `Arc<Mutex<_>>`는 여러 태스크가 정말 같은 상태를 바꿔야 할 때만 쓴다.
* **억지 라이프타임·제네릭 금지:** 병목이 아닌데 `<'a, 'b, T: AsRef<Path> + …>`처럼 시그니처를 꼬지 않는다. 라이프타임이 두 개 이상 필요해지면 소유 타입으로 바꾼다. 계약에 이미 정해진 입력 타입(`SyncPlanInput<'a>` 등)은 예외다.
* **가변성·가시성 최소화:** `let`(불변)이 기본이고 `mut`는 필요한 곳에만 쓴다. 공개 범위는 기본 private → 크레이트 내부는 `pub(crate)` → 외부 계약만 `pub`. 공개 항목은 한 경로로만 노출한다.

---

## 4. 오류와 패닉 (헌법 제4조)

* **라이브러리 오류:** `meari-core`, `meari-storage`, `meari-index`, `meari-engine`은 `thiserror`로 상황별 오류 `enum`을 정의한다. `Box<dyn Error>`나 `()`를 오류 타입으로 쓰지 않는다.
* **오류 타입의 조건:** `std::error::Error` + `Debug` + `Display`를 갖추고 `Send + Sync + 'static`이 되게 한다. `Display` 메시지는 소문자로 시작하고 마침표 없이 짧게 쓴다(예: `"object not found"`, `"index backend error: {0}"`).
* **원인 보존:** 하위 오류는 `#[from]`·`#[source]`로 원인을 이어 붙인다. 외부 크레이트 오류를 감싸거나 맥락을 더할 때는 `map_err`를 쓴다. 오류를 문자열로만 바꿔 원인을 버리는 것은 계약이 그렇게 정한 경우(예: `IndexError::Backend(String)`)에만 한다.
* **바이너리 오류:** 최상위 바이너리(`meari`)만 오류를 사람이 읽을 메시지로 출력하고 종료 코드를 돌려준다. 이를 위해 `anyhow` 같은 크레이트가 필요하면 먼저 승인받는다.
* **패닉은 "즉시 중단"에만:** 패닉은 프로그래밍 버그와 계약 위반을 알릴 때만 쓴다. 외부 입력, 파일, 네트워크, DB에서 올 수 있는 실패는 모두 `Result`로 돌려준다. 의도적인 패닉(`assert!`, `unreachable!`)에는 이유와 관련 값을 메시지로 남긴다.
* **프로덕션 코드 금지:** `.unwrap()`, `.expect()`, 검증 없는 인덱싱(`v[i]`)을 쓰지 않는다. `?`, `let … else`, `.get(i)`로 처리한다(`unwrap_used`·`expect_used`는 린트가 막는다, §7.2). 테스트 코드에서는 실패 이유를 적은 `.expect("…")`를 쓴다.
* **오류를 삼키지 않는다:** `Result`를 `let _ =`나 `.ok()`로 버리지 않는다. 정말 무시해도 되는 경우만 이유를 주석으로 남긴다.
* **데몬 런타임:** 모든 오류는 `Result`로 올려 상위에서 재시도 큐에 넣거나 이슈 보관함(Inbox)에 기록한다.

---

## 5. 동시성·비동기·자원 (수정 제2조)

* **고정 버퍼 스트리밍:** 볼트 사용자 파일의 입출력은 고정 크기 청크 버퍼와 스트림(`AsyncRead`/`AsyncWrite`)으로 처리하고, 파일 본문을 `Vec<u8>`로 통째로 적재하지 않는다. 병렬 전송은 세마포어로 동시성 상한을 둔다. (테스트 전용 `InMemoryObjectStore`는 예외)
* **`async` 안에서 블로킹 금지:** `rusqlite` 호출(`StateIndex`는 동기 계약), 대용량 `zstd` 압축, 큰 파일 해싱, `std::fs`는 `tokio::task::spawn_blocking` 안에서 하거나 `tokio::fs`를 쓴다. 오래 걸리는 CPU 작업을 `async` 함수 안에서 그대로 돌리지 않는다.
* **락:** 짧게 잡고 `.await`를 넘기지 않는 락은 `std::sync::Mutex`를 기본으로 쓴다. 가드를 쥔 채 `.await`하지 않는다(데드락, `Send` 컴파일 오류의 원인. clippy `await_holding_lock`이 잡는다). 가드를 `.await` 너머로 들고 가야 하는 드문 경우에만 `tokio::sync::Mutex`를 쓴다.
  ```rust
  // 나쁨: 가드가 살아 있는 채로 await
  let guard = state.lock().map_err(lock_error)?;
  let meta = store.head(&guard.manifest_key).await?;

  // 좋음: 필요한 값만 꺼내고 가드는 블록 끝에서 해제
  let manifest_key = {
      let guard = state.lock().map_err(lock_error)?;
      guard.manifest_key.clone()
  };
  let meta = store.head(&manifest_key).await?;
  ```
* **순수 코드는 동기로:** 순수 정책(`SyncPlanner` 등)과 계산 코드에는 `async`를 붙이지 않는다.
* **소유권 기반 자동 정리 (RAII):** 파일 핸들, 임시 파일(`tempfile`), 락 가드, 세마포어 허가권은 스코프를 벗어나면 `Drop`으로 풀린다. 수동 해제 코드를 쓰지 않고, 일찍 풀어야 하면 블록 `{ ... }`으로 스코프를 좁힌다.
* **비파괴 순서:** 로컬 반영은 임시 파일 작성 → 해시 검증 → 원자적 이름 변경(Atomic Rename) 순서, 원격 반영은 블롭 선행 업로드 → `If-Match` 장부 커밋 순서를 지킨다.

### 5.1 로그와 비밀값
* **비밀값 뉴타입:** 비밀값(R2 비밀 키 등)은 `Debug`·`Display`가 가려진(`***`) 뉴타입으로만 들고 다닌다. 비밀값을 담는 구조체는 `#[derive(Debug)]` 대신 `Debug`를 직접 구현한다. 외부 크레이트 빌더·클라이언트의 `Debug` 출력은 믿지 않고 로그·오류 메시지에 넣지 않는다.
* **로그에 남기지 않는 것:** 자격 증명, 서명된 URL, 파일 내용. 외부 오류를 문자열로 감쌀 때도 이것들이 섞이지 않는지 확인한다.
* **구조화 필드:** `tracing`에는 메시지 문장 대신 필드로 남긴다: `vault_id`, 오브젝트 키 또는 볼트 상대 경로, 바이트 수, 시도 횟수.
  ```rust
  tracing::info!(vault_id, key = %blob_key, bytes = size, "blob uploaded");
  ```

### 5.2 네트워크
* **타임아웃:** 모든 원격 호출에 연결 타임아웃을 둔다. 큰 본문을 주고받는 요청(블롭)은 전체 시간 제한 대신 유휴 타임아웃(데이터가 일정 시간 오가지 않으면 실패)을 쓰고, 작은 요청(장부, `HEAD`)에만 전체 시간 제한을 둔다.
* **재시도:** 멱등 연산(`HEAD`, `GET`, 내용 주소 블롭의 무조건 `PUT`, `DELETE`)만 자동 재시도한다. 지수 백오프와 최대 횟수·최대 시간을 둔다. 조건부 쓰기(장부의 `If-Match`·`If-None-Match`)는 자동 재시도하지 않는다. 결과를 모르면 상위(엔진)가 다시 읽어 판단한다.
* **크기 상한:** 메모리에 통째로 담는 응답(장부)은 상한(`MAX_MANIFEST_BYTES`)을 넘는 순간 읽기를 멈추고 오류로 끝낸다. 읽는 쪽과 쓰는 쪽이 같은 상수를 쓴다(자기가 못 읽는 장부를 쓰지 않도록).
* **반쪽 객체 금지:** 업로드는 본문을 끝까지 오류 없이 읽었고 길이가 맞을 때만 확정되게 한다. 멀티파트는 실패하면 중단(abort)한다.
* **평문 HTTP 금지:** 원격 연결은 HTTPS만 쓴다. 평문 HTTP는 루프백 주소이거나 테스트 설정으로 명시했을 때만 허용한다.

### 5.3 파일시스템과 이름
* **심볼릭 링크:** 심볼릭 링크·정션은 따라가지 않는다. 스캔에서 건너뛰고 보고한다.
* **임시 파일 경유 쓰기:** 같은 폴더의 임시 파일(`.meari-` + 영숫자 6자 + `.tmp`)에 쓰고 `sync_all` → 내용 확인 → 원자적 이름 바꾸기.
  * **동기화에서 빼기:** 엔진은 `.meari-*.tmp` 이름을 경로 필터와 상관없이 세 쪽(Local·Base·Remote) 모두에서 빼고 해시하지 않는다.
  * **남은 파일 지우기:** 비정상 종료로 남은 것은 다음 라운드가 스캔 직후 지운다. 정확한 모양인 일반 파일만 지운다. 라운드는 볼트 잠금 안에서만 돌므로 스캔 때 보이는 임시 파일은 모두 앞선 라운드가 남긴 것이다.
* **덮어쓰지 않기:** `std::fs::rename`은 대상이 있으면 조용히 덮어쓴다. 새 경로로 옮길 때는 대상이 없을 때만 성공하는 방법(`tempfile`의 `persist_noclobber` 등)을 쓰고, 기존 파일을 덮어쓰는 이름 바꾸기는 직전 재확인을 통과했을 때만 한다.
* **직전 재확인:** 로컬 파일을 지우거나 덮어쓰거나 이름을 바꾸기 직전에 현재 상태가 판정 당시와 같은지 확인한다(TOCTOU). 다르면 그 항목만 건너뛰고(오류가 아님) 보고한다.
* **지우기:** 폴더는 하위부터, 빈 폴더만 지운다(`remove_dir`). `remove_dir_all`은 쓰지 않는다.
* **읽지 못한 것은 "없는 것"이 아니다:** 권한·잠금 때문에 읽지 못한 파일이나 폴더를 목록에서 빼면 삭제로 판정된다. "알 수 없음"으로 남겨 그 항목을 건드리지 않게 한다.
* **이름 검증:** 원격에서 온 이름은 경로 구성 요소 하나로 검증한다.
  * 공통 규칙(모든 OS에서 거부): 빈 이름, `/`, `\`, NUL, `.`, `..`.
  * Windows 규칙(Windows에서 실행할 때 적용): `<>:"|?*`, 제어 문자, `CON`·`PRN`·`AUX`·`NUL`·`COM1`~`COM9`·`LPT1`~`LPT9`(확장자가 붙어도), 끝의 점·공백.
  * 검증 함수는 Windows 규칙 적용 여부를 인자로 받는 순수 함수로 두어 모든 OS에서 테스트한다. 다른 OS로 퍼지는 이름(기기 이름 → 충돌 사본 이름)은 항상 Windows 규칙까지 적용한다.
* **볼트 폴더 무오염:** 볼트 폴더 안에 meari의 상태·잠금 파일을 만들지 않는다(반영 중인 임시 파일만 예외). 상태는 OS 앱 데이터 경로에 두고, Windows에서는 로밍되지 않는 `%LOCALAPPDATA%`를 쓴다.

### 5.4 종료와 취소
데몬은 언제든 종료 신호를 받거나 강제로 죽을 수 있다. 두 경우 모두 원격·로컬·인덱스가 망가지지 않아야 하고, 다음 실행이 수렴해야 한다.

* **비정상 종료 안전성이 바닥이다:** 로컬 쓰기는 임시 파일 → 원자적 교체, 인덱스는 SQLite 트랜잭션, 원격은 블롭 선행 + 장부 원자적 `PUT`이다. 그래서 어느 순간에 프로세스가 죽어도 다음 라운드가 수렴한다. 이 성질을 깨는 코드(여러 단계에 걸친 수동 정리가 필요한 중간 상태)를 넣지 않는다. 취소는 이 바닥 위에서 "빨리, 깔끔하게" 멈추기 위한 장치다.
* **협조적 취소:** 오래 걸리는 비동기 작업은 `CancellationToken`(`tokio-util`)을 받고, 취소할 수 있는 대기는 `tokio::select!`로 토큰과 함께 기다린다. 취소는 오류(`Cancelled`)로 위에 알리고, 삼키지 않는다.
* **구간을 나눈다:** 동기화 라운드는 세 구간이다.
  * **커밋 전 (취소 가능):** 장부 읽기, 블롭 확인·업로드는 진행 중인 요청을 즉시 버려도 된다. 원격 장부가 바뀌지 않았으므로 무변경이고, 이미 올라간 블롭은 고아로 남을 뿐이다.
  * **커밋 (취소 불가):** 조건부 장부 `PUT`과 결과를 알기 위한 다시 읽기(K2)는 끊지 않는다. 끊으면 커밋이 반영됐는지 모르는 채 멈춘다. 이 구간의 길이는 장부 클라이언트의 전체 시간 제한이 묶는다.
  * **커밋 뒤 (마무리 필수):** 로컬 지우기, 충돌 사본 이름 바꾸기, 폴더 만들기, 인덱스 기록은 끝까지 한다. 오래 걸릴 수 있는 다운로드만 멈춘다. 블롭 요청을 기다리거나 본문을 받고 `sync_all`·해시 확인을 하는 중이면 바로 멈추고 임시 파일을 지운다. 검증을 마친 파일은 교체까지 끝낸다(교체한 뒤에 멈추면 파일과 인덱스가 어긋난다). 받지 못한 키는 건너뛴 키로 보고하고 `last_etag`를 올리지 않는다.
* **버려도 안전한 future:** 취소할 수 있는 구간의 future는 중간에 버려져도 정리가 `Drop`으로 끝나야 한다(임시 파일, 파일 잠금, 세마포어 허가, 롤백되는 트랜잭션). 버려지면 반쪽 상태가 남는 작업은 취소할 수 없는 구간에 둔다.
* **`spawn_blocking`은 멈출 수 없다:** 블로킹 작업(큰 파일 해시 등)은 시작하면 끝날 때까지 돈다. 취소 확인은 그 앞뒤에서 하고, 결과를 버려도 부작용이 없는 작업만 기다리지 않고 버린다.
* **종료 순서:** 신호를 받음 → 새 작업을 시작하지 않음 → 도는 작업에 취소를 건다 → 유예 시간(기본 30초)까지 기다림 → 프로세스를 끝냄. 유예가 지나면 도는 `spawn_blocking`을 기다리지 않고 끝낸다(tokio 런타임을 그냥 drop하면 블로킹 작업을 기다린다). 그 뒤는 비정상 종료 안전성에 맡긴다.
* **시험:** 취소 지점마다 "원격·로컬·인덱스 무변경" 또는 "다음 라운드에서 손실 없이 수렴"을 장애 주입 테스트로 확인한다.

---

## 6. 의존성과 툴체인

* **의존성:** 루트 `Cargo.toml`의 `[workspace.dependencies]`에 있는 크레이트만 `{ workspace = true }`로 쓴다. 새 크레이트나 새 feature가 필요하면 먼저 승인받는다. 공유 설정(버전, 린트)은 워크스페이스 루트에 둔다.
* **에디션과 최소 버전:** Edition 2024, 최소 Rust 버전 `rust-version = "1.91"`을 지킨다(M2에서 `File::try_lock` 때문에 1.85 → 1.89, M3에서 `notify` 9.0 때문에 1.91로 올렸다). 더 새 버전에서 안정화된 API는 clippy(`incompatible_msrv`)가 잡는다. 툴체인은 최신 stable을 따르고, 업데이트로 생긴 새 경고는 리드가 별도 커밋으로 고친다.
* **API를 추측하지 않는다:** 크레이트 API가 확실하지 않으면 `Cargo.lock`에 고정된 버전의 실제 소스(`~/.cargo/registry/src/`)나 `cargo doc`으로 확인한다. 둘 다 네트워크 없이 된다.
* **테스트 전용 기능:** 테스트에서만 쓰는 구현(`InMemoryObjectStore`, `open_in_memory`)은 `test-utils` 기능 뒤에 둔다. 통합 테스트(`tests/`)가 이를 쓰도록 각 크레이트는 자기 자신을 `test-utils`와 함께 dev-dependency로 둔다.

---

## 7. 자동 검증과 명세 확인 (수정 제3조)

### 7.1 통과선 (워커와 리드 공통)
```
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
포맷은 `cargo fmt`, 관용구는 `cargo clippy`가 정답이다. 스타일로 논쟁하지 않는다.

### 7.2 린트 설정
워크스페이스 루트 `Cargo.toml`과 `clippy.toml`로 위험한 문법을 컴파일 단계에서 막는다.

```toml
# Cargo.toml
[workspace.lints.rust]
unsafe_code = "forbid"
non_ascii_idents = "forbid"
rust_2018_idioms = { level = "deny", priority = -1 }
missing_debug_implementations = "warn"   # 트레이트 객체를 담은 타입은 Debug를 직접 구현

[workspace.lints.clippy]
all = { level = "warn", priority = -1 }
pedantic = { level = "warn", priority = -1 }
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
dbg_macro = "deny"
todo = "deny"
unimplemented = "deny"
allow_attributes = "deny"
allow_attributes_without_reason = "deny"
print_stdout = "deny"            # 출력은 tracing이나 명시한 writer로
print_stderr = "deny"
exit = "deny"                    # 종료는 바이너리의 ExitCode만
mem_forget = "deny"
await_holding_lock = "deny"
let_underscore_must_use = "deny" # §4 오류를 삼키지 않는다
indexing_slicing = "deny"        # §4 검증 없는 인덱싱 금지
string_slice = "deny"            # 문자열 바이트 범위 자르기도 같은 이유로
wildcard_enum_match_arm = "deny" # §3.2 enum을 _ =>나 이름 붙인 나머지 갈래로 뭉뚱그리지 않는다
clone_on_ref_ptr = "deny"        # §5 Arc::clone(&x)로 공유를 드러낸다
# 계약이 정한 이름·문서 형식과 겹치는 pedantic 항목만 끈다
module_name_repetitions = "allow"
missing_errors_doc = "allow"
missing_panics_doc = "allow"
must_use_candidate = "allow"
```
```toml
# clippy.toml — 테스트 예외, 도메인 고유명사, 기본 Mutex 강제
allow-expect-in-tests = true
allow-unwrap-in-tests = false
allow-panic-in-tests = true
allow-dbg-in-tests = true
allow-print-in-tests = true
allow-indexing-slicing-in-tests = true
type-complexity-threshold = 200
doc-valid-idents = ["SQLite", "MinIO", "Cloudflare", "HTMX", ".."]
disallowed-types = [
    { path = "tokio::sync::Mutex", reason = "prefer std::sync::Mutex unless the guard must be held across .await (engineering-rules §5)" },
]
```
* `todo!()`·`unimplemented!()` 자리표시는 커밋하지 않는다. 계약 테스트를 먼저 쓸 때 필요한 뼈대도 구현을 맡기기 전 짧은 기간에만 두고, 그 사이 검증은 워커 실행 중에만 일어나므로 린트에 걸리지 않게 한다(뼈대가 필요하면 리드가 해당 작업과 같은 턴에 워커를 띄운다).
* 이 구성은 공개 저장소 rust-magic-linter(AI 보조 개발용 엄격한 clippy 설정)를 참고해 2026-11-27에 보강했다. 그쪽에서 가져오지 않은 것과 이유: `panic_in_result_fn`(`Result`를 돌려주는 테스트의 `assert!`에 걸리는데 테스트 예외 설정이 없다. 프로덕션의 패닉은 `panic`·`unwrap_used` 등이 이미 막는다), `nursery`·`cargo` 그룹(오탐과 메타데이터 요구가 많다), `cognitive_complexity`(nursery. 프로덕션 코드는 기준 15에서 걸리는 곳이 없고 긴 시나리오 테스트만 걸린다. 함수 길이는 pedantic의 `too_many_lines`가 본다), 그쪽이 끄는 pedantic 항목들(`cast_*`, `doc_markdown` 등은 우리 규범상 켜 둔다).
* 경고를 `#[allow(...)]`나 `unsafe`로 덮지 않고 근본 원인을 고친다. 정말 불가피하면 가장 좁은 범위에 `#[expect(lint, reason = "...")]`로 이유를 남긴다(`#[expect]`는 경고가 사라지면 알려 준다). `unsafe`는 워크스페이스에서 `forbid`다.
* `clippy.toml`의 테스트 예외는 `#[test]` 함수와 `#[cfg(test)]` 모듈에만 적용되고, 통합 테스트(`tests/*.rs`)의 일반 보조 함수에는 적용되지 않는다. 보조 함수는 `Result`를 돌려주고 `?`로 전파하는 것을 먼저 고려하고, 불가피한 `panic!`·`.expect()`에는 `#[expect(clippy::panic, reason = "...")]`처럼 이유를 남긴다(`assert!` 계열은 린트 대상이 아니다).

### 7.3 계약 테스트
* **테스트할 대상 (버그·데이터 유실 비용이 큰 계약):**
  * 순수 정책: `SyncPlanner`(3-Way 판정·충돌 비파괴·대량 변경 보류), `GcPlanner`(참조 안전성), `ConflictNamer`, `PathFilter`
  * 경계·포맷: `ManifestCodec`(봉투 왕복 동치성·정렬 불변식), `ObjectStore`(`If-Match` 412 경합), `StateIndex`(직속 리스팅·트랜잭션 롤백)
* **방식:** 리드가 `interface.md`의 불변식을 `crates/<크레이트>/tests/contract_*.rs`로 먼저 쓰고, 워커는 이를 고치지 못한다. 상태 조합이 많은 판정은 기대 동작 표와 전수 열거로 검사한다(예: `contract_sync_planner.rs`의 64개 조합).
* **개수 절제:** 정상 1개와 핵심 경계·실패 사례만 쓴다. 같은 분기를 값만 바꿔 복붙하지 않는다.
* **금지 대상:**
  * 단순 getter·setter, `#[derive(...)]` 동작, 외부 크레이트 자체 동작(`serde`, `blake3` 등)
  * 구현 세부에 묶인 깨지기 쉬운 목(Mock) 테스트
  * 동어반복 테스트: 상수를 다시 적거나 구현의 분기를 그대로 따라 쓰는 테스트. 관찰할 수 있는 동작과 불변식을 검사한다.
* **위치:** 공개 API만 쓰는 테스트는 `tests/`에, 내부 루틴의 경계 사례는 해당 파일의 `#[cfg(test)] mod tests`에 둔다.

### 7.4 끝내기 전 점검표
- [ ] §7.1 통과선 세 명령 통과
- [ ] 프로덕션 코드에 `unwrap`·`expect`·`as` 숫자 캐스팅·검증 없는 인덱싱 없음
- [ ] `async` 함수 안에 블로킹 호출 없음, 락 가드를 쥔 채 `.await` 없음
- [ ] 취소할 수 있는 대기는 커밋 전 구간에만 있음, 버려져도 `Drop`으로 정리됨 (§5.4)
- [ ] 우리 크레이트 `enum`의 `match`에 `_ =>` 없음
- [ ] 이유 없는 `.clone()`·`Arc<Mutex<_>>`·라이프타임·제네릭 없음
- [ ] 새 의존성 없음 (있다면 승인받음)
- [ ] 코드 안의 글은 영어, 주석은 "왜"만

---

## 8. 참고 출처

* [Rust API Guidelines — Checklist](https://rust-lang.github.io/api-guidelines/checklist.html): 이름(C-CASE, C-CONV, C-GETTER), 오류 타입(C-GOOD-ERR), 뉴타입(C-NEWTYPE, C-CUSTOM-TYPE), 표준 트레이트(C-COMMON-TRAITS, C-CONV-TRAITS, C-DEBUG), `Send`·`Sync`(C-SEND-SYNC)
* [Microsoft Pragmatic Rust Guidelines](https://microsoft.github.io/rust-guidelines/): 패닉과 오류의 구분(M-PANIC-IS-STOP, M-PANIC-ON-BUG), 매직 값 문서화(M-DOCUMENTED-MAGIC), `#[expect]` 사용(M-LINT-OVERRIDE-EXPECT), 동어반복 테스트 금지(M-TAUTOLOGICAL-TESTS), 테스트 전용 기능 분리(M-TEST-UTIL), 설계 일지 금지(M-NO-META-DESIGN-DOCUMENTATION), 다른 언어 관용구 금지(M-RUST-SHAPED)
* [Clippy Lint Configuration](https://doc.rust-lang.org/clippy/lint_configuration.html): `allow-unwrap-in-tests`·`allow-expect-in-tests`(기본값 `false`, 테스트 함수와 `#[cfg(test)]`에 적용)
* [Tokio `Mutex` 문서](https://docs.rs/tokio/latest/tokio/sync/struct.Mutex.html): 기본은 표준 라이브러리 `Mutex`, 가드를 `.await` 너머로 들고 가야 할 때만 비동기 `Mutex`
