# Walnut Recorder

Windows 10/11에서 실행 중인 게임 창을 지정해 영상, 기본 재생 장치 오디오, 키보드·마우스 입력과 Present 호출 시각을 기록하는 CLI입니다. 자세한 목표는 [기획서](docs/PLAN.md)에 있습니다.

## 실행

Windows 10 빌드 1903 이상 또는 Windows 11, Rust stable, `PATH`상의 `ffmpeg.exe`가 필요합니다. ETW 수집에는 관리자 PowerShell을 권장합니다.

```powershell
cargo build --release --locked
.\target\release\walnut-recorder.exe record --exe Game.exe --dpi 800 --note "fov=103; audio=7.1" --out D:\rec
```

게임을 먼저 실행합니다. `--dpi`, `--note`, `--out`은 선택 항목입니다. HEVC 인코더가 없으면 `--h264`를 붙입니다. Ctrl+C, 대상 창 닫힘 또는 창 크기 변경 시 녹화를 마치고 MKV를 생성합니다.

녹화 중 게임 부하를 줄이려면 `--max-fps 60`으로 평균 영상 프레임 수를 제한할 수 있습니다. 옵션을 생략하면 기존 캡처 속도로 녹화합니다. 프레임 제한으로 건너뛴 수는 `meta.json`의 `video_frames_skipped_by_rate_limit`에 표시됩니다.

세션 폴더에는 환경 스냅샷 `setup.json`, 종료 요약 `meta.json`, `recording_000.mkv`, `events_000.mcap`이 생깁니다. 입력을 수신할 때 대상 창이 포그라운드인지 확인합니다. 동시 입력을 복원할 때는 `/system/focus` 상실 시 눌린 키·버튼 상태를 초기화합니다. 오디오는 기본 재생 장치에서 나오는 시스템 믹스이며 채널 수와 샘플레이트를 유지합니다. FLAC 저장 시 부동소수점 샘플은 정수로 변환합니다. ETW를 시작할 수 없으면 메시지를 출력하고 나머지 스트림을 계속 기록합니다.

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
