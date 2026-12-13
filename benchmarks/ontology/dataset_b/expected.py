#!/usr/bin/env python3
"""Dataset B: the expected answers, computed from data.json with no engine code.

  expected.py           write expected.json
  expected.py --check   exit 1 if expected.json is not what this script computes

The metric meanings are written out here in plain Python, so this script is an independent
oracle for the engine's metric plans:

- Times are read in America/New_York. A month is the calendar month of the local date.
- A rate is the FxRate row of the asked rate type whose [effective_from, effective_to) holds the
  local date of the row being converted (an open end runs forever). from == to needs no rate.
- A converted amount is rounded per row, half away from zero, to max(the amount's scale, 6)
  places, then summed. `exact` is the same total without the per-row rounding.
- A null amount is skipped by SUM; COUNT counts the rows that pass the filter.
- Semi-additive, period_value last_in_period: per account, the row with the latest as_of inside
  the month; an account with no row in a month adds nothing to it. carry_forward: per account,
  the latest row with as_of on or before the month's last day (a closed account needs an explicit
  zero row). The months listed run from the first to the last month holding any balance row.
- A group with no facts is not listed. on_empty (zero) applies only to a question with no
  grouping and no time grain whose filters leave no facts; it never invents a missing group. The time grain's group key is "time", the bucket's start date.
- Every tolerance is 0: the rules above define every digit. `exact` is information only.
- A derived ratio is rounded half away from zero to 6 places.
"""
import json, sys
from collections import defaultdict
from datetime import date, datetime, timedelta
from decimal import ROUND_HALF_UP, Decimal
from pathlib import Path
from zoneinfo import ZoneInfo

HERE = Path(__file__).resolve().parent
TZ = ZoneInfo("America/New_York")
D = json.loads((HERE / "data.json").read_text())["classes"]
BY = {cls: {r[next(iter(r))]: r for r in rows} for cls, rows in D.items()}


def local_date(ts):
    return datetime.fromisoformat(ts).astimezone(TZ).date()


def month(d):
    return d.replace(day=1).isoformat()


def scale(text):
    return max(-Decimal(text).as_tuple().exponent, 0)


def rate(frm, to, on, rate_type="closing"):
    hits = [
        r for r in D["FxRate"]
        if (r["from_currency"], r["to_currency"], r["rate_type"]) == (frm, to, rate_type)
        and date.fromisoformat(r["effective_from"]) <= on
        and (r["effective_to"] is None or on < date.fromisoformat(r["effective_to"]))
    ]
    assert len(hits) == 1, (frm, to, on, hits)
    return Decimal(hits[0]["rate"]), hits[0]["rate_id"]


def to_usd(amount, amount_scale, currency, on):
    """(rounded, exact, rate id) of one amount in USD."""
    a = Decimal(amount)
    if currency == "USD":
        return a, a, None
    r, rid = rate(currency, "USD", on)
    q = Decimal(1).scaleb(-max(amount_scale, 6))
    return (a * r).quantize(q, rounding=ROUND_HALF_UP), a * r, rid


def region_of_customer(cid):
    return BY["Customer"][cid]["region"]


# One fact list per metric: each fact has its dimension values and its contribution.
def order_facts():
    out = []
    for o in D["Order"]:
        if o["status"] != "paid":
            continue
        d = local_date(o["placed_at"])
        f = {"region": region_of_customer(o["customer_id"]), "time": month(d), "date": d,
             "order_id": o["order_id"], "customer_id": o["customer_id"],
             "segment": BY["Customer"][o["customer_id"]]["segment"]}
        if o["amount"] is not None:
            f["usd"], f["exact"], f["rate"] = to_usd(o["amount"], scale(o["amount"]), o["currency"], d)
        out.append(f)
    return out


def line_facts():
    out = []
    for ln in D["OrderLine"]:
        o = BY["Order"][ln["order_id"]]
        if o["status"] != "paid":
            continue
        d = local_date(o["placed_at"])
        amount = Decimal(ln["unit_price"]) * ln["qty"]
        usd, exact, rid = to_usd(str(amount), scale(ln["unit_price"]), ln["currency"], d)
        out.append({"sku": ln["sku"], "region": region_of_customer(o["customer_id"]),
                    "time": month(d), "usd": usd, "exact": exact, "rate": rid})
    return out


def refund_facts():
    out = []
    for r in D["Refund"]:
        d = local_date(r["refunded_at"])
        o = BY["Order"][r["order_id"]]
        usd, exact, rid = to_usd(r["amount"], scale(r["amount"]), r["currency"], d)
        out.append({"region": region_of_customer(o["customer_id"]), "time": month(d),
                    "usd": usd, "exact": exact, "rate": rid})
    return out


def keyed(facts, group_by):
    groups = defaultdict(list)
    for f in facts:
        groups[tuple(f[g] for g in group_by)].append(f)
    return groups


def sums(facts, group_by):
    out = []
    for key, fs in sorted(keyed(facts, group_by).items()):
        vals = [f for f in fs if "usd" in f]
        out.append({
            "group": dict(zip(group_by, key)),
            "value": str(sum((f["usd"] for f in vals), Decimal(0))),
            "exact": str(sum((f["exact"] for f in vals), Decimal(0))),
            "rows": len(vals),
            "tolerance": "0",
            "rates": sorted({f["rate"] for f in vals if f["rate"]}),
        })
    return out


def counts(facts, group_by, distinct=None):
    out = []
    for key, fs in sorted(keyed(facts, group_by).items()):
        n = len({f[distinct] for f in fs}) if distinct else len(fs)
        out.append({"group": dict(zip(group_by, key)), "value": str(n), "tolerance": "0"})
    return out


def closing_balance(group_by, period_value="last_in_period"):
    rows = D["AccountBalance"]
    months = sorted({month(date.fromisoformat(b["as_of"])) for b in rows})
    first, last_m = months[0], months[-1]
    all_months, m = [], date.fromisoformat(first)
    while m.isoformat() <= last_m:
        all_months.append(m.isoformat())
        m = (m.replace(day=28) + timedelta(days=4)).replace(day=1)
    pick = {}  # (account, month) -> the row that stands for the account in that month
    for mo in all_months:
        end = (date.fromisoformat(mo).replace(day=28) + timedelta(days=4)).replace(day=1)
        for b in rows:
            d = date.fromisoformat(b["as_of"])
            inside = month(d) == mo if period_value == "last_in_period" else d < end
            if not inside:
                continue
            k = (b["account_id"], mo)
            assert k not in pick or pick[k]["as_of"] != b["as_of"], ("tie", k)
            if k not in pick or b["as_of"] > pick[k]["as_of"]:
                pick[k] = b
    facts = [{"time": mo, "region": region_of_customer(b["customer_id"]),
              "usd": Decimal(b["balance"]), "exact": Decimal(b["balance"]), "rate": None}
             for (_, mo), b in pick.items()]
    return sums(facts, group_by)


def answers():
    orders = order_facts()
    feb = [f for f in orders if date(2026, 2, 1) <= f["date"] < date(2026, 3, 1)]
    aov = []
    rev = {tuple(g["group"].values()): g for g in sums(orders, ["region"])}
    for c in counts(orders, ["region"]):
        k = tuple(c["group"].values())
        ratio = (Decimal(rev[k]["value"]) / Decimal(c["value"])).quantize(
            Decimal("0.000001"), rounding=ROUND_HALF_UP)
        aov.append({"group": c["group"], "value": str(ratio), "tolerance": "0",
                    "from": {"revenue_usd": rev[k]["value"], "order_count": c["value"]}})
    return {
        "Q01": sums(orders, []),
        "Q02": sums(orders, ["region"]),
        "Q03": sums(orders, ["time"]),
        "Q04": sums(orders, ["region", "time"]),
        "Q05": counts(orders, ["region"]),
        "Q06": counts(orders, ["time"], distinct="customer_id"),
        "Q07": aov,
        "Q08": sums(line_facts(), ["sku"]),
        "Q09": sums(line_facts(), ["region"]),
        "Q10": sums(refund_facts(), ["time"]),
        "Q11": closing_balance(["time"]),
        "Q12": closing_balance(["region", "time"]),
        "Q13": sums(feb, []),
        "Q14": sums([f for f in orders if f["region"] == "IN"], []),
        # mapped and empty: on_empty zero, never a refusal
        "Q15": [{"group": {}, "value": "0", "exact": "0", "rows": 0, "tolerance": "0", "rates": []}],
        # one set over all months, never the sum of the per-month counts
        "Q16": counts(orders, [], distinct="customer_id"),
        "Q17": closing_balance(["time"], "carry_forward"),
        "Q18": counts(orders, ["segment"]),
    }


def main():
    q = json.loads((HERE / "questions.json").read_text())
    got = answers()
    assert sorted(got) == sorted(a["id"] for a in q["answerable"]), "questions and answers differ"
    text = json.dumps({"name": "dataset_b", "version": 1, "answers": got}, indent=1) + "\n"
    path = HERE / "expected.json"
    if "--check" in sys.argv:
        if not path.exists() or path.read_text() != text:
            sys.exit("expected.json is stale: run expected.py")
        print("expected.json is current")
    else:
        path.write_text(text)
        print(f"wrote {path.name}: {len(got)} answers")


if __name__ == "__main__":
    main()
