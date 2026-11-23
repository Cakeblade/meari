# Stop 훅: 리드가 턴을 끝낼 때, 검증되지 않은 빌드 변경이 있으면 fmt·clippy·test를 돌리고 실패하면 종료를 막는다.
# 빌드 변경이 없거나, 같은 변경 상태가 이미 통과했거나, 워커가 실행 중이면 바로 통과시킨다.
$ErrorActionPreference = 'Stop'
$repoRoot = if ($env:CLAUDE_PROJECT_DIR) { $env:CLAUDE_PROJECT_DIR } else { Split-Path -Parent (Split-Path -Parent $PSScriptRoot) }
. (Join-Path $repoRoot 'scripts/lib/verify.ps1')

$raw = [Console]::In.ReadToEnd()
$hookInput = if ($raw.Trim()) { $raw | ConvertFrom-Json } else { $null }

if ((Test-WorkerRunning $repoRoot) -or (Test-WorkerProcess)) { exit 0 }
$fingerprint = Get-BuildFingerprint $repoRoot
if (-not $fingerprint -or (Test-PassedFingerprint $repoRoot $fingerprint)) { exit 0 }

# 같은 실패 상태로 두 번째 멈춤이면 통과시킨다(무한 반복 방지). 리드는 첫 차단 때 실패를 보고하라는 지시를 받았다.
$blockFile = Join-Path (Get-StateDir $repoRoot) 'last-block.txt'
$sameBlockedState = (Test-Path $blockFile) -and ((Get-Content -Raw $blockFile).Trim() -eq $fingerprint)
if ($hookInput.stop_hook_active -and $sameBlockedState) {
    @{ systemMessage = '턴 종료 검사: 빌드 검증이 실패한 상태로 턴이 끝났습니다 (.work/state/gate.log).' } |
        ConvertTo-Json -Compress -EscapeHandling EscapeNonAscii
    exit 0
}

$results = @(Invoke-BuildChecks $repoRoot (Join-Path (Get-StateDir $repoRoot) 'gate.log'))
$failed = $results | Where-Object { -not $_.Passed } | Select-Object -First 1
if (-not $failed) {
    Save-PassedFingerprint $repoRoot $fingerprint
    exit 0
}

Set-Content $blockFile $fingerprint
$reason = @"
턴 종료 검사 실패: cargo $($failed.Name) ($(Format-CheckSummary $results))
$($failed.Tail)

고친 뒤 턴을 끝내라. 지금 고칠 수 없으면 실패 사실과 원인을 사용자에게 그대로 보고하고 끝내라. 전체 출력: .work/state/gate.log
"@
@{ decision = 'block'; reason = $reason } | ConvertTo-Json -Compress -EscapeHandling EscapeNonAscii
exit 0
