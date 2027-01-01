// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2027 Guy Dahan
//
// Offline companion smoke test. Run with a local playwright-core installation.
// CHROMIUM_BIN=/path/to/chrome node tools/test-companion-web.mjs [width] [capture-dir]
// PLAYWRIGHT_CORE_PATH may point to the package's index.mjs outside the repository.

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const { chromium } = await import(process.env.PLAYWRIGHT_CORE_PATH || "playwright-core");
const root = fileURLToPath(new URL("../", import.meta.url));
const assets = path.join(root, "crates/quack-agent/src/companion_web");
const thumbnail = name => path.join(root, "crates/spike-ui/fixtures/sounds/thumbs", name + ".png");
const width = Number(process.argv[2] || 390);
const height = ({ 320: 658, 800: 1180, 1280: 800 })[width] || 844;
const out = process.argv[3];
if (out) fs.mkdirSync(out, { recursive: true });

const owner = { id: "a", role: "owner", device_name: "My phone", client_kind: "web" };
const member = { id: "b", role: "member", device_name: "Tablet", client_kind: "ios" };
const snapshot = {
  settings: { settings: {
    clock_face: "flip", accent: "citrus", brightness: 75, volume: 35, weather_location_name: "London",
    image_provider: "auto", voice_provider: "local_realtime", home_overrides: [],
  } },
  focus: { mode: "off" },
  timers: { timers: [
    { id: "cookies", label: "Cookies", paused_remaining_secs: 150, duration_secs: 720 },
    { id: "pasta", label: "Pasta", fires_at: new Date(Date.now() + 252000).toISOString(), duration_secs: 520 },
  ] },
  screensaver: {
    albums: [
      { id: "companion_pond", label: "Pond", photo_count: 12 },
      { id: "companion_summer", label: "Summer", photo_count: 8 },
    ],
    selected_albums: ["companion_pond"], photo_count: 20,
  },
  current_device: owner, paired_devices: [owner, member],
  music: { default_provider: "apple", providers: [] },
  family: {
    upcoming: [], notes: [],
    peers: [{
      id: "peer", name: "Office", scope: "same_home",
      capabilities: { share_notes: true, share_events: true, share_photos: true },
    }],
  },
  home_assistant: { flock_peers: [{ name: "Office", secure: true }, { name: "Studio", secure: false }] },
  auth: { providers: [
    { id: "openai_codex", label: "ChatGPT" }, { id: "xai_oauth", label: "xAI Grok" },
    { id: "gemini", label: "Gemini" }, { id: "openai", label: "OpenAI" },
  ] },
  ai_config: {
    local_server: { base_url: "https://ai.example", has_api_key: true },
    local_realtime: { enabled: true, base_url: "https://ai.example" },
    voice_runtime: { voice_ready: true, active_provider: "local_realtime" }, system2: { preset: "auto" },
  },
  wake: { active: ["hey_quack"], models: [{ id: "hey_quack", label: "Hey Quack" }], max_active: 4 },
  voice_memory: { enabled: false, room_listening: true, available: true, consent: "idle" },
};
const sounds = ["mallard-duck", "dump-truck", "alien-underwater", "jet"];
let verificationCode = "482 917";
const matches = sounds.map((subject, i) => ({
  canonical_id: subject, subject, title: ["Mallard Duck", "Dump Truck", "Tiny Alien", "Jet"][i],
  duration_ms: 11500, thumb_path: "/local/" + subject + ".png", local_cached: true,
}));
const writes = [];
const uploads = [];
const errors = [];
let paired = false;
let approval = "pending";
let finishUpload;
const uploadHold = new Promise(resolve => { finishUpload = resolve; });

async function handleRequest(route) {
  const request = route.request();
  const { origin, pathname, searchParams } = new URL(request.url());
  const send = (json, status = 200) => route.fulfill({ json, status });
  const sample = name => route.fulfill({ path: thumbnail(name), contentType: "image/png" });
  if (origin !== "https://quack.example") {
    errors.push("Unexpected external request to " + origin);
    return route.abort();
  }
  if (["/", "/app.js", "/app.css", "/icon.svg", "/manifest.json"].includes(pathname)) {
    return route.fulfill({ path: path.join(assets, pathname === "/" ? "index.html" : pathname) });
  }
  const json = request.headers()["content-type"]?.includes("application/json") ? request.postDataJSON() : {};
  if (request.method() !== "GET") writes.push({ pathname, ...json });
  switch (pathname) {
    case "/api/info":
      return send({ name: "Kitchen", friendly_url: origin, paired, role: snapshot.current_device.role });
    case "/api/state":
      return paired ? send(snapshot) : send({ error: "Pairing expired" }, 401);
    case "/api/pair/request":
      return send({ verification_code: verificationCode, expires_at: Math.floor(Date.now() / 1000) + 60,
        request_id: "request", poll_token: "poll" });
    case "/api/pair/status":
      if (approval === "expired") return send({ status: approval }, 410);
      paired = approval === "approved";
      return send({ status: approval });
    case "/api/pair/claim":
      paired = true;
      return send({});
    case "/api/voice-memory":
      return send(snapshot.voice_memory);
    case "/api/backup/status":
      return send({ last_backup_at_unix: Math.floor(Date.now() / 1000) - 600, tracked_files: 18,
        estimated_bytes: 228568, recovery_key_initialized: true });
    case "/api/youtube/policy":
      return send({ room: { kids_mode_enabled: true, calm_browse: true, daily_limit_mins: 30 },
        status: { used_secs_today: 900, remaining_secs_today: 900 }, household_allowlist: [] });
    case "/api/music/pinned":
      return send({ pins: [] });
    case "/api/logs": {
      const items = ["Wake event", "Voice turn", "Sync warning"].map((title, i) => ({
        title, id: String(i), timestamp: new Date(Date.now() - 60000 * (i + 1)).toISOString(),
        severity: i === 2 ? "warn" : "info", type: ["wake", "trace", "log"][i],
      })).reverse();
      const severity = searchParams.get("severity");
      return send({ items: items.filter(item => severity === "all" || severity === item.severity),
        counts: { by_severity: { warn: 1 } } });
    }
    case "/api/photos/upload":
      uploads.push(request.postDataBuffer());
      if (uploads.length === 2) await uploadHold;
      return send({ ok: true });
    case "/api/photos/synced":
      return send({ assets: [{ filename: searchParams.get("album") + ".jpg" }] });
    case "/api/photos/thumb":
      return sample(searchParams.get("album") === "summer" ? "jet" : "mallard-duck");
    case "/api/sounds/thumb":
      return sample(searchParams.get("id"));
    case "/api/tool": {
      const { tool, args } = json;
      if (tool === "sounds.search") return send({ ok: true, result: { matches } });
      if (tool === "sounds.play") {
        const { title } = matches.find(hit => hit.subject === args.subject);
        snapshot.active_sound = { pack_id: args.subject, title };
        return send({ ok: true, result: { status: "playing", presentation: snapshot.active_sound } });
      }
      if (tool === "sounds.close") snapshot.active_sound = null;
      else if (tool === "settings.patch") Object.assign(snapshot.settings.settings, args);
      else break;
      return send({ ok: true, result: {} });
    }
  }
  errors.push("Unexpected request to " + pathname);
  return send({ error: "No fixture" }, 404);
}

const browser = await chromium.launch({
  executablePath: process.env.CHROMIUM_BIN || undefined,
  headless: true,
  args: ["--disable-gpu", "--mute-audio", "--disable-background-networking"],
});
const page = await browser.newPage({
  viewport: { width, height }, offline: true, serviceWorkers: "block", reducedMotion: "reduce",
});
page.setDefaultTimeout(5000);
page.on("pageerror", error => errors.push(error.message));
await page.route("**/*", handleRequest);
const click = selector => page.locator(selector).first().click();
const tab = name => click('[data-tab="' + name + '"]');
const go = name => click('[data-page="' + name + '"]:visible');
const visible = selector => page.locator(selector).first().waitFor();
let screens = 0;

async function capture(name) {
  const overflow = await page.evaluate(async () => {
    await document.fonts.ready;
    const issues = [];
    if (document.documentElement.scrollWidth > innerWidth + 1) issues.push("document");
    const ids = Array.from(document.querySelectorAll("[id]"), node => node.id);
    if (new Set(ids).size !== ids.length) issues.push("duplicate ID");
    for (const node of document.querySelectorAll("input, button, select, textarea, label, summary, h2, p, .pill, .timer-number")) {
      const rect = node.getBoundingClientRect();
      if (!rect.width || !rect.height || node.closest(".sr-only")) continue;
      if (node.matches("input, button, select, textarea, summary")) {
        // A switch's entire label is tappable. Its drawn track can be smaller.
        const hit = node.type === "checkbox" ? node.closest("label")?.getBoundingClientRect() : rect;
        if (!hit || hit.height < 44 || hit.width < 44) {
          issues.push("small target " + (node.id || node.className || node.tagName));
        }
        if (node.matches("select,textarea,input:not([type=checkbox]):not([type=range])")
            && parseFloat(getComputedStyle(node).fontSize) < 16) issues.push("small field " + node.id);
      }
      if (rect.left < -1 || rect.right > innerWidth + 1 ||
          (node.tagName === "BUTTON" && node.scrollWidth > rect.width + 3)) {
        issues.push(node.id || node.className || node.tagName);
      }
    }
    return issues;
  });
  assert.deepEqual([...errors, ...overflow], [], name + " at " + width + "px");
  const unnamed = ["button", "textbox", "slider", "switch", "combobox", "searchbox", "spinbutton"]
    .map(role => page.getByRole(role, { name: /^$/ }))
    .reduce((a, b) => a.or(b));
  assert.equal(await unnamed.count(), 0, "Unnamed control on " + name);
  if (out) await page.screenshot({ path: path.join(out, "web-" + name + ".png"), animations: "disabled" });
  screens++;
}

async function settings(...pages) {
  await tab("settings");
  for (const name of pages) await go(name);
  const destination = pages.at(-1);
  if (destination === "logs") await visible(".log-row-title");
  if (destination === "backup") {
    await page.locator("#backup-status-summary").filter({ hasText: "18 files" }).waitFor();
  }
  await capture(destination);
}

async function cancelReview(trigger, screen) {
  const before = writes.length;
  await click(trigger);
  await visible("#review[open]");
  assert(await page.locator("#review button[value=cancel]:focus").count(), "Review defaults to Cancel");
  if (screen) await capture(screen);
  await click("#review button[value=cancel]");
  await page.locator("#review").waitFor({ state: "hidden" });
  assert.equal(writes.length, before, trigger);
}

async function pairingAndControls() {
  await page.goto("https://quack.example/");
  await page.locator("#pair-unit-name").filter({ hasText: "Kitchen" }).waitFor();
  await page.fill("#pair-device-name", "My phone");
  await capture("pair");
  await click("#btn-pair-request");
  await visible("#pair-pending");
  const plates = page.locator("#pair-code-display span");
  const description = page.locator("#pair-code-description");
  assert.equal(await page.textContent("#pair-pending h2"), "Pair Kitchen");
  assert.deepEqual(await plates.allTextContents(), ["482", "917"]);
  const pendingTree = await page.locator("#pair-pending").ariaSnapshot();
  assert.match(pendingTree, /Verification code 4 8 2, 9 1 7/);
  assert.doesNotMatch(pendingTree, /482|917/);
  await capture("match");
  await click("#btn-pair-cancel");
  assert.equal(await description.textContent(), "");
  assert.deepEqual(await plates.allTextContents(), ["", ""]);
  verificationCode = "007018";
  await click("#btn-pair-request");
  await visible("#pair-pending");
  assert.deepEqual(await plates.allTextContents(), ["007", "018"]);
  assert.match(await description.ariaSnapshot(), /Verification code 0 0 7, 0 1 8/);
  await click("#btn-pair-cancel");
  verificationCode = "";
  await click("#btn-pair-request");
  await visible("#pair-error");
  assert.match(await page.textContent("#pair-error"), /Request a new code for Kitchen/);
  assert.equal(await page.locator("#pair-pending").isVisible(), false);
  verificationCode = "482 917";
  approval = "expired";
  await click("#btn-pair-request");
  await visible("#pair-error");
  assert.match(await page.textContent("#pair-error"), /expired.*Kitchen/);
  approval = "approved";
  await click("#btn-pair-request");
  await visible("#tab-bar");
  await capture("home");
  assert.equal(await page.locator("#tab-home .page-title:focus").count(), 1);
  assert.equal(await page.textContent("#timer-label"), "Pasta");
  await go("timers");
  await capture("timers");
  await click("#timers-list button.link-row");
  assert.equal(await page.textContent("#detail-time"), "02:30");
  await click("#btn-back");
  await go("appearance");
  await capture("appearance");
  const faceKeysY = async () => (await page.locator("#clock-controls").boundingBox()).y;
  const originalY = await faceKeysY();
  const before = writes.length;
  await click("[data-accent=alabaster]");
  for (const [face, captureName] of [
    ["mint_light", "alabaster"], ["analog", "dial"], ["night", "night"],
  ]) {
    await click("[data-clock=" + face + "]");
    await capture(captureName);
    assert.equal(await faceKeysY(), originalY, "Keep the clock keys still while previewing " + face);
    if (face === "mint_light") {
      assert.equal(await page.locator(".digital-clock").evaluate(el => getComputedStyle(el).backgroundColor),
        "rgb(29, 27, 24)", "Alabaster uses a dark clock plate under light numerals");
    }
  }
  await click("[data-clock=analog]");
  await click("[data-accent=glacier]");
  await capture("preview");
  await click("#btn-back");
  await go("appearance");
  assert.equal(await page.getAttribute("#clock-preview", "data-face"), "flip");
  assert.equal(writes.length, before);
  await click("[data-clock=mint_light]");
  await click("[data-accent=lagoon]");
  await capture("look");
  await click("#btn-apply-look");
  await visible("#tab-home");
  assert.equal(writes.length, before + 1);
  assert.deepEqual(writes.at(-1), { pathname: "/api/tool", tool: "settings.patch",
    args: { clock_face: "mint_light", accent: "lagoon" } });
  await go("weather");
  await capture("weather");
}

async function albumsAndSounds() {
  await tab("photos");
  await visible("#frame-cover img.ready");
  await page.waitForFunction(() => document.querySelectorAll("#albums-list img.ready").length === 2);
  assert.match(await page.getAttribute("#frame-cover img", "src"), /album=pond/);
  await capture("photos");
  await click("#albums-list button");
  await capture("album");
  await click("#btn-back");
  await click("#btn-toggle-add-album");
  await capture("shared");
  await page.fill("#shared-album-url", "https://photos.app.goo.gl/abc");
  await cancelReview("#btn-add-shared-submit", "review");
  await click("[data-album-mode=phone]");
  await page.fill("#phone-album-label", "Pond");
  // A tiny JPEG must also be re-encoded before sharing. No user photos are read.
  const data = await page.evaluate(() => document.createElement("canvas").toDataURL("image/jpeg"));
  const raw = Buffer.from(data.split(",")[1], "base64");
  const metadata = Buffer.from("Exif\0\0SYNTHETIC_LOCATION");
  const jpeg = Buffer.concat([raw.subarray(0, 2), Buffer.from([255, 225, 0, metadata.length + 2]),
    metadata, raw.subarray(2)]);
  const files = ["mallard-duck", "jet"].map(name => ({
    name: name + ".png", mimeType: "image/png", buffer: fs.readFileSync(thumbnail(name)),
  }));
  files.push({ name: "sample.jpg", mimeType: "image/jpeg", buffer: jpeg });
  await page.setInputFiles("#photo-file-input", files);
  await visible("#review[open]");
  assert.equal(uploads.length, 0);
  await click("#review-confirm");
  await page.getByText("Uploading 2 of 3 photos").waitFor();
  await capture("upload");
  finishUpload();
  await visible("#upload-progress.success-text");
  assert.equal(uploads.length, 3);
  assert(uploads[2].length > 100 && !uploads[2].includes(metadata));
  await click("#btn-return-albums");
  await tab("sounds");
  await click("[data-sound=mallard-duck]");
  await visible("#sound-playing");
  await page.waitForFunction(() => document.querySelectorAll("[data-sound] img.ready").length === 4);
  await capture("sounds");
  await click("#btn-sounds-close");
  await page.locator("#sound-playing").waitFor({ state: "hidden" });
}


async function settingsAndAccess() {
  await tab("settings");
  await capture("settings");
  const before = writes.length;
  await settings("voice");
  await click("#voice-provider-controls summary");
  await capture("voice-service");
  await go("server");
  await capture("server");
  await click("#server-choices summary");
  await cancelReview("#btn-ai-local-use-all");
  await settings("voice", "creative");
  await click("[data-task=boards] summary");
  await capture("boards");
  await settings("voice", "accounts");
  assert.equal(await page.textContent("#key-destinations"), "Keys on Kitchen, Office");
  await click("[data-provider-id=gemini] summary");
  await capture("keys");
  await settings("music");
  await go("services");
  await capture("services");
  await settings("music", "speakers");
  await settings("music", "kids");
  await click("#tab-kids > div > details summary");
  await cancelReview("#btn-yt-unlock-today", "kids-review");
  await cancelReview("#btn-yt-reset-today");
  await settings("wake");
  await settings("memory");
  await cancelReview("#btn-voice-memory-personal");
  await click("#voice-memory-actions summary");
  await click("#btn-voice-memory-erase");
  await capture("erase");
  await click("#btn-voice-memory-cancel");
  Object.assign(snapshot.voice_memory, { enabled: true, private_request: "fixture" });
  await click("#btn-refresh");
  await visible("#voice-private-panel");
  await capture("consent");
  snapshot.voice_memory.private_request = null;
  await settings("events");
  await page.selectOption("#family-event-kind", "event");
  await page.fill("#family-event-title", "Family picnic");
  await page.fill("#family-event-date", "2027-05-02");
  await capture("events");
  await settings("notes");
  await page.fill("#family-note-text", "Lunch is ready");
  await capture("notes");
  await go("linked");
  await capture("linked");
  await go("invite");
  await capture("invite");
  await click("[data-invite=join]");
  await capture("join");
  await settings("notes", "shared-albums");
  await settings("devices");
  const device = "#paired-devices-list details:nth-child(2) ";
  await click(device + "summary");
  await cancelReview(device + ".btn-danger", "revoke");
  await cancelReview(device + ".btn-secondary");
  await settings("support", "logs");
  assert.equal(await page.locator(".log-row-title").first().textContent(), "Wake event");
  await click("[data-severity=warn]");
  await page.waitForFunction(() => document.querySelectorAll(".log-row-title").length === 1);
  assert.equal(await page.textContent(".log-row-title"), "Sync warning");
  await click(".log-row-btn");
  await capture("log-detail");
  await cancelReview(".log-detail-panel .btn");
  await settings("support", "backup");
  await go("nightly");
  await capture("nightly");
  await cancelReview("#btn-backup-pull-token", "nightly-review");
  await settings("support", "backup", "recovery");
  await cancelReview("#btn-backup-recovery-key");
  await settings("support", "backup", "restore");
  await page.setInputFiles("#backup-restore-file", {
    name: "example.quack-backup", mimeType: "application/octet-stream", buffer: Buffer.from([42]),
  });
  await page.fill("#backup-restore-key", "test");
  await cancelReview("#btn-backup-restore", "restore-review");
  assert.equal(writes.length, before, "Canceling a review must never write to the device");

  // Background refresh must honor removal of owner access even with a dialog open.
  await click("#btn-backup-restore");
  await visible("#review[open]");
  snapshot.current_device = member;
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await visible("#tab-settings");
  await capture("member");
  assert.equal(await page.isVisible("#review"), false);
  assert.equal(await page.isVisible("[data-page=voice]"), false);
  assert.equal(await page.inputValue("#backup-restore-key"), "");
  assert.equal(writes.length, before);
  await go("devices");
  await capture("member-devices");
  assert.equal(await page.locator("#paired-devices-list button").count(), 1);
  paired = false;
  await click("#btn-refresh");
  await visible("#session-expired-banner");
  await capture("expired");
  assert.equal(await page.locator("#btn-pair-request:focus").count(), 1);
}

async function linkAndClaim() {
  snapshot.current_device = owner;
  await page.goto("https://quack.example/?pair=fixture&link=invite");
  await visible("#join-invite-code");
  assert.equal(page.url(), "https://quack.example/");
  assert.equal(await page.inputValue("#join-invite-code"), "invite");
  assert.equal(writes.at(-1).pathname, "/api/pair/claim");
  paired = false;
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await visible("#session-expired-banner");
  assert.equal(await page.inputValue("#join-invite-code"), "");
}

try {
  await pairingAndControls();
  await albumsAndSounds();
  await settingsAndAccess();
  await linkAndClaim();
  assert.deepEqual(errors, []);
  console.log("Passed", screens, "companion states at", width, "px");
} finally {
  finishUpload();
  await browser.close();
}
