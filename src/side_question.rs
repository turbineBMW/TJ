//! `/btw`: a question on the side. The agent answers from the conversation so far, without tools,
//! even while it works, and neither the question nor the answer joins the conversation.
//!
//! The questions are the thread's ([`crate::thread::ThreadView`]), so closing the dialog keeps
//! them until TJ closes; this is the dialog that shows them.
use gpui_kit::{
    assets::IconName,
    base::{h_flex, v_flex},
    component::{
        ActiveTheme as _, Sizable as _, WindowExt as _,
        button::Button,
        input::{Input, InputEvent, InputState},
        text::{TextView, TextViewState},
    },
    prelude::FluentBuilder as _,
    *,
};

use crate::{agent::SlashCommand, thread::ThreadView};

/// Earlier answers sent along with a new question, newest first, so it can follow on from them.
const RECENT: usize = 5;

pub struct SideQuestion {
    /// What the agent answers it by.
    pub id: String,
    pub question: String,
    /// `None` while the agent is answering.
    pub answer: Option<Result<String, String>>,
    pub text: Entity<TextViewState>,
}

pub fn command() -> SlashCommand {
    SlashCommand {
        name: "btw".into(),
        description: "Ask a side question without adding to the conversation".into(),
        argument_hint: "[question]".into(),
    }
}

/// The question after `/btw`, empty when there's none; `None` when it's something else.
pub fn parse(typed: &str) -> Option<&str> {
    let (name, question) = typed.split_once(char::is_whitespace).unwrap_or((typed, ""));
    name.eq_ignore_ascii_case("/btw").then_some(question.trim())
}

/// Each side question stands alone for the agent, so it's given the ones before it.
pub fn with_earlier(question: &str, earlier: &[SideQuestion]) -> String {
    let mut recent: Vec<String> = earlier
        .iter()
        .rev()
        .filter_map(|q| match &q.answer {
            Some(Ok(answer)) => Some(format!("Question: {}\nYour answer: {answer}", q.question)),
            _ => None,
        })
        .take(RECENT)
        .collect();
    if recent.is_empty() {
        return question.to_string();
    }
    recent.reverse();
    format!("Side questions so far:\n\n{}\n\nNow answer this one: {question}", recent.join("\n\n"))
}

pub struct SideQuestions {
    thread: WeakEntity<ThreadView>,
    input: Entity<InputState>,
    scroll: ScrollHandle,
    shown: usize,
    _subscriptions: [Subscription; 2],
}

impl SideQuestions {
    fn new(thread: &Entity<ThreadView>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Ask about this conversation"));
        let subscriptions = [
            cx.subscribe_in(&input, window, |v: &mut Self, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    v.ask(window, cx);
                }
            }),
            cx.observe(thread, |_, _, cx| cx.notify()),
        ];
        Self { thread: thread.downgrade(), input, scroll: ScrollHandle::new(), shown: 0, _subscriptions: subscriptions }
    }

    fn ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let question = self.input.read(cx).value().trim().to_string();
        if question.is_empty() {
            return;
        }
        self.input.update(cx, |i, cx| i.set_value("", window, cx));
        let _ = self.thread.update(cx, |t, cx| t.ask_on_the_side(&question, cx));
    }

    /// Put the latest answer in the prompt box as a chip, for the next message to carry.
    fn add_to_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let latest = self.thread.read_with(cx, |t, _| {
            t.side_questions().iter().rev().find_map(|q| match &q.answer {
                Some(Ok(answer)) => Some((q.question.clone(), answer.clone())),
                _ => None,
            })
        });
        let Ok(Some((question, answer))) = latest else { return };
        window.close_dialog(cx);
        let _ = self.thread.update(cx, |t, cx| {
            let text = format!("From a side question I asked you.\n\nQuestion: {question}\n\nYour answer: {answer}");
            t.add_quote(IconName::MessageCircle, format!("btw: {}", short(&question)), text, window, cx);
        });
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if !k.modifiers.alt || k.modifiers.control || k.modifiers.platform {
            return;
        }
        let page = self.scroll.bounds().size.height * 0.8;
        match k.key.as_str() {
            "a" if !event.is_held => self.add_to_prompt(window, cx),
            "up" => self.scroll_by(page, cx),
            "down" => self.scroll_by(-page, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn scroll_by(&mut self, by: Pixels, cx: &mut Context<Self>) {
        let mut offset = self.scroll.offset();
        offset.y = (offset.y + by).clamp(-self.scroll.max_offset().y, px(0.));
        self.scroll.set_offset(offset);
        cx.notify();
    }
}

fn short(question: &str) -> String {
    let mut chars = question.chars();
    let start: String = chars.by_ref().take(40).collect();
    if chars.next().is_some() { format!("{}…", start.trim_end()) } else { start }
}

impl Render for SideQuestions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, bubble) = (theme.muted_foreground, theme.danger, theme.muted);
        let Some(thread) = self.thread.upgrade() else { return div().into_any_element() };
        let questions = thread.read(cx).side_questions();
        let settled = questions.iter().filter(|q| q.answer.is_some()).count();
        // A new question or answer comes into view; reading back up is otherwise left alone.
        if self.shown != questions.len() + settled {
            self.shown = questions.len() + settled;
            self.scroll.scroll_to_bottom();
        }
        let answered = questions.iter().any(|q| matches!(q.answer, Some(Ok(_))));
        let entries: Vec<AnyElement> = questions
            .iter()
            .map(|q| {
                v_flex()
                    .gap_2()
                    .child(div().px_3().py_2().rounded_md().bg(bubble).child(q.question.clone()))
                    .child(match &q.answer {
                        None => div().text_color(muted).child("Answering…").into_any_element(),
                        Some(Ok(_)) => TextView::new(&q.text).selectable(true).into_any_element(),
                        Some(Err(err)) => div().text_color(danger).child(err.clone()).into_any_element(),
                    })
                    .into_any_element()
            })
            .collect();
        v_flex()
            .gap_3()
            .text_sm()
            .capture_key_down(cx.listener(Self::key))
            .when(!entries.is_empty(), |el| {
                el.child(
                    v_flex()
                        .id("side-questions")
                        .gap_4()
                        .max_h(window.viewport_size().height * 0.6)
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .pr_2()
                        .children(entries),
                )
            })
            .child(Input::new(&self.input))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(muted)
                            .child("Enter asks · Alt+↑/↓ scroll · Esc closes · Not added to the conversation"),
                    )
                    .when(answered, |el| {
                        el.child(
                            Button::new("side-to-prompt")
                                .small()
                                .outline()
                                .label("Add answer to prompt · Alt+A")
                                .on_click(cx.listener(|v, _, window, cx| v.add_to_prompt(window, cx))),
                        )
                    }),
            )
            .into_any_element()
    }
}

pub fn open(thread: &Entity<ThreadView>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| SideQuestions::new(thread, window, cx));
    let shown = view.clone();
    window.open_dialog(cx, move |dialog, window, _| {
        dialog
            .w((window.viewport_size().width * 0.9).min(px(720.)))
            .title("By the way")
            .on_ok(|_, _, _| false)
            .child(shown.clone())
    });
    view.update(cx, |v, cx| v.input.update(cx, |i, cx| i.focus(window, cx)));
}

#[cfg(test)]
mod tests {
    use super::{parse, short};

    #[test]
    fn btw_is_a_word_of_its_own() {
        assert_eq!(parse("/btw what's  this?"), Some("what's  this?"));
        assert_eq!(parse("/BTW\nwhy"), Some("why"));
        assert_eq!(parse("/btw"), Some(""));
        assert_eq!(parse("/btwx y"), None);
        assert_eq!(parse("say /btw"), None);
    }

    #[test]
    fn a_long_question_is_cut_on_a_character() {
        assert_eq!(short("Why?"), "Why?");
        assert_eq!(short(&"é".repeat(50)), format!("{}…", "é".repeat(40)));
    }
}
