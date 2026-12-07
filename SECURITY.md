Languages: **English** · [German](SECURITY.de.md) · [Turkish](SECURITY.tr.md) · [Spanish](SECURITY.es.md) · [French](SECURITY.fr.md)

# Security Policy

`git2pkg` builds untrusted repositories inside containers and writes native
packages. Security reports are taken seriously, but this is a small,
maintainer-run project: the timelines below are best effort, not a commercial
guarantee.

## Supported versions

Security fixes are provided for the latest published release on the
[Releases](https://github.com/hyalcin70/git2pkg/releases) page, including the
current beta line. Older alpha or beta builds are not supported; please check
whether the problem still exists on the latest release before reporting it.

## Reporting a vulnerability

**Do not open a public issue for a security problem.**

Use GitHub's private vulnerability reporting:

1. Open <https://github.com/hyalcin70/git2pkg/security/advisories/new>.
2. Describe the problem and include the details listed below.
3. Do not attach third-party data, credentials or personal information.

Reports can be written in German, Turkish or English. Other languages are
welcome, but may take longer to process.

If the private form is unavailable, open a minimal public issue that asks for a
private channel. Do not include exploit details, affected hosts or proof of
concept code in that issue.

## What to include

- the `git2pkg --version` output, host distribution and version,
- the container engine (Podman or Docker) and its version,
- target format and image (for example `arch`, `debian:13`, `fedora:45`),
- a minimal reproduction: repository URL or a small synthetic repository,
  command line, and the failing step,
- observed and expected behaviour,
- the impact: code execution, path traversal, privilege escalation, data
  exposure, denial of service, package integrity, and so on,
- relevant log lines with secrets, tokens and personal paths removed.

## What to expect

- An acknowledgement within about seven days.
- An assessment and the next steps after the report has been reproduced.
- A fix in the next suitable release; the schedule depends on severity and
  complexity.
- Coordinated disclosure: the advisory is published after a fix or after an
  agreed deadline.
- Credit in the advisory if you want it.
- No bug bounty is offered.

## Scope

In scope are vulnerabilities in `git2pkg` itself, for example:

- command injection through repository URLs, refs, package names, build output
  or generated shell scripts,
- path traversal or unsafe symlink handling in workspaces, caches, staging
  trees, log files or package payloads,
- unsafe temporary files or permissions,
- validation gaps in the learning store, exported rules or imported files,
- container invocation and mount handling that exposes host data,
- leakage of host files, credentials or environment variables into logs or
  packages.

Out of scope:

- vulnerabilities in the project that is being built — report those upstream,
- vulnerabilities in Podman, Docker, the kernel or distribution packages,
- problems that require an already compromised host or root access,
- missing hardening that does not cross a trust boundary.

## Source integrity

The repository cache is refreshed fail-closed: a failed `fetch`, reset or clean
aborts the build, `git fsck` and a clean `git status` must pass, and the build
workspace must resolve to the verified commit. A requested ref is checked
against the commit fetched for it, and a full commit id must match character
for character. Host-side Git is hardened as well: hooks and a
repository-controlled `core.fsmonitor` are disabled
(`-c core.hooksPath=/dev/null -c core.fsmonitor=false`), and local config keys
that could execute a command (`core.sshCommand`, `credential.helper`,
`filter.*`, `submodule.*.update`, includes) are removed before the cache is
updated.

Opt-in hardening:

- `--require-signature` (GUI: "Require a signed tag or commit") refuses the
  build unless `git verify-tag`/`git verify-commit` accepts the source with a
  key in your GPG keyring.
- `--isolated-source` (GUI: "Build from an isolated source tree") extracts the
  verified commit with `git archive`, so the build tree contains no `.git`,
  hooks or local Git configuration. Projects that call `git describe` during
  their build need the normal mode.

These checks prove what git2pkg fetched for the given URL. They do not make a
compromised upstream trustworthy, and they do not replace signing the resulting
package.

## Important: build scripts are untrusted

`git2pkg` runs the project's own build scripts inside a container. The container
reduces risk but is not a complete security boundary. Use rootless Podman where
possible, build only repositories you trust, and do not add host mounts beyond
the ones `git2pkg` creates.

## Safe harbour

Good-faith security research is welcome. Do not access data that is not yours,
do not disrupt third-party services, and do not test against infrastructure you
do not own or have permission to test.
