"""Offline synthetic fixture. Run with the local models directory as argv[1]."""
import sys
import tempfile
from pathlib import Path
import json
import numpy as np
from local_onnx import main, pcm

with tempfile.TemporaryDirectory() as tmp:
    work = Path(tmp)
    t = np.arange(88200) / 44100
    phase = 2 * np.pi * 220 * t + 0.7 * np.sin(2 * np.pi * 5 * t)
    voice = sum(np.sin(k * phase) / k for k in range(1, 10)) * 0.2
    side = np.sin(2 * np.pi * 110 * t) * 0.08
    audio = np.stack([voice + side, voice - side], axis=1).astype('<f4')
    audio.tofile(work / 'orig.pcm')
    main('cpu', Path(sys.argv[1]), work)
    acc, voc = pcm(work / 'acc.pcm'), pcm(work / 'voc.pcm')
    np.testing.assert_allclose(acc + voc, audio.T, atol=1e-6)
    assert min(np.std(acc), np.std(voc)) > 1e-5
    audio[:] = voice[:, None]
    audio.tofile(work / 'voc.pcm')
    np.zeros_like(audio).tofile(work / 'acc.pcm')
    main('pitch', Path(sys.argv[1]), work)
    doc = json.loads((work / 'pitch.json').read_text())
    assert doc['version'] == 5 and any(b['midi'] == 57 for b in doc['bars'])
