# 用 OBS 开播

先按 [安装指南](../README.md) 导入主播并完成一次照稿朗读。需要自动回复弹幕时，请先配置直播模型。以下链接使用默认端口。

1. 打开 [直播控制台](http://127.0.0.1:18230/stream.html)。在装 OBS 的电脑上打开 OBS 28 或更新版本，在「工具 → WebSocket 服务器设置」开启服务器，把密码填进页面，点「一键配置 OBS」。页面会设好 720×1280 竖屏或 1280×720 横屏画布，新建「图趣千颜」场景和主播浏览器源，声音交给 OBS 控制。连不上 OBS 时，页面给出手动添加的地址和步骤。
2. （可选）安装试播间后，点「推到本机试播间」，用同一局域网的手机打开观看链接，检查画面、声音和口型。音画校准、模拟弹幕和礼物见 [试播间说明](../services/rehearsal/README.md)。
3. 在直播控制台的「直播平台」里选平台（抖音、快手、Facebook、YouTube、TikTok、Twitch、哔哩哔哩、X、小红书、视频号、Instagram，或自定义 RTMP，例如淘宝直播），按卡片提示到平台拿推流地址和推流码，填入后开始推流。推流码只写进 OBS，页面不保存。各平台能否用 OBS 推流以平台规则为准。
4. 在直播控制台第 05 项「弹幕与礼物」选弹幕来源。在控制台第 04 项选择平台后，会自动换成对应的来源：
   - **TikTok**：在本机运行 TikFinity 桌面版。
   - **Twitch**：填频道名。不用登录，只读公开聊天，Bits 和订阅也会识别。
   - **YouTube、Facebook、Instagram、X、Kick 等**：通过 Social Stream Ninja（开源浏览器扩展），填它的 Session ID。弹幕会经过它的服务器转发。
   - **抖音、快手、B 站、视频号、小红书等**：这些平台没有给个人主播开放弹幕接口，图趣千颜不内置读取。可以用任何能读到弹幕的工具，把事件 POST 到本机接口 `/api/live/events`，格式见下文。

   礼物后的表演也在第 05 项设置。
5. 在同一项的「02 / 开启互动」里选好自动回弹幕、自动谢礼物，点「开启互动」，主播开始回复弹幕、感谢礼物。不需要打开预览页；直播时保持直播控制台打开，只开一个。本机试播间和公网直播间的弹幕由试播间自己转给主播，不需要在这里开启。

本机接口每次接受一条事件，或最多 50 条组成的数组：

```bash
curl -X POST http://127.0.0.1:18230/api/live/events -H 'Content-Type: application/json' \
  -d '[{"kind":"chat","name":"小鱼","text":"主播今天唱什么？","platform":"douyin"},
       {"kind":"gift","name":"阿蓝","gift":"小心心","count":3,"platform":"douyin"}]'
```

`kind` 是 `chat`（要有 `text`）或 `gift`（`gift` 和 `count`）。`name`、`sender`、`id`、`platform` 可选，带 `id` 的重复事件会被合并。只接受本机或局域网程序直接发送：带其他网站 Origin 的请求，以及经过代理转发的请求，都会被拒绝。返回的 `listening` 表示直播控制台是否已经开启互动、正在接收。

OBS 和图趣千颜通常在同一台电脑上。OBS 在另一台电脑时，要在 `config.env` 写 `TUQU_AVATAR_HOST=0.0.0.0` 并用 `./run.sh` 重启，再在 OBS 那台电脑打开 `http://<本机局域网 IP>:18230/stream.html`。这样局域网里任何人都能打开预览页和设置页（设置页可修改模型和工具权限），只在可信网络里这样做。

## 手机访问与 WSL2

试播间有独立的观看链接，仅观看试播无需开放主程序。使用手机摄像头或麦克风时，请使用启动日志中的 HTTPS 地址并确认证书受信任。主程序监听局域网时，默认 HTTPS 端口为 HTTP 端口加 10，可在 `config.env` 中通过 `TUQU_AVATAR_HTTPS_PORT` 调整。

WSL2 用户如果能在 Windows 本机打开页面，但手机无法访问，可尝试在 Windows 的 `%USERPROFILE%\.wslconfig` 中为 `[wsl2]` 设置 `networkingMode=mirrored`，保存工作后在 PowerShell 执行 `wsl --shutdown`，重新打开 Ubuntu 并启动服务。仅在可信网络放行所需的[试播端口](../services/rehearsal/README.md)。
