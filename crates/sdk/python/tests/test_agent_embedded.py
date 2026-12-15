"""Agent-embedded parity pins.

The Agent wrapper is the MRFC-0040 unified interface; embedded mode must
behave like the native surface. Authored RED (2026-09-16): the wrapper
passed (type_name, properties, koid, subject, note) into the native
(subject, type_name, properties, semantic, roles) signature — every
embedded call through Agent failed — and the native remember had no koid
update path (the MCP mode's documented update surface).

Embedded identity: the process owner (subject "owner"), matching
session_init's contract.
"""

import pytest

from aikoql import Agent


@pytest.fixture
def db(tmp_path):
    agent = Agent.connect(str(tmp_path / "kb"))
    yield agent
    agent.close()


def test_embedded_remember_get_roundtrip(db):
    r = db.remember("note", {"topic": "pet", "body": "cats"})
    ko = db.get(r["koid"])
    assert ko["type_name"] == "note"
    assert ko["properties"]["topic"] == "pet"
    assert ko["properties"]["body"] == "cats"


def test_embedded_remember_with_koid_updates(db):
    r = db.remember("note", {"topic": "pet", "body": "cats", "seq": 1})
    upd = db.remember(
        "note", {"topic": "pet", "body": "cats.v2", "seq": 1}, koid=r["koid"]
    )
    assert upd["koid"] == r["koid"]
    ko = db.get(r["koid"])
    assert ko["properties"]["body"] == "cats.v2"
    # Kernel update REPLACES the property map — the restated fields survive.
    assert ko["properties"]["topic"] == "pet"
    assert ko["version"] == 2


def test_embedded_relate_and_traverse(db):
    a = db.remember("note", {"body": "A"})
    b = db.remember("event", {"label": "e0"})
    rel = db.relate(a["koid"], b["koid"], "mentions")
    assert rel["koid"] == a["koid"]
    hits = db.traverse(a["koid"], "mentions", 1)
    assert [h["koid"] for h in hits] == [b["koid"]]
    assert hits[0]["depth"] == 1


def test_embedded_vector_roundtrip(db):
    cats = db.remember(
        "note", {"topic": "pet", "body": "cats"},
        semantic={"embedding": [1.0, 0.0]},
    )
    db.remember(
        "note", {"topic": "pet", "body": "dogs"},
        semantic={"embedding": [0.0, 1.0]},
    )
    hits = db.find_similar(vector=[1.0, 0.0], k=2, fusion="vector_only")
    assert len(hits) == 2
    assert hits[0]["koid"] == cats["koid"]


def test_embedded_aikoql_sees_own_rows(db):
    db.remember("note", {"topic": "pet", "body": "cats"})
    out = db.aikoql('MATCH note WHERE topic == "pet" RETURN *')
    assert len(out) == 1
    assert out[0]["properties"]["body"] == "cats"


def test_close_releases_store_lock_for_immediate_reopen(tmp_path):
    # P5-M18: close() must release the store lock synchronously. The
    # maintainer's live thread holds a kernel clone and exits at its next
    # tick — up to 25 ms after close — so an immediate reopen (the
    # competitor harness's per-cell connect pattern) hits the aikoql-v2
    # WouldBlock lock. RED: the reopen fails with "held by another process".
    p = str(tmp_path / "kb")
    a1 = Agent.connect(p)
    a1.remember("note", {"body": "first"})
    a1.close()
    a2 = Agent.connect(p)
    assert a2.remember("note", {"body": "second"})["koid"]
    a2.close()


def test_embedded_forget_passes_koid_in_the_native_order(db):
    """The native forget is (subject, koid); the wrapper must map its
    (koid, mode, subject) onto it, not shift koid into the subject slot."""
    r = db.remember("note", {"topic": "pet", "body": "cats"})
    koid = r["koid"]
    db.forget(koid)  # default mode "tombstone", default subject
    gone = db.get(koid)
    assert gone is None or gone.get("lifecycle") == "deleted", \
        f"forget must tombstone {koid}: {gone}"
