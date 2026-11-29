import Link from 'next/link';
import { prefix } from '@/lib/i18n';

type Copy = {
  tagline: string;
  title: [string, string];
  lead: string;
  start: string;
  read: string;
  features: { title: string; body: string }[];
};

const copy: Record<string, Copy> = {
  fr: {
    tagline: 'fil — le gestionnaire de versions des agents LLM',
    title: ['Des dizaines d’agents LLM,', 'un seul historique.'],
    lead: 'Git a été pensé pour des humains hors ligne. fil est écrit en Rust pour des agents toujours connectés, qui travaillent en même temps et lisent tout ce que l’outil leur répond.',
    start: 'Démarrage rapide',
    read: 'Lire la doc',
    features: [
      { title: 'Pas de verrou, pas d’état bloqué', body: 'Un workspace par agent, une copie de travail capturée à chaque commande. Les conflits sont des données : land réussit toujours.' },
      { title: 'Land concurrent', body: 'Rebase, fusion 3-way, compare-and-swap avec reprise automatique. 50 agents en parallèle, zéro perte. Atomique sur plusieurs trunks.' },
      { title: 'Fait pour être lu par une machine', body: '--json partout, codes de sortie stables, provenance dans chaque changeset, undo de n’importe quelle opération.' },
      { title: 'Gros dépôts', body: 'Découpage en blocs selon le contenu pour les gros fichiers, workspaces partiels, fichiers lisibles sans être écrits sur le disque.' },
      { title: 'Revue par le risque', body: 'fil review classe ce qui a été intégré : chemins sensibles, suppressions, conflits résolus, taille.' },
      { title: 'Le pourquoi de chaque ligne', body: 'Chaque changeset garde son intention. fil why fichier ligne dit qui a écrit cette ligne, et pourquoi.' },
      { title: 'Des releases qui ne bougent plus', body: 'fil release nomme une version du trunk, avec des notes faites des intentions de tout ce qui a été intégré.' },
      { title: 'Un GitHub local', body: 'fil serve : code, changesets, diffs, agents en direct, activité et revue, dans votre navigateur.' },
    ],
  },
  en: {
    tagline: 'fil — version control for LLM agents',
    title: ['Dozens of LLM agents,', 'one history.'],
    lead: 'Git was designed for humans working offline. fil is written in Rust for agents that are always online, work at the same time, and read everything the tool tells them.',
    start: 'Quickstart',
    read: 'Read the docs',
    features: [
      { title: 'No lock, no stuck state', body: 'One workspace per agent, a working copy captured at every command. Conflicts are data: land always completes.' },
      { title: 'Concurrent land', body: 'Rebase, 3-way merge, compare-and-swap with automatic retry. 50 agents in parallel, nothing lost. Atomic across several trunks.' },
      { title: 'Built to be read by machines', body: '--json everywhere, stable exit codes, provenance in every changeset, undo for any operation.' },
      { title: 'Large repositories', body: 'Content-defined chunking for large files, sparse workspaces, files readable without being written to disk.' },
      { title: 'Review by risk', body: 'fil review ranks what landed: sensitive paths, deletions, resolved conflicts, size.' },
      { title: 'The why of every line', body: 'Every changeset keeps its intent. fil why file line tells who wrote that line, and why.' },
      { title: 'Releases that never move', body: 'fil release names a version of the trunk, with notes made of the intents of everything that landed.' },
      { title: 'A local GitHub', body: 'fil serve: code, changesets, diffs, live agents, activity and review, in your browser.' },
    ],
  },
};

export default async function HomePage({ params }: PageProps<'/[lang]'>) {
  const { lang } = await params;
  const t = copy[lang] ?? copy.en;
  const p = prefix(lang);
  return (
    <main className="flex flex-1 flex-col items-center px-4 py-16">
      <div className="max-w-3xl text-center">
        <svg viewBox="0 0 64 64" className="mx-auto mb-6 size-16" role="img" aria-label="fil">
          <defs><linearGradient id="fil-g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stopColor="#8D97EC" /><stop offset="1" stopColor="#5560C4" /></linearGradient></defs><path d="M32 0C56 0 64 8 64 32S56 64 32 64 0 56 0 32 8 0 32 0Z" fill="url(#fil-g)" /><path d="M7 45C18.27 45 27.5 39 27.5 30.44C27.5 23.16 25 19 22 19C19 19 16.5 23.16 16.5 30.44C16.5 39 23.48 45 32 45C40.52 45 47.5 39 47.5 30.44C47.5 23.16 45 19 42 19C39 19 36.5 23.16 36.5 30.44C36.5 39 45.73 45 57 45" fill="none" stroke="#fff" strokeWidth="4.5" strokeLinecap="round" />
        </svg>
        <p className="mb-4 font-mono text-sm text-fd-muted-foreground">{t.tagline}</p>
        <h1 className="mb-6 text-4xl font-bold tracking-tight sm:text-5xl">
          {t.title[0]}
          <br />
          {t.title[1]}
        </h1>
        <p className="mb-8 text-lg text-fd-muted-foreground">{t.lead}</p>
        <div className="flex flex-wrap justify-center gap-3">
          <Link href={`${p}/docs/quickstart`} className="rounded-lg bg-fd-primary px-5 py-2.5 font-medium text-fd-primary-foreground">
            {t.start}
          </Link>
          <Link href={`${p}/docs`} className="rounded-lg border px-5 py-2.5 font-medium">
            {t.read}
          </Link>
        </div>
      </div>
      <pre className="mt-12 w-full max-w-2xl overflow-x-auto rounded-xl border bg-fd-card p-5 text-left text-sm">
        <code>{`$ fil workspace add alice && cd alice
$ echo "hello" > hello.txt
$ fil status
A	hello.txt
$ fil ship -m "Add hello" --verify "cargo test"
committed 73e3444b0c1d
alice: landed 1 changeset(s) on main (verified in 812ms)`}</code>
      </pre>
      <div className="mt-16 grid w-full max-w-6xl gap-4 sm:grid-cols-2 lg:grid-cols-4">
        {t.features.map((f) => (
          <div key={f.title} className="rounded-xl border bg-fd-card p-5">
            <h2 className="mb-2 font-semibold">{f.title}</h2>
            <p className="text-sm text-fd-muted-foreground">{f.body}</p>
          </div>
        ))}
      </div>
    </main>
  );
}
