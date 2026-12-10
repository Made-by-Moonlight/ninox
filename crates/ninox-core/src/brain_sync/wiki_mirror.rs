//! Readable mirror of a brain for GitHub-wiki remotes.
//!
//! The wiki store keeps immutable `entries/<rel>@<hash8>` objects that
//! GitHub's wiki UI cannot render. This module turns the current entry set
//! into real wiki pages — one flat page per entry, one `Index-<Folder>` page
//! per top-level folder, and a generated block for `_Sidebar.md`/`Home.md` —
//! so the brain can be browsed in the GitHub UI. Pure functions only; the
//! git side lives in `github_wiki.rs`.
//!
//! Generated pages are not brain entries: they are never in the manifest and
//! the pull path only ever reads manifest keys, so they cannot flow back into
//! a local brain.

use crate::brain::{first_h1, link_target_matches_id_name};
use crate::brain_sync::manifest::sha256_hex;
use std::collections::BTreeMap;

pub const BLOCK_START: &str = "<!-- ninox:generated start -->";
pub const BLOCK_END: &str = "<!-- ninox:generated end -->";
pub const MARKER_FILE: &str = ".ninox-mirror.json";
pub const SIDEBAR_PAGE: &str = "_Sidebar";
pub const HOME_PAGE: &str = "Home";

/// Bump when generated output changes shape, so existing wikis regenerate.
const GENERATOR_VERSION: &str = "2";

/// Marker stored in the wiki root: what was last generated, and the kill switch.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MirrorMarker {
    #[serde(default)]
    pub fingerprint: String,
    /// Page names (no `.md`) this tool generated, for stale-page removal.
    #[serde(default)]
    pub pages: Vec<String>,
    /// Commit `"disabled": true` to the wiki to turn the mirror off for everyone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mirror {
    pub fingerprint: String,
    /// Page name (no `.md`) -> markdown. Entry pages and `Index-*` pages.
    pub pages: BTreeMap<String, String>,
    /// Folder links, rendered into `_Sidebar.md` and a new `Home.md`.
    pub index_block: String,
}

/// Whether `rel` is mirrored: markdown entries only, no conflict copies.
pub fn is_mirrored(rel: &str) -> bool {
    rel.ends_with(".md") && !rel.contains(".conflict-")
}

/// Hash of everything the output depends on, computed from manifest data
/// alone so an up-to-date wiki can be detected without reading any bytes.
pub fn fingerprint<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut sorted: Vec<(&str, &str)> = entries.into_iter().filter(|(rel, _)| is_mirrored(rel)).collect();
    sorted.sort();
    let mut buf = format!("v{GENERATOR_VERSION}\n");
    for (rel, sha) in sorted {
        buf.push_str(&format!("{rel}\0{sha}\n"));
    }
    sha256_hex(buf.as_bytes())
}

struct Item {
    rel: String,
    name: String,
    folder: String,
    title: String,
    page: String,
    meta: String,
    body: String,
}

pub fn build(fingerprint: String, entries: &[(String, Vec<u8>)]) -> Mirror {
    let mut items: Vec<Item> = entries
        .iter()
        .filter(|(rel, _)| is_mirrored(rel))
        .map(|(rel, bytes)| {
            let text = String::from_utf8_lossy(bytes);
            let (meta, body) = split_frontmatter(&text);
            let stem = rel.rsplit('/').next().unwrap_or(rel).trim_end_matches(".md");
            let title = if rel == "_rules.md" {
                "Brain rules".to_string()
            } else {
                first_h1(body)
                    .or_else(|| fm_value(meta, "title"))
                    .or_else(|| fm_value(meta, "name"))
                    .unwrap_or_else(|| stem.to_string())
            };
            let folder = match rel.split_once('/') {
                Some((first, _)) => capitalize(&sanitize(first)),
                None => "Root".to_string(),
            };
            let name = fm_value(meta, "name").unwrap_or_else(|| stem.to_string());
            Item { rel: rel.clone(), name, folder, title, page: String::new(), meta: meta.to_string(), body: body.to_string() }
        })
        .collect();
    items.sort_by(|a, b| a.rel.cmp(&b.rel));

    let mut folders: BTreeMap<String, ()> = BTreeMap::new();
    for it in &items {
        folders.insert(it.folder.clone(), ());
    }
    let mut index_names: BTreeMap<String, String> =
        folders.keys().map(|f| (f.clone(), format!("Index-{f}"))).collect();

    // Entry page names; a name shared (case-insensitively) with another page
    // gets a hash of its rel so the result is stable and collision-free.
    let mut candidates: Vec<String> = items.iter().map(|it| entry_page_name(&it.rel, &it.folder)).collect();
    let mut taken: BTreeMap<String, usize> = BTreeMap::new();
    for name in candidates.iter().chain(index_names.values()).chain([&HOME_PAGE.to_string(), &SIDEBAR_PAGE.to_string()]) {
        *taken.entry(name.to_lowercase()).or_default() += 1;
    }
    for (folder, name) in index_names.iter_mut() {
        if taken[&name.to_lowercase()] > 1 {
            *name = format!("{name}-{}", &sha256_hex(folder.as_bytes())[..6]);
        }
    }
    for (name, it) in candidates.iter_mut().zip(&items) {
        if taken[&name.to_lowercase()] > 1 {
            *name = format!("{name}-{}", &sha256_hex(it.rel.as_bytes())[..6]);
        }
    }
    for (it, name) in items.iter_mut().zip(candidates) {
        it.page = name;
    }

    let mut pages = BTreeMap::new();
    let mut counts: Vec<(String, usize)> = Vec::new();
    for (folder, index_page) in &index_names {
        let mut members: Vec<&Item> = items.iter().filter(|it| &it.folder == folder).collect();
        members.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()).then_with(|| a.rel.cmp(&b.rel)));
        let mut md = format!("{BLOCK_START_GENERATED_NOTE}\n[Home](Home)\n\n# {}\n\n{} entries\n\n", escape(folder), members.len());
        for it in &members {
            md.push_str(&format!("- [{}]({})\n", escape(&it.title), it.page));
        }
        pages.insert(index_page.clone(), md);
        counts.push((folder.clone(), members.len()));
    }
    let resolve = |target: &str| resolve_target(&items, target);
    for it in &items {
        pages.insert(it.page.clone(), entry_page(it, &index_names[&it.folder], &resolve));
    }

    let mut block = String::new();
    if !counts.is_empty() {
        block = format!("{BLOCK_START}\n**Brain**\n\n");
        for (folder, n) in &counts {
            block.push_str(&format!("- [{}]({}) ({n})\n", escape(folder), index_names[folder]));
        }
        block.push_str(BLOCK_END);
        block.push('\n');
    }

    Mirror { fingerprint, pages, index_block: block }
}

/// Page name of the entry a raw wikilink target resolves to, using the
/// brain's own rule (`link_target_matches_id_name`). A mirror covers a single
/// catalogue, so only same-source entries are candidates; anything else
/// (including `other-catalogue:x` targets) is unresolved. With several
/// matches the most specific wins: id, then name, then stem matches, then the
/// first path.
fn resolve_target(items: &[Item], target: &str) -> Option<String> {
    items
        .iter()
        .filter(|it| link_target_matches_id_name(target, &it.rel, &it.name))
        .min_by_key(|it| {
            let rank = if target == it.rel {
                0
            } else if target == it.name {
                1
            } else {
                2
            };
            (rank, it.rel.clone())
        })
        .map(|it| it.page.clone())
}

/// Rewrite `[[Target]]`, `[[Target|alias]]`, `[[Target#Heading]]` (and
/// `![[embeds]]`) into ordinary wiki links when `resolve` finds the target,
/// else into plain text, so a page never carries a link GitHub would render
/// as broken. Fenced code blocks and inline code spans are copied verbatim.
fn rewrite_wikilinks(body: &str, resolve: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(body.len());
    let mut fence: Option<(char, usize)> = None;
    for line in body.split_inclusive('\n') {
        match (fence, fence_run(line)) {
            (None, Some((c, n, info))) if !(c == '`' && info.contains('`')) => {
                fence = Some((c, n));
                out.push_str(line);
            }
            (Some((open, len)), Some((c, n, info))) if c == open && n >= len && info.trim().is_empty() => {
                fence = None;
                out.push_str(line);
            }
            (Some(_), _) => out.push_str(line),
            (None, _) => rewrite_line(line, resolve, &mut out),
        }
    }
    out
}

/// `(fence char, run length, rest of line)` when `line` starts (after up to
/// three spaces) with a run of three or more backticks or tildes.
fn fence_run(line: &str) -> Option<(char, usize, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let c = rest.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = rest.chars().take_while(|x| *x == c).count();
    (n >= 3).then(|| (c, n, &rest[n..]))
}

fn rewrite_line(line: &str, resolve: &dyn Fn(&str) -> Option<String>, out: &mut String) {
    let mut rest = line;
    while !rest.is_empty() {
        let tick = rest.find('`');
        let (text, after) = rest.split_at(tick.unwrap_or(rest.len()));
        rewrite_text(text, resolve, out);
        if after.is_empty() {
            break;
        }
        let run = after.len() - after.trim_start_matches('`').len();
        let closing = "`".repeat(run);
        let span_end = after[run..].match_indices(&closing).find(|(i, _)| {
            let before_ok = !after[run..][..*i].ends_with('`');
            let after_ok = !after[run + i + run..].starts_with('`');
            before_ok && after_ok
        });
        match span_end {
            Some((i, _)) => {
                let end = run + i + run;
                out.push_str(&after[..end]);
                rest = &after[end..];
            }
            None => {
                out.push_str(&after[..run]);
                rest = &after[run..];
            }
        }
    }
}

fn rewrite_text(text: &str, resolve: &dyn Fn(&str) -> Option<String>, out: &mut String) {
    let mut rest = text;
    while let Some(start) = rest.find("[[") {
        let Some(len) = rest[start + 2..].find("]]") else { break };
        let inner = &rest[start + 2..start + 2 + len];
        let embed = rest[..start].ends_with('!');
        out.push_str(&rest[..start - usize::from(embed)]);
        out.push_str(&render_wikilink(inner, resolve));
        rest = &rest[start + 2 + len + 2..];
    }
    out.push_str(rest);
}

fn render_wikilink(inner: &str, resolve: &dyn Fn(&str) -> Option<String>) -> String {
    let (left, alias) = match inner.split_once('|') {
        Some((l, a)) => (l, Some(a.trim())),
        None => (inner, None),
    };
    let (target, heading) = match left.split_once('#') {
        Some((t, h)) => (t.trim(), Some(h.trim())),
        None => (left.trim(), None),
    };
    let label = alias.filter(|a| !a.is_empty()).unwrap_or(if target.is_empty() { left.trim() } else { target });
    if target.is_empty() {
        return label.to_string();
    }
    match resolve(target) {
        Some(page) => {
            let anchor = heading
                .filter(|h| !h.is_empty() && !h.starts_with('^'))
                .map(|h| format!("#{}", heading_slug(h)))
                .unwrap_or_default();
            format!("[{}]({page}{anchor})", escape(label))
        }
        None => alias.filter(|a| !a.is_empty()).unwrap_or(left.trim()).to_string(),
    }
}

/// GitHub's heading anchor: lowercase, spaces to `-`, other punctuation dropped.
fn heading_slug(h: &str) -> String {
    h.to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
            _ => None,
        })
        .collect()
}

const BLOCK_START_GENERATED_NOTE: &str = "<!-- generated by ninox; edits are overwritten -->";

fn entry_page(it: &Item, index_page: &str, resolve: &dyn Fn(&str) -> Option<String>) -> String {
    let mut md = format!(
        "{BLOCK_START_GENERATED_NOTE}\n[{}]({index_page}) · [Home](Home)\n\n",
        escape(&format!("← {}", it.folder))
    );
    if !it.meta.trim().is_empty() {
        md.push_str(&format!("<details><summary>Metadata</summary>\n\n```yaml\n{}\n```\n\n</details>\n\n", it.meta.trim_end()));
    }
    if first_h1(&it.body).is_none() {
        md.push_str(&format!("# {}\n\n", escape(&it.title)));
    }
    md.push_str(&rewrite_wikilinks(&it.body, resolve));
    if !md.ends_with('\n') {
        md.push('\n');
    }
    md
}

/// Whether `name` could have been produced by `build`: `Index-<Folder>` or
/// `<Folder>--<stem>`, built only from `sanitize`'s alphabet plus `-`. The
/// marker file is committed to the shared wiki, so names read back from it
/// must be re-checked before they are joined onto a filesystem path.
pub fn is_generated_page_name(name: &str) -> bool {
    let plain = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    plain && (name.starts_with("Index-") || name.contains("--"))
}

/// `Folder--sub--stem`; every component sanitized, `--` reserved as separator.
fn entry_page_name(rel: &str, folder: &str) -> String {
    let stem = rel.trim_end_matches(".md");
    let mut parts: Vec<String> = stem.split('/').map(sanitize).collect();
    if stem.contains('/') {
        parts[0] = folder.to_string();
    } else {
        parts.insert(0, folder.to_string());
    }
    parts.join("--")
}

/// ASCII letters/digits/`.`/`_` kept, everything else `-`; runs of `-`
/// collapsed so `--` stays unambiguous as the component separator.
fn sanitize(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = if c.is_ascii_alphanumeric() || c == '.' || c == '_' { c } else { '-' };
        if c == '-' && out.ends_with('-') {
            continue;
        }
        out.push(c);
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "untitled".to_string() } else { out }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Backslash-escape markdown/HTML specials in link and heading text.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\r' => out.push(' '),
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '#' | '!' | '&' | '~' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// `(frontmatter text without fences, body)`; no frontmatter -> `("", all)`.
fn split_frontmatter(text: &str) -> (&str, &str) {
    let Some(rest) = text.strip_prefix("---") else { return ("", text) };
    let rest = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n')).unwrap_or(rest);
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return (&rest[..offset], &rest[offset + line.len()..]);
        }
        offset += line.len();
    }
    ("", text)
}

fn fm_value(meta: &str, key: &str) -> Option<String> {
    meta.lines().find_map(|l| {
        let v = l.strip_prefix(key)?.strip_prefix(':')?.trim().trim_matches(|c| c == '"' || c == '\'');
        (!v.is_empty()).then(|| v.to_string())
    })
}

/// Splice `block` into `existing` between the generated markers; text outside
/// the markers is never touched. Without markers the block is appended.
/// `None` (no file yet) yields `fresh` followed by the block.
pub fn splice_block(existing: Option<&str>, block: &str, fresh: &str) -> String {
    match existing {
        None => format!("{fresh}{block}"),
        Some(text) => match (text.find(BLOCK_START), text.find(BLOCK_END)) {
            (Some(s), Some(e)) if s < e => {
                let end = e + BLOCK_END.len();
                let tail = text[end..].strip_prefix('\n').unwrap_or(&text[end..]);
                format!("{}{}{}", &text[..s], block, tail)
            }
            _ => {
                let mut out = text.to_string();
                if !out.is_empty() {
                    while !out.ends_with("\n\n") {
                        out.push('\n');
                    }
                }
                out.push_str(block);
                out
            }
        },
    }
}

/// `text` with the generated block (markers included) removed; text outside
/// it is untouched. No block (or an unterminated one) leaves `text` as is.
pub fn strip_block(text: &str) -> String {
    match (text.find(BLOCK_START), text.find(BLOCK_END)) {
        (Some(s), Some(e)) if s < e => {
            let end = e + BLOCK_END.len();
            let tail = text[end..].strip_prefix('\n').unwrap_or(&text[end..]);
            format!("{}{}", &text[..s], tail)
        }
        _ => text.to_string(),
    }
}

/// An empty generated block: keeps the markers so the block can come back.
pub const EMPTY_BLOCK: &str = "<!-- ninox:generated start -->\n<!-- ninox:generated end -->\n";

pub fn has_block(text: &str) -> bool {
    matches!((text.find(BLOCK_START), text.find(BLOCK_END)), (Some(s), Some(e)) if s < e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(rel: &str, body: &str) -> (String, Vec<u8>) {
        (rel.to_string(), body.as_bytes().to_vec())
    }

    fn mirror(entries: &[(String, Vec<u8>)]) -> Mirror {
        build("fp".into(), entries)
    }

    #[test]
    fn groups_by_folder_with_one_index_page_each_and_counts_in_the_block() {
        let m = mirror(&[e("decisions/b.md", "# B"), e("decisions/a.md", "# A"), e("repos/x.md", "# X")]);
        assert!(m.pages.contains_key("Index-Decisions"));
        assert!(m.pages.contains_key("Index-Repos"));
        assert!(m.index_block.contains("- [Decisions](Index-Decisions) (2)"));
        assert!(m.index_block.contains("- [Repos](Index-Repos) (1)"));
        assert!(m.pages.contains_key("Decisions--a"));
    }

    #[test]
    fn titles_prefer_h1_then_frontmatter_title_then_name_then_filename() {
        let m = mirror(&[
            e("c/h1.md", "---\nname: fm\n---\n# From H1\n"),
            e("c/t.md", "---\ntitle: \"From Title\"\nname: n\n---\nbody"),
            e("c/n.md", "---\nname: From Name\n---\nbody"),
            e("c/plain.md", "no frontmatter"),
        ]);
        let idx = &m.pages["Index-C"];
        for t in ["From H1", "From Title", "From Name", "plain"] {
            assert!(idx.contains(&format!("[{t}]")), "{t} in {idx}");
        }
    }

    #[test]
    fn index_entries_are_sorted_by_title_case_insensitively() {
        let m = mirror(&[e("c/1.md", "# beta"), e("c/2.md", "# Alpha"), e("c/3.md", "# Gamma")]);
        let idx = &m.pages["Index-C"];
        let (a, b, g) = (idx.find("Alpha").unwrap(), idx.find("beta").unwrap(), idx.find("Gamma").unwrap());
        assert!(a < b && b < g);
    }

    #[test]
    fn odd_names_and_titles_are_sanitized_and_escaped() {
        let m = mirror(&[e("we ird/a b&c [x].md", "# T]itle *_`|<b>\n")]);
        let page = m.pages.keys().find(|k| k.starts_with("We-ird--")).expect("page");
        assert!(page.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c)), "{page}");
        let idx = &m.pages["Index-We-ird"];
        assert!(idx.contains(r"[T\]itle \*\_\`\|\<b\>]"), "{idx}");
        assert!(!idx.contains("](Index"), "no stray links");
    }

    #[test]
    fn colliding_page_names_get_stable_hash_suffixes_and_both_survive() {
        let m = mirror(&[e("a/x y.md", "# one"), e("a/x-y.md", "# two")]);
        let names: Vec<_> = m.pages.keys().filter(|k| k.starts_with("A--x-y")).collect();
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1]);
        assert_eq!(m, mirror(&[e("a/x-y.md", "# two"), e("a/x y.md", "# one")]), "input order is irrelevant");
    }

    #[test]
    fn root_entries_land_in_root_and_rules_get_a_readable_title() {
        let m = mirror(&[e("_rules.md", "Team only"), e("top.md", "# Top")]);
        assert!(m.pages.contains_key("Root--_rules"));
        assert!(m.pages["Index-Root"].contains("[Brain rules](Root--_rules)"));
    }

    #[test]
    fn conflict_copies_and_non_markdown_are_not_mirrored() {
        let m = mirror(&[e("a/x.md", "# x"), e("a/x.conflict-bob-1.md", "# c"), e("a/img.png", "bin")]);
        assert_eq!(m.pages.len(), 2, "{:?}", m.pages.keys());
    }

    #[test]
    fn entry_page_shows_frontmatter_in_details_and_links_back() {
        let m = mirror(&[e("repos/x.md", "---\nname: X\ntype: repo\n---\nhello\n")]);
        let p = &m.pages["Repos--x"];
        assert!(p.contains("(Index-Repos)") && p.contains("<details>") && p.contains("type: repo"));
        assert!(p.contains("# X") && p.ends_with("hello\n"));
        assert!(!p.starts_with("---"));
    }

    #[test]
    fn fingerprint_changes_with_content_or_set_but_not_order() {
        let a = fingerprint([("a/x.md", "1"), ("b/y.md", "2")]);
        assert_eq!(a, fingerprint([("b/y.md", "2"), ("a/x.md", "1")]));
        assert_ne!(a, fingerprint([("a/x.md", "1"), ("b/y.md", "3")]));
        assert_ne!(a, fingerprint([("a/x.md", "1")]));
        assert_eq!(a, fingerprint([("a/x.md", "1"), ("b/y.md", "2"), ("a/x.conflict-u-1.md", "9")]));
    }

    #[test]
    fn splice_appends_replaces_and_never_touches_human_text() {
        let block = format!("{BLOCK_START}\nNEW\n{BLOCK_END}\n");
        let fresh = splice_block(None, &block, "[Home](Home)\n\n");
        assert!(fresh.starts_with("[Home](Home)") && fresh.contains("NEW"));

        let human = "* [Intro](Home#intro)\n* mentions _rules.md\n";
        let appended = splice_block(Some(human), &block, "");
        assert!(appended.starts_with(human) && appended.ends_with(&block), "human bytes kept exactly");

        let old = format!("top\n\n{BLOCK_START}\nOLD\n{BLOCK_END}\nbottom\n");
        let replaced = splice_block(Some(&old), &block, "");
        assert_eq!(replaced, format!("top\n\n{block}bottom\n"));
        assert_eq!(splice_block(Some(&replaced), &block, ""), replaced, "idempotent");
    }

    #[test]
    fn unterminated_block_is_appended_to_not_eaten() {
        let broken = format!("keep me\n{BLOCK_START}\nhuman text after\n");
        let out = splice_block(Some(&broken), "B\n", "");
        assert!(out.contains("human text after") && out.contains("keep me"));
    }
    #[test]
    fn wikilinks_resolve_by_the_brains_rule_to_mirror_pages() {
        let m = mirror(&[
            e("repos/ninox.md", "---\nname: ninox-repo\n---\n# Ninox\n"),
            e("decisions/pick-x.md", "# Pick\n"),
            e(
                "learnings/l.md",
                "by name [[ninox-repo]], id [[decisions/pick-x.md]], stem [[pick-x]], path-stem [[repos/ninox]], alias [[pick-x|the pick]], heading [[pick-x#Why Now?]], block [[pick-x#^abc]], embed ![[pick-x]]\n",
            ),
        ]);
        let p = &m.pages["Learnings--l"];
        assert!(p.contains("by name [ninox-repo](Repos--ninox)"), "{p}");
        assert!(p.contains("id [decisions/pick-x.md](Decisions--pick-x)"), "{p}");
        assert!(p.contains("stem [pick-x](Decisions--pick-x)"), "{p}");
        assert!(p.contains("path-stem [repos/ninox](Repos--ninox)"), "{p}");
        assert!(p.contains("alias [the pick](Decisions--pick-x)"), "{p}");
        assert!(p.contains("heading [pick-x](Decisions--pick-x#why-now)"), "{p}");
        assert!(p.contains("block [pick-x](Decisions--pick-x),"), "{p}");
        assert!(p.contains("embed [pick-x](Decisions--pick-x)"), "{p}");
        assert!(!p.contains("[["));
    }

    #[test]
    fn unresolved_wikilinks_become_plain_text_never_broken_links() {
        let m = mirror(&[e("a/x.md", "see [[nope]], [[nope|shown]], [[other-cat:y#h]] and ![[img.png]]\n")]);
        let p = &m.pages["A--x"];
        assert!(p.contains("see nope, shown, other-cat:y#h and img.png"), "{p}");
        let body = p.split("# x").nth(1).unwrap();
        assert!(!body.contains("[[") && !body.contains("]("), "{p}");
    }

    #[test]
    fn wikilinks_in_code_spans_and_fences_are_left_alone() {
        let body = "inline `[[pick-x]]` and ``[[pick-x]]`` ok [[pick-x]]\n\n```\n[[pick-x]]\n```\n\n~~~md\n[[pick-x]]\n~~~\n[[pick-x]] after\n";
        let m = mirror(&[e("d/pick-x.md", "# P\n"), e("a/x.md", body)]);
        let p = &m.pages["A--x"];
        assert!(p.contains("inline `[[pick-x]]` and ``[[pick-x]]`` ok [pick-x](D--pick-x)"), "{p}");
        assert!(p.contains("```\n[[pick-x]]\n```") && p.contains("~~~md\n[[pick-x]]\n~~~"), "{p}");
        assert!(p.contains("[pick-x](D--pick-x) after"), "{p}");
    }

    #[test]
    fn ambiguous_targets_prefer_id_then_name_then_first_path() {
        let m = mirror(&[e("a/dup.md", "# one\n"), e("b/dup.md", "# two\n"), e("c/x.md", "[[dup]] [[b/dup.md]]\n")]);
        let p = &m.pages["C--x"];
        assert!(p.contains("[dup](A--dup) [b/dup.md](B--dup)"), "{p}");
    }
    #[test]
    fn index_pages_for_folders_differing_only_by_case_get_distinct_names() {
        let m = mirror(&[e("MySQL/a.md", "# A\n"), e("mysql/b.md", "# B\n")]);
        let idx: Vec<_> = m.pages.keys().filter(|k| k.starts_with("Index-")).collect();
        assert_eq!(idx.len(), 2);
        assert_ne!(idx[0].to_lowercase(), idx[1].to_lowercase());
        for name in idx {
            assert!(m.index_block.contains(&format!("({name})")), "{name} linked from {}", m.index_block);
        }
        let lower: std::collections::BTreeSet<_> = m.pages.keys().map(|k| k.to_lowercase()).collect();
        assert_eq!(lower.len(), m.pages.len(), "no case-insensitive page collisions");
    }

    #[test]
    fn empty_input_builds_an_empty_mirror_and_strip_block_removes_only_the_block() {
        let m = mirror(&[]);
        assert!(m.pages.is_empty() && m.index_block.is_empty());
        let text = format!("keep\n\n{BLOCK_START}\nX\n{BLOCK_END}\nalso keep\n");
        assert_eq!(strip_block(&text), "keep\n\nalso keep\n");
        assert_eq!(strip_block("no block"), "no block");
    }
    #[test]
    fn longer_and_nested_fences_keep_their_contents_literal() {
        let body = "````md\n```\n[[pick-x]]\n```\n[[pick-x]] still inside\n````\n[[pick-x]] outside\n\n``` not`a fence [[pick-x]]\n";
        let m = mirror(&[e("d/pick-x.md", "# P\n"), e("a/x.md", body)]);
        let p = &m.pages["A--x"];
        assert!(p.contains("```\n[[pick-x]]\n```\n[[pick-x]] still inside\n````"), "{p}");
        assert!(p.contains("[pick-x](D--pick-x) outside"), "{p}");
        assert!(p.contains("not`a fence [pick-x](D--pick-x)"), "{p}");
    }

    #[test]
    fn only_generated_looking_page_names_are_accepted() {
        for ok in ["Index-Repos", "Repos--a", "Decisions--sub--pick-x.v2", "Root--_rules", "A--a..b"] {
            assert!(is_generated_page_name(ok), "{ok}");
        }
        for bad in ["", "..", "../victim", "/etc/passwd", "a/b--c", "a\\b--c", "Index-../x", "Home", "_Sidebar", ".ninox-mirror", "Repos--a\0"] {
            assert!(!is_generated_page_name(bad), "{bad:?}");
        }
    }
}
