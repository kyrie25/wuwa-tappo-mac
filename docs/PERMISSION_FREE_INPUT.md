# Input tracking without Input Monitoring

## Implementation

Tappo tracks keyboard activity without requesting Input Monitoring or Accessibility permission, combining `IOHIDSystem` `kIOHIDIdleTimeKey` (`HIDIdleTime`), `CGEventSourceFlagsState`, live `IOHIDSystem` `HIDParameters` key-repeat intervals, and authoritative `CGEventSourceCounterForEventType` reconciliation, while preserving mouse interactions with mouse-only AppKit event monitors. The old global keyboard event tap remains removed.

This is the default backend for both CN and Global. Existing permission grants can be removed in System Settings. If counting stops, use **Restart Input Counting** in the app menu. The legacy `request_input_access` command remains for frontend compatibility but only starts the counters.

### Keyboard path

`src-tauri/src/input.rs` runs a strict 8 ms Grand Central Dispatch timer (`DISPATCH_TIMER_STRICT` on a `QOS_CLASS_USER_INTERACTIVE` serial queue) while the worker holds an `NSProcessInfo` activity (`NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical`) so App Nap does not throttle background ticks while still permitting idle system and display sleep.

- **Real-time ordinary key detection:** Each tick computes the latest HID event timestamp (`CLOCK_UPTIME_RAW - HIDIdleTime`) from `IOHIDSystem`. After a 16 ms settle window, candidates emit `global-clap-mouse` immediately rather than waiting for macOS 27.2.1's 500 ms quantized `CGEventSourceCounterForEventType` batches.
- **Real-time modifier counting:** `CGEventSourceFlagsState(kCGEventSourceStateHIDSystemState)` is sampled on the same 8 ms timer to count Left/Right Shift, Command, Option, Control, Caps Lock toggles, and physical Fn press edges immediately. Each modifier press consumes one matching `HIDIdleTime` candidate 1:1 so fast chords (`Shift + A`, `Cmd + C`) stay instant without double-counting.
- **Held-key autorepeat suppression:** `HidIdleReader` reads live `HIDInitialKeyRepeat` and `HIDKeyRepeat` from `IOHIDSystem`'s public `HIDParameters` dictionary (refreshed every 2 seconds) and suppresses matching repeat cadences starting from repeat #1 (including before macOS's Press-and-Hold accent popup appears and during continuous repeats). An unconfirmed-streak backoff acts as a backup guard for non-standard repeat sources.
- **Trackpad, mouse, scroll, media and gamepad filtering:** Optimistic `HIDIdleTime` emits are gated on `kCGEventFlagMaskNonCoalesced` (`0x100`), which clears to `0` on pointer movement and flips to `0x100` within 0–4 ms on keyboard presses (auto-disabling only if `KeyDown` ever advances while `0x100` has never been observed). AppKit non-keyboard monitors (mouse buttons, moves, drags, scroll, system-defined media keys, gesture/touch/pressure/tablet) and `gamepad.rs` stamp a lock-free ring buffer (`45 ms` match window). Ongoing trackpad activity is additionally suppressed by matching the 255 ms trackpad `HIDIdleTime` heartbeat while unconfirmed candidates are pending and by entering a 650 ms suppression window whenever `CGEventSourceCounterForEventType(HID, 29)` reports trackpad gestures without `KeyDown`.
- **Authoritative reconciliation:** Every 50 ms, `CGEventSourceCounterForEventType(kCGEventSourceStateHIDSystemState, kCGEventKeyDown)` reconciles optimistic emits against the OS count (recovering any real keystrokes suppressed during concurrent mouse/trackpad movement or exact repeat-boundary coincidences without double-counting).

A fresh baseline is taken at startup/recovery, so earlier input is not replayed. Differences use unsigned wrapping subtraction for 32-bit rollover. A sampling gap over two seconds or a delta over 4096 is discarded and rebaselined to avoid replaying activity after suspension or a counter reset. This deliberately drops input during long stalls/sleep.

### Mouse path

`NSEvent` global and local monitors subscribe to mouse movement, drags and button down/up for pet routing, plus scroll, system-defined media, gesture, pressure, direct-touch and tablet masks strictly to stamp the non-keyboard timestamp filter. The global monitor receives events sent to other apps; the local monitor receives this app’s events and returns each event unchanged. Their delivery scopes do not overlap.

Mouse locations and left/right/middle button states feed the existing pet hit testing and gesture routing. Main-window native events suppress duplicate trusted DOM mouse events. Auxiliary-window clicks remain owned by their original DOM handler, while a drag keeps the owner of its initial press. Mouse counters are **not** also polled or added to keyboard deltas. Scroll, trackpad gestures and extra side buttons do not count. Pointer coordinates are used in memory for pet interaction, not stored as click history.

Controller input and configurable global shortcuts retain their separate native implementations. Keyboard shortcuts can still register without a global keyboard event tap.

### Counting limits

- Ordinary key-downs and modifier presses (`Shift`, `Control`, `Option`, `Command`, `Caps Lock`, `Fn`) each add one count. Held-key autorepeat and media keys are excluded.
- Because `IOHIDSystem` `HIDIdleTime` is shared by keyboard and trackpad and macOS does not deliver background `NSEventTypeGesture` (type 29) events without Input Monitoring, the **first** trackpad touch immediately after typing (while `kCGEventFlagMaskNonCoalesced` is still `0x100`, ~100–150 ms before `MouseMoved`/`ScrollWheel` starts or when resting/pinching/swiping without moving the pointer) can still add 1 false clap before pointer movement or gesture reconciliation suppresses all subsequent trackpad activity.
- Key names, key-up ordering and per-key animations are unavailable. Generic clap feedback is used for keyboard counts.
- Counter availability under secure input, remote sessions and other macOS versions has not been comprehensively tested. Requirements remain macOS 13 or later; the permission-denied probes ran on macOS 27.0.1 and 27.2.1.
- Existing official account/reporting rules still apply; this change does not establish real-account or multiplayer acceptance.

## Public CoreGraphics API

[`CGEventSourceCounterForEventType`](https://developer.apple.com/documentation/coregraphics/cgeventsource/counterforeventtype(_:eventtype:)) returns a 32-bit cumulative count for an event type since Window Server started. Apple documents that key autorepeat is excluded. Polling counter differences can retain multiple inputs between polls, unlike polling only the time of the last event.

The experiment inspected keyboard and mouse counters. Production uses only the HID system state table’s ordinary key-down counter. Never add the combined-session and HID tables together: they observe overlapping input.

The counters do not expose typed characters, physical key identities, per-event coordinates, timestamps or a complete ordered gesture stream. Modifier changes are separate flags-changed events, including press and release. Media keys have additional limitations documented by Apple. Dividing modifier transitions by two would not establish correct counting across held keys, Caps Lock and sampling boundaries.

## Local experiment: October 31, 2026

The ad-hoc-signed probe ran as a separate LaunchServices application with a distinct bundle identifier. It did not request either permission, create an event tap, install a global event monitor or change TCC settings. It stayed in the background while the user typed and clicked in another app. The probe recorded event-type totals and idle durations, with no key identities, typed text or coordinates.

| Observation over 45 seconds | Combined session | HID system |
| --- | ---: | ---: |
| Ordinary key down | 60 | 60 |
| Ordinary key up | 60 | 60 |
| Modifier transitions | 11 | 10 |
| Left mouse down | 10 | 10 |
| Mouse move | 495 | 495 |
| Input Monitoring granted at start/end | false | false |
| Accessibility granted at start/end | false | false |

One 100 ms sample contained three key-down events, demonstrating that polling did not collapse that burst to a single activity indication. Right/middle clicks, scrolling, deliberate held-key autorepeat, sleep/wake, secure input and other macOS versions were not exercised in this experiment. The observed modifier-table difference reinforces the need to define modifier semantics explicitly.

The local probe source and aggregate output are retained under ignored `.work/input-research/`; they are not app runtime dependencies.

## Mouse-only monitor experiment

A second separately signed background app installed an `NSEvent` global mouse-only monitor. During the user’s 45-second interaction test it received two left-button downs, two left-button ups and 254 mouse-move callbacks. Both permissions remained false at start and end. The requested right click was not observed, so this probe alone does not establish right/middle-button delivery. Its source and aggregate results are also retained in the ignored local research directory.

Apple’s [event monitoring guide](https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/EventOverview/MonitoringEvents/MonitoringEvents.html) distinguishes global and local scopes and requires Accessibility for global **keyboard** monitoring. The app subscribes only to mouse event types.

## Integrated app test

The actual Tauri/WKWebView CN app was also built with an isolated test bundle identifier and session-only storage, then launched through LaunchServices. Test-only diagnostics confirmed `inputMonitoring=false` and `accessibility=false` at startup. Its native smoke test passed with input `running=true`, `permissionRequired=false`, visible pet layout, synthetic session-cookie round trip, and shortcut save/restore/duplicate rejection.

During a 60-second physical-input window it delivered 74 generic keyboard count events, 15 left-button presses, 16 right-button presses and 415 movement events. These are observed totals, not an independently measured one-for-one physical-input benchmark. Middle-button input and full pet-drag interactions were not physically exercised. Test-only diagnostics/listeners were confined to the temporary build and are absent from release sources.

## Verification and maintenance

Rust tests cover the activity guard, counter deltas, rollover, suspension baselines and mouse routing. JavaScript tests check permission-free running status, one-shot automatic recovery, actionable restart guidance and trusted DOM suppression. The native session-only smoke test requires `running: true` and `permissionRequired: false`.

A LaunchServices background timing probe on macOS 27.2.1 confirmed that without `NSProcessInfo` activity protection, an idle background app dropped to App Nap (`pri=4`) after ~30 seconds and its 50 ms semaphore wait stretched to 150 ms and then 450 ms+ (matching the observed ~1-second batching in a long-running background `Wuwa Tappo` process). Holding `NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical` kept the probe's wakeups near 50–55 ms, while the installed app remained susceptible to throttling. A later 45-second LaunchServices probe measured a 25.0 ms median on the strict dispatch timer, with every interval under 26 ms. Physical rapid-typing verification in a rebuilt app remains a hands-on check.

A signed-in typing test on macOS 27.2.1 isolated a second delay. The strict-timer worker continued polling every 25 ms, but the HID counter advanced in roughly 500 ms batches. The most recent key-down timestamp exposed by both the HID and combined-session APIs was about 508 ms old at those samples. Native-to-WebKit delivery took at most 6 ms in the initial 240-event sample, followed by a frame within 14 ms of the frontend update. An independent AppKit probe on the same Mac reproduced the stale timestamps in both counters with Input Monitoring preflight false. Faster polling alone cannot make the application see increments before CoreGraphics exposes them. The diagnostics retained aggregate counts and timing only.

To repeat the permission-denied probes, build a separately signed app with a unique bundle identifier, launch it in the background through LaunchServices, verify both preflight checks are false, and use physical keyboard/mouse input in another app. Record aggregate totals only. Do not reset or modify the user’s TCC grants to manufacture a passing result. Synthetic injected events do not establish physical HID-counter behavior.

When changing this backend, preserve one counting owner for each input source and retain the official frontend’s persistence/reporting gates. Do not sum combined-session and HID counters, count mouse callbacks a second time through aggregate counters, or estimate modifier presses by dividing flags-change totals by two.
