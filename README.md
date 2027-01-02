# Sona

Native Rust + GPUI music player, reusing the verified C11 native engines (`lxaudio.dll`, `lxmedia.dll`, `lxsandbox.dll`) for gapless audio, pro Dattorro ear-monitor DSP, real-time ±6 semitone pitch shift, and QuickJS custom music sources.

## Milestones
1. **Batch 1 — Foundation & Shell UI**: GPUI + `gpui-component` Obsidian/Light shell, frameless Windows titlebar, full sidebar navigation, floating player bar, and verified Rust FFI bindings (`lxaudio.dll` / `lxkaraoke` / `lxsandbox.dll` / `lxmedia.dll`).
2. **Batch 2 — Local Library, Playback & Immersive Full Player**: Local folder scanning, tag/cover reader, persistent storage, real gapless playback & queue, pre-blurred ambient full-screen player with synced lyrics.
3. **Batch 3 — Online Sources, Search, Discovery & Batch Download**: QuickJS custom source runtime, NetEase/QQ/Kuwo catalog search, discovery charts, online lyrics, multi-select batch download with quality fallback.
4. **Batch 4 — System Integration & Sync**: Win32 close-to-tray low-memory mode, SMTC media controls, global hotkeys with live recorder, LX Sync, Rust-only updater (dedicated `demonerdpity/lx-pure-rust` channel active).
5. **Batch 5 — Desktop Karaoke Suite**: `pymss` GPU warm daemon + ONNX fallback + cloud sync, Karaoke FIFO playlist queue, frame-driven native GPUI pitch canvas + scoring + click-to-rerecord + pro ear-monitor DSP + real-time ±6 semitone shift + review & WAV export.

## 第六批 · Windows x64 本地体验

运行 sona.exe。保留同目录的 lxaudio.dll、lxmedia.dll、lxsandbox.dll、assets、models 和 python。需要 Windows x64、可用的图形驱动和 VC++ x64 运行库。此为本机测试目录，不是发行包；权重和运行时不提交。

默认本机 AI。设置里可关闭 pymss GPU 强制使用 CPU，或重新探测。GPU 需另备装有 CUDA、pymss 和所选权重的选装包；缺失或分离失败时改用本机 Inst_Main。两种本地 AI 路径都需 CREPE Small v5。极速模式是独立的非 AI 中侧声道分离。只有明确选择并配置云端才能上传原曲；本机分轨自动上传是另一个独立开关，默认关闭。在线曲目要先完整缓存才播放。Rust 独立发布通道 `demonerdpity/lx-pure-rust` 已启用，设置页可检查更新、校验 SHA-256 并启动安装程序。

本机体验包内含 Python 3.13、NumPy 2.5.5、onnxruntime 1.32.0。自行构建时可用进程环境变量 LX_ONNX_PYTHON 指定 Python 可执行文件，LX_ONNX_MODELS 指定含 Inst_Main.onnx、crepe_small.onnx 的目录。默认在程序旁查找 python/python.exe（否则用 PATH 的 python）及 models。算法来自本地 karaoke-server 的 separator.py 与 pitch.py，无模型下载和 YIN 替代。

离线检查（在体验目录运行 PowerShell）：

~~~powershell
.\python\python.exe -B assets/smoke_onnx.py models
$p = Start-Process .\sona.exe -ArgumentList '--smoke-local-onnx' -Wait -PassThru -WindowStyle Hidden
$p.ExitCode
~~~

第二项退出码 0 表示合成 WAV 解码、两次 CPU 推理、重生成切换、失败后保留旧缓存及无源命中都通过。检查在界面与用户数据初始化前执行，不需要麦克风或网络。

## Windows 安装包

使用 Inno Setup 6.7+ 构建 `dist\Sona-<版本>-Setup.exe`（默认从 `target\experience6` 打包离线 ONNX/CREPE 运行时，可用 `-NoBundledAi` 跳过，或用 `-RuntimeDir` 指定来源目录）：

~~~powershell
powershell -ExecutionPolicy Bypass -File tools/installer/build-setup.ps1
~~~

## 品牌资源

`docs/brand/` 归档了品牌图标设计概念图（`icon-concepts-v1.png`、`icon-concepts-v2.png`）与 A9 深浅双版对比图（`sona-a9-dark-light.png`）；可供发布的成品图标与 SVG 源文件位于 `assets/brand/`。
