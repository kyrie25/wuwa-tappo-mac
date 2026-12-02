import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { parse } from 'acorn';
import { profile, root, findSource } from './frontend-context.mjs';
import { patchGlobalAuthListener, patchMacDisplaySwitch, patchMacLayoutBarriers } from '../scripts/patch-frontend.mjs';

const originalBridge = 'async function onOpenUrl(e){return await listen("deep-link://new-url",t=>{e(t.payload)})}';
const current = 'try{const t=await getCurrent();t?.length&&handleRawUrls(t)}catch(t){console.warn("[overseas-auth] getCurrent failed:",t)}';
const listener = 'try{unlisten=await onOpenUrl(t=>{handleRawUrls(t)})}catch(t){throw console.warn("[overseas-auth] onOpenUrl failed:",t),bound=!1,t}';
const fixture = `${originalBridge}async function bindOverseasAuthDeepLink(e){if(successHandler=e.onSuccess,errorHandler=e.onError??null,bound)return()=>{};bound=!0;${current}${listener}return()=>{unlisten?.(),unlisten=null,bound=!1,successHandler=null,errorHandler=null}}`;

test('login regression fixtures preserve the selected official loader or state filter', async () => {
  const domestic = profile.region === 'CN';
  const anchor = domestic ? '[login] KrSDK reload failed' : 'async function handleRawUrls(';
  const source = findSource(value => value.includes(anchor)).source;
  const fixture = await readFile(new URL(domestic ? './fixtures/domestic-sdk-loader.js' : './fixtures/global-oauth-handler.js', import.meta.url), 'utf8');
  function declaration(value) {
    const node = parse(value, { sourceType: 'module', ecmaVersion: 'latest' }).body
      .find(item => item.type === 'FunctionDeclaration' && value.slice(item.start, item.end).includes(anchor));
    assert.ok(node, `Official declaration for ${anchor} must remain available`);
    return value.slice(node.start, node.end);
  }
  assert.equal(declaration(source), declaration(fixture));
});

test('GLOBAL OAuth listens before reading cold callbacks and fetches URLs through the protected command', async () => {
  const order = [], events = new Map(), deliveries = [];
  const pending = [['synthetic-cold-callback']];
  const patched = patchGlobalAuthListener(fixture);
  const env = vm.createContext({
    successHandler: null, errorHandler: null, bound: false, unlisten: null,
    console: { warn() { assert.fail('Unexpected OAuth bridge warning'); } },
    listen: async (event, callback) => { order.push('listen'); events.set(event, callback); return () => events.delete(event); },
    getCurrent: async () => { order.push('get'); return pending.shift() ?? []; },
    handleRawUrls: value => deliveries.push([...value]),
  });
  vm.runInContext(patched, env);
  const unlisten = await env.bindOverseasAuthDeepLink({ onSuccess() {} });
  assert.deepEqual(order, ['listen', 'get']);
  assert.deepEqual(deliveries, [['synthetic-cold-callback']]);
  assert.deepEqual([...events.keys()], ['mac-oauth-callback-ready']);
  pending.push(['synthetic-valid-B', 'synthetic-old-A']);
  await events.get('mac-oauth-callback-ready')({ payload: null });
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(deliveries.at(-1), ['synthetic-valid-B', 'synthetic-old-A']);
  assert.equal(patched.includes('e(t.payload)'), false);
  unlisten();
  assert.equal(events.size, 0);
});

test('unknown OAuth binding versions stop preparation', () => {
  assert.throws(() => patchGlobalAuthListener(''), /OAuth callback binding changed/);
  assert.throws(() => patchGlobalAuthListener(fixture.replace('getCurrent();', 'getOther();')), /OAuth callback binding changed/);
});

test('prepared resources preserve the selected region and contain its macOS adaptations', async () => {
  const mainSource = findSource(source => source.includes(`const APP_REGION="${profile.region}"`));
  const preparedMain = await readFile(path.join(root, profile.preparedDir, 'assets', mainSource.name), 'utf8');
  parse(preparedMain, { sourceType: 'module', ecmaVersion: 'latest' });
  assert.ok(preparedMain.includes(`const APP_REGION="${profile.region}"`));
  assert.equal((preparedMain.match(/SESSION__\?\.flush\(\)/g) ?? []).length, profile.id === 'cn' ? 1 : 2);
  const about = findSource(source => /t=[$\w]+\(\(\)=>k\("about_content"\)/.test(source));
  const preparedAbout = await readFile(path.join(root, profile.preparedDir, 'assets', about.name), 'utf8');
  parse(preparedAbout, { sourceType: 'module', ecmaVersion: 'latest' });
  assert.ok(preparedAbout.includes(profile.productName));
  const bootstrap = await readFile(path.join(root, profile.preparedDir, 'bootstrap.html'), 'utf8');
  assert.ok(bootstrap.includes(`<title>${profile.productName}</title>`));
  assert.ok(bootstrap.includes('<h1>Wuwa Tappo</h1>'));
  assert.ok(bootstrap.includes(`${profile.label} service`));
  if (profile.region === 'GLOBAL') {
    assert.ok(preparedMain.includes('listen("mac-oauth-callback-ready"'));
    assert.equal(preparedMain.includes('listen("deep-link://new-url"'), false);
    assert.ok(preparedMain.indexOf(listener) < preparedMain.indexOf(current));
  } else {
    assert.ok(preparedMain.includes('isdkSrc="https://pro-cdn-sdk.kurogame.com/pro/web-sdk/1.x/kr-sdk.js"'));
    const login = findSource(source => source.includes('dataset.kuroSdkRetry="true"'));
    const preparedLogin = await readFile(path.join(root, profile.preparedDir, 'assets', login.name), 'utf8');
    assert.ok(preparedLogin.includes('document.getElementById("KrSDK")?.remove()'));
    parse(preparedLogin, { sourceType: 'module', ecmaVersion: 'latest' });
  }
});

test('official OAuth state filtering accepts queued B even when old callback A arrives before delivery', async () => {
  const handler = await readFile(new URL('./fixtures/global-oauth-handler.js', import.meta.url), 'utf8');
  let pending = 'B';
  const storage = new Map(), accepted = [], rejected = [];
  const env = vm.createContext({
    parseOverseasAuthCallback: state => ({ state }),
    localStorage: { getItem: key => storage.get(key), setItem: (key, value) => storage.set(key, value) },
    assertPendingStateMatches: state => state === pending,
    clearPendingState: () => { pending = null; },
    successHandler: async value => accepted.push(value.state),
    errorHandler: error => rejected.push(error.message),
  });
  vm.runInContext(handler, env);
  await env.handleRawUrls(['B', 'A']);
  assert.deepEqual(accepted, ['B']);
  assert.equal(rejected.length, 1);
  assert.equal(storage.get('overseas-oauth-done-B'), '1');
});

test('occluded macOS windows use real layout measurements without requiring an animation frame', async () => {
  const view = findSource(source => source.includes('[main] window layout during open failed'));
  const prepared = await readFile(path.join(root, profile.preparedDir, 'assets', view.name), 'utf8');
  const tree = parse(prepared, { sourceType: 'module', ecmaVersion: 'latest' });
  const helper = tree.body.find(node => node.type === 'FunctionDeclaration' && node.id.name === '__wuwatappoMacLayoutBarrier');
  assert.ok(helper);
  const reads = [];
  let nativeSize = { width: 6400, height: 3600 }, scale = 2, frames = 0;
  const documentRoot = { getBoundingClientRect() { reads.push('root-layout'); return { left: 0, top: 0, width: 3200, height: 0 }; } };
  const env = vm.createContext({
    window: { innerWidth: 3200, innerHeight: 1800, __TAURI__: { window: { getCurrentWindow: () => ({
      innerSize: async () => { reads.push('native-size'); return nativeSize; },
      scaleFactor: async () => { reads.push('native-scale'); return scale; },
    }) } } },
    document: { documentElement: documentRoot, querySelector: selector => {
      assert.equal(selector, '.pet-dock');
      return { getBoundingClientRect() { reads.push('hidden-dock-layout'); return { left: 0, top: 0, width: 0, height: 0 }; } };
    } },
    getComputedStyle: element => {
      assert.equal(element, documentRoot);
      reads.push('computed-style');
      return { getPropertyValue: key => { assert.equal(key, '--pet-scale'); return '1'; } };
    },
    requestAnimationFrame: () => { frames += 1; },
  });
  vm.runInContext(prepared.slice(helper.start, helper.end), env);
  assert.equal(await env.__wuwatappoMacLayoutBarrier(), undefined);
  assert.deepEqual(reads, ['native-size', 'native-scale', 'computed-style', 'root-layout', 'hidden-dock-layout']);
  assert.equal(frames, 0);
  scale = 1.5; nativeSize = { width: 1441, height: 900 };
  env.window.innerWidth = 960; env.window.innerHeight = 600;
  assert.equal(await env.__wuwatappoMacLayoutBarrier(), undefined);
  assert.equal(env.window.innerWidth, 960);
  env.window.innerWidth = 0;
  await assert.rejects(env.__wuwatappoMacLayoutBarrier(), /viewport does not match/);
  assert.equal(frames, 0);
  assert.equal((view.source.match(/requestAnimationFrame/g) ?? []).length - (prepared.match(/requestAnimationFrame/g) ?? []).length, 2);
  assert.throws(() => patchMacLayoutBarriers(''), /Original desktop layout barriers changed/);
});

test('display switching reads the main window monitor without guessing from physical coordinates', async () => {
  const view = findSource((_, name) => /^switchDisplayMonitor-[\w-]+\.js$/.test(name));
  const prepared = await readFile(path.join(root, profile.preparedDir, 'assets', view.name), 'utf8');
  const findLookup = (source, marker) => {
    const tree = parse(source, { sourceType: 'module', ecmaVersion: 'latest' });
    const node = tree.body.find(item => item.type === 'FunctionDeclaration'
      && source.slice(item.start, item.end).includes(marker));
    assert.ok(node);
    return { name: node.id.name, source: source.slice(node.start, node.end) };
  };
  const original = findLookup(view.source, 'Math.floor(');
  const lookupName = original.source.match(/return await ([$\w]+)\(/)[1];
  const primary = { position: { x: 0, y: 0 }, size: { width: 2940, height: 1912 }, scaleFactor: 2 };
  const secondary = { position: { x: 2940, y: -162 }, size: { width: 3840, height: 2160 }, scaleFactor: 2 };
  let mainMonitor = primary;
  const env = vm.createContext({
    [lookupName]: (x, y) => [primary, secondary].find(({ position, size, scaleFactor }) =>
      x >= position.x / scaleFactor && x < (position.x + size.width) / scaleFactor
      && y >= position.y / scaleFactor && y < (position.y + size.height) / scaleFactor),
    window: { __TAURI_INTERNALS__: { invoke(command) {
      assert.equal(command, 'get_main_display_monitor');
      return mainMonitor;
    } } },
  });
  vm.runInContext(original.source, env);
  assert.equal(await env[original.name]({
    outerPosition: async () => primary.position,
    outerSize: async () => primary.size,
  }), secondary);

  const patched = findLookup(prepared, '"get_main_display_monitor"');
  assert.equal(patched.name, original.name);
  vm.runInContext(patched.source, env);
  assert.equal(await env[patched.name](), primary);
  mainMonitor = secondary;
  assert.equal(await env[patched.name](), secondary);
  assert.throws(() => patchMacDisplaySwitch(''), /Original display lookup changed/);
});
