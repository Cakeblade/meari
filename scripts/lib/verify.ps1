# 워커 스크립트와 리드의 턴 종료 훅이 함께 쓰는 빌드 검증.
# 검증을 통과한 변경 상태는 지문으로 기록해 두고, 같은 상태는 다시 검증하지 않는다.

[Console]::OutputEncoding = [Text.Encoding]::UTF8
$script:BuildPaths = @('crates', 'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml')

function Get-StateDir([string] $repoRoot) {
    $dir = Join-Path $repoRoot '.work/state'
    New-Item -ItemType Directory -Force $dir | Out-Null
    return $dir
}

# HEAD 대비 빌드 관련 변경(추적 파일 diff + 새 파일 내용)의 지문. 변경이 없으면 $null.
function Get-BuildFingerprint([string] $repoRoot) {
    $status = git -C $repoRoot -c core.quotepath=false status --porcelain -uall -- $script:BuildPaths 2>$null
    if (-not $status) { return $null }
    $diff = git -C $repoRoot diff HEAD -- $script:BuildPaths 2>$null | Out-String
    $untracked = git -C $repoRoot -c core.quotepath=false ls-files --others --exclude-standard -- $script:BuildPaths 2>$null
    $parts = @($diff) + @($untracked | ForEach-Object { "$_ " + (Get-FileHash -LiteralPath (Join-Path $repoRoot $_) -Algorithm SHA256).Hash })
    $bytes = [Text.Encoding]::UTF8.GetBytes(($parts -join "`n"))
    return [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes))
}

function Test-PassedFingerprint([string] $repoRoot, [string] $fingerprint) {
    $file = Join-Path (Get-StateDir $repoRoot) 'last-pass.txt'
    return (Test-Path $file) -and ((Get-Content -Raw $file).Trim() -eq $fingerprint)
}

function Save-PassedFingerprint([string] $repoRoot, [string] $fingerprint) {
    Set-Content (Join-Path (Get-StateDir $repoRoot) 'last-pass.txt') $fingerprint
}

# fmt → clippy → test 순서로 돌리고 첫 실패에서 멈춘다. 전체 출력은 $logFile에 남긴다.
function Invoke-BuildChecks([string] $repoRoot, [string] $logFile) {
    $checks = @(
        @{ Name = 'fmt'; Args = @('fmt', '--all', '--', '--check') },
        @{ Name = 'clippy'; Args = @('clippy', '--workspace', '--all-targets', '--', '-D', 'warnings') },
        @{ Name = 'test'; Args = @('test', '--workspace') }
    )
    Set-Content $logFile "검증 시작: $(Get-Date -Format s)"
    $results = @()
    Push-Location $repoRoot
    try {
        foreach ($check in $checks) {
            $output = & cargo @($check.Args) 2>&1 | ForEach-Object { "$_" } | Out-String
            $exitCode = $LASTEXITCODE
            Add-Content $logFile "===== cargo $($check.Args -join ' ') (exit $exitCode)`n$output"
            $results += [pscustomobject]@{ Name = $check.Name; Passed = ($exitCode -eq 0); Tail = (Get-OutputTail $output 30) }
            if ($exitCode -ne 0) { break }
        }
    } finally {
        Pop-Location
    }
    return $results
}

function Get-OutputTail([string] $text, [int] $lineCount) {
    $lines = $text -split "`r?`n" | Where-Object { $_.Trim() }
    return ($lines | Select-Object -Last $lineCount) -join "`n"
}

function Format-CheckSummary($results) {
    return ($results | ForEach-Object { "$($_.Name) $(if ($_.Passed) { '통과' } else { '실패' })" }) -join ' · '
}

# 워커 실행 중에는 작업 트리가 바뀌는 중이므로 턴 종료 검사를 건너뛴다.
function Set-WorkerLock([string] $repoRoot) {
    Set-Content (Join-Path (Get-StateDir $repoRoot) 'worker.lock') $PID
}

function Clear-WorkerLock([string] $repoRoot) {
    Remove-Item (Join-Path (Get-StateDir $repoRoot) 'worker.lock') -ErrorAction SilentlyContinue
}

function Test-WorkerRunning([string] $repoRoot) {
    $lock = Join-Path (Get-StateDir $repoRoot) 'worker.lock'
    if (-not (Test-Path $lock)) { return $false }
    $ownerPid = [int](Get-Content -Raw $lock).Trim()
    return [bool](Get-Process -Id $ownerPid -ErrorAction SilentlyContinue)
}
