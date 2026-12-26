use anyhow::Result;
use reqwest::Client;
use serde::Deserialize;

use super::RemoteRepo;

#[derive(Debug, Deserialize)]
struct GhRepo {
    name: String,
    full_name: String,
    html_url: String,
    clone_url: String,
    default_branch: Option<String>,
    private: bool,
    description: Option<String>,
    updated_at: Option<String>,
}

/// The user or organization in a source URL: `https://github.com/my-org` →
/// `my-org`, `None` for the bare site.
fn owner_of(base_url: &str) -> Option<&str> {
    let rest = base_url.split_once("://").map_or(base_url, |(_, r)| r);
    rest.trim_end_matches('/')
        .split_once('/')
        .and_then(|(_, path)| path.split('/').next())
        .filter(|owner| !owner.is_empty())
}

/// List repos from a GitHub user or organization.
/// base_url should be like "https://github.com/my-org"
///
/// With a token: the repositories the token can open, private ones included,
/// which only `/user/repos` returns. `/users/{owner}/repos` lists public
/// repositories whatever the token, so it serves sources without one and
/// owners the token has nothing of.
pub async fn list_repos(base_url: &str, access_token: Option<&str>) -> Result<Vec<RemoteRepo>> {
    let owner = owner_of(base_url);
    let token = access_token.filter(|t| !t.is_empty());

    let mut repos: Vec<GhRepo> = Vec::new();
    if token.is_some() {
        repos = fetch_all("https://api.github.com/user/repos", token).await?;
        if let Some(owner) = owner {
            repos.retain(|r| {
                r.full_name
                    .split('/')
                    .next()
                    .is_some_and(|o| o.eq_ignore_ascii_case(owner))
            });
        }
    }
    if repos.is_empty() {
        let Some(owner) = owner else {
            if token.is_some() {
                return Ok(Vec::new());
            }
            anyhow::bail!("Cannot parse owner from URL: {base_url}");
        };
        repos = fetch_all(
            &format!("https://api.github.com/users/{owner}/repos"),
            token,
        )
        .await?;
    }

    Ok(repos
        .into_iter()
        .map(|r| RemoteRepo {
            name: r.name,
            full_name: r.full_name,
            url: r.html_url,
            clone_url: r.clone_url,
            default_branch: r.default_branch.unwrap_or_else(|| "main".to_string()),
            is_private: r.private,
            description: r.description,
            updated_at: r.updated_at,
        })
        .collect())
}

/// Every page of a GitHub repository listing, most recently updated first.
async fn fetch_all(url: &str, token: Option<&str>) -> Result<Vec<GhRepo>> {
    const PER_PAGE: usize = 100;
    /// Stops a listing that never ends; no picker is usable past this anyway.
    const MAX_PAGES: usize = 20;

    let client = Client::new();
    let mut repos = Vec::new();
    for page in 1..=MAX_PAGES {
        let mut req = client
            .get(format!(
                "{url}?per_page={PER_PAGE}&sort=updated&page={page}"
            ))
            .header("User-Agent", "Pier-PaaS")
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub API error ({status}): {body}");
        }
        let batch: Vec<GhRepo> = resp.json().await?;
        let last = batch.len() < PER_PAGE;
        repos.extend(batch);
        if last {
            break;
        }
    }
    Ok(repos)
}

#[cfg(test)]
mod tests {
    use super::owner_of;

    #[test]
    fn owner_is_the_first_path_segment() {
        assert_eq!(owner_of("https://github.com/my-org"), Some("my-org"));
        assert_eq!(owner_of("https://github.com/my-org/app/"), Some("my-org"));
        assert_eq!(owner_of("github.com/my-org"), Some("my-org"));
        assert_eq!(owner_of("https://github.com"), None);
        assert_eq!(owner_of("https://github.com/"), None);
    }
}
