//! File classification for Hugging Face tree entries.
//!
//! Quantization and shard values are inferred from names only; they are never
//! presented as provider truth.

use serde::{Deserialize, Serialize};

/// How the file is stored on the Hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileStorage {
    Git,
    Lfs,
    Xet,
}

/// Shard position inferred from a `NNNNN-of-MMMMM` filename marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Shard {
    pub index: u32,
    pub total: u32,
}

/// One file in a repository folder listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub extension: String,
    pub storage: FileStorage,
    /// Only set when the provider supplied a well-formed SHA-256.
    pub lfs_oid: Option<String>,
    pub xet_hash: Option<String>,
    /// Inferred from the filename, never provider truth.
    pub quantization: Option<String>,
    pub shard: Option<Shard>,
}

/// One subdirectory in a repository folder listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    pub path: String,
    pub name: String,
}

/// Quick selection presets used by the browser UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    All,
    Weights,
    Configs,
    Data,
    Small,
}

const WEIGHT_EXTENSIONS: &[&str] = &[
    "gguf",
    "safetensors",
    "bin",
    "pt",
    "pth",
    "onnx",
    "mlmodel",
    "h5",
    "tflite",
];
const CONFIG_EXTENSIONS: &[&str] = &[
    "json", "jsonl", "md", "txt", "yaml", "yml", "model", "vocab", "tiktoken",
];
const DATA_EXTENSIONS: &[&str] = &["parquet", "csv", "tsv", "arrow", "jsonl", "ndjson"];

/// Splits a name into runs of ASCII word characters, the same word boundaries
/// JavaScript's `\b` uses.
fn word_runs(name: &str) -> Vec<&str> {
    let bytes = name.as_bytes();
    let mut runs = Vec::new();
    let mut start = None;
    for (index, &byte) in bytes.iter().enumerate() {
        let is_word = byte.is_ascii_alphanumeric() || byte == b'_';
        match (is_word, start) {
            (true, None) => start = Some(index),
            (false, Some(from)) => {
                runs.push(&name[from..index]);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        runs.push(&name[from..]);
    }
    runs
}

fn digits(bytes: &[u8], mut index: usize) -> Option<usize> {
    let start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    (index > start).then_some(index)
}

fn alphanumerics(bytes: &[u8], mut index: usize) -> Option<usize> {
    let start = index;
    while index < bytes.len() && bytes[index].is_ascii_alphanumeric() {
        index += 1;
    }
    (index > start).then_some(index)
}

/// Matches the whole word run against the TypeScript quantization pattern.
fn matches_quantization(run: &str) -> bool {
    let upper = run.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    if upper.starts_with("IQ")
        && digits(bytes, 2).is_some_and(|index| {
            bytes.get(index) == Some(&b'_') && alphanumerics(bytes, index + 1) == Some(bytes.len())
        })
    {
        return true;
    }
    if upper.starts_with('Q') {
        if let Some(index) = digits(bytes, 1) {
            if bytes.get(index) == Some(&b'_')
                && alphanumerics(bytes, index + 1) == Some(bytes.len())
            {
                return true;
            }
            if bytes.get(index..index + 2) == Some(b"_K") && index + 2 == bytes.len() {
                return true;
            }
            if index == bytes.len() {
                return true;
            }
        }
    }
    matches!(upper.as_str(), "F16" | "F32" | "BF16")
}

/// Infers a quantization label such as `Q8_0` or `BF16` from a filename.
pub fn infer_quantization(name: &str) -> Option<String> {
    word_runs(name)
        .into_iter()
        .find(|run| matches_quantization(run))
        .map(|run| run.to_ascii_uppercase())
}

/// Infers a shard index/total from a `NNNNN-of-MMMMM` marker in the basename.
pub fn infer_shard(path: &str) -> Option<Shard> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let bytes = name.as_bytes();
    for index in 0..bytes.len() {
        if index + 4 > bytes.len() || !bytes[index..index + 4].eq_ignore_ascii_case(b"-of-") {
            continue;
        }
        let mut start = index;
        while start > 0 && bytes[start - 1].is_ascii_digit() {
            start -= 1;
        }
        let mut end = index + 4;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if start == index || end == index + 4 {
            continue;
        }
        // The first marker with digits on both sides is the one the regex
        // would have matched; an out-of-range pair means "no shard".
        let shard = name[start..index]
            .parse::<u32>()
            .ok()
            .zip(name[index + 4..end].parse::<u32>().ok())
            .and_then(|(index, total)| {
                (index >= 1 && total >= 1 && index <= total).then_some(Shard { index, total })
            });
        return shard;
    }
    None
}

/// Applies a selection preset to a file.
pub fn matches_preset(preset: Preset, file: &RepoFile) -> bool {
    match preset {
        Preset::All => true,
        Preset::Small => file.size <= 100 * 1024 * 1024,
        Preset::Weights => {
            WEIGHT_EXTENSIONS.contains(&file.extension.as_str()) || file.quantization.is_some()
        }
        Preset::Configs => CONFIG_EXTENSIONS.contains(&file.extension.as_str()),
        Preset::Data => DATA_EXTENSIONS.contains(&file.extension.as_str()),
    }
}
