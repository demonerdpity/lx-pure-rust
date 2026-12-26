from __future__ import annotations

# Offline adaptation of lx-pure-karaoke-server app/{pitch,separator}.py.
import sys
import onnxruntime as ort
import json
import os
from pathlib import Path

import numpy as np

PITCH_VERSION = 5
OCTAVE_WINDOW = 4
OCTAVE_MIN_NEIGHBORS = 3
MEDIAN_WINDOW = 7
CREPE_MEDIAN_WINDOW = 5
NOTE_BAND = 0.65
NOTE_SWITCH_FRAMES = 3
MAX_BRIDGE_GAP_MS = 100
MIN_BAR_MS = 120

CREPE_MODEL_PATH = Path("models") / "crepe_small.onnx"
CREPE_SAMPLE_RATE = 16000
CREPE_FRAME_SIZE = 1024
CREPE_BINS = 360
CREPE_BATCH_SIZE = 256
CREPE_MIN_RMS = 0.012
CREPE_VOICING_THRESHOLD = 0.52
CREPE_ADAPTIVE_RMS_RATIO = 0.10
CREPE_MIN_FREQ_HZ = 65.0
CREPE_MAX_FREQ_HZ = 1100.0
CREPE_CENTS_OFFSET = 1997.3794084376191
CREPE_BIN_CENTS = 20.0 * np.arange(CREPE_BINS, dtype=np.float64) + CREPE_CENTS_OFFSET
CREPE_BIN_HZ = 10.0 * (2.0 ** (CREPE_BIN_CENTS / 1200.0))
CREPE_BIN_MASK = (CREPE_BIN_HZ >= CREPE_MIN_FREQ_HZ) & (CREPE_BIN_HZ <= CREPE_MAX_FREQ_HZ)
CREPE_VITERBI_JUMP_BINS = 12
CREPE_VITERBI_JUMP_PENALTY = 4.0

_CREPE_SESSIONS: dict[Path, object | None] = {}


def _get_crepe_session(model_path: Path | None = None):
    """延迟加载并缓存 CREPE ONNX 会话；onnxruntime 或模型缺失时返回 None。"""
    path = Path(model_path) if model_path is not None else CREPE_MODEL_PATH
    path = path.resolve()
    if path in _CREPE_SESSIONS:
        return _CREPE_SESSIONS[path]
    session = None
    if path.is_file():
        try:
            import onnxruntime as ort
        except ImportError:
            ort = None
        if ort is not None:
            try:
                options = ort.SessionOptions()
                options.intra_op_num_threads = min(2, os.cpu_count() or 1)
                options.inter_op_num_threads = 1
                options.enable_cpu_mem_arena = False
                options.enable_mem_pattern = False
                session = ort.InferenceSession(
                    str(path),
                    sess_options=options,
                    providers=["CPUExecutionProvider"],
                )
            except Exception:
                session = None
    _CREPE_SESSIONS[path] = session
    return session


def _downsample_to_16k(mono_f32: np.ndarray, sr: int) -> np.ndarray:
    """纯 NumPy 抗混叠降采样到 16kHz：Hann 窗 sinc 低通 + 线性插值。"""
    signal = np.asarray(mono_f32, dtype=np.float32).reshape(-1)
    if sr == CREPE_SAMPLE_RATE:
        return signal.astype(np.float32, copy=False)
    if signal.size == 0:
        return np.zeros(0, dtype=np.float32)
    cutoff = 0.45 * CREPE_SAMPLE_RATE / float(sr)
    taps = np.arange(31, dtype=np.float64) - 15.0
    kernel = 2.0 * cutoff * np.sinc(2.0 * cutoff * taps) * np.hanning(31)
    kernel /= np.sum(kernel)
    filtered = np.convolve(signal.astype(np.float64), kernel, mode="same")
    out_len = int(round(len(signal) * CREPE_SAMPLE_RATE / float(sr)))
    if out_len <= 0:
        return np.zeros(0, dtype=np.float32)
    positions = np.arange(out_len, dtype=np.float64) * (float(sr) / CREPE_SAMPLE_RATE)
    positions = np.minimum(positions, len(signal) - 1)
    source = np.arange(len(signal), dtype=np.float64)
    return np.interp(positions, source, filtered).astype(np.float32)


def _decode_contiguous_run(salience: np.ndarray) -> np.ndarray:
    """对连续浊音帧做 Viterbi 平滑，返回每帧解码后的频点索引。"""
    log_emission = np.log(np.clip(salience, 0.0, None).astype(np.float64) + 1e-6)
    frames, bins = log_emission.shape
    radius = CREPE_VITERBI_JUMP_BINS
    back = np.zeros((frames, bins), dtype=np.int32)
    score = log_emission[0].copy()
    padded = np.empty(bins + 2 * radius, dtype=np.float64)
    bin_index = np.arange(bins)
    for t in range(1, frames):
        padded[:radius] = -np.inf
        padded[radius:radius + bins] = score
        padded[radius + bins:] = -np.inf
        windows = np.lib.stride_tricks.sliding_window_view(padded, 2 * radius + 1)
        local_offsets = np.argmax(windows, axis=1)
        local_idx = np.clip(bin_index + local_offsets - radius, 0, bins - 1)
        local_score = score[local_idx]
        global_idx = int(np.argmax(score))
        jump_score = score[global_idx] - CREPE_VITERBI_JUMP_PENALTY
        prev = np.where(jump_score > local_score, global_idx, local_idx)
        back[t] = prev
        score = np.maximum(jump_score, local_score) + log_emission[t]
    path = np.empty(frames, dtype=np.int32)
    path[-1] = int(np.argmax(score))
    for t in range(frames - 1, 0, -1):
        path[t - 1] = back[t, path[t]]
    return path


def _bin_to_midi(salience_row: np.ndarray, center_bin: int) -> float:
    """解码频点 ±4 邻域显著性加权质心 -> 连续 MIDI。"""
    lo = max(0, center_bin - 4)
    hi = min(salience_row.size, center_bin + 5)
    weights = np.clip(salience_row[lo:hi].astype(np.float64), 0.0, None)
    total = float(np.sum(weights))
    if total <= 1e-12:
        weighted_bin = float(center_bin)
    else:
        bins = np.arange(lo, hi, dtype=np.float64)
        weighted_bin = float(np.sum(bins * weights) / total)
    cents = CREPE_CENTS_OFFSET + 20.0 * weighted_bin
    hz = 10.0 * (2.0 ** (cents / 1200.0))
    return 69.0 + 12.0 * float(np.log2(hz / 440.0))


def _extract_frames_crepe(
    mono_f32: np.ndarray,
    sr: int,
    hop_ms: int,
    model_path: Path | None = None,
) -> tuple[list[float | None], list[float]] | None:
    """CREPE Small 逐帧基频估计；会话不可用时返回 None 。"""
    session = _get_crepe_session(model_path)
    if session is None:
        return None
    audio = _downsample_to_16k(mono_f32, sr)
    hop_samples = max(1, int(round(CREPE_SAMPLE_RATE * hop_ms / 1000.0)))
    frame_count = max(1, (audio.size + hop_samples - 1) // hop_samples)
    padded = np.pad(audio, CREPE_FRAME_SIZE // 2)
    frames = np.lib.stride_tricks.sliding_window_view(padded, CREPE_FRAME_SIZE)[
        np.arange(frame_count) * hop_samples
    ]

    rms = np.empty(frame_count, dtype=np.float64)
    for start in range(0, frame_count, CREPE_BATCH_SIZE):
        chunk = frames[start:start + CREPE_BATCH_SIZE].astype(np.float64)
        rms[start:start + chunk.shape[0]] = np.sqrt(np.mean(chunk ** 2, axis=1))

    midis: list[float | None] = [None] * frame_count
    candidates = np.flatnonzero(rms >= CREPE_MIN_RMS)
    if candidates.size == 0:
        return midis, rms.tolist()

    salience = np.empty((candidates.size, CREPE_BINS), dtype=np.float32)
    for start in range(0, candidates.size, CREPE_BATCH_SIZE):
        batch_idx = candidates[start:start + CREPE_BATCH_SIZE]
        batch = frames[batch_idx].astype(np.float32)
        batch = batch - batch.mean(axis=1, keepdims=True)
        batch = batch / np.maximum(batch.std(axis=1, keepdims=True), 1e-8)
        result = session.run(["salience"], {"frames": batch.astype(np.float32)})
        salience[start:start + batch.shape[0]] = result[0]
    salience[:, ~CREPE_BIN_MASK] = 0.0

    peak_mask = salience.max(axis=1) >= CREPE_VOICING_THRESHOLD
    if not np.any(peak_mask):
        return midis, rms.tolist()
    median_candidate_rms = float(np.median(rms[candidates[peak_mask]]))
    rms_floor = max(CREPE_MIN_RMS, median_candidate_rms * CREPE_ADAPTIVE_RMS_RATIO)
    voiced = peak_mask & (rms[candidates] >= rms_floor)

    def decode_run(lo: int, hi: int) -> None:
        run_salience = salience[lo:hi]
        path = _decode_contiguous_run(run_salience)
        for offset, center_bin in enumerate(path):
            frame = int(candidates[lo + offset])
            midis[frame] = _bin_to_midi(run_salience[offset], int(center_bin))

    run_start = -1
    for i in range(candidates.size):
        if not voiced[i]:
            if run_start >= 0:
                decode_run(run_start, i)
                run_start = -1
            continue
        if run_start >= 0 and candidates[i] != candidates[i - 1] + 1:
            decode_run(run_start, i)
            run_start = i
        elif run_start < 0:
            run_start = i
    if run_start >= 0:
        decode_run(run_start, candidates.size)
    return midis, rms.tolist()


def _fix_octaves(midis: list[float | None]) -> list[float | None]:
    """八度跳变纠正：偏离局部中位数约 ±12 半音时折回。"""
    corrected: list[float | None] = []
    size = len(midis)
    for i, midi in enumerate(midis):
        if midi is None:
            corrected.append(None)
            continue
        lo = max(0, i - OCTAVE_WINDOW)
        hi = min(size, i + OCTAVE_WINDOW + 1)
        neighbors = [
            v for j, v in enumerate(midis[lo:hi], start=lo)
            if j != i and v is not None
        ]
        if len(neighbors) >= OCTAVE_MIN_NEIGHBORS:
            local_med = float(np.median(neighbors))
            diff = midi - local_med
            if 10.5 <= abs(diff) <= 13.5:
                midi += -12.0 if diff > 0 else 12.0
        corrected.append(midi)
    return corrected


def _median_filter(values: list[float | None], window: int = MEDIAN_WINDOW) -> list[float | None]:
    """7 帧中值滤波去毛刺；窗口内多数帧无声时保持 None，避免向静音段扩散。"""
    half = window // 2
    size = len(values)
    smoothed: list[float | None] = []
    for i in range(size):
        lo = max(0, i - half)
        hi = min(size, i + half + 1)
        voiced = [v for v in values[lo:hi] if v is not None]
        if voiced and len(voiced) > (hi - lo) // 2:
            smoothed.append(float(np.median(voiced)))
        else:
            smoothed.append(None)
    return smoothed


def _frame_to_ms(frame_index: int, hop_samples: int, sample_rate: int) -> int:
    return int(round(frame_index * hop_samples * 1000.0 / sample_rate))


def _segment_notes(smoothed: list[float | None]) -> list[tuple[int, int, int]]:
    """带迟滞的半音量化：返回 [(start_frame, end_frame, locked_midi_note), ...]。"""
    bars: list[tuple[int, int, int]] = []
    bar_start: int | None = None
    bar_end = -1
    locked_note = 0
    candidates: list[float] = []

    def flush_bar() -> None:
        nonlocal bar_start, bar_end, locked_note, candidates
        if bar_start is not None:
            bars.append((bar_start, bar_end, locked_note))
        bar_start = None
        bar_end = -1
        candidates = []

    for i, midi in enumerate(smoothed):
        if midi is None:
            flush_bar()
            continue
        if bar_start is None:
            bar_start = i
            bar_end = i
            locked_note = int(round(midi))
            continue
        if abs(midi - locked_note) <= NOTE_BAND:
            # 回到锁定音高带内：吸收短暂偏离，清空切换候选
            bar_end = i
            candidates = []
            continue
        candidates.append(midi)
        if len(candidates) >= NOTE_SWITCH_FRAMES:
            new_start = i - len(candidates) + 1
            if new_start > bar_start:
                bars.append((bar_start, new_start - 1, locked_note))
            bar_start = new_start
            bar_end = i
            locked_note = int(round(float(np.median(candidates))))
            candidates = []
        # 未达切换帧数时保持当前音条，暂不扩展 bar_end（短暂偏离被吸收时再扩展）

    flush_bar()
    return bars


def _bridge_gaps(bars: list[dict]) -> list[dict]:
    """桥接相同音高、间隔 <= MAX_BRIDGE_GAP_MS 的相邻音条。"""
    bridged: list[dict] = []
    for bar in bars:
        if (
            bridged
            and abs(bar["midi"] - bridged[-1]["midi"]) <= 0.01
            and bar["start_ms"] - bridged[-1]["end_ms"] <= MAX_BRIDGE_GAP_MS
        ):
            bridged[-1] = {
                "start_ms": bridged[-1]["start_ms"],
                "end_ms": bar["end_ms"],
                "midi": bridged[-1]["midi"],
            }
        else:
            bridged.append(bar)
    return bridged


def _reject_bleed(midis, signal, backing, sample_rate, hop_samples, center_offset):
    """Compare the same candidate's first three harmonics, not overall mix volume."""
    if backing is None:
        return
    backing = np.asarray(backing).reshape(-1)
    radius = round(sample_rate * 0.032)
    offsets = np.arange(-radius, radius)
    window = np.hanning(len(offsets))
    limit = min(signal.size, backing.size)
    indices = [i for i, note in enumerate(midis) if note is not None
               and radius <= i * hop_samples + center_offset <= limit - radius]
    for start in range(0, len(indices), 64):
        batch = np.asarray(indices[start:start + 64])
        samples = batch[:, None] * hop_samples + center_offset + offsets
        v = signal[samples] * window
        a = backing[samples] * window
        hz = 440 * np.exp2((np.array([midis[i] for i in batch]) - 69) / 12)
        phase = hz[:, None] * (2 * np.pi / sample_rate) * offsets
        vp = np.zeros(len(batch))
        ap = np.zeros(len(batch))
        for harmonic in (1, 2, 3):
            for basis in (np.cos(harmonic * phase), np.sin(harmonic * phase)):
                vp += np.sum(v * basis, axis=1) ** 2
                ap += np.sum(a * basis, axis=1) ** 2
        # Require a clear (> 10 dB) backing advantage; keep ambiguous unisons.
        for i in batch[ap > 10 * vp]:
            midis[i] = None


def extract_pitch_bars(
    mono_f32: np.ndarray,
    sample_rate: int = 44100,
    hop_ms: int = 20,
    model_path: Path | None = None,
    accompaniment: np.ndarray | None = None,
) -> list[dict]:
    """CREPE Small基频提取 + MIR 音符切分，输出平滑半音音条。

    返回 `[{ "start_ms": int, "end_ms": int, "midi": float }, ...]`。
    """
    if sample_rate <= 0:
        raise ValueError("sample_rate must be positive")
    if hop_ms <= 0:
        raise ValueError("hop_ms must be positive")

    signal = np.asarray(mono_f32, dtype=np.float64)
    if signal.ndim == 2:
        signal = signal.mean(axis=0)
    signal = signal.reshape(-1)

    hop_samples = max(1, int(round(sample_rate * hop_ms / 1000.0)))
    crepe_result = _extract_frames_crepe(signal, sample_rate, hop_ms, model_path)
    if crepe_result is not None:
        # CREPE 已完成显著性 + 自适应 RMS 双重门限，跳过 _gate_by_energy
        frame_midis, _ = crepe_result
        _reject_bleed(frame_midis, signal, accompaniment, sample_rate, hop_samples, 0)
        octave_fixed = _fix_octaves(frame_midis)
        smoothed = _median_filter(octave_fixed, CREPE_MEDIAN_WINDOW)
    else:
        raise RuntimeError("CREPE Small unavailable")
    segments = _segment_notes(smoothed)


    bars: list[dict] = []
    for start_index, end_index, note in segments:
        start_ms = _frame_to_ms(start_index, hop_samples, sample_rate)
        end_ms = _frame_to_ms(end_index + 1, hop_samples, sample_rate)
        bars.append(
            {
                "start_ms": start_ms,
                "end_ms": end_ms,
                "midi": float(note),
            }
        )

    bridged = _bridge_gaps(bars)
    return [bar for bar in bridged if bar["end_ms"] - bar["start_ms"] >= MIN_BAR_MS]


def build_pitch_document(
    bars: list[dict],
    sample_rate: int = 44100,
    hop_ms: int = 20,
) -> dict:
    return {
        "version": PITCH_VERSION,
        "sample_rate": int(sample_rate),
        "hop_ms": int(hop_ms),
        "bars": bars,
    }


def dumps_pitch(
    bars: list[dict],
    sample_rate: int = 44100,
    hop_ms: int = 20,
) -> str:
    """输出紧凑 JSON 字符串（pitch.json 落盘格式）。"""
    document = build_pitch_document(bars, sample_rate=sample_rate, hop_ms=hop_ms)
    return json.dumps(document, separators=(",", ":"), ensure_ascii=False)


def _hann(n_fft: int) -> np.ndarray:
    return 0.5 - 0.5 * np.cos(2.0 * np.pi * np.arange(n_fft, dtype=np.float64) / n_fft)


def _total_frames(total_samples: int, n_fft: int, hop: int) -> int:
    """返回覆盖 [0, total_samples) 全部 OLA 重叠窗所需的最大帧下标 + 1。

    帧 k 的窗支撑为 [k*hop - pad, k*hop + pad]，k 从 0 开始。要覆盖每个采样点，
    最后一个与 [0, total_samples) 相交的帧满足 k*hop - pad < total_samples，
    因此 k_max = ceil((total_samples + pad) / hop) - 1（尾部补齐未来帧），
    帧数 = k_max + 1 = ceil((total_samples + pad) / hop)。
    """
    if total_samples <= 0:
        return 0
    pad = n_fft // 2
    return (total_samples + pad + hop - 1) // hop


class InstMain:
    n_fft, dim_f, dim_t, hop, compensate = 5120, 2048, 256, 1024, 1.025

    def _infer_chunk(
        self,
        session: object,
        input_name: str,
        stereo: np.ndarray,
        f0: int,
        fc: int,
        window: np.ndarray,
    ) -> np.ndarray:
        spec = self
        n_fft = spec.n_fft
        hop = spec.hop
        pad = n_fft // 2
        total_samples = stereo.shape[1]

        # 提取本块覆盖的原始采样（越界补零）
        span_len = (fc - 1) * hop + n_fft
        buf = np.zeros((2, span_len), dtype=np.float64)
        orig_start = f0 * hop - pad
        src_lo = max(0, orig_start)
        src_hi = min(total_samples, orig_start + span_len)
        if src_hi > src_lo:
            buf[:, src_lo - orig_start:src_hi - orig_start] = stereo[:, src_lo:src_hi]

        views = np.lib.stride_tricks.sliding_window_view(buf, n_fft, axis=1)[:, ::hop]
        frames = np.asarray(views[:, :fc, :]) * window
        chunk_spec = np.fft.rfft(frames, axis=-1)  # (2, fc, F)
        freq_bins = chunk_spec.shape[-1]
        fcopy = min(freq_bins, spec.dim_f)

        model_spec = np.zeros((2, spec.dim_f, spec.dim_t), dtype=np.complex64)
        model_spec[:, :fcopy, :fc] = chunk_spec[:, :fc, :fcopy].transpose(0, 2, 1)

        tensor = np.zeros((1, 4, spec.dim_f, spec.dim_t), dtype=np.float32)
        tensor[0, 0] = model_spec[0].real
        tensor[0, 1] = model_spec[0].imag
        tensor[0, 2] = model_spec[1].real
        tensor[0, 3] = model_spec[1].imag

        raw = session.run(None, {input_name: tensor})[0]
        output = np.asarray(raw, dtype=np.float32).reshape(4, spec.dim_f, spec.dim_t)

        predicted = np.zeros((2, fcopy, fc), dtype=np.complex64)
        predicted[0] = (output[0, :fcopy, :fc] + 1j * output[1, :fcopy, :fc]) * spec.compensate
        predicted[1] = (output[2, :fcopy, :fc] + 1j * output[3, :fcopy, :fc]) * spec.compensate

        full_spec = np.zeros((2, freq_bins, fc), dtype=np.complex64)
        full_spec[:, :fcopy, :] = predicted
        time_frames = np.fft.irfft(full_spec.transpose(0, 2, 1), n=n_fft, axis=-1) * window

        local = np.zeros((2, span_len), dtype=np.float64)
        norm = np.zeros(span_len, dtype=np.float64)
        window_sq = window * window
        for t in range(fc):
            start = t * hop
            local[:, start:start + n_fft] += time_frames[:, t, :]
            norm[start:start + n_fft] += window_sq
        # 稳态区域按 norm 归一化；两端窗函数渐隐区按稳态值归一化，
        # 避免除以接近 0 的 norm 放大 FFT 边界泄漏导致爆音。
        steady = max(float(np.max(norm)), 1e-8)
        denom = np.where(norm >= steady * 0.5, norm, steady)
        local /= denom
        return local

    def _run_inference(
        self,
        session: object,
        input_name: str,
        stereo: np.ndarray,
        progress_cb: object,
    ) -> np.ndarray:
        spec = self
        n_fft = spec.n_fft
        hop = spec.hop
        pad = n_fft // 2
        dim_t = spec.dim_t
        total_samples = stereo.shape[1]
        if total_samples == 0:
            return np.zeros((2, 0), dtype=np.float32)
        total_frames = _total_frames(total_samples, n_fft, hop)
        window = _hann(n_fft)

        overlap_frames = min(32, dim_t // 4) if dim_t > 1 else 0
        step = max(1, dim_t - overlap_frames)
        # 丢弃每块内部边界处的窗函数渐隐样本，只保留稳态区域做交叉淡化。
        if overlap_frames > 0:
            edge_trim = min(n_fft - hop, max(0, ((overlap_frames - 1) * hop + n_fft) // 4))
            fade_len = max(1, (overlap_frames - 1) * hop + n_fft - 2 * edge_trim)
        else:
            edge_trim = 0
            fade_len = 0

        acc = np.zeros((2, total_samples), dtype=np.float64)
        weights = np.zeros(total_samples, dtype=np.float64)

        f0 = 0
        first = True
        while True:
            fc = min(dim_t, total_frames - f0)
            last = f0 + fc >= total_frames
            local = self._infer_chunk(session, input_name, stereo, f0, fc, window)
            local_len = local.shape[1]
            orig_lo = f0 * hop - pad
            valid_lo = max(0, -orig_lo)
            valid_hi = min(local_len, total_samples - orig_lo)
            if not first:
                valid_lo = max(valid_lo, edge_trim)
            if not last:
                valid_hi = min(valid_hi, local_len - edge_trim)
            if valid_hi > valid_lo:
                blend = np.ones(local_len, dtype=np.float64)
                if not first and fade_len > 0:
                    r = min(fade_len, max(0, local_len - edge_trim))
                    if r > 0:
                        blend[edge_trim:edge_trim + r] = (
                            0.5 - 0.5 * np.cos(np.pi * (np.arange(r, dtype=np.float64) + 0.5) / r)
                        )
                if not last and fade_len > 0:
                    r = min(fade_len, max(0, local_len - edge_trim))
                    if r > 0:
                        end = local_len - edge_trim
                        ramp = 0.5 - 0.5 * np.cos(np.pi * (np.arange(r, dtype=np.float64) + 0.5) / r)
                        blend[end - r:end] = 1.0 - ramp
                segment_weight = blend[valid_lo:valid_hi]
                acc[:, orig_lo + valid_lo:orig_lo + valid_hi] += local[:, valid_lo:valid_hi] * segment_weight
                weights[orig_lo + valid_lo:orig_lo + valid_hi] += segment_weight
            if progress_cb is not None:
                fraction = 1.0 if last else min(1.0, (f0 + fc) / float(total_frames))
                progress_cb(fraction)
            first = False
            if last:
                break
            f0 += step

        predicted = np.zeros((2, total_samples), dtype=np.float32)
        mask = weights > 1e-8
        predicted[:, mask] = (acc[:, mask] / weights[mask]).astype(np.float32)
        return predicted


def pcm(path):
    data = np.fromfile(path, dtype='<f4').reshape(-1, 2).T
    if not data.size or not np.isfinite(data).all():
        raise ValueError('invalid PCM')
    return data


def separate(models, work):
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = min(os.cpu_count() or 1, 4)
    session = ort.InferenceSession(str(models / 'Inst_Main.onnx'), opts,
                                   providers=['CPUExecutionProvider'])
    audio = pcm(work / 'orig.pcm')
    acc = InstMain()._run_inference(session, session.get_inputs()[0].name, audio, None)
    for name, data in [('acc', acc), ('voc', audio - acc)]:
        data.T.astype('<f4').tofile(work / (name + '.pcm'))


def main(mode, models, work):
    model = models / 'crepe_small.onnx'
    if mode == 'probe':
        if _get_crepe_session(model) is None or not (models / 'Inst_Main.onnx').is_file():
            raise RuntimeError('missing ONNX models')
        return
    if mode == 'cpu':
        separate(models, work)
    acc, voc = pcm(work / 'acc.pcm'), pcm(work / 'voc.pcm')
    if acc.shape != voc.shape:
        raise ValueError('stem length mismatch')
    bars = extract_pitch_bars(voc.mean(axis=0), model_path=model, accompaniment=acc.mean(axis=0))
    (work / 'pitch.json').write_text(dumps_pitch(bars), encoding='utf-8')
    print('CREPE v5', len(bars), 'bars', bars[:3], 'frames', voc.shape[1],
          'rms', float(np.std(acc)), float(np.std(voc)))


if __name__ == '__main__':
    main(sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3]))
