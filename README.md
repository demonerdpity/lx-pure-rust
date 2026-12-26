# 轻雪音乐 (LX Pure Rust + GPUI)

Native Rust + GPUI rewrite of `lx-pure-desktop`, reusing the verified C11 native engines (`lxaudio.dll`, `lxmedia.dll`, `lxsandbox.dll`) for gapless audio, pro Dattorro ear-monitor DSP, real-time ±6 semitone pitch shift, and QuickJS custom music sources.

## Milestones
1. **Batch 1 — Foundation & Shell UI**: GPUI + `gpui-component` Obsidian/Light shell, frameless Windows titlebar, full sidebar navigation, floating player bar, and verified Rust FFI bindings (`lxaudio.dll` / `lxkaraoke` / `lxsandbox.dll` / `lxmedia.dll`).
2. **Batch 2 — Local Library, Playback & Immersive Full Player**: Local folder scanning, tag/cover reader, persistent storage, real gapless playback & queue, pre-blurred ambient full-screen player with synced lyrics.
3. **Batch 3 — Online Sources, Search, Discovery & Batch Download**: QuickJS custom source runtime, NetEase/QQ/Kuwo catalog search, discovery charts, online lyrics, multi-select batch download with quality fallback.
4. **Batch 4 — System Integration & Sync**: Win32 close-to-tray low-memory mode, SMTC media controls, global hotkeys with live recorder, LX Sync, auto-updater.
5. **Batch 5 — Desktop Karaoke Suite**: `pymss` GPU warm daemon + ONNX fallback + cloud sync, Karaoke FIFO playlist queue, 120Hz native GPUI pitch canvas + scoring + click-to-rerecord + pro ear-monitor DSP + real-time ±6 semitone shift + review & WAV export.
