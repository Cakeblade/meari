# Rustdoc 자동 문서 빌드 및 열람 도우미.
#
# 사용:
#   pwsh -NoProfile -File scripts/docs.ps1            # 공개 API 문서 빌드 (missing_docs + 경고 금지)
#   pwsh -NoProfile -File scripts/docs.ps1 -Open      # 빌드 후 브라우저로 열기
#   pwsh -NoProfile -File scripts/docs.ps1 -Private   # 내부 비공개 항목(--document-private-items)까지 포함해 빌드
#   pwsh -NoProfile -File scripts/docs.ps1 -Private -Open
[CmdletBinding()]
param(
    [switch] $Private,
    [switch] $Open
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location -LiteralPath $repoRoot
try {
    $previousFlags = $env:RUSTDOCFLAGS
    try {
        if ($Private) {
            $env:RUSTDOCFLAGS = '-D warnings'
            $docArgs = @('doc', '--workspace', '--no-deps', '--document-private-items')
        } else {
            $env:RUSTDOCFLAGS = '-D warnings -D missing_docs'
            $docArgs = @('doc', '--workspace', '--no-deps')
        }
        if ($Open) {
            $docArgs += '--open'
        }

        & cargo @docArgs
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
    } finally {
        if ($null -eq $previousFlags) {
            Remove-Item Env:RUSTDOCFLAGS -ErrorAction SilentlyContinue
        } else {
            $env:RUSTDOCFLAGS = $previousFlags
        }
    }
} finally {
    Pop-Location
}
