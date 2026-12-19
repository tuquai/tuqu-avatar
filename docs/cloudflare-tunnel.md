# 自助公网直播：创建 Cloudflare API token

自助公网直播用 Cloudflare Tunnel 把本机试播间的观众页开放到公网，观众用你的域名（例如 `live.example.com`）就能观看、发弹幕、送礼物。图趣千颜用你提供的 API token 自动完成三件事：

1. 在你的 Cloudflare 账户里建一条隧道，名字是 `tuqu-avatar-` 加 8 位随机字符，以后重复使用。
2. 在你选的一级域名下添加一条 CNAME 记录，把你填的二级域名指向这条隧道。
3. 在本机运行 cloudflared，把公网请求转到试播间的观众页。

主人设置页、推流地址和推流密钥只在本机和局域网可用，公网访问不到。

## 开始前准备

- 一个 Cloudflare 账号。
- 至少一个已经加入 Cloudflare、状态为 **Active** 的域名，也就是域名的 nameserver 已经改成 Cloudflare 给你的那两个。
- 本机试播已经可用：开播页「本机试播」能打开试播设置页。
- 本机装好 cloudflared，在终端运行 `cloudflared --version` 能看到版本号（安装方法见下一节）。

## 安装 cloudflared

官方下载页：<https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/>

| 系统 | 安装方法 |
| --- | --- |
| macOS | `brew install cloudflared` |
| Debian / Ubuntu（x86_64） | 下载 `https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64.deb`，再运行 `sudo dpkg -i cloudflared-linux-amd64.deb`；ARM 机器换成 `cloudflared-linux-arm64.deb` |
| Windows | 从 <https://github.com/cloudflare/cloudflared/releases> 下载 `cloudflared-windows-amd64.msi` 安装。Windows 上不会自动更新，需要隔一段时间手动更新 |

装好后重启主播服务（`./run.sh restart`）。cloudflared 不在 PATH 里时，可以在 `config.env` 里写 `CLOUDFLARED=/完整/路径/cloudflared`。

不需要运行 `cloudflared service install`，也不用登录 cloudflared：图趣千颜开播时自己启动它，停播时停掉。

## 需要哪些权限

只给下面三项，不要多给，也不要使用 Global API Key。

| 权限 | 用途 |
| --- | --- |
| **Account → Cloudflare Tunnel → Edit** | 创建隧道，设置隧道把请求转给本机的哪个地址 |
| **Zone → DNS → Edit** | 在你的域名下添加指向隧道的 CNAME 记录 |
| **Zone → Zone → Read** | 列出这个 token 能用的一级域名，供你在开播页选择 |

## 一步步创建 token

以下按钮名称来自 Cloudflare 官方文档《Create API token》（2026 年 12 月）。后台界面更新后，名称可能略有不同。

1. 登录 [Cloudflare 后台](https://dash.cloudflare.com/profile/api-tokens/)，进入 **My Profile → API Tokens**。如果你的后台是新版设置界面，点右上角头像 → **Settings**，再选 **User settings → API credentials → API tokens**。
2. 点 **Create token**。
3. 在模板列表里选 **Start from scratch**（从空白开始），不要选现成的模板。
4. **Token name** 填一个能认出来的名字，例如 `tuqu-avatar 公网直播`。
5. 添加 **Account** 权限：选择 **Cloudflare Tunnel**，级别选 **Edit**。账户范围选 **Include**，再选你的账户。
6. 添加两条 **Zone** 权限：**DNS → Edit** 和 **Zone → Read**。域名范围选 **Include**，可以选 **All zones**（所有域名），也可以只选你打算用来直播的那个域名。只选一个更安全。
7. 可选：在 **Token expiration** 设置有效期。在 **Client IP address filtering** 填本机的公网 IP，这个 token 就只能从本机使用。
8. 点 **Continue to summary**，检查权限是否就是上面三项，然后点 **Create token**。
9. 复制生成的 token。**它只显示这一次**，关掉页面后就看不到了，丢了只能重新创建。

## 填到设置页并检查

1. 打开图趣千颜的设置页，在「Cloudflare（自助公网直播）」一栏粘贴 token，点到别处就会自动保存。
2. 点「检查 token」。正常时会列出这个 token 能用的一级域名。
3. 如果显示有问题，按提示处理：

| 提示 | 原因和处理 |
| --- | --- |
| token 无效、已停用或已过期 | 复制时少了字符，或者 token 已被删除、已过期。重新创建一个 |
| 缺少 Zone → Zone → Read 权限 | 第 6 步少加了 **Zone → Read** |
| 没有可用的域名 | 第 6 步的域名范围没选上你的域名，或者域名还不是 Active 状态 |
| 缺少 Account → Cloudflare Tunnel → Edit 权限 | 第 5 步少加了 **Cloudflare Tunnel → Edit**，或者账户范围没选你的账户 |

**Zone → DNS → Edit** 要真正添加记录时才能确认。如果开始公网直播时提示添加 DNS 记录被拒绝，就是第 6 步少加了 **DNS → Edit**。

也可以在终端自己检查 token 是否有效（把 `<API_TOKEN>` 换成你的 token）：

```
curl "https://api.cloudflare.com/client/v4/user/tokens/verify" \
  --header "Authorization: Bearer <API_TOKEN>"
```

返回里 `"status": "active"` 表示 token 有效。

## 开始公网直播

1. 打开开播页，先完成「本机试播」，确认显示「试播间已就绪」。
2. 往下看「自助公网直播」：填一个二级域名（例如 `live`），在右边选一级域名，下方会显示观众要打开的地址。
3. 点「开始公网直播」。第一次会建隧道、添加 DNS 记录，一般十几秒；提示「公网直播中」后，复制公网观看链接发给观众。
4. 点「推到本机试播间」让 OBS 推流，观众就能看到画面。公网观众用兼容播放，比局域网慢几秒。OBS 的关键帧间隔不影响公网延迟：试播间会转成每秒一个关键帧再切片。
5. 播完点「停止公网直播」。

以下情况会自动关闭：OBS 断流超过 10 分钟；主播服务重启或退出。再开时点一次「开始公网直播」即可，隧道会复用。

停止后 DNS 记录还在（下次用同一个名字直接复用），观众打开会看到 Cloudflare 的错误页。换一个二级域名开播时，旧名字的记录会被删掉。不再使用时，可以在 Cloudflare 控制台里手动删除这条 DNS 记录，以及名字以 `tuqu-avatar-` 开头的隧道。

## 安全须知

- token 保存在本机的 `data/settings.json`，只有当前用户能读。拿到它的人能改你域名的 DNS、能建隧道，不要发给别人，也不要截图外传。
- 怀疑泄露时，到 **API Tokens** 页面删除这个 token，再新建一个。
- 图趣千颜不会覆盖你已有的 DNS 记录。你填的二级域名如果已经有记录，而且不是指向图趣千颜的隧道，会提示你换一个名字。
- 公网观众发的弹幕会交给主播回复，使用你在设置页配置的大模型 API，可能产生费用。每位观众 4 秒内只能发一条，全场最多排队 6 条，主播一次只回一条，但人多、播得久时费用仍会增加。
