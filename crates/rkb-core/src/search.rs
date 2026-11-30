use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use jiff::civil::Date;
use regex::Regex;
use serde_norway::Value;

use crate::conditions::{Facts, Verdict, evaluate};
use crate::config::Extra;
use crate::error::{Error, Result};
use crate::kb::{FileKind, Snapshot, classify};
use crate::lesson::{Lesson, LessonType, Status};
use crate::matching::Place;
use crate::text::{each_token, edit_distance, is_version, summary, tokens};
use crate::tier::Tier;

pub const RANKED_BY: &str = "bm25";

const K1: f64 = 1.2;
const B: f64 = 0.75;
const EXPANDED_WEIGHT: f64 = 0.5;
/// Parts of a query token whose whole form is known, such as `use` in `H5_USE_18_API`.
const PART_WEIGHT: f64 = 0.5;
/// An expired lesson ranks below an equal live one; it acts as stale, and stale never outranks live.
const EXPIRED_FACTOR: f64 = 0.9;
/// Results below this share of the best score are noise from common words and are dropped.
const MIN_RELATIVE_SCORE: f64 = 0.3;
/// An `elsewhere` lesson must rank this high in the query over every folder, and at most this many
/// are listed.
const ELSEWHERE_TOP: usize = 5;
const ELSEWHERE_MAX: usize = 2;

#[derive(Debug, Clone)]
pub enum Mode {
    Ranked(String),
    Literal(String),
    Regex(String),
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Search every folder and show results with `applies: no`.
    pub all: bool,
    /// Show superseded and archived lessons too.
    pub every_status: bool,
    pub limit: usize,
    /// Whether approved `Probe` scripts of the top results may run, or only their cached results count.
    pub probes: ProbeMode,
    /// Show only lessons of this tier; `None` keeps the status behavior.
    pub tier: Option<Tier>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProbeMode {
    #[default]
    Off,
    /// Use cached probe results only, as hooks do.
    Cached,
    /// Run approved probes that have no fresh cached result, within `probe.budget_s`.
    Run,
}

pub const PROBE_TOP: usize = 10;
pub const DEFAULT_PROBE_BUDGET_S: i64 = 5;

/// Probe results by lesson id for `lessons`, from the cache and, with `ProbeMode::Run`, by running them in parallel.
fn probe_results(root: &Path, place: &Place, lessons: &[&Lesson], mode: ProbeMode) -> HashMap<String, crate::script::Result> {
    use crate::script::{self, Kind};
    let mut out = HashMap::new();
    if mode == ProbeMode::Off {
        return out;
    }
    let system = crate::approval::system_key(place);
    let config_dir = crate::paths::config_dir();
    let ttl = crate::facts::ttl(root);
    let mut to_run = vec![];
    for l in lessons {
        let Some(text) = script::of(l, Kind::Probe) else { continue };
        let sha = script::hash(&text);
        if !crate::approval::is_approved(&config_dir, &sha, &system) {
            continue;
        }
        let key = crate::facts::cache_key(&sha, &system);
        match crate::facts::get(&key, ttl) {
            Some(Some(v)) if v == "pass" => {
                out.insert(l.frontmatter.id.clone(), script::Result::Pass);
            }
            Some(Some(v)) if v == "fail" => {
                out.insert(l.frontmatter.id.clone(), script::Result::Fail);
            }
            Some(_) => {}
            None if mode == ProbeMode::Run => to_run.push((l, text, key)),
            None => {}
        }
    }
    if to_run.is_empty() {
        return out;
    }
    let kb: crate::config::KbConfig =
        std::fs::read_to_string(root.join("kb.toml")).ok().and_then(|t| crate::config::parse(&t).ok()).unwrap_or_default();
    let budget = kb.probe.as_ref().and_then(|t| t.get("budget_s")).and_then(|v| v.as_integer()).unwrap_or(DEFAULT_PROBE_BUDGET_S);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(budget.max(1) as u64);
    let state = crate::paths::state_dir();
    let ran: Vec<(String, script::Run)> = std::thread::scope(|s| {
        let handles: Vec<_> = to_run
            .iter()
            .map(|(l, text, key)| {
                let state = &state;
                s.spawn(move || {
                    let project_root = l
                        .path
                        .strip_prefix("projects/")
                        .and_then(|p| p.split('/').next())
                        .and_then(|p| crate::matching::checkouts(state, p).into_iter().find(|c| c.is_dir()));
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    let run = script::run(text, project_root.as_deref(), left);
                    // A run cut off by the budget says nothing about the lesson, so it is not cached.
                    if run.code.is_some() {
                        let value = match run.result {
                            script::Result::Pass => Some("pass"),
                            script::Result::Fail => Some("fail"),
                            script::Result::Unknown => None,
                        };
                        crate::facts::put(key, value);
                    }
                    (l.frontmatter.id.clone(), run)
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    for (id, run) in ran {
        if run.result != script::Result::Unknown {
            out.insert(id, run.result);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// `id` for a main lesson, `<name>:<id>` for one of an extra knowledge base.
    pub id: String,
    /// The extra knowledge base the lesson came from; `None` for the main one.
    pub kb: Option<String>,
    /// The root of the knowledge base the lesson file lives in.
    pub root: PathBuf,
    pub kind: LessonType,
    pub title: String,
    pub path: String,
    pub status: Status,
    pub applies: Verdict,
    pub summary: String,
    pub score: f64,
    /// For literal and regex search: the first matching line and its number.
    pub line: Option<(usize, String)>,
    /// How well the lesson fits the query, when a rerank model scored it.
    pub relevance: Option<f32>,
    /// The `verified` date (`YYYY-MM-DD`) and how (`ran`, `read`, `told` or `checked`).
    pub verified: String,
    pub verified_how: String,
    /// The `expires` day that has passed, when search marks this lesson as expired; `None` otherwise.
    pub expired: Option<Date>,
    /// The lesson's tier from its use counts: `candidate`, `proven` or `archive`.
    pub tier: Tier,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Results {
    pub hits: Vec<Hit>,
    /// Up to 2 lessons of another project's folder that rank high for the query. They are shown apart,
    /// because a lesson of another project may be the same claim here.
    pub elsewhere: Vec<Hit>,
    /// Results hidden because `applies` is `no`, and the keys that said `no`.
    pub hidden: usize,
    pub hidden_by: BTreeMap<String, usize>,
}

/// The folders searched from `place`, or `None` for every folder.
fn scope(place: &Place, all: bool) -> Option<Vec<String>> {
    if all {
        return None;
    }
    let mut out = vec!["general/".to_string()];
    if let Some(p) = &place.project {
        out.push(format!("projects/{}/", p.name));
    }
    if let Some(s) = &place.system {
        out.push(format!("systems/{}/", s.name));
    }
    Some(out)
}

fn boost(path: &str, place: &Place) -> f64 {
    if place.project.as_ref().is_some_and(|p| path.starts_with(&format!("projects/{}/", p.name))) {
        1.3
    } else if place.system.as_ref().is_some_and(|s| path.starts_with(&format!("systems/{}/", s.name))) {
        1.15
    } else {
        1.0
    }
}

/// Title and H2 headings by their line prefix. Faster than a full `body::scan`, which also finds links;
/// a `#` line inside a code block can slip in, which only nudges ranking.
fn title_and_headings(l: &Lesson) -> (String, String) {
    let mut title = None;
    let mut headings = String::new();
    for line in l.body.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            headings.push_str(h);
            headings.push(' ');
        } else if let Some(t) = line.strip_prefix("# ").filter(|_| title.is_none()) {
            title = Some(t.trim().to_string());
        }
    }
    (title.unwrap_or_else(|| l.path.clone()), headings)
}

fn title(l: &Lesson) -> String {
    title_and_headings(l).0
}

fn hit(l: &Lesson, kb: Option<&str>, root: &Path, score: f64, line: Option<(usize, String)>) -> Hit {
    let fm = &l.frontmatter;
    Hit {
        id: qualified(kb, &fm.id),
        kb: kb.map(String::from),
        root: root.to_path_buf(),
        kind: fm.kind,
        title: title(l),
        path: l.path.clone(),
        status: fm.status,
        applies: Verdict::Unknown,
        summary: summary(fm.kind, &l.body).unwrap_or_default(),
        score,
        line,
        relevance: None,
        verified: fm.verified.to_string(),
        verified_how: serde_json::to_value(fm.verified_how).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
        // Filled in `search_with` for the lessons whose `expires` day has passed.
        expired: None,
        // Filled from the use counts in `search`; the other callers do not use the tier.
        tier: Tier::Candidate,
    }
}

/// The id of a lesson as it leaves rkb: `<name>:<id>` for an extra knowledge base, the id alone
/// otherwise. Every printer and log reads this, so they cannot disagree.
pub fn qualified(kb: Option<&str>, id: &str) -> String {
    match kb {
        Some(name) => format!("{name}:{id}"),
        None => id.to_string(),
    }
}

/// The text a reranker reads for each hit: the title, the type's first section, `Cause`, and `Fix` or `Steps`.
/// Only these, so a long lesson does not cost more to score.
pub fn rerank_items(_root: &Path, hits: &[Hit]) -> Vec<String> {
    hits.iter()
        .map(|h| {
            let body = std::fs::read_to_string(h.root.join(&h.path))
                .ok()
                .and_then(|t| crate::lesson::split(&t).ok().map(|(_, b, _)| b.to_string()))
                .unwrap_or_default();
            let mut out = format!("# {}\n", h.title);
            for heading in [crate::text::lead_heading(h.kind), "Cause", "Fix", "Steps"] {
                if let Some(text) = crate::body::section_text(&body, heading) {
                    out.push_str(&format!("\n## {heading}\n{}\n", text.trim()));
                }
            }
            out
        })
        .collect()
}

/// The example queries of each hit's lesson, in the hits' order.
pub fn rerank_queries(_root: &Path, hits: &[Hit]) -> Vec<Vec<String>> {
    hits.iter()
        .map(|h| {
            let text = std::fs::read_to_string(h.root.join(&h.path)).unwrap_or_default();
            crate::lesson::parse(&h.path, &text).map(|l| l.frontmatter.queries).unwrap_or_default()
        })
        .collect()
}

/// The rerank text and example queries of every active lesson, for filling a model's cache ahead of searches.
pub fn current_rerank_items(root: &Path) -> Result<(Vec<String>, Vec<Vec<String>>)> {
    let (lessons, _) = Snapshot::from_dir(root)?.lessons();
    let hits: Vec<Hit> = lessons.iter().filter(|l| l.frontmatter.status.is_current()).map(|l| hit(l, None, root, 0.0, None)).collect();
    Ok((rerank_items(root, &hits), rerank_queries(root, &hits)))
}

/// Gives the first `scores.len()` hits their relevance and sorts the rated ones among their own
/// places, highest first by `order` (a sort key per hit) when a backend gave one, else by relevance.
/// A hit the model did not rate keeps its BM25 place and has no relevance.
pub fn apply_relevance(hits: &mut [Hit], scores: &[Option<f32>], order: Option<&[f32]>) {
    let n = scores.len().min(hits.len());
    for (h, s) in hits.iter_mut().zip(scores) {
        h.relevance = *s;
    }
    let key = |i: usize, h: &Hit| order.and_then(|o| o.get(i).copied()).or(h.relevance).unwrap_or(0.0);
    let places: Vec<usize> = (0..n).filter(|&i| hits[i].relevance.is_some()).collect();
    let mut rated: Vec<(f32, Hit)> = places.iter().map(|&i| (key(i, &hits[i]), hits[i].clone())).collect();
    rated.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (i, (_, h)) in places.into_iter().zip(rated) {
        hits[i] = h;
    }
}

fn when_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Sequence(items) => items.iter().map(when_text).collect::<Vec<_>>().join(" "),
        other => serde_norway::to_string(other).unwrap_or_default(),
    }
}

/// The weighted text fields of a lesson: title, tags, `when`, headings, body.
fn fields<'a>(l: &'a Lesson, title: &str) -> [(f64, std::borrow::Cow<'a, str>); 5] {
    let (_, headings) = title_and_headings(l);
    let when: String =
        l.frontmatter.when.iter().map(|(k, v)| format!("{} {}", k.as_str().unwrap_or(""), when_text(v))).collect::<Vec<_>>().join(" ");
    [
        (3.0, title.to_string().into()),
        (2.5, l.frontmatter.tags.join(" ").into()),
        (1.5, when.into()),
        (1.5, headings.into()),
        (1.0, l.body.as_str().into()),
    ]
}

/// Weighted counts of `terms` in one lesson, and its length in tokens.
struct Counts {
    tf: Vec<f64>,
    len: f64,
}

fn count(l: &Lesson, title: &str, terms: &HashMap<String, usize>) -> Counts {
    let mut tf = vec![0.0; terms.len()];
    let mut len = 0.0;
    for (w, text) in fields(l, title) {
        each_token(&text, &mut |t| {
            len += 1.0;
            if let Some(&i) = terms.get(t) {
                tf[i] += w;
            }
        });
    }
    Counts { tf, len }
}

/// Runs `f` over `items` on all cores, keeping the order.
pub(crate) fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(items.len().max(1));
    let chunk = items.len().div_ceil(threads).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = items.chunks(chunk).map(|c| s.spawn(|| c.iter().map(&f).collect::<Vec<R>>())).collect();
        handles.into_iter().flat_map(|h| h.join().expect("search thread")).collect()
    })
}

/// Query pieces: each whitespace-separated token as its whole term and its parts.
fn pieces(query: &str) -> Vec<Vec<String>> {
    query.split_whitespace().map(tokens).filter(|t| !t.is_empty()).collect()
}

/// BM25 scores, times the place boost and each lesson's usage factor (0.9–1.1). An expired lesson
/// also takes `EXPIRED_FACTOR`, so it ranks below an equal live one.
/// `ids` are the lessons' ids as rkb shows them (`<name>:<id>` for an extra), the keys of `usage`.
fn rank(
    lessons: &[&Lesson],
    ids: &[String],
    place: &Place,
    query: &str,
    usage: &std::collections::BTreeMap<String, crate::usage::Counts>,
    today: Date,
) -> Vec<(usize, f64)> {
    let titles: Vec<String> = lessons.iter().map(|l| title(l)).collect();
    let pieces = pieces(query);
    let mut index: HashMap<String, usize> = HashMap::new();
    for t in pieces.iter().flatten() {
        let n = index.len();
        index.entry(t.clone()).or_insert(n);
    }
    let pairs: Vec<(&&Lesson, &String)> = lessons.iter().zip(&titles).collect();
    let mut counts: Vec<Counts> = parallel(&pairs, |(l, t)| count(l, t, &index));
    let df = |counts: &[Counts], i: usize| counts.iter().filter(|c| c.tf[i] > 0.0).count();

    // Weights: 1 for a whole term, lower for parts of a known whole and for typo expansions.
    let mut weights: Vec<(usize, f64)> = vec![];
    let mut missing = vec![];
    for piece in &pieces {
        let whole_known = df(&counts, index[&piece[0]]) > 0;
        for (j, t) in piece.iter().enumerate() {
            let i = index[t];
            if weights.iter().any(|(k, _)| *k == i) {
                continue;
            }
            if df(&counts, i) > 0 || is_version(t) {
                weights.push((i, if j > 0 && whole_known { PART_WEIGHT } else { 1.0 }));
            } else {
                missing.push(t.clone());
            }
        }
    }
    if !missing.is_empty() {
        let vocab: HashSet<String> = parallel(&pairs, |(l, t)| {
            let mut v = HashSet::new();
            for (_, text) in fields(l, t) {
                each_token(&text, &mut |x| {
                    if !v.contains(x) {
                        v.insert(x.to_string());
                    }
                });
            }
            v
        })
        .into_iter()
        .flatten()
        .collect();
        let mut added = vec![];
        for t in missing {
            let max = match t.chars().count() {
                0..=3 => continue,
                4..=7 => 1,
                _ => 2,
            };
            let mut close: Vec<(usize, &String)> = vocab.iter().map(|v| (edit_distance(&t, v), v)).filter(|(d, _)| *d <= max).collect();
            close.sort();
            // Two typos can expand to the same word; each counted term must appear once.
            for (_, v) in close.into_iter().take(3) {
                if !index.contains_key(v) && !added.contains(v) {
                    added.push(v.clone());
                }
            }
        }
        if !added.is_empty() {
            let extra: HashMap<String, usize> = added.iter().enumerate().map(|(i, t)| (t.clone(), i)).collect();
            let more = parallel(&pairs, |(l, t)| count(l, t, &extra));
            let base = index.len();
            for (c, m) in counts.iter_mut().zip(more) {
                c.tf.extend(m.tf);
            }
            for (i, _) in added.iter().enumerate() {
                weights.push((base + i, EXPANDED_WEIGHT));
            }
        }
    }

    let n = counts.len() as f64;
    let avg = (counts.iter().map(|c| c.len).sum::<f64>() / n.max(1.0)).max(1.0);
    let dfs: Vec<f64> = weights.iter().map(|(i, _)| df(&counts, *i) as f64).collect();
    let mut scored: Vec<(usize, f64)> = counts
        .iter()
        .enumerate()
        .filter_map(|(d, c)| {
            let s: f64 = weights
                .iter()
                .zip(&dfs)
                .filter(|((i, _), _)| c.tf[*i] > 0.0)
                .map(|((i, w), dfv)| {
                    let tf = c.tf[*i];
                    let idf = (1.0 + (n - dfv + 0.5) / (dfv + 0.5)).ln();
                    w * idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * c.len / avg))
                })
                .sum();
            let used = usage.get(&ids[d]).map_or(1.0, crate::usage::Counts::factor);
            let expired = lessons[d].expired(today);
            (s > 0.0).then(|| (d, s * boost(&lessons[d].path, place) * used * if expired { EXPIRED_FACTOR } else { 1.0 }))
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| titles[a.0].cmp(&titles[b.0])));
    let best = scored.first().map_or(0.0, |s| s.1);
    scored.retain(|s| s.1 >= best * MIN_RELATIVE_SCORE);
    scored
}

fn scope_order(path: &str, place: &Place) -> u8 {
    match boost(path, place) {
        b if b > 1.2 => 0,
        b if b > 1.0 => 1,
        _ => 2,
    }
}

/// A lesson read from one knowledge base, with the root it lives in.
struct Loaded {
    lesson: Lesson,
    text: String,
    kb: Option<String>,
    root: PathBuf,
}

fn sources<'a>(root: &'a Path, extras: &'a [Extra]) -> Vec<(Option<String>, &'a Path)> {
    let mut out: Vec<(Option<String>, &Path)> = vec![(None, root)];
    out.extend(extras.iter().map(|e| (Some(e.name.clone()), e.path.as_path())));
    out
}

/// Reads every lesson file that `keep` accepts, in parallel. A file that does not parse is skipped.
fn read(sources: &[(Option<String>, &Path)], keep: &dyn Fn(&str) -> bool) -> Result<Vec<Loaded>> {
    let mut loaded: Vec<Loaded> = vec![];
    for (kb, src) in sources {
        let paths: Vec<String> = crate::kb::paths(src)?.into_iter().filter(|p| classify(p) == FileKind::Lesson && keep(p)).collect();
        let texts: Vec<(&String, String)> =
            paths.iter().filter_map(|p| std::fs::read_to_string(src.join(p)).ok().map(|t| (p, t))).collect();
        let parsed: Vec<(Lesson, String)> =
            parallel(&texts, |(p, text)| crate::lesson::parse(p, text).ok().map(|l| (l, text.clone()))).into_iter().flatten().collect();
        for (lesson, text) in parsed {
            loaded.push(Loaded { lesson, text, kb: kb.clone(), root: src.to_path_buf() });
        }
    }
    Ok(loaded)
}

/// Runs a search from `place` with `facts` for the `when` conditions, over the main knowledge base only.
pub fn search(root: &Path, place: &Place, facts: &Facts, mode: &Mode, opts: &Options) -> Result<Results> {
    search_with(root, &[], place, facts, mode, opts)
}

/// Runs one search over the main knowledge base and every extra one, ranked in one BM25 corpus so
/// the scores compare. An extra lesson keeps the root of its own knowledge base and carries its
/// `<name>:` id.
pub fn search_with(root: &Path, extras: &[Extra], place: &Place, facts: &Facts, mode: &Mode, opts: &Options) -> Result<Results> {
    let folders = scope(place, opts.all);
    let in_scope = |p: &str| folders.as_ref().is_none_or(|f| f.iter().any(|x| p.starts_with(x.as_str())));
    let loaded = read(&sources(root, extras), &in_scope)?;
    let current: Vec<usize> = (0..loaded.len()).collect();
    let ordered = order(root, &loaded, &current, place, mode, opts)?;
    finish(root, &loaded, ordered, place, facts, opts)
}

/// `search_with` that also reads the folders of other projects, in the same pass, and fills
/// `Results::elsewhere` from the one ranking they share with the hits.
#[allow(clippy::too_many_arguments)]
pub fn search_apart(root: &Path, extras: &[Extra], place: &Place, facts: &Facts, mode: &Mode, opts: &Options) -> Result<Results> {
    let folders = scope(place, opts.all);
    let in_scope = |p: &str| folders.as_ref().is_none_or(|f| f.iter().any(|x| p.starts_with(x.as_str())));
    let loaded = read(&sources(root, extras), &|_| true)?;
    // The hits are ranked over the scoped lessons alone, as `search_with` ranks them: over every folder,
    // a strong lesson of another project would change the corpus and cut weaker hits below the relative score.
    let scoped: Vec<usize> = (0..loaded.len()).filter(|&i| in_scope(&loaded[i].lesson.path)).collect();
    let hits = order(root, &loaded, &scoped, place, mode, opts)?;
    let all: Vec<usize> = (0..loaded.len()).collect();
    let elsewhere = apart(&order(root, &loaded, &all, place, mode, opts)?, &loaded, place, facts);
    let mut out = finish(root, &loaded, hits, place, facts, opts)?;
    out.elsewhere = elsewhere;
    Ok(out)
}

/// The lessons at `current` ranked, or matched line by line, by `mode`.
fn order(root: &Path, loaded: &[Loaded], current: &[usize], place: &Place, mode: &Mode, opts: &Options) -> Result<Vec<Hit>> {
    let current: Vec<usize> =
        current.iter().copied().filter(|&i| opts.every_status || loaded[i].lesson.frontmatter.status.is_current()).collect();
    let lessons: Vec<&Lesson> = current.iter().map(|&i| &loaded[i].lesson).collect();
    let ids: Vec<String> = current.iter().map(|&i| qualified(loaded[i].kb.as_deref(), &loaded[i].lesson.frontmatter.id)).collect();
    let counts = crate::usage::counts(root);
    Ok(match mode {
        Mode::Ranked(q) => rank(&lessons, &ids, place, q, &counts, crate::lesson::today_utc())
            .into_iter()
            .map(|(i, s)| {
                let d = &loaded[current[i]];
                hit(&d.lesson, d.kb.as_deref(), &d.root, s, None)
            })
            .collect(),
        Mode::Literal(_) | Mode::Regex(_) => {
            let re = match mode {
                Mode::Literal(t) => Regex::new(&regex::escape(t)),
                Mode::Regex(p) => Regex::new(p),
                Mode::Ranked(_) => unreachable!(),
            }
            .map_err(|e| Error::BadPattern(e.to_string()))?;
            let mut found: Vec<Hit> = current
                .iter()
                .filter_map(|&i| {
                    let d = &loaded[i];
                    let (n, line) = d.text.lines().enumerate().find(|(_, line)| re.is_match(line))?;
                    Some(hit(&d.lesson, d.kb.as_deref(), &d.root, 1.0, Some((n + 1, line.trim().to_string()))))
                })
                .collect();
            found.sort_by(|a, b| scope_order(&a.path, place).cmp(&scope_order(&b.path, place)).then(a.title.cmp(&b.title)));
            found
        }
    })
}

/// Gives every hit of `ordered` what applies here and its tier, runs the probes of the top ones and
/// keeps the first `opts.limit` that apply.
fn finish(root: &Path, loaded: &[Loaded], ordered: Vec<Hit>, place: &Place, facts: &Facts, opts: &Options) -> Result<Results> {
    let counts = crate::usage::counts(root);
    let today = crate::lesson::today_utc();
    let by_id: HashMap<String, &Loaded> = loaded.iter().map(|d| (qualified(d.kb.as_deref(), &d.lesson.frontmatter.id), d)).collect();

    let evaluated: Vec<(Hit, crate::conditions::Applies)> = ordered
        .into_iter()
        .map(|mut h| {
            let d = by_id[&h.id];
            // An expired lesson acts as stale: the hooks that push only an active lesson skip it,
            // and search shows why. The tier then follows the status it acts as.
            if d.lesson.expired(today) && h.status == Status::Active {
                h.status = Status::Stale;
                h.expired = d.lesson.frontmatter.expires;
            }
            h.tier = crate::tier::of(h.status, counts.get(&h.id));
            let a = evaluate(&d.lesson.frontmatter.when, facts);
            (h, a)
        })
        .collect();
    // Only main lessons probe: `rkb approve` refuses an extra id, and the result map keys bare ids.
    let top: Vec<&Lesson> = evaluated
        .iter()
        .filter(|(h, a)| a.result != Verdict::No && h.kb.is_none())
        .take(PROBE_TOP)
        .map(|(h, _)| &by_id[&h.id].lesson)
        .collect();
    let probes = probe_results(root, place, &top, opts.probes);

    let mut out = Results::default();
    for (mut h, applies) in evaluated {
        if out.hits.len() >= opts.limit {
            break;
        }
        if opts.tier.is_some_and(|t| t != h.tier) {
            continue;
        }
        let mut no_keys: Vec<String> = applies.keys.iter().filter(|k| k.result == Verdict::No).map(|k| k.key.clone()).collect();
        h.applies = match probes.get(&h.id) {
            Some(crate::script::Result::Pass) => Verdict::Yes,
            Some(crate::script::Result::Fail) => {
                no_keys = vec!["probe".to_string()];
                Verdict::No
            }
            _ => applies.result,
        };
        if h.applies == Verdict::No && !opts.all {
            out.hidden += 1;
            for k in no_keys {
                *out.hidden_by.entry(k).or_default() += 1;
            }
            continue;
        }
        out.hits.push(h);
    }
    Ok(out)
}

/// Up to `ELSEWHERE_MAX` lessons of another project folder that rank in the top `ELSEWHERE_TOP` of
/// `query` over every folder, apart from the scoped search and never pushed by a hook. A lesson in
/// another project may be the same claim here, and finding it is the first step of widening it.
fn apart(ordered: &[Hit], loaded: &[Loaded], place: &Place, facts: &Facts) -> Vec<Hit> {
    // Widening needs a second project, and a lesson of an extra knowledge base is never widened.
    if place.project.is_none() {
        return vec![];
    }
    let scoped = scope(place, false).unwrap_or_default();
    let inside = |p: &str| scoped.iter().any(|f| p.starts_with(f.as_str()));
    let by_id: HashMap<&str, &Loaded> = loaded.iter().map(|d| (d.lesson.frontmatter.id.as_str(), d)).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = vec![];
    for h in ordered.iter().take(ELSEWHERE_TOP) {
        if inside(&h.path) || !h.path.starts_with("projects/") || h.id.contains(':') || !seen.insert(h.id.clone()) {
            continue;
        }
        let mut h = h.clone();
        if let Some(d) = by_id.get(h.id.as_str()) {
            h.applies = evaluate(&d.lesson.frontmatter.when, facts).result;
        }
        out.push(h);
        if out.len() == ELSEWHERE_MAX {
            break;
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub id: String,
    pub kind: LessonType,
    pub title: String,
    pub path: String,
    pub score: f64,
}

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// How well `query` names `candidate`: 0 for no match, higher is better.
fn name_score(query: &str, candidate: &str) -> f64 {
    let (q, c) = (query.trim().to_lowercase(), candidate.to_lowercase());
    if q.is_empty() {
        return 0.0;
    }
    if c.contains(&q) {
        return 100.0 - (c.len() as f64 / 100.0).min(1.0);
    }
    let (qw, cw) = (words(&q), words(&c));
    if qw.iter().all(|w| cw.iter().any(|x| x.starts_with(w.as_str()))) {
        return 80.0;
    }
    let mut cost = 0;
    for w in &qw {
        let allowed = if w.chars().count() <= 4 { 1 } else { 2 };
        let best = cw
            .iter()
            .map(|x| {
                let prefix: String = x.chars().take(w.chars().count()).collect();
                if x.starts_with(w.as_str()) { 0 } else { edit_distance(w, x).min(edit_distance(w, &prefix)) }
            })
            .min()
            .unwrap_or(usize::MAX);
        if best > allowed {
            return 0.0;
        }
        cost += best;
    }
    60.0 - 5.0 * cost as f64
}

/// Lessons whose title, slug, path, tags or id match `query` roughly, best first. Every folder and status.
pub fn find(root: &Path, query: &str, limit: usize) -> Result<Vec<Found>> {
    let snap = Snapshot::from_dir_where(root, |p| classify(p) == FileKind::Lesson)?;
    let (lessons, _) = snap.lessons();
    let mut found: Vec<Found> = lessons
        .iter()
        .filter_map(|l| {
            let t = title(l);
            let slug = l.path.rsplit('/').next().unwrap_or("").trim_end_matches(".md").to_string();
            let mut names = vec![t.clone(), slug, l.path.clone(), l.frontmatter.id.clone()];
            names.extend(l.frontmatter.tags.iter().cloned());
            let score = names.iter().map(|n| name_score(query, n)).fold(0.0, f64::max);
            (score > 0.0).then(|| Found { id: l.frontmatter.id.clone(), kind: l.frontmatter.kind, title: t, path: l.path.clone(), score })
        })
        .collect();
    found.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.title.len().cmp(&b.title.len())));
    found.truncate(limit);
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matching::{Matched, Rule};

    fn write(root: &Path, rel: &str, id: &str, title: &str, extra: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            p,
            format!("---\nschema: 1\nid: {id}\ntype: fact\nstatus: active\n{extra}verified: 2026-09-25\nverified_how: ran\n---\n\n# {title}\n\n## Statement\n{body}\n\n## Evidence\nSeen.\n"),
        )
        .unwrap();
    }

    fn opts() -> Options {
        Options { all: false, every_status: false, limit: 10, probes: ProbeMode::Off, tier: None }
    }

    fn ids(r: &Results) -> Vec<&str> {
        r.hits.iter().map(|h| h.id.as_str()).collect()
    }

    fn place(project: Option<&str>) -> Place {
        Place { project: project.map(|p| Matched { name: p.into(), rule: Rule::Flag }), system: None, repo: None, dir: None }
    }

    #[test]
    fn usage_breaks_a_tie() {
        let kb = tempfile::tempdir().unwrap();
        let r = kb.path();
        write(r, "general/a/x.md", "0000000001", "Striping large files", "", "Words.");
        write(r, "general/a/y.md", "0000000002", "Striping large files", "", "Words.");
        let facts = Facts { values: Default::default(), ancestry: None };
        let q = Mode::Ranked("striping".into());
        let before = ids(&search(r, &place(None), &facts, &q, &opts()).unwrap()).iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let other = if before[0] == "0000000001" { "0000000002" } else { "0000000001" };
        let dir = r.join(crate::usage::DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let lines: String =
            (0..3).map(|_| serde_json::to_string(&crate::usage::now(other, "worked", None, None)).unwrap() + "\n").collect();
        std::fs::write(dir.join("m-0000.jsonl"), lines).unwrap();
        let after = search(r, &place(None), &facts, &q, &opts()).unwrap();
        assert_eq!(ids(&after)[0], other, "the lesson that worked three times ranks first");
        assert_eq!(after.hits.len(), 2, "nothing is hidden");
    }

    #[test]
    fn the_tier_shows_and_the_filter_hides_a_candidate() {
        let kb = tempfile::tempdir().unwrap();
        let r = kb.path();
        write(r, "general/a/x.md", "0000000001", "Striping large files", "", "Words.");
        write(r, "general/a/y.md", "0000000002", "Striping large files", "", "Words.");
        let dir = r.join(crate::usage::DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("m-0000.jsonl"),
            serde_json::to_string(&crate::usage::now("0000000001", "worked", None, None)).unwrap() + "\n",
        )
        .unwrap();
        let facts = Facts { values: Default::default(), ancestry: None };
        let q = Mode::Ranked("striping".into());
        let all = search(r, &place(None), &facts, &q, &opts()).unwrap();
        let tier = |id: &str| all.hits.iter().find(|h| h.id == id).unwrap().tier;
        assert_eq!(tier("0000000001"), Tier::Proven);
        assert_eq!(tier("0000000002"), Tier::Candidate);
        let proven = search(r, &place(None), &facts, &q, &Options { tier: Some(Tier::Proven), ..opts() }).unwrap();
        assert_eq!(ids(&proven), ["0000000001"], "--tier proven hides the candidate");
        let candidates = search(r, &place(None), &facts, &q, &Options { tier: Some(Tier::Candidate), ..opts() }).unwrap();
        assert_eq!(ids(&candidates), ["0000000002"]);
    }

    #[test]
    fn an_expired_lesson_acts_as_stale_in_search() {
        let kb = tempfile::tempdir().unwrap();
        let r = kb.path();
        write(r, "general/a/g.md", "0000000001", "Striping large files", "expires: 2020-01-01\n", "Words.");
        write(r, "general/a/x.md", "0000000002", "Striping large files", "", "Words.");
        write(r, "general/a/f.md", "0000000003", "Striping large files", "expires: 2099-01-01\n", "Words.");
        let facts = Facts { values: Default::default(), ancestry: None };
        let q = Mode::Ranked("striping".into());
        let res = search(r, &place(None), &facts, &q, &opts()).unwrap();
        assert_eq!(res.hits.len(), 3);
        let by = |id: &str| res.hits.iter().find(|h| h.id == id).unwrap();
        assert!(by("0000000002").status == Status::Active && by("0000000003").status == Status::Active, "a future date changes nothing");
        let expired = by("0000000001");
        assert_eq!(expired.status, Status::Stale, "a passed date acts as stale");
        assert_eq!(expired.expired, Some(jiff::civil::date(2020, 1, 1)));
        assert!(
            res.hits.iter().position(|h| h.id == "0000000002") < res.hits.iter().position(|h| h.id == "0000000001"),
            "the expired one ranks below the equal live one"
        );
    }

    #[test]
    fn the_cache_warm_up_covers_stale_lessons_but_not_archived_ones() {
        let kb = tempfile::tempdir().unwrap();
        let r = kb.path();
        write(r, "general/a/a.md", "0000000001", "Active note", "", "Words.");
        write(r, "general/a/s.md", "0000000002", "Stale note", "", "Words.");
        write(r, "general/a/o.md", "0000000003", "Archived note", "", "Words.");
        for (f, from, to) in [("s", "active", "stale"), ("o", "active", "archived")] {
            let p = r.join(format!("general/a/{f}.md"));
            let text = std::fs::read_to_string(&p).unwrap().replace(&format!("status: {from}"), &format!("status: {to}"));
            std::fs::write(&p, text).unwrap();
        }
        let (items, _) = current_rerank_items(r).unwrap();
        assert!(items.iter().any(|i| i.contains("Active note")) && items.iter().any(|i| i.contains("Stale note")));
        assert!(!items.iter().any(|i| i.contains("Archived note")));
    }

    #[test]
    fn ranking_scope_status_and_applies() {
        let kb = tempfile::tempdir().unwrap();
        let r = kb.path();
        write(r, "general/a/t.md", "0000000001", "Striping large files", "", "Some words.");
        write(r, "general/a/b.md", "0000000002", "Unrelated title", "", "One mention of striping here.");
        write(r, "projects/p/a/c.md", "0000000003", "Striping in the project", "", "Words.");
        write(r, "projects/other/a/d.md", "0000000004", "Striping elsewhere", "", "Words.");
        write(r, "general/a/e.md", "0000000005", "Old striping note", "", "Words.");
        let old = std::fs::read_to_string(r.join("general/a/e.md")).unwrap().replace("status: active", "status: archived");
        std::fs::write(r.join("general/a/e.md"), old + "\n## Why archived\nGone.\n").unwrap();
        write(r, "general/a/f.md", "0000000006", "Striping for old hdf5", "when:\n  hdf5: \":1.12\"\n", "Words.");

        let facts = Facts { values: [("hdf5".to_string(), "1.14.3".to_string())].into(), ancestry: None };
        let q = Mode::Ranked("striping".into());
        let res = search(r, &place(Some("p")), &facts, &q, &opts()).unwrap();
        assert_eq!(ids(&res)[0], "0000000003", "project first: {:?}", ids(&res));
        assert!(ids(&res).iter().position(|i| *i == "0000000001") < ids(&res).iter().position(|i| *i == "0000000002"));
        assert!(!ids(&res).contains(&"0000000004") && !ids(&res).contains(&"0000000005"));
        assert_eq!((res.hidden, res.hidden_by.get("hdf5").copied()), (1, Some(1)));

        let all = search(r, &place(Some("p")), &facts, &q, &Options { all: true, ..opts() }).unwrap();
        assert!(ids(&all).contains(&"0000000004") && ids(&all).contains(&"0000000006"));
        let every = search(r, &place(Some("p")), &facts, &q, &Options { every_status: true, ..opts() }).unwrap();
        assert!(ids(&every).contains(&"0000000005"));

        let typo = search(r, &place(None), &facts, &Mode::Ranked("stripng".into()), &opts()).unwrap();
        assert!(ids(&typo).contains(&"0000000001"));
        // Two typos of one word, and a typo of a word the query already has, used to count a term twice.
        let twice = search(r, &place(None), &facts, &Mode::Ranked("stripng strping striping".into()), &opts()).unwrap();
        assert!(ids(&twice).contains(&"0000000001"));
        assert!(search(r, &place(None), &facts, &Mode::Ranked("1.13".into()), &opts()).unwrap().hits.is_empty());
    }

    #[test]
    fn literal_regex_and_find() {
        let kb = tempfile::tempdir().unwrap();
        let r = kb.path();
        write(
            r,
            "general/cmake/a.md",
            "0000000001",
            "CMake cannot find HDF5 unless HDF5_ROOT is set",
            "",
            "Configure says Could NOT find HDF5 (missing: HDF5_LIBRARIES).",
        );
        write(r, "general/git/b.md", "0000000002", "Shallow clones break git describe", "tags:\n  - git\n", "No names found.");
        let f = Facts::default();
        let lit = search(r, &place(None), &f, &Mode::Literal("Could NOT find HDF5 (".into()), &opts()).unwrap();
        assert_eq!(ids(&lit), ["0000000001"]);
        assert!(lit.hits[0].line.as_ref().unwrap().1.contains("Could NOT find HDF5"));
        let re = search(r, &place(None), &f, &Mode::Regex(r"HDF5_\w+".into()), &opts()).unwrap();
        assert_eq!(ids(&re), ["0000000001"]);
        assert!(matches!(search(r, &place(None), &f, &Mode::Regex("(".into()), &opts()), Err(Error::BadPattern(_))));

        assert_eq!(find(r, "hdf5 rot", 10).unwrap()[0].id, "0000000001");
        assert_eq!(find(r, "shallwo clone", 10).unwrap()[0].id, "0000000002");
        assert_eq!(find(r, "0000000002", 10).unwrap()[0].id, "0000000002");
        assert!(find(r, "zzzz qqqq", 10).unwrap().is_empty());
    }

    #[test]
    fn unrated_hits_keep_their_place() {
        let h = |id: &str| Hit {
            id: id.into(),
            kb: None,
            root: PathBuf::new(),
            kind: crate::lesson::LessonType::Fact,
            title: String::new(),
            path: String::new(),
            status: crate::lesson::Status::Active,
            applies: Verdict::Yes,
            summary: String::new(),
            score: 0.0,
            line: None,
            relevance: None,
            verified: String::new(),
            verified_how: String::new(),
            expired: None,
            tier: Tier::Candidate,
        };
        let mut hits = vec![h("a"), h("b"), h("c"), h("d")];
        apply_relevance(&mut hits, &[Some(0.2), None, Some(0.9)], None);
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["c", "b", "a", "d"], "b keeps place 2, and d was never rated");
        assert_eq!(hits.iter().map(|h| h.relevance).collect::<Vec<_>>(), [Some(0.9), None, Some(0.2), None]);

        let mut hits = vec![h("a"), h("b"), h("c")];
        apply_relevance(&mut hits, &[Some(0.5), Some(0.6), Some(0.4)], Some(&[0.7, 0.65, 0.4]));
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"], "the order key decides, not the relevance");
        assert_eq!(hits.iter().map(|h| h.relevance).collect::<Vec<_>>(), [Some(0.5), Some(0.6), Some(0.4)]);
    }
}
