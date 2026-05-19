#!/usr/bin/env bash
#
# Sync the local tree-sitter-rsl checkout with this Zed extension.
#
# Zed installs grammars by `git clone <repository> --revision <commit>`,
# so for local-dev installs we point `[grammars.rsl].repository` at a
# `file://` URL of the sibling tree-sitter-rsl directory. This script:
#
#   1. Ensures tree-sitter-rsl is a git repository.
#   2. Regenerates the parser (`tree-sitter generate`).
#   3. Commits any pending changes so HEAD reflects the current source.
#   4. Rewrites the `commit = "..."` line in extension.toml to that HEAD.
#   5. Deletes Zed's stale grammar checkout so the next install pulls fresh.
#
# Re-run any time you edit `grammar.js`, then in Zed: command palette →
# "zed: install dev extension" → pick `editors/zed-rsl`.

set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
grammar_dir="$(cd "$here/../../tree-sitter-rsl" && pwd)"
extension_toml="$here/extension.toml"
zed_grammar_checkout="$here/grammars/rsl"

# 1) Make sure tree-sitter-rsl is a git repo with an initial commit.
if [[ ! -d "$grammar_dir/.git" ]]; then
  echo "==> initializing git in $grammar_dir"
  (cd "$grammar_dir" && git init -q -b main)
fi

# 2) Regenerate the parser so src/parser.c is current.
echo "==> running tree-sitter generate"
(cd "$grammar_dir" && pnpm exec tree-sitter generate >/dev/null)

# 3) Commit any pending changes.
pushd "$grammar_dir" >/dev/null
if [[ -n "$(git status --porcelain)" ]]; then
  echo "==> committing changes in tree-sitter-rsl"
  git add -A
  git -c user.email=dev@rsl.local -c user.name=dev commit -q -m "auto-sync from zed-rsl"
fi
commit="$(git rev-parse HEAD)"
popd >/dev/null
echo "==> HEAD is $commit"

# 4) Rewrite the commit line in extension.toml.
#    Mac sed: -i needs a backup-suffix arg; we use '' for no backup.
sed -i '' -E "s|^commit = \".*\"|commit = \"$commit\"|" "$extension_toml"
echo "==> updated $extension_toml"

# 5) Drop Zed's previous checkout so it clones fresh on the next install.
if [[ -e "$zed_grammar_checkout" ]]; then
  echo "==> removing stale $zed_grammar_checkout"
  rm -rf "$zed_grammar_checkout"
fi

echo
echo "done. Now in Zed: \`zed: install dev extension\` → $here"
