# Browser microphone fixture

`vad-speech.wav` is a synthetic English test phrase produced with FFmpeg and Flite's SLT voice. It contains no user recordings. The VAD test reads raw PCM after a 44-byte header. Reproduce it from this directory using FFmpeg with the flite filter.

```bash
ffmpeg -f lavfi -i "flite=text='Welcome to the live broadcast. We are testing speech detection now.':voice=slt" \
  -af 'atempo=1.25,apad=whole_dur=3.62' -t 3.62 -ar 48000 -ac 1 -c:a pcm_s16le \
  -flags:a +bitexact -fflags +bitexact -y vad-speech.wav
```
