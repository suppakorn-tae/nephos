#!/usr/bin/env python3
# Fail the build when the OpenAPI document contains duplicate operationIds (#557).
#
# utoipa derives each operation's operationId from the handler fn name, so two
# handlers with the same name silently produce duplicate operationIds. The
# generated web client then double-declares the operation with different types
# (TS2300/TS2717), hidden by `skipLibCheck: true`. CI runs this next to the
# openapi-staleness check so a fn-name collision fails the PR instead.
#
# Usage: check-openapi-operation-ids.py [spec.json | -]  (default: openapi/nephos.json)

import json
import sys
from collections import defaultdict

HTTP_METHODS = {"get", "post", "put", "delete", "patch", "options", "head", "trace"}


def read_spec(path: str) -> str | None:
    """Return the spec text, or None after reporting why it is unusable."""
    if path == "-":
        return sys.stdin.read()
    try:
        with open(path, encoding="utf-8") as handle:
            return handle.read()
    except OSError as exc:
        print(f"error: cannot read {path}: {exc}", file=sys.stderr)
        return None


def main(argv: list[str]) -> int:
    path = argv[1] if len(argv) > 1 else "openapi/nephos.json"

    raw = read_spec(path)
    if raw is None:
        return 2
    try:
        doc = json.loads(raw)
    except json.JSONDecodeError as exc:
        print(f"error: {path} is not valid JSON: {exc}", file=sys.stderr)
        return 2

    paths = doc.get("paths") if isinstance(doc, dict) else None
    if not isinstance(paths, dict) or not paths:
        print(f"error: {path} has no paths; is this an OpenAPI document?", file=sys.stderr)
        return 2

    seen: dict[str, list[str]] = defaultdict(list)
    total = 0
    for url, item in paths.items():
        if not isinstance(item, dict):
            continue
        for method, operation in item.items():
            if method.lower() not in HTTP_METHODS or not isinstance(operation, dict):
                continue
            total += 1
            operation_id = operation.get("operationId")
            if isinstance(operation_id, str) and operation_id:
                seen[operation_id].append(f"{method.upper()} {url}")

    duplicates = {oid: where for oid, where in seen.items() if len(where) > 1}
    if duplicates:
        print(
            f"error: {path} contains duplicate operationIds "
            f"({len(duplicates)} id(s) used more than once):",
            file=sys.stderr,
        )
        for operation_id in sorted(duplicates):
            print(f"  {operation_id}:", file=sys.stderr)
            for where in duplicates[operation_id]:
                print(f"    {where}", file=sys.stderr)
        print(
            'hint: utoipa derives operationId from the handler fn name. Give the '
            'colliding handlers an explicit #[utoipa::path(operation_id = "...")] '
            "attr (see crates/platform/nephos-api/src/connections/tailscale.rs), "
            "then regenerate openapi/nephos.json.",
            file=sys.stderr,
        )
        return 1

    print(f"ok: {total} operations, {len(seen)} unique operationIds, no duplicates")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))