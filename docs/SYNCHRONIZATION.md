# Official resource synchronization

Resource synchronization checks the official Kuro CN and Global distributions. Repository links, Mac releases and workflow reports belong to [kyrie25/wuwa-tappo-mac](https://github.com/kyrie25/wuwa-tappo-mac). Kuro's service and asset domains remain regional official endpoints.

## October 30, 2026 failure

Both regional synchronization jobs failed while extracting official **1.0.3** because the extractor requested a file named `WuwaTappo.exe`. The new NSIS archive exposes its application payload as an unresolved NSIS variable, `$_21_`, so 7-Zip finished without producing the requested file. Reading it then failed with `ENOENT`.

The extractor now lists the embedded archive, examines candidate executables in memory and requires exactly one valid embedded Tauri frontend. It accepts the old filename and the new NSIS variable name. It never executes the Windows installer. Installer hash/size checks, static import validation and compatibility checks remain in place. Regression tests cover old, renamed, missing and ambiguous payloads. Real Global 1.0.3 extraction was also verified locally.

## Official 1.0.3 compatibility

Both regions now pin official **1.0.3**, with fresh installer SHA-256 hashes and sizes from the official hosts. The compatibility review identified these additions:

| Contract | Additions |
| --- | --- |
| Native commands | `get_app_shortcuts`, `set_app_shortcuts`, `set_shortcut_capture` |
| Events | `app-shortcut`, `app-shortcuts-changed`, `tray-toggle-game-mode` |

The Mac backend implements persistent global shortcut bindings through native hotkey registration. Defaults are F7 for Game Mode, F8 for switching screens and F9 for pet visibility. Recording a replacement temporarily unregisters shortcuts; blur/cancel or closing the recording window restores them. Duplicate bindings are rejected, and an occupied shortcut or failed save preserves the prior configuration. CN and Global keep separate shortcut files. Cmd and Option labels replace Windows modifier labels in the prepared interface.

The native Game Mode menu follows the frontend's current state. The existing desktop safe-area response supplies macOS fullscreen state for the new automatic Game Mode setting. Business API endpoints and regional authentication flows are unchanged.

Frontend preparation now handles the 1.0.3 Settings translator alias and CN's single remaining invoke wrapper. The accepted native and network contract snapshots describe the reviewed, unmodified 1.0.3 bundles; English and Mac adaptations are applied afterward. Login reload, protected Global callbacks, updater feedback and occluded-window layout safeguards remain covered by tests.

## Official 1.0.4 compatibility

Both regional locks and accepted inventories now describe verified official **1.0.4** installers. Review found no added, removed or changed native commands/events and no runtime-constant changes. Generated module names and call-site evidence changed, so the strict inventory gate correctly required review rather than accepting the update automatically.

The HTTP player query now sends `cuid`, `is_domestic`, `accessToken` and `cname`. Both regional network contracts and tests cover the actual bundled query and SDK wrapper with synthetic credentials, including region selection and returned account persistence. CN retains its embedded SDK and Global retains its state-bound browser callback flow.

The sleep-aware chest clock and CN forced SDK reload patches now locate bounded function roles and script insertion structurally instead of relying on generated function/variable names. Regression tests rename those symbols and execute the patched behavior. Missing or ambiguous targets still stop preparation. This reduces failures from rebuilt bundles; it does not automatically approve changed upstream behavior or relax the inventory review gate. Other patches keep their existing guards.

For the next official version:

1. Run `npm run upstream:update` separately for `WUWA_REGION=cn` and `WUWA_REGION=global` on a connection that can reach the official hosts.
2. Review `.work/upstream-review/contract-changes.json` and `observed-inventory.json` before updating accepted snapshots. Implement any new commands/events and reconcile version-specific patches and translations.
3. Update application metadata and network contract anchors only after inspecting the actual bundles and manifests.
4. Run JavaScript and Rust tests, native smoke checks, builds and packaging for both regions. Real account login, input authorization, physical keyboard/controller behavior and multiplayer require hands-on acceptance testing.
5. Request a Mac release from the validated commit through **Actions → Release → Run workflow** when manual adaptation was required.

The sync workflow retains contract differences and validation logs and opens a draft PR when extraction succeeds but compatibility fails. Extraction alone does not establish native compatibility.

## Official 1.0.5 compatibility

Both official 1.0.5 installers were retrieved, pinned by SHA-256 and size, and extracted. The CN sync run timed out requesting the version pointer. An alternate edge advertised for the same official hostname served the installer with normal TLS validation. Global extraction succeeded in Sync and the inventory gate identified the contracts needing review.

Both regions add native commands for Reset App, counter archive retrieval, network diagnostics and hiding the toast overlay. Six shortcut actions are now available, and the old three-action settings load with the additional actions disabled. The native window bridge honors explicit target monitor bounds during display-switch recovery. Network fixtures cover the new random public-room join and room-visibility requests. The previously accepted login, countdown, Gallery and updater behavior is checked against both regenerated bundles. See [the macOS adaptation record](MAC_PORT.md) for implementation and validation limits.

## Official 1.0.6 compatibility

Both official 1.0.6 installers passed extraction and introduced two frontend events. The Settings panel sends separate character and accessory toggles for random outfits and an integer emote probability from 0 to 50 percent. The main window receives these through the existing Tauri event bridge. The native command set and runtime constants match 1.0.5.

The regional network contracts now include the official outfit-preset edit request. The compatibility checks use the extracted 1.0.6 bundles to validate both settings payloads, the preset request and the existing Mac login and updater adaptations. Editing presets on a real account remains a hands-on check.

## Official 1.0.7 compatibility

Both official 1.0.7 installers passed extraction and added ten native runtime commands, three events, one route (`/login-devices`), five device-management API endpoints, and two room Socket.IO events (`rk`, `rt`):

| Contract | Additions |
| --- | --- |
| Native commands | `get_login_device`, `open_login_devices_window`, `close_login_devices_window`, `get_login_devices_snapshot`, `set_main_pet_sleeping`, `should_close_panel_on_toggle`, `set_latest_app_version`, `get_latest_app_version`, `register_overseas_login_protocol`, `restart_desktop_app` |
| Events | `cat-device-sleep`, `cat-latest-app-version`, `login-devices-changed` |

The Mac backend derives a stable, region-isolated, privacy-preserving 32-hex device ID from macOS `IOPlatformUUID` (hashed with the regional bundle identifier, with a private per-region fallback file) and reads the computer name via `scutil`. It adds the `login-devices` window capability and clears stored snapshots (including temporary removal tickets) when the window closes. `should_close_panel_on_toggle` reports whether the panel window is visible and unminimized, `set_main_pet_sleeping` records sleep state, `restart_desktop_app` requests a clean Tauri restart so exit cleanup runs, and `register_overseas_login_protocol` validates the Global edition where `wuwa-buddy://` is already declared in `Info.plist`. `set_latest_app_version` / `get_latest_app_version` synchronize the Mac updater's discovered release version with Settings.

Frontend preparation adapts `patchLoginReady` for the inlined `listenLoginModalOpen` bridge, extends `patchSessionBarriers` to flush session state before opening the device-list window or restarting, and extends `patchMacChestClock` to the new post-activation chest cooldown refresh helper so local chest deadlines stay wall-clock consistent after sleep. Real-account multi-device sign-out, device activation, and room moderation (`rk`/`rt`) remain hands-on acceptance checks. See [the macOS adaptation record](MAC_PORT.md).

## Automatic compatible updates

After extraction, Sync compares the full observed frontend inventory with its accepted regional fixture. Only the version field may differ. Changed commands, events, call sites, runtime constants or other inventory data require review; automation does not accept those changes. Official version rollbacks also require review.

For an unchanged inventory, Sync updates the selected region's inventory version, network-contract application label and Tauri version, plus shared Cargo/npm version metadata. Shared versions never decrease while the other region catches up. It then runs the existing frontend/English/network checks, Rust tests, native build and packaging. A failed candidate stays a draft containing only its regional resource lock.

A passing candidate records its tested commit in an Actions artifact. The final job verifies that the PR is in this repository, targets `main`, has exactly that head commit and changes only the allowed regional lock/fixture/configuration and shared version files. It merges without bypassing repository protection rules. If those rules prevent merging, the job fails for maintainer attention.

After merging, Sync waits until both regions use the same official version. It dispatches **Release** for `vVERSION-mac.1` only if that official version has no Mac release tag. This explicit workflow dispatch works with the Actions token; a bot-created tag or merge alone would not trigger another workflow. The Release workflow runs both regions' tests/builds/signing/packaging before publishing. Same-version resource republishing does not automatically produce another Mac revision. Failed release runs can be retried manually using their existing tag.

This automation verifies source contracts and build/package checks. Real-account login, physical input/controller behavior, sleep/reward interactions and multiplayer retain the documented hands-on acceptance limits. A version needing manual adaptation remains a draft and requires an explicitly requested release after that work.

## Running automation in this project

Enable GitHub Actions in the repository and allow GitHub Actions to create and approve pull requests in repository Actions settings. To check immediately, open **Actions → Sync official regions → Run workflow**; the daily schedule remains enabled. The sync jobs require repository contents, pull request and issue write permissions. The final merge/release job also requires Actions write permission to dispatch Release. It uses the current `github.repository` for PRs and reports. It does not need a personal account login or game credentials.

Version polling runs on Ubuntu, including exact pending-PR detection and regional failure reports. It schedules ARM64 validation only for changed regions without an existing candidate. Both regions follow the [Mac runner and retry policy](BUILDING.md). A failed regional check is reported without discarding another region's eligible update. No-update runs use Linux only. Native tests, app builds and packaging require macOS; release preparation, publication and final merge/dispatch run on Linux. The deployment target remains macOS 13.

CI downloads resources from the official installer CDN and stores verified installers in GitHub Actions caches. Uncached builds need a working connection to the official CDN. Resources are never published in a separate release; release assets contain only Mac app packages.

Official configuration, version pointers/manifests and installer downloads use up to three attempts with the runner’s DNS, waiting 250 ms then 500 ms between transient failures. Each attempt receives a fresh deadline of 30 seconds for metadata or five minutes for an installer, including its response body. Timeouts, temporary connection failures and HTTP 408/429/500/502/503/504 can retry. Retry messages appear in the job log. Redirects, certificate errors, other HTTP failures, malformed data and installer integrity failures stop the operation. Interrupted bodies are discarded. Only complete size/SHA-256-verified installers enter the cache.

If normal DNS or transport fails for the official CN CDN, the version pointer, manifest or installer gets one fallback attempt. The script looks up IPv4 answers for the CDN hostname via Google and Cloudflare DNS over HTTPS, then connects to up to 16 advertised addresses using the original URL and TLS hostname. It keeps the first verified HTTPS response and cancels the other requests before reading the body. The DNS lookup has a five-second limit, and edges have eight seconds to return headers within the request deadline. Activity-configuration and Global requests use the normal route. Tests cover retry recovery, origin scoping, and rejection of redirects and certificate errors.

The maintenance public-network probes use the same retry policy with 15-second deadlines, preserving their CORS headers and regional URL checks. Automatic retries accept only GET, HEAD and OPTIONS. They do not repeat account/reward writes or alter the installed app's updater. Regression tests stall real HTTP response bodies and verify recovery for both JSON and installer bytes, bounded exhaustion and rejection of permanent failures.

## In-app Check for Update

Mac app updates use [Wuwa Tappo’s Releases](https://github.com/kyrie25/wuwa-tappo-mac/releases), separately from official resource synchronization. Check for Updates compares the embedded Mac release revision, then offers signed installation through Update and Restart, with manual CN/Global downloads as a fallback. It does not install official Windows updates. See [Mac update discovery and publishing](MAC_UPDATES.md) for release identity, metadata and validation requirements.

If the issue you are investigating instead concerns account counters, inventory or multiplayer state, reproduce it with the selected region, app version, exact actions and redacted application logs. Never include login tokens or Keychain contents in an issue.
