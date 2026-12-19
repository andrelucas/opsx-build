#![cfg(unix)]

use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
};

struct Campaign(PathBuf);

impl Campaign {
    fn new() -> Self {
        let root = env::temp_dir().join(format!("opsx-network-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        Self(root)
    }

    fn write(&self, name: &str, contents: &str) {
        fs::write(self.0.join(name), contents).unwrap();
    }

    fn tool(&self, name: &str, script: &str) {
        self.write(name, script);
        fs::set_permissions(self.0.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn prepare(&self, manifest: &str) -> serde_json::Value {
        self.write("opsx-build.network.toml", manifest);
        let req = opsx_build::network::Requirements::read(&self.0).unwrap();
        self.write("prepared.json", &serde_json::to_string(&req).unwrap());
        serde_json::to_value(req).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_opsx-build"))
            .current_dir(&self.0)
            .args(["--no-config", "--no-campaign-config"])
            .args(args)
            .env("OPSX_BUILD_APPROVED_NETWORK", self.0.join("prepared.json"))
            .env(
                "PATH",
                format!("{}:{}", self.0.display(), env::var("PATH").unwrap()),
            )
            .output()
            .unwrap()
    }
}

impl Drop for Campaign {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn preflight_launch_and_resume_check_the_current_endpoint_before_dispatch() {
    let repo = Campaign::new();
    repo.write(
        "opsx-build.network.toml",
        "[http_hosts]\n'example.org' = ['https://example.org:6443/readyz']",
    );
    repo.write(
        "prepared.json",
        r#"{"http_hosts":{"example.org":["https://example.org:6443/readyz"]}}"#,
    );
    repo.tool(
        "curl",
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > curl-args\nprintf 204",
    );
    let ready = repo.run(&["preflight"]);
    assert!(
        ready.status.success(),
        "{}",
        String::from_utf8_lossy(&ready.stderr)
    );
    assert!(
        fs::read_to_string(repo.0.join("curl-args"))
            .unwrap()
            .ends_with("--\nhttps://example.org:6443/readyz\n")
    );
    repo.tool("curl", "#!/bin/sh\nprintf 403");
    for args in [&["preflight"][..], &["execute"], &["--resume"]] {
        let blocked = repo.run(args);
        assert!(!blocked.status.success());
        assert!(
            String::from_utf8_lossy(&blocked.stderr).contains("HTTP 403"),
            "{blocked:?}"
        );
        assert!(!repo.0.join(".git/opsx-build/last-run.json").exists());
    }
}

#[test]
fn guest_only_changes_and_invalid_urls_fail_before_probing() {
    let repo = Campaign::new();
    repo.tool("curl", "#!/bin/sh\ntouch called");
    repo.write(
        "opsx-build.network.toml",
        "[http_hosts]\n'unapproved.example' = ['https://unapproved.example/']",
    );
    let mismatch = repo.run(&["preflight"]);
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("lima sync"));
    for url in [
        "file:///tmp/f",
        "http:bad",
        "https://@host/",
        "https://user:secret@example.org/",
        "https://*.example.org/",
        "https://example.org/?token=x",
        "https://example.org/#fragment",
    ] {
        repo.write(
            "opsx-build.network.toml",
            &format!("[http_hosts]\n'example.org' = ['{url}']"),
        );
        let blocked = repo.run(&["preflight"]);
        assert!(!blocked.status.success());
        assert!(
            String::from_utf8_lossy(&blocked.stderr).contains("literal HTTP(S)"),
            "{blocked:?}"
        );
    }
    for (manifest, error) in [
        (
            "[http_hosts]\n'example.org' = ['https://other.example/']",
            "must name its declared HTTP host",
        ),
        ("[http_hosts]\n'example.org' = []", "needs a probe URL"),
        (
            "[http_host]\n'example.org' = []",
            "invalid opsx-build.network.toml",
        ),
    ] {
        repo.write("opsx-build.network.toml", manifest);
        let blocked = repo.run(&["preflight"]);
        assert!(!blocked.status.success());
        assert!(
            String::from_utf8_lossy(&blocked.stderr).contains(error),
            "{blocked:?}"
        );
    }
    assert!(!repo.0.join("called").exists());
}

#[test]
fn command_uses_campaign_root_path_and_approved_host_without_curl() {
    let repo = Campaign::new();
    let manifest = r#"
[checks.cluster]
http_hosts = ["192.0.2.45"]
command = ["kubectl", "--kubeconfig=.tools/cluster/kubeconfig", "get", "--raw=/readyz"]
"#;
    let prepared = repo.prepare(manifest);
    // The Lima wrapper reads the top-level host keys to grant proxy access.
    assert_eq!(prepared["http_hosts"]["192.0.2.45"], serde_json::json!([]));
    fs::create_dir_all(repo.0.join(".tools/cluster")).unwrap();
    repo.write(".tools/cluster/kubeconfig", "fixture");
    repo.tool("curl", "#!/bin/sh\ntouch curl-called\nexit 1");
    repo.tool(
        "kubectl",
        "#!/bin/sh\nset -e\ntest -f .tools/cluster/kubeconfig\nprintf '%s\\n' \"$@\" >> args",
    );
    let dry = repo.run(&["preflight", "--dry-run"]);
    assert!(dry.status.success(), "{dry:?}");
    assert!(!repo.0.join("args").exists());
    let ready = repo.run(&["--repo", ".tools", "preflight"]);
    assert!(ready.status.success(), "{ready:?}");
    assert_eq!(
        fs::read_to_string(repo.0.join("args")).unwrap(),
        "--kubeconfig=.tools/cluster/kubeconfig\nget\n--raw=/readyz\n"
    );
    assert!(!repo.0.join("curl-called").exists());

    repo.write(
        "opsx-build.network.toml",
        &manifest.replace("kubectl", "curl"),
    );
    let changed = repo.run(&["preflight"]);
    assert!(
        String::from_utf8_lossy(&changed.stderr).contains("lima sync"),
        "{changed:?}"
    );
    assert!(!repo.0.join("curl-called").exists());
}

#[test]
fn mixed_checks_preserve_urls_and_report_bounded_command_failures_before_dispatch() {
    let repo = Campaign::new();
    repo.prepare(
        r#"
[http_hosts]
"example.org" = ["https://example.org/health"]
[checks.storage]
command = ["probe", "literal $(touch expanded)"]
"#,
    );
    repo.tool("curl", "#!/bin/sh\ntouch url-checked\nprintf 200");
    repo.tool(
        "probe",
        r#"#!/bin/sh
head -c 262144 /dev/zero | tr '\000' x
echo "$1"
echo 'service unavailable' >&2
exit 7
"#,
    );
    for args in [&["preflight"][..], &["execute"], &["--resume"]] {
        let output = repo.run(args);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            error.contains("storage") && error.contains("exit status: 7"),
            "{error}"
        );
        assert!(
            error.contains("literal $(touch expanded)") && error.contains("service unavailable")
        );
        assert!(error.len() < 10_000);
    }
    assert!(repo.0.join("url-checked").exists());
    assert!(!repo.0.join("expanded").exists());
    assert!(!repo.0.join(".git/opsx-build/last-run.json").exists());
}

#[test]
fn command_only_check_times_out_with_diagnostics_and_stops_children() {
    let repo = Campaign::new();
    repo.prepare("[checks.slow]\ncommand = ['probe']\ntimeout_seconds = 1");
    repo.tool(
        "probe",
        "#!/bin/sh\necho waiting >&2\n(sleep 2; touch orphan) &\nwait",
    );
    let output = repo.run(&["preflight"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        error.contains("timed out after 1s") && error.contains("waiting"),
        "{error}"
    );
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert!(!repo.0.join("orphan").exists());
    repo.tool("probe", "#!/bin/sh\nexit 0");
    let ready = repo.run(&["preflight"]);
    assert!(ready.status.success(), "{ready:?}");
}

#[test]
fn invalid_checks_are_rejected_before_any_probe() {
    let repo = Campaign::new();
    for spec in [
        "command = []",
        "command = [' ']",
        "command = 'not an array'",
        "command = ['probe']\ntimeout_seconds = 0",
        "command = ['probe']\ntimeout_seconds = 61",
        "command = ['probe']\nhttp_hosts = ['*.example.org']",
        "command = ['probe']\nhttp_hosts = ['example.org:443']",
        "command = ['probe']\nhttp_hosts = ['user@example.org']",
        "command = ['probe']\nhttp_host = ['example.org']",
    ] {
        repo.write("opsx-build.network.toml", &format!("[checks.test]\n{spec}"));
        assert!(
            opsx_build::network::Requirements::read(&repo.0).is_err(),
            "{spec}"
        );
    }
}
