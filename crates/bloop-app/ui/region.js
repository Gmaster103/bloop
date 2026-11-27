const { invoke, convertFileSrc } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const freezeImg = document.getElementById("freeze-img");
const veil = document.getElementById("veil");
const selectionBox = document.getElementById("selection-box");
const readoutPill = document.getElementById("readout-pill");

let freeze = null;
let loadedPreviewPath = null;
let dragging = false;
let startX = 0;
let startY = 0;
let curX = 0;
let curY = 0;
let busy = false;

function scaleFactors() {
  const w = Math.max(1, window.innerWidth);
  const h = Math.max(1, window.innerHeight);
  return {
    sx: freeze ? freeze.width / w : window.devicePixelRatio || 1,
    sy: freeze ? freeze.height / h : window.devicePixelRatio || 1,
  };
}

function cssRect() {
  const left = Math.max(0, Math.min(startX, curX));
  const top = Math.max(0, Math.min(startY, curY));
  const right = Math.min(window.innerWidth, Math.max(startX, curX));
  const bottom = Math.min(window.innerHeight, Math.max(startY, curY));
  return {
    left,
    top,
    width: Math.max(0, right - left),
    height: Math.max(0, bottom - top),
  };
}

function toPhysicalRegion(rect) {
  if (!freeze) return null;
  const { sx, sy } = scaleFactors();
  const x = Math.max(0, Math.min(freeze.width - 1, Math.round(rect.left * sx)));
  const y = Math.max(0, Math.min(freeze.height - 1, Math.round(rect.top * sy)));
  const width = Math.max(0, Math.min(freeze.width - x, Math.round(rect.width * sx)));
  const height = Math.max(0, Math.min(freeze.height - y, Math.round(rect.height * sy)));
  return { x, y, width, height };
}

function updateSelectionVisual() {
  const rect = cssRect();
  const phys = toPhysicalRegion(rect);
  if (!phys || rect.width < 1 || rect.height < 1) {
    selectionBox.classList.add("hidden");
    readoutPill.classList.add("hidden");
    veil.classList.remove("hidden");
    return;
  }

  veil.classList.add("hidden");
  selectionBox.classList.remove("hidden");
  selectionBox.style.left = `${rect.left}px`;
  selectionBox.style.top = `${rect.top}px`;
  selectionBox.style.width = `${rect.width}px`;
  selectionBox.style.height = `${rect.height}px`;

  const hdrTag = freeze && freeze.is_hdr ? " · HDR" : "";
  readoutPill.textContent = `${phys.width} × ${phys.height} px${hdrTag}`;
  readoutPill.classList.remove("hidden");

  const pw = readoutPill.offsetWidth || 120;
  const ph = readoutPill.offsetHeight || 26;
  let rx = rect.left;
  let ry = rect.top - ph - 8;
  if (ry < 8) {
    ry = Math.min(window.innerHeight - ph - 8, rect.top + rect.height + 8);
  }
  rx = Math.max(8, Math.min(window.innerWidth - pw - 8, rx));
  readoutPill.style.left = `${Math.round(rx)}px`;
  readoutPill.style.top = `${Math.round(ry)}px`;
}

function resetOverlayState() {
  dragging = false;
  busy = false;
  startX = 0;
  startY = 0;
  curX = 0;
  curY = 0;
  selectionBox.classList.add("hidden");
  readoutPill.classList.add("hidden");
  veil.classList.remove("hidden");
}

async function cancel() {
  if (busy) return;
  busy = true;
  try {
    await invoke("cancel_region_screenshot");
  } catch (err) {
    console.error(err);
  } finally {
    freeze = null;
    loadedPreviewPath = null;
    freezeImg.removeAttribute("src");
    resetOverlayState();
  }
}

async function commitRegion(region) {
  if (busy || !region || region.width < 2 || region.height < 2) {
    return;
  }
  busy = true;
  try {
    await invoke("commit_region_screenshot", { region });
    freeze = null;
    loadedPreviewPath = null;
    freezeImg.removeAttribute("src");
    resetOverlayState();
  } catch (err) {
    console.error(err);
    busy = false;
  }
}

window.addEventListener("mousedown", (e) => {
  if (e.button === 2) {
    cancel();
    return;
  }
  if (e.button !== 0 || busy) return;
  dragging = true;
  startX = e.clientX;
  startY = e.clientY;
  curX = e.clientX;
  curY = e.clientY;
  updateSelectionVisual();
});

window.addEventListener("mousemove", (e) => {
  if (!dragging || busy) return;
  curX = e.clientX;
  curY = e.clientY;
  updateSelectionVisual();
});

window.addEventListener("mouseup", (e) => {
  if (!dragging || e.button !== 0) return;
  dragging = false;
  curX = e.clientX;
  curY = e.clientY;
  const phys = toPhysicalRegion(cssRect());
  if (phys && phys.width >= 2 && phys.height >= 2) {
    commitRegion(phys);
  } else {
    startX = 0;
    startY = 0;
    curX = 0;
    curY = 0;
    updateSelectionVisual();
  }
});

window.addEventListener("contextmenu", (e) => {
  e.preventDefault();
  cancel();
});

window.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    e.preventDefault();
    cancel();
  } else if ((e.key === "Enter" || e.key === "f" || e.key === "F") && freeze) {
    e.preventDefault();
    commitRegion({ x: 0, y: 0, width: freeze.width, height: freeze.height });
  }
});

async function loadFreeze(payload) {
  if (!payload || !payload.preview_path) return;
  if (loadedPreviewPath === payload.preview_path && freeze) return;

  loadedPreviewPath = payload.preview_path;
  freeze = payload;
  resetOverlayState();

  freezeImg.src = convertFileSrc(payload.preview_path);
  try {
    if (typeof freezeImg.decode === "function") {
      await freezeImg.decode();
    } else if (!freezeImg.complete) {
      await new Promise((resolve) => {
        freezeImg.onload = resolve;
        freezeImg.onerror = resolve;
      });
    }
  } catch {
    // Show the overlay even if decode() rejects on an already-decoded or fallback frame.
  }

  if (loadedPreviewPath === payload.preview_path) {
    await invoke("show_region_selector");
  }
}

async function init() {
  await listen("region-freeze", (event) => {
    loadFreeze(event.payload).catch((err) => console.error(err));
  });
  const existing = await invoke("get_region_freeze");
  if (existing) {
    await loadFreeze(existing);
  }
}

init().catch((err) => {
  console.error(err);
});
