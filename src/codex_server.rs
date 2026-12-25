use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::{
    codex::CodexLauncher,
    process::{configure_stream_process, kill_stream_process},
    ui::Ui,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const COMPACTION_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug)]
pub(crate) struct CodexRequestError {
    method: String,
    error: Value,
}

impl CodexRequestError {
    pub(crate) fn diagnostic(&self) -> Value {
        json!({"source":"app-server-rpc", "method":self.method,"error":self.error})
    }

    pub(crate) fn is_missing_thread(&self, thread_id: &str) -> bool {
        self.method == "thread/resume"
            && self.error.get("code").and_then(Value::as_i64) == Some(-32600)
            && self.error.get("message").and_then(Value::as_str)
                == Some(format!("no rollout found for thread id {thread_id}").as_str())
    }
}

impl std::fmt::Display for CodexRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Codex App Server `{}` failed: {}",
            self.method,
            compact_json(&self.error)
        )
    }
}

impl std::error::Error for CodexRequestError {}

pub(crate) struct CodexServer {
    repo: std::path::PathBuf,
    launcher: CodexLauncher,
    client: Mutex<Option<CodexServerClient>>,
}

impl CodexServer {
    pub(crate) fn diagnostic(&self, thread: &str) -> Value {
        self.client
            .lock()
            .ok()
            .and_then(|c| c.clone())
            .map(|client| client.diagnostic(thread))
            .unwrap_or_else(|| json!({"available":false}))
    }

    pub(crate) fn new(repo: &std::path::Path, launcher: &CodexLauncher) -> Self {
        Self {
            repo: repo.to_path_buf(),
            launcher: launcher.clone(),
            client: Mutex::new(None),
        }
    }

    pub(crate) fn client<U: Ui>(&self, ui: &U) -> Result<CodexServerClient> {
        let mut client = self
            .client
            .lock()
            .map_err(|_| anyhow::anyhow!("Codex server state lock was poisoned"))?;
        if let Some(client) = client.as_ref() {
            return Ok(client.clone());
        }
        let started = CodexServerClient::start(&self.launcher, &self.repo, ui)?;
        *client = Some(started.clone());
        Ok(started)
    }
}

enum Incoming {
    Message(Value),
    Invalid(String),
    ReadError(String),
    Eof,
}

struct CodexClientInner {
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    incoming: Mutex<Receiver<Incoming>>,
    deferred: Mutex<VecDeque<Value>>,
    next_request_id: AtomicU64,
    active_threads: Mutex<HashSet<String>>,
    thread_models: Mutex<HashMap<String, String>>,
    thread_paths: Mutex<HashMap<String, std::path::PathBuf>>,
    stderr: Arc<Mutex<String>>,
    server_info: Mutex<Value>,
    thread_settings: Mutex<HashMap<String, Value>>,
}

impl Drop for CodexClientInner {
    fn drop(&mut self) {
        if let Ok(stdin) = self.stdin.get_mut() {
            stdin.take();
        }
        if let Ok(child) = self.child.get_mut() {
            let _ = kill_stream_process(child);
            let _ = child.wait();
        }
    }
}

#[derive(Clone)]
pub(crate) struct CodexServerClient {
    inner: Arc<CodexClientInner>,
}

impl CodexServerClient {
    pub(crate) fn start<U: Ui>(
        launcher: &CodexLauncher,
        repo: &std::path::Path,
        ui: &U,
    ) -> Result<Self> {
        if let Some(home) = &launcher.isolated_home {
            home.prepare()?;
            ui.info(&format!(
                "Using isolated Codex state `{}`",
                home.path.display()
            ));
        }
        let spec = launcher.server_command(repo);
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in &spec.env_remove {
            command.env_remove(name);
        }
        for (name, value) in &spec.env {
            command.env(name, value);
        }
        ui.debug(&format!("Codex App Server: {}", spec.display()));
        configure_stream_process(&mut command);
        let mut child = command
            .spawn()
            .with_context(|| format!("failed to launch Codex App Server `{}`", launcher.program))?;
        let stdin = child
            .stdin
            .take()
            .context("Codex App Server did not expose stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("Codex App Server did not expose stdout")?;
        let stderr_pipe = child
            .stderr
            .take()
            .context("Codex App Server did not expose stderr")?;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => match serde_json::from_str::<Value>(&line) {
                        Ok(value) => {
                            if sender.send(Incoming::Message(value)).is_err() {
                                return;
                            }
                        }
                        Err(_) => {
                            if sender.send(Incoming::Invalid(line)).is_err() {
                                return;
                            }
                        }
                    },
                    Err(error) => {
                        let _ = sender.send(Incoming::ReadError(error.to_string()));
                        return;
                    }
                }
            }
            let _ = sender.send(Incoming::Eof);
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let captured_stderr = stderr.clone();
        thread::spawn(move || {
            for line in BufReader::new(stderr_pipe).lines().map_while(Result::ok) {
                if let Ok(mut output) = captured_stderr.lock() {
                    output.push_str(&line);
                    output.push('\n');
                    if output.len() > 32 * 1024 {
                        let mut boundary = output.len() - 16 * 1024;
                        while !output.is_char_boundary(boundary) {
                            boundary += 1;
                        }
                        output.drain(..boundary);
                    }
                }
            }
        });
        let client = Self {
            inner: Arc::new(CodexClientInner {
                child: Mutex::new(child),
                stdin: Mutex::new(Some(stdin)),
                incoming: Mutex::new(receiver),
                deferred: Mutex::new(VecDeque::new()),
                next_request_id: AtomicU64::new(1),
                active_threads: Mutex::new(HashSet::new()),
                thread_models: Mutex::new(HashMap::new()),
                thread_paths: Mutex::new(HashMap::new()),
                stderr,
                server_info: Mutex::new(Value::Null),
                thread_settings: Mutex::new(HashMap::new()),
            }),
        };
        let initialized = client.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "opsx-build",
                    "title": "opsx-build",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": {"experimentalApi": true}
            }),
            REQUEST_TIMEOUT,
        )?;
        if let Ok(mut info) = client.inner.server_info.lock() {
            *info = json!({"userAgent":initialized["userAgent"],"serverInfo":initialized["serverInfo"]});
        }
        client.notify("initialized", json!({}))?;
        Ok(client)
    }

    pub(crate) fn start_thread(
        &self,
        launcher: &CodexLauncher,
        repo: &std::path::Path,
        permission_mode: &str,
        name: Option<&str>,
        additional_roots: &[std::path::PathBuf],
        ephemeral: bool,
    ) -> Result<String> {
        let mut params = launcher.thread_params(repo, permission_mode, additional_roots)?;
        params["ephemeral"] = json!(ephemeral);
        let response = self.request("thread/start", params, REQUEST_TIMEOUT)?;
        let thread_id = response
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .context("Codex thread/start response omitted thread.id")?
            .to_owned();
        self.remember_thread(&thread_id)?;
        self.remember_model(&thread_id, &response);
        if let Some(name) = name.filter(|_| !ephemeral) {
            self.rename_thread(&thread_id, name)?;
        }
        Ok(thread_id)
    }

    pub(crate) fn ensure_thread(
        &self,
        launcher: &CodexLauncher,
        repo: &std::path::Path,
        permission_mode: &str,
        thread_id: &str,
        additional_roots: &[std::path::PathBuf],
    ) -> Result<()> {
        if self
            .inner
            .active_threads
            .lock()
            .map_err(|_| anyhow::anyhow!("Codex active-thread state lock was poisoned"))?
            .contains(thread_id)
        {
            return Ok(());
        }
        let mut params = launcher.thread_params(repo, permission_mode, additional_roots)?;
        // A resumed thread otherwise keeps its last model even when the selected
        // connection now uses a different provider or the harness default.
        let effective = self.request(
            "config/read",
            json!({"cwd": repo, "includeLayers": false}),
            REQUEST_TIMEOUT,
        )?;
        let config = effective
            .get("config")
            .context("Codex config/read omitted config")?;
        if launcher.model.is_none() {
            params["model"] = match config.get("model").and_then(Value::as_str) {
                Some(model) => json!(model),
                None => json!(self.default_model()?),
            };
        }
        if let Some(provider) = config.get("model_provider").and_then(Value::as_str) {
            params["modelProvider"] = json!(provider);
        }
        if let Some(effort) = config.get("model_reasoning_effort").and_then(Value::as_str) {
            if params.get("config").is_none() {
                params["config"] = json!({});
            }
            params["config"]["model_reasoning_effort"] = json!(effort);
        }
        params["threadId"] = json!(thread_id);
        params["excludeTurns"] = json!(true);
        let response = match self.request("thread/resume", params.clone(), REQUEST_TIMEOUT) {
            Ok(response) => response,
            Err(error) => {
                let missing = error
                    .downcast_ref::<CodexRequestError>()
                    .is_some_and(|error| error.is_missing_thread(thread_id));
                let imported = if missing {
                    launcher
                        .isolated_home
                        .as_ref()
                        .map(|home| home.import_session(thread_id))
                        .transpose()?
                        .flatten()
                } else {
                    None
                };
                let Some(path) = imported else {
                    return Err(error);
                };
                // The newly copied file is not necessarily in Codex's index yet.
                params["path"] = json!(path);
                let response = self.request("thread/resume", params, REQUEST_TIMEOUT)?;
                if response.pointer("/thread/id").and_then(Value::as_str) != Some(thread_id) {
                    bail!("imported Codex rollout did not match requested thread `{thread_id}`");
                }
                response
            }
        };
        self.remember_model(thread_id, &response);
        self.remember_thread(thread_id)
    }

    fn remember_model(&self, thread_id: &str, response: &Value) {
        if let Ok(mut settings) = self.inner.thread_settings.lock() {
            let value: serde_json::Map<_, _> = [
                "model",
                "modelProvider",
                "reasoningEffort",
                "serviceTier",
                "approvalPolicy",
                "sandbox",
            ]
            .into_iter()
            .filter_map(|key| response.get(key).map(|v| (key.to_owned(), v.clone())))
            .collect();
            settings.insert(thread_id.to_owned(), Value::Object(value));
        }
        if let Some(path) = response.pointer("/thread/path").and_then(Value::as_str)
            && std::path::Path::new(path).is_absolute()
            && let Ok(mut paths) = self.inner.thread_paths.lock()
        {
            paths.insert(thread_id.to_owned(), path.into());
        }
        if let Some(model) = response.get("model").and_then(Value::as_str)
            && let Ok(mut models) = self.inner.thread_models.lock()
        {
            models.insert(thread_id.to_owned(), model.to_owned());
        }
    }

    pub(crate) fn reported_model(&self, thread_id: &str) -> Option<String> {
        self.inner
            .thread_models
            .lock()
            .ok()?
            .get(thread_id)
            .cloned()
    }

    pub(crate) fn transcript_path(&self, thread_id: &str) -> Option<std::path::PathBuf> {
        self.inner.thread_paths.lock().ok()?.get(thread_id).cloned()
    }

    fn default_model(&self) -> Result<String> {
        let mut params = json!({"limit": 100});
        loop {
            let response = self.request("model/list", params.clone(), REQUEST_TIMEOUT)?;
            let models = response
                .get("data")
                .and_then(Value::as_array)
                .context("Codex model/list omitted data")?;
            if let Some(model) = models.iter().find(|model| model["isDefault"] == true) {
                return model
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .context("Codex default model omitted its model id");
            }
            let Some(cursor) = response.get("nextCursor").and_then(Value::as_str) else {
                bail!(
                    "Codex did not identify a default model; set model explicitly on the connection"
                );
            };
            params["cursor"] = json!(cursor);
        }
    }

    pub(crate) fn rename_thread(&self, thread_id: &str, name: &str) -> Result<()> {
        self.request(
            "thread/name/set",
            json!({"threadId": thread_id, "name": name}),
            REQUEST_TIMEOUT,
        )?;
        Ok(())
    }

    pub(crate) fn start_turn(
        &self,
        thread_id: &str,
        input: Value,
        output_schema: Option<Value>,
        sandbox_policy: Option<Value>,
        reasoning_summary: Option<&str>,
        limit: Option<Duration>,
    ) -> Result<String> {
        let mut params = json!({
            "threadId": thread_id,
            "input": input
        });
        if let Some(output_schema) = output_schema {
            params["outputSchema"] = output_schema;
        }
        if let Some(sandbox_policy) = sandbox_policy {
            params["sandboxPolicy"] = sandbox_policy;
        }
        if let Some(summary) = reasoning_summary {
            params["summary"] = json!(summary);
        }
        let response = self.request(
            "turn/start",
            params,
            limit.unwrap_or(REQUEST_TIMEOUT).min(REQUEST_TIMEOUT),
        )?;
        response
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .context("Codex turn/start response omitted turn.id")
    }

    pub(crate) fn steer_turn(&self, thread_id: &str, turn_id: &str, message: &str) -> Result<()> {
        self.request(
            "turn/steer",
            json!({
                "threadId": thread_id,
                "expectedTurnId": turn_id,
                "input": [{"type": "text", "text": message}]
            }),
            REQUEST_TIMEOUT,
        )?;
        Ok(())
    }

    pub(crate) fn interrupt_turn(&self, thread_id: &str, turn_id: &str) -> Result<()> {
        self.request(
            "turn/interrupt",
            json!({"threadId": thread_id, "turnId": turn_id}),
            REQUEST_TIMEOUT,
        )?;
        Ok(())
    }

    pub(crate) fn compact_thread(
        &self,
        thread_id: &str,
        mut observe: impl FnMut(&Value),
        limit: Option<Duration>,
    ) -> Result<()> {
        let timeout = limit.unwrap_or(COMPACTION_TIMEOUT).min(COMPACTION_TIMEOUT);
        let deadline = Instant::now() + timeout;
        self.request(
            "thread/compact/start",
            json!({"threadId": thread_id}),
            timeout,
        )?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("Codex did not confirm compaction of thread `{thread_id}`");
            }
            let event = self.next_event(remaining.min(Duration::from_millis(250)))?;
            if let Some(event) = &event
                && event.pointer("/params/threadId").and_then(Value::as_str) == Some(thread_id)
            {
                observe(event);
            }
            if event.as_ref().is_some_and(|event| {
                event.get("method").and_then(Value::as_str) == Some("thread/compacted")
                    && event.pointer("/params/threadId").and_then(Value::as_str) == Some(thread_id)
            }) {
                return Ok(());
            }
        }
    }

    pub(crate) fn next_event(&self, timeout: Duration) -> Result<Option<Value>> {
        if let Some(value) = self
            .inner
            .deferred
            .lock()
            .map_err(|_| anyhow::anyhow!("Codex event queue lock was poisoned"))?
            .pop_front()
        {
            return Ok(Some(value));
        }
        self.receive(timeout)
    }

    pub(crate) fn stderr_excerpt(&self) -> String {
        self.inner
            .stderr
            .lock()
            .map(|value| value.trim().to_owned())
            .unwrap_or_default()
    }

    fn diagnostic(&self, thread: &str) -> Value {
        json!({"launcher_process_id":self.inner.child.lock().ok().map(|c| c.id()),
            "initialization":self.inner.server_info.lock().ok().map(|v| v.clone()),
            "thread_settings":self.inner.thread_settings.lock().ok().and_then(|s|s.get(thread).cloned()),
            "stderr_tail":self.stderr_excerpt()})
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed);
        self.write(&json!({"id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("Codex App Server timed out waiting for `{method}`");
            }
            let Some(message) = self.receive(remaining.min(Duration::from_millis(250)))? else {
                continue;
            };
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    return Err(CodexRequestError {
                        method: method.to_owned(),
                        error: error.clone(),
                    }
                    .into());
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
            self.inner
                .deferred
                .lock()
                .map_err(|_| anyhow::anyhow!("Codex event queue lock was poisoned"))?
                .push_back(message);
        }
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.write(&json!({"method": method, "params": params}))
    }

    fn write(&self, value: &Value) -> Result<()> {
        let mut guard = self
            .inner
            .stdin
            .lock()
            .map_err(|_| anyhow::anyhow!("Codex stdin lock was poisoned"))?;
        let stdin = guard
            .as_mut()
            .context("Codex App Server stdin is already closed")?;
        serde_json::to_writer(&mut *stdin, value).context("failed writing Codex request")?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    fn receive(&self, timeout: Duration) -> Result<Option<Value>> {
        let receiver = self
            .inner
            .incoming
            .lock()
            .map_err(|_| anyhow::anyhow!("Codex response receiver lock was poisoned"))?;
        match receiver.recv_timeout(timeout) {
            Ok(Incoming::Message(value)) => Ok(Some(value)),
            Ok(Incoming::Invalid(line)) => {
                bail!("Codex App Server emitted non-JSON output: {line}")
            }
            Ok(Incoming::ReadError(error)) => {
                bail!("failed reading Codex App Server output: {error}")
            }
            Ok(Incoming::Eof) => {
                let stderr = self.stderr_excerpt();
                if stderr.is_empty() {
                    bail!("Codex App Server exited unexpectedly")
                }
                bail!("Codex App Server exited unexpectedly: {stderr}")
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                bail!("Codex App Server response channel closed unexpectedly")
            }
        }
    }

    fn remember_thread(&self, thread_id: &str) -> Result<()> {
        self.inner
            .active_threads
            .lock()
            .map_err(|_| anyhow::anyhow!("Codex active-thread state lock was poisoned"))?
            .insert(thread_id.to_owned());
        Ok(())
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        backend::{AgentBackend, SessionId, SessionMode, StageProtocol},
        codex::{CodexBackend, CodexLauncher},
        stream::{StreamControl, StreamItem},
        ui::Ui,
    };
    use uuid::Uuid;

    struct QuietUi;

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

    fn planning_test_launcher(directory: &std::path::Path, resume_reply: &str) -> CodexLauncher {
        let script = directory.join("server.sh");
        std::fs::write(
            &script,
            r#"id=0
while IFS= read -r request; do
  printf '%s\n' "$request" >> requests.jsonl
  case "$request" in
    *'"method":"initialized"'*) continue ;;
  esac
  id=$((id + 1))
  case "$request" in
    *'"method":"initialize"'*) printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"config/read"'*) printf '{"id":%s,"result":{"config":{"model":null,"model_provider":"openai","model_reasoning_effort":"medium"}}}\n' "$id" ;;
    *'"method":"model/list"'*) printf '{"id":%s,"result":{"data":[{"model":"test-default","isDefault":true}],"nextCursor":null}}\n' "$id" ;;
    *'"method":"thread/resume"'*) printf '{"id":%s,__RESUME_REPLY__}\n' "$id" ;;
    *'"method":"thread/start"'*) printf '{"id":%s,"result":{"thread":{"id":"actual-thread"},"model":"test-default"}}\n' "$id" ;;
    *'"method":"thread/name/set"'*) printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"turn/start"'*) printf '{"id":%s,"error":{"code":-32603,"message":"simulated turn failure"}}\n' "$id" ;;
    *) exit 1 ;;
  esac
done
"#
            .replace("__RESUME_REPLY__", resume_reply),
        )
        .unwrap();
        CodexLauncher {
            connection_name: None,
            environment_name: None,
            program: "sh".to_owned(),
            prefix_args: vec![script.display().to_string()],
            model: None,
            permission_profile: Some("build-permissions".to_owned()),
            harness_sandbox: true,
            structured_output: true,
            context_window: None,
            auto_compact_window: None,
            auto_compact_percent: None,
            max_output_tokens: None,
            environment: Vec::new(),
            unset_environment: Vec::new(),
            isolated_home: None,
        }
    }

    #[test]
    fn operating_policy_refuses_an_extra_turn_or_compaction_before_dispatch() {
        use crate::{
            operating_policy::{Policy, Run},
            usage::tests::RecordingUi,
        };
        let directory = std::env::temp_dir().join(format!("opsx-codex-policy-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&directory)
                .status()
                .unwrap()
                .success()
        );
        let ui = RecordingUi::default();
        let run = Run::new(
            &directory,
            Policy {
                max_apply_repair_requests: Some(1),
                ..Policy::default()
            },
            &ui,
        )
        .unwrap();
        ui.set_operating_policy(Arc::new(run.open(None).unwrap()))
            .unwrap();
        let launcher = planning_test_launcher(&directory, r#""result":{}"#);
        let backend = CodexBackend::new(&directory, &launcher, "auto", None, &ui);
        let error = backend
            .invoke(
                SessionMode::New {
                    id: SessionId::new("first"),
                    name: None,
                },
                "work",
                "Verify",
                StageProtocol::Verify,
            )
            .unwrap_err();
        assert!(error.to_string().contains("simulated turn failure"));
        let stopped = backend
            .invoke(
                SessionMode::New {
                    id: SessionId::new("next"),
                    name: None,
                },
                "retry",
                "Verify",
                StageProtocol::Verify,
            )
            .unwrap_err();
        assert!(crate::operating_policy::is_stop(&stopped));
        let stopped = backend
            .compact_session(&SessionId::new("actual-thread"), "Verify")
            .unwrap_err();
        assert!(crate::operating_policy::is_stop(&stopped));
        let requests = std::fs::read_to_string(directory.join("requests.jsonl")).unwrap();
        assert_eq!(
            requests
                .lines()
                .filter(|line| line.contains("\"method\":\"turn/start\""))
                .count(),
            1
        );
        assert!(!requests.contains("thread/compact/start"));
        drop(backend);
        drop(ui);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn apply_and_repair_use_watchdog_instead_of_fixed_stage_deadline() {
        use crate::{
            operating_policy::{Policy, Run},
            usage::tests::RecordingUi,
        };
        for stage in ["Apply", "Repair"] {
            let directory =
                std::env::temp_dir().join(format!("opsx-codex-deadline-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            assert!(
                Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&directory)
                    .status()
                    .unwrap()
                    .success()
            );
            let ui = RecordingUi::default();
            *ui.stage_override.lock().unwrap() = Some(stage.into());
            let run = Run::new(&directory, Policy::default(), &ui).unwrap();
            ui.set_operating_policy(Arc::new(run.open(None).unwrap()))
                .unwrap();
            let launcher = planning_test_launcher(&directory, r#""result":{}"#);
            let script = directory.join("server.sh");
            let completed = json!({"method":"turn/completed","params":{"threadId":"actual-thread","turn":{"id":"turn-1","status":"completed","items":[{"type":"agentMessage","text":"OPSX_STATUS: READY"}]}}});
            let contents = std::fs::read_to_string(&script).unwrap().replace(
                r#"printf '{"id":%s,"error":{"code":-32603,"message":"simulated turn failure"}}\n' "$id""#,
                &format!(r#"printf '{{"id":%s,"result":{{"turn":{{"id":"turn-1"}}}}}}\n' "$id"; sleep 0.15; printf '%s\n' '{completed}'"#),
            );
            std::fs::write(script, contents).unwrap();
            let backend = CodexBackend::new(&directory, &launcher, "auto", None, &ui)
                .with_stage_timeout(Duration::from_millis(40));
            let result = backend
                .invoke(
                    SessionMode::New {
                        id: SessionId::new("placeholder"),
                        name: None,
                    },
                    "finish",
                    stage,
                    StageProtocol::Worker,
                )
                .unwrap();
            assert_eq!(result.signal, crate::backend::StageSignal::Ready);
            assert!(ui.records.lock().unwrap()[0].elapsed_ms >= 150);
            drop(backend);
            drop(ui);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn owned_server_cleanup_includes_its_child_process_group() {
        let directory =
            std::env::temp_dir().join(format!("opsx-codex-owned-group-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let launcher = planning_test_launcher(&directory, r#""result":{}"#);
        let script = directory.join("server.sh");
        let contents = std::fs::read_to_string(&script).unwrap();
        std::fs::write(
            &script,
            format!("sleep 30 &\nprintf '%s\\n' \"$!\" > owned-child.pid\n{contents}"),
        )
        .unwrap();
        let client = CodexServerClient::start(&launcher, &directory, &QuietUi).unwrap();
        let server_pid = client.inner.child.lock().unwrap().id() as libc::pid_t;
        let child_pid: libc::pid_t = std::fs::read_to_string(directory.join("owned-child.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: these identities belong to the fake server and child created here.
        assert_eq!(unsafe { libc::getpgid(server_pid) }, server_pid);
        assert_eq!(unsafe { libc::getpgid(child_pid) }, server_pid);
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let state = Command::new("ps")
                .args(["-p", &child_pid.to_string(), "-o", "stat="])
                .output()
                .unwrap();
            assert!(
                state.stderr.is_empty(),
                "could not inspect owned child: {}",
                String::from_utf8_lossy(&state.stderr)
            );
            let state = String::from_utf8_lossy(&state.stdout);
            if state.trim().is_empty() || state.contains('Z') {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "owned child still running: {state}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn reasoning_summaries_are_requested_only_for_reasoning_and_full_streams() {
        use crate::stream::StreamFilter;

        for filter in [
            None,
            Some(StreamFilter::Activity),
            Some(StreamFilter::Reasoning),
            Some(StreamFilter::Full),
            Some(StreamFilter::Raw),
        ] {
            let directory =
                std::env::temp_dir().join(format!("opsx-summary-request-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let launcher = planning_test_launcher(&directory, r#""result":{}"#);
            let backend = CodexBackend::new(&directory, &launcher, "auto", filter, &QuietUi);
            let error = backend
                .invoke(
                    SessionMode::New {
                        id: SessionId::new("placeholder"),
                        name: None,
                    },
                    "inspect retry handling",
                    "Verify",
                    StageProtocol::Verify,
                )
                .unwrap_err();
            assert!(error.to_string().contains("simulated turn failure"));
            let requests = std::fs::read_to_string(directory.join("requests.jsonl")).unwrap();
            let turn: Value = requests
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|request| request["method"] == "turn/start")
                .unwrap();
            assert_eq!(
                turn["params"].get("summary"),
                filter
                    .filter(|filter| filter.includes_reasoning())
                    .map(|_| json!("auto"))
                    .as_ref()
            );
            assert_eq!(
                turn["params"]["outputSchema"],
                serde_json::from_str::<Value>(StageProtocol::Verify.json_schema()).unwrap()
            );
            assert!(turn["params"].get("effort").is_none());
            drop(backend);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn optional_output_schema_preserves_required_terminal_results() {
        for (structured_output, reply, valid) in [
            (true, r#"{"opsx_status":"READY","summary":"done"}"#, true),
            (false, r#"{"opsx_status":"READY","summary":"done"}"#, true),
            (
                false,
                "```json\n{\"opsx_status\":\"READY\",\"summary\":\"done\"}\n```",
                true,
            ),
            (
                false,
                "```\n{\"opsx_status\":\"READY\",\"summary\":\"done\"}\n```",
                true,
            ),
            (false, "done\nOPSX_STATUS: READY", true),
            (false, "I think the task is complete.", false),
            (false, "```json\n{\"summary\":\"done\"}\n```", false),
            (
                false,
                "```json\n{\"opsx_status\":\"UNKNOWN\",\"summary\":\"done\"}\n```",
                false,
            ),
        ] {
            let directory =
                std::env::temp_dir().join(format!("opsx-codex-output-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let mut launcher = planning_test_launcher(&directory, r#""result":{}"#);
            launcher.structured_output = structured_output;
            let script = directory.join("server.sh");
            let completed = json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "actual-thread",
                    "turn": {
                        "id": "turn-1",
                        "status": "completed",
                        "items": [{"type": "agentMessage", "text": reply}]
                    }
                }
            });
            let contents = std::fs::read_to_string(&script).unwrap().replace(
                r#"printf '{"id":%s,"error":{"code":-32603,"message":"simulated turn failure"}}\n' "$id""#,
                &format!(
                    r#"printf '{{"id":%s,"result":{{"turn":{{"id":"turn-1"}}}}}}\n' "$id"; printf '%s\n' '{completed}'"#
                ),
            );
            std::fs::write(script, contents).unwrap();
            let backend = CodexBackend::new(&directory, &launcher, "auto", None, &QuietUi);
            let result = backend.invoke(
                SessionMode::New {
                    id: SessionId::new("placeholder"),
                    name: None,
                },
                "finish the assigned change",
                "Apply",
                StageProtocol::Ready,
            );
            if valid {
                assert_eq!(result.unwrap().signal, crate::backend::StageSignal::Ready);
            } else {
                assert!(crate::backend::is_missing_terminal_result(
                    &result.unwrap_err()
                ));
            }
            let requests: Vec<Value> = std::fs::read_to_string(directory.join("requests.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let params = &requests
                .iter()
                .find(|request| request["method"] == "turn/start")
                .unwrap()["params"];
            if structured_output {
                assert_eq!(params["outputSchema"]["type"], "object");
            } else {
                assert!(params.get("outputSchema").is_none());
                let prompt = params["input"][0]["text"].as_str().unwrap();
                assert!(prompt.contains(StageProtocol::Ready.json_schema()));
                assert!(prompt.contains("OPSX_STATUS: <value>"));
            }
            drop(backend);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn codex_attempt_diagnostics_retain_failure_details_and_comparable_success_metadata() {
        use crate::codex::LauncherEnvironment;
        for mode in ["error", "completed", "rpc", "success", "unwritable"] {
            let directory =
                std::env::temp_dir().join(format!("opsx-codex-evidence-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            assert!(
                Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&directory)
                    .status()
                    .unwrap()
                    .success()
            );
            let mut launcher = planning_test_launcher(&directory, r#""result":{}"#);
            launcher.environment.push(LauncherEnvironment {
                name: "DIAGNOSTIC_TEST_SECRET".to_owned(),
                value: "configured-secret-value".to_owned(),
                redacted: true,
            });
            launcher.environment.push(LauncherEnvironment {
                name: "RUST_LOG".to_owned(),
                value: "codex_api=debug".to_owned(),
                redacted: false,
            });
            let error = json!({"message":"exceeded retry limit, last status: 429 Too Many Requests",
                "codexErrorInfo":{"responseTooManyFailedAttempts":{"httpStatusCode":429}},
                "additionalDetails":{"request_id":"req-provider","retry_after":17,"access_token":"private-provider-token","echo":"configured-secret-value"}});
            let event = if mode == "error" {
                json!({"method":"error","params":{"threadId":"actual-thread","turnId":"turn-1","willRetry":false,"error":error}})
            } else if mode == "completed" {
                json!({"method":"turn/completed","params":{"threadId":"actual-thread","turn":{"id":"turn-1","status":"failed","error":error}}})
            } else {
                json!({"method":"turn/completed","params":{"threadId":"actual-thread","turn":{"id":"turn-1","status":"completed","items":[{"type":"agentMessage","text":"{\"opsx_status\":\"READY\",\"summary\":\"done\"}"}]}}})
            };
            let script = directory.join("server.sh");
            let contents = std::fs::read_to_string(&script).unwrap();
            let old = r#"printf '{"id":%s,"error":{"code":-32603,"message":"simulated turn failure"}}\n' "$id""#;
            let replacement = if mode == "rpc" {
                old.to_owned()
            } else {
                format!(
                    r#"printf '{{"id":%s,"result":{{"turn":{{"id":"turn-1"}}}}}}\n' "$id"; printf '%s\n' {}"#,
                    crate::process::shell_quote(&event.to_string())
                )
            };
            assert!(contents.contains(old));
            std::fs::write(&script, contents.replace(old, &replacement)).unwrap();
            let skill = directory.join(".agents/skills/diagnostic-fixture/SKILL.md");
            std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
            std::fs::write(&skill, "PRIVATE_SKILL_CONTENT").unwrap();
            if mode == "unwritable" {
                std::fs::create_dir_all(directory.join(".git/opsx-build")).unwrap();
                std::fs::write(
                    directory.join(".git/opsx-build/diagnostics"),
                    "preserve this file",
                )
                .unwrap();
            }
            let ui = crate::usage::tests::RecordingUi::default();
            let backend =
                CodexBackend::new(&directory, &launcher, "auto", None, &ui).with_retries(0, 0);
            let result = backend.invoke(
                SessionMode::New {
                    id: SessionId::new("placeholder"),
                    name: None,
                },
                "/diagnostic-fixture PRIVATE_PROMPT_CONTENT",
                "Apply",
                StageProtocol::Ready,
            );
            let succeeds = matches!(mode, "success" | "unwritable");
            assert_eq!(result.is_ok(), succeeds, "{mode}: {result:?}");
            let records = ui.records.lock().unwrap();
            assert_eq!(records.len(), 1); // Diagnostics do not dispatch another model request.
            if mode == "unwritable" {
                assert_eq!(
                    std::fs::read_to_string(directory.join(".git/opsx-build/diagnostics")).unwrap(),
                    "preserve this file"
                );
            } else {
                let path = records[0]
                    .notes
                    .iter()
                    .find_map(|n| n.strip_prefix("Codex diagnostic report: "))
                    .unwrap();
                let text = std::fs::read_to_string(path).unwrap();
                let saved: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(saved["session_id"], "actual-thread");
                assert_eq!(saved["runner_request_id"], records[0].id);
                assert_eq!(saved["request"]["rust_log_filter"], "codex_api=debug");
                assert_eq!(saved["request"]["input"][0]["type"], "skill");
                assert_eq!(
                    saved["request"]["input"][1]["text"]["bytes"],
                    "PRIVATE_PROMPT_CONTENT".len()
                );
                assert_eq!(saved["request"]["output_schema"]["value"]["type"], "object");
                assert_eq!(
                    saved["result"]["server"]["thread_settings"]["model"],
                    "test-default"
                );
                for secret in [
                    "PRIVATE_SKILL_CONTENT",
                    "PRIVATE_PROMPT_CONTENT",
                    "private-provider-token",
                    "configured-secret-value",
                ] {
                    assert!(!text.contains(secret), "{secret}");
                }
                if matches!(mode, "error" | "completed") {
                    let failure = &saved["result"]["failure"]["error"];
                    assert_eq!(
                        failure["codexErrorInfo"]["responseTooManyFailedAttempts"]["httpStatusCode"],
                        429
                    );
                    assert_eq!(failure["additionalDetails"]["request_id"], "req-provider");
                    assert_eq!(failure["additionalDetails"]["retry_after"], 17);
                    assert!(result.unwrap_err().to_string().contains(path));
                } else if mode == "rpc" {
                    assert_eq!(saved["result"]["failure"]["source"], "app-server-rpc");
                } else {
                    assert!(saved["result"]["failure"].is_null());
                }
            }
            drop(records);
            drop(backend);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn codex_turn_recovery_continues_same_thread_and_obeys_retry_budget() {
        let model_turn_error = json!({
            "error": {"code": 400, "metadata": {"raw":
                "Requests ending with a model turn are not supported."}}
        })
        .to_string();
        let model_turn_error = json!({"message": model_turn_error});
        let overload_error = json!({
            "message": "Selected model is at capacity. Please try a different model.",
            "codexErrorInfo": "serverOverloaded"
        });
        for (error, failures, retries, expected_turns, succeeds) in [
            (model_turn_error.clone(), 1, 1, 2, true),
            (model_turn_error.clone(), 2, 1, 2, false),
            (model_turn_error, 1, 0, 1, false),
            (overload_error, 1, 1, 2, true),
            (
                json!({"message": "Request contains an invalid argument."}),
                1,
                2,
                1,
                false,
            ),
        ] {
            let directory =
                std::env::temp_dir().join(format!("opsx-codex-user-turn-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let mut launcher = planning_test_launcher(&directory, r#""result":{}"#);
            launcher.structured_output = false;
            let script = directory.join("server.sh");
            let failure = json!({
                "method": "turn/completed",
                "params": {"threadId": "actual-thread", "turn": {
                    "id": "turn-%s", "status": "failed", "error": error
                }}
            })
            .to_string()
            .replace('\\', "\\\\");
            let success = json!({
                "method": "turn/completed",
                "params": {"threadId": "actual-thread", "turn": {
                    "id": "turn-%s", "status": "completed", "items": [{
                        "type": "agentMessage",
                        "text": "{\"opsx_status\":\"READY\",\"summary\":\"done\"}"
                    }]
                }}
            })
            .to_string()
            .replace('\\', "\\\\");
            let contents = std::fs::read_to_string(&script).unwrap().replace(
                r#"printf '{"id":%s,"error":{"code":-32603,"message":"simulated turn failure"}}\n' "$id""#,
                &format!(
                    r#"printf '{{"id":%s,"result":{{"turn":{{"id":"turn-%s"}}}}}}\n' "$id" "$id"; printf '{{"method":"thread/tokenUsage/updated","params":{{"threadId":"actual-thread","turnId":"turn-%s","tokenUsage":{{"total":{{"inputTokens":%s,"outputTokens":10}}}}}}}}\n' "$id" "$((id * 100))"; if [ "$id" -le {} ]; then printf '{failure}\n' "$id"; else printf '{success}\n' "$id"; fi"#,
                    failures + 2
                ),
            );
            std::fs::write(script, contents).unwrap();
            let ui = crate::usage::tests::RecordingUi::default();
            let backend = CodexBackend::new(&directory, &launcher, "auto", None, &ui)
                .with_retries(0, retries);
            let result = backend.invoke(
                SessionMode::New {
                    id: SessionId::new("placeholder"),
                    name: None,
                },
                "complete the assigned change",
                "Apply",
                StageProtocol::Ready,
            );
            if succeeds {
                let result = result.unwrap();
                assert_eq!(result.session_id.as_deref(), Some("actual-thread"));
                assert_eq!(result.signal, crate::backend::StageSignal::Ready);
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains(error["message"].as_str().unwrap())
                );
            }
            let requests: Vec<Value> = std::fs::read_to_string(directory.join("requests.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r["method"] == "thread/start")
                    .count(),
                1
            );
            let turns: Vec<_> = requests
                .iter()
                .filter(|r| r["method"] == "turn/start")
                .collect();
            assert_eq!(turns.len(), expected_turns);
            let records = ui.records.lock().unwrap();
            assert_eq!(records.len(), expected_turns);
            assert_eq!(records[0].tokens.input, Some(300));
            assert_eq!(records[0].reported_models, ["test-default"]);
            assert_eq!(
                records.iter().filter_map(|r| r.tokens.input).sum::<u64>(),
                (expected_turns as u64 + 2) * 100
            );
            for (index, record) in records.iter().enumerate() {
                assert_eq!(record.attempt as usize, index + 1);
                assert_eq!(record.invocation_id, records[0].invocation_id);
            }
            for turn in &turns {
                assert_eq!(turn["params"]["threadId"], "actual-thread");
            }
            if let Some(recovery) = turns.get(1) {
                let prompt = recovery["params"]["input"][0]["text"].as_str().unwrap();
                let reason = if error["codexErrorInfo"] == "serverOverloaded" {
                    "The preceding turn was interrupted by a transient provider or network failure."
                } else {
                    "This user message supplies the required continuation"
                };
                assert!(prompt.contains(reason));
                assert!(prompt.contains("Preserve correct partial work"));
                assert!(prompt.contains(StageProtocol::Ready.json_schema()));
            }
            drop(backend);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn incomplete_codex_phase_continues_once_without_provider_retries() {
        use crate::backend::{StageSignal, is_missing_terminal_result};

        let incomplete =
            r#"{"opsx_status":"INCOMPLETE","summary":"Audits pending; no external input needed"}"#;
        let unfinished = "Now I will validate the schemas and generate the bindings.";
        for (protocol, first, second, expected_turns, signal) in [
            (
                StageProtocol::Worker,
                unfinished,
                "OPSX_STATUS: READY",
                2,
                Some(StageSignal::Ready),
            ),
            (
                StageProtocol::Verify,
                unfinished,
                "OPSX_STATUS: RETRY",
                2,
                Some(StageSignal::Retry),
            ),
            (
                StageProtocol::Worker,
                incomplete,
                "OPSX_STATUS: READY",
                2,
                Some(StageSignal::Ready),
            ),
            (
                StageProtocol::Verify,
                incomplete,
                "OPSX_STATUS: VERIFIED",
                2,
                Some(StageSignal::Verified),
            ),
            (
                StageProtocol::Verify,
                incomplete,
                incomplete,
                2,
                Some(StageSignal::Incomplete),
            ),
            (
                StageProtocol::TerminalReview,
                incomplete,
                "OPSX_STATUS: READY",
                2,
                Some(StageSignal::Ready),
            ),
            (StageProtocol::Worker, incomplete, incomplete, 2, None),
            (StageProtocol::Worker, unfinished, incomplete, 2, None),
            (StageProtocol::Worker, incomplete, unfinished, 2, None),
            (StageProtocol::Worker, unfinished, unfinished, 2, None),
            (StageProtocol::Verify, unfinished, unfinished, 2, None),
            (
                StageProtocol::Worker,
                "OPSX_STATUS: BLOCKED",
                unfinished,
                1,
                Some(StageSignal::Blocked),
            ),
            (
                StageProtocol::Worker,
                "OPSX_STATUS: TOO_LARGE",
                unfinished,
                1,
                Some(StageSignal::TooLarge),
            ),
            (StageProtocol::Ready, unfinished, unfinished, 1, None),
            (StageProtocol::Propose, unfinished, unfinished, 1, None),
            (StageProtocol::Frontier, unfinished, unfinished, 1, None),
            (
                StageProtocol::TerminalReview,
                unfinished,
                unfinished,
                1,
                None,
            ),
        ] {
            let directory =
                std::env::temp_dir().join(format!("opsx-codex-incomplete-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let mut launcher = planning_test_launcher(&directory, r#""result":{}"#);
            launcher.structured_output = false;
            let completed = |text: &str| {
                json!({
                    "method": "turn/completed",
                    "params": {"threadId": "actual-thread", "turn": {
                        "id": "turn-%s", "status": "completed", "items": [{
                            "type": "agentMessage", "text": text
                        }]
                    }}
                })
                .to_string()
                .replace('\\', "\\\\")
            };
            let exhausted_incomplete = second == incomplete;
            let first = completed(first);
            let second = completed(second);
            let script = directory.join("server.sh");
            let contents = std::fs::read_to_string(&script).unwrap().replace(
                r#"printf '{"id":%s,"error":{"code":-32603,"message":"simulated turn failure"}}\n' "$id""#,
                &format!(
                    r#"printf '{{"id":%s,"result":{{"turn":{{"id":"turn-%s"}}}}}}\n' "$id" "$id"; if [ "$id" -eq 3 ]; then printf '{first}\n' "$id"; else printf '{second}\n' "$id"; fi"#,
                ),
            );
            std::fs::write(script, contents).unwrap();
            let backend =
                CodexBackend::new(&directory, &launcher, "auto", None, &QuietUi).with_retries(0, 0);
            let result = backend.invoke(
                SessionMode::New {
                    id: SessionId::new("placeholder"),
                    name: None,
                },
                "complete the assigned phase",
                "test phase",
                protocol,
            );
            if let Some(signal) = signal {
                let result = result.unwrap();
                assert_eq!(result.signal, signal);
                assert_eq!(result.session_id.as_deref(), Some("actual-thread"));
            } else {
                let error = result.unwrap_err();
                if exhausted_incomplete {
                    assert!(
                        error
                            .to_string()
                            .contains("remains INCOMPLETE after one continuation")
                    );
                } else {
                    assert!(is_missing_terminal_result(&error));
                    assert!(error.to_string().contains(unfinished));
                }
            }
            let requests: Vec<Value> = std::fs::read_to_string(directory.join("requests.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let mut expected_methods = vec!["initialize", "initialized", "thread/start"];
            expected_methods.extend(std::iter::repeat_n("turn/start", expected_turns));
            assert_eq!(
                requests
                    .iter()
                    .map(|r| r["method"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                expected_methods
            );
            for turn in requests.iter().filter(|r| r["method"] == "turn/start") {
                assert_eq!(turn["params"]["threadId"], "actual-thread");
                assert!(turn["params"].get("outputSchema").is_none());
            }
            if expected_turns == 2 {
                let prompt = requests.last().unwrap()["params"]["input"][0]["text"]
                    .as_str()
                    .unwrap();
                assert!(
                    prompt.contains("preserve completed work")
                        || prompt.contains("Preserve correct partial work")
                );
                assert!(prompt.contains(protocol.json_schema()));
                if protocol == StageProtocol::Verify {
                    assert!(prompt.contains("Continue verification only"));
                    assert!(prompt.contains("do not repair or modify"));
                    assert!(
                        prompt
                            .contains("Return RETRY only for a blocking finding under that policy")
                    );
                    assert!(prompt.contains(
                        "ordinary context reviews apply the anti-Karen materiality threshold"
                    ));
                    assert!(
                        prompt
                            .contains("supplied-contract reviews enforce their source obligations")
                    );
                } else if protocol == StageProtocol::Worker {
                    assert!(prompt.contains("actual tools"));
                    assert!(prompt.contains("Do not stop at a progress update"));
                }
            }
            drop(backend);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn planning_session_is_resolved_before_a_failed_turn() {
        for (mode, resume_reply, expected_methods) in [
            (
                SessionMode::New {
                    id: SessionId::new("placeholder"),
                    name: Some("planning".to_owned()),
                },
                r#""result":{}"#,
                vec![
                    "initialize",
                    "initialized",
                    "thread/start",
                    "thread/name/set",
                    "turn/start",
                ],
            ),
            (
                SessionMode::Resume {
                    id: SessionId::new("actual-thread"),
                },
                r#""result":{"thread":{"id":"actual-thread"}}"#,
                vec![
                    "initialize",
                    "initialized",
                    "config/read",
                    "model/list",
                    "thread/resume",
                    "turn/start",
                ],
            ),
            (
                SessionMode::Resume {
                    id: SessionId::new("missing-thread"),
                },
                r#""error":{"code":-32600,"message":"no rollout found for thread id missing-thread"}"#,
                vec![
                    "initialize",
                    "initialized",
                    "config/read",
                    "model/list",
                    "thread/resume",
                    "thread/start",
                    "thread/name/set",
                    "turn/start",
                ],
            ),
        ] {
            let directory =
                std::env::temp_dir().join(format!("opsx-codex-planning-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let launcher = planning_test_launcher(&directory, resume_reply);
            let backend = CodexBackend::new(&directory, &launcher, "auto", None, &QuietUi);
            let session = backend.prepare_session(mode).unwrap();
            assert!(
                matches!(&session, SessionMode::Resume { id } if id.as_str() == "actual-thread")
            );

            let error = backend
                .invoke(
                    session,
                    "continue existing proposal",
                    "Propose",
                    StageProtocol::Propose,
                )
                .unwrap_err();
            assert!(error.to_string().contains("simulated turn failure"));
            let requests: Vec<Value> = std::fs::read_to_string(directory.join("requests.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let methods: Vec<_> = requests
                .iter()
                .map(|request| request["method"].as_str().unwrap())
                .collect();
            assert_eq!(methods, expected_methods);
            for request in &requests {
                match request["method"].as_str().unwrap() {
                    "thread/start" | "thread/resume" => {
                        assert_eq!(
                            request["params"]["config"]["default_permissions"],
                            "build-permissions"
                        );
                        assert_eq!(
                            request["params"]["cwd"],
                            directory.to_string_lossy().as_ref()
                        );
                        assert!(request["params"].get("sandbox").is_none());
                        if request["method"] == "thread/start" {
                            assert_eq!(request["params"]["ephemeral"], false);
                        }
                    }
                    "turn/start" => assert_eq!(request["params"]["threadId"], "actual-thread"),
                    _ => {}
                }
            }
            drop(backend);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn resume_applies_current_connection_defaults_without_replacing_the_session() {
        for (explicit, configured, provider, effort, expected_model) in [
            (None, None, "openai", "medium", "new-default"),
            (None, None, "openai", "max", "new-default"),
            (
                None,
                Some("configured-model"),
                "custom",
                "high",
                "configured-model",
            ),
            (
                Some("explicit-model"),
                Some("old-model"),
                "openai",
                "max",
                "explicit-model",
            ),
        ] {
            let directory =
                std::env::temp_dir().join(format!("opsx-resume-defaults-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let mut launcher = planning_test_launcher(
                &directory,
                r#""result":{"thread":{"id":"existing-thread"}}"#,
            );
            launcher.model = explicit.map(str::to_owned);
            let path = directory.join("server.sh");
            let config = json!({"model": configured, "model_provider": provider, "model_reasoning_effort": effort});
            let script = std::fs::read_to_string(&path).unwrap()
                .replace(r#"{"model":null,"model_provider":"openai","model_reasoning_effort":"medium"}"#, &config.to_string())
                .replace(r#"[{"model":"test-default","isDefault":true}]"#, r#"[{"model":"first-is-not-default","isDefault":false},{"model":"new-default","isDefault":true}]"#);
            std::fs::write(path, script).unwrap();
            let client = CodexServerClient::start(&launcher, &directory, &QuietUi).unwrap();
            for _ in 0..2 {
                client
                    .ensure_thread(&launcher, &directory, "auto", "existing-thread", &[])
                    .unwrap();
            }
            let requests: Vec<Value> = std::fs::read_to_string(directory.join("requests.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let resumes: Vec<_> = requests
                .iter()
                .filter(|r| r["method"] == "thread/resume")
                .collect();
            assert_eq!(resumes.len(), 1);
            let params = &resumes[0]["params"];
            assert_eq!(params["threadId"], "existing-thread");
            assert_eq!(params["model"], expected_model);
            assert_eq!(params["modelProvider"], provider);
            assert_eq!(params["config"]["model_reasoning_effort"], effort);
            assert_eq!(params["config"]["default_permissions"], "build-permissions");
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r["method"] == "model/list")
                    .count(),
                usize::from(explicit.is_none() && configured.is_none())
            );
            assert!(
                !requests
                    .iter()
                    .any(|r| matches!(r["method"].as_str(), Some("thread/start" | "turn/start")))
            );
            drop(client);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn planning_resume_does_not_replace_threads_for_other_errors() {
        for (code, message) in [
            (-32600, "invalid permission profile"),
            (-32603, "authentication failed"),
            (-32600, "no rollout found for thread id another-thread"),
            (-32603, "no rollout found for thread id missing-thread"),
        ] {
            let directory =
                std::env::temp_dir().join(format!("opsx-codex-resume-error-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let reply = format!("\"error\":{}", json!({"code": code, "message": message}));
            let launcher = planning_test_launcher(&directory, &reply);
            let backend = CodexBackend::new(&directory, &launcher, "auto", None, &QuietUi);
            let error = backend
                .prepare_session(SessionMode::Resume {
                    id: SessionId::new("missing-thread"),
                })
                .unwrap_err();
            assert!(error.to_string().contains(message));
            let requests = std::fs::read_to_string(directory.join("requests.jsonl")).unwrap();
            assert!(!requests.contains("thread/start"));
            assert!(!requests.contains("turn/start"));
            drop(backend);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn imports_legacy_session_before_resuming_without_starting_a_replacement() {
        let directory = std::env::temp_dir().join(format!("opsx-codex-migrate-{}", Uuid::new_v4()));
        let source = directory.join("codex");
        let sessions = source.join("sessions/2026/09/22");
        std::fs::create_dir_all(&sessions).unwrap();
        let thread_id = Uuid::new_v4().to_string();
        let filename = format!("rollout-2026-09-22T12-00-00-{thread_id}.jsonl");
        std::fs::write(sessions.join(&filename), "legacy planning history").unwrap();
        let mut launcher = planning_test_launcher(&directory, r#""result":{}"#);
        launcher.isolated_home = Some(crate::codex_home::IsolatedCodexHome::new(source.clone()));
        launcher
            .environment
            .push(crate::codex::LauncherEnvironment {
                name: "CODEX_SQLITE_HOME".to_owned(),
                value: directory.join("shared-db").display().to_string(),
                redacted: false,
            });
        std::fs::write(
            directory.join("server.sh"),
            r#"printf '%s\n' "$CODEX_HOME" "${CODEX_SQLITE_HOME-unset}" > environment.txt
id=0
while IFS= read -r request; do
  printf '%s\n' "$request" >> requests.jsonl
  case "$request" in
    *'"method":"initialized"'*) continue ;;
  esac
  id=$((id + 1))
  case "$request" in
    *'"method":"initialize"'*) printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"config/read"'*) printf '{"id":%s,"result":{"config":{"model":"test-default","model_provider":"openai"}}}\n' "$id" ;;
    *'"method":"thread/resume"'*'"path":'*) printf '{"id":%s,"result":{"thread":{"id":"__THREAD_ID__"}}}\n' "$id" ;;
    *'"method":"thread/resume"'*) printf '{"id":%s,"error":{"code":-32600,"message":"no rollout found for thread id __THREAD_ID__"}}\n' "$id" ;;
    *) exit 1 ;;
  esac
done
"#
            .replace("__THREAD_ID__", &thread_id),
        )
        .unwrap();
        let client = CodexServerClient::start(&launcher, &directory, &QuietUi).unwrap();
        client
            .ensure_thread(&launcher, &directory, "auto", &thread_id, &[])
            .unwrap();
        // Once resumed, future operations reuse the same active session.
        client
            .ensure_thread(&launcher, &directory, "auto", &thread_id, &[])
            .unwrap();
        let requests: Vec<Value> = std::fs::read_to_string(directory.join("requests.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[2]["method"], "config/read");
        assert_eq!(requests[3]["method"], "thread/resume");
        assert!(requests[3]["params"].get("path").is_none());
        let imported = source
            .join("opsx-build/sessions/2026/09/22")
            .join(&filename);
        assert_eq!(
            requests[4]["params"]["path"],
            imported.display().to_string()
        );
        assert_eq!(requests[4]["params"]["threadId"], thread_id);
        assert_eq!(
            std::fs::read_to_string(imported).unwrap(),
            "legacy planning history"
        );
        assert_eq!(
            std::fs::read_to_string(directory.join("environment.txt")).unwrap(),
            format!("{}\nunset\n", source.join("opsx-build").display())
        );
        drop(client);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn initializes_starts_names_and_compacts_over_json_lines() {
        let directory = std::env::temp_dir().join(format!("opsx-codex-rpc-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("server.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
read initialize
printf '%s\n' '{"id":1,"result":{"userAgent":"test","codexHome":"/tmp","platformFamily":"unix","platformOs":"test"}}'
read initialized
read start
printf '%s\n' '{"id":2,"result":{"thread":{"id":"thread-1"},"model":"test","modelProvider":"test","cwd":"/tmp","approvalPolicy":"never","approvalsReviewer":"user","sandbox":{"type":"workspaceWrite"}}}'
read rename
printf '%s\n' '{"id":3,"result":{}}'
read compact
printf '%s\n' '{"method":"thread/compacted","params":{"threadId":"thread-1","turnId":"compact-1"}}'
printf '%s\n' '{"id":4,"result":{}}'
read remaining
"#,
        )
        .unwrap();
        let launcher = CodexLauncher {
            connection_name: None,
            environment_name: None,
            program: "sh".to_owned(),
            prefix_args: vec![script.display().to_string()],
            model: None,
            permission_profile: None,
            harness_sandbox: true,
            structured_output: true,
            context_window: None,
            auto_compact_window: None,
            auto_compact_percent: None,
            max_output_tokens: None,
            environment: Vec::new(),
            unset_environment: Vec::new(),
            isolated_home: None,
        };
        let client = CodexServerClient::start(&launcher, &directory, &QuietUi).unwrap();
        let thread = client
            .start_thread(&launcher, &directory, "dontAsk", Some("slice"), &[], false)
            .unwrap();
        assert_eq!(thread, "thread-1");
        assert_eq!(client.reported_model(&thread).as_deref(), Some("test"));
        let mut observed = Vec::new();
        client
            .compact_thread(&thread, |event| observed.push(event.clone()), None)
            .unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0]["method"], "thread/compacted");
        drop(client);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
