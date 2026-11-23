# Meari Rust 가이드라인 (RUST_GUIDELINES.md)

이 문서는 [CODING_STANDARDS.md](./CODING_STANDARDS.md)를 Rust 언어 수준으로 구체화한 규칙이다. 사람과 에이전트(리드·워커) 모두에게 적용한다.

---

## 0. 기본 컨셉: 기교 없는 구현

**가장 뻔한 코드를 쓴다.** 같은 일을 하는 방법이 여럿이면 줄 수가 적은 쪽이 아니라, 처음 보는 사람이 가장 빨리 이해하는 쪽을 고른다.

* **판단 기준:** 이 함수를 처음 보는 사람(또는 AI)이 한 번 읽고 무슨 일을 하는지 말할 수 있는가. 아니라면 더 평범하게 다시 쓴다.
* **영리함은 측정 뒤에만:** 성능 기교(버퍼 재사용, 복잡한 이터레이터 조합, 할당 회피 트릭)는 병목이 측정된 루틴 안에서만, 이유를 주석 한 줄로 남기고 쓴다. 루틴 경계가 깔끔하면 그 안만 바꿀 수 있다(CODING_STANDARDS §1).
* **타입으로 막되 타입 놀이는 하지 않는다:** 잘못된 상태와 실수를 타입으로 막는 것(§1)은 기교가 아니라 기본이다. 반대로 타입 수준 프로그래밍, 과한 제네릭, 트레이트 체조는 기교다.

---

## 1. 핵심 철학 4가지

### ① 불가능한 상태를 표현 불가능하게 (Make Illegal States Unrepresentable)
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

### ② 명시성 우선 (Explicit over Implicit)
숨겨진 예외, 숨겨진 `null`, 암묵적 깊은 복사, 암묵적 타입 변환을 만들지 않는다. 실패하거나 비용이 드는 지점은 `?`, `Option`, `.clone()`, `.await`로 코드에 드러나야 한다.
* 이름으로도 비용을 드러낸다: `as_*`(값싼 빌림), `to_*`(새 값을 만듦), `into_*`(소유권을 소비). 예: `TaggedHash::to_tagged_bytes()`.
* `Deref`를 상속 흉내나 자동 변환 용도로 쓰지 않는다.

### ③ 런타임 버그를 컴파일 타임으로 (Shift Left)
메모리 해제, 데이터 레이스, 처리하지 않은 분기는 타입·소유권 시스템과 `match` 완전성 검사가 실행 전에 잡게 만든다.
* 우리 크레이트의 `enum`을 `match`할 때 `_ =>`로 뭉뚱그리지 않는다. 새 변형이 추가되면 처리하지 않은 곳을 컴파일러가 알려줘야 한다.
* 검증은 경계에서 한 번 하고, 검증된 값은 타입으로 들고 다닌다(예: 파싱한 경로는 `EntryKey`).

### ④ 소유권 기반 자동 정리 (RAII)
파일 핸들, 임시 파일(`tempfile`), 락 가드, 세마포어 허가권은 스코프를 벗어나면 `Drop`으로 풀린다. 중간에 `?`로 돌아가도 새지 않는다.
* 수동 해제 코드를 쓰지 않는다. 일찍 풀어야 하면 블록 `{ ... }`으로 스코프를 좁힌다.

---

## 2. 실무 관용구 (Idiomatic Rust)

* **받을 땐 빌리고, 돌려줄 땐 소유한다:** 매개변수는 `&String` 대신 `&str`, `&Vec<T>` 대신 `&[T]`, `&PathBuf` 대신 `&Path`를 받는다. 반환은 `String`, `Vec<T>` 같은 소유 타입으로 한다.
* **라이브러리 에러와 앱 에러 분리:**
  * 라이브러리 크레이트(`meari-core`, `meari-storage`, `meari-index`, `meari-engine`)는 `thiserror`로 구조화된 에러 `enum`을 정의하고, `Box<dyn Error>`를 쓰지 않는다.
  * 바이너리(`meari`)만 에러를 사람이 읽을 메시지로 출력하고 종료 코드를 돌려준다. 이를 위해 `anyhow` 같은 크레이트가 필요하면 먼저 묻는다.
* **표준 변환 트레이트:** 변환은 `From`·`TryFrom`으로 구현한다. `Into`는 `From`에서 자동으로 생기므로 직접 구현하지 않는다. 사람이 읽을 출력은 `Display`, 기본값은 `Default`를 쓴다.
* **뉴타입으로 원시 타입 실수 차단:** `(vault_id: String, etag: String, hash: String)`처럼 순서를 헷갈리기 쉬운 값은 감싼다(`ETag(String)`, `TaggedHash`, `EntryKey`).
* **가변성·가시성 최소화:** `let`(불변)이 기본이고 `mut`는 필요한 곳에만 쓴다. 공개 범위는 기본 private → 크레이트 내부는 `pub(crate)` → 외부 계약만 `pub`.
* **교체 경계는 `dyn`, 나머지는 구체 타입:** `docs/modules/*/interface.md`에 정한 교체 축은 `Arc<dyn Trait>`로 주고받는다(`SyncEngine` 참고). `SyncEngine<S, C, I, P, …>`처럼 구조체에 제네릭 매개변수를 줄줄이 다는 방식은 쓰지 않는다.
* **두 종류의 경로를 섞지 않는다:** 볼트 상대 경로는 `/`로 구분한 `String`(`EntryKey`, `split_rel_path`)이고, OS 경로만 `Path`·`PathBuf`다. 둘 사이 변환은 한 곳에서만 한다.
* **스타일 논쟁 금지:** 포맷은 `cargo fmt`, 관용구 검사는 `cargo clippy`(워크스페이스 `pedantic`)가 정답이다.

---

## 3. 에이전트가 자주 저지르는 실수 (금지 규칙)

1. **컴파일러를 달래려는 `.clone()`·`Arc<Mutex<T>>` 남발 금지.** borrow checker 에러가 나면 이 순서로 푼다.
   1. 빌림(`&`)으로 바꿀 수 있는지 본다.
   2. 데이터 흐름을 정리한다(값을 먼저 꺼내 두기, 함수 나누기).
   3. 그래도 복잡하면 소유 타입으로 단순하게 간다. 이 단계의 `.clone()`은 정상적인 선택이다.
   4. `Arc<Mutex<_>>`는 여러 태스크가 정말로 같은 상태를 바꿔야 할 때만 쓴다.
2. **억지 라이프타임·제네릭 금지.** 병목이 아닌데 `<'a, 'b, T: AsRef<Path> + …>`처럼 시그니처를 꼬지 않는다. 라이프타임이 두 개 이상 필요해지면 소유 타입(`String`, `Vec`)으로 바꾼다. 계약에 이미 정해진 입력 타입(`SyncPlanInput<'a>` 등)은 예외다.
3. **`async` 안에서 블로킹 금지, 락을 쥔 채 `.await` 금지.** *(Meari에서 특히 중요)*
   * `rusqlite` 호출(`StateIndex`는 동기 계약), 대용량 `zstd` 압축, 큰 파일 해싱, `std::fs`는 `tokio::task::spawn_blocking` 안에서 하거나 `tokio::fs`를 쓴다.
   * `std::sync::Mutex` 가드를 쥔 채 `.await`하지 않는다(데드락, `Send` 컴파일 오류의 원인). 필요한 값만 꺼내고 가드는 블록 끝에서 버린다.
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
   * 순수 정책(`SyncPlanner` 등)과 계산 코드는 동기로 둔다. I/O가 없는 함수에 `async`를 붙이지 않는다.
4. **프로덕션 코드에서 `.unwrap()`·`.expect()`·검증 없는 인덱싱·`as` 숫자 캐스팅 금지.**
   * `?`, `let … else`, `.get(i)`로 처리한다.
   * 정수 변환은 `TryFrom`이나 `checked_*`·`saturating_*`를 쓴다.
     ```rust
     let size = i64::try_from(entry.size)
         .map_err(|_| IndexError::Backend(format!("size out of range: {}", entry.size)))?;
     let expires_at = trash.deleted_at_ms.saturating_add(retention_ms);
     ```
   * 테스트 코드에서는 실패 이유를 적은 `.expect("…")`를 쓴다.
5. **영리한 이터레이터 체이닝·불필요한 매크로 금지.** `map`·`filter`·`collect` 한두 단계와 `collect::<Result<Vec<_>, _>>()`는 괜찮다. 단계가 셋을 넘거나 클로저 안에 분기·에러 처리가 섞이면 평범한 `for` 루프로 쓴다. 줄 수를 줄이려고 `macro_rules!`를 만들지 않는다.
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
6. **경고를 `#[allow(...)]`나 `unsafe`로 덮지 않는다.** 근본 원인을 고친다. `unsafe`는 워크스페이스에서 `forbid`다. 정말 불가피한 `allow`는 가장 좁은 범위에, 이유 한 줄과 함께 둔다(CODING_STANDARDS §3).
7. **의존성과 API를 추측하지 않는다.**
   * 루트 `Cargo.toml`의 `[workspace.dependencies]`에 있는 크레이트만 `{ workspace = true }`로 쓴다. 새 크레이트나 새 feature가 필요하면 먼저 묻는다.
   * Edition 2024와 최소 Rust 버전(`rust-version = "1.85"`)을 지킨다. 더 새 버전에서 안정화된 API는 clippy(`incompatible_msrv`)가 잡는다.
   * 크레이트 API가 확실하지 않으면 추측하지 말고, `Cargo.lock`에 고정된 버전의 실제 소스(`~/.cargo/registry/src/`)나 `cargo doc`으로 확인한다. 둘 다 네트워크 없이 된다.

---

## 4. 끝내기 전 점검

- [ ] `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` 통과
- [ ] 프로덕션 코드에 `unwrap`·`expect`·`as` 숫자 캐스팅·검증 없는 인덱싱 없음
- [ ] async 함수 안에 블로킹 호출 없음, 락 가드를 쥔 채 `.await` 없음
- [ ] 우리 크레이트 `enum`의 `match`에 `_ =>` 없음
- [ ] 이유 없는 `.clone()`·`Arc<Mutex<_>>`·라이프타임·제네릭 없음
- [ ] 새 의존성 없음 (있다면 승인받음)
