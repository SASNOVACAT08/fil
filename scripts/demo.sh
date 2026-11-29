#!/bin/sh
# Builds a demo repository with a few agents at work, then serves the web UI.
# usage: scripts/demo.sh <empty-dir> [git-repo-to-import]
set -eu
cargo build --release -q
FIL="$(pwd)/target/release/fil"
DEMO="$1"; GIT="${2:-}"
mkdir -p "$DEMO"; cd "$DEMO"
DEMO="$(pwd)"
"$FIL" init >/dev/null
if [ -n "$GIT" ]; then "$FIL" import "$GIT"; else
  "$FIL" workspace add seed seed >/dev/null
  (cd seed && mkdir -p src && printf 'fn main() {\n    println!("hello");\n}\n' > src/main.rs && printf '# demo\n' > README.md && "$FIL" commit -m "Initial commit" >/dev/null && "$FIL" land >/dev/null)
fi
# An agent rule: changes under these paths are high risk in `fil review`.
"$FIL" workspace add maintainer maintainer >/dev/null
(cd maintainer && printf 'crates/core\n.github\n' > .filreview && "$FIL" commit -m "Flag sensitive paths for review" >/dev/null && "$FIL" land >/dev/null)

FIRST=$("$FIL" ls | awk -F'\t' '$1=="file"{print $2}' | grep -E '\.(rs|md)$' | head -1)
# alice: lands two changes
"$FIL" workspace add alice alice >/dev/null
(cd alice && printf '\n// alice: tidy up\n' >> "$FIRST" && "$FIL" commit -m "Tidy up $(basename "$FIRST")" >/dev/null && "$FIL" land >/dev/null \
  && mkdir -p docs && printf '# Agents\n\nHow agents work on this repo.\n' > docs/AGENTS.md && "$FIL" commit -m "Document the agent workflow" >/dev/null && "$FIL" land >/dev/null)
# bob: edits the same line as carol, lands first
"$FIL" workspace add bob bob >/dev/null
"$FIL" workspace add carol carol >/dev/null
(cd bob && printf 'bob was here\n' > NOTES.txt && "$FIL" commit -m "Add notes" >/dev/null && "$FIL" land >/dev/null)
(cd carol && printf 'carol was here\n' > NOTES.txt && "$FIL" commit -m "Add my notes" >/dev/null && "$FIL" land >/dev/null || true)   # -> conflict
# dave: sparse, still editing
"$FIL" workspace add dave dave --sparse docs >/dev/null
(cd dave && "$FIL" claim docs --ttl 2h --intent "Rewrite the agent guide" >/dev/null && printf '\nMore docs from dave.\n' >> docs/AGENTS.md && "$FIL" status >/dev/null)
# erin: touches a sensitive path
"$FIL" workspace add erin erin >/dev/null
(cd erin && mkdir -p crates/core && printf 'pub const KEY_ROTATION_DAYS: u32 = 7;\n' > crates/core/policy.rs && rm -f "$FIRST" && printf '{"role":"user","text":"Keys live too long, rotate them weekly"}\n{"role":"assistant","tool":"write","file":"crates/core/policy.rs","text":"7-day rotation limits exposure if a key leaks"}\n' > ../erin-session.jsonl && "$FIL" commit -m "Rotate keys weekly; drop old file" --intent "Limit exposure if a key leaks" --trace ../erin-session.jsonl --meta model=claude-opus-5-5 >/dev/null && "$FIL" land --verify 'grep -q KEY_ROTATION crates/core/policy.rs' >/dev/null)
echo "demo repo in $DEMO"
