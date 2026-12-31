#!/usr/bin/env python3
"""Builds crashed.tar.gz's contents: a lbug 0.21.2 database with an uncheckpointed lbug WAL.

usage: crash.py <0.21.2 service binary> <staged 0.21.0 extension dir> <new output dir>

The WAL records the extension files' absolute paths, so use a neutral extension dir (see README).
Uses fake_embedder.py from this directory (port 8765).
"""
import json, os, shutil, signal, socket, subprocess, sys, time

BIN, EXT, OUT = (os.path.abspath(a) for a in sys.argv[1:4])
HERE = os.path.dirname(os.path.abspath(__file__))
G = "liminis"
ENV = {
    "PATH": os.environ["PATH"],
    "HOME": f"{OUT}/home",
    "LCG_LBUG_HOME": EXT,
    "LCG_EMBEDDING_URL": "http://127.0.0.1:8765/v1/embeddings",
}


class Service:
    def __init__(self):
        self.proc = subprocess.Popen([BIN], cwd=OUT, env=ENV)
        for _ in range(200):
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

    def stop(self, sig):
        self.sock.close()
        self.proc.send_signal(sig)
        self.proc.wait(timeout=60)


def entity(s, name, summary):
    s.call("knowledge_assert_entity", name=name, summary=summary, group_id=G)


def relationship(s, source, target, predicate, fact):
    s.call("knowledge_assert_relationship", source_name=source, target_name=target,
           predicate=predicate, fact=fact, group_id=G)


def episode(s, uuid, name, content):
    s.call("knowledge_query_cypher", query=(
        f"CREATE (:Episodic {{uuid: '{uuid}', name: '{name}', group_id: '{G}', "
        f"created_at: timestamp('2026-01-01 00:00:00'), source: 'text', "
        f"source_description: 'fixture', content: '{content}', "
        f"valid_at: timestamp('2026-01-01 00:00:00'), entity_edges: [], attributes: '{{}}'}})"))


os.makedirs(f"{OUT}/home")
os.chdir(OUT)
embedder = subprocess.Popen([sys.executable, "-I", f"{HERE}/fake_embedder.py"])
try:
    time.sleep(0.5)
    if embedder.poll() is not None:
        raise SystemExit("embedder did not start (port 8765 busy?)")

    s = Service()
    for name, summary in [("Alice", "Alice lives in Zürich"), ("Bob", "Bob works with Alice"),
                          ("Zürich", "A city in Switzerland"), ("東京", "Capital of Japan")]:
        entity(s, name, summary)
    relationship(s, "Alice", "Zürich", "LIVES_IN", "Alice → Zürich")
    relationship(s, "Alice", "Bob", "KNOWS", "Alice knows Bob")
    episode(s, "ep-nonascii", "non-ascii episode", "Alice — moved to Zürich, then visited 東京")
    episode(s, "ep-ascii", "ascii episode", "Bob met Alice at the office")
    s.call("knowledge_build_indices")
    s.stop(signal.SIGTERM)  # clean shutdown: lbug checkpoints

    s = Service()
    entity(s, "Carol", "Carol moved to München")
    entity(s, "München", "A city in Bavaria")
    relationship(s, "Carol", "München", "LIVES_IN", "Carol → München")
    episode(s, "ep-wal", "wal episode", "Carol arrived in München yesterday")
    s.stop(signal.SIGKILL)

    shutil.copy(".lcg/db/liminis.db", "t.db")
    shutil.copy(".lcg/db/liminis.db.wal", "t.db.wal")
finally:
    embedder.kill()
