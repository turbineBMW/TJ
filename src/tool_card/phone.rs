//! A tool card as data, for the phone app to draw: the same title, summary, badge and body as
//! [`super::render`] lays out, cut to what is worth sending.
use serde_json::{Value, json};

use super::*;

/// The most text one part of a card sends, in bytes.
pub const PART_LIMIT: usize = 12_000;

/// What a phone draws of a call, in the card's own terms.
pub struct Call<'a> {
    pub name: &'a str,
    pub input: &'a Value,
    pub summary: String,
    /// `None` for a call that waits for the user's approval.
    pub status: Option<ToolStatus>,
    pub output: Option<&'a str>,
    pub took: Option<Duration>,
    pub label: Option<String>,
    pub now: Option<String>,
    pub warning: Option<String>,
    pub pictures: usize,
    /// A subagent's log and report, in place of the tool's own body.
    pub details: Option<(String, Option<String>)>,
}

/// The icon's file name in the Lucide set, which the phone has its own copy of.
fn slug(icon: IconName) -> String {
    let path = icon.path();
    path.rsplit('/').next().unwrap_or_default().trim_end_matches(".svg").to_owned()
}

/// The start of a text, up to `limit` bytes.
fn head(text: &str, limit: usize) -> String {
    clean_with_limit(text, Some(limit))
}

/// The end of a text, up to `limit` bytes and from the start of a line, since what a command
/// printed last is what tells how it went.
fn tail(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return clean(text);
    }
    let rest = &text[text.ceil_char_boundary(text.len() - limit)..];
    let rest = rest.split_once('\n').map_or(rest, |(_, lines)| lines);
    format!("…\n{}", clean(rest))
}

fn text(tone: &str, text: String) -> Option<Value> {
    (!text.trim().is_empty()).then(|| json!({"type":"text","tone":tone,"text":text}))
}

/// A unified list of lines: `-` removed, `+` added and a space for the same.
fn diff(old: &str, new: &str, limit: usize) -> Value {
    let lines = line_diff(&head(old, limit), &head(new, limit));
    let mut out = String::new();
    for (op, line) in lines.iter().take(LINE_LIMIT) {
        out.push(match op {
            Diff::Removed => '-',
            Diff::Added => '+',
            Diff::Same => ' ',
        });
        out.push_str(line);
        out.push('\n');
    }
    json!({"type":"diff","text":out.trim_end_matches('\n'),"more":lines.len().saturating_sub(LINE_LIMIT)})
}

fn finding(finding: &Value, limit: usize) -> Value {
    let get = |k: &str| finding[k].as_str().filter(|s| !s.trim().is_empty());
    let place = match (get("file"), finding["line"].as_i64()) {
        (Some(file), Some(line)) => Some(format!("{file}:{line}")),
        (file, _) => file.map(str::to_owned),
    };
    let tags: Vec<_> =
        ["category", "verdict", "outcome"].into_iter().filter_map(get).map(|t| t.replace('_', " ")).collect();
    json!({"type":"finding","severity":get("severity"),"place":place,"tags":tags.join(" · ").to_lowercase(),
        "text":head(get("summary").or(get("short_summary")).unwrap_or_default(), limit),
        "why":get("failure_scenario").map(|s| head(s, limit))})
}

/// The body shaped for the tool, as the desktop's `tool_body` and `shell_card_body` shape it.
fn parts(call: &Call, limit: usize) -> Vec<Value> {
    let input = call.input;
    let field = |key: &str| input[key].as_str().unwrap_or_default();
    let list = |key: &str| input[key].as_array().map(Vec::as_slice).unwrap_or_default();
    let failed = call.status == Some(ToolStatus::Failed);
    let output = call.output.unwrap_or_default();
    let dim = if failed { "error" } else { "dim" };
    let error = || text("error", if failed { head(output, limit) } else { String::new() });
    if let Some((log, report)) = &call.details {
        let report = report.as_ref().map(|r| json!({"type":"prose","text":head(r, limit)}));
        return [text("dim", tail(log, limit)), report].into_iter().flatten().collect();
    }
    match call.name {
        name if is_terminal(name) => [
            text("dim", field("cwd").to_owned()),
            command(input).map(|c| json!({"type":"command","text":head(c, limit)})),
            text(dim, tail(output, limit)).map(|mut out| {
                // A preview shows the last lines.
                out["end"] = json!(true);
                out
            }),
        ]
        .into_iter()
        .flatten()
        .collect(),
        "Guardian Review" => {
            let facts = match output.split_once("\nRationale: ") {
                Some((facts, _)) => head(facts, limit),
                None if output.trim().is_empty() => {
                    head(&arguments(&input["action"]).unwrap_or_else(|| call.summary.clone()), limit)
                }
                None => head(output, limit),
            };
            let cwd = input["action"]["cwd"].as_str().unwrap_or_default();
            [text("dim", cwd.to_owned()), text("text", facts)].into_iter().flatten().collect()
        }
        "Edit" => {
            let all = (input["replace_all"] == true).then(|| "every occurrence".to_owned());
            let change = diff(field("old_string"), field("new_string"), limit);
            [Some(change), text("dim", all.unwrap_or_default()), error()].into_iter().flatten().collect()
        }
        "MultiEdit" => {
            let get = |e: &Value, k: &str| e[k].as_str().unwrap_or_default().to_owned();
            let changes = list("edits").iter().map(|e| diff(&get(e, "old_string"), &get(e, "new_string"), limit));
            changes.chain(error()).collect()
        }
        "Write" | "NotebookEdit" => {
            let content = input["content"].as_str().unwrap_or_else(|| field("new_source"));
            [Some(json!({"type":"code","text":head(content, limit)})), error()].into_iter().flatten().collect()
        }
        "TodoWrite" => {
            let items = list("todos").iter().map(|t| json!({"status":t["status"],"text":t["content"]}));
            vec![json!({"type":"todos","items":items.collect::<Vec<_>>()})]
        }
        "Read" => text(dim, head(output, limit)).into_iter().collect(),
        "ReportFindings" => {
            let found = findings(input);
            let none = found.is_empty().then(|| text("dim", "No findings.".into())).flatten();
            none.into_iter().chain(found.iter().map(|f| finding(f, limit))).chain(error()).collect()
        }
        _ => [
            text("text", head(&arguments(input).unwrap_or_default(), limit)),
            // Laying out JSON needs all of it, so only what fits is.
            text(dim, if output.len() <= limit { clean(&pretty_json(output)) } else { head(output, limit) }),
        ]
        .into_iter()
        .flatten()
        .collect(),
    }
}

/// The card, with at most about `budget` bytes of body.
pub fn card(call: &Call, budget: usize) -> Value {
    let (family, icon) = kind(call.name);
    let review = (call.name == "Guardian Review").then(|| &call.input["review"]);
    let output = call.output.unwrap_or_default();
    let badge = match call.name {
        "Guardian Review" if call.status == Some(ToolStatus::Running) => Some("Reviewing".to_owned()),
        "Guardian Review" => verdict(&call.input["review"], output),
        "Bash" | "exec_command" | "Grep" | "WebSearch" | "WebFetch" => call.took.map(took_label),
        _ => None,
    };
    let mut left = budget;
    let mut body = parts(call, budget.min(PART_LIMIT));
    let whole = body.len();
    // Many small edits or findings can add up to more than one long text.
    let mut first = true;
    body.retain(|part| {
        let size = part.to_string().len();
        let fits = std::mem::take(&mut first) || size <= left;
        left = if fits { left.saturating_sub(size) } else { 0 };
        fits
    });
    json!({
        "icon":slug(icon),"family":format!("{family:?}").to_lowercase(),"title":title(call.name),
        "summary":head(&first_line(&call.summary), 300),"badge":badge,"label":call.label,"now":call.now,
        "status":call.status.map(|s| format!("{s:?}").to_lowercase()),"open":opens_by_default(call.name),
        "why":review.and_then(|r| rationale(r, output)).map(|w| head(w, 2_000)),"warning":call.warning,
        "pictures":call.pictures,"parts":body,"left_out":whole - body.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::{Call, PART_LIMIT, ToolStatus, card, kind, slug, tail};
    use serde_json::{Value, json};
    use std::time::Duration;

    fn call<'a>(name: &'a str, input: &'a Value, output: Option<&'a str>) -> Call<'a> {
        let status = Some(ToolStatus::Done);
        let took = Some(Duration::from_secs(3));
        let (label, now, warning, details) = (None, None, None, None);
        Call { name, input, summary: "s".into(), status, output, took, label, now, warning, pictures: 0, details }
    }

    #[test]
    fn a_command_keeps_the_end_of_its_output() {
        let input = json!({"command":"make"});
        let long = "a line\n".repeat(5_000) + "\u{1b}[31mfailed\u{1b}[0m";
        let card = card(&call("Bash", &input, Some(&long)), 50_000);
        assert_eq!((&card["title"], &card["family"]), (&json!("Terminal"), &json!("shell")));
        assert_eq!((&card["badge"], &card["status"]), (&json!("Took 3.0s"), &json!("done")));
        assert_eq!(card["parts"][0], json!({"type":"command","text":"make"}));
        let out = card["parts"][1]["text"].as_str().unwrap();
        assert!(out.starts_with("…\na line") && out.ends_with("\nfailed") && out.len() <= PART_LIMIT + 10);
        assert!(tail(&"é".repeat(PART_LIMIT), 101).len() < 110);
    }

    #[test]
    fn edits_are_diffs_and_say_only_what_went_wrong() {
        let input = json!({"file_path":"/p/a","old_string":"a\nb","new_string":"a\nc"});
        let mut edit = call("Edit", &input, Some("updated"));
        assert_eq!(card(&edit, 9_000)["parts"], json!([{"type":"diff","text":" a\n-b\n+c","more":0}]));
        edit.status = Some(ToolStatus::Failed);
        assert_eq!(card(&edit, 9_000)["parts"][1], json!({"type":"text","tone":"error","text":"updated"}));
        edit.status = None;
        assert_eq!(card(&edit, 9_000)["status"], Value::Null);
    }

    #[test]
    fn a_body_stays_within_its_budget() {
        let edits = vec![json!({"old_string":"x".repeat(3_000),"new_string":"y"}); 20];
        let input = json!({"edits":edits});
        let card = card(&call("MultiEdit", &input, None), 20_000);
        assert!(card.to_string().len() < 30_000, "{}", card.to_string().len());
        assert!(card["left_out"].as_u64().unwrap() > 0);
    }

    /// The app has its own copies of the icons, so a tool added here needs its icon there.
    #[test]
    fn the_android_app_has_every_tool_icon() {
        let source = include_str!("../tool_card.rs");
        let table = source.split_once("pub fn kind(name").unwrap().1.split_once("\n}\n").unwrap().0;
        let names = table.lines().filter_map(|l| l.split_once("=>")).flat_map(|(names, _)| names.split('"'));
        let app = include_str!("../../android/src/main/java/dev/turbinebmw/tj/Lucide.kt");
        let mut checked = 0;
        for name in names.chain(["mcp__x__y", "SomethingNew"]) {
            let icon = slug(kind(name).1);
            assert!(app.contains(&format!("\"{icon}\" to")), "{name}: Lucide.kt has no {icon}");
            checked += 1;
        }
        assert!(checked > 50, "the table wasn't read");
    }
}
