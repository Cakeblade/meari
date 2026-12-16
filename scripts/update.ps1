# Windows용 Meari 원클릭 설치·업데이트 스크립트.
# GitHub Release에서 Windows 아카이브와 SHA256SUMS.txt를 내려받아 무결성을 검증한 뒤,
# 실행 중인 데몬·트레이를 안전하게 멈추고 바이너리를 교체한다.
#
# 사용:
#   pwsh -NoProfile -File scripts/update.ps1
#   pwsh -NoProfile -File scripts/update.ps1 -Version v0.1.0
#   pwsh -NoProfile -File scripts/update.ps1 -InstallDir "$env:USERPROFILE\.cargo\bin" -NoRestart
#
# 비공개(Private) 저장소인 경우 `gh auth login` 상태이거나 `GH_TOKEN` / `GITHUB_TOKEN` 환경 변수가 필요하다.
[CmdletBinding()]
param(
    [string] $Version = 'latest',
    [string] $InstallDir = (Join-Path $env:USERPROFILE '.cargo\bin'),
    [string] $StateDir = $(if ($env:MEARI_STATE_DIR) { $env:MEARI_STATE_DIR } else { Join-Path $env:LOCALAPPDATA 'meari' }),
    [string] $Repo = 'Cakeblade/meari',
    [switch] $NoRestart
)

$ErrorActionPreference = 'Stop'

function Get-GitHubToken {
    if ($env:GH_TOKEN) { return $env:GH_TOKEN }
    if ($env:GITHUB_TOKEN) { return $env:GITHUB_TOKEN }
    return $null
}

function Test-GhAuthenticated {
    $gh = Get-Command gh -ErrorAction SilentlyContinue
    if (-not $gh) { return $false }
    & $gh.Source auth status *> $null
    return ($LASTEXITCODE -eq 0)
}

function Download-ReleaseFiles {
    param(
        [string] $TargetDir,
        [string] $RepoName,
        [string] $TagVersion
    )

    if (Test-GhAuthenticated) {
        Write-Host "[meari-update] gh CLI로 릴리즈($TagVersion) 다운로드 중..."
        $ghArgs = @('release', 'download')
        if ($TagVersion -ne 'latest') {
            $ghArgs += $TagVersion
        }
        $ghArgs += @('--repo', $RepoName, '--dir', $TargetDir, '--pattern', 'meari-*-windows-x86_64.zip', '--pattern', 'SHA256SUMS.txt')
        & gh @ghArgs
        if ($LASTEXITCODE -ne 0) {
            throw "gh release download 실패 (종료 코드 $LASTEXITCODE)"
        }
        return
    }

    $token = Get-GitHubToken
    $apiHeaders = @{
        'User-Agent'           = 'meari-updater'
        'Accept'               = 'application/vnd.github+json'
        'X-GitHub-Api-Version' = '2022-11-28'
    }
    if ($token) {
        $apiHeaders['Authorization'] = "Bearer $token"
    }

    $endpoint = if ($TagVersion -eq 'latest') {
        "https://api.github.com/repos/$RepoName/releases/latest"
    } else {
        "https://api.github.com/repos/$RepoName/releases/tags/$TagVersion"
    }
    Write-Host "[meari-update] GitHub API로 릴리즈($TagVersion) 조회 중..."
    $release = Invoke-RestMethod -Uri $endpoint -Headers $apiHeaders

    $zipAsset = $release.assets | Where-Object { $_.name -like 'meari-*-windows-x86_64.zip' } | Select-Object -First 1
    $sumAsset = $release.assets | Where-Object { $_.name -eq 'SHA256SUMS.txt' } | Select-Object -First 1
    if (-not $zipAsset -or -not $sumAsset) {
        throw "릴리즈 $($release.tag_name)에서 Windows 아카이브 또는 SHA256SUMS.txt를 찾지 못했습니다."
    }

    $dlHeaders = @{ 'User-Agent' = 'meari-updater' }
    if ($token) {
        $dlHeaders['Authorization'] = "Bearer $token"
        $dlHeaders['Accept'] = 'application/octet-stream'
    }

    foreach ($asset in @($zipAsset, $sumAsset)) {
        $url = if ($token) { $asset.url } else { $asset.browser_download_url }
        $dest = Join-Path $TargetDir $asset.name
        Write-Host "[meari-update] 다운로드: $($asset.name)"
        Invoke-WebRequest -Uri $url -Headers $dlHeaders -OutFile $dest
    }
}

function Verify-Checksum {
    param(
        [string] $ArchivePath,
        [string] $SumsPath
    )

    $archiveName = Split-Path -Leaf $ArchivePath
    $expected = $null
    foreach ($line in (Get-Content -Encoding UTF8 -LiteralPath $SumsPath)) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2] -eq $archiveName) {
                $expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expected) {
        throw "SHA256SUMS.txt에 $archiveName 항목이 없습니다."
    }

    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $ArchivePath).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 불일치 ($archiveName): 기대=$expected, 실제=$actual"
    }
    Write-Host "[meari-update] SHA-256 검증 통과: $archiveName"
}

function Stop-RunningDaemon {
    param([string] $Dir)

    $discoveryPath = Join-Path $Dir 'http.json'
    $tokenPath = Join-Path $Dir 'api.token'
    if (-not (Test-Path -LiteralPath $discoveryPath) -or -not (Test-Path -LiteralPath $tokenPath)) {
        return $false
    }

    $discovery = Get-Content -Raw -Encoding UTF8 -LiteralPath $discoveryPath | ConvertFrom-Json
    $daemonPid = [int] $discovery.pid
    $proc = Get-Process -Id $daemonPid -ErrorAction SilentlyContinue
    if (-not $proc -or $proc.ProcessName -ne 'meari') {
        return $false
    }

    $apiToken = (Get-Content -Raw -Encoding UTF8 -LiteralPath $tokenPath).Trim()
    $uri = "http://127.0.0.1:$($discovery.port)/api/v1/shutdown"
    Write-Host "[meari-update] 실행 중인 데몬(PID $daemonPid)에 안전 종료 요청 중..."
    try {
        Invoke-WebRequest -Method Post -Uri $uri -Headers @{ 'X-Meari-Token' = $apiToken } -TimeoutSec 10 | Out-Null
    } catch {
        Write-Warning "데몬 HTTP 종료 요청 응답 실패(이미 종료 중일 수 있음): $_"
    }

    $deadline = (Get-Date).AddSeconds(35)
    while ((Get-Date) -lt $deadline) {
        if (-not (Get-Process -Id $daemonPid -ErrorAction SilentlyContinue)) {
            Write-Host '[meari-update] 데몬이 안전하게 종료되었습니다.'
            return $true
        }
        Start-Sleep -Milliseconds 300
    }
    throw "데몬(PID $daemonPid)이 35초 안에 종료되지 않았습니다. 수동으로 중지한 뒤 다시 실행하세요."
}

function Stop-InstalledTray {
    param([string] $TrayExePath)

    $normalizedTarget = [IO.Path]::GetFullPath($TrayExePath)
    $stopped = $false
    foreach ($proc in (Get-Process -Name 'meari-tray' -ErrorAction SilentlyContinue)) {
        $procPath = $null
        try { $procPath = $proc.Path } catch { }
        if ($procPath -and ([IO.Path]::GetFullPath($procPath) -ieq $normalizedTarget)) {
            Write-Host "[meari-update] 트레이(PID $($proc.Id)) 종료 중..."
            Stop-Process -Id $proc.Id -ErrorAction Stop
            $proc.WaitForExit(10000) | Out-Null
            $stopped = $true
        }
    }
    return $stopped
}

$tempDir = Join-Path ([IO.Path]::GetTempPath()) ("meari-update-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tempDir | Out-Null
try {
    Download-ReleaseFiles -TargetDir $tempDir -RepoName $Repo -TagVersion $Version

    $archive = Get-ChildItem -LiteralPath $tempDir -Filter 'meari-*-windows-x86_64.zip' | Select-Object -First 1
    $sums = Join-Path $tempDir 'SHA256SUMS.txt'
    if (-not $archive -or -not (Test-Path -LiteralPath $sums)) {
        throw '다운로드된 아카이브 또는 SHA256SUMS.txt를 찾지 못했습니다.'
    }
    Verify-Checksum -ArchivePath $archive.FullName -SumsPath $sums

    $extractDir = Join-Path $tempDir 'extract'
    Expand-Archive -LiteralPath $archive.FullName -DestinationPath $extractDir -Force
    $newMeari = Join-Path $extractDir 'meari.exe'
    $newTray = Join-Path $extractDir 'meari-tray.exe'
    if (-not (Test-Path -LiteralPath $newMeari) -or -not (Test-Path -LiteralPath $newTray)) {
        throw '아카이브에 meari.exe 또는 meari-tray.exe가 없습니다.'
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $destMeari = Join-Path $InstallDir 'meari.exe'
    $destTray = Join-Path $InstallDir 'meari-tray.exe'

    $wasTrayRunning = Stop-InstalledTray -TrayExePath $destTray
    $wasDaemonRunning = Stop-RunningDaemon -Dir $StateDir

    Copy-Item -LiteralPath $newMeari -Destination $destMeari -Force
    Copy-Item -LiteralPath $newTray -Destination $destTray -Force
    Write-Host "[meari-update] 설치 완료: $InstallDir"

    & $destMeari --version

    if (-not $NoRestart -and ($wasTrayRunning -or $wasDaemonRunning)) {
        $trayArgs = @()
        if ($wasDaemonRunning) {
            $trayArgs += '--start-daemon'
        }
        if ($env:MEARI_STATE_DIR -or ($StateDir -ne (Join-Path $env:LOCALAPPDATA 'meari'))) {
            $trayArgs += @('--state-dir', $StateDir)
        }
        Write-Host "[meari-update] 트레이 재실행 중: meari-tray.exe $($trayArgs -join ' ')"
        Start-Process -FilePath $destTray -ArgumentList $trayArgs
    }
} finally {
    if (Test-Path -LiteralPath $tempDir) {
        Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
