# Next Optimization & Verification Notes

Baseline measured on `5b44756` (`dist/CamillaTap.app` rebuilt & signed):
- `camillatap` (window visible): 1.0–1.6% CPU, 51–54 MB footprint (peak 55 MB), ~183–254 CSW/s, 0–2.5 IDLEW/s
- `camillatap` (`--background` / hidden): 0.3% CPU, 28 MB footprint, ~18–25 CSW/s, ~0.5 IDLEW/s

## Follow-up for next session
- [ ] **Check long-run malloc growth**: visible footprint drifted from 51 MB to 53 MB between 0:17 and 2:19 uptime (mostly `MALLOC_*`). Run a 30–60 min `footprint` / `leaks` check to confirm whether it plateaus (warm-up) or leaks.
- [ ] **Reduce visible-window GPU memory (~23 MB)**: `IOSurface` (~15 MB) + `IOAccelerator` (~8 MB) account for most of the visible footprint (`28 MB` hidden vs `51–54 MB` visible). Investigate releasing or shrinking wgpu/Metal drawables when hidden, or tuning `egui-wgpu` surface/texture allocations.
- [ ] **Benchmark under active music playback**: measure `eon-eq` CPU while real audio is playing with the Full EQ window + Spectrum Analyzer animating at 30 fps.
- [ ] **Manual UX checks**: verify audio quality by ear, popover mode behavior, and the tray menu's Quit item (plus re-clicking the active preset checkmark).

## 가상 출력 드라이버

**구현함 (2026-12-24).** 아래 계획과 다른 점: C++ libASPL과 `camilladsp` 대신 Rust 드라이버(`driver/`)와 내장 엔진(`src/driver.rs`, `src/native.rs`)을 쓴다. heartbeat 대신 드라이버가 앱 프로세스의 종료를 감시한다. BOOM, 버퍼 128에서 앱 전체 12.1 ms(탭은 53.7 ms).

남은 확인:
- [x] 드라이버 0.1.2: 장치를 돌려받고 0.5초 뒤에 치운다(동시에 치우면 coreaudiod가 멈춘 적이 있음). `kill -9` 뒤 재실행 20회, 종료 6회, 출력 전환, 레이트 변경, 저지연 끄고 켜기 3회 모두 소리 나고 `already registered` 0건
- [x] 며칠 써 보고 문제없으면 `camilladsp` 엔진 제거(`src/engine.rs`의 제어 코드, `src/engine_check.rs`, `tungstenite`, 설정 파일 생성)
- [x] 드라이버 reader pid 필터 실측 (2026-12-26, macOS 15.8.3): `AudioServerPlugIn`의 `ReadInput`과 `ProcessInput` 모두 `coreaudiod` 공유 입력 링버퍼에 기록돼서 클라이언트 ID별 무음 처리를 해도 외부 앱으로 ~50%가 새고 동시에 EON EQ 소리에 무음 구멍이 뚫림. `StartIO`는 첫 클라이언트에만 호출되고, `kAudioDevicePropertyHogMode`는 입력 스트림 `AudioDeviceStart`를 막지 않음. `hidn=1` 유지 + `README.md`에 한계 문서화로 정리.
- [ ] 1시간 재생, 잠자기 복귀, 블루투스, BOOM 케이블 뽑기, 영상 싱크, 통화 에코
- [x] 저지연 모드의 통화 앱 제외: 통화 앱이 마이크를 쓰는 동안만 탭으로 바꾸고, 끝나면 약 6초 뒤 드라이버로 돌아온다

### 처음 계획 (기록용)

- 탭 경로는 macOS 15.8.3에서 바닥이 약 50 ms라 CamillaTap이 62-64 ms다. 탭 대신 우리 AudioServerPlugIn 루프백 장치를 `camilladsp` 입력으로 쓰는 "driver 모드"를 탭 모드 옆에 추가한다.
- 드라이버를 쓰기 전에 Phase 0에서 둘을 확인한다. 순정 BlackHole 2ch 경로가 32 ms 이하인지, `Camilla Easy Local` 서명 플러그인이 이 Mac에서 로드되는지. 하나라도 실패하면 중단한다.
- 베이스는 libASPL(MIT, C++17)을 권한다. EQ는 지금처럼 `camilladsp`가 하고 드라이버는 루프백만 한다. 드라이버 안 DSP는 측정값이 없어서 뺀다.

```
앱들 ─▶ [CamillaTap Out] (가상 장치, macOS 기본 출력, 앱이 살아 있을 때만 존재)
            │ 타임스탬프 링 (드라이버 추가 지연 0)
            ▼
        camilladsp (입력 = 같은 장치의 input) ─▶ 실제 장치 (s.playback)
앱/엔진 죽음 ─▶ heartbeat 끊김 ─▶ 장치 사라짐 ─▶ macOS가 실제 장치로 복귀 (EQ 없는 소리)
```

### 배경
- 예전에 드라이버를 뺀 이유(`CamillaDSP2/ROADMAP.md` Phase 5): BlackHole 포크는 "이름만 바뀌고 설치와 sudo가 그대로"였고, 탭은 기본 출력이 DAC에 남아 전환·복구·볼륨 고정 코드가 필요 없었다. 그때는 탭 바닥 50 ms를 몰랐다.
- 기대 지연(미확인 추정): 엔진 몫 약 8 ms + 입출력 IO 주기 = 10-25 ms. 외부 측정은 BlackHole 25-28 ms(버퍼 256), SoundSource 20-30 ms.
- 지금 이 Mac: `/Library/Audio/Plug-Ins/HAL/` 폴더 자체가 없고, SIP 켜짐, Xcode와 cmake 있음(확인함).

### 베이스 비교
| 안 | 라이선스 | 장점 | 문제 |
|---|---|---|---|
| **libASPL** (권장) | MIT | HAL 프로퍼티 처리, 볼륨/뮤트, custom property, RT-safe IO 규칙 제공 | C++. 릴리스 태그가 없어 커밋 고정 필요. 루프백 예제 없음(링은 직접 작성). clock source/selector control 미지원 |
| BlackHole 이름 바꿔 빌드 | GPL-3.0 | 코드 0줄 (`kDriver_Name`, `kPlugIn_BundleID` 등 빌드 상수) | README가 비-GPL 앱은 별도 라이선스를 받으라고 함. 공개 MIT 저장소에 못 넣음. 아래 heartbeat·reader 제한·지연 신고는 GPL 코드 수정이 됨 |
| Rust 직접 / `tympan-aspl` | MIT/Apache | Rust 기본 원칙에 맞음 | 직접 쓰면 COM vtable과 프로퍼티 프로토콜 전부 unsafe. `tympan-aspl`은 0.1.0, 실기기 IO 미검증, 볼륨·런타임 rate 변경 언급 없음 |

libASPL을 고른 이유: 필요한 건 장치 1개에 스트림 2개짜리 글루 코드라 가장 작다. BlackHole은 Phase 0 측정용 순정 바이너리로만 쓰고 코드는 저장소에 안 넣는다.

### 설계 결정
- **무음 방지**: 앱이 1초마다 heartbeat(custom property)를 쓴다. 3초 끊기면 드라이버의 non-RT 타이머가 장치를 내린다. 재부팅 직후에도 장치가 없으니 무음이 없다. 기본 출력이 사라질 때 macOS가 어느 장치로 가는지는 미확인. Stop/Quit은 먼저 실제 장치로 기본 출력을 돌린 뒤 heartbeat를 멈춘다(`restore_target_on_quit` 포팅).
- **볼륨 키**: 우리 장치의 볼륨/뮤트는 값만 갖고 오디오에 곱하지 않는다. 앱이 변화를 듣고 실제 장치에 그대로 쓴다. 그래서 장치가 사라져도 음량이 안 뛴다. CamillaDSP2의 `pin_plan`/`pin_output_volume`/`volume_pin_due`는 안 가져온다. 실제 장치를 100%로 남겨서 fallback 때 소리가 커진다. 볼륨이 없는 DAC는 camilladsp `SetVolume`으로 건다.
- **출력 따라가기**: `is_virtual`에 우리 장치를 추가한다. 사용자가 다른 실제 장치를 고르거나 AirPods가 붙어 기본 출력이 바뀌면 `follow_output_update`로 `s.playback`을 갱신하고 기본 출력을 다시 우리 장치로 돌린다(CamillaDSP2 `8e03097`). playback 장치가 뽑히면 우리 장치를 내려 macOS가 고른 장치를 받아들인 뒤 다시 잡는다.
- **샘플레이트**: 우리 장치 rate는 항상 실제 장치 rate를 따른다. driver 모드에서는 `follow_output_update`의 `default_rate`에 `audio::device_sample_rate(&s.playback)`을 넣고, 바뀌면 우리 장치 `nsrt`도 맞춘다. 누가 우리 장치 rate를 바꾸면 되돌린다.
- **클럭**: 처음엔 지금 config 그대로 간다(`enable_rate_adjust` + `AsyncSinc Fast`, +1.3 ms). 리샘플러 없는 pitch control 방식(CamillaDSP2 ADR-1, `eq.rs` `adjust_period`)은 libASPL에 control을 손으로 추가해야 한다. camilladsp v5가 장치의 무엇을 검사하는지도 미확인이라 측정 뒤로 미룬다.
- **통화 앱**: driver 모드에서는 제외가 안 된다. 기본 출력으로 나가는 앱은 전부 EQ를 거치고 `exclude_call_apps`는 탭 모드 전용이 된다. Zoom, Discord, Teams는 앱 설정에서 스피커를 실제 장치로 고르면 빠지고 FaceTime은 못 뺀다. 에코 제거 영향은 미확인이라 Phase 4에서 본다.
- **분석기**: `SpectrumIo`(비뮤트 private 탭)를 그대로 쓴다. `OwnedTap`에서 꺼내 두 모드가 같이 쓰게만 한다. Audio Capture 권한은 분석기에만 필요해지고 driver 모드 자체는 마이크 권한을 쓴다.
- **피드백**: `filter_playback_devices`에서 우리 장치를 뺀다. apply 전에 playback이 우리 UID거나 우리를 sub-device로 가진 aggregate면 거부한다. 리미터 기본 켜짐은 유지한다.
- **지연 신고**: 한다. 플레이어는 기본 출력 장치가 신고한 지연으로 영상을 맞춘다(소스 확인됨). 0으로 두면 블루투스 보정(150 ms 안팎)까지 사라져 탭 모드보다 나빠진다. 값은 실제 장치 `ltnc`+`saft`+스트림 `ltnc`에 엔진 몫(chunksize + target_level + 리샘플러 + 리미터 1 ms)을 더한다. 플레이어가 실제로 맞추는지는 추론이라 Phase 4에서 확인한다.
- **보안**: 장치는 EQ가 도는 동안만 있다. input은 heartbeat가 알려준 `camilladsp` pid에만 실제 소리를 주고 나머지는 무음이다. 기본 입력 장치로는 못 고르게 한다. 같은 사용자 권한의 악성 앱이 property를 흉내 낼 수 있으니 완전한 경계는 아니다. 상시 마이크 표시등이 뜨는지는 미확인.
- **RT/sandbox**: IO 콜백에서 할당, 락, 로그, syscall을 안 쓴다(고정 링에 memcpy만). 플러그인은 파일, 네트워크, mach service를 안 쓰고 앱과는 HAL property로만 통신한다.

### Phase 0: 게이트 (드라이버 코드 0줄)
- [ ] 교차상관 측정 도구가 두 저장소에 없다(grep 확인). `src/tap.rs`에 `#[ignore]` 테스트로 다시 만든다: 원본 탭과 camilladsp 탭을 한 private aggregate에 넣고 IOProc 1개로 2초 녹음. 지금 탭 모드에서 62-64 ms가 재현돼야 합격.
- [ ] (사용자, 관리자 암호) `brew install blackhole-2ch`. `sudo killall coreaudiod`가 되는지, 재부팅이 필요한지 기록한다(출처가 엇갈림).
- [ ] **A 게이트**: 앱을 끄고 macOS 출력을 BlackHole 2ch로 둔다. CLI `camilladsp` v5에 Export한 `camillatap.yml`의 capture만 `BlackHole 2ch`로 바꿔 Buffer 128로 3회 측정하고 10분 재생한다. Buffer 64 값도 기록한다.
  - **go**: 추가 지연 32 ms 이하(지금의 절반)이고 underrun 0. **no-go**: 그 밖. BlackHole을 지우고 이 계획을 닫는다.
- [ ] **B 게이트**: libASPL을 저장소 밖에 받아 `make examples CODESIGN_ID="Camilla Easy Local"`, `sudo ./examples/install.sh`, coreaudiod 재시작. `system_profiler SPAudioDataType`에 예제 장치가 보이고 `log show`에 AMFI/서명 거부가 없으면 통과. 실패하면 ad-hoc 결과도 기록한다.
- [ ] 정리: `install.sh -u`, `brew uninstall blackhole-2ch`.
- 완료 조건: research 노트에 숫자, 로그, go/no-go 한 줄. 파일: `src/tap.rs`(테스트만), `~/dev/research/2026-12-24-macos-system-eq-latency.md`.

### Phase 1: 드라이버 (`driver/` 신규)
- [ ] 스파이크: libASPL에서 런타임 `AddDevice`/`RemoveDevice`, custom property setter, `OnReadClientInput`의 client pid가 되는지 확인(미확인). 안 되면 여기서 설계를 고친다.
- [ ] `driver/Driver.cpp`, `CMakeLists.txt`(libASPL 커밋 고정), `Info.plist`: 장치 `CamillaTap Out`(가칭), UID `dev.local.camillatap.out`, 2ch Float32, 44.1-192 kHz, 출력/입력 스트림 각 1개, 볼륨/뮤트 control. 시작 상태는 장치 없음.
- [ ] 루프백: `OnWriteMixedOutput`이 타임스탬프 위치로 65536 프레임 링에 쓰고 `OnReadClientInput`이 같은 위치에서 읽는다(BlackHole 방식). 출력이 멈추면 무음.
- [ ] property: `heartbeat`(reader pid 포함), `latency`. heartbeat 타이머, reader pid 필터.
- [ ] `driver/build.sh`: 빌드, `xattr -cr`, `codesign --force --sign "Camilla Easy Local"`, `--verify --strict`.
- 완료 조건: 손으로 heartbeat를 보내면 장치가 뜨고 CLI `camilladsp`로 소리가 통과한다. 끊으면 3초 안에 장치가 사라지고 실제 장치로 소리가 이어진다. 링 TSan 테스트 통과. `log stream`에 sandbox deny 없음.

### Phase 2: 앱 연결
- [ ] `src/driver.rs` 신규: UID/이름 상수, 로드 여부, heartbeat, rate/latency 쓰기, 볼륨 listener(`tap::watch_default_output` 패턴).
- [ ] `src/eq.rs`: `Settings.input`(`tap` 기본, `driver`). `build_config_with_io`의 capture 이름을 모드에 따라 고른다.
- [ ] `src/engine.rs`: `Applier::apply_tapped` 옆에 `apply_driver`(탭 생성과 Audio Capture 검사 없음). `OwnedTap`을 입력 enum으로 바꾸고 `sync_spectrum`은 공용. `run` 루프가 heartbeat를 보내고 `Cmd::Stop`과 `Engine::drop`에서 끊는다. `filter_playback_devices` 수정.
- [ ] `src/audio.rs`: `git show 4b8afcf:src/audio.rs`에서 `restore_target_on_quit`, `output_matches_capture`, `settable_volume_elements`, `volume_address`, `output_volume`, `set_output_volume`을 가져온다.
- [ ] `src/main.rs`: `start`/`stop`/`quit`의 전환·복구(CamillaDSP2 `switch_output`, `quit` 참고), `is_virtual`, `follow_output_update` 호출부, `pick_output`(driver 모드에선 기본 출력을 안 바꿈), 모드 토글 UI. 장치가 없으면 토글을 끄고 탭 모드로 돈다.
- 완료 조건: `cargo test` 통과(전환, 복구, follow, 피드백 거부 단위 테스트 추가). 수동 확인: Start 뒤 소리가 EQ를 거친다. 볼륨 키가 실제 장치 볼륨을 움직인다. Quit이나 `kill -9`(앱만, 앱+엔진) 뒤 3초 안에 EQ 없는 소리가 나고 음량이 안 뛴다. 드라이버가 없을 땐 지금과 똑같이 동작한다.

### Phase 3: 설치, 업그레이드, 제거, 복구
- [ ] `driver/install.sh`: 사용자가 직접 실행한다(앱은 권한 상승을 안 함). 기존 번들을 지우고 새로 복사한다. 덮어쓰기와 확장 속성 문제가 macOS 26에서 각 1건 보고됐다. `root:wheel`, 서명 재검증, coreaudiod 재시작.
- [ ] `driver/uninstall.sh`: 기본 출력을 실제 장치로 돌리고 `/Library/Audio/Plug-Ins/HAL/CamillaTap.driver`를 지운 뒤 재시작.
- [ ] 앱이 설치된 번들의 `CFBundleVersion`을 읽어 다르면 "install.sh를 다시 실행" 안내만 띄운다.
- [ ] `README.md`, `src/help.rs`에 비상 복구 순서: 1) 제어 센터에서 실제 출력 선택 2) 앱 Quit 3) `uninstall.sh` 4) 그래도 안 되면 번들을 지우고 재부팅.
- [ ] `bundle.sh`: 드라이버는 선택 빌드. 없어도 앱 빌드는 그대로.
- 완료 조건: 설치 → 업그레이드 → 제거를 한 번씩 돌리고 매번 `system_profiler`로 장치 유무와 소리를 확인한다.

### Phase 4: 검증
- [ ] Phase 0 도구로 driver 모드 지연 측정(Buffer 128/64, 내장 스피커와 블루투스), 1시간 재생 underrun 0.
- [ ] 영상 싱크: Chrome과 mpv에서 지연 신고 켬/끔 비교(블루투스 포함).
- [ ] FaceTime/Zoom 통화 에코, 잠자기 복귀, 장치 탈착, rate 변경, 재부팅 직후 소리.
- 완료 조건: `README.md`에 두 모드의 실측 지연과 알려진 한계를 적는다. 탭 모드 테스트는 전부 그대로 통과.

### 대안
- macOS 업그레이드: 26.6에서 장치 바인딩 탭이 4.5 ms였다(USB, 64 프레임, 외부 측정. 내장 스피커 실측 없음). 올리면 드라이버가 필요 없을 수 있다.
- Buffer 64: 탭 모드에서 62.4 → 55.7 ms. 설정만 바꾸면 되지만 장시간 안정성은 미확인.

### 사용자만 정할 수 있는 것
1. Phase 0에서 관리자 암호로 BlackHole 2ch와 예제 드라이버를 설치해도 되는지.
2. go 기준 32 ms가 맞는지.
3. B 게이트가 실패하면 Apple Developer 유료 계정을 쓸지, 여기서 접을지.
4. 드라이버만 C++(libASPL)로 가도 되는지, Rust를 고집해 `tympan-aspl` 스파이크부터 할지.
5. 드라이버 전에 macOS 26 업그레이드를 먼저 시험할지.
6. driver 모드에서 통화 앱이 EQ를 거쳐도 되는지. 안 되면 "통화 중엔 탭 모드로 전환"을 추가 작업으로 넣는다.
7. 기본 모드: 탭 기본에 driver 선택(권장)인지, 설치돼 있으면 driver 기본인지.
8. 장치 이름(`CamillaTap Out`은 가칭).

근거: `~/dev/research/2026-12-24-macos-system-eq-latency.md`. 계획 작성: Fable, 2026-12-24.
