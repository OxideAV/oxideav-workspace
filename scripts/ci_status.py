"""Summarize GitHub Actions suites on OxideAV default branches."""

import json
import sys


def suite_state(suites):
    """A completed suite cannot override unfinished or failed suites."""
    pending = suites.get("pageInfo", {}).get("hasNextPage", False)
    passed = False
    for suite in suites["nodes"]:
        workflow = (suite.get("workflowRun") or {}).get("workflow") or {}
        if workflow.get("name") == "Release-plz":
            continue
        result = suite.get("conclusion")
        if suite.get("status") != "COMPLETED":
            pending = True
        elif result == "SUCCESS":
            passed = True
        elif result not in ("SKIPPED", "NEUTRAL"):
            # Includes CANCELLED, TIMED_OUT, ACTION_REQUIRED and unknown
            # terminal states. A partial run does not establish a pass.
            return "FAILURE"
    if pending:
        return "PENDING"
    return "SUCCESS" if passed else "NONE"


def rows(data):
    """gh --paginate emits consecutive JSON objects, one per page."""
    decoder = json.JSONDecoder()
    data = data.strip()
    while data:
        page, end = decoder.raw_decode(data)
        if page.get("errors"):
            raise ValueError("GitHub returned a partial result")
        for repo in page["data"]["organization"]["repositories"]["nodes"]:
            if repo["name"] != "oxideav" and not repo["name"].startswith("oxideav-"):
                continue
            ref = repo["defaultBranchRef"] or {}
            target = ref.get("target") or {}
            state = suite_state(target["checkSuites"]) if target else "NONE"
            yield (repo["name"], state, target.get("oid", "")[:7],
                   target.get("committedDate", "")[:10])
        data = data[end:].lstrip()


if __name__ == "__main__":
    try:
        for row in sorted(rows(sys.stdin.read())):
            print(*row, sep="\t")
    except (ValueError, KeyError, TypeError, AttributeError) as error:
        sys.exit(f"Cannot read GitHub CI results: {error}")
