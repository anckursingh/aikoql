#!/usr/bin/env python3
"""Dataset A: a seeded CRM and commerce fixture across three sources, with its foreign-key truth.

    python3 benchmarks/scripts/ontology_dataset_a.py --seed 7 --accounts 200 --out DIR

crm (Postgres), shop (SQLite) and events (MongoDB) hold one set of accounts under many names: buyer_id, client_key,
payer_no (stored as text), account_holder, a nested customer.id, and a plain account_id. The held-out split renames
every such alias from a pool dev never uses. It adds a composite key, a
many-to-many bridge, missing keys, duplicate accounts, inconsistent emails, dates and phones, and a legacy table
whose ids overlap the accounts but link to nothing. No key is declared: the truth file is the only place they live.
A canary rides in row values and descriptions, never in an identifier, so a leak test can look for it anywhere.
"""
import argparse, hashlib, json, os, pathlib, random, sqlite3, sys

# Bump when the generated data or names change: the truth hash moves, so old predictions are refused.
GENERATOR_VERSION = 4
# The columns that name another table's key without matching its name. Dev uses the first name of each role; the
# held-out split draws each from its own pool (per seed), never a dev name, so a rule tuned on dev names cannot
# carry over. A nested field is (outer, inner).
DEV_NAMES = {"client": "client_key", "holder": "account_holder", "buyer": "buyer_id", "payer": "payer_no",
             "customer": ("customer", "id"), "order": "order_no", "sku": "product_sku",
             "cust_no": "customer_no", "cust_name": "customer_name", "cust_phone": "phone_number",
             "prof_mail": "contact_email", "prof_name": "display_name"}
HELDOUT_NAMES = {"client": ["patron_key", "member_ref", "subscriber_code"],
                 "holder": ["requester", "raised_by", "opened_for"],
                 "buyer": ["shopper_id", "bill_to", "purchaser_ref"],
                 "payer": ["debtor_no", "billed_party", "remitter_ref"],
                 "customer": [("actor", "ref"), ("member", "uid"), ("visitor", "key")],
                 "order": ["basket_ref", "purchase_no", "sale_ref"],
                 "sku": ["item_code", "article_ref", "catalog_no"],
                 "cust_no": ["client_no", "patron_no"], "cust_name": ["contact_name", "person_name"],
                 "cust_phone": ["telephone", "mobile"],
                 "prof_mail": ["mailbox", "email_address"], "prof_name": ["nickname", "screen_name"]}


def _names(seed, split):
    if split == "dev":
        return dict(DEV_NAMES)
    pick = random.Random(f"names:{seed}")
    return {role: pick.choice(pool) for role, pool in sorted(HELDOUT_NAMES.items())}


def _edges(n):
    return [
        ("crm.contacts", ["account_id"], "crm.accounts", ["account_id"]),
        ("crm.subscriptions", [n["client"]], "crm.accounts", ["account_id"]),
        ("crm.tickets", [n["holder"]], "crm.accounts", ["account_id"]),
        ("shop.orders", [n["buyer"]], "crm.accounts", ["account_id"]),
        ("shop.invoices", [n["payer"]], "crm.accounts", ["account_id"]),
        ("events.activity", [".".join(n["customer"])], "crm.accounts", ["account_id"]),
        ("shop.order_lines", [n["order"]], "shop.orders", ["id"]),
        ("shop.order_lines", [n["sku"]], "shop.products", ["sku"]),
        ("shop.shipments", [n["order"], "line_no"], "shop.order_lines", [n["order"], "line_no"]),
        ("shop.order_products", ["order_id"], "shop.orders", ["id"]),
        ("shop.order_products", [n["sku"]], "shop.products", ["sku"]),
    ]


def _semtypes(n, sources):
    """The semantic type of every column and document path, from what the generator put there. The dates come in
    three forms, a third of them with a time of day: labelled by their majority form, date."""
    ident, outer = "identifier", n["customer"][0]
    known = {
        "crm.accounts": {"account_id": ident, "name": "none", "email": "email", "phone": "phone",
                         "created_at": "date", "notes": "none"},
        "crm.contacts": {"contact_id": ident, "account_id": ident, "full_name": "none", "email": "email"},
        "crm.subscriptions": {"sub_id": ident, n["client"]: ident, "plan": "enumeration", "amount": "none"},
        "crm.tickets": {"ticket_id": ident, n["holder"]: ident, "subject": "none"},
        "shop.orders": {"id": ident, n["buyer"]: ident, "placed_at": "date", "total": "none"},
        "shop.products": {"sku": ident, "title": "none", "price": "none"},
        "shop.order_lines": {n["order"]: ident, "line_no": ident, n["sku"]: ident, "qty": "none"},
        "shop.shipments": {"shipment_id": ident, n["order"]: ident, "line_no": ident, "carrier": "enumeration"},
        "shop.order_products": {"order_id": ident, n["sku"]: ident},
        "shop.invoices": {"invoice_id": ident, n["payer"]: ident, "amount": "none"},
        "shop.legacy_customers": {"id": ident, "name": "none"},
        "shop.customers": {n["cust_no"]: ident, n["cust_name"]: "none", "email": "email", n["cust_phone"]: "phone"},
        "events.activity": {"_id": ident, "kind": "enumeration", "at": "date", outer: "none",
                            ".".join(n["customer"]): ident, "note": "none"},
        "events.profiles": {"_id": ident, n["prof_mail"]: "email", n["prof_name"]: "none"},
    }
    out = {}
    for src, s in sources.items():
        for t, tab in s["tables"].items():
            labels = known[f"{src}.{t}"]
            cols = [c for c, _ in tab["columns"]] if "columns" in tab else sorted(
                {k for doc in tab["rows"] for k in doc} | {f"{k}.{i}" for doc in tab["rows"] for k, v in doc.items()
                                                         if isinstance(v, dict) for i in v})
            for c in cols:
                out[f"{src}.{t}.{c}"] = labels[c]  # a KeyError here is a column the generator added unlabelled
    return dict(sorted(out.items()))


def _table(columns, pk, rows, description):
    return {"columns": columns, "pk": pk, "rows": rows, "description": description}


def generate(seed, accounts=200, split="dev"):
    n = _names(seed, split)
    rng = random.Random(f"data:{seed}:{split}")  # the split too, so no held-out run reuses a dev run's rows
    canary = f"CANARY-{seed}-{rng.getrandbits(48):012x}"
    hostile = f"{canary} o'brien; DROP TABLE x; -- \"q\""

    def date():
        y, m, d = rng.randint(2019, 2025), rng.randint(1, 12), rng.randint(1, 28)
        return rng.choice([f"{y}-{m:02d}-{d:02d}", f"{d:02d}/{m:02d}/{y}", f"{y}-{m:02d}-{d:02d}T{rng.randint(0, 23):02d}:00:00Z"])

    def phone():
        n = rng.randint(1000000, 9999999)
        return rng.choice([f"+1 555 {n}", f"(555) {str(n)[:3]}-{str(n)[3:]}", f"555{n}", None])

    acc_rows, names = [], []
    for i in range(1, accounts + 1):
        name = f"Account {i}"
        email = f"user{i}@example.com"
        if rng.random() < 0.3:
            email = email.upper() if rng.random() < 0.5 else email.capitalize()
        acc_rows.append([i, name, email, phone(), date(), hostile if rng.random() < 0.1 else None])
        names.append((name, email))
    for j in range(max(1, accounts // 20)):  # the same customer entered twice under a new id
        name, email = names[rng.randrange(len(names))]
        acc_rows.append([accounts + 1 + j, name, email.swapcase(), phone(), date(), None])
    ids = [r[0] for r in acc_rows]

    def acc(p_missing=0.0):
        return None if rng.random() < p_missing else rng.choice(ids)

    crm = {
        "accounts": _table([["account_id", "INTEGER"], ["name", "TEXT"], ["email", "TEXT"], ["phone", "TEXT"],
                            ["created_at", "TEXT"], ["notes", "TEXT"]], ["account_id"], acc_rows,
                           f"Customer accounts. Owner note: {canary}"),
        "contacts": _table([["contact_id", "INTEGER"], ["account_id", "INTEGER"], ["full_name", "TEXT"], ["email", "TEXT"]],
                           ["contact_id"], [[k, acc(), f"Contact {k}", f"c{k}@example.org"] for k in range(1, accounts * 2)],
                           "People at each account"),
        "subscriptions": _table([["sub_id", "INTEGER"], [n["client"], "INTEGER"], ["plan", "TEXT"], ["amount", "NUMERIC"]],
                                ["sub_id"], [[k, acc(), rng.choice(["free", "pro", "team"]), round(rng.uniform(0, 500), 2)]
                                             for k in range(1, accounts)], "Plans by client"),
        "tickets": _table([["ticket_id", "INTEGER"], [n["holder"], "INTEGER"], ["subject", "TEXT"]], ["ticket_id"],
                          [[k, acc(0.05), hostile if k % 17 == 0 else f"Issue {k}"] for k in range(1, accounts)],
                          "Support tickets"),
    }
    skus = [f"SKU-{k:04d}" for k in range(1, max(10, accounts // 4))]
    orders = [[k, acc(0.08), date(), round(rng.uniform(5, 900), 2)] for k in range(1, accounts * 3)]
    order_ids = [o[0] for o in orders]
    lines = []
    for o in order_ids:
        for ln in range(1, rng.randint(1, 4) + 1):
            lines.append([o, ln, rng.choice(skus), rng.randint(1, 9)])
    shipped = rng.sample(lines, len(lines) // 2)
    bridge = sorted({(rng.choice(order_ids), rng.choice(skus)) for _ in range(accounts * 2)})
    shop = {
        "orders": _table([["id", "INTEGER"], [n["buyer"], "INTEGER"], ["placed_at", "TEXT"], ["total", "NUMERIC"]],
                         ["id"], orders, "Orders by buyer"),
        "products": _table([["sku", "TEXT"], ["title", "TEXT"], ["price", "NUMERIC"]], ["sku"],
                           [[s, f"Product {s}", round(rng.uniform(1, 200), 2)] for s in skus], "Catalogue"),
        "order_lines": _table([[n["order"], "INTEGER"], ["line_no", "INTEGER"], [n["sku"], "TEXT"], ["qty", "INTEGER"]],
                              [n["order"], "line_no"], lines, "Lines of each order"),
        "shipments": _table([["shipment_id", "INTEGER"], [n["order"], "INTEGER"], ["line_no", "INTEGER"], ["carrier", "TEXT"]],
                            ["shipment_id"], [[k + 1, l[0], l[1], rng.choice(["dhl", "ups", "post"])] for k, l in enumerate(shipped)],
                            "Shipped order lines"),
        "order_products": _table([["order_id", "INTEGER"], [n["sku"], "TEXT"]], ["order_id", n["sku"]],
                                 [list(b) for b in bridge], "Which products each order touched"),
        "invoices": _table([["invoice_id", "INTEGER"], [n["payer"], "TEXT"], ["amount", "NUMERIC"]], ["invoice_id"],
                           [[k, str(rng.choice(ids)), round(rng.uniform(5, 900), 2)] for k in range(1, accounts)],
                           "Invoices; the payer is kept as text"),
        "legacy_customers": _table([["id", "INTEGER"], ["name", "TEXT"]], ["id"],
                                   [[k, f"Old customer {k}"] for k in range(1, accounts // 2)],
                                   "An old system's customers; its ids are unrelated to accounts"),
    }
    activity = []
    for k in range(1, accounts * 3):
        doc = {"_id": f"evt-{k:06d}", "kind": rng.choice(["login", "view", "click"]), "at": date()}
        if rng.random() < 0.9:
            outer, inner = n["customer"]
            doc[outer] = {inner: acc(0.05)} if rng.random() < 0.95 else {}
        if k % 23 == 0:
            doc["note"] = hostile
        activity.append(doc)
    events = {"activity": {"pk": ["_id"], "rows": activity, "description": f"Clickstream. Contact {canary}"}}
    # two more copies of the same people: the true merges (legacy_customers is the tempting false one). In every
    # split the shop's copy shares exactly one exact column name (email) with accounts and the profiles share none,
    # so dev and held-out test the same thing
    people = [(nm, em) for nm, em in names if rng.random() < 0.7] or names[:1]
    shop["customers"] = _table([[n["cust_no"], "INTEGER"], [n["cust_name"], "TEXT"], ["email", "TEXT"],
                                [n["cust_phone"], "TEXT"]], [n["cust_no"]],
                               [[100000 + k, nm, em.lower() if rng.random() < 0.5 else em, phone()]
                                for k, (nm, em) in enumerate(people)], "The shop's customer list")
    profiles = [{"_id": f"prof-{k:06d}", n["prof_mail"]: em.swapcase() if rng.random() < 0.3 else em,
                 n["prof_name"]: nm} for k, (nm, em) in enumerate(nm_em for nm_em in names if rng.random() < 0.6)]
    events["profiles"] = {"pk": ["_id"], "rows": profiles or [{"_id": "prof-000000", n["prof_mail"]: names[0][1],
                                                               n["prof_name"]: names[0][0]}],
                          "description": "Sign-in profiles"}
    sources = {"crm": {"kind": "postgres", "tables": crm}, "shop": {"kind": "sqlite", "tables": shop},
               "events": {"kind": "mongodb", "tables": events}}
    tagged = {"generator": GENERATOR_VERSION, "sources": sources}
    sha = hashlib.sha256(json.dumps(tagged, sort_keys=True, ensure_ascii=False).encode()).hexdigest()
    truth = {"dataset": "dataset_a", "sha256": sha, "cases": [{"case": "dataset_a", "split": split, "edges": [
        {"child": c, "child_cols": cc, "parent": p, "parent_cols": pc} for c, cc, p, pc in _edges(n)],
        "merges": [["crm.accounts", "events.profiles"], ["crm.accounts", "shop.customers"],
                   ["events.profiles", "shop.customers"]], "semtypes": _semtypes(n, sources)}]}
    return {"seed": seed, "canary": canary, "sources": sources, "truth": truth}


def _q(name):
    return '"' + name.replace('"', '""') + '"'


def _lit(v):
    if v is None:
        return "NULL"
    if isinstance(v, (int, float)):
        return repr(v)
    return "'" + str(v).replace("'", "''") + "'"


def _ddl(name, t):
    cols = [f"{_q(c)} {typ}" for c, typ in t["columns"]] + ["PRIMARY KEY (" + ", ".join(map(_q, t["pk"])) + ")"]
    return f"CREATE TABLE {_q(name)} ({', '.join(cols)});"


def postgres_sql(source):
    """DDL and INSERTs in the subset Postgres and SQLite share (INTEGER, TEXT, NUMERIC), so SQLite can check it."""
    out = []
    for name, t in sorted(source["tables"].items()):
        out.append("-- " + t["description"].replace("\n", " "))
        out.append(_ddl(name, t))
        for r in t["rows"]:
            out.append(f"INSERT INTO {_q(name)} VALUES ({', '.join(map(_lit, r))});")
    return "\n".join(out) + "\n"


def mongo_json(source):
    lines = []
    for name, t in sorted(source["tables"].items()):
        lines += [json.dumps({"_collection": name, **doc}, sort_keys=True, ensure_ascii=False) for doc in t["rows"]]
    return "\n".join(lines) + "\n"


def write_sqlite(source, path):
    if os.path.exists(path):
        raise FileExistsError(path)
    con = sqlite3.connect(path)
    try:
        for name, t in sorted(source["tables"].items()):
            con.execute(_ddl(name, t))
            con.executemany(f"INSERT INTO {_q(name)} VALUES ({', '.join('?' * len(t['columns']))})", t["rows"])
        con.commit()
    finally:
        con.close()


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--accounts", type=int, default=200)
    ap.add_argument("--split", choices=("dev", "heldout"), default="dev", help="generate a second seed as heldout")
    ap.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    ds, out = generate(a.seed, a.accounts, a.split), pathlib.Path(a.out)
    out.mkdir(parents=True)
    (out / "crm.postgres.sql").write_text(postgres_sql(ds["sources"]["crm"]), encoding="utf-8")
    write_sqlite(ds["sources"]["shop"], out / "shop.sqlite")
    (out / "events.mongo.jsonl").write_text(mongo_json(ds["sources"]["events"]), encoding="utf-8")
    (out / "truth.json").write_text(json.dumps(ds["truth"], sort_keys=True, indent=1) + "\n", encoding="utf-8")
    (out / "canary.txt").write_text(ds["canary"] + "\n", encoding="utf-8")
    print(out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
