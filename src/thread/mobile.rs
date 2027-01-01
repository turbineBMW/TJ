use super::*;
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};

/// The end of a text that fits in the budget, and whether that leaves some of it out.
fn ending(text: &str, budget: usize) -> (&str, bool) {
    let start = text.ceil_char_boundary(text.len().saturating_sub(budget.min(32000)));
    (&text[start..], start > 0)
}

impl ThreadView {
    fn mobile_request(&self) -> Option<(usize, &ApprovalRow)> {
        self.rows.iter().enumerate().find_map(|(i, row)| match row {
            Row::Approval(a) if a.outcome.is_none() => Some((i, a)),
            _ => None,
        })
    }
    pub(crate) fn mobile_pending(&self) -> Option<Value> {
        self.mobile_request().map(|(i,a)|json!({"key":format!("{}-{i}",a.request.id),"kind":match a.kind{
            ApprovalKind::Question(_)=>"question",ApprovalKind::Plan(_)=>"plan",ApprovalKind::Elicitation(_)=>"input",ApprovalKind::Tool=>"approval"
        }}))
    }
    /// A tool call as the card the desktop draws.
    fn mobile_tool(&self, tool: &ToolRow, budget: usize) -> Value {
        let sub = tool.subagent.as_ref();
        let (label, summary, now) = self.tool_header(tool);
        let warning =
            tool.shared.as_ref().map(|s| format!("{} also changed {}, which wasn't committed yet.", s.with, s.file));
        let call = tool_card::phone::Call {
            name: &tool.name,
            input: &tool.input,
            summary,
            status: Some(tool.status),
            output: tool.output.as_deref(),
            took: tool.took,
            label,
            now,
            warning,
            pictures: tool.images.len(),
            details: sub.map(|s| (s.log.join("\n"), s.summary.clone())),
        };
        tool_card::phone::card(&call, budget)
    }

    /// The call an approval is about, as a card without a status.
    fn mobile_requested(&self, request: &PermissionRequest) -> Value {
        let (name, input) = (request.tool_name.as_str(), &request.input);
        let call = tool_card::phone::Call {
            name,
            input,
            summary: tool_card::header_summary(name, input, &tool_summary(name, input), &self.project_dir()),
            status: None,
            output: None,
            took: None,
            label: None,
            now: None,
            warning: None,
            pictures: 0,
            details: None,
        };
        tool_card::phone::card(&call, tool_card::phone::PART_LIMIT)
    }

    /// A request that was answered, or waits behind another one.
    fn mobile_asked(&self, a: &ApprovalRow) -> Value {
        let tool = &a.request.tool_name;
        let outcome = a.outcome.as_deref().unwrap_or("Waiting");
        let agent = self.agent_kind.label();
        let (title, text, questions) = match &a.kind {
            ApprovalKind::Question(card) => {
                let questions = card.questions.iter().map(|q| json!({"header":q.header,"question":q.question}));
                (format!("{agent} asked"), None, questions.collect::<Vec<_>>())
            }
            ApprovalKind::Plan(_) => (format!("{agent}'s plan"), a.request.input["plan"].as_str(), Vec::new()),
            ApprovalKind::Elicitation(card) => {
                let title = card.title.clone().unwrap_or_else(|| format!("{} needs your input", card.server));
                (title, Some(card.message.as_str()), Vec::new())
            }
            ApprovalKind::Tool => {
                (format!("{agent} wanted to use {}", tool_card::title(tool)), a.request.description.as_deref(), vec![])
            }
        };
        let kind = match a.kind {
            ApprovalKind::Question(_) => "question",
            ApprovalKind::Plan(_) => "plan",
            ApprovalKind::Elicitation(_) => "input",
            ApprovalKind::Tool => "approval",
        };
        let call = matches!(a.kind, ApprovalKind::Tool)
            .then(|| truncate(&tool_summary(tool, &a.request.input), 2000))
            .filter(|call| Some(call.as_str()) != text);
        let text = text.map(|t| truncate(t, tool_card::phone::PART_LIMIT));
        json!({"kind":kind,"title":title,"text":text,"call":call,"questions":questions,"outcome":outcome})
    }

    /// A row with what its card shows, for a phone that draws cards.
    fn mobile_card(&self, ix: usize, budget: usize) -> Option<Value> {
        Some(match &self.rows[ix] {
            Row::User(_, s, images) => {
                let (text, truncated) = ending(s, budget);
                json!({"role":"You","text":text,"truncated":truncated,"pictures":images.len()})
            }
            Row::Assistant(a) => {
                let (body, summary) = match &a.summary {
                    Some((at, card)) => {
                        let items = summary::parse(&a.raw[*at..]);
                        let items = items.iter().map(|i| json!({"kind":i.kind.label(),"text":i.text}));
                        (a.raw[..*at].trim_end(), json!({"items":items.collect::<Vec<_>>(),"at":card.at()}))
                    }
                    None => (a.raw.as_str(), Value::Null),
                };
                let (text, truncated) = ending(body, budget);
                json!({"role":"Agent","text":text,"truncated":truncated,"summary":summary})
            }
            Row::Notice(kind, s) => {
                let tone = match kind {
                    NoticeKind::Info => "info",
                    NoticeKind::Warning => "warning",
                    NoticeKind::Error => "error",
                };
                let (text, truncated) = ending(s, budget);
                json!({"role":"TJ","text":text,"truncated":truncated,"tone":tone})
            }
            Row::Tool(t) => json!({"role":t.name,"text":"","card":self.mobile_tool(t, budget)}),
            // The one being asked now comes as `request`.
            Row::Approval(_) if self.mobile_request().is_some_and(|(open, _)| open == ix) => return None,
            Row::Approval(a) => json!({"role":a.request.tool_name,"text":"","asked":self.mobile_asked(a)}),
            Row::Footer(s) => json!({"role":"Footer","text":s.as_ref()}),
        })
    }

    /// The newest rows within the budget. Phones from before cards get plain text.
    pub(crate) fn mobile_rows(&self, cards: bool) -> Value {
        let mut budget = 96000usize;
        let mut rows = Vec::new();
        for (ix, row) in self.rows.iter().enumerate().rev().take(100) {
            if cards {
                let Some(mut row) = self.mobile_card(ix, budget) else { continue };
                row["ix"] = json!(ix);
                budget = budget.saturating_sub(row.to_string().len());
                rows.push(row);
                if budget == 0 {
                    break;
                }
                continue;
            }
            let (role, text) = match row {
                Row::User(_, s, _) => ("You", s.as_ref()),
                Row::Assistant(a) => ("Agent", a.raw.as_str()),
                Row::Notice(_, s) => ("TJ", s.as_ref()),
                Row::Tool(t) => (t.name.as_str(), t.output.as_deref().unwrap_or(&t.summary)),
                Row::Approval(a) => (a.request.tool_name.as_str(), a.outcome.as_deref().unwrap_or("Waiting")),
                Row::Footer(_) => continue,
            };
            let (text, truncated) = ending(text, budget);
            rows.push(json!({"role":role,"text":text,"truncated":truncated}));
            budget -= text.len();
            if budget == 0 {
                break;
            }
        }
        rows.reverse();
        // The phone offers these as menus instead of asking for a typed model id or effort level.
        let models = self
            .menus
            .models
            .iter()
            .map(|m| json!({"value":m.value,"name":m.name,"efforts":m.efforts}))
            .collect::<Vec<_>>();
        let mut detail = json!({"rows":rows,"model":self.model_label(),"cost":self.cost(),"pending":self.mobile_pending(),
            "request":self.mobile_request().map(|(_,a)|&a.request),"models":models,
            "choice":self.model_choice,"effort":self.effort});
        if cards {
            let request = self.mobile_request().filter(|(_, a)| matches!(a.kind, ApprovalKind::Tool));
            detail["request_card"] = json!(request.map(|(_, a)| self.mobile_requested(&a.request)));
            // What it's doing, as the line above the desktop's prompt says it.
            let mut latest = self.rows.iter().rev().map_while(|row| match row {
                Row::Tool(t) => Some(t),
                _ => None,
            });
            // Calls can run side by side, and the last one may be done first.
            let doing = latest.find(|t| t.status == ToolStatus::Running);
            detail["doing"] = json!(doing.map(|t| crate::working::tool_status(&t.name)));
        }
        detail
    }
    pub(crate) fn mobile_action(&mut self, op: &str, text: &str, b: &Value, cx: &mut Context<Self>) -> Result<()> {
        match op {
            "model" => self.set_model_choice((!text.is_empty()).then(|| text.to_owned()), cx),
            "effort" => self.set_effort((!text.is_empty()).then(|| text.to_owned()), cx),
            "send" => {
                ensure!(!text.is_empty(), "Empty prompt");
                if let Some(reason) = self.live_block_reason(cx) {
                    anyhow::bail!("{reason}")
                }
                self.send(text, cx)
            }
            "stop" => {
                ensure!(self.status != Status::Idle, "Already idle");
                self.interrupt(cx)
            }
            "answer" => {
                let (ix, a) = self.mobile_request().context("Already resolved")?;
                ensure!(self.mobile_pending().unwrap()["key"] == b["key"], "Request changed");
                let decision = match (&a.kind, b["choice"].as_str()) {
                    (ApprovalKind::Tool, Some("approve")) => Decision::Approve,
                    (ApprovalKind::Plan(_), Some("approve")) => Decision::StartPlan { accept_edits: false },
                    (ApprovalKind::Question(_), Some("answer")) => {
                        let answers: std::collections::BTreeMap<String, String> =
                            serde_json::from_value(b["answers"].clone())?;
                        let questions = a.request.input["questions"].as_array().context("Invalid question")?;
                        ensure!(
                            !questions.is_empty()
                                && questions.iter().all(|q| q["question"]
                                    .as_str()
                                    .and_then(|s| answers.get(s))
                                    .is_some_and(|s| !s.trim().is_empty())),
                            "Answer all questions"
                        );
                        Decision::Answer { answers }
                    }
                    (ApprovalKind::Elicitation(_), Some("decline")) => {
                        Decision::Elicit { action: crate::agent::ElicitAction::Decline, content: None }
                    }
                    (_, Some("decline")) => Decision::Decline { feedback: None },
                    _ => anyhow::bail!("Invalid response"),
                };
                self.decide(ix, decision, cx)
            }
            _ => anyhow::bail!("Unknown action"),
        }
        Ok(())
    }
}
