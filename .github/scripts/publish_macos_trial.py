"""Install a verified macOS trial as a set, using same-filesystem renames."""
from pathlib import Path
import sys


def publish(staging, output):
    platform = staging.parent
    if (platform.parent != output or platform.name not in ("macos-arm64", "macos-x64")
            or not staging.name.startswith(".CShell.app.staging.") or staging.resolve() != staging):
        raise ValueError("Unexpected trial staging directory")
    archive = output / f"CShell-trial-{platform.name}.zip"
    targets = (platform / "CShell.app", platform / "build-info.json",
               archive, archive.with_suffix(".zip.sha256"))
    for target in targets:
        staged = staging / target.name
        if staged.is_symlink() or not (staged.is_dir() if target.suffix == ".app" else staged.is_file()):
            raise ValueError(f"Missing or invalid staged item: {staged}")
        if target.is_symlink() or (target.exists() and target.is_dir() != staged.is_dir()):
            raise ValueError(f"Unexpected trial destination: {target}")
    previous = staging / "previous"
    previous.mkdir()
    moves = []

    def move(source, destination):
        source.replace(destination)
        moves.append((destination, source))

    try:
        for target in targets:
            if target.exists():
                move(target, previous / target.name)
            move(staging / target.name, target)
    except BaseException:
        # Undo in reverse order so the new bundle leaves before restoring the old.
        errors = []
        for source, destination in reversed(moves):
            try:
                source.replace(destination)
            except OSError as error:
                errors.append(str(error))
        if errors:
            raise RuntimeError("Trial rollback failed: " + ", ".join(errors))
        previous.rmdir()
        raise


if __name__ == "__main__":
    root = Path(__file__).resolve().parents[2]
    publish(Path(sys.argv[1]), root / "artifacts/ui-refresh-20261015/bin")
