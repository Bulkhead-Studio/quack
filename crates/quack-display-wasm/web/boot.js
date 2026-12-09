// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

// Strict-CSP module bootstrapper for Quack's Slint-WASM CompanionWindow.
// Handles single-use Cast TLS bootstrap nonce redemption, 1-tap pairing, live
// `/api/display/snapshot` synchronization, local clock ticks, and automatic
// fallback to `/display/lite` if WebGL2 is unavailable.

import init, {
  start_quack_display,
  tick_clock,
  apply_display_snapshot,
} from "/display/quack_display_wasm.js";

const POLL_MS = 2000;
const PAIR_POLL_MS = 1500;
const PALETTES = ["citrus", "alabaster", "lagoon", "night"];

const $ = (id) => document.getElementById(id);

let slintStarted = false;
let paired = false;
let pairingInFlight = false;
let pollTimer = null;
let pairPollTimer = null;
let use24h = true;

function isQuietHoursLocal() {
  const h = new Date().getHours();
  return h >= 20 || h < 9;
}

function initialPalette() {
  const params = new URLSearchParams(location.search);
  const req = params.get("palette");
  if (req && PALETTES.includes(req)) return req;
  return isQuietHoursLocal() ? "night" : "citrus";
}

function pushClockTick() {
  if (!slintStarted) return;
  const now = new Date();
  let h = now.getHours();
  if (!use24h) {
    h = h % 12 || 12;
  }
  const hh = String(h).padStart(2, "0");
  const mm = String(now.getMinutes()).padStart(2, "0");
  const clockStr = `${hh}:${mm}`;
  const dateStr = now
    .toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long" })
    .toLowerCase();
  try {
    tick_clock(hh, mm, clockStr, dateStr);
  } catch (_) {}
}

async function redeemBootstrapFragment() {
  const rawHash = location.hash || "";
  const match = rawHash.match(/(?:^#|&)bootstrap=([A-Za-z0-9_-]{16,128})/);
  if (!match) return false;
  const nonce = match[1];
  try {
    history.replaceState(null, "", location.pathname + location.search);
  } catch (_) {}
  try {
    const res = await fetch("/api/display/redeem", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ nonce }),
    });
    return res.ok;
  } catch (_) {
    return false;
  }
}

async function fetchSnapshot() {
  if (!slintStarted) return;
  try {
    const res = await fetch("/api/display/snapshot", { credentials: "same-origin" });
    if (res.status === 401) {
      paired = false;
      showPairingOverlay("Tap below to pair this display with Quack.");
      return;
    }
    if (!res.ok) return;
    const text = await res.text();
    const parsed = JSON.parse(text);
    if (typeof parsed.clock_24h === "boolean") {
      use24h = parsed.clock_24h;
    }
    paired = true;
    hideBootOverlay();
    apply_display_snapshot(text);
    pushClockTick();
  } catch (_) {}
}

async function invokeTool(tool, args) {
  try {
    const res = await fetch("/api/tool", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ tool, args: args || {} }),
    });
    if (res.status === 401) {
      paired = false;
      showPairingOverlay("Session expired — tap to pair again.");
      return;
    }
    if (res.ok) {
      void fetchSnapshot();
    }
  } catch (_) {}
}

window.__quackAction = (kind, rawPayload) => {
  let payload = {};
  try {
    payload = rawPayload ? JSON.parse(rawPayload) : {};
  } catch (_) {}
  if (kind === "tool" && payload.tool) {
    void invokeTool(payload.tool, payload.args || {});
  } else if (kind === "app_opened" || kind === "refresh_weather" || kind === "companion_open") {
    void fetchSnapshot();
  } else if (kind === "companion_approve" && payload.request_id) {
    void fetch("/api/display/pair-decision", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ request_id: payload.request_id, approve: true }),
    }).then(() => fetchSnapshot());
  } else if (kind === "companion_deny" && payload.request_id) {
    void fetch("/api/display/pair-decision", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ request_id: payload.request_id, approve: false }),
    }).then(() => fetchSnapshot());
  }
};

function hideBootOverlay() {
  const ov = $("boot-overlay");
  if (ov) ov.classList.add("hidden");
}

function showPairingOverlay(msg) {
  const ov = $("boot-overlay");
  if (ov) ov.classList.remove("hidden");
  if ($("boot-status")) $("boot-status").textContent = msg;
  if ($("boot-pair-btn")) $("boot-pair-btn").classList.remove("hidden");
  if ($("boot-lite-link")) $("boot-lite-link").classList.remove("hidden");
}

async function startTapPairing() {
  if (pairingInFlight) return;
  pairingInFlight = true;
  const btn = $("boot-pair-btn");
  const codeEl = $("boot-pair-code");
  try {
    const res = await fetch("/api/pair/request", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ device_name: "Nest Hub Display", client_kind: "web" }),
    });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const req = await res.json();
    const code = String(req.verification_code || "");
    const formatted = code.length === 6 ? `${code.slice(0, 3)} ${code.slice(3)}` : code;
    if (codeEl) {
      codeEl.textContent = formatted;
      codeEl.classList.remove("hidden");
    }
    if (btn) btn.textContent = "Waiting for approval…";
    clearInterval(pairPollTimer);
    pairPollTimer = setInterval(async () => {
      try {
        const pollRes = await fetch(
          `/api/pair/status?id=${encodeURIComponent(req.request_id)}&poll=${encodeURIComponent(req.poll_token)}`,
          { credentials: "same-origin" }
        );
        if (pollRes.status === 401 || pollRes.status === 403 || pollRes.status === 410 || pollRes.status === 429) {
          clearInterval(pairPollTimer);
          pairingInFlight = false;
          if (btn) btn.textContent = "Pair This Display";
          if (codeEl) codeEl.classList.add("hidden");
          showPairingOverlay("Pairing ended. Tap to try again.");
          return;
        }
        if (!pollRes.ok) return;
        const st = await pollRes.json();
        if (st.status === "approved") {
          clearInterval(pairPollTimer);
          pairingInFlight = false;
          paired = true;
          hideBootOverlay();
          void fetchSnapshot();
        } else if (st.status === "denied" || st.status === "expired") {
          clearInterval(pairPollTimer);
          pairingInFlight = false;
          if (btn) btn.textContent = "Pair This Display";
          if (codeEl) codeEl.classList.add("hidden");
          showPairingOverlay(`Pairing ${st.status}. Tap to try again.`);
        }
      } catch (_) {}
    }, PAIR_POLL_MS);
  } catch (_) {
    pairingInFlight = false;
    showPairingOverlay("Could not start pairing. Tap to retry.");
  }
}

function hasWebGl2() {
  try {
    const testCanvas = document.createElement("canvas");
    const gl = testCanvas.getContext("webgl2");
    return Boolean(gl);
  } catch (_) {
    return false;
  }
}

async function boot() {
  // Always redeem any Cast TLS single-use bootstrap nonce BEFORE checking WebGL2 or mode=lite
  // so non-WebGL2 fallback displays inherit the HttpOnly session cookie too.
  await redeemBootstrapFragment();

  const params = new URLSearchParams(location.search);
  if (params.get("mode") === "lite" || !hasWebGl2()) {
    location.replace("/display/lite" + location.search);
    return;
  }

  const pairBtn = $("boot-pair-btn");
  if (pairBtn) {
    pairBtn.addEventListener("pointerdown", (ev) => {
      ev.preventDefault();
      void startTapPairing();
    });
  }

  try {
    await init({ module_or_path: "/display/quack_display_wasm_bg.wasm" });
    slintStarted = true;
    try {
      start_quack_display(initialPalette());
    } catch (e) {
      // winit uses a JS exception sentinel to exit main() while keeping the browser event loop alive.
      const msg = String(e || "");
      if (!msg.includes("Using exceptions for control flow")) {
        throw e;
      }
    }
    pushClockTick();
    setInterval(pushClockTick, 1000);

    // Check pairing & hydrate immediately.
    await fetchSnapshot();
    clearInterval(pollTimer);
    pollTimer = setInterval(() => {
      if (paired) void fetchSnapshot();
    }, POLL_MS);

    // Expose a minimal zero-PII diagnostic hook for automated QA verification.
    window.__quackDisplayStatus = () => ({
      engine: "slint-wasm-webgl2",
      slintStarted,
      paired,
      viewport: [window.innerWidth, window.innerHeight],
    });
  } catch (err) {
    const msg = String(err || "WebGL2 init failed");
    if ($("boot-status")) $("boot-status").textContent = `Display fallback: ${msg}`;
    if ($("boot-lite-link")) $("boot-lite-link").classList.remove("hidden");
  }
}

void boot();
