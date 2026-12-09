//! Ported from the inference and preset cases in `huggingFace.test.ts`.

use moth_huggingface::{
    FileStorage, Preset, RepoFile, infer_quantization, infer_shard, matches_preset,
};

fn file() -> RepoFile {
    RepoFile {
        path: "model.safetensors".to_string(),
        name: "model.safetensors".to_string(),
        size: 1024,
        extension: "safetensors".to_string(),
        storage: FileStorage::Lfs,
        lfs_oid: None,
        xet_hash: None,
        quantization: None,
        shard: None,
    }
}

#[test]
fn reads_quantization_markers_from_the_filename() {
    assert_eq!(
        infer_quantization("Spark-X2.6-4B-Q8_0.gguf").as_deref(),
        Some("Q8_0")
    );
    assert_eq!(
        infer_quantization("model-bf16.safetensors").as_deref(),
        Some("BF16")
    );
    assert_eq!(infer_quantization("model-f16.bin").as_deref(), Some("F16"));
    assert_eq!(infer_quantization("IQ4_XS.gguf").as_deref(), Some("IQ4_XS"));
    assert_eq!(infer_quantization("Q8.gguf").as_deref(), Some("Q8"));
    assert_eq!(infer_quantization("config.json"), None);
}

#[test]
fn quantization_must_end_on_a_word_boundary() {
    // The TypeScript regex cannot match across the underscore in Q4_K_M, so
    // neither do we.
    assert_eq!(infer_quantization("model-Q4_K_M.gguf"), None);
    assert_eq!(infer_quantization("abcF16"), None);
}

#[test]
fn reads_shard_markers_from_the_basename() {
    let shard = infer_shard("model-00002-of-00008.safetensors").unwrap();
    assert_eq!((shard.index, shard.total), (2, 8));

    let nested = infer_shard("folder/model-00001-of-00003.safetensors").unwrap();
    assert_eq!((nested.index, nested.total), (1, 3));

    assert_eq!(infer_shard("model.safetensors"), None);
    assert_eq!(infer_shard("model-00009-of-00008.safetensors"), None);
    assert_eq!(infer_shard("model-00000-of-00008.safetensors"), None);
    assert_eq!(
        infer_shard("model-2-of-4.gguf").map(|s| (s.index, s.total)),
        Some((2, 4))
    );
}

#[test]
fn matches_presets_by_extension_and_size() {
    assert!(matches_preset(Preset::Weights, &file()));
    assert!(matches_preset(
        Preset::Weights,
        &RepoFile {
            extension: "txt".to_string(),
            quantization: Some("Q8_0".to_string()),
            ..file()
        }
    ));
    assert!(matches_preset(
        Preset::Configs,
        &RepoFile {
            path: "config.json".to_string(),
            extension: "json".to_string(),
            ..file()
        }
    ));
    assert!(matches_preset(
        Preset::Data,
        &RepoFile {
            path: "data.parquet".to_string(),
            extension: "parquet".to_string(),
            ..file()
        }
    ));
    assert!(!matches_preset(
        Preset::Small,
        &RepoFile {
            size: 200 * 1024 * 1024,
            ..file()
        }
    ));
    assert!(matches_preset(
        Preset::Small,
        &RepoFile {
            size: 100 * 1024 * 1024,
            ..file()
        }
    ));
    assert!(matches_preset(Preset::All, &file()));
    assert!(!matches_preset(Preset::Configs, &file()));
}
