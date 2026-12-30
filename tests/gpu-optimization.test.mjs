import assert from 'node:assert/strict';
import { readdir, readFile } from 'node:fs/promises';
import { inflateSync } from 'node:zlib';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { parse } from 'acorn';
import { profile, root, findSource } from './frontend-context.mjs';
import {
  MAC_LOCAL_FONTS,
  bakeDarkOutlineMaskPng,
  patchMacCountdownBubble,
  patchMacCountdownCss,
  patchMacEmotionMenuLoop,
  patchMacFontFaces,
} from '../scripts/patch-frontend.mjs';

function decodePngRgba(dataUrl) {
  const prefix = 'data:image/png;base64,';
  assert.ok(dataUrl.startsWith(prefix));
  const raw = Buffer.from(dataUrl.slice(prefix.length), 'base64');
  assert.deepEqual([...raw.subarray(0, 8)], [137, 80, 78, 71, 13, 10, 26, 10]);
  let width = 0, height = 0;
  const idat = [];
  for (let offset = 8; offset + 12 <= raw.length;) {
    const length = raw.readUInt32BE(offset);
    const type = raw.subarray(offset + 4, offset + 8).toString('ascii');
    const body = raw.subarray(offset + 8, offset + 8 + length);
    offset += 12 + length;
    if (type === 'IHDR') {
      width = body.readUInt32BE(0);
      height = body.readUInt32BE(4);
      assert.equal(body[8], 8);
      assert.equal(body[9], 6);
    } else if (type === 'IDAT') idat.push(body);
    else if (type === 'IEND') break;
  }
  const inflated = inflateSync(Buffer.concat(idat));
  const stride = width * 4;
  assert.equal(inflated.length, height * (stride + 1));
  const rgba = new Uint8Array(height * stride);
  for (let y = 0; y < height; y += 1) {
    assert.equal(inflated[y * (stride + 1)], 0);
    rgba.set(inflated.subarray(y * (stride + 1) + 1, (y + 1) * (stride + 1)), y * stride);
  }
  return { width, height, rgba };
}

test('countdown bubble patch pre-bakes the dark-outline alpha mask and drops the live SVG filter', async () => {
  const view = findSource(source => source.includes('[main] window layout during open failed'));
  const prepared = await readFile(path.join(root, profile.preparedDir, 'assets', view.name), 'utf8');
  parse(prepared, { sourceType: 'module', ecmaVersion: 'latest' });

  const componentStart = prepared.indexOf('__name:"RewardCountdownBubble"');
  assert.ok(componentStart >= 0);
  const componentSlice = prepared.slice(componentStart, componentStart + 8000);
  assert.equal(componentSlice.includes('"feColorMatrix"'), false);
  assert.equal(componentSlice.includes('"feComposite"'), false);
  assert.equal(componentSlice.includes('filter:`url(#'), false);
  assert.ok(componentSlice.includes('"mask"'));

  const maskMatch = componentSlice.match(/href:"(data:image\/png;base64,[A-Za-z0-9+/=]+)"/);
  assert.ok(maskMatch, 'Expected pre-baked PNG data URL inside countdown mask');
  const { width, height, rgba } = decodePngRgba(maskMatch[1]);
  assert.equal(width, 196);
  assert.equal(height, 99);
  // Center of the cream speech bubble interior must remain transparent in the outline mask.
  assert.equal(rgba[(50 * width + 98) * 4 + 3], 0);
  // Top dark-brown outline pixel must be opaque in the mask.
  let opaqueCount = 0;
  for (let i = 3; i < rgba.length; i += 4) if (rgba[i] >= 200) opaqueCount += 1;
  assert.ok(opaqueCount > 1500 && opaqueCount < 8000, `Expected outline pixel count, got ${opaqueCount}`);

  assert.throws(() => patchMacCountdownBubble('export default {}'), /countdown bubble SVG filter changed/);
  assert.throws(() => bakeDarkOutlineMaskPng('not-a-png', new Array(20).fill(0)), /base64 PNG/);
});

async function findCss(predicate) {
  const dir = path.join(root, profile.frontendDir, 'assets');
  const names = (await readdir(dir)).filter(name => name.endsWith('.css')).sort();
  for (const name of names) {
    const content = await readFile(path.join(dir, name), 'utf8');
    if (predicate(content)) {
      return {
        name,
        source: content,
        prepared: await readFile(path.join(root, profile.preparedDir, 'assets', name), 'utf8'),
      };
    }
  }
  throw new Error('Matching CSS asset not found');
}

test('countdown CSS removes drop-shadow filter and continuous stroke-dasharray transition', async () => {
  const { source: css, prepared: preparedCss } = await findCss(content => content.includes('.reward-countdown .reward-countdown__progress{'));
  assert.ok(css.includes('filter:drop-shadow(0 0 1px #fed291)'));
  assert.ok(css.includes('transition:stroke-dasharray .9s linear'));
  assert.ok(preparedCss.includes('.reward-countdown .reward-countdown__progress{position:absolute;inset:0}'));
  assert.ok(preparedCss.includes('.reward-countdown .reward-countdown__bar{stroke-dasharray:calc(var(--progress) * 100) 100}'));
  assert.equal(preparedCss.includes('filter:drop-shadow(0 0 1px #fed291)'), false);
  assert.equal(preparedCss.includes('transition:stroke-dasharray .9s linear'), false);
  assert.throws(() => patchMacCountdownCss('body{}'), /countdown bubble CSS changed/);
});

test('bundled @font-face rules switch to CoreText local() names and stage .woff2 fonts out of frontend assets', async () => {
  const { source: sourceCss, prepared: preparedCss } = await findCss(content => content.includes('@font-face{'));
  assert.equal((sourceCss.match(/@font-face\{[^}]+\}/g) ?? []).length, 12);
  assert.equal(preparedCss.includes('.woff2'), false);
  const rules = preparedCss.match(/@font-face\{[^}]+\}/g) ?? [];
  assert.equal(rules.length, Object.keys(MAC_LOCAL_FONTS).length);
  for (const [family, postScriptName] of Object.entries(MAC_LOCAL_FONTS)) {
    const match = rules.find(rule => rule.includes(`font-family:${family};`) || rule.includes(`font-family:"${family}";`));
    assert.ok(match, `Missing patched @font-face rule for ${family}`);
    assert.ok(match.includes(`src:local("${postScriptName}")`), `Expected local("${postScriptName}") in ${match}`);
  }
  // Preserve Kuro's vertical metric overrides on GenSenRounded and Prompt families.
  for (const family of ['GenSenRounded-M', 'GenSenRounded-B', 'GenSenRoundedJP-M', 'GenSenRoundedJP-B', 'Prompt-Medium', 'Prompt-Bold']) {
    const match = rules.find(rule => rule.includes(`font-family:${family};`));
    assert.ok(match?.includes('ascent-override:98.8%;descent-override:19.6%;line-gap-override:0%'));
  }
  const preparedAssets = await readdir(path.join(root, profile.preparedDir, 'assets'));
  assert.deepEqual(preparedAssets.filter(name => name.endsWith('.woff2')), []);
  const stagedFonts = (await readdir(path.join(root, 'build/fonts'))).filter(name => name.endsWith('.woff2')).sort();
  assert.equal(stagedFonts.length, 12);

  assert.throws(() => patchMacFontFaces('body{}'), /Expected 12 bundled @font-face rules/);
  assert.throws(
    () => patchMacFontFaces('@font-face{font-family:UnknownFont;src:url(./x.woff2) format("woff2")}'),
    /Unexpected or duplicate @font-face family/,
  );
  assert.throws(
    () => patchMacFontFaces('@font-face{font-family:GenSenRounded-B;src:url(./x.ttf) format("truetype")}'),
    /Original @font-face source for "GenSenRounded-B" changed/,
  );
});

test('EmotionMenu animation loop stays idle on mount, wakes on interaction, and stops once settled', async () => {
  const view = findSource(source => source.includes('[main] window layout during open failed'));
  const prepared = await readFile(path.join(root, profile.preparedDir, 'assets', view.name), 'utf8');
  const tree = parse(prepared, { sourceType: 'module', ecmaVersion: 'latest' });

  let emotionNode = null;
  function visit(node) {
    if (!node || typeof node !== 'object') return;
    if (node.type === 'ObjectExpression' && node.properties.some(p => p.key?.name === '__name' && p.value?.type === 'Literal' && p.value.value === 'EmotionMenu')) {
      emotionNode = node;
    }
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(visit);
      else if (value && typeof value === 'object') visit(value);
    }
  }
  visit(tree);
  assert.ok(emotionNode);
  const setupProp = emotionNode.properties.find(p => p.key?.name === 'setup');
  assert.ok(setupProp);
  const setupSource = prepared.slice(setupProp.value.start, setupProp.value.end);

  let now = 1000;
  let nextRafId = 1;
  const rafQueue = new Map();
  let totalRafScheduled = 0;
  let nextTimerId = 1;
  const timers = new Map();
  let mounted = null;
  let unmounted = null;

  // Bind helper identifiers referenced inside EmotionMenu.setup
  const setupAst = parse(`(function ${setupSource})`, { ecmaVersion: 'latest' });
  const topCallNames = [];
  function collect(node) {
    if (!node || typeof node !== 'object') return;
    if (node.type === 'CallExpression' && node.callee.type === 'Identifier') topCallNames.push(node.callee.name);
    for (const v of Object.values(node)) {
      if (Array.isArray(v)) v.forEach(collect);
      else if (v && typeof v === 'object') collect(v);
    }
  }
  collect(setupAst);

  // Extract exact Vue/local helper names from EmotionMenu source
  const peName = setupSource.match(/[$\w]+=([$\w]+)\(\(\)=>[$\w]+\.emoteItems\.map/)[1];
  const refName = setupSource.match(/=([$\w]+)\(!1\)/)[1];
  const watchName = setupSource.match(/([$\w]+)\(\(\)=>[$\w]+\.visible&&/)[1];
  const reactiveName = setupSource.match(/new Map,[$\w]+=([$\w]+)\(\{\}\)/)[1];
  const mountName = setupSource.match(/return ([$\w]+)\(\(\)=>\{window\.addEventListener/)[1];
  const unmountName = setupSource.match(/\}\),([$\w]+)\(\(\)=>\{cancelAnimationFrame/)[1];
  const mfName = setupSource.match(/=([$\w]+)\(([$\w]+)\);let /)[2];
  const uyName = setupSource.match(/21\+([$\w]+)-/)[1];
  const lyName = setupSource.match(/u\("settled"\)\},[$\w]+\?0:([$\w]+)\)/)[1];
  const cyName = setupSource.match(/h\.value=!1,s=0,u\("settled"\)\},[$\w]+\?0:([$\w]+)\)/)[1];
  const nextTickName = setupSource.match(/await ([$\w]+)\(\)/)[1];

  const vnodeMap = [];
  const env = vm.createContext({
    Map, Math, Number, Set,
    performance: { now: () => now },
    window: {
      matchMedia: () => ({ matches: false }),
      addEventListener() {},
      removeEventListener() {},
    },
    requestAnimationFrame: cb => {
      totalRafScheduled += 1;
      const id = nextRafId++;
      rafQueue.set(id, cb);
      return id;
    },
    cancelAnimationFrame: id => rafQueue.delete(id),
    setTimeout: (cb, ms) => {
      const id = nextTimerId++;
      timers.set(id, { cb, at: now + (ms || 0) });
      return id;
    },
    clearTimeout: id => timers.delete(id),
    [peName]: getter => ({ get value() { return getter(); } }),
    [refName]: initial => ({ value: initial }),
    [watchName]: () => {},
    [reactiveName]: obj => obj,
    [mountName]: fn => { mounted = fn; },
    [unmountName]: fn => { unmounted = fn; },
    [nextTickName]: async () => {},
    [mfName]: 2,
    [uyName]: 20,
    [lyName]: 200,
    [cyName]: 200,
  });

  // Bind render helpers and symbol constants referenced in the render return expression
  const renderSection = setupSource.slice(setupSource.lastIndexOf('return '));
  for (const id of new Set([...renderSection.matchAll(/(?<![A-Za-z0-9_$])([A-Za-z_$][\w$]*)\(/g)].map(m => m[1]))) {
    if (!(id in env) && !['addEventListener', 'removeEventListener', 'cancelAnimationFrame', 'clear', 'values'].includes(id)) {
      env[id] = (...args) => {
        if (args[0] === 'button' && args[1]?.onPointerdown) vnodeMap.push(args[1]);
        return args;
      };
    }
  }
  const renderListMatch = renderSection.match(/[(,]([$\w]+)\([$\w]+\.value,/);
  if (renderListMatch) env[renderListMatch[1]] = (list, fn) => list.map(fn);
  const unrefMatch = renderSection.match(/([$\w]+)\(T\)/);
  if (unrefMatch) env[unrefMatch[1]] = v => (v && typeof v === 'object' && 'value' in v ? v.value : v);
  const stopModMatch = renderSection.match(/onPointerdown:([$\w]+)\(/);
  if (stopModMatch) env[stopModMatch[1]] = fn => fn;
  for (const [, sym] of renderSection.matchAll(/[(,]([A-Za-z_$][\w$]*)(?=[,)\]])/g)) {
    if (!(sym in env) && !['null', 'true', 'false', 'void', 'undefined', 'String'].includes(sym)) env[sym] = sym;
  }

  const setupFn = vm.runInContext(`(function ${setupSource})`, env);
  const render = setupFn({ visible: true, assetUrl: s => s, emoteItems: [{ id: 'e1', name: 'happy' }] }, { emit() {} });
  assert.ok(typeof mounted === 'function');
  mounted();

  // 1. Idle after mount: ZERO rAF frames scheduled.
  assert.equal(totalRafScheduled, 0);
  assert.equal(rafQueue.size, 0);

  // Trigger watch immediately so menu renders button props
  env[watchName] = (src, cb, opts) => { if (opts?.immediate) cb(src()); };
  const setupFn2 = vm.runInContext(`(function ${setupSource})`, env);
  const render2 = setupFn2({ visible: true, assetUrl: s => s, emoteItems: [{ id: 'e1', name: 'happy' }] }, { emit() {} });
  // Run pending microtasks from async m()
  await new Promise(resolve => setImmediate(resolve));
  mounted();
  // Drain the 2 one-shot menu-open rAFs (not the spring loop!)
  while (rafQueue.size) {
    const entries = [...rafQueue.entries()];
    rafQueue.clear();
    now += 16;
    for (const [, cb] of entries) cb(now);
  }
  timers.clear();
  const baselineRafs = totalRafScheduled;
  assert.equal(rafQueue.size, 0, 'Spring loop must remain idle after menu opens without interaction');

  // Invoke render to grab the button handlers
  vnodeMap.length = 0;
  render2({}, {});
  assert.equal(vnodeMap.length, 1);
  const buttonProps = vnodeMap[0];

  // 2. Press wakes the spring loop
  buttonProps.onPointerdown({ currentTarget: {}, pointerId: 1 });
  assert.equal(rafQueue.size, 1, 'Pressing an emote button must wake the spring loop');
  assert.equal(totalRafScheduled, baselineRafs + 1);

  // Step 5 frames while held: loop stays active
  for (let i = 0; i < 5; i += 1) {
    const [[id, cb]] = [...rafQueue.entries()];
    rafQueue.delete(id);
    now += 16;
    cb(now);
    assert.equal(rafQueue.size, 1, 'Loop stays active while button is held');
  }

  // 3. Release triggers timers and eventually settles back to 0 active rAFs
  buttonProps.onPointerup({});
  for (let step = 0; step < 300; step += 1) {
    now += 16;
    for (const [id, timer] of [...timers.entries()]) {
      if (timer.at <= now) {
        timers.delete(id);
        timer.cb();
      }
    }
    if (rafQueue.size) {
      const entries = [...rafQueue.entries()];
      rafQueue.clear();
      for (const [, cb] of entries) cb(now);
    } else if (timers.size === 0) {
      break;
    }
  }
  assert.equal(rafQueue.size, 0, 'Spring loop must stop automatically once springs settle');
  assert.equal(timers.size, 0);

  // 4. Pressing again wakes the loop again
  const afterSettledRafs = totalRafScheduled;
  buttonProps.onPointerdown({ currentTarget: {}, pointerId: 2 });
  assert.equal(rafQueue.size, 1);
  assert.equal(totalRafScheduled, afterSettledRafs + 1);
  unmounted();
  assert.equal(rafQueue.size, 0);

  assert.throws(() => patchMacEmotionMenuLoop('export default {}'), /EmotionMenu animation loop changed/);
});
