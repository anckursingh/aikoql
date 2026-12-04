#!/usr/bin/env python3
"""Turn an ontology's plain JSON properties (as GET /api/v1/ontology returns them) into the kernel's typed
property-map form, mirroring the server's json_to_value, so a real published ontology becomes a decoder fixture.

    python3 benchmarks/scripts/ontology_fixture.py published.json > crates/kernel/tests/fixtures/ontology-published/X.json
"""
import json, math, sys

I64 = (-(2**63), 2**63 - 1)


def typed(v, top=False):
    if top:
        return {k: typed(x) for k, x in v.items()}
    if v is None:
        return "Null"
    if isinstance(v, bool):
        return {"Bool": v}
    if isinstance(v, int):
        if not I64[0] <= v <= I64[1]:
            raise ValueError(f"{v} does not fit an i64")
        return {"Int": v}
    if isinstance(v, float):
        if not math.isfinite(v):
            raise ValueError(f"{v} is not a JSON number")
        return {"Float": v}
    if isinstance(v, str):
        return {"Text": v}
    if isinstance(v, list):
        return {"List": [typed(x) for x in v]}
    if isinstance(v, dict):
        return {"Map": {k: typed(x) for k, x in v.items()}}
    raise ValueError(f"{type(v).__name__} has no property-map form")


def main(argv):
    with open(argv[0], encoding="utf-8") as f:
        props = json.load(f)
    sys.stdout.write(json.dumps(typed(props, top=True), sort_keys=True, indent=2, ensure_ascii=False) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
