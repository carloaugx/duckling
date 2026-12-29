#!/usr/bin/env python3
"""Generate Flathub-compatible cargo-sources.json from Cargo.lock.

Uses only the Python standard library (Python 3.11+ tomllib) so it works
offline without external pip dependencies.
"""

from __future__ import annotations

import json
import sys
import tomllib
from pathlib import Path

CRATES_IO_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
VENDOR_DIR = "cargo/vendor"

CARGO_CONFIG_TOML = f"""[source.vendored-sources]
directory = "{VENDOR_DIR}"

[source.crates-io]
replace-with = "vendored-sources"
"""


def generate_sources(cargo_lock_path: Path) -> list[dict]:
    with cargo_lock_path.open("rb") as f:
        lock_data = tomllib.load(f)

    packages = lock_data.get("package", [])
    sources: list[dict] = []
    seen: set[tuple[str, str]] = set()

    for pkg in packages:
        source = pkg.get("source")
        if not source:
            # Local workspace package
            continue
        if source != CRATES_IO_SOURCE:
            raise RuntimeError(
                f"Unsupported non-crates.io source for {pkg.get('name')}: {source}"
            )

        name = pkg["name"]
        version = pkg["version"]
        checksum = pkg.get("checksum")
        if not checksum:
            raise RuntimeError(f"Missing checksum for {name} {version}")

        key = (name, version)
        if key in seen:
            continue
        seen.add(key)

        dest = f"{VENDOR_DIR}/{name}-{version}"
        sources.append(
            {
                "type": "archive",
                "archive-type": "tar-gzip",
                "url": f"https://static.crates.io/crates/{name}/{name}-{version}.crate",
                "sha256": checksum,
                "dest": dest,
            }
        )
        sources.append(
            {
                "type": "inline",
                "contents": json.dumps({"package": checksum, "files": {}}),
                "dest": dest,
                "dest-filename": ".cargo-checksum.json",
            }
        )

    sources.append(
        {
            "type": "inline",
            "contents": CARGO_CONFIG_TOML,
            "dest": ".cargo",
            "dest-filename": "config.toml",
        }
    )
    return sources


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    cargo_lock = Path(sys.argv[1]) if len(sys.argv) > 1 else root / "Cargo.lock"
    output = (
        Path(sys.argv[2])
        if len(sys.argv) > 2
        else root / "packaging" / "flatpak" / "cargo-sources.json"
    )

    sources = generate_sources(cargo_lock)
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("w", encoding="utf-8") as f:
        json.dump(sources, f, indent=2)
        f.write("\n")

    crate_count = (len(sources) - 1) // 2
    print(f"Generated {output} with {crate_count} crates from {cargo_lock}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
