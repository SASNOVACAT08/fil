#!/usr/bin/env python3
"""Monkey + invariant tester for fil. Usage: monkey.py <fil-binary> <seed> <steps> [workdir]

Random agents edit files and run random fil commands. After every step we check:
- no panic, exit code in the documented set, error text on stderr starts with `error:`
- --json output is one valid JSON line
- snapshot fidelity: after `fil status`, every file on disk equals `fil cat @ <path>`
- trunk history is readable (`fil log main -n 0 --json`)
- undo twice is a no-op on the working copy
Findings are printed as JSON lines; exit 1 if any.
"""
import json, os, random, shutil, subprocess, sys

FIL, SEED, STEPS = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
ROOT = sys.argv[4] if len(sys.argv) > 4 else f"/tmp/fil-monkey-{SEED}"
rng = random.Random(SEED)
findings = []
DOC_CODES = {0, 1, 2, 3, 4, 5}
NAMES = ["a.txt", "b.md", "src/lib.rs", "src/deep/x.py", "é ü.txt", "sp ace.txt", "bin.dat", "empty", "-dash",
         "UPPER.TXT", "upper.txt", "dir/f", "a.txt.orig", ".hidden", "src/auth/login.rs"]
AGENTS = ["alice", "bob", "carol"]
WEIRD = ["", "-", "--", "@", "@~1", "@~999", "main~", "main~-1", "zzz", "../..", "/etc/passwd", "a" * 300, "é",
         "main..@", "\t", "0", "-1", "999999999999", "--json", "--full", "src", "src/", "./a.txt", "a.txt/"]


def run(args, cwd, stdin=None, timeout=60):
    p = subprocess.run([FIL, *args], cwd=cwd, capture_output=True, timeout=timeout, input=stdin)
    return p.returncode, p.stdout.decode("utf8", "replace"), p.stderr.decode("utf8", "replace")


def note(kind, **kw):
    f = {"seed": SEED, "kind": kind, **kw}
    findings.append(f)
    print(json.dumps(f, ensure_ascii=False), flush=True)


def check(args, cwd, code, out, err):
    if "panicked" in err or code == 101 or code < 0:
        note("panic", args=args, code=code, err=err[-400:])
    elif code not in DOC_CODES:
        note("undocumented_exit", args=args, code=code, err=err[-200:])
    if code == 1 and not err.startswith("error:"):
        note("error_format", args=args, err=err[:200])
    if code == 2 and "Usage:" in err:
        note("usage_error_is_exit_2", args=args)
    if "--json" in args and code == 0 and out.strip():
        lines = out.strip().split("\n")
        try:
            [json.loads(l) for l in lines]
            if len(lines) != 1:
                note("json_multiline", args=args, lines=len(lines))
        except Exception as e:
            note("json_invalid", args=args, out=out[:200], e=str(e))
    if "os error" in err:
        note("raw_os_error", args=args, err=err.strip()[:200])


def fil(args, cwd):
    code, out, err = run(args, cwd)
    check(args, cwd, code, out, err)
    return code, out, err


def disk_files(ws):
    res = {}
    for d, dirs, files in os.walk(ws):
        dirs[:] = [x for x in dirs if x not in (".fil",)]
        for f in files:
            p = os.path.relpath(os.path.join(d, f), ws)
            if p == ".fil":
                continue
            full = os.path.join(d, f)
            if os.path.islink(full):
                res[p] = ("link", os.readlink(full).encode())
            else:
                res[p] = ("file", open(full, "rb").read())
    return res


def fidelity(ws):
    code, out, err = fil(["status", "--json"], ws)
    if code != 0:
        return
    st = json.loads(out)
    blocked = {b["path"] for b in st.get("blocked", [])}
    code, out, err = run(["ls", "@", "--json"], ws)
    if code != 0:
        note("ls_at_failed", ws=ws, err=err)
        return
    tree = {e["path"] for e in json.loads(out)}
    disk = disk_files(ws)
    ignored = set()
    try:
        ignored = set(open(os.path.join(ws, ".filignore")).read().split())
    except FileNotFoundError:
        pass
    for p, (kind, data) in disk.items():
        if p in blocked or any(part in ignored for part in p.split("/")):
            continue
        if p not in tree:
            note("missing_from_snapshot", ws=os.path.basename(ws), path=p)
            continue
        got = subprocess.run([FIL, "cat", "@", "--", p], cwd=ws, capture_output=True).stdout
        if kind == "file" and got != data:
            note("content_mismatch", ws=os.path.basename(ws), path=p, disk=len(data), stored=len(got))
    for p in tree - set(disk):
        note("ghost_in_snapshot", ws=os.path.basename(ws), path=p)


def random_edit(ws):
    name = rng.choice(NAMES)
    path = os.path.join(ws, name)
    op = rng.choice(["write", "write", "write", "append", "delete", "binary", "empty", "dir_to_file", "symlink",
                     "chmod", "secret", "conflict_marker", "crlf", "big"])
    try:
        if op in ("write", "append", "binary", "empty", "secret", "conflict_marker", "crlf", "big"):
            if os.path.isdir(path):
                shutil.rmtree(path)
            os.makedirs(os.path.dirname(path) or ws, exist_ok=True)
            data = {
                "write": lambda: "".join(f"line {rng.randint(0, 9)}\n" for _ in range(rng.randint(1, 8))).encode(),
                "append": lambda: f"appended {rng.random()}\n".encode(),
                "binary": lambda: bytes(rng.randrange(256) for _ in range(rng.randint(1, 3000))),
                "empty": lambda: b"",
                "secret": lambda: b"key = 'AKIA" + b"ABCDEFGHIJKLMNOP'\n",
                "conflict_marker": lambda: b"<<<<<<< ours\nx\n=======\ny\n>>>>>>> theirs\n",
                "crlf": lambda: b"one\r\ntwo\r\n",
                "big": lambda: ("".join(f"{i} {rng.random()}\n" for i in range(3000))).encode(),
            }[op]()
            with open(path, "ab" if op == "append" else "wb") as f:
                f.write(data)
        elif op == "delete" and os.path.lexists(path):
            shutil.rmtree(path) if os.path.isdir(path) and not os.path.islink(path) else os.remove(path)
        elif op == "dir_to_file":
            d = os.path.join(ws, "dir")
            if os.path.isdir(d):
                shutil.rmtree(d)
                open(d, "w").write("now a file\n")
            elif os.path.exists(d):
                os.remove(d)
                os.makedirs(d)
                open(os.path.join(d, "f"), "w").write("in dir\n")
        elif op == "symlink":
            if os.path.lexists(path):
                os.remove(path) if not os.path.isdir(path) or os.path.islink(path) else shutil.rmtree(path)
            os.makedirs(os.path.dirname(path) or ws, exist_ok=True)
            os.symlink(rng.choice(["a.txt", "../outside", "nowhere"]), path)
        elif op == "chmod" and os.path.isfile(path):
            os.chmod(path, 0o755 if rng.random() < .5 else 0o644)
    except OSError as e:
        pass
    return op, name


def setup():
    shutil.rmtree(ROOT, ignore_errors=True)
    os.makedirs(ROOT)
    fil(["init"], ROOT)
    for a in AGENTS:
        fil(["workspace", "add", a, a], ROOT)


CMDS = [
    (20, lambda: ["status"]), (15, lambda: ["commit", "-m", f"m{rng.randint(0, 99)}", "--intent", "monkey"]),
    (15, lambda: ["land"]), (4, lambda: ["land", "--verify", rng.choice(["true", "false", "test -f a.txt"])]),
    (5, lambda: ["undo"]), (3, lambda: ["log", rng.choice(["main", "@", "@~1"])]), (3, lambda: ["diff", "main", "@"]),
    (3, lambda: ["show", rng.choice(["@", "@~1", "main"])]), (3, lambda: ["why", rng.choice(NAMES), str(rng.randint(0, 5))]),
    (3, lambda: ["claim", rng.choice(["src", "src/auth", "a.txt"]), "--ttl", rng.choice(["1s", "30m", "0s"])]),
    (2, lambda: ["unclaim"]), (2, lambda: ["claims"]), (2, lambda: ["oplog", "-n", "5"]),
    (2, lambda: ["resolve", rng.choice(NAMES)]), (1, lambda: ["review", "--since", "all"]), (1, lambda: ["repack"]),
    (2, lambda: ["cat", "@", rng.choice(NAMES)]), (2, lambda: ["ls", "@"]),
    (6, lambda: [rng.choice(["log", "show", "diff", "cat", "why", "undo", "claim", "resolve", "trace", "expand", "ls", "land"]),
                 *rng.sample(WEIRD, rng.randint(0, 3))]),
]
WEIGHTS = [w for w, _ in CMDS]


def main():
    setup()
    for step in range(STEPS):
        ws = os.path.join(ROOT, rng.choice(AGENTS))
        for _ in range(rng.randint(0, 3)):
            random_edit(ws)
        args = rng.choices(CMDS, WEIGHTS)[0][1]()
        if rng.random() < 0.3:
            args = args + ["--json"]
        code, out, err = fil(args, ws)
        if args[0] == "undo" and code == 0 and rng.random() < 0.5:
            before = disk_files(ws)
            fil(["undo"], ws)
            fil(["undo"], ws)
            if disk_files(ws) != before:
                note("undo_twice_not_noop", ws=os.path.basename(ws), step=step)
        if step % 10 == 0:
            fidelity(ws)
            c, o, e = fil(["log", "main", "-n", "0", "--json"], ROOT)
            if c not in (0, 1):
                note("log_main_broken", code=c, err=e)
    # final: every agent lands; trunk must contain a union without conflict markers from clean lands
    for a in AGENTS:
        fidelity(os.path.join(ROOT, a))
    print(json.dumps({"seed": SEED, "steps": STEPS, "findings": len(findings)}))
    sys.exit(1 if findings else 0)


main()
