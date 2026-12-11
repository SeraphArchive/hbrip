from __future__ import annotations
_REGISTRY = {}


def register(*type_names):
    def deco(fn):
        for t in type_names:
            _REGISTRY[t] = fn
        return fn
    return deco


def get_exporter(type_name):
    return _REGISTRY.get(type_name)


def supported_types():
    return set(_REGISTRY)


# import side-effect modules so they self-register
from . import texture  # noqa
from . import text  # noqa
from . import mono  # noqa
from . import mesh  # noqa
from . import structdata  # noqa
from . import gameobject  # noqa
from . import font  # noqa
