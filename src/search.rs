//! Searching what was said in threads: the query, how it matches text, and the text of every
//! saved transcript. The search dialog is `search_view.rs`; the find bar inside a thread is
//! `thread/find.rs`. Both match with [`Query`], so a result opens on the same match.
//!
//! Only what people read is searched: the user's messages, the agent's replies, plans and
//! questions. That is a few percent of a transcript (the rest is tool output), so its lines are
//! told apart by how they start, and only those are parsed. The extracted text stays in memory,
//! and a file is read again when its size or modification time changes.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::Value;

use crate::agent::AgentEvent;
use crate::store::Record;

/// How many results one thread may take; the last one says how many more it has.
const HITS_PER_THREAD: usize = 3;
/// How many results are listed in all.
const MAX_HITS: usize = 200;
/// Words further apart than this (in bytes) are a weak match, listed after the others.
const CLOSE: usize = 200;
/// Characters of a snippet, and how many of them may come before the match.
const SNIPPET: usize = 220;
const SNIPPET_LEAD: usize = 50;
/// Threads reading transcripts at once.
const READERS: usize = 6;

// ---------- matching ----------

/// Text with case and spacing evened out, and the way back to the original's byte offsets.
/// Folding can change a character's length (`İ`, `ß`), and runs of whitespace become one space.
#[derive(Debug, Default)]
pub struct Folded {
    text: String,
    /// Where a character became none, several, or one of another length, in order.
    shifts: Vec<Shift>,
}

#[derive(Debug)]
struct Shift {
    folded: Range<usize>,
    original: Range<usize>,
}

impl Folded {
    pub fn new(original: &str) -> Self {
        let mut folded = Self { text: String::with_capacity(original.len()), shifts: Vec::new() };
        let mut after_space = false;
        for (at, c) in original.char_indices() {
            let start = folded.text.len();
            let space = c.is_whitespace();
            match c {
                _ if space && after_space => {}
                _ if space => folded.text.push(' '),
                _ if c.is_ascii() => folded.text.push(c.to_ascii_lowercase()),
                'ß' | 'ẞ' => folded.text.push_str("ss"),
                'ς' => folded.text.push('σ'),
                '’' | '‘' => folded.text.push('\''),
                _ => folded.text.extend(c.to_lowercase()),
            }
            after_space = space;
            let end = folded.text.len();
            // `ß` is as long as the two letters it becomes, so length alone doesn't tell.
            if end - start != c.len_utf8() || (!c.is_ascii() && folded.text[start..].chars().count() != 1) {
                folded.shifts.push(Shift { folded: start..end, original: at..at + c.len_utf8() });
            }
        }
        folded
    }

    /// The original's range for a range of the folded text, widened to whole characters.
    fn original(&self, range: Range<usize>) -> Range<usize> {
        let start = match self.shifts[..self.shifts.partition_point(|s| s.folded.start <= range.start)].last() {
            Some(s) if range.start < s.folded.end => s.original.start,
            Some(s) => s.original.end + (range.start - s.folded.end),
            None => range.start,
        };
        let end = match self.shifts[..self.shifts.partition_point(|s| s.folded.start < range.end)].last() {
            Some(s) if range.end <= s.folded.end => s.original.end,
            Some(s) => s.original.end + (range.end - s.folded.end),
            None => range.end,
        };
        start..end
    }
}

/// What to look for: words and `"quoted phrases"`, all of which a message must hold, in any case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    terms: Vec<String>,
}

/// Where a query is in a message, in byte offsets of its original text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    /// Every place a term is, in order.
    pub ranges: Vec<Range<usize>>,
    /// The shortest stretch holding every term.
    pub best: Range<usize>,
}

impl Query {
    pub fn parse(text: &str) -> Self {
        let mut terms = Vec::new();
        // Every other piece is inside quotes; one still being typed runs to the end.
        for (ix, piece) in text.split(['"', '“', '”']).enumerate() {
            // Replies are searched as they're shown, without the backticks around code.
            let piece = Folded::new(&piece.replace('`', "")).text;
            let mut add = |term: &str| {
                if !term.is_empty() && !terms.iter().any(|t| t == term) {
                    terms.push(term.to_string());
                }
            };
            if ix % 2 == 1 { add(piece.trim()) } else { piece.split_whitespace().for_each(add) }
        }
        Self { terms }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// Whether it's one word or phrase, so each place it's in is a match of its own.
    pub fn is_single(&self) -> bool {
        self.terms.len() == 1
    }

    /// Whether every term is in `text`.
    fn holds(&self, text: &Folded) -> bool {
        !self.is_empty() && self.terms.iter().all(|term| text.text.contains(term.as_str()))
    }

    /// Where the terms are in `text`, if they're all there.
    pub fn find(&self, text: &Folded) -> Option<Match> {
        if !self.holds(text) {
            return None;
        }
        let mut found: Vec<(Range<usize>, usize)> = Vec::new();
        for (ix, term) in self.terms.iter().enumerate() {
            found.extend(text.text.match_indices(term.as_str()).map(|(at, _)| (at..at + term.len(), ix)));
        }
        found.sort_by_key(|(range, _)| (range.start, range.end));

        // Slide a window over the places: grow it to hold every term, then drop its first ones
        // for as long as it still does.
        let mut counts = vec![0usize; self.terms.len()];
        let (mut missing, mut first) = (counts.len(), 0);
        let mut best = 0..usize::MAX;
        for (range, term) in &found {
            missing -= usize::from(counts[*term] == 0);
            counts[*term] += 1;
            while missing == 0 {
                let (start, dropped) = (found[first].0.start, found[first].1);
                if range.end.max(found[first].0.end) - start < best.end - best.start {
                    best = start..range.end.max(found[first].0.end);
                }
                counts[dropped] -= 1;
                missing += usize::from(counts[dropped] == 0);
                first += 1;
            }
        }

        let mut ranges: Vec<Range<usize>> = found.into_iter().map(|(range, _)| text.original(range)).collect();
        ranges.dedup();
        Some(Match { ranges, best: text.original(best) })
    }
}

/// One line of text around `best`, and where the query is in it.
fn snippet(text: &str, best: &Range<usize>, query: &Query) -> (String, Vec<Range<usize>>) {
    let lead = text[..best.start].char_indices().rev().take(SNIPPET_LEAD).last().map_or(best.start, |(at, _)| at);
    // Start at a word, unless that would skip the match.
    let start = match text[lead..best.start].find(char::is_whitespace) {
        Some(space) if lead > 0 => lead + space,
        _ => lead,
    };
    let mut line = String::from(if start > 0 { "…" } else { "" });
    let mut shown = 0;
    let mut cut = false;
    for word in text[start..].split_whitespace() {
        if shown > 0 {
            line.push(' ');
        }
        // A word can be a page of base64: count its characters, not the word.
        let room = SNIPPET - shown;
        let end = word.char_indices().nth(room).map_or(word.len(), |(at, _)| at);
        line.push_str(&word[..end]);
        shown += word[..end].chars().count() + 1;
        if end < word.len() || shown >= SNIPPET {
            cut = true;
            break;
        }
    }
    if cut {
        line.push('…');
    }
    let folded = Folded::new(&line);
    let mut marks: Vec<Range<usize>> = Vec::new();
    for term in &query.terms {
        marks.extend(folded.text.match_indices(term.as_str()).map(|(at, _)| folded.original(at..at + term.len())));
    }
    (line, merge(marks))
}

/// Ranges in order, with overlapping ones joined: text styling takes no overlaps.
pub fn merge(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start < last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

// ---------- Markdown as it reads ----------

/// Markdown without its marks, close to what the transcript shows: `**summary** cache` reads
/// "summary cache". It doesn't have to be exact, as the thread itself is searched as drawn.
fn readable(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<&str> = None;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim();
        let mark = ["```", "~~~"].into_iter().find(|f| trimmed.starts_with(f));
        match (fence, mark) {
            (Some(open), Some(mark)) if open == mark => fence = None,
            (Some(_), _) => out.push_str(line),
            (None, Some(mark)) => fence = Some(mark),
            // Rules, and the line under a table's header.
            (None, None) if !trimmed.is_empty() && trimmed.chars().all(|c| "-|:* _".contains(c)) => {}
            (None, None) => {
                let text = line.trim_start().trim_start_matches("> ");
                let heading = text.trim_start_matches('#');
                read_inline(if heading.starts_with(' ') { heading.trim_start() } else { text }, &mut out);
            }
        }
    }
    out
}

fn read_inline(text: &str, out: &mut String) {
    // The closing marks of emphasis already opened: where each is, and its length.
    let mut closers: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        if let Some(ix) = closers.iter().position(|(closer, _)| *closer == at) {
            at += closers.swap_remove(ix).1;
            continue;
        }
        match c {
            '`' => {
                let ticks = &rest[..rest.len() - rest.trim_start_matches('`').len()];
                let code = &rest[ticks.len()..];
                at += ticks.len();
                if let Some(end) = code.find(ticks) {
                    out.push_str(&code[..end]);
                    at += end + ticks.len();
                }
            }
            '*' | '_' | '~' => {
                let run = rest.len() - rest.trim_start_matches(c).len();
                let inside = &rest[run..];
                let before = text[..at].chars().next_back();
                let opens = inside.chars().next().is_some_and(|c| !c.is_whitespace())
                    && !(c == '_' && before.is_some_and(char::is_alphanumeric))
                    && !(c == '~' && run != 2);
                let closer = opens.then(|| inside.find(&rest[..run])).flatten();
                match closer.filter(|end| !inside[..*end].ends_with(char::is_whitespace) && *end > 0) {
                    Some(end) => closers.push((at + run + end, run)),
                    None => out.push_str(&rest[..run]),
                }
                at += run;
            }
            '\\' if rest[1..].starts_with(|c: char| c.is_ascii_punctuation()) => {
                out.push_str(&rest[1..2]);
                at += 2;
            }
            '[' if let Some((label, len)) = link(rest) => {
                read_inline(label, out);
                at += len;
            }
            _ => {
                out.push(c);
                at += c.len_utf8();
            }
        }
    }
}

/// The label of a `[label](target)` at the start of `text`, and the length of it all.
fn link(text: &str) -> Option<(&str, usize)> {
    let close = text.find("](")?;
    let label = &text[1..close];
    if label.contains(['[', '\n']) {
        return None;
    }
    let end = text[close..].find(')')?;
    Some((label, close + end + 1))
}

/// A reply as it's shown: its text, then the items of the 80/20 summary drawn as a card.
fn reply_text(markdown: &str) -> String {
    let Some(at) = crate::summary::split(markdown) else { return readable(markdown) };
    let mut text = readable(&markdown[..at]);
    for item in crate::summary::parse(&markdown[at..]) {
        text.push('\n');
        text.push_str(&readable(&item.text));
    }
    text
}

// ---------- transcripts ----------

/// Something said in a thread. Its place among the thread's messages is the place of its row
/// among the thread view's searchable rows, so empty ones are kept.
#[derive(Debug)]
pub struct Message {
    /// Said by the user, not the agent.
    pub you: bool,
    text: String,
    folded: Folded,
}

impl Message {
    fn new(you: bool, text: String) -> Self {
        Self { you, folded: Folded::new(&text), text }
    }
}

/// The start of an event's line in a transcript.
macro_rules! event {
    ($name:literal) => {
        concat!("{\"kind\":\"event\",\"event\":{\"", $name, "\":").as_bytes()
    };
}

/// Collects the messages of a transcript, one line at a time, splitting the agent's text where
/// `ThreadView::handle_event` starts a new row.
#[derive(Default)]
struct Extractor {
    /// Who said it, whether it's a reply (Markdown with an 80/20 summary), and the text.
    messages: Vec<(bool, bool, String)>,
    /// The reply streamed text goes to.
    current: Option<usize>,
    /// The message of each question, to add its answer to.
    questions: HashMap<String, usize>,
}

impl Extractor {
    fn line(&mut self, line: &[u8]) {
        const PARSED: [&[u8]; 5] = [
            b"{\"kind\":\"prompt\"",
            b"{\"kind\":\"decision\"",
            event!("TextDelta"),
            event!("CommandOutput"),
            event!("PermissionRequested"),
        ];
        const ENDS_REPLY: [&[u8]; 4] = [
            b"{\"kind\":\"agent_switch\"",
            b"{\"kind\":\"event\",\"event\":\"ConversationReset\"",
            event!("Compacted"),
            event!("TurnFinished"),
        ];
        if line.starts_with(b"{\"kind\":\"rewound\"") {
            // What was said from that message on isn't part of the thread anymore.
            if let Ok(Record::Rewound { prompt, .. }) = serde_json::from_slice(line) {
                let mut prompts = self.messages.iter().enumerate().filter(|(_, (you, ..))| *you);
                if let Some((at, _)) = prompts.nth(prompt) {
                    self.messages.truncate(at);
                    self.questions.retain(|_, ix| *ix < at);
                }
            }
            self.current = None;
        } else if line.starts_with(b"{\"kind\":\"event\",\"event\":\"TextStarted\"") {
            self.start_reply();
        } else if ENDS_REPLY.iter().any(|start| line.starts_with(start)) {
            self.current = None;
        } else if line.starts_with(event!("ToolStarted")) {
            // The agent's overview updates are no part of the conversation: text goes on past them.
            if self.current.is_some() && !is_overview_line(line) {
                self.current = None;
            }
        } else if PARSED.iter().any(|start| line.starts_with(start))
            && let Ok(record) = serde_json::from_slice(line)
        {
            self.record(record);
        }
    }

    fn record(&mut self, record: Record) {
        match record {
            Record::Prompt { text, .. } => {
                self.current = None;
                self.messages.push((true, false, text));
            }
            Record::Decision { request_id, outcome } => {
                if let Some(ix) = self.questions.remove(&request_id) {
                    let text = &mut self.messages[ix].2;
                    text.push('\n');
                    text.push_str(&outcome);
                }
            }
            Record::Event { event: AgentEvent::TextDelta(text) } => {
                let ix = self.current.unwrap_or_else(|| self.start_reply());
                self.messages[ix].2.push_str(&text);
            }
            Record::Event { event: AgentEvent::CommandOutput { text, .. } } => {
                self.current = None;
                if !text.trim().is_empty() {
                    self.messages.push((false, true, text));
                }
            }
            Record::Event { event: AgentEvent::PermissionRequested(request) } => {
                self.current = None;
                let text = match request.tool_name.as_str() {
                    "ExitPlanMode" => request.input.get("plan").and_then(Value::as_str).map(str::to_string),
                    "AskUserQuestion" => question_text(&request.input),
                    _ => None,
                };
                if let Some(text) = text {
                    if request.tool_name == "AskUserQuestion" {
                        self.questions.entry(request.id).or_insert(self.messages.len());
                    }
                    self.messages.push((false, false, text));
                }
            }
            _ => {}
        }
    }

    fn start_reply(&mut self) -> usize {
        self.messages.push((false, true, String::new()));
        self.current = Some(self.messages.len() - 1);
        self.messages.len() - 1
    }

    fn finish(self) -> Vec<Message> {
        self.messages
            .into_iter()
            .map(|(you, reply, text)| Message::new(you, if reply { reply_text(&text) } else { readable(&text) }))
            .collect()
    }
}

/// Whether a tool call's line is the agent's `overview_update` (see `ThreadView::handle`).
fn is_overview_line(line: &[u8]) -> bool {
    std::str::from_utf8(line).is_ok_and(|line| line.contains("overview_update"))
        && matches!(serde_json::from_slice(line), Ok(Record::Event { event: AgentEvent::ToolStarted { name, input, .. } })
            if crate::thread::is_overview_call(&name, &input))
}

/// A question card's text: each question after its header. `None` when it gets no card
/// (see `QuestionCard::parse`).
fn question_text(input: &Value) -> Option<String> {
    let mut lines = Vec::new();
    for question in input.get("questions")?.as_array()? {
        let (Some(text), Some(_)) =
            (question.get("question").and_then(Value::as_str), question.get("options").and_then(Value::as_array))
        else {
            continue;
        };
        lines.extend(question.get("header").and_then(Value::as_str).filter(|h| !h.is_empty()));
        lines.push(text);
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The messages of a transcript, or `None` if the search was cancelled while it was read.
fn read_messages(path: &Path, cancelled: &AtomicBool) -> Option<Vec<Message>> {
    let Ok(file) = fs::File::open(path) else { return Some(Vec::new()) };
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut extractor = Extractor::default();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        extractor.line(&line);
        line.clear();
    }
    Some(extractor.finish())
}

// ---------- searching every thread ----------

/// A thread to search, and what its results show.
#[derive(Clone, Debug)]
pub struct Source {
    pub thread: String,
    pub transcript: PathBuf,
    pub project: String,
    pub title: String,
    pub archived: bool,
    /// When the thread was last touched, in Unix seconds.
    pub updated_at: u64,
    /// It's in the project on show, or one of that project's worktrees.
    pub here: bool,
}

/// A message that matches.
#[derive(Clone, Debug)]
pub struct Hit {
    pub source: Arc<Source>,
    /// Which of the thread's messages it is, from 0.
    pub message: usize,
    pub you: bool,
    pub snippet: String,
    pub marks: Vec<Range<usize>>,
    /// On the last result of a thread with more than are listed: how many more.
    pub more: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Results {
    pub hits: Vec<Hit>,
    /// How many messages match, in how many threads, listed or not.
    pub messages: usize,
    pub threads: usize,
}

struct Cached {
    size: u64,
    modified: Option<SystemTime>,
    messages: Vec<Message>,
}

/// The text of the transcripts searched so far.
#[derive(Default)]
pub struct Index {
    files: Mutex<HashMap<PathBuf, Arc<Cached>>>,
}

impl gpui_kit::Global for SharedIndex {}

/// The app's one [`Index`], made by the first search.
#[derive(Clone, Default)]
pub struct SharedIndex(pub Arc<Index>);

impl Index {
    /// The transcript's text, read again if the file changed. `None` when cancelled.
    fn messages(&self, path: &Path, cancelled: &AtomicBool) -> Option<Arc<Cached>> {
        // Looked at before reading: a line added meanwhile makes the next search read it again.
        let meta = fs::metadata(path).ok();
        let (size, modified) = (meta.as_ref().map_or(0, |m| m.len()), meta.and_then(|m| m.modified().ok()));
        let cached = self.files.lock().unwrap().get(path).cloned();
        if let Some(cached) = cached.filter(|c| c.size == size && c.modified == modified) {
            return Some(cached);
        }
        let entry = Arc::new(Cached { size, modified, messages: read_messages(path, cancelled)? });
        self.files.lock().unwrap().insert(path.to_path_buf(), entry.clone());
        Some(entry)
    }

    /// Every message of `sources` that matches: the latest thread first, with messages whose
    /// words are far apart after the rest. An empty query only reads the transcripts, so the
    /// first real one is quick. `None` when `cancelled` was set before it finished.
    pub fn search(&self, query: &Query, sources: &[Arc<Source>], cancelled: &AtomicBool) -> Option<Results> {
        let next = AtomicUsize::new(0);
        let found: Mutex<Vec<(usize, usize, bool, Hit)>> = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..READERS.min(sources.len()) {
                scope.spawn(|| {
                    while let Some((ix, source)) = {
                        let ix = next.fetch_add(1, Ordering::Relaxed);
                        sources.get(ix).map(|source| (ix, source))
                    } {
                        if cancelled.load(Ordering::Relaxed) {
                            return;
                        }
                        let Some(cached) = self.messages(&source.transcript, cancelled) else { return };
                        let hits: Vec<_> = cached
                            .messages
                            .iter()
                            .enumerate()
                            .filter_map(|(message, said)| {
                                let Match { best, .. } = query.find(&said.folded)?;
                                let (snippet, marks) = snippet(&said.text, &best, query);
                                let hit =
                                    Hit { source: source.clone(), message, you: said.you, snippet, marks, more: 0 };
                                Some((ix, message, best.len() > CLOSE, hit))
                            })
                            .collect();
                        found.lock().unwrap().extend(hits);
                    }
                });
            }
        });
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }

        let mut found = found.into_inner().unwrap();
        found.sort_by_key(|(source, message, apart, hit)| {
            use std::cmp::Reverse;
            (*apart, Reverse(hit.source.updated_at), *source, Reverse(*message))
        });
        let mut results = Results { messages: found.len(), ..Default::default() };
        // For each thread, how many messages match and the last result listed.
        let mut threads: HashMap<usize, (usize, usize)> = HashMap::new();
        for (source, _, _, hit) in found {
            let (count, last) = threads.entry(source).or_default();
            *count += 1;
            if *count <= HITS_PER_THREAD && results.hits.len() < MAX_HITS {
                *last = results.hits.len();
                results.hits.push(hit);
            } else if let Some(hit) = results.hits.get_mut(*last).filter(|_| *count > HITS_PER_THREAD) {
                hit.more += 1;
            }
        }
        results.threads = threads.len();
        Some(results)
    }
}

/// Tells a search running in the background to stop when it's dropped, so replacing a search
/// (or closing what asked for it) cancels it.
#[derive(Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use serde_json::json;

    use super::{Folded, Index, Match, Query, Results, Source, merge, readable, snippet};
    use crate::agent::{AgentEvent, PermissionRequest};
    use crate::store::{Record, TranscriptWriter};

    pub fn prompt(text: &str) -> Record {
        Record::Prompt { text: text.into(), images: Vec::new() }
    }

    /// A reply in the pieces it was streamed in.
    pub fn reply(deltas: &[&str]) -> Vec<Record> {
        std::iter::once(AgentEvent::TextStarted)
            .chain(deltas.iter().map(|d| AgentEvent::TextDelta(d.to_string())))
            .map(|event| Record::Event { event })
            .collect()
    }

    pub fn tool(id: &str, name: &str, output: &str) -> Vec<Record> {
        let started = AgentEvent::ToolStarted { id: id.into(), name: name.into(), input: json!({"command": "x"}) };
        let finished = AgentEvent::ToolFinished {
            id: id.into(),
            output: output.into(),
            is_error: false,
            images: Vec::new(),
            took_ms: None,
        };
        vec![Record::Event { event: started }, Record::Event { event: finished }]
    }

    pub fn request(id: &str, tool_name: &str, input: serde_json::Value) -> Record {
        Record::Event {
            event: AgentEvent::PermissionRequested(PermissionRequest {
                id: id.into(),
                tool_name: tool_name.into(),
                tool_use_id: None,
                description: None,
                input,
                suggestions: Vec::new(),
                reason: None,
                no_standing_grant: false,
            }),
        }
    }

    pub fn write(path: &Path, records: &[Record]) {
        let mut writer = TranscriptWriter::open(path).unwrap();
        records.iter().for_each(|r| writer.append(r).unwrap());
    }

    /// Who said each message of a transcript, and its text.
    pub fn texts(path: &Path) -> Vec<(bool, String)> {
        let messages = super::read_messages(path, &AtomicBool::new(false)).unwrap();
        messages.into_iter().map(|m| (m.you, m.text)).collect()
    }

    fn source(dir: &Path, name: &str, updated_at: u64) -> Arc<Source> {
        Arc::new(Source {
            thread: name.into(),
            transcript: dir.join(format!("{name}.jsonl")),
            project: "Demo".into(),
            title: name.into(),
            archived: false,
            updated_at,
            here: true,
        })
    }

    fn search(index: &Index, query: &str, sources: &[Arc<Source>]) -> Results {
        index.search(&Query::parse(query), sources, &AtomicBool::new(false)).expect("not cancelled")
    }

    /// The text of each match of `query` in `text`.
    fn found<'a>(query: &str, text: &'a str) -> Vec<&'a str> {
        let Match { ranges, .. } = match Query::parse(query).find(&Folded::new(text)) {
            Some(found) => found,
            None => return Vec::new(),
        };
        ranges.into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn every_word_must_match_and_quotes_make_a_phrase() {
        let text = "The Cache keeps a summary.\nA summary  cache is faster.";
        assert_eq!(found("summary cache", text), ["Cache", "summary", "summary", "cache"]);
        assert!(found("summary cache missing", text).is_empty(), "all of the words");
        assert_eq!(found("\"summary cache\"", text), ["summary  cache"], "in that order, however it's spaced");
        assert!(found("\"cache summary\"", text).is_empty());
        assert_eq!(found("\"summary ca", text), ["summary  ca"], "a phrase still being typed");
        assert_eq!(found("“summary cache” faster", text), ["summary  cache", "faster"]);
        assert!(found("", text).is_empty() && found("\"\"", text).is_empty() && found("  ", text).is_empty());
    }

    #[test]
    fn offsets_hold_when_folding_changes_lengths() {
        // İ grows when lowered, ẞ shrinks, K (Kelvin) shrinks: what follows them must still line up.
        let text = "İstanbul’s \u{212A}elvin STRAẞE — naïve ΣΟΦΟΣ 🦀 Crab";
        assert_eq!(found("crab", text), ["Crab"]);
        assert_eq!(found("strasse", text), ["STRAẞE"]);
        assert_eq!(found("kelvin", text), ["\u{212A}elvin"]);
        assert_eq!(found("σοφος", text), ["ΣΟΦΟΣ"], "a final sigma is a sigma");
        assert_eq!(found("NAÏVE", text), ["naïve"]);
        assert_eq!(found("i", text)[0], "İ", "half of a folded character is the whole character");
        assert_eq!(found("s", "ß"), ["ß"], "both halves are one match");
        assert_eq!(found("istanbul's", "istanbul’s"), ["istanbul’s"], "either apostrophe");
        assert_eq!(found("🦀", text), ["🦀"]);
    }

    #[test]
    fn the_best_stretch_is_the_shortest_with_every_word() {
        let text = "summary at the start, then much later a cache of the summary";
        let best = Query::parse("summary cache").find(&Folded::new(text)).unwrap().best;
        assert_eq!(&text[best], "cache of the summary");
    }

    #[test]
    fn a_snippet_is_one_line_around_the_match_with_its_marks() {
        let text = format!("{} the\n\nSummary   CACHE wins {}", "é word".repeat(60), "tail ".repeat(100));
        let query = Query::parse("\"summary cache\"");
        let best = query.find(&Folded::new(&text)).unwrap().best;
        let (line, marks) = snippet(&text, &best, &query);
        assert!(line.starts_with('…') && line.ends_with('…') && !line.contains('\n'), "{line}");
        assert!(line.chars().count() <= super::SNIPPET + 3);
        assert_eq!(marks.iter().map(|m| &line[m.clone()]).collect::<Vec<_>>(), ["Summary CACHE"]);

        // One word longer than the whole snippet, and words that overlap.
        let long = "x".repeat(5000);
        assert!(snippet(&long, &(0..1), &Query::parse("x")).0.chars().count() <= super::SNIPPET + 3);
        assert_eq!(merge(vec![3..8, 0..5, 10..12]), [0..8, 10..12]);
    }

    #[test]
    fn markdown_is_searched_as_it_reads() {
        assert_eq!(readable("## The **summary** `cache`\n"), "The summary cache\n");
        assert_eq!(readable("See [the *plan*](docs/plan.md) now"), "See the plan now");
        assert_eq!(readable("2 * 3 * 4 and snake_case_name, `a*b*c`"), "2 * 3 * 4 and snake_case_name, a*b*c");
        assert_eq!(readable("```rust\nlet a = **b;\n```\n| a | b |\n|---|---|\n"), "let a = **b;\n| a | b |\n");
        assert_eq!(
            readable("an [odd (one, a ` tick, \\*star\\* and **open"),
            "an [odd (one, a  tick, *star* and **open"
        );
        assert_eq!(readable("***both*** ~~gone~~ é**é**"), "both gone éé");
    }

    #[test]
    fn a_phrase_is_found_across_the_pieces_it_was_streamed_in() {
        let dir = tempfile::tempdir().unwrap();
        let thread = source(dir.path(), "a", 1);
        let mut records = vec![prompt("Where should it live?")];
        records.extend(reply(&["We keep a **summ", "ary** ca", "che on disk"]));
        records.extend(tool("t1", "Bash", "summary cache in tool output"));
        // Without a new TextStarted, text after a tool is a reply of its own.
        records.push(Record::Event { event: AgentEvent::TextDelta("Done with it".into()) });
        write(&thread.transcript, &records);

        let results = search(&Index::default(), "\"summary cache\"", std::slice::from_ref(&thread));
        assert_eq!(results.messages, 1, "tool output is left out");
        assert_eq!((results.hits[0].message, results.hits[0].you), (1, false));
        let hit = &results.hits[0];
        assert_eq!(&hit.snippet[hit.marks[0].clone()], "summary cache");
        assert!(search(&Index::default(), "\"disk done\"", std::slice::from_ref(&thread)).hits.is_empty());
        let yours = search(&Index::default(), "live", &[thread]);
        assert!(yours.hits[0].you);
    }

    #[test]
    fn what_was_rewound_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let thread = source(dir.path(), "a", 1);
        let mut records = vec![prompt("first apple")];
        records.extend(reply(&["an apple reply"]));
        records.push(prompt("second banana"));
        records.extend(reply(&["a banana reply"]));
        records.push(Record::Rewound { prompt: 1, told: false, cost_usd: 0., note: String::new() });
        records.push(prompt("then a cherry"));
        write(&thread.transcript, &records);
        let find = |query: &str| {
            let hits = search(&Index::default(), query, std::slice::from_ref(&thread)).hits;
            hits.iter().map(|h| h.message).collect::<Vec<_>>()
        };
        assert!(find("banana").is_empty());
        assert_eq!(find("apple").len(), 2);
        assert_eq!(find("cherry"), [2], "where the thread shows it");
    }

    #[test]
    fn plans_questions_answers_and_the_80_20_card_are_searched() {
        let dir = tempfile::tempdir().unwrap();
        let thread = source(dir.path(), "a", 1);
        let question = json!({"questions": [{"header": "Store", "question": "Which backend?", "options": []}]});
        let mut records = vec![
            request("p", "ExitPlanMode", json!({"plan": "# Plan\nUse sqlite"})),
            request("t", "Bash", json!({"command": "echo sqlite"})),
            request("q", "AskUserQuestion", question),
            Record::Decision { request_id: "q".into(), outcome: "Answered: Postgres".into() },
            Record::Decision { request_id: "t".into(), outcome: "Approved".into() },
        ];
        records.extend(reply(&["All done.\n\n---\n\n## 80/20\n\n✅ Result: **indexes** rebuilt\n"]));
        write(&thread.transcript, &records);
        let index = Index::default();
        let at = |query: &str| {
            let hits = search(&index, query, std::slice::from_ref(&thread)).hits;
            hits.iter().map(|h| h.message).collect::<Vec<_>>()
        };
        assert_eq!(at("sqlite"), [0], "the plan, not the command");
        assert_eq!(at("backend postgres"), [1], "a question with its answer");
        assert_eq!(at("\"indexes rebuilt\""), [2]);
        assert!(at("approved").is_empty());
    }

    #[test]
    fn a_transcript_is_read_again_only_when_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let thread = source(dir.path(), "a", 1);
        let sources = [thread.clone()];
        write(&thread.transcript, &[prompt("first alpha")]);
        let index = Index::default();
        assert_eq!(search(&index, "alpha", &sources).messages, 1);
        let kept = index.files.lock().unwrap()[&thread.transcript].clone();
        assert_eq!(search(&index, "alpha", &sources).messages, 1);
        assert!(Arc::ptr_eq(&kept, &index.files.lock().unwrap()[&thread.transcript]), "not read again");

        write(&thread.transcript, &[prompt("second alpha")]);
        assert_eq!(search(&index, "alpha", &sources).messages, 2, "the line just added is found");
        std::fs::remove_file(&thread.transcript).unwrap();
        assert_eq!(search(&index, "alpha", &sources).messages, 0, "a deleted transcript has nothing");
    }

    #[test]
    fn a_cancelled_search_gives_nothing_and_keeps_nothing_half_read() {
        let dir = tempfile::tempdir().unwrap();
        let thread = source(dir.path(), "a", 1);
        write(&thread.transcript, &[prompt("alpha")]);
        let index = Index::default();
        let cancel = super::Cancel::default();
        let flag = cancel.flag();
        drop(cancel);
        assert!(index.search(&Query::parse("alpha"), std::slice::from_ref(&thread), &flag).is_none());
        assert!(index.files.lock().unwrap().is_empty());
        assert_eq!(search(&index, "alpha", &[thread]).messages, 1);
    }

    #[test]
    fn close_matches_in_recent_threads_come_first_and_one_thread_cant_fill_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (source(dir.path(), "old", 1), source(dir.path(), "new", 9));
        write(&old.transcript, &(0..5).map(|n| prompt(&format!("alpha beta {n}"))).collect::<Vec<_>>());
        write(&new.transcript, &[prompt(&format!("alpha {} beta", "far ".repeat(100))), prompt("beta alpha")]);
        let results = search(&Index::default(), "alpha beta", &[old, new]);
        let listed: Vec<_> = results.hits.iter().map(|h| (h.source.title.as_str(), h.message, h.more)).collect();
        assert_eq!(listed, [("new", 1, 0), ("old", 4, 0), ("old", 3, 0), ("old", 2, 2), ("new", 0, 0)]);
        assert_eq!((results.messages, results.threads), (7, 2));
    }

    #[test]
    fn torn_lines_and_missing_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let thread = source(dir.path(), "a", 1);
        write(&thread.transcript, &[prompt("alpha")]);
        let mut text = std::fs::read(&thread.transcript).unwrap();
        text.extend(b"{\"kind\":\"prompt\",\"text\":\"alpha \xff\n{\"kind\":\"prompt\",\"te");
        std::fs::write(&thread.transcript, text).unwrap();
        let missing = source(dir.path(), "missing", 2);
        assert_eq!(search(&Index::default(), "alpha", &[thread, missing]).messages, 1);
    }

    /// Times the search over the transcripts in `TJ_SEARCH_THREADS` (only read), and checks that
    /// nothing in them trips it: `cargo test --release -- --ignored --nocapture search_time`.
    #[test]
    #[ignore = "reads real transcripts named by TJ_SEARCH_THREADS"]
    fn search_time_on_real_transcripts() {
        let dir = PathBuf::from(std::env::var("TJ_SEARCH_THREADS").expect("TJ_SEARCH_THREADS"));
        let sources: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| Some(e.ok()?.path()).filter(|p| p.extension().is_some_and(|e| e == "jsonl")))
            .enumerate()
            .map(|(n, transcript)| Arc::new(Source { transcript, ..(*source(&dir, "t", n as u64)).clone() }))
            .collect();
        let index = Index::default();
        let timed = |label: &str, query: &str| {
            let start = std::time::Instant::now();
            let results = search(&index, query, &sources);
            println!("{label}: {:?}, {} messages in {} threads", start.elapsed(), results.messages, results.threads);
        };
        timed("cold", "the cache");
        timed("warm, two words", "the cache");
        timed("warm, one letter", "e");
        timed("warm, phrase", "\"in the\"");
        timed("warm, no match", "zqxjkv");
        let files = index.files.lock().unwrap();
        let (messages, bytes) =
            files.values().flat_map(|c| &c.messages).fold((0, 0), |(n, b), m| (n + 1, b + m.text.len()));
        println!("{} files, {messages} messages, {bytes} bytes of text", files.len());
    }
}
