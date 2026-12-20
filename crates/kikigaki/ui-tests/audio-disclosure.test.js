'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const read = (file) => fs.readFileSync(path.join(__dirname, '..', file), 'utf8');

test('remote onboarding discloses the external host before microphone permission', () => {
  const html = read('ui/settings.html');
  const elements = new Map();
  for (const [tag, id] of html.matchAll(/<[^>]*\bid="([^"]+)"[^>]*>/g)) {
    elements.set(id, { id, hidden: /\bhidden\b/.test(tag), classList: { toggle() {} }, addEventListener() {} });
  }
  const scene = elements.get('scene-onboarding');
  const document = {
    getElementById: (id) => elements.get(id),
    querySelectorAll: (selector) => selector === '.scene' ? [scene] : [],
    addEventListener() {},
  };
  // Hold bootstrap at event registration and drive the real renderer directly.
  const window = {
    addEventListener() {},
    KikigakiFormat: require('../ui/settings-format.js'),
    __TAURI__: { core: {}, event: { listen: () => new Promise(() => {}) } },
  };
  const context = vm.createContext({ document, window });
  vm.runInContext(read('ui/settings.js'), context);
  const disclosure = '音声をこの Mac の外にある音声認識サーバー（speech.example.test）に送信します。';
  const state = {
    microphone: 'not_determined', accessibility_trusted: true, models_installed: true,
    download: null, consent_copy: '', audio_disclosure: disclosure,
  };

  const mic = elements.get('stepMicButton');
  assert.match(html, /<button[^>]*id="stepMicButton"[^>]*\bdisabled\b/);
  let disabled = true;
  let atEnable;
  Object.defineProperty(mic, 'disabled', {
    set(value) {
      if (disabled && !value) atEnable = elements.get('audioDisclosure').textContent;
      disabled = value;
    },
    get() { return disabled; },
  });
  context.showOnboarding(state);
  assert.equal(atEnable, disclosure);
  assert.equal(scene.hidden, false);
  assert.equal(mic.hidden, false);
  assert.equal(mic.disabled, false);
  const beforeMic = html.slice(html.indexOf('id="scene-onboarding"'), html.indexOf('id="stepMicButton"'));
  const visible = [...elements.values()].filter(el => !el.hidden && beforeMic.includes(`id="${el.id}"`));
  assert.deepEqual({
    disclosure: visible.find(el => el.textContent?.includes('speech.example.test'))?.textContent,
    localOnly: html.match(/通信はこのダウンロードのみ|音声は端末の外に出ません/g) || [],
  }, { disclosure, localOnly: [] });

  context.showOnboarding({ ...state, audio_disclosure: undefined });
  assert.equal(elements.get('audioDisclosure').textContent, '音声がこの Mac の外に送信される可能性があります。');
});

test('native microphone prompt explains dictation without promising local-only processing', () => {
  const usage = read('Info.plist').match(/<key>NSMicrophoneUsageDescription<\/key>\s*<string>([^<]+)<\/string>/)?.[1];
  assert.match(usage, /dictation|transcrib/i);
  assert.doesNotMatch(usage, /processed on this Mac|never uploaded/i);
});
