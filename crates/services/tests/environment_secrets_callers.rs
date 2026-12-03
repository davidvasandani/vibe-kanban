//! Local-first Connect reads are chosen per host by the resolving server. A
//! worker that called the resolver would pick its own endpoint and re-resolve
//! what the coordinator already put in the dispatch snapshot. This guard fails
//! when any other file starts calling the shared resolver.

use std::path::{Path, PathBuf};

/// Files that may name the resolver, relative to `crates/`.
const ALLOWED: [&str; 4] = [
    "services/src/services/environment_secrets.rs",
    "services/src/services/github_credentials.rs",
    "services/src/services/github_owner_tokens.rs",
    "local-deployment/src/container.rs",
];

fn rust_sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "target" && name != "node_modules" && name != ".git" {
                rust_sources(&path, found);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn only_the_coordinator_paths_call_the_secret_resolver() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut sources = Vec::new();
    rust_sources(crates, &mut sources);
    assert!(
        sources.len() > 50,
        "scan found too few sources: {}",
        sources.len()
    );

    let this_file = Path::new(file!()).file_name().unwrap();
    let callers: Vec<String> = sources
        .iter()
        .filter(|path| path.file_name() != Some(this_file))
        .filter(|path| {
            std::fs::read_to_string(path)
                .is_ok_and(|text| text.contains("resolve_environment_secrets"))
        })
        .map(|path| {
            path.strip_prefix(crates)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .filter(|path| !ALLOWED.contains(&path.as_str()))
        .collect();

    assert!(
        callers.is_empty(),
        "resolve_environment_secrets may be called only by {ALLOWED:?}; found {callers:?}. \
         Workers must use the coordinator's resolved snapshot, not choose their own Connect endpoint."
    );
}
