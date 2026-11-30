<p align="center">
  <img src="docs/public/fil-mark.svg" width="72" height="72" alt="">
</p>

<h1 align="center">fil</h1>

<p align="center">Version control for LLM agents.<br>Dozens of agents in parallel, one history.</p>

<p align="center"><b>English</b> · <a href="README.fr.md">Français</a></p>

---

Git was designed for humans working offline. Agents are many, always online, and read everything the tool tells them. fil is written in Rust for them.

| With git, an agent… | With fil |
| --- | --- |
| blocks on `index.lock` when others work at the same time | one workspace per agent, no lock to commit |
| gets stuck in the middle of a rebase | a conflict is data: `land` always completes, with exit code 2 |
| loses work with `reset --hard` | `fil undo` reverts any operation |
| forgets `git add` | no staging: every command records the files |
| reads verbose output, a pager, prompts | stable tab-separated text, `--json`, documented exit codes |
| doesn't know why a line exists | `fil why file line` gives the intent and the transcript |

## In one minute

```bash
cargo install --path .

mkdir project && cd project
fil init
fil workspace add alice && cd alice
echo "hello" > hello.txt
fil ship -m "Add hello" --intent "Greet the user"   # commit + land on main
fil status                                          # nothing: everything landed
```

Two agents editing the same line get a conflict they resolve in the file, without ever being stuck. The [quickstart](docs/content/docs/quickstart.mdx) walks through it.

## What's inside

- **`land`**: rebase, 3-way merge and compare-and-swap, with automatic retry; atomic across several trunks.
- **`land --verify "<tests>"`**: the tests run on the merged tree before the trunk moves.
- **Claims**: an agent claims a path before working on it, and the others see it.
- **The why**: every changeset keeps its intent and, optionally, the agent's transcript.
- **Secrets firewall**: a file that holds a key never enters the history.
- **`fil release`**: a named version that never moves, with notes made of the intents.
- **`fil review`**: what landed, ranked by risk.
- **`fil mcp`**: an MCP server for Claude Code, Cursor and others.
- **`fil serve`**: a local web UI (code, changesets, live agents).
- **`shell/fil-prompt.sh`**: the workspace and its state in your prompt (zsh, bash, powerlevel10k).
- **`fil import`** / **`fil export`**: brings in the history of a git repository, and sends it back (`--push` to GitHub).

## Documentation

The full documentation, in English and French, is online at **https://sasnovacat08.github.io/fil/**. Its sources are in [`docs/`](docs/); to read it locally:

```bash
cd docs && npm install && npm run dev    # http://localhost:3000
```

To give your agents the right instructions, start with the [Running agents](docs/content/docs/guides/agents.mdx) guide.

## Development

```bash
cargo test                                            # unit tests and scenarios
python3 scripts/monkey.py target/release/fil 1 300    # monkey testing (after cargo build --release)
scripts/chaos.sh target/release/fil /tmp/fil-chaos    # chaos testing
```

## Status

fil is a prototype: the storage format may still change. See the [known limits](docs/content/docs/reference/limits.mdx) and the [roadmap](docs/content/docs/roadmap.mdx).
