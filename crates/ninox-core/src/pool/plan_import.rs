//! Plan file → tasks. Each `## <title>` section is a task; the body is its
//! context. Recognised body lines: `deps: slug-a, slug-b` (slugs of other
//! section titles) and an `acceptance:` line followed by `- ` bullets.
//! Everything else is context. Re-importing a plan dedupes on the ref
//! `local:<plan>/<slug>`.

use super::task::NewTask;
use serde::{Deserialize, Serialize};

/// A parsed section; `dep_refs` are ref keys (resolved to ids at write time).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanTask {
    pub new: NewTask,
    pub dep_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    NoTasks,
    DuplicateSlug(String),
    UnknownDep { task: String, dep: String },
    Cycle,
    BadPlanName(String),
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTasks => write!(f, "plan has no `## ` task sections"),
            Self::DuplicateSlug(s) => write!(f, "two sections slugify to '{s}'"),
            Self::UnknownDep { task, dep } => write!(f, "task '{task}' depends on '{dep}', which is not a section of this plan"),
            Self::Cycle => write!(f, "the plan's dependencies form a cycle"),
            Self::BadPlanName(n) => write!(f, "plan name '{n}' must be non-empty and contain no '/'"),
        }
    }
}

impl std::error::Error for PlanError {}

pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Returns the tasks in dependency order (a dep always precedes its dependents).
pub fn parse(plan_name: &str, repo: &str, markdown: &str) -> Result<Vec<PlanTask>, PlanError> {
    if plan_name.is_empty() || plan_name.contains('/') {
        return Err(PlanError::BadPlanName(plan_name.into()));
    }
    struct Section {
        title: String,
        slug: String,
        deps: Vec<String>,
        acceptance: Vec<String>,
        context: Vec<String>,
    }
    let mut sections: Vec<Section> = Vec::new();
    let mut in_acceptance = false;
    for line in markdown.lines() {
        if let Some(title) = line.strip_prefix("## ") {
            let title = title.trim().to_string();
            sections.push(Section { slug: slugify(&title), title, deps: vec![], acceptance: vec![], context: vec![] });
            in_acceptance = false;
            continue;
        }
        let Some(sec) = sections.last_mut() else { continue };
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("deps:") {
            sec.deps = rest.split(',').map(slugify).filter(|s| !s.is_empty()).collect();
            in_acceptance = false;
        } else if lower == "acceptance:" {
            in_acceptance = true;
        } else if in_acceptance && trimmed.starts_with("- ") {
            sec.acceptance.push(trimmed[2..].trim().to_string());
        } else {
            if !trimmed.is_empty() {
                in_acceptance = false;
            }
            sec.context.push(line.to_string());
        }
    }
    if sections.is_empty() {
        return Err(PlanError::NoTasks);
    }
    for (i, s) in sections.iter().enumerate() {
        if s.slug.is_empty() || sections[..i].iter().any(|o| o.slug == s.slug) {
            return Err(PlanError::DuplicateSlug(s.slug.clone()));
        }
    }
    for s in &sections {
        for d in &s.deps {
            if !sections.iter().any(|o| &o.slug == d) {
                return Err(PlanError::UnknownDep { task: s.title.clone(), dep: d.clone() });
            }
        }
    }
    let mut placed: Vec<usize> = Vec::new();
    while placed.len() < sections.len() {
        let before = placed.len();
        for i in 0..sections.len() {
            if !placed.contains(&i) && sections[i].deps.iter().all(|d| placed.iter().any(|&p| &sections[p].slug == d)) {
                placed.push(i);
            }
        }
        if placed.len() == before {
            return Err(PlanError::Cycle);
        }
    }
    let ref_of = |slug: &str| format!("local:{plan_name}/{slug}");
    Ok(placed
        .into_iter()
        .map(|i| {
            let s = &sections[i];
            PlanTask {
                new: NewTask {
                    ref_: Some(ref_of(&s.slug)),
                    title: s.title.clone(),
                    context: s.context.join("\n").trim().to_string(),
                    acceptance: s.acceptance.clone(),
                    repo: repo.to_string(),
                    ..Default::default()
                },
                dep_refs: s.deps.iter().map(|d| ref_of(d)).collect(),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = "# Toy plan\nignored preamble\n\n## Scaffold the crate\nMake a cargo project.\nacceptance:\n- cargo build passes\n- has a lib.rs\n\n## Parser\ndeps: scaffold-the-crate\nParse things.\n\n## CLI\nDeps: Scaffold the crate, Parser\nacceptance:\n- runs\n";

    #[test]
    fn maps_sections_to_tasks_with_deps_and_acceptance() {
        let tasks = parse("toy", "/repo", PLAN).unwrap();
        assert_eq!(tasks.len(), 3);
        let t0 = &tasks[0];
        assert_eq!(t0.new.title, "Scaffold the crate");
        assert_eq!(t0.new.ref_.as_deref(), Some("local:toy/scaffold-the-crate"));
        assert_eq!(t0.new.context, "Make a cargo project.");
        assert_eq!(t0.new.acceptance, ["cargo build passes", "has a lib.rs"]);
        assert_eq!(t0.new.repo, "/repo");
        assert_eq!(tasks[1].dep_refs, ["local:toy/scaffold-the-crate"]);
        assert_eq!(tasks[2].dep_refs, ["local:toy/scaffold-the-crate", "local:toy/parser"]);
        assert_eq!(tasks[2].new.acceptance, ["runs"]);
    }

    #[test]
    fn dependencies_come_before_dependents_regardless_of_file_order() {
        let plan = "## B\ndeps: a\n\n## A\n";
        let order: Vec<_> = parse("p", "/r", plan).unwrap().into_iter().map(|t| t.new.title).collect();
        assert_eq!(order, ["A", "B"]);
    }

    #[test]
    fn rejects_cycles_unknown_deps_duplicates_and_empty_plans() {
        assert_eq!(parse("p", "/r", "## A\ndeps: b\n\n## B\ndeps: a\n").unwrap_err(), PlanError::Cycle);
        assert!(matches!(parse("p", "/r", "## A\ndeps: ghost\n").unwrap_err(), PlanError::UnknownDep { .. }));
        assert!(matches!(parse("p", "/r", "## A b\n## a-b\n").unwrap_err(), PlanError::DuplicateSlug(_)));
        assert_eq!(parse("p", "/r", "just text").unwrap_err(), PlanError::NoTasks);
        assert!(matches!(parse("a/b", "/r", "## A\n").unwrap_err(), PlanError::BadPlanName(_)));
    }
}
