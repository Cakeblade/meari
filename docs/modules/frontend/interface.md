# 프론트엔드 제어 인터페이스 (frontend/interface.md)

> **연관 문서:** 웹 대시보드, 트레이, CLI의 역할 분담은 [개요 문서 (overview.md)](./overview.md)를 참고한다.

## 1. 설계 목적
온디맨드 로컬 웹 대시보드, 시스템 트레이(`meari-tray`), 터미널 CLI가 모두 **동일한 단일 규격**으로 [동기화 데몬](../daemon/overview.md)과 통신하도록 `127.0.0.1` 루프백 HTTP API의 요청·응답 양식을 고정한다.

* **바인딩 원칙:** `http://127.0.0.1:<port>` 전용 (외부 인터페이스 바인딩 금지).
* **인증 헤더:** 모든 API 요청은 OS 사용자 데이터 폴더에 생성된 로컬 토큰을 `X-Meari-Token` 헤더(웹 대시보드 접속 시 `HttpOnly` 로컬 세션 쿠키로 교환)로 전달해야 한다.
* **콘텐츠 협상:** CLI와 트레이는 `Accept: application/json`으로 구조화된 JSON을 주고받으며, 웹 대시보드(HTMX)는 같은 동작을 HTML 조각 또는 페이지로 렌더링 받는다. 아래 명세는 기준이 되는 정규 데이터 입출력(JSON 스키마 대응)을 정의한다.

---

## 2. 상태 및 볼트 관리 입출력

### ① 전체 데몬·볼트 상태 조회
* **입력:** `GET /api/v1/status`
* **출력 (`DaemonStatusResponse`):**
  ```json
  {
    "daemon_state": "idle | syncing | attention_required",
    "unresolved_issue_count": 2,
    "active_transfers": { "uploading": 0, "downloading": 0 },
    "vaults": [
      {
        "vault_id": "papers",
        "local_path": "D:\\Workspace\\Papers",
        "state": "synced | syncing | hold",
        "last_synced_at_ms": 1763885000000
      }
    ]
  }
  ```

### ② 원격 볼트 목록 조회 및 로컬 연결·해제
* **원격 버킷 내 볼트 조회:** `GET /api/v1/remote-vaults` → 버킷 `vaults/index.json`에 등록된 볼트 ID 목록과 현재 기기 연결 여부 반환.
* **로컬 폴더 볼트 연결:** `POST /api/v1/vaults`
  * **입력:** `{ "vault_id": "papers", "local_path": "D:\\Workspace\\Papers", "use_default_filter": true }`
  * **출력:** 성공 시 연결된 볼트 정보 반환, 동일 기기 내 기존 볼트와 절대 경로 포함 관계가 겹칠 경우 `409 Conflict` 반환.
* **볼트 연결 해제:** `DELETE /api/v1/vaults/{vault_id}` (로컬 파일과 원격 데이터는 유지하고 이 기기의 동기화 매핑만 해제)

---

## 3. FTP 스타일 디렉터리·검색·휴지통 탐색 입출력

데몬의 `StateIndex`(마운트된 볼트) 또는 원격 `VaultManifest` 메모리 이진 탐색(미연결 볼트·휴지통) 결과를 그대로 반환한다.

### ① 직속 디렉터리 리스팅 (`Index of /...`)
* **입력:** `GET /api/v1/vaults/{vault_id}/entries?dir=2026/papers` (`dir` 생략 시 루트 `""`)
* **출력 (`DirListingResponse`):**
  ```json
  {
    "vault_id": "papers",
    "current_dir": "2026/papers",
    "parent_dir": "2026",
    "items": [
      { "name": "figures", "is_dir": true, "status": "synced", "hash_short": null, "size": 0, "mtime_ms": 1763880000000 },
      { "name": "draft.pdf", "is_dir": false, "status": "synced", "hash_short": "a1b2c3d4", "size": 4404019, "mtime_ms": 1763884000000 }
    ]
  }
  ```

### ② 파일명 빠른 검색 (Random Search)
* **입력:** `GET /api/v1/vaults/{vault_id}/search?q=draft&limit=50`
* **출력:** 일치하는 항목들의 `(parent_dir, name, is_dir, status, size, mtime_ms)` 배열.

### ③ 원격 휴지통 탐색 및 개별 복원
* **휴지통 목록 조회:** `GET /api/v1/vaults/{vault_id}/trash` → 삭제된 항목 목록(`original_parent`, `original_name`, `hash_short`, `size`, `deleted_at_ms`) 및 휴지통 총용량 반환.
* **선택 항목 복원:** `POST /api/v1/vaults/{vault_id}/trash/restore`
  * **입력:** `{ "original_parent": "2026/papers", "original_name": "old.pdf", "deleted_at_ms": 1763800000000 }`
  * **출력:** 복원 완료 경로 (동명 파일이 이미 있으면 충돌 분리 규칙과 동일하게 사본 이름으로 복원).

---

## 4. 이슈·알림 보관함 (Issue Inbox) 입출력

충돌, 파일 차단 오류, 대량 변경 보류(Hold), 휴지통 임계치 도달 알림을 조회하고 사람의 결정을 전달한다.

### ① 미해결 이슈 목록 조회
* **입력:** `GET /api/v1/inbox?include_resolved=false`
* **출력 (`InboxListResponse`):**
  ```json
  {
    "issues": [
      {
        "issue_id": 14,
        "vault_id": "papers",
        "kind": "conflict | blocked | mass_change_hold | trash_threshold",
        "target_path": "project/build_out",
        "detail_msg": "단일 배치에서 파일 1,840개(620 MB) 생성이 감지되어 전송을 보류했습니다.",
        "available_actions": ["approve_sync", "exclude_path"],
        "created_at_ms": 1763885100000
      }
    ]
  }
  ```

### ② 이슈 결재 명령 전달
* **입력:** `POST /api/v1/inbox/{issue_id}/resolve`
  ```json
  {
    "action": "approve_sync | exclude_path | acknowledge | approve_gc"
  }
  ```
* **출력:** 갱신된 이슈 상태(`resolved: true`) 및 데몬 후속 작업 트리거 여부 반환.
