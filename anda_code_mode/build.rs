fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/code_mode/guest.py");
    println!("cargo:rerun-if-changed=src/code_mode/csv_mod.py");
    println!("cargo:rerun-if-changed=src/code_mode/statistics_mod.py");

    #[cfg(feature = "python")]
    python_frozen::build();
}

#[cfg(feature = "python")]
mod python_frozen {
    use rustpython_compiler::{CompileOpts, Mode, compile};
    use rustpython_compiler_core::frozen::{FrozenCodeObject, FrozenLib, FrozenModule};
    use std::{env, fs, path::Path};

    const UPSTREAM_MODULES: &[(&str, &str, bool)] = &[
        ("__future__", "__future__.py", false),
        ("_collections_abc", "_collections_abc.py", false),
        ("_pydatetime", "_pydatetime.py", false),
        ("_pydecimal", "_pydecimal.py", false),
        ("_strptime", "_strptime.py", false),
        ("_weakrefset", "_weakrefset.py", false),
        ("abc", "abc.py", false),
        ("bisect", "bisect.py", false),
        ("calendar", "calendar.py", false),
        ("collections", "collections/__init__.py", true),
        ("copy", "copy.py", false),
        ("decimal", "decimal.py", false),
        ("difflib", "difflib.py", false),
        ("enum", "enum.py", false),
        ("fnmatch", "fnmatch.py", false),
        ("fractions", "fractions.py", false),
        ("functools", "functools.py", false),
        ("heapq", "heapq.py", false),
        ("hmac", "hmac.py", false),
        ("html", "html/__init__.py", true),
        ("html.entities", "html/entities.py", false),
        ("ipaddress", "ipaddress.py", false),
        ("json", "json/__init__.py", true),
        ("json.decoder", "json/decoder.py", false),
        ("json.encoder", "json/encoder.py", false),
        ("json.scanner", "json/scanner.py", false),
        ("keyword", "keyword.py", false),
        ("numbers", "numbers.py", false),
        ("operator", "operator.py", false),
        ("re", "re/__init__.py", true),
        ("re._casefix", "re/_casefix.py", false),
        ("re._compiler", "re/_compiler.py", false),
        ("re._constants", "re/_constants.py", false),
        ("re._parser", "re/_parser.py", false),
        ("reprlib", "reprlib.py", false),
        ("string", "string/__init__.py", true),
        ("textwrap", "textwrap.py", false),
        ("tomllib", "tomllib/__init__.py", true),
        ("tomllib._parser", "tomllib/_parser.py", false),
        ("tomllib._re", "tomllib/_re.py", false),
        ("tomllib._types", "tomllib/_types.py", false),
        ("types", "types.py", false),
        ("typing", "typing.py", false),
        ("urllib", "urllib/__init__.py", true),
        ("urllib.parse", "urllib/parse.py", false),
        ("weakref", "weakref.py", false),
    ];

    const STUB_MODULES: &[(&str, &str, bool)] = &[
        ("collections.abc", "from _collections_abc import *\n", false),
        (
            "contextvars",
            r#"class Token:
    MISSING = object()
    def __init__(self, var, old_value):
        self.var = var
        self.old_value = old_value
class ContextVar:
    _MISSING = object()
    def __init__(self, name, *, default=_MISSING):
        self.name = name
        self._default = default
        self._value = default
    def get(self, default=_MISSING):
        if self._value is not self._MISSING:
            return self._value
        if default is not self._MISSING:
            return default
        raise LookupError(self.name)
    def set(self, value):
        tok = Token(self, self._value)
        self._value = value
        return tok
    def reset(self, token):
        if token.var is not self:
            raise ValueError("Token was created by a different ContextVar")
        self._value = token.old_value
class Context(dict):
    def copy(self):
        return Context(self)
    def run(self, callable, *args, **kwargs):
        return callable(*args, **kwargs)
def copy_context():
    return Context()
"#,
            false,
        ),
        (
            "datetime",
            "try:\n    from _datetime import *\nexcept ImportError:\n    from _pydatetime import *\n__all__ = ('date', 'datetime', 'time', 'timedelta', 'timezone', 'tzinfo', 'MINYEAR', 'MAXYEAR', 'UTC')\n",
            false,
        ),
        (
            "zoneinfo",
            r#"import _zoneinfo
from datetime import timedelta, tzinfo

class ZoneInfoNotFoundError(KeyError):
    pass

def available_timezones():
    return set(_zoneinfo.available())

class ZoneInfo(tzinfo):
    __slots__ = ("key",)
    def __init__(self, key):
        if not isinstance(key, str):
            raise TypeError("ZoneInfo key must be a str")
        try:
            _zoneinfo.validate(key)
        except KeyError as err:
            raise ZoneInfoNotFoundError(key) from err
        self.key = key
    def __repr__(self):
        return f"zoneinfo.ZoneInfo(key={self.key!r})"
    def __str__(self):
        return self.key
    def __eq__(self, other):
        if isinstance(other, ZoneInfo):
            return self.key == other.key
        return NotImplemented
    def __hash__(self):
        return hash(self.key)
    def utcoffset(self, dt):
        if dt is None:
            return None
        off, _, _ = _zoneinfo.civil_info(self.key, dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, dt.fold)
        return timedelta(seconds=off)
    def dst(self, dt):
        if dt is None:
            return None
        _, dst_s, _ = _zoneinfo.civil_info(self.key, dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, dt.fold)
        return timedelta(seconds=dst_s)
    def tzname(self, dt):
        if dt is None:
            return None
        _, _, abbr = _zoneinfo.civil_info(self.key, dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, dt.fold)
        return abbr
    def fromutc(self, dt):
        if dt.tzinfo is not self:
            raise ValueError("fromutc: dt.tzinfo is not self")
        y, m, d, hh, mm, ss, fold = _zoneinfo.from_utc(self.key, dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second)
        return dt.replace(year=y, month=m, day=d, hour=hh, minute=mm, second=ss, fold=fold)

__all__ = ("ZoneInfo", "ZoneInfoNotFoundError", "available_timezones")
"#,
            false,
        ),
        (
            "posixpath",
            "def normcase(s):\n    return s\ndef dirname(name):\n    return name.rpartition('/')[0]\n",
            false,
        ),
        ("os", "import posixpath as path\n", false),
        (
            "locale",
            "LC_TIME = 2\ndef getlocale(category=LC_TIME):\n    return None, None\ndef setlocale(category, locale=None):\n    return 'C'\ndef localeconv():\n    return {'decimal_point': '.', 'thousands_sep': '', 'grouping': []}\n",
            false,
        ),
        (
            "warnings",
            "def warn(*args, **kwargs):\n    pass\ndef _deprecated(*args, **kwargs):\n    pass\n",
            false,
        ),
    ];

    fn compile_module(source: &str, origin: &str) -> FrozenCodeObject<Vec<u8>> {
        let stripped = source.strip_prefix('\u{feff}').unwrap_or(source);
        let code = compile(stripped, Mode::Exec, origin, CompileOpts::default())
            .unwrap_or_else(|err| panic!("failed to compile frozen Python module {origin}: {err}"));
        FrozenCodeObject::encode(&code)
    }

    pub fn build() {
        let out_dir = env::var_os("OUT_DIR").expect("OUT_DIR");
        let out_dir = Path::new(&out_dir);
        let lib_root = Path::new(rustpython_pylib::LIB_PATH);

        let mut modules: Vec<(String, FrozenModule<Vec<u8>>)> =
            Vec::with_capacity(UPSTREAM_MODULES.len() + STUB_MODULES.len() + 2);

        for &(name, rel_path, package) in UPSTREAM_MODULES {
            let path = lib_root.join(rel_path);
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
            modules.push((
                name.to_owned(),
                FrozenModule {
                    code: compile_module(&source, name),
                    package,
                },
            ));
        }

        for &(name, source, package) in STUB_MODULES {
            modules.push((
                name.to_owned(),
                FrozenModule {
                    code: compile_module(source, name),
                    package,
                },
            ));
        }

        for (name, rel_file) in [
            ("csv", "src/code_mode/csv_mod.py"),
            ("statistics", "src/code_mode/statistics_mod.py"),
        ] {
            let source = fs::read_to_string(rel_file)
                .unwrap_or_else(|err| panic!("failed to read {rel_file}: {err}"));
            modules.push((
                name.to_owned(),
                FrozenModule {
                    code: compile_module(&source, name),
                    package: false,
                },
            ));
        }

        let encoded_lib = FrozenLib::encode(modules.iter().map(|(name, m)| {
            (
                name.as_str(),
                FrozenModule {
                    code: FrozenCodeObject {
                        bytes: m.code.bytes.as_slice(),
                    },
                    package: m.package,
                },
            )
        }));
        fs::write(out_dir.join("pylib.frozen"), &encoded_lib.bytes).expect("write pylib.frozen");

        let guest_src =
            fs::read_to_string("src/code_mode/guest.py").expect("read src/code_mode/guest.py");
        let guest_frozen = compile_module(&guest_src, "<anda>");
        fs::write(out_dir.join("guest.frozen"), &guest_frozen.bytes).expect("write guest.frozen");
    }
}
