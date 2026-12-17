//! Moth job spec: a small, versioned JSON format for LLM-authored batches.
//!
//! One document can describe several downloads, each with an optional file
//! selection, transfer options and queue plan. Moth parses and fully validates
//! the document before anything is queued, so a bad spec fails as one clear
//! [`EngineError`] instead of a half-added batch.
//!
//! This module is pure: parsing, validation and path selection only. The shell
//! decides what to do with the result.

use serde::{Deserialize, Serialize};

use crate::error::EngineError;
use crate::types::{DownloadCategory, ErrorCode};

/// Current job-spec format version. A document must declare exactly this.
pub const JOB_SPEC_VERSION: u32 = 1;
/// Most downloads one spec may queue.
pub const MAX_SPEC_JOBS: usize = 16;
/// Most patterns allowed in each of `include`, `exclude` and `focus`.
pub const MAX_SELECTION_PATTERNS: usize = 64;
/// Longest accepted selection pattern, in characters.
pub const MAX_PATTERN_LENGTH: usize = 256;

/// Longest accepted source URL, in characters.
const MAX_SOURCE_LENGTH: usize = 4096;
/// Longest accepted destination path, in characters.
const MAX_DESTINATION_LENGTH: usize = 512;
/// Longest accepted plan name, in characters.
const MAX_PLAN_NAME_LENGTH: usize = 120;
/// Ceiling for per-download connections (matches the planner's limit).
const MAX_CONNECTIONS: u32 = 32;
/// Longest plan window: one week.
const MAX_PLAN_DURATION_MINUTES: i64 = 10_080;

/// A whole pasted document: a format version plus the downloads it asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobSpec {
    /// Format version; must equal [`JOB_SPEC_VERSION`].
    pub spec: u32,
    /// One entry per download.
    pub jobs: Vec<JobSpecEntry>,
}

/// One download in a [`JobSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobSpecEntry {
    /// HTTP(S) URL to download. Validated, then used as written.
    pub source: String,
    /// Which files inside a repository or folder to fetch.
    #[serde(default)]
    pub select: PathSelection,
    /// Transfer options for this download.
    #[serde(default)]
    pub options: SpecOptions,
    /// Optional queue plan the download joins.
    #[serde(default)]
    pub plan: Option<SpecPlan>,
}

/// File filter for a multi-file source (a Hugging Face repository, a folder).
///
/// Patterns are gitignore-like globs, matched case-sensitively by
/// [`path_matches_glob`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PathSelection {
    /// Patterns to keep. Empty means every path is eligible.
    #[serde(default)]
    pub include: Vec<String>,
    /// Patterns to drop from the eligible set.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Patterns that are always kept, even when `exclude` also matches.
    #[serde(default)]
    pub focus: Vec<String>,
}

/// Transfer options a spec can set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpecOptions {
    /// Destination directory, relative to the download root.
    #[serde(default)]
    pub destination: Option<String>,
    /// Category override; otherwise the shell categorises by file type.
    #[serde(default)]
    pub category: Option<DownloadCategory>,
    /// Parallel connections, `1..=32`.
    #[serde(default)]
    pub connections: Option<u32>,
    /// Speed limit in bytes per second; must be positive.
    #[serde(default)]
    pub speed_limit: Option<u64>,
    /// Epoch milliseconds at which the download may start.
    #[serde(default)]
    pub scheduled_start_at: Option<i64>,
}

/// Queue plan a job joins, mirroring the queue-plan vocabulary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpecPlan {
    /// Display name, `1..=120` characters after trimming.
    pub name: String,
    /// `"window"` or `"focus"`.
    #[serde(default)]
    pub mode: Option<String>,
    /// `"queueOrder"` or `"smallestFirst"`.
    #[serde(default)]
    pub strategy: Option<String>,
    /// `"pause"` or `"continue"`.
    #[serde(default)]
    pub end_action: Option<String>,
    /// Window length in minutes, `1..=10080`.
    #[serde(default)]
    pub duration_minutes: Option<i64>,
    /// Epoch milliseconds at which the plan opens.
    #[serde(default)]
    pub starts_at: Option<i64>,
}

/// What [`select_paths`] decided, path lists in input order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathSelectionResult {
    /// Paths to download.
    pub selected: Vec<String>,
    /// Paths that were eligible but removed by `exclude`.
    pub excluded: Vec<String>,
    /// `include` patterns that matched no input path.
    pub unmatched_include: Vec<String>,
    /// `focus` patterns that matched no input path.
    pub unmatched_focus: Vec<String>,
}

/// Parses and validates a pasted Moth job spec.
///
/// JSON syntax, shape and every semantic limit are checked here; the returned
/// spec is safe to queue. Values are validated after trimming but returned
/// exactly as written.
pub fn parse_job_spec(text: &str) -> Result<JobSpec, EngineError> {
    let spec: JobSpec = serde_json::from_str(text).map_err(|error| {
        EngineError::new(
            ErrorCode::PreconditionFailed,
            format!("Invalid Moth job spec JSON: {error}"),
        )
    })?;
    validate_job_spec(&spec)?;
    Ok(spec)
}

fn validate_job_spec(spec: &JobSpec) -> Result<(), EngineError> {
    if spec.spec != JOB_SPEC_VERSION {
        return Err(invalid(format!(
            "Unsupported Moth spec version {} (this build understands version {JOB_SPEC_VERSION})",
            spec.spec
        )));
    }
    if spec.jobs.is_empty() {
        return Err(invalid("The Moth spec must contain at least one job"));
    }
    if spec.jobs.len() > MAX_SPEC_JOBS {
        return Err(invalid(format!(
            "The Moth spec may contain at most {MAX_SPEC_JOBS} jobs (found {})",
            spec.jobs.len()
        )));
    }
    for (index, entry) in spec.jobs.iter().enumerate() {
        validate_entry(index, entry)?;
    }
    Ok(())
}

fn validate_entry(index: usize, entry: &JobSpecEntry) -> Result<(), EngineError> {
    let source = entry.source.trim();
    if source.is_empty() {
        return Err(invalid(format!("jobs[{index}]: source is required")));
    }
    if source.chars().count() > MAX_SOURCE_LENGTH {
        return Err(invalid(format!(
            "jobs[{index}]: source is longer than {MAX_SOURCE_LENGTH} characters"
        )));
    }
    if !(source.starts_with("http://") || source.starts_with("https://")) {
        return Err(invalid(format!(
            "jobs[{index}]: source must start with http:// or https://"
        )));
    }
    if source.chars().any(char::is_whitespace) {
        return Err(invalid(format!(
            "jobs[{index}]: source must not contain whitespace"
        )));
    }
    if source.contains('\0') {
        return Err(invalid(format!(
            "jobs[{index}]: source contains a NUL character"
        )));
    }
    let authority = source
        .strip_prefix("https://")
        .or_else(|| source.strip_prefix("http://"))
        .unwrap_or_default()
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.is_empty() {
        return Err(invalid(format!(
            "jobs[{index}]: source must name a host, not just the scheme"
        )));
    }

    validate_patterns(index, "include", &entry.select.include)?;
    validate_patterns(index, "exclude", &entry.select.exclude)?;
    validate_patterns(index, "focus", &entry.select.focus)?;
    validate_options(index, &entry.options)?;
    if let Some(plan) = &entry.plan {
        validate_plan(index, plan)?;
    }
    Ok(())
}

fn validate_patterns(index: usize, field: &str, patterns: &[String]) -> Result<(), EngineError> {
    if patterns.len() > MAX_SELECTION_PATTERNS {
        return Err(invalid(format!(
            "jobs[{index}].select.{field}: at most {MAX_SELECTION_PATTERNS} patterns are allowed"
        )));
    }
    for (position, pattern) in patterns.iter().enumerate() {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Err(invalid(format!(
                "jobs[{index}].select.{field}[{position}]: pattern is empty"
            )));
        }
        if trimmed.chars().count() > MAX_PATTERN_LENGTH {
            return Err(invalid(format!(
                "jobs[{index}].select.{field}[{position}]: pattern is longer than \
                 {MAX_PATTERN_LENGTH} characters"
            )));
        }
        if pattern.contains('\0') {
            return Err(invalid(format!(
                "jobs[{index}].select.{field}[{position}]: pattern contains a NUL character"
            )));
        }
    }
    Ok(())
}

fn validate_options(index: usize, options: &SpecOptions) -> Result<(), EngineError> {
    if let Some(destination) = &options.destination {
        validate_destination(index, destination)?;
    }
    if let Some(connections) = options.connections {
        if !(1..=MAX_CONNECTIONS).contains(&connections) {
            return Err(invalid(format!(
                "jobs[{index}]: connections must be between 1 and {MAX_CONNECTIONS}"
            )));
        }
    }
    if options.speed_limit == Some(0) {
        return Err(invalid(format!(
            "jobs[{index}]: speedLimit must be greater than zero"
        )));
    }
    Ok(())
}

fn validate_destination(index: usize, destination: &str) -> Result<(), EngineError> {
    let trimmed = destination.trim();
    if trimmed.is_empty() {
        return Err(invalid(format!(
            "jobs[{index}]: destination must not be empty"
        )));
    }
    if trimmed.chars().count() > MAX_DESTINATION_LENGTH {
        return Err(invalid(format!(
            "jobs[{index}]: destination is longer than {MAX_DESTINATION_LENGTH} characters"
        )));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(invalid(format!(
            "jobs[{index}]: destination must be relative, not start with a path separator"
        )));
    }
    if trimmed.contains('\0') {
        return Err(invalid(format!(
            "jobs[{index}]: destination contains a NUL character"
        )));
    }
    for (position, segment) in trimmed
        .split(|character: char| character == '/' || character == '\\')
        .enumerate()
    {
        if position == 0 && has_drive_letter(segment) {
            return Err(invalid(format!(
                "jobs[{index}]: destination must not include a drive letter"
            )));
        }
        // Windows strips trailing dots and spaces from every component, so a
        // segment like ".. " reaches the filesystem as "..": judge the name
        // the OS would actually create, not the raw text.
        let windows_name = segment.trim_end_matches([' ', '.']);
        if segment == "." || segment == ".." || windows_name == "." || windows_name == ".." {
            return Err(invalid(format!(
                "jobs[{index}]: destination must not contain '.' or '..' segments"
            )));
        }
        if windows_name.is_empty() && !segment.is_empty() {
            return Err(invalid(format!(
                "jobs[{index}]: destination contains a segment that is empty after Windows normalization"
            )));
        }
        if segment.contains(':') {
            return Err(invalid(format!(
                "jobs[{index}]: destination must not contain ':' (drive or stream separator)"
            )));
        }
    }
    Ok(())
}

fn has_drive_letter(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn validate_plan(index: usize, plan: &SpecPlan) -> Result<(), EngineError> {
    let name = plan.name.trim();
    if name.is_empty() {
        return Err(invalid(format!("jobs[{index}]: plan name is required")));
    }
    if name.chars().count() > MAX_PLAN_NAME_LENGTH {
        return Err(invalid(format!(
            "jobs[{index}]: plan name is longer than {MAX_PLAN_NAME_LENGTH} characters"
        )));
    }
    if let Some(mode) = &plan.mode {
        if mode != "window" && mode != "focus" {
            return Err(invalid(format!(
                "jobs[{index}]: plan mode must be \"window\" or \"focus\""
            )));
        }
    }
    if let Some(strategy) = &plan.strategy {
        if strategy != "queueOrder" && strategy != "smallestFirst" {
            return Err(invalid(format!(
                "jobs[{index}]: plan strategy must be \"queueOrder\" or \"smallestFirst\""
            )));
        }
    }
    if let Some(end_action) = &plan.end_action {
        if end_action != "pause" && end_action != "continue" {
            return Err(invalid(format!(
                "jobs[{index}]: plan endAction must be \"pause\" or \"continue\""
            )));
        }
    }
    if let Some(duration) = plan.duration_minutes {
        if !(1..=MAX_PLAN_DURATION_MINUTES).contains(&duration) {
            return Err(invalid(format!(
                "jobs[{index}]: plan durationMinutes must be between 1 and \
                 {MAX_PLAN_DURATION_MINUTES}"
            )));
        }
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::PreconditionFailed, message)
}

/// One piece of a compiled glob pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobToken {
    /// A literal character.
    Literal(char),
    /// `?`: exactly one character, never `/`.
    One,
    /// `*`: any run of characters without `/`.
    Star,
    /// `**`: any run of characters, `/` included.
    DoubleStar,
    /// A whole `**/` segment: zero or more directories, each ending in `/`.
    DoubleStarSlash,
}

/// Matches a gitignore-like glob against a file path, case-sensitively.
///
/// `*` matches any run of characters except `/`, `**` matches any run
/// including `/`, and `?` matches exactly one character except `/`. A `**/`
/// segment also matches no directory at all, so `**/*.md` finds a root-level
/// `readme.md` as well as one nested deeper. A pattern with no `/` is matched
/// against the path's basename (its last segment); a pattern with a `/` is
/// matched against the whole path, anchored at both ends.
pub fn path_matches_glob(pattern: &str, path: &str) -> bool {
    let text: Vec<char> = if pattern.contains('/') {
        path.chars().collect()
    } else {
        path.rsplit('/').next().unwrap_or(path).chars().collect()
    };
    glob_matches(&tokenize_glob(pattern), &text)
}

fn tokenize_glob(pattern: &str) -> Vec<GlobToken> {
    let characters: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(characters.len());
    let mut index = 0;
    while index < characters.len() {
        match characters[index] {
            '*' => {
                // A run of two or more stars is one `**`: extra stars add
                // nothing once the token already crosses separators. When the
                // run is a whole segment followed by `/`, the slash is folded
                // into the token so the segment can match zero directories.
                let mut end = index + 1;
                while end < characters.len() && characters[end] == '*' {
                    end += 1;
                }
                let segment_start = index == 0 || characters[index - 1] == '/';
                if end - index >= 2 && segment_start && characters.get(end) == Some(&'/') {
                    tokens.push(GlobToken::DoubleStarSlash);
                    end += 1;
                } else if end - index >= 2 {
                    tokens.push(GlobToken::DoubleStar);
                } else {
                    tokens.push(GlobToken::Star);
                }
                index = end;
            }
            '?' => {
                tokens.push(GlobToken::One);
                index += 1;
            }
            literal => {
                tokens.push(GlobToken::Literal(literal));
                index += 1;
            }
        }
    }
    tokens
}

/// Full-match DP: `current[position]` means the tokens so far match
/// `text[..position]`.
fn glob_matches(tokens: &[GlobToken], text: &[char]) -> bool {
    let mut current = vec![false; text.len() + 1];
    current[0] = true;
    for token in tokens {
        let mut next = vec![false; text.len() + 1];
        match *token {
            GlobToken::Literal(wanted) => {
                for position in 1..=text.len() {
                    next[position] = current[position - 1] && text[position - 1] == wanted;
                }
            }
            GlobToken::One => {
                for position in 1..=text.len() {
                    next[position] = current[position - 1] && text[position - 1] != '/';
                }
            }
            GlobToken::Star => {
                next[0] = current[0];
                for position in 1..=text.len() {
                    next[position] =
                        current[position] || (next[position - 1] && text[position - 1] != '/');
                }
            }
            GlobToken::DoubleStar => {
                next[0] = current[0];
                for position in 1..=text.len() {
                    next[position] = current[position] || next[position - 1];
                }
            }
            GlobToken::DoubleStarSlash => {
                // Matches `(.*/)?`: nothing, or any prefix ending in `/`.
                // `prefix` is the OR of `current[..position]`, so a slash at
                // `position - 1` closes a directory run started after any
                // earlier match.
                let mut prefix = false;
                for position in 0..=text.len() {
                    next[position] =
                        current[position] || (position > 0 && text[position - 1] == '/' && prefix);
                    prefix = prefix || current[position];
                }
            }
        }
        current = next;
    }
    current[text.len()]
}

/// Applies a [`PathSelection`] to the paths of a multi-file source.
///
/// `include` is a union: an empty list makes every path eligible. `exclude`
/// then removes eligible paths, except that a `focus` match is always kept.
/// Input order is preserved in both output lists, duplicates included.
pub fn select_paths(paths: &[String], selection: &PathSelection) -> PathSelectionResult {
    let include_active = !selection.include.is_empty();
    let mut include_matched = vec![false; selection.include.len()];
    let mut focus_matched = vec![false; selection.focus.len()];
    let mut result = PathSelectionResult::default();

    for path in paths {
        let mut included = !include_active;
        for (index, pattern) in selection.include.iter().enumerate() {
            if path_matches_glob(pattern, path) {
                included = true;
                include_matched[index] = true;
            }
        }

        let mut focused = false;
        for (index, pattern) in selection.focus.iter().enumerate() {
            if path_matches_glob(pattern, path) {
                focused = true;
                focus_matched[index] = true;
            }
        }

        let excluded = selection
            .exclude
            .iter()
            .any(|pattern| path_matches_glob(pattern, path));

        // Focus is an override: it wins over both include and exclude.
        if focused {
            result.selected.push(path.clone());
        } else if included && excluded {
            result.excluded.push(path.clone());
        } else if included {
            result.selected.push(path.clone());
        }
    }

    result.unmatched_include = selection
        .include
        .iter()
        .enumerate()
        .filter(|(index, _)| !include_matched[*index])
        .map(|(_, pattern)| pattern.clone())
        .collect();
    result.unmatched_focus = selection
        .focus
        .iter()
        .enumerate()
        .filter(|(index, _)| !focus_matched[*index])
        .map(|(_, pattern)| pattern.clone())
        .collect();
    result
}

// The example lives in a macro so `concat!` can splice the exact same text
// into the primer: the prose and the example cannot drift apart.
macro_rules! primer_example {
    () => {
        r#"{"spec":1,"jobs":[{"source":"https://huggingface.co/stabilityai/stable-fast-3d/tree/main","select":{"include":["*.safetensors","config.json"],"exclude":["training/**"],"focus":["model.safetensors"]},"options":{"destination":"models/stable-fast-3d","connections":8,"speedLimit":5242880},"plan":{"name":"SF3D model","mode":"window","durationMinutes":120}}]}"#
    };
}

/// Test-only handle on the example embedded in the primer.
#[cfg(test)]
const PRIMER_EXAMPLE: &str = primer_example!();

const PRIMER: &str = concat!(
    "Moth job spec: paste this JSON into Moth's Add dialog to queue a batch of downloads; \"spec\" is the format version (1) and each entry in \"jobs\" is one download.\n",
    "Every job needs an http(s) \"source\"; optional \"select\" filters the files inside it with glob lists (include, exclude, focus): * stops at \"/\", ** crosses folders (a **/ segment matches zero or more), ? is one character, and a pattern without \"/\" matches a file name at any depth.\n",
    "\"focus\" always downloads a match even when \"exclude\" also matches it; \"options\" carries destination, category, connections (1-32), speedLimit (bytes per second) and scheduledStartAt; \"plan\" groups jobs into a queue window with name, mode, strategy, endAction, durationMinutes and startsAt.\n",
    "Example:\n",
    primer_example!(),
    "\n",
);

/// A compact primer an LLM can learn from before writing a Moth job spec.
///
/// Covers the workflow, the glob rules and one complete example, short enough
/// to paste into a chat prompt.
pub fn ai_primer() -> &'static str {
    PRIMER
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(extra: &str) -> String {
        format!(r#"{{"source":"https://example.com/file.bin"{extra}}}"#)
    }

    fn spec_with(jobs: &[String]) -> String {
        format!(r#"{{"spec":1,"jobs":[{}]}}"#, jobs.join(","))
    }

    fn one_job(extra: &str) -> String {
        spec_with(&[job(extra)])
    }

    fn job_with_options(options: serde_json::Value) -> String {
        format!(r#"{{"source":"https://example.com/file.bin","options":{options}}}"#)
    }

    fn job_with_plan(plan: serde_json::Value) -> String {
        format!(r#"{{"source":"https://example.com/file.bin","plan":{plan}}}"#)
    }

    fn reject(text: &str) -> EngineError {
        let error = parse_job_spec(text).expect_err("spec should be rejected");
        assert_eq!(error.code, ErrorCode::PreconditionFailed);
        error
    }

    fn reject_with(text: &str, needle: &str) {
        let error = reject(text);
        assert!(
            error.message.contains(needle),
            "message {:?} does not mention {:?}",
            error.message,
            needle
        );
    }

    #[test]
    fn parse_accepts_the_primer_example() {
        let spec = parse_job_spec(PRIMER_EXAMPLE).expect("the primer example is valid");
        assert_eq!(spec.spec, JOB_SPEC_VERSION);
        assert_eq!(spec.jobs.len(), 1);
        let entry = &spec.jobs[0];
        assert_eq!(
            entry.source,
            "https://huggingface.co/stabilityai/stable-fast-3d/tree/main"
        );
        assert_eq!(entry.select.include, ["*.safetensors", "config.json"]);
        assert_eq!(entry.select.exclude, ["training/**"]);
        assert_eq!(entry.select.focus, ["model.safetensors"]);
        assert_eq!(
            entry.options.destination.as_deref(),
            Some("models/stable-fast-3d")
        );
        assert_eq!(entry.options.connections, Some(8));
        assert_eq!(entry.options.speed_limit, Some(5_242_880));
        assert_eq!(entry.options.category, None);
        let plan = entry.plan.as_ref().expect("the example carries a plan");
        assert_eq!(plan.name, "SF3D model");
        assert_eq!(plan.mode.as_deref(), Some("window"));
        assert_eq!(plan.duration_minutes, Some(120));
        assert_eq!(plan.strategy, None);
        assert_eq!(plan.end_action, None);
        assert_eq!(plan.starts_at, None);
    }

    #[test]
    fn parse_rejects_unknown_fields() {
        reject_with(&one_job(r#","mystery":1"#), "unknown field");
    }

    #[test]
    fn parse_rejects_a_missing_spec() {
        let text = format!(r#"{{"jobs":[{}]}}"#, job(""));
        reject_with(&text, "missing field");
    }

    #[test]
    fn parse_rejects_malformed_json() {
        reject_with("{ not json", "Invalid Moth job spec JSON");
    }

    #[test]
    fn parse_rejects_an_unsupported_version() {
        let text = format!(r#"{{"spec":2,"jobs":[{}]}}"#, job(""));
        reject_with(&text, "Unsupported Moth spec version 2");
    }

    #[test]
    fn parse_rejects_no_jobs() {
        reject_with(r#"{"spec":1,"jobs":[]}"#, "at least one job");
    }

    #[test]
    fn parse_rejects_too_many_jobs() {
        let jobs: Vec<String> = (0..=MAX_SPEC_JOBS).map(|_| job("")).collect();
        reject_with(&spec_with(&jobs), "at most 16 jobs");
    }

    #[test]
    fn parse_accepts_exactly_the_job_limit() {
        let jobs: Vec<String> = (0..MAX_SPEC_JOBS).map(|_| job("")).collect();
        let spec = parse_job_spec(&spec_with(&jobs)).expect("the limit itself fits");
        assert_eq!(spec.jobs.len(), MAX_SPEC_JOBS);
    }

    #[test]
    fn parse_rejects_non_http_sources() {
        for source in [
            "ftp://example.com/file.bin",
            "example.com/file.bin",
            "file:///C:/file.bin",
        ] {
            let text = spec_with(&[format!(r#"{{"source":"{source}"}}"#)]);
            reject_with(&text, "http://");
        }
    }

    #[test]
    fn parse_rejects_an_empty_source() {
        reject_with(
            r#"{"spec":1,"jobs":[{"source":"   "}]}"#,
            "source is required",
        );
    }

    #[test]
    fn parse_rejects_whitespace_inside_a_source() {
        reject_with(
            &spec_with(&[r#"{"source":"https://example.com/a b.bin"}"#.to_string()]),
            "whitespace",
        );
    }

    #[test]
    fn parse_rejects_a_source_that_is_too_long() {
        let source = format!("https://example.com/{}", "a".repeat(MAX_SOURCE_LENGTH));
        let text = spec_with(&[format!(r#"{{"source":"{source}"}}"#)]);
        reject_with(&text, "4096");
    }

    #[test]
    fn parse_reads_options_and_category() {
        let options = serde_json::json!({
            "destination": "models/x",
            "category": "archive",
            "connections": 4,
            "speedLimit": 1024,
            "scheduledStartAt": 1_700_000_000_000_i64
        });
        let spec = parse_job_spec(&spec_with(&[job_with_options(options)])).expect("valid options");
        let options = &spec.jobs[0].options;
        assert_eq!(options.destination.as_deref(), Some("models/x"));
        assert_eq!(options.category, Some(DownloadCategory::Archive));
        assert_eq!(options.connections, Some(4));
        assert_eq!(options.speed_limit, Some(1024));
        assert_eq!(options.scheduled_start_at, Some(1_700_000_000_000));
    }

    #[test]
    fn parse_rejects_destinations_that_escape_the_download_root() {
        for destination in [
            "/tmp/models",
            r"\\server\share",
            "models/../escape",
            "models/./here",
            "",
        ] {
            let options = serde_json::json!({ "destination": destination });
            let text = spec_with(&[job_with_options(options)]);
            let error = reject(&text);
            assert!(
                error.message.contains("destination"),
                "{destination:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn parse_rejects_a_drive_letter_destination() {
        for destination in [r"C:\models", "C:models"] {
            let options = serde_json::json!({ "destination": destination });
            reject_with(&spec_with(&[job_with_options(options)]), "drive letter");
        }
    }

    #[test]
    fn parse_rejects_out_of_range_connections() {
        for connections in [0, 33] {
            let options = serde_json::json!({ "connections": connections });
            reject_with(&spec_with(&[job_with_options(options)]), "connections");
        }
        let options = serde_json::json!({ "connections": 32 });
        parse_job_spec(&spec_with(&[job_with_options(options)]))
            .expect("32 connections is the ceiling");
    }

    #[test]
    fn parse_rejects_a_zero_speed_limit() {
        let options = serde_json::json!({ "speedLimit": 0 });
        reject_with(&spec_with(&[job_with_options(options)]), "speedLimit");
    }

    #[test]
    fn parse_rejects_out_of_range_plan_durations() {
        for duration in [0, 10081] {
            let plan = serde_json::json!({ "name": "Night run", "durationMinutes": duration });
            reject_with(&spec_with(&[job_with_plan(plan)]), "durationMinutes");
        }
        let plan = serde_json::json!({ "name": "Night run", "durationMinutes": 10_080 });
        parse_job_spec(&spec_with(&[job_with_plan(plan)])).expect("a week is the maximum");
    }

    #[test]
    fn parse_rejects_unknown_plan_values() {
        for plan in [
            serde_json::json!({ "name": "x", "mode": "stretch" }),
            serde_json::json!({ "name": "x", "strategy": "random" }),
            serde_json::json!({ "name": "x", "endAction": "stop" }),
        ] {
            let error = reject(&spec_with(&[job_with_plan(plan)]));
            assert!(
                error.message.contains("plan"),
                "unexpected message: {}",
                error.message
            );
        }
    }

    #[test]
    fn parse_rejects_an_empty_plan_name() {
        let plan = serde_json::json!({ "name": "   " });
        reject_with(&spec_with(&[job_with_plan(plan)]), "plan name");
    }

    #[test]
    fn parse_rejects_a_pattern_that_is_too_long() {
        let select = serde_json::json!({ "include": ["a".repeat(MAX_PATTERN_LENGTH + 1)] });
        let job = format!(r#"{{"source":"https://example.com/file.bin","select":{select}}}"#);
        reject_with(&spec_with(&[job]), "256");
    }

    #[test]
    fn parse_rejects_too_many_patterns() {
        let include: Vec<String> = (0..=MAX_SELECTION_PATTERNS)
            .map(|index| format!("file{index}.bin"))
            .collect();
        let select = serde_json::json!({ "include": include });
        let job = format!(r#"{{"source":"https://example.com/file.bin","select":{select}}}"#);
        reject_with(&spec_with(&[job]), "at most 64 patterns");
    }

    #[test]
    fn parse_rejects_a_pattern_with_nul() {
        let select = serde_json::json!({ "exclude": ["bad\u{0}pattern"] });
        let job = format!(r#"{{"source":"https://example.com/file.bin","select":{select}}}"#);
        reject_with(&spec_with(&[job]), "NUL");
    }

    #[test]
    fn parse_rejects_an_empty_pattern() {
        let select = serde_json::json!({ "focus": ["   "] });
        let job = format!(r#"{{"source":"https://example.com/file.bin","select":{select}}}"#);
        reject_with(&spec_with(&[job]), "pattern is empty");
    }

    #[test]
    fn glob_matches_a_bare_pattern_against_the_basename() {
        assert!(path_matches_glob("*.safetensors", "model.safetensors"));
        assert!(path_matches_glob(
            "*.safetensors",
            "sub/dir/model.safetensors"
        ));
        assert!(!path_matches_glob("*.safetensors", "sub/model.bin"));
    }

    #[test]
    fn glob_double_star_spans_directories() {
        assert!(path_matches_glob("training/**", "training/a.bin"));
        assert!(path_matches_glob("training/**", "training/x/y/z.bin"));
        assert!(!path_matches_glob("training/**", "training"));
        assert!(!path_matches_glob("training/**", "other/training/a.bin"));
        assert!(path_matches_glob("a/**/z", "a/b/c/z"));
        assert!(path_matches_glob("**", "any/deep/path"));
    }

    #[test]
    fn glob_double_star_slash_matches_zero_directories() {
        // Leading `**/`: the root file and a nested one both match.
        assert!(path_matches_glob("**/*.md", "readme.md"));
        assert!(path_matches_glob("**/*.md", "a/b/readme.md"));
        // `**/` in the middle: zero, one or many directories.
        assert!(path_matches_glob("a/**/b", "a/b"));
        assert!(path_matches_glob("a/**/b", "a/x/b"));
        assert!(path_matches_glob("a/**/b", "a/x/y/b"));
        // `a/**` still covers everything under `a/`.
        assert!(path_matches_glob("a/**", "a/b"));
        assert!(path_matches_glob("a/**", "a/b/c"));
        // `**/` only gets the zero-directory rule as a whole segment.
        assert!(!path_matches_glob("**/*.md", "readme.txt"));
        assert!(!path_matches_glob("a/**/b", "x/a/b"));
        assert!(path_matches_glob("a**/b", "a/b"));
        assert!(!path_matches_glob("a**/b", "ab"));
    }

    #[test]
    fn glob_star_does_not_cross_a_separator() {
        assert!(path_matches_glob("sub/a*.bin", "sub/abc.bin"));
        assert!(!path_matches_glob("sub/a*.bin", "sub/a/b.bin"));
    }

    #[test]
    fn glob_question_mark_matches_exactly_one_non_separator_character() {
        assert!(path_matches_glob("a?c", "abc"));
        assert!(path_matches_glob("?.txt", "é.txt"));
        assert!(!path_matches_glob("a?c", "ac"));
        assert!(!path_matches_glob("a?c", "a/c"));
        assert!(!path_matches_glob("a?c", "abbc"));
    }

    #[test]
    fn glob_is_case_sensitive() {
        assert!(path_matches_glob("*.PNG", "photo.PNG"));
        assert!(!path_matches_glob("*.PNG", "photo.png"));
    }

    #[test]
    fn glob_does_not_match_part_of_a_segment() {
        assert!(!path_matches_glob("a*.bin", "a/b.bin"));
        assert!(!path_matches_glob("*.bin", "a.bin/c.txt"));
        assert!(path_matches_glob("*.bin", "a.bin"));
    }

    #[test]
    fn glob_is_anchored_at_both_ends() {
        assert!(!path_matches_glob("foo", "foobar"));
        assert!(path_matches_glob("foo", "dir/foo"));
        assert!(!path_matches_glob("dir/foo", "x/dir/foo"));
    }

    #[test]
    fn glob_treats_regex_metacharacters_literally() {
        assert!(path_matches_glob("v1.0+ (final).zip", "v1.0+ (final).zip"));
        assert!(!path_matches_glob("v1.0+ (final).zip", "v1x0+ (final).zip"));
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn selection(include: &[&str], exclude: &[&str], focus: &[&str]) -> PathSelection {
        PathSelection {
            include: strings(include),
            exclude: strings(exclude),
            focus: strings(focus),
        }
    }

    #[test]
    fn select_without_include_keeps_every_path() {
        let result = select_paths(&strings(&["a.bin", "b/c.txt"]), &PathSelection::default());
        assert_eq!(result.selected, strings(&["a.bin", "b/c.txt"]));
        assert!(result.excluded.is_empty());
        assert!(result.unmatched_include.is_empty());
        assert!(result.unmatched_focus.is_empty());
    }

    #[test]
    fn select_include_is_a_union_and_preserves_input_order() {
        let paths = strings(&["z.rs", "a.toml", "m.md", "b.rs"]);
        let result = select_paths(&paths, &selection(&["*.rs", "*.toml"], &[], &[]));
        assert_eq!(result.selected, strings(&["z.rs", "a.toml", "b.rs"]));
    }

    #[test]
    fn select_exclude_removes_eligible_paths_and_reports_them() {
        let paths = strings(&["a.bin", "b.tmp", "c.tmp"]);
        let result = select_paths(&paths, &selection(&[], &["*.tmp"], &[]));
        assert_eq!(result.selected, strings(&["a.bin"]));
        assert_eq!(result.excluded, strings(&["b.tmp", "c.tmp"]));
    }

    #[test]
    fn select_focus_wins_over_exclude() {
        let paths = strings(&["keep.bin", "drop.bin", "other.txt"]);
        let result = select_paths(&paths, &selection(&[], &["*.bin"], &["keep.bin"]));
        assert_eq!(result.selected, strings(&["keep.bin", "other.txt"]));
        assert_eq!(result.excluded, strings(&["drop.bin"]));
    }

    #[test]
    fn select_focus_adds_paths_outside_the_include_set() {
        let paths = strings(&["a.rs", "README.md", "b.md"]);
        let result = select_paths(&paths, &selection(&["*.rs"], &["*.md"], &["README.md"]));
        assert_eq!(result.selected, strings(&["a.rs", "README.md"]));
        // b.md was never eligible, so exclude did not "remove" it.
        assert!(result.excluded.is_empty());
    }

    #[test]
    fn select_reports_patterns_that_matched_nothing() {
        let paths = strings(&["a.rs"]);
        let result = select_paths(&paths, &selection(&["*.rs", "*.go"], &[], &["*.zip"]));
        assert_eq!(result.unmatched_include, strings(&["*.go"]));
        assert_eq!(result.unmatched_focus, strings(&["*.zip"]));
    }

    #[test]
    fn select_keeps_duplicate_paths_in_order() {
        let paths = strings(&["b.bin", "a.bin", "b.bin"]);
        let result = select_paths(&paths, &PathSelection::default());
        assert_eq!(result.selected, paths);
    }

    #[test]
    fn primer_embeds_an_example_that_parses() {
        let primer = ai_primer();
        assert!(primer.contains(PRIMER_EXAMPLE));
        assert!(primer.lines().count() < 40);
        parse_job_spec(PRIMER_EXAMPLE).expect("the primer example stays a valid spec");
    }

    // --- adversarial: JSON shape ---------------------------------------------

    fn job_with_select(select: serde_json::Value) -> String {
        format!(r#"{{"source":"https://example.com/file.bin","select":{select}}}"#)
    }

    fn one_job_options(options: &str) -> String {
        spec_with(&[format!(
            r#"{{"source":"https://example.com/file.bin","options":{options}}}"#
        )])
    }

    fn one_job_plan(plan: &str) -> String {
        spec_with(&[format!(
            r#"{{"source":"https://example.com/file.bin","plan":{plan}}}"#
        )])
    }

    fn one_job_select(select: &str) -> String {
        spec_with(&[format!(
            r#"{{"source":"https://example.com/file.bin","select":{select}}}"#
        )])
    }

    fn one_job_source(source: &str) -> String {
        spec_with(&[format!(r#"{{"source":"{source}"}}"#)])
    }

    #[test]
    fn parse_rejects_malformed_json_shapes() {
        for text in [
            "",
            "{",
            "{}",
            r#"{"spec":1,"jobs":[]"#,
            r#"{"spec":1,"jobs":[],}"#,
            r#"{"spec":1,}"#,
            r#"{"spec":1 "jobs":[]}"#,
            r#"{"spec":1,"jobs":[{"source":"https://example.com/a"}]]"#,
            r#"{"spec":1,"jobs":[{"source":"https://example.com/a"}]} trailing"#,
        ] {
            reject_with(text, "Invalid Moth job spec JSON");
        }
    }

    #[test]
    fn parse_rejects_wrong_top_level_types() {
        for text in ["[]", "null", "1", "1.5", "true", r#""spec""#] {
            reject_with(text, "Invalid Moth job spec JSON");
        }
    }

    #[test]
    fn duplicate_keys_are_rejected_instead_of_keeping_the_last() {
        // serde's derived Deserialize rejects a repeated field outright.
        // Only serde_json::Value keeps the last duplicate, and the spec is
        // never parsed through a Value.
        reject_with(
            &format!(r#"{{"spec":1,"spec":2,"jobs":[{}]}}"#, job("")),
            "duplicate field `spec`",
        );
        reject_with(
            &format!(r#"{{"spec":1,"jobs":[{0}],"jobs":[{0}]}}"#, job("")),
            "duplicate field `jobs`",
        );
        reject_with(
            r#"{"spec":1,"jobs":[{"source":"https://example.com/a","source":"https://example.com/b"}]}"#,
            "duplicate field `source`",
        );
        reject_with(
            r#"{"spec":1,"jobs":[{"source":"https://example.com/a","select":{"include":[],"include":["*.rs"]}}]}"#,
            "duplicate field `include`",
        );
    }

    #[test]
    fn parse_rejects_unknown_fields_at_every_level() {
        reject_with(
            &format!(r#"{{"spec":1,"jobs":[{}],"mystery":1}}"#, job("")),
            "unknown field",
        );
        reject_with(&one_job(r#","select":{"mystery":[]}"#), "unknown field");
        reject_with(&one_job(r#","options":{"mystery":1}"#), "unknown field");
        reject_with(
            &one_job(r#","plan":{"name":"x","mystery":1}"#),
            "unknown field",
        );
    }

    #[test]
    fn parse_rejects_explicit_nulls_for_defaulted_structs() {
        // #[serde(default)] covers missing fields only, not null.
        reject_with(&one_job(r#","select":null"#), "invalid type");
        reject_with(&one_job(r#","options":null"#), "invalid type");
        parse_job_spec(&one_job(r#","plan":null"#)).expect("plan is an Option and may be null");
    }

    #[test]
    fn parse_rejects_a_non_numeric_spec_version() {
        for version in [r#""1""#, "1.0", "-1", "4294967296"] {
            let text = format!(r#"{{"spec":{version},"jobs":[{}]}}"#, job(""));
            reject_with(&text, "expected u32");
        }
    }

    #[test]
    fn parse_rejects_version_boundaries() {
        for version in [0, u32::MAX] {
            let text = format!(r#"{{"spec":{version},"jobs":[{}]}}"#, job(""));
            reject_with(&text, "Unsupported Moth spec version");
        }
    }

    #[test]
    fn parse_rejects_missing_or_mistyped_jobs() {
        reject_with(r#"{"spec":1}"#, "missing field `jobs`");
        for text in [
            r#"{"spec":1,"jobs":null}"#,
            r#"{"spec":1,"jobs":{}}"#,
            r#"{"spec":1,"jobs":[1]}"#,
            r#"{"spec":1,"jobs":[{"source":null}]}"#,
            r#"{"spec":1,"jobs":[{"source":"https://example.com/a","select":"*.rs"}]}"#,
        ] {
            reject_with(text, "Invalid Moth job spec JSON");
        }
    }

    #[test]
    fn structs_also_accept_serdes_positional_sequence_form() {
        // serde derives a sequence representation for structs, and fields
        // with #[serde(default)] may be omitted from the tail. Objects are the
        // documented format; this test pins the unexpected alternate form so a
        // future change that rejects it is a deliberate decision.
        let spec = parse_job_spec(r#"[1,[["https://example.com/a"]]]"#)
            .expect("the whole document can be an array");
        assert_eq!(spec.spec, 1);
        assert_eq!(spec.jobs.len(), 1);
        assert_eq!(spec.jobs[0].source, "https://example.com/a");

        let spec = parse_job_spec(
            r#"{"spec":1,"jobs":[{"source":"https://example.com/a","select":[["*.rs"],["*.tmp"],["keep.rs"]],"options":[]}]}"#,
        )
        .expect("nested structs accept arrays too");
        assert_eq!(spec.jobs[0].select.include, ["*.rs"]);
        assert_eq!(spec.jobs[0].select.exclude, ["*.tmp"]);
        assert_eq!(spec.jobs[0].select.focus, ["keep.rs"]);
        assert_eq!(spec.jobs[0].options, SpecOptions::default());
    }

    // --- adversarial: numbers ------------------------------------------------

    #[test]
    fn connections_reject_non_integers_and_u32_overflow() {
        for options in [
            r#"{"connections":-1}"#,
            r#"{"connections":4.0}"#,
            r#"{"connections":1e2}"#,
            r#"{"connections":4294967296}"#,
            r#"{"connections":18446744073709551615}"#,
        ] {
            reject_with(&one_job_options(options), "Invalid Moth job spec JSON");
        }
    }

    #[test]
    fn connections_reject_out_of_range_integers() {
        for value in ["0", "33", "4294967295"] {
            reject_with(
                &one_job_options(&format!(r#"{{"connections":{value}}}"#)),
                "connections must be between 1 and 32",
            );
        }
        for value in [1, 32] {
            let spec = parse_job_spec(&one_job_options(&format!(r#"{{"connections":{value}}}"#)))
                .expect("the range is inclusive");
            assert_eq!(spec.jobs[0].options.connections, Some(value));
        }
    }

    #[test]
    fn speed_limit_accepts_u64_max_and_rejects_abuse() {
        let spec = parse_job_spec(&one_job_options(r#"{"speedLimit":18446744073709551615}"#))
            .expect("u64::MAX is still a positive speed");
        assert_eq!(spec.jobs[0].options.speed_limit, Some(u64::MAX));
        reject_with(&one_job_options(r#"{"speedLimit":0}"#), "speedLimit");
        for options in [
            r#"{"speedLimit":-1}"#,
            r#"{"speedLimit":1.5}"#,
            r#"{"speedLimit":18446744073709551616}"#,
            r#"{"speedLimit":1e400}"#,
        ] {
            reject_with(&one_job_options(options), "Invalid Moth job spec JSON");
        }
    }

    #[test]
    fn scheduled_start_at_accepts_any_i64() {
        // There is no range check: a past or far-future epoch is queue
        // policy, not a malformed spec.
        for value in ["-1", "-9223372036854775808", "9223372036854775807"] {
            let spec = parse_job_spec(&one_job_options(&format!(
                r#"{{"scheduledStartAt":{value}}}"#
            )))
            .expect("any i64 is accepted");
            assert_eq!(
                spec.jobs[0].options.scheduled_start_at,
                Some(value.parse().unwrap())
            );
        }
        for value in ["9223372036854775808", "-9223372036854775809", "1.5"] {
            reject_with(
                &one_job_options(&format!(r#"{{"scheduledStartAt":{value}}}"#)),
                "Invalid Moth job spec JSON",
            );
        }
    }

    #[test]
    fn plan_duration_and_starts_at_ranges() {
        for value in ["-1", "9223372036854775807"] {
            reject_with(
                &one_job_plan(&format!(r#"{{"name":"x","durationMinutes":{value}}}"#)),
                "durationMinutes",
            );
        }
        reject_with(
            &one_job_plan(r#"{"name":"x","durationMinutes":1.5}"#),
            "Invalid Moth job spec JSON",
        );
        // startsAt, like scheduledStartAt, is any i64.
        for value in ["-1", "9223372036854775807"] {
            parse_job_spec(&one_job_plan(&format!(
                r#"{{"name":"x","startsAt":{value}}}"#
            )))
            .expect("any i64 is accepted");
        }
        reject_with(
            &one_job_plan(r#"{"name":"x","startsAt":9223372036854775808}"#),
            "Invalid Moth job spec JSON",
        );
    }

    #[test]
    fn plan_accepts_every_documented_vocabulary_value() {
        for plan in [
            r#"{"name":"n","mode":"window"}"#,
            r#"{"name":"n","mode":"focus"}"#,
            r#"{"name":"n","strategy":"queueOrder"}"#,
            r#"{"name":"n","strategy":"smallestFirst"}"#,
            r#"{"name":"n","endAction":"pause"}"#,
            r#"{"name":"n","endAction":"continue"}"#,
        ] {
            parse_job_spec(&one_job_plan(plan))
                .unwrap_or_else(|error| panic!("{plan}: {}", error.message));
        }
    }

    #[test]
    fn plan_name_boundary_is_120_characters_after_trimming() {
        let name = "n".repeat(MAX_PLAN_NAME_LENGTH);
        parse_job_spec(&one_job_plan(&format!(r#"{{"name":"{name}"}}"#)))
            .expect("120 characters fit");
        reject_with(
            &one_job_plan(&format!(r#"{{"name":"{name}n"}}"#)),
            "plan name is longer",
        );
        // Surrounding whitespace is trimmed before counting.
        parse_job_spec(&one_job_plan(&format!(r#"{{"name":" {name} \t"}}"#)))
            .expect("the trimmed length fits");
    }

    // --- adversarial: strings ------------------------------------------------

    #[test]
    fn parse_rejects_whitespace_only_sources() {
        for source in [r" ", r"\t", r"\n", r" \t\n "] {
            reject_with(
                &format!(r#"{{"spec":1,"jobs":[{{"source":"{source}"}}]}}"#),
                "source is required",
            );
        }
    }

    #[test]
    fn parse_rejects_embedded_newlines_and_tabs_in_a_source() {
        for source in [
            "https://example.com/a b.bin",
            r"https://example.com/a\nb.bin",
            r"https://example.com/a\tb.bin",
        ] {
            reject_with(&one_job_source(source), "whitespace");
        }
    }

    #[test]
    fn parse_trims_for_validation_but_stores_the_source_verbatim() {
        let spec =
            parse_job_spec(r#"{"spec":1,"jobs":[{"source":"  https://example.com/a.bin \n"}]}"#)
                .expect("surrounding whitespace is trimmed for validation");
        assert_eq!(spec.jobs[0].source, "  https://example.com/a.bin \n");
    }

    #[test]
    fn parse_rejects_non_http_schemes() {
        for source in [
            "javascript:alert(1)",
            "file:///C:/file.bin",
            "ftp://example.com/x",
            "data:text/plain,hi",
            "mailto:a@b.c",
            "HTTPS://example.com/x",
            "http:/example.com/x",
            "//example.com/x",
        ] {
            reject_with(&one_job_source(source), "http://");
        }
    }

    #[test]
    fn source_length_boundary_is_inclusive_and_counts_characters() {
        let prefix = "https://example.com/";
        let exact = format!(
            "{prefix}{}",
            "a".repeat(MAX_SOURCE_LENGTH - prefix.chars().count())
        );
        assert_eq!(exact.chars().count(), MAX_SOURCE_LENGTH);
        parse_job_spec(&one_job_source(&exact)).expect("4096 characters fit");
        reject_with(&one_job_source(&format!("{exact}a")), "4096");

        // Characters, not bytes: every char is two bytes here.
        let unicode = format!(
            "{prefix}{}",
            "é".repeat(MAX_SOURCE_LENGTH - prefix.chars().count())
        );
        assert!(unicode.len() > MAX_SOURCE_LENGTH);
        parse_job_spec(&one_job_source(&unicode)).expect("the limit is a char count");
    }

    #[test]
    fn pattern_length_boundary_is_inclusive_and_counts_characters() {
        let exact = "a".repeat(MAX_PATTERN_LENGTH);
        parse_job_spec(&one_job_select(&format!(r#"{{"include":["{exact}"]}}"#)))
            .expect("256 characters fit");
        reject_with(
            &one_job_select(&format!(r#"{{"include":["{exact}a"]}}"#)),
            "256",
        );
        let unicode = "é".repeat(MAX_PATTERN_LENGTH);
        assert!(unicode.len() > MAX_PATTERN_LENGTH);
        parse_job_spec(&one_job_select(&format!(r#"{{"include":["{unicode}"]}}"#)))
            .expect("the limit is a char count");
    }

    #[test]
    fn parse_rejects_nul_in_every_pattern_list() {
        for field in ["include", "exclude", "focus"] {
            reject_with(
                &one_job_select(&format!(r#"{{"{field}":["bad\u0000pattern"]}}"#)),
                "NUL",
            );
        }
    }

    #[test]
    fn patterns_are_validated_trimmed_but_stored_verbatim() {
        let spec = parse_job_spec(&one_job_select(
            r#"{"include":[" a "],"exclude":["\t*.tmp\t"]}"#,
        ))
        .expect("patterns are non-empty after trimming");
        assert_eq!(spec.jobs[0].select.include, [" a "]);
        assert_eq!(spec.jobs[0].select.exclude, ["\t*.tmp\t"]);
    }

    // --- adversarial: destinations ------------------------------------------

    #[test]
    fn destination_traversal_and_absolute_forms_are_rejected() {
        for destination in [
            "..",
            "../x",
            "a/../b",
            "a/./b",
            ".",
            "./a",
            "a/.",
            "a/..",
            "/abs",
            "\\abs",
            "C:\\x",
            "C:x",
            "\\\\server\\share",
            "//server/share",
            "a\\..\\b",
            "a/..\\b",
        ] {
            let options = format!(
                r#"{{"destination":{}}}"#,
                serde_json::to_string(destination).unwrap()
            );
            let error = reject(&one_job_options(&options));
            assert!(
                error.message.contains("destination"),
                "{destination:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn destination_accepts_ordinary_relative_paths() {
        // Only absolute forms, drive/stream separators, NUL and '.'/'..'
        // segments (including Windows-normalized forms) are rejected;
        // repeated separators, trailing slashes, spaces inside a segment and
        // unicode are allowed.
        for destination in ["models/x", "a//b", "a/", "a b/c", "模型/x"] {
            let options = format!(
                r#"{{"destination":{}}}"#,
                serde_json::to_string(destination).unwrap()
            );
            let spec = parse_job_spec(&one_job_options(&options))
                .unwrap_or_else(|error| panic!("{destination:?}: {}", error.message));
            assert_eq!(
                spec.jobs[0].options.destination.as_deref(),
                Some(destination)
            );
        }
    }

    #[test]
    fn destination_segments_windows_would_collapse_are_rejected() {
        // Windows strips trailing spaces and dots from each path component,
        // so ".. " resolves to ".." at the filesystem layer even though a
        // lexical check sees an ordinary name. Judge the name the OS would
        // create, or the containment guarantee is only lexical.
        for destination in ["a/.. /b", ".. /x", ".. .", "a/.../b", "a/C:/b"] {
            let options = format!(
                r#"{{"destination":{}}}"#,
                serde_json::to_string(destination).unwrap()
            );
            assert!(
                parse_job_spec(&one_job_options(&options)).is_err(),
                "{destination:?} must be rejected"
            );
        }
    }

    #[test]
    fn destination_length_boundary_is_512_characters() {
        reject_with(
            &one_job_options(r#"{"destination":"   "}"#),
            "destination must not be empty",
        );
        let exact = "a".repeat(MAX_DESTINATION_LENGTH);
        parse_job_spec(&one_job_options(&format!(r#"{{"destination":"{exact}"}}"#)))
            .expect("512 characters fit");
        reject_with(
            &one_job_options(&format!(r#"{{"destination":"{exact}a"}}"#)),
            "512",
        );
    }

    // --- adversarial: caps ---------------------------------------------------

    #[test]
    fn job_count_limit_is_checked_before_entries() {
        // The 17th job is also invalid, but the count error must win.
        let mut jobs: Vec<String> = (0..MAX_SPEC_JOBS).map(|_| job("")).collect();
        jobs.push(r#"{"source":"ftp://not-http"}"#.to_string());
        reject_with(&spec_with(&jobs), "at most 16 jobs");
    }

    #[test]
    fn the_last_allowed_job_is_validated_with_a_zero_based_index() {
        let mut jobs: Vec<String> = (0..MAX_SPEC_JOBS - 1).map(|_| job("")).collect();
        jobs.push(r#"{"source":"ftp://not-http"}"#.to_string());
        reject_with(&spec_with(&jobs), "jobs[15]");
    }

    #[test]
    fn pattern_count_limit_is_inclusive_in_every_list() {
        let patterns: Vec<String> = (0..MAX_SELECTION_PATTERNS)
            .map(|index| format!("p{index}"))
            .collect();
        for field in ["include", "exclude", "focus"] {
            let mut map = serde_json::Map::new();
            map.insert(field.to_string(), serde_json::to_value(&patterns).unwrap());
            let text = spec_with(&[job_with_select(serde_json::Value::Object(map))]);
            let spec =
                parse_job_spec(&text).unwrap_or_else(|error| panic!("{field}: {}", error.message));
            let entry = &spec.jobs[0].select;
            let count = match field {
                "include" => entry.include.len(),
                "exclude" => entry.exclude.len(),
                _ => entry.focus.len(),
            };
            assert_eq!(count, MAX_SELECTION_PATTERNS);
        }
    }

    #[test]
    fn pattern_count_rejects_one_past_the_limit_in_every_list() {
        let patterns: Vec<String> = (0..=MAX_SELECTION_PATTERNS)
            .map(|index| format!("p{index}"))
            .collect();
        for field in ["include", "exclude", "focus"] {
            let mut map = serde_json::Map::new();
            map.insert(field.to_string(), serde_json::to_value(&patterns).unwrap());
            let text = spec_with(&[job_with_select(serde_json::Value::Object(map))]);
            reject_with(&text, "at most 64 patterns");
        }
    }

    #[test]
    fn repeated_identical_patterns_count_separately_toward_the_limit() {
        let repeated = vec!["*.bin"; MAX_SELECTION_PATTERNS];
        let select = serde_json::json!({ "include": repeated });
        parse_job_spec(&spec_with(&[job_with_select(select)])).expect("64 copies fit");
        let repeated = vec!["*.bin"; MAX_SELECTION_PATTERNS + 1];
        let select = serde_json::json!({ "include": repeated });
        reject_with(
            &spec_with(&[job_with_select(select)]),
            "at most 64 patterns",
        );
    }

    // --- adversarial: glob edges --------------------------------------------

    #[test]
    fn glob_empty_pattern_and_empty_path_edges() {
        // An empty pattern has no tokens, so it only matches empty text. A
        // pattern without '/' sees the basename, which is empty for "a/".
        assert!(path_matches_glob("", ""));
        assert!(path_matches_glob("", "a/"));
        assert!(!path_matches_glob("", "a"));
        assert!(path_matches_glob("*", ""));
        assert!(path_matches_glob("**", ""));
        assert!(!path_matches_glob("?", ""));
        assert!(path_matches_glob("**/", ""));
    }

    #[test]
    fn glob_root_and_trailing_slash_paths() {
        assert!(path_matches_glob("/", "/"));
        assert!(!path_matches_glob("/", "a/"));
        // "*" is basename-only, and the basename of "/" is empty.
        assert!(path_matches_glob("*", "/"));
        assert!(path_matches_glob("/*", "/a"));
        assert!(!path_matches_glob("/*", "/a/b"));
        assert!(path_matches_glob("a/", "a/"));
        // A bare "a" targets the basename, which is empty for "a/".
        assert!(!path_matches_glob("a", "a/"));
        assert!(path_matches_glob("a/**/", "a/b/"));
        assert!(!path_matches_glob("a/**/", "a/b"));
    }

    #[test]
    fn glob_double_star_edge_forms() {
        assert!(path_matches_glob("**", ""));
        assert!(path_matches_glob("**", "a"));
        assert!(path_matches_glob("**", "a/b"));
        assert!(path_matches_glob("**", "/"));
        assert!(path_matches_glob("**/**", ""));
        assert!(path_matches_glob("**/**", "a"));
        assert!(path_matches_glob("**/**", "a/b/c"));
        // "**" crosses separators anywhere, not only as a whole segment.
        // The pattern needs a '/' to see the whole path; a bare pattern only
        // ever sees the basename (so "a**b" cannot match "a/x/y/b").
        assert!(path_matches_glob("a/**b", "a/x/y/b"));
        assert!(path_matches_glob("a/**b", "a/b"));
        assert!(path_matches_glob("a**b", "ab"));
        assert!(!path_matches_glob("a**b", "a/x/y/b"));
        // "a/**" needs the separator, so the directory itself does not match.
        assert!(!path_matches_glob("a/**", "a"));
        assert!(path_matches_glob("a/**", "a/"));
        assert!(path_matches_glob("a/**", "a/b"));
    }

    #[test]
    fn glob_star_matches_within_a_segment_only() {
        assert!(path_matches_glob("a*b", "ab"));
        assert!(path_matches_glob("a*b", "axxb"));
        assert!(!path_matches_glob("a*b", "a/b"));
        assert!(!path_matches_glob("a*b", "ax/yb"));
        assert!(path_matches_glob("sub/*.bin", "sub/x.bin"));
        assert!(!path_matches_glob("sub/*.bin", "sub/x/y.bin"));
    }

    #[test]
    fn glob_question_mark_counts_unicode_scalars() {
        assert!(path_matches_glob("?", "é"));
        assert!(path_matches_glob("h?llo.txt", "héllo.txt"));
        assert!(path_matches_glob("??", "模型"));
        assert!(!path_matches_glob("?", "éé"));
        assert!(!path_matches_glob("?", "/"));
    }

    #[test]
    fn glob_is_case_sensitive_even_for_windows_style_names() {
        assert!(path_matches_glob("*.PNG", "photo.PNG"));
        assert!(!path_matches_glob("*.PNG", "photo.png"));
        assert!(!path_matches_glob("README.md", "readme.md"));
    }

    #[test]
    fn glob_treats_backslash_as_an_ordinary_character() {
        // Paths are '/'-separated; a backslash never acts as a separator.
        assert!(!path_matches_glob("dir/file", "dir\\file"));
        assert!(path_matches_glob("dir\\file", "dir\\file"));
        assert!(path_matches_glob("*", "dir\\file"));
        assert!(path_matches_glob("*.txt", "dir\\file.txt"));
    }

    #[test]
    fn glob_anchoring_and_leading_slashes() {
        // A pattern without '/' still matches a path's basename.
        assert!(path_matches_glob("readme.md", "/readme.md"));
        // A pattern with '/' is anchored at both ends of the whole path.
        assert!(path_matches_glob("/readme.md", "/readme.md"));
        assert!(!path_matches_glob("/readme.md", "readme.md"));
        assert!(!path_matches_glob("/readme.md", "a/readme.md"));
        // "**/" may consume a leading slash as one directory step.
        assert!(path_matches_glob("**/readme.md", "/readme.md"));
        assert!(path_matches_glob("**/readme.md", "readme.md"));
    }

    // --- adversarial: path selection ----------------------------------------

    #[test]
    fn select_with_no_paths_reports_every_pattern_as_unmatched() {
        // exclude has no unmatched report; only include and focus do.
        let selection = selection(&["*.rs", "*.go"], &["*.tmp"], &["keep.bin", "*.zip"]);
        let result = select_paths(&[], &selection);
        assert_eq!(
            result,
            PathSelectionResult {
                selected: Vec::new(),
                excluded: Vec::new(),
                unmatched_include: strings(&["*.rs", "*.go"]),
                unmatched_focus: strings(&["keep.bin", "*.zip"]),
            }
        );
    }

    #[test]
    fn select_focus_alone_does_not_filter() {
        // With no include list every path is eligible; focus only overrides
        // exclude, it is not a filter of its own.
        let paths = strings(&["a.md", "b.rs"]);
        let result = select_paths(&paths, &selection(&[], &[], &["*.md"]));
        assert_eq!(result.selected, paths);
        assert!(result.unmatched_focus.is_empty());
    }

    #[test]
    fn select_include_and_focus_matching_the_same_path_emit_it_once() {
        let result = select_paths(
            &strings(&["a.md"]),
            &selection(&["*.md"], &["*.md"], &["a.md"]),
        );
        assert_eq!(result.selected, strings(&["a.md"]));
        assert!(result.excluded.is_empty());
        assert!(result.unmatched_include.is_empty());
        assert!(result.unmatched_focus.is_empty());
    }

    #[test]
    fn select_repeated_patterns_are_reported_per_occurrence() {
        // Each list entry is tracked separately, so a repeated pattern that
        // matches nothing is reported twice, in order.
        let result = select_paths(
            &strings(&["a.rs"]),
            &selection(&["*.go", "*.rs", "*.go"], &[], &["*.zip", "*.zip"]),
        );
        assert_eq!(result.unmatched_include, strings(&["*.go", "*.go"]));
        assert_eq!(result.unmatched_focus, strings(&["*.zip", "*.zip"]));
        // A repeated pattern that matches is marked matched at every index.
        let result = select_paths(&strings(&["a.rs"]), &selection(&["*.rs", "*.rs"], &[], &[]));
        assert!(result.unmatched_include.is_empty());
    }

    #[test]
    fn select_counts_an_excluded_path_as_an_include_match() {
        // Include matching happens before exclude, so "eligible but dropped"
        // patterns are not reported as unmatched.
        let result = select_paths(
            &strings(&["a.tmp"]),
            &selection(&["*.tmp"], &["*.tmp"], &[]),
        );
        assert!(result.selected.is_empty());
        assert_eq!(result.excluded, strings(&["a.tmp"]));
        assert!(result.unmatched_include.is_empty());
    }

    #[test]
    fn select_preserves_order_across_selected_and_excluded() {
        let result = select_paths(
            &strings(&["x.tmp", "a.bin", "y.tmp", "b.bin"]),
            &selection(&[], &["*.tmp"], &[]),
        );
        assert_eq!(result.selected, strings(&["a.bin", "b.bin"]));
        assert_eq!(result.excluded, strings(&["x.tmp", "y.tmp"]));
    }

    #[test]
    fn select_duplicate_paths_are_evaluated_per_occurrence() {
        let result = select_paths(
            &strings(&["a.bin", "a.bin", "b.txt"]),
            &selection(&["*.bin"], &[], &[]),
        );
        assert_eq!(result.selected, strings(&["a.bin", "a.bin"]));
    }

    // --- adversarial: primer -------------------------------------------------

    #[test]
    fn primer_is_compact_and_embeds_its_example_once() {
        let primer = ai_primer();
        assert!(!primer.is_empty());
        assert!(primer.len() < 2048, "primer grew to {} bytes", primer.len());
        assert!(!primer.contains('\0'));
        assert_eq!(primer.matches(PRIMER_EXAMPLE).count(), 1);
    }

    // --- Windows-normalization hardening -------------------------------------

    #[test]
    fn parse_rejects_destinations_windows_would_collapse_to_traversal() {
        for destination in [".. /x", "a/.. /b", ".. .", "...", "a/.../b"] {
            let text = job_with_options(serde_json::json!({ "destination": destination }));
            assert!(
                parse_job_spec(&text).is_err(),
                "destination {destination:?} must be rejected"
            );
        }
    }

    #[test]
    fn parse_rejects_stream_separators_beyond_the_first_segment() {
        for destination in ["a/C:/b", "a/file.txt:stream"] {
            let text = job_with_options(serde_json::json!({ "destination": destination }));
            assert!(
                parse_job_spec(&text).is_err(),
                "destination {destination:?} must be rejected"
            );
        }
    }

    #[test]
    fn parse_rejects_nul_in_source_and_destination() {
        let text = spec_with(&[r#"{"source":"https://example.com/\u0000x"}"#.to_string()]);
        assert!(parse_job_spec(&text).is_err());
        let text = job_with_options(serde_json::json!({ "destination": "a\u{0}b" }));
        assert!(parse_job_spec(&text).is_err());
    }

    #[test]
    fn parse_requires_a_host_not_only_a_scheme() {
        for source in ["https://", "http://", "https:///path"] {
            let text = spec_with(&[format!(r#"{{"source":"{source}"}}"#)]);
            assert!(parse_job_spec(&text).is_err(), "{source} must be rejected");
        }
        let text = spec_with(&[r#"{"source":"https://example.com"}"#.to_string()]);
        assert!(parse_job_spec(&text).is_ok());
    }
}
