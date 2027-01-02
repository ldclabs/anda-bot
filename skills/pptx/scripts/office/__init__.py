from pathlib import Path
import sys

def _shared_office_dir() -> Path:
    here = Path(__file__).resolve()
    for base in (here.parents[3] / "xlsx/scripts/office", here.parents[4] / "bundled-skills/xlsx/scripts/office"):
        if (base / "schemas").is_dir():
            return base
    raise FileNotFoundError("Shared office toolkit (xlsx/scripts/office) not found")

_SHARED = str(_shared_office_dir())
__path__ = [_SHARED]
if _SHARED not in sys.path:
    sys.path.insert(0, _SHARED)
