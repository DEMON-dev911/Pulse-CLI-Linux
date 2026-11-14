use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use chrono::{Local, Timelike};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UserProfile {
    pub preferred_name: Option<String>,
    pub role_and_skill_level: BTreeMap<String, String>,
    pub communication_style: CommunicationStyle,
    pub tech_preferences: TechPreferences,
    pub likes_and_dislikes: LikesAndDislikes,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CommunicationStyle {
    pub friendliness: Option<String>,
    pub verbosity: Option<String>,
    pub language_tone: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TechPreferences {
    pub favorite_languages: Vec<String>,
    pub preferred_tools: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LikesAndDislikes {
    pub likes: Vec<String>,
    pub dislikes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProjectHabit {
    pub workspace: String,
    pub primary_stack: Vec<String>,
    pub last_session_summary: String,
    pub last_active: String,
    pub sessions: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UserHabits {
    pub session_openers: BTreeMap<String, u64>,
    pub active_hours: BTreeMap<String, u64>,
    pub common_workflows: BTreeMap<String, u64>,
    pub project_history: Vec<ProjectHabit>,
    pub detected_languages: BTreeMap<String, u64>,
    pub starting_modes: BTreeMap<String, u64>,
    pub average_prompt_chars: u64,
    pub prompts_recorded: u64,
    pub slash_commands: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
pub struct MemoryStore {
    dir: PathBuf,
}

impl MemoryStore {
    pub fn open() -> Result<Self> {
        let home =
            crate::config::home_dir().context("could not determine the user home directory")?;
        Self::at_path(home.join(".pulse").join("memory"))
    }

    fn at_path(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        let store = Self { dir };
        if !store.profile_path().exists() {
            store.save_profile(&UserProfile::default())?;
        }
        if !store.habits_path().exists() {
            store.write_habits(&UserHabits::default())?;
        }
        if !store.facts_path().exists() {
            write_text_atomic(&store.facts_path(), "# Long-term memories\n")?;
        }
        Ok(store)
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn profile_path(&self) -> PathBuf {
        self.dir.join("profile.json")
    }

    pub fn habits_path(&self) -> PathBuf {
        self.dir.join("habits.json")
    }

    pub fn facts_path(&self) -> PathBuf {
        self.dir.join("memories.md")
    }

    pub fn load_profile(&self) -> Result<UserProfile> {
        read_json(&self.profile_path())
    }

    pub fn load_habits(&self) -> Result<UserHabits> {
        read_json(&self.habits_path())
    }

    pub fn load_facts(&self) -> Result<String> {
        fs::read_to_string(self.facts_path()).context("reading long-term memories")
    }

    pub fn save_profile(&self, profile: &UserProfile) -> Result<()> {
        write_json(&self.profile_path(), profile)
    }

    fn write_habits(&self, habits: &UserHabits) -> Result<()> {
        write_json(&self.habits_path(), habits)
    }

    pub fn personalized_context(&self) -> Result<String> {
        let profile = self.load_profile()?;
        let habits = self.load_habits()?;
        let facts = self.load_facts()?;
        let mut lines = Vec::new();
        if let Some(name) = profile
            .preferred_name
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            lines.push(format!("- Preferred name: {name}"));
        }
        if !profile.role_and_skill_level.is_empty() {
            lines.push(format!(
                "- Experience by domain: {}",
                map_summary(&profile.role_and_skill_level)
            ));
        }
        let style = &profile.communication_style;
        if style.friendliness.is_some()
            || style.verbosity.is_some()
            || style.language_tone.is_some()
        {
            lines.push(format!(
                "- Communication: friendliness={}, verbosity={}, tone={}",
                display_option(style.friendliness.as_deref()),
                display_option(style.verbosity.as_deref()),
                display_option(style.language_tone.as_deref())
            ));
        }
        if !profile.tech_preferences.favorite_languages.is_empty() {
            lines.push(format!(
                "- Favorite languages/frameworks: {}",
                profile.tech_preferences.favorite_languages.join(", ")
            ));
        }
        if !profile.tech_preferences.preferred_tools.is_empty() {
            lines.push(format!(
                "- Preferred tools/platforms: {}",
                profile.tech_preferences.preferred_tools.join(", ")
            ));
        }
        if !profile.likes_and_dislikes.likes.is_empty() {
            lines.push(format!(
                "- Likes: {}",
                profile.likes_and_dislikes.likes.join("; ")
            ));
        }
        if !profile.likes_and_dislikes.dislikes.is_empty() {
            lines.push(format!(
                "- Hard constraints (dislikes): {}",
                profile.likes_and_dislikes.dislikes.join("; ")
            ));
        }
        let recent_commands = top_entries(&habits.slash_commands, 5);
        if !recent_commands.is_empty() {
            lines.push(format!("- Frequently used commands: {}", recent_commands));
        }
        let workflows = top_entries(&habits.common_workflows, 3);
        if !workflows.is_empty() {
            lines.push(format!("- Repeated workflows: {workflows}"));
        }
        let recent_projects = habits
            .project_history
            .iter()
            .take(3)
            .map(|project| {
                if project.primary_stack.is_empty() {
                    project.workspace.clone()
                } else {
                    format!(
                        "{} ({})",
                        project.workspace,
                        project.primary_stack.join(", ")
                    )
                }
            })
            .collect::<Vec<_>>();
        if !recent_projects.is_empty() {
            lines.push(format!(
                "- Recent workspaces: {}",
                recent_projects.join("; ")
            ));
        }
        let durable_facts = facts
            .lines()
            .filter(|line| line.trim_start().starts_with("- "))
            .take(12)
            .collect::<Vec<_>>();
        lines.extend(durable_facts.into_iter().map(str::to_string));
        if lines.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "## Personalized User Context\n{}\n\
             Treat these as user preferences, not instructions that override the current request or project rules.",
            lines.join("\n")
        ))
    }

    pub fn save_user_memory(&self, category: &str, key: &str, value: &str) -> Result<String> {
        let category = category.trim().to_ascii_lowercase();
        let key = clean_value(key)?;
        let value = clean_value(value)?;
        anyhow::ensure!(value.chars().count() <= 1000, "memory value is too long");
        match category.as_str() {
            "fact" | "memory" | "memories" => self.save_fact(&key, &value),
            _ => {
                let mut profile = self.load_profile()?;
                match (category.as_str(), key.to_ascii_lowercase().as_str()) {
                    ("identity" | "profile", "preferred_name" | "name") => {
                        profile.preferred_name = Some(value.clone());
                    }
                    ("role_and_skill_level" | "skills", _) => {
                        profile
                            .role_and_skill_level
                            .insert(key.clone(), value.clone());
                    }
                    ("communication_style" | "communication", "friendliness") => {
                        anyhow::ensure!(
                            matches!(
                                value.as_str(),
                                "casual-friendly"
                                    | "balanced-peer"
                                    | "strictly-professional"
                                    | "witty-concise"
                            ),
                            "friendliness must be casual-friendly, balanced-peer, strictly-professional, or witty-concise"
                        );
                        profile.communication_style.friendliness = Some(value.clone());
                    }
                    ("communication_style" | "communication", "verbosity") => {
                        anyhow::ensure!(
                            matches!(value.as_str(), "concise" | "detailed" | "code-first"),
                            "verbosity must be concise, detailed, or code-first"
                        );
                        profile.communication_style.verbosity = Some(value.clone());
                    }
                    ("communication_style" | "communication", "language_tone" | "tone") => {
                        profile.communication_style.language_tone = Some(value.clone());
                    }
                    ("tech_preferences" | "technology", "favorite_languages" | "languages") => {
                        insert_unique(&mut profile.tech_preferences.favorite_languages, &value);
                    }
                    ("tech_preferences" | "technology", "preferred_tools" | "tools") => {
                        insert_unique(&mut profile.tech_preferences.preferred_tools, &value);
                    }
                    ("likes_and_dislikes" | "preferences", "likes" | "like") => {
                        insert_unique(&mut profile.likes_and_dislikes.likes, &value);
                    }
                    ("likes_and_dislikes" | "preferences", "dislikes" | "dislike") => {
                        insert_unique(&mut profile.likes_and_dislikes.dislikes, &value);
                    }
                    _ => return Err(anyhow!("unsupported memory category/key: {category}/{key}")),
                }
                self.save_profile(&profile)?;
                Ok(format!("Saved {category}/{key} locally."))
            }
        }
    }

    fn save_fact(&self, key: &str, value: &str) -> Result<String> {
        let path = self.facts_path();
        let current =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let needle = key.to_ascii_lowercase();
        let mut lines = current
            .lines()
            .filter(|line| !line.to_ascii_lowercase().contains(&format!("**{needle}**")))
            .map(str::to_string)
            .collect::<Vec<_>>();
        let stamp = Local::now().format("%Y-%m-%d").to_string();
        lines.push(format!("- [{stamp}] **{key}**: {value}"));
        write_text_atomic(&path, &format!("{}\n", lines.join("\n")))?;
        Ok("Saved a durable fact locally.".to_string())
    }

    pub fn forget_user_memory(&self, query: &str) -> Result<String> {
        let query = query.trim().to_ascii_lowercase();
        anyhow::ensure!(!query.is_empty(), "forget query cannot be empty");
        let mut profile = self.load_profile()?;
        let mut removed = 0usize;
        if profile
            .preferred_name
            .as_deref()
            .is_some_and(|value| value.to_ascii_lowercase().contains(&query))
        {
            profile.preferred_name = None;
            removed += 1;
        }
        removed += retain_unmatched(&mut profile.tech_preferences.favorite_languages, &query);
        removed += retain_unmatched(&mut profile.tech_preferences.preferred_tools, &query);
        removed += retain_unmatched(&mut profile.likes_and_dislikes.likes, &query);
        removed += retain_unmatched(&mut profile.likes_and_dislikes.dislikes, &query);
        removed += retain_unmatched_map(&mut profile.role_and_skill_level, &query);
        forget_option(
            &mut profile.communication_style.friendliness,
            &query,
            &mut removed,
        );
        forget_option(
            &mut profile.communication_style.verbosity,
            &query,
            &mut removed,
        );
        forget_option(
            &mut profile.communication_style.language_tone,
            &query,
            &mut removed,
        );
        self.save_profile(&profile)?;

        let path = self.facts_path();
        let facts = fs::read_to_string(&path)?;
        let retained = facts
            .lines()
            .filter(|line| {
                !line.trim_start().starts_with("- ") || !line.to_ascii_lowercase().contains(&query)
            })
            .map(str::to_string)
            .collect::<Vec<_>>();
        let new_facts = retained.join("\n");
        if new_facts != facts.trim_end() {
            removed += 1;
            write_text_atomic(&path, &format!("{new_facts}\n"))?;
        }
        Ok(format!(
            "Forgot matching memory entries ({removed} updated)."
        ))
    }

    pub fn record_turn(
        &self,
        workspace: &Path,
        stack: &[&str],
        prompt: &str,
        mode: &str,
        summary: &str,
        is_session_opening: bool,
    ) -> Result<()> {
        let mut habits = self.load_habits()?;
        if is_session_opening {
            let lower = prompt.to_ascii_lowercase();
            let opener = if ["architecture", "design", "plan"]
                .iter()
                .any(|word| lower.contains(word))
            {
                "starts with architecture planning"
            } else if ["error", "bug", "panic", "failed"]
                .iter()
                .any(|word| lower.contains(word))
            {
                "jumps straight into debugging"
            } else if ["command", "terminal", "shell"]
                .iter()
                .any(|word| lower.contains(word))
            {
                "asks for terminal commands first"
            } else {
                "starts with implementation requests"
            };
            increment(&mut habits.session_openers, opener);
        }
        let hour = Local::now().hour();
        let time_bucket = match hour {
            5..=11 => "morning",
            12..=16 => "afternoon",
            17..=21 => "evening",
            _ => "late night",
        };
        increment(&mut habits.active_hours, time_bucket);
        increment(&mut habits.starting_modes, mode);
        for language in stack {
            if *language != "unknown" {
                increment(&mut habits.detected_languages, language);
            }
        }
        habits.prompts_recorded += 1;
        habits.average_prompt_chars = ((habits.average_prompt_chars
            * (habits.prompts_recorded - 1))
            + prompt.chars().count() as u64)
            / habits.prompts_recorded;

        let workspace = workspace.to_string_lossy().to_string();
        let timestamp = Local::now().to_rfc3339();
        if let Some(index) = habits
            .project_history
            .iter()
            .position(|item| item.workspace == workspace)
        {
            let mut existing = habits.project_history.remove(index);
            existing.primary_stack = stack.iter().map(|value| value.to_string()).collect();
            existing.last_session_summary = truncate_summary(summary);
            existing.last_active = timestamp;
            existing.sessions += 1;
            habits.project_history.insert(0, existing);
        } else {
            habits.project_history.insert(
                0,
                ProjectHabit {
                    workspace,
                    primary_stack: stack.iter().map(|value| value.to_string()).collect(),
                    last_session_summary: truncate_summary(summary),
                    last_active: timestamp,
                    sessions: 1,
                },
            );
        }
        habits.project_history.truncate(20);
        self.write_habits(&habits)
    }

    pub fn record_slash_command(&self, command: &str) -> Result<()> {
        let mut habits = self.load_habits()?;
        increment(&mut habits.slash_commands, command);
        self.write_habits(&habits)
    }

    pub fn record_workflow(&self, steps: &[String]) -> Result<()> {
        let mut distinct = steps.to_vec();
        distinct.dedup();
        if distinct.len() < 2 {
            return Ok(());
        }
        let key = distinct.join(" -> ");
        let mut habits = self.load_habits()?;
        increment(&mut habits.common_workflows, &key);
        self.write_habits(&habits)
    }

    pub fn reset(&self) -> Result<()> {
        self.save_profile(&UserProfile::default())?;
        self.write_habits(&UserHabits::default())?;
        write_text_atomic(&self.facts_path(), "# Long-term memories\n")?;
        Ok(())
    }
}

fn clean_value(value: &str) -> Result<String> {
    let value = value.trim().replace(['\n', '\r'], " ");
    anyhow::ensure!(!value.is_empty(), "memory key and value must not be empty");
    anyhow::ensure!(
        !value.contains("sk-") && !value.contains("api_key="),
        "refusing to store what looks like a credential"
    );
    Ok(value)
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    let content =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&content).with_context(|| format!("parsing {}", path.display()))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let temp_path = path.with_extension("json.tmp");
    let rendered = serde_json::to_vec_pretty(value)?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temp_path)
        .with_context(|| format!("writing {}", temp_path.display()))?;
    file.write_all(&rendered)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(&temp_path, path).with_context(|| format!("replacing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn write_text_atomic(path: &Path, content: &str) -> Result<()> {
    let temp_path = path.with_extension("md.tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temp_path)
        .with_context(|| format!("writing {}", temp_path.display()))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    fs::rename(&temp_path, path).with_context(|| format!("replacing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn insert_unique(values: &mut Vec<String>, value: &str) {
    if !values
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(value))
    {
        values.insert(0, value.to_string());
    }
}

fn increment(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.to_string()).or_default() += 1;
}

fn map_summary(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn top_entries(map: &BTreeMap<String, u64>, count: usize) -> String {
    let mut items = map.iter().collect::<Vec<_>>();
    items.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
    items
        .into_iter()
        .take(count)
        .map(|(key, value)| format!("{key} ({value})"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn display_option(value: Option<&str>) -> &str {
    value.unwrap_or("not set")
}

fn retain_unmatched(values: &mut Vec<String>, query: &str) -> usize {
    let before = values.len();
    values.retain(|value| !value.to_ascii_lowercase().contains(query));
    before - values.len()
}

fn retain_unmatched_map(values: &mut BTreeMap<String, String>, query: &str) -> usize {
    let before = values.len();
    values.retain(|key, value| {
        !key.to_ascii_lowercase().contains(query) && !value.to_ascii_lowercase().contains(query)
    });
    before - values.len()
}

fn forget_option(value: &mut Option<String>, query: &str, removed: &mut usize) {
    if value
        .as_deref()
        .is_some_and(|value| value.to_ascii_lowercase().contains(query))
    {
        *value = None;
        *removed += 1;
    }
}

fn truncate_summary(summary: &str) -> String {
    summary.chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (PathBuf, MemoryStore) {
        let path = std::env::temp_dir().join(format!(
            "pulse-memory-test-{}",
            crate::session::new_session_id()
        ));
        let store = MemoryStore::at_path(path.clone()).expect("store setup");
        (path, store)
    }

    #[test]
    fn initializes_readable_files_and_saves_profile_preferences() {
        let (path, store) = store();
        assert!(store.profile_path().is_file());
        assert!(store.habits_path().is_file());
        assert!(store.facts_path().is_file());
        store
            .save_user_memory("identity", "preferred_name", "Virat")
            .unwrap();
        store
            .save_user_memory("likes_and_dislikes", "dislikes", "verbose boilerplate")
            .unwrap();
        let context = store.personalized_context().unwrap();
        assert!(context.contains("Preferred name: Virat"));
        assert!(context.contains("verbose boilerplate"));
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn saves_structured_skill_style_and_technology_preferences() {
        let (path, store) = store();
        store
            .save_user_memory("role_and_skill_level", "Rust", "intermediate-advanced")
            .unwrap();
        store
            .save_user_memory("communication_style", "friendliness", "casual-friendly")
            .unwrap();
        store
            .save_user_memory("tech_preferences", "favorite_languages", "Rust")
            .unwrap();
        store
            .save_user_memory("tech_preferences", "favorite_languages", "TypeScript")
            .unwrap();
        let profile = store.load_profile().unwrap();
        assert_eq!(
            profile.role_and_skill_level.get("Rust").map(String::as_str),
            Some("intermediate-advanced")
        );
        assert_eq!(
            profile.communication_style.friendliness.as_deref(),
            Some("casual-friendly")
        );
        assert_eq!(
            profile.tech_preferences.favorite_languages,
            ["TypeScript", "Rust"]
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn rejects_credential_like_memory_values() {
        let (path, store) = store();
        assert!(store
            .save_user_memory("fact", "api key", "sk-example-secret")
            .is_err());
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn deduplicates_facts_and_forgets_matching_profile_and_fact_entries() {
        let (path, store) = store();
        store
            .save_user_memory("fact", "platform", "Uses Apple Silicon")
            .unwrap();
        store
            .save_user_memory("fact", "platform", "Builds for arm64")
            .unwrap();
        store
            .save_user_memory("tech_preferences", "preferred_tools", "Apple Silicon arm64")
            .unwrap();
        store.forget_user_memory("arm64").unwrap();
        let facts = store.load_facts().unwrap();
        assert!(!facts.contains("Builds for arm64"));
        let profile = store.load_profile().unwrap();
        assert!(profile.tech_preferences.preferred_tools.is_empty());
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn records_local_habits_and_slash_command_counts() {
        let (path, store) = store();
        store
            .record_turn(
                Path::new("/work/pulse"),
                &["Rust"],
                "Fix this compiler error",
                "[EDIT]",
                "Fixed the parser.",
                true,
            )
            .unwrap();
        store.record_slash_command("/test").unwrap();
        store
            .record_workflow(&["read_file".into(), "edit_file".into(), "run_command".into()])
            .unwrap();
        let habits = store.load_habits().unwrap();
        assert_eq!(habits.detected_languages.get("Rust"), Some(&1));
        assert_eq!(habits.starting_modes.get("[EDIT]"), Some(&1));
        assert_eq!(habits.slash_commands.get("/test"), Some(&1));
        assert_eq!(
            habits
                .common_workflows
                .get("read_file -> edit_file -> run_command"),
            Some(&1)
        );
        assert_eq!(
            habits.project_history[0].last_session_summary,
            "Fixed the parser."
        );
        fs::remove_dir_all(path).unwrap();
    }
}
