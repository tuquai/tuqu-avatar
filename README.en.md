# 图趣千颜 · Tuqu Avatar

[简体中文](README.md) · **English** · [日本語](README.ja.md)

Run a digital human host on your own machine: type a line of text and watch the host read it aloud with matching lip movement. You can also record talking-head videos, connect a large language model to answer questions, or use the host as an OBS browser source for live streaming. Hosts generated on [tuqu.ai](https://tuqu.ai/avatar/studio) can also take selfies, draw pictures, edit viewers' photos and pose for group photos with viewers while chatting.

[Product page](https://tuqu.ai/avatar) · [Host studio](https://tuqu.ai/avatar/studio) · [Sign up for tuqu.ai](https://tuqu.ai/login?mode=register) · [Avatar package spec](docs/avatar-package.md) · [OBS live guide](docs/live.md) · [X (@tuqu_AI)](https://x.com/tuqu_AI) · [Discord](https://discord.gg/jWS9rtNen) · [WeChat group](#community)

> The app's interface is in Chinese only, and the linked guides under `docs/` are in Chinese. Button and menu names in this README are given in Chinese as they appear on screen, followed by an English translation.

**Live demos** (an iPhone browser opening the host page on the local network):

| Luna (露娜): voice chat, changing outfits when performing (2 min 19 s) | Dafeiyu (大肥鱼): conversation in Chinese, English and Japanese (1 min 26 s) |
|:---:|:---:|
| https://github.com/user-attachments/assets/1ea78920-83b1-43df-87eb-1d4b4efac12d | https://github.com/user-attachments/assets/e99851f6-f64b-4130-83d4-e0a51839d197 |

**First time? Complete steps 1 to 5 first.** You need a host. The easiest way is to [sign up for tuqu.ai](https://tuqu.ai/login?mode=register), generate the host's look and video clips online in the host studio, and import it to your machine in one click. You can also prepare one yourself following the avatar package spec. Reading a script aloud needs neither an LLM API key nor OBS.

## 1. Check the system requirements

| Item | Requirement and recommendation |
| --- | --- |
| Operating system | Linux x86_64, Ubuntu 22.04 or 24.04 recommended. On Windows 11, install and run inside Ubuntu on WSL2 |
| GPU | NVIDIA GPU with CUDA compute capability 8.0 or higher. Tested on RTX 30 / 40 series. GPUs with compute capability 10.0 or higher may fail to load Ditto's TensorRT 8.6 engines |
| Disk | Keep at least 30 GB free. Ditto takes about 13 GB and the speech environment about 7 GB; models, assets and recordings need more |
| Memory | When lip sync, speech synthesis and speech recognition run together, give WSL2 at least 12 GB of system memory |
| Network | Installation and the first start download dependencies and models. Make sure GitHub, Hugging Face, PyTorch and the NVIDIA package sources are reachable |
| Optional components | Pi and the LAN rehearsal room need Node.js ≥ 22.19.0. One-click OBS setup needs OBS Studio 28 or newer |

<details>
<summary>Windows 11 users read this first</summary>

1. Install or update the NVIDIA GPU driver in Windows. Do not install a separate Linux GPU driver inside WSL2.
2. Open the Ubuntu terminal of WSL2 and work in your Linux home directory. Avoid building and reading video frames on mounted drives such as `/mnt/c/`.
3. If WSL2 has little memory, merge the following into `%USERPROFILE%\.wslconfig` on Windows. Leave enough memory for Windows and the GPU driver.

   ```ini
   [wsl2]
   memory=12GB
   swap=8GB
   ```

4. Save your work, run `wsl --shutdown` in PowerShell and reopen Ubuntu. Run all later commands in Ubuntu and open the pages in a Windows browser.

</details>

In a Linux terminal, check the architecture, the GPU and the free space in your home directory.

```bash
uname -sm
nvidia-smi --query-gpu=name,compute_cap,memory.total --format=csv
df -h "$HOME"
```

The first line should read `Linux x86_64`. If the GPU does not show up, fix the driver before you go on.

## 2. Download and install

The commands below use Ubuntu as the example. Skip the first two lines if Git is already installed.

```bash
sudo apt-get update
sudo apt-get install -y git
cd ~
git clone https://github.com/tuquai/tuqu-avatar.git
cd tuqu-avatar
scripts/install.sh
```

Confirm the prompts during installation. The script checks system libraries and FFmpeg, installs uv and Rust if needed, builds the release version, prepares Ditto lip sync, VoxCPM speech synthesis, SenseVoice speech input and RIFE frame interpolation, and finally writes `config.env`. Once you see `Done`, you can start it.

- **To only try reading on this machine**, replace the last line with `scripts/install.sh check build ditto services rife config` to skip Pi and the LAN rehearsal room.
- **If you need Pi or the rehearsal room**, check the version with `node -v` first. The script skips both when Node.js is missing or too old. After installing a suitable version, run `scripts/install.sh pi rehearsal` to add them.
- **If a download is interrupted**, run `scripts/install.sh` again once the network is back. If you already have a Ditto environment, run `export DITTO_HOME=/actual/path` before installing.

## 3. Set the ports and start

For a single machine you can keep the defaults. To change them, edit `config.env` in the repository root and keep the other paths the install script wrote.

| Setting | Default | Purpose |
| --- | --- | --- |
| `TUQU_AVATAR_HOST` | `127.0.0.1` | Only this machine can reach the main program |
| `TUQU_AVATAR_PORT` | `18230` | The port you open in the browser |
| `VOXCPM_PORT` | `18808` | Internal speech synthesis service |
| `STT_PORT` | `18809` | Internal speech recognition service |
| `TUQU_AVATAR_REHEARSAL` | `1` | Starts the rehearsal room automatically when it is installed. Set to `0` to turn off LAN rehearsal |

The management pages can operate on local files and models; do not expose them to the internet. The rehearsal room listens on the LAN address separately; only turn it on in a trusted network.

Run the following in the repository root and keep the terminal open.

```bash
./run.sh
```

When you see `ready:`, open the address the terminal prints; by default it is the [preview page](http://127.0.0.1:18230/console.html). The first start downloads SenseVoice (about 1 GB) and VoxCPM2 (about 4.7 GB); wait for `speech: warmed up` before trying a read. Warm-up is skipped when an existing speech service is reused. If you changed the main port, change the port in all the local links below as well.

## 4. Import your first host

The repository does not ship a ready-to-play host. Keep the local service running and import one in either way.

- **Import from Tuqu (recommended).** [Sign up for tuqu.ai](https://tuqu.ai/login?mode=register) and log in to the [host studio](https://tuqu.ai/avatar/studio). Generate the host's look and video clips online, or **claim a free host** from the host roster, then click 「导入本机」 (Import to this machine). Hosts imported from Tuqu can also send photos while chatting; see [step 7](#7-let-the-host-send-photos-in-chat-optional). If you changed the port, first set 「本机导入地址」 (Local import address) to the actual import page address. Do not share the import link.
- **Import from a local folder.** Prepare a complete directory following the [avatar package spec](docs/avatar-package.md) and put it in `data/packages/<id>/`, for example `data/packages/lin/avatar.json` with the asset files in the same directory. Open [Import host](http://127.0.0.1:18230/import.html) and click 「扫描并导入」 (Scan and import), or wait about 15 seconds for the automatic scan.

Importing registers the lip sync on this machine. When it finishes, refresh the preview page and check that the new host appears in the host list. Only import assets you trust, and check the character prompt before enabling tools.

## 5. Have the host read its first line

1. On the [preview page](http://127.0.0.1:18230/console.html), choose the host under 「监视器」 (Monitor), click 「连接」 (Connect) and wait for the picture.
2. Under 「声音」 (Voice), choose VoxCPM2. A host speaks with the voice its package brought, or with any saved voice (another host's, say). To make a new one, upload a 5 to 20 second reference recording to clone, or click 「AI 按人设设计声音」 (design a voice from the persona) and pick one of three samples (「换一批」 gives three more). A new voice either replaces the host's current voice of its own (the package's included) or is kept beside it as "<host name>-2"; live, read-aloud videos and the rehearsal room all use it. 「AI 按人设写套话」 in the same panel writes the host's lead-in words, lines before a search and catchphrases, and records them ahead in the current voice. Lead-in words are on by default and can be turned off per host.
3. Under 「说话」 (Speak), choose 「照稿朗读」 (Read script) and leave 「AI 编排情绪/动作/停顿」 (AI direction of mood, actions and pauses) unchecked.
4. Enter 「你好，欢迎来到我的直播间。今天我们先试试声音和口型。」 (Hello, welcome to my live room. Today let's try the voice and lip sync first.) and click 「发送」 (Send) or press `Ctrl + Enter`.

If you hear the whole line and see the host's mouth move with the voice, the local setup is done. To record a script as a downloadable video, open [Talking-head video](http://127.0.0.1:18230/video.html).

## 6. Set up AI replies and live streaming (optional)

Open [Settings](http://127.0.0.1:18230/settings.html) and choose a mode under 「主播接管模式与 Pi 设置」 (Host takeover mode and Pi settings).

| Mode | Setup |
| --- | --- |
| API takeover | Enter your provider's key in 「大模型的 API key」 (LLM API key) and click outside the input to save. Under 「每件事用哪个模型」 (Which model for each task), find 「直播回复」 (Live replies) and choose the provider and model |
| Pi takeover | Make sure Pi is installed, then choose the provider and model. Subscription users log in following the on-screen prompts; others enter an API key as prompted. Only enable the tool permissions you need |

Make sure the settings are saved, go back to the preview page, switch 「照稿朗读」 (Read script) to 「AI 回复」 (AI reply) and send 「请用一句话介绍自己」 (Please introduce yourself in one sentence). Providers may charge by usage.

When you are ready to go live, follow the [OBS live guide](docs/live.md) to pair the host and set up streaming and live comments. You can also check audio and video sync on your phone first in the [LAN rehearsal room](services/rehearsal/README.md).

## 7. Let the host send photos in chat (optional)

In AI reply mode, hosts imported from Tuqu can generate images through tuqu.ai. The host keeps talking as usual, and the picture arrives in the chat about half a minute later.

| A selfie from Dafeiyu | Dafeiyu's group photo with a viewer |
|:---:|:---:|
| <img src="https://cdn.axiig.com/2026/12/65d6d5a889a2f716a655c9a2d96af959.jpg" alt="Dafeiyu taking a selfie by the pool" height="300"> | <img src="https://cdn.axiig.com/2026/12/0b34f8cf68319afd51db1e58bc6a4a2e.jpg" alt="Dafeiyu in a group photo with a viewer" height="300"> |

| Say to the host | The host will |
| --- | --- |
| "Take a photo of yourself at the beach and show me" | Take a selfie, with the host in the picture |
| "Draw me an orange cat sunbathing on a windowsill" | Draw a picture |
| Send a picture and say "Change the background to snowy mountains" | Edit the viewer's picture |
| Send a photo of yourself and say "Let's take a photo together" | Combine the viewer and the host into one group photo |

To turn it on:

1. Import the host with "Import from Tuqu" in step 4.
2. [Sign up for tuqu.ai](https://tuqu.ai/login?mode=register) and create a key with **full permissions** at [tuqu.ai/keys](https://tuqu.ai/keys).
3. Open [Settings](http://127.0.0.1:18230/settings.html), scroll to the bottom, paste the key into 「tuqu.ai（聊天作图）」 (tuqu.ai, images in chat) and click outside the input to save.
4. Turn on AI replies as in step 6, go back to the preview page and tell the host 「拍一张照片给我看看」 (Take a photo and show me).

Generating images uses credits from your tuqu.ai account. Local avatar packages you prepare yourself do not support images in chat.

## Daily start, stop and troubleshooting

When running in the foreground, press `Ctrl+C` to stop. To run in the background, use the commands below as needed.

```bash
./run.sh start     # start in the background
./run.sh status    # show processes and main program health
./run.sh logs      # show the last 100 lines of the background log
./run.sh restart   # restart the background service after editing config.env
./run.sh stop      # stop the background service
```

| Symptom | What to do |
| --- | --- |
| A port is reported as in use | Change that port in `config.env` according to the log, then start again. Healthy VoxCPM or STT services already running are reused |
| The host list is empty | On the import page, click 「扫描并导入」 (Scan and import) to see the error. Check that the directory name matches the `id` in `avatar.json`, then refresh and reconnect after importing |
| Picture but no sound | Uncheck 「静音监听」 (Mute monitor), and check the log for the first model download and speech warm-up. If you see `speech warm-up failed`, check the speech service first |
| The picture stutters while speaking | Lower the quality on the settings page and reconnect. If the startup message says a debug build is used, run `scripts/install.sh build` and restart |

## Data and development

Back up `config.env`, `.env`, `data/`, `motion/`, `LiveTalking/data/` and `services/voxcpm/saved_voices/` separately. They may contain keys, recordings and personal assets; do not commit them to Git. Model weights are downloaded separately by the install script; see "License" below for their terms.

Advanced environment variables are listed in [config.env.example](config.env.example); put the ones you need in `.env`. When running the main program directly, use `--repo-dir` or `REPO_DIR` to switch the data root. Copy `LiveTalking/config.yaml` and `LiveTalking/avatars/moods.json` to the same paths in the new directory first.

```bash
scripts/install-pi.sh
cargo test --locked
tools/ditto_env.sh python -m unittest discover -s tests_py
node --test tests/web/live-events.test.cjs
# Needs Playwright and its browsers; the rehearsal regression also needs REHEARSAL_SETUP pointing at the setup page of a separate synthetic test stream
scripts/web-tests.sh
```

## Community

If you run into problems or want to share live streaming experience, join our [Discord server](https://discord.gg/jWS9rtNen), or scan the code with WeChat to join the discussion group. Follow [@tuqu_AI](https://x.com/tuqu_AI) on X for new releases and feature updates.

<img src="https://github.com/user-attachments/assets/59c2232e-bf8b-4120-9db2-e7ef648b2c7f" alt="QR code for the Tuqu Avatar WeChat discussion group" width="240">

## License

This project is released under the [GNU AGPL-3.0](LICENSE). You may use, modify and distribute it freely; if you modify it and provide it to others as a network service, you must publish the modified source code under the same license.

Third-party code in the repository, and the models and components downloaded during installation, each follow their own licenses; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Note in particular that the InsightFace face detection model bundled with Ditto is for non-commercial research only; confirm the license yourself before commercial use. Host assets are not covered by this license; they follow the terms of their source.
