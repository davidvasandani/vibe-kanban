//! Batched PR status lookups over one GraphQL request.
//!
//! One request carries up to [`BATCH_SIZE`] aliased
//! `repository(...) { pullRequest(number:) }` fields and costs about one point
//! of the hourly allowance, where `gh pr view` per PR costs one point *and* one
//! process each. The query and the response handling are pure so they can be
//! tested without `gh`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::cli::{GhCli, GhPrResponse};
use crate::types::{
    BatchOutcome, GitHostError, PrReference, PullRequestDetail, RateLimit, is_rate_limit_message,
    parse_pr_reference,
};

/// PRs per GraphQL request.
pub(super) const BATCH_SIZE: usize = 50;

const PR_FIELDS: &str =
    "number url state mergedAt mergeCommit { oid } title baseRefName headRefName";

/// One PR to look up. `url` is the string the caller stored; results are keyed
/// by it, never by the URL GitHub echoes back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BatchItem {
    pub url: String,
    pub owner: String,
    pub repo: String,
    pub number: i64,
}

/// A GraphQL document plus its string variables (names never appear in the
/// query text).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct BatchRequest {
    pub query: String,
    pub variables: Vec<(String, String)>,
}

pub(super) fn build_request(items: &[BatchItem]) -> BatchRequest {
    let mut declarations = Vec::with_capacity(items.len() * 2);
    let mut fields = Vec::with_capacity(items.len());
    let mut variables = Vec::with_capacity(items.len() * 2);
    for (i, item) in items.iter().enumerate() {
        declarations.push(format!("$o{i}: String!, $r{i}: String!"));
        fields.push(format!(
            "p{i}: repository(owner: $o{i}, name: $r{i}) {{ pullRequest(number: {}) {{ {PR_FIELDS} }} }}",
            item.number
        ));
        variables.push((format!("o{i}"), item.owner.clone()));
        variables.push((format!("r{i}"), item.repo.clone()));
    }
    BatchRequest {
        query: format!(
            "query({}) {{ {} rateLimit {{ limit cost remaining resetAt }} }}",
            declarations.join(", "),
            fields.join(" ")
        ),
        variables,
    }
}

/// Whether `raw` is a GraphQL document carrying data (possibly with errors).
pub(super) fn has_graphql_data(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw.trim())
        .ok()
        .and_then(|value| value.get("data").map(|data| data.is_object()))
        .unwrap_or(false)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRateLimit {
    limit: i64,
    remaining: i64,
    reset_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct RawError {
    #[serde(default)]
    r#type: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    path: Vec<Value>,
}

/// What one response says about each item, plus the allowance it reports.
#[derive(Debug, Default)]
pub(super) struct ParsedBatch {
    pub results: Vec<(String, Result<PullRequestDetail, GitHostError>)>,
    pub rate_limit: Option<RateLimit>,
}

/// Map a response back onto `items`. A rate-limit refusal anywhere in the
/// document is an `Err`: nothing in it can be trusted to be complete.
pub(super) fn parse_response(raw: &str, items: &[BatchItem]) -> Result<ParsedBatch, GitHostError> {
    let doc: Value = serde_json::from_str(raw.trim()).map_err(|err| {
        GitHostError::UnexpectedOutput(format!("Failed to parse GraphQL response: {err}"))
    })?;
    let errors: Vec<RawError> = doc
        .get("errors")
        .cloned()
        .and_then(|errors| serde_json::from_value(errors).ok())
        .unwrap_or_default();
    if let Some(limited) = errors
        .iter()
        .find(|e| e.r#type.as_deref() == Some("RATE_LIMITED") || is_rate_limit_message(&e.message))
    {
        // The document may still say when the allowance returns.
        let reset_at = doc
            .get("data")
            .and_then(|data| data.get("rateLimit"))
            .cloned()
            .and_then(|value| serde_json::from_value::<RawRateLimit>(value).ok())
            .and_then(|raw| raw.reset_at);
        return Err(GitHostError::RateLimited {
            reset_at,
            message: limited.message.clone(),
        });
    }
    let data = doc.get("data").filter(|data| data.is_object());
    let Some(data) = data else {
        let detail = errors
            .first()
            .map_or_else(|| "no data".to_string(), |e| e.message.clone());
        return Err(GitHostError::PullRequest(format!(
            "GraphQL response had no data: {detail}"
        )));
    };
    let rate_limit = data
        .get("rateLimit")
        .cloned()
        .and_then(|value| serde_json::from_value::<RawRateLimit>(value).ok())
        .map(|raw| RateLimit {
            limit: raw.limit,
            remaining: raw.remaining,
            reset_at: raw.reset_at,
        });

    // Errors by alias index (`["p3", ...]`).
    let mut by_alias: HashMap<usize, &RawError> = HashMap::new();
    for error in &errors {
        if let Some(index) = error
            .path
            .first()
            .and_then(Value::as_str)
            .and_then(|alias| alias.strip_prefix('p'))
            .and_then(|n| n.parse::<usize>().ok())
        {
            by_alias.entry(index).or_insert(error);
        }
    }

    let mut results = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let alias = data.get(format!("p{i}"));
        let pr = alias
            .and_then(|repo| repo.get("pullRequest"))
            .filter(|pr| pr.is_object());
        // An error on this alias outranks whatever data came with it: a PR
        // object with a field-level error may be missing the merge commit, and
        // recording that would close the PR's polling for good.
        let result = match (by_alias.get(&i), pr) {
            (Some(error), _) => Err(missing(item, Some(error))),
            (None, Some(pr)) => serde_json::from_value::<GhPrResponse>(pr.clone())
                .map(GhCli::pr_response_to_detail)
                .map_err(|err| {
                    GitHostError::UnexpectedOutput(format!(
                        "Failed to read PR {}/{}#{}: {err}",
                        item.owner, item.repo, item.number
                    ))
                }),
            (None, None) => Err(missing(item, None)),
        };
        results.push((item.url.clone(), result));
    }
    Ok(ParsedBatch {
        results,
        rate_limit,
    })
}

fn missing(item: &BatchItem, error: Option<&RawError>) -> GitHostError {
    let what = format!("{}/{}#{}", item.owner, item.repo, item.number);
    match error {
        Some(error) => {
            let lower = error.message.to_ascii_lowercase();
            let message = format!("{what}: {}", error.message);
            // `path: ["p0", "pullRequest"]`: the repository resolved and only
            // this PR number is unknown.
            if error.r#type.as_deref() == Some("NOT_FOUND")
                && error.path.iter().any(|p| p.as_str() == Some("pullRequest"))
            {
                return GitHostError::PullRequest(message);
            }
            match error.r#type.as_deref() {
                Some("FORBIDDEN") => GitHostError::InsufficientPermissions(message),
                Some("NOT_FOUND") => GitHostError::RepoNotFoundOrNoAccess(message),
                _ if lower.contains("bad credentials") || lower.contains("unauthorized") => {
                    GitHostError::AuthFailed(message)
                }
                _ => GitHostError::PullRequest(message),
            }
        }
        // The repository resolved but the PR number does not exist.
        // Only this PR is unknown; the repository is fine, so this must not look
        // like a credential or access problem for the rest of the repository.
        None => GitHostError::PullRequest(format!("{what}: pull request not found")),
    }
}

/// Groups of PR URLs that share a host and owner (so one credential), each in
/// request-sized chunks. URLs that are not PR URLs come back as errors.
#[derive(Debug, Default)]
pub(super) struct Plan {
    pub chunks: Vec<(String, String, Vec<BatchItem>)>,
    pub invalid: Vec<(String, GitHostError)>,
}

pub(super) fn plan(pr_urls: &[String]) -> Plan {
    let mut plan = Plan::default();
    let mut groups: Vec<((String, String), Vec<BatchItem>)> = Vec::new();
    for url in pr_urls {
        match parse_pr_reference(url) {
            Ok(PrReference::Url {
                host,
                owner,
                repo,
                number,
            }) => {
                // `www.github.com` is github.com: same credential, same API.
                let host = host.to_ascii_lowercase();
                let host = if host == "www.github.com" {
                    "github.com".to_owned()
                } else {
                    host
                };
                let key = (host, owner.to_ascii_lowercase());
                let item = BatchItem {
                    url: url.clone(),
                    owner,
                    repo,
                    number,
                };
                match groups.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, items)) => items.push(item),
                    None => groups.push((key, vec![item])),
                }
            }
            Ok(_) => plan.invalid.push((
                url.clone(),
                GitHostError::PullRequest(format!("'{url}' is not a PR URL")),
            )),
            Err(error) => plan.invalid.push((url.clone(), error)),
        }
    }
    for ((host, owner), items) in groups {
        for chunk in items.chunks(BATCH_SIZE) {
            plan.chunks
                .push((host.clone(), owner.clone(), chunk.to_vec()));
        }
    }
    plan
}

/// Keep the tighter of two allowances (lower remaining share).
pub(super) fn tighter(a: Option<RateLimit>, b: Option<RateLimit>) -> Option<RateLimit> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.remaining < a.remaining { b } else { a }),
        (a, b) => a.or(b),
    }
}

impl GhCli {
    /// Look the PRs up chunk by chunk; the first rate-limit refusal ends the
    /// run, leaving later chunks unasked.
    pub(super) fn batch_pr_statuses(&self, pr_urls: &[String]) -> BatchOutcome {
        let plan = plan(pr_urls);
        let mut outcome = BatchOutcome::default();
        for (url, error) in plan.invalid {
            outcome.results.insert(url, Err(error));
        }
        for (host, owner, items) in plan.chunks {
            let parsed = self
                .graphql_pr_statuses(&host, &owner, &items)
                .map_err(GitHostError::from)
                .and_then(|raw| parse_response(&raw, &items));
            match parsed {
                Ok(parsed) => {
                    outcome.rate_limit = tighter(outcome.rate_limit, parsed.rate_limit);
                    outcome.results.extend(parsed.results);
                    // Do not spend the rest of a large pass below the floor:
                    // the PRs not yet asked stay due for after the reset.
                    if parsed.rate_limit.is_some_and(|rate| rate.below_floor()) {
                        break;
                    }
                }
                Err(error @ GitHostError::RateLimited { .. }) => {
                    outcome.rate_limited = Some(error);
                    break;
                }
                // The whole chunk failed for one reason (bad credential, no
                // access, transport): each of its PRs carries it.
                Err(error) => {
                    // A rejected credential fails every later chunk the same
                    // way; leave those PRs due instead of asking again.
                    let rejected = matches!(error, GitHostError::AuthFailed(_));
                    for item in items {
                        outcome.results.insert(item.url, Err(error.clone()));
                    }
                    if rejected {
                        break;
                    }
                }
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use db::models::merge::MergeStatus;

    use super::*;

    fn item(owner: &str, repo: &str, number: i64) -> BatchItem {
        BatchItem {
            url: format!("https://github.com/{owner}/{repo}/pull/{number}"),
            owner: owner.into(),
            repo: repo.into(),
            number,
        }
    }

    fn pr(n: i64, state: &str, merged: Option<&str>) -> String {
        let merge = merged.map_or("null".to_string(), |at| format!("\"{at}\""));
        let commit = if merged.is_some() {
            "{\"oid\":\"abc123\"}"
        } else {
            "null"
        };
        format!(
            "{{\"number\":{n},\"url\":\"https://github.com/o/r/pull/{n}\",\"state\":\"{state}\",\"mergedAt\":{merge},\"mergeCommit\":{commit},\"title\":\"t\",\"baseRefName\":\"main\",\"headRefName\":\"h\"}}"
        )
    }

    const RL: &str = "\"rateLimit\":{\"limit\":5000,\"cost\":1,\"remaining\":4321,\"resetAt\":\"2026-12-14T21:00:00Z\"}";

    #[test]
    fn query_uses_variables_and_aliases_for_every_item() {
        let items = vec![item("a", "x", 1), item("a", "y", 22)];
        let request = build_request(&items);
        assert!(
            request
                .query
                .contains("p0: repository(owner: $o0, name: $r0)")
        );
        assert!(
            request
                .query
                .contains("p1: repository(owner: $o1, name: $r1)")
        );
        assert!(request.query.contains("pullRequest(number: 22)"));
        assert!(
            request
                .query
                .contains("rateLimit { limit cost remaining resetAt }")
        );
        assert!(!request.query.contains("\"x\""), "names are variables");
        assert_eq!(
            request.variables,
            vec![
                ("o0".into(), "a".into()),
                ("r0".into(), "x".into()),
                ("o1".into(), "a".into()),
                ("r1".into(), "y".into()),
            ]
        );
    }

    #[test]
    fn results_map_back_to_the_stored_url_whatever_the_order_or_echo() {
        // GitHub echoes a canonical URL; the caller's spelling is the key.
        let mut a = item("Acme", "Repo", 7);
        a.url = "https://github.com/Acme/Repo/pull/7/".into();
        let b = item("acme", "other", 9);
        let raw = format!(
            "{{\"data\":{{\"p1\":{{\"pullRequest\":{}}},\"p0\":{{\"pullRequest\":{}}},{RL}}}}}",
            pr(9, "OPEN", None),
            pr(7, "MERGED", Some("2026-12-14T10:00:00Z")),
        );
        let parsed = parse_response(&raw, &[a.clone(), b.clone()]).unwrap();
        let by_url: HashMap<_, _> = parsed.results.into_iter().collect();
        let first = by_url[&a.url].as_ref().unwrap();
        assert_eq!(first.number, 7);
        assert!(matches!(first.status, MergeStatus::Merged));
        assert_eq!(first.merge_commit_sha.as_deref(), Some("abc123"));
        assert_eq!(
            first.merged_at.unwrap().to_rfc3339(),
            "2026-12-14T10:00:00+00:00"
        );
        let second = by_url[&b.url].as_ref().unwrap();
        assert_eq!(second.number, 9);
        assert!(matches!(second.status, MergeStatus::Open));
        let limit = parsed.rate_limit.unwrap();
        assert_eq!((limit.limit, limit.remaining), (5000, 4321));
        assert!(limit.reset_at.is_some());
    }

    #[test]
    fn closed_maps_like_gh_pr_view() {
        let items = [item("a", "b", 3)];
        let raw = format!(
            "{{\"data\":{{\"p0\":{{\"pullRequest\":{}}},{RL}}}}}",
            pr(3, "CLOSED", None)
        );
        let parsed = parse_response(&raw, &items).unwrap();
        assert!(matches!(
            parsed.results[0].1.as_ref().unwrap().status,
            MergeStatus::Closed
        ));
    }

    #[test]
    fn a_missing_repo_fails_only_its_own_item() {
        let items = [item("a", "gone", 1), item("a", "here", 2)];
        let raw = format!(
            "{{\"data\":{{\"p0\":null,\"p1\":{{\"pullRequest\":{}}},{RL}}},\"errors\":[{{\"type\":\"NOT_FOUND\",\"path\":[\"p0\"],\"message\":\"Could not resolve to a Repository with the name 'a/gone'.\"}}]}}",
            pr(2, "OPEN", None)
        );
        let parsed = parse_response(&raw, &items).unwrap();
        assert!(matches!(
            parsed.results[0].1,
            Err(GitHostError::RepoNotFoundOrNoAccess(_))
        ));
        assert!(parsed.results[1].1.is_ok());
    }

    #[test]
    fn a_missing_pull_request_does_not_look_like_an_access_failure() {
        let items = [item("a", "b", 404)];
        let raw = format!("{{\"data\":{{\"p0\":{{\"pullRequest\":null}},{RL}}}}}");
        let parsed = parse_response(&raw, &items).unwrap();
        assert!(matches!(
            parsed.results[0].1,
            Err(GitHostError::PullRequest(_))
        ));
    }

    #[test]
    fn a_not_found_on_the_pull_request_path_is_not_a_repository_failure() {
        let items = [item("a", "b", 999)];
        let raw = "{\"data\":{\"p0\":{\"pullRequest\":null}},\"errors\":[{\"type\":\"NOT_FOUND\",\"path\":[\"p0\",\"pullRequest\"],\"message\":\"Could not resolve to a PullRequest with the number of 999.\"}]}";
        let parsed = parse_response(raw, &items).unwrap();
        assert!(matches!(
            parsed.results[0].1,
            Err(GitHostError::PullRequest(_))
        ));
    }

    #[test]
    fn a_pr_with_a_field_error_is_not_trusted() {
        let items = [item("a", "b", 3)];
        let raw = format!(
            "{{\"data\":{{\"p0\":{{\"pullRequest\":{}}},{RL}}},\"errors\":[{{\"type\":\"SERVICE_UNAVAILABLE\",\"path\":[\"p0\",\"pullRequest\",\"mergeCommit\"],\"message\":\"timeout\"}}]}}",
            pr(3, "MERGED", None)
        );
        let parsed = parse_response(&raw, &items).unwrap();
        assert!(
            parsed.results[0].1.is_err(),
            "a merge without its commit is not recorded"
        );
    }

    #[test]
    fn forbidden_on_the_pull_request_field_stays_a_permission_error() {
        let items = [item("a", "b", 3)];
        let raw = "{\"data\":{\"p0\":{\"pullRequest\":null}},\"errors\":[{\"type\":\"FORBIDDEN\",\"path\":[\"p0\",\"pullRequest\"],\"message\":\"Resource not accessible\"}]}";
        let parsed = parse_response(raw, &items).unwrap();
        assert!(matches!(
            parsed.results[0].1,
            Err(GitHostError::InsufficientPermissions(_))
        ));
    }

    #[test]
    fn www_github_com_plans_as_github_com() {
        let plan = plan(&[
            "https://www.github.com/acme/r/pull/1".to_string(),
            "https://github.com/acme/r/pull/2".to_string(),
        ]);
        assert_eq!(plan.chunks.len(), 1);
        assert_eq!(plan.chunks[0].0, "github.com");
        assert_eq!(plan.chunks[0].2.len(), 2);
    }

    #[test]
    fn forbidden_is_a_permission_error() {
        let items = [item("a", "b", 1)];
        let raw = "{\"data\":{\"p0\":null},\"errors\":[{\"type\":\"FORBIDDEN\",\"path\":[\"p0\"],\"message\":\"Resource not accessible by personal access token\"}]}";
        let parsed = parse_response(raw, &items).unwrap();
        assert!(matches!(
            parsed.results[0].1,
            Err(GitHostError::InsufficientPermissions(_))
        ));
    }

    #[test]
    fn a_rate_limit_error_rejects_the_whole_document() {
        let items = [item("a", "b", 1)];
        let raw = "{\"errors\":[{\"type\":\"RATE_LIMITED\",\"message\":\"API rate limit already exceeded for user ID 547876.\"}]}";
        assert!(matches!(
            parse_response(raw, &items),
            Err(GitHostError::RateLimited { .. })
        ));
    }

    #[test]
    fn a_refusal_keeps_the_reset_time_the_document_carries() {
        let items = [item("a", "b", 1)];
        let raw = format!(
            "{{\"data\":{{{RL}}},\"errors\":[{{\"type\":\"RATE_LIMITED\",\"message\":\"API rate limit exceeded\"}}]}}"
        );
        match parse_response(&raw, &items) {
            Err(GitHostError::RateLimited { reset_at, .. }) => {
                assert_eq!(reset_at.unwrap().to_rfc3339(), "2026-12-14T21:00:00+00:00");
            }
            other => panic!("expected a rate limit, got {other:?}"),
        }
    }

    #[test]
    fn graphql_data_detection() {
        assert!(has_graphql_data("{\"data\":{\"p0\":null},\"errors\":[]}"));
        assert!(!has_graphql_data("{\"data\":null,\"errors\":[]}"));
        assert!(!has_graphql_data("not json"));
    }

    #[test]
    fn plan_groups_by_owner_and_chunks_at_fifty() {
        let mut urls: Vec<String> = (1..=120)
            .map(|n| format!("https://github.com/Acme/r/pull/{n}"))
            .collect();
        urls.push("https://github.com/acme/s/pull/1".into()); // same owner, other case
        urls.push("https://github.com/other/r/pull/1".into());
        urls.push("https://ghe.example.com/acme/r/pull/1".into());
        urls.push("not a url".into());
        let plan = plan(&urls);
        let sizes: Vec<(String, String, usize)> = plan
            .chunks
            .iter()
            .map(|(h, o, items)| (h.clone(), o.clone(), items.len()))
            .collect();
        assert_eq!(
            sizes,
            vec![
                ("github.com".into(), "acme".into(), 50),
                ("github.com".into(), "acme".into(), 50),
                ("github.com".into(), "acme".into(), 21),
                ("github.com".into(), "other".into(), 1),
                ("ghe.example.com".into(), "acme".into(), 1),
            ]
        );
        assert_eq!(plan.invalid.len(), 1);
    }

    #[test]
    fn floor_is_a_fifth_of_the_limit() {
        let rate = |remaining| RateLimit {
            limit: 5000,
            remaining,
            reset_at: None,
        };
        assert!(!rate(1000).below_floor());
        assert!(rate(999).below_floor());
    }

    #[test]
    fn tighter_keeps_the_lower_remaining() {
        let low = RateLimit {
            limit: 5000,
            remaining: 10,
            reset_at: None,
        };
        let high = RateLimit {
            remaining: 4000,
            ..low
        };
        assert_eq!(tighter(Some(high), Some(low)), Some(low));
        assert_eq!(tighter(None, Some(high)), Some(high));
    }

    #[test]
    fn rate_limit_text_is_recognised() {
        assert!(is_rate_limit_message(
            "GraphQL: API rate limit already exceeded for user ID 547876."
        ));
        assert!(is_rate_limit_message(
            "HTTP 403: You have exceeded a secondary rate limit"
        ));
        assert!(!is_rate_limit_message("HTTP 404: Not Found"));
    }
}
