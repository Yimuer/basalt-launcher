# Basalt 启动器 / Basalt Launcher

> **当前默认实现为纯 Rust + Slint（无 WebView、无 .NET）。** 源码见 `rust/`，构建 `rust\build.cmd`、安装 `rust\install.cmd`，安装位置为 Basalt 根目录下的 `launcher-rust/`；`launch.vbs` 按 **Rust → Tauri → WinUI 3 → WPF** 顺序取第一个存在的实现，删掉 `launcher-rust\` 即回滚到 Tauri 版。下文主体保留为 WPF 回退版说明。

## 当前实现：纯 Rust + Slint（推荐）

[`rust/`](rust/) 是三份重写里最干净的一份：**Slint 1.19 原生控件树 + winit 软件渲染后端**，一个 exe（~6 MB）把 Tauri 版的业务逻辑全部搬过来，连 WebView2 都不要了：

- 界面用 `.slint` 声明式重写（`src/ui.slint`）：状态卡、`/metrics` 读数、模型下拉、外观卡（深/浅/跟随系统 × 实色/Mica/亚克力/壁纸）、Fluent 开关与分段按钮、40 px 自绘标题栏，配色与 Tauri 版逐值对齐
- **托盘不再借道 WebView**：`src/tray.rs` 直接 `Shell_NotifyIconW` + `TrackPopupMenuEx`，图标仍按状态上色 + 整幅数字（沿用 Tauri 版自绘位图方案），单击叫面板 / 双击叫窗口 / 右键全套菜单
- **材质是 DWM 真材质**：`DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE)` 直接对 winit 窗口设 Mica / 亚克力，Slint 侧只画半透明卡片层；壁纸取色仍是两级降采样近似 Mica
- **窗口外观（2026-12-08）**：`DWMWA_WINDOW_CORNER_PREFERENCE=DWMWCP_ROUND` 显式锁圆角；Slint 侧叠一层 1px 边框覆盖层（深浅色自适应、不带 TouchArea 所以不拦点击）提高与其他窗口的区分度；`WM_SETICON` 设任务栏 / Alt-Tab 图标（源 `launcher.png` 缩 64×64，缺失退化为状态色托盘图）
- **托盘读数图标几何（2026-12-08 修）**：5×7 字模数字的 `cell` / 居中改按**边框内圈**（`s-2pad-2bw`）算并四舍五入，边框收薄（`bw=(s-2pad)/24`）留余量；prefill ≥1000 显示 `2k` 而非 `2.1k`（读数限 ≤3 字符）——修「数字顶穿边框 + 不居中」
- **字间距统一（2026-12-08）**：`Seg` 分段按钮加 10px 左右内边距（原先 chip 零内边距 + 行 spacing 仅 3px，相邻标签挤一起、选中背景贴字）；字符串分隔符统一为单空格 ` · `（原先 metrics/meta 行 `"   ·   "` 三空格、footer 两空格、副标题一空格三套并存，导致「有的字很挤有的很宽」）。间距由组件 padding 统一供给了，别再往字符串里塞空格
- **自绘下拉框（2026-12-08 下午，当晚修锚点）**：主题 / 背景材质 / 加载模型 / 推理引擎四组选择全部改为自绘 `Dropdown`（当前值 + ChevronDown 按钮）。std ComboBox 依旧不可用（配色跟系统调色板），弹层颜色全走 `TH`：深浅色跟随、不透明 `popup-bg` 实底、选中项主题色 ✓、hover 高亮。弹层 = **窗内共享 overlay**：`UI.active-dd` 全局开关（0 关 / 1 模型 / 2 主题 / 3 材质 / 4 引擎），MainWindow 末尾声明四个 `DropOverlay`（声明序 = 置顶绘制）+ 一层透明 scrim 点空白关闭；锚点坐标取按钮的 `absolute-position`，贴底行自动向上翻、越右缘贴内缘。**不用 `PopupWindow`**：`show_popup`（i-slint-core window.rs）把「锚元素窗口坐标 + 父内偏移 + 绑定的 x/y」叠加再夹进窗口，绑 `absolute-position` 等于窗口坐标算两遍——弹层飞窗口右下/右缘、离点击处很远；窗内 overlay 锚点精确、还能 PrintWindow 直接拍（验证脚本 `dev\ov-test.ps1` / `ov-close.ps1`）
- **Emerald 引擎切换（2026-12-11）**：主卡片新增「推理引擎」下拉，可在 Basalt（`engine-v2`，模型档也可指向 `engine-dual`）与 Emerald 0.5.68（N1X 分支，`emerald-0.5.68`）之间切换。选择写入 `bin\engine-select.txt`，`bin\config.cmd` 调用 `bin\engines\<id>.cmd` 设置 `BASALT_EXE` / `ENGINE_NAME`；服务运行中切换会自动停止并按新引擎重启。Emerald 只支持 Qwen4 破甲包，加载 Flash-Next 时会提示先切回 Basalt。副标题和页脚按 `ENGINE_NAME` + `ENGINE_BUILD` 显示，版本改从 `basalt.exe --version` 读取（避免 FileVersion 为空时误报 0.4.1）
- **自启行对齐（2026-12-08）**：`AutoRow` 图标改固定 20px 居中盒（Segoe Fluent Icons 字形 advance 不一，电源 vs 铃铛会把标题推出逐行错位的空档）；「已开启」徽章从紧跟标题改为与 toggle 同组右对齐（原先徽章右侧拖一整条无主空档）。列内 `horizontal-stretch` 撑开，徽章 ↔ toggle 恒 12px
- 单实例互斥体仍与 WPF/Tauri 版**共用** `Local\BasaltLauncher`；设置文件仍是 `%LOCALAPPDATA%\BasaltLauncher\settings.json`；`-StartInTray` 参数、开机自启两项、关机看门狗全部沿用
- 线程模型：worker 线程 1.2 s 轮询写共享快照，UI 线程定时器把快照推给 Slint 属性，托盘线程自己跑 Win32 消息循环；跨线程只传像素/字符串，不传 UI 对象
- **标题栏拖拽不走模态循环**：`WindowMoveArea` / winit `drag_window` 最终 post `WM_NCLBUTTONDOWN+HTCAPTION` 进 DefWindowProc 的模态移动循环，鼠标抬起一旦丢失整个 UI 线程卡死（所有按钮没反应 + 标题栏「(未响应)」、原生标题栏冒出来）。改为：`TouchArea` 按下只通知 `drag_start` 记录光标-窗口偏移，独立工作线程轮询光标 + `SetWindowPos` 移窗，`GetAsyncKeyState` 检测到左键松开即停——全程无模态循环
- **锁纪律**：`refresh_ui → build_ui_snapshot` 会重锁 `settings` 等全部 `st.*` 锁，所以 `set_theme` / `set_material_pref` 这类 setter **必须**在调 `refresh_ui` 前释放 `settings` 锁（限定在 `{}` 块内），否则同线程重入死锁——这正是此前「点外观/主题按钮没反应」的根因
- 构建：装 Rust（rustup 默认工具链）即可，无 Node。`rust\build.cmd` → 产物 `%CARGO_TARGET_DIR%\release\basalt-launcher-rust.exe`；`rust\install.cmd` 拷到 `<root>\launcher-rust\`。国内网络建议配 rsproxy 镜像

## 回退一：Tauri 2

删掉 `<root>\launcher-rust\` 后 `launch.vbs` 自动落到这份。

[`tauri/`](tauri/) 是 Rust + Tauri 2 重写版（原生 ARM64，单 exe，无 .NET/PowerShell 运行时）：

![Tauri 版界面（浅色主题 + Mica，实时 /metrics）](screenshot-tauri.png)

- 功能与 WPF/WinUI 3 版对齐：启停服务、状态卡（PID/时长/模型/端口/上下文）、`/metrics` 读数（解码/prefill tok/s、GPU、温度、显存）、模型下拉切换（运行中自动重启）、监控面板收放、双开机自启、收进托盘、告警系统通知、深浅主题 + 跟随系统、深/浅色板同款配色
- 托盘图标沿用「状态着色 + 整幅数字」方案（Rust 内自绘 RGBA 位图，内置 5×7 数字字模）
- 单实例互斥体与 `show.request` 约定与 WPF 版**共用**（`Local\BasaltLauncher`），两版不会同时抢托盘
- 材质升级：`实色 / Mica / 亚克力 / 壁纸取色`——Mica 与亚克力是 **DWM 系统真材质**（WPF 拿不到的那个东西，Tauri 一行 `set_effects` 就拿到了）；设置文件沿用 `%LOCALAPPDATA%\BasaltLauncher\settings.json`，旧的 `translucent` 自动映射为 `acrylic`
- 构建（Windows ARM64/64）：装 Rust（rustup 默认 MSVC 工具链）+ Node 18+，进 `tauri/` 跑 `build.cmd`（内部走 `npm run tauri -- build --no-bundle`；国内网络建议配 rsproxy/npmmirror 镜像，仓库 `.npmrc` 已指 npmmirror），产物 `%CARGO_TARGET_DIR%\release\basalt-launcher-tauri.exe`；`build.cmd install` 或 `install.cmd` 拷到 `<root>\launcher-tauri\`
- 前端为纯 HTML/CSS/JS（`tauri/src/`，`withGlobalTauri`，无打包器/无 npm 依赖运行期）；业务逻辑（状态机、config.cmd 解析、托盘、面板收放）全部在 Rust `src-tauri/src/main.rs`

## 回退二：WinUI 3 版

[`winui3/`](winui3/) 使用 Windows App SDK 2.7 / WinUI 3，支持真正的系统 Mica、Mica Alt、Desktop Acrylic、深浅主题、实时引擎状态、托盘和三项登录自启。详细构建、安装、测试与回滚说明见 [`winui3/README.md`](winui3/README.md)。

The current implementation is a WinUI 3 app in [`winui3/`](winui3/). The original PowerShell/WPF launcher is retained below and remains available as a fallback.

## WPF 回退版（Legacy）
Fluent 风格的 [Basalt](https://github.com/yanmindi/basalt-arm-sm121) 本地推理服务启动器：启动 / 停止服务、开机自启动、状态卡（PID、运行时长、模型、端口、上下文），以及打开网页 / 引擎日志 / 参数配置。Windows 11，纯 Windows PowerShell 5.1 + WPF，单目录、无第三方依赖。

A Fluent-style control panel for a [Basalt](https://github.com/yanmindi/basalt-arm-sm121) local inference server on Windows: start / stop the service, toggle logon autostart, watch health, PID and uptime, and jump to the web UI, engine log or config file. Pure Windows PowerShell 5.1 + WPF — no Python, no Node, no packages.

![启动器界面](screenshot.png)

## 功能

- **启动 / 停止服务**：调用 Basalt 自带的 `start.cmd silent` 与 `stop.cmd`；启动中途也能停下（会连同启动链一起结束）
- **状态卡**：每 1.2 秒轮询 `/health` + `logs\serve.pid`，显示 运行中 / 正在加载模型 / 正在启动 / 正在停止 / 启动失败 / 已停止，以及 PID、运行时长、模型名、端口、上下文
- **开机自启动（两条，各管各的）**：**服务**那条写 / 删 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\BasaltLocalAI`，与 `bin\autostart.cmd` 是同一项，登录 Windows 后由 `bin\boot.vbs` 静默拉起服务；**启动器**那条写 / 删 `HKCU\...\Run\BasaltLauncher` = `wscript.exe "<launcher 目录>\launch.vbs" -StartInTray`，登录后把启动器自己拉起来、直接收进托盘（不弹窗口、不加载模型，托盘菜单里也有同名勾选项）
- **快捷入口**：打开网页（`http://127.0.0.1:8080`）、引擎日志、`bin\config.cmd`
- **不打断服务**：点 ✕ 不会停止服务，而是把启动器收进系统托盘（可以在托盘菜单里关掉这个行为）
- **系统托盘**：收起后右下角留一个图标，悬停显示服务状态；**单击** = 打开右下角监控面板并把焦点给它（面板失焦即自动隐藏，点别处就收起），**双击** = 叫回主窗口，右键菜单 = 显示主窗口 / 启动服务 / 停止服务 / 打开网页 / 显示·隐藏监控面板 / 登录时启动·藏在托盘（勾选项）/ 关闭时收进托盘（勾选项）/ 退出。只有「退出」才会真的关掉启动器
- **单实例**：重复双击只会把窗口叫到前台——窗口收在托盘里时也一样，第二个实例会自己退出并让第一个把窗口显示出来（带 `-StartInTray` 的第二个实例只记日志、不叫窗口，免得登录自启撞车时弹窗）
- **监控读数**：状态卡多一行 空闲/生成中、tok/s、GPU%、温度、显存（`GET /metrics`，约 3.6 秒一次）；同一份数据进托盘悬停文字，托盘图标按状态上色（空闲=系统强调色 / 生成=绿 / 加载=黄 / 告警=红 / 停止=灰）
- **收放监控面板**：界面和托盘菜单里的「监控面板」显示 / 隐藏 `tray\tray.py` 那块桌面面板——它现在以 `--no-tray` 跑，不再挂第二个托盘图标；面板**默认开机隐藏**，托盘图标单击 / 面板按钮打开时拿到焦点，**失焦自动隐藏**（右键菜单开着时不隐藏）；托盘图标单击只"打开并提焦"，要藏它点别处或双击面板本身；面板自己的右键菜单里有「Basalt 启动器窗口」反向叫回这里。`tray.py --show` 可恢复开机即显示的老行为
- **系统通知身份**：托盘提示走 Windows 通知中心，抬头是「Basalt 启动器」+ 自己的图标（进程 AUMID + 启动时在 `HKCU\...\AppUserModelId` 注册 `DisplayName` / `IconUri`）
- **Fluent 细节**：系统强调色、Fluent 开关 / 按钮 / 深色 ToolTip、加载时旋转的状态图标、自绘 40 px 标题栏与窗口按钮

## 界面

Windows 11 深色 Fluent：`#202020` 近 Mica 底色、`#2B2B2B` 卡片、4/6/8 px 圆角、Segoe UI Variable 字体。主按钮使用**系统强调色**（读 `UISettings.AccentColor`，失败回退 `#0078D4`），所以系统换主题色时会自动跟着变。**深色 / 浅色 / 跟随系统**三档主题与三种背景材质见下面「外观」一节。

## 外观

界面下方「外观」卡里两组分段按钮，点了立刻生效并写进 `%LOCALAPPDATA%\BasaltLauncher\settings.json`（`theme` = `dark`/`light`/`system`，`material` = `opaque`/`translucent`/`wallpaper`）。

- **主题：深色 / 浅色 / 跟随系统**。「跟随系统」时每 3.6 秒读一次 `HKCU\...\Themes\Personalize\AppsUseLightTheme`（不挂 WndProc 钩子），系统深浅色一改界面下一拍跟上。颜色只集中在 `launcher.ps1` 顶部 `$script:ThemePalettes` 两张表，XAML 全用 `{DynamicResource XxxBrush}`，换主题 = 往窗口资源字典里换刷子，不重建窗口、不影响托盘。
- **背景材质**：`实色`（默认）/ `半透明`（卡片带 alpha，能看穿到桌面，WPF 没有毛玻璃模糊）/ `壁纸取色`（读桌面壁纸 → 两级降采样糊成色块 → 叠系统强调色和主题遮罩，近似 Win11 的 Mica；读不到壁纸自动退回实色）。
- 材质只换画刷、不改窗口样式，运行中随时切；切换本身不会重建托盘图标。

## 环境

- Windows 10 1809+ / Windows 11（按 Windows 11 Fluent 设计；Win10 上自动退回 Segoe UI / Segoe MDL2）
- Windows PowerShell 5.1（系统自带，不需要 PowerShell 7）
- 一个 Basalt 部署，目录里至少有：
  - `start.cmd`（支持 `start.cmd silent`）
  - `stop.cmd`
  - `bin\config.cmd`（提供 `HOST` / `PORT` / `MODEL_NAME` / `MAX_CONTEXT` / `PIDFILE` / `LOG`）
  - 引擎的 `/health` 接口（就绪返回 200）
- 启动器本身不需要 Python / Node / 任何第三方包（「监控面板」只是负责显示 / 拉起 `tray\tray.py`，那个进程才需要 Python）

## 安装

1. 把整个仓库放进 Basalt 根目录，目录名用 `launcher`，例如：

   ```
   C:\Program Files\basalt\
     start.cmd
     stop.cmd
     bin\config.cmd
     launcher\            <- 本仓库
       launcher.ps1
       launch.vbs
       ...
   ```

2. 运行 `install-shortcuts.ps1`（当前用户即可，免管理员），会在桌面和开始菜单创建「Basalt 启动器」。
3. 双击快捷方式。

如果不想放在 Basalt 目录里，也可以显式指定根目录：

```powershell
powershell -NoProfile -STA -ExecutionPolicy Bypass -File .\launcher.ps1 -Root "D:\basalt"
```

`launcher.ps1` 默认把**上一级目录**当 Basalt 根目录，从中读 `bin\config.cmd`、调用 `start.cmd` / `stop.cmd`。

## 文件

| 文件 | 作用 |
|---|---|
| `launcher.ps1` | 主程序（UTF-8 带 BOM，需 Windows PowerShell 5.1 / STA） |
| `launch.vbs` | 隐藏控制台启动 powershell（快捷方式指向它）；多余参数原样转给 `launcher.ps1`，开机自启靠它传 `-StartInTray` |
| `launcher.cmd` | 双击入口，无窗口 |
| `launcher-debug.cmd` | 带控制台启动，排错用 |
| `install-shortcuts.ps1` | 重建桌面 / 开始菜单快捷方式（当前用户，免管理员） |
| `launcher.ico` / `launcher.png` | 图标（256 px 多尺寸 ICO） |
| `screenshot.png` | 界面截图 |

## 配置

界面本身的偏好存在 `%LOCALAPPDATA%\BasaltLauncher\settings.json`（`closeToTray` = 托盘菜单里的「关闭时收进托盘」；`startTrayHintShown` = 登录自启第一次那句提示的已读标记；`theme` / `material` = 外观卡里选的主题与背景材质。放这儿是因为 Basalt 常装在 `Program Files`，普通权限写不进去）。服务参数都在 Basalt 的 `bin\config.cmd` 里（`MAX_CONTEXT` / `PARALLEL` / `KV` / `RAM_RESERVE` / `EXTRA_FLAGS`）。改完在启动器里「停止服务」再「启动服务」即可。启动器运行日志在 `<basalt-root>\logs\launcher.log`。

## 排错

- 窗口没出来：先确认没收进托盘（点任务栏上的「显示隐藏的图标」箭头，找「Basalt 启动器」）；再运行 `launcher-debug.cmd` 看报错，或看 `logs\launcher.log`
- 开机后托盘里没有启动器图标：`reg query HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v BasaltLauncher` 看注册项在不在、路径对不对（勾上「启动器开机自启」才会写），再看 `logs\launcher.log` 里有没有 `launcher started hidden to tray`
- 想常驻在任务栏上：Win11 默认把新托盘图标收进「显示隐藏的图标」折叠区，把图标从折叠区拖到任务栏即可常驻（或 设置 → 个性化 → 任务栏 → 其他通知区域图标）
- 一直停在「正在加载模型」：先看 Basalt 的 `status.cmd`、`logs\serve.log`，再看引擎日志 `C:\Users\<用户名>\.cache\basalt\<hash>\engine.log`
- 启动失败代码：`1` = 引擎 / 模型包 / Python 缺失，`2` = 15 分钟仍未就绪，`3` = 引擎立即退出
- 更换模型：改 `bin\config.cmd` 的 `MODEL` / `MODEL_NAME` 后，在启动器里停止再启动
- 移动项目目录后：重新运行 `install-shortcuts.ps1`，并把**两条**「开机自启动」都关一下再开（`BasaltLocalAI` / `BasaltLauncher` 注册的都是绝对路径）

## 已知边界

- 这是 **WPF 复刻 WinUI 3 视觉**，不是 Windows App SDK 应用：窗口按钮是自绘的，也拿不到系统级材质——本机（28020.3562）实测 `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE=38)` 对 WPF 窗口毫无效果（普通窗口渲成不透光黑、分层窗口渲成不透光白），`DWMWA_MICA_EFFECT(1029)` 返回 `E_INVALIDARG`，`SetWindowCompositionAttribute` 的 accent blur / acrylic 返回 True 而画面不动。外观卡里的「壁纸取色」是自己画的 Mica 近似，不是系统材质；真要 Mica / Acrylic / Reveal 得换 Windows App SDK（WinUI 3 + Composition）。
- 依赖系统字体 Segoe UI Variable / Segoe Fluent Icons（Win11 自带），缺失时自动退回 Segoe UI / Segoe MDL2 Assets
- 强调色读取失败时回退 `#0078D4`
- 只面向 Windows，且按 Basalt 的目录布局（`start.cmd` / `stop.cmd` / `bin\config.cmd` / `logs\serve.pid`）工作
- 检测「服务进程存活」时会校验 PID 对应进程名为 `basalt.exe`（防止 PID 复用误判）

## 提交:两个远端一起推

这个仓库在 GitHub(`origin`,HTTPS + Git Credential Manager;有 SSH key 的机器可改回 `ssh.github.com:443`)和 Gitee(`gitee`)各有一份镜像,改动要同时推两边:

1. WinUI 3 的真源码在开发目录 `~\dev\basalt-launcher3`(不是 git 仓库),先跑仓库根目录的 `import-winui3.cmd` 把它复制进 `winui3/`(排除 `bin obj artifacts .vs`);
2. 再跑 `sync.cmd "这次改了什么"` = `add -A` → `commit` → 推 `origin` → 推 `gitee`。

WPF 回退版 `launcher.ps1` 就直接在本目录改,只需要第 2 步。

## 协议

[GPL-3.0](LICENSE)

## English

Basalt Launcher is a single-folder Windows PowerShell 5.1 + WPF app that puts a WinUI 3 / Fluent-style face on a [Basalt](https://github.com/yanmindi/basalt-arm-sm121) local inference server. It starts and stops the server through the project's own `start.cmd silent` / `stop.cmd`, polls `/health` plus `logs\serve.pid` once a second, shows PID / uptime / model / endpoint / context, toggles logon autostart (the service via `HKCU\...\Run\BasaltLocalAI`, and the tray-resident launcher itself via `BasaltLauncher`, which runs `launch.vbs -StartInTray` so the tray icon shows up at logon with no window and no taskbar blip - the window is shown transparent for one layout pass and hidden again before it paints), and opens the web UI, engine log or config file. Closing the window never stops the server — by default it hides the launcher into the system tray, where a left-click or double-click brings the window back and the right-click menu offers Show window / Start service / Stop service / Open web UI / a "hide to tray on close" toggle / Quit (only Quit really exits). A named mutex keeps it single-instance, so launching it again while hidden just asks the running copy to show itself. It also polls `/metrics` so the status card and the tray tooltip show decode speed, GPU utilisation, temperature and VRAM, tints its tray icon with the current state (idle = system accent, generating = green, loading = amber, warning = red, stopped = grey), and shows or hides the desktop monitor panel drawn by `tray\tray.py` — that process runs with `--no-tray` now, so there is only ever one Basalt tray icon. Once the launcher is collapsed to the tray, a **single click** on that icon brings the monitor panel forward (raising it above whatever was covering it) and a **double click** restores the main window. Tray notifications carry their own identity: the launcher registers its `AppUserModelID` (`DisplayName` + `IconUri`) under `HKCU` on startup, so Windows labels them "Basalt Launcher" with the launcher's icon instead of "Windows PowerShell". The accent colour follows the Windows system accent, and the UI degrades gracefully on Windows 10. An Appearance card offers dark / light / follow-system (the last one polls `AppsUseLightTheme` on the existing 3.6 s UI tick) plus three background materials - solid, translucent (you can genuinely see the desktop through the cards; WPF gives no blur), and a wallpaper-tinted look that samples the current wallpaper, downsamples it twice, and lays system-accent + theme scrim over it to approximate Mica; real Mica/Acrylic is out of reach for WPF on this build (measured: `DWMWA_SYSTEMBACKDROP_TYPE` returns S_OK with no visual effect, `DWMWA_MICA_EFFECT` returns `E_INVALIDARG`, accent blur/acrylic via `SetWindowCompositionAttribute` does nothing), which is why it needs a Windows App SDK rewrite rather than a flag. Copy the folder into your Basalt root as `launcher\`, run `install-shortcuts.ps1`, then launch it from the desktop. GPL-3.0.

---

与 [basalt-tray-monitor](https://github.com/Yimuer/basalt-tray-monitor) 同一套代码风格；都只碰 Basalt 的 HTTP 接口和启动脚本，不改引擎一行代码。
