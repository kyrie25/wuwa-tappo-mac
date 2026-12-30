(() => {
  let pending;
  let dialog;
  let displayedVersion;
  let installing = false;
  const markdown = window.markdownit({ html: false });
  const invoke = (command, args = {}) => window.__TAURI_INTERNALS__.invoke(command, args);
  const field = name => dialog.querySelector(`[data-update="${name}"]`);
  const message = error => typeof error === 'string' ? error : error?.message || 'Could not check for updates. Try again.';

  function show() {
    if (!dialog) {
      dialog = document.createElement('dialog');
      dialog.id = 'wuwatappo-mac-update';
      dialog.className = 'locale-en';
      dialog.setAttribute('aria-labelledby', 'wuwatappo-update-title');
      dialog.innerHTML = `<style>
        #wuwatappo-mac-update{box-sizing:border-box;width:min(520px,calc(100vw - 48px));max-height:calc(100vh - 48px);overflow:auto;border:3px solid #995e3f;border-radius:48px;padding:28px 32px 32px;background:#fef1d9 var(--mac-update-background,none) center/cover no-repeat;color:#8e5e43;font:14px/1.6 var(--font-main,inherit);box-shadow:0 8px 32px #5c403033}
        #wuwatappo-mac-update::backdrop{background:#00000059}#wuwatappo-mac-update h2{font-family:var(--font-bold,inherit);font-size:24px;line-height:1.3;margin:0 0 12px}#wuwatappo-mac-update p{margin:12px 0;overflow-wrap:anywhere}
        #wuwatappo-mac-update [data-update="installed"]{color:#8e7b6a}#wuwatappo-mac-update [data-update="status"]{font-weight:700}#wuwatappo-mac-update [data-update="instructions"],#wuwatappo-mac-update [data-update="asset"]{font-size:13px;color:#8e7b6a}
        #wuwatappo-mac-update [data-update="notes"]{overflow-wrap:anywhere;color:#5c4030;max-height:160px;overflow:auto;background:#fef6dd;border:2px solid #ebce9b;padding:12px 14px;border-radius:18px;margin:16px 0}
        #wuwatappo-mac-update [data-update="notes"] :first-child{margin-top:0}#wuwatappo-mac-update [data-update="notes"] :last-child{margin-bottom:0}#wuwatappo-mac-update [data-update="notes"] :is(h1,h2,h3,h4,h5,h6){font-family:var(--font-bold,inherit);font-size:16px;line-height:1.4;margin:16px 0 8px}
        #wuwatappo-mac-update [data-update="notes"] :is(ul,ol){padding-left:22px;margin:8px 0}#wuwatappo-mac-update [data-update="notes"] li{margin:6px 0}#wuwatappo-mac-update [data-update="notes"] a{color:#995e3f;text-decoration:underline}#wuwatappo-mac-update [data-update="notes"] pre{white-space:pre-wrap;font-size:12px}#wuwatappo-mac-update [data-update="notes"] code{background:#ebce9b55;border-radius:4px;padding:1px 4px}#wuwatappo-mac-update [data-update="notes"] blockquote{margin:8px 0;padding-left:12px;border-left:3px solid #ebce9b}#wuwatappo-mac-update [data-update="notes"] table{display:block;overflow:auto;border-collapse:collapse}#wuwatappo-mac-update [data-update="notes"] :is(td,th){border:1px solid #ebce9b;padding:4px 8px}#wuwatappo-mac-update [data-update="notes"] img{max-width:100%;height:auto}
        #wuwatappo-mac-update footer{display:flex;flex-wrap:wrap;gap:12px;justify-content:center;margin-top:24px}#wuwatappo-mac-update button{box-sizing:border-box;flex:1 1 160px;min-height:44px;padding:6px 16px;border:2px solid #ebce9b;border-radius:22px;background:#ffe0a9;color:#8e5e43;box-shadow:0 2px #ebce9b;font:700 16px/1.4 var(--font-bold,inherit);cursor:pointer}
        #wuwatappo-mac-update button[data-update="install"],#wuwatappo-mac-update button[data-update="download"],#wuwatappo-mac-update button[data-update="retry"]{background:#c88865;color:#fdf9ed;border-color:#995e3f;box-shadow:0 2px #995e3f}#wuwatappo-mac-update button:focus-visible{outline:3px solid #8e5e43;outline-offset:3px}#wuwatappo-mac-update button:active{transform:translateY(2px);box-shadow:none}#wuwatappo-mac-update button:disabled{opacity:.5;cursor:wait}
        #wuwatappo-mac-update::-webkit-scrollbar,#wuwatappo-mac-update [data-update="notes"]::-webkit-scrollbar{width:4px;background:#eed4b8;border-radius:4px}#wuwatappo-mac-update::-webkit-scrollbar-thumb,#wuwatappo-mac-update [data-update="notes"]::-webkit-scrollbar-thumb{background:#ffdca8;border-radius:4px}
        @media(max-width:420px){#wuwatappo-mac-update{width:calc(100vw - 24px);max-height:calc(100vh - 24px);padding:24px;border-radius:32px}#wuwatappo-mac-update h2{font-size:22px}}
      </style><h2 id="wuwatappo-update-title" data-update="title">Check for Updates</h2>
      <p data-update="installed"></p><p data-update="status" role="status" aria-live="polite"></p>
      <section data-update="notes" aria-label="Release notes" hidden></section>
      <p data-update="instructions" hidden>Download the package, quit this app normally, then replace the same regional app in Applications. Your settings, counters and remembered login are preserved.</p>
      <p data-update="asset" hidden></p>
      <footer><button data-update="retry" hidden>Try Again</button><button data-update="release" hidden>Release Notes</button><button data-update="install" hidden>Update and Restart</button><button data-update="download" hidden>Download</button><button data-update="close">Close</button></footer>`;
      document.body.append(dialog);
      field('close').onclick = () => { if (!installing) dialog.close(); };
      dialog.addEventListener('cancel', event => { if (installing) event.preventDefault(); });
      field('install').onclick = async () => {
        if (installing) return;
        installing = true;
        let unlisten;
        for (const name of ['install', 'download', 'release', 'close', 'retry']) field(name).disabled = true;
        field('title').textContent = 'Downloading Update';
        field('status').textContent = 'Downloading and verifying the signed update…';
        try {
          unlisten = await window.__TAURI__.event.listen('mac-update-progress', ({ payload }) => {
            if (payload.version === displayedVersion) field('status').textContent = `Downloading update… ${Math.floor(payload.downloaded / payload.total * 100)}%`;
          });
          await invoke('download_mac_update', { version: displayedVersion });
          field('title').textContent = 'Installing Update';
          field('status').textContent = 'Saving your counters and session, then installing and restarting…';
          await window.__WUWATAPPO_UPDATE_SHUTDOWN__();
          await invoke('install_mac_update', { version: displayedVersion });
        } catch (error) {
          field('title').textContent = 'Could Not Install Update';
          field('status').textContent = message(error);
          field('retry').hidden = false;
        } finally {
          unlisten?.();
          installing = false;
          for (const name of ['install', 'download', 'release', 'close', 'retry']) field(name).disabled = false;
        }
      };
      field('retry').onclick = () => check({ interactive: true });
      field('notes').onclick = async event => {
        const link = event.target.closest('a');
        if (!link) return;
        event.preventDefault();
        try { await invoke('plugin:opener|open_url', { url: link.href }); }
        catch (error) { field('status').textContent = message(error); }
      };
      for (const [name, action] of [['release', 'notes'], ['download', 'download']]) {
        field(name).onclick = async () => {
          field(name).disabled = true;
          try {
            await invoke('open_mac_update', { action, version: displayedVersion });
            field('status').textContent = action === 'download' ? 'Download opened in your browser. Quit this app before replacing it.' : 'Release notes opened in your browser.';
          } catch (error) { field('status').textContent = message(error); field('retry').hidden = false; }
          finally { field(name).disabled = false; }
        };
      }
    }
    if (installing) return;
    displayedVersion = undefined;
    for (const name of ['retry', 'release', 'download', 'install', 'notes', 'instructions', 'asset']) field(name).hidden = true;
    field('title').textContent = 'Checking for Updates';
    field('status').textContent = 'Checking for updates…';
    if (!dialog.open) dialog.showModal();
  }

  function render(info) {
    field('installed').textContent = info.currentVersion
      ? `Installed: v${info.currentVersion}` : `Development build · official resources v${info.resourceVersion}`;
    if (info.status === 'upToDate') {
      field('title').textContent = 'You’re Up to Date';
      field('status').textContent = 'Wuwa Tappo is up to date.';
    } else if (info.status === 'noRelease') {
      field('title').textContent = 'No Published Mac Release';
      field('status').textContent = 'No stable release is available yet. Try again later.';
    } else {
      field('title').textContent = info.status === 'development' ? 'Latest Published Release' : 'Update Available';
      field('status').textContent = info.status === 'development'
        ? `Latest release: v${info.release.version}. This development build has no release identity to compare.`
        : `Available: v${info.release.version}`;
      displayedVersion = info.release.version;
      field('install').hidden = !info.release.canInstall;
      field('instructions').textContent = info.release.canInstall
        ? 'Update and Restart downloads and verifies this regional app, saves your counters and session, then installs and relaunches it. macOS may ask for administrator approval. Your settings, counters and remembered login are preserved.'
        : 'Download the package, quit this app normally, then replace the same regional app in Applications. This release or development build supports manual installation. Your settings, counters and remembered login are preserved.';
      field('notes').innerHTML = markdown.render(info.release.notes);
      field('asset').textContent = info.release.assetName;
      field('download').textContent = info.release.assetName.endsWith('.dmg') ? 'Download DMG' : 'Download ZIP';
      for (const name of ['release', 'download', 'notes', 'instructions', 'asset']) field(name).hidden = false;
    }
  }

  async function check({ interactive = false } = {}) {
    if (installing) return { kind: 'external', message: 'An update is already being installed.' };
    if (interactive) show();
    const request = pending ??= Promise.resolve().then(() => invoke('check_app_update'));
    try {
      const identity = Promise.resolve().then(() => invoke('get_mac_build_info')).then(build => {
        if (interactive) field('installed').textContent = build.forkVersion
          ? `Installed: v${build.forkVersion}` : `Development build · official resources v${build.resourceVersion}`;
      });
      const [info] = await Promise.all([request, identity]);
      const latest = info.status === 'available' ? info.release?.version ?? null : null;
      Promise.resolve(invoke('set_latest_app_version', { version: latest })).catch(() => {});
      if (interactive) render(info);
      if (info.status === 'upToDate') return { kind: 'none', currentVersion: info.currentVersion };
      return { kind: 'external', message: info.release ? `Latest release: v${info.release.version}. Open the update dialog to install or download it.` : 'No published Mac release is available.' };
    } catch (error) {
      const text = message(error);
      if (interactive) {
        field('title').textContent = 'Could Not Check for Updates';
        field('status').textContent = text;
        field('retry').hidden = false;
      }
      return { kind: 'error', message: text };
    } finally { if (pending === request) pending = undefined; }
  }

  Object.defineProperty(window, '__WUWATAPPO_UPDATER__', { value: Object.freeze({ check }) });
})();
