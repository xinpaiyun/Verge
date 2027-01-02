const CAP_LABELS = {
  text: "文本",
  image: "图像",
  video: "视频",
  audio: "音频",
  embedding: "向量检索",
  rerank: "重排",
  spatial: "3D / 空间",
  ocr: "OCR / 文档",
};

const state = {
  apiBase: "",
  status: null,
  models: [],
  engines: [],
  installRoot: "",
  installDir: "",
  totalDiskBytes: 0,
  filter: "all",
  tab: "models",
  busy: {},
  online: true,
  logsText: "",
  toastTimer: null,
};

const $ = (id) => document.getElementById(id);

function escapeHtml(value) {
  return String(value ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function formatDuration(secs) {
  const s = Math.max(0, Math.floor(Number(secs) || 0));
  if (s < 60) return `${s} 秒`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} 分 ${s % 60} 秒`;
  const h = Math.floor(m / 60);
  return `${h} 小时 ${m % 60} 分`;
}

function toast(message, kind = "") {
  const el = $("toast");
  el.textContent = message;
  el.className = `toast ${kind}`.trim();
  el.classList.remove("hidden");
  clearTimeout(state.toastTimer);
  state.toastTimer = setTimeout(() => el.classList.add("hidden"), 4200);
}

async function resolveApiBase() {
  const params = new URLSearchParams(location.search);
  const fromQuery = params.get("api");
  if (fromQuery) return fromQuery.replace(/\/+$/, "");
  try {
    const tauri = window.__TAURI__;
    if (tauri && tauri.core && typeof tauri.core.invoke === "function") {
      const base = await tauri.core.invoke("api_base");
      if (base) return base.replace(/\/+$/, "");
    }
  } catch (_) {
    // 非 Tauri 环境，走默认地址
  }
  return "http://127.0.0.1:11435";
}

async function api(path, options = {}) {
  const resp = await fetch(`${state.apiBase}${path}`, {
    headers: { "Content-Type": "application/json" },
    ...options,
  });
  const text = await resp.text();
  let data = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch (_) {
    data = null;
  }
  if (!resp.ok) {
    const msg = (data && (data.error || data.message)) || text || `请求失败（${resp.status}）`;
    throw new Error(typeof msg === "string" ? msg : JSON.stringify(msg));
  }
  return data;
}

function setOnline(online, detail = "") {
  state.online = online;
  const dot = document.querySelector(".api-dot");
  if (dot) dot.classList.toggle("offline", !online);
  const banner = $("banner");
  if (!online) {
    banner.textContent = detail || "无法连接 Verge 服务，请确认守护进程已启动。";
    banner.classList.remove("hidden");
  } else {
    banner.classList.add("hidden");
  }
}

async function refreshAll() {
  try {
    const [status, models, engines] = await Promise.all([
      api("/api/status"),
      api("/api/models"),
      api("/api/engines"),
    ]);
    state.status = status;
    state.models = models.models || [];
    state.engines = engines.engines || [];
    state.installRoot = engines.install_root || "";
    state.installDir = engines.install_dir || "";
    state.totalDiskBytes = engines.total_disk_bytes || 0;
    setOnline(true);
    render();
  } catch (err) {
    setOnline(false, `无法连接 Verge 服务（${state.apiBase}）：${err.message}`);
  }
}

async function refreshLogs() {
  if (state.tab !== "logs") return;
  try {
    const data = await api("/api/logs");
    const lines = data.lines || [];
    const modelId = data.model_id;
    const label = $("logs-model");
    if (modelId) {
      const model = state.models.find((m) => m.id === modelId);
      label.textContent = `当前引擎日志 · ${model ? model.name : modelId}`;
    } else {
      label.textContent = "当前引擎日志";
    }
    const text = lines.length ? lines.join("\n") : "暂无日志";
    if (text !== state.logsText) {
      state.logsText = text;
      const view = $("logs-view");
      const atBottom = view.scrollHeight - view.scrollTop - view.clientHeight < 40;
      view.textContent = text;
      if (atBottom) view.scrollTop = view.scrollHeight;
    }
  } catch (err) {
    // 日志失败不覆盖主错误提示
  }
}

function render() {
  const status = state.status || {};
  $("api-base").textContent = state.apiBase;

  renderHero(status);
  renderModels();
  renderEngines();
}

function renderHero(status) {
  const badge = $("status-badge");
  const body = $("running-body");
  const running = status.running;
  const loading = status.loading;
  const queue = status.queue || [];

  if (loading) {
    const model = state.models.find((m) => m.id === loading);
    badge.textContent = "加载中";
    badge.className = "badge loading";
    body.innerHTML = `
      <div class="loading-box">
        <span class="spinner"></span>
        <div>
          <div>正在加载 <strong>${escapeHtml(model ? model.name : loading)}</strong></div>
          <div class="small">正在释放旧引擎并启动新引擎，首次加载需要等待模型载入显存</div>
        </div>
      </div>`;
  } else if (running) {
    badge.textContent = "运行中";
    badge.className = "badge running";
    body.innerHTML = `
      <div class="running-title">
        <span class="running-name">${escapeHtml(running.model_name)}</span>
        <span class="running-id">${escapeHtml(running.model_id)}</span>
      </div>
      <div class="meta-row">
        <span class="meta-pill">引擎 <b>${escapeHtml(running.engine_name)}</b></span>
        <span class="meta-pill">端口 <b>${running.port}</b></span>
        <span class="meta-pill">显存 <b>${running.vram_mb ? running.vram_mb + " MB" : "未知"}</b></span>
        <span class="meta-pill">已运行 <b>${formatDuration(running.uptime_secs)}</b></span>
        <span class="meta-pill">空闲 <b>${formatDuration(running.idle_secs)} / ${formatDuration(running.idle_timeout_secs)}</b></span>
        <span class="meta-pill">PID <b>${running.pid}</b></span>
      </div>
      <div class="running-actions">
        <button class="btn danger small" data-action="unload" data-model="${escapeHtml(running.model_id)}">释放 GPU</button>
        <button class="btn ghost small" data-action="show-logs">查看日志</button>
      </div>`;
  } else {
    badge.textContent = "空闲";
    badge.className = "badge";
    body.innerHTML = `
      <div class="running-empty">
        <strong>GPU 空闲</strong>
        收到推理请求时会自动切换并加载对应模型的引擎，空闲超时后自动释放。
      </div>`;
  }

  renderQueue(queue);

  $("stat-vram").textContent = status.vram_budget_mb
    ? `${status.vram_budget_mb} MB`
    : "不限制";
  $("stat-idle").textContent = formatDuration(status.idle_timeout_secs || 0);
  $("stat-count").textContent = `${status.model_count ?? state.models.length} / ${status.engine_count ?? state.engines.length}`;
  $("stat-config").textContent = `配置目录 ${status.config_dir || "—"}`;
}

/// 等待 GPU 的请求队列：按 FIFO 排队，先到先得。
function renderQueue(queue) {
  const el = $("queue-body");
  if (!queue.length) {
    el.classList.add("hidden");
    el.innerHTML = "";
    return;
  }
  el.classList.remove("hidden");
  el.innerHTML = `
    <div class="queue-head">
      <span class="spinner"></span>
      <span>${queue.length} 个请求在等待 GPU，按到达顺序依次切换</span>
    </div>
    <div class="queue-list">
      ${queue
        .map(
          (w) => `
        <div class="queue-item">
          <span class="queue-pos">#${w.position}</span>
          <span class="queue-name" title="${escapeHtml(w.model_id)}">${escapeHtml(w.model_name)}</span>
          <span class="queue-wait">等待 ${formatDuration(w.waiting_secs)}</span>
          <button class="btn ghost small" data-action="cancel-wait" data-waiter="${w.id}">取消</button>
        </div>`
        )
        .join("")}
    </div>`;
}

function renderChips() {
  const counts = {};
  for (const m of state.models) {
    counts[m.capability] = (counts[m.capability] || 0) + 1;
  }
  const caps = Object.keys(CAP_LABELS).filter((c) => counts[c]);
  const chips = [
    `<button class="chip ${state.filter === "all" ? "active" : ""}" data-filter="all">全部<span class="n">${state.models.length}</span></button>`,
    ...caps.map(
      (c) =>
        `<button class="chip ${state.filter === c ? "active" : ""}" data-filter="${c}">${CAP_LABELS[c]}<span class="n">${counts[c]}</span></button>`,
    ),
  ];
  $("cap-chips").innerHTML = chips.join("");
}

function modelCard(m) {
  const busy = state.busy[m.id];
  const isRunning = m.running;
  const isLoading = m.loading;
  const canLoad = m.enabled && m.engine_available && m.file_ready && !isRunning && !isLoading && !busy;
  let hint = "";
  if (!m.enabled) hint = "已在配置中禁用";
  else if (!m.engine_available) hint = "引擎未安装，请检查 command";
  else if (!m.file_ready) hint = "模型文件不存在";
  else if (isLoading) hint = "正在加载…";
  else if (isRunning) hint = "正在占用 GPU";
  else if (m.shared) hint = "与其他模型共用引擎进程";

  const dotClass = isLoading ? "loading" : isRunning ? "running" : !m.enabled || !m.engine_available || !m.file_ready ? "error" : "";
  const cls = ["item", isRunning ? "running" : "", isLoading ? "loading" : "", m.enabled ? "" : "disabled"].join(" ").trim();

  const tags = [
    `<span class="tag">${escapeHtml(m.engine_name)}</span>`,
    m.vram_mb ? `<span class="tag">${m.vram_mb} MB</span>` : "",
    m.engine_available
      ? `<span class="tag ok">引擎可用</span>`
      : `<span class="tag">引擎未安装</span>`,
    m.file_ready
      ? `<span class="tag ok">文件就绪</span>`
      : `<span class="tag warn">缺少模型文件</span>`,
    m.enabled ? "" : `<span class="tag">已禁用</span>`,
  ].join("");

  const actions = isRunning
    ? `<button class="btn danger small" data-action="unload" data-model="${escapeHtml(m.id)}" ${busy ? "disabled" : ""}>卸载</button>`
    : `<button class="btn primary small" data-action="load" data-model="${escapeHtml(m.id)}" ${canLoad ? "" : "disabled"}>${isLoading ? "加载中…" : "加载"}</button>`;

  return `
    <div class="${cls}">
      <div class="item-head">
        <div class="item-title">
          <span class="dot ${dotClass}"></span>
          <div class="item-titles">
            <div class="item-name" title="${escapeHtml(m.name)}">${escapeHtml(m.name)}</div>
            <div class="item-id">${escapeHtml(m.id)}</div>
          </div>
        </div>
        <span class="cap-tag cap-${escapeHtml(m.capability)}">${escapeHtml(CAP_LABELS[m.capability] || m.capability)}</span>
      </div>
      <div class="item-desc">${escapeHtml(m.description || "")}</div>
      <div class="item-meta">${tags}</div>
      <div class="item-foot">
        <span class="hint" title="${escapeHtml(hint)}">${escapeHtml(hint)}</span>
        <div class="actions">${actions}</div>
      </div>
    </div>`;
}

function renderModels() {
  renderChips();
  $("count-models").textContent = state.models.length;
  const list = state.models.filter((m) => state.filter === "all" || m.capability === state.filter);
  $("models-grid").innerHTML = list.length
    ? list.map(modelCard).join("")
    : `<div class="empty">没有符合条件的模型</div>`;
}

const INSTALL_PHASES = {
  idle: "待安装",
  downloading: "下载中",
  verifying: "校验中",
  extracting: "解压中",
  done: "已安装",
  failed: "安装失败",
};

const ACTIVE_PHASES = ["downloading", "verifying", "extracting"];

function formatBytes(n) {
  const v = Number(n) || 0;
  if (v <= 0) return "—";
  if (v < 1024) return `${v} B`;
  if (v < 1024 * 1024) return `${(v / 1024).toFixed(1)} KiB`;
  if (v < 1024 * 1024 * 1024) return `${(v / 1024 / 1024).toFixed(1)} MiB`;
  return `${(v / 1024 / 1024 / 1024).toFixed(2)} GiB`;
}

function engineCard(e) {
  const caps = (e.capabilities || [])
    .map((c) => `<span class="cap-tag cap-${escapeHtml(c)}">${escapeHtml(CAP_LABELS[c] || c)}</span>`)
    .join("");
  const cls = ["item", e.running ? "running" : "", e.available ? "" : "disabled"].join(" ").trim();
  const dotClass = e.running ? "running" : e.available ? "" : "error";
  const actions = [];
  if (e.running) {
    actions.push(`<button class="btn danger small" data-action="stop-engine" data-engine="${escapeHtml(e.id)}">停止引擎</button>`);
  }
  const inst = e.install;
  let installMeta = "";
  if (inst) {
    if (!inst.supported) {
      installMeta = `<span class="tag">当前平台不支持一键安装</span>`;
    } else if (ACTIVE_PHASES.includes(inst.phase)) {
      const pct = inst.total ? Math.min(100, Math.round((inst.downloaded / inst.total) * 100)) : 0;
      installMeta = `
        <div class="install-progress">
          <div class="progress"><i style="width:${pct}%"></i></div>
          <span class="hint">${escapeHtml(INSTALL_PHASES[inst.phase] || inst.phase)} ${pct}% · ${formatBytes(inst.downloaded)} / ${formatBytes(inst.total)}</span>
        </div>`;
    } else if (inst.phase === "failed") {
      installMeta = `<span class="tag err">安装失败</span>`;
    } else if (inst.installed) {
      installMeta = `<span class="tag ok">已安装 ${escapeHtml(inst.installed_version || "")}</span>`;
    } else {
      installMeta = `<span class="tag">未安装</span>`;
    }
    if (inst.supported && !ACTIVE_PHASES.includes(inst.phase)) {
      const label = inst.installed ? "重新安装" : "安装";
      const title = inst.notes ? ` title="${escapeHtml(inst.notes)}"` : "";
      actions.push(`<button class="btn small" data-action="install-engine" data-engine="${escapeHtml(e.id)}"${title}>${label}</button>`);
    }
  }
  const hint = inst && inst.phase === "failed" && inst.error
    ? inst.error
    : (e.resolved_command || e.command);
  return `
    <div class="${cls}">
      <div class="item-head">
        <div class="item-title">
          <span class="dot ${dotClass}"></span>
          <div class="item-titles">
            <div class="item-name" title="${escapeHtml(e.name)}">${escapeHtml(e.name)}</div>
            <div class="item-id">${escapeHtml(e.id)}</div>
          </div>
        </div>
        <div class="cap-list">${caps}</div>
      </div>
      <div class="item-desc">${escapeHtml(e.description || "")}</div>
      <div class="item-meta">
        <span class="tag">命令 ${escapeHtml(e.command)}</span>
        ${e.available ? `<span class="tag ok">已安装</span>` : `<span class="tag">未找到可执行文件</span>`}
        ${installMeta}
        ${e.shared ? `<span class="tag">共享进程</span>` : `<span class="tag">每模型一进程</span>`}
        <span class="tag">协议 ${escapeHtml(e.protocol)}</span>
        ${e.running ? `<span class="tag ok">运行中</span>` : ""}
      </div>
      <div class="item-foot">
        <span class="hint" title="${escapeHtml(hint)}">${escapeHtml(hint)}</span>
        <div class="actions">${actions.join("")}</div>
      </div>
    </div>`;
}

function renderEngines() {
  $("count-engines").textContent = state.engines.length;
  renderInstallDir();
  $("engines-grid").innerHTML = state.engines.length
    ? state.engines.map(engineCard).join("")
    : `<div class="empty">暂无引擎配置</div>`;
}

/// 弹出系统原生的文件夹选择器，返回选中的路径；取消返回 null。
async function pickDirectory() {
  const tauri = window.__TAURI__;
  if (!tauri || !tauri.core || typeof tauri.core.invoke !== "function") {
    throw new Error("只有桌面端支持选择目录");
  }
  const options = { directory: true, multiple: false, title: "选择引擎安装目录" };
  // 尽量把对话框开在当前安装目录上
  if (state.installRoot) options.defaultPath = state.installRoot;
  const picked = await tauri.core.invoke("plugin:dialog|open", { options });
  if (Array.isArray(picked)) return picked[0] || null;
  return picked || null;
}

/// 把安装目录写回配置（空字符串表示恢复默认）。
async function saveInstallDir(value) {
  const data = await api("/api/settings", {
    method: "POST",
    body: JSON.stringify({ install_dir: value }),
  });
  toast(value ? `安装目录已改为 ${data.install_root}` : `安装目录已恢复默认（${data.install_root}）`, "success");
  await refreshAll();
}

/// 安装目录：显示当前路径与占用空间，并用系统文件夹选择器换一个目录。
function renderInstallDir() {
  const path = $("install-dir-path");
  if (path) {
    path.textContent = state.installRoot || "—";
    path.title = state.installRoot || "";
  }
  const usage = $("install-dir-usage");
  if (!usage) return;
  const installed = state.engines.filter((e) => e.install && e.install.installed);
  const pending = state.engines
    .filter((e) => e.install && e.install.supported && !e.install.installed)
    .map((e) => `${e.name} ${formatBytes(e.install.size || 0)}`);
  const parts = [`当前目录 ${state.installRoot || "—"}`];
  parts.push(`已占用 ${state.totalDiskBytes ? formatBytes(state.totalDiskBytes) : "0 B"}`);
  if (installed.length) {
    parts.push(
      `已安装 ${installed.length} 个：` +
        installed.map((e) => `${e.name} ${formatBytes(e.install.disk_bytes || 0)}`).join("、")
    );
  }
  if (pending.length) {
    parts.push(`待安装（下载体积）：${pending.join("、")}`);
  }
  usage.textContent = parts.join(" · ");
}

async function runAction(btn) {
  const action = btn.dataset.action;
  if (action === "show-logs") {
    switchTab("logs");
    return;
  }
  if (action === "load" || action === "unload") {
    const id = btn.dataset.model;
    state.busy[id] = action;
    render();
    try {
      const data = await api(`/api/models/${encodeURIComponent(id)}/${action}`, { method: "POST" });
      if (action === "load") toast("模型加载完成", "success");
      else toast(data && data.stopped ? "已释放 GPU" : "该模型当前未运行", "success");
    } catch (err) {
      toast(`${action === "load" ? "加载" : "卸载"}失败：${err.message}`, "error");
    } finally {
      delete state.busy[id];
      await refreshAll();
    }
    return;
  }
  if (action === "stop-engine") {
    const id = btn.dataset.engine;
    btn.disabled = true;
    try {
      const data = await api(`/api/engines/${encodeURIComponent(id)}/stop`, { method: "POST" });
      toast(data && data.stopped ? "引擎已停止" : "该引擎当前未运行", "success");
    } catch (err) {
      toast(`停止失败：${err.message}`, "error");
    } finally {
      await refreshAll();
    }
    return;
  }
  if (action === "install-engine") {
    const id = btn.dataset.engine;
    btn.disabled = true;
    try {
      await api(`/api/engines/${encodeURIComponent(id)}/install`, {
        method: "POST",
        body: JSON.stringify({ force: false }),
      });
      toast("已开始下载安装包，进度见下方", "success");
    } catch (err) {
      toast(`安装失败：${err.message}`, "error");
    } finally {
      await refreshAll();
    }
    return;
  }
  if (action === "cancel-wait") {
    const id = btn.dataset.waiter;
    btn.disabled = true;
    try {
      await api(`/api/queue/${encodeURIComponent(id)}/cancel`, { method: "POST" });
      toast("已取消等待中的请求", "success");
    } catch (err) {
      toast(`取消失败：${err.message}`, "error");
    } finally {
      await refreshAll();
    }
  }
}

/// 订阅调度事件流：运行中模型、加载状态、等待队列变化都会实时推送。
function subscribeEvents() {
  if (typeof EventSource === "undefined") return;
  let source;
  try {
    source = new EventSource(`${state.apiBase}/api/events`);
  } catch (_) {
    return;
  }
  source.onmessage = () => scheduleRefresh();
  // 服务端推送的是具名事件（status / running / queue / install），onmessage 不会触发，需要单独监听。
  ["status", "running", "queue", "install"].forEach((name) => {
    source.addEventListener(name, () => scheduleRefresh());
  });
  source.onerror = () => {
    // EventSource 自带重连，这里只在连接彻底断开时降级为轮询。
    if (source.readyState === EventSource.CLOSED) {
      source.close();
      setOfflineNotice();
    }
  };
}

let refreshTimer = null;

/// 事件流驱动刷新：短时间内合并多次事件，避免频繁打接口。
function scheduleRefresh() {
  if (refreshTimer) return;
  refreshTimer = setTimeout(async () => {
    refreshTimer = null;
    await refreshAll();
  }, 300);
}

function setOfflineNotice() {
  setOnline(false, `无法连接 Verge 服务（${state.apiBase}），已切换为轮询模式`);
}

function currentTheme() {
  return document.documentElement.dataset.theme === "dark" ? "dark" : "light";
}

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  try {
    localStorage.setItem("verge-theme", theme);
  } catch (_) {
    // 存不下就只在本次会话里生效
  }
}

function switchTab(tab) {
  state.tab = tab;
  document.querySelectorAll(".tab").forEach((el) => el.classList.toggle("active", el.dataset.tab === tab));
  // 只切换页签面板，别把状态条之类的 .panel 也一起藏了。
  document.querySelectorAll(".tab-panel").forEach((el) => el.classList.toggle("hidden", el.id !== `panel-${tab}`));
  if (tab === "logs") refreshLogs();
}

function bindEvents() {
  $("tabs").addEventListener("click", (ev) => {
    const tab = ev.target.closest(".tab");
    if (tab) switchTab(tab.dataset.tab);
  });
  $("cap-chips").addEventListener("click", (ev) => {
    const chip = ev.target.closest(".chip");
    if (!chip) return;
    state.filter = chip.dataset.filter;
    renderModels();
  });
  document.addEventListener("click", (ev) => {
    const btn = ev.target.closest("button[data-action]");
    if (btn) runAction(btn);
  });
  $("btn-theme").addEventListener("click", () => {
    const next = currentTheme() === "dark" ? "light" : "dark";
    applyTheme(next);
    $("btn-theme").title = next === "dark" ? "切换到浅色主题" : "切换到深色主题";
  });
  $("btn-reload").addEventListener("click", async () => {
    try {
      await api("/api/reload", { method: "POST" });
      toast("配置已重载", "success");
      await refreshAll();
    } catch (err) {
      toast(`重载失败：${err.message}`, "error");
    }
  });
  $("btn-install-dir-pick").addEventListener("click", async () => {
    try {
      const picked = await pickDirectory();
      if (!picked) return;
      await saveInstallDir(picked);
    } catch (err) {
      toast(`选择目录失败：${err.message}`, "error");
    }
  });
  $("btn-install-dir-reset").addEventListener("click", async () => {
    try {
      await saveInstallDir("");
    } catch (err) {
      toast(`恢复默认失败：${err.message}`, "error");
    }
  });
  $("btn-logs-refresh").addEventListener("click", refreshLogs);
  $("api-chip").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(state.apiBase);
      toast("已复制统一 API 地址", "success");
    } catch (_) {
      toast(state.apiBase);
    }
  });
}

async function boot() {
  state.apiBase = await resolveApiBase();
  $("api-base").textContent = state.apiBase;
  $("btn-theme").title = currentTheme() === "dark" ? "切换到浅色主题" : "切换到深色主题";
  bindEvents();
  await refreshAll();
  // 归一化一次页签状态，保证默认页签的面板是显示的。
  switchTab(state.tab);
  subscribeEvents();
  // 轮询作为兜底：事件流断线时仍能刷新状态。
  setInterval(refreshAll, 4000);
  setInterval(refreshLogs, 2000);
  // 安装进行中时加快刷新，让进度条动起来。
  setInterval(() => {
    const busy = state.engines.some(
      (e) => e.install && ACTIVE_PHASES.includes(e.install.phase)
    );
    if (busy) refreshAll();
  }, 1000);
}

boot();
