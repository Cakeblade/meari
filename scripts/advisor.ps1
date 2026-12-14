# 어드바이저 자문: Antigravity CLI(agy -p)로 Gemini에게 묻고, 질문과 답을 .work/advisor/<날짜>.md에 덧붙인다.
# 어드바이저는 이 대화를 모르므로, 질문 파일에 질문·관련 파일 경로·리드가 고려한 선택지를 함께 적는다.
#
# 사용:
#   pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/advisor.ps1 -Question .work/advisor/q-<이름>.md -Title "<짧은 제목>"
#   (몇 분 걸린다. 리드는 백그라운드로 실행하고 완료 알림을 기다린다.)
#
# 종료 코드: 0 답을 받음, 1 agy 실패·빈 답, 2 답은 받았지만 실행 중 .work/ 밖의 저장소 파일이 바뀜(리드가 확인).
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Question,
    [Parameter(Mandatory)] [string] $Title,
    [string] $Model = 'gemini-4-carbon-high',
    [int] $TimeoutMinutes = 30
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$agy = Join-Path $env:USERPROFILE '.gemini\bin\agy.exe'
if (-not (Test-Path -LiteralPath $agy)) {
    $command = Get-Command agy -ErrorAction SilentlyContinue
    if (-not $command) { throw "agy를 찾지 못했습니다: $agy" }
    $agy = $command.Source
}

$questionPath = if ([IO.Path]::IsPathRooted($Question)) { $Question } else { Join-Path $repoRoot $Question }
$questionText = Get-Content -Raw -Encoding UTF8 -LiteralPath $questionPath
if (-not $questionText.Trim()) { throw "질문 파일이 비어 있습니다: $questionPath" }

$role = @'
너는 Meari 프로젝트(Rust, Cloudflare R2 기반 무서버 파일 동기화)의 설계 자문역이다.
리드(다른 AI)가 질문과 관련 파일 경로를 넘긴다. 너는 리드의 대화 맥락을 모르므로, 질문에 없는 전제는 저장소의 파일을 직접 읽어 확인한다.

규칙:
- 읽기만 한다. 파일을 만들거나 고치거나 지우지 않고, 명령을 실행하지 않는다.
- 읽을 수 있는 곳은 이 저장소와 cargo 레지스트리의 크레이트 소스(`~/.cargo/registry/src`)뿐이다. 그 밖의 파일은 열지 않는다(권한이 없어 답 전체가 사라진다). 확인할 수 없는 크레이트 동작은 아는 대로 답하되 확신 정도를 밝힌다.
- 판단 기준: docs/STATUS.md(확정된 설계 결정), docs/modules/*/interface.md와 docs/data-spec.md(고정 계약), docs/CONSTITUTION.md와 docs/engineering-rules.md(설계·코드 리뷰 기준).
- 한국어로, 리드가 바로 행동할 수 있게 짧게 답한다. 형식:
  1. 권고 — 무엇을 할지(항목별로 "유지" 또는 "바꿈: 무엇을, 왜")
  2. 근거 — 핵심 이유와 문서·코드 위치(파일:행)
  3. 위험 — 놓치기 쉬운 경계 사례, 데이터 유실 가능성
  4. 확인할 것 — 리드가 검증해야 할 테스트나 조건
- 확신이 없는 부분은 그렇다고 밝힌다. 리드의 계획에 문제가 없으면 덧붙이지 말고 그렇다고만 말한다.

리드의 질문:
'@
$prompt = "$role`n$questionText"

function Get-RepoSnapshot {
    # .work/ 밖의 변경 상태: 추적 파일의 변경과 새 파일. 내용이 바뀌면 해시로 잡는다.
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

$logDir = Join-Path $repoRoot '.work/advisor'
New-Item -ItemType Directory -Force $logDir | Out-Null
$logFile = Join-Path $logDir "$(Get-Date -Format 'yyyy-MM-dd').md"
Add-Content -Encoding utf8 -LiteralPath $logFile "## $(Get-Date -Format 'HH:mm:ss') 질문 — $Title ($Model, agy)`n`n$questionText`n"

$before = Get-RepoSnapshot
$watch = [Diagnostics.Stopwatch]::StartNew()
# agy writes UTF-8, but PowerShell decodes a native command's output with the console code page
# (CP949 on this PC), which garbles the Korean answer. Decode it as UTF-8 for the call only.
$consoleEncoding = [Console]::OutputEncoding
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Push-Location $repoRoot
try {
    # Headless mode cannot ask for tool permissions, and a single refused tool ends the turn with no
    # answer. So allow the read-only tools for this session only, both by name and scoped to the
    # repository and the cargo registry sources (for questions about dependency crates). Editing and
    # command tools stay unapproved and are refused.
    $tools = 'read_file', 'list_dir', 'grep_search', 'find_by_name', 'view_file', 'view_file_outline', 'view_code_item', 'codebase_search'
    $roots = @($repoRoot, (Join-Path $env:USERPROFILE '.cargo\registry\src')) | Where-Object { Test-Path -LiteralPath $_ }
    $allow = @($tools) + @(foreach ($tool in $tools) { foreach ($root in $roots) { "$tool($root)" } })
    $readOnly = @{ permissions = @{ allow = $allow } } | ConvertTo-Json -Compress -Depth 4
    [string[]]$extraDirs = @($roots | Where-Object { $_ -ne $repoRoot } | ForEach-Object { '--add-dir'; $_ })
    $output = & $agy -p $prompt --model $Model --mode plan --settings $readOnly @extraDirs --print-timeout "$($TimeoutMinutes)m" 2>&1
    $exitCode = $LASTEXITCODE
} finally {
    Pop-Location
    [Console]::OutputEncoding = $consoleEncoding
}
$elapsed = [int]$watch.Elapsed.TotalSeconds
$answer = (@($output) | ForEach-Object { "$_" }) -join "`n"
$after = Get-RepoSnapshot

# agy reports a refused tool by printing only this notice; a real answer that quotes it is not one.
$refused = $answer -match '^\s*jetski: no output produced'
$status = if ($exitCode -ne 0 -or -not $answer.Trim() -or $refused) { 1 } elseif ($before -ne $after) { 2 } else { 0 }
$note = switch ($status) {
    1 { "(agy 종료 코드 $exitCode, $elapsed 초 — 답을 받지 못함)" }
    2 { "($elapsed 초 — 주의: 실행 중 .work/ 밖의 저장소 파일 상태가 바뀌었다. 리드가 git status로 확인할 것)" }
    default { "($elapsed 초)" }
}
Add-Content -Encoding utf8 -LiteralPath $logFile "## $(Get-Date -Format 'HH:mm:ss') 답변 $note`n`n$answer`n"

# Print in UTF-8 too: callers that read this output as UTF-8 would otherwise see the answer
# garbled, although the log file above is fine.
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
try {
    "[어드바이저] $Model $note"
    "[기록] $logFile"
    ''
    $answer
} finally {
    [Console]::OutputEncoding = $consoleEncoding
}
exit $status
