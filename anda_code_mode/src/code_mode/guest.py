"""Host-supplied bootstrap for one isolated RustPython worker."""

PYCF_ONLY_AST = 1024

# The host supplies only a private IPC function and a bounded JSON encoder.
# Native permissions and run accounting live outside the interpreter.
class ToolError(Exception):
    def __init__(self, error):
        super().__init__(error["message"])
        self.code = error["code"]
        self.message = error["message"]
        self.data = error.get("data")


def type_schema(node):
    kind = type(node).__name__
    if kind == "Name" and node.id in ("str", "int", "float", "bool"):
        return {"type": {"str": "string", "int": "integer", "float": "number", "bool": "boolean"}[node.id]}
    if kind == "Subscript" and getattr(node.value, "id", None) == "list":
        return {"type": "array", "items": type_schema(node.slice)}
    if kind == "BinOp" and type(node.op).__name__ == "BitOr":
        for value, none in ((node.left, node.right), (node.right, node.left)):
            if type(none).__name__ == "Constant" and none.value is None:
                schema = type_schema(value)
                if isinstance(schema["type"], str):
                    schema["type"] = [schema["type"], "null"]
                    return schema
    raise ValueError("unsupported annotation at line " + str(getattr(node, "lineno", 1)))


def literal(node, schema):
    if type(node).__name__ == "Constant":
        value = node.value
    elif (type(node).__name__ == "UnaryOp" and type(node.op).__name__ in ("USub", "UAdd")
          and type(node.operand).__name__ == "Constant" and type(node.operand.value) in (int, float)):
        value = -node.operand.value if type(node.op).__name__ == "USub" else node.operand.value
    else:
        raise ValueError("use an immutable literal default at line " + str(node.lineno))
    types = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
    matches = {str: "string", int: "integer", float: "number", bool: "boolean", type(None): "null"}
    if matches.get(type(value)) not in types and not (type(value) is int and "number" in types):
        raise ValueError("default does not match annotation at line " + str(node.lineno))
    if type(value) is float and not (-float("inf") < value < float("inf")):
        raise ValueError("default must be finite")
    return value


def inspect_source(source):
    module = compile(source, "<registered>", "exec", PYCF_ONLY_AST)
    if len(module.body) != 1 or type(module.body[0]).__name__ != "FunctionDef":
        extra = next((node for node in module.body if type(node).__name__ != "FunctionDef"),
                     module.body[-1] if module.body else None)
        line = getattr(extra, "lineno", 1)
        raise ValueError(f"<registered>:{line}: declare one top-level def; put imports and helpers inside its body")
    fn = module.body[0]
    args = fn.args
    if fn.decorator_list or getattr(fn, "type_params", []) or args.posonlyargs or args.vararg or args.kwarg:
        raise ValueError(f"<registered>:{fn.lineno}: use an undecorated function with named arguments")
    if not (fn.name.isascii() and fn.name.islower() and fn.name[0].isalpha() and len(fn.name) <= 56):
        raise ValueError(f"<registered>:{fn.lineno}: use a lowercase function name of at most 56 characters")
    first = fn.body[0]
    doc = getattr(getattr(first, "value", None), "value", None)
    if type(first).__name__ != "Expr" or type(doc) is not str or not doc.strip() or len(doc) > 1600:
        raise ValueError(f"<registered>:{first.lineno}: provide a short descriptive docstring")
    params = list(args.args) + list(args.kwonlyargs)
    defaults = [None] * (len(args.args)-len(args.defaults)) + list(args.defaults) + list(args.kw_defaults)
    props, allowed_defaults, signature = {}, {}, []
    for arg, default in zip(params, defaults):
        if arg.annotation is None:
            raise ValueError(f"<registered>:{arg.lineno}: add a type annotation for {arg.arg}")
        schema = type_schema(arg.annotation)
        spec = arg.arg + ": " + py_type(schema)
        if default is not None:
            value = literal(default, schema)
            allowed_defaults[arg.arg] = value
            spec += " = " + repr(value)
            schema["description"] = "Python default: " + repr(value)
        props[arg.arg] = schema
        signature.append(spec)
    returns = return_type(fn.returns) if fn.returns is not None else "JsonValue"
    # Verify the body also compiles, without executing definitions or defaults.
    compile(source, "<registered>", "exec")
    return {"name": "script__" + fn.name, "description": doc.strip(),
            "signature": "(" + ", ".join(signature) + ") -> " + returns, "defaults": allowed_defaults,
            "parameters": {"type": "object", "properties": props, "required": list(props), "additionalProperties": False}}


def return_type(node):
    kind = type(node).__name__
    if kind == "Constant" and node.value is None:
        return "None"
    if kind == "Name" and node.id == "dict":
        return "dict"
    if kind == "Subscript" and getattr(node.value, "id", None) == "dict":
        elts = getattr(node.slice, "elts", None)
        if type(node.slice).__name__ == "Tuple" and len(elts) == 2 and type(elts[0]).__name__ == "Name" and elts[0].id == "str":
            return "dict[str, " + return_type(elts[1]) + "]"
    if kind == "Subscript" and getattr(node.value, "id", None) == "list":
        return "list[" + return_type(node.slice) + "]"
    if kind == "BinOp" and type(node.op).__name__ == "BitOr":
        for value, none in ((node.left, node.right), (node.right, node.left)):
            if type(none).__name__ == "Constant" and none.value is None:
                inner = return_type(value)
                if inner != "None" and not inner.endswith(" | None"):
                    return inner + " | None"
    return py_type(type_schema(node))


def py_type(schema):
    names = {"string": "str", "integer": "int", "number": "float", "boolean": "bool", "null": "None"}
    types = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
    return " | ".join("list[" + py_type(schema["items"]) + "]" if t == "array" else names[t] for t in types)


class Tools:
    def __getattr__(self, name):
        if name.startswith("_"):
            raise AttributeError(name)
        return self[name]

    def __getitem__(self, name):
        def call(*positional, **args):
            if positional:
                raise TypeError(f"tools.{name}() takes keyword arguments only, such as tools.{name}(key=value)")
            item = _call_batch([(name, args)], False)[0]
            if isinstance(item, ToolError):
                raise item
            return item
        return call


def _call_batch(calls, batch, for_append=False):
    items = _exchange({"op": "calls", "batch": batch, "for_append": for_append,
                       "calls": [(name, plain(args)) for name, args in calls]})
    results = []
    for item in items:
        if "error" in item:
            results.append(ToolError(item["error"]))
        else:
            results.append(item["value"])
    return results


def parallel(calls):
    calls = list(calls)
    for call in calls:
        if not (isinstance(call, (tuple, list)) and len(call) == 2
                and isinstance(call[0], str) and isinstance(call[1], dict)):
            raise TypeError("parallel() takes (tool_name, kwargs) pairs, such as parallel([('name', {'key': value})])")
    if len(calls) > 128:
        raise ValueError(f"parallel() got {len(calls)} calls, but a script may make 128 tool calls; none of these ran")
    return _call_batch(calls, True)


_builtin_print = print


def capture(*args, sep=" ", end="\n", file=None, flush=False):
    if file is not None:
        return _builtin_print(*args, sep=sep, end=end, file=file, flush=flush)
    sep = " " if sep is None else sep
    end = "\n" if end is None else end
    _print(sep.join(str(arg) for arg in args) + end)


_import = __import__
_io = _import("_io")
# Pure computation modules: native in the VM or frozen into the worker.
_MODULES = ("bisect", "calendar", "collections", "copy", "datetime", "functools", "heapq", "html", "itertools",
            "math", "operator", "re", "string", "textwrap", "typing")


def import_data(name, globals=None, locals=None, fromlist=(), level=0):
    if level == 0 and name in _FACADES:
        return _FACADES[name]
    if level == 0 and name.partition(".")[0] in _MODULES:
        return _import(name, None, None, fromlist, 0)
    raise ImportError("Code Mode can import only " + ", ".join(sorted([*_MODULES, *_FACADES]))
                      + "; network and processes are unavailable")


class JsonModule:
    @property
    def JSONDecodeError(self):
        return _import("json").JSONDecodeError

    @staticmethod
    def loads(s, **options):
        if not options and isinstance(s, str):
            value = _loads(s)
            # None is also what the text "null" decodes to.
            if value is not None:
                return value
        return _import("json").loads(s, **options)

    @staticmethod
    def dumps(obj, **options):
        # Keep compact UTF-8 output for existing scripts that pass no options.
        if not options:
            return _dumps(obj)
        return _import("json").dumps(obj, **options)

    def load(self, fp, **options):
        return self.loads(fp.read(), **options)

    def dump(self, obj, fp, **options):
        fp.write(self.dumps(obj, **options))


def _file_tool(name, args, for_append=False):
    """Call a file tool; its refusals and failures become the errors open() raises."""
    item = _call_batch([(name, args)], False, for_append)[0]
    if not isinstance(item, ToolError):
        return item
    if "not found:" in item.message:
        raise FileNotFoundError(item.message) from None
    if item.code in ("scope_denied", "approval_denied", "approval_required", "external_user"):
        raise PermissionError(item.message) from None
    raise OSError(item.message) from None


def _read_file(path, exact, for_append=False):
    """The file's text, or its bytes if `exact`.

    Append saves what it read again, so it needs every byte as well.
    """
    def read(start, limit=0):
        return _file_tool("read_file", {"path": path, "start_line": start, "limit": limit}, for_append)

    pages, start, first = [], 1, None
    while start:
        try:
            page = read(start)
        except FileNotFoundError:
            if for_append and first is None:
                return b"" if exact else ""
            raise
        first = first or page
        text = page["content"]
        if page.get("sha256") != first.get("sha256"):
            raise OSError(f"{path} changed while it was being read")
        if page["encoding"] == "base64":
            if not exact:
                raise ValueError(f"{path} is not text; open it with mode 'rb'")
            if page.get("truncated"):
                raise OSError(f"{path} is too large to read as binary here; use the shell tool")
            return _b64decode(text)
        # The first page is a byte prefix. Even with a cursor it can end
        # mid-line, e.g. after an empty first line and a very long second.
        if page.get("truncated") and (
            (page is first and not text.endswith("\n"))
            or (page is not first and page.get("start_line") == page.get("end_line"))
        ):
            line_no = page.get("end_line") or start
            line = read(line_no, 1)
            if line.get("truncated"):
                raise OSError(f"{path}: line {line_no} is too long to read here; use the shell tool")
            text = text[:text.rfind("\n") + 1] + line["content"]
        start = page.get("next_start_line")
        pages.append(text)
    text = pages[0]
    if len(pages) > 1:
        # Only the first page retains line endings. Later pages join lines
        # with LF and omit the final terminator.
        newline = "\r\n" if text.endswith("\r\n") else "\n"
        text = text.removesuffix(newline) + newline + "\n".join(pages[1:]).replace("\n", newline)
    data = text.encode()
    if first.get("truncated") and len(data) != first["size"]:
        newline = "\r\n" if first["size"] - len(data) == 2 else "\n"
        text += newline
        data += newline.encode()
    if not exact and not for_append:
        # Mixed line endings and other encodings do not matter to a text read.
        return text
    if (first["encoding"] != "utf8" or len(data) != first["size"]
            or (first.get("sha256") and _sha256(data) != first["sha256"])):
        raise OSError(f"{path}: its exact content is unavailable here, because it is not UTF-8 "
                      "or mixes line endings; use the shell tool")
    return data if exact else text


_unsaved = []


class _Output:
    """Saves the whole file with write_file when it is closed."""

    def write(self, data):
        if self._append:
            self.seek(0, 2)
        return super().write(data)

    def writelines(self, lines):
        if self._append:
            self.seek(0, 2)
        return super().writelines(lines)

    def close(self):
        if not self.closed:
            content = self.getvalue()
            super().close()
            args = {"path": self.name, "content": content, "encoding": self._encoding}
            if isinstance(content, bytes):
                args.update(content=_b64encode(content), encoding="base64")
            _file_tool("write_file", args)

    def __del__(self):
        # `open(path, "w").write(text)` closes the file here, where an error cannot be raised.
        try:
            self.close()
        except Exception as error:
            _unsaved.append(error)


class _TextOutput(_Output, _io.StringIO):
    pass


class _BytesOutput(_Output, _io.BytesIO):
    pass


def open_file(file, mode="r", buffering=-1, encoding=None, errors=None, newline=None):
    """Python's open() over read_file, which detects the encoding, and write_file."""
    kind, path = mode.replace("t", ""), str(file)
    if kind in ("r", "rb"):
        data = _read_file(path, kind == "rb")
        if kind == "r" and newline is None:
            data = data.replace("\r\n", "\n").replace("\r", "\n")
        return _io.BytesIO(data) if kind == "rb" else _io.StringIO(data)
    if kind not in ("w", "wb", "a", "ab"):
        raise ValueError(f"open() here supports the modes r, rb, w, wb, a and ab, not {mode!r}")
    binary = kind[-1] == "b"
    data = b"" if binary else ""
    if kind[0] == "a":
        data = _read_file(path, binary, for_append=True)
        # The whole file is saved in one encoding, and what it has is UTF-8.
        if not binary and not data.isascii() and (encoding or "utf8").lower().replace("-", "") != "utf8":
            raise ValueError(f"{path} is UTF-8 text; append to it without encoding={encoding!r}")
    stream = _BytesOutput() if binary else _TextOutput()
    stream.name, stream._encoding = path, encoding or "utf8"
    stream._append = kind[0] == "a"
    stream.write(data)
    return stream


class Path(str):
    """The parts of pathlib.Path that need no directory access."""

    def __new__(cls, *parts):
        path = ""
        for part in map(str, parts):
            path = part if part.startswith("/") or not path else path.rstrip("/") + "/" + part
        return super().__new__(cls, path)

    def __truediv__(self, other):
        return Path(self, other)

    @property
    def name(self):
        return self.rstrip("/").rpartition("/")[2]

    @property
    def suffix(self):
        stem, dot, suffix = self.name.rpartition(".")
        return dot + suffix if stem and suffix else ""

    @property
    def stem(self):
        return self.name.removesuffix(self.suffix)

    @property
    def parent(self):
        head, slash, _ = self.rstrip("/").rpartition("/")
        return Path(head or slash or ".")

    def open(self, mode="r", **options):
        return open_file(self, mode, **options)

    def read_text(self, encoding=None, errors=None):
        return open_file(self).read()

    def read_bytes(self):
        return open_file(self, "rb").read()

    def write_text(self, data, encoding=None, errors=None, newline=None):
        with open_file(self, "w", encoding=encoding) as stream:
            return stream.write(data)

    def write_bytes(self, data):
        with open_file(self, "wb") as stream:
            return stream.write(data)


class PathModule:
    Path = Path


_FACADES = {"json": JsonModule(), "pathlib": PathModule()}


def plain(value, lenient=False):
    """Return parallel() errors, dates and iterables as JSON data; JSON keys are strings.

    A script's result is lenient: its tools already ran, so a value JSON cannot
    hold comes back as text instead of failing the script.
    """
    if value is None or isinstance(value, (str, bool, float)):
        return value
    if isinstance(value, int):
        return str(value) if lenient and not -(1 << 63) <= value < 1 << 64 else value
    if isinstance(value, ToolError):
        return {"error": {"code": value.code, "message": value.message, "data": plain(value.data, lenient)}}
    if isinstance(value, dict):
        return {key if isinstance(key, str) else str(key): plain(item, lenient) for key, item in value.items()}
    if type(value).__module__ in ("datetime", "_pydatetime") and hasattr(type(value), "isoformat"):
        return value.isoformat()
    if hasattr(type(value), "__iter__") and not isinstance(value, (bytes, bytearray)):
        return [plain(item, lenient) for item in value]
    if not lenient:
        return value
    return value.decode("utf-8", "backslashreplace") if isinstance(value, (bytes, bytearray)) else repr(value)


def evaluate(request):
    try:
        return _evaluate(request)
    except ToolError as error:
        line, trace = None, error.__traceback__
        while trace is not None:
            if trace.tb_frame.f_code.co_filename in ("<code_exec>", "<saved>"):
                line = trace.tb_lineno
            trace = trace.tb_next
        return {"tool_error": {"code": error.code, "message": error.message, "data": error.data, "line": line}}


def _evaluate(request):
    if request["op"] == "inspect":
        return inspect_source(request["source"])
    safe = dict(__builtins__ if isinstance(__builtins__, dict) else vars(__builtins__))
    for name in ("input", "breakpoint", "help"):
        safe.pop(name, None)
    safe.update({"__import__": import_data, "print": capture, "open": open_file})
    scope = {"__builtins__": safe, "__name__": "__main__", "tools": Tools(), "parallel": parallel, "ToolError": ToolError}
    source = request["source"]
    if request["op"] == "invoke":
        if inspect_source(source)["name"] != request["name"]:
            raise ValueError("saved function name does not match its declaration")
        exec(compile(source, "<saved>", "exec"), scope)
        value = scope[request["name"][8:]](**request["args"])
    else:
        body = compile(source, "<code_exec>", "exec", PYCF_ONLY_AST).body
        if body and type(body[-1]).__name__ == "Expr":
            # A final expression is the result, as in a notebook cell.
            result = compile("def _cell():\n    return 0", "<code_exec>", "exec", PYCF_ONLY_AST).body[0].body[0]
            result.value = body[-1].value
            for field in ("lineno", "col_offset", "end_lineno", "end_col_offset"):
                if hasattr(body[-1], field):
                    setattr(result, field, getattr(body[-1], field))
            body[-1] = result
        wrapped = compile("def _cell(): pass", "<code_exec>", "exec", PYCF_ONLY_AST)
        if body:
            wrapped.body[0].body = body
        exec(compile(wrapped, "<code_exec>", "exec"), scope)
        value = scope["_cell"]()
    # Generators run here, so their tools and files are done as well.
    value = plain(value, True)
    if _unsaved:
        raise _unsaved[0]
    return {"value": value}
