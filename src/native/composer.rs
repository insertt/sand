//! The draft in the composer. Tern draws the editor and its caret, but the
//! text is sand's: keys arrive on the pty, and with native editing on,
//! selections Tern keeps come back as edit events (in UTF-16 units) and the
//! undo key as an undo event, both applied here.
//!
//! ↑ on the draft's first line and ↓ on its last walk through the messages
//! sent before (`Sent`), which `prompts` keeps on disk for the sandbox.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tern_sdk::Key;

use super::model::Image;

/// Undo steps kept.
const HISTORY: usize = 200;

/// Messages sent kept for ↑.
pub const SENT: usize = 500;

/// A message sent, as it was typed: the draft with its pastes' placeholders,
/// and those pastes by the number in their placeholder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    pub draft: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pastes: BTreeMap<usize, String>,
}

/// A paste longer than this many chars, or with more line breaks than
/// `PASTE_BREAKS`, shows as a placeholder (as in Claude Code).
const PASTE_CHARS: usize = 800;
const PASTE_BREAKS: usize = 2;
/// A paste up to this many chars can be expanded in place by pasting it
/// again, which a hint says for `EXPAND_HINT`.
const EXPAND_CHARS: usize = 100_000;
const EXPAND_HINT: Duration = Duration::from_secs(8);

/// The placeholder for paste `id` of `breaks` line breaks, as Claude Code writes it.
fn placeholder(id: usize, breaks: usize) -> String {
    match breaks {
        0 => format!("[Pasted text #{id}]"),
        _ => format!("[Pasted text #{id} +{breaks} lines]"),
    }
}

/// Where `[Pasted text #N]` or `[Pasted text #N +M lines]` placeholders sit
/// in `text`: their byte ranges and `N`.
fn placeholders(text: &str) -> Vec<(std::ops::Range<usize>, usize)> {
    const OPEN: &str = "[Pasted text #";
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(OPEN).map(|i| from + i) {
        from = at + OPEN.len();
        let rest = &text[from..];
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        let Ok(id) = rest[..digits].parse() else { continue };
        let mut end = digits;
        if let Some(lines) = rest[end..].strip_prefix(" +") {
            let n = lines.find(|c: char| !c.is_ascii_digit()).unwrap_or(lines.len());
            if n > 0 && lines[n..].starts_with(" lines") {
                end += 2 + n + " lines".len();
            }
        }
        if rest[end..].starts_with(']') {
            from += end + 1;
            found.push((at..from, id));
        }
    }
    found
}

#[derive(Debug, Default)]
pub struct Composer {
    pub draft: String,
    /// The caret, in chars.
    cursor: usize,
    /// Fixed end of a keyboard selection, in chars.
    anchor: Option<usize>,
    /// The completion highlighted, and whether Esc put the completions away.
    pub pick: usize,
    pub dismissed: bool,
    /// Drafts (and carets) before each change, newest last.
    history: Vec<(String, usize)>,
    /// The last change typed a word character, so the next one joins its undo step.
    typing: bool,
    /// Images pasted for the next message.
    pub images: Vec<Image>,
    /// Texts pasted as placeholders, `[Pasted text #N]` being `pastes[N - 1]`;
    /// kept so an undone or restored draft still expands.
    pastes: Vec<String>,
    /// Editors belong to this draft, even if a different composer takes its place.
    editors: BTreeMap<usize, super::paste::Editor>,
    /// Said once that a paste is still open: the next Enter sends.
    warned: bool,
    /// The paste last made a placeholder, which pasting again expands.
    last_paste: Option<usize>,
    /// When that paste was made, for the hint that says so.
    hint: Option<(usize, Instant)>,
    /// Messages sent before, newest last, which ↑ and ↓ bring back.
    sent: Vec<Sent>,
    /// The one of them showing, while ↑ and ↓ walk through them.
    recall: Option<usize>,
    /// The draft (and caret) that was there before the first ↑, which ↓ past
    /// the newest brings back.
    stash: Option<(String, usize)>,
    /// What was just tried here and refused, shown above the composer.
    alert: Option<Alert>,
}

/// A refusal of what was just tried in the composer (one image too many, a
/// command that cannot run). It stays above the composer only while the
/// draft and its images are what they were when it came, or until dismissed.
#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    pub text: String,
    /// `error` or `warning`.
    pub tone: &'static str,
    draft: String,
    images: usize,
}

impl Composer {
    /// Says what was just refused, in place of what was said before.
    pub fn refuse(&mut self, text: impl Into<String>, tone: &'static str) {
        let (draft, images) = (self.draft.clone(), self.images.len());
        self.alert = Some(Alert { text: text.into(), tone, draft, images });
    }

    pub fn alert(&self) -> Option<&Alert> {
        self.alert.as_ref()
    }

    pub fn dismiss_alert(&mut self) {
        self.alert = None;
    }

    /// Drops the refusal once the draft or its images changed: it was about
    /// what is no longer there.
    pub fn settle_alert(&mut self) {
        if self.alert.as_ref().is_some_and(|a| a.draft != self.draft || a.images != self.images.len()) {
            self.alert = None;
        }
    }

    fn byte(&self, chars: usize) -> usize {
        self.draft.char_indices().nth(chars).map_or(self.draft.len(), |(i, _)| i)
    }

    fn len(&self) -> usize {
        self.draft.chars().count()
    }

    fn len_utf16(&self) -> usize {
        self.draft.chars().map(char::len_utf16).sum()
    }

    /// The char index at `units` UTF-16 units in.
    fn char_at(&self, units: usize) -> usize {
        let mut seen = 0;
        for (i, c) in self.draft.chars().enumerate() {
            if seen >= units {
                return i;
            }
            seen += c.len_utf16();
        }
        self.len()
    }

    pub fn is_empty(&self) -> bool {
        self.draft.is_empty()
    }

    /// The caret in UTF-16 code units, as the editor node takes it.
    pub fn cursor_utf16(&self) -> usize {
        self.draft.chars().take(self.cursor).map(char::len_utf16).sum()
    }

    pub fn has_selection(&self) -> bool {
        self.anchor.is_some()
    }

    pub fn anchor_utf16(&self) -> Option<usize> {
        self.anchor.map(|at| self.draft.chars().take(at).map(char::len_utf16).sum())
    }

    fn selection(&self) -> std::ops::Range<usize> {
        let anchor = self.anchor.unwrap_or(self.cursor);
        anchor.min(self.cursor)..anchor.max(self.cursor)
    }

    /// Whether the caret sits at the end of the draft.
    pub fn at_end(&self) -> bool {
        self.cursor == self.len()
    }

    /// Remembers the draft before a change; typing a word joins one step.
    fn remember(&mut self, typing: bool) {
        if !(typing && self.typing) {
            self.history.push((self.draft.clone(), self.cursor));
            if self.history.len() > HISTORY {
                self.history.remove(0);
            }
        }
        self.typing = typing;
    }

    /// A new draft brings the completions back, from the top, and ends a walk
    /// through the messages sent.
    fn edited(&mut self) {
        self.anchor = None;
        self.pick = 0;
        self.dismissed = false;
        self.recall = None;
        self.stash = None;
    }

    /// The messages sent before, oldest first, as `prompts` kept them.
    pub fn load_sent(&mut self, sent: Vec<Sent>) {
        self.sent = sent;
        let over = self.sent.len().saturating_sub(SENT);
        self.sent.drain(..over);
    }

    /// `draft` as a message sent: with the pastes its placeholders stand for.
    pub fn sent_of(&self, draft: &str) -> Sent {
        let pastes = placeholders(draft)
            .into_iter()
            .filter_map(|(_, id)| Some((id, self.pastes.get(id.checked_sub(1)?)?.clone())))
            .collect();
        Sent { draft: draft.to_string(), pastes }
    }

    /// Keeps a message sent for ↑; false for an empty one or the same as the
    /// last, which are not kept.
    pub fn record(&mut self, sent: Sent) -> bool {
        self.recall = None;
        self.stash = None;
        if sent.draft.trim().is_empty() || self.sent.last() == Some(&sent) {
            return false;
        }
        self.sent.push(sent);
        if self.sent.len() > SENT {
            self.sent.remove(0);
        }
        true
    }

    /// Shows message `index` sent before, the caret at its end. Its pastes
    /// are taken in under numbers of this composer's, the placeholders
    /// renumbered to match. The completions stay away: a recalled `/command`
    /// leaves ↑ walking back.
    fn show(&mut self, index: usize) {
        let Sent { draft, pastes } = self.sent[index].clone();
        let mut text = String::with_capacity(draft.len());
        let mut from = 0;
        for (range, id) in placeholders(&draft) {
            if let Some(pasted) = pastes.get(&id) {
                text.push_str(&draft[from..range.start]);
                self.pastes.push(pasted.clone());
                text.push_str(&placeholder(self.pastes.len(), pasted.matches('\n').count()));
                from = range.end;
            }
        }
        text.push_str(&draft[from..]);
        self.remember(false);
        self.draft = text;
        self.cursor = self.len();
        self.recall = Some(index);
        self.pick = 0;
        self.dismissed = true;
        self.last_paste = None;
        self.hint = None;
    }

    /// The message sent before the one showing (or the newest); false when
    /// there is none older.
    fn older(&mut self) -> bool {
        let index = match self.recall {
            None if self.sent.is_empty() => return false,
            None => {
                self.stash = Some((self.draft.clone(), self.cursor));
                self.sent.len() - 1
            }
            Some(0) => return false,
            Some(i) => i - 1,
        };
        self.show(index);
        true
    }

    /// The message sent after the one showing, or past the newest the draft
    /// there was before; false when no walk is under way.
    fn newer(&mut self) -> bool {
        match self.recall {
            None => false,
            Some(i) if i + 1 < self.sent.len() => {
                self.show(i + 1);
                true
            }
            Some(_) => {
                let (draft, cursor) = self.stash.take().unwrap_or_default();
                self.remember(false);
                self.draft = draft;
                self.cursor = cursor.min(self.len());
                self.edited();
                true
            }
        }
    }

    /// Where the caret's line starts and ends, in chars.
    fn line(&self) -> (usize, usize) {
        let chars: Vec<char> = self.draft.chars().collect();
        let start = chars[..self.cursor].iter().rposition(|&c| c == '\n').map_or(0, |i| i + 1);
        let end = chars[self.cursor..].iter().position(|&c| c == '\n').map_or(chars.len(), |i| self.cursor + i);
        (start, end)
    }

    /// ↑: the line above, at the same column; on the first line the message
    /// sent before, or else the draft's start.
    fn up(&mut self, recall: bool) {
        let (start, _) = self.line();
        if start == 0 {
            if !recall || !self.older() {
                self.cursor = 0;
            }
            return;
        }
        let column = self.cursor - start;
        let above = self.draft.chars().take(start - 1).collect::<String>().rfind('\n');
        let above = above.map_or(0, |at| self.draft[..=at].chars().count());
        self.cursor = above + column.min(start - 1 - above);
    }

    /// ↓: the line below, at the same column; on the last line the message
    /// sent after the one showing, or else the draft's end.
    fn down(&mut self, recall: bool) {
        let (start, end) = self.line();
        if end == self.len() {
            if !recall || !self.newer() {
                self.cursor = end;
            }
            return;
        }
        let column = self.cursor - start;
        let below = end + 1;
        let below_end = self.draft.chars().skip(below).position(|c| c == '\n').map_or(self.len(), |i| below + i);
        self.cursor = below + column.min(below_end - below);
    }

    fn insert_typed(&mut self, text: &str, typing: bool) {
        self.remember(typing);
        let range = self.selection();
        self.draft.replace_range(self.byte(range.start)..self.byte(range.end), text);
        self.cursor = range.start + text.chars().count();
        self.edited();
    }

    pub fn insert(&mut self, text: &str) {
        self.insert_typed(text, false);
    }

    /// Replaces the draft, with the caret at its end.
    pub fn set(&mut self, text: &str) {
        self.remember(false);
        self.draft = text.to_string();
        self.cursor = self.len();
        self.edited();
    }

    /// Empties the draft and returns it (undo brings it back).
    pub fn take(&mut self) -> String {
        if !self.draft.is_empty() {
            self.remember(false);
        }
        self.cursor = 0;
        self.edited();
        std::mem::take(&mut self.draft)
    }

    /// Pastes `text`: a long one as a placeholder, which `expand` turns back.
    /// Pasting the same text again expands its placeholder in place.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
        if self.anchor.is_none() && self.last_paste.is_some_and(|id| self.pastes[id - 1] == text) && self.expand_last()
        {
            return;
        }
        let breaks = text.matches('\n').count();
        let chars = text.chars().count();
        if chars <= PASTE_CHARS && breaks <= PASTE_BREAKS {
            return self.insert(&text);
        }
        self.pastes.push(text);
        let id = self.pastes.len();
        self.insert(&placeholder(id, breaks));
        self.last_paste = Some(id);
        self.hint = (chars <= EXPAND_CHARS).then(|| (id, Instant::now()));
    }

    /// Puts the newest placeholder back as its text, the caret after it, if
    /// it is the last paste's; false if not.
    fn expand_last(&mut self) -> bool {
        let newest = placeholders(&self.draft)
            .into_iter()
            .filter(|(_, id)| (1..=self.pastes.len()).contains(id))
            .max_by_key(|(_, id)| *id);
        let Some((range, id)) = newest.filter(|(_, id)| Some(*id) == self.last_paste) else { return false };
        let text = self.pastes[id - 1].clone();
        if text.chars().count() > EXPAND_CHARS {
            return false;
        }
        self.remember(false);
        self.draft.replace_range(range.clone(), &text);
        self.cursor = self.draft[..range.start + text.len()].chars().count();
        self.last_paste = None;
        self.hint = None;
        self.edited();
        true
    }

    /// The paste whose "paste again to expand" hint is showing, for a while
    /// after it was made and while there is a draft.
    pub fn expand_hint(&self) -> Option<usize> {
        let (id, at) = self.hint?;
        (at.elapsed() < EXPAND_HINT && !self.draft.is_empty()).then_some(id)
    }

    /// `text` with the placeholders of pastes put back as what was pasted;
    /// one edited out of shape stays as it is.
    pub fn expand(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut from = 0;
        for (range, id) in placeholders(text) {
            if let Some(pasted) = id.checked_sub(1).and_then(|i| self.pastes.get(i)) {
                out.push_str(&text[from..range.start]);
                out.push_str(pasted);
                from = range.end;
            }
        }
        out.push_str(&text[from..]);
        out
    }

    /// One edit control per distinct paste in this draft.
    pub fn paste_chips(&self) -> BTreeMap<usize, (usize, bool)> {
        placeholders(&self.draft)
            .into_iter()
            .filter_map(|(_, id)| {
                let text = self.pastes.get(id.checked_sub(1)?)?;
                Some((id, (text.len(), self.editors.contains_key(&id))))
            })
            .collect()
    }

    pub fn edit_paste(&mut self, id: usize) {
        if self.paste_chips().get(&id).is_none_or(|(_, open)| *open) {
            return;
        }
        match super::paste::Editor::open(&self.pastes[id - 1]) {
            Ok(editor) => {
                self.editors.insert(id, editor);
                self.warned = false;
            }
            Err(err) => self.refuse(format!("Could not edit paste #{id}: {err}"), "error"),
        }
    }

    /// [`Composer::edit_paste`] with a stand-in for `tern`.
    #[cfg(all(test, unix))]
    pub fn edit_paste_with(&mut self, id: usize, bin: &std::ffi::OsStr) {
        // Another test's fork can hold the script just written open for a moment.
        let editor = loop {
            match super::paste::Editor::start(bin, &self.pastes[id - 1]) {
                Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => std::thread::yield_now(),
                started => break started.unwrap(),
            }
        };
        self.editors.insert(id, editor);
        self.warned = false;
    }

    pub fn editing_pastes(&self) -> bool {
        !self.editors.is_empty()
    }

    /// Whether to hold the message because a paste is still open in a split,
    /// saying so. sand sees only what was saved there, and sending takes the
    /// file away. Once per editor: the person may well mean to send.
    pub fn warn_open_pastes(&mut self) -> bool {
        let Some(id) = self.editors.keys().next().filter(|_| !self.warned) else { return false };
        let text = format!("Paste #{id} is still open. Save it there first, then press Enter again to send");
        self.refuse(text, "warning");
        self.warned = true;
        true
    }

    /// Retire the editor as soon as the placeholder leaves this draft. A
    /// subsequent undo or recall must not pick up a later save.
    /// On error, show the problem and hold a submission in progress so
    /// the user can check the retained version before sending.
    pub fn poll_pastes(&mut self, force: bool) -> std::io::Result<bool> {
        if self.editors.is_empty() {
            return Ok(false);
        }
        let chips = self.paste_chips();
        let mut changed = false;
        let mut failed = None;
        for (id, mut editor) in std::mem::take(&mut self.editors) {
            if !chips.contains_key(&id) {
                continue;
            }
            match editor.poll(force) {
                Ok((text, closed)) => {
                    if let Some(text) = text {
                        changed |= self.replace_paste(id, text);
                    }
                    if !closed {
                        self.editors.insert(id, editor);
                    }
                    changed |= closed;
                }
                Err(err) => {
                    self.refuse(format!("Paste #{id} kept its previous text: {err}"), "warning");
                    failed = Some(err);
                }
            }
        }
        failed.map_or(Ok(changed), Err)
    }

    /// Adjust the displayed line count and keep the caret and selection on
    /// the same side of each placeholder, including after non-ASCII text.
    fn replace_paste(&mut self, id: usize, text: String) -> bool {
        if self.pastes[id - 1] == text {
            return false;
        }
        let label = placeholder(id, text.matches('\n').count());
        for (span, n) in placeholders(&self.draft).into_iter().rev() {
            if n != id {
                continue;
            }
            let start = self.draft[..span.start].chars().count();
            // The placeholder itself contains only ASCII.
            let adjust = |cursor: usize| {
                if cursor >= start + span.len() {
                    cursor - span.len() + label.len()
                } else {
                    cursor.min(start + label.len())
                }
            };
            self.anchor = self.anchor.map(adjust);
            self.cursor = adjust(self.cursor);
            self.draft.replace_range(span, &label);
        }
        self.pastes[id - 1] = text;
        self.hint = None;
        true
    }

    /// Where the draft's placeholders of pastes are, in UTF-16 units, for the
    /// editor to mark them.
    pub fn placeholders_utf16(&self) -> Vec<(usize, usize)> {
        let utf16 = |at: usize| self.draft[..at].encode_utf16().count();
        placeholders(&self.draft)
            .into_iter()
            .filter(|(_, id)| (1..=self.pastes.len()).contains(id))
            .map(|(range, _)| (utf16(range.start), utf16(range.end)))
            .collect()
    }

    /// Applies a native edit: UTF-16 `[from, to)` replaced with `text`, the
    /// caret then at `cursor`. Ignored when the draft changed since Tern saw
    /// it (`len`), as keys in flight would have.
    pub fn edit(&mut self, from: usize, to: usize, text: &str, cursor: usize, len: usize) {
        if len != self.len_utf16() || from > to || to > len {
            return;
        }
        if from != to || !text.is_empty() {
            self.remember(false);
            let (start, end) = (self.char_at(from), self.char_at(to));
            let (start, end) = (self.byte(start), self.byte(end));
            self.draft.replace_range(start..end, text);
            self.edited();
        }
        self.anchor = None;
        self.typing = false;
        self.cursor = self.char_at(cursor);
    }

    /// The `@` mention being typed at the caret: where its `@` is and what follows it.
    pub fn mention(&self) -> Option<(usize, String)> {
        super::files::at_caret(&self.draft, self.cursor)
    }

    /// Replaces the draft from char `start` to the caret with `text`; a space
    /// `text` ends with takes the place of one after the caret.
    pub fn replace_to_caret(&mut self, start: usize, text: &str) {
        if start > self.cursor {
            return;
        }
        self.remember(false);
        let spaced = text.ends_with(' ') && self.draft.chars().nth(self.cursor) == Some(' ');
        let (from, to) = (self.byte(start), self.byte(self.cursor + usize::from(spaced)));
        self.draft.replace_range(from..to, text);
        self.cursor = start + text.chars().count();
        self.edited();
    }

    /// Takes the last change back.
    pub fn undo(&mut self) {
        if let Some((draft, cursor)) = self.history.pop() {
            self.draft = draft;
            self.cursor = cursor;
            self.typing = false;
            self.edited();
        }
    }

    /// Treat identifiers and punctuation as separate runs. Ctrl+Right
    /// lands at the next start, Option+Right at the end of the word.
    fn word(&self, left: bool, next_start: bool) -> usize {
        fn run(chars: impl Iterator<Item = char>, next_start: bool) -> usize {
            let mut chars = chars.peekable();
            let mut count = 0;
            if !next_start {
                while chars.next_if(|c| c.is_whitespace()).is_some() {
                    count += 1;
                }
            }
            let ident = |c: char| c.is_alphanumeric() || c == '_';
            if let Some(&first) = chars.peek() {
                while chars.next_if(|&c| !c.is_whitespace() && ident(c) == ident(first)).is_some() {
                    count += 1;
                }
            }
            if next_start {
                while chars.next_if(|c| c.is_whitespace()).is_some() {
                    count += 1;
                }
            }
            count
        }

        let (before, after) = self.draft.split_at(self.byte(self.cursor));
        if left { self.cursor - run(before.chars().rev(), false) } else { self.cursor + run(after.chars(), next_start) }
    }

    fn navigate(&mut self, key: &Key) {
        self.typing = false;
        let old = self.cursor;
        let left = key.name == "left";
        match key.name.as_str() {
            "up" if key.ctrl || key.meta => self.cursor = 0,
            "down" if key.ctrl || key.meta => self.cursor = self.len(),
            "up" => self.up(key.is("up")),
            "down" => self.down(key.is("down")),
            "home" => self.cursor = 0,
            "end" => self.cursor = self.len(),
            _ if key.meta => {
                let (start, end) = self.line();
                self.cursor = if left { start } else { end };
            }
            _ if key.ctrl || key.alt => self.cursor = self.word(left, key.ctrl),
            _ if !key.shift && self.anchor.is_some() => {
                let range = self.selection();
                self.cursor = if left { range.start } else { range.end };
            }
            "left" => self.cursor = self.cursor.saturating_sub(1),
            _ => self.cursor = (self.cursor + 1).min(self.len()),
        }
        let anchor = self.anchor.unwrap_or(old);
        self.anchor = (key.shift && anchor != self.cursor).then_some(anchor);
    }

    fn delete(&mut self, key: &Key) -> bool {
        let mut range = self.selection();
        if range.is_empty() {
            let left = key.name == "backspace" || key.is("ctrl+w");
            let target = if key.meta {
                let (start, end) = self.line();
                if left { start } else { end }
            } else if key.ctrl || key.alt {
                self.word(left, false)
            } else if left {
                self.cursor.saturating_sub(1)
            } else {
                (self.cursor + 1).min(self.len())
            };
            range = self.cursor.min(target)..self.cursor.max(target);
        }
        if range.is_empty() {
            return false;
        }
        let mut bytes = self.byte(range.start)..self.byte(range.end);
        // Deleting into a paste from either side takes the placeholder whole.
        for (span, id) in placeholders(&self.draft) {
            if (1..=self.pastes.len()).contains(&id) && bytes.start < span.end && bytes.end > span.start {
                bytes.start = bytes.start.min(span.start);
                bytes.end = bytes.end.max(span.end);
            }
        }
        self.remember(false);
        self.cursor = self.draft[..bytes.start].chars().count();
        self.draft.replace_range(bytes, "");
        self.edited();
        true
    }

    /// Applies an editing key; false for a key that edits nothing.
    pub fn key(&mut self, key: &Key) -> bool {
        match key.name.as_str() {
            "enter" if key.shift || key.alt => self.insert("\n"),
            "backspace" | "delete" => return self.delete(key),
            "w" if key.is("ctrl+w") => return self.delete(key),
            "left" | "right" | "up" | "down" | "home" | "end" => self.navigate(key),
            "a" if key.is("ctrl+a") || key.is("meta+a") => {
                self.typing = false;
                self.cursor = self.len();
                self.anchor = (self.cursor > 0).then_some(0);
            }
            "u" if key.ctrl => {
                self.remember(false);
                let at = self.byte(self.cursor);
                self.draft.drain(..at);
                self.cursor = 0;
                self.edited();
            }
            "z" if key.ctrl || key.meta => self.undo(),
            "paste" => self.paste(key.text.as_deref().unwrap_or_default()),
            _ => match key.typed() {
                Some(text) => {
                    let word = text.chars().all(char::is_alphanumeric);
                    self.insert_typed(text, word);
                }
                None => return false,
            },
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Key {
        Key::named(name)
    }

    fn typed(text: &str) -> Key {
        Key { text: Some(text.into()), ..Key::named(text) }
    }

    #[test]
    fn ctrl_arrows_move_between_word_starts_and_break_undo_groups() {
        let mut c = Composer::default();
        c.key(&typed("café_2.rs  世界"));
        let mut decoder = tern_sdk::keys::Decoder::new();
        let keys = decoder.feed(b"\x1b[1;5D\x1b[1;5D\x1b[1;5D\x1b[1;5D\x1b[1;5C");
        assert_eq!(keys.len(), 5);
        for (key, at) in keys.iter().zip([11, 7, 6, 0, 6]) {
            assert!(c.key(key));
            assert_eq!(c.cursor, at);
        }
        c.key(&typed("x"));
        c.undo();
        assert_eq!((c.draft.as_str(), c.cursor), ("café_2.rs  世界", 6));
    }

    #[test]
    fn selections_collapse_and_are_replaced_by_typing_paste_or_delete() {
        let mut c = Composer::default();
        c.set("😀 two");
        let select = Key { ctrl: true, shift: true, ..key("left") };
        c.key(&select);
        c.key(&key("right"));
        assert!(c.at_end() && !c.has_selection());
        c.key(&select);
        c.key(&typed("三"));
        assert_eq!(c.draft, "😀 三");
        assert!(!c.has_selection());
        c.key(&Key { ctrl: true, ..key("a") });
        c.paste("hello");
        assert_eq!(c.draft, "hello");
        c.key(&select);
        c.key(&key("delete"));
        assert!(c.is_empty());
        c.undo();
        assert_eq!(c.draft, "hello");
    }

    #[test]
    fn word_deletion_respects_unicode_and_paste_placeholders() {
        let mut c = Composer::default();
        c.set("😀  café");
        c.key(&Key { ctrl: true, ..key("backspace") });
        assert_eq!(c.draft, "😀  ");
        c.paste("a\nb\nc\nd");
        c.key(&Key { alt: true, ..key("backspace") });
        assert_eq!(c.draft, "😀  ");
        c.undo();
        assert_eq!(c.expand(&c.draft), "😀  a\nb\nc\nd");
        c.key(&key("home"));
        c.key(&Key { ctrl: true, ..key("delete") });
        assert_eq!(c.expand(&c.draft), "  a\nb\nc\nd");
    }

    #[test]
    fn edits_by_codepoint_and_reports_utf16_cursors() {
        let mut c = Composer::default();
        c.insert("a😀é");
        assert_eq!(c.cursor_utf16(), 4);
        assert!(c.key(&key("left")));
        c.insert("界");
        assert_eq!(c.draft, "a😀界é");
        assert_eq!(c.cursor_utf16(), 4);
        assert!(c.key(&key("backspace")));
        assert!(c.key(&key("delete")));
        assert_eq!(c.draft, "a😀");
        assert!(c.key(&key("home")));
        assert!(!c.key(&key("backspace")));
        assert_eq!(c.draft, "a😀");
        assert_eq!(c.take(), "a😀");
        assert!(c.is_empty());
        assert_eq!(c.cursor_utf16(), 0);
    }

    #[test]
    fn shift_enter_breaks_the_line_and_plain_enter_is_left_alone() {
        let mut c = Composer::default();
        c.insert("one");
        assert!(c.key(&Key { shift: true, ..key("enter") }));
        assert!(!c.key(&key("enter")));
        let paste = Key { text: Some("two".into()), ..key("paste") };
        assert!(c.key(&paste));
        assert_eq!(c.draft, "one\ntwo");
        assert!(c.key(&Key { ctrl: true, ..key("u") }));
        assert!(c.is_empty());
    }

    #[test]
    fn a_save_only_updates_its_paste_and_retains_the_selection() {
        let mut c = Composer::default();
        c.insert("🌏 ");
        c.paste("a\nb\nc\nd");
        c.paste("1\n2\n3\n4");
        c.insert(" end");
        let before = c.sent_of(&c.draft);
        c.anchor = Some(1);
        assert!(c.replace_paste(1, "changed".into()));
        assert_eq!(c.draft, "🌏 [Pasted text #1][Pasted text #2 +3 lines] end");
        assert_eq!(c.expand(&c.draft), "🌏 changed1\n2\n3\n4 end");
        assert_eq!(c.cursor_utf16(), c.draft.encode_utf16().count());
        assert_eq!(c.anchor_utf16(), Some(2));
        assert_eq!(before.pastes[&1], "a\nb\nc\nd");
        assert_eq!(c.paste_chips().len(), 2);
        c.take();
        assert!(c.paste_chips().is_empty());
        c.edit_paste(1);
        assert!(!c.editing_pastes());
    }

    #[test]
    fn long_pastes_show_as_placeholders_and_expand_to_what_was_pasted() {
        let mut c = Composer::default();
        let paste = |text: &str| Key { text: Some(text.into()), ..key("paste") };
        c.insert("see ");
        c.key(&paste("a\nb\nc"));
        assert_eq!(c.draft, "see a\nb\nc", "two line breaks stay inline");
        c.set("see ");
        c.key(&paste("a\r\nb\nc\nd"));
        c.insert(" and ");
        let long = "x".repeat(801);
        c.key(&paste(&long));
        assert_eq!(c.draft, "see [Pasted text #1 +3 lines] and [Pasted text #2]");
        assert_eq!(c.expand(&c.draft), format!("see a\nb\nc\nd and {long}"));
        // A placeholder edited out of shape, or of no paste, is sent as typed.
        assert_eq!(c.expand("[Pasted text #1 +3 line] [Pasted text #9]"), "[Pasted text #1 +3 line] [Pasted text #9]");

        // Backspace takes a placeholder whole; undo brings it back, still expanding.
        assert!(c.key(&key("backspace")));
        assert_eq!(c.draft, "see [Pasted text #1 +3 lines] and ");
        assert!(c.key(&key("backspace")));
        assert_eq!(c.draft, "see [Pasted text #1 +3 lines] and");
        assert_eq!(c.take(), "see [Pasted text #1 +3 lines] and");
        c.undo();
        assert_eq!(c.expand(&c.draft), "see a\nb\nc\nd and");
        // The paste itself is one undo step.
        c.set("");
        c.key(&paste(&long));
        c.undo();
        assert_eq!(c.draft, "");
    }

    #[test]
    fn pasting_the_same_text_again_expands_its_placeholder() {
        let mut c = Composer::default();
        let paste = |text: &str| Key { text: Some(text.into()), ..key("paste") };
        c.key(&paste("a\tb\nc\nd\ne"));
        c.insert(" tail");
        assert_eq!(c.expand_hint(), Some(1));
        c.key(&Key::named("home"));
        c.key(&paste("a\tb\nc\nd\ne"));
        assert_eq!(c.draft, "a    b\nc\nd\ne tail", "tabs go as four spaces");
        assert_eq!(c.cursor_utf16(), 12, "the caret ends after the expanded text");
        assert_eq!(c.expand_hint(), None);
        c.undo();
        assert_eq!(c.draft, "[Pasted text #1 +3 lines] tail");

        // Another text, or a paste that is not the newest, collapses anew.
        c.set("");
        c.key(&paste("1\n2\n3\n4"));
        c.key(&paste("5\n6\n7\n8"));
        c.key(&paste("1\n2\n3\n4"));
        assert_eq!(c.draft, "[Pasted text #2 +3 lines][Pasted text #3 +3 lines][Pasted text #4 +3 lines]");
        c.take();
        assert_eq!(c.expand_hint(), None, "no hint without a draft");
    }

    #[test]
    fn native_edits_replace_utf16_ranges() {
        let mut c = Composer::default();
        c.insert("hi 😀 there");
        // Tern's selection over "😀 " (UTF-16 3..6) replaced with "you ".
        c.edit(3, 6, "you ", 7, 11);
        assert_eq!((c.draft.as_str(), c.cursor_utf16()), ("hi you there", 7));
        // A caret move alone changes nothing else and is no undo step.
        c.edit(0, 0, "", 0, 12);
        assert_eq!(c.cursor_utf16(), 0);
        // An edit made against an older draft is dropped.
        c.edit(0, 2, "", 0, 99);
        assert_eq!(c.draft, "hi you there");
        c.undo();
        assert_eq!(c.draft, "hi 😀 there");
    }

    #[test]
    fn a_mention_is_completed_in_place() {
        let mut c = Composer::default();
        c.insert("see @ma please");
        c.edit(0, 0, "", 7, 14);
        assert_eq!(c.mention(), Some((4, "ma".into())));
        c.replace_to_caret(4, "@src/main.rs ");
        assert_eq!((c.draft.as_str(), c.cursor_utf16()), ("see @src/main.rs please", 17));
        assert_eq!(c.mention(), None);
        c.undo();
        assert_eq!(c.draft, "see @ma please");
    }

    #[test]
    fn undo_takes_back_words_edits_and_a_sent_draft() {
        let mut c = Composer::default();
        for ch in ["f", "i", "x"] {
            c.key(&typed(ch));
        }
        c.key(&typed(" "));
        for ch in ["i", "t"] {
            c.key(&typed(ch));
        }
        assert_eq!(c.draft, "fix it");
        c.undo();
        assert_eq!(c.draft, "fix ");
        c.undo();
        assert_eq!(c.draft, "fix");
        c.undo();
        assert_eq!(c.draft, "");
        c.set("draft");
        assert_eq!(c.take(), "draft");
        c.key(&Key { ctrl: true, ..key("z") });
        assert_eq!((c.draft.as_str(), c.cursor_utf16()), ("draft", 5), "a sent draft comes back");
    }

    fn sent(draft: &str) -> Sent {
        Sent { draft: draft.into(), ..Sent::default() }
    }

    #[test]
    fn up_and_down_walk_through_the_messages_sent_and_back_to_the_draft() {
        let mut c = Composer::default();
        assert!(c.record(sent("one")));
        assert!(c.record(sent("two")));
        assert!(!c.record(sent("two")), "the same again is kept once");
        assert!(!c.record(sent("  ")), "nor an empty one");
        c.insert("half");
        c.key(&key("left"));
        c.key(&key("up"));
        assert_eq!((c.draft.as_str(), c.cursor_utf16()), ("two", 3), "the caret at its end");
        c.key(&key("up"));
        assert_eq!(c.draft, "one");
        c.key(&key("up"));
        assert_eq!((c.draft.as_str(), c.cursor_utf16()), ("one", 0), "past the oldest, to the start");
        c.key(&key("down"));
        assert_eq!(c.draft, "two");
        c.key(&key("down"));
        assert_eq!((c.draft.as_str(), c.cursor_utf16()), ("half", 3), "the draft, caret and all");
        c.key(&key("down"));
        assert_eq!((c.draft.as_str(), c.cursor_utf16()), ("half", 4), "then only its end");

        // Editing a recalled message ends the walk; ↑ starts again from the newest.
        c.key(&key("up"));
        c.key(&key("up"));
        c.key(&typed("!"));
        assert_eq!(c.draft, "one!");
        c.key(&key("down"));
        assert_eq!(c.draft, "one!");
        c.key(&key("up"));
        assert_eq!(c.draft, "two");
        c.key(&key("down"));
        assert_eq!(c.draft, "one!");
        // Undo takes a recall back.
        c.key(&key("up"));
        c.undo();
        assert_eq!(c.draft, "one!");
        // With a modifier the arrows do not walk.
        assert!(c.key(&Key { shift: true, ..key("up") }));
        assert_eq!(c.draft, "one!");
        assert_eq!(c.selection(), 0..4);
    }

    #[test]
    fn up_and_down_move_between_lines_before_walking() {
        let mut c = Composer::default();
        c.record(sent("old"));
        c.insert("ab\nlonger\nc");
        c.key(&key("up"));
        assert_eq!(c.cursor_utf16(), 4, "column 1 of the line above");
        for _ in 0..5 {
            c.key(&key("right"));
        }
        c.key(&key("up"));
        assert_eq!(c.cursor_utf16(), 2, "a shorter line takes its end");
        c.key(&key("up"));
        assert_eq!(c.draft, "old", "from the first line, the message sent");
        c.key(&key("down"));
        assert_eq!(c.draft, "ab\nlonger\nc");
        c.key(&key("home"));
        c.key(&key("right"));
        c.key(&key("right"));
        c.key(&key("down"));
        assert_eq!(c.cursor_utf16(), 5, "column 2 of the line below");
        c.key(&key("down"));
        assert_eq!(c.cursor_utf16(), 11, "a shorter line takes its end");
    }

    #[test]
    fn a_recalled_message_keeps_its_pastes_under_new_numbers() {
        let mut c = Composer::default();
        let paste = |text: &str| Key { text: Some(text.into()), ..key("paste") };
        c.key(&paste("1\n2\n3\n4"));
        c.insert(" and ");
        c.key(&paste("5\n6\n7\n8"));
        let draft = c.take();
        let kept = c.sent_of(&draft);
        assert_eq!(kept.pastes.keys().copied().collect::<Vec<_>>(), [1, 2]);

        // As in a later run: the composer has a paste of its own as #1.
        let mut c = Composer::default();
        c.load_sent(vec![kept]);
        c.key(&paste("x\ny\nz\nw"));
        c.take();
        c.key(&key("up"));
        assert_eq!(c.draft, "[Pasted text #2 +3 lines] and [Pasted text #3 +3 lines]");
        assert_eq!(c.expand(&c.draft), "1\n2\n3\n4 and 5\n6\n7\n8");
    }
}
