#!/usr/bin/env python3
"""Build an installable ZIP from the already compiled extension and sidecar."""
import json
from pathlib import Path
import stat
import subprocess
import sys
import zipfile

platform, binary, wasm, output = sys.argv[1:]
here = Path(__file__).resolve().parent
binary = Path(binary)
wasm = Path(wasm)
assert platform in {"windows-x64", "linux-x64"}
windows = platform == "windows-x64"
assert binary.read_bytes().startswith(b"MZ" if windows else b"\x7fELF")
assert wasm.read_bytes().startswith(b"\x00asm")
binary_name = "java-tree-sitter-nav" + (".exe" if windows else "")
entries = [
    ("extension/java-tree-sitter-nav/extension.toml", here/"extension.toml", 0o644),
    ("extension/java-tree-sitter-nav/extension.wasm", wasm, 0o644),
    (f"bin/{binary_name}", binary, 0o755),
    ("settings.example.json", here/"settings.example.json", 0o644),
    ("README.zh-CN.md", here/"README.zh-CN.md", 0o644),
    ("LICENSE-APACHE", here.parents[1]/"LICENSE-APACHE", 0o644),
]
for area, manifest in (("extension", here/"Cargo.toml"), ("sidecar", here/"sidecar/Cargo.toml")):
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--locked", "--manifest-path", str(manifest)
    ]))
    for package in metadata["packages"]:
        if not package["source"]:
            continue
        crate = Path(package["manifest_path"]).parent
        label = f'{package["name"]}-{package["version"]}'
        for notice in sorted(crate.iterdir()):
            if notice.is_file() and notice.name.upper().startswith(("LICENSE", "COPYRIGHT", "NOTICE", "COPYING")):
                entries.append((f"licenses/{area}/{label}/{notice.name}", notice, 0o644))
with zipfile.ZipFile(output, "w") as archive:
    for name, source, mode in entries:
        info = zipfile.ZipInfo(name, date_time=(2026, 12, 3, 0, 0, 0))
        info.create_system = 3
        info.external_attr = (stat.S_IFREG | mode) << 16
        archive.writestr(info, source.read_bytes(), compress_type=zipfile.ZIP_DEFLATED)
with zipfile.ZipFile(output) as archive:
    assert archive.testzip() is None
    for name, source, mode in entries:
        assert archive.read(name) == source.read_bytes(), name
