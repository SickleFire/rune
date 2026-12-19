use colored::*;
use similar::TextDiff;
use std::io;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::api::FunctionDeclaration;
use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait AgentTool: Send + Sync {
    fn declaration(&self) -> FunctionDeclaration;
    fn is_read_only(&self) -> bool;
    fn is_destructive(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value) -> String;
}

pub struct ToolExecutor {
    workspace_root: PathBuf,
    last_checkpoint: Mutex<Option<String>>,
    restricted_patterns: Vec<String>,
    excluded_read_paths: Vec<String>,
}

impl ToolExecutor {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            last_checkpoint: Mutex::new(None),
            restricted_patterns: vec![
                ".env".to_string(),
                "secrets/".to_string(),
                "id_rsa".to_string(),
                ".pem".to_string(),
                "credentials".to_string(),
            ],
            excluded_read_paths: Vec::new(),
        }
    }

    pub fn with_excluded_read_paths(mut self, paths: Vec<String>) -> Self {
        self.excluded_read_paths = paths;
        self
    }

    pub fn has_read_exclusions(&self) -> bool {
        !self.excluded_read_paths.is_empty()
    }

    pub fn is_read_excluded(&self, path: &Path) -> bool {
        let workspace = dunce::canonicalize(&self.workspace_root)
            .unwrap_or_else(|_| self.workspace_root.clone());
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace.join(path)
        };
        path_matches_exclusions(&workspace, &absolute, &self.excluded_read_paths)
    }

    pub fn with_restricted_patterns(mut self, patterns: Vec<String>) -> Self {
        self.restricted_patterns = patterns;
        self
    }

    pub fn check_guardrails(&self, path: &Path) -> io::Result<()> {
        let path_str = path.to_string_lossy().replace('\\', "/");
        for pattern in &self.restricted_patterns {
            if path_str.contains(pattern) || path_str.starts_with(pattern) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Policy Guardrail Violation: Access to restricted path or pattern '{}' is prohibited.",
                        pattern
                    ),
                ));
            }
        }
        Ok(())
    }

    fn check_read_exclusion(&self, path: &Path) -> io::Result<()> {
        if self.is_read_excluded(path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Read access to '{}' is excluded by rune.toml.",
                    path.display()
                ),
            ));
        }
        Ok(())
    }

    pub fn sanitize_path(&self, user_path: &Path) -> io::Result<PathBuf> {
        self.check_guardrails(user_path)?;
        let canonical_workspace = dunce::canonicalize(&self.workspace_root)?;

        if user_path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Access denied: absolute path '{:?}' not allowed", user_path),
            ));
        }

        let mut resolved = canonical_workspace.clone();
        for component in user_path.components() {
            match component {
                std::path::Component::Normal(name) => {
                    resolved.push(name);
                }
                std::path::Component::CurDir => {
                    // '.' - do nothing
                }
                std::path::Component::ParentDir => {
                    // '..' - pop from resolved
                    if !resolved.pop() {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!(
                                "Access denied: '{:?}' escapes workspace boundary",
                                user_path
                            ),
                        ));
                    }
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("Invalid path component in '{:?}'", user_path),
                    ));
                }
            }

            if !resolved.starts_with(&canonical_workspace) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Access denied: '{:?}' escapes workspace boundary",
                        user_path
                    ),
                ));
            }
        }

        let mut ancestor = resolved.as_path();
        let mut tail_components = Vec::new();

        while !ancestor.exists() {
            if let Some(parent) = ancestor.parent() {
                if let Some(name) = ancestor.file_name() {
                    tail_components.push(name);
                }
                ancestor = parent;
            } else {
                break;
            }
        }

        tail_components.reverse();

        let canonical_ancestor = dunce::canonicalize(ancestor)?;

        let mut final_target = canonical_ancestor;
        for component in tail_components {
            final_target.push(component);
        }

        if !final_target.starts_with(&canonical_workspace) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Access denied: '{:?}' escapes workspace boundary",
                    user_path
                ),
            ));
        }

        Ok(final_target)
    }

    pub async fn read_file(
        &self,
        path: &Path,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<String, std::io::Error> {
        let safe_path = self.sanitize_path(path)?;
        self.check_read_exclusion(&safe_path)?;
        let content = tokio::fs::read_to_string(&safe_path).await?;

        if start_line.is_none() && end_line.is_none() {
            return Ok(content);
        }

        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();

        let start = start_line.unwrap_or(1).max(1);
        let end = end_line.unwrap_or(total_lines).min(total_lines);

        if start > total_lines || start > end {
            return Ok(format!(
                "File {:?} has {} lines. Requested range {}-{} is invalid or out of bounds.",
                safe_path, total_lines, start, end
            ));
        }

        let mut result = String::new();
        for (i, line) in lines.iter().enumerate() {
            let line_num = i + 1;
            if line_num >= start && line_num <= end {
                result.push_str(&format!("{:4} | {}\n", line_num, line));
            }
        }

        Ok(result)
    }

    pub async fn write_file(&self, path: &Path, content: &str) -> Result<String, std::io::Error> {
        let safe_path = self.sanitize_path(path)?;

        self.create_git_checkpoint(&format!("rune: pre-write checkpoint for {:?}", path))
            .await;

        let old_content = tokio::fs::read_to_string(&safe_path)
            .await
            .unwrap_or_default();

        println!(
            "\n{}: {}",
            "PREVIEW CHANGES FOR".bold().cyan(),
            path.display().to_string().yellow()
        );
        let diff = TextDiff::from_lines(old_content.as_str(), content);
        let unified = diff
            .unified_diff()
            .header(&path.display().to_string(), &path.display().to_string())
            .to_string();
        for line in unified.lines() {
            let (sign, colored_line) = if line.starts_with('+') && !line.starts_with("+++") {
                ("+ ", line[1..].green())
            } else if line.starts_with('-') && !line.starts_with("---") {
                ("- ", line[1..].red())
            } else if line.starts_with("@@") {
                ("  ", line.cyan())
            } else {
                ("  ", line.normal())
            };
            println!("{}{}", sign.dimmed(), colored_line);
        }
        println!();

        if let Some(parent) = safe_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        tokio::fs::write(safe_path.clone(), content).await?;

        Ok(format!(
            "Successfully wrote {} bytes to {:?}",
            content.len(),
            safe_path
        ))
    }

    pub async fn preview_patch(
        &self,
        path: &Path,
        search: &str,
        replace: &str,
    ) -> Result<(PathBuf, String, String), std::io::Error> {
        let safe_path = self.sanitize_path(path)?;

        if search.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "`search` must not be empty. Use write_file to create or fully rewrite a file.",
            ));
        }
        if search == replace {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "`search` and `replace` are identical; the patch would change nothing.",
            ));
        }

        let old_content = tokio::fs::read_to_string(&safe_path).await.map_err(|e| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Failed to read file for patching {:?}: {}", safe_path, e),
            )
        })?;

        // Work in LF space so CRLF files match model output; restore CRLF on write.
        let uses_crlf = old_content.contains("\r\n");
        let old_norm = old_content.replace("\r\n", "\n");
        let search_norm = search.replace("\r\n", "\n");
        let replace_norm = replace.replace("\r\n", "\n");

        // 1) Exact match, 2) fallback ignoring trailing whitespace per line.
        let exact_count = old_norm.matches(search_norm.as_str()).count();
        let (range, used_fallback): ((usize, usize), bool) = if exact_count == 1 {
            let start = old_norm.find(search_norm.as_str()).unwrap();
            ((start, start + search_norm.len()), false)
        } else if exact_count > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Search block matches {} times in file {:?}. Include more surrounding lines so it is unique.",
                    exact_count, path
                ),
            ));
        } else {
            let fuzzy = find_lines_ignoring_trailing_ws(&old_norm, &search_norm);
            match fuzzy.len() {
                1 => (fuzzy[0], true),
                0 => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Search block not found in file {:?}.{}",
                            path,
                            closest_match_hint(&old_norm, &search_norm)
                        ),
                    ));
                }
                n => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Search block matches {} times in file {:?} (ignoring trailing whitespace). Make it unique.",
                            n, path
                        ),
                    ));
                }
            }
        };

        let mut new_norm = String::with_capacity(old_norm.len() + replace_norm.len());
        new_norm.push_str(&old_norm[..range.0]);
        new_norm.push_str(&replace_norm);
        new_norm.push_str(&old_norm[range.1..]);

        let new_content = if uses_crlf {
            new_norm.replace('\n', "\r\n")
        } else {
            new_norm.clone()
        };

        println!(
            "\n{}: {}{}",
            "PREVIEW PATCH FOR".bold().cyan(),
            path.display().to_string().yellow(),
            if used_fallback {
                " (matched ignoring trailing whitespace)"
                    .dimmed()
                    .to_string()
            } else {
                String::new()
            }
        );
        let diff = TextDiff::from_lines(old_norm.as_str(), new_norm.as_str());
        let unified = diff
            .unified_diff()
            .header(&path.display().to_string(), &path.display().to_string())
            .to_string();
        for line in unified.lines() {
            let (sign, colored_line) = if line.starts_with('+') && !line.starts_with("+++") {
                ("+ ", line[1..].green())
            } else if line.starts_with('-') && !line.starts_with("---") {
                ("- ", line[1..].red())
            } else if line.starts_with("@@") {
                ("  ", line.cyan())
            } else {
                ("  ", line.normal())
            };
            println!("{}{}", sign.dimmed(), colored_line);
        }
        println!();

        Ok((safe_path, old_content, new_content))
    }

    fn format_diff(old: &str, new: &str) -> String {
        let old = old.replace("\r\n", "\n");
        let new = new.replace("\r\n", "\n");
        TextDiff::from_lines(old.as_str(), new.as_str())
            .unified_diff()
            .to_string()
    }

    pub async fn apply_patch(
        &self,
        safe_path: &Path,
        expected_old_content: &str,
        new_content: &str,
        _search_len: usize,
        _replace_len: usize,
    ) -> Result<String, std::io::Error> {
        let current = tokio::fs::read_to_string(safe_path).await.map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "Failed to re-read {:?} before applying patch: {}",
                    safe_path, e
                ),
            )
        })?;
        if current != expected_old_content {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "File {:?} changed on disk since the patch was previewed — re-read and re-patch to avoid clobbering the new changes.",
                    safe_path
                ),
            ));
        }

        // Checkpoint only now, after the patch is confirmed and about to be written.
        self.create_git_checkpoint(&format!("rune: pre-patch checkpoint for {:?}", safe_path))
            .await;

        tokio::fs::write(safe_path, new_content).await?;
        let diff_summary = Self::format_diff(expected_old_content, new_content);
        Ok(format!(
            "Successfully patched file {:?}.\nDiff summary:\n{}",
            safe_path, diff_summary
        ))
    }

    pub async fn list_files(&self, path: &Path) -> Result<String, std::io::Error> {
        let safe_path = self.sanitize_path(path)?;
        self.check_read_exclusion(&safe_path)?;
        let mut entries = tokio::fs::read_dir(safe_path).await?;
        let mut output = String::new();

        while let Some(entry) = entries.next_entry().await? {
            if self.is_read_excluded(&entry.path()) {
                continue;
            }
            let file_name = entry.file_name();
            let string = &file_name.to_string_lossy();
            let file_type = entry.file_type().await?;

            if file_type.is_dir() {
                output.push_str(&format!("[DIR]: {}\n", string));
            } else {
                output.push_str(&format!("[FILE]: {}\n", string));
            }
        }
        Ok(output)
    }

    pub async fn search_code(&self, query: &str) -> Result<String, std::io::Error> {
        let canonical_workspace = dunce::canonicalize(&self.workspace_root)?;

        if !self.excluded_read_paths.is_empty() {
            return Self::fallback_search(&canonical_workspace, query, &self.excluded_read_paths)
                .await;
        }

        let cix_result = Command::new("cix")
            .current_dir(&canonical_workspace)
            .arg(query)
            .output()
            .await;

        match cix_result {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);

                if !output.status.success() && !stdout.trim().is_empty() {
                    Ok(format!(
                        "cix search output:\n{}\nSTDERR:\n{}",
                        stdout, stderr
                    ))
                } else if !output.status.success() {
                    Ok(format!(
                        "cix search error (Exit Code {}):\n{}",
                        output.status, stderr
                    ))
                } else {
                    Ok(stdout.to_string())
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Self::fallback_search(&canonical_workspace, query, &self.excluded_read_paths).await
            }
            Err(e) => Err(e),
        }
    }

    pub async fn search_symbol(&self, query: &str) -> Result<String, std::io::Error> {
        let canonical_workspace = dunce::canonicalize(&self.workspace_root)?;

        if !self.excluded_read_paths.is_empty() {
            return Self::fallback_search(&canonical_workspace, query, &self.excluded_read_paths)
                .await;
        }

        let cix_result = Command::new("cix")
            .current_dir(&canonical_workspace)
            .arg("--symbols")
            .arg(&query)
            .output()
            .await;

        match cix_result {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);

                if !output.status.success() && !stdout.trim().is_empty() {
                    Ok(format!(
                        "cix search output:\n{}\nSTDERR:\n{}",
                        stdout, stderr
                    ))
                } else if !output.status.success() {
                    Ok(format!(
                        "cix search error (Exit Code {}):\n{}",
                        output.status, stderr
                    ))
                } else {
                    Ok(stdout.to_string())
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Self::fallback_search(&canonical_workspace, query, &self.excluded_read_paths).await
            }
            Err(e) => Err(e),
        }
    }

    async fn fallback_search(
        workspace_root: &Path,
        query: &str,
        excluded_read_paths: &[String],
    ) -> Result<String, std::io::Error> {
        let mut results = String::new();
        results.push_str("[Note: Using recursive workspace search instead of cix so excluded paths can be filtered, or because cix is unavailable]\n\n");

        let mut stack = vec![workspace_root.to_path_buf()];
        let query_lower = query.to_lowercase();

        let ignore_dirs = [".git", "target", ".cargo", "node_modules"];

        while let Some(dir) = stack.pop() {
            let mut entries = match tokio::fs::read_dir(&dir).await {
                Ok(entries) => entries,
                Err(_) => continue,
            };

            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                if path_matches_exclusions(workspace_root, &path, excluded_read_paths) {
                    continue;
                }
                let file_name = entry.file_name();
                let file_name_str = file_name.to_string_lossy();

                if path.is_dir() {
                    if ignore_dirs.contains(&file_name_str.as_ref()) {
                        continue;
                    }
                    stack.push(path);
                } else if path.is_file() {
                    if let Ok(content) = tokio::fs::read_to_string(&path).await {
                        for (line_num, line) in content.lines().enumerate() {
                            if line.to_lowercase().contains(&query_lower) {
                                let rel_path = path.strip_prefix(workspace_root).unwrap_or(&path);
                                results.push_str(&format!(
                                    "{}:{}: {}\n",
                                    rel_path.display(),
                                    line_num + 1,
                                    line
                                ));
                            }
                        }
                    }
                }
            }
        }

        if results.lines().count() <= 1 {
            results.push_str(&format!("No matches found for query '{}'.\n", query));
        }

        Ok(results)
    }

    pub async fn execute_commands(&self, cmd: &str) -> Result<String, std::io::Error> {
        let cmd_lower = cmd.to_lowercase();
        let dangerous_keywords = [
            "rm -rf /",
            "drop database",
            "mkfs",
            "> /dev/sda",
            ":(){ :|:& };:",
        ];
        for kw in &dangerous_keywords {
            if cmd_lower.contains(kw) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Policy Guardrail Violation: Destructive command pattern '{}' is blocked by security guardrails.",
                        kw
                    ),
                ));
            }
        }

        let canonical_workspace = dunce::canonicalize(&self.workspace_root)?;

        #[cfg(target_os = "windows")]
        let output = Command::new("cmd")
            .current_dir(canonical_workspace)
            .args(["/C", cmd])
            .output()
            .await?;

        #[cfg(not(target_os = "windows"))]
        let output = Command::new("sh")
            .current_dir(canonical_workspace)
            .args(["-c", cmd])
            .output()
            .await?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        let result = format!(
            "Exit Code: {}\nSTDOUT:\n{}\nSTDERR:\n{}",
            output.status, stdout, stderr
        );

        Ok(result)
    }

    pub async fn execute_batch(&self, commands: &[String]) -> Result<String, std::io::Error> {
        self.create_git_checkpoint("rune: pre-batch execution checkpoint")
            .await;
        let mut batch_output = String::new();

        for (i, cmd) in commands.iter().enumerate() {
            batch_output.push_str(&format!(
                "=== [Command {}/{}: {}] ===\n",
                i + 1,
                commands.len(),
                cmd
            ));
            match self.execute_commands(cmd).await {
                Ok(result) => {
                    batch_output.push_str(&result);
                    batch_output.push_str("\n\n");

                    if result.contains("Exit Code: 1")
                        || result.contains("Exit Code: exit status: 1")
                        || result.contains("Exit Code: 101")
                    {
                        batch_output
                            .push_str("[Batch execution halted due to non-zero exit code]\n");
                        break;
                    }
                }
                Err(e) => {
                    batch_output.push_str(&format!("Error executing command: {}\n\n", e));
                    break;
                }
            }
        }

        Ok(batch_output)
    }

    pub async fn undo_git_checkpoint(&self) -> Result<String, std::io::Error> {
        let canonical_workspace = dunce::canonicalize(&self.workspace_root)?;
        let hash = self.last_checkpoint.lock().await.clone();
        let hash = hash.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "No checkpoint available to restore.",
            )
        })?;

        let output = Command::new("git")
            .current_dir(&canonical_workspace)
            .args(["checkout", &hash, "--", "."])
            .output()
            .await?;

        if output.status.success() {
            Ok(format!(
                "Successfully restored working tree to checkpoint {}",
                hash
            ))
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(io::Error::new(
                io::ErrorKind::Other,
                format!("Failed to restore checkpoint: {}", stderr),
            ))
        }
    }

    pub async fn git_status(&self) -> Result<String, std::io::Error> {
        self.execute_commands("git status").await
    }

    pub async fn git_diff(&self, path: Option<&str>) -> Result<String, std::io::Error> {
        let canonical_workspace = dunce::canonicalize(&self.workspace_root)?;
        let mut command = Command::new("git");
        command
            .current_dir(&canonical_workspace)
            .args(["diff", "--"]);

        if let Some(path) = path.filter(|path| !path.is_empty()) {
            let safe_path = self.sanitize_path(Path::new(path))?;
            self.check_read_exclusion(&safe_path)?;
            let relative = safe_path.strip_prefix(&canonical_workspace).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Git diff path is outside the workspace.",
                )
            })?;
            command.arg(if relative.as_os_str().is_empty() {
                Path::new(".")
            } else {
                relative
            });
        } else {
            command.arg(".");
        }

        for pattern in &self.excluded_read_paths {
            let pattern = normalize_path(Path::new(pattern));
            if !pattern.is_empty() {
                command.arg(format!(":(exclude,glob){pattern}"));
            }
        }

        let output = command.output().await?;
        if !output.status.success() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub async fn git_commit(&self, message: &str) -> Result<String, std::io::Error> {
        let canonical_workspace = dunce::canonicalize(&self.workspace_root)?;

        let add_output = Command::new("git")
            .current_dir(&canonical_workspace)
            .args(["add", "-A"])
            .output()
            .await?;

        if !add_output.status.success() {
            let stderr = String::from_utf8_lossy(&add_output.stderr);
            return Ok(format!("git add failed:\n{}", stderr));
        }

        let commit_output = Command::new("git")
            .current_dir(&canonical_workspace)
            .args(["commit", "-m", message])
            .output()
            .await?;

        let stdout = String::from_utf8_lossy(&commit_output.stdout);
        let stderr = String::from_utf8_lossy(&commit_output.stderr);

        Ok(format!(
            "Exit Code: {}\nSTDOUT:\n{}\nSTDERR:\n{}",
            commit_output.status, stdout, stderr
        ))
    }

    async fn create_git_checkpoint(&self, message: &str) {
        let canonical_workspace = match dunce::canonicalize(&self.workspace_root) {
            Ok(w) => w,
            Err(_) => return,
        };

        let is_git = Command::new("git")
            .current_dir(&canonical_workspace)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);

        if !is_git {
            return;
        }

        let create_output = Command::new("git")
            .current_dir(&canonical_workspace)
            .args(["stash", "create"])
            .output()
            .await;

        let hash = match create_output {
            Ok(output) => {
                let h = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if h.is_empty() {
                    "HEAD".to_string()
                } else {
                    let _ = Command::new("git")
                        .current_dir(&canonical_workspace)
                        .args(["stash", "store", "-m", message, &h])
                        .output()
                        .await;
                    h
                }
            }
            Err(_) => return,
        };

        *self.last_checkpoint.lock().await = Some(hash);
    }

    pub async fn preview_write(
        &self,
        path: &Path,
        content: &str,
    ) -> Result<(PathBuf, String), std::io::Error> {
        let safe_path = self.sanitize_path(path)?;
        self.create_git_checkpoint(&format!("rune: pre-write checkpoint for {:?}", path))
            .await;

        let old_content = tokio::fs::read_to_string(&safe_path)
            .await
            .unwrap_or_default();

        println!(
            "\n{}: {}",
            "PREVIEW CHANGES FOR".bold().cyan(),
            path.display().to_string().yellow()
        );
        let diff = TextDiff::from_lines(old_content.as_str(), content);
        let unified = diff
            .unified_diff()
            .header(&path.display().to_string(), &path.display().to_string())
            .to_string();
        for line in unified.lines() {
            let (sign, colored_line) = if line.starts_with('+') && !line.starts_with("+++") {
                ("+ ", line[1..].green())
            } else if line.starts_with('-') && !line.starts_with("---") {
                ("- ", line[1..].red())
            } else if line.starts_with("@@") {
                ("  ", line.cyan())
            } else {
                ("  ", line.normal())
            };
            println!("{}{}", sign.dimmed(), colored_line);
        }
        println!();
        let _ = std::io::Write::flush(&mut std::io::stdout());

        Ok((safe_path, old_content))
    }

    pub async fn apply_write(
        &self,
        safe_path: &Path,
        expected_old_content: &str,
        content: &str,
    ) -> Result<String, std::io::Error> {
        let current = tokio::fs::read_to_string(safe_path)
            .await
            .unwrap_or_default();
        if current != expected_old_content {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "File {:?} changed on disk since it was last read — re-read it before writing to avoid clobbering the new changes.",
                    safe_path
                ),
            ));
        }
        if let Some(parent) = safe_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(safe_path, content).await?;
        let diff_summary = Self::format_diff(expected_old_content, content);
        Ok(format!(
            "Successfully wrote file {:?}.\nDiff summary:\n{}",
            safe_path, diff_summary
        ))
    }
}

fn normalize_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_matches('/')
        .to_lowercase()
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let value = value.to_lowercase();
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let mut previous = vec![false; value.len() + 1];
    previous[0] = true;

    for token in pattern {
        let mut current = vec![false; value.len() + 1];
        match token {
            '*' => {
                current[0] = previous[0];
                for index in 1..=value.len() {
                    current[index] = previous[index] || current[index - 1];
                }
            }
            '?' => {
                for index in 1..=value.len() {
                    current[index] = previous[index - 1];
                }
            }
            character => {
                for index in 1..=value.len() {
                    current[index] = previous[index - 1] && character == value[index - 1];
                }
            }
        }
        previous = current;
    }
    previous[value.len()]
}

/// Byte ranges in `haystack` where `needle` matches line-by-line, ignoring
/// trailing whitespace on each line. Used as a fallback when the exact match fails.
fn find_lines_ignoring_trailing_ws(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let needle_lines: Vec<&str> = needle
        .trim_end_matches('\n')
        .split('\n')
        .map(|l| l.trim_end())
        .collect();
    if needle_lines.is_empty() || needle_lines.iter().all(|l| l.is_empty()) {
        return Vec::new();
    }

    // (start_offset, line_without_newline, has_newline)
    let mut lines: Vec<(usize, &str, bool)> = Vec::new();
    let mut offset = 0;
    for chunk in haystack.split_inclusive('\n') {
        let has_nl = chunk.ends_with('\n');
        let body = chunk.strip_suffix('\n').unwrap_or(chunk);
        lines.push((offset, body, has_nl));
        offset += chunk.len();
    }

    let n = needle_lines.len();
    let mut out = Vec::new();
    if lines.len() < n {
        return out;
    }
    for i in 0..=(lines.len() - n) {
        let matches = (0..n).all(|j| lines[i + j].1.trim_end() == needle_lines[j]);
        if matches {
            let (last_start, last_body, last_has_nl) = lines[i + n - 1];
            let mut end = last_start + last_body.len();
            if needle.ends_with('\n') && last_has_nl {
                end += 1;
            }
            out.push((lines[i].0, end));
        }
    }
    out
}

/// Describe the file line most similar to the first non-empty line of `search`,
/// so the model can correct its search block in one retry.
fn closest_match_hint(content: &str, search: &str) -> String {
    let Some(target) = search.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return String::new();
    };
    let mut best: Option<(usize, f32, &str)> = None;
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ratio = TextDiff::from_chars(target, trimmed).ratio();
        if best.map_or(true, |(_, r, _)| ratio > r) {
            best = Some((idx, ratio, line));
        }
    }
    match best {
        Some((idx, ratio, _)) if ratio >= 0.6 => {
            let lines: Vec<&str> = content.lines().collect();
            let start = idx.saturating_sub(1);
            let end = (idx + 4).min(lines.len());
            let snippet = lines[start..end]
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{:>5}| {}", start + i + 1, l))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "\nClosest match is near line {} (similarity {:.0}%). Actual file content there:\n{}\n\
                 Re-read that range with read_file and copy the search block exactly.",
                idx + 1,
                ratio * 100.0,
                snippet
            )
        }
        _ => "\nNo similar line found. The file may have changed; re-read it with read_file."
            .to_string(),
    }
}

fn path_matches_exclusions(root: &Path, path: &Path, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    path_matches_exclusions_lexically(root, path, patterns)
        || dunce::canonicalize(path)
            .ok()
            .is_some_and(|resolved| path_matches_exclusions_lexically(root, &resolved, patterns))
}

fn path_matches_exclusions_lexically(root: &Path, path: &Path, patterns: &[String]) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let normalized_path = normalize_path(relative);
    let components: Vec<&str> = normalized_path.split('/').collect();

    patterns.iter().any(|pattern| {
        let pattern = normalize_path(Path::new(pattern));
        if pattern.is_empty() {
            return false;
        }
        let patterns = pattern
            .strip_prefix("**/")
            .map(|stripped| vec![pattern.as_str(), stripped])
            .unwrap_or_else(|| vec![pattern.as_str()]);

        patterns.iter().any(|pattern| {
            let with_directory_slash = format!("{normalized_path}/");
            wildcard_matches(pattern, &normalized_path)
                || wildcard_matches(pattern, &with_directory_slash)
                || normalized_path
                    .split('/')
                    .skip(1)
                    .any(|suffix| wildcard_matches(pattern, suffix))
                || normalized_path
                    .split('/')
                    .any(|component| wildcard_matches(pattern, component))
                || (!pattern.contains('/')
                    && components
                        .iter()
                        .any(|component| wildcard_matches(pattern, component)))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_sanitize_path_restricted_pattern() {
        let dir = tempdir().unwrap();
        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let res = executor.sanitize_path(Path::new(".env"));
        assert!(res.is_err());
        let res2 = executor.sanitize_path(Path::new("secrets/db_password.txt"));
        assert!(res2.is_err());
    }

    #[tokio::test]
    async fn test_destructive_command_guardrail() {
        let dir = tempdir().unwrap();
        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let res = executor.execute_commands("rm -rf /").await;
        assert!(res.is_err());
    }

    #[test]
    fn test_sanitize_path_normal() {
        let dir = tempdir().unwrap();
        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let safe = executor.sanitize_path(Path::new("src/main.rs")).unwrap();
        assert!(safe.starts_with(dunce::canonicalize(dir.path()).unwrap()));
    }

    #[test]
    fn test_sanitize_path_relative_traversal_escape() {
        let dir = tempdir().unwrap();
        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let res = executor.sanitize_path(Path::new("non_existent_dir/../../etc/passwd"));
        assert!(res.is_err());
    }

    #[test]
    fn test_sanitize_path_dot_dot_inside() {
        let dir = tempdir().unwrap();
        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let safe = executor.sanitize_path(Path::new("subdir/../file.txt"));
        assert!(safe.is_ok());
    }

    #[tokio::test]
    async fn test_read_file_line_range() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("range.txt");
        tokio::fs::write(&file_path, "Line 1\nLine 2\nLine 3\nLine 4\nLine 5\n")
            .await
            .unwrap();

        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let res = executor
            .read_file(Path::new("range.txt"), Some(2), Some(4))
            .await
            .unwrap();

        assert!(res.contains("2 | Line 2"));
        assert!(res.contains("3 | Line 3"));
        assert!(res.contains("4 | Line 4"));
        assert!(!res.contains("1 | Line 1"));
        assert!(!res.contains("5 | Line 5"));
    }

    #[tokio::test]
    async fn test_excluded_read_paths_block_reads_and_hide_listing_entries() {
        let dir = tempdir().unwrap();
        tokio::fs::write(dir.path().join("private.env"), "secret material")
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("public.txt"), "public content")
            .await
            .unwrap();

        let executor = ToolExecutor::new(dir.path().to_path_buf())
            .with_excluded_read_paths(vec!["*.env".to_string()]);

        let read_result = executor
            .read_file(Path::new("private.env"), None, None)
            .await;
        assert_eq!(
            read_result.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let listing = executor.list_files(Path::new(".")).await.unwrap();
        assert!(!listing.contains("private.env"));
        assert!(listing.contains("public.txt"));
    }

    #[tokio::test]
    async fn test_excluded_read_paths_apply_to_search() {
        let dir = tempdir().unwrap();
        tokio::fs::write(dir.path().join("private.env"), "distinctive secret phrase")
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("public.txt"), "distinctive public phrase")
            .await
            .unwrap();

        let executor = ToolExecutor::new(dir.path().to_path_buf())
            .with_excluded_read_paths(vec!["*.env".to_string()]);
        let results = executor.search_code("distinctive").await.unwrap();

        assert!(!results.contains("private.env"));
        assert!(!results.contains("secret phrase"));
        assert!(results.contains("public.txt"));
        assert!(results.contains("public phrase"));
    }

    #[tokio::test]
    async fn test_excluded_read_paths_apply_to_git_diff() {
        let dir = tempdir().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        assert!(
            git(&["config", "user.email", "test@example.com"])
                .status
                .success()
        );
        assert!(git(&["config", "user.name", "Rune Test"]).status.success());

        tokio::fs::write(dir.path().join("private.txt"), "initial private content")
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("public.txt"), "initial public content")
            .await
            .unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-m", "initial"]).status.success());
        tokio::fs::write(dir.path().join("private.txt"), "changed private content")
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("public.txt"), "changed public content")
            .await
            .unwrap();

        let executor = ToolExecutor::new(dir.path().to_path_buf())
            .with_excluded_read_paths(vec!["private.txt".to_string()]);
        let diff = executor.git_diff(None).await.unwrap();

        assert!(!diff.contains("private.txt"));
        assert!(!diff.contains("private content"));
        assert!(diff.contains("public.txt"));
        assert!(diff.contains("changed public content"));
    }

    #[tokio::test]
    async fn test_patch_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test.txt");
        tokio::fs::write(&file_path, "Hello world!\nThis is a test file.\nGoodbye.\n")
            .await
            .unwrap();

        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let (safe_path, old_content, new_content) = executor
            .preview_patch(
                Path::new("test.txt"),
                "This is a test file.",
                "This is a patched file.",
            )
            .await
            .unwrap();
        let res = executor
            .apply_patch(
                &safe_path,
                &old_content,
                &new_content,
                "This is a test file.".len(),
                "This is a patched file.".len(),
            )
            .await;
        assert!(res.is_ok());

        let new_content = tokio::fs::read_to_string(&file_path).await.unwrap();
        assert!(new_content.contains("This is a patched file."));
        assert!(!new_content.contains("This is a test file."));
    }

    #[tokio::test]
    async fn test_patch_file_rejects_stale_write() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test.txt");
        tokio::fs::write(&file_path, "Hello world!\nThis is a test file.\nGoodbye.\n")
            .await
            .unwrap();

        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let (safe_path, old_content, new_content) = executor
            .preview_patch(
                Path::new("test.txt"),
                "This is a test file.",
                "This is a patched file.",
            )
            .await
            .unwrap();

        // Simulate an external edit landing after the preview but before apply.
        tokio::fs::write(
            &file_path,
            "Hello world!\nSomeone else edited this.\nGoodbye.\n",
        )
        .await
        .unwrap();

        let res = executor
            .apply_patch(
                &safe_path,
                &old_content,
                &new_content,
                "This is a test file.".len(),
                "This is a patched file.".len(),
            )
            .await;

        assert!(res.is_err());
        let on_disk = tokio::fs::read_to_string(&file_path).await.unwrap();
        assert!(on_disk.contains("Someone else edited this."));
    }
}
