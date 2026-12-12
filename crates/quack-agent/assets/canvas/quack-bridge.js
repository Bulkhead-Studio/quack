/* SPDX-License-Identifier: MIT */
/* SPDX-FileCopyrightText: 2026 Guy Dahan */

(function () {
  if (window.quack && window.quack.__initialized) return;

  var listeners = [];
  var queuedCommands = [];
  var healthReported = false;
  var fatalReported = false;
  var outboxLog = [];

  function hasWpeBridge() {
    return !!(
      window.webkit &&
      window.webkit.messageHandlers &&
      window.webkit.messageHandlers.quack &&
      typeof window.webkit.messageHandlers.quack.postMessage === "function"
    );
  }

  function postToHost(envelope) {
    outboxLog.push(envelope);
    if (outboxLog.length > 64) outboxLog.shift();
    if (hasWpeBridge()) {
      try {
        window.webkit.messageHandlers.quack.postMessage(JSON.stringify(envelope));
      } catch (_err) {
        // Ignore bridge post errors inside sandbox.
      }
    } else {
      try {
        window.dispatchEvent(new CustomEvent("quack:outbox", { detail: envelope }));
      } catch (_err) {
        // Ignore standalone dispatch errors.
      }
    }
  }

  function computeViewport(w, h, orient) {
    var width = Number(w || window.innerWidth || 1280);
    var height = Number(h || window.innerHeight || 800);
    var orientation = orient || (height > width ? "portrait" : "landscape");
    return { width: width, height: height, orientation: orientation };
  }

  function applyViewport(vp) {
    api.viewport = vp;
    if (document.documentElement) {
      document.documentElement.dataset.orientation = vp.orientation;
    }
    try {
      window.dispatchEvent(new CustomEvent("quack:viewport", { detail: vp }));
    } catch (_err) {}
  }

  function playStandaloneTone(cue) {
    if (hasWpeBridge()) return;
    var Ctx = window.AudioContext || window.webkitAudioContext;
    if (!Ctx) return;
    try {
      var ctx = playStandaloneTone._ctx || (playStandaloneTone._ctx = new Ctx());
      var osc = ctx.createOscillator();
      var gain = ctx.createGain();
      var freq = cue === "correct" || cue === "cheer" || cue === "win" ? 660
        : cue === "wrong" ? 220
        : cue === "flip" || cue === "whoosh" ? 440
        : 520;
      osc.type = "sine";
      osc.frequency.value = freq;
      gain.gain.setValueAtTime(0.06, ctx.currentTime);
      gain.gain.exponentialRampToValueAtTime(0.001, ctx.currentTime + 0.14);
      osc.connect(gain);
      gain.connect(ctx.destination);
      osc.start();
      osc.stop(ctx.currentTime + 0.15);
    } catch (_err) {}
  }

  var api = {
    __initialized: true,
    viewport: computeViewport(),
    _log: outboxLog,

    onCommand: function (fn) {
      if (typeof fn !== "function") return function () {};
      listeners.push(fn);
      while (queuedCommands.length > 0) {
        var pending = queuedCommands.shift();
        try {
          fn(pending);
        } catch (err) {
          reportFatal("command_handler_error: " + String(err && err.message ? err.message : err));
        }
      }
      return function () {
        var idx = listeners.indexOf(fn);
        if (idx >= 0) listeners.splice(idx, 1);
      };
    },

    _dispatchCommand: function (msg) {
      var parsed = msg;
      if (typeof msg === "string") {
        try {
          parsed = JSON.parse(msg);
        } catch (_err) {
          parsed = { command: msg, args: {} };
        }
      }
      if (!parsed || typeof parsed !== "object") return;
      if (parsed.command === "palette") {
        api._setTheme(parsed.args && parsed.args.name);
        return;
      }
      if (listeners.length === 0) {
        if (queuedCommands.length >= 16) queuedCommands.shift();
        queuedCommands.push(parsed);
        return;
      }
      for (var i = 0; i < listeners.length; i++) {
        try {
          listeners[i](parsed);
        } catch (err) {
          reportFatal("command_error: " + String(err && err.message ? err.message : err));
        }
      }
    },

    _setViewport: function (w, h, orientation) {
      applyViewport(computeViewport(w, h, orientation));
    },

    _setTheme: function (name) {
      if (["citrus", "lagoon", "alabaster", "night"].includes(name)) {
        document.documentElement.dataset.palette = name;
      }
    },

    // The host validates the installed document, live session, revision and action.
    invoke: function (action, args) {
      api.emit("state", {board_action: action, session_id: args.session_id,
        round_id: args.round_id, value: args.value || ""});
    },

    emit: function (mode, payload) {
      var normalizedMode = mode === "prompt" ? "prompt" : "state";
      var body = payload && typeof payload === "object" ? payload : { value: payload };
      var roundId = typeof body.round_id === "number" ? body.round_id : undefined;
      var text = typeof body.text === "string" ? body.text : "";
      postToHost({
        kind: normalizedMode,
        round_id: roundId,
        text: text,
        payload: body,
        ts: Date.now()
      });
    },

    sfx: function (cue) {
      if (typeof cue !== "string") return;
      var trimmed = cue.trim();
      if (!trimmed) return;
      postToHost({
        kind: "sfx",
        cue: trimmed,
        ts: Date.now()
      });
      playStandaloneTone(trimmed);
    }
  };

  function reportFatal(reason) {
    if (fatalReported) return;
    fatalReported = true;
    healthReported = true;
    postToHost({
      kind: "health",
      ok: false,
      error: String(reason || "runtime_error").slice(0, 240),
      ts: Date.now()
    });
  }

  function hasNonEmptyPaint() {
    if (!document.body) return false;
    var text = (document.body.innerText || "").trim();
    if (text.length > 0) return true;
    var media = document.body.querySelectorAll("img, svg, canvas, button");
    for (var i = 0; i < media.length; i++) {
      var r = media[i].getBoundingClientRect();
      if (r.width > 4 && r.height > 4) return true;
    }
    return false;
  }

  function onScreen(el) {
    const r = el.getBoundingClientRect();
    const style = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && r.bottom > 0 && r.right > 0 &&
      r.top < innerHeight && r.left < innerWidth && style.visibility === "visible" &&
      style.opacity !== "0" && !el.closest('[aria-hidden="true"], [hidden], [data-private]');
  }

  function watchCreative() {
    let last = "", pending = false;
    function publish() {
      pending = false;
      const labels = [];
      const selector = "h1,h2,h3,button,output,[data-quack-state],input[type=checkbox],input[type=radio],[role=button]";
      for (const el of Array.from(document.querySelectorAll(selector)).slice(0, 80)) {
        if (!onScreen(el) || el.closest("[contenteditable],form") || el.querySelector("input,textarea,[data-private]")) continue;
        let label = el.getAttribute("aria-label") || el.innerText || "";
        if (el.matches("input")) label = (el.labels?.[0]?.innerText || label) + (el.checked ? " ✓" : " □");
        if (el.getAttribute("aria-pressed") === "true") label += " ✓";
        if (label.trim()) labels.push(label.trim().slice(0, 72));
        if (labels.length >= 12) break;
      }
      const visible = labels.join(" · ").replace(/\s+/g," ").slice(0, 480);
      if (visible !== last) { last = visible; api.emit("state", {visible}); }
    }
    function schedule() { if (!pending) { pending = true; setTimeout(publish, 180); } }
    new MutationObserver(schedule).observe(document.body, {childList:true,subtree:true,
      characterData:true,attributes:true,attributeFilter:["aria-pressed","aria-label","checked","hidden","class","data-quack-state"]});
    document.addEventListener("change", schedule);
    document.addEventListener("scroll", schedule, true);
    window.addEventListener("resize", schedule);
    schedule();
  }

  function scheduleHealthCheck() {
    const creative = document.body && document.body.hasAttribute("data-creative");
    if (creative) watchCreative();
    setTimeout(function () {
      if (healthReported) return;
      healthReported = true;
      var problem = hasNonEmptyPaint() ? null : "empty_paint";
      if (creative && !problem) {
        const body = document.body;
        if (body.scrollWidth > innerWidth + 2 || (body.scrollHeight > innerHeight + 2 &&
            getComputedStyle(body).overflowY === "hidden")) problem = "clipped_layout";
        const nodes = Array.from(body.querySelectorAll("h1,h2,p,button,label,svg,canvas")).slice(0,80);
        if (nodes.length && !nodes.some(onScreen)) problem = "no_visible_content";
        if (nodes.some(el => onScreen(el) && el.innerText?.trim() &&
            parseFloat(getComputedStyle(el).fontSize) < 16)) problem = "tiny_text";
      }
      var ok = !problem;
      postToHost({
        kind: "health",
        ok: ok,
        error: problem,
        ts: Date.now()
      });
    }, 1500);
  }

  window.addEventListener("error", function (ev) {
    reportFatal(ev && ev.message ? ev.message : "window.onerror");
  });

  window.addEventListener("unhandledrejection", function (ev) {
    var reason = ev && ev.reason ? (ev.reason.message || String(ev.reason)) : "unhandledrejection";
    reportFatal(reason);
  });

  window.addEventListener("resize", function () {
    applyViewport(computeViewport());
  });

  Object.defineProperty(window, "quack", {value:api, writable:false, configurable:false});
  applyViewport(computeViewport());

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", scheduleHealthCheck, { once: true });
  } else {
    scheduleHealthCheck();
  }
})();
