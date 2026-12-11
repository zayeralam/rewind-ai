"""Automatic provider interception enabled by the `rewind run` CLI."""

import importlib
import os
import runpy
import sys
from pathlib import Path


def _run_previous_sitecustomize():
    shim_file = Path(__file__).resolve()
    for entry in sys.path[1:]:
        candidate = Path(entry or os.getcwd()) / "sitecustomize.py"
        if candidate.is_file() and candidate.resolve() != shim_file:
            runpy.run_path(str(candidate), run_name="sitecustomize")
            return


def _provider_is_installed(package_name):
    try:
        importlib.import_module(package_name)
    except ModuleNotFoundError as error:
        if error.name == package_name or error.name.startswith(package_name + "."):
            return False
        raise
    return True


def _install_rewind_interceptors():
    try:
        import rewind_ai
    except ModuleNotFoundError as error:
        if error.name == "rewind_ai" or error.name.startswith("rewind_ai."):
            sys.stderr.write(
                "rewind: rewind-ai-runtime is not installed; automatic interception is disabled\n"
            )
            return
        raise

    engine = rewind_ai.init_from_env()
    providers = (
        ("openai", rewind_ai.patch_openai),
        ("anthropic", rewind_ai.patch_anthropic),
    )
    for package_name, patcher in providers:
        if _provider_is_installed(package_name):
            patcher(engine=engine)


_run_previous_sitecustomize()
_install_rewind_interceptors()
