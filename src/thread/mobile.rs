use super::*;
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};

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
    pub(crate) fn mobile_rows(&self) -> Value {
        let mut budget = 96000;
        let mut rows = Vec::new();
        for row in self.rows.iter().rev().take(100) {
            let (role, text) = match row {
                Row::User(_, s, _) => ("You", s.as_ref()),
                Row::Assistant(a) => ("Agent", a.raw.as_str()),
                Row::Notice(_, s) => ("TJ", s.as_ref()),
                Row::Tool(t) => (t.name.as_str(), t.output.as_deref().unwrap_or(&t.summary)),
                Row::Approval(a) => (a.request.tool_name.as_str(), a.outcome.as_deref().unwrap_or("Waiting")),
                Row::Footer(_) => continue,
            };
            let start = text.ceil_char_boundary(text.len().saturating_sub(budget.min(32000)));
            rows.push(json!({"role":role,"text":&text[start..],"truncated":start>0}));
            budget -= text.len() - start;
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
        json!({"rows":rows,"model":self.model_label(),"cost":self.cost(),"pending":self.mobile_pending(),
            "request":self.mobile_request().map(|(_,a)|&a.request),"models":models,
            "choice":self.model_choice,"effort":self.effort})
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
