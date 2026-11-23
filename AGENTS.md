# Meari 워커 지침 (AGENTS.md)

이 저장소에서 너(Codex)는 **워커**다. 리드(Claude)가 작성한 작업 명세 하나를 받아 그 범위만 구현하고 보고한다. 사용자와 직접 대화하지 않으며, 판단이 필요한 것은 멈추고 보고에 적는다.

## 환경
- Windows이고, 저장소의 텍스트 파일은 모두 UTF-8이다. PowerShell로 파일을 읽을 때는 항상 `Get-Content -Encoding UTF8`을 쓴다. 생략하면 한글이 깨진다.
- 명세와 최종 보고는 한국어지만, 코드 안의 글(주석, doc 주석, 에러·로그 메시지)은 영어로 쓴다(CODING_STANDARDS §5).

## 작업 전에 읽을 것
- 작업 명세에 적힌 파일과 문서
- [docs/CODING_STANDARDS.md](docs/CODING_STANDARDS.md), [docs/RUST_GUIDELINES.md](docs/RUST_GUIDELINES.md) — 모든 코드에 적용된다. 특히 RUST_GUIDELINES §3의 금지 규칙
- 계약을 구현하는 작업이면 해당 `docs/modules/*/interface.md`와 [docs/data-spec.md](docs/data-spec.md)

## 경계
- 명세 맨 위 front matter의 `allow` 밖이거나 `deny`에 걸리는 파일은 고치지 않는다. 고쳐야 할 것 같으면 보고의 "리드가 판단할 것"에 적는다. 범위 밖 변경은 실행이 끝난 뒤 자동으로 되돌려진다.
- `meari-core`의 공개 trait·DTO 시그니처와 `docs/` 아래 문서는 바꾸지 않는다. 명세가 명시적으로 허용한 경우만 예외다.
- 새 외부 의존성을 추가하지 않는다. 루트 `Cargo.toml`의 `[workspace.dependencies]`에 있는 것만 쓴다.
- git commit·push·branch·stash 같은 저장소 조작을 하지 않는다.
- 네트워크가 막혀 있을 수 있다. 크레이트 다운로드가 필요하면 우회하지 말고 보고한다.

## 끝내기 전에 확인
```
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
명세가 검증 범위를 따로 지정하면 그에 따른다. 실패한 채로 끝낼 때는 실패 내용을 그대로 보고한다. 실행이 끝나면 같은 검증이 다시 돌므로, 보고에는 실제 결과만 적는다.

## 최종 보고 형식
리드는 마지막 메시지만 읽는다. 마지막 메시지는 아래 형식으로 쓴다.

```markdown
## 결과: 완료 | 부분 완료 | 실패
## 변경 파일
- <경로> — <한 줄 요약>
## 검증
- <실행한 명령> → <통과/실패, 실패 시 핵심 에러>
## 명세와 다르게 한 점
- <없으면 "없음">
## 리드가 판단할 것
- <막힌 점, 계약·문서 수정이 필요해 보이는 곳, 범위 밖에서 발견한 문제. 없으면 "없음">
```
