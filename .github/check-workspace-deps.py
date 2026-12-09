#!/usr/bin/env python3
"""Verify that shared dependencies across workspace member manifests inherit
from [workspace.dependencies] in the root Cargo.toml.

Fails if:
1. Any member manifest declares a dependency inline (`workspace != true`) when
   that dependency is already defined in `[workspace.dependencies]`.
2. Two or more member manifests declare the same dependency inline
   (`workspace != true`).
"""

from __future__ import annotations

import collections
import pathlib
import sys
import tomllib

DEP_SECTIONS = ("dependencies", "dev-dependencies", "build-dependencies")


def iter_member_manifests(root_dir: pathlib.Path, root_data: dict) -> list[pathlib.Path]:
    manifests: list[pathlib.Path] = []
    seen: set[pathlib.Path] = set()
    for pattern in root_data.get("workspace", {}).get("members", []):
        for member_dir in sorted(root_dir.glob(pattern)):
            manifest = member_dir / "Cargo.toml"
            if manifest.is_file() and manifest not in seen:
                seen.add(manifest)
                manifests.append(manifest)
    return manifests


def collect_inline_deps(manifest: pathlib.Path) -> set[str]:
    data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    inline: set[str] = set()

    def scan(table: object) -> None:
        if not isinstance(table, dict):
            return
        for dep_name, spec in table.items():
            if isinstance(spec, dict) and spec.get("workspace") is True:
                continue
            pkg_name = spec.get("package", dep_name) if isinstance(spec, dict) else dep_name
            inline.add(pkg_name)

    for section in DEP_SECTIONS:
        scan(data.get(section))
    for target_tbl in data.get("target", {}).values():
        if isinstance(target_tbl, dict):
            for section in DEP_SECTIONS:
                scan(target_tbl.get(section))

    return inline


def main() -> int:
    root_dir = pathlib.Path(__file__).resolve().parent.parent
    root_manifest = root_dir / "Cargo.toml"
    root_data = tomllib.loads(root_manifest.read_text(encoding="utf-8"))

    ws_deps = root_data.get("workspace", {}).get("dependencies", {})
    ws_dep_names: set[str] = set()
    for dep_name, spec in ws_deps.items():
        pkg_name = spec.get("package", dep_name) if isinstance(spec, dict) else dep_name
        ws_dep_names.add(pkg_name)

    inline_by_dep: dict[str, list[str]] = collections.defaultdict(list)
    already_centralized: list[tuple[str, str]] = []

    for manifest in iter_member_manifests(root_dir, root_data):
        rel = manifest.relative_to(root_dir).as_posix()
        for dep in sorted(collect_inline_deps(manifest)):
            inline_by_dep[dep].append(rel)
            if dep in ws_dep_names:
                already_centralized.append((dep, rel))

    repeated_inline = {
        dep: manifests
        for dep, manifests in sorted(inline_by_dep.items())
        if len(manifests) >= 2
    }

    if not already_centralized and not repeated_inline:
        print("Workspace dependency inheritance check passed.")
        return 0

    if already_centralized:
        print(
            "ERROR: Dependencies already defined in [workspace.dependencies] must use `workspace = true`:",
            file=sys.stderr,
        )
        for dep, rel in already_centralized:
            print(f"  - {dep} in {rel}", file=sys.stderr)

    if repeated_inline:
        print(
            "ERROR: Dependencies declared inline in 2+ member manifests must be moved to [workspace.dependencies] and inherited with `workspace = true`:",
            file=sys.stderr,
        )
        for dep, manifests in repeated_inline.items():
            print(f"  - {dep}: {', '.join(manifests)}", file=sys.stderr)

    return 1


if __name__ == "__main__":
    raise SystemExit(main())
