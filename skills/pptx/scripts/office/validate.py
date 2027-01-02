#!/usr/bin/env python3
import runpy
from pathlib import Path
import sys

here = Path(__file__).resolve()
for base in (here.parents[3] / "xlsx/scripts/office", here.parents[4] / "bundled-skills/xlsx/scripts/office"):
    if (base / "validate.py").is_file():
        if str(base) not in sys.path:
            sys.path.insert(0, str(base))
        runpy.run_path(str(base / "validate.py"), run_name="__main__")
        break
else:
    raise SystemExit("Shared office validator (xlsx/scripts/office/validate.py) not found")
