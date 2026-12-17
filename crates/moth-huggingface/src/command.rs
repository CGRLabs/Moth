//! Hugging Face CLI command lines pasted into Moth.
//!
//! Users copy lines such as
//! `hf download owner/repo --include "*.safetensors" --local-dir models/x` from
//! the Hub or its documentation and paste them into the Add dialog. This module
//! reads those lines without ever executing them and converts them into the
//! Moth job-spec format ([`moth_core::job_spec::JobSpec`]), so there is exactly
//! one paste format to document and validate.
//!
//! The tokenizer understands shell quoting only: no environment expansion, no
//! backticks and no `$()`. A pasted `--token` value is consumed and dropped,
//! never stored or echoed.

use moth_core::job_spec::{
    JOB_SPEC_VERSION, JobSpec, JobSpecEntry, PathSelection, SpecOptions, parse_job_spec,
};
use moth_core::{EngineError, ErrorCode};

/// Longest repository id accepted, in characters.
const MAX_REPO_ID_LENGTH: usize = 200;

/// Longest destination the job-spec format accepts, in characters.
const MAX_DESTINATION_LENGTH: usize = 512;

/// Warning added when the pasted command carried a `--token` value.
const TOKEN_IGNORED_WARNING: &str = "The token in the pasted command is ignored; Moth uses the token stored in Windows Credential Manager.";

/// Repository type named by a pasted command's `--repo-type`.
///
/// Mirrors [`crate::reference::RepoKind`] and additionally models Spaces: the
/// Hub CLI accepts `--repo-type space` but [`crate::reference::RepoKind`] has
/// no variant for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HfRepoType {
    Model,
    Dataset,
    Space,
}

/// One pasted `hf download` / `huggingface-cli download` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfDownloadCommand {
    pub repo_id: String,
    pub repo_type: HfRepoType,
    pub revision: Option<String>,
    pub files: Vec<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub local_dir: Option<String>,
}

/// A validated Moth job spec plus the notes the conversion wants to surface.
#[derive(Debug, Clone, PartialEq)]
pub struct HfDownloadConversion {
    pub spec: JobSpec,
    pub warnings: Vec<String>,
}

/// A parsed command plus details only the conversion needs.
struct ParsedCommand {
    command: HfDownloadCommand,
    had_token: bool,
}

/// Recognises `hf download ...` or `huggingface-cli download ...`.
///
/// Returns `None` when the text is not such a command, and also when it is one
/// but malformed - the conversion entry point reports those errors instead.
pub fn parse_hf_download_command(text: &str) -> Option<HfDownloadCommand> {
    parse_command(text)
        .and_then(Result::ok)
        .map(|parsed| parsed.command)
}

/// Converts a recognised command into a validated Moth job spec.
///
/// `Ok(None)` when the text is not an `hf download` command. A recognised
/// command that cannot be converted (an unsupported flag, a bad repository id,
/// a spec the format rejects) is an [`EngineError`].
pub fn hf_download_command_to_job_spec(
    text: &str,
) -> Result<Option<HfDownloadConversion>, EngineError> {
    let Some(parsed) = parse_command(text) else {
        return Ok(None);
    };
    let parsed = parsed?;
    convert(parsed).map(Some)
}

/// `None` when the text is not an hf download command; `Some` carries the
/// parse result for a recognised command, errors included.
fn parse_command(text: &str) -> Option<Result<ParsedCommand, EngineError>> {
    let tokens = tokenize(text);
    let mut tokens = tokens.into_iter();
    match tokens.next().as_deref() {
        Some("hf" | "huggingface-cli") => {}
        _ => return None,
    }
    if tokens.next().as_deref() != Some("download") {
        return None;
    }
    let rest: Vec<String> = tokens.collect();
    Some(parse_download_args(&rest))
}

/// Splits a command line into shell-like tokens.
///
/// Whitespace separates tokens; single and double quotes group. There are no
/// escapes, so a backslash stays a literal character (important for Windows
/// paths). Nothing is expanded or executed.
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    for character in text.chars() {
        match quote {
            Some(active) => {
                if character == active {
                    quote = None;
                } else {
                    current.push(character);
                }
            }
            None => match character {
                '\'' | '"' => {
                    quote = Some(character);
                    in_token = true;
                }
                _ if character.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(character);
                    in_token = true;
                }
            },
        }
    }
    // An unterminated quote simply runs to the end of the line; the text is
    // never executed, so leniency here costs nothing.
    if in_token {
        tokens.push(current);
    }
    tokens
}

fn parse_download_args(tokens: &[String]) -> Result<ParsedCommand, EngineError> {
    let mut repo_id: Option<String> = None;
    let mut repo_type = HfRepoType::Model;
    let mut revision: Option<String> = None;
    let mut files = Vec::new();
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    let mut local_dir: Option<String> = None;
    let mut had_token = false;

    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if token.starts_with('-') {
            let (flag, inline) = match token.split_once('=') {
                Some((flag, value)) => (flag, Some(value)),
                None => (token.as_str(), None),
            };
            match flag {
                "--include" => include.push(flag_value(tokens, &mut index, flag, inline)?),
                "--exclude" => exclude.push(flag_value(tokens, &mut index, flag, inline)?),
                "--revision" => revision = Some(flag_value(tokens, &mut index, flag, inline)?),
                "--repo-type" => {
                    repo_type = parse_repo_type(&flag_value(tokens, &mut index, flag, inline)?)?;
                }
                "--local-dir" => local_dir = Some(flag_value(tokens, &mut index, flag, inline)?),
                "--endpoint" => {
                    let endpoint = flag_value(tokens, &mut index, flag, inline)?;
                    if !is_huggingface_endpoint(&endpoint) {
                        return Err(EngineError::new(
                            ErrorCode::PreconditionFailed,
                            "Only the huggingface.co endpoint is supported; remove --endpoint or \
                             point it at huggingface.co",
                        ));
                    }
                }
                "--token" => {
                    // Consume the value and drop it: it is a secret and must
                    // never reach the parsed command, a warning or an error.
                    flag_value(tokens, &mut index, flag, inline)?;
                    had_token = true;
                }
                "--cache-dir" | "--max-workers" => {
                    flag_value(tokens, &mut index, flag, inline)?;
                }
                "--quiet" | "--force-download" => {}
                "--local-dir-use-symlinks" => {
                    // Older CLI versions took a True/False/auto value after
                    // the flag; consume it so it cannot become a file path.
                    if inline.is_none()
                        && let Some(next) = tokens.get(index + 1)
                        && matches!(
                            next.to_ascii_lowercase().as_str(),
                            "true" | "false" | "auto"
                        )
                    {
                        index += 1;
                    }
                }
                _ => return Err(unsupported_flag(flag)),
            }
        } else {
            if token.is_empty() {
                return Err(EngineError::new(
                    ErrorCode::PreconditionFailed,
                    "The hf command contains an empty argument",
                ));
            }
            if repo_id.is_none() {
                validate_repo_id(token)?;
                repo_id = Some(token.clone());
            } else {
                files.push(token.clone());
            }
        }
        index += 1;
    }

    let Some(repo_id) = repo_id else {
        return Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            "The hf command is missing a repository id",
        ));
    };

    Ok(ParsedCommand {
        command: HfDownloadCommand {
            repo_id,
            repo_type,
            revision,
            files,
            include,
            exclude,
            local_dir,
        },
        had_token,
    })
}

/// Reads one flag value: inline (`--flag=value`) or the next token.
///
/// A following token that starts with `-` is another flag, never a value, so
/// a mistyped command fails instead of eating the next option.
fn flag_value(
    tokens: &[String],
    index: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String, EngineError> {
    let value = match inline {
        Some(value) => value.to_string(),
        None => {
            *index += 1;
            match tokens.get(*index) {
                Some(value) if !value.starts_with('-') => value.clone(),
                _ => return Err(missing_value(flag)),
            }
        }
    };
    if value.is_empty() {
        return Err(missing_value(flag));
    }
    Ok(value)
}

fn missing_value(flag: &str) -> EngineError {
    EngineError::new(
        ErrorCode::PreconditionFailed,
        format!("Missing value for hf flag: {flag}"),
    )
}

fn unsupported_flag(flag: &str) -> EngineError {
    EngineError::new(
        ErrorCode::PreconditionFailed,
        format!("Unsupported hf flag: {flag}"),
    )
}

fn parse_repo_type(value: &str) -> Result<HfRepoType, EngineError> {
    match value {
        "model" => Ok(HfRepoType::Model),
        "dataset" => Ok(HfRepoType::Dataset),
        "space" => Ok(HfRepoType::Space),
        _ => Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            format!("Unsupported hf --repo-type: {value} (expected model, dataset or space)"),
        )),
    }
}

/// True for `huggingface.co` (optionally with a scheme or a `www.` prefix).
fn is_huggingface_endpoint(endpoint: &str) -> bool {
    let trimmed = endpoint.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let host = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host == "huggingface.co" || host == "www.huggingface.co"
}

fn validate_repo_id(repo_id: &str) -> Result<(), EngineError> {
    let invalid = |message: &str| {
        Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            format!("The Hugging Face repository id {message}"),
        ))
    };
    if repo_id.chars().count() > MAX_REPO_ID_LENGTH {
        return invalid(&format!("is longer than {MAX_REPO_ID_LENGTH} characters"));
    }
    if repo_id.contains('\0') {
        return invalid("contains a NUL character");
    }
    if repo_id.chars().any(char::is_whitespace) {
        return invalid("must not contain whitespace");
    }
    let mut segments = repo_id.split('/');
    let (Some(owner), Some(name), None) = (segments.next(), segments.next(), segments.next())
    else {
        return invalid("must be owner/name (exactly one slash)");
    };
    if owner.is_empty() || name.is_empty() {
        return invalid("must have non-empty owner and name segments");
    }
    Ok(())
}

fn convert(parsed: ParsedCommand) -> Result<HfDownloadConversion, EngineError> {
    let ParsedCommand { command, had_token } = parsed;
    let mut warnings = Vec::new();
    if had_token {
        warnings.push(TOKEN_IGNORED_WARNING.to_string());
    }

    let mut destination = None;
    if let Some(dir) = &command.local_dir {
        match classify_local_dir(dir) {
            LocalDir::Safe(path) => destination = Some(path),
            LocalDir::Outside => warnings.push(format!(
                "--local-dir '{dir}' is outside Moth's download folder; the files go to the \
                 configured download directory."
            )),
            LocalDir::Unsafe => warnings.push(format!("Ignored unsafe --local-dir '{dir}'.")),
        }
    }

    let mut source = match command.repo_type {
        HfRepoType::Model => format!("https://huggingface.co/{}", command.repo_id),
        HfRepoType::Dataset => format!("https://huggingface.co/datasets/{}", command.repo_id),
        HfRepoType::Space => format!("https://huggingface.co/spaces/{}", command.repo_id),
    };
    if let Some(revision) = &command.revision {
        source.push_str("/tree/");
        source.push_str(revision);
    }

    let spec = JobSpec {
        spec: JOB_SPEC_VERSION,
        jobs: vec![JobSpecEntry {
            source,
            select: PathSelection {
                include: command.include,
                exclude: command.exclude,
                focus: command.files,
            },
            options: SpecOptions {
                destination,
                ..SpecOptions::default()
            },
            plan: None,
        }],
    };

    // Round-trip through the real parser so the output is guaranteed to be a
    // spec the rest of Moth accepts, not merely one this module believes in.
    let text = serde_json::to_string(&spec).map_err(|error| {
        EngineError::new(
            ErrorCode::Internal,
            "Could not serialize the Moth spec built from the hf command",
        )
        .with_source(error)
    })?;
    let spec = parse_job_spec(&text).map_err(|error| {
        EngineError::new(
            ErrorCode::PreconditionFailed,
            format!(
                "The hf command produced an invalid Moth spec: {}",
                error.message
            ),
        )
    })?;
    Ok(HfDownloadConversion { spec, warnings })
}

/// How a `--local-dir` value relates to Moth's download folder.
enum LocalDir {
    /// A relative path that is safe to use as the destination.
    Safe(String),
    /// Absolute, or rooted at a drive - outside the download folder.
    Outside,
    /// Relative but unsafe (traversal, drive/stream separator, bad segment).
    Unsafe,
}

fn classify_local_dir(dir: &str) -> LocalDir {
    let trimmed = dir.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.chars().count() > MAX_DESTINATION_LENGTH
    {
        return LocalDir::Unsafe;
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return LocalDir::Outside;
    }
    let segments: Vec<&str> = trimmed.split(['/', '\\']).collect();
    if segments
        .first()
        .is_some_and(|first| has_drive_letter(first))
    {
        return LocalDir::Outside;
    }
    for segment in &segments {
        // Windows strips trailing dots and spaces, so judge the name the
        // filesystem would actually create.
        let windows_name = segment.trim_end_matches([' ', '.']);
        if *segment == "." || *segment == ".." || windows_name == "." || windows_name == ".." {
            return LocalDir::Unsafe;
        }
        if windows_name.is_empty() && !segment.is_empty() {
            return LocalDir::Unsafe;
        }
        if segment.contains(':') {
            return LocalDir::Unsafe;
        }
    }
    LocalDir::Safe(trimmed.to_string())
}

fn has_drive_letter(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[cfg(test)]
mod tests {
    use super::*;
    use moth_core::job_spec::select_paths;

    fn convert(text: &str) -> HfDownloadConversion {
        hf_download_command_to_job_spec(text)
            .expect("the command should not fail")
            .expect("the text should be an hf download command")
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn reject(text: &str) -> EngineError {
        hf_download_command_to_job_spec(text).expect_err("the command should be rejected")
    }

    #[test]
    fn modern_and_legacy_forms_parse() {
        for text in [
            "hf download owner/repo",
            "huggingface-cli download owner/repo",
            "  hf\n download \n owner/repo  ",
        ] {
            let command =
                parse_hf_download_command(text).unwrap_or_else(|| panic!("{text:?} should parse"));
            assert_eq!(command.repo_id, "owner/repo");
            assert_eq!(command.repo_type, HfRepoType::Model);
            assert_eq!(command.revision, None);
            assert!(command.files.is_empty());
            assert!(command.include.is_empty());
            assert!(command.exclude.is_empty());
            assert_eq!(command.local_dir, None);
        }
    }

    #[test]
    fn non_commands_return_none() {
        for text in [
            "",
            "hello",
            "hf",
            "hf upload owner/repo",
            "Hf download owner/repo",
            "https://huggingface.co/owner/repo",
            "{}",
        ] {
            assert_eq!(parse_hf_download_command(text), None, "{text:?}");
            assert_eq!(
                hf_download_command_to_job_spec(text).expect("not an error"),
                None,
                "{text:?}"
            );
        }
    }

    #[test]
    fn quoted_globs_and_repeated_include_accumulate() {
        let command = parse_hf_download_command(
            r#"hf download owner/repo --include "*.safetensors" --include '*.json' --exclude "training/**""#,
        )
        .expect("should parse");
        assert_eq!(command.include, ["*.safetensors", "*.json"]);
        assert_eq!(command.exclude, ["training/**"]);
        assert!(command.files.is_empty());
    }

    #[test]
    fn comma_separated_include_is_one_pattern() {
        let command =
            parse_hf_download_command("hf download owner/repo --include '*.bin,*.txt'").unwrap();
        assert_eq!(command.include, ["*.bin,*.txt"]);
    }

    #[test]
    fn positional_files_become_the_focus_list() {
        let command = parse_hf_download_command(
            "hf download owner/repo config.json \"sub dir/model.bin\" weights.safetensors",
        )
        .unwrap();
        assert_eq!(
            command.files,
            ["config.json", "sub dir/model.bin", "weights.safetensors"]
        );
    }

    #[test]
    fn revision_is_appended_to_the_source() {
        let conversion = convert("hf download owner/repo --revision v1.0");
        assert_eq!(
            conversion.spec.jobs[0].source,
            "https://huggingface.co/owner/repo/tree/v1.0"
        );
    }

    #[test]
    fn repo_types_build_the_right_source_urls() {
        let dataset = convert("hf download owner/repo --repo-type dataset --revision dev");
        assert_eq!(
            dataset.spec.jobs[0].source,
            "https://huggingface.co/datasets/owner/repo/tree/dev"
        );
        let space = convert("hf download owner/repo --repo-type space");
        assert_eq!(
            space.spec.jobs[0].source,
            "https://huggingface.co/spaces/owner/repo"
        );
        let model = convert("hf download owner/repo --repo-type model");
        assert_eq!(
            model.spec.jobs[0].source,
            "https://huggingface.co/owner/repo"
        );
    }

    #[test]
    fn relative_local_dir_becomes_the_destination() {
        let conversion = convert("hf download owner/repo --local-dir models/x");
        assert_eq!(
            conversion.spec.jobs[0].options.destination.as_deref(),
            Some("models/x")
        );
        assert!(conversion.warnings.is_empty());
    }

    #[test]
    fn quoted_local_dir_keeps_its_spaces() {
        let conversion = convert("hf download owner/repo --local-dir \"my models/x\"");
        assert_eq!(
            conversion.spec.jobs[0].options.destination.as_deref(),
            Some("my models/x")
        );
    }

    #[test]
    fn absolute_local_dir_is_warned_and_dropped() {
        for dir in [r"C:\models\x", "/mnt/models", r"\\server\share"] {
            let conversion = convert(&format!("hf download owner/repo --local-dir '{dir}'"));
            assert_eq!(conversion.spec.jobs[0].options.destination, None);
            assert_eq!(conversion.warnings.len(), 1);
            assert!(
                conversion.warnings[0].contains("outside Moth's download folder"),
                "unexpected warning: {}",
                conversion.warnings[0]
            );
        }
    }

    #[test]
    fn unsafe_local_dir_is_warned_and_dropped() {
        for dir in [
            "models/../escape",
            "models/./here",
            "models/C:x",
            "..",
            "a/.. ",
        ] {
            let conversion = convert(&format!("hf download owner/repo --local-dir '{dir}'"));
            assert_eq!(conversion.spec.jobs[0].options.destination, None, "{dir}");
            assert_eq!(conversion.warnings.len(), 1, "{dir}");
            assert!(
                conversion.warnings[0].contains("unsafe --local-dir"),
                "{dir}: {}",
                conversion.warnings[0]
            );
        }
    }

    #[test]
    fn token_values_never_appear_in_output() {
        const SECRET: &str = "hf_SUPERSECRETTOKEN123";
        for text in [
            format!("hf download owner/repo --token {SECRET}"),
            format!("hf download owner/repo --token={SECRET}"),
            format!("hf download owner/repo --token {SECRET} --mystery"),
            format!("hf download owner/repo --token={SECRET} --repo-type=nope"),
        ] {
            match hf_download_command_to_job_spec(&text) {
                Ok(Some(conversion)) => {
                    let debug = format!("{conversion:?}");
                    let warnings = conversion.warnings.join("\n");
                    assert!(!debug.contains(SECRET), "debug leaked the token");
                    assert!(!warnings.contains(SECRET), "warnings leaked the token");
                }
                Ok(None) => panic!("{text:?} should be recognised"),
                Err(error) => {
                    let debug = format!("{error:?}");
                    assert!(!error.message.contains(SECRET), "error leaked the token");
                    assert!(!debug.contains(SECRET), "error debug leaked the token");
                }
            }
            let parsed = format!("{:?}", parse_hf_download_command(&text));
            assert!(!parsed.contains(SECRET), "parsed command leaked the token");
        }
    }

    #[test]
    fn token_adds_the_credential_manager_warning() {
        let conversion = convert("hf download owner/repo --token abc123");
        assert_eq!(conversion.warnings.len(), 1);
        assert!(conversion.warnings[0].contains("Windows Credential Manager"));
    }

    #[test]
    fn unknown_and_short_flags_fail_loudly() {
        for (text, flag) in [
            ("hf download owner/repo --mystery value", "--mystery"),
            ("hf download owner/repo -h", "-h"),
            ("hf download owner/repo --help", "--help"),
        ] {
            let error = reject(text);
            assert_eq!(error.code, ErrorCode::PreconditionFailed);
            assert_eq!(error.message, format!("Unsupported hf flag: {flag}"));
        }
    }

    #[test]
    fn missing_flag_values_are_errors() {
        for text in [
            "hf download owner/repo --include",
            "hf download owner/repo --revision",
            "hf download owner/repo --token",
            "hf download owner/repo --local-dir",
        ] {
            let error = reject(text);
            assert!(
                error.message.starts_with("Missing value for hf flag:"),
                "{text:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn repository_ids_must_be_owner_name() {
        for repo in [
            "ownerrepo",
            "owner/repo/extra",
            "owner/",
            "/repo",
            "owner repo/x",
        ] {
            let error = reject(&format!("hf download {repo}"));
            assert_eq!(error.code, ErrorCode::PreconditionFailed, "{repo:?}");
            assert!(
                error.message.contains("repository id"),
                "{repo:?}: {}",
                error.message
            );
            assert_eq!(
                parse_hf_download_command(&format!("hf download {repo}")),
                None
            );
        }
    }

    #[test]
    fn flag_equals_value_forms_parse() {
        let command = parse_hf_download_command(
            "hf download owner/repo --revision=dev --repo-type=dataset --include=*.bin \
             --exclude=tmp/** --local-dir=models/x --token=abc --quiet",
        )
        .unwrap();
        assert_eq!(command.revision.as_deref(), Some("dev"));
        assert_eq!(command.repo_type, HfRepoType::Dataset);
        assert_eq!(command.include, ["*.bin"]);
        assert_eq!(command.exclude, ["tmp/**"]);
        assert_eq!(command.local_dir.as_deref(), Some("models/x"));
        assert!(command.files.is_empty());
    }

    #[test]
    fn known_flags_are_consumed_without_warnings() {
        let conversion = convert(
            r"hf download owner/repo --quiet --force-download --cache-dir C:\cache --max-workers 8 --local-dir-use-symlinks False --endpoint https://huggingface.co",
        );
        assert_eq!(conversion.spec.jobs[0].select, PathSelection::default());
        assert_eq!(conversion.spec.jobs[0].options, SpecOptions::default());
        assert!(conversion.warnings.is_empty());
    }

    #[test]
    fn only_the_huggingface_endpoint_is_accepted() {
        for endpoint in ["https://hf-mirror.com", "http://example.com/hf"] {
            let error = reject(&format!("hf download owner/repo --endpoint {endpoint}"));
            assert!(
                error.message.contains("huggingface.co"),
                "{endpoint}: {}",
                error.message
            );
        }
    }

    #[test]
    fn whole_repository_needs_no_selection() {
        let conversion = convert("hf download owner/repo");
        let entry = &conversion.spec.jobs[0];
        assert_eq!(entry.source, "https://huggingface.co/owner/repo");
        assert_eq!(entry.select, PathSelection::default());
        assert_eq!(entry.options, SpecOptions::default());
        assert!(conversion.warnings.is_empty());
    }

    #[test]
    fn produced_spec_reparses_and_selects_the_expected_paths() {
        let conversion = convert(
            r#"hf download owner/repo --include "*.safetensors" --include "*.json" --exclude "training/**""#,
        );
        let text = serde_json::to_string(&conversion.spec).expect("spec serializes");
        let spec = parse_job_spec(&text).expect("the produced spec re-parses");
        assert_eq!(spec.jobs[0].source, "https://huggingface.co/owner/repo");

        let paths = strings(&[
            "model.safetensors",
            "training/step.safetensors",
            "config.json",
            "notes.md",
            "sub/weights.safetensors",
        ]);
        let selection = select_paths(&paths, &spec.jobs[0].select);
        assert_eq!(
            selection.selected,
            strings(&[
                "model.safetensors",
                "config.json",
                "sub/weights.safetensors"
            ])
        );
        assert_eq!(selection.excluded, strings(&["training/step.safetensors"]));
    }

    #[test]
    fn focused_files_win_over_excludes() {
        let conversion = convert(r#"hf download owner/repo --exclude "*.bin" keep.bin"#);
        let text = serde_json::to_string(&conversion.spec).unwrap();
        let spec = parse_job_spec(&text).unwrap();
        let paths = strings(&["keep.bin", "drop.bin", "other.txt"]);
        let selection = select_paths(&paths, &spec.jobs[0].select);
        assert_eq!(selection.selected, strings(&["keep.bin", "other.txt"]));
        assert_eq!(selection.excluded, strings(&["drop.bin"]));
    }

    #[test]
    fn unsupported_repo_type_is_an_error() {
        let error = reject("hf download owner/repo --repo-type modelx");
        assert!(error.message.contains("--repo-type"));
    }
}
