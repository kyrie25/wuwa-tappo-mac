import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { parse } from 'acorn';
import { getRegionProfile } from '../scripts/regions.mjs';
import { contract, playerQueryBindings, verifyDomesticSdkAssetBinding, verifyGlobalCallbackBridge, verifySourceContract } from '../scripts/network-smoke.mjs';

const profile = getRegionProfile();
const root = path.resolve(import.meta.dirname, '..');
const assets = path.join(root, profile.frontendDir, 'assets');

const currentCallback = 'async function getCurrent(){return await invoke("plugin:deep-link|get_current")}';
const officialCallback = 'async function onOpenUrl(e){return await listen("deep-link://new-url",t=>{e(t.payload)})}';
const privateCallback = 'async function onOpenUrl(e){return await listen("mac-oauth-callback-ready",()=>{getCurrent().then(t=>{if(t?.length)return e(t)}).catch(()=>console.warn("[macOS] OAuth callback could not be read"))})}';

test('actual SDK query forwards credentials and region without dropping the returned account identity', async () => {
  const main = await readFile(path.join(assets, contract.source.main), 'utf8');
  const login = await readFile(path.join(assets, contract.source.login), 'utf8');
  const { query, caller, queryName } = playerQueryBindings(main, login, contract.auth.playerQuery.is_domestic);
  const declarations = caller.body.body[0].declarations;
  const unwrap = declarations[1].init.callee.name;
  const result = caller.body.body[1].argument.expressions;
  const store = result[0].callee.object.name;
  const persist = result[1].right.callee.name;
  const requests = [], stored = [], persisted = [];
  const response = { cuid: 'synthetic-returned-account', items: [{ playerId: 'synthetic-player' }] };
  const context = vm.createContext({
    jsonpClient: { post: async (endpoint, body) => { requests.push({ endpoint, body }); return { data: response }; } },
    [unwrap]: value => value.data,
    [store]: { setSdkPlayerQuery: value => stored.push(value) },
    [persist]: value => persisted.push(value),
  });
  vm.runInContext(main.slice(query.start, query.end), context);
  context[queryName] = context.queryPlayer;
  vm.runInContext(login.slice(caller.start, caller.end), context);
  assert.equal(await context[caller.id.name]('synthetic-account', 'synthetic-token', 'synthetic-name'), response);
  assert.deepEqual(JSON.parse(JSON.stringify(requests)), [{ endpoint: 'api/auth/player/query', body: {
    cuid: 'synthetic-account', is_domestic: contract.auth.playerQuery.is_domestic,
    accessToken: 'synthetic-token', cname: 'synthetic-name',
  } }]);
  assert.deepEqual(stored, [response]);
  assert.deepEqual(persisted, [response.cuid]);
  const tokenArgument = declarations[0].init.argument.arguments[2];
  const broken = login.slice(0, tokenArgument.start) + 'undefined' + login.slice(tokenArgument.end);
  assert.throws(() => playerQueryBindings(main === login ? broken : main, broken, contract.auth.playerQuery.is_domestic), /forwarding changed/);
});

test('domestic SDK loading follows exported bindings rather than minifier aliases', () => {
  const main = 'const useHead=()=>{},isdkSrc="script",isdkCss="style";export{useHead as a,isdkSrc as b,isdkCss as c}';
  for (const head of ['Re', 'Oe']) {
    const view = `import{a as ${head},b as S,c as C}from"./${contract.source.main}";${head}({link:[{rel:"stylesheet",href:C}],script:[{src:S,onload:()=>{}}]});`;
    assert.equal(verifyDomesticSdkAssetBinding(main, view), undefined);
    assert.throws(() => verifyDomesticSdkAssetBinding(main, view.replace('href:C', 'href:S')), /stylesheet must use/);
    assert.throws(() => verifyDomesticSdkAssetBinding(main, view.replace('src:S', 'src:C')), /script must use/);
    assert.throws(() => verifyDomesticSdkAssetBinding(main, view.replace('a as', 'unknown as')), /must import/);
    assert.throws(() => verifyDomesticSdkAssetBinding(main, view.replace('link:[{rel:"stylesheet",href:C}],', '')), /both SDK stylesheet and script/);
  }
});

test('OAuth callback transport accepts only the known official bridge or explicitly prepared private wake', () => {
  assert.equal(verifyGlobalCallbackBridge(currentCallback + officialCallback), 'official-url-event');
  assert.equal(verifyGlobalCallbackBridge(currentCallback + privateCallback, { prepared: true }), 'private-command-after-wake');
  assert.throws(() => verifyGlobalCallbackBridge(currentCallback + officialCallback, { prepared: true }), /private callback-ready/);
  assert.throws(() => verifyGlobalCallbackBridge(currentCallback + privateCallback), /Official Global OAuth event bridge changed/);
});

test('OAuth callback transport rejects URL-bearing wake payloads, wrong events and bypassed native reads', () => {
  const unsafePayload = privateCallback.replace('()=>{getCurrent().then(t=>{if(t?.length)return e(t)}).catch(()=>console.warn("[macOS] OAuth callback could not be read"))}', 't=>{e(t.payload)}');
  for (const bridge of [unsafePayload, privateCallback.replace('mac-oauth-callback-ready', 'other-event'), privateCallback.replace('getCurrent().then', 'readFromPublicEvent().then')]) {
    assert.throws(() => verifyGlobalCallbackBridge(currentCallback + bridge, { prepared: true }), /private callback-ready/);
  }
  assert.throws(() => verifyGlobalCallbackBridge(currentCallback + privateCallback + ';listen("deep-link://new-url",e=>sink(e.payload))', { prepared: true }), /credential-bearing URL event payloads/);
  assert.throws(() => verifyGlobalCallbackBridge(privateCallback, { prepared: true }), /native get_current command/);
});

test('selected regional network contract matches the locked official frontend', async () => {
  const lock = JSON.parse(await readFile(path.join(root, profile.upstreamLock), 'utf8'));
  assert.equal(contract.region, profile.region);
  assert.equal(contract.application, `WuwaTappo-${profile.id} ${lock.version}`);
  assert.equal(contract.http.baseUrl, new URL(profile.configUrl).origin);
  assert.equal(contract.assets.publicHost, profile.assetsOrigin);
  assert.equal(contract.updater.indexPath, `/app/json-host/${profile.updaterHostFile}`);
  const result = await verifySourceContract();
  assert.equal(result.region, profile.region);
  assert.equal(result.businessEndpoints, 30);
  assert.equal(result.browserOAuthRequired, profile.region === 'GLOBAL');
  assert.equal(result.tauriHttpPluginUsed, false);
});

test('actual device management helpers send trimmed device fields and removal auth headers', async () => {
  const main = await readFile(path.join(assets, contract.source.main), 'utf8');
  const tree = parse(main, { sourceType: 'module', ecmaVersion: 'latest' });
  const names = ['deviceField', 'getLoginDevice', 'activateDevice', 'updateCurrentDevice', 'removeDeviceDuringLogin', 'removeAccountDevice', 'getDeviceList'];
  const declarations = tree.body
    .filter(node => node.type === 'FunctionDeclaration' && names.includes(node.id.name))
    .map(node => main.slice(node.start, node.end));
  assert.equal(declarations.length, names.length);
  const requests = [];
  const api = vm.runInNewContext(`${declarations.join('\n')};({getLoginDevice,activateDevice,updateCurrentDevice,removeDeviceDuringLogin,removeAccountDevice,getDeviceList})`, {
    isTauri: () => true,
    invoke: async command => command === 'get_login_device' ? { device_id: '  0123456789abcdef0123456789abcdef999  ', device_name: '  MacBook Air  ' } : null,
    invoke$1: async command => command === 'get_login_device' ? { device_id: '  0123456789abcdef0123456789abcdef999  ', device_name: '  MacBook Air  ' } : null,
    jsonpClient: {
      get: (endpoint, body, options) => { requests.push({ method: 'GET', endpoint, body, options }); return { ok: true }; },
      post: (endpoint, body, options) => { requests.push({ method: 'POST', endpoint, body, options }); return { ok: true }; },
    },
  });
  assert.deepEqual(JSON.parse(JSON.stringify(await api.getLoginDevice())), {
    device_id: '0123456789abcdef0123456789abcdef',
    device_name: 'MacBook Air',
  });
  api.activateDevice('tok-1');
  api.updateCurrentDevice({ device_id: 'dev-1', device_name: 'Mac' }, 'tok-1');
  api.removeDeviceDuringLogin('dev-2', 'ticket-1');
  api.removeAccountDevice('dev-3', 'tok-1');
  api.getDeviceList('tok-1');
  assert.deepEqual(JSON.parse(JSON.stringify(requests)), [
    { method: 'POST', endpoint: 'api/frontend/user/devices/activate', body: {}, options: { expectedInfoToken: 'tok-1', silentBusinessCode: 12004 } },
    { method: 'POST', endpoint: 'api/frontend/user/devices/update', body: { device_id: 'dev-1', device_name: 'Mac' }, options: { expectedInfoToken: 'tok-1' } },
    { method: 'POST', endpoint: 'api/frontend/user/devices/remove', body: { device_id: 'dev-2' }, options: { deviceRemovalTicket: 'ticket-1' } },
    { method: 'POST', endpoint: 'api/frontend/user/devices/remove', body: { device_id: 'dev-3' }, options: { expectedInfoToken: 'tok-1' } },
    { method: 'GET', endpoint: 'api/frontend/user/devices', options: { expectedInfoToken: 'tok-1' } },
  ]);
});

test('actual preset update sends the existing preset ID and full appearance to the regional PUT endpoint', async () => {
  const main = await readFile(path.join(assets, contract.source.main), 'utf8');
  const update = parse(main, { sourceType: 'module', ecmaVersion: 'latest' }).body
    .find(node => node.type === 'FunctionDeclaration' && node.id.name === 'updatePreset');
  assert.ok(update, 'Preset update function is missing');
  const preset = { preset_id: 123, character_asset_id: 456, accessory_asset_id: 0, emote_asset_ids: [789] };
  const requests = [];
  const result = { id: preset.preset_id };
  const updatePreset = vm.runInNewContext(main.slice(update.start, update.end) + ';updatePreset', {
    jsonpClient: { put(path, body, options) { requests.push({ path, body, options }); return result; } },
  });
  assert.equal(await updatePreset(preset, 'Could not update preset'), result);
  assert.deepEqual(JSON.parse(JSON.stringify(requests)), [{
    path: 'api/frontend/presets', body: preset, options: { errorToastMessage: 'Could not update preset' },
  }]);
});

test('regional login semantics remain domestic SDK or state-bound global browser OAuth', () => {
  const global = profile.region === 'GLOBAL';
  assert.equal(contract.auth.mode, global ? 'browser_oauth' : 'embedded_dom_sdk');
  assert.equal(contract.auth.playerQuery.is_domestic, global ? 0 : 1);
  assert.equal(contract.auth.businessLogin.is_domestic, global ? 0 : 1);
  assert.equal(contract.auth.nativeDeepLinkRequired, global);
  assert.equal(contract.auth.businessTokenCookie, 'kuro_infoToken');
  assert.equal(contract.auth.pendingRoleStorageContainsSdkToken, true);
  assert.deepEqual(contract.auth.secureLocalStorageKeys, ['__KrSDK_USER_TOKEN__', '__KrSDK_USER_INFO__', 'overseas-pending-role-select']);
  if (global) {
    assert.equal(contract.auth.browser.scheme, 'wuwa-buddy');
    assert.equal(contract.auth.browser.pendingTtlMs, 900000);
    assert.equal(contract.auth.browser.loginUrl, 'https://login-wutheringwaves-wuwatappo.kurogames-global.com/login/');
  } else {
    assert.equal(contract.auth.sdk.environment, 'MAINLAND-PRODUCTION');
    assert.equal(contract.auth.sdk.mountElementId, 'KrSDK');
  }
});

test('verification rejects mismatched regional frontend rather than accepting the other service', async () => {
  const directory = await mkdtemp(path.join(tmpdir(), 'wuwa-regional-network-'));
  try {
    for (const filename of new Set(Object.values(contract.source))) {
      let source = await readFile(path.join(assets, filename), 'utf8');
      if (filename === contract.source.main) source = source.replace(`APP_REGION="${profile.region}"`, `APP_REGION="${profile.region === 'CN' ? 'GLOBAL' : 'CN'}"`);
      await writeFile(path.join(directory, filename), source);
    }
    await assert.rejects(verifySourceContract(directory), /Expected the .* frontend build/);
  } finally { await rm(directory, { recursive: true, force: true }); }
});

test('missing recovered frontend is a hard failure', async () => {
  const directory = await mkdtemp(path.join(tmpdir(), 'wuwa-missing-network-'));
  try { await assert.rejects(verifySourceContract(directory), { code: 'ENOENT' }); }
  finally { await rm(directory, { recursive: true, force: true }); }
});
