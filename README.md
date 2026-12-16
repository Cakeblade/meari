# Meari

Cloudflare R2 같은 S3 호환 오브젝트 스토리지 하나로 Windows와 Linux 폴더를 동기화하는 파일 동기화 도구다. 중계 서버나 외부 DB 없이 버킷과 기기별 로컬 SQLite만으로 동작한다.

## 특징

- **오브젝트 스토리지 단독 구성:** `PutObject`의 `If-Match` 조건부 쓰기를 지원하는 S3 호환 버킷(Cloudflare R2, AWS S3, Tigris, MinIO 등)이 필요하다. Backblaze B2·Garage·Wasabi는 지원하지 않는다.
- **3-Way 동기화와 안전장치:** 블롭을 먼저 올린 뒤 장부(`vaults/<id>/manifest`)를 `If-Match`로 갱신한다. 동시 수정 충돌은 `이름 (기기).확장자` 사본으로 남기고, 대량 생성·삭제·빈 폴더가 감지되면 동기화를 보류한다.
- **논리적 휴지통과 GC:** 삭제된 파일은 원격 휴지통에 남아 복원할 수 있으며, 만료된 항목과 미참조 고아 블롭은 임대(`gc/lease`)와 유예 기간을 거쳐 정리한다.
- **볼트별 제외 규칙:** `.git`, `node_modules`, 임시 파일 등을 기본으로 제외하고, 볼트마다 사용자 제외 규칙과 기본 필터 켜기/끄기를 설정할 수 있다.
- **로컬 웹 대시보드와 트레이:** `127.0.0.1` 전용 웹 대시보드(`axum` + `askama` + `HTMX`)로 이슈 결재, 파일 탐색, 휴지통 복원, 제외 규칙을 다룬다. Windows에서는 시스템 트레이와 알림(`meari-tray`)을 함께 쓸 수 있다.

## 설치

GitHub Release에서 미리 빌드된 바이너리를 받거나 소스에서 직접 빌드한다.

```powershell
# Windows (GitHub Release에서 내려받아 SHA-256 검증 후 설치·업데이트)
pwsh -NoProfile -File scripts/update.ps1
```

```sh
# Linux (GitHub Release에서 내려받아 SHA-256 검증 후 설치·업데이트)
bash scripts/update.sh
```

소스에서 빌드할 때는 `meari-tray`에 TLS 의존성이 섞이지 않도록 두 패키지를 따로 빌드·설치한다(Rust 1.91 이상).

```powershell
cargo install --path crates/meari
cargo install --path crates/meari-tray   # Windows 전용
```

## 빠른 시작

```powershell
# 1. 원격 버킷과 기기 이름 설정
meari setup

# 2. 동기화할 폴더 연결
meari vault add papers C:\Users\<user>\Papers   # Linux: /home/<user>/papers

# 3. 자동 시작 등록 (Windows: 로그온 트레이·알림 출처 / Linux: systemd 사용자 유닛)
meari install

# 4. 웹 대시보드 열기 (데몬 실행 중)
meari dashboard
```

Linux에서 `meari install` 뒤 서비스를 켜려면 `systemctl --user daemon-reload && systemctl --user enable --now meari`를 실행한다. 자세한 명령과 옵션은 [docs/usage.md](./docs/usage.md)에 있다.

## 구조

```text
crates/
├── meari-core      도메인 모델, 트레이트 계약, 순수 정책, HTTP API DTO
├── meari-storage   S3/R2 저장소 어댑터, 장부 봉투 코덱(Postcard + Zstd)
├── meari-index     SQLite 로컬 상태 인덱스(WITHOUT ROWID, 스키마 v5)
├── meari-engine    BLAKE3 해셔, 동기화 엔진, 휴지통 복원, GC, 데몬 런타임
├── meari           본체 바이너리(CLI, 데몬, 127.0.0.1 웹 서버)
└── meari-tray      Windows 트레이 및 토스트 알림 바이너리
```

## 개발과 릴리즈

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Rustdoc 빌드 및 열람 (내부 항목 포함은 -Private 추가)
pwsh -NoProfile -File scripts/docs.ps1 -Open
```

`v*` 태그를 푸시하면 [`.github/workflows/release.yml`](./.github/workflows/release.yml)가 Linux 검증 뒤 Windows `.zip`, Linux `.tar.gz`, `SHA256SUMS.txt`를 GitHub Release에 올린다.

## 문서

- [사용 안내 (docs/usage.md)](./docs/usage.md) — 설정, CLI, 데몬, 보류·제외 규칙, 휴지통·GC, 자동 시작
- [아키텍처 (docs/architecture.md)](./docs/architecture.md) — C4 모델, 핵심 시퀀스, 상태 기계, DB 스키마
- [데이터 규격 (docs/data-spec.md)](./docs/data-spec.md) · [기술 스택 (docs/tech-stack.md)](./docs/tech-stack.md)
- 모듈 설계: [동기화 정책](./docs/modules/sync-policy/overview.md)([계약](./docs/modules/sync-policy/interface.md)) · [스토리지](./docs/modules/storage/overview.md)([계약](./docs/modules/storage/interface.md)) · [데몬](./docs/modules/daemon/overview.md)([계약](./docs/modules/daemon/interface.md)) · [프론트엔드](./docs/modules/frontend/overview.md)([계약](./docs/modules/frontend/interface.md))
- 운영·이력: [현황](./docs/STATUS.md) · [인수인계](./docs/HANDOFF.md) · [감사 보고서](./docs/reviews/post-m7-audit.md)

## 라이선스

MIT OR Apache-2.0
