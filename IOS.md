# TJ for iOS

> **Not working at the moment.** TJ moved from Tailscale to its own [relay](relay/README.md), and this app still speaks the old protocol. It needs the sealed requests and client certificate described under "Client contract" in [ANDROID.md](ANDROID.md). `scripts/test-ios` needs the same change.

A native SwiftUI app for iPhone and iPad (iOS 26 or newer) that works with the sessions on your computers, like the [Android app](ANDROID.md). It uses the same host service, Tailscale Serve route, pairing and API, so set the computer up as described there. The goal is everything desktop TJ does, except what only makes sense on the desktop (window panes, desktop keybindings, the Omarchy theme).

## Build and run

It builds on Linux with [xtool](https://github.com/xtool-org/xtool), without a Mac.

Compile and package it, unsigned:

```bash
scripts/ios build
```

Sign it, install it on the USB iPhone and open it. This registers the app and the phone with the Apple account that `xtool auth status` shows, so check that first. The phone needs Developer Mode on.

```bash
scripts/ios run
```

Or build and sign it with Xcode on a Mac over SSH, then install it on the iPhone plugged in here. This works with a free personal team that Xcode on the Mac is signed in to, whose apps stop opening after seven days and need installing again. Set `TJ_IOS_MAC` and `TJ_IOS_TEAM` in `ios/.local.env`. It asks for the Mac's password to unlock the signing key.

```bash
scripts/ios mac
```

Run the core's tests, the last one against an isolated headless TJ with temporary data. This needs a debug build of TJ.

```bash
scripts/test-ios
```

## Layout

- `ios/Core` is a package without Apple frameworks: the API client, what the phone knows about a computer, alerts, diffs and Markdown. Put logic here, since its tests run on Linux.
- `ios/App` is the SwiftUI app. `Store.swift` holds the state, polls and sends commands. The views read replies by field name, so a new field on the host needs no model change.
- `ios/Support` has the Info.plist and icon.
- `ios/Package.swift` builds the app with xtool and `ios/TJ.xcodeproj` with Xcode, from the same files. Keep their settings in step.

## Rules

- **Liquid Glass is for controls only.** Tab bars, toolbars, sheets and menus get it from the system. The app adds it to the message box, floating buttons and request decisions. Conversations, diffs, lists and cards are plain content. Never put glass on glass, tint only the main action (`.glassProminent`), group nearby glass in a `GlassEffectContainer`, and keep content behind bars with `safeAreaBar`. System components adapt to Reduce Transparency, Increase Contrast and Dynamic Type, so prefer them over custom drawing.
- **Commands ask who you are.** `Store.write` is the only way to send one. It asks for Face ID, Touch ID or the passcode, then not again for five minutes while the app stays open. Pairing and forgetting always ask.
- **Nothing is queued or sent twice.** A command needs a live connection and the host's current generation. After a timeout the app says it may have arrived.
- **Keys go only to `*.ts.net` over HTTPS**, never through a redirect. They're in the keychain, on this device only.
- **Notifications don't quote anything.** They give the kind of event and the computer.

## What works

The same as the Android app: inbox, projects, threads (start, send, stop, rename, archive, model, effort), approvals, questions and plans, changes, GitHub (pull requests, reviews, merging, branches, Actions, logs, sending failures to an agent), other repositories, notes, and a text terminal. Beyond Android: line comments on local changes sent to an agent, and putting a one-line command from a reply on a terminal's command line.

iOS decides when a closed app may check for news, often much less than every 15 minutes, and there is no always-on monitor like Android's. Timely alerts need push (phase 5).

## Remaining phases

Most of what's left is missing from the host's API, not only from the app. Add each operation to the host once (`src/workspace/mobile.rs`, `src/thread/mobile.rs`, `src/mobile_github.rs`), document it in ANDROID.md, and cover it in `scripts/test-mobile`.

1. **The conversation.** Approve for the session, decline with feedback, plans that accept edits, forms from MCP servers, account and mode, images, `@file` and `/` lists, waiting messages with Send now and Edit, running shells and subagents, the overview and task list, separate fields for tool calls and their diffs.
2. **The project.** Commit and create a pull request, worktrees, project commands, what a turn changed, rewind and fork, `/btw`, `/watch`, renaming and removing projects, deleting threads, branches in lists.
3. **Everything else.** Search in transcripts, usage history and limits, ecosystems and change sets, settings and accounts.
4. **Terminal.** A real terminal over a WebSocket, with colors, resizing and several terminals.
5. **Alerts and system features.** Push, Live Activities for running turns, widgets, Shortcuts, and an iPad layout with a conversation beside its diff. Push needs a paid developer account and something that sends to Apple. The relay already wakes Android phones through Google (relay/src/push.rs) and could do the same through Apple.
