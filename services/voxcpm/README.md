# voxcpm service

The text-to-speech service the live avatar speaks with: [VoxCPM2](https://github.com/OpenBMB/VoxCPM)
behind a small FastAPI app (voice design from a description, voice cloning from a clip, saved
voices, streaming). The launch command in the root README starts it on 127.0.0.1:18808 with
`VOXCPM_VOICES_DIR=data/voices`; LiveTalking finds it through `VOXCPM_URL`.

Its own page (designing and trying voices) is at http://127.0.0.1:18808/ while it runs.
Tests (no GPU or weights needed): `python -m unittest discover tests`.
