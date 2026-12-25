#!/usr/bin/env python3
"""Structural index of the shuttercast workspace.

Purpose: make codebase understanding a lookup, not a re-read.
Run `python3 scripts/code_index.py` to regenerate docs/SYMBOL_INDEX.md, or
`python3 scripts/code_index.py --check` to validate file:line anchors in docs
and detect which subsystems changed since the last snapshot.
`python3 scripts/code_index.py --gap-report` lists declared-but-unconsumed
public symbols, flags and CBOR messages.

Stdlib only. No parsing of Rust syntax required -- line-anchored extraction is
deliberately cheap so it can run on every commit / before every task.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXTS = {".rs", ".kt", ".slint", ".sh", ".toml", ".md", ".yml", ".xml", ".kts", ".py", ".pro"}
SKIP_DIRS = {"target", ".git", "node_modules", "build", ".gradle"}

# Ordered by specificity: attribute-like lines are skipped.
RUST_SYMBOL = re.compile(
    r"^\s*(?:(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?"
    r"(?P<kind>fn|struct|enum|trait|impl|type|const|static|mod|macro_rules!)\s+"
    r"(?P<name>[A-Za-z_][A-Za-z0-9_]*))|"
    r"^\s*(?P<attr>#\[(?:derive|cfg|tokio::test|test))"
)
KOTLIN_SYMBOL = re.compile(
    r"^\s*(?:(?:private|public|internal|protected|override|suspend|inline|external|companion|data|sealed|object|abstract|open|final)\s+)*"
    r"(?P<kind>fun|class|object|interface|val|var)\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)"
)
SLINT_SYMBOL = re.compile(
    r"^\s*(?P<kind>export\s+component|component|callback|property|in|out|in-out|struct|enum|function)\s+"
    r"(?P<name>[A-Za-z_][A-Za-z0-9_]*)"
)
RUST_USE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?use\s+(?P<crate>shuttercast_[a-z_]+)::(?P<path>[A-Za-z0-9_:]+)"
)
ANCHOR_PATH = (
    r"(?:(?:crates|tools|android|docs|scripts|\.github)/[A-Za-z0-9_./-]+"
    r"|(?:README\.md|SECURITY\.md|CONTRIBUTING\.md|CHANGELOG\.md|Cargo\.toml))"
)
ANCHOR = re.compile(r"(?:^|[\s(`])(" + ANCHOR_PATH + r"):(\d+)\b")
ELLIPSIS_ANCHOR = re.compile(r"(?:^|[\s(`])(" + ANCHOR_PATH + r"):(?:\.\.\.|…)")
CODE_SPAN = re.compile(r"`([^`]+)`")
IDENT = re.compile(r"\b[A-Za-z_][A-Za-z0-9_]*\b")
GENERIC_TOKENS = {
    "crate", "crates", "tools", "android", "docs", "scripts", "github", "src",
    "main", "lib", "rs", "kt", "md", "toml", "yml", "yaml", "xml", "kts", "sh",
    "py", "pro", "pub", "fn", "const", "struct", "enum", "trait", "impl", "use",
    "self", "mod", "let", "mut", "for", "in", "as", "true", "false", "type",
}

# Subsystem partition used by the comprehension algorithm (one card per key).
# "root" is explicit so root manifests/docs participate in snapshot hashes.
SUBSYSTEMS = {
    "core": ("crates/core",),
    "codec": ("crates/codec",),
    "vcam": ("crates/vcam", "crates/vcam-dal"),
    "desktop": ("crates/desktop",),
    "android": ("crates/android", "android/app"),
    "synth": ("tools/synth",),
    "meta": ("docs", "scripts", ".github"),
    "root": (
        "Cargo.toml", "rust-toolchain.toml", "README.md", "SECURITY.md",
        "CONTRIBUTING.md", "CHANGELOG.md", "LICENSE",
    ),
}


def subsystem_of(path: str) -> str:
    for key, prefixes in SUBSYSTEMS.items():
        if any(path == p or path.startswith(p + "/") for p in prefixes):
            return key
    return "root"


def iter_sources():
    for path in sorted(ROOT.rglob("*")):
        if not path.is_file() or path.suffix not in EXTS:
            continue
        rel = path.relative_to(ROOT).as_posix()
        if any(part in SKIP_DIRS for part in rel.split("/")):
            continue
        if rel == "Cargo.lock":
            continue
        yield path, rel


def read_lines(path: Path) -> list[str]:
    try:
        return path.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return []


def extract_symbols(path: Path, rel: str) -> list[dict]:
    syms: list[dict] = []
    lines = read_lines(path)
    pat = (
        RUST_SYMBOL if path.suffix == ".rs"
        else KOTLIN_SYMBOL if path.suffix == ".kt"
        else SLINT_SYMBOL if path.suffix == ".slint"
        else None
    )
    if pat is None:
        return syms
    for lineno, line in enumerate(lines, 1):
        # Skip comment lines and doc-comment lines.
        stripped = line.lstrip()
        if stripped.startswith("//") or stripped.startswith("*"):
            continue
        m = pat.search(line)
        if m is None:
            continue
        kind = m.groupdict().get("kind") or ""
        name = m.groupdict().get("name") or ""
        if not name:
            continue  # attribute match, not a symbol
        pub = "pub" in line[: m.start("kind") if "kind" in m.groupdict() and m.group("kind") else m.end()]
        syms.append({"file": rel, "line": lineno, "kind": kind, "name": name, "pub": pub,
                     "signature": stripped.rstrip()[:160]})
    return syms


def extract_use_edges() -> list[dict]:
    """Cross-crate `use` call edges, anchored at the import line."""
    edges: list[dict] = []
    for path, rel in iter_sources():
        if path.suffix != ".rs":
            continue
        for lineno, line in enumerate(read_lines(path), 1):
            m = RUST_USE.match(line)
            if m:
                edges.append({"file": rel, "line": lineno, "crate": m.group("crate"), "path": m.group("path")})
    return edges


def crate_graph() -> dict[str, list[str]]:
    graph: dict[str, list[str]] = {}
    for manifest in sorted((ROOT / "crates").glob("*/Cargo.toml")) + sorted((ROOT / "tools").glob("*/Cargo.toml")):
        name = manifest.parent.name
        deps = []
        for line in read_lines(manifest):
            if line.startswith("["):
                in_deps = line.startswith("[dependencies") or line.startswith("[dev-dependencies")
                continue
            if in_deps:
                m = re.match(r"""^(?:[\w-]+\s*=\s*\{\s*package\s*=\s*")?shuttercast-([\w-]+)""", line.strip())
                if m:
                    deps.append(m.group(1))
        graph[name] = sorted(set(deps))
    return graph


def build_index() -> dict:
    symbols: list[dict] = []
    files: dict[str, int] = {}
    for path, rel in iter_sources():
        files[rel] = len(read_lines(path))
        symbols.extend(extract_symbols(path, rel))
    return {
        "root": str(ROOT),
        "crate_graph": crate_graph(),
        "use_edges": extract_use_edges(),
        "files": files,
        "symbols": symbols,
    }


def subsystem_hashes(index: dict) -> dict[str, str]:
    buckets: dict[str, list[str]] = {k: [] for k in SUBSYSTEMS}
    for s in index["symbols"]:
        buckets[subsystem_of(s["file"])].append(f'{s["file"]}:{s["line"]}:{s["signature"]}')
    for rel, nlines in index["files"].items():
        buckets[subsystem_of(rel)].append(f"{rel}:lines={nlines}")
    return {k: hashlib.sha256("\n".join(sorted(v)).encode()).hexdigest()[:12] for k, v in buckets.items()}


def render_md(index: dict) -> str:
    out = ["# Symbol Index (generated)", "",
           "Generated by `python3 scripts/code_index.py`. Do not hand-edit; regenerate after code changes.",
           "Use this to jump to a symbol without opening whole files.", ""]
    out += ["## Crate dependency graph", "", "```text"]
    for crate, deps in sorted(index["crate_graph"].items()):
        out.append(f"{crate} -> {', '.join(deps) if deps else '(no workspace deps)'}")
    out += ["```", "", "## Cross-crate `use` edges", "", "| From | To | Path |", "| --- | --- | --- |"]
    for e in index.get("use_edges", []):
        out.append(f'| `{e["file"]}:{e["line"]}` | `{e["crate"]}` | `{e["path"]}` |')
    out += ["", "## Symbols by subsystem", ""]
    by_sub: dict[str, list[dict]] = {}
    for s in index["symbols"]:
        by_sub.setdefault(subsystem_of(s["file"]), []).append(s)
    for sub in SUBSYSTEMS:
        syms = by_sub.get(sub, [])
        if not syms:
            continue
        out += [f"### {sub} ({len(syms)} anchors)", "", "| Anchor | Kind | Symbol |", "| --- | --- | --- |"]
        for s in syms:
            vis = "pub " if s["pub"] else ""
            out.append(f'| `{s["file"]}:{s["line"]}` | {s["kind"]} | {vis}`{s["name"]}` |')
        out.append("")
    out += ["## File line counts", "", "| File | Lines |", "| --- | ---: |"]
    for rel, n in index["files"].items():
        out.append(f"| `{rel}` | {n} |")
    return "\n".join(out) + "\n"


def doc_files() -> list[Path]:
    docs = sorted((ROOT / "docs").glob("*.md"))
    root_docs = [ROOT / name for name in ("README.md", "SECURITY.md", "CONTRIBUTING.md", "CHANGELOG.md")]
    return docs + [p for p in root_docs if p.is_file()]


def claimed_symbols(line: str, anchor_start: int, rel: str, known: set[str]) -> list[str]:
    """Symbol-like identifiers in the code span containing an anchor.

    Only identifiers that match a declared symbol in the index are returned, so
    ordinary prose around a path:line anchor cannot trigger a semantic error.
    """
    spans = [(m.start(1), m.end(1), m.group(1)) for m in CODE_SPAN.finditer(line)]
    chosen = None
    for start, end, text in spans:
        if start <= anchor_start <= end + 1:
            chosen = text
            break
    if chosen is None:
        preceding = [(anchor_start - end, text) for start, end, text in spans if end <= anchor_start]
        if preceding and min(preceding)[0] <= 48:
            chosen = min(preceding)[1]
    if chosen is None:
        return []
    path_tokens = set(IDENT.findall(rel)) | set(rel.split("/")[-1].rsplit(".", 1)[0].split("_"))
    return [
        tok for tok in IDENT.findall(chosen)
        if tok in known and tok not in GENERIC_TOKENS and tok not in path_tokens
    ]


def check_anchors(index: dict) -> list[str]:
    errors: list[str] = []
    sym_at: dict[tuple[str, int], list[dict]] = defaultdict(list)
    sym_by_file: dict[str, list[dict]] = defaultdict(list)
    for s in index["symbols"]:
        sym_at[(s["file"], s["line"])].append(s)
        sym_by_file[s["file"]].append(s)
    known = {s["name"] for s in index["symbols"]}
    line_cache: dict[str, list[str]] = {}

    def target_lines(rel: str) -> list[str]:
        if rel not in line_cache:
            line_cache[rel] = read_lines(ROOT / rel)
        return line_cache[rel]

    for doc in doc_files():
        generated = doc.name == "SYMBOL_INDEX.md"
        for lineno, line in enumerate(read_lines(doc), 1):
            for m in ELLIPSIS_ANCHOR.finditer(line):
                errors.append(f"{doc.name}:{lineno}: ellipsis anchor `{m.group(1)}` has no line number")
            for m in ANCHOR.finditer(line):
                rel, ln = m.group(1), int(m.group(2))
                target = ROOT / rel
                if not target.is_file():
                    errors.append(f"{doc.name}:{lineno}: missing file `{rel}`")
                    continue
                nlines = index["files"].get(rel)
                if nlines is None:
                    nlines = len(target_lines(rel))
                if ln > nlines:
                    errors.append(f"{doc.name}:{lineno}: `{rel}:{ln}` beyond EOF ({nlines} lines)")
                    continue
                if generated:
                    continue  # generated rows are valid by construction
                claims = claimed_symbols(line, m.start(1), rel, known)
                if not claims:
                    continue
                at_names = {s["name"] for s in sym_at.get((rel, ln), [])}
                if any(c in at_names for c in claims):
                    continue
                lines = target_lines(rel)
                window = range(max(1, ln - 5), min(len(lines), ln + 5) + 1)
                for claim in claims:
                    nearby = [s["line"] for s in sym_by_file.get(rel, [])
                              if s["name"] == claim and s["line"] in window]
                    if nearby:
                        found = ", ".join(f"`{rel}:{n}`" for n in nearby)
                        errors.append(
                            f"{doc.name}:{lineno}: stale anchor: claims `{claim}` at `{rel}:{ln}`, found at {found}"
                        )
                    elif at_names:
                        errors.append(
                            f"{doc.name}:{lineno}: semantic mismatch: claims `{claim}` at `{rel}:{ln}`, "
                            f"line declares {', '.join(sorted(at_names))}"
                        )
    return errors


def message_variants() -> list[dict]:
    """CBOR Message enum variants declared in crates/core/src/control.rs."""
    path = ROOT / "crates/core/src/control.rs"
    lines = read_lines(path)
    variants: list[dict] = []
    in_enum = False
    for lineno, line in enumerate(lines, 1):
        if line.startswith("pub enum Message {"):
            in_enum = True
            continue
        if in_enum:
            if line.startswith("}"):
                break
            m = re.match(r"^\s{4}([A-Z][A-Za-z0-9_]*)\b", line)
            if m:
                variants.append({"file": "crates/core/src/control.rs", "line": lineno, "name": m.group(1)})
    return variants


def gap_report(index: dict) -> str:
    """List public symbols/flags/messages with no code references beyond declarations."""
    variants = message_variants()
    pub_kinds = {"fn", "struct", "enum", "trait", "const", "static", "type", "mod"}
    symbols = [s for s in index["symbols"] if s["pub"] and s["kind"] in pub_kinds and s["file"].endswith(".rs")]
    flags = [s for s in symbols if s["name"].startswith("FLAG_")]
    # A variant sharing a name with a struct is reported via the symbol scan, not here.
    struct_names = {s["name"] for s in symbols if s["kind"] in {"struct", "enum"}}
    messages = [v for v in variants if v["name"] not in struct_names]
    all_items = symbols + messages
    names = {item["name"] for item in all_items}
    decl_lines: dict[str, set[str]] = defaultdict(set)
    for item in all_items:
        decl_lines[item["name"]].add(f'{item["file"]}:{item["line"]}')

    code_usage: dict[str, list[str]] = defaultdict(list)
    doc_mentions: dict[str, int] = defaultdict(int)
    for rel in index["files"]:
        path = ROOT / rel
        is_doc = path.suffix == ".md"
        for lineno, line in enumerate(read_lines(path), 1):
            stripped = line.lstrip()
            if not is_doc and path.suffix == ".rs" and (stripped.startswith("//") or stripped.startswith("*")):
                continue
            for tok in set(IDENT.findall(line)):
                if tok not in names:
                    continue
                if is_doc:
                    doc_mentions[tok] += 1
                else:
                    code_usage[tok].append(f"{rel}:{lineno}")

    def unconsumed(item: dict) -> tuple[int, int]:
        hits = [h for h in code_usage.get(item["name"], []) if h not in decl_lines[item["name"]]]
        return len(hits), doc_mentions.get(item["name"], 0)

    out = ["Gap report -- declared but unconsumed (0 code references outside declarations)", ""]
    for title, items in (("Public symbols", symbols), ("Flags", flags), ("CBOR messages", messages)):
        dead = [(item, *unconsumed(item)) for item in items if unconsumed(item)[0] == 0]
        out.append(f"### {title} ({len(dead)} / {len(items)})")
        if not dead:
            out.append("- (none)")
        for item, _, docs in dead:
            suffix = f"; mentioned in {docs} doc lines" if docs else ""
            out.append(f'- `{item["name"]}` (`{item["file"]}:{item["line"]}`){suffix}')
        out.append("")
    return "\n".join(out)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--format", choices=["md", "json"], default="md")
    ap.add_argument("--out", default="docs/SYMBOL_INDEX.md")
    ap.add_argument("--check", action="store_true", help="validate doc anchors and compare subsystem hashes")
    ap.add_argument("--gap-report", action="store_true", help="flag declared-but-unconsumed public symbols, flags and messages")
    ap.add_argument("--snapshot", default="docs/.code_index_snapshot.json")
    args = ap.parse_args()

    index = build_index()
    hashes = subsystem_hashes(index)
    snap_path = ROOT / args.snapshot

    if args.check or args.gap_report:
        status = 0
        if args.check:
            errors = check_anchors(index)
            if errors:
                status = 1
                print("Stale or invalid anchors:")
                for e in errors:
                    print("  " + e)
            else:
                print("All doc anchors valid.")
            if snap_path.exists():
                old = json.loads(snap_path.read_text())
                changed = [k for k, v in hashes.items() if old.get("hashes", {}).get(k) != v]
                print("Changed subsystems since snapshot:", ", ".join(changed) if changed else "none")
            else:
                print("No snapshot found; run without --check to regenerate the index and snapshot.")
        if args.gap_report:
            print(gap_report(index))
        return status

    if args.format == "json":
        payload = json.dumps({"hashes": hashes, **index}, indent=2)
        if args.out == "-":
            print(payload)
        else:
            (ROOT / args.out).write_text(payload + "\n")
    else:
        payload = render_md(index)
        if args.out == "-":
            print(payload)
        else:
            (ROOT / args.out).write_text(payload)
    snap_path.write_text(json.dumps({"hashes": hashes}, indent=2, sort_keys=True) + "\n")
    summary = f"Indexed {len(index['files'])} files, {len(index['symbols'])} symbols -> {args.out}"
    print(summary, file=sys.stderr if args.out == "-" else sys.stdout)
    return 0


if __name__ == "__main__":
    sys.exit(main())
