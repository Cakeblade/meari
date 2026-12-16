# 인수인계 (2026-12-16 기준)

새 세션이나 새 리드가 처음 읽는 문서다. 일하는 규칙은 [LEAD.md](./LEAD.md), 확정 결정과 전체 마일스톤 이력은 [STATUS.md](./STATUS.md), 전체 구조 다이어그램은 [architecture.md](./architecture.md)에 있다.

## 지금 상태
- **M1~M7 기능 구현 완료 + M7 완료 후 감사 수정(트랙 1) + 문서·Rustdoc 정비(트랙 2) 완료.**
  - 사용자 확정 "끝"의 기준(안 A, 2026-12-15): 혼자 매일 쓰는 것이 목표이므로 **M7을 마지막 기능 마일스톤**으로 마감하고, 이후에는 실사용 중 발견되는 문제나 필요한 개선만 수정하는 **유지보수 단계**다.
- **M7에서 한 것 ([plans/M7.md](./plans/M7.md)):**
  - 볼트별 사용자 제외 규칙(`vault_exclusions`), 기본 내장 필터 토글(`--no-default-filter`), 보류 결재 `[Exclude path]`(`exclude_path`), JSON API·CLI(`vault exclude`, `inbox exclude`), 웹 대시보드 `/vaults/{id}/exclusions` 화면.
  - M6 후속 3건 해소: 비터미널 `stderr` ANSI 색 자동 끄기, 64×64 초록 멀티컬러 Windows 알림 아이콘·`IconBackgroundColor = "0"` 실측 확인, 실제 콘솔 대화형 `meari setup` 비밀 키 숨김 확인.
  - 실제 Cloudflare R2 + Windows 2 + WSL 1 전체 시나리오 통과 후 테스트 버킷 정리 완료(객체 0개).
- **감사 수정(트랙 1, [reviews/post-m7-audit.md](./reviews/post-m7-audit.md)):**
  - P0 0건, P1 5건(P1-1 폴더 단독 다운로드 조상 폴더 수집, P1-2 블롭 업로드 시효 가드, P1-3 종료 유예 중 HTTP 포트 점유, P1-4 Unix `http.json` `0o600`·쓰기 비트 거부, P1-5 `setup`/`daemon` 상태 폴더 볼트 내부 중첩 재검사) + P2-A(SQLite 스키마 v5 `vaults.filter_gen` 및 `StateIndex::apply_batch_for_filter_gen`) 전량 수정.
- **문서·코드 주석(트랙 2):**
  - 워크스페이스 6크레이트 공개 API Rustdoc 보강(`missing_docs` 0건) 및 핵심 내부 불변식 영어 주석 보강.
  - 자동 문서 도우미([scripts/docs.ps1](../scripts/docs.ps1)), C4·시퀀스·상태·ER 아키텍처 문서([architecture.md](./architecture.md)), 수동 문서 7종 현행화.
- **검증 상태:** Windows 및 WSL Ubuntu 22.04에서 `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo doc --workspace --no-deps`(`-D warnings -D missing_docs` 및 `--document-private-items`) 모두 통과, 프로덕션 `#[expect]` 3건 유지.
- **환경:** R2 테스트 버킷 비어 있음(객체 0개). 이 PC에 임시 레지스트리 등록·systemd 유닛·임시 폴더 잔여물 없음.

## 현재 에이전트 및 스크립트 구성
- **리드:** [LEAD.md](./LEAD.md) 준수.
- **어드바이저:** `gemini-4-carbon-high` ([scripts/advisor.ps1](../scripts/advisor.ps1)).
- **독립 리뷰어:** `gpt-6.3-astra` ([scripts/reviewer.ps1](../scripts/reviewer.ps1)).
- **워커:** `agy` CLI `gemini-4-hydrogen-medium` / `-Effort high` ([scripts/worker.ps1](../scripts/worker.ps1); 구 Codex용은 [scripts/worker-codex.ps1](../scripts/worker-codex.ps1)에 보관).
- **자동 문서 빌드:** `pwsh -NoProfile -File scripts/docs.ps1 [-Private] [-Open]`.

## 선택적 후속 후보 (실사용 중 필요할 때만)
- [reviews/post-m7-audit.md](./reviews/post-m7-audit.md) §3에 기록된 잔여 P2 항목(리뷰어 P2-1~P2-8: 극단적 로컬 조건의 방어 강화)은 실사용상 급하지 않아 보류 중이다. 필요할 때 골라 반영한다.

## 새 리드가 처음 할 일
1. [LEAD.md](./LEAD.md)를 읽는다.
2. `git log --oneline -5`, `git status`로 최신 커밋과 작업 트리 상태를 확인한다.
3. `pwsh -NoProfile -File scripts/hooks/toolchain-notice.ps1`로 툴체인 변경 여부를 확인한다.
4. 사용자의 요청(버그 수정, 실사용 개선, 환경 점검 등)에 맞춰 진행한다.
