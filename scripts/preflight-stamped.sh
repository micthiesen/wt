#!/usr/bin/env bash
# Exit 0 when `cargo xtask preflight` passed on COMMIT, or on a recent
# ancestor of it whose only changes since are the release version in
# Cargo.toml and Cargo.lock and lines added to releases.toml (the commit
# `cargo xtask release` makes), so a release bump needs no second run. Used by .githooks/pre-push and by
# `cargo xtask release`, so both apply the same rule.
set -u
sha=$(git rev-parse --verify --quiet "${1:?usage: preflight-stamped.sh COMMIT}^{commit}") || exit 1
stamps="$(git rev-parse --path-format=absolute --git-common-dir)/wt-preflight"
[ -e "$stamps/$sha" ] && exit 0
for base in $(git rev-list --max-count=5 "$sha^" 2>/dev/null); do
    [ -e "$stamps/$base" ] || continue
    git diff --name-only "$base" "$sha" | grep -qvxE 'Cargo\.toml|Cargo\.lock|releases\.toml' && exit 1
    git diff -U0 "$base" "$sha" -- Cargo.toml Cargo.lock \
        | grep -E '^[+-][^+-]' | grep -qvE '^[+-]version = "[0-9][0-9.]*"$' && exit 1
    git diff -U0 "$base" "$sha" -- releases.toml | grep -qE '^-([^-]|$)' && exit 1
    exit 0
done
exit 1
