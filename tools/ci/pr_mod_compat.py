"""PR advisory on one frozen Nightly registry snapshot. No package downloads or mod execution."""
import argparse
from collections import Counter, defaultdict, deque
import hashlib
import json
from pathlib import Path
import re

from tools.ci import mod_catalog, nightly_mod_compat as compat, surface_report

MANIFEST = "crates/horizon-mod-package/src/manifest.rs"
REPORT_FILES = ("tools/ci/pr_mod_compat.py", "tools/ci/mod_catalog.py", "crates/horizon-stage/examples/catalog_fit.rs")
GROUPS = {
    "new": "New static mismatches",
    "dependent": "Newly affected through required dependencies",
    "existing": "Static mismatches on both builds",
    "restored": "Previous mismatch now matches",
    "unknown": "Insufficient evidence",
    "patch": "Game patches excluded",
    "fits": "Static matches on both builds",
}


def content_api(commit):
    text = surface_report.git("show", f"{commit}:{MANIFEST}")
    match = re.search(r'^pub const API: &str = "([^"]+)";', text, re.M)
    if not match:
        raise ValueError(f"unknown content API at {commit}")
    return match[1]


def changed(work, before, after):
    return before != after or any(
        (work / f"base{suffix}").read_bytes() != (work / f"head{suffix}").read_bytes()
        for suffix in (".json", "-calls.json")
    )


def classify(before, after):
    """Count each installation once. Attribute new problems only on a clean baseline."""
    old = {r["id"]: r for r in before}
    if {r["id"]: r["sha256"] for r in before} != {r["id"]: r["sha256"] for r in after}:
        raise ValueError("the two comparisons used different packages")
    groups = {}
    consumers = defaultdict(list)
    for row in after:
        name = row["id"]
        prior = old[name]
        for dep in row.get("requires", []):
            consumers[dep].append(name)
        if row["status"] == "patch":
            group = "patch"
        elif row.get("mismatch") and prior.get("mismatch"):
            group = "existing"
        elif row.get("mismatch") and prior["status"] == "fits":
            group = "new"
        elif row["status"] == "fits" and prior.get("mismatch"):
            group = "restored"
        elif row["status"] == prior["status"] == "fits":
            group = "fits"
        else:
            group = "unknown"
        groups[name] = group

    # Follow the required client graph. A chain or cycle cannot charge the same
    # installation twice. A pre-existing uncertainty stays unknown.
    queue = deque(name for name, group in groups.items() if group == "new")
    via = {}
    while queue:
        dep = queue.popleft()
        for name in consumers[dep]:
            if old[name]["status"] == "fits" and groups[name] in ("fits", "unknown"):
                groups[name] = "dependent"
                via[name] = dep
                queue.append(name)
    return [dict(row, group=groups[row["id"]], via=via.get(row["id"]),
                 previous=old[row["id"]]["reason"], previous_status=old[row["id"]]["status"])
            for row in after]


def compare(work, cache, tool, commits, apis):
    with (cache / "index.json").open("rb") as stream:
        raw = stream.read(compat.INDEX_LIMIT + 1)
    if len(raw) > compat.INDEX_LIMIT:
        raise ValueError("oversized cached registry")
    index = json.loads(raw)
    official = {p["id"] for p in index["projects"] if "horizon-rust" in p.get("owners", [])}

    def scan(side):
        args = argparse.Namespace(cache=cache, tool=tool, packages=None, offline=True,
                                  base=work / "base.json", surface=work / f"{side}.json",
                                  calls=work / f"{side}-calls.json", commit=commits[side],
                                  content_api=apis[side])
        return mod_catalog.scan(index, args, pr=True)

    rows = classify(scan("base"), scan("head"))
    for row in rows:
        row["official"] = row["id"] in official
    return dict(commits=commits, content_api=apis, registry_sha256=hashlib.sha256(raw).hexdigest(),
                generated=index["generated"], results=rows)


def summary(report):
    rows = report["results"]
    counts = Counter(row["group"] for row in rows)
    official = Counter(row["group"] for row in rows if row["official"])
    print("### Published mods on the PR merge commit (advisory)\n")
    generated = re.sub(r"[^0-9T:Z+.\-]", "", str(report["generated"]))[:40]
    print(f"Base `{report['commits']['base'][:12]}` → merge `{report['commits']['head'][:12]}`. "
          f"Nightly registry snapshot `{report['registry_sha256'][:12]}` "
          f"({generated}).\n")
    print(f"Compared {len(rows)} current packages, including {sum(official.values())} Horizon-owned. "
          "Static checks cannot confirm a build, load or save. Older versions and private mods are outside this sample. "
          "See the **pr-mod-compat** artifact for all package hashes and results.\n")
    print("| Result | Packages | Of which Horizon-owned |\n| --- | ---: | ---: |")
    for key, title in GROUPS.items():
        print(f"| {title} | {counts[key]} | {official[key]} |")
    for key in ("new", "dependent", "existing", "unknown"):
        group = [r for r in rows if r["group"] == key]
        if not group:
            continue
        print(f"\n**{GROUPS[key]}** (up to 20 in download order)\n\n<pre>")
        for row in group[:20]:
            reason = row["reason"]
            if row["via"]:
                reason = "requires " + row["via"]
            elif key == "unknown" and row["previous"] != reason:
                reason = f"base {row['previous']} → merge {reason}"
            label = " [Horizon]" if row["official"] else ""
            line = f"{row['id']} {row['version']} ({row['kind']}){label}  {reason}"
            print(compat.safe_text(" ".join(line.split())[:350]))
        print("</pre>")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("--scope", action="store_true")
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--tool", type=Path)
    args = parser.parse_args()
    commits = {k: surface_report.git("rev-parse", rev).strip() for k, rev in (("base", "HEAD^1"), ("head", "HEAD"))}
    apis = {k: content_api(sha) for k, sha in commits.items()}
    if args.scope:
        run = changed(args.work, apis["base"], apis["head"]) or bool(
            surface_report.git("diff", "--name-only", "HEAD^1", "HEAD", "--", *REPORT_FILES))
        print(f"compare={str(run).lower()}")
        return
    if not args.cache or not args.tool:
        parser.error("comparison needs --cache and --tool")
    report = compare(args.work, args.cache, args.tool, commits, apis)
    (args.work / "pr-mod-compat.json").write_text(json.dumps(report, indent=2))
    summary(report)


if __name__ == "__main__":
    main()
