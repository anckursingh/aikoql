"""Structured, provenance-preserving retrieval over agent experience.

Pair an index of authorized experience with AIKOQL's native semantic retrieval.
Observed state, recorded actions and unverified agent beliefs remain distinct.
"""

from __future__ import annotations

import hashlib
import json
import math
import re
import secrets
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from collections import defaultdict
from contextlib import closing
from datetime import datetime
from pathlib import Path
from typing import Callable
from urllib.parse import unquote, urlsplit


STOP = set("a an the of to and or in on at for from by with is are was were be been being it its this that these those which what where when how do does did have has had can could would should i we you my our your please answer final question based given using use mark following option options select true false".split())
WORD = re.compile(r"[\w][\w-]*", re.UNICODE)
TITLE = re.compile(r"RootWebArea\s+['\"]([^'\"]+)")
NODE_ID = re.compile(r"(?m)^\s*\[\d+\]\s*")
CONTROL = re.compile(r"^\s*(?:\[\d+\]\s*)?([\w-]+)\s+['\"]([^'\"]{1,240})['\"](.*)$")
QUOTED = re.compile(r"[`\"]([^`\"]{2,100})[`\"]")


def terms(text: str) -> list[str]:
    return list(dict.fromkeys(w.casefold() for w in WORD.findall(text) if len(w) > 1 and w.casefold() not in STOP))


def search_expression(text: str) -> str:
    words = terms(text)[:24]
    return " OR ".join('"' + word.replace('"', '""') + '"' for word in words)


def _observation_time(value: str) -> int | None:
    try:
        parsed = datetime.fromisoformat(value[:-1] + '+00:00' if value.endswith('Z') else value)
        if parsed.tzinfo is None or parsed.utcoffset() is None:
            return None
        return int(parsed.timestamp() * 1000)
    except (ValueError, OverflowError, OSError):
        return None


def surface(state: dict) -> str:
    tree = str(state.get("accessibility_tree") or "")
    title = TITLE.search(tree)
    url = urlsplit(str(state.get("url") or ""))
    return " | ".join(part for part in (title.group(1) if title else "", unquote(url.path), unquote(url.query)) if part)


def split_observation(tree: str, limit: int = 4800) -> list[str]:
    """Keep whole adjacent lines and context; retain long individual values."""
    blocks, lines, size = [], [], 0
    for line in tree.splitlines():
        parts = [line[i:i + limit] for i in range(0, len(line), limit)] or [""]
        for part in parts:
            if lines and size + len(part) + 1 > limit:
                blocks.append("\n".join(lines))
                lines, size = [], 0
            lines.append(part)
            size += len(part) + 1
    if lines:
        blocks.append("\n".join(lines))
    return blocks


class ExperienceIndex:
    """A temporal projection of observed states, transitions and workflows."""

    def __init__(self, screenshot_root: Path | None = None, visual_encoder=None) -> None:
        self.db = sqlite3.connect(":memory:", check_same_thread=False)
        self.lock = threading.RLock()
        self.screenshot_root = screenshot_root.resolve() if screenshot_root else None
        self.visual_encoder = visual_encoder
        self._visual_cache = None
        self.db.executescript("""
            CREATE TABLE evidence (id INTEGER PRIMARY KEY, trajectory TEXT, step INTEGER,
              kind TEXT, surface TEXT, goal TEXT, body TEXT, previous TEXT, next TEXT, image TEXT);
            CREATE INDEX evidence_step ON evidence(trajectory,step);
            CREATE INDEX evidence_surface ON evidence(surface);
            CREATE VIRTUAL TABLE search USING fts5(surface, goal, body, tokenize='porter unicode61');
            CREATE TABLE inventory (trajectory TEXT PRIMARY KEY);
            CREATE TABLE fact (evidence_id INTEGER, ordinal INTEGER, role TEXT, label TEXT,
              attributes TEXT, PRIMARY KEY(evidence_id,ordinal));
            CREATE INDEX fact_label ON fact(label COLLATE NOCASE);
            CREATE TABLE visual (trajectory TEXT, step INTEGER, image TEXT, fingerprint TEXT,
              PRIMARY KEY(trajectory,step));
        """)
        self._create_source_tables()
        self.trajectories: set[str] = set()
        self._lexical_generation = 0
        self._lexical_df_revision: tuple[int, int] | None = None
        self._lexical_df: dict[str, int] = {}

    def _create_source_tables(self) -> None:
        self.db.execute("""CREATE TABLE IF NOT EXISTS source_record (
            evidence_id INTEGER PRIMARY KEY, locator TEXT NOT NULL, observed_at TEXT NOT NULL,
            modality TEXT NOT NULL, observed_ms INTEGER)""")
        columns = {row[1] for row in self.db.execute('PRAGMA table_info(source_record)')}
        if 'observed_ms' not in columns:
            self.db.execute('ALTER TABLE source_record ADD COLUMN observed_ms INTEGER')
            rows = self.db.execute('SELECT evidence_id,observed_at FROM source_record').fetchall()
            self.db.executemany('UPDATE source_record SET observed_ms=? WHERE evidence_id=?',
                                [(_observation_time(value), identifier) for identifier, value in rows])
        self.db.execute('CREATE INDEX IF NOT EXISTS source_observed ON source_record(observed_ms)')
        self.db.execute('''CREATE TABLE IF NOT EXISTS source_record_digest (
            source_id TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(source_id,digest))''')
        self.db.execute("""CREATE TABLE IF NOT EXISTS occurrence (
            evidence_id INTEGER NOT NULL, step INTEGER NOT NULL, previous TEXT NOT NULL DEFAULT '',
            next TEXT NOT NULL DEFAULT '', image TEXT NOT NULL DEFAULT '', PRIMARY KEY(evidence_id, step))""")
        occurrence_columns = {row[1] for row in self.db.execute('PRAGMA table_info(occurrence)')}
        for field in ('previous','next','image'):
            if field not in occurrence_columns:
                self.db.execute(f"ALTER TABLE occurrence ADD COLUMN {field} TEXT NOT NULL DEFAULT ''")
        self.db.execute("CREATE VIRTUAL TABLE IF NOT EXISTS source_search USING fts5(source_id UNINDEXED, body, tokenize='porter unicode61')")
        self.db.execute('''CREATE TABLE IF NOT EXISTS visual_embedding (
            trajectory TEXT NOT NULL, step INTEGER NOT NULL, model TEXT NOT NULL,
            dims INTEGER NOT NULL, vector BLOB NOT NULL, PRIMARY KEY(trajectory,step,model))''')

    def _index_source(self, source_id: str, replace: bool = False) -> None:
        records = self.db.execute('''SELECT e.surface, e.goal, e.body, s.observed_at, s.locator
            FROM evidence e LEFT JOIN source_record s ON s.evidence_id=e.id
            WHERE e.trajectory=? ORDER BY e.id''', (source_id,))
        text = '\n'.join(' '.join(value for value in row if value) for row in records)
        if replace:
            self.db.execute('DELETE FROM source_search WHERE source_id=?', (source_id,))
        self.db.execute('INSERT INTO source_search(source_id,body) VALUES(?,?)', (source_id, text))

    def _add(self, trajectory: str, step: int, kind: str, page: str, goal: str, body: str,
             previous: str = "", next_page: str = "", image: str = "") -> int:
        row = self.db.execute("INSERT INTO evidence(trajectory,step,kind,surface,goal,body,previous,next,image) VALUES(?,?,?,?,?,?,?,?,?)",
                              (trajectory, step, kind, page, goal, body, previous, next_page, image))
        self.db.execute("INSERT INTO search(rowid,surface,goal,body) VALUES(?,?,?,?)", (row.lastrowid, page, goal, body))
        if kind == 'observation':
            records = []
            for ordinal, line in enumerate(body.splitlines()):
                match = CONTROL.match(line)
                if match:
                    role, label, attributes = match.groups()
                    records.append((row.lastrowid, ordinal, role, label, attributes.strip()[:500]))
            self.db.executemany("INSERT INTO fact VALUES(?,?,?,?,?)", records)
        return row.lastrowid

    def insert_records(self, source_id: str, records: list[dict]) -> None:
        """Index authorized, verbatim evidence from a conversation, document or other source."""
        if not isinstance(source_id, str) or not source_id.strip() or not records:
            raise ValueError('a source identity and evidence records are required')
        with self.lock:
            if source_id in self.trajectories:
                raise ValueError(f'duplicate experience source {source_id}')
            with self.db:
                self._insert_source_records(source_id,records,0)
                self.db.execute('INSERT INTO inventory VALUES(?)', (source_id,))
                self.db.execute('INSERT INTO source_record_digest VALUES(?,?)',(source_id,'initialized'))
                self._index_source(source_id)
            self.trajectories.add(source_id)

    @staticmethod
    def _record_digest(kind, metadata, blocks, entities, image):
        canonical = json.dumps([kind,metadata,blocks,sorted(set(entities)),image],sort_keys=True,ensure_ascii=False)
        return hashlib.sha256(canonical.encode()).hexdigest()

    @staticmethod
    def _image_identity(name: str, path: Path | None) -> str:
        if path is None:
            return name
        digest = hashlib.sha256()
        with path.open('rb') as source:
            for block in iter(lambda:source.read(1024*1024),b''):
                digest.update(block)
        return f'{name}@{digest.hexdigest()}'

    def _insert_source_records(self, source_id: str, records: list[dict], step: int) -> int:
        initial = step
        for record in records:
            if not isinstance(record, dict) or not isinstance(record.get('text'), str) or not record['text'].strip():
                raise ValueError('evidence records require nonempty text')
            metadata = {key: record.get(key, '') for key in ('locator', 'observed_at', 'modality', 'surface', 'goal')}
            kind = record.get('kind', 'observation')
            entities = record.get('entities', [])
            if (kind not in ('observation', 'transition', 'workflow') or
                not all(isinstance(value, str) for value in metadata.values()) or
                not isinstance(entities, list) or not all(isinstance(label, str) and label.strip() for label in entities)):
                raise ValueError('invalid evidence kind, source metadata or entity labels')
            image = self._screenshot_path(record.get('image'))
            if record.get('image') and image is None:
                raise ValueError('image evidence is outside the configured source root or missing')
            blocks = split_observation(record['text'])
            image_name = str(record.get('image') or '')
            # Identical text alone cannot identify a particular occurrence.
            # Deduplicate only timestamped, located events or immutable image bytes.
            if image or metadata['locator'] and metadata['observed_at']:
                digest = self._record_digest(kind,metadata,blocks,entities,self._image_identity(image_name,image))
                added = self.db.execute('INSERT OR IGNORE INTO source_record_digest VALUES(?,?)', (source_id,digest))
                if not added.rowcount:
                    continue
            for block in blocks:
                identifier = self._add(source_id, step, kind, metadata['surface'], metadata['goal'], block,image=image_name)
                self.db.execute('INSERT INTO source_record VALUES(?,?,?,?,?)', (identifier, metadata['locator'], metadata['observed_at'], metadata['modality'], _observation_time(metadata['observed_at'])))
                labels = list(dict.fromkeys(entities))
                self.db.executemany('INSERT INTO fact VALUES(?,?,?,?,?)', [(identifier,-1-ordinal,'entity',label,'') for ordinal,label in enumerate(labels)])
            if image:
                self._index_visual(source_id, step, image)
            step += 1
        return step-initial

    def append_records(self, source_id: str, records: list[dict]) -> int:
        """Append new observations atomically; identical retries are consolidated."""
        if not records:
            return 0
        with self.lock, self.db:
            last = self.db.execute('''SELECT MAX(e.step) FROM evidence e JOIN source_record s ON e.id=s.evidence_id
                WHERE e.trajectory=?''', (source_id,)).fetchone()[0]
            if last is None:
                raise ValueError('append_records requires an existing generic source')
            self._backfill_record_digests(source_id)
            added = self._insert_source_records(source_id,records,last+1)
            if added:
                self._index_source(source_id,replace=True)
            return added

    def _backfill_record_digests(self, source_id: str) -> None:
        if self.db.execute('SELECT 1 FROM source_record_digest WHERE source_id=? LIMIT 1', (source_id,)).fetchone():
            return
        rows = self.db.execute('''SELECT e.id,e.step,e.kind,e.surface,e.goal,e.body,e.image,s.locator,s.observed_at,s.modality
            FROM evidence e JOIN source_record s ON e.id=s.evidence_id WHERE e.trajectory=? ORDER BY e.step,e.id''', (source_id,))
        groups = defaultdict(list)
        for row in rows:
            groups[row[1]].append(row)
        for group in groups.values():
            identifier,_,kind,surface,goal,_,image,locator,observed_at,modality = group[0]
            if not image and not (locator and observed_at):
                continue
            labels = [label for (label,) in self.db.execute('SELECT label FROM fact WHERE evidence_id=? AND ordinal<0', (identifier,))]
            metadata = {'surface':surface,'goal':goal,'locator':locator,'observed_at':observed_at,'modality':modality}
            # A migrated image row has no original byte hash; the current file
            # at that path may have changed. Never deduplicate new bytes against
            # evidence whose original image identity is unknown.
            historical_image = f'{image}@legacy-unknown' if image else ''
            digest = self._record_digest(kind,metadata,[row[5] for row in group],labels,historical_image)
            self.db.execute('INSERT OR IGNORE INTO source_record_digest VALUES(?,?)',(source_id,digest))
        self.db.execute('INSERT OR IGNORE INTO source_record_digest VALUES(?,?)',(source_id,'initialized'))

    def insert(self, trajectory: dict) -> None:
        identifier, goal = str(trajectory['id']), str(trajectory.get('goal') or '')
        states = [state for state in trajectory.get('states', []) if isinstance(state, dict)]
        seen = {}
        with self.lock, self.db:
            if identifier in self.trajectories:
                raise ValueError(f"duplicate experience trajectory {identifier}")
            self._insert_states(identifier, goal, states, seen)
            actions = [f"Step {i}: {s.get('action')}" for i, s in enumerate(states) if s.get('action') and s.get('action') != 'None']
            for block in split_observation('\n'.join(actions), 3500):
                self._add(identifier, -1, 'workflow', str(trajectory.get('environment') or ''), goal,
                          f"Recorded outcome: {trajectory.get('outcome')}\n{block}")
            self.db.execute("INSERT INTO inventory VALUES(?)", (identifier,))
            self._index_source(identifier)
            self.trajectories.add(identifier)

    def _insert_states(self, identifier: str, goal: str, states: list[dict], seen: dict) -> None:
        for i, state in enumerate(states):
            page = surface(state)
            previous = surface(states[i - 1]) if i else ''
            next_page = surface(states[i + 1]) if i + 1 < len(states) else ''
            tree = str(state.get('accessibility_tree') or '')
            action = str(state.get('action') or '')
            thought = str(state.get('thought') or '')
            for block in split_observation(tree):
                normalized = NODE_ID.sub('', block)
                identity = hashlib.sha256((page + normalized).encode()).digest()
                if identity in seen:
                    self.db.execute('INSERT OR IGNORE INTO occurrence VALUES(?,?,?,?,?)', (seen[identity], i, previous, next_page, str(state.get('screenshot') or '')))
                    continue
                evidence_id = self._add(identifier, i, 'observation', page, goal, block, previous, next_page, str(state.get('screenshot') or ''))
                seen[identity] = evidence_id
                self.db.execute('INSERT INTO occurrence VALUES(?,?,?,?,?)', (evidence_id, i, previous, next_page, str(state.get('screenshot') or '')))
            if action and action != 'None' or thought:
                self._add(identifier, i, 'transition', page, goal,
                          f"Recorded action: {action}\nAgent thought (unverified): {thought}\nNext observed surface: {next_page}", previous, next_page)
            image = self._screenshot_path(state.get('screenshot'))
            if image:
                self._index_visual(identifier, i, image)

    def _index_visual(self, source: str, step: int, image: Path) -> None:
        self.db.execute('INSERT INTO visual VALUES(?,?,?,?)', (source, step, str(image), visual_fingerprint(image)))
        if self.visual_encoder is None:
            return
        vector = _normalized_vector(self.visual_encoder.embed_image(image))
        model = self.visual_encoder.model_id
        existing = self.db.execute('SELECT dims FROM visual_embedding WHERE model=? LIMIT 1', (model,)).fetchone()
        if existing and existing[0] != len(vector):
            raise ValueError('visual encoder dimension changed for the same model identity')
        self.db.execute('INSERT INTO visual_embedding VALUES(?,?,?,?,?)',
                        (source, step, model, len(vector), struct.pack(f'<{len(vector)}f', *vector)))
        self._visual_cache = None

    def _screenshot_path(self, value: object) -> Path | None:
        if not self.screenshot_root or not isinstance(value, str) or not value:
            return None
        relative = Path(value)
        if relative.is_absolute():
            return None
        for candidate in (self.screenshot_root / relative, self.screenshot_root / Path(*relative.parts[1:])):
            path = candidate.resolve()
            if path.is_relative_to(self.screenshot_root) and path.is_file():
                return path
        return None

    def visual_search(self, query_image: str, limit: int = 4) -> list[dict]:
        """Find visually similar observed screens, then return their source states."""
        if self.visual_encoder is not None:
            semantic = self._visual_vector_search(self.visual_encoder.embed_image(Path(query_image)), limit)
            if semantic:
                return semantic
        with self.lock:
            rows = self.db.execute("SELECT trajectory,step,image,fingerprint FROM visual").fetchall()
            if not rows:
                return []
            fingerprint = int(visual_fingerprint(Path(query_image)), 16)
            ranked = sorted(rows, key=lambda row: bin(fingerprint ^ int(row[3], 16)).count('1'))[:limit]
            result = []
            for trajectory, step, image, _ in ranked:
                item = self._visual_observation(trajectory, step)
                if item:
                    result.append(item)
            return result

    def _visual_observation(self, source: str, step: int) -> dict | None:
        row = self.db.execute('''SELECT e.id FROM evidence e LEFT JOIN occurrence o ON o.evidence_id=e.id
            WHERE e.trajectory=? AND (e.step=? OR o.step=?) AND e.kind='observation'
            ORDER BY e.id LIMIT 1''', (source, step, step)).fetchone()
        if not row:
            return None
        item = self.get(row[0])
        occurrence = self.db.execute('SELECT previous,next,image FROM occurrence WHERE evidence_id=? AND step=?', (row[0],step)).fetchone()
        if occurrence:
            item.update(step=step, previous=occurrence[0], next=occurrence[1], image=occurrence[2])
        return item

    def visual_text_search(self, query: str, limit: int = 4) -> list[dict]:
        """Retrieve image evidence in a compatible multimodal embedding space."""
        if self.visual_encoder is None:
            return []
        return self._visual_vector_search(self.visual_encoder.embed_text(query), limit)

    def _visual_vector_search(self, vector: list[float], limit: int) -> list[dict]:
        import numpy as np
        if not 1 <= limit <= 100:
            raise ValueError('visual search limit must be between 1 and 100')
        query = np.asarray(_normalized_vector(vector), dtype=np.float32)
        model = self.visual_encoder.model_id
        with self.lock:
            if self._visual_cache is None or self._visual_cache[0] != model:
                rows = self.db.execute('SELECT trajectory,step,vector FROM visual_embedding WHERE model=? ORDER BY trajectory,step', (model,)).fetchall()
                if not rows:
                    return []
                matrix = np.stack([np.frombuffer(row[2], dtype='<f4') for row in rows])
                self._visual_cache = (model, [(row[0], row[1]) for row in rows], matrix)
            _, identities, matrix = self._visual_cache
            if matrix.shape[1] != len(query):
                raise ValueError('visual query and stored embedding dimensions differ')
            scores = matrix @ query
            positions = sorted(range(len(scores)), key=lambda position: (-scores[position], position))[:limit]
            result = []
            for position in positions:
                source, step = identities[position]
                item = self._visual_observation(source, step)
                if item:
                    result.append(item)
            return result

    def save(self, path: Path) -> None:
        with self.lock, closing(sqlite3.connect(path)) as output:
            self.db.backup(output)

    def load(self, path: Path) -> None:
        if not path.is_file():
            raise FileNotFoundError(path)
        with self.lock, closing(sqlite3.connect(path)) as source:
            source.backup(self.db)
            self._lexical_generation += 1
            self._visual_cache = None
            self._create_source_tables()
            self.trajectories = {row[0] for row in self.db.execute('SELECT trajectory FROM inventory')}
            indexed = {row[0] for row in self.db.execute('SELECT source_id FROM source_search')}
            with self.db:
                for source_id in sorted(self.trajectories - indexed):
                    self._index_source(source_id)

    def close(self) -> None:
        with self.lock:
            self.db.close()

    def search(self, queries: list[str], limit: int = 40) -> list[dict]:
        ranks: dict[int, float] = defaultdict(float)
        with self.lock:
            for query in queries:
                for rank, identifier in enumerate(self._search_ids(search_expression(query), limit)):
                    ranks[identifier] += 1 / (25 + rank)
            ordered = sorted(ranks, key=lambda identifier: (-ranks[identifier], identifier))[:limit]
            return [self.get(identifier) for identifier in ordered]

    def _search_ids(self, expression: str, limit: int) -> list[int]:
        if not expression:
            return []
        return [identifier for (identifier,) in self.db.execute(
            "SELECT rowid FROM search WHERE search MATCH ? ORDER BY bm25(search,4.0,1.0,2.0) LIMIT ?",
            (expression, limit))]

    def search_initial(self, query: str, limit: int = 40) -> tuple[list[dict], tuple[int, int]]:
        """Capture the initial result and a revision that detects intervening index writes."""
        with self.lock:
            return self.search([query], limit), (self._lexical_generation, self.db.total_changes)

    def search_reusing_initial(self, query: str, rewrites: list[str], initial: list[dict], revision: tuple[int, int],
                               limit: int = 40) -> list[dict]:
        """Fuse the initial result with rewrites. Requery if the index changed meanwhile."""
        with self.lock:
            if (self._lexical_generation, self.db.total_changes) != revision:
                return self.search([query, *rewrites], limit)
            if not rewrites:
                return initial[:limit]
            first = [item['id'] for item in initial]
            cached = {query: first}
            ranks: dict[int, float] = defaultdict(float)
            for text in [query, *rewrites]:
                if text not in cached:
                    cached[text] = self._search_ids(search_expression(text), limit)
                for position, identifier in enumerate(cached[text]):
                    ranks[identifier] += 1 / (25 + position)
            ordered = sorted(ranks, key=lambda identifier: (-ranks[identifier], identifier))[:limit]
            return [self.get(identifier) for identifier in ordered]

    def _document_frequency(self, atom: str) -> int:
        revision = (self._lexical_generation, self.db.total_changes)
        if self._lexical_df_revision != revision:
            self._lexical_df.clear()
            self._lexical_df_revision = revision
        if atom not in self._lexical_df:
            count = self.db.execute('SELECT COUNT(*) FROM search WHERE search MATCH ?', (atom,)).fetchone()[0]
            if len(self._lexical_df) >= 4096:
                self._lexical_df.pop(next(iter(self._lexical_df)))
            self._lexical_df[atom] = count
        return self._lexical_df[atom]

    def search_selective(self, query: str, limit: int = 40, *, max_terms: int = 6,
                         require_rare: bool = False) -> tuple[list[dict], dict]:
        """Experimental high-IDF FTS query pruning with a sparse-result fallback.

        Selection uses the index's actual tokenizer and document frequencies. The
        normal broad search remains available and is used when pruning is sparse.
        """
        if not 1 <= max_terms <= 24 or limit < 1:
            raise ValueError('invalid selective search limits')
        atoms = ['"' + word.replace('"', '""') + '"' for word in terms(query)[:24]]
        full = ' OR '.join(atoms)
        if not full:
            return [], {'expression': '', 'selected_terms': 0, 'fallback': False}
        with self.lock:
            frequencies = [(self._document_frequency(atom), i, atom) for i, atom in enumerate(atoms)]
            chosen = set([atom for count, _, atom in sorted(frequencies) if count > 0][:max_terms])
            selected = [atom for atom in atoms if atom in chosen]
            rare = ' OR '.join(selected)
            expression = f'({full}) AND ({rare})' if require_rare and rare and rare != full else rare
            ids = self._search_ids(expression, limit)
            fallback = expression != full and len(ids) < limit
            if fallback:
                expression = full
                ids = self._search_ids(full, limit)
            return [self.get(identifier) for identifier in ids], {
                'expression': expression, 'selected_terms': len(selected), 'fallback': fallback,
            }

    def search_with_margin(self, query: str, limit: int = 40) -> tuple[list[dict], float]:
        """Single-query FTS retrieval with relative top-two score separation."""
        expression = search_expression(query)
        if not expression:
            return [], 0.0
        with self.lock:
            rows = self.db.execute('''SELECT rowid, bm25(search,4.0,1.0,2.0) AS relevance
                FROM search WHERE search MATCH ? ORDER BY relevance, rowid LIMIT ?''',
                (expression, limit)).fetchall()
            items = [self.get(identifier) for identifier, _ in rows]
        if not rows:
            return items, 0.0
        if len(rows) == 1:
            return items, 1.0
        top, second = rows[0][1], rows[1][1]
        return items, max(0.0, min(1.0, (second-top)/max(abs(top), 1e-12)))

    def search_observations(self, query: str, *, observed_from: str | None = None,
                            observed_before: str | None = None, limit: int = 40) -> list[dict]:
        """Search records observed in a half-open interval with known time zones."""
        if not 1 <= limit <= 100:
            raise ValueError('observation search limit must be between 1 and 100')
        lower = _observation_time(observed_from) if observed_from is not None else None
        upper = _observation_time(observed_before) if observed_before is not None else None
        if (observed_from is not None and lower is None or observed_before is not None and upper is None
            or lower is None and upper is None or lower is not None and upper is not None and lower >= upper):
            raise ValueError('observation bounds require a valid time zone and increasing interval')
        expression = search_expression(query)
        if not expression:
            return []
        with self.lock:
            rows = self.db.execute('''SELECT search.rowid FROM search JOIN source_record s ON s.evidence_id=search.rowid
                WHERE search MATCH ? AND s.observed_ms IS NOT NULL AND (? IS NULL OR s.observed_ms>=?)
                AND (? IS NULL OR s.observed_ms<?) ORDER BY bm25(search,4.0,1.0,2.0), search.rowid LIMIT ?''',
                (expression, lower, lower, upper, upper, limit)).fetchall()
            return [self.get(identifier) for (identifier,) in rows]

    def search_sources(self, query: str, limit: int = 10, *, fusion: bool | None = None,
                       semantic_ranker: Callable[[str, list[str]], list[float]] | None = None) -> list[dict]:
        """Rank distinct source records at source and passage granularity."""
        if not 1 <= limit <= 100:
            raise ValueError('source search limit must be between 1 and 100')
        if fusion is None:
            fusion = semantic_ranker is not None
        expression = search_expression(query)
        if not expression:
            return []
        pool = min(100, max(40, limit * 4))
        semantic_sources, semantic_text = [], []
        with self.lock:
            lexical = [row[0] for row in self.db.execute('''SELECT source_id FROM source_search
                WHERE source_search MATCH ? ORDER BY bm25(source_search), source_id LIMIT ?''', (expression, pool))]
            legs = [(lexical, 1.0)]
            if fusion:
                passages = self.search([query], min(pool * 8, 320))
                legs.append((list(dict.fromkeys(item['trajectory'] for item in passages)), 1.0 if semantic_ranker is None else 0.5))
                entities = self.entity_search(query, pool)
                legs.append((list(dict.fromkeys(item['trajectory'] for item in entities)), 1.0))
                if semantic_ranker is not None:
                    semantic_sources = list(dict.fromkeys(source_id for leg, _ in legs for source_id in leg))[:pool]
                    semantic_text = self._semantic_source_passages(semantic_sources, passages)
        if semantic_sources:
            scores = semantic_ranker(query, semantic_text)
            if len(scores) != len(semantic_sources) or not all(math.isfinite(score) for score in scores):
                raise ValueError('semantic ranker returned invalid scores')
            ranked = sorted(zip(semantic_sources, scores), key=lambda pair: (-pair[1], pair[0]))
            legs.append(([source for source, _ in ranked], 2.0))
        ranks = defaultdict(float)
        for leg, weight in legs:
            for position, source_id in enumerate(leg):
                ranks[source_id] += weight / (25 + position)
        ordered = sorted(ranks, key=lambda source_id: (-ranks[source_id], source_id))[:limit]
        return [{'source_id': source_id, 'relevance': ranks[source_id]} for source_id in ordered]

    def _semantic_source_passages(self, sources: list[str], passages: list[dict]) -> list[str]:
        excerpts = defaultdict(list)
        for item in passages:
            if len(excerpts[item['trajectory']]) < 2:
                excerpts[item['trajectory']].append(item['body'][:1600])
        texts = []
        for source in sources:
            parts = excerpts[source]
            if not parts:
                row = self.db.execute('SELECT body FROM source_search WHERE source_id=?', (source,)).fetchone()
                parts = [row[0][:3200]] if row else []
            texts.append('\n'.join(parts))
        return texts

    def get(self, identifier: int) -> dict:
        with self.lock:
            row = self.db.execute("SELECT id,trajectory,step,kind,surface,goal,body,previous,next,image FROM evidence WHERE id=?", (identifier,)).fetchone()
            if row is None:
                raise KeyError(identifier)
            item = dict(zip(('id','trajectory','step','kind','surface','goal','body','previous','next','image'), row))
            source = self.db.execute('SELECT locator,observed_at,modality FROM source_record WHERE evidence_id=?', (identifier,)).fetchone()
            if source:
                item.update(zip(('locator','observed_at','modality'), source))
            steps = self.db.execute('SELECT step FROM occurrence WHERE evidence_id=? ORDER BY step', (identifier,)).fetchall()
            if len(steps) > 1:
                item['observed_steps'] = [step for (step,) in steps]
        return item

    def neighbors(self, item: dict) -> list[dict]:
        """Follow actual recorded temporal edges, including adjacent transitions."""
        if item['step'] < 0:
            return []
        with self.lock:
            steps = [item['step']]
            occurrences = item.get('observed_steps',[])
            if occurrences:
                steps.extend([occurrences[0],occurrences[-1]])
            ids = []
            for step in dict.fromkeys(steps):
                hits = self.db.execute("SELECT id FROM evidence WHERE trajectory=? AND step BETWEEN ? AND ? AND kind='transition' ORDER BY abs(step-?),step LIMIT 3",
                                       (item['trajectory'],step-1,step+1,step)).fetchall()
                ids.extend(identifier for (identifier,) in hits)
            return [self.get(identifier) for identifier in dict.fromkeys(ids) if identifier != item['id']]

    def facts(self, label: str, limit: int = 100) -> list[dict]:
        """Return observed surface-to-control edges, with source and state validity."""
        with self.lock:
            rows = self.db.execute("""SELECT e.id,e.trajectory,e.step,e.surface,f.role,f.label,f.attributes,f.ordinal
                FROM fact f JOIN evidence e ON e.id=f.evidence_id WHERE f.label=? COLLATE NOCASE
                ORDER BY e.trajectory,e.step,f.ordinal LIMIT ?""", (label, limit)).fetchall()
            return [dict(zip(('evidence_id','trajectory','step','surface','role','label','attributes','ordinal'), row)) for row in rows]

    def entity_search(self, query: str, limit: int = 8) -> list[dict]:
        """Follow exact named control entities to observations across trajectories."""
        labels = list(dict.fromkeys(match.strip() for match in QUOTED.findall(query)))[:6]
        words = WORD.findall(query)[:32]
        phrases = [' '.join(words[start:start+size]) for size in range(2, 7)
                   for start in range(len(words)-size+1)]
        labels.extend(phrases)
        labels.extend(word for word in words if any(char.isdigit() for char in word))
        labels = list(dict.fromkeys(labels))
        if not labels:
            return []
        collected = {}
        placeholders = ','.join('?' for _ in labels)
        with self.lock:
            rows = self.db.execute(f'''SELECT DISTINCT evidence_id FROM fact
                WHERE label COLLATE NOCASE IN ({placeholders}) ORDER BY evidence_id LIMIT 240''', labels).fetchall()
            for (identifier,) in rows:
                collected[identifier] = self.get(identifier)
        tokens = set(terms(query))
        return sorted(collected.values(), key=lambda item: (-len(tokens.intersection(terms(item['surface']+' '+item['body']))), item['id']))[:limit]


def format_evidence(item: dict) -> str:
    source = ''.join(f'\n{key}: {item[key]}' for key in ('locator', 'observed_at', 'modality', 'observed_steps') if item.get(key))
    return (f"[Evidence {item['id']}] Trajectory {item['trajectory']}, step {item['step']}, {item['kind']}{source}\n"
            f"Surface: {item['surface']}\nGoal: {item['goal'][:400]}\n{item['body']}\n"
            f"Previous surface: {item['previous']}\nNext surface: {item['next']}")


def diverse_candidates(items: list[dict], limit: int = 24) -> list[dict]:
    counts: dict[tuple[str, str], int] = defaultdict(int)
    selected = []
    for item in items:
        key = (item['trajectory'], item['surface'])
        if counts[key] >= 3:
            continue
        counts[key] += 1
        selected.append(item)
        if len(selected) == limit:
            break
    return selected


class CrossEncoder:
    """Use a locally cached relevance model on a bounded lexical candidate pool."""

    def __init__(self, path: str, device: str = 'cpu') -> None:
        import torch
        from transformers import AutoModelForSequenceClassification, AutoTokenizer
        self.torch = torch
        self.device = device
        torch.set_num_threads(2)
        self.tokenizer = AutoTokenizer.from_pretrained(path, local_files_only=True)
        self.model = AutoModelForSequenceClassification.from_pretrained(path, local_files_only=True).to(device).eval()
        self.lock = threading.Lock()

    def rank(self, query: str, items: list[dict]) -> list[dict]:
        if not items:
            return []
        tokens = set(terms(query))
        passages = []
        for item in items:
            lines = item['body'].splitlines()
            best = sorted(range(len(lines)), key=lambda index: -len(tokens.intersection(terms(lines[index]))))[:8]
            excerpt = '\n'.join(lines[i] for i in sorted(best))
            passages.append(f"{item['surface']}\n{item['goal'][:250]}\n{excerpt}")
        scores = []
        with self.lock, self.torch.inference_mode():
            for start in range(0, len(items), 8):
                batch = passages[start:start+8]
                inputs = self.tokenizer([query]*len(batch), batch, padding=True, truncation=True, max_length=256, return_tensors='pt').to(self.device)
                scores.extend(self.model(**inputs).logits.flatten().cpu().tolist())
        ranked = sorted(range(len(items)), key=lambda i: (-scores[i], i))
        # Preserve high-recall lexical candidates with reciprocal-rank fusion.
        positions = {i: rank for rank, i in enumerate(ranked)}
        order = sorted(range(len(items)), key=lambda i: -(1/(20+i)+1/(20+positions[i])))
        return [items[i] for i in order]


def ocr_image(path: str) -> str:
    executable = Path(r'C:\Program Files\Tesseract-OCR\tesseract.exe')
    command = str(executable) if executable.is_file() else 'tesseract'
    output = subprocess.run([command, path, 'stdout', '--psm', '11'], capture_output=True, timeout=30, check=True)
    return output.stdout.decode('utf-8', errors='replace').strip()


def visual_fingerprint(path: Path) -> str:
    """A compact layout fingerprint for near-duplicate screenshot retrieval."""
    from PIL import Image
    with Image.open(path) as image:
        thumbnail = image.convert('L').resize((9, 8))
        pixels = list(thumbnail.get_flattened_data() if hasattr(thumbnail, 'get_flattened_data') else thumbnail.getdata())
    value = 0
    for row in range(8):
        for col in range(8):
            value = (value << 1) | int(pixels[row * 9 + col] > pixels[row * 9 + col + 1])
    return f'{value:016x}'


def _normalized_vector(values: list[float]) -> list[float]:
    if not values or not all(math.isfinite(value) for value in values):
        raise ValueError('visual embedding must contain finite values')
    norm = math.sqrt(sum(value * value for value in values))
    if not math.isfinite(norm) or norm == 0:
        raise ValueError('visual embedding must have nonzero finite norm')
    return [value / norm for value in values]


def _bounded_evidence(value: str, limit: int) -> str:
    if limit <= 0:
        return ''
    if len(value) <= limit:
        return value
    # Keep server-created untrusted-content fences balanced when cutting a
    # native text record. A nonce prevents text inside the source from closing it.
    opening = re.search(r'⟦untrusted ([a-f0-9]{16})⟧', value)
    if not opening:
        return value[:limit]
    nonce = opening.group(1)
    markers = list(re.finditer(r'⟦(/?)untrusted '+nonce+r'⟧', value))
    cut = limit
    active = None
    for marker in markers:
        if marker.start() >= cut:
            break
        if marker.end() > cut:
            cut = marker.start()
            break
        active = None if marker.group(1) else marker
    if active is not None:
        close = f' ⟦/untrusted {nonce}⟧'
        cut = min(cut,limit-len(close))
        return value[:cut]+close if cut >= active.end() else value[:active.start()]
    return value[:cut]


class ClipVisualEncoder:
    """Optional CLIP image/text encoder. Model identity includes its revision."""

    def __init__(self, model: str, revision: str, device: str = 'cpu') -> None:
        import torch
        from transformers import AutoProcessor, CLIPModel
        if not re.fullmatch(r'[0-9a-f]{40}',revision):
            raise ValueError('visual encoder requires an immutable model commit SHA')
        self.torch = torch
        self.model_id = f'{model}@{revision}'
        self.device = device
        self.processor = AutoProcessor.from_pretrained(model, revision=revision)
        self.model = CLIPModel.from_pretrained(model, revision=revision).to(device).eval()

    def embed_image(self, path: Path) -> list[float]:
        from PIL import Image
        with Image.open(path) as image, self.torch.inference_mode():
            inputs = self.processor(images=image.convert('RGB'), return_tensors='pt').to(self.device)
            features = self.model.get_image_features(**inputs)
        return getattr(features, 'pooler_output', features)[0].float().cpu().tolist()

    def embed_text(self, text: str) -> list[float]:
        with self.torch.inference_mode():
            inputs = self.processor(text=[text], return_tensors='pt', truncation=True, padding=True).to(self.device)
            features = self.model.get_text_features(**inputs)
        return getattr(features, 'pooler_output', features)[0].float().cpu().tolist()


class EvidenceVerifier:
    """Assess a claim against retrieved, provenance-bearing passages with an NLI scorer.

    The scorer returns (entailment, neutral, contradiction) probabilities per
    passage. Thresholds should be calibrated on representative validation data.
    """

    def __init__(self, scorer, support_threshold: float | None = 0.8, contradiction_threshold: float | None = 0.8,
                 calibrator: Callable[[list[float]], list[float]] | None = None) -> None:
        if any(value is not None and not 0 < value <= 1 for value in (support_threshold,contradiction_threshold)):
            raise ValueError('verification thresholds must be in (0,1] or None for a disabled verdict')
        self.scorer = scorer
        self.support_threshold = support_threshold
        self.contradiction_threshold = contradiction_threshold
        self.calibrator = calibrator

    def verify(self, claim: str, evidence: list[dict]) -> dict:
        if not isinstance(claim, str) or not claim.strip():
            raise ValueError('verification requires a nonempty claim')
        passages = []
        for item in evidence:
            text = item.get('verification_text', item.get('value'))
            if (item.get('verification_eligible',True) and isinstance(item.get('source_id'),str)
                and item['source_id'] and isinstance(text,str) and text.strip()):
                passages.append((item['source_id'],text))
        support, contradiction = [], []
        scores = self.scorer(claim, [text for _, text in passages]) if passages else []
        if len(scores) != len(passages):
            raise ValueError('verification scorer returned the wrong number of results')
        for (source, _), probabilities in zip(passages, scores):
            chunks = probabilities if probabilities and isinstance(probabilities[0], (list, tuple)) else [probabilities]
            for chunk in chunks:
                if (len(chunk) != 3 or not all(math.isfinite(p) and 0 <= p <= 1 for p in chunk)
                    or not math.isclose(sum(chunk), 1.0, abs_tol=0.01)):
                    raise ValueError('verifier must return three normalized probabilities per passage chunk')
                if self.calibrator is not None:
                    chunk = self.calibrator(chunk)
                    if (len(chunk)!=3 or not all(math.isfinite(p) and 0<=p<=1 for p in chunk)
                        or not math.isclose(sum(chunk),1.0,abs_tol=0.01)):
                        raise ValueError('calibrator returned invalid probabilities')
                entailment, _, contradicted = chunk
                if self.support_threshold is not None and entailment >= self.support_threshold:
                    support.append(source)
                if self.contradiction_threshold is not None and contradicted >= self.contradiction_threshold:
                    contradiction.append(source)
        status = 'conflicted' if support and contradiction else 'supported' if support else 'contradicted' if contradiction else 'insufficient'
        return {'status': status, 'supporting_sources': list(dict.fromkeys(support)),
                'contradicting_sources': list(dict.fromkeys(contradiction)), 'evaluated_passages': len(passages)}


class NliCalibrator:
    """Apply a held-out, fitted multiclass log-probability calibration matrix."""

    def __init__(self, weights: list[list[float]], bias: list[float]) -> None:
        if (len(weights)!=3 or any(len(row)!=3 for row in weights) or len(bias)!=3
            or not all(math.isfinite(value) for row in weights for value in row)
            or not all(math.isfinite(value) for value in bias)):
            raise ValueError('NLI calibration requires a finite 3-by-3 matrix and three biases')
        self.weights = weights
        self.bias = bias

    def __call__(self, probabilities: list[float]) -> list[float]:
        if len(probabilities)!=3 or not all(math.isfinite(p) and 0<=p<=1 for p in probabilities):
            raise ValueError('calibrator requires three probabilities')
        logs = [math.log(max(p,1e-8)) for p in probabilities]
        scores = [bias+sum(weight*value for weight,value in zip(row,logs)) for row,bias in zip(self.weights,self.bias)]
        maximum = max(scores)
        values = [math.exp(score-maximum) for score in scores]
        total = sum(values)
        return [value/total for value in values]


class NliEvidenceScorer:
    """Optional local NLI model for evidence verification with a pinned model revision."""

    def __init__(self, model: str, revision: str, device: str = 'cpu') -> None:
        import torch
        from transformers import AutoModelForSequenceClassification, AutoTokenizer
        if not re.fullmatch(r'[0-9a-f]{40}',revision):
            raise ValueError('verification model requires an immutable commit SHA')
        self.torch = torch
        self.device = device
        self.model_id = f'{model}@{revision}'
        self.tokenizer = AutoTokenizer.from_pretrained(model, revision=revision)
        self.model = AutoModelForSequenceClassification.from_pretrained(model, revision=revision).to(device).eval()
        labels = {label.casefold(): index for index, label in self.model.config.id2label.items()}
        self.label_order = [labels[label] for label in ('entailment', 'neutral', 'contradiction')]

    def __call__(self, claim: str, passages: list[str]) -> list[list[tuple[float, float, float]]]:
        # A long observation may contain contradictory evidence at its end.
        # Score every overlapping chunk; keep the per-source grouping so both
        # entailment and contradiction can survive evidence aggregation.
        claim_tokens = self.tokenizer.encode(claim, add_special_tokens=False)
        width = 512 - len(claim_tokens) - self.tokenizer.num_special_tokens_to_add(pair=True) - 8
        if width < 32:
            raise ValueError('claim is too long for the configured verification model')
        snippets = []
        counts = []
        stride = width - min(64, width//4)
        for passage in passages:
            tokens = self.tokenizer.encode(passage, add_special_tokens=False)
            chunks = []
            for start in range(0, len(tokens), stride):
                chunks.append(self.tokenizer.decode(tokens[start:start+width], skip_special_tokens=True))
                if start + width >= len(tokens):
                    break
            counts.append(len(chunks))
            snippets.extend(chunks)
        scored = self.score_pairs([claim]*len(snippets), snippets)
        result, offset = [], 0
        for count in counts:
            result.append(scored[offset:offset+count])
            offset += count
        return result

    def score_pairs(self, claims: list[str], passages: list[str]) -> list[tuple[float, float, float]]:
        if len(claims) != len(passages):
            raise ValueError('claim and passage counts differ')
        output = []
        with self.torch.inference_mode():
            for start in range(0, len(passages), 16):
                batch = passages[start:start+16]
                inputs = self.tokenizer(batch, claims[start:start+16], padding=True, truncation=True,
                                        max_length=512, return_tensors='pt').to(self.device)
                logits = self.model(**inputs).logits.float()
                output.extend(tuple(row) for row in logits.softmax(dim=-1)[:, self.label_order].cpu().tolist())
        return output


class EvidenceController:
    """A bounded query planner and listwise relevance reranker using the budget gateway."""

    def __init__(self, base: str, token: str, model: str) -> None:
        self.url = base.rstrip('/') + '/chat/completions'
        self.token, self.model = token, model

    def _json(self, system: str, prompt: str, max_tokens: int = 512) -> dict:
        payload = {'model': self.model, 'messages': [{'role':'system','content':system}, {'role':'user','content':prompt}],
                   'temperature': 0.1, 'max_tokens': max_tokens, 'response_format': {'type':'json_object'}}
        request = urllib.request.Request(self.url, data=json.dumps(payload).encode(),
                                         headers={'Authorization':'Bearer '+self.token, 'Content-Type':'application/json'})
        for attempt in range(3):
            try:
                with urllib.request.urlopen(request, timeout=120) as response:
                    result = json.load(response)
                value = json.loads(result['choices'][0]['message']['content'])
                if not isinstance(value, dict):
                    raise ValueError('controller response must be a JSON object')
                return value
            except urllib.error.HTTPError as error:
                if error.code not in (408,429,500,502,503,504) or attempt==2:
                    raise
            except (OSError,ValueError,KeyError,TypeError,IndexError):
                if attempt==2:
                    raise
            time.sleep(2**attempt)

    def plan(self, question: str) -> list[str]:
        system = ("Generate retrieval queries for a memory of recorded facts, events and experience. Return JSON with queries, an array of 3-5 strings. "
                  "Retain exact entity labels, source names, dates, task and entity identifiers. Separate comparisons, before/after states, or procedure steps. "
                  "Remove final-answer formatting and answer choices unless a choice identifies the surface. Target observable evidence, do not answer the question.")
        result = self._json(system, question)
        queries = result.get('queries', [])
        if not isinstance(queries, list):
            raise ValueError('controller queries must be a list')
        return [q[:500] for q in queries[:5] if isinstance(q, str) and q.strip()]

    def rerank(self, question: str, evidence: list[dict]) -> list[int]:
        system = ("Rank actual memory observations for a downstream question-answering agent. Return JSON {\"ids\":[...]} with up to 12 integer evidence IDs, most useful first. "
                  "Prefer direct observations of the exact entity, source, requested value, before/after transition, or complete list. "
                  "Include complementary evidence for comparisons. Treat agent thoughts as uncertain. Never answer the question or create new evidence.")
        prompt = question + '\n\n' + '\n\n'.join(format_evidence(item) for item in evidence)
        result = self._json(system, prompt, 256)
        allowed = {item['id'] for item in evidence}
        ids = result.get('ids', [])
        if not isinstance(ids, list):
            raise ValueError('controller evidence IDs must be a list')
        return list(dict.fromkeys(i for i in ids if type(i) is int and i in allowed))[:12]


class ExperienceRetriever:
    """Plan, retrieve, rerank and assemble bounded evidence across retrieval legs.

    The native query callback must use the same authorized memory scope as the
    experience index. The controller selects evidence; the caller answers from it.
    """

    def __init__(self, index: ExperienceIndex, controller: EvidenceController | None,
                 cross_encoder: CrossEncoder | None, native_query: Callable[..., list[dict]], max_context_chars: int = 60000,
                 ocr_reader: Callable[[str], str] = ocr_image, controller_policy: str = 'always',
                 controller_margin: float = 0.15, controller_min_coverage: float = 0.5,
                 lexical_policy: str = 'broad') -> None:
        if max_context_chars < 1000:
            raise ValueError('experience retrieval needs at least 1000 context characters')
        self.index, self.controller, self.cross_encoder = index, controller, cross_encoder
        self.native_query = native_query
        self.ocr_reader = ocr_reader
        self.max_context_chars = max_context_chars
        if controller_policy not in ('always', 'adaptive', 'rerank_only', 'margin', 'none'):
            raise ValueError('unsupported controller policy')
        if not 0 <= controller_margin <= 1 or not 0 <= controller_min_coverage <= 1:
            raise ValueError('controller thresholds must be between zero and one')
        if lexical_policy not in ('broad', 'rare12'):
            raise ValueError('unsupported lexical policy')
        if lexical_policy == 'rare12' and controller_policy not in ('none', 'rerank_only'):
            raise ValueError('selective lexical retrieval requires a non-planning controller policy')
        self.lexical_policy = lexical_policy
        self.controller_policy = controller_policy
        self.controller_margin = controller_margin
        self.controller_min_coverage = controller_min_coverage

    def query(self, question: str, query_image: str | None = None) -> tuple[list[dict], dict]:
        stats = {'ocr_queries':0, 'image_queries_unsupported':0, 'controller_failures':0,
                 'controller_calls':0, 'native_failed':False, 'native_candidates':0,
                 'evidence_query_coverage':0.0, 'evidence_count':0,
                 'controller_plan_calls':0, 'controller_rerank_calls':0}
        image_text = self._image_text(query_image, stats)
        expanded = question + ('\nQuestion screenshot OCR (observed text):\n' + image_text if image_text else '')
        try:
            native = self.native_query(expanded, max_chars=self.max_context_chars)
            native = [item for item in native if isinstance(item, dict) and item.get('type')=='text' and isinstance(item.get('value'), str) and item['value'].strip()]
        except Exception as error:
            native = []
            stats['native_failed'] = True
            stats['native_error_type'] = type(error).__name__
        stats['native_candidates'] = len(native)
        candidates = self._candidates(question, expanded, query_image, stats)
        ordered = self._rank(expanded, candidates, stats)
        context, remaining = self._assemble(ordered, image_text, self._structured_budget(question, ordered, native))
        for item in native:
            if remaining <= 0:
                break
            value = _bounded_evidence(item['value'], remaining)
            if not value:
                continue
            record = {'type':'text', 'value':value}
            if isinstance(item.get('source_id'), str):
                record['source_id'] = item['source_id']
            if 'verification_eligible' in item:
                record['verification_eligible'] = bool(item['verification_eligible']) and len(value)==len(item['value'])
            if 'verification_text' in item and len(value)==len(item['value']):
                record['verification_text'] = item['verification_text']
            context.append(record)
            remaining -= len(value)
        stats['evidence_count'] = len(context) - int(bool(image_text))
        # OCR of the query is a search input; it is not corroborating historical evidence.
        stats['evidence_query_coverage'] = self._coverage(question, [item['value'] for item in context[int(bool(image_text)):]])
        return context, stats

    @staticmethod
    def _coverage(question: str, passages: list[str]) -> float:
        requested = set(terms(question))
        if not requested:
            return 0.0
        observed = set(terms('\n'.join(passages)))
        return len(requested & observed) / len(requested)

    def _structured_budget(self, question: str, ordered: list[dict], native: list[dict]) -> float:
        if not native:
            return 1.0
        if not ordered:
            return 0.0
        lexical = self._coverage(question, [item['body'] for item in ordered[:5]])
        semantic = self._coverage(question, [item['value'] for item in native[:5]])
        return max(0.35, min(0.85, 0.68 + 0.4 * (lexical - semantic)))

    def _use_controller(self, question: str, candidates: list[dict]) -> bool:
        if self.controller is None:
            return False
        if self.controller_policy == 'always':
            return True
        if not candidates or len(candidates) > 5:
            return True
        return self._coverage(question, [item['body'] for item in candidates[:3]]) < 0.8

    def _plan_controller(self, question: str, candidates: list[dict], stats: dict) -> bool:
        if self.controller is None or self.controller_policy in ('none', 'rerank_only'):
            return False
        if self.controller_policy == 'margin':
            return stats['controller_ambiguous']
        return self._use_controller(question, candidates)

    def _rerank_controller(self, question: str, candidates: list[dict], stats: dict) -> bool:
        if self.controller is None or self.controller_policy == 'none':
            return False
        if self.controller_policy == 'rerank_only':
            return True
        if self.controller_policy == 'margin':
            return stats['controller_ambiguous']
        return self._use_controller(question, candidates)

    def _image_text(self, query_image: str | None, stats: dict) -> str:
        if query_image is None:
            return ''
        try:
            text = self.ocr_reader(query_image)[:min(5000, self.max_context_chars // 4)]
            stats['ocr_queries'] += 1
            return text
        except (OSError, subprocess.SubprocessError):
            stats['image_queries_unsupported'] += 1
            return ''

    def _candidates(self, question: str, expanded: str, query_image: str | None, stats: dict) -> list[dict]:
        queries = [expanded]
        revision = None
        if self.lexical_policy == 'rare12':
            candidates, diagnostics = self.index.search_selective(expanded, 60, max_terms=12)
            stats['lexical_selected_terms'] = diagnostics['selected_terms']
            stats['lexical_fallback'] = diagnostics['fallback']
        elif self.controller_policy == 'margin':
            candidates, margin = self.index.search_with_margin(expanded, 60)
            coverage = self._coverage(expanded, [item['body'] for item in candidates[:3]])
            stats['controller_retrieval_margin'] = margin
            stats['controller_retrieval_coverage'] = coverage
            stats['controller_ambiguous'] = not candidates or margin < self.controller_margin or coverage < self.controller_min_coverage
        else:
            if self.controller is not None and self.controller_policy in ('always', 'adaptive'):
                candidates, revision = self.index.search_initial(expanded, 60)
            else:
                candidates = self.index.search(queries, 60)
        if self._plan_controller(expanded, candidates, stats):
            try:
                stats['controller_calls'] += 1
                stats['controller_plan_calls'] += 1
                queries.extend(self.controller.plan(expanded))
                if revision is None:
                    candidates = self.index.search(queries, 60)
                else:
                    candidates = self.index.search_reusing_initial(expanded, queries[1:], candidates, revision, 60)
            except (OSError, ValueError, KeyError, TypeError):
                stats['controller_failures'] += 1
        entities = self.index.entity_search(question)
        if entities:
            ordered = candidates[:10] + entities + candidates[10:]
            candidates = list({item['id']:item for item in ordered}.values())
        if query_image:
            try:
                visual = self.index.visual_search(query_image)
                visual_ids = {item['id'] for item in visual}
                candidates = visual + [item for item in candidates if item['id'] not in visual_ids]
            except (OSError, ValueError, RuntimeError):
                stats['visual_failed'] = True  # OCR and textual evidence remain available.
        elif self.index.visual_encoder and set(terms(question)).intersection({'image','photo','screenshot','chart','diagram','picture','visual','icon'}):
            try:
                visual = self.index.visual_text_search(question)
                visual_ids = {item['id'] for item in visual}
                candidates = visual + [item for item in candidates if item['id'] not in visual_ids]
            except (OSError, ValueError, RuntimeError):
                stats['visual_failed'] = True
        return diverse_candidates(candidates, 32)

    def _rank(self, question: str, candidates: list[dict], stats: dict) -> list[dict]:
        if self.cross_encoder:
            candidates = self.cross_encoder.rank(question, candidates)
        candidates = candidates[:18]
        selected = []
        if candidates and self._rerank_controller(question, candidates, stats):
            try:
                stats['controller_calls'] += 1
                stats['controller_rerank_calls'] += 1
                selected = self.controller.rerank(question, candidates)
            except (OSError, ValueError, KeyError, TypeError):
                stats['controller_failures'] += 1
        by_id = {item['id']:item for item in candidates}
        selected = list(dict.fromkeys(identifier for identifier in selected if identifier in by_id))
        return [by_id[i] for i in selected] + [item for item in candidates if item['id'] not in selected]

    def _assemble(self, ordered: list[dict], image_text: str, structured_fraction: float = 0.68) -> tuple[list[dict], int]:
        context, seen, remaining = [], set(), self.max_context_chars
        if image_text:
            context.append({'type':'text', 'value':'Question screenshot OCR (observed text):\n' + image_text})
            remaining -= len(context[-1]['value'])
        # Reserve a separate budget for native AIKOQL recall, even with many observations.
        budget = int(remaining * structured_fraction)
        for item in ordered[:12]:
            neighbors = self.index.neighbors(item)
            if item.get('observed_steps') and len(neighbors)>1:
                neighbors = [neighbors[0],neighbors[-1]]
            else:
                neighbors = neighbors[:1]
            for entry in [item, *neighbors]:
                if entry['id'] in seen:
                    continue
                text = format_evidence(entry)
                if len(text) > budget:
                    continue
                context.append({'type':'text', 'value':text,
                                'source_id':f"experience:{entry['trajectory']}:{entry['step']}:{entry['id']}",
                                'verification_eligible':entry['kind']=='observation',
                                'verification_text':entry['body'] if entry['kind']=='observation' else ''})
                seen.add(entry['id'])
                budget -= len(text)
                remaining -= len(text)
        return context, remaining


def native_memory_query(client, embed_query: Callable[[str], list[float]], embedding_model: str,
                        top_k: int = 30) -> Callable[..., list[dict]]:
    """Bind ExperienceRetriever to a server-mode Agent or McpClient's Memory KOs.

    The caller supplies the same embedding space used for its stored memories.
    The database performs model-aware RRF and enforces the client's authorization.
    """
    if not 1 <= top_k <= 50:
        raise ValueError('top_k must be between 1 and 50')

    def retrieve(query: str, max_chars: int) -> list[dict]:
        hits = client.find_similar(text=query, vector=embed_query(query), embedding_model=embedding_model,
                                   type_name='Memory', fusion='rrf', k=top_k, wait_for_freshness_ms=3000)
        if isinstance(hits, dict):
            hits = hits.get('results', [])
        context = []
        for hit in hits:
            if max_chars <= 0:
                break
            if hit.get('type_name') not in (None, 'Memory'):
                continue
            item = client.get(hit['koid'])
            if item.get('koid') != hit['koid'] or item.get('type_name') != 'Memory' or not isinstance(item.get('version'), int):
                continue
            if item.get('properties',{}).get('scope') not in ('private','shared'):
                continue  # generic find_similar/get has no authenticated run binding
            if hit.get('version') is not None and hit['version'] != item['version']:
                continue
            content = item.get('properties', {}).get('content')
            if not isinstance(content, str):
                continue
            prefix = f"Native memory {hit['koid']} version {item['version']}\n"
            if item.get('extensions', {}).get('trust') not in ('user','system'):
                nonce = secrets.token_hex(8)
                prefix += f'⟦untrusted {nonce}⟧ '
                suffix = f' ⟦/untrusted {nonce}⟧'
            else:
                suffix = ''
            body_budget = max_chars - len(prefix) - len(suffix)
            if body_budget <= 0:
                break
            value = prefix + content[:body_budget] + suffix
            context.append({'type':'text', 'value':value, 'source_id': f"memory:{hit['koid']}:{item['version']}",
                            'verification_eligible':item.get('extensions',{}).get('epistemic_status')=='verified' and len(content)<=body_budget,
                            'verification_text':content[:body_budget]})
            max_chars -= len(value)
        return context

    return retrieve


def native_experience_query(client, top_k: int = 10) -> Callable[..., list[dict]]:
    """Retrieve native experience KOs as evidence through an authenticated MCP client."""
    if not 1 <= top_k <= 50:
        raise ValueError('top_k must be between 1 and 50')

    def retrieve(query: str, max_chars: int) -> list[dict]:
        result = client.call_tool('find_experiences', {'task': query, 'mode': 'evidence', 'limit': top_k})
        if result.get('mode') != 'evidence' or not isinstance(result.get('matches'), list):
            raise ValueError('server did not return native experience evidence')
        context = []
        for hit in result['matches']:
            if max_chars <= 0:
                break
            provenance = json.dumps(hit.get('evidence'), ensure_ascii=False)
            fields = ('goal', 'action', 'outcome', 'lesson', 'causal_explanation', 'preconditions')
            content = '\n'.join(f'{key}: {hit[key]}' for key in fields if hit.get(key))
            value = _bounded_evidence(f"Native experience {hit['koid']} version {hit['version']}\nEvidence: {provenance}\n{content}", max_chars)
            if not value:
                continue
            context.append({'type': 'text', 'value': value,
                            'source_id': f"native-experience:{hit['koid']}:{hit['version']}",
                            'verification_eligible':hit.get('epistemic_status')=='verified'})
            max_chars -= len(value)
        return context

    return retrieve

class NativeExperienceStore:
    """Durable, owner-scoped experiential evidence backed by the AIKOQL kernel."""

    def __init__(self, client, encoders: dict[str, Callable[[str], list[float]]] | None = None):
        self.client = client
        self.encoders = dict(encoders or {})

    def append_records(self, batch_id: str, records: list[dict]) -> dict:
        """Replay with the same batch ID and records to recover the original receipt."""
        return self.client.call_tool('append_memory_evidence', {'batch_id': batch_id, 'records': records})

    def append_image(self, batch_id: str, source_id: str, image: Path, *,
                     description: str, visual_model: str, encode_image: Callable[[Path], list[float]],
                     event_id: str | None = None, observed_at_ms: int | None = None) -> dict:
        """Record an image embedding in the same revision-pinned model space as visual queries."""
        digest = hashlib.sha256()
        with tempfile.TemporaryDirectory() as work:
            snapshot = Path(work) / ('image' + image.suffix)
            with image.open('rb') as stream, snapshot.open('wb') as copied:
                for block in iter(lambda: stream.read(1024 * 1024), b''):
                    digest.update(block)
                    copied.write(block)
            vector = encode_image(snapshot)
        asset_hash = digest.hexdigest()
        record = {'source_id': source_id, 'content': description, 'modality': 'image',
                  'asset_sha256': asset_hash, 'event_id': event_id, 'observed_at_ms': observed_at_ms,
                  'vector': {'model': visual_model, 'values': vector},
                  'evidence': [{'source_artifact': source_id, 'revision': asset_hash,
                                'method': 'doc_extraction'}]}
        return self.append_records(batch_id, [record])

    def append_document(self, document_koid: str, batch_id: str, *,
                        text_model: str | None = None) -> list[dict]:
        """Project committed native OCR pages and extracted entities into durable memory.

        Uses current authorized document objects and their versioned provenance.
        Run document_ingest and document_commit through AIKOQL first.
        """
        records = []
        for kind in ('page', 'entity'):
            for item in self._document_objects(document_koid, kind):
                properties = item['properties']
                content = properties.get('text' if kind == 'page' else 'name')
                if not isinstance(content, str) or not content.strip():
                    continue
                for ordinal, block in enumerate(split_observation(content)):
                    record = {'source_id': document_koid,
                              'event_id': f"{item['koid']}:{item['version']}:{ordinal}:{text_model or 'lexical'}",
                              'content': block,
                              'modality': 'ocr' if properties.get('source') == 'ocr' else 'text',
                              'entities': [block] if kind == 'entity' and len(block.encode()) <= 1024 else [],
                              'evidence': [{'source_artifact': item['koid'], 'revision': str(item['version']),
                                            'location': f'{kind} passage {ordinal}', 'method': 'doc_extraction'}]}
                    if text_model is not None:
                        record['vector'] = {'model': text_model, 'values': self.encoders[text_model](block)}
                    records.append(record)
        return [self.append_records(f'{batch_id}:{start // 500}', records[start:start+500])
                for start in range(0, len(records), 500)]

    def _document_objects(self, document_koid: str, kind: str):
        offset = 0
        while offset is not None:
            page = self.client.call_tool('document_objects', {'koid': document_koid, 'kind': kind,
                                                             'offset': offset, 'limit': 100})
            for row in page['rows']:
                item = self.client.call_tool('get', {'koid': row['koid']})
                if item.get('koid') != row['koid'] or item.get('properties', {}).get('document') != document_koid:
                    raise ValueError('document evidence object identity changed')
                yield item
            next_offset = page.get('next_offset')
            if next_offset is not None and (not isinstance(next_offset, int) or next_offset <= offset):
                raise ValueError('invalid native document pagination')
            offset = next_offset

    def _search_response(self, query: str, limit: int = 10, *, vectors: list[dict] | None = None,
                         source_id: str | None = None, source_key: str | None = None,
                         observed_from_ms: int | None = None, observed_before_ms: int | None = None,
                         diagnostics: bool = False) -> dict:
        if vectors is None:
            vectors = [{'model': model, 'values': encode(query)} for model, encode in self.encoders.items()] if query.strip() else []
        args = {'text': query, 'limit': limit, 'vectors': vectors}
        for name, value in (('source_id', source_id), ('source_key', source_key), ('observed_from_ms', observed_from_ms),
                            ('observed_before_ms', observed_before_ms)):
            if value is not None:
                args[name] = value
        if diagnostics:
            args['diagnostics'] = True
        return self.client.call_tool('search_memory_evidence', args)

    def search_sources(self, query: str, limit: int = 10, *, vectors: list[dict] | None = None,
                       source_id: str | None = None, source_key: str | None = None, observed_from_ms: int | None = None,
                       observed_before_ms: int | None = None) -> list[dict]:
        return self._search_response(query, limit, vectors=vectors, source_id=source_id, source_key=source_key,
                                     observed_from_ms=observed_from_ms, observed_before_ms=observed_before_ms)['sources']

    def search_with_diagnostics(self, query: str, limit: int = 10, **filters) -> dict:
        """Return ranked evidence and index/posting/materialization diagnostics."""
        return self._search_response(query, limit, diagnostics=True, **filters)

    def walk_context(self, anchor_koid: str, *, max_hops: int = 2, max_nodes: int = 16,
                     entity_branches: int = 2, observed_from_ms: int | None = None,
                     observed_before_ms: int | None = None) -> dict:
        """Retrieve bounded observed chronology and exact entity bridges from the native engine."""
        args = {'anchor_koid': anchor_koid, 'max_hops': max_hops, 'max_nodes': max_nodes,
                'entity_branches': entity_branches}
        for name, value in (('observed_from_ms', observed_from_ms), ('observed_before_ms', observed_before_ms)):
            if value is not None:
                args[name] = value
        return self.client.call_tool('walk_memory_context', args)

    def assess_claim(self, claim: str, passages: list[dict], scorer, policy: dict) -> dict:
        """Apply a revision-pinned model policy to complete authorized observations.

        The NLI scorer runs locally or through the caller's configured model provider.
        The native engine reauthorizes versions and applies calibration and abstention.
        The verdict is a model assessment, with no epistemic state mutation.
        """
        if getattr(scorer, 'model_id', policy.get('model_id')) != policy.get('model_id'):
            raise ValueError('assessment model identity differs from the policy')
        complete = []
        for passage in passages:
            if not passage.get('model_assessment_eligible'):
                continue
            content = passage.get('content')
            if not isinstance(content, str):
                continue
            match = re.fullmatch(r'⟦untrusted ([a-f0-9]{16})⟧ (.*?) ⟦/untrusted \1⟧', content, flags=re.DOTALL)
            if match is None or not match.group(2).strip():
                continue
            complete.append((passage, match.group(2)))
        if len(complete) > 100:
            raise ValueError('assessment supports at most 100 complete passages; narrow retrieval first')
        scores = scorer(claim, [text for _, text in complete]) if complete else []
        if len(scores) != len(complete):
            raise ValueError('assessment scorer returned the wrong number of results')
        rows = []
        remaining_chunks = 4096
        for (passage, _), probabilities in zip(complete, scores):
            chunks = probabilities if probabilities and isinstance(probabilities[0], (list, tuple)) else [probabilities]
            fully_scored = 0 < len(chunks) <= min(512, remaining_chunks)
            if fully_scored:
                remaining_chunks -= len(chunks)
            rows.append({'koid': passage['koid'], 'version': passage['version'], 'complete': fully_scored,
                         'chunks': [[float(p) for p in chunk] for chunk in chunks] if fully_scored else []})
        return self.client.call_tool('assess_memory_evidence', {'claim': claim, 'policy': policy, 'scores': rows})

    def context(self, query: str, max_chars: int, limit: int = 10) -> list[dict]:
        """Return bounded, provenance-bearing context for ExperienceRetriever."""
        result = []
        for hit in self.search_sources(query, limit):
            for passage in hit['passages']:
                text = f"Native evidence {passage['koid']} version {passage['version']}\n{passage['content']}\nEvidence: {json.dumps(passage.get('evidence'), ensure_ascii=False)}"
                value = _bounded_evidence(text, max_chars)
                if value:
                    result.append({'type': 'text', 'value': value,
                                   'source_id': f"native-evidence:{passage['koid']}:{passage['version']}",
                                   'verification_eligible': False})
                    max_chars -= len(value)
        return result
