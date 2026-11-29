//! # Pulse — filesystem tools
//!
//! Windowed reads, atomic writes, diff-based exact edits, gitignore-aware
//! traversal, glob search and regex grep.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::Value;

use super::{
    clamp_output, confirm, optional_bool, optional_str, optional_usize, required_str, resolve_path,
    ToolContext, ToolOutcome, MAX_TOOL_OUTPUT,
};
use crate::ui;

/// Default window when the model does not pass `limit_lines`. Kept small so a
/// single read cannot flood the context window.
const DEFAULT_READ_LINES: usize = 200;
const MAX_WALK_ENTRIES: usize = 2000;
const MAX_GREP_HITS: usize = 300;
const MAX_SCAN_BYTES: u64 = 2 * 1024 * 1024;

fn show_diff(ctx: &mut ToolContext, path: &str, old: &str, new: &str) -> (usize, usize) {
    if ctx.quiet {
        let (rendered, added, removed) = ui::diff::format_diff(path, old, new);
        eprint!("{rendered}");
        (added, removed)
    } else if ctx.diffs_shown_this_turn == 0 {
        ctx.diffs_shown_this_turn += 1;
        ui::diff::print_compact_diff(path, old, new)
    } else {
        ctx.diffs_shown_this_turn += 1;
        let diff = similar::TextDiff::from_lines(old, new);
        let mut added = 0usize;
        let mut removed = 0usize;
        for c in diff.iter_all_changes() {
            match c.tag() {
                similar::ChangeTag::Insert => added += 1,
                similar::ChangeTag::Delete => removed += 1,
                similar::ChangeTag::Equal => {}
            }
        }
        (added, removed)
    }
}

fn detect_package_json_frameworks(content: &str) -> String {
    let mut detected = Vec::new();
    if content.contains("\"next\"") {
        detected.push("Next.js 15");
    }
    if content.contains("\"tailwindcss\"") {
        detected.push("Tailwind CSS");
    }
    if content.contains("\"react\"") && !detected.contains(&"Next.js 15") {
        detected.push("React");
    }
    if content.contains("\"vue\"") {
        detected.push("Vue");
    }
    if content.contains("\"svelte\"") {
        detected.push("Svelte");
    }
    if content.contains("\"vite\"") {
        detected.push("Vite");
    }
    if content.contains("\"astro\"") {
        detected.push("Astro");
    }
    if content.contains("\"typescript\"") {
        detected.push("TypeScript");
    }
    detected.join(", ")
}

fn detect_cargo_toml_crates(content: &str) -> String {
    let mut detected = Vec::new();
    if content.contains("tokio") {
        detected.push("Tokio");
    }
    if content.contains("axum") {
        detected.push("Axum");
    }
    if content.contains("actix") {
        detected.push("Actix");
    }
    if content.contains("crossterm") {
        detected.push("Crossterm");
    }
    if content.contains("serde") {
        detected.push("Serde");
    }
    detected.join(", ")
}

fn is_temp_build_path(path: &Path) -> bool {
    let s = path.to_string_lossy().to_lowercase();
    const TEMP_PARTS: &[&str] = &[
        "/target/",
        "\\target\\",
        "/node_modules/",
        "\\node_modules\\",
        "/dist/",
        "\\dist\\",
        "/build/",
        "\\build\\",
        "/.next/",
        "\\.next\\",
        "/.turbo/",
        "\\.turbo\\",
        "/.cache/",
        "\\.cache\\",
        "/tmp/",
        "\\tmp\\",
    ];
    TEMP_PARTS.iter().any(|part| s.contains(part))
}

// ---------------------------------------------------------------------------
// read_file
// ---------------------------------------------------------------------------

pub fn read_file(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let raw_path = required_str(args, "path")?;
    let path = resolve_path(ctx, &raw_path)?;

    let meta = fs::metadata(&path)
        .with_context(|| format!("cannot access `{}`", ui::rel_path(&ctx.project_root, &path)))?;
    if meta.is_dir() {
        bail!(
            "`{}` is a directory — use list_dir instead",
            ui::rel_path(&ctx.project_root, &path)
        );
    }

    let bytes = fs::read(&path).with_context(|| {
        format!(
            "failed to read `{}`",
            ui::rel_path(&ctx.project_root, &path)
        )
    })?;

    if is_binary(&bytes) {
        bail!(
            "refusing to read binary file `{}` ({} bytes) — it would pollute the context window",
            ui::rel_path(&ctx.project_root, &path),
            bytes.len()
        );
    }

    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    let total_lines = all.len();

    let offset = optional_usize(args, "offset_line").unwrap_or(1).max(1);
    let limit = optional_usize(args, "limit_lines").unwrap_or(DEFAULT_READ_LINES);
    let start = (offset - 1).min(total_lines);
    let end = (start + limit).min(total_lines);

    let rel = ui::rel_path(&ctx.project_root, &path);
    if !ctx.quiet {
        ui::emit_tool_header("read", &serde_json::json!({ "path": &rel }));
    }

    let mut out = String::new();
    out.push_str(&format!(
        "// {rel} (lines {}-{} of {total_lines}, {} bytes)\n",
        if total_lines == 0 { 0 } else { start + 1 },
        end,
        bytes.len()
    ));

    let width = end.to_string().len().max(4);
    for (i, line) in all[start..end].iter().enumerate() {
        out.push_str(&format!(
            "{:>width$}→{line}\n",
            start + i + 1,
            width = width
        ));
    }
    if end < total_lines {
        out.push_str(&format!(
            "\n… {} more lines. Re-read with offset_line={}.\n",
            total_lines - end,
            end + 1
        ));
    }

    let summary = if rel.ends_with("package.json") {
        let detected = detect_package_json_frameworks(&text);
        if !detected.is_empty() {
            format!("Read package.json (detected {detected})")
        } else {
            format!("Read package.json ({} lines)", total_lines)
        }
    } else if rel.ends_with("Cargo.toml") {
        let detected = detect_cargo_toml_crates(&text);
        if !detected.is_empty() {
            format!("Read Cargo.toml (detected {detected})")
        } else {
            format!("Read Cargo.toml ({} lines)", total_lines)
        }
    } else {
        format!("Read {rel} ({} lines)", end - start)
    };
    let cap = MAX_TOOL_OUTPUT.min(ctx.max_read_bytes.max(1));
    Ok(ToolOutcome::success(summary, clamp_output(&out, cap)))
}

// ---------------------------------------------------------------------------
// write_file
// ---------------------------------------------------------------------------

pub fn write_file(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let raw_path = required_str(args, "path")?;
    let content = required_str(args, "content")?;
    let path = resolve_path(ctx, &raw_path)?;

    if path.is_dir() {
        bail!(
            "`{}` is a directory",
            ui::rel_path(&ctx.project_root, &path)
        );
    }

    let existed = path.exists();
    let rel = ui::rel_path(&ctx.project_root, &path);
    if !ctx.quiet {
        ui::emit_tool_header("write", &serde_json::json!({ "path": &rel }));
    }

    if ctx.dry_run {
        return Ok(ToolOutcome::success(
            format!("dry run · {rel}"),
            format!(
                "Dry run: would {} `{rel}` ({} bytes). No file was changed.",
                if existed { "overwrite" } else { "create" },
                content.len()
            ),
        ));
    }

    // Strict mode confirms every mutation; "always allow" flips the session to
    // full-vibe so the model never gets blocked mid-task.
    if ctx.gates_edits() && !confirm(&format!("Write `{rel}`?"), ctx)? {
        return Ok(ToolOutcome::failure(
            format!("skipped · {rel}"),
            "The user declined this write.".to_string(),
        ));
    }

    if existed {
        ctx.push_snapshot_modified(
            path.clone(),
            fs::read(&path).with_context(|| format!("cannot snapshot `{rel}` before overwrite"))?,
        );
    } else {
        ctx.push_snapshot_created(path.clone());
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }

    atomic_write(&path, content.as_bytes()).with_context(|| {
        format!(
            "failed to write `{}`",
            ui::rel_path(&ctx.project_root, &path)
        )
    })?;

    let lines = content.lines().count();
    let summary = if existed {
        format!("Updating file {rel} ({lines} lines)")
    } else {
        format!("Creating file {rel} (+{lines} lines)")
    };

    Ok(ToolOutcome::success(
        summary,
        format!(
            "{} file `{rel}` ({} bytes, {} lines).",
            if existed { "Overwrote" } else { "Created" },
            content.len(),
            content.lines().count()
        ),
    ))
}

/// Write via a sibling temp file + rename so an interrupted run never leaves a
/// half-written file behind.
fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".pulse-tmp-{}-{nanos}", std::process::id()));

    {
        let mut file = fs::File::create(&tmp)
            .with_context(|| format!("cannot create temp file `{}`", tmp.display()))?;
        file.write_all(data)?;
        file.sync_all()?;
    }

    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).context("atomic rename failed");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// edit_file
// ---------------------------------------------------------------------------

pub fn edit_file(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let raw_path = required_str(args, "path")?;
    let target = required_str(args, "target_str")?;
    let replacement = required_str(args, "replacement_str")?;
    let replace_all = optional_bool(args, "replace_all").unwrap_or(false);

    if target.is_empty() {
        bail!("`target_str` must not be empty");
    }

    let path = resolve_path(ctx, &raw_path)?;
    let rel = ui::rel_path(&ctx.project_root, &path);
    if !ctx.quiet {
        ui::emit_tool_header("edit", &serde_json::json!({ "path": &rel }));
    }

    let original =
        fs::read_to_string(&path).with_context(|| format!("cannot read `{rel}` as UTF-8 text"))?;

    let occurrences = original.matches(&target).count();
    if occurrences == 0 {
        bail!(
            "`target_str` was not found in `{rel}`. Read the file first and copy the exact text, \
             including indentation."
        );
    }
    if occurrences > 1 && !replace_all {
        bail!(
            "`target_str` appears {occurrences} times in `{rel}`. Include more surrounding context, \
             or pass `replace_all: true`."
        );
    }

    let updated = if replace_all {
        original.replace(&target, &replacement)
    } else {
        original.replacen(&target, &replacement, 1)
    };

    if updated == original {
        return Ok(ToolOutcome::success(
            format!("no-op · {rel}"),
            "Replacement produced no change (target and replacement are identical).".to_string(),
        ));
    }

    // Present the diff before persisting.
    let (added, removed) = show_diff(ctx, &rel, &original, &updated);

    if ctx.dry_run {
        return Ok(ToolOutcome::success(
            format!("dry run · {rel}"),
            format!(
                "Dry run: would edit `{rel}` (+{added} -{removed} lines). No file was changed."
            ),
        ));
    }

    if ctx.gates_edits() && !confirm(&format!("Apply this edit to `{rel}`?"), ctx)? {
        return Ok(ToolOutcome::failure(
            format!("skipped · {rel}"),
            "The user declined this edit.".to_string(),
        ));
    }

    ctx.push_snapshot_modified(path.clone(), original.clone().into_bytes());
    atomic_write(&path, updated.as_bytes())?;

    let summary = format!("Editing {rel} (+{added} / -{removed} lines)");
    Ok(ToolOutcome::success(
        summary,
        format!(
            "Edited `{rel}`: replaced {} occurrence(s), +{added} -{removed} lines.",
            if replace_all { occurrences } else { 1 }
        ),
    ))
}

// ---------------------------------------------------------------------------
// delete_file
// ---------------------------------------------------------------------------

pub fn delete_file(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let raw_path = required_str(args, "path")?;
    let path = resolve_path(ctx, &raw_path)?;
    let rel = ui::rel_path(&ctx.project_root, &path);
    if !ctx.quiet {
        ui::emit_tool_header("delete", &serde_json::json!({ "path": &rel }));
    }

    if !path.exists() {
        bail!("`{rel}` does not exist");
    }
    if path.is_dir() {
        bail!("`{rel}` is a directory — delete_file only removes files");
    }

    let previous_bytes =
        fs::read(&path).with_context(|| format!("cannot read `{rel}` for a safe diff"))?;
    if ctx.dry_run {
        return Ok(ToolOutcome::success(
            format!("dry run · {rel}"),
            format!("Dry run: would delete `{rel}`. No file was changed."),
        ));
    }

    let is_temp = is_temp_build_path(&path);
    if !is_temp && !ctx.auto_accept() {
        let approved = confirm(&format!("Pulse wants to delete file:\n  {rel}"), ctx)?;
        if !approved {
            return Ok(ToolOutcome::failure(
                format!("denied · {rel}"),
                "User declined to delete the file.".to_string(),
            ));
        }
    }

    // Snapshot so the deletion can be undone.
    ctx.push_snapshot_modified(path.clone(), previous_bytes);

    fs::remove_file(&path).with_context(|| format!("failed to delete `{rel}`"))?;

    Ok(ToolOutcome::success(
        format!("Deleted {rel}"),
        format!("Deleted file `{rel}`."),
    ))
}

// ---------------------------------------------------------------------------
// list_dir
// ---------------------------------------------------------------------------

pub fn list_dir(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let raw_path = optional_str(args, "path").unwrap_or_else(|| ".".to_string());
    let depth = optional_usize(args, "depth").unwrap_or(3).clamp(1, 12);
    let root = resolve_path(ctx, &raw_path)?;
    if !ctx.quiet {
        ui::emit_tool_header("list", &serde_json::json!({ "path": &raw_path }));
    }

    if !root.exists() {
        bail!(
            "`{}` does not exist",
            ui::rel_path(&ctx.project_root, &root)
        );
    }
    if !root.is_dir() {
        bail!(
            "`{}` is not a directory",
            ui::rel_path(&ctx.project_root, &root)
        );
    }

    let mut builder = WalkBuilder::new(&root);
    builder.max_depth(Some(depth));
    builder
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true);

    let mut entries: Vec<(String, bool)> = Vec::new();
    for result in builder.build() {
        let entry = match result {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if path == root {
            continue;
        }
        let rel = path.strip_prefix(&root).unwrap_or(path);
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push((rel.to_string_lossy().to_string(), is_dir));
        if entries.len() >= MAX_WALK_ENTRIES {
            break;
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let shown = entries.len();
    let mut out = format!(
        "// tree of {} (depth ≤ {depth}, {shown} entries)\n",
        ui::rel_path(&ctx.project_root, &root)
    );
    for (rel, is_dir) in &entries {
        let indent = "  ".repeat(rel.matches('/').count());
        let name = rel.rsplit('/').next().unwrap_or(rel);
        if *is_dir {
            out.push_str(&format!("{indent}{name}/\n"));
        } else {
            out.push_str(&format!("{indent}{name}\n"));
        }
    }
    if shown >= MAX_WALK_ENTRIES {
        out.push_str("… listing truncated\n");
    }

    let rel_p = ui::rel_path(&ctx.project_root, &root);
    let p_display = if rel_p.is_empty() || rel_p == "." {
        ".".to_string()
    } else {
        rel_p
    };
    Ok(ToolOutcome::success(
        format!("Listed {p_display} ({shown} entries)"),
        clamp_output(&out, MAX_TOOL_OUTPUT),
    ))
}

// ---------------------------------------------------------------------------
// file_search
// ---------------------------------------------------------------------------

pub fn file_search(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let pattern = required_str(args, "pattern")?;
    let raw_base = optional_str(args, "path").unwrap_or_else(|| ".".to_string());
    let base = resolve_path(ctx, &raw_base)?;

    let glob = glob::Pattern::new(&pattern)
        .with_context(|| format!("invalid glob pattern `{pattern}`"))?;
    if !ctx.quiet {
        ui::emit_tool_header(
            "search",
            &serde_json::json!({ "pattern": &pattern, "path": &raw_base }),
        );
    }

    let mut builder = WalkBuilder::new(&base);
    builder
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true);

    let mut hits: Vec<String> = Vec::new();
    for result in builder.build() {
        let entry = match result {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        let rel = path
            .strip_prefix(&base)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if glob.matches(&rel) || glob.matches(name) {
            hits.push(rel);
            if hits.len() >= MAX_WALK_ENTRIES / 2 {
                break;
            }
        }
    }
    hits.sort();

    if hits.is_empty() {
        return Ok(ToolOutcome::success(
            format!("no matches · {pattern}"),
            format!(
                "No files matched `{pattern}` under `{}`.",
                ui::rel_path(&ctx.project_root, &base)
            ),
        ));
    }

    let out = format!(
        "// {} file(s) matching `{pattern}`\n{}",
        hits.len(),
        hits.join("\n")
    );

    Ok(ToolOutcome::success(
        format!("Searched {pattern} ({} matches)", hits.len()),
        clamp_output(&out, MAX_TOOL_OUTPUT),
    ))
}

// ---------------------------------------------------------------------------
// grep_search
// ---------------------------------------------------------------------------

pub fn grep_search(args: &Value, ctx: &mut ToolContext) -> Result<ToolOutcome> {
    let query = required_str(args, "query")?;
    let raw_base = optional_str(args, "path").unwrap_or_else(|| ".".to_string());
    let case_insensitive = optional_bool(args, "case_insensitive").unwrap_or(false);
    let base = resolve_path(ctx, &raw_base)?;

    let regex = RegexBuilder::new(&query)
        .case_insensitive(case_insensitive)
        .build()
        .with_context(|| format!("invalid regex `{query}`"))?;
    if !ctx.quiet {
        ui::emit_tool_header(
            "grep",
            &serde_json::json!({ "query": &query, "path": &raw_base }),
        );
    }

    let mut builder = WalkBuilder::new(&base);
    builder
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true);

    let mut hits: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;

    'outer: for result in builder.build() {
        let entry = match result {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        if entry
            .metadata()
            .map(|m| m.len() > MAX_SCAN_BYTES)
            .unwrap_or(false)
        {
            continue;
        }
        let path = entry.path();
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        if is_binary(&bytes) {
            continue;
        }
        scanned += 1;

        let text = String::from_utf8_lossy(&bytes);
        let rel = path
            .strip_prefix(&base)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();
        for (lineno, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                hits.push(format!("{rel}:{}: {}", lineno + 1, line.trim_end()));
                if hits.len() >= MAX_GREP_HITS {
                    truncated = true;
                    break 'outer;
                }
            }
        }
    }

    if hits.is_empty() {
        return Ok(ToolOutcome::success(
            format!("no matches · {query}"),
            format!("No matches for `{query}` (scanned {scanned} files)."),
        ));
    }

    let mut out = format!(
        "// {} hit(s) for `{query}` in {} file(s) scanned\n",
        hits.len(),
        scanned
    );
    out.push_str(&hits.join("\n"));
    if truncated {
        out.push_str("\n… results truncated, refine the query");
    }

    Ok(ToolOutcome::success(
        format!("Searched \"{query}\" ({} matches)", hits.len()),
        clamp_output(&out, MAX_TOOL_OUTPUT),
    ))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Heuristic binary detector: NUL bytes or a high proportion of control bytes.
pub fn is_binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8192)];
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let mut control = 0usize;
    for &b in sample {
        if b < 0x09 || (b > 0x0d && b < 0x20) {
            control += 1;
        }
    }
    control * 10 > sample.len() * 3
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::Permission;
    use serde_json::json;

    #[test]
    fn dry_run_write_previews_without_changing_the_file() {
        let root = std::env::temp_dir().join(format!(
            "pulse-dry-run-test-{}-{}",
            std::process::id(),
            crate::session::new_session_id()
        ));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("sample.txt");
        fs::write(&file, "before\n").unwrap();

        let mut ctx = ToolContext::new(root.clone(), Permission::Strict, 10);
        ctx.dry_run = true;
        ctx.quiet = true;
        let outcome = write_file(
            &json!({"path": "sample.txt", "content": "after\n"}),
            &mut ctx,
        )
        .unwrap();

        assert!(outcome.ok);
        assert!(outcome.summary.starts_with("dry run"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "before\n");
        fs::remove_dir_all(root).unwrap();
    }
}
