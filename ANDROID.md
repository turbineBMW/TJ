# TJ for Android

## Agreed implementation plan

1. Run one independent user service per Linux computer. Use GPUI's headless platform to keep the existing workspace, agents, transcripts and approval logic alive across desktop window closes. Reattach the same workspace on desktop launch. Expose an opt-in, loopback-only versioned JSON API through Tailscale Serve. Pair each phone independently and support local revocation.
2. Ship an Android 12+ APK from this repository using Kotlin, Compose, wallpaper colors and system light/dark mode. Combine attention across computers, keep actions scoped to their computer, browse and add projects, create and resume threads, send and stop turns, review and answer requests. Require a biometric or device credential for sensitive commands. Keep notifications private and open the request for review.
3. Refresh snapshots during use and user-started live monitoring. Check periodically when idle. Show last contact, debounce outages, notify on recovery and reconcile pending requests. Keep recent history encrypted, label stale data and never queue offline writes. No external push service.
4. Follow the core release with diffs, line review, Git and PR workflows, then interactive terminals, then the remaining TJ features including attachments, agent controls, history, notes, council, handoff, usage, account and settings management. Keep the protocol usable by a future Swift client.
5. Check the Rust suite, isolated headless lifecycle, authorization, stale requests and Android build. Verify two computers, simultaneous decisions, phone sleep, network loss, recovery, revocation and dynamic colors on real devices before relying on alerts.

## Try the personal build

The personal APK requires Android 12 or newer. Install `android/build/outputs/apk/personal/TJ-personal.apk` on the phone. Allow notifications and connect Tailscale. The personal build uses release settings and this computer's Android debug signing key. Keep that key for in-place updates. Do not distribute this build as a production release.

### Set up each computer

Run these from the checkout. Finish any active turns and close standalone TJ before starting the service. A standalone process and a service must not write the same live sessions. The service uses the existing TJ data and your user account. It starts with your desktop session (`graphical-session.target`), not at boot, so it gets the session's PATH and can find the agent executables (`claude`, `codex-acp`, `agy`) and gh. After a reboot the phone can't reach TJ until you log in to the desktop. Logging out doesn't stop the service. Sleep and shutdown interrupt access.

Build the desktop and host binary.

```bash
scripts/cargo-wayland build --locked --release
```

Install the updated executable and user unit.

```bash
install -Dm755 target/release/tj ~/.local/bin/tj
```

```bash
install -Dm644 data/tj-host.service ~/.config/systemd/user/tj-host.service
```

```bash
systemctl --user daemon-reload
```

```bash
systemctl --user enable --now tj-host.service
```

If you installed an earlier version of the unit, which started at boot with `default.target`, move it to the desktop session as well. This doesn't restart a running host.

```bash
systemctl --user reenable tj-host.service
```

Launch plain `tj` to request a window from the host. The launcher forwards the Wayland display name. Other desktop command-line options can start a separate instance, so avoid those while hosting. Close the window or run `tj detach` to return to headless operation. Quitting or restarting the service stops agents and shells.

Check existing Serve routes and choose a free HTTPS port. The example uses 8443. Only expose this route through [Tailscale Serve](https://tailscale.com/docs/features/tailscale-serve). Keep Funnel disabled for it. Restrict access to your own devices in the tailnet policy.

```bash
tailscale serve status
```

```bash
tailscale serve --bg --https=8443 http://127.0.0.1:48732
```

### Pair a phone

1. On Android, open **Pair a computer** and enter the full Serve hostname with its port, such as `laptop.example.ts.net:8443`. The leading `https://` is optional. A short MagicDNS name alone won't match the HTTPS certificate.
2. In desktop TJ open **Settings → General → Pair Android phone → Start pairing**. Check the address matches. This displays a six-digit code for 30 seconds.
3. Enter the six digits on Android, tap **Pair** and confirm using biometrics or the phone's PIN. This is a separate step from entering the TJ code. Each code works once and locks after five incorrect attempts. **New code** invalidates the previous code.

The CLI can also start a 30-second pairing window on the running host.

```bash
~/.local/bin/tj pair
```

A successful pairing creates a separate credential on the phone. The host stores its SHA-256 digest in `~/.local/state/tj/remote/`. Keep the device ID shown on desktop after pairing. Treat the code as private because a paired client can control the host account, including its shell. Device PIN checks happen in the app. Forgetting the computer clears the local cache. Revoke lost credentials on the computer, replacing DEVICE_ID below.

```bash
~/.local/bin/tj revoke DEVICE_ID
```

If a ping works but pairing fails, check both `systemctl --user status tj-host.service` and `tailscale serve status`. The HTTPS route must point at TJ on the same computer. If the code expires during biometric confirmation, start again.

To undo the example route and stop hosting, use the same HTTPS port you configured. Close active work first.

```bash
tailscale serve --https=8443 off
```

```bash
systemctl --user disable --now tj-host.service
```

## What this build covers

- The inbox combines the latest event per thread with a computer filter. Open a computer for its projects, notes, diffs, PRs and terminal. Add an existing folder by absolute path or with a leading tilde. Start a thread with the project default or choose Claude, Codex or Antigravity. Send, interrupt, rename, archive, restore and change model or effort. Review one pending request at a time. MCP forms currently support decline only.
- The app polls snapshots approximately every 1.8 seconds in conversations, 5 seconds in lists and 10 seconds in live monitoring, plus request time. Android schedules a periodic check at a minimum 15-minute interval. Two consecutive failed active checks trigger an alert. An idle check can alert immediately if the last contact is over two minutes old. Unreachable includes connectivity problems on the phone. Doze, force-stop and disabled notifications can delay or prevent alerts. Short events between polls can be missed.
- Android Keystore protects the AES-GCM key for pairing credentials, project lists and the eight most recently fetched threads per computer. Each thread snapshot has up to 100 recent rows with a 96 KB text budget. The app does not queue offline commands. After a timeout, refresh and check the state before resending.
- Diff and open PR inspection are read-only. The terminal shows text snapshots of the focused or first open terminal and sends input to that terminal after checking its identity. It can also open a new shell. Full terminal rendering, resizing, rich review and publishing actions, attachments, council, handoffs, advanced notes, account and settings controls remain follow-up work.

## Client contract

Pair by sending HTTPS POST to `/v1/pair` with a JSON object containing `code` as a six-character decimal string, preserving leading zeros. A 403 response means pairing is closed or the code is invalid. Store the returned `key` securely. Use HTTPS POST to `/v1` with JSON and an Authorization header containing Bearer followed by the pairing key. The loopback listener defaults to port 48732. The API version is in the URL. HTTP 401 means invalid or revoked credentials. HTTP 503 means the service is busy. A successful transport response contains either an error string under `error` or a server generation under `epoch` and an object under `data`.

First send `{"op":"snapshot"}`. The data contains projects with nested threads, their IDs, titles, agent, archived and busy flags and nullable event objects with kind and key. Add a thread ID in `thread` to obtain `detail` with rows, model, cost, pending and request. Use the same computer for every subsequent ID. Refresh after reconnection. For every write include the current epoch and a fresh UUID in `id`. Reusing the command ID fails. After 10,000 writes the generation rotates. A new host process rejects the old generation.

| Operation | Additional JSON fields |
| --- | --- |
| add | text with an existing directory |
| new | project, optional agent. Returns thread |
| send, rename, model, effort | thread, text |
| stop | thread |
| archive | thread, archived boolean |
| answer | thread, key from pending, choice of approve, decline or answer. Include answers mapping each question text to its answer for questions |
| diff, prs, notes, terminal | project. Returns items with title and body |
| pr | project, numeric number |
| note | project, text with the title on the first line |
| spawn | project |
| type | project, target returned by terminal, text including any control characters |

## Rebuild and test

Use JDK 21 and Android SDK 36. From the android directory run the following.

```bash
./gradlew assemblePersonal lintDebug testDebugUnitTest
```

From the repository root run the Rust tests, then build the debug executable for the isolated loopback test.

```bash
scripts/cargo-wayland test --locked
```

```bash
scripts/cargo-wayland build --locked
```

```bash
scripts/test-mobile
```

The loopback test uses temporary data and a recorded Claude question. It exercises real HTTP, Git, a shell and device revocation. On Omarchy, setting `TJ_TEST_WINDOW=1` also tests a desktop attach and detach during a pending question. The test does not validate real agent credentials, GitHub access, Tailscale, biometric prompts or delivery while the phone sleeps.
