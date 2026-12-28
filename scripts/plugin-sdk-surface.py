#!/usr/bin/env python3
"""Record the public surface of the upstream plugin SDK, or compare the SDK that the host builds with that record.

Make the record again from an upstream checkout, with Python 3.14 and pydantic:
python3 scripts/plugin-sdk-surface.py record <checkout> <commit> > crates/python-host/src/sdk/surface.json

The `sdk` test of mercury-python-host runs `compare` in the host. It needs no checkout.
"""

import annotationlib
import ast
import dataclasses
import importlib
import inspect
import json
import re
import sys
from pathlib import Path


def text(value):
    """A value as source text. Names lose their module, so a class and a reference to its name look the same."""
    if isinstance(value, type):
        return "None" if value is type(None) else value.__qualname__
    if type(value).__name__ == "ForwardRef":
        return value.__forward_arg__
    if inspect.isfunction(value) or type(value).__name__ == "Method":
        return f"{value.__qualname__}()"
    written = re.sub(r"ForwardRef\('([^']*)'[^)]*\)", r"\1", repr(value))
    written = re.sub(r"<(?:class|function) '?([\w.]+)[^>]*>", r"\1", written)
    return re.sub(r"\b(?:[A-Za-z_]\w*\.)+(?=[A-Za-z_])", "", written).replace("NoneType", "None")


def signature(function):
    found = inspect.signature(function)
    items, keyword = [], False
    for item in found.parameters.values():
        if item.kind is item.KEYWORD_ONLY and not keyword:
            items.append("*")
        keyword = keyword or item.kind in (item.KEYWORD_ONLY, item.VAR_POSITIONAL)
        star = {item.VAR_POSITIONAL: "*", item.VAR_KEYWORD: "**"}.get(item.kind, "")
        annotation = "" if item.annotation is item.empty else f": {text(item.annotation)}"
        default = "" if item.default is item.empty else f" = {text(item.default)}"
        items.append(f"{star}{item.name}{annotation}{default}")
    result = "" if found.return_annotation is found.empty else f" -> {text(found.return_annotation)}"
    return f"({', '.join(items)}){result}"


def field(item):
    default = "" if item.default is dataclasses.MISSING else f" = {text(item.default)}"
    if item.default_factory is not dataclasses.MISSING:
        default = f" = {text(item.default_factory)}"
    flags = [flag for flag, on in (("keyword", item.kw_only), ("no repr", not item.repr), ("no compare", not item.compare)) if on]
    return f"{item.name}: {text(item.type)}{default}" + (f" [{', '.join(flags)}]" if flags else "")


def own_fields(kind):
    """The fields that this class adds. Its bases are in the record too."""
    if dataclasses.is_dataclass(kind):
        own = annotationlib.get_annotations(kind, format=annotationlib.Format.FORWARDREF)
        return [field(item) for item in dataclasses.fields(kind) if item.name in own]
    if hasattr(kind, "model_fields"):
        return [f"{name}: {text(item.annotation)}" for name, item in kind.model_fields.items()]
    return [f"{name}: {text(value)}" for name, value in inspect.get_annotations(kind).items()
            if name[0] != "_" and name not in vars(kind)]


def members(kind):
    """The public methods, properties and values of a class and of its private bases. A refused one is its error."""
    fields = {item.name for item in dataclasses.fields(kind)} if dataclasses.is_dataclass(kind) else ()
    found = {}
    owners = [kind, *(base for base in kind.__mro__[1:] if base.__name__[0] == "_")]
    for name, value in (item for owner in owners for item in vars(owner).items()):
        if name[0] == "_" or name in fields or name in found:
            continue
        try:
            found[name] = "property" if isinstance(value, property) else describe(getattr(kind, name))
        except AttributeError as refused:
            found[name] = refused
    return found


def describe(value):
    if inspect.isfunction(value) or type(value).__name__ == "Method":
        return signature(value)
    if type(value).__name__ == "NewType":
        return f"NewType({value.__name__!r}, {text(value.__supertype__)})"
    if not isinstance(value, type):
        return text(value)
    entry = {
        "bases": [text(base) for base in getattr(value, "__orig_bases__", value.__bases__) if base is not object],
        "fields": own_fields(value),
        "members": members(value),
    }
    if dataclasses.is_dataclass(value):
        entry["options"] = [name for name in ("frozen", "slots") if getattr(value.__dataclass_params__, name)]
    if dataclasses.is_dataclass(value) or "__init__" in vars(value):
        entry["signature"] = signature(value)
    return {key: item for key, item in entry.items() if item}


def imports(node, level):
    """The names that an import binds, each with the place that it comes from."""
    if isinstance(node, ast.ImportFrom) and node.level == level:
        for item in node.names:
            yield item.asname or item.name, f"{node.module}.{item.name}" if node.module else item.name


def public_names(tree):
    """Each public name of a module, with None for its own, `=` for one from another SDK module, and `late` for one
    that upstream imports from the agent only when a plugin asks for it."""
    names, listed = {}, []
    for node in tree.body:
        if isinstance(node, (ast.ClassDef, ast.FunctionDef)):
            names[node.name] = None
        for target in getattr(node, "targets", [getattr(node, "target", None)]):
            if isinstance(target, ast.Name):
                names[target.id] = None
                if target.id == "__all__":
                    listed = ast.literal_eval(node.value)
        names.update((name, f"={origin}") for name, origin in imports(node, 1))
    late = {name: origin for block in tree.body if isinstance(block, ast.If) for node in block.body for name, origin in imports(node, 0)}
    names.update((name, f"late {late.get(name, '')}".strip()) for name in listed if name not in names)
    return {name: origin for name, origin in names.items() if name[0] != "_"}


def record(checkout, commit):
    sys.path.insert(0, checkout)
    [package] = Path(checkout).glob("*_sdk")
    modules = []
    for path in sorted(package.glob("*.py")):
        short = "" if path.stem == "__init__" else path.stem
        module = importlib.import_module(f"{package.name}.{short}".rstrip("."))
        rows = [f"      {json.dumps(name)}: {json.dumps(origin or describe(getattr(module, name)))}"
                for name, origin in public_names(ast.parse(path.read_text(encoding="utf-8"))).items()]
        modules.append(f"    {json.dumps(short)}: {{\n" + ",\n".join(rows) + "\n    }")
    return f'{{\n  "commit": {json.dumps(commit)},\n  "modules": {{\n' + ",\n".join(modules) + "\n  }\n}"


def compare(package, modules):
    """The parts that the SDK offers, the parts that it refuses, and each difference from the record."""
    found = {"offered": [], "refused": [], "faults": []}

    def refuse(part, error):
        found["refused"].append(part)
        if str(error) != f"SDK part {part} is not offered by Mercury":
            found["faults"].append(f"{part}: {error}")

    for short, names in modules.items():
        module = importlib.import_module(f"{package}.{short}".rstrip("."))
        for name, expected in names.items():
            part = f"{short}.{name}".lstrip(".")
            try:
                value = getattr(module, name)
            except AttributeError as error:
                refuse(part, error)
                try:
                    __import__(module.__name__, fromlist=[name])
                    found["faults"].append(f"{part}: an import of it does not fail")
                except ImportError as import_error:
                    refuse(part, import_error)
                continue
            found["offered"].append(part)
            if isinstance(expected, str) and expected[0] == "=":
                origin, _, original = expected[1:].rpartition(".")
                if value is not getattr(importlib.import_module(f"{package}.{origin}".rstrip(".")), original):
                    found["faults"].append(f"{part}: not the object {expected[1:]}")
                continue
            named = isinstance(value, type) or inspect.isfunction(value) or type(value).__name__ == "NewType"
            if named and value.__module__ != module.__name__:
                found["faults"].append(f"{part}: made in {value.__module__}")
            actual = describe(value)
            for member, error in list(actual.get("members", {}).items()) if isinstance(actual, dict) else ():
                if isinstance(error, AttributeError):
                    refuse(f"{part}.{member}", error)
                    actual["members"][member] = expected.get("members", {}).get(member)
            if actual != expected:
                found["faults"].append(f"{part}: {actual} is not {expected}")
    return found


if __name__ == "__main__":
    if sys.argv[1] == "record":
        print(record(*sys.argv[2:]))
    else:
        _, _, package, surface, result = sys.argv
        modules = json.loads(Path(surface).read_text(encoding="utf-8"))["modules"]
        Path(result).write_text(json.dumps(compare(package, modules)), encoding="utf-8")
