# 기술 스택 및 리소스 설계 (tech-stack.md)

## 1. 선정 기준
[CONCEPT.md](./CONCEPT.md)에서 목표로 삼은 **"켜져 있는지도 모를 만큼 적은 자원 점유"**와 **"Windows·Linux 동등 지원"**을 달성하기 위해 아래 세 가지 기준으로 기술 스택을 구성한다.

1. **런타임 오버헤드 제로:** 가비지 컬렉터(GC)나 상주형 가상머신·웹뷰(Electron, Node.js 서버 등)를 사용자 기기에 띄우지 않는다.
2. **외부 의존성 없는 배포:** 별도의 런타임이나 DB 설치 없이 정적 링크된 실행 파일만으로 즉시 동작하게 만든다.
3. **예측 가능한 메모리 상한:** 병렬 전송 중에도 파일 크기에 비례해 메모리가 폭증하지 않도록 스트리밍 처리와 동시성 제한을 기본 구조로 삼는다.

---

## 2. 실행 파일(바이너리) 구성

데스크톱 환경뿐만 아니라 모니터(X11/Wayland)가 없는 원격 Linux 서버 환경에서도 의존성 충돌 없이 돌아가도록 실행 파일을 두 개로 분리한다.

```text
meari (핵심 본체 단일 바이너리)           meari-tray (데스크톱 전용 보조 바이너리)
 ├── 백그라운드 동기화 데몬 구동            ├── 시스템 트레이 상태 아이콘 표시
 ├── 127.0.0.1 로컬 API & 웹 대시보드 서빙  ├── OS 네이티브 토스트 알림 출력
 └── 터미널 CLI 제어 명령어 일체            └── 클릭 시 기본 브라우저로 대시보드 호출
```

* **`meari`:** 그래픽 라이브러리 의존성이 전혀 없는 순수 시스템·네트워크 바이너리다. 데몬, `127.0.0.1` 제어 API와 웹 대시보드, CLI를 겸한다. CLI는 데몬이 꺼져 있어도 동작하는 명령은 상태 DB와 엔진을 직접 쓰고, 실행 중인 데몬과 조율이 필요한 명령(`dashboard`, 온라인 `vault remove`·`vault exclude` 쓰기·`inbox exclude`)은 `127.0.0.1` 제어 API를 부른다.
* **`meari-tray`:** Windows 데스크톱 환경에서 선택적으로 자동 실행되는 가벼운 상태 표시기다. 로컬 API로 `meari` 데몬의 상태만 구독한다.
  * 데스크톱 의존성은 `[target.'cfg(windows)'.dependencies]`에 두고, 다른 OS에서는 안내만 하고 끝난다. 그래서 Linux의 `cargo test --workspace`가 GTK 없이 통과한다.
  * `meari-core`(DTO와 파일 형식)에만 의존한다. `object_store`·SQLite가 상주 프로세스에 들어오지 않는다.
  * M4-0 시제품(릴리스 빌드): 실행 파일 2.0 MB, 실행 중 작업 집합 약 12 MB(목표 20 MB 이하).

---

## 3. 데몬 및 코어 스택 (Rust)

| 영역 | 채택 기술 / 크레이트 | 선정 이유 및 역할 |
| :--- | :--- | :--- |
| **언어 & 런타임** | **Rust** + `tokio` | GC 없이 유휴 메모리 수~십수 MB 유지, 수 KB 단위의 경량 비동기 태스크로 감시·전송·웹 서버 동시 구동 |
| **파일 해싱 (기본값)** | `blake3` (`trait ContentHasher` 뒤로 추상화) | 초기 기본 해시로 채택하되, 태그 기반 다중 해시 구조로 추후 다른 해시 알고리즘으로 교체 가능 |
| **장부 코덱 (기본값)** | `postcard` + `zstd` (`trait ManifestCodec`) | 7바이트 봉투 헤더에 직렬화·압축 ID를 명시하여 코덱이나 압축 알고리즘을 언제든 교체 가능 |
| **로컬 인덱스 (기본값)** | `rusqlite` (`bundled`, `trait StateIndex` 추상화) | 기본 구현은 SQLite WAL·`WITHOUT ROWID` 클러스터형 B-Tree(스키마 v5)를 쓰되 추후 교체 가능 |
| **원격 스토리지** | **Cloudflare R2** (표준 S3 프로토콜) | Egress 무료, 넉넉한 월간 무료 트랜잭션, `PutObject`의 원자적 `If-Match` 조건부 쓰기 완벽 지원 (S3·Tigris·MinIO 호환) |
| **스토리지 통신** | `object_store` 0.14 (`aws` 기능만) | 비대한 공식 AWS SDK 대신 실제 사용하는 연산(`HEAD`, `GET`, `PUT`+`If-Match`, `LIST`, `DeleteObjects`)과 멀티파트 스트리밍만 경량 수행 |
| **파일시스템 감시** | `notify` 9.0 | Windows(`ReadDirectoryChangesW`)와 Linux(`inotify`) 커널 이벤트를 단일 인터페이스로 구독 |
| **안전한 파일 교체** | `tempfile` | 원격 파일 다운로드 및 해시 검증 완료 후 원자적 이름 변경(Atomic Rename)으로 로컬 원본 손상 방지 |
| **설정 · 설치 (M6)** | `toml`, `rpassword`, `windows-registry` (Windows) | 주석 보존 `config.toml` 편집, 터미널 비밀 키 숨김 입력, Windows HKCU Run·AUMID 등록(`unsafe` 없음) |

---

## 4. 프론트엔드 및 제어 창구 스택

### ① 온디맨드 웹 대시보드 (No-Node 순수 Rust 빌드 구조)
* **화면 렌더링:** `axum` 0.8 (`127.0.0.1` 전용 웹 서버, 기능은 `http1`·`tokio`·`json`·`query`·`form`만. HTTP/2는 켜지 않는다) + **`askama`** 0.16 (컴파일 타임 타입 검증 HTML 템플릿, HTML 이스케이프와 `urlencode` 필터)
* **동적 상호작용:** **`HTMX`** 2.0.11 (단일 경량 스크립트 내장) + 순수 고정폭(Monospace) CSS
  * 파일: `crates/meari/assets/htmx.min.js`(52,182바이트, SHA-256 `d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717`)와 라이선스 `htmx.LICENSE`(0BSD).
  * 출처: npm `htmx.org@2.0.11`의 `dist/htmx.min.js`. npm 무결성 해시(`sha512-Thx/Wtpe…`)를 확인했고, GitHub 태그 `v2.0.11`의 같은 파일과 SHA-256이 같다(2026-12-06). 줄바꿈이 없는 한 줄 파일이라 git 줄 끝 변환을 타지 않는다.
  * 4.x(npm `next`)는 쓰지 않는다. 판을 올릴 때는 같은 방법으로 확인하고 이 줄을 고친다.
* **보조 크레이트:** `getrandom` 0.4(토큰·코드·세션 id), `open` 5(브라우저 열기), `reqwest` 0.13(`default-features = false`, `meari dashboard`가 평문 `127.0.0.1`만 부름), 시험 전용 `tower` 0.5(`ServiceExt::oneshot`). 모두 `object_store` 경유로 이미 잠금 파일에 있던 판이다.
* **단일 빌드 및 자원 절약 원리:**
  * 프로젝트에 Node.js, `npm`, `node_modules`나 별도의 프론트엔드 번들러를 일절 두지 않고 오직 **`cargo build` 한 번**으로 백엔드와 웹 UI 전체를 단일 실행 파일로 컴파일한다.
  * 평상시에는 브라우저 창이 열려 있지 않으므로 **GUI 메모리 점유율이 0MB**이며, 사용자가 대시보드 탭을 열었을 때만 데몬이 가벼운 HTML 조각을 즉시 렌더링해 내려준다.

### ② CLI 및 데스크톱 트레이
* **CLI 파서:** `clap` — 직관적인 서브커맨드(`setup`, `config`, `install`, `vault`, `sync`, `daemon`, `status`, `inbox`, `trash`, `gc`, `dashboard` 등) 구성.
* **시스템 트레이 & 알림 (Windows):**
  * `tray-icon` 0.26: 웹뷰 없는 네이티브 트레이. 메뉴는 `tray-icon`이 다시 내보내는 `muda`(`tray_icon::menu`)를 쓴다. `muda`를 따로 의존하지 않아 판이 어긋나지 않는다.
  * 이벤트 루프 `tao` 0.37: 워크스페이스가 `unsafe_code = "forbid"`라 Win32 메시지 루프를 직접 쓰지 않는다. `tray-icon`과 같은 팀이 만든다. `run_return`으로 루프가 끝나면 `main`으로 돌아와 정상 종료한다.
  * `TrayIcon`은 `Rc<RefCell<…>>`를 들고 있어 `Send`가 아니다. 그래서 아이콘은 루프 스레드에만 두고, 상태 조회 스레드는 `EventLoopProxy::send_event`로 갱신을 넘긴다. 트레이·메뉴 이벤트도 각 크레이트의 `set_event_handler`에서 프록시로 넘긴다.
  * `notify-rust` 4: 토스트 알림. `meari install`이 `HKCU\Software\Classes\AppUserModelId\Meari.Tray`에 표시 이름("Meari")·64×64 초록 아이콘(`meari.png`)·`IconBackgroundColor = "0"`을 등록하며, 등록이 확인된 경우에만 해당 AUMID를 붙여 띄운다(미등록 시 기본 PowerShell 출처 사용).
  * `reqwest` 0.13 `blocking`·`json`(`default-features = false`, TLS 없음), `open` 5.
  * 콘솔 창 없이 데몬 띄우기: `std::os::windows::process::CommandExt::creation_flags(CREATE_NO_WINDOW)`로 `unsafe` 없이 된다.
  * **판:** `rust-version = "1.91"`에서 resolver 3이 이 판들을 고른다. 다음 판(`tray-icon` 0.28, `tao` 0.38, `muda` 0.22)은 Rust 1.92가 필요하다.
  * **빌드 주의:** `reqwest`는 `object_store`와 같은 판이라, 워크스페이스 전체를 함께 빌드하면 기능이 합쳐져 트레이에도 TLS가 들어간다. 배포용 트레이는 `cargo build --release -p meari-tray`로 따로 빌드한다.

---

## 5. 병렬 처리 및 메모리 통제 원칙

여러 파일이나 수 GB짜리 대용량 파일을 병렬로 처리할 때 메모리가 치솟지 않도록 아래 두 규칙을 코드 수준에서 강제한다.

1. **고정 크기 버퍼 스트리밍 (Zero Whole-File Buffering):**
   파일을 해싱하거나 업로드·다운로드할 때 파일 전체를 메모리(`Vec<u8>`)에 통째로 적재하지 않는다. 고정 크기 청크 버퍼(예: 256KB ~ 1MB)를 통해 디스크에서 읽는 즉시 해시 계산기(`blake3`)와 네트워크 스트림으로 흘려보내 파일 크기와 메모리 사용량의 비례 관계를 끊는다.
2. **세마포어(Semaphore) 기반 동시 작업 상한:**
   * 일반 파일 병렬 워커 수를 일정 개수(예: 동시 8~16개)로 제한하여 스트리밍 버퍼 총합이 수~십수 MB를 넘지 않게 묶는다.
   * 최소 파트 버퍼(5~8MB)가 필요한 대용량 파일 S3 멀티파트 전송은 별도의 낮은 동시성 한도(예: 동시 2~4개)를 적용하여, 최대 부하 상황에서도 전체 데몬 메모리가 수십 MB 안쪽에 머물도록 통제한다.
