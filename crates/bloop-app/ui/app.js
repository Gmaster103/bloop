const { invoke, convertFileSrc } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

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
  preset: "discord",
  outputEditedManually: false,
  jobs: [],
  displays: [],
  captureStatus: null,
  allowWhileBuffering: false,
  libraryRoot: "",
  trimDurationS: 0,
  trimStartS: 0,
  trimEndS: 0,
  lastFitEstimate: null,
  previewBoundStop: false,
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

function showToast(title, body, { error = false, actionLabel = null, onAction = null } = {}) {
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

  if (actionLabel && onAction) {
    const btn = document.createElement("button");
    btn.className = "btn btn-secondary btn-xs";
    btn.textContent = actionLabel;
    btn.addEventListener("click", () => {
      onAction();
      card.remove();
    });
    card.appendChild(btn);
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
  state.libraryRoot = info.library_root;
  state.allowWhileBuffering = info.allow_while_buffering;
  el("library-root-text").textContent = info.library_root;
  el("library-root-pill").title = info.library_root;
  el("chk-allow-while-buffering").checked = info.allow_while_buffering;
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

function updateTransportColorPill() {
  const pill = el("transport-color-pill");
  const active = state.captureStatus && state.captureStatus.state !== "idle";
  if (active) {
    pill.textContent = state.captureStatus.color_label;
    pill.classList.toggle("is-hdr", !!state.captureStatus.is_hdr);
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
  renderLibraryGrid();

  if (state.view === "clips" && state.selectedClipId !== null) {
    const stillExists = allClips.find((c) => c.id === state.selectedClipId);
    if (stillExists) {
      updateInspectorPreview(stillExists);
    } else {
      closeInspector();
    }
  } else if (state.view === "screenshots" && state.selectedScreenshotId !== null) {
    const stillExists = allShots.find((s) => s.id === state.selectedScreenshotId);
    if (!stillExists) {
      closeInspector();
    }
  }
}

function renderLibraryGrid() {
  const grid = el("library-grid");
  const empty = el("library-empty");
  grid.innerHTML = "";

  if (state.view === "screenshots") {
    if (state.screenshots.length === 0) {
      el("empty-title").textContent = "No screenshots yet";
      el("empty-body").innerHTML =
        "Press <strong>F15</strong> for a full screenshot or <strong>F16</strong> to drag a region, or use the buttons below.";
      empty.classList.remove("hidden");
      return;
    }
    empty.classList.add("hidden");
    for (const shot of state.screenshots) {
      const card = document.createElement("button");
      card.type = "button";
      card.className = `clip-card${shot.id === state.selectedScreenshotId ? " is-selected" : ""}`;
      card.addEventListener("click", () => selectScreenshot(shot.id));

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
      card.appendChild(thumbWrap);
      card.appendChild(body);
      grid.appendChild(card);
    }
    return;
  }

  if (state.clips.length === 0) {
    el("empty-title").textContent = "No clips indexed yet";
    el("empty-body").innerHTML =
      "Save a replay with <strong>F13</strong> while buffering, or switch to a folder that already holds bloop MKV clips.";
    empty.classList.remove("hidden");
    return;
  }
  empty.classList.add("hidden");

  for (const clip of state.clips) {
    const card = document.createElement("button");
    card.type = "button";
    card.className = `clip-card${clip.id === state.selectedClipId ? " is-selected" : ""}`;
    card.addEventListener("click", () => selectClip(clip.id));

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
    card.appendChild(thumbWrap);
    card.appendChild(body);
    grid.appendChild(card);
  }
}

async function selectClip(clipId) {
  state.selectedClipId = clipId;
  state.selectedScreenshotId = null;
  state.selectedProbe = null;
  state.outputEditedManually = false;
  el("delete-confirm").classList.add("hidden");
  el("clip-inspector").classList.remove("hidden");
  el("screenshot-inspector").classList.add("hidden");
  renderLibraryGrid();

  const clip = state.clips.find((c) => c.id === clipId);
  if (!clip) return;

  el("inspector-pane").classList.remove("hidden");
  el("inspector-title").textContent = clip.title;
  el("inspector-meta").textContent = `${clip.is_hdr ? "HDR PQ BT.2020" : "SDR BT.709"} · ${formatBytes(
    clip.bytes
  )}`;
  el("tonemap-sdr-white").value = String(Math.round(clip.sdr_white_nits || 203));
  el("yt-passthrough-hdr").checked = !!clip.is_hdr;

  updateInspectorPreview(clip);
  updateOutputPathDefault(clip);
  updatePresetVisibility(clip);
  initTrimBounds(clip.duration_ns > 0 ? clip.duration_ns / 1e9 : 1);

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
  state.selectedScreenshotId = shotId;
  state.selectedClipId = null;
  state.selectedProbe = null;
  const video = el("preview-video");
  video.pause();
  video.removeAttribute("src");

  el("clip-inspector").classList.add("hidden");
  el("screenshot-inspector").classList.remove("hidden");
  el("shot-delete-confirm").classList.add("hidden");
  el("inspector-pane").classList.remove("hidden");

  el("inspector-title").textContent = shot.title;
  el("inspector-meta").textContent = `${shot.width}×${shot.height} · ${
    shot.is_hdr ? "HDR + sRGB PNG" : "SDR sRGB PNG"
  } · ${shot.is_region ? "Region" : "Full Display"}`;
  el("shot-preview-img").src = convertFileSrc(shot.path);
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

  renderLibraryGrid();
}

function closeInspector() {
  state.selectedClipId = null;
  state.selectedScreenshotId = null;
  state.selectedProbe = null;
  const video = el("preview-video");
  video.pause();
  video.removeAttribute("src");
  el("inspector-pane").classList.add("hidden");
  renderLibraryGrid();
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
      statusText.textContent = "Generating 720p SDR preview…";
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
  el("export-output-path").value = defaultExportPathFor(clip.path, state.preset);
}

function updatePresetVisibility(clip) {
  const captions = {
    discord: "Discord · up to 1080p · SDR BT.709 · sized strictly within your upload limit.",
    youtube: "YouTube · source resolution · preserves HEVC HDR when valid, or exports high-quality SDR.",
    custom: "Custom · choose target resolution, bitrate, and HDR passthrough.",
  };
  el("preset-caption").textContent = captions[state.preset];

  el("panel-discord").classList.toggle("hidden", state.preset !== "discord");
  el("panel-youtube").classList.toggle("hidden", state.preset !== "youtube");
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

  const list = el("queue-list");
  list.innerHTML = "";
  if (jobs.length === 0) {
    const empty = document.createElement("p");
    empty.className = "setting-caption";
    empty.textContent = "No export or proxy jobs yet.";
    list.appendChild(empty);
    return;
  }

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
    status.textContent = job.status.replace(/_/g, " ");

    top.appendChild(title);
    top.appendChild(status);

    const sub = document.createElement("div");
    sub.className = "queue-item-sub";
    sub.textContent = job.error ? `Error: ${job.error}` : job.output_path;

    item.appendChild(top);
    item.appendChild(sub);
    list.appendChild(item);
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
  } else if (status.state === "failed") {
    pill.classList.add("is-failed");
    pill.textContent = "Error";
  } else {
    pill.classList.add("is-idle");
    pill.textContent = "Idle";
  }

  const active = status.state === "buffering" || status.state === "recording";
  el("btn-toggle-buffer").textContent = active ? "Stop Buffer" : "Start Buffer";
  el("btn-save-clip").disabled = !active;
  el("btn-toggle-rec").disabled = !active;
  el("btn-toggle-rec").textContent = status.state === "recording" ? "Finish Rec (F14)" : "Record (F14)";
  el("transport-display").disabled = active;
  el("transport-replay-s").disabled = active;
  el("transport-audio-system").disabled = active;
  el("transport-audio-mic").disabled = active;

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
  } else if (active) {
    const dropped = status.dropped_cap + status.dropped_stall;
    counters.textContent = `${status.encoder || "nvenc"} · cap ${status.captured} · enc ${status.delivered} · drop ${dropped}`;
  } else {
    counters.textContent = "Ready";
  }

  updateTransportColorPill();
  if (state.selectedClipId !== null) {
    const clip = state.clips.find((c) => c.id === state.selectedClipId);
    if (clip) updateInspectorPreview(clip);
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
    }, 350);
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
      closeInspector();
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
      state.selectedClipId = null;
      el("inspector-pane").classList.add("hidden");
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
    el("chk-delete-files").checked = false;
    el("delete-confirm").classList.toggle("hidden");
  });
  el("btn-delete-cancel").addEventListener("click", () => {
    el("delete-confirm").classList.add("hidden");
  });
  el("btn-delete-confirm").addEventListener("click", async () => {
    if (state.selectedClipId === null) return;
    const deleteFiles = el("chk-delete-files").checked;
    try {
      await invoke("delete_clip", { clipId: state.selectedClipId, deleteFiles });
      closeInspector();
      await refreshLibrary();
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

    const stemGains = Array.from(document.querySelectorAll("#stem-sliders input[type='range']")).map(
      (s) => Number(s.value) / 100
    );

    const mode = el("discord-plan").value;
    const request = {
      clip_id: clip.id,
      preset: state.preset,
      output_path: el("export-output-path").value.trim() || null,
      discord_plan: mode === "custom" ? null : mode,
      custom_cap_mib: mode === "custom" ? Math.max(1, Number(el("discord-custom-mib").value) || 25) : null,
      passthrough_hdr:
        state.preset === "youtube"
          ? el("yt-passthrough-hdr").checked
          : state.preset === "custom"
            ? el("custom-hdr-passthrough").checked
            : false,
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

  el("transport-display").addEventListener("change", updateTransportColorPill);

  el("btn-toggle-buffer").addEventListener("click", async () => {
    const active =
      state.captureStatus &&
      (state.captureStatus.state === "buffering" || state.captureStatus.state === "recording");
    try {
      if (active) {
        const status = await invoke("capture_stop");
        applyCaptureStatus(status);
      } else {
        const config = {
          display_id: Number(el("transport-display").value) || 0,
          replay_s: Number(el("transport-replay-s").value) || 45,
          cap_fps: null,
          audio_system: el("transport-audio-system").checked,
          audio_mic: el("transport-audio-mic").checked,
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
    const displayId = Number(el("transport-display").value) || 0;
    try {
      await invoke("take_screenshot_full", { displayId });
    } catch (err) {
      showToast("Screenshot failed", String(err), { error: true });
    }
  });

  el("btn-screenshot-region").addEventListener("click", async () => {
    const displayId = Number(el("transport-display").value) || 0;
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
    el("chk-shot-delete-files").checked = false;
    el("shot-delete-confirm").classList.toggle("hidden");
  });
  el("btn-shot-delete-cancel").addEventListener("click", () => {
    el("shot-delete-confirm").classList.add("hidden");
  });
  el("btn-shot-delete-confirm").addEventListener("click", async () => {
    if (state.selectedScreenshotId === null) return;
    const deleteFiles = el("chk-shot-delete-files").checked;
    try {
      await invoke("delete_screenshot", {
        screenshotId: state.selectedScreenshotId,
        deleteFiles,
      });
      closeInspector();
      await refreshLibrary();
    } catch (err) {
      showToast("Delete failed", String(err), { error: true });
    }
  });
}

async function init() {
  setupTooltips();
  bindEvents();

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
    showToast("Clip saved", `${clip.title} (${clip.is_hdr ? "HDR" : "SDR"})`, {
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
      showToast("Export finished", p.output_path, {
        actionLabel: "Show in Folder",
        onAction: () => invoke("reveal_in_explorer", { path: p.output_path }),
      });
    } else {
      showToast("Export failed", p.error || p.output_path, { error: true });
    }
  });
  await listen("screenshot-saved", async (event) => {
    const { screenshot, clipboard_ok } = event.payload;
    await refreshLibrary();
    const colorTag = screenshot.is_hdr ? "HDR + sRGB" : "SDR";
    const clipTag = clipboard_ok ? " · Copied to clipboard" : "";
    showToast(
      "Screenshot saved",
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

  await Promise.all([refreshAppInfo(), refreshDisplays(), refreshJobs()]);
  const status = await invoke("get_capture_status");
  applyCaptureStatus(status);
  await refreshLibrary();
}

init().catch((err) => {
  console.error(err);
  showToast("Startup error", String(err), { error: true });
});
