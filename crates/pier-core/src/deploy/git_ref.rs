//! What a deploy builds: a branch or a tag, and how a service picks one.

use globset::{GlobBuilder, GlobMatcher};
use rusqlite::{Connection, OptionalExtension};

/// `services.deploy_strategy`: a push to the configured branch deploys.
pub const STRATEGY_BRANCH: &str = "branch";
/// `services.deploy_strategy`: a push of a tag matching the pattern deploys.
pub const STRATEGY_TAG: &str = "tag";

/// The git ref a deploy checks out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRef {
    Branch(String),
    Tag(String),
}

impl GitRef {
    /// Parse a full ref (`refs/heads/…`, `refs/tags/…`). Any other namespace
    /// (notes, pull requests) is nothing Pier deploys.
    pub fn from_full(full: &str) -> Option<Self> {
        if let Some(name) = full.strip_prefix("refs/heads/") {
            Some(Self::Branch(name.to_string()))
        } else {
            full.strip_prefix("refs/tags/")
                .map(|name| Self::Tag(name.to_string()))
        }
    }

    /// Parse what an API caller sent as `branch`/`ref`: a full ref keeps its
    /// kind (CI systems hand over `refs/heads/main`), a bare name is a branch.
    pub fn from_input(input: &str) -> Self {
        Self::from_full(input).unwrap_or_else(|| Self::Branch(input.to_string()))
    }

    /// Short name, without the `refs/…/` prefix.
    pub fn name(&self) -> &str {
        match self {
            Self::Branch(name) | Self::Tag(name) => name,
        }
    }

    /// Value of `deployments.ref_type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Branch(_) => STRATEGY_BRANCH,
            Self::Tag(_) => STRATEGY_TAG,
        }
    }

    /// Whether the name is one git itself would accept. Names come from API
    /// callers and webhook payloads and end up in a git command line.
    pub fn is_valid(&self) -> bool {
        let name = self.name();
        !name.is_empty()
            && !name.starts_with(['-', '/'])
            && !name.ends_with(['/', '.'])
            && !name.ends_with(".lock")
            && !name.contains("..")
            && !name.contains("//")
            && !name.contains("@{")
            && !name.chars().any(|c| {
                c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
            })
    }
}

/// Compile a tag pattern. Unlike watch paths, `*` also matches `/`: a tag is
/// one name, and `*` means "any tag", `release/v1` included.
pub fn tag_matcher(pattern: &str) -> Result<GlobMatcher, globset::Error> {
    Ok(GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()?
        .compile_matcher())
}

/// The ref a deploy without an explicit one (Redeploy, env change, changed
/// dependency) builds: the configured branch, or the tag that is running now.
/// `None` for a tag service that has not deployed any tag yet.
pub fn configured_ref(db: &Connection, service_id: &str) -> rusqlite::Result<Option<GitRef>> {
    let row = db
        .query_row(
            "SELECT deploy_strategy, git_branch, last_deployed_tag FROM services WHERE id = ?1",
            [service_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((strategy, branch, tag)) = row else {
        return Ok(None);
    };
    if strategy == STRATEGY_TAG {
        return Ok(tag.filter(|t| !t.is_empty()).map(GitRef::Tag));
    }
    Ok(Some(GitRef::Branch(
        branch
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| "main".to_string()),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_refs_keep_their_kind() {
        assert_eq!(
            GitRef::from_full("refs/heads/feature/x"),
            Some(GitRef::Branch("feature/x".into()))
        );
        assert_eq!(
            GitRef::from_full("refs/tags/v1.2.0"),
            Some(GitRef::Tag("v1.2.0".into()))
        );
        assert_eq!(GitRef::from_full("refs/pull/1/head"), None);
        assert_eq!(GitRef::from_full("main"), None);
        assert_eq!(
            GitRef::from_input("main"),
            GitRef::Branch("main".to_string())
        );
    }

    #[test]
    fn names_git_would_reject_are_invalid() {
        for ok in ["v1.2.0", "release/v1", "frontend-v1.0.0+build.5"] {
            assert!(GitRef::Tag(ok.into()).is_valid(), "{ok}");
        }
        for bad in [
            "",
            "--upload-pack=x",
            "/v1",
            "v1/",
            "a..b",
            "a b",
            "v1:refs/heads/main",
            "v*",
            "v1.lock",
            "a@{1}",
            "a\nb",
        ] {
            assert!(!GitRef::Tag(bad.into()).is_valid(), "{bad:?}");
        }
    }

    #[test]
    fn tag_patterns() {
        let hit = |pattern: &str, tag: &str| tag_matcher(pattern).unwrap().is_match(tag);
        assert!(hit("v*", "v1.2.0"));
        assert!(!hit("v*", "frontend-v1.2.0"));
        assert!(hit("frontend-v*", "frontend-v1.2.0"));
        assert!(!hit("frontend-v*", "backend-v1.2.0"));
        assert!(hit("*", "release/v1"));
        assert!(hit("v1.2.0", "v1.2.0"));
        assert!(!hit("v1.2.0", "v1.2.0-rc1"));
        assert!(tag_matcher("v[").is_err());
    }

    #[test]
    fn configured_ref_follows_the_strategy() {
        let db = Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        db.execute(
            "INSERT INTO services (id, name, service_type) VALUES ('s', 's', 'app')",
            [],
        )
        .unwrap();
        // Untouched services keep deploying their branch.
        assert_eq!(
            configured_ref(&db, "s").unwrap(),
            Some(GitRef::Branch("main".into()))
        );
        db.execute("UPDATE services SET deploy_strategy = 'tag'", [])
            .unwrap();
        assert_eq!(configured_ref(&db, "s").unwrap(), None);
        db.execute("UPDATE services SET last_deployed_tag = 'v1'", [])
            .unwrap();
        assert_eq!(
            configured_ref(&db, "s").unwrap(),
            Some(GitRef::Tag("v1".into()))
        );
    }
}
