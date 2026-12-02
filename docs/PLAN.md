# Walnut Recorder 기획서 (v0.2, 2026-12-02)

> **범위: 최소 프로그램(MVP).** 내부 테스터가 직접 실행하는 CLI 녹화기 하나.
> 동의 화면, 개인정보 처리, 업로드, 트레이 UI, 자동 게임 감지, 게임패드는 만들지 않는다.

## 1. 목표와 비목표

**목표**
- 어떤 PC 게임이든 **게임별 코드 없이** 영상, 서라운드 오디오, 키보드·마우스 입력, 프레임 타이밍, 환경 정보를 하나의 클럭에 맞춰 녹화한다 (Generic Core).
- 게임별 정보(킬, 맵, FOV 등)는 나중에 **Game Adapter**로 확장할 수 있게 인터페이스만 열어 둔다.
- 녹화기가 게임 성능과 입력 타이밍에 주는 영향을 작게 유지하고, 그 값을 측정할 수 있게 한다.

**비목표 (만들지 않음)**
- 게임패드 입력
- 동의·개인정보·업로드, 트레이 UI, 설치 프로그램, 자동 게임 감지
- 게임별 Adapter 구현 (인터페이스와 GenericAdapter만 만든다)
- macOS·Linux·콘솔 (대상 OS는 Windows 10/11)
- 게임 프로세스에 DLL을 주입하는 캡처

## 2. 설계 원칙

| # | 원칙 | 이유 |
|---|---|---|
| P1 | **단일 클럭(QPC)**: 모든 이벤트에 `QueryPerformanceCounter` 값을 찍는다 | WGC 프레임 시간, WASAPI 오디오 버퍼 위치(`u64QPCPosition`), ETW 이벤트 시간이 모두 QPC 기반이라 클럭 변환이 필요 없다 |
| P2 | **수신 즉시 타임스탬프, 처리는 나중에** | 입력 스레드는 QPC를 찍어 링버퍼에 넣는 일만 한다. 할당·I/O·직렬화는 writer 스레드가 맡는다 |
| P3 | **비침투(non-injecting)** | 안티치트에 걸릴 위험을 피한다. WGC 캡처, WASAPI loopback, Raw Input, ETW는 모두 외부에서 관찰하는 방식이다 |
| P4 | **Core는 게임을 몰라도 된다** | 게임별 지식은 Adapter에 둔다. Core 스키마에 게임 전용 필드를 넣지 않는다 |
| P5 | **크래시 내성** | 게임이나 녹화기가 죽어도 그때까지의 데이터는 읽을 수 있어야 한다 (fragmented MKV, 청크 단위 MCAP) |
| P6 | **측정할 수 없는 값은 측정한 척하지 않는다** | DPI처럼 OS가 알 수 없는 값은 `source: "user"`로 출처를 표시한다 |

## 3. 수집 항목과 출처

| 요구 항목 | Generic Core (MVP) | 사용자 입력 (MVP) | Game Adapter (나중) |
|---|---|---|---|
| 모니터 주사율, 해상도, 화면비 | ✅ DXGI Output, DisplayConfig | | |
| 게임 창 크기, 전체화면 여부 | ✅ 창 rect, 모니터 대비 크기 | | 내부 렌더 해상도 |
| 실제 게임 FPS, 프레임 드롭, 프레임 간격 | ✅ ETW Present 이벤트 (대상 PID 필터) | | |
| 녹화 FPS, 녹화 프레임 드롭 | ✅ 캡처 프레임 테이블 | | |
| CPU, GPU 모델, 드라이버, RAM | ✅ DXGI adapter, WMI | | |
| 마우스 OS 감도, 가속 | ✅ `SystemParametersInfo` | | |
| 마우스 폴링레이트 | ✅ Raw Input 이벤트 간격으로 실측 | | |
| 마우스 장치 이름, VID/PID | ✅ Raw Input device info | | |
| 마우스 DPI | | ✅ | |
| FOV, HUD 크기, 게임 내 감도, 게임 내 Raw Input 설정 | | ✅ (CLI 인자나 설정 파일, 선택) | 설정 파일 파싱 |
| 키 바인딩 | | ✅ (선택) | 설정 파일 파싱 |
| 키, 마우스 버튼 down/up, 동시 입력, 휠 | ✅ Raw Input | | |
| 마우스 상대 이동 dx/dy | ✅ Raw Input (OS 가속 적용 전 카운트) | | |
| **오디오 (서라운드 우선, 없으면 스테레오)** | ✅ WASAPI loopback, 엔드포인트 채널 수 그대로 (§4.3) | | |
| 오디오 장치, 채널 구성 | ✅ 엔드포인트 mix format, channel mask | | |
| 게임 식별 | ✅ exe 이름, 경로, 파일 버전, 창 제목 | | 게임 ID, 패치 버전 |
| 플레이 시간 | ✅ 세션 시작·종료, 포커스 유지 시간 | | 매치 시작·종료 |
| 캐릭터, 맵, 킬 수, 모드 | | ✅ (녹화 후 메모, 선택) | 로컬 API, GSI, 로그 |
| 포커스 변화, alt-tab | ✅ 포그라운드 창 이벤트 | | |

동시 입력은 별도로 저장하지 않고 down/up 스트림에서 복원한다 (어느 시점이든 눌린 키 집합 = 지금까지의 down − up).

## 4. 아키텍처

### 4.1 스레드 모델 (단일 프로세스, CLI)

```
                 ┌──────────────────────── QPC (단일 클럭) ────────────────────────┐
[Input]          Raw Input 수신 → QPC → SPSC ring ───────────────┐
  (MMCSS 우선순위)                                                │
[Video]          WGC 프레임 → GPU 텍스처 → HW 인코더 ────────────┼─→ frame table ─┐
[Audio]          WASAPI loopback (이벤트 구동) → PCM + QPC ──────┼─→ audio blocks ┤
[Frametime]      ETW Present 이벤트 → ring ──────────────────────┤                │
[Watcher]        대상 창 포커스, 프로세스 종료 감지 ──────────────┘                │
                                                                                   ▼
[Writer]         ring drain → events.mcap / 영상·오디오 mux → recording.mkv
[Main]           CLI: 대상 exe 지정, 시작, Ctrl+C 또는 단축키로 종료
```

- 링이 가득 차면 **버리고 카운트**를 남긴다. 게임 쪽 스레드를 절대 막지 않는다.
- 영상은 CPU를 거치지 않는다: WGC `Direct3D11CaptureFrame` → NVENC, AMF, QSV (없으면 Media Foundation).

### 4.2 캡처 방식

| 대상 | 방식 | 비고 |
|---|---|---|
| 영상 | Windows.Graphics.Capture (대상 창) | 전체화면 독점 모드 동작은 M0에서 검증. 안 되면 DXGI Desktop Duplication |
| 오디오 | WASAPI 시스템 loopback | §4.3 |
| 입력 | Raw Input `RIDEV_INPUTSINK` + `GetRawInputBuffer` | LL hook은 이동 값이 가속·클램프되고 게임과 충돌할 수 있어 쓰지 않음 |
| 게임 프레임 타이밍 | ETW consumer 직접 구현 (PresentMon의 PresentData 로직 참고) | 관리자 권한으로 실행 (내부 테스터라 허용) |
| 하드웨어, 설정 | DXGI, WMI, `SystemParametersInfo`, MMDevice API | 세션 시작 시 1회 |

### 4.3 오디오 (서라운드 우선, 없으면 스테레오)

- **채널 결정 규칙**: 기본 렌더 엔드포인트를 WASAPI loopback으로 캡처하고, 엔드포인트의 mix format을 **그대로** 받는다. 별도 분기 코드 없이 다음처럼 동작한다.
  - 엔드포인트가 5.1/7.1(실제 스피커 또는 가상 7.1 드라이버) → 6/8채널 서라운드로 녹음
  - 그 외(일반 스테레오, 헤드폰 공간 음향 포함) → 스테레오로 녹음
  - 다운믹스·업믹스는 하지 않는다. 실제 채널 수와 `dwChannelMask`는 `setup.json`의 `audio.channels`, `audio.layout`에 기록한다.
- **샘플레이트**: 엔드포인트 기본값(보통 48 kHz)을 그대로 쓴다 (§4.5).
- **타임스탬프**: `IAudioCaptureClient::GetBuffer`가 주는 `u64QPCPosition`(버퍼 첫 샘플의 QPC)을 블록마다 기록한다. 영상·입력과 같은 클럭이다. `DATA_DISCONTINUITY`(끊김)와 `SILENT` 플래그도 기록한다.
- **저장**: MKV 안에 FLAC(무손실, 최대 8채널)으로 넣는다. 블록별 QPC는 MCAP `/audio/block`에 따로 저장해 MKV PTS와 대조할 수 있게 한다.
- 게임 자체의 오디오 출력 설정(스테레오/5.1/7.1/HRTF)은 결과에 영향을 주므로 사용자 입력 항목(`--note`)으로 받는다.

### 4.4 영상 사양 (AI 학습용)

**목표**: 원본 해상도, 최소 120 fps.

| 항목 | 결정 | 이유 |
|---|---|---|
| 해상도 | 원본 (게임 창 크기 그대로, 스케일링 없음) | 요구사항. 다운스케일은 학습 파이프라인에서 필요할 때 한다 |
| 코덱 | **HEVC (H.265), HW 인코딩** (NVENC 우선, AMF/QSV 대체) | 아래 비교 참고 |
| 화질 모드 | 고정 QP (CQP ≈ 18 시작, M2에서 조정) | 비트레이트 제한 때문에 빠른 장면(학습에 중요한 순간)만 화질이 떨어지는 것을 막는다 |
| GOP | 키프레임 1초 간격 (예: 120 fps면 120프레임) | 데이터로더가 임의 구간을 자를 때 디코딩해야 하는 앞부분을 줄인다 |
| B-frame | 끔 | 캡처 순서와 표시 순서를 같게 해서 프레임 테이블 ↔ PTS 대응을 단순하게 한다. 인코딩 지연도 줄어든다 |
| 색 | 8-bit, YUV 4:2:0, BT.709, limited range 명시 | 학습 디코더(NVDEC, PyAV, torchcodec 등) 호환성이 가장 좋다. HUD의 작은 색 글자가 중요해지면 4:4:4를 옵션으로 검토 |
| 프레임레이트 | 가변(VFR), 프레임마다 실제 QPC를 PTS로 사용 | 타이밍이 정확한 원본을 보존한다. 고정 fps가 필요하면 후처리에서 리샘플한다 |
| HDR | MVP에서는 SDR만 | HDR 게임은 M0에서 동작만 확인 |

**코덱 비교**

| | H.264 | **HEVC** | AV1 |
|---|---|---|---|
| 같은 화질 대비 용량 | 기준 | 약 30–40% 작음 | HEVC보다 더 작음 |
| 4K·120 fps 이상 | 레벨·인코더 한계에 걸리기 쉬움 | 지원 (Level 6.x) | 지원 |
| HW 인코딩 | 모든 GPU | GTX 10 / RX 400 / Intel 6세대 이후 대부분 | RTX 40, RX 7000, Arc 이후만 |
| 학습 시 디코딩 (NVDEC, FFmpeg, DALI 등) | 매우 좋음 | 매우 좋음 | 지원은 늘고 있지만 도구별 편차 있음 |

→ 고해상도·고주사율과 넓은 디코더 호환성을 동시에 만족하는 것은 HEVC다. 테스터 장비가 모두 RTX 40 이상이고 저장 공간이 문제가 되면 AV1로 바꿀 수 있게 코덱은 설정값으로 둔다.

**120 fps 조건과 비용**
- 녹화 fps는 **모니터 주사율과 게임 실제 fps를 넘을 수 없다.** 120 fps를 받으려면 테스터 모니터가 120 Hz 이상이고 게임이 120 fps 이상 나와야 한다. 실제 값은 `/video/frame`과 `/game/present`로 기록되므로 조건 미달인 세션은 verify.py가 표시한다.
- 고정 QP 고화질 기준 용량은 대략 1440p·120 fps에서 시간당 수십 GB 수준으로 예상한다 (M0에서 실측). 녹화 디스크는 NVMe SSD를 권장한다.
- 4K·120 fps 이상에서 인코더 처리량이 충분한지는 M0에서 GPU별로 확인한다.

### 4.5 오디오 샘플레이트와 프레임 정렬

"오디오를 영상과 비슷한 rate로" 맞추는 것은 **샘플레이트를 낮추는 것이 아니라 프레임 단위로 정렬하는 것**으로 구현한다.

- 오디오 샘플레이트는 48 kHz를 유지한다. 120 Hz로 낮추면 60 Hz 이상의 소리가 전부 사라져 오디오로서 의미가 없다. 48 kHz는 120 fps 프레임 하나당 400샘플이다.
- **캡처 주기**: WASAPI 버퍼 주기를 프레임 간격보다 짧게 잡는다 (예: 4 ms). 그러면 QPC 타임스탬프가 초당 250회 이상 찍혀 프레임보다 촘촘하게 정렬된다.
- **프레임별 오디오 조각**: 후처리 로더(`tools/`)가 각 영상 프레임의 `[capture_qpc, 다음 프레임 capture_qpc)` 구간에 해당하는 오디오 샘플을 잘라서 준다. 학습 시에는 "프레임 i ↔ 오디오 조각 i" 형태로 쓸 수 있다.
- 엔드포인트가 44.1 kHz 등 다른 값이면 리샘플하지 않고 그대로 기록한다 (정렬은 QPC로 하므로 문제없다).

### 4.6 언어와 구성

- **Core: Rust** (windows-rs, windows-capture, wasapi, ferrisetw, mcap 크레이트)
- **후처리: Python** 스크립트 1개 (로드, 싱크 검증, 통계)

```
crates/
  clock/        QPC, 세션 기준점(QPC ↔ UTC 1회 매핑)
  input/        Raw Input (키보드, 마우스)
  video/        WGC 캡처 + HW 인코딩, 프레임 테이블
  audio/        WASAPI loopback, 블록별 QPC
  frametime/    ETW Present 추적
  probe/        하드웨어·디스플레이·오디오·OS 입력 설정 스냅샷
  adapter-api/  GameAdapter trait + GenericAdapter
  writer/       MCAP, MKV sink
app/            CLI
tools/          verify.py
```

## 5. 실행 흐름

```
walnut-recorder record --exe Game.exe [--dpi 800] [--note "fov=103"] [--out D:\rec]
```

1. **시작**: 지정한 exe의 창을 찾는다. probe 스냅샷 → `setup.json`.
2. **녹화**: 모든 스레드 가동. 대상 창이 포커스를 잃으면 입력 기록을 멈추고 `focus` 이벤트를 남긴다 (다른 앱 입력이 섞이지 않게).
3. **분할**: 30분마다 청크를 나눈다 (키프레임 경계).
4. **종료**: 대상 프로세스 종료, Ctrl+C, 또는 전역 단축키. `meta.json`에 요약을 쓴다.
5. **검증**: `tools/verify.py`로 드롭 수, 타임스탬프 단조성, 프레임 테이블과 영상 길이, 오디오 끊김을 확인한다.

## 6. 출력 포맷

```
session_<timestamp>/
  setup.json            환경 스냅샷 (필드마다 source: probe | user)
  meta.json             exe, 창 제목, 시작·종료, 포커스 유지 시간, 사용자 메모
  recording_000.mkv     영상(HW 인코딩) + 오디오(FLAC, 엔드포인트 채널 수), fragmented
  events_000.mcap       아래 토픽
```

**MCAP 토픽 (모두 `t_qpc` 포함)**

| 토픽 | 내용 |
|---|---|
| `/input/key` | vkey, scancode, down/up, 장치 id |
| `/input/mouse_button` | button, down/up |
| `/input/mouse_move` | dx, dy (raw counts) |
| `/input/wheel` | delta, 수평·수직 |
| `/video/frame` | frame_idx, capture_qpc, pts, 인코딩 크기 |
| `/audio/block` | 첫 샘플 QPC, 샘플 수, 플래그(끊김·무음) |
| `/game/present` | present_qpc, 이전 Present와의 간격, 드롭 여부, present mode |
| `/system/focus` | 포커스 획득·상실, 창 rect |
| `/system/drops` | 링버퍼 오버플로 카운트 |
| `/game/event` | Adapter 이벤트 (MVP에서는 비어 있음) |

## 7. Game Adapter (인터페이스만)

```rust
trait GameAdapter {
    fn id(&self) -> &str;
    fn matches(&self, proc: &ProcessInfo) -> bool;
    fn read_settings(&self) -> Option<GameSettings>;          // FOV, 감도, 키 바인딩…
    fn poll(&mut self, now_qpc: u64, out: &mut EventSink);    // 킬, 맵, 라운드…
    fn summarize(&self) -> GameSummary;
}
```

MVP에는 GenericAdapter(아무것도 안 하는 기본 구현)만 넣는다. 게임별 구현은 MVP 이후에 하나씩 추가한다.

## 8. 품질 지표

| 지표 | 목표 (초안) | 측정 방법 |
|---|---|---|
| 입력 ↔ 프레임 정렬 오차 | 1프레임 이내 | 클릭 → 화면 변화 캘리브레이션 장면 |
| 오디오 ↔ 프레임 정렬 오차 | 10 ms 이내 | 소리와 화면이 동시에 나는 장면 (총소리 + 총구 화염) |
| 입력 이벤트 손실 | 0 (8 kHz 마우스 포함) | 드롭 카운트, 폴링레이트 대비 이벤트 수 |
| 녹화로 인한 게임 FPS 저하 | < 3% | 녹화 on/off 비교 (ETW) |
| 녹화 프레임 드롭 | < 0.1% | 프레임 테이블 |

## 9. 마일스톤

| 단계 | 범위 | 완료 기준 |
|---|---|---|
| **M0 스파이크** | Raw Input, WGC, WASAPI 서라운드 loopback, ETW Present를 각각 따로 검증 | 4개 스트림이 같은 QPC 축에 찍히는 것을 그래프로 확인. 7.1 엔드포인트에서 8채널 수신 확인 |
| **M1 Generic Core** | 전체 파이프라인, setup/meta/MCAP/MKV, 청크 분할, CLI | 임의 게임 30분 녹화 후 verify.py 통과 |
| **M2 검증** | 캘리브레이션, 오버헤드 측정 | 8장 지표 측정치 확보 |

게임별 Adapter는 M2 이후 필요할 때 추가한다.

## 10. 결정 사항 기록

| 항목 | 결정 |
|---|---|
| 녹화 주체 | 내부 테스터 (동의·개인정보·업로드 없음) |
| 게임패드 | 제외 |
| 영상 | 원본 해상도, 최소 120 fps 목표, HEVC HW 인코딩, CQP, 1초 GOP, B-frame 없음, VFR (§4.4) |
| 오디오 | 엔드포인트가 서라운드면 서라운드, 아니면 스테레오. 48 kHz, FLAC, 프레임 단위 정렬은 후처리 (§4.3, §4.5) |

## 11. M0에서 확인할 것

- 전체화면 독점 모드 게임에서 WGC 캡처가 되는지
- GPU별 HEVC 인코더가 원본 해상도·120 fps 이상을 감당하는지, 시간당 용량
- 5.1/7.1 엔드포인트에서 6/8채널이 실제로 들어오는지, 스테레오 환경에서 자동으로 2채널이 되는지
- ETW Present 추적에 필요한 권한
