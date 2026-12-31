#!/usr/bin/env python3
"""Validate a checked-out head or merge against a GitHub event.

An exceptional inventory or editorial exemption is supplied by the maintainer
as a repository variable bound to a single PR head and base. Never read it
from a branch or an artifact. Release admission rechecks the independent record.
"""

import argparse
import json
import os
from pathlib import Path
import re
import sys

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import changelog
import verify


def review_context(raw, product, base, head, pr, observed):
    if not raw:
        return {}
    record = json.loads(raw)
    if not isinstance(record, dict):
        raise ValueError("expected a review record")
    if record.get("head") != head:
        return {}  # A prior review never grants an exception to another head.
    if (set(record) != {"product", "head", "base", "pr", "kind", "record"}
            or record["product"] != product or record["base"] != base
            or type(record["pr"]) is not int or record["pr"] != pr
            or record["kind"] not in ("inventory", "exemption")
            or not isinstance(record["record"], dict)):
        raise ValueError("unexpected review scope")
    details = record["record"]
    if record["kind"] == "exemption":
        if details.get("head") != head:
            raise ValueError("exemption belongs to a different PR")
        # A merge has a different ID. This is allowed only after tree equality.
        details = dict(details, head=observed)
    return {record["kind"]: details}


def check(root, product, event, sha, base, number, context=""):
    if not re.fullmatch("[0-9a-f]{40}", sha) or verify.git(
        root, "rev-parse", "HEAD"
    ).decode().strip() != sha:
        raise ValueError("checkout does not match the event source")
    if event == "schedule":
        return changelog.check(root, product)
    if not re.fullmatch("[0-9a-f]{40}", base):
        raise ValueError("missing review base")
    head = sha
    if event == "push":
        first, *others = verify.git(root, "show", "-s", "--format=%P", sha).decode().split()
        if first != base or len(others) != 1:
            raise ValueError("expected a PR merge directly on the previous main commit")
        head = others[0]
        if verify.git(root, "rev-parse", head + "^{tree}") != verify.git(
            root, "rev-parse", sha + "^{tree}"
        ):
            raise ValueError("merge differs from the reviewed head")
    elif event != "pull_request":
        raise ValueError("unexpected event")
    try:
        verify.git(root, "merge-base", "--is-ancestor", base, head)
    except verify.VerificationError as error:
        raise ValueError(
            "the reviewed head must include the current main base. Fetch full history, "
            "update the PR branch from main, then repeat review and checks on the new head"
        ) from error
    if not re.fullmatch("[1-9][0-9]*", number):
        raise ValueError("missing PR number")
    options = review_context(context, product, base, head, int(number), sha)
    # Only a PR whose base predates these checks can reconcile an existing backlog.
    bootstrap = changelog.at(root, base, "scripts/release-tools/changelog.py") is None
    return changelog.check(root, product, base=base, pr=int(number), bootstrap=bootstrap, **options)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--product", choices=verify.REPOSITORIES, required=True)
    args = parser.parse_args()
    try:
        version = check(Path.cwd(), args.product, os.environ["GITHUB_EVENT_NAME"],
                        os.environ["SOURCE_SHA"], os.getenv("REVIEW_BASE", ""),
                        os.getenv("REVIEW_PR", ""), os.getenv("RELEASE_REVIEW", ""))
    except (OSError, ValueError, TypeError, KeyError, verify.VerificationError) as error:
        parser.exit(1, f"review check failed: {error}\n")
    print(f"Verified {args.product} {version} against its review base")


if __name__ == "__main__":
    main()
