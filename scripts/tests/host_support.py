"""What a test may need from its host. Without it the test is skipped with the reason."""

import os
from pathlib import Path
import shutil
import unittest

WINDOWS_NO_SYMLINK_RIGHT = 1314


def symlink(link, target, target_is_directory=False):
    """Create a symbolic link. Windows allows it only in Developer Mode or to an administrator."""
    try:
        Path(link).symlink_to(target, target_is_directory=target_is_directory)
    except OSError as error:
        if getattr(error, "winerror", None) != WINDOWS_NO_SYMLINK_RIGHT:
            raise
        raise unittest.SkipTest("this Windows account may not create symbolic links") from None


def bash():
    """The bash to run. On Windows a plain `bash` starts WSL, so take the one that Git installs."""
    if os.name != "nt":
        return "bash"
    git = shutil.which("git")
    for folder in Path(git).resolve().parents if git else ():
        if (folder / "bin/bash.exe").is_file():
            return str(folder / "bin/bash.exe")
    raise unittest.SkipTest("Git Bash is not installed")
