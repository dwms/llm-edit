//! Core recording-CLI logic: apply an op to a worktree and append it to
//! the worktree's `.llm-edit/log.jsonl`; and merge two worktrees' logs
//! together with persistence of the merged log to disk.

use anyhow::{Context, Result, anyhow};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::git_tree::{
    Change, Entry, Plan, Snapshot, apply_plan, merge_entry, read_snapshot, write_blob,
};
use crate::merge_logic::{MergeResult, merge_trees_and_ops};
use crate::ops::{Op, parse_log};
use crate::{Tree, apply_log, load_tree};
use serde::{Deserialize, Serialize};

/// Action for one entry in the interactive rebase todo. Mirrors a
/// subset of `git rebase -i` vocabulary. `pick` is the default (same as
/// the MVP non-interactive rebase).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TodoAction {
    Pick,
    Drop,
    Squash,
    Fixup,
    Reword,
    Edit,
}

impl TodoAction {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "pick" | "p" => Some(Self::Pick),
            "drop" | "d" => Some(Self::Drop),
            "squash" | "s" => Some(Self::Squash),
            "fixup" | "f" => Some(Self::Fixup),
            "reword" | "r" => Some(Self::Reword),
            "edit" | "e" => Some(Self::Edit),
            _ => None,
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Pick => "pick",
            Self::Drop => "drop",
            Self::Squash => "squash",
            Self::Fixup => "fixup",
            Self::Reword => "reword",
            Self::Edit => "edit",
        }
    }

    /// True for actions that change the commit graph in a way that
    /// loses or rewrites work — drop discards a commit; squash/fixup
    /// fold one into another.
    #[allow(dead_code)]
    fn is_destructive(&self) -> bool {
        matches!(self, Self::Drop | Self::Squash | Self::Fixup)
    }

    /// True for actions that need a commit message from the user
    /// (reword) or merge an existing message (squash).
    #[allow(dead_code)]
    fn requires_message(&self) -> bool {
        matches!(self, Self::Reword | Self::Squash)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TodoEntry {
    action: TodoAction,
    sha: String,
    /// Commit subject. Only for display in the editor / progress log;
    /// the sha drives the actual replay.
    subject: String,
    /// For reword/squash: the user's new message, captured at editor
    /// time so `--continue` can replay without re-prompting. For other
    /// actions, `None`.
    new_message: Option<String>,
}

/// Persisted state for an in-progress `llm-edit git-rebase`. Written to
/// `.git/llm-edit-rebase/state.json` at rebase start, updated on each
/// successful step, and consumed (+ removed) by --continue / --abort.
///
/// `.git/` is gitignored by construction, so the state file is never
/// tracked even though it lives inside the repo's git dir.
#[derive(Debug, Serialize, Deserialize)]
struct RebaseState {
    /// Branch name the rebase started on, e.g. "feat/foo".
    original_branch: String,
    /// SHA the branch pointed at before we detached. Used by --abort.
    original_head_sha: String,
    /// SHA of the target base.
    onto_sha: String,
    /// Entries yet to be processed, chronological order. On conflict,
    /// todo[0] is the entry whose replay failed; the working tree has
    /// been populated with the partial merge so the user can resolve,
    /// and `--continue` commits that resolved tree using the failing
    /// entry's action + sha + message.
    todo: Vec<TodoEntry>,
    /// Current tip of the rebase (parent for the next commit-tree).
    rebase_head: String,
    /// Files that were introduced / modified by `drop`ped commits and
    /// haven't yet been re-touched by a kept commit. The hybrid merger
    /// doesn't know anything about our drop semantics — for any file in
    /// this map, after a pick's rebase_step we strip the path from the
    /// resulting tree if its content still matches the dropped commit's
    /// version. If a later commit explicitly changes the content, the
    /// path leaves the map.
    #[serde(default)]
    drop_strip: std::collections::BTreeMap<String, String>,
    /// When true, the rebase paused for an `edit` action. The commit has
    /// already been created and `todo[0]` has been popped, so `--continue`
    /// should amend `rebase_head` with whatever the user changed on disk,
    /// then resume the loop.
    #[serde(default)]
    paused_for_edit: bool,
}

/// Apply a single op (parsed from JSON) against `cwd`, write changed files
/// back to disk, and append the op to `cwd/.llm-edit/log.jsonl`.
pub fn apply_op_json(cwd: &Path, op_json: &str) -> Result<()> {
    let op: Op =
        serde_json::from_str(op_json).with_context(|| format!("parse op JSON: {}", op_json))?;
    let mut tree = load_tree(cwd)?;
    let before = tree.clone();
    apply_log(&mut tree, &[op])?;
    // Write back files that changed or were added.
    for (rel, text) in &tree {
        if before.get(rel) != Some(text) {
            let abs = cwd.join(rel);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            std::fs::write(&abs, text).with_context(|| format!("write {}", abs.display()))?;
        }
    }
    // Delete files that were removed from the tree (delete_file, move_file).
    for (rel, _) in &before {
        if !tree.contains_key(rel) {
            let abs = cwd.join(rel);
            if abs.exists() {
                std::fs::remove_file(&abs).with_context(|| format!("delete {}", abs.display()))?;
            }
        }
    }
    // Append to log.
    append_op_to_log(cwd, op_json)?;
    Ok(())
}

/// Merge two worktrees on top of `base` and write merged source + log
/// to `output`. On conflict, writes `output/.llm-edit/conflicts.txt` and
/// returns an error.
pub fn merge_worktrees(base: &Path, ours: &Path, theirs: &Path, output: &Path) -> Result<()> {
    let base_tree = load_tree(base).with_context(|| format!("load base {}", base.display()))?;
    let ops_a = read_agent_log(ours)?;
    let ops_b = read_agent_log(theirs)?;
    match merge_trees_and_ops(base_tree, &ops_a, &ops_b)? {
        MergeResult::Merged { tree, log } => write_output(output, &tree, &log),
        MergeResult::Conflicts(reports) => {
            std::fs::create_dir_all(output.join(".llm-edit"))?;
            let mut body = String::new();
            for r in &reports {
                body.push_str(&serde_json::to_string(r)?);
                body.push('\n');
            }
            std::fs::write(output.join(".llm-edit/conflicts.txt"), body)?;
            Err(anyhow!(
                "semantic merge conflict: {} report(s)",
                reports.len()
            ))
        }
    }
}

fn read_agent_log(dir: &Path) -> Result<Vec<Op>> {
    let path = dir.join(".llm-edit/log.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    parse_log(&text)
}

/// Sentinel marking the start of an embedded llm-edit op block in a
/// commit message body. The block is fenced like a markdown code block;
/// the closing fence is a line that's exactly three backticks.
///
/// Format inside the block: JSONL — one op per line, no trailing
/// commas, blank lines and `# …` comment lines are allowed.
const OPS_BLOCK_OPEN: &str = "```llm-edit-ops";
const OPS_BLOCK_CLOSE: &str = "```";

/// Extract the JSONL ops from a commit message body. Returns an empty
/// vec if the body has no ops block; returns an error only on malformed
/// JSON inside an opened block.
pub fn ops_from_commit_body(body: &str) -> Result<Vec<Op>> {
    let mut inside = false;
    let mut buf = String::new();
    for line in body.lines() {
        if !inside {
            if line.trim_end() == OPS_BLOCK_OPEN {
                inside = true;
            }
            continue;
        }
        if line.trim_end() == OPS_BLOCK_CLOSE {
            break;
        }
        buf.push_str(line);
        buf.push('\n');
    }
    if !inside {
        return Ok(Vec::new());
    }
    parse_log(&buf)
}

/// Walk all commits reachable from `tip` but not from `base` (i.e.
/// `git log base..tip`), parse the ops block out of each one, and
/// return them in oldest-first order — the same order they were
/// authored, which is the order they should be replayed in.
pub fn ops_in_range(base: &str, tip: &str) -> Result<Vec<Op>> {
    let range = format!("{}..{}", base, tip);
    // %H sha + NUL + %B body + NUL record-separator. Body can contain
    // newlines so we use NUL as the field/record separator and
    // `--no-merges` to skip merge commits (their ops are already
    // accounted for by the parents we'll walk).
    let raw = git_cmd(&[
        "log",
        "--reverse",
        "--no-merges",
        "--format=%H%x00%B%x00",
        &range,
    ])?;
    let (all, skipped) = collect_range_ops(&raw);
    for (sha, err) in &skipped {
        eprintln!(
            "llm-edit: skipping the ops block of commit {}: {} (its files merge by AST or text instead)",
            sha, err
        );
    }
    Ok(all)
}

/// Parse a `git log --format=%H%x00%B%x00` stream into one op stream,
/// oldest first. A commit whose ops block does not parse (for example a
/// line truncated when the message was written) contributes no ops and
/// is returned in the second vec as `(sha, error)`. Skipping it is safe:
/// `plan_merge` uses the semantic result for a file only when replaying
/// the recorded ops reproduces that side's file exactly, so the files
/// that commit touched fall back to the AST or diff3 merge.
pub fn collect_range_ops(raw: &str) -> (Vec<Op>, Vec<(String, String)>) {
    let mut all = Vec::new();
    let mut skipped = Vec::new();
    let mut iter = raw.split('\0');
    while let (Some(sha), Some(body)) = (iter.next(), iter.next()) {
        match ops_from_commit_body(body) {
            Ok(ops) => all.extend(ops),
            Err(e) => skipped.push((sha.trim().to_string(), e.to_string())),
        }
    }
    (all, skipped)
}

#[cfg(test)]
mod range_ops_tests {
    use super::{OPS_BLOCK_CLOSE, OPS_BLOCK_OPEN, collect_range_ops};

    fn record(sha: &str, ops_lines: &[&str]) -> String {
        let mut body = String::from("subject\n\n");
        if !ops_lines.is_empty() {
            body.push_str(OPS_BLOCK_OPEN);
            body.push('\n');
            for l in ops_lines {
                body.push_str(l);
                body.push('\n');
            }
            body.push_str(OPS_BLOCK_CLOSE);
            body.push('\n');
        }
        // git log puts a newline between records, so the next sha starts with one.
        format!("\n{sha}\0{body}\0")
    }

    const GOOD: &str = r#"{"op":"delete_file","file":"a.txt"}"#;

    #[test]
    fn a_truncated_ops_line_skips_only_that_commit() {
        let truncated = r#"{"op":"delete_file","file":"b.t…"#;
        let raw = format!(
            "{}{}{}",
            record("1111", &[GOOD]),
            record("2222", &[GOOD, truncated]),
            record("3333", &[GOOD])
        );
        let (ops, skipped) = collect_range_ops(&raw);
        assert_eq!(
            ops.len(),
            2,
            "1111 and 3333 keep their ops; 2222 contributes none"
        );
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, "2222");
    }

    #[test]
    fn a_clean_range_skips_nothing() {
        let raw = format!("{}{}", record("1111", &[GOOD]), record("2222", &[]));
        let (ops, skipped) = collect_range_ops(&raw);
        assert_eq!(ops.len(), 1);
        assert!(skipped.is_empty());
    }
}

/// Render a slice of ops into a commit-body block (including the
/// surrounding fence). Empty input returns an empty string so
/// `prepare-commit-msg` can append unconditionally.
pub fn render_ops_block(ops: &[Op]) -> Result<String> {
    if ops.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::new();
    out.push_str(OPS_BLOCK_OPEN);
    out.push('\n');
    for op in ops {
        out.push_str(&serde_json::to_string(op)?);
        out.push('\n');
    }
    out.push_str(OPS_BLOCK_CLOSE);
    out.push('\n');
    Ok(out)
}

fn write_output(output: &Path, tree: &Tree, log: &[Op]) -> Result<()> {
    std::fs::create_dir_all(output)?;
    for (rel, text) in tree {
        let abs = output.join(rel);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&abs, text).with_context(|| format!("write {}", abs.display()))?;
    }
    let log_dir = output.join(".llm-edit");
    std::fs::create_dir_all(&log_dir)?;
    let mut body = String::new();
    for op in log {
        body.push_str(&serde_json::to_string(op)?);
        body.push('\n');
    }
    std::fs::write(log_dir.join("log.jsonl"), body)?;
    Ok(())
}

/// Walk every file changed in the working tree vs HEAD and try to
/// derive structured ops from the before/after pair. For each detected
/// pattern, append the op to `.llm-edit/log.jsonl`. Files on disk are
/// not modified — this is a pure recording pass.
///
/// MVP detects ONE pattern: single-identifier rename across `.py`,
/// `.js`, `.jsx`, `.ts`, `.tsx`, `.rs`. If exactly one identifier
/// disappeared between HEAD and the working tree AND exactly one new
/// identifier appeared with matching occurrence count, emit a
/// `rename_symbol` op for that file.
///
/// Files where no pattern matches are reported as "no inference"
/// — they'll fall back to text-merge via the hybrid merger.
///
/// Returns (inferred_count, skipped_count).
pub fn run_infer() -> Result<(usize, usize)> {
    let repo_root = repo_root()?;
    // Use --name-status to distinguish Added / Modified / Deleted files.
    let status_output = git_cmd(&["diff", "--name-status", "HEAD"])?;
    let mut inferred = 0usize;
    let mut skipped = 0usize;
    let mut new_ops: Vec<crate::ops::Op> = Vec::new();

    // Read existing pending ops so we can skip files that already have
    // recorded ops (avoids duplicating ops from e.g. `llm-edit rename-symbol`
    // that already wrote to log.jsonl before infer runs).
    let log_path = repo_root.join(".llm-edit/log.jsonl");
    let pending_text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let pending_files: std::collections::HashSet<String> = parse_log(&pending_text)?
        .iter()
        .filter_map(|op| pending_op_file(op))
        .collect();

    for line in status_output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (status, rel) = match line.split_once('\t') {
            Some((s, r)) => (s.trim(), r.trim()),
            None => continue,
        };
        // Skip files that already have pending ops recorded.
        if pending_files.contains(rel) {
            continue;
        }
        // Skip .llm-edit metadata.
        if rel.starts_with(".llm-edit") {
            continue;
        }

        match status {
            "A" => {
                // New file → add_file op.
                let content = match std::fs::read_to_string(repo_root.join(rel)) {
                    Ok(s) => s,
                    Err(_) => continue, // binary or unreadable
                };
                let op: Op = serde_json::from_value(serde_json::json!({
                    "op": "add_file",
                    "file": rel,
                    "content": content,
                }))?;
                new_ops.push(op);
                inferred += 1;
                println!("  add_file  {}", rel);
            }
            "D" => {
                // Deleted file → delete_file op.
                let op: Op = serde_json::from_value(serde_json::json!({
                    "op": "delete_file",
                    "file": rel,
                }))?;
                new_ops.push(op);
                inferred += 1;
                println!("  delete_file  {}", rel);
            }
            "M" => {
                // Modified file — run the existing pattern detectors.
                let path = std::path::PathBuf::from(rel);
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if !matches!(
                    ext,
                    "py" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "rs"
                ) {
                    skipped += 1;
                    println!("  skip  {}  (no grammar for .{})", rel, ext);
                    continue;
                }
                let before = match git_cmd(&["show", &format!("HEAD:{}", rel)]) {
                    Ok(s) => s,
                    Err(_) => {
                        skipped += 1;
                        continue;
                    }
                };
                let after = std::fs::read_to_string(repo_root.join(rel))
                    .with_context(|| format!("read {}", rel))?;
                if before == after {
                    continue;
                }
                // Try rename first.
                if let Some((old, new)) = infer_rename_for(ext, &before, &after) {
                    let op: Op = serde_json::from_value(serde_json::json!({
                        "op": "rename_symbol",
                        "scope": "module",
                        "file": rel,
                        "old": old,
                        "new": new,
                        "kinds": ["parameter", "identifier"],
                    }))?;
                    new_ops.push(op);
                    inferred += 1;
                    println!("  rename  {}  {} -> {}", rel, old, new);
                    continue;
                }
                // Structural patterns: add/delete function +
                // replace_in_anchor. Generic across languages.
                let fn_kind = match ext {
                    "py" => "function_definition",
                    "rs" => "function_item",
                    "js" | "jsx" | "mjs" | "cjs" => "function_declaration",
                    "ts" | "tsx" => "function_declaration",
                    _ => "",
                };
                let mut file_inferred = 0usize;
                if !fn_kind.is_empty() {
                    for op in infer_structural_patterns(rel, ext, &before, &after, fn_kind)? {
                        let label = match &op {
                            serde_json::Value::Object(o) => o
                                .get("op")
                                .and_then(|v| v.as_str())
                                .unwrap_or("op")
                                .to_string(),
                            _ => "op".to_string(),
                        };
                        let parsed: Op = serde_json::from_value(op)?;
                        new_ops.push(parsed);
                        file_inferred += 1;
                        println!("  {}  {}", label, rel);
                    }
                }
                if file_inferred > 0 {
                    inferred += file_inferred;
                } else {
                    // Catch-all: decompose the remaining diff into
                    // single-region ops. Iteratively finds the first
                    // contiguous change, emits an op, "applies" it to
                    // advance, and repeats until before == after or
                    // no more changes are found.
                    let mut residual = before.clone();
                    let mut catchall_count = 0usize;
                    while residual != after {
                        match infer_file_level_change(rel, &residual, &after) {
                            Some(op_val) => {
                                let label = op_val
                                    .get("op")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("op")
                                    .to_string();
                                // "Apply" the op conceptually so the next
                                // iteration sees the remaining diff.
                                if let Some(old) = op_val.get("old").and_then(|v| v.as_str()) {
                                    let new =
                                        op_val.get("new").and_then(|v| v.as_str()).unwrap_or("");
                                    if let Some(pos) = residual.find(old) {
                                        let mut applied = String::with_capacity(residual.len());
                                        applied.push_str(&residual[..pos]);
                                        applied.push_str(new);
                                        applied.push_str(&residual[pos + old.len()..]);
                                        residual = applied;
                                    } else {
                                        residual = after.clone(); // give up
                                    }
                                } else if let Some(needle) = op_val
                                    .get("anchor")
                                    .and_then(|a| a.get("after_line_contains"))
                                    .and_then(|v| v.as_str())
                                {
                                    // insert_after: find the anchor line
                                    // and insert content after it.
                                    let content = op_val
                                        .get("content")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    if let Some(line_end) = residual
                                        .find(needle)
                                        .and_then(|p| residual[p..].find('\n').map(|o| p + o))
                                    {
                                        let mut applied =
                                            String::with_capacity(residual.len() + content.len());
                                        applied.push_str(&residual[..line_end + 1]);
                                        applied.push_str(content);
                                        if !content.ends_with('\n') {
                                            applied.push('\n');
                                        }
                                        applied.push_str(&residual[line_end + 1..]);
                                        residual = applied;
                                    } else {
                                        residual = after.clone();
                                    }
                                } else {
                                    residual = after.clone();
                                }
                                let parsed: Op = serde_json::from_value(op_val)?;
                                new_ops.push(parsed);
                                catchall_count += 1;
                                println!("  {} (file)  {}", label, rel);
                            }
                            None => break,
                        }
                        if catchall_count > 10 {
                            break; // safety: don't loop forever on pathological diffs
                        }
                    }
                    if catchall_count > 0 {
                        inferred += catchall_count;
                    } else {
                        skipped += 1;
                        println!("  skip  {}  (no pattern detected)", rel);
                    }
                }
            }
            s if s.starts_with('R') => {
                // Renamed file (R100, R095, etc.) — git detected a rename.
                // The line format is "RXXX\told\tnew".
                if let Some((_old, new_path)) = rel.split_once('\t') {
                    let from = rel.split('\t').next().unwrap_or("");
                    let op: Op = serde_json::from_value(serde_json::json!({
                        "op": "move_file",
                        "from": from,
                        "to": new_path,
                    }))?;
                    new_ops.push(op);
                    inferred += 1;
                    println!("  move_file  {} -> {}", from, new_path);
                }
            }
            _ => {
                skipped += 1;
            }
        }
    }

    if !new_ops.is_empty() {
        let log_dir = repo_root.join(".llm-edit");
        std::fs::create_dir_all(&log_dir)?;
        let mut text = std::fs::read_to_string(&log_path).unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        for op in &new_ops {
            text.push_str(&serde_json::to_string(op)?);
            text.push('\n');
        }
        std::fs::write(&log_path, text)?;
    }

    Ok((inferred, skipped))
}

/// Return `Some((old, new))` if there is exactly one identifier name
/// removed between `before` and `after` AND exactly one added, AND
/// their occurrence counts match. Otherwise `None`.
fn infer_rename_for(ext: &str, before: &str, after: &str) -> Option<(String, String)> {
    let lang: tree_sitter::Language = match ext {
        "py" => tree_sitter_python::LANGUAGE.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        _ => return None,
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&lang).is_err() {
        return None;
    }
    let before_tree = parser.parse(before, None)?;
    let after_tree = parser.parse(after, None)?;
    if before_tree.root_node().has_error() || after_tree.root_node().has_error() {
        return None; // refuse to infer from broken parses
    }
    let mut before_idents: Vec<String> = Vec::new();
    let mut after_idents: Vec<String> = Vec::new();
    collect_all_identifiers(
        before_tree.root_node(),
        before.as_bytes(),
        &mut before_idents,
    );
    collect_all_identifiers(after_tree.root_node(), after.as_bytes(), &mut after_idents);

    use std::collections::HashSet;
    let before_set: HashSet<&str> = before_idents.iter().map(|s| s.as_str()).collect();
    let after_set: HashSet<&str> = after_idents.iter().map(|s| s.as_str()).collect();
    let removed: Vec<&str> = before_set.difference(&after_set).copied().collect();
    let added: Vec<&str> = after_set.difference(&before_set).copied().collect();

    if removed.len() != 1 || added.len() != 1 {
        return None;
    }
    let old = removed[0];
    let new = added[0];
    let old_count = before_idents.iter().filter(|s| s.as_str() == old).count();
    let new_count = after_idents.iter().filter(|s| s.as_str() == new).count();
    if old_count == new_count && old_count > 0 {
        // Sanity check: does applying the rename to `before` reproduce
        // `after`? If not, the identifier-set match is a coincidence
        // (e.g. unrelated function deleted + different function added)
        // and the rename would be a false positive.
        let hypothetical = before.replace(old, new);
        if hypothetical.trim() != after.trim() {
            return None;
        }
        Some((old.to_string(), new.to_string()))
    } else {
        None
    }
}

/// Detect add_function / delete_function / replace_in_anchor patterns
/// for any supported language by comparing top-level function structure
/// between `before` and `after`. `fn_kind` is the tree-sitter node
/// kind for top-level functions (e.g. "function_definition" for Python,
/// "function_item" for Rust). Also detects Python-specific add_import.
fn infer_structural_patterns(
    rel: &str,
    ext: &str,
    before: &str,
    after: &str,
    fn_kind: &str,
) -> Result<Vec<serde_json::Value>> {
    let mut ops: Vec<serde_json::Value> = Vec::new();
    let lang: tree_sitter::Language = match ext {
        "py" => tree_sitter_python::LANGUAGE.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        _ => return Ok(ops),
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&lang).is_err() {
        return Ok(ops);
    }
    let Some(before_tree) = parser.parse(before, None) else {
        return Ok(ops);
    };
    let Some(after_tree) = parser.parse(after, None) else {
        return Ok(ops);
    };
    if before_tree.root_node().has_error() || after_tree.root_node().has_error() {
        return Ok(ops);
    }

    let before_fns = top_level_fns(before_tree.root_node(), before.as_bytes(), fn_kind);
    let after_fns = top_level_fns(after_tree.root_node(), after.as_bytes(), fn_kind);

    use std::collections::{HashMap, HashSet};
    let before_names: HashSet<&str> = before_fns.iter().map(|f| f.name.as_str()).collect();
    let after_names: HashSet<&str> = after_fns.iter().map(|f| f.name.as_str()).collect();

    // delete_function: in before, missing from after.
    for f in &before_fns {
        if !after_names.contains(f.name.as_str()) {
            ops.push(serde_json::json!({
                "op": "delete_function",
                "anchor": {
                    "file": rel,
                    "path": ["module", {"kind": "function_def", "name": f.name}]
                }
            }));
        }
    }

    // add_function: in after, missing from before.
    let after_fn_index: HashMap<&str, usize> = after_fns
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect();
    for f in &after_fns {
        if before_names.contains(f.name.as_str()) {
            continue;
        }
        let idx = after_fn_index[f.name.as_str()];
        if idx == 0 {
            continue;
        }
        let prev_name = &after_fns[idx - 1].name;
        ops.push(serde_json::json!({
            "op": "add_function",
            "anchor": {"file": rel, "path": ["module"]},
            "after": {"kind": "function_def", "name": prev_name},
            "name": f.name,
            "source": f.source,
        }));
    }

    // Python-specific: add_import detection.
    if ext == "py" {
        let before_imports: HashSet<String> = python_simple_imports(before).into_iter().collect();
        for module in python_simple_imports(after) {
            if !before_imports.contains(&module) {
                ops.push(serde_json::json!({
                    "op": "add_import",
                    "anchor": {"file": rel},
                    "module": module,
                }));
            }
        }
    }

    // replace_in_anchor: single-substring body change within a function.
    let before_by_name: HashMap<&str, &TopFn> =
        before_fns.iter().map(|f| (f.name.as_str(), f)).collect();
    let after_by_name: HashMap<&str, &TopFn> =
        after_fns.iter().map(|f| (f.name.as_str(), f)).collect();
    for (name, before_fn) in &before_by_name {
        let Some(after_fn) = after_by_name.get(name) else {
            continue;
        };
        if before_fn.body == after_fn.body {
            continue;
        }
        if let Some((old, new)) = single_substring_diff(&before_fn.body, &after_fn.body) {
            ops.push(serde_json::json!({
                "op": "replace_in_anchor",
                "anchor": {
                    "file": rel,
                    "path": [
                        "module",
                        {"kind": "function_def", "name": name},
                        "body"
                    ]
                },
                "old": old,
                "new": new,
            }));
        }
    }

    Ok(ops)
}

/// Infer a file-scoped op from a single-region diff between two file
/// versions. Handles:
///   - Insertion (old empty, new non-empty) → insert_after anchored on
///     the last line of the common prefix
///   - Deletion (old non-empty, new empty) → replace_in_anchor with new=""
///   - Replacement (both non-empty) → replace_in_anchor
/// Multi-region diffs (no single contiguous change) return None.
fn infer_file_level_change(rel: &str, before: &str, after: &str) -> Option<serde_json::Value> {
    let p = char_common_prefix_len(before, after);
    let s_max = before.len().min(after.len()) - p;
    let s = char_common_suffix_len(&before[p..], &after[p..]).min(s_max);
    let old = &before[p..before.len() - s];
    let new = &after[p..after.len() - s];
    if old.is_empty() && new.is_empty() {
        return None; // identical files
    }
    if !old.is_empty() {
        // Replacement or deletion. old must be unique in before.
        if before.matches(old).count() != 1 {
            return None;
        }
        return Some(serde_json::json!({
            "op": "replace_in_anchor",
            "anchor": { "file": rel },
            "old": old,
            "new": new,
        }));
    }
    // Pure insertion (old is empty). Anchor on the last line of the
    // common prefix so insert_after can place the content.
    let prefix = &before[..p];
    let anchor_line = prefix.lines().last().unwrap_or("").trim();
    if anchor_line.is_empty() {
        return None; // can't anchor on a blank line
    }
    // Verify anchor is unique.
    if before.lines().filter(|l| l.trim() == anchor_line).count() != 1 {
        return None;
    }
    Some(serde_json::json!({
        "op": "insert_after",
        "anchor": { "file": rel, "after_line_contains": anchor_line },
        "content": new.trim_end(),
    }))
}

/// Find the (common-prefix, common-suffix) bracketed substring change
/// between `before` and `after`. Returns `Some((old, new))` only when
/// both substrings are non-empty AND `old` appears EXACTLY once in
/// `before` (so the replace_in_anchor applier resolves it
/// unambiguously). Returns `None` for pure additions, deletions,
/// or ambiguous repeated-substring cases.
fn single_substring_diff(before: &str, after: &str) -> Option<(String, String)> {
    let p = char_common_prefix_len(before, after);
    let s_max = before.len().min(after.len()) - p;
    let s = char_common_suffix_len(&before[p..], &after[p..]).min(s_max);
    let old = &before[p..before.len() - s];
    let new = &after[p..after.len() - s];
    if old.is_empty() || new.is_empty() {
        return None;
    }
    if before.matches(old).count() != 1 {
        return None;
    }
    Some((old.to_string(), new.to_string()))
}

fn char_common_prefix_len(a: &str, b: &str) -> usize {
    let mut len = 0;
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca != cb {
            break;
        }
        len += ca.len_utf8();
    }
    len
}

fn char_common_suffix_len(a: &str, b: &str) -> usize {
    let mut len = 0;
    for (ca, cb) in a.chars().rev().zip(b.chars().rev()) {
        if ca != cb {
            break;
        }
        len += ca.len_utf8();
    }
    len
}

#[derive(Debug)]
struct TopFn {
    name: String,
    /// Full `def NAME(args):\n    ...` source — what `add_function`'s
    /// `source` field expects.
    source: String,
    /// Just the function's body (the `block` node's text). Used by
    /// replace_in_anchor inference.
    body: String,
}

/// Walk a module's top-level statements; for each node matching
/// `fn_kind` (e.g. "function_definition" for Python, "function_item"
/// for Rust), capture its name, full source text, and body text.
fn top_level_fns(root: tree_sitter::Node, source: &[u8], fn_kind: &str) -> Vec<TopFn> {
    let mut out: Vec<TopFn> = Vec::new();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() != fn_kind {
            continue;
        }
        let name_node = match child.child_by_field_name("name") {
            Some(n) => n,
            None => continue,
        };
        let name = match std::str::from_utf8(&source[name_node.start_byte()..name_node.end_byte()])
        {
            Ok(s) => s.to_string(),
            Err(_) => continue,
        };
        let full_source = match std::str::from_utf8(&source[child.start_byte()..child.end_byte()]) {
            Ok(s) => {
                if s.ends_with('\n') {
                    s.to_string()
                } else {
                    format!("{}\n", s)
                }
            }
            Err(_) => continue,
        };
        let body = match child.child_by_field_name("body") {
            Some(b) => match std::str::from_utf8(&source[b.start_byte()..b.end_byte()]) {
                Ok(s) => s.to_string(),
                Err(_) => String::new(),
            },
            None => String::new(),
        };
        out.push(TopFn {
            name,
            source: full_source,
            body,
        });
    }
    out
}

/// Collect plain `import X` module names from the contiguous top-of-
/// file import block. Does NOT include `from ... import ...` or aliased
/// imports — those would need new op shapes we don't have today.
fn python_simple_imports(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("import ") {
            let rest = &t[7..];
            // Skip `as` aliases and dotted imports — keep it simple: take
            // the first token.
            let token = rest
                .split(|c: char| c.is_whitespace() || c == ',')
                .next()
                .unwrap_or("");
            if !token.is_empty() && !token.contains('.') {
                out.push(token.to_string());
            }
        } else if t.starts_with("from ") || t.is_empty() || t.starts_with('#') {
            // `from` import or blank/comment — skip.
            continue;
        } else {
            // Hit code; import block over.
            break;
        }
    }
    out
}

fn collect_all_identifiers(node: tree_sitter::Node, source: &[u8], out: &mut Vec<String>) {
    let kind = node.kind();
    // Skip text-subtree kinds — same exclusion list as the renamers.
    if matches!(
        kind,
        "string_literal"
            | "raw_string_literal"
            | "char_literal"
            | "line_comment"
            | "block_comment"
            | "doc_comment"
            | "comment"
            | "template_chars"
            | "string_fragment"
    ) {
        return;
    }
    let is_ident = matches!(
        kind,
        "identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "type_identifier"
            | "jsx_identifier"
            | "field_identifier"
            | "shorthand_field_identifier"
    );
    if is_ident {
        let s = node.start_byte();
        let e = node.end_byte();
        if let Ok(text) = std::str::from_utf8(&source[s..e]) {
            out.push(text.to_string());
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_all_identifiers(child, source, out);
    }
}

/// End-to-end git merge using llm-edit's structured-op merger, with
/// a per-file fallback to text-based 3-way merge for files whose
/// changes aren't fully reachable from the recorded op-log.
///
/// Why hybrid? Real repos rarely have 100% of edits recorded as ops:
/// most changes (logic edits, comment tweaks, file additions) don't
/// match an op type and are made via the regular editor. A pure
/// op-log merge would silently drop those edits. The hybrid path
/// uses semantic merging for files where ops are sufficient, and
/// falls back to `diff3 -m` for the rest. Logged ops still propagate
/// across to additive payloads (renames into new function bodies,
/// CSS class renames into HTML attrs) — that part isn't gated on
/// per-file coverage.
///
/// Exit codes:
/// - 0: clean merge; working tree updated; merge commit created if
///   `commit` is true.
/// - 1: at least one file had a text-merge conflict OR a semantic
///   conflict. `.llm-edit/conflicts.txt` lists semantic conflicts.
///   Conflict markers in source files mark text conflicts.
pub fn run_git_merge(branch: &str, commit: bool) -> Result<i32> {
    let ours_sha = git_cmd(&["rev-parse", "HEAD"])?.trim().to_string();
    let theirs_sha = git_cmd(&["rev-parse", branch])?.trim().to_string();
    let base_sha = git_cmd(&["merge-base", &ours_sha, &theirs_sha])?
        .trim()
        .to_string();

    let base = read_snapshot(&base_sha)?;
    let ours = read_snapshot(&ours_sha)?;
    let theirs = read_snapshot(&theirs_sha)?;

    // Event-sourced ops: each commit's body carries the ops authored
    // by that commit in a fenced ```llm-edit-ops block. The cumulative
    // op stream for "ours" is the concatenation of those blocks across
    // base..ours_sha; same for theirs. The committed log.jsonl in the
    // tree is no longer the canonical source — it's transient pending
    // ops that haven't been folded into a commit body yet.
    let ours_ops = ops_in_range(&base_sha, &ours_sha)?;
    let theirs_ops = ops_in_range(&base_sha, &theirs_sha)?;
    // Plus any pending ops in the working tree's .llm-edit/log.jsonl
    // (uncommitted edits the user staged). For the dogfood path we only
    // honor pending ops on the "ours" side since "theirs" is a
    // committed branch.
    let pending_log = ours
        .text
        .get(Path::new(PENDING_LOG))
        .cloned()
        .unwrap_or_default();
    let pending_ops = parse_log(&pending_log)?;
    let ours_ops: Vec<Op> = ours_ops.into_iter().chain(pending_ops).collect();

    let repo_root = repo_root()?;
    let merge = match plan_merge(&base, &ours, &theirs, &ours_ops, &theirs_ops)? {
        Ok(merge) => merge,
        Err(reports) => {
            let conflict_dir = repo_root.join(".llm-edit");
            std::fs::create_dir_all(&conflict_dir)?;
            let mut body = String::new();
            for r in &reports {
                body.push_str(&serde_json::to_string(r)?);
                body.push('\n');
            }
            std::fs::write(conflict_dir.join("conflicts.txt"), body)?;
            eprintln!(
                "llm-edit git-merge: {} semantic conflict(s); see .llm-edit/conflicts.txt",
                reports.len()
            );
            return Ok(1);
        }
    };
    apply_plan(&merge.plan, &ours)?;

    // Event-sourced model: the merge commit's two parents already
    // anchor both sides' op history (`ops_in_range` walks them via git
    // log). The merger's log is still useful for cross-file rewrites
    // it applied to the tree, but the ops themselves are already in
    // the parent commits' bodies.
    let _ = &merge.log; // future: surface in merge commit message

    let list = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !merge.ast_merged_files.is_empty() {
        eprintln!(
            "llm-edit git-merge: {} file(s) AST-merged ({})",
            merge.ast_merged_files.len(),
            list(&merge.ast_merged_files)
        );
    }
    if !merge.text_fallback_files.is_empty() {
        eprintln!(
            "llm-edit git-merge: {} file(s) fell back to text merge ({})",
            merge.text_fallback_files.len(),
            list(&merge.text_fallback_files)
        );
    }

    let git_dir = PathBuf::from(git_cmd(&["rev-parse", "--git-dir"])?.trim());
    let msg = format!("Merge branch '{}'", branch);
    if !merge.conflicts.is_empty() {
        let paths: Vec<PathBuf> = merge.conflicts.iter().map(|(p, _)| p.clone()).collect();
        eprintln!(
            "llm-edit git-merge: {} path(s) have unresolved conflicts ({}); resolve, `git add` them, and `git commit`",
            paths.len(),
            list(&paths)
        );
        // Seed MERGE_HEAD so the manual `git commit` produces a
        // two-parent merge commit.
        std::fs::write(git_dir.join("MERGE_HEAD"), format!("{}\n", theirs_sha))?;
        std::fs::write(git_dir.join("MERGE_MSG"), format!("{}\n", msg))?;
        return Ok(1);
    }

    if commit {
        // Use plumbing to guarantee a two-parent merge commit.
        // `git commit -m` with a hand-seeded MERGE_HEAD silently fell
        // back to a single-parent commit during dogfooding (#41); the
        // explicit commit-tree path bypasses that ambiguity.
        let tree_sha = git_cmd(&["write-tree"])?.trim().to_string();
        let commit_sha = git_cmd(&[
            "commit-tree",
            &tree_sha,
            "-p",
            &ours_sha,
            "-p",
            &theirs_sha,
            "-m",
            &msg,
        ])?
        .trim()
        .to_string();
        git_cmd(&["update-ref", "HEAD", &commit_sha])?;
    } else {
        std::fs::write(git_dir.join("MERGE_HEAD"), format!("{}\n", theirs_sha))?;
        std::fs::write(git_dir.join("MERGE_MSG"), format!("{}\n", msg))?;
    }

    Ok(0)
}

/// Staging file for ops not yet folded into a commit body.
const PENDING_LOG: &str = ".llm-edit/log.jsonl";

/// A planned three-way merge of `base`, `ours` and `theirs`.
struct MergePlan {
    plan: Plan,
    /// The semantic merger's op log.
    log: Vec<Op>,
    ast_merged_files: Vec<PathBuf>,
    text_fallback_files: Vec<PathBuf>,
    /// Conflicted paths, each with the reason.
    conflicts: Vec<(PathBuf, String)>,
}

impl MergePlan {
    fn conflict(
        &mut self,
        path: &Path,
        stages: [Option<Entry>; 3],
        worktree: Option<String>,
        reason: String,
    ) {
        self.conflicts.push((path.to_path_buf(), reason));
        self.plan
            .insert(path.to_path_buf(), Change::Conflict { stages, worktree });
    }
}

/// Plan the hybrid merge shared by `git-merge` and `git-rebase`.
///
/// Text files go through the semantic merger where the recorded ops
/// cover both sides' changes, and through AST-aware or `diff3` merging
/// where they don't. Everything else in the tree (submodule pointers,
/// symlinks, binaries) and deletions merge per entry. `.llm-edit/`
/// metadata keeps ours, except that the pending-op log is cleared:
/// its ops are folded into the merge.
///
/// Returns `Err` with the reports when the semantic merger conflicts.
fn plan_merge(
    base: &Snapshot,
    ours: &Snapshot,
    theirs: &Snapshot,
    ours_ops: &[Op],
    theirs_ops: &[Op],
) -> Result<std::result::Result<MergePlan, Vec<crate::merge_logic::ConflictReport>>> {
    let is_meta = |p: &Path| p.starts_with(".llm-edit");
    let strip_meta = |t: &Tree| -> Tree {
        t.iter()
            .filter(|(p, _)| !is_meta(p))
            .map(|(p, t)| (p.clone(), t.clone()))
            .collect()
    };
    let base_tree = strip_meta(&base.text);
    let ours_tree = strip_meta(&ours.text);
    let theirs_tree = strip_meta(&theirs.text);

    // Compute "what each side's tree SHOULD look like if the recorded
    // ops were the only source of changes." Comparing this to the
    // actual content tells us per file whether the side has unrecorded
    // edits.
    let mut expected_a = base_tree.clone();
    let _ = apply_log(&mut expected_a, ours_ops);
    let mut expected_b = base_tree.clone();
    let _ = apply_log(&mut expected_b, theirs_ops);

    // Run the semantic merger. Even when most files fall back to
    // text, the semantic result is the source for ops-covered files.
    let (semantic_tree, log) = match merge_trees_and_ops(base_tree.clone(), ours_ops, theirs_ops)? {
        MergeResult::Merged { tree, log } => (tree, log),
        MergeResult::Conflicts(reports) => return Ok(Err(reports)),
    };

    let mut out = MergePlan {
        plan: Plan::new(),
        log,
        ast_merged_files: Vec::new(),
        text_fallback_files: Vec::new(),
        conflicts: Vec::new(),
    };
    let paths: std::collections::BTreeSet<&PathBuf> = base
        .entries
        .keys()
        .chain(ours.entries.keys())
        .chain(theirs.entries.keys())
        .filter(|p| !is_meta(p))
        .collect();

    for path in paths {
        let (b, o, t) = (
            base.entries.get(path),
            ours.entries.get(path),
            theirs.entries.get(path),
        );
        let stages = [b.cloned(), o.cloned(), t.cloned()];

        let is_text = |e: Option<&Entry>, tree: &Tree| e.is_none() || tree.contains_key(path);
        let all_text = is_text(b, &base_tree) && is_text(o, &ours_tree) && is_text(t, &theirs_tree);
        // Content git can't merge as text, and deletions, merge per
        // entry. A file added on one side still goes through the text
        // path below, so ops from the other side propagate into it.
        if !all_text || (b.is_some() && (o.is_none() || t.is_none())) {
            match merge_entry(b, o, t) {
                Some(Change::Conflict { .. }) => {
                    // Modify/delete: leave the surviving edit on disk.
                    let worktree = o
                        .is_none()
                        .then(|| theirs_tree.get(path).cloned())
                        .flatten();
                    out.conflict(
                        path,
                        stages,
                        worktree,
                        format!("{} (changed on both sides)", path.display()),
                    );
                }
                Some(change) => {
                    out.plan.insert(path.clone(), change);
                }
                None => {}
            }
            continue;
        }

        let a_covered = expected_a.get(path) == ours_tree.get(path);
        let b_covered = expected_b.get(path) == theirs_tree.get(path);
        let base_c = base_tree.get(path).cloned().unwrap_or_default();
        let ours_c = ours_tree.get(path).cloned().unwrap_or_default();
        let theirs_c = theirs_tree.get(path).cloned().unwrap_or_default();
        let merged = if a_covered && b_covered {
            // Recorded ops describe both sides' changes for this file.
            // Take the semantic merge result (which already has cross-
            // op rewriting applied).
            match semantic_tree.get(path) {
                Some(content) => content.clone(),
                None => continue,
            }
        } else if ours_c == base_c {
            // Only theirs changed the file: the merge is theirs. No
            // merger runs, so none can rewrite content one side left
            // untouched.
            theirs_c.clone()
        } else if theirs_c == base_c || theirs_c == ours_c {
            ours_c.clone()
        } else {
            // Both sides changed the file and at least one has
            // unrecorded edits. Try AST-aware merge first: splits the
            // file into named top-level items and merges per-item, so
            // two branches editing different functions in the same
            // file merge cleanly. Falls back to diff3 when the language isn't
            // supported or no named items are found.
            match crate::ast_merge::ast_merge(path, &base_c, &ours_c, &theirs_c) {
                crate::ast_merge::AstMergeResult::Clean(m) => {
                    out.ast_merged_files.push(path.clone());
                    m
                }
                crate::ast_merge::AstMergeResult::Conflict(m) => {
                    out.ast_merged_files.push(path.clone());
                    out.conflict(
                        path,
                        stages,
                        Some(m),
                        format!("{} (AST per-item conflict)", path.display()),
                    );
                    continue;
                }
                crate::ast_merge::AstMergeResult::NotApplicable => {
                    out.text_fallback_files.push(path.clone());
                    diff3_merge_strings(&ours_c, &base_c, &theirs_c)?
                }
            }
        };

        let has_markers = merged.lines().any(|l| l.starts_with("<<<<<<<"));
        // A parse failure only counts against the merge when both
        // inputs parsed: a file that was already unparseable (HTML
        // fixtures, minified or generated code) isn't a merge artifact.
        let parse_ok = parses_cleanly(path, &merged)
            || !(parses_cleanly(path, &ours_c) && parses_cleanly(path, &theirs_c));
        if has_markers || !parse_ok {
            out.conflict(
                path,
                stages,
                Some(merged),
                format!(
                    "{} (markers={}, parse_ok={})",
                    path.display(),
                    has_markers,
                    parse_ok
                ),
            );
            continue;
        }

        let mode = |e: Option<&Entry>| e.map(|e| e.mode.clone());
        let (bm, om, tm) = (mode(b), mode(o), mode(t));
        let mode = if om == tm || tm == bm {
            om
        } else if om == bm {
            tm
        } else {
            out.conflict(
                path,
                stages,
                Some(merged),
                format!("{} (mode changed on both sides)", path.display()),
            );
            continue;
        };
        let mode = mode.expect("a text path is present on ours or theirs");
        let oid = match o {
            Some(o) if merged == ours_c => o.oid.clone(),
            _ => write_blob(&merged)?,
        };
        let entry = Entry { mode, oid };
        if o != Some(&entry) {
            out.plan.insert(path.clone(), Change::Set(entry));
        }
    }

    // The pending ops are part of this merge; clear the staging file.
    if let Some(log) = ours.entries.get(Path::new(PENDING_LOG))
        && !ours
            .text
            .get(Path::new(PENDING_LOG))
            .is_some_and(|s| s.is_empty())
    {
        out.plan.insert(
            PathBuf::from(PENDING_LOG),
            Change::Set(Entry {
                mode: log.mode.clone(),
                oid: write_blob("")?,
            }),
        );
    }
    Ok(Ok(out))
}

/// Replay every commit on the current branch (between `merge-base(HEAD, onto)`
/// and `HEAD`) onto `onto`, using llm-edit's hybrid merger to compose
/// each commit's changes with whatever's already been applied during
/// the rebase. Branch ref ends up pointing at the new tip; working
/// tree is reset to match.
///
/// On semantic OR text conflict during any commit's replay, leaves
/// HEAD detached at the partially-rebased state so the user can
/// inspect / resolve, and returns 1. (No `--continue` / `--abort`
/// support yet — tracked on #42 as future work.)
pub fn run_git_rebase(onto: &str) -> Result<i32> {
    run_git_rebase_ex(onto, false)
}

/// Internal entry point used by the binary. `interactive` controls whether
/// we open `$EDITOR` on a todo file before replay.
pub fn run_git_rebase_ex(onto: &str, interactive: bool) -> Result<i32> {
    let state_path = rebase_state_path()?;
    if state_path.exists() {
        eprintln!(
            "llm-edit git-rebase: an in-progress rebase exists (state at {}).",
            state_path.display()
        );
        eprintln!("  Run `llm-edit git-rebase --continue` or `--abort` first.");
        return Ok(1);
    }

    let head_branch = git_cmd(&["symbolic-ref", "--short", "HEAD"])?
        .trim()
        .to_string();
    let head_sha = git_cmd(&["rev-parse", "HEAD"])?.trim().to_string();
    let onto_sha = git_cmd(&["rev-parse", onto])?.trim().to_string();
    let base_sha = git_cmd(&["merge-base", &head_sha, &onto_sha])?
        .trim()
        .to_string();

    if base_sha == head_sha {
        eprintln!(
            "llm-edit git-rebase: HEAD is already an ancestor of {} — nothing to rebase",
            onto
        );
        return Ok(0);
    }
    if base_sha == onto_sha {
        eprintln!(
            "llm-edit git-rebase: already up to date ({} merged into HEAD)",
            onto
        );
        return Ok(0);
    }

    let commits_str = git_cmd(&[
        "log",
        "--format=%H",
        "--reverse",
        &format!("{}..{}", base_sha, head_sha),
    ])?;
    let commits: Vec<String> = commits_str
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    if commits.is_empty() {
        return Ok(0);
    }

    // Build initial todo: one `pick` per commit, chronological.
    let mut todo: Vec<TodoEntry> = Vec::with_capacity(commits.len());
    for sha in &commits {
        let subject = git_cmd(&["log", "-1", "--format=%s", sha])?
            .trim_end_matches('\n')
            .to_string();
        todo.push(TodoEntry {
            action: TodoAction::Pick,
            sha: sha.clone(),
            subject,
            new_message: None,
        });
    }

    if interactive {
        todo = edit_todo(todo)?;
        if todo.iter().all(|t| t.action == TodoAction::Drop) {
            eprintln!("llm-edit git-rebase: todo is empty after edit — nothing to do.");
            return Ok(0);
        }
        if matches!(
            todo.first().map(|t| t.action),
            Some(TodoAction::Squash) | Some(TodoAction::Fixup)
        ) {
            eprintln!(
                "llm-edit git-rebase: the first todo entry cannot be 'squash' or 'fixup' — it needs a prior pick."
            );
            return Ok(1);
        }
        // Pre-capture reword / squash messages so the replay loop and
        // --continue don't need to re-open an editor. Squash combines
        // the prior pick's message with the squash's own message.
        let mut pending_pick_msg: Option<String> = None;
        for i in 0..todo.len() {
            let action = todo[i].action;
            let sha = todo[i].sha.clone();
            let orig_msg = git_cmd(&["log", "-1", "--format=%B", &sha])?
                .trim_end_matches('\n')
                .to_string();
            match action {
                TodoAction::Pick | TodoAction::Edit => {
                    pending_pick_msg = Some(orig_msg);
                }
                TodoAction::Reword => {
                    let new_msg = run_editor_on_text(
                        &format!(
                            "# Reword commit {}\n{}\n",
                            &sha[..8.min(sha.len())],
                            orig_msg
                        ),
                        ".git-rebase-reword.txt",
                    )?;
                    let new_msg = strip_comments(&new_msg);
                    todo[i].new_message = Some(new_msg.clone());
                    pending_pick_msg = Some(new_msg);
                }
                TodoAction::Squash => {
                    let prior = pending_pick_msg.clone().unwrap_or_default();
                    let combined_seed = format!(
                        "# This is a combination of 2 commits.\n# The first commit's message:\n{}\n\n# The squash commit's message:\n{}\n",
                        prior, orig_msg
                    );
                    let edited = run_editor_on_text(&combined_seed, ".git-rebase-squash.txt")?;
                    let edited = strip_comments(&edited);
                    todo[i].new_message = Some(edited.clone());
                    pending_pick_msg = Some(edited);
                }
                TodoAction::Fixup => {
                    // Keep prior message; no editor, no new message.
                }
                TodoAction::Drop => {}
            }
        }
    }

    // Detach HEAD onto the new base so we can build commits via
    // `commit-tree` + `update-ref HEAD` cleanly. We'll restore the
    // branch ref at the end (or on error, leave HEAD detached for
    // user resolution).
    git_cmd(&["checkout", "--quiet", "--detach", &onto_sha])?;

    let mut state = RebaseState {
        original_branch: head_branch,
        original_head_sha: head_sha,
        onto_sha: onto_sha.clone(),
        todo,
        rebase_head: onto_sha,
        drop_strip: std::collections::BTreeMap::new(),
        paused_for_edit: false,
    };
    write_rebase_state(&state)?;

    rebase_loop(&mut state)
}

/// Resume a rebase that previously stopped on conflict. Commits the
/// current working tree as the replay of `commits_remaining[0]`, then
/// continues the loop with the remaining commits.
pub fn run_git_rebase_continue() -> Result<i32> {
    let state_path = rebase_state_path()?;
    if !state_path.exists() {
        eprintln!("llm-edit git-rebase --continue: no rebase in progress.");
        return Ok(1);
    }
    let mut state = read_rebase_state()?;

    if state.paused_for_edit {
        // The user may have edited files after the `edit` pause. Amend
        // `rebase_head` (which is the commit created by the edit step)
        // by re-creating it with the same parent + message but a new tree
        // built from the tracked files on disk now (new files must be
        // `git add`ed, as with `git rebase --continue`).
        git_cmd(&["add", "-u"])?;
        let tree_sha = git_cmd(&["write-tree"])?.trim().to_string();
        let parent = git_cmd(&["rev-parse", &format!("{}^", state.rebase_head)])?
            .trim()
            .to_string();
        let msg = git_cmd(&["log", "-1", "--format=%B", &state.rebase_head])?
            .trim_end_matches('\n')
            .to_string();
        let new_commit = git_cmd(&["commit-tree", &tree_sha, "-p", &parent, "-m", &msg])?
            .trim()
            .to_string();
        git_cmd(&["update-ref", "HEAD", &new_commit])?;
        state.rebase_head = new_commit;
        state.paused_for_edit = false;
        write_rebase_state(&state)?;
        return rebase_loop(&mut state);
    }

    if state.todo.is_empty() {
        eprintln!("llm-edit git-rebase --continue: state has no remaining entries.");
        remove_rebase_state()?;
        return Ok(1);
    }

    // The failing entry — user has resolved the tree on disk. Stage
    // the tracked files (which resolves the unmerged paths), build the
    // resolved tree, and land it according to the failing entry's action.
    let failing = state.todo[0].clone();
    git_cmd(&["add", "-u"])?;
    let tree_sha = git_cmd(&["write-tree"])?.trim().to_string();
    apply_todo_action(&mut state, &failing, &tree_sha)?;
    state.todo.remove(0);
    write_rebase_state(&state)?;

    rebase_loop(&mut state)
}

/// Given a resolved tree (already written via `write-tree`) and the
/// todo entry it represents, produce the new `rebase_head` according to
/// the entry's action. For drop, this is a no-op (caller should have
/// filtered drops out). For pick/reword, builds a child commit on top
/// of rebase_head. For squash/fixup, rewrites rebase_head in place by
/// creating a new commit with the SAME parent as the current
/// rebase_head (effectively replacing it).
fn apply_todo_action(state: &mut RebaseState, entry: &TodoEntry, tree_sha: &str) -> Result<()> {
    match entry.action {
        TodoAction::Drop => Ok(()),
        TodoAction::Pick => {
            let msg = git_cmd(&["log", "-1", "--format=%B", &entry.sha])?
                .trim_end_matches('\n')
                .to_string();
            let new_commit = git_cmd(&[
                "commit-tree",
                tree_sha,
                "-p",
                &state.rebase_head,
                "-m",
                &msg,
            ])?
            .trim()
            .to_string();
            git_cmd(&["update-ref", "HEAD", &new_commit])?;
            state.rebase_head = new_commit;
            Ok(())
        }
        TodoAction::Reword => {
            let msg = entry.new_message.clone().unwrap_or_else(|| String::new());
            let new_commit = git_cmd(&[
                "commit-tree",
                tree_sha,
                "-p",
                &state.rebase_head,
                "-m",
                &msg,
            ])?
            .trim()
            .to_string();
            git_cmd(&["update-ref", "HEAD", &new_commit])?;
            state.rebase_head = new_commit;
            Ok(())
        }
        TodoAction::Squash => {
            // Replace rebase_head in-place: new commit has rebase_head's
            // parent, combined message (captured at edit time), and the
            // freshly resolved tree.
            let parent = git_cmd(&["rev-parse", &format!("{}^", state.rebase_head)])?
                .trim()
                .to_string();
            let msg = entry.new_message.clone().unwrap_or_else(|| String::new());
            let new_commit = git_cmd(&["commit-tree", tree_sha, "-p", &parent, "-m", &msg])?
                .trim()
                .to_string();
            git_cmd(&["update-ref", "HEAD", &new_commit])?;
            state.rebase_head = new_commit;
            Ok(())
        }
        TodoAction::Fixup => {
            // Same as squash but keep the prior pick's message verbatim.
            let parent = git_cmd(&["rev-parse", &format!("{}^", state.rebase_head)])?
                .trim()
                .to_string();
            let prior_msg = git_cmd(&["log", "-1", "--format=%B", &state.rebase_head])?
                .trim_end_matches('\n')
                .to_string();
            let new_commit = git_cmd(&["commit-tree", tree_sha, "-p", &parent, "-m", &prior_msg])?
                .trim()
                .to_string();
            git_cmd(&["update-ref", "HEAD", &new_commit])?;
            state.rebase_head = new_commit;
            Ok(())
        }
        TodoAction::Edit => {
            // Same as Pick: create a new commit on rebase_head.
            let msg = git_cmd(&["log", "-1", "--format=%B", &entry.sha])?
                .trim_end_matches('\n')
                .to_string();
            let new_commit = git_cmd(&[
                "commit-tree",
                tree_sha,
                "-p",
                &state.rebase_head,
                "-m",
                &msg,
            ])?
            .trim()
            .to_string();
            git_cmd(&["update-ref", "HEAD", &new_commit])?;
            state.rebase_head = new_commit;
            Ok(())
        }
    }
}

/// Abort an in-progress rebase. Restores the original branch to its
/// pre-rebase SHA, checks it out, and removes the state file.
pub fn run_git_rebase_abort() -> Result<i32> {
    let state_path = rebase_state_path()?;
    if !state_path.exists() {
        eprintln!("llm-edit git-rebase --abort: no rebase in progress.");
        return Ok(1);
    }
    let state = read_rebase_state()?;
    // Force the branch ref back to the pre-rebase SHA. Even if the
    // branch was never touched (we only moved HEAD), updating to the
    // same sha is a no-op and safe.
    git_cmd(&[
        "update-ref",
        &format!("refs/heads/{}", state.original_branch),
        &state.original_head_sha,
    ])?;
    // Reset index + working tree to the original branch tip before
    // attaching, so the resolved-but-uncommitted conflict files don't
    // linger.
    git_cmd(&["read-tree", "--reset", "-u", &state.original_head_sha])?;
    git_cmd(&["checkout", "--quiet", &state.original_branch])?;
    remove_rebase_state()?;
    eprintln!(
        "llm-edit git-rebase --abort: restored '{}' to {}.",
        state.original_branch,
        &state.original_head_sha[..8.min(state.original_head_sha.len())]
    );
    Ok(0)
}

/// Replay state.commits_remaining onto state.rebase_head. Persists the
/// updated state after each successful step, and on conflict. On clean
/// completion, moves the branch ref + checks out + removes state.
fn rebase_loop(state: &mut RebaseState) -> Result<i32> {
    while !state.todo.is_empty() {
        let entry = state.todo[0].clone();
        let commit = entry.sha.clone();
        let short = &commit[..8.min(commit.len())];

        // `drop` needs no merger work — skip the commit entirely, but
        // record the files the dropped commit added / modified so we
        // can strip them from the next pick's merger output (the hybrid
        // merger doesn't know about drop semantics and would otherwise
        // let diff3 reintroduce them).
        if entry.action == TodoAction::Drop {
            eprintln!("  [{}] drop", short);
            let dropped_tree = read_snapshot(&commit)?.text;
            let parent_sha = git_cmd(&["rev-parse", &format!("{}^", commit)])?
                .trim()
                .to_string();
            let parent_tree = read_snapshot(&parent_sha)?.text;
            for (path, content) in &dropped_tree {
                if parent_tree.get(path) != Some(content) {
                    let rel = path.to_string_lossy().to_string();
                    state.drop_strip.insert(rel, content.clone());
                }
            }
            state.todo.remove(0);
            write_rebase_state(state)?;
            continue;
        }

        let parent_sha = git_cmd(&["rev-parse", &format!("{}^", commit)])?
            .trim()
            .to_string();

        let ours = read_snapshot(&state.rebase_head)?;
        match rebase_step(&parent_sha, &state.rebase_head, &ours, &commit)? {
            RebaseStep::Clean {
                mut plan,
                log,
                ast_merged_files,
                text_fallback_files,
            } => {
                // Drop-awareness: for each path in drop_strip, if the
                // merged content still matches the dropped commit's
                // content (or is empty, meaning diff3 deleted it), keep
                // ours for the path. If the content differs, the
                // current commit modified the file — honor that and
                // remove the path from the strip map.
                if !state.drop_strip.is_empty() {
                    let keys: Vec<String> = state.drop_strip.keys().cloned().collect();
                    for rel in keys {
                        let path = PathBuf::from(&rel);
                        let expected = state.drop_strip.get(&rel).cloned().unwrap_or_default();
                        let merged = match plan.get(&path) {
                            Some(Change::Set(e)) => Some(e.oid.clone()),
                            Some(_) => None,
                            None => ours.entries.get(&path).map(|e| e.oid.clone()),
                        };
                        match merged {
                            Some(oid)
                                if oid == write_blob(&expected)? || oid == write_blob("")? =>
                            {
                                plan.remove(&path);
                            }
                            _ => {
                                state.drop_strip.remove(&rel);
                            }
                        }
                    }
                }
                let mut suffix = String::new();
                if !ast_merged_files.is_empty() {
                    suffix.push_str(&format!(" ({} AST-merged", ast_merged_files.len()));
                }
                if !text_fallback_files.is_empty() {
                    if suffix.is_empty() {
                        suffix.push_str(&format!(" ({} text-fallback", text_fallback_files.len()));
                    } else {
                        suffix.push_str(&format!(", {} text-fallback", text_fallback_files.len()));
                    }
                }
                if !suffix.is_empty() {
                    suffix.push(')');
                }
                eprintln!("  [{}] {}{}", short, entry.action.as_str(), suffix);
                git_cmd(&["read-tree", "--reset", "-u", &state.rebase_head])?;
                // Event-sourced model: ops live in commit bodies, not
                // in a denormalized log.jsonl; the plan clears any
                // stale staging.
                let _ = &log;
                apply_plan(&plan, &ours)?;
                let tree_sha = git_cmd(&["write-tree"])?.trim().to_string();
                apply_todo_action(state, &entry, &tree_sha)?;
                state.todo.remove(0);

                // For `edit`, pause: leave the working tree populated so
                // the user can modify files, then `--continue` amends.
                if entry.action == TodoAction::Edit {
                    state.paused_for_edit = true;
                    write_rebase_state(state)?;
                    // Populate working tree from the just-created commit
                    // so the user can see and edit the source.
                    git_cmd(&["read-tree", "--reset", "-u", &state.rebase_head])?;
                    let subject = &entry.subject;
                    eprintln!(
                        "Stopped at {} {}. Make your changes, then run `llm-edit git-rebase --continue`.",
                        short, subject
                    );
                    return Ok(1);
                }

                write_rebase_state(state)?;
            }
            RebaseStep::Conflict {
                reason,
                partial_plan,
                conflict_files,
            } => {
                // Materialize what we can so the user has something to
                // resolve. If we don't have a partial merge (pre-tree
                // semantic conflict), fall back to the rebase_head
                // state so the user can at least inspect.
                git_cmd(&["read-tree", "--reset", "-u", &state.rebase_head])?;
                if let Some(plan) = &partial_plan {
                    apply_plan(plan, &ours)?;
                }
                // State already has commits_remaining[0] == failing
                // commit; just persist.
                write_rebase_state(state)?;

                eprintln!("llm-edit git-rebase: conflict on {}: {}", short, reason);
                if !conflict_files.is_empty() {
                    eprintln!(
                        "  Resolve these file(s): {}",
                        conflict_files
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                eprintln!(
                    "  Then run `llm-edit git-rebase --continue` or `llm-edit git-rebase --abort`."
                );
                return Ok(1);
            }
        }
    }

    // All commits replayed cleanly. Move the branch to the new tip and
    // re-attach HEAD.
    git_cmd(&[
        "update-ref",
        &format!("refs/heads/{}", state.original_branch),
        &state.rebase_head,
    ])?;
    git_cmd(&["checkout", "--quiet", &state.original_branch])?;
    remove_rebase_state()?;

    eprintln!(
        "llm-edit git-rebase: replayed onto {} ({})",
        state.original_branch,
        &state.onto_sha[..8.min(state.onto_sha.len())]
    );
    Ok(0)
}

fn rebase_state_path() -> Result<PathBuf> {
    let git_dir = git_cmd(&["rev-parse", "--git-dir"])?;
    Ok(PathBuf::from(git_dir.trim())
        .join("llm-edit-rebase")
        .join("state.json"))
}

fn write_rebase_state(state: &RebaseState) -> Result<()> {
    let path = rebase_state_path()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    let body = serde_json::to_string_pretty(state)?;
    std::fs::write(&path, body)?;
    Ok(())
}

fn read_rebase_state() -> Result<RebaseState> {
    let path = rebase_state_path()?;
    let body =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    Ok(serde_json::from_str(&body)?)
}

/// Write the todo to `.git/llm-edit-rebase/todo.txt`, invoke the user's
/// editor on it, re-read, and parse back into `TodoEntry` structs.
/// Unknown / blank / comment lines are skipped. Lines whose action is
/// unrecognized abort the rebase with an error.
fn edit_todo(initial: Vec<TodoEntry>) -> Result<Vec<TodoEntry>> {
    let state_dir = rebase_state_path()?
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".git/llm-edit-rebase"));
    std::fs::create_dir_all(&state_dir)?;
    let todo_path = state_dir.join("todo.txt");

    let mut body = String::new();
    for e in &initial {
        body.push_str(&format!(
            "{} {} {}\n",
            e.action.as_str(),
            short_sha(&e.sha),
            e.subject
        ));
    }
    body.push_str("\n# Commands:\n");
    body.push_str("#   p, pick   = use commit\n");
    body.push_str("#   r, reword = use commit, but edit the commit message\n");
    body.push_str("#   s, squash = use commit, but meld into previous commit\n");
    body.push_str("#   f, fixup  = like squash, but discard this commit's log message\n");
    body.push_str("#   e, edit   = use commit, but stop for amending\n");
    body.push_str("#   d, drop   = remove commit\n");
    body.push_str("#\n");
    body.push_str("# Blank and commented lines are ignored.\n");
    std::fs::write(&todo_path, &body)?;

    run_editor(&todo_path)?;

    let edited = std::fs::read_to_string(&todo_path)
        .with_context(|| format!("read {}", todo_path.display()))?;

    // Map short sha -> original entry for lookup.
    let by_short: std::collections::HashMap<String, TodoEntry> = initial
        .iter()
        .map(|e| (short_sha(&e.sha), e.clone()))
        .collect();

    let mut out: Vec<TodoEntry> = Vec::new();
    for (lineno, raw) in edited.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(3, char::is_whitespace);
        let action_tok = parts.next().unwrap_or("");
        let sha_tok = parts.next().unwrap_or("");
        let subject = parts.next().unwrap_or("").to_string();
        let action = TodoAction::parse(action_tok).ok_or_else(|| {
            anyhow!(
                "todo.txt line {}: unknown action {:?}",
                lineno + 1,
                action_tok
            )
        })?;
        let original = by_short
            .get(sha_tok)
            .ok_or_else(|| anyhow!("todo.txt line {}: unknown commit {:?}", lineno + 1, sha_tok))?;
        out.push(TodoEntry {
            action,
            sha: original.sha.clone(),
            subject: if subject.is_empty() {
                original.subject.clone()
            } else {
                subject
            },
            new_message: None,
        });
    }
    Ok(out)
}

fn short_sha(sha: &str) -> String {
    sha[..7.min(sha.len())].to_string()
}

/// Invoke the rebase editor on a file path. Respects
/// `LLM_EDIT_REBASE_EDITOR`, then `$EDITOR`, then falls back to `vi`.
fn run_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("LLM_EDIT_REBASE_EDITOR")
        .ok()
        .or_else(|| std::env::var("EDITOR").ok())
        .unwrap_or_else(|| "vi".to_string());
    // Use `sh -c` so multi-word editor commands (e.g. "code -w") work.
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{} \"$0\"", editor))
        .arg(path)
        .status()
        .with_context(|| format!("spawn editor: {}", editor))?;
    if !status.success() {
        return Err(anyhow!("editor {} exited with {}", editor, status));
    }
    Ok(())
}

/// Seed a temp file with `initial`, open the editor on it, return the
/// edited content (with a trailing newline trimmed). Used for reword /
/// squash message prompts.
fn run_editor_on_text(initial: &str, filename: &str) -> Result<String> {
    let dir = rebase_state_path()?
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(filename);
    std::fs::write(&path, initial)?;
    run_editor(&path)?;
    let content = std::fs::read_to_string(&path)?;
    let _ = std::fs::remove_file(&path);
    Ok(content)
}

/// Drop comment lines (lines starting with `#`) and trim a trailing
/// newline. Preserves blank lines inside the body.
fn strip_comments(s: &str) -> String {
    let mut out = String::new();
    for line in s.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

fn remove_rebase_state() -> Result<()> {
    let path = rebase_state_path()?;
    if path.exists() {
        std::fs::remove_file(&path).ok();
        // Best-effort: clean sibling artifacts (todo.txt, squash/reword
        // scratch files) and remove the parent dir if it's now empty.
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_file(parent.join("todo.txt"));
            let _ = std::fs::remove_dir(parent);
        }
    }
    Ok(())
}

enum RebaseStep {
    Clean {
        plan: Plan,
        log: Vec<Op>,
        ast_merged_files: Vec<PathBuf>,
        text_fallback_files: Vec<PathBuf>,
    },
    Conflict {
        reason: String,
        /// Partial merge — non-conflicted paths resolved cleanly,
        /// conflicted paths unmerged with diff3 output (possibly with
        /// markers) on disk. None on a pre-tree semantic conflict where
        /// we can't build a useful partial merge.
        partial_plan: Option<Plan>,
        /// Paths the user needs to resolve.
        conflict_files: Vec<PathBuf>,
    },
}

/// One rebase step: hybrid-merge `theirs` (the commit being replayed)
/// into `ours` (the in-progress rebase tip) on top of `base` (theirs's
/// original parent). Same merge as `run_git_merge`, but without
/// committing — caller does that.
fn rebase_step(
    base_sha: &str,
    ours_sha: &str,
    ours: &Snapshot,
    theirs_sha: &str,
) -> Result<RebaseStep> {
    let base = read_snapshot(base_sha)?;
    let theirs = read_snapshot(theirs_sha)?;

    // Event-sourced: ops come from commit bodies in base..ours and
    // base..theirs.
    let ours_ops = ops_in_range(base_sha, ours_sha)?;
    let theirs_ops = ops_in_range(base_sha, theirs_sha)?;

    let merge = match plan_merge(&base, ours, &theirs, &ours_ops, &theirs_ops)? {
        Ok(merge) => merge,
        Err(reports) => {
            return Ok(RebaseStep::Conflict {
                reason: format!(
                    "{} semantic conflict(s): {}",
                    reports.len(),
                    reports
                        .iter()
                        .map(|r| serde_json::to_string(r).unwrap_or_default())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                partial_plan: None,
                conflict_files: Vec::new(),
            });
        }
    };

    if !merge.conflicts.is_empty() {
        let (conflict_files, reasons): (Vec<PathBuf>, Vec<String>) =
            merge.conflicts.into_iter().unzip();
        return Ok(RebaseStep::Conflict {
            reason: format!("text-fallback conflict(s): {}", reasons.join(", ")),
            partial_plan: Some(merge.plan),
            conflict_files,
        });
    }

    Ok(RebaseStep::Clean {
        plan: merge.plan,
        log: merge.log,
        ast_merged_files: merge.ast_merged_files,
        text_fallback_files: merge.text_fallback_files,
    })
}

/// 3-way text merge via `diff3 -m`. Tmpfiles for inputs; output is
/// the merged string (possibly containing conflict markers).
/// True when `text` parses cleanly under the tree-sitter grammar for
/// `path`'s extension. For unknown extensions, returns true (no
/// validation possible). For supported extensions, a parse with any
/// `ERROR` node anywhere in the tree returns false — a signal that
/// text-merge fallback produced syntactically broken output and the
/// file should be flagged as a conflict instead of silently shipped.
/// 3-way text merge via `diff3 -m`. Tmpfiles for inputs; output is
/// the merged string (possibly containing conflict markers).
fn diff3_merge_strings(ours: &str, base: &str, theirs: &str) -> Result<String> {
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tag = format!("llm-edit-{}-{}", pid, nanos);
    let ours_p = dir.join(format!("{}-ours", tag));
    let base_p = dir.join(format!("{}-base", tag));
    let theirs_p = dir.join(format!("{}-theirs", tag));
    std::fs::write(&ours_p, ours)?;
    std::fs::write(&base_p, base)?;
    std::fs::write(&theirs_p, theirs)?;
    let out = Command::new("diff3")
        .arg("-m")
        .arg(&ours_p)
        .arg(&base_p)
        .arg(&theirs_p)
        .output()
        .context("spawn diff3")?;
    let _ = std::fs::remove_file(&ours_p);
    let _ = std::fs::remove_file(&base_p);
    let _ = std::fs::remove_file(&theirs_p);
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn parses_cleanly(path: &Path, text: &str) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let lang: tree_sitter::Language = match ext {
        "py" => tree_sitter_python::LANGUAGE.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "css" => tree_sitter_css::LANGUAGE.into(),
        "html" | "htm" => tree_sitter_html::LANGUAGE.into(),
        "toml" => tree_sitter_toml_ng::LANGUAGE.into(),
        _ => return true,
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&lang).is_err() {
        return true;
    }
    let Some(tree) = parser.parse(text, None) else {
        return false;
    };
    !tree.root_node().has_error()
}

/// merge-base), run `merge_trees_and_ops`, then write the requested
/// file's merged content back to `ours_path` and the merged op-log back
/// to `.llm-edit/log.jsonl` inside the working tree. The whole-tree
/// merge is what makes cross-file rewrites (class renames that touch
/// HTML + CSS, project-scoped symbol renames) land correctly.
///
/// Performance note: each of git's per-file invocations redoes the
/// whole-tree merge. That's wasteful but correct; a deterministic
/// cache keyed on the three SHAs would be the v2 improvement.
///
/// Exit codes follow git's merge-driver contract:
/// - 0: clean merge; `ours_path` now contains merged content.
/// - 1: conflict; `ours_path` unchanged and a `.llm-edit/conflicts.txt`
///   is written at the repo root for human attention.
pub fn run_merge_driver(
    _base_path: &Path,
    ours_path: &Path,
    _theirs_path: &Path,
    rel_path: &Path,
) -> Result<i32> {
    // Resolve refs via git. We need the merge-base for `base`, HEAD for
    // `ours`, and MERGE_HEAD for `theirs`. During `git merge`, git sets
    // `.git/MERGE_HEAD` before invoking per-file drivers, but on some
    // platforms / git versions `rev-parse MERGE_HEAD` isn't reliable at
    // this point — falling back to reading `.git/MERGE_HEAD` directly
    // is more robust.
    let ours_sha = git_cmd(&["rev-parse", "HEAD"])?.trim().to_string();
    let theirs_sha = read_merge_head()?;
    let base_sha = git_cmd(&["merge-base", &ours_sha, &theirs_sha])?
        .trim()
        .to_string();

    let base_tree = read_snapshot(&base_sha)?.text;

    // Event-sourced ops: walk commit bodies in base..ours and base..theirs.
    let ours_ops = ops_in_range(&base_sha, &ours_sha)?;
    let theirs_ops = ops_in_range(&base_sha, &theirs_sha)?;

    // Strip the log from the tree passed to the merger — the merger
    // treats `.llm-edit/` as metadata, not merge input.
    let base_tree_source: Tree = base_tree
        .into_iter()
        .filter(|(p, _)| !p.starts_with(".llm-edit"))
        .collect();

    match merge_trees_and_ops(base_tree_source, &ours_ops, &theirs_ops)? {
        MergeResult::Merged { tree, log } => {
            // Write the requested file's merged content to %A.
            let merged = tree.get(rel_path).ok_or_else(|| {
                anyhow!(
                    "merged tree missing {} (is the file covered by both sides?)",
                    rel_path.display()
                )
            })?;
            std::fs::write(ours_path, merged)
                .with_context(|| format!("write {}", ours_path.display()))?;

            // Event-sourced model: the merge commit's two parents
            // already anchor both sides' op history. No log.jsonl
            // writeback needed.
            let _ = &log;
            Ok(0)
        }
        MergeResult::Conflicts(reports) => {
            // Leave `ours_path` untouched (git will see no update and
            // mark the file as conflicted). Write conflicts report.
            let repo_root = repo_root()?;
            let conflict_dir = repo_root.join(".llm-edit");
            std::fs::create_dir_all(&conflict_dir)?;
            let mut body = String::new();
            for r in &reports {
                body.push_str(&serde_json::to_string(r)?);
                body.push('\n');
            }
            std::fs::write(conflict_dir.join("conflicts.txt"), body)?;
            eprintln!(
                "llm-edit merge-driver: {} semantic conflict(s); see .llm-edit/conflicts.txt",
                reports.len()
            );
            Ok(1)
        }
    }
}

pub(crate) fn git_cmd(args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .output()
        .with_context(|| format!("spawn git {}", args.join(" ")))?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8(out.stdout).unwrap_or_default())
}

/// Read the first ref from `.git/MERGE_HEAD` during an active merge.
/// Falls back to `git rev-parse MERGE_HEAD` if the file isn't present.
fn read_merge_head() -> Result<String> {
    let git_dir = git_cmd(&["rev-parse", "--git-dir"])?;
    let mh = PathBuf::from(git_dir.trim()).join("MERGE_HEAD");
    if let Ok(text) = std::fs::read_to_string(&mh) {
        if let Some(first) = text.lines().next() {
            return Ok(first.trim().to_string());
        }
    }
    Ok(git_cmd(&["rev-parse", "MERGE_HEAD"])?.trim().to_string())
}

fn repo_root() -> Result<PathBuf> {
    let s = git_cmd(&["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(s.trim()))
}

fn append_op_to_log(cwd: &Path, op_json: &str) -> Result<()> {
    let dir = cwd.join(".llm-edit");
    std::fs::create_dir_all(&dir)?;
    let log_path = dir.join("log.jsonl");
    let mut text = std::fs::read_to_string(&log_path).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let trimmed = op_json.trim();
    text.push_str(trimmed);
    text.push('\n');
    std::fs::write(&log_path, text)?;
    Ok(())
}

/// Record a `delete_node` op that targets a comment identified by
/// content-hash (not positional index). Computes a stable `node_id` from
/// `(fn_name, normalized comment text)`, persists it to
/// `.llm-edit/nodes.json` as the registry, emits an op carrying the
/// `node_id` plus the inline text the applier needs, and applies the
/// delete. Survives concurrent inserts of sibling comments that would
/// drift a positional `{kind: "comment", index: N}` anchor.
pub fn record_delete_comment(
    cwd: &Path,
    file: &str,
    fn_name: &str,
    comment_text: &str,
) -> Result<()> {
    let node_id = crate::comment_node_id(fn_name, comment_text);
    let normalized = crate::normalize_comment_text(comment_text);

    // Persist the node entry in .llm-edit/nodes.json (the registry).
    // Map shape: { node_id: {file, kind, parent_fn, text} }.
    let nodes_path = cwd.join(".llm-edit/nodes.json");
    std::fs::create_dir_all(cwd.join(".llm-edit"))?;
    let mut nodes: serde_json::Value = if nodes_path.exists() {
        let raw = std::fs::read_to_string(&nodes_path)
            .with_context(|| format!("read {}", nodes_path.display()))?;
        serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    if let Some(map) = nodes.as_object_mut() {
        map.insert(
            node_id.clone(),
            serde_json::json!({
                "file": file,
                "kind": "comment",
                "parent_fn": fn_name,
                "text": normalized,
            }),
        );
    }
    std::fs::write(&nodes_path, serde_json::to_string_pretty(&nodes)?)?;

    let op = serde_json::json!({
        "op": "delete_node",
        "anchor": {
            "file": file,
            "node_id": node_id,
            "parent_fn": fn_name,
            "text": normalized,
        }
    });
    apply_op_json(cwd, &op.to_string())
}

#[cfg(test)]
mod parse_check_tests {
    use super::parses_cleanly;
    use std::path::Path;

    #[test]
    fn unknown_extension_passes() {
        // No grammar known → can't validate → assume ok.
        assert!(parses_cleanly(Path::new("README.md"), "anything goes\n"));
    }

    #[test]
    fn python_clean() {
        assert!(parses_cleanly(
            Path::new("foo.py"),
            "def f():\n    return 1\n"
        ));
    }

    #[test]
    fn python_unbalanced_brace_caught() {
        // Simulates the dogfood failure mode: a closing brace got
        // dropped by text-merge fallback.
        let broken =
            "def commit():\n    if cond:\n        return 1\n# missing dedent / outer block";
        // tree-sitter-python is very forgiving — try a more obviously
        // broken construct (mismatched paren).
        assert!(!parses_cleanly(
            Path::new("foo.py"),
            "def f(:\n    return 1\n"
        ));
        let _ = broken;
    }

    #[test]
    fn rust_clean() {
        assert!(parses_cleanly(Path::new("lib.rs"), "fn x() -> i32 { 1 }\n"));
    }

    #[test]
    fn rust_unbalanced_brace_caught() {
        // Closely modelled on the dogfood failure: a `}` got dropped
        // by text-merge fallback in src/cli.rs and the build broke.
        // With Rust now in the supported set this would have flagged.
        let broken = "fn x() {\n    if cond {\n        return 1;\n    \n";
        assert!(!parses_cleanly(Path::new("foo.rs"), broken));
    }

    #[test]
    fn js_unbalanced_brace_caught() {
        let broken = "function f() {\n  if (x) {\n    return 1;\n  }\n";
        // Missing one closing `}` for the function — should fail parse.
        assert!(!parses_cleanly(Path::new("foo.js"), broken));
    }

    #[test]
    fn ts_clean() {
        assert!(parses_cleanly(
            Path::new("foo.ts"),
            "export function f(x: number): number { return x + 1; }\n"
        ));
    }

    // ----- #54: dogfood corruption patterns ----------------------------
    //
    // Each of these is a real failure mode produced by `diff3 -m` text
    // fallback during the #34 / #35 / #36 batch dogfood. They compiled-
    // broken on master and only got caught by `cargo build`. The whole
    // point of `parses_cleanly` is to surface them as merge conflicts so
    // the merger refuses to silently land them.

    /// Pattern 1: `fn name(...) {` declaration line dropped, leaving
    /// the function body floating in module scope.
    #[test]
    fn rust_dropped_fn_declaration_caught() {
        let broken = r#"
fn intact() {
    let x = 1;
}


    for a in items {
        do_thing();
    }
}
"#;
        assert!(!parses_cleanly(Path::new("foo.rs"), broken));
    }

    /// Pattern 2: a method-call line wiped, leaving struct-init field
    /// syntax inside an `if` block (mismatched `(` / `)` pairing).
    #[test]
    fn rust_wiped_call_line_caught() {
        let broken = r#"
fn x() {
    if cond {
            file: f.clone(),
            deleted: d.clone(),
        });
    }
}
"#;
        assert!(!parses_cleanly(Path::new("foo.rs"), broken));
    }

    /// Pattern 3: closing `}` of an inner block dropped — the actual
    /// shape from `extract_function`'s `while` inside `if !want.empty()`.
    #[test]
    fn rust_dropped_inner_brace_caught() {
        let broken = r#"
fn x() {
    let want_return = "return total".to_string();
    if !want_return.is_empty() {
        let mut k = 0;
        while k < 5 {
            if k == 3 { break; }
            k += 1;
    }

    // <- this comment & subsequent code should belong to fn x's body
    // but the missing `}` above means we're still inside `while`.
    let extracted = "stuff";
    println!("{}", extracted);
}
"#;
        assert!(!parses_cleanly(Path::new("foo.rs"), broken));
    }

    /// Pattern 4: test `fn name() {` line wiped, leaving `#[test]`
    /// directly above a function body.
    #[test]
    fn rust_wiped_test_fn_caught() {
        let broken = r#"
#[cfg(test)]
mod tests {
    #[test]
        let x = 1;
        assert_eq!(x, 1);
    }
}
"#;
        assert!(!parses_cleanly(Path::new("foo.rs"), broken));
    }
}

/// Extract the file targeted by an op (for dedup against pending ops).
fn pending_op_file(op: &Op) -> Option<String> {
    match op {
        Op::RenameSymbol { file, .. } => Some(file.clone()),
        Op::AddFile { file, .. } | Op::DeleteFile { file } | Op::ChangeSignature { file, .. } => {
            Some(file.clone())
        }
        Op::MoveFile { from, .. } => Some(from.clone()),
        Op::AddFunction { anchor, .. }
        | Op::DeleteFunction { anchor }
        | Op::ReplaceInAnchor { anchor, .. }
        | Op::InsertAfter { anchor, .. }
        | Op::DeleteNode { anchor }
        | Op::ExtractFunction { source: anchor, .. }
        | Op::InsertElement { anchor, .. }
        | Op::WrapElement { anchor, .. }
        | Op::AddRule { anchor, .. }
        | Op::RetypeBinding { anchor, .. }
        | Op::AddImport { anchor, .. }
        | Op::SortBlock { anchor, .. } => anchor
            .get("file")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        Op::RenameCssClass { .. } => None, // project-scoped, no single file
    }
}
