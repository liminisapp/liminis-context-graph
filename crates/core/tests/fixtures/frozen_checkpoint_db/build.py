#!/usr/bin/env python3
"""Builds frozen.tar.gz and frozen_with_active.tar.gz with a released 0.25.0 service (lbug 0.21.2).

usage: build.py <0.25.0 service binary> <its bundled .lbdb parent dir> <kill_on_remove.so> <out dir>

Linux only (LD_PRELOAD). Run it through build.sh; see README.md.
"""
import json, os, shutil, signal, socket, subprocess, sys, tarfile, time

BIN, EXT, SHIM, OUT = (os.path.abspath(a) for a in sys.argv[1:5])
HERE = os.path.dirname(os.path.abspath(__file__))
WS = "/w2/ws"  # the recorded extension paths come from EXT, so both stay neutral
SENTINEL = f"{WS}/armed"
DB = f"{WS}/.lcg/db/liminis.db"
ENV = {
    "PATH": os.environ["PATH"],
    "HOME": f"{WS}/home",
    "LCG_LBUG_HOME": EXT,
    "LCG_EMBEDDING_URL": "http://127.0.0.1:8765/v1/embeddings",
}


class Service:
    def __init__(self, preload=False):
        env = dict(ENV)
        if preload:
            env.update(LD_PRELOAD=SHIM, FROZEN_SENTINEL=SENTINEL)
        self.proc = subprocess.Popen([BIN], cwd=WS, env=env)
        for _ in range(400):
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                self.sock.connect(".lcg/service.sock")  # relative: AF_UNIX paths are short
                break
            except OSError:
                self.sock.close()
                if self.proc.poll() is not None:
                    raise SystemExit("service exited early")
                time.sleep(0.05)
        else:
            raise SystemExit("socket never came up")
        self.f = self.sock.makefile("r", encoding="utf-8")

    def call(self, method, **params):
        msg = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
        self.sock.sendall((json.dumps(msg) + "\n").encode())
        r = json.loads(self.f.readline())
        if "error" in r:
            raise SystemExit(f"{method} failed: {r['error']}")
        return r["result"]

    def stop(self, sig):
        self.f.close()
        self.sock.close()
        self.proc.send_signal(sig)
        return self.proc.wait(timeout=60)


def entity(s, name, summary, group="liminis"):
    s.call("knowledge_assert_entity", name=name, summary=summary, group_id=group)


def relationship(s, source, target, predicate, fact):
    s.call("knowledge_assert_relationship", source_name=source, target_name=target,
           predicate=predicate, fact=fact, group_id="liminis")


def episode(s, uuid, name, content):
    s.call("knowledge_query_cypher", query=(
        f"CREATE (:Episodic {{uuid: '{uuid}', name: '{name}', group_id: 'liminis', "
        f"created_at: timestamp('2026-01-01 00:00:00'), source: 'text', "
        f"source_description: 'fixture', content: '{content}', "
        f"valid_at: timestamp('2026-01-01 00:00:00'), entity_edges: [], attributes: '{{}}'}})"))


def anonymous(info):
    info.uid = info.gid = 0
    info.uname = info.gname = ""
    return info


def pack(name, files):
    """Writes <out>/<name> holding t.db, its companion files and the workspace log tree."""
    stage = f"/w2/stage-{name}"
    os.makedirs(stage)
    for suffix in files:
        shutil.copy(DB + suffix, f"{stage}/t.db{suffix}")
    shutil.copytree(f"{WS}/.lcg/wal", f"{stage}/wal",
                    ignore=shutil.ignore_patterns(".lock", "*.lock", ".checkpoints"))
    with tarfile.open(f"{OUT}/{name}", "w:gz") as tar:
        for entry in sorted(os.listdir(stage)):
            tar.add(f"{stage}/{entry}", arcname=entry, filter=anonymous)


os.makedirs(f"{WS}/home")
os.chdir(WS)
embedder = subprocess.Popen([sys.executable, "-I", f"{HERE}/fake_embedder.py"])
try:
    time.sleep(0.5)
    if embedder.poll() is not None:
        raise SystemExit("embedder did not start (port 8765 busy?)")

    # Rows that reach the data file through an ordinary, completed checkpoint.
    s = Service()
    for name, summary in [("Alice", "Alice lives in Zürich"), ("Bob", "Bob works with Alice"),
                          ("Zürich", "A city in Switzerland"), ("東京", "Capital of Japan")]:
        entity(s, name, summary)
    entity(s, "Otto", "Otto belongs to another group", group="other")
    relationship(s, "Alice", "Zürich", "LIVES_IN", "Alice → Zürich")
    relationship(s, "Alice", "Bob", "KNOWS", "Alice knows Bob")
    episode(s, "ep-nonascii", "non-ascii episode", "Alice — moved to Zürich, then visited 東京")
    episode(s, "ep-ascii", "ascii episode", "Bob met Alice at the office")
    s.call("knowledge_build_indices")
    s.stop(signal.SIGTERM)

    # More rows, then a shutdown whose checkpoint is killed between the two removals.
    s = Service(preload=True)
    entity(s, "Carol", "Carol moved to München")
    entity(s, "München", "A city in Bavaria")
    relationship(s, "Carol", "München", "LIVES_IN", "Carol → München")
    episode(s, "ep-wal", "frozen episode", "Carol arrived in München yesterday")
    open(SENTINEL, "w").close()
    code = s.stop(signal.SIGTERM)
    if code != -signal.SIGKILL:
        raise SystemExit(f"the shim did not kill the shutdown checkpoint (exit {code})")
    os.remove(SENTINEL)
    state = sorted(os.listdir(os.path.dirname(DB)))
    print("state after the killed checkpoint:", state)
    if not os.path.isfile(DB + ".wal.checkpoint") or os.path.exists(DB + ".shadow"):
        raise SystemExit("not the frozen-log-without-shadow state")
    pack("frozen.tar.gz", ["", ".wal.checkpoint"])

    # The same state plus an active log: hide the frozen log, write more, SIGKILL, restore it.
    os.rename(DB + ".wal.checkpoint", "/w2/held.wal.checkpoint")
    s = Service()
    entity(s, "Dave", "Dave moved to Berlin")
    entity(s, "Berlin", "Capital of Germany")
    relationship(s, "Dave", "Berlin", "LIVES_IN", "Dave → Berlin")
    episode(s, "ep-active", "active episode", "Dave arrived in Berlin today")
    s.stop(signal.SIGKILL)
    os.rename("/w2/held.wal.checkpoint", DB + ".wal.checkpoint")
    state = sorted(os.listdir(os.path.dirname(DB)))
    print("state with an active log:", state)
    if not os.path.isfile(DB + ".wal") or os.path.exists(DB + ".shadow"):
        raise SystemExit("no active log beside the frozen one")
    pack("frozen_with_active.tar.gz", ["", ".wal.checkpoint", ".wal"])
finally:
    embedder.kill()
