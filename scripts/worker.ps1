<#
.SYNOPSIS
    작업 명세 파일 하나를 Codex CLI(GPT 워커)로 실행하고, 워커의 최종 보고만 출력한다.

.DESCRIPTION
    결과는 명세 파일 옆에 남는다.
      <명세>.result.md  워커의 최종 보고 (리드가 읽는 것)
      <명세>.log        전체 실행 기록 (실패 분석용)
    Codex 경로는 $env:CODEX_EXE → PATH의 codex → Codex 데스크톱 앱 내장 CLI 순으로 찾는다.

.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/worker.ps1 -Task .work/tasks/M1-a-01.md

.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/worker.ps1 -Task .work/tasks/M1-b-01.md -Effort high
#>
param(
    [Parameter(Mandatory)] [string] $Task,
    [string] $Model = 'gpt-6.1-sol',
    [string] $Effort
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$repoRoot = Split-Path -Parent $PSScriptRoot

function Resolve-CodexPath {
    if ($env:CODEX_EXE) { return $env:CODEX_EXE }
    $onPath = Get-Command codex -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($onPath) { return $onPath.Source }
    $app = Get-AppxPackage -Name OpenAI.Codex -ErrorAction SilentlyContinue
    if ($app) { return Join-Path $app.InstallLocation 'app\resources\codex.exe' }
    throw 'Codex CLI를 찾지 못했습니다. $env:CODEX_EXE에 codex.exe 경로를 지정하세요.'
}

# workspace-write 샌드박스는 저장소 밖에 쓸 수 없으므로, cargo가 쓰는 CARGO_HOME과 target-dir을 열어준다.
function Get-CargoWritableDirs {
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $metadata = cargo metadata --format-version 1 --no-deps --manifest-path (Join-Path $repoRoot 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata 실패: target-dir을 확인할 수 없습니다.' }
    $targetDir = ($metadata | ConvertFrom-Json).target_directory
    New-Item -ItemType Directory -Force $targetDir | Out-Null
    return @($cargoHome, $targetDir)
}

function Get-CodexArgs([string] $resultFile) {
    $codexArgs = @('exec', '-m', $Model, '-s', 'workspace-write', '-C', $repoRoot, '-o', $resultFile, '--color', 'never')
    foreach ($dir in Get-CargoWritableDirs) { $codexArgs += @('--add-dir', $dir) }
    if ($Effort) { $codexArgs += @('-c', "model_reasoning_effort=$Effort") }
    return $codexArgs + '-'
}

$taskFile = (Resolve-Path $Task).Path
$stem = Join-Path (Split-Path $taskFile) ([IO.Path]::GetFileNameWithoutExtension($taskFile))
$resultFile = "$stem.result.md"
$logFile = "$stem.log"

$codex = Resolve-CodexPath
$codexArgs = Get-CodexArgs $resultFile
Remove-Item $resultFile -ErrorAction SilentlyContinue

Get-Content -Raw $taskFile | & $codex @codexArgs *> $logFile
$exitCode = $LASTEXITCODE

if ($exitCode -ne 0 -or -not (Test-Path $resultFile)) {
    Write-Output "[worker] 실패 (exit $exitCode). 로그: $logFile"
    Get-Content $logFile -Tail 40
    exit 1
}
Write-Output "[worker] 완료. 결과: $resultFile / 로그: $logFile"
Get-Content -Raw $resultFile
