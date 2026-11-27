// Browser test of the Cygnus Cockpit page on the booted router container.
// Run from the LAN side (the page is only reachable from the LAN):
//   ip netns exec cy-lan node lab/ui_test.js [outdir]
// Logs in as the admin user, turns on administrative access, visits every
// tab (screenshots), edits a setting through the form, applies it, confirms
// it in the banner and checks the router reported the change.
const { chromium } = require("playwright");
const fs = require("fs");

const URL = process.env.CYGNUS_URL || "https://192.168.1.1:9090";
const USER = process.env.CYGNUS_USER || "admin";
const PASS = process.env.CYGNUS_PASS || "cygnus-lab";
const OUT = process.argv[2] || "/tmp/cygnus-lab/ui";
const results = [];
function check(name, ok, detail) {
  results.push({ check: name, ok: !!ok, detail: detail || "" });
  console.log(`${ok ? "PASS" : "FAIL"}: ${name}${detail ? " — " + detail : ""}`);
}

(async () => {
  fs.mkdirSync(OUT, { recursive: true });
  const browser = await chromium.launch();
  const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1360, height: 900 }, deviceScaleFactor: 2 });
  const page = await ctx.newPage();
  const consoleLog = [];
  ctx.on("console", m => { if (!/unload is not allowed|crypto policy/.test(m.text())) consoleLog.push(`${m.type()}: ${m.text().slice(0, 200)}`); });
  ctx.on("weberror", e => consoleLog.push("PAGEERROR " + String(e.error()).slice(0, 200)));
  try {
    await page.goto(URL + "/cygnus", { waitUntil: "domcontentloaded" });
    await page.fill("#login-user-input", USER);
    await page.fill("#login-password-input", PASS);
    await page.click("#login-button");
    await page.waitForSelector("#main", { timeout: 30000 }).catch(() => {});
    // administrative access (the page runs `cygnusd router` as superuser)
    const frame = page.frameLocator("iframe[name*='cygnus']");
    // without admin access the page must explain what to do, not break
    await page.waitForTimeout(3000);
    const before = await frame.locator("#banner").innerText().catch(() => "");
    check("limited session: page explains that administrative access is needed", /Administrative access is needed/.test(before), before.slice(0, 80));
    await page.screenshot({ path: `${OUT}/0-limited-access.png` });
    const limited = page.getByRole("button", { name: /limited access/i });
    if (await limited.count()) {
      await limited.first().click();
      const pw = page.locator("input[type=password]");
      await pw.first().waitFor({ timeout: 5000 }).catch(() => {});
      if (await pw.count()) {
        await page.waitForTimeout(500);
        await pw.last().fill(PASS);
        await page.getByRole("button", { name: /authenticate/i }).click();
      }
      const warn = await page.locator(".pf-v5-c-modal-box, [role=dialog]").innerText().catch(() => "");
      check("admin-access dialog shows no sudo warnings", !/unable to resolve/i.test(warn), warn.slice(0, 100));
    }
    await frame.locator("#tab-overview .card").first().waitFor({ timeout: 45000 });
    check("after turning on administrative access the page loads by itself", true);
    await page.waitForTimeout(4500); // two status polls -> live rates
    const ov = await frame.locator("#tab-overview").innerText();
    check("overview shows the tunnel and its links", /Tunnel work/.test(ov) && /fiber/.test(ov) && /starlink/.test(ov) && /cellular/.test(ov));
    check("overview shows the tunnel up and live per-link state", /tunnel up/i.test(ov) && (ov.match(/\bup\b/g) || []).length >= 3, ov.split("\n").slice(0, 3).join(" | "));
    check("overview shows WAN health from netd", /WAN links/.test(ov) && /healthy/.test(ov));
    await page.screenshot({ path: `${OUT}/1-overview.png`, fullPage: true });
    for (const [tab, file, expect] of [["Tunnels", "2-tunnels.png", /Aggregator \(host:port\)/],
                                       ["WAN & LAN", "3-wan-lan.png", /WAN links/],
                                       ["Alerts, updates & backup", "4-settings.png", /Email alerts/]]) {
      await frame.getByRole("button", { name: tab, exact: true }).click();
      await page.waitForTimeout(800);
      const t = await frame.locator("section.tab.active").innerText();
      check(`tab "${tab}" renders`, expect.test(t));
      await page.screenshot({ path: `${OUT}/${file}`, fullPage: true });
    }
    // edit through the form: reboot time 04:30 -> 04:45, apply, confirm
    const rt = frame.locator("input[data-bind='updates.reboot_time']");
    // pick a value different from the current one so there's a real change
    const newTime = (await rt.inputValue()) === "04:45" ? "04:50" : "04:45";
    await rt.fill(newTime);
    check("unsaved-changes bar appears", await frame.locator("#applybar").isVisible());
    // invalid value is rejected by the backend validator, nothing applied
    await rt.fill("25:99");
    await frame.locator("#btn-apply").click();
    await page.waitForTimeout(3000);
    const t1 = await frame.locator("#toast").innerText().catch(() => "");
    check("invalid input is rejected with the validator's message", /reboot time/i.test(t1), t1.replace(/\n/g, " ").slice(0, 120));
    await rt.fill(newTime);
    await frame.locator("#btn-apply").click();
    await frame.locator("#btn-confirm").waitFor({ timeout: 30000 });
    await page.screenshot({ path: `${OUT}/5-confirm-banner.png` });
    await frame.locator("#btn-confirm").click();
    await page.waitForTimeout(3000);
    const banner = await frame.locator("#banner").innerText();
    check("change applied and confirmed from the UI (banner cleared)", !/Confirm the new configuration/.test(banner));
    // the router really has it (read back through the container)
    const shown = require("child_process").execSync(
      `${__dirname}/nspawn.sh exec cygrouter cygnusd router show`).toString();
    const apt = require("child_process").execSync(
      `${__dirname}/nspawn.sh exec cygrouter cat /etc/apt/apt.conf.d/53cygnus-reboot`).toString();
    check(`router config and apt reboot window now ${newTime}`,
      JSON.parse(shown).updates.reboot_time === newTime && apt.includes(`"${newTime}"`));
    fs.writeFileSync(`${OUT}/results.json`, JSON.stringify(results, null, 1));
  } catch (e) {
    check("UI test ran to completion", false, String(e).slice(0, 300));
    await page.screenshot({ path: `${OUT}/error.png`, fullPage: true }).catch(() => {});
    // diagnostics: page-internal state of every cygnus frame + console log
    for (const f of page.frames().filter(x => x.url().includes("/cygnus/"))) {
      const st = await f.evaluate(() => ({
        ready: document.readyState, started: typeof started !== "undefined" ? started : "n/a",
        probe: typeof probeTimer !== "undefined" ? String(probeTimer) : "n/a",
        banner: (document.querySelector("#banner") || {}).innerText,
        html: document.body ? document.body.innerHTML.length : -1,
      })).catch(err => ({ error: String(err).slice(0, 120) }));
      console.log("DIAG frame", f.name(), f.url(), JSON.stringify(st));
    }
    console.log("DIAG console:\n" + consoleLog.slice(-25).join("\n"));
  }
  await browser.close();
  const n = results.filter(r => r.ok).length;
  console.log(`== ${n}/${results.length} UI checks passed`);
  fs.writeFileSync(`${OUT}/results.json`, JSON.stringify(results, null, 1));
  process.exit(n === results.length ? 0 : 1);
})();
