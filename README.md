# Walnut Recorder

Windows 10/11에서 실행 중인 게임 창을 지정해 영상, 기본 재생 장치 오디오, 키보드·마우스 입력과 Present 호출 시각을 기록하는 CLI입니다. 자세한 목표는 [기획서](docs/PLAN.md)에 있습니다.

## 실행

Windows 10 빌드 1903 이상 또는 Windows 11, Rust stable, `PATH`상의 `ffmpeg.exe`가 필요합니다. ETW 수집에는 관리자 PowerShell을 권장합니다.

```powershell
cargo build --release --locked
.\target\release\walnut-recorder.exe record --exe Game.exe --dpi 800 --sensitivity 2.5 --polling-hz 1000 --out D:\rec
```

게임을 먼저 실행합니다. `--dpi`, `--sensitivity`, `--ads-sensitivity`, `--polling-hz`, `--note`, `--out`은 선택 항목입니다. 직접 입력한 마우스 값은 `setup.json`의 `mouse`에 `source: user`로 기록됩니다. 감도는 게임에 표시되는 단위 그대로 입력합니다. HEVC 인코더가 없으면 `--h264`를 붙입니다. Ctrl+C, 대상 창 닫힘 또는 창 크기 변경 시 녹화를 마치고 MKV를 생성합니다.

녹화 중 게임 부하를 줄이려면 `--max-fps 60`으로 평균 영상 프레임 수를 제한할 수 있습니다. 옵션을 생략하면 기존 캡처 속도로 녹화합니다. 프레임 제한으로 건너뛴 수는 `meta.json`의 `video_frames_skipped_by_rate_limit`에 표시됩니다.

세션 폴더에는 환경 스냅샷 `setup.json`, 종료 요약 `meta.json`, `recording_000.mkv`, `events_000.mcap`이 생깁니다. 입력을 수신할 때 대상 창이 포그라운드인지 확인합니다. 동시 입력을 복원할 때는 `/system/focus` 상실 시 눌린 키·버튼 상태를 초기화합니다. 오디오는 기본 재생 장치에서 나오는 시스템 믹스이며 채널 수와 샘플레이트를 유지합니다. FLAC 저장 시 부동소수점 샘플은 정수로 변환합니다. ETW를 시작할 수 없으면 메시지를 출력하고 나머지 스트림을 계속 기록합니다.

### 메이플 아지트 마우스

MAPLE AGIT MOUSE 프로그램을 실행한 상태에서 녹화를 시작하면 활성 프로필의 DPI가 `setup.json`의 `mouse.dpi`에 저장됩니다. 녹화 중에는 프로그램의 설정 DB를 250ms마다 읽고, 감지한 변경값을 `events_000.mcap`의 `/input/mouse_dpi`에 기록합니다. 이벤트 시각은 DB에서 변경을 감지한 시각입니다. `--dpi`를 지정하면 입력한 값을 사용합니다.

### 게임 설정과 하드웨어

게임을 실행하지 않고 로컬 설정 수집 결과를 확인할 수 있습니다. 설치 폴더의 설정 파일을 사용하는 게임은 실행 파일 전체 경로를 지정합니다.

```powershell
.\target\release\walnut-recorder.exe settings --exe Overwatch.exe
```

지원되는 게임은 로컬 파일 또는 레지스트리에서 확인된 설정 키를 읽습니다. `game_settings` 값이 `null`이면 해당 어댑터에서 읽을 수 있는 설정이 없었다는 뜻입니다. 새 게임은 Windows가 캡처할 수 있는 창을 실행한 뒤 `record --exe`로 지정할 수 있습니다.

| 게임 | 설정 자동 수집 범위 |
| --- | --- |
| Overwatch, StarCraft, StarCraft II, Heroes of the Storm, Warcraft III, World of Warcraft 리테일·클래식, Diablo II: Resurrected, Diablo III, Diablo IV | 게임별로 로컬에 저장된 영상·입력·오디오 설정 중 지원되는 항목 |
| Diablo Immortal | 설치 파일의 그래픽 프리셋 |
| PUBG, League of Legends, VALORANT, Fortnite, Apex Legends, Path of Exile 1·2, Roblox, Minecraft Java, Rust, Left 4 Dead 2, The First Descendant | 게임별로 로컬에 저장된 영상·입력 설정 중 지원되는 항목 |
| Wuthering Waves, Throne and Liberty, Monster Hunter Rise·Wilds | 로컬 영상·그래픽 설정 중 지원되는 항목 |

게임별 설정은 시작 시점에 확인한 로컬 값입니다. 지원 범위는 게임과 파일에 따라 달라집니다. 예를 들어 Overwatch의 인게임 감도는 직접 입력할 수 있습니다. Diablo Immortal의 설치 프리셋은 `source: game_graphics_preset`으로 표시됩니다.

공통 `hardware` 스냅샷에는 CPU 모델과 코어 수, RAM, 그래픽 어댑터와 전용 VRAM·드라이버, Windows 버전 및 빌드가 포함됩니다. 자동 수집에 성공한 값은 `source: probe`로 기록됩니다. 실행 파일의 Windows 버전 리소스가 있으면 `target.executable_version`에도 저장합니다.

### 오버워치 설정

게임 내 마우스 감도를 기록하려면 실제 설정값을 `--overwatch-sensitivity 4.5`처럼 지정합니다. 값은 `setup.json`의 `game_settings.mouse_sensitivity`에 숫자로 저장됩니다.

`record --exe Overwatch.exe`는 Windows 문서 폴더의 `Overwatch\Settings\Settings_v0.ini`를 녹화 시작 시 읽습니다. 파일에 있는 FOV, 해상도·주사율 설정, FPS 제한, 렌더 스케일, HUD 여백, GPU 정보, 오디오 옵션을 `setup.json`의 `game_settings`에 저장합니다. 가로·세로 크기가 모두 있으면 해당 모드의 화면비도 계산합니다. 실제 디스플레이 모드와 오디오 채널은 `setup.json`의 `display`와 `audio`에서 확인할 수 있습니다. 설정 파일을 읽을 수 없으면 `game_settings`를 `null`로 저장하고 녹화를 계속합니다.

## 네이버 클라우드 서버에 업로드

업로드 전용 Ubuntu 24.04 서버에서 `sudo bash deploy/ncp/setup-upload.sh PUBLIC_IP`를 실행합니다. 새 서버의 ACG에 HTTPS용 TCP 443을 허용합니다. Caddy가 HTTPS 인증서를 발급·갱신하고, SeaweedFS가 서버의 `/var/lib/walnut-upload`에 `walnut-recordings` 버킷을 저장합니다. 별도 저장 볼륨을 사용하는 서버에서는 설치 전에 이 경로에 볼륨을 마운트합니다.

녹화 PC의 `PATH`에 [rclone](https://rclone.org/s3/)을 설치합니다. `rclone config`에서 이름 `walnut-ncp`, 유형 `s3`, 공급자 `SeaweedFS`, 엔드포인트 `https://PUBLIC_IP`를 설정합니다. 관리자가 서버의 `/etc/walnut-upload/s3.json`에서 발급한 `accessKey`와 `secretKey`를 녹화 PC의 rclone 설정에 입력합니다. 업로드 키의 권한은 녹화 파일 쓰기로 제한됩니다.

```powershell
.\target\release\walnut-recorder.exe record --exe Game.exe --out D:\rec --upload-to walnut-ncp:walnut-recordings
.\target\release\walnut-recorder.exe upload --session D:\rec\session_123 --upload-to walnut-ncp:walnut-recordings
```

`record`는 로컬 세션 저장을 마친 뒤 백그라운드 업로더를 시작하고 종료합니다. 큰 MKV는 32MiB 단위로 나누어 HTTPS 요청을 최대 8개 병렬로 보냅니다. 서버에서 `meta.json`이 보이면 세션 파일 4개가 모두 도착한 것입니다. `upload.log`에서 전송 속도와 결과를 확인할 수 있습니다. 실패한 경우 두 번째 명령으로 같은 세션 경로에 파일을 다시 전송할 수 있습니다. 로컬 파일은 보존됩니다.

회선이 불안정하면 PowerShell에서 `$env:RCLONE_BWLIMIT = '2M'`처럼 회선에 맞는 상한을 설정한 뒤 녹화 또는 재전송을 실행할 수 있습니다.

## 검증

Python 3.8 이상과 `PATH`상의 `ffprobe`가 필요합니다.

```powershell
python -m pip install mcap
$session = Get-ChildItem D:\rec -Directory -Filter 'session_*' | Sort-Object Name | Select-Object -Last 1
python tools/verify.py $session.FullName
```

검증기는 토픽별 QPC 순서, 이벤트 큐 손실, 영상 프레임과 MKV 패킷의 시간, 오디오 형식·길이·끊김을 검사합니다. 캡처 FPS와 DXGI/D3D9 Present 호출 빈도를 별도로 출력합니다.

검은 화면이 없는 테스트 창을 녹화했다면 `--expect-no-black-frames`를 붙여 거의 검은 프레임이 저장됐는지 확인할 수 있습니다.

오디오 장치가 녹화 도중 끊기면 영상 녹화는 계속됩니다. 종료 시 정상적으로 닫힌 트랙을 MKV에 담고, `meta.json`에 스트림별 오류와 시작 QPC를 기록합니다. MKV 생성에 실패하면 중간 파일과 `meta.json`을 보존합니다. 인코더 대기열이 가득 차서 건너뛴 영상 프레임 수는 `video_frames_dropped`에 기록합니다.

## 첫 버전의 범위

- 한 세션에 MKV 하나를 생성합니다. 녹화 중에는 MCAP 청크를 주기적으로 저장하고 영상 MP4와 RF64 WAV를 임시 파일로 기록합니다. 정상 종료 시 MKV로 합치고 임시 파일을 정리합니다. 강제 종료 시 영상의 복구는 보장되지 않습니다.
- Media Foundation에 하드웨어 가속을 요청합니다. 인코더 설정과 실제 120 fps 처리량은 Windows 장비에서 확인해야 합니다.
- ETW는 대상 PID의 DXGI/D3D9 Present 시작 이벤트를 기록합니다. 실제 디스플레이 표시·드롭 판정, 전체 하드웨어 계측, 자동 청크 분할은 후속 범위입니다.
