# Meari (메아리)

범용 S3 호환 오브젝트 스토리지(Cloudflare R2)를 백엔드로 삼아, 여러 기기(Windows · Linux)에 흩어진 작업 폴더들을 적은 자원으로 실시간 최신화하는 **개인용 크로스 플랫폼 클라우드 동기화 시스템**이다.

---

## 현재 진행 상태
* **현재 단계:** M3(백그라운드 감시 데몬) 진행 중. M2까지 실제 R2 동기화 CLI 완료, M3에서 `meari daemon`·`status`·`inbox`까지 구현했고 실제 환경 확인(M3-f)이 남았다. 자세한 위치는 STATUS.md에 있다.
* 다른 PC에서 작업을 이어갈 때는 **[현 상황 및 다음 작업 안내 (docs/STATUS.md)](./docs/STATUS.md)** 부터 읽으면 전체 맥락을 즉시 파악할 수 있다.
* 사용법(설정, 명령, 데몬, 보류와 결재, 자동 시작)은 **[사용 안내 (docs/usage.md)](./docs/usage.md)**.

---

## 설계 문서 지도 (`docs/`)

### 1. 상위 기준 문서
* **[프로젝트 컨셉 (CONCEPT.md)](./docs/CONCEPT.md)** — 프로젝트 목적, 해결하려는 문제, 전체 작동 개요
* **[코드 구성 헌법 (CONSTITUTION.md)](./docs/CONSTITUTION.md)** — 보편 코딩 원전(본문 8개조) 및 프로젝트별 수정조항(아키텍처 패러다임·언어 철학·검증 원칙)
* **[구현 및 검증 규범 (engineering-rules.md)](./docs/engineering-rules.md)** — 헌법 수정조항의 위임에 따른 단일 하위 규범: 경계 운용, 기교 없는 Rust 작성 기준(구조·이름·주석·타입·오류·동시성), 린트·계약 테스트 기준 (공개 Rust 지침으로 보충)
* **[공통 데이터 규격 (data-spec.md)](./docs/data-spec.md)** — 고속 단건 탐색·폴더 리스팅을 위한 `(parent_dir, name)` 분리 구조, 태그형 다중 해시, 장부 봉투 헤더, 기본 SQLite 스키마
* **[기술 스택 및 리소스 설계 (tech-stack.md)](./docs/tech-stack.md)** — Rust 코어, Cloudflare R2, No-Node(`askama` + `HTMX`) 웹 대시보드, 스트리밍 메모리 상한 원칙
* **[M1 단계 계획 (plans/M1.md)](./docs/plans/M1.md)** — M1 세부 단계(M1-0~M1-e), 판정 규칙, 결정 사항 및 M2 메모

### 2. 모듈별 상세 설계 (`overview.md` 개념 · `interface.md` 고정 입출력 규격)
| 모듈 | 개념 및 동작 원리 | 고정 입출력 인터페이스 계약 |
| :--- | :--- | :--- |
| **볼트 및 동기화 정책** | [sync-policy/overview.md](./docs/modules/sync-policy/overview.md) | [sync-policy/interface.md](./docs/modules/sync-policy/interface.md) |
| **클라우드 스토리지** | [storage/overview.md](./docs/modules/storage/overview.md) | [storage/interface.md](./docs/modules/storage/interface.md) |
| **동기화 데몬** | [daemon/overview.md](./docs/modules/daemon/overview.md) | [daemon/interface.md](./docs/modules/daemon/interface.md) |
| **프론트엔드 및 제어 창구** | [frontend/overview.md](./docs/modules/frontend/overview.md) | [frontend/interface.md](./docs/modules/frontend/interface.md) |
