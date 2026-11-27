(function () {
  "use strict";

  const state = {
    info: null,
    paired: false,
    snapshot: null,
    pollTimer: null,
    activeTab: "home",
  };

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
    const clockFace = settings.clock_face || "flip";
    document.querySelectorAll("[data-clock]").forEach((b) => {
      b.classList.toggle("active", b.dataset.clock === clockFace);
    });

    renderTimers((data.timers && data.timers.timers) || []);
    renderAlbums((data.screensaver && data.screensaver.albums) || []);
    renderCharacters(data.characters || {});
    renderAuthProviders((data.auth && data.auth.providers) || []);
    renderMusicWake(data.music || {}, data.wake || {});
    renderPairedDevices(data.paired_devices || []);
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
        p.textContent = "No synced photos in companion_" + slug + ".";
        root.appendChild(p);
        return;
      }
      assets.forEach((item) => {
        const row = document.createElement("div");
        row.className = "list-item";
        const left = document.createElement("div");
        const title = document.createElement("div");
        title.textContent = item.asset_id;
        const sub = document.createElement("div");
        sub.className = "muted small";
        sub.textContent = (item.sha256 || "").slice(0, 12);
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
      card.className = "char-card" + (c.active ? " active" : "");
      const title = document.createElement("div");
      title.textContent = c.name || c.id;
      const meta = document.createElement("div");
      meta.className = "muted small";
      meta.textContent = (c.poses_count ?? 0) + " poses";
      const actions = document.createElement("div");
      actions.className = "row gap-xs wrap";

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

      actions.append(useBtn, enBtn);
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
    document.querySelectorAll(".tab-panel").forEach((p) => {
      p.classList.toggle("hidden", p.id !== "tab-" + name);
    });
    document.querySelectorAll(".tab-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.tab === name);
    });
    if (name === "photos") {
      loadSyncedPhotos();
    } else if (name === "stage") {
      searchSounds();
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
    $("btn-sounds-search").addEventListener("click", searchSounds);
    $("btn-sounds-close").addEventListener("click", async () => {
      await invokeTool("sounds.close", {});
    });
  }

  async function init() {
    bindEvents();
    const url = new URL(window.location.href);
    const pairCode = url.searchParams.get("pair");
    if (pairCode) {
      url.searchParams.delete("pair");
      history.replaceState(null, "", url.pathname + (url.search ? url.search : "") + url.hash);
      await loadAppState();
      await claimQrCode(pairCode);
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
  }

  document.addEventListener("DOMContentLoaded", init);
})();
