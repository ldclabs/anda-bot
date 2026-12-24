# Frozen Python modules for Code Mode

The worker compiles these sources into its binary with
`rustpython_vm::py_freeze!`, so scripts can use modules such as `json`, `re`
and `datetime` without file access. `_MODULES` in `guest.py` lists the ones
scripts may import.

All files except `locale.py`, `os.py` and `warnings.py` are copied unchanged
from the `Lib` directory of `rustpython-pylib` 0.6.0, the release that matches
`rustpython-vm`. They are under the Python Software Foundation License; see
`PSF-LICENSE`. The three exceptions are Anda's stubs. `warnings` needs the
native `_contextvars` upstream, and `_strptime` and `calendar` need only a few
names of `locale` and `os`, which the worker does not include.

The set is the import closure of the allowed modules, with `_strptime` for
`datetime.strptime()` and `heapq` for `Counter.most_common()`. Modules such as
`_sre`, `_abc`, `itertools`, `time` and `copyreg` are built into the VM.

When upgrading RustPython, copy the same files from the new
`rustpython-pylib` release. `re` must match the VM's `_sre`:
`re/_constants.py` checks its `MAGIC`. If a module gains a new import at
module level, add that module or the import fails at run time.
