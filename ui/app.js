(() => {
  // --- RPC Bridge over Wry IPC ---
  let nextReqId = 1;
  const pendingCalls = new Map();

  window.__fromRust = (msg) => {
    if (msg.type === "response") {
      const pending = pendingCalls.get(msg.id);
      if (pending) {
        pendingCalls.delete(msg.id);
        if (msg.ok) pending.resolve(msg.data);
        else pending.reject(new Error(msg.error || "Unknown error"));
      }
    } else if (msg.type === "event") {
      handleBackendEvent(msg.event, msg.data);
    }
  };

  function rpc(cmd, args = {}) {
    return new Promise((resolve, reject) => {
      const id = nextReqId++;
      pendingCalls.set(id, { resolve, reject });
      window.ipc.postMessage(JSON.stringify({ id, cmd, args }));
    });
  }

  // --- State ---
  const state = {
    activeView: "bookmarks", // "bookmarks" | "browser"
    bookmarks: [],
    selectedBookmarkId: null,
    session: {
      connected: false,
      profile: null,
      current_path: "/",
      connection_url: "",
      entries: [],
    },
    selectedEntryPath: null,
    navHistory: [],
    filterQuery: "",
    sortBy: "name",
    sortAsc: true,
    transfers: [],
    liveEdits: [],
    logs: [],
    logFile: "",
    logsOpen: false,
    unreadLogErrors: 0,
    drawerOpen: false,
    busy: false,
  };

  // --- DOM Helpers ---
  const $ = (id) => document.getElementById(id);

  function setBusy(busy, message) {
    state.busy = busy;
    const dot = $("status-dot");
    dot.classList.toggle("busy", busy);
    dot.classList.toggle("online", !busy && state.session.connected);
    if (message) {
      $("status-text").textContent = message;
    } else if (state.session.connected) {
      $("status-text").textContent = `Connected to ${state.session.connection_url}`;
    } else {
      $("status-text").textContent = "Ready — Double-click a bookmark or click Open Connection";
    }
  }

  function showToast(text, kind = "info") {
    const stack = $("toast-stack");
    const el = document.createElement("div");
    el.className = `toast ${kind}`;
    el.textContent = text;
    stack.appendChild(el);
    setTimeout(() => {
      el.remove();
    }, 4500);
  }

  function formatBytes(bytes) {
    if (!bytes || bytes <= 0) return "0 B";
    const units = ["B", "KB", "MB", "GB", "TB"];
    const idx = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
    const val = bytes / Math.pow(1024, idx);
    return `${val >= 10 || idx === 0 ? val.toFixed(0) : val.toFixed(1)} ${units[idx]}`;
  }

  function escapeHtml(s) {
    return String(s ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  // --- Backend Events ---
  function handleBackendEvent(event, data) {
    if (event === "transfers_updated") {
      state.transfers = data || [];
      renderTransfers();
    } else if (event === "live_edits_updated") {
      state.liveEdits = data || [];
      renderTransfers();
    } else if (event === "session_updated") {
      state.session = data;
      renderAll();
    } else if (event === "log_added") {
      if (data) {
        state.logs.push(data);
        if (state.logs.length > 500) state.logs.shift();
        if (data.level === "ERROR" && !state.logsOpen) {
          state.unreadLogErrors += 1;
        }
        renderLogs();
      }
    } else if (event === "files_dropped") {
      if (state.session.connected && Array.isArray(data) && data.length > 0) {
        uploadDroppedPaths(data);
      }
    }
  }

  async function uploadDroppedPaths(paths) {
    try {
      openDrawer();
      await rpc("upload_paths", { paths });
      const label = paths.length === 1 ? "1 item" : `${paths.length} items`;
      showToast(`Upload started (${label})`, "success");
    } catch (e) {
      showToast(e.message, "error");
    }
  }

  // --- Views & Toolbar Sync ---
  function switchView(view) {
    state.activeView = view;
    renderAll();
  }

  function syncToolbarButtons() {
    const isBrowser = state.activeView === "browser" && state.session.connected;
    const selectedEntry = getSelectedEntry();
    const hasSel = Boolean(selectedEntry);
    const isFileSel = hasSel && selectedEntry.kind !== "directory";

    $("btn-refresh").disabled = !state.session.connected;
    $("btn-upload").disabled = !state.session.connected;
    $("btn-mkdir").disabled = !state.session.connected;
    $("btn-action").disabled = !state.session.connected;
    $("btn-download").disabled = !isBrowser || !hasSel;
    $("btn-edit").disabled = !isBrowser || !isFileSel;
    $("btn-disconnect").classList.toggle("hidden", !state.session.connected);
  }

  function selectEntryRow(path) {
    state.selectedEntryPath = path;
    const tbody = $("file-tbody");
    tbody.querySelectorAll("tr.selected").forEach((el) => el.classList.remove("selected"));
    if (path) {
      for (const tr of tbody.querySelectorAll("tr[data-entry-path]")) {
        if (tr.dataset.entryPath === path) {
          tr.classList.add("selected");
          break;
        }
      }
    }
    syncToolbarButtons();
  }

  function selectBookmarkCard(id) {
    state.selectedBookmarkId = id;
    const container = $("bookmarks-container");
    container.querySelectorAll(".bookmark-card.selected").forEach((el) => el.classList.remove("selected"));
    if (id) {
      for (const card of container.querySelectorAll(".bookmark-card[data-bm-id]")) {
        if (card.dataset.bmId === id) {
          card.classList.add("selected");
          break;
        }
      }
    }
  }

  function renderAll() {
    const isBrowser = state.activeView === "browser" && state.session.connected;
    $("view-bookmarks").classList.toggle("hidden", isBrowser);
    $("view-browser").classList.toggle("hidden", !isBrowser);
    $("btn-bookmarks").classList.toggle("active", !isBrowser);

    $("quick-connect-bar").classList.toggle("hidden", isBrowser);
    $("browser-nav-bar").classList.toggle("hidden", !isBrowser);

    syncToolbarButtons();
    setBusy(state.busy);

    if (isBrowser) {
      renderBreadcrumbs();
      renderFileTable();
    } else {
      renderBookmarks();
      $("status-count").textContent = "";
    }
    renderTransfers();
  }

  function getSelectedEntry() {
    if (!state.selectedEntryPath) return null;
    return state.session.entries.find((e) => e.path === state.selectedEntryPath) || null;
  }

  // --- Render Bookmarks ---
  function renderBookmarks() {
    const container = $("bookmarks-container");
    const q = state.filterQuery.trim().toLowerCase();
    const filtered = state.bookmarks.filter((b) => {
      if (!q) return true;
      return (
        (b.nickname || "").toLowerCase().includes(q) ||
        (b.host || "").toLowerCase().includes(q) ||
        (b.username || "").toLowerCase().includes(q) ||
        (b.protocol || "").toLowerCase().includes(q)
      );
    });

    if (filtered.length === 0) {
      container.innerHTML = `
        <div class="empty-state">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
            <path d="M19 21l-7-5-7 5V5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2z"></path>
          </svg>
          <div>No bookmarks found. Click <strong>+ New Bookmark</strong> or import a <code>.duck</code> file.</div>
        </div>
      `;
      return;
    }

    container.innerHTML = filtered
      .map((b) => {
        const proto = (b.protocol || "sftp").toLowerCase();
        const protoBadge = proto === "azure" ? "BLOB" : proto.toUpperCase();
        const selected = b.id === state.selectedBookmarkId ? "selected" : "";
        const label = b.nickname && b.nickname.trim() ? b.nickname : `${b.host} (${protoBadge})`;
        const urlPreview = buildProfileUrl(b);
        return `
          <div class="bookmark-card ${selected}" data-bm-id="${escapeHtml(b.id)}">
            <div class="proto-badge ${escapeHtml(proto)}">${escapeHtml(protoBadge)}</div>
            <div class="bookmark-meta">
              <div class="bookmark-title">${escapeHtml(label)}</div>
              <div class="bookmark-url">${escapeHtml(urlPreview)}</div>
            </div>
            <div class="bookmark-row-btns">
              <button class="small-btn primary" data-bm-act="connect" data-id="${escapeHtml(b.id)}">Connect</button>
              <button class="small-btn" data-bm-act="edit" data-id="${escapeHtml(b.id)}">Edit</button>
              <button class="small-btn" data-bm-act="export" data-id="${escapeHtml(b.id)}" title="Export as .duck file">.duck</button>
              <button class="small-btn" data-bm-act="delete" data-id="${escapeHtml(b.id)}" title="Delete bookmark">✕</button>
            </div>
          </div>
        `;
      })
      .join("");
  }

  // --- Render Breadcrumbs & File Browser ---
  function renderBreadcrumbs() {
    const bar = $("breadcrumbs");
    const path = state.session.current_path || "/";
    const parts = path.split("/").filter(Boolean);

    $("btn-nav-back").disabled = state.navHistory.length === 0;
    $("btn-nav-up").disabled = path === "/";

    const hostLabel = state.session.profile
      ? state.session.profile.host || state.session.profile.bucket || "Root"
      : "Root";

    let html = `<span class="crumb ${parts.length === 0 ? "current" : ""}" data-nav-path="/">/${escapeHtml(hostLabel)}</span>`;
    let acc = "";
    parts.forEach((seg, idx) => {
      acc += "/" + seg;
      const isLast = idx === parts.length - 1;
      html += `<span class="crumb-sep">▸</span><span class="crumb ${isLast ? "current" : ""}" data-nav-path="${escapeHtml(acc)}">${escapeHtml(seg)}</span>`;
    });
    bar.innerHTML = html;
  }

  function renderFileTable() {
    const tbody = $("file-tbody");
    const q = state.filterQuery.trim().toLowerCase();
    let list = state.session.entries.filter((e) => !q || e.name.toLowerCase().includes(q));

    list.sort((a, b) => {
      const aDir = a.kind === "directory" ? 1 : 0;
      const bDir = b.kind === "directory" ? 1 : 0;
      if (aDir !== bDir) return bDir - aDir;

      let cmp = 0;
      if (state.sortBy === "size") {
        cmp = (a.size || 0) - (b.size || 0);
      } else if (state.sortBy === "modified") {
        cmp = String(a.modified || "").localeCompare(String(b.modified || ""));
      } else if (state.sortBy === "permissions") {
        cmp = String(a.permissions || "").localeCompare(String(b.permissions || ""));
      } else {
        cmp = a.name.toLowerCase().localeCompare(b.name.toLowerCase());
      }
      return state.sortAsc ? cmp : -cmp;
    });

    $("browser-empty").classList.toggle("hidden", list.length > 0);

    let totalBytes = 0;
    for (const item of list) {
      if (item.kind !== "directory") totalBytes += item.size || 0;
    }
    const itemWord = list.length === 1 ? "item" : "items";
    $("status-count").textContent = `${list.length} ${itemWord} • ${formatBytes(totalBytes)}`;

    tbody.innerHTML = list
      .map((entry) => {
        const isDir = entry.kind === "directory";
        const isSym = entry.kind === "symlink";
        const selected = entry.path === state.selectedEntryPath ? "selected" : "";
        const icon = isDir
          ? `<svg class="entry-icon folder" viewBox="0 0 24 24" fill="currentColor"><path d="M10 4H4a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-8l-2-2z"/></svg>`
          : isSym
          ? `<svg class="entry-icon symlink" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71"/><path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71"/></svg>`
          : `<svg class="entry-icon file" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>`;

        return `
          <tr class="${selected}" data-entry-path="${escapeHtml(entry.path)}">
            <td class="cell-name">${icon}<span>${escapeHtml(entry.name)}</span></td>
            <td class="cell-size">${isDir ? "—" : formatBytes(entry.size)}</td>
            <td class="cell-mod">${escapeHtml(entry.modified || "—")}</td>
            <td class="cell-perm">${escapeHtml(entry.permissions || "—")}</td>
          </tr>
        `;
      })
      .join("");
  }

  // --- Render Transfers & Live Edit Drawer ---
  function openDrawer() {
    state.drawerOpen = true;
    if (state.logsOpen) {
      state.logsOpen = false;
      renderLogs();
    }
    renderTransfers();
  }

  function renderTransfers() {
    const drawer = $("transfers-drawer");
    drawer.classList.toggle("hidden", !state.drawerOpen);
    $("btn-transfers").classList.toggle("active", state.drawerOpen);

    const activeCount =
      state.transfers.filter((t) => t.status === "in_progress" || t.status === "queued").length +
      state.liveEdits.length;
    const badge = $("transfer-badge");
    badge.textContent = String(activeCount);
    badge.classList.toggle("hidden", activeCount === 0);

    if (!state.drawerOpen) return;

    const body = $("transfers-body");
    let html = "";

    if (state.liveEdits.length > 0) {
      html += `<div class="live-section-label">Active Live Edits</div>`;
      for (const ed of state.liveEdits) {
        html += `
          <div class="transfer-card">
            <div class="transfer-top">
              <div class="transfer-title" title="${escapeHtml(ed.remote_path)}">✎ ${escapeHtml(ed.file_name)}</div>
              <button class="small-btn" data-stop-edit="${escapeHtml(ed.id)}">Stop</button>
            </div>
            <div class="transfer-sub">
              <span>${escapeHtml(ed.status)}</span>
              <span>${escapeHtml(ed.last_synced || ed.host_label)}</span>
            </div>
          </div>
        `;
      }
    }

    if (state.transfers.length > 0) {
      if (state.liveEdits.length > 0) {
        html += `<div class="live-section-label">Transfer Queue</div>`;
      }
      for (const t of state.transfers) {
        const pct =
          t.status === "completed"
            ? 100
            : t.total_bytes > 0
            ? Math.min(100, Math.round((t.bytes_transferred / t.total_bytes) * 100))
            : 35;
        const arrow = t.direction === "download" ? "↓" : "↑";
        const canCancel = t.status === "in_progress" || t.status === "queued";
        const statusLabel =
          t.status === "completed"
            ? "Completed"
            : t.status === "failed"
            ? t.error || "Failed"
            : t.status === "cancelled"
            ? "Cancelled"
            : `${formatBytes(t.speed_bps)}/s`;

        html += `
          <div class="transfer-card">
            <div class="transfer-top">
              <div class="transfer-title" title="${escapeHtml(t.remote_path)}">${arrow} ${escapeHtml(t.file_name)}</div>
              ${canCancel ? `<button class="small-btn" data-cancel-tx="${escapeHtml(t.id)}" title="Cancel transfer">✕</button>` : ""}
            </div>
            <div class="progress-track">
              <div class="progress-fill ${escapeHtml(t.status)}" style="width:${pct}%"></div>
            </div>
            <div class="transfer-sub">
              <span>${formatBytes(t.bytes_transferred)} / ${formatBytes(t.total_bytes)} (${pct}%)</span>
              <span>${escapeHtml(statusLabel)}</span>
            </div>
          </div>
        `;
      }
    }

    if (!html) {
      html = `<div class="empty-state" style="padding:36px 12px;"><span>No active transfers</span></div>`;
    }
    body.innerHTML = html;
  }

  // --- Session Logs Side Drawer ---
  function openLogsDrawer() {
    state.logsOpen = true;
    state.unreadLogErrors = 0;
    if (state.drawerOpen) {
      state.drawerOpen = false;
      renderTransfers();
    }
    renderLogs();
  }

  function closeLogsDrawer() {
    state.logsOpen = false;
    $("logs-drawer").classList.add("hidden");
    $("btn-logs").classList.remove("active");
  }

  function renderLogs() {
    const badge = $("log-error-badge");
    badge.textContent = String(state.unreadLogErrors);
    badge.classList.toggle("hidden", state.unreadLogErrors === 0);

    $("btn-logs").classList.toggle("active", state.logsOpen);
    $("logs-drawer").classList.toggle("hidden", !state.logsOpen);

    if (!state.logsOpen) return;

    $("logs-file-path").textContent = state.logFile || "";
    const body = $("logs-body");
    if (state.logs.length === 0) {
      body.innerHTML = `<div class="logs-empty">No activity logged in this session yet.</div>`;
      return;
    }

    body.innerHTML = state.logs
      .map(
        (entry) => `
          <div class="log-row ${escapeHtml(entry.level)}">
            <span class="log-ts">${escapeHtml(entry.timestamp)}</span>
            <span class="log-lvl ${escapeHtml(entry.level)}">${escapeHtml(entry.level)}</span>
            <span class="log-cat">${escapeHtml(entry.category)}</span>
            <span class="log-msg">${escapeHtml(entry.message)}</span>
          </div>
        `
      )
      .join("");
    body.scrollTop = body.scrollHeight;
  }

  // --- Navigation & File Operations ---
  async function connectWithProfile(profile, saveBookmark) {
    try {
      setBusy(true, `Connecting to ${profile.host || profile.bucket || profile.protocol.toUpperCase()}...`);
      const res = await rpc("connect", { profile, save_bookmark: saveBookmark });
      state.session = res.session;
      if (res.bookmarks) state.bookmarks = res.bookmarks;
      state.navHistory = [];
      state.selectedEntryPath = null;
      state.activeView = "browser";
      setBusy(false);
      renderAll();
    } catch (err) {
      setBusy(false);
      showToast(err.message, "error");
    }
  }

  async function navigateTo(targetPath, pushHistory = true) {
    if (!state.session.connected) return;
    const prevPath = state.session.current_path;
    try {
      setBusy(true, `Listing ${targetPath}...`);
      const snap = await rpc("navigate", { path: targetPath });
      if (pushHistory && prevPath !== snap.current_path) {
        state.navHistory.push(prevPath);
      }
      state.session = snap;
      state.selectedEntryPath = null;
      setBusy(false);
      renderAll();
    } catch (err) {
      setBusy(false);
      showToast(err.message, "error");
    }
  }

  async function refreshCurrent() {
    if (!state.session.connected) return;
    try {
      setBusy(true, "Refreshing...");
      state.session = await rpc("refresh");
      setBusy(false);
      renderAll();
    } catch (err) {
      setBusy(false);
      showToast(err.message, "error");
    }
  }

  async function downloadEntry(entry, chooseFolder = false) {
    if (!entry) return;
    try {
      openDrawer();
      await rpc("download_entry", {
        remote_path: entry.path,
        kind: entry.kind,
        size: entry.size || 0,
        choose_folder: chooseFolder,
      });
    } catch (err) {
      if (!String(err.message).toLowerCase().includes("cancel")) {
        showToast(err.message, "error");
      }
    }
  }

  async function startLiveEdit(entry) {
    if (!entry || entry.kind === "directory") return;
    try {
      setBusy(true, `Opening '${entry.name}' in external editor...`);
      await rpc("start_live_edit", {
        remote_path: entry.path,
        size: entry.size || 0,
      });
      setBusy(false);
      openDrawer();
      showToast(`Live Edit active for '${entry.name}': save in your editor to auto-upload.`, "success");
    } catch (err) {
      setBusy(false);
      showToast(err.message, "error");
    }
  }

  async function copyShareUrl(entry) {
    if (!entry) return;
    try {
      const url = await rpc("share_url", { remote_path: entry.path });
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(url);
      }
      const isPresigned = url.startsWith("http");
      showToast(
        isPresigned
          ? "Presigned S3 URL (valid for 1h) copied to clipboard."
          : `URL copied: ${url}`,
        "success"
      );
    } catch (err) {
      showToast(err.message, "error");
    }
  }

  async function deleteEntry(entry) {
    if (!entry) return;
    const label = entry.kind === "directory" ? `folder '${entry.name}' and all of its contents` : `'${entry.name}'`;
    const confirmed = await openConfirmDialog("Confirm Delete", `Permanently delete ${label}?`);
    if (!confirmed) return;
    try {
      setBusy(true, `Deleting ${entry.name}...`);
      state.session = await rpc("delete_entry", {
        remote_path: entry.path,
        kind: entry.kind,
      });
      state.selectedEntryPath = null;
      setBusy(false);
      renderAll();
      showToast(`Deleted '${entry.name}'.`, "success");
    } catch (err) {
      setBusy(false);
      showToast(err.message, "error");
    }
  }

  // --- Prompt Dialog Helper ---
  let promptResolver = null;
  function openPromptDialog(title, label, defaultValue = "") {
    return new Promise((resolve) => {
      promptResolver = resolve;
      $("prompt-title").textContent = title;
      $("prompt-label").textContent = label;
      const inp = $("prompt-input");
      inp.value = defaultValue;
      $("prompt-backdrop").classList.remove("hidden");
      setTimeout(() => {
        inp.focus();
        inp.select();
      }, 20);
    });
  }

  function closePromptDialog(val) {
    $("prompt-backdrop").classList.add("hidden");
    if (promptResolver) {
      const r = promptResolver;
      promptResolver = null;
      r(val);
    }
  }

  $("prompt-cancel").addEventListener("click", () => closePromptDialog(null));
  $("prompt-form").addEventListener("submit", (e) => {
    e.preventDefault();
    closePromptDialog($("prompt-input").value);
  });

  // --- Confirm Dialog Helper (WebKitGTK-safe replacement for window.confirm) ---
  let confirmResolver = null;
  function openConfirmDialog(title, message) {
    return new Promise((resolve) => {
      confirmResolver = resolve;
      $("confirm-title").textContent = title;
      $("confirm-message").textContent = message;
      $("confirm-backdrop").classList.remove("hidden");
      setTimeout(() => $("confirm-ok").focus(), 20);
    });
  }

  function closeConfirmDialog(accepted) {
    $("confirm-backdrop").classList.add("hidden");
    if (confirmResolver) {
      const r = confirmResolver;
      confirmResolver = null;
      r(Boolean(accepted));
    }
  }

  $("confirm-cancel").addEventListener("click", () => closeConfirmDialog(false));
  $("confirm-ok").addEventListener("click", () => closeConfirmDialog(true));

  // --- Connection / Bookmark Drop-Down Sheet ---
  function buildProfileUrl(p) {
    const proto = p.protocol || "sftp";
    const path = p.remote_path && p.remote_path.startsWith("/") ? p.remote_path : "/" + (p.remote_path || "");
    if (proto === "s3") {
      const host = p.host || "s3.amazonaws.com";
      const b = p.bucket ? `/${p.bucket}` : "";
      return `s3://${host}${b}${path}`;
    }
    if (proto === "azure") {
      const host = p.host || (p.username ? `${p.username}.blob.core.windows.net` : "account.blob.core.windows.net");
      const c = p.bucket ? `/${p.bucket}` : "";
      return `azure://${host}${c}${path}`;
    }
    const user = p.anonymous ? "anonymous@" : p.username ? `${p.username}@` : "";
    const defPort = proto === "sftp" ? 22 : 21;
    const port = p.port && Number(p.port) !== defPort ? `:${p.port}` : "";
    return `${proto}://${user}${p.host || "server"}${port}${path}`;
  }

  function readFormProfile() {
    const protocol = $("f-protocol").value;
    return {
      id: $("f-id").value || "",
      nickname: $("f-nickname").value.trim(),
      protocol,
      host: $("f-host").value.trim(),
      port: Number($("f-port").value) || (protocol === "sftp" ? 22 : protocol === "s3" || protocol === "azure" ? 443 : 21),
      username: $("f-username").value.trim(),
      password: $("f-password").value ? $("f-password").value : null,
      private_key_path: $("f-ssh-key").value.trim() || null,
      private_key_passphrase: $("f-ssh-passphrase").value || null,
      remote_path: $("f-path").value.trim() || "/",
      bucket: $("f-bucket").value.trim() || null,
      region: $("f-region").value.trim() || "eu-central-1",
      path_style: $("f-path-style").checked,
      accept_invalid_certs: $("f-accept-certs").checked,
      anonymous: $("f-anonymous").checked,
    };
  }

  function detectS3Preset(host) {
    const h = (host || "").trim().toLowerCase();
    if (!h || h === "s3.amazonaws.com" || h.endsWith(".amazonaws.com")) return "aws";
    return "custom";
  }

  function syncSheetProtocolFields(resetPort = false) {
    const proto = $("f-protocol").value;
    const isSftp = proto === "sftp";
    const isFtp = proto === "ftp" || proto === "ftps";
    const isFtps = proto === "ftps";
    const isS3 = proto === "s3";
    const isAzure = proto === "azure";

    if (resetPort) {
      $("f-port").value = isSftp ? 22 : isS3 || isAzure ? 443 : 21;
      if (isS3 && !$("f-host").value) {
        $("f-host").value = "s3.amazonaws.com";
      } else if (!isS3 && $("f-host").value === "s3.amazonaws.com") {
        $("f-host").value = "";
      }
      if (isS3) {
        $("f-s3-preset").value = detectS3Preset($("f-host").value);
      }
    } else if (isS3 && $("f-host").value.trim()) {
      $("f-s3-preset").value = detectS3Preset($("f-host").value);
    }

    $("s3-presets-row").classList.toggle("hidden", !isS3);
    $("row-s3-extra").classList.toggle("hidden", !isS3 && !isAzure);
    $("field-region").classList.toggle("hidden", !isS3);
    $("row-s3-pathstyle").classList.toggle("hidden", !isS3);
    $("row-ssh-key").classList.toggle("hidden", !isSftp);
    $("row-anon").classList.toggle("hidden", !isFtp);
    $("row-ftps-cert").classList.toggle("hidden", !isFtps);

    $("lbl-host").textContent = isS3 ? "S3 Endpoint" : isAzure ? "Blob Endpoint" : "Server";
    $("lbl-bucket").textContent = isAzure
      ? "Container (optional: leave empty to list all)"
      : "Bucket (optional: leave empty to list all)";
    $("f-bucket").placeholder = isAzure ? "my-container" : "my-bucket";
    $("lbl-user").textContent = isS3
      ? "Access Key ID"
      : isAzure
      ? "Storage Account Name"
      : "Username";
    $("lbl-pass").textContent = isS3
      ? "Secret Access Key"
      : isAzure
      ? "Access Key or SAS Token"
      : "Password";
    $("f-host").placeholder = isS3
      ? "e.g. s3.amazonaws.com"
      : isAzure
      ? "e.g. myaccount.blob.core.windows.net"
      : "e.g. sftp.example.com";
    $("f-username").placeholder = isS3
      ? "AKIA..."
      : isAzure
      ? "myaccount (optional if in endpoint)"
      : "ubuntu";
    $("f-password").placeholder = isAzure ? "Base64 Access Key or ?sv=..." : "••••••••";

    const anon = isFtp && $("f-anonymous").checked;
    $("f-username").disabled = anon;
    $("f-password").disabled = anon;

    $("url-preview").textContent = buildProfileUrl(readFormProfile());
  }

  function openConnectionSheet(mode = "connect", existing = null) {
    $("f-mode").value = mode;
    const p = existing || {
      id: "",
      nickname: "",
      protocol: "sftp",
      host: "",
      port: 22,
      username: "",
      password: "",
      private_key_path: "",
      private_key_passphrase: "",
      remote_path: "/",
      bucket: "",
      region: "eu-central-1",
      path_style: false,
      accept_invalid_certs: false,
      anonymous: false,
    };

    $("f-id").value = p.id || "";
    $("f-protocol").value = p.protocol || "sftp";
    $("f-host").value = p.host || (p.protocol === "s3" ? "s3.amazonaws.com" : "");
    $("f-s3-preset").value = detectS3Preset($("f-host").value);
    $("f-port").value = p.port || (p.protocol === "sftp" ? 22 : p.protocol === "s3" || p.protocol === "azure" ? 443 : 21);
    $("f-username").value = p.username || "";
    $("f-password").value = p.password || "";
    $("f-ssh-key").value = p.private_key_path || "";
    $("f-ssh-passphrase").value = p.private_key_passphrase || "";
    $("f-path").value = p.remote_path || "/";
    $("f-nickname").value = p.nickname || "";
    $("f-bucket").value = p.bucket || "";
    $("f-region").value = p.region || "eu-central-1";
    $("f-path-style").checked = Boolean(p.path_style);
    $("f-accept-certs").checked = Boolean(p.accept_invalid_certs);
    $("f-anonymous").checked = Boolean(p.anonymous);

    const isBookmarkOnly = mode === "bookmark";
    $("row-save-bm").classList.toggle("hidden", isBookmarkOnly);
    $("btn-submit-sheet").textContent = isBookmarkOnly ? "Save Bookmark" : "Connect";

    setTestConnStatus(null);
    syncSheetProtocolFields(false);
    $("conn-sheet-backdrop").classList.remove("hidden");
    setTimeout(() => $("f-host").focus(), 20);
  }

  function setTestConnStatus(kind, text = "", tooltip = "") {
    const wrap = $("test-conn-status");
    const dot = $("test-conn-dot");
    const lbl = $("test-conn-text");
    if (!kind) {
      wrap.classList.add("hidden");
      wrap.classList.remove("success", "failed");
      dot.classList.remove("online", "busy", "error");
      lbl.textContent = "";
      wrap.title = "";
      return;
    }
    wrap.classList.remove("hidden", "success", "failed");
    dot.classList.remove("online", "busy", "error");
    if (kind === "testing") {
      dot.classList.add("busy");
    } else if (kind === "success") {
      wrap.classList.add("success");
      dot.classList.add("online");
    } else if (kind === "failed") {
      wrap.classList.add("failed");
      dot.classList.add("error");
    }
    lbl.textContent = text;
    wrap.title = tooltip || text;
  }

  function closeConnectionSheet() {
    $("conn-sheet-backdrop").classList.add("hidden");
  }

  // --- Context Menu ---
  function hideContextMenu() {
    $("context-menu").classList.add("hidden");
  }

  function showBrowserContextMenu(x, y, entry) {
    const menu = $("context-menu");
    const hasEntry = Boolean(entry);
    const isFile = hasEntry && entry.kind !== "directory";
    const isS3 = state.session.profile && state.session.profile.protocol === "s3";
    const isAzure = state.session.profile && state.session.profile.protocol === "azure";
    const isObjectStorage = isS3 || isAzure;

    menu.innerHTML = `
      <button class="ctx-item" data-ctx="open" ${!hasEntry ? "disabled" : ""}>
        <span>${entry && entry.kind === "directory" ? "Open Folder" : "Download"}</span>
        <span class="ctx-kbd">Enter</span>
      </button>
      <button class="ctx-item" data-ctx="download-as" ${!hasEntry ? "disabled" : ""}>
        <span>Download To…</span>
      </button>
      <button class="ctx-item" data-ctx="edit" ${!isFile ? "disabled" : ""}>
        <span>Edit With External Editor</span>
      </button>
      <div class="ctx-sep"></div>
      <button class="ctx-item" data-ctx="upload">
        <span>Upload Files…</span>
      </button>
      <button class="ctx-item" data-ctx="upload-dir">
        <span>Upload Folder…</span>
      </button>
      <button class="ctx-item" data-ctx="mkdir">
        <span>New Folder…</span>
      </button>
      <div class="ctx-sep"></div>
      <button class="ctx-item" data-ctx="rename" ${!hasEntry ? "disabled" : ""}>
        <span>Rename…</span>
        <span class="ctx-kbd">F2</span>
      </button>
      <button class="ctx-item" data-ctx="chmod" ${!hasEntry || isObjectStorage ? "disabled" : ""}>
        <span>UNIX Permissions (chmod)…</span>
      </button>
      <button class="ctx-item" data-ctx="url" ${!hasEntry ? "disabled" : ""}>
        <span>${isS3 ? "Copy Presigned S3 URL (1h)" : isAzure ? "Copy Shared SAS URL (1h)" : "Copy URL"}</span>
      </button>
      <div class="ctx-sep"></div>
      <button class="ctx-item danger" data-ctx="delete" ${!hasEntry ? "disabled" : ""}>
        <span>Delete</span>
        <span class="ctx-kbd">Del</span>
      </button>
    `;

    menu.classList.remove("hidden");
    const rect = menu.getBoundingClientRect();
    const left = Math.min(x, window.innerWidth - rect.width - 8);
    const top = Math.min(y, window.innerHeight - rect.height - 8);
    menu.style.left = `${Math.max(6, left)}px`;
    menu.style.top = `${Math.max(6, top)}px`;

    menu.onclick = async (ev) => {
      const btn = ev.target.closest("[data-ctx]");
      if (!btn || btn.disabled) return;
      const act = btn.dataset.ctx;
      hideContextMenu();
      await runContextAction(act, entry);
    };
  }

  async function runContextAction(act, entry) {
    if (act === "open" && entry) {
      if (entry.kind === "directory") await navigateTo(entry.path);
      else await downloadEntry(entry, false);
    } else if (act === "download-as" && entry) {
      await downloadEntry(entry, true);
    } else if (act === "edit" && entry) {
      await startLiveEdit(entry);
    } else if (act === "upload") {
      try {
        const count = await rpc("pick_and_upload", { directory: false });
        if (count > 0) openDrawer();
      } catch (e) {
        showToast(e.message, "error");
      }
    } else if (act === "upload-dir") {
      try {
        const count = await rpc("pick_and_upload", { directory: true });
        if (count > 0) openDrawer();
      } catch (e) {
        showToast(e.message, "error");
      }
    } else if (act === "mkdir") {
      const name = await openPromptDialog("New Folder", "Folder name:");
      if (name && name.trim()) {
        try {
          setBusy(true, "Creating folder...");
          state.session = await rpc("create_folder", { name });
          setBusy(false);
          renderAll();
        } catch (e) {
          setBusy(false);
          showToast(e.message, "error");
        }
      }
    } else if (act === "rename" && entry) {
      const newName = await openPromptDialog("Rename", "New name:", entry.name);
      if (newName && newName.trim() && newName.trim() !== entry.name) {
        try {
          setBusy(true, "Renaming...");
          state.session = await rpc("rename_entry", {
            remote_path: entry.path,
            new_name: newName,
          });
          setBusy(false);
          renderAll();
        } catch (e) {
          setBusy(false);
          showToast(e.message, "error");
        }
      }
    } else if (act === "chmod" && entry) {
      const match = /\((\d{4})\)/.exec(entry.permissions || "");
      const defOctal = match ? match[1] : entry.kind === "directory" ? "0755" : "0644";
      const octal = await openPromptDialog("UNIX Permissions (chmod)", "Octal mode (e.g. 0644 or 0755):", defOctal);
      if (octal && octal.trim()) {
        try {
          setBusy(true, "Applying permissions...");
          state.session = await rpc("chmod_entry", {
            remote_path: entry.path,
            octal,
          });
          setBusy(false);
          renderAll();
          showToast("Permissions updated.", "success");
        } catch (e) {
          setBusy(false);
          showToast(e.message, "error");
        }
      }
    } else if (act === "url" && entry) {
      await copyShareUrl(entry);
    } else if (act === "delete" && entry) {
      await deleteEntry(entry);
    }
  }

  // --- Wire Event Listeners ---
  $("btn-open-conn").addEventListener("click", () => openConnectionSheet("connect"));
  $("btn-new-bookmark").addEventListener("click", () => openConnectionSheet("bookmark"));
  $("btn-cancel-sheet").addEventListener("click", closeConnectionSheet);

  $("btn-test-conn").addEventListener("click", async () => {
    const btn = $("btn-test-conn");
    const profile = readFormProfile();
    btn.disabled = true;
    setTestConnStatus("testing", "Testing...");
    try {
      const res = await rpc("test_connection", { profile });
      const items = res && typeof res.items === "number" ? ` (${res.items} items)` : "";
      setTestConnStatus("success", "Success", `Connection verified${items}`);
    } catch (err) {
      const msg = err && err.message ? err.message : "Connection failed";
      setTestConnStatus("failed", "Failed", msg);
    } finally {
      btn.disabled = false;
    }
  });

  $("conn-form").addEventListener("input", () => setTestConnStatus(null));
  $("conn-form").addEventListener("change", () => setTestConnStatus(null));

  $("f-protocol").addEventListener("change", () => syncSheetProtocolFields(true));
  $("f-s3-preset").addEventListener("change", () => {
    const val = $("f-s3-preset").value;
    if (val === "aws") {
      $("f-host").value = "s3.amazonaws.com";
      $("f-port").value = 443;
      $("f-path-style").checked = false;
    } else if (val === "custom") {
      const curHost = $("f-host").value.trim();
      if (curHost === "s3.amazonaws.com") {
        $("f-host").value = "";
      }
      $("f-port").value = 443;
      $("f-region").value = "us-east-1";
      $("f-path-style").checked = true;
    }
    syncSheetProtocolFields(false);
  });

  ["f-host", "f-port", "f-username", "f-path", "f-bucket", "f-anonymous"].forEach((id) => {
    $(id).addEventListener("input", () => syncSheetProtocolFields(false));
    $(id).addEventListener("change", () => syncSheetProtocolFields(false));
  });

  $("btn-pick-key").addEventListener("click", async () => {
    try {
      const picked = await rpc("pick_ssh_key");
      if (picked) $("f-ssh-key").value = picked;
    } catch (e) {
      showToast(e.message, "error");
    }
  });

  $("conn-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const mode = $("f-mode").value;
    const profile = readFormProfile();
    closeConnectionSheet();
    if (mode === "bookmark") {
      try {
        state.bookmarks = await rpc("save_bookmark", { profile });
        renderAll();
        showToast("Bookmark saved.", "success");
      } catch (err) {
        showToast(err.message, "error");
      }
    } else {
      await connectWithProfile(profile, $("f-save-bookmark").checked);
    }
  });

  $("btn-bookmarks").addEventListener("click", () => {
    if (state.activeView === "bookmarks" && state.session.connected) {
      switchView("browser");
    } else {
      switchView("bookmarks");
    }
  });

  $("quick-connect-bar").addEventListener("submit", async (e) => {
    e.preventDefault();
    const url = $("quick-connect-input").value.trim();
    if (!url) return;
    try {
      setBusy(true, `Quick connecting to ${url}...`);
      const res = await rpc("quick_connect", { url });
      state.session = res.session;
      state.navHistory = [];
      state.selectedEntryPath = null;
      state.activeView = "browser";
      setBusy(false);
      renderAll();
    } catch (err) {
      setBusy(false);
      showToast(err.message, "error");
    }
  });

  $("btn-import-duck").addEventListener("click", async () => {
    try {
      const res = await rpc("import_duck");
      if (res) {
        state.bookmarks = res;
        renderAll();
        showToast("Imported .duck bookmark successfully.", "success");
      }
    } catch (err) {
      showToast(err.message, "error");
    }
  });

  $("bookmarks-container").addEventListener("click", async (e) => {
    const actBtn = e.target.closest("[data-bm-act]");
    if (actBtn) {
      e.stopPropagation();
      const id = actBtn.dataset.id;
      const bm = state.bookmarks.find((x) => x.id === id);
      if (!bm) return;
      const act = actBtn.dataset.bmAct;
      if (act === "connect") {
        await connectWithProfile(bm, false);
      } else if (act === "edit") {
        openConnectionSheet("bookmark", bm);
      } else if (act === "export") {
        try {
          const saved = await rpc("export_duck", { id });
          if (saved) showToast(`Exported to ${saved}`, "success");
        } catch (err) {
          showToast(err.message, "error");
        }
      } else if (act === "delete") {
        state.bookmarks = await rpc("delete_bookmark", { id });
        renderAll();
      }
      return;
    }

    const card = e.target.closest("[data-bm-id]");
    if (card) {
      selectBookmarkCard(card.dataset.bmId);
    }
  });

  $("bookmarks-container").addEventListener("dblclick", async (e) => {
    const card = e.target.closest("[data-bm-id]");
    if (!card) return;
    const bm = state.bookmarks.find((x) => x.id === card.dataset.bmId);
    if (bm) await connectWithProfile(bm, false);
  });

  // Toolbar Browser actions
  $("btn-refresh").addEventListener("click", refreshCurrent);
  $("btn-disconnect").addEventListener("click", async () => {
    state.session = await rpc("disconnect");
    state.activeView = "bookmarks";
    renderAll();
  });

  $("btn-upload").addEventListener("click", () => runContextAction("upload", null));
  $("btn-download").addEventListener("click", () => downloadEntry(getSelectedEntry(), false));
  $("btn-edit").addEventListener("click", () => startLiveEdit(getSelectedEntry()));
  $("btn-mkdir").addEventListener("click", () => runContextAction("mkdir", null));
  $("btn-action").addEventListener("click", (e) => {
    e.stopPropagation();
    const rect = $("btn-action").getBoundingClientRect();
    showBrowserContextMenu(rect.left, rect.bottom + 4, getSelectedEntry());
  });

  $("btn-logs").addEventListener("click", () => {
    if (state.logsOpen) closeLogsDrawer();
    else openLogsDrawer();
  });

  $("btn-logs-clear").addEventListener("click", async () => {
    state.logs = await rpc("clear_logs");
    renderLogs();
  });

  $("btn-logs-copy").addEventListener("click", async () => {
    const text = state.logs
      .map((e) => `[${e.timestamp}] [${e.level}] [${e.category}] ${e.message}`)
      .join("\n");
    try {
      await navigator.clipboard.writeText(text);
      showToast("Session log copied to clipboard.", "success");
    } catch {
      showToast("Unable to copy log to clipboard.", "error");
    }
  });

  $("btn-logs-open-file").addEventListener("click", async () => {
    try {
      await rpc("open_log_file");
    } catch (e) {
      showToast(e.message, "error");
    }
  });

  $("btn-transfers").addEventListener("click", () => {
    if (state.drawerOpen) {
      state.drawerOpen = false;
      renderTransfers();
    } else {
      openDrawer();
    }
  });

  $("btn-clear-transfers").addEventListener("click", async () => {
    state.transfers = await rpc("clear_transfers");
    renderTransfers();
  });

  $("transfers-body").addEventListener("click", async (e) => {
    const cancelBtn = e.target.closest("[data-cancel-tx]");
    if (cancelBtn) {
      state.transfers = await rpc("cancel_transfer", { id: cancelBtn.dataset.cancelTx });
      renderTransfers();
    }
    const stopEditBtn = e.target.closest("[data-stop-edit]");
    if (stopEditBtn) {
      state.liveEdits = await rpc("stop_live_edit", { id: stopEditBtn.dataset.stopEdit });
      renderTransfers();
    }
  });

  // Navigation bar
  $("btn-nav-back").addEventListener("click", async () => {
    if (state.navHistory.length === 0) return;
    const prev = state.navHistory.pop();
    await navigateTo(prev, false);
  });

  $("btn-nav-up").addEventListener("click", async () => {
    const cur = state.session.current_path || "/";
    if (cur === "/") return;
    const idx = cur.lastIndexOf("/");
    const parent = idx <= 0 ? "/" : cur.slice(0, idx);
    await navigateTo(parent, true);
  });

  $("breadcrumbs").addEventListener("click", async (e) => {
    const crumb = e.target.closest("[data-nav-path]");
    if (crumb) await navigateTo(crumb.dataset.navPath, true);
  });

  $("filter-input").addEventListener("input", (e) => {
    state.filterQuery = e.target.value;
    renderAll();
  });

  // Table sorting, selection, double-click, context menu
  document.querySelectorAll("table.file-table thead th[data-sort]").forEach((th) => {
    th.addEventListener("click", () => {
      const col = th.dataset.sort;
      if (state.sortBy === col) state.sortAsc = !state.sortAsc;
      else {
        state.sortBy = col;
        state.sortAsc = true;
      }
      renderFileTable();
    });
  });

  $("file-tbody").addEventListener("click", (e) => {
    const tr = e.target.closest("tr[data-entry-path]");
    if (!tr) return;
    selectEntryRow(tr.dataset.entryPath);
  });

  $("file-tbody").addEventListener("dblclick", async (e) => {
    const tr = e.target.closest("tr[data-entry-path]");
    if (!tr) return;
    const entry = state.session.entries.find((x) => x.path === tr.dataset.entryPath);
    if (!entry) return;
    if (entry.kind === "directory") {
      await navigateTo(entry.path, true);
    } else {
      await downloadEntry(entry, false);
    }
  });

  $("file-table-container").addEventListener("contextmenu", (e) => {
    e.preventDefault();
    const tr = e.target.closest("tr[data-entry-path]");
    if (tr) {
      selectEntryRow(tr.dataset.entryPath);
    }
    showBrowserContextMenu(e.clientX, e.clientY, getSelectedEntry());
  });

  document.addEventListener("click", () => hideContextMenu());

  // Keyboard Shortcuts
  document.addEventListener("keydown", async (e) => {
    if (e.ctrlKey && e.key.toLowerCase() === "o") {
      e.preventDefault();
      openConnectionSheet("connect");
      return;
    }
    if (e.ctrlKey && e.key.toLowerCase() === "b") {
      e.preventDefault();
      $("btn-bookmarks").click();
      return;
    }
    if (e.ctrlKey && e.key.toLowerCase() === "f") {
      e.preventDefault();
      $("filter-input").focus();
      $("filter-input").select();
      return;
    }
    if (e.ctrlKey && e.key.toLowerCase() === "l") {
      e.preventDefault();
      if (state.logsOpen) closeLogsDrawer();
      else openLogsDrawer();
      return;
    }
    if (e.key === "Escape") {
      hideContextMenu();
      closeConnectionSheet();
      closePromptDialog(null);
      closeConfirmDialog(false);
      return;
    }

    const inInput = ["INPUT", "SELECT", "TEXTAREA"].includes(document.activeElement?.tagName);
    if (inInput) return;

    if (state.activeView === "browser" && state.session.connected) {
      const sel = getSelectedEntry();
      if (e.key === "F5" || (e.ctrlKey && e.key.toLowerCase() === "r")) {
        e.preventDefault();
        await refreshCurrent();
      } else if (e.key === "Backspace") {
        e.preventDefault();
        $("btn-nav-up").click();
      } else if (e.key === "Enter" && sel) {
        e.preventDefault();
        if (sel.kind === "directory") await navigateTo(sel.path, true);
        else await downloadEntry(sel, false);
      } else if (e.key === "F2" && sel) {
        e.preventDefault();
        await runContextAction("rename", sel);
      } else if (e.key === "Delete" && sel) {
        e.preventDefault();
        await deleteEntry(sel);
      }
    }
  });

  $("btn-github-link").addEventListener("click", async () => {
    try {
      await rpc("open_github");
    } catch (err) {
      showToast(err.message, "error");
    }
  });

  // --- Bootstrap initial state from Rust ---
  (async () => {
    try {
      const init = await rpc("init_state");
      state.bookmarks = init.bookmarks || [];
      state.session = init.session || state.session;
      state.transfers = init.transfers || [];
      state.liveEdits = init.live_edits || [];
      state.logs = init.logs || [];
      state.logFile = init.log_file || "";
      renderAll();
      renderLogs();
    } catch (err) {
      showToast("UI initialization error: " + err.message, "error");
    }
  })();
})();
