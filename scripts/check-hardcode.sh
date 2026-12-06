#!/bin/sh
# Enforces AGENTS.md rule 2: no concrete repository URLs, owner/repo slugs or
# vendor hostnames in Rust sources. Deterministic, no network.
set -eu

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
hits=$(grep -rnoE "$url_re|$scp_re" $scan_dirs 2>/dev/null || true)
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
