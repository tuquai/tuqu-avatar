# Third-party notices

Tuqu Avatar is licensed under the GNU Affero General Public License v3.0 (see `LICENSE`). It includes
or adapts the third-party code below, under their own licenses, and downloads further components
at install time.

## Included in this repository

| Component | Where | License |
| --- | --- | --- |
| RIFE (hzwer/Practical-RIFE): the IFNet 4.7 architecture, adapted | `LiveTalking/avatars/rife_transition.py` | MIT, text below |
| ONNX Runtime Web | `web/vad/vendor/ort*` | MIT, `web/vad/vendor/ONNX-Runtime-LICENSE.txt` and `ONNX-Runtime-ThirdPartyNotices.txt` |
| Silero VAD model | `web/vad/vendor/silero_vad.onnx` | MIT, `web/vad/vendor/Silero-LICENSE.txt` |
| Phosphor Icons (10 icons) | `services/rehearsal/icons.js` | MIT, text below |

### Phosphor Icons (https://github.com/phosphor-icons/core)

```
MIT License

Copyright (c) 2023 Phosphor Icons

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### RIFE (https://github.com/hzwer/Practical-RIFE)

```
MIT License

Copyright (c) 2021 hzwer

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Downloaded by the install scripts (not part of this repository)

These are fetched from their publishers when you install. Check that your use complies with each
of their licenses, especially for commercial use.

| Component | Fetched by | License |
| --- | --- | --- |
| Ditto (antgroup/ditto-talkinghead), code and models | `tools/setup_ditto.sh` | Apache-2.0 |
| InsightFace face detector (`insightface_det`), shipped with Ditto's models | `tools/setup_ditto.sh` | InsightFace models: non-commercial research only |
| VoxCPM2 (openbmb/VoxCPM2) | first start of `services/voxcpm` | Apache-2.0 |
| SenseVoiceSmall and FSMN-VAD (FunASR) | first start of `services/stt` | FunASR MODEL_LICENSE |
| RIFE 4.9 weights (`rife49.pth`) | `scripts/install.sh` | MIT (Practical-RIFE) |
| MediaMTX | `services/rehearsal/install.sh` | MIT |
| Rust crates, npm and Python packages | `cargo`, `npm`, `uv` | each package's own license |
