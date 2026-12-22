//! Maintainer-declared readiness checks, run in the campaign's execution environment.
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{ErrorKind, Read},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    process::{configure_stream_process, kill_stream_process, probe_output, wait_for_probe},
    ui::Ui,
};

pub const FILE_NAME: &str = "opsx-build.network.toml";

#[derive(Default, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Requirements {
    pub http_hosts: BTreeMap<String, BTreeSet<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    checks: BTreeMap<String, CommandCheck>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CommandCheck {
    command: Vec<String>,
    #[serde(default)]
    http_hosts: BTreeSet<String>,
    #[serde(default = "default_timeout")]
    timeout_seconds: u64,
}

fn default_timeout() -> u64 {
    10
}

impl CommandCheck {
    fn run(&self, repo: &Path) -> Result<()> {
        let mut command = Command::new(&self.command[0]);
        configure_stream_process(&mut command);
        let mut child = command
            .args(&self.command[1..])
            .current_dir(repo)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {:?}", self.command[0]))?;
        let stdout = capture_tail(child.stdout.take().unwrap());
        let stderr = capture_tail(child.stderr.take().unwrap());
        let status = wait_for_probe(&mut child, Duration::from_secs(self.timeout_seconds))?;
        if status.is_some() {
            // A readiness command must not leave background jobs in the campaign.
            kill_stream_process(&mut child)?;
        }
        let reason = match status {
            Some(status) if status.success() => return Ok(()),
            Some(status) => status.to_string(),
            None => format!("timed out after {}s", self.timeout_seconds),
        };
        let mut message = format!("{:?} {reason}", self.command[0]);
        for (label, stream) in [("stdout", stdout), ("stderr", stderr)] {
            // A detached descendant may still hold a pipe open.
            if let Ok(text) = stream.recv_timeout(Duration::from_millis(250))
                && !text.trim().is_empty()
            {
                message.push_str(&format!("\n{label} (tail):\n{}", text.trim()));
            }
        }
        bail!("{message}")
    }
}

// Drain both streams concurrently, even when a tool emits a long line without a newline.
fn capture_tail(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0; 4096];
        let mut tail = Vec::new();
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            tail.drain(..tail.len().saturating_sub(buf.len()));
        }
        let mut text = String::from_utf8_lossy(&tail).into_owned();
        text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
        let _ = sender.send(text);
    });
    receiver
}

impl Requirements {
    pub fn read(repo: &Path) -> Result<Self> {
        let path = repo.join(FILE_NAME);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(meta.is_file(), "{FILE_NAME} must be a regular file"),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        }
        let mut req: Self = toml::from_str(&fs::read_to_string(&path)?)
            .with_context(|| format!("invalid {FILE_NAME}"))?;
        for (host, probes) in &mut req.http_hosts {
            ensure!(
                !probes.is_empty(),
                "every declared HTTP host needs a probe URL"
            );
            *probes = probes
                .iter()
                .map(|raw| {
                    let url = endpoint(raw)?;
                    ensure!(
                        url.host_str() == Some(host.as_str()),
                        "probe URL must name its declared HTTP host {host}"
                    );
                    Ok(url.to_string())
                })
                .collect::<Result<_>>()?;
        }
        for (name, check) in &req.checks {
            ensure!(
                !name.trim().is_empty() && !name.chars().any(char::is_control),
                "invalid readiness check name"
            );
            ensure!(
                check.command.first().is_some_and(|s| !s.trim().is_empty())
                    && !check.command.iter().any(|s| s.contains('\0')),
                "readiness check {name} needs a command array starting with an executable"
            );
            ensure!(
                (1..=60).contains(&check.timeout_seconds),
                "readiness check {name} timeout_seconds must be between 1 and 60"
            );
            for host in &check.http_hosts {
                ensure!(
                    endpoint(&format!("https://{host}/"))
                        .is_ok_and(|url| url.host_str() == Some(host.as_str())),
                    "invalid HTTP host {host:?} for readiness check {name}"
                );
                // Lima grants the union of host keys. Only explicit URLs trigger GETs.
                req.http_hosts.entry(host.clone()).or_default();
            }
        }
        Ok(req)
    }

    pub fn is_empty(&self) -> bool {
        self.http_hosts.is_empty() && self.checks.is_empty()
    }

    pub fn check_names(&self) -> impl Iterator<Item = &str> {
        self.checks.keys().map(String::as_str)
    }
}

fn endpoint(raw: &str) -> Result<Url> {
    let invalid = "network URLs must be literal HTTP(S) endpoints without credentials, wildcards, queries or fragments";
    ensure!(
        (raw.starts_with("https://") || raw.starts_with("http://"))
            && !raw.contains(['*', '\\'])
            && !raw.chars().any(|c| c.is_whitespace() || c.is_control()),
        "{invalid}"
    );
    let authority = raw.split_once("://").unwrap().1.split('/').next().unwrap();
    ensure!(
        !authority.is_empty() && !authority.contains('@'),
        "{invalid}"
    );
    let url = Url::parse(raw).context(invalid)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{invalid}"
    );
    Ok(url)
}

pub(crate) fn preflight(repo: &Path, ui: &dyn Ui, dry_run: bool) -> Result<bool> {
    let req = Requirements::read(repo)?;
    if let Some(path) = env::var_os("OPSX_BUILD_APPROVED_NETWORK") {
        let approved: Requirements = match fs::read(path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("invalid prepared network requirements")?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Requirements::default(),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            req == approved,
            "campaign network requirements differ from the prepared copy; run 'opsx-build lima sync' from the maintainer checkout"
        );
    }
    if req.is_empty() {
        return Ok(false);
    }
    for url in req.http_hosts.values().flatten() {
        ui.info(&format!("Network preflight · GET {url}"));
        if !dry_run {
            let result = probe_output(
                Command::new("curl").current_dir(repo).args([
                    "-q",
                    "--silent",
                    "--show-error",
                    "--globoff",
                    "--connect-timeout",
                    "4",
                    "--max-time",
                    "10",
                    "--output",
                    "/dev/null",
                    "--write-out",
                    "%{http_code}",
                    "--",
                    url,
                ]),
                Duration::from_secs(12),
            )
            .context("running the curl network probe")?;
            ensure!(
                result.status.success(),
                "network preflight failed for {url}: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            );
            let status = String::from_utf8(result.stdout)?;
            ensure!(
                status.starts_with('2'),
                "network preflight failed for {url}: HTTP {status} (expected 2xx)"
            );
        }
    }
    for (name, check) in &req.checks {
        ui.info(&format!(
            "Readiness check · {name} ({}s timeout)",
            check.timeout_seconds
        ));
        if !dry_run {
            check
                .run(repo)
                .with_context(|| format!("readiness check {name} failed"))?;
        }
    }
    if !dry_run {
        ui.success("Campaign network preflight passed");
    }
    Ok(true)
}
