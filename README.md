# 图趣千颜 · Tuqu Avatar

**简体中文** · [English](README.en.md) · [日本語](README.ja.md)

在本机运行数字人主播，输入一段文字就能看见主播开口朗读。你也可以录制口播视频、接入大模型回答问题，或把主播作为 OBS 浏览器源用于直播。在 [tuqu.ai](https://tuqu.ai/avatar/studio) 生成的主播还能在聊天时自拍、画画、帮观众修图，或者和观众合影。

[产品介绍](https://tuqu.ai/avatar) · [主播生成器](https://tuqu.ai/avatar/studio) · [注册 tuqu.ai](https://tuqu.ai/login?mode=register) · [素材包规范](docs/avatar-package.md) · [OBS 开播指南](docs/live.md) · [X (@tuqu_AI)](https://x.com/tuqu_AI) · [Discord](https://discord.gg/jWS9rtNen) · [微信交流群](#交流群)

**真机演示**（iPhone 浏览器打开局域网里的主播页）：

| 露娜：语音聊天，表演才艺时变身换装（2 分 19 秒） | 大肥鱼：中文、英文、日文对话（1 分 26 秒） |
|:---:|:---:|
| https://github.com/user-attachments/assets/1ea78920-83b1-43df-87eb-1d4b4efac12d | https://github.com/user-attachments/assets/e99851f6-f64b-4130-83d4-e0a51839d197 |

**第一次使用，先完成第 1 到 5 步。** 你需要一个主播。最省事的方式是[注册 tuqu.ai](https://tuqu.ai/login?mode=register)，在主播生成器里在线生成主播的形象和视频片段，再一键导入本机。也可以按素材包规范自己准备。只照稿朗读时，不需要大模型 API Key 或 OBS。

## 1. 检查系统要求

| 项目 | 要求与建议 |
| --- | --- |
| 操作系统 | Linux x86_64，推荐 Ubuntu 22.04 或 24.04。Windows 11 用户请在 WSL2 的 Ubuntu 中安装和运行 |
| 显卡 | NVIDIA 显卡，CUDA 计算能力至少 8.0。已测试 RTX 30 / 40 系列。计算能力 10.0 及以上的显卡可能无法加载 Ditto 的 TensorRT 8.6 引擎 |
| 磁盘 | 建议至少留出 30 GB。Ditto 约 13 GB，语音环境约 7 GB，模型、素材和录像还会占用空间 |
| 内存 | 同时运行口型、语音合成和语音识别时，建议给 WSL2 分配至少 12 GB 系统内存 |
| 网络 | 安装和首次启动需要联网下载依赖和模型，请确认可以访问 GitHub、Hugging Face、PyTorch 和 NVIDIA 软件源 |
| 可选组件 | Pi 和局域网试播间需要 Node.js ≥ 22.19.0。使用 OBS 一键配置需要 OBS Studio 28 或更新版本 |

<details>
<summary>Windows 11 用户先看这里</summary>

1. 在 Windows 中安装或更新 NVIDIA 显卡驱动。WSL2 内无需另装 Linux 显卡驱动。
2. 打开 WSL2 的 Ubuntu 终端，在 Linux 主目录下操作。避免在 `/mnt/c/` 等挂载盘编译和读取视频帧。
3. 如果 WSL2 可用内存偏少，可在 Windows 的 `%USERPROFILE%\.wslconfig` 中合并以下配置。请给 Windows 和显卡驱动留足内存。

   ```ini
   [wsl2]
   memory=12GB
   swap=8GB
   ```

4. 保存工作后，在 PowerShell 执行 `wsl --shutdown`，重新打开 Ubuntu。后面的命令都在 Ubuntu 执行，页面用 Windows 浏览器打开。

</details>

在 Linux 终端检查架构、显卡和主目录剩余空间。

```bash
uname -sm
nvidia-smi --query-gpu=name,compute_cap,memory.total --format=csv
df -h "$HOME"
```

第一行应为 `Linux x86_64`。如果看不到显卡，先解决驱动问题，再继续安装。

## 2. 下载并安装

以下命令以 Ubuntu 为例。已装 Git 可跳过前两行。

```bash
sudo apt-get update
sudo apt-get install -y git
cd ~
git clone https://github.com/tuquai/tuqu-avatar.git
cd tuqu-avatar
scripts/install.sh
```

安装时按提示确认。脚本会检查系统库和 FFmpeg，按需安装 uv 和 Rust，编译 release 版本，准备 Ditto 口型、VoxCPM 语音合成、SenseVoice 语音输入和 RIFE 补帧，最后生成 `config.env`。看到 `Done` 后即可启动。

- **只想本机试读**时，可以把最后一行换成 `scripts/install.sh check build ditto services rife config`，跳过 Pi 和局域网试播间。
- **需要 Pi 或试播间**时，先用 `node -v` 检查版本。Node.js 缺失或过旧时脚本会跳过这两项。安装合适版本后执行 `scripts/install.sh pi rehearsal` 即可补装。
- **下载中断**时，恢复网络后重新执行 `scripts/install.sh`。已有 Ditto 环境可在安装前执行 `export DITTO_HOME=/实际路径`。

## 3. 设置端口并启动

单机使用可以直接保留默认值。需要调整时，编辑仓库根目录的 `config.env`，保留安装脚本写入的其他路径。

| 配置项 | 默认值 | 用途 |
| --- | --- | --- |
| `TUQU_AVATAR_HOST` | `127.0.0.1` | 仅允许本机访问主程序 |
| `TUQU_AVATAR_PORT` | `18230` | 浏览器访问的端口 |
| `VOXCPM_PORT` | `18808` | 内部语音合成服务 |
| `STT_PORT` | `18809` | 内部语音识别服务 |
| `TUQU_AVATAR_REHEARSAL` | `1` | 已安装试播间时自动启动。设为 `0` 可关闭局域网试播 |

管理页面可以操作本地文件和模型，请勿暴露到公网。试播间单独监听局域网地址，只在可信网络中开启。

在仓库根目录运行以下命令，保持终端打开。

```bash
./run.sh
```

看到 `ready:` 后，打开终端给出的地址，默认为 [预览页](http://127.0.0.1:18230/console.html)。首次启动会下载 SenseVoice（约 1 GB）和 VoxCPM2（约 4.7 GB），建议等到 `speech: warmed up` 再试读。复用已有语音服务时会跳过预热。若修改了主端口，下面所有本机链接也要换成对应端口。

## 4. 导入第一个主播

仓库不附带可直接播放的主播。保持本地服务运行，任选一种方式导入。

- **从图趣导入（推荐）**。[注册 tuqu.ai](https://tuqu.ai/login?mode=register) 并登录 [主播生成器](https://tuqu.ai/avatar/studio)，在线生成主播的形象和视频片段，或在主播团**领取免费主播**，然后点击「导入本机」。从图趣导入的主播还能在聊天时发照片，见[第 7 步](#7-让主播在聊天时发照片可选)。如果改过端口，先把「本机导入地址」改为实际的导入页地址。请勿分享导入链接。
- **从本地文件夹导入**。按 [素材包规范](docs/avatar-package.md) 准备完整目录，放入 `data/packages/<id>/`，例如 `data/packages/lin/avatar.json` 和同目录下的素材文件。打开 [导入主播](http://127.0.0.1:18230/import.html)，点击「扫描并导入」，也可以等待约 15 秒自动扫描。

导入时会在本机注册口型。完成后刷新预览页，确认形象列表里出现了新主播。只导入可信素材，启用工具前请检查角色提示词。

## 5. 让主播读第一句话

1. 在 [预览页](http://127.0.0.1:18230/console.html) 的「监视器」选择主播，点击「连接」，等待画面出现。
2. 在「声音」选择 VoxCPM2。主播默认用素材包自带的声音，也可以选语音库里的任何声音（比如另一个主播的）；想做新声音，可以上传一段 5–20 秒的参考录音来克隆，或点「AI 按人设设计声音」，从 3 个试听里挑一个（不满意就「换一批」）。新声音可以覆盖主播当前用的自己的声音（包括素材包带的），或以「主播名-2」并存，保存后直播、口播视频和试播间都会用它。同一面板的「AI 按人设写套话」会生成垫话、查资料前的过渡句和口头禅，并用当前声音提前录好；垫话默认开启，可以按主播关闭。
3. 在「说话」选择「照稿朗读」，保持「AI 编排情绪/动作/停顿」未勾选。
4. 输入「你好，欢迎来到我的直播间。今天我们先试试声音和口型。」点击「发送」或按 `Ctrl + Enter`。

能听到完整台词，并看到主播随声音开口，就完成了本机设置。要把台词录成可下载的视频，打开 [口播视频](http://127.0.0.1:18230/video.html)。

## 6. 设置 AI 回复和直播（可选）

打开 [设置](http://127.0.0.1:18230/settings.html)，在「主播接管模式与 Pi 设置」选择一种方式。

| 模式 | 设置步骤 |
| --- | --- |
| API 接管 | 在「大模型的 API key」填写服务商的密钥，点击输入框外保存。到「每件事用哪个模型」找到「直播回复」，选择对应服务商和模型 |
| Pi 接管 | 确认已安装 Pi，选择服务商和模型。按页面提示登录、填写 API Key 或选择本地模型。只开启需要的工具权限 |

**用 Pi 连接本地模型。** 在 `data/pi/agent/models.json` 的 `providers` 中添加 `local`，保留已有供应商。下面的示例适用于只监听本机、无需密钥的 OpenAI 兼容接口，`local` 是 Pi 所需的占位密钥。把端口和模型名换成实际值，刷新设置页，选择「Pi 接管」→「本地模型（OpenAI 兼容）」。若服务支持图片输入，把 `input` 设为 `["text", "image"]` 即可开启「看画面」。

```json
{
  "providers": {
    "local": {
      "baseUrl": "http://127.0.0.1:18182/v1",
      "api": "openai-completions",
      "apiKey": "local",
      "models": [{ "id": "qwen4-35b-a3b", "input": ["text"] }]
    }
  }
}
```

确认设置已保存，回到预览页，把「照稿朗读」切换为「AI 回复」，发送「请用一句话介绍自己」。服务商可能按用量计费。

准备开播时，按 [OBS 开播指南](docs/live.md) 配对主播、设置推流和弹幕。也可以先用 [局域网试播间](services/rehearsal/README.md) 在手机上检查音画同步。

## 7. 让主播在聊天时发照片（可选）

在 AI 回复模式下，从图趣导入的主播可以通过 tuqu.ai 出图。主播嘴上照常回话，图片约半分钟后发到聊天里。

| 大肥鱼发来的自拍 | 大肥鱼和观众的合影 |
|:---:|:---:|
| <img src="https://cdn.axiig.com/2026/12/65d6d5a889a2f716a655c9a2d96af959.jpg" alt="大肥鱼在泳池边的自拍" height="300"> | <img src="https://cdn.axiig.com/2026/12/0b34f8cf68319afd51db1e58bc6a4a2e.jpg" alt="大肥鱼和观众的合影" height="300"> |

| 对主播说 | 主播会 |
| --- | --- |
| 「拍一张你在海边的照片给我看看」 | 自拍一张，照片里就是主播本人 |
| 「帮我画一只在窗台上晒太阳的橘猫」 | 画一张图 |
| 发来一张图片，说「把背景换成雪山」 | 修改观众发来的图 |
| 发来一张自己的照片，说「我们合个影吧」 | 把观众和主播合成一张合影 |

开启方法：

1. 用第 4 步「从图趣导入」的方式导入主播。
2. [注册 tuqu.ai](https://tuqu.ai/login?mode=register)，在 [tuqu.ai/keys](https://tuqu.ai/keys) 创建一个**完整权限**的 key。
3. 打开 [设置](http://127.0.0.1:18230/settings.html)，拉到最下面，把 key 粘贴到「tuqu.ai（聊天作图）」，点击输入框外保存。
4. 按第 6 步开启 AI 回复，回到预览页对主播说「拍一张照片给我看看」。

出图会消耗 tuqu.ai 账号的积分。自己准备的本地素材包不支持聊天出图。

## 日常启停与排查

前台运行时按 `Ctrl+C` 停止。需要后台运行时，按需使用以下命令。

```bash
./run.sh start     # 后台启动
./run.sh status    # 查看进程和主程序健康状态
./run.sh logs      # 查看最近 100 行后台日志
./run.sh restart   # 修改 config.env 后重启后台服务
./run.sh stop      # 停止后台服务
```

| 现象 | 处理方法 |
| --- | --- |
| 提示端口占用 | 按日志中的端口号修改 `config.env`，再启动。已有健康的 VoxCPM 或 STT 服务会被复用 |
| 主播列表为空 | 在导入页点「扫描并导入」查看错误。检查目录名与 `avatar.json` 中的 `id` 是否一致，导入后刷新并重新连接 |
| 有画面但没有声音 | 取消「静音监听」，检查首次模型下载和语音预热日志。看到 `speech warm-up failed` 时先检查语音服务 |
| 说话时画面卡顿 | 在设置页降低画质并重新连接。若启动提示使用 debug 版本，执行 `scripts/install.sh build` 后重启 |

## 数据与开发

请单独备份 `config.env`、`.env`、`data/`、`motion/`、`LiveTalking/data/` 和 `services/voxcpm/saved_voices/`。其中可能包含密钥、录音和个人素材，请勿提交到 Git。模型权重由安装脚本另行下载，授权见下方「许可证」。

高级环境变量见 [config.env.example](config.env.example)，按需写入 `.env`。直接运行主程序时，可用 `--repo-dir` 或 `REPO_DIR` 切换数据根目录。先将 `LiveTalking/config.yaml` 和 `LiveTalking/avatars/moods.json` 按原路径复制到新目录。

```bash
scripts/install-pi.sh
cargo test --locked
tools/ditto_env.sh python -m unittest discover -s tests_py
node --test tests/web/live-events.test.cjs
# 需安装 Playwright 和配套浏览器，试播回归还需将 REHEARSAL_SETUP 指向独立合成测试流的设置页
scripts/web-tests.sh
```

## 交流群

使用中遇到问题、想交流开播经验，欢迎加入 [Discord 频道](https://discord.gg/jWS9rtNen)，或用微信扫码加入讨论群。新版本和功能更新会发在 X 上的 [@tuqu_AI](https://x.com/tuqu_AI)。

<img src="https://github.com/user-attachments/assets/59c2232e-bf8b-4120-9db2-e7ef648b2c7f" alt="图趣千颜微信讨论群二维码" width="240">

## 许可证

本项目以 [GNU AGPL-3.0](LICENSE) 发布。你可以自由使用、修改和分发；如果修改后通过网络向他人提供服务，需要以同样的许可证公开修改后的源码。

仓库中包含的第三方代码，以及安装时下载的模型和组件，各自遵循自己的许可证，详见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。其中需要特别注意：Ditto 附带的 InsightFace 人脸检测模型仅限非商业研究使用，商业用途请先自行确认授权。主播素材不在本许可证范围内，以素材来源的约定为准。
