# TJ for Android

## Agreed implementation plan

1. Run one independent user service per Linux computer. Use GPUI's headless platform to keep the existing workspace, agents, transcripts and approval logic alive across desktop window closes. Reattach the same workspace on desktop launch. Expose an opt-in, versioned JSON API through the user's own [relay](relay/README.md), sealed between phone and computer. Pair each phone independently and support local revocation.
2. Ship an Android 12+ APK from this repository using Kotlin, Compose, wallpaper colors and system light/dark mode. Combine attention across computers, keep actions scoped to their computer, browse and add projects, create and resume threads, send and stop turns, review and answer requests. Require a biometric or device credential for sensitive commands. Keep notifications private and open the request for review.
3. Refresh snapshots during use and user-started live monitoring. Check periodically when idle. Show last contact, debounce outages, notify on recovery and reconcile pending requests. Keep recent history encrypted, label stale data and never queue offline writes. Wake the phone through Google push when the relay is set up for it (decided 2027-01-01), with pushes that say nothing; otherwise hold a connection.
4. Follow the core release with diffs, line review, Git and PR workflows, then interactive terminals, then the remaining TJ features including attachments, agent controls, history, notes, council, handoff, usage, account and settings management. Keep the protocol usable by a future Swift client.
5. Check the Rust suite, isolated headless lifecycle, authorization, stale requests and Android build. Verify two computers, simultaneous decisions, phone sleep, network loss, recovery, revocation and dynamic colors on real devices before relying on alerts.

## Try the personal build

The personal APK requires Android 12 or newer. Install `android/build/outputs/apk/personal/TJ-personal.apk` on the phone. Allow notifications, and install the phone's client certificate for the relay. The personal build uses release settings and this computer's Android debug signing key. Keep that key for in-place updates. Do not distribute this build as a production release.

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

TJ has no listening port. It dials out to a [relay](relay/README.md) on a computer that is always on, and phones reach it there, so it works from any network. Set the relay up once, then give each computer its address and a PEM file holding that computer's client certificate and unencrypted private key. TJ keeps its own copy in `~/.config/tj/relay.toml`, readable only by you.

```bash
tj relay tj.example.com laptop.pem
```

A running host connects at once. **Settings → General → Pair phone** shows the connection, or why there isn't one. `tj relay off` removes it.

### Pair a phone

1. Install the phone's client certificate in Android's settings (a `.p12` file, as a **VPN & app user certificate**).
2. In desktop TJ open **Settings → General → Pair phone → Start pairing**. It shows a QR code for 60 seconds.
3. On Android, open **Pair a computer** and tap **Scan QR code**, or scan it with the phone's camera app. Google Play services provides the scanner, so TJ doesn't ask for camera access. Confirm using biometrics or the phone's PIN. The first time, Android asks which certificate to use. A code scanned with the camera app only fills in the form; check the address and tap **Pair**.

The CLI can also start pairing on the running host. It prints the QR code and the same link as text, which you can paste on the phone instead.

```bash
~/.local/bin/tj pair
```

Each code works once, and **New code** invalidates the previous one. It holds a secret that goes straight from the screen to the phone, so the relay can't take part in the pairing. There is no short code to type, because the relay could guess one.

A successful pairing creates a separate credential on the phone. The host stores its secret in `~/.local/state/tj/remote/`, readable only by you. Phones paired before the relay have to pair again. Keep the device ID shown on desktop after pairing. Treat the code as private because a paired client can control the host account, including its shell. Device PIN checks happen in the app. Forgetting the computer clears the local cache. Revoke lost credentials on the computer, replacing DEVICE_ID below.

```bash
~/.local/bin/tj revoke DEVICE_ID
```

If pairing fails, check `systemctl --user status tj-host.service`, then the connection shown beside **Pair phone**. If the code expires during biometric confirmation, start again.

To stop hosting, close active work first.

```bash
systemctl --user disable --now tj-host.service
```

## What this build covers

- The app opens on the start screen: your computers, then what needs you on any of them. Tap a computer's star to make it the default, and the app opens on it instead. Back from a computer returns to the start screen.
- On a computer, the dock has **Open** (the sessions open in TJ's sidebar there, in its order, and any other thread that waits on you), **Projects** (the pinned ones, then all) and **Alerts**. Add an existing folder in Projects by absolute path or with a leading tilde. Open a project to start a thread with its default agent, or choose Claude, Codex or Antigravity.
- A thread's icon shows its agent and what it is up to, as in TJ's sidebar. Claude's is Clawd, who works at a laptop, runs while something is left going in the background, asks with a hand up, cheers when a turn is done and lies flat when it stopped on a problem. The other agents have their logos, which pulse while they work and get a badge otherwise. A finished or stopped turn counts as news until you open the thread on the phone or the computer.
- A conversation has the desktop's cards: one for each tool call in its color, with its icon, a summary, how long it took and whether it worked, and cards for settled questions, plans and approvals, warnings, code blocks and the 80/20 summary. Tap a card's header to fold it. Commands and edits start open and show their last or first lines; tap the body to see all of it, copy it, or start a message about it. Pictures stay on the computer. With a TJ from before cards, tool calls show as plain text.
- A thread shares its page with its project's changes, GitHub, terminal and notes: as tabs on an unfolded phone, in the menu at the top left on a folded one. A project without threads has them in its own menu.
- The message field holds the thread's commands. **+** has stop, model, effort, rename, close and archive, and model and effort also have their own buttons until you type. Close takes the thread off the sidebar on the computer; it stays in its project. Review one pending request at a time. MCP forms currently support decline only.
- While open, the app keeps one request waiting at the computer on screen (at every computer, on the start screen). The computer answers as soon as something changes, or after 20 seconds, so changes show after about one trip across the network. A terminal works the same way. An older TJ can't wait, and is asked every 2 to 12 seconds instead. Other computers are asked every 30 seconds while you look at one. Requests share one HTTP/2 connection. The phone says what it has cached, so the host sends only the projects and messages that changed, compressed. Android schedules a periodic check at a minimum 15-minute interval when a network is available.
- A thin bar under the title shows a refresh or command that takes longer than 0.4 seconds, and after 3 seconds the line under the title counts how long it has been waiting for the computer. What was there before stays on screen. A message you send shows at once as **Sending…**, and goes back to the message field if it fails. The app never sends a command twice by itself.
- The bell in a thread turns on alerts for that thread. With any bell on, the phone hears about those threads only, and only the computers they are on. **Alerts** in the dock lists them, and its **Every thread** switch covers everything instead. With neither, only the periodic check runs, for every thread. Alerts stay on until you turn them off. The page says which of the two ways below they arrive.
- With alerts on, questions, approvals, password prompts and finished turns arrive at once. TJ also says when a computer has been offline for 45 seconds, and whether it was waiting for you.
- If the relay is [set up for Google push](relay/README.md#wake-phones-through-google-push), it wakes the phone through Google. This works after a restart, once the phone is unlocked, and when Android stopped the app. The push is empty, and the app asks the relay what is new. If it can't, it shows **TJ has news for you**. The app registers when a bell changes and about once a day.
- Otherwise live monitoring holds one connection to the relay and shows a notification while it does. After a restart it starts when you open the app. It reconnects when the phone changes networks. If the connection dies without the phone noticing, it takes up to three minutes of the phone being awake to start again. Force-stop and disabled notifications prevent alerts.
- Commands ask for a biometric or the device PIN. After one confirmation, further commands run without asking for five minutes while the app stays in the foreground. Leaving the app ends that window. Pairing, forgetting a computer and approving a password prompt always ask, and don't start the five minutes.
- Password prompts on the computer can be answered from the phone: `sudo -A`, pkexec, SSH and [Vord](https://github.com/turbineBMW/Vord). They come from the [askpass plugin](https://github.com/turbineBMW/omarchy-askpass) for Omarchy. The dialog on the computer stays up, and either one can answer. A prompt shows in the thread whose agent caused it. When TJ can't tell, as with Vord, it shows in every thread on that computer and alerts when any bell there is on. Every approval asks for a biometric or the device PIN, even within the five minutes above. The password is sealed for the computer like every request, and neither side saves it. Agents need a command timeout long enough for you to answer.
- **Settings → General → Answer password prompts on the phone** on the computer turns that off. The computer shows a notification each time a phone answers a prompt. An answer counts only for the exact prompt the phone showed, so if another takes its place the computer refuses it. App versions before 0.8 can't answer prompts any more.
- The prompts protect you from mistakes, not from a hostile program that already runs as you, such as an agent gone wrong. It can answer prompts that need no password by itself, read TJ's pairing secrets, and ask for a password in a prompt of its own. Run agents you don't trust as another user or in a sandbox.
- On a screen at least 600dp wide and 480dp high, such as an unfolded phone, lists and details are side by side. Half open like a book, each half gets one. Folding or unfolding keeps what is open.
- The start screen lists password prompts and waiting requests, then finished and stopped turns you haven't opened on the phone, then what is running.
- Android Keystore protects the AES-GCM key for pairing credentials, project lists and the eight most recently fetched threads per computer. Each thread snapshot has up to 100 recent rows with a 96 KB text budget. The app does not queue offline commands. After a timeout, refresh and check the state before resending.
- Each project has Changes, GitHub, Terminal and Notes. Changes is read-only. The terminal shows text snapshots of the focused or first open terminal and sends input to that terminal after checking its identity. It can also open a new shell.
- GitHub matches the desktop tab. It shows the repository, the account in use and the local branch, with fetch, pull, push and branch switching. Pull requests filter by open, merged or closed. A pull request shows its conversation, review threads, files and commits. From it you can comment, reply, resolve threads, review with line comments, merge, update the branch, mark it ready, close or reopen it, check it out, and send feedback to an agent. Actions lists workflow runs with their jobs, steps and logs, and can rerun, cancel or send failed jobs to an agent. Other repos lists the pull requests and patches the project sent elsewhere.
- Notes match the desktop tab. You can filter them, add, edit, close and reopen them, delete them, start a thread on one, and turn notes on or off. You can also move or delete notes left by removed projects.
- Full terminal rendering, resizing, publishing a new pull request, attachments, council, handoffs, and account and settings controls remain follow-up work.

## Client contract

Send HTTPS POST to the computer's address, `https://RELAY/COMPUTER`, with a client certificate. The body is a version byte (1), the 16-byte device ID, a 12-byte random nonce and the sealed request. The reply is a nonce and the sealed response. Both are AES-256-GCM, with the 16-byte tag at the end:

- The key is HMAC-SHA256 of `tj1 request` or `tj1 reply`, keyed with the shared secret's text.
- A request's additional data is its device ID. A reply's is the request's nonce.

To pair, read `host` and `key` from the QR code's `tj://pair` link. Send `{}` with a device ID of zeros, sealed with `key`. The response's `key` is the new device ID and secret, in hex with a dot between. Store it securely.

HTTP 401 means invalid or revoked credentials, or no certificate name from the proxy. 403 means pairing is closed or the code was used. 503 means the computer isn't connected or is busy, and 504 that it didn't answer. An opened response contains either an error string under `error` or a server generation under `epoch` and an object under `data`.

For alerts, hold a GET to `https://RELAY/v1/alerts?computers=NAME,NAME` open. It's a server-sent event stream: each `data:` line has `computer`, `online` and, while online, `alerts` with each thread's ID, kind and key. A password prompt has the kind `askpass`, the prompt's ID as its key, and an empty thread when no agent of TJ's caused it. A computer's state comes once at the start, then whenever it changes. The relay sends a comment every two minutes as a heartbeat.

To be woken instead, GET `https://RELAY/v1/push`. It gives the Firebase project's `project_id`, `sender_id`, `app_id` and `api_key`, or 404 when the relay has no push. Get a registration token from Firebase with them, and PUT `{"token":TOKEN,"computers":{NAME:[THREAD, ...]}}` to the same address. `null` instead of the list means every thread, and no computers at all removes the phone. Each PUT replaces the one before. A push has only `news` in its data: `1` when there is something to show, or `0` when an alert was dealt with. Then GET `https://RELAY/v1/state?computers=NAME,NAME`, an array of the same objects as the stream's. It leaves out a computer that may just be reconnecting.

First send `{"op":"snapshot"}`. The data contains projects with their `pin` (the place among the sidebar's pinned projects, or null; an ecosystem counts as its projects) and nested threads, their IDs, titles, agent, archived, busy, `background` (something it started is still going) and `unseen` (news not looked at on the computer) flags, `open` (the place among the sidebar's open sessions, or null) and nullable event objects with kind and key. Add a thread ID in `thread` to obtain `detail` with rows, model, cost, pending, request, the `models` catalog with each model's `value`, `name` and `efforts`, and the current `choice` and `effort`. The data also carries `tag` and `detail_tag`. The data's `askpass` lists the open password prompts, each with `id`, `thread`, `kind` (`password`, `yesno`, `confirm` or `info`), `title`, `subtitle`, `prompt`, `command`, `user`, `reason`, `agent`, `action` (the button's label), `keep` (how long an approval may last, each with `value` and `label`), `keepLabel`, `challenge` and `retry`, true after a wrong password. Send the tags back as `have`, `have_detail` and `have_askpass` and the host omits `projects`, `detail` or `askpass` when they haven't changed, setting `same`, `detail_same` or `askpass_same` instead. The data's `seq` goes up with every snapshot of one generation: ignore a reply with a lower one than you have. A host without `seq` knows none of these four:

- `cards`, true to get `detail` with what the desktop's cards show. Each row has `ix`, its place in the thread, and `role` and `text` as before. A tool call has `card` instead of text: `title`, `icon` (a Lucide name), `family` (which sets its color), `summary`, `badge`, `label`, `now`, `why`, `warning`, `status` (`running`, `done` or `failed`), `open` (whether it starts unfolded), `pictures` (a count), `parts` and `left_out` (how many parts were too much to send). A part's `type` is `command`, `text`, `diff` (lines starting with `-`, `+` or a space), `code`, `todos`, `finding` or `prose` (Markdown); `end` marks one whose last lines matter most. A settled request has `asked` with `kind`, `title`, `questions`, `text`, `call` and `outcome`. A reply that ends in an 80/20 summary has it in `summary` instead of the text, a notice has `tone`, and turns end with a `Footer` row. The open request isn't a row; `request_card` is the call it's about, when it's an approval. `doing` says in a word what the agent is at.
- `wait`, in milliseconds up to 25000, on `snapshot` and `terminal` (which also has a `tag` to send as `have`). The host answers when something differs from what you have, or when the time is up. A device's next waiting request for the same operation ends the one before.
- `delta`, true to get changes: `projects_delta` instead of `projects`, and `detail_delta` instead of `detail`. They list what is there now, with a number for an item at that place in the list you have. `detail_delta` does so for `rows`, leaves out `models` when they are the same, and has everything else.
- `snap`, on a command handled at once (not GitHub's or `askpass`): an object with your `have` tags and `delta`. The reply's data then has the new snapshot as `snap`.
- `z`, 1 to get a large reply compressed: a byte 1 and then zlib data, all sealed. Other replies are JSON as before. Don't compress requests, since they can hold a password.

 Use the same computer for every subsequent ID. Refresh after reconnection. For every write include the current epoch and a fresh UUID in `id`. Reusing the command ID fails. After 10,000 writes the generation rotates. A new host process rejects the old generation.

| Operation | Additional JSON fields |
| --- | --- |
| add | text with an existing directory |
| new | project, optional agent. Returns thread |
| send, rename, model, effort | thread, text |
| stop | thread |
| close | thread. Takes it off the sidebar's open sessions |
| archive | thread, archived boolean |
| answer | thread, key from pending, choice of approve, decline or answer. Include answers mapping each question text to its answer for questions |
| askpass | prompt (its ID), challenge (the prompt's, exactly as it was when the user saw it), ok boolean, value with the password or `yes` for `yesno`, optional keep value. Fails when the prompt is gone or has changed |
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

From the repository root run the Rust tests, then build the debug executables for the isolated end-to-end test.

```bash
scripts/cargo-wayland test --locked
```

```bash
scripts/cargo-wayland build --locked
```

```bash
cargo build --locked --manifest-path relay/Cargo.toml
```

```bash
scripts/test-mobile
```

The test uses temporary data and a recorded Claude question. It exercises a real relay behind a client certificate check, pairing, sealed requests, alerts, push to a stand-in for Google, Git, a shell and device revocation. `TJ_TEST_CADDY=1` uses the real Caddy in Docker, and `TJ_TEST_ANDROID=1` with it also runs the Android app's own networking code against them, which needs Java and the Android SDK. On Omarchy, setting `TJ_TEST_WINDOW=1` also tests a desktop attach and detach during a pending question. The test does not validate real agent credentials, GitHub access, Tailscale, biometric prompts or delivery while the phone sleeps.
