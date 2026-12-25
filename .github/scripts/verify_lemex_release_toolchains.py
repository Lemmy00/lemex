#!/usr/bin/env python3
"""Enforce the stable-toolchain mitigation for the locked Dalek 4.1.3 runtime."""
from __future__ import annotations

import argparse
import ast
import os
from pathlib import Path
import re
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[2]


def verify(root: Path, environment: dict[str, str]) -> str:
    channel = tomllib.loads((root / "codex-rs/rust-toolchain.toml").read_text())["toolchain"]["channel"]
    if re.fullmatch(r"\d+\.\d+\.\d+", channel) is None:
        raise ValueError("Lemex native packages require a pinned stable Rust toolchain")
    if environment.get("RUSTC_BOOTSTRAP", "0") not in ("", "0"):
        raise ValueError("RUSTC_BOOTSTRAP invalidates the Dalek stable-toolchain mitigation")
    packages = tomllib.loads((root / "codex-rs/Cargo.lock").read_text())["package"]
    dalek = {entry["version"] for entry in packages if entry["name"] == "curve25519-dalek"}
    if dalek != {"4.1.3"}:
        raise ValueError("Reassess RUSTSEC-2026-0620 when changing the locked Dalek version")
    module = ast.parse((root / "MODULE.bazel").read_text())
    defaults = []
    for call in ast.walk(module):
        if not isinstance(call, ast.Call) or not isinstance(call.func, ast.Attribute):
            continue
        owner = call.func.value
        if not isinstance(owner, ast.Name):
            continue
        values = {keyword.arg: keyword.value for keyword in call.keywords}
        if owner.id == "toolchains" and call.func.attr == "toolchain":
            defaults.append(ast.literal_eval(values["version"]))
        if owner.id == "nightly_rust" and call.func.attr == "repository_set":
            # Upstream's Windows lint toolchains must not match a shipped native platform.
            targets = ast.literal_eval(values.get("target_compatible_with", ast.List(elts=[])))
            if "@platforms//os:windows" not in targets:
                raise ValueError("Nightly Bazel toolchains must remain constrained to Windows")
    if defaults != [channel]:
        raise ValueError("Cargo and default Bazel Rust toolchains must share the stable pin")
    return channel


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rustc", action="store_true", help="also verify the active Cargo compiler")
    args = parser.parse_args()
    channel = verify(ROOT, dict(os.environ))
    if args.rustc:
        version = subprocess.check_output(["rustc", "--version"], cwd=ROOT / "codex-rs", text=True)
        if not version.startswith(f"rustc {channel} ("):
            raise ValueError("The active Cargo compiler does not match the verified stable pin")
    print(f"Lemex native toolchains: stable Rust {channel}; Dalek 4.1.3 AVX-512 backend unavailable")


if __name__ == "__main__":
    main()
