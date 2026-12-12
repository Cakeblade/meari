# 클라우드 스토리지 인터페이스 (storage/interface.md)

> **연관 문서:** 스토리지 계층의 동작 원리와 동시성 제어 흐름은 [개요 문서 (overview.md)](./overview.md)를 참고한다.

## 1. 설계 목적
이 모듈은 아래 두 가지 축의 입출력을 고정하여 내부 구현을 언제든 교체할 수 있게 한다.

1. **`ObjectStore`:** Cloudflare R2를 기본으로 쓰되, AWS S3, Tigris, MinIO 또는 단위 테스트용 인메모리 저장소로 바꿀 수 있는 원격 오브젝트 입출력 인터페이스.
2. **`ManifestCodec`:** 장부 구조체(`VaultManifest`)를 바이트 배열로 바꾸고 되돌리는 직렬화·압축 교체 인터페이스.

---

## 2. 원격 오브젝트 저장소 (`ObjectStore`)

파일 크기에 비례해 메모리를 점유하지 않도록 데이터 본문은 항상 **바이트 스트림(`ByteStream`)**으로 주고받는다.

### 고정 입출력 타입
```rust
/// 오브젝트 버전 지문 (S3 ETag 대응)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ETag(pub String);

/// 원자적 조건부 쓰기 옵션
#[derive(Clone, Debug)]
pub enum WriteCondition {
    /// 조건 없이 덮어쓰기 (멱등한 해시 블롭 업로드 등)
    Unconditional,
    /// 대상 키가 아직 없을 때만 생성 (If-None-Match: *)
    IfNotExists,
    /// 현재 저장된 오브젝트의 ETag가 일치할 때만 갱신 (If-Match: <ETag>)
    IfMatch(ETag),
}

pub struct HeadMeta {
    pub etag: ETag,
    pub size: u64,
    /// 원격의 마지막 수정 시각(Unix ms, M5). 헤더가 없거나 0 이하이면 `None`이다.
    pub last_modified_ms: Option<i64>,
}

/// `list`가 돌려주는 객체 하나 (M5)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
    /// 원격의 마지막 수정 시각(Unix ms). 나열 응답에서는 늘 있다.
    pub last_modified_ms: i64,
}

pub enum StorageError {
    NotFound,
    /// IfMatch / IfNotExists 조건 불일치 (HTTP 412 Precondition Failed)
    PreconditionFailed,
    TransientNetwork(String),
    Unauthorized(String),
    Other(String),
}
```

### 트레이트 명세
```rust
pub type ByteStream = Pin<Box<dyn AsyncRead + Send + Unpin>>;

#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// 본문 다운로드 없이 버전 지문(ETag)과 크기만 조회 (폴링 및 블롭 존재 확인용)
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError>;

    /// 오브젝트 본문을 스트림으로 다운로드
    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError>;

    /// 스트림 데이터를 조건부로 업로드하고 새 ETag를 반환
    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError>;

    /// 고아 블롭 일괄 삭제 (GC용, 이미 없는 키는 성공으로 간주)
    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError>;

    /// `prefix` 아래의 모든 객체를 키 오름차순으로 나열 (GC용, M5)
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError>;
}
```

### 인터페이스 계약 및 불변식
1. **원자적 선행 조건 보장:** `WriteCondition::IfMatch(expected)`로 두 클라이언트가 동시에 같은 `key`에 `put_stream`을 호출했을 때, 최대 하나만 성공(`Ok(new_etag)`)하고 나머지는 반드시 `Err(StorageError::PreconditionFailed)`를 반환해야 한다.
2. **키 생성 규칙 분리:** 블롭 키(`blobs/<algo_tag>/<prefix>/<hex_digest>`)와 장부 키(`vaults/<vault_id>/manifest`)는 순수 헬퍼 함수로 고정하여 어댑터마다 경로가 달라지지 않게 한다.
   * **역파싱 (M5, `meari-core::model`):** `parse_blob_object_key(key) -> Option<TaggedHash>`와 `parse_manifest_object_key(key) -> Option<&str>`(볼트 id). 정규 꼴만 받는다: 다시 만든 키가 원래 키와 바이트까지 같아야 하고(`blob_object_key(parse(k)) == k`), 알고리즘 태그와 16진수 길이가 알려진 것이어야 하며, 볼트 id는 `meari_core::names::is_valid_vault_id`(`vault add`와 같은 규칙)를 통과해야 한다. 나머지는 `None`이다.
   * **예약 키:** `vaults/index.json`(`VAULT_INDEX_KEY`)은 장부가 아니다. GC는 이것을 건너뛰고, 그 밖에 장부로 역파싱되지 않는 `vaults/` 아래 키가 있으면 블롭을 지우지 않는다(daemon §8).
3. **ETag의 의미:** 객체 내용이 바뀌면 ETag가 바뀐다. 같은 내용을 다시 쓰면 같은 ETag가 나올 수 있다(R2·S3의 단일 `PUT` ETag는 내용의 MD5다). 따라서 호출자는 "쓸 때마다 새 ETag"에 기대지 않는다. 장부는 커밋할 때마다 `updated_at_ms`가 커지므로 내용이 늘 달라진다(daemon/interface.md §5). "쓸 때마다 새 ETag"와 "지웠다 다시 만든 객체는 옛 ETag를 거부"는 `InMemoryObjectStore`만의 성질이다.
4. **확정 조건:** `put_stream`은 `body`를 오류 없이 끝(EOF)까지 읽었고 읽은 바이트 수가 `content_len`과 같을 때만 객체를 확정한다. 읽기 오류나 길이 불일치면 오류를 돌려주고 그 키에 아무것도 남기지 않는다(기존 객체는 그대로, 멀티파트는 중단). 호출자는 이 성질을 이용해 업로드 중 내용 검증에 실패하면 읽기 오류를 내어 확정을 막는다.
5. **조건부 쓰기 크기:** `IfMatch`·`IfNotExists` 쓰기는 한 번의 `PUT`으로 보내며 `content_len`이 `MAX_MANIFEST_BYTES`(§3) 이하여야 한다. 넘으면 `Other`.
6. **나열 (`list`, M5):**
   * **접두어는 경로 구간 단위다.** `prefix`는 빈 문자열이거나 `/`로 끝나야 한다(아니면 `Other`). `"vaults/"`는 `vaults/a/manifest`를 맞추고 `vaultsx/…`는 맞추지 않는다. S3의 접두어는 문자열 기준이라(`…/k1`이 `…/k10`도 맞춤, 2026-12-12 R2 확인) `/`로 끝나는 접두어만 받는 것으로 같아진다. 빈 문자열은 버킷 전체다.
   * 그 아래 모든 깊이의 객체를 돌려준다. 순서는 키의 바이트 오름차순이고 같은 키는 한 번만 나온다.
   * 페이지 넘기기(S3 `ListObjectsV2`의 1,000개 단위)는 어댑터가 한다. 일부 페이지만 읽고 실패하면 부분 결과 없이 오류다.
   * 나열은 강한 일관성을 기대한다: 끝난 `put_stream`은 그 뒤에 시작한 `list`에 보이고, 끝난 `delete_batch`의 키는 보이지 않는다(R2는 그렇다, 2026-12-12 확인).
7. **수정 시각 (M5):**
   * `head`·`get_stream`의 `HeadMeta.last_modified_ms`와 `list`의 `ObjectInfo.last_modified_ms`는 원격이 기록한 마지막 쓰기 시각이다. 같은 내용을 같은 키에 다시 쓰면 `ETag`는 같아도 수정 시각은 새로워진다(R2 확인).
   * `head`에서 시각을 알 수 없으면(헤더 없음, 0 이하) `None`이다. `object_store` 0.14의 `HEAD`는 헤더가 없으면 1970-01-01을 넣으므로 어댑터가 이를 `None`으로 바꾼다. 호출자(GC)는 `None`인 객체를 지우지 않는다.
   * `InMemoryObjectStore`는 시각을 매긴다. `new()`는 시스템 시계(Unix ms), `with_clock(Arc<dyn Fn() -> i64 + Send + Sync>)`는 주입한 시계를 쓴다(시험용). 시계 값이 0 이하이면 `head`는 `None`이고 나열은 그 값을 그대로 준다(GC 시험이 날짜 없는 객체를 만들 때 쓴다).
8. **일괄 삭제 (`delete_batch`):** 키를 1,000개씩 묶어 S3 `DeleteObjects`로 보낸다. 없는 키는 성공이다(R2 확인). 한 키라도 실패하면 오류이고, 이미 지운 키는 그대로다(다시 불러도 안전하다). 조건부 삭제는 하지 않는다: R2는 `If-Match` 삭제를 따르지만 같은 내용을 다시 쓴 객체와 `ETag`가 같아 GC에 쓸모가 없고, `If-Unmodified-Since`는 무시한다(2026-12-12 확인).

### S3 어댑터 (`S3ObjectStore`, M2)
* **클라이언트 두 개:** 블롭용(멱등 요청 자동 재시도, 연결 타임아웃 + 유휴 타임아웃, 전체 시간 제한 없음)과 장부 조건부 쓰기용(자동 재시도 0, 전체 시간 제한 있음). 조건부 쓰기의 결과를 모르면 호출자가 다시 읽어 판단한다.
* **큰 업로드:** `content_len`이 8 MiB 이하면 한 번의 `PUT`, 넘으면 8 MiB 파트로 멀티파트 스트리밍 업로드. 마지막을 뺀 모든 파트는 정확히 8 MiB(R2 요구). 실패하면 멀티파트를 중단한다. 파트 수 상한(10,000)을 넘는 크기는 `Other`.
* **다운로드:** 응답 바디를 통째로 담지 않고 `ByteStream`으로 흘려 준다.
* **나열·삭제 (M5):** `list`는 `object_store`의 `list`(경로 구간 접두어, 페이지 넘기기)를, `delete_batch`는 `delete_stream`(`DeleteObjects` 묶음)을 쓴다. 둘 다 블롭용 클라이언트(멱등 재시도)로 보낸다.
* **요청 방식:** 경로 방식(path-style) 요청. 평문 HTTP는 설정에서 명시적으로 허용했을 때만(루프백 MinIO 등).
* **오류 대응표** (`object_store` 0.14 기준):

  | `object_store::Error` | `StorageError` |
  |---|---|
  | `NotFound` | `NotFound` |
  | `Precondition`, `AlreadyExists` (조건부 쓰기에서만) | `PreconditionFailed` |
  | `Precondition`, `AlreadyExists` (그 밖의 연산) | `Other` |
  | `PermissionDenied`, `Unauthenticated` | `Unauthorized` |
  | `Generic` 중 원인 사슬에 `HttpError`(연결·타임아웃·중단)가 있는 것 | `TransientNetwork` |
  | 그 밖의 `Generic`, 나머지 변형 | `Other` |
  | 성공 응답에 ETag가 없음 | `Other` |

  `object_store`는 재시도를 다 쓴 오류의 HTTP 상태 코드를 공개하지 않아 5xx·429와 400을 구분할 수 없다. 그래서 전송 오류가 아닌 `Generic`은 모두 `Other`다.
* **비밀값:** 비밀 키는 가린 뉴타입으로 들고, `S3ObjectStore`·`S3Config`의 `Debug`는 직접 구현한다(engineering-rules §5.1).

---

## 3. 장부 직렬화·압축 코덱 (`ManifestCodec`)

원격 `manifest` 파일의 내부 직렬화 포맷(Postcard, MessagePack, JSON 등)이나 압축 알고리즘(Zstd, LZ4, 무압축 등)을 바깥 코드 수정 없이 교체하기 위한 입출력 양식이다.

### 봉투 헤더 (Envelope Header) 규격
모든 인코딩 결과물의 앞 7바이트는 아래 고정 헤더를 따른다.
```text
Byte 0..3 : Magic ("MARI")
Byte 4    : Schema Version (u8)
Byte 5    : Serializer ID  (1 = Postcard, 2 = MsgPack, 3 = JSON ...)
Byte 6    : Compressor ID  (0 = None, 1 = Zstd, 2 = LZ4 ...)
Byte 7..N : 압축·직렬화된 페이로드 바이트
```

### 고정 입출력 타입 및 트레이트
```rust
pub struct VaultManifest {
    pub updated_at_ms: i64,
    pub writer_device: String,
    pub entries: Vec<ManifestEntry>, // 입출력 시 (parent_dir, name) 오름차순 정렬 보장
    pub trash: Vec<TrashEntry>,
}

pub trait ManifestCodec: Send + Sync {
    /// 구조체 입력 -> 봉투 헤더가 포함된 원시 바이트 출력
    fn encode(&self, manifest: &VaultManifest) -> Result<Vec<u8>, CodecError>;

    /// 봉투 헤더가 포함된 원시 바이트 입력 -> 헤더 판별 후 구조체 복원 출력
    fn decode(&self, raw_bytes: &[u8]) -> Result<VaultManifest, CodecError>;
}
```

### 인터페이스 계약 및 불변식
* **왕복 동치성 (Round-trip Equivalence):** `decode(encode(&m)) == m`이 항상 성립해야 하며, 인코딩 시 `entries`가 정렬되어 있지 않더라도 코덱(또는 생성자) 경계에서 `(parent_dir, name)` 정렬 상태를 강제한다.
* **키 유일성:** `entries`에 같은 `(parent_dir, name)`이 둘 이상 있으면 `encode`·`decode` 모두 `CodecError::DuplicateEntry`로 거부한다(중복을 받아들이면 읽는 쪽이 그중 하나를 조용히 고르게 된다). 키는 바이트 단위로 비교한다: 대소문자만 다른 이름(`A.txt`·`a.txt`)과 다른 폴더의 같은 이름은 서로 다른 키다. `trash`는 같은 경로가 여러 번 지워질 수 있으므로 검사하지 않는다.
* **크기 상한:** `meari-core`의 상수 `MAX_MANIFEST_BYTES`(64 MiB) 하나를 쓴다. `decode`는 압축을 푼 크기가 상한을 넘는 순간 멈추고 `CodecError::ManifestTooLarge { limit }`를 돌려준다(압축 폭탄 방지). `encode`도 직렬화한 크기(압축 전)나 최종 결과가 상한을 넘으면 같은 오류를 돌려준다(압축으로 작아져도 읽는 쪽은 푼 크기로 거부하므로, 자기가 못 읽는 장부를 쓰지 않도록). 원격 장부를 내려받는 쪽도 같은 상한으로 읽기를 자른다.
* **다중 디코더 호환:** 새로운 기본 인코더 알고리즘으로 변경하더라도 `decode`는 이전 `Serializer ID`와 `Compressor ID` 조합을 읽을 수 있도록 유지해 무중단 전환을 보장한다.
