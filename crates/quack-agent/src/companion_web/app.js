// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

(function () {
  "use strict";

  const MAX_UPLOAD_EDGE = 2048;
  const MAX_UPLOAD_BYTES = 10 * 1024 * 1024;
  const JPEG_QUALITY = 0.88;

  const state = {
    info: null,
    paired: false,
    snapshot: null,
    backupStatus: null,
    youtubePolicy: null,
    pinnedMusic: null,
    voiceMemoryBusy: false,
    voiceEraseAction: null,
    voiceMemoryTimer: null,
    voiceConsentDeadline: 0,
    decidedVoiceRequest: null,
    pollTimer: null,
    activeTab: "home",
    pendingLinkCode: null,
    addAlbumOpen: false,
    addAlbumMode: "shared",
    expandedAlbumSlug: null,
    confirmRemoveAlbumId: null,
    albumAssetsCache: new Map(), // slug -> assets[]
    uploadTargetAlbum: null,     // { slug, label } for "Add More Photos"
    suggestedLanguage: null,     // { code, label } from pairing response
  };

  const LANGUAGE_LABELS = {
    en: "English",
    he: "Hebrew",
    iw: "Hebrew",
    ru: "Russian",
    it: "Italian",
    fr: "French",
    de: "German",
    es: "Spanish",
    ja: "Japanese",
    ko: "Korean",
    zh: "Chinese",
    ar: "Arabic",
    pt: "Portuguese",
    nl: "Dutch",
    pl: "Polish",
    uk: "Ukrainian",
    tr: "Turkish",
    sv: "Swedish",
    no: "Norwegian",
    da: "Danish",
    fi: "Finnish",
    el: "Greek",
    cs: "Czech",
    hu: "Hungarian",
    ro: "Romanian",
    th: "Thai",
    vi: "Vietnamese",
    id: "Indonesian",
    hi: "Hindi",
  };

  const ACCENT_PRESETS = {
    citrus: { accent: "#64d6ef", onAccent: "#263337", dim: "rgba(100, 214, 239, 0.14)" },
    alabaster: { accent: "#ffd859", onAccent: "#2b2410", dim: "rgba(255, 216, 89, 0.16)" },
    lagoon: { accent: "#ff9a76", onAccent: "#29100b", dim: "rgba(255, 154, 118, 0.16)" },
    ivory: { accent: "#efe9df", onAccent: "#0b0c0f", dim: "rgba(239, 233, 223, 0.12)" },
    sage: { accent: "#7cc4a0", onAccent: "#0b0c0f", dim: "rgba(124, 196, 160, 0.14)" },
    glacier: { accent: "#84b8e8", onAccent: "#0b0c0f", dim: "rgba(132, 184, 232, 0.14)" },
    amber: { accent: "#dfb46c", onAccent: "#0b0c0f", dim: "rgba(223, 180, 108, 0.14)" },
    terracotta: { accent: "#e0866c", onAccent: "#0b0c0f", dim: "rgba(224, 134, 108, 0.14)" },
  };

  const $ = (id) => document.getElementById(id);

  function applyAccentPreset(rawPreset) {
    const key = String(rawPreset || "citrus").trim().toLowerCase();
    const presetKey = Object.prototype.hasOwnProperty.call(ACCENT_PRESETS, key) ? key : "citrus";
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

  function showToast(msg, kind) {
    const el = $("toast");
    if (!el) return;
    el.textContent = String(msg || "");
    el.classList.remove("hidden", "toast-error", "toast-ok");
    if (kind === "error") el.classList.add("toast-error");
    else if (kind === "ok") el.classList.add("toast-ok");
    clearTimeout(showToast._t);
    showToast._t = setTimeout(() => el.classList.add("hidden"), kind === "error" ? 4200 : 2800);
  }

  function setButtonLoading(btn, loading) {
    if (!btn) return;
    btn.disabled = Boolean(loading);
    btn.classList.toggle("is-loading", Boolean(loading));
    btn.setAttribute("aria-busy", loading ? "true" : "false");
  }

  async function runAction(btn, fn, opts) {
    const errorPrefix = (opts && opts.errorPrefix) || "";
    const silent401 = Boolean(opts && opts.silent401);
    setButtonLoading(btn, true);
    try {
      return await fn();
    } catch (err) {
      if (err && err.status === 401 && silent401) {
        return undefined;
      }
      const msg = (err && err.message) ? err.message : "Something went wrong";
      showToast(errorPrefix ? (errorPrefix + ": " + msg) : msg, "error");
      return undefined;
    } finally {
      setButtonLoading(btn, false);
    }
  }

  function handleSessionExpired(message) {
    const wasPaired = state.paired;
    stopPairPoll();
    clearTimeout(state.voiceMemoryTimer);
    state.voiceMemoryTimer = null;
    state.voiceConsentDeadline = 0;
    state.suggestedLanguage = null;
    setPairedUi(false);
    const banner = $("session-expired-banner");
    const msgEl = $("session-expired-message");
    if (banner && wasPaired) {
      if (msgEl) {
        msgEl.textContent = message || "Pair this phone again to reconnect to your display.";
      }
      banner.classList.remove("hidden");
    }
  }

  function clearSessionExpiredBanner() {
    const banner = $("session-expired-banner");
    if (banner) banner.classList.add("hidden");
  }

  function extractErrorMessage(json, status) {
    if (json && typeof json.error === "string" && json.error.trim()) {
      return json.error.trim();
    }
    if (json && json.error && typeof json.error.message === "string") {
      return json.error.message.trim();
    }
    if (json && json.result && typeof json.result.error === "string") {
      return json.result.error.trim();
    }
    return "Request failed (HTTP " + status + ")";
  }

  async function apiFetch(path, opts) {
    const options = opts || {};
    const skipAuthReset = Boolean(options._skipAuthReset);
    const fetchOpts = Object.assign({ credentials: "same-origin" }, options);
    delete fetchOpts._skipAuthReset;

    let res;
    try {
      res = await fetch(path, fetchOpts);
    } catch (networkErr) {
      const err = new Error("Cannot reach display. Check your Wi-Fi connection.");
      err.cause = networkErr;
      err.status = 0;
      throw err;
    }

    const text = await res.text();
    let json = null;
    try {
      json = text ? JSON.parse(text) : {};
    } catch (_) {
      json = { error: text };
    }
    if (!res.ok) {
      const err = new Error(extractErrorMessage(json, res.status));
      err.status = res.status;
      err.body = json;
      if (res.status === 401 && !skipAuthReset) {
        handleSessionExpired(err.message);
      }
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
    if (res && res.ok === false) {
      const err = new Error(extractErrorMessage(res, 400));
      err.status = 400;
      err.body = res;
      throw err;
    }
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
    if (paired) {
      clearSessionExpiredBanner();
    }
  }

  function showPairError(msg) {
    const el = $("pair-error");
    if (!el) return;
    if (!msg) {
      el.textContent = "";
      el.classList.add("hidden");
    } else {
      el.textContent = msg;
      el.classList.remove("hidden");
    }
  }

  function detectDeviceLocalePayload() {
    const languages = [];
    if (Array.isArray(navigator.languages) && navigator.languages.length) {
      for (const tag of navigator.languages) {
        if (typeof tag === "string" && tag.trim()) languages.push(tag.trim());
      }
    } else if (typeof navigator.language === "string" && navigator.language.trim()) {
      languages.push(navigator.language.trim());
    }
    let timeZone = "";
    try {
      timeZone = Intl.DateTimeFormat().resolvedOptions().timeZone || "";
    } catch (_) {
      timeZone = "";
    }
    const payload = { languages, time_zone: timeZone };
    if (
      window.QuackNative &&
      Array.isArray(window.QuackNative.preferredLanguages) &&
      window.QuackNative.preferredLanguages.length
    ) {
      payload.preferred_languages = window.QuackNative.preferredLanguages
        .filter((t) => typeof t === "string" && t.trim())
        .map((t) => t.trim());
    }
    return payload;
  }

  function formatSpokenLanguages(spoken) {
    const list = Array.isArray(spoken) && spoken.length ? spoken : ["en"];
    return list
      .map((code) => {
        const base = String(code || "").trim().toLowerCase().split(/[-_]/)[0];
        return LANGUAGE_LABELS[base] || (base ? base.toUpperCase() : "English");
      })
      .join(", ");
  }

  function renderLocaleSuggestionChip(locale) {
    const chip = $("locale-suggestion-chip");
    if (!chip) return;
    const suggestion = state.suggestedLanguage;
    const spoken = Array.isArray(locale && locale.spoken_languages) && locale.spoken_languages.length
      ? locale.spoken_languages.map((c) => String(c || "").trim().toLowerCase())
      : ["en"];
    const sugCode = suggestion && suggestion.code ? String(suggestion.code).trim().toLowerCase() : "";
    if (!sugCode || spoken.length >= 4 || spoken.includes(sugCode)) {
      chip.classList.add("hidden");
      return;
    }
    const label = suggestion.label || LANGUAGE_LABELS[sugCode] || sugCode.toUpperCase();
    const textEl = $("locale-suggestion-text");
    const addBtn = $("btn-locale-suggestion-add");
    if (textEl) {
      textEl.textContent = "Listening in " + formatSpokenLanguages(spoken);
    }
    if (addBtn) {
      addBtn.textContent = "+ Add " + label;
    }
    chip.classList.remove("hidden");
  }

  async function acceptLocaleSuggestion() {
    const suggestion = state.suggestedLanguage;
    if (!suggestion || !suggestion.code) return;
    const btn = $("btn-locale-suggestion-add");
    await runAction(btn, async () => {
      const currentSettings = (state.snapshot && state.snapshot.settings && state.snapshot.settings.settings) || {};
      const currentLocale = currentSettings.locale || {
        ui_language: "en",
        spoken_languages: ["en"],
        follow_spoken_language: true,
      };
      const code = String(suggestion.code).trim().toLowerCase();
      const spoken = Array.isArray(currentLocale.spoken_languages) && currentLocale.spoken_languages.length
        ? currentLocale.spoken_languages.slice()
        : ["en"];
      if (!spoken.includes(code) && spoken.length < 4) {
        spoken.push(code);
      }
      await invokeTool("settings.patch", {
        locale: {
          ui_language: currentLocale.ui_language || "en",
          spoken_languages: spoken,
          follow_spoken_language: currentLocale.follow_spoken_language !== false,
        },
      });
      const label = suggestion.label || LANGUAGE_LABELS[code] || code.toUpperCase();
      state.suggestedLanguage = null;
      await loadAppState();
      showToast("Added " + label + " to spoken languages", "ok");
    }, { errorPrefix: "Language update failed" });
  }

  async function claimQrCode(code, triggerBtn) {
    const clean = (code || "").trim();
    if (!clean) {
      showPairError("Enter a pairing code first.");
      return;
    }
    showPairError("");
    setButtonLoading(triggerBtn, true);
    try {
      const headers = { "Content-Type": "application/json" };
      if (window.QuackNative) {
        headers["X-Quack-Client"] = "ios-native";
      }
      const res = await apiFetch("/api/pair/claim", {
        method: "POST",
        headers,
        _skipAuthReset: true,
        body: JSON.stringify(Object.assign({
          code: clean,
          device_name: $("pair-device-name").value.trim() || defaultDeviceName(),
          client_kind: window.QuackNative ? "ios" : "web",
        }, detectDeviceLocalePayload())),
      });
      if (res && res.token && window.QuackNative) {
        await window.QuackNative.storeBearerToken?.(res.token);
      }
      state.suggestedLanguage = (res && res.suggested_language && res.suggested_language.code)
        ? res.suggested_language
        : null;
      clearSessionExpiredBanner();
      await loadAppState();
      showToast("Paired with " + ((state.info && state.info.name) || "Quack"), "ok");
    } catch (err) {
      showPairError("QR pairing failed: " + err.message);
    } finally {
      setButtonLoading(triggerBtn, false);
    }
  }

  async function requestTapPairing() {
    showPairError("");
    const btn = $("btn-pair-request");
    setButtonLoading(btn, true);
    try {
      const res = await apiFetch("/api/pair/request", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        _skipAuthReset: true,
        body: JSON.stringify(Object.assign({
          device_name: $("pair-device-name").value.trim() || defaultDeviceName(),
          client_kind: window.QuackNative ? "ios" : "web",
        }, detectDeviceLocalePayload())),
      });
      $("pair-idle").classList.add("hidden");
      $("pair-pending").classList.remove("hidden");
      $("pair-code-display").textContent = res.verification_code;
      startPairPoll(res.request_id, res.poll_token, res.expires_at);
    } catch (err) {
      showPairError(err.message);
    } finally {
      setButtonLoading(btn, false);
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
          { method: "GET", headers, _skipAuthReset: true }
        );
        if (res.status === "approved") {
          stopPairPoll();
          if (res.token && window.QuackNative) {
            await window.QuackNative.storeBearerToken?.(res.token);
          }
          state.suggestedLanguage = (res && res.suggested_language && res.suggested_language.code)
            ? res.suggested_language
            : null;
          $("pair-pending").classList.add("hidden");
          $("pair-idle").classList.remove("hidden");
          clearSessionExpiredBanner();
          await loadAppState();
          showToast("Paired with " + ((state.info && state.info.name) || "Quack"), "ok");
        }
      } catch (err) {
        if (err.status === 403 || err.status === 410 || err.status === 401) {
          stopPairPoll();
          $("pair-pending").classList.add("hidden");
          $("pair-idle").classList.remove("hidden");
          showPairError(err.status === 403 ? "Pairing denied on display." : "Pairing request expired.");
        }
      }
    };
    tick();
    state.pollTimer = setInterval(tick, 1500);
  }

  function isOwnerDevice() {
    const role = (state.snapshot && state.snapshot.current_device && state.snapshot.current_device.role)
      || (state.info && state.info.role)
      || "owner";
    return role === "owner";
  }

  function renderState(data) {
    state.snapshot = data;
    const owner = isOwnerDevice();
    for (const id of ["ai-local-server-card", "ai-voice-card", "ai-system2-card", "auth-providers-card", "youtube-policy-card", "logs-card", "backup-card", "link-invite-section", "form-link-join", "link-shared-albums-section", "btn-voice-memory-erase"]) {
      const el = $(id);
      if (el) el.classList.toggle("hidden", !owner);
    }
    const roleBadge = $("paired-role-badge");
    if (roleBadge) {
      roleBadge.textContent = owner ? "Owner" : "Member";
      roleBadge.className = owner ? "pill pill-accent" : "pill";
    }
    const settings = (data.settings && data.settings.settings) || {};
    const focus = (data.focus && data.focus.mode) || settings.focus_mode || "off";
    $("focus-badge").textContent = focus.replace(/_/g, " ");
    document.querySelectorAll("[data-focus]").forEach((b) => {
      b.classList.toggle("active", b.dataset.focus === focus);
    });

    $("weather-city-current").textContent = settings.weather_location_name || "Automatic";
    const vol = settings.volume ?? 50;
    const bright = settings.brightness ?? 75;
    $("range-volume").value = vol;
    $("val-volume").textContent = vol + "%";
    $("range-brightness").value = bright;
    $("val-brightness").textContent = bright + "%";
    $("btn-mute").textContent = settings.muted ? "Unmute" : "Mute";

    const rawClock = settings.clock_face || "mint_light";
    const clockFace = rawClock === "mint_light" ? "minimal" : rawClock;
    document.querySelectorAll("[data-clock]").forEach((b) => {
      b.classList.toggle("active", b.dataset.clock === clockFace);
    });
    applyAccentPreset(settings.accent || "citrus");

    renderTimers((data.timers && data.timers.timers) || []);
    renderPhotosTab(data.screensaver || {});
    renderFamily(data.family || {}, (data.screensaver && data.screensaver.albums) || []);
    renderAuthProviders((data.auth && data.auth.providers) || [], settings, data.ai_config || null);
    renderMusicWake(data.music || {}, data.wake || {}, settings.revision);
    renderPairedDevices(data.paired_devices || [], data.current_device || null);
    renderVoiceMemory(data.voice_memory);
    renderLocaleSuggestionChip(settings.locale || null);
  }

  function renderTimers(timers) {
    const root = $("timers-list");
    root.replaceChildren();
    if (!timers.length) {
      const p = document.createElement("p");
      p.className = "muted small m-0";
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
      btn.addEventListener("click", () => runAction(btn, async () => {
        await invokeTool("timer.cancel", { id: t.id });
        await loadAppState();
        showToast("Timer canceled");
      }, { errorPrefix: "Cancel timer failed" }));
      row.append(info, btn);
      root.appendChild(row);
    });
  }

  // ---- Unified Photos & Albums ----------------------------------------------------------------

  function albumSourceMeta(album) {
    const id = String(album.id || "");
    const kind = String(album.kind || "").toLowerCase();
    if (id.startsWith("companion_")) {
      return { label: "Phone", pillClass: "pill-sage", isPhone: true, slug: id.slice("companion_".length), isSyncable: false };
    }
    if (kind.includes("icloud")) {
      return { label: "iCloud", pillClass: "pill-accent", isPhone: false, slug: null, isSyncable: true };
    }
    if (kind.includes("google")) {
      return { label: "Google Photos", pillClass: "pill-accent", isPhone: false, slug: null, isSyncable: true };
    }
    if (kind.includes("plugin")) {
      return { label: "Plugin", pillClass: "", isPhone: false, slug: null, isSyncable: true };
    }
    return { label: "Local", pillClass: "", isPhone: false, slug: null, isSyncable: true };
  }

  function isAlbumSelected(albumId, selectedAlbums) {
    if (!Array.isArray(selectedAlbums) || selectedAlbums.length === 0) {
      return true;
    }
    return selectedAlbums.includes(albumId);
  }

  function setAddAlbumOpen(open, mode) {
    state.addAlbumOpen = Boolean(open);
    if (mode) state.addAlbumMode = mode;
    const drawer = $("add-album-drawer");
    const toggle = $("btn-toggle-add-album");
    if (drawer) drawer.classList.toggle("hidden", !state.addAlbumOpen);
    if (toggle) {
      toggle.setAttribute("aria-expanded", state.addAlbumOpen ? "true" : "false");
      toggle.textContent = state.addAlbumOpen ? "Close" : "+ Add Album";
    }
    renderAddAlbumMode();
  }

  function renderAddAlbumMode() {
    const isShared = state.addAlbumMode === "shared";
    const sharedForm = $("form-add-album");
    const phonePane = $("pane-phone-upload");
    if (sharedForm) sharedForm.classList.toggle("hidden", !isShared);
    if (phonePane) phonePane.classList.toggle("hidden", isShared);
    document.querySelectorAll("[data-album-mode]").forEach((btn) => {
      const active = btn.dataset.albumMode === state.addAlbumMode;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-selected", active ? "true" : "false");
    });
  }

  function setAddAlbumStatus(text, kind) {
    const el = $("add-album-status");
    if (!el) return;
    if (!text) {
      el.textContent = "";
      el.classList.add("hidden");
      el.classList.remove("alert-error", "alert-warn", "alert-ok");
      return;
    }
    el.textContent = text;
    el.classList.remove("hidden", "alert-error", "alert-warn", "alert-ok");
    if (kind === "error") el.classList.add("alert-error");
    else if (kind === "warn") el.classList.add("alert-warn");
    else if (kind === "ok") el.classList.add("alert-ok");
  }

  async function refreshPhoneAlbumAssets(slug) {
    if (!slug) return [];
    try {
      const res = await apiFetch("/api/photos/synced?album=" + encodeURIComponent(slug));
      const assets = Array.isArray(res.assets) ? res.assets : [];
      state.albumAssetsCache.set(slug, assets);
      return assets;
    } catch (_) {
      return state.albumAssetsCache.get(slug) || [];
    }
  }

  async function prefetchPhoneThumbnails(albums) {
    const phoneSlugs = (albums || [])
      .filter((a) => typeof a.id === "string" && a.id.startsWith("companion_"))
      .map((a) => a.id.slice("companion_".length));
    if (!phoneSlugs.length) return;
    let updated = false;
    await Promise.all(phoneSlugs.map(async (slug) => {
      const prev = state.albumAssetsCache.get(slug);
      const next = await refreshPhoneAlbumAssets(slug);
      if (!prev || prev.length !== next.length) {
        updated = true;
      }
    }));
    if (updated && state.snapshot && state.snapshot.screensaver) {
      renderAlbums(
        state.snapshot.screensaver.albums || [],
        state.snapshot.screensaver.selected_albums || []
      );
    }
  }

  function renderPhotosTab(screensaver) {
    const albums = Array.isArray(screensaver.albums) ? screensaver.albums : [];
    const selectedAlbums = Array.isArray(screensaver.selected_albums) ? screensaver.selected_albums : [];
    const totalPhotos = Number(screensaver.photo_count || 0);
    const summaryEl = $("photos-summary-line");
    if (summaryEl) {
      const activeTag = screensaver.active ? " · Showing now" : "";
      summaryEl.textContent = totalPhotos + (totalPhotos === 1 ? " photo ready" : " photos ready") + activeTag;
    }
    const syncAllBtn = $("btn-sync-albums");
    if (syncAllBtn) {
      const hasSyncable = albums.some((a) => albumSourceMeta(a).isSyncable);
      syncAllBtn.classList.toggle("hidden", !hasSyncable);
    }
    renderAlbums(albums, selectedAlbums);
  }

  async function toggleAlbumSelection(albumId, enable, allAlbums, currentSelected, toggleInput) {
    const allIds = allAlbums.map((a) => a.id);
    const activeSet = new Set(
      (!Array.isArray(currentSelected) || currentSelected.length === 0) ? allIds : currentSelected
    );
    if (enable) {
      activeSet.add(albumId);
    } else {
      if (activeSet.size <= 1 && activeSet.has(albumId)) {
        toggleInput.checked = true;
        showToast("Keep at least one album enabled, or remove it instead.", "error");
        return;
      }
      activeSet.delete(albumId);
    }
    const nextIds = activeSet.size === allIds.length ? [] : Array.from(activeSet);
    toggleInput.disabled = true;
    try {
      await invokeTool("screensaver.set_albums", { album_ids: nextIds });
      await loadAppState();
      showToast(enable ? "Album enabled" : "Album paused");
    } catch (err) {
      toggleInput.checked = !enable;
      showToast("Update failed: " + err.message, "error");
    } finally {
      toggleInput.disabled = false;
    }
  }

  function renderAlbums(albums, selectedAlbums) {
    const root = $("albums-list");
    if (!root) return;
    root.replaceChildren();

    if (!albums.length) {
      const empty = document.createElement("div");
      empty.className = "empty-albums";
      const p = document.createElement("p");
      p.textContent = "No photo albums yet. Add an iCloud Shared Album or upload directly from this phone.";
      const btn = document.createElement("button");
      btn.className = "btn btn-primary";
      btn.type = "button";
      btn.textContent = "+ Add Your First Album";
      btn.addEventListener("click", () => setAddAlbumOpen(true, "shared"));
      empty.append(p, btn);
      root.appendChild(empty);
      return;
    }

    albums.forEach((a) => {
      const meta = albumSourceMeta(a);
      const enabled = isAlbumSelected(a.id, selectedAlbums);

      const card = document.createElement("div");
      card.className = "album-card" + (enabled ? "" : " is-disabled");

      // Header row: name + badge + count + enable toggle
      const head = document.createElement("div");
      head.className = "album-card-head";

      const titleBlock = document.createElement("div");
      titleBlock.className = "album-title-block";

      const titleRow = document.createElement("div");
      titleRow.className = "album-title-row";
      const title = document.createElement("span");
      title.className = "album-title";
      title.textContent = a.label || a.id;
      const badge = document.createElement("span");
      badge.className = "pill " + meta.pillClass;
      badge.textContent = meta.label;
      titleRow.append(title, badge);

      const countLine = document.createElement("div");
      countLine.className = "album-meta";
      const count = Number(a.photo_count ?? 0);
      const countText = count + (count === 1 ? " photo" : " photos");
      countLine.textContent = enabled ? countText : (countText + " · Paused");
      titleBlock.append(titleRow, countLine);

      const toggleLabel = document.createElement("label");
      toggleLabel.className = "toggle-switch";
      toggleLabel.title = enabled ? "Pause album in rotation" : "Enable album in rotation";
      const toggleInput = document.createElement("input");
      toggleInput.type = "checkbox";
      toggleInput.checked = enabled;
      toggleInput.setAttribute("aria-label", "Enable " + (a.label || a.id));
      toggleInput.addEventListener("change", () => {
        toggleAlbumSelection(a.id, toggleInput.checked, albums, selectedAlbums, toggleInput);
      });
      const toggleTrack = document.createElement("span");
      toggleTrack.className = "toggle-track";
      toggleLabel.append(toggleInput, toggleTrack);

      head.append(titleBlock, toggleLabel);
      card.appendChild(head);

      // Thumbnail strip for phone albums
      if (meta.isPhone && meta.slug) {
        const assets = state.albumAssetsCache.get(meta.slug) || [];
        if (assets.length > 0) {
          const strip = document.createElement("div");
          strip.className = "album-thumbs";
          assets.slice(0, 4).forEach((item, idx) => {
            if (!item.filename) return;
            const img = document.createElement("img");
            img.className = "album-thumb";
            img.loading = "lazy";
            img.alt = formatFriendlyPhotoName(item, idx);
            img.src = "/api/photos/thumb?album=" + encodeURIComponent(meta.slug) + "&file=" + encodeURIComponent(item.filename);
            strip.appendChild(img);
          });
          if (strip.children.length > 0) {
            card.appendChild(strip);
          }
        }
      }

      // Surface album last_error clearly in amber/coral
      if (a.last_error) {
        const errBox = document.createElement("div");
        errBox.className = "album-error";
        errBox.setAttribute("role", "alert");
        errBox.textContent = "Sync issue: " + a.last_error;
        card.appendChild(errBox);
      }

      // Action row
      const actions = document.createElement("div");
      actions.className = "album-actions";
      const leftBtns = document.createElement("div");
      leftBtns.className = "row gap-xs wrap";

      if (meta.isSyncable) {
        const syncBtn = document.createElement("button");
        syncBtn.className = "btn btn-secondary btn-sm";
        syncBtn.type = "button";
        syncBtn.textContent = "Sync Now";
        syncBtn.addEventListener("click", () => runAction(syncBtn, async () => {
          const res = await invokeTool("screensaver.sync_now", { album_id: a.id });
          await loadAppState();
          const synced = res && Array.isArray(res.synced) ? res.synced[0] : null;
          if (synced && synced.last_error) {
            showToast("Sync issue: " + synced.last_error, "error");
          } else {
            const n = synced ? Number(synced.photo_count ?? 0) : 0;
            showToast("Synced " + (a.label || a.id) + " (" + n + (n === 1 ? " photo)" : " photos)"), "ok");
          }
        }, { errorPrefix: "Sync failed" }));
        leftBtns.appendChild(syncBtn);
      }

      if (meta.isPhone && meta.slug) {
        const addMoreBtn = document.createElement("button");
        addMoreBtn.className = "btn btn-secondary btn-sm";
        addMoreBtn.type = "button";
        addMoreBtn.textContent = "Add More Photos";
        addMoreBtn.addEventListener("click", () => {
          state.uploadTargetAlbum = { slug: meta.slug, label: a.label || meta.slug };
          $("album-add-more-input").click();
        });
        leftBtns.appendChild(addMoreBtn);

        const manageBtn = document.createElement("button");
        manageBtn.className = "btn btn-ghost btn-sm";
        manageBtn.type = "button";
        const isExpanded = state.expandedAlbumSlug === meta.slug;
        manageBtn.textContent = isExpanded ? "Hide Photos" : "Manage";
        manageBtn.addEventListener("click", async () => {
          if (state.expandedAlbumSlug === meta.slug) {
            state.expandedAlbumSlug = null;
          } else {
            state.expandedAlbumSlug = meta.slug;
            await refreshPhoneAlbumAssets(meta.slug);
          }
          renderAlbums(albums, selectedAlbums);
        });
        leftBtns.appendChild(manageBtn);
      }

      const removeBtn = document.createElement("button");
      removeBtn.className = "btn btn-danger btn-sm";
      removeBtn.type = "button";
      removeBtn.textContent = "Remove";
      removeBtn.addEventListener("click", () => {
        state.confirmRemoveAlbumId = (state.confirmRemoveAlbumId === a.id) ? null : a.id;
        renderAlbums(albums, selectedAlbums);
      });

      actions.append(leftBtns, removeBtn);
      card.appendChild(actions);

      // Inline two-step Remove confirmation
      if (state.confirmRemoveAlbumId === a.id) {
        const confirmRow = document.createElement("div");
        confirmRow.className = "album-confirm-row";
        const msg = document.createElement("span");
        msg.textContent = "Remove \"" + (a.label || a.id) + "\"?";
        const btnGroup = document.createElement("div");
        btnGroup.className = "row gap-xs";

        const cancelBtn = document.createElement("button");
        cancelBtn.className = "btn btn-ghost btn-sm";
        cancelBtn.type = "button";
        cancelBtn.textContent = "Cancel";
        cancelBtn.addEventListener("click", () => {
          state.confirmRemoveAlbumId = null;
          renderAlbums(albums, selectedAlbums);
        });

        const okBtn = document.createElement("button");
        okBtn.className = "btn btn-danger btn-sm";
        okBtn.type = "button";
        okBtn.textContent = "Confirm Remove";
        okBtn.addEventListener("click", () => runAction(okBtn, async () => {
          await invokeTool("screensaver.remove_album", { album_id: a.id });
          if (meta.slug) {
            state.albumAssetsCache.delete(meta.slug);
            if (state.expandedAlbumSlug === meta.slug) state.expandedAlbumSlug = null;
          }
          state.confirmRemoveAlbumId = null;
          await loadAppState();
          showToast("Removed " + (a.label || a.id), "ok");
        }, { errorPrefix: "Remove failed" }));

        btnGroup.append(cancelBtn, okBtn);
        confirmRow.append(msg, btnGroup);
        card.appendChild(confirmRow);
      }

      // Expanded inline photo manager for phone album
      if (meta.isPhone && meta.slug && state.expandedAlbumSlug === meta.slug) {
        const drawer = document.createElement("div");
        drawer.className = "album-photos-drawer";
        const assets = state.albumAssetsCache.get(meta.slug) || [];
        if (!assets.length) {
          const p = document.createElement("p");
          p.className = "muted small m-0";
          p.textContent = "No photos in this album yet.";
          drawer.appendChild(p);
        } else {
          assets.forEach((item, index) => {
            const row = document.createElement("div");
            row.className = "photo-item";

            const left = document.createElement("div");
            left.className = "photo-item-left";
            if (item.filename) {
              const thumb = document.createElement("img");
              thumb.className = "photo-item-thumb";
              thumb.loading = "lazy";
              thumb.alt = "";
              thumb.src = "/api/photos/thumb?album=" + encodeURIComponent(meta.slug) + "&file=" + encodeURIComponent(item.filename);
              left.appendChild(thumb);
            }
            const info = document.createElement("div");
            const titleEl = document.createElement("div");
            titleEl.className = "small";
            titleEl.textContent = formatFriendlyPhotoName(item, index);
            const subEl = document.createElement("div");
            subEl.className = "muted small";
            subEl.textContent = formatPhotoSubtitle(item);
            info.append(titleEl, subEl);
            left.appendChild(info);

            const del = document.createElement("button");
            del.className = "btn btn-danger btn-sm";
            del.type = "button";
            del.textContent = "Remove";
            del.addEventListener("click", () => runAction(del, async () => {
              await apiFetch(
                "/api/photos/upload?album=" + encodeURIComponent(meta.slug) + "&asset_id=" + encodeURIComponent(item.asset_id),
                { method: "DELETE" }
              );
              await refreshPhoneAlbumAssets(meta.slug);
              await loadAppState();
              showToast("Photo removed");
            }, { errorPrefix: "Remove photo failed" }));

            row.append(left, del);
            drawer.appendChild(row);
          });
        }
        card.appendChild(drawer);
      }

      root.appendChild(card);
    });
  }

  function formatFriendlyPhotoName(item, index) {
    const rawId = String((item && item.asset_id) || "").trim();
    const fallback = "Photo " + (index + 1);
    if (!rawId) return fallback;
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
        return "Added " + new Date(uploadedAt * 1000).toLocaleString(undefined, {
          dateStyle: "medium",
          timeStyle: "short",
        });
      } catch (_) {
        // Fallback below.
      }
    }
    return "Phone photo";
  }

  function deriveAlbumSlug(label) {
    const trimmed = String(label || "").trim();
    const ascii = trimmed
      .toLowerCase()
      .replace(/[^a-z0-9_-]+/g, "-")
      .replace(/^-+|-+$/g, "")
      .slice(0, 48);
    const hasNonAscii = /[^\x20-\x7e]/.test(trimmed);
    if (ascii && !hasNonAscii) return ascii;
    // Deterministic FNV-1a hash keeps non-Latin album names (Hebrew, Russian, emoji) distinct
    // even when they share ASCII digits (e.g. "Отпуск 2024" vs "חופשה 2024").
    let hash = 2166136261;
    for (let i = 0; i < trimmed.length; i++) {
      hash ^= trimmed.charCodeAt(i);
      hash = Math.imul(hash, 16777619) >>> 0;
    }
    const hex = hash.toString(16).padStart(8, "0");
    return ascii ? (ascii.slice(0, 39) + "-" + hex) : ("album-" + hex);
  }

  async function decodeImageForCanvas(file) {
    if (typeof createImageBitmap === "function") {
      try {
        const bmp = await createImageBitmap(file);
        return {
          width: bmp.width,
          height: bmp.height,
          draw: (ctx, w, h) => ctx.drawImage(bmp, 0, 0, w, h),
          close: () => { try { bmp.close(); } catch (_) {} },
        };
      } catch (_) {
        // Fall through to HTMLImageElement (Safari decodes HEIC via <img> as well).
      }
    }
    const url = URL.createObjectURL(file);
    try {
      const img = await new Promise((resolve, reject) => {
        const el = new Image();
        el.onload = () => resolve(el);
        el.onerror = () => reject(new Error("Unsupported image format"));
        el.src = url;
      });
      return {
        width: img.naturalWidth || img.width,
        height: img.naturalHeight || img.height,
        draw: (ctx, w, h) => ctx.drawImage(img, 0, 0, w, h),
        close: () => URL.revokeObjectURL(url),
      };
    } catch (err) {
      URL.revokeObjectURL(url);
      throw err;
    }
  }

  async function preparePhotoForUpload(file) {
    const mime = String(file.type || "").toLowerCase();
    const isHeic = /heic|heif/i.test(mime) || /\.(heic|heif)$/i.test(file.name || "");
    const isStandardSmall = /^image\/(jpeg|png|webp)$/i.test(mime) && file.size > 0 && file.size <= 2 * 1024 * 1024;
    if (!isHeic && isStandardSmall) {
      return { body: await file.arrayBuffer(), contentType: mime };
    }

    try {
      const src = await decodeImageForCanvas(file);
      try {
        const longEdge = Math.max(src.width, src.height);
        const scale = longEdge > MAX_UPLOAD_EDGE ? (MAX_UPLOAD_EDGE / longEdge) : 1;
        const w = Math.max(1, Math.round(src.width * scale));
        const h = Math.max(1, Math.round(src.height * scale));
        const canvas = document.createElement("canvas");
        canvas.width = w;
        canvas.height = h;
        const ctx = canvas.getContext("2d");
        if (!ctx) throw new Error("Canvas context unavailable");
        src.draw(ctx, w, h);

        const toJpegBlob = (quality) => new Promise((resolve, reject) => {
          canvas.toBlob(
            (b) => (b ? resolve(b) : reject(new Error("JPEG conversion failed"))),
            "image/jpeg",
            quality
          );
        });

        let blob = await toJpegBlob(JPEG_QUALITY);
        if (blob.size > MAX_UPLOAD_BYTES) {
          blob = await toJpegBlob(0.72);
        }
        return { body: await blob.arrayBuffer(), contentType: "image/jpeg" };
      } finally {
        src.close();
      }
    } catch (err) {
      if (!isHeic && /^image\/(jpeg|png|webp)$/i.test(mime) && file.size <= MAX_UPLOAD_BYTES) {
        return { body: await file.arrayBuffer(), contentType: mime };
      }
      if (isHeic) {
        throw new Error("Could not convert HEIC photo in this browser");
      }
      if (file.size > MAX_UPLOAD_BYTES) {
        throw new Error("Photo exceeds 10 MB limit and could not be resized");
      }
      throw new Error((err && err.message) || "Unsupported image file");
    }
  }

  async function uploadPhotoFilesToAlbum(files, target, progressUi) {
    if (!files || !files.length) return;
    const label = String((target && target.label) || "").trim() || "Family Favorites";
    const slug = (target && target.slug) ? target.slug : deriveAlbumSlug(label);
    const wrap = progressUi.wrap;
    const bar = progressUi.bar;
    const text = progressUi.text;

    if (wrap) wrap.classList.remove("hidden");
    if (bar) bar.style.width = "4%";
    if (text) {
      text.className = "small m-0 muted";
      text.textContent = "Checking synced photos…";
    }

    let existingIds = new Set();
    try {
      const synced = await apiFetch("/api/photos/synced?album=" + encodeURIComponent(slug));
      existingIds = new Set((synced.assets || []).map((a) => a.asset_id));
    } catch (err) {
      if (err.status === 401) return;
      // Non-fatal: proceed with upload and let server handle dedup.
    }

    let uploaded = 0;
    let skipped = 0;
    const failures = [];
    const total = files.length;

    for (let i = 0; i < total; i++) {
      const file = files[i];
      const pct = Math.max(8, Math.round(((i + 0.5) / total) * 100));
      if (bar) bar.style.width = pct + "%";
      if (text) {
        text.className = "small m-0 muted";
        text.textContent = "Uploading " + (i + 1) + " of " + total + "…";
      }

      const rawAssetId = (file.name + "-" + file.size + "-" + file.lastModified)
        .replace(/[^A-Za-z0-9._-]/g, "_")
        .slice(0, 64);
      const assetId = rawAssetId || ("photo-" + Date.now() + "-" + i);
      if (existingIds.has(assetId)) {
        skipped++;
        continue;
      }

      try {
        const prepared = await preparePhotoForUpload(file);
        await apiFetch(
          "/api/photos/upload?album=" + encodeURIComponent(slug) + "&label=" + encodeURIComponent(label),
          {
            method: "POST",
            headers: {
              "Content-Type": prepared.contentType,
              "X-Quack-Album": slug,
              "X-Quack-Album-Label-Utf8": encodeURIComponent(label),
              "X-Quack-Asset-Id": assetId,
              "X-Quack-Taken-At": String(Math.floor((file.lastModified || Date.now()) / 1000)),
            },
            body: prepared.body,
          }
        );
        existingIds.add(assetId);
        uploaded++;
      } catch (err) {
        if (err.status === 401) {
          if (wrap) wrap.classList.add("hidden");
          return;
        }
        failures.push((file.name || ("Photo " + (i + 1))) + ": " + err.message);
      }
    }

    if (bar) bar.style.width = "100%";
    const summaryParts = [];
    if (uploaded > 0) summaryParts.push("Uploaded " + uploaded + " of " + total);
    if (skipped > 0) summaryParts.push(skipped + " already synced");
    if (failures.length > 0) summaryParts.push(failures.length + " failed");

    if (text) {
      if (failures.length > 0) {
        text.className = "small m-0 error-text";
        text.textContent = summaryParts.join(" · ") + " (" + failures[0] + ")";
      } else {
        text.className = "small m-0 success-text";
        text.textContent = summaryParts.join(" · ") || "No new photos uploaded.";
      }
    }

    await refreshPhoneAlbumAssets(slug);
    await loadAppState();
    if (failures.length > 0) {
      showToast(summaryParts.join(" · "), "error");
    } else if (uploaded > 0) {
      showToast("Uploaded " + uploaded + (uploaded === 1 ? " photo" : " photos") + " to " + label, "ok");
    } else if (skipped > 0) {
      showToast("All selected photos are already synced");
    }
  }

  // ---- Sounds ---------------------------------------------------------------------------------

  async function searchSounds(triggerBtn) {
    return runAction(triggerBtn, async () => {
      const query = $("sounds-query").value.trim();
      const res = await invokeTool("sounds.search", { query: query || "*", limit: 12 });
      const root = $("sounds-list");
      root.replaceChildren();
      const hits = (res && (res.matches || res.hits || res.packs || res.results)) || [];
      if (!hits.length) {
        const p = document.createElement("p");
        p.className = "muted small m-0";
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
        play.addEventListener("click", () => runAction(play, async () => {
          await invokeTool("sounds.play", { subject: h.subject || h.canonical_id });
          showToast("Playing " + (h.title || h.subject || h.canonical_id), "ok");
        }, { errorPrefix: "Play failed" }));
        row.append(left, play);
        root.appendChild(row);
      });
    }, { errorPrefix: "Sound search failed" });
  }

  // ---- Settings: AI Providers, Music/Wake, Family, Voice Memory, Paired Devices, Backup -------

  let codexPollTimer = null;
  let codexPollGen = 0;
  let codexPollAbort = null;
  let codexDeviceUrl = "https://auth.openai.com/codex/device";
  let codexDeviceCode = "";

  function isAbortError(err) {
    return Boolean(
      err && (err.name === "AbortError" || (err.cause && err.cause.name === "AbortError"))
    );
  }

  function stopCodexDevicePolling() {
    codexPollGen += 1;
    if (codexPollTimer) {
      clearTimeout(codexPollTimer);
      codexPollTimer = null;
    }
    if (codexPollAbort) {
      try {
        codexPollAbort.abort();
      } catch (_) {}
      codexPollAbort = null;
    }
    const panel = $("codex-device-panel");
    if (panel) panel.classList.add("hidden");
  }

  async function startProviderDeviceSignIn(opts) {
    stopCodexDevicePolling();
    const myGen = codexPollGen;
    const startCtrl = typeof AbortController !== "undefined" ? new AbortController() : null;
    codexPollAbort = startCtrl;
    let res;
    try {
      res = await apiFetch(
        opts.startPath,
        startCtrl ? { method: "POST", signal: startCtrl.signal } : { method: "POST" }
      );
    } catch (err) {
      if (myGen !== codexPollGen || isAbortError(err)) return;
      throw err;
    }
    if (myGen !== codexPollGen) return;
    codexPollAbort = null;
    codexDeviceCode = res.user_code || "";
    codexDeviceUrl = res.verification_url || res.verification_uri || opts.defaultUrl;
    const panel = $("codex-device-panel");
    if (panel) {
      const title = $("codex-device-title");
      if (title) title.textContent = "Finish Sign in with " + opts.label;
      $("codex-device-code").textContent = codexDeviceCode;
      const link = $("codex-device-link");
      if (link) {
        link.href = codexDeviceUrl;
        const displayUrl = res.verification_uri || res.verification_url || codexDeviceUrl;
        link.textContent = displayUrl.replace(/^https?:\/\//, "");
      }
      $("codex-device-status").textContent = "Waiting for " + opts.label + " sign-in…";
      panel.classList.remove("hidden");
    }
    let intervalMs = Math.max(3, Number(res.interval_secs) || 5) * 1000;
    const pollOnce = async () => {
      if (myGen !== codexPollGen) return;
      codexPollTimer = null;
      const pollCtrl = typeof AbortController !== "undefined" ? new AbortController() : null;
      codexPollAbort = pollCtrl;
      try {
        const poll = await apiFetch(
          opts.pollPath,
          pollCtrl ? { method: "POST", signal: pollCtrl.signal } : { method: "POST" }
        );
        if (myGen !== codexPollGen) return;
        codexPollAbort = null;
        if (poll && poll.status === "authorized") {
          stopCodexDevicePolling();
          await loadAppState();
          showToast("Signed in with " + opts.label, "ok");
          return;
        }
        if (poll && poll.status === "slow_down") {
          intervalMs += Math.max(1, Number(poll.extra_secs) || 5) * 1000;
        }
        if (myGen === codexPollGen) {
          codexPollTimer = setTimeout(pollOnce, intervalMs);
        }
      } catch (err) {
        if (myGen !== codexPollGen || isAbortError(err)) return;
        stopCodexDevicePolling();
        showToast(opts.label + " sign-in ended: " + (err.message || err), "error");
      }
    };
    if (myGen === codexPollGen) {
      codexPollTimer = setTimeout(pollOnce, intervalMs);
    }
  }

  function startCodexDeviceSignIn() {
    return startProviderDeviceSignIn({
      label: "ChatGPT",
      startPath: "/api/auth/codex/device/start",
      pollPath: "/api/auth/codex/device/poll",
      defaultUrl: "https://auth.openai.com/codex/device",
    });
  }

  function startXaiDeviceSignIn() {
    return startProviderDeviceSignIn({
      label: "xAI",
      startPath: "/api/auth/xai/device/start",
      pollPath: "/api/auth/xai/device/poll",
      defaultUrl: "https://accounts.x.ai/device",
    });
  }

  const codexCopyBtn = $("codex-device-copy-btn");
  if (codexCopyBtn) {
    codexCopyBtn.addEventListener("click", async () => {
      try {
        if (codexDeviceCode && navigator.clipboard) {
          await navigator.clipboard.writeText(codexDeviceCode);
          showToast("Code copied: " + codexDeviceCode, "ok");
        }
      } catch (_) {}
      window.open(codexDeviceUrl, "_blank", "noopener,noreferrer");
    });
  }
  const codexCancelBtn = $("codex-device-cancel-btn");
  if (codexCancelBtn) {
    codexCancelBtn.addEventListener("click", () => stopCodexDevicePolling());
  }

  const voiceProviderSelect = $("voice-provider-select");
  const imageProviderSelect = $("image-provider-select");
  const imageHelp = {
    auto: "Uses configured image services on this display. Grok Imagine requires a separate selection.",
    gemini: "Uses this display’s Gemini API access for pictures.",
    openai: "Uses a billed OpenAI API key for image generation and safety review. ChatGPT Live sign-in is separate.",
    xai: "Uses this display’s connected Grok account, subject to its image limits."
  };
  if (imageProviderSelect) {
    imageProviderSelect.addEventListener("change", () => {
      const choice = imageProviderSelect.value;
      if (!isOwnerDevice() || !Object.hasOwn(imageHelp, choice)) return;
      runAction(imageProviderSelect, async () => {
        try {
          await invokeTool("settings.patch", { image_provider: choice });
          $("image-provider-info").textContent = imageHelp[choice];
        } finally {
          await loadAppState();
        }
      }, { errorPrefix: "Image setting failed" });
    });
  }
  const codexVoiceSelect = $("codex-voice-select");
  const xaiVoiceSelect = $("xai-voice-select");
  const geminiVoiceSelect = $("gemini-voice-select");
  let lastAiProbeResult = null;
  let lastRenderedAiConfig = null;
  let lastRenderedProviders = [];

  const AI_CAPABILITY_LABELS = {
    openai_codex: ["Voice"],
    xai_oauth: ["Voice"],
    gemini: ["Voice", "Brain", "Search & Images"],
    openai: ["Brain", "Modular Voice"],
    anthropic: ["Brain"],
    openrouter: ["Brain"],
  };

  function populateDatalist(id, values) {
    const dl = $(id);
    if (!dl) return;
    dl.replaceChildren();
    values.forEach((v) => {
      const opt = document.createElement("option");
      opt.value = v;
      dl.appendChild(opt);
    });
  }

  function applyDiscoveredProbeToControls(probe) {
    lastAiProbeResult = probe;
    const pill = $("ai-local-probe-pill");
    const details = $("ai-local-probe-details");
    const chips = $("ai-local-cap-chips");
    const summary = $("ai-local-probe-summary");
    if (!probe) return;
    if (pill) {
      pill.textContent = probe.ok
        ? ("Connected · " + probe.latency_ms + " ms")
        : "Probe failed";
      pill.className = "pill " + (probe.ok ? "pill-sage" : "pill-coral");
    }
    if (details) details.classList.remove("hidden");
    if (chips) {
      chips.replaceChildren();
      const caps = probe.capabilities || {};
      [["realtime", "Realtime WS"], ["asr", "ASR"], ["chat", "Brain / Chat"], ["tts", "TTS"]].forEach(([k, label]) => {
        if (caps[k]) {
          const sp = document.createElement("span");
          sp.className = "pill pill-sage";
          sp.textContent = label;
          chips.appendChild(sp);
        }
      });
    }
    if (summary) {
      if (probe.ok) {
        const parts = [(probe.models || []).length + " models"];
        if (probe.languages && probe.languages.length) parts.push(probe.languages.join("/").toUpperCase());
        if (typeof probe.tj_c === "number") parts.push(probe.tj_c.toFixed(1) + "°C");
        summary.textContent = parts.join(" · ");
      } else {
        summary.textContent = probe.error || "Server unreachable";
      }
    }
    if (probe.ok && Array.isArray(probe.models)) {
      const allIds = probe.models.map((m) => m.id);
      const byRole = (role) => probe.models.filter((m) => m.role === role).map((m) => m.id);
      populateDatalist("ai-models-realtime-list", byRole("realtime").length ? byRole("realtime") : allIds);
      populateDatalist("ai-models-asr-list", byRole("asr").length ? byRole("asr") : allIds);
      populateDatalist("ai-models-chat-list", byRole("chat").length ? byRole("chat") : allIds);
      populateDatalist("ai-models-tts-list", byRole("tts").length ? byRole("tts") : allIds);
      if (probe.recommended) {
        if (probe.recommended.realtime && $("ai-rt-model") && !$("ai-rt-model").value.trim()) {
          $("ai-rt-model").value = probe.recommended.realtime;
        }
        if (probe.recommended.asr && $("ai-mod-asr-model") && !$("ai-mod-asr-model").value.trim()) {
          $("ai-mod-asr-model").value = probe.recommended.asr;
        }
        if (probe.recommended.chat) {
          if ($("ai-mod-llm-model") && !$("ai-mod-llm-model").value.trim()) {
            $("ai-mod-llm-model").value = probe.recommended.chat;
          }
          if ($("ai-s2-model") && !$("ai-s2-model").value.trim()) {
            $("ai-s2-model").value = probe.recommended.chat;
          }
        }
        if (probe.recommended.tts && $("ai-mod-tts-model") && !$("ai-mod-tts-model").value.trim()) {
          $("ai-mod-tts-model").value = probe.recommended.tts;
        }
      }
    }
  }

  function normalizeAiServerUrl(raw) {
    return (raw || "").trim().replace(/\/+$/, "").replace(/\/v1$/i, "").toLowerCase();
  }

  function hasLocalRealtimeReady(cfg) {
    if (!cfg) return false;
    const rt = cfg.local_realtime || {};
    if (!rt.enabled) return false;
    const shared = (cfg.local_server && cfg.local_server.base_url || "").trim();
    const rtUrl = (rt.base_url || "").trim();
    const effective = (rt.use_shared_server !== false || !rtUrl) ? shared : rtUrl;
    return Boolean(effective);
  }

  function hasLocalModularReady(cfg) {
    if (!cfg) return false;
    const md = cfg.local_modular || {};
    if (!md.enabled) return false;
    const shared = (cfg.local_server && cfg.local_server.base_url || "").trim();
    const pick = (raw) => {
      const trimmed = (raw || "").trim();
      return (md.use_shared_server !== false || !trimmed) ? shared : trimmed;
    };
    return Boolean(pick(md.asr_base_url) && pick(md.llm_base_url) && pick(md.tts_base_url));
  }

  function updateVoiceContextualPanels() {
    const mode = (voiceProviderSelect && voiceProviderSelect.value) || "auto";
    const rtPanel = $("ai-voice-realtime-panel");
    const modPanel = $("ai-voice-modular-panel");
    const rtShared = $("ai-rt-use-shared");
    const rtUrlWrap = $("ai-rt-custom-url-wrap");
    const modShared = $("ai-mod-use-shared");
    const hasConfigured = (id) => lastRenderedProviders.some((p) => p.id === id && p.configured);
    const localRtReady = hasLocalRealtimeReady(lastRenderedAiConfig);
    const localModReady = hasLocalModularReady(lastRenderedAiConfig);
    const localConfigured = Boolean(
      lastRenderedAiConfig &&
      lastRenderedAiConfig.local_server &&
      lastRenderedAiConfig.local_server.base_url
    );

    if (rtPanel) {
      const showRt = mode === "local_realtime" || (mode === "auto" && localRtReady);
      rtPanel.classList.toggle("hidden", !showRt);
    }
    if (rtUrlWrap && rtShared) {
      rtUrlWrap.classList.toggle("hidden", rtShared.checked);
    }
    if (modPanel) {
      modPanel.classList.toggle("hidden", mode !== "local_modular");
    }
    document.querySelectorAll(".ai-mod-stage-url").forEach((el) => {
      el.classList.toggle("hidden", Boolean(modShared && modShared.checked));
    });

    const codexWrap = $("codex-voice-wrap");
    const xaiWrap = $("xai-voice-wrap");
    const geminiWrap = $("gemini-voice-wrap");
    if (codexWrap) {
      codexWrap.classList.toggle("hidden", !(mode === "openai_codex" || (mode === "auto" && hasConfigured("openai_codex"))));
    }
    if (xaiWrap) {
      xaiWrap.classList.toggle("hidden", !(mode === "xai_grok" || (mode === "auto" && hasConfigured("xai_oauth"))));
    }
    if (geminiWrap) {
      geminiWrap.classList.toggle("hidden", !(mode === "gemini" || (mode === "auto" && hasConfigured("gemini"))));
    }

    const uncfgBanner = $("ai-voice-unconfigured-banner");
    const uncfgText = $("ai-voice-unconfigured-text");
    const uncfgActions = $("ai-voice-unconfigured-actions");
    if (uncfgBanner) {
      let warnMsg = "";
      const actions = [];
      const addSwitchLocalBtn = () => {
        if (!localRtReady && !localModReady) return;
        const targetMode = localRtReady ? "local_realtime" : "local_modular";
        const label = localRtReady ? "Use Local Realtime on This Display" : "Use Local Modular on This Display";
        actions.push({
          label,
          cls: "btn btn-secondary btn-sm",
          onClick: async () => {
            if (voiceProviderSelect) voiceProviderSelect.value = targetMode;
            if ($("ai-voice-follow-home")) $("ai-voice-follow-home").checked = false;
            updateVoiceContextualPanels();
            await saveVoiceProviderPrefs();
          },
        });
      };
      const focusProviderCard = (providerId) => {
        const card = document.querySelector('#auth-providers-list [data-provider-id="' + providerId + '"]');
        if (card) {
          if (typeof card.scrollIntoView === "function") {
            card.scrollIntoView({ behavior: "smooth", block: "center" });
          }
          const inp = card.querySelector('input[type="password"], input[type="text"]');
          if (inp) inp.focus();
        }
      };

      const vr = (lastRenderedAiConfig && lastRenderedAiConfig.voice_runtime) || {};
      if (mode === "openai_codex" && !hasConfigured("openai_codex")) {
        warnMsg = "ChatGPT is not signed in on this display yet (cloud OAuth signs in per display unless Tailscale HTTPS sync is enabled).";
        actions.push({
          label: "Sign in with ChatGPT",
          cls: "btn btn-primary btn-sm",
          onClick: (btn) => runAction(btn, () => startCodexDeviceSignIn(), { errorPrefix: "ChatGPT sign-in failed" }),
        });
        addSwitchLocalBtn();
      } else if (mode === "xai_grok" && !hasConfigured("xai_oauth")) {
        warnMsg = "xAI Grok is not signed in on this display yet (cloud OAuth signs in per display unless Tailscale HTTPS sync is enabled).";
        actions.push({
          label: "Sign in with xAI",
          cls: "btn btn-primary btn-sm",
          onClick: (btn) => runAction(btn, () => startXaiDeviceSignIn(), { errorPrefix: "xAI sign-in failed" }),
        });
        addSwitchLocalBtn();
      } else if (mode === "gemini" && !hasConfigured("gemini")) {
        warnMsg = "Google Gemini API key is not configured on this display.";
        actions.push({
          label: "Add Gemini Key",
          cls: "btn btn-primary btn-sm",
          onClick: () => focusProviderCard("gemini"),
        });
        addSwitchLocalBtn();
      } else if (mode === "local_realtime" && !localRtReady) {
        warnMsg = localConfigured
          ? "Local Realtime voice is not enabled yet. Activate it below to route voice to your local server."
          : "No Local AI Server URL is configured on this display. Set it in Local AI Server above.";
        if (localConfigured) {
          actions.push({
            label: "Activate Local Realtime",
            cls: "btn btn-primary btn-sm",
            onClick: (btn) => runAction(btn, () => saveVoiceProviderPrefs("realtime"), { errorPrefix: "Save Realtime Voice failed" }),
          });
        } else {
          actions.push({
            label: "Configure Local Server",
            cls: "btn btn-primary btn-sm",
            onClick: () => {
              const inp = $("ai-local-url");
              if (inp) {
                if (typeof inp.scrollIntoView === "function") inp.scrollIntoView({ behavior: "smooth", block: "center" });
                inp.focus();
              }
            },
          });
        }
      } else if (mode === "local_modular" && !localModReady) {
        warnMsg = localConfigured
          ? "Local Modular voice is not enabled yet. Activate it below to route voice through ASR → Brain → TTS."
          : "No Local AI Server URL is configured on this display. Set it in Local AI Server above.";
        if (localConfigured) {
          actions.push({
            label: "Activate Local Modular",
            cls: "btn btn-primary btn-sm",
            onClick: (btn) => runAction(btn, () => saveVoiceProviderPrefs("modular"), { errorPrefix: "Save Modular Pipeline failed" }),
          });
        } else {
          actions.push({
            label: "Configure Local Server",
            cls: "btn btn-primary btn-sm",
            onClick: () => {
              const inp = $("ai-local-url");
              if (inp) {
                if (typeof inp.scrollIntoView === "function") inp.scrollIntoView({ behavior: "smooth", block: "center" });
                inp.focus();
              }
            },
          });
        }
      } else if (mode === "auto" && vr.voice_ready === false) {
        warnMsg = "No voice AI provider is connected on this display yet. Sign in with ChatGPT or configure a Local AI Server.";
        actions.push({
          label: "Sign in with ChatGPT",
          cls: "btn btn-primary btn-sm",
          onClick: (btn) => runAction(btn, () => startCodexDeviceSignIn(), { errorPrefix: "ChatGPT sign-in failed" }),
        });
        actions.push({
          label: "Configure Local Server",
          cls: "btn btn-secondary btn-sm",
          onClick: () => {
            const inp = $("ai-local-url");
            if (inp) {
              if (typeof inp.scrollIntoView === "function") inp.scrollIntoView({ behavior: "smooth", block: "center" });
              inp.focus();
            }
          },
        });
      }
      if (uncfgText) {
        uncfgText.textContent = warnMsg;
      } else {
        uncfgBanner.textContent = warnMsg;
      }
      if (uncfgActions) {
        uncfgActions.replaceChildren();
        actions.forEach((act) => {
          const btn = document.createElement("button");
          btn.type = "button";
          btn.className = act.cls;
          btn.textContent = act.label;
          btn.addEventListener("click", () => act.onClick(btn));
          uncfgActions.appendChild(btn);
        });
        uncfgActions.classList.toggle("hidden", actions.length === 0);
      }
      uncfgBanner.classList.toggle("hidden", !warnMsg);
    }

    const s2Preset = $("ai-s2-preset");
    const s2CustomWrap = $("ai-s2-custom-url-wrap");
    if (s2Preset && s2CustomWrap) {
      s2CustomWrap.classList.toggle("hidden", s2Preset.value !== "custom_openai");
    }
  }

  function collectLocalRealtimePayload() {
    const base = (lastRenderedAiConfig && lastRenderedAiConfig.local_realtime) || {};
    return {
      ...base,
      enabled: true,
      use_shared_server: $("ai-rt-use-shared") ? $("ai-rt-use-shared").checked : true,
      base_url: ($("ai-rt-url") && $("ai-rt-url").value.trim()) || "",
      model: ($("ai-rt-model") && $("ai-rt-model").value.trim()) || "orin-voice-trilingual",
      voice: ($("ai-rt-voice") && $("ai-rt-voice").value) || "serena",
      silence_duration_ms: parseInt(($("ai-rt-silence") && $("ai-rt-silence").value) || "450", 10) || 450,
      allow_lan_http: $("ai-local-lan-http") ? $("ai-local-lan-http").checked : true,
      allow_loopback: $("ai-local-loopback") ? $("ai-local-loopback").checked : false,
      allow_tailscale: $("ai-local-tailscale") ? $("ai-local-tailscale").checked : true,
    };
  }

  function collectLocalModularPayload() {
    const base = (lastRenderedAiConfig && lastRenderedAiConfig.local_modular) || {};
    return {
      ...base,
      enabled: true,
      use_shared_server: $("ai-mod-use-shared") ? $("ai-mod-use-shared").checked : true,
      asr_base_url: ($("ai-mod-asr-url") && $("ai-mod-asr-url").value.trim()) || "",
      asr_model: ($("ai-mod-asr-model") && $("ai-mod-asr-model").value.trim()) || "whisper-large-v3-turbo-trilingual",
      llm_base_url: ($("ai-mod-llm-url") && $("ai-mod-llm-url").value.trim()) || "",
      llm_model: ($("ai-mod-llm-model") && $("ai-mod-llm-model").value.trim()) || "qwen4-35b-a3b",
      tts_base_url: ($("ai-mod-tts-url") && $("ai-mod-tts-url").value.trim()) || "",
      tts_model: ($("ai-mod-tts-model") && $("ai-mod-tts-model").value.trim()) || "qwen3-tts-trilingual",
      tts_voice: ($("ai-mod-tts-voice") && $("ai-mod-tts-voice").value) || "serena",
      tts_style_mode: ($("ai-mod-tts-style") && $("ai-mod-tts-style").value) || "auto",
      silence_duration_ms: parseInt(($("ai-mod-silence") && $("ai-mod-silence").value) || "500", 10) || 500,
      allow_lan_http: $("ai-local-lan-http") ? $("ai-local-lan-http").checked : true,
      allow_loopback: $("ai-local-loopback") ? $("ai-local-loopback").checked : false,
      allow_tailscale: $("ai-local-tailscale") ? $("ai-local-tailscale").checked : true,
    };
  }

  async function saveVoiceProviderPrefs(includeLocalBlocks) {
    if (!voiceProviderSelect) return;
    try {
      const followHomeEl = $("ai-voice-follow-home");
      const payload = {
        voice_provider: voiceProviderSelect.value,
        room_override: followHomeEl ? !followHomeEl.checked : false,
      };
      if (codexVoiceSelect) payload.codex_voice = codexVoiceSelect.value;
      if (xaiVoiceSelect) payload.xai_voice = xaiVoiceSelect.value;
      if (geminiVoiceSelect) payload.gemini_voice = geminiVoiceSelect.value;
      if (includeLocalBlocks === "realtime" || voiceProviderSelect.value === "local_realtime") {
        payload.local_realtime = collectLocalRealtimePayload();
      }
      if (includeLocalBlocks === "modular" || voiceProviderSelect.value === "local_modular") {
        payload.local_modular = collectLocalModularPayload();
      }
      await apiFetch("/api/ai/voice", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      await loadAppState();
      showToast(payload.room_override ? "Room voice override saved" : "Voice settings updated", "ok");
    } catch (err) {
      showToast("Voice update failed: " + (err.message || err), "error");
    }
  }

  async function saveLocalServer(applyPreset) {
    const baseUrl = ($("ai-local-url") && $("ai-local-url").value.trim()) || "";
    const apiKey = ($("ai-local-key") && $("ai-local-key").value.trim()) || "";
    const payload = {
      base_url: baseUrl,
      allow_lan_http: $("ai-local-lan-http") ? $("ai-local-lan-http").checked : true,
      allow_tailscale: $("ai-local-tailscale") ? $("ai-local-tailscale").checked : true,
      allow_loopback: $("ai-local-loopback") ? $("ai-local-loopback").checked : false,
    };
    if (apiKey) payload.api_key = apiKey;
    const matchingProbe = Boolean(
      lastAiProbeResult &&
      lastAiProbeResult.ok &&
      normalizeAiServerUrl(lastAiProbeResult.base_url) === normalizeAiServerUrl(baseUrl)
    );
    if (applyPreset) {
      const prefersModular = matchingProbe && lastAiProbeResult.capabilities && !lastAiProbeResult.capabilities.realtime && lastAiProbeResult.capabilities.asr && lastAiProbeResult.capabilities.tts;
      payload.apply_preset = prefersModular ? "voice_modular_and_brain" : applyPreset;
      if (matchingProbe && lastAiProbeResult.recommended) {
        payload.discovered_models = lastAiProbeResult.recommended;
      }
    }
    await apiFetch("/api/ai/local-server", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    if ($("ai-local-key")) $("ai-local-key").value = "";
    await loadAppState();
    showToast(applyPreset ? "Local server activated for Voice & Brain" : "Local server saved", "ok");
  }

  async function saveSystem2Settings() {
    const prevS2 = (lastRenderedAiConfig && lastRenderedAiConfig.system2) || {};
    const overrideBaseUrl = (prevOv, nextProv) => {
      if (!prevOv || !prevOv.base_url) return "";
      const p = (nextProv || "").trim().toLowerCase();
      if (p === "custom_openai" || p === "local_server" || p === (prevOv.provider || "").trim().toLowerCase()) {
        return prevOv.base_url;
      }
      return "";
    };
    const boardsProv = ($("ai-s2-ov-boards-prov") && $("ai-s2-ov-boards-prov").value) || "";
    const canvasProv = ($("ai-s2-ov-canvas-prov") && $("ai-s2-ov-canvas-prov").value) || "";
    const reasonProv = ($("ai-s2-ov-reason-prov") && $("ai-s2-ov-reason-prov").value) || "";
    const payload = {
      preset: ($("ai-s2-preset") && $("ai-s2-preset").value) || "auto",
      model: ($("ai-s2-model") && $("ai-s2-model").value.trim()) || "",
      custom_base_url: ($("ai-s2-custom-url") && $("ai-s2-custom-url").value.trim()) || "",
      allow_lan_http: $("ai-local-lan-http") ? $("ai-local-lan-http").checked : true,
      allow_tailscale: $("ai-local-tailscale") ? $("ai-local-tailscale").checked : true,
      allow_loopback: $("ai-local-loopback") ? $("ai-local-loopback").checked : false,
      boards_override: {
        enabled: Boolean($("ai-s2-ov-boards-en") && $("ai-s2-ov-boards-en").checked),
        provider: boardsProv,
        model: ($("ai-s2-ov-boards-model") && $("ai-s2-ov-boards-model").value.trim()) || "",
        base_url: overrideBaseUrl(prevS2.boards_override, boardsProv),
      },
      canvas_override: {
        enabled: Boolean($("ai-s2-ov-canvas-en") && $("ai-s2-ov-canvas-en").checked),
        provider: canvasProv,
        model: ($("ai-s2-ov-canvas-model") && $("ai-s2-ov-canvas-model").value.trim()) || "",
        base_url: overrideBaseUrl(prevS2.canvas_override, canvasProv),
      },
      reasoning_override: {
        enabled: Boolean($("ai-s2-ov-reason-en") && $("ai-s2-ov-reason-en").checked),
        provider: reasonProv,
        model: ($("ai-s2-ov-reason-model") && $("ai-s2-ov-reason-model").value.trim()) || "",
        base_url: overrideBaseUrl(prevS2.reasoning_override, reasonProv),
      },
    };
    await apiFetch("/api/ai/system2", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    await loadAppState();
    showToast("Brain (System 2) hot-reloaded", "ok");
  }

  if (voiceProviderSelect) {
    voiceProviderSelect.addEventListener("change", () => {
      updateVoiceContextualPanels();
      saveVoiceProviderPrefs();
    });
  }
  if ($("ai-voice-follow-home")) {
    $("ai-voice-follow-home").addEventListener("change", () => {
      saveVoiceProviderPrefs();
    });
  }
  if (codexVoiceSelect) codexVoiceSelect.addEventListener("change", () => saveVoiceProviderPrefs());
  if (xaiVoiceSelect) xaiVoiceSelect.addEventListener("change", () => saveVoiceProviderPrefs());
  if (geminiVoiceSelect) geminiVoiceSelect.addEventListener("change", () => saveVoiceProviderPrefs());
  if ($("ai-rt-use-shared")) $("ai-rt-use-shared").addEventListener("change", updateVoiceContextualPanels);
  if ($("ai-mod-use-shared")) $("ai-mod-use-shared").addEventListener("change", updateVoiceContextualPanels);
  if ($("ai-s2-preset")) {
    $("ai-s2-preset").addEventListener("change", () => {
      if ($("ai-s2-model")) $("ai-s2-model").value = "";
      updateVoiceContextualPanels();
    });
  }

  const btnProbeLocal = $("btn-ai-local-probe");
  if (btnProbeLocal) {
    btnProbeLocal.addEventListener("click", () => runAction(btnProbeLocal, async () => {
      const baseUrl = ($("ai-local-url") && $("ai-local-url").value.trim()) || "";
      if (!baseUrl) {
        showToast("Enter a server URL first", "error");
        return;
      }
      const apiKey = ($("ai-local-key") && $("ai-local-key").value.trim()) || "";
      const body = {
        base_url: baseUrl,
        allow_lan_http: $("ai-local-lan-http") ? $("ai-local-lan-http").checked : true,
        allow_tailscale: $("ai-local-tailscale") ? $("ai-local-tailscale").checked : true,
        allow_loopback: $("ai-local-loopback") ? $("ai-local-loopback").checked : false,
      };
      if (apiKey) body.api_key = apiKey;
      const probe = await apiFetch("/api/ai/probe", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      applyDiscoveredProbeToControls(probe);
      showToast(probe.ok ? ("Server ready (" + probe.latency_ms + " ms)") : (probe.error || "Probe failed"), probe.ok ? "ok" : "error");
    }, { errorPrefix: "Server probe failed" }));
  }
  const btnSaveLocal = $("btn-ai-local-save");
  if (btnSaveLocal) {
    btnSaveLocal.addEventListener("click", () => runAction(btnSaveLocal, () => saveLocalServer(null), { errorPrefix: "Save server failed" }));
  }
  const btnUseAllLocal = $("btn-ai-local-use-all");
  if (btnUseAllLocal) {
    btnUseAllLocal.addEventListener("click", () => runAction(btnUseAllLocal, () => saveLocalServer("voice_and_brain"), { errorPrefix: "Activate local server failed" }));
  }
  const btnClearLocalKey = $("btn-ai-local-key-clear");
  if (btnClearLocalKey) {
    btnClearLocalKey.addEventListener("click", () => runAction(btnClearLocalKey, async () => {
      await apiFetch("/api/ai/local-server", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ clear_api_key: true }),
      });
      await loadAppState();
      showToast("Local server key cleared");
    }, { errorPrefix: "Clear key failed" }));
  }
  const btnSaveRt = $("btn-ai-voice-rt-save");
  if (btnSaveRt) {
    btnSaveRt.addEventListener("click", () => runAction(btnSaveRt, () => saveVoiceProviderPrefs("realtime"), { errorPrefix: "Save Realtime Voice failed" }));
  }
  const btnSaveMod = $("btn-ai-voice-mod-save");
  if (btnSaveMod) {
    btnSaveMod.addEventListener("click", () => runAction(btnSaveMod, () => saveVoiceProviderPrefs("modular"), { errorPrefix: "Save Modular Pipeline failed" }));
  }
  const btnSaveS2 = $("btn-ai-s2-save");
  if (btnSaveS2) {
    btnSaveS2.addEventListener("click", () => runAction(btnSaveS2, () => saveSystem2Settings(), { errorPrefix: "Save Brain settings failed" }));
  }

  function renderAiConfig(aiConfig, settings) {
    if (!aiConfig) return;
    lastRenderedAiConfig = aiConfig;
    const ls = aiConfig.local_server || {};
    if ($("ai-local-url") && document.activeElement !== $("ai-local-url")) {
      $("ai-local-url").value = ls.base_url || "";
    }
    if ($("ai-local-lan-http")) $("ai-local-lan-http").checked = ls.allow_lan_http !== false;
    if ($("ai-local-tailscale")) $("ai-local-tailscale").checked = ls.allow_tailscale !== false;
    if ($("ai-local-loopback")) $("ai-local-loopback").checked = Boolean(ls.allow_loopback);
    if ($("ai-local-key-hint")) {
      $("ai-local-key-hint").textContent = ls.has_api_key ? ("Key " + (ls.api_key_hint || "saved")) : "";
      $("ai-local-key-hint").classList.toggle("hidden", !ls.has_api_key);
    }
    if ($("btn-ai-local-key-clear")) {
      $("btn-ai-local-key-clear").classList.toggle("hidden", !ls.has_api_key);
    }
    if ($("ai-local-probe-pill") && !lastAiProbeResult) {
      $("ai-local-probe-pill").textContent = ls.base_url ? "Saved" : "Not configured";
      $("ai-local-probe-pill").className = "pill " + (ls.base_url ? "pill-sage" : "");
    }

    const rt = aiConfig.local_realtime || {};
    if ($("ai-rt-use-shared")) $("ai-rt-use-shared").checked = rt.use_shared_server !== false;
    if ($("ai-rt-url") && document.activeElement !== $("ai-rt-url")) $("ai-rt-url").value = rt.base_url || "";
    if ($("ai-rt-model") && document.activeElement !== $("ai-rt-model")) $("ai-rt-model").value = rt.model || "orin-voice-trilingual";
    if ($("ai-rt-voice") && rt.voice) $("ai-rt-voice").value = rt.voice;
    if ($("ai-rt-silence") && rt.silence_duration_ms) $("ai-rt-silence").value = String(rt.silence_duration_ms);

    const md = aiConfig.local_modular || {};
    if ($("ai-mod-use-shared")) $("ai-mod-use-shared").checked = md.use_shared_server !== false;
    if ($("ai-mod-asr-url") && document.activeElement !== $("ai-mod-asr-url")) $("ai-mod-asr-url").value = md.asr_base_url || "";
    if ($("ai-mod-asr-model") && document.activeElement !== $("ai-mod-asr-model")) $("ai-mod-asr-model").value = md.asr_model || "whisper-large-v3-turbo-trilingual";
    if ($("ai-mod-llm-url") && document.activeElement !== $("ai-mod-llm-url")) $("ai-mod-llm-url").value = md.llm_base_url || "";
    if ($("ai-mod-llm-model") && document.activeElement !== $("ai-mod-llm-model")) $("ai-mod-llm-model").value = md.llm_model || "qwen4-35b-a3b";
    if ($("ai-mod-tts-url") && document.activeElement !== $("ai-mod-tts-url")) $("ai-mod-tts-url").value = md.tts_base_url || "";
    if ($("ai-mod-tts-model") && document.activeElement !== $("ai-mod-tts-model")) $("ai-mod-tts-model").value = md.tts_model || "qwen3-tts-trilingual";
    if ($("ai-mod-tts-voice") && md.tts_voice) $("ai-mod-tts-voice").value = md.tts_voice;
    if ($("ai-mod-tts-style") && md.tts_style_mode) $("ai-mod-tts-style").value = md.tts_style_mode;
    if ($("ai-mod-silence") && md.silence_duration_ms) $("ai-mod-silence").value = String(md.silence_duration_ms);
    if (geminiVoiceSelect) geminiVoiceSelect.value = aiConfig.gemini_voice || "";

    const overrides = Array.isArray(settings && settings.home_overrides) ? settings.home_overrides : [];
    const followingHome = !overrides.includes("voice_provider");
    if ($("ai-voice-follow-home")) {
      $("ai-voice-follow-home").checked = followingHome;
    }
    if ($("ai-voice-scope-pill")) {
      $("ai-voice-scope-pill").textContent = followingHome ? "Follows Home" : "Room Override";
      $("ai-voice-scope-pill").className = "pill " + (followingHome ? "pill-sage" : "");
    }
    if ($("ai-voice-follow-home-hint")) {
      $("ai-voice-follow-home-hint").textContent = followingHome
        ? "Syncs voice mode across linked SameHome displays"
        : "Pinned to this display only (ignores Home voice changes)";
    }

    const vr = aiConfig.voice_runtime || {};
    const activePill = $("ai-voice-active-pill");
    if (activePill) {
      if (vr.voice_ready === false) {
        activePill.textContent = "Needs Setup";
        activePill.className = "pill";
      } else if (vr.active_provider) {
        activePill.textContent = vr.active_provider.replace(/_/g, " ") + (vr.active_model ? (" · " + vr.active_model) : "");
        activePill.className = "pill pill-sage";
      } else {
        const eff = vr.effective_voice_provider || (settings && settings.voice_provider) || "auto";
        activePill.textContent = eff.replace(/_/g, " ");
        activePill.className = "pill";
      }
    }
    const cdBanner = $("ai-voice-cooldown-banner");
    if (cdBanner) {
      const cds = Object.keys(vr.cooldowns_until || {});
      if (cds.length) {
        cdBanner.textContent = "Failover cooldown active: " + cds.join(", ");
        cdBanner.classList.remove("hidden");
      } else {
        cdBanner.classList.add("hidden");
      }
    }

    const s2 = aiConfig.system2 || {};
    if ($("ai-s2-preset")) $("ai-s2-preset").value = s2.preset || "auto";
    if ($("ai-s2-model") && document.activeElement !== $("ai-s2-model")) $("ai-s2-model").value = s2.model || "";
    if ($("ai-s2-custom-url") && document.activeElement !== $("ai-s2-custom-url")) $("ai-s2-custom-url").value = s2.custom_base_url || "";
    const bindOv = (prefix, ov) => {
      const o = ov || {};
      if ($(prefix + "-en")) $(prefix + "-en").checked = Boolean(o.enabled);
      if ($(prefix + "-prov")) $(prefix + "-prov").value = o.provider || "";
      if ($(prefix + "-model") && document.activeElement !== $(prefix + "-model")) $(prefix + "-model").value = o.model || "";
    };
    bindOv("ai-s2-ov-boards", s2.boards_override);
    bindOv("ai-s2-ov-canvas", s2.canvas_override);
    bindOv("ai-s2-ov-reason", s2.reasoning_override);

    const s2Pill = $("ai-s2-active-pill");
    if (s2Pill) {
      const activeList = aiConfig.system2_active || [];
      const primaryActive = activeList.find((p) => p && p.id && !p.id.startsWith("s2-override-")) || activeList[0];
      if (primaryActive) {
        s2Pill.textContent = primaryActive.id.replace(/^s2-primary-|^auto-/, "") + " · live";
        s2Pill.className = "pill pill-sage";
      } else {
        s2Pill.textContent = "Not active";
        s2Pill.className = "pill";
      }
    }
  }

  function renderAuthProviders(providers, settings, aiConfig) {
    lastRenderedProviders = providers || [];
    if (imageProviderSelect) {
      const mode = settings && settings.image_provider;
      const visible = isOwnerDevice() && Object.hasOwn(imageHelp, mode);
      $("image-provider-controls").classList.toggle("hidden", !visible);
      if (visible) {
        imageProviderSelect.value = mode;
        $("image-provider-info").textContent = imageHelp[mode];
      }
    }
    if (voiceProviderSelect && settings && settings.voice_provider) {
      voiceProviderSelect.value = settings.voice_provider;
    }
    if (codexVoiceSelect && settings && settings.codex_voice) {
      codexVoiceSelect.value = settings.codex_voice;
    }
    if (xaiVoiceSelect && settings && settings.xai_voice) {
      xaiVoiceSelect.value = settings.xai_voice;
    }
    renderAiConfig(aiConfig, settings);
    updateVoiceContextualPanels();

    const root = $("auth-providers-list");
    root.replaceChildren();
    providers.filter((p) => p.id !== "local_server").forEach((p) => {
      const card = document.createElement("div");
      card.className = "list-item";
      card.dataset.providerId = p.id;
      card.style.flexDirection = "column";
      card.style.alignItems = "stretch";

      const head = document.createElement("div");
      head.className = "row between wrap gap-xs";
      const titleWrap = document.createElement("div");
      titleWrap.className = "row gap-xs wrap";
      const title = document.createElement("div");
      title.textContent = p.label;
      titleWrap.appendChild(title);
      (AI_CAPABILITY_LABELS[p.id] || []).forEach((cap) => {
        const chip = document.createElement("span");
        chip.className = "pill";
        chip.style.fontSize = "11px";
        chip.textContent = cap;
        titleWrap.appendChild(chip);
      });
      const badge = document.createElement("span");
      badge.className = "pill " + (p.configured ? "pill-sage" : "");
      badge.textContent = p.configured ? (p.hint || "Configured") : "Not connected";
      head.append(titleWrap, badge);

      const controls = document.createElement("div");
      controls.className = "row gap-sm wrap mt-xs";

      if (p.id === "openai_codex") {
        const signInBtn = document.createElement("button");
        signInBtn.className = "btn btn-primary btn-sm";
        signInBtn.type = "button";
        signInBtn.textContent = p.configured ? "Re-authenticate ChatGPT" : "Sign in with ChatGPT";
        signInBtn.addEventListener("click", () => runAction(signInBtn, () => startCodexDeviceSignIn(), {
          errorPrefix: "ChatGPT sign-in failed",
        }));
        controls.appendChild(signInBtn);
      } else if (p.id === "xai_oauth") {
        const signInBtn = document.createElement("button");
        signInBtn.className = "btn btn-primary btn-sm";
        signInBtn.type = "button";
        signInBtn.textContent = p.configured ? "Re-authenticate xAI" : "Sign in with xAI";
        signInBtn.addEventListener("click", () => runAction(signInBtn, () => startXaiDeviceSignIn(), {
          errorPrefix: "xAI sign-in failed",
        }));
        controls.appendChild(signInBtn);
      } else {
        if (p.id === "openrouter" || p.id === "openai") {
          const oauthBtn = document.createElement("button");
          oauthBtn.className = "btn btn-secondary btn-sm";
          oauthBtn.type = "button";
          oauthBtn.textContent = window.QuackNative ? "Sign in via iOS Sheet" : "Connect OAuth";
          oauthBtn.addEventListener("click", () => runAction(oauthBtn, () => startOAuth(p.id), {
            errorPrefix: "OAuth start failed",
          }));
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
        saveBtn.addEventListener("click", () => {
          const val = keyInput.value.trim();
          if (!val) {
            showToast("Paste an API key first", "error");
            return;
          }
          runAction(saveBtn, async () => {
            await apiFetch("/api/auth/provider", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ provider: p.id, api_key: val }),
            });
            keyInput.value = "";
            await loadAppState();
            showToast(p.label + " key saved", "ok");
          }, { errorPrefix: "Save key failed" });
        });
        controls.append(keyInput, saveBtn);
      }

      if (p.configured && (p.source === "saved" || p.source === "oauth")) {
        const discBtn = document.createElement("button");
        discBtn.className = "btn btn-danger btn-sm";
        discBtn.type = "button";
        discBtn.textContent = "Disconnect";
        discBtn.addEventListener("click", () => runAction(discBtn, async () => {
          await apiFetch("/api/auth/provider", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ provider: p.id, disconnect: true }),
          });
          await loadAppState();
          showToast(p.label + " disconnected");
        }, { errorPrefix: "Disconnect failed" }));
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

  function renderMusicServices(music) {
    const owner = isOwnerDevice();
    const defPill = $("music-default-pill");
    if (defPill) {
      defPill.textContent = music.default_provider || "none";
      defPill.className = music.default_provider ? "pill pill-accent" : "pill";
    }
    const qrPanel = $("music-qr-panel");
    const challenge = music.active_challenge || null;
    if (qrPanel) {
      qrPanel.classList.toggle("hidden", !owner || !challenge);
      if (owner && challenge) {
        $("music-qr-title").textContent = "Finish linking " + (challenge.provider_id || "music");
        $("music-qr-code").textContent = challenge.user_code || "Pending";
        $("music-qr-url").textContent = challenge.qr_url || challenge.instructions || "";
      }
    }
    const root = $("music-services-list");
    if (root) {
      root.replaceChildren();
      const providers = Array.isArray(music.providers) ? music.providers : [];
      if (!providers.length) {
        const empty = document.createElement("p");
        empty.className = "muted small m-0";
        empty.textContent = "No music services configured.";
        root.appendChild(empty);
      } else {
        providers.forEach((p) => {
          const box = document.createElement("div");
          box.className = "backup-section stack-sm";
          const head = document.createElement("div");
          head.className = "row between wrap gap-sm";
          const left = document.createElement("div");
          left.className = "row gap-xs wrap";
          const title = document.createElement("strong");
          title.textContent = p.name || p.id;
          left.appendChild(title);
          if (p.is_default) {
            const defTag = document.createElement("span");
            defTag.className = "pill pill-accent";
            defTag.textContent = "Default";
            left.appendChild(defTag);
          }
          head.appendChild(left);
          if (owner) {
            const btns = document.createElement("div");
            btns.className = "row gap-xs";
            if (!p.is_default) {
              const defBtn = document.createElement("button");
              defBtn.className = "btn btn-secondary btn-sm";
              defBtn.type = "button";
              defBtn.textContent = "Set Default";
              defBtn.addEventListener("click", () => runAction(defBtn, async () => {
                await invokeTool("music.set_default", { provider: p.id });
                await loadAppState();
                showToast((p.name || p.id) + " set as default", "ok");
              }, { errorPrefix: "Set default failed" }));
              btns.appendChild(defBtn);
            }
            const linkBtn = document.createElement("button");
            linkBtn.className = "btn btn-secondary btn-sm";
            linkBtn.type = "button";
            linkBtn.textContent = "Connect";
            linkBtn.addEventListener("click", () => runAction(linkBtn, async () => {
              await invokeTool("music.account_link", { provider: p.id });
              await loadAppState();
              showToast("Follow link instructions for " + (p.name || p.id), "ok");
            }, { errorPrefix: "Link account failed" }));
            btns.appendChild(linkBtn);
            head.appendChild(btns);
          }
          box.appendChild(head);

          const accounts = Array.isArray(p.accounts) ? p.accounts : [];
          accounts.forEach((acc) => {
            const aRow = document.createElement("div");
            aRow.className = "list-item";
            const label = document.createElement("span");
            label.textContent = (acc.display_name || acc.account_id) + (acc.active ? " (Active)" : "");
            aRow.appendChild(label);
            if (owner) {
              const act = document.createElement("div");
              act.className = "row gap-xs";
              if (!acc.active) {
                const useBtn = document.createElement("button");
                useBtn.className = "btn btn-secondary btn-sm";
                useBtn.type = "button";
                useBtn.textContent = "Use";
                useBtn.addEventListener("click", () => runAction(useBtn, async () => {
                  await invokeTool("music.account_switch", { provider: p.id, account: acc.account_id });
                  await loadAppState();
                  showToast("Switched active account", "ok");
                }, { errorPrefix: "Switch failed" }));
                act.appendChild(useBtn);
              }
              const unlinkBtn = document.createElement("button");
              unlinkBtn.className = "btn btn-danger btn-sm";
              unlinkBtn.type = "button";
              unlinkBtn.textContent = "Unlink";
              unlinkBtn.addEventListener("click", () => runAction(unlinkBtn, async () => {
                await invokeTool("music.account_unlink", { provider: p.id, account: acc.account_id });
                await loadAppState();
                showToast("Unlinked account");
              }, { errorPrefix: "Unlink failed" }));
              act.appendChild(unlinkBtn);
              aRow.appendChild(act);
            }
            box.appendChild(aRow);
          });
          root.appendChild(box);
        });
      }
    }

    const spSec = $("music-speaker-section");
    if (spSec) {
      spSec.classList.toggle("hidden", !owner);
      const spList = $("music-speaker-bindings");
      if (owner && spList) {
        spList.replaceChildren();
        const prefs = Array.isArray(music.speaker_prefs) ? music.speaker_prefs : [];
        if (!prefs.length) {
          const p = document.createElement("p");
          p.className = "muted small m-0";
          p.textContent = "No speaker bindings yet.";
          spList.appendChild(p);
        } else {
          prefs.forEach((sp) => {
            const row = document.createElement("div");
            row.className = "list-item";
            const txt = document.createElement("span");
            txt.textContent = sp.speaker_id + " -> " + (sp.provider_id || "default") + (sp.account_id ? " (" + sp.account_id + ")" : "");
            const rm = document.createElement("button");
            rm.className = "btn btn-ghost btn-sm";
            rm.type = "button";
            rm.textContent = "Clear";
            rm.addEventListener("click", () => runAction(rm, async () => {
              await invokeTool("music.speaker_pref", { action: "remove", speaker_id: sp.speaker_id });
              await loadAppState();
              showToast("Speaker binding cleared");
            }, { errorPrefix: "Remove failed" }));
            row.append(txt, rm);
            spList.appendChild(row);
          });
        }
      }
    }
  }

  let currentCustomWakePhrases = [];
  let currentSettingsRevision = null;
  let customWakeBusy = false;

  function renderMusicWake(music, wake, settingsRevision) {
    if (typeof settingsRevision === "number") {
      currentSettingsRevision = settingsRevision;
    }
    renderMusicServices(music || {});
    const root = $("music-wake-summary");
    root.replaceChildren();
    const mRow = document.createElement("div");
    mRow.className = "list-item";
    const mLeft = document.createElement("span");
    mLeft.textContent = "Default music provider";
    const mRight = document.createElement("span");
    mRight.className = "accent-val";
    mRight.textContent = music.default_provider || "none";
    mRow.append(mLeft, mRight);

    const wRow = document.createElement("div");
    wRow.className = "list-item";
    const wLeft = document.createElement("span");
    wLeft.textContent = "Active wake words";
    const wRight = document.createElement("span");
    wRight.className = "accent-val";
    wRight.textContent = (wake.active || []).join(", ") || "none";
    wRow.append(wLeft, wRight);

    root.append(mRow, wRow);
    renderCustomWakePhrases(wake.custom_phrases || []);
  }

  async function saveCustomWakePhrases(btn, next, okMessage, errPrefix) {
    if (customWakeBusy) return;
    customWakeBusy = true;
    try {
      await runAction(btn, async () => {
        const args = { phrases: next };
        if (typeof currentSettingsRevision === "number") {
          args.expected_revision = currentSettingsRevision;
        }
        try {
          await invokeTool("wake.set_phrases", args);
        } catch (err) {
          await loadAppState();
          throw err;
        }
        await loadAppState();
        showToast(okMessage, "ok");
      }, { errorPrefix: errPrefix });
    } finally {
      customWakeBusy = false;
    }
  }

  function renderCustomWakePhrases(phrases) {
    currentCustomWakePhrases = Array.isArray(phrases) ? phrases.slice() : [];
    const chips = $("custom-wake-chips");
    if (!chips) return;
    chips.replaceChildren();
    if (currentCustomWakePhrases.length === 0) {
      const empty = document.createElement("span");
      empty.className = "muted small";
      empty.textContent = "Using built-in wake words (default: Hey Quack)";
      chips.append(empty);
      return;
    }
    currentCustomWakePhrases.forEach((phrase, idx) => {
      const chip = document.createElement("span");
      chip.className = "badge";
      chip.style.display = "inline-flex";
      chip.style.alignItems = "center";
      chip.style.gap = "6px";
      const label = document.createElement("span");
      label.textContent = phrase;
      const rm = document.createElement("button");
      rm.type = "button";
      rm.className = "btn btn-ghost btn-sm";
      rm.style.padding = "0 4px";
      rm.textContent = "×";
      rm.setAttribute("aria-label", "Remove " + phrase);
      rm.addEventListener("click", () => {
        const next = currentCustomWakePhrases.filter((_, i) => i !== idx);
        saveCustomWakePhrases(
          rm,
          next,
          next.length ? "Updated wake phrases" : "Restored default wake words",
          "Update wake phrases failed"
        );
      });
      chip.append(label, rm);
      chips.append(chip);
    });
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
      p.className = "muted small m-0";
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
        badge.className = "pill pill-accent";
        badge.textContent = "Today";
        titleRow.appendChild(badge);
      }

      const meta = document.createElement("div");
      meta.className = "muted small";
      const parts = [formatCountdownMeta(u, ev), formatEventSource(ev.source)];
      if (ev.share_with_linked) parts.push("Shared");
      meta.textContent = parts.join(" · ");

      left.append(titleRow, meta);
      row.appendChild(left);

      if (ev.source && ev.source.type === "manual" && ev.id) {
        const del = document.createElement("button");
        del.className = "btn btn-danger btn-sm";
        del.type = "button";
        del.textContent = "Delete";
        del.addEventListener("click", () => runAction(del, async () => {
          await apiFetch("/api/family/events?id=" + encodeURIComponent(ev.id), { method: "DELETE" });
          await loadAppState();
          showToast("Event deleted");
        }, { errorPrefix: "Delete failed" }));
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
        p.className = "muted small m-0";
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
          dismiss.addEventListener("click", () => runAction(dismiss, async () => {
            await apiFetch("/api/family/notes/dismiss", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ id: n.id }),
            });
            await loadAppState();
            showToast("Note dismissed");
          }, { errorPrefix: "Dismiss failed" }));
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
      p.className = "muted small m-0";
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
      scopeBadge.className = "pill " + (isSameHome ? "pill-accent" : "pill-sage");
      scopeBadge.textContent = isSameHome ? "Same Home" : "Linked Home";
      left.append(name, scopeBadge);

      const actions = document.createElement("div");
      actions.className = "row gap-xs";

      const syncBtn = document.createElement("button");
      syncBtn.className = "btn btn-secondary btn-sm";
      syncBtn.type = "button";
      syncBtn.textContent = "Sync";
      syncBtn.addEventListener("click", () => runAction(syncBtn, async () => {
        await apiFetch("/api/link/sync", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ peer_id: p.id }),
        });
        await loadAppState();
        showToast("Synced " + (p.name || p.id), "ok");
      }, { errorPrefix: "Sync failed" }));

      const unlinkBtn = document.createElement("button");
      unlinkBtn.className = "btn btn-danger btn-sm";
      unlinkBtn.type = "button";
      unlinkBtn.textContent = "Unlink";
      unlinkBtn.addEventListener("click", () => runAction(unlinkBtn, async () => {
        await apiFetch("/api/link/peer?id=" + encodeURIComponent(p.id), { method: "DELETE" });
        await loadAppState();
        showToast("Unlinked " + (p.name || p.id));
      }, { errorPrefix: "Unlink failed" }));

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
      if (isSameHome) capItems.push(["sync_focus", "Sync Focus"]);
      if (isSameHome) capItems.push(["sync_media", "Media Handoff"]);
      capItems.forEach(([key, labelText]) => {
        const lbl = document.createElement("label");
        lbl.className = "switch";
        const cb = document.createElement("input");
        cb.type = "checkbox";
        cb.checked = Boolean(p.capabilities && p.capabilities[key]);
        cb.addEventListener("change", async () => {
          const patch = { peer_id: p.id };
          patch[key] = cb.checked;
          cb.disabled = true;
          try {
            await apiFetch("/api/link/update", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(patch),
            });
            await loadAppState();
            showToast("Updated " + (p.name || p.id), "ok");
          } catch (err) {
            cb.checked = !cb.checked;
            showToast("Update failed: " + err.message, "error");
          } finally {
            cb.disabled = false;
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
      p.className = "muted small m-0";
      p.textContent = "Add a Phone photo album in Photos first to share it.";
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

  function renderPairedDevices(devices, currentDevice) {
    const root = $("paired-devices-list");
    root.replaceChildren();
    if (!devices.length) {
      const p = document.createElement("p");
      p.className = "muted small m-0";
      p.textContent = "No paired devices.";
      root.appendChild(p);
      return;
    }
    const viewerIsOwner = isOwnerDevice();
    const currentId = currentDevice && currentDevice.id;
    const ownerCount = devices.filter((d) => (d.role || "owner") === "owner").length;
    devices.forEach((d) => {
      const role = d.role || "owner";
      const isSelf = Boolean(currentId && d.id === currentId);
      const row = document.createElement("div");
      row.className = "list-item";
      const left = document.createElement("div");
      const name = document.createElement("div");
      name.textContent = (d.device_name || "Device") + (isSelf ? " (This phone)" : "");
      const meta = document.createElement("div");
      meta.className = "muted small";
      meta.textContent = (d.client_kind || "web") + " · " + (role === "owner" ? "Owner" : "Member");
      left.append(name, meta);

      const actions = document.createElement("div");
      actions.className = "row gap-xs wrap";

      if (viewerIsOwner && role === "member") {
        const promote = document.createElement("button");
        promote.className = "btn btn-secondary btn-sm";
        promote.type = "button";
        promote.textContent = "Make Owner";
        promote.addEventListener("click", () => runAction(promote, async () => {
          await apiFetch("/api/pair/devices/role", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ id: d.id, role: "owner" }),
          });
          await loadAppState();
          showToast("Device promoted to Owner", "ok");
        }, { errorPrefix: "Role update failed" }));
        actions.appendChild(promote);
      } else if (viewerIsOwner && role === "owner" && ownerCount > 1 && !isSelf) {
        const demote = document.createElement("button");
        demote.className = "btn btn-ghost btn-sm";
        demote.type = "button";
        demote.textContent = "Make Member";
        demote.addEventListener("click", () => runAction(demote, async () => {
          await apiFetch("/api/pair/devices/role", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ id: d.id, role: "member" }),
          });
          await loadAppState();
          showToast("Device set to Member");
        }, { errorPrefix: "Role update failed" }));
        actions.appendChild(demote);
      }

      if (viewerIsOwner || isSelf) {
        const rev = document.createElement("button");
        rev.className = "btn btn-danger btn-sm";
        rev.type = "button";
        rev.textContent = isSelf ? "Unpair" : "Revoke";
        rev.addEventListener("click", () => runAction(rev, async () => {
          const res = await apiFetch("/api/pair/devices?id=" + encodeURIComponent(d.id), { method: "DELETE" });
          await loadAppState();
          if (res && res.pull_token_configured && !isSelf) {
            showToast("Device revoked · Rotate Backup Sync Token if shared");
          } else {
            showToast(isSelf ? "Device unpaired" : "Device revoked");
          }
        }, { errorPrefix: "Revoke failed" }));
        actions.appendChild(rev);
      }

      row.append(left, actions);
      root.appendChild(row);
    });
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
        showToast((label || "Text") + " copied", "ok");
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
    showToast(ok ? (label || "Text") + " copied" : "Select and copy manually", ok ? "ok" : undefined);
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
    const cur = $("backup-rotate-current-key");
    if (val) val.textContent = "";
    if (panel) panel.classList.add("hidden");
    if (cur) cur.value = "";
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
      || (state.activeTab === "settings" && state.snapshot?.voice_memory?.enabled)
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
      if (err.status !== 401 && !state.voiceMemoryBusy && previous === state.snapshot?.voice_memory) {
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
      if (action === "confirm") showToast("Voice learning confirmed", "ok");
      if (action === "allow_private") showToast("Memory allowed for this request", "ok");
      if (action === "deny_private") showToast("Memory declined for this request");
    } catch (err) {
      if (request && err.status === 409) state.decidedVoiceRequest = request;
      if (err.status !== 401) {
        showToast(err.message, "error");
        await loadAppState();
      }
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
      badge.className = "pill pill-accent";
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

    const revealBtn = $("btn-backup-recovery-key");
    const rotateDetails = $("backup-rotate-details");
    const hint = $("backup-recovery-hint");
    if (status.recovery_key_revealed) {
      if (revealBtn) revealBtn.classList.add("hidden");
      if (rotateDetails) rotateDetails.classList.remove("hidden");
      if (hint) {
        hint.textContent = status.recovery_key_locked
          ? "Locked after unpair-all. Rotate with your saved key below, or run quackctl backup keygen locally."
          : "Already shown once. Save your offline copy, or rotate below using your current key.";
      }
    } else {
      if (revealBtn) revealBtn.classList.remove("hidden");
      if (rotateDetails) rotateDetails.classList.add("hidden");
      if (hint) {
        hint.textContent = "Shown once to save offline. Required to decrypt backups on a new display.";
      }
    }
  }

  async function loadBackupStatus() {
    if (!isOwnerDevice()) return;
    try {
      const status = await apiFetch("/api/backup/status");
      renderBackupStatus(status);
    } catch (err) {
      if (err.status === 401 || err.status === 403) return;
      const summary = $("backup-status-summary");
      if (summary) summary.textContent = "Backup status unavailable";
    }
  }

  async function revealRecoveryKey() {
    return runAction($("btn-backup-recovery-key"), async () => {
      try {
        const res = await apiFetch("/api/backup/recovery-key", { method: "POST" });
        $("backup-recovery-value").textContent = res.recovery_key || "";
        $("backup-recovery-panel").classList.remove("hidden");
        await loadBackupStatus();
      } catch (err) {
        if (err.status === 409) {
          await loadBackupStatus();
        }
        throw err;
      }
    }, { errorPrefix: "Failed to load Recovery Key" });
  }

  async function rotateRecoveryKey() {
    const input = $("backup-rotate-current-key");
    const current = (input && input.value ? input.value : "").trim();
    if (!current) {
      showToast("Enter your saved current recovery key first", "error");
      return;
    }
    return runAction($("btn-backup-rotate-key"), async () => {
      const res = await apiFetch("/api/backup/recovery-key", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ rotate: true, current_recovery_key: current }),
      });
      if (input) input.value = "";
      $("backup-recovery-value").textContent = res.recovery_key || "";
      $("backup-recovery-panel").classList.remove("hidden");
      await loadBackupStatus();
      showToast("Recovery key rotated — save your new copy now", "ok");
    }, { errorPrefix: "Key rotation failed" });
  }

  async function generateHaPullToken() {
    return runAction($("btn-backup-pull-token"), async () => {
      const res = await apiFetch("/api/backup/pull-token", { method: "POST" });
      $("backup-pull-token-value").textContent = res.pull_token || "";
      $("backup-ha-snippet").textContent = buildHaSnippet(res.pull_url, res.pull_token);
      $("backup-ha-token-panel").classList.remove("hidden");
      await loadBackupStatus();
      showToast("Sync token generated", "ok");
    }, { errorPrefix: "Token generation failed" });
  }

  async function downloadBackupNow() {
    return runAction($("btn-backup-download"), async () => {
      const res = await fetch("/api/backup/latest", { credentials: "same-origin" });
      if (res.status === 401) {
        handleSessionExpired("Your pairing session expired. Pair again to download backups.");
        return;
      }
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
      showToast("Encrypted backup downloaded", "ok");
    }, { errorPrefix: "Download failed" });
  }

  async function restoreBackupFromFile() {
    const keyInput = $("backup-restore-key");
    const fileInput = $("backup-restore-file");
    const resultEl = $("backup-restore-result");
    const btn = $("btn-backup-restore");

    const key = (keyInput.value || "").trim();
    const file = fileInput.files && fileInput.files[0];
    resultEl.classList.remove("hidden", "error-text", "success-text", "muted");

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

    setButtonLoading(btn, true);
    resultEl.classList.add("muted");
    resultEl.textContent = "Decrypting and restoring backup…";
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
      const downgradeNote = res.policy_downgrade_warning
        ? " Warning: restored backup relaxed Kids Mode or widened the channel allowlist — review YouTube & Kids Mode settings."
        : "";
      resultEl.classList.remove("muted");
      resultEl.classList.add("success-text");
      resultEl.textContent = "Restored " + count + " files." + restartNote + downgradeNote;
      showToast(
        res.policy_downgrade_warning
          ? "Backup restored — review Kids Mode settings"
          : "Backup restored (" + count + " files)",
        "ok"
      );
      await loadAppState();
    } catch (err) {
      resultEl.classList.remove("muted");
      resultEl.classList.add("error-text");
      resultEl.textContent = "Restore failed: " + err.message;
      showToast("Restore failed: " + err.message, "error");
    } finally {
      setButtonLoading(btn, false);
    }
  }

  function formatMb(bytes) {
    return (Math.max(0, Number(bytes) || 0) / (1024 * 1024)).toFixed(1);
  }

  function readYouTubeRoomFromForm() {
    const clamp = (val, min, max, fallback) => {
      const n = Number.parseInt(String(val), 10);
      if (!Number.isFinite(n)) return fallback;
      return Math.min(max, Math.max(min, n));
    };
    return {
      calm_browse: Boolean($("yt-calm-browse").checked),
      kids_mode_enabled: Boolean($("yt-kids-mode").checked),
      daily_limit_mins: clamp($("yt-daily-limit").value, 0, 600, 30),
      bedtime_start_hour: clamp($("yt-bedtime-start").value, 0, 23, 20),
      bedtime_end_hour: clamp($("yt-bedtime-end").value, 0, 23, 7),
      count_audio_only_towards_limit: Boolean($("yt-count-audio-only").checked),
      allow_music_during_bedtime: Boolean($("yt-allow-music-bedtime").checked),
      block_external_receivers_in_kids_mode: Boolean($("yt-block-external").checked),
    };
  }

  function renderYouTubePolicy(snap) {
    state.youtubePolicy = snap || null;
    const badge = $("yt-policy-badge");
    const statusLine = $("yt-policy-status-line");
    const unlockBtn = $("btn-yt-unlock-today");
    if (!badge || !statusLine) return;
    if (!snap) {
      badge.textContent = "Unavailable";
      badge.className = "pill";
      statusLine.textContent = "YouTube policy unavailable.";
      return;
    }

    const room = snap.room || {};
    const status = snap.status || {};
    const allowlist = Array.isArray(snap.household_allowlist) ? snap.household_allowlist : [];

    $("yt-calm-browse").checked = Boolean(room.calm_browse);
    $("yt-kids-mode").checked = Boolean(room.kids_mode_enabled);
    $("yt-block-external").checked = room.block_external_receivers_in_kids_mode !== false;
    $("yt-count-audio-only").checked = Boolean(room.count_audio_only_towards_limit);
    $("yt-allow-music-bedtime").checked = Boolean(room.allow_music_during_bedtime);
    $("yt-daily-limit").value = String(room.daily_limit_mins ?? 30);
    $("yt-bedtime-start").value = String(room.bedtime_start_hour ?? 20);
    $("yt-bedtime-end").value = String(room.bedtime_end_hour ?? 7);

    const usedMins = Math.floor((status.used_secs_today ?? 0) / 60);
    const remSecs = status.remaining_secs_today;
    const remMins = typeof remSecs === "number" ? Math.ceil(Math.max(0, remSecs) / 60) : null;

    if (!room.kids_mode_enabled) {
      badge.textContent = room.calm_browse === false ? "Standard" : "Calm Browse";
      badge.className = "pill";
      statusLine.textContent = "Kids Mode is off · " + usedMins + " min watched today";
    } else if (status.unlocked_for_today) {
      badge.textContent = "Unlocked Today";
      badge.className = "pill pill-sage";
      statusLine.textContent = "Unlocked for today by Owner · " + usedMins + " min watched";
    } else if (status.blocked_reason) {
      badge.textContent = "Paused";
      badge.className = "pill pill-warn";
      statusLine.textContent = "Blocked (" + String(status.blocked_reason).replace(/_/g, " ") + ") · " + usedMins + " min used today";
    } else {
      badge.textContent = "Kids Mode";
      badge.className = "pill pill-accent";
      statusLine.textContent = remMins !== null
        ? (remMins + " min remaining today · " + usedMins + " min used")
        : ("Kids Mode active · " + usedMins + " min used today");
    }

    if (unlockBtn) {
      unlockBtn.textContent = status.unlocked_for_today ? "Re-Lock Kids Mode" : "Unlock Today";
    }

    const countEl = $("yt-allowlist-count");
    if (countEl) {
      countEl.textContent = allowlist.length === 1 ? "1 channel" : (allowlist.length + " channels");
    }
    const listRoot = $("yt-allowlist-list");
    if (!listRoot) return;
    listRoot.replaceChildren();
    if (!allowlist.length) {
      const empty = document.createElement("p");
      empty.className = "muted small m-0";
      empty.textContent = "No allowlisted channels yet. Add curated UC… channels for Kids Mode.";
      listRoot.appendChild(empty);
      return;
    }
    for (const ch of allowlist) {
      const item = document.createElement("div");
      item.className = "list-item";

      const left = document.createElement("div");
      const title = document.createElement("div");
      title.textContent = ch.name || ch.channel_id;
      const sub = document.createElement("div");
      sub.className = "muted small";
      sub.textContent = ch.channel_id || "";
      left.appendChild(title);
      left.appendChild(sub);

      const rmBtn = document.createElement("button");
      rmBtn.type = "button";
      rmBtn.className = "btn btn-danger btn-sm";
      rmBtn.textContent = "Remove";
      rmBtn.addEventListener("click", () => removeYouTubeAllowlistChannel(ch.channel_id, rmBtn));

      item.appendChild(left);
      item.appendChild(rmBtn);
      listRoot.appendChild(item);
    }
  }

  async function loadYouTubePolicy() {
    if (!isOwnerDevice()) return;
    try {
      const snap = await apiFetch("/api/youtube/policy");
      renderYouTubePolicy(snap);
    } catch (_) {
      renderYouTubePolicy(null);
    }
  }

  async function updateYouTubePolicy(payload, triggerBtn, okMsg) {
    return runAction(triggerBtn, async () => {
      const snap = await apiFetch("/api/youtube/policy", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      renderYouTubePolicy(snap);
      if (okMsg) showToast(okMsg, "ok");
      return snap;
    }, { errorPrefix: "YouTube policy update failed" });
  }

  async function saveYouTubeRoomPolicy(triggerBtn, okMsg) {
    const res = await updateYouTubePolicy(
      { room: readYouTubeRoomFromForm() },
      triggerBtn,
      okMsg || "YouTube room policy saved"
    );
    if (!res && state.youtubePolicy) {
      renderYouTubePolicy(state.youtubePolicy);
    }
  }

  async function addYouTubeAllowlistChannel(e) {
    e.preventDefault();
    const idInput = $("yt-channel-id");
    const nameInput = $("yt-channel-name");
    const channelId = (idInput.value || "").trim();
    const name = (nameInput.value || "").trim();
    if (!/^[A-Za-z0-9_-]{8,40}$/.test(channelId)) {
      showToast("Channel ID must be 8–40 letters, digits, _ or - (e.g. UC…)", "error");
      return;
    }
    if (!name) {
      showToast("Enter a friendly channel name", "error");
      return;
    }
    const existing = (state.youtubePolicy && Array.isArray(state.youtubePolicy.household_allowlist))
      ? state.youtubePolicy.household_allowlist.slice()
      : [];
    const next = existing.filter((c) => c.channel_id !== channelId);
    next.push({ channel_id: channelId, name });
    const updated = await updateYouTubePolicy(
      { household_allowlist: next },
      $("btn-yt-allowlist-add"),
      "Added channel to household allowlist"
    );
    if (updated) {
      idInput.value = "";
      nameInput.value = "";
    }
  }

  async function removeYouTubeAllowlistChannel(channelId, btn) {
    const existing = (state.youtubePolicy && Array.isArray(state.youtubePolicy.household_allowlist))
      ? state.youtubePolicy.household_allowlist
      : [];
    const next = existing.filter((c) => c.channel_id !== channelId);
    await updateYouTubePolicy(
      { household_allowlist: next },
      btn,
      "Removed channel from allowlist"
    );
  }

  function renderPinnedMusic(data) {
    state.pinnedMusic = data || null;
    const usageEl = $("pinned-music-usage");
    const barEl = $("pinned-music-bar");
    const progEl = $("pinned-music-progress");
    const listRoot = $("pinned-music-list");
    if (!listRoot) return;

    const total = (data && Number(data.total_bytes)) || 0;
    const maxBytes = (data && Number(data.max_bytes)) || (80 * 1024 * 1024);
    const items = (data && Array.isArray(data.items)) ? data.items : [];
    const pct = maxBytes > 0 ? Math.min(100, Math.round((total / maxBytes) * 100)) : 0;

    if (usageEl) {
      usageEl.textContent = formatMb(total) + " / " + Math.round(maxBytes / (1024 * 1024)) + " MB";
    }
    if (barEl) {
      barEl.style.width = pct + "%";
    }
    if (progEl) {
      progEl.setAttribute("aria-valuenow", String(pct));
    }

    listRoot.replaceChildren();
    if (!items.length) {
      const empty = document.createElement("p");
      empty.className = "muted small m-0";
      empty.textContent = "No pinned morning favorites yet.";
      listRoot.appendChild(empty);
      return;
    }
    for (const entry of items) {
      const row = document.createElement("div");
      row.className = "list-item";

      const left = document.createElement("div");
      const title = document.createElement("div");
      title.textContent = entry.title || entry.id;
      const metaParts = [];
      if (entry.artist) metaParts.push(entry.artist);
      if (typeof entry.size_bytes === "number") metaParts.push(formatBytes(entry.size_bytes));
      const sub = document.createElement("div");
      sub.className = "muted small";
      sub.textContent = metaParts.join(" · ");
      left.appendChild(title);
      left.appendChild(sub);

      const unpinBtn = document.createElement("button");
      unpinBtn.type = "button";
      unpinBtn.className = "btn btn-danger btn-sm";
      unpinBtn.textContent = "Unpin";
      unpinBtn.addEventListener("click", () => unpinMorningFavorite(entry.id, unpinBtn));

      row.appendChild(left);
      row.appendChild(unpinBtn);
      listRoot.appendChild(row);
    }
  }

  async function loadPinnedMusic() {
    if (!isOwnerDevice()) return;
    try {
      const data = await apiFetch("/api/music/pinned");
      renderPinnedMusic(data);
    } catch (_) {
      renderPinnedMusic(null);
    }
  }

  async function unpinMorningFavorite(id, btn) {
    await runAction(btn, async () => {
      await apiFetch("/api/music/pinned?id=" + encodeURIComponent(id), {
        method: "DELETE",
      });
      await loadPinnedMusic();
      showToast("Unpinned favorite", "ok");
    }, { errorPrefix: "Unpin failed" });
  }

  async function loadAppState(triggerBtn) {
    setButtonLoading(triggerBtn, true);
    try {
      const info = await apiFetch("/api/info", { _skipAuthReset: true });
      state.info = info;
      $("unit-name").textContent = info.name || "Quack";
      $("unit-subtitle").textContent = info.friendly_url || "Local Companion";
      $("pair-unit-name").textContent = info.name || "Quack";
      $("pair-btn-name").textContent = info.name || "Quack";

      if (!info.paired) {
        if (state.paired) {
          handleSessionExpired("Pair this phone again to reconnect to your display.");
        } else {
          setPairedUi(false);
        }
        return;
      }
      const data = await apiFetch("/api/state");
      setPairedUi(true);
      renderState(data);
      if (state.activeTab === "photos") {
        prefetchPhoneThumbnails((data.screensaver && data.screensaver.albums) || []);
      }
      loadBackupStatus();
      loadYouTubePolicy();
      loadPinnedMusic();
    } catch (err) {
      if (err.status !== 401) {
        showToast("Sync error: " + err.message, "error");
      }
    } finally {
      setButtonLoading(triggerBtn, false);
    }
  }

  function switchTab(rawName) {
    let name = rawName;
    let scrollToFamily = false;
    if (name === "family" || name === "accounts") {
      scrollToFamily = name === "family";
      name = "settings";
    }
    state.activeTab = name;
    if (name !== "settings" && state.snapshot?.voice_memory) {
      state.snapshot.voice_memory = { ...state.snapshot.voice_memory, private_request: null };
    }
    renderVoiceMemory(state.snapshot?.voice_memory);
    document.querySelectorAll(".tab-panel").forEach((p) => {
      p.classList.toggle("hidden", p.id !== "tab-" + name);
    });
    document.querySelectorAll(".tab-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.tab === name);
    });
    if (name !== "settings") {
      hideRecoveryKeyPanel();
    }
    if (name === "photos") {
      prefetchPhoneThumbnails((state.snapshot && state.snapshot.screensaver && state.snapshot.screensaver.albums) || []);
    } else if (name === "sounds") {
      searchSounds();
    } else if (name === "settings") {
      loadBackupStatus();
      loadYouTubePolicy();
      loadPinnedMusic();
      if (scrollToFamily) {
        const fam = $("family-section");
        if (fam && typeof fam.scrollIntoView === "function") {
          fam.scrollIntoView({ behavior: "smooth", block: "start" });
        }
      }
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

    $("btn-refresh").addEventListener("click", () => loadAppState($("btn-refresh")));
    $("btn-pair-request").addEventListener("click", requestTapPairing);
    $("btn-pair-cancel").addEventListener("click", () => {
      stopPairPoll();
      $("pair-pending").classList.add("hidden");
      $("pair-idle").classList.remove("hidden");
    });
    $("btn-manual-claim").addEventListener("click", () => {
      claimQrCode($("manual-pair-code").value, $("btn-manual-claim"));
    });
    if ($("btn-locale-suggestion-add")) {
      $("btn-locale-suggestion-add").addEventListener("click", acceptLocaleSuggestion);
    }
    if ($("btn-locale-suggestion-dismiss")) {
      $("btn-locale-suggestion-dismiss").addEventListener("click", () => {
        state.suggestedLanguage = null;
        renderLocaleSuggestionChip(null);
      });
    }

    document.querySelectorAll(".tab-btn").forEach((btn) => {
      btn.addEventListener("click", () => switchTab(btn.dataset.tab));
    });

    document.querySelectorAll("[data-focus]").forEach((btn) => {
      btn.addEventListener("click", () => runAction(btn, async () => {
        await invokeTool("focus.set", { mode: btn.dataset.focus });
        await loadAppState();
      }, { errorPrefix: "Focus update failed" }));
    });

    document.querySelectorAll("[data-clock]").forEach((btn) => {
      btn.addEventListener("click", () => runAction(btn, async () => {
        await invokeTool("settings.patch", { clock_face: btn.dataset.clock });
        await loadAppState();
      }, { errorPrefix: "Clock face update failed" }));
    });

    document.querySelectorAll("[data-accent]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const accent = btn.dataset.accent;
        applyAccentPreset(accent);
        runAction(btn, async () => {
          await invokeTool("settings.patch", { accent });
          await loadAppState();
        }, { errorPrefix: "Accent update failed" });
      });
    });

    $("range-volume").addEventListener("input", () => {
      $("val-volume").textContent = $("range-volume").value + "%";
    });
    $("range-volume").addEventListener("change", () => runAction(null, async () => {
      await invokeTool("settings.patch", { volume: Number($("range-volume").value) });
    }, { errorPrefix: "Volume update failed" }));

    $("range-brightness").addEventListener("input", () => {
      $("val-brightness").textContent = $("range-brightness").value + "%";
    });
    $("range-brightness").addEventListener("change", () => runAction(null, async () => {
      await invokeTool("settings.patch", { brightness: Number($("range-brightness").value) });
    }, { errorPrefix: "Brightness update failed" }));

    $("btn-mute").addEventListener("click", () => runAction($("btn-mute"), async () => {
      const curMuted = Boolean(
        state.snapshot && state.snapshot.settings && state.snapshot.settings.settings && state.snapshot.settings.settings.muted
      );
      await invokeTool("settings.patch", { muted: !curMuted });
      await loadAppState();
    }, { errorPrefix: "Mute toggle failed" }));

    $("weather-city-form").addEventListener("submit", async (event) => {
      event.preventDefault();
      const form = event.currentTarget;
      const city = $("weather-city");
      const automatic = event.submitter?.name === "automatic";
      const location = automatic ? "auto" : city.value.trim();
      if (!location || form.getAttribute("aria-busy") === "true") return;
      const status = $("weather-city-status");
      const btn = automatic ? $("btn-weather-auto") : $("btn-weather-save");
      form.setAttribute("aria-busy", "true");
      setButtonLoading(btn, true);
      status.classList.remove("hidden", "error-text", "success-text");
      status.classList.add("muted");
      status.textContent = "Updating location…";
      try {
        const result = await invokeTool("weather.set_location", { location });
        city.value = "";
        status.classList.remove("muted");
        status.classList.add("success-text");
        status.textContent = result.mode === "auto" ? "Using automatic location." : "Home city updated.";
        await loadAppState();
      } catch (error) {
        status.classList.remove("muted");
        status.classList.add("error-text");
        status.textContent = error.message || "Could not update the home city. Try again.";
      } finally {
        setButtonLoading(btn, false);
        form.removeAttribute("aria-busy");
      }
    });

    document.querySelectorAll("[data-timer-secs]").forEach((btn) => {
      btn.addEventListener("click", () => runAction(btn, async () => {
        await invokeTool("timer.set", { duration_secs: Number(btn.dataset.timerSecs) });
        await loadAppState();
        showToast("Timer started", "ok");
      }, { errorPrefix: "Timer failed" }));
    });

    // Unified Photos & Albums controls
    $("btn-toggle-add-album").addEventListener("click", () => {
      setAddAlbumStatus("");
      setAddAlbumOpen(!state.addAlbumOpen);
    });
    $("btn-cancel-add-album").addEventListener("click", () => {
      setAddAlbumStatus("");
      setAddAlbumOpen(false);
    });
    $("btn-cancel-phone-album").addEventListener("click", () => {
      setAddAlbumOpen(false);
    });

    document.querySelectorAll("[data-album-mode]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.addAlbumMode = btn.dataset.albumMode;
        setAddAlbumStatus("");
        renderAddAlbumMode();
      });
    });

    $("btn-screensaver-start").addEventListener("click", () => runAction($("btn-screensaver-start"), async () => {
      await invokeTool("screensaver.start", {});
      await loadAppState();
      showToast("Photo frame started", "ok");
    }, { errorPrefix: "Could not start photo frame" }));

    $("btn-screensaver-next").addEventListener("click", () => runAction($("btn-screensaver-next"), async () => {
      await invokeTool("screensaver.next", {});
    }, { errorPrefix: "Next photo failed" }));

    $("btn-screensaver-stop").addEventListener("click", () => runAction($("btn-screensaver-stop"), async () => {
      await invokeTool("screensaver.stop", {});
      await loadAppState();
      showToast("Photo frame stopped");
    }, { errorPrefix: "Stop failed" }));

    $("btn-sync-albums").addEventListener("click", () => runAction($("btn-sync-albums"), async () => {
      const res = await invokeTool("screensaver.sync_now", {});
      await loadAppState();
      const list = (res && Array.isArray(res.synced)) ? res.synced : [];
      const errored = list.find((item) => item && item.last_error);
      if (errored) {
        showToast("Sync issue on " + (errored.label || errored.id) + ": " + errored.last_error, "error");
      } else {
        const total = list.reduce((sum, item) => sum + Number((item && item.photo_count) || 0), 0);
        showToast("Synced " + total + (total === 1 ? " photo" : " photos"), "ok");
      }
    }, { errorPrefix: "Album sync failed" }));

    $("form-add-album").addEventListener("submit", async (e) => {
      e.preventDefault();
      const urlInput = $("shared-album-url");
      const labelInput = $("shared-album-label");
      const submitBtn = $("btn-add-shared-submit");
      const rawUrl = urlInput.value.replace(/[\u200B-\u200F\u202A-\u202E\u2060-\u206F\uFEFF]/g, "").trim();
      const rawLabel = labelInput.value.trim();
      if (!rawUrl) {
        setAddAlbumStatus("Paste an iCloud Shared Album link, Google Photos link, or bare iCloud token.", "error");
        return;
      }

      setButtonLoading(submitBtn, true);
      setAddAlbumStatus("Adding album…");
      try {
        const added = await invokeTool("screensaver.add_album", {
          label: rawLabel,
          url_or_token: rawUrl,
        });
        const album = added && added.album;
        const albumId = album && album.id;
        const albumLabel = (album && album.label) || rawLabel || "Album";

        setAddAlbumStatus("Syncing album…");
        let syncResult = null;
        let syncErr = null;
        if (albumId) {
          try {
            const syncResp = await invokeTool("screensaver.sync_now", { album_id: albumId });
            syncResult = syncResp && Array.isArray(syncResp.synced) ? syncResp.synced[0] : null;
          } catch (err) {
            syncErr = err.message || "Sync failed";
          }
        }

        await loadAppState();

        const effectiveErr = syncErr || (syncResult && syncResult.last_error);
        if (effectiveErr) {
          const hasGuidance = /Public Website|link sharing|sign-in|Shared Album/i.test(effectiveErr);
          setAddAlbumStatus(
            "Album saved, but sync failed: " + effectiveErr +
              (hasGuidance ? "" : " Check that the link is valid and Public Website or link sharing is turned on."),
            "warn"
          );
          showToast("Album added with sync issue", "error");
        } else {
          const count = syncResult ? Number(syncResult.photo_count ?? 0) : 0;
          urlInput.value = "";
          labelInput.value = "";
          setAddAlbumStatus("");
          setAddAlbumOpen(false);
          showToast("Added " + albumLabel + " · " + count + (count === 1 ? " photo" : " photos"), "ok");
        }
      } catch (err) {
        if (err.status !== 401) {
          setAddAlbumStatus("Could not add album: " + err.message, "error");
        }
      } finally {
        setButtonLoading(submitBtn, false);
      }
    });

    $("photo-file-input").addEventListener("change", async (e) => {
      const files = Array.from(e.target.files || []);
      e.target.value = "";
      if (!files.length) return;
      const label = $("phone-album-label").value.trim() || "Family Favorites";
      await uploadPhotoFilesToAlbum(files, { label }, {
        wrap: $("upload-progress-wrap"),
        bar: $("upload-progress-bar"),
        text: $("upload-progress"),
      });
    });

    $("album-add-more-input").addEventListener("change", async (e) => {
      const files = Array.from(e.target.files || []);
      e.target.value = "";
      const target = state.uploadTargetAlbum;
      state.uploadTargetAlbum = null;
      if (!files.length || !target) return;
      await uploadPhotoFilesToAlbum(files, target, {
        wrap: $("album-upload-banner"),
        bar: $("album-upload-bar"),
        text: $("album-upload-text"),
      });
    });

    // Family & Linked Units
    $("form-add-family-event").addEventListener("submit", async (e) => {
      e.preventDefault();
      const title = $("family-event-title").value.trim();
      const kind = $("family-event-kind").value;
      const month = Number($("family-event-month").value);
      const day = Number($("family-event-day").value);
      const yearRaw = $("family-event-year").value.trim();
      const year = yearRaw ? Number(yearRaw) : null;
      const share = $("family-event-share").checked;
      await runAction($("btn-save-family-event"), async () => {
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
        showToast("Event saved", "ok");
      }, { errorPrefix: "Save failed" });
    });

    $("form-send-family-note").addEventListener("submit", async (e) => {
      e.preventDefault();
      const peerId = $("family-note-peer").value;
      const text = $("family-note-text").value.trim();
      if (!peerId || !text) return;
      await runAction($("btn-send-family-note"), async () => {
        await apiFetch("/api/family/notes/send", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ peer_id: peerId, text }),
        });
        $("family-note-text").value = "";
        showToast("Note sent", "ok");
      }, { errorPrefix: "Send failed" });
    });

    $("btn-create-invite").addEventListener("click", () => runAction($("btn-create-invite"), async () => {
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
      showToast("Invite created", "ok");
    }, { errorPrefix: "Invite failed" }));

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
      await runAction($("btn-link-join-submit"), async () => {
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
        showToast("Unit linked", "ok");
      }, { errorPrefix: "Link failed" });
    });

    $("btn-link-sync-all").addEventListener("click", () => runAction($("btn-link-sync-all"), async () => {
      await apiFetch("/api/link/sync", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({}),
      });
      await loadAppState();
      showToast("Linked units synced", "ok");
    }, { errorPrefix: "Sync failed" }));

    $("btn-save-shared-albums").addEventListener("click", () => runAction($("btn-save-shared-albums"), async () => {
      const albums = [];
      document.querySelectorAll("#shared-albums-list input[type='checkbox'][data-shared-slug]").forEach((cb) => {
        if (cb.checked && cb.dataset.sharedSlug) albums.push(cb.dataset.sharedSlug);
      });
      await apiFetch("/api/link/shared-albums", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ albums }),
      });
      await loadAppState();
      showToast("Shared albums saved", "ok");
    }, { errorPrefix: "Save failed" }));

    // Sounds
    $("btn-sounds-search").addEventListener("click", () => searchSounds($("btn-sounds-search")));
    $("sounds-query").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        searchSounds($("btn-sounds-search"));
      }
    });
    $("btn-sounds-close").addEventListener("click", () => runAction($("btn-sounds-close"), async () => {
      await invokeTool("sounds.close", {});
      showToast("Sound stopped");
    }, { errorPrefix: "Stop sound failed" }));

    // Voice Memory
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

    // YouTube & Kids Mode (Owner-only)
    for (const id of [
      "yt-calm-browse",
      "yt-kids-mode",
      "yt-block-external",
      "yt-count-audio-only",
      "yt-allow-music-bedtime",
    ]) {
      const toggle = $(id);
      if (toggle) {
        toggle.addEventListener("change", () => saveYouTubeRoomPolicy(null, "YouTube policy updated"));
      }
    }
    const ytSaveBtn = $("btn-yt-policy-save");
    if (ytSaveBtn) {
      ytSaveBtn.addEventListener("click", () => saveYouTubeRoomPolicy(ytSaveBtn, "YouTube room schedule saved"));
    }
    const ytUnlockBtn = $("btn-yt-unlock-today");
    if (ytUnlockBtn) {
      ytUnlockBtn.addEventListener("click", () => {
        const alreadyUnlocked = Boolean(
          state.youtubePolicy && state.youtubePolicy.status && state.youtubePolicy.status.unlocked_for_today
        );
        updateYouTubePolicy(
          { unlock_today: !alreadyUnlocked },
          ytUnlockBtn,
          alreadyUnlocked ? "Kids Mode re-locked" : "Kids Mode unlocked for today"
        );
      });
    }
    const ytResetBtn = $("btn-yt-reset-today");
    if (ytResetBtn) {
      ytResetBtn.addEventListener("click", () => {
        updateYouTubePolicy({ reset_used_today: true }, ytResetBtn, "Reset today's watch timer");
      });
    }
    const ytAllowForm = $("form-yt-allowlist-add");
    if (ytAllowForm) {
      ytAllowForm.addEventListener("submit", addYouTubeAllowlistChannel);
    }

    // Backup & Restore
    $("btn-backup-download").addEventListener("click", downloadBackupNow);
    $("btn-backup-recovery-key").addEventListener("click", revealRecoveryKey);
    $("btn-backup-rotate-key").addEventListener("click", rotateRecoveryKey);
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
      showToast("Saved quack-recovery-key.txt", "ok");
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
    const spSave = $("btn-speaker-pref-save");
    if (spSave) {
      spSave.addEventListener("click", () => {
        const speakerId = $("speaker-pref-id").value.trim();
        const provider = $("speaker-pref-provider").value.trim();
        const account = $("speaker-pref-account").value.trim();
        if (!speakerId) {
          showToast("Enter a speaker ID first", "error");
          return;
        }
        runAction(spSave, async () => {
          const args = { action: "set", speaker_id: speakerId };
          if (provider) args.provider = provider;
          if (account) args.account = account;
          await invokeTool("music.speaker_pref", args);
          $("speaker-pref-id").value = "";
          $("speaker-pref-provider").value = "";
          $("speaker-pref-account").value = "";
          await loadAppState();
          showToast("Saved speaker routing", "ok");
        }, { errorPrefix: "Save speaker binding failed" });
      });
    }
    const cwAdd = $("btn-custom-wake-add");
    const cwInput = $("custom-wake-input");
    const cwReset = $("btn-custom-wake-reset");
    const submitCustomWake = () => {
      if (!cwInput || !cwAdd || customWakeBusy) return;
      const phrase = cwInput.value.trim();
      if (!phrase) {
        showToast("Type a wake phrase first", "error");
        return;
      }
      if (currentCustomWakePhrases.length >= 4) {
        showToast("Up to 4 custom wake phrases can be active at once", "error");
        return;
      }
      const next = currentCustomWakePhrases.concat([phrase]);
      saveCustomWakePhrases(cwAdd, next, "Wake phrase active: " + phrase, "Add wake phrase failed")
        .then(() => {
          if (currentCustomWakePhrases.some((p) => p.toLowerCase() === phrase.toLowerCase())) {
            cwInput.value = "";
          }
        });
    };
    if (cwAdd) cwAdd.addEventListener("click", submitCustomWake);
    if (cwInput) {
      cwInput.addEventListener("keydown", (e) => {
        if (e.key === "Enter") {
          e.preventDefault();
          submitCustomWake();
        }
      });
    }
    if (cwReset) {
      cwReset.addEventListener("click", () => {
        saveCustomWakePhrases(cwReset, [], "Restored default wake words", "Reset wake phrases failed");
      });
    }

    // Owner Logs & Traces viewer in Settings
    let logsSearchTimer = null;
    let logsExpandedId = null;

    function formatLogTime(iso) {
      if (!iso) return "";
      const d = new Date(iso);
      if (Number.isNaN(d.getTime())) return iso;
      const now = new Date();
      const sameDay = d.getFullYear() === now.getFullYear() && d.getMonth() === now.getMonth() && d.getDate() === now.getDate();
      return sameDay
        ? d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false })
        : d.toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });
    }

    function renderDeviceLogs(data) {
      const listEl = $("logs-list");
      const badgeEl = $("logs-summary-badge");
      if (!listEl) return;
      const items = (data && Array.isArray(data.items)) ? data.items : [];
      const errs = (data && data.counts && data.counts.by_severity && data.counts.by_severity.error) || 0;
      const warns = (data && data.counts && data.counts.by_severity && data.counts.by_severity.warn) || 0;
      if (badgeEl) {
        const total = (data && data.total_matched != null) ? data.total_matched : items.length;
        const countLabel = (data && data.truncated) || total > items.length
          ? (items.length + " of " + total + " shown")
          : (total + " shown");
        const parts = [countLabel];
        if (errs > 0) parts.push(errs + " err");
        if (warns > 0) parts.push(warns + " warn");
        badgeEl.textContent = parts.join(" · ");
      }
      listEl.textContent = "";
      if (items.length === 0) {
        const empty = document.createElement("p");
        empty.className = "muted small m-0";
        empty.style.padding = "12px";
        empty.textContent = "No matching logs, traces, or wake events in this timeframe.";
        listEl.appendChild(empty);
        return;
      }

      for (const item of items) {
        const row = document.createElement("div");
        row.className = "log-row";

        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "log-row-btn";

        const dot = document.createElement("span");
        dot.className = "log-sev-dot sev-" + (item.severity || "info");
        btn.appendChild(dot);

        const main = document.createElement("div");
        main.className = "log-row-main";

        const top = document.createElement("div");
        top.className = "log-row-top";
        const titleEl = document.createElement("span");
        titleEl.className = "log-row-title";
        titleEl.textContent = item.title || "Event";
        const timeEl = document.createElement("span");
        timeEl.className = "log-row-time";
        timeEl.textContent = formatLogTime(item.timestamp);
        top.appendChild(titleEl);
        top.appendChild(timeEl);
        main.appendChild(top);

        if (item.summary) {
          const sum = document.createElement("div");
          sum.className = "log-row-summary";
          sum.textContent = item.summary;
          main.appendChild(sum);
        }

        const tags = document.createElement("div");
        tags.className = "log-row-tags";
        const typeTag = document.createElement("span");
        typeTag.className = "log-tag";
        typeTag.textContent = item.type || "log";
        tags.appendChild(typeTag);
        if (item.category && item.category !== item.type) {
          const catTag = document.createElement("span");
          catTag.className = "log-tag";
          catTag.textContent = item.category;
          tags.appendChild(catTag);
        }
        if (item.severity === "error" || item.severity === "warn") {
          const sevTag = document.createElement("span");
          sevTag.className = "log-tag sev-" + item.severity;
          sevTag.textContent = item.severity;
          tags.appendChild(sevTag);
        }
        main.appendChild(tags);
        btn.appendChild(main);
        row.appendChild(btn);

        const detail = document.createElement("div");
        detail.className = "log-detail-panel" + (logsExpandedId === item.id ? "" : " hidden");
        const meta = document.createElement("div");
        meta.className = "log-detail-meta";
        const addMeta = (k, v) => {
          if (v === undefined || v === null || v === "") return;
          const ke = document.createElement("div");
          ke.className = "log-detail-key";
          ke.textContent = k;
          const ve = document.createElement("div");
          ve.className = "log-detail-val";
          ve.textContent = typeof v === "object" ? JSON.stringify(v) : String(v);
          meta.appendChild(ke);
          meta.appendChild(ve);
        };
        addMeta("timestamp", item.timestamp);
        addMeta("severity", item.severity);
        addMeta("type", item.type);
        addMeta("event", item.event);
        addMeta("target", item.target);
        addMeta("message", item.message);
        if (item.details && typeof item.details === "object") {
          for (const k of Object.keys(item.details).sort()) {
            addMeta(k, item.details[k]);
          }
        }
        detail.appendChild(meta);

        const copyBtn = document.createElement("button");
        copyBtn.type = "button";
        copyBtn.className = "btn btn-secondary btn-sm";
        copyBtn.textContent = "Copy JSON";
        copyBtn.addEventListener("click", (ev) => {
          ev.stopPropagation();
          const text = JSON.stringify(item, null, 2);
          if (navigator.clipboard && navigator.clipboard.writeText) {
            navigator.clipboard.writeText(text).then(() => showToast("Copied entry JSON", "ok")).catch(() => {});
          }
        });
        detail.appendChild(copyBtn);
        row.appendChild(detail);

        btn.addEventListener("click", () => {
          const willOpen = detail.classList.contains("hidden");
          listEl.querySelectorAll(".log-detail-panel").forEach((el) => el.classList.add("hidden"));
          if (willOpen) {
            detail.classList.remove("hidden");
            logsExpandedId = item.id;
          } else {
            logsExpandedId = null;
          }
        });

        listEl.appendChild(row);
      }
    }

    async function loadDeviceLogs() {
      if (!state.paired || !isOwnerDevice()) return;
      const sev = ($("logs-filter-severity") && $("logs-filter-severity").value) || "all";
      const kind = ($("logs-filter-type") && $("logs-filter-type").value) || "all";
      const tf = ($("logs-filter-timeframe") && $("logs-filter-timeframe").value) || "24h";
      const q = ($("logs-filter-search") && $("logs-filter-search").value.trim()) || "";
      const params = new URLSearchParams({ severity: sev, type: kind, timeframe: tf, limit: "200" });
      if (q) params.set("q", q);
      try {
        const data = await apiFetch("/api/logs?" + params.toString());
        renderDeviceLogs(data);
      } catch (err) {
        const listEl = $("logs-list");
        if (listEl) {
          listEl.textContent = "";
          const p = document.createElement("p");
          p.className = "muted small m-0";
          p.style.padding = "12px";
          p.textContent = "Could not load logs: " + err.message;
          listEl.appendChild(p);
        }
      }
    }

    for (const id of ["logs-filter-severity", "logs-filter-type", "logs-filter-timeframe"]) {
      const el = $(id);
      if (el) el.addEventListener("change", loadDeviceLogs);
    }
    const logsSearchEl = $("logs-filter-search");
    if (logsSearchEl) {
      logsSearchEl.addEventListener("input", () => {
        if (logsSearchTimer) clearTimeout(logsSearchTimer);
        logsSearchTimer = setTimeout(loadDeviceLogs, 220);
      });
    }
    const logsRefreshBtn = $("btn-logs-refresh");
    if (logsRefreshBtn) logsRefreshBtn.addEventListener("click", loadDeviceLogs);
    document.querySelectorAll('.tab-btn[data-tab="settings"]').forEach((b) => {
      b.addEventListener("click", () => {
        if (state.paired && isOwnerDevice()) loadDeviceLogs();
      });
    });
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
        showToast(oauthProvider + " connected", "ok");
      } catch (err) {
        if (err.status !== 401) {
          showToast("OAuth failed: " + err.message, "error");
        }
      }
    }

    await loadAppState();
    if (state.paired && state.pendingLinkCode) {
      $("join-invite-code").value = state.pendingLinkCode;
      state.pendingLinkCode = null;
      switchTab("family");
    }

    // Quietly refresh /api/state every 10s (and on tab focus) so MCP or iOS Companion changes
    // appear automatically without clobbering active text inputs or showing noisy error toasts.
    let quietRefreshInFlight = false;
    async function refreshStateQuietly() {
      if (!state.paired || document.hidden || quietRefreshInFlight) return;
      const active = document.activeElement;
      if (active && /^(INPUT|TEXTAREA|SELECT)$/i.test(active.tagName)) return;
      quietRefreshInFlight = true;
      try {
        const data = await apiFetch("/api/state", { _skipAuthReset: true });
        renderState(data);
      } catch (_err) {
        // Silent background poll: keep current view until explicit user action or next tick.
      } finally {
        quietRefreshInFlight = false;
      }
    }
    setInterval(refreshStateQuietly, 10000);
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) refreshStateQuietly();
    });
  }

  document.addEventListener("DOMContentLoaded", init);
})();
