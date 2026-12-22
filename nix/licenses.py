"""Writes THIRD-PARTY and texts/ for the container image. nix/licenses.nix calls it and says what they are.

Usage: licenses.py DESCRIPTION CRATES VENDOR-DIRECTORY OUTPUT-DIRECTORY
"""

import json
import re
import sys
import tarfile
from collections.abc import Iterator
from pathlib import Path, PurePosixPath

# For example LICENSE-MIT, COPYING3, COPYINGv2, COPYING.LIB and license.txt. Some licences refer to a file AUTHORS.
NOTICE = re.compile(r"(licen[cs]es?|copying|copyright|notice|unlicense|authors)([-._0-9v].*)?", re.IGNORECASE)
# Source code of that name, for example the module `license.rs` of a crate.
CODE = {".c", ".h", ".py", ".rs", ".sh"}

HEADER = """\
Programs and libraries of other people in this container image

The licence texts and copyright notices are in the directory texts/ beside this file. They are copied from the sources.
The image contains the packages unchanged as nixpkgs builds them. Its revision has the build instructions and patches:
https://github.com/NixOS/nixpkgs/tree/{revision}
"""


def notices(source: Path) -> Iterator[tuple[PurePosixPath, bytes]]:
    """Finds the licence texts and notices in a source, which is a directory or an archive."""

    def wanted(name: PurePosixPath) -> bool:
        return NOTICE.fullmatch(name.name) is not None and name.suffix not in CODE

    if source.is_dir():
        for file in sorted(source.rglob("*")):
            name = PurePosixPath(file.relative_to(source))
            if wanted(name) and file.is_file():
                yield name, file.read_bytes()
        return
    with tarfile.open(source) as archive:
        for member in archive:
            # Without the first directory, which has the name of the package.
            name = PurePosixPath(*PurePosixPath(member.name).parts[1:])
            if wanted(name) and member.isfile():
                yield name, archive.extractfile(member).read()


def write_texts(source: Path, directory: Path) -> bool:
    """Copies the licence texts of a source, and says whether there are any."""
    found = False
    for name, content in notices(source):
        # A list of authors alone is no licence.
        found = found or not name.name.lower().startswith("authors")
        file = directory / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(content)
    return found


def entry(name: str, version: str, license_expression: str, address: str) -> str:
    return f"{name} {version}\n  Licence: {license_expression}\n  Source:  {address}"


def write_packages(description: dict, texts: Path) -> list[str]:
    package_of = {store_path: package for package in description["packages"] for store_path in package["storePaths"]}
    packages = {}
    for store_path in Path(description["closure"]).read_text().split():
        if store_path in description["ownStorePaths"]:
            continue
        if store_path not in package_of:
            sys.exit(f"The image has {store_path}. Add its package to nix/licenses.nix")
        package = package_of[store_path]
        packages[package["name"]] = package
    library = description["rustLibrary"]
    packages[library["name"]] = library

    entries = []
    for name, package in sorted(packages.items()):
        if not write_texts(Path(package["source"]), texts / name):
            sys.exit(f"The source of {name} has no licence text")
        entries.append(entry(name, package["version"], package["license"], package["address"]))
    return entries


def write_crates(tree: str, vendor_directory: Path, texts: Path) -> list[str]:
    crates = set()
    # The first line is the driver itself.
    for line in tree.splitlines()[1:]:
        # For example `tonic v0.14.11|MIT|https://github.com/hyperium/tonic`, with ` (*)` if it was there before.
        identity, license_expression, repository = line.removesuffix(" (*)").split("|")
        name, version = identity.split()[:2]
        crates.add((name, version.removeprefix("v"), license_expression, repository))

    entries = []
    for name, version, license_expression, repository in sorted(crates):
        target = texts / "crates" / f"{name}-{version}"
        if not write_texts(vendor_directory / f"{name}-{version}", target):
            # Some repositories have several crates and put the text only into some of them.
            siblings = [crate for crate in sorted(crates) if crate[3] == repository and crate[2] == license_expression]
            if not any(write_texts(vendor_directory / f"{crate[0]}-{crate[1]}", target) for crate in siblings):
                sys.exit(f"The crate {name} {version} has no licence text")
        entries.append(entry(name, version, license_expression, f"https://crates.io/crates/{name}/{version}"))
    return entries


def main() -> None:
    description_file, tree_file, vendor_directory, output = map(Path, sys.argv[1:])
    description = json.loads(description_file.read_text())
    texts = output / "texts"
    parts = [
        HEADER.format(revision=description["nixpkgsRevision"]),
        *write_packages(description, texts),
        "\nRust crates in the program ugreen-csi\n",
        *write_crates(tree_file.read_text(), vendor_directory, texts),
    ]
    (output / "THIRD-PARTY").write_text("\n".join(parts) + "\n")


main()
