"""Build a Windows ZIP and MCPB from the exact executable in the release wheel."""

import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile

[wheel] = Path("dist").glob("free_search_mcp-*-win_amd64.whl")
exe = "free-search-mcp.exe"
out = Path("bundles")
out.mkdir(exist_ok=True)

with tempfile.TemporaryDirectory() as tmp:
    stage = shutil.copytree("mcpb", Path(tmp) / "mcpb")
    manifest_file = stage / "manifest.json"
    manifest = json.loads(manifest_file.read_text(encoding="utf-8"))
    manifest["compatibility"]["platforms"] = ["win32"]
    manifest["server"]["entry_point"] = f"bin/{exe}"
    manifest["server"]["mcp_config"]["command"] = "${__dirname}/bin/" + exe
    manifest_file.write_text(json.dumps(manifest, ensure_ascii=False), encoding="utf-8")

    binary = stage / "bin" / exe
    binary.parent.mkdir()
    with ZipFile(wheel) as archive:
        [entry] = [name for name in archive.namelist() if name.endswith(f".data/scripts/{exe}")]
        binary.write_bytes(archive.read(entry))

    name = f"free-search-mcp-{manifest['version']}-windows-x86_64"
    with ZipFile(out / f"{name}.zip", "w", compression=ZIP_DEFLATED) as archive:
        archive.write(binary, exe)
    subprocess.run(
        [
            "npx.cmd",
            "--yes",
            "@anthropic-ai/mcpb@" + os.environ["MCPB_VERSION"],
            "pack",
            str(stage),
            str(out / f"{name}.mcpb"),
        ],
        check=True,
    )
