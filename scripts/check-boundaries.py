"""Check direct workspace edges, including target, build and dev dependencies."""
import json
import subprocess
import sys
from pathlib import Path


ALLOWED = {
    "cataly-core": set(),
    "cataly-protocol": set(),
    "cataly-host": {"cataly-core", "cataly-protocol"},
    "cataly-desktop": {"cataly-protocol"},
}


def violations(metadata):
    members = set(metadata["workspace_members"])
    packages = {p["name"]: p for p in metadata["packages"] if p["id"] in members}
    if set(packages) != ALLOWED.keys() or len(packages) != len(members):
        yield "Unclassified workspace membership; review the dependency policy"
    for name, package in packages.items():
        for dep in package["dependencies"]:
            target = dep["name"]  # Cargo retains the original name for renamed dependencies.
            if target in packages and target not in ALLOWED.get(name, set()):
                yield f"{name} -> {target} ({dep['kind'] or 'normal'}, {dep['target'] or 'all'})"


if __name__ == "__main__":
    data = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--frozen", "--no-deps"],
        cwd=Path(__file__).resolve().parent.parent,
    )
    failures = list(violations(json.loads(data)))
    if failures:
        sys.exit("\n".join(failures))
    print("Workspace dependency boundaries OK")
