// local-control-for-emaldo operator UI. One page for both roles: the backend says what it
// is (`api/role`) and the panes marked data-pane=bridge|driver appear only for
// the role that can actually serve them. No external assets.
"use strict";

// `a ?? b` is written as nz(a, b): Safari before 13.1 (old iPads) cannot parse
// `??`, and one syntax error stops the whole page script, so nothing shows.
function nz(value, fallback) { return value === undefined || value === null ? fallback : value; }

const H = { "content-type": "application/json", "x-remaldo-local": "1" };
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));

let ROLE = "";
// "admin" or "viewer"; the bridge role has admins only.
let ACCESS = "admin";
let snap = null;
let es = null;
let timer = null;
let HIST = [];
// History chart cache for this tab: raw samples, daily roll-ups and the
// current range/view. Reset on reload and on sign-out.
let HIST2 = null;
let planInited = false;
// The mode this page last saved (Apply). Until the status confirms it, the
// applied-mode helpers and the selector use it, so the page never flashes the
// previous mode for a tick.
let lastAppliedMode = null;
let lastAppliedPlanner = null;
// Sending-to-grid checkbox state last filled from the saved config; used to
// stop a stale loadConfig() from undoing a click the user just made.
let sellFromCfg = null;
// True from Apply until the save lands: the selector keeps the user's choice
// (declared up here so renderPolicy can read it).
let planAppying = false;

const app = {};
let CFG = null;
let PLANNERS = [];        // GET /api/v1/planners: id, label, declared settings
let PLANNER_VALUES = {};  // policy.optimizer.planner_settings being edited

// ---------------------------------------------------------------- hard limits and updates

const HL_FIELDS = [
  ["hl_min", "min_soc_percent", "minimum level", "%"],
  ["hl_max", "max_soc_percent", "maximum level", "%"],
  ["hl_load", "max_fuse_load_percent", "maximum fuse load", "%"],
  ["hl_fuse", "max_main_fuse_a", "largest main fuse", "A"],
  ["hl_power", "max_power_w", "maximum power", "A"],
];

function showHardLimits(view) {
  HL_FIELDS.forEach(([id, key]) => {
    if (key === "max_power_w") setAmpInput(id, view.limits[key]);
    else $(id).value = view.limits[key];
  });
  $("hl_fault").hidden = !view.fault;
  $("hl_fault").textContent = view.fault ? view.fault + " — charging and discharging are blocked." : "";
}

async function loadHardLimits() {
  const r = await call("api/v1/hardlimits");
  if (r.ok && r.j) showHardLimits(r.j);
}

function closeHardLimitConfirm() {
  $("hl_confirm").hidden = true;
  $("hl_code_in").value = "";
  $("hl_pw2").value = "";
}

async function reviewHardLimits() {
  closeHardLimitConfirm();
  const limits = {};
  for (const [id, key, name] of HL_FIELDS) {
    if ($(id).value.trim() === "") return msg("hl_msg", "Fill in the " + name + ".", "err");
    limits[key] = key === "max_power_w" ? ampInputW(id) : Number($(id).value);
  }
  const r = await call("api/v1/hardlimits/propose", { password: $("hl_pw").value, limits });
  $("hl_pw").value = "";
  if (!r.ok) return msg("hl_msg", (r.j && r.j.error) || "Not accepted.", "err");
  const changes = HL_FIELDS.filter(([, key]) => r.j.current[key] !== r.j.proposed[key])
    .map(([, key, name, unit]) => {
      const shown = (v) => (key === "max_power_w" ? wToA(v) : v);
      return `${name}: ${shown(r.j.current[key])} → ${shown(r.j.proposed[key])} ${unit}`;
    });
  $("hl_changes").textContent = changes.length ? "Changes: " + changes.join("; ") : "No value differs.";
  $("hl_code").textContent = r.j.code;
  $("hl_confirm").hidden = false;
  msg("hl_msg", "Nothing has changed yet.");
}

async function confirmHardLimits() {
  const r = await call("api/v1/hardlimits/confirm",
    { password: $("hl_pw2").value, code: $("hl_code_in").value.trim() });
  if (!r.ok) return msg("hl_msg", (r.j && r.j.error) || "Not accepted.", "err");
  closeHardLimitConfirm();
  showHardLimits(r.j);
  msg("hl_msg", "Hard limits changed.", "ok");
}

let latestVersion = null;

function showUpdate(s) {
  latestVersion = s.update_available ? s.latest : null;
  $("up_state").innerHTML = kv([
    ["installed version", s.current],
    ["latest release", s.latest || (s.checked_at ? "–" : "not checked")],
    ["access token", s.token_set ? "saved" : "not set"],
  ]);
  $("up_install").disabled = !(latestVersion && s.installable);
  const blocked = latestVersion && !s.installable ? " (this run cannot install it)" : "";
  msg("up_msg", s.message ? s.message + blocked : "");
}

async function loadUpdate() {
  const r = await call("api/v1/update");
  if (r.ok && r.j) showUpdate(r.j);
}

async function checkUpdate() {
  msg("up_msg", "Checking…");
  const r = await call("api/v1/update/check", {});
  if (r.ok && r.j) showUpdate(r.j);
  else msg("up_msg", "Check failed.", "err");
}

async function saveUpdateToken() {
  const r = await call("api/v1/update/token", { password: $("up_pw").value, token: $("up_token").value });
  if (!r.ok) return msg("up_msg", (r.j && r.j.error) || "Not saved.", "err");
  $("up_pw").value = "";
  $("up_token").value = "";
  showUpdate(r.j);
  msg("up_msg", "Token updated.", "ok");
}

async function installUpdate() {
  if (!latestVersion) return;
  if (!confirm("Install " + latestVersion + " and restart? Battery control pauses for a moment.")) return;
  $("up_install").disabled = true;
  msg("up_msg", "Downloading and checking…");
  const r = await call("api/v1/update/install", { password: $("up_pw").value, version: latestVersion });
  $("up_pw").value = "";
  if (!r.ok) {
    $("up_install").disabled = false;
    return msg("up_msg", (r.j && r.j.error) || "Update failed.", "err");
  }
  msg("up_msg", r.j.message + " Reload this page in a minute.", "ok");
}

// ---------------------------------------------------------------- access and accounts

function applyAccess(probe) {
  ACCESS = probe.access || "admin";
  document.body.classList.toggle("viewer", ACCESS === "viewer");
  const who = $("whoami");
  who.hidden = !probe.user;
  who.textContent = probe.user ? probe.user + (ACCESS === "viewer" ? " · view only" : "") : "";
}

/// Show values to a viewer without letting them be edited. The plan model
/// selector stays usable (it only previews), as does their own password.
function lockForViewer() {
  if (ACCESS !== "viewer") return;
  document.querySelectorAll("#plan input, #schedule input, #schedule select, #settings input, #settings select, #system input, #system select")
    .forEach((e) => { if (!["pw-cur", "pw-new"].includes(e.id)) e.disabled = true; });
}

function userRow(u) {
  const name = esc(u.name);
  if (u.builtin) return `<tr><td>${name}</td><td>admin (built in)</td><td></td></tr>`;
  const option = (v) => `<option value="${v}"${u.access === v ? " selected" : ""}>${v}</option>`;
  return `<tr><td>${name}</td><td><select data-access="${name}">${option("viewer")}${option("admin")}</select></td>` +
    `<td><button class="ghost" data-reset="${name}">New password</button> <button class="ghost" data-remove="${name}">Remove</button></td></tr>`;
}

function showUsers(view) {
  $("users").innerHTML = "<tr><th>user</th><th>access</th><th></th></tr>" + view.users.map(userRow).join("");
  $("users_fault").hidden = !view.fault;
  $("users_fault").textContent = view.fault ? view.fault + " — only the built-in admin can sign in." : "";
}

async function loadUsers() {
  const r = await call("/api/v1/users");
  if (r.ok && r.j && r.j.users) showUsers(r.j);
}

async function changeUser(change, done) {
  change.admin_password = $("users_pw").value;
  if (!change.admin_password) { msg("users_msg", "Enter your password first.", "err"); loadUsers(); return false; }
  msg("users_msg", "Saving…"); // password hashing takes a few seconds on the unit
  const r = await call("/api/v1/users", change);
  if (!r.ok) { msg("users_msg", (r.j && r.j.error) || "Not saved.", "err"); loadUsers(); return false; }
  showUsers(r.j);
  msg("users_msg", done, "ok");
  return true;
}

function wireUsers() {
  $("user_add").addEventListener("click", async () => {
    const change = { action: "create", name: $("user_name").value, access: $("user_access").value, password: $("user_password").value };
    if (await changeUser(change, "User added.")) { $("user_name").value = ""; $("user_password").value = ""; }
  });
  $("users").addEventListener("change", (e) => {
    const name = e.target.dataset.access;
    if (name) changeUser({ action: "set_access", name, access: e.target.value }, "Access changed.");
  });
  $("users").addEventListener("click", (e) => {
    const { reset, remove } = e.target.dataset;
    if (reset) {
      const password = $("user_password").value;
      if (!password) return msg("users_msg", "Type the new password in the password field below, then press again.", "err");
      changeUser({ action: "set_password", name: reset, password }, "Password changed for " + reset + ".")
        .then((ok) => { if (ok) $("user_password").value = ""; });
    }
    if (remove && confirm("Remove the user " + remove + "?")) changeUser({ action: "delete", name: remove }, "User removed.");
  });
}

// ---------------------------------------------------------------- batteries

// The hard maximum decides whether a full charge can ever happen.
let hardMaxSoc = null;

async function openBatteries() {
  renderBatteries(snap);
  const [limits] = await Promise.all([call("/api/v1/hardlimits"), CFG ? null : loadConfig()]);
  if (limits.ok && limits.j && limits.j.limits) hardMaxSoc = limits.j.limits.max_soc_percent;
  renderBatteries(snap);
}

const packName = (p) => p.cabinet + "." + p.position;
const spread = (values) => Math.max(...values) - Math.min(...values);

/// Whether and when the periodic full charge, the balancing opportunity, runs.
function fullChargeText(now) {
  const op = (CFG && CFG.policy && CFG.policy.optimizer) || null;
  if (hardMaxSoc === null || !op) return "";
  if (hardMaxSoc < 99) {
    return "Periodic full charge: OFF. Your hard limit stops charging at " + hardMaxSoc +
      " %, so the battery never reaches the top where cells balance (Settings → Battery → Hard safety limits).";
  }
  if (!op.full_charge_interval_days) return "Periodic full charge: off in the configuration.";
  const due = (op.full_charge_last || 0) + op.full_charge_interval_days * 86400;
  const when = !op.full_charge_last ? "counting from now" : due <= now ? "due now" : "next from " + new Date(due * 1000).toLocaleDateString();
  return "Periodic full charge: every " + op.full_charge_interval_days + " days, " + when + ".";
}

function packCard(p, now) {
  const cells = p.cells_mv || [];
  const high = Math.max(...cells), low = Math.min(...cells);
  const tile = (mv, i) => {
    const mark = high === low ? "" : mv === high ? " high" : mv === low ? " low" : "";
    return `<div class="cell${mark}"><small>${i + 1}</small>${(mv / 1000).toFixed(3)}</div>`;
  };
  const volts = p.voltage_mv / 1000, amps = p.current_ma / 1000;
  const rows = [
    ["State of charge", p.soc_percent + " %"],
    ["Health", p.health_percent + " %"],
    ["Voltage / current", volts.toFixed(2) + " V · " + amps.toFixed(1) + " A"],
    ["Capacity", (p.full_charge / 100).toFixed(1) + " Ah"],
    ["Charge cycles", p.discharges],
    ["Cells lowest / average / highest", p.cell_min_mv + " / " + p.cell_avg_mv + " / " + p.cell_max_mv + " mV"],
    ["Cell difference", (p.cell_max_mv - p.cell_min_mv) + " mV"],
    ["Temperatures", (p.temps_c || []).map((c) => c.toFixed(0) + " °C").join(" · ")],
    ["Charge path", p.charge_mos_open ? "open (will not charge)" : "closed"],
    ["Last reading", Math.max(0, Math.round(now - p.last_seen)) + " s ago"],
  ];
  return `<div class="card"><h2>Battery ${esc(packName(p))}</h2>` +
    `<div class="soc-bar"><span style="width:${Number(p.soc_percent)}%"></span></div>` +
    rows.map(([k, v]) => `<div class="kv"><span class="muted">${esc(k)}</span><b>${esc(v)}</b></div>`).join("") +
    `<div class="cells">${cells.map(tile).join("")}</div></div>`;
}

function renderBatteries(st) {
  const packs = (st && st.can && st.can.batteries) || [];
  const now = Date.now() / 1000;
  $("bal_full").textContent = fullChargeText(now);
  if (!packs.length) {
    $("bal_summary").innerHTML = '<span class="muted">No battery packs have reported yet.</span>';
    $("bal_packs").innerHTML = "";
    return;
  }
  const worst = packs.reduce((a, b) => (b.cell_max_mv - b.cell_min_mv > a.cell_max_mv - a.cell_min_mv ? b : a));
  $("bal_summary").innerHTML = kv([
    ["Difference in charge between batteries", spread(packs.map((p) => p.soc_percent)) + " % points"],
    ["Difference in voltage between batteries", (spread(packs.map((p) => p.voltage_mv)) / 1000).toFixed(2) + " V"],
    ["Difference in current between batteries", (spread(packs.map((p) => p.current_ma)) / 1000).toFixed(1) + " A"],
    ["Largest cell difference", (worst.cell_max_mv - worst.cell_min_mv) + " mV (battery " + packName(worst) + ")"],
  ]);
  $("bal_packs").innerHTML = packs.map((p) => packCard(p, now)).join("");
}

// ---------------------------------------------------------------- side tree
// Settings and System show one page at a time. A page is any element with
// data-node="Group|Name"; the tree is built from those that apply to this role,
// access level and Advanced choice.

const TREE_SECTIONS = ["settings", "system"];
// The chosen page per section, and the groups the user has folded.
const treePage = {};
const treeFolded = new Set();

function pageApplies(element) {
  for (let e = element; e && !e.classList.contains("tree-body"); e = e.parentElement) {
    if (e.dataset.pane && e.dataset.pane !== ROLE) return false;
    if ("adv" in e.dataset && !advOn()) return false;
    if ("admin" in e.dataset && ACCESS === "viewer") return false;
  }
  return true;
}

function showTreePage(sectionId) {
  const section = $(sectionId);
  const pages = Array.from(section.querySelectorAll("[data-node]"));
  const names = pages.filter(pageApplies).map((e) => e.dataset.node);
  if (!names.includes(treePage[sectionId])) treePage[sectionId] = names[0];
  pages.forEach((e) => e.classList.toggle("tree-off", e.dataset.node !== treePage[sectionId]));
  // A card holding several pages (and their save row) shows with any of them.
  section.querySelectorAll(".tree-host").forEach((host) =>
    host.classList.toggle("tree-off", !host.querySelector("[data-node]:not(.tree-off)")));
  drawTree(sectionId, names);
}

/// Icon for a settings group. Unknown groups get no icon.
const GROUP_ICONS = { Energy: "energy", Solar: "sun", Battery: "battery", Connections: "plug", Unit: "cpu",
  Accounts: "user", Vendor: "box", Control: "toggle", Status: "pulse" };
function groupIcon(group) {
  const name = GROUP_ICONS[group];
  return name ? `<svg class="ico" aria-hidden="true"><use href="#i-${name}"/></svg>` : "";
}

function drawTree(sectionId, names) {
  const groups = new Map();
  names.forEach((name) => {
    const group = name.split("|")[0];
    groups.set(group, (groups.get(group) || []).concat(name));
  });
  const leaf = (name) => {
    const on = name === treePage[sectionId] ? ' class="on" aria-current="page"' : "";
    return `<button type="button" data-page="${esc(name)}"${on}>${esc(name.split("|")[1])}</button>`;
  };
  $(sectionId).querySelector(".side-tree").innerHTML = Array.from(groups, ([group, leaves]) =>
    `<details data-group="${esc(group)}"${treeFolded.has(group) ? "" : " open"}><summary>${groupIcon(group)}${esc(group)}</summary>${leaves.map(leaf).join("")}</details>`).join("");
}

function wireTrees() {
  TREE_SECTIONS.forEach((id) => {
    const tree = $(id).querySelector(".side-tree");
    tree.addEventListener("click", (e) => {
      const page = e.target.dataset.page;
      if (!page) return;
      treePage[id] = page;
      showTreePage(id);
    });
    // toggle does not bubble, hence the capture.
    tree.addEventListener("toggle", (e) => {
      const group = e.target.dataset.group;
      if (e.target.open) treeFolded.delete(group);
      else treeFolded.add(group);
    }, true);
  });
}

// ---------------------------------------------------------------- hardware

const HARDWARE_POLL_MS = 5000;
let hardwareTimer = null;
// Which cards the user opened or folded, kept across refreshes.
const hardwareOpen = {};

function hardwareCard(s) {
  const open = s.title in hardwareOpen ? hardwareOpen[s.title] : !s.collapsed;
  const meters = s.meters.map((m) =>
    `<div class="meter"><div class="kv"><span>${esc(m.label)}</span><b>${esc(m.text)}</b></div>` +
    `<div class="soc-bar"><span style="width:${Number(m.percent).toFixed(1)}%"></span></div></div>`).join("");
  const rows = s.rows.map(([k, v]) => `<div class="kv"><span class="muted">${esc(k)}</span><b>${esc(v)}</b></div>`).join("");
  const cells = (tag, list) => "<tr>" + list.map((c) => `<${tag} title="${esc(c)}">${esc(c)}</${tag}>`).join("") + "</tr>";
  const table = s.table
    ? `<div class="hw-scroll"><table>${cells("th", s.table.columns)}${s.table.rows.map((r) => cells("td", r)).join("")}</table></div>`
    : "";
  return `<details class="card hw-card" data-title="${esc(s.title)}"${open ? " open" : ""}><summary>${esc(s.title)}</summary>${meters}${rows}${table}</details>`;
}

function showHardware(id, report) {
  const box = $(id);
  // Keep the sideways position of wide tables across a refresh.
  const scrolled = Array.from(box.querySelectorAll(".hw-scroll"), (e) => e.scrollLeft);
  box.innerHTML = report.sections.map(hardwareCard).join("");
  box.querySelectorAll(".hw-scroll").forEach((e, i) => { e.scrollLeft = scrolled[i] || 0; });
  box.querySelectorAll("details").forEach((d) => d.addEventListener("toggle", () => { hardwareOpen[d.dataset.title] = d.open; }));
}

async function loadHardware(path, id) {
  const r = await call(path).catch(() => null);
  if (r && r.status === 401) { stopHardware(); show("login"); return; }
  const ok = r && r.ok && r.j && r.j.sections;
  msg("hw_msg", ok ? "Updated " + new Date().toLocaleTimeString() + "." : "Could not read from the unit.", ok ? "" : "err");
  if (ok) showHardware(id, r.j);
}

/// One request at a time: the unit is slow enough for them to pile up.
async function pollHardware(timer) {
  if (!document.hidden) await loadHardware("/api/v1/hardware", "hw_live");
  if (hardwareTimer === timer) hardwareTimer = setTimeout(() => pollHardware(hardwareTimer), HARDWARE_POLL_MS);
}

function startHardware() {
  stopHardware();
  hardwareTimer = setTimeout(() => pollHardware(hardwareTimer), 0);
  loadHardware("/api/v1/hardware/info", "hw_info");
}

function stopHardware() {
  clearTimeout(hardwareTimer);
  hardwareTimer = null;
}

// ---------------------------------------------------------------- plumbing

/// Raw fetch for both APIs: bridge answers `{ok}`, driver answers the object
/// itself, so the shape is decided by the caller.
async function get(path, body) {
  const opt = body === undefined ? {} : { method: "POST", headers: H, body: JSON.stringify(body) };
  return fetch(path, opt);
}

/// JSON call with the status kept; never throws on auth so both roles can
/// send the user to the sign-in card.
async function call(path, body) {
  const opt = body === undefined ? {} : { method: "POST", headers: H, body: JSON.stringify(body) };
  const r = await fetch(path, opt);
  let j = null;
  try { j = await r.json(); } catch (e) { j = null; }
  return { status: r.status, ok: r.ok, j };
}

function msg(id, text, cls) {
  const e = $(id);
  if (!e) return;
  e.textContent = text;
  e.className = "small " + (cls || "muted");
}

function kv(pairs) {
  return pairs.filter((p) => p[1] !== undefined && p[1] !== null)
    .map(([k, v]) => `<div class="kv"><span>${esc(k)}</span><b>${esc(v)}</b></div>`).join("");
}

// Power is shown as current per phase, since the main fuses are rated in
// amps: total watts / (3 phases x 230 V). Energy stays in kWh.
const PHASE_W_PER_A = 690;
const PHASE_V = 230;
function wToA(w) { return Math.round((w / PHASE_W_PER_A) * 100) / 100; }
// An input shown in A maps back to W; a value the user did not touch keeps
// the exact W it came from, so rounding never changes a stored limit.
function aToW(a, originalW) {
  return originalW !== undefined && a === wToA(originalW) ? originalW : Math.round(a * PHASE_W_PER_A);
}
function setAmpInput(id, w) {
  const el = $(id);
  if (!el) return;
  el.dataset.w = w;
  el.value = wToA(w);
}
function ampInputW(id) {
  const el = $(id);
  const original = el.dataset.w === undefined ? undefined : Number(el.dataset.w);
  return aToW(+el.value || 0, original);
}
function fmtA(w) {
  if (w === undefined || w === null) return "–";
  const a = w / PHASE_W_PER_A;
  return (a >= 0 ? "" : "−") + Math.abs(a).toFixed(1) + " A";
}
// One phase's own current: that phase's watts at its 230 V. fmtA divides by
// all three phases (690 W per A), which is right only for the total of a
// balanced load; per phase it understates the current by a factor of three.
function fmtPhaseA(w) {
  if (w === undefined || w === null) return "–";
  const a = w / PHASE_V;
  return (a >= 0 ? "" : "−") + Math.abs(a).toFixed(1) + " A";
}
const kw = fmtA;
const fmtkW = fmtA;
const fmtW = fmtA;
function ago(ts, now) {
  if (!ts) return "never";
  const d = now - ts;
  return d < 60 ? d + " s ago" : Math.round(d / 60) + " min ago";
}

// ---------------------------------------------------------------- hero

// A flow under 0.3 A per phase (about 207 W total at 690 W per A) is treated
// as stopped. Below that the meter noise would make the arrows jitter.
const FLOW_MIN_A = 0.3;
const FLOW_MIN_W = FLOW_MIN_A * PHASE_W_PER_A;
function flowMoving(w) {
  return typeof w === "number" && Math.abs(w) >= FLOW_MIN_W;
}

function setArc(id, active, rev) {
  const el = document.getElementById(id);
  // The soft glow under each line (g_<name>) lights up with its line.
  const glow = document.getElementById("g_" + id.slice(2));
  if (glow) glow.classList.toggle("active", !!active);
  if (el) {
    el.classList.toggle("active", !!active);
    // Arcs are drawn node -> centre; `rev` flips the animation for the
    // flows that can run the other way (battery charging, grid export).
    el.classList.toggle("rev", !!active && !!rev);
  }
}

// The battery counts as idle while the current shown for it on the overview
// (W / 690 W per A, like every other figure there) is within this many amps of
// zero, either way. It is the shown figure and not the pack's own DC current,
// so what the page says and what the label says always agree.
const BATTERY_IDLE_A = 0.2;
const BATTERY_IDLE_W = BATTERY_IDLE_A * PHASE_W_PER_A;

/// Direction of the battery flow: "charging", "discharging" or "idle".
function batteryDirection(watts) {
  return watts > BATTERY_IDLE_W ? "charging" : watts < -BATTERY_IDLE_W ? "discharging" : "idle";
}

/// The words in the middle of the diagram: what the battery is doing now.
function renderHubState(direction) {
  const st = $("s_state");
  if (!st) return;
  st.textContent = direction === "idle" ? "IDLE" : direction.toUpperCase();
  const sub = $("s_sub");
  if (sub) sub.textContent = direction === "charging" ? "Battery is charging"
    : direction === "discharging" ? "Battery is supplying the house"
    : "Battery is idle";
}

/// Drive the flow diagram. Same element ids as the original driver page:
/// v_pv / v_grid / v_bat / v_load / v_soc, bat_fill, soc_bar, s_meta.
/// Per-phase lines under the grid figure. `watts` is three phase values, or
/// null when there is no meter; the lines are hidden then, not shown as "–".
// Measured per-phase current from the meter, A (null when not sent). Preferred
// over W / 230 V, which ignores reactive current and reads low on a house with
// inductive loads.
let gridAmps = null;
function phaseText(i, w) {
  const a = gridAmps && gridAmps[i];
  if (a === undefined || a === null) return fmtPhaseA(w);
  return a.toFixed(1) + " A";
}
// The grid total in A: the average of the measured phase currents, with the
// sign of the power (export is negative).
function gridTotalText(grid) {
  if (!gridAmps || gridAmps.length !== 3) return fmtA(grid);
  const avg = (gridAmps[0] + gridAmps[1] + gridAmps[2]) / 3;
  return (grid < 0 ? "−" : "") + avg.toFixed(1) + " A";
}
function renderGridPhases(watts) {
  const el = $("p_grid");
  if (!el) return;
  if (!Array.isArray(watts) || watts.length !== 3) {
    el.style.display = "none";
    return;
  }
  el.style.display = "";
  const rows = el.querySelectorAll("tspan");
  watts.forEach((w, i) => { rows[i].textContent = "L" + (i + 1) + " " + phaseText(i, w); });
}

// `extra` is optional and holds what only some sources have: `priceText` (the
// electricity price now, already formatted).
function renderHero(pv, grid, bat, load, soc, meta, gridPhases, extra) {
  if (!$("v_pv")) return;
  const f = (w) => (w === undefined || w === null ? "–" : fmtkW(w));
  $("v_pv").textContent = f(pv);
  $("v_grid").textContent = grid === undefined || grid === null ? "–" : gridTotalText(grid);
  $("v_bat").textContent = f(bat);
  $("v_load").textContent = f(load);
  $("v_soc").textContent = soc == null ? "–" : soc.toFixed(0) + " %";
  const direction = batteryDirection(bat);
  renderHubState(direction);
  $("v_bat").setAttribute("class", "node-val " + (direction === "charging" ? "charge" : direction === "discharging" ? "draw" : "node-val"));
  const price = $("s_price");
  if (price) price.textContent = extra && extra.priceText ? extra.priceText : "";

  // The battery's liquid fills the cylinder between its top and bottom rims.
  const top = 270, bot = 420, h = bot - top;
  const frac = Math.max(0, Math.min(1, (soc || 0) / 100));
  $("bat_fill").setAttribute("y", String(bot - h * frac));
  $("bat_fill").setAttribute("height", String(Math.max(0, h * frac)));
  const bar = $("soc_bar");
  if (bar) bar.style.width = Math.max(0, Math.min(100, soc || 0)) + "%";

  // Every arc is drawn from its node towards the centre, so an animation
  // running forwards means "into the centre". A flow below FLOW_MIN_W counts
  // as stopped: no animation, same as an idle line.
  setArc("a_pv", flowMoving(pv));
  // grid > 0 = import (grid -> centre, as drawn); grid < 0 = export (reverse).
  setArc("a_grid", flowMoving(grid), grid < 0);
  // bat > 0 = charging (centre -> battery, reversed); bat < 0 = discharging.
  setArc("a_bat", direction !== "idle" && flowMoving(bat), bat > 0);
  // The house only ever draws power from the centre, so its arc always runs
  // centre -> house (reversed). Forwards would show power flowing out of the house.
  setArc("a_load", flowMoving(load), true);
  renderGridPhases(gridPhases);
  heroState = { pv, grid, bat, load, soc, gridPhases };
  renderFlowDetail();
  const m = $("s_meta");
  if (m) m.textContent = meta || "";
}

// The last figures drawn, so a click can explain them without a new request.
let heroState = null;
let selectedFlow = null;

/// What a symbol of the flow diagram stands for, with its current figures.
function describeFlow(key, h) {
  const fmtTotal = (w) => (w === undefined || w === null ? "–" : fmtkW(w));
  if (key === "pv") {
    return { title: "Solar", rows: [
      ["Now", fmtTotal(h.pv)],
      ["Status", h.pv > 20 ? "producing" : "not producing"],
    ] };
  }
  if (key === "grid") {
    const direction = h.grid > 20 ? "importing from the grid" : h.grid < -20 ? "exporting to the grid" : "idle";
    const rows = [["Now", fmtTotal(h.grid)], ["Direction", direction]];
    if (Array.isArray(h.gridPhases) && h.gridPhases.length === 3) {
      h.gridPhases.forEach((w, i) => rows.push(["Phase L" + (i + 1), phaseText(i, w)]));
    }
    return { title: "Grid", rows };
  }
  if (key === "ev") {
    return { title: "Car charger", rows: [["Now", fmtTotal(evNow)], ["Status", evReason || "–"]] };
  }
  if (key === "bat") {
    return { title: "Battery", rows: [
      ["Now", fmtTotal(h.bat)],
      ["Direction", batteryDirection(h.bat)],
      ["Charged", h.soc == null ? "–" : Math.round(h.soc) + " %"],
    ] };
  }
  return { title: "Load", rows: [
    ["Now", fmtTotal(h.load)],
    ["Meaning", "power the house uses"],
  ] };
}

/// Fill the detail box for the selected symbol. Keeps the selection across
/// refreshes, so the figures stay current while it is open.
function renderFlowDetail() {
  const box = $("flow_detail");
  if (!box) return;
  document.querySelectorAll(".flow .fnode").forEach((el) => {
    el.classList.toggle("sel", el.dataset.flow === selectedFlow);
    el.setAttribute("aria-pressed", el.dataset.flow === selectedFlow ? "true" : "false");
  });
  if (!selectedFlow || !heroState) {
    box.textContent = "Tap Solar, Grid, Battery or Load for details.";
    return;
  }
  const d = describeFlow(selectedFlow, heroState);
  box.innerHTML = "<b>" + esc(d.title) + "</b>" + d.rows.map(([k, v]) =>
    treeRow(k, esc(v))).join("");
}

function selectFlow(key) {
  // Tapping the same symbol again closes its details.
  selectedFlow = selectedFlow === key ? null : key;
  renderFlowDetail();
}

function wireFlowNodes() {
  document.querySelectorAll(".flow .fnode").forEach((el) => {
    el.addEventListener("click", () => selectFlow(el.dataset.flow));
    el.addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        selectFlow(el.dataset.flow);
      }
    });
  });
}
wireFlowNodes();

/// Collapsible device rows (the original page's tree look).
function treeGroup(title, inner, open) {
  return '<details class="dt-grp"' + (open === false ? "" : " open") + '><summary>' + esc(title) + "</summary>" + inner + "</details>";
}
function treeRow(k, v) {
  return '<div class="dt-row"><span class="dt-k">' + esc(k) + '</span><span class="dt-v">' + v + "</span></div>";
}

// Charts: 1:1 geometry so axis text is not stretched.
function chartWidth(svg, fb) { const w = svg && svg.clientWidth ? svg.clientWidth : fb; return Math.max(260, Math.round(w)); }
function chartHeight(svg, fb) { const h = svg && svg.clientHeight ? svg.clientHeight : fb; return Math.max(160, Math.round(h)); }
function setViewBox(svg, W, H) { if (svg) svg.setAttribute("viewBox", "0 0 " + W + " " + H); }
function fsChart(svg) {
  if (document.fullscreenElement) { document.exitFullscreen().catch(() => {}); return; }
  if (svg.requestFullscreen) {
    svg.requestFullscreen().then(() => {
      setTimeout(() => { if (svg.id === "histchart") renderHistory(); else refreshPlanView(); }, 120);
    }).catch(() => {});
  }
}
document.addEventListener("fullscreenchange", () => {
  if (!document.fullscreenElement) { renderHistory(); refreshPlanView(); }
});
window.addEventListener("resize", () => { renderHistory(); refreshPlanView(); });

function show(which) {
  ["setup", "login", "overview", "batteries", "history", "plan", "schedule", "settings", "hardware", "system", "logs"]
    .forEach((id) => { const e = $(id); if (e) e.hidden = id !== which; });
  const rs = $("role-state");
  if (rs) rs.textContent = ROLE ? "running: " + ROLE + " role" : "";
  $("nav").hidden = which === "setup" || which === "login";
  $("mode").hidden = which === "setup" || which === "login";
  // The big logo sits on those two cards, so the small header one would repeat it.
  $("hdr-logo").hidden = which === "setup" || which === "login";
  if (which === "setup" || which === "login") $("whoami").hidden = true;
  if (which !== "hardware") stopHardware();
  // The footer (and its sign-out link) only belongs on the authenticated app,
  // not on the first-run setup or login cards.
  const appPane = which !== "setup" && which !== "login";
  const f = $("sitefoot");
  if (f) f.hidden = !appPane;
  placeHero(which);
  // The chart is sized from the element's box, which is zero while hidden:
  // redraw when the pane is actually shown (and after the layout settles).
  if (which === "history") {
    wireHistoryChart();
    resetHistDates();
    renderHistory();
    setTimeout(renderHistory, 60);
  }
}

// The power flow is also shown on the sign-in view, below the form, fed by the
// one endpoint that needs no session.
const LIVE_POLL_MS = 5000;
let liveTimer = null;

function placeHero(view) {
  const hero = $("hero");
  if (!hero) return;
  clearInterval(liveTimer);
  liveTimer = null;
  if (view === "login") {
    $("login").appendChild(hero);
    hero.hidden = true; // until there are figures to show
    refreshLive();
    liveTimer = setInterval(refreshLive, LIVE_POLL_MS);
  } else {
    $("overview").prepend(hero);
    hero.hidden = false;
  }
}

async function refreshLive() {
  const r = await call("/api/v1/live").catch(() => null);
  if (!liveTimer || !r) return; // signed in meanwhile, or unreachable
  const live = r.ok && r.j;
  $("hero").hidden = !live;
  if (!live) return;
  gridAmps = live.grid_phase_a || null;
  renderHero(live.pv_w, live.grid_w, live.battery_w, live.load_w, live.soc_percent,
    "updated " + new Date(live.updated_at * 1000).toLocaleTimeString(), live.grid_phase_w);
}

function applyRolePanes() {
  document.querySelectorAll("[data-pane]").forEach((e) => {
    // Nav buttons carry data-pane as a tab identifier, not a role marker;
    // their visibility is decided below.
    if (e.matches("nav button")) return;
    e.hidden = e.dataset.pane !== ROLE;
  });
  document.querySelectorAll("nav button[data-pane]").forEach((b) => {
    // Every tab exists in both roles except the raw log view, which reads
    // the bridge's log file.
    // The per-pack view reads the driver's own CAN telemetry.
    b.hidden = (b.dataset.tab === "logs" && ROLE !== "bridge") || (b.dataset.tab === "batteries" && ROLE !== "driver");
  });
}

// ---------------------------------------------------------------- currency
// The planner works in the market currency (EUR). The page can show kronor
// instead, using Nord Pool's rate for each delivery day as the driver reports
// it. The choice is the "Show prices in" setting.

const RATE_MAX_AGE_MS = 15 * 60 * 1000;
const RATE_RETRY_MS = 60 * 1000;
// currency: what to show; rate: shown units per market unit, for today.
let FX = { currency: null, rate: null, at: 0 };
let fxTriedAt = 0;

// The newest day's rate that is not in the future, else any known one.
function currentRate(slots, now) {
  const known = slots.filter((s) => s.rate > 0);
  const started = known.filter((s) => s.start <= now);
  const pick = started.length ? started[started.length - 1] : known[0];
  return pick ? pick.rate : null;
}

async function refreshRate() {
  const now = Date.now();
  if (now - FX.at < RATE_MAX_AGE_MS || now - fxTriedAt < RATE_RETRY_MS) return;
  fxTriedAt = now;
  const seconds = Math.floor(now / 1000);
  const r = await call("/api/v1/prices/range?from=" + (seconds - 86400) + "&to=" + (seconds + 900));
  if (!r.ok || !r.j || !r.j.display_currency) return;
  const rate = currentRate(r.j.slots || [], seconds);
  FX = { currency: r.j.display_currency, rate, at: rate === null ? 0 : now };
  refreshPriceTexts();
}

// Asks again right away, after the setting changed.
function resetRate() {
  FX = { currency: null, rate: null, at: 0 };
  fxTriedAt = 0;
  refreshRate();
}

function marketCurrency() {
  const p = window.LASTSTATE && window.LASTSTATE.prices;
  return (p && p.currency) || "EUR";
}

// Whether amounts are converted; false while no rate is known.
function converting() {
  return FX.rate !== null && FX.currency !== marketCurrency();
}

function priceUnit() {
  const currency = converting() ? FX.currency : marketCurrency();
  return currency === "SEK" ? "kr" : currency;
}
// `rate` is the delivery day's own rate when the caller has it.
function toShownPrice(value, rate) { return converting() ? value * (rate || FX.rate) : value; }
function fmtPrice(value) { return toShownPrice(value).toFixed(2) + " " + priceUnit() + "/kWh"; }
function fmtMoney(value) { return value == null ? "?" : toShownPrice(value).toFixed(2) + " " + priceUnit(); }

// Rewrites the "<number> EUR" amounts in texts composed by the driver.
function convertEurText(text, rate) {
  if (!rate) return text;
  return String(text).replace(/(-?\d+(?:\.\d+)?) EUR\b(?!\/MWh)/g, (all, n) => (n * rate).toFixed(2) + " kr");
}
function localPriceText(text) {
  return convertEurText(text, converting() && FX.currency === "SEK" && marketCurrency() === "EUR" ? FX.rate : null);
}

function exchangeNote() {
  if (converting()) return "Nord Pool rate: 1 " + marketCurrency() + " = " + FX.rate.toFixed(2) + " " + priceUnit();
  return FX.currency && FX.currency !== marketCurrency() ? "no exchange rate yet, showing " + marketCurrency() : "prices in " + priceUnit();
}

// The settings are stored in EUR; show what each one is in kronor.
const EUR_SETTINGS = ["cfg_tariff_markup", "cfg_tariff_hourly_extra", "cfg_tariff_export_fee",
  "cfg_tariff_export_floor", "cfg_wear", "cfg_opt_spread"];

function updateKrHints() {
  for (const id of EUR_SETTINGS) {
    const input = $(id);
    if (!input) continue;
    let hint = $(id + "_kr");
    if (!hint) {
      hint = document.createElement("div");
      hint.id = id + "_kr";
      hint.className = "muted small";
      input.insertAdjacentElement("afterend", hint);
      input.addEventListener("input", updateKrHints);
    }
    const value = parseFloat(input.value);
    hint.textContent = converting() && isFinite(value) ? "≈ " + (value * FX.rate).toFixed(3) + " " + priceUnit() + "/kWh" : "";
  }
}

function refreshPriceTexts() {
  updateKrHints();
  if (window.LASTSTATE && ROLE === "driver") renderDriverState(window.LASTSTATE);
}

// ---------------------------------------------------------------- auth

// The driver role stores one admin password; the bridge keeps a user map.
// The user name is whatever the operator typed - never a remembered value,
// which is how a form default silently overrode the input.

async function loadCreds() {
  // Shows/hides the user field and offers a default name; the submit path
  // reads the input itself.
  if (ROLE !== "bridge") return;
  const r = await call("/api/v1/config");
  const names = ((r.j || {}).users) || [];
  const u = $("li_user");
  if (u && !u.value && Array.isArray(names) && names.length === 1) u.value = names[0];
}

async function boot() {
  const r = await call("/api/v1/role");
  const j = r.j || {};
  // The role decides which sign-in fields exist, so it is known before any
  // card is shown - otherwise the login card was rendered without a user
  // field and the submit fell back to a default name.
  ROLE = j.role || "";
  setBrand(j.brand);
  applyRolePanes();
  applyAccess(j);
  await loadCreds();
  if (j.setup_required) { show("setup"); return; }
  if (!j.authed) { show("login"); return; }
  startApp();
}

// The logo text; textContent keeps a typed name from being read as markup.
function setBrand(name) {
  const t = (name || "").trim() || "nomaldo";
  document.querySelectorAll(".logo span").forEach((e) => { e.textContent = t; });
  const big = document.querySelector(".logo-lg");
  if (big) big.setAttribute("aria-label", t);
  document.title = t;
}

async function doSetup() {
  const body = {
    user: ROLE === "bridge" ? ($("su_user").value.trim() || "operator") : "admin",
    password: $("su_pw").value,
    device_name: $("su_name").value,
    broker_url: $("su_url").value,
  };
  const r = await call("/api/v1/setup", body);
  if (r.ok) { $("su_pw").value = ""; msg("su-msg", "created — log in"); show("login"); $("li_user").value = body.user; }
  else msg("su-msg", "failed: " + ((r.j && r.j.error) || ("HTTP " + r.status)), "warn");
}

async function doLogin() {
  const user = ($("li_user") && $("li_user").value.trim()) || "admin";
  const r = await call("/api/v1/login", { user, password: $("li_pw").value });
  // A fresh page, so nothing filled or locked for an earlier user remains.
  if (r.ok) { $("li_pw").value = ""; location.reload(); }
  else msg("li-msg", r.status === 401 ? "unknown user or wrong password" : ("log in failed: HTTP " + r.status), "warn");
}

async function doLogout() {
  await get("/api/v1/logout", {});
  if (es) { es.close(); es = null; }
  clearInterval(timer);
  timer = null;
  // Another user may log in next: start over.
  location.reload();
}

async function startApp() {
  show("overview");
  document.querySelectorAll("nav button").forEach((x) => { if (x.id !== "adv-toggle") x.classList.toggle("on", x.dataset.tab === "overview"); });
  await loadStatus();
  startStream();
  wireHistoryChart();
  resetHistDates();
  loadHistory().then(renderHistory);
  loadEvents();
}

// ---------------------------------------------------------------- status

/// Both roles answer `/api/status`; the bridge wraps the vendor front's
/// snapshot, the driver answers its telemetry state directly.
async function loadStatus() {
  const r = await call("/api/v1/status");
  if (r.status === 401) { show("login"); return; }
  // The page renders the plan controls/values from the config; make sure it is
  // loaded even if Settings was never opened (a reload otherwise applied from
  // an empty document, wiping fields to their defaults).
  if (!CFG) loadConfig().then(() => { if (CFG) preselectPlan(); });
  if (!r.ok || !r.j) return;
  if (ROLE === "bridge") renderBridge(r.j);
  else { renderDriverState(r.j); }
  if (ROLE === "bridge") renderBridgeExtras(r.j);
}

function startStream() {
  if (es) es.close();
  es = new EventSource("/api/v1/stream");
  es.onmessage = (ev) => {
    let st = null;
    try { st = JSON.parse(ev.data); } catch (e) { return; }
    // A state frame is telemetry only; the vendor status snapshot is what
    // carries `telemetry` keyed by report. Rendering a state into the bridge
    // view blanked the battery card right after page load.
    if (st.kind === "state") {
      // State frames are telemetry; the bridge view is built from the status
      // snapshot, so refresh that (coalesced to one request per second).
      if (ROLE === "bridge") {
        const now = Date.now();
        if (!app.pendingStatus && now - (app.lastStatus || 0) > 1000) {
          app.pendingStatus = true;
          call("/api/v1/status").then((r) => {
            app.pendingStatus = false;
            app.lastStatus = Date.now();
            if (r.ok && r.j) { snap = r.j; renderBridge(r.j); }
          });
        }
      } else {
        renderDriverState(st);
      }
      return;
    }
    if (ROLE === "bridge") { snap = st; renderBridge(st); }
    else { renderDriverState(st); }
  };
  clearInterval(timer);
  timer = setInterval(() => { if (!es || es.readyState === 2) loadStatus(); }, 30000);
}

// ---------------------------------------------------------------- bridge

const MODE_NAME = { auto: "Auto", optimize: "Cost optimizer", idle: "Idle", charge: "Charge", discharge: "Discharge" };
const MODE_HELP = {
  "auto": "Auto — the battery just follows its own built-in behaviour; this software does not move energy based on electricity prices. Your charge/discharge limits, the reserve, and any schedule overrides still apply.",
  "optimize": "Cost optimizer — the software watches the electricity price (and the solar forecast), charges the battery when energy is cheap and powers the home from it when energy is expensive, to lower your bill. Your reserve and limits are always respected.",
  "idle": "Idle — battery held at 0 A (no charge, no discharge).",
  "charge": "Charge — charge at the charge limit (up to the max SOC), regardless of price.",
  "discharge": "Discharge — discharge at the discharge limit (down to the reserve), regardless of price.",
};
// The Plan selector combines the mode with the Cost Optimizer's model, so a
// user can compare the two planning methods side by side before applying.
// Values: "auto", "optimize:greedy", "optimize:dp", plus the manual modes
// (advanced only). Labels are written for laypeople.
const PLAN_OPTIONS_BASIC = [
  ["auto", "Auto"],
  ["optimize:greedy", "Quick"],
  ["optimize:dp", "Optimal"],
  ["optimize:simple", "Simple"],
  ["optimize:simple_forecast", "History based predict"],
];
const PLAN_OPTIONS_ADV = PLAN_OPTIONS_BASIC.concat([
  ["idle", "Idle"],
  ["charge", "Charge"],
  ["discharge", "Discharge"],
]);
// Mode key ("auto"/"optimize"/"idle"/...) from a combined selector value.
function planOptMode(v) { return (v || "").split(":")[0]; }
// Planner key ("greedy"/"dp") from a combined selector value (optimize only).
function planOptPlanner(v) { const parts = (v || "").split(":"); return parts[1] || "greedy"; }

const MODES_BASIC = ["auto", "optimize"];
const MODES_ALL = ["auto", "optimize", "idle", "charge", "discharge"];

// Plain-language help for the Cost Optimizer's planning method.
const PLANNER_HELP = {
  "greedy": "Quick heuristic: charges in clearly cheap quarters and discharges in clearly expensive ones. Fast, easy to follow, and captures most of the savings.",
  "simple": "Charges whenever the price is low and uses the battery only when the price is high enough above that; otherwise it keeps the charge.",
  "simple_forecast": "Like Simple, but keeps stored energy for a higher price later in the next 24 hours instead of selling early. Uses the solar forecast and the learned household usage when they are available.",
  "dp": "Full cost-optimal plan: works out the cheapest possible schedule for the whole planning horizon at once, taking the buy and sell prices, solar and your usage into account. Uses a little more CPU but typically saves a bit more.",
};

// ---------------------------------------------------------------- advanced

function advOn() { return document.body.classList.contains("adv"); }
function setAdv(on) {
  document.body.classList.toggle("adv", on);
  try { localStorage.setItem("emaldo_adv", on ? "1" : "0"); } catch (e) {}
  const t = $("adv-toggle");
  if (t) t.classList.toggle("on", on);
  // Rebuild the option list for the new level, keeping the current selection.
  fillModeSelect();
}
/// Rebuild the Plan selector's option list for the current level (basic vs
/// advanced). Does NOT change the user's current selection unless `select` is
/// given — so a background status refresh never yanks the choice back to the
/// applied value.
function fillModeSelect(select) {
  const sel = $("p_mode");
  if (!sel) return;
  const opts = advOn() ? PLAN_OPTIONS_ADV : PLAN_OPTIONS_BASIC;
  const have = Array.from(sel.options).map((o) => o.value);
  const want = opts.map(([v]) => v);
  const same = have.length === want.length && want.every((v) => have.includes(v));
  if (!same) {
    const cur = sel.value;
    sel.innerHTML = opts.map(([v, label]) => `<option value="${v}">${label}</option>`).join("");
    if (cur) sel.value = cur;
  }
  if (select !== undefined && document.activeElement !== sel) sel.value = select;
}

function renderBridge(s) {
  snap = s;
  const tele = s.telemetry || {};
  const pf = tele.power_flow && tele.power_flow.value;
  const bat = tele.battery && tele.battery.value;
  const first = bat && bat.items && bat.items[0];

  $("soc").textContent = first ? first.soc + "%" : "–";
  $("soc-sub").innerHTML = first
    ? kv([["SOH", first.soh + "%"], ["energy", Math.round(first.current_energy_wh) + " / " + first.full_energy_wh + " Wh"],
          ["voltage", (first.voltage_mv / 1000).toFixed(1) + " V"], ["current", (first.current_ma / 1000).toFixed(1) + " A"],
          ["cycles", first.cycle_count], ["module", first.barcode || first.id_info]])
    : '<span class="muted">no battery read yet</span>';

  $("power").innerHTML = pf
    ? kv([["battery", kw(pf.battery_w) + (pf.battery_w > 0 ? " charging" : pf.battery_w < 0 ? " discharging" : " idle")],
          ["solar", kw(pf.solar_w)],
          ["grid", kw(pf.grid_w) + (pf.grid_w > 0 ? " import" : pf.grid_w < 0 ? " export" : "")],
          ["load", kw((pf.addition_load_w || 0) + (pf.other_load_w || 0))],
          ["EV", kw(pf.ev_w)],
          ["third-party PV", pf.thirdparty_pv_on ? "on" : "off"],
          ["sampled", ago(tele.power_flow.ts, s.now)]])
    : '<span class="muted">no power read yet</span>';

  const t = s.today || {};
  $("today").innerHTML = kv([["date", t.date], ["charged", t.charged_wh + " Wh"], ["discharged", t.discharged_wh + " Wh"],
    ["imported", t.imported_wh + " Wh"], ["exported", t.exported_wh + " Wh"], ["solar", t.solar_wh + " Wh"], ["load", t.load_wh + " Wh"]]);

  $("conn").innerHTML = kv([
    ["vendor app", ago(s.app_last_seen, s.now) + " seen"],
    ["Home Assistant", s.ha_age_s === null || s.ha_age_s === undefined ? "never" : s.ha_age_s + " s ago"],
    ["logins", s.logins],
    ["relay frames", s.relay && s.relay.frames],
    ["device end", s.relay && s.relay.device_end ? "seen" : "not seen"],
    ["API hits", Object.values(s.hits || {}).reduce((a, n) => a + n, 0)],
  ]);

  // Hero: the vendor module's own numbers.
  const ev = pf ? (pf.ev_w || 0) : 0;
  gridAmps = null;
  renderHero(
    pf ? pf.solar_w : null,
    pf ? pf.grid_w : null,
    pf ? pf.battery_w : null,
    pf ? (pf.addition_load_w || 0) + (pf.other_load_w || 0) : null,
    first ? first.soc : null,
    pf ? "updated " + ago(tele.power_flow.ts, s.now) + (ev ? " · EV " + kw(ev) : "") : "no power read yet",
    null, // the bridge's power figures have no per-phase reading
  );

  renderBridgeExtras(s);
  renderPolicy(s.optimizer || { policy: { mode: (s.mode_status && s.mode_status.mode) || "" } }, s);
}

function renderBridgeExtras(s) {
  const tele = s.telemetry || {};
  const bat = tele.battery && tele.battery.value;
  const first = bat && bat.items && bat.items[0];

  const alarms = [];
  (s.errors || []).forEach((e) => alarms.push("settings: " + e));
  const inv = s.accessories && s.accessories.inverter;
  (Array.isArray(inv) ? inv : []).forEach((i) => {
    ["battery_exceptions", "inverter_exceptions", "grid_exceptions", "system_exceptions", "mppt_exceptions", "present_exceptions", "dc_exceptions"]
      .forEach((k) => { if (i[k]) alarms.push(i.id_info + " " + k + "=0x" + i[k].toString(16)); });
  });
  if (first && first.faults) alarms.push("battery faults=0x" + first.faults.toString(16));
  $("alarms").innerHTML = alarms.length ? alarms.map((a) => '<div class="warn">' + esc(a) + "</div>").join("")
    : '<span class="muted">none reported</span>';

  $("temps").innerHTML = first
    ? kv([["BMS", first.bms_temp_c + " °C"], ["electrode A", first.electrode_a_temp_c + " °C"], ["electrode B", first.electrode_b_temp_c + " °C"]])
    : '<span class="muted">no read yet</span>';

  const treeEl = $("s_tree");
  if (treeEl) {
    let t = treeGroup("Battery",
      treeRow("State of charge", "<b>" + (first ? first.soc + " %" : "–") + "</b>") +
      treeRow("Power", first ? fmtkW(first.current_ma * first.voltage_mv / 1e6) : "–") +
      treeRow("Voltage / current", first ? (first.voltage_mv / 1000).toFixed(2) + " V · " + (first.current_ma / 1000).toFixed(1) + " A" : "–") +
      treeRow("Energy", first ? Math.round(first.current_energy_wh) + " / " + first.full_energy_wh + " Wh" : "–"));
    const items = (bat && bat.items) || [];
    if (items.length) {
      t += treeGroup("Packs (" + items.length + ")",
        items.map((x) => treeRow("Pack " + (x.slot != null ? x.slot : "?"),
          (x.soc || 0) + "% · " + ((x.voltage_mv || 0) / 1000).toFixed(2) + " V · " + (x.soh || 0) + "% SOH")).join(""), false);
    }
    t += treeGroup("Vendor front",
      treeRow("app seen", ago(s.app_last_seen, s.now)) +
      treeRow("logins", s.logins) +
      treeRow("relay frames", s.relay && s.relay.frames));
    treeEl.innerHTML = t;
  }

  const sess = (s.relay && s.relay.sessions) || [];
  $("sessions").innerHTML = sess.length
    ? "<table><tr><th>end</th><th>addr</th><th>age</th><th>role</th></tr>" + sess.map((x) =>
      `<tr><td class="mono small">${esc(x.end_id)}</td><td class="mono small">${esc(x.addr)}</td><td>${x.age_s} s</td><td>${x.device ? "module" : "app"}</td></tr>`).join("") + "</table>"
    : '<span class="muted">no E2E sessions</span>';

  const m = s.mode_status || {};
  const badge = $("mode");
  badge.textContent = (m.pinned ? "local mode" : "vendor mode") + " · bridge";
  badge.className = "badge " + (m.pinned ? "ok" : "warn");
  $("foot").textContent = `${s.name || ""} ${s.model || ""} · ${s.timezone || ""} · uptime ${Math.round((s.uptime_s || 0) / 60)} min`;
  const hi = $("ha-info");
  if (hi) hi.textContent = `${location.hostname}:${(s.relay && s.relay.port) || 1051} (e2e) / ${s.ui_port || 4443} (UI)`;
}

// ---------------------------------------------------------------- driver

// Grid energy per quarter-hour (History page): what each settlement slot
// bought, sold and ended at, and how the slots that aimed at zero came out.
function gsMoney(v) {
  const cur = converting() ? FX.currency : marketCurrency();
  const x = converting() ? v * FX.rate : v;
  return x.toFixed(2) + " " + cur;
}
function gsKwh(wh) { return (wh / 1000).toFixed(2) + " kWh"; }
async function loadGridSlots() {
  const table = $("gs_table");
  if (!table) return;
  const r = await call("/api/v1/grid/slots");
  if (!r.ok || !r.j) { $("gs_summary").textContent = "No data from the unit."; return; }
  const slots = r.j.slots || [];
  const len = r.j.slot_secs || 900;
  const nowSlot = Math.floor(Date.now() / 1000 / len) * len;
  // Finished slots with nearly full meter coverage count in the totals.
  const done = slots.filter((s) => s.start < nowSlot && s.secs >= 0.9 * len);
  let netted = 0, aimed = 0, bought = 0, sold = 0, boughtCost = 0, soldValue = 0, priced = true;
  for (const s of done) {
    netted += Math.min(s.import_wh, s.export_wh);
    if (s.aim_secs < 0.5 * s.secs) continue;
    aimed++;
    if (s.net_wh > 0) { bought += s.net_wh; boughtCost += s.net_wh / 1000 * s.buy_eur_kwh; }
    else { sold += -s.net_wh; soldValue += -s.net_wh / 1000 * s.sell_eur_kwh; }
    if (!s.buy_eur_kwh) priced = false;
  }
  let text;
  if (!done.length) {
    text = "No finished quarter-hour recorded yet. The table fills from now on.";
  } else {
    text = done.length + " finished quarter-hours recorded. Bought and sold inside the same quarter-hour: " + gsKwh(netted) + ". ";
    text += aimed
      ? "In " + aimed + " of them the battery followed the house; those ended with " + gsKwh(bought) + " bought"
        + (priced && bought > 0 ? " (" + gsMoney(boughtCost) + ")" : "") + " and " + gsKwh(sold) + " sold"
        + (priced && sold > 0 ? " (" + gsMoney(soldValue) + ")" : "") + "."
      : "In none of them did the battery follow the house.";
  }
  $("gs_summary").textContent = text;
  const rows = ["<tr><th>Quarter-hour</th><th>Bought (Wh)</th><th>Sold (Wh)</th><th>Net (Wh)</th><th>Followed the house</th><th>Measured</th></tr>"];
  for (const s of slots.slice().reverse()) {
    const pct = (a, b) => (b > 0 ? Math.round(100 * Math.min(1, a / b)) + " %" : "–");
    rows.push("<tr><td>" + fmtTime(s.start) + (s.start === nowSlot ? " (running)" : "") + "</td><td>" + Math.round(s.import_wh)
      + "</td><td>" + Math.round(s.export_wh) + "</td><td>" + (s.net_wh > 0 ? "+" : "") + Math.round(s.net_wh)
      + "</td><td>" + pct(s.aim_secs, s.secs) + "</td><td>" + pct(s.secs, s.start === nowSlot ? Date.now() / 1000 - s.start : len) + "</td></tr>");
  }
  table.innerHTML = rows.join("");
}
// The running quarter-hour, from the live status.
function renderGridSlotNow(st) {
  const el = $("gs_now");
  if (!el) return;
  const m = (st && st.meter) || {}, pol = (st && st.policy) || {};
  if (!m.slot_start) { el.textContent = ""; return; }
  const left = Math.max(0, m.slot_start + 900 - Math.floor(Date.now() / 1000));
  let text = "This quarter-hour so far: " + Math.round(m.slot_import_wh || 0) + " Wh bought, " + Math.round(m.slot_export_wh || 0)
    + " Wh sold, net " + ((m.slot_net_wh || 0) > 0 ? "+" : "") + Math.round(m.slot_net_wh || 0) + " Wh, " + Math.floor(left / 60) + " min "
    + (left % 60) + " s left.";
  if (pol.slot_balance_w) text += " Balancing: " + (pol.slot_balance_w > 0 ? "+" : "") + pol.slot_balance_w + " W on the battery setpoint.";
  el.textContent = text;
}

/// "Electricity price now: 0.85 kr/kWh" from the driver's price slots, or ""
/// while there are none. The first slot is the quarter-hour under way.
function priceNowText(prices) {
  const slot = prices && prices.next_slots && prices.next_slots[0];
  return slot ? "Electricity price now: " + fmtPrice(slot.eur_kwh) : "";
}

function renderDriverState(st) {
  if (!st || !st.battery) return;
  snap = st;
  window.LASTSTATE = st;
  renderGridSlotNow(st);
  if (!$("batteries").hidden) renderBatteries(st);
  const pv   = (st.pv && st.pv.power_w) || 0;
  const grid = (st.grid && st.grid.net_w) || 0;
  const bat  = st.battery.power_w || 0;
  const load = (st.load && st.load.net_w) || 0;
  const soc  = nz(st.battery.soc_percent, 0);

  $("soc").textContent = soc.toFixed(1) + "%";
  const dr = st.derate || {};
  $("soc-sub").innerHTML = kv([
    ["power", fmtkW(bat) + " " + batteryDirection(bat)],
    ["sleep", st.sleep && st.sleep.sleeping ? "yes — inverters off" : undefined],
    ["voltage", (st.battery.voltage_v || 0).toFixed(2) + " V"],
    ["current", (st.battery.current_a || 0).toFixed(1) + " A"],
    ["temperature", (st.battery.temp_c || 0).toFixed(1) + " °C"],
    ["remaining", Math.round(st.battery.remaining_wh || 0) + " / " + Math.round(st.battery.capacity_wh || 0) + " Wh"],
    ["health / cycles", Math.round(st.battery.soh_percent || 0) + " % · " + (st.battery.cycle_count || 0)],
    ["protection", dr.enabled === false ? "off"
      : (dr.limit && dr.limit !== "no limit") ? dr.level + "% — " + dr.limit : "no limit"],
    ["applied power", dr.enabled === false ? undefined
      : fmtkW(dr.applied_w || 0) + (dr.requested_w !== undefined && dr.requested_w !== dr.applied_w
        ? " (requested " + fmtkW(dr.requested_w) + ")" : "")],
  ]);
  $("power").innerHTML = kv([
    ["solar", fmtkW(pv)], ["grid", fmtkW(grid) + (grid > 0 ? " import" : grid < 0 ? " export" : "")],
    ["battery", fmtkW(bat)], ["load", fmtkW(load)],
    ["external solar", extPvPower(st.external_pv)],
    ["updated", new Date((st.updated_at || 0) * 1000).toLocaleTimeString()],
  ]);
  const pol = st.policy || {};
  refreshRate();
  renderBoost(pol);
  $("today").innerHTML = kv([
    ["mode", MODE_NAME[appliedMode()] || appliedMode() || "Auto"],
    ["price now", st.prices && st.prices.next_slots && st.prices.next_slots[0]
      ? fmtPrice(st.prices.next_slots[0].eur_kwh) : "–"],
    ["PV forecast today", st.solar && st.solar.kwp ? (st.solar.today_kwh || 0).toFixed(1) + " kWh" : "–"],
  ]);
  $("conn").innerHTML = kv([
    ["MCU", (st.mcu && st.mcu.present) ? "present" : "absent"],
    ["CAN", st.can && st.can.enabled ? (st.can.iface || "can0") + " · " + (st.can.frames || 0) + " frames" : "off"],
    ["grid meter", st.meter && st.meter.available ? "available" : "absent"],
    ["faults", (st.faults && st.faults.length) ? st.faults.join(", ") : "none"],
  ]);
  $("d_sources").innerHTML = kv([
    ["packs", st.battery.modules ? st.battery.modules + " via CAN BMS" : "none"],
    ["inverters", (st.inverters || []).map((i) => i.index + (i.running ? "✓" : "✗")).join(" ") || "–"],
  ]);

  gridAmps = st.meter && st.meter.available ? st.meter.current_a : null;
  renderHero(pv, grid, bat, load, soc,
    "updated " + new Date((st.updated_at || 0) * 1000).toLocaleTimeString() +
    " · MCU " + (st.mcu && st.mcu.present ? "present" : "absent") +
    (st.faults && st.faults.length ? " · FAULTS: " + st.faults.join(", ") : ""),
    st.meter && st.meter.available ? st.meter.power_w : null,
    { priceText: priceNowText(st.prices) });

  // Device tree, the same grouping the original page had.
  let tree = "";
  tree += treeGroup("Battery",
    treeRow("State of charge", "<b>" + (st.battery.soc_percent || 0).toFixed(1) + " %</b>") +
    treeRow("Power", fmtkW(st.battery.power_w)) +
    treeRow("Voltage / current", (st.battery.voltage_v || 0).toFixed(2) + " V · " + (st.battery.current_a || 0).toFixed(1) + " A") +
    treeRow("Temperature", (st.battery.temp_c || 0).toFixed(1) + " °C") +
    treeRow("Remaining", Math.round(st.battery.remaining_wh || 0) + " / " + Math.round(st.battery.capacity_wh || 0) + " Wh") +
    treeRow("Health / cycles", (st.battery.soh_percent || 0).toFixed(0) + " % · " + (st.battery.cycle_count || 0)));
  const packs = (st.can && st.can.batteries) || [];
  if (packs.length) {
    tree += treeGroup("Packs (" + packs.length + ")",
      packs.map((x) => treeRow("Pack " + x.cabinet + "·" + x.position,
        (x.soc_percent || 0) + "% · " + ((x.voltage_mv || 0) / 1000).toFixed(2) + " V · " +
        ((x.current_ma || 0) / 1000).toFixed(2) + " A")).join(""), false);
  }
  let inv = (st.inverters || []).map((i) => treeRow("Inverter " + i.index, i.running ? "running" : "off")).join("");
  inv += treeRow("MCU", (st.mcu && st.mcu.present) ? "present" : "absent");
  tree += treeGroup("Inverters &amp; MCU", inv);
  let src = treeRow("Grid meter", st.meter && st.meter.available
    ? (st.meter.import_kwh || 0).toFixed(2) + " kWh in · " + (st.meter.export_kwh || 0).toFixed(2) + " kWh out" : "absent");
  if (st.prices && st.prices.area) src += treeRow("Prices", st.prices.area + " · now " +
    (st.prices.next_slots && st.prices.next_slots[0] ? fmtPrice(st.prices.next_slots[0].eur_kwh) : "–"));
  if (st.solar && st.solar.kwp) src += treeRow("PV forecast", st.solar.kwp.toFixed(2) + " kWp · " + (st.solar.today_kwh || 0).toFixed(1) + " kWh today");
  const ext = extPvText(st.external_pv);
  if (ext) src += treeRow("External PV", esc(ext));
  if ($("extpv_status")) $("extpv_status").textContent = ext ? "Status: " + ext : "Status: not in use.";
  if ($("phasebal_status")) {
    const ps = (st.policy || {}).phase_setpoints_w || [], mp = ((st.meter || {}).power_w) || [];
    $("phasebal_status").textContent = ps.length === 3
      ? "Now: inverters " + ps.join(" / ") + " W, grid phases " + mp.join(" / ") + " W."
      : (mp.length === 3 ? "Now: equal thirds, grid phases " + mp.join(" / ") + " W." : "");
  }
  tree += treeGroup("Sources", src);
  const stEl = $("s_tree");
  if (stEl) stEl.innerHTML = tree;

  const badge = $("mode");
  badge.textContent = "direct control · driver";
  badge.className = "badge ok";
  $("foot").textContent = `uptime ${Math.round((st.uptime_s || 0) / 60) || "–"} min`;

  const raw = st.raw || {};
  const keys = Object.keys(raw).sort();
  let html = "<tr><th>block</th><th>value</th></tr>";
  for (const k of keys) html += '<tr><td><code>' + esc(k) + "</code></td><td><code>" + esc(raw[k]) + "</code></td></tr>";
  $("s_raw").innerHTML = keys.length ? html : "";

  renderPolicy({ policy: pol, actuator: st.control || {}, prices: st.prices, solar: st.solar }, null);
}

// ---------------------------------------------------------------- plan

// One line about the main fuse guard for the Plan page.
function fuseText(f) {
  if (!f || f.limit_a === undefined) return "";
  if (!f.enabled) return "Main fuse protection is off.";
  if (!f.meter_ok) return "Main fuse protection: no grid meter data — charging is blocked.";
  const phases = f.phase_a.map((a, i) => "L" + (i + 1) + " " + a.toFixed(1)).join(" · ");
  return "Main fuse protection: " + phases + " A (limit " + f.limit_a.toFixed(1) + " A)"
    + (f.planning_charge_w ? " — the plan counts on " + (f.planning_charge_w / PHASE_W_PER_A).toFixed(1) + " A charging" : "")
    + (f.limiting ? " — limiting charging now" : "");
}

// The external inverter's reading for the Overview power card. Kept apart from
// "solar" (the battery's own PV input) because it is not part of those figures.
// Undefined, which hides the row, when no inverter is configured.
function extPvPower(e) {
  if (!e || !e.enabled) return undefined;
  if (!e.connected) return "not connected";
  return fmtkW(e.ac_power_w) + " · " + e.status;
}

// One line about the external solar inverter; empty when it is not in use.
function extPvText(e) {
  if (!e || !e.enabled) return "";
  if (!e.connected) return "not connected — " + (e.error || "waiting");
  return fmtA(e.ac_power_w) + " · " + e.status + " · " + e.model + " · " + e.lifetime_kwh.toFixed(0) + " kWh total";
}

// Usual Modbus TCP port per inverter type. A port the user typed is kept.
const EXTPV_PORTS = { sunspec: 1502, growatt: 502 };

function suggestExtPvPort() {
  const port = $("cfg_extpv_port");
  if (!port.value || Object.values(EXTPV_PORTS).includes(+port.value)) port.value = EXTPV_PORTS[$("cfg_extpv_kind").value];
}

// The house consumption the plan counts on: the rest of today and tomorrow,
// with the forecast outdoor temperature when the heating term is in use.
function renderLoadForecast(pol) {
  const el = $("c_loadfc");
  if (!el) return;
  const lf = pol.load_forecast;
  const planning = Array.isArray((pol.plan || {}).slots) && pol.plan.slots.length > 0;
  if (!lf || !planning || !(lf.tomorrow_kwh > 0 || lf.today_rest_kwh > 0)) { el.hidden = true; return; }
  const kwh = (v) => (v >= 100 ? Math.round(v) : v.toFixed(1)) + " kWh";
  const deg = (v) => (v === null || v === undefined) ? "" : " at about " + v.toFixed(0) + " °C outdoors";
  let text = "Expected house consumption: " + kwh(lf.today_rest_kwh) + " for the rest of today" + deg(lf.today_rest_temp_c)
    + ", " + kwh(lf.tomorrow_kwh) + " tomorrow" + deg(lf.tomorrow_temp_c) + ".";
  if (!lf.learned) text += " Not enough recorded history yet, so this is the current load held flat; it becomes a learned day profile after a few days.";
  else if (lf.temp_adjusted) text += " Learned from your history, plus " + Math.round(lf.w_per_degree) + " W per degree below " + lf.below_c + " °C.";
  else text += " Learned from your recorded history (" + (lf.profile_days || 0) + " days; workdays and weekends are pooled until each weekday has its own data).";
  el.textContent = text;
  el.hidden = false;
}

function renderPolicy(o, bridgeSnap) {
  const pol = o.policy || {}, ctl = o.actuator || {};
  $("c_mode").textContent = MODE_NAME[appliedMode()] || appliedMode() || "Auto";
  $("c_setpoint").textContent = fmtW(pol.setpoint_w);
  // Plain language first; the technical strings live in the advanced
  // "Technical details" fold.
  $("c_reason").textContent = localPriceText(pol.summary || pol.reason || "");
  $("c_fuse").textContent = fuseText(pol.fuse);
  $("c_last").textContent = ctl.last_plain || (ctl.last_result ? "last: " + ctl.last_result : "");
  renderLoadForecast(pol);
  const rr = $("c_reason_raw");
  if (rr) rr.textContent = localPriceText(pol.reason ? "reason: " + pol.reason : "");
  const lr = $("c_last_raw");
  if (lr) lr.textContent = ctl.last_result ? "last write: " + ctl.last_result : "";
  // Writing is the normal state; only read-only mode is worth a banner.
  // (style.display, not .hidden: the .pill class sets display and would
  // override the hidden attribute.)
  $("c_writes").style.display = ctl.writes_enabled ? "none" : "";
  $("c_writes").textContent = "READ-ONLY (writes disabled)";
  $("c_writes").style.background = "#7a2e2e";
  $("c_wcount").textContent = nz(ctl.write_count, 0);
  $("c_modehelp").textContent = MODE_HELP[pol.mode] || "";
  // Keep the option list in sync with the basic/advanced level, but do not
  // override the user's current selection on every status tick. The chart is
  // drawn by refreshPlanView(), which honours the selection (applied plan or
  // preview for a model that has not been applied yet).
  fillModeSelect();
  // The selector follows whatever plan the engine is actually on. Normally it
  // is already there; after a page (re)load or an Apply it is re-synced, and if
  // the plan changed from elsewhere (MQTT/HA, another tab) the selector moves
  // too instead of showing a stale model. It never overrides a selection the
  // user is in the middle of making.
  // The status now agrees with what was applied: stop overriding it.
  if (snap && snap.policy && lastAppliedMode && snap.policy.mode === lastAppliedMode) lastAppliedMode = null;
  if (snap && snap.policy && lastAppliedPlanner && snap.policy.planner === lastAppliedPlanner) lastAppliedPlanner = null;
  const psel = $("p_mode");
  if (psel && psel.dataset.applied !== appliedPlanOption() && !planAppying) {
    preselectPlan();
  }
  refreshPlanView();
  const links = $("c_links");
  if (links) links.innerHTML = '<a href="#plan">Plan</a> <a href="#schedule">Schedule</a>';
}
// The planner the engine is running. The status carries it straight from the
// config each policy tick, so it is authoritative even before (or without) the
// settings document being loaded. Falls back to the config copy.
function appliedPlanner() {
  const fromStatus = snap && snap.policy && snap.policy.planner;
  if (fromStatus && PLAN_OPTIONS_BASIC.some(([v]) => v === "optimize:" + fromStatus)) return fromStatus;
  if (lastAppliedPlanner) return lastAppliedPlanner;
  return (CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.planner) || "greedy";
}

// The mode the engine is on, preferring what the page just applied (an Apply
// the engine has not picked up yet, or a first render right after it before
// the status confirms it — it must never show the previous mode in between).
function appliedMode() {
  // State::default() has an empty mode until the first policy tick; fall
  // through to the config in that window instead of showing "Auto".
  const fromStatus = snap && snap.policy && snap.policy.mode;
  if (fromStatus && (fromStatus === "auto" || MODES_ALL.includes(fromStatus))) return fromStatus;
  if (lastAppliedMode) return lastAppliedMode;
  return (CFG && CFG.policy && CFG.policy.mode) || "auto";
}

// The selector value for the plan the engine is on ("auto", "optimize:greedy",
// "optimize:dp", or a manual mode).
function appliedPlanOption() {
  const mode = appliedMode();
  return mode === "optimize" ? "optimize:" + appliedPlanner() : mode;
}

// Point the Plan selector at the applied plan and remember what it shows, so
// later status ticks only re-sync when the applied plan changes (or the user
// asked for a re-sync after applying something).
function preselectPlan() {
  const sel = $("p_mode");
  if (!sel) return;
  const want = appliedPlanOption();
  fillModeSelect(want);
  sel.dataset.applied = want;
  planInited = true;
}

// Draw the plan for the option currently chosen in the Plan selector: the
// applied plan when it matches, otherwise a live preview from the backend
// (without applying anything). Auto shows an explicit "no forecast" panel.
let previewPlan = null;      // last previewed plan (for redraw on resize)
let previewPlanner = "";     // which model previewPlan is for
let previewInFlight = "";
async function refreshPlanView() {
  const sel = $("p_mode");
  const opt = sel ? sel.value : "auto";
  const mode = planOptMode(opt);
  const planner = planOptPlanner(opt);
  const appliedMode = (snap && snap.policy && snap.policy.mode) || "";
  const applied = appliedPlanner();
  const matches = mode === appliedMode && (mode !== "optimize" || planner === applied);
  if (mode !== "optimize") {
    showPlanMessage("This model doesn't allow for predicted outcomes. Switch to a Cost optimizer plan to see what it would do over the next 48 hours.");
    return;
  }
  if (matches && snap && snap.policy && snap.policy.plan && snap.policy.plan.slots && snap.policy.plan.slots.length) {
    renderPlanner({ policy: snap.policy });
    return;
  }
  // Non-applied model: show the cached preview if it is for this model, else
  // fetch it once (do not refetch on every status tick).
  if (previewPlan && previewPlanner === planner) {
    renderPlanner({ policy: { plan: previewPlan, mode: "optimize" } });
    setPlanNote("Preview — " + planLabel(planner) + " (not applied). Click “Apply policy” to use it.");
    return;
  }
  if (previewInFlight === planner) return; // already fetching this model
  previewInFlight = planner;
  showPlanMessage("Computing “" + planLabel(planner) + "” preview…");
  const r = await call("/api/v1/preview", { planner, mode: "optimize" });
  previewInFlight = "";
  const j = r.j || {};
  if (!r.ok) { showPlanMessage("Preview failed: " + (j.error || r.status)); return; }
  if (j.plannable && j.plan && j.plan.slots && j.plan.slots.length) {
    previewPlan = j.plan;
    previewPlanner = planner;
    // The user may have changed the selection while the fetch was in flight.
    const nowOpt = $("p_mode") ? $("p_mode").value : "auto";
    if (planOptMode(nowOpt) === "optimize" && planOptPlanner(nowOpt) === planner) {
      renderPlanner({ policy: { plan: previewPlan, mode: "optimize" } });
      setPlanNote("Preview — " + planLabel(planner) + " (not applied). Click “Apply policy” to use it.");
    }
  } else {
    showPlanMessage("No forecast available yet (need prices and, ideally, a PV forecast).");
  }
}

// After the user applies a policy the engine picks it up on its next tick. The
// selector should keep showing the plan the user chose, and the graph should
// not keep showing the preview of the other model in the meantime: point both
// at the chosen plan, and let the next status tick confirm it.
function onPolicyApplied() {
  previewPlan = null;
  previewPlanner = "";
  planInited = false;
  const sel = $("p_mode");
  if (sel) {
    const v = sel.value;
    sel.dataset.applied = planOptMode(v) === "optimize" ? "optimize:" + planOptPlanner(v) : v;
  }
}

function planLabel(planner) {
  // Every planner gets its own name; "Quick plan" is only the greedy one.
  const names = { dp: "Optimal plan", simple: "Simple plan", simple_forecast: "History based predict plan" };
  return names[planner] || "Quick plan";
}
function setPlanNote(text) {
  const note = $("planner_note");
  if (note) note.textContent = text;
}

// Replace the plan chart with a short message (no graph).
function showPlanMessage(text) {
  const svg = $("planner");
  if (svg) { svg.innerHTML = ""; }
  const note = $("planner_note");
  if (note) note.textContent = text;
}

// Time span shown by the Plan graph, in local calendar days. It ends with the
// last day that has published prices, so it moves on when tomorrow's arrive.
function planWindow(days, now, publishedTomorrow) {
  const d = new Date(now * 1000);
  const midnight = (offset) => new Date(d.getFullYear(), d.getMonth(), d.getDate() + offset);
  const last = publishedTomorrow ? 2 : 1;
  return [midnight(last - days).getTime() / 1000, midnight(last).getTime() / 1000];
}

// `prices.tomorrow` is compared with the date here: just after midnight the
// driver may still call the new day "tomorrow" until its next refresh.
function hasTomorrowPrices(prices, now) {
  const d = new Date(now * 1000);
  const today = d.getFullYear() + "-" + String(d.getMonth() + 1).padStart(2, "0") + "-" + String(d.getDate()).padStart(2, "0");
  return !!(prices && prices.tomorrow && prices.tomorrow > today);
}

// Mean of the recorded samples in each `step` seconds, as {t, bat, pv, soc}.
function bucketSamples(samples, step, from, until) {
  const buckets = new Map();
  for (const s of samples) {
    if (s.t < from || s.t >= until) continue;
    const t = s.t - (s.t % step);
    const b = buckets.get(t) || { t, n: 0, bat: 0, pv: 0, soc: 0 };
    b.n += 1; b.bat += s.bat; b.pv += s.pv; b.soc += s.soc;
    buckets.set(t, b);
  }
  return Array.from(buckets.values()).sort((a, b) => a.t - b.t)
    .map((b) => ({ t: b.t, bat: b.bat / b.n, pv: b.pv / b.n, soc: b.soc / b.n }));
}

// Published prices where there are any; the plan fills in the rest.
function planPrices(published, plan, from, to) {
  const byStart = new Map(plan.map((s) => [s.start, { t: s.start, price: s.price, estimated: !!s.estimated }]));
  for (const p of published) byStart.set(p.start, { t: p.start, price: p.import, rate: p.rate, estimated: false });
  return Array.from(byStart.values()).filter((p) => p.t >= from && p.t < to).sort((a, b) => a.t - b.t);
}

// SVG polylines through `points`, broken where data is missing.
function gappedLines(points, maxGap, x, y, attrs) {
  const runs = [];
  points.forEach((p, i) => {
    if (!i || p.t - points[i - 1].t > maxGap) runs.push([]);
    runs[runs.length - 1].push(x(p.t).toFixed(1) + "," + y(p.v).toFixed(1));
  });
  return runs.map((r) => '<polyline points="' + r.join(" ") + '" fill="none" ' + attrs + "/>").join("");
}

// Vertical "now" line, with the local time.
function planNowMarker(x, from, to, top, bottom, now) {
  if (now < from || now >= to) return "";
  const at = x(now).toFixed(1);
  const d = new Date(now * 1000);
  const time = [d.getHours(), d.getMinutes()].map((v) => String(v).padStart(2, "0")).join(":"); // 24 h, like the axis
  return '<line x1="' + at + '" y1="' + top + '" x2="' + at + '" y2="' + bottom + '" stroke="#ff5c5c" stroke-width="1.5"/>'
    + '<text x="' + (+at + 3) + '" y="' + (top + 22) + '" fill="#ff5c5c" font-size="10">now ' + time + "</text>";
}

// Day separators and time labels; fewer of them the longer the span.
function planTimeAxis(x, from, to, top, bottom) {
  const days = Math.round((to - from) / 86400);
  const labelEvery = days > 10 ? 5 : 1;
  const hours = days <= 2 ? [0, 6, 12, 18] : days <= 4 ? [0, 12] : [0];
  const line = (at, colour) => '<line x1="' + at + '" y1="' + top + '" x2="' + at + '" y2="' + bottom + '" stroke="' + colour + '" stroke-width="1"/>';
  let g = "";
  let day = 0;
  const first = new Date(from * 1000);
  first.setMinutes(0, 0, 0);
  if (first.getTime() / 1000 < from) first.setHours(first.getHours() + 1);
  for (const d = first; d.getTime() / 1000 < to; d.setHours(d.getHours() + 1)) {
    const h = d.getHours();
    if (!hours.includes(h)) continue;
    const at = x(d.getTime() / 1000).toFixed(1);
    g += line(at, h === 0 ? "#ffffff40" : "#ffffff18");
    // The first label starts at the line, clear of the price unit beside it.
    const anchor = +at - x(from) < 15 ? "start" : "middle";
    if (days <= 4) g += '<text x="' + at + '" y="' + (bottom + 16) + '" fill="var(--mut)" font-size="10" text-anchor="' + anchor + '">' + String(h).padStart(2, "0") + ":00</text>";
    if (h === 0 && day++ % labelEvery === 0) {
      const label = days <= 4 ? { weekday: "short", day: "numeric", month: "short" } : { day: "numeric", month: "short" };
      const yAt = days <= 4 ? top + 10 : bottom + 16;
      g += '<text x="' + (+at + 3) + '" y="' + yAt + '" fill="var(--mut)" font-size="9">' + d.toLocaleDateString(undefined, label) + "</text>";
    }
  }
  return g;
}

// What the graph shows. `pan` is how far (s) it is dragged back in time from
// the default window, `selected` the clicked time. Recorded data is loaded for
// a wider range than the window, so a drag has something to uncover.
const PLANHIST = {
  days: 2, pan: 0, selected: null, drag: null, view: null, plan: null,
  loaded: [0, 0], stamp: "", request: 0, published: [], samples: [], error: "",
};
const PLAN_HISTORY_SECS = 31 * 86400; // as far back as the driver serves prices

// Never past the default window's end, nor further back than there is data.
function clampPan(pan, from, to) {
  const most = Math.max(0, from - (to - PLAN_HISTORY_SECS));
  return Math.min(most, Math.max(0, Math.round(pan / 900) * 900));
}

// The time under a horizontal chart position, or null outside the plot.
function timeAtPosition(view, px) {
  const share = (px - view.pad) / (view.width - 2 * view.pad);
  return share < 0 || share >= 1 ? null : view.from + share * (view.to - view.from);
}

async function loadPlanHistory(stamp, from, to) {
  PLANHIST.stamp = stamp;
  PLANHIST.loaded = [from, to];
  const request = ++PLANHIST.request;
  const span = "?from=" + from + "&to=" + to;
  const [prices, history] = await Promise.all([
    call("/api/v1/prices/range" + span),
    call("/api/v1/history/range" + span),
  ]);
  if (PLANHIST.request !== request) return; // another range was asked meanwhile
  PLANHIST.published = (prices.ok && prices.j && prices.j.slots) || [];
  PLANHIST.samples = (history.ok && history.j && history.j.samples) || [];
  const missing = ((prices.j && prices.j.missing) || []).length;
  PLANHIST.error = !prices.ok || !history.ok ? "some recorded data could not be loaded"
    : missing ? "prices for " + missing + " day(s) could not be fetched" : "";
  refreshPlanView();
}

function setPlanDays(days) {
  PLANHIST.days = days;
  PLANHIST.pan = 0;
  PLANHIST.stamp = "";
  document.querySelectorAll("#plan_span button[data-days]").forEach((b) => b.classList.toggle("on", +b.dataset.days === days));
  refreshPlanView();
}

function selectionMarker(x, from, to, top, bottom) {
  const t = PLANHIST.selected;
  if (t === null || t < from || t >= to) return "";
  const at = x(t).toFixed(1);
  const d = new Date(t * 1000);
  const time = [d.getHours(), d.getMinutes()].map((v) => String(v).padStart(2, "0")).join(":");
  return '<line x1="' + at + '" y1="' + top + '" x2="' + at + '" y2="' + bottom + '" stroke="#ffd84d" stroke-width="1.5"/>'
    + '<text x="' + (+at + 3) + '" y="' + (top + 36) + '" fill="#ffd84d" font-size="11" font-weight="700">' + time + "</text>";
}

// The line under the graph: the clicked time and what applies then.
function selectionText(t, data) {
  const when = new Date(t * 1000).toLocaleString(undefined,
    { weekday: "short", day: "numeric", month: "short", hour: "2-digit", minute: "2-digit", hour12: false });
  const covering = (items, key, secs) => items.find((i) => t >= i[key] && t < i[key] + secs);
  const parts = [when];
  const price = covering(data.line, "t", 900);
  if (price) parts.push("buying price " + toShownPrice(price.price, price.rate).toFixed(2) + " " + priceUnit() + "/kWh" + (price.estimated ? " (estimated)" : ""));
  const slot = covering(data.planned, "start", 900);
  const record = slot ? null : covering(data.past, "t", data.step);
  const power = slot ? slot.power_w || 0 : record ? record.bat : null;
  if (power !== null) {
    parts.push((slot ? "planned " : "recorded ")
      + (Math.abs(power) < 1 ? "idle" : (power > 0 ? "charge " : "discharge ") + (Math.abs(power) / PHASE_W_PER_A).toFixed(1) + " A"));
  }
  const level = record ? record.soc : slot ? (data.projected.find((p) => p.t >= t) || {}).v : undefined;
  if (level !== undefined) parts.push("battery " + Math.round(level) + " %");
  return parts.join(" · ");
}

function showSelection(data) {
  const out = $("plan_selected");
  if (!out) return;
  out.textContent = PLANHIST.selected === null ? "Click the graph to read a time; drag it to move along the time line."
    : selectionText(PLANHIST.selected, data);
}

function redrawPlan() {
  if (PLANHIST.plan) renderPlanner(PLANHIST.plan);
}

// Mouse and touch: a press that stays put selects a time, one that moves drags.
function wireBoost() {
  const start = $("boost_start");
  if (!start) return;
  const send = async (minutes) => {
    const r = await call("/api/v1/boost", { minutes });
    if (!r.ok) { msg("boost_msg", "failed: " + ((r.j && r.j.error) || ("HTTP " + r.status)), "warn"); return; }
    msg("boost_msg", minutes ? "started — takes effect within a few seconds" : "stopped — back to normal within a few seconds");
  };
  start.addEventListener("click", () => send(+$("boost_minutes").value));
  $("boost_stop").addEventListener("click", () => send(0));
}

// "Charging until 14:30 (12 min left)", or empty when no charge runs.
function boostText(until, now) {
  if (!until || until <= now) return "";
  const d = new Date(until * 1000);
  const time = [d.getHours(), d.getMinutes()].map((v) => String(v).padStart(2, "0")).join(":");
  const minutes = Math.ceil((until - now) / 60);
  const left = minutes >= 60 ? Math.floor(minutes / 60) + " h " + (minutes % 60) + " min" : minutes + " min";
  return "Emergency charge runs until " + time + " (" + left + " left)";
}

function renderBoost(policy) {
  const out = $("boost_state");
  if (!out) return;
  const text = boostText(policy.boost_until, Date.now() / 1000);
  // The summary says what the charge is doing, including a fuse or level limit.
  out.textContent = text ? text + ". " + localPriceText(policy.summary || "") : "Not running.";
  $("boost_stop").hidden = !text;
}

// ---- car charger over OCPP (driver role) ----
const EV_POLL_MS = 5000;
let evNow = null; // car power, W, for the flow diagram and its detail box
let evReason = "";

/// The car's power in the flow diagram: the arrow runs from the hub to the car.
function renderEvFlow(w) {
  evNow = w;
  setArc("a_ev", flowMoving(w), true);
  const v = $("v_ev");
  if (v) v.textContent = w == null ? "–" : fmtkW(w);
  renderFlowDetail();
}

function renderEv(ev) {
  if (!$("ev_card")) return;
  const car = ev.vehicle || {};
  const point = ev.charge_point || {};
  const status = ev.status || {};
  renderEvFlow(ev.connected && car.power_w != null ? car.power_w : null);
  evReason = status.reason || "";
  $("ev_now").textContent = car.power_w != null && ev.connected ? fmtkW(car.power_w) : "–";
  const name = [point.vendor, point.model].filter(Boolean).join(" ");
  const state = ev.connected
    ? (name || "Charge point") + " · " + (point.charging ? "charging" : "not charging")
      + (point.connector_status ? " · " + point.connector_status : "")
    : "No charger connected. Point its OCPP server at this device, port " + ev.listening_port + ".";
  $("ev_state").textContent = ev.restart_needed ? state + " Restart the driver to use port " + ev.ocpp_port + "." : state;
  $("ev_reason").textContent = status.reason || "";
  const pause = $("ev_pause");
  pause.textContent = ev.paused ? "Resume charging" : "Pause charging";
  pause.dataset.paused = ev.paused ? "1" : "0";
  pause.disabled = !ev.enabled;
  $("ev_enabled").checked = !!ev.enabled;
  const speed = $("ev_speed");
  if (document.activeElement !== speed) speed.value = ev.max_current_a;
  $("ev_speed_out").textContent = ev.max_current_a + " A";
  $("ev_priority").value = ev.priority;
  $("ev_phases").value = String(ev.phases);
  $("ev_from_battery").checked = !!ev.charge_from_battery_discharge;
  $("ev_fuse").textContent = ev.fuse.enabled
    ? "Main fuse watch: the car is limited to the room under " + ev.fuse.limit_a.toFixed(1) + " A per phase."
    : "Main fuse watch is off: the car is not limited by the main fuses.";
  if (document.activeElement !== $("ev_port")) $("ev_port").value = ev.ocpp_port;
  $("ev_pw").placeholder = ev.password_set ? "set (unchanged)" : "not set";
}

async function refreshEv() {
  const r = await call("/api/v1/ev").catch(() => null);
  if (r && r.ok) renderEv(r.j);
}

function wireEv() {
  if (!$("ev_card")) return;
  const change = async (settings) => {
    const r = await call("/api/v1/ev", { settings });
    if (!r.ok) { msg("ev_msg", "failed: " + ((r.j && r.j.error) || ("HTTP " + r.status)), "warn"); refreshEv(); return; }
    msg("ev_msg", "saved");
    renderEv(r.j);
  };
  $("ev_enabled").addEventListener("change", (e) => change({ enabled: e.target.checked }));
  $("ev_speed").addEventListener("input", () => { $("ev_speed_out").textContent = $("ev_speed").value + " A"; });
  $("ev_speed").addEventListener("change", () => change({ max_current_a: +$("ev_speed").value }));
  $("ev_priority").addEventListener("change", () => change({ priority: $("ev_priority").value }));
  $("ev_phases").addEventListener("change", () => change({ phases: +$("ev_phases").value }));
  $("ev_from_battery").addEventListener("change", (e) => change({ charge_from_battery_discharge: e.target.checked }));
  $("ev_pause").addEventListener("click", async () => {
    const action = $("ev_pause").dataset.paused === "1" ? "resume" : "pause";
    const r = await call("/api/v1/ev", { action });
    if (!r.ok) { msg("ev_msg", "failed: " + ((r.j && r.j.error) || ("HTTP " + r.status)), "warn"); return; }
    msg("ev_msg", action === "pause" ? "paused: the car stops within a few seconds" : "resumed");
    renderEv(r.j);
  });
  $("ev_conn_save").addEventListener("click", async () => {
    const settings = { ocpp_port: +$("ev_port").value };
    if ($("ev_pw_clear").checked) settings.ocpp_password = "";
    else if ($("ev_pw").value !== "") settings.ocpp_password = $("ev_pw").value;
    const r = await call("/api/v1/ev", { settings });
    msg("ev_conn_msg", r.ok ? "saved" : "failed: " + ((r.j && r.j.error) || ("HTTP " + r.status)), r.ok ? undefined : "warn");
    if (r.ok) { $("ev_pw").value = ""; $("ev_pw_clear").checked = false; renderEv(r.j); }
  });
  refreshEv();
  setInterval(() => { if (!document.hidden && !$("overview").hidden) refreshEv(); }, EV_POLL_MS);
}

function wirePlanChart() {
  const svg = $("planner");
  if (!svg) return;
  const CLICK_SLACK_PX = 5;
  const chartX = (e) => {
    const box = svg.getBoundingClientRect();
    return (e.clientX - box.left) * (PLANHIST.view.width / box.width);
  };
  svg.addEventListener("pointerdown", (e) => {
    if (!PLANHIST.view || e.button !== 0) return;
    PLANHIST.drag = { x: chartX(e), pan: PLANHIST.pan, moved: false };
    svg.setPointerCapture(e.pointerId);
  });
  svg.addEventListener("pointermove", (e) => {
    const drag = PLANHIST.drag;
    if (!drag) return;
    const dx = chartX(e) - drag.x;
    if (!drag.moved && Math.abs(dx) < CLICK_SLACK_PX) return;
    drag.moved = true;
    const v = PLANHIST.view;
    // Pulling to the right uncovers earlier times.
    PLANHIST.pan = drag.pan + (dx / (v.width - 2 * v.pad)) * (v.to - v.from);
    redrawPlan();
  });
  svg.addEventListener("pointerup", (e) => {
    const drag = PLANHIST.drag;
    if (!drag) return;
    PLANHIST.drag = null;
    if (!drag.moved) {
      const t = timeAtPosition(PLANHIST.view, chartX(e));
      const slot = t === null ? null : Math.floor(t / 900) * 900;
      PLANHIST.selected = slot === PLANHIST.selected ? null : slot; // again = clear
    }
    redrawPlan();
  });
  svg.addEventListener("pointercancel", () => { PLANHIST.drag = null; redrawPlan(); });
  const back = $("plan_now");
  if (back) back.addEventListener("click", () => {
    PLANHIST.pan = 0;
    PLANHIST.selected = null;
    redrawPlan();
  });
}

function renderPlanner(st) {
  const svg = document.getElementById("planner");
  if (!svg) return;
  const note = document.getElementById("planner_note");
  const plan = (st.policy && st.policy.plan && st.policy.plan.slots) || [];
  if (!plan.length) { svg.innerHTML = ""; if (note) note.textContent = "No plan yet — the Cost Optimizer builds one when prices and PV forecast are available (set the mode to “Cost Optimizer”)."; return; }
  const lst = window.LASTSTATE;
  const now = Date.now() / 1000;
  const prices = lst && lst.prices;
  const days = PLANHIST.days;
  PLANHIST.plan = st;
  const [start, end] = planWindow(days, now, hasTomorrowPrices(prices, now));
  PLANHIST.pan = clampPan(PLANHIST.pan, start, end);
  const from = start - PLANHIST.pan, to = end - PLANHIST.pan;
  // New samples every quarter-hour; no requests while the mouse is dragging.
  const stamp = [end, Math.floor(now / 900), FX.currency].join(":");
  const [loadedFrom, loadedTo] = PLANHIST.loaded;
  if (!PLANHIST.drag && (PLANHIST.stamp !== stamp || from < loadedFrom || to > loadedTo)) {
    const margin = to - from;
    loadPlanHistory(stamp, Math.max(end - PLAN_HISTORY_SECS, from - margin), Math.min(end, to + margin));
  }
  const back = $("plan_now");
  if (back) back.hidden = !PLANHIST.pan && PLANHIST.selected === null;

  const step = days > 4 ? 3600 : 900;
  const planned = plan.filter((s) => s.start + 900 > Math.max(now, from) && s.start < to);
  const planStart = planned.length ? planned[0].start : now;
  const past = bucketSamples(PLANHIST.samples, step, from, Math.min(planStart, to));
  const line = planPrices(PLANHIST.published, plan, from, to);

  const H = chartHeight(svg, 220), padL = 34, padB = 22, padT = 12;
  const W = chartWidth(svg, 720);
  setViewBox(svg, W, H);
  const bottom = H - padB, height = bottom - padT;
  const x = (t) => padL + ((t - from) / (to - from)) * (W - 2 * padL);
  const width = (secs) => Math.max(1, x(from + secs) - x(from));

  const shown = line.map((p) => toShownPrice(p.price, p.rate));
  let pmin = shown.length ? Math.min(...shown) : 0, pmax = shown.length ? Math.max(...shown) : 1;
  if (pmax === pmin) pmax = pmin + 0.01;
  const pvmax = Math.max(1, ...past.map((b) => b.pv), ...planned.map((s) => s.pv_w || 0));
  const powmax = Math.max(1, ...past.map((b) => Math.abs(b.bat)), ...planned.map((s) => Math.abs(s.power_w || 0)));
  const yP = (v) => padT + (1 - (v - pmin) / (pmax - pmin)) * height;
  const yPv = (v) => bottom - (v / pvmax) * height * 0.55;
  const yS = (v) => padT + (1 - v / 100) * height;

  let g = "";
  // Sleep slots: band over the full height (inverters off, nothing flows).
  planned.forEach((s, i) => {
    if (s.intent !== "sleep") return;
    g += '<rect x="' + x(s.start).toFixed(1) + '" y="' + padT + '" width="' + width(900).toFixed(1) + '" height="' + height + '" fill="#5a6acf" opacity="0.28"/>';
    if (i === 0 || planned[i - 1].intent !== "sleep") {
      g += '<text x="' + (x(s.start) + 2).toFixed(1) + '" y="' + (padT + 10) + '" fill="#aab4ff" font-size="9">sleep</text>';
    }
  });

  const pv = past.map((b) => ({ t: b.t, w: b.pv })).concat(planned.map((s) => ({ t: s.start, w: s.pv_w || 0 })));
  if (pv.length) {
    g += '<polygon points="' + x(pv[0].t).toFixed(1) + "," + bottom + " "
      + pv.map((p) => x(p.t).toFixed(1) + "," + yPv(p.w).toFixed(1)).join(" ")
      + " " + x(pv[pv.length - 1].t).toFixed(1) + "," + bottom + '" fill="var(--solar)" opacity="0.28"/>';
  }

  // Battery power: recorded (faded) before now, planned after.
  const half = height * 0.22;
  const bar = (t, secs, w, opacity) => {
    if (Math.abs(w) < 1) return "";
    const h = Math.min(half, (Math.abs(w) / powmax) * half);
    const charge = w > 0;
    return '<rect x="' + x(t).toFixed(1) + '" y="' + (charge ? bottom - h : bottom).toFixed(1) + '" width="' + Math.max(1, width(secs) * 0.8).toFixed(1)
      + '" height="' + h.toFixed(1) + '" fill="var(--' + (charge ? "battery" : "load") + ')" opacity="' + opacity + '"/>';
  };
  past.forEach((b) => { g += bar(b.t, Math.min(step, planStart - b.t), b.bat, 0.45); });
  planned.forEach((s) => { g += bar(s.start, 900, s.power_w || 0, 0.85); });

  // Estimated prices (not yet published) are dotted.
  const asPoint = (p) => ({ t: p.t, v: toShownPrice(p.price, p.rate) });
  const priceStyle = 'stroke="var(--grid)" stroke-width="2" opacity="0.9"';
  g += gappedLines(line.filter((p) => !p.estimated).map(asPoint), 1800, x, yP, priceStyle);
  g += gappedLines(line.filter((p) => p.estimated).map(asPoint), 1800, x, yP, priceStyle + ' stroke-linecap="round" stroke-dasharray="0.1 5"');

  g += planTimeAxis(x, from, to, padT, bottom);
  const axis = (v) => '<text x="4" y="' + (yP(v) + 3).toFixed(1) + '" fill="var(--grid)" font-size="9">' + v.toFixed(2) + "</text>";
  g += axis(pmax) + axis((pmin + pmax) / 2) + axis(pmin);
  g += '<text x="4" y="' + (H - 2) + '" fill="var(--mut)" font-size="8">' + esc(priceUnit()) + "/kWh</text>";
  if (pvmax >= 100) g += '<text x="' + (W - 4) + '" y="' + (yPv(pvmax) + 9).toFixed(1) + '" fill="var(--solar)" font-size="9" text-anchor="end">PV ' + (pvmax / PHASE_W_PER_A).toFixed(1) + " A</text>";

  // Battery level: recorded (solid) and projected from the current level
  // through the plan's slot powers (dashed).
  const socStyle = 'stroke="#eaf6f1" stroke-width="1.6" opacity="0.85"';
  g += gappedLines(past.map((b) => ({ t: b.t, v: b.soc })), step * 2, x, yS, socStyle);
  let projected = [];
  if (to > now && lst && lst.battery && lst.battery.capacity_wh > 0) {
    const cap = lst.battery.capacity_wh;
    let wh = cap * (lst.battery.soc_percent || 0) / 100;
    projected = [{ t: Math.max(from, now), v: lst.battery.soc_percent || 0 }];
    planned.forEach((s) => {
      const hours = (s.start + 900 - Math.max(s.start, now)) / 3600;
      wh = Math.max(0, Math.min(cap, wh + (s.power_w || 0) * hours));
      projected.push({ t: s.start + 900, v: wh * 100 / cap });
    });
    g += gappedLines(projected, 1800, x, yS, socStyle + ' stroke-dasharray="5 4"');
    [0, 50, 100].forEach((v) => {
      g += '<text x="' + (W - 4) + '" y="' + (yS(v) + 3).toFixed(1) + '" fill="#eaf6f1" font-size="8" text-anchor="end" opacity="0.6">' + v + "%</text>";
    });
  }
  PLANHIST.view = { from, to, width: W, pad: padL };
  g += selectionMarker(x, from, to, padT, bottom);
  showSelection({ now, step, line, past, planned, projected });
  // Last, so it stays on top. Redrawn with the chart on every status update.
  g += planNowMarker(x, from, to, padT, bottom, now);
  svg.innerHTML = g;
  if (note) {
    note.textContent = "Buying price " + pmin.toFixed(2) + "–" + pmax.toFixed(2) + " " + priceUnit() + "/kWh · " + exchangeNote()
      + " · left of “now” is recorded, right is planned · battery %: solid recorded, dashed projected"
      + (line.some((p) => p.estimated) ? " · dotted prices are ESTIMATED" : "")
      + (PLANHIST.error ? " · " + PLANHIST.error : "");
  }
}

// ---------------------------------------------------------------- history
//
// The 48-hour view is the samples the page already holds (last 48 h is a
// subset of the raw window the server sends once). Older data is fetched only
// when the user asks for it (`/api/v1/history/range`), cached for this tab, and
// invalidated by a reload. The chart is drawn in pixels — the browser scales it
// instead, so text is not stretched — with axes and a drag-to-zoom selection.

function histState() {
  if (!HIST2) {
    // Cached for the lifetime of the document; a reload starts clean.
    HIST2 = { raw: [], rollups: [], inited: false, range: "48h", from: null, to: null, view: null, dragTo: null };
  }
  return HIST2;
}

/// Merge samples/roll-ups into the tab cache (dedup by time).
function histAdd(kind, arr) {
  const h = histState();
  const seen = new Map(h[kind].map((x) => [x.t, x]));
  for (const x of arr || []) seen.set(x.t, x);
  h[kind] = Array.from(seen.values()).sort((a, b) => a.t - b.t);
}

async function loadHistory() {
  const r = await call("/api/v1/history");
  if (!r.ok || !r.j) return;
  const smp = r.j.samples || r.j || [];
  const h = histState();
  h.raw = [];
  histAdd("raw", smp);
  h.inited = true;
  HIST = h.raw;
  renderHistory();
}

/// Load the daily roll-ups the first time older data is asked for; they are
/// cheap (one line per finished day) and let a long range be shown when no raw
/// samples exist for it any more.
async function ensureRollups() {
  const h = histState();
  if (h.rollupsLoaded) return;
  h.rollupsLoaded = true;
  const r = await call("/api/v1/history/rollups");
  if (r.ok && r.j) histAdd("rollups", r.j.rollups);
}

async function loadHistRange(fromStr, toStr) {
  const msgEl = $("hist-range-msg");
  // Dates are calendar days in the user's local timezone; an empty side means
  // "all the way to the edge of what is stored".
  const dayStart = (d) => new Date(d + "T00:00:00").getTime();
  const dayEnd = (d) => new Date(d + "T00:00:00").getTime() + 86400000 - 1000;
  const from = fromStr ? Math.floor(dayStart(fromStr) / 1000) : 0;
  const to = toStr ? Math.floor(dayEnd(toStr) / 1000) : Math.floor(Date.now() / 1000);
  if (!(from < to)) { msg("hist-range-msg", "pick a 'from' before 'to'", "warn"); return; }
  if (msgEl) msgEl.textContent = "loading…";
  await ensureRollups();
  const r = await call("/api/v1/history/range?from=" + from + "&to=" + to);
  const h = histState();
  if (!r.ok) { msg("hist-range-msg", (r.j && r.j.error) || ("HTTP " + r.status), "warn"); return; }
  histAdd("raw", r.j.samples);
  histAdd("rollups", r.j.rollups);
  h.range = "custom";
  h.from = from;
  h.to = to;
  h.view = null;
  const n = (r.j.samples || []).length;
  if (msgEl) msgEl.textContent = n ? n + " samples in range" : "no 5-minute samples that old (raw window is limited) — showing the daily roll-up instead";
  markHistButtons();
  renderHistory();
}

function backTo48h() {
  const h = histState();
  h.range = "48h";
  h.from = null;
  h.to = null;
  h.view = null;
  if ($("hist-from")) $("hist-from").value = "";
  if ($("hist-to")) $("hist-to").value = "";
  if ($("hist-range-msg")) $("hist-range-msg").textContent = "";
  markHistButtons();
  renderHistory();
}

function markHistButtons() {
  const h = histState();
  if ($("hist-48h")) $("hist-48h").classList.toggle("on", h.range === "48h");
  if ($("hist-load")) $("hist-load").classList.toggle("on", h.range === "custom");
  const z = $("hist-zoomout");
  if (z) z.hidden = !h.view;
  const sel = $("hist-sel");
  if (sel) {
    if (h.view) {
      sel.hidden = false;
      sel.textContent = fmtTime(h.view[0]) + " – " + fmtTime(h.view[1]);
    } else sel.hidden = true;
  }
}

function fmtTime(t) {
  const d = new Date(t * 1000);
  return d.toLocaleDateString(undefined, { month: "short", day: "numeric" }) + " " +
    d.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
}

/// What the chart shows: raw samples inside the selected range, or the daily
/// roll-up when the range predates the raw window.
function histSeries() {
  const h = histState();
  let from, to;
  if (h.range === "48h" || !h.from) {
    const raw = h.raw;
    const last = raw.length ? raw[raw.length - 1].t : Date.now() / 1000;
    from = last - 48 * 3600;
    to = last;
  } else {
    from = h.from;
    to = h.to;
  }
  if (h.view) { from = h.view[0]; to = h.view[1]; }
  const raw = h.raw.filter((s) => s.t >= from && s.t <= to);
  const daily = h.rollups.filter((r) => r.t + 86400 >= from && r.t <= to);
  return { from, to, raw, daily };
}

function renderHistory() {
  const svg = document.getElementById("histchart");
  if (!svg) return;
  const note = document.getElementById("hist_note");
  const h = histState();
  if (!h.inited) return;
  const { from, to, raw, daily } = histSeries();
  if (!raw.length && !daily.length) {
    svg.innerHTML = "";
    if (note) note.textContent = "No samples in this range.";
    markHistButtons();
    return;
  }
  const H = chartHeight(svg, 200), W = chartWidth(svg, 720);
  const padL = 40, padR = 44, padB = 26, padT = 12;
  setViewBox(svg, W, H);
  const x0 = padL, x1 = W - padR, y0 = padT, y1 = H - padB;
  const x = (t) => x0 + ((t - from) / Math.max(1, to - from)) * (x1 - x0);
  const ySoc = (v) => y0 + (1 - Math.min(100, Math.max(0, v)) / 100) * (y1 - y0);
  let pmax = 1000;
  raw.forEach((s) => { pmax = Math.max(pmax, Math.abs(s.grid || 0), Math.abs(s.pv || 0), Math.abs(s.load || 0), Math.abs(s.bat || 0)); });
  daily.forEach((r) => { pmax = Math.max(pmax, Math.abs(r.pv_kwh * 1000 / 24), Math.abs(r.bat_in_kwh * 1000 / 24)); });
  // Power axis shares the plot's right-hand 40 % below the SOC band.
  const yPow = (v) => y1 - (Math.max(0, v) / pmax) * (y1 - y0) * 0.4;
  const line = (key) => raw.map((s) => x(s.t).toFixed(1) + "," + yPow(s[key] || 0).toFixed(1)).join(" ");
  let g = "";
  // Grid lines + axis labels: SOC on the left, time on the bottom.
  [0, 25, 50, 75, 100].forEach((v) => {
    const y = ySoc(v).toFixed(1);
    g += '<line x1="' + x0 + '" y1="' + y + '" x2="' + x1 + '" y2="' + y + '" stroke="var(--line,#333)" stroke-width="0.5" opacity=".45"/>';
    g += '<text x="' + (x0 - 4) + '" y="' + (Number(y) + 3) + '" fill="var(--battery)" font-size="9" text-anchor="end">' + v + "%</text>";
  });
  [0.5, 1].forEach((f) => {
    const y = yPow(pmax * f).toFixed(1);
    g += '<text x="' + (x1 + 4) + '" y="' + (Number(y) + 3) + '" fill="var(--mut,#888)" font-size="9" text-anchor="start">' + (pmax * f / PHASE_W_PER_A).toFixed(1) + " A</text>";
  });
  // One tick type per zoom level, on round boundaries: at most ~13 labels
  // (about 8 px wide each), so the axis never turns into a wall of text and
  // hours and dates are never mixed.
  (function timeAxis() {
    const plotPx = x1 - x0;
    const spanS = to - from;
    const maxTicks = Math.max(2, Math.floor(plotPx / 72));
    const fmtD = (d) => d.toLocaleDateString(undefined, { month: "short", day: "numeric" });
    const fmtH = (d) => d.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
    // Use the whole width: one label per ~72 px is still comfortable, and a
    // 7-day range then gets one label per day, not one every four weeks.
    const want = Math.max(2, maxTicks);
    // stepFor works in "units" (1 = one hour / day / month); `spanU` is the
    // span measured in those units.
    const stepFor = (steps, spanU) => steps.find((st) => Math.floor(spanU / st) <= want) || steps[steps.length - 1];
    const put = (t, label, anchor) => {
      const xx = x(t).toFixed(1);
      g += '<line x1="' + xx + '" y1="' + y0 + '" x2="' + xx + '" y2="' + y1 + '" stroke="var(--line,#333)" stroke-width="0.5" opacity=".25"/>';
      g += '<text x="' + xx + '" y="' + (H - 6) + '" fill="var(--mut,#888)" font-size="9" text-anchor="' + (anchor || "middle") + '">' + esc(label) + "</text>";
    };
    if (spanS < 2 * 86400 - 3600) {
      // Hours (with minutes only when called for), snapped to the clock.
      const hours = spanS / 3600;
      const stH = stepFor([0.5, 1, 2, 3, 6, 9, 12, 18], hours) * 3600;
      const st = Math.max(60, stH);
      const first = Math.ceil(from / st) * st;
      for (let t = first; t <= to; t += st) {
        const d = new Date(t * 1000);
        const label = st >= 3600 && d.getMinutes() === 0 ? fmtH(d) : st >= 3600 ? String(d.getHours()).padStart(2, "0") + ":00" : fmtH(d);
        put(t, label);
      }
    } else if (spanS <= 60 * 86400) {
      // Days, at local midnight; a leading/trailing day label is clamped so it
      // stays inside the plot.
      const dayMs = 86400000;
      const st = Math.max(1, stepFor([1, 2, 3, 7, 14, 28], spanS / 86400));
      // First local midnight at/after `from`, then every `st` days (stepping
      // with the calendar avoids DST drift).
      let d = new Date(from * 1000);
      d = new Date(d.getFullYear(), d.getMonth(), d.getDate());
      if (d.getTime() / 1000 < from) d = new Date(d.getFullYear(), d.getMonth(), d.getDate() + 1);
      while (d.getTime() / 1000 <= to) {
        const t = d.getTime() / 1000;
        const near = x(t) < x0 + 24 ? "start" : x(t) > x1 - 24 ? "end" : "middle";
        put(t, fmtD(d), near);
        d = new Date(d.getFullYear(), d.getMonth(), d.getDate() + st);
      }
      void dayMs;
    } else {
      // Months.
      let d = new Date(from * 1000);
      d = new Date(d.getFullYear(), d.getMonth() + 1, 1);
      const st = Math.max(1, stepFor([1, 2, 3, 6, 12], spanS / (30.4 * 86400)));
      while (d.getTime() / 1000 <= to) {
        const near = x(d.getTime() / 1000) < x0 + 40 ? "start" : x(d.getTime() / 1000) > x1 - 40 ? "end" : "middle";
        put(d.getTime() / 1000, d.toLocaleDateString(undefined, { month: "short", year: "2-digit" }), near);
        d = new Date(d.getFullYear(), d.getMonth() + st, 1);
      }
    }
  })();
  if (raw.length) {
    g += '<polyline points="' + line("pv") + '" fill="none" stroke="var(--solar)" stroke-width="1.6"/>';
    g += '<polyline points="' + line("grid") + '" fill="none" stroke="var(--grid)" stroke-width="1.4"/>';
    g += '<polyline points="' + line("load") + '" fill="none" stroke="var(--load)" stroke-width="1.2" opacity=".8"/>';
    g += '<polyline points="' + raw.map((s) => x(s.t).toFixed(1) + "," + ySoc(s.soc || 0).toFixed(1)).join(" ") + '" fill="none" stroke="var(--battery)" stroke-width="2"/>';
  } else if (daily.length) {
    // Day resolution: a point per day (mid-day), labelled as an average.
    const mid = (r) => r.t + 43200;
    const socPts = daily.map((r) => x(mid(r)).toFixed(1) + "," + ySoc(r.soc_mean).toFixed(1)).join(" ");
    const pvPts = daily.map((r) => x(mid(r)).toFixed(1) + "," + yPow(r.pv_kwh * 1000 / 24).toFixed(1)).join(" ");
    const batPts = daily.map((r) => x(mid(r)).toFixed(1) + "," + yPow((r.bat_in_kwh - r.bat_out_kwh) * 1000 / 24).toFixed(1)).join(" ");
    g += '<polyline points="' + pvPts + '" fill="none" stroke="var(--solar)" stroke-width="1.6"/>';
    g += '<polyline points="' + batPts + '" fill="none" stroke="var(--grid)" stroke-width="1.4"/>';
    g += '<polyline points="' + socPts + '" fill="none" stroke="var(--battery)" stroke-width="2"/>';
    daily.forEach((r) => {
      if ((to - from) / daily.length > 86400 * 0.6) {
        g += '<text x="' + x(mid(r)).toFixed(1) + '" y="' + (ySoc(r.soc_max) - 4).toFixed(1) + '" fill="var(--battery)" font-size="8" text-anchor="middle">' + r.soc_mean.toFixed(0) + "%</text>";
      }
    });
  }
  if (h.dragTo) {
    const a = x(Math.min(from, to)), b = x(h.dragTo);
    const xa = Math.min(x(from), b);
    g += '<rect x="' + xa.toFixed(1) + '" y="' + y0 + '" width="' + Math.abs(b - xa).toFixed(1) + '" height="' + (y1 - y0) + '" fill="var(--battery)" opacity=".12"/>';
    void a;
  }
  svg.innerHTML = g;
  if (note) {
    const last = raw.length ? raw[raw.length - 1] : null;
    note.textContent = (raw.length ? "" : "Daily averages (roll-up, 5-minute samples no longer stored for this range) · ")
      + (last ? "SOC " + (last.soc || 0).toFixed(0) + "% · grid " + fmtkW(last.grid) + ", PV " + fmtkW(last.pv) + ", load " + fmtkW(last.load) : daily.length + " days");
  }
  markHistButtons();
}

/// Drag on the chart selects a period (zoom in); a click without drag or a
/// double-click returns to the full range.
function histTimeAt(evt, svg) {
  const r = svg.getBoundingClientRect();
  const vb = svg.viewBox.baseVal;
  const padL = 40, padR = 44;
  const xView = ((evt.clientX - r.left) / r.width) * vb.width;
  const x0 = padL, x1 = vb.width - padR;
  const f = Math.min(1, Math.max(0, (xView - x0) / Math.max(1, x1 - x0)));
  const { from, to } = histSeries();
  return Math.round(from + f * (to - from));
}

/// The chart is in its default view: clear From/To (and any range selection).
/// An empty side means "the beginning" / "now", so an empty pair is not a
/// selection — pre-filling both with today looked like a one-day range while
/// the chart showed two.
function clearHistRange() {
  resetHistDates();
}

/// When the user starts typing a range, offer the other side: an empty To on
/// a filled From means "now", which is shown explicitly; an empty From gets
/// today as a starting point. Only ever runs on an input event.
function hintHistRange(side) {
  const fromEl = $("hist-from"), toEl = $("hist-to");
  if (!fromEl || !toEl) return;
  if (side === "from" && fromEl.value && !toEl.value) toEl.value = isoDate(new Date());
  if (side === "to" && toEl.value && !fromEl.value) fromEl.value = isoDate(new Date());
}

/// Empty the date fields and the range message — the History page starts
/// clean on every page load and after signing out.
function resetHistDates() {
  const h = histState();
  h.range = "48h";
  h.from = null;
  h.to = null;
  h.view = null;
  for (const id of ["hist-from", "hist-to"]) if ($(id)) $(id).value = "";
  if ($("hist-range-msg")) $("hist-range-msg").textContent = "";
  if ($("hist-sel")) $("hist-sel").hidden = true;
}

function wireHistoryChart() {
  const svg = document.getElementById("histchart");
  if (!svg || svg.dataset.wired) return;
  svg.dataset.wired = "1";
  let downX = null;
  const startX = (e) => { downX = e.clientX; };
  svg.addEventListener("pointerdown", (e) => {
    startX(e);
    histState().dragTo = null;
    svg.setPointerCapture(e.pointerId);
  });
  svg.addEventListener("pointermove", (e) => {
    if (downX === null) return;
    if (Math.abs(e.clientX - downX) > 6) {
      histState().dragTo = histTimeAt(e, svg);
      renderHistory();
    }
  });
  svg.addEventListener("pointerup", (e) => {
    const h = histState();
    if (downX !== null && h.dragTo) {
      const a = histTimeAt({ clientX: downX }, svg);
      const b = h.dragTo;
      h.dragTo = null;
      if (Math.abs(b - a) > 300) {
        h.view = [Math.min(a, b), Math.max(a, b)];
      }
    }
    downX = null;
    renderHistory();
  });
  svg.addEventListener("dblclick", () => {
    const h = histState();
    h.view = null;
    renderHistory();
  });

  if ($("hist-48h")) $("hist-48h").addEventListener("click", backTo48h);
  if ($("hist-zoomout")) $("hist-zoomout").addEventListener("click", () => { histState().view = null; renderHistory(); });
  clearHistRange();
  if ($("hist-from")) $("hist-from").addEventListener("change", () => hintHistRange("from"));
  if ($("hist-to")) $("hist-to").addEventListener("change", () => hintHistRange("to"));
  if ($("hist-load")) $("hist-load").addEventListener("click", () => {
    const f = $("hist-from").value, t = $("hist-to").value;
    if (!f && !t) { msg("hist-range-msg", "pick a date", "warn"); return; }
    loadHistRange(f, t);
  });
}

function isoDate(d) {
  const p = (n) => String(n).padStart(2, "0");
  return d.getFullYear() + "-" + p(d.getMonth() + 1) + "-" + p(d.getDate());
}

// ---------------------------------------------------------------- scheduler / settings (bridge)

const ACTIONS = ["none", "idle", "charge-low", "charge-high", "charge-100", "discharge-low", "discharge-high"];
const ACTION_LABEL = {
  "none": "no override",
  "idle": "idle (0 A)",
  "charge-low": "charge to low %",
  "charge-high": "charge to high %",
  "charge-100": "charge to 100 %",
  "discharge-low": "discharge to low %",
  "discharge-high": "discharge to high %",
};
function slotSelects() { return Array.from($("slots").querySelectorAll("select")); }

function hhmm(slotIdx) {
  const i = slotIdx % 96;
  return String(Math.floor(i / 4)).padStart(2, "0") + ":" + String((i % 4) * 15).padStart(2, "0");
}

async function loadSchedule() {
  const r = await call("/api/v1/schedule");
  const j = r.j || {};
  if (!r.ok) { msg("sched-msg", j.error || ("HTTP " + r.status), "warn"); return; }
  $("ov-high").value = j.high;
  $("ov-low").value = j.low;
  $("ov-enable").checked = !!j.enable;
  const rep = $("ov-repeat");
  if (rep) {
    rep.checked = !!j.repeat;
    // The bridge writes the module's own table, which always repeats.
    rep.disabled = !!j.repeat_fixed;
  }
  const slots = j.slots && j.slots.length ? j.slots : new Array(96).fill(0x80);
  const twoDays = slots.length > 96;
  const today = new Date();
  const tomorrow = new Date(today.getTime() + 86400000);
  const dstr = (d) => d.toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long" });
  const days = $("sched-days");
  if (days) {
    if (twoDays) {
      days.textContent = `Day 1 = ${dstr(today)}, day 2 = ${dstr(tomorrow)}.`;
    } else if (j.repeat) {
      days.textContent = `This schedule repeats every day. Today is ${dstr(today)}.`;
    } else if (j.enable && j.until) {
      days.textContent = `One-shot: each slot runs once; the table clears itself ${new Date(j.until * 1000).toLocaleString()}.`;
    } else {
      days.textContent = `One-shot (default): the table is valid for 24 h after saving, then clears itself. Tick "Repeat daily" to keep it.`;
    }
  }
  const wrap = $("slots");
  wrap.innerHTML = "";
  slots.forEach((code, i) => {
    const cell = document.createElement("div");
    const lab = document.createElement("div");
    lab.className = "slot-time";
    lab.textContent = hhmm(i) + "–" + hhmm(i + 1);
    const sel = document.createElement("select");
    ACTIONS.forEach((a) => { const o = document.createElement("option"); o.value = a; o.textContent = ACTION_LABEL[a] || a; sel.appendChild(o); });
    sel.value = (j.labels || [])[i] || "none";
    sel.title = `slot ${i} (${hhmm(i)}–${hhmm(i + 1)}) code 0x${code.toString(16)}`;
    cell.appendChild(lab);
    cell.appendChild(sel);
    wrap.appendChild(cell);
  });
  msg("sched-msg", `${slots.length} slots · source ${j.source || "bridge"}${twoDays ? " (2 days)" : ""}`);
  lockForViewer();
}

async function saveSchedule() {
  const slots = slotSelects().map((s) => s.value);
  if (!slots.length) { msg("sched-msg", "no slots loaded", "warn"); return; }
  msg("sched-msg", "writing…");
  const r = await call("/api/v1/schedule", { high: +$("ov-high").value, low: +$("ov-low").value, enable: $("ov-enable").checked ? 1 : 0, repeat: $("ov-repeat") && $("ov-repeat").checked ? 1 : 0, slots });
  const j = r.j || {};
  msg("sched-msg", r.ok && j.ok ? `written (${j.result.slots} slots)` : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  if (r.ok && j.ok) loadSchedule();
}

function fillSettingsForm(tele) {
  const st = (tele && tele.settings && tele.settings.value) || {};
  const rc = st.reserve_config || {};
  if (rc.reserve_mode !== undefined) $("rs-mode").value = String(rc.reserve_mode);
  if (rc.smart_pct !== undefined) $("rs-smart").value = rc.smart_pct;
  if (rc.emergency_pct !== undefined) $("rs-emergency").value = rc.emergency_pct;
  const sp = st.selling_protection || {};
  $("sp-on").checked = !!sp.on;
  if (sp.threshold_kwh !== undefined) $("sp-kwh").value = sp.threshold_kwh;
  lockForViewer();
}

async function loadSchema() {
  const r = await call("/api/v1/schema");
  const j = r.j || {};
  if (!j.read_only) return;
  $("readonly").innerHTML = j.read_only.map((x) => `<li><b>${esc(x.name)}</b> (${esc(x.key)}) — ${esc(x.reason)}</li>`).join("");
}

async function postSetting(path, body, id, okText) {
  msg(id, "writing…");
  const r = await call(path, body);
  const j = r.j || {};
  msg(id, r.ok && j.ok !== false ? (okText || "written") : "failed: " + (j.error || r.status), r.ok && j.ok !== false ? "" : "warn");
}

function wireBridgeSettings() {
  $("save-reserve").addEventListener("click", () => postSetting("/api/v1/settings/reserve",
    { mode: +$("rs-mode").value, smart: +$("rs-smart").value, emergency: +$("rs-emergency").value, sync: $("rs-sync").checked ? 1 : 0, enable: 0 }, "rs-msg"));
  $("save-sp").addEventListener("click", () => postSetting("/api/v1/settings/selling_protection",
    { on: $("sp-on").checked ? 1 : 0, threshold_kwh: +$("sp-kwh").value }, "sp-msg"));
  $("save-ms").addEventListener("click", () => postSetting("/api/v1/settings/manual_selling",
    { on: $("ms-on").checked ? 1 : 0, target_kwh: +$("ms-kwh").value }, "ms-msg"));
  $("save-ec").addEventListener("click", () => {
    const s = $("ec-start").value ? Math.floor(new Date($("ec-start").value).getTime() / 1000) : 0;
    const e = $("ec-end").value ? Math.floor(new Date($("ec-end").value).getTime() / 1000) : 0;
    postSetting("/api/v1/settings/emergency_charge", { on: $("ec-on").checked ? 1 : 0, start: s, end: e }, "ec-msg");
  });
  $("save-schedule").addEventListener("click", saveSchedule);
  $("reload-schedule").addEventListener("click", loadSchedule);
  $("apply-bulk").addEventListener("click", () => { const a = $("bulk").value; if (a) slotSelects().forEach((s) => { s.value = a; }); });
  $("bulk").innerHTML = '<option value="">choose action…</option>' + ACTIONS.map((a) => `<option value="${a}">${ACTION_LABEL[a] || a}</option>`).join("");
  $("refresh").addEventListener("click", async () => {
    msg("refresh-msg", "reading…");
    const r = await call("/api/v1/refresh", { what: "all" });
    const j = r.j || {};
    msg("refresh-msg", r.ok && j.ok ? "read " + new Date().toLocaleTimeString() : (j.error || "failed"), r.ok && j.ok ? "" : "warn");
    loadStatus();
  });
  $("go-local").addEventListener("click", async () => {
    msg("sys-msg", "switching…");
    const r = await call("/api/v1/mode", { mode: "local" });
    const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "local mode active" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem(); loadStatus();
  });
  $("go-vendor").addEventListener("click", async () => {
    if (!confirm("Switch to vendor mode? The bridge's cloud leg will pass traffic through and the vendor app restarts against its original cloud path.")) return;
    msg("sys-msg", "switching…");
    const r = await call("/api/v1/mode", { mode: "vendor" });
    const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "vendor mode active" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem(); loadStatus();
  });
  $("lte-off").addEventListener("click", async () => {
    if (!confirm("Close the LTE path? The modem is unbound from USB and pppd stops; the vendor app cannot dial out until it is restored.")) return;
    msg("lte-msg", "closing…");
    const r = await call("/api/v1/lte", { on: false }); const j = r.j || {};
    msg("lte-msg", r.ok && j.ok ? "LTE path closed" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("lte-on").addEventListener("click", async () => {
    msg("lte-msg", "restoring…");
    const r = await call("/api/v1/lte", { on: true }); const j = r.j || {};
    msg("lte-msg", r.ok && j.ok ? "modem bound: the app will redial" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("restart-app").addEventListener("click", async () => {
    if (!confirm("Restart the vendor app (not the SoC)?")) return;
    const r = await call("/api/v1/restart", { target: "app" }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "app restarted" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  });
  $("mk-backup").addEventListener("click", async () => {
    const r = await call("/api/v1/backups", { action: "create" }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "backup " + j.result.file : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("backups").addEventListener("click", async (e) => {
    const n = e.target && e.target.dataset && e.target.dataset.restore;
    if (!n) return;
    if (!confirm("Restore " + n + "? The vendor app restarts and its current state is moved aside.")) return;
    const r = await call("/api/v1/backups", { action: "restore", name: n }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "restored " + n : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
}

async function loadSystem() {
  const r = await call("/api/v1/mode");
  const m = r.j || {};
  $("mode-state").textContent = JSON.stringify(m, null, 1);
  const l = m.lte || {};
  $("lte-state").textContent = "modem " + (l.modem || "-") + ": " + (l.modem_bound ? "bound" : "unbound") +
    " · pppd " + (l.pppd ? "running" : "stopped") +
    " · " + (l.interfaces || []).map((i) => i.name + (i.present ? " up" : " down")).join(", ");
  const c = (await call("/api/v1/config")).j || {};
  const fields = [["timezone", "str"], ["log_level", "str"], ["poll_power_flow_s", "int"], ["poll_settings_s", "int"],
    ["chat_rotate_s", "int"], ["session_hours", "int"], ["relay_advertise_host", "str"], ["ack_style", "str"],
    ["log_max_bytes", "int"], ["log_keep", "int"]];
  $("config").innerHTML = fields.map(([k]) => `<label>${k} <input id="cfg-${k}" value="${esc(c[k] === undefined ? "" : c[k])}"></label>`).join("")
    + `<p class="muted small">users: ${esc((c.users || []).join(", "))} · external cert: ${c.external_cert ? "yes" : "generated self-signed"} · api :${c.api_port} · e2e :${c.relay_port}/${c.util_port} · ui :${c.ui_port}</p>`;
  const b = (await call("/api/v1/backups")).j;
  $("backups").innerHTML = "<tr><th>name</th><th>bytes</th><th>when</th><th></th></tr>" +
    (Array.isArray(b) ? b.map((x) => `<tr><td class="mono small">${esc(x.name)}</td><td>${x.bytes}</td><td>${new Date((x.mtime || 0) * 1000).toLocaleString()}</td><td><button data-restore="${esc(x.name)}">restore</button></td></tr>`).join("") : "");
  lockForViewer();
}

// ---------------------------------------------------------------- driver settings

async function loadConfig() {
  const r = await call("/api/v1/config");
  if (!r.ok || typeof r.j !== "object") return;
  CFG = r.j;
  brightnessControls();
  $("s_cfg").textContent = JSON.stringify(CFG, null, 2);
  fillSettingsFields(CFG);
}

/// Fill the Settings form from a config document (the page's CFG). Called on
/// load and after an Apply, so a later Settings save starts from what was
/// actually applied instead of the copy from page open.
function fillSettingsFields(CFG) {
  const m = CFG.mqtt || {}, pr = CFG.prices || {}, so = CFG.solar || {},
        hw = CFG.hardware || {}, dv = CFG.device || {};
  const po = (ROLE === "bridge" && CFG.driver && CFG.driver.policy) || CFG.policy || {};
  $("cfg_mqtt_on").checked = !!m.broker_url;
  $("cfg_mqtt_box").hidden = !$("cfg_mqtt_on").checked;
  $("cfg_mqtt_url").value = m.broker_url || "";
  $("cfg_mqtt_prefix").value = m.topic_prefix || "remaldo/powercore";
  $("cfg_mqtt_disc").value = String(m.ha_discovery !== false);
  $("cfg_mqtt_dprefix").value = m.discovery_prefix || "homeassistant";
  $("cfg_prices_enabled").value = String(!!pr.enabled);
  $("cfg_prices_area").value = pr.area || "";
  // Empty means "by area"; show what that amounts to.
  const shownCurrency = pr.display_currency || ((pr.area || "").startsWith("SE") ? "SEK" : "EUR");
  $("cfg_prices_display").value = shownCurrency;
  if (FX.currency && FX.currency !== shownCurrency) resetRate(); // changed elsewhere
  $("cfg_prices_tz").value = nz(pr.tz_offset_secs, 3600);
  $("cfg_prices_refresh").value = nz(pr.refresh_secs, 21600);
  $("cfg_solar_enabled").value = String(!!so.enabled);
  $("cfg_solar_lat").value = nz(so.latitude, "");
  $("cfg_solar_lon").value = nz(so.longitude, "");
  $("cfg_solar_pr").value = nz(so.performance_ratio, 0.8);
  renderSolarStrings(so.strings || []);
  $("cfg_reserve").value = nz(po.reserve_percent, 15);
  $("cfg_absmin").value = nz(po.absolute_min_percent, 10);
  if ($("cfg_emerg")) $("cfg_emerg").checked = !!po.emergency_charge_enabled;
  if ($("cfg_emerg_margin")) $("cfg_emerg_margin").value = nz(po.emergency_charge_margin_percent, 1);
  if ($("cfg_rr_on")) {
    const rr = po.reserve_recharge || {};
    $("cfg_rr_on").checked = rr.enabled !== false;
    $("cfg_rr_start").value = nz(rr.start_percent, 1);
    $("cfg_rr_band").value = nz(rr.band_percent, 2);
    setAmpInput("cfg_rr_power", nz(rr.power_w, 500));
    $("cfg_rr_window").value = nz(rr.window_minutes, 120);
  }
  const op = po.optimizer || {};
  $("cfg_opt_margin").value = nz(op.reserve_margin_percent, 0);
  $("cfg_sleep").checked = !(po.sleep && po.sleep.enabled === false);
  const sb = po.slot_balance || {};
  if ($("cfg_slotbal_on")) {
    $("cfg_slotbal_on").checked = !!sb.enabled;
    $("cfg_slotbal_start").value = nz(sb.start_after_secs, 300);
    $("cfg_slotbal_stop").value = nz(sb.stop_before_secs, 30);
    $("cfg_slotbal_max").value = nz(sb.max_correction_w, 1000);
  }
  const ep = CFG.external_pv || {};
  $("cfg_extpv_on").checked = !!ep.enabled;
  const pb = po.phase_balance || {};
  if ($("cfg_phasebal_on")) {
    $("cfg_phasebal_on").checked = !!pb.enabled;
    $("cfg_phasebal_map").value = (pb.inverter_phases || [0, 1, 2]).map((p) => p + 1).join(",");
  }
  $("cfg_extpv_kind").value = ep.kind || "sunspec";
  $("cfg_extpv_host").value = ep.host || "";
  $("cfg_extpv_port").value = nz(ep.port, 1502);
  $("cfg_extpv_unit").value = nz(ep.unit_id, 1);
  const fg = po.fuse_guard || {};
  $("cfg_fuse_on").checked = fg.enabled !== false;
  $("cfg_fuse_a").value = nz(fg.main_fuse_a, 16);
  $("cfg_fuse_pct").value = nz(fg.limit_percent, 80);
  $("cfg_opt_spread").value = nz(op.min_spread_eur_kwh, 0.03);
  $("cfg_opt_eta").value = nz(op.round_trip_eff, 0.9);
  $("cfg_opt_max").value = nz(op.max_soc_percent, 100);
  const tf = op.tariff || {};
  $("cfg_tariff_enabled").value = String(!!tf.enabled);
  $("cfg_tariff_preset").value = tf.preset || "custom";
  $("cfg_tariff_markup").value = nz(tf.import_markup_eur_kwh, 0);
  $("cfg_tariff_hourly_extra").value = nz(tf.hourly_extra_eur_kwh, 0);
  $("cfg_tariff_vat").value = nz(tf.vat_rate, 0);
  $("cfg_tariff_vat_import").checked = tf.vat_on_import !== false;
  if ($("cfg_grid_company")) $("cfg_grid_company").value = tf.grid_company || "";
  $("cfg_tariff_export_fee").value = nz(tf.export_fee_eur_kwh, 0);
  $("cfg_tariff_export_floor").value = nz(tf.export_floor_eur_kwh, 0);
  PLANNER_VALUES = JSON.parse(JSON.stringify(op.planner_settings || {}));
  loadPlanners(op.planner || "greedy");
  $("cfg_wear").value = nz(op.wear_eur_per_kwh, 0);
  $("cfg_load_margin").value = nz(op.load_margin_percent, 0);
  const lt = op.load_temp || {};
  $("cfg_load_temp_on").checked = !!lt.enabled;
  $("cfg_load_temp_w").value = nz(lt.w_per_degree, 0);
  $("cfg_load_temp_below").value = nz(lt.below_c, 15);
  $("cfg_ev_no_discharge").checked = op.ev_no_discharge !== false;
  const sellSaved = !!op.sell_from_battery;
  $("cfg_sell_from_battery").checked = sellSaved;
  // A background config refresh must not undo a click on the Plan page that
  // has not been reflected here yet; only follow genuine changes.
  if ($("p_sell_from_battery") && (sellFromCfg === null || sellFromCfg !== sellSaved)) {
    $("p_sell_from_battery").checked = sellSaved;
  }
  sellFromCfg = sellSaved;
  updateDkRow();
  $("cfg_profile").value = hw.profile || "powercore2";
  $("cfg_can").value = String(!!hw.can_listen);
  $("cfg_can_poll").value = String(!!hw.can_poll);
  $("cfg_meter").value = String(!!hw.meter_enabled);
  $("cfg_poll").value = nz(hw.poll_interval_secs, 5);
  $("cfg_device_name").value = dv.name || "Power Core";
  $("cfg_brand").value = (CFG.web && CFG.web.brand_name) || "nomaldo";
  $("cfg_display").value = String(hw.display_enabled !== false);
  $("cfg_ups").checked = !!hw.display_ups_installed;
  $("cfg_brightness").value = nz(hw.display_brightness, 50);
  $("cfg_bl_timeout").value = nz(hw.display_backlight_timeout_secs, 60);
  const hist = CFG.history || {};
  if ($("cfg_hist_raw")) $("cfg_hist_raw").value = nz(hist.raw_days, 30);
  if ($("cfg_hist_rollup")) $("cfg_hist_rollup").value = nz(hist.rollup_days, 0);
  if ($("p_reserve")) $("p_reserve").value = nz(po.reserve_percent, 15);
  if ($("p_absmin")) $("p_absmin").value = nz(po.absolute_min_percent, 10);
  // The Plan page's limits come from the policy too, so a reload shows the
  // applied cap (0 = no cap, shown as an empty "no limit" field).
  setAmpInput("p_charge", nz(po.charge_limit_w, 0));
  setAmpInput("p_discharge", nz(po.discharge_limit_w, 0));
  updateKrHints();
  lockForViewer();
}

// Grid companies offered as suggestions for the area's country; any other
// name may be typed. Denmark: the owners in Energi Data Service (fetched
// once). Sweden and Finland: the regulators' lists built into the app
// (Ei with each area's transfer fee; Energiavirasto names only).
let OWNERS = null;
let NORDIC = null;
let OWNER_NAMES = [];
async function loadOwners(area) {
  const country = (area || "").slice(0, 2).toUpperCase();
  let names = [];
  if (country === "DK") {
    if (!OWNERS) {
      const r = await call("/api/v1/tariff/dk/owners");
      if (r.ok && r.j && Array.isArray(r.j.owners)) OWNERS = r.j.owners;
      else return null;
    }
    names = OWNERS;
  } else if (country === "SE" || country === "FI") {
    if (!NORDIC) {
      try { NORDIC = await (await fetch("/grid_companies.json")).json(); } catch (e) { return null; }
    }
    names = (NORDIC[country.toLowerCase()] || { companies: [] }).companies.map((c) => c.name);
  }
  OWNER_NAMES = names;
  return names;
}

// Sweden: Ei's per-kWh transfer fee for a listed area, and the markup it
// makes with the energy tax (36 öre in 2026) and a typical retailer margin
// (5 öre), all excl. VAT, as in the Swedish preset.
const SE_TAX_AND_RETAIL_ORE = 41;
function seCompany(name) {
  return NORDIC && NORDIC.se ? NORDIC.se.companies.find((c) => c.name === (name || "").trim()) : null;
}
function seMarkupText(c) {
  const total = c.ore_kwh + SE_TAX_AND_RETAIL_ORE;
  return "transfer fee " + c.ore_kwh + " öre/kWh (" + c.year + ", Ei) + energy tax 36 + retailer about 5 = "
    + total.toFixed(1) + " öre/kWh excl. VAT";
}
// A drop-down of names under a text field: all of them on click, narrowed
// while typing; any other name may still be typed.
function attachPickList(input, names) {
  let box = null, on = -1;
  const close = () => { if (box) box.remove(); box = null; on = -1; };
  const choose = (name) => {
    input.value = name;
    close();
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const open = () => {
    const all = names();
    const q = input.value.trim().toLowerCase();
    const exact = all.some((n) => n.toLowerCase() === q);
    const shown = !q || exact ? all : all.filter((n) => n.toLowerCase().includes(q));
    if (!box) {
      box = document.createElement("div");
      box.className = "picklist";
      document.body.appendChild(box);
    }
    const r = input.getBoundingClientRect();
    box.style.left = (r.left + window.scrollX) + "px";
    box.style.top = (r.bottom + window.scrollY + 2) + "px";
    box.style.minWidth = r.width + "px";
    box.textContent = "";
    if (!all.length) {
      const d = document.createElement("div");
      d.className = "none";
      d.textContent = "No list here (yet): type the name as on your bill.";
      box.appendChild(d);
    }
    for (const n of shown) {
      const d = document.createElement("div");
      d.textContent = n;
      if (n.toLowerCase() === q) d.className = "on";
      d.addEventListener("mousedown", (e) => { e.preventDefault(); choose(n); });
      box.appendChild(d);
    }
    on = -1;
    const cur = box.querySelector(".on");
    if (cur) cur.scrollIntoView({ block: "nearest" });
  };
  input.addEventListener("focus", open);
  input.addEventListener("click", () => { if (!box) open(); });
  input.addEventListener("input", (e) => { if (e.isTrusted) open(); });
  input.addEventListener("blur", close);
  input.addEventListener("keydown", (e) => {
    if (!box) { if (e.key === "ArrowDown") open(); return; }
    const items = [...box.querySelectorAll("div:not(.none)")];
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      on = Math.max(0, Math.min(items.length - 1, on + (e.key === "ArrowDown" ? 1 : -1)));
      items.forEach((d, i) => d.classList.toggle("on", i === on));
      if (items[on]) items[on].scrollIntoView({ block: "nearest" });
    } else if (e.key === "Enter" && items[on]) {
      e.preventDefault();
      choose(items[on].textContent);
    } else if (e.key === "Escape") {
      close();
    }
  });
}

const SEK_PER_EUR_GUESS = 11.0;
function sekPerEur() { return FX.currency === "SEK" && FX.rate ? FX.rate : SEK_PER_EUR_GUESS; }
function showSeFee() {
  if (!($("cfg_prices_area").value || "").toUpperCase().startsWith("SE")) return;
  const c = seCompany($("cfg_grid_company").value);
  if (!c) return;
  if (c.ore_kwh == null) { msg("eds_msg", "Ei lists no per-kWh fee for this area (it may charge by power instead); use your bill."); return; }
  $("eds_msg").innerHTML = "Ei: " + esc(seMarkupText(c)) + '. <a id="use_se_fee">Put it in Import markup</a>';
  $("use_se_fee").addEventListener("click", () => {
    $("cfg_tariff_markup").value = +((c.ore_kwh + SE_TAX_AND_RETAIL_ORE) / 100 / sekPerEur()).toFixed(4);
    updateKrHints();
    msg("eds_msg", "Import markup set from Ei's figures; check it against your bill and press Save settings.");
  });
}

function renderSolarStrings(list) {
  const t = $("cfg_solar_strings");
  t.querySelectorAll("tr.ss").forEach((e) => e.remove());
  list.forEach((st) => {
    const tr = document.createElement("tr");
    tr.className = "ss";
    tr.innerHTML = '<td><input class="ss_name" value="' + esc(st.name || "") + '"></td>'
      + '<td><input class="ss_panels" type="number" value="' + (st.panels || 0) + '"></td>'
      + '<td><input class="ss_wp" type="number" value="' + (st.panel_wp || 0) + '"></td>'
      + '<td><input class="ss_tilt" type="number" value="' + (st.tilt_deg || 0) + '"></td>'
      + '<td><input class="ss_az" type="number" value="' + (st.azimuth_deg || 0) + '"></td>'
      + '<td><select class="ss_bi"><option value="true">yes</option><option value="false">no</option></select></td>'
      + '<td><button type="button" class="ghost rm">×</button></td>';
    t.appendChild(tr);
    tr.querySelector(".ss_bi").value = String(!!st.bifacial);
    const rm = tr.querySelector(".rm");
    if (rm) rm.addEventListener("click", () => tr.remove());
  });
  lockForViewer();
}

function readSolarStrings() {
  const out = [];
  $("cfg_solar_strings").querySelectorAll("tr.ss").forEach((tr) => {
    const q = (cls) => tr.querySelector("." + cls);
    const val = (cls, d) => { const e = q(cls); return e ? e.value : d; };
    out.push({
      name: val("ss_name", ""),
      panels: parseInt(val("ss_panels", "0") || "0"),
      panel_wp: parseInt(val("ss_wp", "0") || "0"),
      tilt_deg: parseFloat(val("ss_tilt", "0") || "0"),
      azimuth_deg: parseFloat(val("ss_az", "0") || "0"),
      bifacial: (q("ss_bi") ? q("ss_bi").value : "false") === "true",
    });
  });
  return out;
}

// Dim the front-panel backlight from Settings without touching the rest of the
// config: the number input applies live (debounced) so the slider effect is
// visible on the battery before the full config is saved.
let blTimer = null;
function brightnessControls() {
  const el = $("cfg_brightness");
  if (!el || el.dataset.wired) return;
  el.dataset.wired = "1";
  el.addEventListener("input", () => {
    clearTimeout(blTimer);
    blTimer = setTimeout(async () => {
      const v = Math.max(0, Math.min(100, parseInt(el.value, 10) || 0));
      const r = await call("/api/v1/config", { "hardware.display_brightness": v });
      if (r.ok) msg("cfg_msg", "brightness set to " + v + "%", "");
    }, 350);
  });
}

async function saveSettings() {
  if (!CFG) return;
  readPlannerSettings();
  const c = JSON.parse(JSON.stringify(CFG));
  const b = (id) => $(id).value === "true";
  const n = (id, d) => { const v = parseFloat($(id).value); return isNaN(v) ? d : v; };
  c.mqtt = Object.assign(c.mqtt || {}, {
    broker_url: $("cfg_mqtt_on").checked ? $("cfg_mqtt_url").value : "",
    topic_prefix: $("cfg_mqtt_prefix").value,
    ha_discovery: b("cfg_mqtt_disc"),
    discovery_prefix: $("cfg_mqtt_dprefix").value,
  });
  c.prices = Object.assign(c.prices || {}, {
    enabled: b("cfg_prices_enabled"), area: $("cfg_prices_area").value,
    display_currency: $("cfg_prices_display").value, tz_offset_secs: n("cfg_prices_tz", 3600),
    refresh_secs: n("cfg_prices_refresh", 21600),
  });
  const so = c.solar || {};
  so.enabled = b("cfg_solar_enabled");
  so.latitude = n("cfg_solar_lat", 0);
  so.longitude = n("cfg_solar_lon", 0);
  so.performance_ratio = n("cfg_solar_pr", 0.8);
  so.strings = readSolarStrings();
  c.solar = so;
  const pol = c.policy || {};
  pol.reserve_percent = n("cfg_reserve", 15);
  pol.absolute_min_percent = n("cfg_absmin", 10);
  pol.sleep = Object.assign(pol.sleep || {}, { enabled: $("cfg_sleep").checked });
  pol.fuse_guard = {
    enabled: $("cfg_fuse_on").checked,
    main_fuse_a: Math.round(n("cfg_fuse_a", 16)),
    limit_percent: Math.round(n("cfg_fuse_pct", 80)),
  };
  pol.optimizer = Object.assign(pol.optimizer || {}, {
    min_spread_eur_kwh: n("cfg_opt_spread", 0.03),
    round_trip_eff: n("cfg_opt_eta", 0.9), max_soc_percent: n("cfg_opt_max", 100),
    planner: $("cfg_planner").value,
    wear_eur_per_kwh: n("cfg_wear", 0),
    load_margin_percent: n("cfg_load_margin", 0),
    load_temp: {
      enabled: $("cfg_load_temp_on").checked,
      w_per_degree: Math.max(0, n("cfg_load_temp_w", 0)),
      below_c: n("cfg_load_temp_below", 15),
    },
    planner_settings: PLANNER_VALUES,
    reserve_margin_percent: n("cfg_opt_margin", 0),
    ev_no_discharge: $("cfg_ev_no_discharge").checked,
    sell_from_battery: $("cfg_sell_from_battery").checked,
    tariff: Object.assign((pol.optimizer && pol.optimizer.tariff) || {}, {
      enabled: b("cfg_tariff_enabled"),
      preset: $("cfg_tariff_preset").value,
      import_markup_eur_kwh: n("cfg_tariff_markup", 0),
      hourly_extra_eur_kwh: n("cfg_tariff_hourly_extra", 0),
      vat_rate: n("cfg_tariff_vat", 0),
      vat_on_import: $("cfg_tariff_vat_import").checked,
      grid_company: $("cfg_grid_company") ? $("cfg_grid_company").value.trim() : "",
      export_fee_eur_kwh: n("cfg_tariff_export_fee", 0),
      export_floor_eur_kwh: n("cfg_tariff_export_floor", 0),
    }),
  });
  // "1,2,3" -> [0,1,2]; anything that is not a permutation keeps 1,2,3.
  let phaseMap = ($("cfg_phasebal_map") ? $("cfg_phasebal_map").value : "1,2,3")
    .split(/[\s,;\/]+/).filter(Boolean).map((v) => parseInt(v, 10) - 1);
  if (phaseMap.length !== 3 || [0, 1, 2].some((p) => !phaseMap.includes(p))) phaseMap = [0, 1, 2];
  pol.phase_balance = Object.assign({}, (CFG.policy || {}).phase_balance || {}, {
    enabled: $("cfg_phasebal_on") ? $("cfg_phasebal_on").checked : false,
    inverter_phases: phaseMap,
  });
  if ($("cfg_slotbal_on")) {
    pol.slot_balance = {
      enabled: $("cfg_slotbal_on").checked,
      start_after_secs: Math.min(840, Math.max(0, Math.round(n("cfg_slotbal_start", 300)))),
      stop_before_secs: Math.min(300, Math.max(10, Math.round(n("cfg_slotbal_stop", 30)))),
      max_correction_w: Math.min(5000, Math.max(100, Math.round(n("cfg_slotbal_max", 1000)))),
    };
  }
  c.policy = pol;
  c.external_pv = {
    enabled: $("cfg_extpv_on").checked,
    kind: $("cfg_extpv_kind").value,
    host: $("cfg_extpv_host").value.trim(),
    port: Math.round(n("cfg_extpv_port", 1502)),
    unit_id: Math.round(n("cfg_extpv_unit", 1)),
  };
  c.hardware = Object.assign(c.hardware || {}, {
    profile: $("cfg_profile").value,
    can_listen: b("cfg_can"), can_poll: b("cfg_can_poll"), meter_enabled: b("cfg_meter"),
    poll_interval_secs: n("cfg_poll", 5), display_enabled: b("cfg_display"),
    display_ups_installed: $("cfg_ups").checked,
    display_brightness: Math.max(0, Math.min(100, n("cfg_brightness", 50))),
    display_backlight_timeout_secs: Math.max(0, n("cfg_bl_timeout", 60)),
  });
  c.device = Object.assign(c.device || {}, { name: $("cfg_device_name").value });
  if (ROLE !== "bridge") {
    c.web = Object.assign(c.web || {}, { brand_name: $("cfg_brand").value.trim() || "nomaldo" });
    setBrand(c.web.brand_name);
  }
  if ($("cfg_emerg")) {
    c.policy.emergency_charge_enabled = $("cfg_emerg").checked;
    c.policy.emergency_charge_margin_percent = Math.max(0, n("cfg_emerg_margin", 1));
  }
  if ($("cfg_rr_on")) {
    const start = Math.max(0, n("cfg_rr_start", 1));
    c.policy.reserve_recharge = {
      enabled: $("cfg_rr_on").checked,
      start_percent: start,
      band_percent: Math.max(start, n("cfg_rr_band", 2)),
      power_w: Math.min(MAX_BATTERY_POWER_W, ampInputW("cfg_rr_power")),
      window_minutes: Math.max(15, Math.round(n("cfg_rr_window", 120))),
    };
  }
  if ($("cfg_hist_raw")) {
    c.history = { raw_days: Math.max(1, n("cfg_hist_raw", 30)), rollup_days: Math.max(0, n("cfg_hist_rollup", 0)) };
  }
  const r = await call("/api/v1/config", { config: c });
  const j = r.j || {};
  msg("cfg_msg", r.ok ? "saved" : ("failed: " + (j.error || r.status)), r.ok ? "" : "warn");
  if (r.ok) { CFG = j; $("s_cfg").textContent = JSON.stringify(j, null, 2); resetRate(); }
}

// Country presets, mirroring TariffConfig::preset_values() in tariff.rs.
// Selecting one fills the fields a new install should not have to work out
// (VAT, typical grid tariff, export fee); the user still edits them freely.
const TARIFF_PRESETS = {
  dk: { preset: "dk", import_markup_eur_kwh: 0.05, import_markup_spot_share: 0, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0165, vat_rate: 0.25, vat_on_import: true, export_fee_eur_kwh: 0.01, export_floor_eur_kwh: 0.0 },
  se: { preset: "se", import_markup_eur_kwh: 0.056, import_markup_spot_share: 0.05, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0, vat_rate: 0.25, vat_on_import: true, export_fee_eur_kwh: 0.01, export_floor_eur_kwh: 0.0 },
  fi: { preset: "fi", import_markup_eur_kwh: 0.40, import_markup_spot_share: 0, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0, vat_rate: 0.255, vat_on_import: true, export_fee_eur_kwh: 0.01, export_floor_eur_kwh: 0.0 },
};

function applyTariffPreset() {
  const p = TARIFF_PRESETS[$("cfg_tariff_preset").value];
  if (!p) return;
  $("cfg_tariff_enabled").value = "true";
  $("cfg_tariff_markup").value = p.import_markup_eur_kwh;
  if (CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.tariff) {
    CFG.policy.optimizer.tariff.import_markup_spot_share = p.import_markup_spot_share;
    CFG.policy.optimizer.tariff.hourly_grid_share = p.hourly_grid_share;
  }
  $("cfg_tariff_hourly_extra").value = p.hourly_extra_eur_kwh;
  $("cfg_tariff_vat").value = p.vat_rate;
  $("cfg_tariff_vat_import").checked = p.vat_on_import;
  $("cfg_tariff_export_fee").value = p.export_fee_eur_kwh;
  $("cfg_tariff_export_floor").value = p.export_floor_eur_kwh;
  updateDkRow();
  msg("cfg_msg", "filled in typical " + $("cfg_tariff_preset").selectedOptions[0].text + " values — check them against your bill and save", "");
  updateKrHints();
}

// Registered planners beyond the built-in options, and the settings the
// selected one declares (Planner::settings in lce-planner-api).
async function loadPlanners(selected) {
  const sel = $("cfg_planner");
  const r = await call("/api/v1/planners");
  if (r.ok && r.j && Array.isArray(r.j.planners)) {
    PLANNERS = r.j.planners;
    for (const p of PLANNERS) {
      if (![...sel.options].some((o) => o.value === p.id)) sel.add(new Option(p.label, p.id));
    }
  }
  sel.value = selected;
  renderPlannerSettings();
}

// Keep what was typed for the planner on show when switching or saving.
function readPlannerSettings() {
  const box = $("cfg_planner_settings");
  const id = box && box.dataset.planner;
  if (!id || box.style.display === "none") return;
  const vals = {};
  box.querySelectorAll("[data-key]").forEach((el) => {
    if (el.type === "checkbox") vals[el.dataset.key] = el.checked;
    else if (el.type === "number") { const v = parseFloat(el.value); if (!isNaN(v)) vals[el.dataset.key] = v; }
    else vals[el.dataset.key] = el.value;
  });
  PLANNER_VALUES[id] = vals;
}

function renderPlannerSettings() {
  const box = $("cfg_planner_settings");
  if (!box) return;
  const id = $("cfg_planner").value;
  const p = PLANNERS.find((x) => x.id === id);
  const specs = (p && p.settings) || [];
  const vals = PLANNER_VALUES[id] || {};
  box.innerHTML = "";
  box.dataset.planner = id;
  box.style.display = specs.length ? "" : "none";
  for (const s of specs) {
    const v = vals[s.key] !== undefined ? vals[s.key] : s.default;
    const cell = document.createElement("div");
    if (s.advanced) cell.setAttribute("data-adv", "");
    const lab = document.createElement("label");
    if (s.help) lab.title = s.help;
    let input;
    if (s.kind === "bool") {
      input = document.createElement("input");
      input.type = "checkbox";
      input.checked = v === true;
      lab.append(input, " " + s.label);
      cell.append(lab);
    } else {
      lab.textContent = s.label + (s.unit ? " (" + s.unit + ")" : "");
      if (s.kind === "choice") {
        input = document.createElement("select");
        for (const o of s.options || []) input.add(new Option(o.label, o.value));
      } else {
        input = document.createElement("input");
        input.type = "number";
        for (const a of ["min", "max", "step"]) if (s[a] != null) input[a] = s[a];
      }
      input.value = v;
      cell.append(lab, input);
    }
    input.dataset.key = s.key;
    box.append(cell);
  }
  lockForViewer(); // these fields arrive after the rest of the form
}

function updateDkRow() {
  const area = ($("cfg_prices_area").value || "").toUpperCase();
  const dk = area.startsWith("DK");
  if ($("eds-fetch")) $("eds-fetch").hidden = !dk;
  if ($("eds_msg") && !$("eds_msg").classList.contains("warn")) $("eds_msg").textContent = dk
    ? "Pick it from the list or type the name on your bill. Fetch stores its hourly tariff from Energi Data Service."
    : area.startsWith("SE") ? "Pick it from the list (Ei's list, with each area's transfer fee) or type the name on your bill."
    : area.startsWith("FI") ? "Pick it from the list (Energiavirasto's) or type the name on your bill. Its transfer fee goes in Import markup."
    : "Type the name on your bill. Its per-kWh transfer fee goes in Import markup.";
  loadOwners(area).then((l) => {
    if (l === null) msg("eds_msg", "The list of grid companies could not be loaded now; type the name.", "warn");
    else showSeFee();
  });
  const extra = $("tariff_extra_row");
  if (extra) extra.style.display = dk ? "" : "none";
}

function wireDriverSettings() {
  $("cfg_mqtt_on").addEventListener("change", () => { $("cfg_mqtt_box").hidden = !$("cfg_mqtt_on").checked; });
  $("discover-broker").addEventListener("click", async () => {
    const r = await call("/api/v1/broker");
    const j = r.j || {};
    if (j.found) { $("cfg_mqtt_url").value = j.broker_url; msg("cfg_mqtt_hint", "found broker at " + j.candidate); }
    else { if (j.suggested && !$("cfg_mqtt_url").value) $("cfg_mqtt_url").value = j.suggested; msg("cfg_mqtt_hint", "no broker found locally; using a guess — edit if needed", "warn"); }
  });
  $("add-string").addEventListener("click", () => renderSolarStrings([...readSolarStrings(), { name: "", panels: 0, panel_wp: 0, tilt_deg: 30, azimuth_deg: 180, bifacial: false }]));
  $("save-settings").addEventListener("click", saveSettings);
  $("cfg_extpv_kind").addEventListener("change", suggestExtPvPort);
  $("cfg_planner").addEventListener("change", () => { readPlannerSettings(); renderPlannerSettings(); });
  $("reload-config").addEventListener("click", loadConfig);
  $("hl_review").addEventListener("click", reviewHardLimits);
  $("hl_apply").addEventListener("click", confirmHardLimits);
  $("hl_cancel").addEventListener("click", closeHardLimitConfirm);
  $("up_check").addEventListener("click", checkUpdate);
  $("up_save_token").addEventListener("click", saveUpdateToken);
  $("up_install").addEventListener("click", installUpdate);
  if ($("cfg_prices_area")) $("cfg_prices_area").addEventListener("input", updateDkRow);
  if ($("cfg_tariff_preset")) $("cfg_tariff_preset").addEventListener("change", applyTariffPreset);
  document.querySelectorAll("#plan_span button[data-days]").forEach((b) => b.addEventListener("click", () => setPlanDays(+b.dataset.days)));
  wirePlanChart();
  wireBoost();
  wireEv();
  if ($("geo-go")) $("geo-go").addEventListener("click", async () => {
    const address = $("geo_addr").value.trim();
    if (!address) { msg("geo_msg", "enter an address", "warn"); return; }
    msg("geo_msg", "looking up…");
    const r = await call("/api/v1/geocode", { address, apply: true });
    const j = r.j || {};
    if (r.ok && j.result) {
      msg("geo_msg", "set to " + j.result.latitude.toFixed(4) + ", " + j.result.longitude.toFixed(4) + " — " + (j.result.display_name || ""));
      $("cfg_solar_lat").value = j.result.latitude.toFixed(5);
      $("cfg_solar_lon").value = j.result.longitude.toFixed(5);
      await loadConfig();
    } else { msg("geo_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("solar-backfill")) $("solar-backfill").addEventListener("click", async () => {
    msg("geo_msg", "fetching history…");
    const r = await call("/api/v1/solar/backfill", { days: 14 });
    const j = r.j || {};
    if (r.ok && j.result) {
      msg("geo_msg", j.result.learned
        ? "calibrated from " + j.result.samples + " samples (scale " + (j.result.global || 1).toFixed(2) + ")"
        : "too little data to calibrate yet");
    } else if (r.status === 429) { msg("geo_msg", "rate limited — try again in a bit", "warn"); }
    else { msg("geo_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("metno-check")) $("metno-check").addEventListener("click", async () => {
    msg("geo_msg", "checking…");
    const r = await call("/api/v1/weather/metno");
    const j = r.j || {};
    if (r.ok && j.points && j.points.length) {
      const p = j.points[0];
      msg("geo_msg", "MET Norway: " + (p.air_temp_c != null ? p.air_temp_c.toFixed(1) + " °C" : "?") + ", cloud " + (p.cloud_pct != null ? Math.round(p.cloud_pct) + "%" : "?"));
    } else if (r.status === 429) { msg("geo_msg", "rate limited — try again in a bit", "warn"); }
    else { msg("geo_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("eds-fetch")) $("eds-fetch").addEventListener("click", async () => {
    const owner = $("cfg_grid_company").value.trim();
    if (!owner) { msg("eds_msg", "pick or type your grid company", "warn"); return; }
    msg("eds_msg", "fetching tariff…");
    const r = await call("/api/v1/tariff/dk", { owner });
    const j = r.j || {};
    if (r.ok && j.result) {
      msg("eds_msg", "stored tariff for " + j.result.owner + " (mean " + fmtPrice(j.result.mean_eur_kwh || 0) + ")");
      await loadConfig();
    } else if (r.status === 429) { msg("eds_msg", "rate limited — try again in a minute", "warn"); }
    else if (OWNERS && !OWNERS.includes(owner)) { msg("eds_msg", "“" + owner + "” has no tariff in Energi Data Service (the names must match exactly). It is kept as typed; put its tariff in Import markup by hand.", "warn"); }
    else { msg("eds_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("cfg_grid_company")) {
    $("cfg_grid_company").addEventListener("change", showSeFee);
    attachPickList($("cfg_grid_company"), () => OWNER_NAMES);
  }
  if ($("backtest-run")) $("backtest-run").addEventListener("click", async () => {
    msg("backtest_msg", "running…");
    const r = await call("/api/v1/backtest");
    const j = r.j || {};
    if (r.ok && j.no_battery) {
      const f = fmtMoney;
      msg("backtest_msg", "no battery " + f(j.no_battery.cost_eur) + " · greedy " + f(j.greedy.cost_eur)
        + " (saves " + f(j.greedy_saving_eur) + ") · DP " + f(j.dp.cost_eur) + " (saves " + f(j.dp_saving_eur)
        + "; DP vs greedy " + f(j.dp_vs_greedy_eur) + ")");
    } else { msg("backtest_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  $("do-walk").addEventListener("click", async () => {
    msg("walk-msg", "running…");
    const r = await call("/api/v1/walk", {});
    msg("walk-msg", r.ok ? "started — result in Events" : "failed: " + r.status, r.ok ? "" : "warn");
  });
}

// Must match MAX_BATTERY_POWER_W in config.rs.
const MAX_BATTERY_POWER_W = 10000;
const MAX_BATTERY_POWER_A = Math.floor((MAX_BATTERY_POWER_W / PHASE_W_PER_A) * 100) / 100;

async function applyPolicy() {
  const opt = $("p_mode").value;
  const mode = planOptMode(opt);
  const planner = planOptPlanner(opt);
  const p = { mode, charge: ampInputW("p_charge"), discharge: ampInputW("p_discharge"), reserve: +$("p_reserve").value || 0,
    absmin: $("p_absmin") ? (+$("p_absmin").value || 0) : null };
  if ([p.charge, p.discharge].some((w) => w < 0 || w > MAX_BATTERY_POWER_W)) {
    msg("p-msg", "Max charge and discharge must be 0–" + MAX_BATTERY_POWER_A + " A — not applied", "warn");
    return;
  }
  // Persist the planner choice (only meaningful for the Cost Optimizer) so the
  // policy loop uses it. Dotted key updates just this field.
  // The current choice, so the apply message is right even when the planner
  // was already saved (set_mode below carries it for the driver role).
  const appLabel = { dp: "full optimal plan", simple: "simple plan" }[planner] || "quick plan";
  // Driver role: save only the planner through the config (the set_mode
  // command below carries the mode+planner together). Bridge role: the
  // policy command saves both into the driver table.
  if (mode === "optimize" && ROLE !== "bridge") {
    postSetting("/api/v1/config", { "policy.optimizer.planner": planner }, "p-msg",
      "applied — " + appLabel + " selected");
  }
  if (ROLE === "bridge") {
    // The bridge role is the page server here, and on this box the *driver*
    // owns the hardware policy (the vendor app is parked). Save the policy
    // into the shared document so the reload and the running engine agree;
    // the bridge's own policy.* keys are set as well so a vendor-mode box
    // behaves the same.
    planAppying = true;
    const body = { "policy.mode": mode, "policy.reserve_percent": p.reserve };
    if (mode === "optimize") {
      body["policy.optimizer.planner"] = planner;
      body["driver.policy.mode"] = mode;
      body["driver.policy.optimizer.planner"] = planner;
    } else {
      body["driver.policy.mode"] = mode;
    }
    body["driver.policy.reserve_percent"] = p.reserve;
    if (p.absmin !== null) body["driver.policy.absolute_min_percent"] = p.absmin;
    call("/api/v1/config", body).then((r) => {
      const j = r.j || {};
      planAppying = false;
      const rej = (j.rejected || []).length ? " (not applied: " + j.rejected.join(", ") + ")" : "";
      msg("p-msg", r.ok ? "applied — " + (mode === "optimize" ? appLabel : mode) + rej
                       : "failed: " + (j.error || r.status), r.ok && !rej ? "" : "warn");
      onPolicyApplied();
      if (r.ok) setTimeout(() => { planInited = false; loadStatus(); }, 800);
    });
    return;
  }
  // One save for the whole policy, then let the engine pick it up: this used
  // to be a chain of set_mode/set_charge_limit/set_discharge_limit/dotted
  // config writes, each one a separate read-modify-write of the same file (and
  // the selectors' previous values were re-applied until the engine's next
  // tick). The whole document also carries reserve, absolute min and
  // selling-to-grid, so nothing is left behind after a reload.
  planAppying = true;
  msg("p-msg", "applying…");
  // Load the current document fresh; CFG may be the copy loaded at page open.
  const cr = await call("/api/v1/config");
  const base = (cr.ok && cr.j) ? cr.j : CFG;
  if (!base || typeof base !== "object" || !base.policy) {
    msg("p-msg", "could not read the current settings — not applied", "warn");
    planAppying = false;
    return;
  }
  const c = JSON.parse(JSON.stringify(base));
  c.policy = Object.assign(c.policy || {}, {
    mode,
    reserve_percent: p.reserve,
    charge_limit_w: p.charge,
    discharge_limit_w: p.discharge,
  });
  if (mode === "optimize") c.policy.optimizer = Object.assign(c.policy.optimizer || {}, { planner });
  if (p.absmin !== null) c.policy.absolute_min_percent = p.absmin;
  if ($("p_sell_from_battery")) c.policy.optimizer = Object.assign(c.policy.optimizer || {}, { sell_from_battery: $("p_sell_from_battery").checked });
  const r = await call("/api/v1/config", { config: c });
  const j = r.j || {};
  msg("p-msg", r.ok ? "applied — " + (mode === "optimize" ? appLabel : mode) : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
  planAppying = false;
  if (r.ok) {
    CFG = j;
    fillSettingsFields(j);
    // What the page shows from now on is the applied policy, so a reload
    // shows these values rather than the copy from page open.
    savePagePolicyView({ mode, planner, reserve: p.reserve, absmin: p.absmin, sell: $("p_sell_from_battery") ? $("p_sell_from_battery").checked : null });
    onPolicyApplied();
    // Confirm against the engine once its next tick has run.
    setTimeout(loadStatus, 1500);
  }
}

// Keep the in-memory config the page renders from in step with an applied
// policy (the Settings pane and the Sell box read CFG.policy).
function savePagePolicyView(v) {
  lastAppliedMode = v.mode;
  lastAppliedPlanner = v.mode === "optimize" ? v.planner : null;
  if (!CFG) return;
  CFG.policy = Object.assign(CFG.policy || {}, { mode: v.mode });
  CFG.policy.reserve_percent = v.reserve;
  if (v.absmin !== null) CFG.policy.absolute_min_percent = v.absmin;
  const op = Object.assign(CFG.policy.optimizer || {}, { planner: v.planner });
  if (v.sell !== null) op.sell_from_battery = v.sell;
  CFG.policy.optimizer = op;
  if (v.sell !== null) sellFromCfg = v.sell;
}

// ---------------------------------------------------------------- events / logs

async function loadEvents() {
  const r = await call("/api/v1/events");
  if (!r.ok || !Array.isArray(r.j)) return;
  $("s_events").textContent = r.j.map((e) =>
    new Date((e.time || e.ts) * 1000).toLocaleString() + " [" + (e.level || e.lvl) + "] " + (e.source || e.tag) + ": " + (e.message || e.msg)
  ).join("\n") || "(no events yet)";
  setTimeout(loadEvents, 15000);
  setTimeout(loadHistory, 120000);
}

async function loadLogs() {
  const q = encodeURIComponent($("logq").value || "");
  const r = await call("/api/v1/logs?n=300&q=" + q);
  const j = r.j || {};
  const lines = (j.lines || []).concat((j.events || []).map((e) => `[ev] ${new Date(e.ts * 1000).toLocaleTimeString()} ${e.lvl} ${e.tag}: ${e.msg}`));
  $("log").textContent = r.ok ? lines.join("\n") : ((j.error || ("HTTP " + r.status)) + " — the driver role writes events, not a log file");
}

// ---------------------------------------------------------------- theme
// The Swedish calendar picks the season palette, so the page follows Christmas,
// Easter, Midsummer and the rest. Dark and Bright are fixed and ignore the date.
const THEME_KEY = "remaldo_theme";
const THEME_CHOICES = ["season", "dark", "bright"];
const SEASON_NAMES = { jul: "Christmas", pask: "Easter", midsommar: "Midsummer", vinter: "Winter", var: "Spring", sommar: "Summer", host: "Autumn" };
const DAY_MS = 86400000;

/// Easter Sunday as { month, day } (anonymous Gregorian algorithm, Meeus/Jones/Butcher).
function easterSunday(year) {
  const a = year % 19, b = Math.floor(year / 100), c = year % 100;
  const d = Math.floor(b / 4), e = b % 4, f = Math.floor((b + 8) / 25);
  const g = Math.floor((b - f + 1) / 3), h = (19 * a + b - d - g + 15) % 30;
  const i = Math.floor(c / 4), k = c % 4, l = (32 + 2 * e + 2 * i - h - k) % 7;
  const m = Math.floor((a + 11 * h + 22 * l) / 451);
  const month = Math.floor((h + l - 7 * m + 114) / 31);
  const day = ((h + l - 7 * m + 114) % 31) + 1;
  return { month, day };
}

/// Midsummer Eve: the Friday that falls on 19-25 June.
function midsummerEve(year) {
  for (let day = 19; day <= 25; day++) {
    const d = new Date(year, 5, day);
    if (d.getDay() === 5) return d;
  }
  return null;
}

/// Whole calendar days from `from` to `to`. Dates are compared at midnight UTC so
/// daylight saving changes do not shift the count.
function daysBetween(from, to) {
  const utc = (d) => Date.UTC(d.getFullYear(), d.getMonth(), d.getDate());
  return Math.round((utc(to) - utc(from)) / DAY_MS);
}

/// The season for a date, by the Swedish calendar: Christmas from Advent to
/// Trettondedag jul; Easter from Palm Sunday to Easter Monday; Midsummer from the
/// Thursday before Midsummer Eve to the Sunday after, and National Day (6 June).
function seasonFor(date) {
  const year = date.getFullYear(), month = date.getMonth() + 1, day = date.getDate();
  if (month === 12 || (month === 1 && day <= 13)) return "jul";
  const easter = easterSunday(year);
  const sinceEaster = daysBetween(new Date(year, easter.month - 1, easter.day), date);
  if (sinceEaster >= -7 && sinceEaster <= 1) return "pask";
  const eve = midsummerEve(year);
  if ((eve && daysBetween(eve, date) >= -1 && daysBetween(eve, date) <= 2) || (month === 6 && day === 6)) return "midsommar";
  if (month <= 2) return "vinter";
  if (month <= 5) return "var";
  if (month <= 8) return "sommar";
  return "host";
}

/// Applies a theme choice ("season", "dark" or "bright"). The base is dark unless
/// Bright is chosen; the season palette only applies with the Season choice.
function applyTheme(choice, date = new Date()) {
  const root = document.documentElement;
  const season = seasonFor(date);
  root.dataset.theme = choice === "bright" ? "bright" : "dark";
  if (choice === "season") root.dataset.season = season;
  else delete root.dataset.season;
  const decor = $("jul-decor");
  if (decor) decor.hidden = !(choice === "season" && season === "jul");
  const sel = $("theme_sel");
  if (sel) {
    sel.value = choice;
    sel.options[0].textContent = "Season: " + SEASON_NAMES[season];
  }
}

/// Falling snow for Christmas: a fixed set of flakes, placed at random once.
function buildSnow(container, count) {
  if (!container || container.querySelector(".flake")) return;
  for (let n = 0; n < count; n++) {
    const flake = document.createElement("span");
    flake.className = "flake";
    flake.textContent = "❄";
    flake.style.left = (Math.random() * 100).toFixed(1) + "%";
    flake.style.fontSize = (8 + Math.random() * 14).toFixed(0) + "px";
    flake.style.animationDuration = (9 + Math.random() * 12).toFixed(1) + "s";
    flake.style.animationDelay = (-Math.random() * 20).toFixed(1) + "s";
    container.appendChild(flake);
  }
}

function initTheme() {
  let saved = "season";
  try { saved = localStorage.getItem(THEME_KEY) || "season"; } catch (e) { /* storage blocked: keep the default */ }
  if (!THEME_CHOICES.includes(saved)) saved = "season";
  buildSnow($("jul-decor"), 45);
  applyTheme(saved);
  $("theme_sel").addEventListener("change", (e) => {
    const choice = e.target.value;
    try { localStorage.setItem(THEME_KEY, choice); } catch (err) { /* not saved; the choice still applies */ }
    applyTheme(choice);
  });
}

// ---------------------------------------------------------------- wiring

// Opens a page. `navTab` is the top-bar tab to highlight: the views listed under
// Settings highlight Settings. Advanced is not a page; it is handled by its button.
function openTab(tab, navTab) {
  document.querySelectorAll("nav button").forEach((x) => { if (x.id !== "adv-toggle") x.classList.toggle("on", x.dataset.tab === navTab); });
  document.querySelectorAll(".views-tree button[data-tab]").forEach((x) => x.classList.toggle("on", x.dataset.tab === tab));
  show(tab);
  if (tab === "schedule") loadSchedule();
  if (tab === "settings") { if (ROLE === "bridge") { loadSchema(); fillSettingsForm(snap && snap.telemetry); } else { loadConfig(); loadHardLimits(); loadUpdate(); } }
  if (tab === "system") { if (ROLE === "bridge") loadSystem(); }
  if (tab === "logs") loadLogs();
  if (tab === "history") loadGridSlots();
  if (tab === "plan") loadStatus();
  if (tab === "batteries") openBatteries();
  if (tab === "settings" && ROLE === "driver" && ACCESS === "admin") loadUsers();
  if (tab === "hardware") startHardware();
  if (TREE_SECTIONS.includes(tab)) showTreePage(tab);
  lockForViewer();
}

if ($("gs-refresh")) $("gs-refresh").addEventListener("click", loadGridSlots);

document.querySelectorAll("nav button, .views-tree button").forEach((b) => b.addEventListener("click", () => {
  if (b.id === "adv-toggle") { setAdv(!advOn()); TREE_SECTIONS.forEach(showTreePage); return; }
  openTab(b.dataset.tab, b.dataset.navTab || b.dataset.tab);
}));

initTheme();
$("do-setup").addEventListener("click", doSetup);
$("do-login").addEventListener("click", doLogin);
$("li_pw").addEventListener("keydown", (e) => { if (e.key === "Enter") doLogin(); });
$("logout").addEventListener("click", doLogout);
$("apply-policy").addEventListener("click", applyPolicy);
// Selecting a different mode/model previews it (nothing is applied until the
// user clicks Apply policy).
if ($("p_mode")) $("p_mode").addEventListener("change", () => { refreshPlanView(); });
// Selling to grid changes what the optimiser is allowed to plan, so save it
// (dotted config key) and redraw the currently-selected model.
if ($("p_sell_from_battery")) $("p_sell_from_battery").addEventListener("change", async () => {
  const on = $("p_sell_from_battery").checked;
  if ($("cfg_sell_from_battery")) $("cfg_sell_from_battery").checked = on;
  sellFromCfg = on;
  await call("/api/v1/config", { "policy.optimizer.sell_from_battery": on });
  if (CFG && CFG.policy && CFG.policy.optimizer) CFG.policy.optimizer.sell_from_battery = on;
  previewPlan = null;
  refreshPlanView();
});
$("switch-role-all").addEventListener("click", async () => {
  const target = ROLE === "bridge" ? "driver" : "bridge";
  if (!confirm("Hand the box to the " + target + " role? The vendor app is parked for the driver role; the page reloads on the same address.")) return;
  msg("role-msg", "switching…");
  const r = await call("/api/v1/role", { role: target });
  const j = r.j || {};
  msg("role-msg", r.ok && j.ok ? "starting " + j.unit : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  if (r.ok && j.ok) setTimeout(() => location.reload(), 6000);
});
$("restart-service").addEventListener("click", async () => {
  if (!confirm("Restart this service (the bridge stops for a few seconds)?")) return;
  await call("/api/v1/restart", { target: "bridge" });
  msg("sys-msg", "restarting…");
  setTimeout(() => location.reload(), 5000);
});
$("save-config").addEventListener("click", async () => {
  const body = {};
  document.querySelectorAll("#config input").forEach((i) => {
    const k = i.id.slice(4);
    body[k] = /^\d+$/.test(i.value) ? +i.value : i.value;
  });
  const r = await call("/api/v1/config", body);
  const j = r.j || {};
  msg("cfg-msg2", r.ok ? "saved" + (j.rejected && j.rejected.length ? " (rejected: " + j.rejected.join(", ") + ")" : "") : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
});
$("save-pw").addEventListener("click", async () => {
  const r = await call("/api/v1/password", { current: $("pw-cur").value, new: $("pw-new").value });
  const j = r.j || {};
  msg("pw-msg", r.ok ? "password changed" : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
  $("pw-cur").value = ""; $("pw-new").value = "";
});
$("log-refresh").addEventListener("click", loadLogs);
$("logq").addEventListener("keydown", (e) => { if (e.key === "Enter") loadLogs(); });

wireBridgeSettings();
wireDriverSettings();
wireUsers();
wireTrees();
try { setAdv(localStorage.getItem("emaldo_adv") === "1"); } catch (e) {}
boot();
