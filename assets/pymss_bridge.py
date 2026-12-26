# -*- coding: utf-8 -*-
import gc
import json
import os
import queue
import sys
import threading
import warnings

warnings.filterwarnings("ignore")

import numpy as np
import torch
from pymss import MSSeparator


def emit(pct: int, msg: str) -> None:
    pct = max(0, min(100, int(pct)))
    print(f"PROGRESS {pct} {msg}", flush=True)


def soft_limit(arr: np.ndarray, ceiling: float = 0.98) -> np.ndarray:
    peak = float(np.max(np.abs(arr))) if arr.size else 0.0
    if peak <= ceiling or peak <= 1e-8:
        return arr
    return np.tanh(arr * (1.0 / ceiling)) * ceiling


def pick_stem(stems: dict, candidates: list[str]) -> np.ndarray | None:
    lower_map = {k.lower(): v for k, v in stems.items()}
    for name in candidates:
        if name in lower_map:
            return lower_map[name]
    return None


def is_cuda_oom(exc: BaseException) -> bool:
    if isinstance(exc, torch.cuda.OutOfMemoryError):
        return True
    msg = str(exc).lower()
    return "out of memory" in msg or "cuda error: out of memory" in msg or "cublas_status_alloc_failed" in msg


def build_inference_params(catalog_model: str, use_cuda: bool, batch_size: int) -> dict:
    # RTX 5070 Laptop (8 GB VRAM, Blackwell sm_120) benchmarked defaults:
    # - duality_kara2 (cudnn, batch_size=2): ~1.26s / 60s, peak ~1.33 GB VRAM
    # - bs_roformer_voc_hyperacev2 (efficient SDPA, batch_size=2): ~2.93s / 60s, peak ~2.57 GB VRAM
    if "duality_kara2" in catalog_model:
        return {
            "batch_size": batch_size if use_cuda else 1,
            "overlap_size": 24255,
            "normalize": False,
            "cuda_attention_backend": "cudnn",
        }
    return {
        "batch_size": batch_size if use_cuda else 1,
        "overlap_size": 48000,
        "normalize": False,
        "cuda_attention_backend": "efficient",
    }


class WarmSeparatorHolder:
    def __init__(self) -> None:
        self.use_cuda = torch.cuda.is_available()
        self.device = "cuda" if self.use_cuda else "cpu"
        if self.use_cuda:
            torch.backends.cuda.matmul.allow_tf32 = True
            torch.backends.cudnn.allow_tf32 = True
            try:
                torch.set_float32_matmul_precision("high")
            except Exception:
                pass
        self.sep = None
        self.key = None  # (catalog_model, models_dir, batch_size)
        self._progress_cb = None

    def _on_demix_progress(self, done_sec: float, total_sec: float, message: str = "") -> None:
        cb = self._progress_cb
        if cb is not None:
            cb(done_sec, total_sec, message)

    def release(self) -> None:
        if self.sep is not None:
            try:
                self.sep.close()
            except Exception:
                pass
            self.sep = None
            self.key = None
        gc.collect()
        if self.use_cuda:
            torch.cuda.empty_cache()

    def ensure_loaded(self, catalog_model: str, models_dir: str, batch_size: int) -> MSSeparator:
        desired_key = (catalog_model, os.path.abspath(models_dir), batch_size)
        if self.sep is not None and self.key == desired_key:
            return self.sep
        self.release()
        params = build_inference_params(catalog_model, self.use_cuda, batch_size)
        emit(10, "加载 pymss 模型（首次将自动从 ModelScope 下载）…")
        try:
            self.sep = MSSeparator.from_model_name(
                catalog_model,
                model_dir=models_dir,
                download=False,
                source="modelscope",
                device=self.device,
                use_tta=False,
                progress_callback=self._on_demix_progress,
                inference_params=params,
            )
        except Exception:
            self.sep = MSSeparator.from_model_name(
                catalog_model,
                model_dir=models_dir,
                download=False,
                source="hf-mirror",
                device=self.device,
                use_tta=False,
                progress_callback=self._on_demix_progress,
                inference_params=params,
            )
        self.key = desired_key
        return self.sep

    def separate_one(
        self,
        orig_pcm: str,
        acc_pcm: str,
        voc_pcm: str,
        models_dir: str,
        catalog_model: str,
        mode: str,
    ) -> None:
        emit(4, "读取音频数据…")
        raw = np.fromfile(orig_pcm, dtype="<f4")
        if raw.size < 4 or raw.size % 2 != 0:
            raise RuntimeError(f"Invalid stereo f32 PCM size: {raw.size}")
        mix = raw.reshape(-1, 2).T.copy()  # (2, samples)

        def on_progress(done_sec: float, total_sec: float, message: str = "") -> None:
            if total_sec and total_sec > 0:
                frac = max(0.0, min(1.0, float(done_sec) / float(total_sec)))
                pct = 18 + int(frac * 74)
                tag = "GPU" if self.use_cuda else "CPU"
                emit(pct, f"pymss {tag} 分离中… {int(frac * 100)}%")

        self._progress_cb = on_progress
        batch_attempts = [2, 1] if self.use_cuda else [1]
        stems = None
        try:
            for idx, batch_size in enumerate(batch_attempts):
                try:
                    sep = self.ensure_loaded(catalog_model, models_dir, batch_size)
                    emit(18, f"pymss {'GPU' if self.use_cuda else 'CPU'} 人声分离中…")
                    stems = sep.separate(mix, pbar=False)
                    if self.use_cuda:
                        torch.cuda.synchronize()
                    break
                except Exception as exc:
                    if self.use_cuda and is_cuda_oom(exc) and idx + 1 < len(batch_attempts):
                        emit(12, "显存紧张，自动切换单批模式重试…")
                        self.release()
                        continue
                    self.release()
                    raise
        finally:
            self._progress_cb = None

        emit(94, "合成并写入伴奏与人声轨…")
        if mode == "kara2_keep_backing":
            lead = pick_stem(stems, ["lead", "vocals"])
            inst = pick_stem(stems, ["instrumental", "instrument", "other", "no_vocals"])
            backing = pick_stem(stems, ["backing"])
            if lead is None:
                raise RuntimeError(f"Model did not output lead/vocals stem: {list(stems.keys())}")
            voc = lead.astype(np.float32, copy=False)
            if inst is not None and backing is not None:
                acc = soft_limit(inst.astype(np.float32, copy=False) + backing.astype(np.float32, copy=False))
            elif inst is not None:
                acc = inst.astype(np.float32, copy=False)
            else:
                acc = soft_limit(mix - voc)
        else:
            voc = pick_stem(stems, ["vocals", "lead"])
            acc = pick_stem(stems, ["instrument", "instrumental", "other", "no_vocals", "accompaniment"])
            if voc is None and acc is None:
                raise RuntimeError(f"Unexpected stems from {catalog_model}: {list(stems.keys())}")
            if voc is None:
                voc = mix - acc.astype(np.float32, copy=False)
            if acc is None:
                acc = mix - voc.astype(np.float32, copy=False)
            voc = voc.astype(np.float32, copy=False)
            acc = acc.astype(np.float32, copy=False)

        target_len = mix.shape[1]

        def normalize_shape(arr: np.ndarray) -> np.ndarray:
            if arr.ndim == 1:
                arr = np.stack([arr, arr], axis=0)
            elif arr.shape[0] != 2 and arr.shape[1] == 2:
                arr = arr.T
            if arr.shape[1] > target_len:
                arr = arr[:, :target_len]
            elif arr.shape[1] < target_len:
                pad = np.zeros((2, target_len - arr.shape[1]), dtype=np.float32)
                arr = np.concatenate([arr, pad], axis=1)
            return np.ascontiguousarray(soft_limit(arr, 0.99).T, dtype="<f4")

        os.makedirs(os.path.dirname(os.path.abspath(acc_pcm)), exist_ok=True)
        os.makedirs(os.path.dirname(os.path.abspath(voc_pcm)), exist_ok=True)
        normalize_shape(acc).tofile(acc_pcm)
        normalize_shape(voc).tofile(voc_pcm)
        emit(100, "pymss 分离完成")


def run_daemon(idle_timeout_sec: float) -> int:
    holder = WarmSeparatorHolder()
    line_queue: queue.Queue[str | None] = queue.Queue()

    def stdin_reader() -> None:
        try:
            while True:
                line = sys.stdin.readline()
                if not line:
                    break
                line_queue.put(line)
        finally:
            line_queue.put(None)

    threading.Thread(target=stdin_reader, daemon=True).start()
    print("READY", flush=True)

    try:
        while True:
            try:
                raw_line = line_queue.get(timeout=idle_timeout_sec)
            except queue.Empty:
                holder.release()
                print("IDLE_EXIT", flush=True)
                return 0
            if raw_line is None:
                return 0
            text = raw_line.strip()
            if not text:
                continue
            try:
                req = json.loads(text)
            except Exception as exc:
                print(f"JOB_ERR invalid json: {exc}", flush=True)
                continue
            if req.get("cmd") == "shutdown":
                return 0
            try:
                holder.separate_one(
                    orig_pcm=req["orig_pcm"],
                    acc_pcm=req["acc_pcm"],
                    voc_pcm=req["voc_pcm"],
                    models_dir=req["models_dir"],
                    catalog_model=req["catalog_model"],
                    mode=req["mode"],
                )
                print("JOB_OK", flush=True)
            except Exception as exc:
                msg = str(exc).replace("\r", " ").replace("\n", " ").strip()
                print(f"JOB_ERR {msg or exc.__class__.__name__}", flush=True)
    finally:
        holder.release()


def main() -> int:
    if len(sys.argv) >= 2 and sys.argv[1] == "--daemon":
        timeout = float(sys.argv[2]) if len(sys.argv) >= 3 else 60.0
        return run_daemon(max(5.0, timeout))

    if len(sys.argv) < 7:
        print("Usage: pymss_bridge.py [--daemon <idle_sec>] | <orig_pcm> <acc_pcm> <voc_pcm> <models_dir> <catalog_model> <mode>", file=sys.stderr)
        return 2

    orig_pcm, acc_pcm, voc_pcm, models_dir, catalog_model, mode = sys.argv[1:7]
    holder = WarmSeparatorHolder()
    try:
        holder.separate_one(orig_pcm, acc_pcm, voc_pcm, models_dir, catalog_model, mode)
    finally:
        holder.release()
    return 0


if __name__ == "__main__":
    sys.exit(main())
