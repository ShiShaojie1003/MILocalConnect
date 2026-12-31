# MILocalConnect

> 非官方项目，与小米公司无隶属、合作、授权或背书关系。相关产品名称与商标归各自权利人所有。

**MILocalConnect** 是面向 **Windows 11** 的纯 Rust 原生客户端：基于 **Rust + GPUI**，**无需 Electron、WebView 或 XAML**，也不依赖官方「小米互联服务.app」。单个 `MILocalConnect.exe` 即可与 HyperOS 的「小米互传」「妙享桌面」、跨设备剪贴板和通知同步互通，并兼容 **LocalSend v2**。

<p align="center">
  <img src="pic/windows/windows-overview.png" alt="MILocalConnect Windows 客户端：概览页" width="760">
</p>

## 界面预览

所有界面均取自当前版本实际渲染结果（内置离屏截图模式）；截图中的 IP、设备 DID、证书指纹、账号及设备型号等已做模糊处理。

### 主窗口

| 概览 | 设备雷达 |
| --- | --- |
| <img src="pic/windows/windows-overview.png" alt="概览页" width="420"> | <img src="pic/windows/windows-radar.png" alt="设备雷达页" width="420"> |
| **文件传输** | **剪贴板** |
| <img src="pic/windows/windows-transfers.png" alt="文件传输页" width="420"> | <img src="pic/windows/windows-clipboard.png" alt="剪贴板页" width="420"> |
| **通知** | **妙享桌面** |
| <img src="pic/windows/windows-notifications.png" alt="通知页" width="420"> | <img src="pic/windows/windows-desktop.png" alt="妙享桌面页" width="420"> |
| **手机相机** | **设置** |
| <img src="pic/windows/windows-camera.png" alt="手机相机页" width="420"> | <img src="pic/windows/windows-settings-general.png" alt="设置页：常规" width="420"> |

### 设置子页

| 常规 | 协议 |
| --- | --- |
| <img src="pic/windows/windows-settings-general.png" alt="设置：常规" width="420"> | <img src="pic/windows/windows-settings-protocol.png" alt="设置：协议" width="420"> |
| **账号** | **诊断** |
| <img src="pic/windows/windows-settings-account.png" alt="设置：账号" width="420"> | <img src="pic/windows/windows-settings-diagnostics.png" alt="设置：诊断" width="420"> |
| **接收与悬浮岛** | **关于** |
| <img src="pic/windows/windows-settings-receive.png" alt="设置：接收与悬浮岛" width="420"> | <img src="pic/windows/windows-settings-about.png" alt="设置：关于" width="420"> |

### 托盘面板与悬浮岛

<table>
  <tr>
    <td align="center" valign="top" width="260">
      <img src="pic/windows/windows-tray.png" alt="托盘右键面板" width="240"><br>
      <sub>托盘右键面板：双协议雷达、已连接设备、最近剪贴板</sub>
    </td>
    <td align="center" valign="top">
      <img src="pic/windows/windows-shelf.png" alt="悬浮岛：暂存文件" width="360"><br>
      <sub>悬浮岛：暂存文件</sub><br><br>
      <img src="pic/windows/windows-shelf-picker.png" alt="悬浮岛：选择设备" width="360"><br>
      <sub>悬浮岛：展开设备列表</sub><br><br>
      <img src="pic/windows/windows-shelf-sending.png" alt="悬浮岛：传送中" width="360"><br>
      <sub>悬浮岛：传送中（LocalSend 真实进度）</sub>
    </td>
  </tr>
</table>

## 功能

**概览与设备雷达**

- mDNS 自动发现与 WinRT BLE `FC66` 辅助扫描并行，结合历史设备缓存 `peers.json` 并发单播回退；支持设备固定与手动 `IP:端口` 直连。
- **小米互传 + LocalSend v2** 双协议并存：设备雷达按协议分别标注与筛选，同一台设备可同时出现在两个协议中，互不影响。
- LocalSend 兼容使用 HTTPS 自签证书与 SHA-256 指纹固定，UDP 组播 `224.0.0.167:53317` 发现，协议栈独立、可单独启停；接收文件前逐次确认，临时文件校验后原子落盘。
- 面板内嵌小米账号扫码登录、云端设备证书签发与同账号免确认互认；关闭账号模式后可由手机确认接收。
- 设备雷达支持直接点击设备发送，也支持将文件拖到雷达设备节点或附近设备卡片上直接发送。

**文件传输**

- 手机 → 电脑自动接收；电脑 → 手机支持多文件、文件夹递归发送（跳过隐藏文件与系统元数据）。
- 支持自定义接收目录、传输历史、发送/接收队列与在资源管理器中 `/select` 精确定位文件。
- 「文件传输」页内可直接选择文件或拖入文件；面板隐藏时可通过悬浮岛发送。
- 悬浮岛支持 5 种可见状态：拖动、暂存、选择设备（小米互传 / LocalSend 列表）、传送中（LocalSend 显示真实字节进度与百分比）、完成（短暂提示后自动隐藏）；失败可重试，取消会清理临时状态。
- 自动呼出采用被动 OLE 拖放热区：拖拽光标经过设置中所选屏幕位置（左上 / 正上 / 右上 / 左下 / 右下，底部位置支持抬升偏移）附近约 **72×56 DIP** 的热区时自动呼出悬浮岛并暂存文件；不使用全局钩子、驱动注入或额外高频轮询。也可从托盘面板「手动快传」打开。

**剪贴板**

- 跨设备剪贴板双向同步（当前支持短文本，≤ 3072 字节）：自动连接、指数退避重试、手动连接/断开、与投屏互斥。
- 密码管理器及标记为敏感的内容不会被同步；短信验证码默认不自动提取或复制，避免敏感内容进入普通日志与剪贴板历史。
- 剪贴板页展示本次运行最近 50 条同步记录与文本预览，支持一键复制与查看完整内容。

**通知**

- 手机锁屏通知经 WinRT Toast 转发到 Windows；启动时注册 `AppUserModelID`，设置页检测系统通知权限并提供跳转入口。
- 支持自定义订阅名单（本机 JSON，名单外应用不转发）、运行时重新加载、点击通知直接打开对应应用的独立窗口。
- 仅支持同账号小米设备；首次开启需手机端确认授权。

**妙享桌面（投屏）**

- 主屏投屏与独立应用窗口；支持最近应用列表、手输 Android 包名、应用接力、四档 16px 对齐的显示密度与窗口置顶。
- H.264 使用系统 Media Foundation 解码器；HEVC 使用已安装的 Media Foundation HEVC MFT，缺失时自动检测并提供 Microsoft Store 一键安装入口。
- 主投屏路径通过 `ID3D11VideoProcessor` 将 NV12 纹理直接呈现到投屏窗口的穿透覆盖窗口，不经过 CPU 回读与 GPUI 纹理上传；异常时回退 CPU 管线。
- 音频经 Media Foundation 解码 AAC-LC / S16LE PCM 后由 `waveOut` 播放，只调本机音量（0–100%）。
- 底部 54px dock 提供返回、主页、多任务、音量/静音、显示密度与置顶；支持左键、右键返回、滚轮、键盘与 IME、`Ctrl+V` 粘贴、`Alt+方向键`、`Ctrl+滚轮`、Precision Touchpad 连续滚动与双指捏合。
- 跨端文件拖入主屏或独立应用窗口投放；跨端解锁使用 Windows Hello（`UserConsentVerifier`）与本机 CNG RSA-2048 密钥。
- 独立应用窗口支持拖边缩放与平板模式显示。

**手机相机**

- 前置 / 后置镜头切换、水平镜像、旋转 90° / 重置、自动 / 9:16 竖屏 / 16:9 横屏裁切与窗口置顶。
- 提供 `127.0.0.1` 本地 HTTP MPEG-TS 流，供 OBS 媒体源拉取（Windows 不提供 OBS Virtual Camera 直推）。

**系统集成与性能**

- Win32 托盘常驻，支持左键面板与独立**托盘右键面板**：双协议设备雷达、已连接小米设备一键投屏、最近剪贴板复制、主页 / 设置 / 手动快传 / 退出；面板高度可拖拽调整（320–1200 DIP）并持久化。
- GPUI 自绘 Win11 Fluent 风格界面：浅 / 深主题、DPI 自适应、原生标题栏同色、侧栏可折叠与拖拽调宽。
- 登录时自动启动（`HKCU\...\Run\MILocalConnect`）、应用内编辑本机广播名称、手动直连地址、GitHub Release 更新检查、2 MiB 轮转日志。
- 面板关闭、媒体窗口全部关闭或启动完成后回收空闲工作集；投屏/相机窗口关闭时释放 D3D11 与 DXGI 缓存。
- 提供纯 Rust 命令行 `mcl`，覆盖登录、证书、互传、剪贴板与投屏探测等能力。

**资源占用（Windows 11 x86_64 Release 实测）**

| 指标 | MILocalConnect（Windows 版） |
| --- | ---: |
| 应用体积 | 约 **25.9 MB**（单文件 `MILocalConnect.exe`） |
| 空闲常驻内存 | 约 **14 MB** 起（进程工作集，未打开投屏） |
| 运行时依赖 | 无 Electron / WebView2 / XAML；HEVC 场景需系统 HEVC 解码器 |

> 体积为当前 Release 构建立即得到的单文件大小；内存为未打开投屏、全新配置空闲时的进程工作集（`WorkingSet64`），包含共享页面，会随连接、面板与投屏会话变化。

## 下载

**[下载最新 Release](https://github.com/ShiShaojie1003/MILocalConnect/releases/latest)**

| 系统 | 架构 | Release 资产 |
| --- | --- | --- |
| Windows 11 | x86_64 | `MILocalConnect-<version>-windows-x86_64-setup.exe`（安装版） |
| Windows 11 | x86_64 | `MILocalConnect-<version>-windows-x86_64.exe`（便携版） |

安装版按当前用户安装到 `%LOCALAPPDATA%\Programs\MILocalConnect`，创建开始菜单快捷方式与卸载项，无需管理员权限。Release 同时提供 `SHA256SUMS.txt`，用于校验产物。当前版本为 **v1.2.5**，发布说明见 [CHANGELOG.md](CHANGELOG.md)。

## 平台与构建

| 平台 | 客户端 | 要求 |
| --- | --- | --- |
| Windows 11（x86_64） | Rust + GPUI 原生托盘应用，位于 `apps/desktop-gpui` | 最新 stable Rust（MSVC 工具链）、CMake；Release 构建另需 NASM |

**Windows 11**

```powershell
# Release 构建（需要 NASM 在 PATH 中）
powershell -ExecutionPolicy Bypass -File apps\desktop-gpui\build.ps1 -Release

# 调试构建
powershell -ExecutionPolicy Bypass -File apps\desktop-gpui\build.ps1

# 构建并运行无头单元测试
powershell -ExecutionPolicy Bypass -File apps\desktop-gpui\build.ps1 -Test
```

产物输出到 `C:\mcl-target\release\MILocalConnect.exe`（调试构建为 `debug\`）。`build.ps1` 会初始化 MSVC 环境、把 Cargo 产物定向到 ASCII 路径，并在重新链接前结束正在运行的 `MILocalConnect`。无头测试与离屏截图说明见 [Windows 壳 README](apps/desktop-gpui/README.md)。

仓库根目录的门禁脚本会同时检查主 workspace 与 `apps/desktop-gpui`：

```powershell
powershell -ExecutionPolicy Bypass -File gate.ps1
```

**GitHub Actions**：

- [`.github/workflows/release.yml`](.github/workflows/release.yml) 在推送 `v*` 标签或手动 `workflow_dispatch` 时运行，校验版本与根 `Cargo.toml`、`apps/desktop-gpui/Cargo.toml` 一致；在 `windows-latest` 上执行 Release 构建、产物校验、打包与离屏截图冒烟（18 张界面截图），产物为 `MILocalConnect-<version>-windows-x86_64.zip` 与校验文件。
- Release 说明统一取自 [CHANGELOG.md](CHANGELOG.md) 中对应版本的章节（由 `taiki-e/create-gh-release-action` 解析）；手动触发只上传工作流 artifact，不创建 Release。
- 格式化、Clippy、Rust / Windows 无头测试与结构门禁保留在本地 `gate.ps1` / `scripts/check-structure.sh`，不随每次推送或标签发布自动运行。

## 首次运行与数据位置

首次运行可能触发 Windows 防火墙弹窗；以管理员身份运行一次放行脚本即可：

```powershell
powershell -ExecutionPolicy Bypass -File tools\windows\setup-firewall.ps1
```

脚本放行 mDNS UDP 5353、接收服务的动态 UDP/TCP 端口，并将活动网络配置为专用网络（可能与现有组网策略冲突时请手动配置防火墙）。固定监听端口可在设置中调整。

- 界面设置：`%APPDATA%\MILocalConnect\settings.json`
- 账号凭据与设备身份：`%APPDATA%\mcl\account.json`、`%APPDATA%\mcl\identity.json`
- CLI 配置与匿名设备密钥：`%APPDATA%\mcl\config.toml`、`%APPDATA%\mcl\device.key`
- 历史设备缓存：`%APPDATA%\mcl\peers.json`
- 通知订阅名单：`%APPDATA%\mcl\notification-apps.json`
- Windows Hello 跨端解锁私钥：`%APPDATA%\mcl\trust_rsa.key`
- 运行日志：`%LOCALAPPDATA%\MILocalConnect\milocalconnect.log`（2 MiB 轮转）

> 旧版曾把账号凭据写到可执行文件旁的 `.config\mcl\`；新版首次启动会一次性导入同一账号的旧凭据到 `%APPDATA%\mcl\` 并写入迁移标记，旧文件保留作备份但不再读写。

## 文档

- [更新日志（CHANGELOG）](CHANGELOG.md) — 每个版本的发布说明与下载链接
- [Windows 客户端功能与平台说明](docs/windows-port.md) — 功能清单、平台差异、数据位置
- [Windows 壳 README](apps/desktop-gpui/README.md) — 架构、构建、测试、界面规范与离屏截图
- [小米互传设备卡片：名称、图标与设备类型](docs/mishare-device-identity.md)

## 已知限制

- 剪贴板同步目前只支持短文本（≤ 3072 字节）；超长文本与图片的按需拉取尚未完善。
- Windows 的 HEVC 投屏与手机相机依赖系统已安装的 Media Foundation HEVC 解码器（OEM HEVC 视频扩展或显卡 MFT）；缺少 HEVC 组件时会在启动媒体功能时提示并可一键跳转 Microsoft Store。
- Windows 的 OBS 桥接只提供本地 HTTP MPEG-TS 拉流，不支持 OBS Virtual Camera 直推。
- Windows 无法在无驱动的情况下全局接管系统三指手势；支持 Precision Touchpad 连续滚动、双指捏合与 `Alt+方向键`。
- 悬浮岛自动呼出依赖拖拽热区：仅当拖拽光标经过设置中所选屏幕角落/边缘附近约 72×56 DIP 的小热区时触发，不是全局任意拖拽检测；未触发时仍可从托盘右键面板的「手动快传」打开。真实桌面拖拽、多显示器与高 DPI 场景的现场验证仍有限；部分传输场景下悬浮岛可能提前隐藏的问题尚未完全定位。
- LocalSend 与小米互传使用独立的协议栈与端口，同一设备可能同时出现在两个协议中；LocalSend 设备不支持投屏与手机相机。
- 小米互传设备卡片中的电脑类型由协议 `device_type = 14` 决定，手机端可能仍显示为苹果电脑图标或名称，无法通过广播名称自定义。
- 验证码默认不自动提取或复制，避免敏感内容进入普通日志与剪贴板历史。
- Windows 面板与悬浮岛为单实例常驻；关闭面板仅隐藏到托盘。

## 来源与致谢

本项目在 [CakeAL/mi-connect-lite](https://github.com/CakeAL/mi-connect-lite)（MIT License）的基础上更名为 MILocalConnect 并独立维护，感谢原作者的开源工作。历史版本（≤ v0.2.1）的发布产物与下载链接仍保留在原仓库的 Releases 页面。

## License

[MIT](LICENSE)

---

## 免责声明与法律声明 / Disclaimer & Legal Notice

> [!IMPORTANT]
> 本项目基于 [MIT License](LICENSE) 开源。下载、构建、分发或使用本项目的源码及二进制产物，即表示您已阅读、理解并同意以下合规说明与免责条款。

### 1. 无官方关联与商标声明（Non-Affiliation & Trademarks）

- **MILocalConnect** 为完全独立的第三方开源软件项目，与小米科技有限责任公司（Xiaomi Inc.）及其任何关联公司均无隶属、合作、授权、赞助或背书关系。
- 本仓库文档、界面或代码中提及的 “Xiaomi”、“小米”、“HyperOS / 澎湃互联”、“MIUI”、“小米互传”、“MiShare”、“妙享桌面”、“Lyra” 等产品名称与注册商标均为其各自权利人的合法财产，此处仅作**互操作兼容性说明**之用。
- 本仓库**不包含**任何厂商专有二进制文件、闭源动态库、官方应用资源、官方私钥或受版权保护的原始代码；全部实现均为面向跨平台协议互操作的独立原创 Rust 代码。

### 2. 使用目的与合规义务（Lawful & Personal Interoperability Use）

- 本项目旨在探索 Windows 与移动设备间的原生协议互操作技术，仅限用户在自己合法拥有或已获得明确授权的个人设备之间使用。
- 严禁将本项目用于未经授权访问他人设备、绕过设备安全限制、商业化冒充官方客户端、恶意自动化滥用，或任何违反您所在国家/地区法律法规及设备厂商服务条款的用途。

### 3. 账号认证与数据隐私（Account & Privacy Notice）

- **MILocalConnect** 不设任何第三方云端中转服务器。扫码登录由用户主动发起并直接与官方 Passport / 云端接口通信，生成的本地密钥、证书与凭据存储在每用户配置目录的 `mcl` 下（Windows 为 `%APPDATA%\mcl\`）；局域网传输（mDNS、UDP/KCP、TCP）及 BLE 辅助发现均在本地设备间直连完成。
- 使用第三方客户端登录账号或调用相关接口可能触发官方风控或违反部分服务条款，由此产生的一切账号限制、认证失效或兼容性问题由用户自行评估并承担责任。

### 4. 无担保与免责条款（No Warranty / Limitation of Liability）

- 本软件按“现状”（AS-IS）提供，不附带任何明示或默示的担保，包括但不限于适销性、特定用途适用性、持续可用性及不侵权担保。上游系统更新或协议变更可能导致部分或全部功能随时失效。
- 在适用法律允许的最大范围内，项目作者及贡献者不对因使用或无法使用本软件而产生的任何直接、间接、偶然、特殊或后果性损害（包括但不限于数据丢失、系统异常、网络中断或账号问题）承担任何责任。

### 5. 权利人通知（Takedown / Rights-Holder Contact）

- 如任何商标、著作权或相关权利人认为本仓库中的任何内容侵犯了您的合法权益，请通过 GitHub Issue 或仓库维护者公开联系方式与我们联系，我们将在核实后及时处理并移除相关内容。
