<p align="center">
  <img src="docs/public/fil-mark.svg" width="72" height="72" alt="">
</p>

<h1 align="center">fil</h1>

<p align="center">Le gestionnaire de versions des agents LLM.<br>Des dizaines d'agents en parallèle, un seul historique.</p>

<p align="center"><a href="README.md">English</a> · <b>Français</b></p>

---

Git a été pensé pour des humains qui travaillent hors ligne. Les agents, eux, sont nombreux, toujours connectés, et lisent tout ce que l'outil leur répond. fil est écrit en Rust pour eux.

| Avec git, un agent… | Avec fil |
| --- | --- |
| se bloque sur `index.lock` quand d'autres travaillent en même temps | un workspace par agent, aucun verrou pour committer |
| reste coincé au milieu d'un rebase | un conflit est une donnée : `land` se termine toujours, avec le code 2 |
| perd du travail avec `reset --hard` | `fil undo` annule n'importe quelle opération |
| oublie `git add` | pas de staging : chaque commande enregistre les fichiers |
| lit des sorties verbeuses, un pager, des questions | texte stable à tabulations, `--json`, codes de sortie documentés |
| ne sait pas pourquoi une ligne existe | `fil why fichier ligne` donne l'intention et le transcript |

## En une minute

```bash
cargo install --path .

mkdir projet && cd projet
fil init
fil workspace add alice && cd alice
echo "hello" > hello.txt
fil ship -m "Add hello" --intent "Greet the user"   # commit + land sur main
fil status                                          # rien : tout est intégré
```

Deux agents qui modifient la même ligne obtiennent un conflit qu'on résout dans le fichier, sans jamais rester bloqué. Le [démarrage rapide](docs/content/docs/quickstart.fr.mdx) le montre pas à pas.

## Ce qu'il y a dedans

- **`land`** : rebase, fusion 3-way et compare-and-swap, avec reprise automatique ; atomique sur plusieurs trunks.
- **`land --verify "<tests>"`** : les tests tournent sur l'arbre fusionné avant que le trunk bouge.
- **Claims** : un agent réclame un chemin avant d'y travailler, les autres le voient.
- **Le pourquoi** : chaque changeset garde son intention et, si on veut, le transcript de l'agent.
- **Pare-feu à secrets** : un fichier qui contient une clé n'entre jamais dans l'historique.
- **`fil release`** : une version nommée qui ne bouge plus, avec des notes faites des intentions.
- **`fil review`** : ce qui a été intégré, classé par risque.
- **`fil mcp`** : un serveur MCP pour Claude Code, Cursor et les autres.
- **`fil serve`** : une interface web locale (code, changesets, agents en direct).
- **`shell/fil-prompt.sh`** : le workspace et son état dans le prompt (zsh, bash, powerlevel10k).
- **`fil import`** / **`fil export`** : reprend l'historique d'un dépôt git, et le renvoie (`--push` vers GitHub).

## Documentation

La documentation complète, en anglais et en français, est en ligne sur **https://sasnovacat08.github.io/fil/fr/**. Ses sources sont dans [`docs/`](docs/) ; pour la lire en local :

```bash
cd docs && npm install && npm run dev    # http://localhost:3000/fr
```

Pour donner les bonnes instructions à vos agents, commencez par le guide [Faire travailler des agents](docs/content/docs/guides/agents.fr.mdx).

## Développer

```bash
cargo test                                            # tests unitaires et scénarios
python3 scripts/monkey.py target/release/fil 1 300    # monkey testing (après cargo build --release)
scripts/chaos.sh target/release/fil /tmp/fil-chaos    # chaos testing
```

## État

fil est un prototype : le format de stockage peut encore changer. Voir les [limites connues](docs/content/docs/reference/limits.fr.mdx) et la [feuille de route](docs/content/docs/roadmap.fr.mdx).
