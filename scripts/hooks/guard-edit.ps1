# PreToolUse 훅: 워커 실행 중에는 리드가 저장소 파일을 고치지 못하게 막는다(.work/ 는 예외).
# 워커 하네스는 실행 전후 차이를 워커의 변경으로 보므로, 이 사이에 리드가 고친 파일은 워커 변경으로 오인돼 되돌려질 수 있다.
$ErrorActionPreference = 'Stop'
$repoRoot = if ($env:CLAUDE_PROJECT_DIR) { $env:CLAUDE_PROJECT_DIR } else { Split-Path -Parent (Split-Path -Parent $PSScriptRoot) }
. (Join-Path $repoRoot 'scripts/lib/verify.ps1')

$raw = [Console]::In.ReadToEnd()
if (-not $raw.Trim()) { exit 0 }
$filePath = ($raw | ConvertFrom-Json).tool_input.file_path
if (-not $filePath -or -not (Test-WorkerRunning $repoRoot)) { exit 0 }

$root = [IO.Path]::GetFullPath($repoRoot).TrimEnd('\', '/')
$full = [IO.Path]::GetFullPath($filePath)
if (-not $full.StartsWith("$root\", [StringComparison]::OrdinalIgnoreCase)) { exit 0 }
$rel = $full.Substring($root.Length + 1) -replace '\\', '/'
if ($rel.StartsWith('.work/', [StringComparison]::OrdinalIgnoreCase)) { exit 0 }

@{
    hookSpecificOutput = @{
        hookEventName            = 'PreToolUse'
        permissionDecision       = 'deny'
        permissionDecisionReason = "워커 실행 중에는 저장소 파일($rel)을 고치지 않는다. 워커 변경으로 오인돼 되돌려질 수 있다. 워커가 끝난 뒤 다시 하라(.work/ 는 지금 고쳐도 된다)."
    }
} | ConvertTo-Json -Compress -EscapeHandling EscapeNonAscii
exit 0
