//! Resolving a source reference into task text. Only `github:` has
//! anything to fetch; `local:` refs carry their own context.

use super::task::{NewTask, TaskRef};
use anyhow::{bail, Context, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRef {
    pub title: String,
    pub body: String,
    pub url: String,
}

pub trait RefResolver {
    fn resolve(&self, r: &TaskRef) -> Result<ResolvedRef>;
}

/// `gh api repos/<org>/<repo>/issues/<n>`.
pub struct GithubIssueResolver;

impl RefResolver for GithubIssueResolver {
    fn resolve(&self, r: &TaskRef) -> Result<ResolvedRef> {
        let TaskRef::Github { repo, number } = r else {
            bail!("only github: refs can be resolved");
        };
        let out = std::process::Command::new("gh")
            .args(["api", &format!("repos/{repo}/issues/{number}")])
            .output()
            .context("running `gh api` (is the GitHub CLI installed?)")?;
        if !out.status.success() {
            bail!("gh api failed for {repo}#{number}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        parse_issue(&out.stdout)
    }
}

pub fn parse_issue(json: &[u8]) -> Result<ResolvedRef> {
    let v: serde_json::Value = serde_json::from_slice(json).context("parsing the issue JSON")?;
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let title = text("title");
    if title.is_empty() {
        bail!("issue has no title");
    }
    Ok(ResolvedRef { title, body: text("body"), url: text("html_url") })
}

/// Fills an empty title (and context) from the task's `github:` ref.
pub fn resolve_into(new: &mut NewTask, resolver: &dyn RefResolver) -> Result<()> {
    let Some(r) = new.ref_.as_deref() else { return Ok(()) };
    let parsed = TaskRef::parse(r)?;
    if !new.title.trim().is_empty() || !matches!(parsed, TaskRef::Github { .. }) {
        return Ok(());
    }
    let got = resolver.resolve(&parsed)?;
    new.title = got.title;
    let mut context = got.body;
    if !got.url.is_empty() {
        context = format!("{context}\n\nSource: {}", got.url).trim().to_string();
    }
    if new.context.is_empty() {
        new.context = context;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;
    impl RefResolver for Fake {
        fn resolve(&self, r: &TaskRef) -> Result<ResolvedRef> {
            assert_eq!(r.key(), "github:org/repo#9");
            Ok(ResolvedRef { title: "Fix it".into(), body: "details".into(), url: "https://github.com/org/repo/issues/9".into() })
        }
    }

    #[test]
    fn github_ref_fills_title_and_context_from_the_resolver() {
        let mut t = NewTask { ref_: Some("github:Org/Repo#9".into()), repo: "/r".into(), ..Default::default() };
        resolve_into(&mut t, &Fake).unwrap();
        assert_eq!(t.title, "Fix it");
        assert!(t.context.starts_with("details") && t.context.contains("issues/9"));
    }

    #[test]
    fn explicit_title_and_local_refs_are_left_alone() {
        let mut t = NewTask { ref_: Some("github:org/repo#9".into()), title: "mine".into(), ..Default::default() };
        resolve_into(&mut t, &Fake).unwrap();
        assert_eq!(t.title, "mine");
        let mut l = NewTask { ref_: Some("local:p/a".into()), ..Default::default() };
        resolve_into(&mut l, &Fake).unwrap();
        assert_eq!(l.title, "");
    }

    #[test]
    fn issue_json_parses_and_titleless_issue_errors() {
        let r = parse_issue(br#"{"title":"T","body":null,"html_url":"u"}"#).unwrap();
        assert_eq!((r.title.as_str(), r.body.as_str(), r.url.as_str()), ("T", "", "u"));
        assert!(parse_issue(br#"{"body":"x"}"#).is_err());
    }
}
