"""Pure-Python RFC-4180 CSV reader and writer for isolated Code Mode scripts."""

QUOTE_MINIMAL = 0
QUOTE_ALL = 1
QUOTE_NONNUMERIC = 2
QUOTE_NONE = 3


class Error(Exception):
    pass


class Dialect:
    delimiter = ","
    quotechar = '"'
    escapechar = None
    doublequote = True
    skipinitialspace = False
    lineterminator = "\r\n"
    quoting = QUOTE_MINIMAL
    strict = False


class excel(Dialect):
    pass


class excel_tab(excel):
    delimiter = "\t"


class unix_dialect(Dialect):
    lineterminator = "\n"
    quoting = QUOTE_ALL


_dialects = {"excel": excel, "excel-tab": excel_tab, "unix": unix_dialect}


def register_dialect(name, dialect=Dialect, **fmtparams):
    if not isinstance(name, str):
        raise TypeError("dialect name must be a string")
    attrs = {k: getattr(dialect, k) for k in ("delimiter", "quotechar", "escapechar",
             "doublequote", "skipinitialspace", "lineterminator", "quoting", "strict")
             if hasattr(dialect, k)}
    attrs.update(fmtparams)
    cls = type(name, (Dialect,), attrs)
    _dialects[name] = cls


def unregister_dialect(name):
    if name not in _dialects:
        raise Error("unknown dialect")
    del _dialects[name]


def get_dialect(name):
    if name not in _dialects:
        raise Error(f"unknown dialect {name!r}")
    return _dialects[name]()


def list_dialects():
    return list(_dialects)


def _resolve_dialect(dialect, fmtparams):
    base = _dialects[dialect] if isinstance(dialect, str) else dialect
    if isinstance(dialect, str) and dialect not in _dialects:
        raise Error(f"unknown dialect {dialect!r}")
    inst = base() if isinstance(base, type) else base
    if not fmtparams:
        return inst
    attrs = {k: getattr(inst, k) for k in ("delimiter", "quotechar", "escapechar",
             "doublequote", "skipinitialspace", "lineterminator", "quoting", "strict")}
    attrs.update(fmtparams)
    return type("_Dialect", (Dialect,), attrs)()


class reader:
    def __init__(self, iterable, dialect="excel", **fmtparams):
        if isinstance(dialect, str) and dialect not in _dialects:
            raise Error(f"unknown dialect {dialect!r}")
        self.dialect = _resolve_dialect(dialect, fmtparams)
        self._iter = iter(iterable)
        self.line_num = 0

    def __iter__(self):
        return self

    def __next__(self):
        d = self.dialect
        delim = d.delimiter
        qchar = d.quotechar
        esc = d.escapechar
        quoting = d.quoting
        row, field = [], []
        in_quotes = False
        at_field_start = True

        while True:
            try:
                line = next(self._iter)
            except StopIteration:
                if in_quotes:
                    if d.strict:
                        raise Error("unexpected end of data")
                    row.append("".join(field))
                    return row
                raise
            self.line_num += 1
            i, n = 0, len(line)
            while i < n:
                ch = line[i]
                if in_quotes:
                    if esc and ch == esc and i + 1 < n:
                        field.append(line[i + 1])
                        i += 2
                        continue
                    if qchar and ch == qchar:
                        if d.doublequote and i + 1 < n and line[i + 1] == qchar:
                            field.append(qchar)
                            i += 2
                            continue
                        in_quotes = False
                        i += 1
                        continue
                    field.append(ch)
                    i += 1
                else:
                    if at_field_start and d.skipinitialspace and ch == " " and delim != " ":
                        i += 1
                        continue
                    if at_field_start and quoting != QUOTE_NONE and qchar and ch == qchar:
                        in_quotes = True
                        at_field_start = False
                        i += 1
                        continue
                    if esc and ch == esc and i + 1 < n:
                        field.append(line[i + 1])
                        at_field_start = False
                        i += 2
                        continue
                    if ch == delim:
                        val = "".join(field)
                        row.append(float(val) if quoting == QUOTE_NONNUMERIC and val else val)
                        field = []
                        at_field_start = True
                        i += 1
                        continue
                    if ch == "\r" or ch == "\n":
                        break
                    field.append(ch)
                    at_field_start = False
                    i += 1
            if not in_quotes:
                if row or field or not at_field_start:
                    val = "".join(field)
                    row.append(float(val) if quoting == QUOTE_NONNUMERIC and val else val)
                return row


class writer:
    def __init__(self, fileobj, dialect="excel", **fmtparams):
        if isinstance(dialect, str) and dialect not in _dialects:
            raise Error(f"unknown dialect {dialect!r}")
        self.dialect = _resolve_dialect(dialect, fmtparams)
        self._file = fileobj

    def _format_field(self, item):
        d = self.dialect
        is_num = isinstance(item, (int, float)) and not isinstance(item, bool)
        s = "" if item is None else str(item)
        qchar = d.quotechar or '"'
        specials = (d.delimiter, qchar, "\r", "\n")
        need_quote = (
            d.quoting == QUOTE_ALL
            or (d.quoting == QUOTE_NONNUMERIC and not is_num)
            or (d.quoting != QUOTE_NONE and any(c and c in s for c in specials))
        )
        if d.quoting == QUOTE_NONE:
            if any(c in s for c in (d.delimiter, "\r", "\n")):
                if not d.escapechar:
                    raise Error("need to escape, but no escapechar set")
                for target in (d.escapechar, d.delimiter, "\r", "\n"):
                    s = s.replace(target, d.escapechar + target)
            return s
        if need_quote:
            if qchar in s:
                if d.doublequote:
                    s = s.replace(qchar, qchar + qchar)
                elif d.escapechar:
                    s = s.replace(d.escapechar, d.escapechar * 2).replace(qchar, d.escapechar + qchar)
                else:
                    raise Error("need to escape, but no escapechar set")
            return qchar + s + qchar
        return s

    def writerow(self, row):
        line = self.dialect.delimiter.join(self._format_field(v) for v in row) + self.dialect.lineterminator
        return self._file.write(line)

    def writerows(self, rows):
        for row in rows:
            self.writerow(row)


class DictReader:
    def __init__(self, f, fieldnames=None, restkey=None, restval=None, dialect="excel", *args, **kwds):
        self._fieldnames = fieldnames
        self.restkey = restkey
        self.restval = restval
        self.reader = reader(f, dialect, *args, **kwds)
        self.dialect = dialect
        self.line_num = 0

    @property
    def fieldnames(self):
        if self._fieldnames is None:
            try:
                self._fieldnames = next(self.reader)
            except StopIteration:
                pass
        self.line_num = self.reader.line_num
        return self._fieldnames

    @fieldnames.setter
    def fieldnames(self, value):
        self._fieldnames = value

    def __iter__(self):
        return self

    def __next__(self):
        if self.line_num == 0:
            _ = self.fieldnames
        row = next(self.reader)
        self.line_num = self.reader.line_num
        while not row:
            row = next(self.reader)
            self.line_num = self.reader.line_num
        names = self.fieldnames or []
        d = dict(zip(names, row))
        lf, lr = len(names), len(row)
        if lf < lr:
            d[self.restkey] = row[lf:]
        elif lf > lr:
            for key in names[lr:]:
                d[key] = self.restval
        return d


class DictWriter:
    def __init__(self, f, fieldnames, restval="", extrasaction="raise", dialect="excel", *args, **kwds):
        self.fieldnames = fieldnames
        self.restval = restval
        if extrasaction.lower() not in ("raise", "ignore"):
            raise ValueError(f"extrasaction ({extrasaction}) must be 'raise' or 'ignore'")
        self.extrasaction = extrasaction.lower()
        self.writer = writer(f, dialect, *args, **kwds)

    def writeheader(self):
        return self.writerow(dict(zip(self.fieldnames, self.fieldnames)))

    def _dict_to_list(self, rowdict):
        if self.extrasaction == "raise":
            wrong = rowdict.keys() - set(self.fieldnames)
            if wrong:
                raise ValueError("dict contains fields not in fieldnames: " + ", ".join(repr(x) for x in wrong))
        return [rowdict.get(key, self.restval) for key in self.fieldnames]

    def writerow(self, rowdict):
        return self.writer.writerow(self._dict_to_list(rowdict))

    def writerows(self, rowdicts):
        return self.writer.writerows(self._dict_to_list(r) for r in rowdicts)
