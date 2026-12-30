export function patchSessionBarriers(source, expected = 2) {
  let changes = 0;
  const patched = source.replace(
    /async function (invoke(?:\$\d+)?)\(e,t=\{\},n\)\{return window\.__TAURI_INTERNALS__\.invoke\(e,t,n\)\}/g,
    (_, name) => {
      changes += 1;
      return `async function ${name}(e,t={},n){if(e==="open_login_window"||e==="open_panel_window"||e==="open_login_devices_window"||e==="restart_desktop_app"||e==="plugin:event|emit"&&(t.event==="cat-auth-login-success"||t.event==="cat-auth-logout"))await window.__WUWATAPPO_SESSION__?.flush();return window.__TAURI_INTERNALS__.invoke(e,t,n)}`;
    },
  );
  if (changes !== expected) throw new Error(`Expected ${expected} original Tauri invoke wrappers, found ${changes}. Reconcile the app version before building.`);
  return patched;
}

export function patchLoginReady(source) {
  const pattern = /function (listenLoginModalOpen)\(([$\w]+)\)\{return (listen(?:\$\d+)?)\(LOGIN_MODAL_OPEN_EVENT,([$\w]+)=>\{\2\(\4\.payload\?\?\{\}\)\}\)\}/g;
  const matches = [...source.matchAll(pattern)];
  if (matches.length !== 1) throw new Error('Original login listener bridge changed; reconcile modal readiness before building.');
  return source.replace(pattern, (_, name, cb, listenFn, event) =>
    `async function ${name}(${cb}){const unlisten=await ${listenFn}(LOGIN_MODAL_OPEN_EVENT,${event}=>{${cb}(${event}.payload??{})});await window.__TAURI_INTERNALS__.invoke("login_window_ready");return unlisten}`);
}

export function patchDomesticSdkUrls(source) {
  if (!source.includes('const APP_REGION="CN"')) {
    throw new Error('Expected the official CN frontend. Extract the CN installer before building.');
  }
  let changes = 0;
  const patched = source.replace(
    /(isdk(?:Src|Css)=")(\/\/pro-cdn-sdk\.kurogame\.com\/pro\/web-sdk\/1\.x\/(?:kr-sdk\.js|style\.css)")/g,
    (_, prefix, url) => {
      changes += 1;
      return `${prefix}https:${url}`;
    },
  );
  if (changes !== 2) throw new Error(`Expected 2 CN SDK URLs, found ${changes}. Reconcile the app version before building.`);
  return patched;
}

export function patchDomesticLoginReload(source) {
  const tree = parse(source, { sourceType: 'module', ecmaVersion: 'latest' });
  const loaders = tree.body.filter(node => node.type === 'FunctionDeclaration' && node.async
    && source.slice(node.start, node.end).includes('[login] KrSDK reload failed'));
  if (loaders.length !== 1 || loaders[0].params.length !== 1
    || loaders[0].params[0].type !== 'AssignmentPattern') {
    throw new Error('Original CN SDK reload function changed; reconcile the login reload patch before building.');
  }
  const loader = loaders[0], force = loader.params[0].left.name;
  const insertions = [];
  function visit(node) {
    if (!node || typeof node !== 'object') return;
    if (node.type === 'CallExpression' && node.callee.type === 'MemberExpression'
      && node.callee.object.type === 'MemberExpression' && node.callee.object.object.name === 'document'
      && node.callee.object.property.name === 'head' && node.callee.property.name === 'appendChild') insertions.push(node);
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(visit);
      else if (value && typeof value === 'object') visit(value);
    }
  }
  visit(loader.body);
  const insertion = insertions[0], script = insertion?.arguments[0]?.name;
  if (insertions.length !== 1 || !force || !script
    || !source.slice(loader.start, loader.end).includes(`${script}.dataset.kuroSdkRetry="true"`)) {
    throw new Error('Original CN SDK script insertion changed; reconcile the login reload patch before building.');
  }
  const cleanup = `${force}&&([...document.scripts].filter(s=>s.src===${script}.src).forEach(s=>s.remove()),document.getElementById("KrSDK")?.remove()),`;
  return source.slice(0, insertion.start) + cleanup + source.slice(insertion.start);
}

export function patchMacUpdateFeedback(source) {
  const pattern = /if\(([$\w]+)\.kind==="error"\)\{([^{}]*?)([$\w]+)\.value=([$\w]+)\("setting_version_check_failed"\);return\}/g;
  const matches = [...source.matchAll(pattern)];
  if (matches.length !== 1) throw new Error('Original update feedback changed; reconcile the Mac update message before building.');
  return source.replace(pattern, (_, error, before, target, translate) => `if(${error}.kind==="external"){${target}.value=${error}.message;return}if(${error}.kind==="error"){${before}${target}.value=${error}.message||${translate}("setting_version_check_failed");return}`);
}

export function patchMacUpdater(source) {
  const replacements = {
    checkForAppUpdate: 'async function checkForAppUpdate(options){return window.__WUWATAPPO_UPDATER__.check(options)}',
    resolveUpdaterLatestJsonUrl: 'async function resolveUpdaterLatestJsonUrl(){return "https://api.github.com/repos/kyrie25/wuwa-tappo-mac/releases?per_page=100"}',
    fetchUpdaterManifest: 'async function fetchUpdaterManifest(){return null}',
    downloadAndInstallAppUpdate: 'async function downloadAndInstallAppUpdate(){throw new Error("Use Check for Updates to install the signed Mac update or download the Mac package.")}',
  };
  const tree = parse(source, { sourceType: 'module', ecmaVersion: 'latest' });
  const targets = tree.body.filter(node => node.type === 'FunctionDeclaration' && Object.hasOwn(replacements, node.id.name));
  if (targets.length !== Object.keys(replacements).length) throw new Error('Original updater flow changed; reconcile the Mac update path before building.');
  for (const node of targets.sort((a, b) => b.start - a.start)) source = source.slice(0, node.start) + replacements[node.id.name] + source.slice(node.end);
  for (const name of ['requestPersistClicksBeforeExit', 'requestDisconnectSocketBeforeExit']) {
    if (!tree.body.some(node => node.type === 'FunctionDeclaration' && node.id.name === name)) throw new Error('Original shutdown flow changed; reconcile update persistence before building.');
  }
  return source + '\nObject.defineProperty(window,"__WUWATAPPO_UPDATE_SHUTDOWN__",{value:async()=>{await requestPersistClicksBeforeExit();await requestDisconnectSocketBeforeExit();await window.__WUWATAPPO_SESSION__.flush()}});';
}

export function patchMacAbout(source, region = 'CN') {
  const headings = [...source.matchAll(/<h2 (data-v-[a-f0-9]+)>系统配置<\/h2>/g)];
  if (headings.length !== 1) throw new Error('Original About system section changed; reconcile the Mac build information before building.');
  const original = headings[0][0], scope = headings[0][1];
  const remotes = [...source.matchAll(/t=([$\w]+)\(\(\)=>k\("about_content"\)\?String\(v\("about_content"\)\)\.trim\(\):""\)/g)];
  if (remotes.length !== 1) throw new Error('Original remote About content changed; reconcile the Mac build information before building.');
  const [remote, computed] = remotes[0];
  const info = region === 'GLOBAL'
    ? `<h2 ${scope}>Wuwa Tappo</h2><p ${scope}>Wuwa Tappo · Global service · Apple Silicon · macOS 13+</p>`
    : `<h2 ${scope}>Wuwa Tappo</h2><p ${scope}>Wuwa Tappo · CN service · Apple Silicon · macOS 13+</p>`;
  const banner = `<section class="about-section" ${scope}>${info}</section>`;
  return source
    .replace(original, `${info}<h3 ${scope}>Original Windows requirements</h3>`)
    .replace(/<h2 (data-v-[a-f0-9]+)>(?:System Requirements|Device Requirements)<\/h2>/g, `${info}<h3 ${scope}>Original Windows requirements</h3>`)
    .replace(remote, `t=${computed}(()=>{const html=k("about_content")?String(v("about_content")).trim():"";return html&&!/\\p{Script=Han}/u.test(html)?${JSON.stringify(banner)}+html.replace("系统配置","Original Windows requirements").replace("系統配備","Original Windows requirements").replace("System Requirements","Original Windows requirements").replace("Device Requirements","Original Windows requirements"):""})`);
}

export function patchGlobalAuthListener(source) {
  const bridge = 'async function onOpenUrl(e){return await listen("deep-link://new-url",t=>{e(t.payload)})}';
  const wake = 'async function onOpenUrl(e){return await listen("mac-oauth-callback-ready",()=>{getCurrent().then(t=>{if(t?.length)return e(t)}).catch(()=>console.warn("[macOS] OAuth callback could not be read"))})}';
  const current = 'try{const t=await getCurrent();t?.length&&handleRawUrls(t)}catch(t){console.warn("[overseas-auth] getCurrent failed:",t)}';
  const listener = 'try{unlisten=await onOpenUrl(t=>{handleRawUrls(t)})}catch(t){throw console.warn("[overseas-auth] onOpenUrl failed:",t),bound=!1,t}';
  if (source.split(bridge).length !== 2 || source.split(current + listener).length !== 2) throw new Error('Original GLOBAL OAuth callback binding changed; reconcile cold and warm callback delivery before building.');
  return source.replace(bridge, wake).replace(current + listener, listener + current);
}

export function patchMacDisplaySwitch(source) {
  const lookup = /async function ([$\w]+)\(([$\w]+)\)\{try\{const ([$\w]+)=await \2\.outerPosition\(\),([$\w]+)=await \2\.outerSize\(\),([$\w]+)=\3\.x\+Math\.floor\(\4\.width\/2\),([$\w]+)=\3\.y\+Math\.floor\(\4\.height\/2\);return await ([$\w]+)\(\5,\6\)\?\?await \7\(\3\.x,\3\.y\)\}catch\{return null\}\}/g;
  if ([...source.matchAll(lookup)].length !== 1) throw new Error('Original display lookup changed; reconcile macOS display switching before building.');
  return source.replace(lookup, (_, name) =>
    `async function ${name}(){try{return await window.__TAURI_INTERNALS__.invoke("get_main_display_monitor")}catch{return null}}`);
}

export function patchMacPanelAssetHost(source, assetsOrigin) {
  const tree = parse(source, { sourceType: 'module', ecmaVersion: 'latest' });
  const targets = [];
  function visit(node) {
    if (!node || typeof node !== 'object') return;
    if (node.type === 'ObjectExpression' && ['streamId', 'assetsJsonTs', 'atlasList'].every(key => node.properties.some(property => property.key?.name === key))) {
      const property = node.properties.find(property => property.key?.name === 'assetsCdnHost');
      if (property) targets.push(property.value);
    }
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(visit);
      else if (value && typeof value === 'object') visit(value);
    }
  }
  visit(tree);
  if (targets.length !== 1) throw new Error('Original panel asset snapshot changed; reconcile Gallery image loading before building.');
  const value = targets[0], host = source.slice(value.start, value.end);
  return source.slice(0, value.start) + `(${host}&&${host}!=="__local_role_assets__"?${host}:${JSON.stringify(assetsOrigin)})` + source.slice(value.end);
}

export function patchMacLayoutBarriers(source) {
  const tree = parse(source, { sourceType: 'module', ecmaVersion: 'latest' });
  const targets = [];
  function visit(node, callback) {
    if (!node || typeof node !== 'object') return;
    callback(node);
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(child => visit(child, callback));
      else if (value && typeof value === 'object') visit(value, callback);
    }
  }
  visit(tree, node => {
    if (node.type !== 'FunctionDeclaration') return;
    const content = source.slice(node.start, node.end);
    if (content.includes('[taskbar-insets] desktop state refresh failed')
      || (content.includes('[main-window-bounds] sync failed') && content.includes('syncMainWindowContentBoundsNow'))) targets.push(node);
  });
  if (targets.length !== 2) throw new Error('Original desktop layout barriers changed; reconcile macOS layout before building.');
  const frames = [];
  for (const target of targets) {
    const matches = [];
    visit(target.body, node => {
      if (node.type === 'AwaitExpression' && node.argument.type === 'NewExpression'
        && node.argument.callee.type === 'Identifier' && node.argument.callee.name === 'Promise'
        && source.slice(node.argument.start, node.argument.end).includes('requestAnimationFrame')) matches.push(node);
    });
    if (matches.length !== 1) throw new Error('Original desktop layout frame changed; reconcile macOS layout before building.');
    frames.push(matches[0]);
  }
  for (const frame of frames.sort((a, b) => b.start - a.start)) source = source.slice(0, frame.start) + 'await __wuwatappoMacLayoutBarrier()' + source.slice(frame.end);
  const helper = `async function __wuwatappoMacLayoutBarrier(){
  const nativeWindow=window.__TAURI__.window.getCurrentWindow();
  const [size,scale]=await Promise.all([nativeWindow.innerSize(),nativeWindow.scaleFactor()]);
  const root=document.documentElement;
  if(!root)throw new Error("macOS DOM layout root is unavailable");
  getComputedStyle(root).getPropertyValue("--pet-scale");
  const rootRect=root.getBoundingClientRect();
  const dockRect=document.querySelector(".pet-dock")?.getBoundingClientRect();
  const width=window.innerWidth,height=window.innerHeight;
  if(!Number.isFinite(scale)||scale<=0||!Number.isFinite(width)||!Number.isFinite(height)||width<=0||height<=0||!Number.isFinite(size.width)||!Number.isFinite(size.height)||Math.abs(width-size.width/scale)>2||Math.abs(height-size.height/scale)>2)throw new Error("macOS layout viewport does not match native window");
  for(const rect of[rootRect,dockRect])if(rect&&![rect.left,rect.top,rect.width,rect.height].every(Number.isFinite))throw new Error("macOS DOM layout geometry is invalid");
}`;
  return helper + source;
}

export function patchMacChestClock(source) {
  // WebKit excludes sleep from its performance clock. Match the four chest
  // clock roles structurally so rebuilt upstream variable names can change.
  const functions = [];
  function visit(node, callback) {
    if (!node || typeof node !== 'object') return;
    callback(node);
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(child => visit(child, callback));
      else if (value && typeof value === 'object') visit(value, callback);
    }
  }
  const text = node => source.slice(node.start, node.end);
  const fail = () => { throw new Error('Original chest clock changed; reconcile sleep-aware countdowns before building.'); };
  visit(parse(source, { sourceType: 'module', ecmaVersion: 'latest' }), node => {
    if (node.type === 'FunctionDeclaration') functions.push(node);
  });
  const one = predicate => {
    const matches = functions.filter(predicate);
    if (matches.length !== 1) fail();
    return matches[0];
  };
  const sync = one(node => node.body.body[0]?.type === 'ReturnStatement'
    && text(node).includes('Number.isFinite(') && text(node).includes('performance.now()'));
  const assignments = sync.body.body[0].argument.alternate?.expressions;
  if (assignments?.length !== 3 || assignments[0].type !== 'AssignmentExpression'
    || assignments[1].type !== 'AssignmentExpression') fail();
  const stamp = assignments[0].left.name, baseline = assignments[1].left.name;
  if (!stamp || !baseline) fail();
  const current = one(node => text(node).includes(`return ${stamp}===null?Date.now():${stamp}+(performance.now()-${baseline})`));
  const refresh = one(node => text(node).includes('[chest] cooldown refresh failed')
    && text(node).includes('performance.now()') && text(node).includes(`${current.id.name}()`));
  const tick = one(node => text(node).includes('userInfo?.left_treasure_chest')
    && text(node).includes('userInfo?.right_treasure_chest') && text(node).includes('performance.now()'));
  const restart = one(node => node.body.body[0]?.declarations?.[0]?.init?.type === 'BinaryExpression'
    && text(node.body.body[0]).includes('performance.now()+') && text(node).includes('==="left"') && text(node).includes('.value='));
  if (!text(tick).includes(`${current.id.name}()`)) fail();
  const clocks = [];
  for (const target of [sync, current, refresh, tick, restart]) {
    const calls = [];
    visit(target.body, node => {
      if (node.type === 'CallExpression' && node.arguments.length === 0
        && node.callee.type === 'MemberExpression' && node.callee.object.name === 'performance'
        && node.callee.property.name === 'now') calls.push(node);
    });
    if (calls.length !== 1) fail();
    clocks.push(calls[0]);
  }
  for (const clock of clocks.sort((a, b) => b.start - a.start)) source = source.slice(0, clock.start) + 'Date.now()' + source.slice(clock.end);
  return source;
}

const PNG_SIGNATURE = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]);
const CRC32_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i += 1) {
    let c = i;
    for (let k = 0; k < 8; k += 1) c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    table[i] = c >>> 0;
  }
  return table;
})();

function crc32(buffer) {
  let crc = 0xffffffff;
  for (let i = 0; i < buffer.length; i += 1) crc = CRC32_TABLE[(crc ^ buffer[i]) & 0xff] ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const typeBytes = Buffer.from(type, 'ascii');
  const length = Buffer.alloc(4);
  length.writeUInt32BE(data.length, 0);
  const crcBuffer = Buffer.alloc(4);
  crcBuffer.writeUInt32BE(crc32(Buffer.concat([typeBytes, data])), 0);
  return Buffer.concat([length, typeBytes, data, crcBuffer]);
}

function paethPredictor(a, b, c) {
  const p = a + b - c;
  const pa = Math.abs(p - a), pb = Math.abs(p - b), pc = Math.abs(p - c);
  return pa <= pb && pa <= pc ? a : pb <= pc ? b : c;
}

export function bakeDarkOutlineMaskPng(pngDataUrl, matrixValues) {
  const prefix = 'data:image/png;base64,';
  if (typeof pngDataUrl !== 'string' || !pngDataUrl.startsWith(prefix)) {
    throw new Error('Expected base64 PNG data URL for countdown outline mask.');
  }
  if (!Array.isArray(matrixValues) || matrixValues.length !== 20 || !matrixValues.every(Number.isFinite)) {
    throw new Error('Expected 20 numeric feColorMatrix values for countdown outline mask.');
  }
  const raw = Buffer.from(pngDataUrl.slice(prefix.length), 'base64');
  if (raw.length < 33 || !raw.subarray(0, 8).equals(PNG_SIGNATURE)) {
    throw new Error('Invalid PNG signature in countdown bubble asset.');
  }
  let width = 0, height = 0, bitDepth = 0, colorType = -1, interlace = 0;
  const idat = [];
  let offset = 8;
  while (offset + 12 <= raw.length) {
    const length = raw.readUInt32BE(offset);
    const type = raw.subarray(offset + 4, offset + 8).toString('ascii');
    const body = raw.subarray(offset + 8, offset + 8 + length);
    offset += 12 + length;
    if (type === 'IHDR') {
      width = body.readUInt32BE(0);
      height = body.readUInt32BE(4);
      bitDepth = body[8];
      colorType = body[9];
      interlace = body[12];
    } else if (type === 'IDAT') {
      idat.push(body);
    } else if (type === 'IEND') {
      break;
    }
  }
  if (!width || !height || bitDepth !== 8 || colorType !== 6 || interlace !== 0 || idat.length === 0) {
    throw new Error('Unsupported PNG format for countdown bubble mask.');
  }
  const inflated = inflateSync(Buffer.concat(idat));
  const stride = width * 4;
  if (inflated.length !== height * (stride + 1)) {
    throw new Error('Unexpected inflated PNG buffer size for countdown bubble mask.');
  }
  const rgba = new Uint8Array(height * stride);
  for (let y = 0; y < height; y += 1) {
    const filter = inflated[y * (stride + 1)];
    const srcRow = y * (stride + 1) + 1;
    const dstRow = y * stride;
    for (let x = 0; x < stride; x += 1) {
      const value = inflated[srcRow + x];
      const left = x >= 4 ? rgba[dstRow + x - 4] : 0;
      const up = y > 0 ? rgba[dstRow - stride + x] : 0;
      const upLeft = x >= 4 && y > 0 ? rgba[dstRow - stride + x - 4] : 0;
      let recon;
      if (filter === 0) recon = value;
      else if (filter === 1) recon = (value + left) & 0xff;
      else if (filter === 2) recon = (value + up) & 0xff;
      else if (filter === 3) recon = (value + ((left + up) >> 1)) & 0xff;
      else if (filter === 4) recon = (value + paethPredictor(left, up, upLeft)) & 0xff;
      else throw new Error(`Unsupported PNG scanline filter ${filter}.`);
      rgba[dstRow + x] = recon;
    }
  }
  const [mR, mG, mB, mA, mO] = matrixValues.slice(15, 20);
  const outScanlines = Buffer.alloc(height * (stride + 1));
  for (let y = 0; y < height; y += 1) {
    outScanlines[y * (stride + 1)] = 0;
    const srcRow = y * stride;
    const dstRow = y * (stride + 1) + 1;
    for (let x = 0; x < width; x += 1) {
      const i = srcRow + x * 4;
      const o = dstRow + x * 4;
      const a = rgba[i + 3] / 255;
      if (a <= 0) continue;
      const r = rgba[i] / 255, g = rgba[i + 1] / 255, b = rgba[i + 2] / 255;
      const matrixAlpha = Math.max(0, Math.min(1, mR * r + mG * g + mB * b + mA * a + mO));
      const finalAlpha = Math.round(matrixAlpha * a * 255);
      if (finalAlpha > 0) {
        outScanlines[o] = 255;
        outScanlines[o + 1] = 255;
        outScanlines[o + 2] = 255;
        outScanlines[o + 3] = finalAlpha;
      }
    }
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8;
  ihdr[9] = 6;
  const encoded = Buffer.concat([
    PNG_SIGNATURE,
    pngChunk('IHDR', ihdr),
    pngChunk('IDAT', deflateSync(outScanlines, { level: 9 })),
    pngChunk('IEND', Buffer.alloc(0)),
  ]);
  return prefix + encoded.toString('base64');
}

export function patchMacCountdownBubble(source) {
  const fail = () => { throw new Error('Original countdown bubble SVG filter changed; reconcile macOS GPU mask optimization before building.'); };
  const tree = parse(source, { sourceType: 'module', ecmaVersion: 'latest' });
  const text = node => source.slice(node.start, node.end);
  function visit(node, callback) {
    if (!node || typeof node !== 'object') return;
    callback(node);
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(child => visit(child, callback));
      else if (value && typeof value === 'object') visit(value, callback);
    }
  }
  const components = [];
  visit(tree, node => {
    if (node.type === 'ObjectExpression' && node.properties.some(prop => prop.key?.name === '__name' && prop.value?.type === 'Literal' && prop.value.value === 'RewardCountdownBubble')) {
      components.push(node);
    }
  });
  if (components.length !== 1) fail();
  const component = components[0];
  const defsCalls = [];
  visit(component, node => {
    if (node.type === 'CallExpression' && node.arguments.length >= 3
      && node.arguments[0]?.type === 'Literal' && node.arguments[0].value === 'defs'
      && node.arguments[2]?.type === 'ArrayExpression' && node.arguments[2].elements.length === 2) {
      defsCalls.push(node);
    }
  });
  if (defsCalls.length !== 1) fail();
  const [filterNode, maskNode] = defsCalls[0].arguments[2].elements;
  if (!filterNode || !maskNode || !text(filterNode).includes('"filter"') || !text(filterNode).includes('"feColorMatrix"')
    || !text(filterNode).includes('"feComposite"') || !text(maskNode).includes('"mask"')) fail();
  const matrixCalls = [];
  visit(filterNode, node => {
    if (node.type === 'CallExpression' && node.arguments[0]?.type === 'Literal' && node.arguments[0].value === 'feColorMatrix'
      && node.arguments[1]?.type === 'ObjectExpression') matrixCalls.push(node);
  });
  if (matrixCalls.length !== 1) fail();
  const valuesProp = matrixCalls[0].arguments[1].properties.find(prop => prop.key?.name === 'values');
  const rawMatrix = valuesProp?.value?.type === 'TemplateLiteral' && valuesProp.value.quasis.length === 1
    ? valuesProp.value.quasis[0].value.cooked
    : valuesProp?.value?.type === 'Literal' ? valuesProp.value.value : null;
  if (typeof rawMatrix !== 'string') fail();
  const matrixValues = rawMatrix.trim().split(/\s+/).map(Number);
  if (matrixValues.length !== 20 || !matrixValues.every(Number.isFinite)) fail();
  const maskImages = [];
  visit(maskNode, node => {
    if (node.type === 'CallExpression' && node.arguments[0]?.type === 'Literal' && node.arguments[0].value === 'image'
      && node.arguments[1]?.type === 'ObjectExpression') maskImages.push(node);
  });
  if (maskImages.length !== 1) fail();
  const maskImage = maskImages[0];
  const hrefProp = maskImage.arguments[1].properties.find(prop => prop.key?.name === 'href');
  const filterProp = maskImage.arguments[1].properties.find(prop => prop.key?.name === 'filter');
  if (!hrefProp || !filterProp) fail();
  const imgVar = hrefProp.value.type === 'CallExpression' && hrefProp.value.arguments.length === 1 && hrefProp.value.arguments[0].type === 'Identifier'
    ? hrefProp.value.arguments[0].name
    : hrefProp.value.type === 'Identifier' ? hrefProp.value.name : null;
  if (!imgVar) fail();
  const imgLiterals = [];
  visit(tree, node => {
    if (node.type === 'VariableDeclarator' && node.id?.type === 'Identifier' && node.id.name === imgVar
      && node.init?.type === 'Literal' && typeof node.init.value === 'string' && node.init.value.startsWith('data:image/png;base64,')) {
      imgLiterals.push(node.init.value);
    }
  });
  if (imgLiterals.length !== 1) fail();
  const bakedMaskUrl = bakeDarkOutlineMaskPng(imgLiterals[0], matrixValues);
  const keptProps = maskImage.arguments[1].properties
    .filter(prop => prop !== hrefProp && prop !== filterProp)
    .map(prop => text(prop));
  keptProps.push(`href:${JSON.stringify(bakedMaskUrl)}`);
  const staticMaskImage = `${text(maskImage.callee)}("image",{${keptProps.join(',')}})`;
  const updatedMask = text(maskNode).slice(0, maskImage.start - maskNode.start)
    + staticMaskImage
    + text(maskNode).slice(maskImage.end - maskNode.start);
  const defsArray = defsCalls[0].arguments[2];
  return source.slice(0, defsArray.start) + `[${updatedMask}]` + source.slice(defsArray.end);
}

export const MAC_LOCAL_FONTS = Object.freeze({
  '975MaruSC': '975MaruSC-Medium',
  '975MaruSC-Bold': '975MaruSC-Bold',
  'SourceHanSansCN-Medium': 'SourceHanSansCN-Medium',
  'SourceHanSansCN-Bold': 'SourceHanSansCN-Bold',
  'GenSenRounded-M': 'GenSenRoundedTW-M',
  'GenSenRounded-B': 'GenSenRoundedTW-B',
  'GenSenRoundedJP-M': 'GenSenRounded2JP-M',
  'GenSenRoundedJP-B': 'GenSenRounded2JP-B',
  'Prompt-Medium': 'Prompt-Medium',
  'Prompt-Bold': 'Prompt-Bold',
  'NanumGothic-Bold': 'NanumGothicBold',
  'NanumGothic-ExtraBold': 'NanumGothicExtraBold',
});

export function patchMacFontFaces(source) {
  const seen = new Set();
  const patched = source.replace(/@font-face\{([^}]+)\}/g, (_, body) => {
    const familyMatch = body.match(/font-family:\s*(?:"([^"]+)"|'([^']+)'|([^;]+))/);
    const family = (familyMatch?.[1] ?? familyMatch?.[2] ?? familyMatch?.[3] ?? '').trim();
    if (!Object.hasOwn(MAC_LOCAL_FONTS, family) || seen.has(family)) {
      throw new Error(`Unexpected or duplicate @font-face family "${family}"; reconcile macOS CoreText font registration before building.`);
    }
    const srcPattern = /src:url\(\.\/[^)]+\.woff2\)\s*format\(["']woff2["']\)/;
    if (!srcPattern.test(body)) {
      throw new Error(`Original @font-face source for "${family}" changed; reconcile macOS CoreText font registration before building.`);
    }
    seen.add(family);
    const postScriptName = MAC_LOCAL_FONTS[family];
    return `@font-face{${body.replace(srcPattern, `src:local(${JSON.stringify(postScriptName)})`)}}`;
  });
  const expected = Object.keys(MAC_LOCAL_FONTS).length;
  if (seen.size !== expected || patched.includes('.woff2')) {
    throw new Error(`Expected ${expected} bundled @font-face rules with zero remaining .woff2 URLs, found ${seen.size}; reconcile macOS CoreText font registration before building.`);
  }
  return patched;
}

export function patchMacCountdownCss(source) {
  const progressRule = '.reward-countdown .reward-countdown__progress{position:absolute;inset:0;filter:drop-shadow(0 0 1px #fed291) drop-shadow(0 0 1px rgba(254,210,145,.85))}';
  const barRule = '.reward-countdown .reward-countdown__bar{stroke-dasharray:calc(var(--progress) * 100) 100;transition:stroke-dasharray .9s linear}';
  if (source.split(progressRule).length !== 2 || source.split(barRule).length !== 2) {
    throw new Error('Original countdown bubble CSS changed; reconcile macOS GPU countdown styles before building.');
  }
  return source
    .replace(progressRule, '.reward-countdown .reward-countdown__progress{position:absolute;inset:0}')
    .replace(barRule, '.reward-countdown .reward-countdown__bar{stroke-dasharray:calc(var(--progress) * 100) 100}');
}

export function patchMacEmotionMenuLoop(source) {
  const fail = () => { throw new Error('Original EmotionMenu animation loop changed; reconcile idle rAF gating before building.'); };
  const tree = parse(source, { sourceType: 'module', ecmaVersion: 'latest' });
  const text = node => source.slice(node.start, node.end);
  function visit(node, callback) {
    if (!node || typeof node !== 'object') return;
    callback(node);
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(child => visit(child, callback));
      else if (value && typeof value === 'object') visit(value, callback);
    }
  }
  const components = [];
  visit(tree, node => {
    if (node.type === 'ObjectExpression' && node.properties.some(prop => prop.key?.name === '__name' && prop.value?.type === 'Literal' && prop.value.value === 'EmotionMenu')) {
      components.push(node);
    }
  });
  if (components.length !== 1) fail();
  const setupProp = components[0].properties.find(prop => prop.key?.name === 'setup');
  if (!setupProp?.value?.body?.body) fail();
  const body = setupProp.value.body.body;
  const fns = body.filter(node => node.type === 'FunctionDeclaration');
  const oneFn = pred => {
    const matches = fns.filter(pred);
    if (matches.length !== 1) fail();
    return matches[0];
  };
  const stepFn = oneFn(fn => text(fn).includes('requestAnimationFrame(') && fn.body.body.some(st => st.type === 'ForOfStatement'));
  const pressFn = oneFn(fn => text(fn).includes('.held=!0') && text(fn).includes('.targetX=.86'));
  const releaseFn = oneFn(fn => text(fn).includes('.held=!1') && text(fn).includes('.releaseTimer=setTimeout'));
  const stepParam = stepFn.params[0]?.name;
  const stepName = stepFn.id?.name;
  const loopStmt = stepFn.body.body.find(st => st.type === 'ForOfStatement');
  const mapVar = loopStmt?.right?.type === 'Identifier' ? loopStmt.right.name : null;
  const stepSrc = text(stepFn);
  const dtMatch = stepSrc.match(/const ([$\w]+)=Math\.min\(\(([$\w]+)-([$\w]+)\)\/1e3,\.028\);\3=\2;/);
  const rafMatch = stepSrc.match(/([$\w]+)=requestAnimationFrame\(([$\w]+)\)/);
  const applyMatch = text(loopStmt).match(/,([$\w]+)\(([$\w]+),([$\w]+)\);?$/);
  if (!stepParam || !stepName || !mapVar || !dtMatch || !rafMatch || rafMatch[2] !== stepName || !applyMatch) fail();
  const [, dtVar, , timeVar] = dtMatch;
  const rafVar = rafMatch[1];
  const [, applyFn, keyVar, springVar] = applyMatch;
  const mountCalls = [];
  visit(setupProp.value.body, node => {
    if (node.type === 'CallExpression' && node.arguments.length === 1 && node.arguments[0].type === 'ArrowFunctionExpression'
      && text(node.arguments[0]).includes(`${rafVar}=requestAnimationFrame(${stepName})`)
      && text(node.arguments[0]).includes('window.addEventListener("resize"')) {
      mountCalls.push(node.arguments[0]);
    }
  });
  if (mountCalls.length !== 1) fail();
  const mountFn = mountCalls[0];
  const mountAnchor = `${timeVar}=performance.now(),${rafVar}=requestAnimationFrame(${stepName}),`;
  if (text(mountFn).split(mountAnchor).length !== 2) fail();
  const pressSrc = text(pressFn);
  if (!pressSrc.endsWith('}')) fail();
  const newPressSrc = pressSrc.slice(0, -1) + ',__wuwatappoWakeSprings()}';
  const releaseSrc = text(releaseFn);
  const timerAnchor = '.returnTimer=0},115),';
  const heldResetAnchor = '.targetR=0;return}';
  if (releaseSrc.split(timerAnchor).length !== 2 || releaseSrc.split(heldResetAnchor).length !== 2) fail();
  const newReleaseSrc = releaseSrc
    .replace(heldResetAnchor, '.targetR=0,__wuwatappoWakeSprings();return}')
    .replace(timerAnchor, '.returnTimer=0,__wuwatappoWakeSprings()},115),__wuwatappoWakeSprings(),')
    .replace(/\}$/, ',__wuwatappoWakeSprings()}');
  const springStepMatch = text(loopStmt).match(/^for\(const\[[$\w]+,[$\w]+\]of [$\w]+\)(.*),[$\w]+\([$\w]+,[$\w]+\);?$/);
  if (!springStepMatch) fail();
  const springUpdates = springStepMatch[1];
  const newStepSrc = `function __wuwatappoWakeSprings(){if(!${rafVar}){${timeVar}=performance.now();${rafVar}=requestAnimationFrame(${stepName})}}`
    + `function ${stepName}(${stepParam}){const ${dtVar}=Math.min((${stepParam}-${timeVar})/1e3,.028);${timeVar}=${stepParam};let __active=!1;`
    + `for(const[${keyVar},${springVar}]of ${mapVar}){${springUpdates};`
    + `if(${springVar}.held||${springVar}.releaseTimer||${springVar}.returnTimer||Math.abs(${springVar}.x-${springVar}.targetX)>5e-4||Math.abs(${springVar}.y-${springVar}.targetY)>5e-4||Math.abs(${springVar}.r-${springVar}.targetR)>5e-4||Math.abs(${springVar}.vx)>5e-3||Math.abs(${springVar}.vy)>5e-3||Math.abs(${springVar}.vr)>5e-3){__active=!0}`
    + `else{${springVar}.x=${springVar}.targetX;${springVar}.y=${springVar}.targetY;${springVar}.r=${springVar}.targetR;${springVar}.vx=0;${springVar}.vy=0;${springVar}.vr=0}`
    + `${applyFn}(${keyVar},${springVar})}`
    + `${rafVar}=__active?requestAnimationFrame(${stepName}):0}`;
  const edits = [
    { start: pressFn.start, end: pressFn.end, replacement: newPressSrc },
    { start: releaseFn.start, end: releaseFn.end, replacement: newReleaseSrc },
    { start: stepFn.start, end: stepFn.end, replacement: newStepSrc },
    { start: mountFn.start, end: mountFn.end, replacement: text(mountFn).replace(mountAnchor, '') },
  ];
  for (const edit of edits.sort((a, b) => b.start - a.start)) {
    source = source.slice(0, edit.start) + edit.replacement + source.slice(edit.end);
  }
  return source;
}

import { deflateSync, inflateSync } from 'node:zlib';
import { parse } from 'acorn';
