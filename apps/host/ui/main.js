const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

let devices = [];
let liveSessions = new Map(); // device_id → name
let codeTimer = null;

function renderDevices() {
  const ul = $("device-list");
  ul.innerHTML = "";
  $("no-devices").classList.toggle("hidden", devices.length > 0);
  for (const d of devices) {
    const li = document.createElement("li");
    const live = liveSessions.has(d.device_id);
    li.innerHTML = `
      <span class="name"></span>
      ${live ? '<span class="live">● connected</span>' : ""}
      ${live ? '<button class="disconnect">Disconnect</button>' : ""}
      <button class="revoke">Revoke</button>`;
    li.querySelector(".name").textContent = `${d.name} · ${d.platform}`;
    li.querySelector(".revoke").onclick = () => invoke("revoke", { deviceId: d.device_id });
    li.querySelector(".disconnect")?.addEventListener("click", () => invoke("disconnect_client", { deviceId: d.device_id }));
    ul.appendChild(li);
  }
}

function showCode(code, expires) {
  $("code-idle").classList.add("hidden");
  $("code-active").classList.remove("hidden");
  $("code-display").textContent = `${code.slice(0, 3)} ${code.slice(3)}`;
  let left = expires;
  clearInterval(codeTimer);
  const tick = () => {
    $("code-timer").textContent = `expires in ${Math.floor(left / 60)}:${String(left % 60).padStart(2, "0")}`;
    if (--left < 0) hideCode();
  };
  tick();
  codeTimer = setInterval(tick, 1000);
}

function hideCode() {
  clearInterval(codeTimer);
  $("code-active").classList.add("hidden");
  $("code-idle").classList.remove("hidden");
}

async function checkPermissions() {
  const p = await invoke("permissions");
  const missing = [];
  if (!p.platform_supported) {
    $("perm-text").textContent = "This platform's capture backend is not available in this build.";
    $("perm-banner").classList.remove("hidden");
    $("perm-fix").classList.add("hidden");
    return;
  }
  if (!p.screen) missing.push("Screen Recording");
  if (!p.input) missing.push("Accessibility");
  if (missing.length) {
    $("perm-text").textContent = missing.join(" and ") + " — required to share this screen and receive input.";
    $("perm-banner").classList.remove("hidden");
    $("perm-fix").onclick = async () => {
      if (!p.screen) await invoke("request_permission", { which: "screen" });
      else await invoke("request_permission", { which: "input" });
      setTimeout(checkPermissions, 2000);
    };
  } else {
    $("perm-banner").classList.add("hidden");
  }
}

$("new-code").onclick = () => invoke("start_pairing");
$("code-cancel").onclick = () => { invoke("cancel_pairing"); hideCode(); };
$("approve").onclick = () => { invoke("resolve_pairing", { approve: true }); $("approval").classList.add("hidden"); };
$("decline").onclick = () => { invoke("resolve_pairing", { approve: false }); $("approval").classList.add("hidden"); };
$("autostart").onchange = (e) => invoke("set_autostart", { enabled: e.target.checked });

await listen("host-event", ({ payload }) => {
  const { kind, text, data } = payload;
  switch (kind) {
    case "registered":
      $("statusline").textContent = `id ${text.slice(0, 8)}`;
      break;
    case "presence":
      $("presence").textContent = text;
      $("presence").className = `badge ${text === "online" ? "online" : "offline"}`;
      break;
    case "pairing-code":
      showCode(data.code, data.expires);
      break;
    case "pairing-prompt":
      $("approval-name").textContent = `${data.name} (${data.platform})`;
      $("approval").classList.remove("hidden");
      break;
    case "paired":
      hideCode();
      $("statusline").textContent = `Paired with ${text}`;
      break;
    case "pairing-failed":
      hideCode();
      $("statusline").textContent = `Pairing failed: ${text}`;
      break;
    case "devices":
      devices = data || [];
      renderDevices();
      break;
    case "session-started":
      liveSessions.set(data.device_id, data.name);
      renderDevices();
      break;
    case "session-ended":
      liveSessions.delete(data.device_id);
      renderDevices();
      break;
    case "permission-missing":
      checkPermissions();
      break;
    case "error":
      $("statusline").textContent = text;
      break;
  }
});

await invoke("start");
await checkPermissions();
