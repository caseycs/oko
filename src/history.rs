//! Search of past Claude Code sessions: the user's prompts and Claude's text
//! replies in `<config>/projects/*/*.jsonl`, ranked by keywords, then by Jev.
//!
//! Tool calls, tool output, thinking and subagent transcripts are left out:
//! they are most of a transcript's bytes and repeat the code. Transcripts only
//! grow, so a refresh reads what was appended since the last one; the parsed
//! messages are saved beside the code-search cache, private to the user.

use crate::ranking::{self, JevCallStats, RankItem, RankOptions, RankingIntent};
use crate::search::{STOP_WORDS, tokenize};
use crate::stemmer::stemmer;
use anyhow::{Context, Result, bail};
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const FORMAT_VERSION: u32 = 1;
/// Text kept per message: a pasted log is found by its start.
const MESSAGE_BYTES: usize = 16 * 1024;
/// Keyword matches Jev judges.
const SHORTLIST: usize = 60;
/// Keyword matches one session may hold, so that one long session about the
/// question (often the asking one) leaves room for at least `SHOWN` sessions.
const SHORTLIST_PER_SESSION: usize = SHORTLIST / SHOWN;
/// Messages shown: one per session, unless the search is of one session.
const SHOWN: usize = 10;
/// Characters of a message shown to the agent, and sent to Jev.
const SHOWN_CHARS: usize = 700;
const JUDGED_CHARS: usize = 500;

/// One prompt or reply.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Message {
    pub session: String,
    pub cwd: String,
    pub branch: String,
    pub timestamp: String,
    /// The user's prompt, else Claude's reply.
    pub user: bool,
    /// 1-based line of the transcript.
    pub line: usize,
    pub text: String,
    /// Term ids and counts, sorted by id; rebuilt after loading.
    #[serde(skip)]
    terms: Vec<(u32, u32)>,
    #[serde(skip)]
    length: u32,
}

#[derive(Default, Serialize, Deserialize)]
struct Transcript {
    len: u64,
    modified_ns: u64,
    /// Bytes read: up to the end of the last complete line.
    read: u64,
    /// Lines read.
    lines: usize,
    messages: Vec<Message>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    transcripts: BTreeMap<String, Transcript>,
}

/// The session history of one Claude Code config directory.
pub struct History {
    config: PathBuf,
    cache: Option<PathBuf>,
    /// By path relative to the config directory.
    transcripts: BTreeMap<String, Transcript>,
    /// Stemmed term → id.
    vocabulary: HashMap<String, u32>,
    /// Token as written → term id: stemming every word again is the slow part.
    tokens: HashMap<String, u32>,
    loaded: bool,
}

/// What a refresh found.
pub struct Refresh {
    /// Transcripts read now, wholly or from where the last read stopped.
    pub read: usize,
    /// Nothing was saved before: the index was built now.
    pub built: bool,
}

/// The keyword matches of one question, ready to rank without the index.
pub struct Prepared {
    config: PathBuf,
    messages: usize,
    sessions: usize,
    refresh: Refresh,
    terms: Vec<String>,
    candidates: Vec<(PathBuf, Message)>,
    /// The one session searched, if any.
    session: Option<String>,
}

pub struct Options {
    pub api_key: Option<String>,
    pub no_jev: bool,
    /// How long to wait for Jev before showing keyword order.
    pub timeout: Duration,
}

/// The config directory a caller named: `~` expanded, symlinks resolved, and
/// holding the `projects/` directory where Claude Code keeps transcripts.
pub fn config_directory(value: &str) -> Result<PathBuf> {
    let value = value.trim();
    if value.is_empty() {
        bail!(
            "config_dir is required: the Claude Code config directory whose sessions to search, as an absolute path."
        );
    }
    let home = || dirs::home_dir().context("Cannot find the home directory to expand ~.");
    let path = if value == "~" {
        home()?
    } else if let Some(rest) = value.strip_prefix("~/") {
        home()?.join(rest)
    } else {
        PathBuf::from(value)
    };
    if !path.is_absolute() {
        bail!("config_dir must be an absolute path or start with ~/, not {value:?}.");
    }
    let path = path
        .canonicalize()
        .with_context(|| format!("No Claude Code config directory at {}.", path.display()))?;
    if !path.join("projects").is_dir() {
        bail!(
            "{} has no projects/ directory, so no session history: pass a Claude Code config directory.",
            path.display()
        );
    }
    Ok(path)
}

/// Where histories are saved: OKO_CACHE_DIR, else the user cache directory.
/// None with OKO_NO_CACHE.
pub fn cache_directory() -> Option<PathBuf> {
    let disabled = std::env::var("OKO_NO_CACHE").is_ok_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    if disabled {
        return None;
    }
    std::env::var_os("OKO_CACHE_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::cache_dir().map(|path| path.join("oko").join("history")))
}

impl History {
    /// The history of `config` (from `config_directory`), from its saved
    /// index when there is one. Call `prepare` to bring it up to date.
    pub fn open(config: &Path) -> Self {
        Self::open_in(config, cache_directory())
    }

    pub fn open_in(config: &Path, cache: Option<PathBuf>) -> Self {
        let cache = cache.map(|directory| {
            let hash = Sha256::digest(config.to_string_lossy().as_bytes());
            directory.join(format!("history-v{FORMAT_VERSION}-{hash:x}.bin"))
        });
        let saved = cache
            .as_ref()
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| postcard::from_bytes::<Saved>(&bytes).ok())
            .filter(|saved| saved.version == FORMAT_VERSION);
        let mut history = History {
            config: config.to_owned(),
            cache,
            loaded: saved.is_some(),
            transcripts: saved.map(|saved| saved.transcripts).unwrap_or_default(),
            vocabulary: HashMap::new(),
            tokens: HashMap::new(),
        };
        history.index_new_messages();
        history
    }

    /// Reads what changed, then takes the keyword matches of `question`: in
    /// `session` only, when given.
    pub fn prepare(&mut self, question: &str, session: Option<&str>) -> Result<Prepared> {
        if question.trim().is_empty() {
            bail!("A non-empty question is required.");
        }
        let session = session.map(str::trim).filter(|id| !id.is_empty());
        let refresh = self.refresh()?;
        if let Some(id) = session
            && !self
                .transcripts
                .values()
                .flat_map(|t| &t.messages)
                .any(|m| m.session == id)
        {
            bail!(
                "No session {id} in the history of {}.",
                self.config.display()
            );
        }
        let terms: Vec<String> = query_terms(question);
        let candidates = self
            .keyword_matches(&terms, SHORTLIST, session)
            .into_iter()
            .map(|(key, message)| (self.config.join(key), message.clone()))
            .collect();
        let messages = self.transcripts.values().map(|t| t.messages.len()).sum();
        let sessions = self
            .transcripts
            .values()
            .filter(|t| !t.messages.is_empty())
            .count();
        Ok(Prepared {
            config: self.config.clone(),
            messages,
            sessions,
            refresh,
            terms,
            candidates,
            session: session.map(str::to_owned),
        })
    }

    /// Reads new and grown transcripts, forgets deleted ones, and saves the
    /// index when anything changed.
    pub fn refresh(&mut self) -> Result<Refresh> {
        let projects = self.config.join("projects");
        let mut listed = BTreeMap::new();
        for project in fs::read_dir(&projects)
            .with_context(|| format!("Cannot read {}.", projects.display()))?
            .flatten()
        {
            let Ok(files) = fs::read_dir(project.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let Ok(metadata) = file.metadata() else {
                    continue;
                };
                if !metadata.is_file() || path.extension().is_none_or(|ext| ext != "jsonl") {
                    continue;
                }
                let modified_ns = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |since| since.as_nanos() as u64);
                let Ok(key) = path.strip_prefix(&self.config) else {
                    continue;
                };
                listed.insert(
                    key.to_string_lossy().into_owned(),
                    (path, metadata.len(), modified_ns),
                );
            }
        }
        let before = self.transcripts.len();
        self.transcripts.retain(|key, _| listed.contains_key(key));
        let mut changed = self.transcripts.len() != before;
        // What to read, and from where: a transcript only grows, so one that
        // did not shrink is read on from the last complete line.
        let mut jobs = Vec::new();
        for (key, (path, len, modified_ns)) in &listed {
            match self.transcripts.get(key) {
                Some(t) if t.len == *len && t.modified_ns == *modified_ns => {}
                Some(t) if *len >= t.len => jobs.push((key, path, t.read, t.lines)),
                _ => jobs.push((key, path, 0, 0)),
            }
        }
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
        let results: Vec<_> = std::thread::scope(|scope| {
            let handles: Vec<_> = jobs
                .chunks(jobs.len().div_ceil(workers).max(1))
                .map(|batch| {
                    scope.spawn(move || {
                        batch
                            .iter()
                            .map(|(key, path, start, lines)| {
                                (*key, *start, read_transcript(path, *start, *lines))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap_or_default())
                .collect()
        });
        let read = results.len();
        for (key, start, result) in results {
            // A transcript that cannot be read now keeps what was read before.
            let Ok((read, lines, messages)) = result else {
                continue;
            };
            let (_, len, modified_ns) = listed[key];
            let transcript = self.transcripts.entry(key.clone()).or_default();
            if start == 0 {
                transcript.messages.clear();
                transcript.lines = 0;
            }
            transcript.len = len;
            transcript.modified_ns = modified_ns;
            transcript.read = read;
            transcript.lines += lines;
            transcript.messages.extend(messages);
            changed = true;
        }
        let built = !self.loaded;
        if changed {
            self.index_new_messages();
            self.save();
        }
        self.loaded = true;
        Ok(Refresh { read, built })
    }

    fn save(&self) {
        let Some(path) = &self.cache else {
            return;
        };
        // Serialized by reference: the messages are not cloned.
        let bytes = match postcard::to_allocvec(&SavedRef {
            version: FORMAT_VERSION,
            transcripts: &self.transcripts,
        }) {
            Ok(bytes) => bytes,
            Err(_) => return,
        };
        let Some(directory) = path.parent() else {
            return;
        };
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        if builder.create(directory).is_err() {
            return;
        }
        // A temporary file is private (0600) and replaces the old one whole.
        let Ok(mut file) = tempfile::NamedTempFile::new_in(directory) else {
            return;
        };
        if file.write_all(&bytes).is_ok() {
            let _ = file.persist(path);
        }
    }

    /// Counts the terms of messages not counted yet: every message after
    /// loading, the new ones after a refresh.
    fn index_new_messages(&mut self) {
        let (vocabulary, tokens) = (&mut self.vocabulary, &mut self.tokens);
        for message in self
            .transcripts
            .values_mut()
            .flat_map(|t| t.messages.iter_mut())
            .filter(|m| m.length == 0)
        {
            let mut counts: HashMap<u32, u32> = HashMap::new();
            for token in tokenize(&message.text) {
                let id = match tokens.get(&token) {
                    Some(id) => *id,
                    None => {
                        let next = vocabulary.len() as u32;
                        let id = *vocabulary.entry(stemmer(&token)).or_insert(next);
                        tokens.insert(token, id);
                        id
                    }
                };
                *counts.entry(id).or_default() += 1;
            }
            message.length = counts.values().sum();
            let mut terms: Vec<(u32, u32)> = counts.into_iter().collect();
            terms.sort_unstable();
            message.terms = terms;
        }
    }

    /// BM25 over all messages, or over one session's, newest first among
    /// equal scores. Across sessions, each holds at most
    /// `SHORTLIST_PER_SESSION` of the `limit`.
    fn keyword_matches(
        &self,
        terms: &[String],
        limit: usize,
        session: Option<&str>,
    ) -> Vec<(&str, &Message)> {
        let ids: Vec<u32> = terms
            .iter()
            .filter_map(|term| self.vocabulary.get(term).copied())
            .collect();
        if ids.is_empty() {
            return vec![];
        }
        let all: Vec<(&str, &Message)> = self
            .transcripts
            .iter()
            .flat_map(|(key, t)| t.messages.iter().map(move |m| (key.as_str(), m)))
            .collect();
        // Statistics stay those of the whole history; only the scored set narrows.
        let tf = |message: &Message, id: u32| {
            message
                .terms
                .binary_search_by_key(&id, |(term, _)| *term)
                .map_or(0, |index| message.terms[index].1)
        };
        let documents = all.len() as f64;
        let average = all.iter().map(|(_, m)| m.length as f64).sum::<f64>() / documents.max(1.0);
        let idf: Vec<f64> = ids
            .iter()
            .map(|&id| {
                let df = all.iter().filter(|(_, m)| tf(m, id) > 0).count() as f64;
                (1.0 + (documents - df + 0.5) / (df + 0.5)).ln()
            })
            .collect();
        // Standard BM25, as for code: https://lucene.apache.org/core/9_6_0/core/org/apache/lucene/search/similarities/BM25Similarity.html
        const K1: f64 = 1.2;
        const B: f64 = 0.75;
        let mut scored: Vec<(f64, &str, &Message)> = all
            .into_iter()
            .filter(|(_, message)| session.is_none_or(|id| message.session == id))
            .filter_map(|(key, message)| {
                let norm = K1 * (1.0 - B + B * message.length as f64 / average.max(1.0));
                let score: f64 = ids
                    .iter()
                    .zip(&idf)
                    .map(|(&id, idf)| {
                        let tf = tf(message, id) as f64;
                        idf * tf * (K1 + 1.0) / (tf + norm)
                    })
                    .sum();
                (score > 0.0).then_some((score, key, message))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.2.timestamp.cmp(&a.2.timestamp))
        });
        let per_session = if session.is_some() {
            limit
        } else {
            SHORTLIST_PER_SESSION
        };
        let mut taken: HashMap<&str, usize> = HashMap::new();
        scored
            .into_iter()
            .filter(|(_, _, m)| {
                let count = taken.entry(m.session.as_str()).or_default();
                *count += 1;
                *count <= per_session
            })
            .take(limit)
            .map(|(_, key, m)| (key, m))
            .collect()
    }
}

#[derive(Serialize)]
struct SavedRef<'a> {
    version: u32,
    transcripts: &'a BTreeMap<String, Transcript>,
}

impl Prepared {
    /// Up to ten messages, one per session unless one session is searched: the ones Jev judges relevant, in its order, or keyword order
    /// when Jev is not asked or cannot answer in time.
    pub fn answer(&self, question: &str, options: &Options) -> Result<String> {
        if self.candidates.is_empty() {
            return Ok(format!(
                "{}\nNo prompt or reply in this history has the question's words; try other words.",
                self.header()
            ));
        }
        if options.no_jev {
            return Ok(self.render(&self.keyword_order(), Some("Keyword order (--no-jev).")));
        }
        let items: Vec<RankItem> = self
            .candidates
            .iter()
            .enumerate()
            .map(|(index, (_, message))| RankItem {
                id: index.to_string(),
                text: format!(
                    "{}:\n{}",
                    describe(message),
                    snippet(&message.text, &self.terms, JUDGED_CHARS)
                ),
                source: None,
            })
            .collect();
        let mut calls: Vec<JevCallStats> = Vec::new();
        let ranking = ranking::rank_items_with_stats(
            question,
            &items,
            &RankOptions {
                api_key: options.api_key.clone(),
                // Every relevant one: the cap per session can skip some.
                limit: items.len(),
                no_jev: false,
                intent: RankingIntent::General,
                timeout: options.timeout,
            },
            "history",
            &mut calls,
        );
        match ranking {
            Ok(ranking) if ranking.results.is_empty() => {
                let mut text = self.header();
                text.push_str("\nNo message was judged relevant. Closest keyword matches:\n");
                for (path, message) in self.shown(self.candidates.iter()) {
                    let first = message.text.lines().next().unwrap_or("");
                    let first: String = first.chars().take(100).collect();
                    text.push_str(&format!(
                        "  {} {}:{}: {first}\n",
                        describe(message),
                        path.display(),
                        message.line
                    ));
                }
                Ok(text)
            }
            Ok(ranking) => {
                let relevant: Vec<&(PathBuf, Message)> = ranking
                    .results
                    .iter()
                    .filter_map(|item| item.id.parse::<usize>().ok())
                    .filter_map(|index| self.candidates.get(index))
                    .collect();
                Ok(self.render(&relevant, None))
            }
            Err(error) if !ranking::is_out_of_credit(&error) => match unavailable(&calls) {
                Some(reason) => Ok(self.render(
                    &self.keyword_order(),
                    Some(&format!(
                        "Jev was {reason}: keyword order, verify relevance."
                    )),
                )),
                None => Err(error),
            },
            Err(error) => Err(error),
        }
    }

    fn keyword_order(&self) -> Vec<&(PathBuf, Message)> {
        self.candidates.iter().collect()
    }

    /// The first `SHOWN` of `order`, one per session unless the search is of
    /// one session.
    fn shown<'a>(
        &self,
        order: impl Iterator<Item = &'a (PathBuf, Message)>,
    ) -> Vec<&'a (PathBuf, Message)> {
        let mut seen: Vec<&str> = Vec::new();
        order
            .filter(|(_, m)| {
                self.session.is_some() || {
                    let new = !seen.contains(&m.session.as_str());
                    seen.push(&m.session);
                    new
                }
            })
            .take(SHOWN)
            .collect()
    }

    fn header(&self) -> String {
        let state = if self.refresh.built {
            ", indexed now"
        } else if self.refresh.read > 0 {
            ", updated now"
        } else {
            ""
        };
        let mut header = format!(
            "History of {}: {} prompts and replies in {} sessions{state}.",
            self.config.display(),
            self.messages,
            self.sessions
        );
        if let Some(id) = &self.session {
            header.push_str(&format!(" Session {id} only."));
        }
        header
    }

    /// The messages `shown` of `order`.
    fn render(&self, order: &[&(PathBuf, Message)], note: Option<&str>) -> String {
        let chosen = self.shown(order.iter().copied());
        let mut text = self.header();
        text.push('\n');
        if let Some(note) = note {
            text.push_str(note);
            text.push('\n');
        }
        for (path, message) in &chosen {
            text.push_str(&format!(
                "\n{} · session {}\n{}:{}\n",
                describe(message),
                message.session,
                path.display(),
                message.line
            ));
            for line in snippet(&message.text, &self.terms, SHOWN_CHARS).lines() {
                text.push_str("  ");
                text.push_str(line);
                text.push('\n');
            }
        }
        text
    }
}

/// "2026-11-20 14:03 UTC · you · /path (branch)"
fn describe(message: &Message) -> String {
    let when = message
        .timestamp
        .get(..16)
        .unwrap_or(&message.timestamp)
        .replace('T', " ");
    let who = if message.user { "you" } else { "Claude" };
    let branch = if message.branch.is_empty() || message.branch == "HEAD" {
        String::new()
    } else {
        format!(" ({})", message.branch)
    };
    format!("{when} UTC · {who} · {}{branch}", message.cwd)
}

/// The question's words as indexed: split, without question words, stemmed.
fn query_terms(question: &str) -> Vec<String> {
    let mut terms: Vec<String> = tokenize(question)
        .into_iter()
        .filter(|token| !STOP_WORDS.contains(&token.as_str()))
        .map(|token| stemmer(&token))
        .collect();
    terms.sort();
    terms.dedup();
    terms
}

/// About `chars` characters of `text`, from a little before the first word of
/// the question it holds.
fn snippet(text: &str, terms: &[String], chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_owned();
    }
    // ASCII lowering keeps byte offsets.
    let lower = text.to_ascii_lowercase();
    let at = terms
        .iter()
        .filter_map(|term| lower.find(term.as_str()))
        .min()
        .unwrap_or(0);
    let mut start = at.saturating_sub(chars / 4);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let body: String = text[start..].chars().take(chars).collect();
    let end = start + body.len();
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        body,
        if end < text.len() { "…" } else { "" }
    )
}

/// Why Jev could not answer, when that is a reason to show keyword order.
fn unavailable(calls: &[JevCallStats]) -> Option<&'static str> {
    let last = calls.last().filter(|call| !call.success)?;
    match (last.error_class.as_deref()?, last.http_status) {
        ("timeout", _) => Some("too slow"),
        ("transport" | "response_read", _) => Some("unreachable"),
        ("http_status", Some(429 | 500..)) => Some("unavailable"),
        _ => None,
    }
}

/// The messages of the complete lines after byte `start`, numbered on from
/// line `lines`: the end of the bytes read, the lines read, the messages.
fn read_transcript(path: &Path, start: u64, lines: usize) -> Result<(u64, usize, Vec<Message>)> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // Claude Code may be writing the last line.
    let complete = memchr::memrchr(b'\n', &bytes).map_or(0, |index| index + 1);
    let mut messages = Vec::new();
    let mut count = 0;
    if complete > 0 {
        for raw in bytes[..complete - 1].split(|byte| *byte == b'\n') {
            count += 1;
            if let Ok(line) = std::str::from_utf8(raw) {
                messages_of(line, lines + count, &mut messages);
            }
        }
    }
    Ok((start + complete as u64, count, messages))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    is_sidechain: bool,
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    git_branch: String,
    #[serde(default)]
    timestamp: String,
    message: Option<RecordMessage>,
}

#[derive(Deserialize)]
struct RecordMessage {
    #[serde(default)]
    content: Texts,
}

/// The text of a message's content: a string, or the `text` blocks of a list.
/// Other blocks (tool use and results, thinking, images) are skipped without
/// being copied.
#[derive(Default)]
struct Texts(Vec<String>);

impl<'de> Deserialize<'de> for Texts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TextsVisitor;
        impl<'de> Visitor<'de> for TextsVisitor {
            type Value = Texts;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a string or a list of content blocks")
            }
            fn visit_str<E>(self, value: &str) -> Result<Texts, E> {
                Ok(Texts(vec![value.to_owned()]))
            }
            fn visit_string<E>(self, value: String) -> Result<Texts, E> {
                Ok(Texts(vec![value]))
            }
            fn visit_unit<E>(self) -> Result<Texts, E> {
                Ok(Texts::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Texts, A::Error> {
                let mut texts = Vec::new();
                while let Some(block) = seq.next_element::<Block>()? {
                    if block.kind == "text"
                        && let Some(text) = block.text
                    {
                        texts.push(text);
                    }
                }
                Ok(Texts(texts))
            }
        }
        deserializer.deserialize_any(TextsVisitor)
    }
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type", default)]
    kind: String,
    text: Option<String>,
}

fn messages_of(line: &str, number: usize, out: &mut Vec<Message>) {
    // Most lines are tool output, progress and metadata: skip them unparsed.
    if !line.contains("\"type\":\"user\"") && !line.contains("\"type\":\"assistant\"") {
        return;
    }
    let Ok(record) = serde_json::from_str::<Record>(line) else {
        return;
    };
    let user = match record.kind.as_str() {
        "user" => true,
        "assistant" => false,
        _ => return,
    };
    if record.is_sidechain || record.is_meta {
        return;
    }
    let Some(message) = record.message else {
        return;
    };
    for text in message.content.0 {
        let text = cleaned(&text);
        if text.is_empty() {
            continue;
        }
        out.push(Message {
            session: record.session_id.clone(),
            cwd: record.cwd.clone(),
            branch: record.git_branch.clone(),
            timestamp: record.timestamp.clone(),
            user,
            line: number,
            text,
            ..Message::default()
        });
    }
}

/// The text without the reminders Claude Code adds to a prompt, trimmed and
/// cut to `MESSAGE_BYTES`.
fn cleaned(text: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        rest = match rest[start..].find(CLOSE) {
            Some(end) => &rest[start + end + CLOSE.len()..],
            None => "",
        };
    }
    out.push_str(rest);
    let mut out = out.trim().to_owned();
    if out.len() > MESSAGE_BYTES {
        let mut cut = MESSAGE_BYTES;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(value: serde_json::Value) -> String {
        format!("{}\n", serde_json::to_string(&value).unwrap())
    }

    fn prompt(session: &str, text: &str, at: &str) -> String {
        line(
            json!({"type":"user","isSidechain":false,"sessionId":session,"cwd":"/work/app",
            "gitBranch":"main","timestamp":at,"message":{"role":"user","content":text}}),
        )
    }

    fn reply(session: &str, text: &str, at: &str) -> String {
        line(
            json!({"type":"assistant","isSidechain":false,"sessionId":session,"cwd":"/work/app",
            "gitBranch":"main","timestamp":at,"message":{"role":"assistant","content":[
                {"type":"thinking","thinking":"private reasoning about retries"},
                {"type":"text","text":text},
                {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"grep retries"}}]}}),
        )
    }

    fn config() -> tempfile::TempDir {
        let config = tempfile::tempdir().unwrap();
        fs::create_dir_all(config.path().join("projects/-work-app/s1/subagents")).unwrap();
        config
    }

    fn texts(history: &History) -> Vec<String> {
        history
            .transcripts
            .values()
            .flat_map(|t| t.messages.iter().map(|m| m.text.clone()))
            .collect()
    }

    #[test]
    fn keeps_prompts_and_reply_text_only() {
        let config = config();
        let transcript = [
            prompt("s1", "how do we retry failed uploads?<system-reminder>ignore me</system-reminder>", "2026-11-01T10:00:00Z"),
            reply("s1", "Uploads retry three times with backoff.", "2026-11-01T10:00:05Z"),
            // A tool result comes back as a user record with no text block.
            line(json!({"type":"user","sessionId":"s1","message":{"content":[
                {"type":"tool_result","tool_use_id":"t1","content":"retries.rs: fn retry()"}]}})),
            line(json!({"type":"user","isSidechain":true,"sessionId":"s1","message":{"content":"subagent task about retries"}})),
            line(json!({"type":"user","isMeta":true,"sessionId":"s1","message":{"content":"meta about retries"}})),
            line(json!({"type":"attachment","attachment":{"content":"hook text about retries"}})),
            "not json about retries\n".into(),
        ]
        .concat();
        fs::write(
            config.path().join("projects/-work-app/s1.jsonl"),
            transcript,
        )
        .unwrap();
        fs::write(
            config
                .path()
                .join("projects/-work-app/s1/subagents/agent-a.jsonl"),
            prompt(
                "s1",
                "subagent transcript about retries",
                "2026-11-01T10:00:01Z",
            ),
        )
        .unwrap();
        let mut history = History::open_in(config.path(), None);
        let refresh = history.refresh().unwrap();
        assert!(refresh.built);
        assert_eq!(
            texts(&history),
            [
                "how do we retry failed uploads?",
                "Uploads retry three times with backoff."
            ]
        );
        let message = &history.transcripts["projects/-work-app/s1.jsonl"].messages[1];
        assert_eq!(
            (message.line, message.user, message.cwd.as_str()),
            (2, false, "/work/app")
        );
    }

    #[test]
    fn reads_only_what_was_appended_and_rereads_a_rewritten_transcript() {
        let config = config();
        let path = config.path().join("projects/-work-app/s1.jsonl");
        fs::write(&path, prompt("s1", "first prompt", "2026-11-01T10:00:00Z")).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let mut history = History::open_in(config.path(), Some(cache.path().into()));
        history.refresh().unwrap();
        // A line still being written is left for the next refresh.
        let second = reply("s1", "second reply", "2026-11-01T10:00:05Z");
        let (head, tail) = second.split_at(20);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(head.as_bytes()).unwrap();
        let refresh = history.refresh().unwrap();
        assert_eq!((refresh.read, refresh.built), (1, false));
        assert_eq!(texts(&history), ["first prompt"]);
        file.write_all(tail.as_bytes()).unwrap();
        history.refresh().unwrap();
        assert_eq!(texts(&history), ["first prompt", "second reply"]);
        assert_eq!(
            history.transcripts["projects/-work-app/s1.jsonl"].messages[1].line,
            2
        );
        // Unchanged: nothing is read.
        assert_eq!(history.refresh().unwrap().read, 0);
        // A saved index is used by the next process, which reads nothing new.
        let mut reopened = History::open_in(config.path(), Some(cache.path().into()));
        let refresh = reopened.refresh().unwrap();
        assert_eq!((refresh.read, refresh.built), (0, false));
        assert_eq!(texts(&reopened), ["first prompt", "second reply"]);
        // A shorter transcript was rewritten: it is read again from the start.
        fs::write(&path, prompt("s1", "rewritten", "2026-11-02T10:00:00Z")).unwrap();
        reopened.refresh().unwrap();
        assert_eq!(texts(&reopened), ["rewritten"]);
        fs::remove_file(&path).unwrap();
        reopened.refresh().unwrap();
        assert!(texts(&reopened).is_empty());
    }

    #[test]
    fn keyword_answer_names_the_transcript_line_and_prefers_newer_ties() {
        let config = config();
        fs::write(
            config.path().join("projects/-work-app/s1.jsonl"),
            [
                prompt("s1", "deploy the billing service", "2026-11-01T10:00:00Z"),
                reply(
                    "s1",
                    "Unrelated answer about fonts.",
                    "2026-11-01T10:00:05Z",
                ),
            ]
            .concat(),
        )
        .unwrap();
        fs::write(
            config.path().join("projects/-work-app/s2.jsonl"),
            prompt("s2", "deploy the billing service", "2026-11-03T10:00:00Z"),
        )
        .unwrap();
        let mut history = History::open_in(config.path(), None);
        let prepared = history.prepare("how did we deploy billing?", None).unwrap();
        let options = Options {
            api_key: None,
            no_jev: true,
            timeout: Duration::from_secs(1),
        };
        let text = prepared
            .answer("how did we deploy billing?", &options)
            .unwrap();
        assert!(text.starts_with(&format!(
            "History of {}: 3 prompts and replies in 2 sessions, indexed now.\nKeyword order (--no-jev).\n",
            config.path().display()
        )), "{text}");
        let s2 = text.find("s2.jsonl:1").unwrap();
        let s1 = text.find("s1.jsonl:1").unwrap();
        assert!(s2 < s1, "{text}");
        assert!(text.contains("2026-11-03 10:00 UTC · you · /work/app (main) · session s2"));
        assert!(!text.contains("fonts"), "{text}");
        let none = history.prepare("kubernetes", None).unwrap();
        assert!(
            none.answer("kubernetes", &options)
                .unwrap()
                .contains("try other words")
        );
    }

    #[test]
    fn shows_one_message_per_session_unless_one_session_is_searched() {
        let config = config();
        // The asking session repeats the question's words most and newest.
        let busy: String = (0..12)
            .map(|i| {
                prompt(
                    "busy",
                    "deploy billing",
                    &format!("2026-11-05T10:00:{i:02}Z"),
                )
            })
            .collect();
        fs::write(config.path().join("projects/-work-app/busy.jsonl"), busy).unwrap();
        for (session, day) in [("a", "01"), ("b", "02"), ("c", "03")] {
            let transcript: String = (0..3)
                .map(|i| {
                    reply(
                        session,
                        "deploy billing",
                        &format!("2026-11-{day}T10:00:0{i}Z"),
                    )
                })
                .collect();
            fs::write(
                config
                    .path()
                    .join(format!("projects/-work-app/{session}.jsonl")),
                transcript,
            )
            .unwrap();
        }
        let options = Options {
            api_key: None,
            no_jev: true,
            timeout: Duration::from_secs(1),
        };
        let mut history = History::open_in(config.path(), None);
        let sessions = |text: &str| -> Vec<String> {
            text.lines()
                .filter_map(|line| line.split(" · session ").nth(1))
                .map(str::to_owned)
                .collect()
        };
        let text = history
            .prepare("deploy billing", None)
            .unwrap()
            .answer("deploy billing", &options)
            .unwrap();
        assert_eq!(sessions(&text), ["busy", "c", "b", "a"], "{text}");
        let text = history
            .prepare("deploy billing", Some("busy"))
            .unwrap()
            .answer("deploy billing", &options)
            .unwrap();
        assert!(text.contains("Session busy only."), "{text}");
        assert_eq!(sessions(&text), ["busy"; 10], "{text}");
        let error = history
            .prepare("deploy billing", Some("gone"))
            .err()
            .unwrap();
        assert!(error.to_string().contains("No session gone"), "{error}");
    }

    #[test]
    fn config_directory_needs_session_history() {
        let config = config();
        assert_eq!(
            config_directory(&config.path().to_string_lossy()).unwrap(),
            config.path().canonicalize().unwrap()
        );
        assert!(config_directory("").is_err());
        assert!(config_directory("relative/config").is_err());
        let empty = tempfile::tempdir().unwrap();
        let error = config_directory(&empty.path().to_string_lossy()).unwrap_err();
        assert!(
            error.to_string().contains("no projects/ directory"),
            "{error}"
        );
    }

    #[test]
    fn snippet_starts_near_the_first_question_word() {
        let text = format!("{}needle and more{}", "a".repeat(1000), "b".repeat(1000));
        let shown = snippet(&text, &["needl".into()], 100);
        assert!(shown.starts_with('…') && shown.ends_with('…'));
        assert!(shown.contains("needle"));
        assert_eq!(snippet("short", &["x".into()], 100), "short");
    }
}
