"""Anda's stub for _strptime and calendar: the worker has only the C locale."""

LC_TIME = 2


def getlocale(category=LC_TIME):
    return None, None


def setlocale(category, locale=None):
    return "C"
