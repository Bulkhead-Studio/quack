// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

/**
 * Option 1B Cutout Rig v1 HTML5 <canvas> player (`QuackRigPlayer`).
 *
 * Implements the exact same `rig.json` v1 schema, hierarchical 2D affine bone
 * transforms, slot overrides, blinking, 0.18s clip crossfading, audio-reactive
 * channels, and procedural FX (`gold_note`, `sparkle`, `dot`) as `character::rig`,
 * usable directly with `quack-asset://characters/<id>/rig.json` inside WPE Canvas.
 */
(function (global) {
  "use strict";

  var TAU = Math.PI * 2;
  var CROSSFADE_SECS = 0.18;

  function clamp(v, lo, hi) {
    return v < lo ? lo : v > hi ? hi : v;
  }

  function lerp(a, b, t) {
    return a + (b - a) * t;
  }

  function evalTrack(tr, t, rms) {
    if (!tr) {
      return { rotDeg: 0, dx: 0, dy: 0, sx: 1, sy: 1, alpha: 1 };
    }
    var w1 = TAU * (tr.rot_hz || 0) * t + (tr.rot_phase || 0);
    var w2 = TAU * (tr.rot_hz2 || 0) * t + (tr.rot_phase2 || 0);
    var rotDeg =
      (tr.rot_base || 0) +
      (tr.rot_amp || 0) * Math.sin(w1) +
      (tr.rot_amp2 || 0) * Math.sin(w2) +
      (tr.audio_rot_deg || 0) * rms;

    var wx = TAU * (tr.dx_hz || 0) * t + (tr.dx_phase || 0);
    var dx = (tr.dx_base || 0) + (tr.dx_amp || 0) * Math.sin(wx);

    var wy = TAU * (tr.dy_hz || 0) * t + (tr.dy_phase || 0);
    var dy = (tr.dy_base || 0) + (tr.dy_amp || 0) * Math.sin(wy) + (tr.audio_dy || 0) * rms;

    var ws = TAU * (tr.scale_hz || 0) * t + (tr.scale_phase || 0);
    var sSin = Math.sin(ws);
    var sxBase = tr.scale_x_base !== undefined ? tr.scale_x_base : 1;
    var syBase = tr.scale_y_base !== undefined ? tr.scale_y_base : 1;
    var sx = Math.max(0.01, sxBase + (tr.scale_x_amp || 0) * sSin);
    var sy = Math.max(0.01, syBase + (tr.scale_y_amp || 0) * sSin + (tr.audio_scale_y || 0) * rms);
    var alpha = clamp(tr.alpha !== undefined ? tr.alpha : 1, 0, 1);

    return { rotDeg: rotDeg, dx: dx, dy: dy, sx: sx, sy: sy, alpha: alpha };
  }

  function lerpEval(a, b, t) {
    return {
      rotDeg: lerp(a.rotDeg, b.rotDeg, t),
      dx: lerp(a.dx, b.dx, t),
      dy: lerp(a.dy, b.dy, t),
      sx: lerp(a.sx, b.sx, t),
      sy: lerp(a.sy, b.sy, t),
      alpha: lerp(a.alpha, b.alpha, t),
    };
  }

  function boneLocalMatrix(pivot, ev) {
    var px = pivot[0];
    var py = pivot[1];
    var rad = (ev.rotDeg * Math.PI) / 180;
    var sin = Math.sin(rad);
    var cos = Math.cos(rad);
    var a = cos * ev.sx;
    var c = -sin * ev.sy;
    var b = sin * ev.sx;
    var d = cos * ev.sy;
    return [a, b, c, d, px + ev.dx - (a * px + c * py), py + ev.dy - (b * px + d * py)];
  }

  function mulMat(m1, m2) {
    return [
      m1[0] * m2[0] + m1[2] * m2[1],
      m1[1] * m2[0] + m1[3] * m2[1],
      m1[0] * m2[2] + m1[2] * m2[3],
      m1[1] * m2[2] + m1[3] * m2[3],
      m1[0] * m2[4] + m1[2] * m2[5] + m1[4],
      m1[1] * m2[4] + m1[3] * m2[5] + m1[5],
    ];
  }

  function clipTime(clip, nowSecs, startedAt) {
    if (!clip || clip.fps_cap === 0) return 0;
    var elapsed = Math.max(0, nowSecs - startedAt);
    var dur = clip.duration !== undefined ? clip.duration : 4.0;
    return clip.loop === false ? Math.min(elapsed, dur) : elapsed;
  }

  function resolveBonePart(bone, clip, t) {
    if (clip && clip.fps_cap > 0 && clip.blink && clip.blink.bone === bone.id) {
      var iv = clip.blink.interval_sec;
      var dur = clip.blink.duration_sec;
      if (iv > 0 && dur > 0 && (t % iv) >= (iv - dur)) {
        return clip.blink.part;
      }
    }
    if (bone.slot && clip && clip.slots && Object.prototype.hasOwnProperty.call(clip.slots, bone.slot)) {
      return clip.slots[bone.slot];
    }
    return bone.part || null;
  }

  function topoAndDrawOrder(bones) {
    var byId = Object.create(null);
    var i;
    for (i = 0; i < bones.length; i++) {
      byId[bones[i].id] = i;
    }
    var children = bones.map(function () { return []; });
    var indeg = bones.map(function () { return 0; });
    for (i = 0; i < bones.length; i++) {
      var p = bones[i].parent;
      if (p && Object.prototype.hasOwnProperty.call(byId, p)) {
        var pi = byId[p];
        children[pi].push(i);
        indeg[i]++;
      }
    }
    var q = [];
    for (i = 0; i < bones.length; i++) {
      if (indeg[i] === 0) q.push(i);
    }
    var topo = [];
    while (q.length > 0) {
      var u = q.shift();
      topo.push(u);
      for (var j = 0; j < children[u].length; j++) {
        var v = children[u][j];
        indeg[v]--;
        if (indeg[v] === 0) q.push(v);
      }
    }
    if (topo.length !== bones.length) {
      throw new Error("Bone hierarchy contains a parent cycle");
    }
    var draw = bones.map(function (_, idx) { return idx; });
    draw.sort(function (ia, ib) {
      var za = bones[ia].z || 0;
      var zb = bones[ib].z || 0;
      return za !== zb ? za - zb : ia - ib;
    });
    return { byId: byId, topo: topo, draw: draw };
  }

  function drawGoldNote(ctx, cx, cy, s, color, alpha) {
    ctx.save();
    ctx.globalAlpha *= alpha;
    ctx.fillStyle = color;
    ctx.strokeStyle = color;
    ctx.translate(cx, cy);
    ctx.save();
    ctx.rotate(-0.35);
    ctx.beginPath();
    ctx.ellipse(0, 0, 7.2 * s, 5.2 * s, 0, 0, TAU);
    ctx.fill();
    ctx.restore();
    ctx.lineWidth = Math.max(1, 2.4 * s);
    ctx.lineCap = "round";
    ctx.beginPath();
    ctx.moveTo(5.4 * s, 0);
    ctx.lineTo(5.4 * s, -18 * s);
    ctx.quadraticCurveTo(13 * s, -13 * s, 14.5 * s, -9.5 * s);
    ctx.stroke();
    ctx.restore();
  }

  function drawSparkle(ctx, cx, cy, s, color, alpha) {
    var arm = 14 * s;
    var waist = 2.6 * s;
    ctx.save();
    ctx.globalAlpha *= alpha;
    ctx.fillStyle = color;
    ctx.translate(cx, cy);
    ctx.beginPath();
    ctx.moveTo(0, -arm);
    ctx.lineTo(waist, -waist);
    ctx.lineTo(arm, 0);
    ctx.lineTo(waist, waist);
    ctx.lineTo(0, arm);
    ctx.lineTo(-waist, waist);
    ctx.lineTo(-arm, 0);
    ctx.lineTo(-waist, -waist);
    ctx.closePath();
    ctx.fill();
    ctx.restore();
  }

  function drawDot(ctx, cx, cy, s, color, alpha) {
    var rad = 10 * s;
    ctx.save();
    ctx.globalAlpha *= alpha;
    var grad = ctx.createRadialGradient(cx, cy, 0, cx, cy, rad);
    grad.addColorStop(0, color);
    grad.addColorStop(1, "rgba(0,0,0,0)");
    ctx.fillStyle = grad;
    ctx.beginPath();
    ctx.arc(cx, cy, rad, 0, TAU);
    ctx.fill();
    ctx.restore();
  }

  function validateRigRelPath(label, rel) {
    if (
      !rel ||
      typeof rel !== "string" ||
      rel.indexOf("..") !== -1 ||
      rel.indexOf("\0") !== -1 ||
      rel.indexOf("\r") !== -1 ||
      rel.indexOf("\n") !== -1 ||
      rel.indexOf("\\") !== -1 ||
      rel.charAt(0) === "/"
    ) {
      throw new Error("Unsafe rig path (" + label + "): " + rel);
    }
    if (rel.slice(0, 4) !== "rig/") {
      throw new Error("Rig path (" + label + ') must start with "rig/": ' + rel);
    }
    var lower = rel.toLowerCase();
    if (!lower.endsWith(".webp") && !lower.endsWith(".png")) {
      throw new Error("Rig path (" + label + ") must end with .webp or .png: " + rel);
    }
  }

  function closeStream(stream) {
    if (!stream) return;
    stream.closed = true;
    if (stream.currentFrame && typeof stream.currentFrame.close === "function") {
      try { stream.currentFrame.close(); } catch (_) {}
      stream.currentFrame = null;
    }
    if (stream.decoder && typeof stream.decoder.close === "function") {
      try { stream.decoder.close(); } catch (_) {}
      stream.decoder = null;
    }
  }

  /**
   * @param {HTMLCanvasElement} canvas
   * @param {{ background?: string|null, audioRms?: number }} [options]
   */
  function QuackRigPlayer(canvas, options) {
    this.canvas = canvas;
    this.ctx = canvas.getContext("2d");
    this.options = options || {};
    this.manifest = null;
    this.baseUrl = null;
    this.images = Object.create(null);
    this.clipImages = Object.create(null);
    this.clipStreams = Object.create(null);
    this.order = null;
    this.currentClip = "idle";
    this.startedAt = 0;
    this.prevClip = null;
    this.crossfadeStart = 0;
    this.audioRms = Number(this.options.audioRms || 0);
    this.scale = this.options.scale !== undefined ? clamp(Number(this.options.scale) || 1, 0.05, 4) : 1;
    this._raf = 0;
    this._running = false;
    this._lastDrawMs = 0;
  }

  QuackRigPlayer.prototype._clearClipStreams = function () {
    var keys = Object.keys(this.clipStreams || {});
    for (var i = 0; i < keys.length; i++) {
      closeStream(this.clipStreams[keys[i]]);
    }
    this.clipStreams = Object.create(null);
  };

  QuackRigPlayer.prototype._ensureClipStream = function (rel) {
    if (!rel || this.clipStreams[rel]) return this.clipStreams[rel] || null;
    if (typeof global.ImageDecoder !== "function" || typeof fetch !== "function" || !this.baseUrl) {
      return null;
    }
    if (!rel.toLowerCase().endsWith(".webp")) {
      return null;
    }
    var stream = {
      rel: rel,
      url: new URL(rel, this.baseUrl).toString(),
      ready: false,
      failed: false,
      closed: false,
      animated: false,
      frameCount: 1,
      decoder: null,
      decoding: false,
      decodedIdx: -1,
      currentFrame: null,
      frameDurations: [],
      frameStarts: [],
      animTotalMs: 0,
    };
    this.clipStreams[rel] = stream;

    fetch(stream.url)
      .then(function (resp) {
        if (!resp.ok) throw new Error("HTTP " + resp.status);
        return resp.arrayBuffer();
      })
      .then(function (buf) {
        if (stream.closed) return;
        var dec = new global.ImageDecoder({ data: buf, type: "image/webp" });
        stream.decoder = dec;
        return dec.tracks.ready.then(function () {
          if (stream.closed) {
            closeStream(stream);
            return;
          }
          var track = dec.tracks.selectedTrack;
          if (!track || !track.animated || !track.frameCount || track.frameCount <= 1) {
            closeStream(stream);
            return;
          }
          stream.animated = true;
          stream.frameCount = track.frameCount;
          stream.frameDurations = new Array(track.frameCount);
          stream.frameStarts = new Array(track.frameCount);
          stream.ready = true;
        });
      })
      .catch(function () {
        stream.failed = true;
        closeStream(stream);
      });

    return stream;
  };

  QuackRigPlayer.prototype._sampleClipFrame = function (clip, nowSecs) {
    var rel = clip && clip.file;
    if (!rel) return null;
    var fallbackImg = this.clipImages[rel] || null;
    if (clip.fps_cap === 0 || !rel.toLowerCase().endsWith(".webp")) {
      return fallbackImg;
    }
    var stream = this._ensureClipStream(rel);
    if (!stream || stream.failed || !stream.ready || !stream.animated || !stream.decoder) {
      return fallbackImg;
    }

    var count = stream.frameCount;
    var elapsedMs = Math.max(0, (nowSecs - this.startedAt) * 1000);
    var pauseMs = Math.max(0, (clip.pause_sec || 0) * 1000);

    // Estimate total duration from observed frames (default 100ms for unseen frames).
    var cum = 0;
    for (var i = 0; i < count; i++) {
      stream.frameStarts[i] = cum;
      var d = stream.frameDurations[i] !== undefined ? stream.frameDurations[i] : 100;
      cum += d;
    }
    var totalMs = Math.max(16, cum);
    var periodMs = totalMs + pauseMs;
    var posMs = clip.loop === false ? Math.min(elapsedMs, totalMs - 1) : (elapsedMs % periodMs);

    var targetIdx = 0;
    if (posMs < totalMs) {
      for (var fi = count - 1; fi >= 0; fi--) {
        if (posMs >= stream.frameStarts[fi]) {
          targetIdx = fi;
          break;
        }
      }
    }

    if (targetIdx !== stream.decodedIdx && !stream.decoding) {
      stream.decoding = true;
      var reqIdx = targetIdx;
      stream.decoder
        .decode({ frameIndex: reqIdx })
        .then(function (res) {
          stream.decoding = false;
          if (stream.closed) {
            if (res && res.image && typeof res.image.close === "function") {
              res.image.close();
            }
            return;
          }
          var vf = res && res.image;
          if (!vf) return;
          var durMs = Math.max(16, Math.round((vf.duration || 100000) / 1000));
          stream.frameDurations[reqIdx] = durMs;
          if (stream.currentFrame && typeof stream.currentFrame.close === "function") {
            stream.currentFrame.close();
          }
          stream.currentFrame = vf;
          stream.decodedIdx = reqIdx;
        })
        .catch(function () {
          stream.decoding = false;
          stream.failed = true;
          closeStream(stream);
        });
    }

    return stream.currentFrame || fallbackImg;
  };

  QuackRigPlayer.prototype.load = async function (manifestUrl) {
    var resp = await fetch(manifestUrl);
    if (!resp.ok) {
      throw new Error("Failed to load rig manifest (" + resp.status + ")");
    }
    var manifest = await resp.json();
    if (!manifest || manifest.version !== 1) {
      throw new Error("Unsupported rig version");
    }
    if (manifest.height_cm !== undefined && manifest.height_cm !== null) {
      if (typeof manifest.height_cm !== "number" || !Number.isFinite(manifest.height_cm) || manifest.height_cm <= 0 || manifest.height_cm > 400) {
        throw new Error("Invalid rig height_cm");
      }
    }
    if (manifest.sleep_scale !== undefined && manifest.sleep_scale !== null) {
      if (typeof manifest.sleep_scale !== "number" || !Number.isFinite(manifest.sleep_scale) || manifest.sleep_scale <= 0 || manifest.sleep_scale > 1) {
        throw new Error("Invalid rig sleep_scale");
      }
    }
    var baseUrl = new URL(".", new URL(manifestUrl, global.location && global.location.href ? global.location.href : undefined));
    var parts = manifest.parts || {};
    var entries = Object.keys(parts);
    var clips = manifest.clips || {};
    var clipNames = Object.keys(clips);
    var uniqueClipFiles = Object.create(null);

    for (var ci = 0; ci < clipNames.length; ci++) {
      var cname = clipNames[ci];
      var cspec = clips[cname];
      if (cspec && cspec.pause_sec !== undefined && cspec.pause_sec !== null) {
        if (typeof cspec.pause_sec !== "number" || !Number.isFinite(cspec.pause_sec) || cspec.pause_sec < 0) {
          throw new Error("Invalid clip pause_sec on " + cname);
        }
      }
      if (cspec && cspec.file !== undefined && cspec.file !== null) {
        validateRigRelPath("clip:" + cname, cspec.file);
        uniqueClipFiles[cspec.file] = true;
      }
    }

    var loadedImages = Object.create(null);
    var loadedClipImages = Object.create(null);
    var partPromises = entries.map(function (key) {
      return new Promise(function (resolve, reject) {
        var rel = String(parts[key].file || "");
        try {
          validateRigRelPath("part:" + key, rel);
        } catch (err) {
          reject(err);
          return;
        }
        var img = new Image();
        img.onload = function () {
          loadedImages[key] = img;
          resolve();
        };
        img.onerror = function () {
          reject(new Error("Failed to load rig part: " + rel));
        };
        img.src = new URL(rel, baseUrl).toString();
      });
    });
    var clipPromises = Object.keys(uniqueClipFiles).map(function (rel) {
      return new Promise(function (resolve, reject) {
        var img = new Image();
        img.onload = function () {
          loadedClipImages[rel] = img;
          resolve();
        };
        img.onerror = function () {
          reject(new Error("Failed to load rig clip file: " + rel));
        };
        img.src = new URL(rel, baseUrl).toString();
      });
    });

    await Promise.all(partPromises.concat(clipPromises));
    this._clearClipStreams();
    this.manifest = manifest;
    this.baseUrl = baseUrl;
    this.images = loadedImages;
    this.clipImages = loadedClipImages;
    this.order = topoAndDrawOrder(manifest.bones || []);
    this.currentClip = this._resolveClipName("idle") || "idle";
    this.startedAt = performance.now() * 0.001;
    this.prevClip = null;
    return this;
  };

  QuackRigPlayer.prototype._resolveClipName = function (name) {
    var clips = (this.manifest && this.manifest.clips) || {};
    var mapped = name === "sleeping" ? "sleep" : name === "muted" ? "dnd" : name;
    if (Object.prototype.hasOwnProperty.call(clips, mapped)) return mapped;
    if (Object.prototype.hasOwnProperty.call(clips, name)) return name;
    if (Object.prototype.hasOwnProperty.call(clips, "idle")) return "idle";
    return null;
  };

  QuackRigPlayer.prototype.setAudioRms = function (rms) {
    this.audioRms = clamp(Number(rms) || 0, 0, 1);
  };

  QuackRigPlayer.prototype.setScale = function (scale) {
    this.scale = clamp(Number(scale) || 1, 0.05, 4);
  };

  QuackRigPlayer.prototype.heightCm = function () {
    return this.manifest && typeof this.manifest.height_cm === "number" ? this.manifest.height_cm : null;
  };

  QuackRigPlayer.prototype.sleepScale = function () {
    return this.manifest && typeof this.manifest.sleep_scale === "number" ? this.manifest.sleep_scale : null;
  };

  QuackRigPlayer.prototype.relativeScale = function (referenceHeightCm) {
    var ref = Number(referenceHeightCm) > 0 ? Number(referenceHeightCm) : 180;
    var h = this.heightCm();
    if (h === null) return 1;
    var base = h / ref;
    if (this.currentClip === "sleep" && this.sleepScale() !== null) {
      return base * this.sleepScale();
    }
    return base;
  };

  QuackRigPlayer.prototype.setClip = function (clipName, nowSecs) {
    if (!this.manifest) return;
    var now = nowSecs !== undefined ? nowSecs : performance.now() * 0.001;
    var resolved = this._resolveClipName(clipName);
    if (!resolved || resolved === this.currentClip) return;
    var clips = this.manifest.clips || {};
    var currSpec = clips[this.currentClip];
    var targetSpec = clips[resolved];
    var currHasFile = !!(currSpec && currSpec.file);
    var targetHasFile = !!(targetSpec && targetSpec.file);
    if ((currSpec && currSpec.fps_cap === 0) || (targetSpec && targetSpec.fps_cap === 0) || currHasFile || targetHasFile) {
      this.prevClip = null;
    } else {
      this.prevClip = { name: this.currentClip, startedAt: this.startedAt };
      this.crossfadeStart = now;
    }
    this.currentClip = resolved;
    this.startedAt = now;
    this.render(now);
  };

  QuackRigPlayer.prototype.start = function () {
    if (this._running) return;
    this._running = true;
    var self = this;
    function frame(ms) {
      if (!self._running) return;
      var clips = (self.manifest && self.manifest.clips) || {};
      var clip = clips[self.currentClip];
      var fpsCap = clip && clip.fps_cap !== undefined ? clip.fps_cap : 60;
      if (fpsCap > 0) {
        var minInterval = 1000 / Math.min(60, fpsCap);
        if (ms - self._lastDrawMs >= minInterval * 0.9) {
          self._lastDrawMs = ms;
          self.render(ms * 0.001);
        }
      } else if (self._lastDrawMs === 0) {
        self._lastDrawMs = ms;
        self.render(ms * 0.001);
      }
      self._raf = global.requestAnimationFrame(frame);
    }
    this._raf = global.requestAnimationFrame(frame);
  };

  QuackRigPlayer.prototype.stop = function () {
    this._running = false;
    if (this._raf) {
      global.cancelAnimationFrame(this._raf);
      this._raf = 0;
    }
  };

  QuackRigPlayer.prototype.destroy = function () {
    this.stop();
    this._clearClipStreams();
  };

  QuackRigPlayer.prototype._renderFx = function (ctx, currClip, currT, mView, viewScale, fxAlpha) {
    if (!(currClip.fps_cap > 0 && Array.isArray(currClip.fx) && currClip.fx.length > 0)) {
      return;
    }
    for (var fi = 0; fi < currClip.fx.length; fi++) {
      var fx = currClip.fx[fi];
      var period = fx.period > 0 ? fx.period : 2.0;
      var phase = fx.phase || 0;
      var fxScale = fx.scale > 0 ? fx.scale : 1.0;
      var u = ((currT / period + phase) % 1 + 1) % 1;
      var env = Math.sin(Math.PI * u) * fxAlpha;
      if (env <= 0.01) continue;
      var wobbleX = Math.sin(TAU * 1.5 * u + phase * TAU) * 6.0 * fxScale;
      var rx = fx.origin[0] + fx.drift[0] * u + wobbleX;
      var ry = fx.origin[1] + fx.drift[1] * u;
      var cx = mView[0] * rx + mView[4];
      var cy = mView[3] * ry + mView[5];
      var s = Math.max(0.25, fxScale * viewScale);
      var defaultColor = fx.kind === "sparkle" ? "#fadd8e" : "#f5c868";
      var col = fx.color || defaultColor;
      if (fx.kind === "gold_note") drawGoldNote(ctx, cx, cy, s, col, env);
      else if (fx.kind === "sparkle") drawSparkle(ctx, cx, cy, s, col, env);
      else if (fx.kind === "dot") drawDot(ctx, cx, cy, s, col, env);
    }
  };

  QuackRigPlayer.prototype.render = function (nowSecs) {
    if (!this.manifest || !this.order || !this.ctx) return;
    var ctx = this.ctx;
    var w = this.canvas.width;
    var h = this.canvas.height;
    if (w <= 0 || h <= 0) return;

    var bg = this.options.background;
    if (bg) {
      ctx.fillStyle = bg;
      ctx.fillRect(0, 0, w, h);
    } else {
      ctx.clearRect(0, 0, w, h);
    }

    var clips = this.manifest.clips || {};
    var currClip = clips[this.currentClip];
    if (!currClip) return;

    var now = nowSecs !== undefined ? nowSecs : performance.now() * 0.001;
    var currT = clipTime(currClip, now, this.startedAt);

    if (currClip.file) {
      var drawable = this._sampleClipFrame(currClip, now);
      if (!drawable) return;
      var sw = drawable.displayWidth || drawable.naturalWidth || drawable.width || 0;
      var sh = drawable.displayHeight || drawable.naturalHeight || drawable.height || 0;
      if (sw <= 0 || sh <= 0) return;
      var fitScale = Math.min(w / sw, h / sh) * this.scale;
      var dw = sw * fitScale;
      var dh = sh * fitScale;
      var oxClip = (w - dw) * 0.5;
      var oyClip = h - dh;
      ctx.save();
      ctx.globalAlpha = 1;
      ctx.drawImage(drawable, oxClip, oyClip, dw, dh);
      ctx.restore();

      if (currClip.fps_cap > 0 && Array.isArray(currClip.fx) && currClip.fx.length > 0) {
        var fbox = currClip.content_box || [0, 0, sw, sh];
        var fbw = Math.max(1, fbox[2] - fbox[0]);
        var fbh = Math.max(1, fbox[3] - fbox[1]);
        var fViewScale = Math.min(w / fbw, h / fbh) * this.scale;
        var fox = (w - fbw * fViewScale) * 0.5;
        var foy = h - fbh * fViewScale;
        var fmView = [fViewScale, 0, 0, fViewScale, fox - fbox[0] * fViewScale, foy - fbox[1] * fViewScale];
        this._renderFx(ctx, currClip, currT, fmView, fViewScale, 1);
      }
      return;
    }

    var currRms = currClip.fps_cap === 0 ? 0 : this.audioRms;
    var bones = this.manifest.bones || [];
    var evals = bones.map(function (b) {
      return evalTrack((currClip.tracks || {})[b.id], currT, currRms);
    });

    var contentBox = (currClip.content_box || this.manifest.content_box).slice();
    var blendT = 1;
    var prevClip = null;
    var prevT = 0;

    if (this.prevClip) {
      var elapsedCf = now - this.crossfadeStart;
      if (elapsedCf >= CROSSFADE_SECS) {
        this.prevClip = null;
      } else if (elapsedCf >= 0) {
        var raw = clamp(elapsedCf / CROSSFADE_SECS, 0, 1);
        blendT = raw * raw * (3 - 2 * raw);
        prevClip = clips[this.prevClip.name];
        if (prevClip) {
          prevT = clipTime(prevClip, now, this.prevClip.startedAt);
          var prevRms = prevClip.fps_cap === 0 ? 0 : this.audioRms;
          for (var i = 0; i < bones.length; i++) {
            var pev = evalTrack((prevClip.tracks || {})[bones[i].id], prevT, prevRms);
            evals[i] = lerpEval(pev, evals[i], blendT);
          }
          var pbox = prevClip.content_box || this.manifest.content_box;
          for (var k = 0; k < 4; k++) {
            contentBox[k] = lerp(pbox[k], contentBox[k], blendT);
          }
        }
      }
    }

    var worlds = new Array(bones.length);
    for (var ti = 0; ti < this.order.topo.length; ti++) {
      var idx = this.order.topo[ti];
      var bone = bones[idx];
      var local = boneLocalMatrix(bone.pivot, evals[idx]);
      worlds[idx] = bone.parent
        ? mulMat(worlds[this.order.byId[bone.parent]], local)
        : local;
    }

    var bw = Math.max(1, contentBox[2] - contentBox[0]);
    var bh = Math.max(1, contentBox[3] - contentBox[1]);
    var viewScale = Math.min(w / bw, h / bh) * this.scale;
    var ox = (w - bw * viewScale) * 0.5;
    var oy = h - bh * viewScale;
    var mView = [viewScale, 0, 0, viewScale, ox - contentBox[0] * viewScale, oy - contentBox[1] * viewScale];

    for (var di = 0; di < this.order.draw.length; di++) {
      var bIdx = this.order.draw[di];
      var bSpec = bones[bIdx];
      var alpha = evals[bIdx].alpha;
      if (alpha <= 0.001) continue;

      var currPart = resolveBonePart(bSpec, currClip, currT);
      var prevPart = prevClip ? resolveBonePart(bSpec, prevClip, prevT) : null;
      var mTotal = mulMat(mView, worlds[bIdx]);

      if (prevPart && prevPart !== currPart && blendT < 0.999) {
        this._drawPart(ctx, mTotal, prevPart, alpha * (1 - blendT));
      }
      if (currPart) {
        var a = prevPart && prevPart !== currPart && prevClip ? alpha * blendT : alpha;
        this._drawPart(ctx, mTotal, currPart, a);
      }
    }

    this._renderFx(ctx, currClip, currT, mView, viewScale, prevClip ? blendT : 1);
  };

  QuackRigPlayer.prototype._drawPart = function (ctx, mTotal, partKey, alpha) {
    var partSpec = this.manifest.parts[partKey];
    var img = this.images[partKey];
    if (!partSpec || !img || alpha <= 0.001) return;
    var r = partSpec.rect;
    ctx.save();
    ctx.globalAlpha = clamp(alpha, 0, 1);
    ctx.setTransform(mTotal[0], mTotal[1], mTotal[2], mTotal[3], mTotal[4], mTotal[5]);
    ctx.drawImage(img, r[0], r[1], r[2], r[3]);
    ctx.restore();
  };

  global.QuackRigPlayer = QuackRigPlayer;
  if (typeof module === "object" && module.exports) {
    module.exports = QuackRigPlayer;
  }
})(typeof globalThis !== "undefined" ? globalThis : window);
