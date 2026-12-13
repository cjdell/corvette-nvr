#!/usr/bin/env python3
"""Analyse Change Risk Anti-Patterns (CRAP) scores across Rust production functions."""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path

CRAP_THRESHOLD = 30.0
DECISION_KEYWORDS = re.compile(r"\b(?:if|while|for|loop)\b|&&|\|\||\?")
FN_SIG = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)")
MATCH_KW = re.compile(r"\bmatch\b")


def run_llvm_cov(root: Path) -> Path:
    lcov_path = root / "target" / "lcov.info"
    lcov_path.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        "cargo",
        "llvm-cov",
        "--workspace",
        "--all-features",
        "--lcov",
        "--output-path",
        str(lcov_path),
    ]
    res = subprocess.run(cmd, cwd=root, check=False)
    if res.returncode != 0 or not lcov_path.is_file():
        print("ERROR: cargo llvm-cov failed", file=sys.stderr)
        sys.exit(1)
    return lcov_path


def parse_lcov(lcov_path: Path) -> dict[Path, dict[int, int]]:
    coverage: dict[Path, dict[int, int]] = {}
    current_file: Path | None = None
    for line in lcov_path.read_text(encoding="utf-8").splitlines():
        if line.startswith("SF:"):
            current_file = Path(line[3:]).resolve()
            coverage.setdefault(current_file, {})
        elif line.startswith("DA:") and current_file is not None:
            parts = line[3:].split(",")
            if len(parts) >= 2:
                line_no = int(parts[0])
                hits = int(parts[1])
                prev = coverage[current_file].get(line_no, 0)
                coverage[current_file][line_no] = max(prev, hits)
    return coverage


def strip_comments_and_strings(source: str) -> list[str]:
    """Return lines with comments, strings, and char literals blanked out for brace/keyword scanning."""
    out: list[str] = []
    i = 0
    n = len(source)
    in_block_comment = 0
    in_string = False
    in_raw_hashes: int | None = None

    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""

        if in_block_comment > 0:
            if ch == "/" and nxt == "*":
                in_block_comment += 1
                out.extend([" ", " "])
                i += 2
            elif ch == "*" and nxt == "/":
                in_block_comment -= 1
                out.extend([" ", " "])
                i += 2
            else:
                out.append("\n" if ch == "\n" else " ")
                i += 1
            continue

        if in_raw_hashes is not None:
            if ch == '"':
                hashes = 0
                j = i + 1
                while j < n and source[j] == "#" and hashes < in_raw_hashes:
                    hashes += 1
                    j += 1
                if hashes == in_raw_hashes:
                    out.extend([" "] * (1 + in_raw_hashes))
                    i = j
                    in_raw_hashes = None
                    continue
            out.append("\n" if ch == "\n" else " ")
            i += 1
            continue

        if in_string:
            if ch == "\\" and i + 1 < n:
                out.extend([" ", "\n" if nxt == "\n" else " "])
                i += 2
            elif ch == '"':
                out.append(" ")
                in_string = False
                i += 1
            else:
                out.append("\n" if ch == "\n" else " ")
                i += 1
            continue

        if ch == "/" and nxt == "/":
            while i < n and source[i] != "\n":
                out.append(" ")
                i += 1
            continue

        if ch == "/" and nxt == "*":
            in_block_comment = 1
            out.extend([" ", " "])
            i += 2
            continue

        if ch == "r" and nxt in ('"', "#"):
            j = i + 1
            while j < n and source[j] == "#":
                j += 1
            if j < n and source[j] == '"':
                in_raw_hashes = j - (i + 1)
                out.extend([" "] * (j - i + 1))
                i = j + 1
                continue

        if ch == '"':
            in_string = True
            out.append(" ")
            i += 1
            continue

        if ch == "'" and i + 2 < n and source[i + 1] != "'" and (source[i + 2] == "'" or (source[i + 1] == "\\" and i + 3 < n and source[i + 3] == "'")):
            end = i + 4 if source[i + 1] == "\\" else i + 3
            out.extend([" "] * (end - i))
            i = end
            continue

        out.append(ch)
        i += 1

    return "".join(out).splitlines()


def find_block_end(lines: list[str], start_idx: int) -> int | None:
    depth = 0
    seen_open = False
    for idx in range(start_idx, len(lines)):
        for ch in lines[idx]:
            if ch == "{":
                depth += 1
                seen_open = True
            elif ch == "}":
                depth -= 1
                if seen_open and depth == 0:
                    return idx
        if not seen_open and ";" in lines[idx]:
            return None
    return None


def compute_complexity(fn_lines: list[str]) -> int:
    body = "\n".join(fn_lines)
    comp = 1 + len(DECISION_KEYWORDS.findall(body))
    # Count match arms beyond the first arm in each match block
    idx = 0
    while idx < len(fn_lines):
        if MATCH_KW.search(fn_lines[idx]):
            end = find_block_end(fn_lines, idx)
            if end is not None:
                arms = sum(line.count("=>") for line in fn_lines[idx : end + 1])
                if arms > 1:
                    comp += arms - 1
                idx = end + 1
                continue
        idx += 1
    return comp


def analyse_file(rs_path: Path, cov_map: dict[int, int]) -> list[tuple[str, int, int, float, float]]:
    raw = rs_path.read_text(encoding="utf-8")
    clean_lines = strip_comments_and_strings(raw)
    results: list[tuple[str, int, int, float, float]] = []

    idx = 0
    while idx < len(clean_lines):
        line = clean_lines[idx]
        if "#[cfg(test)]" in raw.splitlines()[idx]:
            end = find_block_end(clean_lines, idx)
            if end is not None:
                idx = end + 1
                continue

        match = FN_SIG.match(line)
        if match:
            fn_name = match.group(1)
            end = find_block_end(clean_lines, idx)
            if end is not None:
                start_line = idx + 1
                end_line = end + 1
                comp = compute_complexity(clean_lines[idx : end + 1])
                da_lines = [hits for ln, hits in cov_map.items() if start_line <= ln <= end_line]
                if da_lines:
                    cov = sum(1 for h in da_lines if h > 0) / len(da_lines)
                else:
                    cov = 1.0 if comp == 1 else 0.0
                crap = (comp ** 2) * ((1.0 - cov) ** 3) + comp
                results.append((fn_name, start_line, comp, cov, crap))
                idx = end + 1
                continue
        idx += 1
    return results


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    lcov_path = run_llvm_cov(root)
    coverage = parse_lcov(lcov_path)

    all_scores: list[tuple[float, str, str, int, int, float]] = []
    for base_dir in (root / "crates", root / "bins"):
        if not base_dir.is_dir():
            continue
        for dirpath, dirnames, filenames in os.walk(base_dir):
            dirnames[:] = [d for d in dirnames if d not in ("target", "tests")]
            for fname in sorted(filenames):
                if not fname.endswith(".rs") or fname == "main.rs":
                    continue
                rs_path = (Path(dirpath) / fname).resolve()
                rel = rs_path.relative_to(root).as_posix()
                cov_map = coverage.get(rs_path, {})
                for fn_name, line_no, comp, cov, crap in analyse_file(rs_path, cov_map):
                    all_scores.append((crap, rel, fn_name, line_no, comp, cov))

    if not all_scores:
        print("ERROR: No production Rust functions analysed.", file=sys.stderr)
        return 1

    all_scores.sort(reverse=True)
    max_crap = all_scores[0][0]
    print(f"Analysed {len(all_scores)} production functions | Max CRAP: {max_crap:.2f} (threshold <= {CRAP_THRESHOLD:.1f})")
    for crap, rel, fn_name, line_no, comp, cov in all_scores[:10]:
        print(f"  CRAP={crap:6.2f}  comp={comp:2d}  cov={cov*100:5.1f}%  {rel}:{line_no} ({fn_name})")

    violations = [s for s in all_scores if s[0] > CRAP_THRESHOLD]
    if violations:
        print(f"\nERROR: {len(violations)} function(s) exceed CRAP threshold {CRAP_THRESHOLD:.1f}!", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
