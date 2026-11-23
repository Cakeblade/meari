# SessionStart 훅: 툴체인이 마지막으로 fmt·clippy를 통과한 버전과 다르면 리드와 사용자에게 알린다.
# rust-toolchain.toml은 최신 stable을 따르므로, 툴체인이 바뀌면 새 lint 규칙에 기존 코드가 걸릴 수 있다.
$ErrorActionPreference = 'Stop'
$repoRoot = if ($env:CLAUDE_PROJECT_DIR) { $env:CLAUDE_PROJECT_DIR } else { Split-Path -Parent (Split-Path -Parent $PSScriptRoot) }
. (Join-Path $repoRoot 'scripts/lib/verify.ps1')

$recorded = Get-RecordedToolchain $repoRoot
if (-not $recorded) { exit 0 }
$current = Get-ToolchainVersion $repoRoot
if ($recorded -eq $current) { exit 0 }

$context = "툴체인이 바뀌었다: $recorded → $current. 새 clippy·rustfmt 규칙 때문에 기존 코드가 검증에 실패할 수 있다. 워커를 돌리기 전에 전체 검증(fmt·clippy·test)을 먼저 돌리고, 새 경고는 리드가 고쳐 별도 커밋으로 남겨라. (워커 스크립트도 시작 전에 기준선을 확인한다.)"
@{
    systemMessage      = "툴체인 변경 감지: $recorded → $current"
    hookSpecificOutput = @{ hookEventName = 'SessionStart'; additionalContext = $context }
} | ConvertTo-Json -Compress -EscapeHandling EscapeNonAscii
exit 0
