# 독립 리뷰어: Codex CLI(codex exec, 읽기 전용)로 계획·설계·구현을 검토하고,
# 질문과 답을 .work/reviews/<날짜>.md에 덧붙인다.
#
# 사용:
#   pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/reviewer.ps1 -Question .work/reviews/q-<이름>.md -Title "<짧은 제목>" [-Effort high]
#
# 종료 코드: 0 답을 받음, 1 codex 실패·시간 초과·빈 답, 2 답은 받았지만 실행 중 .work/ 밖의 저장소 파일이 바뀜(리드가 확인).
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Question,
    [Parameter(Mandatory)] [string] $Title,
    [string] $Model = 'gpt-6.3-astra',
    [string] $Effort,
    [int] $TimeoutMinutes = 30
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot

function Resolve-CodexPath {
    if ($env:CODEX_EXE) { return $env:CODEX_EXE }
    $onPath = Get-Command codex -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($onPath) { return $onPath.Source }
    $app = Get-AppxPackage -Name OpenAI.Codex -ErrorAction SilentlyContinue
    if ($app) { return Join-Path $app.InstallLocation 'app\resources\codex.exe' }
    throw 'Codex CLI를 찾지 못했습니다. $env:CODEX_EXE에 codex.exe 경로를 지정하세요.'
}

function Remove-SecretEnvironment {
    Get-ChildItem env: | Where-Object { $_.Name -match '^(MEARI_S3_|AWS_)' } |
        ForEach-Object { Remove-Item "env:$($_.Name)" }
}

function Get-RepoSnapshot {
    $lines = git -C $repoRoot status --porcelain --untracked-files=all 2>$null |
        Where-Object { $_ -and ($_.Substring(3) -notmatch '^\.work/') }
    $entries = foreach ($line in $lines) {
        $path = $line.Substring(3).Trim('"')
        $full = Join-Path $repoRoot $path
        $hash = if (Test-Path -LiteralPath $full -PathType Leaf) { (Get-FileHash -LiteralPath $full).Hash } else { '-' }
        "$($line.Substring(0, 2)) $path $hash"
    }
    return ($entries | Sort-Object) -join "`n"
}

$codex = Resolve-CodexPath
$questionPath = if ([IO.Path]::IsPathRooted($Question)) { $Question } else { Join-Path $repoRoot $Question }
$questionText = Get-Content -Raw -Encoding UTF8 -LiteralPath $questionPath
if (-not $questionText.Trim()) { throw "질문 파일이 비어 있습니다: $questionPath" }

$role = @'
너는 Meari 프로젝트(Rust, Cloudflare R2 기반 무서버 파일 동기화)의 독립 리뷰어다.
리드(다른 AI)가 검토 요청과 관련 파일 경로를 넘긴다. 너는 리드의 대화 맥락을 모르므로, 저장소의 실제 소스와 문서를 직접 읽어 확인한다.

규칙:
- 읽기 전용이다. 파일을 만들거나 고치거나 지우지 않는다.
- 판단 기준: docs/STATUS.md(확정된 설계 결정), docs/modules/*/interface.md와 docs/data-spec.md(고정 계약), docs/CONSTITUTION.md와 docs/engineering-rules.md(설계·코드 리뷰 기준).
- 한국어로 간결하고 명확하게 답한다. 형식:
  1. 총평 — 승인 권고 / 조건부 승인 / 수정 필요 중 하나와 핵심 이유
  2. 주요 지적 — 항목별로 근거(파일:행)와 대안. 실제 소스에서 확인한 사실만 적는다
  3. 경계 사례·위험 — 데이터 유실, 동시성, 플랫폼(Windows/Linux) 차이, 계약 불일치
  4. 리드에게 보낼 결정 초안 — 사용자가 그대로 승인하거나 선택할 수 있는 짧은 결정 블록
- 문제가 없는 부분은 억지로 지적하지 말고 문제없다고만 적는다.

검토 요청:
'@

$reviewDir = Join-Path $repoRoot '.work/reviews'
New-Item -ItemType Directory -Force $reviewDir | Out-Null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$promptFile = Join-Path $reviewDir "prompt-$stamp.tmp.md"
$resultFile = Join-Path $reviewDir "result-$stamp.tmp.md"
$logFile = Join-Path $reviewDir "run-$stamp.tmp.log"
$logErrFile = "$logFile.err"
$logMd = Join-Path $reviewDir "$(Get-Date -Format 'yyyy-MM-dd').md"

Set-Content -Encoding utf8NoBOM -LiteralPath $promptFile -Value "$role`n$questionText"
Add-Content -Encoding utf8 -LiteralPath $logMd "## $(Get-Date -Format 'HH:mm:ss') 리뷰 요청 — $Title ($Model, codex)`n`n$questionText`n"

$before = Get-RepoSnapshot
$watch = [Diagnostics.Stopwatch]::StartNew()
Remove-SecretEnvironment

$codexArgs = @('exec', '-m', $Model, '-s', 'read-only', '-C', $repoRoot, '-o', $resultFile, '--ephemeral', '--color', 'never')
if ($Effort) { $codexArgs += @('-c', "model_reasoning_effort=$Effort") }
$codexArgs += '-'
$argLine = ($codexArgs | ForEach-Object { '"' + ($_ -replace '"', '\"') + '"' }) -join ' '

$proc = Start-Process -FilePath $codex -ArgumentList $argLine -WorkingDirectory $repoRoot -NoNewWindow -PassThru `
    -RedirectStandardInput $promptFile -RedirectStandardOutput $logFile -RedirectStandardError $logErrFile
$null = $proc.Handle
$timedOut = -not $proc.WaitForExit($TimeoutMinutes * 60000)
if ($timedOut) {
    taskkill /PID $proc.Id /T /F 2>&1 | Out-Null
    $proc.WaitForExit(10000) | Out-Null
    $exitCode = $null
} else {
    $proc.WaitForExit()
    $exitCode = $proc.ExitCode
}

$elapsed = [int]$watch.Elapsed.TotalSeconds
$answer = if (Test-Path -LiteralPath $resultFile) { Get-Content -Raw -Encoding UTF8 -LiteralPath $resultFile } else { '' }
if (-not $answer.Trim() -and (Test-Path -LiteralPath $logErrFile)) {
    $answer = (Get-Content -Encoding UTF8 -LiteralPath $logErrFile -Tail 40) -join "`n"
}
$after = Get-RepoSnapshot

Remove-Item -LiteralPath $promptFile, $resultFile, $logFile, $logErrFile -Force -ErrorAction SilentlyContinue

$status = if ($timedOut -or $exitCode -ne 0 -or -not $answer.Trim()) { 1 } elseif ($before -ne $after) { 2 } else { 0 }
$note = switch ($status) {
    1 {
        if ($timedOut) { "(시간 초과 $TimeoutMinutes 분 — 답을 받지 못함)" }
        else { "(codex 종료 코드 $exitCode, $elapsed 초 — 답을 받지 못함)" }
    }
    2 { "($elapsed 초 — 주의: 실행 중 .work/ 밖의 저장소 파일 상태가 바뀌었다. 리드가 git status로 확인할 것)" }
    default { "($elapsed 초)" }
}
Add-Content -Encoding utf8 -LiteralPath $logMd "## $(Get-Date -Format 'HH:mm:ss') 리뷰 결과 $note`n`n$answer`n"

$consoleEncoding = [Console]::OutputEncoding
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
try {
    "[리뷰어] $Model $note"
    "[기록] $logMd"
    ''
    $answer
} finally {
    [Console]::OutputEncoding = $consoleEncoding
}
exit $status
