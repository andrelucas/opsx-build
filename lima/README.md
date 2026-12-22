# Lima + mise campaign builder

An Ubuntu 24.04 LTS x86_64 builder on Ludwig, with a prepared base VM that can
be cloned for Sirocco and other opsx-build campaigns. The base has no campaign
checkout, agent credentials or host filesystem mounts. Linux files and Docker
storage live on the VM disk.

## Build on Ludwig

Run these commands from the opsx-build checkout on Ludwig. The host needs
QEMU/KVM, Lima 2.3 or newer, and a recent [standalone mise binary](https://mise.jdx.dev/installing-mise.html)
for Linux x86_64 on `PATH`. The same binary runs inside Ubuntu. On a host
without Lima, `mise use -g lima` installs the CLI. Ensure `limactl` and
`qemu-system-x86_64` are also on the launcher's `PATH`.

```sh
cd ~/git/opsx-build/lima
mise trust
mise run base
mise run profile sirocco
```

Review the checkout before trusting it. The first build creates `campaign-base`.
The second clones the stopped base into `campaign-sirocco`. Each runs the
guest's `mise bootstrap`, restarts for Docker group membership, runs
`builder-check`, then stops and takes a snapshot labelled with the VM name
and UTC timestamp. Existing campaign clones keep their own installed tools.

### What goes into each image

- [lima.yaml](lima.yaml) selects Ubuntu 24.04, 8 CPUs, 16 GiB of RAM and
  a 100 GiB sparse disk. To override resources at creation, use
  `mise run base -- --cpus=12 --memory=24 --disk=150`. Individual campaign
  clones can also use different CPU and memory settings.
- [mise.toml](mise.toml) drives the Lima lifecycle and transfers the guest
  configuration and mise executable. Keep credentials out of `guest/` because
  its entire contents go into the reusable image.
- [guest/config.toml](guest/config.toml) declares the shared packages,
  services, account membership, files, links and tools. It installs the
  [TLAPS bottle](https://github.com/andrelucas/homebrew-tlapm#install-with-mise)
  through mise's brew backend. The Cargo backend builds opsx-build from
  the default GitHub branch using its Cargo.lock. Local Rust edits are
  not included. The build needs no source archive or credentials.
- [profiles/sirocco.toml](profiles/sirocco.toml) adds Peira, kapp, PD and
  TiKV 8.5.8 and selects Sirocco's Go, Buf and generator versions. It becomes
  `~/.config/mise/config.local.toml` in that clone. Add a different
  `profiles/NAME.toml` and run `mise run profile NAME` to create
  `campaign-NAME` from the same base.

Only the Sirocco profile allows Docker to use Ludwig's plain HTTP development
registry at `192.168.1.45:5001`. Mise merges that address into
`insecure-registries` in `/etc/docker/daemon.json`, preserving other settings.
When the file changes, mise checks it with `dockerd --validate` before
restarting Docker. Use this registry only on the trusted development network.

Keep software and system configuration in guest or profile declarations.
The host tasks should only manage VMs, transfer inputs and run the guest's
bootstrap and checks.

From a Sirocco campaign checkout on Ludwig, select that builder.

```sh
opsx-build lima prepare --base campaign-sirocco --cpus 8 --memory 16
```

The prepared builder carries the binaries. Each campaign supplies its own
credentials and starts its own PD/TiKV cluster when the checks need one.

## Run a campaign with opsx-build

Install the [opsx-build host binary](../README.md#installation) on the machine
that runs Lima, and make sure `limactl` is on `PATH`. From a standalone campaign
checkout on that host, select a stopped, prepared base.
Many campaigns can share the same base and each gets its own writable clone.
The launcher prints the host checkout beside the instance and guest path.
New guest checkouts keep the host directory name under a private staging
directory. Inside the guest, the dashboard shows the title from the campaign
context or falls back to the checkout directory name.
The launcher inherits the base's architecture and uses its installed `mise`
and `opsx-campaign` wrapper. The tasks above prepare the x86_64 base on
Ludwig. For Apple Silicon, the launcher can use a separately prepared arm64
Ubuntu base with the tools that campaign needs.

```sh
opsx-build lima prepare --base campaign-base
```

From any directory on the Lima host, run `opsx-build lima list` to see the
registered campaign checkouts, their instances, VM power state and run status.
Active runs appear first. The launcher checks for a runner in the guest checkout,
including one launched from a guest shell, and reads the last checkpoint stage.
A powered-on guest can show `Done` or `Idle`. A stopped VM shows `Not running`
and stays stopped. An unreachable running guest shows `Unknown`.

New registrations remember the host checkout name. Older registrations show
the guest path until a campaign command is used from the original host checkout.

To set resources per campaign, put this optional file in the campaign root
as `opsx-build.lima.toml`. Memory and disk are in GiB.

```toml
cpus = 8
memory = 16
disk = 100
```

Options `--cpus`, `--memory`, and `--disk` on `lima prepare` override the file.
Omitted values inherit the base settings. Use `--repo PATH` with any Lima
command to select a campaign from elsewhere.

To change an existing clone's CPUs or RAM, pause the campaign in the dashboard
and wait for the launcher to exit. From the same host checkout, run:

```sh
opsx-build lima resize --cpus 12 --memory 32
opsx-build lima run -- --resume
```

You can supply either size on its own. Resizing stops the VM if needed, closing
any guest shells. Resume starts the same checkout at its saved checkpoint.
Set the disk size with `--disk` when preparing the clone.

To copy a host environment variable into the guest user's login environment,
add `--env NAME` to `lima prepare`. Repeat the option for additional names.
For example, `BUILD_REGION=eu opsx-build lima prepare --base campaign-base --env BUILD_REGION`
sets `BUILD_REGION=eu` in the clone. The values are captured at preparation and
stored in a user-only file outside the guest checkout. They survive VM restarts
and are included in snapshots of that clone. Campaign exports omit them.

Prepare copies the campaign, including its Git history and any bundled
dependency inputs. For Claude, configure [host token forwarding](#use-a-claude-subscription-on-the-builder)
before preparing the clone. For Codex, [sign in to the prepared clone](#use-chatgpt-pro-with-codex).
From the host campaign checkout, run the prerequisite check and start delivery.

```sh
opsx-build lima run -- preflight
opsx-build lima run -- execute
```

Lima selects `--permission-mode=bypassPermissions` for campaign runs,
including autoconfigure and resume. The host launcher passes it to existing
clones, and updated guest wrappers also use it when run directly. This takes precedence over the mode
recorded in `opsx-build.md`, including `auto` saved by an older autoconfigure.
Claude skips tool approval prompts and the auto-mode classifier. Codex uses
`danger-full-access` with approval policy `never`. OpenCode's unattended
adapter approves permission requests, and its interactive launcher passes
`--auto`. OpenCode still honors explicit denials in its own configuration.
The VM and nono still enforce the configured boundary.
To use Claude's classifier for one run, pass the mode explicitly, for example
`opsx-build lima run -- --permission-mode=auto --resume`. Claude's contract
preflight continues to use its plan-mode reviewer.

If you ran `bootstrap` separately and it completed, start delivery with
`opsx-build lima run -- --loop advance`. Pass the same supplied-contract
options to both commands if they are absent from `opsx-build.md`. To continue
an interrupted run, use `opsx-build lima run -- --resume`.

With a Claude frontier, the request watchdog reports a timeout recommendation
by default. To let it extend productive requests unattended, enable the timeout
classifier for the invocation or save the choice during autoconfigure.

```sh
opsx-build lima run -- --timeout-classifier on execute
opsx-build lima run -- --resume --timeout-classifier on
```

To make this the campaign default, pass `--timeout-classifier on` with your
usual `autoconfigure` invocation. [Timeout classifier modes and limits](../docs/operating-policy.md#timeout-classifier)

From the host campaign directory, open a terminal in the guest checkout with
`opsx-build lima shell`. You can use it while a campaign is running in another
terminal. Type `exit` to close the shell.

`lima run`, `lima shell` and `lima export` start the recorded clone if needed. The guest
retains its checkout, agent sign-in and checkpoint between runs. The host
records which clone to use under `$XDG_STATE_HOME/opsx-build/lima` (by default
`~/.local/state/opsx-build/lima`), keyed to the host checkout's absolute path.
Use that same host checkout to resume or export.

When the campaign finishes or pauses, run `opsx-build lima export` from the
original host checkout. This fast-forwards the host branch and collects the
guest's staged and unstaged files, ignored artifacts and campaign checkpoints.
Host-only files and host Git configuration are preserved. Conflicting files,
divergent commits or incompatible staged edits stop the export before publication.
Clones prepared with older launchers use the host commit as their initial baseline.
If the origin of a changed, untracked input is ambiguous, export reports the path.

When both sides regenerate `.git/opsx-build/contract-preflight.json`, export
takes the VM's copy. The same rule applies to two kinds of generated files
if Git ignores them in both checkouts.

- Python bytecode directly inside `__pycache__/` directories (`*.pyc`).
- Readiness reports at `.tools/<check>-preflight/result.json` for command checks
  declared in the host's `opsx-build.network.toml`. Replace underscores in the
  check name with hyphens. For example, `[checks.native_access]` corresponds to
  `.tools/native-access-preflight/result.json`.

Both copies must be regular files. Export preserves host-only changes.
Conflicts involving tracked files, symlinks or other ignored files such as
kubeconfigs still stop export and cleanup.

### Campaign network access

Edit `opsx-build.network.toml` at the Git root of the **original host checkout**.
For a Kubernetes API, let `kubectl` use the campaign's kubeconfig, including
its private CA and credentials. Replace the example IP with the hostname or
IP in the kubeconfig's server URL, without the scheme, port or path.

```toml
[checks.kubernetes]
command = ["kubectl", "--kubeconfig=.tools/cluster/kubeconfig", "get", "--raw=/readyz"]
http_hosts = ["192.0.2.45"]
```

Make sure the kubeconfig is available at that path in the clone. Keep
credentials out of the manifest. Remove any corresponding URL entry from
`[http_hosts]` to avoid a separate curl check. The command verifies TLS
using the kubeconfig without installing the cluster CA in Ubuntu.

`lima prepare` picks up the file when creating a clone. For an existing
paused campaign, run these commands from the host checkout after adding,
changing or removing an entry. Uncommitted edits are sufficient.

```sh
opsx-build lima sync
opsx-build lima run -- preflight
```

Sync updates the clone's copy of the host declaration in
`/etc/opsx-build/campaign-network.json`. The guest wrapper grants nono proxied
HTTP(S) access to each declared host. Preflight runs in the guest from the
campaign root under mise and nono and leaves the campaign paused. Guest-only
changes to commands, timeouts or hosts are rejected before any probe runs.
Command checks require updated host and guest binaries. The existing
network-aware wrapper works unchanged.
[Campaign network file format](../README.md#campaign-network-requirements)

#### When a URL check uses a private CA

Only use these steps if you deliberately keep a curl URL probe. If curl
reports `unable to get local issuer certificate`, the clone needs the
public CA that signed the service certificate. For Kubernetes, use a trusted
kubeconfig on the host. Set `kubeconfig` to its path and `vm` to the campaign's
instance name from `opsx-build lima list`. Check that the selected cluster's
server matches the declared address.

```sh
kubectl --kubeconfig="$kubeconfig" config view --minify \
  -o jsonpath='{.clusters[0].cluster.server}{"\n"}'
```

For a cluster with a single CA certificate, run the following on the host.
It copies only that public certificate into the Ubuntu clone's system trust
store and repeats preflight.

```sh
kubectl --kubeconfig="$kubeconfig" config view --minify --flatten --raw \
  -o jsonpath='{.clusters[0].cluster.certificate-authority-data}' |
  openssl base64 -d -A |
  limactl shell --workdir /tmp "$vm" sudo -n openssl x509 \
    -out /usr/local/share/ca-certificates/campaign-cluster.crt &&
  limactl shell --workdir /tmp "$vm" sudo -n update-ca-certificates &&
  opsx-build lima run -- preflight
```

A passing `/readyz` check establishes HTTPS reachability. An acceptance gate
that uses Kubernetes also needs its own kubeconfig and credentials in the
clone, and the gate must select that cluster.

### Correct a blocked campaign from the host

Wait for the blocked run to exit. Edit the contract, acceptance files or campaign
settings in the **original host checkout**. From that directory, run:

```sh
opsx-build lima sync --resume
```

The launcher finds the existing clone, sends the edits, runs `accept-changes`
there and resumes its checkpoint. If the maintainer needs to inspect the VM's
latest implementation first, run `opsx-build lima export` before editing.

Use `opsx-build lima sync` on its own to transfer edits and leave the campaign
paused. For a blocker found by standalone preflight before a checkpoint exists,
sync the correction, then run `opsx-build lima run -- preflight`.

Sync includes tracked edits, deletions, staged changes, and new files visible to
Git. You can leave edits uncommitted. If the maintainer committed the fix, the
guest keeps that commit, merging compatible histories when both have advanced.
Ignored local files and private run data under `.git/opsx-build` stay on their
own side. If both checkouts changed the same file incompatibly, sync names it
and leaves the campaign paused. Ordinary `lima run -- --resume` continues with
the inputs already in the VM.

### Export a separate snapshot

For a separate, complete snapshot, use `opsx-build lima export /path/to/new-directory`.
For a completed run with an
independent acceptance gate, the exported `.git/opsx-build/last-run.json` has
`stage` set to `done`. The passing `result.json` and logs are under
`.git/opsx-build/acceptance/`.

### Remove an exported campaign clone

From the original host campaign directory, export the results and reclaim the
clone's disk in one command:

```sh
opsx-build lima export --cleanup
```

If you already exported with this version of the launcher, run
`opsx-build lima cleanup`. A separate snapshot also qualifies:
`opsx-build lima export /path/to/new-directory --cleanup`. Use a separate
snapshot to preserve a branch or stash that exists only in the guest.

Close guest shells and finish or pause the run before cleanup. The launcher
checks the recorded export against the host files and the current guest
checkout. It can briefly start a stopped clone to do this. If either copy
has changed, or the export predates cleanup support, export again. Once
verified, the launcher stops and deletes only this campaign's clone and
removes its registration. The exported checkout and reusable builder stay
available. Guest-local data outside the campaign checkout is discarded.

To release RAM and keep the clone for another run, use `limactl stop <clone-name>`.

### Use a Claude subscription on the builder

Run `claude setup-token` on the Lima host and save the token as a single line
in `~/.config/opsx-build/claude-token` with permissions `0600`. Use
`$XDG_CONFIG_HOME/opsx-build/` if the host sets `XDG_CONFIG_HOME`.

In the same host directory, put the guest's opsx-build configuration in
`lima-claude.toml`. Put the token reference on each connection so existing
campaigns can keep their recorded shared environment setting. For example,
these two profiles use Sonnet for delivery and Opus for frontier work.

```toml
[connections.anthropic]
model = "sonnet"

[connections.anthropic.env]
CLAUDE_CODE_OAUTH_TOKEN = { from_env = "CLAUDE_CODE_OAUTH_TOKEN" }

[connections.anthropic-frontier]
model = "opus"

[connections.anthropic-frontier.env]
CLAUDE_CODE_OAUTH_TOKEN = { from_env = "CLAUDE_CODE_OAUTH_TOKEN" }
```

For an interactive campaign on Ludwig, select the subscription when preparing
the clone. You can run this from a campaign checkout without an `opsx-build.lima.toml`:

```sh
opsx-build lima prepare --base campaign-sirocco --claude-subscription
opsx-build lima run -- --worker-connection=anthropic --frontier-connection=anthropic-frontier \
  --frontier-worker --stream-agent=reasoning autoconfigure
opsx-build lima run -- execute
```

With this option, preparation reads the existing host `claude-token` file and
sets both the token and `OPSX_BUILD_CONFIG` in the clone. Run from a terminal
to use the dashboard and its keyboard controls. You can also open
`opsx-build lima shell` and run `opsx-campaign` there.

For per-run token forwarding, set `claude_subscription = true` in
`opsx-build.lima.toml` and omit the command-line flag. Each unattended
`lima run` then reads the current host token and sends it over SSH stdin.
Adding `--env CLAUDE_CODE_OAUTH_TOKEN` to that setup selects the same persistent
login as `--claude-subscription`.
Both modes copy the connection profiles from `lima-claude.toml` during preparation.

### Use ChatGPT Pro with Codex

Each fresh clone currently needs one device login. The worker and frontier
share it, and stopping and restarting that clone preserves it. Enable device
code login in your ChatGPT security settings. After `lima prepare`, open a
guest shell from the host campaign checkout on Ludwig.

```sh
opsx-build lima shell
```

Inside the guest, set `cli_auth_credentials_store = "file"` at the top level
of `~/.codex/config.toml`. Start the login, open the printed URL on your
workstation, and enter the code. Then check the status.

```sh
mise exec -- codex login --device-auth
mise exec -- codex login status
```

The status command should report `Logged in using ChatGPT`. The unattended
runner links to the guest's `~/.codex/auth.json`. The login stays on the
clone's disk, outside the campaign checkout that `lima export` copies.

Create `~/.config/opsx-build/` in the guest if needed. Add this connection to
its `config.toml` and select `codex` for both worker and frontier in the
campaign. Campaigns with an explicit Claude command, backend or model also
need those settings updated for Codex.

```toml
[connections.codex]
backend = "codex"
```

The Codex subscription connection needs HTTPS access to `chatgpt.com`.
In the guest's `~/.local/share/campaign-builder/network.json`, add
`"chatgpt.com"` to the existing `network.allow_domain` array. Leave the
existing domains in place. A successful `codex login status` checks the
saved login. Campaign preflight exercises the connection under nono.

Back in the campaign checkout on Ludwig, run `opsx-build lima run -- preflight`
for a supplied-contract campaign. For a campaign with a saved checkpoint,
`opsx-build lima run -- --resume` restarts the same clone after `limactl stop`
and reuses its login.

On 20 November 2026 the stop-and-resume test on Ludwig completed a second
delivery slice without another sign-in. The Sirocco campaign also passed
preflight and final acceptance with the same login. That clone had a guest
opsx-build binary that honors `--no-harness-sandbox` during Codex preflight.
As of that test, fresh clones from Ludwig's base need the `chatgpt.com` edit
and a [rebuilt guest opsx-build](#iterate-on-the-base) for Codex preflight.

## Manage a campaign clone manually

On Ludwig:

```sh
export PATH="$HOME/.local/bin:$PATH"
limactl clone campaign-base campaign-demo --cpus=8 --memory=16 --start
limactl shell campaign-demo
```

Inside the VM, install agent authentication and campaign-specific opsx-build
connection settings. Do that in the clone so the base remains reusable. Copy
an already prepared campaign with `limactl copy` from Ludwig; keep its Git
metadata and the relative locations of any declared dependency inputs.

For a prepared directory named `my-campaign` on Ludwig:

```sh
limactl copy --backend=rsync -r /path/to/my-campaign 'campaign-demo:~/campaigns/'
limactl shell --workdir=/home/andre.guest/campaigns/my-campaign campaign-demo
```

Use the rsync backend for campaigns: it preserves Git-tracked symlinks, including
OpenSpec's skill links. SCP recursively follows those links and changes the copy.

Run from the campaign directory:

```sh
opsx-campaign preflight
opsx-campaign execute
```

`opsx-campaign` invokes nono inside the guest and turns off the inner agent
harness sandbox, as the Amygdala launcher does. Its profile grants broad access
to the campaign, tools and guest OS, while keeping nono's own state private.
The shared Lima builder profile uses nono's `developer` network profile, adds
`proxy.golang.org` and `sum.golang.org` for Go module downloads and checksum
verification, and provides private loopback for local tests. The guest is
configured to install OpenSpec Propose, Apply, Verify and Archive. With
OpenSpec 2.1, opsx-build can discover workflows installed under `~/.agents/skills`
when the campaign has no matching workflow. The profile grants read access to
that directory. A small AppArmor allowance enables nono's namespaces on Ubuntu.
Adjust `~/.local/share/campaign-builder/network.json` for additional model
endpoints, registries or a campaign's Kubernetes API. Provisioning runs before
the campaign policy takes effect. Cluster credentials and cluster creation are
separate from installing Docker, kind and kubectl; the base creates no cluster.
The nono policy applies to the campaign process tree; container networking is
managed by Docker.

When stdin and stderr are terminals, `opsx-campaign` sends nono's diagnostic
logs to `~/.local/state/nono/opsx-campaign.log` in the guest so warnings cannot
overwrite the dashboard. It respects `XDG_STATE_HOME` and an explicit
`NONO_LOG_FILE`. Unattended runs keep their usual stderr output. The live
audit and the network denial report on failure are unchanged.

Stop a clone with `limactl stop campaign-demo`. Start it again with
`limactl start campaign-demo`; the installed tools and campaign work remain.

## Iterate on the base

If initial provisioning stops after Lima creates `campaign-base`, correct
the input and run `mise run provision` from this directory. This reapplies
the guest configuration to that VM. Use it only on the builder. Existing
snapshots are preserved.

To inspect the configuration in a running builder, use
`mise bootstrap status` from the guest home directory. To refresh a Git
build of opsx-build inside the guest, use
`mise install --force cargo:andrelucas/opsx-build`. Check the result with
`mise exec -- builder-check` and stop the builder before cloning.

To add a Python library, edit [guest/requirements.txt](guest/requirements.txt)
and run `mise run provision` on the base. Each guest bootstrap uses `uv pip`
to install the listed libraries into mise's Python. Campaigns can import
them with plain `python3` without activating a virtual environment.
`builder-check` verifies the imports before the snapshot.

## Software included

The campaign tools were inventoried on Amygdala on 19 November 2026:

- Claude Code, Codex, OpenCode, OpenSpec, opsx-build and nono.
- Rust/Cargo, Node/npm, Python with uv, Boto3, PyYAML, psutil and requests, Java.
- Go, Buf, protoc, both Go generators, gopls, gotestsum and Dapper.
- TLC, SANY, PlusCal, TLA+ XML/LaTeX tools and TLAPS with its backend provers.
- Docker, kind and kubectl.
- C/C++ build tools, Clang/LLD, CMake, Ninja, ccache, native development
  libraries, Git, rsync, jq, ripgrep, tmux and debugging/network utilities.

Ubuntu supplies the native packages. Mise manages the language runtimes and
downloaded CLIs. The manifest is the maintained software list; this is a first
iteration for refinement with actual campaigns.

## First validation on Ludwig

On 19 November 2026, before the Sirocco profile was split out, the prepared
base was stopped, snapshotted as `prepared`, and cloned as `campaign-check`
with 4 CPUs and 8 GiB RAM. The clone retained its installed tools and passed
`builder-check`. Further checks passed:

- TLC model checking.
- TLAPS proofs using SMT, Zenon, Isabelle and PTL under nono,
  plus strict rejection of an invalid theorem.
- PD/TiKV 8.5.8 startup and store registration under the campaign nono policy.
- Local TCP, an allowed GitHub request, a blocked unlisted domain, and blocked
  direct external TCP under the same nono policy.
- Docker container execution, Docker API access under nono, and a temporary
  kind cluster whose node became Ready. The temporary cluster was removed.
- Campaign-directory copying into the clone with `limactl copy`.
- Normal NTP synchronization with chrony.

Agent authentication and campaign-specific connections are still supplied in
each clone. No campaign was launched as part of these installation checks.

## Real Sirocco campaign checks

On 19 November 2026, `sirocco` was cloned on Ludwig with 8 CPUs, 16 GiB RAM
and a 100 GiB virtual disk. It contains a copy of
`kv-lifetime-owner-continuity-20261118` at commit `4fc4f2c`, under
`/home/andre.guest/campaigns/`. Amygdala's named agent connections and Claude
sign-in were copied into this clone. The base remains stopped and unchanged.

Standalone `opsx-campaign preflight` returned READY under the normal nono
policy, running from 16:54:09 to 16:54:26 GMT. The campaign working tree and HEAD
remained unchanged. The saved report is `.git/opsx-build/contract-preflight.json`
inside the campaign.

The maintained opsx-build `nono/preflight.py` environment checks also passed,
from 16:55:10 to 16:55:22 GMT: Go and generators, real gopls diagnostics, Git,
OpenSpec discovery, resolved configuration, module-selected compiler/cache
access, and agentic tool round trips with both Sonnet and Opus. The checker's
outer launcher uses `nono wrap`, which cannot create this profile's network
namespaces. Its unchanged checks were run through `nono run` instead:

```sh
# From the campaign directory in the guest; the staged script is in /tmp.
mise exec -- nono run \
  --profile "$HOME/.local/share/campaign-builder/network.json" --allow-cwd -- \
  python /tmp/environment-preflight.py --inside --campaign "$PWD" \
  --connection anthropic --connection anthropic-frontier --timeout 120
```

Host logs are `~/campaign-builder/sirocco-preflight.log` and
`~/campaign-builder/sirocco-environment-preflight.log` on Ludwig.

The separate Protocols 0.10.0 campaign exercised delivery and export on a
fresh 4-CPU, 8 GiB clone. After guest agent sign-in and bootstrap, the clone
was stopped. This command started the clone and completed delivery and
independent final acceptance without operator fixes.

```sh
opsx-build lima run -- --loop --obligation-inventory=obligations.json advance
```

The gate checked generated bindings and the packaged Go consumer with a fresh
module cache. `opsx-build lima export` produced a clean checkout at the accepted
commit, with the passing report and command logs intact. The clone was stopped
after export.
