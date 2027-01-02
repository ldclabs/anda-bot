"""RFC-4180 CSV reader and writer backed by native Rust `_csv`."""

import _csv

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


_DIALECT_ATTRS = (
    "delimiter",
    "quotechar",
    "escapechar",
    "doublequote",
    "skipinitialspace",
    "lineterminator",
    "quoting",
    "strict",
)

_dialects = {"excel": excel, "excel-tab": excel_tab, "unix": unix_dialect}


def register_dialect(name, dialect=Dialect, **fmtparams):
    if not isinstance(name, str):
        raise TypeError("dialect name must be a string")
    attrs = {k: getattr(dialect, k) for k in _DIALECT_ATTRS if hasattr(dialect, k)}
    attrs.update(fmtparams)
    _dialects[name] = type(name, (Dialect,), attrs)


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
    if isinstance(dialect, str):
        if dialect not in _dialects:
            raise Error(f"unknown dialect {dialect!r}")
        base = _dialects[dialect]
    else:
        base = dialect
    inst = base() if isinstance(base, type) else base
    if not fmtparams:
        return inst
    attrs = {k: getattr(inst, k) for k in _DIALECT_ATTRS}
    attrs.update(fmtparams)
    return type("_Dialect", (Dialect,), attrs)()


def reader(iterable, dialect="excel", **fmtparams):
    resolved = _resolve_dialect(dialect, fmtparams)
    return _csv.new_reader(iterable, resolved)


def writer(fileobj, dialect="excel", **fmtparams):
    resolved = _resolve_dialect(dialect, fmtparams)
    return _csv.new_writer(fileobj, resolved)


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
