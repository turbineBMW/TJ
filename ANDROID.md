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

Install the updated executable.

```bash
install -Dm755 target/release/tj ~/.local/bin/tj
```

Launching plain `tj` from `~/.local/bin` starts the host service if it isn't running, then opens the window from it. The first time, it installs the user unit in `~/.config/systemd/user/tj-host.service`, keeping one that is already there. It won't start a host while a standalone TJ window is open, so close that first. If the service doesn't come up within five seconds, `tj` stops it and runs standalone. Development builds, `TJ_HOME` test homes and any launch with options, such as `tj --standalone`, stay standalone.

To have the host running after login without opening TJ, for example so the phone can reach it, enable the unit as well.

```bash
systemctl --user enable tj-host.service
```

To install the unit from the checkout instead, for example after it changes, run these.

```bash
install -Dm644 data/tj-host.service ~/.config/systemd/user/tj-host.service
```

```bash
systemctl --user daemon-reload
```

If you installed an earlier version of the unit, which started at boot with `default.target`, move it to the desktop session as well. This doesn't restart a running host.

```bash
systemctl --user reenable tj-host.service
```

Plain `tj` requests a window from the host, forwarding the Wayland display name. Other desktop command-line options start a separate instance, so avoid those while hosting. Close the window or run `tj detach` to return to headless operation. Quitting or restarting the service stops agents and shells.

Check existing Serve routes and choose a free HTTPS port. The example uses 8443. Only expose this route through [Tailscale Serve](https://tailscale.com/docs/features/tailscale-serve). Keep Funnel disabled for it. Restrict access to your own devices in the tailnet policy.

```bash
tailscale serve status
```

```bash
tailscale serve --bg --https=8443 http://127.0.0.1:48732
```

### Pair a phone

1. In desktop TJ open **Settings → General → Pair Android phone → Start pairing**. Check the address matches. This shows a six-digit code and a QR code for 30 seconds.
2. On Android, open **Pair a computer** and tap **Scan QR code**, or scan it with the phone's camera app. Google Play services provides the scanner, so TJ doesn't ask for camera access. Confirm using biometrics or the phone's PIN. A code scanned with the camera app only fills in the form; check the address and tap **Pair**.
3. To pair without the QR code, enter the full Serve hostname with its port, such as `laptop.example.ts.net:8443`, and the six digits. The leading `https://` is optional. A short MagicDNS name alone won't match the HTTPS certificate. Each code works once and locks after five incorrect attempts. **New code** invalidates the previous code and its QR code.

The CLI can also start a 30-second pairing window on the running host. It prints the QR code in the terminal when Tailscale Serve points at TJ.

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

- The inbox combines the latest event per thread with a computer filter. Open a computer for its projects, notes, diffs, PRs and terminal. Add an existing folder by absolute path or with a leading tilde. Start a thread with the project default or choose Claude, Codex or Antigravity. Send, interrupt, rename, archive, restore and pick a model or effort from the host's list. Review one pending request at a time. MCP forms currently support decline only.
- While open, the app polls the computer on screen every 2 seconds in a conversation with a running turn or open request and every 6 seconds in an idle one. Lists poll every 5 seconds while anything runs or waits and every 12 seconds otherwise. Other computers poll every 30 seconds while you look at one. Requests reuse one HTTPS connection, and the phone sends tags of what it has cached so the host leaves out unchanged projects and conversations. Live monitoring checks every 10 seconds while something runs and every 30 seconds otherwise, and rests while the app is open. Android schedules a periodic check at a minimum 15-minute interval when a network is available. Two consecutive failed active checks trigger an alert. An idle check can alert immediately if the last contact is over two minutes old. Unreachable includes connectivity problems on the phone. Doze, force-stop and disabled notifications can delay or prevent alerts. Short events between polls can be missed.
- Commands ask for a biometric or the device PIN. After one confirmation, further commands run without asking for five minutes while the app stays in the foreground. Leaving the app ends that window. Pairing and forgetting a computer always ask.
- The inbox lists waiting requests, then finished and stopped turns you haven't opened on the phone.
- Android Keystore protects the AES-GCM key for pairing credentials, project lists and the eight most recently fetched threads per computer. Each thread snapshot has up to 100 recent rows with a 96 KB text budget. The app does not queue offline commands. After a timeout, refresh and check the state before resending.
- Each project has Changes, GitHub, Terminal and Notes. Changes is read-only. The terminal shows text snapshots of the focused or first open terminal and sends input to that terminal after checking its identity. It can also open a new shell.
- GitHub matches the desktop tab. It shows the repository, the account in use and the local branch, with fetch, pull, push and branch switching. Pull requests filter by open, merged or closed. A pull request shows its conversation, review threads, files and commits. From it you can comment, reply, resolve threads, review with line comments, merge, update the branch, mark it ready, close or reopen it, check it out, and send feedback to an agent. Actions lists workflow runs with their jobs, steps and logs, and can rerun, cancel or send failed jobs to an agent. Other repos lists the pull requests and patches the project sent elsewhere.
- Notes match the desktop tab. You can filter them, add, edit, close and reopen them, delete them, start a thread on one, and turn notes on or off. You can also move or delete notes left by removed projects.
- Full terminal rendering, resizing, publishing a new pull request, attachments, council, handoffs, and account and settings controls remain follow-up work.

## Client contract

Pair by sending HTTPS POST to `/v1/pair` with a JSON object containing `code` as a six-character decimal string, preserving leading zeros. A 403 response means pairing is closed or the code is invalid. Store the returned `key` securely. Use HTTPS POST to `/v1` with JSON and an Authorization header containing Bearer followed by the pairing key. The loopback listener defaults to port 48732. The API version is in the URL. HTTP 401 means invalid or revoked credentials. HTTP 503 means the service is busy. A successful transport response contains either an error string under `error` or a server generation under `epoch` and an object under `data`.

First send `{"op":"snapshot"}`. The data contains projects with nested threads, their IDs, titles, agent, archived and busy flags and nullable event objects with kind and key. Add a thread ID in `thread` to obtain `detail` with rows, model, cost, pending, request, the `models` catalog with each model's `value`, `name` and `efforts`, and the current `choice` and `effort`. The data also carries `tag` and `detail_tag`. Send them back as `have` and `have_detail` and the host omits `projects` or `detail` when they haven't changed, setting `same` or `detail_same` instead. Use the same computer for every subsequent ID. Refresh after reconnection. For every write include the current epoch and a fresh UUID in `id`. Reusing the command ID fails. After 10,000 writes the generation rotates. A new host process rejects the old generation.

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

The `prs`, `pr`, `notes` and `note` operations stay for older phones. Newer phones use the structured operations below. Every one takes `project`. Reads need no epoch or ID. Writes need both, like the operations above. A host without them answers `Unsupported operation`.

### Notes

Notes come from the project's notebook on the host. Times are Unix seconds.

| Operation | Additional JSON fields | Returns |
| --- | --- | --- |
| notebook | | notebook |
| note_add | title, body, kind | notebook, number |
| note_edit | number, title, body, kind | notebook |
| note_status | number, status, optional resolution | notebook |
| note_delete | number | notebook |
| note_work | number | notebook, thread. Starts a thread on the note's prompt and marks the note in progress |
| notes_on | enabled boolean. Turning off deletes every note in the project, as on the desktop | notebook |
| notes_adopt | from, the id of an orphaned notebook. Moves its notes and tracked PRs into this project | notebook |
| notes_discard | from, the id of an orphaned notebook. Deletes it | notebook |

A notebook is `{"enabled", "notes", "orphans"}`. Each note has `number`, `title`, `body`, `kind` (`deferred`, `bug`, `idea` or `question`), `status` (`open`, `doing` or `done`), `author` (`user` or `agent`), `created`, `updated`, nullable `resolution`, nullable `source` with nullable `thread`, `thread_title`, `prompt`, `branch` and `commit`, and nullable `work_thread` and `work_thread_title`. Notes come newest first. A thread title is null when the thread no longer exists. `orphans` lists notebooks left by projects removed from TJ, each with `id`, `name`, `path`, `notes` (a count) and `prs` (a count).

### Other repos

Pull requests and patches the project's sessions sent to other repositories.

| Operation | Additional JSON fields | Returns |
| --- | --- | --- |
| tracked | | tracked |
| track | url, optional note | tracked |
| tracked_status | url, status (`open`, `draft`, `merged` or `closed`) | tracked |
| tracked_note | url, text | tracked |
| untrack | url | tracked |
| tracked_refresh | optional url, otherwise every GitHub and GitLab entry | tracked |

The tracked object is `{"prs"}`. Each entry has `url`, `forge` (`github`, `gitlab`, `mailing_list` or `other`), `forge_label`, `repo`, nullable `number`, `reference` (such as `owner/repo#12`), `title`, `status`, `status_label`, `checks` (`none`, `pending`, `passing` or `failing`), `checks_label`, `review` (`none`, `required`, `approved` or `changes_requested`), `review_label`, nullable `author`, `head`, `base` and `folder`, `note`, nullable `thread` and `thread_title` for the thread that sent it, `added_by`, `added`, nullable `changed`, `checked` and `error`. Active entries come first, then newest first.

### GitHub

These run on the host's GitHub account for the project's remote, chosen as on the desktop.

| Operation | Additional JSON fields | Returns |
| --- | --- | --- |
| gh | | repository |
| gh_account | nullable login. Null picks automatically | repository |
| pulls | filter (`open`, `merged` or `closed`) | `{"prs"}` |
| pull | number | pull request detail |
| checks | number | check status |
| runs | filter (`all`, `running` or `failed`) | `{"runs"}` |
| jobs | run | `{"jobs"}` |
| log | job | `{"lines"}`, the readable part of the log |
| pr_comment | number, text | message |
| pr_review | number, event (`approve`, `request_changes` or `comment`), text, optional drafts, sha of the head the phone reviewed | message |
| pr_reply | number, to (a line comment ID), text | message |
| pr_resolve | number, thread (the review thread's `node`), resolved boolean | message |
| pr_merge | number, method (`squash`, `merge` or `rebase`), delete_branch boolean, tidy boolean, sha | message |
| pr_update_branch | number, sha | message |
| pr_ready | number | message |
| pr_open | number, open boolean, optional text posted as a comment first | message |
| pr_checkout | number | message |
| git_fetch, git_pull, git_push | | message |
| git_switch | branch, remote_only boolean | message |
| run_rerun | run, failed_only boolean | message |
| run_cancel | run | message |
| fix | kind, to, optional agent, and the fields for the kind below | thread, message |

A repository is `{"repo", "url", "account", "accounts", "chosen", "info", "local", "branches", "merge_method", "pull_after_merge"}`. `account` is the login in use and `chosen` the one saved for the project, or null when TJ picks. `info` has `default_branch`, nullable `description`, `private`, `can_push`, `allow_squash`, `allow_merge`, `allow_rebase` and `delete_branch_on_merge`. `local` has nullable `branch` and `upstream`, `ahead`, `behind` and `dirty`. Each branch has `name`, `remote_only` and `current`. `merge_method` is the method to preselect.

A pull request in a list has `number`, `title`, `author`, `head`, `base`, `state` (`open`, `draft`, `merged` or `closed`), `cross_repo`, `review_decision`, `checks`, `checks_state` (`none`, `pending`, `passing` or `failing`), `additions`, `deletions`, `changed_files`, `comments`, `labels`, `updated_at` and `url`. Each check has `name`, `state`, `status` and nullable `url`.

The detail is `{"pr", "body", "created_at", "mergeable", "merge_state", "head_sha", "behind_by", "stacked_notes", "timeline", "commits", "threads", "files", "me", "local_branch", "checked_out"}`. Each timeline item has `index`, `author`, `body`, `at` and nullable `review` (`APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, `DISMISSED` or `PENDING`). Each commit has `sha`, `headline`, `author` and `at`. Each review thread has `root`, nullable `node`, `resolved`, `path`, nullable `line`, `side`, `diff_hunk` and `comments`, each with `id`, `author`, `body`, `at` and nullable `reply_to`. Each file has `path`, `kind` (`added`, `modified`, `deleted` or `renamed`), `additions`, `deletions` and `patch`. `stacked_notes` has `squash`, `merge` and `rebase`, each a sentence on what merging that way does to the open pull requests based on this one's branch, or null when there are none. `me` is the account's login. `checked_out` is true when the project is on the pull request's branch. Check status is `{"state", "checks", "checks_state", "review_decision", "mergeable", "merge_state", "head_sha"}`.

A review's `drafts` are line comments sent with it, each with `path`, `side` (`LEFT` for the old line or `RIGHT` for the new), `start_line`, `line` and `body`.

A run has `id`, `number`, `attempt`, `workflow`, `title`, `event`, `branch`, `sha`, `actor`, `state` (`queued`, `running`, `passed`, `failed`, `cancelled` or `skipped`), `state_label`, `active`, `started_at`, `updated_at` and `url`. A job has `id`, `name`, `state`, `state_label`, `started_at`, `completed_at`, `url` and `steps`, each with `name`, `state`, `state_label`, `started_at` and `completed_at`. GitHub times are ISO 8601.

`fix` writes the same prompt as the desktop's Fix and Address buttons and sends it to an agent. `to` is an existing thread ID in the project, or empty for a new thread with the optional `agent` (`Claude`, `Codex` or `Antigravity`). Kinds are `job` with run and job, `run` with run for every failed job, `thread` with number and root, `review` with number and index, and `feedback` with number for all open feedback from others.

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
