# Meari 사용 안내 (M3 기준)

`meari` 명령줄 하나로 볼트를 등록하고, 한 번 동기화하거나, 데몬으로 계속 동기화한다. 이 문서는 사용자용이다. 설계 규칙은 [modules/daemon/interface.md](./modules/daemon/interface.md)에 있다.

## 1. 설정
### 환경 변수
| 변수 | 내용 |
|---|---|
| `MEARI_S3_ENDPOINT` | S3 호환 엔드포인트 (R2: `https://<계정>.r2.cloudflarestorage.com`) |
| `MEARI_S3_BUCKET` | 버킷 이름 |
| `MEARI_S3_ACCESS_KEY_ID`, `MEARI_S3_SECRET_ACCESS_KEY` | 그 버킷의 읽기·쓰기 키. 값은 파일이나 대화에 붙여 넣지 말고 사용자 환경 변수로만 둔다 |
| `MEARI_DEVICE_NAME` | 이 기기의 이름 |
| `MEARI_STATE_DIR` | 상태 폴더 (선택) |

- **기기 이름은 기기마다 달라야 한다.** 충돌 사본 이름(`보고서 (pc-a).docx`)에 기기 이름이 들어간다. 두 기기가 같은 이름을 쓰면 누가 만든 사본인지 가릴 수 없다. 이름에는 Windows가 허용하지 않는 문자(`/ \ : * ? " < > |`)를 쓸 수 없다.
- **상태 폴더:** `--state-dir`이 먼저이고, 그다음 `MEARI_STATE_DIR`, 그다음 기본값이다. 기본값은 Windows `%LOCALAPPDATA%\meari`, Linux `$XDG_DATA_HOME/meari` 또는 `~/.local/share/meari`다. 이 안에 `state.db`(로컬 인덱스, 이슈)와 `locks/`가 있다. 볼트 폴더 안에는 아무것도 만들지 않는다.

## 2. 명령
| 명령 | 하는 일 |
|---|---|
| `meari vault add <id> <폴더> [--endpoint] [--bucket]` | 폴더를 볼트로 등록한다. id는 `a-z 0-9 _ -` 1~64자 |
| `meari vault list` | 등록된 볼트 |
| `meari sync <id> [--accept <토큰>]` | 한 번 동기화한다 |
| `meari daemon [--poll-interval <초>] [--debounce <초>] [--log-file <경로>]` | 등록된 모든 볼트를 계속 동기화한다 |
| `meari status` | 데몬이 켜져 있는지, 볼트마다 상태·마지막 동기화·마지막 오류·감시 오류·열린 이슈 수 |
| `meari inbox [--all]` | 열린 이슈(`--all`이면 닫힌 것까지) |
| `meari inbox approve <번호>` | 보류된 변경을 결재한다(데몬이 켜져 있을 때) |
| `meari inbox ack <번호>` | 충돌 사본 이슈를 확인 처리한다 |
| `meari inspect-manifest <파일>` · `--vault <id>` | 장부 정보 |

**종료 코드:** 0 성공, 1 오류, 2 잘못된 인자, 3 결재 필요(`sync`).

## 3. 데몬이 하는 일
- **로컬 변경:** 파일 시스템 이벤트로 알아채고, 2초 조용해지면(이벤트가 계속 와도 첫 이벤트 뒤 30초 안에) 동기화한다. `--debounce`로 조용한 시간을 바꾼다.
- **원격 변경:** 볼트마다 15초에 한 번 원격 장부를 확인한다(`HEAD` 한 번). `--poll-interval`로 바꾼다.
- **안전 스캔:** 이벤트가 빠져도 맞도록 15분마다 전체를 다시 본다. 감시를 걸지 못한 볼트는 1분마다 본다(`meari status`의 `watch error`).
- **실패:** 네트워크 오류는 5초부터 두 배씩 최대 5분 간격으로 다시 시도한다. 인증 실패·원격 불일치·볼트 폴더 없음은 10분마다 다시 확인한다. 이유는 `meari status`의 `last error`에 보인다.
- **계속 바뀌는 파일:** 업로드 도중 바뀌는 파일(쓰는 중인 로그 등)은 잠시 빼 두고 나머지를 먼저 올린다. 30초부터 최대 5분까지 기다렸다 다시 시도한다.
- **로그:**
  - **출력과 수준:** 기본은 stderr이고 수준은 `info`다. `--log-file`이면 그 파일에 이어 쓴다(회전하지 않는다). 시작하지 못하거나 오류로 멈춘 이유도 그 파일에 남는다.
  - **저장소 재시도:** 저장소 클라이언트가 요청을 다시 시도할 때마다 남기는 기록은 `warn` 이상만 보인다.
  - **원격 확인 실패:** 원격 확인이 처음 실패하면 warn 한 줄, 다시 되면 info 한 줄만 남는다.
  - **수준 바꾸기:** `RUST_LOG`로 바꾼다. 주면 위 기본값을 모두 대신한다. 예: `RUST_LOG=debug,object_store=info`.
- **같은 상태 폴더에 데몬은 하나다.** 두 번째는 "already running"으로 끝난다.
- **메모리:** 라운드는 볼트의 모든 항목을 잠시 메모리에 올린다. 그래서 최대 메모리는 항목 수에 비례하고, 여러 볼트의 라운드가 동시에 돌면 그만큼 더해진다.
  - **실측 조건:** 파일 5만 개 볼트, 2026-12-05.
  - **Windows:** 라운드 중 최대 67~73 MB, 쉬는 동안 23~28 MB다.
  - **Linux:** 아래 할당기 설정을 주면 라운드 중 최대 76~80 MB, 쉬는 동안 51~55 MB다. 설정이 없으면 최대 약 150 MB까지 쓰고, 쉬는 동안에도 그만큼 쥐고 있다(§5).

## 4. 보류와 결재
- **보류 조건:** 한 번에 많이 지우거나(200개 초과), 많이 만들거나(500개 초과), 많이 올리거나, 한쪽(로컬 폴더나 원격)이 통째로 비면 데몬은 아무것도 바꾸지 않고 그 볼트를 보류한다. 이슈가 생긴다.
- **보류는 그 볼트 전체를 멈춘다.** 다른 기기의 변경도 받지 않는다. 다른 볼트는 계속 돈다.
- **결재 순서:**
  1. `meari inbox`로 내용을 본다.
  2. `meari inbox approve <번호>`로 결재한다. 데몬이 몇 초 안에 그 계획대로 실행한다.
  3. 결재 전에 파일이 또 바뀌어 계획이 달라지면, 옛 이슈는 "replaced by #새번호"로 닫히고 새 이슈가 생긴다. 사람이 본 계획만 실행된다.
- **데몬이 꺼져 있을 때:** `inbox approve`는 결재를 기록하지 않는다. 며칠 뒤 데몬을 켰을 때 갑자기 실행되지 않게 하려는 것이다. 대신 안내하는 `meari sync <id> --accept <토큰>`을 직접 실행한다.
- **충돌 사본:** 두 기기에서 같은 파일을 고치면, 이 기기 쪽 내용이 `이름 (기기).확장자` 사본으로 남고 원래 이름은 다른 쪽 내용이 된다. 사본을 만든 기기의 `meari inbox`에 이슈가 생긴다. 정리한 뒤 `meari inbox ack <번호>`.

## 5. 자동 시작
데몬은 앞에서 도는 프로그램이다. 서비스 관리자로 띄운다.

### Linux (systemd 사용자 유닛)
`~/.config/meari/env`(권한 600)에 환경 변수를 `이름=값` 줄로 적는다. 그다음 `~/.config/systemd/user/meari.service`를 만든다.
```ini
[Unit]
Description=Meari sync daemon
After=network-online.target

[Service]
EnvironmentFile=%h/.config/meari/env
# glibc 할당기가 라운드 뒤 메모리를 OS에 돌려주게 한다(§3 메모리)
Environment=MALLOC_ARENA_MAX=2
Environment=MALLOC_MMAP_THRESHOLD_=131072
Environment=MALLOC_TRIM_THRESHOLD_=131072
ExecStart=%h/.cargo/bin/meari daemon
Restart=on-failure
RestartSec=30

[Install]
WantedBy=default.target
```
```sh
systemctl --user daemon-reload
systemctl --user enable --now meari
journalctl --user -u meari -f      # 로그
loginctl enable-linger "$USER"     # 로그인하지 않아도 돌게 하려면
```
`systemctl --user stop meari`는 SIGTERM을 보낸다. 데몬은 도는 라운드를 안전한 지점에서 멈춘다. 받는 중인 파일도 중간에서 멈추고 반쯤 받은 임시 파일을 지운다. 보통 몇 초, 늦어도 30초 안에 끝난다.

**할당기 설정:**
- **무엇을 하나:** 위 `Environment=` 세 줄은 glibc 할당기 설정이다.
  - 큰 메모리 블록을 늘 따로 잡아 해제할 때 OS에 돌려주게 한다.
  - 스레드별 메모리 영역을 둘로 묶는다.
- **직접 띄울 때:** 셸에서 직접 띄울 때도 같은 변수를 앞에 붙인다.
  ```sh
  MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=131072 MALLOC_TRIM_THRESHOLD_=131072 meari daemon
  ```
- **설정이 없을 때:** 동작은 같지만, 큰 볼트의 라운드 뒤에도 메모리를 쥐고 있다(§3).
- **Windows:** 할당기가 스스로 돌려주므로 따로 할 것이 없다.

### Windows (작업 스케줄러)
비밀값은 사용자 환경 변수로 둔다. 로그온할 때 데몬을 띄우는 작업을 만든다.
```powershell
$meari  = "$env:USERPROFILE\.cargo\bin\meari.exe"
$log    = "$env:LOCALAPPDATA\meari\daemon.log"
$action = New-ScheduledTaskAction -Execute $meari -Argument "daemon --log-file `"$log`""
$logon  = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
Register-ScheduledTask -TaskName "Meari daemon" -Action $action -Trigger $logon
```
- 콘솔 창이 함께 뜬다. 창을 숨기는 일은 M4의 트레이 프로그램이 맡는다.
- 창에서 Ctrl+C나 Ctrl+Break를 누르면 안전하게 멈춘다.
- 창 닫기·로그오프·시스템 종료와 작업 "끝내기"는 OS가 기다려 주는 시간이 짧거나 없다. 이때는 비정상 종료에 대비한 설계에 기댄다. 다시 켜면 손상 없이 따라잡는다. 받다 만 임시 파일(`.meari-xxxxxx.tmp`)은 다음 라운드가 지운다.

## 6. 그 밖의 안내
- **CLI와 데몬을 같이 쓸 때:** 데몬 라운드가 도는 동안 `meari sync`는 잠금 때문에 거부될 수 있다(1초 동안 다시 시도). 반대로 `meari sync`가 도는 동안 데몬은 5초 뒤 다시 시도한다.
- **R2가 아닌 S3 저장소:** 큰 파일을 올리다 끊기면 멀티파트 업로드 조각이 남을 수 있다. R2는 기본으로 7일 뒤 정리한다. MinIO·AWS S3에서는 버킷 수명 주기 규칙으로 "미완료 멀티파트 업로드 정리"를 설정한다.
- **이벤트가 오지 않는 곳:** 네트워크 드라이브와 WSL의 `/mnt/c`에서는 반대편에서 바뀐 파일의 이벤트가 오지 않는다. 안전 스캔(15분)이 맞춘다.
- **Windows 감시 핸들:** 데몬이 볼트를 감시하는 동안에는 상위 폴더 이름 바꾸기나 외장 드라이브 "안전 제거"가 "사용 중"으로 막힐 수 있다. 데몬을 멈추고 한다.
- **절전에서 깨어날 때:** Linux는 재개를 알아채고 바로 원격을 확인한다. Windows는 재개를 따로 알아채지 못해 재개 로그가 없다. 그래도 다음 원격 확인과 실패 재시도로 늦어도 30초 안에 따라잡는다.
- **겹치는 볼트 루트는 지원하지 않는다:** 같은 폴더, 또는 한쪽이 다른 쪽의 상위·하위인 폴더를 여러 볼트나 여러 상태 폴더의 루트로 쓰지 않는다. 잠금이 따로라서 한쪽의 정리가 다른 쪽이 받는 중인 임시 파일을 지울 수 있다. 그 파일은 다음 라운드에 다시 받으므로 내용을 잃지는 않는다.
