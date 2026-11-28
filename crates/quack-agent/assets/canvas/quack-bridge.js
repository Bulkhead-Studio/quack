/* SPDX-License-Identifier: GPL-3.0-or-later */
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
      if (listeners.length === 0) {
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

    emit: function (mode, payload) {
      var normalizedMode = mode === "prompt" ? "prompt" : "state";
      var body = payload && typeof payload === "object" ? payload : { value: payload };
      var roundId = typeof body.round_id === "number" ? body.round_id : undefined;
      var text = typeof body.text === "string" ? body.text : "";
      postToHost({
        kind: "event",
        mode: normalizedMode,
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

  function scheduleHealthCheck() {
    setTimeout(function () {
      if (healthReported) return;
      healthReported = true;
      var ok = hasNonEmptyPaint();
      postToHost({
        kind: "health",
        ok: ok,
        error: ok ? null : "empty_paint",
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

  window.quack = api;
  applyViewport(computeViewport());

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", scheduleHealthCheck, { once: true });
  } else {
    scheduleHealthCheck();
  }
})();
