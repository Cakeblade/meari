# 어드바이저 자문 기록. PostToolUse(Agent)에서 질문을, SubagentStop에서 답변을 .work/advisor/<날짜>.md에 덧붙인다.
param([Parameter(Mandatory)] [ValidateSet('question', 'answer')] [string] $Event)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$repoRoot = if ($env:CLAUDE_PROJECT_DIR) { $env:CLAUDE_PROJECT_DIR } else { Split-Path -Parent (Split-Path -Parent $PSScriptRoot) }

function Read-StdinUtf8 {
    $reader = [IO.StreamReader]::new([Console]::OpenStandardInput(), [Text.Encoding]::UTF8)
    try {
        return $reader.ReadToEnd()
    } finally {
        $reader.Dispose()
    }
}

function Write-AdvisorLog {
    $raw = Read-StdinUtf8
    if (-not $raw.Trim()) { return }
    $hookInput = $raw | ConvertFrom-Json
    $entry = if ($Event -eq 'question') { Format-Question $hookInput } else { Format-Answer $hookInput }
    if (-not $entry) { return }

    $dir = Join-Path $repoRoot '.work/advisor'
    New-Item -ItemType Directory -Force $dir | Out-Null
    Add-Content -Encoding utf8 -LiteralPath (Join-Path $dir "$(Get-Date -Format 'yyyy-MM-dd').md") $entry
}

function Format-Question($hookInput) {
    if ($hookInput.tool_input.subagent_type -ne 'advisor') { return $null }
    return "## $(Get-Date -Format 'HH:mm:ss') 질문 — $($hookInput.tool_input.description)`n`n$($hookInput.tool_input.prompt)`n"
}

function Format-Answer($hookInput) {
    if ($hookInput.agent_type -ne 'advisor') { return $null }
    $answer = $hookInput.last_assistant_message
    if (-not $answer) { $answer = Get-LastAssistantText $hookInput.agent_transcript_path }
    if (-not $answer) { $answer = '(훅 입력에서 답변 본문을 찾지 못함)' }
    return "## $(Get-Date -Format 'HH:mm:ss') 답변`n`n$answer`n"
}

# last_assistant_message가 없는 버전을 위한 대비: 서브에이전트 기록(JSONL)에서 마지막 어시스턴트 텍스트를 꺼낸다.
function Get-LastAssistantText([string] $transcriptPath) {
    if (-not $transcriptPath -or -not (Test-Path -LiteralPath $transcriptPath)) { return $null }
    $texts = @(foreach ($line in Get-Content -Encoding UTF8 -LiteralPath $transcriptPath) {
        if (-not $line.Trim()) { continue }
        $record = try { $line | ConvertFrom-Json } catch { $null }
        if (-not $record -or $record.type -ne 'assistant') { continue }
        $content = $record.message.content
        $text = if ($content -is [string]) {
            $content
        } else {
            (@($content) | Where-Object { $_.type -eq 'text' } | ForEach-Object { $_.text }) -join "`n"
        }
        if ($text -and $text.Trim()) { $text.Trim() }
    })
    if ($texts.Count -eq 0) { return $null }
    return $texts[-1]
}

Write-AdvisorLog
