//! Ported from `test/unit/huggingFace.test.ts` plus the URL edge cases the
//! TypeScript parser relies on.

use moth_huggingface::{RepoKind, api_base, file_url, parse_repo_url, repo_url};

#[test]
fn parses_dataset_and_model_repository_urls() {
    let dataset = parse_repo_url("https://huggingface.co/datasets/Vyber07/cyber-security").unwrap();
    assert_eq!(dataset.kind, RepoKind::Dataset);
    assert_eq!(dataset.owner, "Vyber07");
    assert_eq!(dataset.repo, "cyber-security");
    assert_eq!(dataset.revision, "main");
    assert_eq!(dataset.tree_path, "");

    let model = parse_repo_url("https://huggingface.co/openbmb/MiniCPM5-2B-GGUF").unwrap();
    assert_eq!(model.kind, RepoKind::Model);
    assert_eq!(model.owner, "openbmb");
    assert_eq!(model.repo, "MiniCPM5-2B-GGUF");
}

#[test]
fn parses_the_models_prefix() {
    let model = parse_repo_url("https://huggingface.co/models/microsoft/phi-4").unwrap();
    assert_eq!(model.kind, RepoKind::Model);
    assert_eq!(model.owner, "microsoft");
    assert_eq!(model.repo, "phi-4");
}

#[test]
fn keeps_the_revision_and_folder_path_from_a_tree_url() {
    let reference =
        parse_repo_url("https://huggingface.co/datasets/a/b/tree/dev/nested/folder").unwrap();
    assert_eq!(reference.revision, "dev");
    assert_eq!(reference.tree_path, "nested/folder");
}

#[test]
fn parses_resolve_and_blob_urls() {
    let resolve =
        parse_repo_url("https://huggingface.co/a/b/resolve/v1.0/sub/dir/file.bin").unwrap();
    assert_eq!(resolve.revision, "v1.0");
    assert_eq!(resolve.tree_path, "sub/dir/file.bin");

    let blob = parse_repo_url("https://huggingface.co/a/b/blob/main/config.json").unwrap();
    assert_eq!(blob.revision, "main");
    assert_eq!(blob.tree_path, "config.json");
}

#[test]
fn accepts_www_and_trailing_dot_hosts() {
    assert!(parse_repo_url("https://www.huggingface.co/a/b").is_some());
    assert!(parse_repo_url("https://huggingface.co./a/b").is_some());
    assert!(parse_repo_url("https://WWW.HuggingFace.CO/a/b").is_some());
    assert!(parse_repo_url("http://huggingface.co/a/b").is_some());
}

#[test]
fn rejects_lookalike_hosts() {
    for raw in [
        "https://example.com/a/b",
        "https://huggingface.co.evil.example/a/b",
        "https://evilhuggingface.co/a/b",
        "https://hf.co/a/b",
        "https://huggingface.com/a/b",
    ] {
        assert_eq!(parse_repo_url(raw), None, "{raw}");
    }
}

#[test]
fn rejects_non_http_urls() {
    for raw in [
        "ftp://huggingface.co/a/b",
        "file:///a/b",
        "javascript:alert(1)",
        "huggingface.co/a/b",
    ] {
        assert_eq!(parse_repo_url(raw), None, "{raw}");
    }
}

#[test]
fn rejects_traversal_segments_before_normalisation() {
    for raw in [
        "https://huggingface.co/a/b/tree/main/../../etc",
        "https://huggingface.co/a/b/tree/main/%2e%2e/etc",
        "https://huggingface.co/a/b/tree/main/%2E%2E/etc",
        "https://huggingface.co/a/b/tree/main/%2e./etc",
        "https://huggingface.co/a/b/tree/main/.%2e/etc",
        "https://huggingface.co/a/../b",
        "https://huggingface.co/a/b/./tree",
    ] {
        assert_eq!(parse_repo_url(raw), None, "{raw}");
    }
}

#[test]
fn ignores_traversal_in_the_query_string() {
    let reference = parse_repo_url("https://huggingface.co/a/b?next=/../etc").unwrap();
    assert_eq!(reference.owner, "a");
    assert_eq!(reference.repo, "b");
}

#[test]
fn rejects_unsafe_path_segments() {
    for raw in [
        "https://huggingface.co/a%20b/c",
        "https://huggingface.co/a/b%2Fc",
        "https://huggingface.co/a/b/tree/main/..%2fetc",
        "https://huggingface.co/a/b/tree/main/%20",
    ] {
        assert_eq!(parse_repo_url(raw), None, "{raw}");
    }
}

#[test]
fn rejects_incomplete_repository_urls() {
    for raw in [
        "https://huggingface.co",
        "https://huggingface.co/",
        "https://huggingface.co/only-owner",
        "https://huggingface.co/datasets/only-owner",
    ] {
        assert_eq!(parse_repo_url(raw), None, "{raw}");
    }
}

#[test]
fn defaults_the_revision_to_main() {
    let reference = parse_repo_url("https://huggingface.co/a/b/tree").unwrap();
    assert_eq!(reference.revision, "main");
    assert_eq!(reference.tree_path, "");
}

#[test]
fn keeps_the_normalised_source_url() {
    let reference = parse_repo_url("  https://huggingface.co/a/b/  ").unwrap();
    assert_eq!(reference.source_url, "https://huggingface.co/a/b/");
}

#[test]
fn builds_repo_urls_and_round_trips() {
    let reference =
        parse_repo_url("https://huggingface.co/datasets/a/b/tree/dev/nested/folder").unwrap();
    assert_eq!(
        repo_url(&reference),
        "https://huggingface.co/datasets/a/b/tree/dev/nested/folder"
    );
    assert_eq!(parse_repo_url(&repo_url(&reference)).unwrap(), reference);

    let root = parse_repo_url("https://huggingface.co/a/b").unwrap();
    assert_eq!(repo_url(&root), "https://huggingface.co/a/b/tree/main");
    let round_trip = parse_repo_url(&repo_url(&root)).unwrap();
    assert_eq!(round_trip.kind, root.kind);
    assert_eq!(round_trip.owner, root.owner);
    assert_eq!(round_trip.repo, root.repo);
    assert_eq!(round_trip.revision, "main");
    assert_eq!(round_trip.tree_path, "");
}

#[test]
fn builds_revision_pinned_file_urls() {
    let reference = parse_repo_url("https://huggingface.co/datasets/a/b/tree/dev/folder").unwrap();
    assert_eq!(
        file_url(&reference, "folder/file name.jsonl").unwrap(),
        "https://huggingface.co/datasets/a/b/resolve/dev/folder/file%20name.jsonl"
    );
    assert_eq!(
        file_url(&reference, "/folder//weights.gguf").unwrap(),
        "https://huggingface.co/datasets/a/b/resolve/dev/folder/weights.gguf"
    );
}

#[test]
fn file_url_requires_a_path() {
    let reference = parse_repo_url("https://huggingface.co/a/b").unwrap();
    let error = file_url(&reference, "///").unwrap_err();
    assert!(error.message.contains("file path is required"));
}

#[test]
fn builds_api_base_urls() {
    let model = parse_repo_url("https://huggingface.co/a/b").unwrap();
    assert_eq!(api_base(&model), "https://huggingface.co/api/models/a/b");
    let dataset = parse_repo_url("https://huggingface.co/datasets/a/b").unwrap();
    assert_eq!(
        api_base(&dataset),
        "https://huggingface.co/api/datasets/a/b"
    );
}
