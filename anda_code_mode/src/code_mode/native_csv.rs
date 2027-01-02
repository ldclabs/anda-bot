//! Native RFC-4180 CSV parser and formatter (`_csv`) for Code Mode scripts.
//!
//! Replaces the character-by-character pure-Python loop in `csv_mod.py` for
//! 50x-100x faster CSV throughput while fixing `QUOTE_NONNUMERIC` quoted-field
//! preservation and `QUOTE_NONE` escapechar self-escaping.

pub(crate) use _csv::module_def;

#[rustpython_vm::pymodule]
mod _csv {
    use rustpython_vm::{
        AsObject, FromArgs, Py, PyObjectRef, PyPayload, PyResult, VirtualMachine,
        builtins::{PyFloat, PyInt, PyStr, PyStrRef},
        function::OptionalArg,
        object::{Traverse, TraverseFn},
        protocol::{PyIter, PyIterReturn},
        pyclass,
        types::{IterNext, SelfIter},
    };
    use std::cell::Cell;

    const QUOTE_MINIMAL: i32 = 0;
    const QUOTE_ALL: i32 = 1;
    const QUOTE_NONNUMERIC: i32 = 2;
    const QUOTE_NONE: i32 = 3;

    #[derive(Clone, Debug)]
    struct DialectSpec {
        delimiter: char,
        quotechar: Option<char>,
        escapechar: Option<char>,
        doublequote: bool,
        skipinitialspace: bool,
        lineterminator: String,
        quoting: i32,
        strict: bool,
    }

    fn single_char(s: &str, name: &str, vm: &VirtualMachine) -> PyResult<char> {
        let mut chars = s.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => Ok(c),
            _ => Err(vm.new_type_error(format!("\"{name}\" must be a 1-character string"))),
        }
    }

    fn optional_char(
        obj: Option<PyObjectRef>,
        name: &str,
        vm: &VirtualMachine,
    ) -> PyResult<Option<char>> {
        let Some(obj) = obj else {
            return Ok(None);
        };
        if vm.is_none(&obj) {
            return Ok(None);
        }
        let s = obj
            .downcast::<PyStr>()
            .map_err(|_| vm.new_type_error(format!("\"{name}\" must be string or None")))?;
        Ok(Some(single_char(&s.to_string_lossy(), name, vm)?))
    }

    fn extract_dialect(dialect: &PyObjectRef, vm: &VirtualMachine) -> PyResult<DialectSpec> {
        let delimiter_obj = dialect.get_attr("delimiter", vm)?;
        let delimiter_str = delimiter_obj
            .downcast::<PyStr>()
            .map_err(|_| vm.new_type_error("\"delimiter\" must be a 1-character string"))?;
        let delimiter = single_char(&delimiter_str.to_string_lossy(), "delimiter", vm)?;

        let quotechar = optional_char(dialect.get_attr("quotechar", vm).ok(), "quotechar", vm)?;
        let escapechar = optional_char(dialect.get_attr("escapechar", vm).ok(), "escapechar", vm)?;
        let doublequote = dialect
            .get_attr("doublequote", vm)
            .and_then(|v| v.try_to_bool(vm))
            .unwrap_or(true);
        let skipinitialspace = dialect
            .get_attr("skipinitialspace", vm)
            .and_then(|v| v.try_to_bool(vm))
            .unwrap_or(false);
        let lineterminator = dialect
            .get_attr("lineterminator", vm)
            .ok()
            .and_then(|v| v.downcast::<PyStr>().ok())
            .map_or_else(|| "\r\n".to_owned(), |s| s.to_string_lossy().into_owned());
        let quoting = dialect
            .get_attr("quoting", vm)
            .and_then(|v| v.try_into_value::<i32>(vm))
            .unwrap_or(QUOTE_MINIMAL);
        let strict = dialect
            .get_attr("strict", vm)
            .and_then(|v| v.try_to_bool(vm))
            .unwrap_or(false);

        if quoting != QUOTE_NONE && quotechar.is_none() {
            return Err(vm.new_type_error("quotechar must be set if quoting enabled"));
        }
        Ok(DialectSpec {
            delimiter,
            quotechar,
            escapechar,
            doublequote,
            skipinitialspace,
            lineterminator,
            quoting,
            strict,
        })
    }

    fn push_field(
        row: &mut Vec<PyObjectRef>,
        field: &mut String,
        was_quoted: bool,
        quoting: i32,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        if quoting == QUOTE_NONNUMERIC && !was_quoted && !field.is_empty() {
            let num: f64 = field.trim().parse().map_err(|_| {
                vm.new_value_error(format!("could not convert string to float: '{field}'"))
            })?;
            field.clear();
            row.push(vm.ctx.new_float(num).into());
        } else {
            let s = std::mem::take(field);
            row.push(vm.ctx.new_str(s).into());
        }
        Ok(())
    }

    #[pyclass(no_attr, name = "_Reader", traverse = "manual")]
    #[derive(Debug, PyPayload)]
    struct CsvReader {
        iter: PyIter,
        dialect_obj: PyObjectRef,
        spec: DialectSpec,
        line_num: Cell<usize>,
    }

    unsafe impl Traverse for CsvReader {
        fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
            self.iter.traverse(tracer_fn);
            self.dialect_obj.traverse(tracer_fn);
        }
    }

    #[pyclass(with(IterNext))]
    impl CsvReader {
        #[pygetset]
        fn dialect(zelf: &Py<Self>) -> PyObjectRef {
            zelf.dialect_obj.clone()
        }

        #[pygetset]
        fn line_num(zelf: &Py<Self>) -> usize {
            zelf.line_num.get()
        }
    }

    impl SelfIter for CsvReader {}

    impl IterNext for CsvReader {
        fn next(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            let d = &zelf.spec;
            let delim = d.delimiter;
            let qchar = d.quotechar;
            let esc = d.escapechar;
            let quoting = d.quoting;

            let mut row: Vec<PyObjectRef> = Vec::new();
            let mut field = String::new();
            let mut in_quotes = false;
            let mut field_was_quoted = false;
            let mut at_field_start = true;
            let mut after_closing_quote = false;

            loop {
                let line_obj = match zelf.iter.next(vm)? {
                    PyIterReturn::Return(obj) => obj,
                    PyIterReturn::StopIteration(v) => {
                        if in_quotes {
                            if d.strict {
                                return Err(vm.new_value_error("unexpected end of data"));
                            }
                            push_field(&mut row, &mut field, field_was_quoted, quoting, vm)?;
                            return Ok(PyIterReturn::Return(vm.ctx.new_list(row).into()));
                        }
                        return Ok(PyIterReturn::StopIteration(v));
                    }
                };
                zelf.line_num.set(zelf.line_num.get() + 1);
                let line_str = line_obj.downcast::<PyStr>().map_err(|obj| {
                    vm.new_type_error(format!(
                        "iterator should return strings, not {} (the file should be opened in text mode)",
                        obj.class().name()
                    ))
                })?;
                let line = line_str.to_string_lossy();
                let mut chars = line.chars().peekable();
                while let Some(ch) = chars.next() {
                    if in_quotes {
                        if esc == Some(ch) {
                            if let Some(next_ch) = chars.next() {
                                field.push(next_ch);
                            } else {
                                field.push(ch);
                            }
                            continue;
                        }
                        if qchar == Some(ch) {
                            if d.doublequote && chars.peek() == Some(&ch) {
                                chars.next();
                                field.push(ch);
                                continue;
                            }
                            in_quotes = false;
                            after_closing_quote = true;
                            continue;
                        }
                        field.push(ch);
                    } else {
                        if at_field_start && d.skipinitialspace && ch == ' ' && delim != ' ' {
                            continue;
                        }
                        if at_field_start && quoting != QUOTE_NONE && qchar == Some(ch) {
                            in_quotes = true;
                            field_was_quoted = true;
                            at_field_start = false;
                            after_closing_quote = false;
                            continue;
                        }
                        if esc == Some(ch) {
                            if let Some(next_ch) = chars.next() {
                                field.push(next_ch);
                            } else {
                                field.push(ch);
                            }
                            at_field_start = false;
                            after_closing_quote = false;
                            continue;
                        }
                        if ch == delim {
                            push_field(&mut row, &mut field, field_was_quoted, quoting, vm)?;
                            field_was_quoted = false;
                            at_field_start = true;
                            after_closing_quote = false;
                            continue;
                        }
                        if ch == '\r' || ch == '\n' {
                            break;
                        }
                        if after_closing_quote && d.strict {
                            return Err(vm.new_value_error(format!(
                                "'{delim}' expected after '{}'",
                                qchar.unwrap_or('"')
                            )));
                        }
                        field.push(ch);
                        at_field_start = false;
                        after_closing_quote = false;
                    }
                }
                if !in_quotes {
                    if !row.is_empty() || !field.is_empty() || !at_field_start {
                        push_field(&mut row, &mut field, field_was_quoted, quoting, vm)?;
                    }
                    return Ok(PyIterReturn::Return(vm.ctx.new_list(row).into()));
                }
            }
        }
    }

    fn format_field_into(
        buf: &mut String,
        item: &PyObjectRef,
        d: &DialectSpec,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let is_num = !item.fast_isinstance(vm.ctx.types.bool_type)
            && (item.downcast_ref::<PyInt>().is_some() || item.downcast_ref::<PyFloat>().is_some());
        let py_s;
        let owned;
        let s: &str = if vm.is_none(item) {
            ""
        } else if let Some(ps) = item.downcast_ref::<PyStr>() {
            owned = ps.to_string_lossy();
            &owned
        } else {
            py_s = item.str(vm)?;
            owned = py_s.to_string_lossy();
            &owned
        };

        let qchar = d.quotechar.unwrap_or('"');
        if d.quoting == QUOTE_NONE {
            let needs_escape = s.chars().any(|c| {
                c == d.delimiter
                    || c == '\r'
                    || c == '\n'
                    || d.quotechar == Some(c)
                    || d.escapechar == Some(c)
            });
            if needs_escape {
                let Some(esc) = d.escapechar else {
                    return Err(vm.new_value_error("need to escape, but no escapechar set"));
                };
                for c in s.chars() {
                    if c == esc
                        || c == d.delimiter
                        || c == '\r'
                        || c == '\n'
                        || d.quotechar == Some(c)
                    {
                        buf.push(esc);
                    }
                    buf.push(c);
                }
            } else {
                buf.push_str(s);
            }
            return Ok(());
        }

        let need_quote = d.quoting == QUOTE_ALL
            || (d.quoting == QUOTE_NONNUMERIC && !is_num)
            || s.chars()
                .any(|c| c == d.delimiter || c == qchar || c == '\r' || c == '\n');

        if !need_quote {
            buf.push_str(s);
            return Ok(());
        }

        buf.push(qchar);
        if s.contains(qchar)
            || d.escapechar
                .is_some_and(|e| !d.doublequote && s.contains(e))
        {
            if d.doublequote {
                for c in s.chars() {
                    if c == qchar {
                        buf.push(qchar);
                    }
                    buf.push(c);
                }
            } else if let Some(esc) = d.escapechar {
                for c in s.chars() {
                    if c == esc || c == qchar {
                        buf.push(esc);
                    }
                    buf.push(c);
                }
            } else {
                return Err(vm.new_value_error("need to escape, but no escapechar set"));
            }
        } else {
            buf.push_str(s);
        }
        buf.push(qchar);
        Ok(())
    }

    #[pyclass(no_attr, name = "_Writer", traverse = "manual")]
    #[derive(Debug, PyPayload)]
    struct CsvWriter {
        fileobj: PyObjectRef,
        dialect_obj: PyObjectRef,
        spec: DialectSpec,
    }

    unsafe impl Traverse for CsvWriter {
        fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
            self.fileobj.traverse(tracer_fn);
            self.dialect_obj.traverse(tracer_fn);
        }
    }

    #[pyclass]
    impl CsvWriter {
        #[pygetset]
        fn dialect(zelf: &Py<Self>) -> PyObjectRef {
            zelf.dialect_obj.clone()
        }

        #[pymethod]
        fn writerow(zelf: &Py<Self>, row: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            let iter = row.get_iter(vm)?;
            let mut buf = String::with_capacity(128);
            let mut first = true;
            while let PyIterReturn::Return(item) = iter.next(vm)? {
                if !first {
                    buf.push(zelf.spec.delimiter);
                }
                first = false;
                format_field_into(&mut buf, &item, &zelf.spec, vm)?;
            }
            buf.push_str(&zelf.spec.lineterminator);
            vm.call_method(&zelf.fileobj, "write", (buf,))
        }

        #[pymethod]
        fn writerows(zelf: &Py<Self>, rows: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
            let outer = rows.get_iter(vm)?;
            let mut buf = String::with_capacity(256);
            while let PyIterReturn::Return(row) = outer.next(vm)? {
                buf.clear();
                let inner = row.get_iter(vm)?;
                let mut first = true;
                while let PyIterReturn::Return(item) = inner.next(vm)? {
                    if !first {
                        buf.push(zelf.spec.delimiter);
                    }
                    first = false;
                    format_field_into(&mut buf, &item, &zelf.spec, vm)?;
                }
                buf.push_str(&zelf.spec.lineterminator);
                vm.call_method(&zelf.fileobj, "write", (buf.as_str(),))?;
            }
            Ok(())
        }
    }

    #[derive(FromArgs)]
    struct NewReaderArgs {
        #[pyarg(positional)]
        iterable: PyObjectRef,
        #[pyarg(positional)]
        dialect: PyObjectRef,
    }

    #[pyfunction]
    fn new_reader(args: NewReaderArgs, vm: &VirtualMachine) -> PyResult<CsvReader> {
        let iter = args.iterable.get_iter(vm)?;
        let spec = extract_dialect(&args.dialect, vm)?;
        Ok(CsvReader {
            iter,
            dialect_obj: args.dialect,
            spec,
            line_num: Cell::new(0),
        })
    }

    #[derive(FromArgs)]
    struct NewWriterArgs {
        #[pyarg(positional)]
        fileobj: PyObjectRef,
        #[pyarg(positional)]
        dialect: PyObjectRef,
    }

    #[pyfunction]
    fn new_writer(args: NewWriterArgs, vm: &VirtualMachine) -> PyResult<CsvWriter> {
        let spec = extract_dialect(&args.dialect, vm)?;
        Ok(CsvWriter {
            fileobj: args.fileobj,
            dialect_obj: args.dialect,
            spec,
        })
    }

    #[pyfunction]
    fn _unused(_s: OptionalArg<PyStrRef>) {}
}
