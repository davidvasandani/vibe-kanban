//! Which release is this process, and which repository did it come from?
//!
//! The answer comes from the immutable `release.json` shipped next to the
//! binary (`build-<id>/release.json`, beside `build-<id>/bin/remote`), with
//! explicit environment overrides. Everything here is pure so it can be
//! unit-tested without a filesystem or network.

use serde_json::Value;

/// Lowercase `owner/repo` for a github.com URL, e.g. a pull request URL
/// (`https://github.com/o/r/pull/7`) or an Actions run URL
/// (`https://github.com/o/r/actions/runs/1`). `None` for any other host.
pub fn github_repo_from_url(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host != "github.com" && host != "www.github.com" {
        return None;
    }
    let mut segments = url.path_segments()?.filter(|s| !s.is_empty());
    let owner = segments.next()?;
    let repo = segments.next()?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    normalize_repo(&format!("{owner}/{repo}"))
}

/// The pull request number in a github.com PR URL
/// (`https://github.com/o/r/pull/7` → 7).
pub fn github_pr_number_from_url(raw: &str) -> Option<i64> {
    let url = url::Url::parse(raw.trim()).ok()?;
    github_repo_from_url(raw)?;
    let mut segments = url.path_segments()?.filter(|s| !s.is_empty()).skip(2);
    match (segments.next(), segments.next()) {
        (Some("pull"), Some(number)) => number.parse().ok(),
        _ => None,
    }
}

/// Validate and lowercase an `owner/repo` string.
pub fn normalize_repo(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (owner, repo) = raw.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !valid(owner) || !valid(repo) {
        return None;
    }
    Some(format!(
        "{}/{}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    ))
}

pub fn is_full_sha(raw: &str) -> bool {
    raw.len() == 40 && raw.chars().all(|c| c.is_ascii_hexdigit())
}

/// The running release: the repository it was built from and its commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseIdentity {
    /// Lowercase `owner/repo`.
    pub repository: String,
    /// Full 40-hex lowercase commit sha.
    pub sha: String,
}

impl ReleaseIdentity {
    /// Resolve from optional env overrides and the parsed manifest.
    /// Precedence: override > manifest `repository` > manifest `run_url`
    /// (repository); override > manifest `sha` (sha). Returns `None` unless
    /// both parts are present and valid: a partial identity must not gate.
    pub fn resolve(
        repository_override: Option<&str>,
        sha_override: Option<&str>,
        manifest: Option<&Value>,
    ) -> Option<Self> {
        let manifest_str = |key: &str| {
            manifest
                .and_then(|m| m.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };

        let repository = match repository_override.filter(|s| !s.trim().is_empty()) {
            Some(value) => normalize_repo(value)?,
            None => manifest_str("repository")
                .and_then(|r| normalize_repo(&r))
                .or_else(|| manifest_str("run_url").and_then(|u| github_repo_from_url(&u)))?,
        };

        let sha = sha_override
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string())
            .or_else(|| manifest_str("sha"))?
            .to_ascii_lowercase();
        if !is_full_sha(&sha) {
            return None;
        }

        Some(Self { repository, sha })
    }
}

/// Map a GitHub compare `status` for `{merge_sha}...{release_sha}` to
/// "is the merge commit contained in the release". `ahead` means the release
/// is ahead of the merge commit (the merge is an ancestor); `identical` means
/// it is the release commit. Anything else (`behind`, `diverged`, unknown)
/// is treated as not contained.
pub fn compare_status_includes(status: &str) -> bool {
    matches!(status, "ahead" | "identical")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SHA: &str = "6968dda71ebf9f2e091d23844e5f2cfab288c616";

    #[test]
    fn parses_pull_request_and_run_urls() {
        assert_eq!(
            github_repo_from_url("https://github.com/DavidVasandani/Vibe-Kanban/pull/428"),
            Some("davidvasandani/vibe-kanban".into())
        );
        assert_eq!(
            github_repo_from_url("https://github.com/o/r/actions/runs/123"),
            Some("o/r".into())
        );
        assert_eq!(
            github_repo_from_url("https://github.com/o/r.git"),
            Some("o/r".into())
        );
        assert_eq!(github_repo_from_url("https://gitlab.com/o/r/pull/1"), None);
        assert_eq!(github_repo_from_url("https://github.com/o"), None);
        assert_eq!(github_repo_from_url("not a url"), None);
    }

    #[test]
    fn parses_pull_request_number() {
        assert_eq!(
            github_pr_number_from_url("https://github.com/o/r/pull/428"),
            Some(428)
        );
        assert_eq!(
            github_pr_number_from_url("https://github.com/o/r/pull/428/files"),
            Some(428)
        );
        assert_eq!(
            github_pr_number_from_url("https://github.com/o/r/issues/1"),
            None
        );
        assert_eq!(
            github_pr_number_from_url("https://gitlab.com/o/r/pull/1"),
            None
        );
    }

    #[test]
    fn resolves_from_manifest_repository_key() {
        let manifest = json!({"sha": SHA, "repository": "Owner/Repo",
                              "run_url": "https://github.com/other/thing/actions/runs/1"});
        assert_eq!(
            ReleaseIdentity::resolve(None, None, Some(&manifest)),
            Some(ReleaseIdentity {
                repository: "owner/repo".into(),
                sha: SHA.into()
            })
        );
    }

    #[test]
    fn falls_back_to_run_url_for_existing_releases() {
        let manifest = json!({"sha": SHA, "run_url": "https://github.com/o/r/actions/runs/1"});
        let id = ReleaseIdentity::resolve(None, None, Some(&manifest)).unwrap();
        assert_eq!(id.repository, "o/r");
    }

    #[test]
    fn env_overrides_win() {
        let manifest = json!({"sha": SHA, "repository": "o/r"});
        let other = "a".repeat(40);
        let id = ReleaseIdentity::resolve(Some("x/y"), Some(&other), Some(&manifest)).unwrap();
        assert_eq!(id.repository, "x/y");
        assert_eq!(id.sha, other);
    }

    #[test]
    fn partial_or_invalid_identity_is_none() {
        // local-build.sh releases carry no repository or run_url.
        assert_eq!(
            ReleaseIdentity::resolve(None, None, Some(&json!({"sha": SHA}))),
            None
        );
        // short sha (e.g. the server's embedded VK_GIT_SHA) is not enough.
        assert_eq!(
            ReleaseIdentity::resolve(Some("o/r"), Some("6968dda7"), None),
            None
        );
        assert_eq!(ReleaseIdentity::resolve(Some("o/r"), None, None), None);
        assert_eq!(ReleaseIdentity::resolve(Some("bad"), Some(SHA), None), None);
    }

    #[test]
    fn compare_status_mapping() {
        assert!(compare_status_includes("ahead"));
        assert!(compare_status_includes("identical"));
        assert!(!compare_status_includes("behind"));
        assert!(!compare_status_includes("diverged"));
        assert!(!compare_status_includes(""));
    }
}
