#!/bin/sh
# Enforces the mechanical part of AGENTS.md rule 2: no concrete repository URLs
# or scp-style remotes on known hosting services in src/ and tests/. Bare
# owner/repo slugs and product names are not detected. Deterministic, no network.
set -eu

cd "$(dirname "$0")/.."

scan_dirs="src tests"
if [ ! -d tests ]; then
    scan_dirs="src"
fi

# Concrete repository / hosting URLs and scp-style remotes.
url_re='(https?|ssh)://([^/[:space:]]+@)?(www\.)?(github|gitlab|bitbucket|codeberg|gitea|sourcehut|sr\.ht)\.[a-z.]+/[A-Za-z0-9_.@-]+/[A-Za-z0-9_.@-]+'
scp_re='git@(github|gitlab|bitbucket|codeberg)\.[a-z.]+:[A-Za-z0-9_.@-]+/[A-Za-z0-9_.@-]+'

# Placeholders and local endpoints that rule 2 explicitly allows.
allow_re='example\.(invalid|com|org|net)|localhost|127\.0\.0\.1|0\.0\.0\.0'

# One output line per match: a real URL on a line that also mentions an
# allowed placeholder must still be reported.
# Status 1 means "no match"; 2 and above mean the scan itself failed.
status=0
hits=$(grep -rnoE "$url_re|$scp_re" $scan_dirs) || status=$?
if [ "$status" -ge 2 ]; then
    printf '%s\n' "error: hardcode guard could not scan $scan_dirs" >&2
    exit "$status"
fi
if [ -n "$hits" ]; then
    hits=$(printf '%s\n' "$hits" | grep -vE "$allow_re" || true)
fi

if [ -n "$hits" ]; then
    printf '%s\n' "error: AGENTS.md rule 2 violated - concrete repository reference in code:" >&2
    printf '%s\n' "$hits" | sed 's/^/  /' >&2
    printf '%s\n' "Use neutral placeholders such as example.invalid and example-app." >&2
    exit 1
fi

printf '%s\n' "hardcode guard: no concrete repository references in $scan_dirs"
