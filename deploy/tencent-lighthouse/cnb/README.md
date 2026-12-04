# CNB Deploy Templates

The root `.cnb.yml` is intentionally source-controlled in GitHub because CNB is
a one-way mirror from GitHub. Do not add or edit `.cnb.yml` only on the CNB
side; the next GitHub sync will overwrite it.

The active root `.cnb.yml` does two things:

- runs Feishu bridge and version-drift checks when CNB receives `main`;
- builds Linux x64 release assets from `v*` tags, creates the CNB release, and
  uploads `codesmith-linux-x64`, `codesmith-tui-linux-x64`, and
  `codesmith-artifacts-sha256.txt`.

The files in this directory are retained as deploy-button templates for Tencent
Lighthouse. Copy only the deploy environment file after the Lighthouse instance
is already working manually:

```bash
mkdir -p .cnb
cp deploy/tencent-lighthouse/cnb/tag_deploy.yml.example .cnb/tag_deploy.yml
```

If you also need to customize `.cnb.yml`, edit the root file in GitHub and let
the one-way mirror carry it to CNB.

## Required CNB Secrets

Configure these as protected CNB environment variables or secrets:

- `LIGHTHOUSE_HOST`: public IP or DNS name of the Lighthouse instance
- `LIGHTHOUSE_SSH_TARGET`: SSH target, for example `ubuntu@203.0.113.10`
- `LIGHTHOUSE_SSH_PRIVATE_KEY`: private deploy key allowed to update the server
- `CODESMITH_REPO_BRANCH`: branch or tag to deploy, for example `main`

Optional:

- `CODESMITH_REPO_URL`: defaults to the CNB mirror URL
- `LIGHTHOUSE_SSH_PORT`: defaults to `22`

`scripts/tencent-lighthouse/bootstrap-ubuntu.sh` lays out the server side:

- `/opt/codesmith-workspace` is the runtime's working directory
  (`WorkingDirectory` in `codesmith-runtime.service`) and the bridge's
  `CODESMITH_WORKSPACE`; the bootstrap creates it with a `worktrees/`
  subdirectory.
- `/opt/codesmith-workspace/codesmith` is the source checkout — what this
  deploy updates and builds, and where `install-services.sh` and `doctor.sh`
  run from.
- `/opt/codesmith/bridge` is the Feishu bridge install.

Before pressing the deploy button the server should already have that layout
plus `/etc/codesmith/runtime.env`, `/etc/codesmith/feishu-bridge.env`, and the
`codesmith-runtime` / `codesmith-feishu-bridge` systemd services (the bridge
side is documented in
[integrations/feishu-bridge](../../../integrations/feishu-bridge/README.md)).

An existing deployment under the earlier `/opt/whalebro` root migrates like
this: stop both services, `mv /opt/whalebro /opt/codesmith-workspace` (when
the target already exists, move only its `codesmith` checkout into it), set
`CODESMITH_WORKSPACE=/opt/codesmith-workspace` in
`/etc/codesmith/feishu-bridge.env`, re-run
`sudo bash scripts/tencent-lighthouse/install-services.sh` from the moved
checkout to reinstall `codesmith-runtime.service`, then restart both services.
Two things do not survive the move on their own: a session recorded with a
cwd under `/opt/whalebro` names a path that no longer exists, and a git
worktree registered under the old root needs `git worktree repair` (run in the
moved checkout) before it can be entered again.

## Safety Notes

- Do not store Feishu App Secret or DeepSeek API keys in CNB. They belong in
  `/etc/codesmith/*.env` on Lighthouse.
- Do not expose `127.0.0.1:7878` through EdgeOne, a security group, or a public
  reverse proxy.
- Start with a manual deploy button. Automatic deploy on every `main` push is
  convenient later, but it can consume CNB quota and restart the phone bridge
  while a turn is active.
