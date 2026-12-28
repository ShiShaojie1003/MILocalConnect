# Changelog

MILocalConnect（原 MiConnectLite）的版本变更记录。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循 [Semantic Versioning](https://semver.org/lang/zh-CN/)。

发布时，GitHub Actions 会从本文件中读取与 `v*` 标签对应版本的章节作为 GitHub Release 说明。

> 项目已更名为 MILocalConnect，仓库迁移至 [ShiShaojie1003/MILocalConnect](https://github.com/ShiShaojie1003/MILocalConnect)。以下 0.2.1 及更早版本的发布说明、资产文件与下载链接保留原样，指向历史仓库 [CakeAL/mi-connect-lite](https://github.com/CakeAL/mi-connect-lite)。

## [1.1.3] - 2026-12-28

### Added

- 同步 EveryDrop 的 LocalSend 设置功能：设备收藏（在设备列表收藏设备，收藏设备优先显示，并可作为自动接收筛选条件）、LocalSend 设备名称/型号/类型、监听端口、HTTPS 加密传输、接收前 PIN 码验证、完整性校验、发送时生成校验和、自动接收策略（每次确认 / 自动接收收藏设备 / 自动接收全部设备）、自动完成传输、保存传输记录以及仅自动保存收藏设备。
- “刷新设备”现在会显示刷新结果反馈（搜索中 / 发现设备数 / 无结果提示），并强制重新发现设备；断连小米等设备后再次刷新可快速重新搜索到设备。

### Fixed

- 修复手机 LocalSend 发送请求电脑无法接收的问题：改进接收请求的并发处理与自动接收状态更新，确保新请求及时响应并正确落盘。
- 修复接收文件时不显示悬浮岛的问题：接收进度与结果现在会在悬浮岛中正常显示。
- 菜单和主页的刷新都提供设备刷新结果反馈，不再静默刷新。
- 优化断连后设备重新发现：刷新时重置发现状态并重新发起 mDNS 搜索，解决断连小米设备后再点击刷新很难搜索到设备的问题。
- 修复长时间运行后托盘图标消失的问题：托盘线程首次注册失败时不再退出消息循环，改为定时重试；监听资源管理器的 `TaskbarCreated` 广播，在任务栏重启后自动重新注册图标；新增 30 秒健康检查，发现图标丢失时自动重新注册并写入日志。
- 修复互传接收服务线程意外退出后一直无法连接的问题：后台检测到工作线程退出后会自动重启接收服务（1s→2s→4s→8s→16s→30s 退避），重新收到启动事件后重置退避计数；手动停止服务不会被自动重启。
- 修复 `GetMessageW` 返回错误时托盘消息循环空转的问题。

### 已知限制

- 本次发布仅更新 Windows x86_64 客户端，macOS 端版本号仍为 0.3.0。
- 本次直接上传 exe 文件（不再使用 zip 压缩包），下载后直接运行 `MILocalConnect-1.1.3-windows-x86_64.exe` 即可；如首次使用请放行防火墙 UDP/TCP 53317 端口（也可运行仓库中的 `tools/windows/setup-firewall.ps1`）。

### 下载

- Windows 11（x86_64）：[MILocalConnect-1.1.3-windows-x86_64.exe](https://github.com/ShiShaojie1003/MILocalConnect/releases/download/v1.1.3/MILocalConnect-1.1.3-windows-x86_64.exe)
- 校验文件：[SHA256SUMS.txt](https://github.com/ShiShaojie1003/MILocalConnect/releases/download/v1.1.3/SHA256SUMS.txt)

## [1.1.2] - 2026-12-25

### Added

- **托盘雷达点击设备发送文件**：点击托盘设备雷达中的设备会打开系统文件选择器，选中文件后直接发送到该设备，支持小米互传与 LocalSend；取消选择会清除本次目标，不会影响主窗口中已暂存的文件或劫持后续快传。
- **托盘右键紧凑菜单**：托盘右键菜单改为在常驻托盘窗口内绘制的紧凑菜单，仅保留「打开主菜单」与「退出」，与左键展开的完整面板共享同一窗口但在原地切换。
- **悬浮岛向外拖出文件与位置编辑**：悬浮岛暂存的文件可通过原生 OLE 拖放到资源管理器、聊天软件等目标；设置页支持进入位置编辑模式，拖动悬浮岛后保存，并按主屏工作区比例持久化位置。

### Changed

- **托盘面板改版**：整体采用大圆角矩形表面，并上移窗口，避免与任务栏底栏交叉遮挡；去除底部「手动快传」与「退出」按钮，保留「主页」与「设置」入口，统一四边内边距；面板高度仍可拖拽调整。
- **悬浮岛视觉与交互重做**：按参考设计缩放为紧凑胶囊样式，支持向下 / 向上展开设备选择、真实发送进度与结果状态；空预览在拖拽离开后自动隐藏，已暂存文件与进行中的发送保持可见。
- **登录自启保持安静**：通过登录启动时仅驻留托盘，手动启动时直接展示面板。

### Fixed

- 修复托盘面板切换内容时窗口尺寸与 GPUI 排版不同步、系统标题栏残留、圆角被系统遮罩裁切的问题。
- 修复悬浮岛重复触发向外拖拽与空预览残留等交互问题。

### 已知限制

- 本次发布仅更新 Windows x86_64 客户端，macOS 端版本号仍为 0.3.0。
- 悬浮岛仅在拖拽途经已保存位置的热区时展开，并非全局任意拖拽检测；多显示器、高 DPI 与不同输入法场景仍需按实际环境验收。

### 下载

- Windows 11（x86_64）：[MILocalConnect-1.1.2-windows-x86_64.zip](https://github.com/ShiShaojie1003/MILocalConnect/releases/download/v1.1.2/MILocalConnect-1.1.2-windows-x86_64.zip)
- 校验文件：[SHA256SUMS.txt](https://github.com/ShiShaojie1003/MILocalConnect/releases/download/v1.1.2/SHA256SUMS.txt)

## [1.0.0] - 2026-12-24

### Added

- **Windows 托盘右键面板**：新增独立托盘面板（`tray_panel.rs`），集中展示小米互传 / LocalSend 双协议设备雷达、已连接的小米设备（可直接投屏）、最近剪贴板（可复制）与主页 / 设置 / 退出入口；支持手动刷新、无系统标题栏与圆角遮罩，面板高度可拖拽调整（320–1200 DIP）并持久化到设置，重开后恢复。
- **悬浮岛拖放热区**：新增 `drag_hotzone.rs`，在托盘线程注册被动 OLE `IDropTarget` 弹出窗口；拖拽光标经过设置中所选屏幕位置（左上 / 正上 / 右上 / 左下 / 右下，底部位置支持抬升偏移）附近约 72×56 DIP 热区时自动呼出悬浮岛并暂存文件。不使用全局钩子、驱动注入或额外高频轮询；未触发时仍可从托盘面板「手动快传」打开。
- **悬浮岛完整状态机与真实进度**：悬浮岛支持拖动、暂存（选择小米互传 / LocalSend 设备）、传送（LocalSend 真实字节进度）、完成（2.8 秒后自动隐藏）与失败（重试 / 关闭）状态，取消会清理临时状态；小米互传与 LocalSend 发送结果按请求 ID 关联到对应任务。
- **侧栏折叠按钮与主题化原生标题栏**：侧栏底部新增「折叠侧栏」按钮，与上方导航图标列对齐（展开与 64px 折叠态一致）；主窗口通过 DWM 将原生标题栏、标题文字与边框绘制为主题色，替代透明标题栏。
- **剪贴板完整文本事件**：`NativeEvent` 的剪贴板发送事件新增完整文本字段，界面可直接展示与复制同步历史，无需再次读取系统剪贴板。
- **Windows 图标生成脚本**：`scripts/generate-windows-icon.py` 改为从 `assets/app.svg` 渲染 `logo.png` 与 16–256px 多尺寸 `icon.ico`，SVG 变化时不会静默留下过期图标；补充 `lab-*` 线性图标集。

### Changed

- **Windows 界面细节重做**：重写 `app.rs` / `ui.rs` / `drop_shelf.rs` 的页面、组件与滚动布局，统一浅色 / 深色主题、图标与间距；设备雷达未知小米设备统一使用手机图标；修复导航、日志浮层与滚动区域的多处交互问题。
- **托盘面板高度拖拽**：改为单次同步 `SetWindowPos` 同时调整位置与高度（底边锚定、按屏幕工作区限高），拖拽期间以 8ms 间隔读取光标与鼠标按键状态，解决不跟手与松手事件丢失问题。
- **悬浮岛首次显示**：首次显示改为经托盘线程离屏显示、清除 DWM accent 后再定位显示，修复透明失效导致悬浮岛不可见的问题。

### Fixed

- 修复托盘面板残留系统标题栏与 Win11 圆角遮罩裁切内容的问题。
- 修复托盘面板刷新、设置页服务控制与悬浮岛自动隐藏 / 失败重试等交互问题。
- 修复主面板透明标题栏在浅色主题下出现黑色标题条的问题。

### 已知限制

- 悬浮岛在部分传输场景下可能提前隐藏的问题尚未定位，1.0.0 未确认修复。
- Windows 悬浮岛拖放热区仅覆盖所选屏幕位置附近约 72×56 DIP 的区域，不是全局任意拖拽检测；真实桌面拖拽、多显示器与高 DPI 现场验收仍有限。
- macOS 端未随本版本变更，版本号仍为 0.3.0。

### 下载

- Windows 11（x86_64）：[MILocalConnect-1.0.0-windows-x86_64.zip](https://github.com/ShiShaojie1003/MILocalConnect/releases/download/v1.0.0/MILocalConnect-1.0.0-windows-x86_64.zip)
- 校验文件：[SHA256SUMS.txt](https://github.com/ShiShaojie1003/MILocalConnect/releases/download/v1.0.0/SHA256SUMS.txt)

## [0.3.0] - 2026-12-23

### Added

- **LocalSend v2 兼容（Windows）**：新增纯 Rust `mc-localsend` 协议 crate 并接入 GPUI 客户端，支持 UDP 组播发现、同端口 TLS/HTTP 嗅探、自签证书 SHA-256 指纹固定，以及文件发送队列、接收前确认、临时文件校验与原子落盘。发现的 LocalSend 设备会出现在「设备雷达」与附近设备列表中，可与小米互传设备并存；也可输入 `IP:端口` 手动探测。
- **Windows 界面按新设计重构**：顶部标题栏 + 228px 侧栏（概览 / 设备雷达 / 文件传输 / 剪贴板 / 通知 / 妙享桌面 / 手机相机 / 设置）与圆角内容卡片；新增概览页、设备雷达画布、文件传输队列与接收请求页；设置拆分为常规 / 协议 / 账号 / 诊断 / 接收与悬浮岛 / 关于六个子页，并新增 LocalSend 协议开关与状态展示。

### Changed

- Windows 面板的导航、页面卡片与滚动布局改按新设计稿的尺寸与配色（浅色 `#f3f3f3` / 白色卡片，深色 `#202020` / `#292929`，强调色 `#0067c0` / `#60cdff`）；原有小米互传、剪贴板、通知、投屏与相机能力保留并迁入新布局。

### 下载

- Windows 11（x86_64）：[MILocalConnect-0.3.0-windows-x86_64.zip](https://github.com/ShiShaojie1003/MILocalConnect/releases/download/v0.3.0/MILocalConnect-0.3.0-windows-x86_64.zip)
- 校验文件：[SHA256SUMS.txt](https://github.com/ShiShaojie1003/MILocalConnect/releases/download/v0.3.0/SHA256SUMS.txt)

## [0.2.1] - 2026-12-17

### Fixed

- **Windows 登录与自启**：账号凭据、设备证书、匿名设备密钥与 CLI 配置改为固定在 `%APPDATA%\mcl`（macOS / Unix 仍为 `~/.config/mcl`），不再依赖进程的当前工作目录；修复从登录自启运行时出现 `create .\.config\mcl: 拒绝访问 (os error 5)`、无法保存账号的问题。旧版 `.config\mcl` 中的 `account.json`、`identity.json`、`device.key` 会在首次启动时自动迁移，无需重新扫码登录；迁移只执行一次，退出登录后不会重新导入旧凭据。
- **Windows 剪贴板**：修复连接成功后的重连竞态、手动断开后重新开启开关不恢复自动连接、短信验证码双写，以及休眠 / 唤醒后旧 Mesh 未及时重建的问题；剪贴板被其他程序短暂占用时会重试读取，并完善敏感内容识别与防回环。
- **相机与媒体**：修复相机握手阻塞新窗口、关闭窗口后旧握手仍占用连接的问题；macOS 启动相机前先让出同账号通知 Mesh 并刷新过期端口；Windows 在相机 / 投屏切换时正确唤醒 Mesh、避免定时探测干扰媒体主连接。
- **同账号 Mesh 与连接恢复**：修复投屏、相机、文件传输的临时连接退出时误清健康的剪贴板 Mesh，修复逻辑断连误匹配、离线重注册间隔、KCP 重传退避上限与入站临时端口覆盖手机监听端口等问题，提升断线重连与剪贴板恢复稳定性。
- **设备发现**：修复 mDNS 轮询每包阻塞 500ms 以及逐包休眠导致旧端口刷新缓慢的问题，让重启或切换网络后的手机更快恢复连接。
- **macOS 与 mc-ffi**：修复投屏进程退出卡死并增加超时兜底；修复剪贴板连接成功回调重入加锁导致的界面死锁。
- **发布流程**：发布说明合并到根目录的 `CHANGELOG.md`，Release 工作流使用 `taiki-e/create-gh-release-action` 按版本标签读取对应章节创建 Release，再上传校验后的三平台产物。

### 下载

- macOS 14+（Apple Silicon，arm64）：[MiConnectLite-0.2.1-macos-arm64.zip](https://github.com/CakeAL/mi-connect-lite/releases/download/v0.2.1/MiConnectLite-0.2.1-macos-arm64.zip)
- macOS 14+（Intel，x86_64）：[MiConnectLite-0.2.1-macos-x86_64.zip](https://github.com/CakeAL/mi-connect-lite/releases/download/v0.2.1/MiConnectLite-0.2.1-macos-x86_64.zip)
- Windows 11（x86_64）：[MiConnectLite-0.2.1-windows-x86_64.zip](https://github.com/CakeAL/mi-connect-lite/releases/download/v0.2.1/MiConnectLite-0.2.1-windows-x86_64.zip)
- 校验文件：[SHA256SUMS.txt](https://github.com/CakeAL/mi-connect-lite/releases/download/v0.2.1/SHA256SUMS.txt)

macOS 的 Apple Silicon 与 Intel 是两份独立构建，请按芯片选择。功能与平台差异详见 [README](https://github.com/CakeAL/mi-connect-lite/blob/v0.2.1/README.md)。

### 已知限制

- 剪贴板同步目前只支持短文本（≤ 3072 字节），超长文本与图片的按需拉取尚未完善。
- macOS 使用前请退出官方「小米互联服务.app」，避免竞争 mDNS 身份与端口。
- Windows 的 HEVC 投屏与手机相机依赖系统已安装的 Media Foundation HEVC 解码器；缺少时需通过提示安装 OEM HEVC 视频扩展。
- Windows 的 OBS 桥接只提供本地 HTTP MPEG-TS 拉流，不支持 macOS 的 OBS Virtual Camera 直推；Windows 也无法在无驱动的情况下全局接管系统三指手势。

## [0.2.0] - 2026-12-17

> 2026-12-17 重新发布：替换此前发布的 0.2.0 资产，修复 Windows 手机相机连接问题。

相较 v0.1.0，v0.2.0 新增了完整的 **Windows 11 客户端**，并补齐了 macOS 客户端在锁屏通知、手机相机、独立应用窗口、投屏音频与跨端拖拽等方面的能力。

### 新增 Windows 11 客户端（Rust + GPUI）

- 全新的纯 Rust **GPUI** 托盘应用：Win11 Fluent 风格自绘面板、浅 / 深主题、DPI 自适应、托盘常驻和面板动效；不使用 Electron、WebView 或 XAML，分发为单个 `MiConnectLite.exe`。
- 进程内驱动共享协议栈：WinRT BLE `FC66` 辅助发现、历史设备缓存与并发单播回退、设备固定和手动 `IP:端口` 直连；嵌入扫码登录、云端设备证书签发与同账号免确认互认。
- 双向文件互传：手机 → Windows 自动接收，Windows → 手机支持多文件和文件夹递归发送；支持面板拖拽、托盘快传小窗、自定义接收目录、传输记录及资源管理器 `/select` 定位。
- 跨设备剪贴板：实时双向同步、自动重连与指数退避、手动连接/断开、与投屏互斥、敏感内容过滤、防回环及最近 50 条同步日志预览。
- 手机锁屏通知：WinRT Toast 展示、Windows 通知权限检测、点击通知直接打开对应应用窗口、自定义订阅名单、运行中重新加载名单，以及短信验证码自动复制到本机剪贴板。
- 妙享桌面：主屏投屏、独立应用窗口、最近应用列表与手输包名、应用接力、四档显示密度、跨端文件拖拽、Windows Hello 跨端解锁。
- 投屏交互与音画：Media Foundation H.264 / HEVC 解码、AAC-LC / S16LE PCM 音频播放与本机音量调节；支持鼠标 / 右键返回 / 滚轮、键盘与 IME 输入、粘贴、触控板连续滚动和双指捏合，底部 dock 提供导航、音量、显示密度与置顶。
- 投屏性能：主路径使用 D3D11 VideoProcessor 将 NV12 画面直出到穿透覆盖窗口，无需 CPU 回读与 GPUI 上传；媒体结束后释放 GPU 缓存，空闲时回收工作集。缺失 HEVC 解码器时自动检测并提供 Microsoft Store 一键安装入口。
- 手机相机：前后镜头切换、镜像、旋转、16:9 / 9:16 裁切、窗口置顶，以及供 OBS 等软件拉取的本地 HTTP MPEG-TS 流；修复通知同步后手机不响应相机请求、连接与错误状态提示不可见，以及关闭后立即重开失败的问题。
- 系统集成：登录时自动启动、界面内编辑广播名称、界面内手动直连地址、GitHub Release 更新检查、2 MiB 轮转日志与资源管理器定位。

### macOS 客户端新增与增强

- **锁屏通知同步**：同步手机锁屏通知，内置常用应用订阅名单并支持自定义 JSON 名单与热重载；短信验证码自动复制到剪贴板；点击通知直接打开对应应用的独立窗口。
- **手机相机**：原生实时预览、前后镜头切换、镜像、画面裁切与旋转；支持 OBS Virtual Camera 直推和本地回环 HTTP MPEG-TS 流。
- **独立应用窗口**：从手机最近应用列表或手动输入包名打开应用，支持拖边缩放、四档 16px 对齐显示密度与平板模式；新增应用接力。
- **妙享桌面音频**：支持 AAC-LC / S16LE PCM 投屏音频播放与本机音量调节。
- **触控板与手势**：新增双指滑动、捏合缩放 / 旋转、三指上滑多任务 / 下滑回桌面，以及全局三指手势接管。
- **跨端文件拖拽**：文件 / 图片拖入主屏或独立应用窗口投放，也支持从手机拖出文件落到 Mac。
- **互传增强**：文件夹递归发送、设备固定、手动地址直连、历史设备缓存与并发单播回退、默认接收目录 `~/MiConnect`（避免后台写入 `~/Downloads` 的 TCC 提示）。
- **剪贴板增强**：连接失败退避重试、投屏期间自动暂停并在媒体窗口关闭后恢复，以及同步日志中的发送与接收内容摘要。
- **窗口与系统集成**：独立应用 / 投屏 / 手机相机窗口支持 Dock 图标、最小化、关闭与 Dock 菜单重新打开。

### 两端共用核心与其他新增

- 抽取并补充跨平台 Rust 业务核心 `mc-core`（设备合并与缓存、剪贴板连接策略、通知订阅与验证码提取、投屏视口策略、相机裁切状态）。
- 新增共享的通知同步、投屏输入映射与音频、手机相机取流、独立应用子屏、跨端拖拽协议及设备身份统一实现。
- GitHub Actions 新增 Windows x86_64 构建，与 macOS Apple Silicon（arm64）和 macOS Intel（x86_64）一起发布；Release 提供 `SHA256SUMS.txt`。
- 新增 Windows 无头界面测试、Rust 共享规则单元测试和本地真实 Socket 双向集成测试，发布前统一运行 fmt / clippy / test 门禁。

### 下载

- macOS 14+（Apple Silicon，arm64）：[MiConnectLite-0.2.0-macos-arm64.zip](https://github.com/CakeAL/mi-connect-lite/releases/download/v0.2.0/MiConnectLite-0.2.0-macos-arm64.zip)
- macOS 14+（Intel，x86_64）：[MiConnectLite-0.2.0-macos-x86_64.zip](https://github.com/CakeAL/mi-connect-lite/releases/download/v0.2.0/MiConnectLite-0.2.0-macos-x86_64.zip)
- Windows 11（x86_64）：[MiConnectLite-0.2.0-windows-x86_64.zip](https://github.com/CakeAL/mi-connect-lite/releases/download/v0.2.0/MiConnectLite-0.2.0-windows-x86_64.zip)
- 校验文件：[SHA256SUMS.txt](https://github.com/CakeAL/mi-connect-lite/releases/download/v0.2.0/SHA256SUMS.txt)

macOS 的 Apple Silicon 与 Intel 是两份独立构建，请按芯片选择。功能与平台差异详见 [README](https://github.com/CakeAL/mi-connect-lite/blob/v0.2.0/README.md)。

### 已知限制

- 剪贴板同步目前只支持短文本（≤ 3072 字节），超长文本与图片的按需拉取尚未完善。
- macOS 使用前请退出官方「小米互联服务.app」，避免竞争 mDNS 身份与端口。
- Windows 的 HEVC 投屏与手机相机依赖系统已安装的 Media Foundation HEVC 解码器；缺少时需通过提示安装 OEM HEVC 视频扩展。
- Windows 的 OBS 桥接只提供本地 HTTP MPEG-TS 拉流，不支持 macOS 的 OBS Virtual Camera 直推；Windows 也无法在无驱动的情况下全局接管系统三指手势。
