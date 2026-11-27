const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

let hideTimer = null;

function applyToast(payload) {
  if (!payload) return;
  const card = document.getElementById("toast-card");
  const title = document.getElementById("toast-title");
  const body = document.getElementById("toast-body");

  title.textContent = payload.title || "bloop";
  body.textContent = payload.body || "";
  card.classList.toggle("is-error", !!payload.is_error);

  clearTimeout(hideTimer);
  hideTimer = setTimeout(() => {
    invoke("hide_toast_window").catch(() => {});
  }, 4500);
}

document.getElementById("toast-card").addEventListener("click", () => {
  clearTimeout(hideTimer);
  invoke("hide_toast_window").catch(() => {});
});

async function initToast() {
  await listen("toast-show", (event) => {
    applyToast(event.payload);
  });
  const latest = await invoke("get_latest_toast");
  if (latest) {
    applyToast(latest);
  }
}

initToast().catch(() => {});
