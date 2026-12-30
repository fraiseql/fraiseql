#!/usr/bin/env python3
"""Gate: the compiled schema writes no map in hash order.

`fraiseql compile` writes the artifact with `serde_json`, which writes a `HashMap` or a
`HashSet` in its iteration order, and that order changes with each process's hash seed:
two compiles of one schema would differ. `compile_reproducible_test` catches a map the
input fills; this catches one it does not, by reading the types.

Two checks, both positional: they read field types and `impl` bodies with comments and
string literals blanked, so a word in a doc comment or in a `skip_serializing_if` path
never counts.

1. Maps. In the scanned files, no type that is serialised (a `#[derive(Serialize)]`, or
   a type with a hand-written `impl Serialize`) has a field whose type names `HashMap`
   or `HashSet`, inside `Option`, `Vec`, `Box` or a type alias included; a derived
   type's field marked `#[serde(skip)]` is not written and is exempt. No hand-written
   `impl Serialize` there names `HashMap` or `HashSet` either: it could iterate one.
   (`HashMap` and `HashSet` stand for every hashed collection in `HASHED_NAMES`.)

2. Fence. The scanned files are a list of directories, so a type the artifact reaches
   from elsewhere would escape check 1. A walk over field types from `CompiledArtifact`,
   across the workspace's crates (`crate::types` included, the core re-export of
   `fraiseql_db::types`), must find each type it reaches in a scanned file, in a fenced
   one (FENCE: files outside the schema that hold a type the artifact writes), or among
   the leaf types below that hold no map of ours. Check 1 covers every type the walk
   reaches in a fenced file, and only those: the runtime types beside them are not
   written. A type defined elsewhere, or not found at all, fails by name with the path
   that reaches it.

3. Renames. Check 1 reads type names, so in the scanned and fenced files a hashed type
   imported or written under another name (`use std::collections::HashMap as Lookup`)
   fails: name it as it is.

Limits. This reads types, not code. A field whose type is ordered (a `Vec`, an
`IndexMap`, a `serde_json::Value` or `Map`) passes even when the code that fills it
iterates a `HashMap` or `HashSet`: the order it writes is then the hash order. Only
`compile_reproducible_test` can see that: its process test compares the bytes of
compiles in separate processes, and its probe names a map (an `IndexMap` or a `Value`
object) that arrives unsorted; both only for what its input fills, and each by chance,
with the odds its runs give.

Exit 0 when all hold, 1 with one line per fault.
"""

from __future__ import annotations

import os
import pathlib
import re
import sys
from dataclasses import dataclass, field


def path_list(variable: str, default: str) -> list[str]:
    return [p for p in os.environ.get(variable, default).split(":") if p]


# Where every serialised type is checked (directories recurse). Test files are not read.
SCANNED = path_list(
    "SERIALIZED_MAPS_SCANNED",
    "crates/fraiseql-core/src/schema:"
    "crates/fraiseql-core/src/compiler:"
    "crates/fraiseql-cli/src/schema/artifact.rs",
)

# The fence: where else the artifact's types may live. A type here is checked when the walk
# reaches it, so the runtime types beside it are not; each entry is a decision that the
# artifact writes the type it holds.
FENCE = path_list(
    "SERIALIZED_MAPS_FENCE",
    # `CompiledArtifact::functions`: the functions section and its definitions.
    "crates/fraiseql-functions/src:"
    # The `crate::types` re-export: `ReadRouting`, `SqlProjectionHint`, `Temporal`, ...
    "crates/fraiseql-db/src/types:"
    # `AccentInsensitiveConfig::function`.
    "crates/fraiseql-db/src/where_clause/unaccent.rs:"
    # A mutation's `requires_actor`.
    "crates/fraiseql-core/src/security/actor_type.rs:"
    # An input field's `validation_rules`.
    "crates/fraiseql-core/src/validation/rules.rs:"
    # A function definition's `retry`.
    "crates/fraiseql-observers/src/config/runtime.rs",
)

# Where the walk starts: the type `schema.compiled.json` is written from.
ROOTS = os.environ.get("SERIALIZED_MAPS_ROOTS", "CompiledArtifact").split(",")

# Types with no definition in the workspace that a field may name: the standard library,
# serde_json and the third-party types the schema stores. None holds a map of ours: a
# `serde_json::Value` object or `Map` keeps the order it was read in (`preserve_order`),
# and `IndexMap` its insertion order. `HashMap` and `HashSet` are not here: check 1 owns
# them.
LEAF_TYPES = {
    # std
    "String", "str", "bool", "char", "u8", "u16", "u32", "u64", "u128", "usize",
    "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64",
    "Option", "Vec", "Box", "Arc", "Rc", "Cow", "PhantomData",
    "BTreeMap", "BTreeSet", "PathBuf", "Duration", "NonZeroU32", "NonZeroU64",
    "NonZeroUsize", "SocketAddr", "IpAddr",
    # serde_json, indexmap
    "Value", "Map", "Number", "IndexMap", "IndexSet",
    # chrono, uuid, url, semver
    "DateTime", "Utc", "NaiveDate", "NaiveTime", "NaiveDateTime", "Uuid", "Url",
    "Version",
    # regex: `CompiledPattern`'s hand-written `Serialize` writes its source string
    "Regex",
}

# The hashed collections, std's and the crates' that wrap one: each iterates in hash order.
HASHED_NAMES = "HashMap|HashSet|FxHashMap|FxHashSet|AHashMap|AHashSet|DashMap|DashSet"
HASHED = re.compile(rf"\b({HASHED_NAMES})\b")
# `use std::collections::HashMap as Lookup;`: check 1 would see only `Lookup`.
RENAME_RE = re.compile(rf"\b({HASHED_NAMES})\s+as\s+(\w+)")

# `string_newtype!(Name, "...")` (core `schema::domain_types`) declares `pub struct
# Name(String)`, which no item pattern sees.
NEWTYPE_RE = re.compile(r"\bstring_newtype!\s*\(\s*(\w+)")


@dataclass
class Item:
    path: pathlib.Path
    line: int
    kind: str  # struct, enum, type
    name: str
    attrs: str  # code text of the attributes above it
    raw_attrs: str  # the same, strings kept: `into = "..."`
    generics: set[str]
    body: str  # code text: `{...}`, `(...)`, or an alias's right-hand side
    uses: list[str] = field(default_factory=list)

    @property
    def crate(self) -> str:
        return self.path.parts[1]

    @property
    def serialised(self) -> bool:
        return bool(re.search(r"derive\s*\([^)]*\bSerialize\b", self.attrs))


RAW_RE = re.compile(r'b?r(#*)"')
CHAR_RE = re.compile(r"'(\\.[^']*|[^\\'])'")


def blank(source: str) -> str:
    """`source` with comments and string and char literals replaced by spaces, newlines
    kept, so offsets and line numbers still match."""
    out = list(source)
    i, n = 0, len(source)

    def wipe(a: int, b: int) -> None:
        for k in range(a, b):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = source[i]
        if source.startswith("//", i):
            j = source.find("\n", i)
            j = n if j == -1 else j
            wipe(i, j)
            i = j
        elif source.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if source.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif source.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            wipe(i, j)
            i = j
        elif (c in "br") and (m := RAW_RE.match(source, i)) and (i == 0 or not source[i - 1].isalnum()):
            close = '"' + m.group(1)
            j = source.find(close, m.end())
            j = n if j == -1 else j + len(close)
            wipe(m.end() - 1, j)
            i = j
        elif c == '"' or (c == "b" and source.startswith('b"', i) and not source[i - 1].isalnum()):
            j = i + (2 if c == "b" else 1)
            while j < n and source[j] != '"':
                j += 2 if source[j] == "\\" else 1
            wipe(i + 1, j)
            i = j + 1
        elif c == "'" and (m := CHAR_RE.match(source, i)):
            wipe(i + 1, m.end() - 1)
            i = m.end()
        else:
            i += 1
    return "".join(out)


def matching(text: str, start: int) -> int:
    """The offset just past the bracket that closes the one at `start`."""
    pairs = {"{": "}", "(": ")", "[": "]", "<": ">"}
    opener, closer = text[start], pairs[text[start]]
    depth = 0
    for k in range(start, len(text)):
        if text[k] == opener:
            depth += 1
        elif text[k] == closer and not (closer == ">" and text[k - 1] == "-"):
            depth -= 1
            if depth == 0:
                return k + 1
    return len(text)


def split_top(text: str) -> list[str]:
    """`text` split at its commas outside any bracket."""
    parts, depth, last = [], 0, 0
    for k, c in enumerate(text):
        if c in "([{<":
            depth += 1
        elif c in ")]}" or (c == ">" and text[k - 1] != "-"):
            depth -= 1
        elif c == "," and depth == 0:
            parts.append(text[last:k])
            last = k + 1
    parts.append(text[last:])
    return [p for p in parts if p.strip()]


ITEM_RE = re.compile(r"^[ \t]*(?:pub(?:\([^)]*\))?\s+)?(struct|enum|type)\s+(\w+)", re.M)


def attributes_above(code: str, start: int) -> int:
    """The offset where the attributes written just above the item at `start` begin (blank
    lines and blanked doc comments between them included)."""
    begin = start
    lines_end = start
    while True:
        line_start = code.rfind("\n", 0, max(lines_end - 1, 0)) + 1
        if lines_end == 0:
            return begin
        line = code[line_start:lines_end]
        stripped = line.strip()
        if not stripped:
            lines_end = line_start
            if line_start == 0:
                return begin
            continue
        # The attribute this line ends: the nearest `#[` above whose brackets close at the
        # line's last `]`. Anything else (a `}`, a statement) ends the attributes.
        if not stripped.endswith("]"):
            return begin
        close = code.rfind("]", line_start, lines_end) + 1
        opener = code.rfind("#[", 0, close)
        if opener == -1 or matching(code, opener + 1) != close:
            return begin
        if code[code.rfind("\n", 0, opener) + 1 : opener].strip():
            return begin
        begin = code.rfind("\n", 0, opener) + 1
        lines_end = begin
USE_RE = re.compile(r"^[ \t]*(?:pub(?:\([^)]*\))?\s+)?use\s+([^;]+);", re.M)
IMPL_RE = re.compile(r"\bimpl\s*(?:<[^{]*?>)?\s*(?:serde::)?(?:ser::)?Serialize\s+for\s+(\w+)")
TYPE_RE = re.compile(r"((?:\w+::)*)\b([A-Za-z_]\w*)\b")
SKIP_RE = re.compile(r"#\[serde\([^\]]*(?<![\w])skip(?![\w])")
ATTR_RE = re.compile(r"#\[[^\]]*\]")


def sources(scope: list[str] | None = None) -> list[tuple[pathlib.Path, str]]:
    """Non-test `.rs` files of the workspace's crates, or of `scope` when given."""
    out = []
    roots = [pathlib.Path(p) for p in scope] if scope else [pathlib.Path("crates")]
    for root in roots:
        files = [root] if root.suffix == ".rs" else sorted(root.rglob("*.rs"))
        for path in files:
            text = str(path)
            if "/tests/" in text or "/benches/" in text or path.name.endswith("tests.rs"):
                continue
            if path.name.endswith("_tests.rs") or path.name == "test_support.rs":
                continue
            out.append((path, path.read_text(errors="replace")))
    return out


def parse(path: pathlib.Path, source: str) -> list[Item]:
    code = blank(source)
    uses = [u.group(1) for u in USE_RE.finditer(code)]
    items = []
    for m in ITEM_RE.finditer(code):
        kind, name = m.group(1), m.group(2)
        above = attributes_above(code, m.start())
        attrs = code[above : m.start()]
        raw_attrs = source[above : m.start()]
        rest = m.end()
        generics: set[str] = set()
        k = rest
        while k < len(code) and code[k].isspace():
            k += 1
        if k < len(code) and code[k] == "<":
            end = matching(code, k)
            for raw in split_top(code[k + 1 : end - 1]):
                param = raw.strip()
                if param and not param.startswith("'"):
                    generics.add(re.split(r"[\s:=]", param)[0])
            k = end
        if kind == "type":
            semi = code.find(";", k)
            body = code[code.find("=", k) + 1 : semi]
        else:
            brace, paren, semi = code.find("{", k), code.find("(", k), code.find(";", k)
            starts = [s for s in (brace, paren) if s != -1 and (semi == -1 or s < semi)]
            if kind == "struct" and not starts:
                body = ""  # a unit struct
            else:
                start = min(starts) if starts else brace
                body = code[start : matching(code, start)]
        line = source.count("\n", 0, m.start(1)) + 1
        items.append(Item(path, line, kind, name, attrs, raw_attrs, generics, body, uses))
    return items


def fields(item: Item) -> list[tuple[str, str, str]]:
    """`(name, attributes, type)` of every field `item` writes, enum variants' included; a
    variant's attributes are added to each of its fields'."""
    if item.kind == "type":
        return [("=", "", item.body)]
    if not item.body:
        return []
    out = []
    inner = item.body[1:-1]
    if item.kind == "struct":
        named = item.body.startswith("{")
        for index, chunk in enumerate(split_top(inner)):
            attrs = " ".join(ATTR_RE.findall(chunk))
            rest = ATTR_RE.sub("", chunk).strip()
            rest = re.sub(r"^pub(\([^)]*\))?\s+", "", rest)
            if named:
                name, _, ty = rest.partition(":")
                out.append((name.strip(), attrs, ty.strip()))
            else:
                out.append((str(index), attrs, rest))
        return out
    for chunk in split_top(inner):
        vattrs = " ".join(ATTR_RE.findall(chunk))
        rest = ATTR_RE.sub("", chunk).strip()
        m = re.match(r"(\w+)\s*([({].*)?", rest, re.S)
        if not m or not m.group(2):
            continue
        variant = Item(item.path, item.line, "struct", m.group(1), "", "", set(), m.group(2).strip())
        variant.body = variant.body[: matching(variant.body, 0)]
        for name, attrs, ty in fields(variant):
            out.append((f"{m.group(1)}.{name}", f"{vattrs} {attrs}", ty))
    return out


def type_names(ty: str) -> list[tuple[str, str]]:
    """`(path prefix, name)` of each type a field's type text names."""
    ty = re.sub(r"'\w+", "", ty)
    ty = re.sub(r"\bdyn\b|\bimpl\b|\bmut\b|\bconst\b", "", ty)
    return [(p, n) for p, n in TYPE_RE.findall(ty) if not n[0].isdigit()]


def under(path: pathlib.Path, roots: list[str]) -> bool:
    text = str(path)
    return any(text == p or text.startswith(p.rstrip("/") + "/") for p in roots)


def in_scanned(path: pathlib.Path) -> bool:
    return under(path, SCANNED)


def field_line(source: str, item: Item, name: str) -> int:
    """The line of field `name` of `item` (a variant's field: `Variant.field`), else the
    item's own line."""
    leaf = name.rsplit(".", maxsplit=1)[-1]
    lines = source.split("\n")
    for k in range(item.line - 1, min(len(lines), item.line + 400)):
        if re.match(rf"\s*(pub(\([^)]*\))?\s+)?{re.escape(leaf)}\s*:(?!:)", lines[k]):
            return k + 1
    return item.line


def check_maps(checked: list[Item], hand_written: dict[str, list[tuple[pathlib.Path, int, str]]],
               aliases: set[str], text: dict[pathlib.Path, str]) -> list[str]:
    """Check 1: no hashed field in a serialised type, no hashed name in a hand-written
    `impl Serialize` of a checked type."""
    faults = []
    hashed = re.compile(rf"\b({HASHED_NAMES}" + "".join(f"|{a}" for a in sorted(aliases)) + r")\b")
    for item in checked:
        if item.kind == "type":
            if hashed.search(item.body):
                faults.append(
                    f"{item.path}:{item.line}: type {item.name} = {' '.join(item.body.split())}: "
                    f"a serialised field names it, and a hashed collection is written in hash order"
                )
            continue
        derived = item.serialised
        for name, attrs, ty in fields(item):
            if derived and SKIP_RE.search(attrs):
                continue
            if hashed.search(ty):
                how = "derives Serialize" if derived else "is written by a hand-written Serialize"
                faults.append(
                    f"{item.path}:{field_line(text[item.path], item, name)}: {item.name}.{name}: "
                    f"{' '.join(ty.split())} ({item.name} {how}; a hashed collection is written "
                    f"in hash order: use a BTreeMap/BTreeSet, or `#[serde(skip)]` if it is not "
                    f"written)"
                )
        for path, line, body in hand_written.get(item.name, []):
            if path == item.path and (hit := hashed.search(body)):
                faults.append(
                    f"{path}:{line}: the hand-written `impl Serialize for {item.name}` names "
                    f"`{hit.group(1)}`: a hashed collection is written in hash order"
                )
    return faults


def is_external(root: str) -> bool:
    """Whether a path root names a crate outside the workspace (`serde_json`, `std`)."""
    return bool(root) and root not in ("crate", "super", "self") and not root.startswith("fraiseql")


def resolve(name: str, prefix: str, item: Item, defs: dict[str, list[Item]]) -> list[Item]:
    """The workspace definitions `name`, written in `item` after `prefix`, stands for: by
    its written path, else the `use` that brings it in, else its own crate. None when the
    path or the `use` names a crate outside the workspace."""
    root = prefix.split("::", maxsplit=1)[0] if prefix else ""
    if not root:
        for use in item.uses:
            if re.search(rf"\b{re.escape(name)}\b", use):
                root = use.strip().lstrip("{").split("::")[0].strip()
                break
    if is_external(root):
        return []
    candidates = defs.get(name, [])
    if len(candidates) <= 1:
        return candidates
    crate = item.crate if root in ("", "crate", "super", "self") else root.replace("_", "-")
    in_crate = [c for c in candidates if c.crate == crate]
    # `crate::types` in fraiseql-core re-exports `fraiseql_db::types`.
    if not in_crate and crate == "fraiseql-core":
        in_crate = [c for c in candidates if c.crate == "fraiseql-db"]
    return in_crate or candidates


def walk(defs: dict[str, list[Item]], newtypes: set[str]) -> tuple[list[str], list[Item]]:
    """Check 2: every type the artifact reaches is defined in a scanned or fenced file, or is
    a leaf. Returns the faults and the types reached."""
    faults: list[str] = []
    reached: list[Item] = []
    seen: set[tuple[str, str]] = set()
    queue: list[tuple[Item, str]] = []
    for root in ROOTS:
        found = defs.get(root, [])
        if not found:
            faults.append(f"root type {root} is defined nowhere: the walk would check nothing")
        queue.extend((d, d.name) for d in found)
    while queue:
        item, via = queue.pop()
        key = (str(item.path), item.name)
        if key in seen:
            continue
        seen.add(key)
        reached.append(item)
        if not (under(item.path, SCANNED) or under(item.path, FENCE)):
            faults.append(
                f"{item.path}:{item.line}: {item.name}, reached by {via}, is outside the "
                f"scanned and fenced files: add its file to FENCE, or stop writing it"
            )
            continue
        names: list[tuple[str, str, str]] = []
        for fname, attrs, ty in fields(item):
            if SKIP_RE.search(attrs):
                continue
            names.extend((p, n, fname) for p, n in type_names(ty))
        # `#[serde(into = "T")]` writes the value as `T`.
        for target in re.findall(r"\binto\s*=\s*\"([\w:]+)\"", item.raw_attrs):
            names.append(("", target.split("::")[-1], "<into>"))
        for prefix, name, fname in names:
            if name in item.generics or name in ("Self", "HashMap", "HashSet"):
                continue
            found = resolve(name, prefix, item, defs)
            if found:
                queue.extend((d, f"{via}.{fname}") for d in found)
            elif name not in LEAF_TYPES and name not in newtypes:
                faults.append(
                    f"{item.path}:{item.line}: {item.name}.{fname} names `{prefix}{name}`, "
                    f"which is neither a workspace type nor a known leaf type: add it to "
                    f"LEAF_TYPES if it holds no map, or define it in a scanned file"
                )
    return faults, reached


def main() -> int:
    every = sources()
    text = dict(every)
    items = [i for path, src in every for i in parse(path, src)]
    defs: dict[str, list[Item]] = {}
    for item in items:
        defs.setdefault(item.name, []).append(item)
    newtypes = {
        m.group(1)
        for path, src in every
        if under(path, SCANNED) or under(path, FENCE)
        for m in NEWTYPE_RE.finditer(blank(src))
    }
    hand_written: dict[str, list[tuple[pathlib.Path, int, str]]] = {}
    for path, src in every:
        code = blank(src)
        for m in IMPL_RE.finditer(code):
            start = code.find("{", m.end())
            body = code[start : matching(code, start)]
            hand_written.setdefault(m.group(1), []).append(
                (path, src.count("\n", 0, m.start()) + 1, body)
            )
    aliases = {
        i.name
        for i in items
        if i.kind == "type" and (under(i.path, SCANNED) or under(i.path, FENCE)) and HASHED.search(i.body)
    }
    fence, reached = walk(defs, newtypes)
    # Check 1 covers every serialised type in the scanned files, and every type the walk
    # reached in the fenced ones.
    written = {
        i.name for i in items if any(p == i.path for p, _, _ in hand_written.get(i.name, []))
    }
    checked = [
        i for i in items if in_scanned(i.path) and (i.serialised or i.name in written)
    ]
    checked += [i for i in reached if under(i.path, FENCE) and i not in checked]
    # Check 1 reads type names, so a hashed type imported under another name is refused.
    renames = [
        f"{path}:{src.count(chr(10), 0, m.start()) + 1}: `{m.group(1)} as {m.group(2)}`: "
        f"a hashed type under another name is not seen by this gate; name it as it is"
        for path, src in every
        if under(path, SCANNED) or under(path, FENCE)
        for m in RENAME_RE.finditer(blank(src))
    ]
    faults = check_maps(checked, hand_written, aliases, text) + fence + renames
    for fault in faults:
        print(fault)
    if faults:
        print(f"check-serialized-maps: {len(faults)} fault(s)", file=sys.stderr)
        return 1
    print(
        f"check-serialized-maps: ok ({len(checked)} serialised types checked, "
        f"{len(reached)} reached from {', '.join(ROOTS)})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
