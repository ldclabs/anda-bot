#![cfg(feature = "code-mode")]

#[cfg(windows)]
use anda_code_mode::windows_profile;

use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Worker {
    child: Child,
    #[cfg(windows)]
    _profile: windows_profile::Profile,
}

fn send(child: &mut Child, message: Value) {
    let bytes = serde_json::to_vec(&message).unwrap();
    let out = child.stdin.as_mut().unwrap();
    out.write_all(&[1]).unwrap();
    out.write_all(&(bytes.len() as u32).to_be_bytes()).unwrap();
    out.write_all(&bytes).unwrap();
    out.flush().unwrap();
}
fn read(child: &mut Child) -> Value {
    let stream = child.stdout.as_mut().unwrap();
    let mut header = [0u8; 5];
    stream
        .read_exact(&mut header)
        .expect("isolated worker returned a protocol frame");
    assert_eq!(header[0], 1);
    let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
    assert!(len <= 8 * 1024 * 1024);
    let mut data = vec![0; len];
    stream.read_exact(&mut data).unwrap();
    serde_json::from_slice(&data).unwrap()
}
fn start(request: Value) -> Worker {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anda"));
    command
        .arg("--internal-code-mode-worker")
        .env_clear()
        .env("MIMALLOC_DISALLOW_ARENA_ALLOC", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(windows)]
    let profile = {
        let profile = windows_profile::Profile::create().unwrap();
        profile.configure(&mut command);
        profile
    };
    let mut worker = Worker {
        child: command.spawn().unwrap(),
        #[cfg(windows)]
        _profile: profile,
    };
    send(&mut worker.child, request);
    worker
}
fn execute(request: Value) -> Value {
    let mut worker = start(request);
    let child = &mut worker.child;
    let result = read(child);
    assert!(child.wait().unwrap().success());
    result
}

#[test]
fn code_mode_worker_composes_paginated_calls_and_preserves_u64() {
    let mut worker = start(json!({"op":"exec","source":
        "cursor = None\ntotal = 0\nwhile True:\n    page = tools.page(cursor=cursor)\n    total += sum(page['result'])\n    cursor = page.get('next_cursor')\n    if cursor is None:\n        break\nprint(total)\nreturn total"}));
    let child = &mut worker.child;
    for (cursor, next, number) in [
        (Value::Null, json!("2"), 9_007_199_254_740_993u64),
        (json!("2"), json!("3"), 2),
        (json!("3"), Value::Null, 3),
    ] {
        let call = read(child);
        assert_eq!(call["calls"], json!([["page",{"cursor":cursor}]]));
        send(
            child,
            json!({"op":"results","items":[{"value":{"result":[number],"next_cursor":next}}]}),
        );
    }
    let result = read(child);
    assert_eq!(result["value"]["value"], 9_007_199_254_740_998u64);
    assert_eq!(result["value"]["stdout"], "9007199254740998\n");
    assert!(child.wait().unwrap().success());
}

#[test]
fn code_mode_worker_returns_parallel_errors_as_data() {
    let mut worker = start(json!({"op":"exec","source":
        "parallel([('page', {'cursor': None}), ('page', {'cursor': '2'})])"}));
    let child = &mut worker.child;
    let call = read(child);
    assert_eq!(call["batch"], true, "{call}");
    send(
        child,
        json!({"op":"results","items":[{"value":{"result":[1]}},{"error":{"code":"denied","message":"no"}}]}),
    );
    let result = read(child);
    assert_eq!(
        result["value"]["value"],
        json!([{"result":[1]},{"error":{"code":"denied","message":"no","data":null}}]),
        "{result}"
    );
    assert!(child.wait().unwrap().success());
}

#[test]
fn code_mode_worker_imports_re_math_and_datetime() {
    let result = execute(json!({"op":"exec","source":
        "import re, math, heapq\nfrom datetime import date, datetime, timedelta, timezone\nfrom collections import Counter, namedtuple\nfrom functools import lru_cache\nPoint = namedtuple('Point', 'x y')\n@lru_cache\ndef square(n):\n    return n * n\nstamp = datetime(2024, 3, 1, 10, 30, tzinfo=timezone.utc)\n{'ids': re.findall(r'#(\\d+)', 'fix #12 and #345'), 'swap': re.sub(r'(\\w+)@(\\w+)', r'\\2 at \\1', 'me@home', 1), 'pages': math.ceil(7 / 3), 'root': math.isqrt(17), 'dot': [math.sumprod([0.1] * 10, [1] * 10), math.sumprod([1e100, 1.0, -1e100], [1.0] * 3), math.sumprod([2, 0.5], [3, 4])], 'due': date(2024, 2, 28) + timedelta(days=2), 'stamp': stamp, 'label': stamp.strftime('%a %H:%M'), 'epoch': datetime.utcfromtimestamp(0), 'point': Point(1, 2)._asdict(), 'top': Counter('abracadabra').most_common(2), 'square': square(12), 'small': heapq.nsmallest(2, [5, 1, 4])}"}));
    // A positional re.sub() count and utcfromtimestamp() warn upstream; the
    // worker drops the warnings.
    assert_eq!(
        result["value"]["value"],
        json!({"ids":["12","345"],"swap":"home at me","pages":3,"root":4,"dot":[1.0,1.0,8.0],"due":"2024-03-01","stamp":"2024-03-01T10:30:00+00:00","label":"Fri 10:30","epoch":"1970-01-01T00:00:00","point":{"x":1,"y":2},"top":[["a",5],["b",2]],"square":144,"small":[1,4]}),
        "{result}"
    );
    // Dates passed to tools become ISO strings as well.
    let mut worker = start(json!({"op":"exec","source":
        "from datetime import date\nreturn tools.page(since=date(2024, 1, 2))"}));
    let child = &mut worker.child;
    assert_eq!(
        read(child)["calls"],
        json!([["page",{"since":"2024-01-02"}]])
    );
    send(
        child,
        json!({"op":"results","items":[{"value":{"ok":true}}]}),
    );
    assert_eq!(read(child)["value"]["value"], json!({"ok":true}));
    assert!(child.wait().unwrap().success());
}

#[test]
fn code_mode_worker_validates_declarations_and_defaults_without_running_the_function() {
    let source = "def count(n: int = 20, label: str | None = None) -> int:\n    \"\"\"Count entries.\"\"\"\n    return tools.count(n=n)";
    let declaration = execute(json!({"op":"inspect","source":source}));
    assert_eq!(
        declaration["value"]["name"], "script__count",
        "{declaration}"
    );
    assert_eq!(
        declaration["value"]["defaults"],
        json!({"n":20,"label":null})
    );
    assert_eq!(
        declaration["value"]["parameters"]["properties"]["label"]["type"],
        json!(["string", "null"])
    );
    for ret in ["None", "dict", "dict[str, int]", "list[dict] | None"] {
        let annotated = source.replace("-> int:", &format!("-> {ret}:"));
        assert_eq!(
            execute(json!({"op":"inspect","source":annotated}))["op"],
            "done",
            "expected return annotation {ret} to be accepted"
        );
    }
    for bad in ["import json\n", "@tools.decorator\n"] {
        assert_eq!(
            execute(json!({"op":"inspect","source":format!("{bad}{source}")}))["code"],
            "invalid_source"
        );
    }
    for bad in ["tools.count()", "[]", "'twenty'"] {
        assert_eq!(
            execute(json!({"op":"inspect","source":source.replace("= 20",&format!("= {bad}"))}))["code"],
            "invalid_source"
        );
    }
}

#[test]
fn code_mode_worker_limits_output_and_imports() {
    for source in [
        "import os",
        "import socket",
        "import ctypes",
        "import _ctypes",
        "import _io",
        "open('data.txt', 'r+')",
    ] {
        assert_eq!(
            execute(json!({"op":"exec","source":source}))["code"],
            "script_error"
        );
    }
    let result = execute(
        json!({"op":"exec","source":"import json\nprint('x' * 6000)\nreturn json.loads('[1,2]')"}),
    );
    assert_eq!(result["value"]["value"], json!([1, 2]), "{result}");
    assert_eq!(result["value"]["stdout"].as_str().unwrap().len(), 4096);
    assert_eq!(result["value"]["stdout_truncated"], true);
    // The pure modules built into the VM; a final expression is the result.
    let modules = execute(json!({"op":"exec","source":
        "from collections import Counter, defaultdict, deque, OrderedDict\nimport itertools, operator\nfrom functools import reduce, partial\ncounts = Counter(['b', 'a', 'b'])\ncounts.update({'c': 1}, a=2)\ngroups = defaultdict(list)\nfor key, items in itertools.groupby(sorted([3, 1, 2], key=operator.neg), key=lambda n: n % 2):\n    groups[key].extend(items)\n{'common': counts.most_common(2), 'groups': groups, 'sum': reduce(operator.add, deque([1, 2, 3])), 'ids': Counter([7, 7]), 'set': {1}, 'ordered': OrderedDict(a=1), 'add': partial(operator.add, 1)(2)}"}));
    assert_eq!(
        modules["value"]["value"],
        json!({"common":[["a",3],["b",2]],"groups":{"1":[3,1],"0":[2]},"sum":6,"ids":{"7":2},"set":[1],"ordered":{"a":1},"add":3}),
        "{modules}"
    );
    for (source, message) in [
        ("import time", "can import only"),
        ("import sys", "can import only"),
        ("tools.page(1)", "keyword arguments only"),
        ("parallel([tools.page])", "(tool_name, kwargs) pairs"),
    ] {
        let failed = execute(json!({"op":"exec","source":source}));
        assert_eq!(failed["code"], "script_error", "{failed}");
        assert!(
            failed["message"].as_str().unwrap().contains(message),
            "{failed}"
        );
    }
    let multiline = execute(json!({"op":"exec","source":"return \"\"\"first\nsecond\"\"\""}));
    assert_eq!(multiline["value"]["value"], "first\nsecond", "{multiline}");
    let escaped_stdout =
        execute(json!({"op":"exec","source":"print('\\n' * 4096)\nreturn 'x' * 30000"}));
    assert_eq!(escaped_stdout["op"], "done", "{escaped_stdout}");
    assert_eq!(
        escaped_stdout["value"]["value"].as_str().unwrap().len(),
        30000
    );
}

/// Runs a script against `answer`, which stands in for the host's tools.
fn converse(source: &str, answer: impl Fn(&str, &Value) -> Value) -> (Value, Vec<Value>) {
    let mut worker = start(json!({"op":"exec","source":source}));
    let child = &mut worker.child;
    let mut calls = Vec::new();
    loop {
        let message = read(child);
        if message["op"] != "calls" {
            assert!(child.wait().unwrap().success());
            return (message, calls);
        }
        let batch = message["calls"].as_array().unwrap();
        let items: Vec<_> = batch
            .iter()
            .map(|call| answer(call[0].as_str().unwrap(), &call[1]))
            .collect();
        calls.extend(batch.iter().cloned());
        send(child, json!({"op":"results","items":items}));
    }
}

#[test]
fn code_mode_worker_keeps_the_output_of_scripts_that_fail() {
    let failed = execute(json!({"op":"exec","source":"print('step 1')\nraise ValueError('no')"}));
    assert_eq!(failed["code"], "script_error");
    assert_eq!(failed["stdout"], "step 1\n", "{failed}");

    let (failed, _) = converse(
        "print('step 1')\ntools.save(id=1)",
        |_, _| json!({"error":{"code":"tool_error","message":"no","data":{"hint":"h"}}}),
    );
    assert_eq!(failed["message"], "no");
    assert_eq!(failed["data"]["hint"], "h");
    assert_eq!(failed["line"], 2);
    assert_eq!(failed["stdout"], "step 1\n", "{failed}");

    // A batch over the call budget reaches no tool, and the script goes on.
    let (result, calls) = converse(
        "try:\n    parallel([('save', {'id': i}) for i in range(129)])\nexcept ValueError as e:\n    return str(e)",
        |_, _| json!({"value":null}),
    );
    assert!(calls.is_empty());
    assert!(
        result["value"]["value"]
            .as_str()
            .unwrap()
            .starts_with("parallel() got 129 calls"),
        "{result}"
    );

    // The beginning, the size and the shape of a result over the limit.
    let large = execute(json!({"op":"exec","source":"print('hi')\nreturn list(range(20000))"}));
    assert_eq!(large["code"], "resource_limit");
    assert_eq!(
        large["output_shape"],
        json!({"type":"array","items":20000,"bytes":108891})
    );
    let preview = large["preview"].as_str().unwrap();
    assert!(
        preview.len() == 8192 && preview.starts_with("[0,1,2,"),
        "{preview}"
    );
    assert_eq!(large["stdout"], "hi\n");

    // The end of a long traceback names the error.
    let deep = execute(json!({"op":"exec","source":"def f():\n    return f()\nf()"}));
    assert!(
        deep["message"]
            .as_str()
            .unwrap()
            .trim_end()
            .contains("RecursionError"),
        "{deep}"
    );
}

#[test]
fn code_mode_worker_returns_iterables_and_unusual_values() {
    let result = execute(json!({"op":"exec","source":
        "import re\nd = {'a': 1, 'b': 2}\nreturn [d.keys(), d.values(), d.items(), filter(None, [0, 1]), (n * n for n in range(3)), re.match('a', 'a'), 2 ** 70, b'ok']"}));
    assert_eq!(
        result["value"]["value"],
        json!([
            ["a", "b"],
            [1, 2],
            [["a", 1], ["b", 2]],
            [1],
            [0, 1, 4],
            "<re.Match object; span=(0, 1), match='a'>",
            "1180591620717411303424",
            "ok"
        ]),
        "{result}"
    );
    let (result, calls) = converse(
        "ids = {'a': 1}\nif __name__ == '__main__':\n    return tools.page(ids=ids.keys())",
        |_, args| json!({"value":args["ids"]}),
    );
    assert_eq!(calls, [json!(["page", {"ids":["a"]}])]);
    assert_eq!(result["value"]["value"], json!(["a"]), "{result}");
}

#[test]
fn code_mode_worker_parses_json_as_python_does() {
    let source = r#"
import json
texts = ['[1.5, -0.0, 1e400, NaN, 9223372036854775807]', '18446744073709551616', '-9223372036854775809', '-0',
         '{"a": 1, "b": "\u4e2d 99999999999999999999", "a": 2}', 'null', b'[1]', '[1,]', '', '{} x']
parsed = []
for text in texts:
    try:
        parsed.append(repr(json.loads(text)))
    except json.JSONDecodeError as error:
        parsed.append(f'{error.lineno}:{error.colno}')
return parsed
"#;
    let result = execute(json!({"op":"exec","source":source}));
    assert_eq!(
        result["value"]["value"],
        json!([
            "[1.5, -0.0, inf, nan, 9223372036854775807]",
            "18446744073709551616",
            "-9223372036854775809",
            "0",
            "{'a': 2, 'b': '中 99999999999999999999'}",
            "None",
            "[1]",
            "1:3",
            "1:1",
            "1:4"
        ]),
        "{result}"
    );
}

#[test]
fn code_mode_worker_reads_and_writes_files_through_the_file_tools() {
    // Files are read in pages of whole lines and written once, when closed.
    let answer = |name: &str, args: &Value| match (name, args["path"].as_str().unwrap()) {
        ("read_file", "data.json") => {
            json!({"value":{"content":"{\"k\":[1,2]}\n","encoding":"utf8","size":12}})
        }
        ("read_file", "log.txt") => match args["start_line"].as_u64() {
            Some(1) => {
                json!({"value":{"content":"a\n\n","encoding":"utf8","size":7,"truncated":true,"start_line":1,"end_line":2,"next_start_line":3}})
            }
            _ => {
                json!({"value":{"content":"b\nc","encoding":"utf8","size":7,"start_line":3,"end_line":4}})
            }
        },
        ("read_file", "wide.txt") => {
            json!({"value":{"content":"xx","encoding":"utf8","size":9,"truncated":true,"start_line":1,"end_line":1,"next_start_line":2}})
        }
        ("read_file", "blank_wide.txt") => {
            json!({"value":{"content":"\nxx","encoding":"utf8","size":10,"truncated":true,"start_line":1,"end_line":2}})
        }
        ("read_file", "gbk.txt") => {
            // Two GBK Chinese characters (4 bytes on disk, 6 bytes in UTF-8).
            json!({"value":{"content":"你好\n","encoding":"gbk","size":5}})
        }
        ("read_file", "cn.txt") => {
            json!({"value":{"content":"你好\n","encoding":"utf8","size":7}})
        }
        ("read_file", "budget.txt") => {
            json!({"error":{"code":"resource_limit","message":"a script may make 128 tool calls; this one did not run"}})
        }
        ("read_file", "raw.bin") => {
            json!({"value":{"content":"AP8=","encoding":"base64","size":2}})
        }
        ("read_file", _) => {
            json!({"error":{"code":"tool_error","message":"File not found: x (workspaces: /w)"}})
        }
        ("write_file", "denied.txt") => {
            json!({"error":{"code":"approval_denied","message":"denied"}})
        }
        ("write_file", _) => json!({"value":{"size":1,"created":true}}),
        _ => panic!("unexpected {name}"),
    };
    let (result, calls) = converse(
        r#"
import json
from pathlib import Path
data = json.load(open('data.json'))
with open('log.txt') as lines:
    log = [line.rstrip('\n') for line in lines]
exact = open('log.txt', 'rb').read()
raw = Path('raw.bin').read_bytes()
errors = []
for path in ('wide.txt', 'blank_wide.txt', 'raw.bin', 'missing.txt', 'budget.txt'):
    try:
        open(path)
    except (OSError, ValueError) as error:
        errors.append(type(error).__name__)
with open('out.json', 'w') as out:
    json.dump(data, out)
    out.write('\n')
(Path('dir') / 'note.txt').write_text('hi')
open('raw.out', 'wb').write(raw)
open('log.txt', 'a').write('d\n')
open('cn.txt', 'a', encoding='UTF-8').write('世界\n')
# Saving the whole file again would change what it already has.
for path, encoding in (('gbk.txt', None), ('gbk.txt', 'utf-8'), ('cn.txt', 'gbk')):
    try:
        open(path, 'a', encoding=encoding)
    except (OSError, ValueError) as error:
        errors.append(type(error).__name__)
return [data, log, len(exact), list(raw), errors, open('gbk.txt').read()]
"#,
        answer,
    );
    assert_eq!(
        result["value"]["value"],
        json!([
            {"k":[1,2]},
            ["a","","b","c"],
            7,
            [0,255],
            ["OSError","OSError","ValueError","FileNotFoundError","OSError","OSError","OSError","ValueError"],
            "你好\n"
        ]),
        "{result}"
    );
    let writes: Vec<_> = calls
        .iter()
        .filter(|call| call[0] == "write_file")
        .map(|call| call[1].clone())
        .collect();
    assert_eq!(
        writes,
        [
            json!({"path":"out.json","content":"{\"k\":[1,2]}\n","encoding":"utf8"}),
            json!({"path":"dir/note.txt","content":"hi","encoding":"utf8"}),
            json!({"path":"raw.out","content":"AP8=","encoding":"base64"}),
            json!({"path":"log.txt","content":"a\n\nb\nc\nd\n","encoding":"utf8"}),
            json!({"path":"cn.txt","content":"你好\n世界\n","encoding":"UTF-8"}),
        ]
    );
    // A file that nobody closes is saved as well, and its error is not lost.
    let (failed, calls) = converse("open('denied.txt', 'w').write('x')\nreturn 1", answer);
    assert_eq!(calls.len(), 1);
    assert!(
        failed["message"]
            .as_str()
            .unwrap()
            .contains("PermissionError: denied"),
        "{failed}"
    );
}

#[test]
fn code_mode_worker_always_appends_after_seek() {
    let (result, calls) = converse(
        r#"
with open('log.txt', 'a') as f:
    f.seek(0)
    f.write('c')
with open('log.bin', 'ab') as f:
    f.seek(0)
    f.writelines([b'c', b'd'])
"#,
        |name, _| match name {
            "read_file" => json!({"value":{"content":"ab","encoding":"utf8","size":2}}),
            "write_file" => json!({"value":{"created":false}}),
            _ => panic!("unexpected {name}"),
        },
    );
    assert_eq!(result["op"], "done", "{result}");
    assert_eq!(calls[1][1]["content"], "abc");
    assert_eq!(calls[3][1]["content"], "YWJjZA==");
}

#[test]
fn code_mode_worker_imports_text_modules_and_parses_dates() {
    let result = execute(json!({"op":"exec","source":
        "import bisect, calendar, copy, html, string, textwrap\nfrom datetime import datetime\nfrom typing import Any, Optional\ndef first(items: list, default: Optional[Any] = None) -> Any:\n    return items[0] if items else default\nreturn [bisect.bisect_left([1, 3], 3), calendar.monthrange(2024, 2)[1], copy.deepcopy({'a': [1]}), html.unescape('&lt;&eacute;'), string.digits, textwrap.dedent('  a\\n  b'), first([]), datetime.strptime('24/Dec/2026 10:11 +0800', '%d/%b/%Y %H:%M %z')]"}));
    assert_eq!(
        result["value"]["value"],
        json!([1, 29, {"a":[1]}, "<é", "0123456789", "a\nb", null, "2026-12-24T10:11:00+08:00"]),
        "{result}"
    );
}

#[test]
fn code_mode_worker_honors_json_and_print_options() {
    let result = execute(json!({"op":"exec","source":r#"
import json
from json import JSONDecodeError

class Buffer:
    def __init__(self):
        self.parts = []
        self.flushed = False
    def write(self, part):
        self.parts.append(part)
    def flush(self):
        self.flushed = True

buffer = Buffer()
print('a', 'b', sep=None, end=None, file=buffer, flush=True)
try:
    json.loads('{')
except JSONDecodeError as error:
    print(error.lineno, error.colno, flush=True)
data = {'z': '中', 'a': 1}
pretty = json.dumps(data, indent=2, ensure_ascii=False, sort_keys=True)
return [pretty, json.dumps({'k': '中'}), json.loads(pretty.encode(), parse_int=str), ''.join(buffer.parts), buffer.flushed]
"#}));
    assert_eq!(
        result["value"]["value"],
        json!(["{\n  \"a\": 1,\n  \"z\": \"中\"\n}", "{\"k\":\"中\"}", {"a":"1","z":"中"}, "a b\n", true]),
        "{result}"
    );
    assert_eq!(result["value"]["stdout"], "1 2\n");
}

#[test]
fn code_mode_worker_cpu_budget_ends_a_busy_script() {
    // Each script burns its whole budget, so they run side by side. Native
    // code and a script that catches everything end without a report.
    let busy = "print('start')\nwhile True:\n    pass";
    let deaf = "while True:\n    try:\n        while True:\n            pass\n    except BaseException:\n        pass";
    let native = "return sum(range(10 ** 12))";
    let mut workers =
        [busy, deaf, native].map(|source| start(json!({"op":"exec","source":source})));
    let deadline = Instant::now() + Duration::from_secs(60);
    for worker in &mut workers {
        while worker.child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                worker.child.kill().unwrap();
                worker.child.wait().unwrap();
                panic!("worker exceeded its CPU budget")
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let [mut busy, mut deaf, mut native] = workers;
    for worker in [&mut deaf, &mut native] {
        assert!(!worker.child.wait().unwrap().success());
    }
    // Windows ends the process at the limit.
    if cfg!(unix) {
        let report = read(&mut busy.child);
        assert_eq!(report["code"], "resource_limit", "{report}");
        assert_eq!(report["stdout"], "start\n");
        let message = report["message"].as_str().unwrap();
        // SIGXCPU may interrupt the loop condition or its body.
        assert!(
            message.contains("5 s of CPU")
                && [2, 3]
                    .iter()
                    .any(|line| message.contains(&format!("File \"<code_exec>\", line {line},"))),
            "{message}"
        );
    }
}

#[test]
fn code_mode_platform_denies_native_host_io() {
    let sentinel = tempfile::NamedTempFile::new().unwrap();
    assert!(std::fs::File::open(sentinel.path()).is_ok());
    assert_eq!(
        execute(json!({"op":"check_isolation","file":sentinel.path()})),
        json!({"op":"isolated"})
    );
}

#[test]
fn code_mode_worker_refuses_allocations_above_budget() {
    for source in [
        "buffer = bytearray(320 * 1024 * 1024)\nreturn len(buffer)",
        "rows = []\nwhile True:\n    rows.append([0] * 10000)",
    ] {
        let worker = start(json!({"op":"exec","source":source}));
        let output = worker.child.wait_with_output().unwrap();
        if output.status.success() {
            assert!(output.stdout.len() >= 5);
            let response: Value = serde_json::from_slice(&output.stdout[5..]).unwrap();
            assert_eq!(
                response["op"], "failed",
                "worker exceeded its memory budget: {response}"
            );
        } else {
            // The host tells a script that ran out of memory by this signal.
            #[cfg(unix)]
            assert_eq!(
                std::os::unix::process::ExitStatusExt::signal(&output.status),
                Some(libc::SIGABRT),
                "{:?}",
                output.status
            );
        }
    }
}

#[test]
fn code_mode_worker_supports_data_stdlib_path_helpers_and_json_edge_cases() {
    let result = execute(json!({"op":"exec","source":r#"
import base64, csv, difflib, fnmatch, hashlib, ipaddress, json, statistics, unicodedata, urllib.parse
from urllib import parse as url_parse
from io import StringIO
from pathlib import Path

# base64 & hashlib
b64 = base64.urlsafe_b64encode(b"\xfb\xff").decode()
raw = base64.urlsafe_b64decode(b64)
h = hashlib.sha256(b"an")
h2 = h.copy()
h2.update(b"da")

# csv with embedded comma & newline
buf = StringIO()
w = csv.DictWriter(buf, fieldnames=["name", "note"], lineterminator="\n")
w.writeheader()
w.writerow({"name": "panda", "note": "a, \"b\"\nc"})
rows = list(csv.DictReader(StringIO(buf.getvalue())))

# statistics, difflib, fnmatch, ipaddress, unicodedata, urllib.parse (incl. non-ASCII IDNA NFKC)
stats = [
    round(statistics.mean([1, 2, 3, 4]), 4),
    statistics.median([1, 3, 5, 7]),
    round(statistics.stdev([2, 4, 4, 4, 5, 5, 7, 9]), 4),
    statistics.linear_regression([1, 2, 3], [2, 4, 6]).slope,
]
matched = fnmatch.filter(["a.rs", "b.py", "c.rs"], "*.rs")
diff_ratio = round(difflib.SequenceMatcher(None, "abcd", "abxd").ratio(), 2)
net_hosts = ipaddress.ip_network("192.168.1.0/30").num_addresses
parsed_url = urllib.parse.urlparse("https://例子.com/path?x=1&x=2")
qs = url_parse.parse_qs(parsed_url.query)
nfkc = unicodedata.normalize("NFKC", "ﬁ")

# Cross-platform Path helpers
win_p = Path(r"C:\work\sub\report.tar.gz")
rel_p = Path("dir/item.txt")
path_info = [
    win_p.as_posix(),
    win_p.name,
    win_p.stem,
    win_p.suffix,
    str(win_p.parent),
    list(win_p.parts),
    str(rel_p.with_suffix(".md")),
    str(rel_p.with_name("other.json")),
]

# json.dumps edge cases & json.loads("null")
bad_type = None
try:
    json.dumps({1})
except TypeError:
    bad_type = "TypeError"

json_edges = [
    json.loads("null"),
    json.dumps(float("nan")),
    json.dumps(2 ** 70),
    json.dumps({True: 1, None: 2}),
    bad_type,
]

return {
    "raw": list(raw),
    "sha256": h2.hexdigest(),
    "csv": rows,
    "stats": stats,
    "matched": matched,
    "diff": diff_ratio,
    "net": net_hosts,
    "qs": qs,
    "nfkc": nfkc,
    "path": path_info,
    "json": json_edges,
}
"#}));
    assert_eq!(result["op"], "done", "{result}");
    let val = &result["value"]["value"];
    assert_eq!(val["raw"], json!([251, 255]));
    assert_eq!(
        val["sha256"],
        "34a16967e4ecf1607892e53ce0fdfd9b158a007181a1e038021b31a1bea039ed"
    );
    assert_eq!(
        val["csv"],
        json!([{"name": "panda", "note": "a, \"b\"\nc"}])
    );
    assert_eq!(val["stats"], json!([2.5, 4.0, 2.1381, 2.0]));
    assert_eq!(val["matched"], json!(["a.rs", "c.rs"]));
    assert_eq!(val["diff"], json!(0.75));
    assert_eq!(val["net"], json!(4));
    assert_eq!(val["qs"], json!({"x": ["1", "2"]}));
    assert_eq!(val["nfkc"], json!("fi"));
    assert_eq!(
        val["path"],
        json!([
            "C:/work/sub/report.tar.gz",
            "report.tar.gz",
            "report.tar",
            ".gz",
            "C:/work/sub",
            ["C:/", "work", "sub", "report.tar.gz"],
            "dir/item.md",
            "dir/other.json",
        ])
    );
    assert_eq!(
        val["json"],
        json!([
            null,
            "NaN",
            "1180591620717411303424",
            "{\"true\":1,\"null\":2}",
            "TypeError"
        ])
    );

    // Network submodules under urllib remain blocked.
    for blocked in ["import urllib.request", "from urllib import request"] {
        assert_eq!(
            execute(json!({"op": "exec", "source": blocked}))["code"],
            "script_error",
            "{blocked}"
        );
    }
}

#[test]
fn code_mode_worker_fixes_csv_statistics_base64_cycles_and_unclosed_files() {
    let result = execute(json!({"op":"exec","source":r#"
import base64, csv, statistics
from io import StringIO

# C4: QUOTE_NONNUMERIC preserves quoted strings and parses unquoted numbers;
# QUOTE_NONE escapes escapechar itself.
rows = list(csv.reader(['"hello",42,"123",3.5\n'], quoting=csv.QUOTE_NONNUMERIC))
out = StringIO()
csv.writer(out, quoting=csv.QUOTE_NONE, escapechar="\\", lineterminator="\n").writerow([r"a\b", "c,d"])
escaped_csv = out.getvalue()

# C3: explicit mu/xbar must not be ignored by sample-mean compensation.
pvar_mu = round(statistics.pvariance([1, 2, 3], mu=100), 4)
var_xbar = round(statistics.variance([1, 2, 3], xbar=100), 4)
pvar_sample = round(statistics.pvariance([1, 2, 3]), 4)

# C5: base64 swapped altchars and validate=True rejection before replacement.
enc = base64.b64encode(b"\xfb\xff\xfe", altchars=b"/+")
dec = base64.b64decode(enc, altchars=b"/+", validate=True)
rejected_alt = False
try:
    base64.b64decode(b"++//", altchars=b"-_", validate=True)
except ValueError:
    rejected_alt = True

# C5: cyclic containers encode cleanly in lenient mode instead of RecursionError.
cyc_list = [1]
cyc_list.append(cyc_list)
cyc_dict = {"k": 2}
cyc_dict["self"] = cyc_dict

return {
    "csv_rows": rows,
    "escaped_csv": escaped_csv,
    "pvar_mu": pvar_mu,
    "var_xbar": var_xbar,
    "pvar_sample": pvar_sample,
    "b64_ok": dec == b"\xfb\xff\xfe",
    "rejected_alt": rejected_alt,
    "cyc_list": cyc_list,
    "cyc_dict": cyc_dict,
}
"#}));
    assert_eq!(result["op"], "done", "{result}");
    let val = &result["value"]["value"];
    assert_eq!(val["csv_rows"], json!([["hello", 42.0, "123", 3.5]]));
    assert_eq!(val["escaped_csv"], "a\\\\b,c\\,d\n");
    assert_eq!(val["pvar_mu"], json!(9604.6667));
    assert_eq!(val["var_xbar"], json!(14407.0));
    assert_eq!(val["pvar_sample"], json!(0.6667));
    assert_eq!(val["b64_ok"], json!(true));
    assert_eq!(val["rejected_alt"], json!(true));
    assert_eq!(val["cyc_list"], json!([1, "[...]"]));
    assert_eq!(val["cyc_dict"], json!({"k": 2, "self": "{...}"}));

    // C5: unclosed file trapped in a reference cycle still flushes on exit.
    let (res, calls) = converse(
        r#"
f = open('cyclic.txt', 'w')
f.write('flushed')
ring = [f]
ring.append(ring)
return 'ok'
"#,
        |name, _| match name {
            "write_file" => json!({"value":{"size":7,"created":true}}),
            other => panic!("unexpected {other}"),
        },
    );
    assert_eq!(res["value"]["value"], json!("ok"), "{res}");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0][1]["path"], "cyclic.txt");
    assert_eq!(calls[0][1]["content"], "flushed");
}

#[test]
fn code_mode_worker_supports_new_pure_stdlib_optional_annotations_and_path_helpers() {
    // E1: Optional[T] and List[T] in code_register declarations.
    let src = "def summarize(tags: List[str], limit: Optional[int] = None, mode: typing.Optional[typing.Literal['fast', 'full']] = 'fast') -> Optional[List[str]]:\n    \"\"\"Summarize tags.\"\"\"\n    return tags[:limit]";
    let decl = execute(json!({"op": "inspect", "source": src}));
    assert_eq!(decl["op"], "done", "{decl}");
    assert_eq!(
        decl["value"]["parameters"]["properties"]["tags"],
        json!({"type": "array", "items": {"type": "string"}})
    );
    assert_eq!(
        decl["value"]["parameters"]["properties"]["limit"]["type"],
        json!(["integer", "null"])
    );
    assert_eq!(
        decl["value"]["parameters"]["properties"]["mode"]["enum"],
        json!(["fast", "full", null])
    );

    // E2 & E3: decimal, fractions, hmac, tomllib, zlib, gzip, zoneinfo, random, uuid, Path.
    let result = execute(json!({"op": "exec", "source": r#"
import decimal, fractions, gzip, hmac, random, tomllib, uuid, zlib
from datetime import datetime
from pathlib import Path
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError, available_timezones

dec_sum = str(decimal.Decimal("0.1") + decimal.Decimal("0.2"))
frac_sum = str(fractions.Fraction(1, 3) + fractions.Fraction(1, 6))
mac = hmac.new(b"secret", b"message", "sha256").hexdigest()
cfg = tomllib.loads("[server]\nport = 8080\ntags = ['a', 'b']\n")

payload = b"hello panda " * 200
z_ok = zlib.decompress(zlib.compress(payload)) == payload
z_raw_ok = zlib.decompress(zlib.compress(payload, wbits=-15), wbits=-15) == payload
g_ok = gzip.decompress(gzip.compress(payload)) == payload
crc_chain = zlib.crc32(b"world", zlib.crc32(b"hello ")) == zlib.crc32(b"hello world")

ny = ZoneInfo("America/New_York")
sh = ZoneInfo("Asia/Shanghai")
summer = datetime(2026, 7, 1, 12, 0, tzinfo=ny).isoformat()
winter = datetime(2026, 1, 15, 12, 0, tzinfo=ny).isoformat()
converted = datetime(2026, 7, 1, 12, 0, tzinfo=ny).astimezone(sh).isoformat()
missing_tz = False
try:
    ZoneInfo("No/Such_Zone")
except ZoneInfoNotFoundError:
    missing_tz = True
has_utc = "UTC" in available_timezones()

r1 = random.Random(42)
r2 = random.Random(42)
seq = [1, 2, 3, 4, 5]
r1.shuffle(seq)
rng_det = r1.randint(1, 1000) == (lambda: (r2.shuffle([1, 2, 3, 4, 5]), r2.randint(1, 1000))[1])()
u4 = uuid.uuid4()
u5 = str(uuid.uuid5(uuid.NAMESPACE_DNS, "example.com"))

p = Path("/a/b/archive.tar.gz")
path_ext = [
    p.suffixes,
    [str(x) for x in p.parents],
    p.is_absolute(),
    str(p.relative_to("/a")),
    str(Path("x").joinpath("y", "z")),
    p.__fspath__(),
]

return {
    "dec": dec_sum,
    "frac": frac_sum,
    "hmac": mac,
    "toml": cfg,
    "z_ok": z_ok and z_raw_ok and g_ok and crc_chain,
    "summer": summer,
    "winter": winter,
    "converted": converted,
    "missing_tz": missing_tz,
    "has_utc": has_utc,
    "rng_det": rng_det,
    "u4_ver": u4.version,
    "u5": u5,
    "path_ext": path_ext,
}
"#}));
    assert_eq!(result["op"], "done", "{result}");
    let val = &result["value"]["value"];
    assert_eq!(val["dec"], json!("0.3"));
    assert_eq!(val["frac"], json!("1/2"));
    assert_eq!(
        val["hmac"],
        json!("8b5f48702995c1598c573db1e21866a9b825d4a794d169d7060a03605796360b")
    );
    assert_eq!(
        val["toml"],
        json!({"server": {"port": 8080, "tags": ["a", "b"]}})
    );
    assert_eq!(val["z_ok"], json!(true));
    assert_eq!(val["summer"], json!("2026-07-01T12:00:00-04:00"));
    assert_eq!(val["winter"], json!("2026-01-15T12:00:00-05:00"));
    assert_eq!(val["converted"], json!("2026-07-02T00:00:00+08:00"));
    assert_eq!(val["missing_tz"], json!(true));
    assert_eq!(val["has_utc"], json!(true));
    assert_eq!(val["rng_det"], json!(true));
    assert_eq!(val["u4_ver"], json!(4));
    assert_eq!(val["u5"], json!("cfbff0d1-9375-5685-968c-48ce8b15ae17"));
    assert_eq!(
        val["path_ext"],
        json!([
            [".tar", ".gz"],
            ["/a/b", "/a", "/"],
            true,
            "b/archive.tar.gz",
            "x/y/z",
            "/a/b/archive.tar.gz"
        ])
    );
}

#[test]
fn code_mode_worker_native_hot_paths_handle_large_payloads_fast() {
    let started = Instant::now();
    let result = execute(json!({"op": "exec", "source": r#"
import base64, csv, hashlib, json, statistics
from io import StringIO

# 1 MiB base64 roundtrip with embedded newlines (previously hit 5s CPU limit).
raw = bytes([i % 251 for i in range(512 * 1024)])
b64 = base64.b64encode(raw).decode("ascii")
wrapped = "\n".join(b64[i:i+76] for i in range(0, len(b64), 76))
assert base64.b64decode(wrapped) == raw

# 10,000-row CSV write + parse roundtrip via native `_csv`.
buf = StringIO()
w = csv.writer(buf, lineterminator="\n")
w.writerows([[i, f"item_{i}", i * 1.5] for i in range(10_000)])
parsed = list(csv.reader(StringIO(buf.getvalue())))
assert len(parsed) == 10_000 and parsed[-1] == ["9999", "item_9999", "14998.5"]

# 20,000-point statistics via native `_stats`.
xs = [float(i) for i in range(20_000)]
ys = [2.0 * x + 1.0 for x in xs]
reg = statistics.linear_regression(xs, ys)
qs = statistics.quantiles(xs, n=4)
sd = statistics.stdev(xs)

# Streaming 2 MiB sha256 + large json.dumps / loads.
h = hashlib.sha256()
chunk = b"a" * 65536
for _ in range(32):
    h.update(chunk)
digest = h.hexdigest()

big = {"nums": list(range(5000)), "ok": True}
s = json.dumps(big)
assert json.loads(s)["nums"][-1] == 4999

return [round(reg.slope, 4), round(reg.intercept, 4), round(qs[1], 1), round(sd, 2), len(digest)]
"#}));
    let elapsed = started.elapsed();
    assert_eq!(result["op"], "done", "{result}");
    assert_eq!(
        result["value"]["value"],
        json!([2.0, 1.0, 9999.5, 5773.65, 64])
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "native hot-path test took unexpectedly long: {elapsed:?}"
    );
}

#[test]
fn code_mode_worker_check_only_and_ready_signal_modes_work() {
    let sentinel = tempfile::NamedTempFile::new().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anda"));
    cmd.arg("--internal-code-mode-worker")
        .env_clear()
        .env("MIMALLOC_DISALLOW_ARENA_ALLOC", "1")
        .env("ANDA_CODE_MODE_CHECK_ONLY", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(windows)]
    let _profile = {
        let profile = windows_profile::Profile::create().unwrap();
        profile.configure(&mut cmd);
        profile
    };
    let mut child = cmd.spawn().unwrap();
    send(
        &mut child,
        json!({"op": "check_isolation", "file": sentinel.path()}),
    );
    assert_eq!(read(&mut child), json!({"op": "isolated"}));
    assert!(child.wait().unwrap().success());

    let mut ready_cmd = Command::new(env!("CARGO_BIN_EXE_anda"));
    ready_cmd
        .arg("--internal-code-mode-worker")
        .env_clear()
        .env("MIMALLOC_DISALLOW_ARENA_ALLOC", "1")
        .env("ANDA_CODE_MODE_READY_SIGNAL", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(windows)]
    let _profile2 = {
        let profile = windows_profile::Profile::create().unwrap();
        profile.configure(&mut ready_cmd);
        profile
    };
    let mut ready_child = ready_cmd.spawn().unwrap();
    assert_eq!(read(&mut ready_child), json!({"op": "ready"}));
    send(&mut ready_child, json!({"op": "exec", "source": "1 + 2"}));
    let res = read(&mut ready_child);
    assert_eq!(res["value"]["value"], json!(3));
    assert!(ready_child.wait().unwrap().success());
}
