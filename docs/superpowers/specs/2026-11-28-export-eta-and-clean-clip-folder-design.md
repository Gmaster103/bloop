# Clean Clip Folder Mode & Live Export ETA — Design Specification

Date: 2026-11-28
Status: Approved

## 1. Clean Clip Folder Mode (Opt-in, Approach 1)

### Intent & Why
Keep the clips folder approachable for everyday users by letting it hold **only `.mkv` files** in a flat layout, while moving all support, temporary, and derived files into a separate organized folder tree.

### Goals & Non-Goals
- **Goal:** Opt-in **Clean clip folder** toggle (`clean_clip_folder`, default `false`) and **Support / Data folder** picker (`data_folder`, default `%LOCALAPPDATA%\bloop\data`) in **Settings → Storage**.
- **Goal:** When enabled, the clips folder receives only `.mkv` files flat (`clip-*.mkv`, `recording-*.mkv`, `*.trim.mkv`, `hdr-test-pattern.mkv`). Support and derived files live in `<data_folder>`:
  ```text
  <Clips folder>\
    clip-1795737600.mkv
    recording-1795737650.mkv

  <Data folder>\
    library.db
    buffer\          (live ring segments)
    cache\           (posters, 720p proxies, temp previews, tonemap compares)
    metadata\        (*.bloop.json sidecars)
    screenshots\     (YYYY-MM-DD\*.png, unless screenshot override is set)
    exports\         (*.mp4 default output, unless per-preset folder is set)
  ```
- **Goal:** `LibraryStore` checks `<data_folder>\metadata\<stem>.bloop.json` first and falls back to sibling `<clip>.bloop.json` so legacy clips still load with full HDR metadata.
- **Goal:** When switching folders or toggling Clean mode, `library.db` lives at `<data_folder>\library.db` and scans are scoped to the active `clip_folder` and screenshot folder (pruning out-of-root rows in Clean mode).
- **Goal:** Deleting a clip with "also delete files" removes the `.mkv` and any matching `.bloop.json` in both `metadata\` and the sibling location.
- **Goal:** Free-space floor guards check the minimum free space across `buffer\` and `<Clips folder>`. Tauri's asset protocol scope allows `<Clips folder>`, `<Data folder>`, and any custom screenshot folder.
- **Non-goal:** Migrating, moving, or deleting pre-existing files on disk when toggling Clean mode on/off.
- **Anti-goal:** Breaking standard mode (`clean_clip_folder: false`) or losing HDR tonemap metadata (`sdr_white_nits`, `peak_nits`) when re-indexing.

---

## 2. Live Export ETA & Progress

### Intent & Why
Give clear, live feedback on how far along an export, trim, or 720p proxy job is and roughly how long remains, without making users guess whether FFmpeg is stuck or how long a 4K HDR tonemap will take.

### Goals & Non-Goals
- **Goal:** Real-time `%`, speed (`2.1x`), and smoothed remaining-time countdown (`~14s left`) for MP4 exports, Exact/Fast trims, and 720p preview proxies.
- **Goal:** Surface progress in three places:
  1. **Queue drawer:** progress bar, `%`, ETA, and speed per running job.
  2. **Topbar Queue button:** compact live readout (`Queue · 42% · ~14s (1)`).
  3. **Inspector preview overlay:** live `%` and ETA while the selected clip's 720p proxy is building.
- **Non-goal:** Pre-export time guesses before clicking Export; poster thumbnails (single frame).
- **Anti-goal:** Wild ETA jumps on scene changes, bogus estimates in the first fraction of a second, or pipe deadlocks on FFmpeg stderr.

### Architecture
- Shared streaming FFmpeg runner passes `-nostats -progress pipe:1`, drains `stderr` on a helper thread, parses `out_time_us` (with `out_time` fallback), `speed`, and `progress=continue|end`.
- `ProgressEstimator` computes progress against known target duration, smooths encoding speed with an EMA (`alpha = 0.3`) after `>= 0.5s` elapsed and `> 0.05s` media time (showing `Starting…` / no ETA beforehand), and throttles emissions to `250ms` (always emitting `100%` / `0s` on `end`).
- Progress flows through `ExportQueue::set_on_progress` → `AppState` → `jobs-updated` events → WebView2 UI with `tabular-nums`.
