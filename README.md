# EON EQ

**한국어** | [English](README.en.md)

<p align="center"><img src="assets/screenshots/editor.png" width="860" alt="EON EQ 편집 화면: 실시간 스펙트럼 위의 응답 곡선, 8개 밴드, 입출력 미터"></p>

## 다운로드

**[최신 릴리스 받기](https://github.com/EEF-SOWA/eon-eq/releases/latest)**

- **macOS 14.2 이상**(Apple silicon 전용): `EON-EQ-macOS.zip`을 받아 `EON EQ.app`을 `/Applications/`로 옮기세요. Windows 버전은 없습니다.
- 터미널 한 줄 설치와 선택 사항인 저지연 드라이버는 [설치](#설치)를 참고하세요.

Apple 공증을 받지 않은 앱이라 처음 실행할 때 차단됩니다. **시스템 설정 › 개인정보 보호 및 보안 › 그래도 열기**에서 허용하세요.

macOS 14.2 이상에서 동작하는 시스템 전역 8밴드 파라메트릭 EQ 메뉴 바 앱입니다. Rust로 작성되었으며 macOS Core Audio Process Tap을 사용해 BlackHole 같은 별도 루프백 드라이버 없이 바로 동작합니다. 더 낮은 지연이 필요하면 내장 Core Audio HAL 드라이버(`EON EQ.driver`)를 선택 설치할 수 있습니다.

```text
시스템 오디오 → Core Audio Process Tap 또는 EON EQ.driver
             → 프리앰프 + 8밴드 PEQ + 0.5 ms S-커브 룩어헤드 피크 리미터
             → DAC / 스피커
```

DSP 신호 처리는 오디오 콜백 내부에서 힙 할당·락·시스템 콜 없이 직접 실행되며, [CamillaDSP](https://github.com/HEnquist/camilladsp) v5와 샘플 단위 비교 검증을 거쳤습니다(리미터 비활성 시 오차 −150 dB 이하).

## 주요 기능

- **8밴드 파라메트릭 EQ**: Peak, Low shelf, High shelf, Low pass, High pass 필터 지원 (`10 Hz`–나이퀴스트, `−24` ~ `+12 dB`, `Q 0.1–20.0`).
- **Auto preamp 및 음량 매칭 A/B 바이패스**: Auto preamp가 부스트로 인한 클리핑을 자동 보정하며, Bypass는 EQ 밴드만 끄고 프리앰프는 유지해 동일한 음량으로 A/B 비교할 수 있습니다.
- **0.5 ms S-커브 피크 리미터**: 부드러운 룩어헤드 리미팅(`−0.1 dBFS` 상한)을 제공하며, 오디오 경로를 끊거나 음소거(Mute) 중 소리가 새어 나오지 않게 실시간으로 켜고 끌 수 있습니다. 리미터를 끄면 룩어헤드 지연이 0프레임으로 우회됩니다(`0 dBFS` 초과 신호는 클리핑).
- **실시간 스펙트럼 애널라이저**: EQ 응답 곡선 뒤에 적용 전(채움)·적용 후(선) 스펙트럼을 표시합니다(`4.5 dB/옥타브` 틸트, `90 dB` 스케일).
- **프리셋, EqAPO 입출력 및 실행 취소**: 프리셋 저장/불러오기, Equalizer APO 텍스트 복사·가져오기(`More › Copy as EqAPO` / `Import`), 최대 100단계 실행 취소/다시 실행(`Cmd+Z`, `Shift+Cmd+Z`)을 지원합니다.
- **출력 장치·샘플레이트 자동 추적**: macOS 기본 출력 장치 변경을 2초 주기로 추적하고, 하드웨어 샘플레이트 변경에 자동 대응합니다. USB DAC 분리·재연결이나 잠자기 해제 후에도 자동 복구됩니다.
- **통화 앱 자동 제외**: FaceTime, Zoom, Discord, Teams, Slack, WhatsApp, Telegram, 카카오톡 및 헬퍼 프로세스를 기본 제외해 에코 캔슬링이 정상 유지됩니다.

## 화면 둘러보기

*스크린샷은 앱의 실제 UI 코드로 렌더링했으며, 설정과 레벨은 예시 값입니다.*

### 편집 화면

- **상단 바**: 엔진 상태, 출력 샘플레이트, 지연 시간(저지연 모드), 시스템 CPU·RAM, DSP 부하를 표시하며, 옆에 **Settings**, **EQ on / Bypassed**, **Start / Stop** 버튼이 있습니다.
- **그래프**: 번호가 적힌 점을 드래그해 주파수와 게인을 조절하고, 그래프 위에서 스크롤해 선택한 밴드의 Q를 바꿉니다. 주황색 선은 EQ 곡선, 점선은 프리앰프까지 반영한 곡선, 가는 색 선은 선택한 밴드만의 곡선입니다.
- **Analyzer**: 채워진 영역은 EQ 적용 전, 가는 밝은 선은 적용 후의 소리입니다.
- **밴드 조절부**: 번호를 클릭하면 밴드를 켜고 끄며, 작은 곡선을 클릭하면 필터 종류를 고릅니다. 주파수·게인·Q는 드래그하거나 더블 클릭해 직접 입력합니다.
- **출력부**: 2초 피크 홀드가 있는 피크·RMS 미터, 프리앰프(수동 또는 **Auto**), 리미터, **Mute**가 있습니다. 클리핑이 생기면 빨간색 카운터가 나타납니다.

### 메뉴 바 그래프와 설정

메뉴 바 아이콘을 왼쪽 클릭하면 EQ, Mute, 프리셋, 출력 장치, **Full EQ** 한 줄과 EQ 그래프가 열립니다. 점을 드래그해 주파수와 게인을, 스크롤로 Q를 조절합니다. Start/Stop, Troubleshooting, 종료는 우클릭 메뉴에 있습니다.

<img src="assets/screenshots/settings.png" alt="설정 창: 출력, 샘플레이트, 버퍼, 라우팅, 시작 옵션">

출력 장치, 샘플레이트, 버퍼 크기, macOS 기본 출력 따라가기, 통화 앱 제외, 저지연 모드, 시작 옵션을 설정합니다.

## 캡처 모드 및 지연 시간

| 모드 | 드라이버 필요 여부 | 대표 추가 지연 | 특징 |
|---|---|---|---|
| **저지연 모드** (드라이버 설치 시 기본 활성) | `EON EQ.driver` | 48 kHz / 버퍼 64 기준 **약 4~6 ms**, 출력 장치에 따라 다름 (리미터를 켜면 0.5 ms 추가 / 버퍼 `16–4096` 선택 가능). 현재 값은 상단 바에 표시됩니다. | 실제 출력 장치와 볼륨·음소거가 양방향 동기화되는 가상 출력. 링 버퍼 여유 공간 측정(headroom probe)과 안전한 read-advance, underrun 자동 폴백 지원. |
| **Process Tap** (기본 내장) | 불필요 | 버퍼 128 기준 **약 54 ms** | macOS 14.2+ 기본 Core Audio Process Tap 사용. 첫 번째 스트림을 처리하며 원본 재생을 소스에서 음소거함(3채널 이상은 EQ 미적용 통과). |

- **저지연 모드**에서는 EQ가 실행 중일 때만 macOS 출력 장치에 `EON EQ`가 표시됩니다. 중지·종료 또는 예기치 않은 종료 시 즉시 원래 물리 출력으로 복구되며, DAW처럼 특정 하드웨어 출력을 직접 지정한 앱은 EQ를 거치지 않습니다.
- 통화 앱이 마이크를 사용하는 동안에는 저지연 모드에서도 Process Tap으로 자동 전환해 통화 음성을 EQ에서 제외하고(시스템 오디오 녹음 권한 필요), 통화 종료 약 6초 뒤 드라이버 모드로 자동 복귀합니다. EQ 실행 중 새로 켠 통화 앱도 약 2초 이내에 감지합니다.
- `EON EQ.driver`가 설치되지 않았거나 열기에 실패하면 자동으로 Process Tap으로 폴백하며 이후 드라이버 연결을 다시 시도합니다.
- **보안 참고 (HAL 루프백)**: 드라이버의 루프백 입력(`dev.local.eoneq.loopback`)은 장치 선택 목록에서 숨겨져 있지만, Core Audio는 클라이언트 간 단일 HAL 입력 버퍼를 공유하며 입력 스트림에 Hog Mode를 강제하지 않습니다. 따라서 저지연 모드가 활성화된 동안 마이크 권한을 가진 다른 로컬 앱이 해당 UID를 직접 지정하면 시스템 오디오 녹음 권한 없이도 시스템 오디오를 읽을 수 있습니다.

## 설치

Apple Silicon Mac과 macOS 14.2 이상이 필요합니다(Intel Mac은 소스에서 빌드하세요). 터미널에 다음 한 줄을 입력합니다.

```sh
curl -fsSL https://raw.githubusercontent.com/EEF-SOWA/eon-eq/main/install.sh | sh
```

최신 릴리스를 `/Applications`에 설치하고 바로 실행합니다. 저지연 드라이버까지 함께 설치하려면:

```sh
curl -fsSL https://raw.githubusercontent.com/EEF-SOWA/eon-eq/main/install.sh | sh -s -- --driver
```

드라이버를 설치하려면 관리자 비밀번호가 필요하며, `coreaudiod`를 재시작하므로 모든 앱의 소리가 1~2초간 끊깁니다.

- **업데이트**: EON EQ를 종료하고 같은 명령을 다시 실행합니다.
- **제거**: EON EQ를 종료하고 `--driver` 자리에 `--uninstall`을 넣어 실행합니다. 앱과 드라이버가 제거되고 설정은 남습니다.
- **직접 설치**: [Releases](https://github.com/EEF-SOWA/eon-eq/releases/latest)에서 `EON-EQ-macOS.zip`을 받아 앱을 `/Applications`로 옮깁니다. Apple 공증을 받지 않은 앱이라 처음 실행할 때 macOS가 막습니다. **시스템 설정 › 개인정보 보호 및 보안 › 그래도 열기**에서 허용하세요.

### 처음 실행

1. **Grant Audio Capture…**를 클릭해 권한을 허용합니다. 그 전까지 **Start** 버튼은 비활성화됩니다.
   - 이전에 거부했다면 **시스템 설정 › 개인정보 보호 및 보안 › 화면 및 시스템 오디오 녹음 › 시스템 오디오 녹음만**에서 **EON EQ**를 켠 뒤 **Recheck**을 클릭하세요.
2. 출력 장치를 선택하고(macOS 출력도 함께 바뀝니다) **Start**를 클릭합니다.
3. 드라이버를 설치했다면 **마이크** 권한도 허용하세요. 자체 루프백 드라이버를 읽는 용도로만 사용하며 실제 마이크를 녹음하지 않습니다.

### 소스에서 빌드

Rust 툴체인과 Xcode Command Line Tools가 필요합니다.

```sh
./bundle.sh && open "dist/EON EQ.app"
./driver/build.sh && ./driver/install.sh   # 선택 사항, 제거는 ./driver/install.sh -u
```

기본은 ad-hoc 서명이라 다시 빌드할 때마다 macOS가 권한을 다시 물을 수 있습니다. 이를 피하려면 키체인 접근에서 코드 서명 인증서를 만들고 `CODESIGN_IDENTITY` 환경 변수나 `git config eoneq.codesignIdentity "<이름>"`으로 지정하세요. `./release.sh`는 릴리스용 zip을 만듭니다.

## 메뉴 바 및 조작

EON EQ는 독(Dock) 아이콘 없이 메뉴 바에만 상주합니다(`LSUIElement`).

- **아이콘 상태**: 동작 중 주황색(Amber), 바이패스 회색, 권한 미허용·중지·엔진 오류 시 빨간 점 표시.
- **미니 게이지**: 아이콘 옆 3개 막대가 시스템 CPU, 메모리, EQ DSP 부하(약 90% 이상 빨간색)를 표시합니다. 마우스를 올리거나 우클릭하면 수치와 EON EQ 자체 점유율을 확인할 수 있습니다.
- **좌클릭**: EQ/Bypass, Mute, 프리셋, 출력 장치, Full EQ와 바로 편집하는 EQ 그래프, CPU·RAM·DSP 사용량이 열립니다. `B`는 바이패스, `M`은 음소거, `Esc`는 닫기입니다.
- **우클릭**: macOS 기본 메뉴 열기(상태, 프리셋, EQ, Mute, Start/Stop, Open EQ Window, Troubleshooting, Quit).
- **유휴 상태(Idle)**: 5분 동안 소리를 내는 앱이 없으면 Mac이 잠들 수 있도록 오디오 장치를 닫습니다. 다음 소리가 나면 다시 열리며, 첫 순간은 EQ 없이 들립니다. 음소거 중에는 닫지 않습니다.
- **창 닫기 동작**: 창 닫기 버튼, `Cmd+W`, `Cmd+Q`는 창만 메뉴 바로 숨깁니다(GPU 드로어블 메모리 해제). 완전히 종료하고 직접 출력으로 되돌리려면 메뉴 바에서 **Quit EON EQ**를 선택하세요.
- **스킨**: Settings › **Skin**에서 창 색상을 고릅니다: Graphite(기본), Slate, Pine, Plum, Mono.
- **숨김 실행**: `--background` 인자 또는 설정의 **Start hidden in menu bar**로 조용히 시작할 수 있습니다. 맥북 노치에 아이콘이 가리면 `Cmd` 키를 누른 채 오른쪽으로 드래그하세요.

## 파일 위치 및 단일 인스턴스

EON EQ는 한 번에 하나의 인스턴스만 실행됩니다. 두 번째 인스턴스를 실행하면 안내 후 종료됩니다.

설정 및 락 파일 위치:

```text
~/Library/Application Support/eon-eq/
├── settings.json   # EQ 밴드, 프리셋, 버퍼 크기 및 설정
├── muted-outputs   # 경로가 닫힌 동안 앱이 대신 음소거한 출력 장치
└── tap.lock        # 단일 인스턴스 락 파일
```

`settings.json`이 손상되거나 읽을 수 없는 경우 프리셋 유실을 막기 위해 `settings.json.bad`로 백업됩니다.

## 테스트

```sh
# 앱 단위 테스트
cargo test

# 드라이버 단위 테스트 (driver/build.sh에서도 자동 실행)
(cd driver && cargo test)
```

루트 크레이트의 `#[ignore]` 테스트는 실제 Core Audio 장치를 건드리므로 EON EQ를 종료한 상태에서 수동으로만 실행하세요(일부 테스트는 터미널 앱에 오디오 캡처 권한이 필요합니다).

## 라이선스

[MIT](LICENSE)
