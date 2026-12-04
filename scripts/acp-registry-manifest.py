#!/usr/bin/env python3
"""Generate the ACP Registry entry for a CodeSmith release.

The registry index (https://cdn.agentclientprotocol.com/registry/v1/latest/
registry.json) lists agents by platform, each with an archive URL, a command
path inside the archive, and its SHA-256. This script reads the release
bundles built by `.github/workflows/release.yml` and emits that entry.

Usage:
    scripts/acp-registry-manifest.py --bundles-dir bundles \
        --version 0.12.0 \
        --base-url https://github.com/camilesing/CodeSmith/releases/download/v0.12.0 \
        --output bundles/codesmith-acp-agent.json

Registry platform keys (the same vocabulary t3code and other ACP clients
resolve): darwin-aarch64, darwin-x86_64, linux-aarch64, linux-x86_64,
windows-x86_64. CodeSmith's linux-riscv64 bundle has no registry key and is
intentionally skipped.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

# (registry target, release archive, command path inside the archive)
PLATFORMS = [
    ("darwin-aarch64", "codesmith-macos-arm64.tar.gz", "codesmith-macos-arm64/codesmith"),
    ("darwin-x86_64", "codesmith-macos-x64.tar.gz", "codesmith-macos-x64/codesmith"),
    ("linux-aarch64", "codesmith-linux-arm64.tar.gz", "codesmith-linux-arm64/codesmith"),
    ("linux-x86_64", "codesmith-linux-x64.tar.gz", "codesmith-linux-x64/codesmith"),
    ("windows-x86_64", "codesmith-windows-x64.zip", "codesmith-windows-x64/codesmith.exe"),
]

AGENT_ID = "codesmith"
AGENT_NAME = "CodeSmith"
DESCRIPTION = "Terminal coding agent for open-weight models"
REPOSITORY = "https://github.com/camilesing/CodeSmith"
LICENSE = "MIT"
AUTHORS = ["CodeSmith contributors"]
ARGS = ["serve", "--acp"]

_VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.MULTILINE)


def workspace_version(cargo_toml: Path) -> str:
    text = cargo_toml.read_text(encoding="utf-8")
    section = text.split("[workspace.package]", 1)
    if len(section) != 2:
        raise SystemExit(f"{cargo_toml}: no [workspace.package] section")
    match = _VERSION_RE.search(section[1])
    if match is None:
        raise SystemExit(f"{cargo_toml}: no version in [workspace.package]")
    return match.group(1)


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def safe_command(cmd: str) -> str:
    path = Path(cmd)
    if path.is_absolute() or ".." in path.parts:
        raise SystemExit(f"unsafe command path in archive: {cmd!r}")
    return cmd


def build_entry(bundles: Path, version: str, base_url: str, allow_missing: bool) -> dict:
    binary: dict[str, dict] = {}
    missing: list[str] = []
    for target, archive_name, cmd in PLATFORMS:
        archive = bundles / archive_name
        if not archive.is_file():
            missing.append(archive_name)
            continue
        binary[target] = {
            "archive": f"{base_url.rstrip('/')}/{archive_name}",
            "cmd": safe_command(cmd),
            "sha256": sha256(archive),
            "args": list(ARGS),
        }
    if missing and not allow_missing:
        raise SystemExit(
            "missing release bundles: "
            + ", ".join(missing)
            + " (pass --allow-missing to emit the targets that exist)"
        )
    if not binary:
        raise SystemExit("no release bundles found")

    return {
        "version": version,
        "agents": [
            {
                "id": AGENT_ID,
                "name": AGENT_NAME,
                "version": version,
                "description": DESCRIPTION,
                "authors": AUTHORS,
                "license": LICENSE,
                "website": REPOSITORY,
                "repository": REPOSITORY,
                "distribution": {"binary": binary},
            }
        ],
    }


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--bundles-dir",
        type=Path,
        default=Path("bundles"),
        help="directory holding the release archives (default: bundles)",
    )
    parser.add_argument(
        "--version",
        help="release version (default: [workspace.package] version in Cargo.toml)",
    )
    parser.add_argument(
        "--base-url",
        help="release download URL prefix (default: GitHub releases for the version)",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="write the JSON here instead of stdout",
    )
    parser.add_argument(
        "--allow-missing",
        action="store_true",
        help="emit only the platform bundles that exist",
    )
    args = parser.parse_args(argv)

    version = args.version
    if version is None:
        cargo = Path(__file__).resolve().parent.parent / "Cargo.toml"
        version = workspace_version(cargo)
    base_url = args.base_url or (
        f"https://github.com/camilesing/CodeSmith/releases/download/v{version}"
    )
    entry = build_entry(args.bundles_dir, version, base_url, args.allow_missing)
    body = json.dumps(entry, indent=2) + "\n"
    if args.output is None:
        sys.stdout.write(body)
    else:
        args.output.write_text(body, encoding="utf-8")
        print(f"wrote {args.output}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))