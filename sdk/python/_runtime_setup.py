"""Compatibility helper for source examples using an already installed Lemex CLI.

Runtime installation is explicit and managed independently of this Python SDK.
"""
import re
import shutil
import subprocess
from pathlib import Path

class RuntimeSetupError(RuntimeError):
    pass

def pinned_runtime_version() -> str:
    executable = shutil.which("lemex")
    if executable is None:
        raise RuntimeSetupError("Install @lemmy00/lemex and make lemex available on PATH.")
    result = subprocess.run([str(Path(executable).resolve()), "--version"],
                            check=True, capture_output=True, text=True, timeout=15)
    match = re.search(r"\b(\d+\.\d+\.\d+(?:-[\w.]+)?)\b", result.stdout)
    if match is None:
        raise RuntimeSetupError("The installed Lemex CLI did not report a version.")
    return match.group(1)

def ensure_runtime_package_installed(
    python_executable: str | Path,
    sdk_python_dir: Path,
    install_target: Path | None = None,
) -> str:
    """Validate the local executable without downloading or installing a runtime."""
    return pinned_runtime_version()
