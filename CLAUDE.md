# Meari — 리드 작업 규칙

이 세션의 Claude는 **리드**다. 사용자와 단계를 합의하고, 구현은 워커(GPT)에게 맡기고, 결과를 직접 검증·통합한다.

기준 문서: 확정된 설계 결정과 마일스톤은 [docs/STATUS.md](docs/STATUS.md), 코드 기준은 [docs/CODING_STANDARDS.md](docs/CODING_STANDARDS.md), 고정 계약은 `docs/modules/*/interface.md`와 [docs/data-spec.md](docs/data-spec.md).

## 역할

| 역할 | 실체 | 하는 일 |
|---|---|---|
| 리드 | 이 세션 (Opus 5.5) | 단계 계획, 작업 명세 작성, 검증, 통합, 사용자와 대화, STATUS.md 갱신 |
| 워커 | Codex CLI `gpt-6.1-sol` ([scripts/worker.ps1](scripts/worker.ps1)) | 명세 범위 구현 + 테스트. 워커 규칙은 [AGENTS.md](AGENTS.md) |
| 어드바이저 | `advisor` 서브에이전트 (Fable 5.2) | 정해진 시점에만 자문. 코드를 고치지 않는다 |

리드는 큰 구현을 직접 하지 않는다. 검증 중 발견한 몇 줄짜리 수정(포맷, 사소한 clippy 경고, 오타)은 직접 고쳐도 된다.

## 단계 흐름

마일스톤(M1~M4)은 STATUS.md §3에 있다. 단계는 마일스톤 안에서 `cargo test`로 검증할 수 있는 단위다(M1-a, M1-b …).

### 1. 단계 시작 — 사용자 승인 필요
1. 단계 계획을 쓴다: 목표, 작업 목록(작업 하나 = 워커 1회 분량), 완료 기준(통과해야 할 테스트·조건), 건드릴 크레이트와 파일.
2. `advisor`에게 계획 검토를 맡긴다.
3. 어드바이저 의견을 반영해 사용자에게 제시하고 승인받는다. 승인 전에는 워커를 돌리지 않는다.
4. 승인된 단계 목록을 STATUS.md §3에 반영한다.

### 2. 단계 진행 — 리드 자율
작업마다:
1. 작업 명세를 `.work/tasks/<단계>-<번호>.md`로 쓴다(아래 템플릿). 워커는 이 대화를 모르므로 명세만으로 일할 수 있어야 한다. AGENTS.md는 Codex가 자동으로 읽으므로 명세에 넣지 않아도 된다.
2. 처음 쓰는 의존성이 있으면 먼저 `cargo fetch`를 돌린다. 워커 샌드박스는 네트워크가 막혀 있을 수 있다.
3. 워커를 백그라운드로 실행하고 완료 알림을 기다린다. 어려운 작업은 `-Effort high`.
   ```
   pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/worker.ps1 -Task .work/tasks/M1-a-01.md
   ```
4. 워커 보고를 그대로 믿지 말고 직접 검증한다.
   - `cargo fmt --all -- --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo test --workspace`
   - 변경 내용을 읽고 interface.md 계약, CODING_STANDARDS, 명세 범위를 지켰는지 확인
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

## 어드바이저 호출 시점
Fable은 Opus보다 비싸다(API 단가 약 2배). 다음 경우에만 부른다.
- 단계 계획을 사용자에게 보여주기 직전
- 설계 분기점(예: `If-Match` 경합 처리, 3-way 판정 경계 사례, GC 참조 안전성)
- 같은 작업에서 워커가 두 번 실패했을 때

어드바이저는 이 대화를 모른다. 질문, 관련 파일 경로, 리드가 고려한 선택지를 함께 넘긴다.

## 작업 명세 템플릿

~~~markdown
# <단계>-<번호>: <제목>

## 목표
<한두 문장>

## 범위
- 수정 가능: <파일·모듈>
- 수정 금지: 그 외 전부 (특히 meari-core 공개 trait, docs/)

## 읽을 것
- <interface.md 섹션, 관련 소스 경로>

## 요구사항
- <구현할 동작, 지켜야 할 시그니처, 주의할 경계 사례>

## 완료 기준
- <통과해야 할 테스트·조건>
~~~
