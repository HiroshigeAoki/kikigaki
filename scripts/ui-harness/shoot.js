'use strict';
// Dev-only worst-case harness for the settings window (never bundled: crates/kikigaki/ui is the
// Tauri frontendDist, this directory is not).
//
// Builds out/harness.html from the real crates/kikigaki/ui/settings.html with a mocked Tauri
// bridge (mock.js) injected before the page scripts, then screenshots every fixture at the real
// window size (480x640, not resizable) in light and dark, plus a few interaction states, and
// records measured overflow per shot in out/manifest.json.
//
//   node scripts/ui-harness/shoot.js            # build + screenshot everything
//   node scripts/ui-harness/shoot.js --build    # only build out/harness.html for manual viewing
//
// Requires playwright-core (PLAYWRIGHT_CORE=<path to module> if it is not resolvable) and an
// installed Chromium. Open out/harness.html?data=worst in a browser to flip fixtures by hand.
const assert = require('node:assert/strict');
const path = require('path');
const fs = require('fs');

const HERE = __dirname;
const UI = path.resolve(HERE, '../../crates/kikigaki/ui');
const OUT = path.join(HERE, 'out');

function build() {
  fs.mkdirSync(path.join(OUT, 'shots'), { recursive: true });
  const html = fs.readFileSync(path.join(UI, 'settings.html'), 'utf8');
  const firstScript = html.indexOf('<script');
  if (firstScript < 0) throw new Error('settings.html has no <script> tag to anchor the mock');
  const fileUrl = (p) => `file://${p}`;
  const harness = html
    .replace('<head>', `<head>\n    <base href="${fileUrl(UI)}/">`)
    .replace(/<script/, `<script src="${fileUrl(path.join(HERE, 'mock.js'))}"></script>\n    <script`)
    .replace('</body>', `  <script src="${fileUrl(path.join(HERE, 'toggle.js'))}"></script>\n  </body>`);
  const file = path.join(OUT, 'harness.html');
  fs.writeFileSync(file, harness);
  return file;
}

function fixtureNames() {
  const vm = require('vm');
  const sandbox = { window: {}, location: { search: '' }, URLSearchParams: class { get() { return null; } }, structuredClone: (x) => x, setTimeout };
  vm.runInNewContext(fs.readFileSync(path.join(HERE, 'mock.js'), 'utf8'), sandbox);
  return sandbox.window.__HARNESS__.names;
}

const MEASURE = () => {
  const out = [];
  const docW = document.documentElement.clientWidth;
  for (const el of document.querySelectorAll('body *')) {
    if (el.closest('[hidden]') || !el.getClientRects().length) continue;
    const r = el.getBoundingClientRect();
    const id = el.id ? `#${el.id}` : `${el.tagName.toLowerCase()}.${[...el.classList].join('.')}`;
    if (r.right > docW + 0.5) out.push({ el: id, issue: 'past-window-right', right: Math.round(r.right), docW });
    const card = el.parentElement && el.parentElement.closest('section.group, .status, .step');
    if (card) {
      const s = card.getBoundingClientRect();
      if (r.right > s.right + 0.5) out.push({ el: id, issue: 'past-card-right', by: Math.round(r.right - s.right) });
    }
    if (el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).overflowX !== 'visible') {
      out.push({ el: id, issue: 'clipped-x', scrollWidth: el.scrollWidth, clientWidth: el.clientWidth });
    }
  }
  return {
    docH: document.documentElement.scrollHeight,
    hScroll: document.documentElement.scrollWidth > document.documentElement.clientWidth,
    issues: out.slice(0, 40),
  };
};

async function checkPunctNotice(page, pendingHaas, remote = false) {
  const note = page.locator('#punctNote');
  assert.ok(await note.isVisible());
  const text = await note.innerText();
  assert.match(text, /今は句読点が付きません/);
  if (pendingHaas) {
    assert.match(text, /再起動.*Haas.*句読点が付きます/);
    assert.doesNotMatch(text, /ダウンロード|mojicast/i);
  } else {
    assert.match(text, /再起動.*句読点用のモデル.*ダウンロード/);
    assert.doesNotMatch(text, /Haas/);
  }
  if (remote) {
    assert.match(await page.locator('#asrModelNote').innerText(), /サーバー/);
    assert.doesNotMatch(await page.locator('#asrModelNote').innerText(), /Haas|ダウンロード/);
  }
  assert.equal(await page.locator('#asrModelFooter').textContent(), remote ? '音声認識サーバー' : 'ReazonSpeech ja-en · Silero VAD');
}

async function checkAutostart(page, url) {
  const results = {};
  for (const scenario of ['normal', 'unchanged refocus', 'external change', 'stale reply']) {
    await page.goto(url);
    await page.waitForSelector('#autostartSwitch[aria-checked="true"]');
    await page.evaluate((scenario) => {
      const harness = window.__HARNESS__;
      const latest = harness.fixture;
      const publish = () => harness.emit({ kind: 'snapshot', ...structuredClone(latest) });
      const externalChange = () => {
        latest.autostart.enabled = true;
        latest.revision++;
        latest.settings.transcript_log = true;
        latest.history = [];
        publish();
      };
      harness.invoke = async (cmd, args) => {
        if (cmd === 'set_launch_at_login') {
          // A refocus that still sees "on" supersedes the toggle without an event.
          if (scenario !== 'unchanged refocus') {
            latest.autostart.enabled = args.enabled;
            latest.revision++;
          }
          if (scenario === 'external change') {
            publish();
            externalChange();
          }
          await new Promise((resolve) => setTimeout(resolve, 0));
          return;
        }
        if (cmd !== 'get_snapshot') throw new Error(cmd);
        const reply = structuredClone(latest);
        if (scenario === 'stale reply') externalChange();
        return reply;
      };
    }, scenario);
    await page.click('#autostartSwitch');
    await page.waitForSelector('#autostartSwitch:not([aria-busy])');
    results[scenario] = {
      autostart: await page.getAttribute('#autostartSwitch', 'aria-checked'),
      transcript: await page.getAttribute('#transcriptLogSwitch', 'aria-checked'),
      history: await page.locator('#historyList .item').count(),
    };
    assert.equal(await page.getAttribute('#builtinReplaceDictSwitch', 'aria-checked'), 'true');
    assert.equal(await page.locator('#scene-settings .inline-err').count(), 0, scenario);
  }
  assert.deepEqual(results, {
    normal: { autostart: 'false', transcript: 'false', history: 5 },
    'unchanged refocus': { autostart: 'true', transcript: 'false', history: 5 },
    'external change': { autostart: 'true', transcript: 'true', history: 0 },
    'stale reply': { autostart: 'true', transcript: 'true', history: 0 },
  });
  console.log('PASS: autostart toggle, unchanged refocus, external change and stale reply');
}

async function shoot(harnessFile) {
  const { chromium } = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
  const url = (q) => `file://${harnessFile}?chrome=0&${q}`;
  const browser = await chromium.launch();
  const manifest = [];
  const names = fixtureNames();
  const shot = async (page, name, fullPage = false) => {
    const file = path.join(OUT, 'shots', `${name}.png`);
    await page.screenshot({ path: file, fullPage });
    manifest.push({ name, file, ...(await page.evaluate(MEASURE)) });
  };
  for (const scheme of ['light', 'dark']) {
    const ctx = await browser.newContext({ viewport: { width: 480, height: 640 }, colorScheme: scheme, locale: 'ja-JP', timezoneId: 'Asia/Tokyo' });
    const page = await ctx.newPage();
    if (scheme === 'light') await checkAutostart(page, url('data=demo'));
    for (const name of names) {
      await page.goto(url(`data=${name}`));
      await page.waitForTimeout(150);
      await shot(page, `${scheme}-${name}`);
      const punctNote = page.locator('#punctNote');
      if (name === 'punct-missing') {
        await checkPunctNotice(page, false);
        for (const model of ['haas', 'reazonspeech']) {
          const button = page.locator(`#asrModelSeg button[data-value="${model}"]`);
          await button.click();
          assert.equal(await button.getAttribute('aria-pressed'), 'true');
          await checkPunctNotice(page, model === 'haas');
        }
        for (const choice of ['off', 'on']) {
          const button = page.locator(`#punctSeg button[data-value="${choice}"]`);
          await button.click();
          assert.equal(await button.getAttribute('aria-pressed'), 'true');
          assert.equal(await punctNote.isVisible(), choice === 'on');
        }
        // Hold the ASR reply with punctuation off. A concurrent enable would
        // finish first, then lose its notice when the older reply arrives.
        await page.click('#punctSeg [data-value="off"]');
        await page.evaluate(() => { window.__HARNESS__.delayNextSave = true; });
        await page.click('#asrModelSeg [data-value="haas"]');
        await page.evaluate(() => document.querySelector('#punctSeg [data-value="on"]').click());
        const enabled = await punctNote.isVisible();
        await page.evaluate(() => window.__HARNESS__.releaseSave());
        assert.equal(await punctNote.isVisible(), enabled, 'late ASR reply hid the punctuation notice');
        assert.equal(enabled, false, 'punctuation save overlapped ASR save');

        // A failed ASR save re-renders from cache after a late dictionary reply.
        await page.evaluate(() => { window.__HARNESS__.delayNextSave = true; });
        await page.click('#builtinReplaceDictSwitch');
        await page.click('#punctSeg [data-value="on"]');
        await checkPunctNotice(page, true);
        await page.evaluate(() => {
          window.__HARNESS__.releaseSave();
          window.__HARNESS__.failNextSave = true;
        });
        assert.equal(await page.getAttribute('#builtinReplaceDictSwitch', 'aria-checked'), 'false');
        await page.click('#asrModelSeg [data-value="reazonspeech"]');
        assert.ok(await page.locator('#asrModelRow + .inline-err').isVisible());
        assert.equal(await page.getAttribute('#punctSeg [data-value="on"]', 'aria-pressed'), 'true');
        await checkPunctNotice(page, true);

        // Reverse the pending segment, then deliver recovery before the reply
        // and replay an older snapshot.
        await page.evaluate(() => { window.__HARNESS__.delayNextSave = true; });
        await page.click('#punctSeg [data-value="on_strip"]');
        const asr = page.locator('#asrModelSeg [data-value="reazonspeech"]');
        assert.ok(await asr.isDisabled());
        await page.evaluate(() => {
          const { fixture, emit, releaseSave } = window.__HARNESS__;
          const recovered = structuredClone(fixture);
          recovered.revision++;
          recovered.status.local_punct = recovered.settings.local_punct = true;
          recovered.settings.punct_needs_download = false;
          emit({ kind: 'snapshot', ...recovered });
          emit({ kind: 'snapshot', ...fixture });
          releaseSave();
        });
        assert.ok(await asr.isEnabled());
        assert.ok(await punctNote.isHidden());
        assert.match(await page.locator('#asrModelFooter').textContent(), /ReazonSpeech.*mojicast/);
      } else if (name === 'haas-pending-punct-missing' || name === 'remote-punct-missing') {
        await checkPunctNotice(page, name === 'haas-pending-punct-missing', name === 'remote-punct-missing');
      } else {
        assert.ok(await punctNote.isHidden());
      }
      if (name === 'onb-remote') {
        const disclosure = page.locator('#audioDisclosure');
        const mic = page.locator('#stepMicButton');
        assert.ok(await disclosure.isVisible() && await mic.isVisible() && await mic.isEnabled());
        assert.match(await disclosure.innerText(), /この Mac の外.*speech\.example\.test.*送信/);
        assert.doesNotMatch(await page.locator('#scene-onboarding').innerText(), /通信はこのダウンロードのみ|音声は端末の外に出ません/);
        const box = await disclosure.boundingBox();
        assert.ok(box.y >= 0 && box.y + box.height <= (await mic.boundingBox()).y);
        await mic.click();
      }
      if (scheme === 'light' && (name === 'worst' || name === 'demo' || name === 'haas-applied')) await shot(page, `${scheme}-${name}-full`, true);
    }
    if (scheme === 'light') {
      await page.goto(url('data=hotkeys-worst'));
      await page.waitForTimeout(150);
      await page.click('#hkButton');
      await page.waitForTimeout(100);
      await shot(page, 'light-capture-standard');
      await page.goto(url('data=demo&fail=1'));
      await page.waitForTimeout(150);
      await page.click('#punctSeg button[data-value="off"]');
      await page.click('#transcriptLogSwitch');
      await page.click('#hkButton');
      await page.waitForTimeout(150);
      await shot(page, 'light-command-errors');
      await page.evaluate(() => window.scrollTo(0, 0));
      await page.click('#quitButton');
      await page.waitForTimeout(300);
      await shot(page, 'light-command-errors-bottom');
    }
    await ctx.close();
  }
  await browser.close();
  fs.writeFileSync(path.join(OUT, 'shots', 'manifest.json'), JSON.stringify(manifest, null, 1));
  for (const m of manifest) console.log(`${m.name}: h=${m.docH}${m.hScroll ? ' HSCROLL' : ''} issues=${m.issues.length}`);
}

const harnessFile = build();
console.log(`harness: ${harnessFile}`);
if (!process.argv.includes('--build')) {
  shoot(harnessFile).catch((error) => {
    console.error(error);
    process.exit(1);
  });
}
