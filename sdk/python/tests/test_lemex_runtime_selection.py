"""An SDK operation must never install or download an upstream CLI."""
import importlib.util
from pathlib import Path
from unittest.mock import patch

import pytest

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("lemex_runtime_setup", ROOT / "_runtime_setup.py")
runtime_setup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runtime_setup)


def test_missing_cli_gives_explicit_install_instructions():
    with patch.object(runtime_setup.shutil, "which", return_value=None):
        with pytest.raises(runtime_setup.RuntimeSetupError, match="Install @lemmy00/lemex"):
            runtime_setup.ensure_runtime_package_installed("python", ROOT)


def test_existing_cli_is_checked_without_changing_install_target(tmp_path):
    from subprocess import CompletedProcess
    binary = tmp_path / "path with spaces" / "lemex"
    target = tmp_path / "unused install target"
    with patch.object(runtime_setup.shutil, "which", return_value=str(binary)), patch.object(
        runtime_setup.subprocess, "run", return_value=CompletedProcess([], 0, "lemex 0.1.8\n", "")
    ) as run:
        assert runtime_setup.ensure_runtime_package_installed("python", ROOT, target) == "0.1.8"
        assert run.call_args.args[0] == [str(binary.resolve()), "--version"]
        assert not target.exists()


def test_client_resolves_only_an_independently_installed_lemex(tmp_path):
    from openai_codex import client
    binary = tmp_path / "lemex"
    with patch.object(client.shutil, "which", return_value=str(binary)) as which:
        assert client._installed_codex_path() == binary.resolve()
        which.assert_called_once_with("lemex")
        assert client._installed_codex_path_dirs() == ()
    with patch.object(client.shutil, "which", return_value=None):
        with pytest.raises(FileNotFoundError, match="Lemex CLI was not found"):
            client._installed_codex_path()
