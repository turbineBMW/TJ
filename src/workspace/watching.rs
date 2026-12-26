//! `/watch`: look at the pull requests threads watch every minute, and send their agents what
//! needs doing (see [`crate::watch`]).

use std::time::Duration;

use gpui_kit::*;

use super::Workspace;
use crate::attention::AttentionKind;
use crate::github;
use crate::thread::ThreadNeedsYou;
use crate::watch::{self, Outcome, Target, Watch};

const LOOK: Duration = Duration::from_secs(60);
const LOOK_POWER_SAVER: Duration = Duration::from_secs(180);

impl Workspace {
    pub(super) fn watch(&mut self, thread_id: &str, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let known = self.state.watches.get(thread_id).cloned();
        if target == Target::Off {
            let text = match self.state.watches.remove(thread_id) {
                Some(watch) => format!("Stopped watching {}.", watch.reference()),
                None => "This thread watches no pull request.".into(),
            };
            self.save();
            self.show_watch(thread_id, cx);
            self.say(thread_id, text, cx);
            return;
        }
        let Some(project) = self.state.thread(thread_id).map(|(p, _)| p.clone()) else { return };
        let id = thread_id.to_owned();
        let begun = cx.background_executor().spawn(async move {
            use anyhow::Context as _;
            let mut remote = github::remote(&project.path)?.context("This project has no GitHub remote.")?;
            if let Target::Link(owner, repo, _) = &target {
                (remote.owner, remote.repo) = (owner.clone(), repo.clone());
            }
            let (login, token) = match project.github_account {
                Some(login) if !matches!(target, Target::Link(..)) => (login.clone(), github::token(&login)?),
                _ => github::pick_account(&github::accounts()?, &remote).map(|(login, token, _)| (login, token))?,
            };
            let number = match target {
                Target::Number(n) | Target::Link(_, _, n) => n,
                _ => {
                    let branch = github::local_status(&project.path)?.branch.context("No branch is checked out.")?;
                    github::pull_request_of(&token, &remote, &branch)?
                        .with_context(|| format!("`{branch}` has no open pull request. Try /watch <number>."))?
                }
            };
            let mut watch = Watch::new(&remote, number, login);
            match known.filter(|k| k.same_as(&watch)) {
                // Again: go on from what was seen before it paused.
                Some(known) => {
                    watch = known;
                    (watch.paused, watch.sent) = (false, 0);
                }
                None => watch.begin()?,
            }
            anyhow::Ok(watch)
        });
        cx.spawn_in(window, async move |this, cx| {
            let begun = begun.await;
            let _ = this.update_in(cx, |w: &mut Workspace, window, cx| {
                let text = match begun {
                    Ok(watch) => {
                        let text = format!(
                            "Watching {} ({}). Failed checks, merge conflicts and comments from people with access to the repository are sent to the agent, which is asked to fix and push them. /watch off stops it.",
                            watch.reference(),
                            watch.status
                        );
                        w.state.watches.insert(id.clone(), watch);
                        w.save();
                        w.show_watch(&id, cx);
                        w.start_watching(window, cx);
                        text
                    }
                    Err(err) => format!("Can't watch it: {err:#}"),
                };
                w.say(&id, text, cx);
            });
        })
        .detach();
    }

    fn say(&self, thread_id: &str, text: String, cx: &mut Context<Self>) {
        if let Some(thread) = self.threads.get(thread_id) {
            thread.update(cx, |t, cx| t.tell(text, cx));
        }
    }

    /// Show in the thread what it watches.
    pub(super) fn show_watch(&self, thread_id: &str, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.get(thread_id) else { return };
        let watching = self.state.watches.get(thread_id).map(|w| {
            let status = if w.paused { "paused, /watch goes on" } else { w.status.as_str() };
            (SharedString::from(format!("#{}", w.number)), SharedString::from(format!("{}: {status}", w.reference())))
        });
        thread.update(cx, |t, cx| {
            if t.watching != watching {
                t.watching = watching;
                cx.notify();
            }
        });
    }

    /// Look now, then every minute for as long as something is watched.
    pub(super) fn start_watching(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Threads deleted here or on another machine.
        let threads: Vec<String> =
            self.state.watches.keys().filter(|id| self.state.thread(id).is_none()).cloned().collect();
        for id in threads {
            self.state.watches.remove(&id);
        }
        if self.state.watches.values().all(|w| w.paused) {
            self._watching = None;
            return;
        }
        // Dropping an earlier loop here stops it; this one takes over.
        self._watching = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(watches) = this.read_with(cx, |w, _| {
                    let known = w.state.watches.iter().filter(|(_, watch)| !watch.paused);
                    known
                        .filter_map(|(id, watch)| Some((id.clone(), watch.clone(), w.state.thread(id)?.0.path.clone())))
                        .collect::<Vec<_>>()
                }) else {
                    return;
                };
                if watches.is_empty() {
                    return;
                }
                for (id, before, dir) in watches {
                    let mut watch = before.clone();
                    let looked = cx.background_executor().spawn(async move {
                        let branch = github::local_status(&dir).ok().and_then(|s| s.branch);
                        let outcome = watch.check(branch.as_deref());
                        (watch, outcome)
                    });
                    let (watch, outcome) = looked.await;
                    // Offline, or GitHub is having a moment: nothing was taken in, so the next
                    // look finds it all.
                    let Ok(outcome) = outcome else { continue };
                    let done = this.update_in(cx, |w: &mut Workspace, window, cx| {
                        // Stopped or changed while looking: that look is void.
                        if w.state.watches.get(&id) == Some(&before) {
                            w.take_watch(&id, watch, outcome, window, cx);
                        }
                    });
                    if done.is_err() {
                        return;
                    }
                }
                let Ok(wait) = this
                    .update(cx, |_, cx| if crate::power_profile::power_saver(cx) { LOOK_POWER_SAVER } else { LOOK })
                else {
                    return;
                };
                cx.background_executor().timer(wait).await;
            }
        }));
    }

    /// Act on a look: tell the agent, tell the user, or stop.
    fn take_watch(
        &mut self,
        thread_id: &str,
        mut watch: Watch,
        outcome: Outcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut notes = outcome.notes;
        let before = self.state.watches.get(thread_id).cloned();
        if let Some(message) = outcome.message {
            // Not now (its account is blocked, its files are going back): the next look finds it
            // all again.
            let Some(thread) = self.ensure_thread(thread_id, window, cx) else { return };
            if thread.update(cx, |t, cx| t.refuses(cx)) {
                return;
            }
            let last = thread.read(cx).recent_requests(watch::IN_A_ROW);
            if watch.sent >= watch::IN_A_ROW && last.iter().all(|m| m.starts_with(watch::MARK)) {
                // As it was before this look, so what's new now still is once it goes on.
                watch = before.unwrap_or(watch);
                watch.paused = true;
                notes.push(format!(
                    "Paused watching {}: the agent was sent {} fixes in a row and it still needs work. /watch goes on.",
                    watch.reference(),
                    watch::IN_A_ROW
                ));
            } else {
                thread.update(cx, |t, cx| t.send(&message, cx));
                watch.sent += 1;
            }
        }
        if outcome.ended {
            self.state.watches.remove(thread_id);
        } else {
            self.state.watches.insert(thread_id.to_owned(), watch);
        }
        self.save();
        self.show_watch(thread_id, cx);
        if !notes.is_empty() {
            for note in &notes {
                self.say(thread_id, note.clone(), cx);
            }
            // Announced as something finished, which in each case it is.
            self.needs_you(thread_id, &ThreadNeedsYou { kind: AttentionKind::Finished, detail: notes.join(" ") }, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::open_quiet;
    use super::{Outcome, Target, Watch};
    use crate::agent::ScriptedAgent;
    use crate::store::State;
    use crate::watch::{IN_A_ROW, MARK};
    use gpui_kit::{TestAppContext, VisualTestContext};

    #[gpui_kit::test]
    fn a_watch_wakes_the_agent_pauses_when_it_goes_in_circles_and_ends(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        let thread = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        let (agent, _events) = ScriptedAgent::start(vec![]);
        thread.update(cx, |t, _| t.attach_scripted(agent));
        let watch = {
            let mut watch = Watch::default();
            (watch.owner, watch.repo, watch.number) = ("o".into(), "r".into(), 12);
            watch
        };
        let look = |message: Option<String>, ended: bool, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |w, window, cx| {
                let watch = w.state.watches.get(&id).unwrap_or(&watch).clone();
                w.take_watch(&id, watch, Outcome { message, notes: vec![], ended }, window, cx)
            });
            thread.update(cx, |t, cx| {
                t.handle(
                    crate::agent::AgentEvent::TurnFinished {
                        cost_usd: None,
                        process_total_usd: None,
                        duration_ms: None,
                        is_error: false,
                        error: None,
                    },
                    cx,
                )
            });
        };
        look(None, false, cx);
        assert!(thread.read_with(cx, |t, _| t.is_fresh()), "nothing new, nothing sent");
        assert_eq!(thread.read_with(cx, |t, _| t.watching.clone().unwrap().0), "#12");
        for n in 0..IN_A_ROW + 1 {
            look(Some(format!("{MARK} o/r#12.] fix {n}")), false, cx);
        }
        let sent = thread.read_with(cx, |t, _| t.recent_requests(20));
        assert_eq!(sent.len(), IN_A_ROW, "{sent:?}");
        assert!(State::load(&paths).unwrap().watches[&id].paused);

        // A word from the user, and it may go on.
        thread.update(cx, |t, cx| t.send("Try it another way", cx));
        look(Some(format!("{MARK} o/r#12.] once more")), false, cx);
        assert_eq!(thread.read_with(cx, |t, _| t.recent_requests(20)).len(), IN_A_ROW + 2);

        // Turned away: nothing is taken in, so it comes again.
        thread.update(cx, |t, _| t.held = true);
        let known = workspace.read_with(cx, |w, _| w.state.watches[&id].clone());
        workspace.update_in(cx, |w, window, cx| {
            let mut looked = known.clone();
            looked.status = "1 check failed".into();
            let outcome = Outcome { message: Some(format!("{MARK} o/r#12.] later")), notes: vec![], ended: false };
            w.take_watch(&id, looked, outcome, window, cx);
            assert_eq!(w.state.watches[&id], known);
        });
        thread.update(cx, |t, _| t.held = false);
        // Archived: its agent isn't to be woken anymore.
        workspace.update_in(cx, |w, window, cx| w.set_archived(&id, true, window, cx));
        assert!(workspace.read_with(cx, |w, _| w.state.watches.is_empty()));
        workspace.update_in(cx, |w, window, cx| w.set_archived(&id, false, window, cx));
        look(None, true, cx);
        assert!(workspace.read_with(cx, |w, _| w.state.watches.is_empty()));
        assert!(thread.read_with(cx, |t, _| t.watching.is_none()));
        workspace.update_in(cx, |w, window, cx| w.watch(&id, Target::Off, window, cx));
    }
}
