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

**구현함 (2026-12-24).** 처음 계획(`git show fabbcb7:TODO.md`)과 다른 점: C++ libASPL과 `camilladsp` 대신 Rust 드라이버(`driver/`)와 내장 엔진(`src/driver.rs`, `src/native.rs`)을 쓴다. heartbeat 대신 드라이버가 앱 프로세스의 종료를 감시한다. BOOM, 버퍼 128에서 앱 전체 12.1 ms(탭은 53.7 ms).

남은 확인:
- [x] 드라이버 0.1.2: 장치를 돌려받고 0.5초 뒤에 치운다(동시에 치우면 coreaudiod가 멈춘 적이 있음). `kill -9` 뒤 재실행 20회, 종료 6회, 출력 전환, 레이트 변경, 저지연 끄고 켜기 3회 모두 소리 나고 `already registered` 0건
- [x] 며칠 써 보고 문제없으면 `camilladsp` 엔진 제거(`src/engine.rs`의 제어 코드, `src/engine_check.rs`, `tungstenite`, 설정 파일 생성)
- [x] 드라이버 reader pid 필터 실측 (2026-12-26, macOS 15.8.3): `AudioServerPlugIn`의 `ReadInput`과 `ProcessInput` 모두 `coreaudiod` 공유 입력 링버퍼에 기록돼서 클라이언트 ID별 무음 처리를 해도 외부 앱으로 ~50%가 새고 동시에 EON EQ 소리에 무음 구멍이 뚫림. `StartIO`는 첫 클라이언트에만 호출되고, `kAudioDevicePropertyHogMode`는 입력 스트림 `AudioDeviceStart`를 막지 않음. `hidn=1` 유지 + `README.md`에 한계 문서화로 정리.
- [ ] 1시간 재생, 잠자기 복귀, 블루투스, BOOM 케이블 뽑기, 영상 싱크, 통화 에코
- [x] 저지연 모드의 통화 앱 제외: 통화 앱이 마이크를 쓰는 동안만 탭으로 바꾸고, 끝나면 약 6초 뒤 드라이버로 돌아온다
