<#
.SYNOPSIS
    작업 명세 하나를 Codex CLI(GPT 워커)로 실행하고, 범위 검사와 빌드 검증까지 마친 결과를 출력한다.

.DESCRIPTION
    1. 명세 맨 위 front matter에서 수정 허용 범위(allow/deny)와 시간 상한(timeout_min)을 읽는다.
    2. 실행 전 작업 트리 상태를 스냅샷으로 남긴다.
    3. Codex를 실행한다. 시간 상한을 넘기면 프로세스 트리째 끝낸다.
    4. 워커가 바꾼 파일 중 허용 범위 밖이거나 보호 경로인 것은 실행 전 상태로 되돌린다.
       워커가 만든 내용은 <명세>.rejected/ 에 남긴다.
    5. fmt·clippy·test를 직접 돌린다.

    결과 파일은 명세 옆에 남는다.
      <명세>.result.md   워커의 최종 보고
      <명세>.log         Codex 표준 출력 (<명세>.log.err 는 표준 에러)
      <명세>.verify.log  빌드 검증 전체 출력
    종료 코드: 모두 정상이면 0. 워커 실패·시간 초과·범위 위반·검증 실패 중 하나라도 있으면 1.
    Codex 경로는 $env:CODEX_EXE → PATH의 codex → Codex 데스크톱 앱 내장 CLI 순으로 찾는다.

.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/worker.ps1 -Task .work/tasks/M1-a-01.md

.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/worker.ps1 -Task .work/tasks/M1-b-01.md -Effort high
#>
param(
    [Parameter(Mandatory)] [string] $Task,
    [string] $Model = 'gpt-6.2-sol',
    [string] $Effort,
    [double] $TimeoutMin = 30
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'lib/verify.ps1')

# 명세와 상관없이 워커가 바꿀 수 없는 경로. 바꿔야 하면 리드가 사용자 승인을 받고 직접 고친다.
# 빌드·린트 설정은 위치와 상관없이 보호한다. 크레이트 폴더의 clippy.toml은 루트 것보다 먼저 읽히고,
# .cargo/config.toml의 rustflags는 린트 수준을 바꿀 수 있기 때문이다.
$ProtectedGlobs = @(
    'docs/**', 'AGENTS.md', 'CLAUDE.md', '.claude/**', 'scripts/**', '.gitignore',
    '**/Cargo.toml', 'Cargo.lock', '**/clippy.toml', '**/.clippy.toml', '**/rustfmt.toml', '**/.rustfmt.toml',
    '**/rust-toolchain.toml', '**/rust-toolchain', '**/.cargo/**'
)
# git이 무시하는 경로 중 변경을 감시할 것: cargo 설정 폴더(.cargo/는 .gitignore 대상이다).
# 저장소 루트와 crates/ 아래만 본다(.work/ 아래 스냅샷 사본이 섞이지 않게).
$WatchedIgnoredPathspecs = @(':(glob).cargo/**', ':(glob)crates/**/.cargo/**')
# 워커에게 열려 있는 CARGO_HOME 안에서 빌드 플래그를 바꿀 수 있는 파일.
$CargoHomeConfigNames = @('config.toml', 'config')

function Invoke-WorkerTask {
    # 턴 종료 검사가 워커 실행 중임을 바로 알 수 있게 잠금을 가장 먼저 건다.
    Set-WorkerLock $repoRoot
    try {
        $taskFile = (Resolve-Path $Task).Path
        $stem = Join-Path (Split-Path $taskFile) ([IO.Path]::GetFileNameWithoutExtension($taskFile))
        $spec = Read-TaskSpec $taskFile
        $timeout = if ($spec.TimeoutMin) { $spec.TimeoutMin } else { $TimeoutMin }
        $codex = Resolve-CodexPath
        $codexArgs = Get-CodexArgs "$stem.result.md"
        Remove-Item "$stem.result.md" -ErrorAction SilentlyContinue
        Remove-Item -Recurse -Force "$stem.rejected" -ErrorAction SilentlyContinue

        $preflightFailure = Test-WorkerPreflight $repoRoot "$stem.preflight.log"
        if (-not $preflightFailure) {
            $unreadable = Get-SandboxUnreadableFiles $repoRoot
            $before = Save-Snapshot "$stem.snapshot"
            $cargoHomeBefore = Save-CargoHomeConfig "$stem.snapshot"
            $run = Invoke-Codex $codex $codexArgs $taskFile "$stem.log" $timeout
            $changes = @(Get-WorkerChanges $before)
            $rejected = @($changes | Where-Object { -not (Test-InScope $_.Path $spec) })
            $accepted = @($changes | Where-Object { Test-InScope $_.Path $spec })
            foreach ($change in $rejected) { Undo-Change $change $before "$stem.snapshot" "$stem.rejected" }
            $rejected += @(Undo-CargoHomeConfig $cargoHomeBefore "$stem.snapshot" "$stem.rejected")
            $expectations = @(Get-NewLintExpectations $accepted $before "$stem.snapshot")
            $checks = @(Invoke-BuildChecks $repoRoot "$stem.verify.log")
            Save-FingerprintIfPassed $checks
        }
    } finally {
        Clear-WorkerLock $repoRoot
    }

    if ($preflightFailure) {
        Write-Output "[worker] $(Split-Path -Leaf $stem) — 시작 전 검사 실패, Codex를 실행하지 않음"
        Write-Output "[시작 전 검사] 작업 트리가 cargo $($preflightFailure.Name)를 통과하지 못한다(툴체인 $(Get-ToolchainVersion $repoRoot), 마지막 확인 $(Get-RecordedToolchain $repoRoot)). 리드가 먼저 고친 뒤 다시 실행하라. (전체 출력: $stem.preflight.log)"
        Write-Output $preflightFailure.Tail
        exit 1
    }

    Write-Report (Split-Path -Leaf $stem) $stem $run $accepted $rejected $checks $unreadable $expectations
    $checksFailed = [bool]($checks | Where-Object { -not $_.Passed })
    $ok = (-not $run.TimedOut) -and ($run.ExitCode -eq 0) -and ($rejected.Count -eq 0) -and (-not $checksFailed)
    exit $(if ($ok) { 0 } else { 1 })
}

# 명세 맨 위 front matter를 읽는다. 형식:
#   ---
#   allow:
#     - crates/meari-core/src/policy/**
#   deny:
#     - crates/meari-core/tests/contract_*.rs
#   timeout_min: 30
#   ---
# allow는 반드시 있어야 한다(수정할 파일이 없으면 `allow: []`). deny가 allow보다 우선한다.
function Read-TaskSpec([string] $taskFile) {
    $lines = @(Get-Content -Encoding UTF8 $taskFile)
    if ($lines.Count -lt 2 -or $lines[0].Trim() -ne '---') { throw "명세 맨 위에 front matter(---)가 없습니다: $taskFile" }
    $spec = @{ allow = @(); deny = @(); timeout_min = $null }
    $hasAllow = $false
    $closed = $false
    $key = $null
    for ($i = 1; $i -lt $lines.Count; $i++) {
        $line = $lines[$i]
        if ($line.Trim() -eq '---') { $closed = $true; break }
        if ($line -match '^\s*-\s*(.+?)\s*$') {
            if ($key -in 'allow', 'deny') { $spec[$key] += $Matches[1].Trim('"', "'") }
            continue
        }
        if ($line -notmatch '^(\w+)\s*:\s*(.*?)\s*$') { continue }
        $key = $Matches[1]
        $value = $Matches[2].Trim('"', "'")
        if ($key -eq 'allow') { $hasAllow = $true }
        if ($key -eq 'timeout_min' -and $value) { $spec.timeout_min = [double]$value }
        elseif ($key -in 'allow', 'deny' -and $value -and $value -ne '[]') { $spec[$key] += $value }
    }
    if (-not $closed) { throw "front matter가 ---로 닫히지 않았습니다: $taskFile" }
    if (-not $hasAllow) { throw "front matter에 allow가 없습니다: $taskFile" }
    return [pscustomobject]@{ Allow = $spec.allow; Deny = $spec.deny; TimeoutMin = $spec.timeout_min }
}

function Resolve-CodexPath {
    if ($env:CODEX_EXE) { return $env:CODEX_EXE }
    $onPath = Get-Command codex -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($onPath) { return $onPath.Source }
    $app = Get-AppxPackage -Name OpenAI.Codex -ErrorAction SilentlyContinue
    if ($app) { return Join-Path $app.InstallLocation 'app\resources\codex.exe' }
    throw 'Codex CLI를 찾지 못했습니다. $env:CODEX_EXE에 codex.exe 경로를 지정하세요.'
}

function Get-CodexArgs([string] $resultFile) {
    $codexArgs = @('exec', '-m', $Model, '-s', 'workspace-write', '-C', $repoRoot, '-o', $resultFile, '--color', 'never')
    foreach ($dir in Get-CargoWritableDirs) { $codexArgs += @('--add-dir', $dir) }
    if ($Effort) { $codexArgs += @('-c', "model_reasoning_effort=$Effort") }
    return $codexArgs + '-'
}

# workspace-write 샌드박스는 저장소 밖에 쓸 수 없으므로, cargo가 쓰는 CARGO_HOME과 target-dir을 열어준다.
function Get-CargoWritableDirs {
    $cargoHome = Get-CargoHome
    $metadata = cargo metadata --format-version 1 --no-deps --manifest-path (Join-Path $repoRoot 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata 실패: target-dir을 확인할 수 없습니다.' }
    $targetDir = ($metadata | ConvertFrom-Json).target_directory
    New-Item -ItemType Directory -Force $targetDir | Out-Null
    return @($cargoHome, $targetDir)
}

# 실행 전 상태: 이미 변경돼 있던 파일(수정·삭제·새 파일)의 해시와 사본.
# 워커가 바꾼 파일을 가려내고, 범위 밖 변경을 정확히 실행 전으로 되돌리는 기준이다.
function Save-Snapshot([string] $snapshotDir) {
    Remove-Item -Recurse -Force $snapshotDir -ErrorAction SilentlyContinue
    $state = @{}
    foreach ($rel in Get-DirtyFiles) {
        $state[$rel] = Get-FileState $rel
        if ($state[$rel] -ne 'DELETED') { Copy-File (Join-Path $repoRoot $rel) (Join-Path $snapshotDir $rel) }
    }
    return $state
}

function Get-CargoHome {
    if ($env:CARGO_HOME) { return $env:CARGO_HOME }
    return Join-Path $env:USERPROFILE '.cargo'
}

# CARGO_HOME은 빌드를 위해 워커에게 열려 있다. 그 안의 cargo 설정은 모든 빌드의 플래그(린트 포함)를
# 바꿀 수 있으므로 실행 전 상태를 남기고, 바뀌었으면 되돌린다.
function Save-CargoHomeConfig([string] $snapshotDir) {
    $state = @{}
    foreach ($name in $CargoHomeConfigNames) {
        $full = Join-Path (Get-CargoHome) $name
        if (Test-Path -LiteralPath $full -PathType Leaf) {
            $state[$name] = (Get-FileHash -LiteralPath $full -Algorithm SHA256).Hash
            Copy-File $full (Join-Path $snapshotDir "CARGO_HOME/$name")
        } else {
            $state[$name] = 'DELETED'
        }
    }
    return $state
}

function Undo-CargoHomeConfig([hashtable] $before, [string] $snapshotDir, [string] $rejectedDir) {
    foreach ($name in $CargoHomeConfigNames) {
        $full = Join-Path (Get-CargoHome) $name
        $now = if (Test-Path -LiteralPath $full -PathType Leaf) { (Get-FileHash -LiteralPath $full -Algorithm SHA256).Hash } else { 'DELETED' }
        if ($now -eq $before[$name]) { continue }
        if ($now -ne 'DELETED') { Copy-File $full (Join-Path $rejectedDir "CARGO_HOME/$name") }
        if ($before[$name] -eq 'DELETED') { Remove-Item -LiteralPath $full -Force }
        else { Copy-File (Join-Path $snapshotDir "CARGO_HOME/$name") $full }
        [pscustomobject]@{ Path = "CARGO_HOME/$name"; Kind = $(if ($now -eq 'DELETED') { 'D' } elseif ($before[$name] -eq 'DELETED') { 'A' } else { 'M' }) }
    }
}

# 워커가 받아들여진 Rust 파일에 새로 단 #[expect(...)]·#![expect(...)] 줄. 린트 예외는 리드가 이유를 검토한다.
function Get-NewLintExpectations($accepted, [hashtable] $before, [string] $snapshotDir) {
    $pattern = '#!?\[expect\('
    foreach ($change in $accepted | Where-Object { $_.Kind -ne 'D' -and $_.Path -like '*.rs' }) {
        $previous = @(Get-PreviousLines $change $before $snapshotDir | Where-Object { $_ -match $pattern } | ForEach-Object { $_.Trim() })
        Get-Content -Encoding UTF8 (Join-Path $repoRoot $change.Path) |
            Where-Object { $_ -match $pattern -and $previous -notcontains $_.Trim() } |
            ForEach-Object { "$($change.Path): $($_.Trim())" }
    }
}

function Get-PreviousLines($change, [hashtable] $before, [string] $snapshotDir) {
    if ($before.ContainsKey($change.Path)) {
        if ($before[$change.Path] -eq 'DELETED') { return @() }
        return @(Get-Content -Encoding UTF8 (Join-Path $snapshotDir $change.Path))
    }
    # 실행 전에 깨끗했던 추적 파일은 HEAD가 실행 전 내용이다.
    if ($change.Kind -eq 'M') { return @(git -C $repoRoot -c core.quotepath=false show "HEAD:$($change.Path)") }
    return @()
}

function Remove-SecretEnvironment {
    # 워커는 실제 S3를 쓰지 않는다. 자격 증명이 워커 보고나 로그에 찍히지 않도록 Codex에 넘기지 않는다.
    # 이 스크립트 프로세스의 환경에서만 지우므로 사용자·리드 셸의 값은 그대로다.
    Get-ChildItem env: | Where-Object { $_.Name -match '^(MEARI_S3_|AWS_)' } |
        ForEach-Object { Remove-Item "env:$($_.Name)" }
}

function Invoke-Codex([string] $codex, [string[]] $codexArgs, [string] $taskFile, [string] $logFile, [double] $timeoutMin) {
    Remove-SecretEnvironment
    $argLine = ($codexArgs | ForEach-Object { '"' + ($_ -replace '"', '\"') + '"' }) -join ' '
    $proc = Start-Process -FilePath $codex -ArgumentList $argLine -WorkingDirectory $repoRoot -NoNewWindow -PassThru `
        -RedirectStandardInput $taskFile -RedirectStandardOutput $logFile -RedirectStandardError "$logFile.err"
    $null = $proc.Handle
    if ($proc.WaitForExit([int]($timeoutMin * 60000))) {
        $proc.WaitForExit()
        return [pscustomobject]@{ TimedOut = $false; ExitCode = $proc.ExitCode }
    }
    taskkill /PID $proc.Id /T /F 2>&1 | Out-Null
    $proc.WaitForExit(10000) | Out-Null
    return [pscustomobject]@{ TimedOut = $true; ExitCode = $null }
}

function Get-WorkerChanges([hashtable] $before) {
    $after = @{}
    foreach ($rel in Get-DirtyFiles) { $after[$rel] = Get-FileState $rel }
    $paths = @($after.Keys | Where-Object { $before[$_] -ne $after[$_] })
    $paths += @($before.Keys | Where-Object { -not $after.ContainsKey($_) })
    return $paths | Sort-Object -Unique | ForEach-Object { [pscustomobject]@{ Path = $_; Kind = Get-ChangeKind $_ } }
}

function Test-InScope([string] $rel, $spec) {
    if (Test-GlobMatch $rel $ProtectedGlobs) { return $false }
    if (Test-GlobMatch $rel $spec.Deny) { return $false }
    return Test-GlobMatch $rel $spec.Allow
}

# 원래 변경돼 있던 파일은 스냅샷에서, 깨끗했던 추적 파일은 git 인덱스에서 되살리고, 워커가 새로 만든 파일은 지운다.
function Undo-Change($change, [hashtable] $before, [string] $snapshotDir, [string] $rejectedDir) {
    $full = Join-Path $repoRoot $change.Path
    if ($change.Kind -ne 'D') { Copy-File $full (Join-Path $rejectedDir $change.Path) }
    if ($before.ContainsKey($change.Path)) {
        if ($before[$change.Path] -eq 'DELETED') { Remove-Item -LiteralPath $full -Force -ErrorAction SilentlyContinue }
        else { Copy-File (Join-Path $snapshotDir $change.Path) $full }
        return
    }
    if ($change.Kind -eq 'A') { Remove-Item -LiteralPath $full -Force; return }
    git -C $repoRoot checkout -- $change.Path
}

function Save-FingerprintIfPassed($checks) {
    if ($checks | Where-Object { -not $_.Passed }) { return }
    $fingerprint = Get-BuildFingerprint $repoRoot
    if ($fingerprint) { Save-PassedFingerprint $repoRoot $fingerprint }
}

function Write-Report([string] $taskName, [string] $stem, $run, $accepted, $rejected, $checks, $unreadable, $expectations) {
    $codexState = if ($run.TimedOut) { '시간 초과로 중단' } elseif ($run.ExitCode -eq 0) { '완료' } else { "실패 (exit $($run.ExitCode))" }
    Write-Output "[worker] $taskName — Codex: $codexState"
    if ($unreadable.Count) {
        Write-Output "[권한] 워커가 읽을 수 없던 파일 $($unreadable.Count)개(권한 상속 꺼짐). 워커 결과가 이 파일을 반영하지 못했을 수 있다. 'icacls <파일> /reset'으로 고친다."
        $unreadable | Select-Object -First 10 | ForEach-Object { Write-Output "  $_" }
    }
    Write-Output "[범위] 받아들인 변경 $($accepted.Count)개"
    $accepted | ForEach-Object { Write-Output "  $($_.Kind) $($_.Path)" }
    if ($rejected.Count) {
        Write-Output "[범위] 허용 범위 밖이라 되돌린 변경 $($rejected.Count)개 (워커가 만든 내용: $stem.rejected)"
        $rejected | ForEach-Object { Write-Output "  $($_.Kind) $($_.Path)" }
    }
    if ($expectations.Count) {
        Write-Output "[린트 예외] 워커가 새로 단 #[expect] $($expectations.Count)개 — 리드가 이유를 검토한다"
        $expectations | ForEach-Object { Write-Output "  $_" }
    }
    Write-Output "[검증] $(Format-CheckSummary $checks) (전체 출력: $stem.verify.log)"
    $failed = $checks | Where-Object { -not $_.Passed } | Select-Object -First 1
    if ($failed) { Write-Output $failed.Tail }
    if (Test-Path "$stem.result.md") {
        Write-Output "----- 워커 보고 ($stem.result.md) -----"
        Get-Content -Raw -Encoding UTF8 "$stem.result.md"
        return
    }
    Write-Output "----- 워커 보고 없음. 로그 끝부분 ($stem.log / $stem.log.err) -----"
    Get-Content "$stem.log.err" -Tail 20 -ErrorAction SilentlyContinue
    Get-Content "$stem.log" -Tail 20 -ErrorAction SilentlyContinue
}

function Get-DirtyFiles {
    $files = @(git -C $repoRoot -c core.quotepath=false ls-files --modified --deleted --others --exclude-standard)
    # git이 무시하는 파일은 위 목록에 없으므로, 감시할 무시 경로(.cargo 설정)를 따로 더한다.
    $files += @(git -C $repoRoot -c core.quotepath=false ls-files --others --ignored --exclude-standard -- @WatchedIgnoredPathspecs)
    return $files | Where-Object { $_ } | Sort-Object -Unique
}

function Get-FileState([string] $rel) {
    $full = Join-Path $repoRoot $rel
    if (Test-Path -LiteralPath $full -PathType Leaf) { return (Get-FileHash -LiteralPath $full -Algorithm SHA256).Hash }
    return 'DELETED'
}

function Get-ChangeKind([string] $rel) {
    if (-not (Test-Path -LiteralPath (Join-Path $repoRoot $rel))) { return 'D' }
    git -C $repoRoot ls-files --error-unmatch -- $rel 2>$null | Out-Null
    if ($LASTEXITCODE -eq 0) { return 'M' }
    return 'A'
}

function Copy-File([string] $source, [string] $destination) {
    New-Item -ItemType Directory -Force (Split-Path $destination) | Out-Null
    Copy-Item -LiteralPath $source -Destination $destination -Force
}

function Test-GlobMatch([string] $path, [string[]] $globs) {
    foreach ($glob in $globs) {
        if ($path -match (ConvertTo-GlobRegex $glob)) { return $true }
    }
    return $false
}

# `**/` 는 0개 이상의 디렉터리, `**` 는 아무 문자열, `*` 와 `?` 는 `/`를 넘지 않는다.
function ConvertTo-GlobRegex([string] $glob) {
    $regex = [Text.StringBuilder]::new('^')
    $i = 0
    while ($i -lt $glob.Length) {
        $rest = $glob.Substring($i)
        if ($rest.StartsWith('**/')) { [void]$regex.Append('(.*/)?'); $i += 3; continue }
        if ($rest.StartsWith('**')) { [void]$regex.Append('.*'); $i += 2; continue }
        $char = [string]$glob[$i]
        if ($char -eq '*') { [void]$regex.Append('[^/]*') }
        elseif ($char -eq '?') { [void]$regex.Append('[^/]') }
        else { [void]$regex.Append([regex]::Escape($char)) }
        $i++
    }
    return $regex.Append('$').ToString()
}

Invoke-WorkerTask
