"""Host-supplied bootstrap for one isolated RustPython worker."""

PYCF_ONLY_AST = 1024
_DEFAULT_MAX_CALLS = 128
_DEFAULT_OUTPUT_LIMIT = 32 * 1024
_active_max_calls = _DEFAULT_MAX_CALLS
_compiled_scripts = {}
_unsaved_stack = []
_open_outputs_stack = []


# The host supplies only a private IPC function and bounded JSON/crypto helpers.
# Native permissions and run accounting live outside the interpreter.
class ToolError(Exception):
    def __init__(self, error):
        super().__init__(error["message"])
        self.code = error["code"]
        self.message = error["message"]
        self.data = error.get("data")


def _is_typing_target(node, target_name):
    kind = type(node).__name__
    if kind == "Name" and node.id == target_name:
        return True
    return (
        kind == "Attribute"
        and node.attr == target_name
        and type(node.value).__name__ == "Name"
        and node.value.id == "typing"
    )


def _literal_enum_schema(slice_node, lineno):
    elts = slice_node.elts if type(slice_node).__name__ == "Tuple" else [slice_node]
    if not elts:
        raise ValueError(f"Literal must name at least one value at line {lineno}")
    values = []
    kind = None
    for elt in elts:
        if type(elt).__name__ == "Constant" and type(elt.value) in (str, int):
            val = elt.value
        elif (
            type(elt).__name__ == "UnaryOp"
            and type(elt.op).__name__ in ("USub", "UAdd")
            and type(elt.operand).__name__ == "Constant"
            and type(elt.operand.value) is int
        ):
            val = -elt.operand.value if type(elt.op).__name__ == "USub" else elt.operand.value
        else:
            raise ValueError(f"Literal supports only str or int values at line {lineno}")
        item_kind = "string" if type(val) is str else "integer"
        if kind is None:
            kind = item_kind
        elif kind != item_kind:
            raise ValueError(f"Literal values must share one type at line {lineno}")
        if val not in values:
            values.append(val)
    return {"type": kind, "enum": values}


def _make_nullable(schema):
    if isinstance(schema["type"], str):
        schema["type"] = [schema["type"], "null"]
        if "enum" in schema and None not in schema["enum"]:
            schema["enum"] = [*schema["enum"], None]
        return schema
    raise ValueError("nested Optional / None union is not supported")


def type_schema(node):
    kind = type(node).__name__
    if kind == "Name" and node.id in ("str", "int", "float", "bool"):
        return {"type": {"str": "string", "int": "integer", "float": "number", "bool": "boolean"}[node.id]}
    if kind == "Subscript":
        if getattr(node.value, "id", None) == "list" or _is_typing_target(node.value, "List"):
            return {"type": "array", "items": type_schema(node.slice)}
        if _is_typing_target(node.value, "Optional"):
            return _make_nullable(type_schema(node.slice))
        if _is_typing_target(node.value, "Literal"):
            return _literal_enum_schema(node.slice, getattr(node, "lineno", 1))
    if kind == "BinOp" and type(node.op).__name__ == "BitOr":
        for value, none in ((node.left, node.right), (node.right, node.left)):
            if type(none).__name__ == "Constant" and none.value is None:
                return _make_nullable(type_schema(value))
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
    if "enum" in schema and not any(type(v) is type(value) and v == value for v in schema["enum"]):
        raise ValueError("default is not one of the Literal values at line " + str(node.lineno))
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
    defaults = [None] * (len(args.args) - len(args.defaults)) + list(args.defaults) + list(args.kw_defaults)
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
    if kind == "Subscript":
        if getattr(node.value, "id", None) == "dict" or _is_typing_target(node.value, "Dict"):
            elts = getattr(node.slice, "elts", None)
            if type(node.slice).__name__ == "Tuple" and len(elts) == 2 and type(elts[0]).__name__ == "Name" and elts[0].id == "str":
                return "dict[str, " + return_type(elts[1]) + "]"
        if getattr(node.value, "id", None) == "list" or _is_typing_target(node.value, "List"):
            return "list[" + return_type(node.slice) + "]"
        if _is_typing_target(node.value, "Optional"):
            inner = return_type(node.slice)
            if inner != "None" and not inner.endswith(" | None"):
                return inner + " | None"
    if kind == "BinOp" and type(node.op).__name__ == "BitOr":
        for value, none in ((node.left, node.right), (node.right, node.left)):
            if type(none).__name__ == "Constant" and none.value is None:
                inner = return_type(value)
                if inner != "None" and not inner.endswith(" | None"):
                    return inner + " | None"
    return py_type(type_schema(node))


def py_type(schema):
    if "enum" in schema:
        non_null = [repr(v) for v in schema["enum"] if v is not None]
        lit = "Literal[" + ", ".join(non_null) + "]"
        if isinstance(schema["type"], list) and "null" in schema["type"]:
            return lit + " | None"
        return lit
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


def _call_batch(calls, batch, for_append=False, open_read=False):
    msg = {"op": "calls", "batch": batch, "for_append": for_append, "calls": calls}
    if open_read:
        msg["open_read"] = True
    items = _exchange(msg)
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
    limit = _active_max_calls
    if len(calls) > limit:
        raise ValueError(f"parallel() got {len(calls)} calls, but a script may make {limit} tool calls; none of these ran")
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
_MODULES = (
    "bisect", "calendar", "collections", "copy", "csv", "datetime", "decimal",
    "difflib", "fnmatch", "fractions", "functools", "gzip", "hashlib", "heapq",
    "hmac", "html", "ipaddress", "itertools", "math", "operator", "random", "re",
    "statistics", "string", "textwrap", "tomllib", "typing", "unicodedata",
    "uuid", "zlib", "zoneinfo",
)
_ADVERTISED_IMPORTS = sorted([
    *_MODULES, "base64", "io", "json", "pathlib", "urllib.parse"
])


def import_data(name, globals=None, locals=None, fromlist=(), level=0):
    if level == 0:
        if name in _FACADES:
            return _FACADES[name]
        if name == "urllib.parse":
            return _import("urllib.parse", None, None, fromlist, 0)
        if name == "urllib" and fromlist and all(item == "parse" for item in fromlist):
            return _import("urllib", None, None, fromlist, 0)
        if name.partition(".")[0] in _MODULES:
            return _import(name, None, None, fromlist, 0)
    raise ImportError("Code Mode can import only " + ", ".join(_ADVERTISED_IMPORTS)
                      + "; network and processes are unavailable")


class JsonModule:
    @property
    def JSONDecodeError(self):
        return _import("json").JSONDecodeError

    @staticmethod
    def loads(s, **options):
        if not options and isinstance(s, str):
            fast = _loads(s)
            if fast is not None:
                return fast[0]
        return _import("json").loads(s, **options)

    @staticmethod
    def dumps(obj, **options):
        # Keep compact UTF-8 output for scripts that pass no options, while
        # delegating non-finite floats, bigints, non-str keys and custom types.
        if not options:
            fast = _dumps(obj)
            if fast is not None:
                return fast
            return _import("json").dumps(obj, separators=(",", ":"), ensure_ascii=False)
        return _import("json").dumps(obj, **options)

    def load(self, fp, **options):
        return self.loads(fp.read(), **options)

    def dump(self, obj, fp, **options):
        fp.write(self.dumps(obj, **options))


def _as_bytes(data, label="argument"):
    if isinstance(data, (bytes, bytearray)):
        return bytes(data)
    if isinstance(data, memoryview):
        return data.tobytes()
    raise TypeError(f"a bytes-like object is required for {label}, not {type(data).__name__!r}")


class Base64Module:
    @staticmethod
    def b64encode(s, altchars=None):
        raw = _as_bytes(s)
        out = _b64encode(raw, False).encode("ascii")
        if altchars is not None:
            alt = _as_bytes(altchars, "altchars")
            if len(alt) != 2:
                raise ValueError("altchars must be a bytes-like object of length 2")
            out = out.translate(bytes.maketrans(b"+/", alt))
        return out

    @staticmethod
    def b64decode(s, altchars=None, validate=False):
        text = s if isinstance(s, str) else _as_bytes(s).decode("ascii")
        alt = None
        if altchars is not None:
            alt = _as_bytes(altchars, "altchars").decode("ascii")
            if len(alt) != 2:
                raise ValueError("altchars must be length 2")
        return _b64decode(text, False, bool(validate), alt)

    @staticmethod
    def standard_b64encode(s):
        return _b64encode(_as_bytes(s), False).encode("ascii")

    @staticmethod
    def standard_b64decode(s):
        return Base64Module.b64decode(s)

    @staticmethod
    def urlsafe_b64encode(s):
        return _b64encode(_as_bytes(s), True).encode("ascii")

    @staticmethod
    def urlsafe_b64decode(s):
        text = s if isinstance(s, str) else _as_bytes(s).decode("ascii")
        return _b64decode(text, True, False, None)


def _raise_file_tool_error(item):
    if "not found:" in item.message.lower():
        raise FileNotFoundError(item.message) from None
    if item.code in ("scope_denied", "approval_denied", "approval_required", "external_user"):
        raise PermissionError(item.message) from None
    raise OSError(item.message) from None


def _file_tool(name, args, for_append=False, open_read=False):
    """Call a file tool; its refusals and failures become the errors open() raises."""
    item = _call_batch([(name, args)], False, for_append, open_read)[0]
    if not isinstance(item, ToolError):
        return item
    _raise_file_tool_error(item)


def _decode_direct_page(path, page, exact, for_append=False):
    if "raw_utf8" in page:
        raw_text = page["raw_utf8"]
        return raw_text.encode("utf-8") if exact else raw_text
    if "raw_b64" in page:
        enc = page.get("encoding", "base64")
        if exact:
            return _b64decode(page["raw_b64"], False)
        if enc == "base64":
            raise ValueError(f"{path} is not text; open it with mode 'rb'")
        if for_append:
            raise OSError(f"{path}: its exact content is unavailable here, because it is not UTF-8; use the shell tool")
        return page["text"]
    return None


def _read_file(path, exact, for_append=False):
    """The file's text, or its bytes if `exact`."""
    def read(start, limit=0, bulk=False):
        return _file_tool("read_file", {"path": path, "start_line": start, "limit": limit}, for_append, bulk)

    pages, start, first = [], 1, None
    while start:
        try:
            page = read(start, 0, first is None)
        except FileNotFoundError:
            if for_append and first is None:
                return b"" if exact else ""
            raise
        direct = _decode_direct_page(path, page, exact, for_append)
        if direct is not None:
            return direct

        first = first or page
        text = page["content"]
        if page.get("sha256") != first.get("sha256"):
            raise OSError(f"{path} changed while it was being read")
        if page["encoding"] == "base64":
            if not exact:
                raise ValueError(f"{path} is not text; open it with mode 'rb'")
            if page.get("truncated"):
                raise OSError(f"{path} is too large to read as binary here; use the shell tool")
            return _b64decode(text, False)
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
        newline = "\r\n" if text.endswith("\r\n") else "\n"
        text = text.removesuffix(newline) + newline + "\n".join(pages[1:]).replace("\n", newline)
    data = text.encode()
    if first.get("truncated") and len(data) != first["size"]:
        newline = "\r\n" if first["size"] - len(data) == 2 else "\n"
        text += newline
        data += newline.encode()
    if not exact and not for_append:
        return text
    if (first["encoding"] != "utf8" or len(data) != first["size"]
            or (first.get("sha256") and _sha256(data) != first["sha256"])):
        raise OSError(f"{path}: its exact content is unavailable here, because it is not UTF-8 "
                      "or mixes line endings; use the shell tool")
    return data if exact else text


def read_files(paths, binary=False):
    """Read multiple files concurrently in one IPC batch (up to the open() size limit)."""
    path_list = [str(p) for p in paths]
    if not path_list:
        return {}
    limit = _active_max_calls
    if len(path_list) > limit:
        raise ValueError(f"read_files() got {len(path_list)} paths, exceeding the {limit}-call limit")
    calls = [("read_file", {"path": p, "start_line": 1, "limit": 0}) for p in path_list]
    items = _call_batch(calls, True, False, True)
    result = {}
    for path, item in zip(path_list, items):
        if isinstance(item, ToolError):
            _raise_file_tool_error(item)
        direct = _decode_direct_page(path, item, binary, False)
        if direct is not None:
            result[path] = direct if binary else direct.replace("\r\n", "\n").replace("\r", "\n")
        else:
            # Host did not implement single-frame `read_file_for_open`; fall back cleanly.
            result[path] = _read_file(path, binary, False)
            if not binary:
                result[path] = result[path].replace("\r\n", "\n").replace("\r", "\n")
    return result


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
                args.update(content=_b64encode(content, False), encoding="base64")
            _file_tool("write_file", args)

    def __del__(self):
        try:
            self.close()
        except Exception as error:
            if _unsaved_stack:
                _unsaved_stack[-1].append(error)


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
        return _io.BytesIO(data) if kind == "rb" else _io.StringIO(data, newline=newline)
    if kind not in ("w", "wb", "a", "ab"):
        raise ValueError(f"open() here supports the modes r, rb, w, wb, a and ab, not {mode!r}")
    binary = kind[-1] == "b"
    data = b"" if binary else ""
    if kind[0] == "a":
        data = _read_file(path, binary, for_append=True)
        if not binary and not data.isascii() and (encoding or "utf8").lower().replace("-", "") != "utf8":
            raise ValueError(f"{path} is UTF-8 text; append to it without encoding={encoding!r}")
    stream = _BytesOutput() if binary else _TextOutput()
    stream.name, stream._encoding = path, encoding or "utf8"
    stream._append = kind[0] == "a"
    stream.write(data)
    if _open_outputs_stack:
        _open_outputs_stack[-1].append(stream)
    return stream


def _is_abs_part(part):
    return part.startswith("/") or (len(part) >= 2 and part[1] == ":" and part[0].isalpha() and (len(part) == 2 or part[2] == "/"))


class Path(str):
    """The parts of pathlib.Path that need no directory access."""

    def __new__(cls, *parts):
        path = ""
        for raw in map(str, parts):
            part = raw.replace("\\", "/")
            if not part:
                continue
            path = part if _is_abs_part(part) or not path else path.rstrip("/") + "/" + part
        return super().__new__(cls, path)

    def __fspath__(self):
        return str(self)

    def __truediv__(self, other):
        return Path(self, other)

    def joinpath(self, *other):
        return Path(self, *other)

    def as_posix(self):
        return str(self)

    def is_absolute(self):
        s = str(self)
        return s.startswith("/") or (len(s) >= 3 and s[1] == ":" and s[0].isalpha() and s[2] == "/")

    @property
    def parts(self):
        s = str(self)
        if not s:
            return ()
        if len(s) >= 2 and s[1] == ":" and s[0].isalpha():
            drive = s[:3] if s[2:3] == "/" else s[:2]
            rest = [p for p in s[len(drive):].split("/") if p]
            return (drive, *rest)
        if s.startswith("/"):
            return ("/", *[p for p in s[1:].split("/") if p])
        return tuple(p for p in s.split("/") if p)

    @property
    def name(self):
        s = self.rstrip("/")
        if len(s) == 2 and s[1] == ":" and s[0].isalpha():
            return ""
        return s.rpartition("/")[2]

    @property
    def suffix(self):
        stem, dot, suffix = self.name.rpartition(".")
        return dot + suffix if stem and suffix else ""

    @property
    def suffixes(self):
        name = self.name
        if name.endswith("."):
            return []
        name = name.lstrip(".")
        return ["." + s for s in name.split(".")[1:]]

    @property
    def stem(self):
        return self.name.removesuffix(self.suffix)

    @property
    def parent(self):
        s = self.rstrip("/")
        if not s and self.startswith("/"):
            return Path("/")
        if len(s) == 2 and s[1] == ":" and s[0].isalpha():
            return Path(s)
        head, slash, _ = s.rpartition("/")
        if head and len(head) == 2 and head[1] == ":" and head[0].isalpha():
            return Path(head + "/")
        return Path(head or slash or ".")

    @property
    def parents(self):
        result = []
        cur = self
        while True:
            nxt = cur.parent
            if str(nxt) == str(cur):
                break
            result.append(nxt)
            cur = nxt
        return tuple(result)

    def relative_to(self, *other):
        base = Path(*other)
        base_parts = base.parts
        self_parts = self.parts
        if len(self_parts) < len(base_parts) or self_parts[:len(base_parts)] != base_parts:
            raise ValueError(f"{str(self)!r} is not in the subpath of {str(base)!r}")
        rel = self_parts[len(base_parts):]
        return Path(*rel) if rel else Path(".")

    def with_name(self, name):
        if not self.name:
            raise ValueError(f"{self!r} has an empty name")
        clean = str(name).replace("\\", "/")
        if not clean or "/" in clean or clean in (".", ".."):
            raise ValueError(f"Invalid name {name!r}")
        parent = self.parent
        return Path(clean) if str(parent) == "." and "/" not in str(self) else parent / clean

    def with_suffix(self, suffix):
        s = str(suffix)
        if "/" in s or "\\" in s or (s and not s.startswith(".")) or s == ".":
            raise ValueError(f"Invalid suffix {suffix!r}")
        if not self.name:
            raise ValueError(f"{self!r} has an empty name")
        return self.with_name(self.stem + s)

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


class IoModule:
    StringIO = _io.StringIO
    BytesIO = _io.BytesIO
    IOBase = _io._IOBase
    RawIOBase = _io._RawIOBase
    BufferedIOBase = _io._BufferedIOBase
    TextIOBase = _io._TextIOBase
    DEFAULT_BUFFER_SIZE = _io.DEFAULT_BUFFER_SIZE
    open = staticmethod(open_file)


_FACADES = {
    "base64": Base64Module(),
    "io": IoModule(),
    "json": JsonModule(),
    "pathlib": PathModule(),
}

_SAFE_BUILTINS = dict(__builtins__ if isinstance(__builtins__, dict) else vars(__builtins__))
for _blocked in ("input", "breakpoint", "help"):
    _SAFE_BUILTINS.pop(_blocked, None)
_SAFE_BUILTINS.update({"__import__": import_data, "print": capture, "open": open_file})
_TOOLS = Tools()


def _warmup():
    # Pre-import only lightweight high-frequency modules so cold startup and
    # standby CPU overhead stay minimal (skip heavy `typing` / `_pydatetime`).
    for mod in ("re", "collections", "functools", "json"):
        _import(mod, None, None, (), 0)


def evaluate(request):
    global _active_max_calls
    prev_limit = _active_max_calls
    limits = request.get("limits")
    output_limit = _DEFAULT_OUTPUT_LIMIT
    if isinstance(limits, dict):
        if isinstance(limits.get("max_calls"), int):
            _active_max_calls = limits["max_calls"]
        if isinstance(limits.get("max_output_bytes"), int):
            output_limit = limits["max_output_bytes"]
    unsaved = []
    open_outputs = []
    _unsaved_stack.append(unsaved)
    _open_outputs_stack.append(open_outputs)
    try:
        return _evaluate(request, unsaved, open_outputs, output_limit)
    except ToolError as error:
        line, trace = None, error.__traceback__
        while trace is not None:
            if trace.tb_frame.f_code.co_filename in ("<code_exec>", "<saved>"):
                line = trace.tb_lineno
            trace = trace.tb_next
        return {"tool_error": {"code": error.code, "message": error.message, "data": error.data, "line": line}}
    finally:
        _open_outputs_stack.pop()
        _unsaved_stack.pop()
        _active_max_calls = prev_limit


def _evaluate(request, unsaved, open_outputs, output_limit):
    if request["op"] == "inspect":
        return inspect_source(request["source"])
    scope = {"__builtins__": dict(_SAFE_BUILTINS), "__name__": "__main__",
             "tools": _TOOLS, "parallel": parallel, "read_files": read_files,
             "ToolError": ToolError}
    source = request["source"]
    if request["op"] == "invoke":
        name = request["name"]
        fn_name = name[8:]
        revision = request.get("revision")
        cache_key = (name, revision) if revision else None
        code_obj = _compiled_scripts.get(cache_key) if cache_key else None
        if code_obj is None:
            if not revision and inspect_source(source)["name"] != name:
                raise ValueError("saved function name does not match its declaration")
            code_obj = compile(source, "<saved>", "exec")
            if cache_key is not None:
                _compiled_scripts[cache_key] = code_obj
        exec(code_obj, scope)
        fn = scope.get(fn_name)
        if not callable(fn):
            raise ValueError("saved function name does not match its declaration")
        value = fn(**request["args"])
    else:
        body = compile(source, "<code_exec>", "exec", PYCF_ONLY_AST).body
        if body and type(body[-1]).__name__ == "Expr":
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
    del scope
    # Generators run inside `_encode_result`, so their tools and files execute
    # before we flush any remaining unclosed output handles.
    encoded = _encode_result(value, output_limit)
    for handle in list(open_outputs):
        if not handle.closed:
            handle.close()
    if unsaved:
        raise unsaved[0]
    return {"encoded": encoded}
