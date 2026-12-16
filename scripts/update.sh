#!/usr/bin/env bash
# Linux용 Meari 원클릭 설치·업데이트 스크립트.
# GitHub Release에서 Linux 아카이브와 SHA256SUMS.txt를 내려받아 무결성을 검증한 뒤,
# 실행 중인 systemd 사용자 서비스를 안전하게 멈추고 바이너리를 교체한다.
#
# 사용:
#   bash scripts/update.sh
#   bash scripts/update.sh --version v0.1.0
#   bash scripts/update.sh --install-dir "$HOME/.local/bin" --no-restart
#
# 비공개(Private) 저장소인 경우 `gh auth login` 상태이거나 `GH_TOKEN` / `GITHUB_TOKEN` 환경 변수가 필요하다.

set -euo pipefail

VERSION="latest"
REPO="Cakeblade/meari"
INSTALL_DIR=""
NO_RESTART=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      VERSION="${2:?--version requires a value}"
      shift 2
      ;;
    --install-dir)
      INSTALL_DIR="${2:?--install-dir requires a value}"
      shift 2
      ;;
    --repo)
      REPO="${2:?--repo requires a value}"
      shift 2
      ;;
    --no-restart)
      NO_RESTART=1
      shift
      ;;
    -h|--help)
      sed -n '2,12p' "$0"
      exit 0
      ;;
    *)
      echo "알 수 없는 인자: $1" >&2
      exit 2
      ;;
  esac
done

if [[ -z "$INSTALL_DIR" ]]; then
  if existing="$(command -v meari 2>/dev/null || true)" && [[ -n "$existing" ]]; then
    INSTALL_DIR="$(dirname "$existing")"
  else
    INSTALL_DIR="$HOME/.local/bin"
  fi
fi

TEMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$TEMP_DIR"
}
trap cleanup EXIT

download_release() {
  if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
    echo "[meari-update] gh CLI로 릴리즈($VERSION) 다운로드 중..."
    local args=(release download)
    if [[ "$VERSION" != "latest" ]]; then
      args+=("$VERSION")
    fi
    args+=(--repo "$REPO" --dir "$TEMP_DIR" --pattern "meari-*-linux-x86_64.tar.gz" --pattern "SHA256SUMS.txt")
    gh "${args[@]}"
    return
  fi

  local token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
  local api_url
  if [[ "$VERSION" == "latest" ]]; then
    api_url="https://api.github.com/repos/$REPO/releases/latest"
  else
    api_url="https://api.github.com/repos/$REPO/releases/tags/$VERSION"
  fi

  echo "[meari-update] GitHub API로 릴리즈($VERSION) 조회 중..."
  local curl_headers=(-H "User-Agent: meari-updater" -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28")
  if [[ -n "$token" ]]; then
    curl_headers+=(-H "Authorization: Bearer $token")
  fi
  local meta_file="$TEMP_DIR/release.json"
  curl -fsSL "${curl_headers[@]}" "$api_url" -o "$meta_file"

  if ! command -v python3 >/dev/null 2>&1; then
    echo "gh CLI가 없는 환경에서는 GitHub API JSON 해석에 python3이 필요합니다." >&2
    exit 1
  fi

  local mode="public"
  if [[ -n "$token" ]]; then
    mode="private"
  fi

  while IFS=$'\t' read -r name url; do
    echo "[meari-update] 다운로드: $name"
    if [[ -n "$token" ]]; then
      curl -fsSL -H "User-Agent: meari-updater" -H "Authorization: Bearer $token" -H "Accept: application/octet-stream" "$url" -o "$TEMP_DIR/$name"
    else
      curl -fsSL -H "User-Agent: meari-updater" "$url" -o "$TEMP_DIR/$name"
    fi
  done < <(python3 - "$meta_file" "$mode" <<'PY'
import fnmatch, json, sys

with open(sys.argv[1], "r", encoding="utf-8") as f:
    data = json.load(f)
use_api_url = sys.argv[2] == "private"
assets = data.get("assets", [])
picked = []
for pattern in ("meari-*-linux-x86_64.tar.gz", "SHA256SUMS.txt"):
    match = next((a for a in assets if fnmatch.fnmatch(a["name"], pattern)), None)
    if match is None:
        sys.stderr.write(f"릴리즈에서 {pattern} 에셋을 찾지 못했습니다.\n")
        sys.exit(1)
    picked.append((match["name"], match["url"] if use_api_url else match["browser_download_url"]))
for name, url in picked:
    print(f"{name}\t{url}")
PY
)
}

download_release

archive="$(find "$TEMP_DIR" -maxdepth 1 -name 'meari-*-linux-x86_64.tar.gz' | head -n 1)"
if [[ -z "$archive" || ! -f "$TEMP_DIR/SHA256SUMS.txt" ]]; then
  echo "다운로드된 아카이브 또는 SHA256SUMS.txt를 찾지 못했습니다." >&2
  exit 1
fi

(
  cd "$TEMP_DIR"
  sha256sum -c --ignore-missing SHA256SUMS.txt
)
echo "[meari-update] SHA-256 검증 통과: $(basename "$archive")"

mkdir -p "$TEMP_DIR/extract"
tar -xzf "$archive" -C "$TEMP_DIR/extract"
if [[ ! -f "$TEMP_DIR/extract/meari" ]]; then
  echo "아카이브에 meari 바이너리가 없습니다." >&2
  exit 1
fi

WAS_ACTIVE=0
if command -v systemctl >/dev/null 2>&1 && systemctl --user is-active --quiet meari 2>/dev/null; then
  WAS_ACTIVE=1
  echo "[meari-update] systemd 사용자 서비스(meari) 안전 중지 중..."
  systemctl --user stop meari
fi

mkdir -p "$INSTALL_DIR"
install -m 0755 "$TEMP_DIR/extract/meari" "$INSTALL_DIR/meari.new"
mv -f "$INSTALL_DIR/meari.new" "$INSTALL_DIR/meari"
echo "[meari-update] 설치 완료: $INSTALL_DIR/meari"
"$INSTALL_DIR/meari" --version

if [[ "$WAS_ACTIVE" -eq 1 && "$NO_RESTART" -eq 0 ]]; then
  echo "[meari-update] systemd 사용자 서비스(meari) 재시작 중..."
  systemctl --user start meari
fi
