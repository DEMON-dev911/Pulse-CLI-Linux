//! # Pulse — skills subsystem
//!
//! Modular skill markdown files live in the global directory
//! (`~/.config/pulse/skills/`) and the project-local directory
//! (`.pulse/skills/`). Each skill carries a name, a description, a body of
//! markdown rules, and an optional list of **triggers** (project markers or
//! stack keywords) that auto-activate it.
//!
//! [`SkillLoader`] discovers skills from both directories, lets project-local
//! skills shadow global ones by name, and renders the active ones into a
//! system-prompt section so the agent receives curated design, frontend or
//! language guidance exactly when the project calls for it.
//!
//! ```text
//! ---
//! name: frontend-design
//! description: Anti-generic UI design rules
//! triggers: package.json, tsconfig.json, next.config.js
//! ---
//! # Body markdown with the actual rules...
//! ```

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::config;

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

/// A single modular skill loaded from a markdown file.
#[derive(Debug, Clone)]
pub struct Skill {
    /// Canonical skill name (from frontmatter, else the file stem).
    pub name: String,
    /// One-line human-readable summary.
    pub description: String,
    /// Project markers / stack keywords that auto-activate this skill.
    pub triggers: Vec<String>,
    /// The markdown rules injected into the system prompt.
    pub body: String,
    /// On-disk location the skill was read from.
    pub source: PathBuf,
    /// true when loaded from `.pulse/skills` (project) rather than the global dir
    pub project_local: bool,
}

/// The parsed contents of one skill file.
struct ParsedSkill {
    name: String,
    description: String,
    triggers: Vec<String>,
    body: String,
}

// ---------------------------------------------------------------------------
// Loader
// ---------------------------------------------------------------------------

/// Discovers, holds and renders skills from the global and project-local dirs.
#[derive(Debug)]
pub struct SkillLoader {
    skills: Vec<Skill>,
}

impl Default for SkillLoader {
    fn default() -> Self {
        Self { skills: Vec::new() }
    }
}

impl SkillLoader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load skills from the global dir plus `<project_root>/.pulse/skills`.
    ///
    /// Project-local skills shadow global ones with the same name. Missing
    /// directories are not an error. Returns the number of skills now loaded.
    pub fn load(&mut self, project_root: &Path) -> Result<usize> {
        self.skills.clear();

        if let Some(global) = global_skills_dir() {
            self.load_dir(&global, false)?;
        }
        let project = project_skills_dir(project_root);
        self.load_dir(&project, true)?;

        // Deterministic ordering for stable prompt rendering.
        self.skills.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(self.skills.len())
    }

    pub fn all(&self) -> Vec<Skill> {
        self.skills.clone()
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name == name)
    }

    /// Add a skill from a local path (file or directory) or an http(s) URL.
    ///
    /// Local files are copied into the global skills directory; a directory
    /// copies every `*.md` inside, using each file's stem as the name. URLs are
    /// rejected: this module is synchronous, so the caller must fetch the body
    /// and hand it to [`SkillLoader::add_from_body`].
    pub fn add_from_path(&mut self, name: &str, path: &Path) -> Result<PathBuf> {
        let display = path.display().to_string();
        if display.starts_with("http://") || display.starts_with("https://") {
            bail!(
                "cannot fetch `{display}` — pulse ships no async HTTP here; download the \
                 markdown first and call add_from_body with its contents"
            );
        }

        if path.is_dir() {
            self.import_dir(path)
        } else {
            self.import_file(name, path)
        }
    }

    /// Add a skill from an already-fetched body, writing a frontmattered file
    /// into `<project_root>/.pulse/skills/<name>.md`.
    pub fn add_from_body(
        &mut self,
        name: &str,
        body: &str,
        project_root: &Path,
    ) -> Result<PathBuf> {
        let safe = sanitize_name(name);
        let dir = project_skills_dir(project_root);
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating skills directory {}", dir.display()))?;

        let dest = dir.join(format!("{safe}.md"));
        let rendered = format!("---\nname: {safe}\n---\n{}\n", body.trim_end());
        fs::write(&dest, rendered)
            .with_context(|| format!("writing skill file {}", dest.display()))?;

        self.insert(Skill {
            name: safe,
            description: String::new(),
            triggers: Vec::new(),
            body: body.trim().to_string(),
            source: dest.clone(),
            project_local: true,
        });
        Ok(dest)
    }

    /// Skills whose triggers match the given project markers (file names present
    /// in the project root) or whose name matches one of `requested`.
    pub fn active_for(&self, project_root: &Path, requested: &[String]) -> Vec<Skill> {
        self.skills
            .iter()
            .filter(|s| is_active(s, project_root, requested))
            .cloned()
            .collect()
    }

    /// Render the active skills into a system-prompt section.
    ///
    /// Returns an empty string when nothing is active, so the caller can skip
    /// appending the section entirely.
    pub fn render_prompt(&self, project_root: &Path, requested: &[String]) -> String {
        let active = self.active_for(project_root, requested);
        if active.is_empty() {
            return String::new();
        }

        let mut out = String::new();
        out.push_str("## Active skills\n\n");
        out.push_str(
            "These skills were activated by the project's markers (or requested explicitly). \
             Treat every rule below as binding for this session and let it take priority over \
             your default assumptions and stylistic habits.\n",
        );

        for skill in &active {
            out.push_str("\n### ");
            out.push_str(&skill.name);
            if !skill.description.is_empty() {
                out.push_str(" — ");
                out.push_str(&skill.description);
            }
            out.push('\n');
            let origin = if skill.project_local {
                "project"
            } else {
                "global"
            };
            out.push_str(&format!(
                "_source: {} ({origin})_\n\n",
                skill.source.display()
            ));
            out.push_str(skill.body.trim());
            out.push('\n');
        }
        out
    }

    /// Seed the global skills directory with the built-in starter skills when it
    /// is empty. Returns the number of files written.
    pub fn seed_defaults(&self) -> Result<usize> {
        let dir = global_skills_dir().context("could not determine the global skills directory")?;

        // Never clobber a user-curated skills directory.
        if dir_has_markdown(&dir) {
            return Ok(0);
        }
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating skills directory {}", dir.display()))?;

        let starters: [(&str, &str); 2] = [
            ("frontend-design.md", FRONTEND_DESIGN_SKILL),
            ("rust-idioms.md", RUST_IDIOMS_SKILL),
        ];

        let mut written = 0;
        for (file, contents) in starters {
            let path = dir.join(file);
            fs::write(&path, contents)
                .with_context(|| format!("writing starter skill {}", path.display()))?;
            written += 1;
        }
        Ok(written)
    }

    /// Every directory the loader knows about: the global dir (when resolvable)
    /// followed by the parent directory of each loaded skill.
    pub fn dirs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(global) = global_skills_dir() {
            out.push(global);
        }
        for skill in &self.skills {
            if let Some(parent) = skill.source.parent() {
                let parent = parent.to_path_buf();
                if !out.contains(&parent) {
                    out.push(parent);
                }
            }
        }
        out
    }

    // --- internals ---------------------------------------------------------

    /// Scan one directory for `*.md` skills, replacing any same-named skill.
    fn load_dir(&mut self, dir: &Path, project_local: bool) -> Result<()> {
        let paths = markdown_files(dir)?;
        for path in paths {
            let skill = parse_skill_file(&path, project_local)?;
            self.insert(skill);
        }
        Ok(())
    }

    /// Insert a skill, replacing an existing one with the same name.
    fn insert(&mut self, skill: Skill) {
        if let Some(existing) = self.skills.iter_mut().find(|s| s.name == skill.name) {
            *existing = skill;
        } else {
            self.skills.push(skill);
        }
    }

    fn import_file(&mut self, name: &str, path: &Path) -> Result<PathBuf> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("reading skill source {}", path.display()))?;
        let safe = sanitize_name(name);
        let dir = global_skills_dir().context("could not determine the global skills directory")?;
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating skills directory {}", dir.display()))?;

        let dest = dir.join(format!("{safe}.md"));
        fs::write(&dest, &raw).with_context(|| format!("writing skill file {}", dest.display()))?;

        let parsed = parse_skill_contents(&raw, &safe);
        self.insert(Skill {
            name: parsed.name,
            description: parsed.description,
            triggers: parsed.triggers,
            body: parsed.body,
            source: dest.clone(),
            project_local: false,
        });
        Ok(dest)
    }

    fn import_dir(&mut self, path: &Path) -> Result<PathBuf> {
        let dir = global_skills_dir().context("could not determine the global skills directory")?;
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating skills directory {}", dir.display()))?;

        let mut primary: Option<PathBuf> = None;
        for src in markdown_files(path)? {
            let raw = fs::read_to_string(&src)
                .with_context(|| format!("reading skill source {}", src.display()))?;
            let stem = src.file_stem().and_then(OsStr::to_str).unwrap_or("skill");
            let safe = sanitize_name(stem);
            let dest = dir.join(format!("{safe}.md"));
            fs::write(&dest, &raw)
                .with_context(|| format!("writing skill file {}", dest.display()))?;

            let parsed = parse_skill_contents(&raw, &safe);
            self.insert(Skill {
                name: parsed.name,
                description: parsed.description,
                triggers: parsed.triggers,
                body: parsed.body,
                source: dest.clone(),
                project_local: false,
            });
            if primary.is_none() {
                primary = Some(dest);
            }
        }

        primary.with_context(|| format!("no `.md` skill files found in {}", path.display()))
    }
}

// ---------------------------------------------------------------------------
// Discovery helpers
// ---------------------------------------------------------------------------

/// `<config_dir>/skills` — the global, user-level skills directory.
fn global_skills_dir() -> Option<PathBuf> {
    config::skills_dir()
}

/// `<project_root>/.pulse/skills` — the project-local skills directory.
fn project_skills_dir(project_root: &Path) -> PathBuf {
    project_root.join(".pulse").join("skills")
}

/// Sorted list of `*.md` paths directly inside `dir` (`Ok(vec![])` when absent).
fn markdown_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(e).with_context(|| format!("reading skills directory {}", dir.display()))
        }
    };

    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("scanning directory {}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(OsStr::to_str) == Some("md") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

/// Whether `dir` already contains at least one `*.md` file.
fn dir_has_markdown(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .any(|e| e.path().extension().and_then(OsStr::to_str) == Some("md"))
        })
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Activation
// ---------------------------------------------------------------------------

/// Decide whether a skill should be injected for this project.
fn is_active(skill: &Skill, project_root: &Path, requested: &[String]) -> bool {
    if requested
        .iter()
        .any(|r| r.eq_ignore_ascii_case(&skill.name))
    {
        return true;
    }
    skill
        .triggers
        .iter()
        .any(|t| trigger_matches(project_root, t))
}

/// A trigger matches when the named marker exists in the project root; triggers
/// without a file extension additionally act as stack keywords matched as a
/// case-insensitive substring of any top-level entry name.
fn trigger_matches(project_root: &Path, trigger: &str) -> bool {
    let trigger = trigger.trim();
    if trigger.is_empty() {
        return false;
    }
    if project_root.join(trigger).exists() {
        return true;
    }
    if trigger.contains('.') {
        return false;
    }

    let needle = trigger.to_ascii_lowercase();
    fs::read_dir(project_root)
        .map(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .map(|n| n.to_ascii_lowercase().contains(&needle))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// Reduce an arbitrary skill name to a safe, lowercase file stem.
fn sanitize_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "skill".to_string()
    } else {
        trimmed
    }
}

// ---------------------------------------------------------------------------
// Frontmatter parsing
// ---------------------------------------------------------------------------

/// Read and parse one skill file into a [`Skill`].
fn parse_skill_file(path: &Path, project_local: bool) -> Result<Skill> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("reading skill file {}", path.display()))?;
    let fallback = path.file_stem().and_then(OsStr::to_str).unwrap_or("skill");
    let parsed = parse_skill_contents(&raw, fallback);

    Ok(Skill {
        name: parsed.name,
        description: parsed.description,
        triggers: parsed.triggers,
        body: parsed.body,
        source: path.to_path_buf(),
        project_local,
    })
}

/// Split a raw skill file into its frontmatter fields and body.
///
/// Frontmatter is delimited by a leading `---` line and a closing `---` line.
/// Without usable frontmatter the filename stem becomes the name and the whole
/// file becomes the body.
fn parse_skill_contents(raw: &str, fallback_name: &str) -> ParsedSkill {
    // Strip a UTF-8 BOM so a BOM-prefixed `---` still opens the header.
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);

    let mut lines = text.lines();
    let has_header = matches!(lines.next().map(str::trim), Some("---"));
    if !has_header {
        return ParsedSkill {
            name: fallback_name.to_string(),
            description: String::new(),
            triggers: Vec::new(),
            body: text.trim().to_string(),
        };
    }

    let mut name: Option<String> = None;
    let mut description = String::new();
    let mut triggers: Vec<String> = Vec::new();
    let mut body_lines: Vec<&str> = Vec::new();
    let mut closed = false;

    for line in lines {
        if !closed {
            if line.trim() == "---" {
                closed = true;
                continue;
            }
            if let Some((key, value)) = line.split_once(':') {
                let value = value.trim();
                match key.trim().to_ascii_lowercase().as_str() {
                    "name" if !value.is_empty() => name = Some(value.to_string()),
                    "description" => description = value.to_string(),
                    "triggers" => {
                        triggers = value
                            .split(',')
                            .map(|t| t.trim().to_string())
                            .filter(|t| !t.is_empty())
                            .collect();
                    }
                    _ => {}
                }
            }
        } else {
            body_lines.push(line);
        }
    }

    // An unterminated header is treated as a plain content document.
    if !closed {
        return ParsedSkill {
            name: fallback_name.to_string(),
            description: String::new(),
            triggers: Vec::new(),
            body: text.trim().to_string(),
        };
    }

    ParsedSkill {
        name: name.unwrap_or_else(|| fallback_name.to_string()),
        description,
        triggers,
        body: body_lines.join("\n").trim().to_string(),
    }
}

// ---------------------------------------------------------------------------
// Built-in starter skills
// ---------------------------------------------------------------------------

const FRONTEND_DESIGN_SKILL: &str = r##"---
name: frontend-design
description: Anti-generic UI design rules for web frontends
triggers: package.json, tsconfig.json, next.config.js, vite.config.ts, index.html
---
# Frontend design rules

Apply every rule below. The goal is an interface that looks deliberately
designed by a person, not one assembled from a tutorial or a UI kit.

1. Never ship the default purple-to-blue SaaS gradient. Pick an accent from the
   product's real domain (its material, photography or brand), not from a template.
2. Ban the centred-everything hero with a lone "Get Started" button. Establish a
   grid, then break it on purpose in at least one place.
3. Commit to a real type scale (e.g. 12/14/16/20/28/40/64). Every heading and body
   size must come from that scale; do not invent one-off sizes.
4. Choose a deliberate spacing rhythm (4/8/12/16/24/32/48/64) and use only those
   values. Mixed 13px/17px/22px gaps read as accidental.
5. Use one accent colour and two or three neutral greys. For emphasis reach for
   scale, weight or space before you reach for a new hue.
6. Give sections an asymmetric layout: pair a wide column with a narrow one, or
   offset a block off the grid. Symmetry everywhere is the tell of a template.
7. Write real content. No lorem ipsum, no "Lorem Ipsum Dolor" headings, no
   placeholder company names. If copy is missing, write plausible copy.
8. Cap body line length at roughly 65-75 characters. Full-width paragraphs on a
   wide screen are unreadable and instantly look undesigned.
9. No emoji as iconography. Use a real icon set (Lucide, Heroicons, Phosphor) at a
   consistent stroke width, or omit icons entirely.
10. Standardise a single border-radius scale (e.g. 4/8/16/999) and apply it
    consistently. Do not mix sharp cards with pill buttons by accident.
11. Guarantee WCAG AA contrast: >= 4.5:1 for body text and >= 3:1 for large text
    and UI edges. The muted grey is usually the colour that fails.
12. Design mobile-first. Write the narrow layout first, then add breakpoints;
    never shrink a desktop layout down to a phone.
13. Reserve the "three feature cards with line-art icons" pattern. Use it only when
    there are genuinely three equal features; otherwise vary the rhythm.
14. Prefer one strong photograph or illustration over many small ones. One clear
    image beats six decorative ones.
15. Provide real interaction states: hover, focus-visible, active, disabled. A
    button with no visible focus ring is broken for keyboard users.
16. Animate with intent (150-250ms, ease-out) and respect `prefers-reduced-motion`.
    Decorative infinite animations are slop.
17. Align text and blocks to a visible grid. Left-align body copy and align every
    block's edge to a shared column; stray offsets look careless.
18. Choose type with a point of view: one display face for headings and one legible
    text face for body. Avoid the default system stack unless the brief is utilitarian.
19. Give each viewport exactly one primary action. Competing CTAs dilute the
    hierarchy and read as filler.
20. Build hierarchy with weight and colour, not size alone. A 14px bold label can
    outrank a 24px regular heading when it is done right.
21. Let whitespace carry the layout. If a section feels empty, add space rather
    than another element.
22. Avoid homage to Bootstrap defaults: no #007bff blue, no uniform 1rem card
    padding, no stack of rounded grey panels in a column.
23. Design the empty, loading and error states. A spinner on a blank page, or a raw
    stack trace, undoes an otherwise clean layout.
24. Keep the header honest: a small legible nav beats a giant translucent bar. Do
    not ship a sticky header taller than about 72px.
25. Use colour for meaning, not decoration. If a badge is coloured, the colour must
    encode a status the user cares about.
26. Prefer borders and background shifts to drop shadows for separation; reserve
    shadows for genuinely floating elements (menus, modals, popovers).
27. Make the footer useful: real links, real contact, real legal text, not a wall
    of fake columns.
28. Test at 320px, 768px and 1440px. Any clipped text, overlapping block or
    horizontal scrollbar at a breakpoint means the layout is not finished.
29. Match the product's tone in microcopy. "Oops! Something went wrong" beside a
    finance dashboard is a mismatch.
30. When in doubt, remove. Every element must earn its place; a quiet, confident
    layout outsells a busy one.
"##;

const RUST_IDIOMS_SKILL: &str = r##"---
name: rust-idioms
description: Concrete Rust idioms and pitfalls to avoid
triggers: Cargo.toml
---
# Rust idioms

Follow these rules; they are the difference between code that compiles and code
that is pleasant to maintain.

1. Take `&str` (not `&String`) and `&[T]` (not `&Vec<T>`) as parameters: borrow the
   cheapest type that does the job.
2. Return `impl Iterator<Item = T>` or a concrete iterator instead of a `Vec` when
   the caller does not need to own a collection.
3. Use `anyhow::Context` (`.context(...)` / `.with_context(...)` with `?`) for
   application errors and `thiserror` for typed library errors. Avoid `unwrap`.
4. Never `unwrap()` on I/O, parsing or network results in shipped code; propagate
   or handle explicitly. Reserve `expect("...")` for genuinely unreachable states.
5. Do not sprinkle `.clone()` to silence the borrow checker. Restructure the
   borrows, take references, or split the function until the clones are unnecessary.
6. Prefer iterator chains (`map`/`filter`/`fold`) over manual index loops; they are
   clearer and usually optimise just as well.
7. Reach for `#[derive(Debug, Clone, PartialEq, Eq, Default)]` before hand-writing
   trait impls; derive what you can.
8. Keep functions small and single-purpose. If a function needs a section comment to
   stay readable, it is probably two functions.
9. Handle `Result` at boundaries: convert `Option` with `ok_or_else`, and avoid
   `let _ =` on errors unless discarding the value is deliberate.
10. Prefer `if let` and `let ... else` over nested `match` when only one variant
    matters.
11. Avoid `panic!` in library code; a panic is a bug, not an error strategy. Return a
    `Result` instead.
12. Use `#[must_use]` and typed newtypes (e.g. `struct UserId(u64)`) when a value's
    meaning is not obvious, so misuse fails to compile.
13. Borrow instead of moving when the caller still needs the value; take `&self`
    unless the method mutates.
14. Use `Cow<'_, str>` when a value is sometimes borrowed and sometimes owned.
15. Group imports: `std` first, then external crates, then `crate::`; one import per
    line, and no glob imports outside tests.
16. Use `matches!(x, Pattern)` or `if let Some(_) = x` instead of a `match` when only
    a boolean is needed.
17. Put unit tests in `#[cfg(test)] mod tests` and test behaviour, not implementation
    details.
18. Reserve `unsafe` for cases you can document with a `// SAFETY:` comment
    explaining the invariant; otherwise find a safe abstraction.
19. Use `Vec::with_capacity` when the size is known to avoid reallocations in hot
    paths.
20. Build strings with `format!` / `write!` rather than repeated `push_str` plus
    `to_string`, and prefer `write!` into a buffer inside loops.
21. Return early with `?` and guard clauses instead of deep nesting; flat code is
    easier to review.
22. Use `std::mem::take` / `std::mem::replace` to move a value out of a `&mut` field
    without cloning.
23. Add `Send`/`Sync` bounds only where needed; do not over-constrain generics.
24. Document every public item with `///`, including invariants and panic conditions.
25. Prefer `#[derive(Default)]` plus `..Default::default()` in struct literals to cut
    constructor boilerplate.
"##;
