const { invoke, convertFileSrc } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const INSPECTOR_WIDTH_STORAGE_KEY = "bloop.inspectorWidthPx";
const INSPECTOR_DEFAULT_WIDTH = 420;
const INSPECTOR_MIN_WIDTH = 360;
const LIBRARY_MIN_WIDTH = 260;

const state = {
  view: "clips",
  filter: "all",
  clips: [],
  screenshots: [],
  counts: { all: 0, hdr: 0, sdr: 0 },
  totalClips: 0,
  totalScreenshots: 0,
  selectedClipId: null,
  selectedScreenshotId: null,
  selectedProbe: null,
  selectionMode: false,
  multiSelectedIds: new Set(),
  lastSelectionAnchorId: null,
  bulkDeleting: false,
  preset: "discord",
  outputEditedManually: false,
  jobs: [],
  displays: [],
  capturableWindows: [],
  captureStatus: null,
  allowWhileBuffering: false,
  libraryRoot: "",
  cleanClipFolder: false,
  dataFolder: "",
  defaultDataFolder: "",
  defaultExportsDir: null,
  appVersion: "",
  updateInfo: null,
  verifiedUpdate: null,
  clipWaveform: null,
  hiddenWaveformStems: new Set(),
  quotaStatus: null,
  trimDurationS: 0,
  trimStartS: 0,
  trimEndS: 0,
  lastFitEstimate: null,
  previewBoundStop: false,
  settingsSnapshot: null,
  draftSettings: null,
  editingProfileId: null,
  recordingInputId: null,
  livePreviewVisible: false,
  audioProcesses: null,
  audioDevices: null,
  activeSettingsTab: "profiles",
  audioMeterRunning: false,
  renamingClip: false,
  renameSubmitting: false,
  searchQuery: "",
  gameFilter: "all",
  favoritesOnly: false,
  sortBy: "newest",
  editingGame: false,
  bulkGameOpen: false,
  inspectorWidthPx: INSPECTOR_DEFAULT_WIDTH,
  inspectorExpanded: false,
};

const el = (id) => document.getElementById(id);

function formatDuration(ns, fallbackS = 0) {
  const totalS = ns > 0 ? ns / 1e9 : fallbackS;
  const secs = Math.max(0, Math.round(totalS));
  const m = Math.floor(secs / 60);
  const s = secs % 60;
  return `${m}:${String(s).padStart(2, "0")}`;
}

function formatTimestamp(secs) {
  const s = Math.max(0, secs || 0);
  const m = Math.floor(s / 60);
  const rem = (s % 60).toFixed(1).padStart(4, "0");
  return `${m}:${rem}`;
}

function formatEta(seconds) {
  if (seconds === null || seconds === undefined || !Number.isFinite(seconds) || seconds < 0) {
    return "";
  }
  if (seconds < 1) return "<1s";
  const total = Math.round(seconds);
  if (total < 60) return `~${total}s`;
  if (total < 3600) {
    const m = Math.floor(total / 60);
    const s = total % 60;
    return `~${m}m ${s}s`;
  }
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  return `~${h}h ${m}m`;
}

function isWindowNarrowed() {
  if (state.trimDurationS <= 0.1) return false;
  return state.trimStartS > 0.05 || state.trimEndS < state.trimDurationS - 0.05;
}

function activeTrimRangePayload() {
  if (!isWindowNarrowed()) return null;
  return {
    start_s: Number(state.trimStartS.toFixed(3)),
    end_s: Number(state.trimEndS.toFixed(3)),
  };
}

function initTrimBounds(durationS) {
  const safeDur = Math.max(0.1, durationS || 0.1);
  state.trimDurationS = safeDur;
  state.trimStartS = 0;
  state.trimEndS = safeDur;
  state.previewBoundStop = false;

  const inSlider = el("trim-in-slider");
  const outSlider = el("trim-out-slider");
  inSlider.max = String(safeDur);
  outSlider.max = String(safeDur);
  inSlider.value = "0";
  outSlider.value = String(safeDur);
  updateTrimUI();
}

function updateTrimUI() {
  const dur = Math.max(0.1, state.trimDurationS || 0.1);
  const inPct = Math.max(0, Math.min(100, (state.trimStartS / dur) * 100));
  const outPct = Math.max(inPct, Math.min(100, (state.trimEndS / dur) * 100));
  const fill = el("trim-track-fill");
  fill.style.left = `${inPct}%`;
  fill.style.width = `${Math.max(0, outPct - inPct)}%`;

  const maskLeft = el("trim-mask-left");
  const maskRight = el("trim-mask-right");
  if (maskLeft) maskLeft.style.width = `${inPct}%`;
  if (maskRight) maskRight.style.width = `${Math.max(0, 100 - outPct)}%`;

  const winDur = Math.max(0, state.trimEndS - state.trimStartS);
  const narrowed = isWindowNarrowed();
  el("trim-window-readout").textContent = narrowed
    ? `${formatTimestamp(state.trimStartS)} → ${formatTimestamp(state.trimEndS)} (${winDur.toFixed(1)}s)`
    : `Full clip (${dur.toFixed(1)}s)`;

  el("btn-save-trim").disabled = !narrowed || winDur <= 0.1;

  const badge = el("export-window-badge");
  badge.classList.toggle("hidden", !narrowed);
  if (narrowed) {
    el("export-window-text").textContent = `Window (${winDur.toFixed(1)}s)`;
  }
}

let fitDebounceTimer = null;
function scheduleRefreshFit() {
  clearTimeout(fitDebounceTimer);
  fitDebounceTimer = setTimeout(() => {
    refreshDiscordFit();
  }, 80);
}

function formatBytes(bytes) {
  if (!bytes) return "0 B";
  const units = ["B", "KiB", "MiB", "GiB"];
  let val = bytes;
  let idx = 0;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx += 1;
  }
  return `${val.toFixed(idx === 0 ? 0 : 1)} ${units[idx]}`;
}

function formatDate(unixS) {
  if (!unixS) return "Unknown date";
  return new Date(unixS * 1000).toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function showToast(
  title,
  body,
  {
    error = false,
    actionLabel = null,
    onAction = null,
    secondaryActionLabel = null,
    onSecondaryAction = null,
  } = {}
) {
  const stack = el("toast-stack");
  const card = document.createElement("div");
  card.className = `toast${error ? " is-error" : ""}`;

  const h = document.createElement("div");
  h.className = "toast-title";
  h.textContent = title;
  card.appendChild(h);

  if (body) {
    const p = document.createElement("div");
    p.className = "toast-body";
    p.textContent = body;
    card.appendChild(p);
  }

  if ((actionLabel && onAction) || (secondaryActionLabel && onSecondaryAction)) {
    const actions = document.createElement("div");
    actions.className = "toast-actions";
    if (actionLabel && onAction) {
      const btn = document.createElement("button");
      btn.className = "btn btn-secondary btn-xs";
      btn.textContent = actionLabel;
      btn.addEventListener("click", () => {
        onAction();
        card.remove();
      });
      actions.appendChild(btn);
    }
    if (secondaryActionLabel && onSecondaryAction) {
      const btn2 = document.createElement("button");
      btn2.className = "btn btn-secondary btn-xs";
      btn2.textContent = secondaryActionLabel;
      btn2.addEventListener("click", () => {
        onSecondaryAction();
        card.remove();
      });
      actions.appendChild(btn2);
    }
    card.appendChild(actions);
  }

  stack.appendChild(card);
  setTimeout(() => card.remove(), 5500);
}

function defaultExportPathFor(clipPath, suffix) {
  const normalized = clipPath.replace(/\//g, "\\");
  const lastSlash = normalized.lastIndexOf("\\");
  const dir = lastSlash >= 0 ? normalized.slice(0, lastSlash + 1) : "";
  const file = lastSlash >= 0 ? normalized.slice(lastSlash + 1) : normalized;
  const dot = file.lastIndexOf(".");
  const stem = dot > 0 ? file.slice(0, dot) : file;
  return `${dir}${stem}.${suffix}.mp4`;
}

async function refreshAppInfo() {
  const info = await invoke("get_app_info");
  state.appVersion = info.version || "";
  state.libraryRoot = info.library_root;
  state.cleanClipFolder = !!info.clean_clip_folder;
  state.dataFolder = info.data_folder || "";
  state.defaultDataFolder = info.default_data_folder || "";
  state.defaultExportsDir = info.default_exports_dir || null;
  state.allowWhileBuffering = info.allow_while_buffering;
  el("library-root-text").textContent = info.library_root;
  el("library-root-pill").title = info.clean_clip_folder
    ? `${info.library_root} (Clean media mode · data in ${info.data_folder})`
    : info.library_root;
  el("library-root-pill").dataset.tooltip = info.clean_clip_folder
    ? `Clean media folders active: clips (.mkv) and screenshots (SDR .png) stay clean. Sidecars & HDR masters live in ${info.data_folder}.`
    : "Active library folder holding clips, library.db, and cached proxies.";
  el("chk-allow-while-buffering").checked = info.allow_while_buffering;
  const verEl = el("update-current-version");
  if (verEl && state.appVersion) {
    verEl.textContent = state.appVersion.startsWith("v") ? state.appVersion : `v${state.appVersion}`;
  }
}

async function refreshDisplays() {
  const displays = await invoke("list_displays");
  state.displays = displays;
  const select = el("transport-display");
  const prev = select.value;
  select.innerHTML = "";
  for (const d of displays) {
    const opt = document.createElement("option");
    opt.value = String(d.id);
    opt.textContent = d.label;
    select.appendChild(opt);
  }
  if (prev && displays.some((d) => String(d.id) === prev)) {
    select.value = prev;
  }
  updateTransportColorPill();
}

function isTransportWindowMode() {
  return !!el("btn-transport-mode-window")?.classList.contains("is-active");
}

function getTransportWindowTarget() {
  const opt = el("transport-window")?.selectedOptions?.[0];
  if (!opt || !opt.dataset.exe) return null;
  return {
    kind: "window",
    exe_name: opt.dataset.exe,
    title_hint: opt.dataset.title || null,
    hwnd: opt.dataset.hwnd ? Number(opt.dataset.hwnd) : null,
  };
}

function resolveTransportDisplayId() {
  if (isTransportWindowMode()) {
    const opt = el("transport-window")?.selectedOptions?.[0];
    if (opt?.dataset?.displayId !== undefined && opt.dataset.displayId !== "") {
      return Number(opt.dataset.displayId) || 0;
    }
  }
  return Number(el("transport-display").value) || 0;
}

function syncTransportTargetMode(isWindow) {
  const btnDisp = el("btn-transport-mode-display");
  const btnWin = el("btn-transport-mode-window");
  const selDisp = el("transport-display");
  const wrapWin = el("transport-window-wrap");
  if (btnDisp) btnDisp.classList.toggle("is-active", !isWindow);
  if (btnWin) btnWin.classList.toggle("is-active", isWindow);
  if (selDisp) selDisp.classList.toggle("hidden", isWindow);
  if (wrapWin) wrapWin.classList.toggle("hidden", !isWindow);
  updateTransportColorPill();
}

async function refreshTransportWindows(selectedTarget = null) {
  try {
    const windows = await invoke("list_capturable_windows");
    state.capturableWindows = Array.isArray(windows) ? windows : [];
  } catch {
    state.capturableWindows = [];
  }
  const sel = el("transport-window");
  if (!sel) return;
  sel.innerHTML = "";
  let matched = false;
  for (const w of state.capturableWindows) {
    const opt = document.createElement("option");
    opt.value = `${w.hwnd}`;
    opt.dataset.exe = w.exe_name;
    opt.dataset.title = w.title;
    opt.dataset.hwnd = String(w.hwnd);
    opt.dataset.displayId = String(w.display_id);
    opt.dataset.w = String(w.width);
    opt.dataset.h = String(w.height);
    opt.textContent = w.label;
    if (
      selectedTarget &&
      selectedTarget.kind === "window" &&
      ((selectedTarget.hwnd && selectedTarget.hwnd === w.hwnd) ||
        (!matched &&
          selectedTarget.exe_name &&
          selectedTarget.exe_name.toLowerCase() === w.exe_name.toLowerCase()))
    ) {
      opt.selected = true;
      matched = true;
    }
    sel.appendChild(opt);
  }
  if (selectedTarget && selectedTarget.kind === "window" && !matched && selectedTarget.exe_name) {
    const opt = document.createElement("option");
    opt.value = "saved";
    opt.dataset.exe = selectedTarget.exe_name;
    opt.dataset.title = selectedTarget.title_hint || "";
    opt.dataset.hwnd = selectedTarget.hwnd ? String(selectedTarget.hwnd) : "";
    opt.dataset.displayId = "";
    opt.textContent = `${selectedTarget.exe_name} (standby)`;
    opt.selected = true;
    sel.insertBefore(opt, sel.firstChild);
  }
  if (sel.options.length === 0) {
    const empty = document.createElement("option");
    empty.value = "";
    empty.textContent = "No open windows";
    sel.appendChild(empty);
  }
  updateTransportColorPill();
}

function updateTransportColorPill() {
  const pill = el("transport-color-pill");
  const active = state.captureStatus && state.captureStatus.state !== "idle";
  if (active) {
    pill.textContent = state.captureStatus.color_label;
    pill.classList.toggle("is-hdr", !!state.captureStatus.is_hdr);
    return;
  }
  if (isTransportWindowMode()) {
    const opt = el("transport-window")?.selectedOptions?.[0];
    if (!opt || !opt.dataset.exe) {
      pill.textContent = "No window";
      pill.classList.remove("is-hdr");
      return;
    }
    if (opt.dataset.displayId === undefined || opt.dataset.displayId === "") {
      pill.textContent = "Standby";
      pill.classList.remove("is-hdr");
      return;
    }
    const winDispId = Number(opt.dataset.displayId);
    const d = state.displays.find((item) => item.id === winDispId) || state.displays[0];
    if (!d) {
      pill.textContent = "Window";
      pill.classList.remove("is-hdr");
      return;
    }
    pill.textContent = d.is_hdr
      ? `HDR · PQ · ${d.peak_nits ? `${Math.round(d.peak_nits)} nits` : "BT.2020"}`
      : "SDR · sRGB";
    pill.classList.toggle("is-hdr", d.is_hdr);
    return;
  }
  const chosenId = Number(el("transport-display").value);
  const d = state.displays.find((item) => item.id === chosenId) || state.displays[0];
  if (!d) {
    pill.textContent = "No display";
    pill.classList.remove("is-hdr");
    return;
  }
  pill.textContent = d.is_hdr
    ? `HDR · PQ · ${d.peak_nits ? `${Math.round(d.peak_nits)} nits` : "BT.2020"}`
    : "SDR · sRGB";
  pill.classList.toggle("is-hdr", d.is_hdr);
}

async function refreshLibrary() {
  const [allClips, filteredClips, allShots, filteredShots] = await Promise.all([
    invoke("list_clips", { filter: "all" }),
    state.filter === "all" ? null : invoke("list_clips", { filter: state.filter }),
    invoke("list_screenshots", { filter: "all" }),
    state.filter === "all" ? null : invoke("list_screenshots", { filter: state.filter }),
  ]);

  state.totalClips = allClips.length;
  state.totalScreenshots = allShots.length;
  el("view-count-clips").textContent = String(state.totalClips);
  el("view-count-shots").textContent = String(state.totalScreenshots);

  const activeItems = state.view === "screenshots" ? allShots : allClips;
  const hdrCount = activeItems.filter((c) => c.is_hdr).length;
  state.counts = {
    all: activeItems.length,
    hdr: hdrCount,
    sdr: activeItems.length - hdrCount,
  };
  el("count-all").textContent = String(state.counts.all);
  el("count-hdr").textContent = String(state.counts.hdr);
  el("count-sdr").textContent = String(state.counts.sdr);

  state.clips = filteredClips ?? allClips;
  state.screenshots = filteredShots ?? allShots;
  populateGameFilterAndDatalist(allClips, allShots);
  pruneMultiSelection();
  renderLibraryGrid();

  if (state.view === "clips" && state.selectedClipId !== null) {
    const stillExists = allClips.find((c) => c.id === state.selectedClipId);
    if (stillExists) {
      if (!state.renamingClip) {
        el("inspector-title").textContent = stillExists.title;
      }
      updateInspectorFavoriteAndGame(stillExists);
      updateInspectorPreview(stillExists);
      updateOutputPathDefault(stillExists);
    } else {
      closeInspector();
    }
  } else if (state.view === "screenshots" && state.selectedScreenshotId !== null) {
    const stillExists = allShots.find((s) => s.id === state.selectedScreenshotId);
    if (stillExists) {
      updateInspectorFavoriteAndGame(stillExists);
      updateScreenshotInspectorDetails(stillExists);
    } else {
      closeInspector();
    }
  }
}

function currentHotkeys() {
  return state.settingsSnapshot?.settings?.hotkeys || {};
}

function hotkeyOrDash(value) {
  const trimmed = typeof value === "string" ? value.trim() : "";
  return trimmed || "—";
}

function makeStrong(text) {
  const strong = document.createElement("strong");
  strong.textContent = text;
  return strong;
}

function renderEmptyBody(mode) {
  const body = el("empty-body");
  const hk = currentHotkeys();
  if (mode === "screenshots") {
    const full = (hk.screenshot_full || "").trim();
    const region = (hk.screenshot_region || "").trim();
    if (full && region) {
      body.replaceChildren(
        document.createTextNode("Press "),
        makeStrong(full),
        document.createTextNode(" for a full screenshot or "),
        makeStrong(region),
        document.createTextNode(" to drag a region, or use the buttons below.")
      );
    } else if (full) {
      body.replaceChildren(
        document.createTextNode("Press "),
        makeStrong(full),
        document.createTextNode(" for a full screenshot, or use the buttons below.")
      );
    } else if (region) {
      body.replaceChildren(
        document.createTextNode("Press "),
        makeStrong(region),
        document.createTextNode(" to drag a region, or use the buttons below.")
      );
    } else {
      body.textContent = "Use the buttons below to capture a full screenshot or drag a region.";
    }
    return;
  }

  const save = (hk.save_clip || "").trim();
  if (save) {
    body.replaceChildren(
      document.createTextNode("Save a replay with "),
      makeStrong(save),
      document.createTextNode(
        " while buffering, or switch to a folder that already holds bloop MKV clips."
      )
    );
  } else {
    body.textContent =
      "Save a replay while buffering, or switch to a folder that already holds bloop MKV clips.";
  }
}

function activeSourceItems() {
  return state.view === "screenshots" ? state.screenshots : state.clips;
}

function activeVisibleItems() {
  const source = activeSourceItems();
  const q = state.searchQuery.trim().toLowerCase();
  const filtered = source.filter((item) => {
    if (state.favoritesOnly && !item.favorite) return false;
    if (state.gameFilter === "__none__" && item.game) return false;
    if (
      state.gameFilter !== "all" &&
      state.gameFilter !== "__none__" &&
      item.game !== state.gameFilter
    ) {
      return false;
    }
    if (q) {
      const titleMatch = (item.title || "").toLowerCase().includes(q);
      const gameMatch = (item.game || "").toLowerCase().includes(q);
      if (!titleMatch && !gameMatch) return false;
    }
    return true;
  });

  const sorted = [...filtered];
  if (state.sortBy === "oldest") {
    sorted.sort((a, b) => a.created_at_s - b.created_at_s || a.id - b.id);
  } else if (state.sortBy === "largest") {
    sorted.sort((a, b) => itemTotalBytes(b) - itemTotalBytes(a) || b.created_at_s - a.created_at_s);
  } else if (state.sortBy === "longest" && state.view !== "screenshots") {
    sorted.sort((a, b) => (b.duration_ns || 0) - (a.duration_ns || 0) || b.created_at_s - a.created_at_s);
  } else {
    sorted.sort((a, b) => b.created_at_s - a.created_at_s || b.id - a.id);
  }
  return sorted;
}

function hasActiveLibraryFilters() {
  return (
    state.searchQuery.trim().length > 0 ||
    state.gameFilter !== "all" ||
    state.favoritesOnly
  );
}

function populateGameFilterAndDatalist(allClips = state.clips, allShots = state.screenshots) {
  const source = activeSourceItems();
  const gameCounts = new Map();
  let untaggedCount = 0;
  for (const item of source) {
    if (item.game) {
      gameCounts.set(item.game, (gameCounts.get(item.game) || 0) + 1);
    } else {
      untaggedCount += 1;
    }
  }
  const favCount = source.filter((item) => item.favorite).length;
  const favBtn = el("btn-filter-favorites");
  el("favorites-count").textContent = String(favCount);
  favBtn.classList.toggle("is-active", state.favoritesOnly);
  favBtn.setAttribute("aria-pressed", String(state.favoritesOnly));

  const select = el("library-game-filter");
  const prev = state.gameFilter;
  select.innerHTML = "";
  const allOpt = document.createElement("option");
  allOpt.value = "all";
  allOpt.textContent = `All Games (${source.length})`;
  select.appendChild(allOpt);

  const sortedGames = Array.from(gameCounts.keys()).sort((a, b) =>
    a.toLowerCase().localeCompare(b.toLowerCase())
  );
  for (const game of sortedGames) {
    const opt = document.createElement("option");
    opt.value = game;
    opt.textContent = `${game} (${gameCounts.get(game)})`;
    select.appendChild(opt);
  }
  if (untaggedCount > 0) {
    const noneOpt = document.createElement("option");
    noneOpt.value = "__none__";
    noneOpt.textContent = `Uncategorized (${untaggedCount})`;
    select.appendChild(noneOpt);
  }

  const valid =
    prev === "all" ||
    (prev === "__none__" && untaggedCount > 0) ||
    gameCounts.has(prev);
  state.gameFilter = valid ? prev : "all";
  select.value = state.gameFilter;

  const longestOpt = el("sort-option-longest");
  if (longestOpt) {
    longestOpt.hidden = state.view === "screenshots";
    longestOpt.disabled = state.view === "screenshots";
  }
  if (state.view === "screenshots" && state.sortBy === "longest") {
    state.sortBy = "newest";
    el("library-sort").value = "newest";
  }

  const datalist = el("game-names-datalist");
  if (datalist) {
    const everyGame = new Set();
    for (const c of allClips) if (c.game) everyGame.add(c.game);
    for (const s of allShots) if (s.game) everyGame.add(s.game);
    datalist.innerHTML = "";
    for (const g of Array.from(everyGame).sort((a, b) =>
      a.toLowerCase().localeCompare(b.toLowerCase())
    )) {
      const opt = document.createElement("option");
      opt.value = g;
      datalist.appendChild(opt);
    }
  }
}

function itemTotalBytes(item) {
  if (state.view === "screenshots") {
    return (item.bytes || 0) + (item.hdr_bytes || 0);
  }
  return item.bytes || 0;
}

function isMultiSelectActive() {
  return state.selectionMode || state.multiSelectedIds.size > 0;
}

function mediaNoun(count) {
  if (state.view === "screenshots") {
    return count === 1 ? "screenshot" : "screenshots";
  }
  return count === 1 ? "clip" : "clips";
}

function pruneMultiSelection() {
  const visibleIds = new Set(activeVisibleItems().map((item) => item.id));
  for (const id of Array.from(state.multiSelectedIds)) {
    if (!visibleIds.has(id)) {
      state.multiSelectedIds.delete(id);
    }
  }
  if (state.lastSelectionAnchorId !== null && !visibleIds.has(state.lastSelectionAnchorId)) {
    state.lastSelectionAnchorId = null;
  }
  if (state.multiSelectedIds.size === 0) {
    el("bulk-delete-confirm").classList.add("hidden");
  }
}

function clearMultiSelection({ render = true } = {}) {
  state.selectionMode = false;
  state.bulkGameOpen = false;
  state.multiSelectedIds.clear();
  state.lastSelectionAnchorId = null;
  el("bulk-delete-confirm").classList.add("hidden");
  el("bulk-game-popover").classList.add("hidden");
  updateSelectionBar();
  if (render) {
    renderLibraryGrid();
  }
}

function updateSelectionBar() {
  const wrap = el("library-toolbar-wrap");
  const sourceItems = activeSourceItems();
  const items = activeVisibleItems();
  if (sourceItems.length === 0) {
    wrap.classList.add("hidden");
    wrap.classList.remove("is-selecting");
    el("bulk-delete-confirm").classList.add("hidden");
    el("bulk-game-popover").classList.add("hidden");
    return;
  }

  wrap.classList.remove("hidden");
  const selecting = isMultiSelectActive();
  wrap.classList.toggle("is-selecting", selecting);

  const summaryEl = el("library-toolbar-summary");
  const btnSelectAll = el("btn-select-all");
  const btnToggleMode = el("btn-toggle-select-mode");
  const btnBulkFav = el("btn-bulk-favorite");
  const btnBulkGame = el("btn-bulk-set-game");
  const btnBulkDelete = el("btn-bulk-delete");
  const btnCancel = el("btn-selection-cancel");

  if (!selecting) {
    const totalBytes = items.reduce((sum, item) => sum + itemTotalBytes(item), 0);
    summaryEl.textContent = hasActiveLibraryFilters()
      ? `${items.length} of ${sourceItems.length} ${mediaNoun(sourceItems.length)} · ${formatBytes(totalBytes)}`
      : `${items.length} ${mediaNoun(items.length)} · ${formatBytes(totalBytes)}`;
    btnToggleMode.classList.remove("hidden");
    btnSelectAll.classList.add("hidden");
    btnBulkFav.classList.add("hidden");
    btnBulkGame.classList.add("hidden");
    btnBulkDelete.classList.add("hidden");
    btnCancel.classList.add("hidden");
    el("bulk-delete-confirm").classList.add("hidden");
    el("bulk-game-popover").classList.add("hidden");
    return;
  }

  const selectedItems = items.filter((item) => state.multiSelectedIds.has(item.id));
  const count = selectedItems.length;
  const selectedBytes = selectedItems.reduce((sum, item) => sum + itemTotalBytes(item), 0);
  const allFavorited = count > 0 && selectedItems.every((item) => item.favorite);

  summaryEl.textContent =
    count > 0
      ? `${count} ${mediaNoun(count)} selected (${formatBytes(selectedBytes)})`
      : `Select ${state.view === "screenshots" ? "screenshots" : "clips"} to organize or delete`;

  btnToggleMode.classList.add("hidden");
  btnSelectAll.classList.remove("hidden");
  btnBulkFav.classList.remove("hidden");
  btnBulkGame.classList.remove("hidden");
  btnBulkDelete.classList.remove("hidden");
  btnCancel.classList.remove("hidden");

  const allSelected = count === items.length && items.length > 0;
  btnSelectAll.textContent = allSelected ? "Deselect All" : "Select All";
  btnBulkFav.disabled = count === 0;
  btnBulkFav.textContent = allFavorited ? "☆ Unfavorite" : "★ Favorite";
  btnBulkGame.disabled = count === 0;
  btnBulkDelete.disabled = count === 0 || state.bulkDeleting;
  btnBulkDelete.textContent = count > 0 ? `Delete Selected (${count})` : "Delete Selected";

  const confirmBox = el("bulk-delete-confirm");
  if (!confirmBox.classList.contains("hidden")) {
    if (count === 0) {
      confirmBox.classList.add("hidden");
    } else {
      el("bulk-delete-confirm-title").textContent = `Remove ${count} ${mediaNoun(count)} from the library?`;
      el("btn-bulk-delete-confirm").textContent = `Confirm Delete (${count})`;
    }
  }
  if (count === 0) {
    el("bulk-game-popover").classList.add("hidden");
    state.bulkGameOpen = false;
  }
}

function openBulkDeleteConfirm() {
  const count = state.multiSelectedIds.size;
  if (count === 0 || state.bulkDeleting) return;
  el("bulk-delete-confirm-title").textContent = `Move ${count} ${mediaNoun(count)} to the Recycle Bin?`;
  el("bulk-delete-confirm-desc").textContent =
    state.view === "screenshots"
      ? "PNGs, optional HDR masters, and sidecar metadata move to the Windows Recycle Bin (recoverable)."
      : "MKV masters and sidecar metadata move to the Windows Recycle Bin (recoverable). Cached thumbnails and proxies are removed immediately.";
  el("btn-bulk-delete-confirm").textContent = `Move to Recycle Bin (${count})`;
  el("bulk-delete-confirm").classList.remove("hidden");
}

function selectRangeTo(targetId) {
  const items = activeVisibleItems();
  const targetIdx = items.findIndex((item) => item.id === targetId);
  if (targetIdx === -1) return;

  const anchorId =
    state.lastSelectionAnchorId ??
    (state.view === "screenshots" ? state.selectedScreenshotId : state.selectedClipId);
  const anchorIdx = anchorId === null ? -1 : items.findIndex((item) => item.id === anchorId);
  if (anchorIdx === -1) {
    state.multiSelectedIds.add(targetId);
    state.lastSelectionAnchorId = targetId;
    return;
  }

  const from = Math.min(anchorIdx, targetIdx);
  const to = Math.max(anchorIdx, targetIdx);
  for (let i = from; i <= to; i += 1) {
    state.multiSelectedIds.add(items[i].id);
  }
}

function toggleMultiSelectItem(id, { shiftKey = false, seedInspected = false } = {}) {
  if (seedInspected && state.multiSelectedIds.size === 0) {
    const currentSingle =
      state.view === "screenshots" ? state.selectedScreenshotId : state.selectedClipId;
    if (
      currentSingle !== null &&
      currentSingle !== id &&
      activeVisibleItems().some((item) => item.id === currentSingle)
    ) {
      state.multiSelectedIds.add(currentSingle);
      if (state.lastSelectionAnchorId === null) {
        state.lastSelectionAnchorId = currentSingle;
      }
    }
  }

  if (shiftKey) {
    selectRangeTo(id);
  } else {
    if (state.multiSelectedIds.has(id)) {
      state.multiSelectedIds.delete(id);
    } else {
      state.multiSelectedIds.add(id);
    }
    state.lastSelectionAnchorId = id;
  }

  if (state.multiSelectedIds.size > 0) {
    closeInspector({ render: false });
  }
  updateSelectionBar();
  renderLibraryGrid();
}

function handleCardClick(id, event) {
  if (event.shiftKey) {
    event.preventDefault();
    toggleMultiSelectItem(id, { shiftKey: true, seedInspected: true });
    return;
  }
  if (event.ctrlKey || event.metaKey) {
    event.preventDefault();
    toggleMultiSelectItem(id, { shiftKey: false, seedInspected: true });
    return;
  }
  if (isMultiSelectActive()) {
    toggleMultiSelectItem(id, { shiftKey: false, seedInspected: false });
    return;
  }
  state.lastSelectionAnchorId = id;
  if (state.view === "screenshots") {
    selectScreenshot(id);
  } else {
    selectClip(id);
  }
}

function createCardSelectButton(item) {
  const checked = state.multiSelectedIds.has(item.id);
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = `card-select-btn${checked ? " is-checked" : ""}`;
  btn.textContent = "✓";
  btn.setAttribute("aria-pressed", String(checked));
  btn.setAttribute("aria-label", `Select ${item.title}`);
  btn.addEventListener("click", (e) => {
    e.stopPropagation();
    toggleMultiSelectItem(item.id, { shiftKey: e.shiftKey, seedInspected: false });
  });
  return btn;
}

function createCardFavoriteButton(item) {
  const isFav = !!item.favorite;
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = `card-fav-btn${isFav ? " is-favorited" : ""}`;
  btn.textContent = isFav ? "★" : "☆";
  btn.setAttribute("aria-pressed", String(isFav));
  btn.setAttribute("aria-label", isFav ? `Remove ${item.title} from favorites` : `Favorite ${item.title}`);
  btn.addEventListener("click", async (e) => {
    e.stopPropagation();
    const nextFav = !item.favorite;
    try {
      if (state.view === "screenshots") {
        await invoke("set_screenshot_favorite", { screenshotId: item.id, favorite: nextFav });
      } else {
        await invoke("set_clip_favorite", { clipId: item.id, favorite: nextFav });
      }
      await refreshLibrary();
    } catch (err) {
      showToast("Favorite update failed", String(err), { error: true });
    }
  });
  return btn;
}

function updateInspectorFavoriteAndGame(item) {
  const isFav = !!item.favorite;
  const favBtn = el(state.view === "screenshots" ? "btn-shot-favorite" : "btn-clip-favorite");
  if (favBtn) {
    favBtn.textContent = isFav ? "★ Favorited" : "☆ Favorite";
    favBtn.classList.toggle("is-favorited", isFav);
    favBtn.setAttribute("aria-pressed", String(isFav));
  }
  const badge = el("inspector-game-badge");
  if (badge) {
    if (item.game) {
      badge.textContent = item.game;
      badge.classList.remove("is-empty");
    } else {
      badge.textContent = "No game";
      badge.classList.add("is-empty");
    }
  }
}

function openEditGameForm() {
  const item =
    state.view === "screenshots"
      ? state.screenshots.find((s) => s.id === state.selectedScreenshotId)
      : state.clips.find((c) => c.id === state.selectedClipId);
  if (!item) return;
  closeRenameClipForm();
  state.editingGame = true;
  el("inspector-game-display").classList.add("hidden");
  el("edit-game-form").classList.remove("hidden");
  const input = el("edit-game-input");
  input.value = item.game || "";

  const exeWrap = el("edit-game-exe-options");
  if (item.exe_name) {
    exeWrap.classList.remove("hidden");
    el("lbl-remember-game-alias").textContent = `Remember for ${item.exe_name}`;
    el("lbl-apply-game-all-exe").textContent = `Apply to all items from ${item.exe_name}`;
    el("chk-remember-game-alias").checked = false;
    el("chk-apply-game-all-exe").checked = false;
  } else {
    exeWrap.classList.add("hidden");
  }
  input.focus();
  input.select();
}

function closeEditGameForm() {
  state.editingGame = false;
  el("edit-game-form").classList.add("hidden");
  el("inspector-game-display").classList.remove("hidden");
}

function renderLibraryGrid() {
  const grid = el("library-grid");
  const empty = el("library-empty");
  const emptyFiltered = el("library-empty-filtered");
  grid.innerHTML = "";
  updateSelectionBar();
  grid.classList.toggle("is-selecting", isMultiSelectActive());

  const sourceItems = activeSourceItems();
  const visibleItems = activeVisibleItems();

  if (state.view === "screenshots") {
    if (sourceItems.length === 0) {
      el("empty-title").textContent = "No screenshots yet";
      renderEmptyBody("screenshots");
      empty.classList.remove("hidden");
      emptyFiltered.classList.add("hidden");
      return;
    }
    empty.classList.add("hidden");
    if (visibleItems.length === 0) {
      el("empty-filtered-title").textContent = "No screenshots match your filters";
      emptyFiltered.classList.remove("hidden");
      return;
    }
    emptyFiltered.classList.add("hidden");
    for (const shot of visibleItems) {
      const isMultiSelected = state.multiSelectedIds.has(shot.id);
      const isInspected = shot.id === state.selectedScreenshotId;
      const card = document.createElement("div");
      card.setAttribute("role", "button");
      card.tabIndex = 0;
      card.className = `clip-card${isInspected ? " is-selected" : ""}${
        isMultiSelected ? " is-multi-selected" : ""
      }`;
      card.setAttribute("aria-selected", String(isMultiSelected || isInspected));
      card.addEventListener("click", (e) => handleCardClick(shot.id, e));
      card.addEventListener("keydown", (e) => {
        if (e.target === card && (e.key === "Enter" || e.key === " ")) {
          e.preventDefault();
          handleCardClick(shot.id, e);
        }
      });

      const thumbWrap = document.createElement("div");
      thumbWrap.className = "clip-thumb-wrap";

      const img = document.createElement("img");
      img.className = "clip-thumb";
      img.src = convertFileSrc(shot.path);
      img.alt = shot.title;
      img.loading = "lazy";
      thumbWrap.appendChild(img);

      const colorBadge = document.createElement("span");
      colorBadge.className = shot.is_hdr ? "badge-hdr" : "badge-sdr";
      colorBadge.textContent = shot.is_hdr
        ? shot.peak_nits
          ? `HDR · ${Math.round(shot.peak_nits)} nits`
          : "HDR"
        : "SDR";
      thumbWrap.appendChild(colorBadge);

      const modeBadge = document.createElement("span");
      modeBadge.className = "badge-proxy is-ready";
      modeBadge.textContent = shot.is_region ? "Region" : "Full";
      thumbWrap.appendChild(modeBadge);

      const resBadge = document.createElement("span");
      resBadge.className = "badge-duration";
      resBadge.textContent = `${shot.width}×${shot.height}`;
      thumbWrap.appendChild(resBadge);

      thumbWrap.appendChild(createCardFavoriteButton(shot));
      thumbWrap.appendChild(createCardSelectButton(shot));

      const body = document.createElement("div");
      body.className = "clip-card-body";
      const title = document.createElement("div");
      title.className = "clip-title";
      title.textContent = shot.title;
      const sub = document.createElement("div");
      sub.className = "clip-sub";
      sub.innerHTML = `<span>${formatBytes(shot.bytes)}</span><span>${formatDate(
        shot.created_at_s
      )}</span>`;

      body.appendChild(title);
      body.appendChild(sub);
      if (shot.game) {
        const pill = document.createElement("span");
        pill.className = "card-game-pill";
        pill.textContent = shot.game;
        body.appendChild(pill);
      }
      card.appendChild(thumbWrap);
      card.appendChild(body);
      grid.appendChild(card);
    }
    return;
  }

  if (sourceItems.length === 0) {
    el("empty-title").textContent = "No clips indexed yet";
    renderEmptyBody("clips");
    empty.classList.remove("hidden");
    emptyFiltered.classList.add("hidden");
    return;
  }
  empty.classList.add("hidden");
  if (visibleItems.length === 0) {
    el("empty-filtered-title").textContent = "No clips match your filters";
    emptyFiltered.classList.remove("hidden");
    return;
  }
  emptyFiltered.classList.add("hidden");

  for (const clip of visibleItems) {
    const isMultiSelected = state.multiSelectedIds.has(clip.id);
    const isInspected = clip.id === state.selectedClipId;
    const card = document.createElement("div");
    card.setAttribute("role", "button");
    card.tabIndex = 0;
    card.className = `clip-card${isInspected ? " is-selected" : ""}${
      isMultiSelected ? " is-multi-selected" : ""
    }`;
    card.setAttribute("aria-selected", String(isMultiSelected || isInspected));
    card.addEventListener("click", (e) => handleCardClick(clip.id, e));
    card.addEventListener("keydown", (e) => {
      if (e.target === card && (e.key === "Enter" || e.key === " ")) {
        e.preventDefault();
        handleCardClick(clip.id, e);
      }
    });

    const thumbWrap = document.createElement("div");
    thumbWrap.className = "clip-thumb-wrap";

    if (clip.poster_path) {
      const img = document.createElement("img");
      img.className = "clip-thumb";
      img.src = convertFileSrc(clip.poster_path);
      img.alt = clip.title;
      img.loading = "lazy";
      thumbWrap.appendChild(img);
    } else {
      const ph = document.createElement("div");
      ph.className = "clip-thumb-placeholder";
      ph.textContent = "Generating poster…";
      thumbWrap.appendChild(ph);
    }

    const colorBadge = document.createElement("span");
    colorBadge.className = clip.is_hdr ? "badge-hdr" : "badge-sdr";
    colorBadge.textContent = clip.is_hdr
      ? clip.peak_nits
        ? `HDR · ${Math.round(clip.peak_nits)} nits`
        : "HDR"
      : "SDR";
    thumbWrap.appendChild(colorBadge);

    const proxyBadge = document.createElement("span");
    proxyBadge.className = `badge-proxy ${
      clip.proxy_status === "ready"
        ? "is-ready"
        : clip.proxy_status === "failed"
          ? "is-failed"
          : ""
    }`;
    proxyBadge.textContent =
      clip.proxy_status === "ready"
        ? "Proxy Ready"
        : clip.proxy_status === "failed"
          ? "Proxy Failed"
          : "Preparing";
    thumbWrap.appendChild(proxyBadge);

    const durBadge = document.createElement("span");
    durBadge.className = "badge-duration";
    durBadge.textContent = formatDuration(clip.duration_ns);
    thumbWrap.appendChild(durBadge);

    thumbWrap.appendChild(createCardFavoriteButton(clip));
    thumbWrap.appendChild(createCardSelectButton(clip));

    const body = document.createElement("div");
    body.className = "clip-card-body";
    const title = document.createElement("div");
    title.className = "clip-title";
    title.textContent = clip.title;
    const sub = document.createElement("div");
    sub.className = "clip-sub";
    sub.innerHTML = `<span>${formatBytes(clip.bytes)}</span><span>${formatDate(
      clip.created_at_s
    )}</span>`;

    body.appendChild(title);
    body.appendChild(sub);
    if (clip.game) {
      const pill = document.createElement("span");
      pill.className = "card-game-pill";
      pill.textContent = clip.game;
      body.appendChild(pill);
    }
    card.appendChild(thumbWrap);
    card.appendChild(body);
    grid.appendChild(card);
  }
}

async function selectClip(clipId) {
  clearMultiSelection({ render: false });
  state.selectedClipId = clipId;
  state.selectedScreenshotId = null;
  state.selectedProbe = null;
  state.outputEditedManually = false;
  closeRenameClipForm();
  el("delete-confirm").classList.add("hidden");
  el("clip-inspector").classList.remove("hidden");
  el("screenshot-inspector").classList.add("hidden");
  renderLibraryGrid();

  const clip = state.clips.find((c) => c.id === clipId);
  if (!clip) return;

  setInspectorVisible(true);
  const titleEl = el("inspector-title");
  titleEl.textContent = clip.title;
  titleEl.classList.add("is-renamable");
  titleEl.dataset.tooltip = "Double-click or press F2 to rename this master MKV clip.";
  el("inspector-meta").textContent = `${clip.is_hdr ? "HDR PQ BT.2020" : "SDR BT.709"} · ${formatBytes(
    clip.bytes
  )}`;
  el("tonemap-sdr-white").value = String(Math.round(clip.sdr_white_nits || 203));
  el("yt-passthrough-hdr").checked = !!clip.is_hdr;

  closeEditGameForm();
  updateInspectorFavoriteAndGame(clip);
  updateInspectorPreview(clip);
  updateOutputPathDefault(clip);
  updatePresetVisibility(clip);
  initTrimBounds(clip.duration_ns > 0 ? clip.duration_ns / 1e9 : 1);
  loadClipWaveform(clip.id);

  // Trigger async proxy generation if needed and probe media stems.
  invoke("ensure_proxy", { clipId: clip.id }).catch((e) => console.error(e));
  try {
    const probe = await invoke("probe_clip", { clipId: clip.id });
    if (state.selectedClipId !== clip.id) return;
    state.selectedProbe = probe;
    if (probe.duration_s > 0.1) {
      initTrimBounds(probe.duration_s);
    }
    el("inspector-meta").textContent = `${probe.width}×${probe.height} · ${probe.video_codec.toUpperCase()} · ${
      probe.is_hdr ? "HDR PQ" : "SDR"
    } · ${formatDuration(0, probe.duration_s)} · ${probe.audio_streams} audio`;
    renderStemSliders(probe.audio_stream_titles || []);
  } catch (err) {
    el("inspector-meta").textContent = `Probe failed: ${err}`;
    renderStemSliders([]);
  }

  await refreshDiscordFit();
}

function selectScreenshot(shotId) {
  const shot = state.screenshots.find((s) => s.id === shotId);
  if (!shot) return;
  clearMultiSelection({ render: false });
  state.selectedScreenshotId = shotId;
  state.selectedClipId = null;
  state.selectedProbe = null;
  closeRenameClipForm();
  const video = el("preview-video");
  video.pause();
  video.removeAttribute("src");

  el("clip-inspector").classList.add("hidden");
  el("screenshot-inspector").classList.remove("hidden");
  el("shot-delete-confirm").classList.add("hidden");
  setInspectorVisible(true);

  const titleEl = el("inspector-title");
  titleEl.textContent = shot.title;
  titleEl.classList.remove("is-renamable");
  delete titleEl.dataset.tooltip;
  el("inspector-meta").textContent = `${shot.width}×${shot.height} · ${
    shot.is_hdr ? "HDR + sRGB PNG" : "SDR sRGB PNG"
  } · ${shot.is_region ? "Region" : "Full Display"}`;
  el("shot-preview-img").src = convertFileSrc(shot.path);
  closeEditGameForm();
  updateInspectorFavoriteAndGame(shot);
  updateScreenshotInspectorDetails(shot);

  renderLibraryGrid();
}

function updateScreenshotInspectorDetails(shot) {
  el("btn-shot-reveal-hdr").classList.toggle("hidden", !shot.hdr_master_path);

  const details = el("shot-details");
  details.innerHTML = "";
  const addRow = (k, v) => {
    const row = document.createElement("div");
    row.className = "shot-detail-row";
    const left = document.createElement("span");
    left.textContent = k;
    const right = document.createElement("span");
    right.textContent = v;
    row.appendChild(left);
    row.appendChild(right);
    details.appendChild(row);
  };
  addRow("Resolution", `${shot.width} × ${shot.height} px`);
  addRow("Capture", shot.is_region ? "Region selection" : "Full display");
  addRow(
    "Colour",
    shot.is_hdr
      ? `HDR PQ (${shot.peak_nits ? `${Math.round(shot.peak_nits)} nits` : "BT.2020"})`
      : "SDR sRGB (BT.709)"
  );
  addRow("SDR PNG", formatBytes(shot.bytes));
  if (shot.hdr_master_path) {
    addRow("HDR 16-bit PNG", formatBytes(shot.hdr_bytes || 0));
  }
  addRow("Saved", formatDate(shot.created_at_s));
}

function loadSavedInspectorWidth() {
  try {
    const raw = window.localStorage.getItem(INSPECTOR_WIDTH_STORAGE_KEY);
    if (!raw) return INSPECTOR_DEFAULT_WIDTH;
    const parsed = Number(raw);
    if (Number.isFinite(parsed) && parsed > 0) {
      return Math.round(parsed);
    }
  } catch {
    // Ignore storage access errors in restricted webview contexts.
  }
  return INSPECTOR_DEFAULT_WIDTH;
}

function saveInspectorWidth(px) {
  try {
    window.localStorage.setItem(INSPECTOR_WIDTH_STORAGE_KEY, String(Math.round(px)));
  } catch {
    // Ignore storage access errors.
  }
}

function getInspectorWidthBounds() {
  const workspaceWidth = document.querySelector(".workspace")?.clientWidth || window.innerWidth;
  const max = Math.max(
    INSPECTOR_MIN_WIDTH,
    Math.min(Math.round(workspaceWidth * 0.78), workspaceWidth - LIBRARY_MIN_WIDTH)
  );
  return { min: INSPECTOR_MIN_WIDTH, max, workspaceWidth };
}

function getExpandedInspectorWidth() {
  const { min, max, workspaceWidth } = getInspectorWidthBounds();
  return Math.max(min, Math.min(Math.round(workspaceWidth * 0.72), max));
}

function updateExpandInspectorButton() {
  const btn = el("btn-expand-inspector");
  if (!btn) return;
  const expanded = state.inspectorExpanded;
  btn.textContent = expanded ? "⤡" : "⤢";
  btn.setAttribute("aria-pressed", String(expanded));
  btn.setAttribute("aria-label", expanded ? "Restore inspector panel width" : "Expand inspector panel");
  btn.dataset.tooltip = expanded
    ? "Restore preview & export panel to your saved width."
    : "Toggle wider preview & export panel.";
}

function applyInspectorWidth(px, { persist = false, updateStored = true } = {}) {
  const pane = el("inspector-pane");
  const resizer = el("inspector-resizer");
  const { min, max } = getInspectorWidthBounds();
  const clamped = Math.round(Math.max(min, Math.min(px, max)));
  if (pane) {
    pane.style.width = `${clamped}px`;
  }
  if (resizer) {
    resizer.setAttribute("aria-valuemin", String(min));
    resizer.setAttribute("aria-valuemax", String(max));
    resizer.setAttribute("aria-valuenow", String(clamped));
  }
  if (updateStored) {
    state.inspectorWidthPx = clamped;
  }
  if (persist) {
    saveInspectorWidth(clamped);
  }
  return clamped;
}

function setInspectorVisible(visible) {
  const pane = el("inspector-pane");
  const resizer = el("inspector-resizer");
  if (pane) pane.classList.toggle("hidden", !visible);
  if (resizer) resizer.classList.toggle("hidden", !visible);
  if (visible) {
    const targetWidth = state.inspectorExpanded
      ? getExpandedInspectorWidth()
      : state.inspectorWidthPx;
    applyInspectorWidth(targetWidth, { persist: false, updateStored: false });
    updateExpandInspectorButton();
  }
}

function setupInspectorResizer() {
  const pane = el("inspector-pane");
  const resizer = el("inspector-resizer");
  const expandBtn = el("btn-expand-inspector");
  if (!pane || !resizer) return;

  state.inspectorWidthPx = loadSavedInspectorWidth();
  applyInspectorWidth(state.inspectorWidthPx, { persist: false, updateStored: true });
  updateExpandInspectorButton();

  let dragging = false;
  let activePointerId = null;
  let startX = 0;
  let startWidth = state.inspectorWidthPx;

  const endDrag = (pointerId) => {
    if (!dragging) return;
    dragging = false;
    resizer.classList.remove("is-resizing");
    document.body.classList.remove("is-resizing-inspector");
    if (pointerId !== null && pointerId !== undefined) {
      try {
        if (resizer.hasPointerCapture(pointerId)) {
          resizer.releasePointerCapture(pointerId);
        }
      } catch {
        // Ignore capture release errors if pointer is already gone.
      }
    }
    activePointerId = null;
    saveInspectorWidth(state.inspectorWidthPx);
  };

  resizer.addEventListener("pointerdown", (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    dragging = true;
    activePointerId = e.pointerId;
    startX = e.clientX;
    startWidth = pane.getBoundingClientRect().width;
    resizer.classList.add("is-resizing");
    document.body.classList.add("is-resizing-inspector");
    try {
      resizer.setPointerCapture(e.pointerId);
    } catch {
      // Ignore capture errors.
    }
  });

  resizer.addEventListener("pointermove", (e) => {
    if (!dragging || e.pointerId !== activePointerId) return;
    const next = startWidth + (startX - e.clientX);
    if (state.inspectorExpanded) {
      state.inspectorExpanded = false;
      updateExpandInspectorButton();
    }
    applyInspectorWidth(next, { persist: false, updateStored: true });
  });

  resizer.addEventListener("pointerup", (e) => {
    if (e.pointerId === activePointerId) {
      endDrag(e.pointerId);
    }
  });

  resizer.addEventListener("pointercancel", (e) => {
    if (e.pointerId === activePointerId) {
      endDrag(e.pointerId);
    }
  });

  resizer.addEventListener("dblclick", () => {
    state.inspectorExpanded = false;
    updateExpandInspectorButton();
    applyInspectorWidth(INSPECTOR_DEFAULT_WIDTH, { persist: true, updateStored: true });
  });

  resizer.addEventListener("keydown", (e) => {
    const step = e.shiftKey ? 64 : 24;
    if (e.key === "ArrowLeft") {
      e.preventDefault();
      state.inspectorExpanded = false;
      updateExpandInspectorButton();
      applyInspectorWidth(pane.getBoundingClientRect().width + step, {
        persist: true,
        updateStored: true,
      });
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      state.inspectorExpanded = false;
      updateExpandInspectorButton();
      applyInspectorWidth(pane.getBoundingClientRect().width - step, {
        persist: true,
        updateStored: true,
      });
    } else if (e.key === "Home") {
      e.preventDefault();
      state.inspectorExpanded = false;
      updateExpandInspectorButton();
      applyInspectorWidth(INSPECTOR_DEFAULT_WIDTH, { persist: true, updateStored: true });
    }
  });

  if (expandBtn) {
    expandBtn.addEventListener("click", () => {
      state.inspectorExpanded = !state.inspectorExpanded;
      const targetWidth = state.inspectorExpanded
        ? getExpandedInspectorWidth()
        : state.inspectorWidthPx;
      applyInspectorWidth(targetWidth, { persist: false, updateStored: false });
      updateExpandInspectorButton();
    });
  }

  window.addEventListener("resize", () => {
    if (pane.classList.contains("hidden")) return;
    const targetWidth = state.inspectorExpanded
      ? getExpandedInspectorWidth()
      : state.inspectorWidthPx;
    applyInspectorWidth(targetWidth, { persist: false, updateStored: false });
  });
}

function closeInspector({ render = true } = {}) {
  closeRenameClipForm();
  closeEditGameForm();
  state.selectedClipId = null;
  state.selectedScreenshotId = null;
  state.selectedProbe = null;
  const video = el("preview-video");
  video.pause();
  video.removeAttribute("src");
  video.load();
  setInspectorVisible(false);
  if (render) {
    renderLibraryGrid();
  }
}

function openRenameClipForm() {
  if (state.view !== "clips" || state.selectedClipId === null) return;
  const clip = state.clips.find((c) => c.id === state.selectedClipId);
  if (!clip) return;

  state.renamingClip = true;
  state.renameSubmitting = false;
  el("delete-confirm").classList.add("hidden");
  el("inspector-title").classList.add("hidden");
  el("rename-clip-form").classList.remove("hidden");

  const errEl = el("rename-clip-error");
  errEl.textContent = "";
  errEl.classList.add("hidden");

  const input = el("rename-clip-input");
  input.disabled = false;
  input.value = clip.title;
  el("btn-rename-save").disabled = false;
  el("btn-rename-save").textContent = "Save";
  input.focus();
  input.select();
}

function closeRenameClipForm() {
  state.renamingClip = false;
  state.renameSubmitting = false;
  el("rename-clip-form").classList.add("hidden");
  el("inspector-title").classList.remove("hidden");
  const errEl = el("rename-clip-error");
  errEl.textContent = "";
  errEl.classList.add("hidden");
  el("rename-clip-input").disabled = false;
  const saveBtn = el("btn-rename-save");
  saveBtn.disabled = false;
  saveBtn.textContent = "Save";
}

async function submitRenameClip() {
  if (state.renameSubmitting || state.view !== "clips" || state.selectedClipId === null) {
    return;
  }
  const clip = state.clips.find((c) => c.id === state.selectedClipId);
  if (!clip) {
    closeRenameClipForm();
    return;
  }

  const input = el("rename-clip-input");
  const errEl = el("rename-clip-error");
  const raw = input.value.trim();
  if (!raw) {
    errEl.textContent = "Clip name cannot be empty.";
    errEl.classList.remove("hidden");
    input.focus();
    return;
  }
  if (raw === clip.title) {
    closeRenameClipForm();
    return;
  }

  state.renameSubmitting = true;
  input.disabled = true;
  const saveBtn = el("btn-rename-save");
  saveBtn.disabled = true;
  saveBtn.textContent = "Saving…";
  errEl.classList.add("hidden");

  try {
    const updated = await invoke("rename_clip", {
      clipId: state.selectedClipId,
      newName: raw,
    });
    const idx = state.clips.findIndex((c) => c.id === updated.id);
    if (idx !== -1) {
      state.clips[idx] = updated;
    }
    closeRenameClipForm();
    el("inspector-title").textContent = updated.title;
    updateOutputPathDefault(updated);
    await refreshLibrary();
    showToast("Clip renamed", `${updated.title}.mkv`);
  } catch (err) {
    state.renameSubmitting = false;
    input.disabled = false;
    saveBtn.disabled = false;
    saveBtn.textContent = "Save";
    errEl.textContent = String(err);
    errEl.classList.remove("hidden");
    input.focus();
  }
}

function updateInspectorPreview(clip) {
  const poster = el("preview-poster");
  const video = el("preview-video");
  const overlay = el("preview-overlay");
  const spinner = el("preview-spinner");
  const statusText = el("preview-status-text");
  const caption = el("preview-caption");

  if (clip.proxy_status === "ready" && clip.proxy_path) {
    const src = convertFileSrc(clip.proxy_path);
    if (video.dataset.proxySrc !== src) {
      video.src = src;
      video.dataset.proxySrc = src;
    }
    video.classList.remove("hidden");
    poster.classList.add("hidden");
    overlay.classList.add("hidden");
    caption.textContent = "720p SDR preview proxy — original MKV master is untouched.";
  } else {
    video.pause();
    video.classList.add("hidden");
    delete video.dataset.proxySrc;
    if (clip.poster_path) {
      poster.src = convertFileSrc(clip.poster_path);
      poster.classList.remove("hidden");
    } else {
      poster.classList.add("hidden");
    }
    overlay.classList.remove("hidden");
    if (clip.proxy_status === "failed") {
      spinner.classList.add("hidden");
      statusText.textContent = "Proxy generation failed (master can still be exported).";
    } else if (state.captureStatus && state.captureStatus.state !== "idle" && !state.allowWhileBuffering) {
      spinner.classList.add("hidden");
      statusText.textContent = "Proxy paused while capture buffer is active.";
    } else {
      spinner.classList.remove("hidden");
      const proxyJob = state.jobs.find(
        (j) => j.clip_id === clip.id && j.kind === "proxy" && j.status === "running"
      );
      if (proxyJob?.progress) {
        const pct = Math.round(proxyJob.progress.percent);
        const eta = formatEta(proxyJob.progress.eta_seconds);
        statusText.textContent = eta
          ? `Generating 720p SDR preview… ${pct}% · ${eta} left`
          : `Generating 720p SDR preview… ${pct}%`;
      } else {
        statusText.textContent = "Generating 720p SDR preview…";
      }
    }
    caption.textContent = "You can export immediately while the preview proxy builds.";
  }
}

function renderStemSliders(titles) {
  const section = el("audio-section");
  const container = el("stem-sliders");
  container.innerHTML = "";
  if (!titles || titles.length === 0) {
    section.classList.add("hidden");
    return;
  }
  section.classList.remove("hidden");
  titles.forEach((title, idx) => {
    const row = document.createElement("div");
    row.className = "stem-row";

    const name = document.createElement("span");
    name.className = "stem-name";
    name.textContent = title || `Track ${idx + 1}`;
    name.title = name.textContent;

    const slider = document.createElement("input");
    slider.type = "range";
    slider.min = "0";
    slider.max = "200";
    slider.step = "5";
    slider.value = "100";
    slider.dataset.stemIndex = String(idx);
    slider.setAttribute("data-tooltip", `Adjust gain for "${name.textContent}" in the exported MP4.`);

    const val = document.createElement("span");
    val.className = "stem-val";
    val.textContent = "100%";

    slider.addEventListener("input", () => {
      val.textContent = `${slider.value}%`;
    });

    row.appendChild(name);
    row.appendChild(slider);
    row.appendChild(val);
    container.appendChild(row);
  });
}

function updateOutputPathDefault(clip) {
  if (state.outputEditedManually) return;
  const s = state.settingsSnapshot?.settings;
  const destMap = s?.exports?.destinations;
  const dirOverride =
    state.preset === "discord"
      ? destMap?.discord_dir
      : state.preset === "youtube"
        ? destMap?.youtube_dir
        : state.preset === "tiktok"
          ? destMap?.tiktok_dir
          : destMap?.custom_dir;
  const basePath = defaultExportPathFor(clip.path, state.preset);
  const resolvedDir =
    dirOverride && String(dirOverride).trim()
      ? String(dirOverride).trim()
      : state.cleanClipFolder && state.defaultExportsDir
        ? state.defaultExportsDir
        : null;
  if (resolvedDir) {
    const cleanDir = resolvedDir.replace(/[\\/]+$/, "");
    const normalized = basePath.replace(/\//g, "\\");
    const file = normalized.slice(normalized.lastIndexOf("\\") + 1);
    el("export-output-path").value = `${cleanDir}\\${file}`;
  } else {
    el("export-output-path").value = basePath;
  }
}

function updatePresetVisibility(clip) {
  const captions = {
    discord: "Discord · up to 1080p · SDR BT.709 · sized strictly within your upload limit.",
    youtube: "YouTube · source resolution · preserves HEVC HDR when valid, or exports high-quality SDR.",
    tiktok: "TikTok · 1080×1920 vertical · SDR BT.709 · centre-crop keeps resolution, blurred bars keep edges.",
    custom: "Custom · choose target resolution, bitrate, and HDR passthrough.",
  };
  el("preset-caption").textContent = captions[state.preset];

  el("panel-discord").classList.toggle("hidden", state.preset !== "discord");
  el("panel-youtube").classList.toggle("hidden", state.preset !== "youtube");
  el("panel-tiktok").classList.toggle("hidden", state.preset !== "tiktok");
  el("panel-custom").classList.toggle("hidden", state.preset !== "custom");

  const isHdr = clip ? clip.is_hdr : false;
  const passthrough =
    (state.preset === "youtube" && el("yt-passthrough-hdr").checked) ||
    (state.preset === "custom" && el("custom-hdr-passthrough").checked);
  el("tonemap-section").classList.toggle("hidden", !isHdr || passthrough);
}

function currentDiscordPlanPayload() {
  const mode = el("discord-plan").value;
  if (mode === "custom") {
    const mib = Math.max(1, Number(el("discord-custom-mib").value) || 25);
    return { custom: mib * 1024 * 1024 };
  }
  return mode;
}

async function refreshDiscordFit() {
  if (state.preset !== "discord" || state.selectedClipId === null) {
    el("btn-run-export").disabled = state.selectedClipId === null;
    return;
  }

  const mode = el("discord-plan").value;
  el("discord-custom-cap-row").classList.toggle("hidden", mode !== "custom");

  try {
    const fit = await invoke("compute_discord_fit", {
      clipId: state.selectedClipId,
      plan: currentDiscordPlanPayload(),
      audioBps: null,
      customCaps: null,
      range: activeTrimRangePayload(),
    });
    state.lastFitEstimate = fit;
    el("fit-native").textContent = `${fit.native_fit_s.toFixed(1)}s`;
    el("fit-step").textContent = `${fit.step_down_fit_s.toFixed(1)}s`;
    el("fit-floor").textContent = `${fit.floor_fit_s.toFixed(1)}s`;

    const warning = el("fit-warning");
    const warningText = el("fit-warning-text");
    const summary = el("fit-summary");
    if (fit.fits_whole_clip) {
      warning.classList.add("hidden");
      summary.textContent = `Fits ${fit.clip_duration_s.toFixed(
        1
      )}s selection at ${fit.recommended_height}p · ${(fit.recommended_video_bps / 1e6).toFixed(2)} Mbps.`;
      el("btn-run-export").disabled = false;
    } else {
      warning.classList.remove("hidden");
      warningText.textContent = `Selected window is ${fit.clip_duration_s.toFixed(
        1
      )}s, exceeding the plan limit (max ${fit.floor_fit_s.toFixed(
        1
      )}s at the 1.2 Mbps floor). Slide the In/Out handles or snap the window to fit.`;
      summary.textContent = "Export blocked so bloop never silently degrades video below the quality floor.";
      el("btn-run-export").disabled = true;
    }
  } catch (err) {
    el("fit-summary").textContent = `Fit estimate unavailable: ${err}`;
  }
}

async function refreshJobs() {
  const jobs = await invoke("list_jobs");
  applyJobsSnapshot(jobs);
}

function applyJobsSnapshot(jobs) {
  state.jobs = jobs;
  const activeCount = jobs.filter(
    (j) => j.status === "queued" || j.status === "paused_for_buffer" || j.status === "running"
  ).length;
  const badge = el("queue-badge");
  badge.textContent = String(activeCount);
  badge.classList.toggle("is-active", activeCount > 0);

  const runningJob = jobs.find((j) => j.status === "running");
  const etaInline = el("queue-eta-inline");
  if (runningJob) {
    if (runningJob.progress) {
      const pct = Math.round(runningJob.progress.percent);
      const eta = formatEta(runningJob.progress.eta_seconds);
      etaInline.textContent = eta ? `${pct}% · ${eta}` : `${pct}%`;
    } else {
      etaInline.textContent = "Starting…";
    }
    etaInline.classList.remove("hidden");
  } else {
    etaInline.textContent = "";
    etaInline.classList.add("hidden");
  }

  const list = el("queue-list");
  list.innerHTML = "";
  if (jobs.length === 0) {
    const empty = document.createElement("p");
    empty.className = "setting-caption";
    empty.textContent = "No export or proxy jobs yet.";
    list.appendChild(empty);
  } else {
    for (const job of jobs) {
      const item = document.createElement("div");
      item.className = "queue-item";

      const top = document.createElement("div");
      top.className = "queue-item-top";

      const title = document.createElement("span");
      title.className = "queue-item-title";
      title.textContent = `${job.clip_title} · ${job.label}`;

      const status = document.createElement("span");
      const statusClass =
        job.status === "running"
          ? "is-running"
          : job.status === "paused_for_buffer"
            ? "is-paused"
            : job.status === "done"
              ? "is-done"
              : job.status === "failed"
                ? "is-failed"
                : "";
      status.className = `queue-status ${statusClass}`;
      if (job.status === "running") {
        if (job.progress) {
          const pct = Math.round(job.progress.percent);
          const eta = formatEta(job.progress.eta_seconds);
          status.textContent = eta ? `running · ${pct}% · ${eta} left` : `running · ${pct}%`;
        } else {
          status.textContent = "running · starting…";
        }
      } else {
        status.textContent = job.status.replace(/_/g, " ");
      }

      top.appendChild(title);
      if (job.status === "done" && job.used_gpu !== null && job.used_gpu !== undefined) {
        const accelBadge = document.createElement("span");
        accelBadge.className = `queue-accel-badge ${job.used_gpu ? "is-gpu" : "is-cpu"}`;
        if (job.used_gpu) {
          accelBadge.textContent = "GPU";
          accelBadge.title = "Accelerated with GPU (Vulkan libplacebo / hardware H.264).";
        } else if (job.fallback_reason) {
          accelBadge.textContent = "CPU fallback";
          accelBadge.title = `Fell back to CPU: ${job.fallback_reason}`;
        } else {
          accelBadge.textContent = "CPU";
          accelBadge.title = "Rendered on CPU.";
        }
        top.appendChild(accelBadge);
      }
      top.appendChild(status);
      item.appendChild(top);

      if (job.status === "running") {
        const progressRow = document.createElement("div");
        progressRow.className = "queue-progress-row";

        const track = document.createElement("div");
        track.className = "queue-progress-track";
        const fill = document.createElement("div");
        if (job.progress) {
          fill.className = "queue-progress-fill";
          fill.style.width = `${Math.max(0, Math.min(100, job.progress.percent)).toFixed(1)}%`;
        } else {
          fill.className = "queue-progress-fill is-indeterminate";
        }
        track.appendChild(fill);
        progressRow.appendChild(track);

        if (job.progress?.speed && Number.isFinite(job.progress.speed) && job.progress.speed > 0) {
          const spd = document.createElement("span");
          spd.className = "queue-speed";
          spd.textContent = `${job.progress.speed.toFixed(1)}x`;
          progressRow.appendChild(spd);
        }

        item.appendChild(progressRow);
      }

      const sub = document.createElement("div");
      sub.className = "queue-item-sub";
      sub.textContent = job.error ? `Error: ${job.error}` : job.output_path;

      item.appendChild(sub);

      if (job.kind === "export" && job.status === "done" && job.output_path) {
        const actions = document.createElement("div");
        actions.className = "queue-item-actions";

        const copyBtn = document.createElement("button");
        copyBtn.type = "button";
        copyBtn.className = "btn btn-secondary btn-xs";
        copyBtn.textContent = "Copy File";
        copyBtn.addEventListener("click", async () => {
          try {
            await invoke("copy_file_to_clipboard", { path: job.output_path });
            copyBtn.textContent = "Copied!";
            showToast("Copied to clipboard", "Ready to paste with Ctrl+V into Discord, Telegram, or Explorer.");
            setTimeout(() => {
              copyBtn.textContent = "Copy File";
            }, 1600);
          } catch (err) {
            showToast("Copy failed", String(err), { error: true });
          }
        });

        const revealBtn = document.createElement("button");
        revealBtn.type = "button";
        revealBtn.className = "btn btn-ghost btn-xs";
        revealBtn.textContent = "Show in Folder";
        revealBtn.addEventListener("click", () => {
          invoke("reveal_in_explorer", { path: job.output_path }).catch((err) => {
            showToast("Reveal failed", String(err), { error: true });
          });
        });

        actions.appendChild(copyBtn);
        actions.appendChild(revealBtn);
        item.appendChild(actions);
      }

      list.appendChild(item);
    }
  }

  if (state.selectedClipId !== null) {
    const clip = state.clips.find((c) => c.id === state.selectedClipId);
    if (clip && clip.proxy_status !== "ready") {
      closeEditGameForm();
  updateInspectorFavoriteAndGame(clip);
  updateInspectorPreview(clip);
    }
  }
}

function applyCaptureStatus(status) {
  state.captureStatus = status;
  const pill = el("capture-state-pill");
  pill.className = "state-pill";
  if (status.state === "buffering") {
    pill.classList.add("is-buffering");
    pill.textContent = "Buffering";
  } else if (status.state === "recording") {
    pill.classList.add("is-recording");
    pill.textContent = "Recording";
  } else if (status.state === "waiting_for_window") {
    pill.classList.add("is-waiting");
    pill.textContent = status.waiting_exe ? `Waiting: ${status.waiting_exe}` : "Waiting for window";
  } else if (status.state === "failed") {
    pill.classList.add("is-failed");
    pill.textContent = "Error";
  } else {
    pill.classList.add("is-idle");
    pill.textContent = "Idle";
  }

  const buffering = status.state === "buffering" || status.state === "recording";
  const waiting = status.state === "waiting_for_window";
  const active = buffering || waiting;
  const bufferLabel = waiting ? "Stop Waiting" : buffering ? "Stop Buffer" : "Start Buffer";
  el("btn-toggle-buffer").textContent = bufferLabel;
  el("btn-empty-buffer").textContent = bufferLabel;
  el("btn-save-clip").disabled = !buffering;
  el("btn-toggle-rec").disabled = !buffering;
  const recKey = hotkeyOrDash(currentHotkeys().toggle_recording);
  el("btn-toggle-rec").textContent =
    status.state === "recording" ? `Finish Rec (${recKey})` : `Record (${recKey})`;
  el("transport-display").disabled = active;
  if (el("btn-transport-mode-display")) el("btn-transport-mode-display").disabled = active;
  if (el("btn-transport-mode-window")) el("btn-transport-mode-window").disabled = active;
  if (el("transport-window")) el("transport-window").disabled = active;
  if (el("btn-transport-window-refresh")) el("btn-transport-window-refresh").disabled = active;
  if (active && state.displays.some((d) => d.id === status.display_id)) {
    el("transport-display").value = String(status.display_id);
  }
  el("transport-replay-s").disabled = active;
  el("transport-audio-system").disabled = active;
  el("transport-audio-mic").disabled = active;

  const micPill = el("btn-transport-mic-mute");
  if (micPill) {
    const showMic = buffering && !!status.audio_mic;
    micPill.classList.toggle("hidden", !showMic);
    if (showMic) {
      const mode = status.mic_control_mode || "open_mic";
      const muted = !!status.mic_muted;
      micPill.classList.remove("is-muted", "is-ptt-idle");
      micPill.setAttribute("aria-pressed", String(muted));
      if (mode === "push_to_talk") {
        if (muted) {
          micPill.classList.add("is-ptt-idle");
          micPill.textContent = "PTT Idle";
        } else {
          micPill.textContent = "PTT Live";
        }
      } else if (mode === "push_to_mute") {
        if (muted) {
          micPill.classList.add("is-muted");
          micPill.textContent = "PTM Muted";
        } else {
          micPill.textContent = "Mic Live";
        }
      } else if (muted) {
        micPill.classList.add("is-muted");
        micPill.textContent = "Mic Muted";
      } else {
        micPill.textContent = "Mic Live";
      }
    }
  }

  const healthPill = el("transport-health-pill");
  healthPill.className = "health-pill";
  if (status.health === "all_black") {
    healthPill.classList.add("is-bad");
    healthPill.textContent = "Health: All Black (check borderless)";
  } else if (status.health === "frozen") {
    healthPill.classList.add("is-bad");
    healthPill.textContent = "Health: Frozen (>15s)";
  } else {
    healthPill.classList.add("is-ok");
    healthPill.textContent = "Health: OK";
  }

  const counters = el("transport-counters");
  if (status.error) {
    counters.textContent = status.error;
  } else if (waiting) {
    counters.textContent = status.waiting_exe
      ? `Waiting for ${status.waiting_exe}… (0% GPU/disk)`
      : "Waiting for window…";
  } else if (buffering) {
    const dropped = status.dropped_cap + status.dropped_stall;
    counters.textContent = `${status.encoder || "hw"} · cap ${status.captured} · enc ${status.delivered} · drop ${dropped}`;
  } else {
    counters.textContent = "Ready";
  }

  updateTransportColorPill();
  updateLivePreviewPanelStatus(status);
  if (status.error) {
    showStateBanner("Capture", status.error, true);
  } else if (status.health === "all_black") {
    showStateBanner(
      "Capture Health",
      "Frames appear completely black. Switch your game to Borderless Windowed mode.",
      true
    );
  } else if (status.health === "frozen") {
    showStateBanner(
      "Capture Health",
      "Capture surface has stayed byte-identical for over 15s (paused menu, DRM, or stalled compositor).",
      false
    );
  }
  if (state.selectedClipId !== null) {
    const clip = state.clips.find((c) => c.id === state.selectedClipId);
    if (clip) updateInspectorPreview(clip);
  }
}

function showStateBanner(title, message, isError = false) {
  const banner = el("state-banner");
  const text = el("state-banner-text");
  text.textContent = title ? `${title}: ${message}` : message;
  banner.classList.toggle("is-error", !!isError);
  banner.classList.remove("hidden");
}

function hideStateBanner() {
  el("state-banner").classList.add("hidden");
}

function updateLivePreviewPanelStatus(status) {
  const active = status && (status.state === "buffering" || status.state === "recording");
  el("btn-peek-buffer").disabled = !active;
  const colorEl = el("live-preview-color");
  colorEl.textContent = status ? status.color_label : "Idle";
  colorEl.classList.toggle("is-hdr", !!(status && status.is_hdr));
  el("live-preview-encoder").textContent = status?.encoder
    ? `Encoder: ${status.encoder}`
    : "Encoder: —";
  if (active) {
    el("live-preview-counters").textContent =
      `Captured ${status.captured} · Delivered ${status.delivered} · Cap drop ${status.dropped_cap} · Stall drop ${status.dropped_stall}`;
  } else {
    el("live-preview-counters").textContent = "Buffer idle — start buffering to see live preview & counters.";
    el("live-preview-img").classList.add("hidden");
    el("live-preview-placeholder").classList.remove("hidden");
  }
}

async function setLivePreviewVisible(visible, syncBackend = true) {
  state.livePreviewVisible = !!visible;
  el("live-preview-panel").classList.toggle("hidden", !state.livePreviewVisible);
  el("btn-live-preview").setAttribute("aria-pressed", String(state.livePreviewVisible));
  el("btn-live-preview").classList.toggle("is-active", state.livePreviewVisible);

  const active =
    state.captureStatus &&
    (state.captureStatus.state === "buffering" || state.captureStatus.state === "recording");
  if (syncBackend && active) {
    try {
      await invoke("set_live_preview", { enabled: state.livePreviewVisible });
    } catch (err) {
      showToast("Live preview error", String(err), { error: true });
    }
  }
}

function setupTooltips() {
  const bubble = el("tooltip-bubble");
  let timer = null;

  const hide = () => {
    clearTimeout(timer);
    bubble.classList.add("hidden");
  };

  const showFor = (target) => {
    const text = target.getAttribute("data-tooltip");
    if (!text) return;
    clearTimeout(timer);
    timer = setTimeout(() => {
      bubble.textContent = text;
      bubble.classList.remove("hidden");
      const rect = target.getBoundingClientRect();
      const bw = bubble.offsetWidth;
      const bh = bubble.offsetHeight;
      let left = rect.left + rect.width / 2 - bw / 2;
      left = Math.max(8, Math.min(window.innerWidth - bw - 8, left));
      let top = rect.top - bh - 8;
      if (top < 8) {
        top = rect.bottom + 8;
      }
      bubble.style.left = `${Math.round(left)}px`;
      bubble.style.top = `${Math.round(top)}px`;
    }, 400);
  };

  document.addEventListener("mouseover", (e) => {
    const target = e.target.closest("[data-tooltip]");
    if (target) showFor(target);
  });
  document.addEventListener("mouseout", (e) => {
    if (e.target.closest("[data-tooltip]")) hide();
  });
  document.addEventListener("focusin", (e) => {
    const target = e.target.closest("[data-tooltip]");
    if (target) showFor(target);
  });
  document.addEventListener("focusout", hide);
}

function bindEvents() {
  document.querySelectorAll(".view-tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.view = btn.dataset.view;
      document.querySelectorAll(".view-tab").forEach((b) => {
        const active = b === btn;
        b.classList.toggle("is-active", active);
        b.setAttribute("aria-selected", String(active));
      });
      clearMultiSelection({ render: false });
      closeInspector({ render: false });
      refreshLibrary();
    });
  });

  document.querySelectorAll(".color-tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.filter = btn.dataset.filter;
      document.querySelectorAll(".color-tab").forEach((b) => {
        const active = b === btn;
        b.classList.toggle("is-active", active);
        b.setAttribute("aria-selected", String(active));
      });
      refreshLibrary();
    });
  });

  el("btn-switch-folder").addEventListener("click", async () => {
    const info = await invoke("pick_library_folder");
    if (info) {
      clearMultiSelection({ render: false });
      closeInspector({ render: false });
      await refreshAppInfo();
      await refreshLibrary();
    }
  });

  el("btn-empty-switch").addEventListener("click", () => el("btn-switch-folder").click());
  el("btn-empty-buffer").addEventListener("click", () => el("btn-toggle-buffer").click());

  el("btn-rescan").addEventListener("click", async () => {
    const report = await invoke("scan_library");
    await refreshLibrary();
    showToast("Library scanned", `Added ${report.added}, removed ${report.removed}.`);
  });

  el("btn-queue-toggle").addEventListener("click", () => {
    const drawer = el("queue-drawer");
    const open = drawer.classList.toggle("hidden");
    el("btn-queue-toggle").setAttribute("aria-expanded", String(!open));
  });
  el("btn-close-queue").addEventListener("click", () => {
    el("queue-drawer").classList.add("hidden");
    el("btn-queue-toggle").setAttribute("aria-expanded", "false");
  });

  el("chk-allow-while-buffering").addEventListener("change", async (e) => {
    state.allowWhileBuffering = await invoke("set_allow_while_buffering", {
      allow: e.target.checked,
    });
    if (state.selectedClipId !== null) {
      const clip = state.clips.find((c) => c.id === state.selectedClipId);
      if (clip) updateInspectorPreview(clip);
    }
  });

  el("btn-close-inspector").addEventListener("click", closeInspector);

  el("btn-rename-clip").addEventListener("click", () => {
    if (state.renamingClip) {
      closeRenameClipForm();
    } else {
      openRenameClipForm();
    }
  });

  el("inspector-title").addEventListener("dblclick", () => {
    if (state.view === "clips" && state.selectedClipId !== null) {
      openRenameClipForm();
    }
  });

  el("rename-clip-form").addEventListener("submit", (e) => {
    e.preventDefault();
    submitRenameClip();
  });

  el("btn-rename-cancel").addEventListener("click", closeRenameClipForm);

  el("rename-clip-input").addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      closeRenameClipForm();
    }
  });

  el("rename-clip-input").addEventListener("input", () => {
    el("rename-clip-error").classList.add("hidden");
  });

  el("btn-reveal-master").addEventListener("click", async () => {
    const clip = state.clips.find((c) => c.id === state.selectedClipId);
    if (!clip) return;
    try {
      await invoke("reveal_in_explorer", { path: clip.path });
    } catch (err) {
      showToast("Reveal failed", String(err), { error: true });
    }
  });

  el("btn-delete-clip").addEventListener("click", () => {
    closeRenameClipForm();
    el("delete-confirm").classList.toggle("hidden");
  });
  el("btn-delete-cancel").addEventListener("click", () => {
    el("delete-confirm").classList.add("hidden");
  });
  el("btn-delete-confirm").addEventListener("click", async () => {
    if (state.selectedClipId === null) return;
    try {
      await invoke("delete_clip", { clipId: state.selectedClipId });
      closeInspector();
      await refreshLibrary();
      showToast("Moved to Recycle Bin", "Clip and sidecar metadata can be restored from the Windows Recycle Bin.");
    } catch (err) {
      showToast("Delete failed", String(err), { error: true });
    }
  });

  document.querySelectorAll(".preset-tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.preset = btn.dataset.preset;
      document.querySelectorAll(".preset-tab").forEach((b) => {
        const active = b === btn;
        b.classList.toggle("is-active", active);
        b.setAttribute("aria-selected", String(active));
      });
      const clip = state.clips.find((c) => c.id === state.selectedClipId);
      if (clip) {
        updateOutputPathDefault(clip);
        updatePresetVisibility(clip);
      }
      refreshDiscordFit();
    });
  });

  el("discord-plan").addEventListener("change", refreshDiscordFit);
  el("discord-custom-mib").addEventListener("input", refreshDiscordFit);

  const onHdrToggleChange = () => {
    const clip = state.clips.find((c) => c.id === state.selectedClipId);
    updatePresetVisibility(clip);
  };
  el("yt-passthrough-hdr").addEventListener("change", onHdrToggleChange);
  el("custom-hdr-passthrough").addEventListener("change", () => {
    if (el("custom-hdr-passthrough").checked) {
      el("custom-height").value = "";
    }
    onHdrToggleChange();
  });
  el("custom-height").addEventListener("change", () => {
    if (el("custom-height").value !== "") {
      el("custom-hdr-passthrough").checked = false;
    }
    onHdrToggleChange();
  });

  el("export-output-path").addEventListener("input", () => {
    state.outputEditedManually = true;
  });

  el("btn-browse-export").addEventListener("click", async () => {
    const clip = state.clips.find((c) => c.id === state.selectedClipId);
    if (!clip) return;
    const current = el("export-output-path").value;
    const normalized = current.replace(/\//g, "\\");
    const slash = normalized.lastIndexOf("\\");
    const defaultDir = slash > 0 ? normalized.slice(0, slash) : null;
    const defaultName = slash >= 0 ? normalized.slice(slash + 1) : `${clip.title}.${state.preset}.mp4`;
    const picked = await invoke("pick_export_path", { defaultDir, defaultName });
    if (picked) {
      state.outputEditedManually = true;
      el("export-output-path").value = picked;
    }
  });

  el("trim-in-slider").addEventListener("input", (e) => {
    const val = Number(e.target.value);
    state.trimStartS = Math.min(val, Math.max(0, state.trimEndS - 0.1));
    e.target.value = String(state.trimStartS);
    const video = el("preview-video");
    if (!video.classList.contains("hidden") && Number.isFinite(video.duration)) {
      video.currentTime = state.trimStartS;
    }
    updateTrimUI();
    scheduleRefreshFit();
  });

  el("trim-out-slider").addEventListener("input", (e) => {
    const val = Number(e.target.value);
    state.trimEndS = Math.max(val, Math.min(state.trimDurationS, state.trimStartS + 0.1));
    e.target.value = String(state.trimEndS);
    const video = el("preview-video");
    if (!video.classList.contains("hidden") && Number.isFinite(video.duration)) {
      video.currentTime = state.trimEndS;
    }
    updateTrimUI();
    scheduleRefreshFit();
  });

  el("btn-set-in").addEventListener("click", () => {
    const video = el("preview-video");
    const t = !video.classList.contains("hidden") ? video.currentTime : 0;
    state.trimStartS = Math.max(0, Math.min(t, state.trimEndS - 0.1));
    el("trim-in-slider").value = String(state.trimStartS);
    updateTrimUI();
    scheduleRefreshFit();
  });

  el("btn-set-out").addEventListener("click", () => {
    const video = el("preview-video");
    const t = !video.classList.contains("hidden") ? video.currentTime : state.trimDurationS;
    state.trimEndS = Math.min(state.trimDurationS, Math.max(t, state.trimStartS + 0.1));
    el("trim-out-slider").value = String(state.trimEndS);
    updateTrimUI();
    scheduleRefreshFit();
  });

  el("btn-preview-window").addEventListener("click", () => {
    const video = el("preview-video");
    if (video.classList.contains("hidden")) {
      showToast("Preview proxy not ready", "Wait for the 720p proxy before scrubbing.");
      return;
    }
    state.previewBoundStop = true;
    video.currentTime = state.trimStartS;
    video.play().catch(() => {});
  });

  el("preview-video").addEventListener("timeupdate", () => {
    const video = el("preview-video");
    const playhead = el("trim-playhead");
    if (playhead && !video.classList.contains("hidden") && state.trimDurationS > 0.1) {
      const pct = Math.max(0, Math.min(100, (video.currentTime / state.trimDurationS) * 100));
      playhead.style.left = `${pct}%`;
      playhead.classList.remove("hidden");
    }
    if (state.previewBoundStop && video.currentTime >= state.trimEndS) {
      video.pause();
      state.previewBoundStop = false;
    }
  });

  const resetTrimWindow = () => {
    initTrimBounds(state.trimDurationS);
    refreshDiscordFit();
  };
  el("btn-reset-window").addEventListener("click", resetTrimWindow);
  el("btn-export-full-clip").addEventListener("click", resetTrimWindow);

  el("btn-snap-fit").addEventListener("click", () => {
    const fit = state.lastFitEstimate;
    if (!fit || fit.floor_fit_s <= 0.2) return;
    const maxWindow = Math.max(0.2, fit.floor_fit_s - 0.2);
    let newEnd = state.trimStartS + maxWindow;
    if (newEnd > state.trimDurationS) {
      newEnd = state.trimDurationS;
      state.trimStartS = Math.max(0, newEnd - maxWindow);
      el("trim-in-slider").value = String(state.trimStartS);
    }
    state.trimEndS = newEnd;
    el("trim-out-slider").value = String(state.trimEndS);
    updateTrimUI();
    refreshDiscordFit();
  });

  el("btn-save-trim").addEventListener("click", async () => {
    if (state.selectedClipId === null || !isWindowNarrowed()) return;
    const modeEl = document.querySelector("input[name='trim-mode']:checked");
    const mode = modeEl ? modeEl.value : "fast";
    try {
      const job = await invoke("trim_clip", {
        request: {
          clip_id: state.selectedClipId,
          start_s: Number(state.trimStartS.toFixed(3)),
          end_s: Number(state.trimEndS.toFixed(3)),
          mode,
          output_path: null,
        },
      });
      showToast("Trim queued", `${job.label} → ${job.output_path}`);
    } catch (err) {
      showToast("Trim failed", String(err), { error: true });
    }
  });

  el("btn-run-export").addEventListener("click", async () => {
    const clip = state.clips.find((c) => c.id === state.selectedClipId);
    if (!clip) return;

    let outputPath = el("export-output-path").value.trim() || null;
    if (!state.outputEditedManually) {
      const destMap = state.settingsSnapshot?.settings?.exports?.destinations;
      const dontAsk =
        state.preset === "discord"
          ? destMap?.discord_dont_ask !== false
          : state.preset === "youtube"
            ? !!destMap?.youtube_dont_ask
            : state.preset === "tiktok"
              ? !!destMap?.tiktok_dont_ask
              : !!destMap?.custom_dont_ask;
      if (!dontAsk) {
        const current = outputPath || defaultExportPathFor(clip.path, state.preset);
        const normalized = current.replace(/\//g, "\\");
        const slash = normalized.lastIndexOf("\\");
        const defaultDir = slash > 0 ? normalized.slice(0, slash) : null;
        const defaultName =
          slash >= 0 ? normalized.slice(slash + 1) : `${clip.title}.${state.preset}.mp4`;
        const picked = await invoke("pick_export_path", { defaultDir, defaultName });
        if (!picked) return;
        outputPath = picked;
        el("export-output-path").value = picked;
      }
    }

    const stemGains = Array.from(document.querySelectorAll("#stem-sliders input[type='range']")).map(
      (s) => Number(s.value) / 100
    );

    const mode = el("discord-plan").value;
    const request = {
      clip_id: clip.id,
      preset: state.preset,
      output_path: outputPath,
      discord_plan: mode === "custom" ? null : mode,
      custom_cap_mib: mode === "custom" ? Math.max(1, Number(el("discord-custom-mib").value) || 25) : null,
      passthrough_hdr:
        state.preset === "youtube"
          ? el("yt-passthrough-hdr").checked
          : state.preset === "custom"
            ? el("custom-hdr-passthrough").checked
            : false,
      tiktok_reframe: state.preset === "tiktok" ? el("tiktok-reframe").value : null,
      max_height:
        state.preset === "custom" && el("custom-height").value
          ? Number(el("custom-height").value)
          : null,
      video_bitrate_mbps:
        state.preset === "custom" ? Number(el("custom-bitrate").value) || 16 : null,
      tonemap_curve: el("tonemap-curve").value,
      sdr_white_nits: Number(el("tonemap-sdr-white").value) || 203,
      stem_gains: stemGains,
      preserve_stems: el("audio-preserve-stems").checked,
      range: activeTrimRangePayload(),
    };

    try {
      const job = await invoke("start_export", { request });
      showToast("Export queued", `${job.label} → ${job.output_path}`);
    } catch (err) {
      showToast("Cannot start export", String(err), { error: true });
    }
  });

  el("transport-display").addEventListener("change", async () => {
    updateTransportColorPill();
    const displayId = Number(el("transport-display").value) || 0;
    try {
      const snap = await invoke("set_active_display", { displayId });
      applySettingsSnapshot(snap);
    } catch (err) {
      showToast("Display switch failed", String(err), { error: true });
    }
  });

  el("btn-transport-mode-display").addEventListener("click", async () => {
    if (!isTransportWindowMode()) return;
    syncTransportTargetMode(false);
    const displayId = Number(el("transport-display").value) || 0;
    try {
      const snap = await invoke("set_active_capture_target", {
        target: { kind: "display", display_id: displayId },
      });
      applySettingsSnapshot(snap);
    } catch (err) {
      showToast("Target switch failed", String(err), { error: true });
    }
  });

  el("btn-transport-mode-window").addEventListener("click", async () => {
    if (isTransportWindowMode()) return;
    const s = state.settingsSnapshot?.settings;
    const prof = s?.profiles?.find((p) => p.id === s.active_profile_id) || s?.profiles?.[0];
    const savedTarget =
      prof?.capture_target && prof.capture_target.kind === "window" ? prof.capture_target : null;
    syncTransportTargetMode(true);
    await refreshTransportWindows(savedTarget);
    const target = getTransportWindowTarget();
    if (target) {
      try {
        const snap = await invoke("set_active_capture_target", { target });
        applySettingsSnapshot(snap);
      } catch (err) {
        showToast("Target switch failed", String(err), { error: true });
      }
    }
  });

  el("transport-window").addEventListener("change", async () => {
    updateTransportColorPill();
    const target = getTransportWindowTarget();
    if (!target) return;
    try {
      const snap = await invoke("set_active_capture_target", { target });
      applySettingsSnapshot(snap);
    } catch (err) {
      showToast("Window switch failed", String(err), { error: true });
    }
  });

  el("btn-transport-window-refresh").addEventListener("click", async () => {
    await refreshTransportWindows(getTransportWindowTarget());
  });

  el("btn-toggle-buffer").addEventListener("click", async () => {
    const active =
      state.captureStatus &&
      (state.captureStatus.state === "buffering" ||
        state.captureStatus.state === "recording" ||
        state.captureStatus.state === "waiting_for_window");
    try {
      if (active) {
        const status = await invoke("capture_stop");
        applyCaptureStatus(status);
      } else {
        const s = state.settingsSnapshot?.settings;
        const prof = s?.profiles?.find((p) => p.id === s.active_profile_id) || s?.profiles?.[0];
        let resolvedTarget;
        if (isTransportWindowMode()) {
          resolvedTarget =
            getTransportWindowTarget() ||
            (prof?.capture_target && prof.capture_target.kind === "window"
              ? prof.capture_target
              : null);
          if (!resolvedTarget) {
            showToast(
              "Select a window",
              "Choose an open window before starting Window capture.",
              { error: true }
            );
            return;
          }
        } else {
          resolvedTarget = {
            kind: "display",
            display_id: Number(el("transport-display").value) || 0,
          };
        }
        const config = {
          display_id: resolveTransportDisplayId(),
          capture_target: resolvedTarget,
          resolution_scale: prof?.resolution_scale ?? 1.0,
          encoder_load: prof?.encoder_load ?? "balanced",
          replay_s: Number(el("transport-replay-s").value) || 45,
          cap_fps: prof?.cap_fps ?? null,
          audio_system: el("transport-audio-system").checked,
          audio_mic: el("transport-audio-mic").checked,
          keyframe_interval_s: prof?.keyframe_interval_s ?? 1,
          bitrate_mbps: prof?.bitrate_mbps ?? 40,
          free_space_floor_gib: s?.storage?.free_space_floor_gib ?? 0,
          pause_on_battery: s?.startup?.pause_on_battery ?? false,
          health_warnings: prof?.health_warnings ?? true,
          codec_preference: prof?.codec_preference ?? "auto",
          audio_mode: prof?.audio_mode ?? "simple",
          system_device_id: prof?.system_device_id ?? null,
          mic_device_id: prof?.mic_device_id ?? null,
          excluded_audio_app: prof?.excluded_audio_app ?? null,
          audio_apps: prof?.audio_apps ?? [],
          merge_audio_tracks: !!prof?.merge_audio_tracks,
          system_gain: prof?.system_gain ?? 1.0,
          mic_gain: prof?.mic_gain ?? 1.0,
          record_preroll: prof?.record_preroll ?? false,
          live_preview: state.livePreviewVisible,
          live_preview_fps: prof?.live_preview_fps ?? 4,
        };
        const status = await invoke("capture_start", { config });
        applyCaptureStatus(status);
      }
    } catch (err) {
      showToast("Capture error", String(err), { error: true });
    }
  });

  el("btn-save-clip").addEventListener("click", async () => {
    try {
      await invoke("capture_save_clip");
    } catch (err) {
      showToast("Save clip failed", String(err), { error: true });
    }
  });

  el("btn-toggle-rec").addEventListener("click", async () => {
    try {
      await invoke("capture_toggle_recording");
    } catch (err) {
      showToast("Recording failed", String(err), { error: true });
    }
  });

  el("btn-screenshot-full").addEventListener("click", async () => {
    const displayId = resolveTransportDisplayId();
    try {
      await invoke("take_screenshot_full", { displayId });
    } catch (err) {
      showToast("Screenshot failed", String(err), { error: true });
    }
  });

  el("btn-screenshot-region").addEventListener("click", async () => {
    const displayId = resolveTransportDisplayId();
    try {
      await invoke("start_region_screenshot", { displayId });
    } catch (err) {
      showToast("Region screenshot failed", String(err), { error: true });
    }
  });

  el("btn-shot-clipboard").addEventListener("click", async () => {
    if (state.selectedScreenshotId === null) return;
    try {
      await invoke("copy_screenshot_to_clipboard", { screenshotId: state.selectedScreenshotId });
      showToast("Copied to clipboard", "8-bit sRGB PNG is ready to paste.");
    } catch (err) {
      showToast("Clipboard copy failed", String(err), { error: true });
    }
  });

  el("btn-shot-reveal-sdr").addEventListener("click", async () => {
    const shot = state.screenshots.find((s) => s.id === state.selectedScreenshotId);
    if (!shot) return;
    try {
      await invoke("reveal_in_explorer", { path: shot.path });
    } catch (err) {
      showToast("Reveal failed", String(err), { error: true });
    }
  });

  el("btn-shot-reveal-hdr").addEventListener("click", async () => {
    const shot = state.screenshots.find((s) => s.id === state.selectedScreenshotId);
    if (!shot || !shot.hdr_master_path) return;
    try {
      await invoke("reveal_in_explorer", { path: shot.hdr_master_path });
    } catch (err) {
      showToast("Reveal failed", String(err), { error: true });
    }
  });

  el("btn-shot-delete").addEventListener("click", () => {
    el("shot-delete-confirm").classList.toggle("hidden");
  });
  el("btn-shot-delete-cancel").addEventListener("click", () => {
    el("shot-delete-confirm").classList.add("hidden");
  });
  el("btn-shot-delete-confirm").addEventListener("click", async () => {
    if (state.selectedScreenshotId === null) return;
    try {
      await invoke("delete_screenshot", {
        screenshotId: state.selectedScreenshotId,
      });
      closeInspector();
      await refreshLibrary();
      showToast("Moved to Recycle Bin", "Screenshot and sidecar metadata can be restored from the Windows Recycle Bin.");
    } catch (err) {
      showToast("Delete failed", String(err), { error: true });
    }
  });

  el("btn-toggle-select-mode").addEventListener("click", () => {
    state.selectionMode = true;
    closeInspector({ render: false });
    updateSelectionBar();
    renderLibraryGrid();
  });

  el("btn-selection-cancel").addEventListener("click", () => {
    clearMultiSelection();
  });

  el("btn-select-all").addEventListener("click", () => {
    const items = activeVisibleItems();
    if (items.length === 0) return;
    const allSelected = items.every((item) => state.multiSelectedIds.has(item.id));
    if (allSelected) {
      state.multiSelectedIds.clear();
      state.lastSelectionAnchorId = null;
      state.selectionMode = true;
      el("bulk-delete-confirm").classList.add("hidden");
    } else {
      for (const item of items) {
        state.multiSelectedIds.add(item.id);
      }
      state.selectionMode = true;
      state.lastSelectionAnchorId = items[items.length - 1].id;
      closeInspector({ render: false });
    }
    updateSelectionBar();
    renderLibraryGrid();
  });

  el("btn-bulk-delete").addEventListener("click", () => {
    const confirmBox = el("bulk-delete-confirm");
    if (confirmBox.classList.contains("hidden")) {
      openBulkDeleteConfirm();
    } else {
      confirmBox.classList.add("hidden");
    }
  });

  el("btn-bulk-delete-cancel").addEventListener("click", () => {
    el("bulk-delete-confirm").classList.add("hidden");
  });

  el("btn-bulk-delete-confirm").addEventListener("click", async () => {
    if (state.bulkDeleting || state.multiSelectedIds.size === 0) return;
    const ids = Array.from(state.multiSelectedIds);
    const isShots = state.view === "screenshots";

    state.bulkDeleting = true;
    el("btn-bulk-delete-confirm").disabled = true;
    el("btn-bulk-delete-confirm").textContent = "Moving…";
    el("btn-bulk-delete").disabled = true;

    try {
      const deleted = isShots
        ? await invoke("delete_screenshots", { screenshotIds: ids })
        : await invoke("delete_clips", { clipIds: ids });
      const noun = isShots
        ? deleted === 1
          ? "screenshot"
          : "screenshots"
        : deleted === 1
          ? "clip"
          : "clips";
      clearMultiSelection({ render: false });
      await refreshLibrary();
      showToast(
        `Moved ${deleted} ${noun} to Recycle Bin`,
        "Files and sidecars are recoverable from the Windows Recycle Bin; cached artifacts were cleared."
      );
    } catch (err) {
      showToast("Bulk delete failed", String(err), { error: true });
    } finally {
      state.bulkDeleting = false;
      el("btn-bulk-delete-confirm").disabled = false;
      updateSelectionBar();
    }
  });

  // Smart Library filter, sort, bulk favorite/game, and inspector metadata controls.
  el("library-search").addEventListener("input", (e) => {
    state.searchQuery = e.target.value;
    el("btn-clear-search").classList.toggle("hidden", !state.searchQuery);
    pruneMultiSelection();
    renderLibraryGrid();
  });
  el("library-search").addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      state.searchQuery = "";
      e.target.value = "";
      el("btn-clear-search").classList.add("hidden");
      e.target.blur();
      pruneMultiSelection();
      renderLibraryGrid();
    }
  });
  el("btn-clear-search").addEventListener("click", () => {
    state.searchQuery = "";
    el("library-search").value = "";
    el("btn-clear-search").classList.add("hidden");
    pruneMultiSelection();
    renderLibraryGrid();
  });
  el("library-game-filter").addEventListener("change", (e) => {
    state.gameFilter = e.target.value;
    pruneMultiSelection();
    renderLibraryGrid();
  });
  el("btn-filter-favorites").addEventListener("click", () => {
    state.favoritesOnly = !state.favoritesOnly;
    const btn = el("btn-filter-favorites");
    btn.classList.toggle("is-active", state.favoritesOnly);
    btn.setAttribute("aria-pressed", String(state.favoritesOnly));
    pruneMultiSelection();
    renderLibraryGrid();
  });
  el("library-sort").addEventListener("change", (e) => {
    state.sortBy = e.target.value;
    renderLibraryGrid();
  });
  el("btn-clear-filters").addEventListener("click", () => {
    state.searchQuery = "";
    state.gameFilter = "all";
    state.favoritesOnly = false;
    el("library-search").value = "";
    el("btn-clear-search").classList.add("hidden");
    el("library-game-filter").value = "all";
    const btn = el("btn-filter-favorites");
    btn.classList.remove("is-active");
    btn.setAttribute("aria-pressed", "false");
    pruneMultiSelection();
    renderLibraryGrid();
  });

  el("btn-bulk-favorite").addEventListener("click", async () => {
    const visible = activeVisibleItems();
    const selected = visible.filter((item) => state.multiSelectedIds.has(item.id));
    if (selected.length === 0) return;
    const nextFav = !selected.every((item) => item.favorite);
    const ids = selected.map((item) => item.id);
    try {
      if (state.view === "screenshots") {
        await invoke("set_screenshots_favorite", { screenshotIds: ids, favorite: nextFav });
      } else {
        await invoke("set_clips_favorite", { clipIds: ids, favorite: nextFav });
      }
      await refreshLibrary();
    } catch (err) {
      showToast("Bulk favorite failed", String(err), { error: true });
    }
  });

  el("btn-bulk-set-game").addEventListener("click", () => {
    const pop = el("bulk-game-popover");
    state.bulkGameOpen = pop.classList.contains("hidden");
    pop.classList.toggle("hidden", !state.bulkGameOpen);
    if (state.bulkGameOpen) {
      el("bulk-game-input").value = "";
      el("bulk-game-input").focus();
    }
  });
  el("btn-bulk-game-cancel").addEventListener("click", () => {
    state.bulkGameOpen = false;
    el("bulk-game-popover").classList.add("hidden");
  });
  const applyBulkGame = async (gameVal) => {
    const ids = Array.from(state.multiSelectedIds);
    if (ids.length === 0) return;
    try {
      if (state.view === "screenshots") {
        await invoke("set_screenshots_game", { screenshotIds: ids, game: gameVal });
      } else {
        await invoke("set_clips_game", { clipIds: ids, game: gameVal });
      }
      state.bulkGameOpen = false;
      el("bulk-game-popover").classList.add("hidden");
      await refreshLibrary();
    } catch (err) {
      showToast("Bulk set game failed", String(err), { error: true });
    }
  };
  el("btn-bulk-game-apply").addEventListener("click", () => {
    const raw = el("bulk-game-input").value.trim();
    applyBulkGame(raw || null);
  });
  el("btn-bulk-game-clear").addEventListener("click", () => applyBulkGame(null));
  el("bulk-game-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      const raw = el("bulk-game-input").value.trim();
      applyBulkGame(raw || null);
    } else if (e.key === "Escape") {
      e.preventDefault();
      state.bulkGameOpen = false;
      el("bulk-game-popover").classList.add("hidden");
    }
  });

  el("btn-clip-favorite").addEventListener("click", async () => {
    if (state.selectedClipId === null) return;
    const clip = state.clips.find((c) => c.id === state.selectedClipId);
    if (!clip) return;
    try {
      await invoke("set_clip_favorite", { clipId: clip.id, favorite: !clip.favorite });
      await refreshLibrary();
    } catch (err) {
      showToast("Favorite update failed", String(err), { error: true });
    }
  });
  el("btn-shot-favorite").addEventListener("click", async () => {
    if (state.selectedScreenshotId === null) return;
    const shot = state.screenshots.find((s) => s.id === state.selectedScreenshotId);
    if (!shot) return;
    try {
      await invoke("set_screenshot_favorite", { screenshotId: shot.id, favorite: !shot.favorite });
      await refreshLibrary();
    } catch (err) {
      showToast("Favorite update failed", String(err), { error: true });
    }
  });

  el("btn-edit-game").addEventListener("click", openEditGameForm);
  el("btn-edit-game-cancel").addEventListener("click", closeEditGameForm);
  el("edit-game-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const raw = el("edit-game-input").value.trim();
    const game = raw || null;
    const rememberAlias = el("chk-remember-game-alias").checked;
    const applyToAllExe = el("chk-apply-game-all-exe").checked;
    try {
      if (state.view === "screenshots" && state.selectedScreenshotId !== null) {
        await invoke("set_screenshot_game", {
          screenshotId: state.selectedScreenshotId,
          game,
          rememberAlias,
          applyToAllExe,
        });
      } else if (state.selectedClipId !== null) {
        await invoke("set_clip_game", {
          clipId: state.selectedClipId,
          game,
          rememberAlias,
          applyToAllExe,
        });
      }
      closeEditGameForm();
      await refreshLibrary();
    } catch (err) {
      showToast("Update game failed", String(err), { error: true });
    }
  });

  window.addEventListener("keydown", (e) => {
    if (state.recordingInputId) return;
    const modalOpen =
      !el("settings-modal").classList.contains("hidden") ||
      !el("peek-modal").classList.contains("hidden") ||
      !el("compare-modal").classList.contains("hidden");
    if (modalOpen) return;

    if (e.key === "Escape") {
      if (state.editingGame) {
        closeEditGameForm();
        return;
      }
      if (state.renamingClip) {
        closeRenameClipForm();
        return;
      }
      if (state.bulkGameOpen) {
        state.bulkGameOpen = false;
        el("bulk-game-popover").classList.add("hidden");
        return;
      }
      const confirmBox = el("bulk-delete-confirm");
      if (!confirmBox.classList.contains("hidden")) {
        confirmBox.classList.add("hidden");
        return;
      }
      if (isMultiSelectActive()) {
        clearMultiSelection();
        return;
      }
    }

    if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === "f") {
      const searchEl = el("library-search");
      if (searchEl && !el("library-toolbar-wrap").classList.contains("hidden")) {
        e.preventDefault();
        searchEl.focus();
        searchEl.select();
        return;
      }
    }

    const activeEl = document.activeElement;
    const tag = activeEl?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || activeEl?.isContentEditable) {
      return;
    }

    if (
      e.key === "F2" &&
      !e.ctrlKey &&
      !e.metaKey &&
      !e.altKey &&
      !e.shiftKey &&
      state.view === "clips" &&
      state.selectedClipId !== null &&
      !isMultiSelectActive()
    ) {
      e.preventDefault();
      openRenameClipForm();
      return;
    }

    if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === "a") {
      const items = activeVisibleItems();
      if (items.length === 0) return;
      e.preventDefault();
      for (const item of items) {
        state.multiSelectedIds.add(item.id);
      }
      state.selectionMode = true;
      state.lastSelectionAnchorId = items[items.length - 1].id;
      closeInspector({ render: false });
      updateSelectionBar();
      renderLibraryGrid();
      return;
    }

    if (e.key === "Delete" && state.multiSelectedIds.size > 0) {
      e.preventDefault();
      openBulkDeleteConfirm();
    }
  });

  bindSettingsEvents();
}

function applySettingsSnapshot(snapshot) {
  state.settingsSnapshot = snapshot;
  const s = snapshot.settings;
  state.allowWhileBuffering = !!s.exports.allow_while_buffering;
  el("chk-allow-while-buffering").checked = state.allowWhileBuffering;

  // Populate topbar profile selector.
  const profSelect = el("profile-select");
  profSelect.innerHTML = "";
  for (const p of s.profiles) {
    const opt = document.createElement("option");
    opt.value = p.id;
    opt.textContent = p.name;
    profSelect.appendChild(opt);
  }
  profSelect.value = s.active_profile_id;

  const active = s.profiles.find((p) => p.id === s.active_profile_id) || s.profiles[0];
  if (active) {
    if (!state.captureStatus || state.captureStatus.state === "idle") {
      if (state.displays.some((d) => d.id === active.display_id)) {
        el("transport-display").value = String(active.display_id);
      }
      if (active.capture_target && active.capture_target.kind === "window") {
        syncTransportTargetMode(true);
        refreshTransportWindows(active.capture_target);
      } else {
        syncTransportTargetMode(false);
      }
      const replaySelect = el("transport-replay-s");
      if (!Array.from(replaySelect.options).some((o) => Number(o.value) === active.replay_length_s)) {
        const opt = document.createElement("option");
        opt.value = String(active.replay_length_s);
        opt.textContent = `${active.replay_length_s}s replay`;
        replaySelect.appendChild(opt);
      }
      replaySelect.value = String(active.replay_length_s);
      el("transport-audio-system").checked = active.audio_system;
      el("transport-audio-mic").checked = active.audio_mic;
      updateTransportColorPill();
      setLivePreviewVisible(!!active.live_preview, false);
    }
  }

  // Sync hotkey labels and tooltips on bottom transport buttons + empty state.
  const saveKey = hotkeyOrDash(s.hotkeys.save_clip);
  const recKey = hotkeyOrDash(s.hotkeys.toggle_recording);
  const shotFullKey = hotkeyOrDash(s.hotkeys.screenshot_full);
  const shotRegionKey = hotkeyOrDash(s.hotkeys.screenshot_region);

  const btnSave = el("btn-save-clip");
  btnSave.textContent = `Save Clip (${saveKey})`;
  btnSave.dataset.tooltip = `Save the last replay window into the library now (global hotkey: ${saveKey}).`;

  const btnRec = el("btn-toggle-rec");
  btnRec.textContent =
    state.captureStatus?.state === "recording" ? `Finish Rec (${recKey})` : `Record (${recKey})`;
  btnRec.dataset.tooltip = `Start or finish a continuous full-quality recording (global hotkey: ${recKey}).`;

  const btnShotFull = el("btn-screenshot-full");
  btnShotFull.textContent = `Screenshot (${shotFullKey})`;
  btnShotFull.dataset.tooltip = `Capture the whole selected display as an 8-bit sRGB PNG (plus 16-bit HDR PNG on HDR displays) and copy to clipboard (${shotFullKey}).`;

  const btnShotRegion = el("btn-screenshot-region");
  btnShotRegion.textContent = `Region (${shotRegionKey})`;
  btnShotRegion.dataset.tooltip = `Freeze the display and drag a region to capture and copy to clipboard (${shotRegionKey}).`;

  if (!el("library-empty").classList.contains("hidden")) {
    renderEmptyBody(state.view === "screenshots" ? "screenshots" : "clips");
  }

  // Sync export defaults.
  if (typeof s.exports.default_discord_plan === "string") {
    el("discord-plan").value = s.exports.default_discord_plan;
  }
  el("tiktok-reframe").value = s.exports.tiktok_reframe || "centre_crop";
  el("tonemap-curve").value = s.exports.default_tonemap_curve || "hable";
}

function replayLatencyNote(seconds) {
  if (seconds <= 120) {
    return `Saves ~${seconds}s clips in under 1s via boundary remux + NTFS hardlinks.`;
  }
  const est = Math.max(1, Math.round(seconds / 150));
  return `Saves ~${seconds}s clips in ~${est}–${est + 2}s (bounded by boundary segment remux).`;
}

function openSettingsModal() {
  if (!state.settingsSnapshot) return;
  state.draftSettings = JSON.parse(JSON.stringify(state.settingsSnapshot.settings));
  state.editingProfileId = state.draftSettings.active_profile_id;
  populateSettingsModal();
  refreshAudioProcessesList();
  refreshAudioDevicesList();
  refreshStorageQuotaStatus();
  el("settings-modal").classList.remove("hidden");
  syncAudioMeter();
}

function closeSettingsModal() {
  stopHotkeyRecording();
  stopAudioMeterNow();
  el("settings-modal").classList.add("hidden");
  state.draftSettings = null;
}

function populateSettingsModal() {
  const d = state.draftSettings;
  if (!d) return;

  // Profile selectors inside Settings (Profiles & Capture + Audio tabs).
  for (const selId of ["set-profile-select", "audio-profile-select"]) {
    const sel = el(selId);
    if (!sel) continue;
    sel.innerHTML = "";
    for (const p of d.profiles) {
      const opt = document.createElement("option");
      opt.value = p.id;
      opt.textContent = p.name;
      sel.appendChild(opt);
    }
    sel.value = state.editingProfileId;
  }
  el("btn-prof-del").disabled = d.profiles.length <= 1;

  // Displays dropdown inside Settings.
  const dispSel = el("prof-display");
  dispSel.innerHTML = "";
  for (const disp of state.displays) {
    const opt = document.createElement("option");
    opt.value = String(disp.id);
    opt.textContent = disp.label;
    dispSel.appendChild(opt);
  }
  loadEditingProfileFields();

  // Storage
  el("set-clip-folder").value = d.storage.clip_folder || "";
  el("set-clean-clip-folder").checked = !!d.storage.clean_clip_folder;
  el("set-data-folder").value = d.storage.data_folder || "";
  if (state.defaultDataFolder) {
    el("set-data-folder").placeholder = `Default: ${state.defaultDataFolder}`;
  }
  syncCleanStorageUi();
  el("set-shot-folder").value = d.storage.screenshot_folder || "";
  el("set-proxy-days").value =
    d.storage.proxy_retention_days === null || d.storage.proxy_retention_days === undefined
      ? ""
      : String(d.storage.proxy_retention_days);
  el("set-free-floor-gib").value = String(d.storage.free_space_floor_gib ?? 10);
  el("set-clip-quota-gib").value =
    d.storage.clip_quota_gib === null || d.storage.clip_quota_gib === undefined
      ? ""
      : String(d.storage.clip_quota_gib);
  el("set-detect-active-app").checked = d.storage.detect_active_app !== false;
  el("set-game-subfolders").checked = !!d.storage.game_subfolders;
  renderDraftGameAliases();
  el("set-free-disk-readout").textContent = `Free space on library volume: ${formatBytes(
    state.settingsSnapshot.free_disk_bytes || 0
  )}`;

  // Exports
  el("set-auto-copy-discord").checked = d.exports.auto_copy_discord_export !== false;
  el("set-auto-discord").checked = !!d.exports.auto_discord_on_save;
  el("set-auto-copy-auto-discord").checked = !!d.exports.auto_copy_auto_discord;
  syncAutoCopyAutoDiscordUi();
  el("set-allow-buffering").checked = !!d.exports.allow_while_buffering;
  if (typeof d.exports.default_discord_plan === "string") {
    el("set-discord-plan").value = d.exports.default_discord_plan;
  }
  el("set-tiktok-reframe").value = d.exports.tiktok_reframe || "centre_crop";
  el("set-tonemap-curve").value = d.exports.default_tonemap_curve || "hable";
  el("set-export-accel").value = d.exports.export_acceleration || "auto";
  const mib = 1024 * 1024;
  el("set-cap-free").value = String(Math.round((d.exports.upload_caps.free_bytes || 10 * mib) / mib));
  el("set-cap-nitro-basic").value = String(
    Math.round((d.exports.upload_caps.nitro_basic_bytes || 50 * mib) / mib)
  );
  el("set-cap-nitro").value = String(
    Math.round((d.exports.upload_caps.nitro_bytes || 500 * mib) / mib)
  );
  el("set-dest-discord").value = d.exports.destinations.discord_dir || "";
  el("set-dontask-discord").checked = !!d.exports.destinations.discord_dont_ask;
  el("set-dest-youtube").value = d.exports.destinations.youtube_dir || "";
  el("set-dontask-youtube").checked = !!d.exports.destinations.youtube_dont_ask;
  el("set-dest-tiktok").value = d.exports.destinations.tiktok_dir || "";
  el("set-dontask-tiktok").checked = !!d.exports.destinations.tiktok_dont_ask;
  el("set-dest-custom").value = d.exports.destinations.custom_dir || "";
  el("set-dontask-custom").checked = !!d.exports.destinations.custom_dont_ask;

  // Hotkeys
  el("hk-save-clip").value = d.hotkeys.save_clip || "";
  el("hk-toggle-rec").value = d.hotkeys.toggle_recording || "";
  el("hk-shot-full").value = d.hotkeys.screenshot_full || "";
  el("hk-shot-region").value = d.hotkeys.screenshot_region || "";
  el("hk-open-lib").value = d.hotkeys.open_library || "";
  el("hk-mic-control").value = d.hotkeys.mic_control || "";
  refreshHotkeyConflictBanner();

  // Startup
  el("set-launch-login").checked = !!d.startup.launch_at_login;
  el("set-start-buffer").checked = !!d.startup.start_buffering_on_launch;
  el("set-start-minimized").checked = !!d.startup.start_minimized_to_tray;
  el("set-pause-battery").checked = !!d.startup.pause_on_battery;
  el("set-check-updates-startup").checked = !!d.startup.check_updates_on_startup;
  if (state.updateInfo) {
    renderUpdateDetails(state.updateInfo);
  }
  el("set-show-capture-border").checked = d.capture?.show_capture_border ?? true;
  el("set-hide-from-capture").checked = !!d.capture?.hide_from_capture;

  // Sound cues
  const sound = d.sound || { sound_cues_enabled: false, sound_cues_volume: 0.4 };
  el("set-sound-cues-enabled").checked = !!sound.sound_cues_enabled;
  const volPct = Math.round(Math.max(0, Math.min(1, sound.sound_cues_volume ?? 0.4)) * 100);
  el("set-sound-cues-volume").value = String(volPct);
  el("set-sound-cues-volume-val").textContent = `${volPct}%`;
  const pwr = state.settingsSnapshot.power_source || "unknown";
  const pwrPill = el("set-power-pill");
  pwrPill.className = `state-pill ${pwr === "battery" ? "is-failed" : pwr === "ac" ? "is-buffering" : "is-idle"}`;
  pwrPill.textContent = pwr === "ac" ? "AC Mains" : pwr === "battery" ? "Battery" : "Unknown";
}

function calcScaledDims(srcW, srcH, scale) {
  const ew = Math.max(2, srcW & ~1);
  const eh = Math.max(2, srcH & ~1);
  const s = Number.isFinite(scale) ? Math.max(0.5, Math.min(1, scale)) : 1;
  if (Math.abs(s - 1) < 0.001) return [ew, eh];
  const minW = Math.min(320, ew);
  const minH = Math.min(180, eh);
  const w = Math.max(minW, Math.min(ew, Math.round(srcW * s) & ~1));
  const h = Math.max(minH, Math.min(eh, Math.round(srcH * s) & ~1));
  return [w, h];
}

function updateResolutionScalePreview() {
  const previewEl = el("prof-res-preview");
  if (!previewEl) return;
  const scale = Number(el("prof-res-scale").value) || 1;
  const isWinMode = el("btn-prof-target-window").classList.contains("is-active");
  let srcW = 0;
  let srcH = 0;
  if (isWinMode) {
    const winSel = el("prof-window");
    const opt = winSel?.selectedOptions?.[0];
    if (opt?.dataset?.w && opt?.dataset?.h) {
      srcW = Number(opt.dataset.w);
      srcH = Number(opt.dataset.h);
    }
  } else {
    const dispId = Number(el("prof-display").value) || 0;
    const disp = state.displays.find((d) => d.id === dispId);
    if (disp) {
      srcW = disp.width;
      srcH = disp.height;
    }
  }
  if (srcW > 0 && srcH > 0) {
    const [dw, dh] = calcScaledDims(srcW, srcH, scale);
    previewEl.textContent =
      scale >= 0.999 ? `Native: ${dw}×${dh}` : `${srcW}×${srcH} → ${dw}×${dh}`;
  } else {
    previewEl.textContent = scale >= 0.999 ? "Output matches source resolution." : `Scaled to ${Math.round(scale * 100)}%.`;
  }
}

function syncCaptureTargetUi(isWindow) {
  el("btn-prof-target-display").classList.toggle("is-active", !isWindow);
  el("btn-prof-target-window").classList.toggle("is-active", isWindow);
  el("prof-display-row").classList.toggle("hidden", isWindow);
  el("prof-window-row").classList.toggle("hidden", !isWindow);
  updateResolutionScalePreview();
}

async function refreshCapturableWindows(selectedTarget = null) {
  try {
    const windows = await invoke("list_capturable_windows");
    state.capturableWindows = Array.isArray(windows) ? windows : [];
  } catch {
    state.capturableWindows = [];
  }
  const sel = el("prof-window");
  if (!sel) return;
  sel.innerHTML = "";
  const hint = el("prof-window-hint");
  let matched = false;
  for (const w of state.capturableWindows) {
    const opt = document.createElement("option");
    opt.value = `${w.hwnd}`;
    opt.dataset.exe = w.exe_name;
    opt.dataset.title = w.title;
    opt.dataset.hwnd = String(w.hwnd);
    opt.dataset.w = String(w.width);
    opt.dataset.h = String(w.height);
    opt.textContent = w.label;
    if (
      selectedTarget &&
      selectedTarget.kind === "window" &&
      ((selectedTarget.hwnd && selectedTarget.hwnd === w.hwnd) ||
        (!matched &&
          selectedTarget.exe_name &&
          selectedTarget.exe_name.toLowerCase() === w.exe_name.toLowerCase()))
    ) {
      opt.selected = true;
      matched = true;
    }
    sel.appendChild(opt);
  }
  if (selectedTarget && selectedTarget.kind === "window" && !matched && selectedTarget.exe_name) {
    const opt = document.createElement("option");
    opt.value = "saved";
    opt.dataset.exe = selectedTarget.exe_name;
    opt.dataset.title = selectedTarget.title_hint || "";
    opt.dataset.hwnd = selectedTarget.hwnd ? String(selectedTarget.hwnd) : "";
    opt.textContent = `${selectedTarget.exe_name} (not currently open — standby)`;
    opt.selected = true;
    sel.insertBefore(opt, sel.firstChild);
  }
  if (sel.options.length === 0) {
    const empty = document.createElement("option");
    empty.value = "";
    empty.textContent = "No capturable windows found";
    sel.appendChild(empty);
  }
  if (hint) {
    hint.textContent =
      selectedTarget && selectedTarget.kind === "window" && !matched && selectedTarget.exe_name
        ? `Saved target "${selectedTarget.exe_name}" is closed — buffering will wait in zero-overhead standby.`
        : "Window capture enters zero-overhead standby until the target app opens.";
  }
  updateResolutionScalePreview();
}

function loadEditingProfileFields() {
  const d = state.draftSettings;
  if (!d) return;
  const p = d.profiles.find((item) => item.id === state.editingProfileId) || d.profiles[0];
  if (!p) return;
  el("prof-name").value = p.name;
  el("prof-display").value = String(p.display_id);
  const isWinTarget = p.capture_target && p.capture_target.kind === "window";
  syncCaptureTargetUi(!!isWinTarget);
  refreshCapturableWindows(p.capture_target || null);
  el("prof-replay-s").value = String(p.replay_length_s);
  el("prof-replay-val").textContent = `${p.replay_length_s}s`;
  el("prof-replay-caption").textContent = replayLatencyNote(p.replay_length_s);
  el("prof-keyframe-s").value = String(p.keyframe_interval_s);
  el("prof-bitrate-mbps").value = String(p.bitrate_mbps);
  el("prof-cap-fps").value = p.cap_fps ? String(p.cap_fps) : "";
  el("prof-codec").value = p.codec_preference || "auto";
  const scaleStr =
    p.resolution_scale !== undefined && p.resolution_scale <= 0.55
      ? "0.5"
      : p.resolution_scale !== undefined && p.resolution_scale <= 0.8
        ? "0.75"
        : "1";
  el("prof-res-scale").value = scaleStr;
  el("prof-encoder-load").value = p.encoder_load || "balanced";
  updateResolutionScalePreview();
  el("prof-audio-mode").value = p.audio_mode || "simple";
  el("prof-audio-system").checked = !!p.audio_system;
  el("prof-audio-mic").checked = !!p.audio_mic;
  el("prof-audio-exclude-input").value = p.excluded_audio_app || "";
  if (el("prof-audio-exclude-search")) el("prof-audio-exclude-search").value = "";
  renderExcludeAppPicker();
  populateAudioDeviceSelects(p.system_device_id || "", p.mic_device_id || "");
  el("prof-system-gain").value = String(Math.round((p.system_gain ?? 1) * 100));
  el("prof-mic-gain").value = String(Math.round((p.mic_gain ?? 1) * 100));
  el("prof-mic-control-mode").value = p.mic_control_mode || "open_mic";
  el("prof-mic-high-pass").checked = !!p.mic_high_pass;
  el("prof-mic-gate-enabled").checked = !!p.mic_noise_gate_enabled;
  const gateDb = Math.round(p.mic_gate_threshold_db ?? -40);
  el("prof-mic-gate-threshold").value = String(gateDb);
  el("prof-mic-gate-threshold-val").textContent = `${gateDb} dB`;
  el("prof-mic-gate-hold").value = String(p.mic_gate_hold_ms ?? 180);
  el("prof-mic-gate-release").value = String(p.mic_gate_release_ms ?? 150);
  syncMicGateMarkerUi();
  el("prof-merge-audio-tracks").checked = !!p.merge_audio_tracks;
  el("prof-record-preroll").checked = !!p.record_preroll;
  el("prof-live-preview").checked = !!p.live_preview;
  el("prof-live-preview-fps").value = String(p.live_preview_fps ?? 4);
  el("prof-health-warnings").checked = !!p.health_warnings;
  syncAudioModeUi();
  renderDraftAudioApps(p);
}

function commitEditingProfileFields() {
  const d = state.draftSettings;
  if (!d) return;
  const p = d.profiles.find((item) => item.id === state.editingProfileId);
  if (!p) return;
  p.name = el("prof-name").value.trim() || p.name;
  p.display_id = Number(el("prof-display").value) || 0;
  const isWinTarget = el("btn-prof-target-window").classList.contains("is-active");
  if (isWinTarget) {
    const opt = el("prof-window")?.selectedOptions?.[0];
    if (opt && opt.dataset.exe) {
      p.capture_target = {
        kind: "window",
        exe_name: opt.dataset.exe,
        title_hint: opt.dataset.title || null,
        hwnd: opt.dataset.hwnd ? Number(opt.dataset.hwnd) : null,
      };
    }
  } else {
    p.capture_target = { kind: "display", display_id: p.display_id };
  }
  p.resolution_scale = Number(el("prof-res-scale").value) || 1.0;
  p.encoder_load = el("prof-encoder-load").value || "balanced";
  p.replay_length_s = Number(el("prof-replay-s").value) || 45;
  p.keyframe_interval_s = Number(el("prof-keyframe-s").value) || 1;
  p.bitrate_mbps = Number(el("prof-bitrate-mbps").value) || 40;
  p.cap_fps = el("prof-cap-fps").value ? Number(el("prof-cap-fps").value) : null;
  p.codec_preference = el("prof-codec").value || "auto";
  p.audio_mode = el("prof-audio-mode").value || "simple";
  p.audio_system = el("prof-audio-system").checked;
  p.audio_mic = el("prof-audio-mic").checked;
  const sysDev = el("prof-system-device").value.trim();
  const micDev = el("prof-mic-device").value.trim();
  const exclApp = el("prof-audio-exclude-input").value.trim();
  p.system_device_id = sysDev ? sysDev : null;
  p.mic_device_id = micDev ? micDev : null;
  p.excluded_audio_app = exclApp ? exclApp : null;
  p.system_gain = Math.max(0, Math.min(200, Number(el("prof-system-gain").value) || 100)) / 100;
  p.mic_gain = Math.max(0, Math.min(200, Number(el("prof-mic-gain").value) || 100)) / 100;
  p.mic_control_mode = el("prof-mic-control-mode").value || "open_mic";
  p.mic_high_pass = el("prof-mic-high-pass").checked;
  p.mic_noise_gate_enabled = el("prof-mic-gate-enabled").checked;
  p.mic_gate_threshold_db = Math.max(-70, Math.min(-10, Number(el("prof-mic-gate-threshold").value) || -40));
  p.mic_gate_hold_ms = Math.max(20, Math.min(1000, Number(el("prof-mic-gate-hold").value) || 180));
  p.mic_gate_release_ms = Math.max(20, Math.min(1000, Number(el("prof-mic-gate-release").value) || 150));
  p.merge_audio_tracks = el("prof-merge-audio-tracks").checked;
  p.record_preroll = el("prof-record-preroll").checked;
  p.live_preview = el("prof-live-preview").checked;
  p.live_preview_fps = Math.max(1, Math.min(10, Number(el("prof-live-preview-fps").value) || 4));
  p.health_warnings = el("prof-health-warnings").checked;
}

function syncAutoCopyAutoDiscordUi() {
  const enabled = el("set-auto-discord").checked;
  const wrap = el("set-auto-copy-auto-discord-wrap");
  const chk = el("set-auto-copy-auto-discord");
  chk.disabled = !enabled;
  wrap.classList.toggle("is-disabled", !enabled);
}

function syncCleanStorageUi() {
  const clean = el("set-clean-clip-folder").checked;
  const wrap = el("set-data-folder-wrap");
  wrap.classList.toggle("is-disabled", !clean);
  el("set-data-folder").disabled = !clean;
  el("btn-browse-data-folder").disabled = !clean;
  el("set-shot-folder").placeholder = clean
    ? "Default: <Data Folder>\\screenshots\\YYYY-MM-DD"
    : "Default: <Clips Folder>\\screenshots\\YYYY-MM-DD";
}

function syncAudioModeUi() {
  const mode = el("prof-audio-mode").value;
  const isSimple = mode === "simple";
  const isExclude = mode === "exclude_app";
  const isAdvanced = mode === "advanced";
  el("prof-audio-simple-wrap").classList.toggle("hidden", !isSimple);
  el("prof-audio-exclude-wrap").classList.toggle("hidden", !isExclude);
  el("prof-audio-advanced-wrap").classList.toggle("hidden", !isAdvanced);

  const sysSel = el("prof-system-device");
  const sysNote = el("prof-system-device-note");
  sysSel.disabled = !isSimple;
  if (isSimple) {
    sysNote.textContent =
      "Falls back to Default Windows automatically if the selected device is unplugged at start.";
  } else {
    sysNote.textContent =
      "N/A — Windows virtual process loopback captures the system mixer and cannot bind to one physical output device.";
  }
}

function populateAudioDeviceSelects(selectedOutputId, selectedInputId) {
  const outSel = el("prof-system-device");
  const inSel = el("prof-mic-device");
  const devices = state.audioDevices;

  const fill = (sel, items, selectedId) => {
    const prev = selectedId ?? sel.value ?? "";
    sel.innerHTML = "";
    const defOpt = document.createElement("option");
    defOpt.value = "";
    defOpt.textContent = "Default Windows";
    sel.appendChild(defOpt);
    if (Array.isArray(items)) {
      for (const dev of items) {
        const opt = document.createElement("option");
        opt.value = dev.id;
        opt.textContent = dev.is_default ? `${dev.name} (Default)` : dev.name;
        sel.appendChild(opt);
      }
    }
    if (prev && !Array.from(sel.options).some((o) => o.value === prev)) {
      const missingOpt = document.createElement("option");
      missingOpt.value = prev;
      missingOpt.textContent = "Disconnected device (will fall back)";
      sel.appendChild(missingOpt);
    }
    sel.value = prev;
  };

  fill(outSel, devices?.outputs, selectedOutputId);
  fill(inSel, devices?.inputs, selectedInputId);
}

async function refreshAudioDevicesList() {
  try {
    const dto = await invoke("list_audio_devices");
    state.audioDevices = dto;
    const p = state.draftSettings?.profiles?.find((item) => item.id === state.editingProfileId);
    populateAudioDeviceSelects(
      p?.system_device_id ?? el("prof-system-device").value ?? "",
      p?.mic_device_id ?? el("prof-mic-device").value ?? ""
    );
    if (!dto.supported_process_loopback) {
      el("prof-audio-exclude-note").textContent =
        "Requires Windows 11 build 20348+ — will fall back to System loopback on this OS.";
    }
  } catch (err) {
    showToast("Audio device list failed", String(err), { error: true });
  }
}

function resetVuBars() {
  const outBar = el("vu-output-bar");
  const inBar = el("vu-input-bar");
  if (outBar) outBar.style.width = "0%";
  if (inBar) inBar.style.width = "0%";
}

async function syncAudioMeter() {
  const modalOpen = !el("settings-modal").classList.contains("hidden");
  if (!modalOpen || state.activeSettingsTab !== "audio") {
    stopAudioMeterNow();
    return;
  }
  const mode = el("prof-audio-mode").value || "simple";
  const monitorOutput = mode === "simple" ? el("prof-audio-system").checked : mode === "exclude_app";
  const monitorInput = el("prof-audio-mic").checked;
  const outputDeviceId =
    mode === "simple" && el("prof-system-device").value.trim()
      ? el("prof-system-device").value.trim()
      : null;
  const inputDeviceId = el("prof-mic-device").value.trim() || null;

  if (!monitorOutput && !monitorInput) {
    stopAudioMeterNow();
    return;
  }
  state.audioMeterRunning = true;
  try {
    await invoke("start_audio_meter", {
      outputDeviceId,
      inputDeviceId,
      monitorOutput,
      monitorInput,
    });
  } catch (_) {
    state.audioMeterRunning = false;
  }
}

function stopAudioMeterNow() {
  resetVuBars();
  if (!state.audioMeterRunning) return;
  state.audioMeterRunning = false;
  invoke("stop_audio_meter").catch(() => {});
}

function renderDraftAudioApps(profile) {
  const list = el("prof-audio-apps-list");
  list.innerHTML = "";
  const apps = profile?.audio_apps || [];
  if (apps.length === 0) {
    const empty = document.createElement("span");
    empty.className = "setting-caption";
    empty.textContent = "No target apps added yet.";
    list.appendChild(empty);
    return;
  }
  for (const appName of apps) {
    const chip = document.createElement("span");
    chip.className = "app-chip";
    const label = document.createElement("span");
    label.textContent = appName;
    const rem = document.createElement("button");
    rem.type = "button";
    rem.textContent = "✕";
    rem.setAttribute("aria-label", `Remove ${appName}`);
    rem.addEventListener("click", () => {
      profile.audio_apps = profile.audio_apps.filter((a) => a !== appName);
      renderDraftAudioApps(profile);
    });
    chip.appendChild(label);
    chip.appendChild(rem);
    list.appendChild(chip);
  }
}

const COMMON_EXCLUDE_APPS = [
  { exe: "spotify.exe", name: "Spotify" },
  { exe: "discord.exe", name: "Discord" },
  { exe: "chrome.exe", name: "Google Chrome" },
  { exe: "msedge.exe", name: "Microsoft Edge" },
  { exe: "firefox.exe", name: "Firefox" },
  { exe: "brave.exe", name: "Brave" },
  { exe: "opera.exe", name: "Opera" },
  { exe: "vlc.exe", name: "VLC" },
];

function normalizeExeInput(raw) {
  const trimmed = (raw || "").trim().toLowerCase();
  if (!trimmed) return "";
  const base = trimmed.split(/[\\/]/).pop() || trimmed;
  if (!base) return "";
  return base.endsWith(".exe") ? base : `${base}.exe`;
}

function getExcludeAppCandidates() {
  const apps = state.audioProcesses?.apps;
  if (Array.isArray(apps) && apps.length > 0) {
    return apps;
  }
  const seen = new Set();
  const fallback = [];
  for (const proc of state.audioProcesses?.processes || []) {
    const exe = normalizeExeInput(proc.name);
    if (!exe || seen.has(exe)) continue;
    seen.add(exe);
    fallback.push({
      exe_name: exe,
      display_name: proc.name,
      pid: proc.pid,
      has_audio_session: false,
      has_window: false,
    });
  }
  return fallback;
}

function setExcludedAudioApp(rawExe) {
  const norm = normalizeExeInput(rawExe);
  const input = el("prof-audio-exclude-input");
  if (input) input.value = norm;
  const p = state.draftSettings?.profiles?.find((item) => item.id === state.editingProfileId);
  if (p) {
    p.excluded_audio_app = norm || null;
  }
  const search = el("prof-audio-exclude-search");
  if (search && norm) {
    search.value = "";
  }
  renderExcludeAppPicker();
}

function resolveFriendlyExcludeName(exe, candidates) {
  const found = candidates.find((c) => c.exe_name === exe);
  if (found) return found.display_name;
  const common = COMMON_EXCLUDE_APPS.find((c) => c.exe === exe);
  if (common) return common.name;
  return exe.replace(/\.exe$/i, "");
}

function renderExcludeAppPicker() {
  const selectedEl = el("prof-audio-exclude-selected");
  const listEl = el("prof-audio-exclude-list");
  if (!selectedEl || !listEl) return;

  const candidates = getExcludeAppCandidates();
  const selectedExe = normalizeExeInput(el("prof-audio-exclude-input")?.value || "");
  const rawSearch = (el("prof-audio-exclude-search")?.value || "").trim();
  const query = rawSearch.toLowerCase();
  const showBg = !!el("chk-prof-exclude-show-bg")?.checked;

  // 1. Current selection card
  selectedEl.innerHTML = "";
  if (!selectedExe) {
    const empty = document.createElement("span");
    empty.className = "exclude-selected-empty";
    empty.textContent = "No app excluded — capturing full System audio.";
    selectedEl.appendChild(empty);
  } else {
    const matched = candidates.find((c) => c.exe_name === selectedExe);
    const info = document.createElement("div");
    info.className = "exclude-selected-info";

    const titleRow = document.createElement("div");
    titleRow.className = "exclude-selected-title-row";

    const name = document.createElement("span");
    name.className = "exclude-selected-name";
    name.textContent = resolveFriendlyExcludeName(selectedExe, candidates);

    const pill = document.createElement("span");
    if (matched?.has_audio_session) {
      pill.className = "exclude-status-pill is-audio";
      pill.textContent = "Audio active";
    } else if (matched) {
      pill.className = "exclude-status-pill is-running";
      pill.textContent = "Running";
    } else {
      pill.className = "exclude-status-pill is-waiting";
      pill.textContent = "Not running · auto hot-switch";
    }

    titleRow.appendChild(name);
    titleRow.appendChild(pill);

    const exeSpan = document.createElement("span");
    exeSpan.className = "exclude-selected-exe";
    exeSpan.textContent = selectedExe;

    info.appendChild(titleRow);
    info.appendChild(exeSpan);

    const clearBtn = document.createElement("button");
    clearBtn.type = "button";
    clearBtn.id = "btn-prof-clear-exclude-app";
    clearBtn.className = "btn btn-ghost btn-xs";
    clearBtn.textContent = "✕ Clear";
    clearBtn.addEventListener("click", () => setExcludedAudioApp(""));

    selectedEl.appendChild(info);
    selectedEl.appendChild(clearBtn);
  }

  // 2. Filtered grouped list
  listEl.innerHTML = "";
  const matchesQuery = (displayName, exe) =>
    !query ||
    displayName.toLowerCase().includes(query) ||
    exe.toLowerCase().includes(query);

  const audioApps = candidates.filter(
    (c) => c.has_audio_session && matchesQuery(c.display_name, c.exe_name)
  );
  const openApps = candidates.filter(
    (c) => !c.has_audio_session && c.has_window && matchesQuery(c.display_name, c.exe_name)
  );
  const bgApps = candidates.filter(
    (c) => !c.has_audio_session && !c.has_window && matchesQuery(c.display_name, c.exe_name)
  );
  const listedExes = new Set([...audioApps, ...openApps, ...bgApps].map((c) => c.exe_name));

  const appendGroupLabel = (text) => {
    const label = document.createElement("div");
    label.className = "exclude-group-label";
    label.textContent = text;
    listEl.appendChild(label);
  };

  const appendAppRow = (app, badgeText = null, badgeClass = "") => {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.role = "option";
    const isSelected = app.exe_name === selectedExe;
    btn.className = `exclude-app-row${isSelected ? " is-selected" : ""}`;
    btn.setAttribute("aria-selected", String(isSelected));

    const main = document.createElement("div");
    main.className = "exclude-app-row-main";

    const name = document.createElement("span");
    name.className = "exclude-app-name";
    name.textContent = app.display_name;
    main.appendChild(name);

    const exe = document.createElement("span");
    exe.className = "exclude-app-exe";
    exe.textContent = app.exe_name;
    main.appendChild(exe);

    btn.appendChild(main);

    if (badgeText) {
      const badge = document.createElement("span");
      badge.className = `exclude-status-pill ${badgeClass}`;
      badge.textContent = badgeText;
      btn.appendChild(badge);
    }

    btn.addEventListener("click", () => setExcludedAudioApp(app.exe_name));
    listEl.appendChild(btn);
  };

  // Custom entry row when search looks like an exe/app not already listed
  const customExe = query ? normalizeExeInput(rawSearch) : "";
  if (customExe && !listedExes.has(customExe) && !COMMON_EXCLUDE_APPS.some((c) => c.exe === customExe)) {
    appendAppRow(
      { exe_name: customExe, display_name: `Use "${customExe}"` },
      "Auto hot-switch",
      "is-waiting"
    );
  }

  if (audioApps.length > 0) {
    appendGroupLabel("Active Audio");
    for (const app of audioApps) {
      appendAppRow(app, "Audio", "is-audio");
    }
  }

  if (openApps.length > 0) {
    appendGroupLabel("Open Apps");
    for (const app of openApps) {
      appendAppRow(app, "Open", "is-running");
    }
  }

  const commonFiltered = COMMON_EXCLUDE_APPS.filter(
    (c) => !listedExes.has(c.exe) && matchesQuery(c.name, c.exe)
  );
  if (commonFiltered.length > 0) {
    appendGroupLabel("Common Apps");
    const chips = document.createElement("div");
    chips.className = "exclude-quick-chips";
    for (const item of commonFiltered) {
      const chip = document.createElement("button");
      chip.type = "button";
      const isSelected = item.exe === selectedExe;
      chip.className = `exclude-quick-chip${isSelected ? " is-selected" : ""}`;
      chip.textContent = item.name;
      chip.title = item.exe;
      chip.addEventListener("click", () => setExcludedAudioApp(item.exe));
      chips.appendChild(chip);
    }
    listEl.appendChild(chips);
  }

  if ((showBg || query) && bgApps.length > 0) {
    appendGroupLabel("Background Processes");
    for (const app of bgApps) {
      appendAppRow(app);
    }
  }

  if (listEl.children.length === 0) {
    const empty = document.createElement("div");
    empty.className = "setting-caption";
    empty.style.padding = "6px 8px";
    empty.textContent = "No matching apps found.";
    listEl.appendChild(empty);
  }
}

async function refreshAudioProcessesList() {
  try {
    const dto = await invoke("list_audio_processes");
    state.audioProcesses = dto;
    const appSel = el("prof-audio-app-select");
    if (appSel) {
      appSel.innerHTML = "";
      const seen = new Set();
      for (const proc of dto.processes) {
        const key = proc.name.toLowerCase();
        if (seen.has(key)) continue;
        seen.add(key);
        const opt = document.createElement("option");
        opt.value = proc.name;
        opt.textContent = `${proc.name} (PID ${proc.pid})`;
        appSel.appendChild(opt);
      }
    }
    renderExcludeAppPicker();
    el("prof-audio-win11-note").textContent = dto.supported
      ? "Per-app stems replace system loopback so Discord voice chat is never recorded twice."
      : "Per-app audio requires Windows 11 build 20348+ — will fall back to System loopback on this OS.";
    el("prof-audio-exclude-note").textContent = dto.supported
      ? "Windows OS limit: 1 target process tree per session. If the app isn't running yet, standard System loopback is used and automatically hot-switches when it launches, closes, or restarts."
      : "Exclude 1 App requires Windows 11 build 20348+ — will fall back to System loopback on this OS.";
  } catch (err) {
    el("prof-audio-win11-note").textContent = `Could not enumerate processes: ${err}`;
  }
}

async function openPeekModal() {
  try {
    showToast("Peeking buffer", "Preparing read-only 720p preview from sealed segments…");
    const mp4Path = await invoke("peek_buffer");
    const video = el("peek-video");
    video.src = `${convertFileSrc(mp4Path)}?t=${Date.now()}`;
    el("peek-modal").classList.remove("hidden");
  } catch (err) {
    showToast("Cannot peek buffer", String(err), { error: true });
  }
}

function closePeekModal() {
  const video = el("peek-video");
  video.pause();
  video.removeAttribute("src");
  el("peek-modal").classList.add("hidden");
}

async function renderTonemapComparison() {
  if (state.selectedClipId === null) return;
  const video = el("preview-video");
  const timeS = !video.classList.contains("hidden") && Number.isFinite(video.currentTime)
    ? video.currentTime
    : Math.max(0, state.trimStartS || 0);
  el("compare-time-label").textContent = `${timeS.toFixed(1)}s`;
  try {
    const dto = await invoke("render_tonemap_compare", {
      clipId: state.selectedClipId,
      timeS,
      leftCurve: el("compare-left-curve").value,
      leftSdrWhite: Number(el("compare-left-white").value) || 203,
      rightCurve: el("compare-right-curve").value,
      rightSdrWhite: Number(el("compare-right-white").value) || 203,
    });
    const bust = `?t=${Date.now()}`;
    el("compare-left-img").src = convertFileSrc(dto.left_path) + bust;
    el("compare-right-img").src = convertFileSrc(dto.right_path) + bust;
  } catch (err) {
    showToast("Tonemap comparison failed", String(err), { error: true });
  }
}

function openCompareModal() {
  if (state.selectedClipId === null) return;
  el("compare-left-curve").value = "clip";
  el("compare-right-curve").value = el("tonemap-curve").value || "hable";
  const curWhite = el("tonemap-sdr-white").value || "203";
  el("compare-left-white").value = curWhite;
  el("compare-right-white").value = curWhite;
  el("compare-modal").classList.remove("hidden");
  renderTonemapComparison();
}

function renderDraftGameAliases() {
  const list = el("settings-game-aliases-list");
  if (!list || !state.draftSettings) return;
  const aliases = state.draftSettings.game_aliases || {};
  const entries = Object.entries(aliases).sort(([a], [b]) => a.localeCompare(b));
  list.innerHTML = "";
  if (entries.length === 0) {
    const empty = document.createElement("div");
    empty.className = "setting-caption";
    empty.textContent = "No saved aliases yet. Edit any clip's game tag or add one below.";
    list.appendChild(empty);
    return;
  }
  for (const [exe, game] of entries) {
    const row = document.createElement("div");
    row.className = "game-alias-row";
    const exeSpan = document.createElement("span");
    exeSpan.className = "game-alias-exe";
    exeSpan.textContent = exe;
    const arrow = document.createElement("span");
    arrow.className = "game-alias-arrow";
    arrow.textContent = "→";
    const nameSpan = document.createElement("span");
    nameSpan.className = "game-alias-name";
    nameSpan.textContent = game;
    const rm = document.createElement("button");
    rm.type = "button";
    rm.className = "btn btn-ghost btn-xs";
    rm.textContent = "Remove";
    rm.addEventListener("click", () => {
      delete state.draftSettings.game_aliases[exe];
      renderDraftGameAliases();
    });
    row.appendChild(exeSpan);
    row.appendChild(arrow);
    row.appendChild(nameSpan);
    row.appendChild(rm);
    list.appendChild(row);
  }
}

function closeCompareModal() {
  el("compare-modal").classList.add("hidden");
}

function collectDraftSettingsFromDom() {
  commitEditingProfileFields();
  const d = state.draftSettings;
  const mib = 1024 * 1024;
  d.storage.clip_folder = el("set-clip-folder").value.trim() || d.storage.clip_folder;
  d.storage.clean_clip_folder = el("set-clean-clip-folder").checked;
  const dataDir = el("set-data-folder").value.trim();
  d.storage.data_folder = dataDir ? dataDir : null;
  const shotDir = el("set-shot-folder").value.trim();
  d.storage.screenshot_folder = shotDir ? shotDir : null;
  const daysRaw = el("set-proxy-days").value.trim();
  d.storage.proxy_retention_days = daysRaw === "" ? null : Math.max(0, Number(daysRaw) || 0);
  d.storage.free_space_floor_gib = Math.max(0, Number(el("set-free-floor-gib").value) || 0);
  const quotaRaw = el("set-clip-quota-gib").value.trim();
  d.storage.clip_quota_gib = quotaRaw === "" ? null : Math.max(5, Math.min(10000, Number(quotaRaw) || 5));
  d.storage.detect_active_app = el("set-detect-active-app").checked;
  d.storage.game_subfolders = el("set-game-subfolders").checked;

  d.exports.auto_copy_discord_export = el("set-auto-copy-discord").checked;
  d.exports.auto_discord_on_save = el("set-auto-discord").checked;
  d.exports.auto_copy_auto_discord = el("set-auto-copy-auto-discord").checked;
  d.exports.allow_while_buffering = el("set-allow-buffering").checked;
  d.exports.default_discord_plan = el("set-discord-plan").value;
  d.exports.tiktok_reframe = el("set-tiktok-reframe").value;
  d.exports.default_tonemap_curve = el("set-tonemap-curve").value;
  d.exports.export_acceleration = el("set-export-accel").value || "auto";
  d.exports.upload_caps.free_bytes = Math.max(1, Number(el("set-cap-free").value) || 10) * mib;
  d.exports.upload_caps.nitro_basic_bytes =
    Math.max(1, Number(el("set-cap-nitro-basic").value) || 50) * mib;
  d.exports.upload_caps.nitro_bytes = Math.max(1, Number(el("set-cap-nitro").value) || 500) * mib;

  const optDir = (id) => {
    const v = el(id).value.trim();
    return v ? v : null;
  };
  d.exports.destinations = {
    discord_dir: optDir("set-dest-discord"),
    discord_dont_ask: el("set-dontask-discord").checked,
    youtube_dir: optDir("set-dest-youtube"),
    youtube_dont_ask: el("set-dontask-youtube").checked,
    tiktok_dir: optDir("set-dest-tiktok"),
    tiktok_dont_ask: el("set-dontask-tiktok").checked,
    custom_dir: optDir("set-dest-custom"),
    custom_dont_ask: el("set-dontask-custom").checked,
  };

  d.hotkeys = {
    save_clip: el("hk-save-clip").value.trim(),
    toggle_recording: el("hk-toggle-rec").value.trim(),
    screenshot_full: el("hk-shot-full").value.trim(),
    screenshot_region: el("hk-shot-region").value.trim(),
    open_library: el("hk-open-lib").value.trim(),
    mic_control: el("hk-mic-control").value.trim(),
  };

  d.startup = {
    launch_at_login: el("set-launch-login").checked,
    start_buffering_on_launch: el("set-start-buffer").checked,
    start_minimized_to_tray: el("set-start-minimized").checked,
    pause_on_battery: el("set-pause-battery").checked,
    check_updates_on_startup: el("set-check-updates-startup").checked,
  };
  d.capture = {
    ...(d.capture || {}),
    show_capture_border: el("set-show-capture-border").checked,
    hide_from_capture: el("set-hide-from-capture").checked,
  };
  d.sound = {
    sound_cues_enabled: el("set-sound-cues-enabled").checked,
    sound_cues_volume: Math.max(0, Math.min(100, Number(el("set-sound-cues-volume").value) || 0)) / 100,
  };
  return d;
}

function normalizeClientBind(raw) {
  const parts = raw
    .split("+")
    .map((p) => p.trim().toLowerCase())
    .filter(Boolean);
  const mods = ["ctrl", "shift", "alt", "win"].filter((m) => parts.includes(m));
  const rest = parts.filter((p) => !["ctrl", "control", "shift", "alt", "win", "windows", "super", "meta"].includes(p));
  return [...mods, ...rest].join("+");
}

function refreshHotkeyConflictBanner() {
  const inputs = [
    ["Save Clip", el("hk-save-clip").value],
    ["Toggle Recording", el("hk-toggle-rec").value],
    ["Screenshot Full", el("hk-shot-full").value],
    ["Screenshot Region", el("hk-shot-region").value],
    ["Open Library", el("hk-open-lib").value],
    ["Mic Control", el("hk-mic-control").value],
  ];
  const seen = new Map();
  for (const [label, val] of inputs) {
    const norm = normalizeClientBind(val);
    if (!norm) continue;
    if (!seen.has(norm)) seen.set(norm, []);
    seen.get(norm).push(label);
  }
  const conflicts = Array.from(seen.entries()).filter(([, labels]) => labels.length >= 2);
  const banner = el("hk-conflict-banner");
  if (conflicts.length === 0) {
    banner.classList.add("hidden");
    banner.textContent = "";
  } else {
    banner.classList.remove("hidden");
    banner.textContent = conflicts
      .map(([bind, labels]) => `Conflict on "${bind}": ${labels.join(" & ")}`)
      .join(" · ");
  }
}

function stopHotkeyRecording() {
  if (!state.recordingInputId) return;
  document.querySelectorAll(".hk-record-btn").forEach((b) => {
    b.classList.remove("is-recording");
    b.textContent = "Record";
  });
  state.recordingInputId = null;
}

function eventToBindString(e, mouseBtn = null) {
  const parts = [];
  if (e.ctrlKey) parts.push("Ctrl");
  if (e.shiftKey) parts.push("Shift");
  if (e.altKey) parts.push("Alt");
  if (e.metaKey) parts.push("Win");

  if (mouseBtn !== null) {
    const map = { 1: "Mouse3", 3: "Mouse4", 4: "Mouse5" };
    if (!map[mouseBtn]) return null;
    parts.push(map[mouseBtn]);
    return parts.join("+");
  }

  const key = e.key;
  const code = e.code || "";
  if (["Control", "Shift", "Alt", "Meta"].includes(key)) return null;
  if (/^Numpad[0-9]$/.test(code)) {
    parts.push(code);
  } else if (
    ["NumpadAdd", "NumpadSubtract", "NumpadMultiply", "NumpadDivide", "NumpadDecimal"].includes(
      code
    )
  ) {
    parts.push(code);
  } else if (code === "NumpadEnter") {
    parts.push("Enter");
  } else if (/^F([1-9]|1[0-9]|2[0-4])$/i.test(key)) {
    parts.push(key.toUpperCase());
  } else if (key === " ") {
    parts.push("Space");
  } else if (key === "PrintScreen") {
    parts.push("PrintScreen");
  } else if (key.startsWith("Arrow")) {
    parts.push(key.slice(5));
  } else if (key.length === 1) {
    parts.push(key.toUpperCase());
  } else {
    parts.push(key);
  }
  return parts.join("+");
}

function bindSettingsEvents() {
  el("profile-select").addEventListener("change", async (e) => {
    try {
      const snap = await invoke("set_active_profile", { profileId: e.target.value });
      applySettingsSnapshot(snap);
      showToast("Profile switched", snap.settings.profiles.find((p) => p.id === snap.settings.active_profile_id)?.name || "");
    } catch (err) {
      showToast("Profile switch failed", String(err), { error: true });
    }
  });

  el("btn-settings-toggle").addEventListener("click", openSettingsModal);
  el("btn-settings-close").addEventListener("click", closeSettingsModal);
  el("btn-settings-cancel").addEventListener("click", closeSettingsModal);

  document.querySelectorAll(".settings-nav-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      stopHotkeyRecording();
      const tab = btn.dataset.settingsTab;
      state.activeSettingsTab = tab;
      document.querySelectorAll(".settings-nav-btn").forEach((b) => b.classList.toggle("is-active", b === btn));
      document.querySelectorAll(".settings-pane").forEach((pane) => {
        pane.classList.toggle("hidden", pane.id !== `settings-tab-${tab}`);
      });
      syncAudioMeter();
    });
  });

  window.addEventListener("beforeunload", stopAudioMeterNow);

  el("btn-banner-dismiss").addEventListener("click", hideStateBanner);
  el("btn-live-preview").addEventListener("click", () => {
    setLivePreviewVisible(!state.livePreviewVisible, true);
  });
  el("btn-close-live-preview").addEventListener("click", () => {
    setLivePreviewVisible(false, true);
  });
  el("btn-peek-buffer").addEventListener("click", openPeekModal);
  el("btn-peek-close").addEventListener("click", closePeekModal);
  el("btn-compare-tonemap").addEventListener("click", openCompareModal);
  el("btn-compare-close").addEventListener("click", closeCompareModal);
  el("btn-compare-render").addEventListener("click", renderTonemapComparison);
  el("btn-compare-apply").addEventListener("click", () => {
    el("tonemap-curve").value = el("compare-right-curve").value;
    el("tonemap-sdr-white").value = el("compare-right-white").value;
    closeCompareModal();
    showToast("Tonemap updated", `Applied ${el("tonemap-curve").value} curve to export settings.`);
  });

  el("prof-audio-mode").addEventListener("change", () => {
    syncAudioModeUi();
    syncAudioMeter();
  });
  el("prof-audio-system").addEventListener("change", syncAudioMeter);
  el("prof-audio-mic").addEventListener("change", syncAudioMeter);
  el("prof-system-device").addEventListener("change", syncAudioMeter);
  el("prof-mic-device").addEventListener("change", syncAudioMeter);
  el("btn-audio-refresh-devices").addEventListener("click", refreshAudioDevicesList);
  el("btn-prof-refresh-exclude-apps").addEventListener("click", refreshAudioProcessesList);
  el("btn-prof-browse-exclude-app").addEventListener("click", async () => {
    try {
      const exe = await invoke("pick_exe_file");
      if (exe) setExcludedAudioApp(exe);
    } catch (err) {
      showToast("Browse failed", String(err), { error: true });
    }
  });
  el("prof-audio-exclude-search").addEventListener("input", renderExcludeAppPicker);
  el("prof-audio-exclude-search").addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      const firstRow = el("prof-audio-exclude-list")?.querySelector(".exclude-app-row");
      if (firstRow) {
        firstRow.click();
      } else {
        const val = e.target.value.trim();
        if (val) setExcludedAudioApp(val);
      }
    }
  });
  el("chk-prof-exclude-show-bg").addEventListener("change", renderExcludeAppPicker);
  el("set-auto-discord").addEventListener("change", syncAutoCopyAutoDiscordUi);
  el("set-sound-cues-volume").addEventListener("input", (e) => {
    const val = Math.max(0, Math.min(100, Number(e.target.value) || 0));
    el("set-sound-cues-volume-val").textContent = `${val}%`;
  });
  el("btn-test-sound-cue").addEventListener("click", async () => {
    const cue = el("set-sound-cue-preview").value || "save_clip";
    const volume = Math.max(0, Math.min(100, Number(el("set-sound-cues-volume").value) || 0)) / 100;
    try {
      await invoke("test_sound_cue", { cue, volume });
    } catch (err) {
      showToast("Sound test failed", String(err), { error: true });
    }
  });
  el("btn-prof-refresh-apps").addEventListener("click", refreshAudioProcessesList);
  el("btn-prof-add-app").addEventListener("click", () => {
    const d = state.draftSettings;
    const p = d?.profiles?.find((item) => item.id === state.editingProfileId);
    const chosen = el("prof-audio-app-select").value;
    if (!p || !chosen) return;
    p.audio_apps = p.audio_apps || [];
    if (!p.audio_apps.some((a) => a.toLowerCase() === chosen.toLowerCase())) {
      p.audio_apps.push(chosen);
      renderDraftAudioApps(p);
    }
  });

  el("btn-gen-test-pattern").addEventListener("click", async () => {
    try {
      const clip = await invoke("generate_test_pattern_clip");
      await refreshLibrary();
      closeSettingsModal();
      await selectClip(clip.id);
      showToast("HDR test pattern created", `${clip.title} indexed for tonemap calibration.`);
    } catch (err) {
      showToast("Test pattern failed", String(err), { error: true });
    }
  });

  for (const selId of ["set-profile-select", "audio-profile-select"]) {
    el(selId).addEventListener("change", (e) => {
      commitEditingProfileFields();
      state.editingProfileId = e.target.value;
      el("set-profile-select").value = state.editingProfileId;
      el("audio-profile-select").value = state.editingProfileId;
      loadEditingProfileFields();
      syncAudioMeter();
    });
  }

  el("prof-replay-s").addEventListener("input", (e) => {
    const secs = Number(e.target.value) || 45;
    el("prof-replay-val").textContent = `${secs}s`;
    el("prof-replay-caption").textContent = replayLatencyNote(secs);
  });

  el("btn-prof-new").addEventListener("click", () => {
    commitEditingProfileFields();
    const d = state.draftSettings;
    const id = `profile-${Date.now()}`;
    d.profiles.push({
      ...JSON.parse(JSON.stringify(d.profiles[0])),
      id,
      name: `Profile ${d.profiles.length + 1}`,
    });
    state.editingProfileId = id;
    populateSettingsModal();
  });

  el("btn-prof-dup").addEventListener("click", () => {
    commitEditingProfileFields();
    const d = state.draftSettings;
    const src = d.profiles.find((p) => p.id === state.editingProfileId) || d.profiles[0];
    const id = `profile-${Date.now()}`;
    d.profiles.push({
      ...JSON.parse(JSON.stringify(src)),
      id,
      name: `${src.name} Copy`,
    });
    state.editingProfileId = id;
    populateSettingsModal();
  });

  el("btn-prof-del").addEventListener("click", () => {
    const d = state.draftSettings;
    if (!d || d.profiles.length <= 1) return;
    d.profiles = d.profiles.filter((p) => p.id !== state.editingProfileId);
    if (d.active_profile_id === state.editingProfileId) {
      d.active_profile_id = d.profiles[0].id;
    }
    state.editingProfileId = d.profiles[0].id;
    populateSettingsModal();
  });

  el("btn-prof-target-display").addEventListener("click", () => {
    syncCaptureTargetUi(false);
  });
  el("btn-prof-target-window").addEventListener("click", () => {
    syncCaptureTargetUi(true);
    refreshCapturableWindows();
  });
  el("btn-prof-window-refresh").addEventListener("click", () => {
    const opt = el("prof-window")?.selectedOptions?.[0];
    const current = opt?.dataset?.exe
      ? {
          kind: "window",
          exe_name: opt.dataset.exe,
          title_hint: opt.dataset.title || null,
          hwnd: opt.dataset.hwnd ? Number(opt.dataset.hwnd) : null,
        }
      : null;
    refreshCapturableWindows(current);
  });
  el("prof-window").addEventListener("change", updateResolutionScalePreview);
  el("prof-display").addEventListener("change", updateResolutionScalePreview);
  el("prof-res-scale").addEventListener("change", updateResolutionScalePreview);

  el("btn-browse-clip-folder").addEventListener("click", async () => {
    const picked = await invoke("pick_folder", {
      defaultDir: el("set-clip-folder").value.trim() || null,
      title: "Choose Clips Folder",
    });
    if (picked) el("set-clip-folder").value = picked;
  });

  el("set-clean-clip-folder").addEventListener("change", syncCleanStorageUi);

  el("btn-browse-data-folder").addEventListener("click", async () => {
    const picked = await invoke("pick_folder", {
      defaultDir: el("set-data-folder").value.trim() || state.defaultDataFolder || null,
      title: "Choose Support / Data Folder",
    });
    if (picked) el("set-data-folder").value = picked;
  });

  el("btn-browse-shot-folder").addEventListener("click", async () => {
    const picked = await invoke("pick_folder", {
      defaultDir: el("set-shot-folder").value.trim() || null,
      title: "Choose Screenshot Folder",
    });
    if (picked) el("set-shot-folder").value = picked;
  });

  document.querySelectorAll("[data-browse-dest]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const targetId = btn.dataset.browseDest;
      const picked = await invoke("pick_folder", {
        defaultDir: el(targetId).value.trim() || null,
        title: "Choose Preset Export Folder",
      });
      if (picked) el(targetId).value = picked;
    });
  });

  const addDraftAlias = () => {
    if (!state.draftSettings) return;
    const rawExe = el("alias-exe-input").value.trim().toLowerCase();
    const rawGame = el("alias-game-input").value.trim();
    if (!rawExe || !rawGame) return;
    const exe = rawExe.endsWith(".exe") ? rawExe : `${rawExe}.exe`;
    if (!state.draftSettings.game_aliases) state.draftSettings.game_aliases = {};
    state.draftSettings.game_aliases[exe] = rawGame;
    el("alias-exe-input").value = "";
    el("alias-game-input").value = "";
    renderDraftGameAliases();
  };
  el("btn-add-game-alias").addEventListener("click", addDraftAlias);
  el("alias-game-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      addDraftAlias();
    }
  });

  el("btn-prune-proxies").addEventListener("click", async () => {
    const rawDays = el("set-proxy-days").value.trim();
    const days = rawDays === "" ? 0 : Math.max(0, Number(rawDays) || 0);
    try {
      const count = await invoke("prune_proxies_now", { days });
      showToast("Proxies pruned", `Removed ${count} cached 720p preview file(s).`);
    } catch (err) {
      showToast("Prune failed", String(err), { error: true });
    }
  });

  ["hk-save-clip", "hk-toggle-rec", "hk-shot-full", "hk-shot-region", "hk-open-lib"].forEach((id) => {
    el(id).addEventListener("input", refreshHotkeyConflictBanner);
  });

  document.querySelectorAll(".hk-record-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      const targetId = btn.dataset.hkRecord;
      if (state.recordingInputId === targetId) {
        stopHotkeyRecording();
        return;
      }
      stopHotkeyRecording();
      state.recordingInputId = targetId;
      btn.classList.add("is-recording");
      btn.textContent = "Press key / mouse…";
    });
  });

  window.addEventListener(
    "keydown",
    (e) => {
      if (!state.recordingInputId) return;
      e.preventDefault();
      e.stopPropagation();
      if (e.key === "Escape") {
        stopHotkeyRecording();
        return;
      }
      const bind = eventToBindString(e, null);
      if (bind) {
        el(state.recordingInputId).value = bind;
        stopHotkeyRecording();
        refreshHotkeyConflictBanner();
      }
    },
    true
  );

  window.addEventListener(
    "mousedown",
    (e) => {
      if (!state.recordingInputId) return;
      if (e.button === 1 || e.button === 3 || e.button === 4) {
        e.preventDefault();
        e.stopPropagation();
        const bind = eventToBindString(e, e.button);
        if (bind) {
          el(state.recordingInputId).value = bind;
          stopHotkeyRecording();
          refreshHotkeyConflictBanner();
        }
      }
    },
    true
  );

  window.addEventListener(
    "auxclick",
    (e) => {
      if (!state.recordingInputId) return;
      e.preventDefault();
      e.stopPropagation();
    },
    true
  );

  el("btn-hk-export").addEventListener("click", async () => {
    try {
      const savedPath = await invoke("export_hotkeys_file");
      if (savedPath) showToast("Hotkeys exported", savedPath);
    } catch (err) {
      showToast("Export hotkeys failed", String(err), { error: true });
    }
  });

  el("btn-hk-import").addEventListener("click", async () => {
    try {
      const snap = await invoke("import_hotkeys_file");
      if (snap) {
        applySettingsSnapshot(snap);
        if (state.draftSettings) {
          state.draftSettings.hotkeys = JSON.parse(JSON.stringify(snap.settings.hotkeys));
          populateSettingsModal();
        }
        showToast("Hotkeys imported", "Bindings applied globally.");
      }
    } catch (err) {
      showToast("Import hotkeys failed", String(err), { error: true });
    }
  });

  el("btn-hk-reset").addEventListener("click", () => {
    el("hk-save-clip").value = "F13";
    el("hk-toggle-rec").value = "F14";
    el("hk-shot-full").value = "F15";
    el("hk-shot-region").value = "F16";
    el("hk-open-lib").value = "Ctrl+Shift+B";
    el("hk-mic-control").value = "";
    refreshHotkeyConflictBanner();
  });

  el("btn-settings-save").addEventListener("click", async () => {
    try {
      const updated = collectDraftSettingsFromDom();
      const snap = await invoke("save_settings", { settings: updated });
      applySettingsSnapshot(snap);
      await refreshAppInfo();
      if (state.selectedClipId !== null) {
        const clip = state.clips.find((c) => c.id === state.selectedClipId);
        if (clip) updateOutputPathDefault(clip);
      }
      closeSettingsModal();
      if (snap.conflicts && snap.conflicts.length > 0) {
        showToast(
          "Settings saved (hotkey conflict)",
          snap.conflicts.map((c) => `${c.bind}: ${c.actions.join(", ")}`).join(" · "),
          { error: true }
        );
      } else {
        showToast("Settings saved", "Profile, hotkeys, and preferences updated.");
      }
    } catch (err) {
      showToast("Cannot save settings", String(err), { error: true });
    }
  });

  // Opt-in updater controls
  el("btn-update-banner-dismiss").addEventListener("click", () => {
    el("update-banner").classList.add("hidden");
  });

  el("btn-update-banner-view").addEventListener("click", () => {
    el("update-banner").classList.add("hidden");
    openSettingsModal();
    state.activeSettingsTab = "startup";
    document.querySelectorAll(".settings-nav-btn").forEach((b) => {
      b.classList.toggle("is-active", b.dataset.settingsTab === "startup");
    });
    document.querySelectorAll(".settings-pane").forEach((pane) => {
      pane.classList.toggle("hidden", pane.id !== "settings-tab-startup");
    });
    syncAudioMeter();
  });

  el("btn-check-updates").addEventListener("click", async () => {
    const btn = el("btn-check-updates");
    const statusText = el("update-status-text");
    btn.disabled = true;
    statusText.textContent = "Checking GitHub Releases…";
    state.verifiedUpdate = null;
    el("update-verified-row").classList.add("hidden");
    try {
      const info = await invoke("check_for_updates");
      state.updateInfo = info;
      renderUpdateDetails(info);
      if (info.update_available) {
        statusText.textContent = `New version ${info.latest_version} available.`;
      } else {
        statusText.textContent = `Up to date (${info.latest_version}).`;
      }
    } catch (err) {
      statusText.textContent = String(err);
      showToast("Update check failed", String(err), { error: true });
    } finally {
      btn.disabled = false;
    }
  });

  el("btn-open-release").addEventListener("click", async () => {
    const url = state.updateInfo?.release_url;
    if (!url) return;
    try {
      await invoke("open_external_url", { url });
    } catch (err) {
      showToast("Could not open release page", String(err), { error: true });
    }
  });

  el("btn-download-update").addEventListener("click", async () => {
    const info = state.updateInfo;
    if (!info || !info.installer_name || !info.installer_url || !info.sha256_url) return;
    const btn = el("btn-download-update");
    const statusText = el("update-status-text");
    btn.disabled = true;
    state.verifiedUpdate = null;
    el("update-verified-row").classList.add("hidden");
    statusText.textContent = `Downloading & verifying ${info.installer_name}…`;
    try {
      const verified = await invoke("download_and_verify_update", {
        installerName: info.installer_name,
        installerUrl: info.installer_url,
        sha256Url: info.sha256_url,
      });
      state.verifiedUpdate = verified;
      const shortHash = verified.sha256
        ? `${verified.sha256.slice(0, 12)}…${verified.sha256.slice(-8)}`
        : "";
      el("update-verified-hash").textContent = shortHash;
      el("update-verified-hash").title = verified.sha256 || "";
      el("update-verified-row").classList.remove("hidden");
      const mib = verified.bytes ? ` (${(verified.bytes / (1024 * 1024)).toFixed(1)} MiB)` : "";
      statusText.textContent = `Verified ${info.installer_name}${mib}. Ready to install.`;
      showToast("Update verified", "SHA-256 matches the official release checksum.");
    } catch (err) {
      state.verifiedUpdate = null;
      el("update-verified-row").classList.add("hidden");
      statusText.textContent = String(err);
      showToast("Update download failed", String(err), { error: true });
    } finally {
      btn.disabled = false;
    }
  });

  el("btn-install-update").addEventListener("click", async () => {
    if (!state.verifiedUpdate) return;
    const btn = el("btn-install-update");
    btn.disabled = true;
    try {
      await invoke("install_staged_update");
    } catch (err) {
      btn.disabled = false;
      showToast("Failed to launch installer", String(err), { error: true });
    }
  });

  // v0.7.0 Live Mic mute pill & DSP threshold marker
  el("btn-transport-mic-mute").addEventListener("click", async () => {
    try {
      const updated = await invoke("toggle_mic_mute");
      applyCaptureStatus(updated);
    } catch (err) {
      showToast("Mic toggle failed", String(err), { error: true });
    }
  });

  el("prof-mic-gate-threshold").addEventListener("input", () => {
    const val = Math.round(Number(el("prof-mic-gate-threshold").value) || -40);
    el("prof-mic-gate-threshold-val").textContent = `${val} dB`;
    syncMicGateMarkerUi();
  });
  el("prof-mic-gate-enabled").addEventListener("change", syncMicGateMarkerUi);

  // v0.7.0 Storage Quota & Prune Now
  el("set-clip-quota-gib").addEventListener("input", renderQuotaUsageUi);
  el("btn-prune-quota-now").addEventListener("click", async () => {
    const btn = el("btn-prune-quota-now");
    btn.disabled = true;
    try {
      const report = await invoke("prune_clips_to_quota_now");
      await refreshLibrary();
      await refreshStorageQuotaStatus();
      if (report.pruned_count > 0) {
        showToast(
          "Quota prune complete",
          `Moved ${report.pruned_count} clip(s) (${formatBytes(report.freed_bytes)}) to Recycle Bin.`
        );
      } else {
        showToast("Quota OK", "No clips needed to be moved.");
      }
    } catch (err) {
      showToast("Quota prune failed", String(err), { error: true });
    } finally {
      btn.disabled = false;
    }
  });

  // v0.7.0 Waveform click/drag seek
  const wfWrap = el("trim-waveform-wrap");
  if (wfWrap) {
    let wfSeeking = false;
    const seekFromPointer = (ev) => {
      const video = el("preview-video");
      if (!video || video.classList.contains("hidden") || state.trimDurationS <= 0.1) return;
      const rect = wfWrap.getBoundingClientRect();
      const ratio = Math.max(0, Math.min(1, (ev.clientX - rect.left) / Math.max(1, rect.width)));
      video.currentTime = ratio * state.trimDurationS;
      const playhead = el("trim-playhead");
      if (playhead) {
        playhead.style.left = `${ratio * 100}%`;
        playhead.classList.remove("hidden");
      }
    };
    wfWrap.addEventListener("pointerdown", (ev) => {
      if (ev.target.classList?.contains("trim-range-input")) return;
      wfSeeking = true;
      seekFromPointer(ev);
    });
    window.addEventListener("pointermove", (ev) => {
      if (wfSeeking) seekFromPointer(ev);
    });
    window.addEventListener("pointerup", () => {
      wfSeeking = false;
    });
  }

  // v0.7.0 NLE keyboard shortcuts inside Clip Inspector
  document.addEventListener("keydown", handleNlePlayerKeydown);
}

const STEM_COLORS = {
  system: "#38bdf8",
  mic: "#34d399",
  mix: "#a78bfa",
};

async function loadClipWaveform(clipId) {
  state.clipWaveform = null;
  state.hiddenWaveformStems = new Set();
  const legend = el("trim-waveform-legend");
  if (legend) {
    legend.innerHTML = "";
    legend.classList.add("hidden");
  }
  renderClipWaveform();
  try {
    const wf = await invoke("get_clip_waveform", { clipId });
    if (state.selectedClipId !== clipId) return;
    state.clipWaveform = wf;
    renderWaveformLegend(wf);
    renderClipWaveform();
  } catch {
    // Non-fatal: silently keep flat trim track if clip has no audio or FFmpeg fails.
  }
}

function renderWaveformLegend(wf) {
  const legend = el("trim-waveform-legend");
  if (!legend) return;
  legend.innerHTML = "";
  const stems = wf?.stems || [];
  if (stems.length === 0) {
    legend.classList.add("hidden");
    return;
  }
  for (const stem of stems) {
    const chip = document.createElement("button");
    chip.type = "button";
    chip.className = "waveform-chip";
    chip.dataset.stemIndex = String(stem.index);
    const color = STEM_COLORS[stem.kind] || "#38bdf8";
    const dot = document.createElement("span");
    dot.className = "waveform-dot";
    dot.style.background = color;
    const label = document.createElement("span");
    label.textContent = stem.title || stem.kind;
    chip.appendChild(dot);
    chip.appendChild(label);
    chip.addEventListener("click", () => {
      if (state.hiddenWaveformStems.has(stem.index)) {
        state.hiddenWaveformStems.delete(stem.index);
        chip.classList.remove("is-muted");
      } else {
        state.hiddenWaveformStems.add(stem.index);
        chip.classList.add("is-muted");
      }
      renderClipWaveform();
    });
    legend.appendChild(chip);
  }
  legend.classList.remove("hidden");
}

function renderClipWaveform() {
  const canvas = el("trim-waveform-canvas");
  if (!canvas) return;
  const rect = canvas.getBoundingClientRect();
  const width = Math.max(1, Math.round(rect.width || 320));
  const height = Math.max(1, Math.round(rect.height || 52));
  const dpr = window.devicePixelRatio || 1;
  canvas.width = Math.round(width * dpr);
  canvas.height = Math.round(height * dpr);
  const ctx = canvas.getContext("2d");
  ctx.scale(dpr, dpr);
  ctx.clearRect(0, 0, width, height);

  const stems = (state.clipWaveform?.stems || []).filter(
    (s) => !state.hiddenWaveformStems.has(s.index)
  );
  if (stems.length === 0) return;

  const lanes = stems.length;
  const laneH = height / lanes;
  stems.forEach((stem, laneIdx) => {
    const peaks = stem.peaks || [];
    if (peaks.length === 0) return;
    const color = STEM_COLORS[stem.kind] || "#38bdf8";
    const midY = laneIdx * laneH + laneH / 2;
    const maxAmp = Math.max(2, laneH * 0.44);
    const barW = Math.max(1, width / peaks.length);
    ctx.fillStyle = color;
    ctx.globalAlpha = lanes > 1 ? 0.85 : 0.9;
    for (let i = 0; i < peaks.length; i++) {
      const p = Math.max(0.03, Math.min(1, peaks[i] || 0));
      const h = p * maxAmp;
      const x = (i / peaks.length) * width;
      ctx.fillRect(x, midY - h, Math.max(1, barW - 0.5), h * 2);
    }
  });
  ctx.globalAlpha = 1;
}

let ratePillTimer = null;
function showPreviewRatePill(rate) {
  const pill = el("preview-rate-pill");
  if (!pill) return;
  pill.textContent = `${rate}×`;
  pill.classList.remove("hidden");
  clearTimeout(ratePillTimer);
  if (Math.abs(rate - 1) < 0.01) {
    ratePillTimer = setTimeout(() => pill.classList.add("hidden"), 700);
  }
}

function isTypingOrModalOpen(target) {
  if (target) {
    const tag = (target.tagName || "").toUpperCase();
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || target.isContentEditable) {
      return true;
    }
  }
  const modalIds = [
    "settings-modal",
    "peek-modal",
    "compare-modal",
    "rename-clip-form",
    "bulk-game-popover",
    "bulk-delete-confirm",
  ];
  return modalIds.some((id) => {
    const node = el(id);
    return node && !node.classList.contains("hidden");
  });
}

function handleNlePlayerKeydown(ev) {
  if (ev.ctrlKey || ev.metaKey || ev.altKey) return;
  if (state.view !== "clips" || state.selectedClipId === null) return;
  if (isTypingOrModalOpen(ev.target)) return;
  const video = el("preview-video");
  if (!video || video.classList.contains("hidden")) return;

  const key = ev.key;
  const dur = Number.isFinite(video.duration) ? video.duration : state.trimDurationS;
  const frameS = 1 / 60;

  if (key === " ") {
    ev.preventDefault();
    if (video.paused) {
      video.play().catch(() => {});
    } else {
      video.pause();
    }
  } else if (key === "i" || key === "I") {
    ev.preventDefault();
    if (ev.shiftKey) {
      video.currentTime = state.trimStartS;
    } else {
      state.trimStartS = Math.max(0, Math.min(video.currentTime, state.trimEndS - 0.1));
      el("trim-in-slider").value = String(state.trimStartS);
      updateTrimUI();
      scheduleRefreshFit();
    }
  } else if (key === "o" || key === "O") {
    ev.preventDefault();
    if (ev.shiftKey) {
      video.currentTime = state.trimEndS;
    } else {
      state.trimEndS = Math.min(state.trimDurationS, Math.max(video.currentTime, state.trimStartS + 0.1));
      el("trim-out-slider").value = String(state.trimEndS);
      updateTrimUI();
      scheduleRefreshFit();
    }
  } else if (key === ",") {
    ev.preventDefault();
    video.pause();
    video.currentTime = Math.max(0, video.currentTime - frameS);
  } else if (key === ".") {
    ev.preventDefault();
    video.pause();
    video.currentTime = Math.min(dur, video.currentTime + frameS);
  } else if (key === "j" || key === "J") {
    ev.preventDefault();
    video.playbackRate = 1;
    video.currentTime = Math.max(0, video.currentTime - 5);
    showPreviewRatePill(1);
  } else if (key === "k" || key === "K") {
    ev.preventDefault();
    video.pause();
    video.playbackRate = 1;
    showPreviewRatePill(1);
  } else if (key === "l" || key === "L") {
    ev.preventDefault();
    if (video.paused) {
      video.playbackRate = 1;
      video.play().catch(() => {});
    } else if (video.playbackRate < 1.4) {
      video.playbackRate = 1.5;
    } else if (video.playbackRate < 1.9) {
      video.playbackRate = 2;
    } else {
      video.playbackRate = 1;
    }
    showPreviewRatePill(video.playbackRate);
  } else if (key === "[") {
    ev.preventDefault();
    video.currentTime = Math.max(0, video.currentTime - 1);
  } else if (key === "]") {
    ev.preventDefault();
    video.currentTime = Math.min(dur, video.currentTime + 1);
  }
}

function dbToMeterPct(db) {
  return Math.max(0, Math.min(100, ((db + 70) / 70) * 100));
}

function syncMicGateMarkerUi() {
  const enabled = el("prof-mic-gate-enabled")?.checked;
  const threshDb = Math.max(-70, Math.min(-10, Number(el("prof-mic-gate-threshold")?.value) || -40));
  const marker = el("vu-mic-gate-marker");
  const zone = el("vu-mic-gate-zone");
  const pct = dbToMeterPct(threshDb);
  if (marker) {
    marker.classList.toggle("hidden", !enabled);
    marker.style.left = `${pct}%`;
  }
  if (zone) {
    zone.classList.toggle("hidden", !enabled);
    zone.style.width = `${pct}%`;
  }
}

async function refreshStorageQuotaStatus() {
  try {
    state.quotaStatus = await invoke("get_storage_quota_status");
    renderQuotaUsageUi();
  } catch {
    const r = el("quota-usage-readout");
    if (r) r.textContent = "Unable to read clip disk usage.";
  }
}

function renderQuotaUsageUi() {
  const qs = state.quotaStatus;
  const readout = el("quota-usage-readout");
  const favBar = el("quota-bar-fav");
  const pruneBar = el("quota-bar-prunable");
  const pruneBtn = el("btn-prune-quota-now");
  if (!qs || !readout) return;

  const rawInput = el("set-clip-quota-gib")?.value?.trim() || "";
  const quotaGib = rawInput === "" ? null : Math.max(5, Number(rawInput) || 5);
  const quotaBytes = quotaGib ? quotaGib * 1024 * 1024 * 1024 : null;
  const denom = Math.max(1, quotaBytes || qs.total_clip_bytes || 1);
  const favPct = Math.min(100, (qs.protected_favorite_bytes / denom) * 100);
  const prunePct = Math.min(Math.max(0, 100 - favPct), (qs.prunable_clip_bytes / denom) * 100);
  if (favBar) favBar.style.width = `${favPct}%`;
  if (pruneBar) pruneBar.style.width = `${prunePct}%`;
  if (pruneBtn) pruneBtn.disabled = !quotaBytes || qs.total_clip_bytes <= quotaBytes;

  if (!quotaBytes) {
    readout.textContent = `Clips: ${formatBytes(qs.total_clip_bytes)} across ${qs.total_clips} clip(s) (Favorites ★: ${formatBytes(qs.protected_favorite_bytes)}). Quota unlimited.`;
  } else if (qs.total_clip_bytes <= quotaBytes) {
    readout.textContent = `Clips: ${formatBytes(qs.total_clip_bytes)} / ${quotaGib} GiB (Favorites ★: ${formatBytes(qs.protected_favorite_bytes)}). Within quota.`;
  } else {
    const overBytes = qs.total_clip_bytes - quotaBytes;
    const extra = qs.would_prune_count > 0 && qs.quota_gib === quotaGib
      ? ` · ${qs.would_prune_count} clip(s) (${formatBytes(qs.would_prune_bytes)}) would move to Recycle Bin.`
      : ` · Over quota by ${formatBytes(overBytes)} (oldest non-favorites move to Recycle Bin on save/prune).`;
    readout.textContent = `Clips: ${formatBytes(qs.total_clip_bytes)} / ${quotaGib} GiB (Favorites ★: ${formatBytes(qs.protected_favorite_bytes)})${extra}`;
  }
}

function showUpdateBanner(info) {
  if (!info || !info.update_available) return;
  el("update-banner-text").textContent = `bloop ${info.latest_version} is available (installed: v${info.current_version}).`;
  el("update-banner").classList.remove("hidden");
}

function renderUpdateDetails(info) {
  const card = el("update-details-card");
  if (!info) {
    card.classList.add("hidden");
    return;
  }
  const hasInstaller = !!(info.installer_name && info.installer_url && info.sha256_url);
  el("update-latest-title").textContent = info.update_available
    ? `Update available: ${info.latest_version}`
    : `Latest release: ${info.latest_version}`;
  const pill = el("update-latest-pill");
  pill.className = `state-pill ${info.update_available ? "is-buffering" : "is-idle"}`;
  pill.textContent = info.update_available ? "New" : "Current";
  el("update-notes-box").textContent = info.notes || "No release notes provided.";
  const dlBtn = el("btn-download-update");
  dlBtn.classList.toggle("hidden", !info.update_available);
  dlBtn.disabled = !hasInstaller;
  dlBtn.title = hasInstaller
    ? `Download ${info.installer_name} and verify SHA-256`
    : "This release does not include a verified NSIS installer + .sha256 asset.";
  card.classList.remove("hidden");
}

async function init() {
  setupTooltips();
  bindEvents();
  setupInspectorResizer();

  await listen("library-updated", () => {
    refreshLibrary();
  });
  await listen("jobs-updated", (event) => {
    applyJobsSnapshot(event.payload);
  });
  await listen("capture-status", (event) => {
    applyCaptureStatus(event.payload);
  });
  await listen("clip-saved", (event) => {
    const clip = event.payload.clip;
    const title = clip.game ? `Clip saved · ${clip.game}` : "Clip saved";
    showToast(title, `${clip.title} (${clip.is_hdr ? "HDR" : "SDR"})`, {
      actionLabel: "Inspect",
      onAction: () => selectClip(clip.id),
    });
  });
  await listen("clip-trimmed", async (event) => {
    const clip = event.payload.clip;
    await refreshLibrary();
    showToast("Trimmed master saved", `${clip.title} (${clip.is_hdr ? "HDR" : "SDR"})`, {
      actionLabel: "Inspect",
      onAction: () => selectClip(clip.id),
    });
  });
  await listen("trim-failed", (event) => {
    const p = event.payload;
    showToast("Trim failed", `${p.clip_title}: ${p.error}`, { error: true });
  });
  await listen("export-finished", (event) => {
    const p = event.payload;
    if (p.ok) {
      const title = p.copied_to_clipboard
        ? "Export finished · Copied to clipboard"
        : "Export finished";
      showToast(title, p.output_path, {
        actionLabel: "Copy File",
        onAction: () =>
          invoke("copy_file_to_clipboard", { path: p.output_path }).catch((err) => {
            showToast("Copy failed", String(err), { error: true });
          }),
        secondaryActionLabel: "Show in Folder",
        onSecondaryAction: () => invoke("reveal_in_explorer", { path: p.output_path }),
      });
    } else {
      showToast("Export failed", p.error || p.output_path, { error: true });
    }
  });
  await listen("audio-meter-levels", (event) => {
    if (!state.audioMeterRunning) return;
    const lv = event.payload || {};
    const outPct = Math.round(Math.max(0, Math.min(1, lv.output_peak || 0)) * 100);
    const inPeak = Math.max(0, Math.min(1, lv.input_peak || 0));
    const gateEnabled = !!el("prof-mic-gate-enabled")?.checked;
    const threshDb = Math.max(-70, Math.min(-10, Number(el("prof-mic-gate-threshold")?.value) || -40));
    const inDb = inPeak > 0.00001 ? Math.max(-70, 20 * Math.log10(inPeak)) : -70;
    const inPct = Math.round(gateEnabled ? dbToMeterPct(inDb) : inPeak * 100);
    const outBar = el("vu-output-bar");
    const inBar = el("vu-input-bar");
    if (outBar) outBar.style.width = `${outPct}%`;
    if (inBar) inBar.style.width = `${inPct}%`;
    const dbPill = el("vu-mic-db-pill");
    if (dbPill) {
      dbPill.classList.remove("is-open", "is-gated");
      if (!lv.input_available) {
        dbPill.textContent = "— dB";
      } else if (gateEnabled) {
        const isOpen = inDb >= threshDb;
        dbPill.classList.add(isOpen ? "is-open" : "is-gated");
        dbPill.textContent = `${Math.round(inDb)} dB · ${isOpen ? "Open" : "Gated"}`;
      } else {
        dbPill.textContent = `${Math.round(inDb)} dB`;
      }
    }
  });
  await listen("screenshot-saved", async (event) => {
    const { screenshot, clipboard_ok } = event.payload;
    await refreshLibrary();
    const colorTag = screenshot.is_hdr ? "HDR + sRGB" : "SDR";
    const clipTag = clipboard_ok ? " · Copied to clipboard" : "";
    const title = screenshot.game ? `Screenshot saved · ${screenshot.game}` : "Screenshot saved";
    showToast(
      title,
      `${screenshot.width}×${screenshot.height} · ${colorTag}${clipTag}`,
      {
        actionLabel: "Inspect",
        onAction: async () => {
          if (state.view !== "screenshots") {
            state.view = "screenshots";
            document.querySelectorAll(".view-tab").forEach((b) => {
              const active = b.dataset.view === "screenshots";
              b.classList.toggle("is-active", active);
              b.setAttribute("aria-selected", String(active));
            });
            await refreshLibrary();
          }
          selectScreenshot(screenshot.id);
        },
      }
    );
  });
  await listen("screenshot-failed", (event) => {
    showToast("Screenshot failed", event.payload.error || "Capture failed", { error: true });
  });
  await listen("settings-updated", (event) => {
    applySettingsSnapshot(event.payload);
  });
  await listen("open-settings", () => {
    openSettingsModal();
  });
  await listen("auto-discord-skipped", (event) => {
    const p = event.payload;
    showToast("Auto-Discord skipped", `${p.clip_title}: ${p.reason}`);
  });
  await listen("pipeline-notice", (event) => {
    const p = event.payload;
    showStateBanner(p.title, p.message, p.is_error);
    showToast(p.title || "Notice", p.message, { error: !!p.is_error });
  });
  await listen("live-preview-frame", (event) => {
    const p = event.payload;
    if (!state.livePreviewVisible) return;
    const img = el("live-preview-img");
    img.src = `${convertFileSrc(p.path)}?seq=${p.seq}`;
    img.classList.remove("hidden");
    el("live-preview-placeholder").classList.add("hidden");
  });
  await listen("update-available", (event) => {
    const info = event.payload;
    state.updateInfo = info;
    renderUpdateDetails(info);
    showUpdateBanner(info);
  });

  await Promise.all([refreshAppInfo(), refreshDisplays(), refreshJobs()]);
  const [status, settingsSnap] = await Promise.all([
    invoke("get_capture_status"),
    invoke("get_settings"),
  ]);
  applyCaptureStatus(status);
  applySettingsSnapshot(settingsSnap);
  await refreshLibrary();
}

init().catch((err) => {
  console.error(err);
  showToast("Startup error", String(err), { error: true });
});
