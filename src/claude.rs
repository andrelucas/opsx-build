use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    fs::{self, File},
    io::{BufRead, BufReader, Seek, SeekFrom},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::Value;
mod stage_submission;
pub(crate) use stage_submission::StageSubmission;
#[cfg(test)]
use uuid::Uuid;

use crate::{
    backend::{
        AgentBackend, MAX_INCOMPLETE_STAGE_RECOVERIES, MissingTerminalResult, SessionId,
        SessionMode, StageProtocol, StageResult, StageSignal, parse_status_value,
    },
    cli::{AgentConnection, BackendKind, Cli, ConnectionEnvironmentValue},
    model_confusions::prompt_guidance as model_confusion_guidance,
    process::{
        CommandSpec, PauseRequested, ProcessOutput, ProcessRunner, WorkerEscalationRequested,
        diagnostic_text, stream_user_message,
    },
    stream::{StreamFilter, context_report_items, filter_line},
    ui::Ui,
    usage::{Attempt, Identity},
};

const AUTO_COMPACT_ENV: &str = "CLAUDE_CODE_AUTO_COMPACT_WINDOW";
const AUTO_COMPACT_PERCENT_ENV: &str = "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE";
const MAX_CONTEXT_TOKENS_ENV: &str = "CLAUDE_CODE_MAX_CONTEXT_TOKENS";
const MAX_OUTPUT_TOKENS_ENV: &str = "CLAUDE_CODE_MAX_OUTPUT_TOKENS";
const CLAUDE_CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";
pub(crate) const DISABLE_SANDBOX_SETTINGS: &str = r#"{"sandbox":{"enabled":false}}"#;
const DEFAULT_MAX_PROVIDER_RETRIES: u32 = 10;
const PROVIDER_RETRY_BASE_DELAY: Duration = Duration::from_secs(5);
const PROVIDER_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
pub const CONNECTION_TEST_MARKER: &str = "OPSX_CONNECTION_OK";
const CONNECTION_TOOL_MARKER: &str = "OPSX_TOOL_ROUNDTRIP_OK";
const CLAUDE_CONNECTION_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
];

#[derive(Debug)]
struct ClaudeApiError {
    message: String,
    secondary_diagnostic: Option<String>,
    transient: bool,
}

impl ClaudeApiError {
    fn new(message: String) -> Self {
        let transient = api_error_is_transient(&message);
        Self {
            message,
            secondary_diagnostic: None,
            transient,
        }
    }

    fn with_secondary_diagnostic(message: String, diagnostic: String) -> Self {
        let mut error = Self::new(message);
        error.secondary_diagnostic = Some(diagnostic);
        error
    }
}

impl fmt::Display for ClaudeApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.secondary_diagnostic.is_some() {
            formatter.write_str("Claude stage failed: ")?;
        }
        write!(formatter, "Claude API error: {}", self.message)?;
        if let Some(diagnostic) = &self.secondary_diagnostic {
            write!(formatter, "\nSecondary Claude CLI diagnostic: {diagnostic}")?;
        }
        Ok(())
    }
}

impl Error for ClaudeApiError {}

#[derive(Debug)]
struct TranscriptCursor {
    config_dir: Option<PathBuf>,
    session_id: SessionId,
    offsets: BTreeMap<PathBuf, u64>,
}

impl TranscriptCursor {
    fn capture(repo: &Path, launcher: &ClaudeLauncher, session_id: &SessionId) -> Self {
        let config_dir = claude_config_dir(repo, launcher);
        let offsets = config_dir
            .as_deref()
            .map(|directory| {
                transcript_paths(directory, session_id)
                    .into_iter()
                    .filter_map(|path| {
                        fs::metadata(&path)
                            .ok()
                            .map(|metadata| (path, metadata.len()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            config_dir,
            session_id: session_id.clone(),
            offsets,
        }
    }

    fn latest_api_error(&self) -> Option<String> {
        let directory = self.config_dir.as_deref()?;
        transcript_paths(directory, &self.session_id)
            .into_iter()
            .filter_map(|path| self.latest_api_error_in(&path))
            .next_back()
    }

    fn latest_api_error_in(&self, path: &Path) -> Option<String> {
        let mut file = File::open(path).ok()?;
        let length = file.metadata().ok()?.len();
        let offset = self.offsets.get(path).copied().unwrap_or(0);
        file.seek(SeekFrom::Start(if offset <= length { offset } else { 0 }))
            .ok()?;
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
            .filter(|event| {
                event
                    .get("isApiErrorMessage")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
            .filter_map(|event| event_api_error(&event))
            .last()
    }
}

fn claude_config_dir(repo: &Path, launcher: &ClaudeLauncher) -> Option<PathBuf> {
    let configured = launcher
        .environment
        .iter()
        .rev()
        .find(|variable| variable.name == CLAUDE_CONFIG_DIR_ENV)
        .map(|variable| variable.value.clone())
        .or_else(|| {
            (!launcher
                .unset_environment
                .iter()
                .any(|name| name == CLAUDE_CONFIG_DIR_ENV))
            .then(|| std::env::var(CLAUDE_CONFIG_DIR_ENV).ok())
            .flatten()
        });
    let path = configured
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))?;
    Some(if path.is_absolute() {
        path
    } else {
        repo.join(path)
    })
}

fn transcript_paths(config_dir: &Path, session_id: &SessionId) -> Vec<PathBuf> {
    let filename = format!("{session_id}.jsonl");
    fs::read_dir(config_dir.join("projects"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(&filename))
        .filter(|path| path.is_file())
        .collect()
}

pub use crate::backend::{is_missing_terminal_result, parse_terminal_signal as parse_signal};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherEnvironment {
    pub name: String,
    pub value: String,
    pub redacted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeLauncher {
    pub connection_name: Option<String>,
    pub environment_name: Option<String>,
    pub program: String,
    pub prefix_args: Vec<String>,
    pub model: Option<String>,
    pub context_window: Option<u64>,
    pub auto_compact_window: Option<u64>,
    pub auto_compact_percent: Option<u8>,
    pub max_output_tokens: Option<u64>,
    pub environment: Vec<LauncherEnvironment>,
    pub unset_environment: Vec<String>,
}

impl ClaudeLauncher {
    pub fn reserve_final_commands(&mut self, commands: &[String]) {
        // Claude parses Bash permissions as patterns. Only pass literal commands
        // we can represent exactly, so a final gate never denies a focused sibling.
        let rules: Vec<_> = commands
            .iter()
            .map(|command| command.trim())
            .filter(|command| {
                !command.is_empty()
                    && command
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" /._-+=@".contains(&b))
            })
            .map(|command| format!("Bash({command})"))
            .collect();
        if rules.is_empty() {
            return;
        }
        if let Some(i) = self.prefix_args.iter().rposition(|arg| {
            matches!(
                arg.split('=').next(),
                Some("--disallowedTools" | "--disallowed-tools")
            )
        }) {
            if let Some((option, existing)) = self.prefix_args[i].clone().split_once('=') {
                self.prefix_args
                    .splice(i..=i, [option.to_owned(), existing.to_owned()]);
            }
            self.prefix_args.splice(i + 1..i + 1, rules);
        } else {
            self.prefix_args.push("--disallowedTools".to_owned());
            self.prefix_args.extend(rules);
        }
    }

    pub fn parse(
        command: &str,
        model: Option<String>,
        context_window: Option<u64>,
        auto_compact_window: Option<u64>,
        auto_compact_percent: Option<u8>,
        max_output_tokens: Option<u64>,
    ) -> Result<Self> {
        let mut words = split_command(command)?;
        if words.is_empty() {
            bail!("--claude-command cannot be empty");
        }
        Ok(Self {
            connection_name: None,
            environment_name: None,
            program: words.remove(0),
            prefix_args: words,
            model,
            context_window,
            auto_compact_window,
            auto_compact_percent,
            max_output_tokens,
            environment: Vec::new(),
            unset_environment: Vec::new(),
        })
    }

    pub fn from_connection(connection: &AgentConnection) -> Result<Self> {
        if connection.backend != BackendKind::Claude {
            bail!(
                "connection profile `{}` selects {} rather than the Claude backend",
                connection.name.as_deref().unwrap_or("unnamed"),
                connection.backend
            );
        }
        let mut launcher = Self::parse(
            &connection.command,
            connection.model.clone(),
            connection.context_window,
            connection.auto_compact_window,
            connection.auto_compact_percent,
            connection.max_output_tokens,
        )?;
        launcher.connection_name = connection.name.clone();
        launcher.environment_name = connection.environment_name.clone();
        if connection.isolate {
            launcher
                .unset_environment
                .extend(CLAUDE_CONNECTION_ENV.iter().map(|name| (*name).to_owned()));
        }
        for name in &connection.unset_env {
            validate_environment_name(name)?;
            if !launcher.unset_environment.contains(name) {
                launcher.unset_environment.push(name.clone());
            }
        }
        for (name, configured) in &connection.env {
            validate_environment_name(name)?;
            let (value, redacted) = match configured {
                ConnectionEnvironmentValue::Literal(value) => {
                    (value.clone(), environment_name_is_sensitive(name))
                }
                ConnectionEnvironmentValue::FromEnvironment(reference) => {
                    validate_environment_name(&reference.from_env)?;
                    let value = std::env::var(&reference.from_env).with_context(|| {
                        format!(
                            "Claude connection profile `{}` requires environment variable `{}` for `{name}`",
                            connection.name.as_deref().unwrap_or("unnamed"),
                            reference.from_env
                        )
                    })?;
                    if reference.from_env != name.as_str()
                        && !launcher.unset_environment.contains(&reference.from_env)
                    {
                        launcher.unset_environment.push(reference.from_env.clone());
                    }
                    (value, true)
                }
            };
            launcher.environment.push(LauncherEnvironment {
                name: name.clone(),
                value,
                redacted,
            });
        }
        Ok(launcher)
    }
}

fn validate_environment_name(name: &str) -> Result<()> {
    let mut characters = name.chars();
    let valid_start = characters
        .next()
        .is_some_and(|character| character == '_' || character.is_ascii_alphabetic());
    if !valid_start
        || !characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
    {
        bail!("invalid environment variable name `{name}` in Claude connection profile");
    }
    Ok(())
}

fn environment_name_is_sensitive(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["TOKEN", "KEY", "SECRET", "PASSWORD"]
        .iter()
        .any(|marker| name.contains(marker))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCommands {
    pub explore: String,
    pub propose: String,
    pub apply: String,
    pub verify: String,
    pub archive: String,
}

impl SkillCommands {
    pub fn discover(repo: &Path, cli: &Cli) -> Result<Self> {
        Self::discover_for(repo, cli, cli.worker_connection.backend)
    }

    pub(crate) fn discover_for(repo: &Path, cli: &Cli, backend: BackendKind) -> Result<Self> {
        let global_skills = match backend {
            BackendKind::Claude => {
                let connection = if cli.worker_connection.backend == BackendKind::Claude {
                    &cli.worker_connection
                } else {
                    &cli.frontier_connection
                };
                ClaudeLauncher::from_connection(connection)
                    .ok()
                    .and_then(|launcher| claude_config_dir(repo, &launcher))
                    .map(|directory| directory.join("skills"))
            }
            BackendKind::Codex | BackendKind::OpenCode => crate::skills::global_agents_skills(),
        };
        Ok(Self {
            explore: resolve_bundled_command(cli.explore_command.as_deref(), "explore-unattended"),
            propose: resolve_bundled_command(cli.propose_command.as_deref(), "propose-unattended"),
            apply: resolve_command(
                repo,
                cli.apply_command.as_deref(),
                &[
                    SkillCandidate::native_skill("openspec-apply-change", backend),
                    SkillCandidate::skill("openspec-apply-change"),
                    SkillCandidate::opencode_skill("openspec-apply-change"),
                    SkillCandidate::command("opsx/apply.md", "opsx:apply"),
                    SkillCandidate::command("opsx/apply", "opsx:apply"),
                    SkillCandidate::opencode_command("opsx-apply.md", "opsx-apply"),
                ],
                "apply",
                global_skills.as_deref(),
            )?,
            verify: resolve_command(
                repo,
                cli.verify_command.as_deref(),
                &[
                    SkillCandidate::native_skill("openspec-verify-change", backend),
                    SkillCandidate::skill("openspec-verify-change"),
                    SkillCandidate::opencode_skill("openspec-verify-change"),
                    SkillCandidate::command("opsx/verify.md", "opsx:verify"),
                    SkillCandidate::command("opsx/verify", "opsx:verify"),
                    SkillCandidate::opencode_command("opsx-verify.md", "opsx-verify"),
                ],
                "verify",
                global_skills.as_deref(),
            )?,
            archive: resolve_command(
                repo,
                cli.archive_command.as_deref(),
                &[
                    SkillCandidate::native_skill("openspec-archive-change", backend),
                    SkillCandidate::skill("openspec-archive-change"),
                    SkillCandidate::opencode_skill("openspec-archive-change"),
                    SkillCandidate::command("opsx/archive.md", "opsx:archive"),
                    SkillCandidate::command("opsx/archive", "opsx:archive"),
                    SkillCandidate::opencode_command("opsx-archive.md", "opsx-archive"),
                ],
                "archive",
                global_skills.as_deref(),
            )?,
        })
    }
}

fn resolve_bundled_command(explicit: Option<&str>, bundled_name: &str) -> String {
    explicit
        .map(normalize_command)
        .unwrap_or_else(|| format!("/{bundled_name}"))
}

#[derive(Debug, Clone)]
struct SkillCandidate {
    relative_path: PathBuf,
    invocation: String,
}

impl SkillCandidate {
    fn native_skill(name: &str, backend: BackendKind) -> Self {
        Self {
            relative_path: PathBuf::from(backend.skill_directory())
                .join(name)
                .join("SKILL.md"),
            invocation: format!("/{name}"),
        }
    }

    fn skill(name: &str) -> Self {
        Self {
            relative_path: PathBuf::from(format!(".claude/skills/{name}/SKILL.md")),
            invocation: format!("/{name}"),
        }
    }

    fn command(path: &str, invocation: &str) -> Self {
        Self {
            relative_path: PathBuf::from(format!(".claude/commands/{path}")),
            invocation: format!("/{invocation}"),
        }
    }

    fn opencode_skill(name: &str) -> Self {
        Self {
            relative_path: PathBuf::from(format!(".opencode/skills/{name}/SKILL.md")),
            invocation: format!("/{name}"),
        }
    }

    fn opencode_command(path: &str, invocation: &str) -> Self {
        Self {
            relative_path: PathBuf::from(format!(".opencode/commands/{path}")),
            invocation: format!("/{invocation}"),
        }
    }
}

fn resolve_command(
    repo: &Path,
    explicit: Option<&str>,
    candidates: &[SkillCandidate],
    stage: &str,
    global_skills: Option<&Path>,
) -> Result<String> {
    if let Some(command) = explicit {
        return Ok(normalize_command(command));
    }

    if let Some(candidate) = candidates
        .iter()
        .find(|candidate| repo.join(&candidate.relative_path).exists())
    {
        return Ok(candidate.invocation.clone());
    }

    let name = format!("openspec-{stage}-change");
    if global_skills
        .and_then(|directory| crate::skills::installed_openspec_skill(directory, &name))
        .is_some()
    {
        return Ok(format!("/{name}"));
    }

    bail!(
        "could not discover the {stage} workflow in project or user skills; install the OpenSpec {stage} skill or pass `--{stage}-command /your-command`"
    )
}

fn normalize_command(command: &str) -> String {
    if command.starts_with('/') {
        command.to_owned()
    } else {
        format!("/{command}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeOutputFormat {
    Text,
    Json,
    StreamJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionTestMode {
    Basic,
    Agentic,
}

impl fmt::Display for ConnectionTestMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Basic => "basic text probe",
            Self::Agentic => "agentic tool round-trip",
        })
    }
}

enum ClaudeAttempt {
    Complete(StageResult),
    OutputLimit,
}

pub fn build_claude_command(
    repo: &Path,
    launcher: &ClaudeLauncher,
    permission_mode: &str,
    session: &SessionMode,
    prompt: &str,
    output_format: ClaudeOutputFormat,
    json_schema: Option<&str>,
) -> CommandSpec {
    build_claude_command_with_dirs(
        repo,
        launcher,
        permission_mode,
        session,
        prompt,
        output_format,
        ClaudeCommandOptions {
            json_schema,
            additional_dirs: &[],
            plugin_dirs: &[],
            preflight: false,
        },
    )
}

#[derive(Default)]
struct ClaudeCommandOptions<'a> {
    json_schema: Option<&'a str>,
    additional_dirs: &'a [PathBuf],
    plugin_dirs: &'a [PathBuf],
    preflight: bool,
}

fn build_claude_command_with_dirs(
    repo: &Path,
    launcher: &ClaudeLauncher,
    permission_mode: &str,
    session: &SessionMode,
    prompt: &str,
    output_format: ClaudeOutputFormat,
    options: ClaudeCommandOptions<'_>,
) -> CommandSpec {
    let mut args = launcher.prefix_args.clone();
    if let Some(model) = &launcher.model {
        args.extend(["--model".to_owned(), model.clone()]);
    }
    for directory in options.additional_dirs {
        args.extend(["--add-dir".to_owned(), directory.display().to_string()]);
    }
    for directory in options.plugin_dirs {
        args.extend(["--plugin-dir".to_owned(), directory.display().to_string()]);
    }
    if options.preflight {
        args.extend(
            ["--tools", "Read,Glob,Grep", "--disallowedTools", "mcp__*"].map(str::to_owned),
        );
    }
    args.push("--print".to_owned());
    match output_format {
        ClaudeOutputFormat::Text => {}
        ClaudeOutputFormat::Json => {
            args.extend(["--output-format".to_owned(), "json".to_owned()]);
        }
        ClaudeOutputFormat::StreamJson => {
            args.extend(["--input-format".to_owned(), "stream-json".to_owned()]);
            args.extend(["--output-format".to_owned(), "stream-json".to_owned()]);
            args.push("--verbose".to_owned());
            args.push("--forward-subagent-text".to_owned());
        }
    }
    if let Some(schema) = options.json_schema {
        args.extend(["--json-schema".to_owned(), schema.to_owned()]);
    }
    args.extend(["--permission-mode".to_owned(), permission_mode.to_owned()]);
    match session {
        SessionMode::New { id, name } => {
            args.extend(["--session-id".to_owned(), id.to_string()]);
            if let Some(name) = name {
                args.extend(["--name".to_owned(), name.clone()]);
            }
        }
        SessionMode::Resume { id } => {
            args.extend(["--resume".to_owned(), id.to_string()]);
        }
    }
    if output_format != ClaudeOutputFormat::StreamJson {
        args.push(prompt.to_owned());
    }
    let spec = CommandSpec::new(&launcher.program, repo).args(args);
    let spec = if output_format == ClaudeOutputFormat::StreamJson {
        spec.stream_input(stream_user_message(prompt))
    } else {
        spec
    };
    let spec = with_launcher_environment(spec, launcher);
    if options.preflight {
        spec.env("CLAUDE_CODE_EFFORT_LEVEL", "low")
    } else {
        spec
    }
}

pub fn build_interactive_claude_command(
    repo: &Path,
    launcher: &ClaudeLauncher,
    permission_mode: &str,
    extra_args: &[String],
    initial_prompt: Option<&str>,
) -> CommandSpec {
    let mut args = launcher.prefix_args.clone();
    if let Some(model) = &launcher.model {
        args.extend(["--model".to_owned(), model.clone()]);
    }
    args.extend(["--permission-mode".to_owned(), permission_mode.to_owned()]);
    args.extend(extra_args.iter().cloned());
    if let Some(prompt) = initial_prompt {
        args.push(prompt.to_owned());
    }
    with_launcher_environment(
        CommandSpec::new(&launcher.program, repo).args(args),
        launcher,
    )
}

pub fn build_connection_test_command(
    repo: &Path,
    launcher: &ClaudeLauncher,
    permission_mode: &str,
    mode: ConnectionTestMode,
) -> CommandSpec {
    let mut args = launcher.prefix_args.clone();
    if let Some(model) = &launcher.model {
        args.extend(["--model".to_owned(), model.clone()]);
    }
    args.extend([
        "--print".to_owned(),
        "--output-format".to_owned(),
        match mode {
            ConnectionTestMode::Basic => "json",
            ConnectionTestMode::Agentic => "stream-json",
        }
        .to_owned(),
        "--no-session-persistence".to_owned(),
        "--permission-mode".to_owned(),
        permission_mode.to_owned(),
    ]);
    let prompt = match mode {
        ConnectionTestMode::Basic => format!(
            "Connectivity test only. Do not inspect files, invoke tools, or perform any other work. Reply with exactly {CONNECTION_TEST_MARKER}."
        ),
        ConnectionTestMode::Agentic => {
            args.extend([
                "--tools".to_owned(),
                "Bash".to_owned(),
                "--max-turns".to_owned(),
                "3".to_owned(),
                "--verbose".to_owned(),
            ]);
            format!(
                "Claude Code provider compatibility test. Invoke the Bash tool exactly once with the command `printf '{CONNECTION_TOOL_MARKER}\\n'`. After receiving that tool result, reply with exactly {CONNECTION_TEST_MARKER}. Do not inspect files or perform any other work."
            )
        }
    };
    args.push(prompt);
    with_launcher_environment(
        CommandSpec::new(&launcher.program, repo).args(args),
        launcher,
    )
}

pub fn parse_connection_test_output(
    output: &ProcessOutput,
    mode: ConnectionTestMode,
) -> Result<String> {
    if !output.success {
        if let Some(message) = process_output_api_error(output) {
            return Err(ClaudeApiError::new(message).into());
        }
        bail!(
            "Claude connection test failed (exit {}): {}",
            output
                .code
                .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
            diagnostic_text(output)
        );
    }
    let values = parse_output_values(&output.stdout);
    if let Some(message) = values.iter().rev().find_map(event_api_error) {
        return Err(ClaudeApiError::new(message).into());
    }
    if mode == ConnectionTestMode::Agentic {
        validate_connection_tool_round_trip(&values)?;
    }
    let result = values
        .into_iter()
        .rev()
        .find(|value| {
            value.get("type").is_none()
                || value.get("type").and_then(Value::as_str) == Some("result")
        })
        .with_context(|| "Claude connection test returned no machine-readable result")?;
    let text = result
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if result
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        bail!("Claude connection test reported an error: {text}");
    }
    let completed_without_text = text.is_empty()
        && result.get("subtype").and_then(Value::as_str) == Some("success")
        && result.get("terminal_reason").and_then(Value::as_str) == Some("completed")
        && result.get("stop_reason").and_then(Value::as_str) == Some("end_turn");
    if completed_without_text {
        bail!(
            "Claude transport succeeded, but response compatibility failed: the model completed normally without visible text instead of returning `{CONNECTION_TEST_MARKER}`"
        );
    }
    if text.is_empty() {
        bail!(
            "Claude transport succeeded, but response compatibility failed: Claude returned an unexplained empty model response"
        );
    }
    Ok(text)
}

fn validate_connection_tool_round_trip(values: &[Value]) -> Result<()> {
    let invoked = values.iter().any(|value| {
        value
            .pointer("/message/content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|block| {
                block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block.get("name").and_then(Value::as_str) == Some("Bash")
                    && block
                        .pointer("/input/command")
                        .and_then(Value::as_str)
                        .is_some_and(|command| command.contains(CONNECTION_TOOL_MARKER))
            })
    });
    let observed = values.iter().any(|value| {
        value
            .pointer("/message/content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|block| {
                block.get("type").and_then(Value::as_str) == Some("tool_result")
                    && block
                        .get("content")
                        .is_some_and(|content| content.to_string().contains(CONNECTION_TOOL_MARKER))
            })
    });
    if !invoked {
        bail!(
            "Claude transport succeeded, but the model did not invoke the required Bash compatibility probe"
        );
    }
    if !observed {
        bail!(
            "Claude invoked the compatibility probe, but no tool result reached the subsequent model turn; the provider's Claude tool-result protocol is not usable"
        );
    }
    Ok(())
}

pub(crate) fn with_launcher_environment(
    spec: CommandSpec,
    launcher: &ClaudeLauncher,
) -> CommandSpec {
    let spec = launcher
        .unset_environment
        .iter()
        .fold(spec, |spec, name| spec.remove_env(name));
    let spec = launcher.environment.iter().fold(spec, |spec, variable| {
        if variable.redacted {
            spec.secret_env(&variable.name, &variable.value)
        } else {
            spec.env(&variable.name, &variable.value)
        }
    });
    let spec = match launcher.context_window {
        Some(tokens) => spec.env(MAX_CONTEXT_TOKENS_ENV, tokens.to_string()),
        None => spec,
    };
    let spec = match launcher.auto_compact_window {
        Some(window) => spec.env(AUTO_COMPACT_ENV, window.to_string()),
        None => spec,
    };
    let spec = match launcher.auto_compact_percent {
        Some(percentage) => spec.env(AUTO_COMPACT_PERCENT_ENV, percentage.to_string()),
        None => spec,
    };
    match launcher.max_output_tokens {
        Some(tokens) => spec.env(MAX_OUTPUT_TOKENS_ENV, tokens.to_string()),
        None => spec,
    }
}

pub struct ClaudeBackend<'a, U: Ui> {
    repo: &'a Path,
    launcher: &'a ClaudeLauncher,
    permission_mode: &'a str,
    stream_transport: bool,
    stream_filter: Option<StreamFilter>,
    max_output_retries: u32,
    max_provider_retries: u32,
    provider_retry_base_delay: Duration,
    stage_timeout: Option<Duration>,
    additional_dirs: Vec<PathBuf>,
    plugin_dirs: Vec<PathBuf>,
    resume_repo: Option<PathBuf>,
    ui: &'a U,
    runner: ProcessRunner<'a, U>,
}

impl<'a, U: Ui> ClaudeBackend<'a, U> {
    pub fn new(
        repo: &'a Path,
        launcher: &'a ClaudeLauncher,
        permission_mode: &'a str,
        stream_transport: bool,
        stream_filter: Option<StreamFilter>,
        max_output_retries: u32,
        ui: &'a U,
    ) -> Self {
        Self {
            repo,
            launcher,
            permission_mode,
            stream_transport: stream_transport || stream_filter.is_some(),
            stream_filter,
            max_output_retries,
            max_provider_retries: DEFAULT_MAX_PROVIDER_RETRIES,
            provider_retry_base_delay: PROVIDER_RETRY_BASE_DELAY,
            stage_timeout: None,
            additional_dirs: Vec::new(),
            plugin_dirs: Vec::new(),
            resume_repo: None,
            ui,
            runner: ProcessRunner::new(ui),
        }
    }

    pub fn with_stage_timeout(mut self, timeout: Duration) -> Self {
        self.stream_transport = true;
        self.stage_timeout = Some(timeout);
        self
    }

    pub fn with_provider_retries(mut self, retries: u32) -> Self {
        self.max_provider_retries = retries;
        self
    }

    pub fn with_additional_dir(mut self, directory: &Path) -> Self {
        if !self
            .additional_dirs
            .iter()
            .any(|existing| existing == directory)
        {
            self.additional_dirs.push(directory.to_path_buf());
        }
        self
    }

    pub fn with_plugin_dir(mut self, directory: &Path) -> Self {
        if !self
            .plugin_dirs
            .iter()
            .any(|existing| existing == directory)
        {
            self.plugin_dirs.push(directory.to_path_buf());
        }
        self
    }

    pub fn with_resume_repo(mut self, repo: &Path) -> Self {
        self.resume_repo = Some(repo.to_path_buf());
        self
    }

    pub fn invoke(
        &self,
        session: SessionMode,
        prompt: &str,
        activity: &str,
        protocol: StageProtocol,
    ) -> Result<StageResult> {
        let session_id = session.id().clone();
        let mut current_session = session;
        let mut current_prompt = prompt.to_owned();
        let mut current_activity = activity.to_owned();
        let mut output_recoveries = 0;
        let mut incomplete_stage_recoveries = 0;
        let mut provider_retries = 0;
        let invocation = uuid::Uuid::new_v4().to_string();
        let mut attempt_number = 0;
        let deadline = crate::backend::stage_deadline(self.ui, self.stage_timeout);

        loop {
            let remaining = deadline.map(|deadline| {
                deadline
                    .checked_duration_since(Instant::now())
                    .unwrap_or(Duration::ZERO)
            });
            attempt_number += 1;
            let mut usage = Attempt::new(
                self.ui,
                self.repo,
                Identity {
                    backend: "claude",
                    connection: self.launcher.connection_name.as_deref(),
                    model: self.launcher.model.as_deref(),
                    session: current_session.id().as_str(),
                    invocation: &invocation,
                    attempt: attempt_number,
                    fresh: matches!(current_session, SessionMode::New { .. }),
                },
                &current_activity,
            );
            let attempt = self.invoke_once(
                &current_session,
                &current_prompt,
                &current_activity,
                protocol,
                remaining,
                &mut usage,
            );
            let outcome = match &attempt {
                Ok(ClaudeAttempt::Complete(result)) => {
                    format!("{:?}", result.signal).to_lowercase()
                }
                Ok(ClaudeAttempt::OutputLimit) => "output_limit".to_owned(),
                Err(error) if is_transient_api_error(error) => "provider_error".to_owned(),
                Err(error) => crate::usage::error_outcome(error).to_owned(),
            };
            if let Ok(ClaudeAttempt::Complete(result)) = &attempt {
                usage.corpus_stage_result(result);
            }
            usage.finish(&outcome);
            match attempt {
                Ok(ClaudeAttempt::Complete(result)) if protocol == StageProtocol::Preflight => {
                    return Ok(result);
                }
                Ok(ClaudeAttempt::OutputLimit) if protocol == StageProtocol::Preflight => {
                    bail!("contract reviewer reached its output limit");
                }
                Err(error) if protocol == StageProtocol::Preflight => return Err(error),
                Err(error)
                    if is_transient_api_error(&error)
                        && provider_retries < self.max_provider_retries =>
                {
                    provider_retries += 1;
                    let delay =
                        provider_retry_delay(self.provider_retry_base_delay, provider_retries);
                    if remaining.is_some_and(|remaining| delay >= remaining) {
                        return Err(error.context(
                            "transient provider failure could not be retried before the stage timeout",
                        ));
                    }
                    self.ui.warn(&format!(
                        "Transient Claude provider failure; retrying the same session in {} second(s) ({provider_retries}/{})",
                        delay.as_secs(),
                        self.max_provider_retries
                    ));
                    thread::sleep(delay);
                    current_session = SessionMode::Resume {
                        id: session_id.clone(),
                    };
                    current_prompt = transient_provider_continuation_prompt(protocol);
                    current_activity = format!(
                        "{activity} (provider recovery {provider_retries}/{})",
                        self.max_provider_retries
                    );
                }
                Err(error)
                    if supports_incomplete_stage_recovery(protocol)
                        && is_missing_terminal_result(&error)
                        && incomplete_stage_recoveries < MAX_INCOMPLETE_STAGE_RECOVERIES =>
                {
                    incomplete_stage_recoveries += 1;
                    self.ui.warn(
                        "Claude ended the phase without a terminal result; compacting and continuing the same session once",
                    );
                    self.compact_session(&session_id, "an incomplete phase turn")?;
                    current_session = SessionMode::Resume {
                        id: session_id.clone(),
                    };
                    current_prompt = incomplete_stage_continuation_prompt(protocol);
                    current_activity = format!(
                        "{activity} (incomplete-turn recovery {incomplete_stage_recoveries}/{MAX_INCOMPLETE_STAGE_RECOVERIES})"
                    );
                }
                Err(error) if is_transient_api_error(&error) => {
                    return Err(error.context(format!(
                        "transient provider failure persisted after {} recovery attempt(s)",
                        self.max_provider_retries
                    )));
                }
                Err(error) => return Err(error),
                Ok(ClaudeAttempt::OutputLimit) if output_recoveries < self.max_output_retries => {
                    output_recoveries += 1;
                    self.ui.warn(&format!(
                        "Claude reached its output token limit; compacting and continuing the same phase ({output_recoveries}/{})",
                        self.max_output_retries
                    ));
                    self.compact_session(&session_id, "an output-limit interruption")?;
                    current_session = SessionMode::Resume {
                        id: session_id.clone(),
                    };
                    current_prompt = output_limit_continuation_prompt(protocol);
                    current_activity = format!(
                        "{activity} (output-limit continuation {output_recoveries}/{})",
                        self.max_output_retries
                    );
                }
                Ok(ClaudeAttempt::OutputLimit) => {
                    return Err(WorkerEscalationRequested::new(format!(
                        "local worker exhausted {} output-limit recovery attempt(s)",
                        self.max_output_retries
                    ))
                    .into());
                }
                Ok(ClaudeAttempt::Complete(result)) if result.signal == StageSignal::Incomplete => {
                    if let Some(guard) = self.ui.operating_policy() {
                        guard.incomplete_stage(&result)?;
                    }
                    if incomplete_stage_recoveries >= MAX_INCOMPLETE_STAGE_RECOVERIES {
                        if protocol == StageProtocol::Verify {
                            return Ok(result); // App retains evidence and continues within the durable allowance.
                        }
                        if self.ui.operating_policy().is_none() {
                            bail!(
                                "Claude phase remains INCOMPLETE after one continuation without durable operating-policy accounting. Remaining work: {}",
                                result.text
                            );
                        }
                    }
                    incomplete_stage_recoveries += 1;
                    self.ui
                        .warn("Claude reported unfinished work; continuing the same session within the remaining stage allowance");
                    current_session = SessionMode::Resume {
                        id: session_id.clone(),
                    };
                    current_prompt = format!(
                        "{}{}",
                        incomplete_stage_continuation_prompt(protocol),
                        result.continuation_context()
                    );
                    current_activity = format!(
                        "{activity} (unfinished-phase continuation {incomplete_stage_recoveries})"
                    );
                }
                Ok(ClaudeAttempt::Complete(result)) => return Ok(result),
            }
        }
    }

    fn invoke_once(
        &self,
        session: &SessionMode,
        prompt: &str,
        activity: &str,
        protocol: StageProtocol,
        timeout: Option<Duration>,
        usage: &mut Attempt<'_, U>,
    ) -> Result<ClaudeAttempt> {
        self.ui
            .debug(&format!("Claude session: {}", session_description(session)));
        self.ui.debug_prompt(activity, prompt);
        let mut output_format = if self.stream_transport {
            ClaudeOutputFormat::StreamJson
        } else {
            ClaudeOutputFormat::Json
        };
        let transcript = TranscriptCursor::capture(self.repo, self.launcher, session.id());
        let mut use_schema = true;
        let mut first_attempt = true;
        let mut submission = if self.stream_transport {
            StageSubmission::for_request(
                session.id().as_str(),
                protocol,
                usage.record.context.stage.as_deref(),
            )
        } else {
            None
        };
        let output = loop {
            let schema = use_schema.then(|| protocol.json_schema());
            let spec = build_claude_command_with_dirs(
                self.repo,
                self.launcher,
                self.permission_mode,
                session,
                prompt,
                output_format,
                ClaudeCommandOptions {
                    json_schema: schema,
                    additional_dirs: &self.additional_dirs,
                    plugin_dirs: &self.plugin_dirs,
                    preflight: protocol == StageProtocol::Preflight,
                },
            );
            let spec = if let Some(repo) = self.resume_repo.as_deref() {
                spec.resume_from(repo)
            } else {
                spec
            };
            let output = if first_attempt && output_format == ClaudeOutputFormat::StreamJson {
                usage.before_request_with_prompt(prompt)?;
                self.run_stage_command(&spec, activity, timeout, usage, submission.as_mut())?
            } else {
                usage.before_request_with_prompt(prompt)?;
                self.runner.run(
                    &spec.policy_request(),
                    if first_attempt {
                        activity
                    } else {
                        "Retrying Claude protocol"
                    },
                )?
            };
            usage.output(&output.stdout);
            first_attempt = false;

            if output.success {
                if output_hit_token_limit(&output) {
                    return Ok(ClaudeAttempt::OutputLimit);
                }
                break output;
            }
            submission = None;
            if output_hit_token_limit(&output) {
                return Ok(ClaudeAttempt::OutputLimit);
            }
            if use_schema && unsupported_schema_option(&output) {
                use_schema = false;
                self.ui.warn(
                    "Claude rejected --json-schema; using the terminal-marker compatibility protocol",
                );
                continue;
            }
            if unsupported_json_option(&output) {
                let previous = output_format;
                output_format = match output_format {
                    ClaudeOutputFormat::StreamJson => ClaudeOutputFormat::Json,
                    ClaudeOutputFormat::Json | ClaudeOutputFormat::Text => ClaudeOutputFormat::Text,
                };
                if output_format == previous {
                    return Err(claude_stage_failure(&output, &transcript));
                }
                if output_format == ClaudeOutputFormat::Text {
                    use_schema = false;
                }
                self.ui.warn(&format!(
                    "Claude rejected {}; retrying with {}",
                    format_name(previous),
                    format_name(output_format)
                ));
                continue;
            }
            return Err(claude_stage_failure(&output, &transcript));
        };

        let result = match output_format {
            ClaudeOutputFormat::StreamJson => {
                let acknowledged = submission.and_then(StageSubmission::into_result);
                let expected_session = acknowledged.as_ref().and_then(|r| r.session_id.as_deref());
                match parse_claude_stream_output(&output.stdout, expected_session) {
                    Err(error) if is_missing_terminal_result(&error) => {
                        if let Some(report) = acknowledged {
                            self.ui.info(
                                "Recovered the acknowledged Claude stage result from the stream",
                            );
                            Ok(report)
                        } else {
                            Err(error)
                        }
                    }
                    result => result,
                }
            }
            ClaudeOutputFormat::Json | ClaudeOutputFormat::Text => {
                parse_claude_output(&output.stdout)
            }
        }?;
        Ok(ClaudeAttempt::Complete(result))
    }

    fn run_stage_command(
        &self,
        spec: &CommandSpec,
        activity: &str,
        timeout: Option<Duration>,
        usage: &mut Attempt<'_, U>,
        submission: Option<&mut StageSubmission<'_>>,
    ) -> Result<ProcessOutput> {
        self.runner.run_streaming_with_submission(
            &spec.clone().policy_request(),
            activity,
            timeout,
            submission,
            |line| {
                usage.line(line);
                if let Some(filter) = self.stream_filter {
                    for item in filter_line(line, filter) {
                        self.ui.stream_item(&item);
                    }
                } else {
                    for item in context_report_items(line) {
                        self.ui.stream_item(&item);
                    }
                }
            },
            |_| Ok(crate::process::BackendStreamControlDisposition::Unhandled),
        )
    }

    pub fn rename_session(&self, session_id: &SessionId, name: &str) -> Result<()> {
        let prompt = format!("/rename {name}");
        self.ui.debug(&format!(
            "Claude session: resume {session_id} for best-effort rename"
        ));
        self.ui.debug_prompt("Naming Claude session", &prompt);
        let spec = build_claude_command_with_dirs(
            self.repo,
            self.launcher,
            self.permission_mode,
            &SessionMode::Resume {
                id: session_id.clone(),
            },
            &prompt,
            ClaudeOutputFormat::Json,
            ClaudeCommandOptions {
                json_schema: None,
                additional_dirs: &self.additional_dirs,
                plugin_dirs: &self.plugin_dirs,
                preflight: false,
            },
        );
        let spec = if let Some(repo) = self.resume_repo.as_deref() {
            spec.resume_from(repo)
        } else {
            spec
        };
        let invocation = uuid::Uuid::new_v4().to_string();
        let mut usage = Attempt::new(
            self.ui,
            self.repo,
            Identity {
                backend: "claude",
                connection: self.launcher.connection_name.as_deref(),
                model: self.launcher.model.as_deref(),
                session: session_id.as_str(),
                invocation: &invocation,
                attempt: 1,
                fresh: false,
            },
            "Naming Claude session",
        );
        usage.before_request()?;
        let output = self
            .runner
            .run(&spec.policy_request(), "Naming Claude session")?;
        usage.output(&output.stdout);
        usage.finish(if output.success { "completed" } else { "error" });
        if !output.success {
            bail!("session rename failed: {}", diagnostic_text(&output));
        }
        Ok(())
    }

    pub fn compact_session(&self, session_id: &SessionId, completed_phase: &str) -> Result<()> {
        let activity = format!("Hard-compacting context after {completed_phase}");
        self.ui.debug(&format!(
            "Claude session: resume {session_id} for explicit /compact"
        ));
        self.ui.debug_prompt(&activity, "/compact");
        let output_format = if self.stream_transport {
            ClaudeOutputFormat::StreamJson
        } else {
            ClaudeOutputFormat::Text
        };
        let spec = build_compact_command(
            self.repo,
            self.launcher,
            self.permission_mode,
            session_id,
            output_format,
            &self.additional_dirs,
            &self.plugin_dirs,
        );
        let spec = if let Some(repo) = self.resume_repo.as_deref() {
            spec.resume_from(repo)
        } else {
            spec
        };
        let invocation = uuid::Uuid::new_v4().to_string();
        let mut usage = Attempt::new(
            self.ui,
            self.repo,
            Identity {
                backend: "claude",
                connection: self.launcher.connection_name.as_deref(),
                model: self.launcher.model.as_deref(),
                session: session_id.as_str(),
                invocation: &invocation,
                attempt: 1,
                fresh: false,
            },
            &activity,
        );
        usage.before_request()?;
        let result = if self.stream_transport {
            self.run_stage_command(&spec, &activity, None, &mut usage, None)
        } else {
            self.runner.run(&spec.policy_request(), &activity)
        };
        if let Ok(output) = &result {
            usage.output(&output.stdout);
        }
        usage.finish(if result.as_ref().is_ok_and(|output| output.success) {
            "completed"
        } else {
            "error"
        });
        match result {
            Ok(output) if output.success => Ok(()),
            Ok(output) => {
                self.ui.warn(&format!(
                    "Could not compact Claude context after {completed_phase}; continuing with the existing session: {}",
                    diagnostic_text(&output)
                ));
                Ok(())
            }
            Err(error) if error.downcast_ref::<PauseRequested>().is_some() => Err(error),
            Err(error) => {
                self.ui.warn(&format!(
                    "Could not compact Claude context after {completed_phase}; continuing with the existing session: {error}"
                ));
                Ok(())
            }
        }
    }
}

impl<U: Ui> AgentBackend for ClaudeBackend<'_, U> {
    fn name(&self) -> &'static str {
        "Claude"
    }

    fn invoke(
        &self,
        session: SessionMode,
        prompt: &str,
        activity: &str,
        protocol: StageProtocol,
    ) -> Result<StageResult> {
        ClaudeBackend::invoke(self, session, prompt, activity, protocol)
    }

    fn rename_session(&self, session_id: &SessionId, name: &str) -> Result<()> {
        ClaudeBackend::rename_session(self, session_id, name)
    }

    fn compact_session(&self, session_id: &SessionId, completed_phase: &str) -> Result<()> {
        ClaudeBackend::compact_session(self, session_id, completed_phase)
    }
}

fn build_compact_command(
    repo: &Path,
    launcher: &ClaudeLauncher,
    permission_mode: &str,
    session_id: &SessionId,
    output_format: ClaudeOutputFormat,
    additional_dirs: &[PathBuf],
    plugin_dirs: &[PathBuf],
) -> CommandSpec {
    build_claude_command_with_dirs(
        repo,
        launcher,
        permission_mode,
        &SessionMode::Resume {
            id: session_id.clone(),
        },
        "/compact",
        output_format,
        ClaudeCommandOptions {
            json_schema: None,
            additional_dirs,
            plugin_dirs,
            preflight: false,
        },
    )
    .disable_stream_messages()
}

fn format_name(format: ClaudeOutputFormat) -> &'static str {
    match format {
        ClaudeOutputFormat::Text => "text output",
        ClaudeOutputFormat::Json => "JSON output",
        ClaudeOutputFormat::StreamJson => "streaming JSON output",
    }
}

fn session_description(session: &SessionMode) -> String {
    match session {
        SessionMode::New { id, name } => match name {
            Some(name) => format!("new {id}, name `{name}`"),
            None => format!("new {id}"),
        },
        SessionMode::Resume { id } => format!("resume {id}"),
    }
}

fn output_limit_continuation_prompt(protocol: StageProtocol) -> String {
    stage_prompt(
        "",
        "The preceding Claude turn reached its output token limit before this opsx-build phase produced a terminal result. Continue the same phase from the existing Claude session and durable repository state. Preserve correct completed work, do not restart the phase, and finish the outstanding work now.",
        protocol,
    )
}

fn transient_provider_continuation_prompt(protocol: StageProtocol) -> String {
    stage_prompt(
        "",
        "The preceding model request was interrupted by a transient provider or network failure. Continue the same opsx-build phase in this session from its durable repository and OpenSpec state. Preserve correct partial work, do not create a duplicate change or restart completed tasks, and finish the outstanding work now.",
        protocol,
    )
}

fn provider_retry_delay(base: Duration, attempt: u32) -> Duration {
    let multiplier = 1_u32
        .checked_shl(attempt.saturating_sub(1))
        .unwrap_or(u32::MAX);
    base.saturating_mul(multiplier)
        .min(PROVIDER_RETRY_MAX_DELAY)
}

fn is_transient_api_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ClaudeApiError>()
        .is_some_and(|error| error.transient)
}

fn supports_incomplete_stage_recovery(protocol: StageProtocol) -> bool {
    matches!(protocol, StageProtocol::Worker | StageProtocol::Verify)
}

pub(crate) fn incomplete_stage_continuation_prompt(protocol: StageProtocol) -> String {
    let instruction = match protocol {
        StageProtocol::Worker => {
            "The preceding turn left this phase unfinished. Inspect the durable OpenSpec and working-tree state, then continue the same phase from the first incomplete task. Perform outstanding work with actual tools; do not merely describe what you intend to do. Do not stop at a progress update. Preserve correct partial work and use existing delegated results; do not restart completed tasks or launch duplicate audits. Wait for required pending work using the runtime's tools and collect its results before finishing."
        }
        StageProtocol::Verify => {
            "The preceding verification turn left this phase unfinished. Continue verification only: do not repair or modify agendas, OpenSpec artifacts, implementation, or tests. Preserve correct partial work. Retain the findings and completed areas from this phase in the final review report and finish its outstanding areas. Reuse completed checks and delegated results; wait for required pending audits using the runtime's tools rather than launching duplicates. If you created temporary diagnostic artifacts, remove only those artifacts where safe. Preserve the assigned workflow's review policy: ordinary context reviews apply the anti-Karen materiality threshold; supplied-contract reviews enforce their source obligations. Return RETRY only for a blocking finding under that policy, with the consequence and minimum repair; otherwise finish verification and return VERIFIED or BLOCKED as appropriate."
        }
        _ => {
            "The preceding turn left this phase unfinished. Continue the same assigned phase in this session, retaining its scope, permissions and acceptance conditions. Inspect durable state and existing delegated results, preserve completed work and finish only outstanding tasks. Wait for required pending work using the runtime's tools. Do not restart completed tasks, repeat completed audits or create duplicate changes or commits. This continuation does not authorize implementation during planning, repairs during review, or broader work during archive or milestone commits."
        }
    };
    stage_prompt("", instruction, protocol)
}

fn output_hit_token_limit(output: &ProcessOutput) -> bool {
    let values = parse_output_values(&output.stdout);
    let last_limit = values
        .iter()
        .enumerate()
        .filter_map(|(index, value)| value_hit_token_limit(value).then_some(index))
        .next_back();
    let last_terminal = values
        .iter()
        .enumerate()
        .filter_map(|(index, value)| value_has_stage_terminal(value).then_some(index))
        .next_back();

    if let Some(limit) = last_limit {
        return last_terminal.is_none_or(|terminal| terminal < limit);
    }

    !output.success && text_mentions_output_limit(&format!("{}\n{}", output.stdout, output.stderr))
}

fn parse_output_values(stdout: &str) -> Vec<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(stdout) {
        return vec![value];
    }
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn value_hit_token_limit(value: &Value) -> bool {
    value.get("stop_reason").and_then(Value::as_str) == Some("max_tokens")
        || value
            .get("message")
            .and_then(|message| message.get("stop_reason"))
            .and_then(Value::as_str)
            == Some("max_tokens")
        || value
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(text_mentions_output_limit)
        || value
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| {
                errors
                    .iter()
                    .any(|error| error.as_str().is_some_and(text_mentions_output_limit))
            })
        || (value
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && value
                .get("result")
                .and_then(Value::as_str)
                .is_some_and(text_mentions_output_limit))
}

fn value_has_stage_terminal(value: &Value) -> bool {
    let result_event =
        value.get("type").is_none() || value.get("type").and_then(Value::as_str) == Some("result");
    if !result_event {
        return false;
    }
    let structured = value.get("structured_output").and_then(|output| {
        if let Some(text) = output.as_str() {
            serde_json::from_str::<Value>(text).ok()
        } else {
            Some(output.clone())
        }
    });
    structured
        .as_ref()
        .and_then(|output| {
            output
                .get("opsx_status")
                .or_else(|| output.get("ospx_status"))
        })
        .and_then(Value::as_str)
        .and_then(parse_status_value)
        .is_some()
        || value
            .get("result")
            .and_then(Value::as_str)
            .and_then(parse_signal)
            .is_some()
}

fn text_mentions_output_limit(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("max_output_tokens")
        || text.contains("max output tokens")
        || text.contains("maximum output tokens")
        || text.contains("output token limit")
        || text.contains("output token maximum")
}

fn api_error_message(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("API Error:")
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_owned)
    })
}

fn api_error_is_transient(message: &str) -> bool {
    let lowercase = message.to_ascii_lowercase();
    let transient_language = [
        "rate limit",
        "rate_limit",
        "overloaded",
        "temporarily unavailable",
        "temporary failure",
        "timed out",
        "timeout",
        "connection reset",
        "connection closed",
        "socket hang up",
        "econnreset",
        "etimedout",
        "fetch failed",
        "network error",
    ]
    .iter()
    .any(|fragment| lowercase.contains(fragment));
    transient_language
        || [408, 425, 429]
            .into_iter()
            .chain(500..=599)
            .any(|status| message_mentions_http_status(&lowercase, status))
}

fn message_mentions_http_status(message: &str, status: u16) -> bool {
    [
        format!("({status})"),
        format!("[{status}]"),
        format!("http {status}"),
        format!("status {status}"),
        format!("status code {status}"),
    ]
    .iter()
    .any(|marker| message.contains(marker))
        || message.trim_start().starts_with(&format!("{status} "))
}

fn last_assistant_response(events: &[Value]) -> Option<&str> {
    events.iter().rev().find_map(|event| {
        event
            .pointer("/message/content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .rev()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .find(|text| !text.trim().is_empty())
    })
}

fn event_api_error(event: &Value) -> Option<String> {
    event
        .get("result")
        .and_then(Value::as_str)
        .and_then(api_error_message)
        .or_else(|| {
            event
                .pointer("/message/content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .rev()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .find_map(api_error_message)
        })
}

fn process_output_api_error(output: &ProcessOutput) -> Option<String> {
    parse_output_values(&output.stdout)
        .iter()
        .rev()
        .find_map(event_api_error)
        .or_else(|| api_error_message(&output.stdout))
        .or_else(|| api_error_message(&output.stderr))
}

fn claude_stage_failure(output: &ProcessOutput, transcript: &TranscriptCursor) -> anyhow::Error {
    let api_error = process_output_api_error(output).or_else(|| transcript.latest_api_error());
    match api_error {
        Some(message) => {
            ClaudeApiError::with_secondary_diagnostic(message, diagnostic_text(output)).into()
        }
        None => anyhow::anyhow!("Claude stage failed: {}", diagnostic_text(output)),
    }
}

fn parse_claude_output(stdout: &str) -> Result<StageResult> {
    let parsed = serde_json::from_str::<Value>(stdout).ok();
    let text = parsed
        .as_ref()
        .and_then(|value| value.get("result"))
        .and_then(Value::as_str)
        .unwrap_or(stdout)
        .to_owned();
    let session_id = parsed
        .as_ref()
        .and_then(|value| value.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    if parsed
        .as_ref()
        .and_then(|value| value.get("is_error"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        if let Some(message) = api_error_message(&text) {
            return Err(ClaudeApiError::new(message).into());
        }
        bail!("Claude reported an error: {text}");
    }

    let structured = parsed
        .as_ref()
        .map(parse_structured_output)
        .transpose()?
        .flatten();
    let signal = match structured {
        Some(result) => return Ok(result),
        None => match parse_signal(&text) {
            Some(signal) => signal,
            None => {
                if let Some(message) = api_error_message(&text) {
                    return Err(ClaudeApiError::new(message).into());
                }
                return Err(MissingTerminalResult::new(
                    "Claude response contained neither structured `opsx_status` output nor an `OPSX_STATUS` terminal marker; rerun with --verbose to inspect it",
                    Some(&text),
                )
                .into());
            }
        },
    };

    Ok(StageResult {
        review: crate::review::Report::from_text(&text)?,
        text,
        session_id,
        signal,
    }
    .normalize_review())
}

fn parse_claude_stream_output(stdout: &str, expected_session: Option<&str>) -> Result<StageResult> {
    let events = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            expected_session.is_none_or(|session| {
                event["parent_tool_use_id"].is_null()
                    && event["isReplay"] != true
                    && event["session_id"].as_str().is_none_or(|id| id == session)
            })
        })
        .collect::<Vec<_>>();
    let results = events
        .iter()
        .filter(|value| value.get("type").and_then(Value::as_str) == Some("result"))
        .collect::<Vec<_>>();

    let is_error = |result: &Value| {
        result["is_error"] == true
            || (expected_session.is_some()
                && result["subtype"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("error_")))
    };
    for result in results.iter().rev() {
        if expected_session.is_some() && is_error(result) {
            break;
        }
        let text = result
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let session_id = result
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(result) = parse_structured_output(result)? {
            return Ok(result);
        }
        if let Some(signal) = parse_signal(&text) {
            return Ok(StageResult {
                review: crate::review::Report::from_text(&text)?,
                text,
                session_id,
                signal,
            }
            .normalize_review());
        }
    }

    if let Some(result) = results.iter().rev().find(|result| is_error(result)) {
        let text = result
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(message) = api_error_message(text) {
            return Err(ClaudeApiError::new(message).into());
        }
        bail!("Claude reported an error: {text}");
    }
    if let Some(message) = events.iter().rev().find_map(event_api_error) {
        return Err(ClaudeApiError::new(message).into());
    }
    let last_response = last_assistant_response(&events).or_else(|| {
        results
            .iter()
            .rev()
            .filter_map(|result| result.get("result").and_then(Value::as_str))
            .find(|text| !text.trim().is_empty())
    });
    if results.is_empty() {
        return Err(MissingTerminalResult::new(
            "Claude stream ended without a result event",
            last_response,
        )
        .into());
    }
    Err(MissingTerminalResult::new(
        "Claude stream results contained neither structured `opsx_status` output nor an `OPSX_STATUS` terminal marker; rerun with --stream-claude=raw to inspect them",
        last_response,
    )
    .into())
}

fn parse_structured_output(result: &Value) -> Result<Option<StageResult>> {
    let Some(output) = result.get("structured_output") else {
        return Ok(None);
    };
    if output.is_null() {
        return Ok(None);
    }
    let decoded;
    let output = if let Some(text) = output.as_str() {
        decoded = serde_json::from_str::<Value>(text)
            .context("Claude returned invalid JSON in `structured_output`")?;
        &decoded
    } else {
        output
    };
    structured_stage_result(output, result["session_id"].as_str()).map(Some)
}

fn structured_stage_result(output: &Value, session_id: Option<&str>) -> Result<StageResult> {
    let status = output
        .get("opsx_status")
        .or_else(|| output.get("ospx_status"))
        .and_then(Value::as_str)
        .context("Claude structured output omitted string field `opsx_status`")?;
    let signal = parse_status_value(status)
        .with_context(|| format!("Claude returned unknown structured status `{status}`"))?;
    let summary = output
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let review = crate::review::Report::from_value(output.get("review"))?;
    Ok(StageResult {
        text: summary,
        session_id: session_id.map(str::to_owned),
        signal,
        review,
    }
    .normalize_review())
}

fn unsupported_json_option(output: &ProcessOutput) -> bool {
    let diagnostic = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
    unsupported_option(&diagnostic)
        && (diagnostic.contains("output-format") || diagnostic.contains("input-format"))
}

fn unsupported_schema_option(output: &ProcessOutput) -> bool {
    let diagnostic = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
    unsupported_option(&diagnostic) && diagnostic.contains("json-schema")
}

fn unsupported_option(diagnostic: &str) -> bool {
    diagnostic.contains("unknown option")
        || diagnostic.contains("unrecognized option")
        || diagnostic.contains("unexpected argument")
}

fn split_command(command: &str) -> Result<Vec<String>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = Quote::None;
    let mut escaped = false;
    let mut started = false;

    for character in command.chars() {
        if escaped {
            word.push(character);
            escaped = false;
            started = true;
            continue;
        }

        match (quote, character) {
            (Quote::None | Quote::Double, '\\') => {
                escaped = true;
                started = true;
            }
            (Quote::None, '\'') => {
                quote = Quote::Single;
                started = true;
            }
            (Quote::Single, '\'') => quote = Quote::None,
            (Quote::None, '"') => {
                quote = Quote::Double;
                started = true;
            }
            (Quote::Double, '"') => quote = Quote::None,
            (Quote::None, character) if character.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (_, character) => {
                word.push(character);
                started = true;
            }
        }
    }

    if escaped {
        bail!("--claude-command ends with an incomplete escape");
    }
    if quote != Quote::None {
        bail!("--claude-command contains an unterminated quote");
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

pub fn stage_prompt(command: &str, subject: &str, protocol: StageProtocol) -> String {
    let task = if command.is_empty() {
        subject.to_owned()
    } else {
        format!("{command} {subject}")
    };
    let terminal_values = protocol.terminal_values();
    let project_authority = crate::authority::GUIDANCE.trim();
    let model_confusions = model_confusion_guidance();
    let test_execution_policy = match protocol {
        StageProtocol::Worker | StageProtocol::Verify | StageProtocol::TerminalReview => {
            "\n\nPROJECT TEST EXECUTION POLICY\n\nWhen the coding-agent runtime's sandbox prevents a required project build or test from running, use the runtime's narrowest available permission override to rerun only the affected command. Use only permission controls actually provided by this runtime. Do not invent tool names, flags, or permission overrides from another backend. If no permitted native override is available, report the execution-environment blocker and the exact command that still needs to run. Treat a sandbox denial as an execution-environment limitation, not a product defect. Do not rewrite production code or tests to accommodate the agent sandbox, add sandbox-specific behavior, substitute synthetic or weaker coverage for the required test, skip the gate, or mark it complete without a real run. The sandbox escape is for the minimum required project build or test command, not unrelated activity. Registered final commands belong to the final acceptance phase exclusively. No stage may report success while tests required by that phase remain unexecuted. A worker must not return READY in that state; verification must not return VERIFIED; terminal acceptance review must not return READY. Report the appropriate correctable-failure status with the missing validation when applicable."
        }
        StageProtocol::Ready
        | StageProtocol::Preflight
        | StageProtocol::Propose
        | StageProtocol::Frontier => "",
    };
    format!(
        "{task}\n\nThis invocation is controlled by opsx-build. Operate autonomously. Use BLOCKED only when progress genuinely requires a human decision or unavailable external input. Keep required delegated work within this invocation: wait using the runtime's tools, collect its results and finish the assigned phase before ending your turn. Do not end a turn merely to wait for background agents or schedule a later wakeup. If the harness requires a result before the phase is finished and no external input is needed, return INCOMPLETE with the remaining work and references to pending delegated results. INCOMPLETE requests automatic continuation within the remaining operating-policy allowance; it is not success or a blocker. Describe the exact outstanding work and pending result references. Ordinary stages continue in the same session under their applicable deadlines and remaining operating-policy allowance. Apply and Repair use the progress watchdog; Verify may hand retained review evidence to a fresh session. Use BLOCKED for a genuine external decision or unavailable input, not merely because owned work remains.\n\n{project_authority}{test_execution_policy}\n\n{model_confusions}\n\nSTAGE RESULT PROTOCOL — MANDATORY\n\nIf this invocation supplies a structured result schema, return that object with `opsx_status` set to exactly one of: {terminal_values}, and a concise `summary`. A backend without a supplied schema must use the text result protocol: you MUST NOT finish this invocation without emitting exactly one final line in the form `OPSX_STATUS: <value>` using the same allowed values. This obligation belongs to this outermost invocation even if a nested skill or OpenSpec command already reported success. Do not omit or paraphrase the fallback marker, wrap it in Markdown, or place text after it."
    )
}

#[cfg(test)]
mod tests {
    mod stage_submission;
    use super::*;

    #[cfg(unix)]
    use crate::{
        stream::{StreamControl, StreamItem},
        ui::Ui,
    };

    #[cfg(unix)]
    struct QuietUi;

    #[cfg(unix)]
    impl Ui for QuietUi {
        fn banner(&self, _: &str) {}
        fn change_name(&self, _: Option<&str>) {}
        fn stage(&self, _: usize, _: usize, _: &str) {}
        fn info(&self, _: &str) {}
        fn warn(&self, _: &str) {}
        fn success(&self, _: &str) {}
        fn failure(&self, _: &str) {}
        fn command(&self, _: &str) {}
        fn debug(&self, _: &str) {}
        fn debug_prompt(&self, _: &str, _: &str) {}
        fn start_stream(&self, _: &str) {}
        fn poll_stream(&self) -> StreamControl {
            StreamControl::None
        }
        fn stream_message_sent(&self, _: &str) {}
        fn stream_item(&self, _: &StreamItem) {}
        fn finish_stream(&self, _: bool, _: &str) {}
        fn finish_dashboard(&self) {}
        fn output(&self, _: &str, _: &str) {}
        fn start_activity(&self, _: &str) -> Option<indicatif::ProgressBar> {
            None
        }
        fn finish_activity(&self, _: Option<indicatif::ProgressBar>, _: bool, _: &str) {}
    }

    #[cfg(unix)]
    fn shell_launcher(script: &Path) -> ClaudeLauncher {
        ClaudeLauncher {
            connection_name: None,
            environment_name: None,
            program: "sh".to_owned(),
            prefix_args: vec![script.display().to_string()],
            model: None,
            context_window: None,
            auto_compact_window: None,
            auto_compact_percent: None,
            max_output_tokens: None,
            environment: Vec::new(),
            unset_environment: Vec::new(),
        }
    }

    #[test]
    fn constructs_new_and_resumed_session_commands() {
        let id = SessionId::new(Uuid::nil().to_string());
        let launcher = ClaudeLauncher::parse(
            "omlx launch claude",
            Some("qwen3.6-35b-a3b".to_owned()),
            Some(262_144),
            Some(196_608),
            Some(75),
            Some(8_192),
        )
        .unwrap();
        let new = build_claude_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            &SessionMode::New {
                id: id.clone(),
                name: Some("slice-apply".to_owned()),
            },
            "/apply slice",
            ClaudeOutputFormat::Json,
            None,
        );
        assert_eq!(new.program, "omlx");
        assert_eq!(
            new.env,
            [
                (MAX_CONTEXT_TOKENS_ENV.to_owned(), "262144".to_owned()),
                (AUTO_COMPACT_ENV.to_owned(), "196608".to_owned()),
                (AUTO_COMPACT_PERCENT_ENV.to_owned(), "75".to_owned()),
                (MAX_OUTPUT_TOKENS_ENV.to_owned(), "8192".to_owned())
            ]
        );
        assert_eq!(
            new.args,
            vec![
                "launch",
                "claude",
                "--model",
                "qwen3.6-35b-a3b",
                "--print",
                "--output-format",
                "json",
                "--permission-mode",
                "auto",
                "--session-id",
                "00000000-0000-0000-0000-000000000000",
                "--name",
                "slice-apply",
                "/apply slice",
            ]
        );

        let resumed = build_claude_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            &SessionMode::Resume { id: id.clone() },
            "/propose slice",
            ClaudeOutputFormat::Json,
            None,
        );
        assert!(
            resumed
                .args
                .windows(2)
                .any(|args| { args == ["--resume", "00000000-0000-0000-0000-000000000000"] })
        );

        let compact = build_compact_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            &id,
            ClaudeOutputFormat::Text,
            &[],
            &[],
        );
        assert_eq!(compact.args.last().map(String::as_str), Some("/compact"));
        assert!(
            compact
                .args
                .windows(2)
                .any(|args| { args == ["--resume", "00000000-0000-0000-0000-000000000000"] })
        );
        assert!(!compact.args.iter().any(|arg| arg == "--output-format"));
        assert_eq!(
            compact.env,
            [
                (MAX_CONTEXT_TOKENS_ENV.to_owned(), "262144".to_owned()),
                (AUTO_COMPACT_ENV.to_owned(), "196608".to_owned()),
                (AUTO_COMPACT_PERCENT_ENV.to_owned(), "75".to_owned()),
                (MAX_OUTPUT_TOKENS_ENV.to_owned(), "8192".to_owned())
            ]
        );

        let streamed_compact = build_compact_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            &id,
            ClaudeOutputFormat::StreamJson,
            &[],
            &[],
        );
        assert!(
            streamed_compact
                .args
                .windows(2)
                .any(|args| { args == ["--output-format", "stream-json"] })
        );
        assert!(!streamed_compact.accepts_stream_messages);

        let streamed = build_claude_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            &SessionMode::Resume { id },
            "/verify slice",
            ClaudeOutputFormat::StreamJson,
            None,
        );
        assert!(
            streamed
                .args
                .windows(2)
                .any(|args| { args == ["--output-format", "stream-json"] })
        );
        assert!(
            streamed
                .args
                .windows(2)
                .any(|args| { args == ["--input-format", "stream-json"] })
        );
        assert!(!streamed.args.iter().any(|arg| arg == "/verify slice"));
        let input = streamed.initial_stdin.as_deref().unwrap().trim();
        let input: Value = serde_json::from_str(input).unwrap();
        assert_eq!(input["type"], "user");
        assert_eq!(input["message"]["content"][0]["text"], "/verify slice");
        assert!(streamed.accepts_stream_messages);
        assert!(streamed.args.iter().any(|arg| arg == "--verbose"));
        assert!(
            streamed
                .args
                .iter()
                .any(|arg| arg == "--forward-subagent-text")
        );
    }

    #[test]
    fn attaches_additional_directories_without_changing_the_working_directory() {
        let launcher = ClaudeLauncher::parse("claude", None, None, None, None, None).unwrap();
        let command = build_claude_command_with_dirs(
            Path::new("/planning"),
            &launcher,
            "auto",
            &SessionMode::New {
                id: SessionId::new(Uuid::nil().to_string()),
                name: None,
            },
            "apply the change",
            ClaudeOutputFormat::Json,
            ClaudeCommandOptions {
                json_schema: None,
                additional_dirs: &[PathBuf::from("/product")],
                plugin_dirs: &[PathBuf::from("/private/plugin")],
                preflight: false,
            },
        );

        assert_eq!(command.cwd, PathBuf::from("/planning"));
        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--add-dir", "/product"])
        );
        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--plugin-dir", "/private/plugin"])
        );
    }

    #[test]
    fn parses_quoted_launcher_without_a_shell() {
        let launcher = ClaudeLauncher::parse(
            r#"'/Applications/oMLX Preview.app/omlx' launch "claude code""#,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(launcher.program, "/Applications/oMLX Preview.app/omlx");
        assert_eq!(launcher.prefix_args, ["launch", "claude code"]);
        assert!(ClaudeLauncher::parse("omlx 'unterminated", None, None, None, None, None).is_err());
    }

    #[test]
    fn final_gate_denials_preserve_configured_rules_and_do_not_expand_shell_patterns() {
        for option in ["--disallowedTools Read", "--disallowed-tools=Read"] {
            let mut launcher = ClaudeLauncher::parse(
                &format!("claude {option} --verbose"),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            launcher.reserve_final_commands(&[
                "python3 acceptance/check.py final".into(),
                "sh acceptance/*.sh".into(),
                "make test && make benchmark".into(),
            ]);
            assert_eq!(
                &launcher.prefix_args[1..],
                [
                    "Bash(python3 acceptance/check.py final)",
                    "Read",
                    "--verbose"
                ]
            );
        }
    }

    #[test]
    fn resolves_an_isolated_named_connection_into_commands() {
        let connection = AgentConnection {
            name: Some("hosted".to_owned()),
            backend: BackendKind::Claude,
            environment_name: Some("provider".to_owned()),
            command: "claude".to_owned(),
            model: Some("provider/model".to_owned()),
            permission_profile: None,
            structured_output: true,
            context_window: Some(131_072),
            auto_compact_window: None,
            auto_compact_percent: None,
            max_output_tokens: Some(4_096),
            env: [
                (
                    "ANTHROPIC_BASE_URL".to_owned(),
                    ConnectionEnvironmentValue::Literal(
                        "https://provider.example/anthropic".to_owned(),
                    ),
                ),
                (
                    "ANTHROPIC_AUTH_TOKEN".to_owned(),
                    ConnectionEnvironmentValue::Literal("secret-token".to_owned()),
                ),
            ]
            .into_iter()
            .collect(),
            isolate: true,
            unset_env: vec!["HTTP_PROXY".to_owned()],
        };
        let launcher = ClaudeLauncher::from_connection(&connection).unwrap();
        let command = build_claude_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            &SessionMode::New {
                id: SessionId::new(Uuid::nil().to_string()),
                name: None,
            },
            "plan",
            ClaudeOutputFormat::Json,
            None,
        );

        assert_eq!(launcher.connection_name.as_deref(), Some("hosted"));
        assert_eq!(launcher.environment_name.as_deref(), Some("provider"));
        assert!(
            launcher
                .unset_environment
                .iter()
                .any(|name| name == "ANTHROPIC_API_KEY")
        );
        assert!(
            launcher
                .unset_environment
                .iter()
                .any(|name| name == "HTTP_PROXY")
        );
        assert!(
            command
                .display()
                .contains("ANTHROPIC_AUTH_TOKEN=<redacted>")
        );
        assert!(!command.display().contains("secret-token"));
        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--model", "provider/model"])
        );
        assert!(
            command
                .env
                .contains(&(MAX_CONTEXT_TOKENS_ENV.to_owned(), "131072".to_owned()))
        );
    }

    #[test]
    fn reports_a_missing_referenced_connection_environment_variable() {
        let connection = AgentConnection {
            name: Some("hosted".to_owned()),
            backend: BackendKind::Claude,
            environment_name: Some("provider".to_owned()),
            command: "claude".to_owned(),
            model: None,
            permission_profile: None,
            structured_output: true,
            context_window: None,
            auto_compact_window: None,
            auto_compact_percent: None,
            max_output_tokens: None,
            env: [(
                "ANTHROPIC_AUTH_TOKEN".to_owned(),
                ConnectionEnvironmentValue::FromEnvironment(crate::cli::EnvironmentReference {
                    from_env: "OPSX_BUILD_TEST_DEFINITELY_MISSING_PROFILE_SECRET_7F9C".to_owned(),
                }),
            )]
            .into_iter()
            .collect(),
            isolate: true,
            unset_env: Vec::new(),
        };
        let error = ClaudeLauncher::from_connection(&connection).unwrap_err();

        assert!(error.to_string().contains("connection profile `hosted`"));
        assert!(
            error
                .to_string()
                .contains("OPSX_BUILD_TEST_DEFINITELY_MISSING_PROFILE_SECRET_7F9C")
        );
    }

    #[test]
    fn bundled_commands_have_stable_defaults_and_allow_overrides() {
        assert_eq!(
            resolve_bundled_command(None, "explore-unattended"),
            "/explore-unattended"
        );
        assert_eq!(
            resolve_bundled_command(Some("custom-propose"), "propose-unattended"),
            "/custom-propose"
        );
    }

    #[test]
    fn discovers_native_opencode_workflow_layout() {
        let repo = std::env::temp_dir().join(format!("opsx-opencode-workflow-{}", Uuid::new_v4()));
        let path = repo.join(".opencode/commands/opsx-apply.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "apply").unwrap();

        let command = resolve_command(
            &repo,
            None,
            &[
                SkillCandidate::skill("openspec-apply-change"),
                SkillCandidate::opencode_skill("openspec-apply-change"),
                SkillCandidate::command("opsx/apply.md", "opsx:apply"),
                SkillCandidate::opencode_command("opsx-apply.md", "opsx-apply"),
            ],
            "apply",
            None,
        )
        .unwrap();

        assert_eq!(command, "/opsx-apply");
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn discovers_global_openspec_workflow_after_project_and_explicit_choices() {
        let root = std::env::temp_dir().join(format!("opsx-global-workflow-{}", Uuid::new_v4()));
        let repo = root.join("project");
        let global = root.join("home/.claude/skills");
        let candidates = [SkillCandidate::command("opsx/apply.md", "opsx:apply")];
        let discover =
            |explicit| resolve_command(&repo, explicit, &candidates, "apply", Some(&global));

        assert!(discover(None).is_err());
        let skill = global.join("openspec-apply-change/SKILL.md");
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        fs::write(skill, "Global OpenSpec workflow").unwrap();
        assert_eq!(discover(None).unwrap(), "/openspec-apply-change");

        let project = repo.join(".claude/commands/opsx/apply.md");
        fs::create_dir_all(project.parent().unwrap()).unwrap();
        fs::write(project, "Project workflow").unwrap();
        assert_eq!(discover(None).unwrap(), "/opsx:apply");
        assert_eq!(discover(Some("custom-apply")).unwrap(), "/custom-apply");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn constructs_interactive_command_without_print_mode() {
        let launcher = ClaudeLauncher::parse(
            "omlx launch claude",
            Some("local-model".to_owned()),
            Some(262_144),
            Some(196_608),
            Some(75),
            Some(8_192),
        )
        .unwrap();
        let command = build_interactive_claude_command(
            Path::new("/repo"),
            &launcher,
            "manual",
            &["--effort".to_owned(), "xhigh".to_owned()],
            Some("inspect this project"),
        );

        assert_eq!(
            command.args,
            [
                "launch",
                "claude",
                "--model",
                "local-model",
                "--permission-mode",
                "manual",
                "--effort",
                "xhigh",
                "inspect this project",
            ]
        );
        assert!(!command.args.iter().any(|arg| arg == "--print"));
        assert_eq!(
            command.env,
            [
                (MAX_CONTEXT_TOKENS_ENV.to_owned(), "262144".to_owned()),
                (AUTO_COMPACT_ENV.to_owned(), "196608".to_owned()),
                (AUTO_COMPACT_PERCENT_ENV.to_owned(), "75".to_owned()),
                (MAX_OUTPUT_TOKENS_ENV.to_owned(), "8192".to_owned())
            ]
        );
    }

    #[test]
    fn constructs_a_basic_non_persistent_connection_test() {
        let launcher = ClaudeLauncher::parse(
            "omlx launch claude",
            Some("test-model".to_owned()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let command = build_connection_test_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            ConnectionTestMode::Basic,
        );

        assert_eq!(command.program, "omlx");
        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--model", "test-model"])
        );
        assert!(command.args.iter().any(|arg| arg == "--print"));
        assert!(
            command
                .args
                .iter()
                .any(|arg| arg == "--no-session-persistence")
        );
        assert!(
            command
                .args
                .last()
                .is_some_and(|prompt| prompt.contains(CONNECTION_TEST_MARKER))
        );
        assert!(!command.args.iter().any(|arg| arg == "--session-id"));
        assert!(!command.accepts_stream_messages);
    }

    #[test]
    fn constructs_a_bounded_agentic_connection_test() {
        let launcher = ClaudeLauncher::parse(
            "claude",
            Some("test-model".to_owned()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let command = build_connection_test_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            ConnectionTestMode::Agentic,
        );

        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--output-format", "stream-json"])
        );
        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--max-turns", "3"])
        );
        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--tools", "Bash"])
        );
        assert!(command.args.iter().any(|arg| arg == "--verbose"));
        assert!(
            command
                .args
                .last()
                .is_some_and(|prompt| prompt.contains(CONNECTION_TOOL_MARKER))
        );
    }

    #[test]
    fn parses_a_machine_readable_connection_test_response() {
        let output = ProcessOutput {
            success: true,
            code: Some(0),
            stdout: format!(r#"{{"is_error":false,"result":"{CONNECTION_TEST_MARKER}"}}"#),
            stderr: String::new(),
        };
        assert_eq!(
            parse_connection_test_output(&output, ConnectionTestMode::Basic).unwrap(),
            CONNECTION_TEST_MARKER
        );

        let completed_without_text = ProcessOutput {
            success: true,
            code: Some(0),
            stdout: r#"{"is_error":false,"subtype":"success","terminal_reason":"completed","stop_reason":"end_turn","result":""}"#.to_owned(),
            stderr: String::new(),
        };
        let completed_error =
            parse_connection_test_output(&completed_without_text, ConnectionTestMode::Basic)
                .unwrap_err();
        assert!(
            completed_error
                .to_string()
                .contains("transport succeeded, but response compatibility failed")
        );
        assert!(completed_error.to_string().contains(CONNECTION_TEST_MARKER));

        let unexplained_empty = ProcessOutput {
            success: true,
            code: Some(0),
            stdout: r#"{"is_error":false,"result":""}"#.to_owned(),
            stderr: String::new(),
        };
        assert!(
            parse_connection_test_output(&unexplained_empty, ConnectionTestMode::Basic)
                .unwrap_err()
                .to_string()
                .contains("unexplained empty model response")
        );

        let error = ProcessOutput {
            success: true,
            code: Some(0),
            stdout: r#"{"is_error":true,"result":"authentication failed"}"#.to_owned(),
            stderr: String::new(),
        };
        assert!(
            parse_connection_test_output(&error, ConnectionTestMode::Basic)
                .unwrap_err()
                .to_string()
                .contains("authentication failed")
        );

        let failed_stream = ProcessOutput {
            success: false,
            code: Some(1),
            stdout: r#"{"type":"assistant","message":{"content":[{"type":"text","text":"API Error: provider rejected tool result"}]}}"#.to_owned(),
            stderr: "[claude-code:unrecognized_model] custom/model".to_owned(),
        };
        let failed_error =
            parse_connection_test_output(&failed_stream, ConnectionTestMode::Agentic)
                .unwrap_err()
                .to_string();
        assert!(failed_error.contains("Claude API error: provider rejected tool result"));
        assert!(!failed_error.contains("unrecognized_model"));
    }

    #[test]
    fn validates_an_agentic_connection_tool_round_trip() {
        let output = ProcessOutput {
            success: true,
            code: Some(0),
            stdout: format!(
                concat!(
                    r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Bash","input":{{"command":"printf '{tool}\\n'"}}}}]}}}}"#,
                    "\n",
                    r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","content":"{tool}"}}]}}}}"#,
                    "\n",
                    r#"{{"type":"result","is_error":false,"result":"{result}"}}"#
                ),
                tool = CONNECTION_TOOL_MARKER,
                result = CONNECTION_TEST_MARKER,
            ),
            stderr: String::new(),
        };

        assert_eq!(
            parse_connection_test_output(&output, ConnectionTestMode::Agentic).unwrap(),
            CONNECTION_TEST_MARKER
        );

        let missing_result = ProcessOutput {
            stdout: output.stdout.lines().next().unwrap().to_owned()
                + &format!(
                    "\n{{\"type\":\"result\",\"is_error\":false,\"result\":\"{CONNECTION_TEST_MARKER}\"}}"
                ),
            ..output
        };
        assert!(
            parse_connection_test_output(&missing_result, ConnectionTestMode::Agentic)
                .unwrap_err()
                .to_string()
                .contains("no tool result reached")
        );
    }

    #[test]
    fn transcript_cursor_reports_only_api_errors_appended_after_capture() {
        use std::{fs::OpenOptions, io::Write as _};

        let session_uuid = Uuid::new_v4();
        let session_id = SessionId::new(session_uuid.to_string());
        let config_dir = std::env::temp_dir().join(format!("opsx-transcript-{session_id}"));
        let project_dir = config_dir.join("projects/project");
        fs::create_dir_all(&project_dir).unwrap();
        let transcript = project_dir.join(format!("{session_id}.jsonl"));
        fs::write(
            &transcript,
            concat!(
                r#"{"type":"assistant","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"API Error: stale"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        let mut launcher = ClaudeLauncher::parse("claude", None, None, None, None, None).unwrap();
        launcher.environment.push(LauncherEnvironment {
            name: CLAUDE_CONFIG_DIR_ENV.to_owned(),
            value: config_dir.display().to_string(),
            redacted: false,
        });
        let cursor = TranscriptCursor::capture(Path::new("/repo"), &launcher, &session_id);
        assert_eq!(cursor.latest_api_error(), None);

        writeln!(
            OpenOptions::new().append(true).open(&transcript).unwrap(),
            r#"{{"type":"assistant","isApiErrorMessage":true,"message":{{"content":[{{"type":"text","text":"API Error: provider rejected tool result"}}]}}}}"#
        )
        .unwrap();
        assert_eq!(
            cursor.latest_api_error().as_deref(),
            Some("provider rejected tool result")
        );
        let surfaced = claude_stage_failure(
            &ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "[claude-code:unrecognized_model] custom/model".to_owned(),
            },
            &cursor,
        )
        .to_string();
        assert!(surfaced.contains("Claude API error: provider rejected tool result"));
        assert!(surfaced.contains("Secondary Claude CLI diagnostic"));
        assert!(surfaced.contains("unrecognized_model"));

        fs::remove_dir_all(config_dir).unwrap();
    }

    #[test]
    fn adds_stage_schema_to_unattended_command() {
        let launcher = ClaudeLauncher::parse("claude", None, None, None, None, None).unwrap();
        let schema = StageProtocol::Verify.json_schema();
        let command = build_claude_command(
            Path::new("/repo"),
            &launcher,
            "auto",
            &SessionMode::New {
                id: SessionId::new(Uuid::nil().to_string()),
                name: None,
            },
            "verify",
            ClaudeOutputFormat::Json,
            Some(schema),
        );
        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--json-schema", schema])
        );
    }

    #[test]
    fn worker_protocol_accepts_too_large_without_weakening_strict_stages() {
        let schema = StageProtocol::Worker.json_schema();
        assert!(schema.contains(r#"["READY","TOO_LARGE","BLOCKED","INCOMPLETE"]"#));
        assert!(!StageProtocol::Ready.json_schema().contains("TOO_LARGE"));
        assert!(!StageProtocol::Verify.json_schema().contains("TOO_LARGE"));
        let prompt = stage_prompt("/explore-unattended", "inspect it", StageProtocol::Worker);
        assert!(prompt.contains("READY, TOO_LARGE, BLOCKED, or INCOMPLETE"));
    }

    #[test]
    fn worker_and_verify_prompts_require_real_tests_outside_the_sandbox_when_needed() {
        for protocol in [
            StageProtocol::Worker,
            StageProtocol::Verify,
            StageProtocol::TerminalReview,
        ] {
            let prompt = stage_prompt("/opsx:apply", "change", protocol);
            assert!(prompt.contains("sandbox prevents a required project build or test"));
            assert!(prompt.contains("permission controls actually provided by this runtime"));
            assert!(!prompt.contains("dangerouslyDisableSandbox"));
            assert!(prompt.contains("If no permitted native override is available"));
            assert!(prompt.contains("Do not rewrite production code or tests"));
            assert!(prompt.contains("synthetic or weaker coverage"));
        }

        let verify = stage_prompt("/opsx:verify", "change", StageProtocol::Verify);
        assert!(verify.contains("must not return VERIFIED"));

        let terminal = stage_prompt("", "review", StageProtocol::TerminalReview);
        assert!(terminal.contains("terminal acceptance review must not return READY"));

        let propose = stage_prompt("/propose-unattended", "change", StageProtocol::Propose);
        assert!(!propose.contains("PROJECT TEST EXECUTION POLICY"));
    }

    #[test]
    fn shared_result_instructions_do_not_assume_a_schema_is_supplied() {
        for protocol in [
            StageProtocol::Ready,
            StageProtocol::Worker,
            StageProtocol::Propose,
            StageProtocol::Verify,
            StageProtocol::Frontier,
            StageProtocol::TerminalReview,
        ] {
            let prompt = stage_prompt("", "assigned work", protocol);
            assert!(prompt.contains("If this invocation supplies a structured result schema"));
            assert!(
                prompt.contains(
                    "A backend without a supplied schema must use the text result protocol"
                )
            );
            assert!(prompt.contains(protocol.terminal_values()));
            assert!(prompt.contains("OPSX_STATUS: <value>"));
            assert!(!prompt.contains("Return the supplied structured output"));
        }
    }

    #[test]
    fn every_stage_gets_the_same_supplied_input_precedence() {
        for protocol in [
            StageProtocol::Worker,
            StageProtocol::Ready,
            StageProtocol::Verify,
            StageProtocol::Propose,
            StageProtocol::Frontier,
            StageProtocol::TerminalReview,
        ] {
            let prompt = stage_prompt("", "assigned work", protocol);
            assert!(prompt.contains(crate::authority::GUIDANCE.trim()));
            assert!(!prompt.contains(crate::authority::PLACEHOLDER));
        }
    }

    #[test]
    fn every_stage_prompt_includes_the_qwen36_confusion_incident() {
        for protocol in [
            StageProtocol::Worker,
            StageProtocol::Ready,
            StageProtocol::Verify,
            StageProtocol::Propose,
            StageProtocol::Frontier,
            StageProtocol::TerminalReview,
        ] {
            let prompt = stage_prompt("/opsx:apply", "change", protocol);
            assert!(prompt.contains("KNOWN MODEL-SPECIFIC CONFUSIONS"));
            assert!(prompt.contains("qwen3.6-openspec-duplicated-s"));
            assert!(prompt.contains("observed with Qwen3.6"));
            assert!(prompt.contains("Spell the product name exactly `OpenSpec`"));
            assert!(prompt.contains("exactly one `s` and two `p`"));
            assert!(prompt.contains("before repository writes and Git commits"));
        }
    }

    #[test]
    fn proposal_protocol_accepts_done_and_too_large_without_weakening_other_stages() {
        let schema = StageProtocol::Propose.json_schema();
        assert!(schema.contains(r#"["READY","DONE","TOO_LARGE","BLOCKED","INCOMPLETE"]"#));
        assert!(!StageProtocol::Ready.json_schema().contains("DONE"));
        let prompt = stage_prompt("/propose-unattended", "finish it", StageProtocol::Propose);
        assert!(prompt.contains("READY, DONE, TOO_LARGE, BLOCKED, or INCOMPLETE"));
    }

    #[test]
    fn frontier_protocol_excludes_ready() {
        let schema = StageProtocol::Frontier.json_schema();
        assert!(schema.contains(r#"["REPLANNED","BLOCKED","INCOMPLETE"]"#));
        assert!(!schema.contains("READY"));
        assert_eq!(
            parse_status_value("replanned"),
            Some(StageSignal::Replanned)
        );
        let prompt = stage_prompt("", "subdivide it", StageProtocol::Frontier);
        assert!(prompt.contains("REPLANNED, BLOCKED, or INCOMPLETE"));
    }

    #[test]
    fn terminal_review_protocol_accepts_ready_replanned_or_blocked() {
        let schema = StageProtocol::TerminalReview.json_schema();
        assert!(schema.contains(r#"["READY","REPLANNED","BLOCKED","INCOMPLETE"]"#));
        let prompt = stage_prompt("", "review it", StageProtocol::TerminalReview);
        assert!(prompt.contains("READY, REPLANNED, BLOCKED, or INCOMPLETE"));
    }

    #[test]
    fn parses_terminal_markers_from_last_matching_line() {
        assert_eq!(
            parse_signal("details\nOPSX_STATUS: RETRY"),
            Some(StageSignal::Retry)
        );
        assert_eq!(
            parse_signal("OPSX_STATUS: READY\nmore\nOPSX_STATUS: BLOCKED"),
            Some(StageSignal::Blocked)
        );
        assert_eq!(parse_signal("ordinary prose"), None);
        assert_eq!(
            parse_signal("No work remains\nOPSX_STATUS: DONE"),
            Some(StageSignal::Done)
        );
        assert_eq!(
            parse_signal("Needs decomposition\nOPSX_STATUS: TOO_LARGE"),
            Some(StageSignal::TooLarge)
        );
        assert_eq!(parse_signal("OPSX_STATUS: NOT_DONE"), None);
        assert_eq!(parse_signal("`OPSX_STATUS: DONE`"), None);
        assert_eq!(
            parse_signal("OSPX_STATUS: READY"),
            Some(StageSignal::Ready),
            "legacy status spelling remains readable"
        );
    }

    #[test]
    fn structured_and_streaming_claude_outputs_retain_review_reports() {
        let report: Value =
            serde_json::from_str(include_str!("../tests/fixtures/review-report.json")).unwrap();
        for encoded in [false, true] {
            let structured = serde_json::json!({"opsx_status":"VERIFIED", "summary":"reviewed", "review":report});
            let output = serde_json::json!({"type":"result", "session_id":"review-session", "structured_output":if encoded { Value::String(structured.to_string()) } else { structured }}).to_string();
            for result in [
                parse_claude_output(&output),
                parse_claude_stream_output(&output, None),
            ] {
                let result = result.unwrap();
                assert_eq!(result.signal, StageSignal::Verified);
                assert_eq!(result.review.unwrap().areas[0].id, "required-outcome");
            }
        }
    }

    #[test]
    fn parses_terminal_result_from_a_jsonl_stream() {
        let stdout = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\"}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Working\"}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"session-1\",\"result\":\"Done\\nOPSX_STATUS: VERIFIED\"}\n"
        );
        let parsed = parse_claude_stream_output(stdout, None).unwrap();
        assert_eq!(parsed.signal, StageSignal::Verified);
        assert_eq!(parsed.session_id.as_deref(), Some("session-1"));
    }

    #[test]
    fn parses_structured_result_without_terminal_marker() {
        let stdout = r#"{"type":"result","subtype":"success","session_id":"session-2","result":"{\"opsx_status\":\"READY\",\"summary\":\"Proposal complete\"}","structured_output":{"opsx_status":"READY","summary":"Proposal complete"}}"#;
        let parsed = parse_claude_output(stdout).unwrap();
        assert_eq!(parsed.signal, StageSignal::Ready);
        assert_eq!(parsed.text, "Proposal complete");
        assert_eq!(parsed.session_id.as_deref(), Some("session-2"));
    }

    #[test]
    fn parses_structured_done_result() {
        let stdout = r#"{"type":"result","subtype":"success","session_id":"session-done","result":"structured response","structured_output":{"opsx_status":"DONE","summary":"No remaining slice"}}"#;
        let parsed = parse_claude_output(stdout).unwrap();
        assert_eq!(parsed.signal, StageSignal::Done);
        assert_eq!(parsed.text, "No remaining slice");
    }

    #[test]
    fn parses_structured_too_large_result() {
        let stdout = r#"{"type":"result","subtype":"success","session_id":"session-large","result":"structured response","structured_output":{"opsx_status":"TOO_LARGE","summary":"Split parser and backend work"}}"#;
        let parsed = parse_claude_output(stdout).unwrap();
        assert_eq!(parsed.signal, StageSignal::TooLarge);
        assert_eq!(parsed.text, "Split parser and backend work");
    }

    #[test]
    fn classifies_missing_terminal_results_for_targeted_recovery() {
        let json_error = parse_claude_output(
            r#"{"type":"result","subtype":"success","result":"Archive complete"}"#,
        )
        .unwrap_err();
        assert!(is_missing_terminal_result(&json_error));

        let stream_error = parse_claude_stream_output(
            "{\"type\":\"assistant\",\"message\":{\"content\":[]}}\n",
            None,
        )
        .unwrap_err();
        assert!(is_missing_terminal_result(&stream_error));

        let reported_error =
            parse_claude_output(r#"{"type":"result","is_error":true,"result":"upstream failed"}"#)
                .unwrap_err();
        assert!(!is_missing_terminal_result(&reported_error));
    }

    #[test]
    fn missing_stream_result_includes_the_last_assistant_response() {
        let stdout = concat!(
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"The test is flaky. I need to repair the synchronization next.\"}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"\",\"structured_output\":null}\n"
        );

        let error = parse_claude_stream_output(stdout, None).unwrap_err();

        assert!(is_missing_terminal_result(&error));
        assert!(error.to_string().contains(
            "Last agent response: The test is flaky. I need to repair the synchronization next."
        ));
    }

    #[test]
    fn surfaces_api_errors_from_assistant_stream_events() {
        let stdout = concat!(
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"API Error: 402 This request would exceed your available credits given your current in-flight requests.\"}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"\",\"structured_output\":null}\n"
        );

        let error = parse_claude_stream_output(stdout, None).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Claude API error: 402 This request would exceed your available credits given your current in-flight requests."
        );
        assert!(!is_missing_terminal_result(&error));
    }

    #[test]
    fn surfaces_api_errors_from_non_stream_results() {
        let error = parse_claude_output(
            r#"{"type":"result","subtype":"success","result":"API Error: 429 Rate limit exceeded","structured_output":null}"#,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Claude API error: 429 Rate limit exceeded"
        );
        assert!(!is_missing_terminal_result(&error));
    }

    #[test]
    fn parses_legacy_structured_status_spelling() {
        let stdout = r#"{"type":"result","subtype":"success","session_id":"legacy","result":"structured response","structured_output":{"ospx_status":"READY","summary":"Compatible"}}"#;
        let parsed = parse_claude_output(stdout).unwrap();
        assert_eq!(parsed.signal, StageSignal::Ready);
        assert_eq!(parsed.text, "Compatible");
    }

    #[test]
    fn parses_structured_result_from_jsonl_stream() {
        let stdout = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\"}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"session-3\",\"result\":\"structured response\",\"structured_output\":{\"opsx_status\":\"VERIFIED\",\"summary\":\"Checks passed\"}}\n"
        );
        let parsed = parse_claude_stream_output(stdout, None).unwrap();
        assert_eq!(parsed.signal, StageSignal::Verified);
        assert_eq!(parsed.text, "Checks passed");
        assert_eq!(parsed.session_id.as_deref(), Some("session-3"));
    }

    #[test]
    fn ignores_a_later_compact_result_when_parsing_the_stage_result() {
        let stdout = concat!(
            "{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"session-4\",\"result\":\"stage response\",\"structured_output\":{\"opsx_status\":\"READY\",\"summary\":\"Proposal complete\"}}\n",
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"compact_metadata\":{\"trigger\":\"manual\",\"pre_tokens\":24000}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"session-4\",\"result\":\"Compacted\",\"structured_output\":null}\n"
        );
        let parsed = parse_claude_stream_output(stdout, None).unwrap();
        assert_eq!(parsed.signal, StageSignal::Ready);
        assert_eq!(parsed.text, "Proposal complete");
        assert_eq!(parsed.session_id.as_deref(), Some("session-4"));
    }

    #[test]
    fn detects_success_result_that_stopped_at_the_output_limit() {
        let output = ProcessOutput {
            success: true,
            code: Some(0),
            stdout: r#"{"type":"result","subtype":"success","stop_reason":"max_tokens","session_id":"session-5","result":"unfinished"}"#.to_owned(),
            stderr: String::new(),
        };
        assert!(output_hit_token_limit(&output));
    }

    #[test]
    fn detects_max_output_token_api_failures() {
        let output = ProcessOutput {
            success: false,
            code: Some(1),
            stdout: r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["max_output_tokens"],"session_id":"session-6"}"#.to_owned(),
            stderr: String::new(),
        };
        assert!(output_hit_token_limit(&output));
    }

    #[test]
    fn detects_claude_codes_configured_output_maximum_error() {
        let output = ProcessOutput {
            success: false,
            code: Some(1),
            stdout: r#"{"is_error":true,"stop_reason":"stop_sequence","subtype":"success","result":"API Error: Claude's response exceeded the 64 output token maximum. To configure this behavior, set the CLAUDE_CODE_MAX_OUTPUT_TOKENS environment variable."}"#.to_owned(),
            stderr: String::new(),
        };
        assert!(output_hit_token_limit(&output));
    }

    #[test]
    fn does_not_retry_a_recovered_api_limit_after_a_terminal_result() {
        let output = ProcessOutput {
            success: true,
            code: Some(0),
            stdout: concat!(
                "{\"type\":\"system\",\"subtype\":\"api_retry\",\"error\":\"max_output_tokens\"}\n",
                "{\"type\":\"result\",\"subtype\":\"success\",\"stop_reason\":\"end_turn\",\"structured_output\":{\"opsx_status\":\"READY\",\"summary\":\"done\"}}\n"
            )
            .to_owned(),
            stderr: String::new(),
        };
        assert!(!output_hit_token_limit(&output));
    }

    #[test]
    fn retries_when_an_injected_turn_hits_the_limit_after_a_stage_result() {
        let output = ProcessOutput {
            success: true,
            code: Some(0),
            stdout: concat!(
                "{\"type\":\"result\",\"subtype\":\"success\",\"structured_output\":{\"opsx_status\":\"READY\",\"summary\":\"initial turn\"}}\n",
                "{\"type\":\"result\",\"subtype\":\"success\",\"stop_reason\":\"max_tokens\",\"result\":\"unfinished follow-up\"}\n"
            )
            .to_owned(),
            stderr: String::new(),
        };
        assert!(output_hit_token_limit(&output));
    }

    #[test]
    fn continuation_prompt_preserves_the_stage_protocol() {
        let prompt = output_limit_continuation_prompt(StageProtocol::Verify);
        assert!(prompt.contains("Continue the same phase"));
        assert!(prompt.contains("VERIFIED, RETRY, BLOCKED, or INCOMPLETE"));
    }

    #[test]
    fn incomplete_worker_prompt_requires_actual_tool_use() {
        let prompt = incomplete_stage_continuation_prompt(StageProtocol::Worker);
        assert!(prompt.contains("continue the same phase"));
        assert!(prompt.contains("actual tools"));
        assert!(prompt.contains("READY, TOO_LARGE, BLOCKED, or INCOMPLETE"));
    }

    #[test]
    fn incomplete_verify_prompt_reports_findings_instead_of_repairing() {
        let prompt = incomplete_stage_continuation_prompt(StageProtocol::Verify);
        assert!(prompt.contains("Continue verification only"));
        assert!(prompt.contains("do not repair or modify"));
        assert!(prompt.contains("Return RETRY only for a blocking finding under that policy"));
        assert!(
            prompt.contains("ordinary context reviews apply the anti-Karen materiality threshold")
        );
        assert!(prompt.contains("supplied-contract reviews enforce their source obligations"));
        assert!(prompt.contains("VERIFIED, RETRY, BLOCKED, or INCOMPLETE"));
    }

    #[test]
    fn missing_result_recovery_is_limited_to_worker_and_verify_phases() {
        assert!(supports_incomplete_stage_recovery(StageProtocol::Worker));
        assert!(supports_incomplete_stage_recovery(StageProtocol::Verify));
        assert!(!supports_incomplete_stage_recovery(StageProtocol::Ready));
        assert!(!supports_incomplete_stage_recovery(StageProtocol::Propose));
        assert!(!supports_incomplete_stage_recovery(StageProtocol::Frontier));
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_worker_recovery_compacts_and_resumes_the_same_session() {
        let directory =
            std::env::temp_dir().join(format!("ospx-incomplete-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let state = directory.join("count");
        let script = directory.join("fake-claude.sh");
        let source = r#"
state='__STATE__'
if [ -f "$state" ]; then count=$(sed -n '1p' "$state"); else count=0; fi
case "$count" in
  0) printf '%s\n' '{"is_error":false,"stop_reason":"end_turn","session_id":"00000000-0000-0000-0000-000000000000","result":"I need to make the fix next.","structured_output":null}' ;;
  1) printf '%s\n' 'compacted' ;;
  *) printf '%s\n' '{"is_error":false,"stop_reason":"end_turn","session_id":"00000000-0000-0000-0000-000000000000","result":"done","structured_output":{"opsx_status":"READY","summary":"continued successfully"}}' ;;
esac
printf '%s\n' "$((count + 1))" > "$state"
"#
        .replace("__STATE__", &state.display().to_string());
        std::fs::write(&script, source).unwrap();

        let launcher = shell_launcher(&script);
        let ui = QuietUi;
        let client = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 3, &ui);
        let result = client
            .invoke(
                SessionMode::New {
                    id: SessionId::new(Uuid::nil().to_string()),
                    name: None,
                },
                "do the work",
                "Fake Claude worker stage",
                StageProtocol::Worker,
            )
            .unwrap();

        assert_eq!(result.signal, StageSignal::Ready);
        assert_eq!(result.text, "continued successfully");
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), "3");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn explicit_incomplete_continues_once_without_compaction_and_keeps_blockers_terminal() {
        for (protocol, first, second, turns, expected) in [
            (
                StageProtocol::Worker,
                "INCOMPLETE",
                "READY",
                2,
                Some(StageSignal::Ready),
            ),
            (
                StageProtocol::Verify,
                "INCOMPLETE",
                "VERIFIED",
                2,
                Some(StageSignal::Verified),
            ),
            (
                StageProtocol::Verify,
                "INCOMPLETE",
                "INCOMPLETE",
                2,
                Some(StageSignal::Incomplete),
            ),
            (
                StageProtocol::Ready,
                "INCOMPLETE",
                "READY",
                2,
                Some(StageSignal::Ready),
            ),
            (StageProtocol::Worker, "INCOMPLETE", "INCOMPLETE", 2, None),
            (
                StageProtocol::Worker,
                "BLOCKED",
                "READY",
                1,
                Some(StageSignal::Blocked),
            ),
        ] {
            let directory = std::env::temp_dir().join(format!("opsx-status-{}", Uuid::new_v4()));
            fs::create_dir_all(&directory).unwrap();
            let script = directory.join("agent.sh");
            fs::write(&script, format!(r#"
printf '%s\n' "$@" >> arguments
if [ ! -f partial-work ]; then
    printf 'existing audit result\n' > partial-work
    status={first}
else
    status={second}
fi
printf 'call\n' >> calls
printf '{{"type":"result","subtype":"success","session_id":"00000000-0000-0000-0000-000000000000","structured_output":{{"opsx_status":"%s","summary":"Audits pending; no external input needed"}}}}\n' "$status"
"#)).unwrap();
            let launcher = shell_launcher(&script);
            let ui = crate::usage::tests::RecordingUi::default();
            let backend = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 0, &ui)
                .with_provider_retries(0);
            let result = backend.invoke(
                SessionMode::New {
                    id: SessionId::new(Uuid::nil().to_string()),
                    name: None,
                },
                &stage_prompt("", "Finish acceptance", protocol),
                "acceptance",
                protocol,
            );
            if let Some(signal) = expected {
                assert_eq!(result.unwrap().signal, signal);
            } else {
                let error = result.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("remains INCOMPLETE after one continuation")
                );
                assert!(!error.is::<WorkerEscalationRequested>());
            }
            assert_eq!(
                fs::read_to_string(directory.join("calls"))
                    .unwrap()
                    .lines()
                    .count(),
                turns
            );
            assert_eq!(
                fs::read_to_string(directory.join("partial-work")).unwrap(),
                "existing audit result\n"
            );
            let args = fs::read_to_string(directory.join("arguments")).unwrap();
            assert!(!args.contains("/compact"));
            assert_eq!(args.matches("--session-id").count(), 1);
            assert_eq!(
                args.matches("--resume\n00000000-0000-0000-0000-000000000000")
                    .count(),
                turns - 1
            );
            assert!(args.contains("wait using the runtime's tools"));
            if protocol == StageProtocol::Verify && turns == 2 {
                assert!(args.contains("Continue verification only: do not repair or modify"));
            }
            let records = ui.records.lock().unwrap();
            assert_eq!(records.len(), turns);
            assert_eq!(records[0].outcome, first.to_ascii_lowercase());
            assert!(
                records
                    .iter()
                    .all(|record| record.invocation_id == records[0].invocation_id)
            );
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn apply_and_repair_use_watchdog_while_other_stages_keep_their_deadline() {
        use crate::{
            operating_policy::{Policy, Run},
            usage::tests::RecordingUi,
        };
        for stage in ["Apply", "Repair", "Explore", "Propose", "Verify"] {
            let directory =
                std::env::temp_dir().join(format!("opsx-stage-deadline-{}", Uuid::new_v4()));
            fs::create_dir_all(&directory).unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&directory)
                    .status()
                    .unwrap()
                    .success()
            );
            let script = directory.join("agent.sh");
            fs::write(&script, r#"
IFS= read -r prompt
sleep 0.15
if [ -f first-finished ]; then status=READY; else touch first-finished; status=INCOMPLETE; fi
printf '{"type":"result","subtype":"success","structured_output":{"opsx_status":"%s","summary":"continued work"}}\n' "$status"
"#).unwrap();
            let ui = RecordingUi::default();
            *ui.stage_override.lock().unwrap() = Some(stage.into());
            let run = Run::new(
                &directory,
                Policy {
                    max_request_seconds: 2,
                    ..Policy::default()
                },
                &ui,
            )
            .unwrap();
            ui.set_operating_policy(std::sync::Arc::new(run.open(None).unwrap()))
                .unwrap();
            let launcher = shell_launcher(&script);
            let backend = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 0, &ui)
                .with_stage_timeout(Duration::from_millis(40));
            let result = backend.invoke(
                SessionMode::New {
                    id: SessionId::new(Uuid::new_v4().to_string()),
                    name: None,
                },
                "Finish assigned work",
                stage,
                StageProtocol::Worker,
            );
            if matches!(stage, "Apply" | "Repair") {
                assert_eq!(result.unwrap().signal, StageSignal::Ready, "{stage}");
                assert_eq!(ui.records.lock().unwrap().len(), 2, "{stage}");
            } else {
                let error = result.unwrap_err();
                assert!(
                    error.is::<WorkerEscalationRequested>(),
                    "{stage}: {error:#}"
                );
            }
            drop(backend);
            drop(ui);
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn watchdog_still_stops_stalled_apply_and_repair() {
        use crate::{
            operating_policy::{Policy, Run},
            usage::tests::RecordingUi,
        };
        for stage in ["Apply", "Repair"] {
            let directory =
                std::env::temp_dir().join(format!("opsx-stalled-stage-{}", Uuid::new_v4()));
            fs::create_dir_all(&directory).unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&directory)
                    .status()
                    .unwrap()
                    .success()
            );
            let script = directory.join("agent.sh");
            fs::write(&script, "IFS= read -r prompt\nsleep 10\n").unwrap();
            let ui = RecordingUi::default();
            *ui.stage_override.lock().unwrap() = Some(stage.into());
            let run = Run::new(
                &directory,
                Policy {
                    max_request_seconds: 1,
                    ..Policy::default()
                },
                &ui,
            )
            .unwrap();
            ui.set_operating_policy(std::sync::Arc::new(run.open(None).unwrap()))
                .unwrap();
            let launcher = shell_launcher(&script);
            let backend = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 0, &ui)
                .with_stage_timeout(Duration::from_millis(40));
            let error = backend
                .invoke(
                    SessionMode::New {
                        id: SessionId::new(Uuid::new_v4().to_string()),
                        name: None,
                    },
                    "Finish assigned work",
                    stage,
                    StageProtocol::Worker,
                )
                .unwrap_err();
            assert!(
                crate::operating_policy::is_stop(&error),
                "{stage}: {error:#}"
            );
            assert_eq!(
                ui.records.lock().unwrap()[0].outcome,
                "policy_stop_incomplete"
            );
            drop(backend);
            drop(ui);
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn pending_check_can_extend_a_request_until_its_wait_and_other_evidence_expire() {
        use crate::{
            operating_policy::{Policy, Run},
            usage::tests::RecordingUi,
        };
        for stage in ["Apply", "Repair"] {
            // The harness returns its result after 1.3s. Either the request's
            // original allowance or a still-valid tool wait can cover it.
            for (request_seconds, wait_ms, completes) in
                [(1, 3000, true), (3, 300, true), (1, 300, false)]
            {
                let directory =
                    std::env::temp_dir().join(format!("opsx-pending-check-{}", Uuid::new_v4()));
                fs::create_dir_all(&directory).unwrap();
                assert!(
                    std::process::Command::new("git")
                        .args(["init", "-q"])
                        .current_dir(&directory)
                        .status()
                        .unwrap()
                        .success()
                );
                let script = directory.join("agent.sh");
                fs::write(&script, format!(r#"
IFS= read -r prompt
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"check","name":"Bash","input":{{"command":"go test ./native","timeout":{wait_ms}}}}}]}}}}'
sleep 1.3
printf '%s\n' '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"check","content":"ok","is_error":false}}]}}}}'
printf '%s\n' '{{"type":"result","subtype":"success","structured_output":{{"opsx_status":"READY","summary":"bounded check completed"}}}}'
"#)).unwrap();
                let ui = RecordingUi::default();
                *ui.stage_override.lock().unwrap() = Some(stage.into());
                let run = Run::new(
                    &directory,
                    Policy {
                        max_request_seconds: request_seconds,
                        request_progress_grace_seconds: Some(1),
                        ..Policy::default()
                    },
                    &ui,
                )
                .unwrap();
                ui.set_operating_policy(std::sync::Arc::new(run.open(None).unwrap()))
                    .unwrap();
                let launcher = shell_launcher(&script);
                let backend =
                    ClaudeBackend::new(&directory, &launcher, "auto", false, None, 0, &ui)
                        .with_stage_timeout(Duration::from_millis(40));
                let started = Instant::now();
                let result = backend.invoke(
                    SessionMode::New {
                        id: SessionId::new(Uuid::new_v4().to_string()),
                        name: None,
                    },
                    "Complete the bounded check",
                    stage,
                    StageProtocol::Worker,
                );
                if completes {
                    assert_eq!(result.unwrap().signal, StageSignal::Ready);
                    assert!(ui.records.lock().unwrap()[0].elapsed_ms > 1000);
                } else {
                    assert!(crate::operating_policy::is_stop(&result.unwrap_err()));
                    assert!(started.elapsed() < Duration::from_secs(3));
                }
                drop(backend);
                drop(ui);
                fs::remove_dir_all(directory).unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_continuation_keeps_the_original_stage_deadline() {
        let directory =
            std::env::temp_dir().join(format!("opsx-incomplete-deadline-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let script = directory.join("agent.sh");
        fs::write(&script, r#"
IFS= read -r prompt
printf 'call\n' >> calls
sleep 0.7
if [ -f first-finished ]; then status=READY; else touch first-finished; status=INCOMPLETE; fi
printf '{"type":"result","subtype":"success","structured_output":{"opsx_status":"%s","summary":"pending audit"}}\n' "$status"
"#).unwrap();
        let launcher = shell_launcher(&script);
        let backend = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 0, &QuietUi)
            .with_stage_timeout(Duration::from_secs(1));
        let error = backend
            .invoke(
                SessionMode::New {
                    id: SessionId::new(Uuid::nil().to_string()),
                    name: None,
                },
                "Finish acceptance",
                "acceptance",
                StageProtocol::Worker,
            )
            .unwrap_err();
        assert!(error.is::<WorkerEscalationRequested>(), "{error:#}");
        assert_eq!(
            fs::read_to_string(directory.join("calls"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_non_worker_result_is_not_retried() {
        let directory =
            std::env::temp_dir().join(format!("ospx-incomplete-ready-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let state = directory.join("count");
        let script = directory.join("fake-claude.sh");
        let source = r#"
state='__STATE__'
if [ -f "$state" ]; then count=$(sed -n '1p' "$state"); else count=0; fi
printf '%s\n' '{"is_error":false,"stop_reason":"end_turn","result":"unfinished","structured_output":null}'
printf '%s\n' "$((count + 1))" > "$state"
"#
        .replace("__STATE__", &state.display().to_string());
        std::fs::write(&script, source).unwrap();

        let launcher = shell_launcher(&script);
        let ui = QuietUi;
        let client = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 3, &ui);
        let error = client
            .invoke(
                SessionMode::New {
                    id: SessionId::new(Uuid::nil().to_string()),
                    name: None,
                },
                "do the work",
                "Fake Claude milestone stage",
                StageProtocol::Ready,
            )
            .unwrap_err();

        assert!(is_missing_terminal_result(&error));
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), "1");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn classifies_only_temporary_api_failures_for_retry() {
        assert!(api_error_is_transient(
            "Request rejected (429) · Provider returned error"
        ));
        assert!(api_error_is_transient("service overloaded"));
        assert!(api_error_is_transient("upstream returned HTTP 503"));
        assert!(api_error_is_transient("connection reset by peer"));
        assert!(!api_error_is_transient("authentication failed (401)"));
        assert!(!api_error_is_transient(
            "[claude-code:unrecognized_model] custom/model"
        ));
        assert!(!api_error_is_transient(
            "generation stopped after 500 output tokens"
        ));
    }

    #[test]
    fn provider_retry_delay_is_bounded() {
        assert_eq!(
            provider_retry_delay(Duration::from_secs(5), 1),
            Duration::from_secs(5)
        );
        assert_eq!(
            provider_retry_delay(Duration::from_secs(5), 2),
            Duration::from_secs(10)
        );
        assert_eq!(
            provider_retry_delay(Duration::from_secs(5), 3),
            Duration::from_secs(20)
        );
        assert_eq!(
            provider_retry_delay(Duration::from_secs(5), 4),
            Duration::from_secs(30)
        );
        assert_eq!(
            provider_retry_delay(Duration::from_secs(5), 20),
            Duration::from_secs(30)
        );
    }

    #[cfg(unix)]
    #[test]
    fn transient_provider_failure_resumes_the_same_session() {
        let directory = std::env::temp_dir().join(format!("ospx-provider-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let state = directory.join("count");
        let script = directory.join("fake-claude.sh");
        let source = r#"
state='__STATE__'
if [ -f "$state" ]; then count=$(sed -n '1p' "$state"); else count=0; fi
case "$count" in
  0) printf '%s\n' '{"type":"result","uuid":"first","total_cost_usd":0.01,"modelUsage":{"test-model":{"inputTokens":40,"outputTokens":5,"cacheReadInputTokens":20,"cacheCreationInputTokens":5}},"is_error":true,"session_id":"00000000-0000-0000-0000-000000000000","result":"API Error: Request rejected (429) · Provider returned error"}' ;;
  *) printf '%s\n' '{"type":"result","uuid":"second","total_cost_usd":0.03,"modelUsage":{"test-model":{"inputTokens":100,"outputTokens":10,"cacheReadInputTokens":20,"cacheCreationInputTokens":5}},"is_error":false,"session_id":"00000000-0000-0000-0000-000000000000","structured_output":{"opsx_status":"READY","summary":"continued after throttling"}}' ;;
esac
printf '%s\n' "$((count + 1))" > "$state"
"#
        .replace("__STATE__", &state.display().to_string());
        std::fs::write(&script, source).unwrap();

        let launcher = shell_launcher(&script);
        let ui = crate::usage::tests::RecordingUi::default();
        let mut client = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 3, &ui)
            .with_provider_retries(1);
        client.provider_retry_base_delay = Duration::ZERO;
        let result = client
            .invoke(
                SessionMode::New {
                    id: SessionId::new(Uuid::nil().to_string()),
                    name: None,
                },
                "do the work",
                "Fake Claude stage",
                StageProtocol::Ready,
            )
            .unwrap();

        assert_eq!(result.signal, StageSignal::Ready);
        assert_eq!(result.text, "continued after throttling");
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), "2");
        let records = ui.records.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].outcome, "provider_error");
        assert_eq!(records[0].tokens.input, Some(65));
        assert_eq!(records[1].tokens.input, Some(60));
        assert_eq!(records[1].attempt, 2);
        assert_eq!(records[0].invocation_id, records[1].invocation_id);
        assert_eq!(records[1].outcome, "ready");
        assert!((records[1].reported_cost_usd.unwrap() - 0.02).abs() < 1e-10);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn transient_provider_failure_stops_after_retry_limit() {
        let directory =
            std::env::temp_dir().join(format!("ospx-provider-limit-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let state = directory.join("count");
        let script = directory.join("fake-claude.sh");
        let source = r#"
state='__STATE__'
if [ -f "$state" ]; then count=$(sed -n '1p' "$state"); else count=0; fi
printf '%s\n' '{"is_error":true,"session_id":"00000000-0000-0000-0000-000000000000","result":"API Error: upstream returned HTTP 503"}'
printf '%s\n' "$((count + 1))" > "$state"
"#
        .replace("__STATE__", &state.display().to_string());
        std::fs::write(&script, source).unwrap();

        let launcher = shell_launcher(&script);
        let ui = QuietUi;
        let mut client = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 3, &ui)
            .with_provider_retries(2);
        client.provider_retry_base_delay = Duration::ZERO;
        let error = client
            .invoke(
                SessionMode::New {
                    id: SessionId::new(Uuid::nil().to_string()),
                    name: None,
                },
                "do the work",
                "Fake Claude stage",
                StageProtocol::Ready,
            )
            .unwrap_err();

        assert!(format!("{error:#}").contains("persisted after 2 recovery attempt(s)"));
        assert!(format!("{error:#}").contains("upstream returned HTTP 503"));
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), "3");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn output_limit_recovery_compacts_and_resumes_the_same_session() {
        let directory = std::env::temp_dir().join(format!("ospx-limit-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let state = directory.join("count");
        let script = directory.join("fake-claude.sh");
        let source = r#"
state='__STATE__'
if [ -f "$state" ]; then count=$(sed -n '1p' "$state"); else count=0; fi
case "$count" in
  0) printf '%s\n' '{"is_error":false,"stop_reason":"max_tokens","session_id":"00000000-0000-0000-0000-000000000000","result":"unfinished"}' ;;
  1) printf '%s\n' 'compacted' ;;
  *) printf '%s\n' '{"is_error":false,"stop_reason":"end_turn","session_id":"00000000-0000-0000-0000-000000000000","result":"done","structured_output":{"opsx_status":"READY","summary":"continued successfully"}}' ;;
esac
printf '%s\n' "$((count + 1))" > "$state"
"#
        .replace("__STATE__", &state.display().to_string());
        std::fs::write(&script, source).unwrap();

        let launcher = shell_launcher(&script);
        let ui = QuietUi;
        let client = ClaudeBackend::new(&directory, &launcher, "auto", false, None, 3, &ui);
        let result = client
            .invoke(
                SessionMode::New {
                    id: SessionId::new(Uuid::nil().to_string()),
                    name: None,
                },
                "do the work",
                "Fake Claude stage",
                StageProtocol::Ready,
            )
            .unwrap();

        assert_eq!(result.signal, StageSignal::Ready);
        assert_eq!(result.text, "continued successfully");
        assert_eq!(std::fs::read_to_string(&state).unwrap().trim(), "3");
        std::fs::remove_dir_all(directory).unwrap();
    }
}
