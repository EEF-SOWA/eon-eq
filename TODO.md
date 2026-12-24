# Next Optimization & Verification Notes

Baseline measured on `5b44756` (`dist/CamillaTap.app` rebuilt & signed):
- `camillatap` (window visible): 1.0–1.6% CPU, 51–54 MB footprint (peak 55 MB), ~183–254 CSW/s, 0–2.5 IDLEW/s
- `camillatap` (`--background` / hidden): 0.3% CPU, 28 MB footprint, ~18–25 CSW/s, ~0.5 IDLEW/s
- `camilladsp`: 1.0–1.8% CPU, 13–14 MB footprint, `camilladsp.log` 0 bytes

## Follow-up for next session
- [ ] **Check long-run malloc growth**: visible footprint drifted from 51 MB to 53 MB between 0:17 and 2:19 uptime (mostly `MALLOC_*`). Run a 30–60 min `footprint` / `leaks` check to confirm whether it plateaus (warm-up) or leaks.
- [ ] **Reduce visible-window GPU memory (~23 MB)**: `IOSurface` (~15 MB) + `IOAccelerator` (~8 MB) account for most of the visible footprint (`28 MB` hidden vs `51–54 MB` visible). Investigate releasing or shrinking wgpu/Metal drawables when hidden, or tuning `egui-wgpu` surface/texture allocations.
- [ ] **Benchmark under active music playback**: measure `camillatap` + `camilladsp` CPU while real audio is playing with the Full EQ window + Spectrum Analyzer animating at 30 fps.
- [ ] **Manual UX checks**: verify audio quality by ear, popover mode behavior, and the tray menu's Quit item (plus re-clicking the active preset checkmark).
