// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

// Quack Satellite Display controller for 1024x600 touch Cast displays (Fuchsia Chrome 152).
// Uses Pointer Events (Fuchsia WebEngine exposes maxTouchPoints=2 with ontouchstart=false).

(function () {
  "use strict";

  const POLL_MS = 2500;
  const PAIR_POLL_MS = 1500;
  const PALETTES = ["citrus", "alabaster", "lagoon", "night"];
  const STORAGE_PALETTE = "quack_display_palette";

  const st = {
    paired: false,
    demo: false,
    paletteOverride: null,
    pollTimer: null,
    pairPollTimer: null,
    snapshot: null,
    inflight: null,
  };

  const $ = (id) => document.getElementById(id);

  function toast(msg) {
    const el = $("toast");
    if (!el) return;
    el.textContent = String(msg || "");
    el.classList.remove("hidden");
    clearTimeout(toast._t);
    toast._t = setTimeout(() => el.classList.add("hidden"), 2600);
  }

  function applyPalette(raw) {
    const key = PALETTES.includes(raw) ? raw : "citrus";
    document.documentElement.setAttribute("data-palette", key);
    document.querySelectorAll("[data-palette-pick]").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.palettePick === key);
    });
    const nightBtn = $("btn-night-toggle");
    if (nightBtn) {
      nightBtn.textContent = key === "night" ? "Day" : "Night";
    }
  }

  function bindTap(el, handler) {
    if (!el) return;
    let down = false;
    el.addEventListener("pointerdown", () => {
      down = true;
      el.classList.add("pressed");
    });
    const clear = () => {
      down = false;
      el.classList.remove("pressed");
    };
    el.addEventListener("pointercancel", clear);
    el.addEventListener("pointerleave", clear);
    el.addEventListener("pointerup", (ev) => {
      if (!down) return;
      clear();
      ev.preventDefault();
      handler(ev);
    });
    el.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter" || ev.key === " ") {
        ev.preventDefault();
        handler(ev);
      }
    });
  }

  function updateClock() {
    const now = new Date();
    const hh = String(now.getHours()).padStart(2, "0");
    const mm = String(now.getMinutes()).padStart(2, "0");
    if ($("clock-hh")) $("clock-hh").textContent = hh;
    if ($("clock-mm")) $("clock-mm").textContent = mm;
    if ($("saver-clock")) $("saver-clock").textContent = `${hh}:${mm}`;
    if ($("clock-date")) {
      $("clock-date").textContent = now.toLocaleDateString(undefined, {
        weekday: "long",
        month: "short",
        day: "numeric",
      });
    }
  }

  async function apiJson(method, path, body) {
    const opts = {
      method,
      credentials: "same-origin",
      headers: {},
    };
    if (body !== undefined) {
      opts.headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(body);
    }
    const res = await fetch(path, opts);
    const text = await res.text();
    let parsed = {};
    try {
      parsed = text ? JSON.parse(text) : {};
    } catch (_) {
      parsed = { raw: text };
    }
    if (!res.ok) {
      const err = new Error(parsed.error || `HTTP ${res.status}`);
      err.status = res.status;
      throw err;
    }
    return parsed;
  }

  async function invokeTool(tool, args) {
    if (st.demo) {
      toast(`${tool} (preview)`);
      return null;
    }
    try {
      const res = await apiJson("POST", "/api/tool", { tool, args: args || {} });
      void refreshState();
      return res;
    } catch (err) {
      if (err.status === 401) {
        enterPairing("Session expired — tap to pair again.");
      } else {
        toast(err.message || "Action failed");
      }
      return null;
    }
  }

  function formatDuration(secs) {
    const total = Math.max(0, Math.floor(Number(secs) || 0));
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = total % 60;
    if (h > 0) return `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
    return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
  }

  function renderTimers(timersObj) {
    const list = $("timers-list");
    if (!list) return;
    const rows = Array.isArray(timersObj)
      ? timersObj
      : Array.isArray(timersObj && timersObj.timers)
      ? timersObj.timers
      : [];
    list.innerHTML = "";
    if (rows.length === 0) {
      const hint = document.createElement("div");
      hint.className = "empty-hint";
      hint.textContent = "No active timers · tap a quick preset above";
      list.appendChild(hint);
      return;
    }
    rows.slice(0, 2).forEach((t) => {
      const row = document.createElement("div");
      row.className = "timer-row";
      const label = document.createElement("span");
      label.className = "timer-label";
      label.textContent = t.label || "Timer";
      const left = document.createElement("span");
      left.className = "timer-left";
      left.textContent = formatDuration(t.remaining_secs ?? t.remaining ?? 0);
      const btns = document.createElement("div");
      btns.className = "timer-btns";

      const plus = document.createElement("button");
      plus.className = "mini-btn";
      plus.type = "button";
      plus.textContent = "+1m";
      bindTap(plus, () => invokeTool("timer.add_secs", { id: t.id, seconds: 60 }));

      const cancel = document.createElement("button");
      cancel.className = "mini-btn";
      cancel.type = "button";
      cancel.textContent = "Stop";
      bindTap(cancel, () => invokeTool("timer.cancel", { id: t.id }));

      btns.appendChild(plus);
      btns.appendChild(cancel);
      row.appendChild(label);
      row.appendChild(left);
      row.appendChild(btns);
      list.appendChild(row);
    });
  }

  function renderMusic(music) {
    const m = music || {};
    const np = m.now_playing || m.track || m.current_track || null;
    const playing = Boolean(
      (np && np.playing) || m.playing || m.state === "playing"
    );
    const titleEl = $("music-title");
    const artistEl = $("music-artist");
    const provEl = $("music-provider");
    const toggleBtn = $("btn-music-toggle");
    if (np && (np.title || np.name)) {
      if (titleEl) titleEl.textContent = np.title || np.name;
      if (artistEl) artistEl.textContent = np.artist || np.channel || "";
      if (provEl) provEl.textContent = playing ? "Playing" : "Paused";
    } else {
      if (titleEl) titleEl.textContent = "Nothing playing";
      if (artistEl) artistEl.textContent = "Ask Quack to play music or start a sound";
      if (provEl) provEl.textContent = "Idle";
    }
    if (toggleBtn) toggleBtn.textContent = playing ? "Pause" : "Play";
  }

  function renderFamily(family) {
    const body = $("family-body");
    const badge = $("family-count");
    if (!body) return;
    const notes = Array.isArray(family && family.notes) ? family.notes : [];
    const upcoming = Array.isArray(family && family.upcoming) ? family.upcoming : [];
    const total = notes.length + upcoming.length;
    if (badge) badge.textContent = total > 0 ? `${total} active` : "Local";
    body.innerHTML = "";
    if (total === 0) {
      const hint = document.createElement("div");
      hint.className = "empty-hint";
      hint.textContent = "No upcoming events or notes";
      body.appendChild(hint);
      return;
    }
    notes.slice(0, 1).forEach((n) => {
      const row = document.createElement("div");
      row.className = "family-row";
      const t = document.createElement("span");
      t.className = "family-title";
      t.textContent = n.text || n.message || "Note";
      const m = document.createElement("span");
      m.className = "family-meta";
      m.textContent = n.from_name || n.from || "Note";
      row.appendChild(t);
      row.appendChild(m);
      body.appendChild(row);
    });
    upcoming.slice(0, 2 - notes.slice(0, 1).length).forEach((ev) => {
      const inner = ev && ev.event ? ev.event : ev;
      const row = document.createElement("div");
      row.className = "family-row";
      const t = document.createElement("span");
      t.className = "family-title";
      t.textContent = (inner && (inner.title || inner.summary)) || "Event";
      const m = document.createElement("span");
      m.className = "family-meta";
      m.textContent = (ev && ev.when_label) || (inner && (inner.date || inner.when)) || "";
      row.appendChild(t);
      row.appendChild(m);
      body.appendChild(row);
    });
  }

  function renderSnapshot(snap) {
    st.snapshot = snap;
    if ($("live-dot")) $("live-dot").classList.remove("stale");
    const unitName = (snap.unit && snap.unit.name) || "Quack";
    if ($("unit-name")) $("unit-name").textContent = unitName;

    const rawFocus = String((snap.focus && snap.focus.mode) || "off").toLowerCase();
    const focusMode = rawFocus === "quiet" || rawFocus === "dnd" ? "do_not_disturb" : rawFocus;
    document.querySelectorAll("[data-focus]").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.focus === focusMode);
    });
    const focusChip = $("focus-chip");
    if (focusChip) {
      focusChip.classList.toggle("hidden", focusMode === "off");
      focusChip.textContent = focusMode === "sleep" ? "Sleep" : "Quiet";
    }

    const nestedSettings = (snap.settings && snap.settings.settings) || snap.settings || {};
    const serverPalette =
      focusMode === "sleep"
        ? "night"
        : String(nestedSettings.accent || nestedSettings.palette || nestedSettings.theme || "citrus").toLowerCase();
    applyPalette(st.paletteOverride || serverPalette);

    const statusEl = $("clock-status");
    if (statusEl) {
      statusEl.textContent =
        focusMode === "sleep"
          ? "Sleep · 0 dB"
          : focusMode === "do_not_disturb"
          ? "Quiet mode"
          : "Synced";
    }

    renderTimers(snap.timers);
    renderMusic(snap.music);
    renderFamily(snap.family);
  }

  async function refreshState() {
    if (!st.paired || st.demo) return;
    if (st.inflight) st.inflight.abort();
    const ctrl = new AbortController();
    st.inflight = ctrl;
    try {
      const res = await fetch("/api/state", {
        credentials: "same-origin",
        signal: ctrl.signal,
      });
      if (res.status === 401) {
        enterPairing("Session expired — tap to pair again.");
        return;
      }
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const snap = await res.json();
      renderSnapshot(snap);
    } catch (err) {
      if (err && err.name === "AbortError") return;
      if ($("live-dot")) $("live-dot").classList.add("stale");
      if ($("clock-status")) $("clock-status").textContent = "Reconnecting…";
    }
  }

  function enterPairedShell() {
    st.paired = true;
    clearInterval(st.pairPollTimer);
    if ($("pair-screen")) $("pair-screen").classList.add("hidden");
    if ($("bento-shell")) $("bento-shell").classList.remove("hidden");
    clearInterval(st.pollTimer);
    if (!st.demo) {
      void refreshState();
      st.pollTimer = setInterval(refreshState, POLL_MS);
    }
  }

  function enterPairing(msg) {
    st.paired = false;
    clearInterval(st.pollTimer);
    if ($("bento-shell")) $("bento-shell").classList.add("hidden");
    if ($("pair-screen")) $("pair-screen").classList.remove("hidden");
    if (msg && $("pair-copy")) $("pair-copy").textContent = msg;
  }

  async function startPairingFlow() {
    const errEl = $("pair-error");
    if (errEl) errEl.classList.add("hidden");
    try {
      const req = await apiJson("POST", "/api/pair/request", {
        device_name: "Satellite Display",
        client_kind: "web",
      });
      const code = String(req.verification_code || "");
      const formatted = code.length === 6 ? `${code.slice(0, 3)} ${code.slice(3)}` : code;
      if ($("pair-code-digits")) $("pair-code-digits").textContent = formatted;
      if ($("pair-code-box")) $("pair-code-box").classList.remove("hidden");
      if ($("btn-pair-start")) $("btn-pair-start").textContent = "Waiting for Approval…";

      clearInterval(st.pairPollTimer);
      st.pairPollTimer = setInterval(async () => {
        try {
          const pollUrl = `/api/pair/status?id=${encodeURIComponent(req.request_id)}&poll=${encodeURIComponent(req.poll_token)}`;
          const status = await apiJson("GET", pollUrl);
          if (status.status === "approved") {
            clearInterval(st.pairPollTimer);
            enterPairedShell();
          } else if (status.status === "denied" || status.status === "expired") {
            clearInterval(st.pairPollTimer);
            if ($("btn-pair-start")) $("btn-pair-start").textContent = "Pair This Display";
            if ($("pair-code-box")) $("pair-code-box").classList.add("hidden");
            if (errEl) {
              errEl.textContent = `Pairing ${status.status}. Tap to try again.`;
              errEl.classList.remove("hidden");
            }
          }
        } catch (err) {
          if (err && (err.status === 401 || err.status === 403 || err.status === 410 || err.status === 429)) {
            clearInterval(st.pairPollTimer);
            if ($("btn-pair-start")) $("btn-pair-start").textContent = "Pair This Display";
            if ($("pair-code-box")) $("pair-code-box").classList.add("hidden");
            if (errEl) {
              errEl.textContent =
                err.status === 403
                  ? "Pairing denied on display. Tap to try again."
                  : err.status === 429
                  ? "Too many pairing attempts. Wait a moment and try again."
                  : "Pairing request expired. Tap to try again.";
              errEl.classList.remove("hidden");
            }
          }
        }
      }, PAIR_POLL_MS);
    } catch (err) {
      if (errEl) {
        errEl.textContent = err.message || "Could not start pairing.";
        errEl.classList.remove("hidden");
      }
    }
  }

  function wireControls() {
    bindTap($("btn-pair-start"), () => void startPairingFlow());
    bindTap($("btn-pair-demo"), () => {
      st.demo = true;
      enterPairedShell();
      renderSnapshot({
        unit: { name: "Quack Kitchen" },
        settings: { palette: st.paletteOverride || "citrus" },
        focus: { mode: "off" },
        timers: { timers: [{ id: "demo-1", label: "Pasta", remaining_secs: 462 }] },
        music: { playing: false, track: { title: "Morning Jazz", artist: "Kitchen Queue" } },
        family: {
          notes: [{ from: "Home", text: "Milk & coffee beans on list" }],
          upcoming: [{ title: "Dinner prep", date: "18:30" }],
        },
      });
    });

    bindTap($("btn-night-toggle"), () => {
      const cur = document.documentElement.getAttribute("data-palette");
      const next = cur === "night" ? "citrus" : "night";
      st.paletteOverride = next;
      try { localStorage.setItem(STORAGE_PALETTE, next); } catch (_) {}
      applyPalette(next);
    });

    document.querySelectorAll("[data-timer-secs]").forEach((btn) => {
      bindTap(btn, () => {
        const secs = Number(btn.dataset.timerSecs || "300");
        const mins = Math.round(secs / 60);
        void invokeTool("timer.set", { duration_secs: secs, label: `${mins} min` });
        toast(`Timer set: ${mins} min`);
      });
    });

    document.querySelectorAll("[data-music-action]").forEach((btn) => {
      bindTap(btn, () => {
        const action = btn.dataset.musicAction;
        void invokeTool("music.control", { action });
      });
    });

    document.querySelectorAll("[data-sound-query]").forEach((btn) => {
      bindTap(btn, () => {
        const subject = btn.dataset.soundQuery;
        void invokeTool("sounds.play", { subject });
        if ($("btn-sounds-stop")) $("btn-sounds-stop").classList.remove("hidden");
        toast(`Sound: ${subject}`);
      });
    });

    bindTap($("btn-sounds-stop"), () => {
      void invokeTool("sounds.close", {});
      if ($("btn-sounds-stop")) $("btn-sounds-stop").classList.add("hidden");
    });

    document.querySelectorAll("[data-focus]").forEach((btn) => {
      bindTap(btn, () => {
        const mode = btn.dataset.focus;
        void invokeTool("focus.set", { mode });
      });
    });

    document.querySelectorAll("[data-palette-pick]").forEach((btn) => {
      bindTap(btn, () => {
        const p = btn.dataset.palettePick;
        st.paletteOverride = p;
        try { localStorage.setItem(STORAGE_PALETTE, p); } catch (_) {}
        applyPalette(p);
      });
    });

    bindTap($("btn-saver"), () => {
      void invokeTool("screensaver.start", {});
      if ($("saver-overlay")) $("saver-overlay").classList.remove("hidden");
    });

    bindTap($("saver-overlay"), () => {
      if ($("saver-overlay")) $("saver-overlay").classList.add("hidden");
      void invokeTool("screensaver.stop", {});
    });
  }

  async function boot() {
    const params = new URLSearchParams(location.search);
    const reqPalette = params.get("palette");
    try {
      const saved = localStorage.getItem(STORAGE_PALETTE);
      if (reqPalette && PALETTES.includes(reqPalette)) {
        st.paletteOverride = reqPalette;
      } else if (saved && PALETTES.includes(saved)) {
        st.paletteOverride = saved;
      }
    } catch (_) {}
    applyPalette(st.paletteOverride || "citrus");

    updateClock();
    setInterval(updateClock, 1000);
    wireControls();

    if (params.get("preview") === "1") {
      st.demo = true;
      enterPairedShell();
      renderSnapshot({
        unit: { name: "Quack Kitchen" },
        settings: { palette: st.paletteOverride || "citrus" },
        focus: { mode: st.paletteOverride === "night" ? "sleep" : "off" },
        timers: { timers: [{ id: "demo-1", label: "Pasta", remaining_secs: 462 }] },
        music: { playing: true, track: { title: "Lo-Fi Kitchen", artist: "Quack Radio" } },
        family: {
          notes: [{ from: "Family", text: "Groceries delivered at 18:00" }],
          upcoming: [{ title: "Dinner", date: "19:00" }],
        },
      });
      return;
    }

    try {
      const info = await apiJson("GET", "/api/info");
      if (info && info.name && $("pair-unit-title")) {
        $("pair-unit-title").textContent = info.name;
      }
    } catch (_) {}

    try {
      const snap = await apiJson("GET", "/api/state");
      enterPairedShell();
      renderSnapshot(snap);
    } catch (_) {
      enterPairing();
    }
  }

  document.addEventListener("DOMContentLoaded", () => {
    void boot();
  });
})();
