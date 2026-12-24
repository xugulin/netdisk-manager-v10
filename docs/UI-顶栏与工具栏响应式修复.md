# UI 修复：顶栏与浏览页工具栏重叠（2026-12-24，未发布）

> 用户反馈两处重叠：
> 1. 顶部「网盘标题 / 网盘实例标签」与右侧「账号 / 容量状态栏」重叠（多实例 + 较窄窗口时）。
> 2. 文件浏览页操作工具栏（上传 / 下载 / 重命名 / 删除…）与右侧账号 + 容量信息重叠。

## 修复

### 1. 顶栏响应式两行（`crates/wp-gui/src/app.rs`）

- `topbar` 拆为 `topbar_brand` / `topbar_drives` / `topbar_right` 三个 helper。
- 宽度 < 计算阈值时改用两行：
  - 第 1 行：Logo / 网盘管理 v版本（左） + 主题、当前容量条、账号状态菜单（右）；
  - 第 2 行：**全部网盘实例标签 + ＋添加**（独占整行，不再与右侧状态区挤在一行）。
- 阈值：`1500 + max(drives-7,0)*110` px；实例越多越早切两行。
  - 1200–1499 宽：两行（用户截图 1200 窗口即此情况）；
  - 1600 宽 + 7 实例：仍为单行（已验证不重叠）；
  - 顶栏高度：两行 88px，单行仍 52px。
- 账号状态菜单文字加 `ellipsis(…, 18)`，超长实例名不再挤压右侧。
- 实现注意：在 top panel 的纵向布局里，`horizontal_centered` 会吃掉全部剩余高度，导致第二行可用高度为 0；改用固定行高的 `allocate_ui_with_layout(vec2(width, 26/28), left_to_right(Align::Center))`。
- 右侧账号/容量组仍用 `right_to_left`，但只放在第 1 行；两行互不共享水平空间。

### 2. 文件浏览页工具栏（`crates/wp-gui/src/pages/browser.rs`）

- 操作按钮行由固定 `ui.horizontal` 改为 `ui.horizontal_wrapped`；宽度不够时按钮自动换行，不再溢出。
- 账号 / 容量信息从按钮行中移出，固定在工具栏下方独立一行，右对齐：
  `🟢 已登录  <账号>  <used / total>（已用 %）`
- 该独立行用固定高度 `allocate_ui_with_layout(vec2(width, 20), right_to_left)`；
  不能直接 `with_layout(right_to_left)`，否则在纵向布局中会占满剩余高度并把内容垂直居中到页面中部（已踩坑并修复）。
- 工具栏上方路径行/排序不受影响；文件表格照常从下方开始。

## 验证截图（`出/会员限速研究/logs/xunlei_reverse/`，未提交）

| 场景 | 文件 |
|---|---|
| 1200×800 最小宽度：两行顶栏 + 工具栏账号行独立 | `ui-fix-browser-1200.png` |
| 1280×800：两行顶栏 + 正常表格 | `ui-fix-browser-1280d.png` |
| 1600×900：宽屏单行顶栏不重叠 | `ui-fix-browser-1600.png` |

- 截图数据：`出/会员限速研究/layout_test_data`（7 个网盘实例；测试后已恢复 `ui.window_size=[1280,800]`）。
- 修复后 `cargo check -p wp-gui` 通过；`cargo test -p wp-gui` 81 通过 / 1 ignored（首次并行跑有 1 个波动失败，重跑通过）。

## 未发布

仅本地修改与构建；未 push、未创建 Release。此前本地提交 `99a89b1`（迅雷新版登录）仍在 `origin/main` 前 1 个提交，本次改动另作本地提交、不推送。
