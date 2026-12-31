# Windows 10/11 构建脚本（PowerShell）：产出单文件 exe（绿色版）。
#
# 用法（在项目根目录打开 PowerShell）：
#   powershell -ExecutionPolicy Bypass -File .\scripts\build-windows.ps1
#   powershell -ExecutionPolicy Bypass -File .\scripts\build-windows.ps1 -Portable
#
# 前置：
#   1) 安装 Rust（https://rustup.rs），默认 MSVC 工具链；
#   2) 安装 Visual Studio Build Tools（含“使用 C++ 的桌面开发”）；
#   3) 无需 GTK/Qt 等系统 GUI 依赖（egui 自带窗口/渲染依赖，走系统 OpenGL）。
param(
  [switch]$Debug,
  [switch]$Portable
)
$ErrorActionPreference = "Stop"
# 统一编码：cargo / cargo metadata 以 UTF-8 输出；PowerShell 5.1 默认按控制台代码页(GBK)
# 解码，会把中文工程路径（如 E:\我的项目\网盘管理V10）解成乱码。调用原生程序前先改 UTF-8。
try {
  $utf8 = New-Object System.Text.UTF8Encoding($false)
  [Console]::OutputEncoding = $utf8
  $OutputEncoding = $utf8
} catch {}
$root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $root

Write-Host "==> 构建" -ForegroundColor Cyan
if ($Debug) {
  cargo build -p wp-gui -p wp-cli
} else {
  cargo build --release -p wp-gui -p wp-cli
}

# 用 cargo metadata 解析真实产物路径（尊重 CARGO_TARGET_DIR）
$meta = cargo metadata --format-version 1 --no-deps | ConvertFrom-Json
$mode = if ($Debug) { "debug" } else { "release" }
$targetDir = $meta.target_directory
if (-not (Test-Path -LiteralPath $targetDir)) {
  # 兜底：个别环境下 cargo metadata 的中文路径仍被错误解码，回退到默认 target 目录
  $fallback = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root "target" }
  if (Test-Path -LiteralPath $fallback) { $targetDir = $fallback }
}
$bin = Join-Path $targetDir (Join-Path $mode "网盘管理.exe")
if (-not (Test-Path -LiteralPath $bin)) { throw "构建产物不存在：$bin" }
Write-Host "==> 产物：$bin" -ForegroundColor Green
Get-Item $bin | Format-List Length, FullName

# 播放器运行时（libmpv + 依赖 DLL + ANGLE）必须与 exe 同级的「播放器运行时\」。
# 缺了它真实引擎加载失败，视频只会停在「真实播放引擎不可用」/ 过去更糟：悄悄播演示画面。
$runtimeSrc = Join-Path $root "播放器运行时"
function Publish-PlayerRuntime([string]$destExeDir) {
  if (-not (Test-Path -LiteralPath $runtimeSrc -PathType Container)) {
    Write-Host "==> 警告：未找到 播放器运行时\ —— 缺 libmpv 时视频无法真实播放（不会再回退演示画面）。" -ForegroundColor Yellow
    Write-Host "    可用 .github/workflows/player-windows.yml 构建，或把含 libmpv-2.dll 及其依赖的 播放器运行时\ 放到仓库根目录。" -ForegroundColor Yellow
    return
  }
  New-Item -ItemType Directory -Force -Path $destExeDir | Out-Null
  $dst = Join-Path $destExeDir "播放器运行时"
  if (Test-Path -LiteralPath $dst) { Remove-Item -LiteralPath $dst -Recurse -Force }
  Copy-Item -LiteralPath $runtimeSrc -Destination $dst -Recurse -Force
  Write-Host "==> 已随 exe 放置播放器运行时：$dst" -ForegroundColor Green
}
# 直接运行 target\<mode>\网盘管理.exe（README 的从源码构建流程）也要能找到随包运行时
Publish-PlayerRuntime (Split-Path -Parent $bin)

if ($Portable) {
  $out = Join-Path $root "出\网盘管理-win64"
  # 先打包到临时目录再整体替换：不能直接删 $out（里面可能有用户 数据\：账号/日志/下载）
  $stage = Join-Path $root "出\.网盘管理-win64.打包临时.$PID"
  if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
  New-Item -ItemType Directory -Path $stage | Out-Null
  $outForData = $out
  $out = $stage
  New-Item -ItemType Directory -Path $out -Force | Out-Null
  Copy-Item $bin (Join-Path $out "网盘管理.exe")
  $cli = Join-Path $targetDir (Join-Path $mode "wp-cli.exe")
  if (Test-Path -LiteralPath $cli) { Copy-Item $cli (Join-Path $out "wp-cli.exe") }
  Copy-Item "docs" (Join-Path $out "docs") -Recurse -ErrorAction SilentlyContinue
  Copy-Item "README.md" $out -ErrorAction SilentlyContinue
  if (Test-Path "assets/icons") {
    $iconOut = Join-Path $out "图标"
    New-Item -ItemType Directory -Force -Path $iconOut | Out-Null
    Copy-Item "assets/icons/netdisk-manager.ico" $iconOut -ErrorAction SilentlyContinue
    Copy-Item "assets/icons/netdisk-manager*.png" $iconOut -ErrorAction SilentlyContinue
    Copy-Item "assets/icons/hero.png","assets/icons/preview.png" $iconOut -ErrorAction SilentlyContinue
  }
  # 内置登录内核（Chromium for Windows）
  $kernel = Join-Path $root "登录内核"
  if (Test-Path $kernel) {
    Copy-Item $kernel (Join-Path $out "登录内核") -Recurse -Force
    Write-Host "==> 已打包登录内核"
  } else {
    Write-Host "==> 提示：未找到 登录内核\，登录窗口不可用；先跑 .\scripts\fetch-login-chromium.ps1" -ForegroundColor Yellow
  }
  # 播放器运行时（没有它绿色版只能播演示画面 —— v1.0.2 发行包就漏了这一步）
  Publish-PlayerRuntime $out
  # 绿色版标记：数据写在 exe 旁（U 盘/解压即用）
  New-Item -ItemType File -Path (Join-Path $out "portable") | Out-Null
  # 保留用户数据目录
  $dataOld = Join-Path $outForData "数据"
  if (Test-Path $dataOld) {
    Move-Item $dataOld (Join-Path $stage "数据")
    Write-Host "==> 已保留数据目录"
  }
  if (Test-Path $outForData) { Remove-Item -Recurse -Force $outForData }
  Move-Item $stage $outForData
  Write-Host "==> 绿色版目录：$outForData" -ForegroundColor Green
  Write-Host "    运行：$outForData\网盘管理.exe --demo"
}
