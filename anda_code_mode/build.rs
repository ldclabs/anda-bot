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
        ("_collections_abc", "_collections_abc.py", false),
        ("_pydatetime", "_pydatetime.py", false),
        ("_strptime", "_strptime.py", false),
        ("_weakrefset", "_weakrefset.py", false),
        ("abc", "abc.py", false),
        ("bisect", "bisect.py", false),
        ("calendar", "calendar.py", false),
        ("collections", "collections/__init__.py", true),
        ("copy", "copy.py", false),
        ("difflib", "difflib.py", false),
        ("enum", "enum.py", false),
        ("fnmatch", "fnmatch.py", false),
        ("functools", "functools.py", false),
        ("heapq", "heapq.py", false),
        ("html", "html/__init__.py", true),
        ("html.entities", "html/entities.py", false),
        ("ipaddress", "ipaddress.py", false),
        ("json", "json/__init__.py", true),
        ("json.decoder", "json/decoder.py", false),
        ("json.encoder", "json/encoder.py", false),
        ("json.scanner", "json/scanner.py", false),
        ("keyword", "keyword.py", false),
        ("operator", "operator.py", false),
        ("re", "re/__init__.py", true),
        ("re._casefix", "re/_casefix.py", false),
        ("re._compiler", "re/_compiler.py", false),
        ("re._constants", "re/_constants.py", false),
        ("re._parser", "re/_parser.py", false),
        ("reprlib", "reprlib.py", false),
        ("string", "string/__init__.py", true),
        ("textwrap", "textwrap.py", false),
        ("types", "types.py", false),
        ("typing", "typing.py", false),
        ("urllib", "urllib/__init__.py", true),
        ("urllib.parse", "urllib/parse.py", false),
        ("weakref", "weakref.py", false),
    ];

    const STUB_MODULES: &[(&str, &str, bool)] = &[
        ("collections.abc", "from _collections_abc import *\n", false),
        (
            "datetime",
            "try:\n    from _datetime import *\nexcept ImportError:\n    from _pydatetime import *\n__all__ = ('date', 'datetime', 'time', 'timedelta', 'timezone', 'tzinfo', 'MINYEAR', 'MAXYEAR', 'UTC')\n",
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
            "LC_TIME = 2\ndef getlocale(category=LC_TIME):\n    return None, None\ndef setlocale(category, locale=None):\n    return 'C'\n",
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
