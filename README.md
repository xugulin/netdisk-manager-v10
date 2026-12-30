# 网盘管理 · Rust 重写版（V10）

![网盘管理 · NetDisk Manager](assets/icons/hero.png)

> 只读学习工作区里的四个 Python 项目
> （[百度网盘适配器](../百度网盘适配器) / [夸克网盘适配器](../夸克网盘适配器) / [光鸭云盘适配器](../光鸭云盘适配器) / [网盘管理_V2](../网盘管理_V2)）
> 之后，**用 Rust 从最底层协议重写**的图形界面网盘管理工具。
>
> * **纯 Rust GUI**（eframe / egui），单可执行文件；
> * **Windows 10/11 + Linux 同一套代码**，无 Qt/PySide 依赖；
> * 登录窗口**内置一个只用于登录的 Chromium 内核**（随包分发，不打开用户系统浏览器、不需要另装 Chrome）；
> * 六家云盘（百度 / 夸克 / 光鸭 / 迅雷 / 联通 / 移动）**进程内原生适配器**，无 Python、无子进程桥、不依赖 Alist/rclone；
> * 无网盘账号也能用内置「演示网盘 / 本机」跑通全部界面（含截图验收）。

> **v1.0.9（2026-12-31）**：新增**中国移动云盘（yun.139.com，原和彩云）**原生适配器——内置浏览器登录（默认）/ Cookie / 令牌、文件管理、SHA256 分片上传（≤200MB 单分片 / 20MB 分片）、直链下载、分享创建/列表/解析/取消、回收站、搜索、分类、缩略图；真机全链路验证。详见 [更新日志 v1.0.9](docs/更新日志-v1.0.9.md) 与 [移动云盘适配器](docs/移动云盘适配器.md)。
>
> **v1.0.8（2026-12-30）**：新增**联通云盘（pan.wo.cn）**原生适配器——内置浏览器登录（默认）/ Cookie / 令牌、文件管理、8MB 分片上传、直链下载、分享/转存、回收站、搜索、分类、上传记录、缩略图；真机全链路验证。详见 [更新日志 v1.0.8](docs/更新日志-v1.0.8.md) 与 [联通云盘适配器](docs/联通云盘适配器.md)。

---

## 1. 功能

| 能力 | 状态 | 说明 |
|---|---|---|
| 百度 / 夸克 / 光鸭 / 迅雷 / 联通 / 移动 登录 | ✅ | 百度/夸克/光鸭原有方式；**迅雷新版**：迅雷（扫码/手机短信/账号密码）、微信（扫码）、QQ（扫码/账号密码）、微博（扫码/手机短信/账号密码）、令牌、内置浏览器；App 内显示二维码+离屏 Chromium 官方登录页；**联通云盘**：内置浏览器（默认）/ Cookie / 令牌；**移动云盘**：内置浏览器（默认）/ Cookie / 令牌；**OneDrive**：内置浏览器（默认，微软账号含 2FA）/ 令牌 / Cookie |
| 百度 / 夸克 / 光鸭 / 迅雷 / 联通 / 移动 / UC 登录 | ✅ | 百度/夸克/光鸭原有方式；**迅雷新版**：迅雷（扫码/手机短信/账号密码）、微信（扫码）、QQ（扫码/账号密码）、微博（扫码/手机短信/账号密码）、令牌、内置浏览器；App 内显示二维码+离屏 Chromium 官方登录页；**联通云盘**：内置浏览器（默认）/ Cookie / 令牌；**移动云盘**：内置浏览器（默认）/ Cookie / 令牌；**UC网盘**：内置浏览器（默认，手机号/密码/微信扫码）/ Cookie |
| 文件浏览 | ✅ | 目录导航（前进/后退/上级/面包屑）、排序、本地筛选、批量选择、右键菜单 |
| 文件管理 | ✅ | 新建文件夹、重命名、删除、移动、复制、搜索 |
| 上传 | ✅ | 按各家协议分片/秒传/并发；上传前敏感词守卫 |
| 下载 | ✅ | 直链 + 断点续传 + 大文件多段并发；可选 aria2c 多连接加速（自动探测/下载，失败回退内置下载器）；传输中可播放已下载部分 |
| 传输队列 | ✅ | 小/大文件分级并发、失败重试（指数退避）、暂停/继续/取消、任务持久化（重启恢复） |
| 跨盘传输 | ✅ | 源盘下载到本地缓存 → 目标盘上传（不经第三方中转） |
| 账号与容量 | ✅ | 「账号」页按实例显示容量进度条（总/已用/剩余/%）、账号名/UID/会员/到期/只读原因；「详情」看接口原始字段；本机显示磁盘容量 |
| 敏感词守卫 | ✅ | AC 自动机、最长命中、**按网盘类型共享词库**（同网盘多账号通用，本机不检查）、警告/拦截/自动改名（拼音规避）、百度非法字符命名规避 |
| 分享 | ✅ | 创建/列表/取消；**分享链接校验 + 转存**（百度/夸克/光鸭/迅雷/联通/移动/UC；联通/移动/UC 暂不支持转存自己的分享，服务端限制） |
| 回收站 | ✅ 新增 | 列表 / 恢复 / 彻底删除 / 清空（按各家实际接口能力显示） |
| 云添加（离线下载/BT） | ✅ 新增 | 光鸭云盘：直链/magnet 创建任务 + 任务列表；百度因创建参数未抓到暂不实现 |
| 上传记录 / 操作记录 | ✅ 新增 | 光鸭云盘 / 迅雷云盘 / 联通云盘 |
| 分类浏览 | ✅ 新增 | 百度网盘 / 迅雷云盘 / 联通云盘 / 移动云盘 / UC网盘（视频/音频/图片/文档/其它；UC 无应用分类）：视频/音频/图片/文档/应用/其它 |
| 缩略图预览 | ✅ 新增 | 列表内 18px 小图 + 详情弹窗大图；百度/夸克/光鸭/迅雷/联通/移动（含 WebP 解码），懒加载+缓存；UC网盘缩略图需带会话 Cookie |
| 百度云添加（离线下载） | 🟡 参数已通真机校验 | 创建参数经真机验证通过（当前账号超容被 36009 拒绝）；错误码 36005~36032 全部中文映射 |
| 多账号实例 | ✅ | 同一家网盘可挂多个账号，凭证目录互相隔离 |
| 文件夹（目录）传输 | ✅ | 上传/下载/跨盘复制**递归**保持多重嵌套结构与空目录；整目录进度按总字节计算（真机验证：光鸭/夸克/本机；百度只读会话下仅读目录） |
| 主题 | ✅ | 10 套（Dracula / One Dark / Nord / Tokyo Night / Catppuccin …），对齐 V2 主题管理器 |
| 播放器 / AI 字幕 / 弹幕 | ✅ | libmpv 真实播放、独立播放窗口、全屏空闲自动隐藏；AI 生成字幕默认简体（可切繁體/原语言/en/ja/ko），后台整片转写；弹幕/刮削仍为骨架（详见 [排查报告](docs/排查报告-网盘视频只播演示画面.md) 第 7 节） |
| AI 配置 / 本地模型商店 | ✅ 新增 | 左侧「AI」页：从 Hugging Face 在线拉取 Whisper GGML 模型（本机配置推荐、评分、安装/卸载、下载进度/网速、已安装优先排序、第7列 radio 选用）；AI 模式多选（仅本地/仅API/本地优先+API补充）；`AI配置.json` 持久化 |
| API 模型供应商 | ✅ 新增 | DSH 同款第三方模型提供商 44 家（同一 id/顺序，下拉选择）+ 自定义模型 API；API 模型单选；API Key 默认仅内存、可选本机明文保存；非 OpenAI 协议厂商会提示当前仅支持 openai-completions |

**键盘**：`Ctrl+1…6` 切页 · `F5` 刷新 · `Backspace` 后退 · `Enter` 打开 · `Delete` 删除 · `Esc` 关对话框。

---

## 2. 快速开始

### 2.1 直接运行（已构建好的二进制）

```bash
# Linux 绿色版目录（解压即用）
./网盘管理 --demo          # 演示模式：无需账号，直接看界面/跑传输
./网盘管理                 # 正常模式
./网盘管理 --drive local   # 以「本机」网盘启动（把主目录当网盘浏览）
```

Windows：双击 `网盘管理.exe`（无控制台窗口；日志在数据目录的 `日志/` 下）。

### 2.2 安装到桌面（Linux）

图标、desktop 文件与安装脚本都在 `assets/icons/`，一条命令完成桌面集成：

```bash
# 绿色版自带的安装脚本（装到当前用户，无需 sudo）
./出/网盘管理-linux-x64/安装桌面图标.sh

# 或者：系统级安装 / 指定二进制 / 卸载
sudo ./scripts/install-desktop.sh --prefix /usr/local
./scripts/install-desktop.sh 出/网盘管理-linux-x64/网盘管理
./scripts/install-desktop.sh --uninstall
```

装好后应用菜单搜索「**网盘管理**」即可启动（图标走 hicolor 主题，窗口类名 `wangpan-v10`）。
手工安装也可以：把 `assets/icons/netdisk-manager.svg` 复制到
`~/.local/share/icons/hicolor/scalable/apps/`，把 `assets/netdisk-manager.desktop`
复制到 `~/.local/share/applications/`（`Exec` 改成你的二进制绝对路径）。

### 2.3 从源码构建

**Linux**

```bash
# 依赖：rustup（stable）、系统 OpenGL/X11 运行库
# 登录内核（Chromium 159，约 255MB 压缩 / 392MB 解压）不入库，首次构建前先拉一次：
./scripts/fetch-login-chromium.sh     # 产出 登录内核/（默认用 scripts/login-kernel.rev 固定版本）
./scripts/verify-login-kernel.sh      # 自检：版本 + 真实启动 + CDP 握手
./scripts/verify-login-import.sh      # 链路验收：内置窗口 → 注入测试 Cookie → CDP 读回 → 应用导入（免真账号）
./scripts/build-linux.sh              # release 构建
./scripts/build-linux.sh --portable   # 生成绿色版 出/网盘管理-linux-x64/（含登录内核）
# 绿色版体积 ≈ 主程序 27MB + 播放器运行时 126MB + 登录内核 392MB ≈ 545MB

# 运行机要求（绿色版解压即用，但 Chromium 仍依赖系统运行库）：
#  * glibc ≥ 2.25（实测内核最高只用到 GLIBC_2.25；Ubuntu 18.04+/Debian 10+ 满足）
#  * X11/OpenGL + Chromium 常规运行库：libnss3、libnspr4、libgbm、libasound2、libatk1.0、
#    libatk-bridge2.0、libcups2、libdrm2、libxkbcommon0、libpango、libglib2.0、libdbus-1、
#    libX11/libXcomposite/libXdamage/libXrandr 等（桌面发行版基本自带）
#  * 若内核启动失败，`./scripts/verify-login-kernel.sh` 会打印缺失/崩溃原因
```

**Windows 10/11**

```powershell
# 依赖：rustup（MSVC 工具链）+ Visual Studio Build Tools（C++ 桌面开发）
# 登录内核（Windows 版）同样不入库，先拉一次：
powershell -ExecutionPolicy Bypass -File .\scripts\fetch-login-chromium.ps1
powershell -ExecutionPolicy Bypass -File .\scripts\build-windows.ps1
powershell -ExecutionPolicy Bypass -File .\scripts\build-windows.ps1 -Portable
```

> 两个构建脚本都用 `cargo metadata` 解析真实产物路径，
> 兼容 `CARGO_TARGET_DIR` 被环境变量重定向的机器（本机就是这种情况）。
>
> **Windows 真实播放**需要随包的 `播放器运行时\`（`libmpv-2.dll` + FFmpeg/ANGLE 依赖）。
> 它由 GitHub Actions 的 `player-windows.yml` 从 LGPL 源码构建，产物在 artifact
> `windows-player-runtime`；把解压出的 `播放器运行时\` 放到仓库根目录后，
> `build-windows.ps1` 会自动把它复制到构建产物与 `-Portable` 绿色版旁边。
> 发行版（GitHub Release）现在也直接复用该工作流产物，不再漏带运行时。
> 缺少它时播放器会明确提示「真实播放引擎不可用」，不会用演示画面顶替你的视频。

### 2.4 无头冒烟验收（CI 同款）

```bash
./scripts/build-linux.sh
./scripts/smoke-headless.sh    # Xvfb 里跑页面+对话框+工具页+缩略图共 23 项并截图 → 出/验收截图/*.png
```

单页/单对话框截图（排查 UI 用）：

```bash
网盘管理 --drive demo --path "/影视/科幻" --screenshot /tmp/x.png --frames 24
网盘管理 --drive demo --dialog login     --screenshot /tmp/x.png   # 对话框：login/newfolder/rename/
                                                                  # delete/move/share/crosscopy/details/filepicker
```

### 2.5 命令行入口 `wp-cli`（真机联调 / 脚本化）

GUI 之外还有同一套适配器的 CLI，适合批量验证、自动化和无显示环境（所有结果输出 JSON）：

```bash
./出/网盘管理-linux-x64/wp-cli --drive guangya login-qr --qr-out /tmp/qr.png  # 二维码存 PNG
./出/网盘管理-linux-x64/wp-cli --drive guangya ls /
./出/网盘管理-linux-x64/wp-cli --drive quark upload /tmp/a.bin /测试目录
./出/网盘管理-linux-x64/wp-cli --drive quark download /测试目录/a.bin /tmp/a.bin
./出/网盘管理-linux-x64/wp-cli --drive baidu account   # 账号/容量
# 新增能力：
./出/网盘管理-linux-x64/wp-cli --drive quark recycle-list          # 回收站
./出/网盘管理-linux-x64/wp-cli --drive guangya cloud-add <链接|magnet> /目录
./出/网盘管理-linux-x64/wp-cli --drive guangya records             # 上传记录
./出/网盘管理-linux-x64/wp-cli --drive baidu categories video      # 分类浏览
./出/网盘管理-linux-x64/wp-cli --drive quark thumb /照片.jpg out.webp   # 下载缩略图
./出/网盘管理-linux-x64/wp-cli --drive quark share-info <分享链接> [提取码]
./出/网盘管理-linux-x64/wp-cli --help
```

（`--data-dir <目录>` 与 GUI 共用数据目录。）

### 2.6 自动化验收结果（本机实测）

| 项 | 结果 |
|---|---|
| `cargo check --workspace` | ✅ 0 error / 0 warning |
| `cargo test --workspace` | ✅ **216** 个测试全部通过 |
| `cargo build --release -p wp-gui` | ✅ 单文件约 24 MB |
| `scripts/smoke-headless.sh` | ✅ 23 项截图全部通过（页面 + 10 类对话框 + 5 个工具页 + 缩略图列表） |
| **接口覆盖** | [docs/API_COVERAGE.md](docs/API_COVERAGE.md)：百度 95 个 HAR 路径 + 夸克 24 接口 + 光鸭 30+ 接口的地毯式扫描矩阵（已实现/未实现原因）；另见 [联通云盘适配器](docs/联通云盘适配器.md) 与 [移动云盘适配器](docs/移动云盘适配器.md)、[OneDrive 适配器](docs/OneDrive适配器.md) 的协议与接口表 |
| **真机联调**（真实账号） | ✅ 光鸭/夸克全链路（登录/列目录/上传分片/下载 **sha256 一致**/直链/分享/删除）；百度：Cookie 登录后列目录/建目录/重命名/删除/下载/分享 ✅，文件上传因**账号超容**被服务端拒绝（errno:-10，非客户端问题）；**联通云盘**：浏览器登录态导入、列目录/建目录/重命名/移动/复制/删除、上传（含 9MB 分片）/下载字节一致/直链、分享/解析/取消、回收站、搜索/分类/记录/缩略图 ✅；**移动云盘**：浏览器登录态导入、容量、列目录/建目录/重命名/移动/复制/删除、上传（41B + 25MB 单分片，同名覆盖/去重）/下载字节一致/直链、搜索/分类/缩略图、分享创建（1天）/列表/解析/取消、回收站恢复与彻底删除、同账号转存 200000401 提示 ✅——详见 [联通云盘适配器](docs/联通云盘适配器.md)、[移动云盘适配器](docs/移动云盘适配器.md) ；**OneDrive**：内置浏览器登录（微软账号 + Authenticator 2FA）、MSAL 令牌解密与刷新、账号/容量、列目录/建目录/改名/移动/复制/删除、上传（小文件/0 字节/5 MiB 分块）、下载字节一致/直链、搜索、分享创建/取消、回收站列表/恢复/彻底删除、write_probe ✅——详见 [OneDrive 适配器](docs/OneDrive适配器.md) 与 [待验证清单](docs/待验证清单.md) |
| **接口覆盖** | [docs/API_COVERAGE.md](docs/API_COVERAGE.md)：百度 95 个 HAR 路径 + 夸克 24 接口 + 光鸭 30+ 接口的地毯式扫描矩阵（已实现/未实现原因）；另见 [联通云盘适配器](docs/联通云盘适配器.md)、[移动云盘适配器](docs/移动云盘适配器.md) 与 [UC网盘适配器](docs/UC网盘适配器.md) 的协议与接口表 |

详细报告：[docs/验收报告.md](docs/验收报告.md)

接口补全记录（2026-12-20）：[docs/接口补全-2026-12-20.md](docs/接口补全-2026-12-20.md)

---

## 3. 使用

### 3.1 添加/登录网盘（含同一网盘多账号）

1. **添加网盘 / 本机**（任何状态下都可点）：顶栏 **「＋ 添加」**、网盘页空状态按钮、
   或「设置 → 网盘账号 →『＋ 添加网盘 / 本机』」都会打开**选择弹窗**：
   百度网盘 / 夸克网盘 / 光鸭云盘 / 迅雷云盘 / 联通云盘 / 移动云盘 / OneDrive / 本机 / 演示网盘，并显示每类**已有实例数**；
   * 云盘可选后创建实例（同一家可加多个账号，标识 `baidu_2`、`quark_2`…，凭证在
     `数据/账号/<标识>/` 彼此隔离，可同时登录、随时在顶栏切换）；
   * 本机 / 演示网盘为单实例：已有则按钮变 **「切换」**，不会重复创建；
   * **即使把某类网盘（甚至全部）实例都删除，也能在这里重新添加**，不会卡死；
2. 右键任意顶栏网盘标签也可快捷操作：「登录/更换账号、退出登录、刷新、
   再加一个 XX 账号、移除实例」；
3. **登录方式（学习 V8/V9 老项目后增强）**：
   * **扫码**：二维码/链接/设备码三选一——可复制链接、复制设备码、保存二维码 PNG、随时刷新；
     二维码有 4 态提示（等待扫码/已扫码待确认/已过期/成功），过期可直接重新获取；
   * **Cookie**：按网盘给出获取指引（F12 → Network → 复制 Cookie），边粘贴边校验必填字段
     （百度 `BDUSS + STOKEN`，夸克 `__kps + __uid`）；夸克缺 `__puus` 会警告「下载直链可能被 CDN 拒绝」
     （V9 老项目实测结论）；支持带 `Cookie:` 前缀/多行/多余空格，一键打开对应网盘登录页；
   * **短信**（光鸭）：手机号格式校验 + 验证码 4~8 位校验，发送后 **60 秒重发倒计时**；
   * **令牌**（光鸭/迅雷/联通/移动）：光鸭可粘贴 access token 或登录接口的 JSON；迅雷可粘贴整段 localStorage
     登录态（`credentials_Xqp...`）或 `a1.` 开头的 refresh_token；联通可粘贴 `WoCloud-Web-Token`
     （UUID）、`wocloudinfo` base64 或整段 Cookie；移动可粘贴整段 Cookie（`authorization`/`ud_id`/`skey`）、
     `Basic ...` 值或浏览器登录回传 JSON；
   * **内置浏览器登录（百度/夸克/迅雷/联通/移动）**：百度/夸克的「短信登录」在网页登录框的风控组件里
     （纯 HTTP 老接口走不通，V8.3 老项目已实测，见 `网盘管理/v8_3/docs/实验_纯HTTP登录.md`），
     因此程序会用**自带的 Chromium 内核**（`登录内核/`）打开登录窗口：
     在里面点「短信登录」→ 填手机号 + 验证码（也可扫码/密码）→ 登录成功后通过 CDP 自动读取会话
     Cookie 导入，无需手工复制；窗口关闭或超时即取消，临时配置自动清理。
     不打开用户系统里的 Chrome/Edge，也不需要另外安装浏览器；
     内核缺失（不完整安装包）时会提示重装，也可用「Cookie」标签手动导入；
     正常关闭主程序会自动关闭并清理登录窗口；异常退出（崩溃/强杀）留下的内核进程
     会在下次启动时自动清扫，不会越积越多；
   * 同一网盘类型会记住上次使用的登录方式（如百度上次用 Cookie，下次默认 Cookie）。
4. 顶栏网盘标签：悬停显示「实例 / 账号 / 登录状态」；右键菜单可 **登录/更换账号、退出登录、
   刷新、再加一个同类型账号、移除实例**；状态点绿=已登录、黄=未登录、红=异常。

### 3.2 上传 / 下载 / 传输

* 上传：网盘页 →「⬆ 上传」→ 多选文件；或「⬆ 上传文件夹」→ 选择本地目录；
* 下载：勾选文件/目录 →「⬇ 下载」→ **弹窗选择本次下载位置**（可选择/新建目录，确认后记住为下次默认）；
* 跨盘：勾选条目 →「⋯ 更多 → 跨网盘传输」→ 选目标网盘 → 目标目录可手填，也可点 **「📁 浏览选择…」用鼠标逐级点击选择**目标网盘的目录；
* **目录操作先在后台预扫描、再按文件展开成独立任务**（对齐 V8 老项目「先遍历再逐文件建任务」）：
  - 状态提示「正在扫描 N 个目录…」；完成后每个文件一条任务，进度/重试/暂停都是真实文件级；
  - 目录为空（0 文件）时**不会创建任务**；程序会自动到同一家网盘的其他账号找同一路径，
    若别的账号有内容会弹「目录为空：换账号继续」，点确定即切换账号并继续下载/跨盘；
    所有账号都没有内容才提示核对路径；
  - 目录里的空子目录会在目标端补建（下载补建本地、上传/跨盘补建远端），保留多层结构；
  - 已存在且大小一致的文件会自动跳过（Toast 汇总「待传 N / 跳过 M」），重复下载/跨盘不会重复传输；
  - 多文件/大目录跨盘会按网盘实例限流（光鸭 2/百度 4/夸克 4/迅雷 4/联通 4/移动 4 并发），遇到服务端限频会自动冷却降并发重试；
* 传输页支持全部暂停/继续/取消、失败重试、清除已完成、打开下载目录；
* 任务行显示「源实例 → 目标实例」，多账号时不会看错是哪个账号在传；
* 跳过/幂等由计划层统一判定（下载按本地同大小、跨盘按目标端同大小），重试不会生成 `a(1).txt` 副本。

### 3.3.1 账号与容量

侧栏「账号」页为每个实例显示一张卡片（像 V8/V9 老项目的账号信息页）：

* **容量**：总量 / 已用 / 剩余 + 进度条与百分比；超过 80% 标黄、95% 标红；
  来源：百度 `/api/quota`、夸克 member 接口、光鸭 `/assets/v1/get_assets`、本机 `statvfs` 磁盘容量；
* **账号信息**：账号名、UID、会员等级与到期时间（夸克 `exp_at`、光鸭 `vipExpireTime`、百度 `vip_type/vip_level`）、
  百度头像地址、登录状态（含「已登录（只读）」与原因）；
* **详情弹窗**：展示各网盘接口返回的原始字段（配额、权益、会员、令牌 subject 等），便于核对；
* 支持「刷新全部 / 单实例刷新 / 登录 / 退出」；进入页面 30 秒节流自动刷新；CLI 对应命令
  `wp-cli --drive <实例> account`。

已知限制（与老项目一致）：百度部分只读会话的 `/api/quota` 会恒返回 `-6 用户未登录`（老 V9 实测同样如此），
此类实例容量显示「未获取」但账号/会员/只读原因仍可用；夸克凭证过期需重新扫码登录后才能读取容量。

### 3.4 常见故障：百度「会话只读 / errno:-6」

现象：百度实例显示已登录、能浏览/下载，但**上传、新建文件夹、改名、删除、分享**都失败，
提示「会话只读或已失效（errno:-6）」。

原因：百度的写操作需要 **CSRF 令牌（bdstoken）**，而它由 `gettemplatevariable` 用最新
Cookie 换取；如果浏览器里重新登录过（STOKEN 被轮换）、或 Cookie 里没有最新 `STOKEN`，
就会出现「读接口正常、写接口恒 -6」的只读会话。这是百度服务端判定，不是客户端 bug。

处理（任选其一）：
1. 点该实例「登录」→ **重新扫码**（会拿到最新 STOKEN）；
2. 或浏览器重新登录 [pan.baidu.com](https://pan.baidu.com/) → F12 复制最新
   `BDUSS=…; STOKEN=…`（建议连同 `BDUSS_BFESS`）→「登录 → Cookie」导入；
3. 若账号空间已超限（容量页 free=0），先清理/扩容。

GUI 会把这种状态标成 **「已登录（只读）」**（橙点/橙色状态），鼠标悬停/账号页可见提示；
打开程序时也会弹一次提醒。

另：删除实例只移除配置，**凭证目录会保留**（重新添加同标识实例可复用旧会话；要彻底清除请删
`数据/账号/<实例标识>/`）。删除某类全部实例后，用顶栏「＋ 添加」仍可重新创建。

### 3.3 敏感词守卫

「设置 → 敏感词守卫」开启并选策略（警告/拦截/自动改名），
在「敏感词」页维护**全局词**和**按网盘类型的词**。词库按网盘类型共享——同一网盘的所有账号实例
（如「百度网盘」与「百度网盘（2）」）通用；**本机上传不检查敏感词**（页面上也没有本机项）。
旧版本按实例保存的词库会在启动时自动归并到网盘类型。命中「自动改名」时用拼音替换命中词，
并按目标网盘字符集规则规避非法字符（百度：`\ / : * ? " < > |` → 全角等价、emoji 移除）。

---

## 4. 数据目录

**绿色模式**（可执行文件旁有 `portable` 文件或已存在 `数据/` 目录）：
所有数据在 `可执行文件/数据/`，适合 U 盘/解压即用。

**用户模式**（默认）：

| 平台 | 数据目录 |
|---|---|
| Windows | `%APPDATA%\网盘管理V10\` |
| Linux | `~/.local/share/网盘管理V10/` |

```
数据/
├─ 配置.json          # 网盘实例/传输/下载/界面/敏感词配置（可手工编辑）
├─ 任务.json          # 传输任务库（重启恢复）
├─ 敏感词.json        # 词库 + 命中改名记录
├─ 账号/<实例标识>/   # 每个网盘实例的凭证（独立隔离）
├─ 下载/              # 默认下载目录
├─ 缓存/              # 跨盘传输中转文件
└─ 日志/运行-*.log    # 运行日志（崩溃另见 崩溃.log）
```

可用环境变量 `WP_DATA_DIR=<目录>` 强制指定数据目录（开发/验收用）。

> 网盘凭证等价于账号密码：数据目录请勿提交版本库（`.gitignore` 已排除 `数据/`）。

---

## 5. 架构

```
crates/
├─ wp-core       数据模型 / 配置 / 路径 / 日志 / 敏感词守卫 / 工具
├─ wp-net        HTTP 客户端 / Cookie / 摘要与签名 / 下载器 / 重试
├─ wp-drive      统一 Drive trait + 本机驱动 + 演示网盘
├─ wp-drive-baidu / wp-drive-quark / wp-drive-guangya / wp-drive-xunlei   四家网盘协议实现
├─ wp-transfer   传输引擎（队列/并发/重试/暂停/持久化/跨盘）
└─ wp-gui        eframe/egui 图形界面（主程序）
```

* **进程内适配器**：V2 因为三家 Python 适配器的顶层包同名（`核心/`、`界面/`）而被迫用
  「每适配器一个子进程 + 行式 JSON 桥」；Rust 没有这个限制，直接 `Arc<dyn Drive>` 进程内调用，
  删掉整个桥层与 Python 运行时依赖。
* **全异步**：所有网络/传输在 tokio 上跑，GUI 线程只做渲染与事件循环；
  传输引擎在后台线程池调度，进度经共享快照渲染，界面不卡顿。
* **强类型**：`RemoteEntry / TransferTask / AccountInfo / DirectLink…` 全部 serde 强类型，
  取代 V2 的 dict + 中文键桥协议。

详见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) 与 [docs/PORTING.md](docs/PORTING.md)。

---

## 6. 已知限制与待验证

* **本机没有三家网盘的真实账号**：协议实现是逐行移植 Python 源码 + 纯函数单元测试
  （签名/状态码/响应解析/分片切分），但**登录、秒传、真实上传下载仍需真机回归**。
  验收步骤见 [docs/待验证清单.md](docs/待验证清单.md)。请把失败日志（`数据/日志/`）反馈。
* 分享/回收站：分享已实现协议；回收站与「云添加」为 P2（界面未暴露）。
* 上传断点续传：暂不支持（需要后端分片会话协议）；目录内单文件下载支持大小一致跳过/断点续传。
* Windows 上的构建/运行由 CI 验证编译与打包；GUI 截图验收在 Linux（Xvfb）完成。

---

## 7. 国内网络 / Cargo 镜像说明

仓库自带 `.cargo/config.toml`（crates.io → 中科大镜像）。这是为本机构建环境准备的
（本机 `CARGO_HOME` 被重定向，全局镜像配置会失效）。**换到别的机器/网络时**：

* 能直连 crates.io：删除 `.cargo/config.toml` 即可；
* 用其它镜像：把文件里的 `registry` 换掉。

## 8. 图标与品牌

![图标多尺寸预览](assets/icons/preview.png)

| 文件 | 说明 |
|---|---|
| `assets/icons/netdisk-manager.svg` | 主图标矢量源（≥48px 使用） |
| `assets/icons/netdisk-manager-small.svg` | 小尺寸专用版（16~32px 去掉星环与星屑，保证可辨识） |
| `assets/icons/netdisk-manager-{16,24,32,48,64,128,256,512,1024}.png` | 多尺寸 PNG（hicolor 主题 / 打包用） |
| `assets/icons/netdisk-manager.ico` | Windows 可执行文件图标（多尺寸 ICO） |
| `assets/netdisk-manager.desktop` | Desktop Entry 模板（安装脚本会替换 Exec 路径） |
| `assets/icons/hero.png` / `preview.png` | 品牌横幅 / 多尺寸预览（文档用） |

图标设计：深空极光底（蓝→紫）+ 白色云朵（内含负空间上传箭头）+ 行星环上三颗「网盘星」
（百度蓝 / 夸克紫 / 光鸭橙）——**一个云，管三盘**。

## 9. 目录

```
网盘管理_V10/
├─ Cargo.toml / Cargo.lock      # workspace
├─ crates/                      # 8 个 crate（见上）
├─ docs/
│  ├─ research/                 # 重写前对四个 Python 项目的只读研究规格（协议事实源）
│  ├─ ARCHITECTURE.md
│  ├─ PORTING.md                # Python → Rust 移植对照表
│  └─ 待验证清单.md
├─ scripts/                     # 构建 / 无头冒烟脚本
└─ .github/workflows/build.yml  # Linux + Windows CI
```

> 本项目是**独立重写**：源项目只读参考，未修改任何源文件；研究规格文档保留了
> `文件:行号` 引用，便于回溯核对。

## 10. 播放器规划（设计阶段，未实现）

计划新增「播放器页」：播放**网盘视频**、**本地视频**与 **4K/ISO 蓝光原盘**，要求**完整字幕**、
**4K 流畅**、后期接入 **AI** 与 **弹幕**，并保证**源码可控**。

- **架构设计（当前方案）**：[docs/PLAYER_ARCHITECTURE.md](docs/PLAYER_ARCHITECTURE.md)
  （libmpv 媒体内核 LGPL 构建 + 双渲染模式 + 完整字幕 + 流缓存 + AI 子系统 + 弹幕子系统 + 源码可控构建）
- **任务计划**：[docs/PLAYER_TASKS.md](docs/PLAYER_TASKS.md)
  （M0 技术验证 → M1 播放内核 → M2 完整字幕 → M3 源接入/ISO → M4 AI 基建+翻译 → M5 弹幕 → M6 打包验收 → M7 进阶；
  约 50–72 人日，待确认后开工）

### 进度（2026-10-19）

| 里程碑 | 状态 | 证据 |
|---|---|---|
| **M0 技术验证** | ✅ 完成 | [PLAYER_M0_RESULTS.md](docs/PLAYER_M0_RESULTS.md)：LGPL libmpv 一键构建（3.3MB/3min）、Mode A render API 出帧+UI 同帧合成、ASS 弹幕副字幕轨、VAAPI copy-back（4K HEVC CPU 0.76→0.27 核）、HLS 真机播放+seek |
| **M1 播放内核** | ✅ 完成（Linux） | GUI 真实 libmpv 播放：`25-真实播放.png`（真实帧满铺，bbox 偏差 ≤1px，00:17/00:20）；`cargo test --workspace` **543 passed / 0 failed**；headless 冒烟 **25/25**（含真实播放 case）；真机桌面零拷贝/4K60/Windows ANGLE 待下一轮 |
| **M3 真机矩阵** | ✅ 三盘验证 | [PLAYER_REAL_DEVICE_MATRIX.md](docs/PLAYER_REAL_DEVICE_MATRIX.md)：百度/夸克/光鸭 6 用例（含夸克 HLS 173MB、光鸭 727MB）mpv 可播+seek；脚本可复跑 |
| **流自适应/健壮性** | ✅ 完成 | 首字节 55.8s→0.84s（66×）、mpv 端到端起播 26s→12.2s（2.1×）、seek 优先预读、弱网自适应（预读 128→32MB）、**上游 4xx 连续失败熔断**（百度 31326：41 次换链→≤2，3s 内可读 502）；见 [PLAYER_PERF.md](docs/PLAYER_PERF.md) |
| **M6 合规运行时** | ✅ 完成（Linux） | 自建 **LGPL FFmpeg 8.0** + 重链 LGPL libmpv（libavcodec.so.62，sha256 4994092c…）→ 自包含 `播放器运行时/`（126MB/108 依赖 .so，patchelf rpath）**合规校验 PASS**（无 x264/x265/rubberband、7 个 FFmpeg 库全部自建 LGPL、LD_DEBUG 系统 libavcodec 加载 0 次）；干净 env dlopen + 1080p 播放首帧 38–115ms；发布验收 22 项 PASS（[PLAYER_PACKAGING.md](docs/PLAYER_PACKAGING.md)） |
| **M2 字幕真机** | ✅ 完成 | [PLAYER_SUBTITLE_M0.md](docs/PLAYER_SUBTITLE_M0.md)：外挂 SRT/VTT/ASS、ASS 样式+定位、主+副字幕同屏、内嵌 SRT mkv、**AI 双语注入端到端**（像素级差分证据 15+4 用例）；接口补齐（副字幕命令/字体目录/自动加载）+ [PLAYER_E5_RESULTS.md](docs/PLAYER_E5_RESULTS.md) 真机复测（sub-reload/AI 重译生效、发行运行时下验证） |
| **M7 AI P3** | ✅ 原型 | [PLAYER_AI.md](docs/PLAYER_AI.md) §5：字幕摘要/章节生成（窗口分批/JSON 容错/缓存/降级），`cargo run -p wp-ai --example summarize_srt` 无 key 可跑；81 测试 all-features |
| **M6 Windows 准备** | ✅ 资产就绪 | `.github/workflows/player-windows.yml`（MSYS2 LGPL FFmpeg+mpv 构建+打包+验证）、`scripts/fetch-angle.ps1`（ANGLE 固定来源+sha256 pin）、`scripts/windows-verify.ps1`（W1–W7）；[PLAYER_WINDOWS_ANGLE.md](docs/PLAYER_WINDOWS_ANGLE.md) 用户机器验证步骤 |
| **M3 GUI 网盘播放** | ✅ 打通 | `26-网盘播放-光鸭mkv.png`（代理流 694MB，seek 120s）、`27-网盘播放-夸克HLS.png`（HLS 直连，seek 60s）、`28-网盘播放-百度不可播提示.png`（31326 可读提示不崩）；`--play-remote/--seek-ms` 验收参数；真网盘用例在 smoke 中默认跳过（`WP_SMOKE_REAL_NET=1` 开启） |
| 流代理 | ✅ 完成 | [PLAYER_STREAM_M0.md](docs/PLAYER_STREAM_M0.md)：三盘 Range 206、磁盘预读缓存/过期换链、夸克 HLS 决策；性能数据见 [PLAYER_PERF.md](docs/PLAYER_PERF.md)（起播=chunk/带宽、缓存命中 seek 0.2–9.5ms、多连接聚合 4–5×） |
| 夸克大文件 | ✅ 完成 | [PLAYER_QUARK_STREAM.md](docs/PLAYER_QUARK_STREAM.md)：23018 突破 → 云端转码 HLS 真机可播可 seek |
| 字幕/弹幕内核 | ✅ 完成 | 字幕 59+5、弹幕 80+6 测试；格式矩阵与集成素材在 `出/验收截图/字幕弹幕/` |
| AI 子系统 | ✅ 基础完成 | [PLAYER_AI.md](docs/PLAYER_AI.md)：远端/本地 LLM、本地 whisper ASR、翻译→双语 ASS 闭环（wp-ai 67 测试 all-features） |
| 蓝光主标题 | ⏳ 下一轮 | 需未加密 ISO/BDMV 样本做 E6 |
| Windows ANGLE | ⏳ 需 Windows 测试机 | 方案见 [PLAYER_WINDOWS_ANGLE.md](docs/PLAYER_WINDOWS_ANGLE.md) |
- **性能压测与调参**：[docs/PLAYER_PERF.md](docs/PLAYER_PERF.md)（起播公式/seek/弱网/HLS 实测 + 4K 参数建议）
- **第一轮调研记录**：[docs/PLAYER_RESEARCH.md](docs/PLAYER_RESEARCH.md)
  （只读研究 tealinux-iso / VLC；含 VLC 嵌入 API、许可证、Tea Linux 发行范式；附第二轮 mpv 补充事实）

> 阶段结论：媒体内核选 **libmpv（LGPL 动态链接，pin v0.41.0）**——完整字幕栈（libass + 位图字幕）、
> 硬解/HDR、libbluray 蓝光、AI 挂钩点与源码自建能力都是最优；渲染按平台双模式
> （Linux 进程内 GL render API；Windows 原生子窗口 + D3D11VA）；网盘流走本地磁盘预读缓存代理；
> 弹幕后续以「egui 覆盖层（Mode A）/ 预生成 ASS 弹幕轨（Mode B）」双通道接入。

## 文档

- [内置登录交付说明](docs/内置登录-交付说明.md)（架构/增删/验证矩阵/剩余人工验证）
- [内置登录真机验证清单](docs/内置登录-真机验证清单.md)
- [JS 宿主替代浏览器可行性](docs/JS宿主替代浏览器-可行性.md)（含每轮实验记录）
