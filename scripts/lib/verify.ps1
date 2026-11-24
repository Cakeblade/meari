# 워커 스크립트와 리드의 턴 종료 훅이 함께 쓰는 빌드 검증.
# 검증을 통과한 변경 상태는 지문으로 기록해 두고, 같은 상태는 다시 검증하지 않는다.

[Console]::OutputEncoding = [Text.Encoding]::UTF8
$script:BuildPaths = @('crates', 'Cargo.toml', 'Cargo.lock', 'clippy.toml', 'rust-toolchain.toml')

# Claude Code 훅 입력 JSON을 콘솔 코드페이지(CP949)가 아닌 UTF-8로 읽는다.
function Read-StdinUtf8 {
    $reader = [IO.StreamReader]::new([Console]::OpenStandardInput(), [Text.Encoding]::UTF8)
    try {
        return $reader.ReadToEnd()
    } finally {
        $reader.Dispose()
    }
}

function Get-StateDir([string] $repoRoot) {
    $dir = Join-Path $repoRoot '.work/state'
    New-Item -ItemType Directory -Force $dir | Out-Null
    return $dir
}

# rust-toolchain.toml이 고른 현재 툴체인 버전 (예: "rustc 1.100.0 (0ef1bc386 2026-11-09)").
function Get-ToolchainVersion([string] $repoRoot) {
    Push-Location $repoRoot
    try {
        return (rustc -V 2>$null | Out-String).Trim()
    } finally {
        Pop-Location
    }
}

function Get-RecordedToolchain([string] $repoRoot) {
    $file = Join-Path (Get-StateDir $repoRoot) 'toolchain.txt'
    if (-not (Test-Path $file)) { return $null }
    return (Get-Content -Raw $file).Trim()
}

# 워커 시작 전 검사. 리드 쪽 문제(포맷이 안 된 계약 테스트, 툴체인 업데이트로 생긴 새 경고)가 워커 탓으로 보이지 않게 한다.
# fmt는 빠르므로 매번, clippy는 마지막 통과 뒤 툴체인이 바뀌었을 때만 돌린다. 문제없으면 $null, 실패하면 실패한 검사 결과.
function Test-WorkerPreflight([string] $repoRoot, [string] $logFile) {
    $toolchainChanged = (Get-RecordedToolchain $repoRoot) -ne (Get-ToolchainVersion $repoRoot)
    $only = if ($toolchainChanged) { @('fmt', 'clippy') } else { @('fmt') }
    $results = @(Invoke-BuildChecks $repoRoot $logFile $only)
    $failed = $results | Where-Object { -not $_.Passed } | Select-Object -First 1
    if (-not $failed -and $toolchainChanged) { Save-ToolchainVersion $repoRoot }
    return $failed
}

function Save-ToolchainVersion([string] $repoRoot) {
    Set-Content (Join-Path (Get-StateDir $repoRoot) 'toolchain.txt') (Get-ToolchainVersion $repoRoot)
}

# HEAD 대비 빌드 관련 변경(추적 파일 diff + 새 파일 내용)과 툴체인 버전의 지문. 빌드 변경이 없으면 $null.
function Get-BuildFingerprint([string] $repoRoot) {
    $status = git -C $repoRoot -c core.quotepath=false status --porcelain -uall -- $script:BuildPaths 2>$null
    if (-not $status) { return $null }
    $diff = git -C $repoRoot diff HEAD -- $script:BuildPaths 2>$null | Out-String
    $untracked = git -C $repoRoot -c core.quotepath=false ls-files --others --exclude-standard -- $script:BuildPaths 2>$null
    $parts = @(Get-ToolchainVersion $repoRoot) + @($diff) + @($untracked | ForEach-Object { "$_ " + (Get-FileHash -LiteralPath (Join-Path $repoRoot $_) -Algorithm SHA256).Hash })
    $bytes = [Text.Encoding]::UTF8.GetBytes(($parts -join "`n"))
    return [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes))
}

function Test-PassedFingerprint([string] $repoRoot, [string] $fingerprint) {
    $file = Join-Path (Get-StateDir $repoRoot) 'last-pass.txt'
    return (Test-Path $file) -and ((Get-Content -Raw $file).Trim() -eq $fingerprint)
}

# 전체 검증을 통과했다는 것은 현재 툴체인의 fmt·clippy도 통과했다는 뜻이므로 툴체인 버전도 함께 기록한다.
function Save-PassedFingerprint([string] $repoRoot, [string] $fingerprint) {
    Set-Content (Join-Path (Get-StateDir $repoRoot) 'last-pass.txt') $fingerprint
    Save-ToolchainVersion $repoRoot
}

# fmt → clippy → test 순서로 돌리고 첫 실패에서 멈춘다($only로 일부만 고를 수 있다). 전체 출력은 $logFile에 남긴다.
function Invoke-BuildChecks([string] $repoRoot, [string] $logFile, [string[]] $only = @('fmt', 'clippy', 'test')) {
    $checks = @(
        @{ Name = 'fmt'; Args = @('fmt', '--all', '--', '--check') },
        @{ Name = 'clippy'; Args = @('clippy', '--workspace', '--all-targets', '--', '-D', 'warnings') },
        @{ Name = 'test'; Args = @('test', '--workspace') }
    ) | Where-Object { $_.Name -in $only }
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

# Codex 샌드박스 계정(CodexSandboxUsers)이 읽을 수 없는 파일 목록. 권한 상속이 꺼진 채 밖에서 복사해 온 파일에서 생긴다.
# 저장소 루트에 샌드박스 권한 항목이 없으면(다른 샌드박스 방식) 검사하지 않는다.
function Get-SandboxUnreadableFiles([string] $repoRoot) {
    if (-not (Test-SandboxAccess $repoRoot)) { return @() }
    $files = git -C $repoRoot -c core.quotepath=false ls-files --cached --others --exclude-standard 2>$null
    return @($files | Where-Object { -not (Test-SandboxAccess (Join-Path $repoRoot $_)) })
}

function Test-SandboxAccess([string] $path) {
    if (-not (Test-Path -LiteralPath $path)) { return $true }
    $rules = (Get-Acl -LiteralPath $path).Access
    return [bool]($rules | Where-Object { $_.IdentityReference -match 'CodexSandboxUsers' })
}

# 워커 스크립트가 막 시작돼 아직 잠금을 걸기 전일 수 있으므로, 실행 중인 worker.ps1 프로세스도 확인한다.
function Test-WorkerProcess {
    $workers = Get-CimInstance Win32_Process -Filter "Name = 'pwsh.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ProcessId -ne $PID -and $_.CommandLine -match 'scripts[\\/]worker\.ps1' }
    return [bool]$workers
}

function Test-WorkerRunning([string] $repoRoot) {
    $lock = Join-Path (Get-StateDir $repoRoot) 'worker.lock'
    if (-not (Test-Path $lock)) { return $false }
    $ownerPid = [int](Get-Content -Raw $lock).Trim()
    return [bool](Get-Process -Id $ownerPid -ErrorAction SilentlyContinue)
}
