// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

(function () {
  "use strict";

  const state = {
    info: null,
    paired: false,
    snapshot: null,
    backupStatus: null,
    voiceMemoryBusy: false,
    voiceEraseAction: null,
    voiceMemoryTimer: null,
    voiceConsentDeadline: 0,
    decidedVoiceRequest: null,
    pollTimer: null,
    activeTab: "home",
    pendingLinkCode: null,
  };

  const ACCENT_PRESETS = {
    ivory: { accent: "#efe9df", onAccent: "#0b0c0f", dim: "rgba(239, 233, 223, 0.12)" },
    sage: { accent: "#7cc4a0", onAccent: "#0b0c0f", dim: "rgba(124, 196, 160, 0.14)" },
    glacier: { accent: "#84b8e8", onAccent: "#0b0c0f", dim: "rgba(132, 184, 232, 0.14)" },
    amber: { accent: "#dfb46c", onAccent: "#0b0c0f", dim: "rgba(223, 180, 108, 0.14)" },
    terracotta: { accent: "#e0866c", onAccent: "#0b0c0f", dim: "rgba(224, 134, 108, 0.14)" },
  };

  function applyAccentPreset(rawPreset) {
    const key = String(rawPreset || "ivory").trim().toLowerCase();
    const presetKey = Object.prototype.hasOwnProperty.call(ACCENT_PRESETS, key) ? key : "ivory";
    const tokens = ACCENT_PRESETS[presetKey];
    const rootStyle = document.documentElement.style;
    rootStyle.setProperty("--accent", tokens.accent);
    rootStyle.setProperty("--on-accent", tokens.onAccent);
    rootStyle.setProperty("--accent-dim", tokens.dim);
    document.querySelectorAll("[data-accent]").forEach((btn) => {
      const active = btn.dataset.accent === presetKey;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-pressed", active ? "true" : "false");
    });
  }

  const $ = (id) => document.getElementById(id);

  function showToast(msg) {
    const el = $("toast");
    el.textContent = msg;
    el.classList.remove("hidden");
    clearTimeout(showToast._t);
    showToast._t = setTimeout(() => el.classList.add("hidden"), 2600);
  }

  async function apiFetch(path, opts) {
    const res = await fetch(path, Object.assign({ credentials: "same-origin" }, opts));
    const text = await res.text();
    let json = null;
    try {
      json = text ? JSON.parse(text) : {};
    } catch (_) {
      json = { error: text };
    }
    if (!res.ok) {
      const err = new Error((json && json.error) || ("HTTP " + res.status));
      err.status = res.status;
      err.body = json;
      throw err;
    }
    return json;
  }

  async function invokeTool(tool, args) {
    const res = await apiFetch("/api/tool", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ tool, args: args || {} }),
    });
    return res.result;
  }

  function defaultDeviceName() {
    const ua = navigator.userAgent || "";
    if (/iPhone/i.test(ua)) return "iPhone";
    if (/iPad/i.test(ua)) return "iPad";
    if (/Android/i.test(ua)) return "Android";
    if (/Mac/i.test(ua)) return "Mac";
    return "Browser";
  }

  function formatDuration(secs) {
    const s = Math.max(0, Math.floor(secs || 0));
    const m = Math.floor(s / 60);
    const r = s % 60;
    return m + ":" + String(r).padStart(2, "0");
  }

  function setPairedUi(paired) {
    state.paired = paired;
    $("status-dot").classList.toggle("connected", paired);
    $("pairing-gate").classList.toggle("hidden", paired);
    $("app-main").classList.toggle("hidden", !paired);
    $("tab-bar").classList.toggle("hidden", !paired);
    $("btn-refresh").classList.toggle("hidden", !paired);
  }

  async function claimQrCode(code) {
    const clean = (code || "").trim();
    if (!clean) return;
    $("pair-error").classList.add("hidden");
    try {
      const headers = { "Content-Type": "application/json" };
      if (window.QuackNative) {
        headers["X-Quack-Client"] = "ios-native";
      }
      const res = await apiFetch("/api/pair/claim", {
        method: "POST",
        headers,
        body: JSON.stringify({
          code: clean,
          device_name: $("pair-device-name").value.trim() || defaultDeviceName(),
          client_kind: window.QuackNative ? "ios" : "web",
        }),
      });
      if (res && res.token && window.QuackNative) {
        await window.QuackNative.storeBearerToken?.(res.token);
      }
      await loadAppState();
      showToast("Paired with " + ((state.info && state.info.name) || "Quack"));
    } catch (err) {
      $("pair-error").textContent = "QR pairing failed: " + err.message;
      $("pair-error").classList.remove("hidden");
    }
  }

  async function requestTapPairing() {
    $("pair-error").classList.add("hidden");
    try {
      const res = await apiFetch("/api/pair/request", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          device_name: $("pair-device-name").value.trim() || defaultDeviceName(),
          client_kind: window.QuackNative ? "ios" : "web",
        }),
      });
      $("pair-idle").classList.add("hidden");
      $("pair-pending").classList.remove("hidden");
      $("pair-code-display").textContent = res.verification_code;
      startPairPoll(res.request_id, res.poll_token, res.expires_at);
    } catch (err) {
      $("pair-error").textContent = err.message;
      $("pair-error").classList.remove("hidden");
    }
  }

  function stopPairPoll() {
    if (state.pollTimer) {
      clearInterval(state.pollTimer);
      state.pollTimer = null;
    }
  }

  function startPairPoll(id, pollToken, expiresAt) {
    stopPairPoll();
    const tick = async () => {
      const now = Math.floor(Date.now() / 1000);
      const rem = Math.max(0, expiresAt - now);
      $("pair-countdown").textContent = "Tap Allow on the display (" + rem + "s)";
      try {
        const headers = {};
        if (window.QuackNative) {
          headers["X-Quack-Client"] = "ios-native";
        }
        const res = await apiFetch(
          "/api/pair/status?id=" + encodeURIComponent(id) + "&poll=" + encodeURIComponent(pollToken),
          { method: "GET", headers }
        );
        if (res.status === "approved") {
          stopPairPoll();
          if (res.token && window.QuackNative) {
            await window.QuackNative.storeBearerToken?.(res.token);
          }
          $("pair-pending").classList.add("hidden");
          $("pair-idle").classList.remove("hidden");
          await loadAppState();
          showToast("Paired!");
        }
      } catch (err) {
        if (err.status === 403 || err.status === 410 || err.status === 401) {
          stopPairPoll();
          $("pair-pending").classList.add("hidden");
          $("pair-idle").classList.remove("hidden");
          $("pair-error").textContent = err.status === 403 ? "Pairing denied on display." : "Pairing request expired.";
          $("pair-error").classList.remove("hidden");
        }
      }
    };
    tick();
    state.pollTimer = setInterval(tick, 1500);
  }

  function renderState(data) {
    state.snapshot = data;
    const settings = (data.settings && data.settings.settings) || {};
    const focus = (data.focus && data.focus.mode) || settings.focus_mode || "off";
    $("focus-badge").textContent = focus.replace(/_/g, " ");
    document.querySelectorAll("[data-focus]").forEach((b) => {
      b.classList.toggle("active", b.dataset.focus === focus);
    });

    const vol = settings.volume ?? 50;
    const bright = settings.brightness ?? 75;
    $("range-volume").value = vol;
    $("val-volume").textContent = vol + "%";
    $("range-brightness").value = bright;
    $("val-brightness").textContent = bright + "%";
    $("btn-mute").textContent = settings.muted ? "Unmute" : "Mute";

    const orient = settings.orientation_mode || "auto";
    document.querySelectorAll("[data-orient]").forEach((b) => {
      b.classList.toggle("active", b.dataset.orient === orient);
    });
    const rawClock = settings.clock_face || "mint_light";
    const clockFace = rawClock === "mint_light" ? "minimal" : rawClock;
    document.querySelectorAll("[data-clock]").forEach((b) => {
      b.classList.toggle("active", b.dataset.clock === clockFace);
    });
    applyAccentPreset(settings.accent || "ivory");

    renderTimers((data.timers && data.timers.timers) || []);
    renderAlbums((data.screensaver && data.screensaver.albums) || []);
    renderFamily(data.family || {}, (data.screensaver && data.screensaver.albums) || []);
    renderCharacters(data.characters || {});
    renderAuthProviders((data.auth && data.auth.providers) || []);
    renderMusicWake(data.music || {}, data.wake || {});
    renderPairedDevices(data.paired_devices || []);
    renderVoiceMemory(data.voice_memory);
  }

  function renderTimers(timers) {
    const root = $("timers-list");
    root.innerHTML = "";
    if (!timers.length) {
      const p = document.createElement("p");
      p.className = "muted small";
      p.textContent = "No active timers.";
      root.appendChild(p);
      return;
    }
    timers.forEach((t) => {
      const row = document.createElement("div");
      row.className = "list-item";
      const info = document.createElement("div");
      const title = document.createElement("div");
      title.textContent = (t.label || "Timer") + " · " + formatDuration(t.remaining_secs ?? t.duration_secs);
      info.appendChild(title);
      const btn = document.createElement("button");
      btn.className = "btn btn-danger btn-sm";
      btn.type = "button";
      btn.textContent = "Cancel";
      btn.addEventListener("click", async () => {
        await invokeTool("timer.cancel", { id: t.id });
        await loadAppState();
      });
      row.append(info, btn);
      root.appendChild(row);
    });
  }

  function renderAlbums(albums) {
    const root = $("albums-list");
    root.innerHTML = "";
    if (!albums.length) {
      const p = document.createElement("p");
      p.className = "muted small";
      p.textContent = "No albums configured yet.";
      root.appendChild(p);
      return;
    }
    albums.forEach((a) => {
      const row = document.createElement("div");
      row.className = "list-item";
      const left = document.createElement("div");
      const name = document.createElement("div");
      name.textContent = a.label || a.id;
      const meta = document.createElement("div");
      meta.className = "muted small";
      meta.textContent = (a.kind || "album") + " · " + (a.photo_count ?? 0) + " photos";
      left.append(name, meta);

      const syncBtn = document.createElement("button");
      syncBtn.className = "btn btn-ghost btn-sm";
      syncBtn.type = "button";
      syncBtn.textContent = "Sync";
      syncBtn.addEventListener("click", async () => {
        await invokeTool("screensaver.sync_now", { album_id: a.id });
        await loadAppState();
        showToast("Synced " + (a.label || a.id));
      });
      row.append(left, syncBtn);
      root.appendChild(row);
    });
  }

  function formatFriendlyPhotoName(item, index) {
    const rawId = String((item && item.asset_id) || "").trim();
    const fallback = "Photo " + (index + 1);
    if (!rawId) return fallback;
    // Hide raw sha256 hex digests or PhotoKit/UUID identifiers behind a friendly label.
    if (/^[0-9a-f]{16,}$/i.test(rawId) || /^[0-9a-f]{8}-[0-9a-f]{4}-/i.test(rawId)) {
      return fallback;
    }
    const stripped = rawId.replace(/-\d+-\d{10,}$/, "").trim();
    return stripped || fallback;
  }

  function formatPhotoSubtitle(item) {
    const uploadedAt = item && Number(item.uploaded_at);
    if (uploadedAt > 0) {
      try {
        return "Synced " + new Date(uploadedAt * 1000).toLocaleString(undefined, {
          dateStyle: "medium",
          timeStyle: "short",
        });
      } catch (_) {
        // Fall through to simple label.
      }
    }
    return "Synced photo";
  }

  async function loadSyncedPhotos() {
    const slug = cleanSlug($("photo-album-slug").value);
    const root = $("synced-photos-list");
    root.innerHTML = "";
    if (!slug) return;
    try {
      const res = await apiFetch("/api/photos/synced?album=" + encodeURIComponent(slug));
      const assets = res.assets || [];
      if (!assets.length) {
        const p = document.createElement("p");
        p.className = "muted small";
        p.textContent = "No synced photos in this album yet.";
        root.appendChild(p);
        return;
      }
      assets.forEach((item, index) => {
        const row = document.createElement("div");
        row.className = "list-item";
        if (item.asset_id || item.sha256) {
          row.title = [item.asset_id, item.sha256 ? item.sha256.slice(0, 12) : ""].filter(Boolean).join(" · ");
        }
        const left = document.createElement("div");
        const title = document.createElement("div");
        title.textContent = formatFriendlyPhotoName(item, index);
        const sub = document.createElement("div");
        sub.className = "muted small";
        sub.textContent = formatPhotoSubtitle(item);
        left.append(title, sub);
        const del = document.createElement("button");
        del.className = "btn btn-danger btn-sm";
        del.type = "button";
        del.textContent = "Remove";
        del.addEventListener("click", async () => {
          await apiFetch(
            "/api/photos/upload?album=" + encodeURIComponent(slug) + "&asset_id=" + encodeURIComponent(item.asset_id),
            { method: "DELETE" }
          );
          await loadSyncedPhotos();
          await loadAppState();
          showToast("Photo removed");
        });
        row.append(left, del);
        root.appendChild(row);
      });
    } catch (err) {
      const p = document.createElement("p");
      p.className = "error-text";
      p.textContent = err.message;
      root.appendChild(p);
    }
  }

  function cleanSlug(val) {
    return (val || "")
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9_-]+/g, "-")
      .replace(/^-+|-+$/g, "")
      .slice(0, 48);
  }

  async function uploadPhotoFiles(files) {
    if (!files || !files.length) return;
    const slug = cleanSlug($("photo-album-slug").value) || "family-favorites";
    $("photo-album-slug").value = slug;
    const label = $("photo-album-label").value.trim() || "Family Favorites";
    const progress = $("upload-progress");
    progress.classList.remove("hidden");

    const synced = await apiFetch("/api/photos/synced?album=" + encodeURIComponent(slug));
    const existingIds = new Set((synced.assets || []).map((a) => a.asset_id));

    let uploaded = 0;
    let skipped = 0;
    for (let i = 0; i < files.length; i++) {
      const file = files[i];
      const assetId = (file.name + "-" + file.size + "-" + file.lastModified).replace(/[^\w.-]/g, "_").slice(0, 64);
      if (existingIds.has(assetId)) {
        skipped++;
        continue;
      }
      progress.textContent = "Uploading " + (i + 1) + " of " + files.length + "...";
      const buf = await file.arrayBuffer();
      await apiFetch("/api/photos/upload", {
        method: "POST",
        headers: {
          "Content-Type": file.type || "application/octet-stream",
          "X-Quack-Album": slug,
          "X-Quack-Album-Label": label,
          "X-Quack-Asset-Id": assetId,
          "X-Quack-Taken-At": String(Math.floor((file.lastModified || Date.now()) / 1000)),
        },
        body: buf,
      });
      uploaded++;
    }
    progress.textContent = "Done: " + uploaded + " uploaded, " + skipped + " skipped (already synced).";
    await loadSyncedPhotos();
    await loadAppState();
  }

  function renderCharacters(charsData) {
    $("toggle-char-visible").checked = Boolean(charsData.visible);
    const grid = $("characters-grid");
    grid.innerHTML = "";
    const list = charsData.characters || [];
    list.forEach((c) => {
      const card = document.createElement("div");
      card.className = "char-card" + (c.is_lead || c.active ? " active" : "");
      const title = document.createElement("div");
      title.textContent = (c.name || c.id) + (c.is_lead ? " · Main" : "");
      const meta = document.createElement("div");
      meta.className = "muted small";
      const voicePart = c.resolved_voice ? " · Voice: " + c.resolved_voice : "";
      meta.textContent = (c.poses_count ?? 0) + " poses" + voicePart;
      const actions = document.createElement("div");
      actions.className = "row gap-xs wrap";

      const leadBtn = document.createElement("button");
      leadBtn.className = "btn btn-sm " + (c.is_lead ? "btn-primary" : "btn-secondary");
      leadBtn.type = "button";
      leadBtn.textContent = c.is_lead ? "Main Voice" : "Set Lead";
      leadBtn.disabled = Boolean(c.is_lead);
      leadBtn.addEventListener("click", async () => {
        await invokeTool("settings.patch", { lead_character_id: c.id });
        await loadAppState();
      });

      const useBtn = document.createElement("button");
      useBtn.className = "btn btn-sm " + (c.active ? "btn-primary" : "btn-secondary");
      useBtn.type = "button";
      useBtn.textContent = c.active ? "Active" : "Show";
      useBtn.addEventListener("click", async () => {
        await invokeTool("character.set", { id: c.id, visible: true });
        await loadAppState();
      });

      const enBtn = document.createElement("button");
      enBtn.className = "btn btn-ghost btn-sm";
      enBtn.type = "button";
      enBtn.textContent = c.enabled === false ? "Enable" : "In Rotation";
      enBtn.addEventListener("click", async () => {
        await invokeTool("character.set_enabled", { id: c.id, enabled: c.enabled === false });
        await loadAppState();
      });

      actions.append(leadBtn, useBtn, enBtn);
      card.append(title, meta, actions);
      grid.appendChild(card);
    });
  }

  async function searchSounds() {
    const query = $("sounds-query").value.trim();
    const res = await invokeTool("sounds.search", { query: query || "*", limit: 12 });
    const root = $("sounds-list");
    root.innerHTML = "";
    const hits = (res && (res.hits || res.packs || res.results)) || [];
    if (!hits.length) {
      const p = document.createElement("p");
      p.className = "muted small";
      p.textContent = "No matching sounds.";
      root.appendChild(p);
      return;
    }
    hits.forEach((h) => {
      const row = document.createElement("div");
      row.className = "list-item";
      const left = document.createElement("div");
      left.textContent = h.title || h.subject || h.canonical_id;
      const play = document.createElement("button");
      play.className = "btn btn-secondary btn-sm";
      play.type = "button";
      play.textContent = "Play";
      play.addEventListener("click", async () => {
        await invokeTool("sounds.play", { subject: h.subject || h.canonical_id });
        showToast("Playing " + (h.title || h.subject || h.canonical_id));
      });
      row.append(left, play);
      root.appendChild(row);
    });
  }

  function renderAuthProviders(providers) {
    const root = $("auth-providers-list");
    root.innerHTML = "";
    providers.forEach((p) => {
      const card = document.createElement("div");
      card.className = "list-item";
      card.style.flexDirection = "column";
      card.style.alignItems = "stretch";

      const head = document.createElement("div");
      head.className = "row between";
      const title = document.createElement("div");
      title.textContent = p.label;
      const badge = document.createElement("span");
      badge.className = "pill " + (p.configured ? "pill-sage" : "");
      badge.textContent = p.configured ? (p.hint || "Configured") : "Not connected";
      head.append(title, badge);

      const controls = document.createElement("div");
      controls.className = "row gap-sm wrap mt-xs";

      if (p.id === "openrouter" || p.id === "openai") {
        const oauthBtn = document.createElement("button");
        oauthBtn.className = "btn btn-secondary btn-sm";
        oauthBtn.type = "button";
        oauthBtn.textContent = window.QuackNative ? "Sign in via iOS Sheet" : "Connect OAuth";
        oauthBtn.addEventListener("click", () => startOAuth(p.id));
        controls.appendChild(oauthBtn);
      }

      const keyInput = document.createElement("input");
      keyInput.type = "password";
      keyInput.placeholder = "Paste " + p.label + " API key";
      keyInput.autocomplete = "off";
      keyInput.style.flex = "1";

      const saveBtn = document.createElement("button");
      saveBtn.className = "btn btn-primary btn-sm";
      saveBtn.type = "button";
      saveBtn.textContent = "Save";
      saveBtn.addEventListener("click", async () => {
        const val = keyInput.value.trim();
        if (!val) return;
        await apiFetch("/api/auth/provider", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ provider: p.id, api_key: val }),
        });
        keyInput.value = "";
        await loadAppState();
        showToast(p.label + " key saved");
      });
      controls.append(keyInput, saveBtn);

      if (p.configured && p.source === "saved") {
        const discBtn = document.createElement("button");
        discBtn.className = "btn btn-danger btn-sm";
        discBtn.type = "button";
        discBtn.textContent = "Disconnect";
        discBtn.addEventListener("click", async () => {
          await apiFetch("/api/auth/provider", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ provider: p.id, disconnect: true }),
          });
          await loadAppState();
          showToast(p.label + " disconnected");
        });
        controls.appendChild(discBtn);
      }

      card.append(head, controls);
      root.appendChild(card);
    });
  }

  async function startOAuth(provider) {
    const redirectUri = window.QuackNative
      ? "quack://oauth/callback"
      : (window.location.origin + "/?oauth_provider=" + encodeURIComponent(provider));
    const started = await apiFetch("/api/auth/oauth/start", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ provider, redirect_uri: redirectUri }),
    });
    if (window.QuackNative && typeof window.QuackNative.startOAuth === "function") {
      window.QuackNative.startOAuth(provider, started.authorize_url, started.state);
      return;
    }
    sessionStorage.setItem("quack_oauth_provider", provider);
    sessionStorage.setItem("quack_oauth_state", started.state);
    window.location.assign(started.authorize_url);
  }

  function renderMusicWake(music, wake) {
    const root = $("music-wake-summary");
    root.innerHTML = "";
    const mRow = document.createElement("div");
    mRow.className = "list-item";
    mRow.innerHTML = "<span>Default music provider</span><span class='gold'>" + escapeHtml(music.default_provider || "none") + "</span>";
    const wRow = document.createElement("div");
    wRow.className = "list-item";
    const activeWake = (wake.active || []).join(", ") || "none";
    wRow.innerHTML = "<span>Active wake words</span><span class='gold'>" + escapeHtml(activeWake) + "</span>";
    root.append(mRow, wRow);
  }

  function formatEventSource(source) {
    if (!source || !source.type) return "Manual";
    if (source.type === "manual") return "Manual";
    if (source.type === "companion_calendar") return source.source_label || "iPhone";
    if (source.type === "linked_peer") return source.peer_name || "Linked Unit";
    return "Event";
  }

  function formatCountdownMeta(u, ev) {
    const base = u.when_label || ((ev.month || "") + "/" + (ev.day || ""));
    if (u.years_count != null && u.years_count > 0) {
      if (ev.kind === "birthday") {
        return base + " · Turning " + u.years_count;
      }
      return base + " · " + u.years_count + " yrs";
    }
    return base;
  }

  function renderFamily(family, albums) {
    renderFamilyEvents(family.upcoming || []);
    renderFamilyNotes(family.notes || [], family.peers || []);
    renderLinkedPeers(family.peers || []);
    renderSharedFamilyAlbums(albums || [], family.shared_photo_albums || []);
  }

  function renderFamilyEvents(upcoming) {
    const countEl = $("family-events-count");
    if (countEl) {
      countEl.textContent = upcoming.length + " upcoming";
    }
    const root = $("family-events-list");
    if (!root) return;
    root.replaceChildren();
    if (!upcoming.length) {
      const p = document.createElement("p");
      p.className = "muted small";
      p.textContent = "No upcoming birthdays or family events yet.";
      root.appendChild(p);
      return;
    }
    upcoming.forEach((u) => {
      const ev = u.event || {};
      const row = document.createElement("div");
      row.className = "list-item";

      const left = document.createElement("div");
      const titleRow = document.createElement("div");
      titleRow.className = "row gap-xs wrap";

      const title = document.createElement("span");
      title.textContent = ev.title || "Event";
      titleRow.appendChild(title);

      if (u.is_today) {
        const badge = document.createElement("span");
        badge.className = "pill pill-gold";
        badge.textContent = "Today";
        titleRow.appendChild(badge);
      }

      const meta = document.createElement("div");
      meta.className = "muted small";
      const parts = [formatCountdownMeta(u, ev), formatEventSource(ev.source)];
      if (ev.share_with_linked) {
        parts.push("Shared");
      }
      meta.textContent = parts.join(" · ");

      left.append(titleRow, meta);
      row.appendChild(left);

      if (ev.source && ev.source.type === "manual" && ev.id) {
        const del = document.createElement("button");
        del.className = "btn btn-danger btn-sm";
        del.type = "button";
        del.textContent = "Delete";
        del.addEventListener("click", async () => {
          try {
            await apiFetch("/api/family/events?id=" + encodeURIComponent(ev.id), { method: "DELETE" });
            await loadAppState();
            showToast("Event deleted");
          } catch (err) {
            showToast("Delete failed: " + err.message);
          }
        });
        row.appendChild(del);
      }
      root.appendChild(row);
    });
  }

  function renderFamilyNotes(notes, peers) {
    const root = $("family-notes-list");
    if (root) {
      root.replaceChildren();
      if (!notes.length) {
        const p = document.createElement("p");
        p.className = "muted small";
        p.textContent = "No active family notes.";
        root.appendChild(p);
      } else {
        notes.forEach((n) => {
          const row = document.createElement("div");
          row.className = "list-item";

          const left = document.createElement("div");
          const msg = document.createElement("div");
          msg.textContent = n.text || "";
          const meta = document.createElement("div");
          meta.className = "muted small";
          meta.textContent = "From " + (n.from_name || "Linked Unit");
          left.append(msg, meta);

          const dismiss = document.createElement("button");
          dismiss.className = "btn btn-ghost btn-sm";
          dismiss.type = "button";
          dismiss.textContent = "Dismiss";
          dismiss.addEventListener("click", async () => {
            try {
              await apiFetch("/api/family/notes/dismiss", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ id: n.id }),
              });
              await loadAppState();
              showToast("Note dismissed");
            } catch (err) {
              showToast("Dismiss failed: " + err.message);
            }
          });
          row.append(left, dismiss);
          root.appendChild(row);
        });
      }
    }

    const select = $("family-note-peer");
    const helper = $("family-note-helper");
    const textInput = $("family-note-text");
    const sendBtn = $("btn-send-family-note");
    if (!select) return;

    const notePeers = (peers || []).filter((p) => p.capabilities && p.capabilities.share_notes);
    const prev = select.value;
    select.replaceChildren();
    if (!notePeers.length) {
      const opt = document.createElement("option");
      opt.value = "";
      opt.textContent = "No linked units";
      select.appendChild(opt);
      select.disabled = true;
      if (textInput) textInput.disabled = true;
      if (sendBtn) sendBtn.disabled = true;
      if (helper) helper.classList.remove("hidden");
    } else {
      notePeers.forEach((p) => {
        const opt = document.createElement("option");
        opt.value = p.id;
        opt.textContent = p.name || p.id;
        select.appendChild(opt);
      });
      if (notePeers.some((p) => p.id === prev)) {
        select.value = prev;
      }
      select.disabled = false;
      if (textInput) textInput.disabled = false;
      if (sendBtn) sendBtn.disabled = false;
      if (helper) helper.classList.add("hidden");
    }
  }

  function renderLinkedPeers(peers) {
    const root = $("linked-peers-list");
    if (!root) return;
    root.replaceChildren();
    if (!peers.length) {
      const p = document.createElement("p");
      p.className = "muted small";
      p.textContent = "No linked units yet.";
      root.appendChild(p);
      return;
    }

    peers.forEach((p) => {
      const card = document.createElement("div");
      card.className = "peer-card";

      const head = document.createElement("div");
      head.className = "row between wrap gap-sm";

      const left = document.createElement("div");
      left.className = "row gap-xs wrap";
      const name = document.createElement("strong");
      name.textContent = p.name || p.id;
      const scopeBadge = document.createElement("span");
      const isSameHome = p.scope === "same_home";
      scopeBadge.className = "pill " + (isSameHome ? "pill-gold" : "pill-sage");
      scopeBadge.textContent = isSameHome ? "Same Home" : "Linked Home";
      left.append(name, scopeBadge);

      const actions = document.createElement("div");
      actions.className = "row gap-xs";

      const syncBtn = document.createElement("button");
      syncBtn.className = "btn btn-secondary btn-sm";
      syncBtn.type = "button";
      syncBtn.textContent = "Sync";
      syncBtn.addEventListener("click", async () => {
        syncBtn.disabled = true;
        try {
          await apiFetch("/api/link/sync", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ peer_id: p.id }),
          });
          await loadAppState();
          showToast("Synced " + (p.name || p.id));
        } catch (err) {
          showToast("Sync failed: " + err.message);
        } finally {
          syncBtn.disabled = false;
        }
      });

      const unlinkBtn = document.createElement("button");
      unlinkBtn.className = "btn btn-danger btn-sm";
      unlinkBtn.type = "button";
      unlinkBtn.textContent = "Unlink";
      unlinkBtn.addEventListener("click", async () => {
        try {
          await apiFetch("/api/link/peer?id=" + encodeURIComponent(p.id), { method: "DELETE" });
          await loadAppState();
          showToast("Unlinked " + (p.name || p.id));
        } catch (err) {
          showToast("Unlink failed: " + err.message);
        }
      });

      actions.append(syncBtn, unlinkBtn);
      head.append(left, actions);

      const statusLine = document.createElement("div");
      if (p.last_sync_error) {
        statusLine.className = "error-text m-0";
        statusLine.textContent = "Sync error: " + p.last_sync_error;
      } else if (p.last_synced_at_unix) {
        statusLine.className = "muted small";
        statusLine.textContent =
          "Synced " +
          new Date(p.last_synced_at_unix * 1000).toLocaleString() +
          " · " +
          (p.synced_event_count || 0) +
          " events, " +
          (p.synced_photo_count || 0) +
          " photos";
      } else {
        statusLine.className = "muted small";
        statusLine.textContent = "Linked · not synced yet";
      }

      const caps = document.createElement("div");
      caps.className = "peer-caps";
      const capItems = [
        ["share_events", "Events"],
        ["share_photos", "Photos"],
        ["share_notes", "Notes"],
      ];
      if (isSameHome) {
        capItems.push(["sync_focus", "Sync Focus"]);
      }
      capItems.forEach(([key, labelText]) => {
        const lbl = document.createElement("label");
        lbl.className = "switch";
        const cb = document.createElement("input");
        cb.type = "checkbox";
        cb.checked = Boolean(p.capabilities && p.capabilities[key]);
        cb.addEventListener("change", async () => {
          const patch = { peer_id: p.id };
          patch[key] = cb.checked;
          try {
            await apiFetch("/api/link/update", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(patch),
            });
            await loadAppState();
            showToast("Updated " + (p.name || p.id));
          } catch (err) {
            cb.checked = !cb.checked;
            showToast("Update failed: " + err.message);
          }
        });
        const span = document.createElement("span");
        span.textContent = labelText;
        lbl.append(cb, span);
        caps.appendChild(lbl);
      });

      card.append(head, statusLine, caps);
      root.appendChild(card);
    });
  }

  function renderSharedFamilyAlbums(albums, sharedSlugs) {
    const root = $("shared-albums-list");
    if (!root) return;
    root.replaceChildren();
    const companionAlbums = (albums || []).filter(
      (a) => typeof a.id === "string" && a.id.startsWith("companion_")
    );
    if (!companionAlbums.length) {
      const p = document.createElement("p");
      p.className = "muted small";
      p.textContent = "Upload a Companion photo album in Photos first to share it.";
      root.appendChild(p);
      return;
    }
    const sharedSet = new Set(sharedSlugs || []);
    companionAlbums.forEach((a) => {
      const slug = a.id.slice("companion_".length);
      const row = document.createElement("label");
      row.className = "check-row";

      const left = document.createElement("div");
      left.className = "row gap-sm";
      const cb = document.createElement("input");
      cb.type = "checkbox";
      cb.dataset.sharedSlug = slug;
      cb.checked = sharedSet.has(slug);
      const name = document.createElement("span");
      name.textContent = a.label || slug;
      left.append(cb, name);

      const count = document.createElement("span");
      count.className = "pill";
      count.textContent = (a.photo_count ?? 0) + " photos";

      row.append(left, count);
      root.appendChild(row);
    });
  }

  function renderPairedDevices(devices) {
    const root = $("paired-devices-list");
    root.innerHTML = "";
    if (!devices.length) {
      const p = document.createElement("p");
      p.className = "muted small";
      p.textContent = "No paired devices.";
      root.appendChild(p);
      return;
    }
    devices.forEach((d) => {
      const row = document.createElement("div");
      row.className = "list-item";
      const left = document.createElement("div");
      const name = document.createElement("div");
      name.textContent = d.device_name || "Device";
      const meta = document.createElement("div");
      meta.className = "muted small";
      meta.textContent = d.client_kind || "web";
      left.append(name, meta);

      const rev = document.createElement("button");
      rev.className = "btn btn-danger btn-sm";
      rev.type = "button";
      rev.textContent = "Revoke";
      rev.addEventListener("click", async () => {
        await apiFetch("/api/pair/devices?id=" + encodeURIComponent(d.id), { method: "DELETE" });
        await loadAppState();
        showToast("Device revoked");
      });
      row.append(left, rev);
      root.appendChild(row);
    });
  }

  function escapeHtml(s) {
    return String(s).replace(/[&<>"']/g, (ch) => (
      { "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" }[ch]
    ));
  }

  function formatBytes(bytes) {
    const n = Number(bytes || 0);
    if (n < 1024) return n + " B";
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + " KB";
    return (n / (1024 * 1024)).toFixed(1) + " MB";
  }

  function formatBackupTime(unixSecs) {
    if (!unixSecs) return "Not backed up yet";
    try {
      return "Last backup: " + new Date(unixSecs * 1000).toLocaleString();
    } catch (_) {
      return "Last backup recorded";
    }
  }

  async function copyText(text, label) {
    if (!text) return;
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(text);
        showToast((label || "Text") + " copied");
        return;
      }
    } catch (_) {
      // Fallback below for plain-HTTP LAN origins.
    }
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch (_) {
      ok = false;
    }
    document.body.removeChild(ta);
    showToast(ok ? (label || "Text") + " copied" : "Select and copy manually");
  }

  function triggerBlobDownload(blob, filename) {
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  function hideRecoveryKeyPanel() {
    const val = $("backup-recovery-value");
    const panel = $("backup-recovery-panel");
    if (val) val.textContent = "";
    if (panel) panel.classList.add("hidden");
  }

  function buildHaSnippet(pullUrl, token) {
    const safeUrl = pullUrl || (window.location.origin + "/api/backup/latest");
    const safeTok = token || "<PASTE_PULL_TOKEN>";
    return [
      "# /config/configuration.yaml",
      "shell_command:",
      "  pull_quack_backup: >-",
      "    sh -c '",
      "    mkdir -p /config/quack_backups &&",
      "    ETAG_FILE=/config/quack_backups/quack.etag &&",
      "    OLD_ETAG=$(cat \"$ETAG_FILE\" 2>/dev/null || true) &&",
      "    HDR_FILE=/config/quack_backups/.headers.tmp &&",
      "    OUT_TMP=/config/quack_backups/.quack-backup.tmp &&",
      "    CODE=$(curl -fsS -D \"$HDR_FILE\" -o \"$OUT_TMP\" -w \"%{http_code}\"",
      "    -H \"Authorization: Bearer " + safeTok + "\"",
      "    ${OLD_ETAG:+-H \"If-None-Match: $OLD_ETAG\"}",
      "    \"" + safeUrl + "\" || echo \"000\") &&",
      "    if [ \"$CODE\" = \"200\" ]; then",
      "      mv \"$OUT_TMP\" /config/quack_backups/quack-latest.quack-backup &&",
      "      grep -i \"^etag:\" \"$HDR_FILE\" | sed -E \"s/^[^:]+:[[:space:]]*//; s/\\r$//\" > \"$ETAG_FILE\";",
      "    elif [ \"$CODE\" = \"304\" ]; then",
      "      rm -f \"$OUT_TMP\";",
      "    else",
      "      rm -f \"$OUT_TMP\"; exit 1;",
      "    fi &&",
      "    rm -f \"$HDR_FILE\"",
      "    '",
    ].join("\n");
  }

  function renderVoiceMemory(memory) {
    const available = memory?.available === true;
    const enabled = memory?.enabled === true;
    const room = enabled || memory?.room_listening === true;
    $("voice-memory-status").textContent = !memory ? "Checking…" : enabled ? "Personal + room" : room ? "Room only" : "Off";
    const roomButton = $("btn-voice-memory-room");
    roomButton.classList.toggle("hidden", room && !enabled);
    roomButton.disabled = state.voiceMemoryBusy || !memory;
    const personalButton = $("btn-voice-memory-personal");
    personalButton.classList.toggle("hidden", enabled);
    personalButton.disabled = state.voiceMemoryBusy || !available;
    const pauseButton = $("btn-voice-memory-pause");
    pauseButton.classList.toggle("hidden", !room);
    pauseButton.disabled = state.voiceMemoryBusy;
    $("voice-memory-unavailable").classList.toggle("hidden", !memory || available);
    $("btn-voice-memory-erase").disabled = state.voiceMemoryBusy || !memory;
    $("btn-voice-memory-forget-me").disabled = state.voiceMemoryBusy || !memory;
    $("btn-voice-memory-confirm").disabled = state.voiceMemoryBusy;
    $("btn-voice-memory-cancel").disabled = state.voiceMemoryBusy;

    const consent = enabled && available ? memory.consent : "idle";
    const awaiting = ["armed", "listening", "confirm"].includes(consent);
    const messages = {
      idle: "Unknown voices are never added automatically.",
      armed: "Make one request as usual. You have 90 seconds to make the request and confirm.",
      listening: "Waiting for the request to finish.",
      confirm: "Did you just make that request? Confirm only if it was you.",
    };
    const consentButton = $("btn-voice-consent");
    const erasing = !$("voice-memory-confirm").classList.contains("hidden");
    const request = enabled ? memory.private_request : null;
    const privatePending = Boolean(request) && request !== state.decidedVoiceRequest && !erasing;
    $("voice-memory-actions").classList.toggle("hidden", awaiting || privatePending || erasing);
    $("voice-consent-panel").classList.toggle("hidden", !enabled || !available || privatePending || erasing);
    $("voice-private-panel").classList.toggle("hidden", !privatePending);
    $("btn-voice-private-allow").disabled = state.voiceMemoryBusy;
    $("btn-voice-private-deny").disabled = state.voiceMemoryBusy;
    $("voice-consent-status").textContent = messages[consent] || messages.idle;
    consentButton.textContent = consent === "confirm" ? "That was me" : "Learn my voice";
    consentButton.classList.toggle("hidden", awaiting && consent !== "confirm");
    consentButton.disabled = state.voiceMemoryBusy;
    const cancel = $("btn-voice-consent-cancel");
    cancel.classList.toggle("hidden", !awaiting);
    cancel.disabled = state.voiceMemoryBusy;

    if (awaiting && !state.voiceConsentDeadline) {
      state.voiceConsentDeadline = Date.now() + 95000;
    } else if (!awaiting) {
      state.voiceConsentDeadline = 0;
    }

    if (shouldPollVoiceMemory() && !state.voiceMemoryBusy) {
      if (!state.voiceMemoryTimer) {
        state.voiceMemoryTimer = setTimeout(refreshVoiceMemory, 1500);
      }
    } else {
      clearTimeout(state.voiceMemoryTimer);
      state.voiceMemoryTimer = null;
    }
  }

  function shouldPollVoiceMemory() {
    return state.paired && !document.hidden && (
      state.voiceConsentDeadline
      || (state.activeTab === "accounts" && state.snapshot?.voice_memory?.enabled)
    );
  }

  async function refreshVoiceMemory() {
    state.voiceMemoryTimer = null;
    if (state.voiceMemoryBusy || !shouldPollVoiceMemory()) return;
    const previous = state.snapshot?.voice_memory;
    try {
      const memory = await apiFetch("/api/voice-memory");
      if (state.voiceMemoryBusy || previous !== state.snapshot?.voice_memory) return;
      if (state.voiceConsentDeadline && (memory.consent === "idle" || Date.now() >= state.voiceConsentDeadline)) {
        memory.consent = "idle";
        showToast("Voice learning ended. Try again when you're ready.");
      }
      state.snapshot.voice_memory = memory;
      renderVoiceMemory(memory);
    } catch (err) {
      if (err.status === 401) {
        setPairedUi(false);
        clearTimeout(state.voiceMemoryTimer);
        state.voiceConsentDeadline = 0;
      } else if (!state.voiceMemoryBusy && previous === state.snapshot?.voice_memory) {
        state.snapshot.voice_memory = { ...previous, private_request: null };
        renderVoiceMemory(state.snapshot.voice_memory);
      }
    }
  }

  function showVoiceMemoryConfirmation(action) {
    const focusAction = action || state.voiceEraseAction;
    state.voiceEraseAction = action;
    const forget = focusAction === "forget_me";
    const trigger = forget ? $("btn-voice-memory-forget-me") : $("btn-voice-memory-erase");
    trigger.setAttribute("aria-expanded", action ? "true" : "false");
    $("voice-memory-erase-warning").classList.toggle("hidden", forget);
    $("voice-memory-forget-warning").classList.toggle("hidden", !forget);
    $("btn-voice-memory-confirm").textContent = forget ? "Forget me on this display" : "Erase and turn off";
    $("voice-memory-confirm").classList.toggle("hidden", !action);
    renderVoiceMemory(state.snapshot?.voice_memory);
    (action ? $("btn-voice-memory-cancel") : trigger).focus();
  }

  async function changeVoiceMemory(action, request) {
    if (state.voiceMemoryBusy || (request && request === state.decidedVoiceRequest)) return;
    state.voiceMemoryBusy = true;
    renderVoiceMemory(state.snapshot?.voice_memory);
    try {
      const memory = await apiFetch("/api/voice-memory", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action, request }),
      });
      if (request) state.decidedVoiceRequest = request;
      state.snapshot.voice_memory = memory;
      if (action === "erase") showToast("Voice memory erased");
      if (action === "forget_me") showToast("Personal voice memory removed from this display");
      if (action === "confirm") showToast("Voice learning confirmed");
      if (action === "allow_private") showToast("Memory allowed for this request");
      if (action === "deny_private") showToast("Memory declined for this request");
    } catch (err) {
      if (request && err.status === 409) state.decidedVoiceRequest = request;
      showToast(err.message);
      await loadAppState();
    } finally {
      state.voiceMemoryBusy = false;
      renderVoiceMemory(state.snapshot?.voice_memory);
      if (action === "erase" || action === "forget_me") showVoiceMemoryConfirmation(null);
    }
  }

  function renderBackupStatus(status) {
    state.backupStatus = status;
    const badge = $("backup-ha-badge");
    const summary = $("backup-status-summary");
    if (!badge || !summary) return;

    if (status.pull_token_configured) {
      badge.textContent = "HA Auto-Pull";
      badge.className = "pill pill-sage";
    } else if (status.recovery_key_initialized) {
      badge.textContent = "Key Ready";
      badge.className = "pill pill-gold";
    } else {
      badge.textContent = "Manual";
      badge.className = "pill";
    }

    const parts = [
      formatBackupTime(status.last_backup_at_unix),
      (status.tracked_files ?? 0) + " files (~" + formatBytes(status.estimated_bytes) + ")",
      "HA auto-pull: " + (status.pull_token_configured ? "Configured" : "Not configured"),
    ];
    summary.textContent = parts.join(" · ");
  }

  async function loadBackupStatus() {
    try {
      const status = await apiFetch("/api/backup/status");
      renderBackupStatus(status);
    } catch (_) {
      const summary = $("backup-status-summary");
      if (summary) summary.textContent = "Backup status unavailable";
    }
  }

  async function revealRecoveryKey() {
    const btn = $("btn-backup-recovery-key");
    btn.disabled = true;
    try {
      const res = await apiFetch("/api/backup/recovery-key", { method: "POST" });
      $("backup-recovery-value").textContent = res.recovery_key || "";
      $("backup-recovery-panel").classList.remove("hidden");
      await loadBackupStatus();
    } catch (err) {
      showToast("Failed to load Recovery Key: " + err.message);
    } finally {
      btn.disabled = false;
    }
  }

  async function generateHaPullToken() {
    const btn = $("btn-backup-pull-token");
    btn.disabled = true;
    try {
      const res = await apiFetch("/api/backup/pull-token", { method: "POST" });
      $("backup-pull-token-value").textContent = res.pull_token || "";
      $("backup-ha-snippet").textContent = buildHaSnippet(res.pull_url, res.pull_token);
      $("backup-ha-token-panel").classList.remove("hidden");
      await loadBackupStatus();
      showToast("HA pull token generated");
    } catch (err) {
      showToast("Token generation failed: " + err.message);
    } finally {
      btn.disabled = false;
    }
  }

  async function downloadBackupNow() {
    const btn = $("btn-backup-download");
    btn.disabled = true;
    try {
      const res = await fetch("/api/backup/latest", { credentials: "same-origin" });
      if (!res.ok) {
        let msg = "HTTP " + res.status;
        try {
          const j = await res.json();
          if (j && j.error) msg = j.error;
        } catch (_) {}
        throw new Error(msg);
      }
      const blob = await res.blob();
      triggerBlobDownload(blob, "quack-backup.quack-backup");
      await loadBackupStatus();
      showToast("Encrypted backup downloaded");
    } catch (err) {
      showToast("Download failed: " + err.message);
    } finally {
      btn.disabled = false;
    }
  }

  async function restoreBackupFromFile() {
    const keyInput = $("backup-restore-key");
    const fileInput = $("backup-restore-file");
    const resultEl = $("backup-restore-result");
    const btn = $("btn-backup-restore");

    const key = (keyInput.value || "").trim();
    const file = fileInput.files && fileInput.files[0];
    resultEl.classList.remove("hidden", "error-text", "success-text");

    if (!key) {
      resultEl.classList.add("error-text");
      resultEl.textContent = "Enter your Emergency Kit Recovery Key first.";
      return;
    }
    if (!file) {
      resultEl.classList.add("error-text");
      resultEl.textContent = "Choose a .quack-backup file to restore.";
      return;
    }

    btn.disabled = true;
    resultEl.classList.add("muted");
    resultEl.textContent = "Decrypting and restoring backup...";
    try {
      const buf = await file.arrayBuffer();
      const res = await apiFetch("/api/backup/restore", {
        method: "POST",
        headers: {
          "Content-Type": "application/octet-stream",
          "X-Quack-Recovery-Key": key,
        },
        body: buf,
      });
      keyInput.value = "";
      fileInput.value = "";
      $("backup-restore-filename").textContent = "No file selected";
      const summary = res.summary || {};
      const count = summary.restored_files ?? 0;
      const restartNote = summary.restart_recommended ? " Restart unit service to apply restored config." : "";
      resultEl.classList.remove("muted");
      resultEl.classList.add("success-text");
      resultEl.textContent = "Restored " + count + " files." + restartNote;
      showToast("Backup restored (" + count + " files)");
      await loadAppState();
    } catch (err) {
      resultEl.classList.remove("muted");
      resultEl.classList.add("error-text");
      resultEl.textContent = "Restore failed: " + err.message;
      showToast("Restore failed: " + err.message);
    } finally {
      btn.disabled = false;
    }
  }

  async function loadAppState() {
    try {
      const info = await apiFetch("/api/info");
      state.info = info;
      $("unit-name").textContent = info.name || "Quack";
      $("unit-subtitle").textContent = info.friendly_url || "Local Companion";
      $("pair-unit-name").textContent = info.name || "Quack";
      $("pair-btn-name").textContent = info.name || "Quack";

      if (!info.paired) {
        setPairedUi(false);
        return;
      }
      const data = await apiFetch("/api/state");
      setPairedUi(true);
      renderState(data);
      loadBackupStatus();
    } catch (err) {
      if (err.status === 401) {
        setPairedUi(false);
      } else {
        showToast("Sync error: " + err.message);
      }
    }
  }

  function switchTab(name) {
    state.activeTab = name;
    if (name !== "accounts" && state.snapshot?.voice_memory) {
      state.snapshot.voice_memory = { ...state.snapshot.voice_memory, private_request: null };
    }
    renderVoiceMemory(state.snapshot?.voice_memory);
    document.querySelectorAll(".tab-panel").forEach((p) => {
      p.classList.toggle("hidden", p.id !== "tab-" + name);
    });
    document.querySelectorAll(".tab-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.tab === name);
    });
    if (name !== "accounts") {
      hideRecoveryKeyPanel();
    }
    if (name === "photos") {
      loadSyncedPhotos();
    } else if (name === "stage") {
      searchSounds();
    } else if (name === "accounts") {
      loadBackupStatus();
    }
  }

  function bindEvents() {
    $("pair-device-name").value = defaultDeviceName();

    if (window.QuackNative) {
      $("btn-switch-unit").classList.remove("hidden");
      $("ios-photokit-bar").classList.remove("hidden");
      $("btn-switch-unit").addEventListener("click", () => {
        if (typeof window.QuackNative.switchUnit === "function") {
          window.QuackNative.switchUnit();
        }
      });
      $("btn-ios-album").addEventListener("click", () => {
        if (typeof window.QuackNative.pickPhotoAlbum === "function") {
          window.QuackNative.pickPhotoAlbum();
        }
      });
      $("btn-ios-picks").addEventListener("click", () => {
        if (typeof window.QuackNative.pickPhotos === "function") {
          window.QuackNative.pickPhotos();
        }
      });
      if (typeof window.QuackNative.syncCalendarEvents === "function") {
        $("ios-eventkit-bar").classList.remove("hidden");
        $("btn-ios-eventkit").addEventListener("click", () => {
          window.QuackNative.syncCalendarEvents();
        });
      }
    }

    $("btn-refresh").addEventListener("click", loadAppState);
    $("btn-pair-request").addEventListener("click", requestTapPairing);
    $("btn-pair-cancel").addEventListener("click", () => {
      stopPairPoll();
      $("pair-pending").classList.add("hidden");
      $("pair-idle").classList.remove("hidden");
    });
    $("btn-manual-claim").addEventListener("click", () => {
      claimQrCode($("manual-pair-code").value);
    });

    document.querySelectorAll(".tab-btn").forEach((btn) => {
      btn.addEventListener("click", () => switchTab(btn.dataset.tab));
    });

    document.querySelectorAll("[data-focus]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        await invokeTool("focus.set", { mode: btn.dataset.focus });
        await loadAppState();
      });
    });

    document.querySelectorAll("[data-orient]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        await invokeTool("display.orientation_set", { mode: btn.dataset.orient });
        await loadAppState();
      });
    });

    document.querySelectorAll("[data-clock]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        await invokeTool("settings.patch", { clock_face: btn.dataset.clock });
        await loadAppState();
      });
    });

    document.querySelectorAll("[data-accent]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const accent = btn.dataset.accent;
        applyAccentPreset(accent);
        try {
          await invokeTool("settings.patch", { accent });
          await loadAppState();
        } catch (err) {
          showToast("Accent update failed: " + err.message);
        }
      });
    });

    $("range-volume").addEventListener("input", () => {
      $("val-volume").textContent = $("range-volume").value + "%";
    });
    $("range-volume").addEventListener("change", async () => {
      await invokeTool("settings.patch", { volume: Number($("range-volume").value) });
    });

    $("range-brightness").addEventListener("input", () => {
      $("val-brightness").textContent = $("range-brightness").value + "%";
    });
    $("range-brightness").addEventListener("change", async () => {
      await invokeTool("settings.patch", { brightness: Number($("range-brightness").value) });
    });

    $("btn-mute").addEventListener("click", async () => {
      const curMuted = Boolean(
        state.snapshot && state.snapshot.settings && state.snapshot.settings.settings && state.snapshot.settings.settings.muted
      );
      await invokeTool("settings.patch", { muted: !curMuted });
      await loadAppState();
    });

    document.querySelectorAll("[data-timer-secs]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        await invokeTool("timer.set", { duration_secs: Number(btn.dataset.timerSecs) });
        await loadAppState();
        showToast("Timer started");
      });
    });

    $("photo-file-input").addEventListener("change", async (e) => {
      await uploadPhotoFiles(e.target.files);
      e.target.value = "";
    });
    $("btn-refresh-synced").addEventListener("click", loadSyncedPhotos);
    $("btn-screensaver-start").addEventListener("click", async () => {
      await invokeTool("screensaver.start", {});
      showToast("Photo frame started");
    });
    $("btn-screensaver-next").addEventListener("click", async () => {
      await invokeTool("screensaver.next", {});
    });
    $("btn-screensaver-stop").addEventListener("click", async () => {
      await invokeTool("screensaver.stop", {});
    });
    $("btn-sync-albums").addEventListener("click", async () => {
      await invokeTool("screensaver.sync_now", {});
      await loadAppState();
      showToast("Albums synced");
    });
    $("form-add-album").addEventListener("submit", async (e) => {
      e.preventDefault();
      await invokeTool("screensaver.add_album", {
        label: $("shared-album-label").value.trim(),
        url_or_token: $("shared-album-url").value.trim(),
      });
      $("shared-album-label").value = "";
      $("shared-album-url").value = "";
      await loadAppState();
      showToast("Album linked");
    });

    $("toggle-char-visible").addEventListener("change", async () => {
      await invokeTool("settings.patch", { character_visible: $("toggle-char-visible").checked });
      await loadAppState();
    });

    $("form-add-family-event").addEventListener("submit", async (e) => {
      e.preventDefault();
      const title = $("family-event-title").value.trim();
      const kind = $("family-event-kind").value;
      const month = Number($("family-event-month").value);
      const day = Number($("family-event-day").value);
      const yearRaw = $("family-event-year").value.trim();
      const year = yearRaw ? Number(yearRaw) : null;
      const share = $("family-event-share").checked;
      try {
        await apiFetch("/api/family/events", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            title,
            kind,
            month,
            day,
            year,
            recurring_yearly: true,
            share_with_linked: share,
          }),
        });
        $("family-event-title").value = "";
        $("family-event-month").value = "";
        $("family-event-day").value = "";
        $("family-event-year").value = "";
        await loadAppState();
        showToast("Event saved");
      } catch (err) {
        showToast("Save failed: " + err.message);
      }
    });

    $("form-send-family-note").addEventListener("submit", async (e) => {
      e.preventDefault();
      const peerId = $("family-note-peer").value;
      const text = $("family-note-text").value.trim();
      if (!peerId || !text) return;
      const btn = $("btn-send-family-note");
      btn.disabled = true;
      try {
        await apiFetch("/api/family/notes/send", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ peer_id: peerId, text }),
        });
        $("family-note-text").value = "";
        showToast("Note sent");
      } catch (err) {
        showToast("Send failed: " + err.message);
      } finally {
        btn.disabled = false;
      }
    });

    $("btn-create-invite").addEventListener("click", async () => {
      const btn = $("btn-create-invite");
      btn.disabled = true;
      try {
        const res = await apiFetch("/api/link/invite", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ scope: $("invite-scope").value }),
        });
        $("invite-code-value").textContent = res.code || "";
        const urlEl = $("invite-url-value");
        const copyUrlBtn = $("btn-copy-invite-url");
        if (res.invite_url) {
          urlEl.textContent = res.invite_url;
          urlEl.classList.remove("hidden");
          copyUrlBtn.classList.remove("hidden");
        } else {
          urlEl.textContent = "";
          urlEl.classList.add("hidden");
          copyUrlBtn.classList.add("hidden");
        }
        $("invite-result-panel").classList.remove("hidden");
        showToast("Invite created");
      } catch (err) {
        showToast("Invite failed: " + err.message);
      } finally {
        btn.disabled = false;
      }
    });

    $("btn-copy-invite-code").addEventListener("click", () => {
      copyText($("invite-code-value").textContent, "Invite Code");
    });
    $("btn-copy-invite-url").addEventListener("click", () => {
      copyText($("invite-url-value").textContent, "Invite URL");
    });

    $("form-link-join").addEventListener("submit", async (e) => {
      e.preventDefault();
      const peerUrl = $("join-peer-url").value.trim();
      const inviteCode = $("join-invite-code").value.trim();
      const peerName = $("join-peer-name").value.trim();
      const scope = $("join-scope").value;
      if (!peerUrl || !inviteCode) return;
      try {
        await apiFetch("/api/link/join", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            peer_url: peerUrl,
            invite_code: inviteCode,
            peer_name: peerName || null,
            scope,
          }),
        });
        $("join-peer-url").value = "";
        $("join-invite-code").value = "";
        $("join-peer-name").value = "";
        await loadAppState();
        showToast("Unit linked");
      } catch (err) {
        showToast("Link failed: " + err.message);
      }
    });

    $("btn-link-sync-all").addEventListener("click", async () => {
      const btn = $("btn-link-sync-all");
      btn.disabled = true;
      try {
        await apiFetch("/api/link/sync", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({}),
        });
        await loadAppState();
        showToast("Linked units synced");
      } catch (err) {
        showToast("Sync failed: " + err.message);
      } finally {
        btn.disabled = false;
      }
    });

    $("btn-save-shared-albums").addEventListener("click", async () => {
      const albums = [];
      document.querySelectorAll("#shared-albums-list input[type='checkbox'][data-shared-slug]").forEach((cb) => {
        if (cb.checked && cb.dataset.sharedSlug) {
          albums.push(cb.dataset.sharedSlug);
        }
      });
      try {
        await apiFetch("/api/link/shared-albums", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ albums }),
        });
        await loadAppState();
        showToast("Shared albums saved");
      } catch (err) {
        showToast("Save failed: " + err.message);
      }
    });

    $("btn-sounds-search").addEventListener("click", searchSounds);
    $("btn-sounds-close").addEventListener("click", async () => {
      await invokeTool("sounds.close", {});
    });

    document.addEventListener("visibilitychange", () => {
      if (document.hidden && state.snapshot?.voice_memory) {
        state.snapshot.voice_memory = { ...state.snapshot.voice_memory, private_request: null };
      }
      renderVoiceMemory(state.snapshot?.voice_memory);
    });
    for (const [button, action] of [["btn-voice-private-allow", "allow_private"], ["btn-voice-private-deny", "deny_private"]]) {
      $(button).addEventListener("click", () => {
        const request = state.snapshot?.voice_memory?.private_request;
        if (request) changeVoiceMemory(action, request);
      });
    }

    $("btn-voice-consent").addEventListener("click", () => {
      const action = state.snapshot?.voice_memory?.consent === "confirm" ? "confirm" : "arm";
      changeVoiceMemory(action);
    });
    $("btn-voice-consent-cancel").addEventListener("click", () => changeVoiceMemory("cancel"));
    $("btn-voice-memory-room").addEventListener("click", () => changeVoiceMemory("room"));
    $("btn-voice-memory-personal").addEventListener("click", () => changeVoiceMemory("enable"));
    $("btn-voice-memory-pause").addEventListener("click", () => changeVoiceMemory("pause"));
    $("btn-voice-memory-erase").addEventListener("click", () => showVoiceMemoryConfirmation("erase"));
    $("btn-voice-memory-forget-me").addEventListener("click", () => showVoiceMemoryConfirmation("forget_me"));
    $("btn-voice-memory-cancel").addEventListener("click", () => showVoiceMemoryConfirmation(null));
    $("btn-voice-memory-confirm").addEventListener("click", () => {
      if (state.voiceEraseAction) changeVoiceMemory(state.voiceEraseAction);
    });

    $("btn-backup-download").addEventListener("click", downloadBackupNow);
    $("btn-backup-recovery-key").addEventListener("click", revealRecoveryKey);
    $("btn-backup-hide-key").addEventListener("click", hideRecoveryKeyPanel);
    $("btn-backup-copy-key").addEventListener("click", () => {
      copyText($("backup-recovery-value").textContent, "Recovery Key");
    });
    $("btn-backup-save-key").addEventListener("click", () => {
      const key = $("backup-recovery-value").textContent.trim();
      if (!key) return;
      const unit = (state.info && state.info.name) || "Quack";
      const content = [
        "Project Quack Emergency Recovery Kit",
        "Unit: " + unit,
        "Created: " + new Date().toISOString(),
        "",
        "RECOVERY_KEY=" + key,
        "",
        "Keep this key safe. It is required to decrypt .quack-backup archives.",
      ].join("\n");
      triggerBlobDownload(new Blob([content], { type: "text/plain;charset=utf-8" }), "quack-recovery-key.txt");
      showToast("Saved quack-recovery-key.txt");
    });
    $("btn-backup-pull-token").addEventListener("click", generateHaPullToken);
    $("btn-backup-copy-token").addEventListener("click", () => {
      copyText($("backup-pull-token-value").textContent, "HA Pull Token");
    });
    $("btn-backup-copy-snippet").addEventListener("click", () => {
      copyText($("backup-ha-snippet").textContent, "HA Snippet");
    });
    $("backup-restore-file").addEventListener("change", (e) => {
      const f = e.target.files && e.target.files[0];
      $("backup-restore-filename").textContent = f ? (f.name + " (" + formatBytes(f.size) + ")") : "No file selected";
    });
    $("btn-backup-restore").addEventListener("click", restoreBackupFromFile);
  }

  async function init() {
    bindEvents();
    const url = new URL(window.location.href);
    const linkCode = url.searchParams.get("link");
    if (linkCode) {
      state.pendingLinkCode = linkCode.trim();
      url.searchParams.delete("link");
      history.replaceState(null, "", url.pathname + (url.search ? url.search : "") + url.hash);
    }

    const pairCode = url.searchParams.get("pair");
    if (pairCode) {
      url.searchParams.delete("pair");
      history.replaceState(null, "", url.pathname + (url.search ? url.search : "") + url.hash);
      await loadAppState();
      await claimQrCode(pairCode);
      if (state.paired && state.pendingLinkCode) {
        $("join-invite-code").value = state.pendingLinkCode;
        state.pendingLinkCode = null;
        switchTab("family");
      }
      return;
    }

    const oauthCode = url.searchParams.get("code");
    const oauthState = url.searchParams.get("state") || sessionStorage.getItem("quack_oauth_state");
    const oauthProvider = url.searchParams.get("oauth_provider") || sessionStorage.getItem("quack_oauth_provider");
    if (oauthCode && oauthState && oauthProvider) {
      url.searchParams.delete("code");
      url.searchParams.delete("state");
      url.searchParams.delete("oauth_provider");
      history.replaceState(null, "", url.pathname + (url.search ? url.search : "") + url.hash);
      sessionStorage.removeItem("quack_oauth_state");
      sessionStorage.removeItem("quack_oauth_provider");
      try {
        await apiFetch("/api/auth/oauth/exchange", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ provider: oauthProvider, state: oauthState, code: oauthCode }),
        });
        showToast(oauthProvider + " connected");
      } catch (err) {
        showToast("OAuth failed: " + err.message);
      }
    }

    await loadAppState();
    if (state.paired && state.pendingLinkCode) {
      $("join-invite-code").value = state.pendingLinkCode;
      state.pendingLinkCode = null;
      switchTab("family");
    }
  }

  document.addEventListener("DOMContentLoaded", init);
})();
