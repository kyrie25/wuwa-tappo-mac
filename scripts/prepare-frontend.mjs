import { cp, mkdir, readdir, readFile, rm, writeFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import path from 'node:path';
import { getRegionProfile } from './regions.mjs';
import { patchEnglishFrontend } from './english-frontend.mjs';
import { patchMacDisplaySwitch, patchSessionBarriers, patchLoginReady, patchDomesticSdkUrls, patchMacUpdateFeedback, patchMacUpdater, patchMacAbout, patchDomesticLoginReload, patchGlobalAuthListener, patchMacLayoutBarriers, patchMacChestClock, patchMacPanelAssetHost, patchMacCountdownBubble, patchMacCountdownCss, patchMacEmotionMenuLoop } from './patch-frontend.mjs';

const root = fileURLToPath(new URL('../', import.meta.url));
const profile = getRegionProfile();
const source = path.join(root, profile.frontendDir);
const output = path.join(root, profile.preparedDir);
const index = await readFile(path.join(source, 'index.html'), 'utf8');
const entry = index.match(/src="\.\/([^\"]+\.js)"/)?.[1];
if (!entry) throw new Error('Original frontend entry module not found.');
const assetNames = await readdir(path.join(source, 'assets'));
const files = new Map(await Promise.all(assetNames
  .filter(name => name.endsWith('.js'))
  .map(async name => [`assets/${name}`, await readFile(path.join(source, 'assets', name), 'utf8')])));
const cssFiles = new Map(await Promise.all(assetNames
  .filter(name => name.endsWith('.css'))
  .map(async name => [`assets/${name}`, await readFile(path.join(source, 'assets', name), 'utf8')])));
const updateBackgrounds = assetNames.filter(name => /^update-bg-[\w-]+\.jpg$/.test(name));
if (updateBackgrounds.length !== 1) throw new Error('Expected one original update dialog background. Reconcile the upstream version before building.');
const original = files.get(entry);
if (!original?.includes(`const APP_REGION="${profile.region}"`)) throw new Error(`Expected official ${profile.region} frontend.`);
let main = patchMacUpdater(original);
main = profile.region === 'CN' ? patchDomesticSdkUrls(main) : patchGlobalAuthListener(main);
files.set(entry, patchSessionBarriers(main, profile.id === 'cn' ? 1 : 2));

function patchOne(description, matches, patch, collection = files) {
  const selected = [...collection].filter(([name, content]) => matches(name, content));
  if (selected.length !== 1) throw new Error(`Expected one original ${description}, found ${selected.length}. Reconcile the upstream version before building.`);
  const [name, content] = selected[0];
  collection.set(name, patch(content));
}

patchOne('modal event bridge', name => /\/modalBridge-[^/]+\.js$/.test(name), patchLoginReady);
patchOne('update feedback view', (_, content) => /\.value=[$\w]+\("setting_version_check_failed"\)/.test(content), patchMacUpdateFeedback);
patchOne('About view', (_, content) => /t=[$\w]+\(\(\)=>k\("about_content"\)/.test(content), content => patchMacAbout(content, profile.region));
patchOne('display switch view', name => /\/switchDisplayMonitor-[\w-]+\.js$/.test(name), patchMacDisplaySwitch);
patchOne('main layout view', (_, content) => content.includes('[main] window layout during open failed'), content => patchMacEmotionMenuLoop(patchMacCountdownBubble(patchMacPanelAssetHost(patchMacChestClock(patchMacLayoutBarriers(content)), profile.assetsOrigin))));
patchOne('countdown bubble styles', (_, content) => content.includes('.reward-countdown .reward-countdown__progress{'), patchMacCountdownCss, cssFiles);
if (profile.region === 'CN') patchOne('domestic SDK loader', (name, content) => name !== entry && /\.dataset\.kuroSdkRetry="true"/.test(content), patchDomesticLoginReload);

await rm(output, { recursive: true, force: true });
await mkdir(output, { recursive: true });
await cp(source, output, { recursive: true });
await writeFile(path.join(output, 'index.html'), index.replace(/<html lang="[^"]*">/, '<html lang="en">')
  .replace('</head>', `<style>:root{--mac-update-background:url('./assets/${updateBackgrounds[0]}')}.btn-check-update{white-space:nowrap}</style></head>`));
const bootstrap = await readFile(path.join(root, 'scripts/bootstrap.html'), 'utf8');
await writeFile(path.join(output, 'bootstrap.html'), bootstrap
  .replace('<p id="region">CN service</p>', `<p id="region">${profile.label} service</p>`));
for (const [name, content] of files) await writeFile(path.join(output, name), patchEnglishFrontend(content));
for (const [name, content] of cssFiles) await writeFile(path.join(output, name), content);
console.log(`Prepared official ${profile.region} frontend at ${output}`);
