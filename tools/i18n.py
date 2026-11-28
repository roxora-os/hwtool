#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Messages and translations of hwtool and hwtool-gtk.

Two gettext domains:

  hwtool      crates/core and crates/cli: t!(...), tr!(...) and nt!(...), and the
              doc comments clap shows as help (in crates/cli/src/main.rs)
  hwtool-gtk  crates/gtk: tr!(...)

The messages of a domain are in po/<domain>/<domain>.pot and their
translations in po/<domain>/<lang>.po.

  tools/i18n.py pot          write the .pot files from the sources
  tools/i18n.py update       write the .pot files and merge them into the .po files
  tools/i18n.py check        the .pot files are up to date, every message is
                             translated (no empty or fuzzy msgstr), the
                             placeholders match, and msgfmt compiles each .po
  tools/i18n.py mo <dir>     compile the .po files to <dir>/<lang>/LC_MESSAGES/<domain>.mo

xgettext has no Rust support in the gettext of Ubuntu 24.04, so the
messages are found here: the first argument of the macros, a string literal.
"""

import os
import re
import subprocess
import sys
import tempfile

TOP = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

DOMAINS = {
    "hwtool": {
        "dirs": ["crates/core/src", "crates/cli/src"],
        "macros": {"t", "tr", "nt"},
        "clap": ["crates/cli/src/main.rs"],
    },
    "hwtool-gtk": {
        "dirs": ["crates/gtk/src"],
        "macros": {"tr"},
        "clap": [],
    },
}

HEADER = """# Messages of {domain}.
# This file is distributed under the same license as hwtool (GPL-2.0-only).
#
msgid ""
msgstr ""
"Project-Id-Version: {domain}\\n"
"Report-Msgid-Bugs-To: https://github.com/roxora-os/hwtool/issues\\n"
"MIME-Version: 1.0\\n"
"Content-Type: text/plain; charset=UTF-8\\n"
"Content-Transfer-Encoding: 8bit\\n"
"""


def fail(msg):
    print("i18n: " + msg, file=sys.stderr)
    sys.exit(1)


# ---- reading Rust ---------------------------------------------------------


def unescape(body, path, line):
    """The value of a Rust string literal's body (between the quotes)."""
    out = []
    i = 0
    while i < len(body):
        c = body[i]
        if c != "\\":
            out.append(c)
            i += 1
            continue
        n = body[i + 1]
        if n == "\n":
            # A line continuation: the newline and the leading whitespace
            # of the next line are dropped.
            i += 2
            while i < len(body) and body[i] in " \t\n\r":
                i += 1
            continue
        simple = {"n": "\n", "t": "\t", "r": "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'"}
        if n in simple:
            out.append(simple[n])
            i += 2
        elif n == "u":
            end = body.index("}", i)
            out.append(chr(int(body[i + 3 : end], 16)))
            i = end + 1
        elif n == "x":
            out.append(chr(int(body[i + 2 : i + 4], 16)))
            i += 4
        else:
            fail(f"{path}:{line}: unknown escape \\{n}")
    return "".join(out)


def tokens(src):
    """Identifiers, punctuation and string literals of Rust source, without
    comments: (kind, value, line)."""
    i = 0
    line = 1
    n = len(src)
    while i < n:
        c = src[i]
        if c == "\n":
            line += 1
            i += 1
        elif c.isspace():
            i += 1
        elif src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
        elif src.startswith("/*", i):
            depth = 0
            while i < n:
                if src.startswith("/*", i):
                    depth += 1
                    i += 2
                elif src.startswith("*/", i):
                    depth -= 1
                    i += 2
                    if depth == 0:
                        break
                else:
                    if src[i] == "\n":
                        line += 1
                    i += 1
        elif c == '"' or (c == "b" and src.startswith('b"', i)):
            start = i + (2 if c == "b" else 1)
            j = start
            while src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            body = src[start:j]
            yield ("str", body, line)
            line += body.count("\n")
            i = j + 1
        elif c == "r" and re.match(r'r#*"', src[i:]):
            m = re.match(r'r(#*)"', src[i:])
            close = '"' + m.group(1)
            start = i + len(m.group(0))
            j = src.index(close, start)
            body = src[start:j]
            yield ("raw", body, line)
            line += body.count("\n")
            i = j + len(close)
        elif c == "'":
            # A char literal ('x', '\n', '\u{..}') or a lifetime ('a).
            m = re.match(r"'(\\u\{[0-9a-fA-F]+\}|\\.|[^\\'])'", src[i:])
            if m:
                i += len(m.group(0))
            else:
                i += 1
        elif c.isalnum() or c == "_":
            m = re.match(r"[A-Za-z0-9_]+", src[i:])
            yield ("ident", m.group(0), line)
            i += len(m.group(0))
        else:
            yield ("punct", c, line)
            i += 1


def macro_messages(path, macros):
    """(message, line) for each `name!("...")` with name in `macros`."""
    with open(path, encoding="utf-8") as f:
        src = f.read()
    toks = list(tokens(src))
    found = []
    for k in range(len(toks) - 3):
        a, b, c, d = toks[k : k + 4]
        if (
            a[0] == "ident"
            and a[1] in macros
            and b == ("punct", "!", b[2])
            and c == ("punct", "(", c[2])
            and (k == 0 or toks[k - 1][1] != ".")
        ):
            if d[0] == "str":
                found.append((unescape(d[1], path, d[2]), d[2]))
            elif d[0] == "raw":
                found.append((d[1], d[2]))
    return found


def clap_messages(path):
    """The doc comments clap shows as help: those on the items of the
    types that derive Parser, Subcommand or Args. Processed as clap's
    derive does: lines trimmed and joined with spaces, one trailing
    period removed."""
    found = []
    with open(path, encoding="utf-8") as f:
        lines = f.read().split("\n")
    inside = False
    block = []
    start = 0
    for no, raw in enumerate(lines, 1):
        s = raw.strip()
        if s.startswith("#[derive(") and re.search(r"\b(Parser|Subcommand|Args)\b", s):
            inside = True
            continue
        if inside and raw == "}":
            inside = False
        if not inside:
            block = []
            continue
        if s.startswith("///"):
            if not block:
                start = no
            block.append(s[3:])
            continue
        if block:
            if any(not b.strip() for b in block):
                fail(f"{path}:{start}: a clap doc comment with more than one paragraph")
            text = " ".join(b.strip() for b in block)
            if text.endswith(".") and not text.endswith(".."):
                text = text[:-1]
            found.append((text, start))
            block = []
    return found


def extract(domain):
    """The messages of a domain in order of first appearance, with the
    files they appear in."""
    conf = DOMAINS[domain]
    order = []
    where = {}

    def add(msg, rel):
        if not msg:
            fail(f"{rel}: an empty message")
        if msg not in where:
            where[msg] = []
            order.append(msg)
        if rel not in where[msg]:
            where[msg].append(rel)

    for d in conf["dirs"]:
        for base, _, files in sorted(os.walk(os.path.join(TOP, d))):
            for name in sorted(files):
                if not name.endswith(".rs"):
                    continue
                path = os.path.join(base, name)
                rel = os.path.relpath(path, TOP)
                for msg, _ in macro_messages(path, conf["macros"]):
                    add(msg, rel)
                if rel in conf["clap"]:
                    for msg, _ in clap_messages(path):
                        add(msg, rel)
    return [(m, where[m]) for m in order]


# ---- .po files --------------------------------------------------------------


def po_quote(s):
    s = s.replace("\\", "\\\\").replace('"', '\\"').replace("\t", "\\t")
    if "\n" not in s:
        return '"' + s + '"'
    parts = s.split("\n")
    lines = ['""']
    for i, p in enumerate(parts):
        last = i == len(parts) - 1
        if last and p == "":
            break
        lines.append('"' + p + ("" if last else "\\n") + '"')
    return "\n".join(lines)


def pot_text(domain, messages):
    out = [HEADER.format(domain=domain)]
    for msg, files in messages:
        out.append("")
        out.append("#: " + " ".join(files))
        out.append("msgid " + po_quote(msg))
        out.append('msgstr ""')
    return "\n".join(out) + "\n"


def po_unquote(s):
    s = s.strip()
    assert s.startswith('"') and s.endswith('"'), s
    body = s[1:-1]
    out = []
    i = 0
    while i < len(body):
        if body[i] == "\\":
            n = body[i + 1]
            out.append({"n": "\n", "t": "\t", '"': '"', "\\": "\\", "r": "\r"}.get(n, "\\" + n))
            i += 2
        else:
            out.append(body[i])
            i += 1
    return "".join(out)


def read_po(path):
    """Entries of a .po file: dicts with msgid, msgstr, flags, obsolete."""
    entries = []
    cur = None
    field = None

    def finish():
        if cur is not None and "msgid" in cur:
            entries.append(cur)

    with open(path, encoding="utf-8") as f:
        for raw in f:
            line = raw.rstrip("\n")
            obsolete = line.startswith("#~")
            if obsolete:
                line = line[2:].strip()
            if not line.strip():
                finish()
                cur, field = None, None
                continue
            if cur is None:
                cur = {"flags": set(), "obsolete": False}
            if obsolete:
                cur["obsolete"] = True
            if line.startswith("#,"):
                cur["flags"] |= {f.strip() for f in line[2:].split(",")}
            elif line.startswith("#"):
                pass
            elif line.startswith("msgctxt "):
                field = "msgctxt"
                cur[field] = po_unquote(line[8:])
            elif line.startswith("msgid_plural "):
                field = "msgid_plural"
                cur[field] = po_unquote(line[13:])
            elif line.startswith("msgid "):
                field = "msgid"
                cur[field] = po_unquote(line[6:])
            elif line.startswith("msgstr"):
                field = "msgstr"
                cur[field] = po_unquote(line[line.index(" ") + 1 :])
            elif line.startswith('"'):
                cur[field] += po_unquote(line)
    finish()
    return entries


def langs(domain):
    d = os.path.join(TOP, "po", domain)
    return sorted(f[:-3] for f in os.listdir(d) if f.endswith(".po"))


def placeholders(s):
    return sorted(re.findall(r"\{[A-Za-z_][A-Za-z0-9_]*(?::#)?\}", s))


# ---- commands ---------------------------------------------------------------


def cmd_pot():
    for domain in DOMAINS:
        path = os.path.join(TOP, "po", domain, domain + ".pot")
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(pot_text(domain, extract(domain)))
        print(path)


def cmd_update():
    cmd_pot()
    for domain in DOMAINS:
        pot = os.path.join(TOP, "po", domain, domain + ".pot")
        for lang in langs(domain):
            po = os.path.join(TOP, "po", domain, lang + ".po")
            subprocess.run(
                ["msgmerge", "--quiet", "--update", "--backup=none", "--no-fuzzy-matching",
                 "--no-location", "--sort-output", po, pot],
                check=True,
            )
            # Messages no longer in the sources are dropped, not kept as #~.
            subprocess.run(["msgattrib", "--no-obsolete", "--sort-output", "-o", po, po], check=True)
            print(po)


def cmd_check():
    errors = []
    for domain in DOMAINS:
        messages = extract(domain)
        pot = os.path.join(TOP, "po", domain, domain + ".pot")
        want = pot_text(domain, messages)
        have = open(pot, encoding="utf-8").read() if os.path.exists(pot) else ""
        if have != want:
            errors.append(f"{os.path.relpath(pot, TOP)} is not up to date: run tools/i18n.py update")
        ids = [m for m, _ in messages]
        for lang in langs(domain):
            po = os.path.join(TOP, "po", domain, lang + ".po")
            rel = os.path.relpath(po, TOP)
            entries = [e for e in read_po(po) if e["msgid"]]
            by_id = {}
            for e in entries:
                if e["obsolete"]:
                    errors.append(f"{rel}: obsolete entry {e['msgid']!r}")
                    continue
                by_id[e["msgid"]] = e
            for m in ids:
                e = by_id.get(m)
                if e is None:
                    errors.append(f"{rel}: no entry for {m!r}")
                elif not e["msgstr"]:
                    errors.append(f"{rel}: not translated: {m!r}")
                elif "fuzzy" in e["flags"]:
                    errors.append(f"{rel}: fuzzy: {m!r}")
                elif placeholders(m) != placeholders(e["msgstr"]):
                    errors.append(
                        f"{rel}: placeholders differ: {m!r} has {placeholders(m)}, "
                        f"the translation {placeholders(e['msgstr'])}"
                    )
                elif m.endswith("\n") != e["msgstr"].endswith("\n"):
                    errors.append(f"{rel}: one of msgid and msgstr ends with a newline: {m!r}")
            for m in by_id:
                if m not in ids:
                    errors.append(f"{rel}: {m!r} is not in the sources: run tools/i18n.py update")
            r = subprocess.run(
                ["msgfmt", "--check", "--statistics", "-o", os.devnull, po],
                capture_output=True,
                text=True,
            )
            print(f"{rel}: {r.stderr.strip()}")
            if r.returncode != 0:
                errors.append(f"{rel}: msgfmt --check failed")
    if errors:
        for e in errors:
            print("i18n: " + e, file=sys.stderr)
        sys.exit(1)
    print("i18n: every message is translated and the .po files compile")


def cmd_mo(out):
    for domain in DOMAINS:
        for lang in langs(domain):
            po = os.path.join(TOP, "po", domain, lang + ".po")
            d = os.path.join(out, lang, "LC_MESSAGES")
            os.makedirs(d, exist_ok=True)
            mo = os.path.join(d, domain + ".mo")
            subprocess.run(["msgfmt", "--check", "-o", mo, po], check=True)
            print(mo)


def main():
    if len(sys.argv) < 2:
        fail(__doc__.strip())
    cmd = sys.argv[1]
    if cmd == "pot":
        cmd_pot()
    elif cmd == "update":
        cmd_update()
    elif cmd == "check":
        cmd_check()
    elif cmd == "mo" and len(sys.argv) == 3:
        cmd_mo(sys.argv[2])
    elif cmd == "dump" and len(sys.argv) == 3:
        for m, files in extract(sys.argv[2]):
            print(repr(m), files)
    else:
        fail(__doc__.strip())


if __name__ == "__main__":
    main()
