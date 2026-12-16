# Meari (메아리)

범용 S3 호환 오브젝트 스토리지(Cloudflare R2)를 유일한 백엔드로 삼아, 여러 기기(Windows · Linux)에 흩어진 작업 폴더들을 적은 자원으로 실시간 최신화하는 **개인용 무서버 크로스 플랫폼 파일 동기화 시스템**이다.

---

## 현재 상태 (M1~M7 완료 · 유지보수 단계)
- **기능 완료:** M1~M7 전 마일스톤과 M7 완료 후 표적 코드·보안 감사 수정(트랙 1) 및 Rustdoc·아키텍처·수동 문서 정비(트랙 2)를 마쳤다.
- **주요 기능:**
  - **무서버 3-Way 동기화:** `If-Match` 낙관적 락, 블롭 선행 업로드, 업로드 시효 가드, 충돌 시 기기명 사본 분리 보존.
  - **저자원 실시간 데몬 (`meari daemon`):** OS 커널 감시(`notify` 9.0) + 디바운싱 + `HEAD` 폴링 + 대량 변경 안전 브레이크(Hold) + 크기 기준 로그 회전(`daemon.log`).
  - **로컬 웹 대시보드 & Windows 트레이:** `127.0.0.1` 전용 No-Node(`axum` + `askama` + `HTMX`) 온디맨드 웹 UI와 Windows 시스템 트레이·OS 토스트 알림(`meari-tray`).
  - **논리적 휴지통 & 원격 GC (`meari trash`, `meari gc`):** 휴지통 복원, `gc/lease` 3중 안전 규약 기반 고아 블롭 정리, 휴지통 임계치 결재.
  - **볼트·설정·설치 관리:** 원격 볼트 목록·연결 해제, 대화형 `meari setup`·`meari config`, `meari install`/`uninstall`(Windows 로그온 자동 시작·알림 출처, Linux `systemd` 사용자 유닛).
  - **볼트별 사용자 제외 규칙:** 기본 내장 필터 토글, 경로·글롭 제외 규칙, 보류 결재 `[Exclude path]` 원클릭 제외, SQLite 스키마 v5 `filter_gen` 경합 방어.
- **검증 기준:** Windows / WSL Linux 양쪽에서 `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo doc --workspace --no-deps`(`-D warnings -D missing_docs`) 통과.

---

## 빠른 시작

```powershell
# 1. 설치 (Windows는 트레이까지 함께 설치)
cargo install --path crates/meari
cargo install --path crates/meari-tray   # Windows 전용

# 2. 원격 저장소(R2/S3) 및 기기 이름 대화형 설정
meari setup

# 3. 동기화할 로컬 폴더를 볼트로 연결
meari vault add papers C:\Users\<user>\Papers

# 4. 자동 시작 등록 (Windows: 로그온 트레이+알림 출처 / Linux: systemd 사용자 유닛)
meari install

# 5. 웹 대시보드 열기 (데몬 실행 중)
meari dashboard
```

자세한 명령·옵션·자동 시작·주의 사항은 **[사용 안내 (docs/usage.md)](./docs/usage.md)** 를 참고한다.

---

## 릴리즈 및 업데이트

- **새 버전 릴리즈 발행 (GitHub Actions 자동 빌드):**
  ```powershell
  # Cargo.toml의 [workspace.package].version을 갱신·커밋한 뒤 태그 푸시
  git tag v0.1.0
  git push origin v0.1.0
  ```
  [`.github/workflows/release.yml`](./.github/workflows/release.yml)가 `fmt`·`clippy`·`cargo doc`·`test` 검증 후 Windows(`meari.exe` + `meari-tray.exe` 분리 빌드 `.zip`), Linux(`meari` `.tar.gz`), `SHA256SUMS.txt`를 GitHub Release에 자동 업로드한다.
- **기기별 원클릭 설치·업데이트 (SHA-256 검증 + 데몬·트레이 안전 재시작):**
  ```powershell
  # Windows
  pwsh -NoProfile -File scripts/update.ps1
  ```
  ```sh
  # Linux
  bash scripts/update.sh
  ```
  *(비공개 저장소는 `gh auth login` 상태이거나 `GH_TOKEN` / `GITHUB_TOKEN` 환경 변수를 사용한다.)*

---

## 자동 생성 코드 문서 (Rustdoc)

워크스페이스 6개 크레이트의 공개 API(및 내부 항목) 문서를 로컬에서 빌드해 브라우저로 열람할 수 있다.

```powershell
# 공개 API 문서 빌드 및 열기 (missing_docs + 경고 금지)
pwsh -NoProfile -File scripts/docs.ps1 -Open

# 내부 비공개 항목(--document-private-items)까지 포함해 열기
pwsh -NoProfile -File scripts/docs.ps1 -Private -Open
```

---

## 문서 지도 (`docs/`)

### 1. 아키텍처 · 운영 · 기준 문서
- **[아키텍처 개요 (architecture.md)](./docs/architecture.md)** — C4 모델(L1~L3), 핵심 시퀀스 4종, 상태 기계, SQLite 스키마 v5 ER 다이어그램
- **[사용 안내 (usage.md)](./docs/usage.md)** — 설치, 설정, CLI, 데몬, 보류·제외 규칙, 휴지통·GC, 웹 대시보드, 자동 시작
- **[프로젝트 현황 (STATUS.md)](./docs/STATUS.md)** — 확정된 설계 결정 및 M1~M7 전체 이력
- **[인수인계 (HANDOFF.md)](./docs/HANDOFF.md)** — 현재 상태, 검증 기준, 유지보수 운영 안내
- **[프로젝트 컨셉 (CONCEPT.md)](./docs/CONCEPT.md)** — 기획 배경과 해결하려는 문제
- **[코드 구성 헌법 (CONSTITUTION.md)](./docs/CONSTITUTION.md)** — 최상위 설계·코딩 원칙
- **[구현 및 검증 규범 (engineering-rules.md)](./docs/engineering-rules.md)** — Rust 작성 기준, 보안·네트워크·파일시스템 규범, 린트·계약 시험 기준
- **[공통 데이터 규격 (data-spec.md)](./docs/data-spec.md)** — `(parent_dir, name)` 키, 태그형 해시, 7B 봉투 장부 헤더, SQLite 스키마 v5, `gc/lease`, 설정 파일 규격
- **[기술 스택 및 리소스 설계 (tech-stack.md)](./docs/tech-stack.md)** — 2-바이너리 구조, 채택 크레이트, 스트리밍 메모리 상한 원칙
- **[M7 완료 후 표적 감사 보고서 (reviews/post-m7-audit.md)](./docs/reviews/post-m7-audit.md)** — P1 5건·P2-A 수정 내역 및 검증 결과

### 2. 모듈별 상세 설계 (`overview.md` 개념 · `interface.md` 고정 입출력 계약)
| 모듈 | 개념 및 동작 원리 | 고정 입출력 인터페이스 계약 |
| :--- | :--- | :--- |
| **볼트 및 동기화 정책** | [sync-policy/overview.md](./docs/modules/sync-policy/overview.md) | [sync-policy/interface.md](./docs/modules/sync-policy/interface.md) |
| **클라우드 스토리지** | [storage/overview.md](./docs/modules/storage/overview.md) | [storage/interface.md](./docs/modules/storage/interface.md) |
| **동기화 데몬** | [daemon/overview.md](./docs/modules/daemon/overview.md) | [daemon/interface.md](./docs/modules/daemon/interface.md) |
| **프론트엔드 및 제어 창구** | [frontend/overview.md](./docs/modules/frontend/overview.md) | [frontend/interface.md](./docs/modules/frontend/interface.md) |

### 3. 마일스톤 계획 및 검증 기록
- [M1](./docs/plans/M1.md) · [M2](./docs/plans/M2.md) · [M3](./docs/plans/M3.md) · [M4](./docs/plans/M4.md) · [M5](./docs/plans/M5.md) · [M6](./docs/plans/M6.md) · [M7](./docs/plans/M7.md)
