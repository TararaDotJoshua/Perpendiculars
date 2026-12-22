#!/usr/bin/env python3
"""Writes licenses/rust.txt: the licence texts of all Rust packages that are compiled into the programs."""
import json
import pathlib
import subprocess

root = pathlib.Path(__file__).resolve().parent.parent
metadata = json.loads(subprocess.run(
    ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", "aarch64-apple-darwin"],
    cwd=root, check=True, capture_output=True).stdout)
packages = {package["id"]: package for package in metadata["packages"]}
nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}

# Without what only tests and build scripts need.
used, todo = set(), list(metadata["workspace_members"])
while todo:
    package = todo.pop()
    if package in used:
        continue
    used.add(package)
    for dependency in nodes[package]["deps"]:
        if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
            todo.append(dependency["pkg"])

texts = {}
for package in sorted((packages[i] for i in used if packages[i]["source"]), key=lambda p: p["name"]):
    folder = pathlib.Path(package["manifest_path"]).parent
    name = f"{package['name']} {package['version']} ({package['license'] or 'see text'})"
    files = sorted(f for f in folder.iterdir() if f.is_file() and
                   f.name.lower().startswith(("license", "licence", "copying", "notice", "copyright", "unlicense")))
    text = "\n\n".join(f.read_text(errors="replace").strip() for f in files)
    texts.setdefault(text or "(The package contains no licence text. It is under the licence named above.)", []).append(name)
with open(root / "licenses/rust.txt", "w") as out:
    for text, names in sorted(texts.items(), key=lambda item: item[1]):
        out.write("=" * 80 + "\n" + "\n".join(names) + "\n" + "=" * 80 + "\n\n" + text + "\n\n\n")
print(f"{sum(map(len, texts.values()))} packages")
