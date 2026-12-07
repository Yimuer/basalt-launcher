// Basalt 启动器（Tauri 版）前端：1.2s 轮询 refresh，把 Rust 预渲染好的快照搬进 DOM。
// 所有业务判断在 Rust（对齐 WPF Update-Ui），这里只做显示与事件转发。
"use strict";
const { invoke } = window.__TAURI__.core;
const { getCurrentWindow } = window.__TAURI__.window;
const { LogicalSize } = window.__TAURI__.dpi;
const $ = (id) => document.getElementById(id);
const win = getCurrentWindow();

// 壁纸遮罩层（HTML 里没有，动态插）
const tint = document.createElement("div");
tint.id = "wallpaperTint";
tint.hidden = true;
document.body.appendChild(tint);

// ---- 颜色工具（强调色派生色，同 WPF Mix-Color）----
function hexRgb(h) {
  h = h.replace("#", "");
  return [parseInt(h.slice(0, 2), 16), parseInt(h.slice(2, 4), 16), parseInt(h.slice(4, 6), 16)];
}
function mix(a, b, t) {
  return a.map((v, i) => Math.round(v + (b[i] - v) * t));
}
function applyAccent(hex) {
  const [r, g, b] = hexRgb(hex);
  const W = [255, 255, 255], B = [0, 0, 0];
  const root = document.documentElement.style;
  root.setProperty("--accent", hex);
  root.setProperty("--accent-h", "rgb(" + mix([r, g, b], W, 0.14).join(",") + ")");
  root.setProperty("--accent-p", "rgb(" + mix([r, g, b], B, 0.18).join(",") + ")");
  const lum = (0.299 * r + 0.587 * g + 0.114 * b) / 255;
  root.setProperty("--on-accent", lum > 0.6 ? "#000000" : "#FFFFFF");
  const dark = document.documentElement.dataset.theme !== "light";
  const at = dark ? mix([r, g, b], W, 0.45) : mix([r, g, b], B, 0.25);
  root.setProperty("--accent-text", "rgb(" + at.join(",") + ")");
}

// ---- 快照应用 ----
let lastAppliedH = 0;
let suppressModelChange = true;

function setBadge(badge, textEl, on, missing, noFlag, cmdTip, offTip) {
  textEl.textContent = on ? (missing ? "已开启 · 目标缺失" : noFlag ? "已开启 · 会弹窗" : "已开启") : "已关闭";
  badge.className = "badge" + (on ? (missing ? " missing" : noFlag ? " flag" : " on") : "");
  if (noFlag && on) badge.classList.add("noflag");
  if (cmdTip) badge.title = cmdTip; else badge.title = offTip;
}

function applyUi(u) {
  if (!u || u.state === undefined) return;
  document.documentElement.dataset.theme = u.resolvedTheme || "dark";
  document.documentElement.dataset.material = u.material || "mica";
  applyAccent(u.accent || "#0078D4");

  $("txtSubtitle").textContent = "Basalt 引擎 · 模型 " + (u.modelName || "—") + " · OpenAI 兼容接口";

  const icon = $("statusIcon");
  icon.textContent = u.statusIcon;
  icon.classList.toggle("spin", !!u.spin);
  icon.style.color = u.iconColor === "accent" ? "var(--accent)" : u.iconColor;
  $("txtState").textContent = u.stateLabel;
  $("txtUptime").textContent = u.uptime || "";
  $("txtMeta").textContent = u.meta || "—";
  const met = $("txtMetrics");
  met.textContent = u.metrics || "";
  met.hidden = !u.metrics;
  const hint = $("txtHint");
  hint.textContent = u.hint || "";
  hint.style.color = u.hintColor || "var(--text3)";

  suppressModelChange = true;
  $("cmbModel").value = u.selectedModel || "qwen4";
  suppressModelChange = false;

  $("btnStart").disabled = !u.canStart;
  $("btnStop").disabled = !u.canStop;

  const auto = u.autostart || { on: false };
  $("toggleAuto").checked = !!auto.on;
  setBadge($("autoBadge"), $("txtAutoState"), auto.on, auto.missing, false,
    auto.command, "登录 Windows 后静默加载服务");
  const la = u.launcherAutostart || { on: false };
  $("toggleLauncher").checked = !!la.on;
  setBadge($("launcherBadge"), $("txtLauncherState"), la.on, la.missing, la.noFlag,
    la.noFlag ? (la.command + "\n这条没有 -StartInTray：登录会弹窗口，关掉再打开一次就好") : la.command,
    "登录 Windows 后把启动器收进托盘（模型由上面那条自启加载）");

  const theme = u.theme || "system";
  $("segThemeDark").classList.toggle("on", theme === "dark");
  $("segThemeLight").classList.toggle("on", theme === "light");
  $("segThemeSystem").classList.toggle("on", theme === "system");
  const mat = u.material || "mica";
  $("segMatOpaque").classList.toggle("on", mat === "opaque");
  $("segMatMica").classList.toggle("on", mat === "mica");
  $("segMatAcrylic").classList.toggle("on", mat === "acrylic");
  $("segMatWallpaper").classList.toggle("on", mat === "wallpaper");
  $("matHint").textContent =
    mat === "wallpaper" ? (u.wallpaper ? "壁纸调色 + 强调色（仿 Mica 观感）" : "没读到桌面壁纸，先按实色显示")
    : mat === "mica" ? "系统 Mica（Win11 真材质）"
    : mat === "acrylic" ? "系统亚克力，能看穿到桌面"
    : "实色卡片，最省电";
  const wp = $("wallpaperBg");
  if (mat === "wallpaper" && u.wallpaper) { wp.src = u.wallpaper; wp.hidden = false; tint.hidden = false; }
  else { wp.hidden = true; tint.hidden = true; }

  $("txtCloseHint").textContent = u.closeToTray
    ? "点 ✕ 收进系统托盘，服务继续运行；托盘右键「退出」才关程序"
    : "关闭窗口不会停止服务";
  $("btnClose").title = u.closeToTray ? "收进托盘（服务继续运行）" : "退出启动器（服务不受影响）";
  const ver = u.engineVersion ? "Basalt " + u.engineVersion : "Basalt";
  $("txtFooter").textContent = ver + "  ·  Launcher Tauri 2.0";

  autoResize();
}

async function autoResize() {
  // 内容高度自适应（同 WPF SizeToContent=Height）：页脚永远在窗内。
  // 量 #content 的实际盒高（flex:none + 子项禁 shrink，rect 即真实内容高），
  // +40 标题栏 +2 #root 边框
  const ch = document.getElementById("content").getBoundingClientRect().height;
  const h = Math.ceil(ch + 40 + 2 + 1);
  if (Math.abs(h - lastAppliedH) > 2) {
    lastAppliedH = h;
    try { await win.setSize(new LogicalSize(496, h)); } catch (e) { /* 隐藏时失败无所谓 */ }
  }
}

// ---- 事件 ----
$("btnStart").addEventListener("click", () => invoke("start_service_cmd"));
$("btnStop").addEventListener("click", () => invoke("stop_service_cmd"));
$("btnOpen").addEventListener("click", () => invoke("open_web_cmd"));
$("btnLog").addEventListener("click", () => invoke("open_log_cmd"));
$("btnCfg").addEventListener("click", () => invoke("open_config_cmd"));
$("btnPanel").addEventListener("click", () => invoke("toggle_panel_cmd"));
$("btnMin").addEventListener("click", () => invoke("win_minimize"));
$("btnClose").addEventListener("click", () => invoke("win_close"));
$("cmbModel").addEventListener("change", (e) => {
  if (suppressModelChange) return;
  invoke("set_model", { selection: e.target.value });
});
$("toggleAuto").addEventListener("change", (e) => invoke("set_autostart", { enable: e.target.checked }));
$("toggleLauncher").addEventListener("change", (e) => invoke("set_launcher_autostart", { enable: e.target.checked }));
$("segThemeDark").addEventListener("click", () => invoke("set_pref", { key: "theme", value: "dark" }));
$("segThemeLight").addEventListener("click", () => invoke("set_pref", { key: "theme", value: "light" }));
$("segThemeSystem").addEventListener("click", () => invoke("set_pref", { key: "theme", value: "system" }));
$("segMatOpaque").addEventListener("click", () => invoke("set_pref", { key: "material", value: "opaque" }));
$("segMatMica").addEventListener("click", () => invoke("set_pref", { key: "material", value: "mica" }));
$("segMatAcrylic").addEventListener("click", () => invoke("set_pref", { key: "material", value: "acrylic" }));
$("segMatWallpaper").addEventListener("click", () => invoke("set_pref", { key: "material", value: "wallpaper" }));
window.addEventListener("keydown", (e) => {
  if (e.key === "Escape") invoke("win_close");
});

(async function loop() {
  for (;;) {
    try { applyUi(await invoke("refresh")); } catch (e) { /* 启动瞬间未就绪 */ }
    await new Promise((r) => setTimeout(r, 1200));
  }
})();
// 首帧快一点
invoke("refresh").then(applyUi).catch(() => {});
