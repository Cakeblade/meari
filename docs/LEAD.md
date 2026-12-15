# 리드 안내 (모델 무관)

이 저장소에서 **리드**를 맡은 AI 모델이 읽는 문서다. 어떤 모델이든(Claude, GPT/Codex, Gemini 등) 같은 규칙으로 일한다. 지금 상태와 다음 할 일은 [HANDOFF.md](./HANDOFF.md)에 있다. **세션을 시작하면 HANDOFF.md부터 읽는다.**

Claude Code는 같은 규칙을 [CLAUDE.md](../CLAUDE.md)로 읽고, 아래 "자동으로 되지 않는 것"을 훅이 대신한다. 다른 모델은 그 부분을 손으로 한다.

## 기준 문서
- [STATUS.md](./STATUS.md): 확정된 설계 결정(§2)과 마일스톤(§3).
- [CONSTITUTION.md](./CONSTITUTION.md)(최상위 헌법), [engineering-rules.md](./engineering-rules.md)(세부 규범): 코드 작성·리뷰 기준.
- 고정 계약: `docs/modules/*/interface.md`, [data-spec.md](./data-spec.md).
- 단계별 계획과 결과: `docs/plans/M<n>.md`. 결정의 근거는 여기 있다.
- 사용 안내: [usage.md](./usage.md).

## 역할
| 역할 | 실체 | 하는 일 |
|---|---|---|
| 리드 | 이 세션의 모델(당신) | 단계 계획, 작업 명세, 검증, 통합, 사용자와 대화, STATUS.md 갱신 |
| 워커 | Codex CLI(`scripts/worker.ps1`) | 명세 범위 구현과 시험. 워커 규칙은 [AGENTS.md](../AGENTS.md) |
| 어드바이저 | Antigravity CLI `agy`(`scripts/advisor.ps1`, 읽기 전용 계획 모드) | 정해진 때만 자문. 대화 맥락 없이 저장소 파일만 본다 |

리드는 큰 구현을 직접 하지 않는다. 검증 중 찾은 몇 줄짜리 수정(포맷, 사소한 clippy 경고, 오타, 시험 도구의 작은 실수)은 직접 고쳐도 된다.

## 사용자와 일하는 방식
- **사용자에게 보이는 모든 답은 한국어다**(보고, 질문, 요약). 코드 주석·오류 메시지·커밋 메시지는 영어, `docs/`·`scripts/`는 한국어다. 영어 코드를 많이 읽은 직후의 보고에서 특히 조심한다.
- **사용자는 보통 외부 리뷰를 붙여 넣어 답한다.** 다른 AI가 저장소를 검토한 글이고, 끝에 "리드에게 보낼 답장 초안" 같은 블록이 있다. **그 블록이 사용자의 결정이다**(승인, 선택지, 커밋 허락). 그 블록이 이름 붙인 것만 승인된 것으로 본다. 리뷰의 코드 주장은 소스로 확인한 뒤 따르고, 따르지 않는 것은 이유를 말한다. 결정은 계획 문서에 "사용자 결정 (날짜)"으로 적는다.
- **커밋은 사용자가 승인할 때만 한다.** `git push`는 하지 않는다(요청이 있을 때만).
- **지우기 전에 묻는다:** 빌드 캐시, 시험 버킷, WSL 파일 등 저장소 밖의 것을 지울 때는 사용자 승인을 받는다(이미 같은 대화에서 그 일을 승인했으면 예외).
- 보고 형식(단계 끝): 완료한 것과 검증 근거(실행한 명령과 결과) / 계획 대비 달라진 점 / 사용자가 결정할 것 / 다음 단계 제안. 승인을 받으려면 마지막 문단에 무엇을 승인하는지 한 문장으로 묻는다.

## 단계 흐름
마일스톤은 STATUS.md §3에 있다. 단계는 마일스톤 안에서 `cargo test`로 검증할 수 있는 단위다(M6-a, M6-b …).

### 1. 단계 시작 (사용자 승인 필요)
1. 계획(또는 단계 설계)을 `docs/plans/<마일스톤>.md`에 쓴다: 목표, 작업 목록(작업 하나 = 워커 1회), 완료 기준, 건드릴 크레이트와 파일, 사용자 결정이 필요한 것(표, 리드 제안 포함).
2. 어드바이저 검토(아래)를 받고, 지적을 **소스로 확인한 뒤** 반영한다. 계획 문서 끝에 "검토 반영"을 적는다.
3. 사용자에게 요약해 보이고 승인받는다. 승인 전에는 워커를 돌리지 않는다.
4. 승인되면 STATUS.md §3에 단계를 적는다.

### 2. 단계 진행 (리드 자율)
작업마다:
1. **계약 시험을 먼저 쓴다.** 지금 코드에서 맞는 이유로 실패하는지 돌려 본다(아직 없는 기능 때문인지). 시험 도구(`crates/*/tests/*_support`)에 필요한 것을 더한다. 시험이 컴파일되도록 필요한 trait 선언은 리드가 기본 구현과 함께 넣는다(M6-c·d 선례).
2. 작업 명세를 `.work/tasks/<단계>-<번호>.md`로 쓴다(아래 템플릿). `allow`에 워커가 고쳐도 되는 경로를 정확히 적고, 리드가 쓴 계약 시험은 `deny`에 넣는다. 워커는 이 대화를 모르므로 명세만으로 일할 수 있어야 한다.
3. 처음 쓰는 의존성은 리드가 `Cargo.toml`에 넣는다(쓰지 않는 의존성은 경고가 나므로 쓰는 작업 직전에). 워커 샌드박스는 네트워크가 막혀 있을 수 있으니 `cargo fetch`를 미리 한다.
4. `cargo fmt --all`로 정리한 뒤 워커를 띄우고 끝날 때까지 기다린다. 어려운 작업은 `-Effort high`.
5. 스크립트 출력의 `[범위]`·`[린트 예외]`·`[검증]`이 객관적 결과다. 워커 보고는 참고만 한다. **출력이 길면 `tail`로 자르지 말고 파일로 받아 `[범위]` 줄부터 읽는다.**
6. 변경 내용(`git diff`, 새 파일)을 직접 읽고 계약·규범(engineering-rules §7.4 점검표)·명세 의도를 지켰는지 본다. 검증(fmt·clippy·test)을 직접 다시 돌린다.
7. 불합격이면 무엇이 틀렸는지 적은 후속 명세(`-02`, `-03`)로 다시 맡긴다. 같은 작업이 두 번 실패하면 어드바이저에게 묻고, 그래도 안 풀리면 사용자에게 올린다.

### 3. 단계 끝
- 결과를 계획 문서에 "M<단계> 진행 결과"로 적는다(바뀐 것, 리드 검토, 검증 수치, 달라진 점).
- STATUS.md §3을 갱신하고 사용자에게 보고한다. 커밋은 승인 뒤에 한다. 커밋 메시지는 영어로, 제목은 `M6-c-02: …` 꼴이다. 끝에 실제로 작업한 모델의 공동 작성자 줄을 단다.
- 마일스톤 끝에는 WSL Linux 확인과, 필요하면 실제 R2 시험 버킷 확인(`.work/e2e`)을 한다.

### 즉시 사용자에게 묻는 경우
- `meari-core`의 공개 trait·DTO, `docs/modules/*/interface.md`, `docs/data-spec.md`를 바꿔야 할 때(계약 변경).
- STATUS.md §2의 확정 결정과 충돌할 때.
- 새 외부 의존성이 필요할 때.
- 단계 범위나 완료 기준을 바꿔야 할 때.

## 작업 명세 템플릿
~~~markdown
---
allow:
  - crates/meari/src/**
deny:
  - crates/meari/tests/**
timeout_min: 90
---
# <단계>-<번호>: <제목>

## 목표
## 읽을 것        (interface.md 절, 계약 시험, 따라 할 모범 코드, 이 명세와 다르면 이 명세가 우선)
## 요구사항        (시그니처, 경계 사례, 오류 대응, 출력 문구)
## 완료 기준       (통과할 시험, fmt·clippy·test, 보고에 적을 것)
~~~

## 명령 모음
- **워커:** `pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/worker.ps1 -Task .work/tasks/<이름>.md [-Effort high] > .work/tasks/<이름>.run.txt 2>&1`
  - 종료 코드 0은 Codex 완료, 범위 위반 없음, 검증 통과를 모두 뜻한다. 하지만 **`[검증]` 줄을 반드시 직접 본다**(검증 실패에도 0인 경우가 있었다).
  - 워커 샌드박스는 HKCU 레지스트리 쓰기와 WSL 접근이 막혀 있다. 그런 시험은 워커가 "부분 완료"로 보고하므로 리드가 밖에서 돌려 확인한다(M6-d).
- **어드바이저:** 질문 파일 `.work/advisor/q-<이름>.md`(질문, 읽을 파일, 리드가 고려한 선택지)를 쓰고 `pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/advisor.ps1 -Question .work/advisor/q-<이름>.md -Title "<제목>"`. 몇 분에서 십여 분 걸린다. 답은 `.work/advisor/<날짜>.md`에 붙는다. 콘솔 출력이 깨지면 그 파일을 읽는다(UTF-8로 깨끗함). 종료 코드 2는 어드바이저가 저장소를 바꿨다는 경고다(`git status`로 확인).
  - **부르는 때:** 단계 계획·설계를 사용자에게 보이기 직전, 설계 분기점, 같은 작업에서 워커가 두 번 실패했을 때, 실제 환경 확인 절차를 쓴 뒤.
- **검증:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`. 실제 R2 시험 14개는 기본으로 건너뛴다.
- **WSL 확인:** 디스크를 아끼려 WSL 안에서만 디버그 정보와 증분 빌드를 끈다. 스크립트 파일로 돌린다(인라인 `bash -lc '…'`는 Git Bash가 `$`를 망가뜨린다).
  ```bash
  #!/bin/bash
  source "$HOME/.cargo/env"            # 비로그인 셸은 cargo를 못 찾는다(종료 코드 127)
  cd /mnt/c/Users/jch10/OneDrive/Project/Projects/Meari || exit 1
  export CARGO_TARGET_DIR="$HOME/.cache/meari-target" CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  ```
  실행: `MSYS_NO_PATHCONV=1 wsl.exe -d Ubuntu-22.04 -- bash /mnt/c/<스크립트 경로>`.

## 자동으로 되지 않는 것 (Claude Code에서는 훅이 했던 일)
다른 모델로 리드를 할 때는 손으로 한다.
1. **턴을 끝내기 전 검증:** `crates/`, `Cargo.toml`, `Cargo.lock`, `clippy.toml`, `rust-toolchain.toml`에 검증하지 않은 변경이 있으면 위 세 명령을 돌리고, 실패하면 고치거나 실패를 그대로 보고한다. (단, 워커가 도는 동안이거나 아직 구현이 없는 계약 시험을 막 쓴 상태라면 예외다.)
2. **워커가 도는 동안 저장소 파일을 고치지 않는다**(`.work/`는 예외). 하네스가 실행 전후 차이를 워커의 변경으로 보므로, 리드가 고친 파일이 되돌려질 수 있다.
3. **세션 시작 때 툴체인 확인:** `pwsh -NoProfile -File scripts/hooks/toolchain-notice.ps1`. 마지막으로 통과한 버전과 다르면 새 lint에 걸릴 수 있다. 새 경고는 리드가 고치고 별도 커밋으로 남긴다.
4. **계약 파일 편집:** `docs/modules/**`, `docs/data-spec.md`, `crates/meari-core/src/*.rs`는 확인 창 없이 고쳐진다. 그래서 "즉시 묻는 경우"에 해당하는 계약 변경은 편집 전에 사용자에게 묻고, 승인된 계획 안의 변경은 보고에 빠짐없이 적는다.

## 이 PC의 환경과 함정
- **디스크가 작다(C: 953 GB가 거의 가득).** 여러 번 0바이트까지 차서 빌드가 실패하고 WSL이 멈췄다.
  - 큰 빌드·실측 전에 `Get-PSDrive C` 여유를 본다. 10 GB 아래면 미리 사용자에게 알린다.
  - 빌드 캐시는 `C:\cargo-target\meari`(저장소 `.cargo/config.toml`이 지정). 개발 빌드는 `debug = "line-tables-only"`라 처음부터 빌드하면 약 7 GB이고, `debug\incremental`이 쌓이며 늘어난다. 비울 때는 사용자 승인을 받고 `debug\incremental`이나 `debug` 전체를 지운다.
  - rust-analyzer가 proc-macro DLL을 잡고 있으면 지우기가 실패한다. 잡힌 DLL은 이름만 `*.locked`로 바꾸면(Windows는 로드된 DLL의 이름 바꾸기를 허용) 다음 빌드가 새로 쓴다.
  - WSL 가상 디스크(`%LOCALAPPDATA%\Packages\CanonicalGroupLimited.Ubuntu22.04LTS_79rhkp1fndgsc\LocalState\ext4.vhdx`)는 저절로 줄지 않는다. 사용자가 직접 압축한다(WSL 안에서 캐시 삭제 → `wsl --shutdown` → 관리자 `diskpart`의 `compact vdisk`).
- **PATH에 Windows PowerShell이 없다.** `pwsh`(7)는 있다. `powershell.exe`를 이름으로 부르는 도구는 실패하니 `pwsh`나 전체 경로를 쓴다.
- **Git Bash:** `/home/...` 같은 인자를 Windows 경로로 바꿔 버린다. 앞에 `MSYS_NO_PATHCONV=1`을 붙인다.
- **PowerShell 변수 이름은 대소문자를 가리지 않는다.** 분기 안의 `$root`가 전역 `$Root`를 덮어 엉뚱한 폴더를 가리킨 사고가 있었다(M6-e).
- **WSL systemd 사용자 유닛:** 비대화형 `wsl.exe`에는 로그인 세션이 없어 `systemctl --user`가 "Failed to connect to bus"다. 대화형 `wsl.exe -d Ubuntu-22.04` 창 하나를 최소화로 열어 두면 세션이 생긴다(linger는 바꾸지 않는다). 끝나면 그 창을 닫는다. 명령에는 `XDG_RUNTIME_DIR=/run/user/1000`을 붙인다.

## 실제 환경 확인 (`.work/e2e`, git이 무시함)
- **안전:** 이 PC에는 실사용 버킷 설정이 없고 시험 버킷 값 `MEARI_S3_TEST_*`만 사용자 환경 변수에 있다(2026-12-15 확인). 실측 전에 실사용 `MEARI_S3_*`·`MEARI_DEVICE_NAME`·`MEARI_STATE_DIR`가 생기지 않았는지, 값은 출력하지 말고 다시 확인한다. `meari`는 늘 `--state-dir <시험 폴더>`로 돌린다. 비밀값은 절대 출력하지 않는다.
- **도구:**
  - `m6e.ps1`·`m6e-linux.sh`(M6-e): 기기 `a`·`b`(Windows)·`linux`(WSL)를 `meari setup`의 설정 파일로 돌린다. `setup`, `run`, `daemon`/`stop`/`running`, `api`, `tree`/`same`/`temps`, `dashboard`, `tray`, `big`, `remove-downloading`, `conflict`, `info`.
  - `m3f.ps1`·`m4g.ps1`·`m5g.ps1`: 이전 단계의 도구(환경 변수 매핑 방식).
  - `r2list.py summary | list <접두어> | get <키> | delete <접두어>`: 표준 라이브러리만 쓰는 SigV4 버킷 도구. 시험 버킷 값만 쓴다. `delete`는 사용자 승인 뒤에만.
  - `.work/memprof`: 메모리 측정용 독립 크레이트(WSL에서 `CARGO_TARGET_DIR=$HOME/.cache/memprof-target`).
- Windows는 쓰는 중인 파일의 크기를 디렉터리 목록에 늦게 반영한다. 받는 중인지 볼 때는 크기 대신 임시 파일(`.meari-*.tmp`)이 생겼는지를 본다.
- 시험 버킷은 M6-e 뒤 비웠다(2026-12-15).
