use colored::*;
use rune_code::agent::{AgentConfig, AgentRole, MultiAgentConfig, MultiAgentOrchestrator};
use rune_code::api::LLMProvider;
use rune_code::config::RuneConfig;
use rustyline::Context;
use rustyline::Editor;
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::{Hinter, HistoryHinter};
use rustyline::validate::Validator;
use std::env;
use std::error::Error;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

// ───────────────────────── Line editor helper ─────────────────────────

struct RuneCodeHelper {
    hinter: HistoryHinter,
    tool_executor: rune_code::tools::ToolExecutor,
}

impl Hinter for RuneCodeHelper {
    type Hint = String;
    fn hint(&self, line: &str, pos: usize, ctx: &Context<'_>) -> Option<String> {
        self.hinter.hint(line, pos, ctx)
    }
}

impl Highlighter for RuneCodeHelper {}
impl Validator for RuneCodeHelper {}

impl Completer for RuneCodeHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let line_up_to_cursor = &line[..pos];

        if line_up_to_cursor.starts_with('/') {
            let commands = [
                "/help",
                "/tools",
                "/context",
                "/tokens",
                "/files",
                "/tree",
                "/auto",
                "/plan",
                "/execute",
                "/model",
                "/save",
                "/load",
                "/clear",
                "/reset",
                "/undo",
                "/provider",
                "/init",
                "/config",
                "/render",
                "/automations",
                "/automation",
            ];
            let pairs = commands
                .iter()
                .filter(|cmd| cmd.starts_with(line_up_to_cursor))
                .map(|cmd| Pair {
                    display: cmd.to_string(),
                    replacement: cmd.to_string(),
                })
                .collect();
            return Ok((0, pairs));
        }

        if let Some(at_idx) = line_up_to_cursor.rfind('@') {
            let prefix = &line_up_to_cursor[at_idx + 1..];
            let mut pairs = Vec::new();
            if let Ok(workspace) = std::env::current_dir() {
                collect_file_candidates(&workspace, prefix, &mut pairs, &self.tool_executor);
            }
            return Ok((at_idx + 1, pairs));
        }

        Ok((0, Vec::new()))
    }
}

impl rustyline::Helper for RuneCodeHelper {}

fn collect_file_candidates(
    dir: &Path,
    prefix: &str,
    pairs: &mut Vec<Pair>,
    tool_executor: &rune_code::tools::ToolExecutor,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    let ignore_dirs = [".git", "target", ".cargo", "node_modules"];
    let cwd = std::env::current_dir().unwrap_or_default();

    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if ignore_dirs.contains(&name_str.as_ref()) || tool_executor.is_read_excluded(&path) {
            continue;
        }

        if path.is_dir() {
            collect_file_candidates(&path, prefix, pairs, tool_executor);
        } else if path.is_file() {
            if let Ok(rel_path) = path.strip_prefix(&cwd) {
                let rel_str = rel_path.to_string_lossy().replace('\\', "/");
                if rel_str.starts_with(prefix)
                    || rel_str.to_lowercase().contains(&prefix.to_lowercase())
                {
                    pairs.push(Pair {
                        display: rel_str.clone(),
                        replacement: rel_str,
                    });
                }
            }
        }
    }
}

// ───────────────────────── Provider construction ─────────────────────────

const PROVIDERS: [&str; 7] = [
    "gemini",
    "openai",
    "groq",
    "openrouter",
    "anthropic",
    "ollama",
    "lmstudio",
];

fn key_or_env(configured: Option<&String>, var: &str) -> String {
    configured
        .filter(|k| !k.is_empty())
        .cloned()
        .unwrap_or_else(|| env::var(var).unwrap_or_default())
}

fn api_key(config: &RuneConfig, provider: &str) -> String {
    match provider {
        "gemini" => key_or_env(config.gemini_api_key.as_ref(), "GEMINI_API_KEY"),
        "openai" => key_or_env(config.openai_api_key.as_ref(), "OPENAI_API_KEY"),
        "groq" => key_or_env(config.groq_api_key.as_ref(), "GROQ_API_KEY"),
        "openrouter" => key_or_env(config.openrouter_api_key.as_ref(), "OPENROUTER_API_KEY"),
        "anthropic" => key_or_env(config.anthropic_api_key.as_ref(), "ANTHROPIC_API_KEY"),
        _ => String::new(),
    }
}

fn default_model(config: &RuneConfig, provider: &str) -> String {
    let pick = |configured: &Option<String>, fallback: &str| {
        configured.clone().unwrap_or_else(|| fallback.to_string())
    };
    match provider {
        "gemini" => pick(&config.gemini_model, "gemini-3.5-flash-lite"),
        "openai" => pick(&config.openai_model, "gpt-5.6-luna"),
        "groq" => pick(&config.groq_model, "openai/gpt-oss-120b"),
        "openrouter" => pick(&config.openrouter_model, "openai/gpt-4o-mini"),
        "anthropic" => pick(&config.anthropic_model, "claude-3-5-sonnet"),
        "ollama" => pick(&config.ollama_model, "llama3"),
        "lmstudio" => pick(&config.lm_studio_model, "local-model"),
        _ => String::new(),
    }
}

/// Explicit provider from config if valid, otherwise the first provider that has a key.
fn resolve_provider_name(config: &RuneConfig) -> Option<String> {
    let requested = config
        .provider
        .as_deref()
        .unwrap_or("auto")
        .to_ascii_lowercase();
    if PROVIDERS.contains(&requested.as_str()) {
        return Some(requested);
    }
    ["gemini", "openai", "groq", "openrouter", "anthropic"]
        .into_iter()
        .find(|p| !api_key(config, p).is_empty())
        .map(String::from)
}

fn openai_compatible_v1(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/v1") {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

fn build_provider(
    config: &RuneConfig,
    name: &str,
    model: &str,
    verbose: bool,
) -> Option<Arc<dyn LLMProvider>> {
    use rune_code::api::{
        GeminiCascadingProvider, GeminiProvider, GroqProvider, OpenAIProvider, OpenRouterProvider,
    };

    let interval = Duration::from_millis(config.gemini_min_request_interval_ms);
    let max_tpm = config.gemini_max_input_tokens_per_minute;

    Some(match name {
        "gemini" => {
            let key = api_key(config, "gemini");
            if config.enable_gemini_cascade {
                let models = config.gemini_cascade_models.clone().unwrap_or_else(|| {
                    vec![
                        model.to_string(),
                        "gemini-3.8-flash".to_string(),
                        "gemini-3.6-flash".to_string(),
                    ]
                });
                if verbose {
                    println!("[Rune: Using Gemini Cascading Provider with models: {models:?}]");
                }
                Arc::new(
                    GeminiCascadingProvider::new(key, models)
                        .with_request_limits(interval, max_tpm),
                )
            } else {
                Arc::new(
                    GeminiProvider::new(key, model.to_string())
                        .with_request_limits(interval, max_tpm),
                )
            }
        }
        "openai" => Arc::new(
            OpenAIProvider::new(api_key(config, "openai"), model.to_string())
                .with_reasoning_effort("none"),
        ),
        "groq" => Arc::new(GroqProvider::new(
            api_key(config, "groq"),
            model.to_string(),
        )),
        "openrouter" => Arc::new(OpenRouterProvider::new(
            api_key(config, "openrouter"),
            model.to_string(),
        )),
        // Anthropic's OpenAI-compatible endpoint (previously this hit api.openai.com).
        "anthropic" => Arc::new(
            OpenAIProvider::new(api_key(config, "anthropic"), model.to_string())
                .with_base_url("https://api.anthropic.com/v1"),
        ),
        "ollama" => {
            let base = config
                .ollama_base_url
                .as_deref()
                .unwrap_or("http://localhost:11434");
            let url = openai_compatible_v1(base);
            if verbose {
                println!("[Rune: Using Ollama local provider at {url} (model: {model})]");
            }
            Arc::new(
                OpenAIProvider::new("ollama-local".into(), model.to_string()).with_base_url(url),
            )
        }
        "lmstudio" => {
            let base = config
                .lm_studio_base_url
                .as_deref()
                .unwrap_or("http://localhost:1234/v1");
            let url = openai_compatible_v1(base);
            if verbose {
                println!("[Rune: Using LM Studio local provider at {url} (model: {model})]");
            }
            Arc::new(
                OpenAIProvider::new("lm-studio-local".into(), model.to_string()).with_base_url(url),
            )
        }
        _ => return None,
    })
}

// ───────────────────────── Orchestrator construction ─────────────────────────

struct ToolFlags {
    unity_lite: bool,
    unity: bool,
    godot: bool,
    web: bool,
    github: bool,
    mysql: bool,
    docker: bool,
    mysql_url: Option<String>,
}

fn make_multi_config(multi: bool, config: &RuneConfig, active_model: &str) -> MultiAgentConfig {
    if multi {
        let architect_model = config
            .architect_model
            .clone()
            .unwrap_or_else(|| active_model.to_string());
        let coder_model = config
            .coder_model
            .clone()
            .unwrap_or_else(|| active_model.to_string());
        MultiAgentConfig {
            agents: vec![
                AgentConfig {
                    name: "Architect".into(),
                    role: AgentRole::Architect,
                    model: architect_model,
                    system_prompt: Some("You are the Architect agent. Your goal is to analyze user requests, inspect files, \
        search code, and formulate clear step-by-step execution plans efficiently with minimal tokens. \
        You cannot edit files or run commands — your only output is a plan.".into()),
                },
                AgentConfig {
                    name: "Coder".into(),
                    role: AgentRole::Coder,
                    model: coder_model,
                    system_prompt: Some("You are the Coder agent. Your goal is to take the user request and Architect's plan, then execute precise edits, run tests, and complete the implementation.".into()),
                },
            ],
        }
    } else {
        MultiAgentConfig {
            agents: vec![AgentConfig {
                name: "RuneAgent".into(),
                role: AgentRole::Coder,
                model: active_model.to_string(),
                system_prompt: None,
            }],
        }
    }
}

macro_rules! add_tools {
    ($orch:ident, $($tool:expr),+ $(,)?) => {
        $( $orch = $orch.with_tool_on_all(Arc::new($tool)); )+
    };
}

fn build_orchestrator(
    provider: &Arc<dyn LLMProvider>,
    workspace_root: &Path,
    config: &RuneConfig,
    multi_agent_mode: bool,
    active_model: &str,
    flags: &ToolFlags,
    verbose: bool,
) -> MultiAgentOrchestrator {
    use rune_code::{
        docker_tools as dk, github_tools as gh, godot_tools as gd, memory_tools as mem,
        mysql_tools as my, notes_tools as notes, unity_tools as un, web_tools as web,
    };

    let mut orchestrator = MultiAgentOrchestrator::new_with_read_exclusions(
        Arc::clone(provider),
        workspace_root.to_path_buf(),
        make_multi_config(multi_agent_mode, config, active_model),
        config.excluded_read_paths.clone(),
    )
    .expect("Failed to initialize multi-agent orchestrator");

    let say = |msg: &str| {
        if verbose {
            println!("{}", msg.cyan());
        }
    };

    // Core persistent memory, notes and session tools: always on.
    add_tools!(
        orchestrator,
        mem::RememberPreferenceTool,
        mem::RecallMemoryTool,
        mem::RecordFixTool,
        mem::RecordFileRelationTool,
        notes::ListRuneNotesTool,
        notes::ReadRuneNoteTool,
        notes::UpsertRuneNoteTool,
        notes::SearchRuneNotesTool,
        notes::RecallRelatedRuneNotesTool,
    );

    if flags.unity_lite {
        say("Unity-lite editor tools enabled (inspection, validation & logs).");
        add_tools!(
            orchestrator,
            un::UnityInspectSceneTool::new(),
            un::UnityInspectComponentsTool::new(),
            un::UnityFindAssetsTool::new(),
            un::UnityValidateReferencesTool::new(),
            un::UnityReadConsoleLogsTool::new(),
        );
    }

    if flags.unity {
        say("Unity editor tools enabled.");
        add_tools!(
            orchestrator,
            un::UnityInspectSceneTool::new(),
            un::UnitySetPropertyTool::new(),
            un::UnityInspectComponentsTool::new(),
            un::UnityAssignReferenceTool::new(),
            un::UnityValidateReferencesTool::new(),
            un::UnityAddComponentTool::new(),
            un::UnityFindAssetsTool::new(),
            un::UnityInstantiatePrefabTool::new(),
            un::UnityCreateScriptableObjectTool::new(),
            un::UnityRefreshAssetDatabaseTool::new(),
            un::UnityReadConsoleLogsTool::new(),
        );
    }

    if flags.godot {
        say("Godot editor tools enabled.");
        add_tools!(
            orchestrator,
            gd::GodotInspectSceneTool::new(),
            gd::GodotInspectNodePropertiesTool::new(),
            gd::GodotCreateNodeTool::new(),
        );
    }

    if flags.web {
        say("Web utility tools enabled.");
        add_tools!(
            orchestrator,
            web::HttpRequestTool::new(),
            web::FetchWebPageTool::new(),
            web::CheckTcpPortTool::new(),
        );
    }

    if flags.github {
        say("GitHub integration tools enabled.");
        add_tools!(
            orchestrator,
            gh::GitHubIssueTool::new(),
            gh::GitHubPullRequestDiffTool::new(),
            gh::GitHubCreateIssueTool::new(),
            gh::GitHubCreateCommentTool::new(),
            gh::GitHubCreatePullRequestTool::new(),
        );
    }

    if flags.mysql {
        say("MySQL database tools enabled.");
        add_tools!(
            orchestrator,
            my::MysqlListTablesTool::new(flags.mysql_url.clone()),
            my::MysqlDescribeTableTool::new(flags.mysql_url.clone()),
            my::MysqlExecuteQueryTool::new(flags.mysql_url.clone()),
        );
    }

    if flags.docker {
        say("Docker container tools enabled.");
        add_tools!(
            orchestrator,
            dk::DockerListContainersTool::new(),
            dk::DockerContainerLogsTool::new(),
            dk::DockerStartContainerTool::new(),
            dk::DockerStopContainerTool::new(),
            dk::DockerListImagesTool::new(),
            dk::DockerInspectContainerTool::new(),
        );
    }

    orchestrator
}

// ───────────────────────── rune.toml editing ─────────────────────────

fn prompt_line(label: &str) -> String {
    print!("{label}");
    let _ = std::io::stdout().flush();
    let mut input = String::new();
    let _ = std::io::stdin().read_line(&mut input);
    input.trim().to_string()
}

fn mask_secret(value: &str) -> String {
    let tail: String = value
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if value.chars().count() <= 4 {
        "****".to_string()
    } else {
        format!("****{tail}")
    }
}

/// Load rune.toml as a generic table so unknown/other settings survive edits.
/// Refuses to continue if the file exists but can't be parsed (to avoid wiping it).
fn load_config_table(path: &Path) -> Result<toml::Table, String> {
    if !path.exists() {
        return Ok(toml::Table::new());
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path:?}: {e}"))?;
    text.parse::<toml::Table>()
        .map_err(|e| format!("{path:?} is not valid TOML ({e}); fix it manually first"))
}

fn save_config_table(path: &Path, table: &toml::Table) -> std::io::Result<()> {
    if path.exists() {
        let _ = std::fs::copy(path, path.with_extension("toml.bak"));
    }
    let text = toml::to_string_pretty(table).map_err(std::io::Error::other)?;
    std::fs::write(path, text)
}

fn run_config_wizard() {
    let path = Path::new("rune.toml");
    let mut table = match load_config_table(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{}", format!("Config editor aborted: {e}").red());
            return;
        }
    };

    println!(
        "{}",
        "=== Rune Configuration Editor (/config) ===".cyan().bold()
    );
    println!(
        "Editing {} (other settings are preserved; backup saved as rune.toml.bak).",
        path.display()
    );
    println!("Press Enter to keep the current value.");

    let sections: [(&str, &[(&str, &str)]); 3] = [
        (
            "[1/3] Provider & API keys",
            &[
                (
                    "provider",
                    "Default provider (gemini|openai|groq|openrouter|anthropic|ollama|lmstudio)",
                ),
                ("gemini_api_key", "Gemini API key"),
                ("openai_api_key", "OpenAI API key"),
                ("groq_api_key", "Groq API key"),
                ("openrouter_api_key", "OpenRouter API key"),
                ("anthropic_api_key", "Anthropic API key"),
            ],
        ),
        (
            "[2/3] Models",
            &[
                ("gemini_model", "Gemini model"),
                ("openai_model", "OpenAI model"),
                ("groq_model", "Groq model"),
                ("openrouter_model", "OpenRouter model"),
                ("anthropic_model", "Anthropic model"),
                ("architect_model", "Architect model (multi-agent)"),
                ("coder_model", "Coder model (multi-agent)"),
            ],
        ),
        ("[3/3] Database", &[("mysql_url", "MySQL URL (optional)")]),
    ];

    for (title, fields) in sections {
        println!("\n{title}:");
        for (key, label) in fields {
            let current = table
                .get(*key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let shown = if current.is_empty() {
                "(empty)".to_string()
            } else if key.ends_with("api_key") {
                mask_secret(&current)
            } else {
                current.clone()
            };
            let input = prompt_line(&format!("  {label} [{shown}] : "));
            if !input.is_empty() {
                table.insert((*key).to_string(), toml::Value::String(input));
            }
        }
    }

    match save_config_table(path, &table) {
        Ok(()) => {
            println!("{}", format!("Updated {}", path.display()).green().bold());
            println!(
                "{}",
                "Restart Rune or use /provider to apply changes.".cyan()
            );
        }
        Err(e) => eprintln!("{}", format!("Failed to write rune.toml: {e}").red()),
    }
}

fn run_init_wizard() {
    let path = Path::new("rune.toml");
    if path.exists() {
        let answer = prompt_line("rune.toml already exists. Overwrite? (y/N): ");
        if !answer.eq_ignore_ascii_case("y") {
            println!("{}", "Cancelled rune.toml initialization.".yellow());
            return;
        }
    }

    println!(
        "{}",
        "=== Rune Configuration Wizard (/init) ===".cyan().bold()
    );
    println!("Choose default provider:");
    for (i, p) in PROVIDERS.iter().enumerate() {
        println!("  {}) {p}", i + 1);
    }
    let choice = prompt_line("Enter choice [1-7, default: 1]: ");
    let provider = choice
        .parse::<usize>()
        .ok()
        .and_then(|n| PROVIDERS.get(n.wrapping_sub(1)).copied())
        .or_else(|| PROVIDERS.iter().copied().find(|p| *p == choice.as_str()))
        .unwrap_or("gemini");

    let blank = RuneConfigDefaults;
    let def_model = blank.model(provider);

    let mut table = toml::Table::new();
    table.insert("provider".into(), provider.into());

    match provider {
        "ollama" | "lmstudio" => {
            let default_url = if provider == "ollama" {
                "http://localhost:11434"
            } else {
                "http://localhost:1234/v1"
            };
            let url = prompt_line(&format!("Base URL [{default_url}]: "));
            let url = if url.is_empty() {
                default_url.to_string()
            } else {
                url
            };
            let key = if provider == "ollama" {
                "ollama_base_url"
            } else {
                "lm_studio_base_url"
            };
            table.insert(key.into(), url.into());
        }
        _ => {
            let key = prompt_line("API key (leave blank to use environment variable): ");
            if !key.is_empty() {
                table.insert(format!("{provider}_api_key"), key.into());
            }
        }
    }

    let model = prompt_line(&format!("Model name [{def_model}]: "));
    let model = if model.is_empty() {
        def_model.to_string()
    } else {
        model
    };
    let model_key = match provider {
        "lmstudio" => "lm_studio_model".to_string(),
        other => format!("{other}_model"),
    };
    table.insert(model_key, model.into());

    match save_config_table(path, &table) {
        Ok(()) => {
            println!("{}", format!("Generated {}", path.display()).green().bold());
            println!(
                "{}",
                "Restart Rune or use /provider to load the new configuration.".cyan()
            );
        }
        Err(e) => eprintln!("{}", format!("Failed to write rune.toml: {e}").red()),
    }
}

struct RuneConfigDefaults;
impl RuneConfigDefaults {
    fn model(&self, provider: &str) -> &'static str {
        match provider {
            "openai" => "gpt-5.6-luna",
            "groq" => "openai/gpt-oss-120b",
            "anthropic" => "claude-3-5-sonnet",
            "ollama" => "llama3",
            "lmstudio" => "local-model",
            "openrouter" => "openai/gpt-4o-mini",
            _ => "gemini-3.5-flash-lite",
        }
    }
}

// ───────────────────────── Static help text ─────────────────────────

const TOOL_LIST: &[(&str, &str)] = &[
    ("list_files", "List files and directories in a given path"),
    ("read_file", "Read a file's text, optionally a line range"),
    (
        "write_file",
        "Write or overwrite a file (requires confirmation)",
    ),
    (
        "patch_file",
        "Surgical search-and-replace patch (requires confirmation)",
    ),
    ("search_code", "Instant BM25 code search via cix binary"),
    ("search_symbol", "List the symbols of a file via cix"),
    (
        "execute_commands",
        "Run a single shell command (requires confirmation)",
    ),
    (
        "execute_batch",
        "Run sequential shell commands (requires confirmation)",
    ),
    ("git_status", "Check the current git status"),
    (
        "git_diff",
        "Show working-tree changes, optionally for one path",
    ),
    (
        "git_commit",
        "Stage all changes and commit (requires confirmation)",
    ),
    (
        "undo_git_checkpoint",
        "Undo the last file mutation via git stash checkpoint",
    ),
    (
        "github_read_issue",
        "Read GitHub issue details & comments (--github)",
    ),
    (
        "github_read_pr_diff",
        "Fetch a GitHub PR diff for review (--github)",
    ),
    (
        "github_create_issue",
        "Create a GitHub issue (confirmation) (--github)",
    ),
    (
        "github_create_comment",
        "Comment on a GitHub issue or PR (confirmation) (--github)",
    ),
    (
        "github_create_pull_request",
        "Create a GitHub pull request (confirmation) (--github)",
    ),
    (
        "mysql_list_tables",
        "List tables in the MySQL database (--mysql)",
    ),
    (
        "mysql_describe_table",
        "Describe a MySQL table's columns (--mysql)",
    ),
    (
        "mysql_execute_query",
        "Execute SQL against the MySQL database (--mysql)",
    ),
    (
        "docker_list_containers",
        "List Docker containers (--docker)",
    ),
    ("docker_container_logs", "Fetch container logs (--docker)"),
    (
        "docker_start_container",
        "Start a container (confirmation) (--docker)",
    ),
    (
        "docker_stop_container",
        "Stop a container (confirmation) (--docker)",
    ),
    ("docker_list_images", "List local Docker images (--docker)"),
    (
        "docker_inspect_container",
        "Inspect container config and state (--docker)",
    ),
    (
        "godot_inspect_scene",
        "Inspect the active Godot scene (--godot)",
    ),
    (
        "godot_inspect_node_properties",
        "Inspect Godot node properties (--godot)",
    ),
    (
        "godot_create_node",
        "Create a Godot node (confirmation) (--godot)",
    ),
];

const HELP_LIST: &[(&str, &str)] = &[
    ("/help", "Show this help message"),
    ("/tools", "List available tools the agent can use"),
    ("/context", "Show orchestrator info"),
    ("/files", "Print the repository file tree"),
    ("/auto [on|off]", "Toggle or set auto-approve mode"),
    ("/plan [task]", "Enable planning mode (no mutating tools)"),
    ("/execute", "Enable execution mode"),
    (
        "/provider [name] [model]",
        "Switch or view provider (gemini|openai|groq|openrouter|anthropic|ollama|lmstudio)",
    ),
    ("/model [name]", "View or switch model"),
    (
        "/render [file]",
        "Render rune-notes into an HTML knowledge graph",
    ),
    ("/init", "Generate rune.toml interactively"),
    (
        "/config",
        "Edit rune.toml interactively (preserves other settings)",
    ),
    (
        "/clear or /reset",
        "Reset the conversation (rebuilds the orchestrator)",
    ),
    ("/undo", "Undo the last file mutation"),
    ("/automations", "List configured automations"),
    (
        "/automation ...",
        "Run, approve, revoke, or schedule an automation",
    ),
    ("exit or quit", "Exit the application"),
];

// ───────────────────────── main ─────────────────────────

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let cli_args = env::args().skip(1).collect::<Vec<_>>();
    if let Some(index) = cli_args.iter().position(|arg| arg == "--workspace") {
        let workspace = cli_args.get(index + 1).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "--workspace requires a path.",
            )
        })?;
        env::set_current_dir(workspace)?;
    }
    let workspace_root = env::current_dir().expect("Failed to get current directory");

    let config = RuneConfig::load();

    // One-shot automation run (used by OS schedulers).
    if let Some(index) = cli_args.iter().position(|arg| arg == "--automation-run") {
        let name = cli_args.get(index + 1).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "--automation-run requires an automation name.",
            )
        })?;
        let automation = config
            .automations
            .iter()
            .find(|automation| automation.name == *name)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("No automation named '{name}' is configured."),
                )
            })?;
        if !automation.enabled {
            return Err(std::io::Error::other(format!(
                "Automation '{name}' is disabled in rune.toml."
            ))
            .into());
        }
        let result = automation
            .run(
                &workspace_root,
                &config.python_interpreter,
                &config.python_args,
                config.automation_timeout_seconds,
                config.automation_max_output_bytes,
            )
            .await
            .map_err(std::io::Error::other)?;
        if !result.output.is_empty() {
            println!("{}", result.output);
        }
        if result.truncated {
            eprintln!("Automation output was truncated by Rune.");
        }
        if !result.success {
            return Err(std::io::Error::other(format!(
                "Automation '{}' exited unsuccessfully.",
                result.name
            ))
            .into());
        }
        return Ok(());
    }

    // ── Provider ──
    let Some(provider_name) = resolve_provider_name(&config) else {
        eprintln!(
            "{}",
            "No LLM provider configured. Set an API key (Gemini, OpenAI, Groq, OpenRouter, Anthropic) \
             in rune.toml or the environment, or choose ollama/lmstudio with `provider = \"...\"`. \
             You can also run /init after setting one."
                .red()
        );
        std::process::exit(1);
    };
    let mut active_model = default_model(&config, &provider_name);
    let mut current_provider: Arc<dyn LLMProvider> =
        build_provider(&config, &provider_name, &active_model, true)
            .expect("resolved provider name is always valid");
    let mut model_override: Option<String> = None;

    // ── Orchestrator ──
    let args: Vec<String> = env::args().collect();
    let multi_agent_mode = env::var("RUNE_MULTI_AGENT").unwrap_or_else(|_| "false".to_string())
        == "true"
        || args.iter().any(|arg| arg == "--multi-agent");

    let mysql_url = config
        .mysql_url
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("MYSQL_URL").ok().filter(|s| !s.is_empty()));
    let flags = ToolFlags {
        unity_lite: args.iter().any(|a| a == "--unity-lite"),
        unity: args.iter().any(|a| a == "--unity"),
        godot: args.iter().any(|a| a == "--godot"),
        web: args.iter().any(|a| a == "--web"),
        github: args.iter().any(|a| a == "--github") || env::var("GITHUB_TOKEN").is_ok(),
        mysql: args.iter().any(|a| a == "--mysql") || mysql_url.is_some(),
        docker: args.iter().any(|a| a == "--docker"),
        mysql_url,
    };

    let mut orchestrator = build_orchestrator(
        &current_provider,
        &workspace_root,
        &config,
        multi_agent_mode,
        &active_model,
        &flags,
        true,
    );

    if multi_agent_mode {
        println!(
            "{}",
            format!(
                "Multi-agent mode ENABLED ({} agents: Architect [{}] -> Coder [{}]).",
                orchestrator.agent_count(),
                config.architect_model.as_deref().unwrap_or(&active_model),
                config.coder_model.as_deref().unwrap_or(&active_model)
            )
            .cyan()
            .bold()
        );
    }

    // ── Automations ──
    let mut local_automation_schedulers = Vec::new();
    for automation in config.automations.iter().filter(|automation| {
        automation.enabled
            && automation.trigger == rune_code::automation::AutomationTrigger::Startup
    }) {
        match automation.is_approved(&workspace_root) {
            Ok(true) => {
                println!(
                    "{}",
                    format!("Running startup automation '{}'...", automation.name).cyan()
                );
                match automation
                    .run(
                        &workspace_root,
                        &config.python_interpreter,
                        &config.python_args,
                        config.automation_timeout_seconds,
                        config.automation_max_output_bytes,
                    )
                    .await
                {
                    Ok(result) => {
                        if result.success {
                            println!(
                                "{}",
                                format!("Automation '{}' completed.", result.name).green()
                            );
                            if !result.output.is_empty() {
                                println!("{}", result.output);
                            }
                            if result.truncated {
                                println!("{}", "Automation output was truncated by Rune.".yellow());
                            }
                        } else {
                            eprintln!(
                                "{}",
                                format!(
                                    "Automation '{}' exited unsuccessfully:\n{}",
                                    result.name, result.output
                                )
                                .red()
                            );
                        }
                    }
                    Err(error) => eprintln!("{}", format!("Automation failed: {error}").red()),
                }
            }
            Ok(false) => println!(
                "{}",
                format!(
                    "Skipping startup automation '{}': script is not approved or changed. Review it, then use '/automation approve {}'.",
                    automation.name, automation.name
                )
                .yellow()
            ),
            Err(error) => eprintln!(
                "{}",
                format!("Could not validate startup automation: {error}").red()
            ),
        }
    }

    macro_rules! is_scheduled_trigger {
        ($automation:expr) => {
            matches!(
                $automation.trigger,
                rune_code::automation::AutomationTrigger::Interval
                    | rune_code::automation::AutomationTrigger::Scheduled
            )
        };
    }

    for automation in config
        .automations
        .iter()
        .filter(|automation| automation.enabled && is_scheduled_trigger!(automation))
    {
        match automation.validate() {
            Ok(()) => match automation.is_approved(&workspace_root) {
                Ok(true) => {
                    if automation.os_schedule_is_installed(&workspace_root) {
                        println!(
                            "{}",
                            format!(
                                "Automation '{}' is managed by Windows Task Scheduler while Rune is closed.",
                                automation.name
                            )
                            .cyan()
                        );
                        continue;
                    }
                    println!(
                        "{}",
                        format!(
                            "Automation '{}' scheduled: {} (while Rune is running).",
                            automation.name,
                            automation.trigger_description()
                        )
                        .cyan()
                    );
                    let handle = automation.clone().spawn_scheduler(
                        workspace_root.clone(),
                        config.python_interpreter.clone(),
                        config.python_args.clone(),
                        config.automation_timeout_seconds,
                        config.automation_max_output_bytes,
                    );
                    local_automation_schedulers.push((automation.name.clone(), handle));
                }
                Ok(false) => println!(
                    "{}",
                    format!(
                        "Not scheduling '{}': script is not approved or changed. Review it, then use '/automation approve {}'.",
                        automation.name, automation.name
                    )
                    .yellow()
                ),
                Err(error) => eprintln!(
                    "{}",
                    format!("Could not validate scheduled automation: {error}").red()
                ),
            },
            Err(error) => eprintln!(
                "{}",
                format!("Invalid scheduled automation: {error}").red()
            ),
        }
    }

    // ── REPL setup ──
    let mut auto_approve = false;
    let mut plan_mode = false;
    let mut pending_automation_context: Option<String> = None;
    let mut rl = Editor::new()?;
    rl.set_helper(Some(RuneCodeHelper {
        hinter: HistoryHinter::new(),
        tool_executor: rune_code::tools::ToolExecutor::new(workspace_root.clone())
            .with_excluded_read_paths(config.excluded_read_paths.clone()),
    }));
    let history_file = env::temp_dir().join(".rune_history");
    let _ = rl.load_history(&history_file);

    let ascii_art = r#"
         .  :  *  .
       ╔══════════╗
       ║  ██║     ║
       ║  ██║██╗  ║
       ║  ██║ ╚██╗║
       ║  ██║██╗  ║
       ║  ██║ ╚██╗║
       ║  ██║  ╚═╝║
       ║  ██║     ║
       ╚══════════╝
         '  :  *  '
"#;
    println!("{}", ascii_art.cyan().bold());
    println!(
        "{}",
        "Type your prompt, or use /help for available commands.".bright_black()
    );
    println!(
        "{}",
        "Type 'exit' or 'quit' to end session.\n".bright_black()
    );

    loop {
        let readline = rl.readline("> ");
        match readline {
            Ok(line) => {
                let prompt = line.trim();

                if prompt.is_empty() {
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/automations") {
                    if config.automations.is_empty() {
                        println!("{}", "No automations configured in rune.toml.".yellow());
                    } else {
                        for automation in &config.automations {
                            let approval = match automation.is_approved(&workspace_root) {
                                Ok(true) => "approved",
                                Ok(false) => "not approved / script changed",
                                Err(_) => "invalid or unavailable",
                            };
                            let schedule_status = if is_scheduled_trigger!(automation) {
                                if automation.os_schedule_is_installed(&workspace_root) {
                                    "OS schedule installed"
                                } else {
                                    "in-process only"
                                }
                            } else {
                                "no OS schedule"
                            };
                            println!(
                                "{}  [{}; {}; {}; {}]",
                                automation.name,
                                if automation.enabled {
                                    "enabled"
                                } else {
                                    "disabled"
                                },
                                automation.trigger_description(),
                                approval,
                                schedule_status
                            );
                        }
                    }
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/automation") || prompt.starts_with("/automation ")
                {
                    let rest = prompt.strip_prefix("/automation").unwrap_or("").trim();
                    let mut parts = rest.split_whitespace();
                    let action = parts.next().unwrap_or("");
                    let name = parts.next().unwrap_or("");
                    let include_context = parts.any(|part| part == "--context");
                    let automation = config
                        .automations
                        .iter()
                        .find(|automation| automation.name == name);
                    match (action, name.is_empty(), automation) {
                        ("approve", false, Some(automation)) => {
                            println!(
                                "{}",
                                format!(
                                    "Review {} before approval. Approved scripts run with your user permissions.",
                                    automation.script
                                )
                                .yellow()
                            );
                            match automation.approve(&workspace_root) {
                                Ok(()) => println!(
                                    "{}",
                                    format!("Approved automation '{}'.", automation.name).green()
                                ),
                                Err(error) => {
                                    eprintln!("{}", format!("Approval failed: {error}").red())
                                }
                            }
                        }
                        ("revoke", false, Some(automation)) => {
                            match automation.revoke(&workspace_root) {
                                Ok(()) => println!(
                                    "{}",
                                    format!("Revoked automation '{}'.", automation.name).yellow()
                                ),
                                Err(error) => {
                                    eprintln!("{}", format!("Revocation failed: {error}").red())
                                }
                            }
                        }
                        ("install-schedule", false, Some(automation)) => match env::current_exe() {
                            Ok(executable) => match automation
                                .install_os_schedule(&workspace_root, &executable)
                                .await
                            {
                                Ok(()) => {
                                    if let Some(index) = local_automation_schedulers
                                        .iter()
                                        .position(|(name, _)| name == &automation.name)
                                    {
                                        local_automation_schedulers.remove(index).1.abort();
                                    }
                                    println!(
                                        "{}",
                                        format!(
                                            "Installed Windows Task Scheduler task for '{}'. It will run while Rune is closed when your Windows account is logged on.",
                                            automation.name
                                        )
                                        .green()
                                    );
                                }
                                Err(error) => eprintln!(
                                    "{}",
                                    format!("Could not install OS schedule: {error}").red()
                                ),
                            },
                            Err(error) => eprintln!(
                                "{}",
                                format!("Could not locate Rune executable: {error}").red()
                            ),
                        },
                        ("uninstall-schedule", false, Some(automation)) => {
                            match automation.uninstall_os_schedule(&workspace_root).await {
                                Ok(()) => {
                                    println!(
                                        "{}",
                                        format!("Removed OS schedule for '{}'.", automation.name)
                                            .yellow()
                                    );
                                    if automation.enabled && is_scheduled_trigger!(automation) {
                                        match automation.is_approved(&workspace_root) {
                                            Ok(true) => {
                                                let handle = automation.clone().spawn_scheduler(
                                                    workspace_root.clone(),
                                                    config.python_interpreter.clone(),
                                                    config.python_args.clone(),
                                                    config.automation_timeout_seconds,
                                                    config.automation_max_output_bytes,
                                                );
                                                local_automation_schedulers
                                                    .push((automation.name.clone(), handle));
                                            }
                                            Ok(false) => {}
                                            Err(error) => eprintln!(
                                                "{}",
                                                format!(
                                                    "Removed OS schedule, but could not restart in-process scheduling: {error}"
                                                )
                                                .red()
                                            ),
                                        }
                                    }
                                }
                                Err(error) => eprintln!(
                                    "{}",
                                    format!("Could not remove OS schedule: {error}").red()
                                ),
                            }
                        }
                        ("run", false, Some(automation)) if automation.enabled => {
                            match automation
                                .run(
                                    &workspace_root,
                                    &config.python_interpreter,
                                    &config.python_args,
                                    config.automation_timeout_seconds,
                                    config.automation_max_output_bytes,
                                )
                                .await
                            {
                                Ok(result) => {
                                    if result.success {
                                        println!(
                                            "{}",
                                            format!("Automation '{}' completed.", result.name)
                                                .green()
                                        );
                                        if !result.output.is_empty() {
                                            println!("{}", result.output);
                                        }
                                        if result.truncated {
                                            println!(
                                                "{}",
                                                "Automation output was truncated by Rune.".yellow()
                                            );
                                        }
                                        if include_context {
                                            pending_automation_context =
                                                rune_code::automation::automation_context(&[
                                                    result,
                                                ]);
                                            if pending_automation_context.is_some() {
                                                println!(
                                                    "{}",
                                                    "Output will be included in the next agent request only."
                                                        .yellow()
                                                );
                                            } else {
                                                println!(
                                                    "{}",
                                                    "This automation produced no context output."
                                                        .yellow()
                                                );
                                            }
                                        }
                                    } else {
                                        eprintln!(
                                            "{}",
                                            format!(
                                                "Automation '{}' exited unsuccessfully:\n{}",
                                                result.name, result.output
                                            )
                                            .red()
                                        );
                                    }
                                }
                                Err(error) => {
                                    eprintln!("{}", format!("Automation failed: {error}").red())
                                }
                            }
                        }
                        ("run", false, Some(_)) => println!(
                            "{}",
                            format!("Automation '{name}' is disabled in rune.toml.").yellow()
                        ),
                        (_, _, None) if !name.is_empty() => println!(
                            "{}",
                            format!("No automation named '{name}' is configured.").red()
                        ),
                        _ => println!(
                            "Usage: /automation run <name> [--context] | approve|revoke <name> | install-schedule|uninstall-schedule <name> | /automations"
                        ),
                    }
                    continue;
                }

                if prompt.eq_ignore_ascii_case("exit") || prompt.eq_ignore_ascii_case("quit") {
                    println!("{}", "exiting.".yellow());
                    break;
                }

                if prompt.eq_ignore_ascii_case("/clear") || prompt.eq_ignore_ascii_case("/reset") {
                    orchestrator = build_orchestrator(
                        &current_provider,
                        &workspace_root,
                        &config,
                        multi_agent_mode,
                        &active_model,
                        &flags,
                        false,
                    );
                    if model_override.is_some() {
                        orchestrator.set_provider_all(
                            Arc::clone(&current_provider),
                            model_override.clone(),
                        );
                    }
                    pending_automation_context = None;
                    println!("{}", "Conversation history cleared.".green());
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/undo") {
                    let executor = rune_code::tools::ToolExecutor::new(workspace_root.clone());
                    match executor.undo_git_checkpoint().await {
                        Ok(msg) => println!("{}", msg.green()),
                        Err(e) => eprintln!("{}", format!("Failed to undo: {e}").red()),
                    }
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/context") || prompt.eq_ignore_ascii_case("/tokens")
                {
                    println!(
                        "{}",
                        format!(
                            "Multi-agent mode: {} agent(s). Models: {}",
                            orchestrator.agent_count(),
                            orchestrator.get_active_models_summary()
                        )
                        .cyan()
                    );
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/files") || prompt.eq_ignore_ascii_case("/tree") {
                    let agent = rune_code::api::Agent::with_provider_and_read_exclusions(
                        Arc::clone(&current_provider),
                        active_model.clone(),
                        workspace_root.clone(),
                        config.excluded_read_paths.clone(),
                    );
                    let map = agent.build_project_map(&workspace_root, "");
                    println!("{}", "=== Repository File Tree ===".cyan().bold());
                    println!("{}", map);
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/plan") || prompt.starts_with("/plan ") {
                    plan_mode = true;
                    auto_approve = false;
                    println!("{}", "Plan mode ENABLED. Rune will propose a detailed execution plan without executing mutating tools.".cyan().bold());
                    let instruction = prompt.strip_prefix("/plan").unwrap_or("").trim();
                    if !instruction.is_empty() {
                        let plan_prompt = format!(
                            "[PLANNING MODE REQUEST] Please formulate a comprehensive, step-by-step execution plan to accomplish the following task without executing mutating tools:\n\n{instruction}"
                        );
                        orchestrator.run_workflow(&plan_prompt, false, true).await;
                        println!();
                    }
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/execute") {
                    plan_mode = false;
                    println!("{}", "Execute mode ENABLED. Rune is now ready to execute tools and carry out tasks.".green().bold());
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/auto") || prompt.starts_with("/auto ") {
                    let parts: Vec<&str> = prompt.split_whitespace().collect();
                    if parts.len() > 1 {
                        match parts[1].to_lowercase().as_str() {
                            "on" | "true" | "1" => {
                                auto_approve = true;
                                println!("{}", "Auto-approve mode ENABLED.".green());
                            }
                            "off" | "false" | "0" => {
                                auto_approve = false;
                                println!("{}", "Auto-approve mode DISABLED.".yellow());
                            }
                            _ => println!("Usage: /auto [on|off]"),
                        }
                    } else {
                        auto_approve = !auto_approve;
                        println!(
                            "Auto-approve mode is now: {}",
                            if auto_approve {
                                "ENABLED".green()
                            } else {
                                "DISABLED".yellow()
                            }
                        );
                    }
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/model") || prompt.starts_with("/model ") {
                    let parts: Vec<&str> = prompt.split_whitespace().collect();
                    if parts.len() > 1 {
                        let new_model = parts[1].to_string();
                        orchestrator.set_model_all(new_model.clone());
                        model_override = Some(new_model.clone());
                        println!(
                            "{}",
                            format!("Active model updated to: {new_model}").green()
                        );
                    } else {
                        println!(
                            "{}",
                            format!(
                                "Current active model(s): {}",
                                orchestrator.get_active_models_summary()
                            )
                            .cyan()
                        );
                    }
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/provider") || prompt.starts_with("/provider ") {
                    let parts: Vec<&str> = prompt.split_whitespace().collect();
                    if parts.len() > 1 {
                        let name = parts[1].to_lowercase();
                        if !PROVIDERS.contains(&name.as_str()) {
                            println!(
                                "{}",
                                format!(
                                    "Unknown provider '{}'. Supported: {}",
                                    parts[1],
                                    PROVIDERS.join(", ")
                                )
                                .red()
                            );
                            continue;
                        }
                        let needs_key = !matches!(name.as_str(), "ollama" | "lmstudio");
                        if needs_key && api_key(&config, &name).is_empty() {
                            println!(
                                "{}",
                                format!(
                                    "No API key found for '{name}' (rune.toml or environment)."
                                )
                                .red()
                            );
                            continue;
                        }
                        let model = parts
                            .get(2)
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| default_model(&config, &name));
                        let Some(new_provider) = build_provider(&config, &name, &model, true)
                        else {
                            continue;
                        };

                        // Always set the model together with the provider so the old
                        // provider's model name is never sent to the new API.
                        orchestrator
                            .set_provider_all(Arc::clone(&new_provider), Some(model.clone()));
                        current_provider = new_provider;
                        active_model = model.clone();
                        model_override = Some(model);
                        println!(
                            "{}",
                            format!(
                                "Switched provider to '{}' (active models: {})",
                                name,
                                orchestrator.get_active_models_summary()
                            )
                            .green()
                        );
                    } else {
                        println!(
                            "{}",
                            format!(
                                "Current provider / model(s): {}",
                                orchestrator.get_active_models_summary()
                            )
                            .cyan()
                        );
                        println!(
                            "{}",
                            format!("Usage: /provider [{}] [model]", PROVIDERS.join("|"))
                                .bright_black()
                        );
                    }
                    continue;
                }

                if prompt.starts_with("/save") || prompt.starts_with("/load") {
                    println!(
                        "{}",
                        "/save and /load are not wired to the multi-agent orchestrator yet."
                            .yellow()
                    );
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/tools") {
                    println!("{}", "AVAILABLE TOOLS:".cyan().bold());
                    for (name, desc) in TOOL_LIST {
                        println!("  - {} : {}", format!("{name:<30}").green(), desc);
                    }
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/config") {
                    run_config_wizard();
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/init") {
                    run_init_wizard();
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/render") || prompt.starts_with("/render ") {
                    use rune_code::tools::AgentTool;
                    let parts: Vec<&str> = prompt.split_whitespace().collect();
                    let output_path = parts.get(1).copied().unwrap_or("rune_notes.html");
                    let tool = rune_code::notes_tools::RenderRuneNotesTool;
                    let result: String = tool
                        .execute(serde_json::json!({ "output_path": output_path }))
                        .await;
                    println!("{}", result.green());
                    continue;
                }

                if prompt.eq_ignore_ascii_case("/help") {
                    println!("{}", "AVAILABLE COMMANDS:".cyan().bold());
                    for (cmd, desc) in HELP_LIST {
                        println!("  - {} : {}", format!("{cmd:<26}").green(), desc);
                    }
                    continue;
                }

                let _ = rl.add_history_entry(prompt);

                let automation_context = pending_automation_context.take();
                orchestrator
                    .run_workflow_with_context(
                        prompt,
                        auto_approve,
                        plan_mode,
                        automation_context.as_deref(),
                    )
                    .await;
                println!();
            }
            Err(ReadlineError::Interrupted) => {
                println!("{}", "^C".yellow());
                break;
            }
            Err(ReadlineError::Eof) => {
                println!("{}", "EOF".yellow());
                break;
            }
            Err(err) => {
                eprintln!("{}", format!("Error reading input: {err}").red());
                break;
            }
        }
    }

    let _ = rl.save_history(&history_file);
    Ok(())
}
