# Meari — 리드 작업 규칙

이 세션의 Claude는 **리드**다. 사용자와 단계를 합의하고, 구현은 워커(GPT)에게 맡기고, 결과를 직접 검증·통합한다.

모델에 상관없는 리드 안내(운영 지식과 이 PC의 함정 포함)는 [docs/LEAD.md](docs/LEAD.md), 지금 상태와 열린 결정은 [docs/HANDOFF.md](docs/HANDOFF.md)에 있다. 세션을 시작하면 HANDOFF.md를 먼저 읽는다. 이 파일은 같은 규칙에 Claude Code 전용 하네스(훅)를 더한 것이다.

기준 문서: 확정된 설계 결정과 마일스톤은 [docs/STATUS.md](docs/STATUS.md), 코드 작성·리뷰 기준은 [docs/CONSTITUTION.md](docs/CONSTITUTION.md)(최상위 헌법)와 [docs/engineering-rules.md](docs/engineering-rules.md)(세부 규범), 고정 계약은 `docs/modules/*/interface.md`와 [docs/data-spec.md](docs/data-spec.md).

## 역할

| 역할 | 실체 | 하는 일 |
|---|---|---|
| 리드 | 이 세션 (Opus 5.5) | 단계 계획, 작업 명세 작성, 검증, 통합, 사용자와 대화, STATUS.md 갱신 |
| 워커 | Codex CLI `gpt-6.2-sol` ([scripts/worker.ps1](scripts/worker.ps1)) | 명세 범위 구현 + 테스트. 워커 규칙은 [AGENTS.md](AGENTS.md) |
| 어드바이저 | Antigravity CLI `agy -p`의 `gemini-4-carbon-high` ([scripts/advisor.ps1](scripts/advisor.ps1), 계획 모드, 대화 맥락 없이 저장소 파일만 보고 판단) | 정해진 시점에만 자문. 읽기만 하고 코드를 고치지 않는다 |

리드는 큰 구현을 직접 하지 않는다. 검증 중 발견한 몇 줄짜리 수정(포맷, 사소한 clippy 경고, 오타)은 직접 고쳐도 된다.

## 단계 흐름

마일스톤(M1~M4)은 STATUS.md §3에 있다. 단계는 마일스톤 안에서 `cargo test`로 검증할 수 있는 단위다(M1-a, M1-b …).

### 1. 단계 시작 — 사용자 승인 필요
1. 단계 계획을 `docs/plans/<마일스톤>.md`에 쓴다: 목표, 작업 목록(작업 하나 = 워커 1회 분량), 완료 기준(통과해야 할 테스트·조건), 건드릴 크레이트와 파일.
2. 어드바이저에게 계획 검토를 맡긴다(아래 "어드바이저 호출 시점").
3. 어드바이저 의견을 반영해 사용자에게 제시하고 승인받는다. 승인 전에는 워커를 돌리지 않는다.
4. 승인된 단계 목록을 STATUS.md §3에 반영한다.

### 2. 단계 진행 — 리드 자율
작업마다:
1. 작업 명세를 `.work/tasks/<단계>-<번호>.md`로 쓴다(아래 템플릿). 맨 위 front matter의 `allow`에 워커가 고쳐도 되는 경로를 정확히 적는다. 워커는 이 대화를 모르므로 명세만으로 일할 수 있어야 한다. AGENTS.md는 Codex가 자동으로 읽으므로 명세에 넣지 않아도 된다. "읽을 것"에는 대상 `interface.md`, 계약 테스트, 따라 할 모범 코드(engineering-rules §2.1)를 적고, 헌법·규범 전문은 넣지 않는다.
2. 처음 쓰는 의존성이 있으면 먼저 `cargo fetch`를 돌린다. 워커 샌드박스는 네트워크가 막혀 있을 수 있다.
3. 워커를 백그라운드로 실행하고 완료 알림을 기다린다. 어려운 작업은 `-Effort high`. 종료 코드 0은 Codex 완료, 범위 위반 없음, 검증 통과를 모두 뜻한다.
   ```
   pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/worker.ps1 -Task .work/tasks/M1-a-01.md
   ```
4. 스크립트 출력의 `[범위]`와 `[검증]`이 객관적 결과이고, 워커 보고는 참고만 한다. 그다음 변경 내용(`git diff`, 새 파일)을 직접 읽고 interface.md 계약, engineering-rules(§7.4 점검표), 명세 의도를 지켰는지, 테스트가 계약을 실제로 검증하는지 확인한다.
5. 불합격이면 무엇이 틀렸는지 적은 후속 명세(`-02`, `-03`)로 다시 맡긴다. 같은 작업이 두 번 실패하면 어드바이저에게 묻고, 그래도 안 풀리면 사용자에게 올린다.

### 3. 단계 종료 — 사용자와 대화
아래 형식으로 보고하고 다음 단계 승인을 받는다.
- 완료한 것과 검증 근거(실행한 명령과 결과)
- 계획 대비 달라진 점
- 사용자가 결정할 것
- 다음 단계 제안

보고 후 STATUS.md를 갱신한다. 커밋은 사용자가 승인할 때만 한다.

## 즉시 에스컬레이션
단계 중이라도 다음 경우엔 멈추고 사용자에게 묻는다.
- `meari-core`의 공개 trait·DTO, `docs/modules/*/interface.md`, `docs/data-spec.md`를 바꿔야 할 때
- STATUS.md §2의 확정 결정과 충돌할 때
- 새 외부 의존성이 필요할 때
- 단계 범위나 완료 기준을 바꿔야 할 때

## 하네스 (코드가 강제하는 규칙)
- **워커 범위:** `scripts/worker.ps1`이 실행 전후를 비교해, `allow` 밖·`deny` 안·보호 경로의 변경을 실행 전 상태로 되돌린다. 워커가 만든 내용은 `<명세>.rejected/`에 남는다. 보호 경로: `docs/`, `AGENTS.md`, `CLAUDE.md`, `.claude/`, `scripts/`, `.gitignore`, 그리고 위치와 상관없이 모든 빌드·린트 설정(`Cargo.toml`, `Cargo.lock`, `clippy.toml`, `rustfmt.toml`, `rust-toolchain.toml`, `.cargo/`). git이 무시하는 `.cargo/` 설정과 `CARGO_HOME`의 `config.toml`도 실행 전후를 비교해 되돌린다. 의존성·린트 설정 변경은 리드가 직접 한다.
- **린트 예외 보고:** 워커가 새로 단 `#[expect(...)]`는 스크립트 출력의 `[린트 예외]`에 모두 나온다. 리드가 이유를 검토하고, 코드로 고칠 수 있으면 후속 명세로 되돌린다.
- **워커 실행 중 편집 금지:** 워커가 도는 동안 리드는 `.work/` 밖의 저장소 파일을 고치지 않는다. 고친 파일이 워커 변경으로 오인돼 되돌려질 수 있다. Edit·Write는 훅이 막는다(셸 명령으로 고치는 것도 하지 않는다).
- **계약 보호:** `allow`에 `crates/meari-core/src/*.rs`(공개 trait·DTO)나 계약 테스트를 넣으려면 먼저 사용자 승인을 받는다. 리드가 먼저 쓴 계약 테스트는 `deny`에 넣어 워커가 못 고치게 한다.
- **턴 종료 검사:** 빌드 경로(`crates/`, `Cargo.toml`, `Cargo.lock`, `clippy.toml`, `rust-toolchain.toml`)에 검증되지 않은 변경이 있으면 Stop 훅이 fmt·clippy·test를 돌리고, 실패하면 턴 종료를 막는다. 막히면 고치거나, 고칠 수 없으면 실패를 그대로 보고한다.
- **워커 시작 전 검사:** 워커 스크립트는 Codex를 돌리기 전에 fmt를 매번 확인하고, 툴체인이 바뀌었으면 clippy도 확인한다. 실패하면 실행하지 않는다. 리드는 계약 테스트를 쓴 뒤 `cargo fmt --all`로 정리하고 워커를 띄운다.
- **툴체인 변경 감지:** `rust-toolchain.toml`은 최신 stable을 따른다(업데이트는 사용자가 원할 때 `rustup update`로). 마지막으로 검증을 통과한 버전과 툴체인이 다르면 세션 시작 때 알림이 온다. 새 경고는 리드가 고치고 별도 커밋으로 남긴다.
- **확인 요청:** `git commit`·`git push`는 사용자에게 확인 창이 뜬다. 계약 파일(`docs/modules/**`, `docs/data-spec.md`, `crates/meari-core/src/*.rs`) 편집은 확인 창 없이 진행된다(2026-11-29 사용자 결정). 그래서 위 "즉시 에스컬레이션"에 해당하는 계약 변경은 편집하기 전에 리드가 직접 사용자에게 묻는다. 승인된 계획 안의 계약 변경은 단계 보고에 빠짐없이 적는다.
- **자문 기록:** `scripts/advisor.ps1`이 질문과 답변을 `.work/advisor/<날짜>.md`에 덧붙인다. 단계 보고에서 근거로 인용한다.
- **어드바이저 읽기 전용:** 어드바이저는 `agy`의 계획 모드(`--mode plan`)로 돈다. 스크립트가 실행 전후의 `.work/` 밖 저장소 상태를 비교해, 바뀌었으면 종료 코드 2와 경고를 낸다. 그때는 리드가 `git status`로 확인한다.

## 어드바이저 호출 시점
어드바이저도 사용량을 쓰고 응답에 몇 분이 걸린다. 다음 경우에만 부른다.
- 단계 계획을 사용자에게 보여주기 직전
- 설계 분기점(예: `If-Match` 경합 처리, 3-way 판정 경계 사례, GC 참조 안전성)
- 같은 작업에서 워커가 두 번 실패했을 때

어드바이저는 이 대화를 모른다. 질문, 관련 파일 경로, 리드가 고려한 선택지를 질문 파일(`.work/advisor/q-<이름>.md`)에 함께 적고, 백그라운드로 실행해 완료 알림을 기다린다. 스크립트 출력의 끝에 답이 있다.
```
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/advisor.ps1 -Question .work/advisor/q-<이름>.md -Title "<짧은 제목>"
```

## 작업 명세 템플릿

~~~markdown
---
allow:
  - <워커가 고쳐도 되는 경로 글롭. 예: crates/meari-core/src/policy/**>
deny:
  - <allow 안에서도 막을 경로. 예: crates/meari-core/tests/contract_*.rs>
timeout_min: 30
---
# <단계>-<번호>: <제목>

## 목표
<한두 문장>

## 읽을 것
- <interface.md 섹션, 관련 소스 경로>

## 요구사항
- <구현할 동작, 지켜야 할 시그니처, 주의할 경계 사례>

## 완료 기준
- <통과해야 할 테스트·조건>
~~~
