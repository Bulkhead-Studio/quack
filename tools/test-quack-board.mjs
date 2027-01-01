// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2027 Guy Dahan
//
// Run board_projects_same_rows_and_steps_on_native_and_web with QUACK_UI_QA_DIR set.
// Then use node tools/test-quack-board.mjs FIXTURE_DIR [capture-dir] with a local playwright-core.

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const { chromium } = await import(process.env.PLAYWRIGHT_CORE_PATH || "playwright-core");
const [fixtures, out] = process.argv.slice(2);
assert(fixtures, "Expected the directory containing native board QA fixtures");
if (out) fs.mkdirSync(out, { recursive: true });
const scenes = [
  "pancakes", "board-scale", "board-running", "board-paused", "board-last",
  "board-reference", "board-list", "compare", "workout", "rtl",
];

const browser = await chromium.launch({
  executablePath: process.env.CHROMIUM_BIN || undefined,
  headless: true,
  args: ["--disable-gpu", "--mute-audio", "--disable-background-networking"],
});
const errors = [];
let actions = 0;

async function checkBoard(page, name, width) {
  const fixture = path.join(fixtures, name);
  const state = JSON.parse(fs.readFileSync(fixture + ".json", "utf8"));
  await page.goto(pathToFileURL(fixture + ".html").href);
  const update = args => page.evaluate(data => {
    window.quack._dispatchCommand({ command: "board_state", args: data });
  }, args);
  await update(state);
  await page.evaluate(() => document.fonts.ready);
  if (out) await page.screenshot({ path: path.join(out, "web-" + name + "-" + width + ".png") });
  assert.equal(await page.locator(".row").count(), state.rows.length);
  assert.equal(await page.textContent("#checklist"), state.checklist || "");
  if (name === "board-reference") assert.equal(await page.locator("#metrics b").count(), 2);
  if (state.timer) assert.equal(await page.textContent("#timer"), state.timer);
  if (state.units) assert.match(await page.textContent("#units"), state.units === "Units" ? /^Change/ : /^Use/);
  const overflow = await page.evaluate(() => {
    const parts = document.querySelectorAll("header,article,section,.step-head,footer,button,#metrics");
    return Array.from(parts).filter(element => element.getClientRects().length &&
      (element.scrollWidth > element.clientWidth + 2 || element.scrollHeight > element.clientHeight + 2))
      .map(element => element.id || element.tagName);
  });
  assert.deepEqual(overflow, [], name + " at " + width + "px");

  async function check(selector, action, value) {
    const button = page.locator(selector).first();
    if (!await button.isVisible()) return;
    const count = await page.evaluate(() => window.quack._log.length);
    await button.click();
    const event = await page.evaluate(index => window.quack._log.slice(index)
      .find(message => message.payload?.board_action)?.payload, count);
    assert.equal(event?.board_action, action, name + " " + selector);
    assert.equal(event.session_id, state.session);
    assert.equal(event.round_id, state.round);
    if (value !== undefined) assert.equal(event.value, value);
    actions++;
  }

  await check("#stay", "stay_on", String(!state.stay));
  await check("#timer", state.timer_command);
  await check("#prev", "prev_step");
  await check("#forward", state.index + 1 === state.total ? "close" : "next_step");
  await check("#scale", "scale");
  await check("#units", "units");
  await check(".check", "check", state.rows.find(row => row.kind === "check")?.id);
  await update({ ...state, round: state.round - 1, title: "stale" });
  assert.equal(await page.textContent("#title"), state.title);
}

try {
  const page = await browser.newPage({ offline: true, serviceWorkers: "block", reducedMotion: "reduce" });
  page.on("pageerror", error => errors.push(error.message));
  for (const [width, height] of [[1280, 800], [800, 1280]]) {
    await page.setViewportSize({ width, height });
    for (const name of scenes) await checkBoard(page, name, width);
  }
  assert.deepEqual(errors, []);
  assert(actions >= 94, "Board controls disappeared");
  console.log("Passed", scenes.length * 2, "board states and", actions, "actions");
} finally {
  await browser.close();
}
